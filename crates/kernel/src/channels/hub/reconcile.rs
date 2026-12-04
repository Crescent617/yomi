//! 配置热更的 channel 对账：以运行实例为准向目标配置收敛——停掉不该跑的、
//! 探活式起新的、凭据变了才蓝绿重建、其余就地换配置。

use super::{ChannelConfig, ChannelHub};
use crate::kernel::Kernel;
use crate::types::Result;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

/// reload 对单个 channel 的动作。
#[derive(Debug, PartialEq, Eq)]
enum ReconcileAction {
    /// 运行中缺这个实例：探活式热启动
    Start,
    /// 凭据/平台变了：蓝绿重建
    Rebuild,
    /// 其余差异：就地换配置，连接不动
    Update,
    /// 无差异
    None,
}

impl ChannelHub {
    fn reconcile_action(&self, config: &ChannelConfig) -> ReconcileAction {
        match self.instances.get(&config.name) {
            None => ReconcileAction::Start,
            Some(instance) if instance.config.platform != config.platform => {
                ReconcileAction::Rebuild
            }
            Some(instance) if *instance.config != *config => ReconcileAction::Update,
            Some(_) => ReconcileAction::None,
        }
    }

    /// 配置热更的 channel 对账（`docs/design/config-hot-reload.md`
    /// §3 B 类）：以运行实例为准向
    /// `target` 收敛——
    /// - 删除 / enabled 翻 off：stop 该实例（await 三环终止，超时兜底）；
    /// - 新增 / enabled 翻 on：探活式热启动（[`Self::start_instance_probed`]，
    ///   坏凭据不再谎报「已启动」）；
    /// - 凭据（platform）变更：蓝绿重建（[`Self::rebuild_instance`]，
    ///   仅此处断 ws——且探活失败时旧连接原样保留）；
    /// - 其余字段差异：就地替换 `instance.config`（A 类热更，gate/dispatch
    ///   每消息现读，ws 零断连）。
    ///
    /// 返回所有 start 失败的聚合错误；已成功的操作不回滚（调用方
    /// 负责以旧配置再次 reconcile 回滚）。
    pub async fn reconcile(
        &self,
        intake: &CancellationToken,
        target: &[ChannelConfig],
        kernel: std::sync::Weak<Kernel>,
    ) -> Result<()> {
        // 先停：运行中但 target 里不存在或已禁用的实例。
        let running: Vec<String> = self
            .instances
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for name in running {
            let keep = target.iter().any(|c| c.name == name && c.enabled);
            if !keep {
                self.stop_instance(&name).await;
            }
        }

        let mut errors = Vec::new();
        for config in target.iter().filter(|c| c.enabled) {
            match self.reconcile_action(config) {
                ReconcileAction::Start => {
                    if let Err(e) = self
                        .start_instance_probed(config.clone(), intake.child_token(), kernel.clone())
                        .await
                    {
                        error!(channel = %config.name, error = %e, "failed to start channel on reload");
                        errors.push(e);
                    }
                }
                ReconcileAction::Rebuild => {
                    info!(channel = %config.name, "channel credentials changed; rebuilding instance (blue-green)");
                    if let Err(e) = self
                        .rebuild_instance(config.clone(), intake.child_token(), kernel.clone())
                        .await
                    {
                        error!(channel = %config.name, error = %e, "failed to rebuild channel on reload");
                        errors.push(e);
                    }
                }
                ReconcileAction::Update => {
                    info!(channel = %config.name, "channel config hot-applied");
                    if let Some(mut instance) = self.instances.get_mut(&config.name) {
                        instance.config = Arc::new(config.clone());
                    }
                }
                ReconcileAction::None => {}
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(crate::types::KernelError::config(format!(
                "{} channels failed to apply: {}",
                errors.len(),
                errors
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )))
        }
    }
}
