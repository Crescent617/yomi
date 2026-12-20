//! Unified client API for both local (in-process) and remote (IPC) kernels:
//! the [`KernelApi`] trait, its shared response types, and the two
//! implementations —
//!
//! - [`local`]: `impl KernelApi for Kernel` (in-process).
//! - [`remote`]: [`RemoteKernel`], an IPC client proxy with lazy connect.

mod local;
mod remote;

pub use remote::RemoteKernel;

/// Error message returned by [`KernelApi::restart`] when the daemon came
/// back but the saved config could not be applied. Callers (e.g. the CLI)
/// match on it to tell "restart succeeded but config is broken" apart from
/// a genuinely failed restart — only the latter may fall back to killing.
pub const RESTART_CONFIG_NOT_APPLIED: &str =
    "daemon restarted but the saved config could not be applied";

use crate::checkpoint::RewindTarget;
use crate::kernel::CreateSessionInput;
use crate::notification::Notification;
use crate::permission::Level;
use crate::types::{ContentBlock, KernelError, MessageId, Project, ProjectId, Result, SessionId};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PaginatedSessions {
    pub sessions: Vec<crate::storage::session::SessionInfo>,
    pub next_cursor: Option<String>,
}

/// 分页默认页大小（传了 `before` 但未传 `limit` 时使用）。
/// 首屏与翻页最多 40 条可见消息（纯问答约 20 轮，足够铺满并留出向上滚动余量，
/// 又只渲染几十个气泡保证快速出首屏）。
pub const DEFAULT_MESSAGE_PAGE_LIMIT: usize = 40;

/// 分页读取会话消息的结果（时间正序排列的一段连续历史）。
/// `next_cursor` 为 `None` 表示更早已经读完。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PaginatedMessages {
    pub messages: Vec<crate::types::SessionMessage>,
    pub next_cursor: Option<String>,
}

/// Raw, unformatted byte range from a session JSONL file.
pub type SessionJsonlChunk = crate::utils::file_chunk::FileChunk;

/// Read `source` in full by looping chunked [`KernelApi::read_file`] calls.
///
/// Fails before transferring anything when the daemon reports a file size
/// above `max_bytes`. Returns the raw bytes and the daemon-guessed mime.
pub async fn read_file_bytes(
    api: &dyn KernelApi,
    source: crate::utils::file_read::FileSource,
    max_bytes: u64,
) -> Result<(Vec<u8>, String)> {
    use base64::Engine as _;

    let mut offset = 0u64;
    let mut mime = String::new();
    let mut bytes = Vec::new();
    loop {
        let chunk = api.read_file(source.clone(), Some(offset), None).await?;
        if offset == 0 {
            if chunk.file_size > max_bytes {
                return Err(KernelError::io(format!(
                    "file too large: {} bytes (max {max_bytes})",
                    chunk.file_size
                )));
            }
            mime.clone_from(&chunk.mime);
            bytes.reserve(chunk.file_size as usize);
        }
        let advanced = chunk.end_offset > offset;
        if advanced {
            let data = base64::engine::general_purpose::STANDARD
                .decode(&chunk.data_base64)
                .map_err(|e| KernelError::io(format!("decode file chunk: {e}")))?;
            bytes.extend_from_slice(&data);
            offset = chunk.end_offset;
        }
        if offset >= chunk.file_size {
            return Ok((bytes, mime));
        }
        if !advanced {
            return Err(KernelError::io(format!(
                "file read stalled at {offset} bytes"
            )));
        }
    }
}

pub use crate::types::SessionTasks;

/// Unified API for both local (in-process) and remote (IPC) kernels.
#[async_trait]
pub trait KernelApi: Send + Sync {
    /// Gracefully stop the kernel and all background tasks：本地
    /// kernel 先 cancel 再等持久化排空（10s 上界）最后关 bus；
    /// 远程 kernel 的生命周期在服务端——`stop` 仅断开本地连接
    /// （runtime 内 fire-and-forget；无 runtime 时同步等锁断开，
    /// 见 `swap_kernel` 的 `block_on` fallback）。**唯一的关停入口**。
    async fn stop(&self);

    /// Whether the kernel is currently reachable.
    ///
    /// Local kernels are always connected. The remote client reports
    /// `false` once the daemon connection has been invalidated (heartbeat
    /// loss, send/RPC failure) and not yet re-established — callers can use
    /// this to skip RPCs that would only stall until their timeout.
    async fn is_connected(&self) -> bool;

