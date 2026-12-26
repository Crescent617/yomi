use super::{pet_activity, Conductor};
use crate::agent::{AgentInput, AgentShared};
use crate::comms::{EventBus, InputBus};
use crate::event::{AgentEvent, AgentStatus, Event, InternalEvent, StopReason};
use crate::notification::{AgentActivity, NotificationBus};
use crate::storage::message::jsonl::JsonlMessageStore;
use crate::storage::migrations::run_migrations;
use crate::storage::{MessageStore, NewSession, ProjectStore, SessionStore, SqliteSessionStore};
use crate::types::{ContentBlock, Message, Role, SessionId};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[test]
fn pet_activity_only_summarizes_relevant_events() {
    let permission = AgentEvent::PermissionRequest {
        req_id: "request-1".into(),
        session_id: "session-1".into(),
        tool_id: "tool-1".into(),
        tool_name: "shell".into(),
        tool_args: "secret args".to_string(),
        tool_level: "caution".into(),
        reason: "secret reason".into(),
    };

    assert_eq!(
        pet_activity(&permission),
        Some(AgentActivity::PermissionRequested {
            req_id: "request-1".into(),
            target_session_id: "session-1".into(),
        })
    );
    assert_eq!(
        pet_activity(&AgentEvent::Lifecycle {
            state: AgentStatus::Running,
        }),
        Some(AgentActivity::Started)
    );
    assert_eq!(
        pet_activity(&AgentEvent::Retrying {
            attempt: 1,
            max_attempts: 3,
            reason: "not globally forwarded".into(),
            wait_ms: 0,
        }),
        None
    );
}

// ── subagent 无主完成回信转运 ─────────────────────────────────────────
//
// 2026-08-21 post_message follow-up 回信蒸发事故的根治：claim 命中
// （run_subagent 声明）的完成归既有 sync/async 路径；无主完成
// （follow-up、重启恢复）由 conductor 把最终答案转运给 parent。

struct OrphanHarness {
    conductor: Arc<Conductor>,
    input_bus: Arc<InputBus>,
    event_bus: Arc<EventBus>,
    message_store: Arc<dyn MessageStore>,
    session_store: Arc<dyn SessionStore>,
}

/// 慢写包装：`append` 注入延迟（模拟病态慢盘），其余直传。
struct SlowStore {
    inner: Arc<dyn MessageStore>,
    delay: std::time::Duration,
}

#[async_trait::async_trait]
impl MessageStore for SlowStore {
    async fn append(&self, session_id: &str, messages: &[Message]) -> crate::types::Result<()> {
        tokio::time::sleep(self.delay).await;
        self.inner.append(session_id, messages).await
    }

    async fn get(&self, session_id: &str) -> crate::types::Result<Vec<Message>> {
        self.inner.get(session_id).await
    }

    async fn get_inlined(&self, session_id: &str) -> crate::types::Result<Vec<Message>> {
        self.inner.get_inlined(session_id).await
    }

    async fn replace(&self, session_id: &str, messages: &[Message]) -> crate::types::Result<()> {
        self.inner.replace(session_id, messages).await
    }
}

async fn orphan_harness(sub_id: &SessionId, with_parent: bool) -> OrphanHarness {
    orphan_harness_with(sub_id, with_parent, None).await
}

