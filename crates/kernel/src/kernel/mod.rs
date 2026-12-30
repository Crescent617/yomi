//! Application layer - kernel and conductor management

pub(crate) mod btw;
pub mod conductor;
mod mcp_ops;
pub(crate) mod persist_pool;
pub mod reload;
mod tasks;
pub mod tool_call;
pub use conductor::Conductor;

use crate::agent::{AgentInput, AgentShared, AgentState};
use crate::comms::InputBus;
use crate::notification::{AgentActivity, Notification};
use crate::permission::Level;
use crate::storage::usage::{DailyUsage, ModelUsage, UsageRecord, UsageSummary};
use crate::storage::{MessageStore, ProjectStore, SessionStore, StorageSet, UsageStore};
use crate::tools::AskUserResponse;
use crate::types::{KernelError, Project, ProjectId, Result, SessionError, SessionId};
use chrono::{DateTime, Utc};
use std::sync::Arc;

/// Model info for GUI/API listing
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    pub name: String,
    pub model_id: String,
    pub provider: String,
    pub context_window: u32,
}

/// The context-window state of one session（`GetSessionContextWindow` 的
/// 返回）：生效值、显式覆盖（`null` = 跟随模型）、模型默认与解析到的
/// 模型 key。
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct ContextWindowInfo {
    pub effective: u32,
    #[serde(rename = "override")]
    pub override_: Option<u32>,
    pub model_default: u32,
    pub model_key: String,
}

/// Input for creating a new session
#[derive(Debug, Clone)]
pub struct CreateSessionInput {
    pub project_id: Option<ProjectId>,
    /// `None` 时继承 `project_id` 的项目目录（创建时定型）；两者都缺省
    /// 则运行时回落 `<data_dir>/workspace`。
    pub working_dir: Option<std::path::PathBuf>,
    /// `None` 在创建时回落到配置的 `auto_approve`（创建时定型存储，
    /// 之后修改配置不影响已建会话）。
    pub auto_approve_level: Option<Level>,
    pub tool_blocklist: Vec<String>,
    /// Initial model key persisted for this session. When absent, runtime
    /// model resolution falls back to `agent.default_model` without storing it.
    pub model_key: Option<String>,
    /// Initial per-session context-window override（写入 settings 袋；
    /// thread session 继承 chat session 的显式值走这里）。
    pub context_window: Option<u32>,
    /// 出生来源（落库定型）。缺省 `User`；渠道与外部路由各自打自己的标。
    pub origin: crate::storage::SessionOrigin,
}

impl Default for CreateSessionInput {
    fn default() -> Self {
        Self {
            project_id: None,
            working_dir: None,
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: None,
            context_window: None,
            origin: crate::storage::SessionOrigin::User,
        }
    }
}

pub struct Kernel {
    agent_shared: Arc<AgentShared>,
    input_bus: Arc<InputBus>,
    conductor: Arc<Conductor>,
    /// Full storage set (for gc / cascade deletion)
    storage: StorageSet,
    /// Project store for project operations
    project_store: Arc<dyn ProjectStore>,
    /// Pinned session store for sidebar pinning and emoji.
    pinned_session_store: Arc<dyn crate::storage::PinnedSessionStore>,
    /// Favorite answer store for bookmarked assistant answers.
    favorite_store: Arc<dyn crate::storage::FavoriteStore>,
    /// Cron store for scheduled job operations.
    pub(crate) cron_store: Option<Arc<dyn crate::cron::CronStore>>,
    /// cron action 的唯一执行实现（详见 [`crate::cron::CronActionRunner`]）：
    /// 本 struct 的 `CronExecutor` 实现与 `trigger_cron_job` 都委托它。
    cron_runner: crate::cron::CronActionRunner,
    /// Shared slot for the running cron scheduler (shared with `AgentShared`).
    pub(crate) cron_scheduler: Arc<std::sync::Mutex<Option<Arc<crate::cron::CronScheduler>>>>,
    /// Shared slot for the daemon restart sink (filled by `KernelServer`).
    pub(crate) restart_tx: Arc<std::sync::Mutex<Option<tokio::sync::mpsc::Sender<()>>>>,
    /// Disposable persistent KV cache (`cache.db`), shared with channel adapters.
    pub(crate) kv_cache: Option<Arc<crate::kv_cache::KvCache>>,
    pub(crate) channel_manager: Option<Arc<crate::channels::hub::ChannelHub>>,
    /// `ext_route` 的内存回退路由表（无 channel store 时）：(source, key)
    /// → session。纯内存，daemon 重启后首个 emit 重建映射。
    ext_routes: dashmap::DashMap<(String, String), SessionId>,
    /// `/bind` 扫码绑定会话表（daemon 级，纯内存，重启丢弃）。
    pub(crate) connect_sessions: crate::channels::connect::ConnectSessions,
    /// Global notification bus for state changes and other broadcasts.
    notification_bus: Arc<crate::notification::NotificationBus>,
    /// 任务账本服务（唯一写入口；RPC / CLI / GUI 都经它）。
    tasks: Arc<crate::tasks::TaskService>,
    /// Global shutdown token for graceful stop.
    shutdown: tokio_util::sync::CancellationToken,
    /// Intake 闸：`stop()` 第一步 cancel——扇出到 conductor spawn 闸、
    /// 通道接收三环、cron 触发与 RPC 起 run 拒绝（outside-in 关停：
    /// 先关入口，再排空，最后拆投递链）。
    intake: tokio_util::sync::CancellationToken,
    /// Daemon boot time (for `/status` uptime).
    started_at: DateTime<Utc>,
    /// `data_dir` 单例锁守卫（`daemon_lock`；仅 `enable_cron` 的 kernel 持有）。
    /// `stop()` 末尾提前 take+drop 释放，使 restart 时新 kernel 构建
    /// 前锁必然空闲；进程崩溃则由 OS 自动释放。
    daemon_guard: std::sync::Mutex<Option<crate::daemon_lock::DataDirGuard>>,
    /// 运行期配置快照（配置热更的唯一生效入口见 [`Kernel::reload_config`]）。
    config_store: crate::config::ConfigStore,
    /// 自引用弱句柄：reload 的 channel reconcile 需要 `Weak<Kernel>`
    /// 启动新实例（与 `server/mod.rs` 的 `Arc::downgrade` 惯例同源），
    /// 由 `build_kernel` 在 Arc 建成后填充。
    self_weak: std::sync::OnceLock<std::sync::Weak<Kernel>>,
    #[cfg(feature = "mcp")]
    pub(crate) mcp_manager: Arc<crate::mcp::McpManager>,
}

const SESSION_JSONL_CHUNK_BYTES: u64 = 256 * 1024;

/// Wall-clock duration until the next local midnight (fallback: 24h).
/// Recomputed before every auto-gc sleep, so clock changes and OS
/// suspend/resume self-correct on the next iteration.
fn duration_until_next_midnight() -> std::time::Duration {
    use chrono::TimeZone as _;
    let now = chrono::Local::now();
    let tomorrow = now.date_naive() + chrono::Duration::days(1);
    tomorrow
        .and_hms_opt(0, 0, 0)
        .and_then(|naive| chrono::Local.from_local_datetime(&naive).single())
        .and_then(|midnight| (midnight - now).to_std().ok())
        .unwrap_or(std::time::Duration::from_hours(24))
}

impl Kernel {
    /// Get session store from `agent_shared`
    pub async fn session_store(&self) -> Arc<dyn SessionStore> {
        self.agent_shared
            .session_store
            .clone()
            .expect("session_store not configured")
    }

    /// Configured agent identity name (`[agent] name`; the welcome card
    /// greets with it).
    pub(crate) fn agent_name(&self) -> String {
        self.cfg().agent.name.clone()
    }

    /// List all channels and their status.
    pub fn list_channels(&self) -> Vec<crate::channels::ChannelInfo> {
        match &self.channel_manager {
            Some(mgr) => mgr.list_channels(),
            None => Vec::new(),
        }
    }

    /// Get the channel manager (if channels are configured).
    pub fn channel_manager(&self) -> Option<Arc<crate::channels::hub::ChannelHub>> {
        self.channel_manager.clone()
    }

    /// Get pinned session store
    pub fn pinned_session_store(&self) -> Arc<dyn crate::storage::PinnedSessionStore> {
        self.pinned_session_store.clone()
    }

    /// List background shell tasks belonging to a session.
    pub fn list_background_shells(
        &self,
        session_id: &SessionId,
    ) -> Vec<crate::agent::BackgroundShellTask> {
        self.agent_shared
            .background_tasks
            .shell_tasks_for(session_id)
    }

    /// List ALL tracked background shell tasks across sessions
    /// (`/bg --all`).
    pub fn list_all_background_shells(&self) -> Vec<crate::agent::BackgroundShellTask> {
        self.agent_shared.background_tasks.shell_tasks()
    }

    /// List running subagents across ALL parent sessions (`/bg --all`):
    /// `sub_`-prefixed sessions whose phase is not idle.
    pub async fn list_all_running_subagents(&self) -> Result<Vec<crate::types::SubagentResponse>> {
        let mut out = Vec::new();
        let mut before = None;
        // sessions 表的 message_count 列无写方（恒 0），活度读数从消息
        // 存储现数（与 list_subagents 同一口径；/bg --all 为冷路径）。
        let message_store = self.message_store().await;
        loop {
            let page = self
                .list_sessions(
                    None,
                    crate::storage::session::SessionListScope::All,
                    None,
                    before,
                    50,
                )
                .await?;
            let page_has_more = page.next_cursor.is_some();
            let last_updated = page.sessions.last().map(|s| s.updated_at);
            for info in page.sessions {
                if !info.id.0.starts_with(crate::types::SUB_PREFIX) {
                    continue;
                }
                let session = self.session_response(info);
                if session.phase == "idle" {
                    continue;
                }
                let parent = session
                    .parent_id
                    .clone()
                    .unwrap_or_else(|| SessionId::from(String::new()));
                let message_count = message_store.count(&session.id.0).await? as i64;
                out.push(crate::types::SubagentResponse {
                    id: session.id,
                    alias: session.title,
                    parent_session_id: parent,
                    phase: session.phase,
                    is_running: true,
                    model_key: session.model_key,
                    created_at: session.created_at,
                    updated_at: session.updated_at,
                    message_count,
                });
            }
            if !page_has_more {
                break;
            }
            let Some(ts) = last_updated else { break };
            before = Some(ts);
        }
        Ok(out)
    }

