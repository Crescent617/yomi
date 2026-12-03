//! yomi-core - Core library for the yomi AI coding assistant

/// Environment variable prefix - change this to rebrand the entire CLI.
/// **IMPORTANT**: When changing this, also update the `env_name!` macro below
/// (Rust `concat!` only accepts string literals, so they cannot be derived
/// from a `const` automatically).
pub const ENV_PREFIX: &str = "YOMI_";

/// Compile-time string concatenation for env var names.
/// Usage: `env_name!("API_KEY")` expands to `"YOMI_API_KEY"`
#[macro_export]
macro_rules! env_name {
    ($suffix:expr) => {
        std::concat!("YOMI_", $suffix)
    };
}

pub mod agent;
pub mod agent_tmpl;
pub mod channels;
pub mod checkpoint;
pub mod client;
pub mod comms;
pub mod compactor;
pub mod config;
pub mod cron;
pub mod daemon_lock;
pub mod event;
pub mod extension;
pub mod hook;
pub mod kernel;
pub mod kv_cache;
pub mod memory;
pub mod notification;
pub mod permission;
pub mod prompt;
pub mod provider;
pub mod server;
pub mod skill;
pub mod storage;
pub mod tools;
pub mod transport;
pub mod types;
pub mod utils;
pub mod wire;
pub use checkpoint::{Checkpoint, CheckpointStore, FileOp, RewindTarget, TrackedFileInfo};
pub use config::{env_names, Config, ModelProvider};
pub use cron::{
    CreateCronJobInput, CronAction, CronError, CronJob, CronJobId, CronJobStatus, CronSchedule,
    CronScheduler, CronStore, CronWorker, SqliteCronStore, UpdateCronJobInput,
};
pub use event::{AgentEvent, ContentChunk, Event, ModelEvent, ToolEvent, UserEvent};
pub use kernel::CreateSessionInput;
pub use kernel::Kernel;
pub use permission::{Checker, Level, ToolLevelResolver};
pub use prompt::SystemPromptBuilder;
pub use provider::{AnthropicProvider, NoKeyProvider, OpenAIProvider, OpenAIResponseProvider};
pub use provider::{
    HttpError, ModelConfig, ModelStream, ModelStreamItem, Provider, ThinkingConfig, ToolCallRequest,
};
pub use skill::{drop_manual_skills, Skill, SkillLoader, SkillScanner};
pub use storage::{
    message::{JsonlMessageStore, MessageStore},
    project::{ProjectStore, SqliteProjectStore},
    session::{SessionInfo, SessionStore, SqliteSessionStore},
    todo::{
        strip_system_reminders, JsonTodoStore, TodoItem, TodoListData, TodoStatus, TodoStore,
        SYSTEM_REMINDER_END, SYSTEM_REMINDER_START,
    },
    usage::{SqliteUsageStore, UsageRecord, UsageStore, UsageSummary, UsageType},
    StorageSet,
};
pub use tools::task::{
    CreateTaskInput, CreateTaskOutput, GetTaskOutput, ListTasksOutput, SharedTaskStore,
    SqliteTaskStorage, StatusChange, Task, TaskCreateTool, TaskEvent, TaskGetTool, TaskListItem,
    TaskListTool, TaskStatus, TaskStore, TaskSummary, TaskUpdateTool, TaskUpdates,
    UpdateTaskOutput, TASK_CREATE_TOOL_NAME, TASK_GET_TOOL_NAME, TASK_LIST_TOOL_NAME,
    TASK_UPDATE_TOOL_NAME,
};
pub use tools::{
    EditTool, GlobTool, GrepTool, PostMessageTool, ReadTool, ShellTool, SkillTool, SubagentTool,
    WriteTool,
};
pub use tools::{Tool, ToolRegistry};
pub use types::*;
pub use utils::path::{default_skill_folders, expand_tilde, DEFAULT_DATA_DIR};

use crate::agent::AgentConfig;
use std::path::PathBuf;
use std::sync::Arc;

/// Full kernel initialisation: load config, apply env overrides,
/// finalise, and build a `Kernel` with the given cron setting.
///
/// `config_path` overrides the default config discovery when provided.
///
/// Returns `(kernel, config, config_file)` so callers can derive `base_dir`
/// from `config_file.parent()` if needed.
pub async fn init_kernel(
    config_path: Option<&PathBuf>,
    enable_cron: bool,
) -> Result<(Arc<Kernel>, Config, Option<PathBuf>)> {
    let config_file = config_path.cloned().or_else(Config::discover_file);
    let mut config = match &config_file {
        Some(path) => Config::from_file(path)
            .map_err(|e| KernelError::config(format!("Failed to load config: {e}")))?,
        None => Config::default(),
    };
    config.inject_env()?;
    config.apply_env_overrides();
    config.finalize();
    config.validate()?;

    let kernel = build_kernel(&config, enable_cron).await?;
    // 每个进程只 init 一次 kernel（daemon / GUI 自起 daemon 共用本函数）：
    // 在这里清 temp 里的历史 shell 日志，前端不必各自记得做一次。
    let swept = crate::utils::spawn::sweep_stale_logs(&std::env::temp_dir());
    if swept > 0 {
        tracing::info!("swept {swept} stale shell log(s) from temp dir");
    }
    Ok((kernel, config, config_file))
}

