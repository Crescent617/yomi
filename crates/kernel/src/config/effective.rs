//! 运行期生效配置：配置文件派生的消费侧快照（配置热更）。
//!
//! 三条契约：
//!
//! 1. **盘是意图**。配置文件是用户的文档；daemon 任何失败路径都不改它，
//!    只记录「已生效的是什么、盘上有哪些差异、上次失败为什么」。
//! 2. **内存是已生效**。`ConfigStore` 持有最近一次成功应用后的派生快照
//!    （[`Snapshot`]）。工作单元（一次 agent run、一条频道消息、一轮 GC）
//!    在开始时取一次快照、生命周期内不变——所以热更的语义是「下一个工作
//!    单元生效」，不是「此刻正在跑的东西中途换参数」。
//! 3. **分类只有两类**。值类（能重新派生的全部字段）重新派生后直接换快照；
//!    资源类（进程内已构建、无法原地重建的东西）才需要整机重启，reload 明确
//!    拒绝并列名。新增配置字段默认落进值类，不需要谁去登记——这正是它相对
//!    「逐字段分类表」的地方：分类表会随字段增长，这里不会。

use super::{parse_effective_config, Config};
use crate::agent::AgentConfig;
use crate::provider::ModelConfig;
use crate::types::Result;

use arc_swap::ArcSwap;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 一次 reload 之后运行期真正使用的那份配置。
///
/// `file` 是解析后的文件值（意图侧，diff 与展示用）；其余字段是消费侧真正
/// 读的派生值。两者分开命名，不靠 `Deref` 混在一起——读代码的人不该需要
/// 记住哪个字段走派生、哪个走原文。
pub struct Snapshot {
    /// 解析 + env overrides + finalize 之后的文件配置（意图侧）。
    pub file: Config,
    /// 派生后的 agent 配置（`system_prompt` 保留模板原文、spawn 时渲染，feature 开关已拍平）。
    pub agent: AgentConfig,
    /// 模型注册表（按 name 有序）。
    pub models: Arc<BTreeMap<String, ModelConfig>>,
    pub tasks: super::TasksConfig,
    pub gc: super::GcConfig,
    pub auto_approve: super::Level,
    pub update_session_title: bool,
}

/// 从文件配置派生运行期快照（纯计算 + 一次 env 无关的渲染）。
///
/// `config` 必须是 [`parse_effective_config`] 的产物（env overrides +
/// finalize + validate 都已做过）：重名模型、越界参数在解析阶段就被拒了，
/// 这里不再重复校验——校验只有一道门，所以这里没有失败路径。
pub async fn derive(config: &Config) -> Snapshot {
    let agent = crate::build_agent_config(config).await;

    let models: BTreeMap<String, ModelConfig> = config
        .models
        .iter()
        .map(|model| (model.name.clone(), model.clone()))
        .collect();
    Snapshot {
        file: config.clone(),
        agent,
        models: Arc::new(models),
        tasks: config.tasks.clone(),
        gc: config.gc.clone(),
        auto_approve: config.auto_approve,
        update_session_title: config.features.update_session_title_enabled(),
    }
}

/// 一次 reload 的差异分类。
///
/// `restart_only` = 进程内已构建、无法原地重建的输入；`hot` = 其余全部
/// 值类差异（重新派生即生效）。新增 `Config` 字段会让 [`diff`] 的穷尽解构
/// 编译失败，强制作者当场决定归哪一类——默认写进 `hot`，只有真的是资源才
/// 落 `restart_only`。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Diff {
    pub restart_only: Vec<&'static str>,
    pub hot: Vec<&'static str>,
}

impl Diff {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.restart_only.is_empty() && self.hot.is_empty()
    }
}

