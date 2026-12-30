use super::*;
use crate::channels::reply;

use crate::channels::{
    hub_command::*, hub_context::*, hub_deliver::*, hub_gate::*, hub_handlers::*, hub_routing::*,
};
use crate::channels::{HistoryContainer, HistoryMessage, MappingKind, PlatformAdapter};
use crate::types::ContentBlock;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::channels::store::SqliteChannelStore;
use crate::channels::PlatformConfig;
use crate::storage::migrations::run_migrations;
use crate::storage::{NewSession, SessionStore, SqliteSessionStore};
use sqlx::sqlite::SqlitePoolOptions;

pub struct MockAdapter {
    pub outgoing: tokio::sync::Mutex<Vec<(String, Vec<ContentBlock>)>>,
    pub reactions: tokio::sync::Mutex<Vec<(String, String)>>,
    pub quoted: tokio::sync::Mutex<Option<crate::channels::HistoryMessage>>,
    /// Per-id quoted responses (quote chains); consulted before `quoted`.
    pub quoted_map:
        tokio::sync::Mutex<std::collections::HashMap<String, crate::channels::HistoryMessage>>,
    pub quoted_calls: tokio::sync::Mutex<Vec<String>>,
    /// When false (default), image downloads fail — mirroring the trait's
    /// default unsupported behavior so degradation paths stay testable.
    pub image_download_ok: tokio::sync::Mutex<bool>,
    /// File-download behavior: "ok" writes an empty file and returns
    /// `Saved`, "oversize" returns `Oversize`, anything else (default)
    /// errors — mirroring the trait default (unsupported platform).
    pub file_behavior: tokio::sync::Mutex<&'static str>,
    /// Doc-comment replies sent: (`comment_id`, chunk text).
    pub comment_replies: tokio::sync::Mutex<Vec<(String, String)>>,
    /// Thread id → root message id, returned by `thread_root_id`.
    pub thread_roots: tokio::sync::Mutex<std::collections::HashMap<String, String>>,
    /// `thread_root_id` backing-lookup call log (cache hits are not
    /// logged, mirroring the real adapter's caching contract).
    pub thread_root_calls: tokio::sync::Mutex<Vec<String>>,
    /// Successful-lookup cache for `thread_root_id`.
    thread_root_cache: tokio::sync::Mutex<std::collections::HashMap<String, String>>,
    /// Cards sent: (chat, card json, reply anchor).
    pub cards: tokio::sync::Mutex<Vec<(String, String, Option<String>)>>,
    /// `update_card` calls: (message_id, card json).
    pub card_patches: tokio::sync::Mutex<Vec<(String, String)>>,
    /// Gates `supports_status_card` (default false → text fallback).
    pub status_card_ok: std::sync::atomic::AtomicBool,
    /// When true, `send_message` returns synthetic ids (msg-1, msg-2, …)
    /// — off by default so existing send-result-agnostic tests are
    /// unaffected.
    pub issue_ids: std::sync::atomic::AtomicBool,
    pub send_counter: std::sync::atomic::AtomicUsize,
}

impl MockAdapter {
    pub fn new(_name: impl Into<String>) -> Self {
        Self {
            outgoing: tokio::sync::Mutex::new(Vec::new()),
            reactions: tokio::sync::Mutex::new(Vec::new()),
            quoted: tokio::sync::Mutex::new(None),
            quoted_map: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            quoted_calls: tokio::sync::Mutex::new(Vec::new()),
            image_download_ok: tokio::sync::Mutex::new(false),
            file_behavior: tokio::sync::Mutex::new("err"),
            comment_replies: tokio::sync::Mutex::new(Vec::new()),
            thread_roots: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            thread_root_calls: tokio::sync::Mutex::new(Vec::new()),
            thread_root_cache: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            cards: tokio::sync::Mutex::new(Vec::new()),
            card_patches: tokio::sync::Mutex::new(Vec::new()),
            status_card_ok: std::sync::atomic::AtomicBool::new(false),
            issue_ids: std::sync::atomic::AtomicBool::new(false),
            send_counter: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

/// Text of the mock's most recent outgoing message (info-command replies
/// travel the adapter, not the handler's return value).
async fn last_outgoing_text(mock: &MockAdapter) -> String {
    mock.outgoing
        .lock()
        .await
        .last()
        .and_then(|(_, blocks)| match blocks.first() {
            Some(ContentBlock::Text { text }) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

#[async_trait::async_trait]
impl PlatformAdapter for MockAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true // mock：不依赖真实网络，构造即就绪
    }

    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn send_message(
        &self,
        external_chat_id: &str,
        blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.outgoing
            .lock()
            .await
            .push((external_chat_id.to_string(), blocks));
        let id = self
            .issue_ids
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| {
                format!(
                    "msg-{}",
                    self.send_counter
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1
                )
            });
        Ok(id)
    }

    async fn send_reaction(
        &self,
        _external_chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.reactions
            .lock()
            .await
            .push((message_id.to_string(), emoji.to_string()));
        Ok(Some("reaction-1".to_string()))
    }

    async fn fetch_message(
        &self,
        message_id: &str,
    ) -> std::result::Result<Option<crate::channels::HistoryMessage>, crate::channels::ChannelError>
    {
        self.quoted_calls.lock().await.push(message_id.to_string());
        if let Some(m) = self.quoted_map.lock().await.get(message_id) {
            return Ok(Some(m.clone()));
        }
        Ok(self.quoted.lock().await.clone())
    }

    async fn thread_root_id(
        &self,
        thread_id: &str,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        if let Some(root) = self.thread_root_cache.lock().await.get(thread_id) {
            return Ok(Some(root.clone()));
        }
        self.thread_root_calls
            .lock()
            .await
            .push(thread_id.to_string());
        let root = self.thread_roots.lock().await.get(thread_id).cloned();
        if let Some(root) = &root {
            self.thread_root_cache
                .lock()
                .await
                .insert(thread_id.to_string(), root.clone());
        }
        Ok(root)
    }

    async fn message_link(&self, chat_id: &str, message_id: &str) -> Option<String> {
        Some(format!("link://{chat_id}/{message_id}"))
    }

    async fn chat_link(&self, chat_id: &str) -> Option<String> {
        Some(format!("link://chat/{chat_id}"))
    }

    async fn thread_link(&self, chat_id: &str, message_id: &str) -> Option<String> {
        Some(format!("link://thread/{chat_id}/{message_id}"))
    }

    fn supports_status_card(&self) -> bool {
        self.status_card_ok
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn send_card(
        &self,
        external_chat_id: &str,
        card_json: &str,
        reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.cards.lock().await.push((
            external_chat_id.to_string(),
            card_json.to_string(),
            reply_msg_id.map(str::to_string),
        ));
        Ok(Some("card-1".to_string()))
    }

    async fn update_card(
        &self,
        message_id: &str,
        card_json: &str,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        self.card_patches
            .lock()
            .await
            .push((message_id.to_string(), card_json.to_string()));
        Ok(())
    }

    async fn download_message_image(
        &self,
        _message_id: &str,
        image_key: &str,
    ) -> std::result::Result<ContentBlock, crate::channels::ChannelError> {
        if !*self.image_download_ok.lock().await {
            return Err(crate::channels::ChannelError::Platform(
                "mock: image download disabled".into(),
            ));
        }
        Ok(ContentBlock::ImageUrl {
            image_url: format!("data:image/png;base64,fake-{image_key}").into(),
        })
    }

    async fn download_message_file(
        &self,
        _message_id: &str,
        file_key: &str,
        name: &str,
        dest_dir: &std::path::Path,
        _max_bytes: u64,
    ) -> std::result::Result<crate::channels::FileFetch, crate::channels::ChannelError> {
        match *self.file_behavior.lock().await {
            "ok" => {
                std::fs::create_dir_all(dest_dir).map_err(|e| {
                    crate::channels::ChannelError::Platform(format!("mock mkdir: {e}"))
                })?;
                let path = dest_dir.join(if name.is_empty() { file_key } else { name });
                std::fs::write(&path, []).map_err(|e| {
                    crate::channels::ChannelError::Platform(format!("mock write: {e}"))
                })?;
                Ok(crate::channels::FileFetch::Saved(path))
            }
            "oversize" => Ok(crate::channels::FileFetch::Oversize),
            other => Err(crate::channels::ChannelError::Platform(format!(
                "mock: file download {other}"
            ))),
        }
    }

    async fn reply_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        comment_id: &str,
        text: &str,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.comment_replies
            .lock()
            .await
            .push((comment_id.to_string(), text.to_string()));
        Ok(Some(format!(
            "reply-{}",
            self.comment_replies.lock().await.len()
        )))
    }
}

async fn create_test_pool() -> (sqlx::SqlitePool, Arc<SqliteChannelStore>) {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let store = Arc::new(SqliteChannelStore::new(pool.clone()));
    (pool, store)
}

async fn create_model_key_test_stores() -> (Arc<dyn ChannelStore>, Arc<dyn SessionStore>) {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    (
        Arc::new(SqliteChannelStore::new(pool.clone())),
        Arc::new(SqliteSessionStore::new(pool)),
    )
}

async fn create_session_with_model(
    store: &Arc<dyn SessionStore>,
    model_key: Option<&str>,
) -> SessionId {
    let id = SessionId::new();
    store
        .create(NewSession {
            model_key: model_key.map(str::to_string),
            ..NewSession::new(id.clone())
        })
        .await
        .unwrap();
    id
}

/// settings 卡 `cfg_ctx` 回调链路：按钮值 → `handle_card_action` →
/// `set_chat_context_window` → chat session（含 thread 扇出）；Reset all
/// 联动清 ctx 覆盖。
#[tokio::test]
async fn settings_card_cfg_ctx_callback_and_reset_all() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        admin_users: vec!["admin-1".to_string()],
        ..Default::default()
    };

    // chat session（Config::default() 的模型窗口是 131_072 → 25% 档 =
    // 32_768）。
    let chat_sid = kernel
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
        .save_mapping("mock", "oc_1", &chat_sid, "oc_1", None, MappingKind::Normal)
        .await
        .unwrap();

    let action = |value: serde_json::Value| crate::channels::CardAction {
        event_id: None,
        operator_open_id: "admin-1".to_string(),
        operator_union_id: None,
        chat_id: Some("oc_1".to_string()),
        message_id: None,
        token: None,
        value,
        inputs: None,
    };

    // 点 25% 档 → 覆盖 = 模型默认 × 25%。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(serde_json::json!({"action": "cfg_ctx", "scope": "oc_1", "option": "32.8k (25%)"})),
    )
    .await;
    let info = kernel.get_session_context_window(&chat_sid).await.unwrap();
    assert_eq!(info.override_, Some(32_768), "25% preset applied");

    // 点 default 伪选项 → 清除。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_ctx", "scope": "oc_1", "option": "default (131.1k)"}),
        ),
    )
    .await;
    let info = kernel.get_session_context_window(&chat_sid).await.unwrap();
    assert_eq!(info.override_, None, "default pseudo-option clears");

    // 非 admin 点按钮：不动配置。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        crate::channels::CardAction { event_id: None,
            operator_open_id: "user-1".to_string(),
            operator_union_id: None,
            chat_id: Some("oc_1".to_string()),
            message_id: None,
            token: None,
            value: serde_json::json!({"action": "cfg_ctx", "scope": "oc_1", "option": "65.5k (50%)"}),
            inputs: None,
        },
    )
    .await;
    let info = kernel.get_session_context_window(&chat_sid).await.unwrap();
    assert_eq!(info.override_, None, "non-admin callback is a no-op");

    // Reset all 联动：先设上覆盖，再 reset。
    kernel
        .set_session_context_window(&chat_sid, Some(65_536))
        .await
        .unwrap();
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(serde_json::json!({"action": "cfg_reset_all", "scope": "oc_1"})),
    )
    .await;
    let info = kernel.get_session_context_window(&chat_sid).await.unwrap();
    assert_eq!(info.override_, None, "reset-all clears the ctx override");

    kernel.stop().await;
}

/// settings 卡 thread 作用域：thread 内开卡标题 "this thread"、回调值
/// 带 `th`/`container`/`chat` 键、mention 行在（container 粒度）而无
/// `rit`/`watch` 两个 chat-only 行、无 session 时显示 chat 覆盖的继
/// 承生效值；`cfg_model`/`cfg_ctx` 只写本 thread session
/// （materialize 锚点，chat 不新建不扇出）；mention 写 thread 容器
/// 键、rit 拒绝；Reset all 清 mention 与本 thread 的 model/ctx 覆
/// 盖；`cfg_watch` 拒绝。
#[tokio::test]
async fn settings_card_thread_scope() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![
            crate::provider::ModelConfig {
                name: "m1".into(),
                ..Default::default()
            },
            crate::provider::ModelConfig {
                name: "m2".into(),
                ..Default::default()
            },
        ],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        admin_users: vec!["admin-1".to_string()],
        require_mention: false,
        reply_in_thread: true,
        ..Default::default()
    };
    // chat session 带 m2 覆盖：thread 无自身 session 时卡片应显示继
    // 承生效值。
    let chat_sid = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: None,
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: Some("m2".to_string()),
            context_window: None,
        })
        .await
        .unwrap();
    store
        .save_mapping("mock", "oc_1", &chat_sid, "oc_1", None, MappingKind::Normal)
        .await
        .unwrap();
    let msg = ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "admin-1".to_string(),
        external_message_id: Some("msg-t1".to_string()),
        is_mention: true,
        raw_text: Some("/settings".to_string()),
        content: vec![ContentBlock::Text {
            text: "/settings".to_string(),
        }],
        image_keys: vec![],
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_root".to_string()),
        parent_id: Some("om_root".to_string()),
        is_group: true,
        create_time: None,
        doc_comment: None,
    };

    // thread 内开卡：标题 this thread、mention 行在（container 粒度，
    // 容器键 omt_1）、无 rit/watch 两个 chat-only 行、model 行显示继
    // 承的 m2；mention 的 default 标签 = 频道默认（off）。
    crate::channels::cards::settings::handle_settings_command(
        "mock", &config, &kernel, &store, &adapter, &msg, None,
    )
    .await
    .unwrap();
    let card_json = mock.cards.lock().await.last().unwrap().1.clone();
    assert!(
        card_json.contains("⚙️ Settings · this thread"),
        "{card_json}"
    );
    assert!(!card_json.contains("this chat"), "{card_json}");
    assert!(card_json.contains("cfg_mention"), "{card_json}");
    assert!(card_json.contains("\"container\":\"omt_1\""), "{card_json}");
    assert!(!card_json.contains("cfg_watch"), "{card_json}");
    assert!(!card_json.contains("cfg_threads"), "{card_json}");
    assert!(card_json.contains("\"th\":true"), "{card_json}");
    assert!(
        card_json.contains("\"value\":\"m2\""),
        "inherited effective value selected, {card_json}"
    );
    assert!(
        card_json.contains("default (off)"),
        "mention default label = channel default, {card_json}"
    );

    let action = |value: serde_json::Value| crate::channels::CardAction {
        event_id: None,
        operator_open_id: "admin-1".to_string(),
        operator_union_id: None,
        chat_id: Some("oc_1".to_string()),
        message_id: None,
        token: None,
        value,
        inputs: None,
    };

    // cfg_model：materialize thread session 并写入；chat mapping 不动。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_model", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true, "option": "m1"}),
        ),
    )
    .await;
    let thread_sid = store
        .find_mapping("mock", "om_root")
        .await
        .unwrap()
        .expect("thread session materialized by the write");
    assert_eq!(kernel.get_session_model(&thread_sid).await, "m1");
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        Some(chat_sid.clone()),
        "chat mapping untouched"
    );

    // cfg_ctx：写本 thread（m1 窗口 131_072 的 25%）。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_ctx", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true, "option": "32.8k (25%)"}),
        ),
    )
    .await;
    let info = kernel
        .get_session_context_window(&thread_sid)
        .await
        .unwrap();
    assert_eq!(info.override_, Some(32_768), "25% preset on the thread");

    // cfg_watch：thread scope 拒绝——kind 不变。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_watch", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true, "option": "on"}),
        ),
    )
    .await;
    let kind = store
        .find_mapping_kind("mock", "om_root")
        .await
        .unwrap()
        .map(|(_, k)| k);
    assert_eq!(kind, Some(MappingKind::Normal), "cfg_watch refused");

    // cfg_set mention：container 粒度——写 thread 自己的覆盖；chat 容
    // 器不动。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_set", "key": "mention", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true, "option": "on"}),
        ),
    )
    .await;
    assert_eq!(
        crate::channels::hub_routing::read_mention_override(&store, "mock", "omt_1").await,
        Some(true),
        "mention override lands on the thread container"
    );
    assert_eq!(
        crate::channels::hub_routing::read_mention_override(&store, "mock", "oc_1").await,
        None,
        "chat container untouched"
    );

    // cfg_set rit（threads）：chat-only——thread scope 拒绝。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_set", "key": "threads", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true, "option": "on"}),
        ),
    )
    .await;
    assert_eq!(
        store.get_rit_override("mock", "oc_1").await.unwrap(),
        None,
        "cfg_set threads refused at thread scope"
    );

    // mention default 标签跟随回落链：chat 覆盖 on → thread 卡显示
    // default (on)。
    store
        .set_mention_override("mock", "oc_1", true)
        .await
        .unwrap();
    crate::channels::cards::settings::handle_settings_command(
        "mock", &config, &kernel, &store, &adapter, &msg, None,
    )
    .await
    .unwrap();
    let card_json = mock.cards.lock().await.last().unwrap().1.clone();
    assert!(
        card_json.contains("default (on)"),
        "mention default label follows the chat override, {card_json}"
    );

    // Reset all：清 mention（thread 容器键）+ 本 thread 的 model/ctx。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(serde_json::json!({"action": "cfg_reset_all", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true})),
    )
    .await;
    assert_eq!(
        crate::channels::hub_routing::read_mention_override(&store, "mock", "omt_1").await,
        None,
        "reset clears the thread mention override"
    );
    assert_eq!(
        crate::channels::hub_routing::read_mention_override(&store, "mock", "oc_1").await,
        Some(true),
        "reset at thread scope leaves the chat override alone"
    );
    let raw = kernel
        .session_store()
        .await
        .get(&thread_sid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(raw.model_key, None, "reset clears the thread model");
    let info = kernel
        .get_session_context_window(&thread_sid)
        .await
        .unwrap();
    assert_eq!(info.override_, None, "reset clears the thread ctx");

    kernel.stop().await;
}

/// 开卡时无映射、回调冻结了 `thread_id` 键（或反向 root 键），随后首条
/// 消息按另一种键建行：旧卡 `cfg_model` / 清覆盖与原地刷新都必须对齐
/// 到已有 session，不得在别名键上另建第二个 session。
#[tokio::test]
async fn settings_card_stale_scope_key_does_not_fork_thread() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![
            crate::provider::ModelConfig {
                name: "m1".into(),
                ..Default::default()
            },
            crate::provider::ModelConfig {
                name: "m2".into(),
                ..Default::default()
            },
        ],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        admin_users: vec!["admin-1".to_string()],
        require_mention: false,
        reply_in_thread: true,
        ..Default::default()
    };
    let msg = |msg_id: &str, raw: &str, thread: &str, root: Option<&str>| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "admin-1".to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: Some(thread.to_string()),
        root_id: root.map(str::to_string),
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let obs = Arc::new(ObsTracker::new());
    mock.thread_roots
        .lock()
        .await
        .insert("omt_a".to_string(), "om_root_a".to_string());
    mock.thread_roots
        .lock()
        .await
        .insert("omt_b".to_string(), "om_root_b".to_string());
    let card_action = |value: serde_json::Value| crate::channels::CardAction {
        event_id: None,
        operator_open_id: "admin-1".to_string(),
        operator_union_id: None,
        chat_id: Some("oc_1".to_string()),
        message_id: Some("card-1".to_string()),
        token: None,
        value,
        inputs: None,
    };

    // A：开卡无 root_id（scope=omt_a）→ 首条带 root_id 消息建 om_root_a→S_a。
    crate::channels::cards::settings::handle_settings_command(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        &msg("m_card_a", "/settings", "omt_a", None),
        None,
    )
    .await
    .unwrap();
    assert!(mock
        .cards
        .lock()
        .await
        .last()
        .unwrap()
        .1
        .contains("\"scope\":\"omt_a\""));
    handle_incoming_message(
        "mock",
        &config,
        &store,
        kernel.clone(),
        msg("m_a1", "先跑起来", "omt_a", Some("om_root_a")),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    let sid_a = store
        .find_mapping("mock", "om_root_a")
        .await
        .unwrap()
        .expect("root-keyed session created");

    // 旧卡设模型：写到 S_a，不建 omt_a 行，并把卡回调键刷新成 om_root_a。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        card_action(serde_json::json!({"action": "cfg_model", "scope": "omt_a", "container": "omt_a", "chat": "oc_1", "dm": false, "th": true, "option": "m1"})),
    )
    .await;
    assert_eq!(
        store.find_mapping("mock", "om_root_a").await.unwrap(),
        Some(sid_a.clone())
    );
    assert_eq!(store.find_mapping("mock", "omt_a").await.unwrap(), None);
    assert_eq!(kernel.get_session_model(&sid_a).await, "m1");
    {
        let patches = mock.card_patches.lock().await;
        let (mid, card) = patches.last().expect("stale card refreshed in place");
        assert_eq!(mid, "card-1");
        assert!(card.contains("\"scope\":\"om_root_a\""), "{card}");
    }

    // 仍是旧键的卡执行 clear：read_state 命中 S_a 的覆盖（dirty=true），
    // 清掉 S_a 的 model 而不在 omt_a 物化新会话。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        card_action(serde_json::json!({"action": "cfg_model", "scope": "omt_a", "container": "omt_a", "chat": "oc_1", "dm": false, "th": true, "option": "default (m1)"})),
    )
    .await;
    let raw_a = kernel
        .session_store()
        .await
        .get(&sid_a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(raw_a.model_key, None, "clear hits the existing session");
    assert_eq!(store.find_mapping("mock", "omt_a").await.unwrap(), None);

    // B：反向——开卡带 root_id（scope=om_root_b）→ 首条无 root_id 消息建 omt_b→S_b。
    crate::channels::cards::settings::handle_settings_command(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        &msg("m_card_b", "/settings", "omt_b", Some("om_root_b")),
        None,
    )
    .await
    .unwrap();
    handle_incoming_message(
        "mock",
        &config,
        &store,
        kernel.clone(),
        msg("m_b1", "先跑起来", "omt_b", None),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    let sid_b = store
        .find_mapping("mock", "omt_b")
        .await
        .unwrap()
        .expect("thread-keyed session created");
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        card_action(serde_json::json!({"action": "cfg_model", "scope": "om_root_b", "container": "omt_b", "chat": "oc_1", "dm": false, "th": true, "option": "m1"})),
    )
    .await;
    assert_eq!(
        store.find_mapping("mock", "omt_b").await.unwrap(),
        Some(sid_b.clone())
    );
    assert_eq!(store.find_mapping("mock", "om_root_b").await.unwrap(), None);
    assert_eq!(kernel.get_session_model(&sid_b).await, "m1");
    {
        let patches = mock.card_patches.lock().await;
        let (mid, card) = patches.last().expect("stale card refreshed in place");
        assert_eq!(mid, "card-1");
        assert!(card.contains("\"scope\":\"omt_b\""), "{card}");
    }

    kernel.stop().await;
}

/// settings 卡 `cfg_watch` 回调链路：下拉值 → `handle_card_action` →
/// `set_channel_watch_by_name`（与 `/watch` 命令同核，幂等收敛——陈旧卡
/// 重发当前态是纯 no-op）；卡片路径零消息（翻转结果由卡片原地刷新与
/// 说明行表达，群里可见的解释是 `/watch` 命令 ack 的职责）；Reset all
/// 不动 watch；非 admin / 畸形值 / DM 卡（dm:true 与缺失同样）拒绝。
#[tokio::test]
async fn settings_card_cfg_watch_callback() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        admin_users: vec!["admin-1".to_string()],
        ..Default::default()
    };

    let chat_sid = kernel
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
            "oc_cfgw",
            &chat_sid,
            "oc_cfgw",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let action = |value: serde_json::Value| crate::channels::CardAction {
        event_id: None,
        operator_open_id: "admin-1".to_string(),
        operator_union_id: None,
        chat_id: Some("oc_cfgw".to_string()),
        message_id: None,
        token: None,
        value,
        inputs: None,
    };

    // on → kind 翻转；卡片路径零消息（无 ack——说明由卡片刷新承担）。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_watch", "scope": "oc_cfgw", "dm": false, "option": "on"}),
        ),
    )
    .await;
    let kind = store
        .find_mapping_kind("mock", "oc_cfgw")
        .await
        .unwrap()
        .map(|(_, k)| k);
    assert_eq!(
        kind,
        Some(MappingKind::Watch),
        "cfg_watch on flips the kind"
    );
    assert!(
        mock.outgoing.lock().await.is_empty(),
        "card flip posts no chat message"
    );

    // 幂等 on（陈旧卡重发当前态）→ 纯 no-op，仍零消息。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_watch", "scope": "oc_cfgw", "dm": false, "option": "on"}),
        ),
    )
    .await;
    let kind = store
        .find_mapping_kind("mock", "oc_cfgw")
        .await
        .unwrap()
        .map(|(_, k)| k);
    assert_eq!(kind, Some(MappingKind::Watch), "idempotent on converges");
    assert!(
        mock.outgoing.lock().await.is_empty(),
        "idempotent re-send still posts nothing"
    );

    // Reset all 只清四个覆盖，不动 watch 模式。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(serde_json::json!({"action": "cfg_reset_all", "scope": "oc_cfgw", "dm": false})),
    )
    .await;
    let kind = store
        .find_mapping_kind("mock", "oc_cfgw")
        .await
        .unwrap()
        .map(|(_, k)| k);
    assert_eq!(
        kind,
        Some(MappingKind::Watch),
        "reset-all leaves watch mode alone"
    );

    // off → kind 回 normal，仍零消息。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_watch", "scope": "oc_cfgw", "dm": false, "option": "off"}),
        ),
    )
    .await;
    let kind = store
        .find_mapping_kind("mock", "oc_cfgw")
        .await
        .unwrap()
        .map(|(_, k)| k);
    assert_eq!(kind, Some(MappingKind::Normal), "cfg_watch off flips back");
    assert!(
        mock.outgoing.lock().await.is_empty(),
        "card path never messages (acks are the /watch command's job)"
    );

    // 畸形 option → no-op。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_watch", "scope": "oc_cfgw", "dm": false, "option": "maybe"}),
        ),
    )
    .await;
    let kind = store
        .find_mapping_kind("mock", "oc_cfgw")
        .await
        .unwrap()
        .map(|(_, k)| k);
    assert_eq!(kind, Some(MappingKind::Normal), "garbage option is a no-op");

    // 非 admin → no-op。
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        crate::channels::CardAction { event_id: None,
            operator_open_id: "user-1".to_string(),
            operator_union_id: None,
            chat_id: Some("oc_cfgw".to_string()),
            message_id: None,
            token: None,
            value: serde_json::json!({"action": "cfg_watch", "scope": "oc_cfgw", "dm": false, "option": "on"}),
            inputs: None,
        },
    )
    .await;
    let kind = store
        .find_mapping_kind("mock", "oc_cfgw")
        .await
        .unwrap()
        .map(|(_, k)| k);
    assert_eq!(kind, Some(MappingKind::Normal), "non-admin is a no-op");

    // DM 卡拒绝翻转：dm:true 与标志缺失（旧卡）同样。
    for value in [
        serde_json::json!({"action": "cfg_watch", "scope": "oc_cfgw", "dm": true, "option": "on"}),
        serde_json::json!({"action": "cfg_watch", "scope": "oc_cfgw", "option": "on"}),
    ] {
        crate::channels::cards::settings::handle_card_action(
            "mock",
            &config,
            &kernel,
            &store,
            &adapter,
            action(value),
        )
        .await;
        let kind = store
            .find_mapping_kind("mock", "oc_cfgw")
            .await
            .unwrap()
            .map(|(_, k)| k);
        assert_eq!(kind, Some(MappingKind::Normal), "DM-scope flip refused");
    }

    kernel.stop().await;
}

/// chat 级 model/ctx 扇出：个别 thread session 已删（陈旧 mapping，gc
/// 中断窗口期的真实形态）不得中断整个扇出——存活者照常写入。
#[tokio::test]
async fn chat_scope_switches_skip_stale_thread_sessions() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let new_session = || crate::kernel::CreateSessionInput {
        origin: crate::storage::SessionOrigin::User,
        project_id: None,
        working_dir: None,
        auto_approve_level: None,
        tool_blocklist: vec![],
        model_key: None,
        context_window: None,
    };
    let chat_sid = kernel.create_session(new_session()).await.unwrap();
    store
        .save_mapping("mock", "oc_1", &chat_sid, "oc_1", None, MappingKind::Normal)
        .await
        .unwrap();
    let mut thread_sids = Vec::new();
    for i in 0..2 {
        let sid = kernel.create_session(new_session()).await.unwrap();
        store
            .save_mapping(
                "mock",
                &format!("om_thread_{i}"),
                &sid,
                "oc_1",
                None,
                MappingKind::Normal,
            )
            .await
            .unwrap();
        thread_sids.push(sid);
    }
    // 陈旧 mapping：直接删 session 行（绕过 kernel.delete_session 的
    // mapping 级联——gc 中断窗口正是这样产生的）。
    kernel
        .session_store()
        .await
        .delete(&thread_sids[0])
        .await
        .unwrap();

    crate::channels::hub_handlers::set_chat_context_window(
        "mock",
        &store,
        &kernel,
        "oc_1",
        Some(300_000),
    )
    .await
    .expect("stale thread session must not abort the ctx fan-out");

    let info = kernel.get_session_context_window(&chat_sid).await.unwrap();
    assert_eq!(info.override_, Some(300_000), "chat session updated");
    let info = kernel
        .get_session_context_window(&thread_sids[1])
        .await
        .unwrap();
    assert_eq!(info.override_, Some(300_000), "surviving thread updated");

    // model 扇出同规（clear 路径同样会撞 NotFound）。
    crate::channels::hub_handlers::set_chat_model("mock", &store, &kernel, "oc_1", None)
        .await
        .expect("stale thread session must not abort the model fan-out");

    kernel.stop().await;
}

#[tokio::test]
async fn test_thread_session_inherits_parent_context_window() {
    let (channel_store, session_store) = create_model_key_test_stores().await;
    let parent_id = create_session_with_model(&session_store, Some("parent-model")).await;
    session_store
        .set_setting(&parent_id, "context_window", serde_json::json!(400_000))
        .await
        .unwrap();
    channel_store
        .save_mapping(
            "feishu",
            "chat-1",
            &parent_id,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let (model_key, ctx) = crate::channels::hub_routing::overrides_for_new_channel_session(
        "feishu",
        "chat-1",
        "chat-1:thread-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();
    assert_eq!(model_key.as_deref(), Some("parent-model"));
    assert_eq!(ctx, Some(400_000), "thread 继承 chat 的显式窗口覆盖");

    // 顶层 mapping（mapping_key == chat_id）不继承；无覆盖的父 session
    // 也不留下任何值。
    let top = crate::channels::hub_routing::overrides_for_new_channel_session(
        "feishu",
        "chat-1",
        "chat-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();
    assert_eq!(top, (None, None));

    let bare_parent = create_session_with_model(&session_store, None).await;
    channel_store
        .save_mapping(
            "feishu",
            "chat-2",
            &bare_parent,
            "chat-2",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();
    let bare = crate::channels::hub_routing::overrides_for_new_channel_session(
        "feishu",
        "chat-2",
        "chat-2:thread-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();
    assert_eq!(bare, (None, None));
}

#[tokio::test]
async fn test_thread_session_inherits_parent_chat_model_key() {
    let (channel_store, session_store) = create_model_key_test_stores().await;
    let parent_id = create_session_with_model(&session_store, Some("parent-model")).await;
    channel_store
        .save_mapping(
            "feishu",
            "chat-1",
            &parent_id,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let model_key = model_key_for_new_channel_session(
        "feishu",
        "chat-1",
        "chat-1:thread-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();

    assert_eq!(model_key.as_deref(), Some("parent-model"));
}

#[tokio::test]
async fn test_thread_session_leaves_model_key_unset_without_explicit_parent_model() {
    let (channel_store, session_store) = create_model_key_test_stores().await;
    let parent_id = create_session_with_model(&session_store, None).await;
    channel_store
        .save_mapping(
            "feishu",
            "chat-1",
            &parent_id,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let without_model = model_key_for_new_channel_session(
        "feishu",
        "chat-1",
        "chat-1:thread-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();
    let without_mapping = model_key_for_new_channel_session(
        "feishu",
        "chat-2",
        "chat-2:thread-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();

    let missing_parent_id = SessionId::new();
    channel_store
        .save_mapping(
            "feishu",
            "chat-3",
            &missing_parent_id,
            "chat-3",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();
    let without_parent_session = model_key_for_new_channel_session(
        "feishu",
        "chat-3",
        "chat-3:thread-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();

    assert_eq!(without_model, None);
    assert_eq!(without_mapping, None);
    assert_eq!(without_parent_session, None);
}

#[tokio::test]
async fn test_non_thread_session_does_not_inherit_model_key() {
    let (channel_store, session_store) = create_model_key_test_stores().await;
    let parent_id = create_session_with_model(&session_store, Some("parent-model")).await;
    channel_store
        .save_mapping(
            "feishu",
            "chat-1",
            &parent_id,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let model_key = model_key_for_new_channel_session(
        "feishu",
        "chat-1",
        "chat-1",
        &channel_store,
        &session_store,
    )
    .await
    .unwrap();

    assert_eq!(model_key, None);
}

// Needs a compilable platform adapter; telegram is the test convention.
#[cfg(feature = "telegram")]
#[tokio::test]
async fn test_start_and_shutdown() {
    let (_pool, store) = create_test_pool().await;
    let cancel = CancellationToken::new();
    let hub = ChannelHub::new(store);

    let configs = vec![
        ChannelConfig {
            name: "mock1".to_string(),
            enabled: true,
            platform: crate::channels::PlatformConfig::Telegram {
                token: "fake".to_string(),
            },
            allowed_chats: vec![],
            allowed_users: vec![],
            blocked_chats: vec![],
            blocked_users: vec![],
            chat_users: std::collections::HashMap::new(),
            require_mention: false,
            reply_in_thread: false,
            auto_approve_level: crate::permission::Level::Safe,
            observability: true,
            tool_trace: Some(true),
            mid_run_split: true,
            history_context: 0,
            approval_chat_id: None,
            admin_users: vec![],
            disabled_events: vec![],
            wake_on_reaction: false,
        },
        ChannelConfig {
            name: "mock2".to_string(),
            enabled: true,
            platform: crate::channels::PlatformConfig::Telegram {
                token: "fake2".to_string(),
            },
            allowed_chats: vec![],
            allowed_users: vec![],
            blocked_chats: vec![],
            blocked_users: vec![],
            chat_users: std::collections::HashMap::new(),
            require_mention: false,
            reply_in_thread: false,
            auto_approve_level: crate::permission::Level::Safe,
            observability: true,
            tool_trace: Some(true),
            mid_run_split: true,
            history_context: 0,
            approval_chat_id: None,
            admin_users: vec![],
            disabled_events: vec![],
            wake_on_reaction: false,
        },
    ];

    hub.start_all(
        cancel.clone(),
        cancel.clone(),
        configs,
        std::sync::Weak::new(),
    )
    .await
    .unwrap();

    let channels = hub.list_channels();
    assert_eq!(channels.len(), 2);

    cancel.cancel();
}

// Needs a compilable platform adapter; telegram is the test convention.
#[cfg(feature = "telegram")]
#[tokio::test]
async fn test_disabled_channel_skipped() {
    let (_pool, store) = create_test_pool().await;
    let cancel = CancellationToken::new();
    let ch = ChannelHub::new(store);

    let configs = vec![
        ChannelConfig {
            name: "enabled".to_string(),
            enabled: true,
            platform: PlatformConfig::Telegram {
                token: "fake".into(),
            },
            ..Default::default()
        },
        ChannelConfig {
            name: "disabled".to_string(),
            enabled: false,
            platform: PlatformConfig::Telegram {
                token: "fake".into(),
            },
            ..Default::default()
        },
    ];

    ch.start_all(
        cancel.clone(),
        cancel.clone(),
        configs,
        std::sync::Weak::new(),
    )
    .await
    .unwrap();

    let channels = ch.list_channels();
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].name, "enabled");

    cancel.cancel();
}

// Needs a compilable platform adapter; telegram is the test convention.
#[cfg(feature = "telegram")]
#[tokio::test]
async fn test_skip_existing_channel() {
    let (_pool, store) = create_test_pool().await;
    let cancel = CancellationToken::new();
    let hub = ChannelHub::new(store);

    let config = ChannelConfig {
        name: "only_once".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        ..Default::default()
    };

    hub.start_all(
        cancel.clone(),
        cancel.clone(),
        vec![config.clone()],
        std::sync::Weak::new(),
    )
    .await
    .unwrap();
    assert_eq!(hub.list_channels().len(), 1);

    // Second attempt should be skipped
    hub.start_all(
        cancel.clone(),
        cancel.clone(),
        vec![config],
        std::sync::Weak::new(),
    )
    .await
    .unwrap();
    assert_eq!(hub.list_channels().len(), 1);

    cancel.cancel();
}

#[tokio::test]
async fn test_mock_adapter_send_message() {
    let adapter = MockAdapter::new("test");
    let blocks = vec![ContentBlock::Text {
        text: "hello".into(),
    }];
    adapter.send_message("chat1", blocks, None).await.unwrap();
    let out = adapter.outgoing.lock().await;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "chat1");
}

// ── flush_reply ─────────────────────────────────────────────────────

/// Card-capable mock: records `send_card` payloads and `update_card` patches.
pub struct CardMockAdapter {
    pub cards: tokio::sync::Mutex<Vec<(String, String)>>,
    pub patches: tokio::sync::Mutex<Vec<(String, String)>>,
    pub outgoing: tokio::sync::Mutex<Vec<String>>,
    pub reactions: tokio::sync::Mutex<Vec<(String, String)>>,
    /// When set, `send_card`/`send_message` fail (platform outage).
    pub fail_sends: std::sync::atomic::AtomicBool,
}

impl CardMockAdapter {
    fn new() -> Self {
        Self {
            cards: tokio::sync::Mutex::new(Vec::new()),
            patches: tokio::sync::Mutex::new(Vec::new()),
            outgoing: tokio::sync::Mutex::new(Vec::new()),
            reactions: tokio::sync::Mutex::new(Vec::new()),
            fail_sends: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl PlatformAdapter for CardMockAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true // mock：不依赖真实网络，构造即就绪
    }

    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn send_message(
        &self,
        _external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        if self.fail_sends.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::channels::ChannelError::Platform(
                "mock send_message failure".into(),
            ));
        }
        for block in &_blocks {
            if let ContentBlock::Text { text } = block {
                self.outgoing.lock().await.push(text.clone());
            }
        }
        Ok(Some("msg-1".to_string()))
    }

    async fn send_card(
        &self,
        external_chat_id: &str,
        card_json: &str,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        if self.fail_sends.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::channels::ChannelError::Platform(
                "mock send_card failure".into(),
            ));
        }
        self.cards
            .lock()
            .await
            .push((external_chat_id.to_string(), card_json.to_string()));
        Ok(Some("card-msg-1".to_string()))
    }

    async fn update_card(
        &self,
        message_id: &str,
        card_json: &str,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        self.patches
            .lock()
            .await
            .push((message_id.to_string(), card_json.to_string()));
        Ok(())
    }

    async fn send_reaction(
        &self,
        _external_chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.reactions
            .lock()
            .await
            .push((message_id.to_string(), emoji.to_string()));
        Ok(Some("reaction-1".to_string()))
    }

    fn supports_status_card(&self) -> bool {
        true
    }
}

fn test_routing() -> SessionRouting {
    SessionRouting {
        channel_name: "feishu".to_string(),
        external_chat_id: "chat-1".to_string(),
        reply_msg_id: None,
        mapping_key: "chat-1".to_string(),
        doc_comment: None,
        kind: MappingKind::Normal,
    }
}

fn run_buffer() -> reply::RunReplyBuffer {
    // 长度依赖：回复卡正文选择取"最后一段 + 比它长的最早段"。
    // "Let me check."(13B) > "final answer"(12B) 才保持两段正文形态；
    // 改动任一文本长度会静默翻转所有下游断言的卡片结构。
    let mut buf = reply::RunReplyBuffer::new();
    buf.record_model_end("Let me check.");
    buf.record_tool_start("t1", "shell", Some(r#"{"command":"cargo test"}"#));
    buf.record_tool_end("t1", 2000, false);
    buf.record_model_end("final answer");
    buf
}

#[tokio::test]
async fn flush_reply_card_platform_sends_single_card_with_panel() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    flush_reply(
        &adapter,
        &test_routing(),
        run_buffer().into_reply(),
        true,
        &crate::channels::reply::CardLimits::default(),
    )
    .await;

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, "chat-1");
    let card = &cards[0].1;
    assert!(card.contains("collapsible_panel"));
    assert!(card.contains("final answer"));
    assert!(
        card.contains("Let me check."),
        "earlier text joins the body"
    );
    assert!(card.contains("cargo test"), "tool summary joins the panel");
}

#[tokio::test]
async fn flush_reply_plain_platform_appends_trace_lines() {
    let mock = Arc::new(MockAdapter::new("tg"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    flush_reply(
        &adapter,
        &test_routing(),
        run_buffer().into_reply(),
        true,
        &crate::channels::reply::CardLimits::default(),
    )
    .await;

    let out = mock.outgoing.lock().await;
    assert_eq!(out.len(), 1);
    let ContentBlock::Text { text } = &out[0].1[0] else {
        panic!("expected text block");
    };
    assert!(text.starts_with("Let me check.\n\n---\n\nfinal answer"));
    assert!(text.contains("🐾 0s · 💬 2"));
    assert!(
        text.contains("Let me check."),
        "earlier text in the body section"
    );
    assert!(text.contains("cargo test"));
}

#[tokio::test]
async fn flush_reply_tool_trace_disabled_sends_bare_text() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let plain = Arc::new(MockAdapter::new("plain"));
    let plain_adapter: Arc<dyn PlatformAdapter> = plain.clone();

    // Card platform with tool_trace off: falls back to send_message with the
    // bare text (trace dropped entirely).
    let routing = test_routing();
    flush_reply(
        &adapter,
        &routing,
        run_buffer().into_reply(),
        false,
        &crate::channels::reply::CardLimits::default(),
    )
    .await;
    assert!(mock.cards.lock().await.is_empty(), "no card sent");

    flush_reply(
        &plain_adapter,
        &routing,
        run_buffer().into_reply(),
        false,
        &crate::channels::reply::CardLimits::default(),
    )
    .await;
    let out = plain.outgoing.lock().await;
    assert_eq!(out.len(), 1);
    let ContentBlock::Text { text } = &out[0].1[0] else {
        panic!("expected text block");
    };
    assert_eq!(text, "Let me check.\n\n---\n\nfinal answer");
}

#[tokio::test]
async fn flush_reply_without_text_sends_nothing() {
    let mock = Arc::new(MockAdapter::new("test"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    let mut buf = reply::RunReplyBuffer::new();
    buf.record_tool_start("t1", "read", None);
    buf.record_tool_end("t1", 5, false);

    flush_reply(
        &adapter,
        &test_routing(),
        buf.into_reply(),
        true,
        &crate::channels::reply::CardLimits::default(),
    )
    .await;
    assert!(mock.outgoing.lock().await.is_empty());
}

// Needs a compilable platform adapter; telegram is the test convention.
#[cfg(feature = "telegram")]
#[tokio::test]
async fn test_skip_duplicate_channel() {
    let (_pool, store) = create_test_pool().await;
    let cancel = CancellationToken::new();
    let hub = ChannelHub::new(store);

    // Create a huge number of configs with the same name to trigger skip
    let configs = vec![
        ChannelConfig {
            name: "dup".to_string(),
            enabled: true,
            platform: PlatformConfig::Telegram {
                token: "fake".into(),
            },
            ..Default::default()
        },
        ChannelConfig {
            name: "dup".to_string(),
            enabled: true,
            platform: PlatformConfig::Telegram {
                token: "fake2".into(),
            },
            ..Default::default()
        },
    ];

    // Should succeed but only start one
    hub.start_all(
        cancel.clone(),
        cancel.clone(),
        configs,
        std::sync::Weak::new(),
    )
    .await
    .unwrap();
    assert_eq!(hub.list_channels().len(), 1);

    cancel.cancel();
}

#[test]
fn test_parse_new_aliases() {
    for input in ["/settings", "/set", "/config", "/conf", "/cfg"] {
        assert!(
            matches!(parse_channel_command(Some(input)), ChannelCommand::Settings),
            "{input} 应解析为 Settings"
        );
    }
    assert!(matches!(
        parse_channel_command(Some("/sessions")),
        ChannelCommand::Sessions(0)
    ));
    assert!(matches!(
        parse_channel_command(Some("/ls")),
        ChannelCommand::Sessions(0)
    ));
    assert!(matches!(
        parse_channel_command(Some("/status")),
        ChannelCommand::Status
    ));
    assert!(matches!(
        parse_channel_command(Some("/st")),
        ChannelCommand::Status
    ));
    assert!(matches!(
        parse_channel_command(Some("/permits")),
        ChannelCommand::Permits
    ));
    assert!(matches!(
        parse_channel_command(Some("/perm")),
        ChannelCommand::Permits
    ));
}

#[test]
fn test_parse_model_commands() {
    assert!(matches!(
        parse_channel_command(Some("/models")),
        ChannelCommand::ListModels
    ));
    assert!(matches!(
        parse_channel_command(Some("/ml")),
        ChannelCommand::ListModels
    ));
    assert!(matches!(
        parse_channel_command(Some("  /model\n")),
        ChannelCommand::CurrentModel
    ));
    assert!(matches!(
        parse_channel_command(Some("/model claude-sonnet")),
        ChannelCommand::SwitchModel(ref key) if key == "claude-sonnet"
    ));
    assert!(matches!(
        parse_channel_command(Some("/models@yomi_bot")),
        ChannelCommand::ListModels
    ));
    assert!(matches!(
        parse_channel_command(Some("/model@yomi_bot nova-2")),
        ChannelCommand::SwitchModel(ref key) if key == "nova-2"
    ));
    assert!(matches!(
        parse_channel_command(Some("/models nova-2")),
        ChannelCommand::SwitchModel(ref key) if key == "nova-2"
    ));
}

#[test]
fn test_parse_invalid_model_command() {
    assert!(matches!(
        parse_channel_command(Some("/model one two")),
        ChannelCommand::InvalidModelCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("please use /model nova-2")),
        ChannelCommand::None
    ));
    assert!(matches!(parse_channel_command(None), ChannelCommand::None));
}

#[test]
fn test_parse_rules_command() {
    assert!(matches!(
        parse_channel_command(Some("/rules")),
        ChannelCommand::Rules
    ));
    assert!(matches!(
        parse_channel_command(Some("/rules@yomi_bot")),
        ChannelCommand::Rules
    ));
    // Stray arguments pass through as a plain message (same convention
    // as `/info`); lookalike words stay unknown commands.
    assert!(matches!(
        parse_channel_command(Some("/rules please")),
        ChannelCommand::None
    ));
    assert!(matches!(
        parse_channel_command(Some("/ruleset")),
        ChannelCommand::Unknown(_)
    ));
    assert!(HELP_TEXT.contains("/rules"));
}

#[test]
fn test_parse_existing_commands_from_raw_text() {
    assert!(matches!(
        parse_channel_command(Some("/clear")),
        ChannelCommand::Clear
    ));
    assert!(matches!(
        parse_channel_command(Some("/stop")),
        ChannelCommand::Stop
    ));
    assert!(matches!(
        parse_channel_command(Some("/stop@yomi_bot")),
        ChannelCommand::Stop
    ));
    assert!(matches!(
        parse_channel_command(Some("/steer@yomi_bot inspect the logs")),
        ChannelCommand::Steer(ref text) if text == "inspect the logs"
    ));
    assert!(matches!(
        parse_channel_command(Some("/steer inspect the logs")),
        ChannelCommand::Steer(ref text) if text == "inspect the logs"
    ));
    assert!(matches!(
        parse_channel_command(Some("/queue@yomi_bot run this next")),
        ChannelCommand::Queue(ref text) if text == "run this next"
    ));
    assert!(matches!(
        parse_channel_command(Some("/queue run this next")),
        ChannelCommand::Queue(ref text) if text == "run this next"
    ));
    assert!(matches!(
        parse_channel_command(Some("/steer")),
        ChannelCommand::InvalidSteerCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/queue")),
        ChannelCommand::InvalidQueueCommand
    ));
}

#[test]
fn test_parse_command_aliases() {
    assert!(matches!(
        parse_channel_command(Some("/h")),
        ChannelCommand::Help
    ));
    assert!(matches!(
        parse_channel_command(Some("/i")),
        ChannelCommand::Info
    ));
    assert!(matches!(
        parse_channel_command(Some("/c")),
        ChannelCommand::Clear
    ));
    assert!(matches!(
        parse_channel_command(Some("/c@yomi_bot")),
        ChannelCommand::Clear
    ));
    assert!(matches!(
        parse_channel_command(Some("/s")),
        ChannelCommand::Stop
    ));
    assert!(matches!(
        parse_channel_command(Some("/m")),
        ChannelCommand::CurrentModel
    ));
    assert!(matches!(
        parse_channel_command(Some("/m sonnet")),
        ChannelCommand::SwitchModel(ref key) if key == "sonnet"
    ));
    assert!(matches!(
        parse_channel_command(Some("/q run this next")),
        ChannelCommand::Queue(ref text) if text == "run this next"
    ));
    assert!(matches!(
        parse_channel_command(Some("/t hi there")),
        ChannelCommand::Thread(ref text) if text == "hi there"
    ));
    assert!(matches!(
        parse_channel_command(Some("/sub")),
        ChannelCommand::Subscribe {
            recursive: false,
            target_chat_id: None
        }
    ));
    assert!(matches!(
        parse_channel_command(Some("/unsub")),
        ChannelCommand::Unsubscribe
    ));
    assert!(matches!(
        parse_channel_command(Some("/set")),
        ChannelCommand::Settings
    ));
    // Aliases share the canonical command's argument validation.
    assert!(matches!(
        parse_channel_command(Some("/c now")),
        ChannelCommand::None
    ));
    assert!(matches!(
        parse_channel_command(Some("/q")),
        ChannelCommand::InvalidQueueCommand
    ));
    // Every canonical name shows up in `/help`.
    for (name, _) in COMMANDS {
        assert!(HELP_TEXT.contains(name), "help text missing {name}");
    }
}

#[test]
fn test_parse_unknown_command() {
    // Command-shaped tokens matching nothing report as unknown…
    assert!(matches!(
        parse_channel_command(Some("/claer")),
        ChannelCommand::Unknown(ref cmd) if cmd == "/claer"
    ));
    assert!(matches!(
        parse_channel_command(Some("/foo@yomi_bot")),
        ChannelCommand::Unknown(ref cmd) if cmd == "/foo@yomi_bot"
    ));
    // … while paths and prose pass through to the agent as messages.
    assert!(matches!(
        parse_channel_command(Some("/tmp/foo")),
        ChannelCommand::None
    ));
    assert!(matches!(
        parse_channel_command(Some("/tmp/foo bar")),
        ChannelCommand::None
    ));
    assert!(matches!(
        parse_channel_command(Some("hello")),
        ChannelCommand::None
    ));
}

#[tokio::test]
async fn unknown_command_replies_with_error() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        ..Default::default()
    };
    let msg = ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some("/claer".to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    };

    let reply = handle_incoming_message("mock", &config, &store, kernel, msg, &obs, &adapter)
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("Unknown command `/claer`"), "{reply}");
    assert!(reply.contains("/help"), "{reply}");
}

#[test]
fn test_parse_help_command() {
    assert!(matches!(
        parse_channel_command(Some("/help")),
        ChannelCommand::Help
    ));
    assert!(matches!(
        parse_channel_command(Some("/help@yomi_bot")),
        ChannelCommand::Help
    ));
    assert!(matches!(
        parse_channel_command(Some("/help all")),
        ChannelCommand::HelpAll
    ));
    assert!(matches!(
        parse_channel_command(Some("/help all now")),
        ChannelCommand::None
    ));
    assert!(matches!(
        parse_channel_command(Some("/help extra")),
        ChannelCommand::None
    ));
    assert!(HELP_TEXT.contains("/steer") && HELP_TEXT.contains("/models"));
    // 短版只给高频并指向全量；全量按域分组且每条命令在列。
    assert!(HELP_SHORT.contains("/help all") && HELP_SHORT.contains("/settings"));
    for name in ["/info", "/model", "/watch", "/threads", "/cron", "/bg"] {
        assert!(HELP_TEXT.contains(name), "full help missing {name}");
    }
}

#[test]
fn test_parse_compact_command() {
    assert!(matches!(
        parse_channel_command(Some("/compact")),
        ChannelCommand::Compact
    ));
    assert!(matches!(
        parse_channel_command(Some("/compact@yomi_bot")),
        ChannelCommand::Compact
    ));
    assert!(matches!(
        parse_channel_command(Some("/compact now")),
        ChannelCommand::None
    ));
    // Prefix lookalikes never trigger the command — they report as
    // unknown instead.
    assert!(matches!(
        parse_channel_command(Some("/compaction")),
        ChannelCommand::Unknown(_)
    ));
    assert!(HELP_TEXT.contains("/compact"));
}

#[test]
fn test_parse_restart_command() {
    assert!(matches!(
        parse_channel_command(Some("/restart")),
        ChannelCommand::Restart
    ));
    assert!(matches!(
        parse_channel_command(Some("/restart@yomi_bot")),
        ChannelCommand::Restart
    ));
    assert!(matches!(
        parse_channel_command(Some("/restart now")),
        ChannelCommand::None
    ));
    assert!(HELP_TEXT.contains("/restart"));
}

#[test]
fn test_parse_thread_command() {
    assert!(matches!(
        parse_channel_command(Some("/thread 帮我看看这个问题")),
        ChannelCommand::Thread(text) if text == "帮我看看这个问题"
    ));
    assert!(matches!(
        parse_channel_command(Some("/thread@yomi_bot hi there")),
        ChannelCommand::Thread(text) if text == "hi there"
    ));
    // Text is required — a bare command is a usage error; `/threads`
    // (the reply-in-thread override) parses as its own command.
    assert!(matches!(
        parse_channel_command(Some("/thread")),
        ChannelCommand::InvalidThreadCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/threads hi")),
        ChannelCommand::InvalidThreadsCommand
    ));
    assert!(HELP_TEXT.contains("/thread"));
}

/// `/bind`: no-arg shows the current binding; retargeting is admin-only,
/// adopts unrouted sessions, refuses sessions routed to another chat,
/// and refuses cross-scope binds for doc comments (delivery would target
/// the wrong document).
#[tokio::test]
async fn bind_command_show_adopt_and_guards() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |user: &str, raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    };
    let call = |msg: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            msg,
            &obs,
            &adapter,
        )
    };

    // No binding yet: no-arg shows guidance.
    let reply = call(msg("ou_admin", "/bind")).await.unwrap().unwrap();
    assert!(reply.contains("No session here yet"), "{reply}");

    // An unrouted (e.g. GUI/CLI-created) session to adopt.
    let sid = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: None,
            auto_approve_level: Some(crate::permission::Level::Dangerous),
            tool_blocklist: vec![],
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let bind_cmd = format!("/bind {}", sid.0);

    // Non-admin cannot bind.
    let reply = call(msg("ou_random", &bind_cmd)).await.unwrap().unwrap();
    assert!(reply.contains("Permission denied"), "{reply}");

    // Admin binds: the scope now maps to the session.
    let reply = call(msg("ou_admin", &bind_cmd)).await.unwrap().unwrap();
    assert!(reply.contains("Bound this conversation"), "{reply}");
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        Some(sid.clone())
    );

    // Idempotent re-bind.
    let reply = call(msg("ou_admin", &bind_cmd)).await.unwrap().unwrap();
    assert!(reply.contains("Already bound"), "{reply}");

    // Unknown session id.
    let reply = call(msg("ou_admin", "/bind sess_nope"))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("not found"), "{reply}");

    // No-arg now reports the binding.
    let reply = call(msg("ou_admin", "/bind")).await.unwrap().unwrap();
    assert!(reply.contains(&*sid.0), "{reply}");

    // Cross-chat refusal: the session is routed to oc_1.
    let mut other_chat = msg("ou_admin", &bind_cmd);
    other_chat.external_chat_id = "oc_2".to_string();
    let reply = call(other_chat).await.unwrap().unwrap();
    assert!(reply.contains("refusing to rebind"), "{reply}");

    // Doc-comment scope: a chat-routed session is incompatible (delivery
    // targets the mapping row — sharing would post to the wrong place).
    let mut doc_msg = msg("ou_admin", &bind_cmd);
    doc_msg.external_chat_id = String::new();
    doc_msg.external_message_id = None;
    doc_msg.doc_comment = Some(crate::channels::DocCommentRef {
        file_token: "tok".to_string(),
        file_type: "docx".to_string(),
        comment_id: "c_9".to_string(),
    });
    let reply = call(doc_msg).await.unwrap().unwrap();
    assert!(reply.contains("refusing to rebind"), "{reply}");

    // Malformed: too many args.
    let reply = call(msg("ou_admin", "/bind a b")).await.unwrap().unwrap();
    assert!(reply.contains("Usage"), "{reply}");
}

/// `/bind` retarget semantics: an already-routed session is *moved* (the
/// old scope's mapping row is deleted, so delivery — one row per session —
/// follows the new conversation), and the reply names the displaced
/// session so it can be bound back.
#[tokio::test]
async fn bind_command_move_and_bind_back() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_admin".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    };
    let call = |msg: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            msg,
            &obs,
            &adapter,
        )
    };
    let new_session = || crate::kernel::CreateSessionInput {
        origin: crate::storage::SessionOrigin::User,
        project_id: None,
        working_dir: None,
        auto_approve_level: Some(crate::permission::Level::Dangerous),
        tool_blocklist: vec![],
        model_key: None,
        context_window: None,
    };
    let sid1 = kernel.create_session(new_session()).await.unwrap();
    let sid2 = kernel.create_session(new_session()).await.unwrap();

    // Adopt sid1 at chat level — nothing displaced, no previous to name.
    let reply = call(msg(&format!("/bind {}", sid1.0)))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("Bound this conversation"), "{reply}");
    assert!(!reply.contains("Previously bound"), "{reply}");

    // Retarget the scope to sid2: the reply names sid1 for bind-back, and
    // sid1 loses its only mapping row (unrouted again).
    let reply = call(msg(&format!("/bind {}", sid2.0)))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("Previously bound"), "{reply}");
    assert!(reply.contains(&format!("/bind {}", sid1.0)), "{reply}");
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        Some(sid2.clone())
    );
    assert!(store
        .find_routing_by_session(&sid1)
        .await
        .unwrap()
        .is_none());

    // Binding back works; the reply now names sid2.
    let reply = call(msg(&format!("/bind {}", sid1.0)))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("Bound this conversation"), "{reply}");
    assert!(reply.contains(&*sid2.0), "{reply}");

    // Move: bind sid1 from a thread of the same chat.
    let mut thread_msg = msg(&format!("/bind {}", sid1.0));
    thread_msg.is_group = true;
    thread_msg.thread_id = Some("t1".to_string());
    thread_msg.external_message_id = Some("m2".to_string());
    let reply = call(thread_msg).await.unwrap().unwrap();
    assert!(reply.contains("Moved"), "{reply}");

    // The old scope's row is gone; delivery routing follows the move.
    assert_eq!(store.find_mapping("mock", "oc_1").await.unwrap(), None);
    assert_eq!(
        store.find_mapping("mock", "t1").await.unwrap(),
        Some(sid1.clone())
    );
    let routing = store.find_routing_by_session(&sid1).await.unwrap().unwrap();
    assert_eq!(routing.mapping_key, "t1");
    assert_eq!(routing.external_chat_id, "oc_1");

    // The old conversation got a farewell naming the moved session.
    let outgoing = mock.outgoing.lock().await;
    assert_eq!(outgoing.len(), 1);
    let (chat, blocks) = &outgoing[0];
    assert_eq!(chat, "oc_1");
    let text = blocks_text(blocks);
    assert!(text.contains("has moved"), "{text}");
    assert!(text.contains(&*sid1.0), "{text}");
    drop(outgoing);
}

// ── Chat-level command scope (reply_in_thread) ──────────────────────

/// Test rig for chat-level command tests: a Feishu-shaped config with
/// `reply_in_thread` on, plus a `call` driving the handler directly.
struct ChatLevelRig {
    store: Arc<dyn ChannelStore>,
    kernel: Arc<Kernel>,
    mock: Arc<MockAdapter>,
    obs: Arc<ObsTracker>,
    config: ChannelConfig,
    /// Keeps the kernel's data dir alive (dropped last, after the kernel).
    _tmp: tempfile::TempDir,
}

impl ChatLevelRig {
    async fn new() -> Self {
        let (_pool, store) = create_test_pool().await;
        let store: Arc<dyn ChannelStore> = store;
        let tmp = tempfile::TempDir::new().unwrap();
        let mut kconfig = crate::config::Config {
            data_dir: tmp.path().to_path_buf(),
            ..crate::config::Config::default()
        };
        kconfig.finalize();
        let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
        let mock = Arc::new(MockAdapter::new("mock"));
        let obs = Arc::new(ObsTracker::new());
        let config = ChannelConfig {
            name: "mock".to_string(),
            enabled: true,
            platform: PlatformConfig::Feishu {
                app_id: "app".to_string(),
                app_secret: "secret".to_string(),
            },
            admin_users: vec!["user-1".to_string()],
            reply_in_thread: true,
            ..Default::default()
        };
        Self {
            store,
            kernel,
            mock,
            obs,
            config,
            _tmp: tmp,
        }
    }

    async fn call(&self, msg: ChannelMessage) -> Result<Option<String>> {
        let adapter: Arc<dyn PlatformAdapter> = self.mock.clone();
        handle_incoming_message(
            "mock",
            &self.config,
            &self.store,
            Arc::clone(&self.kernel),
            msg,
            &self.obs,
            &adapter,
        )
        .await
    }

    async fn new_session(&self) -> SessionId {
        self.kernel
            .create_session(crate::kernel::CreateSessionInput {
                origin: crate::storage::SessionOrigin::User,
                project_id: None,
                working_dir: None,
                auto_approve_level: Some(crate::permission::Level::Dangerous),
                tool_blocklist: vec![],
                model_key: None,
                context_window: None,
            })
            .await
            .unwrap()
    }
}

fn chat_level_cmd(raw: &str) -> ChannelMessage {
    let mut msg = channel_message(None, true, true);
    msg.raw_text = Some(raw.to_string());
    msg
}

/// Chat-level command feedback in a `reply_in_thread` group lands in the
/// main flow (no anchor); the same command inside a thread stays
/// anchored to the command message.
#[tokio::test]
async fn help_card_anchor_follows_command_scope() {
    let rig = ChatLevelRig::new().await;
    rig.mock
        .status_card_ok
        .store(true, std::sync::atomic::Ordering::Relaxed);

    rig.call(chat_level_cmd("/help")).await.unwrap();
    let mut threaded = channel_message(Some("t1"), true, true);
    threaded.raw_text = Some("/help".to_string());
    rig.call(threaded).await.unwrap();

    let cards = rig.mock.cards.lock().await;
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].2, None, "chat-level feedback must not anchor");
    assert_eq!(
        cards[1].2.as_deref(),
        Some("msg-1"),
        "in-thread feedback anchors to the command message"
    );
    // Bare /help carries the short list plus the platform reaction
    // legend (rig platform = feishu).
    assert!(
        cards[0].1.contains("**Reactions**"),
        "legend: {}",
        cards[0].1
    );
    assert!(
        cards[0].1.contains("`[马上]` accepted"),
        "legend: {}",
        cards[0].1
    );
    assert!(cards[0].1.contains("/help all"), "pointer: {}", cards[0].1);
}

/// bg 卡标题标真实作用域（面板契约，见 docs/design/channel-panels.md）。
#[test]
fn background_tasks_card_titles_state_scope() {
    let card = crate::channels::hub_handlers::background_tasks_card(None, &[], &[], false);
    assert!(card.contains("🖥 Background tasks · this session"), "{card}");
    let card = crate::channels::hub_handlers::background_tasks_card(None, &[], &[], true);
    assert!(card.contains("🖥 Background tasks · all sessions"), "{card}");
}

/// `/clear` at chat level addresses the chat session — honestly
/// reporting when there is none (the message-id key could never match
/// a session, and the old code claimed success for that no-op).
#[tokio::test]
async fn clear_at_chat_level_addresses_the_chat_session() {
    let rig = ChatLevelRig::new().await;

    let reply = rig.call(chat_level_cmd("/clear")).await.unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("No session here yet — nothing to clear.")
    );

    let sid = rig.new_session().await;
    rig.store
        .save_mapping("mock", "chat-1", &sid, "chat-1", None, MappingKind::Normal)
        .await
        .unwrap();
    let reply = rig.call(chat_level_cmd("/clear")).await.unwrap();
    assert_eq!(reply.as_deref(), Some("🧹 Context cleared."));
}

/// `/stop` at chat level addresses the chat session (same scope rule).
#[tokio::test]
async fn stop_at_chat_level_addresses_the_chat_session() {
    let rig = ChatLevelRig::new().await;

    let reply = rig.call(chat_level_cmd("/stop")).await.unwrap();
    assert_eq!(reply.as_deref(), Some("No active session to stop."));

    let sid = rig.new_session().await;
    rig.store
        .save_mapping("mock", "chat-1", &sid, "chat-1", None, MappingKind::Normal)
        .await
        .unwrap();
    let reply = rig.call(chat_level_cmd("/stop")).await.unwrap();
    assert_eq!(reply.as_deref(), Some("⏹ Stopped."));
}

/// `/rules` replies with both layers exactly as the prompt injection
/// reads them — channel rules by chat id, session rules by the bound
/// session — and stays honest about absent layers.
#[tokio::test]
async fn rules_command_shows_both_layers() {
    let rig = ChatLevelRig::new().await;
    let data_dir = rig._tmp.path().to_path_buf();

    // Channel rules only (no session bound): shown; the session layer
    // says so instead of claiming "(none)".
    let channel_dir = data_dir.join("channels").join("rules");
    std::fs::create_dir_all(&channel_dir).unwrap();
    std::fs::write(channel_dir.join("chat-1.md"), "用中文回答。").unwrap();

    rig.call(chat_level_cmd("/rules")).await.unwrap();
    let text = last_outgoing_text(&rig.mock).await;
    assert!(text.contains("用中文回答。"), "{text}");
    assert!(text.contains("no session here yet"), "{text}");

    // Bind a chat session with its own rules file: both layers appear.
    let sid = rig.new_session().await;
    rig.store
        .save_mapping("mock", "chat-1", &sid, "chat-1", None, MappingKind::Normal)
        .await
        .unwrap();
    let session_dir = data_dir.join("sessions").join("rules");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join(format!("{}.md", sid.0)), "只答本话题。\n").unwrap();

    rig.call(chat_level_cmd("/rules")).await.unwrap();
    let text = last_outgoing_text(&rig.mock).await;
    assert!(text.contains("用中文回答。"), "{text}");
    assert!(text.contains("只答本话题。"), "{text}");
    assert!(text.contains("wins conflicts"), "{text}");
    // The session layer names the bound session id (scoped claim).
    assert!(text.contains(&format!("(`{sid}`)")), "{text}");

    // A chat without any rules gets explicit "(none)" markers.
    let mut other = chat_level_cmd("/rules");
    other.external_chat_id = "chat-2".to_string();
    other.external_message_id = Some("m9".to_string());
    rig.call(other).await.unwrap();
    let text = last_outgoing_text(&rig.mock).await;
    assert!(text.contains("(none)"), "{text}");
}

/// `/rules` in a watch-on chat answers with the observer session's
/// rules even from inside a thread — every message there is mirrored to
/// the chat-keyed observer, so that is the session whose rules are in
/// effect; a thread-scope lookup would falsely claim "no session yet".
#[tokio::test]
async fn rules_command_in_watched_chat_shows_observer_rules() {
    let rig = ChatLevelRig::new().await;
    let data_dir = rig._tmp.path().to_path_buf();

    let observer = rig.new_session().await;
    rig.store
        .save_mapping(
            "mock",
            "chat-1",
            &observer,
            "chat-1",
            None,
            MappingKind::Watch,
        )
        .await
        .unwrap();
    let session_dir = data_dir.join("sessions").join("rules");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(
        session_dir.join(format!("{}.md", observer.0)),
        "观察者规则：只在被问到时说话。",
    )
    .unwrap();

    let mut threaded = chat_level_cmd("/rules");
    threaded.thread_id = Some("t1".to_string());
    rig.call(threaded).await.unwrap();
    let text = last_outgoing_text(&rig.mock).await;
    assert!(text.contains("观察者规则：只在被问到时说话。"), "{text}");
    assert!(!text.contains("no session here yet"), "{text}");
}

/// `/compact` at chat level addresses the chat session (same scope
/// rule) — honest when there is none.
#[tokio::test]
async fn compact_at_chat_level_addresses_the_chat_session() {
    let rig = ChatLevelRig::new().await;

    let reply = rig.call(chat_level_cmd("/compact")).await.unwrap();
    assert_eq!(reply.as_deref(), Some("No session to compact."));

    // With a chat session bound the lookup hits — the ack then depends
    // on the status-card/bus path, but it must not be the no-session
    // answer (locks the key switch).
    let sid = rig.new_session().await;
    rig.store
        .save_mapping("mock", "chat-1", &sid, "chat-1", None, MappingKind::Normal)
        .await
        .unwrap();
    let reply = rig.call(chat_level_cmd("/compact")).await.unwrap();
    assert_ne!(
        reply.as_deref(),
        Some("No session to compact."),
        "must address the chat session: {reply:?}"
    );
}

/// `/bind` at chat level binds the chat scope — not the command
/// message's own id, a scope no follow-up ever reaches in
/// `reply_in_thread` mode.
#[tokio::test]
async fn bind_at_chat_level_binds_the_chat_scope() {
    let rig = ChatLevelRig::new().await;
    let sid = rig.new_session().await;

    let reply = rig
        .call(chat_level_cmd(&format!("/bind {}", sid.0)))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("Bound this conversation"), "{reply}");
    assert_eq!(
        rig.store.find_mapping("mock", "chat-1").await.unwrap(),
        Some(sid.clone())
    );
    assert_eq!(rig.store.find_mapping("mock", "msg-1").await.unwrap(), None);
}

/// `/status` and `/usage`: admin-gated daemon reports; the admin gets a
/// card, and at chat level it lands in the main flow (scope rule).
#[tokio::test]
async fn status_and_usage_require_admin_and_card_into_main_flow() {
    let rig = ChatLevelRig::new().await;
    rig.mock
        .status_card_ok
        .store(true, std::sync::atomic::Ordering::Relaxed);

    for raw in ["/status", "/usage"] {
        let mut outsider = chat_level_cmd(raw);
        outsider.external_user_id = "ou_random".to_string();
        let reply = rig.call(outsider).await.unwrap();
        assert_eq!(
            reply.as_deref(),
            Some("Permission denied: not in admin_users."),
            "{raw}"
        );
    }
    assert!(rig.mock.cards.lock().await.is_empty());

    let reply = rig.call(chat_level_cmd("/status")).await.unwrap();
    assert!(reply.is_none(), "status answers via card: {reply:?}");
    let reply = rig.call(chat_level_cmd("/usage")).await.unwrap();
    assert!(reply.is_none(), "usage answers via card: {reply:?}");

    let cards = rig.mock.cards.lock().await;
    assert_eq!(cards.len(), 2);
    assert!(cards[0].1.contains("🩺 Runtime"), "card: {}", cards[0].1);
    assert!(
        cards[0].1.contains("**Active runs**"),
        "card: {}",
        cards[0].1
    );
    assert!(cards[1].1.contains("📊 Usage · 7d"), "card: {}", cards[1].1);
    assert!(
        cards[1].1.contains("**Total (7d)**"),
        "card: {}",
        cards[1].1
    );
    assert_eq!(cards[0].2, None, "chat-level feedback must not anchor");
    assert_eq!(cards[1].2, None, "chat-level feedback must not anchor");
}

/// `/restart` (admin-only): the ack goes out inline via the adapter —
/// never through the spawned reply path, which the shutdown could abort —
/// and only then is the restart requested.
#[tokio::test]
async fn test_restart_command_gate_and_trigger() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        require_mention: false,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |user: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some("/restart".to_string()),
        content: vec![ContentBlock::Text {
            text: "/restart".to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    };

    // Non-admin: denied via the normal reply path; nothing sent inline.
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("ou_random"),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Permission denied: not in admin_users.")
    );
    assert!(mock.outgoing.lock().await.is_empty());

    // Admin on a daemon without lifecycle support: polite refusal.
    assert!(!kernel.can_restart());
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("ou_admin"),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Restart is not supported by this daemon.")
    );
    assert!(mock.outgoing.lock().await.is_empty());

    // Admin with lifecycle support: inline ack, then the restart request.
    let (restart_tx, mut restart_rx) = mpsc::channel(1);
    *kernel.restart_slot().lock().unwrap() = Some(restart_tx);
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        kernel,
        msg("ou_admin"),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None, "ack sent inline, nothing for the reply path");
    restart_rx.try_recv().expect("restart requested");
    let outgoing = mock.outgoing.lock().await;
    assert_eq!(outgoing.len(), 1);
    assert_eq!(outgoing[0].0, "oc_1");
    let ContentBlock::Text { text } = &outgoing[0].1[0] else {
        panic!("expected text ack");
    };
    assert!(text.contains("Restarting daemon"), "ack: {text}");
}

/// `/thread <text>` (one-shot): the trigger runs with a forced
/// `reply_in_thread` — its session keys by the command's own message id
/// — and follow-ups inside the opened thread adopt that session via
/// the thread root instead of starting a thread-id-keyed one.
#[tokio::test]
async fn test_thread_command_one_shot_and_adoption() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let base = |msg_id: &str, raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // Bare command → usage.
    let reply = handle(base("m0", "/thread")).await.unwrap();
    assert!(
        reply
            .as_deref()
            .is_some_and(|r| r.contains("Usage: `/thread <text>`")),
        "{reply:?}"
    );

    // One-shot trigger: the session keys by the command's own message
    // id (the future thread root).
    let reply = handle(base("m1", "/thread 看看这个")).await.unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "m1")
        .await
        .unwrap()
        .expect("thread session under the root key");

    // A follow-up inside the opened thread resolves to the root-keyed
    // session — no thread-keyed row appears at all.
    let mut follow_up = base("m2", "继续");
    follow_up.thread_id = Some("omt_1".to_string());
    follow_up.root_id = Some("m1".to_string());
    follow_up.parent_id = Some("om_bot".to_string());
    let reply = handle(follow_up).await.unwrap();
    assert_eq!(reply, None);
    assert!(
        store.find_mapping("mock", "omt_1").await.unwrap().is_none(),
        "no thread-keyed mapping row (unified root key)"
    );
    assert_eq!(
        store.find_mapping("mock", "m1").await.unwrap(),
        Some(sid),
        "the follow-up kept the /thread session"
    );
}

/// 话题首条事件缺 `root_id`（映射落 `thread_id`）、后续事件带 `root_id`
/// 时复用同一 session 同一行（真实 `handle_incoming_message` 链路），
/// 且映射建行后 `/model` 与 `/subscribe` 的作用域键与投递行 `mapping_key` 一致。
#[tokio::test]
async fn inbound_thread_key_drift_reuses_session_and_aligns_commands() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![
            crate::provider::ModelConfig {
                name: "m1".into(),
                ..Default::default()
            },
            crate::provider::ModelConfig {
                name: "m2".into(),
                ..Default::default()
            },
        ],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        reply_in_thread: true,
        ..Default::default()
    };
    let msg = |msg_id: &str, raw: &str, root: Option<&str>| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: Some("omt_live".to_string()),
        root_id: root.map(str::to_string),
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };

    handle_incoming_message(
        "mock",
        &config,
        &store,
        kernel.clone(),
        msg("om_first", "第一条", None),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    let sid = store
        .find_mapping("mock", "omt_live")
        .await
        .unwrap()
        .expect("first message maps under thread_id");

    handle_incoming_message(
        "mock",
        &config,
        &store,
        kernel.clone(),
        msg("om_second", "我就是说……", Some("om_root_live")),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(
        store.find_mapping("mock", "omt_live").await.unwrap(),
        Some(sid.clone())
    );
    assert_eq!(
        store.find_mapping("mock", "om_root_live").await.unwrap(),
        None,
        "root-carrying follow-up must not open a parallel mapping"
    );
    let routing = store
        .find_routing_by_session(&sid)
        .await
        .unwrap()
        .expect("session routed");
    assert_eq!(routing.mapping_key, "omt_live");
    assert_eq!(routing.reply_msg_id.as_deref(), Some("om_second"));

    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        kernel.clone(),
        msg("/model m2", "/model m2", Some("om_root_live")),
        &obs,
        &adapter,
    )
    .await
    .unwrap()
    .unwrap_or_default();
    assert!(reply.contains("Switched to `m2`"), "{reply}");
    assert_eq!(kernel.get_session_model(&sid).await, "m2");
    assert_eq!(
        store.find_mapping("mock", "om_root_live").await.unwrap(),
        None
    );

    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        kernel.clone(),
        msg("om_sub", "/subscribe", Some("om_root_live")),
        &obs,
        &adapter,
    )
    .await
    .unwrap()
    .unwrap_or_default();
    assert!(reply.contains("Subscribed to this thread"), "{reply}");
    let subs = store
        .list_matching_run_subscriptions("mock", &routing.mapping_key, "oc_1")
        .await
        .unwrap();
    assert!(
        subs.iter()
            .any(|s| s.scope_key == routing.mapping_key && s.subscriber_open_id == "ou_1"),
        "subscription scope matches routing.mapping_key"
    );
    assert_eq!(
        store.find_mapping("mock", "om_root_live").await.unwrap(),
        None
    );

    kernel.stop().await;
}

/// Private chat: in-thread follow-ups carry no `root_id` at all — the
/// thread's root is fetched from the platform once (cached), and the
/// follow-up resolves to the `/thread` session under the canonical
/// root key. No thread-keyed mapping row is ever written.
#[tokio::test]
async fn test_thread_followup_without_root_id_resolves_root() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let base = |msg_id: &str, raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // One-shot `/thread`: session keyed by the command's message id.
    let reply = handle(base("m1", "/thread 看看这个")).await.unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "m1")
        .await
        .unwrap()
        .expect("thread session under the root key");

    // The platform knows the root; the event doesn't carry it.
    mock.thread_roots
        .lock()
        .await
        .insert("omt_1".to_string(), "m1".to_string());

    let mut follow_up = base("m2", "继续");
    follow_up.thread_id = Some("omt_1".to_string());
    let reply = handle(follow_up).await.unwrap();
    assert_eq!(reply, None);
    assert!(
        store.find_mapping("mock", "omt_1").await.unwrap().is_none(),
        "no thread-keyed mapping row (unified root key)"
    );
    assert_eq!(
        store.find_mapping("mock", "m1").await.unwrap(),
        Some(sid.clone()),
        "the follow-up resolved to the /thread session"
    );
    assert_eq!(
        mock.thread_root_calls.lock().await.len(),
        1,
        "the root lookup runs once per fresh thread"
    );

    // Later messages hit the adapter's cache — no further backing
    // lookup even if the backing source forgets the root.
    mock.thread_roots.lock().await.clear();
    let mut follow_up2 = base("m3", "再继续");
    follow_up2.thread_id = Some("omt_1".to_string());
    let _ = handle(follow_up2).await.unwrap();
    assert_eq!(
        mock.thread_root_calls.lock().await.len(),
        1,
        "the root cache must skip the backing lookup"
    );
    assert!(
        store.find_mapping("mock", "omt_1").await.unwrap().is_none(),
        "still no thread-keyed row"
    );
    assert_eq!(
        store.find_mapping("mock", "m1").await.unwrap(),
        Some(sid),
        "still the /thread session"
    );
}

/// An in-thread trigger whose root has no session starts a fresh
/// thread-keyed session (a human-created thread the bot never joined).
#[tokio::test]
async fn test_thread_followup_without_root_mapping_starts_fresh() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    mock.thread_roots
        .lock()
        .await
        .insert("omt_9".to_string(), "om_stranger".to_string());

    let msg = ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some("看看".to_string()),
        content: vec![ContentBlock::Text {
            text: "看看".to_string(),
        }],
        image_keys: vec![],
        thread_id: Some("omt_9".to_string()),
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    };
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg,
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None);
    assert!(
        store.find_mapping("mock", "omt_9").await.unwrap().is_some(),
        "a fresh session keys by the thread id"
    );
    assert!(
        store
            .find_mapping("mock", "om_stranger")
            .await
            .unwrap()
            .is_none(),
        "nothing keys by the unmapped root"
    );
}

/// `/thread` inside an existing thread is an error — the command
/// promises a new thread it can't create. Refusing (instead of
/// degrading to a plain trigger) also removes any temptation to fork
/// a parallel session into the same visible thread.
#[tokio::test]
async fn test_thread_command_inside_existing_thread_errors() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let in_thread = |msg_id: &str, raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_root".to_string()),
        parent_id: Some("om_root".to_string()),
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // A plain in-thread trigger claims the thread (thread-id key).
    let reply = handle(in_thread("m1", "hi")).await.unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "omt_1")
        .await
        .unwrap()
        .expect("thread session");

    // `/thread` in the same thread: refused, no root-keyed fork, the
    // thread session untouched.
    let reply = handle(in_thread("m2", "/thread 继续")).await.unwrap();
    assert!(
        reply
            .as_deref()
            .is_some_and(|r| r.contains("Already in a thread")),
        "{reply:?}"
    );
    assert!(
        store
            .find_mapping("mock", "om_root")
            .await
            .unwrap()
            .is_none(),
        "in-thread /thread must not fork a root-keyed session"
    );
    assert_eq!(
        store.find_mapping("mock", "omt_1").await.unwrap(),
        Some(sid)
    );
}

/// Poll until the (async) session-title fallback lands, or time out.
async fn wait_for_title(
    kernel: &Arc<crate::kernel::Kernel>,
    sid: &crate::types::SessionId,
) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let session = kernel.get_session(sid).await.unwrap();
        if let Some(title) = session.title {
            return title;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "title not set in time"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// A channel trigger titles the session from the user's bare text —
/// not from the adapter's metadata header on msg.content, and not
/// from injected chat history merged ahead of it (the bugs behind
/// all-Untitled / garbage-titled channel sessions).
#[tokio::test]
async fn channel_trigger_titles_session_from_user_text_not_history() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    // History noise ("earlier"/"latest") must not leak into the title.
    let mock = Arc::new(HistoryMockAdapter::default());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        ChannelMessage {
            external_chat_id: "oc_1".to_string(),
            external_user_id: "ou_1".to_string(),
            external_message_id: Some("trigger".to_string()),
            is_mention: true,
            raw_text: Some("标题应该是这句话".to_string()),
            // Production shape: the agent-facing content carries the
            // adapter's metadata header ahead of the user's text.
            content: vec![ContentBlock::Text {
                text: "[2026-08-04 10:00:00][from_user_id: ou_1][chat_id: oc_1][platform: feishu]\n标题应该是这句话".to_string(),
            }],
            image_keys: vec![],
            thread_id: None,
            root_id: None,
            parent_id: None,
            is_group: true,
            create_time: Some(300),
            doc_comment: None,
        },
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "oc_1")
        .await
        .unwrap()
        .expect("session created");
    let title = wait_for_title(&kernel, &sid).await;
    assert_eq!(title, "标题应该是这句话");
    kernel.stop().await;
}

/// An image-only first message (no raw text) gets no title input at
/// all — a header-only content block must not become the title.
#[tokio::test]
async fn image_only_trigger_leaves_session_untitled() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        ChannelMessage {
            external_chat_id: "oc_1".to_string(),
            external_user_id: "ou_1".to_string(),
            external_message_id: Some("m1".to_string()),
            is_mention: true,
            raw_text: None,
            content: vec![ContentBlock::Text {
                text:
                    "[2026-08-04 10:00:00][from_user_id: ou_1][chat_id: oc_1][platform: feishu]\n"
                        .to_string(),
            }],
            image_keys: vec!["img_1".to_string()],
            thread_id: None,
            root_id: None,
            parent_id: None,
            is_group: false,
            create_time: None,
            doc_comment: None,
        },
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "oc_1")
        .await
        .unwrap()
        .expect("session created");

    // Give any (misguided) title task a chance to run; none should fire.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(kernel.get_session(&sid).await.unwrap().title.is_none());
    kernel.stop().await;
}

/// `/thread <text>` titles the session by the payload text, without
/// the command token.
#[tokio::test]
async fn thread_command_titles_session_from_payload_text() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        ChannelMessage {
            external_chat_id: "oc_1".to_string(),
            external_user_id: "ou_1".to_string(),
            external_message_id: Some("m1".to_string()),
            is_mention: true,
            raw_text: Some("/thread 看看这个".to_string()),
            content: vec![ContentBlock::Text {
                text: "/thread 看看这个".to_string(),
            }],
            image_keys: vec![],
            thread_id: None,
            root_id: None,
            parent_id: None,
            is_group: true,
            create_time: None,
            doc_comment: None,
        },
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "m1")
        .await
        .unwrap()
        .expect("session created");
    let title = wait_for_title(&kernel, &sid).await;
    assert_eq!(title, "看看这个");
    kernel.stop().await;
}

/// `/thread <text>` 的模型侧 steer 保留适配器身份头（agent 能看到发起人
/// 与锚点），正文去掉 `/thread` 命令词、用实际任务文本。
#[tokio::test]
async fn thread_command_steer_carries_metadata_header() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let msg = ChannelMessage {
        external_chat_id: "oc_thread_hdr".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some("/thread 看看这个".to_string()),
        content: vec![ContentBlock::Text {
            text: "[2026-10-04 08:00:00][from: 李华儒 (ou_1)][chat_id: oc_thread_hdr][msg_id: m1][platform: feishu]\n/thread 看看这个".to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg,
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "m1")
        .await
        .unwrap()
        .expect("session created");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let msgs = kernel.list_messages(&sid).await.unwrap_or_default();
        let hit = msgs.iter().find_map(|m| match m {
            crate::types::SessionMessage::Steer(u)
                if u.content
                    .iter()
                    .filter_map(ContentBlock::as_text)
                    .any(|t| t.contains("看看这个")) =>
            {
                Some(u)
            }
            _ => None,
        });
        if let Some(u) = hit {
            let text = u
                .content
                .iter()
                .filter_map(ContentBlock::as_text)
                .collect::<String>();
            assert!(text.contains("[from: 李华儒 (ou_1)]"), "{text}");
            assert!(text.ends_with("\n看看这个"), "{text}");
            assert!(!text.contains("/thread"), "command token leaked: {text}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "thread steer never landed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    kernel.stop().await;
}

/// `/steer` 与 `/queue` 的管理面条目取用户正文（`item.text` 不带身份头或
/// 命令词），图片块数与文件占位延迟下载改写（saved 路径）保持不变。
#[tokio::test]
async fn steer_and_queue_carry_metadata_header() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let msg = |mid: &str, text: &str, image_keys: Vec<String>| {
        ChannelMessage {
            external_chat_id: "oc_sq".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(mid.to_string()),
        is_mention: true,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: format!(
                "[2026-10-04 09:00:00][from: 李华儒 (ou_1)][chat_id: oc_sq][msg_id: {mid}][platform: feishu]\n{text}"
            ),
        }],
        image_keys,
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
        }
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };
    // 先占住 run（黑洞模型挂起），后续 /steer、/queue 均落 mailbox pending。
    handle(msg("m0", "blocker", vec![])).await.unwrap();
    let sid = store
        .find_mapping("mock", "oc_sq")
        .await
        .unwrap()
        .expect("session created");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if kernel.get_session(&sid).await.unwrap().phase == "streaming" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "agent not blocked");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // /steer 带图：图片经延迟下载随 steer 进入（与 /queue 同路径）。
    *mock.image_download_ok.lock().await = true;
    handle(msg("m1", "/steer 插一句", vec!["img_s".to_string()]))
        .await
        .unwrap();
    // /queue 带文件：占位符经延迟下载改写为 saved 路径（与普通消息同路径）。
    *mock.file_behavior.lock().await = "ok";
    handle(msg(
        "m2",
        "/queue 排个队 [file: 数据.csv (lark_file_key: fk_1)]",
        vec![],
    ))
    .await
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let snap = kernel.mailbox_snapshot(&sid).await;
        if snap.steer.len() == 1 && snap.queue.len() == 1 {
            assert_eq!(snap.steer[0].text.as_deref(), Some("插一句"));
            assert!(snap.steer[0].has_image, "steer image flag kept");
            let q_text = snap.queue[0].text.as_deref().unwrap_or("");
            for needle in ["排个队", "(saved:"] {
                assert!(q_text.contains(needle), "missing {needle}: {q_text}");
            }
            assert!(!q_text.contains("/queue"), "command token leaked: {q_text}");
            assert!(
                !q_text.contains("[platform:"),
                "header leaked into item.text: {q_text}"
            );
            let steer_item = &snap.steer[0];
            assert!(
                steer_item.blocks_len >= 2,
                "image block must ride along: blocks_len={}",
                steer_item.blocks_len
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "steer/queue never landed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    kernel.stop().await;
}

/// `/queue` 落普通用户消息（非 steer），管理面 `item.text` 为纯用户正文，
/// 不带 `/q` `/queue`（含粘连在 mention 后、`@bot` 后缀）或身份头，保留
/// 原始换行与非 bot 提及，不动正文里后续出现的 `/q` `/queue`。
#[tokio::test]
async fn queue_command_strips_command_token_from_body() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let header = |mid: &str| {
        format!(
            "[2026-10-04 09:00:00][from: 李华儒 (ou_1)][chat_id: oc_qstrip][msg_id: {mid}][platform: feishu]"
        )
    };
    let msg = |mid: &str, raw: &str, body: &str| ChannelMessage {
        external_chat_id: "oc_qstrip".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(mid.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: format!("{}\n{body}", header(mid)),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };
    handle(msg("m0", "blocker", "blocker")).await.unwrap();
    let sid = store
        .find_mapping("mock", "oc_qstrip")
        .await
        .unwrap()
        .expect("session created");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if kernel.get_session(&sid).await.unwrap().phase == "streaming" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "agent not blocked");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // (raw_text, content 正文, 期望入队正文) —— raw_text 与 content 的差异
    // 按各适配器真实关系构造（剥 bot mention vs 保留 mention 原文）。
    let cases: [(&str, &str, &str); 6] = [
        (
            "/q  后补第一行\n第二行",
            "/q  后补第一行\n第二行",
            "后补第一行\n第二行",
        ),
        ("/queue 用全名", "<@ou_bot>小嘟 /queue 用全名", "用全名"),
        (
            "/q 比较 /q 和 /queue",
            "<@ou_bot>小嘟/q 比较 /q 和 /queue",
            "比较 /q 和 /queue",
        ),
        ("/q 带后缀", "@my_bot /q 带后缀", "带后缀"),
        ("/queue 带后缀", "/queue@my_bot 带后缀", "带后缀"),
        (
            "/q 让 <@ou_2>张三 看下",
            "<@ou_bot>小嘟 /q 让 <@ou_2>张三 看下",
            "让 <@ou_2>张三 看下",
        ),
    ];
    for (idx, (raw, body, _)) in cases.iter().enumerate() {
        let mid = format!("mq{idx}");
        handle(msg(&mid, raw, body)).await.unwrap();
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let snap = kernel.mailbox_snapshot(&sid).await;
        if snap.queue.len() == cases.len() {
            let got: Vec<&str> = snap
                .queue
                .iter()
                .map(|i| i.text.as_deref().unwrap_or(""))
                .collect();
            let expected: Vec<&str> = cases.iter().map(|(_, _, want)| *want).collect();
            assert_eq!(got, expected);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "queue never landed: {snap:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    kernel.stop().await;
}

/// 文档评论里的 `/queue` 同样剥命令词（含 `@bot/q` 粘连原文），落库普通
/// `Role::User` 消息保留评论元数据头与 `> 引用` 段。直接断言落库结果以
/// 避开空闲会话立即消费 `mailbox.normal` 的窗口竞态。
#[tokio::test]
async fn doc_comment_queue_strips_command_token() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: true,
        ..Default::default()
    };
    let head = "[2026-10-04 09:00:00][from_user_id: ou_1][platform: feishu][doc: docx:tok_docq][comment_id: c_q1]";
    let msg = ChannelMessage {
        external_chat_id: String::new(),
        external_user_id: "ou_1".to_string(),
        external_message_id: None,
        is_mention: true,
        raw_text: Some("/q 评论排队正文".to_string()),
        content: vec![ContentBlock::Text {
            text: format!("{head}\n> 引用原文\n\n@bot/q 评论排队正文"),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: Some(1000),
        doc_comment: Some(crate::channels::DocCommentRef {
            file_token: "tok_docq".to_string(),
            file_type: "docx".to_string(),
            comment_id: "c_q1".to_string(),
        }),
    };
    handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg,
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    let key = crate::channels::doc_comment_session_key("docx", "tok_docq");
    let sid = store
        .find_mapping("mock", &key)
        .await
        .unwrap()
        .expect("doc session created");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let msgs = kernel.list_messages(&sid).await.unwrap_or_default();
        let found = msgs.iter().find_map(|m| match m {
            crate::types::SessionMessage::User(u)
                if u.content
                    .iter()
                    .filter_map(ContentBlock::as_text)
                    .any(|t| t.contains("评论排队正文")) =>
            {
                Some(u)
            }
            _ => None,
        });
        if let Some(u) = found {
            let text = u
                .content
                .iter()
                .filter_map(ContentBlock::as_text)
                .collect::<String>();
            assert_eq!(text, format!("{head}\n> 引用原文\n\n评论排队正文"));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "user message never persisted"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    kernel.stop().await;
}

/// `yomi channel new-thread`: posts the anchor, creates a session keyed
/// by it (in-thread follow-ups adopt it), injects the task — and with a
/// `--title`, the task is posted separately as the thread opener.
#[tokio::test]
async fn channel_new_thread_runs_task_in_session_keyed_by_anchor() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    // Blackhole model: the run hangs on the model call, so the steered
    // task message lands in the transcript for content assertions.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    let mock = Arc::new(MockAdapter::new("mock"));
    mock.issue_ids
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let hub = ChannelHub::new(Arc::clone(&store));
    hub.instances.insert(
        "mock".to_string(),
        ChannelInstance::test_instance(config.clone(), Arc::clone(&adapter)),
    );

    // Default: the task text itself is the anchor.
    let out = hub
        .create_thread_in_chat(&kernel, None, "feishu", "oc_1", None, "调研 X")
        .await
        .unwrap();
    assert_eq!(out["root_id"].as_str(), Some("msg-1"));
    assert_eq!(out["thread_url"].as_str(), Some("link://oc_1/msg-1"));
    assert_eq!(last_outgoing_text(&mock).await, "调研 X");
    let sid = out["session_id"].as_str().unwrap().to_string();
    let mapped = store
        .find_mapping("mock", "msg-1")
        .await
        .unwrap()
        .expect("session created");
    assert_eq!(mapped.0.as_str(), sid);
    let title = wait_for_title(&kernel, &SessionId::from(sid.clone())).await;
    assert_eq!(title, "调研 X");
    // The thread-opening steer carries the synthesized identity header,
    // not a bare "[From User] 调研 X".
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let msgs = kernel
            .list_messages(&SessionId::from(sid.clone()))
            .await
            .unwrap_or_default();
        let hit = msgs.iter().find(|m| format!("{m:?}").contains("调研 X"));
        if let Some(m) = hit {
            let blob = format!("{m:?}");
            assert!(blob.contains("[from: yomi-cli]"), "{blob}");
            assert!(blob.contains("[msg_id: msg-1]"), "{blob}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "task steer never landed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // With --title: the root carries the title, the task opens the thread.
    let out = hub
        .create_thread_in_chat(&kernel, None, "feishu", "oc_1", Some("📌 X"), "调研 X 详情")
        .await
        .unwrap();
    assert_eq!(out["root_id"].as_str(), Some("msg-2"));
    let outgoing = mock.outgoing.lock().await;
    let texts: Vec<String> = outgoing
        .iter()
        .filter_map(|(_, blocks)| match blocks.first() {
            Some(ContentBlock::Text { text }) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["调研 X", "📌 X", "调研 X 详情"]);
    drop(outgoing);

    // Resolution errors: unknown channel, unsupported platform.
    assert!(hub
        .create_thread_in_chat(&kernel, Some("nope"), "feishu", "oc_1", None, "x")
        .await
        .is_err());
    hub.instances.insert(
        "tg".to_string(),
        ChannelInstance::test_instance(
            ChannelConfig {
                name: "tg".to_string(),
                platform: PlatformConfig::Telegram {
                    token: "fake".into(),
                },
                ..config.clone()
            },
            Arc::clone(&adapter),
        ),
    );
    let err = hub
        .create_thread_in_chat(&kernel, Some("tg"), "telegram", "chat", None, "x")
        .await;
    assert!(err.is_err(), "telegram has no threads");
    kernel.stop().await;
}

/// `/thread` works in private chats too (Feishu threads exist there):
/// the session keys by the command's message id — never hijacking the
/// chat-level session — and in-thread follow-ups adopt it. Telegram
/// has no threads and is refused.
#[tokio::test]
async fn test_thread_command_private_chat_and_platform_gate() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let msg = |msg_id: &str, raw: &str, is_group: bool| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group,
        create_time: None,
        doc_comment: None,
    };
    let feishu = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    // Private chat: the one-shot thread keys by the command's message
    // id, leaving the chat-level session key alone.
    let reply = handle_incoming_message(
        "mock",
        &feishu,
        &store,
        Arc::clone(&kernel),
        msg("m1", "/thread hi", false),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None);
    let sid = store
        .find_mapping("mock", "m1")
        .await
        .unwrap()
        .expect("private /thread session under the message id");
    assert!(store.find_mapping("mock", "oc_1").await.unwrap().is_none());

    // A private in-thread follow-up adopts it.
    let mut follow_up = msg("m2", "继续", false);
    follow_up.thread_id = Some("omt_1".to_string());
    follow_up.root_id = Some("m1".to_string());
    follow_up.parent_id = Some("om_bot".to_string());
    let reply = handle_incoming_message(
        "mock",
        &feishu,
        &store,
        Arc::clone(&kernel),
        follow_up,
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply, None);
    assert!(
        store.find_mapping("mock", "omt_1").await.unwrap().is_none(),
        "no thread-keyed mapping row (unified root key)"
    );
    assert_eq!(store.find_mapping("mock", "m1").await.unwrap(), Some(sid));

    // Telegram group: no thread support.
    let telegram = ChannelConfig {
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        ..feishu.clone()
    };
    let reply = handle_incoming_message(
        "mock",
        &telegram,
        &store,
        Arc::clone(&kernel),
        msg("m3", "/thread hi", true),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("This platform does not support threads.")
    );
    assert!(store.find_mapping("mock", "m3").await.unwrap().is_none());
}

#[test]
fn test_longer_words_are_not_commands() {
    // Exact matching must not hijack longer words ("/clearance" would
    // trigger the destructive /clear otherwise) — they report as unknown
    // commands instead of reaching the agent.
    assert!(matches!(
        parse_channel_command(Some("/clearance")),
        ChannelCommand::Unknown(_)
    ));
    assert!(matches!(
        parse_channel_command(Some("/helpful")),
        ChannelCommand::Unknown(_)
    ));
    assert!(matches!(
        parse_channel_command(Some("/stopping")),
        ChannelCommand::Unknown(_)
    ));
    assert!(matches!(
        parse_channel_command(Some("/information")),
        ChannelCommand::Unknown(_)
    ));
    // … but the @bot suffix still works.
    assert!(matches!(
        parse_channel_command(Some("/clear@yomi_bot")),
        ChannelCommand::Clear
    ));
}

fn model_info(name: &str, model_id: &str, context_window: u32) -> crate::kernel::ModelInfo {
    crate::kernel::ModelInfo {
        name: name.to_string(),
        model_id: model_id.to_string(),
        provider: "anthropic".to_string(),
        context_window,
    }
}

#[test]
fn test_format_model_list_marks_current_model() {
    let models = vec![
        model_info("claude", "claude-sonnet", 200_000),
        model_info("nova", "nova-2", 256_000),
    ];

    let output = format_model_list(&models, "nova");

    assert!(output.contains("`claude` · anthropic · `claude-sonnet` · 200k ctx"));
    assert!(output.contains("`nova` · anthropic · `nova-2` · 256k ctx **← current**"));
    assert!(output.contains("/model <model_key>"));
}

#[test]
fn test_format_current_and_unknown_model() {
    let models = vec![model_info("nova", "nova-2", 256_000)];

    let current = format_current_model(&models, "nova");
    assert!(current.contains("`nova` · anthropic · `nova-2` · 256k ctx"));

    let unknown = format_unknown_model("missing", &models);
    assert!(unknown.contains("Model `missing` was not found"));
    assert!(unknown.contains("Available model keys: `nova`"));
}

fn channel_message(
    thread_id: Option<&str>,
    is_group: bool,
    has_message_id: bool,
) -> ChannelMessage {
    ChannelMessage {
        external_chat_id: "chat-1".to_string(),
        external_user_id: "user-1".to_string(),
        external_message_id: has_message_id.then(|| "msg-1".to_string()),
        is_mention: true,
        raw_text: None,
        content: vec![],
        image_keys: vec![],
        thread_id: thread_id.map(str::to_string),
        root_id: None,
        parent_id: None,
        is_group,
        create_time: None,
        doc_comment: None,
    }
}

#[test]
fn reply_anchor_keeps_in_thread_replies_anchored() {
    let msg = channel_message(Some("thread-1"), true, true);
    // Regardless of the config, in-thread messages anchor to the trigger.
    assert_eq!(reply_anchor(&msg, false).as_deref(), Some("msg-1"));
    assert_eq!(reply_anchor(&msg, true).as_deref(), Some("msg-1"));
}

#[test]
fn reply_anchor_respects_reply_in_thread_config() {
    let group_msg = channel_message(None, true, true);
    assert_eq!(reply_anchor(&group_msg, false), None);
    assert_eq!(reply_anchor(&group_msg, true).as_deref(), Some("msg-1"));
}

#[test]
fn reply_anchor_private_chats_follow_effective_rit() {
    // DMs anchor only when their effective reply_in_thread is on (a
    // per-chat opt-in); the channel config reaching this fn already
    // includes that resolution.
    let private_msg = channel_message(None, false, true);
    assert_eq!(reply_anchor(&private_msg, false), None);
    assert_eq!(reply_anchor(&private_msg, true).as_deref(), Some("msg-1"));
}

#[test]
fn reply_anchor_requires_message_id() {
    let msg = channel_message(None, true, false);
    assert_eq!(reply_anchor(&msg, true), None);
}

#[test]
fn command_reply_anchor_chat_level_feedback_stays_in_main_flow() {
    // A top-level group message in reply_in_thread mode: command
    // feedback — including unknown/malformed commands — addresses the
    // chat as a whole and does not open a one-reply thread.
    let msg = channel_message(None, true, true);
    assert_eq!(
        command_reply_anchor(&msg, true, &ChannelCommand::Info),
        None
    );
    assert_eq!(
        command_reply_anchor(&msg, true, &ChannelCommand::Unknown("/infp".to_string())),
        None
    );
    assert_eq!(
        command_reply_anchor(&msg, true, &ChannelCommand::InvalidThreadsCommand),
        None
    );
}

#[test]
fn command_reply_anchor_chat_level_triggers_open_a_thread() {
    // Run triggers are the only chat-level messages whose reply anchors
    // — the anchor is what opens the conversation's thread.
    let msg = channel_message(None, true, true);
    for cmd in [
        ChannelCommand::None,
        ChannelCommand::Steer("x".to_string()),
        ChannelCommand::Queue("x".to_string()),
        ChannelCommand::Thread("x".to_string()),
    ] {
        assert_eq!(
            command_reply_anchor(&msg, true, &cmd).as_deref(),
            Some("msg-1")
        );
    }
}

#[test]
fn command_reply_anchor_elsewhere_matches_reply_anchor() {
    // In-thread commands stay anchored (the reply stays in the thread).
    let threaded = channel_message(Some("thread-1"), true, true);
    assert_eq!(
        command_reply_anchor(&threaded, true, &ChannelCommand::Info).as_deref(),
        Some("msg-1")
    );
    // reply_in_thread off: group feedback was never anchored.
    let group = channel_message(None, true, true);
    assert_eq!(
        command_reply_anchor(&group, false, &ChannelCommand::Info),
        None
    );
    // Private chats never anchor.
    let private = channel_message(None, false, true);
    assert_eq!(
        command_reply_anchor(&private, true, &ChannelCommand::Info),
        None
    );
}

#[test]
fn command_session_key_chat_level_addresses_the_chat() {
    // reply_in_thread keys top-level messages by their own id — a scope
    // no follow-up ever reaches; session commands there address the chat.
    let msg = channel_message(None, true, true);
    assert_eq!(command_session_key(&msg, true, "chat-1", "msg-1"), "chat-1");
}

#[test]
fn command_session_key_elsewhere_addresses_the_conversation() {
    let mut threaded = channel_message(Some("thread-1"), true, true);
    threaded.root_id = Some("root-1".to_string());
    assert_eq!(
        command_session_key(&threaded, true, "chat-1", "root-1"),
        "root-1"
    );
    // reply_in_thread off: unchanged (the mapping key already is the chat).
    let top = channel_message(None, true, true);
    assert_eq!(
        command_session_key(&top, false, "chat-1", "chat-1"),
        "chat-1"
    );
    let private = channel_message(None, false, true);
    assert_eq!(
        command_session_key(&private, true, "chat-1", "chat-1"),
        "chat-1"
    );
}

#[test]
fn status_usage_command_parse() {
    assert!(matches!(
        parse_channel_command(Some("/status")),
        ChannelCommand::Status
    ));
    assert!(matches!(
        parse_channel_command(Some("/usage")),
        ChannelCommand::Usage(7)
    ));
    assert!(matches!(
        parse_channel_command(Some("/u 30")),
        ChannelCommand::Usage(30)
    ));
    assert!(matches!(
        parse_channel_command(Some("/usage@yomi_bot 90")),
        ChannelCommand::Usage(90)
    ));
    for raw in ["/usage 0", "/usage 91", "/usage abc", "/usage 7 extra"] {
        assert!(
            matches!(
                parse_channel_command(Some(raw)),
                ChannelCommand::InvalidUsageCommand
            ),
            "{raw}"
        );
    }
    // No-arg commands with extra args are not commands (existing
    // convention: they pass through as message text).
    assert!(matches!(
        parse_channel_command(Some("/status now")),
        ChannelCommand::None
    ));
}

#[test]
fn format_runtime_status_lines() {
    let boot = chrono::Utc::now() - chrono::Duration::hours(3);
    let body = format_runtime_status(
        boot,
        2,
        3,
        1,
        Some(6),
        &[ChannelInfo {
            name: "feishu".to_string(),
            status: ChannelStatus::Connecting,
        }],
    );
    assert!(body.contains("up 3h"), "{body}");
    assert!(body.contains("**Active runs**: 2"), "{body}");
    assert!(body.contains("**Background shells**: 3"), "{body}");
    assert!(body.contains("**Running subagents**: 1"), "{body}");
    assert!(body.contains("**Cron jobs**: 6 active"), "{body}");
    assert!(body.contains("feishu (up)"), "{body}");

    // A cleanly-exited receiver renders as stopped.
    let body = format_runtime_status(
        boot,
        0,
        0,
        0,
        None,
        &[ChannelInfo {
            name: "tg".to_string(),
            status: ChannelStatus::Idle,
        }],
    );
    assert!(body.contains("tg (stopped)"), "{body}");

    // No cron store / no channels: those lines are omitted entirely.
    let body = format_runtime_status(boot, 0, 0, 0, None, &[]);
    assert!(!body.contains("Cron jobs"), "{body}");
    assert!(!body.contains("Channels"), "{body}");
}

#[test]
fn format_usage_sections() {
    let summary = crate::storage::usage::UsageSummary {
        prompt_tokens: 8_000_000,
        completion_tokens: 4_400_000,
        cached_tokens: 3_100_000,
        request_count: 482,
    };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let day = |date: &str, total: u64, req: u64| crate::storage::usage::DailyUsage {
        date: date.to_string(),
        prompt_tokens: total / 2,
        completion_tokens: total / 2,
        cached_tokens: 0,
        request_count: req,
        models: vec![],
    };
    let daily = vec![day("2026-08-24", 2_100_000, 88), day(&today, 1_800_000, 67)];
    let models = vec![crate::storage::usage::ModelUsage {
        model: "k3-hs".to_string(),
        provider: "openai".to_string(),
        prompt_tokens: 6_000_000,
        completion_tokens: 2_200_000,
        cached_tokens: 0,
        request_count: 301,
    }];
    let body = format_usage(7, &summary, &daily, &models);
    assert!(
        body.contains("**Total (7d)**: 12.4m tok (3.1m cached) · 482 req"),
        "{body}"
    );
    assert!(body.contains("**Today**: 1.8m tok · 67 req"), "{body}");
    assert!(body.contains("`k3-hs` · 8.2m tok · 301 req"), "{body}");
    assert!(body.contains("08-24 · 2.1m tok · 88 req"), "{body}");

    // The latest daily row is not today → no Today line.
    let body = format_usage(7, &summary, &daily[..1], &models);
    assert!(!body.contains("**Today**"), "{body}");
}

#[tokio::test]
async fn test_is_channel_session() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store.clone());

    let sid = SessionId::new();
    assert!(!hub.is_channel_session(&sid).await);

    store
        .save_mapping(
            "tg_bot",
            "12345",
            &sid,
            "chat123",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();
    assert!(hub.is_channel_session(&sid).await);

    // Unrelated session remains non-channel.
    assert!(!hub.is_channel_session(&SessionId::new()).await);
}

#[test]
fn mapping_key_reply_in_thread_top_level_message_starts_new_session() {
    // Top-level group message: no root_id/thread_id yet (the thread is only
    // opened by the bot's reply), so it keys by its own message id.
    let msg = channel_message(None, true, true);
    assert_eq!(session_mapping_key(&msg, "chat-1", true), "msg-1");
}

#[test]
fn mapping_key_reply_in_thread_follow_up_joins_root_session() {
    // In-thread message: Feishu sets root_id to the thread's root message,
    // so the follow-up joins the session started by that message.
    let mut msg = channel_message(Some("thread-1"), true, true);
    msg.root_id = Some("msg-root".to_string());
    assert_eq!(session_mapping_key(&msg, "chat-1", true), "msg-root");
}

#[test]
fn mapping_key_reply_in_thread_legacy_thread_falls_back_to_thread_id() {
    // Thread message without root_id (older data / unusual shapes) still
    // keys by thread_id.
    let msg = channel_message(Some("thread-1"), true, true);
    assert_eq!(session_mapping_key(&msg, "chat-1", true), "thread-1");
}

#[test]
fn mapping_key_reply_in_thread_private_chat_keys_like_a_group() {
    // With the DM's effective reply_in_thread on (per-chat opt-in), a
    // top-level DM keys by its own message id like a group does; the
    // session split is identical, only the DM default differs.
    let mut msg = channel_message(None, false, true);
    msg.root_id = Some("msg-root".to_string());
    assert_eq!(session_mapping_key(&msg, "chat-1", true), "msg-1");
    // Effective rit off → the DM stays one chat-scoped session.
    assert_eq!(session_mapping_key(&msg, "chat-1", false), "chat-1");
}

#[test]
fn mapping_key_reply_in_thread_quote_reply_starts_own_session() {
    // Plain quote-reply (root_id set, but NOT inside any thread): keys by
    // its own message id so it starts a fresh session — the bot's
    // reply_in_thread answer opens a new thread anchored at this message,
    // whose follow-ups then carry root_id = this message's id.
    let mut msg = channel_message(None, true, true);
    msg.root_id = Some("old-msg".to_string());
    assert_eq!(session_mapping_key(&msg, "chat-1", true), "msg-1");
}

#[test]
fn mapping_key_without_reply_in_thread_unchanged() {
    // Quote-reply in a group with reply_in_thread off: root_id is ignored.
    let mut msg = channel_message(None, true, true);
    msg.root_id = Some("msg-root".to_string());
    assert_eq!(session_mapping_key(&msg, "chat-1", false), "chat-1");

    // Thread messages still key by thread_id as before.
    let msg = channel_message(Some("thread-1"), true, true);
    assert_eq!(session_mapping_key(&msg, "chat-1", false), "thread-1");
}

fn doc_comment_msg() -> ChannelMessage {
    let mut msg = channel_message(None, false, false);
    msg.external_chat_id = String::new();
    msg.doc_comment = Some(crate::channels::DocCommentRef {
        file_token: "tok123".to_string(),
        file_type: "docx".to_string(),
        comment_id: "c_1".to_string(),
    });
    msg
}

#[test]
fn mapping_key_doc_comment_keys_by_document() {
    let msg = doc_comment_msg();
    // One session per DOCUMENT — all its comment threads share it,
    // regardless of reply_in_thread or which comment triggered.
    assert_eq!(session_mapping_key(&msg, "", false), "doc:docx:tok123");
    assert_eq!(session_mapping_key(&msg, "", true), "doc:docx:tok123");

    // A different comment thread of the same document still keys the same.
    let mut msg = doc_comment_msg();
    msg.doc_comment.as_mut().unwrap().comment_id = "c_2".to_string();
    assert_eq!(session_mapping_key(&msg, "", false), "doc:docx:tok123");

    // And a whole-document comment (sentinel id, set in comment.rs) too.
    let mut msg = doc_comment_msg();
    msg.doc_comment.as_mut().unwrap().comment_id = crate::channels::WHOLE_COMMENT_ID.to_string();
    assert_eq!(session_mapping_key(&msg, "", false), "doc:docx:tok123");
}

#[tokio::test]
async fn doc_comment_threads_of_one_document_share_a_session() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    // Comment thread c_1 triggers: creates the document's session, target c_1.
    let (sid1, reused1) = get_or_create_session(
        "feishu",
        &store,
        &kernel,
        "",
        "doc:docx:tok123",
        Some("c_1"),
        MappingKind::Normal,
    )
    .await
    .unwrap();
    assert!(!reused1);
    let r1 = store.find_routing_by_session(&sid1).await.unwrap().unwrap();
    assert_eq!(r1.doc_comment.as_ref().unwrap().comment_id, "c_1");

    // Comment thread c_2 of the SAME document reuses the session and moves
    // the delivery target to the thread that triggered this run.
    let (sid2, reused2) = get_or_create_session(
        "feishu",
        &store,
        &kernel,
        "",
        "doc:docx:tok123",
        Some("c_2"),
        MappingKind::Normal,
    )
    .await
    .unwrap();
    assert!(reused2, "one document shares one session");
    assert_eq!(sid2, sid1);
    let r2 = store.find_routing_by_session(&sid2).await.unwrap().unwrap();
    assert_eq!(
        r2.doc_comment.as_ref().unwrap().comment_id,
        "c_2",
        "delivery target follows the latest trigger"
    );

    // A different document is a different session.
    let (sid3, _) = get_or_create_session(
        "feishu",
        &store,
        &kernel,
        "",
        "doc:docx:tok999",
        Some("c_1"),
        MappingKind::Normal,
    )
    .await
    .unwrap();
    assert_ne!(sid3, sid1);
}

/// Chat-scoped commands (`/mention` `/threads` `/watch` `/settings`
/// `/cron`) are refused in a doc-comment session — they have no chat to act
/// on, and running them would create a bogus empty-key session and leak
/// onto every doc-comment session of the channel.
#[tokio::test]
async fn doc_comment_chat_scoped_commands_are_refused() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let doc = |raw: &str| ChannelMessage {
        external_chat_id: String::new(),
        external_user_id: "ou_admin".to_string(),
        external_message_id: None,
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: Some(crate::channels::DocCommentRef {
            file_token: "tok".to_string(),
            file_type: "docx".to_string(),
            comment_id: "c_1".to_string(),
        }),
    };

    for cmd in ["/mention", "/threads", "/watch", "/settings", "/cron"] {
        let reply = handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            doc(cmd),
            &obs,
            &adapter,
        )
        .await
        .unwrap()
        .expect("a refusal reply");
        assert!(
            reply.contains("not available for doc comment sessions"),
            "{cmd} -> {reply}"
        );
    }
    // None of them created the bogus empty-key session.
    assert_eq!(store.find_mapping("mock", "").await.unwrap(), None);
}

/// `/model` in a doc comment switches *that document's session* only — no
/// chat fan-out (which would hit every doc-comment session) and no bogus
/// empty-key session.
#[tokio::test]
async fn doc_comment_model_switch_is_session_scoped() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![
            crate::provider::ModelConfig {
                name: "m1".into(),
                ..Default::default()
            },
            crate::provider::ModelConfig {
                name: "m2".into(),
                ..Default::default()
            },
        ],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        ..Default::default()
    };
    let doc = |raw: &str, tok: &str| ChannelMessage {
        external_chat_id: String::new(),
        external_user_id: "ou_a".to_string(),
        external_message_id: None,
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: Some(crate::channels::DocCommentRef {
            file_token: tok.to_string(),
            file_type: "docx".to_string(),
            comment_id: "c_1".to_string(),
        }),
    };
    let call = |msg: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            msg,
            &obs,
            &adapter,
        )
    };

    // Two documents, both on m1.
    for tok in ["tokA", "tokB"] {
        call(doc("/model m1", tok)).await.unwrap().unwrap();
    }
    let a = store
        .find_mapping("mock", "doc:docx:tokA")
        .await
        .unwrap()
        .unwrap();
    let b = store
        .find_mapping("mock", "doc:docx:tokB")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kernel.get_session_model(&a).await, "m1");

    // Switch doc A only.
    let reply = call(doc("/model m2", "tokA")).await.unwrap().unwrap();
    assert!(reply.contains("Switched to `m2`"), "{reply}");
    assert_eq!(kernel.get_session_model(&a).await, "m2");
    assert_eq!(
        kernel.get_session_model(&b).await,
        "m1",
        "other doc-comment sessions must not be switched"
    );
    // No bogus empty-key session.
    assert_eq!(store.find_mapping("mock", "").await.unwrap(), None);
}

#[test]
fn doc_comment_messages_parse_commands() {
    // Commands work in doc comments; the reply routes into the comment
    // thread (see send_command_reply), not any chat.
    let mut msg = doc_comment_msg();
    msg.raw_text = Some("/clear".to_string());
    assert!(matches!(
        parse_channel_command(msg.raw_text.as_deref()),
        ChannelCommand::Clear
    ));
    // Plain comment text is not a command.
    msg.raw_text = Some("这句话怎么样".to_string());
    assert!(matches!(
        parse_channel_command(msg.raw_text.as_deref()),
        ChannelCommand::None
    ));
}

#[tokio::test]
async fn command_reply_for_doc_comment_goes_to_comment_thread() {
    let mock = Arc::new(MockAdapter::new("feishu"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let msg = doc_comment_msg();

    send_command_reply(&adapter, &msg, None, "🧹 Context cleared.".to_string())
        .await
        .unwrap();

    let replies = mock.comment_replies.lock().await;
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, "c_1");
    assert_eq!(replies[0].1, "🧹 Context cleared.");
    assert!(mock.outgoing.lock().await.is_empty(), "no chat message");
}

#[tokio::test]
async fn command_reply_for_chat_message_goes_to_chat() {
    let mock = Arc::new(MockAdapter::new("feishu"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let msg = channel_message(None, false, true);

    send_command_reply(&adapter, &msg, None, "🧹 Context cleared.".to_string())
        .await
        .unwrap();

    let outgoing = mock.outgoing.lock().await;
    assert_eq!(outgoing.len(), 1);
    assert_eq!(outgoing[0].0, "chat-1");
    assert!(mock.comment_replies.lock().await.is_empty());
}

#[tokio::test]
async fn deliver_reply_doc_comment_goes_to_comment_thread() {
    let mock = Arc::new(MockAdapter::new("feishu"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();
    let routing = SessionRouting {
        channel_name: "feishu".to_string(),
        external_chat_id: String::new(),
        reply_msg_id: None,
        mapping_key: "doc:docx:tok123".to_string(),
        doc_comment: Some(crate::channels::DocCommentRef {
            file_token: "tok123".to_string(),
            file_type: "docx".to_string(),
            comment_id: "c_1".to_string(),
        }),
        kind: MappingKind::Normal,
    };

    let delivered = deliver_reply(
        &obs,
        &adapter,
        &routing,
        Some(run_buffer().into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    assert_eq!(delivered.as_deref(), Some("reply-1"));
    let replies = mock.comment_replies.lock().await;
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, "c_1");
    assert!(replies[0].1.contains("final answer"));
    // Nothing went to any chat surface.
    assert!(mock.outgoing.lock().await.is_empty());
}

#[tokio::test]
async fn deliver_reply_doc_comment_chunks_long_text() {
    let mock = Arc::new(MockAdapter::new("feishu"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();
    let routing = SessionRouting {
        channel_name: "feishu".to_string(),
        external_chat_id: String::new(),
        reply_msg_id: None,
        mapping_key: "doc:docx:tok123".to_string(),
        doc_comment: Some(crate::channels::DocCommentRef {
            file_token: "tok123".to_string(),
            file_type: "docx".to_string(),
            comment_id: "c_1".to_string(),
        }),
        kind: MappingKind::Normal,
    };
    let mut buf = reply::RunReplyBuffer::new();
    buf.record_model_end(&"字".repeat(4500));

    deliver_reply(
        &obs,
        &adapter,
        &routing,
        Some(buf.into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let replies = mock.comment_replies.lock().await;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0].1.chars().count(), 4000);
    assert_eq!(replies[1].1.chars().count(), 500);
}

#[test]
fn chat_level_message_only_for_top_level_in_thread_mode() {
    // Top-level group message in reply_in_thread mode → chat-level.
    let msg = channel_message(None, true, true);
    assert!(is_chat_level_message(&msg, true));

    // In-thread message → thread session.
    let mut msg = channel_message(Some("thread-1"), true, true);
    assert!(!is_chat_level_message(&msg, true));
    // Quote-reply (root_id set, no thread) → its own new session, not
    // chat-level.
    msg.root_id = Some("msg-root".to_string());
    assert!(!is_chat_level_message(&msg, true));

    // Top-level private message with effective rit on → chat-level too
    // (DMs follow the same rule once opted in via /threads).
    let msg = channel_message(None, false, true);
    assert!(is_chat_level_message(&msg, true));
    assert!(!is_chat_level_message(&msg, false));

    // reply_in_thread off → never chat-level.
    let msg = channel_message(None, true, true);
    assert!(!is_chat_level_message(&msg, false));
}

#[test]
fn test_parse_info_command() {
    assert!(matches!(
        parse_channel_command(Some("/info")),
        ChannelCommand::Info
    ));
    assert!(matches!(
        parse_channel_command(Some("/info@yomi_bot")),
        ChannelCommand::Info
    ));
    assert!(matches!(
        parse_channel_command(Some("/info extra")),
        ChannelCommand::None
    ));
}

#[test]
fn test_parse_approval_commands() {
    assert!(matches!(
        parse_channel_command(Some("/permits")),
        ChannelCommand::Permits
    ));
    assert!(matches!(
        parse_channel_command(Some("/permits@yomi_bot")),
        ChannelCommand::Permits
    ));
    assert!(matches!(
        parse_channel_command(Some("/approve 3")),
        ChannelCommand::Approve { id: 3, perm: None }
    ));
    assert!(matches!(
        parse_channel_command(Some("/approve 3 edit")),
        ChannelCommand::Approve {
            id: 3,
            perm: Some(_)
        }
    ));
    assert!(matches!(
        parse_channel_command(Some("/deny 3")),
        ChannelCommand::Deny { id: 3 }
    ));

    // Malformed: missing/invalid ids, extra arguments.
    assert!(matches!(
        parse_channel_command(Some("/approve")),
        ChannelCommand::InvalidApprovalCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/approve abc")),
        ChannelCommand::InvalidApprovalCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/approve 3 edit extra")),
        ChannelCommand::InvalidApprovalCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/deny")),
        ChannelCommand::InvalidApprovalCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/deny 3 4")),
        ChannelCommand::InvalidApprovalCommand
    ));
    // Prefix lookalikes report as unknown commands.
    assert!(matches!(
        parse_channel_command(Some("/approved 3")),
        ChannelCommand::Unknown(_)
    ));
}

#[test]
fn test_format_session_info() {
    let now = chrono::Utc::now();
    let session = crate::types::SessionResponse {
        id: SessionId::new(),
        phase: "idle".to_string(),
        title: None,
        parent_id: None,
        project_id: None,
        working_dir: None,
        message_count: 7,
        created_at: now - chrono::Duration::hours(3),
        updated_at: now - chrono::Duration::minutes(5),
        auto_approve_level: Some("dangerous".to_string()),
        model_key: None,
        template: None,
        origin: crate::storage::SessionOrigin::User,
    };
    let models = vec![model_info("nova", "nova-2", 256_000)];

    let out = format_session_info(&session, "nova", &models, 0, &[], Some(45_056), "dangerous");
    assert!(out.contains(&format!("- **ID**: `{}`", session.id.0)));
    assert!(out.contains("- **Model**: `nova` · anthropic · `nova-2` · 256k ctx (default)"));
    assert!(out.contains("- **Context**: 45.1k/256.0k (18%)"));
    assert!(out.contains("- **Status**: idle"));
    assert!(out.contains("- **Created**: 3h ago · **Active**: 5m ago"));
    assert!(out.contains("- **Permission**: dangerous"));
    assert!(out.contains("- **Subagents**: 0 running"));
    assert!(out.contains("- **Background shells**: 0"));

    // Persisted model key drops the (default) marker; shells are listed.
    let session = crate::types::SessionResponse {
        model_key: Some("nova".to_string()),
        ..session
    };
    let shells = vec![crate::agent::BackgroundShellTask {
        task_id: "sh-1".to_string(),
        session_id: session.id.clone(),
        pid: 42,
        command: "cargo test".to_string(),
        output_path: "/tmp/sh-1.log".to_string(),
        started_at: now - chrono::Duration::minutes(9),
    }];
    let out = format_session_info(&session, "nova", &models, 2, &shells, None, "dangerous");
    assert!(out.contains("- **Model**: `nova` · anthropic · `nova-2` · 256k ctx\n"));
    assert!(out.contains("- **Context**: —"));
    assert!(out.contains("- **Subagents**: 2 running"));
    assert!(out.contains("- **Background shells**: 1\n  - `cargo test` · pid 42 · 9m ago"));
}

#[test]
fn test_format_watch_line() {
    let on = crate::channels::ChannelWatchStatus {
        on: true,
        session_id: Some("sess_1".to_string()),
    };
    assert_eq!(
        format_watch_line(&on).unwrap(),
        "- **Watch**: on · observer `sess_1`"
    );

    // Paused or never watched: no line at all — the line exists only
    // while the chat is actively watched.
    for status in [
        crate::channels::ChannelWatchStatus {
            on: false,
            session_id: Some("sess_1".to_string()),
        },
        crate::channels::ChannelWatchStatus {
            on: false,
            session_id: None,
        },
    ] {
        assert!(format_watch_line(&status).is_none());
    }
}

#[test]
fn test_format_channel_line() {
    let msg = ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: None,
        is_mention: false,
        raw_text: None,
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    assert_eq!(
        format_channel_line("feishu", "main", &msg),
        "- **Channel**: feishu · `main` · chat `oc_1`"
    );

    // Inside a thread: the thread id rides along.
    let msg = ChannelMessage {
        thread_id: Some("omt_1".to_string()),
        root_id: Some("omt_1".to_string()),
        ..msg
    };
    assert_eq!(
        format_channel_line("feishu", "main", &msg),
        "- **Channel**: feishu · `main` · chat `oc_1` · thread `omt_1`"
    );

    // Doc comments name their document instead (chat-scoped ids are empty).
    let msg = ChannelMessage {
        external_chat_id: String::new(),
        thread_id: None,
        root_id: None,
        doc_comment: Some(crate::channels::DocCommentRef {
            file_token: "tok123".to_string(),
            file_type: "docx".to_string(),
            comment_id: "c_1".to_string(),
        }),
        ..msg
    };
    assert_eq!(
        format_channel_line("feishu", "main", &msg),
        "- **Channel**: feishu · `main` · doc `tok123` (docx) · comment `c_1`"
    );

    // The whole-doc sentinel renders as words, not the raw "whole" id.
    let msg = ChannelMessage {
        doc_comment: Some(crate::channels::DocCommentRef {
            file_token: "tok123".to_string(),
            file_type: "docx".to_string(),
            comment_id: crate::channels::WHOLE_COMMENT_ID.to_string(),
        }),
        ..msg
    };
    assert_eq!(
        format_channel_line("feishu", "main", &msg),
        "- **Channel**: feishu · `main` · doc `tok123` (docx) · whole-doc comment"
    );
}

#[test]
fn test_format_rules() {
    // Both layers present: both bodies appear under their headers, the
    // session layer naming its session id.
    let body = format_rules(Some("说中文"), Some("只答本话题"), Some("sess_1"));
    assert!(body.contains("**Channel rules**"));
    assert!(body.contains("说中文"));
    assert!(body.contains("**Session rules** (`sess_1`)"));
    assert!(body.contains("只答本话题"));

    // Absent layers are explicit ("(none)"), never silently dropped.
    let body = format_rules(None, None, Some("sess_1"));
    assert_eq!(body.matches("(none)").count(), 2);

    // No session in this scope: called out instead of "(none)".
    let body = format_rules(Some("说中文"), None, None);
    assert!(body.contains("no session here yet"));

    // A session-less reply never shows session rules.
    let body = format_rules(None, Some("orphaned"), None);
    assert!(!body.contains("orphaned"));
}

#[tokio::test]
async fn session_context_tokens_picks_latest_usage() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let sid = SessionId::new();

    // Nothing recorded → unknown (`—` on the card).
    assert_eq!(kernel.get_session_context_tokens(&sid).await, None);

    let usage = |prompt_tokens: u32, completion_tokens: u32, total_tokens: u32| {
        crate::types::MessageTokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
        }
    };
    let store = kernel.message_store().await;
    store
        .append(
            &sid.0,
            &[
                crate::types::Message::user("hi"),
                crate::types::Message::assistant("a").with_token_usage(usage(100, 20, 120)),
                crate::types::Message::assistant("b").with_token_usage(usage(200, 30, 230)),
                crate::types::Message::user("again"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(kernel.get_session_context_tokens(&sid).await, Some(230));
}

#[tokio::test]
async fn permits_denies_non_admin_without_card() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".to_string(),
            app_secret: "secret".to_string(),
        },
        require_mention: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let mut msg = channel_message(None, true, true);
    msg.external_user_id = "ou_random".to_string();
    msg.raw_text = Some("/permits".to_string());
    let reply = handle_incoming_message("mock", &config, &store, kernel, msg, &obs, &adapter)
        .await
        .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Permission denied: not in admin_users.")
    );
    assert!(mock.cards.lock().await.is_empty());
}

// ── deliver_reply ───────────────────────────────────────────────────

#[tokio::test]
async fn info_reply_card_on_capable_platforms_text_elsewhere() {
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let msg = channel_message(None, true, true);

    // Text fallback (default): the title becomes a bold first line.
    send_info_reply(
        &adapter,
        &msg,
        None,
        "ℹ️ Session info",
        "- **A**: 1".to_string(),
    )
    .await
    .unwrap();
    let text = last_outgoing_text(&mock).await;
    assert!(
        text.starts_with("**ℹ️ Session info**\n\n- **A**: 1"),
        "text fallback: {text}"
    );
    assert!(mock.cards.lock().await.is_empty());

    // Card path: the header carries the title, the body the markdown.
    mock.status_card_ok
        .store(true, std::sync::atomic::Ordering::Relaxed);
    send_info_reply(
        &adapter,
        &msg,
        None,
        "ℹ️ Session info",
        "- **A**: 1".to_string(),
    )
    .await
    .unwrap();
    let cards = mock.cards.lock().await;
    let Some((_, card, _)) = cards.last() else {
        panic!("no card sent")
    };
    assert!(card.contains("\"template\":\"blue\""), "card: {card}");
    assert!(card.contains("ℹ️ Session info"), "card: {card}");
    assert!(card.contains("- **A**: 1"), "card: {card}");
}

use crate::event::{AgentEvent, AgentStatus, StopReason, ToolEvent};

fn running_event() -> crate::event::Event {
    crate::event::Event::Agent(AgentEvent::Lifecycle {
        state: AgentStatus::Running,
    })
}

fn tool_start_event() -> crate::event::Event {
    crate::event::Event::Tool(ToolEvent::Start {
        message_id: crate::types::MessageId::new(),
        tool_id: "t1".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
    })
}

fn completed() -> StopReason {
    StopReason::Completed {
        finish_reason: None,
    }
}

#[tokio::test]
async fn deliver_reply_morphs_status_card_when_no_mid_run_posts() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    // Drive obs to materialize the status card.
    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1, "materialized");

    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        // Attachment delivery is out of scope for these tests; a dangling
        // Weak keeps the workspace lookup inert.
        None,
        &std::sync::Weak::new(),
    )
    .await;

    // The status card is PATCHed into the final reply — no new message.
    assert_eq!(mock.cards.lock().await.len(), 1, "no extra card");
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("final answer"));
    assert!(patches[0].1.contains("collapsible_panel"));
}

#[tokio::test]
async fn deliver_reply_freezes_card_and_flushes_new_message_on_mid_run_posts() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    // A mid-run platform message (receipts are recorded only while running).
    obs.record_receipt(&sid, "m1".to_string());
    obs.record_receipt(&sid, "m2".to_string());

    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        // Attachment delivery is out of scope for these tests; a dangling
        // Weak keeps the workspace lookup inert.
        None,
        &std::sync::Weak::new(),
    )
    .await;

    // The old card freezes in place as a terminal receipt — stats only,
    // no trace panel (the reply message carries it now) …
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("✅ **Done**"), "frozen terminal card");
    assert!(
        !patches[0].1.contains("collapsible_panel"),
        "stats-only receipt: the trace rides the reply message"
    );
    drop(patches);
    // … and the reply lands at the bottom as a NEW card message carrying
    // the run trace.
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 2, "materialize + reply card");
    assert!(cards[1].1.contains("final answer"));
    assert!(
        cards[1].1.contains("collapsible_panel") && cards[1].1.contains("🐾"),
        "reply card carries the trace panel"
    );
    assert!(mock.outgoing.lock().await.is_empty(), "no bare-text flush");
}

#[tokio::test]
async fn deliver_reply_mid_run_without_text_keeps_trace_on_frozen_card() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    obs.record_receipt(&sid, "m1".to_string());

    // A run that produced tool calls but no assistant text: nothing can
    // be flushed, so the frozen card keeps the trace panel itself.
    let mut buf = reply::RunReplyBuffer::new();
    buf.record_tool_start("t1", "shell", Some(r#"{"command":"cargo test"}"#));
    buf.record_tool_end("t1", 2000, false);

    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(buf.into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("✅ **Done**"), "frozen terminal card");
    assert!(
        patches[0].1.contains("collapsible_panel") && patches[0].1.contains("🐾"),
        "no reply to carry the trace — the card keeps it"
    );
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1, "materialize only; no text to flush");
    assert!(mock.outgoing.lock().await.is_empty());
}

#[tokio::test]
async fn deliver_reply_mid_run_split_disabled_morphs_card() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    obs.record_receipt(&sid, "m1".to_string());

    // mid_run_split = false: always morph, one message per run.
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        false,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1, "morphed in place");
    assert!(patches[0].1.contains("final answer"));
    assert!(patches[0].1.contains("collapsible_panel"));
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1, "materialize only; no new message");
    assert!(mock.outgoing.lock().await.is_empty());
}

#[tokio::test]
async fn deliver_reply_mid_run_split_disabled_reacts_on_morph() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.record_user_msg(&sid, "user-msg-1".to_string());
    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    obs.record_receipt(&sid, "m1".to_string());

    // mid_run_split = false: the morph is silent (in-place PATCH above
    // the user's mid-run posts), so the receipts must not suppress the
    // settle reaction — it is the only completion signal.
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        false,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let reactions = mock.reactions.lock().await;
    assert_eq!(
        reactions.as_slice(),
        &[("user-msg-1".to_string(), "DONE".to_string())]
    );
}

#[tokio::test]
async fn deliver_reply_mid_run_trace_disabled_keeps_panel_on_card() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    obs.record_receipt(&sid, "m1".to_string());

    // tool_trace = false: the flush is bare text without the trace, so
    // the frozen card keeps the trace panel itself.
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        false,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("✅ **Done**"));
    assert!(
        patches[0].1.contains("collapsible_panel"),
        "trace stays on the card: {patches:?}"
    );
    drop(patches);
    let outgoing = mock.outgoing.lock().await;
    assert_eq!(outgoing.len(), 1, "bare-text flush");
    assert!(outgoing[0].contains("final answer"));
    assert!(!outgoing[0].contains("🐾"));
}

#[tokio::test]
async fn deliver_reply_mid_run_without_reply_keeps_trace_on_card() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    obs.record_receipt(&sid, "m1".to_string());

    // No reply at all (crash / lost events): nothing to flush, the
    // frozen card keeps the trace panel.
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        None,
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("collapsible_panel"));
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1, "materialize only");
    assert!(mock.outgoing.lock().await.is_empty());
}

#[tokio::test]
async fn deliver_reply_mid_run_flush_failure_keeps_trace_on_card() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    obs.record_receipt(&sid, "m1".to_string());

    // Platform outage after materialization: the reply-card send and its
    // plain-text fallback both fail — the frozen card must keep the
    // trace panel (the reply never carried it).
    mock.fail_sends
        .store(true, std::sync::atomic::Ordering::Relaxed);
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1, "frozen in place");
    assert!(patches[0].1.contains("✅ **Done**"));
    assert!(
        patches[0].1.contains("collapsible_panel") && patches[0].1.contains("🐾"),
        "flush failed — trace stays on the card: {patches:?}"
    );
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1, "materialize only; flush failed");
    assert!(mock.outgoing.lock().await.is_empty());
}

#[tokio::test]
async fn deliver_reply_plain_platform_flushes_without_morph() {
    let mock = Arc::new(MockAdapter::new("tg"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        // Attachment delivery is out of scope for these tests; a dangling
        // Weak keeps the workspace lookup inert.
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let out = mock.outgoing.lock().await;
    assert_eq!(out.len(), 1);
    let ContentBlock::Text { text } = &out[0].1[0] else {
        panic!("expected text block");
    };
    assert!(text.contains("final answer"));
    assert!(text.contains("🐾 0s · 💬 2"));
}

#[tokio::test]
async fn deliver_reply_falls_back_to_flush_when_obs_state_missing() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    // No `Running` was ever fed (event lost): the morph has nothing to
    // settle — the reply must still be delivered as a plain flush.
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        // Attachment delivery is out of scope for these tests; a dangling
        // Weak keeps the workspace lookup inert.
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1, "fallback flush via send_card");
    assert!(cards[0].1.contains("final answer"));
}

// ── History context injection ───────────────────────────────────────

#[tokio::test]
async fn assemble_history_formats_chronological_capped_lines() {
    let messages = [
        HistoryMessage {
            sender_name: Some("Alice".into()),
            message_id: "m1".into(),
            create_time: 1_700_000_000,
            sender_id: "ou_alice".into(),
            text: "  hello world  ".into(),
            image_keys: vec![],
            parent_id: None,
        },
        HistoryMessage {
            sender_name: None,
            message_id: "m2".into(),
            create_time: 1_700_000_060,
            sender_id: "ou_bob".into(),
            text: "x".repeat(2500),
            image_keys: vec![],
            parent_id: None,
        },
    ];
    let refs: Vec<&HistoryMessage> = messages.iter().collect();
    let quotes =
        std::collections::HashMap::from([("m1".to_string(), "ou_x: 前文摘要".to_string())]);
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(MockAdapter::new("fs"));
    let out = assemble_history_with_files(
        &adapter,
        &refs,
        &quotes,
        std::path::Path::new("test-files-root"),
    )
    .await;
    assert!(out.starts_with("<recent_chat_history>\n"));
    assert!(out.ends_with("</recent_chat_history>"));
    assert!(
        out.contains("Alice (ou_alice): hello world"),
        "trimmed: {out}"
    );
    assert!(out.contains("hello world ↩ ou_x: 前文摘要"), "quote: {out}");
    let bob_line = out.lines().find(|l| l.contains("ou_bob")).unwrap();
    assert!(bob_line.ends_with('…'), "capped: {bob_line}");
    assert!(bob_line.chars().count() <= 2000 + 40, "line: {bob_line}");
    assert!(!bob_line.contains('↩'), "unquoted line has no snippet");
}

#[derive(Default)]
struct HistoryMockAdapter {
    calls: tokio::sync::Mutex<Vec<(Option<i64>, usize)>>,
    fail: std::sync::atomic::AtomicBool,
    empty: std::sync::atomic::AtomicBool,
    with_root: std::sync::atomic::AtomicBool,
    with_images: std::sync::atomic::AtomicBool,
    /// When set, history includes command messages (control-plane noise).
    with_commands: std::sync::atomic::AtomicBool,
    /// When set, history message m0 quote-replies the thread root.
    quote_m0: std::sync::atomic::AtomicBool,
    /// When set, `fetch_message` fails.
    fetch_fail: std::sync::atomic::AtomicBool,
    quoted: tokio::sync::Mutex<Option<HistoryMessage>>,
    fetch_calls: tokio::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl PlatformAdapter for HistoryMockAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true // mock：不依赖真实网络，构造即就绪
    }

    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn send_message(
        &self,
        _external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        Ok(None)
    }

    async fn fetch_message(
        &self,
        message_id: &str,
    ) -> std::result::Result<Option<HistoryMessage>, crate::channels::ChannelError> {
        self.fetch_calls.lock().await.push(message_id.to_string());
        if self.fetch_fail.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::channels::ChannelError::Platform(
                "mock fetch failure".into(),
            ));
        }
        // Echo the requested id like the real API does.
        Ok(self.quoted.lock().await.clone().map(|mut m| {
            m.message_id = message_id.to_string();
            m
        }))
    }

    async fn fetch_history(
        &self,
        _container: &HistoryContainer,
        since_ts: Option<i64>,
        limit: usize,
    ) -> std::result::Result<Vec<HistoryMessage>, crate::channels::ChannelError> {
        if self.fail.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::channels::ChannelError::Platform(
                "mock fetch failure".into(),
            ));
        }
        if self.empty.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        self.calls.lock().await.push((since_ts, limit));
        let mut messages = Vec::new();
        if self.with_root.load(std::sync::atomic::Ordering::Relaxed) {
            messages.push(HistoryMessage {
                sender_name: None,
                message_id: "root-msg".into(),
                create_time: 50,
                sender_id: "ou_a".into(),
                text: "thread root".into(),
                image_keys: vec![],
                parent_id: None,
            });
        }
        messages.extend([
            HistoryMessage {
                sender_name: None,
                message_id: "m0".into(),
                create_time: 100,
                sender_id: "ou_a".into(),
                text: "earlier".into(),
                image_keys: vec![],
                parent_id: self
                    .quote_m0
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .then(|| "root-msg".to_string()),
            },
            HistoryMessage {
                sender_name: None,
                message_id: "m1".into(),
                create_time: 200,
                sender_id: "ou_a".into(),
                text: "latest".into(),
                image_keys: if self.with_images.load(std::sync::atomic::Ordering::Relaxed) {
                    vec!["img_x".into()]
                } else {
                    vec![]
                },
                parent_id: None,
            },
        ]);
        if self
            .with_commands
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            messages.extend([
                HistoryMessage {
                    sender_name: None,
                    message_id: "cmd1".into(),
                    create_time: 250,
                    sender_id: "ou_a".into(),
                    text: "/info".into(),
                    image_keys: vec![],
                    parent_id: None,
                },
                HistoryMessage {
                    sender_name: None,
                    message_id: "cmd2".into(),
                    create_time: 260,
                    sender_id: "ou_a".into(),
                    text: "@_user_1 /clear@yomi_bot".into(),
                    image_keys: vec![],
                    parent_id: None,
                },
            ]);
        }
        messages.push(HistoryMessage {
            sender_name: None,
            message_id: "trigger".into(),
            create_time: 300,
            sender_id: "ou_b".into(),
            text: "trigger msg".into(),
            image_keys: vec![],
            parent_id: None,
        });
        Ok(messages)
    }

    async fn download_message_image(
        &self,
        message_id: &str,
        image_key: &str,
    ) -> std::result::Result<ContentBlock, crate::channels::ChannelError> {
        Ok(ContentBlock::ImageUrl {
            image_url: format!("data:image/png;base64,mock-{message_id}-{image_key}").into(),
        })
    }
}

fn group_msg(thread_id: Option<String>) -> ChannelMessage {
    ChannelMessage {
        external_chat_id: "oc_1".into(),
        external_user_id: "ou_b".into(),
        external_message_id: Some("trigger".into()),
        is_mention: true,
        raw_text: None,
        content: vec![],
        image_keys: vec![],
        thread_id,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    }
}

/// Concatenate the text blocks of an assembled history prefix.
fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks.iter().filter_map(ContentBlock::as_text).collect()
}

fn quoted_history_msg() -> HistoryMessage {
    HistoryMessage {
        sender_name: None,
        message_id: "om_q".into(),
        create_time: 1_700_000_000_000,
        sender_id: "ou_x".into(),
        text: "被引用的内容".into(),
        image_keys: vec![],
        parent_id: None,
    }
}

#[tokio::test]
async fn test_quoted_prefix_rules() {
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    *mock.quoted.lock().await = Some(quoted_history_msg());

    let base = group_msg(None);

    // No quote → nothing, and no fetch attempted.
    assert!(maybe_quoted_prefix(
        &adapter,
        &base,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root")
    )
    .await
    .is_none());
    assert!(mock.quoted_calls.lock().await.is_empty());

    // Routine thread reply to the root in a reused session → skipped
    // (the root was already consumed into the session).
    let mut thread_reply = base.clone();
    thread_reply.thread_id = Some("omt_1".into());
    thread_reply.root_id = Some("om_root".into());
    thread_reply.parent_id = Some("om_root".into());
    assert!(maybe_quoted_prefix(
        &adapter,
        &thread_reply,
        RootDelivery::Consumed,
        std::path::Path::new("test-files-root")
    )
    .await
    .is_none());
    assert!(mock.quoted_calls.lock().await.is_empty());

    // Same reply on a FRESH session (human-created thread): the root is
    // exactly the missing context → injected like any other quote, and
    // reported as root-delivering.
    mock.quoted_map.lock().await.insert(
        "om_root".into(),
        HistoryMessage {
            sender_name: None,
            message_id: "om_root".into(),
            create_time: 1_700_000_000_000,
            sender_id: "ou_x".into(),
            text: "话题根消息".into(),
            image_keys: vec![],
            parent_id: None,
        },
    );
    let (blocks, in_chain) = maybe_quoted_prefix(
        &adapter,
        &thread_reply,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("fresh thread root injected");
    assert!(blocks_text(&blocks).contains("<quoted_message>"));
    assert!(in_chain, "the chain link IS the root");

    // Top-level quote → injected (a fresh session: the quote IS the context).
    let mut top_quote = base.clone();
    top_quote.parent_id = Some("om_q".into());
    top_quote.root_id = Some("om_q".into());
    let (blocks, _) = maybe_quoted_prefix(
        &adapter,
        &top_quote,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("quoted block");
    let text = blocks_text(&blocks);
    assert!(text.contains("<quoted_message>"), "{text}");
    assert!(text.contains("ou_x: 被引用的内容"), "{text}");

    // Mid-thread quote → injected.
    let mut mid_quote = base;
    mid_quote.thread_id = Some("omt_1".into());
    mid_quote.root_id = Some("om_root".into());
    mid_quote.parent_id = Some("om_q".into());
    assert!(maybe_quoted_prefix(
        &adapter,
        &mid_quote,
        RootDelivery::Consumed,
        std::path::Path::new("test-files-root")
    )
    .await
    .is_some());

    assert_eq!(
        mock.quoted_calls.lock().await.as_slice(),
        ["om_root", "om_q", "om_q"]
    );
}

#[tokio::test]
async fn test_quoted_prefix_includes_images() {
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    *mock.image_download_ok.lock().await = true;
    *mock.quoted.lock().await = Some(HistoryMessage {
        sender_name: None,
        message_id: "om_img".into(),
        create_time: 1_700_000_000_000,
        sender_id: "ou_x".into(),
        text: "[image]".into(),
        image_keys: vec!["img_1".into()],
        parent_id: None,
    });

    let mut msg = group_msg(None);
    msg.parent_id = Some("om_img".into());
    let (blocks, _) = maybe_quoted_prefix(
        &adapter,
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("quoted block");
    assert!(
        blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ImageUrl { .. })),
        "quoted image should be downloaded: {blocks:?}"
    );
}

#[tokio::test]
async fn test_quoted_prefix_walks_quote_chain() {
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let mut map = mock.quoted_map.lock().await;
    map.insert(
        "om_r".into(),
        HistoryMessage {
            sender_name: None,
            message_id: "om_r".into(),
            create_time: 1_700_000_060_000,
            sender_id: "ou_b".into(),
            text: "引用回复：这根消息说了啥".into(),
            image_keys: vec![],
            parent_id: Some("om_m0".into()),
        },
    );
    map.insert(
        "om_m0".into(),
        HistoryMessage {
            sender_name: None,
            message_id: "om_m0".into(),
            create_time: 1_700_000_000_000,
            sender_id: "ou_a".into(),
            text: "原始消息".into(),
            image_keys: vec![],
            parent_id: None,
        },
    );
    drop(map);

    // A human thread whose root is itself a quote-reply: the fresh
    // session gets the whole chain, ancestors first.
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("om_r".into());
    msg.parent_id = Some("om_r".into());
    let (blocks, in_chain) = maybe_quoted_prefix(
        &adapter,
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("quoted chain");
    let text = blocks_text(&blocks);
    let ancestor = text.find("ou_a: 原始消息").expect("ancestor: {text}");
    let quoted = text.find("ou_b: 引用回复").expect("quoted: {text}");
    assert!(ancestor < quoted, "chronological: {text}");
    assert!(in_chain, "chain reached the root: {text}");
    assert_eq!(mock.quoted_calls.lock().await.as_slice(), ["om_r", "om_m0"]);
}

#[tokio::test]
async fn test_quoted_prefix_chain_capped_and_partial() {
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    // Four-deep chain → capped at QUOTE_CHAIN_MAX fetches.
    {
        let mut map = mock.quoted_map.lock().await;
        for (id, parent) in [("m1", "m2"), ("m2", "m3"), ("m3", "m4"), ("m4", "m5")] {
            map.insert(
                id.into(),
                HistoryMessage {
                    sender_name: None,
                    message_id: id.into(),
                    create_time: 1,
                    sender_id: "ou_a".into(),
                    text: id.into(),
                    image_keys: vec![],
                    parent_id: Some(parent.into()),
                },
            );
        }
    }
    let mut msg = group_msg(None);
    msg.parent_id = Some("m1".into());
    let (blocks, _) = maybe_quoted_prefix(
        &adapter,
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("chain");
    let text = blocks_text(&blocks);
    assert!(text.contains("m3"), "three links assembled: {text}");
    assert!(!text.contains("m4"), "capped before the fourth: {text}");
    assert_eq!(mock.quoted_calls.lock().await.len(), QUOTE_CHAIN_MAX);

    // A mid-chain miss keeps the prefix assembled so far.
    let mock2 = Arc::new(MockAdapter::new("mock2"));
    let adapter2: Arc<dyn PlatformAdapter> = mock2.clone();
    mock2.quoted_map.lock().await.insert(
        "only".into(),
        HistoryMessage {
            sender_name: None,
            message_id: "only".into(),
            create_time: 1,
            sender_id: "ou_a".into(),
            text: "第一层".into(),
            image_keys: vec![],
            parent_id: Some("missing".into()),
        },
    );
    let mut msg2 = group_msg(None);
    msg2.parent_id = Some("only".into());
    let (blocks, _) = maybe_quoted_prefix(
        &adapter2,
        &msg2,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("partial chain");
    assert!(blocks_text(&blocks).contains("第一层"));
    assert_eq!(
        mock2.quoted_calls.lock().await.as_slice(),
        ["only", "missing"]
    );
}

#[tokio::test]
async fn context_prefix_orders_history_before_quoted() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    *mock.quoted.lock().await = Some(HistoryMessage {
        sender_name: None,
        message_id: "om_q".into(),
        create_time: 50,
        sender_id: "ou_x".into(),
        text: "被引用的内容".into(),
        image_keys: vec![],
        parent_id: None,
    });
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    // In-thread trigger quoting a mid-thread message (not the root), so
    // both blocks are produced: history as background, quoted adjacent
    // to the trigger.
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("om_root".into());
    msg.parent_id = Some("om_q".into());
    let blocks = context_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        false,
        std::path::Path::new("test-files-root"),
    )
    .await;
    let text = blocks_text(&blocks);
    let history = text.find("<recent_chat_history>").expect("history: {text}");
    let quoted = text.find("<quoted_message>").expect("quoted: {text}");
    assert!(history < quoted, "history first, quoted last: {text}");
}

#[tokio::test]
async fn context_prefix_fresh_thread_root_exactly_once() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.with_root
        .store(true, std::sync::atomic::Ordering::Relaxed);
    *mock.quoted.lock().await = Some(HistoryMessage {
        sender_name: None,
        message_id: "root-msg".into(),
        create_time: 50,
        sender_id: "ou_a".into(),
        text: "thread root".into(),
        image_keys: vec![],
        parent_id: None,
    });
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    // Fresh in-thread trigger replying to the root: the quoted block
    // delivers it (Pending → ByQuote), history must not repeat it.
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("root-msg".into());
    msg.parent_id = Some("root-msg".into());
    let blocks = context_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        false,
        std::path::Path::new("test-files-root"),
    )
    .await;
    let text = blocks_text(&blocks);
    assert_eq!(
        text.matches("thread root").count(),
        1,
        "root exactly once: {text}"
    );
    assert!(text.contains("<quoted_message>"), "via quoted: {text}");
}

#[tokio::test]
async fn clear_does_not_rewind_history_cursor() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let clear = |create_time: i64| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_b".to_string(),
        external_message_id: Some("msg-1".to_string()),
        is_mention: true,
        raw_text: Some("/clear".to_string()),
        content: vec![ContentBlock::Text {
            text: "/clear".to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(create_time),
        doc_comment: None,
    };

    // Cursor already ahead (later activity was consumed): a
    // late-processed /clear must not rewind it. (The /clear arm itself
    // touches no cursor — the loop-level advance does, monotonically.)
    store
        .set_history_cursor("mock", "oc_1", 1000)
        .await
        .unwrap();
    let msg = clear(500);
    handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg.clone(),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    advance_history_cursor(&config, &store, "mock", &msg).await;
    assert_eq!(
        store.get_history_cursor("mock", "oc_1").await.unwrap(),
        Some(1000),
        "no rewind"
    );

    // Cursor behind: /clear advances to the command's own timestamp.
    let msg = clear(2000);
    handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg.clone(),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    advance_history_cursor(&config, &store, "mock", &msg).await;
    assert_eq!(
        store.get_history_cursor("mock", "oc_1").await.unwrap(),
        Some(2000),
        "advanced"
    );
}

/// A refused `/thread` ran nothing: it must not advance the history
/// cursor — otherwise the next real trigger silently loses the window
/// the refusal skipped.
#[tokio::test]
async fn refused_thread_command_does_not_advance_history_cursor() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let feishu = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        ..Default::default()
    };
    let msg = |thread_id: Option<&str>, ts: i64| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some("/thread hi".to_string()),
        content: vec![ContentBlock::Text {
            text: "/thread hi".to_string(),
        }],
        image_keys: vec![],
        thread_id: thread_id.map(str::to_string),
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(ts),
        doc_comment: None,
    };

    // Refused in-thread: no cursor on the thread container.
    advance_history_cursor(&feishu, &store, "mock", &msg(Some("omt_1"), 1000)).await;
    assert_eq!(
        store.get_history_cursor("mock", "omt_1").await.unwrap(),
        None
    );

    // Refused on Telegram: no cursor on the chat container.
    let telegram = ChannelConfig {
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        ..feishu.clone()
    };
    advance_history_cursor(&telegram, &store, "mock", &msg(None, 1000)).await;
    assert_eq!(
        store.get_history_cursor("mock", "oc_1").await.unwrap(),
        None
    );

    // A runnable /thread consumes as before: the chat cursor advances.
    advance_history_cursor(&feishu, &store, "mock", &msg(None, 2000)).await;
    assert_eq!(
        store.get_history_cursor("mock", "oc_1").await.unwrap(),
        Some(2000)
    );
}

/// Read-only model commands (/models, /info) in a fresh thread must not
/// claim it. `/model <key>` is different: an explicit choice is always
/// thread-scoped — a sessionless thread is claimed as the override
/// anchor (never fanned out to the whole chat), and the first real
/// trigger reuses that session.
#[tokio::test]
async fn model_switch_in_fresh_thread_is_thread_scoped() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![
            crate::provider::ModelConfig {
                name: "m1".into(),
                ..Default::default()
            },
            crate::provider::ModelConfig {
                name: "m2".into(),
                ..Default::default()
            },
        ],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        require_mention: false,
        reply_in_thread: true,
        ..Default::default()
    };
    let msg = |raw_text: Option<&str>| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_b".to_string(),
        external_message_id: Some("msg-1".to_string()),
        is_mention: true,
        raw_text: raw_text.map(str::to_string),
        content: vec![ContentBlock::Text {
            text: raw_text.unwrap_or("你好").to_string(),
        }],
        image_keys: vec![],
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_root".to_string()),
        parent_id: Some("om_root".to_string()),
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let thread_claimed = || async {
        store
            .find_mapping("mock", "om_root")
            .await
            .unwrap()
            .is_some()
    };

    // /models: answered from the resolved model, no mapping created.
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg(Some("/models")),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(reply.is_none(), "info replies go through the adapter");
    let text = last_outgoing_text(&mock).await;
    assert!(text.contains("`m1`"), "models list: {text}");
    assert!(!thread_claimed().await, "/models must not claim the thread");

    // /info: degrades to the resolved model, no mapping created.
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg(Some("/info")),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        reply
            .as_deref()
            .is_some_and(|r| r.contains("No session yet")),
        "{reply:?}"
    );
    assert!(!thread_claimed().await, "/info must not claim the thread");

    // /model m2: thread-scoped even without a session — the thread is
    // claimed as the override anchor; the chat session is NOT created
    // and other threads are untouched.
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg(Some("/model m2")),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        reply
            .as_deref()
            .is_some_and(|r| r.contains("Switched to `m2`")),
        "{reply:?}"
    );
    let sid = store
        .find_mapping("mock", "om_root")
        .await
        .unwrap()
        .expect("/model claims the thread as its override anchor");
    assert_eq!(kernel.get_session_model(&sid).await, "m2", "thread-local");
    assert!(
        store.find_mapping("mock", "oc_1").await.unwrap().is_none(),
        "no chat-level fan-out from a thread"
    );

    // The first real trigger reuses the same session (explicit m2).
    handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg(None),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    let sid2 = store
        .find_mapping("mock", "om_root")
        .await
        .unwrap()
        .expect("thread session reused by the real trigger");
    assert_eq!(sid2.0, sid.0, "same session, not a fresh one");
    assert_eq!(kernel.get_session_model(&sid2).await, "m2", "explicit");
}

/// A top-level quote-reply carries `root_id` but no `thread_id` — it
/// addresses the chat, not a thread session: `/model` there must switch
/// the whole chat, never create a per-message anchor session that no
/// live conversation would reach.
#[tokio::test]
async fn model_switch_via_quote_reply_is_chat_level() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![
            crate::provider::ModelConfig {
                name: "m1".into(),
                ..Default::default()
            },
            crate::provider::ModelConfig {
                name: "m2".into(),
                ..Default::default()
            },
        ],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        require_mention: false,
        reply_in_thread: true,
        ..Default::default()
    };
    let msg = ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_b".to_string(),
        external_message_id: Some("msg-q1".to_string()),
        is_mention: true,
        raw_text: Some("/model m2".to_string()),
        content: vec![ContentBlock::Text {
            text: "/model m2".to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: Some("om_quoted".to_string()),
        parent_id: Some("om_quoted".to_string()),
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg,
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        reply.as_deref().is_some_and(|r| r.contains("all threads")),
        "{reply:?}"
    );
    let chat_sid = store
        .find_mapping("mock", "oc_1")
        .await
        .unwrap()
        .expect("chat session switched");
    assert_eq!(kernel.get_session_model(&chat_sid).await, "m2");
    assert!(
        store
            .find_mapping("mock", "msg-q1")
            .await
            .unwrap()
            .is_none(),
        "no per-message anchor session"
    );
    kernel.stop().await;
}

/// thread 卡 clear/Reset 的两条分支：纯 default 状态（无 chat 覆盖）
/// 下 clear/Reset 是 no-op 不建行；有 chat 覆盖时 clear 建行并钉死清
/// 除态（不再跟随 chat 覆盖）。
#[tokio::test]
async fn settings_card_thread_clear_semantics() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![
            crate::provider::ModelConfig {
                name: "m1".into(),
                ..Default::default()
            },
            crate::provider::ModelConfig {
                name: "m2".into(),
                ..Default::default()
            },
        ],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        admin_users: vec!["admin-1".to_string()],
        ..Default::default()
    };
    let action = |value: serde_json::Value| crate::channels::CardAction {
        event_id: None,
        operator_open_id: "admin-1".to_string(),
        operator_union_id: None,
        chat_id: Some("oc_1".to_string()),
        message_id: None,
        token: None,
        value,
        inputs: None,
    };

    // (a) 纯 default：default 伪选项与 Reset all 都是 no-op——不建行。
    for value in [
        serde_json::json!({"action": "cfg_model", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true, "option": "default (m1)"}),
        serde_json::json!({"action": "cfg_reset_all", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true}),
    ] {
        crate::channels::cards::settings::handle_card_action(
            "mock",
            &config,
            &kernel,
            &store,
            &adapter,
            action(value),
        )
        .await;
        assert!(
            store
                .find_mapping("mock", "om_root")
                .await
                .unwrap()
                .is_none(),
            "no-op clear must not materialize a session"
        );
    }

    // (b) chat 覆盖 m2：clear 建行并钉死清除态——继承的 m2 不再生
    // 效，跟随配置默认。
    let chat_sid = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: None,
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: Some("m2".to_string()),
            context_window: None,
        })
        .await
        .unwrap();
    store
        .save_mapping("mock", "oc_1", &chat_sid, "oc_1", None, MappingKind::Normal)
        .await
        .unwrap();
    crate::channels::cards::settings::handle_card_action(
        "mock",
        &config,
        &kernel,
        &store,
        &adapter,
        action(
            serde_json::json!({"action": "cfg_model", "scope": "om_root", "container": "omt_1", "chat": "oc_1", "dm": false, "th": true, "option": "default (m1)"}),
        ),
    )
    .await;
    let thread_sid = store
        .find_mapping("mock", "om_root")
        .await
        .unwrap()
        .expect("clear with an inherited value materializes to pin the cleared state");
    let raw = kernel
        .session_store()
        .await
        .get(&thread_sid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(raw.model_key, None, "cleared, not inherited m2");
    assert_eq!(
        kernel.get_session_model(&thread_sid).await,
        kernel.default_model_key(),
        "follows the configured default, no longer tracking the chat"
    );
    kernel.stop().await;
}

#[test]
fn consumes_history_gate() {
    // Run triggers consume context; /clear deliberately discards it —
    // both may advance the cursor.
    assert!(consumes_history(&ChannelCommand::None));
    assert!(consumes_history(&ChannelCommand::Steer("x".into())));
    assert!(consumes_history(&ChannelCommand::Queue("x".into())));
    assert!(consumes_history(&ChannelCommand::Thread("x".into())));
    assert!(consumes_history(&ChannelCommand::Clear));
    // Read-only/other commands never read history → never advance.
    for cmd in [
        ChannelCommand::Stop,
        ChannelCommand::ListModels,
        ChannelCommand::CurrentModel,
        ChannelCommand::SwitchModel("k".into()),
        ChannelCommand::Info,
        ChannelCommand::Help,
        ChannelCommand::Restart,
    ] {
        assert!(!consumes_history(&cmd));
    }
}

#[tokio::test]
async fn history_prefix_backstops_root_outside_page() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    // No with_root: the fetched page does NOT include the root.
    *mock.quoted.lock().await = Some(HistoryMessage {
        sender_name: None,
        message_id: "root-msg".into(),
        create_time: 50,
        sender_id: "ou_a".into(),
        text: "thread root".into(),
        image_keys: vec![],
        parent_id: None,
    });
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("root-msg".into());
    // The trigger replies to a mid-thread message, so the quoted path
    // does not carry the root; the backstop must.
    msg.parent_id = Some("m0".into());

    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    let prefix = blocks_text(&prefix);
    assert!(prefix.contains("thread root"), "backstopped root: {prefix}");
    assert_eq!(
        mock.fetch_calls.lock().await.as_slice(),
        ["root-msg"],
        "backstop fetched the root once"
    );

    // Consumed state → no backstop fetch.
    let (_pool2, store2) = create_test_pool().await;
    let store2: Arc<dyn ChannelStore> = store2;
    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store2,
        "feishu",
        &msg,
        RootDelivery::Consumed,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    assert!(!blocks_text(&prefix).contains("thread root"));
    assert_eq!(
        mock.fetch_calls.lock().await.len(),
        1,
        "no backstop fetch when consumed"
    );
}

#[tokio::test]
async fn resolve_history_quotes_in_page_fetch_dedup_and_cap() {
    let mock = Arc::new(HistoryMockAdapter::default());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    *mock.quoted.lock().await = Some(HistoryMessage {
        sender_name: None,
        message_id: "x".into(),
        create_time: 1,
        sender_id: "ou_x".into(),
        text: "页外引用".into(),
        image_keys: vec![],
        parent_id: None,
    });
    let hmsg = |id: &str, text: &str, parent: Option<&str>| HistoryMessage {
        sender_name: None,
        message_id: id.into(),
        create_time: 1,
        sender_id: "ou_a".into(),
        text: text.into(),
        image_keys: vec![],
        parent_id: parent.map(str::to_string),
    };
    let mut page = vec![
        hmsg("p1", "页内引用", None),
        hmsg("m1", "回复 p1", Some("p1")),
        hmsg("m2", "回复 x1", Some("x1")),
        hmsg("m3", "回复 x2", Some("x2")),
        hmsg("m4", "回复 x3", Some("x3")),
        hmsg("m5", "也回复 x1", Some("x1")),
        hmsg("m6", "回复 x4", Some("x4")),
    ];
    // A resolved sender name shows in the snippet's short form.
    page[0].sender_name = Some("甲".into());
    let history: Vec<&HistoryMessage> = page.iter().collect();
    let quotes = resolve_history_quotes(&adapter, &page, &history).await;

    // In-page parent: free.
    assert_eq!(quotes["m1"], "甲: 页内引用");
    // Out-of-page parents: fetched once each, deduped by parent, and
    // capped at HISTORY_QUOTE_FETCH_MAX distinct parents (x4 skipped).
    assert_eq!(quotes["m2"], "ou_x: 页外引用");
    assert_eq!(quotes["m5"], "ou_x: 页外引用");
    assert!(!quotes.contains_key("m6"), "cap: {quotes:?}");
    // m1 (in-page) + 3 distinct fetched parents (m2/m3/m4) + m5 reusing x1.
    assert_eq!(quotes.len(), 2 + HISTORY_QUOTE_FETCH_MAX);
    assert_eq!(mock.fetch_calls.lock().await.len(), HISTORY_QUOTE_FETCH_MAX);
}

#[tokio::test]
async fn history_prefix_inlines_quote_snippet_from_page() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.with_root
        .store(true, std::sync::atomic::Ordering::Relaxed);
    mock.quote_m0
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("root-msg".into());

    // The root is dropped (consumed), but m0's quote of it is resolved
    // from the fetched page for free — no fetch_message call.
    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Consumed,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    let prefix = blocks_text(&prefix);
    assert!(
        prefix.contains("earlier ↩ ou_a: thread root"),
        "inline quote: {prefix}"
    );
    assert!(mock.fetch_calls.lock().await.is_empty(), "in-page is free");
}

#[tokio::test]
async fn resolve_history_quotes_failure_cached_and_counts_toward_cap() {
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.fetch_fail
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let hmsg = |id: &str, parent: &str| HistoryMessage {
        sender_name: None,
        message_id: id.into(),
        create_time: 1,
        sender_id: "ou_a".into(),
        text: id.into(),
        image_keys: vec![],
        parent_id: Some(parent.into()),
    };
    let page = vec![
        hmsg("m1", "x1"),
        hmsg("m2", "x1"),
        hmsg("m3", "x2"),
        hmsg("m4", "x3"),
        hmsg("m5", "x4"),
    ];
    let history: Vec<&HistoryMessage> = page.iter().collect();
    let quotes = resolve_history_quotes(&adapter, &page, &history).await;

    assert!(quotes.is_empty(), "all fetches failed: {quotes:?}");
    // Each distinct parent tried exactly once (x1's failure cached for
    // m2), still capped at HISTORY_QUOTE_FETCH_MAX distinct parents.
    assert_eq!(mock.fetch_calls.lock().await.len(), HISTORY_QUOTE_FETCH_MAX);
}

#[tokio::test]
async fn history_quote_of_backstopped_root_resolves_free() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    // The root is NOT in the fetched page — the backstop fetches it once.
    *mock.quoted.lock().await = Some(HistoryMessage {
        sender_name: None,
        message_id: "root-msg".into(),
        create_time: 50,
        sender_id: "ou_a".into(),
        text: "thread root".into(),
        image_keys: vec![],
        parent_id: None,
    });
    mock.quote_m0
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("root-msg".into());
    msg.parent_id = Some("m0".into());

    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    let prefix = blocks_text(&prefix);
    assert!(
        prefix.contains("earlier ↩ ou_a: thread root"),
        "quote of backstopped root: {prefix}"
    );
    assert_eq!(
        mock.fetch_calls.lock().await.as_slice(),
        ["root-msg"],
        "backstop's fetch is reused — no double fetch"
    );
}

#[tokio::test]
async fn history_prefix_assembles_drops_trigger_and_advances_cursor() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    let msg = group_msg(None);

    let blocks = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    let blocks = blocks.expect("history prefix");
    let prefix = blocks_text(&blocks);
    assert!(prefix.contains("earlier"));
    assert!(prefix.contains("latest"));
    assert!(!prefix.contains("trigger msg"), "trigger dropped: {prefix}");

    // Cursor advanced to the newest fetched message (the trigger's ts).
    let cursor = store.get_history_cursor("feishu", "oc_1").await.unwrap();
    assert_eq!(cursor, Some(300));

    // Second call passes the stored cursor through to the adapter.
    let _ = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    let calls = mock.calls.lock().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], (None, 20));
    assert_eq!(calls[1], (Some(300), 20));
}

#[test]
fn test_is_command_text() {
    // Bare commands, with @bot suffix, with leading mention(s), and
    // arg-less command tokens are all control-plane.
    assert!(is_command_text("/info"));
    assert!(is_command_text("/c"));
    assert!(is_command_text("/q run this next"));
    assert!(is_command_text("/clear@yomi_bot"));
    assert!(is_command_text("@_user_1 /info"));
    assert!(is_command_text("@_user_1 @_user_2 /clear"));
    assert!(is_command_text("  /steer"));
    // Longer words, unknown commands, mid-sentence commands, plain
    // mentions, and empty / mention-only texts stay.
    assert!(!is_command_text("/clearance 大甩卖"));
    assert!(!is_command_text("/claer"));
    assert!(!is_command_text("/tmp/foo"));
    assert!(!is_command_text("记得跑一下 /info"));
    assert!(!is_command_text("@alice 你好"));
    assert!(!is_command_text(""));
    assert!(!is_command_text("@"));
}

#[tokio::test]
async fn history_prefix_drops_command_messages() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.with_commands
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    let msg = group_msg(None);

    let blocks = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history prefix");
    let prefix = blocks_text(&blocks);
    assert!(prefix.contains("earlier"));
    assert!(prefix.contains("latest"));
    assert!(!prefix.contains("/info"), "bare command dropped: {prefix}");
    assert!(
        !prefix.contains("/clear@yomi_bot"),
        "mentioned command dropped: {prefix}"
    );

    // Cursor still advances past the dropped commands — no refetch.
    let cursor = store.get_history_cursor("feishu", "oc_1").await.unwrap();
    assert_eq!(cursor, Some(300));
}

#[tokio::test]
async fn history_prefix_keeps_command_shaped_root() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.with_images
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // No with_root: the root comes from the backstop — with command-
    // shaped text. It is EXEMPT from the command filter: history[0] must
    // stay the root or the image priority slicing below misfires.
    *mock.quoted.lock().await = Some(HistoryMessage {
        sender_name: None,
        message_id: "root-msg".into(),
        create_time: 50,
        sender_id: "ou_a".into(),
        text: "/info".into(),
        image_keys: vec!["img_root".into()],
        parent_id: None,
    });
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("root-msg".into());
    msg.parent_id = Some("m0".into());

    let blocks = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    let text = blocks_text(&blocks);
    assert!(text.contains("/info"), "command-shaped root kept: {text}");
    // The root's image keeps its last-position (survive-the-cap)
    // priority — proof the positional invariant held.
    let images: Vec<&str> = blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ImageUrl { image_url } => Some(image_url.url.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(images.len(), 2, "{images:?}");
    assert!(images[0].contains("mock-m1-img_x"), "{images:?}");
    assert!(images[1].contains("mock-root-msg-img_root"), "{images:?}");
}

#[tokio::test]
async fn history_prefix_skips_private_chats() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(HistoryMockAdapter::default());
    let config = ChannelConfig::default();
    let mut msg = group_msg(None);
    msg.is_group = false;

    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    assert!(prefix.is_none());
}

#[tokio::test]
async fn history_prefix_uses_thread_container_when_present() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(HistoryMockAdapter::default());
    let config = ChannelConfig::default();
    let msg = group_msg(Some("omt_1".into()));

    let _ = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    // Cursor is keyed by the thread id, not the chat id.
    let cursor = store.get_history_cursor("feishu", "omt_1").await.unwrap();
    assert_eq!(cursor, Some(300));
    assert_eq!(
        store.get_history_cursor("feishu", "oc_1").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn history_prefix_degrades_to_none_on_fetch_error() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.fail.store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();

    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &group_msg(None),
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    assert!(prefix.is_none(), "fetch failure degrades to no context");
}

#[tokio::test]
async fn history_prefix_disabled_by_zero_config() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        history_context: 0,
        ..ChannelConfig::default()
    };

    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &group_msg(None),
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    assert!(prefix.is_none());
    assert!(mock.calls.lock().await.is_empty(), "no fetch issued");
}

#[tokio::test]
async fn history_prefix_empty_fetch_keeps_cursor_unset() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.empty.store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();

    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &group_msg(None),
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    assert!(prefix.is_none());
    assert_eq!(
        store.get_history_cursor("feishu", "oc_1").await.unwrap(),
        None,
        "empty fetch must not advance the cursor"
    );
}

#[tokio::test]
async fn history_prefix_skips_channel_level_when_reply_in_thread() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        reply_in_thread: true,
        ..ChannelConfig::default()
    };

    // Channel-level trigger with reply_in_thread: no history (a fresh
    // thread starts; cross-topic chatter is noise there).
    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &group_msg(None),
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    assert!(prefix.is_none());
    assert!(mock.calls.lock().await.is_empty(), "no fetch issued");

    // Inside an existing thread, that thread's history still applies.
    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &group_msg(Some("omt_1".into())),
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await;
    assert!(prefix.is_some(), "thread history still injected");
}

#[tokio::test]
async fn advance_cursor_is_monotonic_and_gated() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let config = ChannelConfig::default();
    let mut msg = group_msg(None);

    // Advances to the message ts.
    msg.create_time = Some(1000);
    advance_history_cursor(&config, &store, "feishu", &msg).await;
    assert_eq!(
        store.get_history_cursor("feishu", "oc_1").await.unwrap(),
        Some(1000)
    );

    // Older messages never rewind.
    msg.create_time = Some(500);
    advance_history_cursor(&config, &store, "feishu", &msg).await;
    assert_eq!(
        store.get_history_cursor("feishu", "oc_1").await.unwrap(),
        Some(1000)
    );

    // Newer advances.
    msg.create_time = Some(2000);
    advance_history_cursor(&config, &store, "feishu", &msg).await;
    assert_eq!(
        store.get_history_cursor("feishu", "oc_1").await.unwrap(),
        Some(2000)
    );

    // Private chats are skipped.
    msg.is_group = false;
    msg.create_time = Some(3000);
    advance_history_cursor(&config, &store, "feishu", &msg).await;
    assert_eq!(
        store.get_history_cursor("feishu", "oc_1").await.unwrap(),
        Some(2000)
    );

    // Disabled by config.
    msg.is_group = true;
    let config_off = ChannelConfig {
        history_context: 0,
        ..ChannelConfig::default()
    };
    advance_history_cursor(&config_off, &store, "feishu", &msg).await;
    assert_eq!(
        store.get_history_cursor("feishu", "oc_1").await.unwrap(),
        Some(2000)
    );
}

#[tokio::test]
async fn history_prefix_thread_root_drop_rules() {
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.with_root
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();
    let mut msg = group_msg(Some("omt_1".into()));
    msg.root_id = Some("root-msg".into());

    // Fresh human thread → the root is kept, even with a chat cursor far
    // newer than it (the old heuristic's misfire condition).
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    store
        .set_history_cursor("feishu", "oc_1", 100)
        .await
        .unwrap();
    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    let prefix = blocks_text(&prefix);
    assert!(
        prefix.contains("thread root"),
        "fresh thread root kept: {prefix}"
    );
    assert!(prefix.contains("earlier"), "other entries kept: {prefix}");

    // Reused session → the root was already consumed → dropped.
    let (_pool2, store2) = create_test_pool().await;
    let store2: Arc<dyn ChannelStore> = store2;
    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store2,
        "feishu",
        &msg,
        RootDelivery::Consumed,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    let prefix = blocks_text(&prefix);
    assert!(
        !prefix.contains("thread root"),
        "consumed root dropped: {prefix}"
    );
    assert!(prefix.contains("earlier"), "other entries kept: {prefix}");

    // Fresh session, but the quoted block just delivered the root →
    // dropped here so it isn't injected twice.
    let (_pool3, store3) = create_test_pool().await;
    let store3: Arc<dyn ChannelStore> = store3;
    let prefix = maybe_history_prefix(
        &adapter,
        &config,
        &store3,
        "feishu",
        &msg,
        RootDelivery::ByQuote,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history");
    let prefix = blocks_text(&prefix);
    assert!(
        !prefix.contains("thread root"),
        "quoted root deduped: {prefix}"
    );
}

#[tokio::test]
async fn history_prefix_attaches_history_images() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let mock = Arc::new(HistoryMockAdapter::default());
    mock.with_images
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig::default();

    let blocks = maybe_history_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &group_msg(None),
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("history blocks");

    // Text block first, then the downloaded image of history message m1.
    assert!(matches!(blocks[0], ContentBlock::Text { .. }));
    let images: Vec<_> = blocks
        .iter()
        .filter(|b| matches!(b, ContentBlock::ImageUrl { .. }))
        .collect();
    assert_eq!(images.len(), 1, "one history image attached: {blocks:?}");
    let ContentBlock::ImageUrl { image_url } = images[0] else {
        unreachable!()
    };
    assert!(
        image_url.url.contains("mock-m1-img_x"),
        "url: {image_url:?}"
    );
}

// ── Deferred image download (post-gate) ─────────────────────────────

#[tokio::test]
async fn append_message_images_downloads_and_appends() {
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(HistoryMockAdapter::default());
    let mut content = vec![ContentBlock::Text {
        text: "body".into(),
    }];

    append_message_images(&adapter, "trigger", &["img_x".to_string()], &mut content).await;

    assert_eq!(content.len(), 2);
    let ContentBlock::ImageUrl { image_url } = &content[1] else {
        panic!("expected image block: {content:?}");
    };
    assert!(
        image_url.url.contains("mock-trigger-img_x"),
        "url: {image_url:?}"
    );
}

#[tokio::test]
async fn append_message_images_failure_degrades_to_placeholder() {
    // MockAdapter does not implement download_message_image → default Err.
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(MockAdapter::new("fs"));
    let mut content = Vec::new();

    append_message_images(&adapter, "trigger", &["img_x".to_string()], &mut content).await;

    assert_eq!(content.len(), 1);
    let ContentBlock::Text { text } = &content[0] else {
        panic!("expected placeholder: {content:?}");
    };
    assert!(text.contains("[Failed to download image:"), "{text}");
}

#[tokio::test]
async fn append_message_images_no_keys_untouched() {
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(MockAdapter::new("fs"));
    let mut content = vec![ContentBlock::Text {
        text: "body".into(),
    }];

    append_message_images(&adapter, "trigger", &[], &mut content).await;

    assert_eq!(content.len(), 1);
}

#[tokio::test]
async fn append_message_images_caps_an_image_dump() {
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(HistoryMockAdapter::default());
    let mut content = Vec::new();
    let keys: Vec<String> = (0..8).map(|i| format!("img_{i}")).collect();

    append_message_images(&adapter, "trigger", &keys, &mut content).await;

    // IMAGE_DOWNLOAD_MAX images + one note for the rest.
    assert_eq!(content.len(), IMAGE_DOWNLOAD_MAX + 1, "{content:?}");
    let ContentBlock::Text { text } = &content[IMAGE_DOWNLOAD_MAX] else {
        panic!("expected omission note: {content:?}");
    };
    assert!(text.contains("3 more image(s) omitted"), "{text}");
}

// ── File attachment downloads (design doc file-attachment-download) ──

async fn file_mock(behavior: &'static str) -> Arc<MockAdapter> {
    let adapter = MockAdapter::new("fs");
    *adapter.file_behavior.lock().await = behavior;
    Arc::new(adapter)
}

#[test]
fn file_refs_parses_current_legacy_and_extended_forms() {
    use super::context::file_refs;

    let text = "a [file: 报告.pptx (lark_file_key: fk_1)] b [audio (key: fk_2)] c \
                [media: clip (lark_file_key: fk_3; msg_id: om_9)] d";
    let refs = file_refs(text);
    assert_eq!(refs.len(), 3, "{refs:?}");
    assert_eq!(refs[0].name, "报告.pptx");
    assert_eq!(refs[0].key, "fk_1");
    assert_eq!(refs[1].name, "");
    assert_eq!(refs[1].key, "fk_2", "legacy (key: …) suffix must parse");
    assert_eq!(refs[2].key, "fk_3", "; msg_id annotation tolerated");

    // Not placeholders: other bracket kinds, missing key, malformed suffix.
    let none = file_refs("[image: x] [file] [file: y (lark_file_key:)] [text (key: z)]");
    assert!(none.is_empty(), "{none:?}");

    // A ']' inside the file name truncates the placeholder — documented
    // degradation: no ref, no panic, text untouched.
    let tricky = file_refs("[file: a]b (lark_file_key: fk_4)]");
    assert!(tricky.is_empty(), "{tricky:?}");
}

#[tokio::test]
async fn fetch_message_files_rewrites_placeholder_to_saved_path() {
    use super::context::fetch_message_files;

    let adapter: Arc<dyn PlatformAdapter> = file_mock("ok").await;
    let dir = tempfile::tempdir().unwrap();
    let mut blocks = vec![ContentBlock::Text {
        text: "填这个表 [file: 报告.pptx (lark_file_key: fk_1)] 谢谢".into(),
    }];

    fetch_message_files(&adapter, "om_1", &mut blocks, dir.path()).await;

    assert_eq!(blocks.len(), 1, "no reminder, no note lines: {blocks:?}");
    let ContentBlock::Text { text } = &blocks[0] else {
        panic!("expected text block");
    };
    assert!(text.contains("(saved: "), "text: {text}");
    assert!(text.contains("报告.pptx"), "text: {text}");
    assert!(!text.contains("lark_file_key"), "text: {text}");
    // The file really landed under dest_dir.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn fetch_message_files_trigger_failure_keeps_bare_placeholder() {
    use super::context::fetch_message_files;

    let adapter: Arc<dyn PlatformAdapter> = file_mock("err").await;
    let dir = tempfile::tempdir().unwrap();
    let mut blocks = vec![ContentBlock::Text {
        text: "[file: 大.zip (lark_file_key: fk_9)]".into(),
    }];

    fetch_message_files(&adapter, "om_1", &mut blocks, dir.path()).await;

    assert_eq!(blocks.len(), 1, "trigger failures add nothing: {blocks:?}");
    let ContentBlock::Text { text } = &blocks[0] else {
        panic!("expected text block");
    };
    assert_eq!(text, "[file: 大.zip (lark_file_key: fk_9)]");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn fetch_message_files_empty_message_id_skips() {
    use super::context::fetch_message_files;

    let adapter: Arc<dyn PlatformAdapter> = file_mock("ok").await;
    let dir = tempfile::tempdir().unwrap();
    let mut blocks = vec![ContentBlock::Text {
        text: "[file: a.pdf (lark_file_key: fk_1)]".into(),
    }];

    fetch_message_files(&adapter, "", &mut blocks, dir.path()).await;

    let ContentBlock::Text { text } = &blocks[0] else {
        panic!("expected text block");
    };
    assert!(text.contains("lark_file_key"), "untouched: {text}");
}

#[tokio::test]
async fn history_files_download_per_line_and_annotate_failures() {
    use super::context::{assemble_history_with_files, FILE_HISTORY_DOWNLOAD_MAX};

    // fail mock: every line's placeholder gets `; msg_id:` annotated —
    // history lines carry no msg_id of their own.
    let adapter: Arc<dyn PlatformAdapter> = file_mock("err").await;
    let dir = tempfile::tempdir().unwrap();
    let messages: Vec<HistoryMessage> = ["om_a", "om_b"]
        .iter()
        .map(|id| HistoryMessage {
            message_id: id.to_string(),
            create_time: 1_700_000_000_000,
            sender_id: "ou_1".into(),
            sender_name: None,
            text: "[file: x.pdf (lark_file_key: fk_x)]".into(),
            image_keys: vec![],
            parent_id: None,
        })
        .collect();
    let refs: Vec<&HistoryMessage> = messages.iter().collect();
    let text = assemble_history_with_files(&adapter, &refs, &Default::default(), dir.path()).await;
    assert!(
        text.contains("(lark_file_key: fk_x; msg_id: om_a)"),
        "{text}"
    );
    assert!(
        text.contains("(lark_file_key: fk_x; msg_id: om_b)"),
        "{text}"
    );

    // ok mock: saved paths replace the suffix per line.
    let adapter: Arc<dyn PlatformAdapter> = file_mock("ok").await;
    let text = assemble_history_with_files(&adapter, &refs, &Default::default(), dir.path()).await;
    assert!(text.contains("(saved: "), "{text}");
    assert!(!text.contains("lark_file_key"), "{text}");
    assert_eq!(
        std::fs::read_dir(dir.path().join("om_a")).unwrap().count(),
        1
    );

    // cap: FILE_HISTORY_DOWNLOAD_MAX newest download; older lines are
    // annotated only (still manually fetchable via the inline msg_id).
    let adapter: Arc<dyn PlatformAdapter> = file_mock("ok").await;
    let many: Vec<HistoryMessage> = (0..=FILE_HISTORY_DOWNLOAD_MAX as u32)
        .map(|i| HistoryMessage {
            message_id: format!("om_{i}"),
            create_time: 1_700_000_000_000 + i64::from(i),
            sender_id: "ou_1".into(),
            sender_name: None,
            text: "[file: x.pdf (lark_file_key: fk_x)]".into(),
            image_keys: vec![],
            parent_id: None,
        })
        .collect();
    let refs: Vec<&HistoryMessage> = many.iter().collect();
    let text = assemble_history_with_files(&adapter, &refs, &Default::default(), dir.path()).await;
    // Oldest message (om_0) exhausted the budget → annotated, not saved.
    assert!(
        text.contains("(lark_file_key: fk_x; msg_id: om_0)"),
        "{text}"
    );
    // Newest is saved.
    assert!(
        text.contains(&format!(
            "(saved: {})",
            dir.path()
                .join(format!("om_{FILE_HISTORY_DOWNLOAD_MAX}"))
                .join("x.pdf")
                .display()
        )),
        "{text}"
    );
}

#[tokio::test]
async fn history_quote_snippet_is_not_downloaded() {
    use super::context::assemble_history_with_files;

    // The `↩` snippet is the QUOTED message's text: its placeholder must
    // not be downloaded against the quoting message's id (doomed fetch,
    // dead annotation). It passes through verbatim.
    let adapter: Arc<dyn PlatformAdapter> = file_mock("ok").await;
    let dir = tempfile::tempdir().unwrap();
    let messages = [HistoryMessage {
        message_id: "om_quoter".into(),
        create_time: 1_700_000_000_000,
        sender_id: "ou_1".into(),
        sender_name: None,
        text: "回复你".into(),
        image_keys: vec![],
        parent_id: None,
    }];
    let refs: Vec<&HistoryMessage> = messages.iter().collect();
    let quotes = std::collections::HashMap::from([(
        "om_quoter".to_string(),
        "ou_x: [file: 原文.pdf (lark_file_key: fk_parent)]".to_string(),
    )]);
    let text = assemble_history_with_files(&adapter, &refs, &quotes, dir.path()).await;
    assert!(
        text.contains("↩ ou_x: [file: 原文.pdf (lark_file_key: fk_parent)]"),
        "snippet verbatim: {text}"
    );
    assert!(
        !text.contains("msg_id"),
        "no annotation on the snippet: {text}"
    );
    assert!(!text.contains("(saved:"), "no download attempted: {text}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn quoted_prefix_downloads_with_its_own_message_id() {
    // A quote-reply to a file message: the quoted block processes the
    // placeholder against the QUOTED message's id (annotate mode — the
    // line format carries no msg_id of its own).
    let mock = file_mock("err").await;
    *mock.quoted.lock().await = Some(HistoryMessage {
        message_id: "om_file".into(),
        create_time: 1_700_000_000_000,
        sender_id: "ou_x".into(),
        sender_name: None,
        text: "[file: 原文件.pdf (lark_file_key: fk_f)]".into(),
        image_keys: vec![],
        parent_id: None,
    });
    let msg = ChannelMessage {
        external_chat_id: "oc_1".into(),
        external_user_id: "ou_1".into(),
        external_message_id: Some("om_q".into()),
        is_mention: true,
        raw_text: Some("看看这个".into()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: Some("om_file".into()),
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let adapter: Arc<dyn PlatformAdapter> = mock;
    let (blocks, _) = maybe_quoted_prefix(
        &adapter,
        &msg,
        RootDelivery::Pending,
        std::path::Path::new("test-files-root"),
    )
    .await
    .expect("quoted block");
    let ContentBlock::Text { text } = &blocks[0] else {
        panic!("expected text block: {blocks:?}");
    };
    assert!(
        text.contains("(lark_file_key: fk_f; msg_id: om_file)"),
        "annotated with the QUOTED message's id: {text}"
    );
}

// ── Message gate reactions ──────────────────────────────────────────

fn gate_config(platform: PlatformConfig) -> ChannelConfig {
    ChannelConfig {
        name: "gate".to_string(),
        enabled: true,
        platform,
        allowed_users: vec!["user-1".to_string()],
        ..Default::default()
    }
}

fn feishu_gate_config() -> ChannelConfig {
    gate_config(PlatformConfig::Feishu {
        app_id: "app".to_string(),
        app_secret: "secret".to_string(),
    })
}

/// A throwaway store for gate tests (mention overrides default to none).
async fn gate_store() -> Arc<dyn ChannelStore> {
    let (_pool, store) = create_test_pool().await;
    store
}

/// Gate the message and fire its reaction inline, so tests can assert on
/// the mock adapter's reactions (production fires it off the gate loop).
async fn gate_with_reaction(
    adapter: &Arc<dyn PlatformAdapter>,
    config: &ChannelConfig,
    store: &Arc<dyn ChannelStore>,
    msg: &ChannelMessage,
) -> Gate {
    gate_with_snapshot(adapter, config, store, msg).await.0
}

/// Same, also returning the gate-time watch snapshot.
async fn gate_with_snapshot(
    adapter: &Arc<dyn PlatformAdapter>,
    config: &ChannelConfig,
    store: &Arc<dyn ChannelStore>,
    msg: &ChannelMessage,
) -> (Gate, bool) {
    let (gate, reaction, watch_on) = gate_message(config, store, msg).await;
    send_gate_reaction(adapter, config, msg, reaction).await;
    (gate, watch_on)
}

#[tokio::test]
async fn gate_accepts_allowed_mention_with_ack_reaction() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let msg = channel_message(None, true, true);

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &gate_store().await, &msg).await,
        Gate::Allow
    );
    let reactions = mock.reactions.lock().await.clone();
    assert_eq!(reactions, [("msg-1".to_string(), "OneSecond".to_string())]);
}

#[tokio::test]
async fn gate_acks_queue_command_with_queue_reaction() {
    // /q（与 /queue）排队消息用专属 ack："收到，排队候着"——OneSecond
    // 承诺马上处理，队列不做这个承诺。无效 /q（无文本）没落队，仍
    // 用普通 ack。
    for (raw, want) in [
        ("/q 排在后面", "Get"),
        ("/queue 也排在后面", "Get"),
        ("/q", "OneSecond"),
        ("/steer 插一句", "OneSecond"),
        ("普通消息", "OneSecond"),
    ] {
        let mock = Arc::new(MockAdapter::new("fs"));
        let adapter: Arc<dyn PlatformAdapter> = mock.clone();
        let mut msg = channel_message(None, true, true);
        msg.raw_text = Some(raw.to_string());

        assert_eq!(
            gate_with_reaction(&adapter, &feishu_gate_config(), &gate_store().await, &msg).await,
            Gate::Allow
        );
        let reactions = mock.reactions.lock().await.clone();
        assert_eq!(
            reactions,
            [("msg-1".to_string(), want.to_string())],
            "raw: {raw}"
        );
    }
}

#[tokio::test]
async fn gate_denies_unlisted_user_with_denied_reaction() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let mut msg = channel_message(None, true, true);
    msg.external_user_id = "stranger".to_string();

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &gate_store().await, &msg).await,
        Gate::Denied
    );
    let reactions = mock.reactions.lock().await.clone();
    assert_eq!(reactions, [("msg-1".to_string(), "THANKS".to_string())]);
}

#[tokio::test]
async fn gate_stays_silent_for_unlisted_user_without_mention() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let mut msg = channel_message(None, true, true);
    msg.external_user_id = "stranger".to_string();
    msg.is_mention = false;

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &gate_store().await, &msg).await,
        Gate::Denied
    );
    assert!(mock.reactions.lock().await.is_empty());
}

#[tokio::test]
async fn gate_marks_allowed_mention_miss_not_addressed() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &gate_store().await, &msg).await,
        Gate::NotAddressed
    );
    assert!(mock.reactions.lock().await.is_empty());
}

#[tokio::test]
async fn gate_reacts_to_unlisted_user_when_mentions_not_required() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        require_mention: false,
        ..feishu_gate_config()
    };
    let mut msg = channel_message(None, true, true);
    msg.external_user_id = "stranger".to_string();
    msg.is_mention = false;

    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &msg).await,
        Gate::Denied
    );
    let reactions = mock.reactions.lock().await.clone();
    assert_eq!(reactions, [("msg-1".to_string(), "THANKS".to_string())]);
}

#[tokio::test]
async fn gate_stays_silent_for_blocked_user() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        blocked_users: vec!["user-1".to_string()],
        ..feishu_gate_config()
    };
    let msg = channel_message(None, true, true);

    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &msg).await,
        Gate::Denied
    );
    assert!(mock.reactions.lock().await.is_empty());
}

#[tokio::test]
async fn gate_thread_message_inherits_chat_users_grant() {
    // `chat_users["chat-1"]` authorizes user-2 in that chat; a thread
    // message carries the group's chat_id, so the grant applies inside
    // threads unchanged — and nowhere else.
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        chat_users: std::collections::HashMap::from([(
            "chat-1".to_string(),
            vec!["user-2".to_string()],
        )]),
        ..feishu_gate_config()
    };

    let mut thread_msg = channel_message(Some("omt_1"), true, true);
    thread_msg.external_user_id = "user-2".to_string();
    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &thread_msg).await,
        Gate::Allow
    );

    let mut elsewhere = channel_message(None, true, true);
    elsewhere.external_user_id = "user-2".to_string();
    elsewhere.external_chat_id = "chat-2".to_string();
    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &elsewhere).await,
        Gate::Denied
    );
}

#[tokio::test]
async fn gate_telegram_acks_with_eyes_and_denies_with_folded_hands() {
    let mock = Arc::new(MockAdapter::new("tg"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = gate_config(PlatformConfig::Telegram {
        token: "fake".to_string(),
    });

    let msg = channel_message(None, true, true);
    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &msg).await,
        Gate::Allow
    );

    let mut denied = channel_message(None, true, true);
    denied.external_user_id = "stranger".to_string();
    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &denied).await,
        Gate::Denied
    );

    let reactions = mock.reactions.lock().await.clone();
    assert_eq!(
        reactions,
        [
            ("msg-1".to_string(), "👀".to_string()),
            ("msg-1".to_string(), "🙏".to_string()),
        ]
    );
}

#[tokio::test]
async fn gate_acks_every_allowed_message_when_mentions_not_required() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let config = ChannelConfig {
        require_mention: false,
        ..feishu_gate_config()
    };
    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;

    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &msg).await,
        Gate::Allow
    );
    let reactions = mock.reactions.lock().await.clone();
    assert_eq!(reactions, [("msg-1".to_string(), "OneSecond".to_string())]);
}

#[tokio::test]
async fn gate_skips_reaction_without_message_id() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let mut msg = channel_message(None, true, false);
    msg.external_user_id = "stranger".to_string();

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &gate_store().await, &msg).await,
        Gate::Denied
    );
    assert!(mock.reactions.lock().await.is_empty());
}

// ── Mention overrides (/mention) ────────────────────────────────────

#[tokio::test]
async fn gate_chat_override_off_allows_non_mention() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let store = gate_store().await;
    // Config requires mentions; the chat override turns it off.
    store
        .set_mention_override("gate", "chat-1", false)
        .await
        .unwrap();
    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &store, &msg).await,
        Gate::Allow
    );
}

#[tokio::test]
async fn gate_chat_override_on_tightens_permissive_config() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let store = gate_store().await;
    store
        .set_mention_override("gate", "chat-1", true)
        .await
        .unwrap();
    let config = ChannelConfig {
        require_mention: false,
        ..feishu_gate_config()
    };
    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;

    assert_eq!(
        gate_with_reaction(&adapter, &config, &store, &msg).await,
        Gate::NotAddressed
    );
    // …while a mention still passes.
    let mention = channel_message(None, true, true);
    assert_eq!(
        gate_with_reaction(&adapter, &config, &store, &mention).await,
        Gate::Allow
    );
}

#[tokio::test]
async fn gate_thread_override_wins_then_falls_back_to_chat() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let store = gate_store().await;
    // Chat requires mentions (override); the thread opts out.
    store
        .set_mention_override("gate", "chat-1", true)
        .await
        .unwrap();
    store
        .set_mention_override("gate", "thread-1", false)
        .await
        .unwrap();
    let mut msg = channel_message(Some("thread-1"), true, true);
    msg.is_mention = false;

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &store, &msg).await,
        Gate::Allow
    );

    // Thread override cleared: the chat override applies.
    store
        .clear_mention_override("gate", "thread-1")
        .await
        .unwrap();
    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &store, &msg).await,
        Gate::NotAddressed
    );
}

#[test]
fn mention_command_parse() {
    assert!(matches!(
        parse_channel_command(Some("/mention")),
        ChannelCommand::Mention(None)
    ));
    assert!(matches!(
        parse_channel_command(Some("/mention on")),
        ChannelCommand::Mention(Some(OverrideMode::On))
    ));
    assert!(matches!(
        parse_channel_command(Some("/mention off")),
        ChannelCommand::Mention(Some(OverrideMode::Off))
    ));
    assert!(matches!(
        parse_channel_command(Some("/mention reset")),
        ChannelCommand::Mention(Some(OverrideMode::Reset))
    ));
    assert!(matches!(
        parse_channel_command(Some("/mention loudly")),
        ChannelCommand::InvalidMentionCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/mention off now")),
        ChannelCommand::InvalidMentionCommand
    ));
    // `/mentions` reports as an unknown command.
    assert!(matches!(
        parse_channel_command(Some("/mentions")),
        ChannelCommand::Unknown(_)
    ));
    assert!(HELP_TEXT.contains("/mention"));
}

#[test]
fn threads_command_parse() {
    assert!(matches!(
        parse_channel_command(Some("/threads")),
        ChannelCommand::Threads(None)
    ));
    assert!(matches!(
        parse_channel_command(Some("/threads on")),
        ChannelCommand::Threads(Some(OverrideMode::On))
    ));
    assert!(matches!(
        parse_channel_command(Some("/threads off")),
        ChannelCommand::Threads(Some(OverrideMode::Off))
    ));
    assert!(matches!(
        parse_channel_command(Some("/threads reset")),
        ChannelCommand::Threads(Some(OverrideMode::Reset))
    ));
    assert!(matches!(
        parse_channel_command(Some("/threads loudly")),
        ChannelCommand::InvalidThreadsCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/threads off now")),
        ChannelCommand::InvalidThreadsCommand
    ));
    assert!(HELP_TEXT.contains("/threads"));
}

#[test]
fn watch_command_parse() {
    assert!(matches!(
        parse_channel_command(Some("/watch")),
        ChannelCommand::Watch(None)
    ));
    assert!(matches!(
        parse_channel_command(Some("/watch on")),
        ChannelCommand::Watch(Some(true))
    ));
    assert!(matches!(
        parse_channel_command(Some("/watch off")),
        ChannelCommand::Watch(Some(false))
    ));
    // No `reset`: the watched set is the whole state.
    assert!(matches!(
        parse_channel_command(Some("/watch reset")),
        ChannelCommand::InvalidWatchCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/watch on now")),
        ChannelCommand::InvalidWatchCommand
    ));
    assert!(HELP_TEXT.contains("/watch"));
}

/// In a watch-on chat every plain message — @-mention or not — is
/// `NotAddressed` (no conversation trigger, no ack reaction): the
/// observer agent decides when to reply. Group commands still need an @;
/// unknown slash-words stay silent.
#[tokio::test]
async fn gate_watch_on_routes_everything_to_observer() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let sid = SessionId::new();
    store
        .save_mapping("gate", "chat-1", &sid, "chat-1", None, MappingKind::Watch)
        .await
        .unwrap();

    let mock = Arc::new(MockAdapter::new("gate"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    let msg_with = |raw: Option<&str>, mention: bool| {
        let mut msg = channel_message(None, true, true);
        msg.is_mention = mention;
        msg.raw_text = raw.map(str::to_string);
        msg
    };

    // Plain chatter AND @-mention alike: NotAddressed, silent, snapshot on.
    for (raw, mention) in [
        (Some("随便聊聊"), false),
        (Some("@bot 直接问你个问题"), true),
        (None, true),
        (Some("/infp"), false), // unknown slash-word: may be another bot's
    ] {
        let (gate, watch_on) = gate_with_snapshot(
            &adapter,
            &feishu_gate_config(),
            &store,
            &msg_with(raw, mention),
        )
        .await;
        assert_eq!(gate, Gate::NotAddressed, "raw: {raw:?} mention: {mention}");
        assert!(watch_on, "snapshot must mark the watch-on chat");
    }
    assert!(
        mock.reactions.lock().await.is_empty(),
        "no ack may promise a reply"
    );

    // Group commands need an @ even in watch mode: un-addressed ones are
    // silent no-ops, addressed ones execute (with the usual ack).
    for raw in ["/help", "/watch off", "/model k3"] {
        let (gate, watch_on) = gate_with_snapshot(
            &adapter,
            &feishu_gate_config(),
            &store,
            &msg_with(Some(raw), false),
        )
        .await;
        assert_eq!(gate, Gate::NotAddressed, "raw: {raw}");
        assert!(watch_on);
        let (gate, watch_on) = gate_with_snapshot(
            &adapter,
            &feishu_gate_config(),
            &store,
            &msg_with(Some(raw), true),
        )
        .await;
        assert_eq!(gate, Gate::Allow, "raw: {raw}");
        assert!(watch_on);
    }
    assert_eq!(mock.reactions.lock().await.len(), 3);

    // DM 同样遵守 watch：watch-on 的私聊静默镜像，不成黑洞；DM 命令免 @。
    let mut dm = channel_message(None, false, true);
    dm.raw_text = Some("悄悄话".to_string());
    let (gate, watch_on) = gate_with_snapshot(&adapter, &feishu_gate_config(), &store, &dm).await;
    assert_eq!(gate, Gate::NotAddressed, "watched DM stays silent");
    assert!(watch_on, "snapshot marks the watched DM too");
    let mut dm_cmd = channel_message(None, false, true);
    dm_cmd.is_mention = false;
    dm_cmd.raw_text = Some("/help".to_string());
    let (gate, watch_on) =
        gate_with_snapshot(&adapter, &feishu_gate_config(), &store, &dm_cmd).await;
    assert_eq!(gate, Gate::Allow, "DM commands stay @-free");
    assert!(watch_on);

    // Unwatched chat: the same message is NotAddressed with snapshot off.
    let (gate, watch_on) = gate_with_snapshot(
        &adapter,
        &feishu_gate_config(),
        &gate_store().await,
        &msg_with(Some("随便聊聊"), false),
    )
    .await;
    assert_eq!(gate, Gate::NotAddressed);
    assert!(!watch_on);
}

/// Watch-on chats mirror the WHOLE conversation: a plain message from a
/// user missing the allowlist skips that filter and steers to the
/// observer. Commands keep full access control; explicit blocks still
/// deny.
#[tokio::test]
async fn gate_watch_on_bypasses_user_allowlist_for_plain_messages() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let sid = SessionId::new();
    store
        .save_mapping("gate", "chat-1", &sid, "chat-1", None, MappingKind::Watch)
        .await
        .unwrap();

    let mock = Arc::new(MockAdapter::new("gate"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    let stranger = |raw: Option<&str>, mention: bool| {
        let mut msg = channel_message(None, true, true);
        msg.external_user_id = "stranger".to_string();
        msg.is_mention = mention;
        msg.raw_text = raw.map(str::to_string);
        msg
    };

    // Plain messages from an unlisted user: mirrored like anyone else's —
    // silent (no access-denied reaction), snapshot on.
    for (raw, mention) in [
        (Some("路过说一句"), false),
        (Some("@bot 陌生人问你"), true),
        (None, false),
    ] {
        let (gate, watch_on) = gate_with_snapshot(
            &adapter,
            &feishu_gate_config(),
            &store,
            &stranger(raw, mention),
        )
        .await;
        assert_eq!(gate, Gate::NotAddressed, "raw: {raw:?} mention: {mention}");
        assert!(watch_on, "snapshot must mark the watch-on chat");
    }
    assert!(
        mock.reactions.lock().await.is_empty(),
        "mirrored strangers stay silent"
    );

    // Unknown slash-words are NOT bypassed (they may be another bot's):
    // silent without a mention, the usual denied reaction with one.
    for (mention, want_reactions) in [(false, 0), (true, 1)] {
        let (gate, _) = gate_with_snapshot(
            &adapter,
            &feishu_gate_config(),
            &store,
            &stranger(Some("/infp"), mention),
        )
        .await;
        assert_eq!(gate, Gate::Denied, "mention: {mention}");
        assert_eq!(
            mock.reactions.lock().await.len(),
            want_reactions,
            "mention: {mention}"
        );
    }

    // …and an unlisted user's known COMMAND is still access-denied (with
    // the usual denied reaction, since it addresses the bot).
    let (gate, watch_on) = gate_with_snapshot(
        &adapter,
        &feishu_gate_config(),
        &store,
        &stranger(Some("/help"), true),
    )
    .await;
    assert_eq!(gate, Gate::Denied);
    assert!(!watch_on);
    assert_eq!(mock.reactions.lock().await.len(), 2, "denied reaction");

    // The bypass never covers the chat allowlist, explicit blocks, or a
    // disabled channel.
    for config in [
        ChannelConfig {
            allowed_chats: vec!["other-chat".to_string()],
            ..feishu_gate_config()
        },
        ChannelConfig {
            blocked_chats: vec!["chat-1".to_string()],
            ..feishu_gate_config()
        },
        ChannelConfig {
            enabled: false,
            ..feishu_gate_config()
        },
        ChannelConfig {
            blocked_users: vec!["user-1".to_string()],
            ..feishu_gate_config()
        },
    ] {
        assert_eq!(
            gate_with_reaction(
                &adapter,
                &config,
                &store,
                &channel_message(None, true, true)
            )
            .await,
            Gate::Denied
        );
    }
}

/// Group commands always require an @ — watch mode, mention-off
/// overrides, and mention-off channel configs alike.
#[tokio::test]
async fn gate_group_command_requires_mention_in_every_mode() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    let group_cmd = |mention: bool| {
        let mut msg = channel_message(None, true, true);
        msg.is_mention = mention;
        msg.raw_text = Some("/help".to_string());
        msg
    };

    // Mention-off channel config: plain chatter passes, the command does
    // not.
    let config = ChannelConfig {
        require_mention: false,
        ..feishu_gate_config()
    };
    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &group_cmd(false)).await,
        Gate::NotAddressed
    );
    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &group_cmd(true)).await,
        Gate::Allow
    );

    // Mention-off chat override: same tightening.
    let store = gate_store().await;
    store
        .set_mention_override("gate", "chat-1", false)
        .await
        .unwrap();
    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &store, &group_cmd(false)).await,
        Gate::NotAddressed
    );

    // Inside a thread the same rule applies (a thread is still the group).
    let mut thread_cmd = channel_message(Some("thread-1"), true, true);
    thread_cmd.is_mention = false;
    thread_cmd.raw_text = Some("/help".to_string());
    assert_eq!(
        gate_with_reaction(
            &adapter,
            &feishu_gate_config(),
            &gate_store().await,
            &thread_cmd
        )
        .await,
        Gate::NotAddressed
    );

    // A DM command never needs an @ — the group-only rule can't bite
    // (is_group=false skips it), even under a mention-off config.
    let mut dm_cmd = channel_message(None, false, true);
    dm_cmd.is_mention = false;
    dm_cmd.raw_text = Some("/help".to_string());
    assert_eq!(
        gate_with_reaction(&adapter, &config, &gate_store().await, &dm_cmd).await,
        Gate::Allow
    );
}

/// Without watch the same non-mention command is not addressed.
#[tokio::test]
async fn gate_unwatched_command_without_mention_stays_not_addressed() {
    let mock = Arc::new(MockAdapter::new("fs"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;
    msg.raw_text = Some("/help".to_string());

    assert_eq!(
        gate_with_reaction(&adapter, &feishu_gate_config(), &gate_store().await, &msg).await,
        Gate::NotAddressed
    );
}

/// `/watch on|off`: admin-gated mutations, chat-scoped refusals, eager
/// create on on, pure kind flips (continuity: in-flight run and queued
/// mailbox survive off), and resume on re-on.
#[tokio::test]
async fn watch_command_query_set_off() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    // Blackhole model: the observer run hangs on the model call, so a
    // steer stays pending in the mailbox across `/watch off`
    // (deterministic — same trick as the /mailbox test).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".to_string(),
            app_secret: "secret".to_string(),
        },
        require_mention: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |user: &str, text: &str, thread: Option<&str>, group: bool| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        image_keys: vec![],
        thread_id: thread.map(str::to_string),
        root_id: None,
        parent_id: None,
        is_group: group,
        create_time: Some(1000),
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // Non-admin mutation: denied, nothing persisted.
    let reply = handle(msg("ou_random", "/watch on", None, true))
        .await
        .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Permission denied: not in admin_users.")
    );
    assert!(!matches!(
        store.find_mapping_kind("mock", "oc_1").await.unwrap(),
        Some((_, crate::channels::MappingKind::Watch))
    ));

    // DMs and threads refuse: watch is chat-scoped.
    let reply = handle(msg("ou_admin", "/watch on", None, false))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("No need for this in DMs"));
    let reply = handle(msg("ou_admin", "/watch on", Some("omt_1"), true))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("whole chat"));
    assert!(!matches!(
        store.find_mapping_kind("mock", "oc_1").await.unwrap(),
        Some((_, crate::channels::MappingKind::Watch))
    ));

    // Admin turns it on: the observer session is created eagerly.
    let reply = handle(msg("ou_admin", "/watch on", None, true))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("Watch on"));
    assert!(matches!(
        store.find_mapping_kind("mock", "oc_1").await.unwrap(),
        Some((_, crate::channels::MappingKind::Watch))
    ));

    // Occupy the observer with a hung run, then steer a mirrored note
    // into its mailbox — the flip must NOT touch either (continuity:
    // nothing cancelled, nothing drained).
    let watch_sid = store
        .find_mapping("mock", "oc_1")
        .await
        .unwrap()
        .expect("watch on created the observer session");
    let text = |t: &str| {
        vec![ContentBlock::Text {
            text: t.to_string(),
        }]
    };
    kernel
        .send_message(&watch_sid, text("blocker"))
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let phase = kernel.get_session(&watch_sid).await.unwrap().phase;
        if phase == "streaming" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "observer run never blocked on the model"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    kernel.send_steer(&watch_sid, text("mirrored note")).await;
    loop {
        if kernel.mailbox_snapshot(&watch_sid).await.steer.len() == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "steer never landed in the mailbox"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // Admin turns it off: the kind flips back to normal, session kept.
    let reply = handle(msg("ou_admin", "/watch off", None, true))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("Watch off"));
    assert!(!matches!(
        store.find_mapping_kind("mock", "oc_1").await.unwrap(),
        Some((_, crate::channels::MappingKind::Watch))
    ));
    let off_sid = store.find_mapping("mock", "oc_1").await.unwrap();
    assert_eq!(
        off_sid,
        Some(watch_sid.clone()),
        "off keeps the same observer session"
    );
    let snap = kernel.mailbox_snapshot(&watch_sid).await;
    assert_eq!(
        snap.steer.len(),
        1,
        "continuity: the flip must not drain the observer mailbox: {snap:?}"
    );

    // Re-on resumes the SAME observer session (kind flips back).
    let reply = handle(msg("ou_admin", "/watch on", None, true))
        .await
        .unwrap();
    assert!(reply.is_some());
    assert!(matches!(
        store.find_mapping_kind("mock", "oc_1").await.unwrap(),
        Some((_, crate::channels::MappingKind::Watch))
    ));
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        off_sid,
        "the same session resumes with its context"
    );

    // Idempotent `/watch on`（已开启时再开）是纯 no-op：不 cancel 进行
    // 中的 run、不动 mailbox。
    kernel
        .send_message(&watch_sid, text("blocker-2"))
        .await
        .unwrap();
    loop {
        let phase = kernel.get_session(&watch_sid).await.unwrap().phase;
        if phase == "streaming" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "observer run never blocked on the model"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    kernel.send_steer(&watch_sid, text("note-2")).await;
    loop {
        // continuity：off 没清场，"mirrored note" 与 "note-2" 并存。
        if kernel.mailbox_snapshot(&watch_sid).await.steer.len() == 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "steer never landed in the mailbox"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let reply = handle(msg("ou_admin", "/watch on", None, true))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("Watch on"));
    assert_eq!(
        kernel.get_session(&watch_sid).await.unwrap().phase,
        "streaming",
        "idempotent on must not cancel the in-flight run"
    );
    assert_eq!(
        kernel.mailbox_snapshot(&watch_sid).await.steer.len(),
        2,
        "idempotent on must not drain the mailbox"
    );

    // Bare `/watch` reports the state via an info reply (text fallback
    // on card-less platforms).
    let before = mock.outgoing.lock().await.len();
    let reply = handle(msg("ou_random", "/watch", None, true))
        .await
        .unwrap();
    assert!(reply.is_none(), "info replies go straight to the adapter");
    let out = mock.outgoing.lock().await;
    assert!(out.len() > before, "the query must produce an info reply");
    let ContentBlock::Text { text } = &out.last().unwrap().1[0] else {
        panic!("expected text info reply");
    };
    assert!(text.contains("👁 Watch") && text.contains("`on`"), "{text}");

    // `/watch off` on a never-watched chat says so instead of pretending.
    let reply = handle(msg("ou_admin", "/watch off", None, true))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("Watch off"));
    let reply = handle({
        let mut m = msg("ou_admin", "/watch off", None, true);
        m.external_chat_id = "oc_never".to_string();
        m
    })
    .await
    .unwrap();
    assert_eq!(reply.as_deref(), Some("Watch is not on for this chat."));
}

/// `/watch off`（RPC off 同）对未开启 watch、但有普通会话在跑的群是
/// 纯 no-op：不 cancel、不清 mailbox、不动 kind——绝不能误杀普通会话
/// 的进行中工作（一行制回归防护）。
#[tokio::test]
async fn watch_off_without_watch_is_noop() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    // 普通会话 + 占用 run + mailbox 里一条待办 steer。
    let (sid, _) = get_or_create_session(
        "mock",
        &store,
        &kernel,
        "oc_1",
        "oc_1",
        None,
        MappingKind::Normal,
    )
    .await
    .unwrap();
    let text = |t: &str| {
        vec![ContentBlock::Text {
            text: t.to_string(),
        }]
    };
    kernel.send_message(&sid, text("blocker")).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let phase = kernel.get_session(&sid).await.unwrap().phase;
        if phase == "streaming" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "run never blocked");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    kernel.send_steer(&sid, text("queued")).await;
    loop {
        if kernel.mailbox_snapshot(&sid).await.steer.len() == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "steer never landed");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let status = crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_1", false,
    )
    .await
    .unwrap();
    assert_eq!(
        status,
        crate::channels::ChannelWatchStatus {
            on: false,
            session_id: None
        },
        "off on an unwatched chat reports nothing-to-do"
    );
    assert!(
        matches!(
            store.find_mapping_kind("mock", "oc_1").await.unwrap(),
            Some((_, MappingKind::Normal))
        ),
        "kind untouched"
    );
    assert_eq!(
        kernel.get_session(&sid).await.unwrap().phase,
        "streaming",
        "off must not cancel an ordinary session's run"
    );
    assert_eq!(
        kernel.mailbox_snapshot(&sid).await.steer.len(),
        1,
        "off must not drain an ordinary session's mailbox"
    );
}

/// The tee itself: mirrored messages land in the observer session
/// (created lazily on first mirror), with no per-message mapping writes
/// and no duplicate session. （攒批窗口走 `mirror_enqueue` 测试接缝：
/// 全量并行压测时，3s 真实窗口 + flush 持久化会超出轮询期限。）
#[tokio::test]
async fn watch_mirror_integration() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    // Blackhole model: the run hangs on the model call, but the steered
    // user message is consumed and persisted regardless.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    let msg = |text: &str, mid: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(mid.to_string()),
        is_mention: false,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: format!(
                "[ts][from_user_id: ou_1][chat_id: oc_1][msg_id: {mid}][platform: feishu]\n{text}"
            ),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };

    // No mapping row: the tee must NOT create one — a missing row means
    // watch is off (or gc already ended it); mirroring would resurrect
    // it (or steer into a normal session, answering publicly).
    let w = std::time::Duration::from_millis(200);
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &msg("零", "om_0"),
        "lark_image",
        w,
    )
    .await;
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        None,
        "mirror never creates a mapping from nothing"
    );

    // Watch on (the switch eager-creates the session), then mirrors flow.
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_1", true)
        .await
        .unwrap();
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &msg("第一条", "om_1"),
        "lark_image",
        w,
    )
    .await;
    let sid = store
        .find_mapping("mock", "oc_1")
        .await
        .unwrap()
        .expect("watch on created the session");
    let routing = store.find_routing_by_session(&sid).await.unwrap().unwrap();
    assert!(routing.is_watch());
    assert_eq!(
        routing.reply_msg_id, None,
        "no delivery anchor while watched"
    );

    // Second mirror: same session, both messages present.
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &msg("第二条", "om_2"),
        "lark_image",
        w,
    )
    .await;
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        Some(sid.clone()),
        "no duplicate session"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let msgs = kernel.list_messages(&sid).await.unwrap_or_default();
        let blob = format!("{msgs:?}");
        if blob.contains("第一条") && blob.contains("第二条") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "mirrors never landed: {blob}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // `/watch off` between gate and tee (simulated: flip, then mirror):
    // the message is dropped, NOT answered by the now-normal session.
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_1", false)
        .await
        .unwrap();
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &msg("off 后", "om_2b"),
        "lark_image",
        w,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let blob = format!("{:?}", kernel.list_messages(&sid).await.unwrap_or_default());
    assert!(
        !blob.contains("off 后"),
        "post-off mirror must drop: {blob}"
    );
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_1", true)
        .await
        .unwrap();

    // Dangling mapping self-heal: delete the session out from under the
    // mapping; the next mirror must drop the stale row and recreate.
    kernel.delete_session(&sid).await.unwrap();
    // This kernel has no channel hub (no channels configured), so the
    // delete cascades nothing and the stale row genuinely survives;
    // re-save to keep the setup explicit either way. The cascade path
    // itself is covered by `delete_session_cascades_channel_mappings`.
    store
        .save_mapping("mock", "oc_1", &sid, "oc_1", None, MappingKind::Watch)
        .await
        .unwrap();
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &msg("第三条", "om_3"),
        "lark_image",
        w,
    )
    .await;
    // 攒批时代：heal 发生在窗口 flush（路由锁内 get-or-create），
    // mirror_message 返回时只完成入队——轮询等 mapping 换锚。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let new_sid = loop {
        let current = store.find_mapping("mock", "oc_1").await.unwrap();
        if let Some(candidate) = current {
            if candidate != sid {
                break candidate;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "self-heal never recreated the session"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_ne!(new_sid, sid, "a fresh session replaces the dead one");
}

/// 黑洞模型 kernel（与 `watch_mirror_integration` 同款）：run 挂在模型
/// 调用上，被 steer 的 user 消息照常消费落盘。各用例以不同 chat id
/// 隔离全局 pending 注册表（同进程并行测试）。
async fn watch_batch_harness() -> (Arc<dyn ChannelStore>, Arc<Kernel>, tempfile::TempDir) {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();
    (store, kernel, tmp)
}

/// watch 攒批测试的消息构造。
fn batch_msg(chat: &str, text: &str, mid: &str) -> ChannelMessage {
    ChannelMessage {
        external_chat_id: chat.to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(mid.to_string()),
        is_mention: false,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: format!(
                "[ts][from_user_id: ou_1][chat_id: {chat}][msg_id: {mid}][platform: feishu]\n{text}"
            ),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    }
}

/// 攒批：窗口内多条镜像合并为一次 steer——单条 user 消息按到达序含
/// 全部内容。窗口参数走 `mirror_enqueue` 测试接缝。
#[tokio::test]
async fn watch_mirror_batches_within_window() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_batch", true,
    )
    .await
    .unwrap();
    let sid = store
        .find_mapping("mock", "oc_batch")
        .await
        .unwrap()
        .expect("watch on created the session");

    let w = std::time::Duration::from_millis(200);
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_batch", "批一", "om_b1"),
        "lark_image",
        w,
    )
    .await;
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_batch", "批二", "om_b2"),
        "lark_image",
        w,
    )
    .await;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let msgs = kernel.list_messages(&sid).await.unwrap_or_default();
        let hits: Vec<_> = msgs
            .iter()
            .filter(|m| format!("{m:?}").contains("批一"))
            .collect();
        if !hits.is_empty() {
            assert_eq!(hits.len(), 1, "批一只随一次 steer 落盘");
            let blob = format!("{:?}", hits[0]);
            assert!(blob.contains("批二"), "同一批含第二条消息（合并 steer）");
            let (p1, p2) = (blob.find("批一").unwrap(), blob.find("批二").unwrap());
            assert!(p1 < p2, "批内保持到达序: {blob}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "batch never landed");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    kernel.stop().await;
}

/// 窗口内关 watch：pending 批在 flush 时被 kind 重读丢弃（steer 进
/// normal 会话会公开回复——这是 tee 唯一必须守的方向）。
#[tokio::test]
async fn watch_mirror_pending_dropped_when_off_at_flush() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_off", true)
        .await
        .unwrap();
    let sid = store
        .find_mapping("mock", "oc_off")
        .await
        .unwrap()
        .expect("watch on created the session");

    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_off", "off 前排", "om_c1"),
        "lark_image",
        std::time::Duration::from_millis(300),
    )
    .await;
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_off", false,
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let blob = format!("{:?}", kernel.list_messages(&sid).await.unwrap_or_default());
    assert!(
        !blob.contains("off 前排"),
        "off at flush must drop the batch: {blob}"
    );
    kernel.stop().await;
}

/// 连续性语义：off→on 落在窗口内，批在 flush 时重读 kind=Watch → 照
/// 常 steer（tee 时间可跨翻转抹——安全方向：flush 只在 kind=Watch
/// 时 steer，与翻转同路由锁互斥，flush 动作本身不产生公开回复）。
#[tokio::test]
async fn watch_mirror_off_on_within_window_still_lands() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_cont", true,
    )
    .await
    .unwrap();
    let sid = store
        .find_mapping("mock", "oc_cont")
        .await
        .unwrap()
        .expect("watch on created the session");

    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_cont", "窗口期", "om_k1"),
        "lark_image",
        std::time::Duration::from_millis(300),
    )
    .await;
    // 窗口内 off→on：翻转只切 kind，不清场。
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_cont", false,
    )
    .await
    .unwrap();
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_cont", true,
    )
    .await
    .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let blob = format!("{:?}", kernel.list_messages(&sid).await.unwrap_or_default());
        if blob.contains("窗口期") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "batch should land (kind Watch at flush): {blob}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    kernel.stop().await;
}

/// 洪峰交接：提前 flush 后到达的消息搭仍在睡的窗口任务便车（或其
/// 完成后经 `is_finished` 自愈的新任务）——无论如何准点落盘、
/// exactly-once。
#[tokio::test]
async fn watch_mirror_post_cap_message_rides_sleeping_task() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_hand", true,
    )
    .await
    .unwrap();
    let sid = store
        .find_mapping("mock", "oc_hand")
        .await
        .unwrap()
        .expect("watch on created the session");

    let w = std::time::Duration::from_millis(300);
    for i in 0..crate::channels::hub::watch::BATCH_CAP {
        crate::channels::hub::watch::mirror_enqueue(
            "mock",
            &store,
            &kernel,
            &batch_msg("oc_hand", &format!("潮头{i:02}"), &format!("om_h{i:02}")),
            "lark_image",
            w,
        )
        .await;
    }
    // 第 50 条已内联提前 flush；下一条只能搭窗口任务的便车。
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_hand", "尾班", "om_h50"),
        "lark_image",
        w,
    )
    .await;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let msgs = kernel.list_messages(&sid).await.unwrap_or_default();
        let hits: Vec<_> = msgs
            .iter()
            .filter(|m| format!("{m:?}").contains("尾班"))
            .collect();
        if !hits.is_empty() {
            assert_eq!(hits.len(), 1, "尾班 exactly-once");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "尾班 never landed");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    kernel.stop().await;
}

/// flush 中到达的消息不搁浅：窗口任务 take 后自清句柄，flush 期间
/// 的入队另起新任务——闲聊收尾的一条也必须到达观察者。
#[tokio::test]
async fn watch_mirror_enqueue_during_flush_is_not_stranded() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_mid", true)
        .await
        .unwrap();
    let sid = store
        .find_mapping("mock", "oc_mid")
        .await
        .unwrap()
        .expect("watch on created the session");

    // 测试攥住路由锁：W1 的 flush 必阻塞其上（彼时 take 已完成）。
    let guard = crate::utils::g_lock::g_lock("channel_route:mock:oc_mid").await;
    let w = std::time::Duration::from_millis(100);
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_mid", "首条", "om_m1"),
        "lark_image",
        w,
    )
    .await;
    // 等 W1 醒来 take（批已取、flush 堵在锁上），再入队第二条——
    // take 自清句柄后这里必须另起 W2，否则"尾条"搁浅到下一条消息。
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_mid", "尾条", "om_m2"),
        "lark_image",
        w,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    drop(guard);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let msgs = kernel.list_messages(&sid).await.unwrap_or_default();
        let h1 = msgs
            .iter()
            .filter(|m| format!("{m:?}").contains("首条"))
            .count();
        let h2 = msgs
            .iter()
            .filter(|m| format!("{m:?}").contains("尾条"))
            .count();
        if h1 >= 1 && h2 >= 1 {
            assert_eq!((h1, h2), (1, 1), "both exactly-once");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "enqueue during flush must not strand: {msgs:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    kernel.stop().await;
}

/// 洪峰提前 flush：pending 满 `BATCH_CAP` 不等窗口即 flush（观察者更
/// 该早看，且批大小有界）。
#[tokio::test]
async fn watch_mirror_early_flush_at_batch_cap() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_flood", true,
    )
    .await
    .unwrap();
    let sid = store
        .find_mapping("mock", "oc_flood")
        .await
        .unwrap()
        .expect("watch on created the session");

    let long_window = std::time::Duration::from_secs(30);
    for i in 0..crate::channels::hub::watch::BATCH_CAP {
        crate::channels::hub::watch::mirror_enqueue(
            "mock",
            &store,
            &kernel,
            &batch_msg("oc_flood", &format!("flood{i:02}"), &format!("om_f{i:02}")),
            "lark_image",
            long_window,
        )
        .await;
    }
    // 第 50 条触发内联提前 flush：窗口（30s）远没到，5s 内落盘即证。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let blob = format!("{:?}", kernel.list_messages(&sid).await.unwrap_or_default());
        if blob.contains("flood49") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "early flush never fired"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    kernel.stop().await;
}

/// M1 连续性 pin（2026-09-02 hrli 拍板：kind 只是输入过滤器）：watch
/// 期间攒批 flush 进 mailbox、run 忙未消费，随后 off——该批**保留**
/// 在 mailbox（flip 绝不清场）。过了滤的就是普通会话内容：它将被下
/// 一个（normal）run 消费并公开回复，按连续性接受（每窗口至多一批；
/// run 忙跨窗口可积存多批）。
#[tokio::test]
async fn watch_mirror_queued_batch_survives_off() {
    let (store, kernel, _tmp) = watch_batch_harness().await;
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_m1q", true)
        .await
        .unwrap();
    let sid = store
        .find_mapping("mock", "oc_m1q")
        .await
        .unwrap()
        .expect("watch on created the session");

    // 黑洞模型占住 run（streaming），随后的批只能排队不进 run。
    kernel
        .send_message(
            &sid,
            vec![ContentBlock::Text {
                text: "blocker".to_string(),
            }],
        )
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let phase = kernel.get_session(&sid).await.unwrap().phase;
        if phase == "streaming" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "observer run never blocked on the model"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // Watch 期间镜像一条：窗口 flush 后批作为一条 steer 排进 mailbox。
    crate::channels::hub::watch::mirror_enqueue(
        "mock",
        &store,
        &kernel,
        &batch_msg("oc_m1q", "排队批", "om_q1"),
        "lark_image",
        std::time::Duration::from_millis(200),
    )
    .await;
    loop {
        if kernel.mailbox_snapshot(&sid).await.steer.len() == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "mirrored batch never queued in the mailbox"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // off：纯 kind 切换——排队的镜像批必须原样保留（不清场）。
    crate::channels::hub::watch::set_channel_watch_by_name(
        &store, &kernel, "mock", "oc_m1q", false,
    )
    .await
    .unwrap();
    assert!(!matches!(
        store.find_mapping_kind("mock", "oc_m1q").await.unwrap(),
        Some((_, MappingKind::Watch))
    ));
    let snap = kernel.mailbox_snapshot(&sid).await;
    assert_eq!(
        snap.steer.len(),
        1,
        "off 绝不清场：排队批保留待消费: {snap:?}"
    );
    assert!(
        format!("{snap:?}").contains("排队批"),
        "保留的正是那条镜像批: {snap:?}"
    );
    kernel.stop().await;
}

/// `Kernel::delete_session` cascades the channel routing rows with the
/// session (治本): a deleted observer leaves no dangling `watch:{chat}`
/// mapping routing mirrors into the void. Covers the
/// `delete_by_sessions` store path — `watch_mirror_integration` cannot
/// (its kernel has no hub, so it re-dangles rows manually).
#[tokio::test]
async fn delete_session_cascades_channel_mappings() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    // channels 非空才有 hub（级联的执行者）；禁用态不启动真实通道。
    kconfig.channels.push(ChannelConfig {
        name: "mock".to_string(),
        enabled: false,
        platform: PlatformConfig::Feishu {
            app_id: "stub".to_string(),
            app_secret: "stub".to_string(),
        },
        ..ChannelConfig::default()
    });
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    let hub = kernel.channel_manager().expect("channels configured → hub");
    let store = hub.store();

    // A live observer session with its watch mapping.
    let (sid, _) = get_or_create_session(
        "mock",
        &store,
        &kernel,
        "oc_1",
        "oc_1",
        None,
        MappingKind::Watch,
    )
    .await
    .unwrap();
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        Some(sid.clone())
    );

    kernel.delete_session(&sid).await.unwrap();
    assert_eq!(
        store.find_mapping("mock", "oc_1").await.unwrap(),
        None,
        "the mapping must go with the session"
    );
}

/// `/bind <sid>` refuses to retarget a watch observer session.
#[tokio::test]
async fn bind_refuses_watch_session() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".to_string(),
            app_secret: "secret".to_string(),
        },
        require_mention: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };

    // A live watch observer session.
    let (watch_sid, _) = get_or_create_session(
        "mock",
        &store,
        &kernel,
        "oc_1",
        "oc_1",
        None,
        MappingKind::Watch,
    )
    .await
    .unwrap();

    let msg = ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_admin".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(format!("/bind {watch_sid}", watch_sid = watch_sid.0)),
        content: vec![ContentBlock::Text {
            text: "/bind".to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };
    // 一行制下观察者就是本群会话：在群内 /bind 它，先被 "Already bound"
    // 短路（它本来就绑定在这个群）。
    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        msg,
        &obs,
        &adapter,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(reply.contains("Already bound"), "{reply}");

    // 跨群重绑一个 watch 会话：仍然拒绝（投递抑制跟着 kind 走，重绑会
    // 破坏 skill-only 契约）。
    let cross = ChannelMessage {
        external_chat_id: "oc_2".to_string(),
        external_user_id: "ou_admin".to_string(),
        external_message_id: Some("m2".to_string()),
        is_mention: true,
        raw_text: Some(format!("/bind {watch_sid}", watch_sid = watch_sid.0)),
        content: vec![ContentBlock::Text {
            text: "/bind".to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };
    let reply = handle_incoming_message("mock", &config, &store, kernel, cross, &obs, &adapter)
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("watch observer session"), "{reply}");
    assert!(reply.contains("cannot be rebound"), "{reply}");
}

/// The chat override wins over the default; other chats and a cleared
/// override fall back to it. DMs default to off even when the channel
/// config is on — the override is the only way a DM threads.
#[tokio::test]
async fn rit_override_resolution() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let msg = |chat: &str, group: bool| ChannelMessage {
        external_chat_id: chat.to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: None,
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: group,
        create_time: None,
        doc_comment: None,
    };
    let mut config = ChannelConfig {
        name: "mock".to_string(),
        ..Default::default()
    };
    assert!(!config.reply_in_thread);
    assert!(!resolve_reply_in_thread(&store, &config, &msg("oc_1", true)).await);

    store.set_rit_override("mock", "oc_1", true).await.unwrap();
    assert!(resolve_reply_in_thread(&store, &config, &msg("oc_1", true)).await);
    // Other chats are unaffected.
    assert!(!resolve_reply_in_thread(&store, &config, &msg("oc_2", true)).await);

    store.clear_rit_override("mock", "oc_1").await.unwrap();
    assert!(!resolve_reply_in_thread(&store, &config, &msg("oc_1", true)).await);

    // Channel config on: groups follow it, DMs still default to off…
    config.reply_in_thread = true;
    assert!(resolve_reply_in_thread(&store, &config, &msg("oc_1", true)).await);
    assert!(!resolve_reply_in_thread(&store, &config, &msg("oc_dm", false)).await);
    // …until a per-chat override opts the DM in.
    store.set_rit_override("mock", "oc_dm", true).await.unwrap();
    assert!(resolve_reply_in_thread(&store, &config, &msg("oc_dm", false)).await);
}

/// `/threads` end to end: admin gate, chat scoping, query/reset texts,
/// DM refusal — and the override flips the session mapping mode.
#[tokio::test]
async fn threads_command_query_set_reset() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".to_string(),
            app_secret: "secret".to_string(),
        },
        require_mention: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |user: &str, text: &str, group: bool| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: group,
        create_time: Some(1000),
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // Non-admin mutation: denied, nothing persisted.
    let reply = handle(msg("ou_random", "/threads on", true)).await.unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Permission denied: not in admin_users.")
    );
    assert_eq!(store.get_rit_override("mock", "oc_1").await.unwrap(), None);

    // Admin sets the chat override on.
    let reply = handle(msg("ou_admin", "/threads on", true)).await.unwrap();
    let text = reply.unwrap();
    assert!(text.contains("`on`"), "ack: {text}");
    assert_eq!(
        store.get_rit_override("mock", "oc_1").await.unwrap(),
        Some(true)
    );
    // …and the mapping mode follows: a top-level group message now keys
    // by its own message id instead of the chat id.
    assert!(resolve_reply_in_thread(&store, &config, &msg("ou_admin", "/threads", true)).await);

    // Query reports the override and its source (sent via the adapter —
    // info replies return `None`).
    let reply = handle(msg("ou_random", "/threads", true)).await.unwrap();
    assert!(reply.is_none(), "info replies go through the adapter");
    let text = last_outgoing_text(&mock).await;
    assert!(text.contains("`on`"), "query: {text}");
    assert!(text.contains("chat override"), "source: {text}");

    // A thread message is refused — chat-only scope, same gate as
    // `/watch` (query and mutation alike); the override stays untouched.
    let mut thread_msg = msg("ou_random", "/threads", true);
    thread_msg.thread_id = Some("omt_1".to_string());
    let reply = handle(thread_msg).await.unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Reply-in-thread applies to the whole chat — use `/threads` at top level.")
    );
    let mut thread_mut = msg("ou_admin", "/threads off", true);
    thread_mut.thread_id = Some("omt_1".to_string());
    let reply = handle(thread_mut).await.unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Reply-in-thread applies to the whole chat — use `/threads` at top level.")
    );
    assert_eq!(
        store.get_rit_override("mock", "oc_1").await.unwrap(),
        Some(true),
        "thread-scope refusal writes nothing"
    );

    // Reset: back to the channel default.
    let reply = handle(msg("ou_admin", "/threads reset", true))
        .await
        .unwrap();
    let text = reply.unwrap();
    assert!(text.contains("following the default"), "reset ack: {text}");
    assert_eq!(store.get_rit_override("mock", "oc_1").await.unwrap(), None);
    assert!(!resolve_reply_in_thread(&store, &config, &msg("ou_admin", "/threads", true)).await);

    // DMs follow the same rules: the override persists and flips the
    // DM's routing too (default off, opt-in per chat).
    let reply = handle(msg("ou_random", "/threads on", false))
        .await
        .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Permission denied: not in admin_users.")
    );
    let reply = handle(msg("ou_admin", "/threads on", false)).await.unwrap();
    let text = reply.unwrap();
    assert!(text.contains("`on`"), "dm ack: {text}");
    assert_eq!(
        store.get_rit_override("mock", "oc_1").await.unwrap(),
        Some(true)
    );
    assert!(
        resolve_reply_in_thread(&store, &config, &msg("ou_admin", "hi", false)).await,
        "DM override on"
    );
}

/// `/mention` end to end: admin gate, container scoping, query/reset
/// texts, DM no-op — and the command never advances the history cursor.
#[tokio::test]
async fn mention_command_query_set_reset() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".to_string(),
            app_secret: "secret".to_string(),
        },
        require_mention: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |user: &str, text: &str, thread: Option<&str>, group: bool| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        image_keys: vec![],
        thread_id: thread.map(str::to_string),
        root_id: None,
        parent_id: None,
        is_group: group,
        create_time: Some(1000),
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // Non-admin mutation: denied, nothing persisted.
    let reply = handle(msg("ou_random", "/mention off", None, true))
        .await
        .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("Permission denied: not in admin_users.")
    );
    assert_eq!(
        store.get_mention_override("mock", "oc_1").await.unwrap(),
        None
    );

    // Admin sets the chat override off.
    let reply = handle(msg("ou_admin", "/mention off", None, true))
        .await
        .unwrap();
    let text = reply.unwrap();
    assert!(text.contains("`off`"), "ack: {text}");
    assert!(text.contains("chat"), "scope: {text}");
    assert_eq!(
        store.get_mention_override("mock", "oc_1").await.unwrap(),
        Some(false)
    );

    // Query reports the override and its source (sent via the adapter —
    // info replies return `None`).
    let reply = handle(msg("ou_random", "/mention", None, true))
        .await
        .unwrap();
    assert!(reply.is_none(), "info replies go through the adapter");
    let text = last_outgoing_text(&mock).await;
    assert!(text.contains("`off`"), "query: {text}");
    assert!(text.contains("chat override"), "source: {text}");

    // A thread message falls back to the chat override in the query…
    let reply = handle(msg("ou_random", "/mention", Some("omt_1"), true))
        .await
        .unwrap();
    assert!(reply.is_none());
    let text = last_outgoing_text(&mock).await;
    assert!(text.contains("chat override"), "thread fallback: {text}");

    // …but mutates its own thread container.
    let reply = handle(msg("ou_admin", "/mention on", Some("omt_1"), true))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("thread"));
    assert_eq!(
        store.get_mention_override("mock", "omt_1").await.unwrap(),
        Some(true)
    );

    // Reset the thread override: back to the chat override.
    let reply = handle(msg("ou_admin", "/mention reset", Some("omt_1"), true))
        .await
        .unwrap();
    let text = reply.unwrap();
    assert!(text.contains("chat override"), "reset ack: {text}");
    assert_eq!(
        store.get_mention_override("mock", "omt_1").await.unwrap(),
        None
    );

    // DMs need no override and persist nothing.
    let reply = handle(msg("ou_admin", "/mention off", None, false))
        .await
        .unwrap();
    assert!(reply.unwrap().contains("DM"));

    // The command is control-plane: no history-cursor advance.
    let (_pool2, store2) = create_test_pool().await;
    let store2: Arc<dyn ChannelStore> = store2;
    let mut cursor_msg = channel_message(None, true, true);
    cursor_msg.raw_text = Some("/mention off".to_string());
    cursor_msg.create_time = Some(1000);
    advance_history_cursor(&config, &store2, "mock", &cursor_msg).await;
    assert_eq!(
        store2.get_history_cursor("mock", "chat-1").await.unwrap(),
        None
    );
}

// ── Passive mid-run receipts (non-addressed messages) ───────────────

/// A mention-missed message in a running session's conversation counts
/// as a mid-run post, so the run's reply sinks below it.
#[tokio::test]
async fn passive_receipt_records_for_running_session() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let obs = ObsTracker::new();
    let config = feishu_gate_config();
    let sid = SessionId::new();
    store
        .save_mapping(
            &config.name,
            "chat-1",
            &sid,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;
    record_passive_receipt(&config.name, &config, &store, &obs, &msg, |_| true).await;

    assert!(obs.has_mid_run_posts(&sid));
}

/// Idle session: a non-addressed message is not a mid-run post.
#[tokio::test]
async fn passive_receipt_skips_idle_session() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let obs = ObsTracker::new();
    let config = feishu_gate_config();
    let sid = SessionId::new();
    store
        .save_mapping(
            &config.name,
            "chat-1",
            &sid,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;
    record_passive_receipt(&config.name, &config, &store, &obs, &msg, |_| false).await;

    assert!(!obs.has_mid_run_posts(&sid));
}

/// No session mapped for the message's conversation — nothing to record.
#[tokio::test]
async fn passive_receipt_skips_unmapped_conversation() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let obs = ObsTracker::new();
    let config = feishu_gate_config();
    let sid = SessionId::new();

    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;
    record_passive_receipt(&config.name, &config, &store, &obs, &msg, |_| true).await;

    assert!(!obs.has_mid_run_posts(&sid));
}

/// Commands are not conversation — skipped like addressed commands.
#[tokio::test]
async fn passive_receipt_skips_commands() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let obs = ObsTracker::new();
    let config = feishu_gate_config();
    let sid = SessionId::new();
    store
        .save_mapping(
            &config.name,
            "chat-1",
            &sid,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;
    msg.raw_text = Some("/stop".to_string());
    record_passive_receipt(&config.name, &config, &store, &obs, &msg, |_| true).await;

    assert!(!obs.has_mid_run_posts(&sid));
}

/// In-thread message (`reply_in_thread`): the receipt lands on the
/// thread's session via the root key.
#[tokio::test]
async fn passive_receipt_records_in_thread() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let obs = ObsTracker::new();
    let config = ChannelConfig {
        reply_in_thread: true,
        ..feishu_gate_config()
    };
    let sid = SessionId::new();
    store
        .save_mapping(
            &config.name,
            "root-1",
            &sid,
            "chat-1",
            Some("root-1"),
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let mut msg = channel_message(Some("t1"), true, true);
    msg.is_mention = false;
    msg.root_id = Some("root-1".to_string());
    record_passive_receipt(&config.name, &config, &store, &obs, &msg, |_| true).await;

    assert!(obs.has_mid_run_posts(&sid));
}

/// Session keyed by `thread_id` (seeded by a root-less event): a later
/// non-addressed message carrying `root_id` still matches via `thread_id`.
#[tokio::test]
async fn passive_receipt_falls_back_to_thread_id_when_root_id_present() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let obs = ObsTracker::new();
    let config = ChannelConfig {
        reply_in_thread: true,
        ..feishu_gate_config()
    };
    let sid = SessionId::new();
    store
        .save_mapping(
            &config.name,
            "t1",
            &sid,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let mut msg = channel_message(Some("t1"), true, true);
    msg.is_mention = false;
    msg.root_id = Some("root-9".to_string());
    record_passive_receipt(&config.name, &config, &store, &obs, &msg, |_| true).await;

    assert!(obs.has_mid_run_posts(&sid));
}

/// Observability off: no receipts at all.
#[tokio::test]
async fn passive_receipt_skips_when_observability_off() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let obs = ObsTracker::new();
    let config = ChannelConfig {
        observability: false,
        ..feishu_gate_config()
    };
    let sid = SessionId::new();
    store
        .save_mapping(
            &config.name,
            "chat-1",
            &sid,
            "chat-1",
            None,
            MappingKind::Normal,
        )
        .await
        .unwrap();

    let mut msg = channel_message(None, true, true);
    msg.is_mention = false;
    record_passive_receipt(&config.name, &config, &store, &obs, &msg, |_| true).await;

    assert!(!obs.has_mid_run_posts(&sid));
}

// ── Live Feishu E2E (manual) ─────────────────────────────────────────

/// Live-e2e env vars: feishu credentials plus a real thread —
/// `YOMI_E2E_ROOT` its root message, `YOMI_E2E_TRIGGER` an in-thread
/// @bot message replying to that root. `None` (with a skip note) when
/// unset.
///
/// ```sh
/// YOMI_E2E_FEISHU_APP_ID=… YOMI_E2E_FEISHU_APP_SECRET=… \
/// YOMI_E2E_THREAD=omt_… YOMI_E2E_ROOT=om_… YOMI_E2E_TRIGGER=om_… \
/// cargo test -p kernel e2e_feishu -- --ignored --nocapture
/// ```
#[cfg(feature = "feishu")]
fn e2e_vars() -> Option<[String; 5]> {
    let keys = [
        "YOMI_E2E_FEISHU_APP_ID",
        "YOMI_E2E_FEISHU_APP_SECRET",
        "YOMI_E2E_THREAD",
        "YOMI_E2E_ROOT",
        "YOMI_E2E_TRIGGER",
    ];
    if keys.iter().any(|k| std::env::var(k).is_err()) {
        eprintln!("YOMI_E2E_* env vars not set; skipping live e2e");
        return None;
    }
    let v: Vec<String> = keys.iter().map(|k| std::env::var(k).unwrap()).collect();
    Some(v.try_into().expect("5 env vars"))
}

/// Run `context_prefix` for a fresh-session, in-thread trigger replying
/// to the root, against the real Feishu adapter.
#[cfg(feature = "feishu")]
async fn e2e_setup(
    app_id: String,
    app_secret: String,
    thread_id: String,
    root_id: String,
    trigger_id: String,
) -> (Arc<dyn PlatformAdapter>, Vec<ContentBlock>) {
    let adapter: Arc<dyn PlatformAdapter> = Arc::new(crate::channels::feishu::FeishuAdapter::new(
        app_id, app_secret,
    ));
    let mut msg = group_msg(Some(thread_id));
    msg.root_id = Some(root_id.clone());
    msg.parent_id = Some(root_id);
    msg.external_message_id = Some(trigger_id);

    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let config = ChannelConfig {
        reply_in_thread: true,
        ..ChannelConfig::default()
    };
    let blocks = context_prefix(
        &adapter,
        &config,
        &store,
        "feishu",
        &msg,
        false,
        std::path::Path::new("test-files-root"),
    )
    .await;
    (adapter, blocks)
}

/// End-to-end against the real Feishu API: a trigger inside a
/// human-created thread must deliver the thread root — via the quoted
/// block on a fresh session, image included — exactly once. Point the
/// env vars at a thread whose root is an image message (exercises the
/// download path too).
#[cfg(feature = "feishu")]
#[tokio::test]
#[ignore = "hits the real Feishu API; env-var driven, run manually"]
async fn e2e_feishu_fresh_thread_root_delivered_once() {
    let Some([app_id, app_secret, thread_id, root_id, trigger_id]) = e2e_vars() else {
        return;
    };
    let (adapter, blocks) = e2e_setup(
        app_id,
        app_secret,
        thread_id.clone(),
        root_id.clone(),
        trigger_id,
    )
    .await;

    // Platform behavior the fix relies on: the thread container listing
    // includes the root message.
    let items = adapter
        .fetch_history(
            &crate::channels::HistoryContainer::Thread(thread_id),
            None,
            20,
        )
        .await
        .expect("fetch history");
    assert!(
        items.iter().any(|m| m.message_id == root_id),
        "thread listing must include the root"
    );

    // Delivered exactly once: as the quoted message (fresh thread), with
    // the root's image; the history block stays empty here (the only
    // other thread messages are the trigger and our own card).
    let text = blocks_text(&blocks);
    assert!(text.contains("<quoted_message>"), "root quoted: {text}");
    let images = blocks
        .iter()
        .filter(|b| matches!(b, ContentBlock::ImageUrl { .. }))
        .count();
    assert_eq!(images, 1, "root image downloaded exactly once: {blocks:?}");
}

/// Same, against a thread whose root is itself a quote-reply: the whole
/// quote chain must arrive — the ancestor (an image message, exercising
/// the download path) first, then the root's text. Point the env vars
/// at such a thread (root = a text quote-reply of an image message).
#[cfg(feature = "feishu")]
#[tokio::test]
#[ignore = "hits the real Feishu API; env-var driven, run manually"]
async fn e2e_feishu_quoted_root_chain() {
    let Some([app_id, app_secret, thread_id, root_id, trigger_id]) = e2e_vars() else {
        return;
    };
    let (adapter, blocks) =
        e2e_setup(app_id, app_secret, thread_id, root_id.clone(), trigger_id).await;
    let text = blocks_text(&blocks);
    assert!(text.contains("<quoted_message>"), "root quoted: {text}");
    // The chain's two links, oldest first: the ancestor (an image) then
    // the root's own text (derived live, not hardcoded).
    let root_text = adapter
        .fetch_message(&root_id)
        .await
        .expect("fetch root")
        .expect("root exists")
        .text;
    let snippet: String = root_text.trim().chars().take(8).collect();
    let ancestor = text.find("[image]").expect("ancestor line: {text}");
    let root_pos = text.find(&snippet).expect("root line: {text}");
    assert!(ancestor < root_pos, "chronological: {text}");
    let images = blocks
        .iter()
        .filter(|b| matches!(b, ContentBlock::ImageUrl { .. }))
        .count();
    assert_eq!(images, 1, "ancestor image downloaded once: {blocks:?}");
}

// ── /subscribe & /unsubscribe ─────────────────────────────────────

#[test]
fn test_parse_subscribe_commands() {
    assert!(matches!(
        parse_channel_command(Some("/subscribe")),
        ChannelCommand::Subscribe {
            recursive: false,
            target_chat_id: None
        }
    ));
    assert!(matches!(
        parse_channel_command(Some("/subscribe -r")),
        ChannelCommand::Subscribe {
            recursive: true,
            target_chat_id: None
        }
    ));
    assert!(matches!(
        parse_channel_command(Some("/subscribe --recursive")),
        ChannelCommand::Subscribe {
            recursive: true,
            target_chat_id: None
        }
    ));
    assert!(matches!(
        parse_channel_command(Some("/subscribe oc_abc -r")),
        ChannelCommand::Subscribe {
            recursive: true,
            target_chat_id: Some(ref t)
        } if t == "oc_abc"
    ));
    assert!(matches!(
        parse_channel_command(Some("/subscribe@yomi_bot oc_abc")),
        ChannelCommand::Subscribe {
            recursive: false,
            target_chat_id: Some(ref t)
        } if t == "oc_abc"
    ));
    assert!(matches!(
        parse_channel_command(Some("/subscribe foo")),
        ChannelCommand::InvalidSubscribeCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/subscribe oc_a oc_b")),
        ChannelCommand::InvalidSubscribeCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/unsubscribe")),
        ChannelCommand::Unsubscribe
    ));
    assert!(matches!(
        parse_channel_command(Some("/unsubscribe now")),
        ChannelCommand::InvalidSubscribeCommand
    ));
    // Prefix lookalikes report as unknown commands.
    assert!(matches!(
        parse_channel_command(Some("/subscribed")),
        ChannelCommand::Unknown(_)
    ));
    assert!(HELP_TEXT.contains("/subscribe"));
    assert!(HELP_TEXT.contains("/unsubscribe"));
}

/// `/subscribe` scope resolution: chat level binds the chat id (never the
/// per-message RIT key), in-thread binds the thread's mapping key;
/// recursion is chat-level only. `/unsubscribe` removes by scope+user.
#[tokio::test]
async fn test_subscribe_command_scopes() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "feishu".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "a".into(),
            app_secret: "s".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let msg = |raw: &str, thread: Option<(&str, &str)>| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_a".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: thread.map(|(t, _)| t.to_string()),
        root_id: thread.map(|(_, r)| r.to_string()),
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };

    // Chat level: binds the chat id; recursive recorded.
    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("/subscribe -r", None),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        reply
            .as_deref()
            .unwrap()
            .contains("including all its threads"),
        "{reply:?}"
    );
    let subs = store
        .list_matching_run_subscriptions("feishu", "oc_1", "oc_1")
        .await
        .unwrap();
    assert_eq!(subs.len(), 1);
    assert!(subs[0].recursive);
    assert_eq!(subs[0].scope_key, "oc_1");

    // In-thread: recursion refused; plain subscribe binds the thread key.
    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("/subscribe -r", Some(("omt_1", "om_root"))),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        reply
            .as_deref()
            .unwrap()
            .contains("only meaningful at chat level"),
        "{reply:?}"
    );
    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("/subscribe", Some(("omt_1", "om_root"))),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        reply.as_deref().unwrap().contains("this thread"),
        "{reply:?}"
    );
    // The thread run matches the thread sub AND the recursive chat sub.
    let subs = store
        .list_matching_run_subscriptions("feishu", "omt_1", "oc_1")
        .await
        .unwrap();
    assert_eq!(subs.len(), 2);
    let thread_sub = subs
        .iter()
        .find(|s| s.scope_key == "omt_1")
        .expect("thread subscription present");
    assert!(!thread_sub.recursive);

    // A target chat is persisted.
    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("/subscribe oc_2", None),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(reply.as_deref().unwrap().contains("oc_2"), "{reply:?}");
    let subs = store
        .list_matching_run_subscriptions("feishu", "oc_1", "oc_1")
        .await
        .unwrap();
    assert_eq!(subs[0].target_chat_id.as_deref(), Some("oc_2"));

    // Unsubscribe removes by scope+user.
    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("/unsubscribe", None),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply.as_deref(), Some("✅ Unsubscribed."));
    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("/unsubscribe", None),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert_eq!(reply.as_deref(), Some("You have no subscription here."));
}

/// Non-Feishu platforms refuse subscriptions (no message links / DMs).
#[tokio::test]
async fn test_subscribe_refused_on_telegram() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "tg".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram { token: "t".into() },
        require_mention: false,
        ..Default::default()
    };
    let msg = ChannelMessage {
        external_chat_id: "chat1".to_string(),
        external_user_id: "u1".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some("/subscribe".to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    };
    let reply = handle_incoming_message("tg", &config, &store, kernel, msg, &obs, &adapter)
        .await
        .unwrap();
    assert_eq!(
        reply.as_deref(),
        Some("This platform does not support subscriptions yet.")
    );
}

/// In `reply_in_thread` group chats a non-recursive chat subscription can
/// never match a run (every trigger opens a new thread) — the ack says so.
#[tokio::test]
async fn test_subscribe_ack_warns_in_rit_groups() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "feishu".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "a".into(),
            app_secret: "s".into(),
        },
        require_mention: false,
        reply_in_thread: true,
        ..Default::default()
    };
    let msg = |raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_a".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };

    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        Arc::clone(&kernel),
        msg("/subscribe"),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        reply.as_deref().unwrap().contains("does NOT cover"),
        "{reply:?}"
    );

    // Recursive gets no warning — it covers everything.
    let reply = handle_incoming_message(
        "feishu",
        &config,
        &store,
        kernel,
        msg("/subscribe -r"),
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(
        !reply.as_deref().unwrap().contains("does NOT cover"),
        "{reply:?}"
    );
}

/// Adapter capturing subscription notifications (DMs and chat cards).
#[derive(Default)]
struct NotifyMockAdapter {
    dms: tokio::sync::Mutex<Vec<(String, String)>>,
    cards: tokio::sync::Mutex<Vec<(String, String)>>,
    /// Returned by `fetch_message` (the thread root / trigger message).
    message: tokio::sync::Mutex<Option<HistoryMessage>>,
    /// Message ids `fetch_message` was called with, in order.
    fetch_calls: tokio::sync::Mutex<Vec<String>>,
    fetch_fail: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl PlatformAdapter for NotifyMockAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true // mock：不依赖真实网络，构造即就绪
    }

    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn send_message(
        &self,
        _external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        Ok(None)
    }

    async fn send_card(
        &self,
        external_chat_id: &str,
        card_json: &str,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.cards
            .lock()
            .await
            .push((external_chat_id.to_string(), card_json.to_string()));
        Ok(Some("card1".to_string()))
    }

    async fn send_direct_card(
        &self,
        user_id: &str,
        card_json: &str,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.dms
            .lock()
            .await
            .push((user_id.to_string(), card_json.to_string()));
        Ok(Some("dm1".to_string()))
    }

    async fn message_link(&self, _chat_id: &str, message_id: &str) -> Option<String> {
        Some(format!("link://{message_id}"))
    }

    async fn fetch_chat_name(&self, _chat_id: &str) -> Option<String> {
        Some("测试群".to_string())
    }

    async fn fetch_message(
        &self,
        message_id: &str,
    ) -> std::result::Result<Option<HistoryMessage>, crate::channels::ChannelError> {
        self.fetch_calls.lock().await.push(message_id.to_string());
        if self.fetch_fail.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(crate::channels::ChannelError::Platform(
                "mock fetch failure".into(),
            ));
        }
        Ok(self.message.lock().await.clone())
    }
}

/// Run-completion notification: DMs per subscriber (deduplicated across
/// overlapping subscriptions), one mentioned card per target chat; exact +
/// recursive matching; nothing without a reply id.
#[tokio::test]
async fn test_notify_run_subscribers() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    store
        .save_run_subscription("feishu", "omt_1", "oc_1", false, "ou_dm", None)
        .await
        .unwrap();
    store
        .save_run_subscription("feishu", "oc_1", "oc_1", true, "ou_rec", None)
        .await
        .unwrap();
    store
        .save_run_subscription("feishu", "omt_1", "oc_1", false, "ou_grp", Some("oc_2"))
        .await
        .unwrap();
    // Overlapping subscriptions (exact thread + recursive chat) for one
    // user — must still produce a single DM.
    store
        .save_run_subscription("feishu", "omt_1", "oc_1", false, "ou_dup", None)
        .await
        .unwrap();
    store
        .save_run_subscription("feishu", "oc_1", "oc_1", true, "ou_dup", None)
        .await
        .unwrap();

    let mock = Arc::new(NotifyMockAdapter::default());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let routing = SessionRouting {
        channel_name: "feishu".to_string(),
        external_chat_id: "oc_1".to_string(),
        reply_msg_id: None,
        mapping_key: "omt_1".to_string(),
        doc_comment: None,
        kind: MappingKind::Normal,
    };

    // No delivered reply → nothing to link to, no notification.
    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        None,
        RunEndStatus::Completed,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    assert!(mock.dms.lock().await.is_empty());
    assert!(mock.cards.lock().await.is_empty());

    // Cancelled runs are never notified (the initiator stopped it).
    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_reply"),
        RunEndStatus::Cancelled,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    assert!(mock.dms.lock().await.is_empty());
    assert!(mock.cards.lock().await.is_empty());

    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_reply"),
        RunEndStatus::Completed,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    let dms = mock.dms.lock().await;
    let mut dm_users: Vec<_> = dms.iter().map(|(u, _)| u.as_str()).collect();
    dm_users.sort_unstable();
    assert_eq!(dm_users, ["ou_dm", "ou_dup", "ou_rec"]);
    let dm_card = &dms[0].1;
    assert!(dm_card.contains("link://om_reply"), "{dm_card}");
    assert!(dm_card.contains("finished"), "{dm_card}");
    assert!(dm_card.contains("测试群"), "{dm_card}");
    assert!(dm_card.contains("card_link"), "{dm_card}");
    drop(dms);
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, "oc_2");
    assert!(cards[0].1.contains("<at id=ou_grp></at>"), "{}", cards[0].1);
    drop(cards);

    // Failed runs say so.
    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_x"),
        RunEndStatus::Failed,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    let dms = mock.dms.lock().await;
    let failed_card = &dms.last().unwrap().1;
    assert!(failed_card.contains("failed"), "{failed_card}");
    assert!(failed_card.contains("🙀"), "{failed_card}");
}

fn notify_trigger_message() -> HistoryMessage {
    HistoryMessage {
        sender_name: None,
        message_id: "omt_1".into(),
        create_time: 1,
        sender_id: "ou_author".into(),
        text: "@_user_1 帮我看下\n这个 run   怎么样".into(),
        image_keys: vec![],
        parent_id: None,
    }
}

async fn notify_quote_setup() -> (
    Arc<dyn ChannelStore>,
    Arc<NotifyMockAdapter>,
    SessionRouting,
) {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    store
        .save_run_subscription("feishu", "omt_1", "oc_1", false, "ou_dm", None)
        .await
        .unwrap();
    let mock = Arc::new(NotifyMockAdapter::default());
    let routing = SessionRouting {
        channel_name: "feishu".to_string(),
        external_chat_id: "oc_1".to_string(),
        reply_msg_id: None,
        mapping_key: "omt_1".to_string(),
        doc_comment: None,
        kind: MappingKind::Normal,
    };
    (store, mock, routing)
}

/// The notify card quotes the thread root/trigger message, attributed
/// when the author's name resolved on fetch; mentions stripped,
/// whitespace flat. The name is user-controlled — forgery chars are
/// sanitized before it lands in card markdown.
#[tokio::test]
async fn notify_card_quotes_trigger_message_with_author() {
    let (store, _unused, routing) = notify_quote_setup().await;
    let mock = Arc::new(NotifyMockAdapter::default());
    let mut msg = notify_trigger_message();
    msg.sender_name = Some("李]\n[华儒".to_string());
    *mock.message.lock().await = Some(msg);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_r"),
        RunEndStatus::Completed,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    let dms = mock.dms.lock().await;
    let card = &dms[0].1;
    assert!(
        card.contains("> 李 华儒：帮我看下 这个 run 怎么样"),
        "sanitized author: {card}"
    );
    assert!(!card.contains("李]"), "unsanitized name: {card}");
    assert!(!card.contains("@_user_1"), "{card}");
}

/// Without contact permission the quote line carries no author prefix.
#[tokio::test]
async fn notify_card_quote_omits_author_when_name_unresolved() {
    let (store, mock, routing) = notify_quote_setup().await;
    *mock.message.lock().await = Some(notify_trigger_message());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_r"),
        RunEndStatus::Completed,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    let dms = mock.dms.lock().await;
    let card = &dms[0].1;
    assert!(card.contains("> 帮我看下 这个 run 怎么样"), "{card}");
    assert!(!card.contains("：帮我看下"), "{card}");
}

/// Trigger fetch failing (and no session title available — dead kernel
/// weak ref) degrades to the one-line card, notification still sent.
#[tokio::test]
async fn notify_card_without_quote_when_context_unavailable() {
    let (store, mock, routing) = notify_quote_setup().await;
    mock.fetch_fail
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();

    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_r"),
        RunEndStatus::Completed,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    let dms = mock.dms.lock().await;
    assert_eq!(dms.len(), 1);
    assert!(!dms[0].1.contains("> "), "no quote line: {}", dms[0].1);
}

/// Chat-level sessions key their mapping on the chat id — not fetchable
/// as a message, so no quote (the title fallback needs a live kernel).
#[tokio::test]
async fn notify_card_chat_level_session_skips_message_fetch() {
    let (store, mock, mut routing) = notify_quote_setup().await;
    // Chat-level subscription matching the chat-level routing below.
    store
        .save_run_subscription("feishu", "oc_1", "oc_1", false, "ou_chat", None)
        .await
        .unwrap();
    *mock.message.lock().await = Some(notify_trigger_message());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    routing.mapping_key = "oc_1".to_string();

    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_r"),
        RunEndStatus::Completed,
        &SessionId::new(),
        &std::sync::Weak::new(),
        &ObsTracker::new(),
    )
    .await;
    let dms = mock.dms.lock().await;
    assert!(!dms[0].1.contains("> "), "no quote line: {}", dms[0].1);
}

/// The quote prefers the session's latest user message — the very
/// message the settle ✅ lands on — over the thread root.
#[tokio::test]
async fn notify_card_quotes_reaction_target_over_root() {
    let (store, mock, routing) = notify_quote_setup().await;
    *mock.message.lock().await = Some(notify_trigger_message());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = ObsTracker::new();
    let sid = SessionId::new();
    obs.record_user_msg(&sid, "om_exact".to_string());

    notify_run_subscribers(
        &store,
        &adapter,
        &routing,
        Some("om_r"),
        RunEndStatus::Completed,
        &sid,
        &std::sync::Weak::new(),
        &obs,
    )
    .await;
    assert_eq!(
        mock.fetch_calls.lock().await.as_slice(),
        ["om_exact"],
        "fetched the reaction target, not the root omt_1"
    );
    let dms = mock.dms.lock().await;
    assert!(
        dms[0].1.contains("> 帮我看下 这个 run 怎么样"),
        "{}",
        dms[0].1
    );
}

#[test]
fn notify_quote_snippet_normalizes_and_caps() {
    // Leading mentions stripped, whitespace flattened.
    assert_eq!(
        notify_quote_snippet("  @_user_1 @_user_22 你好\n 世界 "),
        "你好 世界"
    );
    // Capped at 50 content chars plus an ellipsis.
    let long = "字".repeat(60);
    let out = notify_quote_snippet(&long);
    assert_eq!(out.chars().count(), 51);
    assert!(out.ends_with('…'));
    // Non-message text passes through; empty stays empty.
    assert_eq!(notify_quote_snippet("[图片]"), "[图片]");
    assert_eq!(notify_quote_snippet("  "), "");
}

#[test]
fn sessions_command_parse() {
    assert!(matches!(
        parse_channel_command(Some("/sessions")),
        ChannelCommand::Sessions(0)
    ));
    assert!(matches!(
        parse_channel_command(Some("/sessions 20")),
        ChannelCommand::Sessions(20)
    ));
    assert!(matches!(
        parse_channel_command(Some("/sessions x")),
        ChannelCommand::InvalidSessionsCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/sessions 1 2")),
        ChannelCommand::InvalidSessionsCommand
    ));
    assert!(HELP_TEXT.contains("/sessions"));
}

/// `/sessions` (admin): lists the channel's recent sessions with jump
/// links, pages via offset; non-admins are refused.
#[tokio::test]
async fn sessions_command_lists_recent_with_links_and_pages() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let base = |msg_id: &str, user: &str, raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // Two sessions: a chat-level one and a `/thread` one (titled).
    assert_eq!(handle(base("m1", "ou_1", "你好")).await.unwrap(), None);
    assert_eq!(
        handle(base("m2", "ou_1", "/thread 话题讨论"))
            .await
            .unwrap(),
        None
    );
    let sid = store
        .find_mapping("mock", "m2")
        .await
        .unwrap()
        .expect("thread session");
    assert_eq!(wait_for_title(&kernel, &sid).await, "话题讨论");

    // Admin: both sessions listed, newest page header, jump links.
    let reply = handle(base("m3", "ou_admin", "/sessions"))
        .await
        .unwrap()
        .expect("a list reply");
    assert!(reply.contains("Recent sessions (1–2)"), "{reply}");
    assert!(reply.contains("话题讨论"), "{reply}");
    assert!(reply.contains("link://thread/"), "{reply}");
    assert!(!reply.contains("💤"), "{reply}");

    // Offset pages: one entry on page 2, then exhaustion.
    let reply = handle(base("m4", "ou_admin", "/sessions 1"))
        .await
        .unwrap()
        .expect("page 2");
    assert!(reply.contains("(2–2)"), "{reply}");
    assert!(!reply.contains("Next page"), "{reply}");
    let reply = handle(base("m5", "ou_admin", "/sessions 9"))
        .await
        .unwrap()
        .expect("beyond the end");
    assert!(reply.contains("No more sessions"), "{reply}");

    // Non-admin is refused.
    let reply = handle(base("m6", "ou_1", "/sessions"))
        .await
        .unwrap()
        .expect("refusal");
    assert!(reply.contains("admin_users"), "{reply}");
}

/// `/sessions` on card-capable platforms: a fancy card (header, column
/// rows, links), no text reply.
#[tokio::test]
async fn sessions_command_card_rendering() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let mock = Arc::new(MockAdapter::new("mock"));
    mock.status_card_ok
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let base = |msg_id: &str, user: &str, raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    assert_eq!(
        handle(base("m1", "ou_1", "/thread 话题讨论"))
            .await
            .unwrap(),
        None
    );
    let sid = store
        .find_mapping("mock", "m1")
        .await
        .unwrap()
        .expect("session created");
    assert_eq!(wait_for_title(&kernel, &sid).await, "话题讨论");

    let reply = handle(base("m2", "ou_admin", "/sessions")).await.unwrap();
    assert_eq!(reply, None, "card path sends no text reply");

    let cards = mock.cards.lock().await;
    let (chat, card, anchor) = cards.last().expect("a card was sent");
    assert_eq!(chat, "oc_1");
    assert_eq!(anchor, &None, "rit=off: unanchored, same as the text path");
    assert!(
        card.contains("📋 Recent sessions (1–1) · this channel"),
        "{card}"
    );
    assert!(card.contains("🧵"), "{card}");
    assert!(card.contains("[**话题讨论**](link://thread/"), "{card}");
}

/// `/sessions` recency dividers: rows group under 6h ago / 1d ago /
/// 1w ago labels (card + text alike); the current bucket gets no label.
#[test]
fn sessions_render_groups_by_time_bucket() {
    let entry = |marker: &'static str, title: &str, bucket: usize| SessionEntry {
        marker,
        title: title.to_string(),
        bucket,
        link: Some("link://x".to_string()),
    };
    let entries = vec![
        entry("⚡", "a", 0),
        entry("🧵", "b", 1),
        entry("🧵", "c", 2),
        entry("💬", "d", 3),
    ];

    let card = sessions_card(0, &entries, true);
    for label in ["6h ago", "1d ago", "1w ago", "Next ▶"] {
        assert!(card.contains(label), "{label} in {card}");
    }
    // Next-page rides a small bordered callback button, not a text hint.
    assert!(
        card.contains(r#"{"action":"pg_sessions","offset":10}"#),
        "pg button in {card}"
    );
    let text = sessions_text(0, &entries, true);
    for label in ["── 6h ago ──", "── 1d ago ──", "── 1w ago ──"] {
        assert!(text.contains(label), "{label} in {text}");
    }

    // All-fresh page: no divider labels anywhere.
    let fresh = sessions_card(0, &[entry("⚡", "a", 0), entry("🧵", "b", 0)], false);
    for label in ["6h ago", "1d ago", "1w ago"] {
        assert!(!fresh.contains(label), "{label} unexpected in {fresh}");
    }
}

/// Bucket boundaries: <6h → 0, <24h → 1, <7d → 2, older → 3.
#[test]
fn session_time_bucket_boundaries() {
    let now = chrono::Utc::now();
    let at = |secs_ago: i64| now - chrono::Duration::seconds(secs_ago);
    assert_eq!(session_time_bucket(at(0), now), 0);
    assert_eq!(session_time_bucket(at(6 * 3600 - 1), now), 0);
    assert_eq!(session_time_bucket(at(6 * 3600), now), 1);
    assert_eq!(session_time_bucket(at(24 * 3600 - 1), now), 1);
    assert_eq!(session_time_bucket(at(24 * 3600), now), 2);
    assert_eq!(session_time_bucket(at(7 * 24 * 3600 - 1), now), 2);
    assert_eq!(session_time_bucket(at(7 * 24 * 3600), now), 3);
}

/// Title sanitization for `/sessions`: `lark_md` metacharacters are
/// full-width'd (a crafted title must not break the card markup or
/// inject a foreign link), empties fall back, 30-char cap applies.
#[test]
fn sanitize_session_title_neutralizes_markup() {
    // The review's injection example: no clickable remnants.
    assert_eq!(
        sanitize_session_title("x](https://evil.com/#)[y"),
        "x］（https://evil.com/#）［y"
    );
    assert_eq!(
        sanitize_session_title("**bold** `code` ~~strike~~"),
        "＊＊bold＊＊ ｀code｀ ～～strike～～"
    );
    assert_eq!(sanitize_session_title("<a href>"), "＜a href＞");
    assert_eq!(sanitize_session_title("   "), "(untitled)");

    let long = "长".repeat(40);
    let out = sanitize_session_title(&long);
    assert_eq!(out.chars().count(), 31);
    assert!(out.ends_with('…'));
}

/// User activity touches the session: an incoming trigger refreshes
/// `updated_at`, so session lists order by real recency.
#[tokio::test]
async fn trigger_touches_session_recency() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    // The conductor loop consumes the input bus (and touches the session
    // per dispatched input) — it only runs after `start`.
    kernel.start();

    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention: false,
        ..Default::default()
    };
    let base = |msg_id: &str, raw: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_1".to_string(),
        external_message_id: Some(msg_id.to_string()),
        is_mention: true,
        raw_text: Some(raw.to_string()),
        content: vec![ContentBlock::Text {
            text: raw.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: None,
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    assert_eq!(handle(base("m1", "你好")).await.unwrap(), None);
    let sid = store
        .find_mapping("mock", "oc_1")
        .await
        .unwrap()
        .expect("session created");
    let t0 = kernel.get_session(&sid).await.unwrap().updated_at;

    // A second trigger (crossing a second boundary) must refresh
    // updated_at. The touch lands in the conductor's spawned task, so
    // poll briefly instead of reading immediately.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(handle(base("m2", "在吗")).await.unwrap(), None);
    let mut t1 = t0;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        t1 = kernel.get_session(&sid).await.unwrap().updated_at;
        if t1 != t0 {
            break;
        }
    }
    assert!(t1 > t0, "updated_at not refreshed: {t0} -> {t1}");
    kernel.stop().await;
}

#[tokio::test]
async fn deliver_reply_with_mention_flushes_new_message_without_mid_run_posts() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    // 无 mid-run posts，但回复含 <@USER_ID> —— 必须沉底发新消息才会通知。
    // 注：追加的 mention 段是最后且最长的一段，新正文规则下单独成 body。

    let mut buf = run_buffer();
    buf.record_model_end("cc <@ou_abc> 看一下");
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(buf.into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    // 状态卡冻结为一行终态凭据（无 morph）……
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1, "frozen in place, no morph");
    assert!(patches[0].1.contains("✅ **Done**"));
    assert!(
        !patches[0].1.contains("cc <@"),
        "status card must not morph into the reply"
    );
    drop(patches);
    // ……回复全文沉底发新消息，<@id> 重写为 <at id=>
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 2, "materialize + reply card");
    assert!(cards[1].1.contains("cc <at id=ou_abc></at> 看一下"));
}

#[tokio::test]
async fn deliver_reply_with_mention_in_older_body_text_flushes_new_message() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    // mention 只在较早的那段 body 文本里 —— 最新文本没有 mention 也
    // 必须沉底发新消息，否则这个 @ 永远不会 ping。

    let mut buf = run_buffer();
    buf.record_model_end("cc <@ou_abc> 先看这个");
    buf.record_model_end("最终结论");
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(buf.into_reply()),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1, "frozen in place, no morph");
    drop(patches);
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 2, "materialize + reply card");
    assert!(cards[1].1.contains("cc <at id=ou_abc></at> 先看这个"));
    assert!(cards[1].1.contains("最终结论"));
}

#[tokio::test]
async fn deliver_reply_with_mention_in_unpromoted_trace_text_flushes_new_message() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    // mention 段比末段短：正文选择规则只提升最长早段，这一段留在
    // 过程面板里。卡片 PATCH 不通知，扫描必须覆盖全部文本，
    // 否则这个 @ 永远不会 ping。

    let mut buf = reply::RunReplyBuffer::new();
    buf.record_model_end("cc <@ou_abc>");
    buf.record_tool_start("t1", "shell", Some(r#"{"command":"cargo test"}"#));
    buf.record_tool_end("t1", 2000, false);
    buf.record_model_end("最终结论：这段正文 deliberately 写得比 mention 段长很多");
    let reply = buf.into_reply();
    assert_eq!(
        reply.body_texts().len(),
        1,
        "mention text stays in the trace"
    );
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(reply),
        true,
        true,
        true,
        &sid,
        SettleKind::Stopped(&completed()),
        None,
        &std::sync::Weak::new(),
    )
    .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1, "frozen in place, no morph");
    drop(patches);
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 2, "materialize + reply card");
    assert!(cards[1].1.contains("最终结论"));
    // mention 段随过程面板上卡（面板 narration 也做 <at> 重写）。
    assert!(cards[1].1.contains("<at id=ou_abc></at>"));
}

// ── /mailbox ─────────────────────────────────────────────────────────

/// `/mailbox` 全链路：admin 门槛、无会话提示、pending 卡片（按钮值）、
/// retract/clear、按钮回调原地刷新、空队列文本。黑洞 listener 占住
/// agent，保证 pending 不被抢先消费（确定性）。
#[tokio::test]
async fn mailbox_command_show_retract_clear_and_card_actions() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".into(),
            app_secret: "secret".into(),
        },
        require_mention: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |user: &str, text: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: user.to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // 非 admin：拒绝。
    let reply = handle(msg("ou_random", "/mailbox")).await.unwrap();
    assert!(reply.as_deref().unwrap().contains("Permission denied"));

    // 无会话：提示。
    let reply = handle(msg("ou_admin", "/mailbox")).await.unwrap();
    assert!(reply.unwrap().contains("No session yet"));

    // 建会话并占住 agent（首个模型请求挂起）。
    let (sid, _) = get_or_create_session(
        "mock",
        &store,
        &kernel,
        "oc_1",
        "oc_1",
        None,
        MappingKind::Normal,
    )
    .await
    .unwrap();
    let text = |t: &str| {
        vec![ContentBlock::Text {
            text: t.to_string(),
        }]
    };
    kernel.send_message(&sid, text("blocker")).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let phase = kernel.get_session(&sid).await.unwrap().phase;
        if phase == "streaming" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "agent not blocked");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // 入队：queue 两条 + steer 一条。
    kernel.send_message(&sid, text("task A")).await.unwrap();
    kernel.send_message(&sid, text("task B")).await.unwrap();
    kernel.send_steer(&sid, text("note C")).await;
    loop {
        let snap = kernel.mailbox_snapshot(&sid).await;
        if snap.queue.len() == 2 && snap.steer.len() == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "items never landed");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // /mailbox → Pending (3) 卡片，含预览与 mb_ 按钮值。
    let reply = handle(msg("ou_admin", "/mailbox")).await.unwrap();
    assert!(reply.is_none(), "card path returns None");
    let card = {
        let cards = mock.cards.lock().await;
        let Some((_, card)) = cards.last() else {
            panic!("no card sent")
        };
        card.clone()
    };
    assert!(card.contains("⏳ Pending (3) · this session"), "{card}");
    assert!(card.contains("task A") && card.contains("note C"), "{card}");
    assert!(
        card.contains("mb_retract") && card.contains("mb_clear"),
        "{card}"
    );

    // 按钮回调 mb_retract：删除并原地刷新（update_card）。
    let item_id = kernel.mailbox_snapshot(&sid).await.queue[0].id.clone();
    crate::channels::mailbox::handle_card_action(
        "mock",
        &config,
        &kernel,
        &adapter,
        crate::channels::CardAction { event_id: None,
            operator_open_id: "ou_admin".to_string(),
            operator_union_id: None,
            chat_id: Some("oc_1".to_string()),
            message_id: Some("om_card".to_string()),
            token: None,
            value: serde_json::json!({"action": "mb_retract", "sid": sid.0, "item": item_id.as_str()}),
            inputs: None,
        },
    )
    .await;
    {
        let snap = kernel.mailbox_snapshot(&sid).await;
        assert!(snap.queue.iter().all(|i| i.id != item_id), "button retract");
        let patches = mock.patches.lock().await;
        assert!(
            patches
                .iter()
                .any(|(mid, card)| mid == "om_card" && card.contains("Pending (2) · this session")),
            "in-place card refresh: {patches:?}"
        );
    }

    // 🔄 刷新按钮：无变更也原地刷新一次（PATCH 到按钮所在卡片）。
    crate::channels::mailbox::handle_card_action(
        "mock",
        &config,
        &kernel,
        &adapter,
        crate::channels::CardAction {
            event_id: None,
            operator_open_id: "ou_admin".to_string(),
            operator_union_id: None,
            chat_id: Some("oc_1".to_string()),
            message_id: Some("om_card".to_string()),
            token: None,
            value: serde_json::json!({"action": "mb_refresh", "sid": sid.0}),
            inputs: None,
        },
    )
    .await;
    {
        let patches = mock.patches.lock().await;
        assert!(
            patches.iter().filter(|(mid, _)| mid == "om_card").count() >= 2,
            "refresh button re-patches the card: {patches:?}"
        );
    }

    // /mailbox retract 1 → 撤掉剩下的 queue 条目（此时 merged=[note C, task B]，#1=note C）。
    let reply = handle(msg("ou_admin", "/mailbox retract 1")).await.unwrap();
    let text = reply.unwrap();
    assert!(text.contains("Retracted #1"), "{text}");
    let snap = kernel.mailbox_snapshot(&sid).await;
    assert!(snap.steer.is_empty(), "retract #1 hits the steer head");
    assert_eq!(snap.queue.len(), 1);

    // /mailbox clear → 全清；再查 → 空文本。
    let reply = handle(msg("ou_admin", "/mailbox clear")).await.unwrap();
    assert!(reply.unwrap().contains("Cleared 1"));
    let reply = handle(msg("ou_admin", "/mailbox")).await.unwrap();
    assert!(reply.unwrap().contains("Mailbox is empty"));

    // 解析：/mb 别名、坏用法。
    assert!(matches!(
        parse_channel_command(Some("/mb")),
        ChannelCommand::Mailbox(crate::channels::mailbox::MailboxSub::Show)
    ));
    assert!(matches!(
        parse_channel_command(Some("/mailbox clear steer")),
        ChannelCommand::Mailbox(crate::channels::mailbox::MailboxSub::Clear(
            crate::comms::MailboxScope::Steer
        ))
    ));
    assert!(matches!(
        parse_channel_command(Some("/mailbox retract 2")),
        ChannelCommand::Mailbox(crate::channels::mailbox::MailboxSub::Retract(2))
    ));
    assert!(matches!(
        parse_channel_command(Some("/mailbox retract 0")),
        ChannelCommand::InvalidMailboxCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/mailbox clear foo")),
        ChannelCommand::InvalidMailboxCommand
    ));
    assert!(matches!(
        parse_channel_command(Some("/mailbox retract x")),
        ChannelCommand::InvalidMailboxCommand
    ));
    kernel.stop().await;
}

/// `/q` 带图：图片经延迟下载进入排队消息（与 /steer 同路径），不被丢弃。
#[tokio::test]
async fn queue_command_carries_images() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    let mock = Arc::new(MockAdapter::new("mock"));
    *mock.image_download_ok.lock().await = true;
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".into(),
            app_secret: "secret".into(),
        },
        require_mention: true,
        ..Default::default()
    };
    let (sid, _) = get_or_create_session(
        "mock",
        &store,
        &kernel,
        "oc_1",
        "oc_1",
        None,
        MappingKind::Normal,
    )
    .await
    .unwrap();
    let text = |t: &str| {
        vec![ContentBlock::Text {
            text: t.to_string(),
        }]
    };
    kernel.send_message(&sid, text("blocker")).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if kernel.get_session(&sid).await.unwrap().phase == "streaming" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "agent not blocked");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let reply = handle_incoming_message(
        "mock",
        &config,
        &store,
        Arc::clone(&kernel),
        ChannelMessage {
            external_chat_id: "oc_1".to_string(),
            external_user_id: "ou_1".to_string(),
            external_message_id: Some("m1".to_string()),
            is_mention: true,
            raw_text: Some("/q 看图说话".to_string()),
            content: text("/q 看图说话"),
            image_keys: vec!["img_1".to_string()],
            thread_id: None,
            root_id: None,
            parent_id: None,
            is_group: true,
            create_time: Some(1000),
            doc_comment: None,
        },
        &obs,
        &adapter,
    )
    .await
    .unwrap();
    assert!(reply.is_none(), "/q sends no reply");

    let snap = loop {
        let snap = kernel.mailbox_snapshot(&sid).await;
        if snap.queue.len() == 1 {
            break snap;
        }
        assert!(std::time::Instant::now() < deadline, "queue never landed");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let item = &snap.queue[0];
    assert_eq!(item.text.as_deref(), Some("看图说话"), "item: {item:?}");
    assert_eq!(item.preview, "看图说话", "preview: {}", item.preview);
    assert!(
        item.blocks_len >= 2,
        "image block must ride along: blocks_len={}",
        item.blocks_len
    );
    kernel.stop().await;
}

// ── suggest_command / /shell ─────────────────────────────────────────

#[test]
fn unknown_command_suggests_close_match() {
    assert_eq!(suggest_command("malbox"), Some("/mailbox"));
    assert_eq!(suggest_command("mailbx"), Some("/mailbox"));
    assert_eq!(suggest_command("inf"), Some("/info"));
    assert_eq!(
        suggest_command("maliobx"),
        Some("/mailbox"),
        "相邻交换算 1 步，真实 typo 应命中"
    );
    assert_eq!(suggest_command("xyzzy"), None);
}

#[test]
fn bg_command_parse() {
    assert!(matches!(
        parse_channel_command(Some("/bg")),
        ChannelCommand::BackgroundTasks { all: false }
    ));
    assert!(matches!(
        parse_channel_command(Some("/bg --all")),
        ChannelCommand::BackgroundTasks { all: true }
    ));
    assert!(matches!(
        parse_channel_command(Some("/bg -a")),
        ChannelCommand::BackgroundTasks { all: true }
    ));
    // `/shell` kept as an alias for the same panel.
    assert!(matches!(
        parse_channel_command(Some("/shell")),
        ChannelCommand::BackgroundTasks { all: false }
    ));
}

#[test]
fn cron_command_parse() {
    assert!(matches!(
        parse_channel_command(Some("/cron")),
        ChannelCommand::Cron { all: false }
    ));
    assert!(matches!(
        parse_channel_command(Some("/cron --all")),
        ChannelCommand::Cron { all: true }
    ));
    assert!(matches!(
        parse_channel_command(Some("/cron -a")),
        ChannelCommand::Cron { all: true }
    ));
    assert!(matches!(
        parse_channel_command(Some("/cron tomorrow")),
        ChannelCommand::InvalidCronCommand
    ));
}

/// 卡片回调/RPC 路径与 dispatch 循环并发同 key：`get_or_create_session` 的
/// 键锁保证只有一个创建者（reviewer 实锤：`cfg_model/ChannelNewThread`
/// 在循环外并发可达）。
#[tokio::test]
async fn get_or_create_session_concurrent_same_key_single_creator() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let call = || {
        let store = Arc::clone(&store);
        let kernel = Arc::clone(&kernel);
        async move {
            crate::channels::hub_routing::get_or_create_session(
                "feishu",
                &store,
                &kernel,
                "oc_x",
                "omt_1",
                None,
                MappingKind::Normal,
            )
            .await
            .unwrap()
        }
    };
    let (r1, r2, r3) = tokio::join!(call(), call(), call());
    assert_eq!(r1.0, r2.0);
    assert_eq!(r2.0, r3.0);
    let fresh = [r1.1, r2.1, r3.1].iter().filter(|reused| !**reused).count();
    assert_eq!(fresh, 1, "exactly one caller must be the creator");
}

/// `set_channel_watch` query/switch round trip (the RPC's hub core):
/// on eagerly creates the observer, repeated on reuses it, off pauses
/// (row kept), re-on resumes the same session.
// Needs a compilable platform adapter; telegram is the test convention.
#[cfg(feature = "telegram")]
#[tokio::test]
async fn set_channel_watch_query_and_switch_round_trip() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let cancel = CancellationToken::new();
    let hub = ChannelHub::new(store);
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: "fake".into(),
        },
        ..Default::default()
    };
    hub.start_all(
        cancel.clone(),
        cancel.clone(),
        vec![config],
        std::sync::Weak::new(),
    )
    .await
    .unwrap();

    // Query: never watched → off, no observer session.
    let status = hub
        .get_channel_watch(None, "telegram", "oc_rt")
        .await
        .unwrap();
    assert_eq!(
        status,
        crate::channels::ChannelWatchStatus {
            on: false,
            session_id: None
        }
    );

    // On: observer eagerly created.
    let status = hub
        .set_channel_watch(&kernel, None, "telegram", "oc_rt", true)
        .await
        .unwrap();
    let sid = status.session_id.clone().expect("observer session id");
    assert!(status.on);

    // Query: on, same session; repeated on reuses it in place.
    let status = hub
        .get_channel_watch(None, "telegram", "oc_rt")
        .await
        .unwrap();
    assert!(status.on);
    assert_eq!(status.session_id.as_deref(), Some(sid.as_str()));
    let status = hub
        .set_channel_watch(&kernel, None, "telegram", "oc_rt", true)
        .await
        .unwrap();
    assert_eq!(status.session_id.as_deref(), Some(sid.as_str()));

    // Off: the row (and session) stays, and query still names it.
    let status = hub
        .set_channel_watch(&kernel, None, "telegram", "oc_rt", false)
        .await
        .unwrap();
    assert!(!status.on);
    assert_eq!(status.session_id.as_deref(), Some(sid.as_str()));
    let status = hub
        .get_channel_watch(None, "telegram", "oc_rt")
        .await
        .unwrap();
    assert!(!status.on);
    assert_eq!(status.session_id.as_deref(), Some(sid.as_str()));

    // Re-on: the same observer resumes with its memory intact.
    let status = hub
        .set_channel_watch(&kernel, None, "telegram", "oc_rt", true)
        .await
        .unwrap();
    assert!(status.on);
    assert_eq!(status.session_id.as_deref(), Some(sid.as_str()));

    // RPC wrapper: `on` absent = query, present = switch.
    let status = hub
        .rpc_set_channel_watch(&kernel, None, "telegram", "oc_rt", None)
        .await
        .unwrap();
    assert!(status.on);
    let status = hub
        .rpc_set_channel_watch(&kernel, None, "telegram", "oc_rt", Some(false))
        .await
        .unwrap();
    assert!(!status.on);

    // Off when never watched: a clean no-op, not an error.
    let status = hub
        .rpc_set_channel_watch(&kernel, None, "telegram", "oc_never", Some(false))
        .await
        .unwrap();
    assert_eq!(
        status,
        crate::channels::ChannelWatchStatus {
            on: false,
            session_id: None
        }
    );

    // Unknown channel name is a config error.
    assert!(hub
        .get_channel_watch(Some("nope"), "telegram", "oc_rt")
        .await
        .is_err());

    cancel.cancel();
}

/// `/info` 的 watch 行接线：仅 watch-on 时 chat 级输出带行（从未开启 /
/// off / 话题内均无行）；watch-on 后 /i 走会话信息卡片分支。
#[tokio::test]
async fn info_command_shows_watch_line_at_chat_level() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: "http://127.0.0.1:1".into(),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".into(),
            app_secret: "secret".into(),
        },
        require_mention: true,
        reply_in_thread: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |text: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_admin".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // 从未 watch：无该行。
    let reply = handle(msg("/i")).await.unwrap().unwrap();
    assert!(reply.contains("No session yet"), "{reply}");
    assert!(!reply.contains("- **Watch**:"), "{reply}");

    // watch on：chat 会话本人成为观察者——/i 走会话信息卡片分支，
    // 卡片里带 watch 行。
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_1", true)
        .await
        .unwrap();
    let reply = handle(msg("/i")).await.unwrap();
    assert!(reply.is_none(), "info replies go to the card: {reply:?}");
    let card = mock.cards.lock().await.last().unwrap().1.clone();
    assert!(card.contains("- **Watch**: on · observer `sess_"), "{card}");

    // watch off（kind 翻回 normal）：行消失——行只在 actively watched 时存在。
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_1", false)
        .await
        .unwrap();
    let reply = handle(msg("/i")).await.unwrap();
    assert!(reply.is_none(), "info replies go to the card: {reply:?}");
    let card = mock.cards.lock().await.last().unwrap().1.clone();
    assert!(!card.contains("- **Watch**:"), "{card}");

    // 话题内 /i：watch 是 chat 级状态，不出现该行。
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_1", true)
        .await
        .unwrap();
    let mut m = msg("/i");
    m.thread_id = Some("omt_1".to_string());
    m.root_id = Some("omt_1".to_string());
    let reply = handle(m).await.unwrap().unwrap();
    assert!(reply.contains("No session yet in this thread"), "{reply}");
    assert!(!reply.contains("- **Watch**:"), "{reply}");

    // reply_in_thread=false 的 channel：顶层 /i 同样带行（watch 行不受
    // 会话寻址方式影响）。
    let config_no_rit = ChannelConfig {
        reply_in_thread: false,
        ..config
    };
    let handle_no_rit = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config_no_rit,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };
    let reply = handle_no_rit(msg("/i")).await.unwrap();
    assert!(reply.is_none(), "info replies go to the card: {reply:?}");
    let card = mock.cards.lock().await.last().unwrap().1.clone();
    assert!(card.contains("- **Watch**: on · observer `sess_"), "{card}");
}

/// `/info` 的 channel 行接线：无会话文本分支与有会话卡片分支都带
/// 平台/channel/chat id；话题内追加 thread id（doc 评论走另一格式，
/// 由 `format_channel_line` 的单测覆盖）。
#[tokio::test]
async fn info_command_shows_channel_line() {
    let (_pool, store) = create_test_pool().await;
    let store: Arc<dyn ChannelStore> = store;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: "http://127.0.0.1:1".into(),
            ..Default::default()
        }],
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    kernel.start();

    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(ObsTracker::new());
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".into(),
            app_secret: "secret".into(),
        },
        require_mention: true,
        reply_in_thread: true,
        admin_users: vec!["ou_admin".to_string()],
        ..Default::default()
    };
    let msg = |text: &str| ChannelMessage {
        external_chat_id: "oc_1".to_string(),
        external_user_id: "ou_admin".to_string(),
        external_message_id: Some("m1".to_string()),
        is_mention: true,
        raw_text: Some(text.to_string()),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        image_keys: vec![],
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: true,
        create_time: Some(1000),
        doc_comment: None,
    };
    let handle = |m: ChannelMessage| {
        handle_incoming_message(
            "mock",
            &config,
            &store,
            Arc::clone(&kernel),
            m,
            &obs,
            &adapter,
        )
    };

    // 无会话（chat 级文本分支）：平台 · channel · chat id。
    let reply = handle(msg("/i")).await.unwrap().unwrap();
    assert!(
        reply.contains("- **Channel**: feishu · `mock` · chat `oc_1`"),
        "{reply}"
    );
    assert!(!reply.contains("thread"), "{reply}");

    // 无会话（话题内文本分支）：追加 thread id。
    let mut m = msg("/i");
    m.thread_id = Some("omt_1".to_string());
    m.root_id = Some("omt_1".to_string());
    let reply = handle(m).await.unwrap().unwrap();
    assert!(
        reply.contains("- **Channel**: feishu · `mock` · chat `oc_1` · thread `omt_1`"),
        "{reply}"
    );

    // 有会话（卡片分支，借 watch-on 让 chat 会话存在）：卡片带同一行。
    crate::channels::hub::watch::set_channel_watch_by_name(&store, &kernel, "mock", "oc_1", true)
        .await
        .unwrap();
    let reply = handle(msg("/i")).await.unwrap();
    assert!(reply.is_none(), "info replies go to the card: {reply:?}");
    let card = mock.cards.lock().await.last().unwrap().1.clone();
    assert!(
        card.contains("- **Channel**: feishu · `mock` · chat `oc_1`"),
        "{card}"
    );
}

// ── Config hot-reload: ChannelHub::reconcile ─────────────────────────

fn reconcile_test_channel(name: &str, require_mention: bool) -> ChannelConfig {
    ChannelConfig {
        name: name.to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "fake".into(),
            app_secret: "fake".into(),
        },
        require_mention,
        ..Default::default()
    }
}

fn insert_test_instance(
    hub: &ChannelHub,
    config: &ChannelConfig,
) -> (Arc<MockAdapter>, CancellationToken) {
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let cancel = CancellationToken::new();
    hub.instances.insert(
        config.name.clone(),
        ChannelInstance::test_instance_with_cancel(config.clone(), adapter, cancel.clone()),
    );
    (mock, cancel)
}

#[tokio::test]
async fn reconcile_updates_gate_params_in_place_without_reconnect() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    let config = reconcile_test_channel("mock", true);
    let (_mock, cancel) = insert_test_instance(&hub, &config);
    let adapter_before = hub.instances.get("mock").unwrap().adapter.clone();

    // gate 参数变化：就地热更 instance.config，不重建实例（ws 零断连）
    let mut updated = config.clone();
    updated.require_mention = false;
    let intake = CancellationToken::new();
    hub.reconcile(&intake, &[updated], std::sync::Weak::new())
        .await
        .unwrap();

    let instance = hub.instances.get("mock").unwrap();
    assert!(!instance.config.require_mention);
    assert!(
        Arc::ptr_eq(&instance.adapter, &adapter_before),
        "gate-param hot-apply must not rebuild the adapter"
    );
    assert!(!cancel.is_cancelled());
}

#[tokio::test]
async fn reconcile_stops_removed_or_disabled_channel() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    let config = reconcile_test_channel("mock", true);
    let intake = CancellationToken::new();

    // 从目标配置中删除：停实例并取消其三环
    let (_mock, cancel) = insert_test_instance(&hub, &config);
    hub.reconcile(&intake, &[], std::sync::Weak::new())
        .await
        .unwrap();
    assert!(hub.instances.get("mock").is_none());
    assert!(cancel.is_cancelled());

    // enabled 翻 off 同样停实例
    let (_mock2, cancel2) = insert_test_instance(&hub, &config);
    let mut disabled = config.clone();
    disabled.enabled = false;
    hub.reconcile(&intake, &[disabled], std::sync::Weak::new())
        .await
        .unwrap();
    assert!(hub.instances.get("mock").is_none());
    assert!(cancel2.is_cancelled());
}

// ── Adversarial: config hot-reload（SDET 追加） ──────────────────────

/// 守护故障：凭据轮换走成就地热更（Update）而非重建——旧 ws 连接仍用
/// 旧凭据，「换了 app_secret」成为谎言，直到下次断线才暴雷。
#[tokio::test]
async fn reconcile_rebuilds_instance_on_credential_change() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    // 重建探活走 mock（真 feishu adapter 的 await_ready 依赖真实网络）。
    hub.set_adapter_factory(Arc::new(|_, _| {
        Ok(Arc::new(MockAdapter::new("rebuilt")) as Arc<dyn PlatformAdapter>)
    }));
    let config = reconcile_test_channel("mock", true);
    let (_mock, cancel) = insert_test_instance(&hub, &config);
    let adapter_before = hub.instances.get("mock").unwrap().adapter.clone();

    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "rotated-id".into(),
        app_secret: "rotated-secret".into(),
    };
    let intake = CancellationToken::new();
    hub.reconcile(&intake, &[rotated.clone()], std::sync::Weak::new())
        .await
        .unwrap();

    assert!(
        cancel.is_cancelled(),
        "old-credential instance must be torn down"
    );
    let instance = hub.instances.get("mock").unwrap();
    assert!(
        !Arc::ptr_eq(&instance.adapter, &adapter_before),
        "credential change must rebuild the adapter (new ws credentials)"
    );
    assert_eq!(*instance.config, rotated);
    intake.cancel();
}

/// 守护故障（review M1）：蓝绿重建的接班 receiver 若按冷启动处理
/// （skip_backlog 确认丢弃全部未确认更新），重建窗口的在途消息全灭
/// ——rebuild 必须以 resume_pending=true 构造 adapter（从服务端确认
/// 位点续传），冷启动/热启动则为 false（skip 历史包袱）。
#[tokio::test]
async fn rebuild_constructs_adapter_with_resume_pending() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    let flags = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let flags_seen = Arc::clone(&flags);
    hub.set_adapter_factory(Arc::new(move |_, resume_pending| {
        flags_seen.lock().unwrap().push(resume_pending);
        Ok(Arc::new(MockAdapter::new("mock")) as Arc<dyn PlatformAdapter>)
    }));
    let config = reconcile_test_channel("mock", true);
    let intake = CancellationToken::new();

    // 冷启动（reconcile 的 Start 分支）：不续传。
    hub.reconcile(&intake, &[config.clone()], std::sync::Weak::new())
        .await
        .unwrap();
    // 凭据轮换 → 蓝绿重建：接班 receiver 续传在途消息。
    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "rotated-id".into(),
        app_secret: "rotated-secret".into(),
    };
    hub.reconcile(&intake, &[rotated], std::sync::Weak::new())
        .await
        .unwrap();

    assert_eq!(
        *flags.lock().unwrap(),
        vec![false, true],
        "start must not resume; rebuild must resume pending updates"
    );
    intake.cancel();
}

/// 探活恒失败的 mock：坏凭据场景（ws 连不上，`await_ready` 报失败）。
struct NotReadyAdapter;

#[async_trait::async_trait]
impl PlatformAdapter for NotReadyAdapter {
    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        false
    }

    async fn send_message(
        &self,
        _external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        Ok(None)
    }
}

/// 守护故障（SDET P1-1）：坏凭据热更谎报成功——旧流程 Rebuild 先
/// stop 好连接，新连接的 ws 凭据错误在 receiver 里无限重试永不上浮，
/// reload 返回成功、旧连接已毁、无回滚。蓝绿探活必须：探活失败 →
/// reconcile 报错，且旧实例原样保留（未被取消、adapter/config 未动）。
#[tokio::test]
async fn reload_with_bad_credentials_keeps_old_connection() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    let config = reconcile_test_channel("mock", true);
    let (_mock, cancel) = insert_test_instance(&hub, &config);
    let adapter_before = hub.instances.get("mock").unwrap().adapter.clone();

    // 新实例探活失败（坏凭据：ws 连不上）。
    hub.set_adapter_factory(Arc::new(|_, _| Ok(Arc::new(NotReadyAdapter))));
    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "bad-id".into(),
        app_secret: "bad-secret".into(),
    };
    let intake = CancellationToken::new();
    let err = hub
        .reconcile(&intake, &[rotated], std::sync::Weak::new())
        .await
        .expect_err("bad-credential rebuild must fail the reload");
    assert!(err.to_string().contains("old connection kept"), "{err}");

    let instance = hub
        .instances
        .get("mock")
        .expect("old instance must survive a failed rebuild");
    assert!(
        !cancel.is_cancelled(),
        "old connection must not be torn down by a failed rebuild"
    );
    assert!(
        Arc::ptr_eq(&instance.adapter, &adapter_before),
        "old adapter must stay in place"
    );
    assert_eq!(*instance.config, config, "old config untouched");
    assert_eq!(hub.instances.len(), 1, "no staging residue in the map");
    intake.cancel();
}

/// 守护故障（P1-1 对照组）：探活成功必须真正切换——旧实例被取消、
/// 新实例以正式名就位（无临时名残留），且切换只动目标实例。
#[tokio::test]
async fn reload_with_good_credentials_replaces_instance() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    let config = reconcile_test_channel("mock", true);
    let (_mock, cancel) = insert_test_instance(&hub, &config);
    let adapter_before = hub.instances.get("mock").unwrap().adapter.clone();

    hub.set_adapter_factory(Arc::new(|_, _| {
        Ok(Arc::new(MockAdapter::new("rebuilt")) as Arc<dyn PlatformAdapter>)
    }));
    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "rotated-id".into(),
        app_secret: "rotated-secret".into(),
    };
    let intake = CancellationToken::new();
    hub.reconcile(&intake, &[rotated.clone()], std::sync::Weak::new())
        .await
        .unwrap();

    assert!(
        cancel.is_cancelled(),
        "old instance must be stopped once the new one is ready"
    );
    let instance = hub
        .instances
        .get("mock")
        .expect("new instance must take over under the real name");
    assert!(
        !Arc::ptr_eq(&instance.adapter, &adapter_before),
        "credential change must swap in the rebuilt adapter"
    );
    assert_eq!(*instance.config, rotated);
    assert_eq!(hub.instances.len(), 1, "no staging residue in the map");
    intake.cancel();
}

/// 守护故障：reconcile 的 Start 分支失效（新增 channel 热启动不了），
/// 或 disabled 的新 channel 被误拉起（用户明确关掉的东西自己活了）。
#[tokio::test]
async fn reconcile_starts_added_channel_and_skips_disabled() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    // 热启动探活走 mock（真 feishu adapter 的 await_ready 依赖真实网络）。
    hub.set_adapter_factory(Arc::new(|_, _| {
        Ok(Arc::new(MockAdapter::new("started")) as Arc<dyn PlatformAdapter>)
    }));
    let intake = CancellationToken::new();

    let mut disabled = reconcile_test_channel("off", true);
    disabled.enabled = false;
    hub.reconcile(
        &intake,
        &[reconcile_test_channel("new", true), disabled],
        std::sync::Weak::new(),
    )
    .await
    .unwrap();

    assert!(
        hub.instances.get("new").is_some(),
        "added channel must be started by reconcile"
    );
    assert!(
        hub.instances.get("off").is_none(),
        "disabled channel must not be started"
    );
    intake.cancel();
}

/// 守护故障：无变化的 reconcile 误重建实例——这是回滚路径
/// （reconcile 回旧配置）的必经形态，误伤 = 无关 channel 被无谓断连，
/// 直接违背「热更不断连」的核心承诺。
#[tokio::test]
async fn reconcile_unchanged_config_keeps_instance_untouched() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    let config = reconcile_test_channel("mock", true);
    let (_mock, cancel) = insert_test_instance(&hub, &config);
    let adapter_before = hub.instances.get("mock").unwrap().adapter.clone();

    let intake = CancellationToken::new();
    hub.reconcile(&intake, &[config.clone()], std::sync::Weak::new())
        .await
        .unwrap();

    let instance = hub.instances.get("mock").unwrap();
    assert!(
        Arc::ptr_eq(&instance.adapter, &adapter_before),
        "unchanged config must not rebuild the adapter (no ws flap)"
    );
    assert!(!cancel.is_cancelled());
    intake.cancel();
}

/// 守护故障：gate 每消息现读的语义退化——(a) 实例在时读启动快照
/// （reconcile 热更的 gate 参数永远不可见，P0 主痛点失效）；
/// (b) 实例缺席时 panic 或返回默认值（停止窗口内的在途消息被错误 gate）。
#[tokio::test]
async fn live_channel_config_reads_instance_config_and_falls_back() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    let startup = reconcile_test_channel("mock", true);
    let live = LiveChannelConfig {
        instances: Arc::clone(&hub.instances),
        name: "mock".to_string(),
        startup: Arc::new(startup.clone()),
    };

    // 实例缺席：退回启动快照。
    assert!(
        live.get().require_mention,
        "absent instance falls back to startup snapshot"
    );

    // 实例在且被 reconcile 就地更新：现读 instance.config。
    let mut updated = startup.clone();
    updated.require_mention = false;
    insert_test_instance(&hub, &updated);
    assert!(
        !live.get().require_mention,
        "live read must see the hot-applied instance config"
    );
}

// ── Kernel::reload_config 端到端（唯一生效入口的接线守护） ───────────

/// YOMI_CONFIG 是进程级 env（build_kernel 用它锚定 store 的配置路径）：
/// 本组测试串行化 env 窗口。锁与 config_test.rs 等其它测试组共享
/// （`crate::config::env_test_lock`，毒化容忍）——各持一把私有锁在并行
/// cargo test 下互不相斥，等于没锁（真实出现过的 flake）。调用方必须
/// 持有 `env_test_lock()` 直到 `kernel.stop()` 之后——不只 build 期间：
/// `reload_config` 也会经 `parse_effective_config` 读进程 env
/// （`YOMI_DATA_DIR` 等），锁提前释放会与别的 env 测试互踩。
async fn build_reload_test_kernel(dir: &std::path::Path, content: &str) -> Arc<Kernel> {
    let path = dir.join("config.toml");
    std::fs::write(&path, content).unwrap();
    // 与生产 parse_effective_config 同语义：文件 → env overrides → finalize。
    let mut config = crate::config::Config::from_file(&path).unwrap();
    config.apply_env_overrides();
    config.finalize();
    let config_env = crate::config::EnvGuard::set("YOMI_CONFIG", &path);
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    drop(config_env);
    kernel
}

/// 守护故障：reload 的生效语义被接线撒谎——应用成功却不换快照、
/// 值类改动不生效、资源类改动被静默热更（句柄仍指旧路径）或被静默忽略。
/// 契约只有两条：值类全部生效（快照 = 盘）；资源类一律拒绝并点名，
/// 内存与磁盘都不动。
#[tokio::test]
async fn reload_config_applies_values_and_refuses_restart_only_fields() {
    let _guard = crate::config::env_test_lock();
    // data_dir/log_dir 断言依赖文件值：隔离宿主进程带进来的 env
    // override（YOMI_DATA_DIR/YOMI_LOG_DIR 会盖掉文件里的 data_dir），
    // 值类换的那个字段同理。
    let _data_dir_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _log_dir_env = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let _max_iterations_env = crate::config::EnvGuard::remove("YOMI_MAX_ITERATIONS");
    let tmp = tempfile::TempDir::new().unwrap();
    let base = format!(
        "data_dir = \"{}\"\n\n[agent]\nmax_iterations = 5\n",
        tmp.path().display()
    );
    let kernel = build_reload_test_kernel(tmp.path(), &base).await;
    let path = tmp.path().join("config.toml");

    // 无变化：短路。
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["changed"], false);

    // 值类：立刻生效（快照换成盘上的值），如实报出段名。
    let hot = base.replace("max_iterations = 5", "max_iterations = 7");
    std::fs::write(&path, &hot).unwrap();
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["changed"], true);
    assert_eq!(resp["applied"], serde_json::json!(["agent"]));
    assert_eq!(kernel.config_store().get().file.agent.max_iterations, 7);
    assert!(!kernel.config_status().drift, "applied config == disk");

    // 资源类：拒绝并点名，内存与磁盘都不动（盘是用户的意图，daemon 不写它）。
    let restart_only = format!("log_dir = \"/tmp/yomi-reload-restart-only\"\n{hot}");
    std::fs::write(&path, &restart_only).unwrap();
    let err = kernel.reload_config().await.unwrap_err().to_string();
    assert!(err.contains("log_dir"), "{err}");
    assert!(err.contains("restart"), "{err}");
    assert_eq!(
        kernel.config_store().get().file.log_dir,
        Some(tmp.path().join("logs")),
        "a refused reload must not touch the running config"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        restart_only,
        "daemon never rewrites the user's file"
    );
    let status = kernel.config_status();
    assert!(status.drift);
    assert_eq!(status.restart_only, vec!["log_dir".to_string()]);
    assert!(status.last_error.unwrap().contains("log_dir"));

    // 混合改动：值类一起被拒——「全部成功才生效」，没有半生效状态。
    let mixed = restart_only.replace("max_iterations = 7", "max_iterations = 8");
    std::fs::write(&path, &mixed).unwrap();
    assert!(kernel.reload_config().await.is_err());
    assert_eq!(
        kernel.config_store().get().file.agent.max_iterations,
        7,
        "a partially applicable reload applies nothing"
    );

    // 撤掉资源类改动后回到可生效状态。
    std::fs::write(
        &path,
        &mixed.replace("log_dir = \"/tmp/yomi-reload-restart-only\"\n", ""),
    )
    .unwrap();
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["applied"], serde_json::json!(["agent"]));
    assert_eq!(kernel.config_store().get().file.agent.max_iterations, 8);
    assert!(!kernel.config_status().drift);

    kernel.stop().await;
}

/// 守护故障：坏模板语法必须死在配置校验门——reload 拒绝且旧快照原样
/// 保留；修好后下一次 reload 正常生效。
#[tokio::test]
async fn reload_config_rejects_invalid_prompt_template() {
    let _guard = crate::config::env_test_lock();
    let _data_dir_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let tmp = tempfile::TempDir::new().unwrap();
    let base = format!(
        "data_dir = \"{}\"\n\n[agent]\nsystem_prompt = 'You are {{{{name}}}}.'\n",
        tmp.path().display()
    );
    let kernel = build_reload_test_kernel(tmp.path(), &base).await;
    let path = tmp.path().join("config.toml");

    let bad = base.replace("You are {{name}}.", "{% if is_watch_mode %}unclosed");
    std::fs::write(&path, &bad).unwrap();
    let err = kernel.reload_config().await.unwrap_err().to_string();
    assert!(
        err.contains("agent.system_prompt") && err.contains("invalid Jinja template"),
        "{err}"
    );
    assert_eq!(
        kernel.config_store().get().file.agent.system_prompt,
        "You are {{name}}.",
        "failed reload must keep the old template"
    );
    assert!(kernel.config_status().last_error.is_some());

    let good = base.replace(
        "You are {{name}}.",
        "{% if is_watch_mode %}WATCH{% else %}NORMAL{% endif %}",
    );
    std::fs::write(&path, &good).unwrap();
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["changed"], true);
    assert_eq!(
        kernel.config_store().get().file.agent.system_prompt,
        "{% if is_watch_mode %}WATCH{% else %}NORMAL{% endif %}"
    );

    kernel.stop().await;
}

/// 守护故障：`preview_system_prompt` 传 `chat_id` 时必须走真实通道路由
/// （platform/channel/chat_id 变量 + watch 分支 + `# Watch mode` 段）。
#[tokio::test]
async fn preview_system_prompt_renders_chat_watch_branch() {
    let _guard = crate::config::env_test_lock();
    let _data_dir_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let tmp = tempfile::TempDir::new().unwrap();
    let content = format!(
        r#"data_dir = "{}"

[agent]
name = "Claw"
system_prompt = '{{{{builtin_sp}}}} You are {{{{name}}}} on {{{{platform}}}}/{{{{channel}}}} {{{{chat_id}}}}:{{% if is_watch_mode %}}WATCH{{% else %}}NORMAL{{% endif %}}'

[[channels]]
name = "mock-feishu"
enabled = true

  [channels.platform]
  type = "feishu"
  app_id = "cli_test"
  app_secret = "secret"
"#,
        tmp.path().display()
    );
    let kernel = build_reload_test_kernel(tmp.path(), &content).await;
    let hub = kernel.channel_manager().expect("channel hub");
    let ch_config = kernel.config_store().get().file.channels[0].clone();
    assert_eq!(ch_config.name, "mock-feishu");
    assert_eq!(ch_config.platform.name(), "feishu");
    let (_mock, _cancel) = insert_test_instance(&hub, &ch_config);

    let store = hub.store();
    for (chat, kind) in [
        ("oc_normal", MappingKind::Normal),
        ("oc_watch", MappingKind::Watch),
    ] {
        let sid = crate::types::SessionId::new();
        kernel
            .session_store()
            .await
            .create(crate::storage::NewSession::new(sid.clone()))
            .await
            .unwrap();
        store
            .save_mapping("mock-feishu", chat, &sid, chat, None, kind)
            .await
            .unwrap();
    }

    let normal = kernel
        .preview_system_prompt(None, None, Some("oc_normal".to_string()))
        .await
        .unwrap();
    assert!(
        normal.contains("You are Claw on feishu/mock-feishu oc_normal:NORMAL"),
        "{normal}"
    );
    assert!(!normal.contains("# Watch mode"), "{normal}");

    let watched = kernel
        .preview_system_prompt(None, None, Some("oc_watch".to_string()))
        .await
        .unwrap();
    assert!(
        watched.contains("You are Claw on feishu/mock-feishu oc_watch:WATCH"),
        "{watched}"
    );
    assert!(watched.contains("# Watch mode"), "{watched}");

    let err = kernel
        .preview_system_prompt(None, None, Some("oc_missing".to_string()))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("no channel mapping found"), "{err}");

    kernel.stop().await;
}

/// 守护故障：channels 经 kernel reload 的 reconcile 接线断裂
/// （self_weak / hub 句柄 / reconciled 上报任一环节），以及「启动时无
/// channels 的 daemon」被允许热加 channel（没有 hub，只能谎报成功）。
#[tokio::test]
async fn reload_config_reconciles_channels_and_guards_channelless_daemon() {
    let _guard = crate::config::env_test_lock();
    let channel_toml = |require_mention: bool| {
        format!(
            "[[channels]]\nname = \"bot\"\nenabled = true\nrequire_mention = {require_mention}\n\
             [channels.platform]\ntype = \"feishu\"\napp_id = \"a\"\napp_secret = \"s\"\n"
        )
    };

    // daemon 带 channels 启动：reload 走 reconcile。
    let tmp = tempfile::TempDir::new().unwrap();
    let base = format!("data_dir = \"{}\"\n", tmp.path().display());
    let kernel =
        build_reload_test_kernel(tmp.path(), &format!("{base}{}", channel_toml(true))).await;
    let path = tmp.path().join("config.toml");
    let hub = kernel.channel_manager().expect("hub exists with channels");
    // reload 的 Start 分支会探活（await_ready）——真 feishu adapter 依赖
    // 真实网络，注入 mock 工厂让探活可控。
    hub.set_adapter_factory(Arc::new(|_, _| {
        Ok(Arc::new(MockAdapter::new("mock")) as Arc<dyn PlatformAdapter>)
    }));

    // gate 参数变化：reconcile 应用成功并如实上报 reconciled。
    std::fs::write(&path, format!("{base}{}", channel_toml(false))).unwrap();
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["changed"], true);
    assert_eq!(resp["applied"], serde_json::json!(["channels"]));
    assert!(
        !hub.instances.get("bot").unwrap().config.require_mention,
        "gate param change must be visible on the live instance"
    );

    // 再次翻转（Update 分支）：实例就地更新，不重建。
    let adapter_before = hub.instances.get("bot").unwrap().adapter.clone();
    std::fs::write(&path, format!("{base}{}", channel_toml(true))).unwrap();
    kernel.reload_config().await.unwrap();
    let instance = hub.instances.get("bot").unwrap();
    assert!(instance.config.require_mention);
    assert!(
        Arc::ptr_eq(&instance.adapter, &adapter_before),
        "gate-param hot-apply must not reconnect the platform ws"
    );
    kernel.stop().await;

    // 启动时无 channels 的 daemon：热加 channel 没有 hub 可拉起
    // ——拒绝并点名 channels，内存与磁盘都不动。
    let tmp2 = tempfile::TempDir::new().unwrap();
    let base2 = format!("data_dir = \"{}\"\n", tmp2.path().display());
    let kernel2 = build_reload_test_kernel(tmp2.path(), &base2).await;
    let added = format!("{base2}{}", channel_toml(true));
    std::fs::write(tmp2.path().join("config.toml"), &added).unwrap();
    let err = kernel2.reload_config().await.unwrap_err().to_string();
    assert!(err.contains("channels"), "{err}");
    assert!(
        kernel2.config_store().get().file.channels.is_empty(),
        "unappliable channels must not enter the snapshot"
    );
    assert_eq!(
        std::fs::read_to_string(tmp2.path().join("config.toml")).unwrap(),
        added,
        "daemon never rewrites the user's file"
    );
    kernel2.stop().await;
}

// ── 评审修复守护：Start 探活 / 停机等待 / 回滚 e2e / 缺文件警示 ──────

/// 守护故障（P1-1 Start 分支）：热启动新增 channel 时坏凭据谎报
/// 「已启动」——凭据错误在 receiver 里无限重试永不上浮。探活失败
/// 必须让 reconcile 报错、实例不入表（由调用方以旧配置回滚）。
#[tokio::test]
async fn reload_with_bad_credentials_new_channel_fails_start() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);
    hub.set_adapter_factory(Arc::new(|_, _| Ok(Arc::new(NotReadyAdapter))));
    let intake = CancellationToken::new();

    let err = hub
        .reconcile(
            &intake,
            &[reconcile_test_channel("new", true)],
            std::sync::Weak::new(),
        )
        .await
        .expect_err("bad-credential start must fail the reload");
    assert!(err.to_string().contains("readiness probe"), "{err}");
    assert!(
        hub.instances.get("new").is_none(),
        "probe-failed instance must not be registered"
    );
    intake.cancel();
}

/// 探活期间持续「产出」的 mock：计数即产出节拍。重建切换后旧
/// receiver 必须已退出（计数冻结）——stop 只 cancel 不 await 时，
/// 旧 receiver 会与新实例并发产出（telegram 同 token 双 poller
/// 409、飞书重推重复消息）。
struct ProducingAdapter {
    produced: Arc<std::sync::atomic::AtomicUsize>,
    exited: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl PlatformAdapter for ProducingAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true // mock：不依赖真实网络，构造即就绪
    }

    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {
                    self.produced.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        self.exited
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    async fn send_message(
        &self,
        _external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        Ok(None)
    }
}

/// 守护故障（B1）：stop_instance 只 cancel 不 await → reconcile 立即
/// 拉同名新实例，旧 receiver 还在跑 = 双实例并发窗口。修复后
/// reconcile 返回时旧三环必须已终止（exited 置位、产出计数冻结）。
#[tokio::test]
async fn rebuild_waits_for_old_receiver_to_exit_before_switching() {
    use std::sync::atomic::Ordering;
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);

    let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = (Arc::clone(&produced), Arc::clone(&exited));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    hub.set_adapter_factory(Arc::new(move |_, _| {
        if calls.fetch_add(1, Ordering::Relaxed) == 0 {
            Ok(Arc::new(ProducingAdapter {
                produced: Arc::clone(&state.0),
                exited: Arc::clone(&state.1),
            }) as Arc<dyn PlatformAdapter>)
        } else {
            Ok(Arc::new(MockAdapter::new("rebuilt")) as Arc<dyn PlatformAdapter>)
        }
    }));

    let config = reconcile_test_channel("mock", true);
    let intake = CancellationToken::new();
    hub.reconcile(&intake, &[config.clone()], std::sync::Weak::new())
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        produced.load(Ordering::Relaxed) > 0,
        "old receiver must be producing before the rebuild"
    );

    // 凭据轮换 → 蓝绿重建：探活就绪 → 停旧（await）→ 新实例转正。
    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "rotated-id".into(),
        app_secret: "rotated-secret".into(),
    };
    hub.reconcile(&intake, &[rotated], std::sync::Weak::new())
        .await
        .unwrap();

    assert!(
        exited.load(Ordering::Relaxed),
        "old receiver must have fully exited before reconcile returns"
    );
    let frozen = produced.load(Ordering::Relaxed);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(
        produced.load(Ordering::Relaxed),
        frozen,
        "old receiver must not produce anything after the rebuild"
    );
    assert_eq!(hub.instances.len(), 1, "exactly one instance after rebuild");
    intake.cancel();
}

/// 守护故障（S4）：reload 的失败路径零 e2e 覆盖——「reconcile 失败 →
/// 以旧配置再 reconcile 还原实例 → 报错」任一环节断裂都会让坏配置
/// 半生效。坏凭据触发探活失败，必须：报错如实、磁盘不动、内存快照
/// 不换、旧实例原样保留。
#[tokio::test]
async fn reload_config_rolls_back_when_channel_apply_fails() {
    let _guard = crate::config::env_test_lock();
    let channel_toml = |app_id: &str| {
        format!(
            "[[channels]]\nname = \"bot\"\nenabled = true\n\
             [channels.platform]\ntype = \"feishu\"\napp_id = \"{app_id}\"\napp_secret = \"s\"\n"
        )
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let base = format!(
        "data_dir = \"{}\"\n{}",
        tmp.path().display(),
        channel_toml("good-id")
    );
    let kernel = build_reload_test_kernel(tmp.path(), &base).await;
    let path = tmp.path().join("config.toml");
    let hub = kernel.channel_manager().expect("hub exists with channels");

    // build_kernel 不起 channel（start_all 在 server 启动路径）——先以
    // 好凭据 mock 把旧实例拉起：蓝绿重建的「旧连接保留」要有旧连接可保。
    hub.set_adapter_factory(Arc::new(|_, _| {
        Ok(Arc::new(MockAdapter::new("mock")) as Arc<dyn PlatformAdapter>)
    }));
    hub.start_all(
        kernel.intake_token(),
        CancellationToken::new(),
        kernel.config_store().get().file.channels.clone(),
        Arc::downgrade(&kernel),
    )
    .await
    .unwrap();
    assert!(hub.instances.get("bot").is_some());

    // 坏凭据：重建探活恒失败（ws 连不上）。
    hub.set_adapter_factory(Arc::new(|_, _| Ok(Arc::new(NotReadyAdapter))));
    let rejected = format!(
        "data_dir = \"{}\"\n{}",
        tmp.path().display(),
        channel_toml("bad-id")
    );
    std::fs::write(&path, &rejected).unwrap();

    let err = kernel.reload_config().await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("running state kept"), "{msg}");

    // 磁盘不动：盘是用户的意图，daemon 的失败路径不写它。
    assert_eq!(std::fs::read_to_string(&path).unwrap(), rejected);
    // 失败原因落在 status 里，用户不必回看终端输出。
    assert!(kernel.config_status().last_error.unwrap().contains("bot"));

    // 内存快照未 commit；旧实例原样保留（蓝绿：未被取消/替换）。
    let snapshot = kernel.config_store().get();
    assert!(
        matches!(&snapshot.file.channels[0].platform, PlatformConfig::Feishu { app_id, .. } if app_id == "good-id"),
        "snapshot must keep the old credentials"
    );
    let instance = hub.instances.get("bot").expect("old instance must survive");
    assert!(
        matches!(&instance.config.platform, PlatformConfig::Feishu { app_id, .. } if app_id == "good-id"),
        "live instance must keep the old credentials"
    );

    kernel.stop().await;
}

/// 守护故障（Q1 修订，review S1）：删掉 config.toml 后 reload 若按默认
/// 收敛会停掉全部 channel——误删文件不能造成这种破坏。现在必须直接
/// 报错、保持现状：实例照跑、快照不动，错误点名缺失的文件。
#[tokio::test]
async fn reload_config_errors_and_keeps_channels_when_config_file_deleted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let _guard = crate::config::env_test_lock();
    // data_dir 走 env override：配置文件保持「无 data_dir 行」的形态，
    // 与缺文件报错路径无关的变量越少越好。
    // EnvGuard 兜底清理：断言 panic 也不会把脏 env 泄漏给后续测试。
    let _data_dir_env = crate::config::EnvGuard::set("YOMI_DATA_DIR", tmp.path());
    let path = tmp.path().join("config.toml");
    std::fs::write(
        &path,
        "[[channels]]\nname = \"bot\"\nenabled = true\n\
         [channels.platform]\ntype = \"feishu\"\napp_id = \"a\"\napp_secret = \"s\"\n",
    )
    .unwrap();
    let mut config = crate::config::Config::from_file(&path).unwrap();
    config.apply_env_overrides();
    config.finalize();
    let config_env = crate::config::EnvGuard::set("YOMI_CONFIG", &path);
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    drop(config_env);
    let hub = kernel.channel_manager().expect("hub exists with channels");
    // build_kernel 不起 channel（start_all 在 server 启动路径）——以 mock
    // 工厂把实例拉起（真 feishu adapter 的 receiver 会打真实网络）。
    hub.set_adapter_factory(Arc::new(|_, _| {
        Ok(Arc::new(MockAdapter::new("mock")) as Arc<dyn PlatformAdapter>)
    }));
    hub.start_all(
        kernel.intake_token(),
        CancellationToken::new(),
        config.channels.clone(),
        Arc::downgrade(&kernel),
    )
    .await
    .unwrap();
    assert!(hub.instances.get("bot").is_some());

    // 删文件 → reload：直接报错、保持现状——channel 照跑、快照不动，
    // 错误点名缺失的文件与「保持运行中配置」的处置。
    std::fs::remove_file(&path).unwrap();
    let err = kernel.reload_config().await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("not found"), "{msg}");
    assert!(
        msg.contains("keeping the running config"),
        "error must state the keep-current disposition: {msg}"
    );
    assert!(
        hub.instances.get("bot").is_some(),
        "missing file must not stop running channels"
    );
    assert_eq!(kernel.config_store().get().file.channels.len(), 1);

    kernel.stop().await;
}

#[tokio::test]
async fn deliver_reply_task_notice_flushes_new_message_freezes_card_without_done_reaction() {
    let mock = Arc::new(CardMockAdapter::new());
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    let obs = Arc::new(crate::channels::obs::ObsTracker::new());
    let sid = SessionId::new();

    obs.record_user_msg(&sid, "user-msg-1".to_string());
    obs.handle_event(&adapter, &sid, "chat-1", None, &running_event())
        .await;
    obs.handle_event(&adapter, &sid, "chat-1", None, &tool_start_event())
        .await;
    // 无 mid-run posts、mid_run_split=false：普通轮这里会原地改卡并贴 DONE 表情
    // （对照见 deliver_reply_mid_run_split_disabled_reacts_on_morph）。
    let origin = crate::types::InputOrigin::TaskNotice {
        task_id: crate::types::TaskId(7),
    };
    deliver_reply(
        &obs,
        &adapter,
        &test_routing(),
        Some(run_buffer().into_reply()),
        true,
        true,
        false,
        &sid,
        SettleKind::Stopped(&completed()),
        Some(&origin),
        &std::sync::Weak::new(),
    )
    .await;

    assert!(
        mock.reactions.lock().await.is_empty(),
        "TaskNotice 轮不得在上一条真人用户消息上贴 DONE 表情"
    );
    let patches = mock.patches.lock().await;
    assert_eq!(
        patches.len(),
        1,
        "原状态卡被冻结为终态收据而非原地改写成回复"
    );
    assert!(patches[0].1.contains("✅ **Done**"));
    assert!(!patches[0].1.contains("collapsible_panel"));
    drop(patches);

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 2, "原状态卡物化 + 新消息回复卡");
    assert!(cards[1].1.contains("final answer"), "回复以新消息发出");
}

#[tokio::test]
async fn event_dedup_shared_by_channel_name_and_isolated_across_names() {
    let (_pool, store) = create_test_pool().await;
    let hub = ChannelHub::new(store);

    let blue = hub.shared_event_dedup("bot_a");
    let green = hub.shared_event_dedup("bot_a");
    assert!(Arc::ptr_eq(&blue, &green));

    drop(green);
    let retry_green = hub.shared_event_dedup("bot_a");
    assert!(Arc::ptr_eq(&blue, &retry_green));

    drop(blue);
    let next_green = hub.shared_event_dedup("bot_a");
    assert!(Arc::ptr_eq(&retry_green, &next_green));

    let other_bot = hub.shared_event_dedup("bot_b");
    assert!(!Arc::ptr_eq(&retry_green, &other_bot));

    let stale = Arc::downgrade(&next_green);
    drop((retry_green, next_green));
    assert!(stale.upgrade().is_none());
    let restarted = hub.shared_event_dedup("bot_a");
    assert!(stale.upgrade().is_none());
    assert_eq!(Arc::strong_count(&restarted), 1);
}

fn dedup_help_event(tag: &str) -> ChannelEvent {
    ChannelEvent::Message(ChannelMessage {
        external_chat_id: format!("chat_{tag}"),
        external_user_id: "ou_test".into(),
        external_message_id: Some(format!("om_{tag}")),
        is_mention: true,
        raw_text: Some("/help".into()),
        content: vec![ContentBlock::Text {
            text: "/help".into(),
        }],
        image_keys: Vec::new(),
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: None,
        doc_comment: None,
    })
}

/// 可控生命周期 mock：按 watch 信号分波向 `incoming` 投事件（即使 gate 尚未
/// spawn 也会在探活期先缓冲），`send_message` 记录 `chat_id` 用于精确断言处理次数。
struct HandoffMockAdapter {
    waves: tokio::sync::Mutex<Vec<(tokio::sync::watch::Receiver<usize>, Vec<ChannelEvent>)>>,
    ready: bool,
    wait_pushed: bool,
    pushed_tx: tokio::sync::watch::Sender<usize>,
    reply_log: Arc<std::sync::Mutex<Vec<String>>>,
    replies_tx: tokio::sync::watch::Sender<usize>,
    block_chat: Option<String>,
    cancel_slot: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    blocked_entered_tx: tokio::sync::watch::Sender<bool>,
    release_rx: tokio::sync::watch::Receiver<bool>,
    comment_fetch_rx: Option<tokio::sync::watch::Receiver<bool>>,
    comment_fetch_entered_tx: tokio::sync::watch::Sender<usize>,
}

struct HandoffMockHandle {
    wave_senders: Vec<tokio::sync::watch::Sender<usize>>,
    cancel_slot: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    blocked_entered_rx: tokio::sync::watch::Receiver<bool>,
    release_tx: tokio::sync::watch::Sender<bool>,
    comment_fetch_entered_rx: tokio::sync::watch::Receiver<usize>,
}

impl HandoffMockHandle {
    fn receiver_cancelled(&self) -> bool {
        self.cancel_slot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

fn handoff_mock(
    waves: Vec<Vec<ChannelEvent>>,
    initial_signals: &[usize],
    ready: bool,
    wait_pushed: bool,
    block_chat: Option<String>,
    shared_reply_log: Arc<std::sync::Mutex<Vec<String>>>,
    shared_replies_tx: tokio::sync::watch::Sender<usize>,
) -> (Arc<HandoffMockAdapter>, HandoffMockHandle) {
    let (pushed_tx, _pushed_rx) = tokio::sync::watch::channel(0usize);
    let (blocked_entered_tx, blocked_entered_rx) = tokio::sync::watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let (comment_fetch_entered_tx, comment_fetch_entered_rx) = tokio::sync::watch::channel(0usize);

    let mut wave_rxs = Vec::new();
    let mut wave_senders = Vec::new();
    for (i, _) in waves.iter().enumerate() {
        let init = initial_signals.get(i).copied().unwrap_or(0);
        let (tx, rx) = tokio::sync::watch::channel(init);
        wave_senders.push(tx);
        wave_rxs.push(rx);
    }
    let script = wave_rxs.into_iter().zip(waves).collect();
    let cancel_slot = Arc::new(std::sync::Mutex::new(None));

    let adapter = Arc::new(HandoffMockAdapter {
        waves: tokio::sync::Mutex::new(script),
        ready,
        wait_pushed,
        pushed_tx,
        reply_log: shared_reply_log,
        replies_tx: shared_replies_tx,
        block_chat,
        cancel_slot: Arc::clone(&cancel_slot),
        blocked_entered_tx,
        release_rx,
        comment_fetch_rx: None,
        comment_fetch_entered_tx,
    });
    let handle = HandoffMockHandle {
        wave_senders,
        cancel_slot,
        blocked_entered_rx,
        release_tx,
        comment_fetch_entered_rx,
    };
    (adapter, handle)
}

#[async_trait::async_trait]
impl PlatformAdapter for HandoffMockAdapter {
    async fn run_receiver(
        &self,
        incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<(), crate::channels::ChannelError> {
        let waves = std::mem::take(&mut *self.waves.lock().await);
        *self.cancel_slot.lock().unwrap() = Some(cancel.clone());
        for (wave_idx, (mut rx, events)) in waves.into_iter().enumerate() {
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                res = rx.wait_for(|n| *n >= 1) => {
                    if res.is_err() {
                        return Ok(());
                    }
                }
            }
            for event in events {
                if incoming.send(event).await.is_err() {
                    return Ok(());
                }
            }
            self.pushed_tx.send_replace(wave_idx + 1);
        }
        cancel.cancelled().await;
        Ok(())
    }

    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        if self.wait_pushed {
            let mut rx = self.pushed_tx.subscribe();
            if tokio::time::timeout(std::time::Duration::from_secs(2), rx.wait_for(|n| *n >= 1))
                .await
                .is_err()
            {
                return false;
            }
        }
        self.ready
    }

    fn message_dedup_hint(
        &self,
        msg: &ChannelMessage,
    ) -> Option<crate::channels::dedup::DedupHint> {
        msg.external_message_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| crate::channels::dedup::DedupHint {
                key: format!("message:{id}"),
                ttl: None,
            })
    }

    fn event_dedup_hint(&self, event: &ChannelEvent) -> Option<crate::channels::dedup::DedupHint> {
        match event {
            ChannelEvent::Message(msg) => self.message_dedup_hint(msg),
            ChannelEvent::DocCommentAdded(n) if !n.comment_id.is_empty() => {
                Some(crate::channels::dedup::DedupHint {
                    key: format!(
                        "doc_comment:{}:{}",
                        n.comment_id,
                        n.reply_id.as_deref().unwrap_or("")
                    ),
                    ttl: None,
                })
            }
            _ => None,
        }
    }

    async fn fetch_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        comment_id: &str,
    ) -> std::result::Result<Option<crate::channels::DocCommentDetail>, crate::channels::ChannelError>
    {
        self.comment_fetch_entered_tx.send_modify(|n| *n += 1);
        if let Some(mut rx) = self.comment_fetch_rx.clone() {
            tokio::time::timeout(std::time::Duration::from_secs(5), rx.wait_for(|v| *v))
                .await
                .expect("comment fetch gate released in time")
                .expect("comment fetch gate sender alive");
        }
        Ok(Some(crate::channels::DocCommentDetail {
            is_whole: Some(false),
            quote: None,
            replies: vec![crate::channels::DocCommentReplyLite {
                reply_id: comment_reply_id(comment_id),
                user_id: "ou_commenter".into(),
                create_time: 1_700_000_000,
                text: "/help".into(),
                is_from_bot: false,
            }],
        }))
    }

    async fn reply_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        comment_id: &str,
        _text: &str,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.reply_log
            .lock()
            .unwrap()
            .push(format!("doc:{comment_id}"));
        self.replies_tx.send_modify(|n| *n += 1);
        Ok(Some("cm_reply".into()))
    }

    async fn send_message(
        &self,
        external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> std::result::Result<Option<String>, crate::channels::ChannelError> {
        self.reply_log
            .lock()
            .unwrap()
            .push(external_chat_id.to_string());
        self.replies_tx.send_modify(|n| *n += 1);
        if self.block_chat.as_deref() == Some(external_chat_id) {
            self.blocked_entered_tx.send_replace(true);
            let mut rx = self.release_rx.clone();
            let _ = rx.wait_for(|v| *v).await;
        }
        Ok(Some("om_reply".into()))
    }
}

async fn build_handoff_test_kernel() -> (tempfile::TempDir, Arc<Kernel>) {
    let tmp = tempfile::TempDir::new().unwrap();
    let content = format!("data_dir = \"{}\"\n", tmp.path().display());
    let kernel = build_reload_test_kernel(tmp.path(), &content).await;
    (tmp, kernel)
}

fn factory_from_queue(queue: Vec<Arc<HandoffMockAdapter>>) -> AdapterFactory {
    let q = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
        queue,
    )));
    Arc::new(move |_, _| {
        let next =
            q.lock().unwrap().pop_front().ok_or_else(|| {
                crate::channels::ChannelError::Config("factory queue empty".into())
            })?;
        let a: Arc<dyn PlatformAdapter> = next;
        Ok(a)
    })
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // env_test_lock 须持到 kernel.stop()
async fn handoff_dedup_blue_unconsumed_queue_tail_not_lost_and_processed_once() {
    let _env_guard = crate::config::env_test_lock();
    let _data_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _log_env = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let (_tmp, kernel) = build_handoff_test_kernel().await;
    let (_pool, store) = create_test_pool().await;
    let hub = Arc::new(ChannelHub::new(store));

    // 蓝：先投 m0（其回复在 mock send_message 里挂住 dispatch 循环），再投 m1..m4。
    let blue_m0 = vec![dedup_help_event("m0")];
    let blue_rest: Vec<ChannelEvent> = (1..=4)
        .map(|i| dedup_help_event(&format!("m{i}")))
        .collect();
    let reply_log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (replies_tx, mut replies_rx) = tokio::sync::watch::channel(0usize);
    let (blue_adapter, mut blue_h) = handoff_mock(
        vec![blue_m0, blue_rest],
        &[0, 0],
        true,
        false,
        Some("chat_m0".into()),
        Arc::clone(&reply_log),
        replies_tx.clone(),
    );
    // 绿：探活一开始就把 m0..m4 副本全部缓冲进绿 incoming（gate 未启动无人消费）。
    let green_all: Vec<ChannelEvent> = (0..=4)
        .map(|i| dedup_help_event(&format!("m{i}")))
        .collect();
    let (green_adapter, _green_h) = handoff_mock(
        vec![green_all],
        &[1],
        true,
        true,
        None,
        Arc::clone(&reply_log),
        replies_tx,
    );

    hub.set_adapter_factory(factory_from_queue(vec![blue_adapter, green_adapter]));

    let config = reconcile_test_channel("mock", false);
    let intake = CancellationToken::new();
    hub.reconcile(
        &intake,
        std::slice::from_ref(&config),
        Arc::downgrade(&kernel),
    )
    .await
    .expect("blue start");

    blue_h.wave_senders[0].send_replace(1);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        blue_h.blocked_entered_rx.wait_for(|v| *v).await.unwrap();
    })
    .await
    .expect("blue dispatch entered m0 handler");
    blue_h.wave_senders[1].send_replace(1);

    // 触发蓝绿重建（绿探活会把 m0..m4 副本塞入绿缓冲，就绪后切换）。
    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "rotated".into(),
        app_secret: "rotated-secret".into(),
    };
    let hub_task = Arc::clone(&hub);
    let intake_task = intake.clone();
    let kernel_weak = Arc::downgrade(&kernel);
    let reconcile_task = tokio::spawn(async move {
        hub_task
            .reconcile(&intake_task, std::slice::from_ref(&rotated), kernel_weak)
            .await
    });

    // 等 stop_instance 已取消蓝实例 token，再放行 m0：蓝 dispatch 处理完 m0 后
    // 按 biased cancel 直接退出，绝不消费蓝队列里的 m1..m4。
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !blue_h.receiver_cancelled() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("blue instance cancel token cancelled by switch");
    blue_h.release_tx.send_replace(true);

    tokio::time::timeout(std::time::Duration::from_secs(5), reconcile_task)
        .await
        .expect("reconcile finished in time")
        .expect("reconcile task did not panic")
        .expect("reconcile succeeded");

    // 绿的队列里有 m0..m4 副本：m0 已被蓝处理过应由 hub 判重拦下，m1..m4 由绿接管。
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        replies_rx.wait_for(|n| *n >= 5).await.unwrap();
    })
    .await
    .expect("all five distinct messages handled");
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let mut got = reply_log.lock().unwrap().clone();
    got.sort();
    let mut want: Vec<String> = (0..=4).map(|i| format!("chat_m{i}")).collect();
    want.sort();
    assert_eq!(got, want, "each message handled exactly once, none lost");

    hub.stop_instance("mock").await;
    intake.cancel();
    kernel.stop().await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // env_test_lock 须持到 kernel.stop()
async fn handoff_dedup_failed_green_probe_buffer_does_not_block_blue_copies() {
    let _env_guard = crate::config::env_test_lock();
    let _data_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _log_env = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let (_tmp, kernel) = build_handoff_test_kernel().await;
    let (_pool, store) = create_test_pool().await;
    let hub = Arc::new(ChannelHub::new(store));

    // 蓝：初始不投任何消息，等绿探活失败丢弃绿缓冲后再投自己的副本（及一份重投副本）。
    let blue_wave1: Vec<ChannelEvent> = (1..=4)
        .map(|i| dedup_help_event(&format!("b{i}")))
        .collect();
    let blue_wave2 = blue_wave1.clone();
    let reply_log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (replies_tx, mut replies_rx) = tokio::sync::watch::channel(0usize);
    let (blue_adapter, blue_h) = handoff_mock(
        vec![blue_wave1, blue_wave2],
        &[0, 0],
        true,
        false,
        None,
        Arc::clone(&reply_log),
        replies_tx.clone(),
    );
    // 绿：探活期立即把 b1..b4 缓冲进绿 incoming，随后探活返回失败被丢弃。
    let green_wave1: Vec<ChannelEvent> = (1..=4)
        .map(|i| dedup_help_event(&format!("b{i}")))
        .collect();
    let (green_adapter, _green_h) = handoff_mock(
        vec![green_wave1],
        &[1],
        false,
        true,
        None,
        Arc::clone(&reply_log),
        replies_tx,
    );

    hub.set_adapter_factory(factory_from_queue(vec![blue_adapter, green_adapter]));

    let config = reconcile_test_channel("mock", false);
    let intake = CancellationToken::new();
    hub.reconcile(
        &intake,
        std::slice::from_ref(&config),
        Arc::downgrade(&kernel),
    )
    .await
    .expect("blue start");

    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "bad".into(),
        app_secret: "bad-secret".into(),
    };
    let err = hub
        .reconcile(
            &intake,
            std::slice::from_ref(&rotated),
            Arc::downgrade(&kernel),
        )
        .await
        .expect_err("green probe failure must fail rebuild");
    assert!(err.to_string().contains("old connection kept"), "{err}");
    assert!(
        !blue_h.receiver_cancelled(),
        "blue instance still alive after failed green probe"
    );

    // 蓝现在才收到自己的副本：绿探活缓冲被丢弃绝不能把蓝的去重键污染成已消费。
    blue_h.wave_senders[0].send_replace(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        replies_rx.wait_for(|n| *n >= 4).await.unwrap();
    })
    .await
    .expect("blue processed its four messages after green probe failure");

    // 再投一份完全相同的副本：hub 判重生效，不产生第二次处理。
    blue_h.wave_senders[1].send_replace(1);
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let mut got = reply_log.lock().unwrap().clone();
    got.sort();
    let mut want: Vec<String> = (1..=4).map(|i| format!("chat_b{i}")).collect();
    want.sort();
    assert_eq!(
        got, want,
        "blue handled each message once, redelivery deduped"
    );

    hub.stop_instance("mock").await;
    intake.cancel();
    kernel.stop().await;
}

fn comment_reply_id(comment_id: &str) -> String {
    format!("r_{comment_id}")
}

fn dedup_comment_event(tag: &str) -> ChannelEvent {
    let comment_id = format!("cmt_{tag}");
    ChannelEvent::DocCommentAdded(crate::channels::DocCommentNotice {
        file_token: format!("doc_tok_{tag}"),
        file_type: "docx".into(),
        reply_id: Some(comment_reply_id(&comment_id)),
        comment_id,
        commenter_open_id: "ou_commenter".into(),
        is_mentioned: true,
        notice_type: "add_comment".into(),
        create_time: Some(1_700_000_000_000),
    })
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // env_test_lock 须持到 kernel.stop()
async fn handoff_dedup_doc_comment_unconsumed_on_blue_not_lost_and_processed_once() {
    let _env_guard = crate::config::env_test_lock();
    let _data_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _log_env = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let (_tmp, kernel) = build_handoff_test_kernel().await;
    let (_pool, store) = create_test_pool().await;
    let hub = Arc::new(ChannelHub::new(store));

    // 蓝 gate 收下评论后，spawn 出的拉取任务卡在 fetch_doc_comment：尚未写入蓝 dispatch 队列。
    let (fetch_gate_tx, fetch_gate_rx) = tokio::sync::watch::channel(false);
    let reply_log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (replies_tx, mut replies_rx) = tokio::sync::watch::channel(0usize);
    let (mut blue_adapter, mut blue_h) = handoff_mock(
        vec![vec![dedup_comment_event("c1")]],
        &[0],
        true,
        false,
        None,
        Arc::clone(&reply_log),
        replies_tx.clone(),
    );
    Arc::get_mut(&mut blue_adapter).unwrap().comment_fetch_rx = Some(fetch_gate_rx);
    let (green_adapter, _green_h) = handoff_mock(
        vec![vec![dedup_comment_event("c1")]],
        &[1],
        true,
        true,
        None,
        Arc::clone(&reply_log),
        replies_tx,
    );

    hub.set_adapter_factory(factory_from_queue(vec![blue_adapter, green_adapter]));

    let config = reconcile_test_channel("mock", false);
    let intake = CancellationToken::new();
    hub.reconcile(
        &intake,
        std::slice::from_ref(&config),
        Arc::downgrade(&kernel),
    )
    .await
    .expect("blue start");

    blue_h.wave_senders[0].send_replace(1);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        blue_h
            .comment_fetch_entered_rx
            .wait_for(|n| *n >= 1)
            .await
            .unwrap();
    })
    .await
    .expect("blue comment task entered fetch (gate passed, nothing in blue dispatch yet)");

    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "rotated".into(),
        app_secret: "rotated-secret".into(),
    };
    let hub_task = Arc::clone(&hub);
    let intake_task = intake.clone();
    let kernel_weak = Arc::downgrade(&kernel);
    let reconcile_task = tokio::spawn(async move {
        hub_task
            .reconcile(&intake_task, std::slice::from_ref(&rotated), kernel_weak)
            .await
    });

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !blue_h.receiver_cancelled() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("blue instance cancelled by switch");
    // 蓝停绿起窗口中放行蓝拉取任务：蓝已退出消费，其产物不得影响绿处理。
    fetch_gate_tx.send_replace(true);

    tokio::time::timeout(std::time::Duration::from_secs(5), reconcile_task)
        .await
        .expect("reconcile finished in time")
        .expect("reconcile task did not panic")
        .expect("reconcile succeeded");

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        replies_rx.wait_for(|n| *n >= 1).await.unwrap();
    })
    .await
    .expect("green handled the redelivered comment");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    assert_eq!(
        *reply_log.lock().unwrap(),
        vec!["doc:cmt_c1".to_string()],
        "comment handled exactly once (not dropped by premature gate mark, not duplicated)"
    );

    hub.stop_instance("mock").await;
    intake.cancel();
    kernel.stop().await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // env_test_lock 须持到 kernel.stop()
async fn handoff_dedup_doc_comment_consumed_on_blue_suppresses_green_redelivery() {
    let _env_guard = crate::config::env_test_lock();
    let _data_env = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _log_env = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let (_tmp, kernel) = build_handoff_test_kernel().await;
    let (_pool, store) = create_test_pool().await;
    let hub = Arc::new(ChannelHub::new(store));

    let reply_log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (replies_tx, mut replies_rx) = tokio::sync::watch::channel(0usize);
    let (blue_adapter, blue_h) = handoff_mock(
        vec![vec![dedup_comment_event("c1")]],
        &[0],
        true,
        false,
        None,
        Arc::clone(&reply_log),
        replies_tx.clone(),
    );
    let (green_adapter, _green_h) = handoff_mock(
        vec![vec![dedup_comment_event("c1")]],
        &[1],
        true,
        true,
        None,
        Arc::clone(&reply_log),
        replies_tx,
    );

    hub.set_adapter_factory(factory_from_queue(vec![blue_adapter, green_adapter]));

    let config = reconcile_test_channel("mock", false);
    let intake = CancellationToken::new();
    hub.reconcile(
        &intake,
        std::slice::from_ref(&config),
        Arc::downgrade(&kernel),
    )
    .await
    .expect("blue start");

    // 蓝 dispatch 已出队消费并回复评论后，绿再重投同一评论：应被出队判重拦下。
    blue_h.wave_senders[0].send_replace(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        replies_rx.wait_for(|n| *n >= 1).await.unwrap();
    })
    .await
    .expect("blue handled the comment");

    let mut rotated = config.clone();
    rotated.platform = PlatformConfig::Feishu {
        app_id: "rotated".into(),
        app_secret: "rotated-secret".into(),
    };
    hub.reconcile(
        &intake,
        std::slice::from_ref(&rotated),
        Arc::downgrade(&kernel),
    )
    .await
    .expect("switch to green");

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        *reply_log.lock().unwrap(),
        vec!["doc:cmt_c1".to_string()],
        "redelivered comment after consumption must be deduped via DispatchItem hint"
    );

    hub.stop_instance("mock").await;
    intake.cancel();
    kernel.stop().await;
}
