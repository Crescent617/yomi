use super::{
    agent_prefix, last_assistant_text, subagent_prompt, SubagentOutcome, SubagentTool,
    SUBAGENT_TOOL_NAME,
};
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
    let desc = tool.desc();
    let wait_desc = schema["properties"]["wait_for_completion"]["description"]
        .as_str()
        .unwrap();
    assert!(wait_desc.contains("user steer"), "{wait_desc}");
    assert!(wait_desc.contains("moves it to background"), "{wait_desc}");
    assert!(!desc.contains("user message arrives"), "{desc}");
    assert!(!desc.contains("handoff note"), "{desc}");
    assert!(!wait_desc.contains("arriving user message"), "{wait_desc}");
    assert!(!schema["properties"]["template"]["description"]
        .as_str()
        .unwrap()
        .contains("详见"));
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
                tool_search_context: None,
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
async fn subagent_session_level_is_inherited_not_snapshotted() {
    // 级别属于会话树：子会话记录保持 NULL（继承），不再快照复制父级
    // 运行时值——此前 spawn 时的快照会让"改父级别"对子代理不生效。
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
    assert_eq!(
        child.auto_approve_level, None,
        "子会话不持有级别：spawn 时共享树根级别单元，而非复制快照"
    );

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
            "max iterations reached",
        ),
        (
            crate::event::StopReason::ToolLoop {
                tool: "read".to_string(),
                count: 4,
            },
            "tool loop",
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

#[test]
fn outcome_renderers_share_one_body_across_channels() {
    let outcome = SubagentOutcome {
        text: "半截产出".to_string(),
        reason: crate::event::StopReason::Failed {
            error: "boom".to_string(),
        },
    };
    let sid = SessionId::from("sub_shared");
    let body = "[error: boom]\n\n半截产出";

    let tool_out = outcome.to_tool_output(&sid);
    assert!(tool_out.is_error);
    assert_eq!(
        output_text(&tool_out),
        format!("[From Agent: sub_shared] {body}")
    );
    assert_eq!(
        outcome.to_async_text(&sid, "review"),
        format!("[From Agent: sub_shared] Subagent 'review' failed:\n{body}")
    );
    assert_eq!(
        outcome.to_follow_up_text(&sid),
        format!("[From Agent: sub_shared] Follow-up reply\n{body}")
    );
}

#[test]
fn outcome_completed_and_cancelled_are_not_tool_errors() {
    let sid = SessionId::from("sub_status");
    for reason in [
        crate::event::StopReason::Completed {
            finish_reason: None,
        },
        crate::event::StopReason::Cancelled { operation: None },
    ] {
        let outcome = SubagentOutcome {
            text: "正文".to_string(),
            reason,
        };
        assert!(!outcome.to_tool_output(&sid).is_error);
    }
}

#[test]
fn outcome_empty_completed_output_uses_placeholder() {
    let outcome = SubagentOutcome {
        text: String::new(),
        reason: crate::event::StopReason::Completed {
            finish_reason: None,
        },
    };
    let sid = SessionId::from("sub_empty");
    let out = outcome.to_tool_output(&sid);
    assert!(!out.is_error);
    assert_eq!(
        output_text(&out),
        "[From Agent: sub_empty] [completed with no text output]"
    );
    assert_eq!(
        outcome.to_follow_up_text(&sid),
        "[From Agent: sub_empty] Follow-up reply\n[completed with no text output]"
    );
}

#[test]
fn outcome_failure_without_partial_output_has_no_blank_shell() {
    let outcome = SubagentOutcome {
        text: String::new(),
        reason: crate::event::StopReason::Failed {
            error: "boom".to_string(),
        },
    };
    let sid = SessionId::from("sub_failed_empty");
    let out = outcome.to_tool_output(&sid);
    assert!(out.is_error);
    assert_eq!(
        output_text(&out),
        "[From Agent: sub_failed_empty] [error: boom]"
    );
    assert_eq!(
        outcome.to_async_text(&sid, "review"),
        "[From Agent: sub_failed_empty] Subagent 'review' failed:\n[error: boom]"
    );
    assert_eq!(
        outcome.to_follow_up_text(&sid),
        "[From Agent: sub_failed_empty] Follow-up reply\n[error: boom]"
    );
}

#[test]
fn last_assistant_text_skips_empty_trailing_assistant_messages() {
    let messages = vec![
        crate::types::Message {
            role: crate::types::Role::Assistant,
            content: vec![crate::types::ContentBlock::Text {
                text: "有效答案".to_string(),
            }],
            ..Default::default()
        },
        crate::types::Message {
            role: crate::types::Role::Assistant,
            content: vec![],
            ..Default::default()
        },
        crate::types::Message {
            role: crate::types::Role::User,
            content: vec![crate::types::ContentBlock::Text {
                text: "后续用户消息".to_string(),
            }],
            ..Default::default()
        },
    ];
    assert_eq!(last_assistant_text(&messages), "有效答案");
}

async fn closed_input_bus() -> Arc<InputBus> {
    let bus = InputBus::new();
    bus.shutdown();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let probe = bus.publish(
            SessionId::from("shutdown_probe"),
            crate::agent::AgentInput::steer(vec![]),
        );
        if probe.is_err() {
            return bus;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "input bus did not close"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn sync_queue_publish_failure_is_tool_error_and_reclaims_claim() {
    let parent_id = SessionId::from("parent_session");
    let shared = Arc::new(
        AgentShared::new(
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
        )
        .with_event_bus(EventBus::new()),
    );
    let claims = Arc::clone(&shared.subagent_claims);
    let input_bus = closed_input_bus().await;
    let tool = SubagentTool::new(shared, input_bus, parent_id.clone());

    let out = tool
        .exec(
            serde_json::json!({
                "description": "queue failure",
                "prompt": "work",
                "wait_for_completion": true,
            }),
            ToolExecCtx::new("call_1", ".", parent_id.as_str()),
        )
        .await
        .unwrap();

    assert!(out.is_error, "queue failure must be a tool error: {out:?}");
    assert!(
        output_text(&out).contains("Failed to queue subagent"),
        "{:?}",
        output_text(&out)
    );
    assert!(claims.is_empty(), "failed publish must reclaim claim");
}

#[tokio::test]
async fn sync_shutdown_keeps_partial_output_and_hints_resume() {
    let out = run_sync_until_stop(Some("中断前产出"), crate::event::StopReason::Shutdown).await;
    assert!(out.is_error, "shutdown must be flagged as error: {out:?}");
    let text = output_text(&out);
    assert!(text.contains("中断前产出"), "{text}");
    assert!(text.contains("daemon shutdown"), "{text}");
    assert!(text.contains("post_message"), "{text}");
    assert!(!text.contains("cancelled by the user"), "{text}");
}

#[tokio::test]
async fn sync_event_stream_closed_without_stopped_is_not_completed() {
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
            Some(session_store),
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
                "description": "stream close",
                "prompt": "work",
                "wait_for_completion": true,
            }),
            ToolExecCtx::new("call_1", ".", parent_id.as_str()),
        )
        .await
    });
    input_subscriber.recv().await.unwrap();
    event_bus.shutdown();

    let out = tokio::time::timeout(std::time::Duration::from_secs(3), exec)
        .await
        .expect("exec must not hang on closed event bus")
        .unwrap()
        .unwrap();
    assert!(
        out.is_error,
        "stream close without Stopped is not success: {out:?}"
    );
    assert!(
        output_text(&out).contains("daemon shutdown"),
        "{:?}",
        output_text(&out)
    );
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
                tool_search_context: None,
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
                tool_search_context: None,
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

