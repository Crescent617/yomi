use crate::agent::AgentConfig;
use crate::permission::Level;
use crate::provider::ModelConfig;
use crate::types::KernelError;
use crate::utils::env::{env_bool_opt, env_parse, env_var, parse_number_with_unit};
use crate::utils::path::{default_skill_folders, expand_tilde, DEFAULT_DATA_DIR};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub mod effective;
pub use effective::{derive, diff, ConfigStore, Diff, Snapshot, StatusReport};
#[cfg(test)]
pub(crate) use effective::{test_store, test_store_with};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};

static INJECTED_ENV: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();

/// Environment variable names (for easy reference and IDE completion)
pub mod env_names {
    /// Provider selection
    pub const PROVIDER: &str = env_name!("PROVIDER");

    /// Generic API settings
    pub const API_KEY: &str = env_name!("API_KEY");
    pub const MODEL: &str = env_name!("MODEL");
    pub const API_BASE: &str = env_name!("API_BASE");
    pub const MAX_TOKENS: &str = env_name!("MAX_TOKENS");
    pub const TEMPERATURE: &str = env_name!("TEMPERATURE");

    /// Application settings
    pub const DATA_DIR: &str = env_name!("DATA_DIR");
    pub const MAX_ITERATIONS: &str = env_name!("MAX_ITERATIONS");
    /// 工具调用循环哨兵：连续 identical 调用达该次数注入警告（默认 2；0 = 不警告）
    pub const TOOL_LOOP_WARN: &str = env_name!("TOOL_LOOP_WARN");
    /// 工具调用循环哨兵：连续 identical 调用达该次数结束 turn（默认 3；0 = 关闭哨兵）
    pub const TOOL_LOOP_BREAK: &str = env_name!("TOOL_LOOP_BREAK");
    pub const ENABLE_SUB_AGENTS: &str = env_name!("ENABLE_SUB_AGENTS");

    /// Thinking configuration
    pub const THINKING: &str = env_name!("THINKING");
    pub const THINKING_BUDGET: &str = env_name!("THINKING_BUDGET");
    /// Reasoning effort for `OpenAI` o1/o3 models (low/medium/high)
    pub const THINKING_EFFORT: &str = env_name!("THINKING_EFFORT");

    /// Logging configuration
    pub const LOG_DIR: &str = env_name!("LOG_DIR");

    /// Skill folders (comma-separated paths)
    pub const SKILL_FOLDERS: &str = env_name!("SKILL_FOLDERS");
    /// Skill directory scan depth below each skill root (default: 1)
    pub const SKILL_SCAN_DEPTH: &str = env_name!("SKILL_SCAN_DEPTH");

    /// Auto-approve level for tool permissions (safe | caution | dangerous)
    pub const AUTO_APPROVE: &str = env_name!("AUTO_APPROVE");

    /// Socket auth password hash (blake3 hex; ws/wss transports only)
    pub const SOCKET_AUTH_HASH: &str = env_name!("SOCKET_AUTH_HASH");

    /// Context window size for the model (e.g., 131072, 200000, 128k, 200k)
    pub const CONTEXT_WINDOW: &str = env_name!("CONTEXT_WINDOW");
    /// Default model name to activate for new sessions
    pub const DEFAULT_MODEL: &str = env_name!("DEFAULT_MODEL");
    /// Compaction threshold as a ratio of the context window (0.0–1.0, default: 0.8)
    pub const COMPACTOR_RATIO: &str = env_name!("COMPACTOR_RATIO");
    /// Maximum number of checkpoints to retain per session (default: 5)
    pub const MAX_CHECKPOINTS: &str = env_name!("MAX_CHECKPOINTS");
    /// Sessions are retained for this many days before gc collects them (default: 90)
    pub const GC_RETENTION_DAYS: &str = env_name!("GC_RETENTION_DAYS");
    /// Run gc automatically in the daemon (default: false)
    pub const GC_AUTO: &str = env_name!("GC_AUTO");
    /// Tool blocklist (comma-separated regex patterns)
    pub const TOOL_BLOCKLIST: &str = env_name!("TOOL_BLOCKLIST");
    /// Maximum tool output length in bytes (default `30_000`)
    pub const MAX_TOOL_OUTPUT_LENGTH: &str = env_name!("MAX_TOOL_OUTPUT_LENGTH");
    /// Path to a configuration file to use instead of the default
    pub const CONFIG: &str = env_name!("CONFIG");

