//! Wire round-trip test: exercises the favorite methods through
//! `RemoteKernel` (IPC client) → transport → dispatcher → `Kernel`,
//! the same path the GUI uses.

use crate::client::{KernelApi, RemoteKernel};
use crate::config::Config;
use crate::storage::AddFavoriteInput;
use crate::types::{MessageId, SessionId};
use std::sync::Arc;
use tempfile::TempDir;

/// 绑一个 ws 监听器（端口 0 由内核分配），返回读回实际端口后的地址。
async fn bind_ws(
    auth: Option<crate::transport::AuthVerifier>,
) -> (crate::transport::SocketAddr, crate::transport::Listener) {
    let listener = crate::transport::bind(
        &crate::transport::SocketAddr::Ws("127.0.0.1:0".into()),
        auth,
    )
    .await
    .unwrap();
    let port = listener.local_addr().unwrap().port();
    (
        crate::transport::SocketAddr::Ws(format!("127.0.0.1:{port}")),
        listener,
    )
}

/// 夹具监听地址按平台收敛：unix 用 `<tmp>/daemon.sock`（bind 前即知
/// 地址）；其余平台用 ws，端口 0 由内核分配、bind 后读回实际端口
/// （transport 的 ws 路径支持端口 0 与 `Listener::local_addr` 读回）。
async fn bind_platform(
    tmp: &std::path::Path,
) -> (crate::transport::SocketAddr, crate::transport::Listener) {
    #[cfg(unix)]
    {
        let addr = crate::transport::SocketAddr::Unix(tmp.join("daemon.sock"));
        let listener = crate::transport::bind(&addr, None).await.unwrap();
        (addr, listener)
    }
    #[cfg(not(unix))]
    {
        let _ = tmp;
        bind_ws(None).await
    }
}

async fn setup_with_restart_tx(
    restart_tx: Option<tokio::sync::mpsc::Sender<()>>,
) -> (
    RemoteKernel,
    Arc<crate::kernel::Kernel>,
    TempDir,
    tokio_util::sync::CancellationToken,
) {
    let tmp = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Config::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let server = crate::server::KernelServer::with_lifecycle(Arc::clone(&kernel), restart_tx);
    server.start(&config).await;
    let (addr, listener) = bind_platform(tmp.path()).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve(vec![listener], serve_shutdown).await;
    });
    let client = RemoteKernel::connect(&addr).await.unwrap();
    (client, kernel, tmp, shutdown)
}

async fn setup() -> (RemoteKernel, TempDir, tokio_util::sync::CancellationToken) {
    let (client, _kernel, tmp, shutdown) = setup_with_restart_tx(None).await;
    (client, tmp, shutdown)
}

fn make_input() -> AddFavoriteInput {
    AddFavoriteInput {
        session_id: SessionId::new(),
        message_id: MessageId::new(),
        session_title: Some("Wire test".to_string()),
        content: "hello **wire**".to_string(),
        note: None,
        message_created_at: None,
    }
}

#[tokio::test]
async fn test_favorites_wire_round_trip() {
    let (client, _tmp, shutdown) = setup().await;
    let input = make_input();

    // add
    let added = client.add_favorite(input.clone()).await.unwrap();
    assert!(added.id.starts_with("fav_"));
    assert_eq!(added.content, "hello **wire**");
    assert_eq!(added.session_title.as_deref(), Some("Wire test"));

    // list + search
    let list = client.list_favorites(None, 10, 0).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, added.id);
    let search = client
        .list_favorites(Some("wire".to_string()), 10, 0)
        .await
        .unwrap();
    assert_eq!(search.len(), 1);

    // update note
    client
        .update_favorite_note(&added.id, Some("noted".to_string()))
        .await
        .unwrap();
    let list = client.list_favorites(None, 10, 0).await.unwrap();
    assert_eq!(list[0].note.as_deref(), Some("noted"));

    // remove by message
    client
        .remove_favorite_by_message(&input.session_id, &input.message_id)
        .await
        .unwrap();
    assert!(client.list_favorites(None, 10, 0).await.unwrap().is_empty());

    // remove by id
    let added = client.add_favorite(input).await.unwrap();
    client.remove_favorite(&added.id).await.unwrap();
    assert!(client.list_favorites(None, 10, 0).await.unwrap().is_empty());

    shutdown.cancel();
}

