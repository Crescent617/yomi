//! External channel adapters (Feishu/Telegram/doc comments) and the hub
//! that routes their messages into kernel sessions. Feishu card design
//! rules (button size, copy language, client rendering quirks) live in
//! the module docs of `platform/feishu.rs` — read them before touching
//! any card rendering code (`render/obs`, `render/reply`, `cards/mailbox`,
//! `cards/approval`, `hub/deliver`).

use crate::permission::Level;
use crate::types::{ContentBlock, Result as KernelResult, SessionId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) mod utils;
#[cfg(feature = "feishu")]
pub(crate) use utils::MAX_RETRY_DELAY;

pub(crate) mod attachments;

/// `/bind` 扫码绑定（设备授权流程）：向平台 accounts 端点申请绑定链接，
/// 授权后把自动创建的机器人凭据写入 `[[channels]]` 配置块。
pub mod connect;

pub(crate) mod card_trigger;
pub(crate) mod comment;
pub(crate) mod header;

// 目录分组（2026-08-22）：源文件按职责落子目录，模块路径经再导出
// 与旧平铺完全一致（`crate::channels::X` 零变化）。
pub(crate) mod cards;
pub(crate) mod dedup;
pub(crate) mod platform;
pub(crate) mod render;

pub mod hub;

pub(crate) use cards::{approval, ask, cron_card, mailbox, settings};
#[cfg(feature = "telegram")]
pub(crate) use platform::telegram;
pub use platform::weixin;
#[cfg(feature = "feishu")]
pub(crate) use platform::{feishu, feishu_events, feishu_text};
pub(crate) use render::{obs, reply};

/// Why a channel message was rejected by access control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessDeniedReason {
    BlockedChat,
    BlockedUser,
    ChatNotAllowed,
    UserNotAllowed,
}

impl std::fmt::Display for AccessDeniedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::BlockedChat => "chat is blocked",
            Self::BlockedUser => "user is blocked",
            Self::ChatNotAllowed => "chat not in allowed_chats",
            Self::UserNotAllowed => "user not in allowed_users",
        };
        f.write_str(s)
    }
}

/// Channel-level error type
#[derive(Debug, thiserror::Error, Clone)]
pub enum ChannelError {
    #[error("Channel config error: {0}")]
    Config(String),
    #[error("Channel storage error: {0}")]
    Storage(String),
    #[error("Platform API error: {0}")]
    Platform(String),
    #[error("Access denied for chat {chat_id} (user {user_id}): {reason}")]
    AccessDenied {
        chat_id: String,
        user_id: String,
        reason: AccessDeniedReason,
    },
    #[error("Channel {0} is disabled")]
    Disabled(String),
}

impl ChannelError {
    /// Allowlist misses get visible feedback (a reaction on the triggering
    /// message); blocklist hits and disabled channels stay silent.
    pub fn is_allowlist_miss(&self) -> bool {
        matches!(
            self,
            Self::AccessDenied {
                reason: AccessDeniedReason::ChatNotAllowed | AccessDeniedReason::UserNotAllowed,
                ..
            }
        )
    }
}

impl From<ChannelError> for crate::types::KernelError {
    fn from(e: ChannelError) -> Self {
        match e {
            ChannelError::AccessDenied { .. } => {
                crate::types::KernelError::Permission(e.to_string())
            }
            ChannelError::Config(ref msg) | ChannelError::Disabled(ref msg) => {
                crate::types::KernelError::Config(msg.clone())
            }
            ChannelError::Storage(ref msg) => crate::types::KernelError::Storage(msg.clone()),
            ChannelError::Platform(ref msg) => crate::types::KernelError::Tool(msg.clone()),
        }
    }
}

// ── Types ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelStatus {
    Idle,
    Connecting,
    Error,
}

/// One external platform channel instance (e.g. a Feishu app)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(clippy::struct_excessive_bools)] // feature toggles are naturally bools
pub struct ChannelConfig {
    /// Unique channel instance name
    pub name: String,
    /// Whether this channel is active
    pub enabled: bool,
    pub platform: PlatformConfig,
    /// Chat allowlist; empty = all chats allowed
    #[serde(default)]
    pub allowed_chats: Vec<String>,
    /// User allowlist; empty = all users allowed
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Chat blocklist
    #[serde(default)]
    pub blocked_chats: Vec<String>,
    /// User blocklist
    #[serde(default)]
    pub blocked_users: Vec<String>,
    /// Per-chat extra user allowlist (`chat_id` → user ids): a listed
    /// pair is authorized in that chat even when the global allowlists
    /// would refuse it — the "only in this group" grant. `"*"` in the
    /// list opens the chat to everyone. Thread messages carry the
    /// group's `chat_id`, so threads inherit the entry. Blocklists
    /// still win. Empty map = no per-chat grants.
    #[serde(default)]
    pub chat_users: std::collections::HashMap<String, Vec<String>>,
    /// In group chats, require @mention to trigger the bot
    #[serde(default = "default_require_mention")]
    pub require_mention: bool,
    /// When enabled, group-chat replies are anchored to the triggering
    /// message so they land in its thread (Feishu thread reply, Telegram
    /// quote-reply). Private chats default to off even when this is on —
    /// `/threads on` in a DM opts it in per chat.
    #[serde(default)]
    pub reply_in_thread: bool,
    #[serde(default)]
    /// Channel-level auto-approve override for tool permissions
    pub auto_approve_level: Level,
    /// Status card + run receipts for run observability. When disabled,
    /// no status card or run receipts are shown; reply buffering (only the
    /// last assistant text becomes the reply bubble) still applies.
    #[serde(default = "default_observability")]
    pub observability: bool,
    /// Attach the run trace (tool calls + intermediate texts) to the final
    /// reply bubble. `None` = the platform default, see
    /// [`PlatformConfig::default_tool_trace`]: a collapsible panel on
    /// card-capable platforms (Feishu, requires client V7.9+), nothing on
    /// plain-text platforms — a wall of tool lines pasted into a chat
    /// thread is unreadable there (2026-12-08, `WeChat`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_trace: Option<bool>,
    /// Mid-run split: when the user posts messages while a run is in
    /// flight, freeze the status card in place as a terminal receipt and
    /// deliver the final reply as a NEW message below them (carrying the
    /// run trace). When disabled, the status card always morphs into the
    /// final reply in place (one message per run), leaving the answer
    /// above the user's mid-run messages.
    #[serde(default = "default_mid_run_split")]
    pub mid_run_split: bool,
    /// Recent-chat messages injected as context when the bot is triggered
    /// in a group (fetched since the last trigger in that thread/chat,
    /// newest cap). 0 disables.
    #[serde(default = "default_history_context")]
    pub history_context: usize,
    /// Target group chat for doc-permission application notifications.
    /// When unset, each of `admin_users` is notified by DM instead; when
    /// both are unset the feature is off (applications are only logged).
    #[serde(default)]
    pub approval_chat_id: Option<String>,
    /// `open_id`s allowed to approve/deny doc-permission applications
    /// (buttons and `/approve` `/deny` `/permits` commands alike). Also the
    /// DM recipients when `approval_chat_id` is unset.
    #[serde(default)]
    pub admin_users: Vec<String>,
    /// Runtime kill-switch for platform event features (the vocabulary is
    /// per-platform, see [`PlatformConfig::known_event_names`]); unset =
    /// all enabled. Event delivery itself requires console-side
    /// subscription — this disables *reacting* without a console trip.
    #[serde(default)]
    pub disabled_events: Vec<String>,
    /// When enabled, a user's emoji reaction on a message of an **idle**
    /// mapped session steers it and starts a new turn (replies publicly).
    /// Default `false`: idle reactions are dropped so a stray 👍 in a
    /// group never burns a model turn. Running sessions are always
    /// steered, and watch chats always mirror in batches regardless.
    #[serde(default)]
    pub wake_on_reaction: bool,
}

