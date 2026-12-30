use super::*;

use crate::channels::{ChannelError, ChannelEvent};
use crate::types::ContentBlock;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

// ── Mock adapter ────────────────────────────────────────────────────

struct MockAdapter {
    cards: Mutex<Vec<(String, String, Option<String>)>>, // chat_id, json, anchor
    patches: Mutex<Vec<(String, String)>>,               // msg_id, json
    reactions_added: Mutex<Vec<(String, String)>>,       // msg_id, emoji
    reactions_removed: Mutex<Vec<(String, String)>>,     // msg_id, reaction_id
    content_msgs: Mutex<Vec<String>>,                    // sent content replies
    counter: AtomicUsize,
    fail_send_cards: std::sync::atomic::AtomicBool,
    send_card_returns_none: std::sync::atomic::AtomicBool,
    supports_cards: std::sync::atomic::AtomicBool,
    send_card_attempts: AtomicUsize,
    fail_patches: std::sync::atomic::AtomicBool,
    patch_attempts: AtomicUsize,
    /// M2 测试缝：置位后 `update_card` 挂起（PATCH 在飞），直到
    /// [`MockAdapter::open_patch_gate`]。
    gate_patches: std::sync::atomic::AtomicBool,
    patch_gate: tokio::sync::Notify,
}

impl MockAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cards: Mutex::new(Vec::new()),
            patches: Mutex::new(Vec::new()),
            reactions_added: Mutex::new(Vec::new()),
            reactions_removed: Mutex::new(Vec::new()),
            content_msgs: Mutex::new(Vec::new()),
            counter: AtomicUsize::new(0),
            fail_send_cards: std::sync::atomic::AtomicBool::new(false),
            send_card_returns_none: std::sync::atomic::AtomicBool::new(false),
            supports_cards: std::sync::atomic::AtomicBool::new(true),
            send_card_attempts: AtomicUsize::new(0),
            fail_patches: std::sync::atomic::AtomicBool::new(false),
            patch_attempts: AtomicUsize::new(0),
            gate_patches: std::sync::atomic::AtomicBool::new(false),
            patch_gate: tokio::sync::Notify::new(),
        })
    }

    /// Release a PATCH blocked by `gate_patches` (single shot).
    fn open_patch_gate(&self) {
        self.gate_patches.store(false, Ordering::Relaxed);
        self.patch_gate.notify_one();
    }
}

#[async_trait::async_trait]
impl PlatformAdapter for MockAdapter {
    fn supports_status_card(&self) -> bool {
        self.supports_cards.load(Ordering::Relaxed)
    }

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
        blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        let id = format!("content-{}", self.counter.fetch_add(1, Ordering::Relaxed));
        if let Some(ContentBlock::Text { text }) = blocks.first() {
            self.content_msgs.lock().await.push(text.clone());
        }
        Ok(Some(id))
    }

    async fn send_card(
        &self,
        external_chat_id: &str,
        card_json: &str,
        reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        self.send_card_attempts.fetch_add(1, Ordering::Relaxed);
        if self.fail_send_cards.load(Ordering::Relaxed) {
            return Err(ChannelError::Platform("mock send_card failure".into()));
        }
        if self.send_card_returns_none.load(Ordering::Relaxed) {
            return Ok(None);
        }
        self.cards.lock().await.push((
            external_chat_id.to_string(),
            card_json.to_string(),
            reply_msg_id.map(str::to_string),
        ));
        Ok(Some(format!(
            "card-{}",
            self.counter.fetch_add(1, Ordering::Relaxed)
        )))
    }

    async fn update_card(&self, message_id: &str, card_json: &str) -> Result<(), ChannelError> {
        self.patch_attempts.fetch_add(1, Ordering::Relaxed);
        if self.gate_patches.load(Ordering::Relaxed) {
            self.patch_gate.notified().await;
        }
        if self.fail_patches.load(Ordering::Relaxed) {
            return Err(ChannelError::Platform("mock patch failure".into()));
        }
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
    ) -> Result<Option<String>, ChannelError> {
        self.reactions_added
            .lock()
            .await
            .push((message_id.to_string(), emoji.to_string()));
        Ok(Some(format!(
            "reaction-{}",
            self.counter.fetch_add(1, Ordering::Relaxed)
        )))
    }

    async fn delete_reaction(
        &self,
        _external_chat_id: &str,
        message_id: &str,
        reaction_id: &str,
    ) -> Result<(), ChannelError> {
        self.reactions_removed
            .lock()
            .await
            .push((message_id.to_string(), reaction_id.to_string()));
        Ok(())
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

fn adapter_ref(mock: &Arc<MockAdapter>) -> Arc<dyn PlatformAdapter> {
    mock.clone()
}

fn sid() -> SessionId {
    SessionId::new()
}

fn running() -> Event {
    Event::Agent(AgentEvent::Lifecycle {
        state: AgentStatus::Running,
    })
}

fn stopped(reason: StopReason) -> Event {
    Event::Agent(AgentEvent::Lifecycle {
        state: AgentStatus::Stopped {
            reason,
            origin: None,
        },
    })
}

fn tool_start(name: &str) -> Event {
    tool_start_id("t1", name)
}

fn tool_start_id(tool_id: &str, name: &str) -> Event {
    Event::Tool(ToolEvent::Start {
        message_id: crate::types::MessageId::new(),
        tool_id: tool_id.to_string(),
        tool_name: name.to_string(),
        arguments: None,
    })
}

fn tool_end(name: &str, elapsed_ms: u64, is_error: bool) -> Event {
    tool_end_id("t1", name, elapsed_ms, is_error)
}

fn tool_end_id(tool_id: &str, name: &str, elapsed_ms: u64, is_error: bool) -> Event {
    Event::Tool(ToolEvent::End {
        message_id: crate::types::MessageId::new(),
        tool_id: tool_id.to_string(),
        tool_name: name.to_string(),
        content_blocks: vec![],
        elapsed_ms,
        is_error,
    })
}

fn header_title(card_json: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(card_json).unwrap();
    v["header"]["title"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn request() -> Event {
    Event::Model(ModelEvent::Request {
        message_id: crate::types::MessageId::new(),
        message_count: 1,
    })
}

fn compacting(active: bool) -> Event {
    Event::Model(ModelEvent::Compacting { active })
}

fn compacted(summary: &str, is_error: bool) -> Event {
    Event::Model(ModelEvent::Compacted {
        summary: summary.to_string(),
        is_error,
    })
}

fn text_chunk(text: &str) -> Event {
    Event::Model(ModelEvent::Chunk {
        message_id: crate::types::MessageId::new(),
        content: crate::event::ContentChunk::Text(text.to_string()),
    })
}

fn thinking_chunk(text: &str) -> Event {
    Event::Model(ModelEvent::Chunk {
        message_id: crate::types::MessageId::new(),
        content: crate::event::ContentChunk::Thinking {
            thinking: text.to_string(),
            signature: None,
        },
    })
}

// ── Lifecycle ───────────────────────────────────────────────────────

#[tokio::test]
async fn card_materializes_on_running_and_never_twice() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // The first Running materializes the card with the current anchor;
    // repeat Running events (Running fires per turn) open no new cards.
    for _ in 0..3 {
        tracker
            .handle_event(&adapter, &sid, "chat-1", Some("msg-1"), &running())
            .await;
    }
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, "chat-1");
    assert_eq!(cards[0].2.as_deref(), Some("msg-1"));
    assert!(cards[0].1.contains("blue"));
    drop(cards);

    // Tool starts do not open new cards either.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1);
}

#[tokio::test]
async fn no_tool_run_settles_card_in_place_and_sends_no_reactions() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker.record_receipt(&sid, "user-msg-1".into());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Completed {
                finish_reason: None,
            }),
        )
        .await;

    // The card materialized at Running is settled in place (a freeze —
    // the mid-run post keeps the reply from morphing); no new message,
    // no reactions — and the receipts are cleared.
    assert_eq!(mock.cards.lock().await.len(), 1);
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("✅ **Done**"));
    drop(patches);
    assert!(mock.reactions_added.lock().await.is_empty());
    assert!(!tracker.has_mid_run_posts(&sid));
}

#[tokio::test]
async fn card_reopens_after_settle() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Completed {
                finish_reason: None,
            }),
        )
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("read"))
        .await;

    assert_eq!(mock.cards.lock().await.len(), 2);
}

// ── Patching & throttling ───────────────────────────────────────────

#[tokio::test]
async fn tool_events_patch_card_with_stats() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end("bash", 2300, false),
        )
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("read"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_end("read", 100, true))
        .await;

    let patches = mock.patches.lock().await;
    // Every tool event PATCHes at ZERO interval: start1, end1, start2,
    // end2 (the Running event sent the card instead).
    assert_eq!(patches.len(), 4);
    let last = &patches[3].1;
    // Tool totals are no longer titled (traffic segments carry the cost
    // shape); the failed counter still is.
    assert!(last.contains("🙀 1"), "failed summary: {last}");
    // The title drops back to a thinking title after the tool ends.
    assert!(
        super::THINKING_TITLES.iter().any(|t| last.contains(t)),
        "title: {last}"
    );
    // The live trace shows the finished tool with elapsed and the failed
    // one with the error icon.
    assert!(last.contains("🟢 **bash** · 2s"), "trace: {last}");
    assert!(last.contains("🙀 **read**"), "trace: {last}");
    // …and the moment it finished, bash WAS the current step.
    assert!(
        patches[1].1.contains("🟢 **bash** · 2s"),
        "then-current: {}",
        patches[1].1
    );
    assert_eq!(mock.cards.lock().await.len(), 1);
}

#[tokio::test]
async fn refresh_stale_patches_frozen_card() {
    // A huge patch interval suppresses event-driven PATCHes: after the
    // tool starts the card would stay frozen without the heartbeat.
    let tracker = ObsTracker::with_patch_interval(Duration::from_hours(1));
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    assert_eq!(mock.patches.lock().await.len(), 0);

    // The heartbeat refreshes the frozen card, showing the in-flight tool.
    tracker.refresh_stale(Duration::ZERO).await;
    {
        let patches = mock.patches.lock().await;
        assert_eq!(patches.len(), 1);
        assert!(patches[0].1.contains("bash"), "patch: {}", patches[0].1);
    }

    // A just-refreshed card is not stale: a huge threshold suppresses it.
    tracker.refresh_stale(Duration::from_hours(1)).await;
    assert_eq!(mock.patches.lock().await.len(), 1);
}

#[tokio::test]
async fn refresh_stale_ignores_settled_card() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Completed {
                finish_reason: None,
            }),
        )
        .await;
    let before = mock.patches.lock().await.len() + mock.cards.lock().await.len();

    // The settled run left the states map: the heartbeat finds nothing.
    tracker.refresh_stale(Duration::ZERO).await;
    let after = mock.patches.lock().await.len() + mock.cards.lock().await.len();
    assert_eq!(before, after);
}

#[tokio::test]
async fn refresh_stale_breaker_trips_after_consecutive_patch_failures() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    assert_eq!(mock.patch_attempts.load(Ordering::Relaxed), 1);

    // Two consecutive failures, then a success resets the counter.
    mock.fail_patches.store(true, Ordering::Relaxed);
    tracker.refresh_stale(Duration::ZERO).await;
    tracker.refresh_stale(Duration::ZERO).await;
    mock.fail_patches.store(false, Ordering::Relaxed);
    tracker.refresh_stale(Duration::ZERO).await;
    assert_eq!(mock.patch_attempts.load(Ordering::Relaxed), 4);

    // LIMIT consecutive failures trip the breaker: later heartbeats
    // don't even attempt the PATCH.
    mock.fail_patches.store(true, Ordering::Relaxed);
    for _ in 0..super::PATCH_FAILURE_LIMIT {
        tracker.refresh_stale(Duration::ZERO).await;
    }
    let attempts = mock.patch_attempts.load(Ordering::Relaxed);
    assert_eq!(attempts, 4 + super::PATCH_FAILURE_LIMIT as usize);
    tracker.refresh_stale(Duration::ZERO).await;
    assert_eq!(mock.patch_attempts.load(Ordering::Relaxed), attempts);
}

#[tokio::test]
async fn event_driven_patch_failures_trip_breaker_and_probe_recovers() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(mock.patch_attempts.load(Ordering::Relaxed), 0);

    // Event-driven PATCH failures trip the breaker too (previously only
    // heartbeat failures counted, so a deleted card was patched forever
    // while events kept arriving faster than the heartbeat threshold).
    mock.fail_patches.store(true, Ordering::Relaxed);
    for i in 0..super::PATCH_FAILURE_LIMIT {
        tracker
            .handle_event(
                &adapter,
                &sid,
                "chat-1",
                None,
                &tool_start_id(&format!("t{i}"), "bash"),
            )
            .await;
    }
    assert_eq!(
        mock.patch_attempts.load(Ordering::Relaxed),
        super::PATCH_FAILURE_LIMIT as usize
    );
    assert_eq!(
        tracker.states.get(&sid).unwrap().patch_failures,
        super::PATCH_FAILURE_LIMIT
    );
    assert!(
        !tracker.states.get(&sid).unwrap().send_failed,
        "breaker counter must not touch materialize's send_failed flag"
    );

    // Heartbeats stay silent while paused.
    tracker.refresh_stale(Duration::ZERO).await;
    assert_eq!(
        mock.patch_attempts.load(Ordering::Relaxed),
        super::PATCH_FAILURE_LIMIT as usize
    );

    // 熔断期事件驱动 PATCH 同样受 60s 探测间隔节流：窗口内的到达不再
    // 发 PATCH（持续失败只会把平台限流窗口顶满）；窗口过后的一次成功
    // 探测重置熔断、恢复心跳。
    mock.fail_patches.store(false, Ordering::Relaxed);
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_id("t-probe", "grep"),
        )
        .await;
    assert_eq!(
        tracker.states.get(&sid).unwrap().patch_failures,
        super::PATCH_FAILURE_LIMIT,
        "probe inside the paused window is throttled away"
    );

    // 越过探测间隔后的事件恢复探活：成功重置熔断计数。
    tracker.states.get_mut(&sid).unwrap().last_patch_at =
        Instant::now() - super::PAUSED_PROBE_INTERVAL - Duration::from_millis(1);
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_id("t-probe-2", "grep"),
        )
        .await;
    assert_eq!(tracker.states.get(&sid).unwrap().patch_failures, 0);

    let before = mock.patch_attempts.load(Ordering::Relaxed);
    tracker.refresh_stale(Duration::ZERO).await;
    assert_eq!(mock.patch_attempts.load(Ordering::Relaxed), before + 1);
}

#[tokio::test]
async fn patch_is_throttled_within_interval() {
    let tracker = ObsTracker::with_patch_interval(Duration::from_hours(1));
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end("bash", 100, false),
        )
        .await;

    assert_eq!(mock.patches.lock().await.len(), 0);
    // Card was still materialized by the tool start (send is not a PATCH).
    assert_eq!(mock.cards.lock().await.len(), 1);
}

#[tokio::test]
async fn title_reflects_thinking_typing_and_tool_states() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("hi"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &thinking_chunk("hmm"))
        .await;

    // The card opens at Running (placeholder); patches track tool and
    // request/chunk phases.
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 4);
    assert!(patches[0].1.contains("🐹 Bash"), "tool: {}", patches[0].1);
    assert!(
        super::THINKING_TITLES
            .iter()
            .any(|t| patches[1].1.contains(t)),
        "request: {}",
        patches[1].1
    );
    assert!(
        super::TYPING_TITLES
            .iter()
            .any(|t| patches[2].1.contains(t)),
        "text chunk: {}",
        patches[2].1
    );
    assert!(
        super::THINKING_TITLES
            .iter()
            .any(|t| patches[3].1.contains(t)),
        "thinking chunk: {}",
        patches[3].1
    );
}

