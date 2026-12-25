use super::{assign_message_ids, run_single_tool, RunSingleToolParams};
use crate::event::ToolEvent;
use crate::types::ToolCall;
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn preassigned_message_id_is_preserved_by_tool_result() {
    let call = ToolCall {
        id: "tool-call".to_string(),
        name: "missing-tool".to_string(),
        arguments: json!({}),
        signature: None,
    };
    let message_ids = assign_message_ids(std::slice::from_ref(&call));
    let message_id = message_ids[&call.id].clone();

    let result = run_single_tool(RunSingleToolParams {
        tool_opt: None,
        call_id: call.id.clone(),
        call_name: call.name.clone(),
        arguments: call.arguments,
        message_id: message_id.clone(),
        cancel_token: CancellationToken::new(),
        working_dir: std::path::PathBuf::from("."),
        data_dir: std::env::temp_dir(),
        session_id: "session".to_string(),
        turn: None,
        turn_origin: None,
        max_tool_output_length: 1024,
        tool_search_context: None,
    })
    .await;

    assert_eq!(result.message_id, message_id);
    assert_eq!(result.message.id, message_id);
    assert_eq!(
        result.message.tool_call_id.as_deref(),
        Some(call.id.as_str())
    );
    match result.event {
        ToolEvent::End {
            message_id: event_message_id,
            tool_id,
            ..
        } => {
            assert_eq!(event_message_id, message_id);
            assert_eq!(tool_id, call.id);
        }
        event => panic!("expected tool end event, got {event:?}"),
    }
}

/// `run_single_tool` spills oversized generic tool output under
/// `<data_dir>/run/tool_outputs/<session>/<call>.txt` and keeps head +
/// tail + `Full output:` pointer in the persisted message.
#[tokio::test]
async fn run_single_tool_spills_oversized_output_under_data_dir() {
    use crate::tools::{Tool, ToolExecCtx};
    use crate::types::{ContentBlock, Result, ToolOutput};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::Arc;

    struct VerboseTool(String);

    #[async_trait]
    impl Tool for VerboseTool {
        fn name(&self) -> &'static str {
            "verbose_probe"
        }
        fn desc(&self) -> &'static str {
            "returns oversized output"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            Ok(ToolOutput::text(&self.0))
        }
    }

    let data_dir = tempfile::tempdir().unwrap();
    let full = format!("BEGIN{}END", "m".repeat(4_000));
    let message_id = crate::types::MessageId::new();
    let spill_file = data_dir
        .path()
        .join("run")
        .join("tool_outputs")
        .join("session")
        .join(format!("tool-call-{}.txt", message_id.as_str()));

    let result = run_single_tool(RunSingleToolParams {
        tool_opt: Some(Arc::new(VerboseTool(full.clone()))),
        call_id: "tool-call".to_string(),
        call_name: "verbose_probe".to_string(),
        arguments: json!({}),
        message_id,
        cancel_token: CancellationToken::new(),
        working_dir: std::path::PathBuf::from("."),
        data_dir: data_dir.path().to_path_buf(),
        session_id: "session".to_string(),
        turn: None,
        turn_origin: None,
        max_tool_output_length: 1024,
        tool_search_context: None,
    })
    .await;

    assert_eq!(tokio::fs::read_to_string(&spill_file).await.unwrap(), full);
    let text = match result.message.content.first() {
        Some(ContentBlock::Text { text }) => text,
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(text.len() <= 1024, "{} bytes", text.len());
    assert!(text.starts_with("BEGIN"), "{text}");
    assert!(text.contains("END"), "{text}");
    assert!(
        text.contains(&format!("Full output: {}", spill_file.display())),
        "{text}"
    );
}