/// Event feature: Feishu doc comments (`drive.notice.comment_add_v1`).
pub(crate) const EVENT_DOC_COMMENT: &str = "doc_comment";

/// Event feature: Feishu bot-added welcome card
/// (`im.chat.member.bot.added_v1`).
pub(crate) const EVENT_WELCOME: &str = "welcome";

/// Event feature: Feishu message reactions (`im.message.reaction.created_v1`)
/// — a user's emoji reaction steered into the session as feedback (waking
/// an idle normal session only when `ChannelConfig::wake_on_reaction` is on).
pub(crate) const EVENT_REACTION: &str = "reaction";

fn default_history_context() -> usize {
    20
}

fn default_mid_run_split() -> bool {
    true
}

fn default_observability() -> bool {
    true
}

fn default_require_mention() -> bool {
    true
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: false,
            platform: PlatformConfig::Telegram {
                token: String::new(),
            },
            allowed_chats: Vec::new(),
            allowed_users: Vec::new(),
            blocked_chats: Vec::new(),
            blocked_users: Vec::new(),
            chat_users: std::collections::HashMap::new(),
            require_mention: true,
            reply_in_thread: false,
            auto_approve_level: Level::Safe,
            observability: true,
            tool_trace: None,
            mid_run_split: true,
            history_context: default_history_context(),
            approval_chat_id: None,
            admin_users: Vec::new(),
            disabled_events: Vec::new(),
            wake_on_reaction: false,
        }
    }
}

/// Platform adapter credentials; the variant is selected by the `type` tag
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlatformConfig {
    Telegram {
        /// Bot token from `@BotFather`
        token: String,
    },
    Feishu {
        /// Feishu app id
        app_id: String,
        /// Feishu app secret
        app_secret: String,
    },
    /// 微信个人号：腾讯官方 `ClawBot` / `iLink` 机器人通道。只单聊，只能在用户
    /// 最后一条消息后 24 小时内回复；扫码登录 `yomi channel connect weixin`。
    Weixin {
        /// 扫码换来的 bot token
        bot_token: String,
        /// iLink 服务基址；扫码成功时服务端会下发自己的那台，留空用默认
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        /// bot 自身身份（`…@im.bot`），仅日志与署名用
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
    },
}

/// Default platform for CLI channel selection (currently the only
/// thread-capable one). Follows the compiled feature set so a build
/// without feishu doesn't default into a compiled-out platform. Shared
/// by the CLI flag and the kernel-side Local/remote defaults so they
/// can't drift.
pub const DEFAULT_PLATFORM: &str = if cfg!(feature = "feishu") {
    "feishu"
} else {
    "telegram"
};

impl PlatformConfig {
    /// Ack reaction for a message accepted for processing. Values are
    /// platform-specific emoji identifiers (Feishu `emoji_type`, Telegram
    /// unicode emoji).
    pub(crate) fn ack_reaction(&self) -> &'static str {
        match self {
            Self::Feishu { .. } => "OneSecond",
            Self::Telegram { .. } => "👀",
            // 微信没有表情回应，返回值不会被发送。
            Self::Weixin { .. } => "👀",
        }
    }

    /// Lowercase platform name (`feishu` / `telegram`) — also the kernel
    /// cargo feature compiling this platform's adapter, so the
    /// compiled-out error message can name both at once.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Feishu { .. } => "feishu",
            Self::Telegram { .. } => "telegram",
            Self::Weixin { .. } => "weixin",
        }
    }

    /// Case-insensitive platform-name match (`feishu` / `telegram`) for
    /// CLI-side channel selection.
    pub(crate) fn name_is(&self, name: &str) -> bool {
        self.name().eq_ignore_ascii_case(name)
    }

    /// Ack reaction for a `/queue`d message — "noted, queued for later".
    /// Deliberately not the run-trigger ack: `OneSecond`/"👀" promises
    /// imminent processing, which a queue makes no claim about. (Feishu
    /// reaction candidates probed live: Hourglass/Bookmark/Pushpin/
    /// `InboxTray` are all rejected as invalid `emoji_type`.)
    pub(crate) fn queue_reaction(&self) -> &'static str {
        match self {
            Self::Feishu { .. } => "Get",
            Self::Telegram { .. } => "👌",
            Self::Weixin { .. } => "👌",
        }
    }

    /// Reaction shown when an addressed message is rejected by the
    /// allowlist. A soft 🙏 ("sorry, no") rather than a harsh ✖/👎.
    pub(crate) fn access_denied_reaction(&self) -> &'static str {
        match self {
            Self::Feishu { .. } => "THANKS",
            Self::Telegram { .. } => "🙏",
            Self::Weixin { .. } => "🙏",
        }
    }

    /// Tag prefix for watch-mirror image references (`[{tag}: {key}]`):
    /// names the platform so the observing agent reads the key as a
    /// platform image reference (fetchable via its skill), not a local
    /// file path.
    pub(crate) fn image_ref_tag(&self) -> &'static str {
        match self {
            Self::Feishu { .. } => "lark_image",
            Self::Telegram { .. } => "telegram_image",
            Self::Weixin { .. } => "weixin_image",
        }
    }

    /// One-line legend of the bot's message reactions, for `/help` and
    /// the welcome card: gate ack / queue / (Feishu only) settle ✅😭 —
    /// Telegram runs never get settle reactions (no status-card path) —
    /// / access denied.
    pub(crate) fn reaction_legend(&self) -> &'static str {
        match self {
            Self::Feishu { .. } => {
                "`[马上]` accepted · `[收到]` queued · ✅ run done · 😭 run failed · 🙏 no access"
            }
            Self::Telegram { .. } => "👀 accepted · 👌 queued · 🙏 no access",
            Self::Weixin { .. } => "本通道不发回执表情（只单聊、只被动回复）",
        }
    }

    /// 该平台是否默认在最终回复里附运行轨迹：只有能把轨迹折叠起来的平台
    /// （飞书卡片面板）才默认附。纯文本平台（telegram / weixin）一整段工具
    /// 行直接贴在聊天里，默认不附——配置里显式写 `tool_trace = true` 仍可用。
    pub(crate) fn default_tool_trace(&self) -> bool {
        matches!(self, Self::Feishu { .. })
    }

    /// Event feature names this platform understands — the valid
    /// vocabulary of `ChannelConfig::disabled_events` (startup validation
    /// only warns on unknown names; serde can't reject array contents).
    pub(crate) fn known_event_names(&self) -> &'static [&'static str] {
        match self {
            Self::Feishu { .. } => &[EVENT_DOC_COMMENT, EVENT_WELCOME, EVENT_REACTION],
            // 微信通道没有任何平台事件（无卡片回调、无评论、无表情回应）。
            Self::Telegram { .. } | Self::Weixin { .. } => &[],
        }
    }
}

/// Outcome of a capped file-attachment download (see
/// `hub::fetch_message_files`; design doc
/// `docs/design/file-attachment-download.md`).
#[derive(Debug)]
pub enum FileFetch {
    /// The file was saved to this local path.
    Saved(std::path::PathBuf),
    /// The attachment exceeds the size cap; nothing was written.
    Oversize,
}

