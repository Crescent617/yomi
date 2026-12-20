use super::*;

use crate::channels::{ChannelEvent, DocCommentReplyLite};
use tokio_util::sync::CancellationToken;

// ── Mock adapter ───────────────────────────────────────────────────

struct CommentMockAdapter {
    detail: tokio::sync::Mutex<Option<DocCommentDetail>>,
    /// Scripted fetch outcomes consumed in order (the plain `detail`
    /// once drained) — exercises the read-lag retry.
    fetch_queue: tokio::sync::Mutex<std::collections::VecDeque<Option<DocCommentDetail>>>,
    fetch_error: tokio::sync::Mutex<bool>,
    /// `fetch_doc_comment` call count — the disabled-toggle test asserts
    /// the feature costs zero platform API calls when off.
    fetch_calls: tokio::sync::Mutex<usize>,
    /// Reactions fired: (`reply_id`, emoji).
    reactions: tokio::sync::Mutex<Vec<(String, String)>>,
    title: Option<String>,
}

impl CommentMockAdapter {
    fn new(detail: Option<DocCommentDetail>) -> Self {
        Self {
            detail: tokio::sync::Mutex::new(detail),
            fetch_queue: tokio::sync::Mutex::new(std::collections::VecDeque::new()),
            fetch_error: tokio::sync::Mutex::new(false),
            fetch_calls: tokio::sync::Mutex::new(0),
            reactions: tokio::sync::Mutex::new(Vec::new()),
            title: Some("2026 产品方案".to_string()),
        }
    }
}

#[async_trait::async_trait]
impl PlatformAdapter for CommentMockAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true // mock：不依赖真实网络，构造即就绪
    }

    async fn run_receiver(
        &self,
        _incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn send_message(
        &self,
        _external_chat_id: &str,
        _blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }

    async fn fetch_doc_title(&self, _file_token: &str, _file_type: &str) -> Option<String> {
        self.title.clone()
    }

    async fn fetch_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        _comment_id: &str,
    ) -> Result<Option<DocCommentDetail>, ChannelError> {
        if *self.fetch_error.lock().await {
            return Err(ChannelError::Platform("mock: comment fetch failed".into()));
        }
        *self.fetch_calls.lock().await += 1;
        if let Some(scripted) = self.fetch_queue.lock().await.pop_front() {
            return Ok(scripted);
        }
        Ok(self.detail.lock().await.clone())
    }

    async fn react_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        reply_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        self.reactions
            .lock()
            .await
            .push((reply_id.to_string(), emoji.to_string()));
        Ok(())
    }
}

fn lite(
    reply_id: &str,
    user_id: &str,
    create_time: i64,
    text: &str,
    is_from_bot: bool,
) -> DocCommentReplyLite {
    DocCommentReplyLite {
        reply_id: reply_id.to_string(),
        user_id: user_id.to_string(),
        create_time,
        text: text.to_string(),
        is_from_bot,
    }
}

fn detail_with_replies(replies: Vec<(&str, &str)>) -> DocCommentDetail {
    DocCommentDetail {
        is_whole: Some(false),
        quote: Some("被划词引用的原文段落".to_string()),
        replies: replies
            .into_iter()
            .enumerate()
            .map(|(i, (reply_id, text))| {
                lite(
                    reply_id,
                    "ou_commenter",
                    1_700_000_000 + i as i64,
                    text,
                    false,
                )
            })
            .collect(),
    }
}

fn notice() -> DocCommentNotice {
    DocCommentNotice {
        file_token: "doxcnABC123".to_string(),
        file_type: "docx".to_string(),
        comment_id: "7123456789".to_string(),
        reply_id: Some("r_2".to_string()),
        commenter_open_id: "ou_commenter".to_string(),
        is_mentioned: true,
        notice_type: "add_comment".to_string(),
        create_time: Some(1_700_000_000_000),
    }
}

fn feishu_config() -> ChannelConfig {
    ChannelConfig {
        name: "feishu".to_string(),
        enabled: true,
        platform: super::super::PlatformConfig::Feishu {
            app_id: "app".to_string(),
            app_secret: "secret".to_string(),
        },
        ..Default::default()
    }
}

async fn test_store() -> Arc<dyn crate::channels::ChannelStore> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    Arc::new(crate::channels::store::SqliteChannelStore::new(pool))
}

