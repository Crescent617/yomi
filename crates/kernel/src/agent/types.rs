use super::BgTaskTracker;
use crate::compactor::Compactor;
use crate::provider::{ModelConfig, ProviderError};
use crate::skill::Skill;
use crate::types::Message;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use thiserror::Error;
/// Agent configuration
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
// Independent feature switches; a bool per capability is the intended shape.
#[allow(clippy::struct_excessive_bools)]
pub struct AgentConfig {
    /// Agent identity name. Exposed as `{{name}}` when the system prompt
    /// template is rendered at session spawn.
    pub name: String,
    /// Default model name for new sessions (points to a model in Config.models)
    pub default_model: String,
    /// Maximum number of iterations per agent run
    pub max_iterations: usize,
    /// 工具调用循环哨兵：同一调用（参数与结果均相同）连续重复该次数
    /// 后注入警告，给模型一次自纠机会（默认 2；0 = 不警告；1 按 2 处理）。
    pub tool_loop_warn_threshold: usize,
    /// 循环哨兵熔断：同一调用连续重复达到该次数即结束 turn
    /// （默认 3；0 = 关闭哨兵；1 按 2 处理）。
    pub tool_loop_break_threshold: usize,
    /// Allow the agent to spawn sub-agents
    pub enable_subagent: bool,
    /// Custom system prompt template; rendered at session spawn with Jinja2
    /// (`{{name}}`, `{{builtin_sp}}`, `{% if is_watch_mode %}`…).
    /// The built-in default prompt is used when unset.
    pub system_prompt: String,
    /// Tool blocklist (regex patterns) for disabling tools
    pub tool_blocklist: Vec<String>,
    /// Tool names or glob patterns deferred until `tool_search` loads them
    pub defer_tools: Vec<String>,
    /// Compactor configuration for context management
    pub compactor: Compactor,
    /// Maximum tool output length in bytes (default `30_000`)
    pub max_tool_output_length: usize,
    /// `grep` 目录搜索最多读取的候选文件数（默认 50,000，0 = 不限；超限返回已搜部分并提示未搜完）
    pub grep_max_files: usize,
    /// `grep` 目录搜索最多读取的候选文件总字节数（默认 512 MiB；0 = 不限；显式单文件不受限）
    pub grep_max_bytes: u64,
    /// Enable the cron tool for agents. Plumbed from `[features] cron_tool`
    /// in `build_agent_config`; not settable via the `[agent]` section.
    #[serde(skip)]
    pub enable_cron_tool: bool,
    /// Teach agents the attachments syntax. Plumbed from `[features]
    /// attachments` in `build_agent_config` (default: on); not settable via
    /// the `[agent]` section.
    #[serde(skip)]
    pub enable_attachments: bool,
}

/// Configuration for spawning a new agent
#[derive(Clone)]
pub struct AgentSpawnArgs {
    pub base_prompt: String,
    pub skills: Vec<Arc<Skill>>,
    pub history: Vec<Arc<Message>>,
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub max_iterations: usize,
    /// 循环哨兵阈值（随 spawn 装配；`AgentConfig::tool_loop_guard`）
    pub tool_loop_guard: super::LoopGuard,
    pub working_dir: std::path::PathBuf,
    /// Optional cancel token to share with parent (for cascading cancellation)
    pub cancel_token: Option<super::CancelToken>,
    /// Tool registration flags, resolved by the caller (conductor), which owns
    /// session-level policy such as sub-agent recursion prevention.
    pub tool_flags: crate::tools::ToolFlags,
    /// Optional file state store (for restoring from previous session)
    pub tool_blocklist: Vec<String>,
    /// Maximum tool output length in bytes
    pub max_tool_output_length: usize,
    /// Mailbox for receiving input messages. Created by Conductor or subagent caller.
    pub mailbox: Arc<crate::comms::Mailbox>,
    pub input_bus: Option<Arc<crate::comms::InputBus>>,
    /// wire 外部扩展工具的代理（spawn 时快照；agent 生命周期内不刷新，
    /// 新注册的工具在下一次 agent respawn 时生效）。
    pub ext_tools: Vec<Arc<dyn crate::tools::Tool>>,
    pub defer_tools: Vec<String>,
    /// 所属项目的自定义指令（`projects.instruction`），由 `SystemPromptBuilder` 注入。
    pub project_instruction: Option<String>,
}