// ── sync subagent steer handoff ───────────────────────────────────────────

use crate::agent::AgentInput;
use crate::comms::{InputBusSubscriber, Mailbox};
use crate::event::{AgentStatus, InternalEvent, StopReason};
use crate::types::{ContentBlock, Message, Role};
use std::time::Duration;

fn ho_text(s: &str) -> ContentBlock {
    ContentBlock::Text {
        text: s.to_string(),
    }
}

async fn ho_fixture() -> (
    SubagentTool,
    Arc<AgentShared>,
    Arc<EventBus>,
    Arc<InputBus>,
    SessionId,
) {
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
    let tool = SubagentTool::new(shared.clone(), input_bus.clone(), parent_id.clone());
    (tool, shared, event_bus, input_bus, parent_id)
}

fn ho_exec(
    tool: SubagentTool,
    description: &'static str,
    call_id: &'static str,
    mailbox: Option<Arc<Mailbox>>,
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> tokio::task::JoinHandle<crate::types::Result<crate::types::ToolOutput>> {
    let tool = tool.with_mailbox(mailbox);
    tokio::spawn(async move {
        tool.exec(
            serde_json::json!({
                "description": description,
                "prompt": format!("prompt for {description}"),
                "wait_for_completion": true,
            }),
            crate::tools::ToolExecCtx {
                cancel_token: cancel,
                ..crate::tools::ToolExecCtx::new(call_id, ".", "parent_session")
            },
        )
        .await
    })
}

fn ho_publish_text(bus: &EventBus, sid: &SessionId, text: &str) {
    bus.publish(
        sid.clone(),
        crate::event::Envelope::new(
            sid.clone(),
            crate::event::Event::Internal(InternalEvent::MessageAdded {
                message: Arc::new(Message {
                    role: Role::Assistant,
                    content: vec![ho_text(text)],
                    ..Default::default()
                }),
            }),
        ),
    )
    .unwrap();
}

fn ho_publish_stop(bus: &EventBus, sid: &SessionId, reason: StopReason) {
    bus.publish(
        sid.clone(),
        crate::event::Envelope::new(
            sid.clone(),
            crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                state: AgentStatus::Stopped {
                    reason,
                    origin: None,
                },
            }),
        ),
    )
    .unwrap();
}