/// Platform-independent message from an external chat platform
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMessage {
    pub external_chat_id: String,
    pub external_user_id: String,
    pub external_message_id: Option<String>,
    pub is_mention: bool,
    /// Raw platform text used for command parsing, before model-context metadata is added.
    pub raw_text: Option<String>,
    pub content: Vec<ContentBlock>,
    /// Opaque platform keys of images attached to this message (Feishu
    /// `image_key`, Telegram photo `file_id`). Adapters must NOT download
    /// them eagerly — the hub downloads via
    /// [`PlatformAdapter::download_message_image`] only after the message
    /// passes the gate, so gated-out group chatter costs no bandwidth.
    pub image_keys: Vec<String>,
    /// Thread ID for platforms that support threaded conversations (e.g. Feishu).
    /// When present, the hub uses this as the session mapping key instead of
    /// `external_chat_id` so that each thread gets its own session.
    pub thread_id: Option<String>,
    /// Root message ID of the reply chain (e.g. Feishu `root_id`). In a
    /// thread, every message replies to the thread's root message, so this
    /// identifies the message that started the thread. Plain quote-replies
    /// outside any thread carry it too — the hub only uses it for session
    /// mapping when `thread_id` is also present.
    pub root_id: Option<String>,
    /// The message this message directly quote-replies to (Feishu
    /// `parent_id`). Distinct from `root_id` (the chain root): this is the
    /// specific message the user pointed at. The hub fetches its content
    /// post-gate for quoted-message context injection.
    pub parent_id: Option<String>,
    /// Whether the message was sent in a group chat (vs. private/p2p).
    pub is_group: bool,
    /// The platform's creation timestamp in unix **milliseconds** (Feishu;
    /// `None` on platforms that don't provide one). Used to advance the
    /// history cursor on every processed message.
    pub create_time: Option<i64>,
    /// Doc-comment provenance: this message was assembled from a Feishu doc
    /// comment (see `comment.rs`) rather than a chat message. Drives the
    /// per-comment-thread session mapping key and the doc-bound reply
    /// delivery; the chat-scoped fields (`external_chat_id`, thread/quote
    /// ids) are empty for such messages.
    pub doc_comment: Option<DocCommentRef>,
}

/// Platform inbound payload: a chat message, a platform event, or a card
/// button callback. Platform events and callbacks bypass access control
/// and the mention requirement (they are not user chat messages).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChannelEvent {
    Message(ChannelMessage),
    /// Feishu `drive.file.permission_member_applied_v1`: someone requested
    /// collaborator access to an app-owned document.
    DocPermissionApplied(DocPermissionRequest),
    /// Feishu `card.action.trigger`: a button tap on a notification card.
    /// The button's `value` carries the approval action and request id.
    CardAction(CardAction),
    /// Feishu `drive.notice.comment_add_v1`: a doc comment @-mentioned the
    /// bot. Carries ids only — the comment content is fetched post-policy
    /// (same deferred pattern as `ChannelMessage::image_keys`), so
    /// filtered-out events cost no platform API calls.
    DocCommentAdded(DocCommentNotice),
    /// Feishu `im.chat.member.bot.added_v1`: the bot was added to a chat
    /// — the one-shot onboarding moment (welcome card).
    BotAddedToChat {
        /// Chat the bot joined.
        chat_id: String,
    },
    /// Feishu `im.message.reaction.created_v1`: a user added an emoji
    /// reaction to a message. Ids only — the target message's chat/thread
    /// is resolved post-filter (one platform GET, same deferred pattern
    /// as `ChannelMessage::image_keys`). Reaction removals are not
    /// forwarded (rarely actionable).
    MessageReaction(ReactionNotice),
    /// Platform event yomi does not parse (e.g. Feishu
    /// `im.message.reaction.deleted_v1`, read receipts). Emitted only
    /// while at least one raw WS subscriber exists; never enters the
    /// gate/dispatch path.
    Raw {
        /// Platform event name (Feishu `header.event_type`, Telegram
        /// `UpdateKind` field, `WeChat` `"msg"`).
        event_type: String,
        /// Verbatim platform JSON (Feishu `header.token` stripped).
        payload: serde_json::Value,
    },
}

/// Shared count of WS subscribers asking for raw channel events. Lives on
/// `ChannelHub`; adapters clone platform payloads only when it is > 0.
pub type RawEventCounter = std::sync::Arc<std::sync::atomic::AtomicUsize>;

/// RAII refcount for one raw-event subscriber. Construct before
/// `tokio::spawn` and move into the task so aborting before the first
/// poll still releases the count.
pub struct RawEventGuard(Option<RawEventCounter>);

impl RawEventGuard {
    pub fn new(counter: RawEventCounter, active: bool) -> Self {
        if active {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Self(active.then_some(counter))
    }
}

impl Drop for RawEventGuard {
    fn drop(&mut self) {
        if let Some(counter) = self.0.take() {
            counter.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Per-adapter slot for the hub's [`RawEventCounter`]. Adapters skip
/// cloning raw platform payloads unless a raw subscriber is attached.
#[derive(Default)]
pub struct RawSubscriberState(std::sync::Mutex<RawEventCounter>);

impl RawSubscriberState {
    pub fn wants_raw(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|c| c.load(std::sync::atomic::Ordering::Relaxed) > 0)
    }

    pub fn set(&self, count: RawEventCounter) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = count;
        }
    }
}

/// One inbound channel event tagged with its channel instance and platform,
/// broadcast by `ChannelHub` to opted-in WS subscribers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelWireEvent {
    pub channel: String,
    pub platform: String,
    pub event: ChannelEvent,
}

impl ChannelWireEvent {
    /// Whether this event passes a subscription's `(channel, raw)` filter.
    pub fn matches(&self, channel: Option<&str>, raw: bool) -> bool {
        if channel.is_some_and(|c| c != self.channel) {
            return false;
        }
        raw || !matches!(self.event, ChannelEvent::Raw { .. })
    }
}

fn default_is_group() -> bool {
    true
}

/// Input for [`crate::client::KernelApi::resolve_channel_session`] and the
/// `ResolveChannelSession` wire RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveChannelSessionRequest {
    pub channel: String,
    /// Required when `create = true`; optional for pure lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Defaults to `true`. Private chats only open threads via a per-chat
    /// `/threads on` override, so DM callers must pass `false`.
    #[serde(default = "default_is_group")]
    pub is_group: bool,
    /// Explicit mapping key override (skips key derivation when non-empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mapping_key: Option<String>,
    /// Default `false`: lookup only. `true`: create + bind on a miss.
    #[serde(default)]
    pub create: bool,
}

/// Result of resolving a channel conversation's session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedChannelSession {
    /// `None` on a lookup miss (`create = false`).
    pub session_id: Option<SessionId>,
    pub mapping_key: String,
    /// `true` only when this call created the session.
    pub created: bool,
}

/// A Feishu `im.message.reaction.created_v1` event (ids only). Bot-authored
/// reactions (`operator_type = "app"` — every ack/settle the bot adds)
/// are filtered at the adapter and never reach the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionNotice {
    /// The reacted-to message (the event carries no chat id).
    pub message_id: String,
    /// Feishu `emoji_type` (e.g. `THUMBSUP`, `DONE`).
    pub emoji_type: String,
    /// The reacting user's open id.
    pub operator_open_id: String,
    /// `event.action_time`, unix **milliseconds**.
    pub action_time: Option<i64>,
}

/// A reaction target's session-routing info plus a body excerpt — the
/// reaction event carries only the message id, so one platform GET
/// resolves where the reaction landed.
#[derive(Debug, Clone)]
pub struct ReactionTarget {
    pub chat_id: String,
    /// Present when the reacted message lives inside a thread.
    pub thread_id: Option<String>,
    /// Thread root message id (the canonical session key for in-thread
    /// messages), when the platform reports it.
    pub root_id: Option<String>,
    /// Short excerpt of the reacted message's body (adapter-truncated;
    /// empty for non-text bodies) so the steered feedback is
    /// self-contained.
    pub excerpt: String,
}