/// Mid-batch cancel: calls that already finished keep their real results;
/// every still-running call gets a synthesized cancelled result persisted
/// (call order, metadata-flagged), so the assistant→tool chain stays
/// complete and `sanitize` keeps the whole batch in context.
#[tokio::test]
async fn cancel_persists_cancelled_results_for_unfinished_calls() {
    use crate::agent::{Agent, AgentError, AgentShared, AgentSpawnArgs};
    use crate::tools::executor::CANCELLED_TOOL_OUTPUT_TEXT;
    use crate::tools::{Tool, ToolExecCtx};
    use crate::types::{Message, Result, Role, SessionId, ToolOutput, TOOL_CANCELLED_META_KEY};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct FastTool(Arc<Notify>);

    #[async_trait]
    impl Tool for FastTool {
        fn name(&self) -> &'static str {
            "probe_fast"
        }
        fn desc(&self) -> &'static str {
            "returns immediately"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            self.0.notify_one();
            Ok(ToolOutput::text("fast ok"))
        }
    }

    struct SlowTool(&'static str);

    #[async_trait]
    impl Tool for SlowTool {
        fn name(&self) -> &'static str {
            self.0
        }
        fn desc(&self) -> &'static str {
            "never completes"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            std::future::pending::<()>().await;
            unreachable!("slow tool never completes")
        }
    }

    let shared = Arc::new(AgentShared::new(
        Arc::new(BTreeMap::new()),
        "test".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 1,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: None,
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 1024,
        mailbox: Arc::new(crate::comms::Mailbox::new()),
        input_bus: None,
        ext_tools: Vec::new(),
        project_instruction: None,
    };
    let mut agent = Agent::new(&shared, args).await;

    let fast_done = Arc::new(Notify::new());
    agent.tool_registry.register(FastTool(fast_done.clone()));
    agent.tool_registry.register(SlowTool("probe_slow_a"));
    agent.tool_registry.register(SlowTool("probe_slow_b"));

    let mut assistant = Message::assistant("running tools");
    assistant.tool_calls = Some(vec![
        ToolCall {
            id: "call-fast".to_string(),
            name: "probe_fast".to_string(),
            arguments: json!({}),
            signature: None,
        },
        ToolCall {
            id: "call-slow-a".to_string(),
            name: "probe_slow_a".to_string(),
            arguments: json!({}),
            signature: None,
        },
        ToolCall {
            id: "call-slow-b".to_string(),
            name: "probe_slow_b".to_string(),
            arguments: json!({}),
            signature: None,
        },
    ]);
    agent.message_buffer.push_arc(Arc::new(assistant));

    // Cancel once the fast tool has run and its result had a beat to land;
    // the two slow tools are still pending at that point. The margin is
    // generous: the fast result must finish wrapping (build_tool_result +
    // image normalize) and be persisted before the cancel lands, or the
    // fast assertions below flake on a stalled runner.
    let cancel = agent.cancel_token.clone();
    tokio::spawn(async move {
        fast_done.notified().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });

    let result = tokio::time::timeout(Duration::from_secs(10), agent.handle_execute_tool())
        .await
        .expect("tool batch should settle promptly after cancel");
    assert!(
        matches!(result, Err(AgentError::Cancelled(_))),
        "expected cancellation, got {result:?}"
    );

    // Buffer: one tool result per call — the fast one first (completed
    // before the cancel), then cancelled placeholders in call order.
    let tool_call_ids: Vec<&str> = agent
        .message_buffer
        .messages()
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.tool_call_id.as_deref().unwrap_or_default())
        .collect();
    assert_eq!(tool_call_ids, ["call-fast", "call-slow-a", "call-slow-b"]);

    let tool_msg = |id: &str| {
        agent
            .message_buffer
            .messages()
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("missing tool result for {id}"))
            .clone()
    };
    let text_of = |m: &Message| match m.content.first() {
        Some(crate::types::ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };

    // Completed call: real result, no cancelled flag.
    let fast = tool_msg("call-fast");
    assert!(text_of(&fast).contains("fast ok"));
    assert!(!fast
        .metadata
        .as_ref()
        .is_some_and(|md| md.contains_key(TOOL_CANCELLED_META_KEY)));

    // Unfinished calls: synthesized cancelled results, metadata-flagged.
    for id in ["call-slow-a", "call-slow-b"] {
        let msg = tool_msg(id);
        assert_eq!(
            text_of(&msg),
            format!("Error: {CANCELLED_TOOL_OUTPUT_TEXT}")
        );
        assert_eq!(
            msg.metadata
                .as_ref()
                .and_then(|md| md.get(TOOL_CANCELLED_META_KEY))
                .map(String::as_str),
            Some("true"),
            "cancelled flag missing on {id}"
        );
    }

    // Batch looks fully answered: a respawn finds nothing to re-execute…
    let (_, pending) = agent.pending_tool_calls().expect("tool batch present");
    assert!(
        pending.is_empty(),
        "cancelled calls must not be re-executed"
    );

    // …and the complete chain survives the pre-provider sanitize pass.
    let before = agent.message_buffer.messages().len();
    agent.message_buffer.sanitize();
    assert_eq!(agent.message_buffer.messages().len(), before);
}

/// respawn 关账后的历史不再触发工具重放（2026-09-11 评审 S3 锁定）：
/// dangling 批补齐 cancelled 结果后 `pending_tool_calls` 返回空
/// pending（pure recovery）——「副作用操作默认不做」的语义防回退。
#[tokio::test]
async fn closed_out_history_does_not_re_execute_batch() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs, MessageBuffer};
    use crate::types::{Message, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    async fn spawn_with_history(history: Vec<Arc<Message>>) -> Agent {
        let shared = Arc::new(AgentShared::new(
            Arc::new(BTreeMap::new()),
            "test".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
        ));
        let working_dir = tempfile::tempdir().unwrap();
        let args = AgentSpawnArgs {
            defer_tools: Vec::new(),
            base_prompt: "test".to_string(),
            skills: Vec::new(),
            history,
            session_id: SessionId::new().to_string(),
            parent_session_id: None,
            max_iterations: 1,
            tool_loop_guard: crate::agent::LoopGuard::default(),
            working_dir: working_dir.path().to_path_buf(),
            cancel_token: None,
            tool_flags: crate::tools::ToolFlags::new(false),
            tool_blocklist: Vec::new(),
            max_tool_output_length: 1024,
            mailbox: Arc::new(crate::comms::Mailbox::new()),
            input_bus: None,
            ext_tools: Vec::new(),
            project_instruction: None,
        };
        Agent::new(&shared, args).await
    }

    let mut assistant = Message::assistant("running tools");
    assistant.tool_calls = Some(vec![ToolCall {
        id: "call-1".to_string(),
        name: "probe".to_string(),
        arguments: json!({}),
        signature: None,
    }]);
    let dangling = vec![Arc::new(Message::user("go")), Arc::new(assistant)];

    // 对照：未关账的 dangling 批会被当作待执行（重放行为——关账
    // 要消除的正是它）。
    let agent = spawn_with_history(dangling.clone()).await;
    let (_, pending) = agent.pending_tool_calls().expect("dangling batch detected");
    assert_eq!(pending.len(), 1, "raw dangling batch would re-execute");

    // 关账后：pending 为空，pure recovery，不重跑。
    let (closed, synthesized) = MessageBuffer::close_dangling_tool_batches(&dangling, 1024);
    assert_eq!(synthesized.len(), 1);
    let agent = spawn_with_history(closed).await;
    let (_, pending) = agent.pending_tool_calls().expect("batch still present");
    assert!(pending.is_empty(), "closed-out batch must not re-execute");
}

