use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;
use ulid::Ulid;

// ─── Prefix constants ───────────────────────────────────────────────────────

pub const SESS_PREFIX: &str = "sess_";
pub const SUB_PREFIX: &str = "sub_";
pub const PROJ_PREFIX: &str = "proj_";
pub const MSG_PREFIX: &str = "msg_";
pub const CRON_PREFIX: &str = "cron_";
pub const EVT_PREFIX: &str = "evt_";
pub const IS_STEER_META_KEY: &str = "is_steer";

/// Metadata flag on the user-role interruption marker appended after an
/// aborted turn (see `Agent::mark_interrupted`).
pub const INTERRUPTED_META_KEY: &str = "interrupted";

/// Metadata flag on a synthesized tool result persisted when the call was
/// cancelled (user interrupt / shutdown) before producing a real result
/// (see `Agent::build_cancelled_result`): lets transcripts and UIs tell a
/// cancellation apart from a genuine tool error.
pub const TOOL_CANCELLED_META_KEY: &str = "tool_cancelled";

/// Metadata flag on a `Role::Tool` message recording whether execution failed
/// (`"true"`/`"false"`, written by `tools::executor::build_tool_result`): lets
/// consumers check failure structurally instead of sniffing `"Error: "`.
pub const TOOL_ERROR_META_KEY: &str = "tool_error";

/// Metadata key on a `Role::Tool` (or compaction summary) message listing
/// newly unlocked deferred tool names as a JSON array string.
pub const TOOL_ADDITIONS_META_KEY: &str = "tool_additions";

/// Metadata flag on agent-injected turn-internal user messages: the
/// loop-guard warning (`Agent::finish_tool_batch`) and the auto-continue
/// "continue" after `MaxTokens`. Mid-turn artifacts that stay transparent
/// to the loop-guard scan (`agent::loop_detect`)——真实 user 消息才是
/// turn 硬边界，这类注入不算。steer 的归属由注入点判定（见 `loop_detect` 模块 doc）。
pub const TURN_INTERNAL_META_KEY: &str = "turn_internal";

// ─── Macro: generate a distinct newtype for each ID ───────────────────────