/// A Feishu `drive.notice.comment_add_v1` event (ids only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocCommentNotice {
    pub file_token: String,
    /// docx/sheet/bitable/...
    pub file_type: String,
    pub comment_id: String,
    /// The triggering reply inside the comment thread (`None` only on
    /// older/unexpected event shapes — `add_comment` events carry the
    /// first reply's id too).
    pub reply_id: Option<String>,
    /// `notice_meta.from_user_id.open_id` — the comment's author.
    pub commenter_open_id: String,
    /// Whether the comment @-mentioned the bot (the trigger condition).
    pub is_mentioned: bool,
    /// `add_comment` / `add_reply` (other values are filtered out).
    pub notice_type: String,
    /// `header.create_time`, unix **milliseconds**.
    pub create_time: Option<i64>,
}

/// Doc-comment provenance/routing: which document and comment thread a
/// message came from, and where the session's replies go. (The triggering
/// reply id lives only on `DocCommentNotice` and in the meta header —
/// delivery always targets the comment thread, not the individual reply.)
///
/// `comment_id` is the **delivery target**: the real comment thread id for
/// a partial (anchored) comment, or the [`WHOLE_COMMENT_ID`] sentinel for a
/// whole-document comment (whose answer posts as a new whole comment). It
/// is session state: a document's session is shared by all its comment
/// threads, so the target moves with each trigger and is persisted on the
/// mapping row (its `reply_msg_id` column), not baked into the session key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocCommentRef {
    pub file_token: String,
    pub file_type: String,
    pub comment_id: String,
}

/// A fetched doc comment (`batch_query` covers whole and partial comments
/// alike — the single-comment GET serves whole comments only).
#[derive(Debug, Clone)]
pub struct DocCommentDetail {
    /// Whole-document comment (vs. partial/anchored to a text selection).
    /// `None` when `batch_query` has not caught up with the event yet
    /// (read lag) — the session-mapping decision needs this, so the
    /// caller retries while it is unknown.
    pub is_whole: Option<bool>,
    /// The quoted source text (partial comments only).
    pub quote: Option<String>,
    /// The comment thread's replies, in thread order.
    pub replies: Vec<DocCommentReplyLite>,
}

/// One reply inside a doc comment thread, text already extracted.
#[derive(Debug, Clone)]
pub struct DocCommentReplyLite {
    pub reply_id: String,
    /// Commenter `open_id`.
    pub user_id: String,
    /// Unix seconds (the comment API's native precision).
    pub create_time: i64,
    pub text: String,
    /// Authored by the bot itself — excluded from injected thread history
    /// (those turns are already in the session as assistant messages).
    pub is_from_bot: bool,
}

/// Sentinel delivery target for a whole-document comment: whole comments
/// (the doc's bottom comment area) take no thread replies — the reply API
/// rejects them (platform error 1069302) — so the answer posts as a NEW
/// whole comment. Platform comment ids are numeric, so `"whole"` never
/// collides. Stored as the session's current delivery target for a
/// whole-comment trigger.
pub(crate) const WHOLE_COMMENT_ID: &str = "whole";

/// The session mapping key for a doc-comment session:
/// `doc:{file_type}:{file_token}` — **one session per document**, shared by
/// every comment thread of that document. The delivery target (which
/// comment thread the current run's answer goes to, or [`WHOLE_COMMENT_ID`]
/// for a whole comment) is deliberately NOT in the key: it changes per
/// triggering comment, so it rides the mapping row's `reply_msg_id` column
/// instead and [`parse_doc_comment_mapping_key`] callers read it back. None
/// of the segments can contain `:` (platform ids are alphanumeric).
pub(crate) fn doc_comment_session_key(file_type: &str, file_token: &str) -> String {
    format!("doc:{file_type}:{file_token}")
}

/// The thread-history cursor container for one doc comment thread:
/// `doc:{file_type}:{file_token}:{comment_id}`. Distinct from the session
/// key — history dedup stays **per comment thread** even though the session
/// is per document. Only ever names a `channel_history_cursors` row; never
/// parsed as a mapping key.
pub(crate) fn doc_comment_history_key(
    file_type: &str,
    file_token: &str,
    comment_id: &str,
) -> String {
    format!("doc:{file_type}:{file_token}:{comment_id}")
}

/// Parse a doc-comment session mapping key (`doc:{file_type}:{file_token}`)
/// into its [`DocCommentRef`]. Strict three-segment shape; anything else is
/// a plain chat/thread key → `None`. The `comment_id` is left empty — the
/// store fills it from the row's persisted delivery target (see
/// `SqliteChannelStore::find_routing_by_session`).
pub(crate) fn parse_doc_comment_mapping_key(key: &str) -> Option<DocCommentRef> {
    let mut parts = key.split(':');
    let (Some("doc"), Some(file_type), Some(file_token), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if file_type.is_empty() || file_token.is_empty() {
        return None;
    }
    Some(DocCommentRef {
        file_token: file_token.to_string(),
        file_type: file_type.to_string(),
        comment_id: String::new(),
    })
}

/// A Feishu cloud document's web URL (`https://feishu.cn/{file_type}/{file_token}` —
/// docx/sheet/bitable/... are isomorphic).
pub(crate) fn doc_link(file_type: &str, file_token: &str) -> String {
    format!("https://feishu.cn/{file_type}/{file_token}")
}

/// A Feishu cloud-document collaborator-permission application. The
/// applicant can be any mix of users / chats / departments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocPermissionRequest {
    pub file_token: String,
    /// docx/sheet/bitable/...
    pub file_type: String,
    /// `view` / `edit` / `full_access`
    pub permission: String,
    pub remark: Option<String>,
    /// `open_id` list.
    pub applicant_users: Vec<String>,
    /// `chat_id` list.
    pub applicant_chats: Vec<String>,
    /// department id list.
    pub applicant_departments: Vec<String>,
}

/// A card button callback (`card.action.trigger`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardAction {
    pub operator_open_id: String,
    /// Union id of the operator, when the platform provides it.
    pub operator_union_id: Option<String>,
    /// Chat the callback happened in (for feedback messages), when the
    /// platform provides it.
    pub chat_id: Option<String>,
    /// Message the button card lives in (for in-place card refresh),
    /// when the platform provides it.
    pub message_id: Option<String>,
    /// Callback token (feishu: delayed card update, 30 min TTL), when
    /// the platform provides it.
    pub token: Option<String>,
    /// Button value, e.g. `{"action": "approve"|"deny", "id": N}`, plus
    /// the legacy `option`/`checked` fold for select/checker clicks.
    pub value: serde_json::Value,
    /// Platform interaction payload verbatim — feishu: the callback's
    /// `action` object. It carries what the user entered per component
    /// type (`form_value`, `input_value`, `option`/`options`,
    /// `checked`, `timezone`, `tag`, `name`) next to the static
    /// `value`. Opaque to the kernel: the shape belongs to the
    /// platform, so new component types need no kernel change. May
    /// hold credentials a user typed — never log its values, only
    /// [`input_keys`].
    pub inputs: Option<serde_json::Value>,
    /// 平台回调信封 `header.event_id`（飞书卡片回调去重用；内部传递，不上 wire）。
    #[serde(skip)]
    pub event_id: Option<String>,
}

/// 手写 `Debug`：`inputs` 可能装着用户填的凭证（表单密码框）、`token`
/// 是 30 分钟内可改这张卡的授权，两者都只打有无。新增字段记得补进来。
impl std::fmt::Debug for CardAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CardAction")
            .field("operator_open_id", &self.operator_open_id)
            .field("operator_union_id", &self.operator_union_id)
            .field("chat_id", &self.chat_id)
            .field("message_id", &self.message_id)
            .field("token", &self.token.is_some())
            .field("value", &self.value)
            .field("inputs", &self.inputs.as_ref().map(input_keys))
            .field("event_id", &self.event_id)
            .finish()
    }
}