async fn ho_recv(sub: &mut InputBusSubscriber) -> (SessionId, AgentInput) {
    tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("input bus item within timeout")
        .expect("input bus open")
}

fn ho_steer_text(input: AgentInput) -> (String, Option<crate::types::InputOrigin>, bool) {
    let AgentInput::Steer {
        content,
        origin,
        user_initiated,
    } = input
    else {
        panic!("expected Steer input");
    };
    let text = content
        .iter()
        .filter_map(|b| b.as_text())
        .collect::<Vec<_>>()
        .join("");
    (text, origin, user_initiated)
}

async fn ho_wait_tracker_zero(shared: &AgentShared, parent_id: &SessionId) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while shared
            .background_tasks
            .count(parent_id, crate::agent::BackgroundTaskKind::Subagent)
            != 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("background tracker guard dropped");
}

#[tokio::test]
async fn sync_hands_off_on_user_steer_and_delivers_result_as_steer() {
    let (tool, shared, event_bus, input_bus, parent_id) = ho_fixture().await;
    let mut input_sub = input_bus.subscribe_all();
    let mailbox = Arc::new(Mailbox::new());
    let parent_cancel = tokio_util::sync::CancellationToken::new();

    let mut exec = ho_exec(
        tool,
        "long work",
        "call_1",
        Some(mailbox.clone()),
        Some(parent_cancel),
    );

    let (sub_sid, _) = ho_recv(&mut input_sub).await;
    assert!(shared.subagent_claims.contains(&sub_sid));

    // 非用户 steer（如其它后台回信）不触发转后台。
    mailbox
        .push(AgentInput::steer(vec![ho_text("other background result")]))
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut exec)
            .await
            .is_err(),
        "non-user steer must not hand off sync subagent"
    );

    // 用户 steer 到达：立即转后台，工具先返回。
    mailbox
        .push(AgentInput::user_steer(vec![ho_text("user urgent")]))
        .await;
    let out = tokio::time::timeout(Duration::from_secs(2), &mut exec)
        .await
        .expect("user steer releases sync wait")
        .unwrap()
        .unwrap();
    assert!(!out.is_error, "handoff is not a tool error: {out:?}");
    let text = output_text(&out);
    assert!(
        text.contains("moved to background on a user steer"),
        "{text}"
    );
    assert!(text.contains(&sub_sid.to_string()), "{text}");
    assert!(!text.contains("user message arrived"), "{text}");
    assert!(
        !text.contains("end your current turn immediately"),
        "steer handoff must not tell model to end turn blindly: {text}"
    );

    // 用户 steer 仍在 mailbox 中（由 agent Streaming 臂消费），子代理仍在跑且后台计数已挂。
    assert!(mailbox.has_user_steer(None).await);
    assert_eq!(
        shared
            .background_tasks
            .count(&parent_id, crate::agent::BackgroundTaskKind::Subagent),
        1
    );
    assert!(shared.subagent_claims.contains(&sub_sid));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), input_sub.recv())
            .await
            .is_err(),
        "result steer must not arrive before child finishes"
    );

    // 子代理稍后完成：结果以普通（非 user_initiated）steer 恰好一次送回父会话。
    ho_publish_text(&event_bus, &sub_sid, "FINAL_ANSWER_42");
    ho_publish_stop(
        &event_bus,
        &sub_sid,
        StopReason::Completed {
            finish_reason: None,
        },
    );
    let (dst_sid, result_input) = ho_recv(&mut input_sub).await;
    assert_eq!(dst_sid, parent_id);
    let (result_text, origin, user_initiated) = ho_steer_text(result_input);
    assert_eq!(origin, None);
    assert!(
        !user_initiated,
        "subagent result steer is not user-initiated"
    );
    assert!(result_text.contains("FINAL_ANSWER_42"), "{result_text}");
    assert!(
        result_text.contains("Subagent 'long work' completed"),
        "{result_text}"
    );
    ho_wait_tracker_zero(&shared, &parent_id).await;
}