#[tokio::test]
async fn test_config_wire_round_trip() {
    let root = TempDir::new().unwrap();
    let config_path = root.path().join("config.toml");
    let original = "max_checkpoints = 7\n";
    std::fs::write(&config_path, original).unwrap();
    // 读写盘都走 ConfigStore 的路径（单点事实源）：用 YOMI_CONFIG
    // 把 store 路径指到临时文件。进程级 env 与其它测试组共用一把锁
    // （build_kernel 期间持有即可——store 路径在构建时定格）。
    let (client, _kernel, _socket_dir, shutdown) = {
        let _guard = crate::config::env_test_lock();
        let _env = crate::config::EnvGuard::set("YOMI_CONFIG", &config_path);
        setup_with_restart_tx(None).await
    };

    let config = client.get_config().await.unwrap();
    assert_eq!(config.content, original);
    assert_eq!(config.path, config_path.to_string_lossy());
    assert!(config.full_config.contains("max_checkpoints = 7"));

    let updated = "max_checkpoints = 9\n";
    client.set_config(updated.to_string()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), updated);
    assert_eq!(client.get_config().await.unwrap().content, updated);

    let error = client
        .set_config("auto_approve = \"unsupported\"\n".to_string())
        .await
        .expect_err("invalid config should fail");
    assert!(error.to_string().contains("Invalid TOML"));
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), updated);

    shutdown.cancel();
}

#[tokio::test]
async fn test_get_rules_wire_round_trip() {
    let (client, tmp, shutdown) = setup().await;
    let sid = SessionId::new();

    // No files and no chat binding: every layer is absent.
    let rules = client.get_session_rules(&sid).await.unwrap();
    assert_eq!(rules.chat_id, None);
    assert_eq!(rules.channel_rules, None);
    assert_eq!(rules.session_rules, None);

    // Session rules file: verbatim (trimmed) content round-trips.
    let dir = tmp.path().join("sessions").join("rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.md", sid.0)), "只回答本话题。\n").unwrap();
    let rules = client.get_session_rules(&sid).await.unwrap();
    assert_eq!(rules.session_rules.as_deref(), Some("只回答本话题。"));

    // An unsafe id never resolves to a file (same guard as the prompt
    // injection path).
    let evil = SessionId::from("../etc/passwd".to_string());
    let rules = client.get_session_rules(&evil).await.unwrap();
    assert_eq!(rules.session_rules, None);

    shutdown.cancel();
}

#[tokio::test]
async fn test_restart_wire_request() {
    let (restart_tx, mut restart_rx) = tokio::sync::mpsc::channel(1);
    let (mut client, _kernel, _tmp, shutdown) = setup_with_restart_tx(Some(restart_tx)).await;
    // 生产默认 90s（罩慢 wind-down）；测试 server 故意不替换实例，
    // 收紧让第一次轮询迭代后直接走 Err 臂。
    client.restart_instance_timeout = std::time::Duration::from_secs(1);

    let call = tokio::spawn(async move { client.restart().await });
    tokio::time::timeout(std::time::Duration::from_secs(1), restart_rx.recv())
        .await
        .expect("restart request timeout")
        .expect("restart channel closed");
    shutdown.cancel();
    let result = call.await.unwrap();
    assert!(result.is_err(), "test server is intentionally not replaced");
}

#[tokio::test]
async fn test_hello_reports_daemon_version() {
    let (client, _tmp, shutdown) = setup().await;
    let version = client.server_version().await.unwrap();
    assert_eq!(version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    shutdown.cancel();
}

#[tokio::test]
async fn test_agent_templates_wire_round_trip() {
    use crate::agent_tmpl::{TemplateScope, TemplateSource};

    let (client, tmp, shutdown) = setup().await;

    // builtin floor is visible without any session context
    let list = client.list_agent_templates(None).await.unwrap();
    assert!(list
        .iter()
        .any(|t| t.name == "planner" && t.source == TemplateSource::Builtin));

    // save global → listed with effective body, file on disk
    client
        .save_agent_template(None, TemplateScope::Global, "wire-role", "# Wire\nbody")
        .await
        .unwrap();
    let list = client.list_agent_templates(None).await.unwrap();
    let t = list.iter().find(|t| t.name == "wire-role").unwrap();
    assert_eq!(t.source, TemplateSource::Global);
    assert_eq!(t.body, "# Wire\nbody");
    assert!(tmp.path().join("agents/wire-role/ROLE.md").exists());

    // override builtin, then delete → builtin restored
    client
        .save_agent_template(None, TemplateScope::Global, "planner", "custom")
        .await
        .unwrap();
    let list = client.list_agent_templates(None).await.unwrap();
    assert_eq!(
        list.iter().find(|t| t.name == "planner").unwrap().source,
        TemplateSource::Global
    );
    client
        .delete_agent_template(None, TemplateScope::Global, "planner")
        .await
        .unwrap();
    let list = client.list_agent_templates(None).await.unwrap();
    assert_eq!(
        list.iter().find(|t| t.name == "planner").unwrap().source,
        TemplateSource::Builtin
    );

    // invalid name rejected; workspace scope needs a session context
    assert!(client
        .save_agent_template(None, TemplateScope::Global, "../bad", "x")
        .await
        .is_err());
    assert!(client
        .save_agent_template(None, TemplateScope::Workspace, "ws-role", "x")
        .await
        .is_err());
    // 快速失败且带明确原因：若服务端挂起，client 只会拿到 RPC 超时
    // 的泛化错误——那意味着响应丢失（SessionError::Other 曾因 serde
    // internally-tagged newtype 无法序列化而 panic 丢响应，见
    // types/mod.rs SessionError::Other 注释），不许多熬到超时。
    let err = client
        .save_agent_template(None, TemplateScope::Workspace, "ws-role", "x")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("session context"),
        "应秒回带原因的 session 错误，而不是超时泛化: {err}"
    );
    // invalid Jinja syntax rejected at save time, not deferred to spawn
    assert!(client
        .save_agent_template(
            None,
            TemplateScope::Global,
            "bad-jinja",
            "{% if is_sub_agent %}unclosed",
        )
        .await
        .is_err());

    shutdown.cancel();
}

