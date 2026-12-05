//! `task_*` Tauri commands — 任务账本的 GUI 面。
//!
//! 与 CLI 走同一条路：`KernelApi`（daemon RPC），所以两端看到的是同一份
//! 账本、同一套语义。GUI 能建任务、看列表与详情、写评论、改状态；改绑会话
//! （`yomi task assign`）只在 CLI，面板里把绑定当成只读信息。

use kernel::storage::{BlockedOn, LogAuthor, Task, TaskCounts, TaskFilter, TaskStatus};
use kernel::tasks::{NewTask, StatusChange, TaskDetail, TaskEdit, TaskSummary};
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
        .task_update(&TaskId(id), TaskEdit { title, body }, LogAuthor::Human)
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
        .task_comment(&TaskId(id), LogAuthor::Human, content)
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
    let change = match status.as_str() {
        // 用不上的入参一律报错，不静默吞掉（调用方打错了要能看见）。
        "blocked" => {
            if note.is_some() {
                return Err(GuiError::unknown(
                    "`blocked` takes its explanation in reason, not note",
                ));
            }
            let raw = on.unwrap_or_else(|| BlockedOn::Human.as_str().to_string());
            let on = BlockedOn::parse(&raw)
                .ok_or_else(|| GuiError::unknown(format!("unknown blocked_on: {raw}")))?;
            StatusChange::Blocked { on, reason }
        }
        other @ ("done" | "cancelled" | "open") => {
            if on.is_some() || reason.is_some() {
                return Err(GuiError::unknown(format!(
                    "`{other}` takes no `on`/`reason`"
                )));
            }
            match other {
                "done" => StatusChange::Done { note },
                "cancelled" => StatusChange::Cancelled { note },
                _ => StatusChange::Open { note },
            }
        }
        other => {
            return Err(GuiError::unknown(format!(
                "unknown status: {other} (open / blocked / done / cancelled)"
            )))
        }
    };
    state
        .kernel_snapshot()
        .task_status(&TaskId(id), change, LogAuthor::Human)
        .await
        .map_err(|e| GuiError::kernel(format!("set task status failed: {e}")))
}