/// 循环哨兵端到端：同一调用（参数与结果均相同）连续重复——第 2 次
/// 注入 user 警告（L1，turn 继续），第 3 次熔断（L2，记
/// `StopReason::ToolLoop` 走 `WindingDown` 收尾）。
#[tokio::test]
async fn identical_call_loop_warns_then_breaks_turn() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs, AgentState};
    use crate::event::StopReason;
    use crate::tools::{Tool, ToolExecCtx};
    use crate::types::{Message, Result, Role, SessionId, ToolOutput};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn desc(&self) -> &'static str {
            "constant output"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            Ok(ToolOutput::text("constant output"))
        }
    }

    async fn run_round(
        agent: &mut Agent,
        tag: &str,
    ) -> std::result::Result<(), crate::agent::AgentError> {
        let mut assistant = Message::assistant("calling echo");
        assistant.tool_calls = Some(vec![ToolCall {
            id: format!("call-{tag}"),
            name: "echo".to_string(),
            arguments: json!({}),
            signature: None,
        }]);
        agent.message_buffer.push_arc(Arc::new(assistant));
        agent.handle_execute_tool().await
    }

    let shared = Arc::new(AgentShared::new(
        Arc::new(BTreeMap::new()),
        "test".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 100,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: None,
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 1024,
        mailbox: Arc::new(crate::comms::Mailbox::new()),
        input_bus: None,
        ext_tools: Vec::new(),
        project_instruction: None,
    };
    let mut agent = Agent::new(&shared, args).await;
    agent.tool_registry.register(EchoTool);

    // 第 1 次：正常执行，转 Streaming，无警告。
    run_round(&mut agent, "1").await.expect("round 1");
    assert_eq!(agent.context.current_state(), AgentState::Streaming);
    assert!(
        !agent
            .message_buffer
            .messages()
            .iter()
            .any(|m| m.role == Role::User
                && !crate::prompt::is_session_env_message(m)
                && !crate::prompt::is_session_skills_message(m)),
        "first call must not trigger a warning"
    );

    // 第 2 次（identical）：L1 警告注入，turn 继续。
    run_round(&mut agent, "2").await.expect("round 2");
    assert_eq!(agent.context.current_state(), AgentState::Streaming);
    let warning = agent
        .message_buffer
        .messages()
        .iter()
        .filter(|m| {
            m.role == Role::User
                && !crate::prompt::is_session_env_message(m)
                && !crate::prompt::is_session_skills_message(m)
        })
        .map(|m| match m.content.first() {
            Some(crate::types::ContentBlock::Text { text }) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(warning.len(), 1, "exactly one loop warning injected");
    assert!(warning[0].contains("[loop guard]"));
    assert!(warning[0].contains("`echo`"));

    // 警告带 turn-internal 标记：哨兵扫描对它透明（否则警告自身成
    // 了 turn 边界，L1→L2 梯子断裂），transcript/UI 可辨识。
    let warn_msg = agent
        .message_buffer
        .messages()
        .iter()
        .find(|m| {
            m.role == Role::User
                && !crate::prompt::is_session_env_message(m)
                && !crate::prompt::is_session_skills_message(m)
        })
        .expect("warning message");
    assert_eq!(
        warn_msg
            .metadata
            .as_ref()
            .and_then(|md| md.get(crate::types::TURN_INTERNAL_META_KEY))
            .map(String::as_str),
        Some("true")
    );

    // 警告注入在批结果之后：has_user_after 守卫生效，respawn 不会
    // 重放这个已收尾的批（与中断标记同语义）。
    assert!(
        agent.pending_tool_calls().is_none(),
        "warning injection closes the batch against replay"
    );

    // 第 3 次（identical）：L2 熔断，记 ToolLoop，走 WindingDown。
    run_round(&mut agent, "3").await.expect("round 3");
    assert_eq!(agent.context.current_state(), AgentState::WindingDown);
    assert_eq!(
        agent.last_stop_reason,
        Some(StopReason::ToolLoop {
            tool: "echo".to_string(),
            count: 3,
        })
    );
}

/// 结果变化的重复调用（轮询/改后重读）不触发哨兵。
#[tokio::test]
async fn fresh_results_do_not_trip_the_guard() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs, AgentState};
    use crate::tools::{Tool, ToolExecCtx};
    use crate::types::{Message, Result, Role, SessionId, ToolOutput};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CounterTool(Arc<AtomicUsize>);

    #[async_trait]
    impl Tool for CounterTool {
        fn name(&self) -> &'static str {
            "counter"
        }
        fn desc(&self) -> &'static str {
            "fresh output every call"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text(format!("count {n}")))
        }
    }

    let shared = Arc::new(AgentShared::new(
        Arc::new(BTreeMap::new()),
        "test".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 100,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: None,
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 1024,
        mailbox: Arc::new(crate::comms::Mailbox::new()),
        input_bus: None,
        ext_tools: Vec::new(),
        project_instruction: None,
    };
    let mut agent = Agent::new(&shared, args).await;
    agent
        .tool_registry
        .register(CounterTool(Arc::new(AtomicUsize::new(0))));

    for tag in ["1", "2", "3", "4"] {
        let mut assistant = Message::assistant("polling");
        assistant.tool_calls = Some(vec![ToolCall {
            id: format!("call-{tag}"),
            name: "counter".to_string(),
            arguments: json!({}),
            signature: None,
        }]);
        agent.message_buffer.push_arc(Arc::new(assistant));
        agent.handle_execute_tool().await.expect("round");
        assert_eq!(
            agent.context.current_state(),
            AgentState::Streaming,
            "round {tag}: fresh results must keep the guard silent"
        );
    }
    assert!(
        !agent
            .message_buffer
            .messages()
            .iter()
            .any(|m| m.role == Role::User
                && !crate::prompt::is_session_env_message(m)
                && !crate::prompt::is_session_skills_message(m)),
        "no warning for fresh results"
    );
}

// ── dispatch semantics: inline vs pool scheduling ────────────────────────────