pub fn create_provider_for_model(model: &ModelConfig) -> Result<Arc<dyn Provider>> {
    if !model.has_api_key() {
        tracing::warn!(
            "No API key for model '{}' — using NoKeyProvider",
            model.model_id
        );
        return Ok(Arc::new(NoKeyProvider));
    }
    match model.provider {
        ModelProvider::OpenAI => Ok(Arc::new(OpenAIProvider::new()?)),
        ModelProvider::OpenAIResponse => Ok(Arc::new(OpenAIResponseProvider::new()?)),
        ModelProvider::Anthropic => Ok(Arc::new(AnthropicProvider::new()?)),
    }
}

/// Build a complete `AgentConfig` from a `Config`. Skills are not part of
/// the config anymore — each session spawn scans them fresh from disk via
/// `skill::SkillLoader`.
pub async fn build_agent_config(config: &Config) -> AgentConfig {
    let mut agent = config.agent.clone();
    // Bake the identity name into the prompt template: custom prompts get the
    // same `{{name}}` treatment, prompts without the placeholder pass through.
    agent.system_prompt = agent.rendered_system_prompt();
    agent.enable_cron_tool = config.features.cron_tool_enabled();
    agent.enable_todo_tool = config.features.todo_tool_enabled();
    agent.enable_attachments = config.features.attachments_enabled();
    agent
}

/// Build a `Kernel` from an already-finalized `Config`.
///
/// `config.data_dir` is used to resolve relative skill folders and build the agent config.
/// This function does not discover or load config — callers must do that first.
///
/// Returns the fully constructed `Kernel` wrapped in an `Arc`.
pub async fn build_kernel(config: &Config, enable_cron: bool) -> Result<Arc<Kernel>> {
    tokio::fs::create_dir_all(&config.data_dir)
        .await
        .map_err(|e| KernelError::storage(format!("Failed to create data directory: {e}")))?;

    // Daemon 单例锁：只有启用 cron 的 kernel（daemon 模式）需要独占
    // data_dir——两份调度器同跑是 2026-08-19 双发事故的根因。本地
    // kernel（enable_cron=false，如 --fg / TUI local）与 daemon 共用
    // db 是现状设计，不拿锁。锁在 Kernel::stop() 时提前释放。
    //
    // 路径先规范化：symlink/相对路径指向同一物理目录的两个 daemon
    // 必须有同一个锁键，否则各拿各的锁、双发依旧。create_dir_all 刚
    // 成功而 canonicalize 仍失败属于异常环境，硬失败优于静默退回
    // 未规范化的路径（那会削弱锁键）。
    let lock_dir = std::fs::canonicalize(&config.data_dir).map_err(|e| {
        KernelError::storage(format!(
            "Failed to canonicalize data directory {}: {e}",
            config.data_dir.display()
        ))
    })?;
    let daemon_guard = if enable_cron {
        match daemon_lock::acquire(&lock_dir) {
            Ok(guard) => Some(guard),
            Err(daemon_lock::AcquireError::Contended { owner }) => {
                let socket = owner.as_ref().and_then(|o| o.socket.clone());
                let owner = owner.map_or_else(
                    || "another process (owner metadata unreadable)".to_string(),
                    |o| o.describe(),
                );
                return Err(KernelError::DaemonLock {
                    data_dir: config.data_dir.display().to_string(),
                    owner,
                    socket,
                });
            }
            Err(e) => {
                return Err(KernelError::storage(format!(
                    "Failed to acquire daemon singleton lock on {}: {e}",
                    lock_dir.display()
                )));
            }
        }
    } else {
        None
    };

    let storage = StorageSet::open_with_config(&config.data_dir, config)
        .await
        .map_err(|e| KernelError::storage(format!("Failed to open storage: {e}")))?;
    let task_store = Arc::new(
        TaskStore::new(&config.data_dir)
            .await
            .map_err(|e| KernelError::storage(format!("Failed to create task store: {e}")))?,
    );
    let skill_folders = config
        .skill_folders()
        .iter()
        .map(PathBuf::from)
        .map(|p| {
            if p.is_relative() {
                config.data_dir.join(p)
            } else {
                p
            }
        })
        .collect();

    let agent_config = build_agent_config(config).await;

    // 运行期配置快照：路径与 CLI 写入口一致（-c/--config 已在入口
    // 导出为 YOMI_CONFIG，write_path 同源），现有文件内容记为
    // last_good（reload 应用失败时的磁盘回滚源）。
    let config_store = crate::config::ConfigStore::new(config.clone(), Config::write_path());

    let kernel = Kernel::new(
        &storage,
        agent_config,
        Some(task_store),
        Some(config.agent.compactor.clone()),
        skill_folders,
        config.skill_scan_depth,
        enable_cron,
        if config.channels.is_empty() {
            None
        } else {
            Some(storage.channel_store())
        },
        config.models.clone(),
        config.tasks.clone(),
        config.gc.clone(),
        config.features.update_session_title_enabled(),
        config.auto_approve,
        daemon_guard,
        config_store,
    )?;
    kernel.set_self_weak(Arc::downgrade(&kernel));

    Ok(kernel)
}

#[cfg(test)]
#[path = "lib_test.rs"]
mod tests;
