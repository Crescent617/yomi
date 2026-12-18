//! 账本的服务层：建任务、评论、改状态，全部经 [`TaskStore`] 落库。
//!
//! 投递与通知路由在 [`super::notify`]：人/owner/creator 的评论与重开投给
//! assignee，assignee 的评论与状态变化回报有效 owner，非执行方结案定向取消该任务。

use super::notify::{matches_session, OwnerNotice, Trigger};
use super::TurnTracker;
use crate::comms::input_bus::InputBus;
use crate::notification::{Notification, NotificationBus};
use crate::storage::task::{
    BlockedOn, LogAuthor, LogKind, Task, TaskCounts, TaskFilter, TaskLog, TaskStatus, TaskStore,
    TaskTemplate, MAX_SUBTASK_DEPTH,
};
use crate::storage::SessionStore;
use crate::types::{KernelError, ProjectId, Result, SessionId, SessionTasks, TaskId};
use chrono::Utc;
use std::sync::Arc;

/// `show` 回带的日志条数上限；`log_truncated` 说明还有更早的没带。
const DETAIL_LOG_WINDOW: usize = 200;

/// `show` 一次列多少子任务。子任务深度上限是 2，一层放得下这些。
const SUBTASK_LIST_LIMIT: usize = 100;

/// 标题、正文、评论的字数上限。账本里放指针、材料放文件：正文每一轮都会整段
/// 进信封，长文本该躺在工作目录的文件里，正文只留路径。
pub const TITLE_MAX_CHARS: usize = 60;
pub const BODY_MAX_CHARS: usize = 800;
pub const COMMENT_MAX_CHARS: usize = 2000;

/// 超限就报错，并说清该写去哪——agent 和人看到的是同一句话。
fn check_chars(what: &str, text: &str, max: usize) -> Result<()> {
    let len = text.trim().chars().count();
    if len > max {
        return Err(KernelError::Task(format!(
            "{what} is {len} characters (limit {max}); put the long material in a file \
             (in the task's working directory) and reference its path from the {what}"
        )));
    }
    Ok(())
}

/// 调用方身份：daemon 优先用 `session_id` 解析（属于本 daemon 即 agent，
/// 失效会话按人处理）；未传会话时沿用旧客户端显式给的 `fallback_author`。
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub session_id: Option<SessionId>,
    pub fallback_author: Option<LogAuthor>,
}

impl Caller {
    pub fn from_session(session_id: Option<SessionId>) -> Self {
        Self {
            session_id,
            fallback_author: None,
        }
    }
}

/// 新建任务的入参。
#[derive(Debug, Clone, Default)]
pub struct NewTask {
    pub title: String,
    pub body: String,
    pub source: Option<String>,
    pub parent_id: Option<TaskId>,
    pub project_id: Option<ProjectId>,
    pub working_dir: Option<String>,
    /// 直接挂到已有会话（不建新会话）。
    pub session_id: Option<SessionId>,
    /// 跟进/验收方会话；`None` 表示跟随 creator。
    pub owner_session_id: Option<SessionId>,
    /// 发起方（CLI 透传 `$YOMI_SESSION_ID`；daemon 校验存在才落库）。
    pub caller: Caller,
    pub template: Option<TaskTemplate>,
    /// 建完立刻投给 agent（不等第一条评论）。
    pub start: bool,
}

/// 写评论的入参。
#[derive(Debug, Clone)]
pub struct CommentInput {
    pub body: String,
    pub caller: Caller,
}

impl CommentInput {
    pub fn new(body: impl Into<String>, caller: Caller) -> Self {
        Self {
            body: body.into(),
            caller,
        }
    }
}

impl From<&str> for CommentInput {
    fn from(body: &str) -> Self {
        Self::new(body, Caller::default())
    }
}

impl From<String> for CommentInput {
    fn from(body: String) -> Self {
        Self::new(body, Caller::default())
    }
}

/// 改标题 / 正文：两个都可省，但至少要给一个。
#[derive(Debug, Clone, Default)]
pub struct TaskEdit {
    pub title: Option<String>,
    pub body: Option<String>,
}

/// 要改成什么状态。`note` 落进那条状态日志。
#[derive(Debug, Clone)]
pub enum StatusChange {
    Done {
        note: Option<String>,
    },
    Cancelled {
        note: Option<String>,
    },
    Blocked {
        on: BlockedOn,
        reason: Option<String>,
    },
    /// 执行方提交交付、等待验收；非终态。
    Review {
        note: Option<String>,
    },
    Open {
        note: Option<String>,
    },
}