/// `inputs` 的顶层键名：日志与 `Debug` 只暴露形状，不暴露值——表单值
/// 可能含用户填写的凭证。非对象输入（畸形回调）按无键处理。
pub(crate) fn input_keys(inputs: &serde_json::Value) -> Vec<&str> {
    inputs
        .as_object()
        .map(|o| o.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

impl CardAction {
    /// `ext_` 用户卡片触发器的触发器名（`ext_` 前缀剥离后）；非 `ext_`
    /// 动作返回 `None`。前缀语义的**唯一提取点**——谓词与 dispatch
    /// 共用，防多处解析漂移。
    pub(crate) fn trigger_name(&self) -> Option<&str> {
        self.value["action"].as_str()?.strip_prefix("ext_")
    }

    /// `ext_` 用户卡片触发器豁免 channel 用户闸：权限归触发器脚本自管
    /// （`operator_open_id` 在 stdin 里，脚本自行判断），闸不代劳。
    pub(crate) fn bypasses_user_gate(&self) -> bool {
        self.trigger_name().is_some()
    }
}

/// Runtime info about a channel, for UI listing
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ChannelInfo {
    pub name: String,
    pub status: ChannelStatus,
}

/// The kind of a channel session mapping (the `kind` column).
///
/// `Watch` marks a chat's session as its observer (see `/watch` and
/// `hub/watch.rs`): every message of the chat is mirrored to it, but the
/// channel delivers NOTHING for it — the flag is checked at every exit
/// where the channel would speak for a session (event-forwarder
/// dispatch, and thereby cards/typing/settle/notify). There is exactly
/// ONE session per chat: `/watch on` flips its mapping to `Watch`,
/// `/watch off` flips back to `Normal` — same session, same memory,
/// only the mode changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingKind {
    Normal,
    Watch,
}

impl MappingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Watch => "watch",
        }
    }

    /// DB parse: unknown/absent values degrade to `Normal` (rows written
    /// before the column existed carry the `'normal'` default anyway).
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "watch" => Self::Watch,
            _ => Self::Normal,
        }
    }
}

/// Runtime routing info for a session that belongs to an external channel.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRouting {
    pub channel_name: String,
    pub external_chat_id: String,
    pub reply_msg_id: Option<String>,
    /// The session's mapping key (the conversation-scope key the mapping is
    /// stored under): the chat id for chat-level sessions, the thread
    /// root/thread id for thread sessions, the `doc:…` document key
    /// for doc-comment sessions. Used to match run subscriptions.
    pub mapping_key: String,
    /// Delivery target for doc-comment sessions (the document from
    /// `mapping_key` plus the comment thread recorded on the row's
    /// `reply_msg_id`); `None` for ordinary chat-routed sessions.
    pub doc_comment: Option<DocCommentRef>,
    /// Normal conversation session or watch observer (see [`MappingKind`]).
    pub kind: MappingKind,
}

/// Result of a `set_channel_watch` query or switch (shared by the RPC and
/// the `/watch` command). `session_id` names the chat's session whenever
/// its mapping row exists — on or off, it is the same session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ChannelWatchStatus {
    pub on: bool,
    pub session_id: Option<String>,
}

impl SessionRouting {
    /// An actively-watched chat's session gets no channel delivery of any
    /// kind. (Off = `Normal` — an ordinary session, delivered as usual.)
    pub fn is_watch(&self) -> bool {
        matches!(self.kind, MappingKind::Watch)
    }
}

// ── Store trait ──────────────────────────────────────────────────────

#[async_trait::async_trait]
pub trait ChannelStore: Send + Sync {
    async fn save_mapping(
        &self,
        channel_name: &str,
        mapping_key: &str,
        session_id: &SessionId,
        actual_chat_id: &str,
        reply_msg_id: Option<&str>,
        kind: MappingKind,
    ) -> KernelResult<()>;

    async fn find_mapping(
        &self,
        channel_name: &str,
        mapping_key: &str,
    ) -> KernelResult<Option<SessionId>>;

    async fn list_mappings(&self, channel_name: &str) -> KernelResult<Vec<(String, SessionId)>>;

    /// Find routing info for a session (actual `chat_id` and `reply_msg_id`).
    async fn find_routing_by_session(
        &self,
        session_id: &SessionId,
    ) -> KernelResult<Option<SessionRouting>>;

    /// Delete a channel session mapping
    async fn delete_mapping(&self, channel_name: &str, mapping_key: &str) -> KernelResult<()>;

    /// Delete all mappings belonging to the given sessions (used by gc).
    /// Returns the number of rows deleted.
    async fn delete_by_sessions(&self, session_ids: &[SessionId]) -> KernelResult<u64>;

    /// The history cursor for a container (thread or chat): the
    /// `create_time` (unix **milliseconds**, same precision as the
    /// platform) of the message last consumed as agent context. `None` =
    /// never consumed (first trigger).
    async fn get_history_cursor(
        &self,
        channel_name: &str,
        container_id: &str,
    ) -> KernelResult<Option<i64>> {
        let _ = (channel_name, container_id);
        Ok(None)
    }

    /// Advance the history cursor after a successful fetch+delivery.
    async fn set_history_cursor(
        &self,
        channel_name: &str,
        container_id: &str,
        cursor_ts: i64,
    ) -> KernelResult<()> {
        let _ = (channel_name, container_id, cursor_ts);
        Ok(())
    }

    /// The conversation-level `require_mention` override for a container
    /// (thread or chat), set at runtime via `/mention on|off`. `None` =
    /// no override (the parent scope or channel config applies).
    async fn get_mention_override(
        &self,
        channel_name: &str,
        container_id: &str,
    ) -> KernelResult<Option<bool>> {
        let _ = (channel_name, container_id);
        Ok(None)
    }

    /// Set or replace the container's `require_mention` override.
    async fn set_mention_override(
        &self,
        channel_name: &str,
        container_id: &str,
        require_mention: bool,
    ) -> KernelResult<()> {
        let _ = (channel_name, container_id, require_mention);
        Ok(())
    }

    /// Remove the container's override, falling back to the parent scope
    /// (thread → chat → channel config).
    async fn clear_mention_override(
        &self,
        channel_name: &str,
        container_id: &str,
    ) -> KernelResult<()> {
        let _ = (channel_name, container_id);
        Ok(())
    }

    /// The chat-level `reply_in_thread` override, set at runtime via
    /// `/threads on|off`. `None` = no override (the channel config
    /// applies). Chat-scoped only: threads are a product of the mode,
    /// not an override target.
    async fn get_rit_override(
        &self,
        channel_name: &str,
        chat_id: &str,
    ) -> KernelResult<Option<bool>> {
        let _ = (channel_name, chat_id);
        Ok(None)
    }

    /// Set or replace the chat's `reply_in_thread` override.
    async fn set_rit_override(
        &self,
        channel_name: &str,
        chat_id: &str,
        reply_in_thread: bool,
    ) -> KernelResult<()> {
        let _ = (channel_name, chat_id, reply_in_thread);
        Ok(())
    }

    /// Remove the chat's override, falling back to the channel config.
    async fn clear_rit_override(&self, channel_name: &str, chat_id: &str) -> KernelResult<()> {
        let _ = (channel_name, chat_id);
        Ok(())
    }

    /// The mapping row's session and kind in one read (watch queries and
    /// the tee's state re-read; `None` when no row exists).
    async fn find_mapping_kind(
        &self,
        channel_name: &str,
        mapping_key: &str,
    ) -> KernelResult<Option<(SessionId, MappingKind)>>;

    /// Targeted update of an existing mapping row: refresh the reply
    /// anchor and/or flip the kind. No-op when both are `None` (or the
    /// row is gone). Kind flips are deliberately explicit — the upsert in
    /// `save_mapping` only writes `kind` on the create path, so a racing
    /// conversation dispatch can never silently flip a watched row back.
    async fn update_mapping(
        &self,
        channel_name: &str,
        mapping_key: &str,
        reply_msg_id: Option<&str>,
        kind: Option<MappingKind>,
    ) -> KernelResult<()>;

