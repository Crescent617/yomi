use super::{
    is_stream_completion_consistent, retry_delay, should_auto_continue,
    should_retry_streaming_error, wait_for_retry, RETRY_AFTER_CAP, RETRY_BASE_DELAY,
    RETRY_MAX_DELAY,
};
use crate::agent::{AgentError, CancelToken};
use crate::types::FinishReason;
use std::time::Duration;

/// 改 stream 重试相关环境变量的测试必须串行：env 是进程级的，并行跑时
/// 一个测试设的预算/次数会漏进另一个测试（2026-11-28 实测互染：预算=1
/// 让 Retry-After 测试的首次失败直接触发预算分支，Retrying 事件缺席）。
static STREAM_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn auto_continue_is_claimed_only_once_until_reset() {
    let mut used = false;
    assert!(should_auto_continue(
        &mut used,
        Some(FinishReason::MaxTokens)
    ));
    assert!(!should_auto_continue(&mut used, None));

    used = false;
    assert!(!should_auto_continue(&mut used, None));
    assert!(!used);
}

#[test]
fn auto_continue_ignores_normal_finish_reasons() {
    let mut used = false;
    assert!(!should_auto_continue(&mut used, Some(FinishReason::Stop)));
    assert!(!used);
}

#[test]
fn pause_and_refusal_are_consistent_terminals_without_tool_calls() {
    assert!(is_stream_completion_consistent(
        Some(FinishReason::PauseTurn),
        false
    ));
    assert!(is_stream_completion_consistent(
        Some(FinishReason::Refusal),
        false
    ));
    assert!(!is_stream_completion_consistent(
        Some(FinishReason::Refusal),
        true
    ));
}

#[test]
fn pause_and_refusal_do_not_consume_max_token_auto_continue() {
    let mut used = false;
    assert!(!should_auto_continue(
        &mut used,
        Some(FinishReason::PauseTurn)
    ));
    assert!(!should_auto_continue(
        &mut used,
        Some(FinishReason::Refusal)
    ));
}

#[test]
fn repeat_is_a_consistent_terminal_and_never_auto_continues() {
    assert!(is_stream_completion_consistent(
        Some(FinishReason::Repeat),
        false
    ));
    assert!(!is_stream_completion_consistent(
        Some(FinishReason::Repeat),
        true
    ));
    // Auto-continuing a repetition stop would loop forever.
    let mut used = false;
    assert!(!should_auto_continue(&mut used, Some(FinishReason::Repeat)));
}

#[test]
fn repeat_parses_from_provider_string() {
    assert_eq!(
        FinishReason::from_provider_str("repeat"),
        Some(FinishReason::Repeat)
    );
}

#[test]
fn non_retryable_streaming_error_gets_one_recovery_attempt() {
    assert!(should_retry_streaming_error(0, false));
    assert!(!should_retry_streaming_error(1, false));
}

#[test]
fn retryable_streaming_error_uses_full_retry_budget() {
    assert!(should_retry_streaming_error(0, true));
    assert!(should_retry_streaming_error(10, true));
}

#[tokio::test]
async fn retry_delay_completes_without_cancellation() {
    let token = CancelToken::new();

    let result = wait_for_retry(&token, Duration::from_millis(1)).await;

    assert!(result.is_ok());
}

#[tokio::test]
async fn retry_delay_is_interrupted_by_cancellation() {
    let token = CancelToken::new();
    let cancel = token.clone();

    let result = tokio::time::timeout(Duration::from_millis(100), async move {
        let waiting = wait_for_retry(&token, Duration::from_secs(30));
        tokio::pin!(waiting);

        tokio::task::yield_now().await;
        cancel.cancel();
        waiting.await
    })
    .await
    .expect("retry delay should stop promptly after cancellation");

    assert!(matches!(
        result,
        Err(AgentError::Cancelled(context)) if context == "streaming retry"
    ));
}

#[tokio::test]
async fn retry_delay_observes_existing_cancellation() {
    let token = CancelToken::new();
    token.cancel();

    let result = wait_for_retry(&token, Duration::from_secs(30)).await;

    assert!(matches!(result, Err(AgentError::Cancelled(_))));
}

#[test]
fn retry_delay_honors_retry_after_hint_with_floor_and_cap() {
    // A server hint wins over the exponential backoff (hint + up to 25% jitter).
    let delay = retry_delay(3, Some(Duration::from_secs(7)));
    let base = Duration::from_secs(7);
    assert!(
        delay >= base && delay <= base + base / 4,
        "hint + jitter: {delay:?}"
    );

    // `Retry-After: 0` must not spin a hot retry loop — floored at 1s.
    let delay = retry_delay(1, Some(Duration::ZERO));
    let floor = Duration::from_secs(1);
    assert!(
        delay >= floor && delay <= floor + floor / 4,
        "floor + jitter: {delay:?}"
    );

    // … capped generously — window-based rate limits ask for long waits
    // (jitter is clamped back into the cap).
    assert_eq!(
        retry_delay(1, Some(Duration::from_hours(2))),
        RETRY_AFTER_CAP
    );
}

#[test]
fn retry_delay_backs_off_exponentially_with_jitter_and_cap() {
    let mut prev_base = Duration::ZERO;
    for attempt in 1u32..=25 {
        let shift = attempt.saturating_sub(1).min(20);
        let base = RETRY_BASE_DELAY
            .saturating_mul(1u32 << shift)
            .min(RETRY_MAX_DELAY);
        let delay = retry_delay(attempt, None);
        assert!(
            delay >= base,
            "attempt {attempt}: {delay:?} below base {base:?}"
        );
        assert!(
            delay <= base + base / 4,
            "attempt {attempt}: {delay:?} above base {base:?} + 25% jitter"
        );
        assert!(base >= prev_base, "backoff never shrinks");
        prev_base = base;
    }
    // Long attempts saturate at the cap.
    assert_eq!(
        RETRY_BASE_DELAY
            .saturating_mul(1u32 << 20)
            .min(RETRY_MAX_DELAY),
        RETRY_MAX_DELAY
    );
}

/// Providers may emit `TokenUsage` multiple times per response (e.g. both
/// choice-level and top-level usage chunks). Only one usage record should be
/// persisted per stream, using the final reported values.
#[tokio::test]
async fn repeated_token_usage_events_are_recorded_once() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::{ModelConfig, ModelStream, ModelStreamItem, TokenUsage};
    use crate::storage::UsageStore;
    use crate::types::{MessageId, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let usage_store: Arc<dyn UsageStore> = Arc::new(crate::storage::SqliteUsageStore::new(pool));

    let model_config = ModelConfig {
        name: "test".to_string(),
        model_id: "test-id".to_string(),
        ..ModelConfig::default()
    };
    let mut models = BTreeMap::new();
    models.insert("test".to_string(), model_config.clone());
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        None,
        Some(usage_store.clone()),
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
    agent.current_model_config = Some(Arc::new(model_config));

    let usage = TokenUsage::new(100, 10, None);
    let items = vec![
        Ok(ModelStreamItem::TokenUsage(usage)),
        Ok(ModelStreamItem::TokenUsage(usage)),
        Ok(ModelStreamItem::TokenUsage(usage)),
    ];
    let mut stream: ModelStream = Box::pin(futures::stream::iter(items));

    let result = agent
        .collect_stream_output(&mut stream, MessageId::new())
        .await
        .unwrap();

    assert_eq!(result.token_usage, Some(usage));
    let records = usage_store.list_records(None, 10).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].prompt_tokens, 100);
    assert_eq!(records[0].completion_tokens, 10);
}

/// Key-cap 退化熔断：abort 会计数，一次干净响应清零，连满
/// `KEY_CAP_STREAK_LIMIT` 次报 `DegenerateOutput` 结束 turn。
#[tokio::test]
async fn key_cap_streak_fails_the_turn_after_limit() {
    use crate::agent::{Agent, AgentError, AgentShared, AgentSpawnArgs};
    use crate::provider::{ModelStream, ModelStreamItem};
    use crate::types::{FinishReason, MessageId, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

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

    // A stream whose tool call args exceed the key cap: collect flags the
    // abort and pretends MaxTokens truncation.
    let garbage = {
        use std::fmt::Write as _;
        let mut s = String::from("{\"path\":\"x\",");
        for i in 0..600 {
            let _ = write!(s, "\"replace_all{i}\":false,");
        }
        s
    };
    let items = vec![Ok(ModelStreamItem::ToolCallDelta {
        id: "call_1".into(),
        name: "edit".into(),
        arguments_delta: garbage,
    })];
    let mut stream: ModelStream = Box::pin(futures::stream::iter(items));
    let result = agent
        .collect_stream_output(&mut stream, MessageId::new())
        .await
        .unwrap();
    assert!(result.key_cap_aborted);
    assert_eq!(result.finish_reason, Some(FinishReason::MaxTokens));

    // Streak grows per abort; the limit-th abort errors out.
    assert!(agent.record_key_cap_outcome(true).is_ok());
    assert!(agent.record_key_cap_outcome(true).is_ok());
    let err = agent.record_key_cap_outcome(true).unwrap_err();
    assert!(
        matches!(err, AgentError::DegenerateOutput { attempts: 3 }),
        "expected DegenerateOutput after 3 aborts, got: {err}"
    );

    // A clean response resets the streak: two more aborts are tolerated.
    agent.record_key_cap_outcome(false).unwrap();
    assert!(agent.record_key_cap_outcome(true).is_ok());
    assert!(agent.record_key_cap_outcome(true).is_ok());
}

/// `/clear` must not drop the system prompt: the conversation is wiped but
/// the agent keeps the prompt assembled at spawn.
#[tokio::test]
async fn handle_clear_keeps_system_prompt() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::{ContentBlock, Message, Role, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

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
        base_prompt: "BASE_PROMPT_MARKER".to_string(),
        skills: Vec::new(),
        history: vec![
            Arc::new(Message::user("hello")),
            Arc::new(Message::user("again")),
        ],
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

    // Sanity: system + fixed pair + two history messages.
    assert_eq!(agent.message_buffer.len(), 5);

    agent.handle_clear().await;

    let messages = agent.message_buffer.messages();
    assert_eq!(messages.len(), 3, "clear keeps system + env + skills");
    assert_eq!(messages[0].role, Role::System);
    assert!(
        crate::prompt::is_session_env_message(&messages[1]),
        "env fixture survives clear"
    );
    assert!(
        crate::prompt::is_session_skills_message(&messages[2]),
        "skills fixture survives clear"
    );
    let prompt_text = messages[0]
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("system prompt has text");
    assert!(prompt_text.contains("BASE_PROMPT_MARKER"));
}

#[tokio::test]
async fn agent_new_injects_project_instruction_into_skills_message() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::{ContentBlock, Role, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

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
        base_prompt: "BASE".to_string(),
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
        project_instruction: Some("PROJECT_INSTR_MARKER".to_string()),
    };
    let agent = Agent::new(&shared, args).await;
    let messages = agent.message_buffer.messages();
    assert_eq!(messages[0].role, Role::System);
    let text_of = |m: &crate::types::Message| -> String {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    };
    // SP 逐字节稳定：项目指令不在 SP，随 skills 消息进上下文。
    assert!(!text_of(&messages[0]).contains("PROJECT_INSTR_MARKER"));
    let skills_msg = messages
        .iter()
        .find(|m| text_of(m).starts_with(crate::prompt::SESSION_SKILLS_MARKER))
        .expect("skills message present");
    assert!(
        text_of(skills_msg).contains("PROJECT_INSTR_MARKER"),
        "{}",
        text_of(skills_msg)
    );
}

/// Compaction results intentionally exclude system messages (see
/// `Compactor::full_compact`); `apply_compacted_messages` must re-prepend the
/// buffer's system prompt so `/compact` and auto-compaction never lose it.
#[tokio::test]
async fn apply_compacted_messages_keeps_system_prompt() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::{ContentBlock, Message, Role, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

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
        base_prompt: "BASE_PROMPT_MARKER".to_string(),
        skills: Vec::new(),
        history: vec![
            Arc::new(Message::user("hello")),
            Arc::new(Message::user("again")),
        ],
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

    // Full-compaction-shaped result: summary + recent, no system message.
    let compacted = vec![
        Arc::new(Message::user("[summary] talked about greetings")),
        Arc::new(Message::user("again")),
    ];
    let rewritten = agent.apply_compacted_messages(compacted).await;

    assert!(rewritten);
    let messages = agent.message_buffer.messages();
    // [system, env, skills] fixtures survive ahead of the compacted content.
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0].role, Role::System);
    assert!(
        crate::prompt::is_session_env_message(&messages[1]),
        "env fixture survives compaction"
    );
    assert!(
        crate::prompt::is_session_skills_message(&messages[2]),
        "skills fixture survives compaction"
    );
    let prompt_text = messages[0]
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("system prompt has text");
    assert!(prompt_text.contains("BASE_PROMPT_MARKER"));
    assert_eq!(messages[3].role, Role::User);
    assert_eq!(messages[4].role, Role::User);
}

/// `/compact` 的事件契约：手动 compact（无 run 包裹）必须发出
/// `Compacting{true}` → `Compacting{false}` → `Compacted` 序列——频道状态卡
/// 靠 `Compacting` 建卡、靠 `Compacted` 结算；早期失败（此处用空模型表触发
/// 模型解析失败）也不例外，否则卡片永远转圈。
#[tokio::test]
async fn force_full_compact_emits_event_bracket_on_early_failure() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::event::{Event, ModelEvent};
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let event_bus = crate::comms::EventBus::new();
    let mut shared = AgentShared::new(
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
    );
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared);

    let working_dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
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
    let mut subscriber = event_bus.subscribe(session_id.clone());
    let mut agent = Agent::new(&shared, args).await;

    let result = agent
        .force_full_compact(crate::hook::CompactTrigger::Manual)
        .await;
    assert!(result.is_err(), "no models configured — must fail");

    // Drain until Compacted shows up, collecting the compact event flow.
    let mut flow = Vec::new();
    while let Ok(Some((_, envelope))) =
        tokio::time::timeout(Duration::from_secs(2), subscriber.recv()).await
    {
        let is_terminal = matches!(envelope.event, Event::Model(ModelEvent::Compacted { .. }));
        match &envelope.event {
            Event::Model(ModelEvent::Compacting { active }) => {
                flow.push(format!("compacting:{active}"));
            }
            Event::Model(ModelEvent::Compacted { summary, is_error }) => {
                flow.push(format!("compacted:{is_error}:{summary}"));
            }
            _ => {}
        }
        if is_terminal {
            break;
        }
    }
    assert_eq!(flow.len(), 3, "full bracket expected, got: {flow:?}");
    assert_eq!(flow[0], "compacting:true");
    assert_eq!(flow[1], "compacting:false");
    assert!(
        flow[2].starts_with("compacted:true:Model resolution failed"),
        "early failure must settle as an error outcome: {}",
        flow[2]
    );
}

/// 从事件流里取下一条 `Compacted`（忽略其余事件）。
async fn next_compacted(subscriber: &mut crate::comms::EventBusSubscriber) -> (String, bool) {
    while let Ok(Some((_, envelope))) =
        tokio::time::timeout(Duration::from_secs(2), subscriber.recv()).await
    {
        if let crate::event::Event::Model(crate::event::ModelEvent::Compacted {
            summary,
            is_error,
        }) = envelope.event
        {
            return (summary, is_error);
        }
    }
    panic!("no Compacted event emitted");
}

/// `handle_compaction_result` 把任何结局落成 `Compacted` 事件：成功、取消、
/// API 失败都结算（取消另发 `Stopped{Cancelled}`，此处只断言 Compacted）。
#[tokio::test]
async fn compaction_result_emits_compacted_outcome() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::compactor::CompactionError;
    use crate::provider::ModelConfig;
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let event_bus = crate::comms::EventBus::new();
    let mut shared = AgentShared::new(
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
    );
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared);

    let working_dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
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
    let mut subscriber = event_bus.subscribe(session_id.clone());
    let mut agent = Agent::new(&shared, args).await;
    let model_config = ModelConfig::default();

    // Success with nothing to do.
    let ok = agent
        .handle_compaction_result(Ok(None), 0, &model_config)
        .await;
    assert!(matches!(ok, Ok(ref s) if s == "No compaction needed"));
    assert_eq!(
        next_compacted(&mut subscriber).await,
        ("No compaction needed".to_string(), false)
    );

    // Cancelled.
    let cancelled = agent
        .handle_compaction_result(Err(CompactionError::Cancelled), 0, &model_config)
        .await;
    assert!(matches!(
        cancelled,
        Err(crate::agent::agent::CompactError::Cancelled)
    ));
    assert_eq!(
        next_compacted(&mut subscriber).await,
        ("Compaction was cancelled".to_string(), true)
    );

    // API failure.
    let failed = agent
        .handle_compaction_result(
            Err(CompactionError::Api("boom".to_string())),
            0,
            &model_config,
        )
        .await;
    assert!(
        matches!(failed, Err(crate::agent::agent::CompactError::Failed(ref e)) if e.contains("boom"))
    );
    let (summary, is_error) = next_compacted(&mut subscriber).await;
    assert!(is_error);
    assert!(summary.contains("boom"), "summary: {summary}");
}

/// A cancelled agent exits its loop instead of resetting and continuing:
/// the next input respawns it with freshly assembled context (this is what
/// makes `/cancel` double as a session reload).
#[tokio::test]
async fn cancelled_agent_exits_loop() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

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
    let agent = Agent::new(&shared, args).await;
    agent.cancel_token.cancel();

    let result = tokio::time::timeout(Duration::from_secs(2), agent.start_loop())
        .await
        .expect("cancelled agent should exit promptly");
    assert!(result.is_ok());
}

/// 429 + `Retry-After` end to end: the stub model endpoint always returns
/// 429 with `Retry-After: 1`; the hint must flow HTTP header → provider
/// error → retry loop → the emitted `Retrying` event's `wait_ms` (floored
/// at 1s, plus up to 25% jitter).
#[tokio::test]
#[allow(clippy::await_holding_lock)] // 环境变量互斥锁需要跨 await 持有
async fn retrying_event_carries_retry_after_wait() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // One retry only: the first failure emits the Retrying event under
    // test, the second fails the run. 串行化：env 是进程级的。
    let _env = STREAM_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("YOMI_STREAM_MAX_RETRIES", "1");

    // Stub model endpoint: read the full request (so the client never sees
    // a premature close), then always 429 with `Retry-After: 1`.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                    {
                        break pos;
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let content_length: usize = headers
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while buf.len() - header_end < content_length {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = r#"{"error":{"message":"rate limited","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#;
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let model_config = ModelConfig {
        name: "test".to_string(),
        model_id: "stub-model".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub-key".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    };
    let mut models = BTreeMap::new();
    models.insert("test".to_string(), model_config);
    let event_bus = crate::comms::EventBus::new();
    let mut shared = AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    );
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared);

    let working_dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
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
    let mut subscriber = event_bus.subscribe(session_id.clone());
    let mut agent = Agent::new(&shared, args).await;

    let result = agent.handle_streaming_with_retry().await;
    std::env::remove_var("YOMI_STREAM_MAX_RETRIES");
    assert!(result.is_err(), "stub always 429s — the run must fail");

    // Drain events until the Retrying one shows up.
    let mut seen = None;
    let mut error_before_retrying = false;
    while let Ok(Some((_, envelope))) =
        tokio::time::timeout(Duration::from_secs(2), subscriber.recv()).await
    {
        match &envelope.event {
            crate::event::Event::Agent(crate::event::AgentEvent::Error { .. }) => {
                error_before_retrying = true;
            }
            crate::event::Event::Agent(crate::event::AgentEvent::Retrying { .. }) => {
                seen = Some(envelope.event);
                break;
            }
            _ => {}
        }
    }
    // The Error event must precede Retrying so the status card's single
    // phase slot settles on the richer Retrying title (attempt + delay).
    assert!(
        error_before_retrying,
        "Error must be emitted before Retrying"
    );
    let Some(crate::event::Event::Agent(crate::event::AgentEvent::Retrying {
        attempt,
        max_attempts,
        reason,
        wait_ms,
    })) = seen
    else {
        panic!("no Retrying event emitted");
    };
    assert_eq!((attempt, max_attempts), (1, 1));
    assert!(reason.contains("429"), "reason: {reason}");
    // `Retry-After: 1` + up to 25% jitter.
    assert!((1000..=1250).contains(&wait_ms), "wait_ms: {wait_ms}");
}