// ext_tools 是 dyn Tool 无法 Debug，手工实现有意省略，故压制本 lint。
#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for AgentSpawnArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSpawnArgs")
            .field("base_prompt", &self.base_prompt)
            .field("skills", &self.skills)
            .field("history", &self.history)
            .field("session_id", &self.session_id)
            .field("parent_session_id", &self.parent_session_id)
            .field("max_iterations", &self.max_iterations)
            .field("tool_loop_guard", &self.tool_loop_guard)
            .field("working_dir", &self.working_dir)
            .field("cancel_token", &self.cancel_token.is_some())
            .field("tool_flags", &self.tool_flags)
            .field("tool_blocklist", &self.tool_blocklist)
            .field("defer_tools", &self.defer_tools)
            .field("max_tool_output_length", &self.max_tool_output_length)
            .field("mailbox", &self.mailbox)
            .field("input_bus", &self.input_bus.is_some())
            .finish()
    }
}

impl AgentSpawnArgs {
    /// Create a new config with the given base prompt, session, mailbox and working directory
    pub fn new(
        base_prompt: impl Into<String>,
        session_id: impl Into<String>,
        mailbox: impl Into<Arc<crate::comms::Mailbox>>,
        working_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self {
            base_prompt: base_prompt.into(),
            skills: Vec::new(),
            history: Vec::<Arc<Message>>::new(),
            session_id: session_id.into(),
            parent_session_id: None,
            max_iterations: 100,
            tool_loop_guard: super::LoopGuard::default(),
            working_dir: working_dir.into(),
            cancel_token: None,
            tool_flags: crate::tools::ToolFlags::new(true),
            tool_blocklist: Vec::new(),
            defer_tools: Vec::new(),
            max_tool_output_length: crate::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
            input_bus: None,
            mailbox: mailbox.into(),
            ext_tools: Vec::new(),
            project_instruction: None,
        }
    }

    /// Set the owning project's custom instruction
    #[must_use]
    pub fn with_project_instruction(mut self, instruction: Option<String>) -> Self {
        self.project_instruction = instruction;
        self
    }

    /// Set wire extension tool proxies
    #[must_use]
    pub fn with_ext_tools(mut self, tools: Vec<Arc<dyn crate::tools::Tool>>) -> Self {
        self.ext_tools = tools;
        self
    }

    #[must_use]
    pub fn with_defer_tools(mut self, patterns: Vec<String>) -> Self {
        self.defer_tools = patterns;
        self
    }

    /// Set skills to include
    #[must_use]
    pub fn with_skills(mut self, skills: Vec<Arc<Skill>>) -> Self {
        self.skills = skills;
        self
    }

    /// Set history messages
    #[must_use]
    pub fn with_history(mut self, history: Vec<Message>) -> Self {
        self.history = history.into_iter().map(Arc::new).collect();
        self
    }

    /// Set history messages from Arc (internal use)
    #[must_use]
    pub fn with_arc_history(mut self, history: Vec<Arc<Message>>) -> Self {
        self.history = history;
        self
    }

    /// Set parent session ID for task sharing
    #[must_use]
    pub fn with_parent_session(mut self, parent_session_id: impl Into<String>) -> Self {
        self.parent_session_id = Some(parent_session_id.into());
        self
    }

    /// Set max iterations
    #[must_use]
    pub const fn with_max_iterations(mut self, max: usize) -> Self {
        self.max_iterations = max;
        self
    }