/// Shared harness for dispatch tests: spawn a bare agent and register
/// mock tools under the given names.
#[cfg(test)]
mod dispatch {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::tools::{Tool, ToolExecCtx};
    use crate::types::{Message, Result, SessionId, ToolCall, ToolOutput};
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    pub(super) struct NamedTool {
        pub name: &'static str,
        pub run: Box<dyn Fn() -> futures::future::BoxFuture<'static, ToolOutput> + Send + Sync>,
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &'static str {
            self.name
        }
        fn desc(&self) -> &'static str {
            "dispatch test tool"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            Ok((self.run)().await)
        }
    }

    pub(super) async fn spawn_agent() -> Agent {
        spawn_agent_with_data_dir(std::path::PathBuf::new()).await
    }

    pub(super) async fn spawn_agent_with_data_dir(data_dir: std::path::PathBuf) -> Agent {
        let shared = Arc::new(AgentShared::with_data_dir(
            crate::config::test_store(Arc::new(BTreeMap::new()), "test"),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            data_dir,
        ));
        let working_dir = tempfile::tempdir().unwrap();
        let args = AgentSpawnArgs {
            defer_tools: Vec::new(),
            base_prompt: "test".to_string(),
            skills: Vec::new(),
            history: Vec::new(),
            session_id: SessionId::new().to_string(),
            parent_session_id: None,
            max_iterations: 100,
            tool_loop_guard: crate::agent::LoopGuard::default(),
            working_dir: working_dir.path().to_path_buf(),
            cancel_token: None,
            tool_flags: crate::tools::ToolFlags::new(false),
            tool_blocklist: Vec::new(),
            max_tool_output_length: 1024,
            mailbox: Arc::new(crate::comms::Mailbox::new()),
            input_bus: None,
            ext_tools: Vec::new(),
            project_instruction: None,
        };
        Agent::new(&shared, args).await
    }

    pub(super) fn push_batch(agent: &mut Agent, calls: Vec<(&str, &str)>) {
        let mut assistant = Message::assistant("dispatching");
        assistant.tool_calls = Some(
            calls
                .into_iter()
                .map(|(id, name)| ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: json!({}),
                    signature: None,
                })
                .collect(),
        );
        agent.message_buffer.push_arc(Arc::new(assistant));
    }

    pub(super) fn tool_result_ids(agent: &Agent) -> Vec<String> {
        agent
            .message_buffer
            .messages()
            .iter()
            .filter(|m| m.role == crate::types::Role::Tool)
            .filter_map(|m| m.tool_call_id.clone())
            .collect()
    }

    pub(super) fn order_log() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    pub(super) fn logging_tool(
        name: &'static str,
        log: Arc<Mutex<Vec<String>>>,
        tag: &'static str,
        delay_ms: u64,
    ) -> NamedTool {
        NamedTool {
            name,
            run: Box::new(move || {
                let log = log.clone();
                Box::pin(async move {
                    log.lock().unwrap().push(format!("start:{tag}"));
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    log.lock().unwrap().push(format!("end:{tag}"));
                    ToolOutput::text(format!("{tag} ok"))
                })
            }),
        }
    }
}

/// 内联类按发出顺序串行：edit 慢（120ms）先发、read 快（10ms）后发，
/// 并发会产生交错序——出现即说明内联没生效。
#[tokio::test]
async fn inline_calls_run_sequentially_in_issue_order() {
    use dispatch::*;

    let mut agent = spawn_agent().await;
    let log = order_log();
    agent
        .tool_registry
        .register(logging_tool("edit", log.clone(), "slow-edit", 120));
    agent
        .tool_registry
        .register(logging_tool("read", log.clone(), "fast-read", 10));
    push_batch(&mut agent, vec![("call-1", "edit"), ("call-2", "read")]);

    agent.handle_execute_tool().await.expect("batch");

    let entries = log.lock().unwrap().clone();
    assert_eq!(
        entries,
        [
            "start:slow-edit",
            "end:slow-edit",
            "start:fast-read",
            "end:fast-read",
        ],
        "inline calls must run one after another, in issue order: {entries:?}"
    );
    assert_eq!(tool_result_ids(&agent), ["call-1", "call-2"]);
}

/// 同批先 edit 再 grep 同一路径：grep 必须看到 edit 落盘后的内容。
#[tokio::test]
async fn edit_then_grep_same_file_observes_write() {
    use crate::tools::{EditTool, GrepTool};
    use crate::types::Message;
    use dispatch::*;
    use std::sync::Arc;

    let mut agent = spawn_agent().await;
    tokio::fs::create_dir_all(&agent.working_dir).await.unwrap();
    tokio::fs::write(agent.working_dir.join("a.txt"), "foo\n")
        .await
        .unwrap();
    agent.tool_registry.register(EditTool::new());
    agent.tool_registry.register(GrepTool::new());

    let mut assistant = Message::assistant("dispatching");
    assistant.tool_calls = Some(vec![
        ToolCall {
            id: "call-edit".into(),
            name: "edit".into(),
            arguments: json!({"path": "a.txt", "old_str": "foo", "new_str": "bar"}),
            signature: None,
        },
        ToolCall {
            id: "call-grep".into(),
            name: "grep".into(),
            arguments: json!({"pattern": "bar", "output_mode": "content"}),
            signature: None,
        },
    ]);
    agent.message_buffer.push_arc(Arc::new(assistant));

    agent.handle_execute_tool().await.expect("batch");

    let texts: Vec<String> = agent
        .message_buffer
        .messages()
        .iter()
        .filter(|m| m.role == crate::types::Role::Tool)
        .map(|m| match m.content.first() {
            Some(crate::types::ContentBlock::Text { text }) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    assert_eq!(texts.len(), 2);
    assert!(!texts[0].starts_with("Error:"), "edit failed: {texts:?}");
    assert!(texts[1].contains("bar"), "grep missed the edit: {texts:?}");
}

/// 慢内联 grep 响应取消：取消后立即返回，排在后面的内联 edit 不再
/// 启动，整批在导体的 5s 宽限内收尾，结果仍按发出序补齐。
#[tokio::test]
async fn cancel_during_slow_inline_grep_settles_promptly() {
    use crate::tools::{Tool, ToolExecCtx};
    use crate::types::{KernelError, Result, ToolOutput};
    use async_trait::async_trait;
    use dispatch::*;
    use serde_json::Value;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct CancellableGrep(Arc<Notify>);

    #[async_trait]
    impl Tool for CancellableGrep {
        fn name(&self) -> &'static str {
            "grep"
        }
        fn desc(&self) -> &'static str {
            "waits for cancel"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            self.0.notify_one();
            ctx.cancelled().await;
            Err(KernelError::cancelled("grep cancelled"))
        }
    }

    let mut agent = spawn_agent().await;
    let started = Arc::new(Notify::new());
    let log = order_log();
    agent
        .tool_registry
        .register(CancellableGrep(started.clone()));
    agent
        .tool_registry
        .register(logging_tool("edit", log.clone(), "never-edit", 10));
    push_batch(
        &mut agent,
        vec![("call-grep", "grep"), ("call-edit", "edit")],
    );

    let cancel = agent.cancel_token.clone();
    tokio::spawn(async move {
        started.notified().await;
        cancel.cancel();
    });

    let result = tokio::time::timeout(Duration::from_secs(2), agent.handle_execute_tool())
        .await
        .expect("cancellable inline grep must settle well within the 5s conductor grace");
    assert!(matches!(
        result,
        Err(crate::agent::AgentError::Cancelled(_))
    ));
    assert!(log.lock().unwrap().is_empty(), "queued edit must not start");
    assert_eq!(tool_result_ids(&agent), ["call-grep", "call-edit"]);
}

