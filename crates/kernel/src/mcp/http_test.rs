use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::super::manager::{McpManager, McpManagerConfig};
use super::super::test_support::{
    find_tool, output_text, poll_until, wait_initial_catalog, write_mcp_servers,
};

struct HttpReqRecord {
    method: String,
    headers: HashMap<String, String>,
    json: Value,
}

#[derive(Default)]
struct SessionTable {
    valid: HashSet<String>,
    counter: u64,
    last_issued: Option<String>,
}

struct MockHttpState {
    requests: StdMutex<Vec<HttpReqRecord>>,
    sessions: StdMutex<SessionTable>,
    aborted_posts: AtomicUsize,
}

#[derive(Clone)]
struct MockHttpBehavior {
    init_version_override: Option<String>,
    discover_versions: Vec<String>,
    call_delay_ms: u64,
}

impl Default for MockHttpBehavior {
    fn default() -> Self {
        Self {
            init_version_override: None,
            discover_versions: vec!["2026-07-28".to_string()],
            call_delay_ms: 0,
        }
    }
}

struct MockHttpServer {
    url: String,
    state: Arc<MockHttpState>,
    task: JoinHandle<()>,
    conn_tasks: Arc<StdMutex<Vec<JoinHandle<()>>>>,
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.task.abort();
        let mut tasks = self.conn_tasks.lock().unwrap_or_else(|e| e.into_inner());
        for t in tasks.drain(..) {
            t.abort();
        }
    }
}

impl MockHttpServer {
    async fn start(init_as_sse: bool, stateless: bool) -> Self {
        Self::start_with(init_as_sse, stateless, MockHttpBehavior::default()).await
    }

    async fn start_with(init_as_sse: bool, stateless: bool, behavior: MockHttpBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp?api_key=query-secret-should-not-leak");
        let state = Arc::new(MockHttpState {
            requests: StdMutex::new(Vec::new()),
            sessions: StdMutex::new(SessionTable::default()),
            aborted_posts: AtomicUsize::new(0),
        });
        let conn_tasks: Arc<StdMutex<Vec<JoinHandle<()>>>> = Arc::new(StdMutex::new(Vec::new()));
        let loop_state = Arc::clone(&state);
        let loop_tasks = Arc::clone(&conn_tasks);
        let behavior = Arc::new(behavior);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&loop_state);
                let beh = Arc::clone(&behavior);
                let h = tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        handle_http_conn(stream, &st, init_as_sse, stateless, &beh),
                    )
                    .await;
                });
                let mut tasks = loop_tasks.lock().unwrap_or_else(|e| e.into_inner());
                tasks.retain(|t| !t.is_finished());
                tasks.push(h);
            }
        });
        Self {
            url,
            state,
            task,
            conn_tasks,
        }
    }

    /// 配置 URL 去掉 query（避免把测试用 query 密钥写进配置文件语义）。
    fn clean_url(&self) -> String {
        self.url.split('?').next().unwrap_or(&self.url).to_string()
    }

    fn records(&self) -> Vec<(String, HashMap<String, String>, Value)> {
        self.state
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|r| (r.method.clone(), r.headers.clone(), r.json.clone()))
            .collect()
    }

    fn count_rpc_method(&self, method: &str) -> usize {
        self.records()
            .iter()
            .filter(|(http_method, _, body)| {
                http_method == "POST" && body.get("method").and_then(Value::as_str) == Some(method)
            })
            .count()
    }

    fn expire_all_sessions(&self) {
        self.state
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .valid
            .clear();
    }

    fn last_issued_session(&self) -> Option<String> {
        self.state
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_issued
            .clone()
    }

    fn aborted_post_count(&self) -> usize {
        self.state.aborted_posts.load(Ordering::SeqCst)
    }
}

struct InFlightPostGuard<'a> {
    state: &'a MockHttpState,
    completed: bool,
}