// ── Settlement ──────────────────────────────────────────────────────

#[tokio::test]
async fn settle_completed_freezes_card_and_sends_no_reactions() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker.record_receipt(&sid, "user-msg-1".into());
    tracker.record_receipt(&sid, "user-msg-2".into());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Completed {
                finish_reason: None,
            }),
        )
        .await;

    // Terminal card (last patch — the tool start patched first): green + done.
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 2);
    let terminal = &patches.last().unwrap().1;
    let card: serde_json::Value = serde_json::from_str(terminal).unwrap();
    assert!(
        card.get("header").is_none(),
        "terminal receipt has no header"
    );
    assert!(terminal.contains("✅ **Done**"));
    drop(patches);

    // No reactions at settlement; receipts cleared.
    assert!(mock.reactions_added.lock().await.is_empty());
    assert!(!tracker.has_mid_run_posts(&sid));
}

#[tokio::test]
async fn settle_cancelled_freezes_card_and_sends_no_reactions() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker.record_receipt(&sid, "user-msg-1".into());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Cancelled {
                operation: Some("streaming".to_string()),
            }),
        )
        .await;

    let patches = mock.patches.lock().await;
    assert!(patches[0].1.contains("collapsible_panel"));
    assert!(patches[0].1.contains("⏹ **Stopped**"));
    drop(patches);

    assert!(mock.reactions_added.lock().await.is_empty());
    assert!(!tracker.has_mid_run_posts(&sid));
}

#[tokio::test]
async fn settle_failed_shows_error_summary() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Failed {
                error: "provider exploded".to_string(),
            }),
        )
        .await;

    let patches = mock.patches.lock().await;
    let card: serde_json::Value = serde_json::from_str(&patches[0].1).unwrap();
    assert!(
        card.get("header").is_none(),
        "terminal receipt has no header"
    );
    assert!(patches[0].1.contains("🙀 **Failed**"));
    assert!(patches[0].1.contains("provider exploded"));
}

#[tokio::test]
async fn failed_settle_without_tools_patches_terminal_card() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // Run fails before any tool call: the card (materialized at Running)
    // is PATCHed into the red terminal card so the user gets an
    // explanation, not just a SOB.
    tracker
        .handle_event(&adapter, &sid, "chat-1", Some("msg-1"), &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Failed {
                error: "provider exploded".to_string(),
            }),
        )
        .await;

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, "chat-1");
    assert_eq!(cards[0].2.as_deref(), Some("msg-1"));
    drop(cards);
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    let card: serde_json::Value = serde_json::from_str(&patches[0].1).unwrap();
    assert!(
        card.get("header").is_none(),
        "terminal receipt has no header"
    );
    assert!(patches[0].1.contains("🙀 **Failed**"));
    assert!(patches[0].1.contains("provider exploded"));
}

#[tokio::test]
async fn error_event_updates_phase_but_never_settles() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Error {
                phase: crate::event::ErrorPhase::Streaming,
                error: "rate limited\nprovider: anthropic\n  retry later".to_string(),
                is_recoverable: false,
            }),
        )
        .await;

    // The error phase rides the last patch (the tool start patched first):
    // header title carries only the phase label, and the header subtitle
    // surfaces the error detail (replacing the running-tool summary).
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 2);
    let last = &patches.last().unwrap().1;
    assert_eq!(header_title(last), "⚠️ Error");
    assert_eq!(find_tag(&header_of(last), "⏱ "), Some(("⏱ 0s", "grey")));
    let h = header_of(last);
    let subtitle = h["subtitle"]["content"].as_str().unwrap_or("");
    assert!(
        subtitle.starts_with("rate limited"),
        "error detail in header subtitle: {h}"
    );
    assert!(
        !subtitle.contains('\n'),
        "subtitle must be single-line (detail flattened): {subtitle:?}"
    );
    assert!(last.contains("rate limited"), "detail in body: {last}");
    assert!(last.contains("act_stop"), "must not settle: {patches:?}");
}

#[tokio::test]
async fn retrying_phase_shows_delay_in_title_and_reason_in_panel() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 2,
                max_attempts: 20,
                reason: "HTTP error 429".to_string(),
                wait_ms: 34_000,
            }),
        )
        .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert_eq!(header_title(&patches[0].1), "🔁 Retrying 2/20 in 34s");
    // The retry reason stays in the panel — only the error phase may take
    // over the header subtitle.
    let sub = header_of(&patches[0].1)["subtitle"].clone();
    assert!(
        !sub.to_string().contains("HTTP error 429"),
        "retry reason must not leak into header subtitle: {sub}"
    );
    assert!(
        patches[0].1.contains("HTTP error 429"),
        "detail: {}",
        patches[0].1
    );
    drop(patches);

    // Old events without a wait render without the delay.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 3,
                max_attempts: 20,
                reason: "HTTP error 502".to_string(),
                wait_ms: 0,
            }),
        )
        .await;
    {
        let patches = mock.patches.lock().await;
        let last = &patches.last().unwrap().1;
        assert_eq!(header_title(last), "🔁 Retrying 3/20");
        assert!(last.contains("HTTP error 502"), "detail: {last}");
        assert!(!last.contains(" in "), "no delay: {last}");
    }

    // Once normal streaming resumes, the stale retry detail leaves the panel.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("recovered"))
        .await;
    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    assert!(!last.contains("HTTP error 502"), "detail cleared: {last}");
}

#[tokio::test]
async fn retry_stage_bypasses_throttle_and_survives_next_attempt_request() {
    // Production throttle (3s) and production event order inside the retry
    // loop (`agent.rs::handle_streaming_with_retry`): materialize → Error →
    // Retrying → backoff sleep → `handle_streaming` re-emits `Request` at the
    // start of the next attempt → fails again → next Retrying.
    let tracker = ObsTracker::with_patch_interval(Duration::from_secs(3));
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Error {
                phase: crate::event::ErrorPhase::Streaming,
                error: "HTTP error 429 SENTINEL_429".to_string(),
                is_recoverable: true,
            }),
        )
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 1,
                max_attempts: 20,
                reason: "HTTP error 429 SENTINEL_429".to_string(),
                wait_ms: 3_500,
            }),
        )
        .await;

    // Despite materializing microseconds ago, Retrying PATCHes immediately;
    // the recoverable Error right before it only updates state (no transient
    // "⚠️ Error" flash PATCH).
    {
        let patches = mock.patches.lock().await;
        assert_eq!(
            patches.len(),
            1,
            "single immediate Retrying PATCH, no Error flash: {patches:?}"
        );
        let last = &patches.last().unwrap().1;
        assert_eq!(header_title(last), "🔁 Retrying 1/20 in 4s");
        assert!(last.contains("SENTINEL_429"), "reason in panel: {last}");
    }

    // Next attempt's `Request` (emitted right as backoff sleep ends) must not
    // wipe the retry stage before chunks arrive.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker.refresh_stale(Duration::ZERO).await;
    {
        let patches = mock.patches.lock().await;
        let last = &patches.last().unwrap().1;
        assert_eq!(
            header_title(last),
            "🔁 Retrying 1/20 in 4s",
            "Request during retry keeps stage: {last}"
        );
        assert!(last.contains("SENTINEL_429"), "detail kept: {last}");
    }

    // Second failure's attempt-count label also bypasses the throttle even
    // though the previous PATCH just went out.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Error {
                phase: crate::event::ErrorPhase::Streaming,
                error: "HTTP error 429 SECOND_REASON".to_string(),
                is_recoverable: true,
            }),
        )
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 2,
                max_attempts: 20,
                reason: "HTTP error 429 SECOND_REASON".to_string(),
                wait_ms: 3_200,
            }),
        )
        .await;
    {
        let patches = mock.patches.lock().await;
        let last = &patches.last().unwrap().1;
        assert_eq!(header_title(last), "🔁 Retrying 2/20 in 4s");
        assert!(last.contains("SECOND_REASON"), "detail: {last}");
        assert!(
            !last.contains("SENTINEL_429"),
            "old detail replaced: {last}"
        );
    }

    // Real output switches to Typing and clears the retry detail.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("ok"))
        .await;
    tracker.refresh_stale(Duration::ZERO).await;
    {
        let patches = mock.patches.lock().await;
        let last = &patches.last().unwrap().1;
        let t = header_title(last);
        let base = t.split(" · ").next().unwrap_or("");
        assert!(
            super::TYPING_TITLES.contains(&base),
            "typing title after recovery: {last}"
        );
        assert!(!last.contains("SECOND_REASON"), "detail cleared: {last}");
    }
}

#[tokio::test]
async fn model_end_clears_stage_label_before_next_turn_request() {
    let tracker = ObsTracker::with_patch_interval(Duration::from_secs(3));
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 1,
                max_attempts: 20,
                reason: "HTTP error 429".to_string(),
                wait_ms: 1_000,
            }),
        )
        .await;
    // Retry attempt starts (Request) and completes with no text chunks
    // (e.g. tool-call-only response); then the next turn starts (Request).
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &end_without_text())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker.refresh_stale(Duration::ZERO).await;

    let patches = mock.patches.lock().await;
    let title = header_title(&patches.last().unwrap().1);
    let base = title.split(" · ").next().unwrap_or("");
    assert!(
        super::THINKING_TITLES.contains(&base),
        "stage cleared by End, next Request returns to Thinking: {title}"
    );
    assert!(!patches.last().unwrap().1.contains("HTTP error 429"));
}

#[tokio::test]
async fn fallback_title_hides_model_names_detail_in_panel() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Model(ModelEvent::Fallback {
                message_id: crate::types::MessageId::new(),
                from: "secret-model-a".to_string(),
                to: "secret-model-b".to_string(),
            }),
        )
        .await;

    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    assert_eq!(header_title(last), "↪️ Fallback");
    assert!(
        last.contains("secret-model-a → secret-model-b"),
        "detail: {last}"
    );
}

#[tokio::test]
async fn concurrent_tools_keep_busy_tool_in_title_until_all_end() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_id("t1", "shell"),
        )
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start_id("t2", "read"))
        .await;

    {
        let patches = mock.patches.lock().await;
        let title = header_title(&patches.last().unwrap().1);
        assert_eq!(title, "🐹 Read 等 2 个…", "two tools: {title}");
    }

    // Fast `read` finishes while `shell` is still running: must stay on the
    // busy tool instead of flipping back to Thinking.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end_id("t2", "read", 100, false),
        )
        .await;
    {
        let patches = mock.patches.lock().await;
        let title = header_title(&patches.last().unwrap().1);
        assert_eq!(title, "🐹 Shell…", "shell still running: {title}");
    }

    // Last running tool ends → back to Thinking.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end_id("t1", "shell", 500, false),
        )
        .await;
    {
        let patches = mock.patches.lock().await;
        let title = header_title(&patches.last().unwrap().1);
        let base = title.split(" · ").next().unwrap_or("");
        assert!(
            super::THINKING_TITLES.iter().any(|t| *t == base),
            "thinking: {title}"
        );
    }

    // Stray unclosed tool entries never leak across a new model request:
    // a subsequent Start sees only itself (without `clear()` it would
    // count the leftover `t3` and render "Grep 等 2 个").
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_id("t3", "shell"),
        )
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    {
        let patches = mock.patches.lock().await;
        let title = header_title(&patches.last().unwrap().1);
        let base = title.split(" · ").next().unwrap_or("");
        assert!(
            super::THINKING_TITLES.iter().any(|t| *t == base),
            "request resets: {title}"
        );
    }
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start_id("t4", "grep"))
        .await;
    let patches = mock.patches.lock().await;
    let title = header_title(&patches.last().unwrap().1);
    assert_eq!(
        title, "🐹 Grep…",
        "running_tools cleared on request: {title}"
    );
}

#[test]
fn tool_phase_caps_long_tool_name_and_drops_blank_detail() {
    match super::tool_phase(&[("t".to_string(), "X".repeat(40))]) {
        Phase::Tool(name) => {
            assert_eq!(name.chars().count(), 32, "capped tool name: {name}");
            assert!(name.ends_with('…'));
        }
        _ => panic!("expected tool phase"),
    }

    // Blank detail behaves as absent: no empty grey row, placeholder stays.
    let mut s = ObsCardState::new(MockAdapter::new(), "chat-1", None);
    s.set_phase(
        Phase::Text("🔁 Retrying 1/20".to_string()),
        Some("   ".to_string()),
    );
    assert!(s.status_detail.is_none());
    let card = render_running(&s, &SessionId::new());
    assert!(!card.contains("<font color='grey'></font>"), "{card}");
    assert!(super::IDLE_PLACEHOLDERS.iter().any(|p| card.contains(p)));
}

// ── Watchdog ────────────────────────────────────────────────────────

#[tokio::test]
async fn watchdog_settles_dead_session_card_and_clears_receipts() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker.record_receipt(&sid, "user-msg-1".into());
    tracker.record_receipt(&sid, "user-msg-2".into());
    assert!(tracker.has_mid_run_posts(&sid));
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    // Session's agent is gone (crash / lost Stopped).
    tracker.sweep_dead_sessions(|_| false).await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("⏰ **Timed out**"));
    drop(patches);

    // Timeout settle sends no reactions and clears the run's receipts (so a
    // later run is not misdetected as having mid-run posts).
    assert_eq!(mock.reactions_added.lock().await.len(), 0);
    assert!(!tracker.has_mid_run_posts(&sid));
}

#[tokio::test]
async fn watchdog_settles_contentless_card_as_timed_out() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // Card materialized at Running but no tool ever started → the
    // watchdog settles the placeholder card as timed out.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1);
    tracker.sweep_dead_sessions(|_| false).await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("⏰ **Timed out**"));
}

#[tokio::test]
async fn watchdog_keeps_card_while_session_alive() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    // A live session (e.g. mid long-running tool call) is never settled,
    // no matter how quiet the event stream is.
    tracker.sweep_dead_sessions(|_| true).await;
    assert!(tracker.states.contains_key(&sid));
    assert!(mock.patches.lock().await.is_empty());
}

// ── Standalone compact (`/compact` outside a run) ───────────────────

#[tokio::test]
async fn compact_settle_patch_failure_sends_result_card_fallback() {
    for (summary, is_error, needle) in [
        ("Compacted 42 messages", false, "✅ **Compacted**"),
        ("Compaction failed: boom", true, "🙀 **Compaction failed**"),
    ] {
        let tracker = ObsTracker::new();
        let mock = MockAdapter::new();
        let sid = sid();
        let adapter = adapter_ref(&mock);

        tracker
            .handle_event(&adapter, &sid, "chat-1", Some("msg-1"), &compacting(true))
            .await;
        assert_eq!(
            mock.cards.lock().await.len(),
            1,
            "compact card materialized"
        );

        // In-place settle PATCH fails: since /compact suppresses its text
        // ack when the card covers feedback, the result must land as a new
        // card instead of leaving 📦 Compacting context… forever.
        mock.fail_patches.store(true, Ordering::Relaxed);
        tracker
            .handle_event(
                &adapter,
                &sid,
                "chat-1",
                None,
                &compacted(summary, is_error),
            )
            .await;

        let cards = mock.cards.lock().await;
        assert_eq!(cards.len(), 2, "fallback result card sent: {cards:?}");
        assert!(cards[1].1.contains(needle), "body: {}", cards[1].1);
        assert!(cards[1].1.contains(summary), "summary: {}", cards[1].1);
        assert_eq!(cards[1].2.as_deref(), Some("msg-1"), "anchor preserved");
        assert_eq!(
            mock.patches.lock().await.len(),
            0,
            "failed patch not recorded"
        );
        assert!(mock.reactions_added.lock().await.is_empty());
    }
}

