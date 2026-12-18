//! 任务投递与通知路由：信封组装、会话绑定、owner 回报与定向取消。
//!
//! 账本写入在 [`super::TaskService`]；这里只负责「落库之后发给谁、怎么发」。
//! 规则见 `docs/design/task-communication.md`。

use super::service::{Caller, TaskService};
use crate::agent::AgentInput;
use crate::permission::Level;
use crate::storage::task::{LogAuthor, Task, TaskLog, TaskStatus, TaskTemplate};
use crate::storage::{NewSession, SessionOrigin};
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

/// 发给 owner 的验收/阻塞/状态/接手通知。
///
/// 执行方的普通进展评论不在此列（只记任务账本，不唤醒 owner 模型；owner 被
/// `review`/`blocked` 唤醒时按通知指引 `task show` 或看信封里的最近评论即可看到）。
pub(super) enum OwnerNotice<'a> {
    Review {
        note: &'a str,
        actor: &'static str,
    },
    Blocked {
        label: &'a str,
        reason: &'a str,
        actor: &'static str,
    },
    /// 终态（`done` / `cancelled`）状态回报：不带回复引导。
    Status {
        label: &'a str,
        note: &'a str,
        actor: &'static str,
    },
    /// 非 owner 本人把 `review`/`blocked` 退回 `open` 且已实际投递给执行方后，给有效 owner 的知会。
    Reopen {
        body: &'a str,
        actor: &'static str,
    },
    /// `set-owner` 改派/恢复或 `create` 显式 `--owner` 后给新有效 owner 的通知（让其知道接手与当前状态）。
    OwnerChanged,
}

impl OwnerNotice<'_> {
    /// 状态类断链（交件/阻塞没人收）需要在账本留一条系统说明，避免任务无声卡在
    /// `review`/`blocked`；终态与解封/接手知会只 `warn`，不刷账本。
    fn is_actionable_status(&self) -> bool {
        matches!(self, Self::Review { .. } | Self::Blocked { .. })
    }
}

/// 通知路由解析出的目标会话。
pub(super) struct NotifyTarget {
    pub session_id: SessionId,
    /// 是否来自显式 `owner_session_id`（而非跟随 creator 或回退 creator）。
    pub is_explicit_owner: bool,
    /// 显式 owner 会话已不存在、回退到 creator 时记录原 owner id。
    pub fell_back_from: Option<SessionId>,
}

/// 历史评论在信封里占一行：多行文本会把列表的破折号打断。
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 校验后的调用方：`session` 是调用会话本身，`actor` 是任务归属会话
/// （子代理归到父会话；普通会话两者相同；无会话调用方为 `None`）。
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

/// 一次操作对某任务的各方角色（全部走同一套归属口径，权限与信封文案共用）。
pub(super) struct TaskRoles {
    pub is_human: bool,
    pub is_assignee: bool,
    /// 当前绑定执行方之外的会话仍持有本任务未收口轮次（`assign` 改绑后的旧轮）。
    pub is_open_turn: bool,
    pub is_creator: bool,
    pub is_owner: bool,
}

impl TaskRoles {
    pub fn can_done(&self) -> bool {
        self.is_human || self.is_creator || self.is_owner
    }

    /// 任务相关方（含执行方本人；纯路人第三方 agent 为 false）。
    pub fn is_participant(&self) -> bool {
        self.can_done() || self.is_assignee
    }
}

impl TaskService {
    /// 解析调用方身份：传了 `session_id` 就必须属于本 daemon，否则报错拒绝
    /// （fail-closed：失效的 `$YOMI_SESSION_ID` 不能升级成人权限）；未传会话时
    /// 沿用旧客户端显式给的 `fallback_author`（缺省人）。
    /// 子代理代表父会话行事（子代理不能再派生子代理，至多一层）：归属、
    /// 回报与取消都记到父会话（`actor`）；`is_assignee` 另认 `session` 本人，
    /// 使任务直绑子代理会话时子代理本人也是执行方。
    pub(super) async fn resolve_caller(&self, caller: Caller) -> Result<ResolvedCaller> {
        let raw_sid = caller
            .session_id
            .as_ref()
            .map(|s| s.as_str().trim())
            .filter(|s| !s.is_empty());
        let Some(raw_sid) = raw_sid else {
            return Ok(ResolvedCaller {
                author: caller.fallback_author.unwrap_or(LogAuthor::Human),
                session: None,
                actor: None,
            });
        };
        let sid = SessionId::from(raw_sid);
        let info = self.sessions.get(&sid).await?.ok_or_else(|| {
            KernelError::Task(format!(
                "caller session {sid} does not exist; pass a valid session id, or omit it if you are a human"
            ))
        })?;
        let actor = match (info.origin, info.parent_id) {
            (SessionOrigin::Subagent, Some(parent)) => parent,
            _ => sid.clone(),
        };
        Ok(ResolvedCaller {
            author: LogAuthor::Agent,
            session: Some(sid),
            actor: Some(actor),
        })
    }