macro_rules! define_id {
    (
        $(#[$meta:meta])*
        $name:ident => $prefix:literal
    ) => {
        $(#[$meta])*
        #[allow(clippy::unsafe_derive_deserialize)]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        #[repr(transparent)]
        pub struct $name(pub SmolStr);

        impl $name {
            pub const PREFIX: &'static str = $prefix;

            pub fn new() -> Self {
                thread_local! {
                    static GEN: std::cell::RefCell<ulid::Generator> = std::cell::RefCell::new(ulid::Generator::new());
                }
                let ulid = GEN.with(|g| g.borrow_mut().generate().unwrap());
                Self(SmolStr::new(format!("{}{}", Self::PREFIX, ulid)))
            }

            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl std::ops::Deref for $name {
            type Target = str;
            fn deref(&self) -> &str {
                self.0.as_str()
            }
        }

        impl From<String> for $name {
            fn from(s: String) -> Self {
                Self(SmolStr::new(s))
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self(SmolStr::new(s))
            }
        }

        impl From<SmolStr> for $name {
            fn from(s: SmolStr) -> Self {
                Self(s)
            }
        }

        impl From<&SmolStr> for $name {
            fn from(s: &SmolStr) -> Self {
                Self(s.clone())
            }
        }
    };
}

// ─── Generate all ID types ──────────────────────────────────────────────

define_id!(SessionId => "sess_");
define_id!(ProjectId => "proj_");
define_id!(MessageId => "msg_");
define_id!(CronJobId => "cron_");

/// 任务的编号：`tasks` 表的自增主键。
///
/// 不用 ULID：任务号是给人看和给人敲的（`yomi task show 12`、界面上 `#12`），
/// 31 个字符的 `task_01M9…` 在列表里挤掉标题、在聊天里没法转述。账本只存在
/// 单个 daemon 的库里，不需要跨机器的全局唯一。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct TaskId(pub i64);

impl TaskId {
    /// 还没插库的任务用这个编号（`INSERT` 时由库分配真编号）。
    pub const UNSAVED: Self = Self(0);

    /// 手敲的写法：`12` 或 `#12`。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let digits = raw.trim().trim_start_matches('#');
        digits.parse::<i64>().ok().filter(|id| *id > 0).map(Self)
    }
}

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<i64> for TaskId {
    fn from(id: i64) -> Self {
        Self(id)
    }
}
define_id!(EventId => "evt_");
define_id!(MailboxItemId => "mbx_");
define_id!(BtwId => "btw_");

// ─── Input origin ───────────────────────────────────────────────────────

/// 一条用户输入的来源标记：随 `AgentInput::User`/`Steer` 穿过 bus/邮箱/turn，
/// turn 的终态事件（`AgentStatus::Stopped`）原样带回——异步发起方按
/// 身份对账（「这个 turn 结束 = 我那一单跑完了」），不靠「session +
/// 时序」猜。目前的使用者：cron（每次触发对账）、task（日志里记轮次）、
/// task notice（owner 验收/回报通知轮，隔离完成信号且不记任务轮次账）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum InputOrigin {
    Cron {
        job_id: CronJobId,
    },
    /// 账本里的一轮。`turn_seq` 是那一轮的 `turn_started` 日志序号：agent 取走
    /// 输入时记下它，收尾事件原样带回，`turn_ended` 按它认领「关的是哪一轮」
    /// ——同一会话连续跑两轮时，迟到的收尾事件不会关掉后面那一轮。
    /// 取走时记轮次失败（写库超时/db 错误）则为 `None`，那时不做认领。
    Task {
        task_id: TaskId,
        #[serde(default)]
        turn_seq: Option<i64>,
    },
    /// 任务发给有效 owner 的通知轮（`notify_owner`）。带 `task_id` 只为隔离
    /// 同任务/异任务通知的合并与 `Stopped` 对账：
    /// - **不**走 `TurnTracker`，不写 `turn_started`/`turn_ended`、不占 `running`，
    ///   不被 `review`/`done` 的 `TurnStart::Closed` 门禁丢弃，也不被 `CancelTask` 停轮；
    /// - 空闲起轮时作为独立来源（不与普通 `(None, None)` steer 或异任务通知合并），
    ///   运行中只并入无来源 steer 或同 `task_id` 的 `TaskNotice`；
    /// - 渠道/TUI/GUI 按 `Stopped.origin` 识别它，跳过 DONE 结算表情、运行完成订阅卡与
    ///   「Task completed」桌面通知，并强制以新消息（非原地改卡）投递 owner 的回复。
    TaskNotice {
        task_id: TaskId,
    },
}

impl InputOrigin {
    /// 是否同一来源（忽略 `turn_seq`）：决定 steer 能否并入同一轮。
    pub fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Cron { job_id: a }, Self::Cron { job_id: b }) => a == b,
            (Self::Task { task_id: a, .. }, Self::Task { task_id: b, .. }) => a == b,
            (Self::TaskNotice { task_id: a }, Self::TaskNotice { task_id: b }) => a == b,
            _ => false,
        }
    }
}

/// 一个会话上的任务：agent 在轮内用 `YOMI_SESSION_ID` 认自己是谁。
///
/// `running` 是当前正在执行的活跃轮次（「我这个会话正在跑哪件事」）；`bound` 是
/// 绑定在本会话上、还没结案的任务（轮次收口之后 agent 还要接着说话时，
/// 用它认出说的是哪件事）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionTasks {
    pub running: Vec<TaskId>,
    pub bound: Vec<TaskId>,
}

// ─── Specialised extensions ─────────────────────────────────────────────

impl SessionId {
    pub fn new_subagent() -> Self {
        Self(SmolStr::new(format!("sub_{}", Ulid::new())))
    }

    pub fn is_subagent(&self) -> bool {
        self.0.starts_with("sub_")
    }
}

impl ProjectId {
    pub fn default_workspace() -> Self {
        Self(SmolStr::new("00000000-0000-0000-0000-000000000000")) // for compatibility
    }
}