/// 池先于内联启动：内联的 edit（10ms）在池里的 shell（120ms）结束前
/// 完成，但落库仍按发出序（shell 在前）。
#[tokio::test]
async fn pool_starts_before_inline_and_results_keep_call_order() {
    use dispatch::*;

    let mut agent = spawn_agent().await;
    let log = order_log();
    agent
        .tool_registry
        .register(logging_tool("shell", log.clone(), "slow-shell", 120));
    agent
        .tool_registry
        .register(logging_tool("edit", log.clone(), "fast-edit", 10));
    push_batch(
        &mut agent,
        vec![("call-shell", "shell"), ("call-edit", "edit")],
    );

    agent.handle_execute_tool().await.expect("batch");

    let entries = log.lock().unwrap().clone();
    let pos = |needle: &str| {
        entries
            .iter()
            .position(|e| e == needle)
            .unwrap_or_else(|| panic!("missing {needle} in {entries:?}"))
    };
    assert!(
        pos("end:fast-edit") < pos("end:slow-shell"),
        "the inline call must finish while the pooled one is still running: {entries:?}"
    );
    assert_eq!(tool_result_ids(&agent), ["call-shell", "call-edit"]);
}

/// 内联阶段被取消：已完成的内联调用留真实结果，没轮到的内联调用和
/// 仍在池里的调用补 cancelled 占位，批仍完整。
#[tokio::test]
async fn cancel_during_inline_phase_persists_placeholders() {
    use crate::tools::executor::CANCELLED_TOOL_OUTPUT_TEXT;
    use crate::types::TOOL_CANCELLED_META_KEY;
    use dispatch::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    let mut agent = spawn_agent().await;
    let log = order_log();
    // 第一个内联调用由两道 Notify 门控：进入执行先报 started，然后等
    // 放行。测试在 started 之后才取消、再放行——取消必然落在第一个
    // 调用执行期间，不靠毫秒定时器的余量。
    let started = std::sync::Arc::new(Notify::new());
    let proceed = std::sync::Arc::new(Notify::new());
    agent.tool_registry.register(NamedTool {
        name: "read",
        run: Box::new({
            let (started, proceed, log) = (started.clone(), proceed.clone(), log.clone());
            move || {
                let (started, proceed, log) = (started.clone(), proceed.clone(), log.clone());
                Box::pin(async move {
                    log.lock().unwrap().push("start:slow-read".to_string());
                    started.notify_one();
                    proceed.notified().await;
                    log.lock().unwrap().push("end:slow-read".to_string());
                    crate::types::ToolOutput::text("slow-read ok")
                })
            }
        }),
    });
    agent
        .tool_registry
        .register(logging_tool("edit", log.clone(), "never-edit", 10));
    agent.tool_registry.register(NamedTool {
        name: "shell",
        run: Box::new(|| {
            Box::pin(async {
                std::future::pending::<()>().await;
                unreachable!()
            })
        }),
    });
    push_batch(
        &mut agent,
        vec![
            ("call-read", "read"),
            ("call-edit", "edit"),
            ("call-shell", "shell"),
        ],
    );

    let cancel = agent.cancel_token.clone();
    tokio::spawn(async move {
        started.notified().await;
        cancel.cancel();
        proceed.notify_one();
    });

    let result = tokio::time::timeout(Duration::from_secs(10), agent.handle_execute_tool())
        .await
        .expect("batch should settle promptly after cancel");
    assert!(
        matches!(result, Err(crate::agent::AgentError::Cancelled(_))),
        "expected cancellation, got {result:?}"
    );
    // 取消落在第一个内联调用执行期间：第二个内联调用根本没开始。
    assert_eq!(
        log.lock().unwrap().clone(),
        ["start:slow-read", "end:slow-read"],
        "the pending inline call must never start"
    );

    assert_eq!(
        tool_result_ids(&agent),
        ["call-read", "call-edit", "call-shell"]
    );
    let text_of = |id: &str| {
        let msg = agent
            .message_buffer
            .messages()
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("missing tool result for {id}"));
        match msg.content.first() {
            Some(crate::types::ContentBlock::Text { text }) => (text.clone(), msg.clone()),
            other => panic!("expected text content, got {other:?}"),
        }
    };
    let (done_text, done_msg) = text_of("call-read");
    assert!(done_text.contains("slow-read ok"), "{done_text}");
    assert!(!done_msg
        .metadata
        .as_ref()
        .is_some_and(|md| md.contains_key(TOOL_CANCELLED_META_KEY)));
    for id in ["call-edit", "call-shell"] {
        let (text, msg) = text_of(id);
        assert_eq!(text, format!("Error: {CANCELLED_TOOL_OUTPUT_TEXT}"));
        assert_eq!(
            msg.metadata
                .as_ref()
                .and_then(|md| md.get(TOOL_CANCELLED_META_KEY))
                .map(String::as_str),
            Some("true"),
            "cancelled flag missing on {id}"
        );
    }
}