impl Drop for InFlightPostGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.state.aborted_posts.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn handle_http_conn(
    mut stream: TcpStream,
    state: &MockHttpState,
    init_as_sse: bool,
    stateless: bool,
    behavior: &MockHttpBehavior,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let _path = parts.next().unwrap_or("");
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body_bytes = buf[header_end..].to_vec();
    while body_bytes.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&tmp[..n]);
    }
    body_bytes.truncate(content_length);
    let json_body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);

    state
        .requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(HttpReqRecord {
            method: method.clone(),
            headers: headers.clone(),
            json: json_body.clone(),
        });

    if method != "POST" {
        return send_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            &[],
            b"",
        )
        .await;
    }

    let rpc_method = json_body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // 真 session 校验：携带已知失效 session 的请求返回 404（无 session 头的 Discover/无状态请求放行）。
    if !stateless && rpc_method != "initialize" && rpc_method != "server/discover" {
        if let Some(sid) = headers.get("mcp-session-id") {
            let valid = state
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .valid
                .contains(sid);
            if !valid {
                return send_response(
                    &mut stream,
                    "404 Not Found",
                    "application/json",
                    &[],
                    b"{\"error\":\"session expired\"}",
                )
                .await;
            }
        }
    }

    let has_id = json_body.get("id").is_some_and(|v| !v.is_null());
    if !has_id {
        return send_response(&mut stream, "202 Accepted", "application/json", &[], b"").await;
    }

    // 只统计 tools/call 在途被取消/断连的次数。
    let mut post_guard = if rpc_method == "tools/call" {
        Some(InFlightPostGuard {
            state,
            completed: false,
        })
    } else {
        None
    };

    if rpc_method == "tools/call" && behavior.call_delay_ms > 0 {
        let delay = tokio::time::sleep(Duration::from_millis(behavior.call_delay_ms));
        tokio::pin!(delay);
        let mut probe = [0u8; 64];
        tokio::select! {
            () = &mut delay => {}
            r = stream.read(&mut probe) => {
                if r.is_err() || matches!(r, Ok(0)) {
                    // 客户端取消请求并关闭 TCP：post_guard Drop 计入 aborted_posts。
                    return Ok(());
                }
            }
        }
    }

    let id = json_body["id"].clone();
    let mut extra_headers: Vec<(String, String)> = Vec::new();
    let response = match rpc_method.as_str() {
        "initialize" => {
            if !stateless {
                let sid = {
                    let mut st = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    st.counter += 1;
                    let sid = format!("test-session-{}", st.counter);
                    st.valid.insert(sid.clone());
                    st.last_issued = Some(sid.clone());
                    sid
                };
                extra_headers.push(("Mcp-Session-Id".to_string(), sid));
            }
            let ver = behavior.init_version_override.clone().unwrap_or_else(|| {
                json_body["params"]
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2025-11-25")
                    .to_string()
            });
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": ver,
                    "capabilities": { "tools": { "listChanged": true } },
                    "serverInfo": { "name": "http-mock", "version": "2.1" },
                    "instructions": "HTTP mock instructions"
                }
            })
        }
        "server/discover" => {
            let versions: Vec<rmcp::model::ProtocolVersion> = behavior
                .discover_versions
                .iter()
                .map(|v| serde_json::from_value(json!(v)).expect("valid protocol version string"))
                .collect();
            let caps: rmcp::model::ServerCapabilities =
                serde_json::from_value(json!({ "tools": { "listChanged": true } }))
                    .expect("valid server capabilities");
            let result = rmcp::model::DiscoverResult::new(versions, caps)
                .with_server_info(rmcp::model::Implementation::new("http-mock", "2.1"));
            let mut result_val = serde_json::to_value(result).expect("serialize DiscoverResult");
            result_val["instructions"] = json!("HTTP discover instructions");
            json!({ "jsonrpc": "2.0", "id": id, "result": result_val })
        }
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {
                        "name": "echo",
                        "description": "http echo",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "text": { "type": "string" } }
                        }
                    },
                    {
                        "name": "fail_tool",
                        "description": "http fail",
                        "inputSchema": { "type": "object" }
                    }
                ]
            }
        }),
        "tools/call" => {
            let name = json_body["params"]["name"].as_str().unwrap_or("");
            let args = json_body["params"]["arguments"].clone();
            let result = if name == "echo" {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                json!({
                    "content": [{ "type": "text", "text": format!("http:{text}") }],
                    "isError": false
                })
            } else {
                json!({
                    "content": [{ "type": "text", "text": "http failure" }],
                    "isError": true
                })
            };
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "method not found" }
        }),
    };

    let is_init = rpc_method == "initialize";
    let content_type = if rpc_method == "server/discover" || (is_init && !init_as_sse) {
        "application/json"
    } else {
        "text/event-stream"
    };
    let body = if content_type == "application/json" {
        serde_json::to_vec(&response).unwrap()
    } else {
        format!(
            "event: message\ndata: {}\n\n",
            serde_json::to_string(&response).unwrap()
        )
        .into_bytes()
    };

    let header_refs: Vec<(&str, &str)> = extra_headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let sent = send_response(&mut stream, "200 OK", content_type, &header_refs, &body).await;
    if sent.is_ok() {
        if let Some(g) = post_guard.as_mut() {
            g.completed = true;
        }
    }
    sent
}

async fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        use std::fmt::Write as _;
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    stream.shutdown().await
}