// ── Socket auth over ws (RemoteKernel token propagation) ────────────────

async fn setup_ws_auth(
    password: &str,
) -> (
    crate::transport::SocketAddr,
    TempDir,
    tokio_util::sync::CancellationToken,
) {
    let tmp = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Config::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let server = crate::server::KernelServer::with_lifecycle(kernel, None);
    server.start(&config).await;
    let auth = Some(crate::transport::auth_verifier(
        &crate::transport::hash_password(password),
    ));
    let (addr, listener) = bind_ws(auth).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve(vec![listener], serve_shutdown).await;
    });
    (addr, tmp, shutdown)
}

#[tokio::test]
async fn test_remote_kernel_connect_with_auth() {
    let (addr, _tmp, shutdown) = setup_ws_auth("pw-123").await;

    // Correct token: handshake + Hello succeed, kernel is usable.
    let client = RemoteKernel::connect_with_auth(&addr, Some("pw-123".to_string()))
        .await
        .unwrap();
    client.check_ready().await.unwrap();

    // Wrong / missing tokens are rejected during the ws handshake.
    for token in [Some("nope".to_string()), None] {
        let err = RemoteKernel::connect_with_auth(&addr, token)
            .await
            .err()
            .expect("connection should have been rejected");
        assert!(
            err.to_string().contains("socket auth failed"),
            "unexpected error: {err}"
        );
    }

    shutdown.cancel();
}

/// Receive frames until the response for `want_id` arrives, skipping
/// anything else the server may push in between.
async fn recv_response(r: &mut crate::transport::ReadHalf, want_id: u64) -> crate::wire::RespBody {
    loop {
        let msg = crate::transport::recv_frame(r).await.unwrap();
        if let crate::wire::WireMsg::Response { id, body } = msg {
            if id == want_id {
                return body;
            }
        }
    }
}

/// Write a hand-rolled request frame — used to put methods on the wire
/// that the local `ReqMethod` schema does not know. Flushes: the ws
/// `WriteHalf` buffers until flush (same discipline as `send_frame`).
async fn send_raw(w: &mut crate::transport::WriteHalf, payload: &[u8]) {
    use tokio::io::AsyncWriteExt;
    w.write_all(&(payload.len() as u32).to_be_bytes())
        .await
        .unwrap();
    w.write_all(payload).await.unwrap();
    w.flush().await.unwrap();
}

#[tokio::test]
async fn test_unknown_method_gets_per_call_error_and_connection_survives() {
    let (addr, _tmp, shutdown) = setup_ws_auth("pw-123").await;
    let stream = crate::transport::connect_with_token(&addr, Some("pw-123"))
        .await
        .unwrap();
    let (mut r, mut w) = stream.into_split();

    // A "newer client's" call the local schema does not know: per-call
    // unsupported_method error — not a dropped connection.
    send_raw(
        &mut w,
        br#"{"type":"request","id":1,"method":{"fs_teleport":{"path":"/tmp"}}}"#,
    )
    .await;
    let crate::wire::RespBody::Err { error } = recv_response(&mut r, 1).await else {
        panic!("expected error body");
    };
    assert_eq!(error.code, "unsupported_method");
    assert!(error.message.contains("fs_teleport"), "{}", error.message);

    // The same connection still serves real requests, and Hello
    // advertises the compatibility window.
    send_raw(&mut w, br#"{"type":"request","id":2,"method":"hello"}"#).await;
    let crate::wire::RespBody::Ok { result } = recv_response(&mut r, 2).await else {
        panic!("expected ok body");
    };
    assert_eq!(
        result.get("proto").and_then(|v| v.as_u64()),
        Some(u64::from(crate::wire::WIRE_PROTOCOL_VERSION))
    );
    assert_eq!(
        result.get("min_proto").and_then(|v| v.as_u64()),
        Some(u64::from(crate::wire::WIRE_MIN_COMPATIBLE_VERSION))
    );

    shutdown.cancel();
}

#[tokio::test]
async fn test_fs_methods_wire_round_trip() {
    use base64::Engine as _;

    let (addr, _tmp, shutdown) = setup_ws_auth("pw-123").await;
    let client = RemoteKernel::connect_with_auth(&addr, Some("pw-123".to_string()))
        .await
        .unwrap();

    // create_dir → write → stat → list → read：serde 形状、分发与
    // fs_body 错误码映射的全链路覆盖（真实 ws 连接）。
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("sub");
    let dir_str = dir.to_string_lossy().into_owned();
    client.fs_create_dir(dir_str.clone(), true).await.unwrap();

    let file = dir.join("hello.txt").to_string_lossy().into_owned();
    let b64 = base64::engine::general_purpose::STANDARD.encode("hello fs");
    let outcome = client
        .fs_write_file(file.clone(), b64.clone(), false, None)
        .await
        .unwrap();
    assert_eq!(outcome.size, 8);

    let st = client.fs_stat(file.clone()).await.unwrap();
    assert!(st.exists);
    assert_eq!(st.size, 8);

    let listing = client.fs_list_dir(Some(dir_str)).await.unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].name, "hello.txt");

    let bytes = client.fs_read_file(file, None, None).await.unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&bytes.data_base64)
            .unwrap(),
        b"hello fs"
    );

    // 错误码过 wire：对目录路径写入 → fs_is_directory（client 目前把
    // code 压进 message 文本，见 FsError 的注释）。
    let err = client
        .fs_write_file(
            tmp.path().join("sub").to_string_lossy().into_owned(),
            b64,
            false,
            None,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("fs_is_directory"), "{err}");

    shutdown.cancel();
}

