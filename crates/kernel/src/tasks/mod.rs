//! 任务账本的服务层与轮次结算器。
//!
//! 分层：
//! - [`TaskService`]：唯一写入口（建任务、评论、改状态、记账）；
//! - `notify`：投递与通知路由（信封组装、owner 回报、按任务定向取消）；
//! - `reaper`：订阅事件总线的 `Stopped`，按 `InputOrigin::Task` 记
//!   `turn_ended`；启动时把 daemon 死前没结束的轮次补一条 `turn_ended`。
//!
//! 没有 run 表：一次执行就是日志里 `turn_started → turn_ended` 的一段。
//! 设计文档：`docs/design/task-system.md` 与 `docs/design/task-communication.md`。

mod notify;
mod reaper;
mod service;

pub use reaper::{reconcile_at_startup, spawn_turn_reaper};
pub use service::{
    AssignTarget, Caller, CommentInput, NewTask, StatusChange, TaskDetail, TaskEdit, TaskService,
    TaskSummary, BODY_MAX_CHARS, COMMENT_MAX_CHARS, TITLE_MAX_CHARS,
};

use crate::types::{SessionId, TaskId};

/// 轮次开始的旁路上报口。
///
/// 由 `TaskService` 实现并注入 agent：「agent 从 mailbox 取走了这条任务
/// 输入」→ 记一条 `turn_started`。trait 放在这里，让 agent 不依赖任务模块
/// 的其余部分。
/// 轮次开始登记的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStart {
    /// 可以开轮：`Some(seq)` 为 `turn_started` 序号，存储故障降级为 `None`。
    Started(Option<i64>),
    /// 任务已结案、处于 `review`/`blocked` 暂停态，或不存在：丢弃该输入，不再执行。
    Closed,
}

/// 任务实时执行状态的只读查询口：由 `Conductor` 用内存活跃轮次与
/// mailbox 实现。与落库的轮次历史日志分离——daemon 重启后没有活跃
/// agent，`running` 自然全为 `false`。
#[async_trait::async_trait]
pub trait TaskRuntime: Send + Sync {
    /// 当前内存中的全部活跃任务轮次 `(任务, 会话, 认领时间)`（每个会话至多一条）。
    fn active_turns(&self) -> Vec<(TaskId, SessionId, chrono::DateTime<chrono::Utc>)>;
    /// 该会话当前正在执行的任务（轮内省略 task id 时回查）。
    fn running_task_of(&self, session_id: &SessionId) -> Option<TaskId>;
    /// 持有该任务未消费信封或正在跑该任务的会话（供定向取消定位）。
    async fn cancel_targets(&self, task_id: &TaskId) -> Vec<SessionId>;
}

#[async_trait::async_trait]
pub trait TurnTracker: Send + Sync {
    /// 这一轮真的开始了（输入已从 mailbox 取走）。
    ///
    /// 落库之后才返回：极快的一轮（立即失败/被取消）可能在 `Stopped` 之
    /// 前就结束，不先写住 `turn_started` 的话，结算那一步看不到开着的轮次。
    async fn turn_started(&self, task_id: &TaskId, session_id: &SessionId) -> TurnStart;
}

#[cfg(test)]
#[path = "notify_test.rs"]
mod notify_tests;
#[cfg(test)]
#[path = "service_test.rs"]
mod tests;