    // NOTE: General-purpose environment variables injected at startup, overriding host values. Keys are used verbatim and do not require the [`crate::ENV_PREFIX`] prefix.

    /// Serper.dev API key (optional, no prefix)
    pub const SERPER_API_KEY: &str = "SERPER_API_KEY";
    /// Brave Search API key (optional, no prefix)
    pub const BRAVE_API_KEY: &str = "BRAVE_API_KEY";
    /// `SearXNG` instance base URL (optional, no prefix)
    pub const SEARXNG_URL: &str = "SEARXNG_URL";
    /// Kimi Search API key (optional, no prefix)
    pub const KIMI_AGENT_API_KEY: &str = "KIMI_AGENT_API_KEY";
    /// Kimi Search endpoint override (optional, no prefix). Defaults to the built-in endpoint if unset.
    pub const KIMI_SEARCH_ENDPOINT: &str = "KIMI_SEARCH_ENDPOINT";
    pub const LOG_LEVEL: &str = "RUST_LOG"; // Standard env var, no prefix
}

fn validate_env_entry(name: &str, value: &str) -> std::result::Result<(), KernelError> {
    if name.is_empty() || name.contains(['=', '\0']) {
        return Err(KernelError::config(format!(
            "Invalid environment variable name: {name:?}"
        )));
    }
    if value.contains('\0') {
        return Err(KernelError::config(format!(
            "Environment variable {name:?} contains a NUL byte"
        )));
    }
    Ok(())
}

/// Provider API dialect
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum ModelProvider {
    #[default]
    OpenAI,
    Anthropic,
    /// `OpenAI` Responses API (`/v1/responses`), for GPT-5 / o-series reasoning models
    #[serde(rename = "openai_response")]
    OpenAIResponse,
    /// Google Gemini native API (`generateContent` / `streamGenerateContent`)
    Gemini,
}

impl ModelProvider {
    // Standard non-prefixed provider-specific env vars removed.
    // Only YOMI_* prefixed variables are supported.
}

impl std::str::FromStr for ModelProvider {
    type Err = String;

    #[inline]
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        // Fast path: lowercase comparison without allocation
        match s.as_bytes() {
            b"openai" | b"OPENAI" | b"OpenAI" => Ok(Self::OpenAI),
            b"anthropic" | b"ANTHROPIC" | b"Anthropic" => Ok(Self::Anthropic),
            b"openai_response" | b"openai-response" => Ok(Self::OpenAIResponse),
            b"gemini" | b"GEMINI" | b"Gemini" => Ok(Self::Gemini),
            _ => {
                // Slow path: lowercase and compare
                match s.to_lowercase().as_str() {
                    "openai" => Ok(Self::OpenAI),
                    "anthropic" => Ok(Self::Anthropic),
                    "openai_response" | "openai-response" => Ok(Self::OpenAIResponse),
                    "gemini" => Ok(Self::Gemini),
                    _ => Err(format!("Unknown provider: {s}")),
                }
            }
        }
    }
}

impl std::fmt::Display for ModelProvider {
    #[inline]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OpenAI => f.write_str("openai"),
            Self::Anthropic => f.write_str("anthropic"),
            Self::OpenAIResponse => f.write_str("openai_response"),
            Self::Gemini => f.write_str("gemini"),
        }
    }
}

/// Feature flags for experimental capabilities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct FeaturesConfig {
    /// Enable all features unless a feature is explicitly overridden.
    pub all: bool,
    /// Generate a session title with a model, once, while the session still has
    /// no title (existing titles are never regenerated or overwritten).
    pub update_session_title: Option<bool>,
    /// Expose the cron tool to agents (create/list/update/delete/trigger jobs).
    pub cron_tool: Option<bool>,
    /// Teach agents the `<yomi_attachments>` syntax for attaching files to
    /// replies (channels deliver the files, the app shows clickable items).
    /// Unlike the experimental flags above this is **on by default** and
    /// ignores `all`; set `false` to disable. Attachments already declared
    /// in history still surface when disabled — the flag only gates what
    /// agents are taught.
    pub attachments: Option<bool>,
    /// 注册 `set_cwd` 工具（显式切换会话工作目录，shell 与文件工具的
    /// 相对路径跟随当前值）。**不跟随 `all`，必须显式置 `true` 开启**
    /// （默认关）；未开启时工具不注册、锚点注入也不发生，行为与没有
    /// 该工具完全一致。
    pub set_cwd: Option<bool>,
}

