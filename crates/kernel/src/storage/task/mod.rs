//! 任务账本：一件事（task）加上它的日志（log）。
//!
//! 没有 run 表。一次执行就是日志里 `turn_started → turn_ended` 的一段区间：
//! 轮次、耗时、结局都从日志里数得出来，不需要第二个状态机。
//!
//! 设计要点（`docs/design/task-system.md`）：
//! - task 状态有 `open` / `blocked` / `review` / `done` / `cancelled`；「正在做」
//!   （`running`）是纯内存状态，由 `Conductor` 按活跃 agent 的当前轮次给出，
//!   落库的 `turn_started → turn_ended` 只作轮次历史账（轮次按 `ref_seq`
//!   配对，不靠「最后一条日志」猜：轮内还有评论与状态日志）。
//! - 状态只由人和 agent 显式改；日志只追加，永不改写。
//! - `blocked` 是唯一带阻塞信息的状态：`blocked_on` 说卡在谁身上。
//! - `review` 是执行方提交交付、等待验收的非终态；`owner_session_id` 是当前
//!   跟进与验收的会话，为空时跟随 `creator_session_id`。

use crate::types::{ProjectId, Result, SessionId, TaskId};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;

/// 子任务嵌套上限（防 agent 递归派活）。
pub const MAX_SUBTASK_DEPTH: usize = 2;

/// 任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Open,
    Blocked,
    /// 执行方提交交付、等待 owner / creator / 人验收；非终态。
    Review,
    Done,
    Cancelled,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Blocked => "blocked",
            Self::Review => "review",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "blocked" => Some(Self::Blocked),
            "review" => Some(Self::Review),
            "done" => Some(Self::Done),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }
}

/// `blocked` 时卡在什么上：人 / 别的任务 / 环境。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedOn {
    Human,
    Dependency,
    Environment,
}

impl BlockedOn {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Dependency => "dependency",
            Self::Environment => "environment",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "human" => Some(Self::Human),
            "dependency" => Some(Self::Dependency),
            "environment" => Some(Self::Environment),
            _ => None,
        }
    }
}

/// 日志由谁写。`System` 是内核自己落的（轮次与状态的记账）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogAuthor {
    Human,
    Agent,
    System,
}

impl LogAuthor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
            Self::System => "system",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "human" => Some(Self::Human),
            "agent" => Some(Self::Agent),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// 一条日志的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    /// 人、agent 或系统写的一句话。
    Comment,
    /// 内核记的：这一轮开始了（`session_id` 是它跑在哪个会话）。
    TurnStarted,
    /// 内核记的：这一轮结束了，`reason` 说明怎么结束的。
    TurnEnded,
    /// 状态变化，`reason` 是新状态（blocked 带 `:human` 这样的后缀）。
    Status,
    /// 任务改绑会话：`session_id` 是新绑的那个，`body` 说明是新建还是换过来的。
    Assign,
    /// 改了标题、正文或 owner：`reason` 说明改了哪几项（`title` / `body` / `owner → …`）。
    Edit,
}

impl LogKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::TurnStarted => "turn_started",
            Self::TurnEnded => "turn_ended",
            Self::Status => "status",
            Self::Assign => "assign",
            Self::Edit => "edit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "comment" => Some(Self::Comment),
            "turn_started" => Some(Self::TurnStarted),
            "turn_ended" => Some(Self::TurnEnded),
            "status" => Some(Self::Status),
            "assign" => Some(Self::Assign),
            "edit" => Some(Self::Edit),
            _ => None,
        }
    }
}

/// 一条日志。身份是 `(task_id, seq)`，`seq` 在任务内单调递增。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TaskLog {
    pub task_id: TaskId,
    pub seq: i64,
    pub kind: LogKind,
    pub author: LogAuthor,
    #[serde(default)]
    pub body: String,
    /// `turn_started` 的运行会话、`assign` 的新绑定会话，或 `comment` /
    /// `status` 的操作归属会话（子代理记父会话）。
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// `turn_ended` 的结局（`done` / `cancelled` / `failed` / `max_iterations` …）
    /// 或 `status` 的新状态（`open` / `blocked:human` / `done` …）。
    #[serde(default)]
    pub reason: Option<String>,
    /// `turn_ended` 指回它关的那一轮（`turn_started` 的 `seq`）。按引用配对，
    /// 不靠「最后一条轮次事件」猜：同一会话连跑两轮时，前一轮的收尾事件可能
    /// 在后一轮开始之后才到。
    #[serde(default)]
    pub ref_seq: Option<i64>,
    pub created_at: DateTime<Utc>,
}