    /// Set the tool-call loop guard thresholds
    #[must_use]
    pub const fn with_tool_loop_guard(mut self, guard: super::LoopGuard) -> Self {
        self.tool_loop_guard = guard;
        self
    }

    /// Set tool registration flags
    #[must_use]
    pub const fn with_tool_flags(mut self, flags: crate::tools::ToolFlags) -> Self {
        self.tool_flags = flags;
        self
    }

    #[must_use]
    pub fn with_cancel_token(mut self, token: super::CancelToken) -> Self {
        self.cancel_token = Some(token);
        self
    }

    /// Set tool blocklist (regex patterns)
    #[must_use]
    pub fn with_tool_blocklist(mut self, blocklist: Vec<String>) -> Self {
        self.tool_blocklist = blocklist;
        self
    }

    /// Set the input bus for publishing messages (needed by subagent tool)
    #[must_use]
    pub fn with_input_bus(mut self, input_bus: Arc<crate::comms::InputBus>) -> Self {
        self.input_bus = Some(input_bus);
        self
    }

    /// Set max tool output length
    #[must_use]
    pub const fn with_max_tool_output_length(mut self, max: usize) -> Self {
        self.max_tool_output_length = max;
        self
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: "Yomi".to_string(),
            default_model: "default".to_string(),
            max_iterations: 100,
            tool_loop_warn_threshold: 2,
            tool_loop_break_threshold: 3,
            enable_subagent: true,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            tool_blocklist: Vec::new(),
            // cron 默认 deferred：交互低频 + schema 体积最大（常驻数千
            // token），model 需要时经 tool_search 发现（激活后下轮声明），
            // 脚本编排经 `yomi tool call cron` 不受声明态影响。显式配置
            // defer_tools 会整体覆盖此默认（把自己的列表写上 cron）。
            defer_tools: vec!["cron".to_string()],
            compactor: Compactor::default(),
            max_tool_output_length: crate::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
            grep_max_files: crate::tools::grep::DEFAULT_GREP_MAX_FILES,
            grep_max_bytes: crate::tools::grep::DEFAULT_GREP_MAX_BYTES,
            enable_cron_tool: false,
            enable_attachments: true,
        }
    }
}

/// Default system prompt template for the agent (`agent/prompts/sp.md`).
pub(crate) const DEFAULT_SYSTEM_PROMPT: &str = include_str!("prompts/sp.md");

impl AgentConfig {
    /// 装配运行时的循环哨兵阈值。
    #[must_use]
    pub const fn tool_loop_guard(&self) -> super::LoopGuard {
        super::LoopGuard {
            warn_at: self.tool_loop_warn_threshold,
            break_at: self.tool_loop_break_threshold,
        }
    }
}

/// Sub-agent execution mode
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubAgentMode {
    Async,
    Sync,
}

impl std::fmt::Display for SubAgentMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Async => write!(f, "async"),
            Self::Sync => write!(f, "sync"),
        }
    }
}

/// Agent state machine
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Idle,
    Streaming,
    ExecutingTool,
    Compacting,
    /// turn 收尾中（checkpoint + `turn_end` hook 链，`Stopped` 尚未发
    /// 射）：2026-09-21 评审根治——转 Idle 到 Stopped 之间的窗口最长
    /// 30s×N 条 hook，若对外只报 Idle，daemon 关停（`running_sessions`
    /// 按 state 过滤）、渠道投递池判死探针（`is_running`）、headless
    /// CLI 的 `kernel.stop()` 全都看不见这段收尾，hook 链被进程退出/
    /// 误判截断。非 Idle 即 running 的所有消费者自动覆盖本态。
    WindingDown,
}

/// 当前持有轮次的实时镜像（供 `Conductor` 判断任务是否在跑）。
/// 出队即同步认领、`Stopped` 发射时同步清空，不经事件循环。
#[derive(Debug, Clone)]
pub struct ActiveTurn {
    pub origin: crate::types::InputOrigin,
    pub claimed_at: chrono::DateTime<chrono::Utc>,
}