impl StatusChange {
    /// 从调用方给的几个字符串拼出「要改成什么」。
    ///
    /// CLI、RPC、GUI 三个面共用这一份：`blocked` 的理由走 `reason`，其余状态
    /// 带了 `on`/`reason` 一律报错——静默吞掉只会让人以为自己改成功了。
    pub fn parse(
        status: &str,
        note: Option<String>,
        on: Option<String>,
        reason: Option<String>,
    ) -> std::result::Result<Self, String> {
        match status {
            "blocked" => {
                if note.is_some() {
                    return Err("`blocked` takes its explanation in reason, not note".into());
                }
                let raw = on.unwrap_or_else(|| BlockedOn::Human.as_str().to_string());
                let on = BlockedOn::parse(&raw).ok_or_else(|| {
                    format!("unknown blocked_on: {raw} (human / dependency / environment)")
                })?;
                Ok(Self::Blocked { on, reason })
            }
            other @ ("done" | "cancelled" | "open") => {
                if on.is_some() || reason.is_some() {
                    return Err(format!("`{other}` takes no on/reason"));
                }
                Ok(match other {
                    "done" => Self::Done { note },
                    "cancelled" => Self::Cancelled { note },
                    _ => Self::Open { note },
                })
            }
            "review" => {
                if on.is_some() || reason.is_some() {
                    return Err("`review` takes no on/reason".into());
                }
                Ok(Self::Review { note })
            }
            other => Err(format!(
                "unknown status: {other} (open / blocked / review / done / cancelled)"
            )),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Done { .. } => "done".to_string(),
            Self::Cancelled { .. } => "cancelled".to_string(),
            Self::Blocked { on, .. } => format!("blocked:{}", on.as_str()),
            Self::Review { .. } => "review".to_string(),
            Self::Open { .. } => "open".to_string(),
        }
    }

    fn note(&self) -> Option<&str> {
        match self {
            Self::Done { note }
            | Self::Cancelled { note }
            | Self::Open { note }
            | Self::Review { note } => note.as_deref().filter(|n| !n.trim().is_empty()),
            Self::Blocked { reason, .. } => reason.as_deref().filter(|n| !n.trim().is_empty()),
        }
    }
}

/// 改绑会话的目标。
#[derive(Debug, Clone)]
pub enum AssignTarget {
    /// 换到已有会话。
    Session(SessionId),
    /// 按任务模板新建一个会话。
    New,
}

/// 列表行：任务本体 + 最后一条日志（没有就是 `None`）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TaskSummary {
    pub task: Task,
    #[serde(default)]
    pub last: Option<TaskLog>,
    /// 最近一轮的历史账状态：未收口 = `Some(TurnStarted)`；已收口 =
    /// `Some(TurnEnded)`；从没跑过 = `None`。界面判断「跑过但没结案」看它，
    /// 不能看 `last`（轮内 agent 可能刚写过评论），也不能当「在跑」（看 `running`）。
    #[serde(default)]
    pub last_turn: Option<LogKind>,
    /// 「正在做」= 内存中有活跃 agent 持有该任务的轮次（[`super::TaskRuntime`]），
    /// 重启后没有活跃 agent 即全为 `false`；落库的轮次日志只作历史账。
    pub running: bool,
    /// 这一轮被 agent 认领的时间，`running` 为真时才有：界面上的「跑了多久」用它。
    #[serde(default)]
    pub running_since: Option<chrono::DateTime<Utc>>,
}

/// 任务详情（`task show` / GUI 详情页）：状态 + 整条日志 + 子任务。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TaskDetail {
    pub task: Task,
    /// 新 → 旧。
    pub log: Vec<TaskLog>,
    /// 挂在它下面的子任务（按创建顺序）。
    #[serde(default)]
    pub children: Vec<Task>,
    pub running: bool,
    /// 已经跑过多少轮（全量 `turn_started` 的条数，不受日志条数上限影响）。
    pub turns: usize,
    /// 日志是否被窗口截断（界面上要说明「只显示最近 N 条」）。
    #[serde(default)]
    pub log_truncated: bool,
}

