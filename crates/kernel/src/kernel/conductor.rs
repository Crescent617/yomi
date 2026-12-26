use std::sync::Arc;

use dashmap::DashMap;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::agent::AgentShared;
use crate::agent::{Agent, AgentInput, AgentSpawnArgs, AgentState};
use crate::comms::{EventBus, InputBus, InputBusSubscriber, Mailbox};
use crate::event::{
    AgentEvent, AgentStatus, BtwEndReason, BtwEvent, Event, InternalEvent, StopReason,
};
use crate::kernel::btw::BtwTracker;
use crate::kernel::persist_pool;
use crate::notification::{AgentActivity, Notification, NotificationBus};
use crate::types::{Message, SessionId};

/// 唯一管理 Agent 生命周期的地方。
/// `InputBus` 的唯一消费者，负责 Mailbox 管理、Agent lazy spawn、Cancel 分发。
pub struct Conductor {
    agent_shared: Arc<AgentShared>,
    config: crate::config::ConfigStore,
    active: DashMap<SessionId, ActiveAgent>,
    mailboxes: DashMap<SessionId, Arc<Mailbox>>,
    rx: std::sync::Mutex<Option<InputBusSubscriber>>,
    event_bus: Arc<EventBus>,
    input_bus: Arc<InputBus>,
    data_dir: std::path::PathBuf,
    /// Per-session spawn lock to prevent duplicate agent creation races.
    spawn_locks: DashMap<SessionId, Arc<tokio::sync::Mutex<()>>>,
    notification_bus: Arc<NotificationBus>,
    /// Intake 闸（kernel `stop()` 第一步 cancel）：关闭后 `wake_agent`
    /// 不再 spawn——关停窗口内 run 集合只减不增（outside-in 关停）。
    intake: tokio_util::sync::CancellationToken,
    /// 会话树根级别单元：一棵树一个条目（键 = 根会话 id）。根的
    /// PermissionState 与子会话共享同一单元，改树根级别全树即时生效；
    /// 子会话不持有自己的级别（session 记录里 `auto_approve_level` 为
    /// NULL）。会话删除（墓碑）时清除；进程重启后按记录重建。
    tree_levels: DashMap<SessionId, Arc<tokio::sync::RwLock<crate::permission::Level>>>,
    /// 旁问跟踪器（在飞句柄 + 事件流半截镜像；见 `kernel::btw`）。
    /// 旁问与 agent 生命周期无关——由 conductor 直接应答。
    btw: Arc<BtwTracker>,
    /// 已删除会话的墓碑：`delete_session` 先立碑再发 Cancel。wind-down
    /// 期间到达的新输入据此被丢弃（而不是触发 ghost respawn 给已删
    /// 会话跑完整 turn）。会话 id 不复用（ULID），墓碑永久有效；
    /// 量 = 删除次数，可忽略。
    deleted_sessions: dashmap::DashSet<SessionId>,
}

impl Conductor {
    /// 当前生效的 agent 配置（每处现读快照：reload 后下一条消息/下一轮迭代即生效）。
    fn cfg(&self) -> Arc<crate::config::Snapshot> {
        self.config.get()
    }

    /// Live session 的共享权限状态（`yomi tool call` 嵌套执行用）：
    /// 命中则沿用——「remember always approve」等运行时记忆对嵌套调用
    /// 同样生效；未命中（session 不在跑）返回 `None`，调用方按
    /// session 记录重建。
    pub(crate) fn active_permission_state(
        &self,
        session_id: &SessionId,
    ) -> Option<crate::permission::PermissionState> {
        self.active
            .get(session_id)
            .and_then(|a| a.permission_state.clone())
    }

    /// 标记会话已删除（幂等）。详见 `deleted_sessions` 字段注释。
    pub fn tombstone_session(&self, session_id: &SessionId) {
        self.deleted_sessions.insert(session_id.clone());
        // 树级别单元随会话删除：在跑的子会话仍持有 Arc 克隆不受影响，
        // 但它们不再跟随任何更新（父级已不存在，语义上回落到自身最后
        // 已知级别），重建时按新树重新解析。
        self.tree_levels.remove(session_id);
    }

    /// 按 session 记录构建权限状态。级别属于会话树：根会话持有树的
    /// 级别单元（首次 spawn 按记录初始化，此后与记录同步更新），
    /// `sub_*` 会话共享父级的单元——spawn 晚于级别改动天然拿新值，
    /// 在跑的随共享单元即时生效，无需级联或快照复制。
    ///
    /// 防御分支：父级单元缺失时（正常路径 subagent 工具只在父级在跑
    /// 时可调，必命中）按父级记录新建；父级记录也不可解析（记录缺失/
    /// 无 store）时回落 `Caution`——方向是偏保守（多要确认），不会
    /// 悄悄放大自动批准。
    pub(crate) async fn build_permission_state(
        &self,
        info: Option<&crate::storage::SessionInfo>,
    ) -> crate::permission::PermissionState {
        use crate::permission::Level;
        let record_level = |i: &crate::storage::SessionInfo| {
            i.auto_approve_level
                .as_deref()
                .and_then(|s| s.parse::<Level>().ok())
                .unwrap_or_default()
        };
        let Some(info) = info else {
            return crate::permission::PermissionState::new(Level::default());
        };
        if info.id.0.starts_with(crate::types::SUB_PREFIX) {
            // 竞态下两个并发构建必须为同一父级共享 map 里的同一单元：
            // entry 原子占位，随后用父级记录读数校准（记录是持久真源）。
            // 此处是子会话先于根 spawn 的兜底（如重启后子会话经
            // post_message 恢复）；与 set_permission_level 完全交错的最坏
            // 窗口在毫秒级，且在下一次 set 时收敛（set 总是先写记录）。
            let Some(parent) = info.parent_id.clone() else {
                return crate::permission::PermissionState::new(Level::Caution);
            };
            // 命中父级单元即共享（根 spawn 时建的，值以根为准）；未命中
            // 才走兜底：entry 原子占位（防并发构建各建各的、一个被 evict
            // 成孤儿），随后按父级记录校准——记录是持久真源，与
            // set_permission_level 完全交错的最坏窗口毫秒级，且在下一次
            // set 时收敛（set 总是先写记录）。
            let cell = match self.tree_levels.get(&parent) {
                Some(cell) => cell.clone(),
                None => {
                    let cell = self
                        .tree_levels
                        .entry(parent.clone())
                        .or_insert_with(|| {
                            Arc::new(tokio::sync::RwLock::new(Level::Caution))
                        })
                        .clone();
                    let level = match &self.agent_shared.session_store {
                        Some(store) => store
                            .get(&parent)
                            .await
                            .ok()
                            .flatten()
                            .and_then(|i| {
                                i.auto_approve_level
                                    .as_deref()
                                    .and_then(|s| s.parse().ok())
                            })
                            .unwrap_or(Level::Caution),
                        None => Level::Caution,
                    };
                    *cell.write().await = level;
                    cell
                }
            };
            return crate::permission::PermissionState::with_shared_level(cell);
        }
        let cell = self
            .tree_levels
            .entry(info.id.clone())
            .or_insert_with(|| {
                Arc::new(tokio::sync::RwLock::new(record_level(info)))
            })
            .clone();
        crate::permission::PermissionState::with_shared_level(cell)
    }
}

pub struct ActiveSessionSnapshot {
    pub session_id: SessionId,
    pub state: AgentState,
}