impl AgentState {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Streaming => "streaming",
            Self::ExecutingTool => "executing_tool",
            Self::Compacting => "compacting",
            Self::WindingDown => "winding_down",
        }
    }
}

/// Agent execution context for state management
#[derive(Debug, Clone)]
pub struct AgentExecutionContext {
    inner: Arc<AgentExecutionContextInner>,
}

struct AgentExecutionContextInner {
    state_tx: tokio::sync::watch::Sender<AgentState>,
    iteration_count: AtomicUsize,
    on_state_change: Option<Box<dyn Fn(AgentState) + Send + Sync>>,
}

impl std::fmt::Debug for AgentExecutionContextInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentExecutionContextInner")
            .field("state_tx", &self.state_tx)
            .field("iteration_count", &self.iteration_count)
            .field("on_state_change", &self.on_state_change.is_some())
            .finish()
    }
}

impl AgentExecutionContext {
    pub fn new(
        initial_state: AgentState,
        on_state_change: Option<Box<dyn Fn(AgentState) + Send + Sync>>,
    ) -> Self {
        let (state_tx, _) = tokio::sync::watch::channel(initial_state);
        Self {
            inner: Arc::new(AgentExecutionContextInner {
                state_tx,
                iteration_count: AtomicUsize::new(0),
                on_state_change,
            }),
        }
    }

    pub fn transition_to(&self, new_state: AgentState) -> bool {
        let current = *self.inner.state_tx.borrow();
        if current == new_state {
            return true;
        }
        self.inner.state_tx.send_replace(new_state);
        if let Some(ref hook) = self.inner.on_state_change {
            hook(new_state);
        }
        true
    }

    pub fn current_state(&self) -> AgentState {
        *self.inner.state_tx.borrow()
    }

    /// 订阅实时状态（watch 通道，写入即同步——不走事件循环）：
    /// conductor 的活跃镜像直接持这份接收端，/stop 臂与 daemon 关停
    /// 读到的永远是活状态（2026-09-21 R2 评审根治：经事件循环同步
    /// 的镜像在条目移除后冻结，延等判定形同虚设）。
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<AgentState> {
        self.inner.state_tx.subscribe()
    }

    pub fn increment_iteration(&self) {
        self.inner.iteration_count.fetch_add(1, Ordering::SeqCst);
    }

    pub fn reset_iteration(&self) {
        self.inner.iteration_count.store(0, Ordering::SeqCst);
    }

    pub fn iteration_count(&self) -> usize {
        self.inner.iteration_count.load(Ordering::SeqCst)
    }
}