/// 中断标记（`mark_interrupted`）：落库为带 metadata 的 user 消息，且通过
/// `has_user_after` guard 使 `pending_tool_calls` 收口为 None——被打断的工具
/// 批不会在重生后被静默重跑。
#[tokio::test]
async fn interrupted_marker_closes_pending_tool_batch() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::storage::UsageStore;
    use crate::types::{Message, Role, SessionId, ToolCall};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let usage_store: Arc<dyn UsageStore> = Arc::new(crate::storage::SqliteUsageStore::new(pool));

    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..ModelConfig::default()
        },
    );
    let store_dir = tempfile::tempdir().unwrap();
    let message_store: Arc<dyn crate::storage::MessageStore> =
        Arc::new(crate::storage::message::jsonl::JsonlMessageStore::new(
            store_dir.path().to_path_buf(),
            store_dir.path().to_path_buf(),
        ));
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        Some(message_store),
        Some(usage_store),
        None,
        Vec::new(),
        None,
    ));

    // 历史：一个被打断的工具批（assistant 带 tool_calls、无结果）。
    let call = ToolCall {
        id: "call-1".to_string(),
        name: "shell".to_string(),
        arguments: serde_json::json!({"command": "brew upgrade yomi"}),
        signature: None,
    };
    let history = vec![
        Arc::new(Message::user("升级一下")),
        Arc::new(Message {
            role: Role::Assistant,
            tool_calls: Some(vec![call]),
            ..Default::default()
        }),
    ];

    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: vec!["probe_def_*".to_string()],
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
    let mut agent = Agent::new(&shared, args).await;

    // 打断前有 pending；标记后收口。
    assert!(agent.pending_tool_calls().is_some());
    agent
        .mark_interrupted(
            "daemon restarting — outcome of interrupted work unknown",
            true,
        )
        .await;

    // 直写落盘：store 里能读回（不依赖事件总线）。
    let sid = agent.session_id.0.clone();
    let persisted = shared
        .message_store
        .as_ref()
        .unwrap()
        .get(&sid)
        .await
        .unwrap();
    let marker = persisted.last().expect("marker persisted");
    assert_eq!(marker.role, Role::User);
    assert_eq!(
        marker
            .metadata
            .as_ref()
            .and_then(|m| m.get(crate::types::INTERRUPTED_META_KEY))
            .map(String::as_str),
        Some("true")
    );

    let messages = agent.message_buffer.messages();
    let last = messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    let text = match &last.content[0] {
        crate::types::ContentBlock::Text { text } => text.as_str(),
        other => panic!("expected text block, got {other:?}"),
    };
    assert!(text.contains("interrupted: daemon restarting"));
    assert_eq!(
        last.metadata
            .as_ref()
            .and_then(|m| m.get(crate::types::INTERRUPTED_META_KEY))
            .map(String::as_str),
        Some("true")
    );
    assert!(agent.pending_tool_calls().is_none());
}

/// `pre_tool_use` hook 否决：工具不执行、不经权限检查，hook 的 stderr 作为
/// tool error 结果直接落进消息缓冲（与权限否决同一通道，无新事件类型）。
#[cfg(unix)]
#[tokio::test]
async fn pre_tool_use_hook_denies_tool_call() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::{ContentBlock, Message, Role, SessionId, ToolCall};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let data_dir = tempfile::tempdir().unwrap();
    // 硬编码路径是有意的契约钉死：hooks 目录契约改名必须炸测试。
    let hook_dir = data_dir.path().join("hooks").join("pre_tool_use");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let hook = hook_dir.join("10-guard");
    {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let mut f = std::fs::File::create(&hook).unwrap();
        writeln!(f, "#!/bin/sh").unwrap();
        writeln!(f, "echo 'blocked by test hook' >&2; exit 2").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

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
        data_dir.path().to_path_buf(),
    ));

    let call = ToolCall {
        id: "call-1".to_string(),
        name: "shell".to_string(),
        arguments: serde_json::json!({"command": "touch should_not_exist"}),
        signature: None,
    };
    let history = vec![
        Arc::new(Message::user("跑一下")),
        Arc::new(Message {
            role: Role::Assistant,
            tool_calls: Some(vec![call]),
            ..Default::default()
        }),
    ];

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
    let mut agent = Agent::new(&shared, args).await;

    agent.handle_execute_tool().await.unwrap();

    // 否决落成 tool error 结果（hook stderr 即原因），且 shell 未执行。
    let messages = agent.message_buffer.messages();
    let result = messages.last().unwrap();
    assert_eq!(result.role, Role::Tool);
    assert_eq!(result.tool_call_id.as_deref(), Some("call-1"));
    match &result.content[0] {
        ContentBlock::Text { text } => {
            assert!(text.contains("blocked by test hook"), "got: {text}");
        }
        other => panic!("expected text block, got {other:?}"),
    }
    assert!(!working_dir.path().join("should_not_exist").exists());
}

/// Rewind 语义：以 message id 为准，上下文（buffer）和 checkpoint 两个存储
/// 各自尽力处理——有哪边处理哪边，两边都没有才报 "not found"。
/// 背景：compaction 会重写 buffer 但保留 checkpoint（旧 id 悬空）；
/// 反过来消息也可能没有 checkpoint。
mod rewind_tests {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::checkpoint::{CheckpointStore, FilesystemCheckpointStore, RewindTarget};
    use crate::provider::ModelConfig;
    use crate::types::{Message, MessageId, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    struct RewindHarness {
        agent: Agent,
        checkpoint_store: Arc<dyn CheckpointStore>,
        session_id: String,
        event_bus: Arc<crate::comms::EventBus>,
        // 持有 tempdir，drop 时自动清理。
        _data_dir: tempfile::TempDir,
        _working_dir: tempfile::TempDir,
    }

    async fn build(history: Vec<Arc<Message>>) -> RewindHarness {
        let data_dir = tempfile::tempdir().unwrap();
        let working_dir = tempfile::tempdir().unwrap();
        let checkpoint_store: Arc<dyn CheckpointStore> =
            Arc::new(FilesystemCheckpointStore::new(data_dir.path()));

        let mut models = BTreeMap::new();
        models.insert(
            "test".to_string(),
            ModelConfig {
                name: "test".to_string(),
                model_id: "test-id".to_string(),
                ..ModelConfig::default()
            },
        );
        let mut shared = AgentShared::new(
            Arc::new(models),
            "test".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            Some(checkpoint_store.clone()),
        );
        let event_bus = crate::comms::EventBus::new();
        shared.event_bus = Some(event_bus.clone());
        let shared = Arc::new(shared);

        let session_id = SessionId::new().to_string();
        let args = AgentSpawnArgs {
            defer_tools: Vec::new(),
            base_prompt: "test".to_string(),
            skills: Vec::new(),
            history,
            session_id: session_id.clone(),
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
        let agent = Agent::new(&shared, args).await;
        RewindHarness {
            agent,
            checkpoint_store,
            session_id,
            event_bus,
            _data_dir: data_dir,
            _working_dir: working_dir,
        }
    }

    /// 消息在 buffer 里、但没有 checkpoint：只截断上下文，不报错。
    #[tokio::test]
    async fn rewind_without_checkpoint_only_truncates_context() {
        let m1 = Arc::new(Message::user("first"));
        let m2 = Arc::new(Message::user("second"));
        let target_id = m1.id.clone();
        let mut harness = build(vec![m1, m2]).await;
        let before = harness.agent.message_buffer.len();

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        harness
            .agent
            .process_rewind(target_id.clone(), RewindTarget::Both, tx)
            .await
            .expect("rewind should succeed without checkpoint");
        rx.recv().await.expect("result sent").expect("ok result");

        let messages = harness.agent.message_buffer.messages();
        assert_eq!(messages.len(), before - 2);
        assert!(!messages.iter().any(|m| m.id == target_id));
    }

    /// compact 后的场景：消息已不在 buffer，但 checkpoint 还在（悬空 id）：
    /// 只处理 checkpoint（删除目标及之后的 checkpoint），不报错。
    #[tokio::test]
    async fn rewind_stale_checkpoint_after_compact_only_processes_checkpoint() {
        let mut harness = build(vec![Arc::new(Message::user("kept"))]).await;
        let stale_id = MessageId::new();
        let later_id = MessageId::new();
        harness
            .checkpoint_store
            .create_checkpoint(&harness.session_id, stale_id.as_str(), "old turn", vec![])
            .await
            .unwrap();
        harness
            .checkpoint_store
            .create_checkpoint(&harness.session_id, later_id.as_str(), "later turn", vec![])
            .await
            .unwrap();

        let before_msgs = harness.agent.message_buffer.len();
        let mut subscriber = harness
            .event_bus
            .subscribe(SessionId::from(harness.session_id.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        harness
            .agent
            .process_rewind(stale_id.clone(), RewindTarget::Both, tx)
            .await
            .expect("rewind should succeed for stale checkpoint");
        rx.recv().await.expect("result sent").expect("ok result");

        // 上下文不动，目标及之后的 checkpoint 被删除。
        assert_eq!(harness.agent.message_buffer.len(), before_msgs);
        let remaining = harness
            .checkpoint_store
            .get_session_checkpoints(&harness.session_id)
            .await
            .unwrap();
        assert!(remaining.is_empty(), "checkpoints should be rewound");

        // 即使上下文没动，也必须发 MessageReplaced：checkpoint 回滚会把磁盘
        // 消息快照恢复成旧版本，持久化层需要用当前 buffer 覆盖回去，否则
        // session 重载后被 compact 掉的旧消息会复活。
        let (_, envelope) =
            tokio::time::timeout(std::time::Duration::from_secs(2), subscriber.recv())
                .await
                .expect("MessageReplaced emitted")
                .unwrap();
        assert!(
            matches!(
                envelope.event,
                crate::event::Event::Internal(crate::event::InternalEvent::MessageReplaced { .. })
            ),
            "expected MessageReplaced, got {:?}",
            envelope.event
        );
    }

    /// 正常 /undo 主路径：消息在 buffer 且有 checkpoint——两边都处理：
    /// 截断上下文并删除目标及之后的 checkpoint。
    #[tokio::test]
    async fn rewind_with_both_sides_processes_context_and_checkpoint() {
        let m1 = Arc::new(Message::user("first"));
        let m2 = Arc::new(Message::user("second"));
        let target_id = m1.id.clone();
        let mut harness = build(vec![m1, m2]).await;
        harness
            .checkpoint_store
            .create_checkpoint(&harness.session_id, target_id.as_str(), "turn one", vec![])
            .await
            .unwrap();
        harness
            .checkpoint_store
            .create_checkpoint(
                &harness.session_id,
                MessageId::new().as_str(),
                "turn two",
                vec![],
            )
            .await
            .unwrap();
        let before = harness.agent.message_buffer.len();

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        harness
            .agent
            .process_rewind(target_id.clone(), RewindTarget::Both, tx)
            .await
            .expect("rewind should succeed");
        rx.recv().await.expect("result sent").expect("ok result");

        let messages = harness.agent.message_buffer.messages();
        assert_eq!(messages.len(), before - 2);
        assert!(!messages.iter().any(|m| m.id == target_id));
        let remaining = harness
            .checkpoint_store
            .get_session_checkpoints(&harness.session_id)
            .await
            .unwrap();
        assert!(
            remaining.is_empty(),
            "target and later checkpoints should be deleted"
        );
    }

    /// Files-only 回滚（TUI 可达）：只处理 checkpoint，对话上下文必须不动。
    #[tokio::test]
    async fn rewind_files_only_keeps_context() {
        let m1 = Arc::new(Message::user("first"));
        let target_id = m1.id.clone();
        let mut harness = build(vec![m1]).await;
        harness
            .checkpoint_store
            .create_checkpoint(&harness.session_id, target_id.as_str(), "turn one", vec![])
            .await
            .unwrap();
        let before = harness.agent.message_buffer.len();

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        harness
            .agent
            .process_rewind(target_id.clone(), RewindTarget::Files, tx)
            .await
            .expect("files-only rewind should succeed");
        rx.recv().await.expect("result sent").expect("ok result");

        assert_eq!(harness.agent.message_buffer.len(), before);
        assert!(
            harness
                .agent
                .message_buffer
                .messages()
                .iter()
                .any(|m| m.id == target_id),
            "files-only rewind must not truncate the conversation"
        );
        let remaining = harness
            .checkpoint_store
            .get_session_checkpoints(&harness.session_id)
            .await
            .unwrap();
        assert!(remaining.is_empty());
    }

    /// 两边都没有这个 id：仍然报 not found。
    #[tokio::test]
    async fn rewind_unknown_id_still_errors() {
        let mut harness = build(vec![Arc::new(Message::user("kept"))]).await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let result = harness
            .agent
            .process_rewind(MessageId::new(), RewindTarget::Both, tx)
            .await;
        let err = result.expect_err("unknown id should error");
        assert!(err.to_string().contains("not found"), "err: {err}");
        rx.recv()
            .await
            .expect("result sent")
            .expect_err("err result");
    }
}

/// 空 completion 毒化回归：模型抽风返回零内容（只有 usage + 无法映射的
/// `finish_reason`）时，回合以 Failed 干净收场，且**不落盘**空 assistant
/// 消息——否则它随每次后续请求重放，被严格网关以 400 "assistant must not
/// be empty" 拒绝，session 被永久毒化。
#[tokio::test]
async fn empty_completion_is_not_persisted_and_fails_turn_cleanly() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::types::{Role, SessionId};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Stub model endpoint: read the full request, then answer with an empty
    // completion — no content deltas, only usage and an unmappable
    // finish_reason (=> FinishReason::Unknown).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                    {
                        break pos;
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let content_length: usize = headers
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while buf.len() - header_end < content_length {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = concat!(
                    "data: {\"id\":\"chatcmpl-poison\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-poison\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"mystery_hiccup\"}],\"usage\":{\"prompt_tokens\":500,\"completion_tokens\":1,\"total_tokens\":501}}\n\n",
                    "data: [DONE]\n\n",
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let model_config = ModelConfig {
        name: "test".to_string(),
        model_id: "stub-model".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub-key".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    };
    let mut models = BTreeMap::new();
    models.insert("test".to_string(), model_config);
    let event_bus = crate::comms::EventBus::new();
    let mut shared = AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    );
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared);

    let working_dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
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
    let mut subscriber = event_bus.subscribe(session_id.clone());
    let mut agent = Agent::new(&shared, args).await;

    let result = agent.handle_streaming_with_retry().await;
    assert!(
        result.is_ok(),
        "turn must fail gracefully, not with an error: {result:?}"
    );

    // The poison: nothing may be persisted for the empty completion.
    assert!(
        !agent
            .message_buffer
            .messages()
            .iter()
            .any(|m| m.role == Role::Assistant),
        "empty completion must not persist an assistant message"
    );

    // ...but the turn must surface as Failed, not silently Completed.
    // `Stopped` 的发射点在 turn 收尾臂（2026-09-21 起：先 checkpoint +
    // turn_end hook，再发事件，期间状态 = WindingDown）——方法层驱动
    // 须显式走收尾臂；这里无 turn，走原因出口分支。
    assert_eq!(
        agent.context.current_state(),
        crate::agent::AgentState::WindingDown,
        "failed stream completion must wind down, not jump straight to Idle"
    );
    agent.finish_turn_wind_down().await;
    let mut failed_error = None;
    while let Ok(Some((_, envelope))) =
        tokio::time::timeout(Duration::from_secs(2), subscriber.recv()).await
    {
        if let crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
            state:
                crate::event::AgentStatus::Stopped {
                    reason: crate::event::StopReason::Failed { error },
                    ..
                },
        }) = &envelope.event
        {
            failed_error = Some(error.clone());
            break;
        }
    }
    let error = failed_error.expect("turn must end with a Failed lifecycle event");
    assert!(
        error.contains("inconsistent model stream completion"),
        "error: {error}"
    );
}

/// 来源标记全链路：带 `origin` 的 User 输入经 mailbox → `handle_input`
/// 打标 → turn 收尾的 `Stopped` 原样带回（cron 回执按 job 身份对账全靠
/// 这条链）；下一个无来源的输入不得继承（发射口 take 语义）。
#[tokio::test]
async fn stopped_event_carries_turn_origin() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let working_dir = tempfile::tempdir().unwrap();
    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        crate::provider::ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..Default::default()
        },
    );
    let event_bus = crate::comms::EventBus::new();
    let mut shared = AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    );
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared);

    let session_id = crate::types::SessionId::new();
    let mut sub = event_bus.subscribe(session_id.clone());
    let mailbox = Arc::new(crate::comms::Mailbox::new());
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
        parent_session_id: None,
        max_iterations: 1,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: None,
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 1024,
        mailbox: mailbox.clone(),
        input_bus: None,
        ext_tools: Vec::new(),
        project_instruction: None,
    };
    let agent = Agent::new(&shared, args).await;
    let loop_task = tokio::spawn(agent.start_loop());

    let origin = crate::types::InputOrigin::Cron {
        job_id: crate::types::CronJobId::from("cron_test_origin"),
    };
    mailbox
        .push(crate::agent::AgentInput::User {
            content: vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
            origin: Some(origin.clone()),
        })
        .await;

    // 第一个 Stopped 必须携带 origin（模型不可用，turn 以 Failed 收尾
    // 不影响本断言——origin 与终态原因无关）。
    let first = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some((_, envelope)) = sub.recv().await {
            if let crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                state: crate::event::AgentStatus::Stopped { origin, .. },
            }) = &envelope.event
            {
                return origin.clone();
            }
        }
        None
    })
    .await
    .expect("first Stopped within timeout");
    assert_eq!(
        first,
        Some(origin),
        "cron turn's Stopped must carry its origin"
    );

    // 第二个无来源输入的 Stopped 必须是 None（take：不继承上一个 turn）。
    mailbox
        .push(crate::agent::AgentInput::User {
            content: vec![crate::types::ContentBlock::Text {
                text: "again".to_string(),
            }],
            origin: None,
        })
        .await;
    let second = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some((_, envelope)) = sub.recv().await {
            if let crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                state: crate::event::AgentStatus::Stopped { origin, .. },
            }) = &envelope.event
            {
                return Some(origin.clone());
            }
        }
        None
    })
    .await
    .expect("second Stopped within timeout");
    assert_eq!(
        second,
        Some(None),
        "origin must not leak into the next turn"
    );

    loop_task.abort();
}

/// 外挂合并（`Agent::new` 收口）：有效进表、撞内建让位、blocklist 拦截、
/// 自声明 level 经 `Tool::level` 流露。
#[cfg(unix)]
#[tokio::test]
async fn ext_tools_merge_shadow_and_blocklist() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn write_ext_tool(data_dir: &std::path::Path, name: &str, desc: &str) {
        let dir = data_dir.join("tools").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("tool.json"),
            format!(r#"{{"desc":"{desc}","schema":{{"type":"object"}},"level":"safe"}}"#),
        )
        .unwrap();
        let run = dir.join("run");
        std::fs::write(&run, "#!/bin/sh\ntrue\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    let data_dir = tempfile::tempdir().unwrap();
    write_ext_tool(data_dir.path(), "probe_ok", "ext ok");
    write_ext_tool(data_dir.path(), "read", "ext read shadow");
    write_ext_tool(data_dir.path(), "probe_blocked", "ext blocked");
    let ext_tools = crate::tools::ext::scan(data_dir.path()).await;
    assert_eq!(ext_tools.len(), 3);

    let model_config = ModelConfig {
        name: "test".to_string(),
        model_id: "test-id".to_string(),
        ..ModelConfig::default()
    };
    let mut models = BTreeMap::new();
    models.insert("test".to_string(), model_config);
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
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
        tool_blocklist: vec!["probe_blocked".to_string()],
        max_tool_output_length: 1024,
        mailbox: Arc::new(crate::comms::Mailbox::new()),
        input_bus: None,
        ext_tools,
        project_instruction: None,
    };
    let agent = Agent::new(&shared, args).await;

    // 有效进表 + 自声明 level 流露（resolver 经 `Tool::level` 收口）。
    let ok = agent
        .tool_registry
        .get("probe_ok")
        .expect("probe_ok registered");
    assert_eq!(ok.desc(), "ext ok");
    assert_eq!(ok.level(), Some(crate::permission::Level::Safe));
    // 撞内建让位：read 仍是内建（desc 非外挂版、level 走内建名表 None）。
    let read = agent.tool_registry.get("read").expect("builtin read");
    assert_ne!(read.desc(), "ext read shadow");
    assert!(read.level().is_none());
    // blocklist 拦截。
    assert!(agent.tool_registry.get("probe_blocked").is_none());
}

