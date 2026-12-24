use crate::types::{Result, ToolDefinition, ToolOutput};
use async_trait::async_trait;
use futures::future::Either;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

pub mod ask_user;
pub mod cron;
pub mod edit;
pub mod executor;
pub mod exposure;
pub mod ext;
pub mod glob;
pub mod grep;
pub mod helper;
pub mod post_message;
pub mod read;
pub mod reminder;
pub mod run_code;
pub mod search_rank;
pub mod shell;
pub mod sleep;
pub mod subagent;
pub mod tool_search;
#[cfg(feature = "websearch")]
pub mod websearch;
pub mod write;

// Re-export from helper module
pub use helper::{DEFAULT_MAX_TOOL_OUTPUT_LENGTH, MAX_FILE_SIZE};

// Re-export from executor directly
pub use executor::ToolExecutionResult;

pub use ask_user::{AskOption, AskQuestion, AskUserResponse, AskUserTool, ASK_USER_TOOL_NAME};
pub use cron::{CronTool, CRON_TOOL_NAME};
pub use edit::{EditTool, EDIT_TOOL_NAME};
pub use glob::{GlobTool, GLOB_TOOL_NAME};
pub use grep::{GrepTool, GREP_TOOL_NAME};
pub use post_message::{PostMessageTool, POST_MESSAGE_TOOL_NAME};
pub use read::{ReadTool, READ_TOOL_NAME};
pub use reminder::{ReminderTool, REMINDER_TOOL_NAME};
pub use run_code::{RunCodeTool, RUN_CODE_TOOL_NAME};
pub use shell::{ShellTool, ShellToolCtx, SHELL_TOOL_NAME};
pub use sleep::{SleepTool, SLEEP_TOOL_NAME};
pub use subagent::{SubagentTool, SUBAGENT_TOOL_NAME};
pub use tool_search::{ToolSearchTool, TOOL_SEARCH_TOOL_NAME};
/// 历史 todo 工具名（供 TUI 识别旧消息）。
pub const TODO_TOOL_NAME: &str = "todo";
#[cfg(feature = "websearch")]
pub use websearch::WebSearchTool;
pub use write::{WriteTool, WRITE_TOOL_NAME};

/// The built-in `web_search` tool's name. Kept unconditional: when the
/// tool itself is compiled out, the permission resolver should still
/// classify an extension-provided web search tool as Safe.
pub const WEBSEARCH_TOOL_NAME: &str = "web_search";

/// Guidance for tools that launch async/background tasks.
/// Tells the agent to end its turn immediately and wait for the result notification.
pub const ASYNC_LAUNCH_GUIDE: &str = "After launching, end your current turn immediately — do not sleep, poll, or re-launch. The result will be sent automatically when complete.";

/// Prefix content sent from one agent so receivers can identify and reply to it.
pub(crate) fn format_agent_message(
    agent_id: impl std::fmt::Display,
    content: impl std::fmt::Display,
) -> String {
    format!("[From Agent: {agent_id}] {content}")
}

/// Prefix system output from a background shell task.
pub(crate) fn format_shell_message(
    task_id: impl std::fmt::Display,
    content: impl std::fmt::Display,
) -> String {
    format!("[From Shell: {task_id}] {content}")
}

/// Context provided to tools during execution
pub struct ToolExecCtx<'a> {
    /// The ID of this tool call
    pub tool_call_id: &'a str,
    /// Runtime cancel token for checking cancellation requests (tokio native)
    pub cancel_token: Option<tokio_util::sync::CancellationToken>,
    /// Working directory for file-based operations
    pub working_dir: std::path::PathBuf,
    /// Session ID for session-scoped operations
    pub session_id: String,
    /// Pre-generated `MessageId` for the tool result message, allowing progress
    /// events and the final result to share a consistent identifier.
    pub message_id: crate::types::MessageId,
    /// Current turn for file tracking and checkpointing.
    /// Tools call `ctx.track_edit()` before modifying a file.
    pub turn: Option<std::sync::Arc<crate::agent::Turn>>,
    /// 当前轮次的输入来源（`sleep` 据此判断哪些 steer 会被当前轮消费而唤醒；
    /// 非任务轮或无上下文调用为 `None`）。
    pub turn_origin: Option<crate::types::InputOrigin>,
    /// Maximum tool output length in bytes
    pub max_tool_output_length: usize,
    /// 嵌套调用（脚本编排）路径：工具给出结构化输出/免分页的
    /// 脚本契约，而不是给模型看的展示文本。
    pub for_script: bool,
    /// `tool_search` per-batch context (registry snapshot + unlocked set).
    pub tool_search_context: Option<std::sync::Arc<crate::tools::tool_search::ToolSearchContext>>,
}

