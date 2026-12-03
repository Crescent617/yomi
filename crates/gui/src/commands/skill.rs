use tauri::State;

use crate::error::GuiError;
use crate::state::AppState;

#[tauri::command(rename_all = "snake_case")]
pub async fn list_session_skills(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<serde_json::Value>, GuiError> {
    let coord = state.kernel_snapshot();
    let skills = coord
        .list_session_skills(&kernel::types::SessionId::from(session_id))
        .await
        .map_err(GuiError::kernel)?;
    let values = skills
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "description": s.description,
            })
        })
        .collect();
    Ok(values)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn reload_config(state: State<'_, AppState>) -> Result<(), GuiError> {
    // 与 `yomi config reload` 同一入口（wire Reload → Kernel::reload_config）：
    // channel 段即时生效，需重启的字段由 daemon 如实上报。
    state
        .kernel_snapshot()
        .reload()
        .await
        .map_err(GuiError::kernel)?;
    Ok(())
}
