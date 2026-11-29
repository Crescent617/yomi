use crate::event::Command;
pub use crate::notification::Notification;
use crate::permission::Level;
use crate::types::ContentBlock;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// ── Wire Protocol ────────────────────────────────────────────────────────

/// Wire protocol version. Bumped on any breaking change to the IPC schema.
/// 31: `Event::Btw` 是新枚举变体——旧客户端反序列化事件帧会直接失败
/// （连接被读端当致命错误掐断），属破坏性变更，必须让旧端在 Hello 处
/// 快速失败而不是在事件流上反复重连暴毙。
/// 32: `ReqMethod` 新增 `extension_install`/`list`/`remove`——老 daemon 收
/// 到未知变体的请求帧按 `InvalidData` 断连接（不是拒单帧），新客户端须
/// 在 Hello 处快速失败拿到干净的 WireProtocolMismatch，而不是含糊的
/// connection lost。
/// 33: `ReqMethod` 新增 `preview_system_prompt`——同上，Hello 处快速失败。
/// 34: extension cron 收养改 refresh 语义（6e058a03）——安装报告的
/// created/updated/untouched 值域变化，老客户端按旧语义解读会误判，同上升版。
/// 35: `ReqMethod` 新增 `fs_*` 系列（远程文件系统能力）——同上。
pub const WIRE_PROTOCOL_VERSION: u32 = 35;

