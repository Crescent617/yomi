//! 配置热更的生效入口：wire `Reload` 与 `yomi daemon reload`。
//!
//! 契约见 [`crate::config::effective`] 的模块文档，这里只负责编排：
//! 读盘 → 校验 → 分类 → 派生 → 资源 reconcile → 换快照。
//!
//! - 读不到 / 解析失败 / 命中资源类字段 → 记 `last_error` 后报错，
//!   **内存与磁盘都不动**；
//! - 频道实例 reconcile 失败 → 以旧配置再 reconcile 一次还原实例状态，
//!   仍然不碰磁盘（盘是用户的意图，daemon 不改它）；
//! - 全部成功 → 一次性换快照，工作单元下次开始时生效。

use crate::config::{self, StatusReport};
use crate::types::{KernelError, Result};

use super::Kernel;

/// 单次 channel 收敛的总时长上限（apply 与失败回滚各算一次）。单 channel
/// 最坏 10s 探活 + 5s 停等，串行 N 个也不能无限拖住 reload 锁。
pub const RELOAD_RECONCILE_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(1);

/// 等 reload 锁的上限：另一个 reload 或 `SetConfig` 正在跑时排队，超时就
/// 报「忙」而不是无限等——wait 不设上限，reload 的总时长就没有上界，下面
/// 的客户端预算也就形同虚设。
pub const RELOAD_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// reload RPC 的客户端预算：最坏 = 等锁 + apply/回滚两轮收敛 + MCP 热更预算
/// （`mcp` feature 开启时），再留余量。
/// 客户端比服务端短会让 client 先报失败、daemon 还在锁里落定，所以两者的
/// 关系用编译期断言钉住。
pub const RELOAD_CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(6);

#[cfg(feature = "mcp")]
const _: () = assert!(
    RELOAD_CLIENT_TIMEOUT.as_secs()
        > RELOAD_LOCK_WAIT.as_secs()
            + 2 * RELOAD_RECONCILE_TIMEOUT.as_secs()
            + crate::mcp::MCP_RELOAD_SERVER_WORST_SECS,
    "client budget must exceed lock wait + channel apply/rollback + MCP reload worst budget"
);

#[cfg(not(feature = "mcp"))]
const _: () = assert!(
    RELOAD_CLIENT_TIMEOUT.as_secs()
        > RELOAD_LOCK_WAIT.as_secs() + 2 * RELOAD_RECONCILE_TIMEOUT.as_secs(),
    "client budget must exceed worst-case lock wait + apply + rollback"
);

/// 失败统一走这里：先记进 `last_error`（`yomi daemon config` 读得到），
/// 再把同一句话作为错误返回——两处不各写一句。
fn refuse(store: &config::ConfigStore, message: String) -> KernelError {
    store.note_error(message.clone());
    KernelError::config(message)
}

