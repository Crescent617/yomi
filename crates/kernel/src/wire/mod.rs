pub mod mcp;

use crate::event::Command;
pub use crate::notification::Notification;
use crate::permission::Level;
use crate::types::ContentBlock;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// ── Wire Protocol ────────────────────────────────────────────────────────

/// Wire protocol version. Bumped only on **breaking** changes to the IPC
/// schema; purely additive changes (new `ReqMethod`/`Event` variants, new
/// optional fields with serde defaults) do NOT bump it, because both
/// directions tolerate unknown variants at the frame layer:
///
/// - daemon: an undecodable request frame is answered with an
///   `unsupported_method` error response instead of dropping the
///   connection (`server::handle_connection` + [`decode_inbound`]);
/// - client: an undecodable event/notification frame is skipped, not
///   fatal (`client::remote` reader loop).
///
/// Tolerance is provided by the newer side only: a tolerant client
/// calling a genuinely new method on a pre-tolerance daemon (same wire
/// version) still gets the old behavior — the daemon drops the
/// connection, the call fails and the client reconnects. This bootstrap
/// gap closes as daemons upgrade.
///
/// Compatibility is a **window**, not equality: each build declares the
/// current version and the oldest peer version it still interoperates
/// with ([`WIRE_MIN_COMPATIBLE_VERSION`]); the Hello handshake carries
/// both, and two builds interoperate iff their windows overlap
/// ([`check_wire_compat`]).
///
/// Both sides carry a floor because each floor covers the "peer is
/// older than me" direction, and only the newer build can guarantee
/// tolerance of an older schema — the older build could not foresee it.
/// Under the bump discipline below the floor always equals the current
/// version, so the check degenerates to equality; the overlap semantics
/// exists so a future breaking release MAY still choose to tolerate the
/// previous protocol (degraded compatibility, window `[N-1, N]`)
/// without any schema change.
///
/// Rules of thumb:
/// - additive — no bump: new method/event variant, new optional field
///   (`#[serde(default)]`);
/// - breaking — bump `WIRE_PROTOCOL_VERSION` AND raise
///   `WIRE_MIN_COMPATIBLE_VERSION` to the new value: removing or
///   renaming a variant, changing a field's type or meaning, changing
///   the semantics of an existing flow;
/// - never add variants to enums nested inside existing *response*
///   payloads — old clients parse those strictly, per call.
///
/// History (every bump below predates frame-layer tolerance, when an
/// additive change was connection-fatal for the mismatched direction
/// too, so even those had to bump):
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
/// 35: `ReqMethod` 的 `ChannelBind*` 变体改名为 `ChannelConnect*`（连接通道
/// 的命名统一到 connect）——变体改名属破坏性，老端在 Hello 处快速失败，
/// 而不是在扫码流程中间收到未知方法。同一版本里还含下面这些纯增量。
/// 36: `Task.status` 的类型 `storage::TaskStatus` 新增 `review` 取值——`Task` 嵌在
/// 响应 `Task` / `TaskSummary` / `TaskDetail` 里，旧客户端按单次响应严格反序列化
/// 会失败；同时任务权限收紧为协作护栏（`done` 与 `set-owner` 限 owner / creator /
/// 人，`cancelled`、从 `blocked`/`review` 的 `open` 与 `assign` 限任务相关方，
/// `review`/`blocked` 限执行方（含改绑后仍有未收口轮次的旧执行会话）或人，失效
/// `caller_session_id` 不再按人处理而是报错，人可带原因重开 `done`；
/// `author`/`by` 只接受 `human`/`agent`
/// 且 `by = "agent"` 不带有效 `caller_session_id` 不再按执行方处理），既有流程语义变化。按破坏性
/// 变更抬高协议版本与兼容下限，让新旧端在 Hello 处对齐。
/// 同一版本另含 `TaskCreate.owner_session_id`、`TaskSetOwner` 及 `TaskDetail`
/// 带默认值的增量字段（`owner_session_missing` / `resolved_owner_session_id` /
/// `running_sessions`）。另含 `InputOrigin` 新增 `task_notice` 变体（嵌在事件
/// `AgentStatus::Stopped.origin` 载荷里，属枚举加变体 breaking；`InputOrigin` 不
/// 接受入站 wire 输入、不落会话 JSONL。字段 `Stopped.origin` 本身才是纯增量，见下）。
/// 另：`fs_*` 系列（远程文件系统能力）、`AgentStatus::Stopped.origin` 与
/// `ReqMethod::channel_connect_*` 都是纯增量，不单独占版本号——新纪律即
/// 「增量不升版，靠 Hello 窗口内的逐帧容错」。同纪律适用于：
/// `CreateProject.instruction` / `Project.instruction`（serde default）与
/// `ReqMethod::UpdateProject`（新变体，保留 `RenameProject` 兼容旧端）。
pub const WIRE_PROTOCOL_VERSION: u32 = 36;