impl<'a> ToolExecCtx<'a> {
    /// Create a minimal context with just the IDs and working directory.
    pub fn new(
        tool_call_id: &'a str,
        working_dir: impl Into<std::path::PathBuf>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            tool_call_id,
            cancel_token: None,
            working_dir: working_dir.into(),
            session_id: session_id.into(),
            message_id: crate::types::MessageId::default(),
            turn: None,
            turn_origin: None,
            max_tool_output_length: crate::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
            for_script: false,
            tool_search_context: None,
        }
    }

    #[must_use]
    pub fn with_cancel_token(mut self, token: Option<tokio_util::sync::CancellationToken>) -> Self {
        self.cancel_token = token;
        self
    }

    /// Check if cancellation has been requested
    pub fn is_cancelled(&self) -> bool {
        self.cancel_token.as_ref().is_some_and(|t| t.is_cancelled())
    }

    /// Get a future that completes when cancellation is requested
    pub fn cancelled(&self) -> impl std::future::Future<Output = ()> + 'static {
        match self.cancel_token.clone() {
            Some(token) => Either::Left(async move { token.cancelled().await }),
            None => {
                // If no token, never complete (always pending)
                Either::Right(std::future::pending())
            }
        }
    }

    /// Track a file edit (backup current state BEFORE modifying).
    /// Must be called BEFORE the file is modified.
    pub async fn track_edit(&self, path: &std::path::Path) {
        if let Some(ref turn) = self.turn {
            if let Err(e) = turn.track_file(path).await {
                tracing::warn!("Failed to track file {}: {}", path.display(), e);
            }
        }
    }
}

/// Core trait for tools
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn desc(&self) -> &str;
    fn schema(&self) -> Value;

    /// 自声明权限级别：外挂工具由 manifest 提供；内建工具返回 `None`，
    /// 走 `permission::resolver` 的内建名表。
    fn level(&self) -> Option<crate::permission::Level> {
        None
    }

    /// Whether the tool paginates/truncates its own output (including error
    /// footers such as `shell`'s `Log file:`) within `ctx.max_tool_output_length`.
    /// Self-managed tools are exempt from executor spill and re-truncation.
    fn self_manages_truncation(&self) -> bool {
        false
    }

    /// Default declaration exposure; `deferred` tools need `tool_search` to load.
    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    /// Optional namespace for search indexing (e.g. MCP server grouping).
    fn namespace(&self) -> Option<ToolNamespace> {
        None
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput>;
}

/// How a tool is exposed to the model before and after `tool_search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    /// Declared in top-level tools from the first turn.
    Direct,
    /// Omitted initially; declared after `tool_search` activates it.
    Deferred,
    /// Never declared to the model and not discoverable via `tool_search`.
    Hidden,
}

/// Search grouping for related tools (e.g. tools from one MCP server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolNamespace {
    pub name: String,
    pub description: Option<String>,
}

/// Live source of external tools that may appear after session spawn.
/// Implementations are called on demand; returned tools are candidates and
/// still pass through blocklist and exposure filtering.
pub trait ToolCatalog: Send + Sync {
    fn catalog_tools(&self) -> Vec<Arc<dyn Tool>>;

    /// Static config-level hint for registering `tool_search` at spawn.
    fn has_deferred_tools(&self) -> bool {
        false
    }