    /// Sessions whose mapping is currently `Watch`-kind (the `/sessions`
    /// 👁 marker).
    async fn list_watch_sessions(&self, channel_name: &str) -> KernelResult<Vec<SessionId>>;

    /// Persist a doc-permission application as a pending approval row.
    /// Deduplicates on (channel, file, permission, applicant sets) while a
    /// pending row exists — ws redelivery carries no unique event id, so
    /// this is the best dedup key. Returns `None` on a duplicate.
    async fn save_perm_request(
        &self,
        channel_name: &str,
        req: &DocPermissionRequest,
    ) -> KernelResult<Option<i64>>;

    /// Record the notification card message ids for later terminal-state
    /// updates (one id in group mode, one per admin in DM mode).
    async fn set_perm_notify_msgs(&self, id: i64, msg_ids: &[String]) -> KernelResult<()>;

    /// List a channel's pending applications, oldest first.
    async fn list_pending_perm_requests(
        &self,
        channel_name: &str,
    ) -> KernelResult<Vec<PermRequestRow>>;

    /// Conditionally flip a pending request to `status` ("approved" /
    /// "denied"), returning the row only when this call won the race —
    /// concurrent resolutions (buttons and commands alike) take effect
    /// exactly once.
    async fn resolve_perm_request(
        &self,
        id: i64,
        status: &str,
        resolved_by: &str,
        resolved_perm: Option<&str>,
    ) -> KernelResult<Option<PermRequestRow>>;

    /// Reopen a request whose grant API call failed after winning the
    /// resolve race: back to pending, resolution fields cleared.
    async fn reopen_perm_request(&self, id: i64) -> KernelResult<()>;

    /// Subscribe a user to run-completion notifications for a conversation
    /// scope (`scope_key` = mapping key: chat id for chat level, thread
    /// key for threads). `target_chat_id = None` notifies the subscriber
    /// by DM. Upserts on (channel, scope, subscriber).
    async fn save_run_subscription(
        &self,
        channel_name: &str,
        scope_key: &str,
        chat_id: &str,
        recursive: bool,
        subscriber_open_id: &str,
        target_chat_id: Option<&str>,
    ) -> KernelResult<()>;

    /// Remove a user's subscription for a scope; returns rows deleted.
    async fn remove_run_subscription(
        &self,
        channel_name: &str,
        scope_key: &str,
        subscriber_open_id: &str,
    ) -> KernelResult<u64>;

    /// Subscriptions matching a finished run: exact scope match
    /// (`scope_key` = the run's mapping key) plus recursive chat-level
    /// subscriptions (`chat_id` = the run's actual chat).
    async fn list_matching_run_subscriptions(
        &self,
        channel_name: &str,
        scope_key: &str,
        chat_id: &str,
    ) -> KernelResult<Vec<RunSubscriptionRow>>;
}

/// A persisted doc-permission application row.
#[derive(Debug, Clone)]
pub struct PermRequestRow {
    pub id: i64,
    pub channel_name: String,
    pub file_token: String,
    pub file_type: String,
    pub permission: String,
    pub remark: Option<String>,
    pub applicant_users: Vec<String>,
    pub applicant_chats: Vec<String>,
    pub applicant_departments: Vec<String>,
    pub status: String,
    pub notify_msg_ids: Vec<String>,
    pub resolved_by: Option<String>,
    pub resolved_perm: Option<String>,
    pub created_at: String,
}

/// A persisted run-completion subscription row.
#[derive(Debug, Clone)]
pub struct RunSubscriptionRow {
    pub id: i64,
    pub channel_name: String,
    /// The subscribed conversation scope (mapping key: chat id at chat
    /// level, thread key in threads).
    pub scope_key: String,
    /// The chat the scope belongs to (for recursive matching).
    pub chat_id: String,
    /// Chat-level subscriptions only: also match runs in this chat's
    /// threads.
    pub recursive: bool,
    pub subscriber_open_id: String,
    /// Where to send the notification; `None` = DM the subscriber.
    pub target_chat_id: Option<String>,
    pub created_at: String,
}

// ── Platform adapter trait ─────────────────────────────────────────

/// Platform adapter: converts between external platform protocol and kernel
/// `ContentBlocks`.  Business logic (session management, access control) lives
/// in `ChannelManager`; the adapter only does protocol conversion and I/O.
#[async_trait::async_trait]
pub trait PlatformAdapter: Send + Sync {
    /// Start receiving messages from the platform.
    ///
    /// This should run until `cancel` is triggered.
    /// Received messages and platform events are sent through `incoming`.
    async fn run_receiver(
        &self,
        incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError>;

    /// Attach the hub's raw-event subscriber counter. Adapters that emit
    /// [`ChannelEvent::Raw`] clone platform payloads only when it is > 0.
    /// Default no-op so test mocks need no plumbing.
    fn set_raw_subscriber_count(&self, _count: RawEventCounter) {}

    /// 消息判重键：hub 在 dispatch 出队后、处理前原子判重（默认不去重）。
    /// 不在 adapter 入队前抑制副本，避免队列丢弃连带丢掉对端可用副本。
    fn message_dedup_hint(&self, _msg: &ChannelMessage) -> Option<dedup::DedupHint> {
        None
    }

    /// 非消息平台事件的判重键：hub 在 gate 移交处理前原子判重（默认不去重）。
    fn event_dedup_hint(&self, _event: &ChannelEvent) -> Option<dedup::DedupHint> {
        None
    }

    /// 蓝绿重建探活：等待 adapter 首次连接就绪（或明确失败）并报告
    /// 结果。凭据类错误常在 receiver 里无限重试、永不上浮——reconcile
    /// 的 Rebuild 以此为准决定切换还是保留旧连接。
    ///
    /// 刻意没有默认实现：默认「立即就绪」等于盲切，凭据改错会杀掉好
    /// 连接换一个永远连不上的。每个适配器必须自己回答「怎么算连上了」
    /// （feishu 看 ws 握手结果，telegram 用一次 `getMe` 分辨坏 token）。
    async fn await_ready(&self, timeout: std::time::Duration) -> bool;

    /// Send a message (text, image, etc.) back to the platform.
    ///
    /// `reply_msg_id` is the original message ID to reply to. For Feishu, this
    /// is used with the reply API to place the response in the same thread.
    ///
    /// Returns the platform message ID of the sent message when available
    /// (used by observability to react on the last content message).
    async fn send_message(
        &self,
        external_chat_id: &str,
        blocks: Vec<ContentBlock>,
        reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError>;

    /// Send a raw card message (platform-specific card JSON), returning its
    /// message ID for later [`update_card`](Self::update_card) calls.
    ///
    /// Default implementation returns `Ok(None)` — platforms without card
    /// support simply skip status cards.
    async fn send_card(
        &self,
        _external_chat_id: &str,
        _card_json: &str,
        _reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }

    /// Send a raw card message directly to a user (DM / p2p), returning
    /// its message ID for later [`update_card`](Self::update_card) calls.
    /// Default: unsupported on this platform.
    async fn send_direct_card(
        &self,
        _user_id: &str,
        _card_json: &str,
    ) -> Result<Option<String>, ChannelError> {
        Err(ChannelError::Platform(
            "direct card not supported for this platform".into(),
        ))
    }

    /// Grant collaborator permission on an app-owned document to every
    /// applicant of a doc-permission request (users, chats, departments).
    /// Default: unsupported on this platform.
    async fn grant_doc_permission(
        &self,
        _file_token: &str,
        _file_type: &str,
        _req: &DocPermissionRequest,
        _perm: &str,
    ) -> Result<(), ChannelError> {
        Err(ChannelError::Platform(
            "doc permission grant not supported for this platform".into(),
        ))
    }

    /// Fetch a document's display title for notification cards. Default:
    /// `None` — cards fall back to the raw file token.
    async fn fetch_doc_title(&self, _file_token: &str, _file_type: &str) -> Option<String> {
        None
    }

    /// Fetch one doc comment by id (Feishu `batch_query` — covers whole and
    /// partial comments alike; the single-comment GET serves whole
    /// comments only). `Ok(None)` = the comment is gone (deleted).
    /// Default: unsupported.
    async fn fetch_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        _comment_id: &str,
    ) -> Result<Option<DocCommentDetail>, ChannelError> {
        Ok(None)
    }

    /// Reply to a doc comment thread with one plain-text chunk. Whole
    /// comments can't take thread replies (platform error 1069302) — the
    /// adapter falls back to posting a new whole comment. Chunking is the
    /// caller's job. Returns the created reply/comment id when available.
    /// Default: unsupported.
    async fn reply_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        _comment_id: &str,
        _text: &str,
    ) -> Result<Option<String>, ChannelError> {
        Err(ChannelError::Platform(
            "doc comment reply not supported for this platform".into(),
        ))
    }