async fn run_http_roundtrip(init_as_sse: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let server = MockHttpServer::start(init_as_sse, false).await;
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "remote": {
                    "type": "http",
                    "url": server.clean_url(),
                    "headers": {
                        "Authorization": "Bearer test-token",
                        "X-Custom": "custom-value"
                    },
                    "exposure": "deferred"
                }
            }),
        );
        let mgr = McpManager::with_config(
            McpManagerConfig {
                config_path: cfg_path,
                auto_retry_delays: Vec::new(),
                ..McpManagerConfig::default()
            },
            dir.path().to_path_buf(),
        );
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(10)).await);

        let echo = find_tool(&mgr, "mcp__remote__echo").expect("http echo tool");
        assert_eq!(echo.desc(), "http echo");
        assert_eq!(echo.namespace().unwrap().name, "mcp__remote".to_string());
        assert_eq!(
            echo.namespace().unwrap().description.as_deref(),
            Some("HTTP mock instructions")
        );

        let out = echo
            .exec(
                json!({"text": "ping"}),
                super::super::test_support::test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "http:ping");

        let fail = find_tool(&mgr, "mcp__remote__fail_tool").unwrap();
        let out = fail
            .exec(
                json!({}),
                super::super::test_support::test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(output_text(&out).contains("http failure"));

        let other_cwd = dir.path().join("other-session");
        std::fs::create_dir_all(&other_cwd).unwrap();
        mgr.call_tool(
            "remote",
            "echo",
            json!({"text": "second-cwd"}),
            &other_cwd,
            None,
        )
        .await
        .unwrap();
        assert_eq!(server.count_rpc_method("initialize"), 1);

        let records = server.records();
        let init_posts: Vec<_> = records
            .iter()
            .filter(|(_, _, b)| b.get("method").and_then(Value::as_str) == Some("initialize"))
            .collect();
        assert_eq!(init_posts.len(), 1);
        assert!(!init_posts[0].1.contains_key("mcp-session-id"));

        for (_, headers, body) in &records {
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer test-token")
            );
            assert_eq!(
                headers.get("x-custom").map(String::as_str),
                Some("custom-value")
            );
            let m = body.get("method").and_then(Value::as_str).unwrap_or("");
            if m == "tools/list" || m == "tools/call" {
                assert_eq!(
                    headers.get("mcp-session-id").map(String::as_str),
                    Some("test-session-1"),
                    "session header missing on {m}"
                );
            }
        }

        let report = mgr.test_server("remote").await.unwrap();
        assert!(report.ok, "{:?}", report.error);
        assert_eq!(report.server_info.as_deref(), Some("http-mock 2.1"));
        assert_eq!(report.protocol_version.as_deref(), Some("2025-11-25"));
        assert_eq!(server.count_rpc_method("initialize"), 2);
        mgr.call_tool(
            "remote",
            "echo",
            json!({"text": "after-test"}),
            dir.path(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(server.count_rpc_method("initialize"), 2);

        let state = mgr.server_summaries()[0].state;
        assert_eq!(state, crate::wire::mcp::McpServerState::Ready);
        assert_eq!(mgr.server_summaries()[0].transport, "http");

        mgr.shutdown().await;
        assert!(
            poll_until(Duration::from_secs(5), || async {
                server.records().iter().any(|(m, _, _)| m == "DELETE")
            })
            .await,
            "expected session DELETE on close"
        );
    })
    .await
    .expect("HTTP roundtrip test timed out");
}

#[tokio::test]
async fn http_initialize_json_response_roundtrip() {
    run_http_roundtrip(false).await;
}

#[tokio::test]
async fn http_initialize_sse_response_roundtrip() {
    run_http_roundtrip(true).await;
}

#[tokio::test]
async fn http_stateless_server_without_session_id() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let server = MockHttpServer::start(false, true).await;
        let dir = tempfile::tempdir().unwrap();
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "remote": { "url": server.clean_url(), "exposure": "direct" }
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(10)).await);

        let out = mgr
            .call_tool(
                "remote",
                "echo",
                json!({"text": "stateless"}),
                dir.path(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(output_text(&out), "http:stateless");
        for (_, headers, _) in server.records() {
            assert!(!headers.contains_key("mcp-session-id"));
        }

        mgr.shutdown().await;
        assert!(!server.records().iter().any(|(m, _, _)| m == "DELETE"));
    })
    .await
    .expect("stateless HTTP test timed out");
}

#[tokio::test]
async fn http_session_expired_404_does_not_retry_tools_call() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let server = MockHttpServer::start(false, false).await;
        let dir = tempfile::tempdir().unwrap();
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({ "remote": { "type": "http", "url": server.clean_url() } }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(10)).await);

        let init_before = server.count_rpc_method("initialize");
        let calls_before = server.count_rpc_method("tools/call");
        assert_eq!(init_before, 1);
        let sid_before = server.last_issued_session();
        assert_eq!(sid_before.as_deref(), Some("test-session-1"));

        // 真失效：旧 session 的所有后续 POST 均返回 404。
        server.expire_all_sessions();
        let echo = find_tool(&mgr, "mcp__remote__echo").unwrap();
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            echo.exec(
                json!({"text": "must-not-retry"}),
                super::super::test_support::test_exec_ctx(dir.path(), None),
            ),
        )
        .await
        .expect("404 call should fail promptly")
        .unwrap();
        assert!(out.is_error, "404 tools/call should surface error");
        assert_eq!(
            server.count_rpc_method("tools/call"),
            calls_before + 1,
            "tools/call must be POSTed exactly once on session-expired 404"
        );
        assert_eq!(
            server.count_rpc_method("initialize"),
            init_before,
            "failing call must not reinitialize or auto-retry"
        );

        // 下一次全新调用走预发送重连：重新 initialize (+1) 并拿到新 session id 后成功。
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            echo.exec(
                json!({"text": "next-call"}),
                super::super::test_support::test_exec_ctx(dir.path(), None),
            ),
        )
        .await
        .expect("fresh call after session expiry should succeed")
        .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "http:next-call");
        assert_eq!(server.count_rpc_method("initialize"), init_before + 1);
        let sid_after = server.last_issued_session();
        assert_ne!(sid_after, sid_before, "reconnect must get a new session id");
        assert_eq!(sid_after.as_deref(), Some("test-session-2"));

        let records = server.records();
        let last_call_sid = records
            .iter()
            .rev()
            .find(|(_, _, b)| b.get("method").and_then(Value::as_str) == Some("tools/call"))
            .and_then(|(_, h, _)| h.get("mcp-session-id").cloned());
        assert_eq!(last_call_sid.as_deref(), Some("test-session-2"));

        mgr.shutdown().await;
    })
    .await
    .expect("HTTP 404 no-retry test timed out");
}