impl FeaturesConfig {
    #[must_use]
    pub fn update_session_title_enabled(&self) -> bool {
        self.update_session_title.unwrap_or(self.all)
    }

    #[must_use]
    pub fn cron_tool_enabled(&self) -> bool {
        self.cron_tool.unwrap_or(self.all)
    }

    #[must_use]
    pub fn attachments_enabled(&self) -> bool {
        self.attachments.unwrap_or(true)
    }

    /// `set_cwd` 开关：默认关，且不受 `all` 影响——必须显式开启。
    #[must_use]
    pub fn set_cwd_enabled(&self) -> bool {
        self.set_cwd.unwrap_or(false)
    }
}

/// Configuration for lightweight model-backed tasks.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct TasksConfig {
    /// Model key used for lightweight tasks. Falls back to the session model when absent.
    pub fast_model: Option<String>,
}

/// Garbage-collection policy for expired session resources (`[gc]` section).
///
/// These are *policy* settings: what to collect and, for the daemon, how
/// often. Whether a run actually deletes (`dry_run`) is a per-invocation
/// flag and deliberately not configurable here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct GcConfig {
    /// Sessions are retained for this many days after their last update
    /// before gc collects them (min 1)
    pub retention_days: i64,
    /// Skip pinned sessions
    pub keep_pinned: bool,
    /// Sweep orphan files whose session no longer exists in the DB
    pub sweep_orphans: bool,
    /// Run `VACUUM` + WAL truncate after deletion
    pub vacuum: bool,
    /// Run gc automatically in the daemon (opt-in; performs real deletions).
    /// The daemon's gc loop re-reads this each round, so turning it on or off
    /// applies without a restart; a round runs once at startup and then every
    /// day at local midnight.
    pub auto: bool,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            retention_days: 90,
            keep_pinned: true,
            sweep_orphans: true,
            vacuum: false,
            auto: false,
        }
    }
}

/// Card render limits for IM channel status/reply cards
/// (`[channel_card]` section).
///
/// Every knob is `Option` — unset fields fall back to the built-in
/// defaults, so a partial section stays forward-compatible. Limits are
/// resolved at render time from the live config snapshot, so `yomi daemon
/// reload` applies them without a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct ChannelCardConfig {
    /// Live status card: per-segment text cap in chars (default 2400).
    /// The final card's process-panel narrations share the same cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_text_max_chars: Option<usize>,
    /// Live status card: whole-card serialized byte budget (default 24000).
    /// Oldest body elements drop until the card fits — the budget guards
    /// the platform payload cap, which fails every PATCH when exceeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_card_max_bytes: Option<usize>,
    /// Final reply card: total body-text byte budget (default 28000).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_text_max_bytes: Option<usize>,
}

/// Editable kernel configuration and its effective startup representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelConfig {
    pub content: String,
    pub path: String,
    pub full_config: String,
}

/// Complete yomi configuration from environment
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
#[schemars(title = "Yomi Config")]
pub struct Config {
    /// Agent behavior settings
    pub agent: AgentConfig,
    /// General-purpose environment variables injected at startup, overriding
    /// host values.
    /// Keys are used verbatim and do not require the [`crate::ENV_PREFIX`] prefix.
    pub env: BTreeMap<String, String>,
    /// Lightweight model-backed task settings
    pub tasks: TasksConfig,
    /// Default auto-approve level for tool permissions (safe | caution | dangerous)
    pub auto_approve: Level,
    /// Data directory for sessions, logs, databases, etc. (default `~/.yomi`)
    pub data_dir: PathBuf,
    /// Log directory (default `<data_dir>/logs`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<PathBuf>,
    /// Skill 目录列表，按优先级从低到高排列（同名 skill 由靠后的目录胜出）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_folders: Option<Vec<String>>,
    /// Skill 目录扫描深度（相对各 skill 根目录向下深入的目录层数，默认 1：
    /// 只索引顶层 `<name>/SKILL.md`；设为 2 可同时索引 `<分组>/<name>/SKILL.md`）。
    /// 0 会让索引为空，`finalize()` 将其钳制回 1 并告警。
    /// `YOMI_SKILL_SCAN_DEPTH` overrides.
    #[schemars(range(min = 1))]
    pub skill_scan_depth: usize,
    /// Experimental feature flags
    pub features: FeaturesConfig,
    /// Maximum number of checkpoints to retain per session (default: 5)
    pub max_checkpoints: usize,
    /// Garbage-collection policy for expired session resources
    pub gc: GcConfig,
    /// Card render limits for IM channel status/reply cards
    pub channel_card: ChannelCardConfig,
    /// Socket auth password hash (`blake3:<hex>`), enforced on ws/wss
    /// transports only; unix sockets rely on filesystem permissions.
    /// `YOMI_SOCKET_AUTH_HASH` overrides. None = no auth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_auth_hash: Option<String>,
    /// External platform channels (Telegram, Feishu, etc.)
    #[serde(default)]
    pub channels: Vec<crate::channels::ChannelConfig>,
    /// Multi-model configuration array (TOML: `[[models]]`), at least one element
    #[serde(default)]
    pub models: Vec<ModelConfig>,
}