    /// SIGTERM a background shell's whole process GROUP by task id. The
    /// child called `setsid` at spawn (shell.rs), so its pid doubles as
    /// the process-group id and signaling the group can't hit the daemon
    /// — but DOES reach grandchildren (`sh -c "sleep 60"`'s sleep),
    /// which would otherwise survive as orphans. Only signals: cleanup
    /// (tracker removal + `BackgroundTasksChanged`) rides the normal
    /// guard lifecycle when the process actually exits — decrementing
    /// anything here would double-count against the guard's own Drop.
    /// Returns false when the task id is unknown (already gone).
    pub async fn kill_background_shell(&self, session_id: &SessionId, task_id: &str) -> bool {
        let Some(task) = self
            .list_background_shells(session_id)
            .into_iter()
            .find(|t| t.task_id == task_id)
        else {
            return false;
        };
        match crate::utils::process::terminate_tree_by_pid(task.pid).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(pid = task.pid, error = %e, "failed to terminate background shell tree");
                false
            }
        }
    }

    /// Get favorite answer store
    pub fn favorite_store(&self) -> Arc<dyn crate::storage::FavoriteStore> {
        self.favorite_store.clone()
    }

    /// Get message store from `agent_shared`
    pub async fn message_store(&self) -> Arc<dyn MessageStore> {
        self.agent_shared
            .message_store
            .clone()
            .expect("message_store not configured")
    }

    /// The session's last recorded context occupancy in tokens (the most
    /// recent message's usage), for `/info`-style displays. `None` when no
    /// usage has been recorded or no message store is configured.
    pub async fn get_session_context_tokens(&self, session_id: &SessionId) -> Option<u32> {
        let store = self.agent_shared.message_store.as_ref()?;
        let messages = store
            .get(&session_id.0)
            .await
            .map_err(|e| {
                tracing::warn!(session_id = %session_id.0, error = %e, "context-token read failed");
                e
            })
            .ok()?;
        messages
            .iter()
            .rev()
            .find_map(|m| m.token_usage.map(|u| u.total_tokens))
    }

    /// Get checkpoint store from `agent_shared`
    pub async fn checkpoint_store(&self) -> Arc<dyn crate::checkpoint::CheckpointStore> {
        self.agent_shared
            .checkpoint_store
            .clone()
            .expect("checkpoint_store not configured")
    }

    /// Get cron store if configured.
    pub fn cron_store(&self) -> Option<Arc<dyn crate::cron::CronStore>> {
        self.cron_store.clone()
    }

    /// Intake 闸 token（server 启动时扇出给通道接收三环与 cron 触发）。
    pub fn intake_token(&self) -> tokio_util::sync::CancellationToken {
        self.intake.clone()
    }

    /// Intake 是否仍开放（`stop()` 第一步起为 false；RPC 起 run 拒绝用）。
    pub fn intake_open(&self) -> bool {
        !self.intake.is_cancelled()
    }

    /// Shared slot for the cron scheduler. `KernelServer` adopts this slot and
    /// fills it on start, so agents (cron tool) and the RPC dispatcher notify
    /// the same scheduler instance.
    pub fn cron_scheduler_slot(
        &self,
    ) -> Arc<std::sync::Mutex<Option<Arc<crate::cron::CronScheduler>>>> {
        Arc::clone(&self.cron_scheduler)
    }

    /// Shared slot for the daemon restart sink. `KernelServer` fills it
    /// when the daemon lifecycle supports restart (otherwise `None`).
    pub fn restart_slot(&self) -> Arc<std::sync::Mutex<Option<tokio::sync::mpsc::Sender<()>>>> {
        Arc::clone(&self.restart_tx)
    }

    /// Whether this kernel runs under a daemon that supports restart.
    pub fn can_restart(&self) -> bool {
        self.restart_tx.lock().unwrap().is_some()
    }

    /// Request a daemon restart. A request already in flight wins, making
    /// concurrent calls no-ops — the restart happens either way.
    pub fn request_restart(&self) {
        if let Some(tx) = self.restart_tx.lock().unwrap().clone() {
            let _ = tx.try_send(());
        }
    }

    /// 当前生效的配置快照。
    ///
    /// 所有配置值都从这里现读（工作单元开始时取一次、生命周期内不变），
    /// Kernel 不再持有 `agent_config` / `models` / `tasks` / `gc` 的启动副本。
    #[must_use]
    pub fn cfg(&self) -> Arc<crate::config::Snapshot> {
        self.config_store.get()
    }

    /// Get the runtime config store (hot-reload snapshot handle).
    pub fn config_store(&self) -> crate::config::ConfigStore {
        self.config_store.clone()
    }

    /// 由 `build_kernel` 在 Arc 建成后填充自引用（reload 的 channel
    /// reconcile 需要 `Weak<Kernel>` 启动新实例）。
    pub(crate) fn set_self_weak(&self, weak: std::sync::Weak<Kernel>) {
        let _ = self.self_weak.set(weak);
    }

    /// Get the disposable persistent KV cache (`None` when it failed to open).
    pub fn kv_cache(&self) -> Option<Arc<crate::kv_cache::KvCache>> {
        self.kv_cache.clone()
    }

    /// `ext_route`：source 的 pseudo-channel 路由。有渠道存储时复用
    /// `get_or_create_session` 单点（映射逻辑与键锁的唯一收口）；
    /// 无渠道存储的 daemon 回退内存路由表（同键空间的独立持锁）。
    pub async fn ext_route(&self, source: &str, key: &str) -> Result<(SessionId, bool)> {
        if source.is_empty() || key.is_empty() {
            return Err(KernelError::Config(
                "ext_route requires non-empty source and key".to_string(),
            ));
        }
        let channel = format!("ext:{source}");
        if let Some(hub) = &self.channel_manager {
            let store = hub.store();
            let (sid, reused) = crate::channels::hub_routing::get_or_create_session(
                &channel,
                &store,
                self,
                key,
                key,
                None,
                crate::channels::MappingKind::Normal,
            )
            .await?;
            return Ok((sid, !reused));
        }
        // 内存回退：无 channel store（无渠道配置的 daemon）。与
        // get_or_create_session 内建锁同键空间（两处不嵌套，无死锁）。
        let _guard = crate::utils::g_lock::g_lock(format!("channel_route:{channel}:{key}")).await;
        if let Some(sid) = self.ext_routes.get(&(source.to_string(), key.to_string())) {
            return Ok((sid.clone(), false));
        }
        let sid = self
            .create_session(CreateSessionInput {
                origin: crate::storage::SessionOrigin::Ext,
                ..CreateSessionInput::default()
            })
            .await?;
        self.ext_routes
            .insert((source.to_string(), key.to_string()), sid.clone());
        Ok((sid, true))
    }

    /// Get data directory from `agent_shared`
    pub async fn data_dir(&self) -> std::path::PathBuf {
        self.agent_shared.data_dir.clone()
    }

    /// The session's effective working directory: its stored `working_dir`,
    /// or the default workspace — the same rule the conductor applies at
    /// spawn time, including when the store has no entry for the session.
    pub(crate) async fn session_cwd(&self, session_id: &SessionId) -> std::path::PathBuf {
        let stored = self
            .session_store()
            .await
            .get(session_id)
            .await
            .ok()
            .flatten()
            .and_then(|info| info.working_dir);
        crate::utils::path::session_workspace_dir(
            &self.agent_shared.data_dir,
            stored.map(Into::into),
        )
    }

    /// Get usage store from `agent_shared`
    pub async fn usage_store(&self) -> Arc<dyn UsageStore> {
        self.agent_shared
            .usage_store
            .clone()
            .expect("usage_store not configured")
    }

    /// Get todo store from `agent_shared`
    pub async fn todo_store(&self) -> Arc<dyn crate::storage::TodoStore> {
        self.agent_shared
            .todo_storage
            .clone()
            .expect("todo_storage not configured")
    }

    /// Get the global notification bus.
    pub fn notification_bus(&self) -> Arc<crate::notification::NotificationBus> {
        self.notification_bus.clone()
    }

    /// Create a new kernel.
    ///
    /// `config_store` 是配置的唯一来源：模型表、默认模型、审批级别、agent
    /// 参数都在运行期经它现读，构造时不再另收一份副本。
    ///
    /// # Errors
    /// 配置校验（含重名 `[[models]]`）在解析阶段（[`crate::config::parse_effective_config`]
    /// → `Config::validate`）已经做过；这里只可能因存储/池初始化失败而报错。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: &StorageSet,
        config_store: crate::config::ConfigStore,
        skill_folders: Vec<std::path::PathBuf>,
        skill_scan_depth: usize,
        enable_cron: bool,
        channel_store: Option<Arc<dyn crate::channels::ChannelStore>>,
        daemon_guard: Option<crate::daemon_lock::DataDirGuard>,
    ) -> Result<Arc<Self>> {
        // 启动时的生效快照；运行期一律经 `self.cfg()` 现读，不再各自留副本。
        let effective = config_store.get();
        let agent_config = effective.agent.clone();
        let session_store = storage.session_store();
        let message_store = storage.message_store();
        let todo_storage = storage.todo_store();
        let checkpoint_store = storage.checkpoint_store();
        let data_dir = storage.data_dir().to_path_buf();
        let data_dir_for_conductor = data_dir.clone();
        let project_store = storage.project_store();
        let pinned_session_store = storage.pinned_session_store();
        let favorite_store = storage.favorite_store();

        let cron_store = if enable_cron {
            Some(storage.cron_store())
        } else {
            None
        };
        // Shared with `KernelServer`, which fills in the running scheduler on
        // start so that agents (cron tool) can notify it of job changes.
        let cron_scheduler = Arc::new(std::sync::Mutex::new(None));

        // 提前创建关停 token：持久化池挂它的 child（stop 时与
        // conductor 同时收到取消；池 drain_on_cancel 排空落盘）。
        let shutdown = tokio_util::sync::CancellationToken::new();
        // 会话持久化 worker 池（conductor 落盘出口；洪峰下慢 IO 写
        // ——生产为 jsonl——不再堵事件循环）。写口与 `message_store`
        // 同一实例。
        let persist_pool = Arc::new(persist_pool::build(
            message_store.clone(),
            shutdown.child_token(),
        ));

        let agent_shared = AgentShared::with_data_dir(
            config_store.clone(),
            Some(todo_storage),
            Some(agent_config.compactor.clone()),
            Some(session_store),
            Some(message_store),
            Some(storage.usage_store()),
            None,
            skill_folders,
            Some(checkpoint_store),
            data_dir,
        )
        .with_cron(cron_store.clone(), Arc::clone(&cron_scheduler))
        .with_project_store(Some(project_store.clone()))
        .with_skill_scan_depth(skill_scan_depth)
        .with_persist_pool(persist_pool);

        let channel_manager = channel_store.map(|store| {
            Arc::new(
                crate::channels::hub::ChannelHub::new(store)
                    .with_config_store(config_store.clone()),
            )
        });

        let agent_shared = agent_shared.with_channel_manager(channel_manager.clone());
        let event_bus = crate::comms::EventBus::new();
        let agent_shared = agent_shared.with_event_bus(event_bus.clone());
        // 任务服务要在 agent_shared 定稿前建好（agent 需要轮次上报口），
        // 因此 input_bus / notification_bus 提前创建。
        let input_bus = InputBus::new();
        let notification_bus = Arc::new(crate::notification::NotificationBus::new());
        let tasks = crate::tasks::TaskService::new(
            storage.task_store(),
            storage.session_store(),
            Arc::clone(&input_bus),
            notification_bus.clone(),
            config_store.clone(),
        );
        let agent_shared = agent_shared.with_turn_tracker(tasks.tracker());
        // Wire the MCP catalog into `AgentShared` before it is frozen into an `Arc`,
        // so main sessions, subagents, and `btw` all share it. `with_config` loads
        // plugin `mcp.toml`; `Kernel::start` -> `McpManager::start` spawns initial preconnect
        // and background maintenance tasks; servers also connect lazily.
        #[cfg(feature = "mcp")]
        let (agent_shared, mcp_manager) = {
            let data_dir = agent_shared.data_dir.clone();
            let mgr = crate::mcp::McpManager::new_with_parent(
                data_dir.clone(),
                crate::utils::path::session_workspace_dir(&data_dir, None),
                shutdown.child_token(),
            );
            let shared = agent_shared
                .with_tool_catalogs(vec![mgr.clone() as Arc<dyn crate::tools::ToolCatalog>]);
            (shared, mgr)
        };

        let agent_shared = Arc::new(agent_shared);
        agent_shared
            .background_tasks
            .set_notification_bus(notification_bus.clone());

        let cron_runner = crate::cron::CronActionRunner::new(
            agent_shared.session_store.clone(),
            Some(Arc::clone(&input_bus)),
            agent_shared.data_dir.clone(),
        );
        let rx = input_bus.subscribe_all();
        let intake = tokio_util::sync::CancellationToken::new();
        let conductor = Arc::new(Conductor::new(
            agent_shared.clone(),
            config_store.clone(),
            rx,
            event_bus,
            input_bus.clone(),
            data_dir_for_conductor,
            notification_bus.clone(),
            intake.clone(),
        ));
        tasks.set_runtime(Arc::clone(&conductor) as Arc<dyn crate::tasks::TaskRuntime>);
        let cron_store = if enable_cron {
            Some(storage.cron_store())
        } else {
            None
        };

        Ok(Arc::new(Self {
            agent_shared,
            input_bus,
            conductor,
            storage: storage.clone(),
            project_store,
            pinned_session_store,
            favorite_store,
            cron_store,
            cron_runner,
            cron_scheduler,
            restart_tx: Arc::new(std::sync::Mutex::new(None)),
            kv_cache: storage.kv_cache(),
            channel_manager,
            ext_routes: dashmap::DashMap::new(),
            connect_sessions: crate::channels::connect::ConnectSessions::new(config_store.clone()),
            notification_bus,
            tasks,
            shutdown,
            intake,
            started_at: Utc::now(),
            daemon_guard: std::sync::Mutex::new(daemon_guard),
            config_store,
            self_weak: std::sync::OnceLock::new(),
            #[cfg(feature = "mcp")]
            mcp_manager,
        }))
    }

    pub fn start(&self) {
        #[cfg(feature = "mcp")]
        self.mcp_manager.start();
        let conductor = self.conductor.clone();
        let token = self.shutdown.clone();
        tokio::spawn(async move { conductor.run(token).await });
        self.start_auto_gc();
        self.start_task_reaper();
    }

    /// 任务结算器：先订阅 `Stopped`，再对账启动前没结束的轮次。
    ///
    /// 顺序有讲究：先订阅才不会有「订阅窗口内结束的 turn」漏记账。
    ///
    /// 对账只在**独占 data_dir 的进程**（拿到 daemon 锁的那个）上进行：
    /// 本地 kernel（`yomi tui` 本地模式）与 daemon 共用同一个库，它启动时
    /// 库里的 `turn_started` 全是 daemon 正在跑的轮次，一并收拾就会把别人
    /// 的轮次标成 `shutdown`。
    fn start_task_reaper(&self) {
        let Some(event_bus) = self.agent_shared.event_bus.clone() else {
            return;
        };
        let tasks = Arc::clone(&self.tasks);
        crate::tasks::spawn_turn_reaper(
            Arc::clone(&tasks),
            &event_bus,
            self.shutdown.child_token(),
        );
        if !self.owns_data_dir() {
            return;
        }
        let started_at = self.started_at;
        tokio::spawn(async move {
            match crate::tasks::reconcile_at_startup(&tasks, started_at).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(settled = n, "task reconcile: closed interrupted turns"),
                Err(e) => tracing::warn!("task reconcile failed: {e}"),
            }
        });
    }

    /// 这个 kernel 是否独占了 data_dir（持有 daemon 单例锁）。
    fn owns_data_dir(&self) -> bool {
        match self.daemon_guard.lock() {
            Ok(guard) => guard.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        }
    }

    /// Garbage-collect expired session resources.
    ///
    /// 循环常驻，每轮现读 `[gc]`：`auto` 关掉只跳过本轮，`retention_days`
    /// 之类改了下一轮即生效（值类字段，不重启）。循环本身是与进程同寿命的
    /// 一条后台任务，不随 reload 重建。先跑一轮兜停机期间的过期会话，之后
    /// 每日本地零点一轮；单轮失败只记日志，不中断循环。
    fn start_auto_gc(&self) {
        let config = self.config_store.clone();
        let storage = self.storage.clone();
        let conductor = self.conductor.clone();
        let agent_shared = self.agent_shared.clone();
        let input_bus = self.input_bus.clone();
        let token = self.shutdown.child_token();
        tokio::spawn(async move {
            loop {
                let gc = config.get().gc.clone();
                if gc.auto {
                    // Refresh exclusions every round: sessions with a live agent
                    // must keep their data even when long expired.
                    let mut opts = crate::storage::GcOptions::from_config(&gc, false);
                    opts.exclude_sessions = conductor.loaded_session_ids();
                    match storage.gc().run(&opts).await {
                        Ok(report) => {
                            // 清除与 delete_session 同语义：被清扫的会话不
                            // 再接收输入、不再 spawn，残留后台 shell 杀掉
                            // （活会话已被 exclude_sessions 排除，这里主要
                            // 兜"后台任务在跑但 agent 未加载"的边角）。
                            for sid in &report.sessions {
                                conductor.tombstone_session(sid);
                                let _ = input_bus
                                    .publish(sid.clone(), crate::agent::AgentInput::Cancel);
                                terminate_shell_tasks(
                                    agent_shared.background_tasks.shell_tasks_for(sid),
                                )
                                .await;
                            }
                            tracing::info!(
                                sessions = report.sessions.len(),
                                orphan_files = report.orphan_files_deleted,
                                assets = report.assets_deleted,
                                bytes_reclaimed = report.bytes_reclaimed,
                                errors = report.errors.len(),
                                "auto gc completed"
                            );
                        }
                        Err(e) => tracing::warn!("auto gc failed: {e}"),
                    }
                }
                tokio::select! {
                    biased;
                    () = token.cancelled() => break,
                    () = tokio::time::sleep(duration_until_next_midnight()) => {}
                }
            }
        });
    }

    /// 防御性强拆（宿主进程放弃等待 serve 时用）：只发信号不等待——
    /// intake 与 shutdown 两个 token 全部取消，通道/conductor/cron
    /// 必死。正常关停走 `stop()`（有排空）；本方法不替代它，只保证
    /// "等不及先走"时旧内核不会活着与新内核并存（S2）。
    pub fn close_tokens(&self) {
        self.intake.cancel();
        self.shutdown.cancel();
        #[cfg(feature = "mcp")]
        self.mcp_manager.initiate_shutdown();
    }

    /// Gracefully stop the kernel and all background tasks（outside-in
    /// 四段式）：① 关入口——cancel intake token（conductor spawn 闸、
    /// 通道三环、cron 触发、RPC 起 run 同时关闭），run 集合从此只减
    /// 不增；② 排空——取消全部 agent 并等它们真正退出（
    /// `conductor::shutdown_all_agents`，turn 收尾含 hook 链总上界
    /// 35s；此刻 shutdown 尚未 cancel，obs forwarder / 通道投递链全
    /// 部存活，终态事件正常投递，状态卡 morph 进终态而不是冻结在
    /// "运行中"）；③ 收后台——按进程组收掉仍登记的 shell（run 排空后
    /// 没人再等它们）；④ 拆除——
    /// cancel 全部后台（conductor 停分发、持久化池开始 drain），等持
    /// 久化池排空（10s 上界，超时 warn——单 key 排空的 30s 上界在
    /// `persist_pool::wait_drained`，两者互参），最后关 bus（排空期
    /// 间 conductor 残臂仍可能 publish）。
    /// **唯一的关停入口**——daemon 重启/CLI 退出走它，已入队的
    /// 落盘写不被进程退出截断；只需"立即信号"的场景请直接取消
    /// `shutdown` token。
    pub async fn stop(&self) {
        self.agent_shared.background_tasks.mark_shutting_down();
        // 取消 turn 会连带杀后台 shell 并移出 tracker、完成 steer 随关停丢失，故提前快照并与实杀列表取并集。
        // 杀进程仍用第③步现取列表，避免向已退出进程组重复发信号。
        let shells_for_notes = self.agent_shared.background_tasks.shell_tasks();
        // ① 关入口。
        self.intake.cancel();
        // ② 排空在跑 run。
        self.stop_active_runs().await;
        // ③ 收掉仍登记的后台 shell：run 排空后它们不再有人等，daemon 退出
        // 会让句柄随 runtime 一起丢（只剩 kill_on_drop 收组长），必须显式
        // 按进程组收干净——否则后裔成孤儿、tracker 账目永远挂着。
        let live_shells = self.agent_shared.background_tasks.shell_tasks();
        if !live_shells.is_empty() {
            tracing::info!(
                count = live_shells.len(),
                "terminating tracked background shells on shutdown"
            );
        }
        // 并发收：单个任务最坏要走满宽限期（3s），串行 N 个会把停机拖成
        // 3N 秒，而 release_daemon_guard 排在最后、重启进程在等锁。
        terminate_shell_tasks(live_shells.clone()).await;
        // run 排空后关闭 MCP 连接
        #[cfg(feature = "mcp")]
        self.mcp_manager.shutdown().await;
        // ④ 拆除。
        self.shutdown.cancel();
        // 等 conductor 兜底臂静止再关 bus（二轮评审 Should-fix）：只被
        // 臂杀死的 run（②最后一拍后落入 active 的 spawn），其 Stopped
        // 须先落进 bus 队列——bus 关闭后 subscriber 只收存量，晚到事件
        // 丢弃会让占位卡冻结在"运行中"（原 bug 的最窄形态）。上界与臂
        // 自身 5s 对齐，不引入新的卡死面。
        let arm_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.conductor.running_sessions().is_empty()
            && tokio::time::Instant::now() < arm_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let mut drain_timed_out = false;
        if let Some(ref pool) = self.agent_shared.persist_pool {
            if tokio::time::timeout(std::time::Duration::from_secs(10), pool.wait_all_idle())
                .await
                .is_err()
            {
                tracing::warn!("persist pool drain timed out on shutdown; tail writes may be lost");
                drain_timed_out = true;
            }
        }
        // 排空超时池 worker 可能仍在写同一 jsonl，跳过直写防并发 append。
        if !drain_timed_out {
            // 持久化池排空后再直写，避免被池内排队的全量 replace 覆盖。
            if let Some(store) = self.agent_shared.message_store.as_deref() {
                persist_stopped_shell_notes(store, shells_for_notes, live_shells).await;
            }
        }
        self.input_bus.shutdown();
        if let Some(ref bus) = self.agent_shared.event_bus {
            bus.shutdown();
        }
        // 最后释放 data_dir 单例锁：此时调度器与在跑 run 已全部停止，
        // 新 daemon 可以安全构建。锁早于此处释放（而不是拖到进程退出）
        // 是 restart 交接确定性的关键（serve() 在返回前调用本函数，
        // 之后才 spawn 替换进程）。
        self.release_daemon_guard();
    }

    /// 释放 `data_dir` 单例锁（若有）。`stop()` 末尾自动调用；此外专供
    /// `KernelServer::force_shutdown` 使用——那条路只 cancel token、
    /// 不跑 `stop()`，若不显式释放，新 daemon 在旧 kernel 的 Arc 全部
    /// 掉落前会撞自己的锁（GUI 强拆重启的常态路径）。
    pub fn release_daemon_guard(&self) {
        // poison 无需恢复：守卫唯一职责就是被 drop 以放锁。
        match self.daemon_guard.lock() {
            Ok(mut guard) => {
                if guard.take().is_some() {
                    tracing::info!("daemon singleton lock released");
                }
            }
            Err(poisoned) => {
                drop(poisoned.into_inner().take());
            }
        }
    }

    /// 关停第②步：取消全部 loaded agent（含 idle——rewind/compact 内
    /// 联窗口也在收尾语义内）并等它们退出。入口已在第①步关闭（不再
    /// spawn，含 Cancel 臂 respawn）。等待有上界（35s = 一条 hook 的
    /// 30s 硬顶 + 余量）——卡死或不可中断的工具不阻塞关停（超时仅
    /// 意味着终态 PATCH 可能没赶上，结局与直接 cancel 相同，不会更
    /// 糟）。
    async fn stop_active_runs(&self) {
        /// 终态事件（Stopped）投递 grace：event bus → obs forwarder →
        /// 通道状态卡 PATCH（settle 带 usage 拉取时两次 RTT）。投递无
        /// 完成信号可用，给固定窗口。
        const SETTLE_DELIVERY_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);

        // 直接取消并等全部 agent 退出（含 turn 收尾的 35s 宽限）——
        // 不再经 input_bus 的 /stop 臂：那条面向交互响应，条目先移除、
        // 5s 后 detach，turn_end hook 链会被随后的进程拆除截断
        // （2026-09-21 评审 M1：headless 同型洞的 daemon 形态）。
        // 取消时没有非 idle agent = 零开销（不留终态投递 grace）。
        if self.conductor.shutdown_all_agents().await {
            tokio::time::sleep(SETTLE_DELIVERY_GRACE).await;
        }
    }

    // ── Project API ──────────────────────────────────────────────────────

    /// Create a new project.
    /// If a project already exists for the given directory, returns the existing one.
    pub async fn create_project(
        &self,
        dir: std::path::PathBuf,
        name: Option<String>,
        instruction: Option<String>,
    ) -> Result<Project> {
        let abs = tokio::fs::canonicalize(&dir).await.unwrap_or(dir);
        let dir_str = abs.to_str().ok_or_else(|| SessionError::Other {
            message: "Invalid project directory path".to_string(),
        })?;

        // Check for existing project by directory
        if let Some(existing) = self.project_store.get_by_dir(dir_str).await? {
            return Ok(existing);
        }

        let name = name.unwrap_or_else(|| {
            abs.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Unnamed")
                .to_string()
        });
        let instruction = instruction.unwrap_or_default();
        let id = ProjectId::new();
        self.project_store
            .create(&id, &name, dir_str, &instruction)
            .await?;
        Ok(Project {
            id,
            name,
            dir: abs,
            instruction,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
    }

    /// List all projects
    pub async fn list_projects(&self) -> Result<Vec<Project>> {
        self.project_store.list().await
    }

    /// Get project by ID
    pub async fn get_project(&self, id: &ProjectId) -> Result<Option<Project>> {
        self.project_store.get(id).await
    }

    /// Update a project's name and/or instruction (`None` leaves it unchanged)
    pub async fn update_project(
        &self,
        id: &ProjectId,
        name: Option<String>,
        instruction: Option<String>,
    ) -> Result<()> {
        self.project_store
            .update(id, name.as_deref(), instruction.as_deref())
            .await
    }

    /// Rename a session (update title in storage, normalized: collapse whitespace, truncated to 20 chars).
    pub async fn rename_session(&self, id: &SessionId, title: String) -> Result<()> {
        let _guard = crate::utils::g_lock::g_lock(session_title_lock_key(id)).await;
        let title = normalize_session_title(&title);
        self.session_store().await.update_title(id, &title).await?;
        let noti = crate::notification::Notification::TitleUpdated {
            session_id: id.clone(),
            title: title.clone(),
        };
        let _ = self.notification_bus.send(noti);
        Ok(())
    }

    /// Pin a session to the top of the sidebar, optionally with an emoji.
    pub async fn pin_session(&self, id: &SessionId, emoji: Option<String>) -> Result<()> {
        self.pinned_session_store().pin(id, emoji.as_deref()).await
    }

    /// Unpin a session from the sidebar.
    pub async fn unpin_session(&self, id: &SessionId) -> Result<()> {
        self.pinned_session_store().unpin(id).await
    }

    /// Update the emoji for a pinned session.
    pub async fn set_pinned_session_emoji(
        &self,
        id: &SessionId,
        emoji: Option<String>,
    ) -> Result<()> {
        self.pinned_session_store()
            .update_emoji(id, emoji.as_deref())
            .await
    }

    /// List pinned sessions with their session metadata.
    pub async fn list_pinned_sessions(&self) -> Result<Vec<crate::storage::PinnedSessionDetail>> {
        self.pinned_session_store().list_with_details().await
    }

    // ── Favorites ────────────────────────────────────────────────────────

    /// Favorite an assistant answer (snapshots its content).
    pub async fn add_favorite(
        &self,
        input: crate::storage::AddFavoriteInput,
    ) -> Result<crate::storage::FavoriteAnswer> {
        self.favorite_store().add(input).await
    }

    /// Remove a favorite by id.
    pub async fn remove_favorite(&self, id: &str) -> Result<()> {
        self.favorite_store().remove(id).await
    }

    /// Remove a favorite by its source message.
    pub async fn remove_favorite_by_message(
        &self,
        session_id: &SessionId,
        message_id: &crate::types::MessageId,
    ) -> Result<()> {
        self.favorite_store()
            .remove_by_message(session_id, message_id)
            .await
    }

    /// List favorited answers, most recent first.
    pub async fn list_favorites(
        &self,
        query: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::storage::FavoriteAnswer>> {
        self.favorite_store()
            .list(query.as_deref(), limit, offset)
            .await
    }

    /// Update the note on a favorite.
    pub async fn update_favorite_note(&self, id: &str, note: Option<String>) -> Result<()> {
        self.favorite_store().update_note(id, note.as_deref()).await
    }

    /// Delete a project **and all its sessions** (including subagent children)
    /// with their resources: message history, todos, file states,
    /// checkpoints, spilled tool outputs and channel mappings. `token_usage`
    /// rows are kept.
    ///
    /// Running agents of affected sessions are cancelled (best-effort) before
    /// deletion. Returns a [`crate::storage::GcReport`] describing what was
    /// removed.
    pub async fn delete_project(&self, id: &ProjectId) -> Result<crate::storage::GcReport> {
        let session_ids = self.session_store().await.list_ids_by_project(id).await?;

        // Best-effort: cancel any running agent so it stops writing to
        // storage while we delete underneath it.
        for sid in &session_ids {
            self.cancel(sid);
        }

        let report = self.storage.gc().purge_sessions(&session_ids).await?;
        self.project_store.delete(id).await?;

        tracing::info!(
            project_id = %id.0,
            sessions = report.sessions.len(),
            files = report.files_deleted,
            checkpoints = report.checkpoint_dirs_deleted,
            tool_outputs = report.tool_output_dirs_deleted,
            bytes = report.bytes_reclaimed,
            "project deleted (cascade)"
        );
        Ok(report)
    }

    // ── Model API ────────────────────────────────────────────────────────

    /// List all available models (sorted by name)
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(self
            .cfg()
            .models
            .values()
            .map(|m| ModelInfo {
                name: m.name.clone(),
                model_id: m.model_id.clone(),
                provider: m.provider.to_string(),
                context_window: m.context_window,
            })
            .collect())
    }

    /// Get the current model name for a session (falls back to `default_model`)
    pub async fn get_session_model(&self, session_id: &SessionId) -> String {
        match self.session_store().await.get(session_id).await {
            Ok(Some(info)) => info
                .model_key
                .unwrap_or_else(|| self.cfg().agent.default_model.clone()),
            _ => self.cfg().agent.default_model.clone(),
        }
    }

    /// The configured default model key.
    pub fn default_model_key(&self) -> String {
        self.cfg().agent.default_model.clone()
    }

    /// Set the model for a session (persisted to database), returning the
    /// persisted pin (`None` = unpinned).
    ///
    /// 设成配置默认模型时不是钉选而是清钉选——会话回到跟随
    /// `default_model`（含以后的默认变更）；钉选只承载非默认选择。
    pub async fn set_session_model(
        &self,
        session_id: &SessionId,
        key: &str,
    ) -> Result<Option<String>> {
        if !self.cfg().models.contains_key(key) {
            return Err(SessionError::Other {
                message: format!("Model '{key}' not found in config"),
            }
            .into());
        }
        let default = key == self.cfg().agent.default_model;
        let store = self.session_store().await;
        let rows_affected = if default {
            store.clear_model_key(session_id).await?
        } else {
            store.update_model_key(session_id, key).await?
        };
        if rows_affected == 0 {
            return Err(SessionError::NotFound {
                session_id: session_id.0.to_string(),
            }
            .into());
        }
        Ok((!default).then(|| key.to_string()))
    }

    /// Clear the session's model override — it follows the configured
    /// default again (and picks up future default changes).
    pub async fn clear_session_model(&self, session_id: &SessionId) -> Result<()> {
        let rows_affected = self
            .session_store()
            .await
            .clear_model_key(session_id)
            .await?;
        if rows_affected == 0 {
            return Err(SessionError::NotFound {
                session_id: session_id.0.to_string(),
            }
            .into());
        }
        Ok(())
    }

    /// The session's effective context window, its explicit override (if
    /// any), and the resolved model's configured default. The model key
    /// resolution mirrors `AgentShared::resolve_model`（含 stale key 回落
    /// 默认模型）；默认模型自身不在注册表（配置残缺）时模型默认编造为
    /// `compactor::DEFAULT_CONTEXT_WINDOW` 供展示——该边界 `resolve_model`
    /// 会直接报错，数字不再可比。
    pub async fn get_session_context_window(
        &self,
        session_id: &SessionId,
    ) -> Result<ContextWindowInfo> {
        let info = self.session_store().await.get(session_id).await?;
        let Some(info) = info else {
            return Err(SessionError::NotFound {
                session_id: session_id.0.to_string(),
            }
            .into());
        };
        let mut model_key = info
            .model_key
            .unwrap_or_else(|| self.cfg().agent.default_model.clone());
        if !self.cfg().models.contains_key(&model_key) {
            model_key.clone_from(&self.cfg().agent.default_model);
        }
        let model_default = self
            .cfg()
            .models
            .get(&model_key)
            .map_or(crate::compactor::DEFAULT_CONTEXT_WINDOW, |m| {
                m.context_window
            });
        let override_ = info
            .settings
            .and_then(|s| s.context_window)
            // 与 resolve_model 同规：0 值（只可能来自手工改库）视为无覆盖，
            // 展示与运行行为保持一致。
            .filter(|&cw| cw > 0);
        Ok(ContextWindowInfo {
            effective: override_.unwrap_or(model_default),
            override_,
            model_default,
            model_key,
        })
    }

    /// Set (`Some`) or clear (`None`) the session's context-window
    /// override（settings 袋按键原子写；`Some(0)` 拒绝）。
    pub async fn set_session_context_window(
        &self,
        session_id: &SessionId,
        tokens: Option<u32>,
    ) -> Result<()> {
        if tokens == Some(0) {
            return Err(SessionError::Other {
                message: "context_window must be greater than 0".to_string(),
            }
            .into());
        }
        let rows_affected = match tokens {
            Some(t) => {
                self.session_store()
                    .await
                    .set_setting(session_id, "context_window", serde_json::json!(t))
                    .await?
            }
            None => {
                self.session_store()
                    .await
                    .remove_setting(session_id, "context_window")
                    .await?
            }
        };
        if rows_affected == 0 {
            return Err(SessionError::NotFound {
                session_id: session_id.0.to_string(),
            }
            .into());
        }
        Ok(())
    }

    // ── Session API ──────────────────────────────────────────────────────

    /// Create a new session with the given input.
    #[tracing::instrument(skip(self, input))]
    pub async fn create_session(&self, input: CreateSessionInput) -> Result<SessionId> {
        let project = match &input.project_id {
            Some(pid) => {
                Some(
                    self.project_store
                        .get(pid)
                        .await?
                        .ok_or_else(|| SessionError::Other {
                            message: format!("Project {} not found", pid.0),
                        })?,
                )
            }
            None => None,
        };

        // working_dir 缺省时继承项目目录（创建时定型存储），而不是运行时
        // 才回落 data_dir/workspace——定型后各处的 cwd 解析（spawn、
        // workspace 技能/模板、渠道附件投递）自然一致。
        let working_dir = if let Some(p) = input.working_dir {
            let canonical = tokio::fs::canonicalize(&p).await;
            Some(canonical.unwrap_or(p).to_string_lossy().to_string())
        } else {
            project
                .as_ref()
                .map(|p| p.dir.to_string_lossy().to_string())
        };

        let id = SessionId::new();

        // 未指定审批级别时回落到配置 auto_approve
        let auto_approve_level = input.auto_approve_level.unwrap_or(self.cfg().auto_approve);

        self.session_store()
            .await
            .create(crate::storage::NewSession {
                project_id: input.project_id.clone(),
                working_dir,
                auto_approve_level: Some(auto_approve_level.as_str().to_string()),
                // 钉选只承载非默认选择：创建时传配置默认视同未指定
                // （与 set_session_model 的清钉选语义一致）。
                model_key: input
                    .model_key
                    .filter(|k| k != &self.cfg().agent.default_model),
                settings: input.context_window.filter(|&cw| cw > 0).map(|cw| {
                    crate::storage::SessionOverrides {
                        context_window: Some(cw),
                        ..Default::default()
                    }
                }),
                origin: input.origin,
                ..crate::storage::NewSession::new(id.clone())
            })
            .await?;

        if let Some(ref pid) = input.project_id {
            let _ = self.project_store.touch(pid).await;
        }
        tracing::info!("created");
        Ok(id)
    }

    /// Restore a session from storage by its ID.
    pub async fn restore_session(&self, session_id: &SessionId) -> Result<SessionId> {
        let info = self
            .session_store()
            .await
            .get(session_id)
            .await?
            .ok_or_else(|| {
                KernelError::from(SessionError::NotFound {
                    session_id: session_id.0.to_string(),
                })
            })?;

        tracing::info!(session_id = %session_id.0, "Restoring from storage");
        Ok(info.id)
    }

    /// Fork a session: create new session with copied history from parent.
    /// Also copies message history, todo list, file states, and checkpoints.
    #[tracing::instrument(skip(self, auto_approve_level), fields(parent_id = %parent_id.0))]
    pub async fn fork_session(
        &self,
        parent_id: &SessionId,
        auto_approve_level: Level,
    ) -> Result<SessionId> {
        let parent_info = self
            .session_store()
            .await
            .get(parent_id)
            .await?
            .ok_or_else(|| {
                KernelError::from(SessionError::NotFound {
                    session_id: parent_id.0.to_string(),
                })
            })?;

        let new_id = self.session_store().await.fork(parent_id).await?;
        // Override the copied level with the requested one
        self.session_store()
            .await
            .update_auto_approve_level(&new_id, auto_approve_level.as_str())
            .await?;
        // Set title: "Forked: <parent_title>"。父会话没有标题时留空——标题只在
        // 为空时生成一次，写一个 "Forked: Untitled" 会让副本永远顶这个名字。
        if let Some(parent_title) = parent_info
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
        {
            let new_title = format!("Forked: {parent_title}");
            self.rename_session(&new_id, new_title).await?;
        }
        tracing::info!("forked session {}", new_id.0);

        // Copy message history from parent to child
        let message_store = self.message_store().await;
        if let Ok(msgs) = message_store.get(&parent_id.0).await {
            if !msgs.is_empty() {
                if let Err(e) = message_store.replace(&new_id.0, &msgs).await {
                    tracing::warn!("failed to copy message history: {}", e);
                } else {
                    tracing::info!("copied {} messages", msgs.len());
                }
            }
        }

        // Copy todo list from parent to child
        let todo_store = self.todo_store().await;
        if let Ok(Some(todos)) = todo_store.load(&parent_id.0).await {
            if let Err(e) = todo_store.save(&new_id.0, &todos).await {
                tracing::warn!("failed to copy todo list: {}", e);
            } else {
                tracing::info!("copied todo list");
            }
        }

        // Copy per-session rules from parent to child: rules are part of
        // the session's spawn-time prompt, so dropping them on fork would
        // silently change the forked session's behavior. Copy failures
        // degrade to "no rules" — never fail the fork.
        let data_dir = self.data_dir().await;
        if let (Some(src), Some(dst)) = (
            crate::prompt::session_rules_path(&data_dir, &parent_id.0),
            crate::prompt::session_rules_path(&data_dir, &new_id.0),
        ) {
            match tokio::fs::copy(&src, &dst).await {
                Ok(_) => tracing::info!("copied session rules"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!("failed to copy session rules: {}", e),
            }
        }

        // Copy checkpoints from parent to child
        let checkpoint_store = self.checkpoint_store().await;
        match checkpoint_store
            .copy_session_checkpoints(&parent_id.0, &new_id.0)
            .await
        {
            Ok(0) => tracing::debug!("no checkpoints to copy"),
            Ok(n) => tracing::info!("copied {} checkpoints", n),
            Err(e) => tracing::warn!("failed to copy checkpoints: {}", e),
        }

        tracing::info!("forked session {} initialized", new_id.0);
        Ok(new_id)
    }

    /// List sessions with cursor-based pagination.
    pub async fn list_sessions(
        &self,
        project_id: Option<&ProjectId>,
        scope: crate::storage::session::SessionListScope,
        origins: Option<&[crate::storage::SessionOrigin]>,
        before: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<crate::client::PaginatedSessions> {
        let (sessions, next_cursor) = self
            .session_store()
            .await
            .list(project_id, scope, origins, before, limit)
            .await?;
        Ok(crate::client::PaginatedSessions {
            sessions,
            next_cursor,
        })
    }

    /// List running sessions from the authoritative in-memory agent registry,
    /// hydrated with persisted session metadata.
    pub async fn read_session_jsonl(
        &self,
        session_id: &SessionId,
        before_offset: Option<u64>,
        after_offset: Option<u64>,
    ) -> Result<crate::client::SessionJsonlChunk> {
        let safe_id = session_id.0.replace(['/', '\\'], "_");
        let path = self
            .agent_shared
            .data_dir
            .join("sessions")
            .join(format!("{safe_id}.jsonl"));
        tokio::task::spawn_blocking(move || {
            crate::utils::file_chunk::read_utf8_file_chunk(
                &path,
                before_offset,
                after_offset,
                SESSION_JSONL_CHUNK_BYTES,
                true,
            )
        })
        .await
        .map_err(|error| KernelError::io(format!("session JSONL reader failed: {error}")))?
        .map_err(|error| KernelError::io(format!("failed to read session JSONL: {error}")))
    }

    pub async fn list_running_sessions(&self) -> Result<Vec<crate::types::RunningSessionResponse>> {
        let shell_tasks_by_session = self
            .agent_shared
            .background_tasks
            .shell_tasks()
            .into_iter()
            .fold(
                std::collections::HashMap::<SessionId, Vec<crate::agent::BackgroundShellTask>>::new(
                ),
                |mut tasks, task| {
                    tasks.entry(task.session_id.clone()).or_default().push(task);
                    tasks
                },
            );
        let mut states: std::collections::HashMap<SessionId, AgentState> = self
            .conductor
            .running_sessions()
            .into_iter()
            .map(|snapshot| (snapshot.session_id, snapshot.state))
            .collect();
        let background_session_ids = self.agent_shared.background_tasks.active_session_ids();
        for session_id in background_session_ids {
            states.entry(session_id).or_insert(AgentState::Idle);
        }

        let store = self.session_store().await;
        let mut sessions = Vec::with_capacity(states.len());
        for (session_id, state) in states {
            let Some(info) = store.get(&session_id).await? else {
                // A newly spawned subagent can briefly precede its persisted row.
                continue;
            };
            let background_shells = shell_tasks_by_session
                .get(&info.id)
                .cloned()
                .unwrap_or_default();
            let background_task_count = [
                crate::agent::BackgroundTaskKind::Subagent,
                crate::agent::BackgroundTaskKind::Shell,
            ]
            .into_iter()
            .map(|kind| self.agent_shared.background_tasks.count(&info.id, kind))
            .sum();
            sessions.push(crate::types::RunningSessionResponse {
                id: info.id,
                parent_id: info.parent_id,
                title: info.title,
                project_id: info.project_id,
                phase: agent_state_phase(state).to_string(),
                background_task_count,
                background_shells,
            });
        }
        sessions.sort_by(|left, right| left.id.0.cmp(&right.id.0));
        Ok(sessions)
    }

    /// List direct subagent children with their current runtime phase.
    pub async fn list_subagents(
        &self,
        parent_session_id: &SessionId,
    ) -> Result<Vec<crate::types::SubagentResponse>> {
        let subagents = self
            .session_store()
            .await
            .list_subagents(parent_session_id)
            .await?;
        // sessions 表的 message_count 列无写方（恒 0），活度读数从消息
        // 存储现数（jsonl 为行数，O(文件) 不解析）。
        let message_store = self.message_store().await;
        let mut responses = Vec::with_capacity(subagents.len());
        for info in subagents {
            let session = self.session_response(info);
            let message_count = message_store.count(&session.id.0).await? as i64;
            let is_running = session.phase != "idle";
            responses.push(crate::types::SubagentResponse {
                id: session.id,
                alias: session.title,
                parent_session_id: session
                    .parent_id
                    .expect("list_subagents only returns sessions with a parent"),
                phase: session.phase,
                is_running,
                model_key: session.model_key,
                created_at: session.created_at,
                updated_at: session.updated_at,
                message_count: message_count as i64,
            });
        }
        Ok(responses)
    }

    /// Return the number of sessions currently live in memory.
    pub fn live_session_count(&self) -> usize {
        self.conductor.active_count()
    }

    /// Daemon boot time (drives `/status` uptime).
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    /// Whether the session has a live agent task with an active (non-idle) run.
    pub fn is_session_running(&self, session_id: &SessionId) -> bool {
        self.conductor.is_running(session_id)
    }

    /// List skills available to a session, merging global skills with workspace skills.
    /// Workspace skills take precedence on name collision.
    #[tracing::instrument(skip(self), fields(session_id = %session_id.0))]
    pub async fn list_session_skills(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<Arc<crate::skill::Skill>>> {
        let info = self
            .session_store()
            .await
            .get(session_id)
            .await?
            .ok_or_else(|| SessionError::NotFound {
                session_id: session_id.0.to_string(),
            })?;

        let cwd = Some(crate::utils::path::session_workspace_dir(
            &self.data_dir().await,
            info.working_dir.map(std::path::PathBuf::from),
        ));

        let workspace_skill_dir = match cwd.as_ref() {
            Some(dir) => crate::skill::workspace_skill_dir(dir).await,
            None => None,
        };

        let skill_folders = crate::skill::session_skill_folders(
            &self.agent_shared.skill_folders,
            workspace_skill_dir,
        );
        let skills = self.agent_shared.skill_loader.load(skill_folders).await;

        Ok(skills)
    }

    /// Resolve the cwd used to resolve workspace-layer agent templates of a
    /// session: session `working_dir` → `<data_dir>/workspace`.
    ///
    /// Deliberately mirrors the subagent spawn resolution
    /// (`tools/subagent.rs`, `kernel/conductor.rs`) — the panel must show
    /// what spawn sees. Sessions created with a project get the project
    /// dir stamped into `working_dir` at creation time, so the chain
    /// needs no project lookup (same for `list_session_skills`).
    /// `None` session means no workspace context.
    async fn session_asset_cwd(
        &self,
        session_id: Option<&SessionId>,
    ) -> Result<Option<std::path::PathBuf>> {
        let Some(sid) = session_id else {
            return Ok(None);
        };
        let info =
            self.session_store()
                .await
                .get(sid)
                .await?
                .ok_or_else(|| SessionError::NotFound {
                    session_id: sid.0.to_string(),
                })?;
        let cwd = crate::utils::path::session_workspace_dir(
            &self.data_dir().await,
            info.working_dir.map(std::path::PathBuf::from),
        );
        Ok(Some(cwd))
    }

    /// List effective agent templates (builtin → global → workspace merged),
    /// matching what the subagent tool resolves at spawn time.
    pub async fn list_agent_templates(
        &self,
        session_id: Option<&SessionId>,
    ) -> Result<Vec<crate::agent_tmpl::AgentTemplate>> {
        let cwd = self.session_asset_cwd(session_id).await?;
        let global = crate::agent_tmpl::global_dir(&self.data_dir().await);
        Ok(crate::agent_tmpl::list(&global, cwd.as_deref()).await)
    }

    async fn agent_template_root(
        &self,
        session_id: Option<&SessionId>,
        scope: crate::agent_tmpl::TemplateScope,
    ) -> Result<std::path::PathBuf> {
        use crate::agent_tmpl::TemplateScope;
        match scope {
            TemplateScope::Global => Ok(crate::agent_tmpl::global_dir(&self.data_dir().await)),
            TemplateScope::Workspace => {
                let cwd = self.session_asset_cwd(session_id).await?.ok_or_else(|| {
                    SessionError::Other {
                        message: "workspace template scope requires a session context".to_string(),
                    }
                })?;
                Ok(cwd.join(crate::agent_tmpl::WORKSPACE_DIR))
            }
        }
    }

    /// Create or overwrite a custom template at the given scope.
    pub async fn save_agent_template(
        &self,
        session_id: Option<&SessionId>,
        scope: crate::agent_tmpl::TemplateScope,
        name: &str,
        body: &str,
    ) -> Result<()> {
        crate::prompt::template::validate(body)
            .map_err(|e| KernelError::config(format!("agent template `{name}`: {e}")))?;
        let root = self.agent_template_root(session_id, scope).await?;
        crate::agent_tmpl::save(&root, name, body).await?;
        Ok(())
    }

    /// Delete a custom template layer; deleting an override reveals the
    /// lower layer again. Builtin templates are not on disk and thus
    /// unreachable.
    pub async fn delete_agent_template(
        &self,
        session_id: Option<&SessionId>,
        scope: crate::agent_tmpl::TemplateScope,
        name: &str,
    ) -> Result<()> {
        let root = self.agent_template_root(session_id, scope).await?;
        crate::agent_tmpl::delete(&root, name).await?;
        Ok(())
    }

    /// Get full session info merged with runtime phase
    pub async fn get_session(&self, sid: &SessionId) -> Result<crate::types::SessionResponse> {
        let info = self.session_store().await.get(sid).await?;
        let info = info.ok_or_else(|| crate::types::SessionError::NotFound {
            session_id: sid.0.to_string(),
        })?;
        Ok(self.session_response(info))
    }

    /// Rules in effect for one session — the same bounded reads the
    /// prompt assembly applies at spawn, so callers (the GUI rules view)
    /// show exactly what the next spawn would inject: the session's own
    /// rules file plus, when channel-routed, its chat's channel rules.
    /// Read-only and stateless: unknown sessions simply have no files.
    pub async fn get_session_rules(
        &self,
        sid: &SessionId,
    ) -> Result<crate::types::SessionRulesResponse> {
        // Channel routing supplies the chat id (thread rows denormalize
        // it), mirroring the spawn-time rules resolution in the
        // conductor — sub-agent guard included (a sub-agent is a tool,
        // not a chat voice: no mapping, no rules of either layer);
        // local/GUI sessions have no routing row.
        let routing = match &self.channel_manager {
            Some(hub) if !sid.starts_with(crate::types::SUB_PREFIX) => hub
                .store()
                .find_routing_by_session(sid)
                .await
                .ok()
                .flatten(),
            _ => None,
        };
        let chat_id = routing.map(|r| r.external_chat_id);
        let data_dir = self.data_dir().await;
        let channel_rules = match &chat_id {
            Some(chat_id) => crate::prompt::channel_rules_section(&data_dir, chat_id).await,
            None => None,
        };
        // Sub-agents get no session rules at spawn (a sub-agent is a
        // tool, not a chat voice) — mirror that here so the view never
        // shows rules the next spawn would not inject.
        let session_rules = if sid.starts_with(crate::types::SUB_PREFIX) {
            None
        } else {
            crate::prompt::session_rules_section(&data_dir, &sid.0).await
        };
        Ok(crate::types::SessionRulesResponse {
            chat_id,
            channel_rules,
            session_rules,
        })
    }

    fn session_response(
        &self,
        info: crate::storage::session::SessionInfo,
    ) -> crate::types::SessionResponse {
        let phase = agent_state_phase(
            self.conductor
                .get_state(&info.id)
                .unwrap_or(AgentState::Idle),
        );
        crate::types::SessionResponse {
            id: info.id,
            phase: phase.to_string(),
            title: info.title,
            parent_id: info.parent_id,
            project_id: info.project_id,
            working_dir: info.working_dir,
            message_count: info.message_count,
            created_at: info.created_at,
            updated_at: info.updated_at,
            auto_approve_level: info.auto_approve_level,
            model_key: info.model_key,
            origin: info.origin,
            template: info.template,
        }
    }

    /// Send a multi-modal message with content blocks
    #[tracing::instrument(skip(self, blocks), fields(session_id = %session_id.0))]
    pub async fn send_message(
        &self,
        session_id: &SessionId,
        blocks: Vec<crate::types::ContentBlock>,
    ) -> Result<()> {
        self.send_message_inner(session_id, blocks, true).await
    }

    /// Ephemeral side question (`/btw`): route a `Btw` input to the session's
    /// agent; the answer streams back as `btw` events carrying the returned
    /// `request_id`. Validation mirrors the CLI/GUI call sites (unknown
    /// sessions are rejected there, same as `send_message`).
    pub async fn btw(
        &self,
        session_id: &SessionId,
        question: String,
        request_id: Option<String>,
    ) -> Result<crate::types::BtwId> {
        let question = question.trim().to_string();
        if question.is_empty() {
            return Err(KernelError::config("btw question must not be empty"));
        }
        if let Some(ref id) = request_id {
            if id.chars().count() > 64 {
                return Err(KernelError::config(
                    "btw request_id too long (max 64 chars)",
                ));
            }
        }
        let request_id =
            request_id.map_or_else(crate::types::BtwId::new, crate::types::BtwId::from);
        self.input_bus
            .publish(
                session_id.clone(),
                AgentInput::Btw {
                    request_id: request_id.clone(),
                    question,
                },
            )
            .map_err(|e| KernelError::io(format!("InputBus full: {e}")))?;
        Ok(request_id)
    }

    pub(crate) async fn send_message_inner(
        &self,
        session_id: &SessionId,
        mut blocks: Vec<crate::types::ContentBlock>,
        update_title: bool,
    ) -> Result<()> {
        crate::utils::image::normalize_image_blocks(&mut blocks).await;
        let title_input = update_title
            .then(|| tasks::session_title::input_from_blocks(&blocks))
            .flatten();
        self.input_bus
            .publish(
                session_id.clone(),
                AgentInput::User {
                    content: blocks,
                    origin: None,
                },
            )
            .map_err(|e| KernelError::io(format!("InputBus full: {e}")))?;

        if let Some(query) = title_input {
            self.update_session_title_after_message(session_id.clone(), query);
        }
        Ok(())
    }

    fn update_session_title_after_message(&self, session_id: SessionId, query: String) {
        let session_store = self
            .agent_shared
            .session_store
            .clone()
            .expect("session_store not configured");
        let notification_bus = Arc::clone(&self.notification_bus);
        let should_generate =
            tasks::session_title::should_generate(self.cfg().update_session_title);

        if should_generate {
            self.spawn_session_title_generation(session_id, query);
            return;
        }

        tokio::spawn(async move {
            let Some(_guard) =
                crate::utils::g_lock::g_try_lock(session_title_lock_key(&session_id))
            else {
                return;
            };
            let result = async {
                let current_title = session_store
                    .get(&session_id)
                    .await?
                    .and_then(|session| session.title);
                if !tasks::session_title::needs_title(current_title.as_deref()) {
                    return Result::<()>::Ok(());
                }
                let fallback = normalize_session_title(&query);
                if fallback.is_empty() {
                    return Ok(());
                }
                session_store.update_title(&session_id, &fallback).await?;
                let _ = notification_bus.send(crate::notification::Notification::TitleUpdated {
                    session_id: session_id.clone(),
                    title: fallback,
                });
                Ok(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(
                    session_id = %session_id.0,
                    %error,
                    "failed to set fallback session title"
                );
            }
        });
    }

    /// Subscribe to events for a session (to be called by TUI / GUI / remote client).
    /// Filters out `InternalEvent` — those are for kernel-internal consumers only.
    pub fn subscribe_session_events(
        &self,
        session_id: &SessionId,
    ) -> crate::comms::EventBusSubscriber {
        self.agent_shared
            .event_bus
            .as_ref()
            .expect("event_bus must be configured")
            .subscribe_filtered(session_id.clone(), |envelope| {
                !matches!(envelope.event, crate::event::Event::Internal(_))
            })
    }

    /// Get the global event bus.
    pub fn event_bus(&self) -> Option<Arc<crate::comms::EventBus>> {
        self.agent_shared.event_bus.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_input_bus(&self) -> &Arc<InputBus> {
        &self.input_bus
    }

    /// Send a continue command to trigger the agent from Idle to Streaming
    #[tracing::instrument(skip(self), fields(session_id = %session_id.0))]
    pub fn send_continue(&self, session_id: &SessionId) {
        if let Err(e) = self
            .input_bus
            .publish(session_id.clone(), AgentInput::Continue)
        {
            tracing::warn!("Failed to publish continue input: {}", e);
        }
    }

    #[tracing::instrument(skip(self, content), fields(session_id = %session_id.0))]
    pub async fn send_steer(
        &self,
        session_id: &SessionId,
        content: Vec<crate::types::ContentBlock>,
    ) {
        let mut content = mark_user_steer(content);
        crate::utils::image::normalize_image_blocks(&mut content).await;
        if let Err(e) = self
            .input_bus
            .publish(session_id.clone(), AgentInput::user_steer(content))
        {
            tracing::warn!("Failed to publish steer input: {}", e);
        }
    }

    /// Pending mailbox contents (steer + queued user messages), FIFO —
    /// the management surface for frontends. Empty when no mailbox
    /// exists (nothing pending); transient control inputs are hidden.
    pub async fn mailbox_snapshot(&self, session_id: &SessionId) -> crate::comms::MailboxSnapshot {
        match self.conductor.mailbox(session_id) {
            Some(mb) => mb.snapshot().await,
            None => crate::comms::MailboxSnapshot::default(),
        }
    }

    /// Retract one pending mailbox item (best-effort: already consumed →
    /// false). Pending operations never touch session history.
    pub async fn remove_mailbox_item(&self, session_id: &SessionId, item_id: &str) -> bool {
        let Some(mb) = self.conductor.mailbox(session_id) else {
            return false;
        };
        let removed = mb.remove(&crate::types::MailboxItemId::from(item_id)).await;
        if removed.is_some() {
            self.conductor.emit_mailbox_changed(session_id, &mb).await;
        } else {
            tracing::debug!(session_id = %session_id.0, item_id, "mailbox retract: item not pending");
        }
        removed.is_some()
    }

    /// Promote a queued user message to a steer (atomic server-side move —
    /// the content never round-trips through the client). Returns false
    /// when the item is gone or not a queued user message.
    pub async fn steer_mailbox_item(&self, session_id: &SessionId, item_id: &str) -> bool {
        let Some(mb) = self.conductor.mailbox(session_id) else {
            return false;
        };
        let Some(entry) = mb.take(&crate::types::MailboxItemId::from(item_id)).await else {
            tracing::debug!(session_id = %session_id.0, item_id, "mailbox steer-promote: item not pending");
            return false;
        };
        let AgentInput::User { content, origin } = entry else {
            // 控制输入（Compact/Rewind 等）不能提升——按原位置退回，不能
            // 静默吞掉（Rewind 挂着 result_tx，吞了调用方永远等不到）。
            mb.push_front(entry).await;
            self.conductor.emit_mailbox_changed(session_id, &mb).await;
            return false;
        };
        // 任务信封不参与提升：提升会并入当前轮而非独立起轮，轮次账会对不上。
        // 按原位置退回，让调用方改写。
        if matches!(
            origin,
            Some(
                crate::types::InputOrigin::Task { .. }
                    | crate::types::InputOrigin::TaskNotice { .. }
            )
        ) {
            mb.push_front(AgentInput::User { content, origin }).await;
            self.conductor.emit_mailbox_changed(session_id, &mb).await;
            return false;
        }
        // 注意：提升为普通 steer 会丢弃 origin（不带任务来源）。一条
        // 被提升的 cron 消息不再产生自己的回执——job 的 last_error 滞留
        // 到下一次运行。可接受：steer 提升是人对排队消息的显式干预。
        mb.push(AgentInput::user_steer(mark_user_steer(content)))
            .await;
        self.conductor.emit_mailbox_changed(session_id, &mb).await;
        true
    }

    /// Clear pending items by scope without cancelling the agent (unlike
    /// `cancel`, which clears both queues AND stops the run). Returns
    /// the number removed.
    pub async fn clear_mailbox(
        &self,
        session_id: &SessionId,
        scope: crate::comms::MailboxScope,
    ) -> usize {
        let Some(mb) = self.conductor.mailbox(session_id) else {
            return 0;
        };
        let removed = mb.clear_scope(scope).await;
        if !removed.is_empty() {
            self.conductor.emit_mailbox_changed(session_id, &mb).await;
        }
        removed.len()
    }

    // ── Tasks（任务账本；唯一写入口是 `TaskService`）────────────────────
    //
    // 这些薄方法只是把服务层暴露给本进程客户端（`KernelApi::for Kernel`）
    // 与 RPC 分发，本身不含逻辑。

    /// 任务服务句柄（结算器 / 测试用）。
    pub fn tasks(&self) -> Arc<crate::tasks::TaskService> {
        Arc::clone(&self.tasks)
    }

    pub async fn task_create(&self, input: crate::tasks::NewTask) -> Result<crate::storage::Task> {
        self.tasks.create(input).await
    }

    pub async fn task_list(
        &self,
        filter: crate::storage::TaskFilter,
    ) -> Result<Vec<crate::tasks::TaskSummary>> {
        self.tasks.list(&filter).await
    }

    pub async fn task_show(&self, id: &crate::types::TaskId) -> Result<crate::tasks::TaskDetail> {
        self.tasks.show(id).await
    }

    /// 各状态的条数（面板的 tab 计数与标题）。
    pub async fn task_counts(&self) -> Result<crate::storage::TaskCounts> {
        self.tasks.counts().await
    }

    /// 写一句评论（路由见 `tasks::notify`）。
    pub async fn task_comment(
        &self,
        id: &crate::types::TaskId,
        input: crate::tasks::CommentInput,
    ) -> Result<crate::storage::Task> {
        self.tasks.comment(id, input).await
    }

    pub async fn task_status(
        &self,
        id: &crate::types::TaskId,
        change: crate::tasks::StatusChange,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        self.tasks.status(id, change, caller).await
    }

    /// 改标题 / 正文（不动状态、不投递）。
    pub async fn task_update(
        &self,
        id: &crate::types::TaskId,
        edit: crate::tasks::TaskEdit,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        self.tasks.update(id, edit, caller).await
    }

    pub async fn task_assign(
        &self,
        id: &crate::types::TaskId,
        target: crate::tasks::AssignTarget,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        self.tasks.assign(id, target, caller).await
    }

    /// 设置跟进/验收方（owner）：只改 `owner_session_id`，不投递。
    pub async fn task_set_owner(
        &self,
        id: &crate::types::TaskId,
        owner_session_id: Option<crate::types::SessionId>,
        caller: crate::tasks::Caller,
    ) -> Result<crate::storage::Task> {
        self.tasks.set_owner(id, owner_session_id, caller).await
    }

    /// Feed the session-title path with a user message's own text.
    /// Channel triggers merge context blocks (history, quoted message)
    /// ahead of the user's text before handing content to the agent,
    /// so the title input must come from the user message alone —
    /// extracting it from the merged content would title the session
    /// after someone else's chat history.
    pub(crate) fn note_title_input(&self, session_id: &SessionId, text: &str) {
        if let Some(query) = tasks::session_title::input_from_text(text) {
            self.update_session_title_after_message(session_id.clone(), query);
        }
    }

    #[tracing::instrument(skip(self), fields(session_id = %session_id.0))]
    pub fn cancel(&self, session_id: &SessionId) {
        if let Err(e) = self
            .input_bus
            .publish(session_id.clone(), AgentInput::Cancel)
        {
            tracing::warn!("Failed to publish cancel input: {}", e);
        }
    }

    /// Clear the session's agent context (messages, file state, todos, persisted history).
    #[tracing::instrument(skip(self), fields(session_id = %session_id.0))]
    pub fn clear_session(&self, session_id: &SessionId) -> Result<()> {
        self.input_bus
            .publish(session_id.clone(), AgentInput::Clear)
            .map_err(|e| {
                KernelError::Session(SessionError::Other {
                    message: format!("Failed to publish clear input: {e}"),
                })
            })
    }

    pub fn send_permission_response(
        &self,
        session_id: &SessionId,
        req_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<()> {
        self.input_bus
            .publish(
                session_id.clone(),
                AgentInput::PermissionResponse {
                    req_id: req_id.to_string(),
                    approved,
                    remember,
                },
            )
            .map_err(|error| {
                KernelError::Session(SessionError::Other {
                    message: format!("Failed to publish permission response: {error}"),
                })
            })?;
        self.publish_request_resolved(session_id, req_id);
        Ok(())
    }

    #[tracing::instrument(skip(self, response), fields(session_id = %session_id.0))]
    pub fn send_ask_user_response(
        &self,
        session_id: &SessionId,
        req_id: &str,
        response: AskUserResponse,
    ) -> Result<()> {
        self.input_bus
            .publish(
                session_id.clone(),
                AgentInput::AskUserResponse {
                    req_id: req_id.to_string(),
                    response,
                },
            )
            .map_err(|error| {
                KernelError::Session(SessionError::Other {
                    message: format!("Failed to publish ask_user response: {error}"),
                })
            })?;
        self.publish_request_resolved(session_id, req_id);
        Ok(())
    }

    fn publish_request_resolved(&self, session_id: &SessionId, req_id: &str) {
        let _ = self.notification_bus.send(Notification::AgentActivity {
            session_id: session_id.clone(),
            event_id: format!("response:{req_id}"),
            activity: AgentActivity::RequestResolved {
                req_id: req_id.to_string(),
            },
        });
    }

    #[tracing::instrument(skip(self), fields(session_id = %session_id.0))]
    pub async fn set_permission_level(&self, session_id: &SessionId, level: Level) -> Result<()> {
        // 级别属于会话树：对 sub_* 会话设置等同对树根（父会话）设置——
        // 子会话不持有自己的级别，共享树根的级别单元。
        let store = self.session_store().await;
        let mut target = session_id.clone();
        while target.0.starts_with(crate::types::SUB_PREFIX) {
            match store.get(&target).await?.and_then(|i| i.parent_id) {
                Some(parent) => target = parent,
                None => {
                    return Err(SessionError::NotFound {
                        session_id: target.0.to_string(),
                    }
                    .into());
                }
            }
        }
        if target != *session_id {
            tracing::info!("sub session level set redirected to tree root {}", target.0);
        }
        let rows = store
            .update_auto_approve_level(&target, level.as_str())
            .await?;
        if rows == 0 {
            tracing::warn!("set_permission_level: no rows updated — session may not exist in DB");
        } else {
            tracing::info!(
                "permission level persisted to DB as {:?} ({} row(s) affected)",
                level,
                rows,
            );
        }
        // Update in-memory permission state for the live agent (real-time)
        if self.conductor.set_permission_level(&target, level).await {
            tracing::info!(
                "permission level updated in-memory for live agent {}",
                target.0
            );
        }
        Ok(())
    }

    /// Request compaction for a session's message buffer
    #[tracing::instrument(skip(self), fields(session_id = %session_id.0))]
    pub fn compact_session(&self, session_id: &SessionId) -> Result<()> {
        self.input_bus
            .publish(session_id.clone(), AgentInput::Compact)
            .map_err(|e| KernelError::io(format!("InputBus full: {e}")))?;
        Ok(())
    }

    /// Rewind a session to a specific checkpoint
    #[tracing::instrument(skip(self, target), fields(session_id = %session_id.0))]
    pub async fn rewind_session(
        &self,
        session_id: &SessionId,
        message_id: crate::types::MessageId,
        target: crate::checkpoint::RewindTarget,
    ) -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        self.input_bus
            .publish(
                session_id.clone(),
                AgentInput::Rewind {
                    message_id,
                    target,
                    result_tx: tx,
                },
            )
            .map_err(|e| KernelError::io(format!("InputBus full: {e}")))?;
        match rx.recv().await {
            Some(Ok(())) => Ok(()),
            Some(Err(e)) => Err(KernelError::Checkpoint(e.to_string())),
            None => Err(KernelError::Checkpoint("Rewind channel closed".to_string())),
        }
    }

    /// Delete a session from storage
    pub async fn delete_session(&self, session_id: &SessionId) -> Result<()> {
        // 先停该会话的工作，再删行：删除的语义是"这个会话的一切都不
        // 要了"。顺序：墓碑 → Cancel（级联整棵 subagent 树）→ 有界等
        // 待 run 退出 → 杀后台 shell → 删行。墓碑先行：wind-down 期间
        // 到达的任何新输入都会被 conductor 丢弃，不会 ghost respawn
        // 给已删会话跑完整 turn。
        // cancel/kill 的失败不阻塞删除（只记日志）。
        self.conductor.tombstone_session(session_id);
        if let Err(e) = self
            .input_bus
            .publish(session_id.clone(), crate::agent::AgentInput::Cancel)
        {
            // publish 是 TrySend：Full/Closed 时 cancel 被丢——此时再删
            // 行就精准复现本函数要消灭的孤儿 run，必须 loudly。
            tracing::error!(
                session = %session_id.0,
                "delete_session: failed to deliver Cancel ({e}); \
                 the session's run may keep running after deletion"
            );
        }
        // 有界等待 run 真正离开 conductor 的 active 集合再删行：否则
        // 终态写入落在删除之后、且在跑工具还可能在 kill 清扫之后新
        // 注册后台任务（已删会话名下的受追踪孤儿）。
        {
            const WIND_DOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
            let deadline = tokio::time::Instant::now() + WIND_DOWN_TIMEOUT;
            loop {
                let still_running = self
                    .conductor
                    .running_sessions()
                    .iter()
                    .any(|s| s.session_id == *session_id);
                if !still_running || tokio::time::Instant::now() >= deadline {
                    if still_running {
                        tracing::warn!(
                            session = %session_id.0,
                            "delete_session: run did not exit within 5s; deleting anyway"
                        );
                    }
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        terminate_shell_tasks(self.list_background_shells(session_id)).await;
        // Cascade the channel routing rows with the session — a dangling
        // mapping would keep routing (and watch state) alive for a dead
        // session. (`get_or_create_session` also self-heals at the point
        // of use; this keeps the store clean in the first place.)
        if let Some(hub) = &self.channel_manager {
            hub.store()
                .delete_by_sessions(std::slice::from_ref(session_id))
                .await?;
        }
        self.session_store().await.delete(session_id).await
    }

    /// List messages for a session with a clean typed API (User / Assistant / Tool)
    pub async fn list_messages(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<crate::types::SessionMessage>> {
        let raw = self.message_store().await.get(&session_id.0).await?;
        Ok(crate::types::SessionMessage::from_storage(raw))
    }

    /// 分页读取展示窗口（首屏尾页或游标之前的一页更早消息）。
    pub async fn list_messages_window(
        &self,
        session_id: &SessionId,
        before: Option<&str>,
        limit: Option<usize>,
    ) -> Result<crate::client::PaginatedMessages> {
        self.wait_message_persist_drained(session_id, "list_messages_window")
            .await;
        let limit = limit
            .unwrap_or(crate::client::DEFAULT_MESSAGE_PAGE_LIMIT)
            .max(1);
        let (messages, next_cursor) = self
            .message_store()
            .await
            .get_window(&session_id.0, before.map(str::to_owned), limit)
            .await?;
        Ok(crate::client::PaginatedMessages {
            messages,
            next_cursor,
        })
    }

    async fn wait_message_persist_drained(&self, session_id: &SessionId, what: &'static str) {
        if let Some(pool) = self.agent_shared.persist_pool.as_ref() {
            // 沿 `spawn history read` 的读取路径惯例：上限 1s（非 30s），只等该会话积压写盘，没积压瞬时返回。
            persist_pool::wait_drained_within(
                pool,
                session_id,
                what,
                std::time::Duration::from_secs(1),
            )
            .await;
        }
    }

    /// Get checkpoints for a session.
    pub async fn get_checkpoints(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<crate::checkpoint::Checkpoint>> {
        self.checkpoint_store()
            .await
            .get_session_checkpoints(&session_id.0)
            .await
    }

    /// Get todo JSON for a session.
    pub async fn get_todos(&self, session_id: &SessionId) -> Result<Option<String>> {
        match &self.agent_shared.todo_storage {
            Some(store) => store.load(&session_id.0).await,
            None => Ok(None),
        }
    }

    /// Get aggregated usage summary for the last N days
    pub async fn get_usage_summary(&self, days: i64) -> Result<UsageSummary> {
        let now = Utc::now();
        let start = now - chrono::Duration::days(days);
        self.usage_store().await.summarize(start, now, None).await
    }

    /// Get daily usage for the last N days
    pub async fn get_daily_usage(&self, days: i64) -> Result<Vec<DailyUsage>> {
        let now = Utc::now();
        let start = now - chrono::Duration::days(days);
        self.usage_store()
            .await
            .daily_summary(start, now, None)
            .await
    }

    /// Get usage aggregated by model for the last N days
    pub async fn get_model_usage(&self, days: i64) -> Result<Vec<ModelUsage>> {
        let start = Utc::now() - chrono::Duration::days(days);
        self.get_model_usage_since(start).await
    }

    /// Get usage aggregated by model since `start` (UTC)
    pub async fn get_model_usage_since(&self, start: DateTime<Utc>) -> Result<Vec<ModelUsage>> {
        self.usage_store()
            .await
            .by_model_summary(start, Utc::now(), None)
            .await
    }

    /// List raw usage records in reverse chronological order.
    pub async fn get_usage_records(
        &self,
        before_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<UsageRecord>> {
        self.usage_store()
            .await
            .list_records(before_id, limit)
            .await
    }

    // ── Cron Job API ──────────────────────────────────────────────────────
    //
    // All cron operations go through the Kernel so that clients (GUI, TUI,
    // CLI) can use the same `KernelApi` regardless of whether they are
    // talking to an in-process kernel or a remote daemon.  Never let the client
    // layer hold a `CronStore` directly — that would break remote mode.
    //
    // DESIGN PRINCIPLE: Every mutating cron operation (create / update / delete)
    // automatically notifies the scheduler to reload, so callers never need to
    // remember to do it manually.  This keeps both local (GUI in-process) and
    // remote (KernelServer) paths consistent.

    /// Notify the running scheduler (if any) that cron jobs changed.
    fn notify_cron_scheduler(&self) {
        let slot = self
            .cron_scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref scheduler) = *slot {
            scheduler.reload();
        }
    }

    /// Create a new cron job.  Validates the schedule expression, computes the
    /// first `next_run_at`, persists, and notifies the scheduler.
    pub async fn create_cron_job(
        &self,
        input: crate::cron::CreateCronJobInput,
    ) -> Result<crate::cron::CronJobId> {
        let store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;

        // The RPC path has no caller session to follow, so a per-run
        // session template uses defaults.
        let outcome =
            crate::cron::create_cron_job(store, None, input, self.cfg().auto_approve).await?;
        // 撞名返回既有 job 时没有任何变化，无需唤醒 scheduler。
        if outcome.created {
            self.notify_cron_scheduler();
        }
        Ok(outcome.job.id)
    }

    /// List cron jobs with optional status filter.
    pub async fn list_cron_jobs(
        &self,
        status: Option<crate::cron::CronJobStatus>,
        limit: usize,
    ) -> Result<Vec<crate::cron::CronJob>> {
        let store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;
        store.list(status, limit, 0).await.map_err(|e| {
            crate::types::KernelError::storage(format!("Failed to list cron jobs: {e}"))
        })
    }

    /// Get a single cron job by ID.
    pub async fn get_cron_job(
        &self,
        id: &crate::cron::CronJobId,
    ) -> Result<Option<crate::cron::CronJob>> {
        let store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;
        store
            .get(id)
            .await
            .map_err(|e| crate::types::KernelError::storage(format!("Failed to get cron job: {e}")))
    }

    /// Update a cron job.  Validates the schedule if changed, recalculates
    /// `next_run_at`, persists.  Returns `true` if the job existed.
    pub async fn update_cron_job(
        &self,
        id: &crate::cron::CronJobId,
        mut input: crate::cron::UpdateCronJobInput,
    ) -> Result<bool> {
        let store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;

        // Normalize a replacement `SendMessage` action: bound jobs drop the
        // per-run template; unbound jobs make sure they carry one。调用方
        // 自带的模板保留其 working_dir/project，但权限等级一律按当前
        // config 重算（下限 caution），不信任调用方给的等级。
        if let Some(action) = input.action.take() {
            use crate::cron::CronAction;
            let floor_level = || {
                self.agent_shared
                    .auto_approve_level()
                    .max(crate::permission::Level::Caution)
                    .as_str()
                    .to_string()
            };
            let action = match action {
                CronAction::SendMessage {
                    session_id: Some(sid),
                    content,
                    ..
                } => CronAction::SendMessage {
                    session_id: Some(sid),
                    content,
                    session_template: None,
                },
                CronAction::SendMessage {
                    session_id: None,
                    content,
                    session_template,
                } => {
                    let mut tpl = session_template.unwrap_or_else(|| {
                        crate::cron::capture_session_template(None, self.cfg().auto_approve)
                    });
                    tpl.auto_approve_level = Some(floor_level());
                    CronAction::SendMessage {
                        session_id: None,
                        content,
                        session_template: Some(tpl),
                    }
                }
                other => other,
            };
            input.action = Some(action);
        }

        let updated = store.update(id, &input).await.map_err(|e| {
            crate::types::KernelError::storage(format!("Failed to update cron job: {e}"))
        })?;
        if !updated {
            return Ok(false);
        }
        self.notify_cron_scheduler();
        Ok(true)
    }

    /// Delete a cron job.  Returns `true` if the job existed.
    pub async fn delete_cron_job(&self, id: &crate::cron::CronJobId) -> Result<bool> {
        let store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;
        let deleted = store.delete(id).await.map_err(|e| {
            crate::types::KernelError::storage(format!("Failed to delete cron job: {e}"))
        })?;
        if deleted {
            self.notify_cron_scheduler();
        }
        Ok(deleted)
    }

    /// Trigger a cron job manually (execute immediately). Manual triggers
    /// are not recorded: they don't consume `run_count`/`max_runs` and
    /// don't touch `last_run_at` from this path — but a `SendMessage`
    /// trigger's message carries the job identity (`InputOrigin`), so the
    /// turn's failure or completion does surface through `last_error`
    /// (that's the whole point of the receipt watcher: manual runs are as
    /// visible as scheduled ones).
    pub async fn trigger_cron_job(&self, id: &crate::cron::CronJobId) -> Result<()> {
        let store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;

        let job = store
            .get(id)
            .await
            .map_err(|e| {
                crate::types::KernelError::storage(format!("Failed to get cron job: {e}"))
            })?
            .ok_or_else(|| crate::types::KernelError::storage("Cron job not found"))?;

        let result = match tokio::time::timeout(
            std::time::Duration::from_secs(crate::cron::worker::EXECUTION_TIMEOUT_SECS),
            crate::cron::CronExecutor::execute_cron_action(self, &job),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(crate::cron::CronError::Timeout(
                crate::cron::worker::EXECUTION_TIMEOUT_SECS,
            )),
        };

        // 手动触发只跑一遍：SelfComplete（exit 42）约定只由调度路径兑现，
        // 这里丢弃 outcome、只透传成败。
        result
            .map(|_| ())
            .map_err(|e| crate::types::KernelError::storage(e.to_string()))
    }

    // ── Extension packages（安装/卸载/清单；设计 docs/design/ext-packages.md）──

    /// 安装扩展包：解析来源（GitHub URL / 本地目录）→ 取货（git clone
    /// 到临时目录）→ 校验 manifest → 复制进 extensions/<名>（包外的
    /// 注册表 ext.lock：来源/版本/hash/资源清单）→ 挂载
    /// hooks/bin → 收养 cron。统一 copy；重装 = 重新取货 + 原位替换
    /// （更新语义）。幂等可重放。
    pub async fn extension_install(
        &self,
        source: String,
    ) -> Result<crate::extension::InstallReport> {
        let cron_store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;
        let data_dir = self.data_dir().await;
        // 变更前失败（来源解析/取货/manifest 解析）直接透传类型化错误：
        // 此时没碰任何槽位，"partial install" 提示只适用于变更后的失败。
        let src = crate::extension::parse_source(&source)?;
        let (_tmp, root, rev) = crate::extension::fetch_source(&src).await?;
        // 只 parse 一次 ext.toml：name/已装查询/物化共用同一 manifest（TOCTOU）；mcp.toml 仅此处装前预校验。
        let manifest = crate::extension::parse_manifest_for_install(&root)?;
        // 可否原位刷新由 install 持锁后从注册表判定（锁外预读是
        // 陈旧快照，不可取）；读不到 = 槽位空或 foreign（用户手放）。
        let result = crate::extension::install(
            &data_dir,
            &root,
            cron_store,
            self.cfg().auto_approve,
            &manifest,
            &crate::extension::Provenance {
                source: source.clone(),
                rev: rev.clone(),
            },
        )
        .await;
        let report = match result {
            Ok(report) => report,
            Err(e) => {
                // 复制/挂载/cron 收养可能已部分完成（install 内部已落
                // 部分 lock）：让 scheduler 立即回查 store，并给用户可
                // 行动的提示（重跑 install 收敛）。
                self.notify_cron_scheduler();
                return Err(crate::types::KernelError::Extension(format!(
                    "{e} (partial install possible: re-run `yomi extension install` to converge)"
                )));
            }
        };
        if report
            .cron
            .iter()
            .any(|c| !matches!(c.status, crate::extension::CronAdoptStatus::Untouched))
        {
            self.notify_cron_scheduler();
        }
        #[cfg(feature = "mcp")]
        let report = crate::extension::InstallReport {
            mcp_reload_warning: self.reload_mcp_after_extension_change().await,
            ..report
        };
        Ok(report)
    }

    /// 已安装扩展清单：extensions/ 目录本身就是注册表（每个已装目录
    /// 配注册表 ext.lock）。health：foreign = 目录在手但注册表
    /// 无条目（用户手放，或 ext.toml 损坏）；modified = 内容与
    /// 安装时不一致（本地改动）；ok = 一致。
    pub async fn extension_list(&self) -> Result<Vec<crate::extension::ExtensionInfo>> {
        use crate::extension::{ExtensionHealth, ExtensionInfo};
        let data_dir = self.data_dir().await;
        let mut out = Vec::new();
        for installed in crate::extension::list_installed(&data_dir).await {
            let health = match &installed.meta {
                None => ExtensionHealth::Foreign,
                Some(meta) => match crate::extension::package_hash(&installed.dir) {
                    Ok(h) if h == meta.content_hash => ExtensionHealth::Ok,
                    Ok(_) => ExtensionHealth::Modified,
                    // 区分"读不了"与"内容超限"：用户往包里丢了个大文件，
                    // 该看到 oversized 而不是像权限/损坏一样的 unreadable。
                    Err(crate::extension::ExtError::Oversized(_)) => ExtensionHealth::Oversized,
                    Err(_) => ExtensionHealth::Unreadable,
                },
            };
            let (source, rev, content_hash, installed_at, resources) = match &installed.meta {
                Some(meta) => (
                    Some(meta.source.clone()),
                    meta.rev.clone(),
                    Some(meta.content_hash.clone()),
                    Some(meta.installed_at),
                    Some(meta.resources.clone()),
                ),
                None => (None, None, None, None, None),
            };
            out.push(ExtensionInfo {
                name: installed.manifest.ext.name,
                version: installed.manifest.ext.version,
                description: installed.manifest.ext.description,
                dir: installed.dir.to_string_lossy().into_owned(),
                health,
                source,
                rev,
                content_hash,
                installed_at,
                resources,
            });
        }
        Ok(out)
    }

    /// 卸载：cron 前缀清扫 → 摘挂载（指向判定）→ 删 extensions/<名>。
    /// 已装清单缺失退化为扫包目录 + 前缀（正确性不依赖清单）。
    pub async fn extension_remove(&self, name: String) -> Result<crate::extension::RemoveReport> {
        let cron_store = self
            .cron_store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::storage("Cron store not configured"))?;
        let data_dir = self.data_dir().await;
        // 已装清单（注册表 ext.lock）驱动回滚；读不到 = 未安装，
        // extension::remove 产出全空报告，CLI 报 "not installed"。
        let installed = crate::extension::read_installed(
            &data_dir,
            &data_dir.join(crate::extension::DIR_NAME).join(&name),
        )
        .ok();
        let result =
            crate::extension::remove(&data_dir, &name, cron_store, installed.as_ref()).await;
        let report = match result {
            Ok(report) => report,
            Err(e) => {
                // cron 可能已部分清扫：让 scheduler 立即回查 store。
                self.notify_cron_scheduler();
                // 错误自身已可行动（invalid/conflict/io/cron 分类），
                // 透明透传类型化映射——不再套误导性的 "Storage error" 前缀。
                return Err(e.into());
            }
        };
        if !report.cron_removed.is_empty() {
            self.notify_cron_scheduler();
        }
        #[cfg(feature = "mcp")]
        let report = crate::extension::RemoveReport {
            mcp_reload_warning: self.reload_mcp_after_extension_change().await,
            ..report
        };
        Ok(report)
    }

    /// install/remove 落盘后的 MCP 热更：等锁预算长于手动 `mcp reload`，超时未完成时
    /// 返回告警放进 RPC 报告（包变更已落盘，返回 Err 会让调用方误以为安装/卸载失败）。
    #[cfg(feature = "mcp")]
    async fn reload_mcp_after_extension_change(&self) -> Option<String> {
        match self.mcp_manager.reload_after_extension_change().await {
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(error = %e, "MCP reload after extension change failed");
                Some(format!(
                    "MCP hot reload did not complete ({e}); run `yomi mcp reload` to apply MCP changes"
                ))
            }
        }
    }

    /// 调试/验收：预览某工作目录（缺省 daemon 默认 workspace）下新
    /// 会话将获得的完整 system prompt，与 spawn 同一装配路径
    /// （`yomi rpc preview_system_prompt [--dir <dir>]`）。
    pub async fn preview_system_prompt(
        &self,
        working_dir: Option<String>,
        session_id: Option<String>,
        chat_id: Option<String>,
    ) -> Result<String> {
        // 与 create_session 同款 canonicalize（create 时定型存储，预览
        // 必须走同一解析，否则 /var→/private/var 之类会让预览与真实
        // spawn 的 skills 路径段分叉）。
        let working_dir = match working_dir.map(std::path::PathBuf::from) {
            Some(p) => Some(tokio::fs::canonicalize(&p).await.unwrap_or(p)),
            None => None,
        };
        self.conductor
            .preview_system_prompt(working_dir, session_id.as_deref(), chat_id.as_deref())
            .await
    }
}

#[async_trait::async_trait]
impl crate::cron::CronExecutor for Kernel {
    async fn execute_cron_action(
        &self,
        job: &crate::cron::CronJob,
    ) -> std::result::Result<crate::cron::CronActionOutcome, crate::cron::CronError> {
        self.cron_runner.run(job).await.map(|run| run.outcome)
    }
}

fn mark_user_steer(
    mut content: Vec<crate::types::ContentBlock>,
) -> Vec<crate::types::ContentBlock> {
    const PREFIX: &str = "[From User] ";

    if let Some(crate::types::ContentBlock::Text { text }) = content.first_mut() {
        text.insert_str(0, PREFIX);
    } else {
        content.insert(
            0,
            crate::types::ContentBlock::Text {
                text: PREFIX.to_string(),
            },
        );
    }

    content
}

fn agent_state_phase(state: AgentState) -> &'static str {
    match state {
        AgentState::Streaming => "streaming",
        AgentState::ExecutingTool => "executing_tool",
        AgentState::Compacting => "compacting",
        AgentState::WindingDown => "winding_down",
        AgentState::Idle => "idle",
    }
}

/// 按会话直写后台 shell 停机说明（`interrupted` 元数据：续聊可见、不起新轮、不唤醒模型），
/// 持久化池排空后调用；直写失败只告警，不拖住停机。
async fn persist_stopped_shell_notes(
    store: &dyn crate::storage::MessageStore,
    snapshot_tasks: Vec<crate::agent::BackgroundShellTask>,
    live_tasks: Vec<crate::agent::BackgroundShellTask>,
) {
    let mut by_id: std::collections::BTreeMap<String, crate::agent::BackgroundShellTask> =
        std::collections::BTreeMap::new();
    for task in snapshot_tasks.into_iter().chain(live_tasks) {
        by_id.entry(task.task_id.clone()).or_insert(task);
    }
    if by_id.is_empty() {
        return;
    }
    let mut by_session: std::collections::BTreeMap<String, Vec<crate::agent::BackgroundShellTask>> =
        std::collections::BTreeMap::new();
    for task in by_id.into_values() {
        by_session
            .entry(task.session_id.0.to_string())
            .or_default()
            .push(task);
    }

    let write_all = async {
        for (sid, session_tasks) in by_session {
            let mut msg = crate::types::Message::user(format_stopped_shell_note(&session_tasks));
            msg.metadata = Some(std::collections::HashMap::from([(
                crate::types::INTERRUPTED_META_KEY.to_string(),
                "true".to_string(),
            )]));
            if let Err(e) = store.append(&sid, &[msg]).await {
                tracing::warn!(session = %sid, "failed to persist shutdown shell note: {e}");
            }
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(10), write_all)
        .await
        .is_err()
    {
        tracing::warn!("timed out persisting shutdown background shell notes");
    }
}

fn format_stopped_shell_note(tasks: &[crate::agent::BackgroundShellTask]) -> String {
    let mut sorted: Vec<_> = tasks.iter().collect();
    sorted.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    let lines: Vec<String> = sorted
        .iter()
        .map(|t| {
            let cmd = t.command.split_whitespace().collect::<Vec<_>>().join(" ");
            let cmd = crate::utils::strs::truncate_with_suffix(&cmd, 80, "...");
            let mut line = format!("task {} (pid {}, cmd \"{}\")", t.task_id, t.pid, cmd);
            if std::path::Path::new(&t.output_path).exists() {
                use std::fmt::Write as _;
                let _ = write!(line, " log={}", t.output_path);
            }
            line
        })
        .collect();
    format!(
        "[interrupted: daemon shutdown ({} background shell(s))]\n{}",
        tasks.len(),
        lines.join("\n")
    )
}

/// 并发按进程组收掉一批后台 shell，避免串行走满 3s 宽限拖慢停机；
/// 终止前已退出的进程组只记 debug。
async fn terminate_shell_tasks(tasks: Vec<crate::agent::BackgroundShellTask>) {
    let mut handles = Vec::with_capacity(tasks.len());
    for task in tasks {
        handles.push(tokio::spawn(async move {
            if let Err(error) = crate::utils::process::terminate_tree_by_pid(task.pid).await {
                tracing::debug!(
                    pid = task.pid,
                    task = %task.task_id,
                    error = %error,
                    "background shell already gone"
                );
            }
        }));
    }
    for handle in handles {
        let _ = handle.await;
    }
}

fn session_title_lock_key(session_id: &SessionId) -> String {
    format!("session-title:{}", session_id.0)
}

/// Normalize session title: collapse whitespace, trim, truncate to 20 chars.
fn normalize_session_title(title: &str) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::utils::strs::truncate_by_chars(&title, 20, "")
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
