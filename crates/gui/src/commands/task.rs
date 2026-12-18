//! `task_*` Tauri commands — 任务账本的 GUI 面。
//!
//! 与 CLI 走同一条路：`KernelApi`（daemon RPC），所以两端看到的是同一份
//! 账本、同一套语义。GUI 能建任务、看列表与详情、写评论、改状态；改绑会话
//! （`yomi task assign`）只在 CLI，面板里把绑定当成只读信息。

use kernel::storage::{Task, TaskCounts, TaskFilter, TaskStatus};
use kernel::tasks::{Caller, NewTask, StatusChange, TaskDetail, TaskEdit, TaskSummary};
use kernel::types::{SessionId, TaskId};
use tauri::State;

use crate::error::GuiError;
use crate::state::AppState;

/// 列表：任务 + 最后一条日志。`running` 由服务算好。
#[tauri::command(rename_all = "snake_case")]
pub async fn list_tasks(
    state: State<'_, AppState>,
    status: Option<String>,
    session_id: Option<String>,
    active_only: Option<bool>,
    limit: Option<usize>,
) -> Result<Vec<TaskSummary>, GuiError> {
    let status = match status {
        Some(raw) => Some(
            TaskStatus::parse(&raw)
                .ok_or_else(|| GuiError::unknown(format!("unknown task status: {raw}")))?,
        ),
        None => None,
    };
    let tasks = state
        .kernel_snapshot()
        .task_list(TaskFilter {
            status,
            parent_id: None,
            bound_to: session_id.map(|id| SessionId::from(id.as_str())),
            active_only: active_only.unwrap_or(false),
            limit: limit.unwrap_or(100),
        })
        .await
        .map_err(|e| GuiError::kernel(format!("list tasks failed: {e}")))?;
    Ok(tasks)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn task_detail(state: State<'_, AppState>, id: i64) -> Result<TaskDetail, GuiError> {
    state
        .kernel_snapshot()
        .task_show(&TaskId(id))
        .await
        .map_err(|e| GuiError::kernel(format!("load task failed: {e}")))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn task_counts(state: State<'_, AppState>) -> Result<TaskCounts, GuiError> {
    state
        .kernel_snapshot()
        .task_counts()
        .await
        .map_err(|e| GuiError::kernel(format!("count tasks failed: {e}")))
}

/// 改标题 / 正文（不动状态、不投递）。
#[tauri::command(rename_all = "snake_case")]
pub async fn update_task(
    state: State<'_, AppState>,
    id: i64,
    title: Option<String>,
    body: Option<String>,
) -> Result<Task, GuiError> {
    if title.is_none() && body.is_none() {
        return Err(GuiError::unknown(
            "nothing to update: pass title and/or body",
        ));
    }
    state
        .kernel_snapshot()
        .task_update(&TaskId(id), TaskEdit { title, body }, Caller::default())
        .await
        .map_err(|e| GuiError::kernel(format!("update task failed: {e}")))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn create_task(
    state: State<'_, AppState>,
    title: String,
    body: Option<String>,
    working_dir: Option<String>,
    session_id: Option<String>,
    owner_session_id: Option<String>,
    start: Option<bool>,
) -> Result<Task, GuiError> {
    state
        .kernel_snapshot()
        .task_create(NewTask {
            title,
            body: body.unwrap_or_default(),
            source: Some("gui".to_string()),
            working_dir,
            session_id: session_id.map(|id| SessionId::from(id.as_str())),
            owner_session_id: owner_session_id
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .map(|id| SessionId::from(id.as_str())),
            start: start.unwrap_or(false),
            ..Default::default()
        })
        .await
        .map_err(|e| GuiError::kernel(format!("create task failed: {e}")))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn comment_task(
    state: State<'_, AppState>,
    id: i64,
    content: String,
) -> Result<Task, GuiError> {
    state
        .kernel_snapshot()
        .task_comment(&TaskId(id), content.into())
        .await
        .map_err(|e| GuiError::kernel(format!("comment failed: {e}")))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn set_task_status(
    state: State<'_, AppState>,
    id: i64,
    status: String,
    note: Option<String>,
    on: Option<String>,
    reason: Option<String>,
) -> Result<Task, GuiError> {
    let change = StatusChange::parse(&status, note, on, reason).map_err(GuiError::unknown)?;
    state
        .kernel_snapshot()
        .task_status(&TaskId(id), change, Caller::default())
        .await
        .map_err(|e| GuiError::kernel(format!("set task status failed: {e}")))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn set_task_owner(
    state: State<'_, AppState>,
    id: i64,
    owner_session_id: Option<String>,
) -> Result<Task, GuiError> {
    let owner = owner_session_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .map(|id| SessionId::from(id.as_str()));
    state
        .kernel_snapshot()
        .task_set_owner(&TaskId(id), owner, Caller::default())
        .await
        .map_err(|e| GuiError::kernel(format!("set task owner failed: {e}")))
}