impl TaskLog {
    pub fn new(task_id: TaskId, kind: LogKind, author: LogAuthor, body: impl Into<String>) -> Self {
        Self {
            task_id,
            seq: 0,
            kind,
            author,
            body: body.into(),
            session_id: None,
            reason: None,
            ref_seq: None,
            created_at: Utc::now(),
        }
    }

    pub fn comment(task_id: TaskId, author: LogAuthor, body: impl Into<String>) -> Self {
        Self::new(task_id, LogKind::Comment, author, body)
    }

    pub fn status(
        task_id: TaskId,
        author: LogAuthor,
        status: impl Into<String>,
        note: impl Into<String>,
    ) -> Self {
        let mut entry = Self::new(task_id, LogKind::Status, author, note);
        entry.reason = Some(status.into());
        entry
    }

    pub fn turn_started(task_id: TaskId, session_id: SessionId) -> Self {
        let mut entry = Self::new(task_id, LogKind::TurnStarted, LogAuthor::System, "");
        entry.session_id = Some(session_id);
        entry
    }

    /// 改绑会话：`session_id` 是新绑的那个，`body` 说明是新建还是换到已有。
    pub fn assign(
        task_id: TaskId,
        author: LogAuthor,
        session_id: SessionId,
        note: impl Into<String>,
    ) -> Self {
        let mut entry = Self::new(task_id, LogKind::Assign, author, note);
        entry.session_id = Some(session_id);
        entry
    }

    /// 改了标题、正文或 owner：`what` 说明改了哪几项。
    pub fn edit(task_id: TaskId, author: LogAuthor, what: impl Into<String>) -> Self {
        let mut entry = Self::new(task_id, LogKind::Edit, author, "");
        entry.reason = Some(what.into());
        entry
    }
}

/// 派发到新会话时的模板。字段与 cron 的 `CronSessionTemplate` 对齐，
/// 多一个 `model_key`（任务常需要指定便宜/fast 模型）。
/// 审批级别：显式合法值优先，缺省或非法回落当前 `config.auto_approve`。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TaskTemplate {
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub auto_approve_level: Option<String>,
    #[serde(default)]
    pub model_key: Option<String>,
}

/// 一件任务。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Task {
    pub id: TaskId,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub status: TaskStatus,
    #[serde(default)]
    pub blocked_on: Option<BlockedOn>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub blocked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub parent_id: Option<TaskId>,
    pub depth: usize,
    /// 这件事跑在哪个会话（assignee）。可空，首次投递按模板创建，之后可由 `assign` 改绑。
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// 发起方会话（creator）：agent 创建时记录，人经 GUI/终端创建为 `None`。
    /// 创建后不变；作为默认 owner 回退，并参与 `done` / 评论解封的权限判定。
    #[serde(default)]
    pub creator_session_id: Option<SessionId>,
    /// 当前跟进与验收的 owner 会话；`None` 表示跟随 `creator_session_id`。
    #[serde(default)]
    pub owner_session_id: Option<SessionId>,
    /// 需要新会话时的配置（会话还没建之前有效）。
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub working_dir: Option<String>,
    /// `cli` / `cron:<job_id>` / `channel:<name>` / `agent:<session_id>`
    pub source: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub closed_at: Option<DateTime<Utc>>,
}