impl Default for Config {
    fn default() -> Self {
        let data_dir = expand_tilde(DEFAULT_DATA_DIR);
        Self {
            agent: AgentConfig::default(),
            env: BTreeMap::new(),
            tasks: TasksConfig::default(),
            auto_approve: Level::default(),
            data_dir,
            log_dir: None,
            skill_folders: None,
            skill_scan_depth: crate::skill::DEFAULT_SKILL_SCAN_DEPTH,
            features: FeaturesConfig::default(),
            max_checkpoints: 5,
            gc: GcConfig::default(),
            channel_card: ChannelCardConfig::default(),
            socket_auth_hash: None,
            channels: Vec::new(),
            models: vec![ModelConfig::default()],
        }
    }
}

impl Config {
    /// Load configuration from environment variables
    pub fn from_env() -> Self {
        let mut config = Self::default();
        config.load_from_env();
        config
    }

    /// Load configuration from file (without env overrides).
    /// Call `apply_env_overrides()` after this if needed.
    pub fn from_file(path: &PathBuf) -> std::result::Result<Self, KernelError> {
        let content = std::fs::read_to_string(path)?;
        let config: Self = toml::from_str(&content)?;
        Ok(config)
    }

    /// Discover the first existing config file in standard locations.
    ///
    /// Search order:
    /// 1. `YOMI_CONFIG` environment variable
    /// 2. `~/.yomi/config.toml`
    pub fn discover_file() -> Option<PathBuf> {
        if let Some(config_path) = env_var(env_names::CONFIG).map(PathBuf::from) {
            if config_path.exists() {
                return Some(config_path);
            }
        }
        let default_path = expand_tilde(DEFAULT_DATA_DIR).join("config.toml");
        default_path.exists().then_some(default_path)
    }

    /// Path used for config reads and writes, including a non-existent target.
    pub fn write_path() -> PathBuf {
        env_var(env_names::CONFIG).map_or_else(
            || expand_tilde(DEFAULT_DATA_DIR).join("config.toml"),
            PathBuf::from,
        )
    }

    /// Read the editable config plus the effective startup config.
    pub fn get_kernel_config() -> std::result::Result<KernelConfig, KernelError> {
        Self::get_kernel_config_from(&Self::write_path())
    }