async fn handle_with_store(
    config: &ChannelConfig,
    store: &Arc<dyn crate::channels::ChannelStore>,
    adapter: &Arc<CommentMockAdapter>,
    notice: DocCommentNotice,
) -> mpsc::Receiver<super::super::hub::DispatchItem> {
    let (tx, rx) = mpsc::channel(1);
    let adapter: Arc<dyn PlatformAdapter> = adapter.clone();
    handle_doc_comment_added("feishu", config, store, &adapter, &tx, notice, None).await;
    rx
}

async fn handle(
    config: &ChannelConfig,
    adapter: &Arc<CommentMockAdapter>,
    notice: DocCommentNotice,
) -> mpsc::Receiver<super::super::hub::DispatchItem> {
    handle_with_store(config, &test_store().await, adapter, notice).await
}

// ── Policy ─────────────────────────────────────────────────────────

#[tokio::test]
async fn disabled_event_never_fetches_or_dispatches() {
    let mut config = feishu_config();
    config.disabled_events = vec!["doc_comment".to_string()];
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![(
        "r_1", "hi",
    )]))));
    let mut rx = handle(&config, &adapter, notice()).await;
    assert!(rx.try_recv().is_err(), "disabled feature must not dispatch");
    assert_eq!(
        *adapter.fetch_calls.lock().await,
        0,
        "disabled feature must cost zero platform API calls"
    );
}

#[tokio::test]
async fn non_add_notice_types_are_dropped() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![(
        "r_1", "hi",
    )]))));
    for notice_type in ["resolve_comment", "delete_comment", ""] {
        let mut n = notice();
        n.notice_type = notice_type.to_string();
        let mut rx = handle(&config, &adapter, n).await;
        assert!(rx.try_recv().is_err(), "{notice_type} must be dropped");
    }
}

#[tokio::test]
async fn non_mentioned_comment_is_dropped() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![(
        "r_1", "hi",
    )]))));
    let mut n = notice();
    n.is_mentioned = false;
    let mut rx = handle(&config, &adapter, n).await;
    assert!(rx.try_recv().is_err(), "non-mentioned must be dropped");
}

#[tokio::test]
async fn blocked_and_non_allowlisted_commenters_are_dropped() {
    let mut config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![(
        "r_1", "hi",
    )]))));

    config.blocked_users = vec!["ou_commenter".to_string()];
    let mut rx = handle(&config, &adapter, notice()).await;
    assert!(rx.try_recv().is_err(), "blocked user must be dropped");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        adapter.reactions.lock().await.is_empty(),
        "blocklist stays silent"
    );

    // Allowlist miss on an addressed comment: dropped with the soft deny
    // reaction (THANKS on Feishu — chat parity).
    config.blocked_users.clear();
    config.allowed_users = vec!["ou_someone_else".to_string()];
    let mut rx = handle(&config, &adapter, notice()).await;
    assert!(
        rx.try_recv().is_err(),
        "non-allowlisted user must be dropped"
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        *adapter.reactions.lock().await,
        vec![("r_2".to_string(), "THANKS".to_string())],
        "soft deny reaction on the triggering reply"
    );

    config.allowed_users = vec!["ou_commenter".to_string()];
    let mut rx = handle(&config, &adapter, notice()).await;
    assert!(rx.try_recv().is_ok(), "allowlisted user must pass");
}

#[tokio::test]
async fn deleted_comment_triggers_nothing() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(None));
    let mut rx = handle(&config, &adapter, notice()).await;
    assert!(rx.try_recv().is_err(), "deleted comment must be dropped");
}