/// spawn 与旁问共用的会话上下文（`resolve_session_context` 的产物）：
/// 历史、prompt、skills、工具集输入——旁问快照与主 loop 同源的载体。
struct SessionContext {
    /// 解析会话上下文时的那份配置快照：prompt、工具位、spawn 参数全用它，
    /// 一次工作单元只读一次（reload 落在中间不会拼出半新半旧的组合）。
    cfg: Arc<crate::config::Snapshot>,
    history: Vec<Arc<Message>>,
    /// dangling 工具批关账合成的 cancelled 结果（未落盘——落盘是
    /// spawn 的修复职责，在 `wake_agent` 完成；旁问是只读观察者，
    /// 只用内存关账后的 history）。
    closed: Vec<Message>,
    session_info: Option<crate::storage::SessionInfo>,
    cwd: std::path::PathBuf,
    /// 所属项目的自定义指令（`projects.instruction`），透传给 `SystemPromptBuilder`。
    project_instruction: Option<String>,
    /// 组装好的系统提示（spawn 与旁问共用同一份，避免两条路径漂移）。
    base_prompt: String,
    base_clone: Arc<AgentShared>,
    skills: Vec<Arc<crate::skill::Skill>>,
    tool_blocklist: Vec<String>,
    tool_flags: crate::tools::ToolFlags,
    ext_tools: Vec<Arc<dyn crate::tools::Tool>>,
}

struct ActiveAgent {
    handle: JoinHandle<()>,
    cancel_token: crate::agent::CancelToken,
    /// 活状态镜像（agent context 的 watch 接收端，写入即同步——不经
    /// 事件循环，条目移除前摘除也不会冻结）。
    state: tokio::sync::watch::Receiver<AgentState>,
    /// 在跑轮次的实时镜像：`CancelTask` 与 `running` 据此认领任务归属。
    turn_origin: tokio::sync::watch::Receiver<Option<crate::agent::ActiveTurn>>,
    permission_state: Option<crate::permission::PermissionState>,
}

impl ActiveAgent {
    /// 当前持有的任务轮次：出队即同步认领、`Stopped` 发射时清空，
    /// 因此覆盖开轮落库与收尾阶段；已退出的 agent 不算在跑。
    fn active_task(&self) -> Option<(crate::types::TaskId, chrono::DateTime<chrono::Utc>)> {
        if self.handle.is_finished() {
            return None;
        }
        let turn = self.turn_origin.borrow();
        let turn = turn.as_ref()?;
        match turn.origin {
            crate::types::InputOrigin::Task { task_id, .. } => Some((task_id, turn.claimed_at)),
            crate::types::InputOrigin::Cron { .. }
            | crate::types::InputOrigin::TaskNotice { .. } => None,
        }
    }
}

#[async_trait::async_trait]
impl crate::tasks::TaskRuntime for Conductor {
    fn active_turns(
        &self,
    ) -> Vec<(
        crate::types::TaskId,
        SessionId,
        chrono::DateTime<chrono::Utc>,
    )> {
        self.active
            .iter()
            .filter_map(|a| {
                let (tid, since) = a.active_task()?;
                Some((tid, a.key().clone(), since))
            })
            .collect()
    }

    fn running_task_of(&self, session_id: &SessionId) -> Option<crate::types::TaskId> {
        self.active
            .get(session_id)?
            .active_task()
            .map(|(tid, _)| tid)
    }

    async fn cancel_targets(&self, task_id: &crate::types::TaskId) -> Vec<SessionId> {
        // 信封只从 mailbox → active 单向迁移：先查 mailbox 再查 active，
        // 正在取出的信封必中其一。先克隆句柄再 await，不持分片锁跨 await。
        let mailboxes: Vec<(SessionId, Arc<Mailbox>)> = self
            .mailboxes
            .iter()
            .map(|e| (e.key().clone(), Arc::clone(e.value())))
            .collect();
        let mut targets = Vec::new();
        for (sid, mb) in mailboxes {
            if mb.has_task(*task_id).await {
                targets.push(sid);
            }
        }
        for entry in self.active.iter() {
            if !targets.contains(entry.key())
                && entry.active_task().is_some_and(|(tid, _)| tid == *task_id)
            {
                targets.push(entry.key().clone());
            }
        }
        targets
    }
}