/// Project entity
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub dir: std::path::PathBuf,
    #[serde(default)]
    pub instruction: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Session response with metadata and runtime status
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SessionResponse {
    pub id: SessionId,
    pub phase: String,
    pub title: Option<String>,
    pub parent_id: Option<SessionId>,
    pub project_id: Option<ProjectId>,
    pub working_dir: Option<String>,
    pub message_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub auto_approve_level: Option<String>,
    pub model_key: Option<String>,
    /// subagent 角色模板名（创建时刻记录；普通 session 为 None）
    pub template: Option<String>,
    /// 出生来源（`user` / `channel` / `cron` / `ext` / `subagent`）
    pub origin: crate::storage::SessionOrigin,
}

/// Rules in effect for one session: the chat-scoped channel rules (when
/// the session is channel-routed) and the session's own rules — the
/// same bounded reads the prompt assembly applies at spawn, so callers
/// show exactly what the next spawn would inject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SessionRulesResponse {
    /// Chat the channel rules belong to; `None` when the session is not
    /// channel-routed (local/GUI session).
    pub chat_id: Option<String>,
    /// Verbatim channel rules content; `None` when absent/empty or the
    /// session has no chat.
    pub channel_rules: Option<String>,
    /// Verbatim session rules content; `None` when absent/empty.
    pub session_rules: Option<String>,
}

/// A session that is actively executing in the kernel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RunningSessionResponse {
    pub id: SessionId,
    pub parent_id: Option<SessionId>,
    pub title: Option<String>,
    pub project_id: Option<ProjectId>,
    pub phase: String,
    pub background_task_count: usize,
    pub background_shells: Vec<crate::agent::BackgroundShellTask>,
}

/// Direct subagent session details with derived runtime status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SubagentResponse {
    pub id: SessionId,
    pub alias: Option<String>,
    pub parent_session_id: SessionId,
    pub phase: String,
    pub is_running: bool,
    pub model_key: Option<String>,
    pub created_at: DateTime<Utc>,
    /// 最近活动时间（运行中即最近消息时间，完成后为收尾时间）。
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    /// 会话累计消息数；subagent 场景作为"步数"的活度读数。
    #[serde(default)]
    pub message_count: i64,
}

impl Default for SessionResponse {
    fn default() -> Self {
        Self {
            id: SessionId::new(),
            phase: "idle".to_string(),
            title: None,
            parent_id: None,
            project_id: None,
            working_dir: None,
            message_count: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            auto_approve_level: None,
            model_key: None,
            template: None,
            origin: crate::storage::SessionOrigin::User,
        }
    }
}

/// Message role
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
    Internal,
}

/// Finish reason - normalized across providers
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Normal completion (`OpenAI`: "stop", Anthropic: "`end_turn`")
    Stop,
    /// Max tokens reached (`OpenAI`: "length", Anthropic: "`max_tokens`")
    MaxTokens,
    /// Content filter triggered (`OpenAI`: "`content_filter`")
    ContentFilter,
    /// `ToolCall` finished (custom reason for tool calls)
    ToolCalls,
    /// Model paused a long-running turn and expects continuation (Anthropic: `pause_turn`)
    PauseTurn,
    /// Model refused the request (Anthropic: `refusal`)
    Refusal,
    /// Model stopped due to repetition detection (e.g. `repeat`)
    Repeat,
    /// `Unknown` finish reason
    Unknown,
}

impl FinishReason {
    /// Parse from provider-specific string
    pub fn from_provider_str(s: &str) -> Option<Self> {
        match s {
            "" => {
                tracing::warn!("empty finish_reason");
                None
            }
            "length" | "max_tokens" => Some(Self::MaxTokens), // length is used by OpenAI, max_tokens by Anthropic
            "content_filter" => Some(Self::ContentFilter),
            "tool_calls" | "tool_use" => Some(Self::ToolCalls), // Custom reasons for tool calls
            "stop" | "end_turn" | "stop_sequence" => Some(Self::Stop),
            "pause_turn" => Some(Self::PauseTurn),
            "refusal" => Some(Self::Refusal),
            "repeat" => Some(Self::Repeat),
            _ => {
                tracing::warn!("unknown finish_reason {s}");
                Some(Self::Unknown)
            }
        }
    }
}