#[tokio::test]
async fn http_unreachable_server_isolated_from_healthy_server() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let closed_url = format!("http://127.0.0.1:{closed_port}/mcp");

        let healthy = MockHttpServer::start(true, false).await;
        let dir = tempfile::tempdir().unwrap();
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "bad": {
                    "url": closed_url,
                    "startup_timeout_secs": 2,
                    "headers": { "Authorization": "Bearer test-token" }
                },
                "good": { "url": healthy.clean_url() }
            }),
        );
        let mgr = McpManager::with_config(
            McpManagerConfig {
                config_path: dir.path().join("mcp.toml"),
                auto_retry_delays: Vec::new(),
                ..McpManagerConfig::default()
            },
            dir.path().to_path_buf(),
        );
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(10)).await);

        assert!(find_tool(&mgr, "mcp__good__echo").is_some());
        assert!(find_tool(&mgr, "mcp__bad__echo").is_none());
        let summaries = mgr.server_summaries();
        let bad = summaries.iter().find(|s| s.name == "bad").unwrap();
        assert_eq!(bad.state, crate::wire::mcp::McpServerState::Error);
        assert!(bad.error.is_some());
        let good = summaries.iter().find(|s| s.name == "good").unwrap();
        assert_eq!(good.state, crate::wire::mcp::McpServerState::Ready);

        let report = mgr.test_server("bad").await.unwrap();
        assert!(!report.ok);
        assert!(report.error.is_some());
        assert!(!report.error.as_deref().unwrap_or("").contains("test-token"));
        assert!(!bad.error.as_deref().unwrap_or("").contains("test-token"));

        mgr.shutdown().await;
    })
    .await
    .expect("HTTP unreachable isolation test timed out");
}

#[test]
fn lifecycle_for_respects_configured_protocol_version() {
    use super::super::config::read_config_file;
    use super::{lifecycle_for, ClientLifecycleMode, ProtocolVersion};

    let dir = tempfile::tempdir().unwrap();
    for (proto, expected_ver, is_discover) in [
        ("2025-11-25", ProtocolVersion::V_2025_11_25, false),
        ("2025-06-18", ProtocolVersion::V_2025_06_18, false),
        ("2025-03-26", ProtocolVersion::V_2025_03_26, false),
        ("2024-11-05", ProtocolVersion::V_2024_11_05, false),
        ("2026-07-28", ProtocolVersion::V_2026_07_28, true),
    ] {
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            serde_json::json!({
                "srv": {"url": "https://example.com/mcp", "protocol": proto}
            }),
        );
        let snap = read_config_file(&dir.path().join("mcp.toml"), dir.path()).unwrap();
        let cfg = &snap.servers["srv"];
        assert_eq!(cfg.config_error, None, "protocol {proto} must be valid");
        let (mode, ver) = lifecycle_for(cfg);
        assert_eq!(ver, expected_ver, "protocol {proto}");
        assert_eq!(
            matches!(mode, ClientLifecycleMode::Initialize),
            !is_discover,
            "lifecycle mode mismatch for {proto}"
        );
    }
}