    /// Add a reaction to a doc comment reply (the ack for an accepted
    /// comment trigger; keyed by the reply's id). Best-effort — default:
    /// silent no-op for platforms without the concept.
    async fn react_doc_comment(
        &self,
        _file_token: &str,
        _file_type: &str,
        _reply_id: &str,
        _emoji: &str,
    ) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Update a previously sent card message in place.
    ///
    /// Default implementation does nothing for platforms that don't support it.
    async fn update_card(&self, _message_id: &str, _card_json: &str) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Whether the platform supports status cards (`send_card`/`update_card`).
    /// When false, the hub falls back to typing indicators for run progress.
    fn supports_status_card(&self) -> bool {
        false
    }

    /// Send a reaction (emoji) to a message on the platform.
    ///
    /// `emoji` is a platform-specific emoji identifier (Feishu `emoji_type`).
    /// `external_chat_id` is unused by platforms whose message IDs are
    /// globally unique (Feishu) — callers pass `""` there.
    /// Returns the reaction ID when available (needed for removal).
    /// Default implementation does nothing for platforms that don't support it.
    async fn send_reaction(
        &self,
        _external_chat_id: &str,
        _message_id: &str,
        _emoji: &str,
    ) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }

    /// Remove a reaction previously added by the bot (`reaction_id` from
    /// [`send_reaction`](Self::send_reaction)). Re-adding the same emoji
    /// on the same message is deduplicated by platforms (no new event, no
    /// re-notification), so repeated signals delete-then-re-add instead.
    /// Default implementation does nothing for platforms that don't
    /// support it.
    async fn delete_reaction(
        &self,
        _external_chat_id: &str,
        _message_id: &str,
        _reaction_id: &str,
    ) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Send a typing action to indicate the bot is processing.
    ///
    /// Default implementation does nothing for platforms that don't support it.
    async fn send_typing(&self, _external_chat_id: &str) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Send multiple files to the platform.
    ///
    /// `reply_msg_id` is forwarded the same way as in `send_message`.
    /// Default implementation does nothing for platforms that don't support it yet.
    async fn send_files(
        &self,
        _external_chat_id: &str,
        _files: &[(&std::path::Path, Option<&str>)],
        _reply_msg_id: Option<&str>,
    ) -> Result<(), ChannelError> {
        Err(ChannelError::Platform(
            "send_files not supported for this platform".into(),
        ))
    }

    /// Upload one image file and return an opaque platform handle for
    /// inline rendering in a subsequent message/card (Feishu
    /// `image_key`) — without sending anything yet. `Ok(None)` = the
    /// platform has no upload-only image API or the file is not an
    /// image; the caller then keeps the file on the regular
    /// [`send_files`](Self::send_files) path. Default: `Ok(None)`.
    async fn upload_image(&self, _path: &std::path::Path) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }

    /// Fetch recent messages of a container (thread or chat), newest-first
    /// up to `limit` (platform-capped at 50), strictly newer than
    /// `since_ts` (unix **milliseconds**; `None` = fetch the latest page).
    /// Note: one page only — bot/deleted messages filtered after the fetch
    /// can shrink the result below `limit` (no top-up fetch). Used to
    /// inject recent-chat context when the bot is triggered. Default: no
    /// history (platforms without a history API or where it isn't
    /// implemented).
    async fn fetch_history(
        &self,
        _container: &HistoryContainer,
        _since_ts: Option<i64>,
        _limit: usize,
    ) -> Result<Vec<HistoryMessage>, ChannelError> {
        Ok(Vec::new())
    }

    /// Fetch a single message by id, for quoted-reply context injection.
    /// Unlike the history fetch, bot messages are kept — quoting the bot's
    /// own answer is a primary use case. Default: unsupported.
    async fn fetch_message(
        &self,
        _message_id: &str,
    ) -> Result<Option<HistoryMessage>, ChannelError> {
        Ok(None)
    }

    /// Locate a reaction target: which chat/thread the reacted message
    /// lives in, plus a short body excerpt. One platform API call per
    /// invocation — the reaction event itself carries only the message
    /// id. `None` = message gone (deleted). Default: unsupported (the
    /// reaction feature stays inert on such platforms).
    async fn fetch_reaction_target(
        &self,
        _message_id: &str,
    ) -> Result<Option<ReactionTarget>, ChannelError> {
        Ok(None)
    }

    /// The root message id of a platform thread (the message the thread
    /// hangs off). Resolves the canonical thread key (see
    /// `effective_mapping_key`) when the event payload doesn't carry
    /// `root_id`. Implementations should cache successful lookups —
    /// callers may invoke this once per in-thread message. Default:
    /// unsupported (no threads).
    async fn thread_root_id(&self, _thread_id: &str) -> Result<Option<String>, ChannelError> {
        Ok(None)
    }

    /// Build a user-clickable link that jumps to a message in the client
    /// (Feishu applink). May cost one platform API call (the jump link
    /// needs the message's position). Default: unsupported — `None`.
    async fn message_link(&self, _chat_id: &str, _message_id: &str) -> Option<String> {
        None
    }

    /// Build a user-clickable link that jumps to a chat itself (Feishu
    /// applink) — the fallback when a session has no message to anchor
    /// to. Default: unsupported — `None`.
    async fn chat_link(&self, _chat_id: &str) -> Option<String> {
        None
    }

    /// Build a user-clickable link that jumps to the thread containing
    /// `message_id` (no in-thread position — just the conversation).
    /// May cost one platform API call (the thread id is read off the
    /// message). Default: unsupported — `None`.
    async fn thread_link(&self, _chat_id: &str, _message_id: &str) -> Option<String> {
        None
    }

    /// Fetch a chat's display name (for human-friendly notification
    /// text). Best-effort; default: unsupported — `None`.
    async fn fetch_chat_name(&self, _chat_id: &str) -> Option<String> {
        None
    }

    /// Fetch a user's display name by open id (to attribute quoted context
    /// in notifications). Best-effort: deployments without contact
    /// permission simply return `None`. Default: unsupported — `None`.
    async fn fetch_user_name(&self, _open_id: &str) -> Option<String> {
        None
    }

    /// Download one image attached to a message as an `ImageUrl` content
    /// block. `image_key` is opaque and platform-specific: from
    /// [`ChannelMessage::image_keys`] (deferred receive-path download,
    /// post-gate) or [`HistoryMessage::image_keys`] (history injection).
    /// Default: unsupported.
    async fn download_message_image(
        &self,
        _message_id: &str,
        _image_key: &str,
    ) -> Result<ContentBlock, ChannelError> {
        Err(ChannelError::Platform(
            "image download not supported for this platform".into(),
        ))
    }

    /// Download a file attachment (`file`/`audio`/`media`) of a message
    /// into `dest_dir`, capped at `max_bytes` (the caller decides the
    /// cap; the hub uses this for `[file: … (lark_file_key: …)]`
    /// placeholders, post-gate only — see `hub::fetch_message_files`).
    /// Returns [`FileFetch::Oversize`] without writing anything when the
    /// file exceeds the cap. `name` is a display name; implementations
    /// sanitize it to a bare file name. Default: unsupported.
    async fn download_message_file(
        &self,
        _message_id: &str,
        _file_key: &str,
        _name: &str,
        _dest_dir: &std::path::Path,
        _max_bytes: u64,
    ) -> Result<FileFetch, ChannelError> {
        Err(ChannelError::Platform(
            "file download not supported for this platform".into(),
        ))
    }
}

