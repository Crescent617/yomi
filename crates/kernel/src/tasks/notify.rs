//! 任务投递与通知路由：信封组装、会话绑定、owner 回报与定向取消。
//!
//! 账本写入在 [`super::TaskService`]；这里只负责「落库之后发给谁、怎么发」。
//! 规则见 `docs/design/task-communication.md`。

use super::service::{Caller, TaskService};
use crate::agent::AgentInput;
use crate::permission::Level;
use crate::storage::task::{LogAuthor, LogKind, Task, TaskLog, TaskTemplate};
use crate::storage::NewSession;
use crate::types::{ContentBlock, InputOrigin, KernelError, Result, SessionId};
use chrono::Utc;
use std::fmt::Write as _;

/// 信封里回带的最近评论条数。
const ENVELOPE_COMMENTS: usize = 6;

/// 触发这一轮投递的输入（评论或重开说明）：正文进信封，`seq` 用来去重。
pub(super) struct Trigger<'a> {
    pub seq: i64,
    pub body: &'a str,
}

/// 发给 owner 的进展通知。
pub(super) enum OwnerNotice<'a> {
    Comment {
        body: &'a str,
    },
    Review {
        note: &'a str,
        actor: &'static str,
    },
    Status {
        label: &'a str,
        note: &'a str,
        actor: &'static str,
    },
}

/// 历史评论在信封里占一行：多行文本会把列表的破折号打断。
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 校验后的调用方：`session` 是调用会话本身，`actor` 是任务归属会话
/// （子代理归到父会话；普通会话两者相同；旧客户端无会话时均为 `None`）。
pub(super) struct ResolvedCaller {
    pub author: LogAuthor,
    pub session: Option<SessionId>,
    pub actor: Option<SessionId>,
}

/// 调用方是否代表某个会话做事：子代理用父会话（`actor`），普通会话两者相同。
/// `target` 必须本身非空，避免 `None == None` 把无身份调用方误判成匹配。
pub(super) fn matches_session(target: Option<&SessionId>, caller: &ResolvedCaller) -> bool {
    target.is_some() && (target == caller.actor.as_ref() || target == caller.session.as_ref())
}

impl TaskService {
    /// 解析调用方身份：`session_id` 属于本 daemon 即为 agent；失效会话按人
    /// 处理；未传会话时沿用旧客户端显式给的 `fallback_author`（缺省人）。
    /// 子代理代表父会话行事（子代理不能再派生子代理，至多一层）：归属、
    /// 回报与取消都记到父会话；若任务直接绑在子代理会话上，`is_assignee`
    /// 仍认它本人，避免自取消。
    pub(super) async fn resolve_caller(&self, caller: Caller) -> Result<ResolvedCaller> {
        let Some(sid) = caller.session_id else {
            return Ok(ResolvedCaller {
                author: caller.fallback_author.unwrap_or(LogAuthor::Human),
                session: None,
                actor: None,
            });
        };
        Ok(match self.sessions.get(&sid).await? {
            Some(info) => {
                let actor = match (info.origin, info.parent_id) {
                    (crate::storage::SessionOrigin::Subagent, Some(parent)) => parent,
                    _ => sid.clone(),
                };
                ResolvedCaller {
                    author: LogAuthor::Agent,
                    session: Some(sid),
                    actor: Some(actor),
                }
            }
            None => ResolvedCaller {
                author: LogAuthor::Human,
                session: None,
                actor: None,
            },
        })
    }

    /// 评论或状态操作是否来自执行方本人（含代表父会话行事的子代理，以及
    /// 直接绑定的子代理会话）。旧客户端只传 `author=agent` 而没有会话 id 时
    /// 按执行方处理：这种调用几乎都来自任务轮内的 shell，若按第三方处理会
    /// 按执行方处理：这种调用几乎都来自任务轮内的 shell，评论仍能发到 owner；
    /// 代价是它不能自行 `done`，只能交 `review`。旧端 owner 评论会少一次
    /// 直接纠偏，走普通评论路径。
    pub(super) fn is_assignee(task: &Task, caller: &ResolvedCaller) -> bool {
        if caller.author != LogAuthor::Agent {
            return false;
        }
        let Some(raw) = &caller.session else {
            return true;
        };
        let bound = task.session_id.as_ref();
        bound == Some(raw) || bound == caller.actor.as_ref()
    }