    /// 评论或状态操作是否来自当前绑定的执行方（含代表父会话行事的子代理，以及
    /// 直接绑定的子代理会话本身）。必须带有效会话 id；只传 `author=agent` 而无
    /// 会话 id 的匿名调用方不算执行方（否则匿名身份反而比带会话的第三方 agent 权限大）。
    pub(super) fn is_assignee(task: &Task, caller: &ResolvedCaller) -> bool {
        if caller.author != LogAuthor::Agent {
            return false;
        }
        let Some(raw) = &caller.session else {
            return false;
        };
        let bound = task.session_id.as_ref();
        bound == Some(raw) || bound == caller.actor.as_ref()
    }

    /// 汇总调用方在本任务上的全部角色（需要时查一次未收口轮次表）。
    pub(super) async fn roles(&self, task: &Task, caller: &ResolvedCaller) -> Result<TaskRoles> {
        let is_assignee = Self::is_assignee(task, caller);
        let is_open_turn = if is_assignee {
            false
        } else {
            let mut candidates: Vec<SessionId> = Vec::new();
            for sid in [&caller.session, &caller.actor].into_iter().flatten() {
                if !candidates.contains(sid) {
                    candidates.push(sid.clone());
                }
            }
            self.store
                .has_open_turn_for_session(&task.id, &candidates)
                .await?
        };
        Ok(TaskRoles {
            is_human: caller.author == LogAuthor::Human,
            is_assignee,
            is_open_turn,
            is_creator: matches_session(task.creator_session_id.as_ref(), caller),
            is_owner: matches_session(task.effective_owner(), caller),
        })
    }

