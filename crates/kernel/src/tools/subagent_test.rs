use super::{agent_prefix, subagent_prompt, SubagentTool, SUBAGENT_TOOL_NAME};
use crate::agent::{AgentShared, SubAgentMode};
use crate::comms::{EventBus, InputBus};
use crate::permission::{Level, PermissionState};
use crate::storage::migrations::run_migrations;
use crate::storage::{NewSession, SessionStore, SqliteSessionStore};
use crate::tools::{Tool, ToolExecCtx};
use crate::types::SessionId;
use std::sync::Arc;

#[tokio::test]
async fn schema_does_not_accept_agent_id() {
    let tool = SubagentTool::new(
        std::sync::Arc::new(AgentShared::new(
            Default::default(),
            String::new(),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
        )),
        InputBus::new(),
        SessionId::from("parent_session"),
    );
    let schema = tool.schema();

    assert_eq!(tool.name(), SUBAGENT_TOOL_NAME);
    assert!(schema["properties"].get("agent_id").is_none());
    assert_eq!(
        schema["required"],
        serde_json::json!(["description", "prompt"])
    );
    assert!(tool.desc().contains("Defaults to async"));
    assert!(tool.desc().contains("`wait_for_completion: false`"));
    assert!(tool.desc().contains("`post_message`"));
    assert!(tool.desc().contains("`wait_for_completion: true`"));
    assert_eq!(
        schema["properties"]["wait_for_completion"]["default"],
        serde_json::json!(false)
    );
}