    /// 状态操作者在回报里的称呼。
    pub(super) fn actor_label(
        author: LogAuthor,
        is_assignee: bool,
        is_owner: bool,
        is_creator: bool,
    ) -> &'static str {
        if is_assignee {
            return "执行方";
        }
        match author {
            LogAuthor::Human => "人",
            LogAuthor::Agent if is_owner => "owner",
            LogAuthor::Agent if is_creator => "creator",
            LogAuthor::Agent => "第三方 agent",
            LogAuthor::System => "系统",
        }
    }

    /// 把任务投给它的 assignee。会话不存在就按模板建一个。返回重读过的任务
    /// （首投会把新会话 id 写回去）。
    /// `steer = true`（人/owner/creator 评论）：同任务运行中纠偏当前轮，异任务或
    /// 空闲起新轮并记轮次；`false`（`create --start` / 直接 `status open`）：
    /// 排入普通队列，逐件独立开轮。调用方须先在账本提交后 `notify_changed`。
    pub(super) async fn deliver(
        &self,
        task: &Task,
        trigger: Option<Trigger<'_>>,
        steer: bool,
    ) -> Result<Task> {
        let session_id = self.session_for(task).await?;
        let text = self.envelope(task, trigger.as_ref()).await?;
        let content = vec![ContentBlock::Text { text }];
        let origin = Some(InputOrigin::Task {
            task_id: task.id,
            turn_seq: None,
        });
        let input = if steer {
            AgentInput::Steer { content, origin }
        } else {
            AgentInput::User { content, origin }
        };
        self.input_bus
            .publish(session_id, input)
            .map_err(|e| match e {
                tokio::sync::mpsc::error::TrySendError::Full(_) => KernelError::Task(
                    "saved, but the agent did not get it (daemon input queue is full)".into(),
                ),
                tokio::sync::mpsc::error::TrySendError::Closed(_) => KernelError::Task(
                    "saved, but the agent did not get it (daemon is shutting down)".into(),
                ),
            })?;
        self.require_task(&task.id).await
    }

    pub(super) async fn session_for(&self, task: &Task) -> Result<SessionId> {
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
        // 过时的整行把 done 覆盖回 open。没绑上就把刚建的空会话删掉。
        let saved = self.store.save_session(&updated, &logs).await;
        if !matches!(saved, Ok(Some(_))) {
            let _ = self.sessions.delete(&session_id).await;
        }
        if saved?.is_none() {
            return Err(KernelError::Task(format!(
                "task {} was closed meanwhile; the note is saved but not delivered",
                task.id
            )));
        }
        Ok(session_id)
    }

    pub(super) async fn create_session(
        &self,
        task: &Task,
        template: &TaskTemplate,
    ) -> Result<SessionId> {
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

    /// 向有效 owner 回报执行方的评论或状态变化（无任务 origin 的 `Steer`，
    /// 不污染 owner 的轮次账）。通知失败只记 `warn`，不影响已落库的账本。
    pub(super) async fn notify_owner(
        &self,
        task: &Task,
        actor_session: Option<&SessionId>,
        notice: OwnerNotice<'_>,
    ) {
        let Some(owner) = task.effective_owner() else {
            return;
        };
        if Some(owner) == task.session_id.as_ref() || Some(owner) == actor_session {
            return;
        }
        match self.sessions.get(owner).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(task = %task.id, "cannot check owner session: {e}");
                return;
            }
        }
        let text = match notice {
            OwnerNotice::Comment { body } => {
                format!(
                    "[task #{}] {} — 执行方评论：\n{body}\n\n（补充指示或要求修改用 `yomi task comment {} \"...\"`，会直接投给执行方。）",
                    task.id, task.title, task.id
                )
            }
            OwnerNotice::Review { note, actor } => {
                let mut text = format!(
                    "[task #{}] {} — {actor}提交待验收（状态 → review）",
                    task.id, task.title
                );
                if !note.is_empty() {
                    let _ = write!(text, "：\n{note}");
                }
                let _ = write!(
                    text,
                    "\n\n当前为 review（非终态）。对照任务正文的完成标准验收：确认完成用 `yomi task status done {} --note \"...\"`；需要修改或继续推进用 `yomi task comment {} \"...\"`（会自动回到 open 并投给执行方）。若完成标准不明确，先确认再决定是否结案。",
                    task.id, task.id
                );
                text
            }
            OwnerNotice::Status { label, note, actor } => {
                let mut text = format!(
                    "[task #{}] {} — {actor}：状态 → {label}",
                    task.id, task.title
                );
                if !note.is_empty() {
                    let _ = write!(text, "：\n{note}");
                }
                text
            }
        };
        if let Err(e) = self.input_bus.publish(
            owner.clone(),
            AgentInput::steer(vec![ContentBlock::Text { text }]),
        ) {
            tracing::warn!(task = %task.id, owner = %owner, "failed to notify owner: {e}");
        }
    }

    /// 非执行方把任务改为终态时，定向停掉这条任务。
    ///
    /// 目标取内存中「正在跑该任务的会话」与「还留着该任务未消费信封的
    /// 会话」，再加上当前绑定会话（兜底）。`CancelTask` 只撤回本任务的
    /// 排队信封，且仅在在跑轮次属于本任务时才停轮，不误伤同会话其他任务。
    pub(super) async fn cancel_task_turn(&self, task: &Task) {
        let mut targets: Vec<SessionId> = match self.runtime() {
            Some(runtime) => runtime.cancel_targets(&task.id).await,
            None => Vec::new(),
        };
        if let Some(bound) = &task.session_id {
            if !targets.contains(bound) {
                targets.push(bound.clone());
            }
        }
        for session_id in targets {
            if self
                .input_bus
                .publish(
                    session_id.clone(),
                    AgentInput::CancelTask { task_id: task.id },
                )
                .is_err()
            {
                tracing::warn!(task = %task.id, %session_id, "task closed, but cancel could not be delivered");
            }
        }
    }

    /// 任务信封：正文 + 本轮触发输入 + 最近评论 + 带编号的收尾命令。
    async fn envelope(&self, task: &Task, trigger: Option<&Trigger<'_>>) -> Result<String> {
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
            let _ = write!(text, "\n这一轮的输入：\n{}\n", trigger.body);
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
        let id = task.id;
        let contact = if task
            .owner_session_id
            .as_ref()
            .is_some_and(|o| Some(o) != task.session_id.as_ref())
        {
            "联系 owner"
        } else if task
            .creator_session_id
            .as_ref()
            .is_some_and(|c| Some(c) != task.session_id.as_ref())
        {
            "联系发起方"
        } else {
            "记在账本，由人在面板查看"
        };
        // 执行会话自己兼为 creator 或有效 owner 时（自派，或把 owner 设成执行方），
        // 它才有资格直接 done；普通派单只给 review / blocked / comment 三个出口。
        let assignee_can_done = task.session_id.as_ref().is_some_and(|sid| {
            Some(sid) == task.creator_session_id.as_ref() || task.effective_owner() == Some(sid)
        });
        if assignee_can_done {
            let _ = write!(
                text,
                "\n此前已跑 {turns} 轮。一轮结束不等于任务完成；整体目标和正文的完成标准都已满足才报 done，只做了一部分用 review 或 comment：\n  yomi task status done {id} --note \"对照完成标准的结果与验证\"\n  yomi task status review {id} --note \"阶段性交付内容与下一步\"   （交中间成果、想让人或 owner 先看时）\n  yomi task status blocked {id} --on human --reason \"卡在什么上\"   （--on 取 human / dependency / environment）\n\n只是中途知会进展时，用 `yomi task comment {id} \"...\"` {contact}，发完在当前轮继续干。长材料写进文件并给路径；同会话多件任务见 `yomi task list --session --active`。\n"
            );
        } else {
            let _ = write!(
                text,
                "\n此前已跑 {turns} 轮。一轮结束不等于任务完成。交阶段成果或整体验收用下面的 review 命令，提交后结束本轮、等待验收（done 由 owner 或 creator 设置，不能由你直接标 done）：\n  yomi task status review {id} --note \"交付内容与验证结果\"\n  yomi task status blocked {id} --on human --reason \"卡在什么上\"   （--on 取 human / dependency / environment，仅在确实无法继续时用）\n\n只是中途汇报进展、不需要等回复时，用 `yomi task comment {id} \"...\"` {contact}，发完在当前轮继续干，不要因汇报结束本轮。note 和评论里写摘要与路径，长材料写进文件；同会话多件任务见 `yomi task list --session --active`。\n"
            );
        }
        Ok(text)
    }
}