/// Content block - similar to `OpenAI`'s content format
/// Supports text, thinking, images, etc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text content
    Text { text: String },
    /// Model's thinking/reasoning process (shown in UI but not sent back to model)
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    /// Redacted thinking (for Claude 3.7 Sonnet)
    RedactedThinking { data: String },
    /// Image URL or base64 data
    ImageUrl { image_url: ImageUrl },
    /// Audio content
    Audio { audio: AudioData },
}

impl ContentBlock {
    /// Get text content if this is a text block
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    /// Get thinking content if this is a thinking block
    pub fn as_thinking(&self) -> Option<&str> {
        match self {
            Self::Thinking { thinking, .. } => Some(thinking),
            _ => None,
        }
    }

    /// Check if this is a text block
    pub const fn is_text(&self) -> bool {
        matches!(self, Self::Text { .. })
    }

    /// Check if this is a thinking block
    pub const fn is_thinking(&self) -> bool {
        matches!(self, Self::Thinking { .. })
    }
}

impl From<String> for ContentBlock {
    fn from(text: String) -> Self {
        Self::Text { text }
    }
}

impl From<&str> for ContentBlock {
    fn from(text: &str) -> Self {
        Self::Text {
            text: text.to_string(),
        }
    }
}

/// Image URL structure
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>, // auto, low, high
}

impl From<String> for ImageUrl {
    fn from(url: String) -> Self {
        Self {
            url,
            detail: Some("auto".to_string()),
        }
    }
}

/// Audio data structure
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioData {
    pub data: String,   // base64 encoded
    pub format: String, // mp3, wav, etc.
}

/// Token usage for a message (from API response)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageTokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

/// Chat message with content blocks (OpenAI-style)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    #[serde(default)]
    pub id: MessageId,
    pub role: Role,
    /// Content blocks - can be single string (simple) or array of blocks (rich)
    /// For serialization, we use a custom format that handles both
    #[serde(with = "content_serde")]
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Token usage for this message (from API response, only set for assistant messages)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<MessageTokenUsage>,
    /// API response ID (e.g., "chatcmpl-xxx" or "`msg_xxx`", only set for assistant messages from API)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Model ID that generated this message (only set for assistant messages from API)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Finish/stop reason from API response (normalized across providers)
    /// Only set for assistant messages from API
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<FinishReason>,
    /// Internal metadata for UI display (not sent to model).
    /// E.g., {"`subagent_session_id"`: "sess-xxx"} for subagent tool.
    #[serde(skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub metadata: Option<std::collections::HashMap<String, String>>,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            id: MessageId::new(),
            role: Role::User,
            content: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            created_at: Utc::now(),
            token_usage: None,
            response_id: None,
            model_id: None,
            finish_reason: None,
            metadata: None,
        }
    }
}