#[tokio::test]
async fn settle_without_reply_patch_failure_sends_terminal_card_fallback() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    drive_materialized_run(&tracker, &mock, &sid).await;
    mock.fail_patches.store(true, Ordering::Relaxed);

    // Watchdog timeout with no buffered reply: nothing for the caller to
    // flush, so the tracker itself must deliver the terminal receipt as a
    // new card rather than returning unsettled(None).
    let outcome = tracker.handle_timeout(&sid, None).await;
    assert!(outcome.unsettled.is_none());
    assert!(outcome.message_id.is_some(), "fallback card delivered");

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 2, "terminal card sent as new message");
    assert!(
        cards[1].1.contains("⏰ **Timed out**"),
        "receipt: {}",
        cards[1].1
    );
    let v: serde_json::Value = serde_json::from_str(&cards[1].1).unwrap();
    assert!(v.get("header").is_none(), "terminal card has no header");
    assert!(
        mock.reactions_added.lock().await.is_empty(),
        "new message notifies by itself — no settle reaction"
    );
}

#[tokio::test]
async fn settle_patch_failure_retries_terminal_patch_in_background() {
    let tracker = ObsTracker::with_terminal_patch_retry_delays(vec![Duration::from_millis(50)]);
    let mock = MockAdapter::new();
    let sid = sid();
    tracker.record_user_msg(&sid, "user-msg-1".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    mock.fail_patches.store(true, Ordering::Relaxed);

    // 终态 morph PATCH 撞限流（飞书 230020 类瞬时错误）：回复交回
    // 调用方走新消息，旧卡由后台重试补终态，不永停"运行中"。
    let outcome = tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("the final answer")),
        )
        .await;
    assert!(
        outcome.unsettled.is_some(),
        "reply handed back for the caller to flush"
    );
    assert!(
        mock.patches.lock().await.is_empty(),
        "failed settle patch not recorded"
    );

    // 限流解除 → 重试落地终态渲染到旧卡。
    mock.fail_patches.store(false, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let patches = mock.patches.lock().await;
    assert_eq!(
        patches.len(),
        1,
        "terminal retry patched the old card: {patches:?}"
    );
    assert!(
        patches[0].1.contains("✅ **Done**"),
        "terminal render: {}",
        patches[0].1
    );
}

#[tokio::test]
async fn paused_breaker_throttles_event_driven_probes() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let adapter = adapter_ref(&mock);
    let sid = sid();
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    mock.fail_patches.store(true, Ordering::Relaxed);

    // 连败 3 次触发熔断后，事件驱动 PATCH 不再按节流间隔续刷——否则
    // 探活会把平台限流窗口顶满（2026-12-23 实机：进度卡每 3s 刷新触发
    // 飞书 230020，收尾终态 PATCH 同窗口被拒）。熔断期探测降到 1/min：
    // 窗口内继续灌事件，PATCH 次数必须停在熔断点。
    for _ in 0..8 {
        tracker
            .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("more"))
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        mock.patch_attempts.load(Ordering::Relaxed),
        PATCH_FAILURE_LIMIT as usize,
        "no probing past the breaker within the paused window"
    );
}

#[tokio::test]
async fn freeze_patch_failure_retries_terminal_patch_in_background() {
    let tracker = ObsTracker::with_terminal_patch_retry_delays(vec![Duration::from_millis(50)]);
    let mock = MockAdapter::new();
    let sid = sid();
    tracker.record_receipt(&sid, "mid-run".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    mock.fail_patches.store(true, Ordering::Relaxed);

    // 冻结 PATCH 撞限流：后台重试把旧卡补成终态收据。
    tracker
        .freeze_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            false,
        )
        .await;
    assert!(
        mock.patches.lock().await.is_empty(),
        "failed freeze patch not recorded"
    );

    mock.fail_patches.store(false, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let patches = mock.patches.lock().await;
    assert_eq!(
        patches.len(),
        1,
        "terminal retry patched the frozen card: {patches:?}"
    );
    assert!(patches[0].1.contains("✅ **Done**"));
}

#[tokio::test]
async fn compact_settle_patch_failure_retries_old_card_in_background() {
    let tracker = ObsTracker::with_terminal_patch_retry_delays(vec![Duration::from_millis(50)]);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);
    tracker
        .handle_event(&adapter, &sid, "chat-1", Some("msg-1"), &compacting(true))
        .await;
    mock.fail_patches.store(true, Ordering::Relaxed);

    // PATCH 失败：结果回执卡已另行补发（两张终态卡并存是有意设计），
    // 旧卡靠后台重试收面。
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compacted 42 messages", false),
        )
        .await;
    assert_eq!(
        mock.cards.lock().await.len(),
        2,
        "fallback result card sent"
    );
    assert!(mock.patches.lock().await.is_empty());

    mock.fail_patches.store(false, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let patches = mock.patches.lock().await;
    assert_eq!(
        patches.len(),
        1,
        "terminal retry patched the old compact card: {patches:?}"
    );
    assert!(patches[0].1.contains("✅ **Compacted**"));
}

#[tokio::test]
async fn standalone_compact_materializes_and_settles_on_compacted() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // No run bracket: the compact materializes its own card immediately.
    tracker
        .handle_event(&adapter, &sid, "chat-1", Some("msg-1"), &compacting(true))
        .await;
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, "chat-1");
    assert_eq!(cards[0].2.as_deref(), Some("msg-1"));
    assert!(cards[0].1.contains("📦 Compacting context…"));
    drop(cards);

    // `Compacting { active: false }` does not settle — the outcome event
    // follows it.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(false))
        .await;
    assert!(tracker.has_state(&sid));
    assert!(mock.patches.lock().await.is_empty());

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compacted 42 messages", false),
        )
        .await;
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    let terminal = &patches[0].1;
    let card: serde_json::Value = serde_json::from_str(terminal).unwrap();
    assert!(
        card.get("header").is_none(),
        "compact receipt has no header: {terminal}"
    );
    assert!(terminal.contains("✅ **Compacted** — ⏱"));
    assert!(terminal.contains("Compacted 42 messages"));
    drop(patches);

    // Settled: state gone, no reactions (the card's own send notified).
    assert!(!tracker.has_state(&sid));
    assert!(mock.reactions_added.lock().await.is_empty());
}

#[tokio::test]
async fn standalone_compact_failure_settles_with_error() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(true))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(false))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compaction failed: rate limited", true),
        )
        .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("🙀 **Compaction failed**"));
    assert!(patches[0].1.contains("**Error**"));
    assert!(patches[0].1.contains("rate limited"));
    drop(patches);
    assert!(!tracker.has_state(&sid));
}

#[tokio::test]
async fn standalone_compact_failure_without_card_sends_explanation() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // The materialize send fails (API down) — no card this compact.
    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(true))
        .await;
    assert!(mock.cards.lock().await.is_empty());
    mock.fail_send_cards.store(false, Ordering::Relaxed);

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compaction failed: boom", true),
        )
        .await;
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert!(cards[0].1.contains("🙀 **Compaction failed**"));
    drop(cards);
    assert!(!tracker.has_state(&sid));
}

#[tokio::test]
async fn standalone_compact_success_without_card_sends_nothing() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(true))
        .await;
    mock.fail_send_cards.store(false, Ordering::Relaxed);

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compacted 3 messages", false),
        )
        .await;
    assert!(mock.cards.lock().await.is_empty());
    assert!(!tracker.has_state(&sid));
}

#[tokio::test]
async fn mid_run_compact_only_flips_phase_and_ignores_compacted() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // A live run owns the card; an (auto) compact mid-run only flips its
    // phase and never settles it.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(true))
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1);
    let patches = mock.patches.lock().await;
    assert!(patches.last().unwrap().1.contains("📦 Compacting context…"));
    drop(patches);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(false))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compacted 10 messages", false),
        )
        .await;

    // Still live: no terminal settle, and the run settles normally later.
    assert!(tracker.has_state(&sid));
    let patches = mock.patches.lock().await;
    assert!(!patches.iter().any(|(_, c)| c.contains("**Compacted**")));
    drop(patches);

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Completed {
                finish_reason: None,
            }),
        )
        .await;
    let patches = mock.patches.lock().await;
    assert!(patches.last().unwrap().1.contains("✅ **Done**"));
    assert!(!tracker.has_state(&sid));
}

#[tokio::test]
async fn terminal_receipt_title_matches_live_segments() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // Live run with model/usage/failure: the settled receipt's trace
    // title must render the very same segments the live card showed
    // (only expand differs; the ~-marked ↓ estimate is live-only, real
    // usage renders identically on both).
    tracker.set_model(&sid, "k3-hs".to_string());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_end("bash", 100, true))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &end_without_text())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &token_usage_event(12_345, 200_000),
        )
        .await;

    let patches = mock.patches.lock().await;
    let live = patches.last().unwrap().1.clone();
    assert!(
        live.contains("🐾 0s · 💬 1 · 10.0k↑ · 2.3k↓ · 🙀 1 · k3-hs · 6%"),
        "live title: {live}"
    );
    drop(patches);

    tracker
        .freeze_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            true,
        )
        .await;
    let patches = mock.patches.lock().await;
    let terminal = &patches.last().unwrap().1;
    assert!(
        terminal.contains("🐾 0s · 💬 1 · 10.0k↑ · 2.3k↓ · 🙀 1 · k3-hs · 6%"),
        "terminal title matches live: {terminal}"
    );
}

#[tokio::test]
async fn compacting_inactive_without_state_is_noop() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(false))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compacted 1 messages", false),
        )
        .await;
    assert!(mock.cards.lock().await.is_empty());
    assert!(mock.patches.lock().await.is_empty());
    assert!(!tracker.has_state(&sid));
}

#[tokio::test]
async fn cancelled_compact_settles_via_generic_stopped_path() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // /stop mid-compact: the agent emits Stopped{Cancelled} (operation
    // cancelled), which settles the compact-only card through the generic
    // forwarder path as ⏹; the trailing Compacted is a no-op.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(true))
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1);

    let outcome = tracker
        .handle_stopped(
            &sid,
            &StopReason::Cancelled {
                operation: Some("compaction".to_string()),
            },
            None,
        )
        .await;
    assert!(outcome.unsettled.is_none());
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("⏹ **Stopped**"));
    drop(patches);
    assert!(!tracker.has_state(&sid));
    // Cancelled runs never react.
    assert!(mock.reactions_added.lock().await.is_empty());

    // The trailing Compacted finds no state — no second settle.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compaction was cancelled", true),
        )
        .await;
    assert_eq!(mock.patches.lock().await.len(), 1);
    assert!(mock.cards.lock().await.len() == 1);
}

#[tokio::test]
async fn compact_settle_leaves_receipts_for_the_next_run() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // A message posted mid-compact is the next run's trigger — its
    // receipt must survive the compact's settlement (that run still
    // needs it for the morph/split decision).
    tracker.record_receipt(&sid, "user-msg-1".into());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(true))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &compacted("Compacted 5 messages", false),
        )
        .await;
    assert!(tracker.has_mid_run_posts(&sid));

    // The follow-up run opens a fresh card on the same session.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(mock.cards.lock().await.len(), 2);
}

// ── Render helpers ──────────────────────────────────────────────────

#[test]
fn fmt_elapsed_human_readable() {
    assert_eq!(fmt_elapsed(Duration::from_secs(45)), "45s");
    assert_eq!(fmt_elapsed(Duration::from_secs(72)), "1m12s");
    assert_eq!(
        fmt_elapsed(Duration::from_hours(1) + Duration::from_mins(2)),
        "1h2m"
    );
}

#[test]
fn humanize_tool_name_camelizes() {
    assert_eq!(humanize_tool_name("post_message"), "PostMessage");
    assert_eq!(humanize_tool_name("bash"), "Bash");
    assert_eq!(humanize_tool_name("send_message"), "SendMessage");
    assert_eq!(humanize_tool_name("_multi__seg_"), "MultiSeg");
}

#[test]
fn token_footer_formats_compact() {
    assert_eq!(fmt_tokens(999), "999");
    assert_eq!(fmt_tokens(12_345), "12.3k");
    assert_eq!(fmt_tokens(200_000), "200.0k");
    assert_eq!(fmt_tokens(999_999), "1000.0k");
    assert_eq!(fmt_tokens(1_234_567), "1.2m");
    assert_eq!(fmt_tokens(200_000_000), "200.0m");
}

#[test]
fn card_json_uses_default_width_layout() {
    let s = ObsCardState::new(adapter_ref(&MockAdapter::new()), "chat-1", None);
    let card = card_json_elements(
        &s,
        &[serde_json::json!({ "tag": "markdown", "text_size": "notation", "content": "⏱ 0s" })],
    );
    let v: serde_json::Value = serde_json::from_str(&card).unwrap();
    // No width_mode override: the card uses the platform default width
    // (600px, matching the reply card), not the narrow compact layout.
    assert!(v["config"]["width_mode"].is_null());
    assert_eq!(v["header"]["padding"], "4px 12px 4px 12px");
    assert_eq!(v["body"]["padding"], "8px 12px 8px 12px");
    let elements = v["body"]["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0]["tag"], "markdown");
    assert_eq!(elements[0]["text_size"], "notation");
}

#[tokio::test]
async fn token_usage_adds_footer() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &token_usage_event(12_345, 200_000),
        )
        .await;

    // Tokens merged into the trace panel's title (last patch — the tool
    // start patched first); the live card has no separate top stats line.
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 2);
    let last = &patches.last().unwrap().1;
    assert!(last.contains("6%"), "{last}");
}

// ── Live output estimate ────────────────────────────────────────────

fn tool_call_delta(args_delta: &str) -> Event {
    Event::Model(ModelEvent::ToolCallDelta {
        message_id: crate::types::MessageId::new(),
        tool_id: "t1".to_string(),
        tool_name: "bash".to_string(),
        arguments_delta: args_delta.to_string(),
    })
}

fn token_usage_event(total_tokens: u32, context_window: u32) -> Event {
    Event::Model(ModelEvent::TokenUsage {
        message_id: crate::types::MessageId::new(),
        prompt_tokens: 10_000,
        completion_tokens: 2_345,
        total_tokens,
        context_window,
    })
}

#[test]
fn out_estimate_ratios() {
    let mut s = ObsCardState::new(adapter_ref(&MockAdapter::new()), "chat-1", None);
    assert_eq!(s.out_estimate(), 0);
    s.out_text_bytes = 400; // ≈4 bytes/token → 100
    assert_eq!(s.out_estimate(), 100);
    s.out_json_bytes = 200; // ≈2 bytes/token → +100
    assert_eq!(s.out_estimate(), 200);

    // Folding moves the in-flight estimate into the run total.
    s.fold_out_estimate();
    assert_eq!(s.current_out_estimate(), 0);
    assert_eq!(s.out_estimate(), 200);
    // ...and further streaming adds on top.
    s.out_text_bytes = 40;
    assert_eq!(s.out_estimate(), 210);
}

