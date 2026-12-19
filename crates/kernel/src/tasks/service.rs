//! 账本的服务层：建任务、评论、改状态，全部经 [`TaskStore`] 落库。
//!
//! 投递与通知路由在 [`super::notify`]：人/非执行方 owner/creator 的评论与重开投给
//! assignee，assignee 的普通评论只记账、状态变化（review/blocked/终态）回报有效 owner，
//! 结案定向取消该任务；改派执行会话（`assign`）撤回旧会话未消费信封，并在任务为 `open`
//! 且非投给操作者当前会话时给新会话投递信封（`review`/`blocked` 留待解封时投递）。

use super::notify::{OwnerNotice, Trigger};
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
            "{what} is {len} characters (limit {max}); put long material in a file \
             and write its absolute path in {what}"
        )));
    }
    Ok(())
}

/// 调用方身份：传了 `session_id` 时 daemon 要求它属于本 daemon（否则报错，
/// 不升格为人）；未传会话时按 `fallback_author`（缺省为人，即 GUI / 人的终端）。
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub session_id: Option<SessionId>,
    pub fallback_author: Option<LogAuthor>,
}

impl Caller {
    pub fn from_session(session_id: Option<SessionId>) -> Self {
        let session_id = session_id.and_then(|id| {
            let trimmed = id.as_str().trim();
            (!trimmed.is_empty()).then(|| SessionId::from(trimmed))
        });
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
                    return Err(
                        "`blocked` takes its explanation in `--reason`, not `--note`".into(),
                    );
                }
                let raw = on.unwrap_or_else(|| BlockedOn::Human.as_str().to_string());
                let on = BlockedOn::parse(&raw).ok_or_else(|| {
                    format!("unknown blocked_on: {raw} (human / dependency / environment)")
                })?;
                Ok(Self::Blocked { on, reason })
            }
            other @ ("done" | "cancelled" | "open") => {
                if on.is_some() || reason.is_some() {
                    return Err(format!("`{other}` takes no `--on` / `--reason`"));
                }
                Ok(match other {
                    "done" => Self::Done { note },
                    "cancelled" => Self::Cancelled { note },
                    _ => Self::Open { note },
                })
            }
            "review" => {
                if on.is_some() || reason.is_some() {
                    return Err("`review` takes no `--on` / `--reason`".into());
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

/// 列表行：任务本体 + 最近一条非轮次、非 system 评论日志（没有则为 `None`）。
/// 与列表 SQL 排序子查询的过滤口径完全一致。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TaskSummary {
    pub task: Task,
    #[serde(default)]
    pub last: Option<TaskLog>,
    /// 最近一条轮次开关日志的类型（未收口 `Some(TurnStarted)` / 已收口
    /// `Some(TurnEnded)` / 没跑过 `None`）。C5 移除「跑过没结案」黄标后前端已不读它，
    /// 作为兼容字段保留（wire 36 内不删字段）；判断「在跑」看 `running`。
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
    /// 显式 `owner_session_id` 指向的会话已不存在（`owner_session_id` 非空且查不到会话）。
    #[serde(default)]
    pub owner_session_missing: bool,
    /// `resolve_notify_target` 解析出的通知目标（显式 owner 存活时为它；显式 owner 缺失
    /// 且回退 creator 存活、非执行方自身时为 creator；无显式 owner 时为存活 creator）。
    /// 为 `None` 表示显式 owner 缺失且无可回退的 creator；若该值等于 `task.session_id`
    /// （无显式 owner 的自派卡），`notify_owner` 按自跳过不另发通知。
    #[serde(default)]
    pub resolved_owner_session_id: Option<SessionId>,
    /// 当前在内存中持有本任务活跃轮次的会话（通常一个；改绑后旧轮未结束时可能有多个）。
    #[serde(default)]
    pub running_sessions: Vec<SessionId>,
}

impl TaskDetail {
    #[allow(clippy::too_many_arguments)]
    fn of(
        task: Task,
        log: Vec<TaskLog>,
        children: Vec<Task>,
        turns: usize,
        running: bool,
        owner_session_missing: bool,
        resolved_owner_session_id: Option<SessionId>,
        running_sessions: Vec<SessionId>,
    ) -> Self {
        let log_truncated = log.len() > DETAIL_LOG_WINDOW;
        let log = log.into_iter().take(DETAIL_LOG_WINDOW).collect();
        Self {
            task,
            log,
            children,
            running,
            turns,
            log_truncated,
            owner_session_missing,
            resolved_owner_session_id,
            running_sessions,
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
    /// 配置快照句柄（新建会话现读 `auto_approve`）。
    pub(super) config: crate::config::ConfigStore,
    /// 弱引用：`Conductor → AgentShared → TurnTracker` 已强持本服务，强持会成环。
    pub(super) runtime: std::sync::OnceLock<std::sync::Weak<dyn super::TaskRuntime>>,
}

impl TaskService {
    pub fn new(
        store: Arc<dyn TaskStore>,
        sessions: Arc<dyn SessionStore>,
        input_bus: Arc<InputBus>,
        notifications: Arc<NotificationBus>,
        config: crate::config::ConfigStore,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            sessions,
            input_bus,
            notifications,
            config,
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
                let (last, last_turn) = activity.remove(&task.id).map_or((None, None), |a| {
                    // 纯轮次任务不回退展示 turn_started/turn_ended：预览与时间回退到
                    // 任务正文与 updated_at，和 SQL 列表排序键保持同一口径。
                    let keep = !matches!(a.last.kind, LogKind::TurnStarted | LogKind::TurnEnded)
                        && !(a.last.kind == LogKind::Comment && a.last.author == LogAuthor::System);
                    (keep.then_some(a.last), a.last_turn)
                });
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
        let mut running_sessions: Vec<SessionId> = Vec::new();
        if let Some(runtime) = self.runtime() {
            for (tid, sid, _) in runtime.active_turns() {
                if tid == *id && !running_sessions.contains(&sid) {
                    running_sessions.push(sid);
                }
            }
        }
        let running = !running_sessions.is_empty();
        let owner_session_missing = match &task.owner_session_id {
            Some(owner) => self.sessions.get(owner).await?.is_none(),
            None => false,
        };
        let resolved_owner_session_id = self
            .resolve_notify_target(&task)
            .await?
            .map(|t| t.session_id);
        Ok(TaskDetail::of(
            task,
            log,
            children,
            turns,
            running,
            owner_session_missing,
            resolved_owner_session_id,
            running_sessions,
        ))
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
        // `--owner ""` 与 GUI 空输入框一致：视同未指定，跟随 creator。
        let owner_session_id = input
            .owner_session_id
            .map(|id| id.as_str().trim().to_string())
            .filter(|s| !s.is_empty())
            .map(SessionId::from);
        if let Some(owner_session_id) = owner_session_id {
            self.validate_owner_session(&owner_session_id).await?;
            task.owner_session_id = Some(owner_session_id);
        }
        if let Some(session_id) = input.session_id {
            // 挂到已有会话要和 `assign` 一个口径：建的时候就查，别等到第一次
            // 投递才报「会话不存在」。
            let session_id = SessionId::from(session_id.as_str().trim());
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

        let explicit_owner = task.owner_session_id.is_some();
        task.id = self.store.insert_task(&task).await?;
        self.notify_changed(task.id);
        if input.start {
            let task = self.deliver(&task, None, false).await.map_err(|e| {
                KernelError::Task(format!(
                    "task {} was created, but handing it to the agent failed: {e}",
                    task.id
                ))
            })?;
            if explicit_owner {
                // 显式 owner 在建卡时即知会接手（自跳过 owner==执行方或 owner==建卡会话）。
                self.notify_owner(&task, caller.session.as_ref(), OwnerNotice::OwnerChanged)
                    .await;
            }
            return Ok(task);
        }
        if explicit_owner {
            self.notify_owner(&task, caller.session.as_ref(), OwnerNotice::OwnerChanged)
                .await;
        }
        Ok(task)
    }

    /// 写一句评论：人/owner/creator 写的直接 `Steer` 给 assignee（同任务运行中
    /// 纠偏当前轮，异任务或空闲起新轮；`blocked` / `review` 顺带解封回 `open`），
    /// assignee、持未收口轮旧会话与第三方 agent 写的都只记账、不唤醒 owner
    /// （owner 被 `review`/`blocked` 唤醒后经 `task show` 或信封最近评论看到）。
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

        // CAS 乐观守卫最多重试一次：读快照后别人写了评论/状态导致 `save_status`
        // 没落地时，重读最新状态决定「重新解封」「按普通评论投递」还是「只记账」，
        // 既不把晚到的修改意见漏投，也不把刚解封的任务盖回 review。
        let (task, seq, reopened, to_assignee, actor) = {
            let mut attempt = 0;
            loop {
                let expected_seq = self.store.max_activity_seq(id).await?;
                let mut task = self.require_task(id).await?;
                if task.is_terminal() {
                    let mut entry = TaskLog::comment(task.id, caller.author, body);
                    entry.session_id = caller.session.clone();
                    self.store.append_log(&entry).await?;
                    self.notify_changed(task.id);
                    return Ok(task);
                }
                let roles = self.roles(&task, &caller).await?;
                let to_assignee =
                    roles.is_human || ((roles.is_creator || roles.is_owner) && !roles.is_assignee);
                let reopen =
                    to_assignee && matches!(task.status, TaskStatus::Blocked | TaskStatus::Review);
                let actor = Self::actor_label(
                    caller.author,
                    roles.is_assignee,
                    roles.is_owner,
                    roles.is_creator,
                );

                let mut comment_entry = TaskLog::comment(task.id, caller.author, body);
                comment_entry.session_id = caller.session.clone();

                if reopen {
                    task.set_status(TaskStatus::Open);
                    let logs = [
                        comment_entry.clone(),
                        TaskLog::status(task.id, LogAuthor::System, TaskStatus::Open.as_str(), ""),
                    ];
                    match self.store.save_status(&task, &logs, expected_seq).await? {
                        Some(seqs) => {
                            self.notify_changed(task.id);
                            break (task, seqs[0], true, to_assignee, actor);
                        }
                        None => {
                            let latest = self.require_task(id).await?;
                            if latest.is_terminal() {
                                let mut entry = TaskLog::comment(task.id, caller.author, body);
                                entry.session_id = caller.session.clone();
                                self.store.append_log(&entry).await?;
                                self.notify_changed(latest.id);
                                return Ok(latest);
                            }
                            attempt += 1;
                            if attempt < 2 {
                                continue;
                            }
                            // 第二次仍冲突：评论先落库不丢，报错让调用方重读再决定。
                            self.store.append_log(&comment_entry).await?;
                            self.notify_changed(latest.id);
                            return Err(KernelError::Task(format!(
                                "comment saved, but task {id} changed concurrently (now {}); check with `yomi task show {id}` before deciding to deliver",
                                latest.status.as_str()
                            )));
                        }
                    }
                } else {
                    let seq = self.store.append_log(&comment_entry).await?;
                    self.notify_changed(task.id);
                    break (task, seq, false, to_assignee, actor);
                }
            }
        };

        if to_assignee {
            let delivered = self
                .deliver(&task, Some(Trigger { seq, body }), true)
                .await?;
            if reopened {
                // 跨角色干预（非有效 owner 本人退回）且已实际投递后知会有效 owner；
                // `notify_owner` 自跳过 owner==操作者或 owner==执行方，日常不广播。
                self.notify_owner(
                    &task,
                    caller.session.as_ref(),
                    OwnerNotice::Reopen { body, actor },
                )
                .await;
            }
            return Ok(delivered);
        }
        Ok(task)
    }

    /// 改状态（各分支权限、CAS 守卫与投递规则见下）。
    ///
    /// - `done` / `cancelled` 是终态：`done` 限有效 owner / creator / 人；`cancelled`
    ///   限执行方 / owner / creator / 人（纯第三方不能取消）。
    /// - `cancelled` 不可逆；`done` 可由人（无会话身份）带必填 `--note` 原因经专用
    ///   窄写重开回 `open`，agent 不能重开 `done`。
    /// - `review` / `blocked` 由执行方（含改绑后仍有未收口轮的旧执行会话）或人报，
    ///   回报给有效 owner；`open` 把 `blocked` / `review` 拉回 `open`，由 owner /
    ///   creator / assignee / 人调用，非当前在跑轮内会话时以 `Steer` 投复工信封。
    pub async fn status(&self, id: &TaskId, change: StatusChange, caller: Caller) -> Result<Task> {
        let caller = self.resolve_caller(caller).await?;
        let expected_seq = self.store.max_activity_seq(id).await?;
        let mut task = self.require_task(id).await?;

        if task.status == TaskStatus::Done && matches!(change, StatusChange::Open { .. }) {
            // D2：仅人可重开 done，且必须写清原因（cancelled 保持不可逆）。
            if caller.author != LogAuthor::Human || caller.session.is_some() {
                return Err(KernelError::Task(
                    "task is already done; only a human can reopen a done task (with a reason in --note)"
                        .into(),
                ));
            }
            let note = change.note().unwrap_or("").trim().to_string();
            if note.is_empty() {
                return Err(KernelError::Task(
                    "reopening a done task requires a reason in `--note` (what still needs to be done)"
                        .into(),
                ));
            }
            check_chars("note", &note, COMMENT_MAX_CHARS)?;
            task.set_status(TaskStatus::Open);
            let entry =
                TaskLog::status(task.id, LogAuthor::Human, TaskStatus::Open.as_str(), &note);
            let Some(seqs) = self.store.reopen_done(&task, &[entry]).await? else {
                return Err(KernelError::Task(format!(
                    "task {id} is no longer done; reload with `yomi task show {id}` and decide again"
                )));
            };
            self.notify_changed(task.id);
            // 与 status open 一致：先把重开信封实际投给执行方，再知会 owner，避免投递失败时失实。
            let delivered = self
                .deliver(
                    &task,
                    Some(Trigger {
                        seq: seqs[0],
                        body: &note,
                    }),
                    true,
                )
                .await?;
            self.notify_owner(
                &task,
                None,
                OwnerNotice::Status {
                    label: "open（人重开已结案任务）",
                    note: &note,
                    actor: "人",
                },
            )
            .await;
            return Ok(delivered);
        }

        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task is already {}",
                task.status.as_str()
            )));
        }
        let prior_status = task.status;
        let roles = self.roles(&task, &caller).await?;
        let is_assignee = roles.is_assignee;
        let is_creator = roles.is_creator;
        let is_owner = roles.is_owner;
        match &change {
            StatusChange::Review { .. }
                if !is_assignee && !roles.is_open_turn && !roles.is_human =>
            {
                return Err(KernelError::Task(format!(
                    "only the assignee (or a session with an open turn of this task, or a human) can submit task {id} for review"
                )));
            }
            StatusChange::Blocked { .. }
                if !is_assignee && !roles.is_open_turn && !roles.is_human =>
            {
                return Err(KernelError::Task(format!(
                    "only the assignee (or a session with an open turn of this task, or a human) can mark task {id} blocked"
                )));
            }
            StatusChange::Done { .. } if !roles.can_done() => {
                return Err(KernelError::Task(format!(
                    "only the task's owner or creator (or a human) can mark task {id} done; \
                     submit deliverables for review with `yomi task status review {id} --note \"交付内容与验证结果\"`"
                )));
            }
            StatusChange::Cancelled { .. } if !roles.is_participant() => {
                return Err(KernelError::Task(format!(
                    "only the task's assignee, owner or creator (or a human) can cancel task {id}"
                )));
            }
            StatusChange::Open { .. }
                if !matches!(task.status, TaskStatus::Blocked | TaskStatus::Review) =>
            {
                return Err(KernelError::Task(format!(
                    "task is {}; only blocked or review tasks can be reopened this way (a human can reopen a done task with --note)",
                    task.status.as_str()
                )));
            }
            StatusChange::Open { .. } if !roles.is_participant() => {
                return Err(KernelError::Task(format!(
                    "only the task's owner, creator or assignee (or a human) can reopen task {id}"
                )));
            }
            _ => {}
        }
        if let StatusChange::Blocked { on, reason } = &change {
            task.blocked_on = Some(*on);
            task.blocked_reason = reason.clone().filter(|r| !r.trim().is_empty());
        }

        // 阻塞的理由也写进这条日志：`blocked_reason` 只是当前值，重开时会清掉，
        // 时间线上要留下「当时卡在什么上」。note 与评论同一个上限——账本只放
        // 结论，材料进文件。
        let (what, note) = match &change {
            StatusChange::Blocked { reason, .. } => (
                "reason",
                reason.as_deref().unwrap_or_default().trim().to_string(),
            ),
            other => (
                "note",
                other
                    .note()
                    .map(|n| n.trim().to_string())
                    .unwrap_or_default(),
            ),
        };
        check_chars(what, &note, COMMENT_MAX_CHARS)?;

        // 重复交 review（客户端超时重试或模型无说明再交一次）：同说明或空说明且
        // 已在 review 时直接幂等返回，不刷时间线、不重复唤醒 owner。
        if prior_status == TaskStatus::Review {
            if let StatusChange::Review { .. } = &change {
                if note.is_empty() {
                    return Ok(task);
                }
                let recent = self.store.list_log(id, 20).await?;
                let last_review_body = recent
                    .iter()
                    .find(|e| {
                        e.kind == crate::storage::LogKind::Status
                            && e.reason.as_deref() == Some("review")
                    })
                    .map(|e| e.body.trim().to_string());
                if last_review_body.as_deref() == Some(note.as_str()) {
                    return Ok(task);
                }
            }
        }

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
        let mut entry = TaskLog::status(task.id, caller.author, label.clone(), note.clone());
        entry.session_id = caller.session.clone();
        // 终态守卫 + 非轮次日志 CAS 都在 SQL 里：并发结案或读快照后落地的评论/
        // 解封都不会被晚到的状态盖掉。
        let Some(seqs) = self
            .store
            .save_status(&task, &[entry], expected_seq)
            .await?
        else {
            return match self.store.get_task(id).await? {
                Some(current) if current.is_terminal() => Err(KernelError::Task(format!(
                    "task {id} was closed meanwhile; reload with `yomi task show {id}` and decide again"
                ))),
                Some(current) => Err(KernelError::Task(format!(
                    "task {id} changed concurrently (now {}); reload with `yomi task show {id}` and retry",
                    current.status.as_str()
                ))),
                None => Err(KernelError::Task(format!("task {id} does not exist"))),
            };
        };

        // 先落库再通知：通知失败最多留下一轮在跑或漏一次提醒，账上不会
        // 出现「说结案了但没落库」。向除 caller 自身所在会话外的目标发定向取消，
        // 既不在调用方自己的 RPC 轮里自停，也能在子代理代父会话结案时停掉父会话执行轮。
        self.notify_changed(task.id);
        if task.is_terminal() {
            // `review → done` 只撤回排队信封，不停正在写收尾话的执行轮；
            // 其他结案停当前属于本任务且在签发水位前已认领的在跑轮。
            let stop_running = !(prior_status == TaskStatus::Review
                && matches!(change, StatusChange::Done { .. }));
            self.cancel_task_turn(&task, stop_running, caller.session.as_ref())
                .await;
            self.notify_owner(
                &task,
                caller.session.as_ref(),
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
                        caller.session.as_ref(),
                        OwnerNotice::Blocked {
                            label: &label,
                            reason: &note,
                            actor,
                        },
                    )
                    .await;
                }
                StatusChange::Review { .. } => {
                    self.notify_owner(
                        &task,
                        caller.session.as_ref(),
                        OwnerNotice::Review { note: &note, actor },
                    )
                    .await;
                }
                StatusChange::Open { .. } => {
                    let (on, reason) = prior_block;
                    let fallback = match (on, reason.as_deref().filter(|r| !r.trim().is_empty())) {
                        (_, Some(reason)) => format!("继续处理。上次阻塞原因：{reason}"),
                        (Some(on), None) => {
                            format!("继续处理（上次阻塞于 {}，未注明原因）", on.as_str())
                        }
                        (None, None) => "继续处理。".to_string(),
                    };
                    let body = if note.is_empty() { &fallback } else { &note };
                    // 已在跑本任务轮的会话（如执行方自解封）不往自己当前轮塞重复信封；
                    // 其余一律 Steer（同评论解封：唤醒 sleep、空闲独立起轮、忙时纠偏）。
                    let already_running_here = caller.session.as_ref().is_some_and(|sid| {
                        self.runtime().and_then(|r| r.running_task_of(sid)) == Some(task.id)
                    });
                    if !already_running_here {
                        // 实际投递成功后再知会 owner，避免投递失败时发出「已重新投给执行方」的失实知会。
                        let delivered = self
                            .deliver(&task, Some(Trigger { seq: seqs[0], body }), true)
                            .await?;
                        // 非 owner 本人解封时知会有效 owner（自跳过由 notify_owner 处理）。
                        self.notify_owner(
                            &task,
                            caller.session.as_ref(),
                            OwnerNotice::Reopen { body, actor },
                        )
                        .await;
                        return Ok(delivered);
                    }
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

    /// 把任务改绑到另一个会话（或按模板新建一个）。落库 `session_id` 与 `assign` 日志后，
    /// 撤回原执行会话未消费的旧任务排队信封（`CancelTask` 水位撤回，`stop_running=false`
    /// 不停它在跑的轮、不唤醒模型）。任务为 `open` 且目标不是操作者当前会话时，向新执行会话
    /// `Steer` 投递任务信封（带最近评论与状态说明）；`review`/`blocked` 只改绑不投递，
    /// 留待解封时投递。同值幂等返回不重复投递。
    pub async fn assign(&self, id: &TaskId, target: AssignTarget, caller: Caller) -> Result<Task> {
        let caller = self.resolve_caller(caller).await?;
        let mut task = self.require_task(id).await?;
        if task.is_terminal() {
            return Err(KernelError::Task(format!(
                "task is already {}",
                task.status.as_str()
            )));
        }
        // 相关方可以改绑；未绑定执行方的卡允许任何 agent 自认领，纯第三方不能
        // 把别人正在做的任务改绑走。
        let roles = self.roles(&task, &caller).await?;
        if !roles.is_participant() && task.session_id.is_some() {
            return Err(KernelError::Task(format!(
                "only the task's assignee, owner or creator (or a human) can reassign task {id}"
            )));
        }
        let (session_id, note, created_new) = match target {
            AssignTarget::Session(session_id) => {
                let session_id = SessionId::from(session_id.as_str().trim());
                if self.sessions.get(&session_id).await?.is_none() {
                    return Err(KernelError::Task(format!(
                        "session {session_id} does not exist"
                    )));
                }
                (session_id, "换到已有会话".to_string(), false)
            }
            AssignTarget::New => {
                let template = task.template.clone().unwrap_or_default();
                let session_id = self.create_session(&task, &template).await?;
                (session_id, "按模板新建会话".to_string(), true)
            }
        };
        if task.session_id.as_ref() == Some(&session_id) {
            return Ok(task);
        }
        let previous = task.session_id.replace(session_id.clone());
        task.updated_at = Utc::now();
        let mut note = match &previous {
            Some(prev) => format!("{note}（原 {prev}）"),
            None => format!("{note}（此前没有会话）"),
        };
        // `assign` 不取消旧轮：把仍在跑本任务的旧会话写进日志，让看日志的人知道
        // 这不是无缝切换（旧会话未收口轮仍可交 review，见 roles.is_open_turn）。
        let running_others: Vec<SessionId> = self
            .runtime()
            .map(|r| {
                r.active_turns()
                    .into_iter()
                    .filter(|(tid, sid, _)| *tid == task.id && *sid != session_id)
                    .map(|(_, sid, _)| sid)
                    .collect()
            })
            .unwrap_or_default();
        if !running_others.is_empty() {
            let list = running_others
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            note.push_str(&format!(
                "；会话 {list} 仍有本任务在跑轮次，未取消（其未收口轮仍可交 review）"
            ));
        }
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
                    "task {id} was closed meanwhile; reload with `yomi task show {id}` and decide again"
                ))),
                None => Err(KernelError::Task(format!("task {id} does not exist"))),
            };
        }
        self.notify_changed(task.id);
        let task = self.require_task(id).await?;

        // 收回原执行会话尚未消费的旧任务信封（只撤排队项、不停它在跑的轮、不触发新模型轮），
        // 避免新执行方已收到信封的同时，旧执行方又从队列里捡出旧信封重复开工。
        if let Some(prev) = previous.filter(|p| p != &session_id) {
            if self
                .input_bus
                .publish(
                    prev.clone(),
                    crate::agent::AgentInput::CancelTask {
                        task_id: task.id,
                        stop_running: false,
                        cutoff: Utc::now(),
                    },
                )
                .is_err()
            {
                tracing::warn!(
                    task = %task.id,
                    session = %prev,
                    "assign: failed to retract queued envelopes from previous session"
                );
            }
        }

        // 只有 `open` 且目标不是调用者当前会话时才投递信封：
        // - 投给自己当前会话属于重复信封（正在跑的轮就是发起改派的轮）；
        // - `review`/`blocked` 处于暂停门禁，投出会被 `turn_started` 丢弃并写「已跳过开轮」
        //   说明；改绑已生效，后续解封（`status open` 或评论解封）会带最新上下文重新投递。
        if task.status != TaskStatus::Open || caller.session.as_ref() == Some(&session_id) {
            return Ok(task);
        }
        self.deliver(&task, None, true).await.map_err(|e| {
            KernelError::Task(format!(
                "task {} reassigned to {session_id}, but delivery failed (binding saved; repeating the same assign will not redeliver — post a comment on the open task from a human or non-assignee owner/creator): {e}",
                task.id
            ))
        })
    }

    /// 改派跟进/验收方（`set-owner`）：只改 `owner_session_id`，不改执行绑定、
    /// 不改状态、不向执行方投递。
    ///
    /// 权限：人、当前有效 owner 或 creator 才能改（执行方不能自封 owner 绕过
    /// `done` 门禁，第三方不能改派别人的任务）。
    /// `Some(session)` 指定 owner（必须是存活的顶层会话）；`None` 清空显式
    /// owner 恢复跟随 creator。改成功后给新的有效 owner 发一条接手通知
    /// （它本人操作或它就是执行方时不发），下一轮回报自然发给新的有效 owner。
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
        let roles = self.roles(&task, &caller).await?;
        if !(roles.is_human || roles.is_owner || roles.is_creator) {
            return Err(KernelError::Task(format!(
                "only the task's owner or creator (or a human) can set task {id} owner"
            )));
        }
        let owner_session_id = match owner_session_id {
            Some(raw) => {
                let trimmed = raw.as_str().trim();
                if trimmed.is_empty() {
                    return Err(KernelError::Task(
                        "owner session id must not be empty (pass null to clear)".into(),
                    ));
                }
                Some(SessionId::from(trimmed))
            }
            None => None,
        };
        if let Some(owner) = &owner_session_id {
            self.validate_owner_session(owner).await?;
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
                    "task {id} was closed meanwhile; reload with `yomi task show {id}` and decide again"
                ))),
                None => Err(KernelError::Task(format!("task {id} does not exist"))),
            };
        }
        self.notify_changed(task.id);
        let task = self.require_task(id).await?;
        self.notify_owner(&task, caller.session.as_ref(), OwnerNotice::OwnerChanged)
            .await;
        Ok(task)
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
        if task.status == TaskStatus::Blocked {
            return Err(KernelError::Task(format!(
                "task {task_id} is blocked; reopen it before starting a turn"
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

    /// 暂停态（`review`/`blocked`）丢弃迟到排队输入时在账本留一条系统说明（`author = system`）：
    /// 在面板时间线（`list_log`）可见并触发 `notify_changed`，而不只落在 daemon 日志里。
    /// 按存储层统一口径，系统说明不进 `list_comments` 信封评论窗口、不推进 `max_activity_seq`
    /// CAS、不参与列表最近动静排序，不会把并发解封顶出伪冲突。每次拒开轮调用写一条；同来源
    /// 连续 steer 在 mailbox 已合并成一批（每批一条），交错来源或超批量上限拆成多批时各写一条。
    async fn note_skipped_queued_input(&self, task_id: &TaskId, status: TaskStatus) {
        let label = match status {
            TaskStatus::Review => "review（待验收）",
            TaskStatus::Blocked => "blocked（阻塞中）",
            _ => return,
        };
        let body = format!(
            "一条排队中的任务输入因任务处于 {label}，未执行（已跳过开轮）；如需处理请查看后重发，或由 owner/人通过评论或 `status open` 解封。"
        );
        if let Err(e) = self
            .store
            .append_log(&TaskLog::comment(*task_id, LogAuthor::System, body))
            .await
        {
            tracing::warn!(task = %task_id, "failed to log skipped queued input note: {e}");
        } else {
            self.notify_changed(*task_id);
        }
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
                tracing::warn!(task = %task_id, %session_id, status = %task.status.as_str(), "drop queued task input: task is closed");
                super::TurnStart::Closed
            }
            Ok(task) if matches!(task.status, TaskStatus::Review | TaskStatus::Blocked) => {
                tracing::warn!(task = %task_id, %session_id, status = %task.status.as_str(), "drop queued task input: task is paused");
                self.note_skipped_queued_input(task_id, task.status).await;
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