/// A thread or chat a history fetch targets.
#[derive(Debug, Clone)]
pub enum HistoryContainer {
    Chat(String),
    Thread(String),
}

impl HistoryContainer {
    /// The platform id of the container (`chat_id` or `thread_id`).
    pub fn id(&self) -> &str {
        match self {
            Self::Chat(id) | Self::Thread(id) => id,
        }
    }

    /// Human-readable scope label for command replies.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Chat(_) => "chat",
            Self::Thread(_) => "thread",
        }
    }
}

/// One message from a container's history, ready for context assembly.
#[derive(Debug, Clone)]
pub struct HistoryMessage {
    /// Platform message id (used to drop the triggering message itself).
    pub message_id: String,
    /// Unix milliseconds (the platform's native precision — cursors keep
    /// it too, so two messages in one second can't be skipped by a
    /// truncated comparison).
    pub create_time: i64,
    /// Full open id of the sender (attribution).
    pub sender_id: String,
    /// Sender display name resolved by the platform (cached; `None` =
    /// no contact permission, bot sender, or unresolved). Rendering
    /// falls back to the bare `sender_id`.
    pub sender_name: Option<String>,
    /// Extracted text (non-text messages become a `[type]` placeholder).
    pub text: String,
    /// Opaque platform keys of images attached to this message (Feishu
    /// `image_key`s from `image` messages and post `img` runs). Each is
    /// downloadable via [`PlatformAdapter::download_message_image`].
    pub image_keys: Vec<String>,
    /// The message this one quote-replies to, when any — lets quoted
    /// injection walk the quote chain (a quoted message's own quoted
    /// context would otherwise be lost).
    pub parent_id: Option<String>,
}

impl HistoryMessage {
    /// Sender for context lines: `名字 (open_id)` when a display name
    /// resolved (sanitized like the event envelope's `[from: …]`), else
    /// the bare id. The id stays visible so the agent can still
    /// @-mention the sender.
    pub fn sender_display(&self) -> String {
        match self
            .sender_name
            .as_deref()
            .and_then(header::sanitize_header_name)
        {
            Some(name) => format!("{name} ({})", self.sender_id),
            None => self.sender_id.clone(),
        }
    }

    /// Short sender form for inline quote snippets (capped secondary
    /// context): the bare name when resolved, else the id.
    pub fn sender_short(&self) -> String {
        self.sender_name
            .as_deref()
            .and_then(header::sanitize_header_name)
            .unwrap_or_else(|| self.sender_id.clone())
    }
}

// ── Internal helper: access control ──────────────────────────────────

/// User-level gate for card-button callbacks: button clicks bypass the
/// message gate entirely, so its user rule is re-applied at the hub's
/// card-action router for every button — blocked users are refused;
/// when `allowed_users` is set the operator must be in it (empty
/// allowlist = open). A `chat_users` entry for the action's chat
/// (`chat_id`, when the platform provides it) authorizes the operator
/// regardless of `allowed_users` — same grant as the message gate.
/// Admin-gated surfaces stack `check_admin` in their handlers. Returns
/// the denial text on refusal.
pub(crate) fn check_user_access(
    config: &ChannelConfig,
    user_id: &str,
    chat_id: Option<&str>,
) -> Option<String> {
    if config.blocked_users.iter().any(|u| u == user_id) {
        return Some("Permission denied: blocked user.".to_string());
    }
    if let Some(chat_id) = chat_id {
        if config.chat_users_grant(chat_id, user_id) {
            return None;
        }
    }
    if !config.allowed_users.is_empty() && !config.allowed_users.iter().any(|u| u == user_id) {
        return Some("Permission denied: not in allowed_users.".to_string());
    }
    None
}

impl ChannelConfig {
    /// Whether `chat_users` grants `user_id` access to `chat_id` (the
    /// per-chat extra allowlist; `"*"` in the list = everyone). Shared
    /// by the message gate (`check_access`) and the card-action gate
    /// (`check_user_access`).
    fn chat_users_grant(&self, chat_id: &str, user_id: &str) -> bool {
        self.chat_users
            .get(chat_id)
            .is_some_and(|users| users.iter().any(|u| u == "*" || u == user_id))
    }

    pub fn check_access(&self, chat_id: &str, user_id: &str) -> Result<(), ChannelError> {
        if !self.enabled {
            return Err(ChannelError::Disabled(self.name.clone()));
        }

        // Blocklist wins over allowlist
        if self.blocked_chats.contains(&chat_id.to_string()) {
            return Err(ChannelError::AccessDenied {
                chat_id: chat_id.to_string(),
                user_id: user_id.to_string(),
                reason: AccessDeniedReason::BlockedChat,
            });
        }
        if self.blocked_users.contains(&user_id.to_string()) {
            return Err(ChannelError::AccessDenied {
                chat_id: chat_id.to_string(),
                user_id: user_id.to_string(),
                reason: AccessDeniedReason::BlockedUser,
            });
        }

        // Per-chat grant: a pair listed in `chat_users` is authorized
        // outright — the global allowlists below don't apply to it.
        // Thread messages carry the group's chat_id, so threads
        // inherit the entry.
        if self.chat_users_grant(chat_id, user_id) {
            return Ok(());
        }

        // If allowlist is specified, check it
        if !self.allowed_chats.is_empty() && !self.allowed_chats.contains(&chat_id.to_string()) {
            return Err(ChannelError::AccessDenied {
                chat_id: chat_id.to_string(),
                user_id: user_id.to_string(),
                reason: AccessDeniedReason::ChatNotAllowed,
            });
        }
        if !self.allowed_users.is_empty() && !self.allowed_users.contains(&user_id.to_string()) {
            return Err(ChannelError::AccessDenied {
                chat_id: chat_id.to_string(),
                user_id: user_id.to_string(),
                reason: AccessDeniedReason::UserNotAllowed,
            });
        }

        Ok(())
    }
}

/// Convert a slice of `ContentBlock`s into a single plain-text string for
/// external platform delivery. Thinking/redacted blocks are stripped to avoid
/// leaking internal reasoning. Non-text blocks (image, audio) are represented as
/// placeholders.
pub fn blocks_to_text(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => parts.push(text.clone()),
            // Skip thinking blocks — they are internal model reasoning and must
            // not be sent to end users on Telegram / Feishu.
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {}
            ContentBlock::ImageUrl { image_url } => {
                parts.push(format!("[image: {}]", image_url.url));
            }
            ContentBlock::Audio { audio } => {
                parts.push(format!("[audio: {}]", audio.format));
            }
        }
    }
    parts.join("\n")
}

pub mod store;

pub(crate) use hub::{
    btw as hub_btw, command as hub_command, context as hub_context, deliver as hub_deliver,
    delivery_pool, gate as hub_gate, handlers as hub_handlers, reaction as hub_reaction,
    routing as hub_routing, watch as hub_watch,
};

#[cfg(test)]
mod tests;