#[tokio::test]
async fn thinking_only_stream_shows_estimate_on_placeholder_card() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;

    // Bare placeholder while nothing has streamed (no lone timer).
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    // The header always carries the elapsed tag; the bare-placeholder
    // rule targets the body: no lone stats line before anything streamed.
    let v: serde_json::Value = serde_json::from_str(&last).unwrap();
    let body = v["body"].to_string();
    assert!(!body.contains("⏱"), "bare placeholder body: {body}");
    assert!(!last.contains('↓'), "no estimate yet: {last}");
    drop(patches);

    // Thinking-only stream: the placeholder card gains stats + estimate.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &thinking_chunk(&"x".repeat(400)),
        )
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("⏱"), "stats joined the placeholder: {last}");
    assert!(last.contains("~100↓"), "live estimate: {last}");
    assert!(!last.contains('%'), "no real usage yet: {last}");
}

#[tokio::test]
async fn retried_request_discards_failed_attempt_estimate() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &text_chunk(&"x".repeat(400)),
        )
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("~100↓"), "first attempt: {last}");
    drop(patches);

    // Stream fails; the retry re-fires Request and the failed attempt's
    // bytes are discarded — never folded, never double-counted.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(!last.contains('↓'), "discarded at retry: {last}");
    drop(patches);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk(&"y".repeat(40)))
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("~10↓"), "restarted from zero: {last}");
    assert!(!last.contains("~110↓"), "no double count: {last}");
}

#[tokio::test]
async fn tool_call_deltas_count_toward_estimate() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_call_delta(&"a".repeat(200)),
        )
        .await;

    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("~100↓"), "json estimate: {last}");
}

#[tokio::test]
async fn estimate_accumulates_across_the_run() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk(&"y".repeat(40)))
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("~10↓"), "estimate while streaming: {last}");
    drop(patches);

    // Response ends: the estimate folds into the run total — it persists
    // through tool execution instead of vanishing.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &end_with_text("done"))
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("~10↓"), "folded at end: {last}");
    drop(patches);

    // Next request: the run total carries over, new streaming adds on
    // top, real ctx rides along.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &token_usage_event(12_345, 200_000),
        )
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk(&"z".repeat(40)))
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("6%"), "real usage: {last}");
    // Real total (2_345) plus the in-flight estimate (~10) ride one ↓
    // segment; the folded estimate was zeroed when real usage landed.
    assert!(last.contains("2.4k↓"), "real + in-flight estimate: {last}");
}

// ── Last tool & whisper ─────────────────────────────────────────────

fn tool_start_with_args(name: &str, args: &str) -> Event {
    Event::Tool(ToolEvent::Start {
        message_id: crate::types::MessageId::new(),
        tool_id: "t1".to_string(),
        tool_name: name.to_string(),
        arguments: Some(args.to_string()),
    })
}

fn end_with_text(text: &str) -> Event {
    Event::Model(ModelEvent::End {
        message_id: crate::types::MessageId::new(),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
    })
}

/// A tool-call-only turn: the model response completed without any text.
fn end_without_text() -> Event {
    Event::Model(ModelEvent::End {
        message_id: crate::types::MessageId::new(),
        content: vec![],
    })
}

#[tokio::test]
async fn fresh_card_shows_placeholder_until_first_content() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // The card materializes at Running with no tools and no text yet.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert!(
        super::IDLE_PLACEHOLDERS
            .iter()
            .any(|p| cards[0].1.contains(p)),
        "fresh card shows a placeholder: {}",
        cards[0].1
    );
    drop(cards);

    // First tool start: the placeholder is gone, the trace takes over.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap();
    assert!(
        !super::IDLE_PLACEHOLDERS.iter().any(|p| last.1.contains(p)),
        "placeholder replaced by trace: {}",
        last.1
    );
}

#[tokio::test]
async fn running_card_shows_live_trace() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_with_args("shell", r#"{"command":"cargo test -p kernel"}"#),
        )
        .await;

    // The card materialized at Running; the tool start PATCH carries the
    // trace: the tool shows as running (⏳) with its arg summary inline.
    assert_eq!(mock.cards.lock().await.len(), 1);
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0]
        .1
        .contains("⏳ **shell** · `cargo test -p kernel`"));
    drop(patches);

    // Tool end flips the line to 🟢 with the elapsed time.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end("shell", 65_000, false),
        )
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().expect("a patch after tool end");
    assert!(last
        .1
        .contains("🟢 **shell** · `cargo test -p kernel` · 1m05s"));
}

#[tokio::test]
async fn model_stashed_before_running_lands_on_card() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // The forwarder sets the model at the run's first Running, before the
    // state exists — it must reach the materialized card's stats line.
    tracker.set_model(&sid, "nova-2".to_string());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    assert!(
        last.contains("nova-2"),
        "stats line carries the model: {last}"
    );
}

#[tokio::test]
async fn set_model_on_live_state_updates_in_place() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    // Late set (state already live): the next PATCH picks the model up.
    tracker.set_model(&sid, "k2".to_string());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    assert!(last.contains("k2"), "live update: {last}");
}

#[tokio::test]
async fn stats_line_omits_model_when_unknown() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    let patches = mock.patches.lock().await;
    let body: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    // The stats line rides the trace panel's title now (no top-level stats).
    let stats = body["body"]["elements"][0]["header"]["title"]["content"]
        .as_str()
        .unwrap();
    // No model, no tokens, no completed steps yet: the title is bare
    // elapsed (tool totals are not shown since the traffic redesign).
    assert_eq!(stats, "🐾 0s", "stats: {stats}");
    // Title carries no grey wrapper (notation size alone de-emphasizes it).
    assert_eq!(stats.matches("<font").count(), 0, "stats: {stats}");
}

#[tokio::test]
async fn whisper_accumulates_streamed_text_and_clears_on_request() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("Let me "))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &text_chunk("run the tests."),
        )
        .await;

    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    assert!(
        last.contains("Let me run the tests."),
        "streaming text rides the card: {last}"
    );
    drop(patches);

    // A new model request clears the whisper for the next turn.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    assert!(!last.contains("run the tests"), "whisper cleared: {last}");
}

#[tokio::test]
async fn whisper_self_heals_from_end_text() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    // No chunks at all (e.g. lost on the bus): the completed text still
    // lands in the trace as a narration (full text is authoritative).
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &end_with_text("Full answer."),
        )
        .await;

    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    assert!(last.contains("Full answer."), "patch: {last}");
}

#[tokio::test]
async fn completed_text_renders_flattened_head_capped_narration() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &end_with_text(&format!("line one\nline two\n{}", "x".repeat(200))),
        )
        .await;

    let patches = mock.patches.lock().await;
    let last = &patches.last().unwrap().1;
    // Narration renders as a full-size text block (newlines kept, not the
    // old flattened 💬 snippet) — and exactly once (the whisper cleared
    // instead of duplicating it).
    assert!(last.contains("line one\\nline two"), "narration: {last}");
    assert_eq!(last.matches("line one").count(), 1, "shown once: {last}");
}

#[tokio::test]
async fn terminal_card_freezes_without_whisper() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("working on it"))
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &stopped(StopReason::Completed {
                finish_reason: None,
            }),
        )
        .await;

    let patches = mock.patches.lock().await;
    let terminal = &patches.last().unwrap().1;
    assert!(terminal.contains("✅ **Done**"));
    assert!(!terminal.contains("💬"), "terminal drops the whisper");
    // …while the stats line survives on the receipt (tool totals are no
    // longer titled since the traffic redesign).
    assert!(terminal.contains("⏱ 0s"), "stats line: {terminal}");
    assert!(terminal.contains("collapsible_panel"), "{terminal}");
    assert!(terminal.contains("⏳ **bash**"), "{terminal}");
}

#[tokio::test]
async fn trace_inline_arg_summary_is_capped() {
    // Collect text from top-level elements and any nested collapsible panel
    // (the live trace now lives inside one).
    fn collect(e: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(c) = e["content"].as_str() {
            out.push(c.to_string());
        }
        if let Some(inner) = e["elements"].as_array() {
            for i in inner {
                collect(i, out);
            }
        }
    }
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    let long_command = format!(r#"{{"command":"{}"}}"#, "x".repeat(300));
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_with_args("shell", &long_command),
        )
        .await;

    let patches = mock.patches.lock().await;
    let body: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    let mut parts = Vec::new();
    for e in body["body"]["elements"].as_array().unwrap() {
        collect(e, &mut parts);
    }
    let content = parts.join("\n");
    // Long args stay on one truncated inline line (ARG_SUMMARY_MAX_CHARS + ellipsis).
    let tool_line = content
        .lines()
        .find(|l| l.starts_with('⏳'))
        .expect("trace tool line");
    assert!(tool_line.ends_with("…`"), "line: {tool_line}");
    assert!(tool_line.chars().count() <= 140, "line: {tool_line}");
    assert!(!content.lines().any(|l| l.starts_with('↳')));
}

#[tokio::test]
async fn whisper_line_is_capped_at_status_max_chars() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    // Streamed chunks feed the live whisper (tail kept, capped).
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &text_chunk(&"y".repeat(3000)),
        )
        .await;

    let patches = mock.patches.lock().await;
    let body: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    // Live content rides inside the collapsible panel (humans see it
    // expanded; reading bots strip it) — the streaming text is the last
    // body element, tail-capped with a marker.
    let panel = &body["body"]["elements"][0];
    assert_eq!(panel["tag"], "collapsible_panel");
    let els = panel["elements"].as_array().unwrap();
    let text = els.last().unwrap()["content"].as_str().unwrap();
    // Buffer cap == panel cap (2400): the streamed tail renders whole,
    // and the byte beyond the buffer never appears.
    assert_eq!(
        text,
        "y".repeat(reply::PANEL_TEXT_MAX_CHARS),
        "tail: {text}"
    );
    assert!(!text.contains("已截断"), "whole buffer fits: {text}");

    // 隐私不变量：whisper/trace/stats 全部收进面板——顶层没有 markdown
    // 元素（读取路径只取顶层 markdown，面板整体被剥离，其他 bot 读不到
    // 任何暂态内容）。Stop 按钮行（column_set）是唯一例外：只含空
    // markdown + 按钮，无暂态内容（sid 是标识符非凭证——`/stop` 命令
    // 本就无门槛，与 mailbox 卡按钮携带 sid 的既有模式相同）。
    let top = body["body"]["elements"].as_array().unwrap();
    assert!(
        top.iter()
            .all(|e| e["tag"] == "collapsible_panel" || e["tag"] == "column_set"),
        "live content must not leak into top-level markdown: {top:?}"
    );
    drop(patches);

    // Multi-line output keeps line breaks inside the grey wrapper.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("alpha\nbeta"))
        .await;
    let patches = mock.patches.lock().await;
    let body: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    let els = body["body"]["elements"][0]["elements"].as_array().unwrap();
    let content = els.last().unwrap()["content"].as_str().unwrap();
    assert!(content.contains("alpha\nbeta"), "newline kept: {content}");
}

// ── Morph settlement (one message per run) ──────────────────────────

fn reply_with(text: &str) -> crate::channels::reply::FinalReply {
    // 长度依赖：回复卡正文选择取"最后一段 + 比它长的最早段"。
    // 传入文本短于 "intermediate thought"(20B) → 两段正文形态；
    // 传入更长 → 单段正文（首段收进过程面板）。
    let mut buf = crate::channels::reply::RunReplyBuffer::new();
    buf.record_model_end("intermediate thought");
    buf.record_tool_start("t1", "shell", Some(r#"{"command":"cargo test"}"#));
    buf.record_tool_end("t1", 1200, false);
    buf.record_model_end(text);
    buf.into_reply()
}

#[tokio::test]
async fn stopped_morphs_status_card_into_final_reply() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("the final answer")),
        )
        .await;

    // No new message: the status card is PATCHed into the reply.
    assert_eq!(mock.cards.lock().await.len(), 1);
    let patches = mock.patches.lock().await;
    let morphed: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    assert!(morphed["header"].is_null(), "no header after morph");
    let elements = morphed["body"]["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 4);
    assert_eq!(elements[0]["content"], "intermediate thought");
    assert_eq!(elements[1]["tag"], "hr");
    assert_eq!(elements[2]["content"], "the final answer");
    // Both texts were promoted to the body; the trace panel is the classic
    // folded tool panel.
    assert_eq!(elements[3]["tag"], "collapsible_panel");
    assert_eq!(elements[3]["expanded"], false);
    let tools = elements[3]["elements"][0]["content"].as_str().unwrap();
    assert!(tools.contains("🟢 **shell** · `cargo test`"));
}

#[tokio::test]
async fn stopped_morphs_status_card_into_single_body_reply() {
    // Final text longer than the intermediate one: single body text (no
    // hr divider), the intermediate text moves to the process panel.
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with(
                "the final answer, deliberately longer than the intermediate",
            )),
        )
        .await;

    assert_eq!(mock.cards.lock().await.len(), 1);
    let patches = mock.patches.lock().await;
    let morphed: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    let elements = morphed["body"]["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 2, "single body + trace panel");
    assert_eq!(
        elements[0]["content"],
        "the final answer, deliberately longer than the intermediate"
    );
    let panel = &elements[1];
    assert_eq!(panel["tag"], "collapsible_panel");
    let body = panel["elements"].as_array().unwrap();
    let tags: Vec<&str> = body.iter().map(|e| e["tag"].as_str().unwrap()).collect();
    assert_eq!(tags, ["markdown", "collapsible_panel"]);
    assert_eq!(body[0]["content"], "intermediate thought");
}

#[tokio::test]
async fn stopped_without_card_sends_reply_as_new_message() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // The status-card send failed at Running → no card to morph; the
    // reply falls back to a new message.
    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(mock.cards.lock().await.len(), 0);
    mock.fail_send_cards.store(false, Ordering::Relaxed);

    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("plain answer")),
        )
        .await;

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    let card: serde_json::Value = serde_json::from_str(&cards[0].1).unwrap();
    assert!(card["header"].is_null());
    let elements = card["body"]["elements"].as_array().unwrap();
    assert_eq!(elements[0]["content"], "intermediate thought");
    assert_eq!(elements[1]["tag"], "hr");
    assert_eq!(elements[2]["content"], "plain answer");
    assert!(mock.patches.lock().await.is_empty());
}

#[tokio::test]
async fn stopped_failed_shows_error_notice_in_content() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Failed {
                error: "provider exploded".to_string(),
            },
            Some(reply_with("partial answer")),
        )
        .await;

    let patches = mock.patches.lock().await;
    let morphed: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    assert!(morphed["header"].is_null(), "no red header after morph");
    let elements = morphed["body"]["elements"].as_array().unwrap();
    assert_eq!(elements[0]["content"], "🙀 **Error**  provider exploded");
    assert_eq!(elements[1]["content"], "intermediate thought");
    assert_eq!(elements[2]["tag"], "hr");
    assert_eq!(elements[3]["content"], "partial answer");
}

#[tokio::test]
async fn stopped_failed_without_card_sends_notice_card() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // The status-card send failed at Running → no card to settle; the
    // failure must still be explained as a new notice card.
    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    mock.fail_send_cards.store(false, Ordering::Relaxed);

    tracker
        .handle_stopped(
            &sid,
            &StopReason::Failed {
                error: "stream died".to_string(),
            },
            None,
        )
        .await;

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1);
    assert!(cards[0].1.contains("stream died"));
}

