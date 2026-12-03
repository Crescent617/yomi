//! ConfigStore：运行期配置快照与唯一生效入口（配置热更新 P0）。
//!
//! 写入与生效解耦：任何写入口只「校验 + 落盘」（`Config::set_kernel_config`），
//! 生效只走 `Kernel::reload_config` → 这里的 `prepare_reload` → 分发应用 →
//! `commit`。失败语义：内存保持旧快照，磁盘回滚写回上一份生效内容
//! （[`ConfigStore::rollback_disk`]）——磁盘永远等于最近一次成功应用的配置。

use super::{parse_effective_config, Config};
use crate::types::{KernelError, Result};

use arc_swap::ArcSwap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 配置 diff 的分类结果（分类规则见 `docs/design/config-hot-reload.md` §3）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigDiff {
    /// C 类：必须整机重启的字段——reload 不拒绝，这些字段保持生效
    /// 值（[`revert_restart_fields`]），响应里点名如实上报
    pub restart_required: Vec<&'static str>,
    /// channels 段是否变化（触发 B 类 reconcile）
    pub channels_changed: bool,
    /// 其余变化段：快照已替换，但 P0 的消费方仍读启动副本，
    /// 完全生效要等下次重启（诚实上报，不冒充已热更）
    pub pending_restart: Vec<&'static str>,
}

impl ConfigDiff {
    pub fn is_empty(&self) -> bool {
        self.restart_required.is_empty()
            && !self.channels_changed
            && self.pending_restart.is_empty()
    }
}

/// `prepare_reload` 的产物：应用成功后交给 `commit`。
pub struct ReloadPlan {
    /// 当前生效快照（应用失败时 reconcile 回滚的目标）
    pub old: Arc<Config>,
    pub new_config: Config,
    /// 新配置的原始文件内容（`commit` 时记为 `last_good`）
    pub content: String,
    pub diff: ConfigDiff,
}

struct StoreInner {
    snapshot: ArcSwap<Config>,
    path: PathBuf,
    /// 最近一次成功应用的文件内容（磁盘回滚的源）
    last_good: Mutex<String>,
    /// reload 全局互斥：同一时刻只允许一个 reload 进行中
    reload_lock: tokio::sync::Mutex<()>,
}

/// 运行期配置快照句柄（廉价 clone，共享同一份内部状态）。
#[derive(Clone)]
pub struct ConfigStore {
    inner: Arc<StoreInner>,
}

impl ConfigStore {
    /// 以 `initial` 为初始快照；`path` 是 config.toml 的读写路径，
    /// 其当前内容记为 `last_good`（读不到视为空 = 默认配置）。
    ///
    /// 契约：`initial` 必须是 effective（已 finalize）配置，与 reload
    /// 路径 `parse_effective_config` 的产物同语义——否则首次 diff 会
    /// 出现 finalize 默认值造成的伪差异。生产路径 `init_kernel` 已保证。
    pub fn new(initial: Config, path: PathBuf) -> Self {
        let last_good = std::fs::read_to_string(&path).unwrap_or_default();
        Self {
            inner: Arc::new(StoreInner {
                snapshot: ArcSwap::from_pointee(initial),
                path,
                last_good: Mutex::new(last_good),
                reload_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// 当前生效配置快照。
    pub fn get(&self) -> Arc<Config> {
        self.inner.snapshot.load_full()
    }

    /// config.toml 的读写路径。
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// reload 全局互斥锁（由 `Kernel::reload_config` 持有整个生效过程；
    /// 配置写盘路径经 [`Self::set_config_guarded`] 与之串行）。
    pub async fn reload_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.reload_lock.lock().await
    }

    /// 校验 + 落盘（写到 [`Self::path`]——配置路径的单点事实源，
    /// 调用方不再各自拼路径，杜绝「写 A 读 B」），与 reload 的
    /// prepare→commit 共用一把锁串行——经此入口的写入（wire
    /// `SetConfig`、`/bind`）不会被 reload 窗口静默架空、也不会被
    /// `rollback_disk` 无备份抹掉。
    ///
    /// 注意：CLI `yomi config set` 直接写文件、不经此锁——它的写入
    /// 若撞上 rollback_disk 窗口仍可能无备份被覆盖（S3，已知边界）。
    pub async fn set_config_guarded(&self, content: &str) -> Result<()> {
        let _guard = self.reload_lock().await;
        Config::set_kernel_config_at(&self.inner.path, content)
    }

    /// 读盘 → `parse_effective_config`（含 env overrides + finalize +
    /// validate）→ diff。只产出计划，不生效；parse/validate 失败直接报错。
    ///
    /// 配置文件缺失直接报错、保持现状——「按默认配置收敛」会停掉全部
    /// channel，误删文件不能造成这种破坏（review S1）。
    pub fn prepare_reload(&self) -> Result<ReloadPlan> {
        let content = match std::fs::read_to_string(&self.inner.path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(KernelError::config(format!(
                    "config file {} not found; keeping the running config \
                     (restore the file, or restart the daemon to run on built-in defaults)",
                    self.inner.path.display()
                )));
            }
            Err(e) => return Err(e.into()),
        };
        let new_config = parse_effective_config(&content)?;
        let old = self.get();
        let diff = diff_configs(&old, &new_config);
        Ok(ReloadPlan {
            old,
            new_config,
            content,
            diff,
        })
    }

    /// 应用全部成功后替换快照，并把新内容记为 `last_good`。
    pub fn commit(&self, plan: ReloadPlan) {
        *self.inner.last_good.lock().unwrap() = plan.content;
        self.inner.snapshot.store(Arc::new(plan.new_config));
    }

    /// 应用失败后把磁盘回滚写回上一份生效内容（复用原子写路径）。
    /// 覆盖前把盘上当前内容（被拒版本——可能含 bind 刚落的凭据或
    /// 用户手编草稿）备份到 `{config}.rejected-{ts}.bak`，备份路径
    /// 随返回值给出（`None` = 盘上内容与回滚目标一致、文件不存在
    /// 或备份写失败）。
    ///
    /// 盘上内容读不出（如编辑器存成非 UTF-8）时拒绝覆盖：无法备份
    /// 就抹掉用户的编辑与「覆盖前备份」的承诺相反（review M2）。
    pub fn rollback_disk(&self) -> Result<Option<PathBuf>> {
        let content = self.inner.last_good.lock().unwrap().clone();
        let backup = match std::fs::read_to_string(&self.inner.path) {
            Ok(current) if current != content => {
                let backup = rejected_backup_path(&self.inner.path);
                // 备份是安全网不是硬门槛：失败只告警，回滚照常
                // （被拒内容可能含 app_secret，按 0600 私有写）。
                match crate::channels::bind::write_private_file(&backup, &current) {
                    Ok(()) => {
                        tracing::warn!(
                            path = %backup.display(),
                            "reload rollback: rejected config backed up"
                        );
                        Some(backup)
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "reload rollback: failed to back up rejected config"
                        );
                        None
                    }
                }
            }
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(KernelError::config(format!(
                    "config disk rollback refused: cannot read {} to back it up: {e}",
                    self.inner.path.display()
                )));
            }
        };
        Config::set_kernel_config_at(&self.inner.path, &content)
            .map_err(|e| KernelError::config(format!("config disk rollback failed: {e}")))?;
        Ok(backup)
    }
}