#[tokio::test]
async fn test_consecutive_undecodable_frames_drop_the_connection() {
    let (addr, _tmp, shutdown) = setup_ws_auth("pw-123").await;
    let stream = crate::transport::connect_with_token(&addr, Some("pw-123"))
        .await
        .unwrap();
    let (mut r, mut w) = stream.into_split();

    let garbage = b"this is not a wire frame";
    // Up to the limit the connection tolerates garbage (no request id
    // to salvage → skip), and a valid frame resets the streak.
    for _ in 0..crate::wire::MAX_CONSECUTIVE_UNDECODABLE_FRAMES {
        send_raw(&mut w, garbage).await;
    }
    send_raw(&mut w, br#"{"type":"request","id":1,"method":"hello"}"#).await;
    let crate::wire::RespBody::Ok { .. } = recv_response(&mut r, 1).await else {
        panic!("expected ok body");
    };

    // One full streak with no valid frame in between drops the connection.
    for _ in 0..=crate::wire::MAX_CONSECUTIVE_UNDECODABLE_FRAMES {
        send_raw(&mut w, garbage).await;
    }
    // 服务端关闭有延迟：先到的可能是 keepalive 的 Ping，跳过它再等关闭
    // （满载时 ping 与关闭的先后本就不定，断言不该依赖这个顺序）。
    let err = loop {
        match crate::transport::recv_frame(&mut r).await {
            Err(err) => break err,
            Ok(crate::wire::WireMsg::Ping) => continue,
            Ok(other) => panic!("expected the connection to close, got {other:?}"),
        }
    };
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
        ),
        "unexpected error kind: {err:?}"
    );

    shutdown.cancel();
}

#[tokio::test]
async fn test_serve_accepts_connections_on_all_listeners() {
    let tmp = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Config::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let server = crate::server::KernelServer::with_lifecycle(kernel, None);
    server.start(&config).await;

    // 门组合按平台选：unix 下一扇 unix 门加一扇 ws 门；其余平台两扇
    // 都是 ws 门。断言的是「serve 接受所有门」，与传输类型无关。
    #[cfg(unix)]
    let (addrs, listeners) = {
        let unix_addr = crate::transport::SocketAddr::Unix(tmp.path().join("daemon.sock"));
        let unix_listener = crate::transport::bind(&unix_addr, None).await.unwrap();
        let (ws_addr, ws_listener) = bind_ws(None).await;
        (vec![unix_addr, ws_addr], vec![unix_listener, ws_listener])
    };
    #[cfg(not(unix))]
    let (addrs, listeners) = {
        let (addr_a, listener_a) = bind_ws(None).await;
        let (addr_b, listener_b) = bind_ws(None).await;
        (vec![addr_a, addr_b], vec![listener_a, listener_b])
    };

    let shutdown = tokio_util::sync::CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve(listeners, serve_shutdown).await;
    });

    // Every bound door accepts and serves its own client.
    for addr in &addrs {
        let client = RemoteKernel::connect(addr).await.unwrap();
        client.check_ready().await.unwrap();
    }

    // After shutdown both doors stop accepting.
    shutdown.cancel();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    for addr in &addrs {
        assert!(
            RemoteKernel::connect(addr).await.is_err(),
            "{addr} still accepting after shutdown"
        );
    }
}

#[tokio::test]
async fn test_set_channel_watch_without_channels() {
    let (client, _tmp, shutdown) = setup().await;
    let err = client
        .set_channel_watch(None, None, "oc_x".to_string(), None)
        .await
        .expect_err("no channels configured must error");
    assert!(
        err.to_string().contains("no channels are running"),
        "unexpected error: {err}"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn test_session_context_window_wire_round_trip() {
    let (client, _tmp, shutdown) = setup().await;
    let sid = client
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: None,
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    // 默认：无覆盖，生效值 == 模型默认。
    let info = client.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, None);
    assert_eq!(info.effective, info.model_default);

    // 设置 → 读回 override；`override` 字段名经 JSON rename 往返无损。
    client
        .set_session_context_window(&sid, Some(400_000))
        .await
        .unwrap();
    let info = client.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, Some(400_000));
    assert_eq!(info.effective, 400_000);

    // 清除 → 回落默认。
    client.set_session_context_window(&sid, None).await.unwrap();
    let info = client.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, None);
    assert_eq!(info.effective, info.model_default);

    shutdown.cancel();
}