#[tokio::test]
async fn retries_fetch_until_triggering_reply_is_visible() {
    let config = feishu_config();
    // First read lags (triggering r_2 absent), the retry sees it.
    let stale = detail_with_replies(vec![("r_1", "旧内容")]);
    let fresh = detail_with_replies(vec![("r_1", "旧内容"), ("r_2", "@bot 新内容")]);
    let adapter = Arc::new(CommentMockAdapter::new(None));
    {
        let mut q = adapter.fetch_queue.lock().await;
        q.push_back(Some(stale));
        q.push_back(Some(fresh));
    }
    let mut rx = handle(&config, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().expect("trigger dispatched");

    let ContentBlock::Text { text } = msg.content.last().expect("meta block") else {
        panic!("expected text block");
    };
    assert!(text.ends_with("@bot 新内容"), "{text}");
    assert_eq!(*adapter.fetch_calls.lock().await, 2, "one retry");
}

#[tokio::test]
async fn retries_fetch_until_is_whole_is_visible() {
    let config = feishu_config();
    // The triggering reply is readable at once, but batch_query lags
    // (is_whole unknown) — the session mapping must wait for it.
    let mut stale = detail_with_replies(vec![("r_2", "@bot 新内容")]);
    stale.is_whole = None;
    let mut fresh = detail_with_replies(vec![("r_2", "@bot 新内容")]);
    fresh.is_whole = Some(true);
    let adapter = Arc::new(CommentMockAdapter::new(None));
    {
        let mut q = adapter.fetch_queue.lock().await;
        q.push_back(Some(stale));
        q.push_back(Some(fresh));
    }
    let mut rx = handle(&config, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().expect("trigger dispatched");

    assert_eq!(*adapter.fetch_calls.lock().await, 2, "one retry for meta");
    assert_eq!(
        msg.doc_comment
            .as_ref()
            .expect("doc_comment set")
            .comment_id,
        super::super::WHOLE_COMMENT_ID,
        "whole comment's delivery target is the whole-doc sentinel"
    );
}

// Real time (not start_paused): sqlx pool connect trips PoolTimedOut
// under a paused clock — the bounded retries cost ~3.5s.
#[tokio::test]
async fn is_whole_staying_unknown_defaults_to_partial_target() {
    let config = feishu_config();
    // batch_query never catches up: the trigger still dispatches (better
    // than dropping) and the answer targets the triggering thread — the
    // majority case.
    let mut detail = detail_with_replies(vec![("r_2", "@bot 看看")]);
    detail.is_whole = None;
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail)));
    let mut rx = handle(&config, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().expect("trigger dispatched");

    assert_eq!(
        msg.doc_comment
            .as_ref()
            .expect("doc_comment set")
            .comment_id,
        "7123456789",
        "unknown is_whole targets the triggering comment thread"
    );
    assert_eq!(
        *adapter.fetch_calls.lock().await,
        4,
        "initial + bounded retries"
    );
}

#[tokio::test]
async fn whole_comment_targets_new_whole_comment() {
    let config = feishu_config();
    let mut detail = detail_with_replies(vec![("r_2", "@bot 看看全文")]);
    detail.is_whole = Some(true);
    detail.quote = None;
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail)));
    let mut rx = handle(&config, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().expect("trigger dispatched");

    // The delivery target carries the sentinel (answer as a new whole
    // comment) while the meta header keeps the real comment id.
    let dc = msg.doc_comment.as_ref().expect("doc_comment set");
    assert_eq!(dc.comment_id, super::super::WHOLE_COMMENT_ID);
    let ContentBlock::Text { text } = msg.content.last().expect("meta block") else {
        panic!("expected text block");
    };
    assert!(text.contains("[comment_id: 7123456789]"), "{text}");
}

// ── Ack reaction ───────────────────────────────────────────────────

#[tokio::test]
async fn accepted_comment_fires_ack_reaction_on_triggering_reply() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![(
        "r_2",
        "@bot 看看",
    )]))));
    let _rx = handle(&config, &adapter, notice()).await;
    // The ack is fired off a spawned task — yield briefly.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        *adapter.reactions.lock().await,
        vec![("r_2".to_string(), "OneSecond".to_string())]
    );
}

#[tokio::test]
async fn filtered_comment_fires_no_reaction() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![(
        "r_2", "hi",
    )]))));
    let mut n = notice();
    n.is_mentioned = false;
    let _rx = handle(&config, &adapter, n).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(adapter.reactions.lock().await.is_empty());
}

// ── Thread history ─────────────────────────────────────────────────

#[tokio::test]
async fn thread_history_excludes_bot_and_triggering_reply() {
    let config = feishu_config();
    let detail = DocCommentDetail {
        is_whole: Some(false),
        quote: None,
        replies: vec![
            lite("r_0", "ou_alice", 1_700_000_000, "早期讨论", false),
            lite("r_1", "ou_bot", 1_700_000_001, "bot 之前的回答", true),
            lite("r_2", "ou_commenter", 1_700_000_002, "@bot 看看", false),
        ],
    };
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail)));
    let mut rx = handle(&config, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().expect("trigger dispatched");

    assert_eq!(msg.content.len(), 2, "history block + meta block");
    let ContentBlock::Text { text: history } = &msg.content[0] else {
        panic!("expected history block");
    };
    assert!(history.starts_with("<comment_thread_history>"), "{history}");
    assert!(history.contains("ou_alice: 早期讨论"), "{history}");
    assert!(!history.contains("bot 之前的回答"), "bot replies excluded");
    assert!(!history.contains("看看"), "triggering reply excluded");
    // The meta block stays last.
    let ContentBlock::Text { text: meta } = &msg.content[1] else {
        panic!("expected meta block");
    };
    assert!(meta.contains("[doc: docx:doxcnABC123]"), "{meta}");
}