impl Task {
    pub fn new(title: impl Into<String>, body: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            id: TaskId::UNSAVED, // 插库时由自增主键分配
            title: title.into(),
            body: body.into(),
            status: TaskStatus::Open,
            blocked_on: None,
            blocked_reason: None,
            blocked_at: None,
            parent_id: None,
            depth: 0,
            session_id: None,
            creator_session_id: None,
            owner_session_id: None,
            template: None,
            project_id: None,
            working_dir: None,
            source: "cli".to_string(),
            created_at: now,
            updated_at: now,
            closed_at: None,
        }
    }

    /// 改状态并维护 `blocked_*` / `closed_at` 的成组一致性。
    pub fn set_status(&mut self, status: TaskStatus) {
        let now = Utc::now();
        self.status = status;
        self.updated_at = now;
        if status == TaskStatus::Blocked {
            self.blocked_at = Some(now);
        } else {
            self.blocked_on = None;
            self.blocked_reason = None;
            self.blocked_at = None;
        }
        self.closed_at = status.is_terminal().then_some(now);
    }

    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    /// 当前接收执行方回报的会话：显式 owner 优先，为空时跟随 creator。
    pub fn effective_owner(&self) -> Option<&SessionId> {
        self.owner_session_id
            .as_ref()
            .or(self.creator_session_id.as_ref())
    }
}

/// 存储层给出的一件事的「最近动静」：最近一条非轮次日志（全是轮次日志时回退
/// 最新日志，服务层列表展示会滤掉该轮次回退项）+ 最近一轮的账本记录。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TaskActivity {
    pub last: TaskLog,
    /// 最近一轮在账本里的状态：`Some(TurnStarted)` 表示有未收口的轮次记录；
    /// `Some(TurnEnded)` 表示跑过且已收口；`None` 表示从没跑过。
    /// 「现在在不在跑」由内存 `TaskRuntime` 判定，不看这里。
    #[serde(default)]
    pub last_turn: Option<LogKind>,
}

/// 各状态的条数：面板的 tab 计数与标题用，不随列表的条数上限变化。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TaskCounts {
    pub open: usize,
    pub blocked: usize,
    #[serde(default)]
    pub review: usize,
    pub done: usize,
    pub cancelled: usize,
}

/// 列表过滤条件。
#[derive(Debug, Clone, Default)]
pub struct TaskFilter {
    pub status: Option<TaskStatus>,
    pub parent_id: Option<TaskId>,
    /// 只看绑定在这个会话上的任务。未结案与否另由 `active_only` 决定。
    pub bound_to: Option<SessionId>,
    /// 只看没结案的（`open` / `blocked` / `review`）。
    pub active_only: bool,
    pub limit: usize,
}

/// 任务账本存储。
#[async_trait]
pub trait TaskStore: Send + Sync {
    /// 插入任务，返回库分配的编号（自增主键）。
    async fn insert_task(&self, task: &Task) -> Result<TaskId>;
    async fn get_task(&self, id: &TaskId) -> Result<Option<Task>>;
    /// `filter.limit` 为 0 时取 100 条。
    async fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>>;
    /// 各状态的条数（面板的 tab 计数）。
    async fn counts(&self) -> Result<TaskCounts>;

    // 下面几个窄写入各管自己那几列：整行写会把并发时的旧快照盖回去（改标题
    // 顺手把 `status`/`blocked_on` 还原成读到的样子）。`logs` 在同一事务里
    // 追加，行与日志同生共死。

    /// 只写文档：标题、正文、`updated_at`。结案的任务也能改——那是文档本身。
    /// 行不存在时报错，不静默成功。
    async fn save_doc(&self, task: &Task, logs: &[TaskLog]) -> Result<Vec<i64>>;

    /// 只写状态：`status` / 阻塞信息 / `closed_at` / `updated_at`。
    /// `expected_seq` 是读取快照前看到的最大非轮次日志 `seq`（`max_activity_seq`）：
    /// 事务内要求它没变才落笔，防止读快照后别人写的评论/解封被晚到的状态覆盖。
    /// 返回 `None` 表示什么都没写（任务已结案、并发冲突或行不存在）。
    async fn save_status(
        &self,
        task: &Task,
        logs: &[TaskLog],
        expected_seq: i64,
    ) -> Result<Option<Vec<i64>>>;

