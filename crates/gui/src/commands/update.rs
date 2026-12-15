//! Tauri commands for one-click GUI updates.

use std::path::PathBuf;
use std::sync::OnceLock;

use tauri::{Emitter, State};

use crate::error::GuiError;
use crate::state::AppState;
use crate::update::{self, UpdateAsset, UpdateCapability, UpdateOutcome, UpdateProgress};

fn update_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::const_new(()))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_update_capability() -> UpdateCapability {
    update::capability().await
}

#[tauri::command(rename_all = "snake_case")]
pub fn take_update_outcome(state: State<'_, AppState>) -> Option<UpdateOutcome> {
    let data_dir = state.data_dir.read().ok()?.clone();
    update::take_outcome(&data_dir)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn install_gui_update(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    asset: UpdateAsset,
    to_version: String,
) -> Result<(), GuiError> {
    let _guard = update_lock()
        .try_lock()
        .map_err(|_| GuiError::unknown("an update is already in progress"))?;
    let cap = update::capability().await;
    if !cap.supported {
        return Err(GuiError::unknown(
            cap.reason
                .unwrap_or_else(|| "update not supported".to_string()),
        ));
    }
    let data_dir: PathBuf = state
        .data_dir
        .read()
        .map_err(|e| GuiError::unknown(format!("data_dir lock poisoned: {e}")))?
        .clone();
    let method = cap.method.unwrap_or_default();
    update::stage_and_restart(&app, &data_dir, method, &asset, &to_version).await?;
    let _ = app.emit(
        "gui:update-progress",
        UpdateProgress {
            stage: "restarting",
            downloaded: asset.size,
            total: asset.size,
        },
    );
    Ok(())
}