/// 两个文件配置的差异，一次解构分完两类。
#[must_use]
pub fn diff(old: &Config, new: &Config) -> Diff {
    let Config {
        agent: old_agent,
        env: old_env,
        tasks: old_tasks,
        auto_approve: old_auto_approve,
        data_dir: old_data_dir,
        log_dir: old_log_dir,
        skill_folders: old_skill_folders,
        skill_scan_depth: old_skill_scan_depth,
        features: old_features,
        max_checkpoints: old_max_checkpoints,
        gc: old_gc,
        socket_auth_hash: old_socket_auth_hash,
        channels: old_channels,
        models: old_models,
        channel_card: old_channel_card,
    } = old;
    let Config {
        agent: new_agent,
        env: new_env,
        tasks: new_tasks,
        auto_approve: new_auto_approve,
        data_dir: new_data_dir,
        log_dir: new_log_dir,
        skill_folders: new_skill_folders,
        skill_scan_depth: new_skill_scan_depth,
        features: new_features,
        max_checkpoints: new_max_checkpoints,
        gc: new_gc,
        socket_auth_hash: new_socket_auth_hash,
        channels: new_channels,
        models: new_models,
        channel_card: new_channel_card,
    } = new;

    let mut result = Diff::default();

    // 资源类：进程内已经构建，只能重启。`[env]` 也在其中——`inject_env` 走
    // `std::env::set_var`，删掉的项在进程内无法回滚。
    if old_data_dir != new_data_dir {
        result.restart_only.push("data_dir");
    }
    if old_log_dir != new_log_dir {
        result.restart_only.push("log_dir");
    }
    if old_socket_auth_hash != new_socket_auth_hash {
        result.restart_only.push("socket_auth_hash");
    }
    if old_env != new_env {
        result.restart_only.push("env");
    }
    if old_skill_folders != new_skill_folders {
        result.restart_only.push("skill_folders");
    }
    if old_skill_scan_depth != new_skill_scan_depth {
        result.restart_only.push("skill_scan_depth");
    }
    // 检查点存储按它构造（`FilesystemCheckpointStore` 把上限存成字段，
    // 每次写入凭它裁剪 manifest），启动后再改只能重启。
    if old_max_checkpoints != new_max_checkpoints {
        result.restart_only.push("max_checkpoints");
    }

    // 值类：重新派生后换快照。
    if old_agent != new_agent {
        result.hot.push("agent");
    }
    if old_tasks != new_tasks {
        result.hot.push("tasks");
    }
    if old_auto_approve != new_auto_approve {
        result.hot.push("auto_approve");
    }
    if old_features != new_features {
        result.hot.push("features");
    }
    if old_gc != new_gc {
        result.hot.push("gc");
    }
    // `[channel_card]` 渲染上限每次渲染从活快照现读（obs 卡与回复卡同一
    // 解析入口），改配置 reload 后下一张卡生效，不需要重启。
    if old_channel_card != new_channel_card {
        result.hot.push("channel_card");
    }
    if old_channels != new_channels {
        result.hot.push("channels");
    }
    if old_models != new_models {
        result.hot.push("models");
    }

    result
}

/// 测试用最小 store：给定模型表与默认模型，不读盘、不派生。
#[cfg(test)]
pub(crate) fn test_store(
    models: Arc<BTreeMap<String, ModelConfig>>,
    default_model: &str,
) -> ConfigStore {
    test_store_snapshot(Config::default(), models, default_model.to_string())
}

/// 测试用 store：自定义文件配置（如 `[channel_card]` 段），不读盘、不派生。
#[cfg(test)]
pub(crate) fn test_store_with(file: Config) -> ConfigStore {
    test_store_snapshot(file, Arc::new(BTreeMap::new()), "m".to_string())
}

#[cfg(test)]
fn test_store_snapshot(
    file: Config,
    models: Arc<BTreeMap<String, ModelConfig>>,
    default_model: String,
) -> ConfigStore {
    ConfigStore::new(
        Snapshot {
            file,
            agent: AgentConfig {
                default_model,
                ..AgentConfig::default()
            },
            models,
            tasks: super::TasksConfig::default(),
            gc: super::GcConfig::default(),
            auto_approve: super::Level::default(),
            update_session_title: true,
        },
        PathBuf::new(),
    )
}

