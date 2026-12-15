use super::*;
use crate::channels::{store::SqliteChannelStore, ChannelConfig};
use crate::channels::{ChannelError, ChannelEvent, PlatformConfig};
use crate::storage::migrations::run_migrations;
use sqlx::sqlite::SqlitePoolOptions;
use std::sync::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct MockAdapter {
    fetch_calls: Mutex<Vec<String>>,
    target: Mutex<Option<ReactionTarget>>,
    fail_fetch: bool,
}

#[async_trait::async_trait]
impl PlatformAdapter for MockAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true // mock：不依赖真实网络，构造即就绪
    }

    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        _cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        std::future::pending().await
    }

    async fn send_message(
        &self,
        _external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }

    async fn fetch_reaction_target(
        &self,
        message_id: &str,
    ) -> Result<Option<ReactionTarget>, ChannelError> {
        self.fetch_calls
            .lock()
            .unwrap()
            .push(message_id.to_string());
        if self.fail_fetch {
            return Err(ChannelError::Platform("boom".into()));
        }
        Ok(self.target.lock().unwrap().clone())
    }
}

async fn test_store() -> Arc<dyn ChannelStore> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    Arc::new(SqliteChannelStore::new(pool))
}

fn feishu_config() -> ChannelConfig {
    ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "a".to_string(),
            app_secret: "s".to_string(),
        },
        ..Default::default()
    }
}

fn notice() -> ReactionNotice {
    ReactionNotice {
        message_id: "om_target".to_string(),
        emoji_type: "THUMBSUP".to_string(),
        operator_open_id: "ou_user".to_string(),
        action_time: Some(1_760_000_000_000),
    }
}

fn target() -> ReactionTarget {
    ReactionTarget {
        chat_id: "oc_chat".to_string(),
        thread_id: None,
        root_id: None,
        excerpt: "some answer".to_string(),
    }
}

#[test]
fn candidate_keys_most_specific_first() {
    let t = ReactionTarget {
        chat_id: "oc_c".to_string(),
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_root".to_string()),
        excerpt: String::new(),
    };
    let keys = candidate_keys(&notice(), &t);
    assert_eq!(keys, ["om_root", "omt_1", "om_target", "oc_c"]);
}

#[test]
fn candidate_keys_dedups_repeated_ids() {
    // The reacted message IS the thread root: root_id == message_id.
    let t = ReactionTarget {
        chat_id: "oc_c".to_string(),
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_target".to_string()),
        excerpt: String::new(),
    };
    let keys = candidate_keys(&notice(), &t);
    assert_eq!(keys, ["om_target", "omt_1", "oc_c"]);
}

#[test]
fn steer_text_carries_header_emoji_and_excerpt() {
    let text = steer_text(&notice(), &target(), Some("白 水"), "feishu");
    let (header, body) = text.split_once('\n').unwrap();
    assert!(header.contains("[from: 白 水 (ou_user)]"));
    assert!(header.contains("[chat_id: oc_chat]"));
    // The header anchors the REACTED message, not a new user post.
    assert!(header.contains("[msg_id: om_target]"));
    assert!(header.contains("[platform: feishu]"));
    assert_eq!(
        body,
        "[reaction] Emoji-reaction event, not a typed message: 白 水 reacted THUMBSUP \
         to message om_target. Excerpt of the reacted message: some answer"
    );
}

#[test]
fn steer_text_in_thread_carries_thread_and_root_segments() {
    let t = ReactionTarget {
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_root".to_string()),
        ..target()
    };
    let text = steer_text(&notice(), &t, None, "feishu");
    let (header, _) = text.split_once('\n').unwrap();
    assert!(header.contains("[thread: omt_1]"));
    assert!(header.contains("[root: om_root]"));
    // …且顺序固定：msg_id → thread → root → platform。
    assert!(header
        .find("[msg_id: om_target]")
        .zip(header.find("[thread: omt_1]"))
        .zip(header.find("[root: om_root]"))
        .is_some_and(|((m, t), r)| m < t && t < r));
}