#[tokio::test]
async fn timeout_morphs_card_and_late_stopped_clears_receipts() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker.record_receipt(&sid, "user-msg-1".into());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    // Watchdog fires first (agent crash): card morphs with a timeout notice;
    // receipts are cleared by the timeout settle.
    tracker
        .handle_timeout(&sid, Some(reply_with("partial output")))
        .await;
    let patches = mock.patches.lock().await;
    let morphed: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    let elements = morphed["body"]["elements"].as_array().unwrap();
    assert_eq!(elements[0]["content"], "⏰ Session lost (timed out)");
    assert_eq!(elements[1]["content"], "intermediate thought");
    assert_eq!(elements[2]["tag"], "hr");
    assert_eq!(elements[3]["content"], "partial output");
    assert!(!tracker.has_mid_run_posts(&sid), "cleared by timeout");
    tracker.record_receipt(&sid, "mid-run".into());
    drop(patches);

    // The late real `Stopped` clears the receipts; no reactions are sent.
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            None,
        )
        .await;
    assert!(mock.reactions_added.lock().await.is_empty());
    assert!(!tracker.has_mid_run_posts(&sid));
}

#[tokio::test]
async fn first_text_chunk_patches_card_without_tools() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", Some("msg-1"), &running())
        .await;
    assert_eq!(
        mock.cards.lock().await.len(),
        1,
        "Running materializes the card"
    );

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            Some("msg-1"),
            &text_chunk("Hello"),
        )
        .await;
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1, "first text patches the card");
    assert!(patches[0].1.contains("Hello"));
    assert!(super::TYPING_TITLES
        .iter()
        .any(|t| patches[0].1.contains(t)));
    drop(patches);

    // The run then morphs that very card into the final reply.
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("Hello, done.")),
        )
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1, "no extra message");
    let patches = mock.patches.lock().await;
    let morphed: serde_json::Value = serde_json::from_str(&patches.last().unwrap().1).unwrap();
    let elements = morphed["body"]["elements"].as_array().unwrap();
    assert_eq!(elements[0]["content"], "intermediate thought");
    assert_eq!(elements[1]["tag"], "hr");
    assert_eq!(elements[2]["content"], "Hello, done.");
}

#[tokio::test]
async fn thinking_chunk_keeps_thinking_title_without_leaking_content() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &thinking_chunk("hmm"))
        .await;
    // The thinking chunk patches the (already materialized) card with a
    // thinking title — reasoning models can think for a long time.
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(super::THINKING_TITLES
        .iter()
        .any(|t| patches[0].1.contains(t)));
    // Thinking content itself is never rendered (internal reasoning).
    assert!(!patches[0].1.contains("hmm"));
    assert!(!patches[0].1.contains("💬"));
}

#[tokio::test]
async fn tool_start_updates_are_throttled_uniformly() {
    // Huge patch interval: no throttled PATCH may fire — tool starts mutate
    // state only; the tool title rides the next regular render (the card
    // materialized at Running shows the placeholder until then).
    let tracker = ObsTracker::with_patch_interval(Duration::from_hours(1));
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1, "Running materializes");
    assert!(
        super::IDLE_PLACEHOLDERS
            .iter()
            .any(|p| cards[0].1.contains(p)),
        "creation render shows the placeholder: {}",
        cards[0].1
    );
    drop(cards);

    // Tool starts inside the throttle window do NOT PATCH.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("read"))
        .await;
    assert_eq!(mock.patches.lock().await.len(), 0, "uniform throttling");
}

#[test]
fn mid_run_posts_detection_uses_receipts() {
    let tracker = ObsTracker::new();
    let sid = sid();
    // Receipts hold only messages posted while the agent was running (run
    // triggers are never recorded), so any receipt means mid-run posts.
    assert!(!tracker.has_mid_run_posts(&sid));
    tracker.record_receipt(&sid, "mid-run".into());
    assert!(tracker.has_mid_run_posts(&sid));
}

// ── Settle fallback & materialize failure ───────────────────────────

#[tokio::test]
async fn settle_returns_reply_when_no_run_state() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    // No `Running` ever tracked (event lost): the settle must hand the
    // reply back so the caller can fall back to a plain send.
    let returned = tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("the answer")),
        )
        .await;
    assert!(returned.unsettled.is_some(), "no state → reply handed back");
    assert!(mock.cards.lock().await.is_empty());
    assert!(mock.patches.lock().await.is_empty());
}

#[tokio::test]
async fn settle_returns_reply_when_settle_send_fails() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // State exists but the card never materialized (send fails throughout).
    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    let returned = tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("the answer")),
        )
        .await;
    assert!(
        returned.unsettled.is_some(),
        "settle send failed → reply handed back"
    );
}

#[tokio::test]
async fn materialize_send_failure_disables_retries_for_the_run() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);
    mock.fail_send_cards.store(true, Ordering::Relaxed);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("read"))
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("hi"))
        .await;

    // Exactly one materialize attempt despite several triggers — no storm
    // against a struggling API endpoint.
    assert_eq!(mock.send_card_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(mock.cards.lock().await.len(), 0);
}

#[test]
fn random_title_picks_from_the_list() {
    for _ in 0..50 {
        let title = super::random_title(super::THINKING_TITLES);
        assert!(super::THINKING_TITLES.contains(&title));
    }
    // Over 100 draws we are effectively guaranteed to see more than one
    // distinct title ((1/6)^100 chance of flaking).
    let distinct: std::collections::HashSet<_> = (0..100)
        .map(|_| super::random_title(super::THINKING_TITLES))
        .collect();
    assert!(distinct.len() > 1);
}

#[tokio::test]
async fn stats_line_shows_steps_after_first_model_end() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    // No completed model response yet (the tool-start patch): no steps
    // (tool totals are not shown since the traffic redesign).
    let patches = mock.patches.lock().await;
    let first = patches[0].1.clone();
    assert!(!first.contains("💬"), "no steps yet: {first}");
    drop(patches);

    // First completed model response: the stats line gains a step.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &end_with_text("done one"))
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("💬 1"), "one step: {last}");
    drop(patches);

    // The in-progress text of the next turn is not a step yet.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &text_chunk("drafting"))
        .await;
    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("💬 1"), "still one step: {last}");
}

#[tokio::test]
async fn stats_line_counts_textless_model_end_as_step() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    // Tool-call-only turn: the model response carried no text — the step
    // count tracks model ends, not completed texts.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &end_without_text())
        .await;

    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(
        last.contains("💬 1"),
        "tool-call-only turn is a step: {last}"
    );
}

// ── Settle reaction (completion signal for silent card settles) ─────

/// Drive a run far enough to materialize the status card (Running sends
/// it; the tool start gives the card some content).
async fn drive_materialized_run(tracker: &ObsTracker, mock: &Arc<MockAdapter>, sid: &SessionId) {
    let adapter = adapter_ref(mock);
    tracker
        .handle_event(&adapter, sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, sid, "chat-1", None, &tool_start("bash"))
        .await;
}

#[tokio::test]
async fn settle_morph_reacts_done_on_latest_user_message() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("the final answer")),
        )
        .await;

    // The card morphed in place (silent) — the reaction is the only
    // completion signal.
    assert_eq!(mock.patches.lock().await.len(), 1);
    let reactions = mock.reactions_added.lock().await;
    assert_eq!(
        reactions.as_slice(),
        [("user-msg-1".to_string(), "DONE".to_string())]
    );
}

#[tokio::test]
async fn settle_failed_reacts_sob() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Failed {
                error: "provider exploded".to_string(),
            },
            Some(reply_with("partial answer")),
        )
        .await;

    let reactions = mock.reactions_added.lock().await;
    assert_eq!(
        reactions.as_slice(),
        [("user-msg-1".to_string(), "SOB".to_string())]
    );
}

#[tokio::test]
async fn settle_timeout_reacts_sob() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_timeout(&sid, Some(reply_with("partial output")))
        .await;

    let reactions = mock.reactions_added.lock().await;
    assert_eq!(
        reactions.as_slice(),
        [("user-msg-1".to_string(), "SOB".to_string())]
    );
}

#[tokio::test]
async fn settle_cancelled_sends_no_reaction() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Cancelled {
                operation: Some("streaming".to_string()),
            },
            Some(reply_with("partial answer")),
        )
        .await;

    // The user stopped the run themselves — the card still morphs, but no
    // completion signal is needed.
    assert_eq!(mock.patches.lock().await.len(), 1);
    assert!(mock.reactions_added.lock().await.is_empty());
}

#[tokio::test]
async fn settle_shutdown_marks_card_and_sends_sleep_reaction() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Shutdown,
            Some(reply_with("partial answer")),
        )
        .await;

    // The daemon went down mid-run — the user did NOT stop it, so the
    // morphed card carries an explicit notice and a 💤 settle reaction.
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("Interrupted by daemon shutdown"));
    drop(patches);
    let reactions = mock.reactions_added.lock().await;
    assert_eq!(reactions.len(), 1);
    assert_eq!(reactions[0].0, "user-msg-1");
    assert_eq!(reactions[0].1, "SLEEP");
}

#[tokio::test]
async fn settle_with_mid_run_posts_sends_no_reaction() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    // A mid-run post means the reply lands as a NEW message below it —
    // that message notifies by itself.
    tracker.record_receipt(&sid, "mid-run".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            None,
        )
        .await;

    assert!(mock.reactions_added.lock().await.is_empty());
}

// ── Mid-run split freeze ────────────────────────────────────────────

#[tokio::test]
async fn freeze_stopped_patches_terminal_receipt_without_trace() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_receipt(&sid, "mid-run".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    // keep_trace = false: the reply message carries the trace, so the
    // frozen card is a stats-only receipt.
    tracker
        .freeze_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            false,
        )
        .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1, "frozen in place");
    let card: serde_json::Value = serde_json::from_str(&patches[0].1).unwrap();
    assert!(
        card.get("header").is_none(),
        "terminal receipt has no header"
    );
    assert!(patches[0].1.contains("✅ **Done**"));
    assert!(
        !patches[0].1.contains("collapsible_panel"),
        "stats-only receipt: {patches:?}"
    );
    drop(patches);
    // Receipts cleared; the reply message notifies by itself — no reaction.
    assert!(!tracker.has_mid_run_posts(&sid));
    assert!(mock.reactions_added.lock().await.is_empty());
}

#[tokio::test]
async fn freeze_stopped_keep_trace_true_keeps_panel() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .freeze_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            true,
        )
        .await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("✅ **Done**"));
    assert!(
        patches[0].1.contains("collapsible_panel") && patches[0].1.contains("🐾"),
        "no reply to carry the trace — the card keeps it: {patches:?}"
    );
}

#[tokio::test]
async fn freeze_stopped_failed_without_card_sends_terminal_card() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // The status card never materialized (send failed).
    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    mock.fail_send_cards.store(false, Ordering::Relaxed);
    // A tool ran during the run — the trace has an entry to show.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;

    // A failure still gets its explanation as a NEW terminal card, trace
    // included regardless of keep_trace.
    tracker
        .freeze_stopped(
            &sid,
            &StopReason::Failed {
                error: "boom".to_string(),
            },
            false,
        )
        .await;

    let cards = mock.cards.lock().await;
    assert_eq!(cards.len(), 1, "terminal card sent as a new message");
    let card: serde_json::Value = serde_json::from_str(&cards[0].1).unwrap();
    assert!(
        card.get("header").is_none(),
        "terminal receipt has no header"
    );
    assert!(cards[0].1.contains("🙀 **Failed**"));
    assert!(cards[0].1.contains("collapsible_panel"));
    assert!(mock.patches.lock().await.is_empty());
}

#[tokio::test]
async fn freeze_stopped_completed_without_card_sends_nothing() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;

    tracker
        .freeze_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            false,
        )
        .await;

    assert!(mock.cards.lock().await.is_empty());
    assert!(mock.patches.lock().await.is_empty());
}

#[tokio::test]
async fn freeze_timeout_patches_terminal_card_and_clears_receipts() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_receipt(&sid, "mid-run".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker.freeze_timeout(&sid, true).await;

    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert!(patches[0].1.contains("⏰ **Timed out**"));
    assert!(patches[0].1.contains("collapsible_panel"));
    drop(patches);
    assert!(!tracker.has_mid_run_posts(&sid));
    assert!(mock.reactions_added.lock().await.is_empty());
}

#[tokio::test]
async fn settle_without_recorded_user_msg_sends_no_reaction() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("the final answer")),
        )
        .await;

    assert_eq!(mock.patches.lock().await.len(), 1);
    assert!(mock.reactions_added.lock().await.is_empty());
}

#[tokio::test]
async fn settle_reaction_targets_latest_recorded_message() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    tracker.record_user_msg(&sid, "user-msg-2".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("the final answer")),
        )
        .await;

    let reactions = mock.reactions_added.lock().await;
    assert_eq!(
        reactions.as_slice(),
        [("user-msg-2".to_string(), "DONE".to_string())]
    );
}

#[tokio::test]
async fn settle_reaction_skipped_when_card_never_materialized() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    let adapter = adapter_ref(&mock);
    // The status-card send failed at Running → no card to morph.
    mock.fail_send_cards.store(true, Ordering::Relaxed);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    mock.fail_send_cards.store(false, Ordering::Relaxed);

    // No chunks: the settle sends the reply as a NEW card
    // message (which notifies), so no reaction.
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("plain answer")),
        )
        .await;

    assert_eq!(mock.cards.lock().await.len(), 1);
    assert!(mock.patches.lock().await.is_empty());
    assert!(mock.reactions_added.lock().await.is_empty());
}

#[tokio::test]
async fn repeated_settle_on_same_message_replaces_previous_reaction() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());

    // Two consecutive runs settle on the same silent session.
    for _ in 0..2 {
        drive_materialized_run(&tracker, &mock, &sid).await;
        tracker
            .handle_stopped(
                &sid,
                &StopReason::Completed {
                    finish_reason: None,
                },
                Some(reply_with("the final answer")),
            )
            .await;
    }

    // Both settles added DONE on the same message; the second one deleted
    // the first reaction beforehand so the platform re-surfaces the signal
    // instead of deduplicating it.
    let added = mock.reactions_added.lock().await;
    assert_eq!(added.len(), 2);
    assert!(
        added
            .iter()
            .all(|(msg, emoji)| msg == "user-msg-1" && emoji == "DONE"),
        "two DONE adds on the trigger message: {added:?}"
    );
    let removed = mock.reactions_removed.lock().await;
    assert_eq!(removed.len(), 1, "previous reaction deleted once");
    assert_eq!(removed[0].0, "user-msg-1");
    assert!(removed[0].1.starts_with("reaction-"));
}

#[tokio::test]
async fn settle_reaction_on_fresh_message_deletes_nothing() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();

    tracker.record_user_msg(&sid, "user-msg-1".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("answer one")),
        )
        .await;

    // A new user message moves the target; the next settle adds a fresh
    // reaction without touching the old one.
    tracker.record_user_msg(&sid, "user-msg-2".into());
    drive_materialized_run(&tracker, &mock, &sid).await;
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("answer two")),
        )
        .await;

    assert!(mock.reactions_removed.lock().await.is_empty());
    let added = mock.reactions_added.lock().await;
    assert_eq!(added.len(), 2);
    assert_eq!(added[0].0, "user-msg-1");
    assert_eq!(added[1].0, "user-msg-2");
}