impl Message {
    /// Create a system message with text content
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: vec![content.into().into()],
            ..Default::default()
        }
    }

    /// Create a user message with text content
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![content.into().into()],
            ..Default::default()
        }
    }

    /// Create a user message injected by the agent itself mid-turn
    /// (loop-guard warning, auto-continue "continue"): model-visible,
    /// flagged `TURN_INTERNAL_META_KEY` so consumers (the loop-guard
    /// scan) treat it as turn-internal, not a hard turn boundary.
    pub fn user_turn_internal(content: impl Into<String>) -> Self {
        let mut msg = Self::user(content);
        msg.metadata = Some(std::collections::HashMap::from([(
            TURN_INTERNAL_META_KEY.to_string(),
            "true".to_string(),
        )]));
        msg
    }

    /// Create a user message with image
    pub fn user_with_image(text: impl Into<String>, image_url: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![
                ContentBlock::Text { text: text.into() },
                ContentBlock::ImageUrl {
                    image_url: ImageUrl {
                        url: image_url.into(),
                        detail: None,
                    },
                },
            ],
            ..Default::default()
        }
    }

    /// Create an assistant message with text
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![content.into().into()],
            ..Default::default()
        }
    }

    /// Create an assistant message with thinking
    pub fn assistant_with_thinking(text: impl Into<String>, thinking: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: thinking.into(),
                    signature: None,
                },
                ContentBlock::Text { text: text.into() },
            ],
            ..Default::default()
        }
    }

    /// Create a message with multiple content blocks
    pub fn with_blocks(role: Role, blocks: Vec<ContentBlock>) -> Self {
        Self {
            role,
            content: blocks,
            ..Default::default()
        }
    }

    /// Get all text content concatenated
    pub fn text_content(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| block.as_text())
            .collect::<Vec<_>>()
            .join("")
    }

    /// Whether this tool result represents a failed call. Reads the structured
    /// `tool_error` flag, falling back to the `"Error: "` prefix only for
    /// transcripts persisted before the flag existed.
    pub fn is_tool_error(&self) -> bool {
        if self.role != Role::Tool {
            return false;
        }
        match self
            .metadata
            .as_ref()
            .and_then(|m| m.get(TOOL_ERROR_META_KEY))
        {
            Some(flag) => flag == "true",
            None => self.text_content().starts_with("Error: "),
        }
    }

    /// Get thinking content if any
    pub fn thinking_content(&self) -> Option<String> {
        let thinking: Vec<_> = self
            .content
            .iter()
            .filter_map(|block| block.as_thinking())
            .collect();
        if thinking.is_empty() {
            None
        } else {
            Some(thinking.join(""))
        }
    }

    /// Add a content block
    pub fn add_block(&mut self, block: ContentBlock) {
        self.content.push(block);
    }

    /// Append text to the last text block, or create new one
    pub fn append_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Some(ContentBlock::Text { text: existing }) = self.content.last_mut() {
            existing.push_str(&text);
        } else {
            self.content.push(ContentBlock::Text { text });
        }
    }

    /// Create a tool result message with a pre-assigned identifier.
    pub fn tool_result(
        message_id: MessageId,
        tool_call_id: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            id: message_id,
            role: Role::Tool,
            content: vec![output.into().into()],
            tool_call_id: Some(tool_call_id.into()),
            ..Default::default()
        }
    }

    /// Set the `tool_call_id` for this message (builder pattern)
    #[must_use]
    pub fn with_tool_call_id(mut self, tool_call_id: impl Into<String>) -> Self {
        self.tool_call_id = Some(tool_call_id.into());
        self
    }

    /// Set token usage for this message (builder pattern, for assistant messages)
    #[must_use]
    pub fn with_token_usage(mut self, usage: MessageTokenUsage) -> Self {
        self.token_usage = Some(usage);
        self
    }

    /// Set the API response ID for this message (builder pattern, for assistant messages)
    #[must_use]
    pub fn with_response_id(mut self, response_id: impl Into<String>) -> Self {
        self.response_id = Some(response_id.into());
        self
    }

    /// Set the model ID for this message (builder pattern, for assistant messages)
    #[must_use]
    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = Some(model_id.into());
        self
    }
}

/// Custom serialization for content to support both string and array formats
mod content_serde {
    use super::ContentBlock;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(content: &[ContentBlock], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // If single text block, serialize as string for compatibility
        if content.len() == 1 {
            if let ContentBlock::Text { text } = &content[0] {
                return serializer.serialize_str(text);
            }
        }
        // Otherwise serialize as array
        content.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<ContentBlock>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;

        // Handle string format
        if let Some(s) = value.as_str() {
            return Ok(vec![ContentBlock::Text {
                text: s.to_string(),
            }]);
        }

        // Handle array format
        if let Some(arr) = value.as_array() {
            let blocks: Vec<ContentBlock> = arr
                .iter()
                .map(|v| serde_json::from_value(v.clone()).map_err(serde::de::Error::custom))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(blocks);
        }

        Err(serde::de::Error::custom(
            "expected string or array of content blocks",
        ))
    }
}

/// Tool call from model
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Provider thought signature attached to the call (Gemini
    /// `thoughtSignature` on functionCall parts of thinking models); kept so
    /// history replay satisfies signature enforcement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// Tool output block - represents a piece of tool output (text or image)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolOutputBlock {
    /// Plain text content
    Text { text: String },
    /// Image content (base64 data URL or regular URL)
    Image {
        url: String,
        mime_type: Option<String>,
    },
}