/// 用户取消路径的 interruption marker 走事件总线（与 cancelled 工具结果同
/// 通道，有序落盘），不直写 store——直写是 daemon-shutdown 专用（直写与池
/// worker 并发写同一 jsonl 会交错出坏行，2026-09-11 e2e 实证双丢）。
#[tokio::test]
async fn interrupted_marker_user_cancel_stays_off_direct_store_write() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::{Role, SessionId, INTERRUPTED_META_KEY};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let store_dir = tempfile::tempdir().unwrap();
    let message_store: Arc<dyn crate::storage::MessageStore> =
        Arc::new(crate::storage::message::jsonl::JsonlMessageStore::new(
            store_dir.path().to_path_buf(),
            store_dir.path().to_path_buf(),
        ));
    let shared = Arc::new(AgentShared::new(
        Arc::new(BTreeMap::new()),
        "test".to_string(),
        None,
        None,
        None,
        Some(message_store),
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

    agent.mark_interrupted("cancelled", false).await;

    // Buffer 带上 marker（模型与 UI 可见）…
    let last = agent
        .message_buffer
        .messages()
        .last()
        .expect("marker in buffer")
        .clone();
    assert_eq!(last.role, Role::User);
    assert_eq!(
        last.metadata
            .as_ref()
            .and_then(|m| m.get(INTERRUPTED_META_KEY))
            .map(String::as_str),
        Some("true")
    );
    // …但 store 无直写：本测试无 conductor 消费总线，若 marker 走了直写
    // 这里会读到它。
    let persisted = shared
        .message_store
        .as_ref()
        .unwrap()
        .get(&agent.session_id.0)
        .await
        .unwrap();
    assert!(
        persisted.is_empty(),
        "user-cancel marker must not bypass the bus: {persisted:?}"
    );
}

/// 用户取消路径 marker 的正半（与 `interrupted_marker_user_cancel_stays_off_direct_store_write`
/// 配成闭环）：marker 以 `MessageAdded` 事件确实发上了总线——下游
/// persister（conductor + 池）在正常拓扑下据此落盘。
#[tokio::test]
async fn interrupted_marker_user_cancel_is_published_to_bus() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::{Role, SessionId, INTERRUPTED_META_KEY};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let bus = crate::comms::EventBus::new();
    let shared = Arc::new(
        AgentShared::new(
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
        )
        .with_event_bus(bus.clone()),
    );

    let working_dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new().to_string();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.clone(),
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
    let mut sub = bus.subscribe(SessionId::from(session_id));

    agent.mark_interrupted("cancelled", false).await;

    // 总线 forwarder 异步投递：轮询直到拿到 marker 的 MessageAdded。
    let seen = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let (_, envelope) = sub.recv().await.expect("bus closed");
            if let crate::event::Event::Internal(crate::event::InternalEvent::MessageAdded {
                message,
            }) = envelope.event
            {
                let flagged = message
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get(INTERRUPTED_META_KEY))
                    .map(String::as_str)
                    == Some("true");
                if message.role == Role::User && flagged {
                    return true;
                }
            }
        }
    })
    .await;
    assert!(
        seen.is_ok(),
        "user-cancel marker must be published as MessageAdded on the bus"
    );
}

// ── turn_start / turn_end hook 接线（2026-09-21）────────────────────
//
// 不变量：每次 turn_start 恰好配一次 turn_end，stop_reason 区分出路。
// 这里在方法层驱动（start_turn_if_needed / complete_turn_if_needed /
// process_rewind），hook 脚本统一为捕获器：stdin 追加落 state 目录。

#[cfg(unix)]
struct TurnHookHarness {
    agent: crate::agent::Agent,
    msg_id: crate::types::MessageId,
    data: std::path::PathBuf,
    work: std::path::PathBuf,
    event_bus: std::sync::Arc<crate::comms::EventBus>,
    _data_dir: tempfile::TempDir,
    _working_dir: tempfile::TempDir,
}

#[cfg(unix)]
async fn build_turn_hook_agent(session_id: &str) -> TurnHookHarness {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    let data_dir = tempfile::tempdir().unwrap();
    let working_dir = tempfile::tempdir().unwrap();
    for point in ["turn_start", "turn_end"] {
        let dir = data_dir.path().join("hooks").join(point);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("00-cap");
        std::fs::write(
            &script,
            "#!/bin/sh\n{ cat; echo; } >> \"$YOMI_STATE_DIR/stdin.jsonl\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        crate::provider::ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..Default::default()
        },
    );
    let mut shared = AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    );
    let event_bus = crate::comms::EventBus::new();
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared);
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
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
    let msg = crate::types::Message::user("hello turn hooks");
    let msg_id = msg.id.clone();
    agent.push_user_message(msg);
    TurnHookHarness {
        agent,
        msg_id,
        data: data_dir.path().to_path_buf(),
        work: working_dir.path().to_path_buf(),
        event_bus,
        _data_dir: data_dir,
        _working_dir: working_dir,
    }
}

#[cfg(unix)]
fn hook_payloads(data: &std::path::Path, point: &str) -> Vec<serde_json::Value> {
    let path = data
        .join("state/hooks")
        .join(point)
        .join("00-cap/stdin.jsonl");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn turn_start_fires_with_full_payload() {
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    assert!(h.agent.current_turn.is_some());

    let payloads = hook_payloads(&h.data, "turn_start");
    assert_eq!(payloads.len(), 1);
    let p = &payloads[0];
    assert_eq!(p["session_id"], "sess_th");
    assert_eq!(p["cwd"], h.work.to_string_lossy().as_ref());
    assert_eq!(p["hook_event_name"], "turn_start");
    assert_eq!(p["user_msg_id"], h.msg_id.as_str());
    assert_eq!(p["is_steer"], false);
    assert_eq!(p["input_preview"], "hello turn hooks");
    assert!(hook_payloads(&h.data, "turn_end").is_empty());
}

/// turn_end 全停止原因矩阵：completed / failed / cancelled / max_iterations /
/// tool_loop / unknown。场景共享同一套 harness 骨架（搭 agent → 记停止
/// 原因 → WindingDown → finish_turn_wind_down → 断言 payload），同一 fn
/// 内顺序跑、各自独立断言；不同机制的（rewind / 每轮恰一次 / mid-turn
/// steer）留在各自 case。
#[cfg(unix)]
#[tokio::test]
async fn turn_end_stop_reason_matrix() {
    // completed：恰好一次、checkpoint 已建。
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    h.agent
        .note_stopped_completed(Some(crate::types::FinishReason::Stop));
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;

    assert!(h.agent.current_turn.is_none());
    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    let p = &payloads[0];
    assert_eq!(p["hook_event_name"], "turn_end");
    assert_eq!(p["stop_reason"], "completed");
    assert_eq!(p["user_msg_id"], h.msg_id.as_str());
    assert!(p.get("error").is_none());
    assert!(p["duration_ms"].as_u64().is_some());
    assert!(p["iterations"].as_u64().is_some());
    let cps = h
        .agent
        .checkpoint_store
        .get_session_checkpoints(&h.agent.session_id)
        .await
        .unwrap();
    assert_eq!(cps.len(), 1);
    assert_eq!(cps[0].message_id, h.msg_id.as_str());

    // failed：fail_agent 路径，Stopped(Failed) 事件 + 原因留槽。
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    let _ = h
        .agent
        .fail_agent("ctx", crate::agent::AgentError::Other("boom".to_string()))
        .await;
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;
    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["stop_reason"], "failed");
    assert_eq!(payloads[0]["error"], "ctx: boom");

    // cancelled
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    h.agent.note_operation_cancelled("streaming");
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;
    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["stop_reason"], "cancelled");

    // max_iterations：算 turn 结束，checkpoint 必须建（2026-09-21 修洞前
    // 此路径 continue 跳过收尾，checkpoint 与 turn_end 都缺）。
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    h.agent
        .note_stopped(crate::event::StopReason::MaxIterations { reached: 3 });
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;
    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["stop_reason"], "max_iterations");
    let cps = h
        .agent
        .checkpoint_store
        .get_session_checkpoints(&h.agent.session_id)
        .await
        .unwrap();
    assert_eq!(cps.len(), 1, "max_iterations must close the checkpoint too");

    // tool_loop：循环哨兵熔断同样算 turn 结束，payload 可辨识。
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    h.agent.note_stopped(crate::event::StopReason::ToolLoop {
        tool: "probe".to_string(),
        count: 3,
    });
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;
    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["stop_reason"], "tool_loop");

    // unknown：不留任何原因直接结束——正常路径不会这样，兜底必须顶住
    // 且恰好一次。
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;
    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["stop_reason"], "unknown");
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_fires_turn_end_rewound() {
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    h.agent
        .process_rewind(h.msg_id.clone(), crate::checkpoint::RewindTarget::Both, tx)
        .await
        .unwrap();
    rx.recv().await.unwrap().unwrap();

    assert!(h.agent.current_turn.is_none());
    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["stop_reason"], "rewound");
    assert_eq!(payloads[0]["user_msg_id"], h.msg_id.as_str());
}

#[cfg(unix)]
#[tokio::test]
async fn turn_hooks_exactly_once_per_turn_including_restart() {
    let mut h = build_turn_hook_agent("sess_th").await;
    for _ in 0..2 {
        h.agent.start_turn_if_needed().await;
        h.agent.note_stopped_completed(None);
        h.agent
            .context
            .transition_to(crate::agent::AgentState::WindingDown);
        h.agent.finish_turn_wind_down().await;
        // /continue 语义：回到 Streaming，同一锚消息再次开 turn。
        h.agent
            .context
            .transition_to(crate::agent::AgentState::Streaming);
    }
    let starts = hook_payloads(&h.data, "turn_start");
    let ends = hook_payloads(&h.data, "turn_end");
    assert_eq!(starts.len(), 2);
    assert_eq!(ends.len(), 2);
    // 同一锚消息可重复开 turn（文档化语义，hook 须容忍）。
    assert_eq!(starts[0]["user_msg_id"], starts[1]["user_msg_id"]);
    assert_eq!(ends[0]["stop_reason"], "completed");
    assert_eq!(ends[1]["stop_reason"], "completed");
}

#[cfg(unix)]
#[tokio::test]
async fn mid_turn_steer_stays_in_turn_next_turn_anchors_to_it() {
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    // mid-turn steer 插队：turn 已存在，不新开 turn、不触发 hook。
    h.agent
        .inject_user_message(
            vec![crate::types::ContentBlock::Text {
                text: "steer note".to_string(),
            }],
            true,
        )
        .await
        .unwrap();
    h.agent.start_turn_if_needed().await;
    assert_eq!(hook_payloads(&h.data, "turn_start").len(), 1);

    h.agent.note_stopped_completed(None);
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;
    // 下一 turn 锚定 buffer 里最近一条 user 消息 = 那条 steer。
    h.agent
        .context
        .transition_to(crate::agent::AgentState::Streaming);
    h.agent.start_turn_if_needed().await;

    let starts = hook_payloads(&h.data, "turn_start");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["is_steer"], false);
    assert_eq!(starts[1]["is_steer"], true);
    assert_ne!(starts[0]["user_msg_id"], starts[1]["user_msg_id"]);
}

/// mid-turn steer 由注入点打 turn-internal 标记（循环哨兵扫描对它
/// 透明，与 `max_iterations` 的 turn 口径对齐）；turn 未开始时注入
/// 的 steer 无标记，保持哨兵的 turn 硬边界。
#[cfg(unix)]
#[tokio::test]
async fn mid_turn_steer_is_marked_turn_internal() {
    use crate::types::{IS_STEER_META_KEY, TURN_INTERNAL_META_KEY};

    let get = |msg: &crate::types::Message, key: &str| {
        msg.metadata
            .as_ref()
            .and_then(|md| md.get(key))
            .is_some_and(|v| v == "true")
    };

    // mid-turn（current_turn 存在）：双标记。
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    h.agent
        .inject_user_message(
            vec![crate::types::ContentBlock::Text {
                text: "mid-turn steer".to_string(),
            }],
            true,
        )
        .await
        .unwrap();
    let steer = h.agent.message_buffer.messages().last().unwrap().clone();
    assert!(get(&steer, IS_STEER_META_KEY));
    assert!(get(&steer, TURN_INTERNAL_META_KEY));

    // turn 未开始（current_turn 为空，如 Idle 臂拉起新 turn）：
    // 只有 steer 标记，保持边界。
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent
        .inject_user_message(
            vec![crate::types::ContentBlock::Text {
                text: "turn-start steer".to_string(),
            }],
            true,
        )
        .await
        .unwrap();
    let steer = h.agent.message_buffer.messages().last().unwrap().clone();
    assert!(get(&steer, IS_STEER_META_KEY));
    assert!(!get(&steer, TURN_INTERNAL_META_KEY));
}

#[cfg(unix)]
#[tokio::test]
async fn no_turn_end_without_turn_and_stale_reason_cleared() {
    let mut h = build_turn_hook_agent("sess_th").await;
    // 无 turn 时残留原因（如 Idle 臂错误恢复）不得错配、不得触发 hook
    // （防御网路径：Idle 直转，complete_turn_if_needed 入关收尾）。
    h.agent.last_stop_reason = Some(crate::event::StopReason::Failed {
        error: "stale".to_string(),
    });
    h.agent.complete_turn_if_needed().await;
    assert!(h.agent.last_stop_reason.is_none());
    assert!(hook_payloads(&h.data, "turn_end").is_empty());
}

/// 核心不变量的回归钉：`Stopped` 必须晚于 `turn_end` hook 链跑完
/// （2026-09-21 评审 S2：重排发射顺序曾 1691 测试照绿）。慢 hook
/// 在脚本收尾才写标记——若 Stopped 先于链到达，标记此刻必不存在。
#[cfg(unix)]
#[tokio::test]
async fn stopped_is_emitted_only_after_turn_end_hook_chain() {
    let mut h = build_turn_hook_agent("sess_th").await;
    // 慢 hook：1s 后写完成标记（同时照常捕获 payload）。
    let script = h.data.join("hooks/turn_end/00-cap");
    std::fs::write(
        &script,
        "#!/bin/sh\n{ cat; echo; } >> \"$YOMI_STATE_DIR/stdin.jsonl\"\nsleep 1\ntouch \"$YOMI_STATE_DIR/chain-done\"\nexit 0\n",
    )
    .unwrap();

    let mut sub = h
        .event_bus
        .subscribe(crate::types::SessionId::from("sess_th".to_string()));
    h.agent.start_turn_if_needed().await;
    h.agent.note_stopped_completed(None);
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);

    let marker = h.data.join("state/hooks/turn_end/00-cap/chain-done");
    let wind_down = tokio::spawn(async move {
        // finish 在后台跑，测试侧同时观察事件到达时刻。
        // 注意：h.agent 被 move，后续断言只用 marker/事件。
        let mut agent = h.agent;
        agent.finish_turn_wind_down().await;
    });
    let mut stopped_seen = false;
    while let Ok(Some((_, envelope))) =
        tokio::time::timeout(std::time::Duration::from_secs(10), sub.recv()).await
    {
        if let crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
            state: crate::event::AgentStatus::Stopped { .. },
        }) = &envelope.event
        {
            stopped_seen = true;
            assert!(
                marker.exists(),
                "Stopped must not be emitted before the turn_end hook chain finished"
            );
            break;
        }
    }
    assert!(stopped_seen, "Stopped event must be emitted");
    wind_down.await.unwrap();
}

/// 取消归因先记为准（2026-09-21 评审 S1/m4）：同一 turn 的后续 note
/// （多半是同一收尾的回声）不得覆盖首个终局信号。
#[cfg(unix)]
#[tokio::test]
async fn stop_reason_first_note_wins() {
    let mut h = build_turn_hook_agent("sess_th").await;
    h.agent.start_turn_if_needed().await;
    h.agent.note_operation_cancelled("streaming");
    // 回声：压缩取消路径的 fail_agent 再记 Failed。
    h.agent.note_stopped(crate::event::StopReason::Failed {
        error: "echo".to_string(),
    });
    h.agent
        .context
        .transition_to(crate::agent::AgentState::WindingDown);
    h.agent.finish_turn_wind_down().await;

    let payloads = hook_payloads(&h.data, "turn_end");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["stop_reason"], "cancelled");
}

/// loop 级钉子（无 provider 可达的路径）：`max_iterations` 走 `WindingDown`
/// 臂——`StateChanged(WindingDown)` 必须先于 `Stopped(MaxIterations)`
/// 对外可见（收尾窗口的 running 可见性），且未开 turn 不触发 hook。
#[cfg(unix)]
#[tokio::test]
async fn loop_max_iterations_winds_down_visibly_without_turn_hooks() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    let data_dir = tempfile::tempdir().unwrap();
    let working_dir = tempfile::tempdir().unwrap();
    for point in ["turn_start", "turn_end"] {
        let dir = data_dir.path().join("hooks").join(point);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("00-cap");
        std::fs::write(
            &script,
            "#!/bin/sh\ntouch \"$YOMI_STATE_DIR/fired\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        crate::provider::ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..Default::default()
        },
    );
    let mut shared = AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    );
    let event_bus = crate::comms::EventBus::new();
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared);

    let session_id = crate::types::SessionId::new();
    let mut sub = event_bus.subscribe(session_id.clone());
    let mailbox = Arc::new(crate::comms::Mailbox::new());
    let cancel = CancelToken::default();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
        parent_session_id: None,
        max_iterations: 1,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: Some(cancel.clone()),
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 1024,
        mailbox: mailbox.clone(),
        input_bus: None,
        ext_tools: Vec::new(),
        project_instruction: None,
    };
    let agent = Agent::new(&shared, args).await;
    let loop_task = tokio::spawn(agent.start_loop());
    mailbox
        .push(crate::agent::AgentInput::User {
            content: vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
            origin: None,
        })
        .await;

    // 收集事件序：WindingDown 必须先于 Stopped(MaxIterations)。
    let mut winding_down_seen = false;
    let mut stopped_seen = false;
    let collect = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some((_, envelope)) = sub.recv().await {
            match &envelope.event {
                crate::event::Event::Agent(crate::event::AgentEvent::StateChanged {
                    state: crate::agent::AgentState::WindingDown,
                }) => {
                    winding_down_seen = true;
                    assert!(
                        !stopped_seen,
                        "WindingDown must become visible before Stopped"
                    );
                }
                crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                    state:
                        crate::event::AgentStatus::Stopped {
                            reason: crate::event::StopReason::MaxIterations { .. },
                            ..
                        },
                }) => {
                    stopped_seen = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(
        collect.is_ok(),
        "timed out waiting for Stopped(MaxIterations)"
    );
    assert!(winding_down_seen, "WindingDown state must be published");
    assert!(stopped_seen);

    // turn 未开启 → 两个 hook 都不得触发。
    assert!(!data_dir
        .path()
        .join("state/hooks/turn_start/00-cap/fired")
        .exists());
    assert!(!data_dir
        .path()
        .join("state/hooks/turn_end/00-cap/fired")
        .exists());

    // 收尾：取消让 Idle 臂退出循环。
    cancel.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), loop_task)
        .await
        .expect("agent loop must exit after cancel");
}

/// 重试墙钟预算：`YOMI_STREAM_RETRY_BUDGET_SECS=1`，stub endpoint 每次
/// 延迟 1.5s 才报 429（可重试错误）——首次失败到达时预算已耗尽，
/// 必须以「预算耗尽」错误失败而不是继续重试（重试次数上限保持默认
/// 20，确保终止来自预算而非次数）。
#[tokio::test]
#[allow(clippy::await_holding_lock)] // 环境变量互斥锁需要跨 await 持有
async fn retry_budget_exhaustion_fails_the_turn() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 串行化：env 是进程级的（与 Retry-After 测试互斥）。
    let _env = STREAM_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("YOMI_STREAM_RETRY_BUDGET_SECS", "1");

    // Stub model endpoint：读完整请求后睡 1.5s 再回 429（可重试）。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let body = r#"{"error":{"message":"rate limited","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#;
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let model_config = ModelConfig {
        name: "test".to_string(),
        model_id: "stub-model".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub-key".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    };
    let mut models = BTreeMap::new();
    models.insert("test".to_string(), model_config);
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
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

    let result = tokio::time::timeout(Duration::from_secs(10), agent.handle_streaming_with_retry())
        .await
        .expect("budget-exhausted run must settle promptly");
    std::env::remove_var("YOMI_STREAM_RETRY_BUDGET_SECS");
    assert!(result.is_err(), "budget exhausted — the run must fail");

    let stop_reason = format!("{:?}", agent.last_stop_reason);
    assert!(
        stop_reason.contains("retry budget exhausted"),
        "failure must name the budget, got: {stop_reason}"
    );
}