impl TaskDetail {
    fn of(task: Task, log: Vec<TaskLog>, children: Vec<Task>, turns: usize, running: bool) -> Self {
        let log_truncated = log.len() > DETAIL_LOG_WINDOW;
        let log = log.into_iter().take(DETAIL_LOG_WINDOW).collect();
        Self {
            task,
            log,
            children,
            running,
            turns,
            log_truncated,
        }
    }
}

/// 任务服务。除构造外全部方法只经 [`TaskStore`] 落库：账本只有这一条写路径。
/// 「在不在跑」查内存 [`super::TaskRuntime`]（由 `Conductor` 在装配后注入）。
pub struct TaskService {
    pub(super) store: Arc<dyn TaskStore>,
    pub(super) sessions: Arc<dyn SessionStore>,
    pub(super) input_bus: Arc<InputBus>,
    pub(super) notifications: Arc<NotificationBus>,
    /// 弱引用：`Conductor → AgentShared → TurnTracker` 已强持本服务，强持会成环。
    pub(super) runtime: std::sync::OnceLock<std::sync::Weak<dyn super::TaskRuntime>>,
}

impl TaskService {
    pub fn new(
        store: Arc<dyn TaskStore>,
        sessions: Arc<dyn SessionStore>,
        input_bus: Arc<InputBus>,
        notifications: Arc<NotificationBus>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            sessions,
            input_bus,
            notifications,
            runtime: std::sync::OnceLock::new(),
        })
    }

    /// 注入实时执行状态查询口（`Conductor` 比 `TaskService` 晚建）。
    pub fn set_runtime(&self, runtime: Arc<dyn super::TaskRuntime>) {
        let _ = self.runtime.set(Arc::downgrade(&runtime));
    }

    pub(super) fn runtime(&self) -> Option<Arc<dyn super::TaskRuntime>> {
        self.runtime.get().and_then(std::sync::Weak::upgrade)
    }

    /// 活跃轮次按任务分组（组内按认领时间升序）：一次内存快照供整页列表查表。
    fn active_turns_by_task(
        &self,
    ) -> std::collections::HashMap<TaskId, Vec<(SessionId, chrono::DateTime<Utc>)>> {
        let mut by_task: std::collections::HashMap<
            TaskId,
            Vec<(SessionId, chrono::DateTime<Utc>)>,
        > = std::collections::HashMap::new();
        if let Some(runtime) = self.runtime() {
            for (task_id, session_id, since) in runtime.active_turns() {
                by_task
                    .entry(task_id)
                    .or_default()
                    .push((session_id, since));
            }
        }
        for sessions in by_task.values_mut() {
            sessions.sort_by_key(|(_, since)| *since);
        }
        by_task
    }

    // ── 读 ───────────────────────────────────────────────────────────────

    pub async fn list(&self, filter: &TaskFilter) -> Result<Vec<TaskSummary>> {
        let tasks = self.store.list_tasks(filter).await?;
        let ids: Vec<TaskId> = tasks.iter().map(|task| task.id).collect();
        let mut activity = self.store.activity(&ids).await?;
        let mut active = self.active_turns_by_task();
        Ok(tasks
            .into_iter()
            .map(|task| {
                let active = active
                    .remove(&task.id)
                    .and_then(|sessions| sessions.into_iter().next());
                let (running, running_since) = match active {
                    Some((_, since)) => (true, Some(since)),
                    None => (false, None),
                };
                let (last, last_turn) = activity
                    .remove(&task.id)
                    .map_or((None, None), |a| (Some(a.last), a.last_turn));
                TaskSummary {
                    task,
                    last,
                    last_turn,
                    running,
                    running_since,
                }
            })
            .collect())
    }

    /// 这个会话当前正在执行的任务（内存活跃轮次）。`agent` 轮内用
    /// `YOMI_SESSION_ID` 回查，命令上就不必带 task id。
    pub async fn running_tasks_of(&self, session_id: &SessionId) -> Result<Vec<TaskId>> {
        Ok(self
            .runtime()
            .and_then(|r| r.running_task_of(session_id))
            .into_iter()
            .collect())
    }

    /// 各状态的条数（面板的 tab 计数与标题）。
    pub async fn counts(&self) -> Result<TaskCounts> {
        self.store.counts().await
    }

    /// 绑定在这个会话上的任务（不论状态）。
    pub async fn tasks_bound_to(&self, session_id: &SessionId) -> Result<Vec<TaskId>> {
        self.store.tasks_bound_to_session(session_id).await
    }

    /// 这个会话上的任务清单（CLI 解析「我在说哪件事」）。
    ///
    /// `None` = 这个 daemon 不认识该会话。空清单与「没这个会话」是两件事，
    /// 混成一句会让调用方以为只是没在跑任务；而「会话在本 daemon 不存在」
    /// 也正是「这条命令不是本 daemon 的 agent 发的」的判据。
    pub async fn current(&self, session_id: &SessionId) -> Result<Option<SessionTasks>> {
        if self.sessions.get(session_id).await?.is_none() {
            return Ok(None);
        }
        Ok(Some(SessionTasks {
            running: self.running_tasks_of(session_id).await?,
            bound: self.store.tasks_bound_to_session(session_id).await?,
        }))
    }

    pub async fn show(&self, id: &TaskId) -> Result<TaskDetail> {
        let task = self.require_task(id).await?;
        let log = self.store.list_log(id, DETAIL_LOG_WINDOW + 1).await?;
        let children = self
            .store
            .list_tasks(&TaskFilter {
                parent_id: Some(*id),
                // 深度上限是 2，一层最多就这么些；超出不再往下翻。
                limit: SUBTASK_LIST_LIMIT,
                ..TaskFilter::default()
            })
            .await?;
        let turns = self.store.turn_count(id).await?;
        let running = self
            .runtime()
            .is_some_and(|r| r.active_turns().iter().any(|(tid, _, _)| tid == id));
        Ok(TaskDetail::of(task, log, children, turns, running))
    }

    // ── 写 ───────────────────────────────────────────────────────────────

    pub async fn create(&self, input: NewTask) -> Result<Task> {
        if input.title.trim().is_empty() {
            return Err(KernelError::Task("title must not be empty".into()));
        }
        check_chars("title", &input.title, TITLE_MAX_CHARS)?;
        check_chars("body", &input.body, BODY_MAX_CHARS)?;
        let caller = self.resolve_caller(input.caller).await?;
        let mut task = Task::new(input.title.trim(), input.body);
        task.source = input.source.unwrap_or_else(|| "cli".to_string());
        task.project_id = input.project_id;
        task.working_dir = input.working_dir;
        task.template = input.template;
        task.creator_session_id = caller.actor;
        if let Some(owner_session_id) = input.owner_session_id {
            if self.sessions.get(&owner_session_id).await?.is_none() {
                return Err(KernelError::Task(format!(
                    "session {owner_session_id} does not exist"
                )));
            }
            task.owner_session_id = Some(owner_session_id);
        }
        if let Some(session_id) = input.session_id {
            // 挂到已有会话要和 `assign` 一个口径：建的时候就查，别等到第一次
            // 投递才报「会话不存在」。
            if self.sessions.get(&session_id).await?.is_none() {
                return Err(KernelError::Task(format!(
                    "session {session_id} does not exist"
                )));
            }
            task.session_id = Some(session_id);
        }

        if let Some(parent_id) = input.parent_id {
            let parent = self.require_task(&parent_id).await?;
            let depth = parent.depth + 1;
            if depth > MAX_SUBTASK_DEPTH {
                return Err(KernelError::Task(format!(
                    "subtask depth limit reached ({MAX_SUBTASK_DEPTH})"
                )));
            }
            task.parent_id = Some(parent_id);
            task.depth = depth;
        }

        task.id = self.store.insert_task(&task).await?;
        self.notify_changed(task.id);
        if input.start {
            return self.deliver(&task, None, false).await.map_err(|e| {
                KernelError::Task(format!(
                    "task {} was created, but handing it to the agent failed: {e}",
                    task.id
                ))
            });
        }
        Ok(task)
    }

    /// 写一句评论：人/owner/creator 写的直接 `Steer` 给 assignee（同任务运行中
    /// 纠偏当前轮，异任务或空闲起新轮；`blocked` / `review` 顺带解封回 `open`），
    /// assignee 写的回报有效 owner，第三方 agent 写的只记账（终态只留字）。
    ///
    /// 投递失败时评论已经在账上——错误信息会说明这一点，免得调用方以为
    /// 整句丢了。
    pub async fn comment(&self, id: &TaskId, input: impl Into<CommentInput>) -> Result<Task> {
        let input = input.into();
        let body = input.body.trim();
        if body.is_empty() {
            return Err(KernelError::Task("comment must not be empty".into()));
        }
        check_chars("comment", body, COMMENT_MAX_CHARS)?;
        let caller = self.resolve_caller(input.caller).await?;
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            self.store
                .append_log(&TaskLog::comment(task.id, caller.author, body))
                .await?;
            self.notify_changed(task.id);
            return Ok(task);
        }

        let is_assignee = Self::is_assignee(&task, &caller);
        let is_creator = matches_session(task.creator_session_id.as_ref(), &caller);
        let is_owner = matches_session(task.effective_owner(), &caller);
        let to_assignee =
            caller.author == LogAuthor::Human || ((is_creator || is_owner) && !is_assignee);

        // 人/owner/creator 回答了一个阻塞中或待验收的任务：问题被答了，状态回到 open。
        // 评论与状态变化是一次写入；恰在这一瞬被结案时退回「只记评论、不唤醒」。
        let reopen = to_assignee && matches!(task.status, TaskStatus::Blocked | TaskStatus::Review);
        let seq = if reopen {
            task.set_status(TaskStatus::Open);
            let logs = [
                TaskLog::comment(task.id, caller.author, body),
                TaskLog::status(task.id, LogAuthor::System, TaskStatus::Open.as_str(), ""),
            ];
            match self.store.save_status(&task, &logs).await? {
                Some(seqs) => seqs[0],
                None => {
                    let closed = self.require_task(id).await?;
                    self.store
                        .append_log(&TaskLog::comment(closed.id, caller.author, body))
                        .await?;
                    self.notify_changed(closed.id);
                    return Ok(closed);
                }
            }
        } else {
            self.store
                .append_log(&TaskLog::comment(task.id, caller.author, body))
                .await?
        };
        self.notify_changed(task.id);

        if to_assignee {
            return self.deliver(&task, Some(Trigger { seq, body }), true).await;
        }
        if is_assignee {
            self.notify_owner(&task, caller.actor.as_ref(), OwnerNotice::Comment { body })
                .await;
        }
        Ok(task)
    }

    /// 改状态。`done` / `cancelled` 是不可逆的终态。
    ///
    /// assignee 报 `review` / `blocked` 时回报有效 owner；非执行方报终态时定向
    /// 取消该任务（不误伤同会话其他任务）；人/owner/creator 直接 `open` 重开时
    /// 向 assignee 投复工信封（未写 note 时带回上次阻塞原因）。
    pub async fn status(&self, id: &TaskId, change: StatusChange, caller: Caller) -> Result<Task> {
        let caller = self.resolve_caller(caller).await?;
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task is already {}",
                task.status.as_str()
            )));
        }
        let is_assignee = Self::is_assignee(&task, &caller);
        let is_creator = matches_session(task.creator_session_id.as_ref(), &caller);
        let is_owner = matches_session(task.effective_owner(), &caller);
        let can_done = caller.author == LogAuthor::Human || is_creator || is_owner;
        match &change {
            StatusChange::Review { .. } if !is_assignee && caller.author != LogAuthor::Human => {
                return Err(KernelError::Task(format!(
                    "only the assignee (or a human) can submit task {id} for review"
                )));
            }
            StatusChange::Done { .. } if !can_done => {
                return Err(KernelError::Task(format!(
                    "only the task's owner or creator (or a human) can mark task {id} done; \
                     submit deliverables for review with `yomi task status review {id} --note \"...\"`"
                )));
            }
            StatusChange::Open { .. }
                if !matches!(task.status, TaskStatus::Blocked | TaskStatus::Review) =>
            {
                return Err(KernelError::Task(format!(
                    "task is {}; only blocked or review tasks can be reopened",
                    task.status.as_str()
                )));
            }
            StatusChange::Blocked { on, reason } => {
                task.blocked_on = Some(*on);
                task.blocked_reason = reason.clone().filter(|r| !r.trim().is_empty());
            }
            _ => {}
        }

        // 阻塞的理由也写进这条日志：`blocked_reason` 只是当前值，重开时会清掉，
        // 时间线上要留下「当时卡在什么上」。note 与评论同一个上限——账本只放
        // 结论，材料进文件。
        let (what, note) = match &change {
            StatusChange::Blocked { reason, .. } => (
                "reason",
                reason.as_deref().unwrap_or_default().trim().to_string(),
            ),
            other => ("note", other.note().map(str::to_string).unwrap_or_default()),
        };
        check_chars(what, &note, COMMENT_MAX_CHARS)?;
        let label = change.label();
        // `set_status` 会清掉 `blocked_*`；无备注重开时信封要带回上次卡在哪。
        let prior_block = (task.blocked_on, task.blocked_reason.clone());
        task.set_status(match change {
            StatusChange::Done { .. } => TaskStatus::Done,
            StatusChange::Cancelled { .. } => TaskStatus::Cancelled,
            StatusChange::Blocked { .. } => TaskStatus::Blocked,
            StatusChange::Review { .. } => TaskStatus::Review,
            StatusChange::Open { .. } => TaskStatus::Open,
        });
        let actor = Self::actor_label(caller.author, is_assignee, is_owner, is_creator);
        let entry = TaskLog::status(task.id, caller.author, label.clone(), note.clone());
        // 「还没结案」是写入条件而不是先读后写的判断：并发下晚到的那次
        // （人结案、agent 同时报 blocked）不会把 `done` 翻回去。
        let Some(seqs) = self.store.save_status(&task, &[entry]).await? else {
            // 写入没落地有两种原因：它刚被结案（并发），或者行根本不存在。
            // 后一种是调用方拿了个错的编号，别报成「刚被结案」。
            return match self.store.get_task(id).await? {
                Some(_) => Err(KernelError::Task(format!(
                    "task {id} was closed meanwhile; reload it and decide again"
                ))),
                None => Err(KernelError::Task(format!("task {id} does not exist"))),
            };
        };

        // 先落库再通知：通知失败最多留下一轮在跑或漏一次提醒，账上不会
        // 出现「说结案了但没落库」。执行方自己报 done 时它的轮次正要正常
        // 结束，替它发取消会把结局改写成 cancelled。
        self.notify_changed(task.id);
        if task.is_terminal() {
            if !is_assignee {
                self.cancel_task_turn(&task).await;
            }
            self.notify_owner(
                &task,
                caller.actor.as_ref(),
                OwnerNotice::Status {
                    label: &label,
                    note: &note,
                    actor,
                },
            )
            .await;
        } else {
            match &change {
                StatusChange::Blocked { .. } => {
                    self.notify_owner(
                        &task,
                        caller.actor.as_ref(),
                        OwnerNotice::Status {
                            label: &label,
                            note: &note,
                            actor,
                        },
                    )
                    .await;
                }
                StatusChange::Review { .. } => {
                    self.notify_owner(
                        &task,
                        caller.actor.as_ref(),
                        OwnerNotice::Review { note: &note, actor },
                    )
                    .await;
                }
                StatusChange::Open { .. } if !is_assignee => {
                    let (on, reason) = prior_block;
                    let fallback = match (on, reason.as_deref().filter(|r| !r.trim().is_empty())) {
                        (_, Some(reason)) => format!("继续处理。上次阻塞原因：{reason}"),
                        (Some(on), None) => {
                            format!("继续处理（上次阻塞于 {}，未注明原因）", on.as_str())
                        }
                        (None, None) => "继续处理。".to_string(),
                    };
                    let body = if note.is_empty() { &fallback } else { &note };
                    return self
                        .deliver(&task, Some(Trigger { seq: seqs[0], body }), false)
                        .await;
                }
                _ => {}
            }
        }
        Ok(task)
    }

    /// 改标题 / 正文。只动这两个字段，不碰状态、不投递。
    ///
    /// 结案的任务也能改：改的是文档（标题写错了、验收条件补一句），不是历史。
    /// 改完记一条 `edit` 日志——时间线上看得见「什么时候改的」，任务也会因为
    /// 有新动静排到列表前面。
    pub async fn update(&self, id: &TaskId, edit: TaskEdit, caller: Caller) -> Result<Task> {
        let caller = self.resolve_caller(caller).await?;
        let mut task = self.require_task(id).await?;
        let mut changed: Vec<&str> = Vec::new();
        if let Some(title) = edit.title {
            let title = title.trim();
            if title.is_empty() {
                return Err(KernelError::Task("title must not be empty".into()));
            }
            check_chars("title", title, TITLE_MAX_CHARS)?;
            if title != task.title {
                task.title = title.to_string();
                changed.push("title");
            }
        }
        if let Some(body) = edit.body {
            check_chars("body", &body, BODY_MAX_CHARS)?;
            if body != task.body {
                task.body = body;
                changed.push("body");
            }
        }
        if changed.is_empty() {
            return Err(KernelError::Task("nothing to update".into()));
        }
        task.updated_at = Utc::now();
        let entry = TaskLog::edit(task.id, caller.author, changed.join(", "));
        self.store.save_doc(&task, &[entry]).await?;
        self.notify_changed(task.id);
        // 只写了文档那几列：状态与绑定可能在这一瞬间被别处改过，回读一遍。
        self.require_task(id).await
    }

    /// 把任务改绑到另一个会话（或按模板新建一个）。
    ///
    /// 只改绑定，不投递：要不要跑由评论（或 `--start` 那种显式动作）决定，
    /// 免得「换个会话」顺手把活又派一遍。
    pub async fn assign(&self, id: &TaskId, target: AssignTarget, caller: Caller) -> Result<Task> {
        let caller = self.resolve_caller(caller).await?;
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task is already {}",
                task.status.as_str()
            )));
        }
        let (session_id, note, created_new) = match target {
            AssignTarget::Session(session_id) => {
                if self.sessions.get(&session_id).await?.is_none() {
                    return Err(KernelError::Task(format!(
                        "session {session_id} does not exist"
                    )));
                }
                (session_id, "换到已有会话", false)
            }
            AssignTarget::New => {
                let template = task.template.clone().unwrap_or_default();
                let session_id = self.create_session(&task, &template).await?;
                (session_id, "按模板新建会话", true)
            }
        };
        let previous = task.session_id.replace(session_id.clone());
        task.updated_at = Utc::now();
        let note = match previous {
            Some(previous) => format!("{note}（原 {previous}）"),
            None => format!("{note}（此前没有会话）"),
        };
        let entry = TaskLog::assign(task.id, caller.author, session_id.clone(), note);
        let saved = self.store.save_session(&task, &[entry]).await;
        if !matches!(saved, Ok(Some(_))) && created_new {
            let _ = self.sessions.delete(&session_id).await;
        }
        if saved?.is_none() {
            // 写入没落地有两种原因：它刚被结案（并发），或者行根本不存在。
            // 后一种是调用方拿了个错的编号，别报成「刚被结案」。
            return match self.store.get_task(id).await? {
                Some(_) => Err(KernelError::Task(format!(
                    "task {id} was closed meanwhile; reload it and decide again"
                ))),
                None => Err(KernelError::Task(format!("task {id} does not exist"))),
            };
        }
        self.notify_changed(task.id);
        self.require_task(id).await
    }

    /// 转让跟进/验收方：只改 `owner_session_id`，不改执行绑定、不改状态、不投递。
    ///
    /// `Some(session)` 指定 owner；`None` 清空显式 owner，恢复跟随 creator。
    /// 只发 GUI 刷新通知；下一轮回报自然发给新的有效 owner。
    pub async fn set_owner(
        &self,
        id: &TaskId,
        owner_session_id: Option<SessionId>,
        caller: Caller,
    ) -> Result<Task> {
        let caller = self.resolve_caller(caller).await?;
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task is already {}",
                task.status.as_str()
            )));
        }
        if let Some(owner) = &owner_session_id {
            if self.sessions.get(owner).await?.is_none() {
                return Err(KernelError::Task(format!("session {owner} does not exist")));
            }
        }
        if task.owner_session_id == owner_session_id {
            return Ok(task);
        }
        task.owner_session_id = owner_session_id;
        task.updated_at = Utc::now();
        let reason = match &task.owner_session_id {
            Some(owner) => format!("owner → {owner}"),
            None => "owner → creator (default)".to_string(),
        };
        let entry = TaskLog::edit(task.id, caller.author, reason);
        let saved = self.store.save_owner(&task, &[entry]).await;
        if saved?.is_none() {
            return match self.store.get_task(id).await? {
                Some(_) => Err(KernelError::Task(format!(
                    "task {id} was closed meanwhile; reload it and decide again"
                ))),
                None => Err(KernelError::Task(format!("task {id} does not exist"))),
            };
        }
        self.notify_changed(task.id);
        self.require_task(id).await
    }

    // ── 轮次记账（内核钩子）─────────────────────────────────────────────

    /// 记「这一轮开始了」，返回这条日志的 `seq`——收尾时凭它认领轮次。
    pub async fn record_turn_started(
        &self,
        task_id: &TaskId,
        session_id: &SessionId,
    ) -> Result<i64> {
        // 结案那一刻排队的输入仍可能被 agent 取走：别在已结案的任务上
        // 记新的一轮，否则历史账会多出一轮永远等不到结局的 `turn_started`。
        let task = self.require_task(task_id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task {task_id} is already {}",
                task.status.as_str()
            )));
        }
        if task.status == TaskStatus::Review {
            return Err(KernelError::Task(format!(
                "task {task_id} is in review; reopen it before starting a turn"
            )));
        }
        self.append_turn_started(task_id, session_id).await
    }

    async fn append_turn_started(&self, task_id: &TaskId, session_id: &SessionId) -> Result<i64> {
        let seq = self
            .store
            .append_log(&TaskLog::turn_started(*task_id, session_id.clone()))
            .await?;
        self.notify_changed(*task_id);
        Ok(seq)
    }

    /// 记「这一轮结束了」，`turn_seq` 是那一轮的 `turn_started` 序号。
    ///
    /// 收尾事件指着它自己那一轮：同一会话连跑两轮时，前一轮迟到的收尾不会
    /// 把后一轮关掉，也不会因为「不是最新一轮」被丢掉。已经收过口的不再写
    /// 第二条。
    pub async fn record_turn_ended(
        &self,
        task_id: &TaskId,
        turn_seq: i64,
        reason: &str,
    ) -> Result<bool> {
        let written = self.store.close_turn(task_id, turn_seq, reason).await?;
        if written {
            self.notify_changed(*task_id);
        }
        Ok(written)
    }

    /// 启动对账：daemon 起来时，`before` 之前开始、至今没结束的轮次补一条
    /// `turn_ended(shutdown)`——那些 agent 已经随进程一起没了。
    ///
    /// 只处理 `before` 之前的：启动窗口内新起的轮次可能正被 agent 执行。
    pub async fn reconcile(&self, before: chrono::DateTime<Utc>) -> Result<usize> {
        let dangling = self.store.dangling_turns(before).await?;
        let mut settled = 0;
        for entry in dangling {
            // 可能在这一刻被别处收了口：只有真写进去的才算数。
            if self
                .record_turn_ended(&entry.task_id, entry.seq, "shutdown")
                .await?
            {
                settled += 1;
            }
        }
        Ok(settled)
    }

    // ── 内部 ─────────────────────────────────────────────────────────────

    pub(super) async fn require_task(&self, id: &TaskId) -> Result<Task> {
        self.store
            .get_task(id)
            .await?
            .ok_or_else(|| KernelError::Task(format!("task {id} not found")))
    }

    pub(super) fn notify_changed(&self, task_id: TaskId) {
        let _ = self.notifications.send(Notification::TaskChanged {
            task_id: task_id.to_string(),
        });
    }
}