#[tokio::test]
async fn live_card_carries_stop_button_terminal_card_drops_it() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    // Fresh card (placeholder state): the Stop button rides from the start.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    let cards = mock.cards.lock().await;
    let fresh = &cards.last().unwrap().1;
    assert!(
        fresh.contains("\"act_stop\""),
        "fresh card stop button: {fresh}"
    );
    assert!(
        fresh.contains(&format!("\"sid\":\"{}\"", sid.0)),
        "button carries the session id: {fresh}"
    );
    drop(cards);

    // Trace state (tool running): button still there.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &tool_start("bash"))
        .await;
    let patches = mock.patches.lock().await;
    let live = &patches.last().unwrap().1;
    assert!(
        live.contains("\"act_stop\""),
        "live card stop button: {live}"
    );
    drop(patches);

    // Settlement morphs the card into the terminal receipt: no button.
    tracker
        .handle_stopped(
            &sid,
            &StopReason::Completed {
                finish_reason: None,
            },
            Some(reply_with("done")),
        )
        .await;
    let patches = mock.patches.lock().await;
    let terminal = &patches.last().unwrap().1;
    assert!(
        !terminal.contains("act_stop"),
        "terminal card drops the button: {terminal}"
    );
}

#[tokio::test]
async fn usage_event_before_end_fold_never_double_counts() {
    // Production order: TokenUsage arrives inside the stream, BEFORE the
    // response's End (provider usage chunks ride the stream tail). Real
    // usage zeroes the whole estimate, so the End fold that follows
    // adds 0 — the ↓ segment never re-folds the same response's estimate
    // on top of its true completion count.
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &request())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &text_chunk(&"x".repeat(400)),
        )
        .await;
    // True usage (completion 2_345) lands mid-stream, then End folds.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &token_usage_event(12_345, 200_000),
        )
        .await;
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &end_with_text("done"))
        .await;

    let patches = mock.patches.lock().await;
    let last = patches.last().unwrap().1.clone();
    assert!(last.contains("10.0k↑"), "prompt total: {last}");
    assert!(
        last.contains("2.3k↓"),
        "true completion only, no estimate re-fold: {last}"
    );
    assert!(
        !last.contains('~'),
        "no estimate marker once real usage landed: {last}"
    );
}

// ── M2：心跳与 settle 的 PATCH 串行化 ────────────────────────────────

/// 终审 M2 回归：心跳 PATCH 在飞（闸门内持有 `patch_lock`）时并发的
/// settle 必须等它落地，且终态渲染严格最后 PATCH——旧实现只在发送前
/// 校验，心跳可在 settle morph 之后落地，把过期"运行中"渲染盖到回复
/// 卡上（无自愈）。
#[tokio::test]
async fn settle_waits_out_in_flight_heartbeat_and_lands_last() {
    let tracker = Arc::new(ObsTracker::with_patch_interval(Duration::ZERO));
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1);

    // 心跳 PATCH 进闸门（持有 patch_lock、卡在平台 RTT 上）。
    mock.gate_patches.store(true, Ordering::Relaxed);
    let hb = {
        let t = Arc::clone(&tracker);
        tokio::spawn(async move { t.refresh_stale(Duration::ZERO).await })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while mock.patch_attempts.load(Ordering::Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "heartbeat never entered the PATCH gate"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // settle 并发到来：必须堵在 patch_lock 上，不得抢先 PATCH。
    let st = {
        let t = Arc::clone(&tracker);
        let a = adapter_ref(&mock);
        tokio::spawn(async move {
            t.handle_event(
                &a,
                &sid,
                "chat-1",
                None,
                &stopped(StopReason::Completed {
                    finish_reason: None,
                }),
            )
            .await;
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        mock.patches.lock().await.len(),
        0,
        "settle must wait for the in-flight heartbeat PATCH"
    );

    mock.open_patch_gate();
    hb.await.unwrap();
    st.await.unwrap();

    // 严格顺序：心跳的运行中渲染在前，settle 的终态渲染在后。
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 2, "patches: {patches:?}");
    assert!(
        !patches[0].1.contains('✅'),
        "first patch is the heartbeat's running render: {}",
        patches[0].1
    );
    assert!(
        patches[1].1.contains('✅'),
        "last patch is the settle's terminal render: {}",
        patches[1].1
    );
}

/// S1 回归：sweep 收集判死清单后到逐卡结算之间，会话可能已复活（新
/// run 复用了孤儿卡）——逐卡复核判活，活卡不得被冻成 ⏰。
#[tokio::test]
async fn sweep_rechecks_liveness_before_settling_each_card() {
    let tracker = ObsTracker::new();
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert!(tracker.has_state(&sid));

    // 第 1 次调用（收集阶段）判死；第 2 次起（逐卡复核）已复活。
    let calls = AtomicUsize::new(0);
    tracker
        .sweep_dead_sessions(|_| calls.fetch_add(1, Ordering::Relaxed) > 0)
        .await;

    assert!(
        tracker.has_state(&sid),
        "resurrected session's card must survive the sweep"
    );
    assert!(
        mock.patches.lock().await.is_empty(),
        "no terminal PATCH for a session that came back to life"
    );
}

/// 心跳不排队等锁：本卡 `patch_lock` 已被占用时 `try_lock` 失败即返回，
/// 不阻塞、不发任何 PATCH（用 timeout 包裹验证调用本身立即完成）。
#[tokio::test]
async fn heartbeat_skips_without_waiting_when_patch_lock_held() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1);

    let lock = tracker
        .states
        .get(&sid)
        .map(|e| Arc::clone(&e.patch_lock))
        .expect("state exists");
    let _hold = lock.lock().await;

    tokio::time::timeout(
        Duration::from_secs(1),
        tracker.refresh_stale(Duration::ZERO),
    )
    .await
    .expect("heartbeat must not wait on a held patch_lock");
    assert_eq!(mock.patch_attempts.load(Ordering::Relaxed), 0);
}

/// M2 反向用例（锁内重校验）：多候选批次里，第 1 张卡 PATCH 在飞（`.await`）
/// 期间，后续候选卡已被收集进列表但尚未拿锁；此时第 2 张卡被 settle 摘除
/// 或刚被事件 PATCH 更新，轮到它时 `try_lock` 必成功，只能靠锁内重校验
/// 拦截旧渲染发出。
#[tokio::test]
async fn late_heartbeat_after_settle_is_skipped_by_in_lock_revalidation() {
    let tracker = Arc::new(ObsTracker::with_patch_interval(Duration::ZERO));
    let mock = MockAdapter::new();
    let sid_a = sid();
    let sid_b = sid();
    let adapter = adapter_ref(&mock);

    for s in [&sid_a, &sid_b] {
        tracker
            .handle_event(&adapter, s, "chat-1", None, &running())
            .await;
    }
    assert_eq!(mock.cards.lock().await.len(), 2);

    // Gate all PATCHes so the first candidate stalls inside send_card_patch
    // while the second candidate is queued in `candidates` (already collected,
    // its own `patch_lock` still free).
    mock.gate_patches.store(true, Ordering::Relaxed);
    let hb = {
        let t = Arc::clone(&tracker);
        tokio::spawn(async move { t.refresh_stale(Duration::ZERO).await })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while mock.patch_attempts.load(Ordering::Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "first heartbeat PATCH never entered the gate"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Identify the candidate NOT currently in flight: its patch_lock is the
    // one `try_lock` can acquire right now (the in-flight card holds its lock
    // while blocked on `patch_gate`).
    let (pending_sid, pending_msg_id) = tracker
        .states
        .iter()
        .find_map(|e| {
            let guard = e.patch_lock.try_lock().ok()?;
            let msg_id = e.status_msg_id.clone();
            drop(guard);
            Some((e.key().clone(), msg_id))
        })
        .expect("second candidate not yet in PATCH");

    // Settle lands on that second card while the heartbeat awaits card #1.
    tracker.states.remove(&pending_sid);
    mock.open_patch_gate();
    hb.await.unwrap();

    assert_eq!(
        mock.patch_attempts.load(Ordering::Relaxed),
        1,
        "only the first card may be patched; second card must be skipped by in-lock re-validation"
    );
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), 1);
    assert_ne!(patches[0].0, pending_msg_id);
}

/// 双终态并发（整审 should-fix）：sweep 与 worker settle 并发时，
/// `take_state_locked` 保证恰好一个赢——只有一次终态 PATCH，败者
/// 原样拿回回复（调用方可退化纯文本兜底）。
#[tokio::test]
async fn double_settle_exactly_one_wins() {
    let tracker = Arc::new(ObsTracker::with_patch_interval(Duration::ZERO));
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(mock.cards.lock().await.len(), 1);

    // 第一路 settle 的 PATCH 进闸门（持锁在飞）；第二路并发到来——
    // 它在 take_state_locked 的 states.get 处即被拒（state 已被第一
    // 路摘除），根本碰不到锁。
    mock.gate_patches.store(true, Ordering::Relaxed);
    let reply_a = reply_with("答案A");
    let s1 = {
        let t = Arc::clone(&tracker);
        let sid = sid.clone();
        tokio::spawn(async move { t.settle_card(&sid, &Settle::Completed, Some(reply_a)).await })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while mock.patch_attempts.load(Ordering::Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "first settle never entered the PATCH gate"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let reply_b = reply_with("答案B");
    let s2 = {
        let t = Arc::clone(&tracker);
        let sid = sid.clone();
        tokio::spawn(async move { t.settle_card(&sid, &Settle::Completed, Some(reply_b)).await })
    };
    mock.open_patch_gate();

    let (o1, o2) = (s1.await.unwrap(), s2.await.unwrap());
    // 恰好一路 settled；另一路 unsettled 且把回复原样退回。胜者恒为
    // 先发的 s1（s2 在 states.get 即被拒），故退回的必是"答案B"。
    let settled = [&o1, &o2].iter().filter(|o| o.unsettled.is_none()).count();
    assert_eq!(settled, 1, "exactly one settle must win");
    let loser_text = [&o1, &o2]
        .iter()
        .filter_map(|o| o.unsettled.as_ref())
        .find_map(|r| r.text().map(str::to_string))
        .expect("loser must hand its reply back");
    assert_eq!(loser_text, "答案B");
    // 只有一次终态 PATCH（胜者的 morph）。
    assert_eq!(
        mock.patches.lock().await.len(),
        1,
        "exactly one terminal PATCH"
    );
}

// ── Header color / subtitle / tags ──────────────────────────────────

fn card_value(card_json: &str) -> serde_json::Value {
    serde_json::from_str(card_json).unwrap()
}

async fn last_patch_card(mock: &Arc<MockAdapter>) -> String {
    mock.patches.lock().await.last().unwrap().1.clone()
}

fn header_of(card_json: &str) -> serde_json::Value {
    card_value(card_json)["header"].clone()
}

fn find_tag<'a>(header: &'a serde_json::Value, prefix: &str) -> Option<(&'a str, &'a str)> {
    header["text_tag_list"].as_array()?.iter().find_map(|t| {
        let content = t["text"]["content"].as_str()?;
        if content.starts_with(prefix) {
            Some((content, t["color"].as_str().unwrap_or_default()))
        } else {
            None
        }
    })
}

#[tokio::test]
async fn header_template_tracks_stage() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    assert_eq!(header_of(&mock.cards.lock().await[0].1)["template"], "blue");

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 1,
                max_attempts: 20,
                reason: "HTTP error 429".to_string(),
                wait_ms: 3_000,
            }),
        )
        .await;
    let h = header_of(&last_patch_card(&mock).await);
    assert_eq!(h["template"], "orange", "retry header orange: {h}");
    assert!(
        find_tag(&h, "ctx ").is_none(),
        "no ctx tag without usage: {h}"
    );
    assert_eq!(
        find_tag(&h, "⏱ "),
        Some(("⏱ 0s", "grey")),
        "elapsed tag always: {h}"
    );

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Error {
                phase: crate::event::ErrorPhase::Streaming,
                error: "boom".to_string(),
                is_recoverable: false,
            }),
        )
        .await;
    assert_eq!(header_of(&last_patch_card(&mock).await)["template"], "red");

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Model(ModelEvent::Fallback {
                message_id: crate::types::MessageId::new(),
                from: "model-a".to_string(),
                to: "model-b".to_string(),
            }),
        )
        .await;
    assert_eq!(
        header_of(&last_patch_card(&mock).await)["template"],
        "turquoise"
    );

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(true))
        .await;
    assert_eq!(
        header_of(&last_patch_card(&mock).await)["template"],
        "purple"
    );

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &compacting(false))
        .await;
    assert_eq!(header_of(&last_patch_card(&mock).await)["template"], "blue");
}

#[tokio::test]
async fn header_subtitle_and_tags_stay_out_of_cross_bot_text() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker.set_model(&sid, "kimi-for-coding".to_string());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    let h = header_of(&mock.cards.lock().await[0].1);
    assert!(h.get("subtitle").is_none(), "no tool yet → no subtitle");
    assert_eq!(find_tag(&h, "kimi"), None, "model never a header tag: {h}");
    assert!(find_tag(&h, "⏱ ").is_some(), "elapsed tag always: {h}");

    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_with_args(
                "shell",
                r#"{"command":"cargo test -p kernel\n --lib && echo 2>&1"}"#,
            ),
        )
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &token_usage_event(20_000, 100_000),
        )
        .await;
    let raw = last_patch_card(&mock).await;
    let h = header_of(&raw);
    assert_eq!(h["title"]["content"], "🐹 Shell…");
    assert_eq!(h["subtitle"]["tag"], "plain_text");
    assert_eq!(
        h["subtitle"]["content"], "cargo test -p kernel --lib && echo 2>&1",
        "subtitle keeps plain ASCII shell chars and flattens newline"
    );
    assert_eq!(find_tag(&h, "ctx "), Some(("ctx 20%", "blue")));
    assert_eq!(find_tag(&h, "kimi"), None, "model not in header tags: {h}");

    #[cfg(feature = "feishu")]
    {
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            crate::channels::platform::feishu::FeishuAdapter::extract_card_text(&v),
            "🐹 Shell…",
            "cross-bot extract must see only title, never subtitle/tags/panel"
        );
    }

    // Long summaries are capped for one-line subtitle display.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end("shell", 100, false),
        )
        .await;
    let long_cmd = format!("echo {}", "x".repeat(200));
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_with_args(
                "shell",
                &serde_json::json!({ "command": long_cmd }).to_string(),
            ),
        )
        .await;
    let sub = header_of(&last_patch_card(&mock).await)["subtitle"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        sub.chars().count() <= super::SUBTITLE_MAX_CHARS + 1 && sub.ends_with('…'),
        "capped subtitle: {sub}"
    );

    // No running tool → subtitle removed.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end("shell", 120, false),
        )
        .await;
    assert!(header_of(&last_patch_card(&mock).await)
        .get("subtitle")
        .is_none());
}

#[tokio::test]
async fn header_ctx_tag_thresholds_and_unknown_window() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    let h = header_of(&mock.cards.lock().await[0].1);
    assert!(find_tag(&h, "ctx ").is_none(), "no ctx tag yet: {h}");
    assert_eq!(
        find_tag(&h, "⏱ "),
        Some(("⏱ 0s", "grey")),
        "elapsed tag always: {h}"
    );

    for (total, want_content, want_color) in [
        (50_000u32, "ctx 50%", "blue"),
        (60_000, "ctx 60%", "orange"),
        (84_000, "ctx 84%", "orange"),
        (85_000, "ctx 85%", "red"),
    ] {
        tracker
            .handle_event(
                &adapter,
                &sid,
                "chat-1",
                None,
                &token_usage_event(total, 100_000),
            )
            .await;
        let h = header_of(&last_patch_card(&mock).await);
        assert_eq!(
            find_tag(&h, "ctx "),
            Some((want_content, want_color)),
            "ctx tag at {total}: {h}"
        );
        assert_eq!(
            h["text_tag_list"].as_array().unwrap().len(),
            2,
            "elapsed + ctx tags: {h}"
        );
    }

    // Unknown window (0) must not render a bogus ctx percentage tag.
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &token_usage_event(10, 0))
        .await;
    let h = header_of(&last_patch_card(&mock).await);
    assert!(
        find_tag(&h, "ctx ").is_none(),
        "no ctx tag on 0 window: {h}"
    );

    // Setting the model never adds a header tag; ctx tag still renders alone.
    tracker.set_model(&sid, "m".to_string());
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &token_usage_event(20_000, 100_000),
        )
        .await;
    let h = header_of(&last_patch_card(&mock).await);
    let tags = h["text_tag_list"].as_array().unwrap();
    assert_eq!(tags.len(), 2, "elapsed + ctx tags with model set: {h}");
    assert_eq!(tags[1]["text"]["content"], "ctx 20%");
}

