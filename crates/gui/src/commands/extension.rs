use kernel::client::KernelApi;
use kernel::extension::{ExtensionInfo, InstallReport, RemoveReport};
use tauri::State;

use crate::error::GuiError;
use crate::state::AppState;

/// 已装扩展清单（`extensions/` 目录即注册表）。
#[tauri::command(rename_all = "snake_case")]
pub async fn list_extensions(state: State<'_, AppState>) -> Result<Vec<ExtensionInfo>, GuiError> {
    state
        .kernel_snapshot()
        .extension_list()
        .await
        .map_err(|e| GuiError::kernel(format!("list extensions failed: {e}")))
}

// install/remove 含取货/init 与同步 MCP 热更（RemoteKernel 预算 900s）。daemon 在同一连接上
// 串行处理请求，复用 GUI 共享连接会把其他面板 RPC 一并阻塞；优先从当前内核连接派生
// `dedicated_client`（同 addr、同已解析 token）跑完即 drop 断开，非 RemoteKernel 实现回退共享实例。
// 前端不叠更短的 withTimeout，超时统一由 RemoteKernel 的 EXTENSION_LIFECYCLE_TIMEOUT 兜底。

/// 安装/更新扩展包。`source` = GitHub 简写/URL 或本地目录路径；
/// 取货（clone 上限 3 分钟）+ 复制 + 挂载 + cron 收养 + MCP 热更，逐项报告。
#[tauri::command(rename_all = "snake_case")]
pub async fn install_extension(
    state: State<'_, AppState>,
    source: String,
) -> Result<InstallReport, GuiError> {
    let shared = state.kernel_snapshot();
    match shared.dedicated_client() {
        Some(client) => client.extension_install(source).await,
        None => shared.extension_install(source).await,
    }
    .map_err(|e| GuiError::kernel(format!("install extension failed: {e}")))
}

/// 卸载扩展包（cron 前缀清扫 + 挂载指向判定回滚 + MCP 热更）。
#[tauri::command(rename_all = "snake_case")]
pub async fn remove_extension(
    state: State<'_, AppState>,
    name: String,
) -> Result<RemoveReport, GuiError> {
    let shared = state.kernel_snapshot();
    match shared.dedicated_client() {
        Some(client) => client.extension_remove(name).await,
        None => shared.extension_remove(name).await,
    }
    .map_err(|e| GuiError::kernel(format!("remove extension failed: {e}")))
}