    /// 校验 owner 目标会话：必须存在且是顶层会话（子代理会话不能做 owner：
    /// 它的文本回复会孤儿转给父会话，而权限主体又对不上，三方错位）。
    pub(super) async fn validate_owner_session(&self, owner: &SessionId) -> Result<()> {
        if owner.is_subagent() {
            return Err(KernelError::Task(format!(
                "owner must be a top-level session, not a subagent session ({owner}); pass its parent session instead"
            )));
        }
        match self.sessions.get(owner).await? {
            Some(info) if info.origin == SessionOrigin::Subagent => {
                Err(KernelError::Task(format!(
                    "owner must be a top-level session, not a subagent session ({owner}); pass its parent session instead"
                )))
            }
            Some(_) => Ok(()),
            None => Err(KernelError::Task(format!("session {owner} does not exist"))),
        }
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
            LogAuthor::Agent => "agent",
            LogAuthor::System => "系统",
        }
    }

    /// 把任务投给它的 assignee。会话不存在就按模板建一个。返回重读过的任务
    /// （首投会把新会话 id 写回去）。
    /// `steer = true`（人/owner/creator 评论、`status open` 重开）：同任务运行中
    /// 纠偏当前轮，异任务或空闲起新轮并记轮次，且能唤醒 `sleep`；
    /// `false`（`create --start`）：排入普通队列逐件独立开轮，不提前唤醒 `sleep`。
    /// 调用方须先在账本提交后 `notify_changed`。
    pub(super) async fn deliver(
        &self,
        task: &Task,
        trigger: Option<Trigger<'_>>,
        steer: bool,
    ) -> Result<Task> {
        let session_id = self.session_for(task).await?;
        // `session_for` 可能新建了会话（首投未绑卡或原绑定会话被回收）：信封按实际
        // 投递目标算绑定归属与 done 资格，不能拿入参里的旧 `session_id`。
        let mut bound_task = task.clone();
        bound_task.session_id = Some(session_id.clone());
        let text = self.envelope(&bound_task, trigger.as_ref()).await?;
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

    /// 解析通知投递目标（纯解析，不打 `warn!`——调用方含只读 `show`/`envelope`）：
    /// 显式 owner 存活用它；显式 owner 已不存在时，回退给「存活、不等于该 owner、且
    /// 不等于任务执行会话（自跳过目标）」的 creator；显式 owner 为空则用存活的 creator。
    /// 都不满足返回 `None`（owner 不做空白重建：重建出的会话没有原渠道绑定与上下文）。
    pub(super) async fn resolve_notify_target(&self, task: &Task) -> Result<Option<NotifyTarget>> {
        if let Some(owner) = &task.owner_session_id {
            if self.sessions.get(owner).await?.is_some() {
                return Ok(Some(NotifyTarget {
                    session_id: owner.clone(),
                    is_explicit_owner: true,
                    fell_back_from: None,
                }));
            }
            if let Some(creator) = &task.creator_session_id {
                if creator != owner
                    && Some(creator) != task.session_id.as_ref()
                    && self.sessions.get(creator).await?.is_some()
                {
                    return Ok(Some(NotifyTarget {
                        session_id: creator.clone(),
                        is_explicit_owner: false,
                        fell_back_from: Some(owner.clone()),
                    }));
                }
            }
            return Ok(None);
        }
        if let Some(creator) = &task.creator_session_id {
            if self.sessions.get(creator).await?.is_some() {
                return Ok(Some(NotifyTarget {
                    session_id: creator.clone(),
                    is_explicit_owner: false,
                    fell_back_from: None,
                }));
            }
        }
        Ok(None)
    }

    /// 向有效 owner 回报执行方的状态变化与接手/解封知会（带 `InputOrigin::TaskNotice`
    /// 的 `Steer`：不在 owner 会话记任务轮次，但把通知来源带进 `Stopped` 供渠道/
    /// 桌面端过滤 DONE 表情与「Task completed」误导信号）。`caller_session` 传实际操作会话（`caller.session`，
    /// 不折算父会话——直绑子代理的任务操作者是子代理，owner 是它的父会话时仍应送达）。
    /// 通知目标不可达或投递通道失败只记 `warn`（`review`/`blocked` 状态类断链另在账本留
    /// 一条系统说明），不影响已落库的账本。
    pub(super) async fn notify_owner(
        &self,
        task: &Task,
        caller_session: Option<&SessionId>,
        notice: OwnerNotice<'_>,
    ) {
        let target = match self.resolve_notify_target(task).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(task = %task.id, "cannot check owner session: {e}");
                None
            }
        };
        let Some(target) = target else {
            self.note_unreachable_owner(
                task,
                &notice,
                "没有存活的 owner/creator 会话（或回退目标即执行方自身）",
            )
            .await;
            return;
        };
        if Some(&target.session_id) == task.session_id.as_ref()
            || Some(&target.session_id) == caller_session
        {
            return;
        }
        let body = match &notice {
            OwnerNotice::Review { note, actor } => {
                let mut text = format!(
                    "[task #{}] {} — {actor}提交待验收（状态 → review）",
                    task.id, task.title
                );
                if !note.is_empty() {
                    let _ = write!(text, "：\n{note}");
                }
                let creator_hint = task
                    .creator_session_id
                    .as_ref()
                    .map(|sid| format!("agent_id 填 {sid}"))
                    .unwrap_or_else(|| "agent_id 填任务发起方会话 id".to_string());
                let _ = write!(
                    text,
                    "\n\n当前为 review（非终态，本条为任务系统通知）。先运行 `yomi task show {id}` 核对正文完成标准与最近日志再验收：\n\
                     通过结案：`yomi task status done {id} --note \"验收结论\"`\n\
                     退回修改或补交付细节：`yomi task comment {id} \"修改要求\"`（你的评论会退回 open（已是 open 则状态不变）并投给当前绑定的执行方）\n\
                     属于人要拍板的验收标准不要直接 comment 问执行方（会触发返工）：本会话有绑定聊天时在回复里写明待确认问题并保持 review；无绑定聊天时用 `post_message`（{creator_hint}）请任务发起方转达，无人确认前保持 review。\n\
                     （本条不记任务轮次。你的纯文本回复不写进账本、也不投递给执行方——只留在本会话记录，有绑定聊天时才发到该聊天。）",
                    id = task.id
                );
                text
            }
            OwnerNotice::Blocked {
                label,
                reason,
                actor,
            } => {
                let mut text = format!(
                    "[task #{}] {} — {actor}报阻塞（状态 → {label}）",
                    task.id, task.title
                );
                if !reason.is_empty() {
                    let _ = write!(text, "：\n{reason}");
                }
                let _ = write!(
                    text,
                    "\n\n若你能回答或协调解锁，用 `yomi task comment {} \"回答/指示\"`（会把任务退回 open 并投给当前绑定的执行方；纯文本回复不会送达执行方）。若只是知会或需要别人处理，忽略本条、不必回复确认。",
                    task.id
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
            OwnerNotice::Reopen { body, actor } => {
                format!(
                    "[task #{}] {} — {actor}退回继续处理（状态 → open）：\n{body}\n\n（任务已重新投给执行方；详情见 `yomi task show {id}`。本条仅为知会，不用回复。）",
                    task.id,
                    task.title,
                    id = task.id
                )
            }
            OwnerNotice::OwnerChanged => {
                let mut text = format!(
                    "[task #{}] {} — 你已被设为 owner（跟进/验收方，当前状态：{}）。",
                    task.id,
                    task.title,
                    task.status.as_str()
                );
                match task.status {
                    TaskStatus::Review => {
                        let _ = write!(
                            text,
                            "任务正在待验收：先运行 `yomi task show {id}` 核对正文完成标准与日志；通过用 `yomi task status done {id} --note \"验收结论\"`，退回修改用 `yomi task comment {id} \"修改要求\"`（你的评论会退回 open 并投给执行方）。",
                            id = task.id
                        );
                    }
                    TaskStatus::Blocked => {
                        let _ = write!(
                            text,
                            "任务当前阻塞中：用 `yomi task show {id}` 看阻塞原因，能回答或协调解锁就用 `yomi task comment {id} \"回答/指示\"`（会退回 open 并投给执行方）。",
                            id = task.id
                        );
                    }
                    _ => {
                        let _ = write!(
                            text,
                            "执行方提交待验收（review）、报阻塞（blocked）或结案时会通知你；执行方的普通评论只记在任务里，可用 `yomi task show {id}` 查看。",
                            id = task.id
                        );
                    }
                }
                text
            }
        };
        let text = match &target.fell_back_from {
            Some(prev) => format!(
                "（显式 owner 会话 {prev} 已不存在，本条暂发 creator；可用 `yomi task set-owner {id} --session <新会话>` 改派 owner）\n\n{body}",
                id = task.id
            ),
            None => body,
        };
        if let Err(e) = self.input_bus.publish(
            target.session_id.clone(),
            AgentInput::Steer {
                content: vec![ContentBlock::Text { text }],
                origin: Some(InputOrigin::TaskNotice { task_id: task.id }),
            },
        ) {
            tracing::warn!(task = %task.id, owner = %target.session_id, "failed to notify owner: {e}");
            let reason = format!("投递通道不可用：{e}");
            self.note_unreachable_owner(task, &notice, &reason).await;
        } else if target.fell_back_from.is_some() {
            tracing::warn!(
                task = %task.id,
                owner = %target.session_id,
                "explicit owner session missing: delivered task notification to fallback creator"
            );
        }
    }

    /// 状态回报断链时在账本留一条系统说明（只针对交件/阻塞这类等人处理的断链），
    /// 打开面板或 `task show` 能直接看到为什么没人收到通知。
    async fn note_unreachable_owner(&self, task: &Task, notice: &OwnerNotice<'_>, reason: &str) {
        if !notice.is_actionable_status() {
            return;
        }
        tracing::warn!(task = %task.id, "owner unreachable: status notification not delivered to any session");
        let entry = TaskLog::comment(
            task.id,
            LogAuthor::System,
            format!(
                "本次状态回报未推送给任何会话（{reason}）；请在面板处理，或用 `yomi task set-owner {} --session <会话>` 指定有效 owner。",
                task.id
            ),
        );
        if let Err(e) = self.store.append_log(&entry).await {
            tracing::warn!(task = %task.id, "failed to log unreachable owner note: {e}");
        } else {
            self.notify_changed(task.id);
        }
    }

    /// 定向处理任务关联的轮次与排队信封：撤回未消费信封，并按 `stop_running`
    /// 决定是否停当前在跑轮次。
    ///
    /// 目标取内存中「正在跑该任务的会话」与「还留着该任务未消费信封的
    /// 会话」，再加上当前绑定会话（兜底）。只动本任务，不误伤同会话其他任务。
    /// `stop_running = false` 用于 `review → done`（执行方交件后仍在写收尾话，
    /// 让它正常说完；`turn_ended` 仍按原轮 `completed` 收口）。
    /// `exclude_session` 传发起本次状态变更的 `caller.session`（它自己的当前轮正执行
    /// 这条 RPC，不自停）；子代理代父会话操作时只排除子代理自身，仍停父会话执行轮。
    pub(super) async fn cancel_task_turn(
        &self,
        task: &Task,
        stop_running: bool,
        exclude_session: Option<&SessionId>,
    ) {
        let cutoff = chrono::Utc::now();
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
            if exclude_session.is_some_and(|ex| ex == &session_id) {
                continue;
            }
            if self
                .input_bus
                .publish(
                    session_id.clone(),
                    AgentInput::CancelTask {
                        task_id: task.id,
                        stop_running,
                        cutoff,
                    },
                )
                .is_err()
            {
                tracing::warn!(task = %task.id, %session_id, "task closed, but cancel could not be delivered");
            }
        }
    }

    /// 执行会话自己是否有 `done` 资格（与 `status done` 的 `can_done` 完全同口径：
    /// 子代理经 `actor` 匹配父会话 creator / 有效 owner）。
    async fn actor_of_session(&self, sid: &SessionId) -> Result<SessionId> {
        Ok(match self.sessions.get(sid).await? {
            Some(info) => match (info.origin, info.parent_id) {
                (SessionOrigin::Subagent, Some(parent)) => parent,
                _ => sid.clone(),
            },
            None => sid.clone(),
        })
    }

    async fn session_can_done(&self, task: &Task, sid: &SessionId) -> Result<bool> {
        let actor = self.actor_of_session(sid).await?;
        let caller = ResolvedCaller {
            author: LogAuthor::Agent,
            session: Some(sid.clone()),
            actor: Some(actor),
        };
        Ok(matches_session(task.creator_session_id.as_ref(), &caller)
            || matches_session(task.effective_owner(), &caller))
    }

    /// 任务信封：正文 + 本轮触发输入 + 最近评论 + 最近一条状态说明 + 上一次异常结局（如有）
    /// + 与实际通知效果一致的收尾命令。
    async fn envelope(&self, task: &Task, trigger: Option<&Trigger<'_>>) -> Result<String> {
        // 评论与状态说明各走专用查询：纯轮次/状态日志再多也不会把评论挤光。
        let comments = self
            .store
            .list_comments(&task.id, ENVELOPE_COMMENTS + 1)
            .await?;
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
        let history: Vec<&TaskLog> = comments
            .iter()
            .filter(|entry| trigger.is_none_or(|trigger| entry.seq != trigger.seq))
            .take(ENVELOPE_COMMENTS)
            .collect();
        if !history.is_empty() {
            text.push_str("\n更早的评论（旧 → 新）：\n");
            for entry in history.iter().rev() {
                let who = match entry.author {
                    LogAuthor::Human => "人",
                    LogAuthor::System => "系统",
                    LogAuthor::Agent => {
                        // `entry.session_id` 记实际操作会话；owner/creator 另比归属 `actor`，
                        // 使直绑子代理自己的评论命中执行方、owner 子代理代发的评论仍标 owner。
                        let entry_actor = match entry.session_id.as_ref() {
                            Some(sid) => Some(self.actor_of_session(sid).await?),
                            None => None,
                        };
                        if entry.session_id.is_some()
                            && entry.session_id.as_ref() == task.session_id.as_ref()
                        {
                            "你（执行方）"
                        } else if entry_actor.is_some()
                            && entry_actor.as_ref() == task.effective_owner()
                        {
                            "owner"
                        } else if entry_actor.is_some()
                            && entry_actor.as_ref() == task.creator_session_id.as_ref()
                        {
                            "creator"
                        } else {
                            "agent"
                        }
                    }
                };
                let _ = writeln!(
                    text,
                    "- {} {who}：{}",
                    entry.created_at.format("%m-%d %H:%M"),
                    one_line(entry.body.trim())
                );
            }
        }
        // 交付说明 / 阻塞原因 / 重开说明都写在 status 日志 body 里（不在评论表）：
        // 换会话、会话被删重建或压缩后，上轮交付与阻塞上下文靠这段兜底找回。
        // 排除本轮 trigger 对应的 seq，避免同一句 note 打印两遍。
        if let Some(st) = self
            .store
            .last_status_note(&task.id, trigger.map(|t| t.seq))
            .await?
        {
            let _ = write!(
                text,
                "\n最近一条状态说明（status → {}，{}）：\n{}\n",
                st.reason.as_deref().unwrap_or(""),
                st.created_at.format("%m-%d %H:%M"),
                st.body.trim()
            );
        }
        // 单独查最近一次收口：日志窗口有限，一轮里写了五十条评论时
        // 在窗口里找会指到更早那一轮。completed 是常态，写了没有增量信息；
        // 只保留 failed/tool_loop 等异常结局供参考。措辞限定「上一次已收口」，
        // 轮内 steer 追加时也不会被误读成当前轮已经结束。
        if let Some(reason) = self
            .store
            .last_turn_end(&task.id)
            .await?
            .filter(|r| r.as_deref().is_some_and(|s| s != "completed"))
        {
            let _ = write!(
                text,
                "\n上一次已收口轮次的异常结局：{}（非任务结案，供参考）\n",
                reason.as_deref().unwrap_or("unknown")
            );
        }
        let id = task.id;
        // 通知效果按真实路由算（含显式 owner 缺失回退 creator、owner==执行方自跳过），
        // 不说「联系发起方」却谁都不发的误导话。
        let notify_label: Option<&'static str> = match self.resolve_notify_target(task).await? {
            Some(t) if Some(&t.session_id) != task.session_id.as_ref() => {
                Some(if t.is_explicit_owner {
                    "owner"
                } else {
                    "creator（发起方）"
                })
            }
            _ => None,
        };
        let review_effect = match notify_label {
            Some(who) => format!("通知 {who}，提交后结束本轮等反馈"),
            None if task.owner_session_id.is_some()
                && task.owner_session_id.as_ref() == task.session_id.as_ref() =>
            {
                "owner 是你自己（不另发通知），提交后结束本轮".to_string()
            }
            None => "不通知任何会话，留在 review 等人查看，提交后结束本轮".to_string(),
        };
        // 执行方普通评论一律只记账不推送（不唤醒 owner 模型），信封如实说明。
        let comment_effect = "只记账、不推送 owner，owner 被 review/blocked 唤醒后可见";

        // 执行会话自己兼为 creator 或有效 owner（含子代理代表父会话）时，它才有资格
        // 直接 done；普通派单只给 review / blocked / comment 三个出口，且不出现
        // `yomi task status done` 完整命令串（防模型照抄）。
        let assignee_can_done = match task.session_id.as_ref() {
            Some(sid) => self.session_can_done(task, sid).await?,
            None => false,
        };
        let headline = if assignee_can_done {
            "整体目标和完成标准都满足才报 done：".to_string()
        } else {
            "done 由 owner、creator 或人标，你不能直接标 done：".to_string()
        };
        text.push_str(&format!("\n一轮结束不等于任务结案；{headline}\n"));
        if assignee_can_done {
            text.push_str(&format!(
                "  yomi task status done {id} --note \"对照完成标准的结果与验证\"   （整体目标与完成标准都满足时结案）\n"
            ));
        }
        text.push_str(&format!(
            "  yomi task status review {id} --note \"交付内容与验证结果\"   （交成果/阶段成果等验收；{review_effect}）\n"
        ));
        text.push_str(&format!(
            "  yomi task status blocked {id} --on human --reason \"卡在什么上\"   （需对方答复/拍板/外部恢复才用；--on 取 human / dependency / environment；报完结束本轮，别 sleep 轮询）\n"
        ));
        text.push_str(&format!(
            "\n普通进展用 `yomi task comment {id} \"进展摘要\"`（{comment_effect}），发完接着干、别结束本轮；要 owner 处理就报 review / blocked。结论写进 note/reason（最终回复不进账本），长材料写文件留路径。参数与完整规则见 `yomi doc tasks`（或 `yomi task status --help`）；完整历史见 `yomi task show {id}`，同会话任务见 `yomi task list --session --active`。\n"
        ));
        Ok(text)
    }
}