#[tokio::test]
async fn agent_tool_uses_normal_tool_title_subtitle_and_trace() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_with_args(
                "agent",
                r#"{"description":"调研 feat_x 的实现","prompt":"详细调研……"}"#,
            ),
        )
        .await;
    let raw = last_patch_card(&mock).await;
    let h = header_of(&raw);
    assert_eq!(h["title"]["content"], "🐹 Agent…");
    assert_eq!(h["template"], "blue");
    assert_eq!(h["subtitle"]["tag"], "plain_text");
    assert_eq!(h["subtitle"]["content"], "调研 feat_x 的实现");

    // Normal trace entry only — no dedicated subagent rows appended.
    let v = card_value(&raw);
    fn collect_contents(v: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(c) = v["content"].as_str() {
            out.push(c.to_string());
        }
        if let Some(els) = v["elements"].as_array() {
            for e in els {
                collect_contents(e, out);
            }
        }
    }
    let mut mds = Vec::new();
    for e in v["body"]["elements"].as_array().unwrap() {
        collect_contents(e, &mut mds);
    }
    let joined = mds.join("\n");
    assert!(
        joined.contains("⏳ **agent** · `调研 feat_x 的实现`"),
        "normal trace line format: {joined}"
    );
    let panel_count = v["body"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["tag"] == "collapsible_panel")
        .count();
    assert_eq!(
        panel_count, 1,
        "exactly one live trace panel, no extra rows"
    );

    // Cross-bot extraction sees only the clean title, never subtitle or panel.
    #[cfg(feature = "feishu")]
    {
        let cross = crate::channels::platform::feishu::FeishuAdapter::extract_card_text(&v);
        assert_eq!(cross, "🐹 Agent…");
        let item = serde_json::json!({
            "msg_type": "interactive",
            "body": { "content": raw },
        });
        let (hist, _) =
            crate::channels::platform::feishu::FeishuAdapter::extract_history_content(&item);
        assert_eq!(hist, "🐹 Agent…");
    }
}

fn tool_start_args_id(tool_id: &str, name: &str, args: &str) -> Event {
    Event::Tool(ToolEvent::Start {
        message_id: crate::types::MessageId::new(),
        tool_id: tool_id.to_string(),
        tool_name: name.to_string(),
        arguments: Some(args.to_string()),
    })
}

#[tokio::test]
async fn header_subtitle_concurrent_switch_unicode_and_special_chars() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);

    tracker.set_model(&sid, "kimi-tag-模型".to_string());
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;

    let cmd1 = "printf '<foo>&*' `x` 2>&1 <at id=all></at>";
    let args1 = serde_json::json!({ "command": cmd1 }).to_string();
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_args_id("ta", "shell", &args1),
        )
        .await;
    let h1 = header_of(&last_patch_card(&mock).await);
    assert_eq!(h1["title"]["content"], "🐹 Shell…");
    // plain_text keeps <, >, &, *, backticks and <at> literal (no md_safe).
    assert_eq!(h1["subtitle"]["tag"], "plain_text");
    assert_eq!(h1["subtitle"]["content"], cmd1);

    // Concurrent second tool takes the subtitle and the concurrent title.
    let args2 = serde_json::json!({ "command": "ls second_dir" }).to_string();
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_args_id("tb", "shell", &args2),
        )
        .await;
    let raw2 = last_patch_card(&mock).await;
    let h2 = header_of(&raw2);
    assert_eq!(h2["title"]["content"], "🐹 Shell 等 2 个…");
    assert_eq!(h2["subtitle"]["content"], "ls second_dir");
    assert_eq!(
        find_tag(&h2, "kimi"),
        None,
        "model not in header tags: {h2}"
    );

    // Cross-bot isolation via both value and string body.content entry points.
    #[cfg(feature = "feishu")]
    {
        let v2 = card_value(&raw2);
        let cross = crate::channels::platform::feishu::FeishuAdapter::extract_card_text(&v2);
        assert_eq!(cross, "🐹 Shell 等 2 个…");
        let item = serde_json::json!({
            "msg_type": "interactive",
            "body": { "content": raw2 },
        });
        let (hist, _) =
            crate::channels::platform::feishu::FeishuAdapter::extract_history_content(&item);
        assert_eq!(hist, "🐹 Shell 等 2 个…");
        for leak in [cmd1, "ls second_dir", "kimi-tag-模型"] {
            assert!(!hist.contains(leak), "cross-bot leaked {leak}: {hist}");
        }
    }

    // Ending the newer tool falls back to the still-running older tool.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end_id("tb", "shell", 50, false),
        )
        .await;
    let h_back = header_of(&last_patch_card(&mock).await);
    assert_eq!(h_back["title"]["content"], "🐹 Shell…");
    assert_eq!(h_back["subtitle"]["content"], cmd1);

    // Multi-byte subtitle truncation: exact char budget, no broken UTF-8.
    let cjk_cmd = "测".repeat(200);
    let cjk_args = serde_json::json!({ "command": cjk_cmd }).to_string();
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_start_args_id("tc", "shell", &cjk_args),
        )
        .await;
    let h_cjk = header_of(&last_patch_card(&mock).await);
    let sub_cjk = h_cjk["subtitle"]["content"].as_str().unwrap();
    // The arg summary itself caps at 120 chars (tighter than the
    // subtitle's 160), so the ellipsis comes from the summary layer.
    assert_eq!(
        sub_cjk.chars().count(),
        121,
        "summary cap + ellipsis: {sub_cjk}"
    );
    assert!(sub_cjk.ends_with('…'));

    // Ending all tools removes the subtitle.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end_id("ta", "shell", 80, false),
        )
        .await;
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &tool_end_id("tc", "shell", 80, false),
        )
        .await;
    let h_done = header_of(&last_patch_card(&mock).await);
    assert!(
        h_done.get("subtitle").is_none(),
        "subtitle omitted when idle: {h_done}"
    );
}

#[test]
fn header_model_never_renders_as_tag() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    let long_model = format!("{}🚀", "模".repeat(40));

    for model in ["kimi-for-coding", long_model.as_str(), "", "   ", "\n\t"] {
        s.model = Some(model.to_string());
        // Only the elapsed tag may exist — the model never becomes one.
        let tags = header_json(&s)["text_tag_list"].as_array().unwrap().clone();
        assert_eq!(
            tags.len(),
            1,
            "only the elapsed tag for {model:?}: {tags:?}"
        );
    }

    s.ctx_pct = Some(60);
    let h = header_json(&s);
    let tags = h["text_tag_list"].as_array().unwrap();
    assert_eq!(tags.len(), 2, "elapsed + ctx tags");
    assert_eq!(tags[1]["text"]["content"], "ctx 60%");
    assert_eq!(tags[1]["color"], "orange");
}

// ── Release gate regression tests (S2-M1 / S2-S1) ─────────────────────

fn textless_reply(with_trace: bool) -> FinalReply {
    let mut buf = crate::channels::reply::RunReplyBuffer::new();
    if with_trace {
        buf.record_tool_start("t1", "shell", Some(r#"{"command":"true"}"#));
        buf.record_tool_end("t1", 50, false);
    }
    let r = buf.into_reply();
    assert!(r.text().is_none(), "fixture has no body text");
    assert_eq!(r.has_trace(), with_trace);
    r
}

#[tokio::test]
async fn recoverable_error_outside_throttle_never_flashes_error_patch() {
    // Duration::ZERO puts every event outside the throttle window, which
    // deterministically models a slow gateway failing after the 3s window.
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();

    drive_materialized_run(&tracker, &mock, &sid).await;
    let base = mock.patches.lock().await.len();

    tracker
        .handle_event(
            &adapter_ref(&mock),
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Error {
                phase: crate::event::ErrorPhase::Streaming,
                error: "HTTP 429 FIRST_FLASH".to_string(),
                is_recoverable: true,
            }),
        )
        .await;
    assert_eq!(
        mock.patches.lock().await.len(),
        base,
        "recoverable Error must not send a PATCH even outside throttle window"
    );

    tracker
        .handle_event(
            &adapter_ref(&mock),
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 1,
                max_attempts: 20,
                reason: "HTTP 429 FIRST_FLASH".to_string(),
                wait_ms: 1_000,
            }),
        )
        .await;
    {
        let patches = mock.patches.lock().await;
        assert_eq!(patches.len(), base + 1, "only Retrying patches");
        assert!(header_title(&patches[base].1).starts_with("🔁 Retrying 1/20"));
    }

    for attempt in [2_u32, 3] {
        for event in [
            Event::Agent(AgentEvent::Error {
                phase: crate::event::ErrorPhase::Streaming,
                error: format!("HTTP 429 FLASH_{attempt}"),
                is_recoverable: true,
            }),
            Event::Agent(AgentEvent::Retrying {
                attempt,
                max_attempts: 20,
                reason: format!("HTTP 429 FLASH_{attempt}"),
                wait_ms: 1_000,
            }),
        ] {
            tracker
                .handle_event(&adapter_ref(&mock), &sid, "chat-1", None, &event)
                .await;
        }
    }
    let patches = mock.patches.lock().await;
    assert_eq!(patches.len(), base + 3, "one PATCH per attempt, not two");
    for (_, json) in &patches[base..] {
        assert!(
            header_title(json).starts_with("🔁 Retrying"),
            "no Error flash: {json}"
        );
    }
}

#[tokio::test]
async fn settle_textless_reply_patch_failure_delivers_fallback_card() {
    // Cover both morphed Some (trace-only reply) and morphed None (empty reply),
    // and watchdog Timeout (production always Some), Failed and Cancelled.
    for with_trace in [true, false] {
        {
            let tracker = ObsTracker::new();
            let mock = MockAdapter::new();
            let sid = sid();
            drive_materialized_run(&tracker, &mock, &sid).await;
            mock.fail_patches.store(true, Ordering::Relaxed);
            let outcome = tracker
                .handle_timeout(&sid, Some(textless_reply(with_trace)))
                .await;
            assert!(
                outcome.unsettled.is_none(),
                "timeout fallback settles locally"
            );
            assert!(outcome.message_id.is_some());
            let cards = mock.cards.lock().await;
            assert_eq!(cards.len(), 2);
            let v: serde_json::Value = serde_json::from_str(&cards[1].1).unwrap();
            assert!(
                v.get("header").is_none(),
                "not a running card: {}",
                cards[1].1
            );
            assert!(cards[1].1.contains("⏰"), "timeout receipt: {}", cards[1].1);
            assert!(mock.reactions_added.lock().await.is_empty());
        }
        {
            let tracker = ObsTracker::new();
            let mock = MockAdapter::new();
            let sid = sid();
            drive_materialized_run(&tracker, &mock, &sid).await;
            mock.fail_patches.store(true, Ordering::Relaxed);
            let outcome = tracker
                .handle_stopped(
                    &sid,
                    &StopReason::Failed {
                        error: "HTTP 429 quota exhausted".to_string(),
                    },
                    Some(textless_reply(with_trace)),
                )
                .await;
            assert!(
                outcome.unsettled.is_none(),
                "failed fallback settles locally"
            );
            assert!(outcome.message_id.is_some());
            let cards = mock.cards.lock().await;
            assert_eq!(cards.len(), 2);
            assert!(cards[1].1.contains("🙀"), "failed receipt: {}", cards[1].1);
            let v: serde_json::Value = serde_json::from_str(&cards[1].1).unwrap();
            assert!(v.get("header").is_none(), "not running: {}", cards[1].1);
        }
        {
            let tracker = ObsTracker::new();
            let mock = MockAdapter::new();
            let sid = sid();
            drive_materialized_run(&tracker, &mock, &sid).await;
            mock.fail_patches.store(true, Ordering::Relaxed);
            let outcome = tracker
                .handle_stopped(
                    &sid,
                    &StopReason::Cancelled {
                        operation: Some("streaming".to_string()),
                    },
                    Some(textless_reply(with_trace)),
                )
                .await;
            assert!(
                outcome.unsettled.is_none(),
                "cancel fallback settles locally"
            );
            assert!(outcome.message_id.is_some());
            let cards = mock.cards.lock().await;
            assert_eq!(cards.len(), 2);
            assert!(cards[1].1.contains("⏹"), "cancel receipt: {}", cards[1].1);
            let v: serde_json::Value = serde_json::from_str(&cards[1].1).unwrap();
            assert!(v.get("header").is_none(), "not running: {}", cards[1].1);
        }
    }
}

#[tokio::test]
async fn settle_textless_reply_unmaterialized_card_outcomes_fall_back_cleanly() {
    // Case A: initial send failed (send_failed=true, status_msg_id="") and both
    // fallback send_card AND patch fail -> last-resort plain text still sent.
    {
        let tracker = ObsTracker::new();
        let mock = MockAdapter::new();
        let sid = sid();
        mock.fail_send_cards.store(true, Ordering::Relaxed);
        tracker
            .handle_event(&adapter_ref(&mock), &sid, "chat-1", None, &running())
            .await;
        let outcome = tracker
            .handle_stopped(
                &sid,
                &StopReason::Failed {
                    error: "HTTP 500 upstream down".to_string(),
                },
                Some(textless_reply(true)),
            )
            .await;
        assert!(
            outcome.unsettled.is_none(),
            "double failure settles via text"
        );
        assert!(outcome.message_id.is_some());
        let texts = mock.content_msgs.lock().await;
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Failed") || t.contains("upstream down")),
            "plain text fallback sent: {texts:?}"
        );
    }

    // Case B: initial send returned Ok(None) (unmaterialized), fallback card
    // also returns Ok(None) -> plain text fallback still sent (not Ok(None) drop).
    {
        let tracker = ObsTracker::new();
        let mock = MockAdapter::new();
        let sid = sid();
        mock.send_card_returns_none.store(true, Ordering::Relaxed);
        tracker
            .handle_event(&adapter_ref(&mock), &sid, "chat-1", None, &running())
            .await;
        let outcome = tracker
            .handle_timeout(&sid, Some(textless_reply(true)))
            .await;
        assert!(
            outcome.unsettled.is_none(),
            "Ok(None) fallback settles via text"
        );
        assert!(outcome.message_id.is_some());
        let texts = mock.content_msgs.lock().await;
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Session lost") || t.contains("Timed out")),
            "plain text timeout fallback sent: {texts:?}"
        );
    }

    // Case C: initial card never materialized (Ok(None)), fallback send_card
    // now succeeds -> terminal card delivered and settles cleanly.
    {
        let tracker = ObsTracker::new();
        let mock = MockAdapter::new();
        let sid = sid();
        mock.send_card_returns_none.store(true, Ordering::Relaxed);
        tracker
            .handle_event(&adapter_ref(&mock), &sid, "chat-1", None, &running())
            .await;
        mock.send_card_returns_none.store(false, Ordering::Relaxed);
        let outcome = tracker
            .handle_timeout(&sid, Some(textless_reply(true)))
            .await;
        assert!(outcome.unsettled.is_none());
        assert!(outcome.message_id.is_some());
        assert_eq!(mock.cards.lock().await.len(), 1);
        assert!(mock.content_msgs.lock().await.is_empty());
    }
}