/// Shared resources across agents
#[derive(Clone)]
pub struct AgentShared {
    /// Todo storage for todo list persistence
    pub todo_storage: Option<Arc<dyn crate::storage::TodoStore>>,
    /// Context compactor for managing long conversations
    pub compactor: Option<crate::compactor::Compactor>,
    /// Session store for session operations
    pub session_store: Option<Arc<dyn crate::storage::SessionStore>>,
    /// Message store for message persistence
    pub message_store: Option<Arc<dyn crate::storage::MessageStore>>,
    /// Usage store for token tracking
    pub usage_store: Option<Arc<dyn crate::storage::UsageStore>>,
    /// Shared permission state for all agents in a session
    pub permission_state: Option<crate::permission::PermissionState>,
    /// Skill 目录（低→高优先级）：spawn 装配的输入，供按名查找技能
    pub skill_folders: Vec<std::path::PathBuf>,
    /// Skill 热加载协调器：每次 spawn 按目录现场扫描，同目录并发扫描单飞合并
    pub skill_loader: crate::skill::SkillLoader,
    /// Checkpoint store for file history tracking
    pub checkpoint_store: Option<Arc<dyn crate::checkpoint::CheckpointStore>>,
    /// Data directory for file backup storage
    pub data_dir: std::path::PathBuf,
    /// Channel manager for external platform integrations (Telegram, Feishu, etc.)
    pub channel_hub: Option<Arc<crate::channels::hub::ChannelHub>>,
    /// Global event bus for all agents and sessions
    pub event_bus: Option<Arc<crate::comms::EventBus>>,
    /// Runtime tracker for asynchronous background work grouped by session.
    pub background_tasks: Arc<BgTaskTracker>,
    /// 会话工作目录表（`set_cwd` 写入，工具执行器按批解析注入
    /// `ToolExecCtx`）。按 `session_id` 分桶：subagent 会话天然隔离。
    pub cwds: crate::cwd::SessionCwds,
    /// 回信所有权标记：`run_subagent` 插入，conductor `Stopped` 臂原子消费并跳过转运。
    /// 未命中（follow-up、重启恢复的无主完成）才由 conductor 转运给 parent。
    /// 转后台续跑回投、父轮取消退出均保留 claim 给 conductor 消费（后者抑制回信）。
    /// 若 `Stopped` 丢失或子代理不停，残留 claim 会吞掉下一次无主回信且不补发。
    pub subagent_claims: Arc<dashmap::DashSet<crate::types::SessionId>>,
    /// 会话持久化 worker 池（2026-08-22 洪峰丢回复根治）：conductor
    /// 的 `MessageAdded`/`MessageReplaced` 落盘出口——慢 IO 写（生产
    /// 为 jsonl）挪出事件循环，per-session FIFO worker 执行；
    /// `Stopped` 臂 `wait_idle` 显式兑现"最终答案必落盘"。`None` =
    /// 不落盘（纯内存测试等）。写口与 `message_store` 同一实例。
    pub(crate) persist_pool: Option<Arc<crate::kernel::persist_pool::PersistPool>>,
    /// Cron store for scheduled job operations (None when cron is disabled).
    pub cron_store: Option<Arc<dyn crate::cron::CronStore>>,
    /// Project store for resolving per-project instructions at spawn.
    pub project_store: Option<Arc<dyn crate::storage::ProjectStore>>,
    /// Shared slot for the running cron scheduler. Owned by `Kernel`, filled by
    /// `KernelServer` on start; tools use it to notify the scheduler of job
    /// changes. Empty when not running under a daemon.
    pub cron_scheduler: Arc<std::sync::Mutex<Option<Arc<crate::cron::CronScheduler>>>>,
    /// 运行期配置快照的唯一来源：模型表、默认模型、审批级别都从这里现读，
    /// 所以 `yomi daemon reload` 之后新建的会话立刻用上新值。构造时注入一次，
    /// 之后只被 reload 换掉——没有第二份副本可漂移。
    pub config: crate::config::ConfigStore,
    /// Live external tool catalogs (e.g. MCP) shared across sessions and btw
    pub tool_catalogs: Vec<Arc<dyn crate::tools::ToolCatalog>>,
    /// 任务轮次的上报口：取走任务输入时记一条 `turn_started` 并拿回它的
    /// 序号（`None` = 没有任务系统，测试/裁剪构建）。
    pub turn_tracker: Option<Arc<dyn crate::tasks::TurnTracker>>,
}

