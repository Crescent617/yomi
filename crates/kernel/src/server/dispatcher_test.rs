//! Wire round-trip test: exercises the favorite methods through
//! `RemoteKernel` (IPC client) → transport → dispatcher → `Kernel`,
//! the same path the GUI uses.

use crate::client::{KernelApi, RemoteKernel};
use crate::config::Config;
use crate::storage::AddFavoriteInput;
use crate::types::{MessageId, SessionId};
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

async fn setup_with_config_path(
    config_path: Option<std::path::PathBuf>,
    restart_tx: Option<tokio::sync::mpsc::Sender<()>>,
) -> (RemoteKernel, TempDir, tokio_util::sync::CancellationToken) {
    let tmp = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        ..Config::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false).await.unwrap();
    let server = crate::server::KernelServer::with_lifecycle(kernel, config_path, restart_tx);
    server.start(&config).await;
    let (addr, listener) = bind_platform(tmp.path()).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve(vec![listener], serve_shutdown).await;
    });
    let client = RemoteKernel::connect(&addr).await.unwrap();
    (client, tmp, shutdown)
}

async fn setup() -> (RemoteKernel, TempDir, tokio_util::sync::CancellationToken) {
    setup_with_config_path(None, None).await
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
    let (client, _socket_dir, shutdown) =
        setup_with_config_path(Some(config_path.clone()), None).await;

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
async fn test_channel_list_and_remove_wire_round_trip() {
    let root = TempDir::new().unwrap();
    let config_path = root.path().join("config.toml");
    let original = "[agent]\ndefault_model = \"m\"\n\n[[channels]]\nname = \"feishu-bot\"\nenabled = true\nadmin_users = [\"ou_a\"]\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\n\n[[channels]]\nname = \"feishu-bot-2\"\nenabled = false\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_b\"\napp_secret = \"sec_b\"\n";
    std::fs::write(&config_path, original).unwrap();
    let (restart_tx, mut restart_rx) = tokio::sync::mpsc::channel(1);
    let (client, _socket_dir, shutdown) =
        setup_with_config_path(Some(config_path.clone()), Some(restart_tx)).await;

    // list：config 级条目含 disabled 块
    let list = client.channel_list_config().await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].name, "feishu-bot");
    assert!(list[0].enabled);
    assert_eq!(list[0].platform_type, "feishu");
    assert_eq!(list[0].app_id, "cli_a");
    assert_eq!(list[0].admin_users, vec!["ou_a"]);
    assert_eq!(list[1].name, "feishu-bot-2");
    assert!(!list[1].enabled);

    // remove 未知 name → 错误、不重启、配置不变
    let err = client
        .channel_remove("nope".to_string())
        .await
        .expect_err("unknown channel should fail");
    assert!(err.to_string().contains("not found"), "{err}");
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);

    // remove 成功：块消失（含子表）、其余逐字节保留、备份留存、触发重启
    client
        .channel_remove("feishu-bot".to_string())
        .await
        .unwrap();
    let text = std::fs::read_to_string(&config_path).unwrap();
    assert!(!text.contains("cli_a") && text.contains("cli_b"));
    assert!(text.starts_with("[agent]\ndefault_model = \"m\"\n"));
    let backup = std::fs::read_to_string(root.path().join("config.toml.bind-bak")).unwrap();
    assert_eq!(backup, original);
    tokio::time::timeout(std::time::Duration::from_secs(1), restart_rx.recv())
        .await
        .expect("restart request timeout")
        .expect("restart channel closed");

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
    let (mut client, _tmp, shutdown) = setup_with_config_path(None, Some(restart_tx)).await;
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
    let kernel = crate::build_kernel(&config, false).await.unwrap();
    let server = crate::server::KernelServer::with_lifecycle(kernel, None, None);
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
    let err = crate::transport::recv_frame(&mut r)
        .await
        .expect_err("connection should be closed after the garbage streak");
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
    let kernel = crate::build_kernel(&config, false).await.unwrap();
    let server = crate::server::KernelServer::with_lifecycle(kernel, None, None);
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
    let kernel = crate::build_kernel(&config, false).await.unwrap();
    let kernel_handle = std::sync::Arc::clone(&kernel);
    let server = crate::server::KernelServer::with_lifecycle(kernel, None, None);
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
