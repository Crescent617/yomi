use crate::permission::Level;
use crate::types::{EventId, MessageId, SessionId, ToolOutputBlock};
use serde::{Deserialize, Serialize};

/// Event envelope for wire transmission, includes session ID and event ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub session_id: SessionId,
    pub event_id: EventId,
    pub event: Event,
}

impl Envelope {
    /// Create a new envelope with a fresh monotonic event ID.
    pub fn new(session_id: SessionId, event: Event) -> Self {
        Self {
            session_id,
            event_id: EventId::new(),
            event,
        }
    }
}

/// Top-level event wrapper — modular design prevents enum explosion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    User(UserEvent),
    Agent(AgentEvent),
    Internal(InternalEvent),
    Model(ModelEvent),
    Tool(ToolEvent),
    Btw(BtwEvent),
}

/// Ephemeral side-question (`/btw`) stream: one `request_id` per question,
/// Start → Delta* → Done, nothing persisted. Clients render only the
/// `request_id` they initiated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum BtwEvent {
    Start {
        request_id: crate::types::BtwId,
    },
    Delta {
        request_id: crate::types::BtwId,
        text: String,
    },
    Done {
        request_id: crate::types::BtwId,
        reason: BtwEndReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum BtwEndReason {
    /// Normal completion (text answer, possibly alongside ignored `tool_use`)
    Stop,
    /// Model emitted only `tool_use` and no text — nothing executable by
    /// design; clients show the "needs a real prompt" fallback.
    ToolUse,
    /// Superseded by a newer btw for the same session
    Replaced,
    /// Session cancelled / agent exited mid-answer
    Cancelled,
    /// Provider or request-resolution failure
    Error(String),
}

/// Control command from TUI to kernel
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Cancel current operation
    Cancel,
    /// Response to a permission request
    Response {
        req_id: String,
        approved: bool,
        remember: bool,
    },
    /// Response to an `ask_user` question
    AskUserResponse {
        req_id: String,
        answers: Vec<(String, String)>,
    },
    /// Set permission level (for YOLO mode toggle)
    SetLevel(Level),
    /// Force message compaction
    Compact,
    /// Rewind to a specific checkpoint
    Rewind {
        message_id: crate::types::MessageId,
        target: crate::checkpoint::RewindTarget,
    },
    /// Send a steer message to be injected before the next streaming turn
    Steer {
        content: Vec<crate::types::ContentBlock>,
    },
    /// Trigger the agent to continue from idle to streaming without new user input
    Continue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum UserEvent {
    /// User message with multi-modal content blocks
    Message {
        message_id: MessageId,
        content: Vec<crate::types::ContentBlock>,
    },
    /// User instruction injected while the agent is already running.
    Steer {
        message_id: MessageId,
        content: Vec<crate::types::ContentBlock>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum AgentEvent {
    /// Agent lifecycle state change (business-level)
    Lifecycle { state: AgentStatus },
    /// Agent internal state machine change (Idle, Streaming, `ExecutingTool`, Compacting, Closed)
    StateChanged { state: crate::agent::AgentState },
    /// Permission request for tool execution approval
    PermissionRequest {
        req_id: String, // independent request ID (not tool_call_id, guarantees uniqueness)
        session_id: String,
        tool_id: String,
        tool_name: String,
        tool_args: String, // tool arguments (for display, e.g. Bash command)
        tool_level: String,
        reason: String,
    },
    /// The user answered an `ask_user` question
    AskUserQuestion {
        req_id: String,
        session_id: String,
        questions: Vec<crate::tools::ask_user::AskQuestion>,
    },
    /// Permission request acknowledged (response received or timeout)
    PermissionAck { req_id: String },
    /// Ask user request acknowledged (response received or timeout)
    AskUserAck { req_id: String },
    Error {
        /// Phase where the error occurred
        phase: ErrorPhase,
        /// Error details
        error: String,
        /// Whether the error is recoverable (will be retried)
        is_recoverable: bool,
    },
    /// Currently retrying
    Retrying {
        attempt: u32,
        max_attempts: u32,
        reason: String,
        /// Delay before the retry fires (for UI delay display).
        #[serde(default)]
        wait_ms: u64,
    },
    /// Messages for a session have been replaced (e.g. after /undo or /clear).
    /// UI should reload messages from store.
    MessageReplaced { session_id: SessionId },
    /// Mailbox contents changed (enqueue / consume / remove / clear).
    /// Frontends should refresh their mailbox view; the counts double as
    /// a pending badge. `queued` = normal-queue length (user messages +
    /// transient control inputs).
    MailboxChanged { steer: usize, queued: usize },
}

/// Internal kernel events for persistence and state management.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum InternalEvent {
    /// A new message was added to the conversation history.
    /// Consumers (e.g. conductor) should persist this to storage.
    MessageAdded {
        message: std::sync::Arc<crate::types::Message>,
    },
    /// Messages were replaced (e.g. compaction or /clear).
    /// Consumers should replace the full persisted history.
    MessageReplaced {
        messages: Vec<std::sync::Arc<crate::types::Message>>,
    },
}

/// Agent lifecycle state change (business-level, distinct from internal `AgentState`)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum AgentStatus {
    /// Agent started running
    Running,
    /// Agent stopped (includes various end reasons)
    Stopped {
        reason: StopReason,
        /// 触发本 turn 的输入来源（`AgentInput::User` 或空闲起轮 `Steer` 的
        /// `origin` 原样带回，消费后清空）：异步发起方按身份对账，无需按 session 时序猜。
        #[serde(default)]
        origin: Option<crate::types::InputOrigin>,
    },
}

/// Reasons why the Agent stopped
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum StopReason {
    /// Normal completion of a step
    Completed {
        /// Finish reason from the API (e.g. `MaxTokens`, `ContentFilter`)
        finish_reason: Option<crate::types::FinishReason>,
    },
    /// User cancelled
    Cancelled {
        /// Name of the cancelled operation (e.g. "streaming", "compaction")
        operation: Option<String>,
    },
    /// Kernel shutdown interrupted the run (daemon stop/restart) —
    /// distinct from a user-initiated cancel.
    Shutdown,
    /// Execution failed
    Failed { error: String },
    /// Reached maximum iterations
    MaxIterations { reached: usize },
    /// 工具调用死循环熔断：同一调用（参数与结果均相同）连续重复
    /// `count` 次，由循环哨兵结束 turn。
    ToolLoop { tool: String, count: usize },
}

/// Agent execution phase, used for error reporting
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorPhase {
    Streaming,
    ToolExecution,
    Compaction,
    Idle,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum ModelEvent {
    Request {
        message_id: MessageId,
        message_count: usize,
    },
    /// Content chunk (text or thinking)
    Chunk {
        message_id: MessageId,
        content: ContentChunk,
    },
    /// Incremental tool call update (for UI feedback during argument streaming)
    /// Only contains the newly added fragment, not the accumulated arguments.
    ToolCallDelta {
        message_id: MessageId,
        tool_id: String,
        tool_name: String,
        /// Newly added argument fragment (delta), not the full accumulated string
        arguments_delta: String,
    },
    /// Model response fully assembled with all content blocks.
    /// For consumers that need the complete message (e.g. channel reply),
    /// not incremental chunks.
    End {
        message_id: MessageId,
        content: Vec<crate::types::ContentBlock>,
    },
    Fallback {
        message_id: MessageId,
        from: String,
        to: String,
    },
    /// Token usage update from provider
    TokenUsage {
        message_id: MessageId,
        prompt_tokens: u32,
        completion_tokens: u32,
        total_tokens: u32,
        /// Context window size (max tokens)
        context_window: u32,
    },
    /// Context compaction in progress
    Compacting { active: bool },
    /// Context compaction finished (manual or automatic), carrying the
    /// outcome ("Compacted N messages" / failure reason). Always follows
    /// `Compacting { active: false }`. Standalone compacts (manual
    /// `/compact` outside a run) settle their status card on this event;
    /// mid-run auto-compacts ride the live run's card and are settled by
    /// the run's `Stopped`.
    Compacted { summary: String, is_error: bool },
}

/// Content chunk for streaming
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum ContentChunk {
    Text(String),
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    RedactedThinking,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum ToolEvent {
    Start {
        message_id: MessageId,
        tool_id: String,
        tool_name: String,
        arguments: Option<String>,
        /// Nested call origin: set when this call was issued from inside
        /// another tool's script (via `yomi tool call`), value = the outer
        /// call's id. Plain agent-issued calls leave it `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
    Metadata {
        message_id: MessageId,
        tool_id: String,
        metadata: std::collections::HashMap<String, String>,
    },
    End {
        message_id: MessageId,
        tool_id: String,
        tool_name: String,
        /// Content blocks for multimodal support (text, images, etc.)
        content_blocks: Vec<ToolOutputBlock>,
        elapsed_ms: u64,
        /// Whether this output represents an error
        is_error: bool,
        /// See [`ToolEvent::Start::parent_tool_call_id`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
}

/// Format a [`AgentEvent::Retrying`] wait for display (`"in 34s"`).
/// Returns `None` when the event carries no wait (events emitted before
/// `wait_ms` existed default to 0). Shared by the channel status card and
/// the TUI status bar so the two never drift.
#[must_use]
pub fn format_retry_delay(wait_ms: u64) -> Option<String> {
    (wait_ms > 0).then(|| format!("in {}s", wait_ms.div_ceil(1000)))
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