/// intake 闸（关停第①步）的 RPC 面：闸关闭后，起 run 类方法
/// （`SendMessage` / `Command`）被明确拒绝为 `shutting_down`，而不是
/// 静默接受后在 teardown 里丢失。
#[tokio::test]
async fn run_starting_methods_rejected_after_intake_close() {
    let tmp = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Config::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let kernel_handle = std::sync::Arc::clone(&kernel);
    let server = crate::server::KernelServer::with_lifecycle(kernel, None);
    server.start(&config).await;
    let (addr, listener) = bind_platform(tmp.path()).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    tokio::spawn({
        let serve_shutdown = shutdown.clone();
        async move {
            let _ = server.serve(vec![listener], serve_shutdown).await;
        }
    });
    let client = RemoteKernel::connect(&addr).await.unwrap();

    let sid = client
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    kernel_handle.intake_token().cancel();
    assert!(!kernel_handle.intake_open());

    let err = client
        .send_message(
            &sid,
            vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
        )
        .await
        .expect_err("SendMessage must be rejected once intake is closed");
    assert!(
        err.to_string().contains("shutting_down"),
        "unexpected error: {err}"
    );

    let err = client
        .cancel(&sid)
        .await
        .expect_err("Command must be rejected once intake is closed");
    assert!(
        err.to_string().contains("shutting_down"),
        "unexpected error: {err}"
    );

    shutdown.cancel();
}

#[tokio::test]
async fn test_btw_wire_round_trip() {
    let (client, _tmp, shutdown) = setup().await;
    let sid = SessionId::new();
    let mut sub = client.subscribe_session_events(&sid, None).await.unwrap();

    // ack 返回 request_id；客户端自带 id 时原样生效。
    let rid = client
        .btw(&sid, "刚才那个变量叫什么？".to_string(), None)
        .await
        .unwrap();
    assert!(rid.as_str().starts_with("btw_"));

    // 测试内核没有配置 API key：agent 解析到 NoKeyProvider / 无模型，
    // 事件契约必然是 Start → Done(Error)（且不落盘任何消息）。
    let mut saw_start = false;
    let reason = loop {
        let item = tokio::time::timeout(std::time::Duration::from_secs(15), sub.recv())
            .await
            .expect("btw event timed out")
            .expect("event stream ended");
        let crate::event::Event::Btw(ev) = item.1.event else {
            continue;
        };
        match ev {
            crate::event::BtwEvent::Start { request_id } => {
                assert_eq!(request_id, rid);
                saw_start = true;
            }
            crate::event::BtwEvent::Delta { .. } => {}
            crate::event::BtwEvent::Done { request_id, reason } => {
                assert_eq!(request_id, rid);
                break reason;
            }
        }
    };
    assert!(saw_start, "Start must precede Done even on the error path");
    assert!(matches!(reason, crate::event::BtwEndReason::Error(_)));
    shutdown.cancel();
}

/// review S3：YOMI_CONFIG 指向不存在的文件时，get/set 必须走同一条
/// 路径（store.path() 单点事实源）——旧的 GetConfig 走 server 侧
/// config_path/write_path 链，会出现「set 写 A、get 读 B」。
#[tokio::test]
async fn test_config_get_set_share_store_path_when_file_missing() {
    let root = TempDir::new().unwrap();
    // 刻意不创建文件：YOMI_CONFIG 指向不存在的目标。
    let config_path = root.path().join("config.toml");
    let (client, _kernel, _socket_dir, shutdown) = {
        let _guard = crate::config::env_test_lock();
        let _env = crate::config::EnvGuard::set("YOMI_CONFIG", &config_path);
        setup_with_restart_tx(None).await
    };

    // set 写入 store 路径（文件此前不存在）。
    let content = "max_checkpoints = 3\n";
    client.set_config(content.to_string()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), content);

    // get 读同一路径：路径字段与内容都指向 YOMI_CONFIG。
    let config = client.get_config().await.unwrap();
    assert_eq!(config.path, config_path.to_string_lossy());
    assert_eq!(config.content, content);

    shutdown.cancel();
}