    pub fn get_kernel_config_from(path: &Path) -> std::result::Result<KernelConfig, KernelError> {
        let content = if path.exists() {
            std::fs::read_to_string(path)?
        } else {
            String::new()
        };

        let full_config = match parse_effective_config(&content) {
            Ok(effective) => toml::to_string_pretty(&redact_effective_config(effective))
                .map_err(|e| KernelError::serde(format!("Failed to serialize config: {e}")))?,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "editable config is invalid");
                String::new()
            }
        };

        Ok(KernelConfig {
            content,
            path: path.to_string_lossy().into_owned(),
            full_config,
        })
    }

    /// Validate and atomically replace the editable config file.
    pub fn set_kernel_config(content: &str) -> std::result::Result<(), KernelError> {
        Self::set_kernel_config_at(&Self::write_path(), content)
    }

    pub fn set_kernel_config_at(
        path: &Path,
        content: &str,
    ) -> std::result::Result<(), KernelError> {
        validate_editable_config(content)?;

        atomic_write_config(path, content)?;
        Ok(())
    }

    fn validate_env_entries(&self) -> std::result::Result<(), KernelError> {
        for (name, value) in &self.env {
            validate_env_entry(name, value)?;
        }
        Ok(())
    }

    /// Inject configured environment variables into the host process.
    ///
    /// Configured values override any existing host variables, and values
    /// previously injected by Yomi are updated when the configuration
    /// changes. Overriding is one-way: the previous host value cannot be
    /// restored. Removed `[env]` entries keep their last injected value in
    /// this process until it exits; daemon children explicitly remove
    /// tracked injected variables before starting so they reload the
    /// current configuration.
    pub fn inject_env(&self) -> std::result::Result<(), KernelError> {
        self.validate_env_entries()?;
        let mut injected = INJECTED_ENV
            .get_or_init(|| Mutex::new(BTreeMap::new()))
            .lock()
            .map_err(|error| KernelError::config(format!("injected env lock poisoned: {error}")))?;
        for (name, value) in &self.env {
            std::env::set_var(name, value);
            injected.insert(name.clone(), value.clone());
        }
        Ok(())
    }

    /// Names of environment values previously installed by `inject_env`.
    /// Daemon process spawners remove these from the child environment so the
    /// replacement reloads the current `[env]` section itself.
    pub fn injected_env_names() -> Vec<String> {
        INJECTED_ENV
            .get()
            .and_then(|injected| injected.lock().ok())
            .map(|injected| injected.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Remove environment values previously installed by `inject_env`.
    /// This is used before restarting an in-process daemon so the replacement
    /// reloads `[env]` values from the saved config.
    pub fn clear_injected_env() {
        let Some(injected) = INJECTED_ENV.get() else {
            return;
        };
        let Ok(mut injected) = injected.lock() else {
            return;
        };
        for (name, value) in std::mem::take(&mut *injected) {
            if std::env::var(&name).ok().as_deref() == Some(value.as_str()) {
                std::env::remove_var(name);
            }
        }
    }

    /// Apply environment variable overrides to this config
    pub fn apply_env_overrides(&mut self) {
        self.load_from_env();
    }

    /// Get model configuration for the current default model.
    /// Returns `None` if `finalize()` has not been called or the default model is missing.
    #[inline]
    pub fn model(&self) -> Option<&ModelConfig> {
        self.models
            .iter()
            .find(|m| m.name == self.agent.default_model)
    }

    /// Finalize configuration by computing and filling in default values.
    /// Call this after all configuration sources are loaded.
    pub fn finalize(&mut self) {
        // Expand ~ in data_dir if not already done
        self.data_dir = expand_tilde(self.data_dir.to_string_lossy());

        // Fill log_dir default if not set
        if self.log_dir.is_none() {
            self.log_dir = Some(self.data_dir.join("logs"));
        }

        // Fill skill_folders default if not set
        if self.skill_folders.is_none() {
            self.skill_folders = Some(
                default_skill_folders(&self.data_dir)
                    .into_iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect(),
            );
        }

        // `skill_scan_depth = 0`（手滑或脚本拼出的 env）会让 skill 索引静默
        // 清空——钳制回 1 并给出告警，而不是让用户面对空索引无线索。
        if self.skill_scan_depth == 0 {
            tracing::warn!(
                "skill_scan_depth = 0 indexes no skills at all; clamping to {}",
                crate::skill::DEFAULT_SKILL_SCAN_DEPTH
            );
            self.skill_scan_depth = crate::skill::DEFAULT_SKILL_SCAN_DEPTH;
        }

        // Ensure models array is non-empty (use default model if empty)
        if self.models.is_empty() {
            self.models.push(ModelConfig::default());
        }

        // Ensure default_model points to a valid model in the array
        if !self
            .models
            .iter()
            .any(|m| m.name == self.agent.default_model)
        {
            tracing::warn!(
                "default_model '{}' not found in [[models]]; falling back to '{}'",
                self.agent.default_model,
                self.models[0].name
            );
            self.agent.default_model = self.models[0].name.clone();
        }
    }

    /// Validate configuration after file and environment overrides are applied.
    ///
    /// 这是唯一的校验门：启动（`init_kernel`）、reload、写盘
    /// （`validate_editable_config`）都走到这里，所以重名 `[[models]]` 之类
    /// 的规则只写一次——分开写会出现「启动放行、reload 报错」的两套标准。
    pub fn validate(&self) -> std::result::Result<(), KernelError> {
        self.validate_unique_model_names()?;
        crate::prompt::template::validate(&self.agent.system_prompt)
            .map_err(|e| KernelError::config(format!("agent.system_prompt: {e}")))?;
        let compactor = &self.agent.compactor;
        if !(compactor.threshold_ratio.is_finite()
            && 0.0 < compactor.threshold_ratio
            && compactor.threshold_ratio <= 1.0)
        {
            return Err(KernelError::config(format!(
                "agent.compactor.threshold_ratio must be finite and in (0, 1], got {}",
                compactor.threshold_ratio
            )));
        }
        if self.gc.retention_days < 1 {
            return Err(KernelError::config(format!(
                "gc.retention_days must be at least 1, got {}",
                self.gc.retention_days
            )));
        }

        for model in &self.models {
            if model.context_window == 0 {
                return Err(KernelError::config(format!(
                    "models.{}.context_window must be greater than 0",
                    model.name
                )));
            }
            if model.max_tokens == Some(0) {
                return Err(KernelError::config(format!(
                    "models.{}.max_tokens must be greater than 0 when set",
                    model.name
                )));
            }
        }
        Ok(())
    }

    /// `[[models]]` 的 `name` 必须唯一：重名会被运行期模型表静默覆盖
    /// （`name` 缺省就是 `default`，写两条不带 name 的模型即撞车）。
    fn validate_unique_model_names(&self) -> std::result::Result<(), KernelError> {
        let mut names = std::collections::HashSet::new();
        if self.models.iter().any(|model| !names.insert(&model.name)) {
            return Err(KernelError::config(
                "Invalid config: duplicate model name in [[models]]",
            ));
        }
        Ok(())
    }

    /// Get the log directory (defaults to `data_dir/logs`)
    pub fn log_dir(&self) -> PathBuf {
        self.log_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("logs"))
    }

    /// Get the skill folders.
    ///
    /// # Panics
    /// Panics if `finalize` was not called (`skill_folders` is `None`).
    pub fn skill_folders(&self) -> &[String] {
        self.skill_folders
            .as_ref()
            .expect("Config::finalize must be called before using skill_folders")
    }

    /// Internal: Load all environment variables into config
    fn load_from_env(&mut self) {
        // Ensure models is non-empty before accessing entries
        if self.models.is_empty() {
            tracing::warn!(
                "Config `models` array is empty — adding a default model. \
                 Please update your config.toml to use the `[[models]]` array format."
            );
            self.models.push(ModelConfig::default());
        }

        // Default model name override — applied first so the single-model env vars
        // below target the correct entry.
        if let Some(key) = env_var(env_names::DEFAULT_MODEL) {
            self.agent.default_model = key;
        }

        // Model-related env vars are collected into a new `from_env` entry
        // instead of mutating an existing model in the array.
        let mut env_model = ModelConfig {
            name: "from_env".to_string(),
            ..ModelConfig::default()
        };
        let mut has_env_model = false;

        // Provider selection (may affect subsequent provider-specific lookups)
        if let Some(provider) = env_var(env_names::PROVIDER) {
            if let Ok(p) = provider.parse() {
                env_model.provider = p;
                has_env_model = true;
            }
        }

        // API Key: only YOMI_ prefixed generic variable is supported
        if let Some(key) = env_var(env_names::API_KEY) {
            env_model.api_key = key;
            has_env_model = true;
        }

        // Model: only YOMI_ prefixed generic variable is supported
        if let Some(model) = env_var(env_names::MODEL) {
            env_model.model_id = model;
            has_env_model = true;
        }

        // Endpoint: only YOMI_ prefixed generic variable is supported
        if let Some(endpoint) = env_var(env_names::API_BASE) {
            env_model.endpoint = endpoint;
            has_env_model = true;
        }

        // Numeric settings
        // Max tokens (supports formats like "4096", "4k", "8k")
        if let Some(max_tokens) = env_var(env_names::MAX_TOKENS) {
            if let Some(tokens) = parse_number_with_unit(&max_tokens) {
                env_model.max_tokens = Some(tokens);
                has_env_model = true;
            }
        }
        if let Some(temp) = env_parse::<f32>(env_names::TEMPERATURE) {
            env_model.temperature = Some(temp);
            has_env_model = true;
        }

        // Boolean / thinking settings
        if let Some(budget) = env_parse::<u32>(env_names::THINKING_BUDGET) {
            env_model.thinking.budget_tokens = budget;
            has_env_model = true;
        }
        if let Some(enabled) = env_bool_opt(env_names::THINKING) {
            env_model.thinking.enabled = enabled;
            has_env_model = true;
        }
        if let Some(effort) = env_var(env_names::THINKING_EFFORT) {
            env_model.thinking.effort = Some(effort);
            has_env_model = true;
        }

        // Context window size (supports formats like "131072", "128k", "200k", "200000")
        if let Some(context_window) = env_var(env_names::CONTEXT_WINDOW) {
            if let Some(tokens) = parse_number_with_unit(&context_window) {
                env_model.context_window = tokens;
                has_env_model = true;
            }
        }

        // Only push the env-derived model when at least one relevant env var was set.
        if has_env_model {
            // Replace any pre-existing entry with the same name to avoid duplicates.
            self.models.retain(|m| m.name != "from_env");
            self.models.push(env_model);
        }

        // Non-model agent / system settings

        if let Some(iters) = env_parse::<usize>(env_names::MAX_ITERATIONS) {
            self.agent.max_iterations = iters;
        }

        // Tool-call loop guard thresholds (consecutive identical calls)
        if let Some(n) = env_parse::<usize>(env_names::TOOL_LOOP_WARN) {
            self.agent.tool_loop_warn_threshold = n;
        }
        if let Some(n) = env_parse::<usize>(env_names::TOOL_LOOP_BREAK) {
            self.agent.tool_loop_break_threshold = n;
        }

        // Enable sub-agents (default true unless explicitly set to "false")
        if let Some(val) = env_var(env_names::ENABLE_SUB_AGENTS) {
            self.agent.enable_subagent = val != "false";
        }

        // Data directory (expands ~ to home)
        if let Some(dir) = env_var(env_names::DATA_DIR) {
            self.data_dir = expand_tilde(dir);
        }

        // Log directory (expands ~ to home, defaults to data_dir/logs)
        if let Some(dir) = env_var(env_names::LOG_DIR) {
            self.log_dir = Some(expand_tilde(dir));
        }

        // Skill folders (comma-separated)
        if let Some(folders) = env_var(env_names::SKILL_FOLDERS) {
            self.skill_folders = Some(folders.split(',').map(String::from).collect());
        }

        // Skill directory scan depth below each skill root
        if let Some(depth) = env_parse::<usize>(env_names::SKILL_SCAN_DEPTH) {
            self.skill_scan_depth = depth;
        }

        // Auto-approve level (safe | caution | dangerous)
        if let Some(level) = env_var(env_names::AUTO_APPROVE) {
            if let Ok(l) = Level::from_str(&level) {
                self.auto_approve = l;
            }
        }

        // Compactor threshold ratio; validated after all overrides are applied.
        if let Some(ratio) = env_parse::<f32>(env_names::COMPACTOR_RATIO) {
            self.agent.compactor.threshold_ratio = ratio;
        }

        // Maximum checkpoints per session
        if let Some(max) = env_parse::<usize>(env_names::MAX_CHECKPOINTS) {
            self.max_checkpoints = max;
        }

        // GC policy
        if let Some(days) = env_parse::<i64>(env_names::GC_RETENTION_DAYS) {
            self.gc.retention_days = days;
        }
        if let Some(auto) = env_bool_opt(env_names::GC_AUTO) {
            self.gc.auto = auto;
        }

        // Socket auth password hash (ws/wss transports)
        if let Some(hash) = env_var(env_names::SOCKET_AUTH_HASH) {
            self.socket_auth_hash = Some(hash);
        }

        // Tool blocklist (comma-separated regex patterns)
        if let Some(list) = env_var(env_names::TOOL_BLOCKLIST) {
            self.agent.tool_blocklist = list
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }

        // Maximum tool output length
        if let Some(max_len) = env_parse::<usize>(env_names::MAX_TOOL_OUTPUT_LENGTH) {
            self.agent.max_tool_output_length = max_len;
        }
    }

    /// Get the API key for the current default model
    #[inline]
    pub fn api_key(&self) -> &str {
        self.model().map(|m| m.api_key.as_str()).unwrap_or_default()
    }

    /// Check if API key is configured for the default model
    #[inline]
    pub fn has_api_key(&self) -> bool {
        self.model().is_some_and(|m| !m.api_key.is_empty())
    }

    /// Set the data directory
    #[must_use]
    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.data_dir = data_dir;
        self
    }
}