#[tokio::test]
async fn protocol_pin_echoes_matching_versions_and_rejects_mismatch() {
    tokio::time::timeout(Duration::from_secs(30), async {
        for (proto, init_as_sse) in [
            ("2024-11-05", false),
            ("2025-06-18", true),
            ("2025-11-25", false),
        ] {
            let server = MockHttpServer::start(init_as_sse, true).await;
            let dir = tempfile::tempdir().unwrap();
            write_mcp_servers(
                &dir.path().join("mcp.toml"),
                json!({
                    "srv": {
                        "url": server.clean_url(),
                        "protocol": proto,
                        "startup_timeout_secs": 5
                    }
                }),
            );
            let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
            let report = mgr.test_server("srv").await.unwrap();
            assert!(report.ok, "protocol {proto} failed: {:?}", report.error);
            assert_eq!(report.protocol_version.as_deref(), Some(proto));
            let init_req_ver = server
                .records()
                .into_iter()
                .find(|(_, _, b)| b.get("method").and_then(Value::as_str) == Some("initialize"))
                .and_then(|(_, _, b)| b["params"]["protocolVersion"].as_str().map(str::to_string));
            assert_eq!(init_req_ver.as_deref(), Some(proto));
            mgr.shutdown().await;
        }

        // 服务端回一个客户端支持但非请求版本的已知版本 -> PinnedMcpService 拒绝。
        let server = MockHttpServer::start_with(
            false,
            true,
            MockHttpBehavior {
                init_version_override: Some("2025-11-25".to_string()),
                ..MockHttpBehavior::default()
            },
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "srv": {
                    "url": server.clean_url(),
                    "protocol": "2024-11-05",
                    "startup_timeout_secs": 5
                }
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        let report = mgr.test_server("srv").await.unwrap();
        assert!(!report.ok, "mismatched version must fail handshake");
        let err = report.error.as_deref().unwrap_or("");
        assert!(
            err.contains("no compatible protocol version"),
            "unexpected mismatch error: {err}"
        );
        mgr.shutdown().await;
    })
    .await
    .expect("protocol pin test timed out");
}

#[tokio::test]
async fn discover_handshake_happy_path_and_mismatch() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let server = MockHttpServer::start(false, false).await;
        let dir = tempfile::tempdir().unwrap();
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "modern": {
                    "type": "http",
                    "url": server.clean_url(),
                    "protocol": "2026-07-28",
                    "exposure": "direct",
                    "startup_timeout_secs": 5
                }
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(10)).await);

        assert!(server.count_rpc_method("server/discover") >= 1);
        assert_eq!(server.count_rpc_method("initialize"), 0);
        assert_eq!(server.count_rpc_method("notifications/initialized"), 0);

        let out = mgr
            .call_tool(
                "modern",
                "echo",
                json!({"text": "modern"}),
                dir.path(),
                None,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "http:modern");

        for (_, headers, body) in server.records() {
            let m = body.get("method").and_then(Value::as_str).unwrap_or("");
            if m.starts_with("tools/") || m == "server/discover" {
                assert!(
                    !headers.contains_key("mcp-session-id"),
                    "modern Discover flow must not send session header on {m}"
                );
            }
        }

        let report = mgr.test_server("modern").await.unwrap();
        assert!(report.ok, "{:?}", report.error);
        assert_eq!(report.protocol_version.as_deref(), Some("2026-07-28"));
        assert_eq!(report.server_info.as_deref(), Some("http-mock 2.1"));
        assert_eq!(report.tool_count, 2);
        assert_eq!(server.count_rpc_method("initialize"), 0);
        mgr.shutdown().await;

        // Discover 版本不匹配 -> 握手失败。
        let mismatch = MockHttpServer::start_with(
            false,
            false,
            MockHttpBehavior {
                discover_versions: vec!["2025-11-25".to_string()],
                ..MockHttpBehavior::default()
            },
        )
        .await;
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "modern_bad": {
                    "type": "http",
                    "url": mismatch.clean_url(),
                    "protocol": "2026-07-28",
                    "startup_timeout_secs": 5
                }
            }),
        );
        let mgr2 = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        let report = mgr2.test_server("modern_bad").await.unwrap();
        assert!(!report.ok);
        assert!(
            report
                .error
                .as_deref()
                .unwrap_or("")
                .contains("no compatible protocol version"),
            "{:?}",
            report.error
        );
        assert_eq!(mismatch.count_rpc_method("initialize"), 0);
        mgr2.shutdown().await;
    })
    .await
    .expect("Discover handshake test timed out");
}

#[derive(Debug)]
struct ChainWrapError {
    inner: Box<dyn StdError + Send + Sync>,
}

impl fmt::Display for ChainWrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "wrapper: {}", self.inner)
    }
}

impl StdError for ChainWrapError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.inner.as_ref())
    }
}

#[test]
fn session_expired_detection_covers_transport_and_sse_variants() {
    use rmcp::model::{ErrorCode, ErrorData};
    use rmcp::service::ServiceError;
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    use rmcp::transport::DynamicTransportError;

    // 1. TransportSend 包 StreamableHttpError::SessionExpired
    let http_err = StreamableHttpError::<reqwest::Error>::SessionExpired;
    let dte = DynamicTransportError::from_parts(
        "test-http",
        std::any::TypeId::of::<StreamableHttpError<reqwest::Error>>(),
        Box::new(http_err),
    );
    assert!(super::is_session_expired_service_error(
        &ServiceError::TransportSend(dte)
    ));

    // 2. 嵌套 source() 链中的 StreamableHttpError::SessionExpired
    let wrapped = ChainWrapError {
        inner: Box::new(StreamableHttpError::<reqwest::Error>::SessionExpired),
    };
    let dte2 = DynamicTransportError::from_parts(
        "test-wrap",
        std::any::TypeId::of::<ChainWrapError>(),
        Box::new(wrapped),
    );
    assert!(super::is_session_expired_service_error(
        &ServiceError::TransportSend(dte2)
    ));

    // 3. SSE 404 转换出的 JSON-RPC INTERNAL_ERROR 精确消息
    let exact = ServiceError::McpError(ErrorData::internal_error(
        "Session expired (HTTP 404)",
        None,
    ));
    assert!(super::is_session_expired_service_error(&exact));
    // 3b. ServiceError::McpError 位于非 ServiceError 根错误的 source() 链上（无 #[source] 边界）也能命中
    let wrapped_mcp = ChainWrapError {
        inner: Box::new(exact),
    };
    assert!(super::chain_is_session_expired(&wrapped_mcp));

    // 4. 反例：消息不同或 code 不同都不是 session expired
    let other_msg = ServiceError::McpError(ErrorData::internal_error("internal boom", None));
    assert!(!super::is_session_expired_service_error(&other_msg));
    let other_code = ServiceError::McpError(ErrorData {
        code: ErrorCode::METHOD_NOT_FOUND,
        message: "Session expired (HTTP 404)".into(),
        data: None,
    });
    assert!(!super::is_session_expired_service_error(&other_code));
    let timeout = ServiceError::Timeout {
        timeout: Duration::from_secs(1),
    };
    assert!(!super::is_session_expired_service_error(&timeout));
}

