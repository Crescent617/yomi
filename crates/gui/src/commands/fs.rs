//! Remote-fs Tauri commands: thin pass-throughs to `KernelApi::fs_*`.
//!
//! 这些命令在 local 模式操作本机（与 Tauri fs 插件等价），在 remote 模式
//! 操作 daemon 侧文件系统——前端的 `KernelFSProvider` 用它们实现与本地
//! 一致的 `FileSystemProvider` 接口。

use kernel::utils::file_read::FileBytes;
use kernel::utils::fs_ops::{DirListing, FsStat, WriteOutcome};
use tauri::State;

use crate::error::GuiError;
use crate::state::AppState;

#[tauri::command(rename_all = "snake_case")]
pub async fn fs_list_dir(
    state: State<'_, AppState>,
    path: Option<String>,
) -> Result<DirListing, GuiError> {
    state
        .kernel_snapshot()
        .fs_list_dir(path)
        .await
        .map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn fs_stat(state: State<'_, AppState>, path: String) -> Result<FsStat, GuiError> {
    state
        .kernel_snapshot()
        .fs_stat(path)
        .await
        .map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn fs_read_file(
    state: State<'_, AppState>,
    path: String,
    offset: Option<u64>,
    limit: Option<u64>,
) -> Result<FileBytes, GuiError> {
    state
        .kernel_snapshot()
        .fs_read_file(path, offset, limit)
        .await
        .map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn fs_write_file(
    state: State<'_, AppState>,
    path: String,
    data_base64: String,
    create_dirs: bool,
    expected_mtime_ms: Option<u64>,
) -> Result<WriteOutcome, GuiError> {
    state
        .kernel_snapshot()
        .fs_write_file(path, data_base64, create_dirs, expected_mtime_ms)
        .await
        .map_err(GuiError::kernel)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn fs_create_dir(
    state: State<'_, AppState>,
    path: String,
    recursive: bool,
) -> Result<String, GuiError> {
    state
        .kernel_snapshot()
        .fs_create_dir(path, recursive)
        .await
        .map_err(GuiError::kernel)
}