impl ToolOutputBlock {
    /// Get text content if this is a text block
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            Self::Image { .. } => None,
        }
    }

    /// Check if this is a text block
    pub const fn is_text(&self) -> bool {
        matches!(self, Self::Text { .. })
    }

    /// Check if this is an image block
    pub const fn is_image(&self) -> bool {
        matches!(self, Self::Image { .. })
    }
}

impl From<String> for ToolOutputBlock {
    fn from(text: String) -> Self {
        Self::Text { text }
    }
}

impl From<&str> for ToolOutputBlock {
    fn from(text: &str) -> Self {
        Self::Text {
            text: text.to_string(),
        }
    }
}

/// Tool output - supports multimodal content (text + images)
#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    pub contents: Vec<ToolOutputBlock>,
    pub is_error: bool,
    /// Extra entries merged into the tool result `Message.metadata` (`_meta`).
    pub metadata: Option<std::collections::HashMap<String, String>>,
}

impl ToolOutput {
    /// Create a new tool output with text content
    /// If summary is non-empty, it will be prepended to the text
    pub fn text_with_summary(text: impl Into<String>, summary: impl Into<String>) -> Self {
        let summary = summary.into();
        let text = text.into();
        let content = if summary.is_empty() {
            text
        } else {
            format!("{summary}\n{text}")
        };
        Self {
            contents: vec![ToolOutputBlock::Text { text: content }],
            is_error: false,
            metadata: None,
        }
    }

    /// Create a tool output with just text (simplified API)
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            contents: vec![ToolOutputBlock::Text { text: text.into() }],
            is_error: false,
            metadata: None,
        }
    }

    /// Create an error output with text
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            contents: vec![ToolOutputBlock::Text { text: text.into() }],
            is_error: true,
            metadata: None,
        }
    }

    /// Create an output with an image
    pub fn image(url: impl Into<String>) -> Self {
        Self {
            contents: vec![ToolOutputBlock::Image {
                url: url.into(),
                mime_type: None,
            }],
            is_error: false,
            metadata: None,
        }
    }

    /// Create an output with image and text
    pub fn with_image_and_text(url: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            contents: vec![
                ToolOutputBlock::Image {
                    url: url.into(),
                    mime_type: None,
                },
                ToolOutputBlock::Text { text: text.into() },
            ],
            is_error: false,
            metadata: None,
        }
    }

    /// Check if this output represents an error
    pub const fn success(&self) -> bool {
        !self.is_error
    }

    /// Get all text content concatenated (for backward compatibility)
    pub fn text_content(&self) -> String {
        self.contents
            .iter()
            .filter_map(|block| block.as_text())
            .collect()
    }

    /// Get all text content for error display
    pub fn error_text(&self) -> String {
        self.text_content()
    }

    /// Add a content block
    pub fn add_block(&mut self, block: ToolOutputBlock) {
        self.contents.push(block);
    }

    /// Append text to the output
    pub fn append_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Some(ToolOutputBlock::Text { text: existing }) = self.contents.last_mut() {
            existing.push_str(&text);
        } else {
            self.contents.push(ToolOutputBlock::Text { text });
        }
    }
    /// Attach a `_meta` entry to the persisted tool result message.
    #[must_use]
    pub fn with_meta(mut self, key: &str, value: impl Into<String>) -> Self {
        self.metadata
            .get_or_insert_with(Default::default)
            .insert(key.to_string(), value.into());
        self
    }
}

/// Tool definition for model
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    /// Cached estimate of this tool's serialized input tokens.
    #[serde(skip, default)]
    pub estimated_tokens: u32,
}

impl ToolDefinition {
    /// Conservative estimate used before a request is sent. JSON schemas are
    /// denser than prose, so they use roughly two bytes per token.
    pub fn estimated_tokens(&self) -> u32 {
        let text_tokens = crate::utils::tokens::estimate_tokens(&self.name)
            .saturating_add(crate::utils::tokens::estimate_tokens(&self.description));
        let schema_tokens =
            crate::utils::tokens::estimate_tokens_for_json(&self.parameters.to_string());
        u32::try_from(text_tokens.saturating_add(schema_tokens))
            .unwrap_or(u32::MAX)
            .saturating_add(16)
    }
}