fn redact_effective_config(mut config: Config) -> Config {
    config.env.values_mut().for_each(|value| value.clear());
    config.socket_auth_hash = None;
    for model in &mut config.models {
        model.api_key.clear();
        for (name, value) in &mut model.headers {
            let normalized = name.to_ascii_lowercase();
            if normalized.contains("authorization")
                || normalized.contains("api-key")
                || normalized.contains("api_key")
                || normalized.contains("token")
                || normalized.contains("secret")
            {
                value.clear();
            }
        }
    }
    for channel in &mut config.channels {
        match &mut channel.platform {
            crate::channels::PlatformConfig::Telegram { token } => token.clear(),
            crate::channels::PlatformConfig::Feishu { app_secret, .. } => app_secret.clear(),
            crate::channels::PlatformConfig::Weixin { bot_token, .. } => bot_token.clear(),
        }
    }
    config
}

pub(crate) fn parse_effective_config(content: &str) -> std::result::Result<Config, KernelError> {
    let mut config = if content.is_empty() {
        Config::default()
    } else {
        toml::from_str(content).map_err(|e| KernelError::config(format!("Invalid TOML: {e}")))?
    };
    config.validate_env_entries()?;
    config.apply_env_overrides();
    config.finalize();
    config.validate()?;
    Ok(config)
}