/// review S1：reload 走独立长超时（RELOAD_CLIENT_TIMEOUT，覆盖配置锁、
/// 两轮收敛与 MCP 热更）——channel reconcile 的探活/stop 串行叠加可超通用 RPC
/// 超时（30s），通用超时会报「失败」而 daemon 持锁继续落定。
/// 用 reload_lock 人为压住服务端 reload，验证 reload 的响应预算
/// 来自自有字段而非通用超时。
#[tokio::test]
async fn test_reload_uses_its_own_rpc_timeout() {
    let root = TempDir::new().unwrap();
    let config_path = root.path().join("config.toml");
    // 整个测试持有 env 锁：reload 的 parse_effective_config 会读进程
    // env（YOMI_DATA_DIR 等），且 store 路径必须指向受控文件——不能
    // 让 reload 读到开发者真实的 ~/.yomi/config.toml。
    let _guard = crate::config::env_test_lock();
    let _env = crate::config::EnvGuard::set("YOMI_CONFIG", &config_path);
    // 隔离宿主进程带进来的 YOMI_DATA_DIR override：data_dir 必须
    // 来自文件，才能与启动快照一致（reload 无变化短路）。
    let _data_dir_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let (mut client, kernel, tmp, shutdown) = setup_with_restart_tx(None).await;
    // 盘上内容与启动快照一致（data_dir 同 build）→ reload 无变化短路。
    std::fs::write(
        &config_path,
        format!("data_dir = \"{}\"\n", tmp.path().display()),
    )
    .unwrap();

    assert!(
        client.reload_timeout > std::time::Duration::from_secs(30),
        "reload budget must exceed the generic RPC timeout (30s)"
    );

    // 压住 reload_lock：服务端 reload 阻塞到 guard 释放。
    let store = kernel.config_store();
    let guard = store.reload_lock().await;

    // 自有预算收紧到 1s：必须等满预算才超时（证明 reload 用的是
    // 这个字段，而不是共享的 30s 常量）。
    client.reload_timeout = std::time::Duration::from_secs(1);
    let started = std::time::Instant::now();
    let err = client
        .reload()
        .await
        .expect_err("reload blocked on the lock must time out");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(1),
        "reload must wait out its own budget, got {:?}",
        started.elapsed()
    );
    assert!(
        err.to_string().contains("timed out"),
        "expected an RPC timeout, got: {err}"
    );
    drop(guard);

    // 超时只影响那一次调用：锁释放后 reload 正常完成。
    let resp = client.reload().await.unwrap();
    assert_eq!(resp["changed"], false);

    shutdown.cancel();
}