/// `pre_compact` 在阈值判定通过、进入 `Compacting` 后同步触发，携带
/// provider 视角的 `estimated_tokens` 与 `threshold`；hook 非零退出
/// fail-open，不阻断后续压缩与历史改写。
#[cfg(unix)]
#[tokio::test]
async fn pre_compact_hook_fires_before_auto_compaction() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::compactor::Compactor;
    use crate::provider::{ModelConfig, ModelStream, Provider, ProviderError};
    use crate::types::{Message, SessionId, ToolDefinition};
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    #[derive(Debug)]
    struct SummaryProvider {
        hook_output: std::path::PathBuf,
    }

    #[async_trait]
    impl Provider for SummaryProvider {
        async fn stream(
            &self,
            _messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            _config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            assert!(
                self.hook_output.exists(),
                "pre_compact must fire before summary generation rewrites history"
            );
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(crate::provider::ModelStreamItem::Chunk(
                    crate::event::ContentChunk::Text("Summary: compacted".to_string()),
                )),
                Ok(crate::provider::ModelStreamItem::ResponseMeta {
                    response_id: Some("r1".to_string()),
                    finish_reason: Some(FinishReason::Stop),
                }),
                Ok(crate::provider::ModelStreamItem::Complete),
            ])))
        }

        fn name(&self) -> &str {
            "summary-stub"
        }
    }

    let data_dir = tempfile::tempdir().unwrap();
    let hook_dir = data_dir.path().join("hooks").join("pre_compact");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let hook = hook_dir.join("10-record");
    {
        let mut f = std::fs::File::create(&hook).unwrap();
        writeln!(
            f,
            "#!/bin/sh\ncat > \"$YOMI_DATA_DIR/pre_compact.json\"\nexit 3\n"
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let shared = Arc::new(AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(BTreeMap::new()), "test"),
        None,
        Some(Compactor::new(0.5, 0, 5)),
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: vec![Arc::new(Message::user("x".repeat(60_000)))],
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
    let model_config = ModelConfig {
        context_window: 30_000,
        ..Default::default()
    };
    let provider: Arc<dyn Provider> = Arc::new(SummaryProvider {
        hook_output: data_dir.path().join("pre_compact.json"),
    });

    let compacted = agent
        .maybe_compact_messages(&provider, &model_config)
        .await
        .unwrap();
    assert!(compacted, "failing pre_compact hook must fail open");

    let raw = tokio::fs::read_to_string(data_dir.path().join("pre_compact.json"))
        .await
        .expect("pre_compact hook ran");
    let payload: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(payload["hook_event_name"], "pre_compact");
    assert_eq!(payload["trigger"], "auto");
    assert_eq!(
        payload["threshold"].as_u64().unwrap(),
        u64::from(Compactor::new(0.5, 0, 5).threshold(&model_config))
    );
    assert!(
        payload["estimated_tokens"].as_u64().unwrap() >= payload["threshold"].as_u64().unwrap()
    );
    assert!(agent
        .message_buffer
        .messages()
        .iter()
        .any(|m| m.text_content().contains("Summary: compacted")));
}

/// 未达阈值不触发 `pre_compact`；空会话跳过；手动 `/compact` 经真实入口
/// `AgentInput::Compact` 即使未达阈值也带 `trigger="manual"` 触发；钩子在途
/// 时可被取消立即中断。
#[cfg(unix)]
#[tokio::test]
async fn pre_compact_manual_payload_threshold_gate_and_cancel() {
    use crate::agent::{Agent, AgentInput, AgentShared, AgentSpawnArgs};
    use crate::compactor::Compactor;
    use crate::provider::{ModelConfig, ModelStream, Provider, ProviderError};
    use crate::types::{Message, SessionId, ToolDefinition};
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug)]
    struct UnusedProvider;

    #[async_trait]
    impl Provider for UnusedProvider {
        async fn stream(
            &self,
            _messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            _config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            unreachable!("below-threshold auto compact must not call provider")
        }

        fn name(&self) -> &str {
            "unused"
        }
    }

    // Stub OpenAI endpoint answering manual `/compact` with one summary block.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let body = concat!(
                    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"<summary>manual summary</summary>\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            model_id: "stub-model".to_string(),
            endpoint: format!("http://{addr}"),
            api_key: "stub-key".to_string(),
            context_window: 30_000,
            ..Default::default()
        },
    );
    let compactor = Compactor::new(0.5, 0, 5);
    let data_dir = tempfile::tempdir().unwrap();
    let hook_dir = data_dir.path().join("hooks").join("pre_compact");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let hook = hook_dir.join("10-record");
    {
        let mut f = std::fs::File::create(&hook).unwrap();
        writeln!(f, "#!/bin/sh\ncat > \"$YOMI_DATA_DIR/pre_manual.json\"\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let shared = Arc::new(AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        Some(compactor.clone()),
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let spawn_args = |history| AgentSpawnArgs {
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
    let mut agent = Agent::new(&shared, spawn_args(vec![Arc::new(Message::user("short"))])).await;
    let model_config = ModelConfig {
        context_window: 30_000,
        ..Default::default()
    };
    let provider: Arc<dyn Provider> = Arc::new(UnusedProvider);

    assert!(!agent
        .maybe_compact_messages(&provider, &model_config)
        .await
        .unwrap());
    assert!(!data_dir.path().join("pre_manual.json").exists());

    // Empty session (system prompt only) skips `pre_compact`.
    let empty_agent = Agent::new(
        &shared,
        spawn_args(vec![Arc::new(Message::system("system prompt"))]),
    )
    .await;
    empty_agent
        .run_pre_compact_hook(
            crate::hook::CompactTrigger::Manual,
            &compactor,
            &[],
            &model_config,
        )
        .await;
    assert!(
        !data_dir.path().join("pre_manual.json").exists(),
        "empty session must not fire pre_compact"
    );

    // In-flight hook honours cancellation.
    let slow_hook = hook_dir.join("20-slow");
    {
        let mut f = std::fs::File::create(&slow_hook).unwrap();
        writeln!(f, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&slow_hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cancel = agent.cancel_token.clone();
    let watcher = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let t0 = Instant::now();
    let _ = agent.handle_input(AgentInput::Compact).await;
    watcher.await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));

    // Manual `/compact` through the real input entry fires with trigger="manual".
    agent.cancel_token.force_reset();
    std::fs::remove_file(hook_dir.join("20-slow")).unwrap();
    agent.handle_input(AgentInput::Compact).await.unwrap();
    let raw = tokio::fs::read_to_string(data_dir.path().join("pre_manual.json"))
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(payload["trigger"], "manual");
    assert!(payload["estimated_tokens"].as_u64().unwrap() < 4_400);
}

/// 活跃 turn 中 `pre_compact` 在途取消（用户 `/stop` 与 daemon shutdown）：
/// 必须直接返回 `AgentError::Cancelled` 交给 `handle_cancel` 单点收尾——
/// 不发摘要/主循环请求、不提前消费 shutdown 归因、只写一条中断标记。
#[cfg(unix)]
#[tokio::test]
async fn pre_compact_cancel_during_auto_compaction_unwinds_once() {
    use crate::agent::{Agent, AgentError, AgentShared, AgentSpawnArgs, AgentState};
    use crate::compactor::Compactor;
    use crate::event::StopReason;
    use crate::provider::ModelConfig;
    use crate::types::{Message, Role, SessionId};
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    for shutdown in [false, true] {
        let http_calls = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::clone(&http_calls);
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                accepted.fetch_add(1, Ordering::SeqCst);
            }
        });

        let data_dir = tempfile::tempdir().unwrap();
        let hook_dir = data_dir.path().join("hooks/pre_compact");
        std::fs::create_dir_all(&hook_dir).unwrap();
        let hook = hook_dir.join("10-slow");
        {
            let mut f = std::fs::File::create(&hook).unwrap();
            writeln!(f, "#!/bin/sh\ntouch \"$YOMI_DATA_DIR/started\"\nsleep 5\n").unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let model_config = ModelConfig {
            name: "test".to_string(),
            model_id: "stub".to_string(),
            endpoint: format!("http://{addr}"),
            api_key: "stub".to_string(),
            context_window: 30_000,
            ..Default::default()
        };
        let mut models = BTreeMap::new();
        models.insert("test".to_string(), model_config);
        let shared = Arc::new(AgentShared::with_data_dir(
            crate::config::test_store(Arc::new(models), "test"),
            None,
            Some(Compactor::new(0.5, 0, 5)),
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            data_dir.path().to_path_buf(),
        ));
        let working_dir = tempfile::tempdir().unwrap();
        let args = AgentSpawnArgs {
            defer_tools: Vec::new(),
            base_prompt: "test".to_string(),
            skills: Vec::new(),
            history: vec![Arc::new(Message::user("x".repeat(60_000)))],
            session_id: SessionId::new().to_string(),
            parent_session_id: None,
            max_iterations: 5,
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
        agent.start_turn_if_needed().await;
        agent.context.transition_to(AgentState::Streaming);

        let cancel = agent.cancel_token.clone();
        let started = data_dir.path().join("started");
        let watcher = tokio::spawn(async move {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if shutdown {
                cancel.cancel_for_shutdown();
            } else {
                cancel.cancel();
            }
        });

        let result = agent.handle_streaming().await;
        watcher.await.unwrap();
        assert!(
            matches!(result, Err(AgentError::Cancelled(_))),
            "shutdown={shutdown}: expected Cancelled, got {result:?}"
        );
        assert_eq!(
            http_calls.load(Ordering::SeqCst),
            0,
            "shutdown={shutdown}: cancelled pre_compact must not send any provider request"
        );
        assert!(
            agent.last_stop_reason.is_none(),
            "shutdown={shutdown}: stop reason must be recorded by handle_cancel, not early"
        );

        agent.handle_cancel("compaction").await.unwrap();
        let expected_reason = if shutdown {
            StopReason::Shutdown
        } else {
            StopReason::Cancelled {
                operation: Some("compaction".to_string()),
            }
        };
        assert_eq!(agent.last_stop_reason, Some(expected_reason));
        let markers: Vec<String> = agent
            .message_buffer
            .messages()
            .iter()
            .filter(|m| m.role == Role::User && m.text_content().starts_with("[interrupted:"))
            .map(|m| m.text_content())
            .collect();
        let expected_marker = if shutdown {
            "[interrupted: daemon shutdown]"
        } else {
            "[interrupted: cancelled]"
        };
        assert_eq!(markers, vec![expected_marker], "shutdown={shutdown}");
    }
}

/// 上下文溢出恢复期间 `pre_compact` 被 `/stop` 取消：返回 `Cancelled` 而非
/// `fail_agent` 的不可恢复错误，不记 `StopReason::Failed`。
#[cfg(unix)]
#[tokio::test]
async fn pre_compact_cancel_during_overflow_recovery_is_not_failed() {
    use crate::agent::{Agent, AgentError, AgentShared, AgentSpawnArgs, AgentState};
    use crate::compactor::Compactor;
    use crate::event::StopReason;
    use crate::provider::ModelConfig;
    use crate::types::{Message, SessionId};
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Stub OpenAI endpoint rejecting the first request with context_length_exceeded.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let body = r#"{"error":{"code":"context_length_exceeded","message":"prompt is too long"}}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let data_dir = tempfile::tempdir().unwrap();
    let hook_dir = data_dir.path().join("hooks/pre_compact");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let hook = hook_dir.join("10-slow");
    {
        let mut f = std::fs::File::create(&hook).unwrap();
        writeln!(f, "#!/bin/sh\ntouch \"$YOMI_DATA_DIR/started\"\nsleep 5\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            model_id: "stub-model".to_string(),
            endpoint: format!("http://{addr}"),
            api_key: "stub-key".to_string(),
            context_window: 100_000,
            ..Default::default()
        },
    );
    let shared = Arc::new(AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        Some(Compactor::new(0.9, 0, 5)),
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: vec![Arc::new(Message::user("short request"))],
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 5,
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
    agent.start_turn_if_needed().await;
    agent.context.transition_to(AgentState::Streaming);

    let cancel = agent.cancel_token.clone();
    let started = data_dir.path().join("started");
    let watcher = tokio::spawn(async move {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    });

    let result = agent.handle_streaming_with_retry().await;
    watcher.await.unwrap();
    assert!(
        matches!(result, Err(AgentError::Cancelled(_))),
        "user cancel during overflow recovery must be Cancelled, got {result:?}"
    );
    assert!(
        !matches!(agent.last_stop_reason, Some(StopReason::Failed { .. })),
        "user cancel must not be recorded as failure: {:?}",
        agent.last_stop_reason
    );
}

/// 已结案任务的信封即使漏过 mailbox 撤回、被 agent 取走，也必须在
/// `turn_started` 返回 `Closed` 时直接丢弃：不注入上下文、不调用模型。
#[tokio::test]
async fn closed_task_input_is_dropped_without_starting_turn() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::tasks::{TurnStart, TurnTracker};
    use crate::types::{InputOrigin, SessionId, TaskId};
    use std::sync::Arc;

    struct ClosedTracker;
    #[async_trait::async_trait]
    impl TurnTracker for ClosedTracker {
        async fn turn_started(&self, _: &TaskId, _: &SessionId) -> TurnStart {
            TurnStart::Closed
        }
    }

    let data_dir = tempfile::tempdir().unwrap();
    let working_dir = tempfile::tempdir().unwrap();
    let mut models = std::collections::BTreeMap::new();
    models.insert(
        "test".to_string(),
        crate::provider::ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..Default::default()
        },
    );
    let shared = AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    );
    let shared = Arc::new(shared.with_turn_tracker(Arc::new(ClosedTracker)));
    let mailbox = Arc::new(crate::comms::Mailbox::new());
    let cancel = CancelToken::default();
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
        cancel_token: Some(cancel.clone()),
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 1024,
        mailbox: mailbox.clone(),
        input_bus: None,
        ext_tools: Vec::new(),
        project_instruction: None,
    };
    let agent = Agent::new(&shared, args).await;
    let origin_rx = agent.turn_origin_watch();
    let loop_task = tokio::spawn(agent.start_loop());

    mailbox
        .push(crate::agent::AgentInput::User {
            content: vec![crate::types::ContentBlock::Text {
                text: "已结案任务的迟到信封".to_string(),
            }],
            origin: Some(InputOrigin::Task {
                task_id: TaskId(9),
                turn_seq: None,
            }),
        })
        .await;

    tokio::time::timeout(Duration::from_secs(2), async {
        while !mailbox.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("agent should dequeue the envelope");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !loop_task.is_finished(),
        "丢弃已结案输入后 agent 应回到空闲等待，而不是因调模型失败退出"
    );
    assert!(origin_rx.borrow().is_none(), "已结案输入不得残留轮次来源");

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), loop_task)
        .await
        .expect("cancelled loop exits")
        .unwrap()
        .unwrap();
}

/// `turn_started` 落库被阻塞期间，`turn_origin` 必须已经同步认领：
/// 此时到达的定向取消能认出在跑轮次并中止本轮，收尾带回正确来源。
#[tokio::test]
async fn cancel_while_turn_started_blocked_targets_claimed_origin() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::event::{AgentEvent, AgentStatus, Event};
    use crate::tasks::{TurnStart, TurnTracker};
    use crate::types::{InputOrigin, SessionId, TaskId};
    use std::sync::Arc;
    use tokio::sync::Notify;

    struct BlockingTracker {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl TurnTracker for BlockingTracker {
        async fn turn_started(&self, _: &TaskId, _: &SessionId) -> TurnStart {
            self.entered.notify_one();
            self.release.notified().await;
            TurnStart::Started(Some(1))
        }
    }

    let data_dir = tempfile::tempdir().unwrap();
    let working_dir = tempfile::tempdir().unwrap();
    let mut models = std::collections::BTreeMap::new();
    models.insert(
        "test".to_string(),
        crate::provider::ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..Default::default()
        },
    );
    let mut shared = AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    );
    let event_bus = crate::comms::EventBus::new();
    shared.event_bus = Some(event_bus.clone());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let shared = Arc::new(shared.with_turn_tracker(Arc::new(BlockingTracker {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    })));

    let session_id = SessionId::new();
    let mut sub = event_bus.subscribe(session_id.clone());
    let mailbox = Arc::new(crate::comms::Mailbox::new());
    let cancel = CancelToken::default();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
        parent_session_id: None,
        max_iterations: 1,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: Some(cancel.clone()),
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 1024,
        mailbox: mailbox.clone(),
        input_bus: None,
        ext_tools: Vec::new(),
        project_instruction: None,
    };
    let agent = Agent::new(&shared, args).await;
    let origin_rx = agent.turn_origin_watch();
    let loop_task = tokio::spawn(agent.start_loop());

    mailbox
        .push(crate::agent::AgentInput::User {
            content: vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
            origin: Some(InputOrigin::Task {
                task_id: TaskId(7),
                turn_seq: None,
            }),
        })
        .await;

    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("turn_started entered");
    assert!(
        matches!(
            origin_rx.borrow().as_ref(),
            Some(turn) if matches!(
                turn.origin,
                InputOrigin::Task {
                    task_id: TaskId(7),
                    ..
                }
            )
        ),
        "turn_started 尚未落库时就必须已认领 origin，否则 CancelTask 会漏停在跑轮次"
    );

    // 模拟 Conductor 看到 running_this == true 后取消 agent，再放行落库。
    cancel.cancel();
    release.notify_one();

    let stopped = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let Some((_, envelope)) = sub.recv().await else {
                panic!("event bus closed before Stopped");
            };
            if let Event::Agent(AgentEvent::Lifecycle {
                state: AgentStatus::Stopped { origin, .. },
            }) = envelope.event
            {
                break origin;
            }
        }
    })
    .await
    .expect("Stopped emitted promptly");
    assert!(matches!(
        stopped,
        Some(InputOrigin::Task {
            task_id: TaskId(7),
            turn_seq: Some(1)
        })
    ));
    tokio::time::timeout(Duration::from_secs(2), loop_task)
        .await
        .expect("cancelled agent exits")
        .unwrap()
        .unwrap();
    assert!(origin_rx.borrow().is_none(), "Stopped 后清空活跃轮次");
}

#[tokio::test]
async fn active_turn_claimed_at_survives_seq_writeback_and_resets_for_next_turn() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::types::{InputOrigin, SessionId, TaskId};
    use std::sync::Arc;

    let data_dir = tempfile::tempdir().unwrap();
    let working_dir = tempfile::tempdir().unwrap();
    let mut models = std::collections::BTreeMap::new();
    models.insert(
        "test".to_string(),
        crate::provider::ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..Default::default()
        },
    );
    let shared = Arc::new(AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    ));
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
    let origin_rx = agent.turn_origin_watch();

    agent.set_turn_origin(Some(InputOrigin::Task {
        task_id: TaskId(7),
        turn_seq: None,
    }));
    let first = origin_rx.borrow().as_ref().expect("claimed").claimed_at;
    std::thread::sleep(Duration::from_millis(10));

    // 同一轮落库后回写 turn_seq：保留原开轮时间。
    agent.set_turn_origin(Some(InputOrigin::Task {
        task_id: TaskId(7),
        turn_seq: Some(1),
    }));
    assert_eq!(
        origin_rx.borrow().as_ref().map(|turn| turn.claimed_at),
        Some(first)
    );

    // 同任务下一轮（已清空后重开）与异任务都重新计时。
    agent.emit_lifecycle_stopped(crate::event::StopReason::Completed {
        finish_reason: None,
    });
    assert!(origin_rx.borrow().is_none());
    std::thread::sleep(Duration::from_millis(10));
    agent.set_turn_origin(Some(InputOrigin::Task {
        task_id: TaskId(7),
        turn_seq: None,
    }));
    let second = origin_rx.borrow().as_ref().expect("re-claimed").claimed_at;
    assert!(second > first, "同任务下一轮重新计时");
    std::thread::sleep(Duration::from_millis(10));
    agent.set_turn_origin(Some(InputOrigin::Task {
        task_id: TaskId(8),
        turn_seq: None,
    }));
    let other = origin_rx.borrow().as_ref().expect("other task").claimed_at;
    assert!(other > second, "异任务重新计时");
    agent.set_turn_origin(None);
}