#[tokio::test]
async fn thread_history_cursor_dedups_across_triggers() {
    let config = feishu_config();
    let store = test_store().await;
    let detail = || DocCommentDetail {
        is_whole: Some(false),
        quote: None,
        replies: vec![
            lite("r_0", "ou_alice", 1_700_000_000, "早期讨论", false),
            lite("r_2", "ou_commenter", 1_700_000_002, "@bot 看看", false),
        ],
    };
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail())));
    let mut rx = handle_with_store(&config, &store, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().unwrap();
    assert_eq!(msg.content.len(), 2, "first trigger injects history");

    // Second trigger (same thread, nothing new): cursor covers r_0.
    *adapter.detail.lock().await = Some(detail());
    let mut rx = handle_with_store(&config, &store, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().unwrap();
    assert_eq!(msg.content.len(), 1, "second trigger injects no history");
}

#[tokio::test]
async fn command_trigger_skips_history_and_leaves_cursor_alone() {
    let config = feishu_config();
    let store = test_store().await;
    let adapter = Arc::new(CommentMockAdapter::new(None));
    // Command trigger: r_2 ("/info @bot"), with an older human reply r_0.
    // Normal trigger: r_3 later.
    {
        let mut q = adapter.fetch_queue.lock().await;
        q.push_back(Some(DocCommentDetail {
            is_whole: Some(false),
            quote: None,
            replies: vec![
                lite("r_0", "ou_alice", 1_700_000_000, "早期讨论", false),
                lite("r_2", "ou_commenter", 1_700_000_002, "/info @bot", false),
            ],
        }));
        q.push_back(Some(DocCommentDetail {
            is_whole: Some(false),
            quote: None,
            replies: vec![
                lite("r_0", "ou_alice", 1_700_000_000, "早期讨论", false),
                lite("r_2", "ou_commenter", 1_700_000_002, "/info @bot", false),
                lite("r_3", "ou_commenter", 1_700_000_003, "@bot 继续", false),
            ],
        }));
    }
    let mut rx = handle_with_store(&config, &store, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().unwrap();
    assert_eq!(msg.content.len(), 1, "command trigger injects no history");

    // The cursor was not advanced by the command: a following normal
    // trigger still sees the pre-command human discussion. Command texts
    // themselves are control-plane and excluded from history (chat rule).
    let mut n = notice();
    n.reply_id = Some("r_3".to_string());
    let mut rx = handle_with_store(&config, &store, &adapter, n).await;
    let (msg, ..) = rx.try_recv().unwrap();
    assert_eq!(msg.content.len(), 2, "history injected again");
    let ContentBlock::Text { text: history } = &msg.content[0] else {
        panic!("expected history block");
    };
    assert!(history.contains("早期讨论"), "{history}");
    assert!(
        !history.contains("/info"),
        "command lines excluded: {history}"
    );
}

// ── Accepted trigger ───────────────────────────────────────────────

#[tokio::test]
async fn accepted_comment_builds_meta_message() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![
        ("r_1", "第一条回复"),
        ("r_2", "@bot 这段改写一下"),
    ]))));
    let mut rx = handle(&config, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().expect("trigger dispatched");

    assert!(msg.is_mention);
    assert_eq!(msg.external_user_id, "ou_commenter");
    assert!(msg.external_chat_id.is_empty());
    assert!(!msg.is_group);
    // raw_text feeds the session title: the bare comment text, @bot stripped.
    assert_eq!(msg.raw_text.as_deref(), Some("这段改写一下"));
    let dc = msg.doc_comment.as_ref().expect("doc_comment set");
    assert_eq!(dc.file_token, "doxcnABC123");
    assert_eq!(dc.comment_id, "7123456789");

    let ContentBlock::Text { text } = msg.content.last().expect("meta block") else {
        panic!("expected text block");
    };
    assert!(text.contains("[platform: feishu]"), "{text}");
    assert!(text.contains("[doc: docx:doxcnABC123]"), "{text}");
    assert!(text.contains("[comment_id: 7123456789]"), "{text}");
    assert!(text.contains("[reply_id: r_2]"), "{text}");
    assert!(text.contains("[doc_title: 2026 产品方案]"), "{text}");
    assert!(text.contains("[from_user_id: ou_commenter]"), "{text}");
    // Partial comment: the quote rides as a quote line.
    assert!(text.contains("> 被划词引用的原文段落"), "{text}");
    // The triggering reply is r_2's, not the thread's last by default.
    assert!(text.ends_with("@bot 这段改写一下"), "{text}");
}