/// `slow_write`：持久化池的写口包一层慢写（`append` 注入延迟；
/// `get` 直读不减速）——钉死"`MessageAdded` 紧随 `Stopped` 时，
/// 转运必须等最终答案落盘"的集成回归。
async fn orphan_harness_with(
    sub_id: &SessionId,
    with_parent: bool,
    slow_write: Option<std::time::Duration>,
) -> OrphanHarness {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let parent_id = SessionId::from("sess_parent");
    session_store
        .create(NewSession::new(parent_id.clone()))
        .await
        .unwrap();
    session_store
        .create(NewSession {
            parent_id: with_parent.then_some(parent_id),
            ..NewSession::new(sub_id.clone())
        })
        .await
        .unwrap();

    // data_dir 与 jsonl store 都用泄漏的临时目录：run 循环接线测试
    // 会真的 wake_agent，绝不能在仓库 CWD 落测试文件。
    let data_dir = tempfile::TempDir::new().unwrap().keep();
    let store_dir = tempfile::TempDir::new().unwrap().keep();
    let message_store: Arc<dyn MessageStore> =
        Arc::new(JsonlMessageStore::new(&store_dir, &store_dir));

    // 与生产拓扑一致的单一共享事件总线（kernel/mod.rs 同款）。
    let event_bus = EventBus::new();
    let input_bus = InputBus::new();
    let rx = input_bus.subscribe_all();
    let mut shared = AgentShared::new(
        Default::default(),
        String::new(),
        None,
        None,
        Some(Arc::clone(&session_store)),
        Some(Arc::clone(&message_store)),
        None,
        None,
        Vec::new(),
        None,
    );
    shared.event_bus = Some(Arc::clone(&event_bus));
    // 与生产拓扑一致的持久化池（run 循环的 MessageAdded/Stopped
    // 臂都走它；旧 inline append 已退役）。
    let write_store: Arc<dyn MessageStore> = match slow_write {
        Some(delay) => Arc::new(SlowStore {
            inner: Arc::clone(&message_store),
            delay,
        }),
        None => Arc::clone(&message_store),
    };
    shared.persist_pool = Some(Arc::new(crate::kernel::persist_pool::build(
        write_store,
        CancellationToken::new(),
    )));
    let conductor = Arc::new(Conductor::new(
        Arc::new(shared),
        crate::config::test_store(std::sync::Arc::new(Default::default()), "test"),
        rx,
        Arc::clone(&event_bus),
        Arc::clone(&input_bus),
        data_dir,
        Arc::new(NotificationBus::new()),
        tokio_util::sync::CancellationToken::new(),
    ));
    OrphanHarness {
        conductor,
        input_bus,
        event_bus,
        message_store,
        session_store,
    }
}

async fn put_reply(store: &Arc<dyn MessageStore>, sid: &SessionId, text: &str) {
    store
        .append(
            &sid.0,
            &[Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: text.to_string(),
                }],
                ..Default::default()
            }],
        )
        .await
        .unwrap();
}

fn completed() -> StopReason {
    StopReason::Completed {
        finish_reason: None,
    }
}

/// claim 消费语义：声明过的完成被跳过（且 claim 一次性消耗——同一
/// session 的下一次完成视为无主）。
#[tokio::test]
async fn orphan_detection_consumes_claim_once() {
    let sub = SessionId::from("sub_claimed");
    let h = orphan_harness(&sub, true).await;

    h.conductor.agent_shared.subagent_claims.insert(sub.clone());
    assert!(
        !h.conductor.should_forward_orphan(&sub),
        "claimed completion belongs to run_subagent's own paths"
    );
    assert!(
        h.conductor.should_forward_orphan(&sub),
        "claim consumed — next completion is an orphan"
    );
    // 非 subagent 会话永不转运。
    let plain = SessionId::from("sess_plain");
    assert!(!h.conductor.should_forward_orphan(&plain));
}

/// 无主完成（Completed）：最终答案以 [From Agent: ...] 格式转运给 parent。
#[tokio::test]
async fn orphan_completion_forwards_reply_to_parent() {
    let sub = SessionId::from("sub_orphan");
    let h = orphan_harness(&sub, true).await;
    put_reply(&h.message_store, &sub, "复审结论：APPROVE").await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    assert!(h.conductor.should_forward_orphan(&sub));
    h.conductor.forward_orphan_reply(&sub, &completed()).await;

    let (sid, input) = tokio::time::timeout(std::time::Duration::from_secs(1), parent_rx.recv())
        .await
        .expect("reply was not forwarded to parent")
        .expect("input bus closed");
    assert_eq!(sid, SessionId::from("sess_parent"));
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    assert_eq!(
        content,
        vec![ContentBlock::Text {
            text: "[From Agent: sub_orphan] Follow-up reply\n复审结论：APPROVE".to_string(),
        }]
    );
}

/// Cancelled 不转运（多半是 parent 自己 /stop 的）。
#[tokio::test]
async fn cancelled_orphan_is_not_forwarded() {
    let sub = SessionId::from("sub_cancelled");
    let h = orphan_harness(&sub, true).await;
    put_reply(&h.message_store, &sub, "半截答案").await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    h.conductor
        .forward_orphan_reply(
            &sub,
            &StopReason::Cancelled {
                operation: Some("streaming".to_string()),
            },
        )
        .await;

    let got = tokio::time::timeout(std::time::Duration::from_millis(200), parent_rx.recv()).await;
    assert!(got.is_err(), "cancelled run must not be forwarded");
}