/// 本地文件/reminder 工具与 cron CRUD 内联；shell、子代理、网络与扩展工具
/// 进池。cron trigger 在进程内跑 job（shell job 最长 300s），未知/缺失
/// action 默认进池。
#[test]
fn inline_classification_splits_local_from_pooled() {
    let call = |name: &str, args: serde_json::Value| ToolCall {
        id: "c".to_string(),
        name: name.to_string(),
        arguments: args,
        signature: None,
    };
    for name in ["read", "edit", "write", "grep", "glob", "reminder"] {
        assert!(
            super::runs_inline(&call(name, json!({}))),
            "{name} is inline"
        );
    }
    for name in [
        "shell",
        "agent",
        "sleep",
        "web_search",
        "ask_user",
        "post_message",
        "some_ext_tool",
    ] {
        assert!(
            !super::runs_inline(&call(name, json!({}))),
            "{name} belongs to the pool"
        );
    }
    for action in ["list", "get", "create", "update", "delete"] {
        assert!(
            super::runs_inline(&call("cron", json!({ "action": action }))),
            "cron {action} is inline"
        );
    }
    assert!(!super::runs_inline(&call(
        "cron",
        json!({ "action": "trigger" })
    )));
    // 未知/缺失/非对象 action 一律进池（fail 方向是并发，无害）。
    assert!(!super::runs_inline(&call("cron", json!({}))));
    assert!(!super::runs_inline(&call(
        "cron",
        json!({ "action": "replay" })
    )));
    assert!(!super::runs_inline(&call("cron", json!("not-an-object"))));
}

/// 并发阀门：同批同时执行上限 `MAX_CONCURRENT_TOOL_CALLS`（10）；超出
/// 的调用排队而不是一次全起。15 个各 20ms 的调用：峰值并发 ≤10，且
/// 明显 >1（证明仍在并行）。
#[tokio::test]
async fn batch_concurrency_is_capped() {
    use dispatch::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut agent = spawn_agent().await;
    let now_running = std::sync::Arc::new(AtomicUsize::new(0));
    let peak = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = now_running.clone();
    let peak_c = peak.clone();
    agent.tool_registry.register(NamedTool {
        name: "probe_capped",
        run: Box::new(move || {
            let counter = counter.clone();
            let peak_c = peak_c.clone();
            Box::pin(async move {
                let running = counter.fetch_add(1, Ordering::SeqCst) + 1;
                peak_c.fetch_max(running, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                counter.fetch_sub(1, Ordering::SeqCst);
                crate::types::ToolOutput::text("ok")
            })
        }),
    });

    let calls: Vec<(String, &'static str)> = (0..15)
        .map(|i| (format!("call-{i}"), "probe_capped"))
        .collect();
    let calls_ref: Vec<(&str, &str)> = calls.iter().map(|(a, b)| (a.as_str(), *b)).collect();
    push_batch(&mut agent, calls_ref);

    agent.handle_execute_tool().await.expect("batch");

    let peak = peak.load(Ordering::SeqCst);
    assert!(peak <= 10, "peak concurrency must be capped, got {peak}");
    assert!(peak > 1, "calls must still run in parallel, got {peak}");
    assert_eq!(tool_result_ids(&agent).len(), 15);
}

/// `post_tool_use` 在批收尾按调用序逐个 await（即使池内完成序相反），
/// 载荷带 preview / is_error / truncated；被 `pre_tool_use` 否决、从未
/// 执行的调用不触发。
#[cfg(unix)]
#[tokio::test]
async fn post_tool_use_fires_in_call_order_and_skips_denied() {
    use crate::types::ToolOutput;
    use dispatch::*;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    let data_dir = tempfile::tempdir().unwrap();
    for point in ["pre_tool_use", "post_tool_use"] {
        std::fs::create_dir_all(data_dir.path().join("hooks").join(point)).unwrap();
    }
    let write_hook = |point: &str, name: &str, body: &str| {
        let path = data_dir.path().join("hooks").join(point).join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "#!/bin/sh\n{body}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_hook(
        "pre_tool_use",
        "10-deny",
        "case \"$(cat)\" in *probe_blocked*) echo 'blocked' >&2; exit 2;; esac\nexit 0\n",
    );
    write_hook(
        "post_tool_use",
        "10-record",
        "cat >> \"$YOMI_DATA_DIR/post.jsonl\"; echo >> \"$YOMI_DATA_DIR/post.jsonl\"\n",
    );

    let mut agent = spawn_agent_with_data_dir(data_dir.path().to_path_buf()).await;
    // Exercise the production default budget so the 2,000-char preview cannot
    // reach the middle `Full output:` notice; the path must come from the field.
    agent.max_tool_output_length = crate::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH;
    // Keep the hook's cwd alive for the duration of the test.
    let work = tempfile::tempdir().unwrap();
    agent.working_dir = work.path().to_path_buf();
    agent.tool_registry.register(NamedTool {
        name: "probe_slow",
        run: Box::new(|| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                ToolOutput::text("slow ok")
            })
        }),
    });
    let big_output = format!(
        "HEAD{}TAIL",
        "x".repeat(crate::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH + 5_000)
    );
    let expected_big = big_output.clone();
    agent.tool_registry.register(NamedTool {
        name: "probe_fast",
        run: Box::new(move || {
            let out = big_output.clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                ToolOutput::text(out)
            })
        }),
    });
    push_batch(
        &mut agent,
        vec![
            ("call-slow", "probe_slow"),
            ("call-fast", "probe_fast"),
            ("call-blocked", "probe_blocked"),
        ],
    );

    agent.handle_execute_tool().await.expect("batch");

    let raw = tokio::fs::read_to_string(data_dir.path().join("post.jsonl"))
        .await
        .expect("post_tool_use log written");
    let events: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 2, "denied call must not fire post_tool_use");
    assert_eq!(events[0]["tool_call_id"], "call-slow");
    assert_eq!(events[0]["tool_name"], "probe_slow");
    assert_eq!(events[0]["tool_output_preview"], "slow ok");
    assert_eq!(events[0]["is_error"], false);
    assert_eq!(events[0]["truncated"], false);
    assert!(events[0].get("full_output_path").is_none());
    assert_eq!(events[1]["tool_call_id"], "call-fast");
    assert_eq!(events[1]["tool_name"], "probe_fast");
    let preview = events[1]["tool_output_preview"].as_str().unwrap();
    assert!(preview.starts_with("HEAD"), "{preview}");
    assert!(preview.ends_with("..."), "{preview}");
    assert!(!preview.contains("Full output:"), "{preview}");
    assert_eq!(events[1]["truncated"], true);
    let spill_path = events[1]["full_output_path"]
        .as_str()
        .expect("spilled path must be present in payload");
    assert_eq!(std::fs::read_to_string(spill_path).unwrap(), expected_big);
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(spill_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert_eq!(
        tool_result_ids(&agent),
        ["call-blocked", "call-slow", "call-fast"]
    );
}