#[tokio::test]
async fn parallel_sync_subagents_all_hand_off_on_single_user_steer() {
    let (tool, shared, event_bus, input_bus, parent_id) = ho_fixture().await;
    let mut input_sub = input_bus.subscribe_all();
    let mailbox = Arc::new(Mailbox::new());

    let mut h1 = ho_exec(
        tool.clone(),
        "work-a",
        "call_1",
        Some(mailbox.clone()),
        None,
    );
    let mut h2 = ho_exec(tool, "work-b", "call_2", Some(mailbox.clone()), None);

    let (sub1, _) = ho_recv(&mut input_sub).await;
    let (sub2, _) = ho_recv(&mut input_sub).await;
    assert_ne!(sub1, sub2);

    mailbox
        .push(AgentInput::steer(vec![ho_text("internal")]))
        .await;
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut h1)
        .await
        .is_err());
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut h2)
        .await
        .is_err());

    mailbox
        .push(AgentInput::user_steer(vec![ho_text("one steer for both")]))
        .await;
    let r1 = tokio::time::timeout(Duration::from_secs(2), &mut h1)
        .await
        .expect("h1 hands off")
        .unwrap()
        .unwrap();
    let r2 = tokio::time::timeout(Duration::from_secs(2), &mut h2)
        .await
        .expect("h2 hands off")
        .unwrap()
        .unwrap();
    assert!(output_text(&r1).contains("moved to background"));
    assert!(output_text(&r2).contains("moved to background"));
    assert_eq!(
        shared
            .background_tasks
            .count(&parent_id, crate::agent::BackgroundTaskKind::Subagent),
        2
    );

    ho_publish_text(&event_bus, &sub1, "ANSWER_ONE");
    ho_publish_stop(
        &event_bus,
        &sub1,
        StopReason::Completed {
            finish_reason: None,
        },
    );
    ho_publish_text(&event_bus, &sub2, "ANSWER_TWO");
    ho_publish_stop(
        &event_bus,
        &sub2,
        StopReason::Completed {
            finish_reason: None,
        },
    );

    let (_, i1) = ho_recv(&mut input_sub).await;
    let (_, i2) = ho_recv(&mut input_sub).await;
    let (t1, _, u1) = ho_steer_text(i1);
    let (t2, _, u2) = ho_steer_text(i2);
    assert!(!u1 && !u2);
    let combined = format!("{t1}\n{t2}");
    assert!(
        combined.contains("ANSWER_ONE") && combined.contains("ANSWER_TWO"),
        "{combined}"
    );
    ho_wait_tracker_zero(&shared, &parent_id).await;
}

#[tokio::test]
async fn sync_handoff_on_backlog_user_steer_and_next_turn_pull_contains_it() {
    let (tool, shared, _event_bus, _input_bus, parent_id) = ho_fixture().await;
    let mailbox = Arc::new(Mailbox::new());
    for _ in 0..20 {
        mailbox
            .push(AgentInput::steer(vec![ho_text("internal note")]))
            .await;
    }
    mailbox
        .push(AgentInput::user_steer(vec![ho_text("USER_BACKLOG_STEER")]))
        .await;

    // 已在队列的用户 steer（即使前面压着 20 条内部 steer 无人拉）也立即放行并计入后台任务。
    let exec = ho_exec(tool, "backlog sync", "call_1", Some(mailbox.clone()), None);
    let out = tokio::time::timeout(Duration::from_secs(2), exec)
        .await
        .expect("user steer behind internal backlog still hands off immediately")
        .unwrap()
        .unwrap();
    assert!(output_text(&out).contains("moved to background"));
    assert_eq!(
        shared
            .background_tasks
            .count(&parent_id, crate::agent::BackgroundTaskKind::Subagent),
        1
    );

    // 父回 Streaming 后的第一次拉取当批必含用户 steer。
    let (steers, _) = mailbox.try_pull_turn_steer(20, None).await;
    let text: String = steers.iter().filter_map(|b| b.as_text()).collect();
    assert!(text.contains("USER_BACKLOG_STEER"), "{text}");
}