/// Failed 完成带统一状态行转运（残留文本不静默丢弃）。
#[tokio::test]
async fn failed_orphan_forwards_with_status_line() {
    let sub = SessionId::from("sub_failed");
    let h = orphan_harness(&sub, true).await;
    put_reply(&h.message_store, &sub, "半截答案").await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    h.conductor
        .forward_orphan_reply(
            &sub,
            &StopReason::Failed {
                error: "model blew up".to_string(),
            },
        )
        .await;

    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(1), parent_rx.recv())
        .await
        .expect("failed run's partial reply was not forwarded")
        .expect("input bus closed");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    let text = match &content[0] {
        ContentBlock::Text { text } => text.clone(),
        _ => panic!("expected text block"),
    };
    assert_eq!(
        text,
        "[From Agent: sub_failed] Follow-up reply\n[error: model blew up]\n\n半截答案"
    );
}

/// Failed 且无残留文本时也要转运错误状态行，不能静默丢弃失败通知。
#[tokio::test]
async fn failed_orphan_without_text_forwards_error_line() {
    let sub = SessionId::from("sub_failed_notext");
    let h = orphan_harness(&sub, true).await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    h.conductor
        .forward_orphan_reply(
            &sub,
            &StopReason::Failed {
                error: "provider blew up".to_string(),
            },
        )
        .await;

    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(1), parent_rx.recv())
        .await
        .expect("failed status line was not forwarded")
        .expect("input bus closed");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    assert_eq!(
        content,
        vec![ContentBlock::Text {
            text: "[From Agent: sub_failed_notext] Follow-up reply\n[error: provider blew up]"
                .to_string(),
        }]
    );
}

/// 无 parent 的无主完成：warn 丢弃，不转运（无处可去）。
#[tokio::test]
async fn orphan_without_parent_is_dropped() {
    let sub = SessionId::from("sub_parentless");
    let h = orphan_harness(&sub, false).await;
    put_reply(&h.message_store, &sub, "无家可归的答案").await;
    let mut all_rx = h.input_bus.subscribe_all();

    h.conductor.forward_orphan_reply(&sub, &completed()).await;

    let got = tokio::time::timeout(std::time::Duration::from_millis(200), all_rx.recv()).await;
    assert!(
        got.is_err(),
        "parentless orphan reply must not be forwarded"
    );
}

/// 无文本答案转运显式占位说明，避免父会话无限等一封被丢弃的回信。
#[tokio::test]
async fn orphan_without_text_reply_forwards_placeholder() {
    let sub = SessionId::from("sub_notext");
    let h = orphan_harness(&sub, true).await;
    h.message_store
        .append(
            &sub.0,
            &[Message {
                role: Role::Assistant,
                content: vec![],
                tool_calls: Some(vec![crate::types::ToolCall {
                    id: "tc1".to_string(),
                    name: "read".to_string(),
                    arguments: serde_json::json!({}),
                    signature: None,
                }]),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    h.conductor.forward_orphan_reply(&sub, &completed()).await;

    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(1), parent_rx.recv())
        .await
        .expect("empty completion placeholder was not forwarded")
        .expect("input bus closed");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    assert_eq!(
        content,
        vec![ContentBlock::Text {
            text: "[From Agent: sub_notext] Follow-up reply\n[completed with no text output]"
                .to_string(),
        }]
    );
}

/// 终轮 assistant 为空文本时取最近一条非空 assistant 文本，与首轮路径一致。
#[tokio::test]
async fn orphan_skips_trailing_empty_assistant_text() {
    let sub = SessionId::from("sub_trailing_empty");
    let h = orphan_harness(&sub, true).await;
    put_reply(&h.message_store, &sub, "先给出的结论").await;
    h.message_store
        .append(
            &sub.0,
            &[Message {
                role: Role::Assistant,
                content: vec![],
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    h.conductor.forward_orphan_reply(&sub, &completed()).await;

    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(1), parent_rx.recv())
        .await
        .expect("non-empty reply was not forwarded")
        .expect("input bus closed");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    assert_eq!(
        content,
        vec![ContentBlock::Text {
            text: "[From Agent: sub_trailing_empty] Follow-up reply\n先给出的结论".to_string(),
        }]
    );
}

/// run 循环全接线（复审 should-fix）：事件总线进 `MessageAdded`
/// （持久化池 dispatch + `Stopped` 臂 `wait_idle` 排空）→ Stopped
/// （消费 claim、spawn 转运）→ parent 收到 steer。钉住的是分发臂
/// 接线本身，不是直调 helper。
#[tokio::test]
async fn run_loop_forwards_orphan_stop_to_parent() {
    let sub = SessionId::from("sub_wired");
    let h = orphan_harness(&sub, true).await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));
    let token = CancellationToken::new();
    let run = {
        let c = Arc::clone(&h.conductor);
        let token = token.clone();
        tokio::spawn(async move { c.run(token).await })
    };

    // 等 run() 完成事件总线订阅（subscribe_all 在 run 开头；直接发
    // 布会抢在 listener 注册前，事件被静默丢弃）。
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let msg = Arc::new(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "接线版答案".to_string(),
        }],
        ..Default::default()
    });
    h.event_bus
        .publish(
            sub.clone(),
            crate::event::Envelope::new(
                sub.clone(),
                Event::Internal(InternalEvent::MessageAdded { message: msg }),
            ),
        )
        .unwrap();
    h.event_bus
        .publish(
            sub.clone(),
            crate::event::Envelope::new(
                sub.clone(),
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Stopped {
                        reason: completed(),
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();

    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(3), parent_rx.recv())
        .await
        .expect("orphan stop was not forwarded through the run loop")
        .expect("input bus closed");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    assert_eq!(
        content,
        vec![ContentBlock::Text {
            text: "[From Agent: sub_wired] Follow-up reply\n接线版答案".to_string(),
        }]
    );

    token.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), run).await;
}