    /// Config-derived namespaces safe for the cached system prompt
    /// (must not depend on live connection state).
    fn static_namespaces(&self) -> Vec<ToolNamespace> {
        Vec::new()
    }
}

/// Tool registry - manages available tools for an agent
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, ToolEntry>,
}

#[derive(Clone)]
struct ToolEntry {
    tool: Arc<dyn Tool>,
    def: Arc<ToolDefinition>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a tool, replacing any existing tool with the same name.
    pub fn register(&mut self, tool: impl Tool + 'static) {
        self.register_arc(Arc::new(tool));
    }

    /// Register an already-`Arc`ed tool（外部代理工具走这里）。
    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        let def = tool_definition(tool.as_ref());
        self.tools.insert(name, ToolEntry { tool, def });
    }

    /// Register a tool only when its name is not already present.
    /// Returns true when inserted; never replaces an existing definition.
    pub fn register_arc_if_absent(&mut self, tool: Arc<dyn Tool>) -> bool {
        let name = tool.name().to_string();
        match self.tools.entry(name) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                let def = tool_definition(tool.as_ref());
                slot.insert(ToolEntry { tool, def });
                true
            }
            std::collections::btree_map::Entry::Occupied(_) => false,
        }
    }

    /// Add tools from a live catalog without replacing existing entries or
    /// admitting names rejected by `is_blocked`.
    pub fn sync_catalog_add_only<F: Fn(&str) -> bool>(
        &mut self,
        tools: Vec<Arc<dyn Tool>>,
        is_blocked: F,
    ) {
        for tool in tools {
            if !is_blocked(tool.name()) {
                self.register_arc_if_absent(tool);
            }
        }
    }

    /// Snapshot of registered tools in deterministic name order.
    pub fn tool_snapshot(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.values().map(|e| Arc::clone(&e.tool)).collect()
    }

    /// Definitions of tools matching `pred`, in deterministic name order.
    pub fn definitions_matching(
        &self,
        pred: impl Fn(&dyn Tool) -> bool,
    ) -> Vec<Arc<ToolDefinition>> {
        self.tools
            .values()
            .filter(|e| pred(e.tool.as_ref()))
            .map(|e| Arc::clone(&e.def))
            .collect()
    }

    pub fn any_tool(&self, pred: impl Fn(&dyn Tool) -> bool) -> bool {
        self.tools.values().any(|e| pred(e.tool.as_ref()))
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).map(|e| Arc::clone(&e.tool))
    }

    /// Remove a tool by name, returning it if it existed.
    pub fn remove(&mut self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.remove(name).map(|e| e.tool)
    }

    /// 组装会话工具表：内建标准工具 + tools/ 目录外挂（spawn 时扫描
    /// 快照）——blocklist 与撞名让位在此收口，与内建一致。agent 与旁问
    /// （`kernel::btw`）共用：同源组装是同一份 definitions 的结构保证
    /// （prompt cache 复用的前提）。
    pub fn assemble(config: &ToolRegistryConfig<'_>, ext_tools: Vec<Arc<dyn Tool>>) -> Self {
        let blocklist = config.tool_blocklist.clone();
        let mut registry = Self::new().with_standard_tools(config);
        for tool in ext_tools {
            let name = tool.name().to_string();
            if !passes_blocklist(&name, &blocklist) {
                tracing::info!("Extension tool '{name}' blocked by blocklist pattern");
                continue;
            }
            if registry.get(&name).is_some() {
                tracing::warn!("Extension tool '{name}' shadows a registered tool; skipped");
                continue;
            }
            registry.register_arc(tool);
        }
        registry
    }

    /// 会话工具表组装的唯一入口：`assemble` + `build_session_tools`
    /// 序列只此一份（Agent spawn / conductor btw / `yomi tool call`
    /// 三处共用）。blocklist、defer_tools、ext 撞名让位在此收口——
    /// 这是跨安全边界的维度，新调用点不可能漏同步。flags/ext_tools
    /// 由调用方供给（btw 与 spawn 经 SessionContext 共享同一次 ext
    /// 扫描，不进此函数重复扫）。
    #[must_use]
    pub fn assemble_session_tools(
        config: &ToolRegistryConfig<'_>,
        defer_tools: &[String],
        ext_tools: Vec<Arc<dyn Tool>>,
    ) -> crate::tools::tool_search::SessionToolSet {
        let blocklist = config.tool_blocklist.clone();
        let catalogs = config.shared.tool_catalogs.clone();
        let base = Self::assemble(config, ext_tools);
        crate::tools::tool_search::build_session_tools(base, &blocklist, defer_tools, catalogs)
    }

    pub fn list(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn has(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }
}