#[tokio::test]
async fn non_card_platform_unmaterialized_settle_never_sends_extra_plain_receipt() {
    // Telegram/Weixin: `supports_status_card() == false` and default `send_card`
    // returns `Ok(None)`. `deliver.rs` non-card branch flushes the reply itself
    // and then settles with `reply = None`. Settle must not push a second plain
    // failure receipt into the chat.
    for fail_cards in [false, true] {
        for reply in [None, Some(textless_reply(true))] {
            let tracker = ObsTracker::new();
            let mock = MockAdapter::new();
            mock.supports_cards.store(false, Ordering::Relaxed);
            mock.send_card_returns_none.store(true, Ordering::Relaxed);
            mock.fail_send_cards.store(fail_cards, Ordering::Relaxed);
            let sid = sid();
            tracker
                .handle_event(&adapter_ref(&mock), &sid, "chat-1", None, &running())
                .await;
            let outcome = tracker
                .handle_stopped(
                    &sid,
                    &StopReason::Failed {
                        error: "HTTP 500 upstream down".to_string(),
                    },
                    reply,
                )
                .await;
            assert!(
                outcome.message_id.is_none(),
                "non-card settle sends no message of its own"
            );
            assert!(
                mock.content_msgs.lock().await.is_empty(),
                "non-card platform must not receive extra plain settle message: {:?}",
                mock.content_msgs.lock().await
            );
            assert!(
                mock.patches.lock().await.is_empty(),
                "no card patches on non-card platform"
            );
        }
    }
}

/// 直接构造状态测渲染预算：单组 15 个工具只留最近 10 行 + 隐藏标记；
/// whisper 400 字、105 字副标题都在预算内完整显示。
#[tokio::test]
async fn render_budgets() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    for i in 0..15 {
        let id = format!("t{i}");
        let name = format!("tool-{i:02}");
        s.trace.record_tool_start(&id, &name, None);
        s.trace.record_tool_end(&id, 100, false);
    }
    let card = render_running(&s, &sid());
    assert!(
        card.contains("and 5 earlier tools"),
        "hidden marker: {card}"
    );
    assert_eq!(
        card.matches("🟢 **tool-").count(),
        10,
        "last 10 rows: {card}"
    );

    // Whisper tail: 400 chars fits the 2000 budget.
    s.whisper = "y".repeat(400);
    let card = render_running(&s, &sid());
    assert!(card.contains(&"y".repeat(400)), "whisper budget: {card}");

    // Subtitle: a ~105-char argument summary fits the 160 cap. Read the
    // header field — the trace line shows the argument anyway.
    let long_cmd = format!("echo {}", "x".repeat(100));
    s.trace.record_tool_start(
        "t-sub",
        "shell",
        Some(&serde_json::json!({ "command": long_cmd }).to_string()),
    );
    s.running_tools
        .push(("t-sub".to_string(), "shell".to_string()));
    let card = render_running(&s, &sid());
    let sub = card_value(&card)["header"]["subtitle"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(sub, long_cmd, "subtitle uncapped: {sub}");
}

/// 重试原因走事件路径截断：预算 400 字符，300 字完整上卡。
#[tokio::test]
async fn retry_detail_budget() {
    let tracker = ObsTracker::with_patch_interval(Duration::ZERO);
    let mock = MockAdapter::new();
    let sid = sid();
    let adapter = adapter_ref(&mock);
    tracker
        .handle_event(&adapter, &sid, "chat-1", None, &running())
        .await;
    // Stage-label changes bypass the throttle, so the card patches
    // immediately.
    tracker
        .handle_event(
            &adapter,
            &sid,
            "chat-1",
            None,
            &Event::Agent(AgentEvent::Retrying {
                attempt: 1,
                max_attempts: 20,
                reason: "e".repeat(300),
                wait_ms: 3_000,
            }),
        )
        .await;
    let card = last_patch_card(&mock).await;
    assert!(
        card.contains(&"e".repeat(200)),
        "retry detail budget: {card}"
    );
}

// ── GUI-style live layout ───────────────────────────────────────────

/// 新正文落地后，前面的 activity group 算完成、自动折起（只有后面
/// 还没有正文的活跃组展开）。
#[tokio::test]
async fn completed_group_folds_after_new_text() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    s.trace.record_model_end("先跑两条命令。");
    s.trace
        .record_tool_start("t1", "shell", Some(r#"{"command":"echo a"}"#));
    s.trace.record_tool_end("t1", 100, false);
    s.trace.record_model_end("两条命令都完成了。");

    let card = render_running(&s, &sid());
    let v = serde_json::from_str::<serde_json::Value>(&card).unwrap();
    let body = v["body"]["elements"][0]["elements"].as_array().unwrap();
    assert_eq!(body.len(), 3, "text, group, text: {v}");
    assert_eq!(body[1]["expanded"], false, "completed group folds: {v}");
}

/// GUI 布局：正文完整块 + 工具 run 折成 activity group（只有最后一个
/// 展开）+ 流式正文压底；附件占位剥除（暂态卡不出图片）。
#[tokio::test]
async fn gui_layout_texts_groups_whisper() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    s.trace.record_model_end("先摸清结构。");
    s.trace
        .record_tool_start("t1", "shell", Some(r#"{"command":"ls"}"#));
    s.trace.record_tool_end("t1", 400, false);
    s.trace
        .record_tool_start("t2", "read", Some(r#"{"path":"a.rs"}"#));
    s.trace.record_tool_end("t2", 200, false);
    s.trace.record_model_end("再看正文片段。");
    s.trace
        .record_tool_start("t3", "shell", Some(r#"{"command":"cargo test"}"#));
    s.whisper = "正在汇总结果。".to_string();

    let card = render_running(&s, &sid());
    let v = serde_json::from_str::<serde_json::Value>(&card).unwrap();
    let panel = &v["body"]["elements"][0];
    assert_eq!(panel["tag"], "collapsible_panel");
    assert_eq!(panel["expanded"], true);
    let body = panel["elements"].as_array().unwrap();
    let tags: Vec<&str> = body.iter().map(|e| e["tag"].as_str().unwrap()).collect();
    assert_eq!(
        tags,
        [
            "markdown",
            "collapsible_panel",
            "markdown",
            "collapsible_panel",
            "markdown"
        ],
        "text, group, text, last group, whisper: {v}"
    );
    // Full texts at normal size (no text_size key), whisper last.
    assert_eq!(body[0]["content"], "先摸清结构。");
    assert_eq!(body[2]["content"], "再看正文片段。");
    assert_eq!(body[4]["content"], "正在汇总结果。");
    assert!(body[0].get("text_size").is_none(), "full-size text");
    // First group collapsed, last group expanded.
    assert_eq!(body[1]["expanded"], false);
    assert_eq!(body[3]["expanded"], true);
    let first_title = body[1]["header"]["title"]["content"].as_str().unwrap();
    assert!(first_title.contains("shell"), "group title: {first_title}");
    assert!(first_title.contains("read"), "group title: {first_title}");
}

/// 展开的 group 只留最近 10 行工具详情，更早的折进 "··· 还有 N 条"。
#[tokio::test]
async fn group_keeps_recent_rows() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    for i in 0..13 {
        let id = format!("t{i}");
        s.trace.record_tool_start(&id, "shell", None);
        s.trace.record_tool_end(&id, 10, false);
    }
    let card = render_running(&s, &sid());
    let v = serde_json::from_str::<serde_json::Value>(&card).unwrap();
    let body = v["body"]["elements"][0]["elements"].as_array().unwrap();
    let content = body[0]["elements"][0]["content"].as_str().unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 11, "10 rows + the hidden marker: {content}");
    assert!(lines[0].starts_with("··· and"), "marker first: {content}");
    assert!(content.contains("🟢 **shell**"), "rows: {content}");
    assert!(!content.contains("✅"), "new emoji style: {content}");
}

/// 长正文截断：单段超过 4000 字符留尾 + 标记；附件占位剥除。
#[tokio::test]
async fn text_capped_and_attachments_stripped() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    let long = "y".repeat(4500);
    s.trace.record_model_end(&long);
    s.trace
        .record_model_end("图：<yomi_attachments>\n/tmp/x.png\n</yomi_attachments>");
    s.whisper = "z".repeat(2100);

    let card = render_running(&s, &sid());
    assert!(card.contains("已截断"), "long narration capped: {card}");
    assert!(
        !card.contains("yomi_attachments"),
        "tokens stripped: {card}"
    );
    assert!(!card.contains("/tmp/x.png"), "image path hidden: {card}");
    assert!(!card.contains("img_v3"), "no inline image keys: {card}");
    // Whisper over the 2000 cap truncates too.
    assert!(card.contains("已截断"));
}

/// group 恰好 10 条（等于上限）：全部显示，不出隐藏标记。
#[tokio::test]
async fn group_exact_cap_no_marker() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    for i in 0..10 {
        let id = format!("t{i}");
        s.trace.record_tool_start(&id, "shell", None);
        s.trace.record_tool_end(&id, 10, false);
    }
    let card = render_running(&s, &sid());
    assert!(!card.contains("··· 还有"), "no marker at exact cap: {card}");
    let count = card.matches("🟢 **shell**").count();
    assert_eq!(count, 10, "every row shown: {card}");
}

/// whisper 只有附件占位时渲染为空（暂态卡不出图片、不留占位残字）。
#[tokio::test]
async fn whisper_attachment_only_renders_nothing() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    s.whisper = "<yomi_attachments>\n/tmp/x.png\n</yomi_attachments>".to_string();
    let card = render_running(&s, &sid());
    assert!(!card.contains("/tmp/x.png"), "attachment hidden: {card}");
    assert!(
        !card.contains("yomi_attachments"),
        "tokens stripped: {card}"
    );
}

/// 参数内含 ``` 时拒绝代码块（嵌套 fence 会撑破卡片 markdown）。
/// 多行参数压平到行内摘要，不重复展示。
#[test]
fn group_multiline_args_stay_one_line() {
    let mut buf = reply::RunReplyBuffer::new();
    buf.record_tool_start("t1", "shell", Some("{\"command\":\"echo a\\necho b\"}"));
    buf.record_tool_end("t1", 5, false);
    let lines = reply::trace_lines(buf.entries(), true);
    assert_eq!(lines.len(), 1, "single flattened row: {lines:?}");
    assert!(lines[0].contains("🟢 **shell**"), "row kept: {lines:?}");
}

// ── Payload budget guards ───────────────────────────────────────────

/// 话多的 run：正文单段都在 cap 内，但叠加超整卡预算——最旧的元素被裁、
/// 最新内容保留、体积回到预算内。
#[tokio::test]
async fn live_card_trims_oldest_elements_under_payload_budget() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    for i in 0..12 {
        s.trace
            .record_model_end(&format!("段落{i}：{}", "汉".repeat(2300)));
    }
    s.whisper = "最新进度一句话。".to_string();
    let card = render_running(&s, &sid());
    assert!(
        card.contains("trimmed (payload budget)"),
        "trim marker: {card}"
    );
    // 最新内容必须幸存。
    assert!(card.contains("最新进度一句话。"), "newest survives: {card}");
    // 整卡序列化体积在预算内（外层元素 + header 另计，body 必守预算）。
    let v = serde_json::from_str::<serde_json::Value>(&card).unwrap();
    let body = v["body"]["elements"][0]["elements"].as_array().unwrap();
    let bytes: usize = body.iter().map(|e| e.to_string().len()).sum();
    assert!(
        bytes <= reply::DEFAULT_LIVE_CARD_MAX_BYTES,
        "body bytes: {bytes}"
    );
    // 被裁的是最旧段落，最新段落仍在。
    assert!(!card.contains("段落0"), "oldest dropped: {card}");
    assert!(card.contains("段落11"), "newest kept: {card}");
}

/// 截断先于 fence 平衡：正文尾切后 fence 计数保持配对（不触发
/// 飞书整元素纯文本回退）。
#[tokio::test]
async fn live_card_balances_fences_after_tail_cut() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    // 开口 fence 在头部——尾切会把它切掉、留下闭合 fence；平衡必须兜底。
    s.trace
        .record_model_end(&format!("前言\n```\ncode\n```\n{}", "z".repeat(3000)));
    let card = render_running(&s, &sid());
    let fences = card.matches("```").count();
    assert_eq!(fences % 2, 0, "fences stay paired: {fences}");
}

/// 流式正文中的未闭合代码块 fence 必须就地补平——否则飞书把整元素
/// 降级为纯文本（模型流式输出代码时开 fence 先发、闭 fence 后到）。
#[tokio::test]
async fn live_card_balances_whisper_fences_while_streaming() {
    let mock = MockAdapter::new();
    let mut s = ObsCardState::new(adapter_ref(&mock), "chat-1", None);
    s.whisper = "说明\n```rust\nlet x = 1;\n".to_string();
    let card = render_running(&s, &sid());
    let v = serde_json::from_str::<serde_json::Value>(&card).unwrap();
    let els = v["body"]["elements"][0]["elements"].as_array().unwrap();
    let text = els.last().unwrap()["content"].as_str().unwrap();
    assert_eq!(text.matches("```").count() % 2, 0, "balanced: {text}");
    assert!(text.contains("let x = 1;"), "content kept: {text}");
}

/// `[cards]` 配置的 panel_text_max_chars 覆盖内置单段上限：长叙述按
/// 配置值留尾 + 标记。
#[tokio::test]
async fn live_card_honors_channel_card_text_cap() {
    let mut config = crate::config::Config::default();
    config.channel_card.panel_text_max_chars = Some(100);
    let mut s = ObsCardState::new(adapter_ref(&MockAdapter::new()), "chat-1", None);
    s.config_store = Some(crate::config::test_store_with(config));
    s.trace.record_model_end(&"y".repeat(500));

    let card = render_running(&s, &sid());
    assert!(card.contains("已截断"), "config cap applied: {card}");
    assert!(
        card.contains(&"y".repeat(100)),
        "keeps the 100-char tail: {card}"
    );
    assert!(!card.contains(&"y".repeat(200)), "no uncapped body: {card}");
}

/// `[cards]` 配置的 live_card_max_bytes 覆盖整卡字节预算：超限裁最旧
/// 元素 + 标记。
#[tokio::test]
async fn live_card_honors_channel_card_payload_budget() {
    let mut config = crate::config::Config::default();
    config.channel_card.live_card_max_bytes = Some(200);
    let mut s = ObsCardState::new(adapter_ref(&MockAdapter::new()), "chat-1", None);
    s.config_store = Some(crate::config::test_store_with(config));
    s.trace.record_model_end(&"y".repeat(500));

    let card = render_running(&s, &sid());
    assert!(
        card.contains("earlier content trimmed (payload budget)"),
        "config budget applied: {card}"
    );
}

/// 无配置 store（单测默认）时回落内置上限。
#[tokio::test]
async fn live_card_without_config_store_uses_builtin_limits() {
    let mut s = ObsCardState::new(adapter_ref(&MockAdapter::new()), "chat-1", None);
    s.trace
        .record_model_end(&"y".repeat(reply::PANEL_TEXT_MAX_CHARS + 100));
    let card = render_running(&s, &sid());
    assert!(
        card.contains("已截断"),
        "built-in cap still applies: {card}"
    );
}