impl AgentShared {
    /// 测试用构造：给模型表与默认模型（内部合成最小快照），不落盘、无
    /// `data_dir`。生产路径只有 [`Self::with_data_dir`]。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        models: Arc<BTreeMap<String, ModelConfig>>,
        default_model: String,
        todo_storage: Option<Arc<dyn crate::storage::TodoStore>>,
        compactor: Option<crate::compactor::Compactor>,
        session_store: Option<Arc<dyn crate::storage::SessionStore>>,
        message_store: Option<Arc<dyn crate::storage::MessageStore>>,
        usage_store: Option<Arc<dyn crate::storage::UsageStore>>,
        permission_state: Option<crate::permission::PermissionState>,
        skill_folders: Vec<std::path::PathBuf>,
        checkpoint_store: Option<Arc<dyn crate::checkpoint::CheckpointStore>>,
    ) -> Self {
        Self::with_data_dir(
            crate::config::test_store(models, &default_model),
            todo_storage,
            compactor,
            session_store,
            message_store,
            usage_store,
            permission_state,
            skill_folders,
            checkpoint_store,
            std::path::PathBuf::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_data_dir(
        config: crate::config::ConfigStore,
        todo_storage: Option<Arc<dyn crate::storage::TodoStore>>,
        compactor: Option<crate::compactor::Compactor>,
        session_store: Option<Arc<dyn crate::storage::SessionStore>>,
        message_store: Option<Arc<dyn crate::storage::MessageStore>>,
        usage_store: Option<Arc<dyn crate::storage::UsageStore>>,
        permission_state: Option<crate::permission::PermissionState>,
        skill_folders: Vec<std::path::PathBuf>,
        checkpoint_store: Option<Arc<dyn crate::checkpoint::CheckpointStore>>,
        data_dir: std::path::PathBuf,
    ) -> Self {
        let cwds = crate::cwd::SessionCwds::new(session_store.clone());
        Self {
            config,
            tool_catalogs: Vec::new(),
            todo_storage,
            compactor,
            session_store,
            message_store,
            usage_store,
            permission_state,
            skill_folders,
            skill_loader: crate::skill::SkillLoader::new(),
            checkpoint_store,
            data_dir,
            channel_hub: None,
            event_bus: None,
            background_tasks: Arc::new(BgTaskTracker::default()),
            cwds,
            subagent_claims: Arc::new(dashmap::DashSet::new()),
            persist_pool: None,
            cron_store: None,
            project_store: None,
            cron_scheduler: Arc::new(std::sync::Mutex::new(None)),
            turn_tracker: None,
        }
    }

    /// Create a new `AgentShared` with per-session resources added
    ///
    /// 每 spawn 一次（= 一次 run 的工作单元边界）。per-session 输入由调用方
    /// 传入；值类配置对齐到调用方手里那份快照——`agent.compactor` 就是这样
    /// 跟着 reload 走的（其余值类字段由各消费者现读）。快照由调用方传入而
    /// 不是这里现读：同一次 spawn 的 prompt 与参数必须来自同一份配置。
    #[must_use]
    pub fn with_per_session(
        &self,
        snapshot: &crate::config::Snapshot,
        permission_state: Option<crate::permission::PermissionState>,
        checkpoint_store: Option<Arc<dyn crate::checkpoint::CheckpointStore>>,
    ) -> Self {
        // `None` 表示这个 shared 不装压缩器（测试与无压缩器路径），保持原样。
        let compactor = self
            .compactor
            .as_ref()
            .map(|_| snapshot.agent.compactor.clone());
        Self {
            permission_state,
            checkpoint_store,
            compactor,
            channel_hub: self.channel_hub.clone(),
            event_bus: self.event_bus.clone(),
            background_tasks: Arc::clone(&self.background_tasks),
            ..self.clone()
        }
    }

    /// Set the cron store and the shared scheduler slot.
    #[must_use]
    pub fn with_cron(
        mut self,
        store: Option<Arc<dyn crate::cron::CronStore>>,
        scheduler: Arc<std::sync::Mutex<Option<Arc<crate::cron::CronScheduler>>>>,
    ) -> Self {
        self.cron_store = store;
        self.cron_scheduler = scheduler;
        self
    }

    /// Set shared live tool catalogs (called before wrapping in `Arc`).
    #[must_use]
    pub fn with_tool_catalogs(mut self, catalogs: Vec<Arc<dyn crate::tools::ToolCatalog>>) -> Self {
        self.tool_catalogs = catalogs;
        self
    }

    /// Set the project store used to resolve project instructions.
    #[must_use]
    pub fn with_project_store(
        mut self,
        store: Option<Arc<dyn crate::storage::ProjectStore>>,
    ) -> Self {
        self.project_store = store;
        self
    }

    /// 当前生效的配置快照。
    #[must_use]
    pub fn snapshot(&self) -> Arc<crate::config::Snapshot> {
        self.config.get()
    }

    /// 当前生效的模型表（reload 换快照后立刻反映）。
    #[must_use]
    pub fn models_map(&self) -> Arc<BTreeMap<String, ModelConfig>> {
        Arc::clone(&self.config.get().models)
    }

    /// 当前生效的默认模型名。
    #[must_use]
    pub fn default_model_name(&self) -> String {
        self.config.get().agent.default_model.clone()
    }

    /// 当前生效的审批级别（cron / 扩展安装等无交互入口的基线）。
    #[must_use]
    pub fn auto_approve_level(&self) -> crate::permission::Level {
        self.config.get().auto_approve
    }

    /// Set the channel manager for external platform integrations.
    #[must_use]
    pub fn with_channel_manager(
        mut self,
        manager: Option<Arc<crate::channels::hub::ChannelHub>>,
    ) -> Self {
        self.channel_hub = manager;
        self
    }

    /// Set the event bus
    #[must_use]
    pub fn with_event_bus(mut self, event_bus: Arc<crate::comms::EventBus>) -> Self {
        self.event_bus = Some(event_bus);
        self
    }

    /// 注入任务 run 的上报口（agent 取走任务信封时置 running）。
    #[must_use]
    pub(crate) fn with_turn_tracker(mut self, tracker: Arc<dyn crate::tasks::TurnTracker>) -> Self {
        self.turn_tracker = Some(tracker);
        self
    }

    /// Set the per-session persist pool (conductor 落盘出口).
    #[must_use]
    pub(crate) fn with_persist_pool(
        mut self,
        pool: Arc<crate::kernel::persist_pool::PersistPool>,
    ) -> Self {
        self.persist_pool = Some(pool);
        self
    }

    /// Set the skill folders
    #[must_use]
    pub fn with_skill_folders(mut self, skill_folders: Vec<std::path::PathBuf>) -> Self {
        self.skill_folders = skill_folders;
        self
    }

    /// Set the skill directory scan depth (rebuilds the shared skill loader).
    #[must_use]
    pub fn with_skill_scan_depth(mut self, max_depth: usize) -> Self {
        self.skill_loader = crate::skill::SkillLoader::with_max_depth(max_depth);
        self
    }

    /// Resolve the current provider and model config for the given session.
    /// Reads `model_key` from the session store, falls back to `default_model`
    /// (also when the stored key no longer exists in the registry).
    /// Errors only if even the fallback key is not found in the registry.
    /// A `settings.context_window` override on the session replaces the
    /// model's configured window (per-session 覆盖，设计见
    /// docs/design/session-context-window.md)。
    pub async fn resolve_model(
        &self,
        session_id: &crate::types::SessionId,
    ) -> Result<(Arc<dyn crate::provider::Provider>, Arc<ModelConfig>), AgentError> {
        let snapshot = self.snapshot();
        let models = Arc::clone(&snapshot.models);
        let default_model = snapshot.agent.default_model.clone();
        let (stored_key, ctx_override) = match &self.session_store {
            Some(store) => match store.get(session_id).await {
                Ok(info) => info.map_or((None, None), |i| {
                    (i.model_key, i.settings.and_then(|s| s.context_window))
                }),
                Err(e) => {
                    tracing::warn!(
                        "Failed to read session {} from store while resolving model \
                         (falling back to default_model '{}'): {}",
                        session_id.0,
                        default_model,
                        e
                    );
                    (None, None)
                }
            },
            None => (None, None),
        };

        let mut key = stored_key.unwrap_or_else(|| default_model.clone());

        // Stale model_key (e.g. model removed from config): fall back to default.
        if !models.contains_key(&key) && key != default_model {
            tracing::warn!(
                "Session {} references unknown model '{}' — falling back to \
                 default_model '{}'. Available: {:?}",
                session_id.0,
                key,
                default_model,
                models.keys().collect::<Vec<_>>()
            );
            key.clone_from(&default_model);
        }

        let mut model_config = models.get(&key).cloned().ok_or_else(|| {
            tracing::error!(
                "Model '{}' not found in registry for session {}. Available: {:?}",
                key,
                session_id.0,
                models.keys().collect::<Vec<_>>()
            );
            AgentError::Other(format!(
                "Model '{}' not found in registry. Available models: {}",
                key,
                models.keys().cloned().collect::<Vec<_>>().join(", ")
            ))
        })?;

        // Per-session context-window override: compactor 阈值、provider
        // 输入自检、ctx% 展示都吃这一个值。0 值（只可能来自手工改库）
        // 会让压缩阈值归零，直接无视。
        if let Some(cw) = ctx_override.filter(|&cw| cw > 0) {
            model_config.context_window = cw;
        }

        let provider = crate::create_provider_for_model(&model_config).map_err(|e| {
            AgentError::Other(format!("Failed to create provider for model '{key}': {e}"))
        })?;
        Ok((provider, Arc::new(model_config)))
    }
}

/// Agent error type using thiserror
#[derive(Error, Debug, Clone)]
pub enum AgentError {
    /// Agent reached maximum iterations
    #[error("Agent reached maximum iterations: {count}")]
    MaxIterationsExceeded { count: usize },

    /// Cancelled is a terminal error - agent was cancelled by user or parent
    #[error("Cancelled: {0}")]
    Cancelled(String),

    /// Stream task panicked
    #[error("Stream task panicked: {0}")]
    StreamTaskPanicked(String),

    /// Permission check failed
    #[error("Permission check failed: {0}")]
    PermissionCheckFailed(String),

    /// Agent does not have permission checker configured
    #[error("Agent does not have permission checker")]
    NoPermissionChecker,

    /// Provider error (includes HTTP, timeout, parse errors, etc.)
    #[error("{0}")]
    Provider(#[from] ProviderError),

    /// Serialization error
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// Agent was shut down by request
    #[error("Shutdown")]
    Shutdown,

    /// The model produced degenerate tool arguments (e.g. thousands of
    /// repeated JSON keys) several times in a row; the turn is stopped
    /// instead of looping abort-and-continue forever.
    #[error(
        "Model produced degenerate tool arguments {attempts} times in a row; stopping the turn"
    )]
    DegenerateOutput { attempts: usize },

    /// Generic catch-all error
    #[error("{0}")]
    Other(String),
}