impl ToolRegistry {
    /// Register standard tools with the given configuration.
    #[must_use]
    pub fn with_standard_tools(mut self, config: &ToolRegistryConfig<'_>) -> Self {
        // Register Bash tool
        let bash_ctx = ShellToolCtx::new(
            config.input_bus.cloned(),
            Arc::clone(&config.shared.background_tasks),
            config.shared.data_dir.clone(),
        );
        let bash_tool = ShellTool::new().with_ctx(bash_ctx);
        // run_code 与 shell 共享同一条执行管线（组合而非复制），
        // 编排能力从 shell desc 拆出后的专属入口。code mode 是显式
        // 信任开关（[features] run_code，不受 all 覆盖），关即不注册。
        if config.flags.run_code {
            self.register(RunCodeTool::new(bash_tool.clone()));
        }
        self.register(bash_tool);

        self.register(ReadTool::new());
        self.register(EditTool::new());
        self.register(WriteTool::new());

        // Register Glob tool
        self.register(GlobTool::new());

        let snap = config.shared.snapshot();
        self.register(GrepTool::with_limits(
            snap.agent.grep_max_files,
            snap.agent.grep_max_bytes,
        ));

        // Register WebSearch tool
        #[cfg(feature = "websearch")]
        self.register(WebSearchTool::new());

        // Register SubAgent tool if enabled and this is not a sub-agent session
        let session_id = crate::types::SessionId::from(config.session_id);
        if config.flags.subagent && !session_id.starts_with(crate::types::SUB_PREFIX) {
            if let Some(bus) = config.input_bus {
                let subagent_tool =
                    SubagentTool::new(Arc::clone(config.shared), bus.clone(), session_id)
                        .with_mailbox(config.mailbox.clone());
                self.register(subagent_tool);
            } else {
                tracing::warn!(
                    "SubAgent tool enabled but input_bus not provided; skipping registration"
                );
            }
        }

        // Register post_message for agent-to-agent messages.
        if let Some(input_bus) = config.input_bus {
            self.register(PostMessageTool::new(
                Arc::clone(input_bus),
                config.shared.session_store.clone(),
            ));
        }

        // Register Reminder tool if enabled (main agent only)
        if config.flags.reminder {
            if let Some(bus) = config.input_bus {
                self.register(ReminderTool::new(bus.clone()));
            }
        }

        // Register cron tool if enabled and the cron store is available
        if config.flags.cron {
            if let Some(store) = config.shared.cron_store.clone() {
                self.register(CronTool::new(
                    store,
                    Arc::clone(&config.shared.cron_scheduler),
                    config.shared.session_store.clone(),
                    config.input_bus.cloned(),
                    config.shared.auto_approve_level(),
                    config.shared.data_dir.clone(),
                ));
            } else {
                tracing::warn!("Cron tool enabled but cron store not configured; skipping");
            }
        }

        // ask_user 整体下线（2026-08）：交互价值不抵问题（多题聚合、
        // 长 label 截断、自定义文本三缺陷），所有端一律不注册。工具
        // 本体、AskUserQuestion/Ack 事件、channel 决策卡渲染与 RPC
        // 应答面全部保留（不接线），恢复时只需还原本段注册；聚合/文
        // 本回答修复存于分支 ask-user-fix-wip。

        // Apply tool blocklist (regex patterns) — remove matching tools from the registry.
        // Patterns compile individually: a bad entry is skipped with a warn,
        // never drops the whole blocklist.
        if !config.tool_blocklist.is_empty() {
            let patterns: Vec<regex::Regex> = config
                .tool_blocklist
                .iter()
                .filter_map(
                    |p| match regex::RegexBuilder::new(p).case_insensitive(true).build() {
                        Ok(re) => Some(re),
                        Err(e) => {
                            tracing::warn!("invalid tool_blocklist pattern '{p}': {e}");
                            None
                        }
                    },
                )
                .collect();
            let to_remove: Vec<String> = self
                .list()
                .into_iter()
                .filter(|name| patterns.iter().any(|re| re.is_match(name)))
                .collect();
            for name in &to_remove {
                self.remove(name);
                tracing::info!("Tool '{}' blocked by blocklist pattern", name);
            }
        }

        self
    }
}