/// [`TurnTracker`] 的面：agent 侧只拿到这个（已结案返回 `Closed`，存储
/// 故障降级为不记序号），拿不到整个服务。
impl TaskService {
    /// 供 agent 注入的旁路句柄。
    pub fn tracker(self: &Arc<Self>) -> Arc<dyn TurnTracker> {
        Arc::clone(self) as Arc<dyn TurnTracker>
    }
}

#[async_trait::async_trait]
impl TurnTracker for TaskService {
    async fn turn_started(&self, task_id: &TaskId, session_id: &SessionId) -> super::TurnStart {
        match self.require_task(task_id).await {
            Ok(task) if task.is_terminal() => {
                tracing::debug!("drop input for closed {task_id}");
                super::TurnStart::Closed
            }
            Ok(task) if task.status == TaskStatus::Review => {
                tracing::debug!("drop input for {task_id} in review");
                super::TurnStart::Closed
            }
            Ok(_) => match self.append_turn_started(task_id, session_id).await {
                Ok(seq) => super::TurnStart::Started(Some(seq)),
                Err(e) => {
                    tracing::warn!("failed to record turn start for {task_id}: {e}");
                    super::TurnStart::Started(None)
                }
            },
            Err(e) => {
                tracing::warn!("cannot load {task_id} at turn start: {e}");
                super::TurnStart::Started(None)
            }
        }
    }
}