#[tokio::test]
async fn redacting_http_client_and_url_strip_remove_query_secrets() {
    use rmcp::model::ClientJsonRpcMessage;
    use rmcp::transport::streamable_http_client::{StreamableHttpClient, StreamableHttpError};

    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let secret = "sk-query-secret-abcdef123456";
    let password = "pw-secret-998877";
    let url = format!("http://user:{password}@127.0.0.1:{port}/mcp?api_key={secret}#frag");

    // 原始 reqwest 错误非空验证：URL 与 query secret 确实保留在错误里。
    let raw_err = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .expect_err("closed port must fail");
    assert!(
        raw_err.url().is_some(),
        "reqwest error carries url before clean"
    );
    assert_eq!(
        raw_err.url().and_then(|u| u.query()),
        Some("api_key=sk-query-secret-abcdef123456")
    );
    assert!(format!("{raw_err:?}").contains(secret));

    // clean_reqwest_error_in_place 保留 scheme/host/port/path，只剥 query/fragment/password。
    let mut cleaned = raw_err;
    super::clean_reqwest_error_in_place(&mut cleaned);
    let u = cleaned.url().expect("url kept after clean");
    assert_eq!(u.host_str(), Some("127.0.0.1"));
    assert_eq!(u.port(), Some(port));
    assert_eq!(u.path(), "/mcp");
    assert!(u.query().is_none());
    assert!(u.fragment().is_none());
    assert!(u.password().is_none());
    for rendered in [cleaned.to_string(), format!("{cleaned:?}")] {
        assert!(!rendered.contains(secret), "secret leaked: {rendered}");
        assert!(!rendered.contains(password), "password leaked: {rendered}");
    }

    // RedactingHttpClient::post_message 在源头清理 Client 错误里的 URL（供 rmcp worker 日志链使用）。
    let wrapper = super::RedactingHttpClient(reqwest::Client::new());
    let msg: ClientJsonRpcMessage = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 1, "method": "ping"
    }))
    .unwrap();
    let err = wrapper
        .post_message(Arc::from(url.as_str()), msg, None, None, HashMap::new())
        .await
        .expect_err("closed port post_message must fail");
    match &err {
        StreamableHttpError::Client(re) => {
            let u = re.url().expect("url kept but cleaned");
            assert_eq!(u.host_str(), Some("127.0.0.1"));
            assert_eq!(u.port(), Some(port));
            assert!(u.query().is_none());
            assert!(u.fragment().is_none());
            assert!(u.password().is_none());
        }
        other => panic!("expected Client error variant, got {other:?}"),
    }
    for rendered in [err.to_string(), format!("{err:?}")] {
        assert!(!rendered.contains(secret), "secret leaked: {rendered}");
        assert!(!rendered.contains(password), "password leaked: {rendered}");
    }
}