impl Conductor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent_shared: Arc<AgentShared>,
        config: crate::config::ConfigStore,
        rx: InputBusSubscriber,
        event_bus: Arc<EventBus>,
        input_bus: Arc<InputBus>,
        data_dir: std::path::PathBuf,
        notification_bus: Arc<NotificationBus>,
        intake: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            agent_shared,
            config,
            active: DashMap::new(),
            mailboxes: DashMap::new(),
            rx: std::sync::Mutex::new(Some(rx)),
            btw: Arc::new(BtwTracker::new(Arc::clone(&event_bus))),
            event_bus,
            input_bus,
            data_dir,
            spawn_locks: DashMap::new(),
            notification_bus,
            intake,
            deleted_sessions: dashmap::DashSet::new(),
            tree_levels: DashMap::new(),
        }
    }

    pub async fn run(self: Arc<Self>, shutdown: tokio_util::sync::CancellationToken) {
        let mut rx = self
            .rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("Conductor::run already called");
        let mut subscriber = self.event_bus.subscribe_all();
        let mut cleanup_interval = tokio::time::interval(std::time::Duration::from_mins(10));

        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    tracing::info!("Conductor shutting down, cancelling all active agents");
                    // 在飞旁问统一补终态掐断（bus 即将拆除，Done 先走）。
                    self.btw.abort_all(&BtwEndReason::Cancelled);
                    // intake 闸已先关（kernel `stop()` 第一步），active
                    // 只减不增；过闸在飞的 spawn 晚一拍落入，轮询补杀
                    // 直到全部落地（卡死工具按既有 detach 哲学放行）。
                    let cap = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                    loop {
                        for agent in &self.active {
                            agent.cancel_token.cancel_for_shutdown();
                        }
                        if self.active.iter().all(|a| a.handle.is_finished()) {
                            break;
                        }
                        if tokio::time::Instant::now() >= cap {
                            tracing::warn!("conductor shutdown: agents still winding down; detaching");
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    break;
                }
                Some((sid, input)) = rx.recv() => {
                    let this = Arc::clone(&self);
                    tokio::spawn(async move {
                        this.handle_input(sid, input).await;
                    });
                }
                Some((sid, envelope)) = subscriber.recv() => {
                    // 旁问的事件流半截镜像（Chunk 累计/落盘清除；无独立 task）。
                    self.btw.observe(&sid, &envelope.event);
                    let event_id = envelope.event_id.to_string();
                    if let Event::Agent(event) = &envelope.event {
                        if let Some(activity) = pet_activity(event) {
                            let _ = self.notification_bus.send(Notification::AgentActivity {
                                session_id: sid.clone(),
                                event_id,
                                activity,
                            });
                        }
                    }
                    match envelope.event {
                        Event::Agent(AgentEvent::MailboxChanged { steer, queued }) => {
                            let _ = self.notification_bus.send(Notification::MailboxChanged {
                                session_id: sid.clone(),
                                steer,
                                queued,
                            });
                        }
                        Event::Agent(AgentEvent::StateChanged { state }) => {
                            // 活跃状态镜像由 agent context 的 watch 直供
                            //（不再经本循环同步——移除条目后镜像冻结、
                            // 延等判定失效的 R2 根治）。
                            let _ = self.notification_bus.send(Notification::StateChanged {
                                session_id: sid.clone(),
                                status: state,
                            });
                        }
                        Event::Internal(InternalEvent::MessageAdded { message }) => {
                            // 落盘走持久化池（2026-08-22 洪峰丢回复根
                            // 治）：dispatch 同步入队即返，慢 IO 写不
                            // 再堵事件循环（旧 inline append 在 91 会
                            // 话洪峰下把 256 深 bus 队列打爆丢件）。顺
                            // 序不变式 = 单循环顺序 dispatch + 池 per-
                            // key FIFO + `Stopped` 臂 wait_idle。
                            if let Some(ref pool) = self.agent_shared.persist_pool {
                                if message.role != crate::types::Role::System {
                                    pool.dispatch(
                                        &sid,
                                        persist_pool::PersistJob::Append((*message).clone()),
                                    );
                                }
                            }
                        }
                        Event::Internal(InternalEvent::MessageReplaced { messages }) => {
                            if let Some(ref pool) = self.agent_shared.persist_pool {
                                let to_persist: Vec<crate::types::Message> = messages
                                    .iter()
                                    .map(|m| (**m).clone())
                                    .filter(|m| m.role != crate::types::Role::System)
                                    .collect();
                                pool.dispatch(&sid, persist_pool::PersistJob::Replace(to_persist));
                            }
                            let _ = self.event_bus.publish(
                                sid.clone(),
                                crate::event::Envelope::new(
                                    sid.clone(),
                                    crate::event::Event::Agent(crate::event::AgentEvent::MessageReplaced { session_id: sid.clone() }),
                                ),
                            );
                        }
                        Event::Tool(crate::event::ToolEvent::Metadata { message_id, tool_id, metadata }) => {
                            if let Some(ref pool) = self.agent_shared.persist_pool {
                                let placeholder = Arc::new(crate::types::Message {
                                    id: message_id.clone(),
                                    role: crate::types::Role::Internal,
                                    content: vec![],
                                    tool_call_id: Some(tool_id),
                                    metadata: Some(metadata),
                                    ..Default::default()
                                });
                                // Persist tool metadata through the same MessageAdded path as
                                // other messages. Internal metadata is not a conversation
                                // boundary, so the server keeps its replay buffer intact.
                                let envelope = crate::event::Envelope::new(
                                    sid.clone(),
                                    crate::event::Event::Internal(
                                        crate::event::InternalEvent::MessageAdded {
                                            message: Arc::clone(&placeholder),
                                        },
                                    ),
                                );
                                if let Err(e) = self.event_bus.publish(sid.clone(), envelope) {
                                    tracing::warn!("Failed to publish metadata MessageAdded for session={sid}: {e}, falling back to direct persist");
                                    pool.dispatch(
                                        &sid,
                                        persist_pool::PersistJob::Append((*placeholder).clone()),
                                    );
                                }
                            }
                        }
                        Event::Agent(AgentEvent::Lifecycle {
                            state: AgentStatus::Stopped { reason, .. },
                        }) => {
                            // 转运/收尾前显式排空该 session 的落盘队
                            // 列——"最终答案必落盘"从旧的循环时序隐含
                            // 保证变成断言式保证（上界与降级见
                            // `wait_drained`）。阻塞上界 30s/次的权
                            // 衡（fresh-eyes 复审）：store 病态 + 连
                            // 续 Stopped 会队头阻塞——宁慢不丢（病态
                            // 下 warn 可见；比慢盘丢件更可控）。
                            if let Some(ref pool) = self.agent_shared.persist_pool {
                                persist_pool::wait_drained(pool, &sid, "orphan forwarding")
                                    .await;
                            }
                            self.maybe_forward_orphan(&sid, reason);
                        }
                        _ => {}
                    }
                }
                _ = cleanup_interval.tick() => {
                    self.active.retain(|_sid, agent| !agent.handle.is_finished());
                    // 清理没有活跃 agent 且 mailbox 为空的 session，防止内存泄漏
                    self.mailboxes.retain(|sid, mb| {
                        self.active.contains_key(sid) || !mb.is_empty()
                    });
                    // 旁问跟踪器：清已完成句柄与无归属的锁/partial。
                    self.btw.retain(|sid| {
                        self.active.contains_key(sid) || self.mailboxes.contains_key(sid)
                    });
                    // 清理已完成 spawn 或不会再被唤醒的 session 的锁。
                    // 保留既没有活跃 agent 但 mailbox 仍在的 session（未来还会 spawn）。
                    self.spawn_locks.retain(|sid, _| {
                        !self.active.contains_key(sid) && self.mailboxes.contains_key(sid)
                    });
                }
                else => break,
            }
        }
    }

    pub fn get_state(&self, sid: &SessionId) -> Option<AgentState> {
        self.active.get(sid).map(|a| *a.state.borrow())
    }

    /// Whether the session's agent task is live and in an active (non-idle)
    /// run. Used by the channel observability watchdog: a long tool call
    /// keeps the agent in `ExecutingTool` (alive), so liveness — unlike an
    /// event-gap timeout — never false-positives on slow tools.
    pub fn is_running(&self, sid: &SessionId) -> bool {
        self.active.get(sid).is_some_and(|agent| {
            !agent.handle.is_finished() && *agent.state.borrow() != AgentState::Idle
        })
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// IDs of sessions with a live in-memory agent, in any state (including
    /// idle agents within their unload grace period). Auto gc excludes these
    /// so a live agent never has its session data pulled out from under it —
    /// a surviving agent would recreate data files the next orphan sweep
    /// would then delete.
    pub fn loaded_session_ids(&self) -> Vec<SessionId> {
        self.active
            .iter()
            .map(|agent| agent.key().clone())
            .collect()
    }

    /// daemon 关停专用：取消全部 agent 并等它们真正退出——与 /stop 的
    /// 5s detach 分叉：关停没有交互响应诉求，只有"别截断 turn 收尾"
    /// 诉求（2026-09-21 评审 M1 根治：此前经 `input_bus` 走 /stop 臂，
    /// 条目先移除、等待悬空，进程在 `turn_end` hook 链途中退出）。
    /// 原地取消后移除并并行等待（`join_all`，wall time = 最慢一条），
    /// 总上界 35s（一条 hook 的 30s 硬顶 + 余量）——idle agent 毫秒
    /// 即退，只有收尾中的才吃宽限。
    /// 返回取消时是否有非 idle 的 agent（调用方据此决定要不要留终
    /// 态事件投递 grace；纯 idle 关停零开销）。
    pub async fn shutdown_all_agents(&self) -> bool {
        let sids: Vec<SessionId> = self.active.iter().map(|e| e.key().clone()).collect();
        let mut handles = Vec::new();
        let mut had_active_run = false;
        for sid in sids {
            if let Some((_, agent)) = self.active.remove(&sid) {
                had_active_run = had_active_run || *agent.state.borrow() != AgentState::Idle;
                agent.cancel_token.cancel_for_shutdown();
                handles.push(agent.handle);
            }
        }
        if handles.is_empty() {
            return false;
        }
        tracing::info!(count = handles.len(), "cancelling agents before shutdown");
        if tokio::time::timeout(
            std::time::Duration::from_secs(35),
            futures::future::join_all(handles),
        )
        .await
        .is_err()
        {
            tracing::warn!("timed out waiting for agents to wind down; continuing shutdown");
        }
        had_active_run
    }

    /// Snapshot sessions whose agent task is still live and not idle.
    pub fn running_sessions(&self) -> Vec<ActiveSessionSnapshot> {
        self.active
            .iter()
            .filter_map(|agent| {
                if agent.handle.is_finished() {
                    return None;
                }
                let state = *agent.state.borrow();
                (state != AgentState::Idle).then(|| ActiveSessionSnapshot {
                    session_id: agent.key().clone(),
                    state,
                })
            })
            .collect()
    }

    /// Update the permission level for a live session (real-time).
    /// `sid` 必须是树根（kernel 层已把 sub 重定向到父级）：根的
    /// PermissionState 与子会话共享树级别单元，写单元即全树生效。
    /// 树根可能已退出 agent 循环而子会话仍在跑，此时树单元是唯一
    /// 还挂着的写入口，两个都写（同一 Arc，值相同）。
    /// Returns `true` if any live state was updated.
    pub async fn set_permission_level(
        &self,
        sid: &SessionId,
        level: crate::permission::Level,
    ) -> bool {
        let mut updated = false;
        if let Some(agent) = self.active.get(sid) {
            if let Some(ref ps) = agent.permission_state {
                ps.set_auto_approve_level(level).await;
                tracing::info!("Permission level updated in-memory for {}", sid.0);
                updated = true;
            }
        }
        if let Some(cell) = self.tree_levels.get(sid) {
            *cell.write().await = level;
            updated = true;
        }
        updated
    }

    async fn handle_input(&self, sid: SessionId, input: AgentInput) {
        // 墓碑会话：普通输入直接丢弃（含 mailbox 一并清掉），避免
        // wind-down 期间的新输入触发 ghost respawn——已删会话不该再
        // 跑 turn。Cancel/Shutdown 豁免：delete_session 自己发的
        // Cancel 要正常走完取消路径。
        if !matches!(
            input,
            AgentInput::Cancel | AgentInput::Shutdown | AgentInput::CancelTask { .. }
        ) && self.deleted_sessions.contains(&sid)
        {
            if let Some(mb) = self.mailboxes.get(&sid) {
                mb.clear().await;
                self.emit_mailbox_changed(&sid, mb.value()).await;
            }
            tracing::debug!(session = %sid.0, "dropped input for tombstoned session");
            return;
        }
        match input {
            input @ (AgentInput::Cancel | AgentInput::Shutdown) => {
                let mailbox = self.mailboxes.get(&sid).map(|mb| Arc::clone(&mb));
                self.cancel_active(&sid, mailbox, matches!(input, AgentInput::Shutdown), true)
                    .await;
            }
            AgentInput::CancelTask {
                task_id,
                stop_running,
                cutoff,
            } => {
                let mailbox = self.mailboxes.get(&sid).map(|mb| Arc::clone(&mb));
                // 先撤掉签发水位前尚未消费的本任务信封，其他任务与水位后新投的信封不动。
                if let Some(ref mb) = mailbox {
                    if mb.retract_task(task_id, cutoff).await > 0 {
                        self.emit_mailbox_changed(&sid, mb).await;
                    }
                }
                // `stop_running` 为假（`review → done`）只撤排队信封，让正在写
                // 收尾话的执行轮正常结束；为真且当前在跑轮次确属本任务、且认领早于
                // 签发水位时才停轮（水位后重开新起的轮不被迟到的旧取消误停），
                // 在跑别的任务或普通对话时不打扰当前 run。
                if stop_running {
                    let running_this = self
                        .active
                        .get(&sid)
                        .and_then(|a| a.active_task())
                        .is_some_and(|(tid, claimed_at)| tid == task_id && claimed_at <= cutoff);
                    if running_this {
                        self.cancel_active(&sid, mailbox, false, false).await;
                    }
                }
            }
            // PermissionResponse and AskUserResponse are consumed directly by
            // Checker / AskUserTool via input_bus subscription; do not queue them.
            AgentInput::PermissionResponse { .. } | AgentInput::AskUserResponse { .. } => {}
            // 旁问：conductor 直接应答（只读公共源的快照旁路）——不起
            // agent、不进 mailbox，与主 run 及 agent 生命周期结构性隔离
            // （见 `kernel::btw`）。
            AgentInput::Btw {
                request_id,
                question,
            } => {
                self.start_btw(sid, request_id, question).await;
            }
            input => {
                // 图片落盘 + 绝对路径标注（当前轮进模型即可 Read/文件
                // 操作；历史读回经 inline_assets_in_message 有同款标注）。
                let input = match input {
                    AgentInput::User { content, origin } => AgentInput::User {
                        content: crate::utils::asset::process_image_blocks(content, &self.data_dir)
                            .await,
                        origin,
                    },
                    AgentInput::Steer {
                        content,
                        origin,
                        user_initiated,
                    } => AgentInput::Steer {
                        content: crate::utils::asset::process_image_blocks(content, &self.data_dir)
                            .await,
                        origin,
                        user_initiated,
                    },
                    other => other,
                };
                let mb = self
                    .mailboxes
                    .entry(sid.clone())
                    .or_insert_with(|| Arc::new(Mailbox::new()))
                    .clone();

                mb.push(input).await;
                self.emit_mailbox_changed(&sid, &mb).await;
                // User activity (message/steer/queue): refresh the session's
                // recency so session lists order by real use, not creation.
                if let Some(store) = &self.agent_shared.session_store {
                    if let Err(e) = store.touch(&sid).await {
                        tracing::warn!("failed to touch session={sid}: {e}");
                    }
                }
                self.wake_agent(&sid, mb).await;
            }
        }
    }

    /// 取消当前活跃 agent 并等其退出，随后按 mailbox 余量唤醒新 agent。
    /// `clear_all = true`（`/stop`、Shutdown）清空整个 mailbox；
    /// `false`（`CancelTask` 停轮分支）保留其他任务的排队信封，仅由调用方
    /// 预先撤回本任务项。
    async fn cancel_active(
        &self,
        sid: &SessionId,
        mailbox: Option<Arc<Mailbox>>,
        shutdown: bool,
        clear_all: bool,
    ) {
        if let Some(agent) = self.active.get(sid) {
            // Shutdown（kernel 关停）与 /stop 同路径，但取消令牌带 shutdown
            // 归因——终态与上下文标记可区分两者。
            if shutdown {
                agent.cancel_token.cancel_for_shutdown();
            } else {
                agent.cancel_token.cancel();
            }
        }
        // 旁问与 start 串行（同一把 per-session 锁）：bump 代际让 prepare
        // 窗口内的 start 放弃 spawn，再掐在飞流。仅会话级取消中止旁问，
        // `CancelTask` 只停单个任务，不打断独立的只读旁问。
        if clear_all {
            let _g = self.btw.lock(sid).await;
            self.btw.bump_cancel_gen(sid);
            self.btw.abort(sid, BtwEndReason::Cancelled);
        }
        if clear_all {
            if let Some(ref mb) = mailbox {
                mb.clear().await;
                self.emit_mailbox_changed(sid, mb).await;
            }
        }
        // A cancelled agent exits its loop instead of resetting. Wait for it
        // to finish; if new input arrived while it was winding down, respawn
        // so that input is not stranded in the mailbox.
        if let Some((_, agent)) = self.active.remove(sid) {
            let mut handle = agent.handle;
            if tokio::time::timeout(std::time::Duration::from_secs(5), &mut handle)
                .await
                .is_err()
            {
                // turn 收尾（WindingDown：checkpoint + turn_end hook 链，每条
                // 30s 硬顶）比 5s 长是常态——值得再等一条 hook 的上界，避免
                // 旧 agent 的 hook 链/Stopped 与 respawn 的新 turn 并发乱序。
                let winding_down = *agent.state.borrow() == crate::agent::AgentState::WindingDown;
                if winding_down
                    && tokio::time::timeout(std::time::Duration::from_secs(30), &mut handle)
                        .await
                        .is_ok()
                {
                    // 收尾完成，干净退出。
                } else {
                    tracing::warn!(
                        "cancel: agent for session={} did not exit within grace; detaching",
                        sid.0
                    );
                }
            }
            // 已删除会话不 respawn：清空 mailbox 即可，输入没有接收者。
            if !self.deleted_sessions.contains(sid) {
                if let Some(mb) = mailbox {
                    if !mb.is_empty() {
                        self.wake_agent(sid, mb).await;
                    }
                }
            } else if let Some(mb) = mailbox {
                mb.clear().await;
                self.emit_mailbox_changed(sid, mb.as_ref()).await;
            }
        }
    }

    /// Mailbox access for the management surface (snapshot / remove /
    /// clear). `None` = no mailbox (nothing pending).
    pub fn mailbox(&self, sid: &SessionId) -> Option<Arc<Mailbox>> {
        self.mailboxes.get(sid).map(|mb| Arc::clone(&mb))
    }

    /// Emit the mailbox-change event frontends refresh on.
    pub(crate) async fn emit_mailbox_changed(&self, sid: &SessionId, mailbox: &Mailbox) {
        let (steer, queued) = mailbox.lens().await;
        let _ = self
            .event_bus
            .handle(sid.clone())
            .try_send(crate::event::Envelope::new(
                sid.clone(),
                Event::Agent(AgentEvent::MailboxChanged { steer, queued }),
            ));
    }

    /// subagent 无主完成的回信转运入口（详见 `forward_orphan_reply`）：
    /// claim 命中的归既有 sync/async 路径。claim 消费保持 inline（与
    /// 事件处理同点原子）；转运体挪出循环——jsonl 整读+两次 store
    /// 读不挡其他 session 的事件分发（复审 should-fix）。落盘完整性
    /// 已由调用点的 `wait_idle` 显式排空保证，spawn 不破坏正确性。
    fn maybe_forward_orphan(self: &Arc<Self>, sid: &SessionId, reason: StopReason) {
        if !self.should_forward_orphan(sid) {
            return;
        }
        let this = Arc::clone(self);
        let sid = sid.clone();
        tokio::spawn(async move {
            this.forward_orphan_reply(&sid, &reason).await;
        });
    }

    /// 该 `Stopped` 是否是"无主"的 subagent 完成（claim 原子消费判
    /// 定）：`run_subagent` 声明过的归既有回信路径（sync `ToolOutput`
    /// / `async` 完成 steer），跳过；未声明的（post-completion
    /// follow-up、daemon 重启恢复）由 conductor 转运。claim 完整语
    /// 义见 `AgentShared::subagent_claims`。
    fn should_forward_orphan(&self, sid: &SessionId) -> bool {
        sid.starts_with(crate::types::SUB_PREFIX)
            && self.agent_shared.subagent_claims.remove(sid).is_none()
    }

    /// subagent 无主完成的回信转运：把最终答案以 `[From Agent: ...]`
    /// 格式 steer 给 parent（2026-08-21 `post_message` follow-up 回信
    /// 蒸发事故的根治——彼时回信路径都在首次完成后退出，跟进答案
    /// 蒸发在 subagent 自己的 transcript 里）。
    ///
    /// **无落盘竞态**：落盘走持久化池（per-session FIFO），`Stopped`
    /// 臂在调用本函数前先 `wait_idle` 显式排空该 session 的落盘队
    /// 列——agent 先发 `MessageAdded`（最终答案）再发 `Stopped`，
    /// 处理到 `Stopped` 时最终答案必然已落盘。这就是本函数可以直接
    /// 读 store 而不需要任何轮询/基线的原因（断言式保证，不靠时序
    /// 猜）。残余缺口（既有持久化路径同型假设，非本函数引入）：bus
    /// 主通道打满时 `EventSink` 的 `try_send().ok()` 会静默丢
    /// `MessageAdded`/`Stopped`，此时可能读到上一轮旧答案。
    async fn forward_orphan_reply(&self, sid: &SessionId, reason: &StopReason) {
        use crate::tools::subagent::{last_assistant_text, SubagentOutcome};

        // 取消与关停不转运半成品
        if matches!(reason, StopReason::Cancelled { .. } | StopReason::Shutdown) {
            return;
        }
        let (Some(messages), Some(sessions)) = (
            &self.agent_shared.message_store,
            &self.agent_shared.session_store,
        ) else {
            return;
        };
        let reply = match messages.get(&sid.0).await {
            Ok(msgs) => last_assistant_text(&msgs),
            Err(error) => {
                tracing::warn!(session_id = %sid.0, error = %error, "failed to read orphan reply");
                return;
            }
        };
        let parent = match sessions.get(sid).await {
            Ok(info) => info.and_then(|info| info.parent_id),
            Err(error) => {
                tracing::warn!(session_id = %sid.0, error = %error, "failed to read parent session");
                return;
            }
        };
        let Some(parent) = parent else {
            tracing::warn!(
                session_id = %sid.0,
                "orphan subagent reply has nowhere to go (no parent)"
            );
            return;
        };
        let outcome = SubagentOutcome {
            text: reply,
            reason: reason.clone(),
        };
        let steer = outcome.to_follow_up_text(sid);
        if let Err(error) = self.input_bus.publish(
            parent,
            AgentInput::steer(vec![crate::types::ContentBlock::Text { text: steer }]),
        ) {
            tracing::warn!("failed to forward orphan subagent reply: {error}");
        }
    }

    /// Check whether the session or any ancestor is routed from an external
    /// channel (i.e. has no interactive UI attached).
    ///
    /// Subagent sessions don't carry their own channel mapping, so the parent
    /// chain is walked to find a channel-routed ancestor.
    async fn find_channel_routing(
        &self,
        sid: &SessionId,
        session_info: Option<&crate::storage::SessionInfo>,
    ) -> Option<crate::channels::SessionRouting> {
        let hub = self.agent_shared.channel_hub.as_ref()?;
        if let Some(routing) = hub
            .store()
            .find_routing_by_session(sid)
            .await
            .ok()
            .flatten()
        {
            return Some(routing);
        }
        let store = self.agent_shared.session_store.as_ref()?;
        let mut cursor = session_info.and_then(|i| i.parent_id.clone());
        while let Some(pid) = cursor {
            if let Some(routing) = hub
                .store()
                .find_routing_by_session(&pid)
                .await
                .ok()
                .flatten()
            {
                return Some(routing);
            }
            cursor = match store.get(&pid).await {
                Ok(Some(info)) => info.parent_id,
                _ => None,
            };
        }
        None
    }

    /// spawn 与旁问（`kernel::btw`）共用的会话上下文解析：历史（排空
    /// 落盘队列后读取、dangling 工具批关账）、system prompt、skills、
    /// 工具集输入、per-session 调整的 AgentShared。同源组装是旁问快照
    /// 与主 loop 内容口径一致的结构保证（prompt cache 复用）。纯解析
    /// 无副作用——关账合成结果的落盘是 spawn 的修复职责
    /// （`wake_agent`），旁问只读。
    async fn resolve_session_context(&self, sid: &SessionId) -> SessionContext {
        // 一个工作单元内只取一次快照：历史关账、blocklist、prompt、工具位
        // 都由同一份配置决定，reload 落在中间不会拼出半新半旧的组合。
        let cfg = self.cfg();
        // 读历史前先排空该 session 的落盘队列：respawn 常紧跟在
        // cancel/正常收尾之后，而 marker 与工具结果走总线+池是异步
        // 落盘——不等排空可能读到缺一截的历史。读取路径对延迟敏
        // 感，上界取 1s（非通用 30s）：超时即退回旧竞态，绝不为排
        // 空拖住读取（2026-09-11 hrli 指令）。
        // 排空只是 fast path，正确性不依赖它：下方
        // `close_dangling_tool_batches` 关账对任何形状的缺口历史
        // （含总线饱和双丢、排空窗口未覆盖的在途写）统一补齐 cancelled
        // 结果，dangling 批永远不会以「痕迹被 sanitize 抹掉」的方式
        // 进入模型上下文。
        if let Some(ref pool) = self.agent_shared.persist_pool {
            persist_pool::wait_drained_within(
                pool,
                sid,
                "spawn history read",
                std::time::Duration::from_secs(1),
            )
            .await;
        }
        let history = match &self.agent_shared.message_store {
            Some(store) => match store.get_inlined(&sid.0).await {
                Ok(msgs) => msgs.into_iter().map(Arc::new).collect(),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };

        // 关账：给历史里 dangling 工具批补合成 cancelled 结果
        //（cancel 合成结果与 interruption marker 饱和双丢、进程崩溃、
        // shutdown 竞速的统一兜底）——链完整后 sanitize 不再整组剔除
        // 中断痕迹，模型对「这批调用已取消」知情，重发与否是模型的
        // 知情决策而非痕迹被抹后的无意识重跑。
        let (history, closed) = crate::agent::MessageBuffer::close_dangling_tool_batches(
            &history,
            cfg.agent.max_tool_output_length,
        );
        if !closed.is_empty() {
            tracing::debug!(
                session = %sid.0,
                closed = closed.len(),
                "closed dangling tool batch results"
            );
        }

        let session_info = match self.agent_shared.session_store.as_ref() {
            Some(s) => s.get(sid).await.ok().flatten(),
            None => None,
        };

        // Resolve working directory from session info or fallback to data_dir/workspace
        let working_dir = session_info
            .as_ref()
            .and_then(|i| i.working_dir.clone())
            .map(std::path::PathBuf::from);

        let cwd = crate::utils::path::session_workspace_dir(&self.data_dir, working_dir);
        let project_instruction = self
            .resolve_project_instruction(session_info.as_ref(), &cwd)
            .await;

        // Resolve workspace skill directory
        let workspace_skill_dir = crate::skill::workspace_skill_dir(&cwd).await;

        // 磁盘即真相：现场分层扫描（同目录并发单飞），工作区目录优先级最高
        let skill_folders = crate::skill::session_skill_folders(
            &self.agent_shared.skill_folders,
            workspace_skill_dir.clone(),
        );
        let skills = self.agent_shared.skill_loader.load(skill_folders).await;

        let base_clone: AgentShared = (*self.agent_shared).clone();

        let working_dir = cwd.clone();

        let is_sub_agent = sid.starts_with(crate::types::SUB_PREFIX);

        // ask_user needs an interactive surface to answer on: sub-agents
        // never talk to the user directly (they report to the parent), and
        // channel sessions get the tool only when their channel renders
        // the question card (Feishu); on plain platforms it would time out
        // after 2 minutes, so it stays blocked there.
        // NB (2026-08): ask_user 已整体下线（tools/mod.rs 不再注册），
        // 本 heuristic 随之惰性（blocklist 匹配不到任何已注册工具），
        // 保留仅以便工具回归时恢复。
        // Channel routing shapes the decisions below (watch contract,
        // chat-scoped rules, ask_user blocklist, SP template channel vars)
        // — resolve it once (walking the parent chain for sub-agents).
        let routing = self.find_channel_routing(sid, session_info.as_ref()).await;
        let channel_routed = routing.is_some();
        // Watch contract and chat-scoped rules belong to the chat's own
        // session only — a sub-agent is a tool, not a chat voice.
        let is_watch_mode = !is_sub_agent && routing.as_ref().is_some_and(|r| r.is_watch());
        let rules_chat = if is_sub_agent {
            None
        } else {
            routing.as_ref().map(|r| r.external_chat_id.as_str())
        };
        let ask_card_capable = match &self.agent_shared.channel_hub {
            Some(hub) if !is_sub_agent => hub.session_channel_supports_cards(sid).await,
            _ => false,
        };
        let mut tool_blocklist = cfg.agent.tool_blocklist.clone();
        if !tool_blocklist
            .iter()
            .any(|p| p == crate::tools::ask_user::ASK_USER_TOOL_NAME)
            && (is_sub_agent || (channel_routed && !ask_card_capable))
        {
            tool_blocklist.push(crate::tools::ask_user::ASK_USER_TOOL_NAME.to_string());
        }

        // 模板化 subagent：session 记录里的模板名在 spawn 时实时 resolve，
        // base prompt 换成角色定义（skills/工具集继承父 agent，model 缺省继承）。
        let template = if is_sub_agent {
            match session_info.as_ref().and_then(|i| i.template.as_deref()) {
                Some(name) => {
                    let agents_dir = crate::agent_tmpl::global_dir(&self.data_dir);
                    match crate::agent_tmpl::resolve(name, &agents_dir, Some(working_dir.as_path()))
                        .await
                    {
                        Some(t) if t.body.trim().is_empty() => {
                            tracing::warn!(
                                "template '{name}' has empty body; using default base prompt"
                            );
                            None
                        }
                        Some(t) => Some(t),
                        None => {
                            tracing::warn!(
                                "template '{name}' not found at spawn; using default base prompt"
                            );
                            None
                        }
                    }
                }
                None => None,
            }
        } else {
            None
        };

        // Prompt assembly (capability contracts, watch-observer section,
        // channel rules) lives in one testable function — the
        // conductor only gathers the inputs. Sub-agents get no contract
        // sections: their output never leaves the parent. Note the
        // narrower predicate than the ask_user blocklist above, which
        // covers every sub-agent outright.
        let channel = routing.as_ref().map(|r| r.channel_name.as_str());
        let platform = channel.and_then(|name| {
            cfg.file
                .channels
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.platform.name())
        });
        let chat_id = routing.as_ref().map(|r| r.external_chat_id.as_str());
        let base_prompt = crate::prompt::compose_system_prompt(crate::prompt::SystemPromptParts {
            base_prompt: cfg.agent.system_prompt.clone(),
            template_body: template.as_ref().map(|t| t.body.clone()),
            agent_name: cfg.agent.name.as_str(),
            is_sub_agent,
            is_watch_mode,
            enable_attachments: cfg.agent.enable_attachments,
            channel_routed,
            channel,
            platform,
            chat_id,
            rules_chat,
            // Session rules are the only rules layer local/GUI sessions
            // have; sub-agents get none (a sub-agent is a tool, not a
            // chat voice).
            rules_session: if is_sub_agent {
                None
            } else {
                Some(sid.0.as_str())
            },
            data_dir: &self.data_dir,
        })
        .await;

        // Resolve tool flags via the shared policy: sub-agent sessions
        // must not spawn further sub-agents, nor manage cron jobs.
        let tool_flags = crate::tools::ToolFlags::for_session(&cfg.agent, sid);

        // tools/ 目录外挂（现场扫描快照）：代理工具的收口与内建一致
        // （blocklist 与撞名让位在 `ToolRegistry::assemble` 收口）。
        let ext_tools = crate::tools::ext::scan(&self.data_dir).await;

        SessionContext {
            cfg,
            history,
            closed,
            session_info,
            cwd,
            project_instruction,
            base_prompt,
            base_clone: Arc::new(base_clone),
            skills,
            tool_blocklist,
            tool_flags,
            ext_tools,
        }
    }

    /// 解析项目自定义指令：优先按会话 `project_id`，无归属（如 CLI 直接
    /// 按目录开会话）时回退按 `cwd` 匹配项目目录。spawn 与预览共用。
    async fn resolve_project_instruction(
        &self,
        session_info: Option<&crate::storage::SessionInfo>,
        cwd: &std::path::Path,
    ) -> Option<String> {
        let store = self.agent_shared.project_store.as_ref()?;
        let by_id = match session_info.and_then(|i| i.project_id.as_ref()) {
            Some(pid) => match store.get(pid).await {
                Ok(Some(project)) => Some(project.instruction),
                Ok(None) => None,
                Err(e) => {
                    // 查询失败不回退按目录查，避免把同目录其他项目的指令串进来。
                    tracing::warn!(project_id = %pid.0, "failed to load project instruction: {e}");
                    return None;
                }
            },
            None => None,
        };
        let raw = match by_id {
            Some(instruction) => Some(instruction),
            None => match store.get_by_dir(&cwd.to_string_lossy()).await {
                Ok(project) => project.map(|p| p.instruction),
                Err(e) => {
                    tracing::warn!(dir = %cwd.display(), "failed to load project instruction by dir: {e}");
                    None
                }
            },
        };
        raw.filter(|s| !s.trim().is_empty())
    }

    /// 组装一份"若现在 spawn 主会话会得到"的完整 system prompt——
    /// `preview_system_prompt` RPC 的实现，供调试与装扩展后验收。
    /// 与 spawn 同路径：compose 基础段 → `SystemPromptBuilder` 拼项目
    /// memory + skills 表 + 扩展 snippets。cwd 解析与 spawn 对齐——
    /// `working_dir` 参数是显式覆盖（设计期「这个目录会看到什么」）；
    /// 缺省且给了 `session_id` 时用会话落库的定型工作目录（所见即所得）；
    /// 两者都没有才回落 daemon 默认 workspace。`chat_id` 传入时按该群的
    /// 实际通道路由（含 watch 状态）渲染模板。
    pub async fn preview_system_prompt(
        &self,
        working_dir: Option<std::path::PathBuf>,
        session_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> crate::types::Result<String> {
        let cfg = self.cfg();

        let mut routed: Option<(String, &'static str, bool, crate::types::SessionId)> = None;
        if let Some(chat_id) = chat_id {
            let hub = self
                .agent_shared
                .channel_hub
                .as_ref()
                .ok_or_else(|| crate::types::KernelError::config("channels are not running"))?;
            let store = hub.store();
            for ch in &cfg.file.channels {
                if let Some((sid, kind)) = store.find_mapping_kind(&ch.name, chat_id).await? {
                    routed = Some((
                        ch.name.clone(),
                        ch.platform.name(),
                        matches!(kind, crate::channels::MappingKind::Watch),
                        sid,
                    ));
                    break;
                }
            }
            if routed.is_none() {
                return Err(crate::types::KernelError::config(format!(
                    "no channel mapping found for chat_id `{chat_id}`; \
                     trigger the chat once or run /watch on first"
                )));
            }
        }
        let channel = routed.as_ref().map(|(name, _, _, _)| name.as_str());
        let platform = routed.as_ref().map(|(_, platform, _, _)| *platform);
        let is_watch = routed.as_ref().is_some_and(|(_, _, watch, _)| *watch);
        let mapped_sid = routed.as_ref().map(|(_, _, _, sid)| sid.0.as_str());
        let effective_sid = session_id.or(mapped_sid);
        let preview_session = match (&self.agent_shared.session_store, effective_sid) {
            (Some(store), Some(sid)) => {
                match store.get(&crate::types::SessionId::from(sid)).await {
                    Ok(session) => session,
                    Err(e) => {
                        tracing::warn!(session_id = %sid, "preview: failed to load session: {e}");
                        None
                    }
                }
            }
            _ => None,
        };

        // cwd：显式参数 > 会话落库定型值 > daemon 默认 workspace。
        // 与 resolve_session_context（spawn 路径）同一解析链，预览不再
        // 因漏传参数而静默跑偏到默认 workspace。
        let cwd = match working_dir {
            Some(dir) => crate::utils::path::session_workspace_dir(&self.data_dir, Some(dir)),
            None => {
                let stored = preview_session
                    .as_ref()
                    .and_then(|i| i.working_dir.clone())
                    .map(std::path::PathBuf::from);
                crate::utils::path::session_workspace_dir(&self.data_dir, stored)
            }
        };
        let workspace_skill_dir = crate::skill::workspace_skill_dir(&cwd).await;
        let skill_folders = crate::skill::session_skill_folders(
            &self.agent_shared.skill_folders,
            workspace_skill_dir,
        );
        let skills = self.agent_shared.skill_loader.load(skill_folders).await;
        let project_instruction = self
            .resolve_project_instruction(preview_session.as_ref(), &cwd)
            .await;

        let composed = crate::prompt::compose_system_prompt(crate::prompt::SystemPromptParts {
            base_prompt: cfg.agent.system_prompt.clone(),
            template_body: None,
            agent_name: cfg.agent.name.as_str(),
            is_sub_agent: false,
            is_watch_mode: is_watch,
            enable_attachments: cfg.agent.enable_attachments,
            channel_routed: chat_id.is_some(),
            channel,
            platform,
            chat_id,
            rules_chat: chat_id,
            rules_session: effective_sid,
            data_dir: &self.data_dir,
        })
        .await;
        let defer_plan = crate::tools::tool_search::plan_session_defer(
            &cfg.agent.tool_blocklist,
            &cfg.agent.defer_tools,
            &self.agent_shared.tool_catalogs,
        );
        let builder = crate::prompt::SystemPromptBuilder::new()
            .base_prompt(&composed)
            .with_skills(&skills)
            .with_working_dir(&cwd)
            .with_session_id(effective_sid.unwrap_or("preview"))
            .with_project_instruction(project_instruction.as_deref())
            .with_data_dir(&self.data_dir)
            .with_tool_namespaces(defer_plan.namespaces);
        // Preview shows what the model sees: static SP, then the two fixed
        // session user messages (env, skills), separated by explicit markers.
        let system = builder.build().await;
        let env = builder.build_env_message();
        let skills = builder.build_skills_message().await;
        Ok(format!(
            "{system}\n\n--- env (user message) ---\n\n{env}\n\n--- skills (user message) ---\n\n{skills}"
        ))
    }

    /// 应答一条旁问（`AgentInput::Btw` 的唯一归宿）：只读公共源冻结
    /// 快照，spawn 单 step 旁路补全。每条会话同时只跑一条（新旁问
    /// `Replaced` 旧的）；与 agent 生命周期完全无关——不起 agent，
    /// agent 退役不影响在飞旁路流。
    async fn start_btw(&self, sid: SessionId, request_id: crate::types::BtwId, question: String) {
        // cancel 代际快照（锁外读取 = 本旁问开始处理时的世界状态）：
        // prepare 完成后比对——/stop・shutdown 落在此期间（代际已
        // bump）= 放弃 spawn 补 Done{Cancelled}：先于 /stop 发起的
        // 旁问被取消闭环，晚于 /stop 的旁问正常开跑。已知残余窗口：
        // 快照以 task 启动为"接受点"（bus 入队序不可得），极端调度
        // 下本 task 启动晚于 cancel 完成时识别不到——毫秒级，接受。
        let gen = self.btw.cancel_gen(&sid);
        // per-session 串行闸：handle_input 按输入并发 spawn，两条连发
        // 旁问的 abort/register 不能交错（否则旧流成孤儿）。
        let _guard = self.btw.lock(&sid).await;

        self.btw.abort(&sid, BtwEndReason::Replaced);
        // Start 在这里发（而非 runner task 里）：下方任何解析失败路径
        // 也能保证 Start → Done 的事件序，客户端永远看得到完整生命周期。
        self.btw.emit(
            &sid,
            BtwEvent::Start {
                request_id: request_id.clone(),
            },
        );

        let prepared = async {
            // 只读观察：历史内存关账不落盘（closed 由 spawn 落盘）。
            let ctx = self.resolve_session_context(&sid).await;
            // 工具表与主 loop 同一组装函数（含 add-only 动态工具、
            // tool_search 注册与静态 namespace 段），保 prompt cache 同源。
            let event_bus_handle = self.event_bus.handle(sid.clone());
            let session_tools = crate::tools::ToolRegistry::assemble_session_tools(
                &crate::tools::ToolRegistryConfig {
                    shared: &ctx.base_clone,
                    event_bus: &event_bus_handle,
                    session_id: &sid.0,
                    input_bus: Some(&self.input_bus),
                    mailbox: None,
                    tool_blocklist: ctx.tool_blocklist.clone(),
                    flags: ctx.tool_flags,
                },
                &ctx.cfg.agent.defer_tools,
                ctx.ext_tools.clone(),
            );
            let defer_active = session_tools.defer_active;
            let builder = crate::prompt::SystemPromptBuilder::new()
                .base_prompt(&ctx.base_prompt)
                .with_skills(&ctx.skills)
                .with_working_dir(&ctx.cwd)
                .with_session_id(&sid.0)
                .with_project_instruction(ctx.project_instruction.as_deref())
                .with_data_dir(&self.data_dir)
                .with_tool_namespaces(session_tools.namespaces.clone());
            let system_prompt = builder.build().await;
            let env_message = crate::types::Message::user(builder.build_env_message());
            let skills_message = crate::types::Message::user(builder.build_skills_message().await);
            let mut history_msgs: Vec<Arc<crate::types::Message>> = ctx
                .history
                .iter()
                .filter(|m| m.role != crate::types::Role::System)
                .cloned()
                .collect();
            // 旧会话（变更前 spawn）或被 compact 掉的历史里没有这两条固定
            // 消息；补在头部，避免旁问丢失环境段与 skills 索引。
            crate::prompt::upsert_session_messages(&mut history_msgs, env_message, skills_message);
            // 快照 = system + 历史 + 事件流半截 + 包裹问题。
            let history = crate::kernel::btw::assemble_btw_history(system_prompt, &history_msgs);
            let partial = self.btw.partial_of(&sid);
            let messages = crate::kernel::btw::build_btw_snapshot(&history, partial, &question);
            let tools = session_tools
                .policy
                .declared_definitions_for_messages(&session_tools.registry, &messages);

            let (provider, model_config) = ctx
                .base_clone
                .resolve_model(&sid)
                .await
                .map_err(|e| format!("Model resolution failed: {e}"))?;
            let mut model_config = (*model_config).clone();
            model_config.tool_support = crate::provider::tool_mode::session_tool_support(
                model_config.tool_support,
                defer_active,
            );
            let request_config =
                crate::provider::resolve_request_config(&messages, &tools, &model_config)
                    .map_err(|e| e.to_string())?;
            Ok::<_, String>((provider, messages, tools, request_config))
        }
        .await;

        let (provider, messages, tools, request_config) = match prepared {
            Ok(v) => v,
            Err(e) => {
                self.btw.emit(
                    &sid,
                    BtwEvent::Done {
                        request_id,
                        reason: BtwEndReason::Error(e),
                    },
                );
                return;
            }
        };

        // cancel 代际比对：/stop・shutdown 落在 prepare 窗口 = 放弃
        // spawn（Start 已发，补 Done{Cancelled} 保事件序完整）。
        if self.btw.cancel_gen(&sid) != gen {
            self.btw.emit(
                &sid,
                BtwEvent::Done {
                    request_id,
                    reason: BtwEndReason::Cancelled,
                },
            );
            return;
        }

        let sink: Arc<dyn crate::comms::EventSink> = Arc::new(self.event_bus.handle(sid.clone()));
        let tracker = Arc::clone(&self.btw);
        let task_sid = sid.clone();
        let task_request_id = request_id.clone();
        let task = tokio::spawn(
            async move {
                let reason = crate::kernel::btw::run_btw_completion(
                    sink,
                    task_sid.clone(),
                    task_request_id.clone(),
                    provider,
                    messages,
                    tools,
                    request_config,
                )
                .await;
                // Done 收口：与 abort 抢删句柄，抢到者发（恰好一次）。
                tracker.complete(&task_sid, &task_request_id, reason);
            }
            .instrument(tracing::Span::current()),
        );
        self.btw.register(sid, request_id, task.abort_handle());
    }

    /// 让这个会话的 agent 跑起来：关停闸与墓碑会话在这里拦住，其余情况
    /// 按需 spawn 一个 run 去消费 mailbox。任务的轮次记账不在这里——它跟着
    /// agent 取走输入那一刻走（`TurnTracker`）。
    async fn wake_agent(&self, sid: &SessionId, mailbox: Arc<Mailbox>) {
        // 关停闸：intake 关闭后一律不 spawn（含 Cancel/Shutdown 臂的
        // respawn——"重启打断后 run 被复活再被兜底杀"的根修）；消息留
        // 在 mailbox 随进程退出。
        if self.intake.is_cancelled() {
            return;
        }
        // 墓碑会话不 spawn（双保险：handle_input 与 Cancel 臂已拦截，
        // 这里是所有 spawn 的公共入口）。
        if self.deleted_sessions.contains(sid) {
            mailbox.clear().await;
            self.emit_mailbox_changed(sid, &mailbox).await;
            return;
        }
        let lock = self
            .spawn_locks
            .entry(sid.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .downgrade()
            .clone();
        let _guard = match lock.try_lock() {
            Ok(g) => g,
            Err(_) => {
                // Another task is already spawning for this session.
                // Messages have already been pushed to the mailbox; once that
                // spawn completes and the agent starts, it will consume them.
                return;
            }
        };

        if self
            .active
            .get(sid)
            .is_some_and(|v| !v.handle.is_finished())
        {
            return;
        }

        let ctx = self.resolve_session_context(sid).await;

        // spawn 的修复职责：关账合成结果落盘——与正常消息同通道
        //（per-key FIFO），不做 store 直写：直写与 pool worker 并发写
        // 同一 jsonl 有粘行先例（2026-09-11 marker 粘行事故）。队列
        // 打满=池记 ERROR 丢件，不阻塞 spawn（内存历史已补齐；落盘
        // 丢失的布局由迁移逻辑在下轮 respawn 幂等兜住）。无 pool 的
        // 退化配置下没有并发写入者，直写无粘行风险。
        if !ctx.closed.is_empty() {
            let closed_len = ctx.closed.len();
            if let Some(ref pool) = self.agent_shared.persist_pool {
                for message in ctx.closed {
                    pool.dispatch(sid, persist_pool::PersistJob::Append(message));
                }
            } else if let Some(store) = &self.agent_shared.message_store {
                if let Err(e) = store.append(&sid.0, &ctx.closed).await {
                    tracing::warn!("failed to persist closed tool results: {e}");
                }
            }
            tracing::info!(
                session = %sid.0,
                closed = closed_len,
                "persisted closed tool results on respawn"
            );
        }

        let cancel_token = ctx
            .session_info
            .as_ref()
            .and_then(|i| {
                i.parent_id
                    .clone()
                    .and_then(|p| self.active.get(&p))
                    .map(|a| a.cancel_token.child_token())
            })
            .unwrap_or_else(crate::agent::CancelToken::new);

        // 权限状态：级别属于会话树，根持有、子会话共享同一级别单元
        // （见 `build_permission_state`）。
        let permission_state = Some(self.build_permission_state(ctx.session_info.as_ref()).await);

        let checkpoint_store = ctx.base_clone.checkpoint_store.clone();
        let shared = Arc::new(ctx.base_clone.with_per_session(
            &ctx.cfg,
            permission_state,
            checkpoint_store,
        ));

        // spawn 参数与原 prompt 用同一份快照（`SessionContext` 里那份），
        // `with_per_session` 也已把 compactor 对齐到它。
        let args = AgentSpawnArgs::new(ctx.base_prompt, sid.0.clone(), mailbox, ctx.cwd.clone())
            .with_skills(ctx.skills)
            .with_project_instruction(ctx.project_instruction)
            .with_arc_history(ctx.history)
            .with_max_iterations(ctx.cfg.agent.max_iterations)
            .with_tool_loop_guard(ctx.cfg.agent.tool_loop_guard())
            .with_tool_flags(ctx.tool_flags)
            .with_tool_blocklist(ctx.tool_blocklist)
            .with_defer_tools(ctx.cfg.agent.defer_tools.clone())
            .with_max_tool_output_length(ctx.cfg.agent.max_tool_output_length)
            .with_cancel_token(cancel_token.clone())
            .with_input_bus(self.input_bus.clone())
            .with_ext_tools(ctx.ext_tools);

        let agent = Agent::new(&shared, args).await;
        let state_watch = agent.state_watch();
        let turn_origin_watch = agent.turn_origin_watch();

        // 过闸后二次检查（B1）：上方异步段（history/prompt/Agent::new）
        // 可能跨越 intake 关闭——此处到 insert 无 await，逃逸窗口缩到
        // 指令级；insert 必先于 conductor 兜底臂（其在 intake.cancel
        // 之后才运行）落入 active，被兜底补杀。
        if self.intake.is_cancelled() {
            return;
        }

        let session_id = sid.0.clone();
        let loop_span = tracing::info_span!("agent_loop", session_id = %session_id);
        let (start_tx, start_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(
            async move {
                if start_rx.await.is_err() {
                    return;
                }
                tracing::info!("agent loop started");
                let _ = agent.start_loop().await;
                tracing::info!("agent loop ended");
            }
            .instrument(loop_span),
        );

        self.active.insert(
            sid.to_owned(),
            ActiveAgent {
                handle,
                cancel_token,
                state: state_watch,
                turn_origin: turn_origin_watch,
                permission_state: shared.permission_state.clone(),
            },
        );
        let _ = start_tx.send(());
    }
}

fn pet_activity(event: &AgentEvent) -> Option<AgentActivity> {
    match event {
        AgentEvent::PermissionRequest {
            req_id, session_id, ..
        } => Some(AgentActivity::PermissionRequested {
            req_id: req_id.clone(),
            target_session_id: session_id.clone(),
        }),
        AgentEvent::AskUserQuestion {
            req_id, session_id, ..
        } => Some(AgentActivity::AskUserRequested {
            req_id: req_id.clone(),
            target_session_id: session_id.clone(),
        }),
        AgentEvent::PermissionAck { req_id } | AgentEvent::AskUserAck { req_id } => {
            Some(AgentActivity::RequestResolved {
                req_id: req_id.clone(),
            })
        }
        AgentEvent::Lifecycle {
            state: AgentStatus::Running,
        } => Some(AgentActivity::Started),
        AgentEvent::Lifecycle {
            state: AgentStatus::Stopped { reason, .. },
        } => Some(AgentActivity::Stopped {
            reason: reason.clone(),
        }),
        _ => None,
    }
}

#[cfg(test)]
#[path = "conductor_test.rs"]
mod tests;