#[test]
fn max_tokens_completion_is_consistent_with_or_without_tool_calls() {
    assert!(is_stream_completion_consistent(
        Some(FinishReason::MaxTokens),
        true
    ));
    assert!(is_stream_completion_consistent(
        Some(FinishReason::MaxTokens),
        false
    ));
    assert!(!is_stream_completion_consistent(
        Some(FinishReason::ToolCalls),
        false
    ));
}

/// A `length` (`MaxTokens`) stream that already emitted part of a tool call must
/// not fail with `inconsistent model stream completion` or persist dangling
/// `tool_calls`. The partial tool calls are dropped, partial text and usage are
/// kept, and the agent auto-continues once within the same turn.
#[tokio::test]
async fn max_tokens_truncated_tool_call_is_dropped_and_auto_continues() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs, AgentState};
    use crate::event::StopReason;
    use crate::provider::ModelConfig;
    use crate::types::{Message, Role, SessionId};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let sse1 = {
        let chunk1 = serde_json::json!({
            "id": "chatcmpl-trunc", "object": "chat.completion.chunk", "created": 1, "model": "stub-model",
            "choices": [{"index": 0, "delta": {"content": "准备写入文件"}, "finish_reason": null}]
        });
        let chunk2 = serde_json::json!({
            "id": "chatcmpl-trunc", "object": "chat.completion.chunk", "created": 1, "model": "stub-model",
            "choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "call_trunc1", "type": "function",
                "function": {"name": "write_file", "arguments": "{\"file_path\":\"a.rs\",\"content\":\"未写完"}
            }]}, "finish_reason": null}]
        });
        let chunk3 = serde_json::json!({
            "id": "chatcmpl-trunc", "object": "chat.completion.chunk", "created": 1, "model": "stub-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 1500, "completion_tokens": 64000, "total_tokens": 65500}
        });
        format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
    };
    let sse2 = {
        let chunk1 = serde_json::json!({
            "id": "chatcmpl-done", "object": "chat.completion.chunk", "created": 2, "model": "stub-model",
            "choices": [{"index": 0, "delta": {"content": "好的，已完成。"}, "finish_reason": null}]
        });
        let chunk2 = serde_json::json!({
            "id": "chatcmpl-done", "object": "chat.completion.chunk", "created": 2, "model": "stub-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1700, "completion_tokens": 10, "total_tokens": 1710}
        });
        format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_calls = Arc::new(AtomicUsize::new(0));
    let server_calls = Arc::clone(&http_calls);
    let seen_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let bodies = Arc::clone(&seen_bodies);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let sse1 = sse1.clone();
            let sse2 = sse2.clone();
            let n = &server_calls;
            let bodies = Arc::clone(&bodies);
            // Increment per accepted connection handled sequentially enough for stub.
            let current = n.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (start, len) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        if buf.len() >= header_end + 4 + len {
                            break (header_end + 4, len);
                        }
                    }
                };
                let req: serde_json::Value =
                    serde_json::from_slice(&buf[start..start + len]).unwrap();
                bodies.lock().unwrap().push(req);
                let body = if current == 0 { sse1 } else { sse2 };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let data_dir = tempfile::tempdir().unwrap();
    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            model_id: "stub-model".to_string(),
            endpoint: format!("http://{addr}"),
            api_key: "stub-key".to_string(),
            context_window: 200_000,
            ..Default::default()
        },
    );
    let shared = Arc::new(AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: vec![Arc::new(Message::user("写入文件"))],
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 10,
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
    agent.context.transition_to(AgentState::Streaming);

    agent
        .handle_streaming_with_retry()
        .await
        .expect("MaxTokens with partial tool calls must not fail the turn");
    assert_eq!(
        agent.context.current_state(),
        AgentState::Streaming,
        "MaxTokens truncation must auto-continue instead of winding down as Failed"
    );
    assert!(
        !matches!(agent.last_stop_reason, Some(StopReason::Failed { .. })),
        "must not record StopReason::Failed: {:?}",
        agent.last_stop_reason
    );
    assert!(
        !agent
            .message_buffer
            .messages()
            .iter()
            .any(|m| m.role == Role::Assistant
                && m.tool_calls.as_ref().is_some_and(|v| !v.is_empty())),
        "truncated tool_calls must not be persisted into assistant history"
    );
    assert!(
        agent
            .message_buffer
            .messages()
            .iter()
            .any(|m| m.role == Role::Assistant
                && m.text_content().contains("准备写入文件")
                && m.token_usage.is_some()),
        "partial text and usage baseline from truncated response should be kept"
    );
    let tail = agent.message_buffer.messages().last().cloned().unwrap();
    assert_eq!(tail.role, Role::User);
    assert_eq!(tail.text_content(), "continue");

    agent
        .handle_streaming_with_retry()
        .await
        .expect("auto-continue follow-up stream should complete normally");
    assert_eq!(agent.context.current_state(), AgentState::WindingDown);
    assert_eq!(http_calls.load(Ordering::SeqCst), 2);

    // Prefix-cache contract: the continuation is a pure tail append — every message
    // and tool definition from request 1 appears byte-for-byte unchanged at the front
    // of request 2.
    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let m1 = bodies[0]["messages"].as_array().unwrap();
    let m2 = bodies[1]["messages"].as_array().unwrap();
    assert!(m2.len() > m1.len(), "request 2 appends new messages");
    assert_eq!(
        &m2[..m1.len()],
        &m1[..],
        "all prior messages (system/user) must be unchanged in the continuation request"
    );
    assert_eq!(bodies[0]["tools"], bodies[1]["tools"]);
}

/// Anthropic `tool_use` interrupted by `max_tokens`: `content_block_stop` flushes
/// the partial `input_json` as a `ToolCall` while `stop_reason` is `max_tokens`.
/// Must auto-continue once, drop partial tool calls, and stop cleanly (without
/// Failed or a third HTTP request) when the continuation also hits `max_tokens`.
#[tokio::test]
async fn anthropic_max_tokens_truncated_tool_use_auto_continues_once() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs, AgentState};
    use crate::config::ModelProvider;
    use crate::event::StopReason;
    use crate::provider::ModelConfig;
    use crate::types::{Message, Role, SessionId};
    use std::collections::BTreeMap;
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let partial_json = "{\"path\":\"a.rs\",\"content\":\"未写完";
    let events = [
        serde_json::json!({
            "type": "message_start",
            "message": {"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-test","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1200,"output_tokens":1}}
        }),
        serde_json::json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type":"tool_use","id":"toolu_trunc1","name":"write_file","input":{}}
        }),
        serde_json::json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type":"input_json_delta","partial_json": partial_json}
        }),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({
            "type": "message_delta",
            "delta": {"stop_reason":"max_tokens","stop_sequence":null},
            "usage": {"output_tokens": 8192}
        }),
        serde_json::json!({"type": "message_stop"}),
    ];
    let mut sse = String::new();
    for ev in &events {
        writeln!(sse, "data: {ev}\n").unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_calls = Arc::new(AtomicUsize::new(0));
    let server_calls = Arc::clone(&http_calls);
    let seen_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let bodies = Arc::clone(&seen_bodies);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let sse = sse.clone();
            let bodies = Arc::clone(&bodies);
            server_calls.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (start, len) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        if buf.len() >= header_end + 4 + len {
                            break (header_end + 4, len);
                        }
                    }
                };
                let req: serde_json::Value =
                    serde_json::from_slice(&buf[start..start + len]).unwrap();
                bodies.lock().unwrap().push(req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let data_dir = tempfile::tempdir().unwrap();
    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            provider: ModelProvider::Anthropic,
            model_id: "claude-test".to_string(),
            endpoint: format!("http://{addr}"),
            api_key: "stub-key".to_string(),
            context_window: 200_000,
            ..Default::default()
        },
    );
    let shared = Arc::new(AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: vec![Arc::new(Message::user("写文件"))],
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 10,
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
    agent.context.transition_to(AgentState::Streaming);

    // First max_tokens truncation: drops partial tool_use, auto-continues once.
    agent
        .handle_streaming_with_retry()
        .await
        .expect("Anthropic MaxTokens partial tool_use must not fail");
    assert_eq!(agent.context.current_state(), AgentState::Streaming);
    assert!(
        !matches!(agent.last_stop_reason, Some(StopReason::Failed { .. })),
        "{:?}",
        agent.last_stop_reason
    );

    // Second consecutive max_tokens: auto_continue_used already spent, so it
    // stops cleanly as completed (MaxTokens), not Failed, without a 3rd call.
    agent
        .handle_streaming_with_retry()
        .await
        .expect("second MaxTokens must finish cleanly without error");
    assert_eq!(agent.context.current_state(), AgentState::WindingDown);
    assert!(
        !matches!(agent.last_stop_reason, Some(StopReason::Failed { .. })),
        "auto-continue loop must not end as Failed: {:?}",
        agent.last_stop_reason
    );
    assert_eq!(http_calls.load(Ordering::SeqCst), 2);
    assert!(
        !agent
            .message_buffer
            .messages()
            .iter()
            .any(|m| m.role == Role::Assistant
                && m.tool_calls.as_ref().is_some_and(|v| !v.is_empty())),
        "neither truncated assistant turn may leave dangling tool_calls"
    );

    // Prefix-cache contract: Anthropic system/tools/messages history prefix stays
    // identical; auto-continue only appends at the tail.
    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let m1 = bodies[0]["messages"].as_array().unwrap();
    let m2 = bodies[1]["messages"].as_array().unwrap();
    assert!(m2.len() > m1.len());
    assert_eq!(&m2[..m1.len()], &m1[..]);
    assert_eq!(bodies[0]["system"], bodies[1]["system"]);
    assert_eq!(bodies[0]["tools"], bodies[1]["tools"]);
}

/// `MaxTokens` mid-thinking + partial tool_call (no assistant text yet): must not
/// persist a thinking-only assistant stub that serializes on OpenAI as `content: []`
/// without `tool_calls`. Appending `User("continue")` after prior complete messages
/// is valid everywhere; prefix of prior messages must stay untouched.
#[tokio::test]
async fn max_tokens_thinking_only_partial_tool_does_not_persist_empty_assistant() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs, AgentState};
    use crate::provider::ModelConfig;
    use crate::types::{Message, Role, SessionId};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let sse1 = {
        let c1 = serde_json::json!({
            "id":"c1","object":"chat.completion.chunk","created":1,"model":"stub-model",
            "choices":[{"index":0,"delta":{"reasoning_content":"让我仔细想想该怎么调用工具，思考还没结束"},"finish_reason":null}]
        });
        let c2 = serde_json::json!({
            "id":"c1","object":"chat.completion.chunk","created":1,"model":"stub-model",
            "choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":"call_x","type":"function",
                "function":{"name":"bash","arguments":"{\"command\":\"ls /tm"}
            }]},"finish_reason":null}]
        });
        let c3 = serde_json::json!({
            "id":"c1","object":"chat.completion.chunk","created":1,"model":"stub-model",
            "choices":[{"index":0,"delta":{},"finish_reason":"length"}],
            "usage":{"prompt_tokens":100,"completion_tokens":8192,"total_tokens":8292}
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: {c3}\n\ndata: [DONE]\n\n")
    };
    let sse2 = concat!(
        "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"stub-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"继续完成了。\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"stub-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    tokio::spawn({
        let http_calls = Arc::clone(&http_calls);
        let bodies = Arc::clone(&bodies);
        async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (sse1, sse2) = (sse1.clone(), sse2.clone());
                let (http_calls, bodies) = (Arc::clone(&http_calls), Arc::clone(&bodies));
                tokio::spawn(async move {
                    let current = http_calls.fetch_add(1, Ordering::SeqCst);
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (start, len) = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(h) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&buf[..h]).to_string();
                            let len = headers
                                .lines()
                                .filter_map(|l| l.split_once(':'))
                                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if buf.len() >= h + 4 + len {
                                break (h + 4, len);
                            }
                        }
                    };
                    let req: serde_json::Value =
                        serde_json::from_slice(&buf[start..start + len]).unwrap();
                    bodies.lock().unwrap().push(req);
                    let body = if current == 0 { sse1 } else { sse2 };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        }
    });

    let data_dir = tempfile::tempdir().unwrap();
    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            model_id: "stub-model".to_string(),
            endpoint: format!("http://{addr}"),
            api_key: "stub-key".to_string(),
            context_window: 200_000,
            ..Default::default()
        },
    );
    let shared = Arc::new(AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: vec![Arc::new(Message::user("想个任务"))],
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 10,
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
    agent.context.transition_to(AgentState::Streaming);

    agent
        .handle_streaming_with_retry()
        .await
        .expect("thinking-only MaxTokens with partial tool call must auto-continue");
    agent
        .handle_streaming_with_retry()
        .await
        .expect("continuation completes cleanly");

    assert_eq!(agent.context.current_state(), AgentState::WindingDown);
    assert_eq!(http_calls.load(Ordering::SeqCst), 2);
    // Only the second normal reply is persisted as assistant; the truncated
    // thinking-only response left no assistant message behind.
    assert!(agent
        .message_buffer
        .messages()
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .all(|m| m.text_content() == "继续完成了。"));

    let bodies = bodies.lock().unwrap();
    let m1 = bodies[0]["messages"].as_array().unwrap();
    let m2 = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(&m2[..m1.len()], &m1[..]);
    assert!(
        m2.iter().all(|m| m["role"] != "assistant"),
        "no empty assistant stub sent: {m2:?}"
    );
}

/// End-to-end deferred tool flow over real `OpenAI` SSE HTTP:
/// turn 1 batch calls `tool_search` + two deferred tools in the same batch →
/// both deferred calls are gated (never executed, paired error results);
/// turn 2 and turn 3 call them after activation → each executes once.
#[tokio::test]
async fn deferred_tool_search_activates_next_turn_and_gates_same_batch() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::config::ModelProvider;
    use crate::provider::ModelConfig;
    use crate::tools::{Tool, ToolCatalog, ToolExecCtx, ToolExposure};
    use crate::types::{
        ContentBlock, Message, Result as TypeResult, SessionId, ToolOutput,
        TOOL_ADDITIONS_META_KEY, TOOL_ERROR_META_KEY,
    };
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct CountingTool {
        name: &'static str,
        desc: &'static str,
        exposure: ToolExposure,
        calls: Arc<AtomicUsize>,
        reply: &'static str,
    }

    #[async_trait::async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &'static str {
            self.name
        }
        fn desc(&self) -> &'static str {
            self.desc
        }
        fn schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {"text": {"type": "string"}}
            })
        }
        fn exposure(&self) -> ToolExposure {
            self.exposure
        }
        fn level(&self) -> Option<crate::permission::Level> {
            Some(crate::permission::Level::Safe)
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> TypeResult<ToolOutput> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text(self.reply))
        }
    }

    struct OneCatalog(Vec<Arc<dyn Tool>>);
    impl ToolCatalog for OneCatalog {
        fn catalog_tools(&self) -> Vec<Arc<dyn Tool>> {
            self.0.clone()
        }
        fn has_deferred_tools(&self) -> bool {
            true
        }
    }

    fn sse_chunks(body: &str) -> String {
        format!("data: {body}\n\ndata: [DONE]\n\n")
    }

    let sse_turn1 = {
        let mk = |i: usize, id: &str, name: &str, args: &str| {
            json!({
                "id": "c1", "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": i, "id": id, "type": "function",
                    "function": {"name": name, "arguments": args}
                }]}, "finish_reason": null}]
            })
            .to_string()
        };
        let t1 = mk(0, "call_search", "tool_search", "{\"query\":\"echo\"}");
        let t2 = mk(1, "call_early_cfg", "probe_defer_echo", "{\"text\":\"hi\"}");
        let t3 = mk(
            2,
            "call_early_dyn",
            "mcp__mock__echo_dyn",
            "{\"text\":\"hi\"}",
        );
        let term = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        })
        .to_string();
        format!("data: {t1}\n\ndata: {t2}\n\ndata: {t3}\n\ndata: {term}\n\ndata: [DONE]\n\n")
    };
    let mk_single_call = |id: &str, name: &str, args: &str| {
        let c = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": id, "type": "function",
                "function": {"name": name, "arguments": args}
            }]}, "finish_reason": null}]
        })
        .to_string();
        let term = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        })
        .to_string();
        format!("data: {c}\n\ndata: {term}\n\ndata: [DONE]\n\n")
    };
    let sse_turn2 = mk_single_call("call_exec_cfg", "probe_defer_echo", "{\"text\":\"hi\"}");
    let sse_turn3 = mk_single_call("call_exec_dyn", "mcp__mock__echo_dyn", "{}");
    let sse_turn4 = {
        let c = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"content": "all done"}, "finish_reason": null}]
        })
        .to_string();
        let term = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        })
        .to_string();
        sse_chunks(&format!("{c}\n\ndata: {term}"))
    };

    let responses = Arc::new(vec![sse_turn1, sse_turn2, sse_turn3, sse_turn4]);
    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn({
        let responses = Arc::clone(&responses);
        let captured = Arc::clone(&captured_bodies);
        async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let responses = Arc::clone(&responses);
                let captured = Arc::clone(&captured);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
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
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < content_length {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body: Value =
                        serde_json::from_slice(&buf[header_end..]).unwrap_or(Value::Null);
                    let idx = {
                        let mut guard = captured.lock().unwrap();
                        guard.push(body);
                        guard.len() - 1
                    };
                    let sse = responses[idx.min(responses.len() - 1)].clone();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        }
    });

    let cfg_calls = Arc::new(AtomicUsize::new(0));
    let dyn_calls = Arc::new(AtomicUsize::new(0));
    let ext_tools: Vec<Arc<dyn Tool>> = vec![Arc::new(CountingTool {
        name: "probe_defer_echo",
        desc: "Echo text via deferred probe tool",
        exposure: ToolExposure::Direct,
        calls: Arc::clone(&cfg_calls),
        reply: "cfg_echo_ok",
    })];
    let dyn_tools: Vec<Arc<dyn Tool>> = vec![Arc::new(CountingTool {
        name: "mcp__mock__echo_dyn",
        desc: "Dynamic echo tool from catalog",
        exposure: ToolExposure::Deferred,
        calls: Arc::clone(&dyn_calls),
        reply: "dyn_echo_ok",
    })];

    let mut models = BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            provider: ModelProvider::OpenAI,
            model_id: "stub-model".to_string(),
            endpoint: format!("http://{addr}/v1"),
            api_key: "stub-key".to_string(),
            context_window: 128_000,
            ..ModelConfig::default()
        },
    );
    let event_bus = crate::comms::EventBus::new();
    let data_dir = tempfile::tempdir().unwrap();
    let mut shared = AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "test"),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        data_dir.path().to_path_buf(),
    );
    shared.event_bus = Some(event_bus.clone());
    let shared = Arc::new(shared.with_tool_catalogs(vec![Arc::new(OneCatalog(dyn_tools))]));

    let working_dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new();
    let mut sub = event_bus.subscribe(session_id.clone());
    let mailbox = Arc::new(crate::comms::Mailbox::new());
    let cancel = crate::agent::CancelToken::new();
    let args = AgentSpawnArgs {
        defer_tools: vec!["probe_defer_echo".to_string()],
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: Vec::new(),
        session_id: session_id.to_string(),
        parent_session_id: None,
        max_iterations: 10,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: Some(cancel.clone()),
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 16000,
        mailbox: mailbox.clone(),
        input_bus: None,
        ext_tools,
        project_instruction: None,
    };
    let agent = Agent::new(&shared, args).await;
    let loop_task = tokio::spawn(agent.start_loop());
    mailbox
        .push(crate::agent::AgentInput::User {
            content: vec![ContentBlock::Text {
                text: "run deferred flow".to_string(),
            }],
            origin: None,
        })
        .await;

    let (stopped, tool_messages) = tokio::time::timeout(Duration::from_secs(20), async {
        let mut tool_msgs: Vec<Arc<Message>> = Vec::new();
        'wait: {
            while let Some((_, envelope)) = sub.recv().await {
                match &envelope.event {
                    crate::event::Event::Internal(crate::event::InternalEvent::MessageAdded {
                        message,
                    }) if message.role == crate::types::Role::Tool => {
                        tool_msgs.push(message.clone());
                    }
                    crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                        state: crate::event::AgentStatus::Stopped { reason, .. },
                    }) => {
                        break 'wait (Some(reason.clone()), tool_msgs);
                    }
                    _ => {}
                }
            }
            (None, tool_msgs)
        }
    })
    .await
    .expect("timed out waiting for Stopped");

    cancel.cancel();
    loop_task.abort();
    server_task.abort();
    let _ = loop_task.await;

    assert!(
        matches!(stopped, Some(crate::event::StopReason::Completed { .. })),
        "expected normal completion, got {stopped:?}"
    );
    assert_eq!(
        cfg_calls.load(Ordering::SeqCst),
        1,
        "config deferred tool executes only after activation"
    );
    assert_eq!(
        dyn_calls.load(Ordering::SeqCst),
        1,
        "dynamic deferred tool executes only after activation"
    );

    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        4,
        "expected 4 model requests, got {}",
        bodies.len()
    );
    let tool_names = |b: &Value| -> Vec<String> {
        let mut v: Vec<String> = b["tools"]
            .as_array()
            .expect("top-level tools array")
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap_or("").to_string())
            .collect();
        v.sort();
        v
    };
    let names1 = tool_names(&bodies[0]);
    assert!(names1.contains(&"tool_search".to_string()));
    assert!(names1.contains(&"read".to_string()));
    assert!(!names1.contains(&"probe_defer_echo".to_string()));
    assert!(!names1.contains(&"mcp__mock__echo_dyn".to_string()));

    let names2 = tool_names(&bodies[1]);
    assert!(names2.contains(&"tool_search".to_string()));
    assert!(names2.contains(&"probe_defer_echo".to_string()));
    assert!(names2.contains(&"mcp__mock__echo_dyn".to_string()));
    assert_eq!(
        tool_names(&bodies[2]),
        names2,
        "declared set monotonic across turns"
    );
    assert_eq!(tool_names(&bodies[3]), names2);

    // Same-batch gated calls produced paired tool errors naming tool_search.
    let msgs2 = bodies[1]["messages"].as_array().unwrap();
    let tool_msgs: Vec<&Value> = msgs2.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(
        tool_msgs.len(),
        3,
        "all 3 calls in batch 1 must have tool results"
    );
    for m in &tool_msgs {
        let id = m["tool_call_id"].as_str().unwrap();
        let text_owned = if let Some(s) = m["content"].as_str() {
            s.to_string()
        } else {
            m["content"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        };
        let text = text_owned.as_str();
        if id == "call_search" {
            assert!(text.contains("Loaded"), "search result: {text}");
        } else {
            assert!(
                text.contains("tool_search"),
                "gated error must explain tool_search: {text}"
            );
            assert!(
                text.contains("next model call"),
                "gated error must say next turn: {text}"
            );
        }
    }
    drop(bodies);

    // _meta additions coexist with tool_error=false on the search result.
    let search_msg = tool_messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_search"))
        .expect("search tool result message emitted");
    let meta = search_msg.metadata.as_ref().unwrap();
    assert_eq!(
        meta.get(TOOL_ERROR_META_KEY).map(String::as_str),
        Some("false")
    );
    assert!(meta
        .get(TOOL_ADDITIONS_META_KEY)
        .is_some_and(|v| v.contains("probe_defer_echo")));
    let early_msg = tool_messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_early_cfg"))
        .expect("gated tool result emitted");
    assert_eq!(
        early_msg
            .metadata
            .as_ref()
            .unwrap()
            .get(TOOL_ERROR_META_KEY)
            .map(String::as_str),
        Some("true")
    );
}