/// Oldest peer wire protocol this build still interoperates with.
/// Raised only together with a breaking [`WIRE_PROTOCOL_VERSION`] bump;
/// while changes stay additive, client and daemon releases may drift
/// apart by any number of versions and keep working.
pub const WIRE_MIN_COMPATIBLE_VERSION: u32 = 36;

/// One party's wire compatibility window: the version it speaks and the
/// oldest peer version it still interoperates with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompatWindow {
    /// Current wire protocol version.
    pub proto: u32,
    /// Oldest peer version this party interoperates with.
    pub min_proto: u32,
}

/// Extract the compatibility window from a Hello result value. A missing
/// `min_proto` falls back to `proto` — daemons predating the field
/// enforced exact match, and that is exactly what the fallback
/// reproduces. A missing `proto` yields 0, outside every window, so
/// pre-Hello daemons are rejected like any too-old peer.
pub fn parse_hello_compat(value: &serde_json::Value) -> CompatWindow {
    let proto = value
        .get("proto")
        .and_then(|v| v.as_u64())
        .map_or(0, |n| n as u32);
    let min_proto = value
        .get("min_proto")
        .and_then(|v| v.as_u64())
        .map_or(proto, |n| n as u32);
    CompatWindow { proto, min_proto }
}

/// Window check for the Hello handshake: compatible iff the two windows
/// **overlap** — some protocol version exists that both sides tolerate
/// (`server.proto >= client.min_proto && server.min_proto <=
/// client.proto`). The `Err` string names the side that must be
/// upgraded (for logs and the mismatch error path).
pub fn check_wire_compat(
    server: CompatWindow,
    client: CompatWindow,
) -> std::result::Result<(), String> {
    if server.proto < client.min_proto {
        return Err(format!(
            "daemon speaks wire protocol v{} but this client needs v{} or newer — upgrade the daemon",
            server.proto, client.min_proto
        ));
    }
    if server.min_proto > client.proto {
        return Err(format!(
            "daemon requires wire protocol v{} or newer but this client speaks v{} — upgrade the client",
            server.min_proto, client.proto
        ));
    }
    Ok(())
}

/// Undecodable inbound frames tolerated in a row before a connection is
/// dropped — guards against a peer flooding garbage frames (skipping
/// keeps the stream framed and safe; the log spam is not). Shared by the
/// daemon's connection loop and the client's reader task.
pub(crate) const MAX_CONSECUTIVE_UNDECODABLE_FRAMES: u32 = 16;