/// `Stopped` 臂 `wait_idle` 的集成回归（复审 should-fix）：慢写盘
/// + `MessageAdded` 紧随 `Stopped`——转运必须等到最终答案落盘。
/// （没有 `wait_idle` 时 80ms 慢写下转运读空答案、parent 收不到
/// steer，本测试即红。）
#[tokio::test]
async fn stopped_waits_for_slow_persist_before_forwarding() {
    let sub = SessionId::from("sub_slow_persist");
    let h = orphan_harness_with(&sub, true, Some(std::time::Duration::from_millis(80))).await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));
    let token = CancellationToken::new();
    let run = {
        let c = Arc::clone(&h.conductor);
        let token = token.clone();
        tokio::spawn(async move { c.run(token).await })
    };

    // 等 run() 完成事件总线订阅（同 run_loop 接线测试）。
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let msg = Arc::new(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "慢盘最终答案".to_string(),
        }],
        ..Default::default()
    });
    h.event_bus
        .publish(
            sub.clone(),
            crate::event::Envelope::new(
                sub.clone(),
                Event::Internal(InternalEvent::MessageAdded { message: msg }),
            ),
        )
        .unwrap();
    h.event_bus
        .publish(
            sub.clone(),
            crate::event::Envelope::new(
                sub.clone(),
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Stopped {
                        reason: completed(),
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();

    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(3), parent_rx.recv())
        .await
        .expect("orphan stop was not forwarded under slow persist")
        .expect("input bus closed");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    assert_eq!(
        content,
        vec![ContentBlock::Text {
            text: "[From Agent: sub_slow_persist] Follow-up reply\n慢盘最终答案".to_string(),
        }]
    );

    token.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), run).await;
}

/// `MaxIterations` 完成带统一状态行转运。
#[tokio::test]
async fn max_iterations_orphan_forwards_with_status_line() {
    let sub = SessionId::from("sub_maxiter");
    let h = orphan_harness(&sub, true).await;
    put_reply(&h.message_store, &sub, "写到一半的答案").await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    h.conductor
        .forward_orphan_reply(&sub, &StopReason::MaxIterations { reached: 12 })
        .await;

    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(1), parent_rx.recv())
        .await
        .expect("max-iterations reply was not forwarded")
        .expect("input bus closed");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer input");
    };
    let text = match &content[0] {
        ContentBlock::Text { text } => text.clone(),
        _ => panic!("expected text block"),
    };
    assert_eq!(
        text,
        "[From Agent: sub_maxiter] Follow-up reply\n[max iterations reached: 12; break the work into smaller steps or raise the iteration limit]\n\n写到一半的答案"
    );
}

/// Shutdown 的无主完成与取消一样不转运半成品。
#[tokio::test]
async fn shutdown_orphan_is_not_forwarded() {
    let sub = SessionId::from("sub_shutdown");
    let h = orphan_harness(&sub, true).await;
    put_reply(&h.message_store, &sub, "关停前产出").await;
    let mut parent_rx = h.input_bus.subscribe(SessionId::from("sess_parent"));

    h.conductor
        .forward_orphan_reply(&sub, &StopReason::Shutdown)
        .await;

    let got = tokio::time::timeout(std::time::Duration::from_millis(200), parent_rx.recv()).await;
    assert!(got.is_err(), "shutdown run must not be forwarded");
}

