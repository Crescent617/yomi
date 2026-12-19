use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::super::test_support::{find_tool, output_text, write_mcp_servers};
use super::super::{McpManager, McpManagerConfig};

struct HttpReqRecord {
    method: String,
    headers: HashMap<String, String>,
    json: Value,
}

struct MockHttpState {
    requests: StdMutex<Vec<HttpReqRecord>>,
    fail_next_call_with_404: AtomicBool,
}

struct MockHttpServer {
    url: String,
    state: Arc<MockHttpState>,
    task: JoinHandle<()>,
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockHttpServer {
    async fn start(init_as_sse: bool, stateless: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp");
        let state = Arc::new(MockHttpState {
            requests: StdMutex::new(Vec::new()),
            fail_next_call_with_404: AtomicBool::new(false),
        });
        let loop_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&loop_state);
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    handle_http_conn(&mut stream, &st, init_as_sse, stateless),
                )
                .await;
            }
        });
        Self { url, state, task }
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
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn handle_http_conn(
    stream: &mut TcpStream,
    state: &MockHttpState,
    init_as_sse: bool,
    stateless: bool,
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

    if method == "GET" || method == "DELETE" {
        return send_response(stream, "405 Method Not Allowed", "text/plain", &[], b"").await;
    }
    if method != "POST" {
        return send_response(stream, "405 Method Not Allowed", "text/plain", &[], b"").await;
    }

    let has_id = json_body.get("id").is_some_and(|v| !v.is_null());
    if !has_id {
        return send_response(stream, "202 Accepted", "application/json", &[], b"").await;
    }

    let id = json_body["id"].clone();
    let rpc_method = json_body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("");

    if rpc_method == "tools/call" && state.fail_next_call_with_404.swap(false, Ordering::SeqCst) {
        return send_response(
            stream,
            "404 Not Found",
            "application/json",
            &[],
            b"{\"error\":\"session expired\"}",
        )
        .await;
    }

    let mut extra_headers: Vec<(String, String)> = Vec::new();
    let response = match rpc_method {
        "initialize" => {
            if !stateless {
                extra_headers.push(("Mcp-Session-Id".to_string(), "test-session-1".to_string()));
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": { "tools": { "listChanged": true } },
                    "serverInfo": { "name": "http-mock", "version": "2.1" },
                    "instructions": "HTTP mock instructions"
                }
            })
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
    let content_type = if is_init && !init_as_sse {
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
    send_response(stream, "200 OK", content_type, &header_refs, &body).await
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
            &dir.path().join("mcp.json"),
            json!({
                "remote": {
                    "type": "http",
                    "url": server.url,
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(10)).await);

        let echo = find_tool(&mgr, "mcp__remote__echo").expect("http echo tool");
        assert_eq!(echo.desc(), "http echo");
        assert_eq!(echo.namespace().unwrap().name, "mcp__remote".to_string());
        assert!(echo.namespace().unwrap().description.as_deref() == Some("HTTP mock instructions"));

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

        // HTTP 连接跨不同 working_dir 共享同一池实例。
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

        // 独立 test_server 不替换池内连接。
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
            server.records().iter().any(|(m, _, _)| m == "DELETE"),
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
            &dir.path().join("mcp.json"),
            json!({
                "remote": { "url": server.url, "exposure": "direct" }
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(mgr.wait_initial_catalog(Duration::from_secs(10)).await);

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
    tokio::time::timeout(Duration::from_secs(15), async {
        let server = MockHttpServer::start(false, false).await;
        let dir = tempfile::tempdir().unwrap();
        write_mcp_servers(
            &dir.path().join("mcp.json"),
            json!({ "remote": { "type": "http", "url": server.url } }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(mgr.wait_initial_catalog(Duration::from_secs(10)).await);

        let init_before = server.count_rpc_method("initialize");
        let calls_before = server.count_rpc_method("tools/call");
        assert_eq!(init_before, 1);

        server
            .state
            .fail_next_call_with_404
            .store(true, Ordering::SeqCst);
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
        assert_eq!(server.count_rpc_method("tools/call"), calls_before + 1);
        assert_eq!(
            server.count_rpc_method("initialize"),
            init_before,
            "session recovery must not reinitialize/retry"
        );

        // 下一次新调用（非自动重试）仍可正常使用原会话。
        let out = echo
            .exec(
                json!({"text": "next-call"}),
                super::super::test_support::test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(output_text(&out), "http:next-call");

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
            &dir.path().join("mcp.json"),
            json!({
                "bad": {
                    "url": closed_url,
                    "startup_timeout_secs": 2,
                    "headers": { "Authorization": "Bearer test-token" }
                },
                "good": { "url": healthy.url }
            }),
        );
        let mgr = McpManager::with_config(
            McpManagerConfig {
                config_path: dir.path().join("mcp.json"),
                auto_retry_delays: Vec::new(),
                ..McpManagerConfig::default()
            },
            dir.path().to_path_buf(),
        );
        mgr.start();
        assert!(mgr.wait_initial_catalog(Duration::from_secs(10)).await);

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
            &dir.path().join("mcp.json"),
            serde_json::json!({
                "srv": {"url": "https://example.com/mcp", "protocol": proto}
            }),
        );
        let snap = read_config_file(&dir.path().join("mcp.json"), dir.path()).unwrap();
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