/// Gate precedes `pre_tool_use` hooks: in a resumed batch, a tool unlocked by an
/// earlier `_meta` passes the gate and reaches the hook (hook veto wins), while
/// an unactivated deferred tool in the same batch is blocked before the hook
/// (hook never sees its `tool_call_id`; without `tool_search` registered its
/// error gives the plain not-declared reason).
#[cfg(unix)]
#[tokio::test]
async fn deferred_gate_runs_before_hooks_and_permissions() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::tools::{Tool, ToolExecCtx, ToolExposure};
    use crate::types::{
        ContentBlock, Message, Result as TypeResult, Role, SessionId, ToolCall, ToolOutput,
        TOOL_ADDITIONS_META_KEY,
    };
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct NoopDeferred(&'static str, Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl Tool for NoopDeferred {
        fn name(&self) -> &str {
            self.0
        }
        fn desc(&self) -> &'static str {
            "deferred probe"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn exposure(&self) -> ToolExposure {
            ToolExposure::Deferred
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> TypeResult<ToolOutput> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text("should not run"))
        }
    }

    let data_dir = tempfile::tempdir().unwrap();
    let hook_dir = data_dir.path().join("hooks").join("pre_tool_use");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let hook_stdin = data_dir.path().join("hook_stdin.json");
    let hook = hook_dir.join("10-guard");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncat > '{}'\necho 'HOOK_DENY_MARKER' >&2\nexit 2\n",
            hook_stdin.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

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
        data_dir.path().to_path_buf(),
    ));

    let calls_counter = Arc::new(AtomicUsize::new(0));
    let ext_tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(NoopDeferred(
            "probe_def_allowed",
            Arc::clone(&calls_counter),
        )),
        Arc::new(NoopDeferred(
            "probe_def_blocked",
            Arc::clone(&calls_counter),
        )),
    ];

    // Prior tool_search unlocked probe_def_allowed; current batch calls both.
    let mut unlock_msg = Message {
        role: Role::Tool,
        tool_call_id: Some("c_prev_search".into()),
        ..Default::default()
    };
    unlock_msg.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"probe_def_allowed\"]".to_string(),
    )]));
    let pending_assistant = Message {
        role: Role::Assistant,
        tool_calls: Some(vec![
            ToolCall {
                id: "call_a".into(),
                name: "probe_def_allowed".into(),
                arguments: json!({}),
                signature: None,
            },
            ToolCall {
                id: "call_b".into(),
                name: "probe_def_blocked".into(),
                arguments: json!({}),
                signature: None,
            },
        ]),
        ..Default::default()
    };
    let history = vec![
        Arc::new(Message::user("go")),
        Arc::new(unlock_msg),
        Arc::new(pending_assistant),
    ];

    let working_dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history,
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 5,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: working_dir.path().to_path_buf(),
        cancel_token: None,
        tool_flags: crate::tools::ToolFlags::new(false),
        tool_blocklist: Vec::new(),
        max_tool_output_length: 4096,
        mailbox: Arc::new(crate::comms::Mailbox::new()),
        input_bus: None,
        ext_tools,
        project_instruction: None,
    };
    let mut agent = Agent::new(&shared, args).await;
    agent.handle_execute_tool().await.unwrap();

    assert_eq!(
        calls_counter.load(Ordering::SeqCst),
        0,
        "neither tool may execute"
    );
    let hook_payload =
        std::fs::read_to_string(&hook_stdin).expect("hook ran for the previously unlocked tool");
    assert!(
        hook_payload.contains("probe_def_allowed"),
        "hook saw allowed call: {hook_payload}"
    );
    assert!(
        !hook_payload.contains("probe_def_blocked"),
        "hook must NOT see gated call: {hook_payload}"
    );

    let msgs = agent.message_buffer.messages();
    let res_a = msgs
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_a"))
        .unwrap();
    assert!(
        res_a.text_content().contains("HOOK_DENY_MARKER"),
        "allowed passed gate to hook: {}",
        res_a.text_content()
    );
    let res_b = msgs
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_b"))
        .unwrap();
    assert!(
        res_b.text_content().contains("not declared for this turn"),
        "gated error explains non-declaration without naming unavailable tool_search: {}",
        res_b.text_content()
    );
    assert!(!res_b.text_content().contains("HOOK_DENY_MARKER"));
    assert!(matches!(
        res_a.content.first(),
        Some(ContentBlock::Text { .. })
    ));
}

mod defer_provider_projection_e2e {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::comms::{EventBus, Mailbox};
    use crate::config::ModelProvider;
    use crate::permission::Level;
    use crate::provider::{ModelConfig, ToolSupportConfig};
    use crate::tools::{Tool, ToolCatalog, ToolExecCtx, ToolExposure, ToolFlags};
    use crate::types::{
        ContentBlock, Message, Result as TypeResult, Role, SessionId, ToolOutput,
        TOOL_ADDITIONS_META_KEY,
    };
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct EchoProbe {
        name: &'static str,
        desc: &'static str,
        exposure: ToolExposure,
        calls: Arc<AtomicUsize>,
        reply: &'static str,
    }

    #[async_trait::async_trait]
    impl Tool for EchoProbe {
        fn name(&self) -> &'static str {
            self.name
        }
        fn desc(&self) -> &'static str {
            self.desc
        }
        fn schema(&self) -> Value {
            json!({"type": "object", "properties": {"text": {"type": "string"}}})
        }
        fn exposure(&self) -> ToolExposure {
            self.exposure
        }
        fn level(&self) -> Option<Level> {
            Some(Level::Safe)
        }
        async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> TypeResult<ToolOutput> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text(self.reply))
        }
    }

    struct StaticCatalog(Vec<Arc<dyn Tool>>);
    impl ToolCatalog for StaticCatalog {
        fn catalog_tools(&self) -> Vec<Arc<dyn Tool>> {
            self.0.clone()
        }
        fn has_deferred_tools(&self) -> bool {
            true
        }
    }

    fn chat_tool_sse(calls: &[(&str, &str, &str)]) -> String {
        let mut out = String::new();
        for (i, (id, name, args)) in calls.iter().enumerate() {
            let chunk = json!({
                "id": "c1", "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": i, "id": id, "type": "function",
                    "function": {"name": name, "arguments": args}
                }]}, "finish_reason": null}]
            });
            out.push_str(&format!("data: {chunk}\n\n"));
        }
        let term = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        });
        out.push_str(&format!("data: {term}\n\ndata: [DONE]\n\n"));
        out
    }

    fn chat_text_sse(text: &str) -> String {
        let c = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
        });
        let term = json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        format!("data: {c}\n\ndata: {term}\n\ndata: [DONE]\n\n")
    }

    fn responses_tool_sse(calls: &[(&str, &str, &str)]) -> String {
        let mut out = String::new();
        for (i, (id, name, args)) in calls.iter().enumerate() {
            let ev = json!({
                "type": "response.output_item.done",
                "output_index": i,
                "item": {
                    "type": "function_call",
                    "id": format!("fc_{id}"),
                    "call_id": id,
                    "name": name,
                    "arguments": args,
                }
            });
            out.push_str(&format!("data: {ev}\n\n"));
        }
        out.push_str(
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n",
        );
        out
    }

    fn responses_text_sse(text: &str) -> String {
        let d = json!({"type": "response.output_text.delta", "output_index": 0, "delta": text});
        format!(
            "data: {d}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}}}\n\n"
        )
    }

    async fn spawn_capture_server(
        responses: Vec<String>,
    ) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn({
            let captured = Arc::clone(&captured);
            async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let responses = responses.clone();
                    let captured = Arc::clone(&captured);
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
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
                        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let content_length: usize = headers
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok())
                            })
                            .unwrap_or(0);
                        while buf.len() - header_end < content_length {
                            let n = sock.read(&mut chunk).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        let body: Value =
                            serde_json::from_slice(&buf[header_end..]).unwrap_or(Value::Null);
                        let idx = {
                            let mut guard = captured.lock().unwrap();
                            guard.push(body);
                            guard.len() - 1
                        };
                        let sse = responses[idx.min(responses.len() - 1)].clone();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    });
                }
            }
        });
        (format!("http://{addr}/v1"), captured, task)
    }

    async fn run_flow(
        provider_kind: ModelProvider,
        support: ToolSupportConfig,
        sse: Vec<String>,
    ) -> (Vec<Value>, Vec<Arc<Message>>, usize, usize, String) {
        let (endpoint, captured, server_task) = spawn_capture_server(sse).await;
        let alpha_calls = Arc::new(AtomicUsize::new(0));
        let unrelated_calls = Arc::new(AtomicUsize::new(0));
        let dyn_tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(EchoProbe {
                name: "deferred_alpha",
                desc: "alpha_unique_tool for deferred activation",
                exposure: ToolExposure::Deferred,
                calls: Arc::clone(&alpha_calls),
                reply: "alpha_ok",
            }),
            Arc::new(EchoProbe {
                name: "deferred_unrelated",
                desc: "unrelated_zzz_never_match",
                exposure: ToolExposure::Deferred,
                calls: Arc::clone(&unrelated_calls),
                reply: "never_ok",
            }),
        ];
        let ext_tools: Vec<Arc<dyn Tool>> = vec![Arc::new(EchoProbe {
            name: "direct_probe",
            desc: "Direct baseline probe tool",
            exposure: ToolExposure::Direct,
            calls: Arc::new(AtomicUsize::new(0)),
            reply: "direct_ok",
        })];

        let mut models = BTreeMap::new();
        models.insert(
            "test".to_string(),
            ModelConfig {
                name: "test".to_string(),
                provider: provider_kind,
                model_id: "stub-model".to_string(),
                endpoint,
                api_key: "stub-key".to_string(),
                context_window: 128_000,
                tool_support: support,
                ..ModelConfig::default()
            },
        );
        let event_bus = EventBus::new();
        let data_dir = tempfile::tempdir().unwrap();
        let mut shared = AgentShared::with_data_dir(
            crate::config::test_store(Arc::new(models), "test"),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            data_dir.path().to_path_buf(),
        );
        shared.event_bus = Some(event_bus.clone());
        let shared = Arc::new(shared.with_tool_catalogs(vec![Arc::new(StaticCatalog(dyn_tools))]));

        let working_dir = tempfile::tempdir().unwrap();
        let session_id = SessionId::new();
        let mut sub = event_bus.subscribe(session_id.clone());
        let mailbox = Arc::new(Mailbox::new());
        let cancel = crate::agent::CancelToken::new();
        let args = AgentSpawnArgs {
            defer_tools: Vec::new(),
            base_prompt: "test".to_string(),
            skills: Vec::new(),
            history: Vec::new(),
            session_id: session_id.to_string(),
            parent_session_id: None,
            max_iterations: 8,
            tool_loop_guard: crate::agent::LoopGuard::default(),
            working_dir: working_dir.path().to_path_buf(),
            cancel_token: Some(cancel.clone()),
            tool_flags: ToolFlags::new(false),
            tool_blocklist: Vec::new(),
            max_tool_output_length: 16000,
            mailbox: mailbox.clone(),
            input_bus: None,
            ext_tools,
            project_instruction: None,
        };
        let agent = Agent::new(&shared, args).await;
        let loop_task = tokio::spawn(agent.start_loop());
        mailbox
            .push(crate::agent::AgentInput::User {
                content: vec![ContentBlock::Text {
                    text: "load alpha and call it".to_string(),
                }],
                origin: None,
            })
            .await;

        let result = tokio::time::timeout(Duration::from_secs(30), async {
            let mut tool_msgs: Vec<Arc<Message>> = Vec::new();
            while let Some((_, envelope)) = sub.recv().await {
                match &envelope.event {
                    crate::event::Event::Internal(crate::event::InternalEvent::MessageAdded {
                        message,
                    }) if message.role == Role::Tool => {
                        tool_msgs.push(message.clone());
                    }
                    crate::event::Event::Agent(crate::event::AgentEvent::Lifecycle {
                        state: crate::event::AgentStatus::Stopped { reason, .. },
                    }) => {
                        return (tool_msgs, format!("{reason:?}"));
                    }
                    _ => {}
                }
            }
            (tool_msgs, "channel closed".to_string())
        })
        .await
        .expect("timed out waiting for Stopped");

        cancel.cancel();
        loop_task.abort();
        server_task.abort();
        let _ = loop_task.await;

        let bodies = captured.lock().unwrap().clone();
        (
            bodies,
            result.0,
            alpha_calls.load(Ordering::SeqCst),
            unrelated_calls.load(Ordering::SeqCst),
            result.1,
        )
    }

    fn turn1_turn2_turn3(provider_kind: ModelProvider) -> Vec<String> {
        let is_chat = provider_kind == ModelProvider::OpenAI;
        let t1 = if is_chat {
            chat_tool_sse(&[
                (
                    "call_search",
                    "tool_search",
                    "{\"query\":\"alpha_unique_tool\",\"limit\":1}",
                ),
                ("call_alpha_early", "deferred_alpha", "{\"text\":\"hi\"}"),
                ("call_unrelated", "deferred_unrelated", "{\"text\":\"hi\"}"),
            ])
        } else {
            responses_tool_sse(&[
                (
                    "call_search",
                    "tool_search",
                    "{\"query\":\"alpha_unique_tool\",\"limit\":1}",
                ),
                ("call_alpha_early", "deferred_alpha", "{\"text\":\"hi\"}"),
                ("call_unrelated", "deferred_unrelated", "{\"text\":\"hi\"}"),
            ])
        };
        let t2 = if is_chat {
            chat_tool_sse(&[("call_alpha_ok", "deferred_alpha", "{\"text\":\"hi\"}")])
        } else {
            responses_tool_sse(&[("call_alpha_ok", "deferred_alpha", "{\"text\":\"hi\"}")])
        };
        let t3 = if is_chat {
            chat_text_sse("done")
        } else {
            responses_text_sse("done")
        };
        vec![t1, t2, t3]
    }

    fn assert_execution_outcome(
        alpha_calls: usize,
        unrelated_calls: usize,
        reason: &str,
        tool_msgs: &[Arc<Message>],
    ) {
        assert!(
            reason.contains("Completed"),
            "expected completion: {reason}"
        );
        assert_eq!(
            alpha_calls, 1,
            "deferred_alpha runs only on turn 2 after unlock"
        );
        assert_eq!(
            unrelated_calls, 0,
            "unsearched deferred tool must never execute even though called in turn 1"
        );
        for id in ["call_alpha_early", "call_unrelated"] {
            let msg = tool_msgs
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("missing tool result for {id}"));
            assert!(msg.text_content().contains("tool_search"));
        }
        let search = tool_msgs
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("call_search"))
            .expect("tool_search result persisted");
        let meta = search.metadata.as_ref().expect("search _meta present");
        let raw = meta
            .get(TOOL_ADDITIONS_META_KEY)
            .expect("tool_additions key");
        assert!(raw.contains("deferred_alpha"), "additions: {raw}");
        assert!(
            !raw.contains("deferred_unrelated"),
            "limit=1 search must not unlock unrelated tool: {raw}"
        );
    }

    #[tokio::test]
    async fn deferred_system_tools_keeps_top_level_stable_and_appends_single_delta() {
        let (bodies, tool_msgs, alpha_calls, unrelated_calls, reason) = run_flow(
            ModelProvider::OpenAI,
            ToolSupportConfig::SystemTools,
            turn1_turn2_turn3(ModelProvider::OpenAI),
        )
        .await;
        assert_eq!(bodies.len(), 3, "expected 3 chat completions requests");
        assert_execution_outcome(alpha_calls, unrelated_calls, &reason, &tool_msgs);

        assert_eq!(
            bodies[1]["tools"], bodies[0]["tools"],
            "SystemTools top-level tools must stay identical after activation"
        );
        assert_eq!(bodies[2]["tools"], bodies[0]["tools"]);
        let top0 = bodies[0]["tools"].as_array().unwrap();
        let names0: Vec<&str> = top0
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(names0.contains(&"tool_search"));
        assert!(names0.contains(&"direct_probe"));
        assert!(!names0.contains(&"deferred_alpha"));
        assert!(!names0.contains(&"deferred_unrelated"));

        let turn1_ids = ["call_search", "call_alpha_early", "call_unrelated"];
        let mut turn2_delta_idx = None;
        for (turn_idx, body) in bodies.iter().enumerate().skip(1) {
            let msgs = body["messages"].as_array().unwrap();
            let deltas: Vec<(usize, &Value)> = msgs
                .iter()
                .enumerate()
                .filter(|(_, m)| m.get("tools").is_some())
                .collect();
            assert_eq!(
                deltas.len(),
                1,
                "turn {turn_idx} must carry exactly one system tools delta"
            );
            let (delta_idx, delta) = deltas[0];
            let keys: std::collections::BTreeSet<&str> = delta
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, std::collections::BTreeSet::from(["role", "tools"]));
            assert_eq!(delta["role"], "system");
            let delta_names: Vec<&str> = delta["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();
            assert_eq!(delta_names, vec!["deferred_alpha"]);

            let turn1_last_tool_idx = msgs
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    m["role"] == "tool"
                        && m["tool_call_id"]
                            .as_str()
                            .is_some_and(|id| turn1_ids.contains(&id))
                })
                .map(|(i, _)| i)
                .max()
                .expect("turn 1 tool results present");
            assert!(
                delta_idx > turn1_last_tool_idx,
                "delta ({delta_idx}) must sit after turn 1 tool results ({turn1_last_tool_idx})"
            );
            if turn_idx == 2 {
                let turn2_assistant_idx = msgs
                    .iter()
                    .position(|m| {
                        m["tool_calls"]
                            .as_array()
                            .is_some_and(|calls| calls.iter().any(|c| c["id"] == "call_alpha_ok"))
                    })
                    .expect("turn 2 assistant tool call present in turn 3 request");
                assert!(
                    delta_idx < turn2_assistant_idx,
                    "delta ({delta_idx}) must precede turn 2 assistant ({turn2_assistant_idx})"
                );
            }
            if let Some(prev) = turn2_delta_idx {
                assert_eq!(delta_idx, prev, "delta anchor must not drift in turn 3");
            }
            turn2_delta_idx = Some(delta_idx);
        }
    }

    #[tokio::test]
    async fn deferred_additional_tools_omits_top_level_and_projects_delta_input() {
        let (bodies, tool_msgs, alpha_calls, unrelated_calls, reason) = run_flow(
            ModelProvider::OpenAIResponse,
            ToolSupportConfig::AdditionalTools,
            turn1_turn2_turn3(ModelProvider::OpenAIResponse),
        )
        .await;
        assert_eq!(bodies.len(), 3, "expected 3 responses requests");
        assert_execution_outcome(alpha_calls, unrelated_calls, &reason, &tool_msgs);

        for (i, body) in bodies.iter().enumerate() {
            assert!(
                body.get("tools").is_none(),
                "AdditionalTools turn {i} must omit top-level tools"
            );
            assert_eq!(body["input"][0]["type"], "additional_tools");
        }
        assert_eq!(bodies[1]["input"][0], bodies[0]["input"][0]);
        assert_eq!(bodies[2]["input"][0], bodies[0]["input"][0]);

        let baseline_names: Vec<&str> = bodies[0]["input"][0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(baseline_names.contains(&"tool_search"));
        assert!(baseline_names.contains(&"direct_probe"));
        assert!(!baseline_names.contains(&"deferred_alpha"));
        assert!(!baseline_names.contains(&"deferred_unrelated"));

        let turn1_ids = ["call_search", "call_alpha_early", "call_unrelated"];
        let mut prev_delta_idx = None;
        for (turn_idx, body) in bodies.iter().enumerate().skip(1) {
            let input = body["input"].as_array().unwrap();
            let tool_items: Vec<(usize, &Value)> = input
                .iter()
                .enumerate()
                .filter(|(_, v)| v["type"] == "additional_tools")
                .collect();
            assert_eq!(tool_items.len(), 2, "baseline + exactly one delta item");
            assert_eq!(tool_items[0].0, 0);
            let (delta_idx, delta) = tool_items[1];
            let delta_names: Vec<&str> = delta["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect();
            assert_eq!(delta_names, vec!["deferred_alpha"]);

            let turn1_last_output_idx = input
                .iter()
                .enumerate()
                .filter(|(_, v)| {
                    v["type"] == "function_call_output"
                        && v["call_id"]
                            .as_str()
                            .is_some_and(|id| turn1_ids.contains(&id))
                })
                .map(|(i, _)| i)
                .max()
                .expect("turn 1 outputs present");
            assert!(
                delta_idx > turn1_last_output_idx,
                "delta ({delta_idx}) must sit after turn 1 outputs ({turn1_last_output_idx})"
            );
            if turn_idx == 2 {
                let turn2_call_idx = input
                    .iter()
                    .position(|v| v["type"] == "function_call" && v["call_id"] == "call_alpha_ok")
                    .expect("turn 2 function_call present in turn 3 request");
                assert!(
                    delta_idx < turn2_call_idx,
                    "delta ({delta_idx}) must precede turn 2 call ({turn2_call_idx})"
                );
            }
            if let Some(prev) = prev_delta_idx {
                assert_eq!(delta_idx, prev, "delta input position must not drift");
            }
            prev_delta_idx = Some(delta_idx);
        }
    }
}

/// Unlock state is folded from `_meta` on buffer messages: rewind and `/clear`
/// drop unlocks naturally; `Role::Internal` `_meta` never unlocks for gate or
/// declared, keeping full-buffer fold equal to `provider_messages` fold.
#[tokio::test]
async fn deferred_unlocks_roll_back_on_rewind_and_clear() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::checkpoint::{CheckpointStore, FilesystemCheckpointStore, RewindTarget};
    use crate::tools::tool_search::gate_declared_names;
    use crate::tools::{Tool, ToolExecCtx, ToolExposure};
    use crate::types::{Message, MessageId, Role, SessionId, ToolCall, TOOL_ADDITIONS_META_KEY};
    use std::sync::Arc;

    struct DeferredProbe;
    #[async_trait::async_trait]
    impl Tool for DeferredProbe {
        fn name(&self) -> &'static str {
            "deferred_probe_x"
        }
        fn desc(&self) -> &'static str {
            "deferred probe"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn exposure(&self) -> ToolExposure {
            ToolExposure::Deferred
        }
        async fn exec(
            &self,
            _args: serde_json::Value,
            _ctx: ToolExecCtx<'_>,
        ) -> crate::types::Result<crate::types::ToolOutput> {
            Ok(crate::types::ToolOutput::text("ok"))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let checkpoint_store: Arc<dyn CheckpointStore> =
        Arc::new(FilesystemCheckpointStore::new(tmp.path()));
    let mut models = std::collections::BTreeMap::new();
    models.insert(
        "test".to_string(),
        crate::provider::ModelConfig {
            name: "test".to_string(),
            model_id: "test-id".to_string(),
            ..Default::default()
        },
    );
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        Some(checkpoint_store),
    ));

    let user = Message::user("go");
    let mut internal_unlock = Message {
        role: Role::Internal,
        ..Default::default()
    };
    internal_unlock.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"deferred_probe_x\"]".to_string(),
    )]));
    let mut asst_search = Message::assistant("searching");
    asst_search.tool_calls = Some(vec![ToolCall {
        id: "c_search".to_string(),
        name: "tool_search".to_string(),
        arguments: serde_json::json!({"query": "probe"}),
        signature: None,
    }]);
    let asst_search_id = asst_search.id.clone();
    let mut tr = Message::tool_result(MessageId::new(), "c_search", "loaded");
    tr.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"deferred_probe_x\"]".to_string(),
    )]));

    let history = vec![
        Arc::new(user),
        Arc::new(internal_unlock),
        Arc::new(asst_search),
        Arc::new(tr.clone()),
    ];
    let ext_tools: Vec<Arc<dyn Tool>> = vec![Arc::new(DeferredProbe)];
    let args = AgentSpawnArgs::new(
        "test",
        SessionId::new().to_string(),
        Arc::new(crate::comms::Mailbox::new()),
        tmp.path(),
    )
    .with_defer_tools(vec!["deferred_probe_x".to_string()])
    .with_tool_flags(crate::tools::ToolFlags::new(false))
    .with_ext_tools(ext_tools)
    .with_arc_history(history);
    let mut agent = Agent::new(&shared, args).await;

    let declared_has = |agent: &Agent, name: &str| -> bool {
        agent
            .current_declared_tools()
            .iter()
            .any(|d| d.name == name)
    };
    let gate_has = |agent: &Agent, name: &str| -> bool {
        gate_declared_names(
            &agent.tool_exposure_policy,
            &agent.tool_registry,
            agent.message_buffer.messages(),
        )
        .contains(name)
    };
    let assert_declared_eq_gate = |agent: &Agent| {
        let declared: std::collections::BTreeSet<String> = agent
            .current_declared_tools()
            .into_iter()
            .map(|d| d.name.clone())
            .collect();
        let gate = gate_declared_names(
            &agent.tool_exposure_policy,
            &agent.tool_registry,
            agent.message_buffer.messages(),
        );
        assert_eq!(declared, gate);
        // provider_messages (Role::Internal filtered) fold matches full buffer fold.
        let provider_msgs: Vec<Arc<Message>> = agent
            .message_buffer
            .messages()
            .iter()
            .filter(|m| m.role != Role::Internal)
            .cloned()
            .collect();
        assert_eq!(
            declared,
            agent
                .tool_exposure_policy
                .declared_names_for_messages(&agent.tool_registry, &provider_msgs,)
        );
    };

    assert!(declared_has(&agent, "tool_search"));
    assert!(declared_has(&agent, "deferred_probe_x"));
    assert!(gate_has(&agent, "deferred_probe_x"));
    assert_declared_eq_gate(&agent);

    // Rewind to the tool_search assistant call: removes assistant + Role::Tool result,
    // keeps earlier Role::Internal message (whose _meta must NOT self-unlock).
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    agent
        .process_rewind(asst_search_id, RewindTarget::Both, tx)
        .await
        .expect("rewind handler succeeds");
    rx.recv()
        .await
        .expect("rewind result sent")
        .expect("rewind ok");
    assert!(agent
        .message_buffer
        .messages()
        .iter()
        .any(|m| m.role == Role::Internal));
    assert!(!declared_has(&agent, "deferred_probe_x"));
    assert!(!gate_has(&agent, "deferred_probe_x"));
    assert_declared_eq_gate(&agent);

    // Re-append the persisted tool_search result: unlock returns.
    agent.message_buffer.push(tr);
    assert!(declared_has(&agent, "deferred_probe_x"));
    assert!(gate_has(&agent, "deferred_probe_x"));
    assert_declared_eq_gate(&agent);

    // /clear wipes non-system history: unlock disappears from declared and gate.
    agent.handle_clear().await;
    assert!(!declared_has(&agent, "deferred_probe_x"));
    assert!(!gate_has(&agent, "deferred_probe_x"));
    assert!(declared_has(&agent, "tool_search"));
    assert_declared_eq_gate(&agent);
}