/// Build a `ToolDefinition` with its cached token estimate (single source).
pub fn tool_definition(tool: &dyn Tool) -> Arc<ToolDefinition> {
    let mut definition = ToolDefinition {
        name: tool.name().to_string(),
        description: tool.desc().to_string(),
        parameters: tool.schema(),
        estimated_tokens: 0,
    };
    definition.estimated_tokens = definition.estimated_tokens();
    Arc::new(definition)
}

/// `tool_blocklist` 命中检查（与 `with_standard_tools` 同一语义：逐条
/// 编译、坏 pattern 跳过不拦）。ext 工具的收口与内建一致。
pub fn passes_blocklist(name: &str, blocklist: &[String]) -> bool {
    blocklist.iter().all(
        |p| match regex::RegexBuilder::new(p).case_insensitive(true).build() {
            Ok(re) => !re.is_match(name),
            Err(_) => true,
        },
    )
}

/// Feature flags for tool registration.
#[derive(Debug, Default, Clone, Copy)]
pub struct ToolFlags {
    /// Enable subagent tool for spawning child agents.
    pub subagent: bool,
    /// Enable reminder tool for sending notifications.
    pub reminder: bool,
    /// Enable cron tool for managing scheduled jobs.
    pub cron: bool,
    /// Enable the run_code tool (code mode). Deliberately opt-in and not
    /// covered by any "enable all" — code execution is a distinct trust
    /// surface.
    pub run_code: bool,
}

impl ToolFlags {
    /// 会话级工具开关的唯一收口：sub 会话不 spawn 子代理、不管 cron
    /// （conductor 的 SessionContext 与 `yomi tool call` 两处同一策略，
    /// 曾各写一遍）。run_code 不受 sub 限制——它与 shell 同信任级，
    /// 子代理编排是正当用途。
    pub fn for_session(agent: &crate::agent::AgentConfig, sid: &crate::types::SessionId) -> Self {
        let is_sub_agent = sid.starts_with(crate::types::SUB_PREFIX);
        Self::new(agent.enable_subagent && !is_sub_agent)
            .with_cron(agent.enable_cron_tool && !is_sub_agent)
            .with_run_code(agent.enable_run_code)
    }

    /// Create flags for an agent, enabling subagent and reminder by default.
    pub fn new(enable_subagent: bool) -> Self {
        Self {
            subagent: enable_subagent,
            reminder: false,
            cron: false,
            run_code: false,
        }
    }

    /// Set the cron tool flag.
    #[must_use]
    pub const fn with_cron(mut self, enabled: bool) -> Self {
        self.cron = enabled;
        self
    }

    /// Set the run_code tool flag (code mode).
    #[must_use]
    pub const fn with_run_code(mut self, enabled: bool) -> Self {
        self.run_code = enabled;
        self
    }
}

/// Configuration for creating a tool registry.
pub struct ToolRegistryConfig<'a> {
    pub shared: &'a Arc<crate::agent::AgentShared>,
    pub event_bus: &'a crate::comms::EventBusHandle,
    pub session_id: &'a str,
    pub input_bus: Option<&'a Arc<crate::comms::InputBus>>,
    pub mailbox: Option<std::sync::Arc<crate::comms::Mailbox>>,
    pub tool_blocklist: Vec<String>,
    pub flags: ToolFlags,
}

#[cfg(test)]
#[path = "tools_registry_test.rs"]
mod tests;