/// All operations a client can request from the daemon.
///
/// The derived `JsonSchema` powers `yomi rpc --help`: heavy payload types are
/// stubbed with `#[schemars(with = ...)]` so the derive doesn't cascade
/// across the codebase — schemas there are indicative, not exhaustive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReqMethod {
    /// Handshake: client checks daemon wire protocol version.
    Hello,

    // ── Config ───────────────────────────────────────────────────────────
    GetConfig,
    SetConfig {
        content: String,
    },
    Restart,

    // ── Files ────────────────────────────────────────────────────────────
    /// Read a byte range of a daemon-side file (asset or declared
    /// attachment; see `crate::utils::file_read`). Attachment `base_dir`
    /// 缺省按 `<data_dir>/workspace` 解析。`offset` defaults to 0;
    /// `limit` defaults to a server-side chunk size, and `Some(0)` returns
    /// metadata only.
    ReadFile {
        source: crate::utils::file_read::FileSource,
        offset: Option<u64>,
        limit: Option<u64>,
    },

    // ── Remote fs（GUI 远程模式的文件系统能力，见 `utils::fs_ops`）──────
    /// 列 daemon 侧目录。`path` 缺省为 daemon 的 home，支持 `~` 展开；
    /// 目录在前排序，超上限截断（`truncated`）。symlink 只标注不跟随。
    FsListDir {
        path: Option<String>,
    },
    /// Stat daemon 侧路径（跟随 symlink）；不存在返回 `exists: false`，
    /// 不是错误。
    FsStat {
        path: String,
    },
    /// 读任意 daemon 侧文件的字节区间（与 `ReadFile` 同一分块编码；
    /// `ReadFile` 保持 asset/attachment 受限面不变）。
    FsReadFile {
        path: String,
        offset: Option<u64>,
        limit: Option<u64>,
    },
    /// 整文件写入（单发上限 4MB raw，推导见 `fs_ops::MAX_WRITE_BYTES`）。
    /// `expected_mtime_ms` 给定时做乐观并发校验，不匹配报 `fs_mtime_conflict`。
    FsWriteFile {
        path: String,
        data_base64: String,
        #[serde(default)]
        create_dirs: bool,
        #[serde(default)]
        expected_mtime_ms: Option<u64>,
    },
    /// 建目录（`recursive` 同 `mkdir -p`），返回规范化后的路径。
    FsCreateDir {
        path: String,
        #[serde(default)]
        recursive: bool,
    },

    // ── Project ──────────────────────────────────────────────────────────
    ListProjects,
    CreateProject {
        dir: String,
        name: Option<String>,
    },
    GetProject {
        project_id: String,
    },
    RenameProject {
        project_id: String,
        name: String,
    },
    DeleteProject {
        project_id: String,
    },

    // ── Session ──────────────────────────────────────────────────────────
    CreateSession {
        project_id: Option<String>,
        working_dir: Option<String>,
        /// 缺省时走配置 `auto_approve`
        auto_approve_level: Option<Level>,
        model_key: Option<String>,
    },
    RestoreSession {
        session_id: String,
    },
    ForkSession {
        parent_id: String,
        auto_approve_level: Level,
    },
    SendMessage {
        session_id: String,
        #[schemars(with = "serde_json::Value")]
        blocks: Vec<ContentBlock>,
    },
    /// Ask an ephemeral side question against the session's live context
    /// (`/btw`): a single tool-free streaming completion off a frozen
    /// snapshot, with the request prefix kept byte-identical to the agent
    /// loop's (prompt-cache reuse). Nothing is persisted; the answer
    /// streams as `btw` events carrying the returned `request_id`.
    Btw {
        session_id: String,
        question: String,
        /// Optional client-minted id for correlating events before the ack
        /// arrives; the daemon generates `btw_<ulid>` when absent.
        #[serde(default)]
        request_id: Option<String>,
    },
    ListSessionSkills {
        session_id: String,
    },
    Command {
        session_id: String,
        #[schemars(with = "serde_json::Value")]
        cmd: Command,
    },
    Subscribe {
        session_id: String,
        /// If provided, the server will first replay all buffered events
        /// with an `event_id` strictly greater than this value, then switch
        /// to real-time push. If the id is not found in the buffer (e.g.
        /// it was cleared by a `MessageAdded` event), the server replays
        /// the entire current buffer.
        #[serde(default)]
        #[schemars(with = "Option<String>")]
        after_event_id: Option<crate::types::EventId>,
    },
    Unsubscribe {
        session_id: String,
    },
    /// Subscribe to the live event stream of **all** sessions (real-time
    /// only, no replay — cross-session history is not buffered globally).
    ///
    /// This stream is independent of per-session `Subscribe` streams: an
    /// event is delivered once per overlapping subscription, so a client
    /// mixing both must deduplicate by `event_id`.
    SubscribeAll,
    UnsubscribeAll,
    ListSessions {
        project_id: Option<String>,
        scope: crate::storage::session::SessionListScope,
        /// `None` 不过滤；`Some([...])` 只返回这些来源的会话。
        #[serde(default)]
        origins: Option<Vec<crate::storage::SessionOrigin>>,
        before: Option<DateTime<Utc>>,
        limit: usize,
    },
    ListRunningSessions,
    ListSubagents {
        parent_session_id: String,
    },
    ListMessages {
        session_id: String,
    },
    ReadSessionJsonl {
        session_id: String,
        before_offset: Option<u64>,
        after_offset: Option<u64>,
    },
    GetSession {
        session_id: String,
    },
    /// Rules in effect for a session (channel + session layers).
    GetRules {
        session_id: String,
    },
    GetCheckpoints {
        session_id: String,
    },
    GetTodos {
        session_id: String,
    },
    RenameSession {
        session_id: String,
        title: String,
    },
    PinSession {
        session_id: String,
        icon_emoji: Option<String>,
    },
    UnpinSession {
        session_id: String,
    },
    SetPinnedSessionEmoji {
        session_id: String,
        icon_emoji: Option<String>,
    },
    ListPinnedSessions,
    ShutdownSession {
        session_id: String,
    },
    DeleteSession {
        session_id: String,
    },
    ClearSession {
        session_id: String,
    },
    /// Pending mailbox contents (steer + queued user messages), FIFO.
    MailboxSnapshot {
        session_id: String,
    },
    /// Retract one pending mailbox item. Result: `{ removed: bool }`.
    RemoveMailboxItem {
        session_id: String,
        item_id: String,
    },
    /// Promote a queued user message to a steer (atomic server-side
    /// move). Result: `{ moved: bool }`.
    SteerMailboxItem {
        session_id: String,
        item_id: String,
    },
    /// Clear pending mailbox items by scope without cancelling the run.
    /// Result: `{ removed: usize }`.
    ClearMailbox {
        session_id: String,
        scope: crate::comms::MailboxScope,
    },

    // ── Favorites ────────────────────────────────────────────────────────
    AddFavorite {
        #[schemars(with = "serde_json::Value")]
        input: crate::storage::AddFavoriteInput,
    },
    RemoveFavorite {
        favorite_id: String,
    },
    RemoveFavoriteByMessage {
        session_id: String,
        message_id: String,
    },
    ListFavorites {
        query: Option<String>,
        limit: usize,
        offset: usize,
    },
    UpdateFavoriteNote {
        favorite_id: String,
        note: Option<String>,
    },

    // ── Cron Job ─────────────────────────────────────────────────────────
    CreateCronJob {
        name: String,
        schedule: String,
        #[schemars(with = "serde_json::Value")]
        action: crate::cron::CronAction,
        max_runs: Option<u32>,
        expires_at: Option<DateTime<Utc>>,
        /// 传感器闸门命令（可选）：每次调度触发前先执行，exit 0 才放行。
        /// Option 字段缺失按 None 处理，老客户端兼容，无需升协议版本。
        precheck: Option<String>,
    },
    ListCronJobs {
        status: Option<String>,
        limit: usize,
    },
    GetCronJob {
        job_id: String,
    },
    UpdateCronJob {
        job_id: String,
        name: Option<String>,
        schedule: Option<String>,
        #[schemars(with = "Option<serde_json::Value>")]
        action: Option<crate::cron::CronAction>,
        status: Option<String>,
        /// `None` = 不变；`Some(0)` = 恢复不限次数
        max_runs: Option<u32>,
        /// `None` = 不变；`Some(NEVER_EXPIRES)` = 恢复永不过期
        expires_at: Option<DateTime<Utc>>,
        /// `None` = 不变；`Some("")` = 清除闸门；`Some(cmd)` = 设置闸门
        precheck: Option<String>,
    },
    /// Trigger a cron job manually (execute immediately, record result).
    TriggerCronJob {
        job_id: String,
    },

    DeleteCronJob {
        job_id: String,
    },

    // ── Usage ───────────────────────────────────────────────────────
    GetUsageSummary {
        days: Option<i64>,
    },
    GetDailyUsage {
        days: i64,
    },
    GetModelUsage {
        days: i64,
    },
    GetModelUsageSince {
        start: chrono::DateTime<chrono::Utc>,
    },
    GetUsageRecords {
        before_id: Option<String>,
        limit: usize,
    },

    // ── Channel ────────────────────────────────────────────────────
    ListChannels,
    /// Open a platform thread in a chat and run `text` in a fresh
    /// session bound to it (a `/thread` trigger without a human
    /// message). Result: session id, anchor (root) message id and
    /// thread jump link.
    ChannelNewThread {
        /// Channel name from the config; default: the sole channel of
        /// `platform`.
        channel: Option<String>,
        /// Platform selector (default: feishu) used to resolve the
        /// channel when `channel` is absent.
        platform: Option<String>,
        chat_id: String,
        /// Short thread-root title (default: the task text); with a
        /// title set, the task text is posted as the thread's opener.
        title: Option<String>,
        text: String,
    },

    /// Query or switch a chat's watch mode (`/watch` over RPC):
    /// `on` absent = query (Vim `:set` style). Result: `{on, session_id}`.
    SetChannelWatch {
        /// Channel name from the config; default: the sole channel of
        /// `platform`.
        channel: Option<String>,
        /// Platform selector (default: feishu) used to resolve the
        /// channel when `channel` is absent.
        platform: Option<String>,
        chat_id: String,
        on: Option<bool>,
    },

    // ── Extension（source 路由）───────────────────────────────────────
    /// source 路由：pseudo-channel + key → session（复用 channel
    /// mapping store；无渠道存储时回退内存表）。Result: `{session_id,
    /// created}`。
    RouteSession {
        source: String,
        key: String,
    },
    /// `route_session` 的旧名，语义不变，保留兼容；schemars 跳过，
    /// `yomi rpc --help` 不再广告它。新代码用 `route_session`。
    #[schemars(skip)]
    ExtRoute {
        source: String,
        key: String,
    },

    // ── Extension packages（扩展包；设计 docs/design/ext-packages.md）──
    /// 收编扩展包（校验 manifest → 收编 → 挂载 hooks/bin → 收养 cron →
    /// 写安装记录）。幂等可重跑。Result: `InstallReport`。
    ExtensionInstall {
        /// 安装来源：GitHub URL（owner/repo[/subdir][@ref]）或本地目录。
        source: String,
    },
    ExtensionList,
    /// 卸载：cron 前缀清扫 → 摘挂载（指向判定）→ 删 extensions/<名> →
    /// 删记录。Result: `RemoveReport`。
    ExtensionRemove {
        name: String,
    },
    /// 预览指定工作目录（缺省 daemon 默认 workspace）下新会话将获得
    /// 的完整 system prompt——与 spawn 同一装配路径（compose 基础段 +
    /// 项目 memory + skills 表 + 扩展 snippets），供调试与装扩展后
    /// 验收。Result: 完整 system prompt（裸 String）。
    PreviewSystemPrompt {
        working_dir: Option<String>,
        session_id: Option<String>,
    },

    // ── Model ────────────────────────────────────────────────────────
    ListModels,
    GetSessionModel {
        session_id: String,
    },
    SetSessionModel {
        session_id: String,
        key: String,
    },
    GetSessionContextWindow {
        session_id: String,
    },
    SetSessionContextWindow {
        session_id: String,
        /// `null` 清除覆盖（跟随模型配置）。
        tokens: Option<u32>,
    },

    // ── Agent Template ───────────────────────────────────────────────
    ListAgentTemplates {
        session_id: Option<String>,
    },
    SaveAgentTemplate {
        session_id: Option<String>,
        scope: crate::agent_tmpl::TemplateScope,
        name: String,
        body: String,
    },
    DeleteAgentTemplate {
        session_id: Option<String>,
        scope: crate::agent_tmpl::TemplateScope,
        name: String,
    },
}

/// Response body — tagged union, no serde magic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RespBody {
    Ok { result: serde_json::Value },
    Err { error: RpcError },
}

/// Event envelope for wire transmission, includes session ID and event ID.
pub use crate::event::Envelope;

/// Wire-level message envelope for IPC between kernel daemon and clients.
///
/// Uses JSON over length-prefixed frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMsg {
    /// Client → Server: request with id.
    Request { id: u64, method: ReqMethod },

    /// Server → Client: response to a request.
    Response { id: u64, body: RespBody },

    /// Server → Client: event push from kernel.
    Event(Envelope),

    /// Server → Client: notification push from kernel.
    Noti(Notification),

    /// Heartbeat ping.
    Ping,

    /// Heartbeat pong.
    Pong,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    /// Structured error detail (e.g. serialized `SessionError`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

/// Next request ID generator (thread-safe).
#[derive(Debug)]
pub struct RequestIdGenerator {
    next: std::sync::atomic::AtomicU64,
}

impl RequestIdGenerator {
    pub fn new() -> Self {
        Self {
            next: std::sync::atomic::AtomicU64::new(1),
        }
    }

    pub fn next(&self) -> u64 {
        self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}

impl Default for RequestIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod mod_test;