impl Kernel {
    /// 从磁盘重读配置并应用（不整机重启）；`mcp` feature 下同时热更插件 MCP。
    ///
    /// 返回 `{ changed, applied }`：`applied` 是这次真正生效的段（MCP 配置变化时含 `"mcp"`）。
    /// `config.toml` 解析/校验失败则不改动；插件 MCP 包级错误汇入全局 `config_error` 随 diff 应用，单台错误记在各 server `error`，均不阻塞 `config.toml`。
    pub async fn reload_config(&self) -> Result<serde_json::Value> {
        let store = self.config_store.clone();
        let _guard = tokio::time::timeout(RELOAD_LOCK_WAIT, store.reload_lock())
            .await
            .map_err(|_| {
                // 排队超时是「忙」，不是配置错误：不记 last_error。
                KernelError::config(
                    "another config change is still in progress; try `yomi daemon reload` again",
                )
            })?;

        let path = store.path().to_path_buf();
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 「按默认配置收敛」会停掉全部 channel——误删文件不能造成
                // 这种破坏，只能报错保持现状。
                let message = format!(
                    "config file {} not found; keeping the running config \
                     (restore the file, or restart the daemon to run on built-in defaults)",
                    path.display()
                );
                return Err(refuse(&store, message));
            }
            Err(e) => {
                return Err(refuse(
                    &store,
                    format!("cannot read {}: {e}", path.display()),
                ))
            }
        };
        let file = config::parse_effective_config(&content).map_err(|e| {
            let msg = match &e {
                KernelError::Config(m) => m.clone(),
                other => other.to_string(),
            };
            refuse(&store, msg)
        })?;

        let current = store.get();
        let diff = config::diff(&current.file, &file);
        let config_changed = !diff.is_empty();
        if !diff.restart_only.is_empty() {
            return Err(refuse(
                &store,
                format!(
                    "these fields only apply on a daemon restart (`yomi daemon restart`): {}",
                    diff.restart_only.join(", ")
                ),
            ));
        }

        let reconcile_channels = diff.hot.contains(&"channels");
        // 启动时没有 channels 的 daemon 没有 hub：新增 channel 无法就地拉起，
        // 只能重启（删除无从谈起——没有实例在跑）。
        if reconcile_channels && self.channel_manager.is_none() && !file.channels.is_empty() {
            return Err(refuse(
                &store,
                "channel changes only apply on a daemon restart (`yomi daemon restart`): channels"
                    .to_string(),
            ));
        }

        // MCP 在改内存前先拿 reload 锁并锁内扫描插件快照：只有等锁超时失败（发生在换配置前）；
        // 坏包错误记入快照 config_error 随 diff 应用。无差异时 guard 立即释放，不长持锁跨 channel reconcile。
        #[cfg(feature = "mcp")]
        let mcp_pending = {
            let guard = self
                .mcp_manager
                .begin_reload()
                .await
                .map_err(|e| refuse(&store, e))?;
            let snap = guard.read_disk();
            if guard.matches_current(&snap) {
                None
            } else {
                Some((guard, snap))
            }
        };
        #[cfg(feature = "mcp")]
        let mcp_changed = mcp_pending.is_some();
        #[cfg(not(feature = "mcp"))]
        let mcp_changed = false;

        if !config_changed && !mcp_changed {
            // 盘与内存已经一致：上次失败的痕迹到此为止。
            store.clear_error();
            return Ok(serde_json::json!({ "changed": false }));
        }

        // 值类：重新派生（system_prompt 渲染、feature 拍平、模型表校验都在这里）。
        let snapshot = config::derive(&file).await;

        if reconcile_channels {
            let hub = self.channel_manager.clone().ok_or_else(|| {
                refuse(&store, "channel manager unavailable for reload".to_string())
            })?;
            let weak = self.self_weak.get().cloned().ok_or_else(|| {
                refuse(
                    &store,
                    "config reload unavailable: kernel self-reference not set".to_string(),
                )
            })?;
            if let Err(e) =
                reconcile(&hub, &self.intake, &snapshot.file.channels, weak.clone()).await
            {
                if let Err(re) = reconcile(&hub, &self.intake, &current.file.channels, weak).await {
                    tracing::warn!(error = %re, "reload rollback: channel reconcile failed");
                    return Err(refuse(
                        &store,
                        format!(
                            "reload apply failed: {e}; instance rollback also failed ({re}) — \
                             running state may diverge, restart recommended"
                        ),
                    ));
                }
                return Err(refuse(
                    &store,
                    format!("reload apply failed, running state kept: {e}"),
                ));
            }
        }

        // 两把 reload 锁与校验均已就绪，以下替换不再因配置错误失败。
        if config_changed {
            store.commit(snapshot);
        }
        #[cfg(feature = "mcp")]
        if let Some((g, snap)) = mcp_pending {
            g.apply(snap).await;
        }
        if !config_changed {
            store.clear_error();
        }

        let mut applied = diff.hot;
        if mcp_changed {
            applied.push("mcp");
        }
        Ok(serde_json::json!({
            "changed": true,
            "applied": applied,
        }))
    }

    /// 盘与内存的差异报告（wire `ConfigStatus` / `yomi daemon config`）。
    #[must_use]
    pub fn config_status(&self) -> StatusReport {
        self.config_store.status()
    }
}

/// 带总时长上限的 reconcile。被 drop 的 future 可能留下未登记的 receiver
/// 任务，错误消息如实说明这一点，不假装已经干净收场。
async fn reconcile(
    hub: &crate::channels::hub::ChannelHub,
    intake: &tokio_util::sync::CancellationToken,
    target: &[crate::channels::ChannelConfig],
    kernel: std::sync::Weak<Kernel>,
) -> Result<()> {
    match tokio::time::timeout(
        RELOAD_RECONCILE_TIMEOUT,
        hub.reconcile(intake, target, kernel),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(KernelError::config(format!(
            "channel reconcile exceeded the {}s cap; \
             some channel operations may still finish in the background",
            RELOAD_RECONCILE_TIMEOUT.as_secs()
        ))),
    }
}

#[cfg(all(test, feature = "mcp", unix))]
#[path = "reload_mcp_test.rs"]
mod reload_mcp_test;