/// 子代理 spawn 经 conductor 解析上下文：沿 parent_id 继承通道路由变量，
/// 但不带 watch 契约、群 rules 与会话 rules；父会话自身保留完整 watch 装配。
#[tokio::test]
async fn subagent_context_inherits_channel_vars_without_watch_or_rules() {
    use crate::channels::hub::ChannelHub;
    use crate::channels::store::SqliteChannelStore;
    use crate::channels::ChannelStore;

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool.clone()));
    let channel_store = Arc::new(SqliteChannelStore::new(pool));

    let parent_id = SessionId::from("sess_watch_parent");
    let sub_id = SessionId::from("sub_route_child");
    session_store
        .create(NewSession::new(parent_id.clone()))
        .await
        .unwrap();
    session_store
        .create(NewSession {
            parent_id: Some(parent_id.clone()),
            template: Some("spy".to_string()),
            ..NewSession::new(sub_id.clone())
        })
        .await
        .unwrap();
    channel_store
        .save_mapping(
            "mock-feishu",
            "oc_watch",
            &parent_id,
            "oc_watch",
            None,
            crate::channels::MappingKind::Watch,
        )
        .await
        .unwrap();

    let tmp = tempfile::TempDir::new().unwrap();
    let data_dir = tmp.path();
    let role_dir = data_dir.join("agents").join("spy");
    std::fs::create_dir_all(&role_dir).unwrap();
    std::fs::write(
        role_dir.join("ROLE.md"),
        "SPY {{name}} ch={{channel}} plat={{platform}} chat={{chat_id}} watch={{is_watch_mode}} sub={{is_sub_agent}} routed={{channel_routed}}",
    )
    .unwrap();
    let chat_rules = data_dir.join("channels").join("rules");
    std::fs::create_dir_all(&chat_rules).unwrap();
    std::fs::write(chat_rules.join("oc_watch.md"), "CHAT_RULES_MARKER").unwrap();
    let sess_rules = data_dir.join("sessions").join("rules");
    std::fs::create_dir_all(&sess_rules).unwrap();
    std::fs::write(sess_rules.join("sub_route_child.md"), "SUB_RULES_MARKER").unwrap();

    let cfg: crate::config::Config = toml::from_str(
        r#"
[agent]
name = "Claw"

[[channels]]
name = "mock-feishu"
enabled = true

  [channels.platform]
  type = "feishu"
  app_id = "cli_test"
  app_secret = "secret"
"#,
    )
    .unwrap();
    let snapshot = crate::config::derive(&cfg).await;
    let config_store = crate::config::ConfigStore::new(snapshot, data_dir.join("config.toml"));

    let message_store: Arc<dyn MessageStore> = Arc::new(JsonlMessageStore::new(data_dir, data_dir));
    let event_bus = EventBus::new();
    let input_bus = InputBus::new();
    let rx = input_bus.subscribe_all();
    let mut shared = AgentShared::with_data_dir(
        config_store.clone(),
        None,
        None,
        Some(session_store),
        Some(message_store),
        None,
        None,
        Vec::new(),
        None,
        data_dir.to_path_buf(),
    );
    shared.channel_hub = Some(Arc::new(ChannelHub::new(channel_store)));
    let conductor = Conductor::new(
        Arc::new(shared),
        config_store,
        rx,
        Arc::clone(&event_bus),
        Arc::clone(&input_bus),
        data_dir.to_path_buf(),
        Arc::new(NotificationBus::new()),
        CancellationToken::new(),
    );

    let sub_ctx = conductor.resolve_session_context(&sub_id).await;
    assert_eq!(
        sub_ctx.base_prompt,
        "SPY Claw ch=mock-feishu plat=feishu chat=oc_watch watch=False sub=True routed=True"
    );

    let parent_ctx = conductor.resolve_session_context(&parent_id).await;
    assert!(
        parent_ctx.base_prompt.contains("You are Claw,"),
        "{}",
        parent_ctx.base_prompt
    );
    assert!(
        parent_ctx.base_prompt.contains("# Watch mode"),
        "{}",
        parent_ctx.base_prompt
    );
    assert!(
        parent_ctx.base_prompt.ends_with("CHAT_RULES_MARKER"),
        "{}",
        parent_ctx.base_prompt
    );
}