/// 被拒配置的备份路径：`config.toml` → `config.toml.rejected-{ts}.bak`
/// （对任意扩展名的配置路径都成立）。
fn rejected_backup_path(path: &Path) -> PathBuf {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut name = path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_default();
    name.push(format!(".rejected-{ts}.bak"));
    path.with_file_name(name)
}

/// 两个生效配置的分类 diff。
pub fn diff_configs(old: &Config, new: &Config) -> ConfigDiff {
    // 序列化比较：Config 各段未 derive PartialEq，serde_json 值比较
    // 等价且免去级联 derive；两侧都序列化失败按未变处理（不可达）。
    fn changed<T: serde::Serialize>(a: &T, b: &T) -> bool {
        serde_json::to_value(a).ok() != serde_json::to_value(b).ok()
    }

    // 穷尽解构（编译期护栏）：Config 新增字段会让这里编译失败，
    // 强制作者当场给新字段归类——手工枚举漏一个字段就是静默漏报。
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
    } = new;

    let mut diff = ConfigDiff::default();

    // C 类：必须整机重启
    if old_data_dir != new_data_dir {
        diff.restart_required.push("data_dir");
    }
    if old_log_dir != new_log_dir {
        diff.restart_required.push("log_dir");
    }
    if old_socket_auth_hash != new_socket_auth_hash {
        diff.restart_required.push("socket_auth_hash");
    }
    if old_env != new_env {
        diff.restart_required.push("env");
    }
    if old_skill_folders != new_skill_folders {
        diff.restart_required.push("skill_folders");
    }
    if old_skill_scan_depth != new_skill_scan_depth {
        diff.restart_required.push("skill_scan_depth");
    }

    // B 类：channel 实例级 reconcile
    diff.channels_changed = old_channels != new_channels;

    // 其余段：快照替换即生效于「现读快照」的消费方；P0 尚未接线的
    // 段如实归入 pending_restart。
    if changed(old_agent, new_agent) {
        diff.pending_restart.push("agent");
    }
    if changed(old_tasks, new_tasks) {
        diff.pending_restart.push("tasks");
    }
    if old_auto_approve != new_auto_approve {
        diff.pending_restart.push("auto_approve");
    }
    if changed(old_features, new_features) {
        diff.pending_restart.push("features");
    }
    if old_max_checkpoints != new_max_checkpoints {
        diff.pending_restart.push("max_checkpoints");
    }
    if changed(old_gc, new_gc) {
        diff.pending_restart.push("gc");
    }
    if changed(old_models, new_models) {
        diff.pending_restart.push("models");
    }

    diff
}

/// C 类字段回退：把需重启才能生效的字段从 `old` 拷回 `new`——磁盘
/// 保留用户完整意图（重启后生效），快照只承诺真实生效的部分（review
/// S2：不再因 C 类差异整体拒绝 reload）。无条件拷贝，未变的字段拷了
/// 等于没拷。
pub fn revert_restart_fields(new: &mut Config, old: &Config) {
    new.data_dir.clone_from(&old.data_dir);
    new.log_dir.clone_from(&old.log_dir);
    new.socket_auth_hash.clone_from(&old.socket_auth_hash);
    new.env.clone_from(&old.env);
    new.skill_folders.clone_from(&old.skill_folders);
    new.skill_scan_depth = old.skill_scan_depth;
}

#[cfg(test)]
#[path = "store_test.rs"]
mod tests;