impl AgentError {
    pub fn is_retryable(&self) -> bool {
        use AgentError::{
            Cancelled, DegenerateOutput, MaxIterationsExceeded, NoPermissionChecker, Other,
            PermissionCheckFailed, Provider, Serialization, Shutdown, StreamTaskPanicked,
        };
        match self {
            // Delegate to ProviderError's retry logic
            Provider(e) => e.is_retryable(),
            // These errors should NOT be retried
            MaxIterationsExceeded { .. }
            | Cancelled(_)
            | PermissionCheckFailed(_)
            | NoPermissionChecker
            | Serialization(_)
            | Shutdown
            | DegenerateOutput { .. }
            | Other(_) => false,
            // Stream task panics might be transient
            StreamTaskPanicked(_) => true,
        }
    }

    /// Check if this is a provider context-window overflow.
    pub fn is_context_overflow(&self) -> bool {
        matches!(self, AgentError::Provider(error) if error.is_context_overflow())
    }

    /// Check if this is a cancellation error (terminal, not a failure)
    pub fn is_cancelled(&self) -> bool {
        matches!(self, AgentError::Cancelled(_))
    }

    /// Server-provided retry delay hint (`Retry-After` header), when present.
    pub const fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            AgentError::Provider(e) => e.retry_after(),
            _ => None,
        }
    }

    /// Check if this is a shutdown error (graceful termination)
    pub fn is_shutdown(&self) -> bool {
        matches!(self, AgentError::Shutdown)
    }
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
