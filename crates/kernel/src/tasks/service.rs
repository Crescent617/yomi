//! 账本的服务层：建任务、评论、改状态，全部经 [`TaskStore`] 落库。
//!
//! 投递语义：人写的评论会变成一条会话输入（`AgentInput::User`，来源
//! `Task { task_id }`），agent 写的评论只记账、不投递。任务绑定的会话在
//! 第一条需要投递的评论时创建，之后一直用它。

use super::TurnTracker;
use crate::agent::AgentInput;
use crate::comms::input_bus::InputBus;
use crate::notification::{Notification, NotificationBus};
use crate::permission::Level;
use crate::storage::task::{
    BlockedOn, LogAuthor, LogKind, Task, TaskActivity, TaskCounts, TaskFilter, TaskLog, TaskStatus,
    TaskStore, TaskTemplate, MAX_SUBTASK_DEPTH,
};
use crate::storage::{NewSession, SessionStore};
use crate::types::{
    ContentBlock, InputOrigin, KernelError, ProjectId, Result, SessionId, SessionTasks, TaskId,
};
use chrono::Utc;
use std::fmt::Write as _;
use std::sync::Arc;

/// 信封里回带的最近评论条数。
const ENVELOPE_COMMENTS: usize = 6;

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

/// 历史评论在信封里占一行：多行文本会把列表的破折号打断。
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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
    pub template: Option<TaskTemplate>,
    /// 建完立刻投给 agent（不等第一条评论）。
    pub start: bool,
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
            other => Err(format!(
                "unknown status: {other} (open / blocked / done / cancelled)"
            )),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Done { .. } => "done".to_string(),
            Self::Cancelled { .. } => "cancelled".to_string(),
            Self::Blocked { on, .. } => format!("blocked:{}", on.as_str()),
            Self::Open { .. } => "open".to_string(),
        }
    }

    fn note(&self) -> Option<&str> {
        match self {
            Self::Done { note } | Self::Cancelled { note } | Self::Open { note } => {
                note.as_deref().filter(|n| !n.trim().is_empty())
            }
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
    /// 轮次状态：还在跑 = `Some(TurnStarted)`；跑过且没有开着的轮次 =
    /// `Some(TurnEnded)`；从没跑过 = `None`。界面判断「跑过但没结案」看它，
    /// 不能看 `last`（轮内 agent 可能刚写过评论）。
    #[serde(default)]
    pub last_turn: Option<LogKind>,
    /// 「正在做」= 有一轮开了没收口（按引用配对，不看最后一条日志）。
    pub running: bool,
    /// 这一轮的开始时间，`running` 为真时才有：界面上的「跑了多久」用它。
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

/// 触发这一轮投递的那条评论：正文进信封，`seq` 用来从历史里排掉重复。
struct CommentTrigger<'a> {
    seq: i64,
    body: &'a str,
}

/// 任务服务。除构造外全部方法只经 [`TaskStore`] 落库：账本只有这一条写路径。
pub struct TaskService {
    store: Arc<dyn TaskStore>,
    sessions: Arc<dyn SessionStore>,
    input_bus: Arc<InputBus>,
    notifications: Arc<NotificationBus>,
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
        })
    }

    // ── 读 ───────────────────────────────────────────────────────────────

    pub async fn list(&self, filter: &TaskFilter) -> Result<Vec<TaskSummary>> {
        let tasks = self.store.list_tasks(filter).await?;
        let ids: Vec<TaskId> = tasks.iter().map(|task| task.id).collect();
        let mut activity = self.store.activity(&ids).await?;
        Ok(tasks
            .into_iter()
            .map(|task| match activity.remove(&task.id) {
                Some(TaskActivity {
                    last,
                    last_turn,
                    running,
                    running_since,
                }) => TaskSummary {
                    task,
                    last: Some(last),
                    last_turn,
                    running,
                    running_since,
                },
                None => TaskSummary {
                    task,
                    last: None,
                    last_turn: None,
                    running: false,
                    running_since: None,
                },
            })
            .collect())
    }

    /// 这个会话里正挂着未收口轮次的任务。`agent` 轮内用 `YOMI_SESSION_ID`
    /// 回查，命令上就不必带 task id。
    pub async fn running_tasks_of(&self, session_id: &SessionId) -> Result<Vec<TaskId>> {
        self.store.running_tasks_of_session(session_id).await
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
            running: self.store.running_tasks_of_session(session_id).await?,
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
        let running = self.store.open_turn(id).await?.is_some();
        Ok(TaskDetail::of(task, log, children, turns, running))
    }

    // ── 写 ───────────────────────────────────────────────────────────────

    pub async fn create(&self, input: NewTask) -> Result<Task> {
        if input.title.trim().is_empty() {
            return Err(KernelError::Task("title must not be empty".into()));
        }
        check_chars("title", &input.title, TITLE_MAX_CHARS)?;
        check_chars("body", &input.body, BODY_MAX_CHARS)?;
        let mut task = Task::new(input.title.trim(), input.body);
        task.source = input.source.unwrap_or_else(|| "cli".to_string());
        task.project_id = input.project_id;
        task.working_dir = input.working_dir;
        task.template = input.template;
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
            return self.deliver(&task, None).await.map_err(|e| {
                KernelError::Task(format!(
                    "task {} was created, but handing it to the agent failed: {e}",
                    task.id
                ))
            });
        }
        Ok(task)
    }

    /// 写一句评论。人写的会顺带投给 agent（终态任务除外）；agent 写的只记账。
    ///
    /// 投递失败时评论已经在账上——错误信息会说明这一点，免得调用方以为
    /// 整句丢了。
    pub async fn comment(&self, id: &TaskId, author: LogAuthor, body: &str) -> Result<Task> {
        let body = body.trim();
        if body.is_empty() {
            return Err(KernelError::Task("comment must not be empty".into()));
        }
        check_chars("comment", body, COMMENT_MAX_CHARS)?;
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            // 终态任务只留字：不唤醒、不改状态。
            self.store
                .append_log(&TaskLog::comment(task.id, author, body))
                .await?;
            self.notify_changed(task.id);
            return Ok(task);
        }

        // 人回答了一个阻塞中的任务：问题被答了，状态回到 open。评论与状态
        // 变化是一次写入；任务恰在这一瞬被结案时退回「只记评论、不唤醒」。
        let reopen = author == LogAuthor::Human && task.status == TaskStatus::Blocked;
        let seq = if reopen {
            task.set_status(TaskStatus::Open);
            let logs = [
                TaskLog::comment(task.id, author, body),
                TaskLog::status(task.id, LogAuthor::System, TaskStatus::Open.as_str(), ""),
            ];
            match self.store.save_status(&task, &logs).await? {
                Some(seqs) => seqs[0],
                None => {
                    let closed = self.require_task(id).await?;
                    self.store
                        .append_log(&TaskLog::comment(closed.id, author, body))
                        .await?;
                    self.notify_changed(closed.id);
                    return Ok(closed);
                }
            }
        } else {
            self.store
                .append_log(&TaskLog::comment(task.id, author, body))
                .await?
        };

        if author == LogAuthor::Human {
            return self
                .deliver(&task, Some(CommentTrigger { seq, body }))
                .await;
        }
        self.notify_changed(task.id);
        Ok(task)
    }

    /// 改状态。`done` / `cancelled` 是不可逆的终态。
    pub async fn status(&self, id: &TaskId, change: StatusChange, by: LogAuthor) -> Result<Task> {
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task is already {}",
                task.status.as_str()
            )));
        }
        match &change {
            StatusChange::Open { .. } if task.status != TaskStatus::Blocked => {
                return Err(KernelError::Task(format!(
                    "task is {}; only blocked tasks can be reopened",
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
        task.set_status(match change {
            StatusChange::Done { .. } => TaskStatus::Done,
            StatusChange::Cancelled { .. } => TaskStatus::Cancelled,
            StatusChange::Blocked { .. } => TaskStatus::Blocked,
            StatusChange::Open { .. } => TaskStatus::Open,
        });
        // 「还没结案」是写入条件而不是先读后写的判断：并发下晚到的那次
        // （人结案、agent 同时报 blocked）不会把 `done` 翻回去。
        let stopping = by == LogAuthor::Human && task.is_terminal();
        let entry = TaskLog::status(task.id, by, label, note);
        if self.store.save_status(&task, &[entry]).await?.is_none() {
            // 写入没落地有两种原因：它刚被结案（并发），或者行根本不存在。
            // 后一种是调用方拿了个错的编号，别报成「刚被结案」。
            return match self.store.get_task(id).await? {
                Some(_) => Err(KernelError::Task(format!(
                    "task {id} was closed meanwhile; reload it and decide again"
                ))),
                None => Err(KernelError::Task(format!("task {id} does not exist"))),
            };
        }

        // 只有人来结案才停那一轮：agent 在轮内自己声明 done 时，它的这一轮
        // 正要正常结束，替它发 Cancel 会把结局改写成 cancelled。先落库再停：
        // 停轮失败最多留下一轮在跑，账上不会出现「说结案了但没落库」。
        if stopping {
            self.stop_current_turn(&task).await;
        }
        self.notify_changed(task.id);
        Ok(task)
    }

    /// 改标题 / 正文。只动这两个字段，不碰状态、不投递。
    ///
    /// 结案的任务也能改：改的是文档（标题写错了、验收条件补一句），不是历史。
    /// 改完记一条 `edit` 日志——时间线上看得见「什么时候改的」，任务也会因为
    /// 有新动静排到列表前面。
    pub async fn update(&self, id: &TaskId, edit: TaskEdit, by: LogAuthor) -> Result<Task> {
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
        let entry = TaskLog::edit(task.id, by, changed.join(", "));
        self.store.save_doc(&task, &[entry]).await?;
        self.notify_changed(task.id);
        // 只写了文档那几列：状态与绑定可能在这一瞬间被别处改过，回读一遍。
        self.require_task(id).await
    }

    /// 把任务改绑到另一个会话（或按模板新建一个）。
    ///
    /// 只改绑定，不投递：要不要跑由评论（或 `--start` 那种显式动作）决定，
    /// 免得「换个会话」顺手把活又派一遍。
    pub async fn assign(&self, id: &TaskId, target: AssignTarget, by: LogAuthor) -> Result<Task> {
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task is already {}",
                task.status.as_str()
            )));
        }
        let (session_id, note) = match target {
            AssignTarget::Session(session_id) => {
                if self.sessions.get(&session_id).await?.is_none() {
                    return Err(KernelError::Task(format!(
                        "session {session_id} does not exist"
                    )));
                }
                (session_id, "换到已有会话")
            }
            AssignTarget::New => {
                let template = task.template.clone().unwrap_or_default();
                let session_id = self.create_session(&task, &template).await?;
                (session_id, "按模板新建会话")
            }
        };
        let previous = task.session_id.replace(session_id.clone());
        task.updated_at = Utc::now();
        let note = match previous {
            Some(previous) => format!("{note}（原 {previous}）"),
            None => format!("{note}（此前没有会话）"),
        };
        let entry = TaskLog::assign(task.id, by, session_id, note);
        if self.store.save_session(&task, &[entry]).await?.is_none() {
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

    // ── 轮次记账（内核钩子）─────────────────────────────────────────────

    /// 记「这一轮开始了」，返回这条日志的 `seq`——收尾时凭它认领轮次。
    pub async fn record_turn_started(
        &self,
        task_id: &TaskId,
        session_id: &SessionId,
    ) -> Result<i64> {
        // 结案那一刻排队的第二条输入仍可能被 agent 取走：别在 done 的任务上
        // 记新的一轮，否则它会一直显示「在跑」。
        let task = self.require_task(task_id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task {task_id} is already {}",
                task.status.as_str()
            )));
        }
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

    /// 把任务投给它的会话。会话不存在就按模板建一个。返回重读过的任务
    /// （首投会把新会话 id 写回去）。
    async fn deliver(&self, task: &Task, trigger: Option<CommentTrigger<'_>>) -> Result<Task> {
        let session_id = self.session_for(task).await?;
        let text = self.envelope(task, trigger.as_ref()).await?;
        self.input_bus
            .publish(
                session_id,
                AgentInput::User {
                    content: vec![ContentBlock::Text { text }],
                    origin: Some(InputOrigin::Task {
                        task_id: task.id,
                        turn_seq: None,
                    }),
                },
            )
            .map_err(|e| match e {
                tokio::sync::mpsc::error::TrySendError::Full(_) => KernelError::Task(
                    "the note is saved, but the agent did not get it (its input queue is full)"
                        .into(),
                ),
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    KernelError::Task("the note is saved, but the session is shutting down".into())
                }
            })?;
        self.notify_changed(task.id);
        self.require_task(&task.id).await
    }

    async fn session_for(&self, task: &Task) -> Result<SessionId> {
        if let Some(sid) = &task.session_id {
            if self.sessions.get(sid).await?.is_some() {
                return Ok(sid.clone());
            }
            // 绑定的会话被回收了：任务不能因此永久投不出去，按模板另建一个，
            // 并把这次改绑写进日志（人看详情时对得上）。
        }
        let template = task.template.clone().unwrap_or_default();
        let session_id = self.create_session(task, &template).await?;
        let mut updated = task.clone();
        let previous = updated.session_id.replace(session_id.clone());
        updated.updated_at = Utc::now();
        // 首次投递只是把会话记下来；原来绑的会话没了才写一条 `assign`，
        // 否则人看日志会发现绑定悄悄换了却不知为什么。
        let logs: Vec<TaskLog> = previous
            .map(|previous| {
                TaskLog::assign(
                    task.id,
                    LogAuthor::System,
                    session_id.clone(),
                    format!("原会话 {previous} 已不在，按模板新建"),
                )
            })
            .into_iter()
            .collect();
        // 会话被回收和「任务刚被人结案」可能撞在一起：写入带条件，别用一个
        // 过时的整行把 done 覆盖回 open。
        if self.store.save_session(&updated, &logs).await?.is_none() {
            let _ = self.sessions.delete(&session_id).await;
            return Err(KernelError::Task(format!(
                "task {} was closed meanwhile; the note is saved but not delivered",
                task.id
            )));
        }
        Ok(session_id)
    }

    async fn create_session(&self, task: &Task, template: &TaskTemplate) -> Result<SessionId> {
        let id = SessionId::new();
        // 无人值守会话的唯一落点：审批等级不信调用方给的值，重算且下限
        // caution（safe 阈值下 caution 级工具调用永远等不到批准，会卡死）。
        let auto_approve_level = template
            .auto_approve_level
            .as_deref()
            .and_then(|s| s.parse::<Level>().ok())
            .unwrap_or(Level::Caution)
            .max(Level::Caution)
            .as_str()
            .to_string();
        self.sessions
            .create(NewSession {
                project_id: template
                    .project_id
                    .clone()
                    .or_else(|| task.project_id.clone()),
                working_dir: template
                    .working_dir
                    .clone()
                    .or_else(|| task.working_dir.clone()),
                auto_approve_level: Some(auto_approve_level),
                model_key: template.model_key.clone(),
                ..NewSession::new(id.clone())
            })
            .await?;
        let title = format!("task · {}", task.title);
        if let Err(e) = self.sessions.update_title(&id, &title).await {
            let _ = self.sessions.delete(&id).await;
            return Err(e);
        }
        Ok(id)
    }

    /// 结案时停掉这条任务正在跑的那一轮。
    ///
    /// 停的是**那一轮自己所在的会话**（`turn_started` 记着），不是任务当前
    /// 绑定的会话：`assign` 换绑之后旧会话上的轮次也要停得掉。`Cancel` 是
    /// 会话级的（见 `docs/ARCH.md`「取消与归属」），同会话里排队的别的输入
    /// 会被一并清掉——这是既有的取消语义，不是这里新加的。
    async fn stop_current_turn(&self, task: &Task) {
        let open = match self.store.open_turn(&task.id).await {
            Ok(open) => open,
            Err(e) => {
                tracing::warn!(task = %task.id, "cannot read the open turn: {e}");
                return;
            }
        };
        let Some(session_id) = open.and_then(|turn| turn.session_id) else {
            return;
        };
        if self
            .input_bus
            .publish(session_id, AgentInput::Cancel)
            .is_err()
        {
            tracing::warn!(task = %task.id, "task closed, but cancel could not be delivered");
        }
    }

    /// 任务信封：正文 + 最近评论 + 收尾命令。
    ///
    /// agent 本来就熟悉 shell，命令直接给原文；它不需要带任务 id——身份
    /// 由 `YOMI_SESSION_ID` 回查。
    async fn envelope(&self, task: &Task, trigger: Option<&CommentTrigger<'_>>) -> Result<String> {
        let log = self.store.list_log(&task.id, 50).await?;
        let turns = self.store.turn_count(&task.id).await?;
        let mut text = format!("[task #{}] {}\n", task.id, task.title);
        let body = task.body.trim();
        if !body.is_empty() {
            text.push('\n');
            text.push_str(body);
            text.push('\n');
        }
        if let Some(trigger) = trigger {
            let _ = write!(text, "\n这一轮的输入（人刚写的评论）：\n{}\n", trigger.body);
        }

        // trigger 已经在上面单独列了，按 seq 从历史里排掉——不能假设它是
        // 「最新一条评论」：投递之前 agent 可能又写了一条。
        let history: Vec<&TaskLog> = log
            .iter()
            .filter(|entry| entry.kind == LogKind::Comment && !entry.body.trim().is_empty())
            .filter(|entry| trigger.is_none_or(|trigger| entry.seq != trigger.seq))
            .take(ENVELOPE_COMMENTS)
            .collect();
        if !history.is_empty() {
            text.push_str("\n更早的评论（旧 → 新）：\n");
            for entry in history.iter().rev() {
                let who = match entry.author {
                    LogAuthor::Human => "人",
                    LogAuthor::Agent => "agent",
                    LogAuthor::System => "系统",
                };
                let _ = writeln!(
                    text,
                    "- {} {who}：{}",
                    entry.created_at.format("%m-%d %H:%M"),
                    one_line(entry.body.trim())
                );
            }
        }
        // 单独查最近一次收口：日志窗口有限，一轮里写了五十条评论时
        // 在窗口里找会指到更早那一轮，agent 就照着错的结局说话。
        if let Some(reason) = self.store.last_turn_end(&task.id).await? {
            let _ = write!(
                text,
                "\n上一轮结束于：{}（轮次结局，不是任务结案）\n",
                reason.as_deref().unwrap_or("unknown")
            );
        }
        let _ = write!(
            text,
            "\n此前已跑 {turns} 轮。收尾必须声明结局；不声明，任务停在 open，日志里只留「一轮结束」（你自己 todo 清单里的步骤不算数）：\n  yomi task status done --note \"结论\"\n  yomi task status blocked --on human --reason \"卡在什么上\"   （--on 取 human / dependency / environment）\n\nnote 是人要读的结论，几行都可以；长材料写进文件，note 里给路径。\n"
        );
        Ok(text)
    }

    async fn require_task(&self, id: &TaskId) -> Result<Task> {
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

/// [`TurnTracker`] 的面：agent 侧只拿到这个（记账失败降级为 `None`），
/// 拿不到整个服务。
impl TaskService {
    /// 供 agent 注入的旁路句柄。
    pub fn tracker(self: &Arc<Self>) -> Arc<dyn TurnTracker> {
        Arc::clone(self) as Arc<dyn TurnTracker>
    }
}

#[async_trait::async_trait]
impl TurnTracker for TaskService {
    async fn turn_started(&self, task_id: &TaskId, session_id: &SessionId) -> Option<i64> {
        match self.record_turn_started(task_id, session_id).await {
            Ok(seq) => Some(seq),
            Err(e) => {
                tracing::warn!("failed to record turn start for {task_id}: {e}");
                None
            }
        }
    }
}