fn default_is_group() -> bool {
    true
}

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
    /// 配置热更：从磁盘重读 config.toml 与插件 mcp.toml 并应用（不整机重启）。返回
    /// `{ changed, applied }`；命中必须重启的字段时拒绝，
    /// 内存与磁盘都不动。
    Reload,
    /// 盘上与运行中的配置差异：`StatusReport`
    /// （`drift` / `hot` / `restart_only` / `invalid` / `last_error`）。
    ConfigStatus,

    // ── 扫码连接通道（/channel connect）─────────────────────────────
    /// 申请二维码链接：返回 `{ connect_id, url, expires_in_secs, poll_interval_ms }`。
    ChannelConnectBegin {
        /// 目标平台：`feishu` | `weixin`
        platform: String,
        /// feishu（默认）| lark 国际版
        domain: Option<String>,
    },
    /// 轮询连接状态：`{ status: waiting|need_verify_code|success|expired|
    /// failed|pending_apply, account_id?, owner_id?, url?, error?,
    /// poll_interval_ms }`。success 时凭据已写入 config 并触发 daemon 重启。
    /// `verify_code` 只在平台在手机上要验证码时带上（微信风控）。
    ChannelConnectPoll {
        connect_id: String,
        #[serde(default)]
        verify_code: Option<String>,
    },
    /// 取消并丢弃连接会话。
    ChannelConnectCancel {
        connect_id: String,
    },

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
        #[serde(default)]
        instruction: Option<String>,
    },
    GetProject {
        project_id: String,
    },
    RenameProject {
        project_id: String,
        name: String,
    },
    UpdateProject {
        project_id: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        instruction: Option<String>,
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
        /// it was cleared by a `MessageAdded` event), replay starts at its
        /// binary-search position in the current buffer slice (buffer order,
        /// not a strict `event_id > after` filter; empty if past the end).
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
        /// 向前（更早）翻页的不透明游标，由上次响应的 `next_cursor` 原样传回；
        /// 省略表示从最新末尾开始。`limit` 与 `before` 都省略时返回全量（旧行为）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        /// 目标可见消息条数（不含 System/Internal；单页返回的消息条数不超过 limit（最小按 1 处理），另有单页软字节预算兜底）。
        /// `before` 带了而省略 `limit` 时取默认值（`DEFAULT_MESSAGE_PAGE_LIMIT`）；`before` 与 `limit` 都省略时返回全量数组。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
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
    /// 代表 session 在 Agent 循环外执行单次工具调用（`yomi tool
    /// call` 的 RPC 面，见 `kernel::tool_call`）。权限/审批照常走
    /// checker；结果以信封返回，不落 transcript、不发事件（嵌套调用
    /// 静默，2026-12-23 hrli 拍板）。执行错误是信封里的 `ok: false`
    /// 而非 RPC 错误——RPC 错误只表示调用本身不成立（session 不存在、
    /// 工具名未知等）。
    ToolCall {
        session_id: String,
        name: String,
        #[schemars(with = "serde_json::Value")]
        arguments: serde_json::Value,
    },
    /// 查询工具的输入 schema 与描述（`yomi tool describe` / sdk
    /// `tools.help(name)` 的 RPC 面）：编排脚本写主逻辑前查契约
    /// （pi codemode 的 `describeTool` 同款发现模式——输出形状对
    /// 模型不是黑盒）。纯增量变体，不单独占 wire 版本号。
    ToolDescribe {
        session_id: String,
        name: String,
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

    // ── Tasks（任务账本；设计 docs/design/task-system.md）──────────────────
    /// 建任务。Result: `Task`。
    TaskCreate {
        title: String,
        #[serde(default)]
        body: Option<String>,
        /// 父任务编号（自增主键）。
        #[serde(default)]
        parent_id: Option<i64>,
        #[serde(default)]
        project_id: Option<String>,
        #[serde(default)]
        working_dir: Option<String>,
        #[serde(default)]
        session_id: Option<String>,
        /// 跟进/验收方会话；省略/空表示跟随 creator。
        #[serde(default)]
        owner_session_id: Option<String>,
        /// 发起方会话（CLI 透传 `$YOMI_SESSION_ID`）。
        #[serde(default)]
        caller_session_id: Option<String>,
        #[serde(default)]
        source: Option<String>,
        /// 建完立刻投给 agent。
        #[serde(default)]
        start: Option<bool>,
    },
    /// 列任务。Result: `TaskSummary[]`（按最近动静新→旧，编号倒序兜底）。
    TaskList {
        #[serde(default)]
        status: Option<String>,
        /// 只看某个父任务的子任务。
        #[serde(default)]
        parent_id: Option<i64>,
        /// 只看绑定在这个会话上的任务（会话里的任务气泡用它）。
        #[serde(default)]
        session_id: Option<String>,
        /// 只看没结案的（`open` / `blocked` / `review`）。
        #[serde(default)]
        active_only: Option<bool>,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// 各状态的条数（面板的 tab 计数与标题）。Result: `TaskCounts`。
    TaskCounts,
    /// 任务详情（状态 + 整条日志）。Result: `TaskDetail`。
    TaskShow {
        id: i64,
    },
    /// 写一条评论。Result: `Task`。
    TaskComment {
        id: i64,
        content: String,
        /// `human`（默认）/ `agent`；传了有效 `caller_session_id` 时以会话解析为准。只接受 `human`/`agent`；`agent` 不带会话 id 时不按执行方识别。
        #[serde(default)]
        author: Option<String>,
        /// 调用方会话（CLI 透传 `$YOMI_SESSION_ID`）。
        #[serde(default)]
        caller_session_id: Option<String>,
    },
    /// 改状态。Result: `Task`。
    TaskStatus {
        id: i64,
        /// `open` / `blocked` / `review` / `done` / `cancelled`
        status: String,
        #[serde(default)]
        note: Option<String>,
        /// `blocked` 专用：`human` / `dependency` / `environment`
        #[serde(default)]
        on: Option<String>,
        #[serde(default)]
        reason: Option<String>,
        /// `human`（默认）/ `agent`；传了有效 `caller_session_id` 时以会话解析为准。只接受 `human`/`agent`；`agent` 不带会话 id 时不按执行方识别。
        #[serde(default)]
        by: Option<String>,
        /// 调用方会话（CLI 透传 `$YOMI_SESSION_ID`）。
        #[serde(default)]
        caller_session_id: Option<String>,
    },
    /// 改标题 / 正文。两项可省，但至少给一个。Result: `Task`。
    TaskUpdate {
        id: i64,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        body: Option<String>,
        /// `human`（默认）/ `agent`；传了有效 `caller_session_id` 时以会话解析为准。只接受 `human`/`agent`；`agent` 不带会话 id 时不按执行方识别。
        #[serde(default)]
        by: Option<String>,
        /// 调用方会话（CLI 透传 `$YOMI_SESSION_ID`）。
        #[serde(default)]
        caller_session_id: Option<String>,
    },
    /// 改绑会话并撤回旧会话未消费排队信封；任务为 `open` 且非指派给调用者当前会话时投递任务信封给新会话（`review`/`blocked` 留待解封投递；同值幂等）。`session_id` 与 `new_session` 二选一。Result: `Task`。
    TaskAssign {
        id: i64,
        /// 换到这个已有会话。
        #[serde(default)]
        session_id: Option<String>,
        /// 按任务模板新建一个会话。
        #[serde(default)]
        new_session: Option<bool>,
        /// `human`（默认）/ `agent`；传了有效 `caller_session_id` 时以会话解析为准。只接受 `human`/`agent`；`agent` 不带会话 id 时不按执行方识别。
        #[serde(default)]
        by: Option<String>,
        /// 调用方会话（CLI 透传 `$YOMI_SESSION_ID`）。
        #[serde(default)]
        caller_session_id: Option<String>,
    },
    /// 设置跟进/验收方（owner）。`owner_session_id` 为 null 表示清空显式 owner、
    /// 恢复跟随 creator（本方法只改 owner，不存在「null 表示不改」）。Result: `Task`。
    TaskSetOwner {
        id: i64,
        #[serde(default)]
        owner_session_id: Option<String>,
        /// `human`（默认）/ `agent`；传了有效 `caller_session_id` 时以会话解析为准。只接受 `human`/`agent`；`agent` 不带会话 id 时不按执行方识别。
        #[serde(default)]
        by: Option<String>,
        /// 调用方会话（CLI 透传 `$YOMI_SESSION_ID`）。
        #[serde(default)]
        caller_session_id: Option<String>,
    },
    /// 会话 → 任务（agent 轮内用 `YOMI_SESSION_ID` 解析）。
    /// Result: `SessionTasks { running: [12], bound: [12] }`，或 `null`——
    /// `running` 是当前正在执行的活跃轮次（「我在说哪件事」），`bound` 是绑定在
    /// 本会话上、还没结案的任务；`null` 表示这个 daemon 不认识该会话。
    TaskCurrent {
        session_id: String,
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
    /// Subscribe to inbound channel events across all platforms (real-time
    /// only, no replay). Every event entering the channel hub is pushed as
    /// `WireMsg::ChannelEvent`; with `raw = true`, platform events yomi
    /// does not parse are also delivered as `ChannelEvent::Raw`.
    SubscribeChannelEvents {
        /// Restrict to one `[[channels]].name`; `None` = all channels.
        #[serde(default)]
        channel: Option<String>,
        /// Also forward unparsed platform events as `raw`. Default false.
        #[serde(default)]
        raw: bool,
    },
    UnsubscribeChannelEvents,
    /// Look up (or optionally create) the session mapped to a channel
    /// conversation, using the exact same mapping-key rules as inbound
    /// routing (`reply_in_thread`, per-chat `/threads` override, thread root).
    /// Result: `{ session_id, mapping_key, created }` (`session_id: null`
    /// on a lookup miss).
    ResolveChannelSession {
        channel: String,
        /// Required when `create = true`; optional for pure lookup by
        /// `mapping_key` / `thread_id` / `root_id` / `message_id`.
        #[serde(default)]
        chat_id: Option<String>,
        #[serde(default)]
        thread_id: Option<String>,
        #[serde(default)]
        root_id: Option<String>,
        #[serde(default)]
        message_id: Option<String>,
        /// Private chats default `reply_in_thread` to off; Feishu DM and
        /// group ids share the `oc_` prefix so callers must distinguish.
        #[serde(default = "default_is_group")]
        is_group: bool,
        /// Explicit mapping key override (skips key derivation).
        #[serde(default)]
        mapping_key: Option<String>,
        /// Default false: lookup only. True: create + bind on a miss.
        #[serde(default)]
        create: bool,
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
    /// 预览完整 system prompt（静态 SP + env/skills 两条用户消息），与
    /// spawn 同一装配路径（compose 基础段 + 项目 rules + skills 表 +
    /// 扩展 snippets），供调试与装扩展后验收。`working_dir` 是显式覆盖
    /// （「这个目录的新会话会看到什么」）；缺省且给 `session_id` 时按该
    /// 会话落库的定型工作目录解析（所见即所得）；都给才回落 daemon 默认
    /// workspace。Result: 完整 prompt（裸 String，含分节标记）。
    PreviewSystemPrompt {
        working_dir: Option<String>,
        session_id: Option<String>,
        /// 传入时按该群的实际通道路由（含 watch 状态）渲染 SP 模板。
        #[serde(default)]
        chat_id: Option<String>,
    },

    // ── MCP ──────────────────────────────────────────────────────────
    /// 列出插件 MCP 服务器与状态（Result: `McpListResult`）。
    McpList,
    /// 独立探测一个 MCP server（Result: `McpServerTestReport`）。
    McpTest {
        name: String,
    },
    /// 重连指定 server 或全部启用 server（Result: `McpListResult`）。
    McpReconnect {
        #[serde(default)]
        name: Option<String>,
    },
    /// 重扫插件 `mcp.toml` 并增量热加载（Result: `McpListResult`）。
    McpReload,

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

    /// Server → Client: inbound channel event push (opt-in via
    /// `ReqMethod::SubscribeChannelEvents`).
    ChannelEvent(crate::channels::ChannelWireEvent),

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

/// Result of decoding one inbound frame payload.
#[derive(Debug)]
pub enum InboundFrame {
    /// Fully decoded message (boxed — `WireMsg` is an order of magnitude
    /// larger than the salvage fields).
    Msg(Box<WireMsg>),
    /// The payload was read off the wire completely (the stream is still
    /// in sync) but does not decode as a [`WireMsg`] — typically a method
    /// or event variant introduced by a newer peer.
    /// `request_id`/`method_hint` are salvaged from the raw JSON when
    /// possible, so a server can answer with a per-request error instead
    /// of dropping the connection.
    Undecodable {
        request_id: Option<u64>,
        method_hint: Option<String>,
        error: String,
    },
}

/// Decode an inbound frame payload with peer-version tolerance: unknown
/// variants degrade to [`InboundFrame::Undecodable`] instead of an error.
/// Callers decide the policy — servers answer salvaged requests with
/// [`unsupported_method_error`], clients skip unknown event frames.
pub fn decode_inbound(payload: &[u8]) -> InboundFrame {
    match serde_json::from_slice::<WireMsg>(payload) {
        Ok(msg) => InboundFrame::Msg(Box::new(msg)),
        Err(e) => {
            let value = serde_json::from_slice::<serde_json::Value>(payload).ok();
            InboundFrame::Undecodable {
                request_id: value.as_ref().and_then(salvage_request_id),
                method_hint: value.as_ref().and_then(salvage_method_hint),
                error: e.to_string(),
            }
        }
    }
}

/// Request id from a raw request frame (`{"type":"request","id":N,…}`).
fn salvage_request_id(value: &serde_json::Value) -> Option<u64> {
    if value.get("type")?.as_str()? != "request" {
        return None;
    }
    value.get("id")?.as_u64()
}

/// Best-effort method name from a raw request frame: unit variants
/// serialize as `"method": "hello"`, struct variants as
/// `"method": {"btw": {…}}`.
fn salvage_method_hint(value: &serde_json::Value) -> Option<String> {
    let method = value.get("method")?;
    if let Some(name) = method.as_str() {
        return Some(name.to_string());
    }
    method.as_object()?.keys().next().cloned()
}

/// Error body answering a request the local schema cannot decode: a
/// per-call failure — the connection stays up. A newer client calling a
/// method this build does not know yet surfaces exactly this.
pub fn unsupported_method_error(method_hint: Option<&str>, detail: &str) -> RpcError {
    let message = match method_hint {
        Some(name) => format!("method `{name}` not understood by this daemon: {detail}"),
        None => format!("undecodable request: {detail}"),
    };
    RpcError {
        code: "unsupported_method".to_string(),
        message,
        detail: None,
    }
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