struct CompactExposureStub {
    name: &'static str,
    desc: &'static str,
    exposure: crate::tools::ToolExposure,
}

#[async_trait::async_trait]
impl crate::tools::Tool for CompactExposureStub {
    fn name(&self) -> &str {
        self.name
    }
    fn desc(&self) -> &str {
        self.desc
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"q": {"type": "string"}}})
    }
    fn exposure(&self) -> crate::tools::ToolExposure {
        self.exposure
    }
    async fn exec(
        &self,
        _args: serde_json::Value,
        _ctx: crate::tools::ToolExecCtx<'_>,
    ) -> crate::types::Result<crate::types::ToolOutput> {
        Ok(crate::types::ToolOutput::text("ok"))
    }
}

fn msg_with_unlock_meta(
    mut m: crate::types::Message,
    names: &[&str],
) -> std::sync::Arc<crate::types::Message> {
    let list: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
    m.metadata = Some(std::collections::HashMap::from([(
        crate::types::TOOL_ADDITIONS_META_KEY.to_string(),
        serde_json::to_string(&list).unwrap(),
    )]));
    std::sync::Arc::new(m)
}

#[tokio::test]
async fn manual_full_compact_sanitizes_orphan_meta_unlocks() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::compactor::Compactor;
    use crate::config::ModelProvider;
    use crate::provider::test_support::{spawn_mock_server, sse_response};
    use crate::provider::{ModelConfig, ToolSupportConfig};
    use crate::tools::exposure::unlocked_tool_names;
    use crate::tools::{ToolExposure, ToolFlags};
    use crate::types::{Message, MessageId, Role, SessionId, ToolCall};
    use std::collections::BTreeSet;
    use std::sync::Arc;

    const SUMMARY_SSE: &str = concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Summary: clean\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let srv = spawn_mock_server(|_, _| sse_response(SUMMARY_SSE)).await;

    let mut models = std::collections::BTreeMap::new();
    models.insert(
        "test".to_string(),
        ModelConfig {
            name: "test".to_string(),
            provider: ModelProvider::OpenAI,
            model_id: "stub-model".to_string(),
            endpoint: format!("{}/v1", srv.endpoint),
            api_key: "stub-key".to_string(),
            context_window: 100_000,
            tool_support: ToolSupportConfig::None,
            ..Default::default()
        },
    );
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        Some(Compactor::new(0.9, 2, 5)),
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    ));

    let mut search_call = Message::assistant("searching");
    search_call.tool_calls = Some(vec![ToolCall {
        id: "c_search".to_string(),
        name: "tool_search".to_string(),
        arguments: serde_json::json!({"query": "keep"}),
        signature: None,
    }]);
    let search_tr = msg_with_unlock_meta(
        Message::tool_result(MessageId::new(), "c_search", "loaded keep"),
        &["mcp__srv__keep"],
    );
    let orphan_tr = msg_with_unlock_meta(
        Message::tool_result(MessageId::new(), "c_orphan_none", "orphan"),
        &["mcp__srv__orphan"],
    );
    let history = vec![
        Arc::new(Message::user("old task")),
        Arc::new(search_call),
        search_tr,
        orphan_tr,
        Arc::new(Message::assistant("old answer")),
        Arc::new(Message::user("recent 1")),
        Arc::new(Message::assistant("recent 2")),
    ];

    let tmp = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs::new(
        "test",
        SessionId::new().to_string(),
        Arc::new(crate::comms::Mailbox::new()),
        tmp.path(),
    )
    .with_tool_flags(ToolFlags::new(false))
    .with_defer_tools(vec!["mcp__srv__*".to_string()])
    .with_arc_history(history);
    let mut agent = Agent::new(&shared, args).await;
    for name in ["mcp__srv__keep", "mcp__srv__orphan"] {
        agent.tool_registry.register(CompactExposureStub {
            name,
            desc: "deferred stub",
            exposure: ToolExposure::Deferred,
        });
    }
    assert!(
        agent
            .current_declared_tools()
            .iter()
            .any(|d| d.name == "mcp__srv__orphan"),
        "pre-sanitize fold wrongly unlocks orphan tool"
    );

    let clean_msgs =
        crate::agent::MessageBuffer::sanitized_model_messages(agent.message_buffer.messages());
    let expected_unlocked = unlocked_tool_names(clean_msgs.iter().map(|m| m.as_ref()));
    assert_eq!(
        expected_unlocked,
        BTreeSet::from(["mcp__srv__keep".to_string()])
    );

    agent
        .force_full_compact(crate::hook::CompactTrigger::Manual)
        .await
        .expect("manual full compact succeeds");

    assert_eq!(srv.call_count(), 1, "summary generated once");
    let captured = srv.captured();
    assert!(
        !captured[0].body.to_string().contains("mcp__srv__orphan"),
        "summary request must not contain orphan unlock anchor"
    );

    let post_msgs = agent.message_buffer.messages();
    assert!(post_msgs
        .iter()
        .all(|m| m.tool_call_id.as_deref() != Some("c_orphan_none")));
    let post_unlocked = unlocked_tool_names(post_msgs.iter().map(|m| m.as_ref()));
    assert_eq!(post_unlocked, expected_unlocked);

    let decls = agent.current_declared_tools();
    let declared: Vec<&str> = decls.iter().map(|d| d.name.as_str()).collect();
    assert!(declared.contains(&"mcp__srv__keep"));
    assert!(declared.contains(&"tool_search"));
    assert!(!declared.contains(&"mcp__srv__orphan"));
    assert!(post_msgs.iter().any(|m| m.role == Role::System));
}

#[allow(clippy::cast_precision_loss)]
#[tokio::test]
async fn micro_early_return_auto_compact_sanitizes_orphan_meta_first() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::compactor::Compactor;
    use crate::provider::{ModelConfig, ModelStream, Provider, ProviderError};
    use crate::tools::exposure::unlocked_tool_names;
    use crate::tools::{ToolExposure, ToolFlags};
    use crate::types::{Message, MessageId, SessionId, ToolCall, ToolDefinition};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountingProvider(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl Provider for CountingProvider {
        async fn stream(
            &self,
            _messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            _config: &ModelConfig,
        ) -> std::result::Result<ModelStream, ProviderError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(ProviderError::Config(
                "summary model must not be called".into(),
            ))
        }
        fn name(&self) -> &'static str {
            "counting-stub"
        }
    }

    let mut search_or_first = Message::assistant("reading");
    search_or_first.tool_calls = Some(vec![ToolCall {
        id: "c_read".to_string(),
        name: "read".to_string(),
        arguments: serde_json::json!({}),
        signature: None,
    }]);
    let big_tool = Message::tool_result(MessageId::new(), "c_read", "x".repeat(40_000));
    let orphan = msg_with_unlock_meta(
        Message::tool_result(MessageId::new(), "c_orphan_none", "y".repeat(4_000)),
        &["mcp__srv__orphan"],
    );
    let keep_anchor = msg_with_unlock_meta(Message::user("keep anchor"), &["mcp__srv__keep"]);
    let history = vec![
        Arc::new(Message::user("start")),
        Arc::new(search_or_first),
        Arc::new(big_tool),
        orphan,
        keep_anchor,
        Arc::new(Message::user("recent a")),
        Arc::new(Message::assistant("recent b")),
        Arc::new(Message::user("recent c")),
        Arc::new(Message::assistant("recent d")),
    ];
    let model_config = ModelConfig {
        context_window: 200_000,
        ..Default::default()
    };
    let tmp = tempfile::tempdir().unwrap();

    // Spawn without compactor to measure exact declared tools for threshold sizing.
    let probe_shared = Arc::new(AgentShared::new(
        std::sync::Arc::new(std::collections::BTreeMap::new()),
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
    let probe_args = AgentSpawnArgs::new(
        "test",
        SessionId::new().to_string(),
        Arc::new(crate::comms::Mailbox::new()),
        tmp.path(),
    )
    .with_tool_flags(ToolFlags::new(false))
    .with_defer_tools(vec!["mcp__srv__*".to_string()])
    .with_arc_history(history.clone());
    let mut probe_agent = Agent::new(&probe_shared, probe_args).await;
    probe_agent.tool_registry.register(CompactExposureStub {
        name: "mcp__srv__keep",
        desc: "deferred keep tool",
        exposure: ToolExposure::Deferred,
    });
    let clean_msgs = crate::agent::MessageBuffer::sanitized_model_messages(
        probe_agent.message_buffer.messages(),
    );
    let tools = probe_agent
        .tool_exposure_policy
        .declared_definitions_for_messages(&probe_agent.tool_registry, &clean_msgs);
    let base_comp = Compactor::new(0.5, 5, 1);
    let micro_msgs = base_comp
        .micro_compact(&clean_msgs)
        .expect("micro compacts old tool result");
    let est_before = crate::utils::tokens::estimate_request_input_tokens(&clean_msgs, &tools);
    let est_after = crate::utils::tokens::estimate_request_input_tokens(&micro_msgs, &tools);
    assert!(
        est_after + 1_000 < est_before,
        "est_after={est_after} est_before={est_before}"
    );
    let target_threshold = u32::midpoint(est_after, est_before);
    let ratio = target_threshold as f32 / model_config.context_window as f32;
    let mut compactor = Compactor::new(ratio, 5, 1);
    compactor.micro_compact_enabled = true;
    let threshold = compactor.threshold(&model_config);
    assert!(
        threshold > est_after && threshold <= est_before,
        "threshold={threshold} must sit in ({est_after}, {est_before}]"
    );

    let shared = Arc::new(AgentShared::new(
        std::sync::Arc::new(std::collections::BTreeMap::new()),
        "test".to_string(),
        None,
        Some(compactor),
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    ));
    let args = AgentSpawnArgs::new(
        "test",
        SessionId::new().to_string(),
        Arc::new(crate::comms::Mailbox::new()),
        tmp.path(),
    )
    .with_tool_flags(ToolFlags::new(false))
    .with_defer_tools(vec!["mcp__srv__*".to_string()])
    .with_arc_history(history);
    let mut agent = Agent::new(&shared, args).await;
    agent.tool_registry.register(CompactExposureStub {
        name: "mcp__srv__keep",
        desc: "deferred keep tool",
        exposure: ToolExposure::Deferred,
    });
    let pre_clean =
        crate::agent::MessageBuffer::sanitized_model_messages(agent.message_buffer.messages());
    let pre_clean_fold = unlocked_tool_names(pre_clean.iter().map(|m| m.as_ref()));
    assert_eq!(
        pre_clean_fold,
        BTreeSet::from(["mcp__srv__keep".to_string()])
    );
    let raw_fold = unlocked_tool_names(agent.message_buffer.messages().iter().map(|m| m.as_ref()));
    assert!(raw_fold.contains("mcp__srv__orphan"));

    let calls = Arc::new(AtomicUsize::new(0));
    let provider: Arc<dyn Provider> = Arc::new(CountingProvider(Arc::clone(&calls)));
    let compacted = agent
        .maybe_compact_messages(&provider, &model_config)
        .await
        .unwrap();
    assert!(compacted, "micro early-return must apply compaction");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "micro sufficient: summary model not called"
    );

    let post_msgs = agent.message_buffer.messages();
    assert!(post_msgs
        .iter()
        .all(|m| m.tool_call_id.as_deref() != Some("c_orphan_none")));
    assert!(post_msgs.iter().any(|m| m
        .text_content()
        .contains("[Old tool result content cleared]")));
    let post_fold = unlocked_tool_names(post_msgs.iter().map(|m| m.as_ref()));
    assert_eq!(post_fold, pre_clean_fold);
}