/// 写盘前校验：先过 [`Config::validate`]（重名 `[[models]]` 等规则就在那里，
/// 报错顺序与启动路径一致），再额外要求 `default_model` 指向真实模型——
/// 启动路径有 `finalize` 兜底改写，写盘路径不该悄悄替用户改值。
fn validate_editable_config(content: &str) -> std::result::Result<(), KernelError> {
    let config: Config =
        toml::from_str(content).map_err(|e| KernelError::config(format!("Invalid TOML: {e}")))?;

    config.validate_env_entries()?;
    config.validate()?;

    if !config.models.is_empty()
        && !config
            .models
            .iter()
            .any(|model| model.name == config.agent.default_model)
    {
        return Err(KernelError::config(
            "Invalid config: agent.default_model must match a [[models]] name",
        ));
    }

    Ok(())
}

fn resolve_config_write_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    for _ in 0..40 {
        let metadata = match std::fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(target),
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_symlink() {
            return Ok(target);
        }

        let link = std::fs::read_link(&target)?;
        target = if link.is_absolute() {
            link
        } else {
            target.parent().unwrap_or_else(|| Path::new(".")).join(link)
        };
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "too many symbolic links in config path",
    ))
}

fn atomic_write_config(path: &Path, content: &str) -> std::io::Result<()> {
    let path = resolve_config_write_target(path)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let existing_permissions = std::fs::metadata(&path)
        .ok()
        .map(|metadata| metadata.permissions());
    let mut temp_file = tempfile::NamedTempFile::new_in(parent)?;
    temp_file.write_all(content.as_bytes())?;
    if let Some(permissions) = existing_permissions {
        temp_file.as_file().set_permissions(permissions)?;
    }
    temp_file.as_file().sync_all()?;
    temp_file.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

/// 进程级 env（`YOMI_CONFIG`、注入式 env 注册表等）的测试互斥锁：
/// config / channels / server 各测试组都会临时改进程 env，并行
/// `cargo test` 下必须共用同一把锁，否则组间互踩（真实出现过的
/// flake——两组各持一把私有锁等于没锁）。
#[cfg(test)]
pub(crate) static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 取进程 env 测试锁（毒化容忍）：某个 env 测试 panic 不该把锁毒化、
/// 让其余十几把不相干的测试连环 `PoisonError`——panic 的测试自己已经
/// 红了，后来者按自身断言成败即可。
#[cfg(test)]
pub(crate) fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 测试用 env RAII guard：drop 时恢复旧值（原本不存在则删除）——
/// 断言 panic 也不会把脏 env 泄漏给后续测试。与 [`env_test_lock`]
/// 搭配使用（guard 管清理，锁管互斥）。
#[cfg(test)]
pub(crate) struct EnvGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl EnvGuard {
    pub(crate) fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, prev }
    }

    /// 删除变量（drop 时恢复原值）——用于隔离宿主环境泄漏进测试
    /// 进程的 env（如 daemon 导出的 `YOMI_DATA_DIR`）。
    pub(crate) fn remove(key: &'static str) -> Self {
        let prev = std::env::var_os(key);
        std::env::remove_var(key);
        Self { key, prev }
    }
}

#[cfg(test)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(prev) => std::env::set_var(self.key, prev),
            None => std::env::remove_var(self.key),
        }
    }
}

#[cfg(test)]
#[path = "config_test.rs"]
mod tests;