#[test]
fn stderr_tail_redacts_straddling_secrets_and_boundaries() {
    // 32 字节 ASCII 密钥，便于按字节精确构造跨界位置。
    let token = "0123456789abcdef0123456789abcdef";
    assert_eq!(token.len(), 32);
    let secrets = vec![token.to_string()];

    let assert_no_fragment = |text: &str| {
        for i in 0..=(token.len() - 4) {
            let frag = &token[i..i + 4];
            assert!(!text.contains(frag), "fragment {frag} leaked in {text}");
        }
    };

    // 1. 跨 2048 字符最终窗口起点（总长 2064，窗口起点恰在 token 内 16 字节处）：先截后脱敏必泄漏 token 尾部。
    let tail = super::StderrTail::new(secrets.clone());
    tail.push(token.as_bytes());
    tail.push(&vec![b'x'; super::STDERR_TAIL_BYTES - 16]);
    let tail_str = tail.text().expect("non-empty stderr tail");
    assert!(tail_str.contains("***"), "{tail_str}");
    assert_no_fragment(&tail_str);

    // 2. 跨环形缓冲起点：token 前 16 字节已被逐出，留下后 16 字节在缓冲开头。
    let tail2 = super::StderrTail::new(secrets.clone());
    let cap = tail2.cap;
    tail2.push(token.as_bytes());
    tail2.push(&vec![b'y'; cap - 16]);
    {
        let guard = tail2.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(guard.len(), cap);
        let head: Vec<u8> = guard.iter().take(16).copied().collect();
        assert_eq!(
            head,
            token.as_bytes()[16..],
            "setup must straddle ring start"
        );
    }
    let tail2_str = tail2.text().expect("non-empty stderr tail 2");
    assert!(
        !tail2_str.contains(&token[16..]),
        "ring-start secret tail leaked: {tail2_str}"
    );
    assert_no_fragment(&tail2_str);
    // 直接验证左沿残余片段（secret 后 16 字节在缓冲开头）被替换为 ***。
    let left_edge = String::from_utf8_lossy(&super::redact_partial_edge_secrets(
        format!("{}{}", &token[16..], "x".repeat(32)).as_bytes(),
        &secrets,
    ))
    .into_owned();
    assert!(
        left_edge.starts_with("***"),
        "left edge not redacted: {left_edge}"
    );
    assert_no_fragment(&left_edge);
    let right_edge = String::from_utf8_lossy(&super::redact_partial_edge_secrets(
        format!("{}y{}", "x".repeat(32), &token[..16]).as_bytes(),
        &secrets,
    ))
    .into_owned();
    assert!(
        right_edge.contains("***"),
        "right edge not redacted: {right_edge}"
    );
    assert_no_fragment(&right_edge);

    // 3. 多字节 UTF-8 填充 + 跨窗口密钥：字符边界安全且最终不超过 2048 字符。
    let tail3 = super::StderrTail::new(secrets);
    let mut fill = String::new();
    while fill.len() < 3000 {
        fill.push('中');
    }
    tail3.push(fill.as_bytes());
    tail3.push(token.as_bytes());
    let utf8_fill = "字".repeat(1000);
    tail3.push(utf8_fill.as_bytes());
    tail3.push(token.as_bytes());
    tail3.push(&vec![b'z'; super::STDERR_TAIL_BYTES - 5]);
    let tail3_str = tail3.text().expect("non-empty utf8 tail");
    assert!(tail3_str.chars().count() <= super::STDERR_TAIL_BYTES);
    assert_no_fragment(&tail3_str);
}

#[test]
fn stderr_tail_redacts_non_ascii_secrets_without_panic() {
    for secret in ["éabc", "中ab", "密钥token", "ab密钥"] {
        let secrets = vec![secret.to_string()];

        // 普通 ASCII stderr（不含密钥片段）不 panic 且原样保留。
        let plain = super::redact_partial_edge_secrets(b"Error: connection refused", &secrets);
        assert_eq!(plain.as_slice(), b"Error: connection refused");
        let tail = super::StderrTail::new(secrets.clone());
        tail.push(b"Error: connection refused");
        let text = tail.text().expect("non-empty stderr tail");
        assert_eq!(text, "Error: connection refused");

        // 左沿完整后缀（≥4 字节）在缓冲开头：整体替换为 ***。
        if let Some(idx) = secret.find("密钥token").or_else(|| secret.find("密钥")) {
            let suffix = &secret[idx..];
            assert!(suffix.len() >= 4);
            let raw = format!("{suffix} handshake failed");
            let red = super::redact_partial_edge_secrets(raw.as_bytes(), &secrets);
            assert_eq!(red.as_slice(), b"*** handshake failed", "secret={secret}");
        }
        if let Some(idx) = secret.find("token") {
            let suffix = &secret[idx..];
            let raw = format!("{suffix} failed");
            let red = super::redact_partial_edge_secrets(raw.as_bytes(), &secrets);
            assert_eq!(red.as_slice(), b"*** failed", "secret={secret}");
        }

        // 缓冲左沿（idx > 0 时跨环形缓冲起点）保留非 ASCII 后缀：直接对环头部切片断言已脱敏。
        if let Some(idx) = secret.find("密钥").filter(|&i| i > 0) {
            let suffix = &secret[idx..];
            let mut tail2 = super::StderrTail::new(secrets.clone());
            tail2.cap = secret.len() + 24;
            tail2.push(secret.as_bytes());
            tail2.push(&vec![b'x'; 24 + idx]);
            let head_bytes: Vec<u8> = {
                let guard = tail2.inner.lock().unwrap_or_else(|e| e.into_inner());
                assert_eq!(guard.len(), tail2.cap);
                guard.iter().take(suffix.len()).copied().collect()
            };
            assert_eq!(
                head_bytes.as_slice(),
                suffix.as_bytes(),
                "setup must place suffix at ring start"
            );
            let red_head = super::redact_partial_edge_secrets(&head_bytes, &secrets);
            assert_eq!(
                red_head.as_slice(),
                b"***",
                "ring-start suffix not redacted: {red_head:?}"
            );
        }
    }

    // 2 字节后缀低于阈值保留原文且不 panic。
    let two_byte_suffix = super::redact_partial_edge_secrets(b"ab tail", &["密钥ab".to_string()]);
    assert_eq!(two_byte_suffix.as_slice(), b"ab tail");
}