#[tokio::test]
async fn project_instruction_resolved_for_sessions_and_preview() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool.clone()));
    let project_store = Arc::new(crate::storage::SqliteProjectStore::new(pool));

    let tmp = tempfile::TempDir::new().unwrap();
    let data_dir = tmp.path();
    let proj_dir = data_dir.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj_dir_str = proj_dir.to_string_lossy().to_string();

    let pid = crate::types::ProjectId::new();
    project_store
        .create(&pid, "demo", &proj_dir_str, "关联路径：/tmp/shared")
        .await
        .unwrap();

    let parent_id = SessionId::from("sess_proj_parent");
    let sub_id = SessionId::from("sub_proj_child");
    let orphan_id = SessionId::from("sess_no_project");
    let cli_id = SessionId::from("sess_cli_in_proj");
    session_store
        .create(NewSession {
            project_id: Some(pid.clone()),
            working_dir: Some(proj_dir_str.clone()),
            ..NewSession::new(parent_id.clone())
        })
        .await
        .unwrap();
    session_store
        .create(NewSession {
            parent_id: Some(parent_id.clone()),
            project_id: Some(pid.clone()),
            working_dir: Some(proj_dir_str.clone()),
            ..NewSession::new(sub_id.clone())
        })
        .await
        .unwrap();
    session_store
        .create(NewSession::new(orphan_id.clone()))
        .await
        .unwrap();
    // CLI 创建的会话 project_id 为 None，仅靠 working_dir 归属项目。
    session_store
        .create(NewSession {
            working_dir: Some(proj_dir_str.clone()),
            ..NewSession::new(cli_id.clone())
        })
        .await
        .unwrap();

    let cfg: crate::config::Config = Default::default();
    let snapshot = crate::config::derive(&cfg).await;
    let config_store = crate::config::ConfigStore::new(snapshot, data_dir.join("config.toml"));
    let message_store: Arc<dyn MessageStore> = Arc::new(JsonlMessageStore::new(data_dir, data_dir));
    let event_bus = EventBus::new();
    let input_bus = InputBus::new();
    let rx = input_bus.subscribe_all();
    let shared = AgentShared::with_data_dir(
        config_store.clone(),
        None,
        None,
        Some(session_store),
        Some(message_store),
        None,
        None,
        Vec::new(),
        None,
        data_dir.to_path_buf(),
    )
    .with_project_store(Some(project_store.clone()));
    let conductor = Conductor::new(
        Arc::new(shared),
        config_store,
        rx,
        Arc::clone(&event_bus),
        Arc::clone(&input_bus),
        data_dir.to_path_buf(),
        Arc::new(NotificationBus::new()),
        CancellationToken::new(),
    );

    for sid in [&parent_id, &sub_id, &cli_id] {
        let ctx = conductor.resolve_session_context(sid).await;
        assert_eq!(
            ctx.project_instruction.as_deref(),
            Some("关联路径：/tmp/shared")
        );
    }
    assert_eq!(
        conductor
            .resolve_session_context(&orphan_id)
            .await
            .project_instruction,
        None
    );

    let preview = conductor
        .preview_system_prompt(Some(proj_dir.clone()), None, None)
        .await
        .unwrap();
    assert!(preview.contains("关联路径：/tmp/shared"), "{preview}");

    // 显式传 session_id 预览时按其 project_id 解析（即使 cwd 参数不同）。
    let other_dir = data_dir.join("elsewhere");
    std::fs::create_dir_all(&other_dir).unwrap();
    let by_sid = conductor
        .preview_system_prompt(Some(other_dir), Some(parent_id.0.as_str()), None)
        .await
        .unwrap();
    assert!(by_sid.contains("关联路径：/tmp/shared"), "{by_sid}");

    project_store.update(&pid, None, Some("  ")).await.unwrap();
    let cleared = conductor
        .preview_system_prompt(Some(proj_dir), None, None)
        .await
        .unwrap();
    assert!(!cleared.contains("关联路径"), "{cleared}");
}