/// 账本的六个方法各自往返一次：类型、编号、错误路径都是 wire 上真正跑的
/// 那份（dispatcher ↔ client），不是各自拼的匿名结构体。
#[tokio::test]
async fn test_task_wire_round_trip() {
    use crate::storage::{LogAuthor, TaskFilter};
    use crate::tasks::{NewTask, StatusChange};

    let (client, _tmp, shutdown) = setup().await;

    let task = client
        .task_create(NewTask {
            title: "巡检".into(),
            body: "正文".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(task.id.0 > 0, "编号由库分配");

    let listed = client
        .task_list(TaskFilter {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].task.id, task.id);
    assert!(!listed[0].running);
    assert_eq!(listed[0].last_turn, None);

    let detail = client.task_show(&task.id).await.unwrap();
    assert_eq!(detail.task.title, "巡检");
    assert!(detail.children.is_empty());
    assert_eq!(detail.turns, 0);

    // agent 写的评论只记账（旧客户端只传 author、未传 caller_session_id）。
    let commented = client
        .task_comment(
            &task.id,
            crate::tasks::CommentInput {
                body: "跑完一半".into(),
                caller: crate::tasks::Caller {
                    session_id: None,
                    fallback_author: Some(LogAuthor::Agent),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(commented.status, crate::storage::TaskStatus::Open);

    let done = client
        .task_status(
            &task.id,
            StatusChange::Done {
                note: Some("好了".into()),
            },
            crate::tasks::Caller {
                session_id: None,
                fallback_author: Some(LogAuthor::Human),
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, crate::storage::TaskStatus::Done);

    let detail = client.task_show(&task.id).await.unwrap();
    assert_eq!(detail.log[0].reason.as_deref(), Some("done"));
    assert_eq!(detail.log[0].body, "好了");
    assert!(!detail.running);

    // 会话不存在回 `null`，不能回一份空清单让人以为「没在跑任务」。
    assert_eq!(
        client.tasks_of_session(&SessionId::new()).await.unwrap(),
        None
    );

    shutdown.cancel();
}

/// 新客户端经 wire 传 `caller_session_id`：creator 落库、assignee 普通评论
/// 只落账不推送、creator 评论直接带任务 origin `Steer` 给 assignee、
/// `update` 也按会话记为 agent。
#[tokio::test]
async fn test_task_caller_wire_round_trip() {
    use crate::agent::AgentInput;
    use crate::kernel::CreateSessionInput;
    use crate::storage::{LogAuthor, SessionOrigin};
    use crate::tasks::{Caller, CommentInput, NewTask, TaskEdit};
    use crate::types::InputOrigin;

    let (client, kernel, _tmp, shutdown) = setup_with_restart_tx(None).await;
    async fn new_session(client: &RemoteKernel) -> SessionId {
        client
            .create_session(CreateSessionInput {
                origin: SessionOrigin::User,
                project_id: None,
                working_dir: None,
                auto_approve_level: None,
                tool_blocklist: Vec::new(),
                model_key: None,
                context_window: None,
            })
            .await
            .unwrap()
    }
    let creator = new_session(&client).await;
    let assignee = new_session(&client).await;
    let mut rx = kernel.test_input_bus().subscribe_all();
    async fn recv_input(
        rx: &mut crate::comms::input_bus::InputBusSubscriber,
    ) -> (SessionId, crate::agent::AgentInput) {
        tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("input published within 2s")
            .expect("input bus open")
    }

    let task = client
        .task_create(NewTask {
            title: "派单".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.creator_session_id.as_ref(), Some(&creator));
    let (sid, input) = recv_input(&mut rx).await;
    assert_eq!(sid, assignee);
    assert!(matches!(input, AgentInput::User { .. }));

    client
        .task_comment(
            &task.id,
            CommentInput {
                body: "请确认口径".into(),
                caller: Caller::from_session(Some(assignee.clone())),
            },
        )
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
            .await
            .is_err(),
        "assignee 普通评论只落账，不向 owner 推送 Steer"
    );
    let detail = client.task_show(&task.id).await.unwrap();
    assert!(detail
        .log
        .iter()
        .any(|e| { e.kind == crate::storage::LogKind::Comment && e.body == "请确认口径" }));

    client
        .task_comment(
            &task.id,
            CommentInput {
                body: "用 mock".into(),
                caller: Caller::from_session(Some(creator.clone())),
            },
        )
        .await
        .unwrap();
    let (sid, input) = recv_input(&mut rx).await;
    assert_eq!(sid, assignee);
    assert!(matches!(
        input,
        AgentInput::Steer {
            origin: Some(InputOrigin::Task { task_id, .. }),
            ..
        } if task_id == task.id
    ));

    client
        .task_update(
            &task.id,
            TaskEdit {
                title: Some("新标题".into()),
                body: None,
            },
            Caller::from_session(Some(creator)),
        )
        .await
        .unwrap();
    let detail = client.task_show(&task.id).await.unwrap();
    assert!(detail
        .log
        .iter()
        .any(|e| { e.kind == crate::storage::LogKind::Edit && e.author == LogAuthor::Agent }));

    shutdown.cancel();
}

/// `owner_session_id` 与 `review` / `set-owner` 经真实 wire 往返：防止 remote client
/// 字段映射漏接而 service/sqlite 单测全绿的盲区。
#[tokio::test]
async fn test_task_owner_and_review_wire_round_trip() {
    use crate::kernel::CreateSessionInput;
    use crate::storage::{SessionOrigin, TaskStatus};
    use crate::tasks::{Caller, NewTask, StatusChange};

    let (client, _kernel, _tmp, shutdown) = setup_with_restart_tx(None).await;
    async fn new_session(client: &RemoteKernel) -> SessionId {
        client
            .create_session(CreateSessionInput {
                origin: SessionOrigin::User,
                project_id: None,
                working_dir: None,
                auto_approve_level: None,
                tool_blocklist: Vec::new(),
                model_key: None,
                context_window: None,
            })
            .await
            .unwrap()
    }
    let creator = new_session(&client).await;
    let assignee = new_session(&client).await;
    let owner = new_session(&client).await;

    // TaskCreate 带 owner_session_id 往返。
    let task = client
        .task_create(NewTask {
            title: "带 owner".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.owner_session_id.as_ref(), Some(&owner));
    assert_eq!(task.creator_session_id.as_ref(), Some(&creator));

    // TaskStatus "review" 字符串与 owner_session_missing / resolved_owner 字段往返。
    let reviewed = client
        .task_status(
            &task.id,
            StatusChange::Review {
                note: Some("交件说明".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    assert_eq!(reviewed.status, TaskStatus::Review);
    let detail = client.task_show(&task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Review);
    assert!(!detail.owner_session_missing);
    assert_eq!(detail.resolved_owner_session_id.as_ref(), Some(&owner));
    assert_eq!(detail.task.effective_owner(), Some(&owner));

    // TaskSetOwner 改派与 --clear（None）往返，以及空白 owner 明确报错。
    let changed = client
        .task_set_owner(
            &task.id,
            Some(creator.clone()),
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    assert_eq!(changed.owner_session_id.as_ref(), Some(&creator));

    let err = client
        .task_set_owner(
            &task.id,
            Some(SessionId::from("   ")),
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .expect_err("空白 owner 应报错")
        .to_string();
    assert!(err.contains("must not be empty"), "{err}");

    let cleared = client
        .task_set_owner(&task.id, None, Caller::from_session(Some(creator.clone())))
        .await
        .unwrap();
    assert_eq!(cleared.owner_session_id, None);

    // owner 验收 done，再由人（caller_session_id = None）带原因 status open 重开。
    client
        .task_status(
            &task.id,
            StatusChange::Done {
                note: Some("验收".into()),
            },
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    let reopened = client
        .task_status(
            &task.id,
            StatusChange::Open {
                note: Some("人要求返工".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(reopened.status, TaskStatus::Open);

    // 失效 caller_session_id 经 wire 返回错误而非当 Human 放行。
    let err = client
        .task_status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(SessionId::new())),
        )
        .await
        .expect_err("失效 caller session 报错")
        .to_string();
    assert!(err.contains("does not exist"), "{err}");

    shutdown.cancel();
}

struct StubChannelAdapter;

#[async_trait::async_trait]
impl crate::channels::PlatformAdapter for StubChannelAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true
    }

    async fn run_receiver(
        &self,
        _incoming: tokio::sync::mpsc::Sender<crate::channels::ChannelEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn send_message(
        &self,
        _chat_id: &str,
        _blocks: Vec<crate::types::ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        Ok(None)
    }
}

#[tokio::test]
async fn channel_events_and_session_resolution_round_trip_over_wire() {
    use crate::channels::{ChannelEvent, ChannelWireEvent, ResolveChannelSessionRequest};

    let tmp = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Config::default()
    };
    config.channels.push(crate::channels::ChannelConfig {
        name: "bot".to_string(),
        enabled: true,
        reply_in_thread: true,
        platform: crate::channels::PlatformConfig::Feishu {
            app_id: "stub".into(),
            app_secret: "stub".into(),
        },
        ..Default::default()
    });
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let hub = kernel.channel_manager().expect("hub configured");
    hub.instances.insert(
        "bot".to_string(),
        crate::channels::hub::ChannelInstance::test_instance(
            config.channels[0].clone(),
            Arc::new(StubChannelAdapter),
        ),
    );

    let server = crate::server::KernelServer::with_lifecycle(Arc::clone(&kernel), None);
    server.start(&config).await;
    let (addr, listener) = bind_platform(tmp.path()).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve(vec![listener], serve_shutdown).await;
    });
    let client = RemoteKernel::connect(&addr).await.unwrap();

    let mut parsed_rx = client
        .subscribe_channel_events(Some("bot".into()), false)
        .await
        .unwrap();
    let mut raw_rx = client
        .subscribe_channel_events(Some("bot".into()), true)
        .await
        .unwrap();

    for event in [
        ChannelEvent::Raw {
            event_type: "custom".into(),
            payload: serde_json::json!({"x": 1}),
        },
        ChannelEvent::BotAddedToChat {
            chat_id: "oc_1".into(),
        },
    ] {
        let _ = hub.event_tx.send(ChannelWireEvent {
            channel: "bot".into(),
            platform: "feishu".into(),
            event,
        });
    }

    let raw_ev = tokio::time::timeout(std::time::Duration::from_secs(2), raw_rx.recv())
        .await
        .expect("raw subscriber receives event")
        .expect("raw stream open");
    assert!(matches!(raw_ev.event, ChannelEvent::Raw { .. }));
    let parsed_ev = tokio::time::timeout(std::time::Duration::from_secs(2), parsed_rx.recv())
        .await
        .expect("parsed subscriber receives event")
        .expect("parsed stream open");
    assert!(matches!(
        parsed_ev.event,
        ChannelEvent::BotAddedToChat { .. }
    ));
    assert!(
        parsed_rx.try_recv().is_err(),
        "raw event must not reach non-raw subscriber"
    );

    let req = ResolveChannelSessionRequest {
        channel: "bot".into(),
        chat_id: Some("oc_1".into()),
        thread_id: None,
        root_id: None,
        message_id: Some("om_1".into()),
        is_group: true,
        mapping_key: None,
        create: true,
    };
    let created = client.resolve_channel_session(req.clone()).await.unwrap();
    assert!(created.created);
    assert_eq!(created.mapping_key, "om_1");
    let sid = created.session_id.clone().expect("session id");

    let looked_up = client
        .resolve_channel_session(ResolveChannelSessionRequest {
            create: false,
            ..req
        })
        .await
        .unwrap();
    assert!(!looked_up.created);
    assert_eq!(looked_up.session_id, Some(sid));

    shutdown.cancel();
    client.stop().await;
    kernel.stop().await;
}

#[tokio::test]
async fn test_task_caller_rejects_system_author_over_wire() {
    use crate::storage::LogAuthor;
    use crate::tasks::{Caller, CommentInput, NewTask};

    let (client, _kernel, _tmp, shutdown) = setup_with_restart_tx(None).await;
    let task = client
        .task_create(NewTask {
            title: "拒绝 system 作者".into(),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();

    let err = client
        .task_comment(
            &task.id,
            CommentInput {
                body: "伪造系统指示".into(),
                caller: Caller {
                    session_id: None,
                    fallback_author: Some(LogAuthor::System),
                },
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unknown author: system (human / agent)"),
        "{err}"
    );

    let detail = client.task_show(&task.id).await.unwrap();
    assert!(
        detail.log.iter().all(|e| e.body != "伪造系统指示"),
        "被拒的 system 作者评论不能落账"
    );
    shutdown.cancel();
}