#[tokio::test]
async fn sync_handoff_parent_cancel_keeps_claim_and_sends_no_steer() {
    let (tool, shared, event_bus, input_bus, parent_id) = ho_fixture().await;
    let mut input_sub = input_bus.subscribe_all();
    let mailbox = Arc::new(Mailbox::new());
    let parent_cancel = tokio_util::sync::CancellationToken::new();

    let exec = ho_exec(
        tool,
        "cancellable",
        "call_1",
        Some(mailbox.clone()),
        Some(parent_cancel.clone()),
    );
    let (sub_sid, _) = ho_recv(&mut input_sub).await;
    mailbox
        .push(AgentInput::user_steer(vec![ho_text("user steer")]))
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), exec)
        .await
        .expect("handoff happens")
        .unwrap()
        .unwrap();
    assert_eq!(
        shared
            .background_tasks
            .count(&parent_id, crate::agent::BackgroundTaskKind::Subagent),
        1
    );

    // 父会话取消：只撤后台计数并退出 continuation，保留 claim 由 conductor 消费。
    parent_cancel.cancel();
    ho_wait_tracker_zero(&shared, &parent_id).await;
    assert!(
        shared.subagent_claims.contains(&sub_sid),
        "parent cancel must leave claim for conductor Stopped branch"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(80), input_sub.recv())
            .await
            .is_err(),
        "parent cancel must not publish wake-up steer"
    );

    // 子代理幸存并以 Completed 收尾：continuation 已退出不发 steer；conductor 消费 claim 后跳过转运。
    ho_publish_stop(
        &event_bus,
        &sub_sid,
        StopReason::Completed {
            finish_reason: None,
        },
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(80), input_sub.recv())
            .await
            .is_err(),
        "child Completed after parent cancel must not publish steer"
    );
    // should_forward_orphan 的判定是 remove(sid).is_none()：命中保留的 claim 才不转运。
    assert!(
        shared.subagent_claims.remove(&sub_sid).is_some(),
        "retained claim must be consumed by conductor to suppress orphan forward"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sync_handoff_continuation_cancel_beats_ready_result() {
    // 每轮确定性构造双臂同 ready；无 biased 时 select 随机先 poll 臂，多轮降漏检。
    for _ in 0..32 {
        let (tool, shared, event_bus, input_bus, parent_id) = ho_fixture().await;
        let mut input_sub = input_bus.subscribe_all();
        let mailbox = Arc::new(Mailbox::new());
        let parent_cancel = tokio_util::sync::CancellationToken::new();

        let exec = ho_exec(
            tool,
            "bias",
            "call_1",
            Some(mailbox.clone()),
            Some(parent_cancel.clone()),
        );
        let (_, _) = ho_recv(&mut input_sub).await;
        mailbox
            .push(AgentInput::user_steer(vec![ho_text("user steer")]))
            .await;
        let out = tokio::time::timeout(Duration::from_secs(2), exec)
            .await
            .expect("handoff happens")
            .unwrap()
            .unwrap();
        assert!(output_text(&out).contains("moved to background on a user steer"));

        // current_thread 下两句同步调用之间不切换任务：shutdown 同步断开订阅端，
        // 使 continuation 下次 poll 时 run（recv 返回 None）与 cancel 同时就绪。
        parent_cancel.cancel();
        event_bus.shutdown();

        // 若误走结果臂：publish 先于 drop guard，tracker 归零后 steer 必已入队。
        ho_wait_tracker_zero(&shared, &parent_id).await;
        assert!(
            input_sub.is_empty(),
            "biased cancel arm must win when both cancel and result are ready"
        );
    }
}

#[tokio::test]
async fn sync_handoff_child_cancel_alone_still_notifies_parent() {
    let (tool, shared, event_bus, input_bus, parent_id) = ho_fixture().await;
    let mut input_sub = input_bus.subscribe_all();
    let mailbox = Arc::new(Mailbox::new());
    let parent_cancel = tokio_util::sync::CancellationToken::new();

    let mut exec = ho_exec(
        tool,
        "child cancel",
        "call_1",
        Some(mailbox.clone()),
        Some(parent_cancel),
    );
    let (sub_sid, _) = ho_recv(&mut input_sub).await;
    mailbox
        .push(AgentInput::user_steer(vec![ho_text("user steer")]))
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), &mut exec)
        .await
        .expect("handoff happens")
        .unwrap()
        .unwrap();

    // 只取消子代理（父 token 未取消）：父会话仍应收到一次 cancelled 通知。
    ho_publish_stop(
        &event_bus,
        &sub_sid,
        StopReason::Cancelled { operation: None },
    );
    let (dst, input) = ho_recv(&mut input_sub).await;
    assert_eq!(dst, parent_id);
    let (text, origin, user_initiated) = ho_steer_text(input);
    assert_eq!(origin, None);
    assert!(!user_initiated);
    assert!(text.contains("cancelled"), "{text}");
    ho_wait_tracker_zero(&shared, &parent_id).await;
}