#[test]
fn stderr_tail_redacts_edge_fragments_cut_inside_multibyte_char() {
    // 右沿截在多字节字符内部：from_utf8_lossy 前必须已把残缺字节连同前缀替换为 ***。
    let secret = "sk_live_1234567890abcdef密钥";
    let secrets = vec![secret.to_string()];
    let tail = super::StderrTail::new(secrets.clone());
    tail.push(b"token=");
    tail.push(&secret.as_bytes()[..26]); // 24 字节 ASCII + '密' 的前 2 字节
    assert_eq!(tail.text().as_deref(), Some("token=***"));

    // 左沿从多字节字符延续字节开始（非字符边界起点）：按原始字节匹配后缀片段并替换。
    let sb = "密钥token123".as_bytes();
    let mut raw = sb[1..].to_vec();
    raw.extend_from_slice(b" tail");
    let red = super::redact_partial_edge_secrets(&raw, &["密钥token123".to_string()]);
    assert_eq!(red.as_slice(), b"*** tail");

    // 环形缓冲逐出恰好停在多字节字符内部：text() 全链对环起点延续字节片段脱敏。
    let ring_secret = "sk_live_中文token123";
    let rb = ring_secret.as_bytes();
    assert_eq!(rb.len(), 22);
    let cut = 9usize; // '中'（8..11）的第 2 个字节
    let mut ring_tail = super::StderrTail::new(vec![ring_secret.to_string()]);
    ring_tail.cap = 60;
    ring_tail.push(rb);
    ring_tail.push(&vec![b'x'; ring_tail.cap + cut - rb.len()]);
    assert_eq!(
        ring_tail.text(),
        Some(format!("***{}", "x".repeat(60 - (rb.len() - cut))))
    );

    // 左右两段不同 secret 边缘片段相接或区间重叠时，互不干扰锚点且不留未脱敏缝隙。
    let s_a = "alpha_secret_one".to_string();
    let s_b = "beta_secret_two".to_string();
    let a_suf = b"secret_one"; // s_a 后缀 10B
    let b_pre = b"beta_sec"; // s_b 前缀 8B
    let mut touching = a_suf.to_vec();
    touching.extend_from_slice(b_pre); // 18B：左沿 0..10、右沿 10..18 恰好相接
    assert_eq!(
        super::redact_partial_edge_secrets(&touching, &[s_a.clone(), s_b]).as_slice(),
        b"******"
    );

    let s1 = "s1_left_123456".to_string(); // 后缀 "left_123456" 11B
    let s2_overlap = "1234567890_overlap".to_string(); // 前缀 "1234567890" 10B
                                                       // raw = b"left_1234567890"（15B）：左沿 0..11 与右沿 5..15 重叠 6B，并集覆盖整个缓冲。
    let raw_ov = b"left_1234567890".to_vec();
    assert_eq!(raw_ov.len(), 15);
    assert!(s1.as_bytes().ends_with(&raw_ov[..11]));
    assert!(s2_overlap.as_bytes().starts_with(&raw_ov[5..]));
    let red_ov = super::redact_partial_edge_secrets(&raw_ov, &[s1, s2_overlap]);
    assert_eq!(red_ov.as_slice(), b"***");
}

#[tokio::test]
async fn http_inflight_call_abort_aborts_post_and_server_recovers() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let server = MockHttpServer::start_with(
            false,
            false,
            MockHttpBehavior {
                call_delay_ms: 1500,
                ..MockHttpBehavior::default()
            },
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "remote": {
                    "type": "http",
                    "url": server.clean_url(),
                    "startup_timeout_secs": 5
                }
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(10)).await);

        let mgr_task = Arc::clone(&mgr);
        let work_dir = dir.path().to_path_buf();
        let handle = tokio::spawn(async move {
            mgr_task
                .call_tool(
                    "remote",
                    "echo",
                    json!({"text": "slow-abort-me"}),
                    &work_dir,
                    None,
                )
                .await
        });

        assert!(
            poll_until(Duration::from_secs(5), || async {
                server.count_rpc_method("tools/call") >= 1
            })
            .await,
            "first tools/call did not reach mock server"
        );

        handle.abort();
        let _ = handle.await;

        // task.abort() 丢弃 call_tool future -> InFlightRequestGuard/transport 取消 POST -> 服务端看到断连。
        let aborted = poll_until(Duration::from_secs(6), || async {
            server.aborted_post_count() >= 1
        })
        .await;
        assert!(
            aborted,
            "expected in-flight HTTP POST to be aborted by server"
        );

        // 后续新调用仍能成功（服务端未被破坏，池内会话可用或自动重连）。
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            mgr.call_tool(
                "remote",
                "echo",
                json!({"text": "after-abort"}),
                dir.path(),
                None,
            ),
        )
        .await
        .expect("follow-up call timed out")
        .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "http:after-abort");

        mgr.shutdown().await;
    })
    .await
    .expect("HTTP in-flight abort test timed out");
}