struct StoreInner {
    snapshot: ArcSwap<Snapshot>,
    path: PathBuf,
    /// 最近一次失败的原因（status 如实展示，不靠调用方转述）。
    last_error: Mutex<Option<String>>,
    /// 写盘与 reload 的串行锁：`/channel connect` 落凭据、`SetConfig` 写文件都在这把
    /// 锁里，保证「写盘」与「读盘算 diff + 换快照」不会交错。
    reload_lock: tokio::sync::Mutex<()>,
}

/// 运行期配置快照句柄（廉价 clone，共享同一份内部状态）。
#[derive(Clone)]
pub struct ConfigStore {
    inner: Arc<StoreInner>,
}

impl ConfigStore {
    /// `snapshot` 是启动时派生好的生效配置。
    pub fn new(snapshot: Snapshot, path: PathBuf) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                snapshot: ArcSwap::from_pointee(snapshot),
                path,
                last_error: Mutex::new(None),
                reload_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// 当前生效的快照（工作单元开始时取一次）。
    pub fn get(&self) -> Arc<Snapshot> {
        self.inner.snapshot.load_full()
    }

    /// 配置文件的读写路径（单点事实源：reload 读它，`/channel connect` 与 `SetConfig`
    /// 写它，CLI 的 `yomi daemon config` 比对它）。
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub async fn reload_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.reload_lock.lock().await
    }

    /// 校验 + 落盘（不动内存快照；生效走 reload）。
    pub async fn set_config_guarded(&self, content: &str) -> Result<()> {
        let _guard = self.reload_lock().await;
        Config::set_kernel_config_at(&self.inner.path, content)
    }

    pub(crate) fn note_error(&self, message: String) {
        if let Ok(mut slot) = self.inner.last_error.lock() {
            *slot = Some(message);
        }
    }

    /// 清掉上次失败（reload 成功，包括「无差异」短路）。
    pub(crate) fn clear_error(&self) {
        if let Ok(mut slot) = self.inner.last_error.lock() {
            *slot = None;
        }
    }

    /// 应用成功后替换快照（失败路径不清 `last_error` 以外的任何东西）。
    pub(crate) fn commit(&self, snapshot: Snapshot) {
        self.clear_error();
        self.inner.snapshot.store(Arc::new(snapshot));
    }

    /// 盘与内存的差异报告：`yomi daemon config` 的唯一数据源。
    ///
    /// 只做解析 + diff，不做派生（status 不该因为一份坏配置而失败在派生上）。
    pub fn status(&self) -> StatusReport {
        let applied = self.get();
        let mut report = StatusReport {
            path: self.inner.path.display().to_string(),
            last_error: self.inner.last_error.lock().ok().and_then(|e| e.clone()),
            ..StatusReport::default()
        };
        match std::fs::read_to_string(&self.inner.path) {
            Ok(content) => match parse_effective_config(&content) {
                Ok(file) => {
                    let diff = diff(&applied.file, &file);
                    report.drift = !diff.is_empty();
                    report.hot = diff.hot.iter().map(|s| (*s).to_string()).collect();
                    report.restart_only =
                        diff.restart_only.iter().map(|s| (*s).to_string()).collect();
                }
                Err(e) => {
                    report.drift = true;
                    report.invalid = Some(e.to_string());
                }
            },
            Err(e) => {
                report.drift = true;
                report.invalid = Some(format!("cannot read config file: {e}"));
            }
        }
        report
    }
}

/// `yomi daemon config` 的返回结构。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StatusReport {
    pub path: String,
    /// 盘上的配置与已生效的快照是否不同。
    pub drift: bool,
    /// 盘上可热更的差异段（reload 即可生效）。
    pub hot: Vec<String>,
    /// 盘上需要整机重启才生效的差异段（reload 会拒绝）。
    pub restart_only: Vec<String>,
    /// 盘上的配置解析失败时的原因。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid: Option<String>,
    /// 最近一次 reload 失败的原因（成功应用后清空）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[cfg(test)]
#[path = "effective_test.rs"]
mod tests;