struct MutableToolCatalog(std::sync::Mutex<Vec<std::sync::Arc<dyn crate::tools::Tool>>>);

impl crate::tools::ToolCatalog for MutableToolCatalog {
    fn catalog_tools(&self) -> Vec<std::sync::Arc<dyn crate::tools::Tool>> {
        self.0.lock().unwrap().clone()
    }
    fn has_deferred_tools(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.exposure() == crate::tools::ToolExposure::Deferred)
    }
}

#[tokio::test]
async fn hot_added_deferred_tools_self_heal_tool_search_registration() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::tools::exposure::unlocked_tool_names;
    use crate::tools::tool_search::{ToolSearchContext, TOOL_SEARCH_TOOL_NAME};
    use crate::tools::{ToolCatalog, ToolExecCtx, ToolExposure, ToolFlags};
    use crate::types::{Message, MessageId, SessionId, TOOL_ADDITIONS_META_KEY};
    use std::collections::BTreeSet;
    use std::sync::Arc;

    let catalog = Arc::new(MutableToolCatalog(std::sync::Mutex::new(Vec::new())));
    let sources: Vec<Arc<dyn ToolCatalog>> = vec![catalog.clone()];
    let shared = Arc::new(
        AgentShared::new(
            Arc::new(std::collections::BTreeMap::new()),
            "test".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .with_tool_catalogs(sources),
    );
    let tmp = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs::new(
        "test",
        SessionId::new().to_string(),
        Arc::new(crate::comms::Mailbox::new()),
        tmp.path(),
    )
    .with_tool_flags(ToolFlags::new(false));
    let mut agent = Agent::new(&shared, args).await;
    assert!(!agent.tool_registry.has(TOOL_SEARCH_TOOL_NAME));

    // Hot reload adds a deferred tool to the live catalog.
    catalog
        .0
        .lock()
        .unwrap()
        .push(Arc::new(CompactExposureStub {
            name: "mcp__late__echo",
            desc: "late banana keyword echo tool",
            exposure: ToolExposure::Deferred,
        }));

    // maybe_compact_messages runs sanitize + sync_dynamic_tools before declaration computation.
    let provider: Arc<dyn crate::provider::Provider> = Arc::new(crate::provider::NoKeyProvider);
    assert!(!agent
        .maybe_compact_messages(&provider, &ModelConfig::default())
        .await
        .unwrap());
    assert!(agent.tool_registry.has(TOOL_SEARCH_TOOL_NAME));
    let decls_now = agent.current_declared_tools();
    let declared_now: Vec<&str> = decls_now.iter().map(|d| d.name.as_str()).collect();
    assert!(declared_now.contains(&TOOL_SEARCH_TOOL_NAME));
    assert!(!declared_now.contains(&"mcp__late__echo"));

    // tool_search finds the hot-added tool and unlocks it on the next turn.
    let ts = agent.tool_registry.get(TOOL_SEARCH_TOOL_NAME).unwrap();
    let mut exec_ctx = ToolExecCtx::new("call_ts_late", tmp.path(), "sess_late");
    exec_ctx.tool_search_context = Some(Arc::new(ToolSearchContext {
        registry: agent.tool_registry.clone(),
        unlocked: BTreeSet::new(),
    }));
    let out = ts
        .exec(serde_json::json!({"query": "banana"}), exec_ctx)
        .await
        .unwrap();
    assert!(out.success(), "{}", out.text_content());
    assert!(
        out.text_content().contains("mcp__late__echo"),
        "{}",
        out.text_content()
    );

    let mut tr = Message::tool_result(MessageId::new(), "call_ts_late", out.text_content());
    tr.metadata = out.metadata.clone();
    assert!(tr
        .metadata
        .as_ref()
        .unwrap()
        .contains_key(TOOL_ADDITIONS_META_KEY));
    let msgs = [tr];
    let unlocked = unlocked_tool_names(msgs.iter());
    assert!(unlocked.contains("mcp__late__echo"));
    let defs = agent
        .tool_exposure_policy
        .declared_definitions(&agent.tool_registry, &unlocked);
    assert!(defs.iter().any(|d| d.name == "mcp__late__echo"));
}

#[tokio::test]
async fn hot_added_deferred_tools_do_not_register_blocked_tool_search() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::tools::{ToolCatalog, ToolExposure, ToolFlags};
    use crate::types::SessionId;
    use std::sync::Arc;

    let catalog = Arc::new(MutableToolCatalog(std::sync::Mutex::new(Vec::new())));
    let sources: Vec<Arc<dyn ToolCatalog>> = vec![catalog.clone()];
    let shared = Arc::new(
        AgentShared::new(
            Arc::new(std::collections::BTreeMap::new()),
            "test".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .with_tool_catalogs(sources),
    );
    let tmp = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs::new(
        "test",
        SessionId::new().to_string(),
        Arc::new(crate::comms::Mailbox::new()),
        tmp.path(),
    )
    .with_tool_flags(ToolFlags::new(false))
    .with_tool_blocklist(vec!["tool_search".to_string()]);
    let mut agent = Agent::new(&shared, args).await;
    assert!(!agent.tool_registry.has("tool_search"));

    catalog
        .0
        .lock()
        .unwrap()
        .push(Arc::new(CompactExposureStub {
            name: "mcp__late__echo",
            desc: "late banana keyword echo tool",
            exposure: ToolExposure::Deferred,
        }));
    agent.sync_dynamic_tools();
    assert!(agent.tool_registry.has("mcp__late__echo"));
    assert!(!agent.tool_registry.has("tool_search"));
}

mod release_defer_lifecycle_tests {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::config::ModelProvider;
    use crate::provider::tool_mode::{resolve_tool_wire_mode, ToolSupportConfig, ToolWireMode};
    use crate::provider::ModelConfig;
    use crate::tools::{Tool, ToolCatalog, ToolNamespace};
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    struct StubCatalog {
        ns: String,
        deferred: bool,
    }

    impl ToolCatalog for StubCatalog {
        fn catalog_tools(&self) -> Vec<Arc<dyn Tool>> {
            Vec::new()
        }
        fn has_deferred_tools(&self) -> bool {
            self.deferred
        }
        fn static_namespaces(&self) -> Vec<ToolNamespace> {
            vec![ToolNamespace {
                name: self.ns.clone(),
                description: Some(format!("tools of {}", self.ns)),
            }]
        }
    }

    fn spawn_args(session_id: &SessionId, workdir: &std::path::Path) -> AgentSpawnArgs {
        let mut args = AgentSpawnArgs::new(
            "base prompt",
            session_id.0.clone(),
            Arc::new(crate::comms::Mailbox::new()),
            workdir.to_path_buf(),
        );
        args.tool_flags = crate::tools::ToolFlags::new(false);
        args
    }

    fn build_shared(
        model: ModelConfig,
        catalogs: Vec<Arc<dyn ToolCatalog>>,
        data_dir: &std::path::Path,
    ) -> Arc<AgentShared> {
        let key = "m1".to_string();
        let mut models = BTreeMap::new();
        models.insert(key.clone(), model);
        let mut shared = AgentShared::with_data_dir(
            crate::config::test_store(Arc::new(models), &key),
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            data_dir.to_path_buf(),
        );
        shared.tool_catalogs = catalogs;
        Arc::new(shared)
    }

    fn system_prompt_of(agent: &Agent) -> String {
        agent.message_buffer.messages()[0]
            .content
            .iter()
            .find_map(|b| match b {
                crate::types::ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn agent_resolve_model_gates_auto_tool_support_on_defer_active() {
        let data_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let cases = [
            (
                ModelProvider::OpenAIResponse,
                "https://api.openai.com/v1",
                "gpt-5.6-sol",
                ToolWireMode::AdditionalTools,
            ),
            (
                ModelProvider::Anthropic,
                "https://api.anthropic.com",
                "claude-sonnet-5-5",
                ToolWireMode::InlineTools,
            ),
        ];
        for (provider, endpoint, model_id, expected_wire) in cases {
            let model = ModelConfig {
                provider,
                endpoint: endpoint.to_string(),
                model_id: model_id.to_string(),
                api_key: "dummy-test-key".to_string(),
                tool_support: ToolSupportConfig::Auto,
                ..ModelConfig::default()
            };
            let model_template = model.clone();
            let shared = build_shared(model, Vec::new(), data_dir.path());

            // No defer_tools, no deferred MCP catalog: Auto resolves to None.
            let mut plain_agent =
                Agent::new(&shared, spawn_args(&SessionId::new(), work_dir.path())).await;
            let (_, cfg) = plain_agent.resolve_model().await.unwrap();
            assert_eq!(cfg.tool_support, ToolSupportConfig::None);
            assert_eq!(resolve_tool_wire_mode(&cfg), ToolWireMode::TopLevel);

            // defer_tools non-empty (or deferred catalog) -> Auto kept.
            let mut args = spawn_args(&SessionId::new(), work_dir.path());
            args.defer_tools = vec!["mcp__*".to_string()];
            let mut defer_agent = Agent::new(&shared, args).await;
            let (_, cfg) = defer_agent.resolve_model().await.unwrap();
            assert_eq!(cfg.tool_support, ToolSupportConfig::Auto);
            assert_eq!(resolve_tool_wire_mode(&cfg), expected_wire);

            // Deferred MCP catalog alone also activates defer.
            let shared_cat = build_shared(
                model_template.clone(),
                vec![Arc::new(StubCatalog {
                    ns: "mcp__files".to_string(),
                    deferred: true,
                })],
                data_dir.path(),
            );
            let mut cat_agent =
                Agent::new(&shared_cat, spawn_args(&SessionId::new(), work_dir.path())).await;
            let (_, cfg) = cat_agent.resolve_model().await.unwrap();
            assert_eq!(cfg.tool_support, ToolSupportConfig::Auto);

            // Explicit tool_support is respected even without defer.
            let explicit = ModelConfig {
                tool_support: ToolSupportConfig::AdditionalTools,
                ..ModelConfig {
                    provider: ModelProvider::OpenAIResponse,
                    endpoint: "https://api.openai.com/v1".to_string(),
                    model_id: "gpt-5.6-sol".to_string(),
                    api_key: "dummy-test-key".to_string(),
                    tool_support: ToolSupportConfig::Auto,
                    ..ModelConfig::default()
                }
            };
            let explicit_shared = build_shared(explicit, Vec::new(), data_dir.path());
            let mut explicit_agent = Agent::new(
                &explicit_shared,
                spawn_args(&SessionId::new(), work_dir.path()),
            )
            .await;
            let (_, cfg) = explicit_agent.resolve_model().await.unwrap();
            assert_eq!(cfg.tool_support, ToolSupportConfig::AdditionalTools);
            assert_eq!(resolve_tool_wire_mode(&cfg), ToolWireMode::AdditionalTools);
        }
    }

    #[tokio::test]
    async fn policy_and_namespaces_snapshot_per_agent_instance() {
        let data_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let model = ModelConfig {
            provider: ModelProvider::OpenAI,
            endpoint: "http://127.0.0.1:9/v1".to_string(),
            model_id: "plain-model".to_string(),
            tool_support: ToolSupportConfig::None,
            ..ModelConfig::default()
        };
        let shared = build_shared(
            model,
            vec![Arc::new(StubCatalog {
                ns: "mcp__one".to_string(),
                deferred: true,
            })],
            data_dir.path(),
        );
        let sid = SessionId::new();

        let mut args1 = spawn_args(&sid, work_dir.path());
        args1.tool_blocklist = vec!["^shell$".to_string()];
        let agent1 = Agent::new(&shared, args1).await;
        assert!(agent1.tool_exposure_policy.is_blocked("shell"));
        assert!(system_prompt_of(&agent1).contains("mcp__one"));

        // Simulate hot reload + respawn of the same session with updated config.
        let shared2 = build_shared(
            plain_model(),
            vec![Arc::new(StubCatalog {
                ns: "mcp__two".to_string(),
                deferred: true,
            })],
            data_dir.path(),
        );
        let mut args2 = spawn_args(&sid, work_dir.path());
        args2.tool_blocklist = Vec::new();
        let agent2 = Agent::new(&shared2, args2).await;
        assert!(!agent2.tool_exposure_policy.is_blocked("shell"));
        assert!(system_prompt_of(&agent2).contains("mcp__two"));
        assert!(!system_prompt_of(&agent2).contains("mcp__one"));

        // Alive agent1 keeps its original policy and prompt snapshot.
        assert!(agent1.tool_exposure_policy.is_blocked("shell"));
        assert!(system_prompt_of(&agent1).contains("mcp__one"));
        assert!(!system_prompt_of(&agent1).contains("mcp__two"));

        fn plain_model() -> ModelConfig {
            ModelConfig {
                provider: ModelProvider::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".to_string(),
                model_id: "plain-model".to_string(),
                tool_support: ToolSupportConfig::None,
                ..ModelConfig::default()
            }
        }
    }
}

/// Spawn-time fixed session messages: the buffer must start with
/// [system, env(user, marked), skills(user, marked)] — fresh on new spawns,
/// refreshed in place on resume (no duplicates), inserted ahead of
/// pre-change/compacted histories.
#[tokio::test]
async fn spawn_orders_fixed_session_messages_after_system() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::storage::UsageStore;
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let usage_store: Arc<dyn UsageStore> = Arc::new(crate::storage::SqliteUsageStore::new(pool));

    let model_config = ModelConfig {
        name: "test".to_string(),
        model_id: "test-id".to_string(),
        ..ModelConfig::default()
    };
    let mut models = BTreeMap::new();
    models.insert("test".to_string(), model_config.clone());
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        None,
        Some(usage_store),
        None,
        Vec::new(),
        None,
    ));

    let spawn = |history: Vec<Arc<crate::types::Message>>| {
        let shared = Arc::clone(&shared);
        let session_id = SessionId::new().to_string();
        let dir = tempfile::tempdir().unwrap();
        let args = AgentSpawnArgs {
            defer_tools: Vec::new(),
            base_prompt: "test".to_string(),
            skills: Vec::new(),
            history,
            session_id,
            parent_session_id: None,
            max_iterations: 1,
            tool_loop_guard: crate::agent::LoopGuard::default(),
            working_dir: dir.path().to_path_buf(),
            cancel_token: None,
            tool_flags: crate::tools::ToolFlags::new(false),
            tool_blocklist: Vec::new(),
            max_tool_output_length: 1024,
            mailbox: Arc::new(crate::comms::Mailbox::new()),
            input_bus: None,
            ext_tools: Vec::new(),
            project_instruction: None,
        };
        async move { (Agent::new(&shared, args).await, dir) }
    };

    // Fresh spawn: system + env + skills.
    let (agent, _dir) = spawn(Vec::new()).await;
    let msgs = agent.message_buffer.messages();
    assert_eq!(msgs.len(), 3, "fresh spawn: [system, env, skills]");
    assert_eq!(msgs[0].role, crate::types::Role::System);
    assert!(crate::prompt::is_session_env_message(&msgs[1]));
    assert!(crate::prompt::is_session_skills_message(&msgs[2]));
    assert!(
        !msgs[0]
            .content
            .first()
            .and_then(|c| c.as_text())
            .is_some_and(|t| t.contains("# Environment") || t.contains("# Skills")),
        "static SP carries no env/skills sections"
    );

    // Resume with marked messages (stored pair + one user turn): refreshed
    // in place, no duplicate.
    let stored_env = Arc::new(crate::types::Message::user(format!(
        "{}\n# Environment\nDate: 2000-01-01",
        crate::prompt::SESSION_ENV_MARKER
    )));
    let stored_skills = Arc::new(crate::types::Message::user(format!(
        "{}\n# Skills",
        crate::prompt::SESSION_SKILLS_MARKER
    )));
    let (agent, _dir) = spawn(vec![
        Arc::clone(&stored_env),
        Arc::clone(&stored_skills),
        Arc::new(crate::types::Message::user("earlier question")),
    ])
    .await;
    let msgs = agent.message_buffer.messages();
    assert_eq!(msgs.len(), 4, "resume: system + refreshed pair + history");
    assert_eq!(msgs[0].role, crate::types::Role::System);
    assert!(crate::prompt::is_session_env_message(&msgs[1]));
    assert!(crate::prompt::is_session_skills_message(&msgs[2]));
    assert!(
        !msgs[1]
            .content
            .first()
            .and_then(|c| c.as_text())
            .is_some_and(|t| t.contains("2000-01-01")),
        "stale env replaced with fresh content"
    );

    // Pre-change history (no markers): pair inserted ahead of content.
    let (agent, _dir) = spawn(vec![Arc::new(crate::types::Message::user("old question"))]).await;
    let msgs = agent.message_buffer.messages();
    assert_eq!(msgs.len(), 4);
    assert!(crate::prompt::is_session_env_message(&msgs[1]));
    assert!(crate::prompt::is_session_skills_message(&msgs[2]));
    assert_eq!(
        msgs[3].content,
        crate::types::Message::user("old question").content
    );
}

/// Compaction must not strip the fixed session messages: after a full
/// compact the buffer keeps [system, env, skills] ahead of the summary —
/// otherwise the model loses its environment/skills index for the rest of
/// the run (pre-change these lived inside the system message and survived).
#[tokio::test]
async fn compact_keeps_fixed_session_messages() {
    use crate::agent::{Agent, AgentShared, AgentSpawnArgs};
    use crate::provider::ModelConfig;
    use crate::storage::UsageStore;
    use crate::types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let usage_store: Arc<dyn UsageStore> = Arc::new(crate::storage::SqliteUsageStore::new(pool));
    let model_config = ModelConfig {
        name: "test".to_string(),
        model_id: "test-id".to_string(),
        ..ModelConfig::default()
    };
    let mut models = BTreeMap::new();
    models.insert("test".to_string(), model_config);
    let shared = Arc::new(AgentShared::new(
        Arc::new(models),
        "test".to_string(),
        None,
        None,
        None,
        None,
        Some(usage_store),
        None,
        Vec::new(),
        None,
    ));
    let dir = tempfile::tempdir().unwrap();
    let args = AgentSpawnArgs {
        defer_tools: Vec::new(),
        base_prompt: "test".to_string(),
        skills: Vec::new(),
        history: vec![
            Arc::new(crate::types::Message::user("q1")),
            Arc::new(crate::types::Message::assistant("a1")),
        ],
        session_id: SessionId::new().to_string(),
        parent_session_id: None,
        max_iterations: 1,
        tool_loop_guard: crate::agent::LoopGuard::default(),
        working_dir: dir.path().to_path_buf(),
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
    // Sanity: [system, env, skills, q1, a1].
    assert_eq!(agent.message_buffer.len(), 5);

    let summary = Arc::new(crate::types::Message::user(
        "[conversation summary] q1 -> a1",
    ));
    assert!(agent.apply_compacted_messages(vec![summary]).await);

    let msgs = agent.message_buffer.messages();
    assert_eq!(
        msgs.len(),
        4,
        "[system, env, skills, summary] — fixtures survive compaction"
    );
    assert_eq!(msgs[0].role, crate::types::Role::System);
    assert!(
        crate::prompt::is_session_env_message(&msgs[1]),
        "env fixture survives compaction"
    );
    assert!(
        crate::prompt::is_session_skills_message(&msgs[2]),
        "skills fixture survives compaction"
    );
    assert_eq!(
        msgs[3].content,
        crate::types::Message::user("[conversation summary] q1 -> a1").content
    );
}