/// preview 的 cwd 解析与 spawn 对齐：不传 working_dir 参数时按 session_id
/// 取会话落库的定型工作目录（所见即所得）；显式参数仍是覆盖。
#[tokio::test]
async fn preview_resolves_cwd_from_session_when_param_absent() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));

    let tmp = tempfile::TempDir::new().unwrap();
    let data_dir = tmp.path();
    let proj_dir = data_dir.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(proj_dir.join("AGENTS.md"), "PREVIEW_RULES_MARKER").unwrap();
    let proj_dir_str = proj_dir.to_string_lossy().to_string();

    let sid = SessionId::from("sess_preview_cwd");
    session_store
        .create(NewSession {
            working_dir: Some(proj_dir_str.clone()),
            ..NewSession::new(sid.clone())
        })
        .await
        .unwrap();

    let cfg: crate::config::Config = Default::default();
    let snapshot = crate::config::derive(&cfg).await;
    let config_store = crate::config::ConfigStore::new(snapshot, data_dir.join("config.toml"));
    let message_store: Arc<dyn MessageStore> = Arc::new(JsonlMessageStore::new(data_dir, data_dir));
    let event_bus = EventBus::new();
    let input_bus = InputBus::new();
    let rx = input_bus.subscribe_all();
    let shared = AgentShared::with_data_dir(
        config_store.clone(),
        None,
        None,
        Some(session_store),
        Some(message_store),
        None,
        None,
        Vec::new(),
        None,
        data_dir.to_path_buf(),
    );
    let conductor = Conductor::new(
        Arc::new(shared),
        config_store,
        rx,
        Arc::clone(&event_bus),
        Arc::clone(&input_bus),
        data_dir.to_path_buf(),
        Arc::new(NotificationBus::new()),
        CancellationToken::new(),
    );

    // 只给 session_id：cwd 解析到会话落库目录，AGENTS.md 出现在 skills 消息。
    let by_session = conductor
        .preview_system_prompt(None, Some(sid.0.as_str()), None)
        .await
        .unwrap();
    assert!(by_session.contains("PREVIEW_RULES_MARKER"), "{by_session}");
    assert!(
        by_session.contains(&format!("Workspace: {proj_dir_str}")),
        "env 行应显示会话落库目录:\n{by_session}"
    );

    // 显式 working_dir 参数仍是覆盖：指向别的目录就看不到该 AGENTS.md。
    let elsewhere = data_dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let by_param = conductor
        .preview_system_prompt(Some(elsewhere), Some(sid.0.as_str()), None)
        .await
        .unwrap();
    assert!(!by_param.contains("PREVIEW_RULES_MARKER"), "{by_param}");
}

#[tokio::test]
async fn explicit_empty_project_instruction_wins_over_cwd_project() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool.clone()));
    let project_store = Arc::new(crate::storage::SqliteProjectStore::new(pool));
    let tmp = tempfile::TempDir::new().unwrap();
    let data_dir = tmp.path();

    // 项目 A 归属会话但指令为空；会话 cwd 恰好落在指令非空的项目 B 目录。
    let proj_a = data_dir.join("a");
    let proj_b = data_dir.join("b");
    std::fs::create_dir_all(&proj_a).unwrap();
    std::fs::create_dir_all(&proj_b).unwrap();
    let pid_a = crate::types::ProjectId::new();
    let pid_b = crate::types::ProjectId::new();
    project_store
        .create(&pid_a, "A", &proj_a.to_string_lossy(), "")
        .await
        .unwrap();
    project_store
        .create(&pid_b, "B", &proj_b.to_string_lossy(), "B 的指令")
        .await
        .unwrap();

    let sid = SessionId::from("sess_explicit_a");
    session_store
        .create(NewSession {
            project_id: Some(pid_a),
            working_dir: Some(proj_b.to_string_lossy().to_string()),
            ..NewSession::new(sid.clone())
        })
        .await
        .unwrap();

    let cfg: crate::config::Config = Default::default();
    let snapshot = crate::config::derive(&cfg).await;
    let config_store = crate::config::ConfigStore::new(snapshot, data_dir.join("config.toml"));
    let message_store: Arc<dyn MessageStore> = Arc::new(JsonlMessageStore::new(data_dir, data_dir));
    let event_bus = EventBus::new();
    let input_bus = InputBus::new();
    let rx = input_bus.subscribe_all();
    let shared = AgentShared::with_data_dir(
        config_store.clone(),
        None,
        None,
        Some(session_store),
        Some(message_store),
        None,
        None,
        Vec::new(),
        None,
        data_dir.to_path_buf(),
    )
    .with_project_store(Some(project_store));
    let conductor = Conductor::new(
        Arc::new(shared),
        config_store,
        rx,
        Arc::clone(&event_bus),
        Arc::clone(&input_bus),
        data_dir.to_path_buf(),
        Arc::new(NotificationBus::new()),
        CancellationToken::new(),
    );

    let ctx = conductor.resolve_session_context(&sid).await;
    assert_eq!(
        ctx.project_instruction, None,
        "空指令项目 A 不应串用目录项目 B"
    );
}