#[tokio::test]
async fn fetch_failure_injects_bare_meta_with_note() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(None));
    *adapter.fetch_error.lock().await = true;
    let mut rx = handle(&config, &adapter, notice()).await;
    let (msg, ..) = rx.try_recv().expect("bare trigger dispatched");

    assert!(msg.raw_text.is_none(), "no text → no title input");
    let ContentBlock::Text { text } = &msg.content[0] else {
        panic!("expected text block");
    };
    assert!(text.contains("[doc: docx:doxcnABC123]"), "{text}");
    assert!(text.contains("[failed to fetch comment content:"), "{text}");
    assert!(!text.contains('>'), "{text}");
}

// ── Assembly parts ─────────────────────────────────────────────────

#[test]
fn pick_triggering_reply_prefers_reply_id_over_latest() {
    let detail = detail_with_replies(vec![("r_1", "first"), ("r_2", "second"), ("r_3", "third")]);
    assert_eq!(pick_triggering_reply(&detail, Some("r_2")), "second");
    assert_eq!(pick_triggering_reply(&detail, Some("r_missing")), "third");
    assert_eq!(pick_triggering_reply(&detail, None), "third");
}

#[test]
fn assemble_message_without_quote_or_title() {
    let mut n = notice();
    n.reply_id = None;
    let text = assemble_message(&n, None, "hello", None, None);
    assert!(!text.contains("[doc_title:"), "{text}");
    assert!(!text.contains("[reply_id:"), "{text}");
    assert!(!text.contains('>'), "{text}");
    assert!(text.ends_with("hello"), "{text}");
}

// ── Chunking ───────────────────────────────────────────────────────

#[test]
fn chunk_text_splits_on_char_boundaries() {
    let text = "字".repeat(4001);
    let chunks = chunk_text(&text, COMMENT_REPLY_CHUNK_CHARS);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].chars().count(), 4000);
    assert_eq!(chunks[1].chars().count(), 1);
}

#[test]
fn chunk_text_prefers_newline_breaks() {
    let line = "a".repeat(100);
    let text = format!("{line}\n{line}\n{line}");
    let chunks = chunk_text(&text, 205);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0], format!("{line}\n{line}\n"));
    assert_eq!(chunks[1], line);
}

#[test]
fn chunk_text_edge_cases() {
    assert!(chunk_text("", 10).is_empty());
    assert_eq!(chunk_text("short", 10), vec!["short".to_string()]);
    // Exactly at the cap: one chunk.
    let exact = "x".repeat(10);
    assert_eq!(chunk_text(&exact, 10), vec![exact]);
}

#[tokio::test]
async fn accepted_comment_carries_dedup_hint_into_dispatch_item() {
    let config = feishu_config();
    let adapter = Arc::new(CommentMockAdapter::new(Some(detail_with_replies(vec![(
        "r_1", "hi",
    )]))));
    let store: Arc<dyn ChannelStore> = test_store().await;
    let adapter_dyn: Arc<dyn PlatformAdapter> = adapter;
    let (tx, mut rx) = mpsc::channel(1);
    let hint = crate::channels::dedup::DedupHint {
        key: "doc_comment:c_1:r_1".to_string(),
        ttl: None,
    };
    handle_doc_comment_added(
        "feishu",
        &config,
        &store,
        &adapter_dyn,
        &tx,
        notice(),
        Some(hint.clone()),
    )
    .await;
    let (msg, _gate, _watch, got_hint) = rx.try_recv().expect("comment dispatched");
    assert!(msg.doc_comment.is_some());
    assert!(msg.external_message_id.is_none());
    assert_eq!(got_hint, Some(hint));
}