#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionError {
    /// The requested session does not exist in memory or storage.
    #[error("session_not_found: Session {session_id} not found")]
    NotFound { session_id: String },
    /// The session exists but its inner agent handle is not initialized.
    #[error("Session not initialized")]
    NotInitialized,
    /// Attempted to create/restore a session that is already alive.
    #[error("session_already_exists: Session {session_id} already initialized")]
    AlreadyExists { session_id: String },
    /// Message store is required but not configured.
    #[error("message store not configured")]
    StoreNotConfigured,
    /// Connection to the daemon was lost.
    #[error("Connection lost during operation")]
    ConnectionLost,
    /// RPC request timed out.
    #[error("RPC request timed out")]
    RequestTimeout,
    /// Failed to send a request across the wire.
    #[error("Failed to send request: {0}")]
    SendFailed(String),
    /// Rewind operation failed.
    #[error("Rewind failed: {0}")]
    RewindFailed(String),
    /// Request was cancelled.
    #[error("Request cancelled")]
    Cancelled,
    /// Fallback variant。必须是 struct 形（`{ message }`）：serde 的
    /// internally-tagged（`tag = "kind"`）不支持 newtype 变体
    /// `Other(String)`，`to_value` 会运行时失败——dispatcher 的
    /// `rpc_body` 对 Session 错误 `.expect("SessionError serializes")`，
    /// 任何 Other 错误一过 wire 就 panic、响应丢失，client 干等到
    /// RPC 超时（2026-12-27 dispatcher_test 30s 实锤）。
    #[error("{message}")]
    Other { message: String },
    /// Wire protocol version mismatch between client and daemon.
    #[error("wire protocol mismatch between client and daemon: {reason}")]
    WireProtocolMismatch {
        /// Which side is too old and what each side speaks (from the
        /// Hello window check). `default` keeps the field optional on
        /// the wire in both directions.
        #[serde(default)]
        reason: String,
    },
}

/// Core error type for kernel operations
#[derive(thiserror::Error, Debug, Clone)]
pub enum KernelError {
    /// I/O operation failed
    #[error("IO error: {0}")]
    Io(String),

    /// Storage operation failed
    #[error("Storage error: {0}")]
    Storage(String),

    /// Configuration error
    #[error("Configuration error: {0}")]
    Config(String),

    /// Tool execution error
    #[error("Tool error: {0}")]
    Tool(String),

    /// Serialization/deserialization error
    #[error("Serialization error: {0}")]
    Serde(String),

    /// Permission denied
    #[error("Permission denied: {0}")]
    Permission(String),

    /// Session not found or invalid
    #[error(transparent)]
    Session(#[from] SessionError),

    /// Task operation failed
    #[error("Task error: {0}")]
    Task(String),

    /// Skill loading/parsing error
    #[error("Skill error: {0}")]
    Skill(String),

    /// 扩展包错误（消息已自描述，透明透传不加重前缀）。
    #[error("{0}")]
    Extension(String),

    /// Cancellation error
    #[error("Cancelled: {0}")]
    Cancelled(String),

    /// Checkpoint/rewind error
    #[error("Checkpoint error: {0}")]
    Checkpoint(String),

    /// Agent execution error (nested for retry/cancellation checks)
    #[error("Agent error: {0}")]
    Agent(#[source] crate::agent::AgentError),

    /// 另一个 daemon 已持有该 `data_dir` 的单例锁（`daemon_lock`）。
    /// `owner` 是人类可读的一行描述；`socket` 持有者的监听地址
    /// （best-effort，供 GUI 冲突后回退连接）。
    #[error(
        "data directory '{data_dir}' is already owned by another yomi daemon ({owner}); \
         stop it with `yomi daemon stop`, or point this instance at a different data \
         directory with YOMI_DATA_DIR"
    )]
    DaemonLock {
        data_dir: String,
        owner: String,
        socket: Option<String>,
    },
}

impl KernelError {
    /// Create a new I/O error
    pub fn io(msg: impl Into<String>) -> Self {
        Self::Io(msg.into())
    }