// ── 会话树级别共享 ─────────────────────────────────────────────

/// 级别属于会话树：根与子会话共享同一级别单元，`set_permission_level`
/// 写一次全树生效（无级联、无快照复制）。防御分支：父级单元缺失时按
/// 父级记录解析（此处 sub 先于 root 构建，正好覆盖）。
#[tokio::test]
async fn tree_level_is_shared_between_root_and_sub_sessions() {
    use crate::permission::Level;
    let h = orphan_harness(&SessionId::from("sub_tree"), true).await;
    let store = &h.session_store;
    let parent = SessionId::from("sess_parent");
    store
        .update_auto_approve_level(&parent, "caution")
        .await
        .unwrap();
    let sub_id = SessionId::from("sub_tree");
    let sub_info = store.get(&sub_id).await.unwrap().unwrap();
    let root_info = store.get(&parent).await.unwrap().unwrap();

    // 子先于根构建：树单元按父级记录（caution）新建，根随后共享同一单元。
    let sub_ps = h.conductor.build_permission_state(Some(&sub_info)).await;
    let root_ps = h.conductor.build_permission_state(Some(&root_info)).await;
    assert_eq!(sub_ps.get_auto_approve_level().await, Level::Caution);
    assert_eq!(root_ps.get_auto_approve_level().await, Level::Caution);

    // 改树根级别：全树即时生效。
    assert!(
        h.conductor
            .set_permission_level(&parent, Level::Dangerous)
            .await
    );
    assert_eq!(root_ps.get_auto_approve_level().await, Level::Dangerous);
    assert_eq!(
        sub_ps.get_auto_approve_level().await,
        Level::Dangerous,
        "子会话共享树根级别单元，改动即时生效"
    );

    // 树根不在 active（从未 spawn）也能通过树单元接收更新。
    assert!(h.conductor.set_permission_level(&parent, Level::Safe).await);
    assert_eq!(sub_ps.get_auto_approve_level().await, Level::Safe);
}

/// 墓碑清除树单元；已构建的 PermissionState 持有 Arc 克隆不受影响
///（子会话仍按最后已知级别跑，重建时才按新树重新解析）。
#[tokio::test]
async fn tombstone_clears_tree_level_but_live_states_keep_their_cell() {
    use crate::permission::Level;
    let h = orphan_harness(&SessionId::from("sub_tomb"), true).await;
    let parent = SessionId::from("sess_parent");
    h.session_store
        .update_auto_approve_level(&parent, "caution")
        .await
        .unwrap();
    let root_info = h.session_store.get(&parent).await.unwrap().unwrap();
    let sub_info = h
        .session_store
        .get(&SessionId::from("sub_tomb"))
        .await
        .unwrap()
        .unwrap();
    let root_ps = h.conductor.build_permission_state(Some(&root_info)).await;
    let sub_ps = h.conductor.build_permission_state(Some(&sub_info)).await;
    assert_eq!(sub_ps.get_auto_approve_level().await, Level::Caution);

    h.conductor.tombstone_session(&parent);
    assert!(
        h.conductor
            .set_permission_level(&parent, Level::Dangerous)
            .await
            == false,
        "墓碑后树单元已清，写不进去了"
    );
    // 在跑的子会话持有单元克隆：值保持最后已知级别，不再跟随任何更新。
    assert_eq!(sub_ps.get_auto_approve_level().await, Level::Caution);

    // 重建（新树）按父级记录解析。
    let rebuilt = h.conductor.build_permission_state(Some(&sub_info)).await;
    assert_eq!(
        rebuilt.get_auto_approve_level().await,
        Level::Caution,
        "父级记录未改写（墓碑不清记录），重建解析不变"
    );
}

/// 父级记录不可解析（无 store 的退化配置）时，继承会话回落 Caution：
/// 方向偏保守（多要确认），不会悄悄放大自动批准。
#[tokio::test]
async fn inherited_level_falls_back_to_caution_without_parent_record() {
    use crate::permission::Level;
    // with_parent=false → 子记录 parent_id 为 NULL，且 harness 有 store
    // 但记录无父级——直接构造无父级的 SessionInfo 更贴近该分支。
    let h = orphan_harness(&SessionId::from("sub_orphan"), false).await;
    let info = h
        .session_store
        .get(&SessionId::from("sub_orphan"))
        .await
        .unwrap()
        .unwrap();
    let ps = h.conductor.build_permission_state(Some(&info)).await;
    assert_eq!(ps.get_auto_approve_level().await, Level::Caution);
}