#[test]
fn steer_text_without_excerpt_or_name() {
    let t = ReactionTarget {
        excerpt: String::new(),
        ..target()
    };
    let text = steer_text(&notice(), &t, None, "feishu");
    let (header, body) = text.split_once('\n').unwrap();
    assert!(header.contains("[from_user_id: ou_user]"));
    assert_eq!(
        body,
        "[reaction] Emoji-reaction event, not a typed message: ou_user reacted THUMBSUP \
         to message om_target."
    );
}

#[tokio::test]
async fn disabled_feature_skips_target_fetch() {
    let store = test_store().await;
    let mock = Arc::new(MockAdapter {
        target: Mutex::new(Some(target())),
        ..Default::default()
    });
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let mut config = feishu_config();
    config.disabled_events = vec!["reaction".to_string()];
    config.wake_on_reaction = true;
    let kernel = Weak::new();
    handle_message_reaction("mock", &config, &store, &kernel, &adapter, notice()).await;
    assert!(mock.fetch_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn gone_target_drops_quietly() {
    let store = test_store().await;
    let mock = Arc::new(MockAdapter::default()); // target: None
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = feishu_config();
    let kernel = Weak::new();
    handle_message_reaction("mock", &config, &store, &kernel, &adapter, notice()).await;
    assert_eq!(mock.fetch_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fetch_failure_drops_quietly() {
    let store = test_store().await;
    let mock = Arc::new(MockAdapter {
        fail_fetch: true,
        ..Default::default()
    });
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = feishu_config();
    let kernel = Weak::new();
    handle_message_reaction("mock", &config, &store, &kernel, &adapter, notice()).await;
    assert_eq!(mock.fetch_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn blocked_operator_drops() {
    use std::sync::atomic::Ordering;

    let (addr, calls, _) = stub_llm().await;
    let (store, mock, config, kernel, sid, _tmp) = normal_setup(|config, kconfig| {
        config.blocked_users = vec!["ou_user".to_string()];
        config.wake_on_reaction = true;
        use_stub_model(addr, kconfig);
    })
    .await;
    kernel.start();
    let adapter: Arc<dyn PlatformAdapter> = mock;
    let kernel_weak = Arc::downgrade(&kernel);
    handle_message_reaction("mock", &config, &store, &kernel_weak, &adapter, notice()).await;
    // 给 conductor 留出消费窗口：若黑名单被绕过会真的发起模型请求。
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!kernel.is_session_running(&sid));
    let snapshot = kernel.mailbox_snapshot(&sid).await;
    assert!(snapshot.steer.is_empty() && snapshot.queue.is_empty());
}

#[tokio::test]
async fn no_mapping_drops() {
    let store = test_store().await;
    let mock = Arc::new(MockAdapter {
        target: Mutex::new(Some(target())),
        ..Default::default()
    });
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = feishu_config();
    let kernel = Weak::new();
    handle_message_reaction("mock", &config, &store, &kernel, &adapter, notice()).await;
    assert_eq!(mock.fetch_calls.lock().unwrap().len(), 1);
}

async fn normal_setup(
    configure: impl FnOnce(&mut ChannelConfig, &mut crate::config::Config),
) -> (
    Arc<dyn ChannelStore>,
    Arc<MockAdapter>,
    ChannelConfig,
    Arc<Kernel>,
    SessionId,
    tempfile::TempDir,
) {
    let store = test_store().await;
    let mock = Arc::new(MockAdapter {
        target: Mutex::new(Some(target())),
        ..Default::default()
    });
    let mut config = feishu_config();
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    configure(&mut config, &mut kconfig);
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let sid = kernel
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
    store
        .save_mapping(
            "mock",
            "oc_chat",
            &sid,
            "oc_chat",
            None,
            crate::channels::MappingKind::Normal,
        )
        .await
        .unwrap();
    (store, mock, config, kernel, sid, tmp)
}

fn use_stub_model(addr: std::net::SocketAddr, kconfig: &mut crate::config::Config) {
    kconfig.models.push(crate::provider::ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..Default::default()
    });
    kconfig.agent.default_model = "stub".to_string();
}

#[tokio::test]
async fn idle_session_drops_without_steer() {
    use std::sync::atomic::Ordering;

    let (addr, calls, _) = stub_llm().await;
    let (store, mock, config, kernel, sid, _tmp) =
        normal_setup(|_, kconfig| use_stub_model(addr, kconfig)).await;
    kernel.start();
    let adapter: Arc<dyn PlatformAdapter> = mock;
    let kernel_weak = Arc::downgrade(&kernel);
    handle_message_reaction("mock", &config, &store, &kernel_weak, &adapter, notice()).await;
    // 给 conductor 留出消费窗口：删掉空闲拦截时这里会真的发起模型请求。
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!kernel.is_session_running(&sid));
    let snapshot = kernel.mailbox_snapshot(&sid).await;
    assert!(snapshot.steer.is_empty() && snapshot.queue.is_empty());
}

/// 固定回 "ok" 的 SSE mock LLM，返回地址、请求计数与请求体列表。
async fn stub_llm() -> (
    std::net::SocketAddr,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<Mutex<Vec<String>>>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SSE: &str = "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn({
        let calls = Arc::clone(&calls);
        let bodies = Arc::clone(&bodies);
        async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let calls = Arc::clone(&calls);
                let bodies = Arc::clone(&bodies);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]);
                    let len: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < len {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
                    calls.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{SSE}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        }
    });
    (addr, calls, bodies)
}