#[tokio::test]
async fn omitted_wait_for_completion_defaults_to_async() {
    let (f, parent_id) = template_fixture(None).await;
    let mut input_subscriber = f.input_bus.subscribe_all();
    let cancel = tokio_util::sync::CancellationToken::new();

    let out = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        f.tool.exec(
            serde_json::json!({
                "description": "default async",
                "prompt": "do the thing",
            }),
            crate::tools::ToolExecCtx {
                cancel_token: Some(cancel),
                ..ToolExecCtx::new("call_1", ".", parent_id.as_str())
            },
        ),
    )
    .await
    .expect("omitted wait_for_completion must not block")
    .unwrap();

    assert!(output_text(&out).contains("spawned in background"));

    let (subagent_id, input) =
        tokio::time::timeout(std::time::Duration::from_secs(3), input_subscriber.recv())
            .await
            .expect("task steer must be published")
            .unwrap();
    let crate::agent::AgentInput::Steer {
        content: blocks, ..
    } = input
    else {
        panic!("expected task steer");
    };
    let prompt: String = blocks.iter().filter_map(|b| b.as_text()).collect();
    assert!(prompt.contains("You are running asynchronously"));
    assert!(prompt.contains(parent_id.as_str()));

    f.event_bus
        .publish(
            subagent_id.clone(),
            crate::event::Envelope::new(
                subagent_id.clone(),
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state: crate::event::AgentStatus::Stopped {
                        reason: crate::event::StopReason::Completed {
                            finish_reason: None,
                        },
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();

    let (target, input) =
        tokio::time::timeout(std::time::Duration::from_secs(3), input_subscriber.recv())
            .await
            .expect("completion steer must be published")
            .unwrap();
    assert_eq!(target, parent_id);
    let crate::agent::AgentInput::Steer {
        content: blocks, ..
    } = input
    else {
        panic!("expected completion steer");
    };
    let text: String = blocks.iter().filter_map(|b| b.as_text()).collect();
    assert!(text.contains("completed"), "{text}");
}

#[tokio::test]
async fn subagent_inherits_current_runtime_auto_approve_level() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let parent_id = SessionId::from("parent_session");
    session_store
        .create(NewSession {
            auto_approve_level: Some(Level::Safe.as_str().to_string()),
            ..NewSession::new(parent_id.clone())
        })
        .await
        .unwrap();

    let permission_state = PermissionState::new(Level::Safe);
    permission_state
        .set_auto_approve_level(Level::Dangerous)
        .await;
    let event_bus = Arc::new(EventBus::new());
    let shared = Arc::new(
        AgentShared::new(
            Default::default(),
            String::new(),
            None,
            None,
            Some(Arc::clone(&session_store)),
            None,
            None,
            Some(permission_state),
            Vec::new(),
            None,
        )
        .with_event_bus(Arc::clone(&event_bus)),
    );
    let input_bus = InputBus::new();
    let mut input_subscriber = input_bus.subscribe_all();
    let tool = SubagentTool::new(shared, input_bus, parent_id.clone());

    let exec = tokio::spawn(async move {
        tool.exec(
            serde_json::json!({
                "description": "Check inheritance",
                "prompt": "Report the inherited permission level.",
                "wait_for_completion": true
            }),
            ToolExecCtx::new("call_1", ".", parent_id.as_str()),
        )
        .await
    });

    let (subagent_id, _) = input_subscriber.recv().await.unwrap();
    let child = session_store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(child.auto_approve_level.as_deref(), Some("dangerous"));

    event_bus
        .publish(
            subagent_id.clone(),
            crate::event::Envelope::new(
                subagent_id,
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state: crate::event::AgentStatus::Stopped {
                        reason: crate::event::StopReason::Completed {
                            finish_reason: None,
                        },
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();
    exec.await.unwrap().unwrap();
}

#[test]
fn agent_results_use_the_shared_from_agent_prefix() {
    assert_eq!(
        agent_prefix(&SessionId::from("sub_123"), "Review complete"),
        "[From Agent: sub_123] Review complete"
    );
}

#[test]
fn async_prompt_includes_parent_agent_id_and_post_message_guidance() {
    let prompt = subagent_prompt(
        "Review the implementation.".to_string(),
        SubAgentMode::Async,
        &SessionId::from("parent_session"),
    );

    assert!(prompt.contains("Your parent agent ID is `parent_session`"));
    assert!(prompt.contains("Use the `post_message` tool with this ID"));
    assert!(prompt.ends_with("Review the implementation."));
}

#[test]
fn sync_prompt_is_unchanged() {
    let original = "Review the implementation.";

    assert_eq!(
        subagent_prompt(
            original.to_string(),
            SubAgentMode::Sync,
            &SessionId::from("parent_session"),
        ),
        original
    );
}

// ── template 参数 ───────────────────────────────────────────────────────

struct TemplateFixture {
    tool: SubagentTool,
    session_store: Arc<dyn SessionStore>,
    event_bus: Arc<EventBus>,
    input_bus: Arc<InputBus>,
}

async fn template_fixture(parent_working_dir: Option<&str>) -> (TemplateFixture, SessionId) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let parent_id = SessionId::from("parent_session");
    session_store
        .create(NewSession {
            working_dir: parent_working_dir.map(str::to_string),
            model_key: Some("parent-model".to_string()),
            ..NewSession::new(parent_id.clone())
        })
        .await
        .unwrap();

    let event_bus = EventBus::new();
    let models: std::collections::BTreeMap<String, crate::provider::ModelConfig> =
        ["parent-model", "child-model", "default-model"]
            .into_iter()
            .map(|name| {
                (
                    name.to_string(),
                    crate::provider::ModelConfig {
                        name: name.to_string(),
                        ..crate::provider::ModelConfig::default()
                    },
                )
            })
            .collect();
    let shared = Arc::new(
        AgentShared::new(
            Arc::new(models),
            "default-model".to_string(),
            None,
            None,
            Some(Arc::clone(&session_store)),
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .with_event_bus(Arc::clone(&event_bus)),
    );
    let input_bus = InputBus::new();
    let tool = SubagentTool::new(shared, input_bus.clone(), parent_id.clone());
    (
        TemplateFixture {
            tool,
            session_store,
            event_bus,
            input_bus,
        },
        parent_id,
    )
}

fn output_text(out: &crate::types::ToolOutput) -> String {
    out.contents.iter().filter_map(|b| b.as_text()).collect()
}

/// 驱动一次 sync spawn 直到拿到 subagent id，随后用 Completed 事件收尾。
/// `template` / `model` 传 `Some` 会带上对应键，`None` 表示完全不传该键。
async fn run_spawn_opt(
    f: TemplateFixture,
    parent_id: SessionId,
    template: Option<&str>,
    model: Option<&str>,
) -> SessionId {
    let mut input_subscriber = f.input_bus.subscribe_all();
    let mut args = serde_json::json!({
        "description": "templated spawn",
        "prompt": "do the thing",
        "wait_for_completion": true,
    });
    if let Some(t) = template {
        args["template"] = serde_json::Value::String(t.to_string());
    }
    if let Some(m) = model {
        args["model"] = serde_json::Value::String(m.to_string());
    }
    let exec = tokio::spawn(async move {
        f.tool
            .exec(args, ToolExecCtx::new("call_1", ".", parent_id.as_str()))
            .await
    });

    let (subagent_id, _) = input_subscriber.recv().await.unwrap();

    // 让等待中的 exec 收尾
    let event_bus = Arc::clone(&f.event_bus);
    let sid = subagent_id.clone();
    event_bus
        .publish(
            sid.clone(),
            crate::event::Envelope::new(
                sid,
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state: crate::event::AgentStatus::Stopped {
                        reason: crate::event::StopReason::Completed {
                            finish_reason: None,
                        },
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();
    exec.await.unwrap().unwrap();
    subagent_id
}

async fn run_spawn(f: TemplateFixture, parent_id: SessionId, template: &str) -> SessionId {
    run_spawn_opt(f, parent_id, Some(template), None).await
}

#[tokio::test]
async fn spawn_with_builtin_template_records_name_and_inherits_model() {
    let (f, parent_id) = template_fixture(None).await;
    let store = Arc::clone(&f.session_store);
    let subagent_id = run_spawn(f, parent_id, "verifier").await;

    let child = store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(child.template.as_deref(), Some("verifier"));
    // verifier 不带 model_key → 继承父 session
    assert_eq!(child.model_key.as_deref(), Some("parent-model"));
}

#[tokio::test]
async fn spawn_with_workspace_template_records_name_and_inherits_model() {
    let dir = std::env::temp_dir().join(format!("yomi-subtmpl-test-{}", std::process::id()));
    let role_dir = dir.join(".yomi/agents/fast");
    std::fs::create_dir_all(&role_dir).unwrap();
    // 纯 markdown 格式：全文即角色 SP
    std::fs::write(role_dir.join("ROLE.md"), "你是快速执行者。\n").unwrap();

    let (f, parent_id) = template_fixture(Some(dir.to_str().unwrap())).await;
    let store = Arc::clone(&f.session_store);
    let subagent_id = run_spawn(f, parent_id, "fast").await;

    let child = store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(child.template.as_deref(), Some("fast"));
    assert_eq!(child.model_key.as_deref(), Some("parent-model"));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn spawn_without_template_spawns_plain_and_inherits_model() {
    let (f, parent_id) = template_fixture(None).await;
    let store = Arc::clone(&f.session_store);
    let subagent_id = run_spawn_opt(f, parent_id, None, None).await;

    let child = store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(child.template, None);
    assert_eq!(child.model_key.as_deref(), Some("parent-model"));
}

#[tokio::test]
async fn empty_or_blank_template_acts_like_none() {
    for blank in ["", "   ", "\t\n"] {
        let (f, parent_id) = template_fixture(None).await;
        let store = Arc::clone(&f.session_store);
        let subagent_id = run_spawn_opt(f, parent_id, Some(blank), None).await;

        let child = store.get(&subagent_id).await.unwrap().unwrap();
        assert_eq!(
            child.template, None,
            "blank template {blank:?} should mean no role"
        );
        assert_eq!(child.model_key.as_deref(), Some("parent-model"));
    }
}

#[tokio::test]
async fn unknown_template_errors_with_available_list() {
    let (f, parent_id) = template_fixture(None).await;
    let out = f
        .tool
        .exec(
            serde_json::json!({
                "description": "bad template",
                "prompt": "noop",
                "template": "no-such-role",
            }),
            ToolExecCtx::new("call_1", ".", parent_id.as_str()),
        )
        .await
        .unwrap();

    let text = output_text(&out);
    assert!(text.contains("unknown template 'no-such-role'"));
    assert!(text.contains("verifier (builtin)"));
    // 找不到时提示 template 可选、可省略
    assert!(text.contains("optional"));
}

// ── model 参数 ──────────────────────────────────────────────────────────

#[tokio::test]
async fn spawn_with_explicit_model_overrides_parent() {
    let (f, parent_id) = template_fixture(None).await;
    let store = Arc::clone(&f.session_store);
    let subagent_id = run_spawn_opt(f, parent_id, None, Some("child-model")).await;

    let child = store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(child.model_key.as_deref(), Some("child-model"));
}

#[tokio::test]
async fn spawn_with_template_and_explicit_model_keeps_both() {
    let (f, parent_id) = template_fixture(None).await;
    let store = Arc::clone(&f.session_store);
    let subagent_id = run_spawn_opt(f, parent_id, Some("verifier"), Some("child-model")).await;

    let child = store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(child.template.as_deref(), Some("verifier"));
    assert_eq!(child.model_key.as_deref(), Some("child-model"));
}

#[tokio::test]
async fn spawn_with_default_model_clears_inherited_pin() {
    let (f, parent_id) = template_fixture(None).await;
    let store = Arc::clone(&f.session_store);
    let subagent_id = run_spawn_opt(f, parent_id, None, Some("default-model")).await;

    let child = store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(
        child.model_key, None,
        "显式选默认模型不钉选，也不继承父会话钉选"
    );
}

#[tokio::test]
async fn empty_or_blank_model_inherits_parent() {
    for blank in ["", "   ", "\t\n"] {
        let (f, parent_id) = template_fixture(None).await;
        let store = Arc::clone(&f.session_store);
        let subagent_id = run_spawn_opt(f, parent_id, None, Some(blank)).await;

        let child = store.get(&subagent_id).await.unwrap().unwrap();
        assert_eq!(child.model_key.as_deref(), Some("parent-model"));
    }
}

#[tokio::test]
async fn spawn_without_model_and_unpinned_parent_leaves_model_unpinned() {
    let (f, parent_id) = template_fixture(None).await;
    let store = Arc::clone(&f.session_store);
    store.clear_model_key(&parent_id).await.unwrap();

    let subagent_id = run_spawn_opt(f, parent_id, None, None).await;
    let child = store.get(&subagent_id).await.unwrap().unwrap();
    assert_eq!(child.model_key, None);
}

#[tokio::test]
async fn unknown_model_errors_with_available_list_and_spawns_nothing() {
    let (f, parent_id) = template_fixture(None).await;
    let out = f
        .tool
        .exec(
            serde_json::json!({
                "description": "bad model",
                "prompt": "noop",
                "model": "no-such-model",
            }),
            ToolExecCtx::new("call_1", ".", parent_id.as_str()),
        )
        .await
        .unwrap();

    assert!(out.is_error);
    let text = output_text(&out);
    assert!(text.contains("unknown model 'no-such-model'"));
    assert!(text.contains("child-model"));
    assert!(text.contains("default-model"));
    assert!(text.contains("parent-model"));
    assert!(text.contains("Omit 'model'"));
    assert!(f
        .session_store
        .list_subagents(&parent_id)
        .await
        .unwrap()
        .is_empty());
}

/// 事件流捕获最终答案（2026-08-21 e2e 实锤的既有 bug：Stopped 后读
/// store 与 conductor 异步落盘竞态，sync 首轮返回偶发为空）。答案
/// 必须来自 `MessageAdded` 事件本体——本用例不配置 `message_store`，
/// store 兜底路径不存在；同时钉住 claim 插入路径。
#[tokio::test]
async fn sync_result_comes_from_event_stream_not_store() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let parent_id = SessionId::from("parent_session");
    session_store
        .create(NewSession::new(parent_id.clone()))
        .await
        .unwrap();

    let event_bus = EventBus::new();
    let shared = Arc::new(
        AgentShared::new(
            Default::default(),
            String::new(),
            None,
            None,
            Some(Arc::clone(&session_store)),
            None, // message_store 缺省：答案只能来自事件流
            None,
            None,
            Vec::new(),
            None,
        )
        .with_event_bus(Arc::clone(&event_bus)),
    );
    let claims = Arc::clone(&shared.subagent_claims);
    let input_bus = InputBus::new();
    let tool = SubagentTool::new(shared, input_bus.clone(), parent_id.clone());
    let mut input_subscriber = input_bus.subscribe_all();

    let exec = tokio::spawn(async move {
        tool.exec(
            serde_json::json!({
                "description": "stream capture",
                "prompt": "answer from the stream",
                "wait_for_completion": true,
            }),
            ToolExecCtx::new("call_1", ".", parent_id.as_str()),
        )
        .await
    });
    let (subagent_id, _) = input_subscriber.recv().await.unwrap();
    assert!(
        claims.contains(&subagent_id),
        "run_subagent must claim the first completion"
    );

    let publish_answer = |text: &str| {
        let msg = Arc::new(crate::types::Message {
            role: crate::types::Role::Assistant,
            content: vec![crate::types::ContentBlock::Text {
                text: text.to_string(),
            }],
            ..Default::default()
        });
        event_bus
            .publish(
                subagent_id.clone(),
                crate::event::Envelope::new(
                    subagent_id.clone(),
                    crate::event::Event::Internal(crate::event::InternalEvent::MessageAdded {
                        message: msg,
                    }),
                ),
            )
            .unwrap();
    };
    publish_answer("中间答案（被覆盖）");
    publish_answer("流里的最终答案");
    event_bus
        .publish(
            subagent_id.clone(),
            crate::event::Envelope::new(
                subagent_id.clone(),
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state: crate::event::AgentStatus::Stopped {
                        reason: crate::event::StopReason::Completed {
                            finish_reason: None,
                        },
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();

    let out = exec.await.unwrap().unwrap();
    let text = output_text(&out);
    assert!(
        text.contains("流里的最终答案"),
        "final answer must come from the event stream: {text}"
    );
    assert!(
        !text.contains("中间答案"),
        "last assistant text wins: {text}"
    );
}

/// 驱动一次 sync spawn，可选先投一条 assistant 文本，再以给定
/// `StopReason` 收尾，返回工具输出。
async fn run_sync_until_stop(
    partial: Option<&str>,
    reason: crate::event::StopReason,
) -> crate::types::ToolOutput {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let parent_id = SessionId::from("parent_session");
    session_store
        .create(NewSession::new(parent_id.clone()))
        .await
        .unwrap();

    let event_bus = EventBus::new();
    let shared = Arc::new(
        AgentShared::new(
            Default::default(),
            String::new(),
            None,
            None,
            Some(Arc::clone(&session_store)),
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .with_event_bus(Arc::clone(&event_bus)),
    );
    let input_bus = InputBus::new();
    let tool = SubagentTool::new(shared, input_bus.clone(), parent_id.clone());
    let mut input_subscriber = input_bus.subscribe_all();

    let exec = tokio::spawn(async move {
        tool.exec(
            serde_json::json!({
                "description": "cancel me",
                "prompt": "work",
                "wait_for_completion": true,
            }),
            ToolExecCtx::new("call_1", ".", parent_id.as_str()),
        )
        .await
    });
    let (subagent_id, _) = input_subscriber.recv().await.unwrap();

    if let Some(text) = partial {
        let msg = Arc::new(crate::types::Message {
            role: crate::types::Role::Assistant,
            content: vec![crate::types::ContentBlock::Text {
                text: text.to_string(),
            }],
            ..Default::default()
        });
        event_bus
            .publish(
                subagent_id.clone(),
                crate::event::Envelope::new(
                    subagent_id.clone(),
                    crate::event::Event::Internal(crate::event::InternalEvent::MessageAdded {
                        message: msg,
                    }),
                ),
            )
            .unwrap();
    }
    event_bus
        .publish(
            subagent_id.clone(),
            crate::event::Envelope::new(
                subagent_id.clone(),
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state: crate::event::AgentStatus::Stopped {
                        reason,
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();

    exec.await.unwrap().unwrap()
}

#[tokio::test]
async fn sync_failure_is_tool_error_with_or_without_partial_output() {
    let reasons = [
        (
            crate::event::StopReason::Failed {
                error: "provider boom".to_string(),
            },
            "provider boom",
        ),
        (
            crate::event::StopReason::MaxIterations { reached: 10 },
            "allowed iterations",
        ),
        (
            crate::event::StopReason::ToolLoop {
                tool: "read".to_string(),
                count: 4,
            },
            "`read` was called 4 times",
        ),
    ];
    for (reason, expected_error) in reasons {
        for partial in [None, Some("已完成的检查")] {
            let out = run_sync_until_stop(partial, reason.clone()).await;
            assert!(out.is_error, "failed subagent must set is_error: {out:?}");
            let text = output_text(&out);
            assert!(text.contains(expected_error), "{text}");
            if let Some(partial) = partial {
                assert!(text.contains(partial), "{text}");
            }
        }
    }
}

/// sync 取消的返回必须指出：会话保留、可用 `post_message` 以同一
/// agent id 唤醒续做（原裸 "cancelled" 让 parent 无从得知可恢复）。
#[tokio::test]
async fn sync_cancel_without_output_hints_post_message_resume() {
    let out = run_sync_until_stop(
        None,
        crate::event::StopReason::Cancelled {
            operation: Some("streaming".to_string()),
        },
    )
    .await;
    assert!(!out.is_error, "cancel is not a tool error: {out:?}");
    let text = output_text(&out);
    assert!(text.contains("cancelled"), "{text}");
    assert!(
        text.contains("by the user"),
        "cancel result must attribute the interruption to the user: {text}"
    );
    assert!(
        text.contains("post_message"),
        "cancel result must point to post_message resume: {text}"
    );
}

#[tokio::test]
async fn sync_cancel_keeps_partial_output_and_hint() {
    let out = run_sync_until_stop(
        Some("做了一半的答案"),
        crate::event::StopReason::Cancelled { operation: None },
    )
    .await;
    assert!(!out.is_error, "cancel is not a tool error: {out:?}");
    let text = output_text(&out);
    assert!(text.contains("做了一半的答案"), "{text}");
    assert!(text.contains("post_message"), "{text}");
}

/// 发版评审 should-fix：async 等待被取消时回收 claim——否则 subagent
/// 幸存完成后 conductor 消费残留 claim 跳过转运，答案蒸发。
#[tokio::test]
async fn async_cancel_reclaims_subagent_claim() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let parent_id = SessionId::from("parent_session");
    session_store
        .create(NewSession::new(parent_id.clone()))
        .await
        .unwrap();

    let event_bus = EventBus::new();
    let shared = Arc::new(
        AgentShared::new(
            Default::default(),
            String::new(),
            None,
            None,
            Some(Arc::clone(&session_store)),
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .with_event_bus(Arc::clone(&event_bus)),
    );
    let claims = Arc::clone(&shared.subagent_claims);
    let input_bus = InputBus::new();
    let tool = SubagentTool::new(shared, input_bus.clone(), parent_id.clone());
    let mut input_subscriber = input_bus.subscribe_all();
    let cancel = tokio_util::sync::CancellationToken::new();

    let out = tool
        .exec(
            serde_json::json!({
                "description": "cancel reclaim",
                "prompt": "run in background",
                "wait_for_completion": false,
            }),
            crate::tools::ToolExecCtx {
                cancel_token: Some(cancel.clone()),
                ..ToolExecCtx::new("call_1", ".", parent_id.as_str())
            },
        )
        .await
        .unwrap();
    assert!(output_text(&out).contains("spawned in background"));

    // 任务 steer 发布时 claim 已插入（run_subagent 先声明后发布）。
    let (subagent_id, _) = input_subscriber.recv().await.unwrap();
    assert!(claims.contains(&subagent_id), "claim must be inserted");

    cancel.cancel();

    // 取消臂回收 claim（轮询至 3s 超时）。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while claims.contains(&subagent_id) {
        assert!(
            std::time::Instant::now() < deadline,
            "claim was not reclaimed after async cancel"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // 发给 parent 的取消 steer 同样带 post_message 唤醒提示（与 sync 一致）。
    let (target, input) =
        tokio::time::timeout(std::time::Duration::from_secs(3), input_subscriber.recv())
            .await
            .expect("cancel steer must be published")
            .unwrap();
    assert_eq!(target, parent_id);
    let crate::agent::AgentInput::Steer {
        content: blocks, ..
    } = input
    else {
        panic!("expected Steer input for the cancel notification");
    };
    let text: String = blocks.iter().filter_map(|b| b.as_text()).collect();
    assert!(text.contains("cancelled"), "{text}");
    assert!(
        text.contains("post_message"),
        "async cancel steer must point to post_message resume: {text}"
    );
}

/// async 直接取消 subagent（非等待臂取消）：Stopped(Cancelled) 收尾时
/// 部分产出保留、提示不丢（review nit：该分支原无覆盖）。
#[tokio::test]
async fn async_direct_cancel_keeps_partial_output_and_hint() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let parent_id = SessionId::from("parent_session");
    session_store
        .create(NewSession::new(parent_id.clone()))
        .await
        .unwrap();

    let event_bus = EventBus::new();
    let shared = Arc::new(
        AgentShared::new(
            Default::default(),
            String::new(),
            None,
            None,
            Some(Arc::clone(&session_store)),
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .with_event_bus(Arc::clone(&event_bus)),
    );
    let input_bus = InputBus::new();
    let tool = SubagentTool::new(shared, input_bus.clone(), parent_id.clone());
    let mut input_subscriber = input_bus.subscribe_all();
    let cancel = tokio_util::sync::CancellationToken::new();

    let out = tool
        .exec(
            serde_json::json!({
                "description": "direct cancel",
                "prompt": "run in background",
                "wait_for_completion": false,
            }),
            crate::tools::ToolExecCtx {
                cancel_token: Some(cancel.clone()),
                ..ToolExecCtx::new("call_1", ".", parent_id.as_str())
            },
        )
        .await
        .unwrap();
    assert!(output_text(&out).contains("spawned in background"));

    // recv 到任务 steer 即保证 run_subagent 已订阅事件流。
    let (subagent_id, _) = input_subscriber.recv().await.unwrap();
    let msg = Arc::new(crate::types::Message {
        role: crate::types::Role::Assistant,
        content: vec![crate::types::ContentBlock::Text {
            text: "async 半成品".to_string(),
        }],
        ..Default::default()
    });
    event_bus
        .publish(
            subagent_id.clone(),
            crate::event::Envelope::new(
                subagent_id.clone(),
                crate::event::Event::Internal(crate::event::InternalEvent::MessageAdded {
                    message: msg,
                }),
            ),
        )
        .unwrap();
    event_bus
        .publish(
            subagent_id.clone(),
            crate::event::Envelope::new(
                subagent_id.clone(),
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state: crate::event::AgentStatus::Stopped {
                        reason: crate::event::StopReason::Cancelled { operation: None },
                        origin: None,
                    },
                }),
            ),
        )
        .unwrap();

    let (target, input) =
        tokio::time::timeout(std::time::Duration::from_secs(3), input_subscriber.recv())
            .await
            .expect("cancel steer must be published")
            .unwrap();
    assert_eq!(target, parent_id);
    let crate::agent::AgentInput::Steer {
        content: blocks, ..
    } = input
    else {
        panic!("expected Steer input for the cancel notification");
    };
    let text: String = blocks.iter().filter_map(|b| b.as_text()).collect();
    assert!(text.contains("async 半成品"), "{text}");
    assert!(text.contains("cancelled"), "{text}");
    assert!(text.contains("post_message"), "{text}");
}