/// 批内所有结果先写入内存缓冲，再按序触发 `post_tool_use`；钩子在途时
/// `/stop`/shutdown 立即终止脚本、跳过后续钩子、不丢任何工具结果，且
/// `handle_execute_tool` 返回 `Cancelled` 而非切回 `Streaming` 多发一轮请求。
#[cfg(unix)]
#[tokio::test]
async fn post_tool_use_persists_batch_first_and_cancels_promptly() {
    use crate::agent::{AgentError, AgentState};
    use crate::event::StopReason;
    use crate::types::{Role, ToolOutput};
    use dispatch::*;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    let data_dir = tempfile::tempdir().unwrap();
    let hook_dir = data_dir.path().join("hooks").join("post_tool_use");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let write_hook = |name: &str, body: &str| {
        let path = hook_dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "#!/bin/sh\n{body}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let started_file = data_dir.path().join("started");
    let second_file = data_dir.path().join("second");
    write_hook(
        "10-slow",
        &format!("touch {}; sleep 5\n", started_file.display()),
    );
    write_hook("20-second", &format!("touch {}\n", second_file.display()));

    let mut agent = spawn_agent_with_data_dir(data_dir.path().to_path_buf()).await;
    agent.context.transition_to(AgentState::ExecutingTool);
    let work = tempfile::tempdir().unwrap();
    agent.working_dir = work.path().to_path_buf();
    for name in ["probe_a", "probe_b"] {
        agent.tool_registry.register(NamedTool {
            name,
            run: Box::new(|| Box::pin(async { ToolOutput::text("ok") })),
        });
    }
    push_batch(
        &mut agent,
        vec![("call-a", "probe_a"), ("call-b", "probe_b")],
    );

    let cancel = agent.cancel_token.clone();
    let watcher = tokio::spawn(async move {
        while !started_file.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel_for_shutdown();
    });

    let t0 = Instant::now();
    let result = agent.handle_execute_tool().await;
    watcher.await.unwrap();

    assert!(
        matches!(result, Err(AgentError::Cancelled(_))),
        "cancel during post_tool_use must return Cancelled, got {result:?}"
    );
    assert_ne!(
        agent.context.current_state(),
        AgentState::Streaming,
        "cancelled batch must not re-enter Streaming"
    );
    assert!(t0.elapsed() < Duration::from_secs(2), "hook must be killed");
    assert!(!second_file.exists(), "second hook skipped after cancel");
    assert_eq!(tool_result_ids(&agent), ["call-a", "call-b"]);

    // Shutdown attribution is consumed exactly once by `handle_cancel`.
    agent.handle_cancel("tool execution").await.unwrap();
    assert_eq!(agent.last_stop_reason, Some(StopReason::Shutdown));
    let markers: Vec<String> = agent
        .message_buffer
        .messages()
        .iter()
        .filter(|m| m.role == Role::User && m.text_content().starts_with("[interrupted:"))
        .map(|m| m.text_content())
        .collect();
    assert_eq!(markers, vec!["[interrupted: daemon shutdown]"]);
}

#[tokio::test]
async fn turn_origin_reaches_tool_exec_ctx() {
    use crate::tools::{Tool, ToolExecCtx};
    use crate::types::{InputOrigin, Result, TaskId, ToolOutput};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::Arc;

    struct OriginProbe;

    #[async_trait]
    impl Tool for OriginProbe {
        fn name(&self) -> &'static str {
            "origin_probe"
        }
        fn desc(&self) -> &'static str {
            "echoes turn_origin"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn exec(&self, _args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
            Ok(ToolOutput::text(format!("{:?}", ctx.turn_origin)))
        }
    }

    let origin = InputOrigin::TaskNotice {
        task_id: TaskId(42),
    };

    // params_for 一层也要透传 self.turn_origin（防止只测 run_single_tool 漏掉取值处）。
    let mut agent = dispatch::spawn_agent().await;
    agent.set_turn_origin(Some(origin.clone()));
    let call = crate::types::ToolCall {
        id: "call-params-origin".to_string(),
        name: "origin_probe".to_string(),
        arguments: json!({}),
        signature: None,
    };
    let message_ids = assign_message_ids(std::slice::from_ref(&call));
    let params = agent.params_for(
        &call,
        &message_ids,
        &CancellationToken::new(),
        &None,
        std::path::Path::new("."),
    );
    assert_eq!(params.turn_origin, Some(origin.clone()));
    drop(agent);

    let data_dir = tempfile::tempdir().unwrap();
    let result = run_single_tool(RunSingleToolParams {
        tool_opt: Some(Arc::new(OriginProbe)),
        call_id: "tool-call-origin".to_string(),
        call_name: "origin_probe".to_string(),
        arguments: json!({}),
        message_id: crate::types::MessageId::new(),
        cancel_token: CancellationToken::new(),
        working_dir: std::path::PathBuf::from("."),
        data_dir: data_dir.path().to_path_buf(),
        session_id: "session".to_string(),
        turn: None,
        turn_origin: Some(origin.clone()),
        max_tool_output_length: 4096,
        tool_search_context: None,
    })
    .await;

    let text = result
        .message
        .content
        .iter()
        .filter_map(|b| b.as_text())
        .collect::<String>();
    assert!(text.contains("TaskNotice") && text.contains("42"), "{text}");
}