#[tokio::test]
async fn idle_session_wakes_when_wake_on_reaction_enabled() {
    use std::sync::atomic::Ordering;

    let (addr, calls, bodies) = stub_llm().await;
    let (store, mock, config, kernel, sid, _tmp) = normal_setup(|config, kconfig| {
        config.wake_on_reaction = true;
        use_stub_model(addr, kconfig);
    })
    .await;
    kernel.start();
    let adapter: Arc<dyn PlatformAdapter> = mock;
    let kernel_weak = Arc::downgrade(&kernel);

    handle_message_reaction("mock", &config, &store, &kernel_weak, &adapter, notice()).await;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while calls.load(Ordering::SeqCst) == 0 || kernel.is_session_running(&sid) {
        assert!(
            std::time::Instant::now() < deadline,
            "idle session never ran a turn for the reaction"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1, "one new turn for the idle reaction");
    assert!(
        bodies[0].contains("[reaction] Emoji-reaction event"),
        "{}",
        bodies[0]
    );
    assert!(bodies[0].contains("om_target"));
}

/// The first (most specific) mapping hit wins even when a less specific
/// key also maps — feedback addressed at a thread must not leak into
/// the chat-level session.
#[tokio::test]
async fn first_mapping_hit_wins() {
    let store = test_store().await;
    let thread_sid = SessionId::new();
    let chat_sid = SessionId::new();
    store
        .save_mapping(
            "mock",
            "om_root",
            &thread_sid,
            "oc_c",
            None,
            crate::channels::MappingKind::Normal,
        )
        .await
        .unwrap();
    store
        .save_mapping(
            "mock",
            "oc_c",
            &chat_sid,
            "oc_c",
            None,
            crate::channels::MappingKind::Normal,
        )
        .await
        .unwrap();
    let t = ReactionTarget {
        chat_id: "oc_c".to_string(),
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_root".to_string()),
        excerpt: String::new(),
    };
    let sid = resolve_target_session("mock", &store, &notice(), &t)
        .await
        .unwrap();
    assert_eq!(sid, thread_sid);
}

// ── Watch chats ────────────────────────────────────────────────────

fn target_in(chat_id: &str) -> ReactionTarget {
    ReactionTarget {
        chat_id: chat_id.to_string(),
        ..target()
    }
}

async fn watch_setup(
    chat_id: &str,
    allowed_users: Vec<String>,
    blocked_users: Vec<String>,
) -> (
    Arc<dyn ChannelStore>,
    Arc<MockAdapter>,
    ChannelConfig,
    Arc<Kernel>,
    SessionId,
) {
    let store = test_store().await;
    let mock = Arc::new(MockAdapter {
        target: Mutex::new(Some(target_in(chat_id))),
        ..Default::default()
    });
    let mut config = feishu_config();
    config.allowed_users = allowed_users;
    config.blocked_users = blocked_users;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let sid = kernel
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
    store
        .save_mapping(
            "mock",
            chat_id,
            &sid,
            chat_id,
            None,
            crate::channels::MappingKind::Watch,
        )
        .await
        .unwrap();
    // `tmp` must outlive the kernel's use below the caller's asserts —
    // leaking the TempDir is the test-local way (kernel holds the path).
    std::mem::forget(tmp);
    (store, mock, config, kernel, sid)
}

#[tokio::test]
async fn watch_chat_mirrors_reaction_into_batch() {
    let (store, mock, mut config, kernel, _sid) = watch_setup("oc_chat_w1", vec![], vec![]).await;
    // watch 始终攒批镜像，不受 wake_on_reaction 开关影响。
    config.wake_on_reaction = true;
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let kernel_weak = Arc::downgrade(&kernel);
    handle_message_reaction("mock", &config, &store, &kernel_weak, &adapter, notice()).await;
    // The batch is enqueued synchronously; the 3s window flush cannot
    // have fired — assert without sleeping.
    let texts = crate::channels::hub_watch::pending_texts(&kernel, "mock", "oc_chat_w1").await;
    assert_eq!(texts.len(), 1, "one mirrored item, got: {texts:?}");
    assert!(texts[0].contains("not a typed message"));
    assert!(texts[0].contains("reacted THUMBSUP to message om_target"));
    assert!(texts[0].contains("some answer"));
}

#[tokio::test]
async fn watch_chat_bypasses_user_allowlist_miss() {
    // Watch parity with plain messages: a watched chat mirrors the whole
    // conversation — a user-allowlist miss still mirrors.
    let (store, mock, config, kernel, _sid) =
        watch_setup("oc_chat_w2", vec!["ou_someone_else".to_string()], vec![]).await;
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let kernel_weak = Arc::downgrade(&kernel);
    handle_message_reaction("mock", &config, &store, &kernel_weak, &adapter, notice()).await;
    let texts = crate::channels::hub_watch::pending_texts(&kernel, "mock", "oc_chat_w2").await;
    assert_eq!(texts.len(), 1, "allowlist miss must still mirror");
}

#[tokio::test]
async fn watch_chat_blocked_user_still_drops() {
    let (store, mock, config, kernel, _sid) =
        watch_setup("oc_chat_w3", vec![], vec!["ou_user".to_string()]).await;
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let kernel_weak = Arc::downgrade(&kernel);
    handle_message_reaction("mock", &config, &store, &kernel_weak, &adapter, notice()).await;
    // Positive control in the same batch: a non-blocked user mirrors.
    let allowed = ReactionNotice {
        operator_open_id: "ou_other".to_string(),
        ..notice()
    };
    handle_message_reaction("mock", &config, &store, &kernel_weak, &adapter, allowed).await;
    let texts = crate::channels::hub_watch::pending_texts(&kernel, "mock", "oc_chat_w3").await;
    assert_eq!(
        texts.len(),
        1,
        "only the non-blocked user's reaction lands, got: {texts:?}"
    );
    assert!(texts[0].contains("[from_user_id: ou_other]"));
}