    // ── Config ─────────────────────────────────────────────────────────────
    async fn get_config(&self) -> Result<crate::config::KernelConfig>;
    async fn set_config(&self, content: String) -> Result<()>;
    async fn restart(&self) -> Result<()>;
    /// 配置热更（wire `Reload`）：从磁盘重读配置并应用，不整机重启。
    /// 返回 `{ changed, applied }`。
    async fn reload(&self) -> Result<serde_json::Value>;

    /// 盘上与运行中的配置差异（wire `ConfigStatus`）：`yomi daemon config`。
    async fn config_status(&self) -> Result<crate::config::StatusReport>;

    // ── Files ────────────────────────────────────────────────────────────
    /// Read a byte range of a daemon-side file (see
    /// `crate::utils::file_read`). Resolution happens on the daemon's host,
    /// so this works identically against local and remote daemons.
    async fn read_file(
        &self,
        source: crate::utils::file_read::FileSource,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<crate::utils::file_read::FileBytes>;

    // ── Remote fs（任意路径的 daemon 侧文件能力，见 `utils::fs_ops`）─────
    async fn fs_list_dir(&self, path: Option<String>) -> Result<crate::utils::fs_ops::DirListing>;
    async fn fs_stat(&self, path: String) -> Result<crate::utils::fs_ops::FsStat>;
    async fn fs_read_file(
        &self,
        path: String,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<crate::utils::file_read::FileBytes>;
    async fn fs_write_file(
        &self,
        path: String,
        data_base64: String,
        create_dirs: bool,
        expected_mtime_ms: Option<u64>,
    ) -> Result<crate::utils::fs_ops::WriteOutcome>;
    async fn fs_create_dir(&self, path: String, recursive: bool) -> Result<String>;

    // ── Project ──────────────────────────────────────────────────────────
    async fn list_projects(&self) -> Result<Vec<Project>>;
    async fn create_project(
        &self,
        dir: std::path::PathBuf,
        name: Option<String>,
        instruction: Option<String>,
    ) -> Result<Project>;
    async fn get_project(&self, id: &ProjectId) -> Result<Option<Project>>;
    async fn update_project(
        &self,
        id: &ProjectId,
        name: Option<String>,
        instruction: Option<String>,
    ) -> Result<()>;
    /// Delete a project and all its sessions (incl. subagents) with their
    /// resources. Returns a report of what was removed.
    async fn delete_project(&self, id: &ProjectId) -> Result<crate::storage::GcReport>;

    // ── Session ──────────────────────────────────────────────────────────
    async fn create_session(&self, input: CreateSessionInput) -> Result<SessionId>;
    async fn restore_session(&self, id: &SessionId) -> Result<SessionId>;
    async fn fork_session(
        &self,
        parent: &SessionId,
        auto_approve_level: Level,
    ) -> Result<SessionId>;
    async fn send_message(&self, session_id: &SessionId, blocks: Vec<ContentBlock>) -> Result<()>;
    /// Ask an ephemeral side question (`/btw`); returns the `request_id`
    /// correlating the session's `btw` event stream.
    async fn btw(
        &self,
        session_id: &SessionId,
        question: String,
        request_id: Option<String>,
    ) -> Result<crate::types::BtwId>;
    async fn cancel(&self, session_id: &SessionId) -> Result<()>;
    async fn send_permission_response(
        &self,
        session_id: &SessionId,
        req_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<()>;
    async fn set_permission_level(&self, session_id: &SessionId, level: Level) -> Result<()>;
    async fn compact_session(&self, session_id: &SessionId) -> Result<()>;
    async fn rewind_session(
        &self,
        session_id: &SessionId,
        message_id: MessageId,
        target: RewindTarget,
    ) -> Result<()>;
    async fn rename_session(&self, session_id: &SessionId, title: String) -> Result<()>;
    async fn pin_session(&self, session_id: &SessionId, emoji: Option<String>) -> Result<()>;
    async fn unpin_session(&self, session_id: &SessionId) -> Result<()>;
    async fn set_pinned_session_emoji(
        &self,
        session_id: &SessionId,
        emoji: Option<String>,
    ) -> Result<()>;
    async fn list_pinned_sessions(
        &self,
    ) -> Result<Vec<crate::storage::pinned_session::PinnedSessionDetail>>;
    async fn add_favorite(
        &self,
        input: crate::storage::AddFavoriteInput,
    ) -> Result<crate::storage::FavoriteAnswer>;
    async fn remove_favorite(&self, id: &str) -> Result<()>;
    async fn remove_favorite_by_message(
        &self,
        session_id: &SessionId,
        message_id: &MessageId,
    ) -> Result<()>;
    async fn list_favorites(
        &self,
        query: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::storage::FavoriteAnswer>>;
    async fn update_favorite_note(&self, id: &str, note: Option<String>) -> Result<()>;
    async fn delete_session(&self, session_id: &SessionId) -> Result<()>;
    async fn clear_session(&self, session_id: &SessionId) -> Result<()>;
    /// Pending mailbox contents (steer + queued user messages), FIFO.
    async fn mailbox_snapshot(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::comms::MailboxSnapshot>;
    /// Retract one pending mailbox item (best-effort: already consumed
    /// → false).
    async fn remove_mailbox_item(&self, session_id: &SessionId, item_id: &str) -> Result<bool>;
    /// Promote a queued user message to a steer (atomic server-side move).
    async fn steer_mailbox_item(&self, session_id: &SessionId, item_id: &str) -> Result<bool>;
    /// Clear pending mailbox items by scope without cancelling the run.
    /// Returns the number removed.
    async fn clear_mailbox(
        &self,
        session_id: &SessionId,
        scope: crate::comms::MailboxScope,
    ) -> Result<usize>;
    /// 查询会话消息。`before` 与 `limit` 都省略时返回全量历史（`next_cursor` 为 None）；
    /// 传了任一参数时按页返回最新或更早的一段（`next_cursor` 为下一页游标）。
    async fn list_messages(
        &self,
        session_id: &SessionId,
        before: Option<&str>,
        limit: Option<usize>,
    ) -> Result<PaginatedMessages>;
    async fn read_session_jsonl(
        &self,
        session_id: &SessionId,
        before_offset: Option<u64>,
        after_offset: Option<u64>,
    ) -> Result<SessionJsonlChunk>;
    async fn get_session(&self, session_id: &SessionId) -> Result<crate::types::SessionResponse>;
    /// Rules in effect for a session: channel rules of its chat (when
    /// channel-routed) + the session's own rules.
    async fn get_session_rules(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::types::SessionRulesResponse>;
    async fn subscribe_session_events(
        &self,
        session_id: &SessionId,
        after_event_id: Option<crate::types::EventId>,
    ) -> Result<crate::comms::EventBusSubscriber>;
    /// Subscribe to the live event stream of **all** sessions (real-time
    /// only, no replay). Overlapping per-session subscriptions are not
    /// deduplicated — mix both and dedupe by `event_id` if needed.
    async fn subscribe_all_events(&self) -> Result<crate::comms::EventBusSubscriber>;
    async fn list_sessions(
        &self,
        project_id: Option<&ProjectId>,
        scope: crate::storage::session::SessionListScope,
        origins: Option<&[crate::storage::SessionOrigin]>,
        before: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<PaginatedSessions>;
    async fn list_running_sessions(&self) -> Result<Vec<crate::types::RunningSessionResponse>>;
    async fn list_subagents(
        &self,
        parent_session_id: &SessionId,
    ) -> Result<Vec<crate::types::SubagentResponse>>;
    async fn get_checkpoints(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<crate::checkpoint::Checkpoint>>;
    async fn send_ask_user_response(
        &self,
        session_id: &SessionId,
        req_id: &str,
        response: crate::tools::AskUserResponse,
    ) -> Result<()>;
    async fn get_todos(&self, session_id: &SessionId) -> Result<Option<String>>;
    async fn send_steer(&self, session_id: &SessionId, content: Vec<ContentBlock>) -> Result<()>;
    async fn send_continue(&self, session_id: &SessionId) -> Result<()>;
    async fn list_session_skills(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<Arc<crate::skill::Skill>>>;
    async fn subscribe_notifications(&self) -> Result<mpsc::Receiver<Notification>>;

    // ── Usage ──────────────────────────────────────────────────────────
    async fn get_usage_summary(&self, days: i64) -> Result<crate::storage::usage::UsageSummary>;
    async fn get_daily_usage(&self, days: i64) -> Result<Vec<crate::storage::usage::DailyUsage>>;
    async fn get_model_usage(&self, days: i64) -> Result<Vec<crate::storage::usage::ModelUsage>>;
    async fn get_model_usage_since(
        &self,
        start: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<crate::storage::usage::ModelUsage>>;
    async fn get_usage_records(
        &self,
        before_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::storage::usage::UsageRecord>>;

    // ── Cron Job ─────────────────────────────────────────────────────────
    //
    // DESIGN PRINCIPLE: All cron operations MUST go through `KernelApi`.
    // Clients (GUI, TUI, CLI) must never hold a `CronStore` directly, because
    // that would only work in local/in-process mode and break remote IPC mode.
    // By routing every cron call through the kernel, both `LocalKernel`
    // and `RemoteKernel` can serve the same interface.
    // ──────────────────────────────────────────────────────────────────────

    async fn create_cron_job(
        &self,
        input: crate::cron::CreateCronJobInput,
    ) -> Result<crate::cron::CronJobId>;
    async fn list_cron_jobs(
        &self,
        status: Option<crate::cron::CronJobStatus>,
        limit: usize,
    ) -> Result<Vec<crate::cron::CronJob>>;
    async fn get_cron_job(
        &self,
        id: &crate::cron::CronJobId,
    ) -> Result<Option<crate::cron::CronJob>>;
    async fn update_cron_job(
        &self,
        id: &crate::cron::CronJobId,
        input: crate::cron::UpdateCronJobInput,
    ) -> Result<bool>;
    async fn delete_cron_job(&self, id: &crate::cron::CronJobId) -> Result<bool>;
    async fn trigger_cron_job(&self, id: &crate::cron::CronJobId) -> Result<()>;

    // ── Tasks（任务账本；设计 docs/design/task-system.md）──────────────────
    async fn task_create(&self, input: crate::tasks::NewTask) -> Result<crate::storage::Task>;
    async fn task_list(
        &self,
        filter: crate::storage::TaskFilter,
    ) -> Result<Vec<crate::tasks::TaskSummary>>;
    async fn task_show(&self, id: &crate::types::TaskId) -> Result<crate::tasks::TaskDetail>;
    /// 各状态的条数（面板的 tab 计数与标题）。
    async fn task_counts(&self) -> Result<crate::storage::TaskCounts>;
    async fn task_comment(
        &self,
        id: &crate::types::TaskId,
        input: crate::tasks::CommentInput,
    ) -> Result<crate::storage::Task>;
    async fn task_status(
        &self,
        id: &crate::types::TaskId,
        change: crate::tasks::StatusChange,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task>;
    /// 改标题 / 正文（不动状态、不投递）。
    async fn task_update(
        &self,
        id: &crate::types::TaskId,
        edit: crate::tasks::TaskEdit,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task>;
    /// 改绑会话并撤回旧会话未消费排队信封；`open` 且非自指派时投递新会话，`review`/`blocked` 留待解封投递。
    async fn task_assign(
        &self,
        id: &crate::types::TaskId,
        target: crate::tasks::AssignTarget,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task>;
    /// 设置跟进/验收方（owner，不投递）。`None` = 恢复跟随 creator。
    async fn task_set_owner(
        &self,
        id: &crate::types::TaskId,
        owner_session_id: Option<crate::types::SessionId>,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task>;
    /// 会话 → 任务（agent 轮内用 `YOMI_SESSION_ID` 解析身份）：`running` 是
    /// 当前正在执行的活跃轮次，`bound` 是绑定在本会话上、还没结案的。
    /// `None` = 这个 daemon 不认识该会话。
    async fn tasks_of_session(
        &self,
        session_id: &crate::types::SessionId,
    ) -> Result<Option<SessionTasks>>;

    // ── Extension packages（扩展包；设计 docs/design/ext-packages.md）──
    async fn extension_install(&self, source: String) -> Result<crate::extension::InstallReport>;
    async fn extension_list(&self) -> Result<Vec<crate::extension::ExtensionInfo>>;
    async fn extension_remove(&self, name: String) -> Result<crate::extension::RemoveReport>;
    /// 同端点、同凭据的独立新连接客户端（不共享底层 socket 的请求队列），供长耗时调用使用。
    /// 非远端实现（本地内嵌/测试 mock）默认返回 `None`，调用方回退共享实例。
    fn dedicated_client(&self) -> Option<RemoteKernel> {
        None
    }
    // ── MCP ──────────────────────────────────────────────────────────
    async fn mcp_list(&self) -> Result<crate::wire::mcp::McpListResult>;
    async fn mcp_test(&self, name: String) -> Result<crate::wire::mcp::McpServerTestReport>;
    async fn mcp_reconnect(&self, name: Option<String>) -> Result<crate::wire::mcp::McpListResult>;
    async fn mcp_reload(&self) -> Result<crate::wire::mcp::McpListResult>;
    /// 预览某工作目录（None = daemon 默认 workspace）新会话将获得的
    /// 完整 system prompt（与 spawn 同装配路径，调试/装扩展后验收）。
    /// `chat_id` 传入时按该群的实际通道路由（含 watch 状态）渲染。
    async fn preview_system_prompt(
        &self,
        working_dir: Option<String>,
        session_id: Option<String>,
        chat_id: Option<String>,
    ) -> Result<String>;

    // ── 扫码连接通道（/channel connect）────────────────────────────────
    /// 申请二维码链接，返回 `(connect_id, url, expires_in_secs, poll_interval_ms)`。
    async fn channel_connect_begin(
        &self,
        platform: String,
        domain: Option<String>,
    ) -> Result<crate::channels::connect::ConnectBegin>;
    /// 轮询连接状态；success 时凭据已写配置并触发 daemon 重启。
    /// `verify_code` 只在平台要求验证码时带上。
    async fn channel_connect_poll(
        &self,
        connect_id: String,
        verify_code: Option<String>,
    ) -> Result<crate::channels::connect::ConnectPoll>;
    /// 取消连接会话。
    async fn channel_connect_cancel(&self, connect_id: String) -> Result<()>;

    // ── Channels ───────────────────────────────────────────────────────
    /// Open a platform thread in `chat_id` and run `text` in a fresh
    /// session bound to it. Returns the session id, anchor message id
    /// and thread jump link.
    async fn channel_new_thread(
        &self,
        channel: Option<String>,
        platform: Option<String>,
        chat_id: String,
        title: Option<String>,
        text: String,
    ) -> Result<serde_json::Value>;

    /// Query (`on` absent) or switch a chat's watch mode. Result:
    /// `{on, session_id}`.
    async fn set_channel_watch(
        &self,
        channel: Option<String>,
        platform: Option<String>,
        chat_id: String,
        on: Option<bool>,
    ) -> Result<serde_json::Value>;

    /// Subscribe to inbound channel events across all channels (or one
    /// `channel` when given; real-time only, no replay). With `raw = true`,
    /// platform events yomi does not parse are also delivered as
    /// `ChannelEvent::Raw`.
    async fn subscribe_channel_events(
        &self,
        channel: Option<String>,
        raw: bool,
    ) -> Result<mpsc::Receiver<crate::channels::ChannelWireEvent>>;

    /// Look up (or optionally create) the session mapped to a channel
    /// conversation, using the exact routing rules of inbound messages.
    async fn resolve_channel_session(
        &self,
        req: crate::channels::ResolveChannelSessionRequest,
    ) -> Result<crate::channels::ResolvedChannelSession>;

    // ── Model ──────────────────────────────────────────────────────────────
    async fn list_models(&self) -> Result<Vec<crate::kernel::ModelInfo>>;
    async fn get_session_model(&self, session_id: &SessionId) -> Result<String>;
    /// 设成配置默认模型时不是钉选而是清钉选——返回持久化钉选
    /// （`None` = 已清/未钉），调用方据此刷新本地缓存，避免幻影钉选。
    async fn set_session_model(&self, session_id: &SessionId, key: &str) -> Result<Option<String>>;
    async fn get_session_context_window(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::kernel::ContextWindowInfo>;
    /// `None` 清除覆盖（跟随模型配置）。
    async fn set_session_context_window(
        &self,
        session_id: &SessionId,
        tokens: Option<u32>,
    ) -> Result<()>;

    // ── Agent Template ─────────────────────────────────────────────────────
    async fn list_agent_templates(
        &self,
        session_id: Option<&SessionId>,
    ) -> Result<Vec<crate::agent_tmpl::AgentTemplate>>;
    async fn save_agent_template(
        &self,
        session_id: Option<&SessionId>,
        scope: crate::agent_tmpl::TemplateScope,
        name: &str,
        body: &str,
    ) -> Result<()>;
    async fn delete_agent_template(
        &self,
        session_id: Option<&SessionId>,
        scope: crate::agent_tmpl::TemplateScope,
        name: &str,
    ) -> Result<()>;
}