    /// 人重开已 `done` 任务的专用窄写（不动通用 `save_status` 的终态守卫）：
    /// 只在当前仍为 `done` 时写回 `open`，`cancelled` 永远不能走这条。
    async fn reopen_done(&self, task: &Task, logs: &[TaskLog]) -> Result<Option<Vec<i64>>>;

    /// 只写绑定会话：`session_id` / `updated_at`。已结案时不写，返回 `None`。
    async fn save_session(&self, task: &Task, logs: &[TaskLog]) -> Result<Option<Vec<i64>>>;

    /// 只写跟进/验收方：`owner_session_id` / `updated_at`。已结案时不写，返回 `None`。
    async fn save_owner(&self, task: &Task, logs: &[TaskLog]) -> Result<Option<Vec<i64>>>;

    /// 只追加一条日志，返回分配到的 `seq`。
    async fn append_log(&self, entry: &TaskLog) -> Result<i64>;
    /// 一个任务的日志，新 → 旧。`limit` 为 0 时取 100 条。
    async fn list_log(&self, task_id: &TaskId, limit: usize) -> Result<Vec<TaskLog>>;
    /// 最近的人/agent 评论（`author` 非 `system`；不含内核系统说明、轮次与状态日志），
    /// 新 → 旧，不受窗口里其它日志挤占。内核 System 说明仍在 `list_log` 时间线可见。
    async fn list_comments(&self, task_id: &TaskId, limit: usize) -> Result<Vec<TaskLog>>;
    /// 最近一条带说明的状态日志（`body` 非空），新 → 旧取一条；`exclude_seq`
    /// 用于排除本次触发日志本身，避免信封重复打印同一句话。
    async fn last_status_note(
        &self,
        task_id: &TaskId,
        exclude_seq: Option<i64>,
    ) -> Result<Option<TaskLog>>;
    /// 最大外部动静日志 `seq`（人/agent 的 `comment`、`status`、`assign`、`edit`），没有则 0。
    /// 轮次开始/结束与 `author = system` 的系统说明评论都是内核记账/留痕，不推进该水位，
    /// 不让并发的 `status` / 解封 `comment` 更新误报 CAS 冲突。
    async fn max_activity_seq(&self, task_id: &TaskId) -> Result<i64>;
    /// 给定会话里是否有这个任务尚未收口的轮次（改绑后旧执行会话仍有交件资格）。
    async fn has_open_turn_for_session(
        &self,
        task_id: &TaskId,
        session_ids: &[SessionId],
    ) -> Result<bool>;
    /// 跑过多少轮（`turn_started` 的条数），不受 `list_log` 条数上限影响。
    async fn turn_count(&self, task_id: &TaskId) -> Result<usize>;
    /// 最近一次收口的轮次结局（`turn_ended.reason`）：信封用它说「上一轮怎么
    /// 结束的」，同样不受日志窗口影响。
    async fn last_turn_end(&self, task_id: &TaskId) -> Result<Option<Option<String>>>;
    /// 关掉 `turn_seq` 那一轮：写一条 `turn_ended` 指回它，返回是否写入。
    /// 那一轮已经收过口（事件重放、重复上报）或根本不存在时返回 `false`。
    async fn close_turn(&self, task_id: &TaskId, turn_seq: i64, reason: &str) -> Result<bool>;
    /// 这些任务的最近状态（只查传进来的，不扫全库）。
    async fn activity(&self, task_ids: &[TaskId]) -> Result<HashMap<TaskId, TaskActivity>>;
    /// 还没收口、且开始时间早于 `before` 的轮次——daemon 启动前就悬空的那
    /// 些（一行一轮，同一任务可能有多行）。
    async fn dangling_turns(&self, before: DateTime<Utc>) -> Result<Vec<TaskLog>>;
    /// 绑定在这个会话上、尚未结案的任务（`tasks.session_id`）——轮次收口之后
    /// agent 还要接着说话时，用它在不带编号的情况下认出是哪个任务。
    async fn tasks_bound_to_session(&self, session_id: &SessionId) -> Result<Vec<TaskId>>;
}

mod sqlite;
pub use sqlite::SqliteTaskStore;

#[cfg(test)]
#[path = "sqlite_test.rs"]
mod tests;