    /// Create a new storage error
    pub fn storage(msg: impl Into<String>) -> Self {
        Self::Storage(msg.into())
    }

    /// Create a new configuration error
    pub fn config(msg: impl Into<String>) -> Self {
        Self::Config(msg.into())
    }

    /// Create a new tool error
    pub fn tool(msg: impl Into<String>) -> Self {
        Self::Tool(msg.into())
    }

    /// Create a new serialization error
    pub fn serde(msg: impl Into<String>) -> Self {
        Self::Serde(msg.into())
    }

    /// Create a new permission error
    pub fn permission(msg: impl Into<String>) -> Self {
        Self::Permission(msg.into())
    }

    /// Create a generic session error (fallback).
    pub fn session(msg: impl Into<String>) -> Self {
        Self::Session(SessionError::Other {
            message: msg.into(),
        })
    }

    /// Create a new task error
    pub fn task(msg: impl Into<String>) -> Self {
        Self::Task(msg.into())
    }

    /// Create a new skill error
    pub fn skill(msg: impl Into<String>) -> Self {
        Self::Skill(msg.into())
    }

    /// Create a new cancellation error
    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self::Cancelled(msg.into())
    }

    /// Create a new checkpoint error
    pub fn checkpoint(msg: impl Into<String>) -> Self {
        Self::Checkpoint(msg.into())
    }

    /// Check if this is a "session not found" error.
    pub fn is_session_not_found(&self) -> bool {
        matches!(self, Self::Session(SessionError::NotFound { .. }))
    }

    /// Check if this is a "session already exists" error.
    pub fn is_session_already_exists(&self) -> bool {
        matches!(self, Self::Session(SessionError::AlreadyExists { .. }))
    }

    /// Check if this is a cancellation error
    pub fn is_cancelled(&self) -> bool {
        match self {
            Self::Cancelled(_) => true,
            Self::Agent(e) => e.is_cancelled(),
            _ => false,
        }
    }
}

impl From<crate::utils::g_lock::GLockError> for KernelError {
    fn from(e: crate::utils::g_lock::GLockError) -> Self {
        Self::Tool(e.to_string())
    }
}

impl From<crate::utils::fs_ops::FsError> for KernelError {
    fn from(e: crate::utils::fs_ops::FsError) -> Self {
        // 错误类别在 message 前缀里保留（`fs_not_found` 等经 RPC 路径时
        // 由 RpcError.code 承载；本地路径合入 io 类）。
        Self::Io(format!("[{}] {e}", e.code()))
    }
}

impl From<std::io::Error> for KernelError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl From<serde_json::Error> for KernelError {
    fn from(e: serde_json::Error) -> Self {
        Self::Serde(e.to_string())
    }
}

impl From<toml::de::Error> for KernelError {
    fn from(e: toml::de::Error) -> Self {
        Self::Serde(e.to_string())
    }
}

impl From<serde_yaml::Error> for KernelError {
    fn from(e: serde_yaml::Error) -> Self {
        Self::Serde(e.to_string())
    }
}

impl From<crate::agent::AgentError> for KernelError {
    fn from(e: crate::agent::AgentError) -> Self {
        Self::Agent(e)
    }
}

impl From<sqlx::Error> for KernelError {
    fn from(e: sqlx::Error) -> Self {
        Self::Storage(e.to_string())
    }
}

impl From<chrono::ParseError> for KernelError {
    fn from(e: chrono::ParseError) -> Self {
        Self::Serde(e.to_string())
    }
}

impl From<std::num::ParseIntError> for KernelError {
    fn from(e: std::num::ParseIntError) -> Self {
        Self::Serde(e.to_string())
    }
}

impl From<reqwest::Error> for KernelError {
    fn from(e: reqwest::Error) -> Self {
        Self::Io(e.to_string())
    }
}

#[cfg(test)]
mod mod_test;
#[cfg(test)]
mod response_test;
pub mod session_message;
#[cfg(test)]
mod session_message_test;
pub use session_message::{AssistantMsg, SessionMessage, ToolMsg, UserMsg};
pub type Result<T> = std::result::Result<T, KernelError>;