struct GateDeferredTool(&'static str);

#[async_trait::async_trait]
impl crate::tools::Tool for GateDeferredTool {
    fn name(&self) -> &str {
        self.0
    }
    fn desc(&self) -> &'static str {
        "deferred gate probe"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn exposure(&self) -> crate::tools::ToolExposure {
        crate::tools::ToolExposure::Deferred
    }
    async fn exec(
        &self,
        _args: serde_json::Value,
        _ctx: crate::tools::ToolExecCtx<'_>,
    ) -> crate::types::Result<crate::types::ToolOutput> {
        Ok(crate::types::ToolOutput::text("ran"))
    }
}

struct GateHiddenTool;

#[async_trait::async_trait]
impl crate::tools::Tool for GateHiddenTool {
    fn name(&self) -> &'static str {
        "hidden_probe"
    }
    fn desc(&self) -> &'static str {
        "hidden probe"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn exposure(&self) -> crate::tools::ToolExposure {
        crate::tools::ToolExposure::Hidden
    }
    async fn exec(
        &self,
        _args: serde_json::Value,
        _ctx: crate::tools::ToolExecCtx<'_>,
    ) -> crate::types::Result<crate::types::ToolOutput> {
        Ok(crate::types::ToolOutput::text("must not run"))
    }
}

#[tokio::test]
async fn declaration_gate_reason_matches_blocklist_and_tool_search_availability() {
    let data_dir = tempfile::tempdir().unwrap();
    let mut agent = dispatch::spawn_agent_with_data_dir(data_dir.path().to_path_buf()).await;
    agent.tool_exposure_policy = crate::tools::exposure::ToolExposurePolicy::new(
        vec!["^blocked_def$".to_string(), "^tool_search$".to_string()],
        Vec::new(),
    );
    agent
        .tool_registry
        .register(GateDeferredTool("blocked_def"));
    agent.tool_registry.register(GateDeferredTool("plain_def"));
    agent.tool_registry.register(GateHiddenTool);
    assert!(!agent.tool_registry.has("tool_search"));

    let result_text = |agent: &crate::agent::Agent, call_id: &str| -> String {
        agent
            .message_buffer
            .messages()
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(call_id))
            .unwrap_or_else(|| panic!("missing tool result for {call_id}"))
            .text_content()
    };

    // 1 & 2: blocked Deferred tool and unblocked Deferred tool without tool_search available.
    // 4: unregistered tool must pass through the gate to the Unknown tool path.
    agent
        .execute_tools(vec![
            ToolCall {
                id: "g1".into(),
                name: "blocked_def".into(),
                arguments: json!({}),
                signature: None,
            },
            ToolCall {
                id: "g2".into(),
                name: "plain_def".into(),
                arguments: json!({}),
                signature: None,
            },
            ToolCall {
                id: "g3".into(),
                name: "unregistered_tool".into(),
                arguments: json!({}),
                signature: None,
            },
            ToolCall {
                id: "g6".into(),
                name: "hidden_probe".into(),
                arguments: json!({}),
                signature: None,
            },
        ])
        .await
        .unwrap();

    let r1 = result_text(&agent, "g1");
    assert!(r1.contains("not declared for this turn"), "{r1}");
    assert!(!r1.contains("Call tool_search first"), "{r1}");
    let r2 = result_text(&agent, "g2");
    assert!(r2.contains("not declared for this turn"), "{r2}");
    assert!(!r2.contains("Call tool_search first"), "{r2}");
    let r3 = result_text(&agent, "g3");
    assert!(r3.contains("Unknown tool: unregistered_tool"), "{r3}");
    let r6 = result_text(&agent, "g6");
    assert!(r6.contains("not declared for this turn"), "{r6}");
    assert!(!r6.contains("Call tool_search first"), "{r6}");
    assert!(!r6.contains("must not run"), "{r6}");

    // 3: once tool_search is present, unblocked Deferred gets search guidance,
    // while blocklisted Deferred still gets the plain not-declared reason.
    agent
        .tool_registry
        .register(crate::tools::tool_search::ToolSearchTool::new(
            agent.tool_exposure_policy.clone(),
        ));
    agent
        .execute_tools(vec![
            ToolCall {
                id: "g4".into(),
                name: "plain_def".into(),
                arguments: json!({}),
                signature: None,
            },
            ToolCall {
                id: "g5".into(),
                name: "blocked_def".into(),
                arguments: json!({}),
                signature: None,
            },
        ])
        .await
        .unwrap();

    let r4 = result_text(&agent, "g4");
    assert!(r4.contains("Call tool_search first"), "{r4}");
    let r5 = result_text(&agent, "g5");
    assert!(r5.contains("not declared for this turn"), "{r5}");
    assert!(!r5.contains("Call tool_search first"), "{r5}");
}
