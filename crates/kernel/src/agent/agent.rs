mod tool_exec;

use super::message_buffer::MessageBuffer;
use super::{
    AgentError, AgentExecutionContext, AgentShared, AgentSpawnArgs, AgentState, CancelToken,
};
use crate::comms::{EventSink, Mailbox};
use crate::compactor::CompactionError;
use crate::event::{AgentEvent, AgentStatus, Event, ModelEvent, StopReason};
use crate::permission::Checker;
use crate::prompt::SystemPromptBuilder;
use crate::tools::{ToolRegistry, ToolRegistryConfig};
use crate::types::{ContentBlock, Message, MessageId, MessageTokenUsage, Role, SessionId};
use crate::FinishReason;
use futures::TryStreamExt;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, Instrument};

/// `turn_start` hook payload 里 `input_preview` 的字符数上限。
const TURN_HOOK_INPUT_PREVIEW_CHARS: usize = 200;

/// Compaction failure at the agent layer. `Cancelled` unwinds through
/// `Agent::handle_cancel`; `Failed` is a non-fatal compaction error.
#[derive(Debug, thiserror::Error)]
pub(super) enum CompactError {
    #[error("Compaction was cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

/// Input messages that can be sent to an Agent
#[derive(Clone)]
pub enum AgentInput {
    /// User message with multi-modal content blocks
    User {
        content: Vec<ContentBlock>,
        /// 来源标记（cron 等异步发起方）：随本 turn 的终态事件带回，
        /// 见 [`crate::types::InputOrigin`]。交互输入一律 `None`。
        origin: Option<crate::types::InputOrigin>,
    },
    /// Continue the agent from Idle to Streaming (`/continue` via RPC: GUI/CLI/TUI)
    Continue,
    /// Cancel current operation; the agent loop exits once the cancellation
    /// is observed (the next input respawns the agent with fresh context)
    Cancel,
    /// Steer message injected before the next streaming turn.
    /// `origin` 仅在空闲会话由该 steer 起新轮时生效（如人 / creator 评论的
    /// 兜底开轮）；轮次进行中注入不覆盖当前轮 origin。
    Steer {
        content: Vec<ContentBlock>,
        origin: Option<crate::types::InputOrigin>,
        /// 人类侧触发的 steer（`send_steer`/排队提升）；内部回执 steer 为 false。
        user_initiated: bool,
    },
    /// 按任务定向取消：撤回该任务的排队/待注入信封；`stop_running` 为真且当前
    /// 在跑轮次属于该任务时才停轮，保留同会话其他排队输入（区别于会话级 `Cancel`）。
    /// `review → done` 传 `false`：执行方交件后的收尾话让它正常说完，只撤未跑信封。
    /// `cutoff` 是签发时刻水位：只撤入队时间不晚于它的信封、只停在它之前已认领的轮次，
    /// 避免迟到的旧取消误撤/误停在它之后重开投出的新信封与新轮。
    CancelTask {
        task_id: crate::types::TaskId,
        stop_running: bool,
        cutoff: chrono::DateTime<chrono::Utc>,
    },
    /// Ephemeral side question payload (bus-side only): the conductor
    /// answers it directly off a read-only snapshot of public sources
    /// (see `kernel::btw`); the agent never sees this variant.
    Btw {
        request_id: crate::types::BtwId,
        question: String,
    },
    /// Permission response from user/TUI (handled directly by Checker via `input_bus`)
    PermissionResponse {
        req_id: String,
        approved: bool,
        remember: bool,
    },
    /// Cancel the current run as the kernel is shutting down (daemon
    /// stop/restart): same wind-down as `Cancel`, but the interruption
    /// marker and the `Stopped` reason carry `Shutdown` so channels can
    /// tell "daemon went down" from a user-initiated stop.
    Shutdown,
    /// Force compaction of message buffer
    Compact,
    /// Rewind to a specific checkpoint
    Rewind {
        message_id: MessageId,
        target: crate::checkpoint::RewindTarget,
        /// Channel to send the result back
        result_tx: tokio::sync::mpsc::Sender<Result<(), AgentError>>,
    },
    /// Clear the agent's context (messages, todos, persisted history)
    Clear,
    /// Response to an `ask_user` question (handled directly by `AskUserTool` via `input_bus`)
    AskUserResponse {
        req_id: String,
        response: crate::tools::AskUserResponse,
    },
}

impl AgentInput {
    /// 无来源标记的普通 steer（`post_message`、子代理回信、后台任务等）。
    pub fn steer(content: Vec<ContentBlock>) -> Self {
        Self::Steer {
            content,
            origin: None,
            user_initiated: false,
        }
    }

    /// 构造 `user_initiated = true` 的 steer（`send_steer`/排队提升用）。
    pub fn user_steer(content: Vec<ContentBlock>) -> Self {
        Self::Steer {
            content,
            origin: None,
            user_initiated: true,
        }
    }
}

pub struct Agent {
    shared: Arc<AgentShared>,
    message_buffer: MessageBuffer,
    event_sink: Arc<dyn EventSink>,
    context: AgentExecutionContext,
    cancel_token: CancelToken,
    session_id: SessionId,
    max_iterations: usize,
    /// 工具调用循环哨兵阈值（`tool_exec::finish_tool_batch` 处判定）
    tool_loop_guard: super::LoopGuard,
    // Tool registry - each agent has its own set of tools
    tool_registry: crate::tools::ToolRegistry,
    tool_exposure_policy: crate::tools::exposure::ToolExposurePolicy,
    defer_active: bool,
    // Permission checker for tool execution
    permission_checker: Option<Arc<Checker>>,
    // Working directory for tool execution
    working_dir: std::path::PathBuf,
    /// Mailbox for receiving input messages
    mailbox: Arc<Mailbox>,
    /// Checkpoint store for persistence
    checkpoint_store: Arc<dyn crate::checkpoint::CheckpointStore>,
    /// Data directory for checkpoints
    data_dir: std::path::PathBuf,
    /// Current turn (contains tracked files, shared with tools)
    current_turn: Option<Arc<super::turn::Turn>>,
    /// Maximum tool output length in bytes
    max_tool_output_length: usize,
    /// Cached provider for the current model (resolved each turn)
    current_provider: Option<Arc<dyn crate::provider::Provider>>,
    /// Cached model config for the current model (resolved each turn)
    current_model_config: Option<Arc<crate::provider::ModelConfig>>,
    /// Whether the current user-initiated run already used its truncation recovery.
    auto_continue_used: bool,
    /// Consecutive responses aborted by the JSON key-cap guard. Reaching
    /// the streak limit stops the turn with `AgentError::DegenerateOutput`
    /// instead of looping abort-and-continue forever.
    key_cap_streak: usize,
    /// 最近一次 `Stopped` 的原因：lifecycle 事件推迟到 turn 收尾后
    /// 才发（见 `complete_turn_if_needed`），期间原因存这里（消费时
    /// take）。所有原因记录必须经 `note_stopped` 收口。
    last_stop_reason: Option<StopReason>,
    /// 本 turn 触发输入的来源标记（`User` 或空闲 `Steer` 的 `origin`），
    /// 发射 `Stopped` 时原样带回（消费时 take）。交互输入为 `None`。
    turn_origin: Option<crate::types::InputOrigin>,
    /// `turn_origin` 的实时镜像：Conductor 据此判断任务是否在跑、
    /// 做按任务定向取消（`CancelTask`），避免误停同会话的下一轮。
    turn_origin_tx: tokio::sync::watch::Sender<Option<crate::agent::ActiveTurn>>,
    /// 任务轮次的上报口：取走任务输入时记一条 `turn_started` 并拿回它的
    /// 序号（`None` = 没有任务系统）。记不成不阻塞本 turn。
    turn_tracker: Option<Arc<dyn crate::tasks::TurnTracker>>,
}

impl Agent {
    pub async fn new(shared: &Arc<AgentShared>, args: AgentSpawnArgs) -> Self {
        let turn_tracker = shared.turn_tracker.clone();
        let (turn_origin_tx, _) = tokio::sync::watch::channel(None);
        let mailbox = args.mailbox;
        let cancel_token = args.cancel_token.clone().unwrap_or_default();

        let session_id = SessionId::from(args.session_id.clone());
        let event_bus = shared.event_bus.as_ref().map_or_else(
            || {
                // No event bus configured: use a no-op fallback to avoid panic
                Arc::new(crate::comms::EventBus::new()).handle(session_id.clone())
            },
            |eb| eb.handle(session_id.clone()),
        );

        let session_id_for_state_change = session_id.clone();
        let event_bus_for_state_change = event_bus.clone();
        let context = AgentExecutionContext::new(
            AgentState::Idle,
            Some(Box::new(move |state: AgentState| {
                if let Err(e) = event_bus_for_state_change.try_send(crate::event::Envelope::new(
                    session_id_for_state_change.clone(),
                    Event::Agent(AgentEvent::StateChanged { state }),
                )) {
                    tracing::warn!("Failed to send StateChanged event for {:?}: {}", state, e);
                }
            })),
        );

        let tool_blocklist = args.tool_blocklist.clone();
        let defer_tools = args.defer_tools.clone();

        let shared = shared.clone();
        let session_tools = ToolRegistry::assemble_session_tools(
            &ToolRegistryConfig {
                shared: &shared,
                event_bus: &event_bus,
                session_id: &args.session_id,
                input_bus: args.input_bus.as_ref(),
                mailbox: Some(mailbox.clone()),
                tool_blocklist: tool_blocklist.clone(),
                flags: args.tool_flags,
            },
            &defer_tools,
            args.ext_tools.clone(),
        );

        let prompt_builder = SystemPromptBuilder::new()
            .base_prompt(&args.base_prompt)
            .with_skills(&args.skills)
            .with_working_dir(&args.working_dir)
            .with_session_id(&args.session_id)
            .with_project_instruction(args.project_instruction.as_deref())
            .with_data_dir(&shared.data_dir)
            .with_tool_namespaces(session_tools.namespaces.clone());
        // Static SP (system message) + two fixed per-session user messages
        // (env, then skills) right after it: the SP stays byte-identical
        // across sessions/turns for prompt caching; skills changes only
        // invalidate the cache suffix from the skills message onward.
        let system_prompt = prompt_builder.build().await;
        let env_message = Message::user(prompt_builder.build_env_message());
        let skills_message = Message::user(prompt_builder.build_skills_message().await);

        tracing::debug!("spawning with system prompt: {}", system_prompt);
        let mut messages: Vec<Arc<Message>> = vec![Arc::new(Message::system(system_prompt))];
        let mut history: Vec<Arc<Message>> = args
            .history
            .into_iter()
            .filter(|m| m.role != Role::System)
            .collect();
        crate::prompt::upsert_session_messages(&mut history, env_message, skills_message);
        messages.extend(history);
        let message_buffer = MessageBuffer::from_arc_messages(&messages);

        let crate::tools::tool_search::SessionToolSet {
            registry: tool_registry,
            policy: tool_exposure_policy,
            namespaces: _,
            defer_active,
        } = session_tools;

        let permission_checker = shared
            .permission_state
            .as_ref()
            .zip(args.input_bus.as_ref())
            .map(|(state, input_bus)| {
                Arc::new(Checker::new(
                    state.clone(),
                    event_bus.clone(),
                    Arc::clone(input_bus),
                    session_id.clone(),
                ))
            });

        let checkpoint_store = shared.checkpoint_store.clone().unwrap_or_else(|| {
            Arc::new(crate::checkpoint::FilesystemCheckpointStore::new(
                &shared.data_dir,
            ))
        });

        let data_dir = shared.data_dir.clone();

        Self {
            shared,
            message_buffer,
            event_sink: Arc::new(event_bus.clone()) as Arc<dyn EventSink>,
            context,
            cancel_token,
            session_id,
            max_iterations: args.max_iterations,
            tool_loop_guard: args.tool_loop_guard,
            tool_registry,
            tool_exposure_policy,
            defer_active,
            permission_checker,
            working_dir: args.working_dir,
            mailbox,
            checkpoint_store,
            data_dir,
            current_turn: None,
            max_tool_output_length: args.max_tool_output_length,
            current_provider: None,
            current_model_config: None,
            auto_continue_used: false,
            /// 连续触发 JSON key cap 退化的次数：达上限即报
            /// `DegenerateOutput` 结束 turn，防止 abort+continue 空转。
            key_cap_streak: 0,
            last_stop_reason: None,
            turn_origin: None,
            turn_origin_tx,
            turn_tracker,
        }
    }

    /// 实时状态订阅端（见 `AgentExecutionContext::subscribe`）。
    pub fn state_watch(&self) -> tokio::sync::watch::Receiver<AgentState> {
        self.context.subscribe()
    }

    /// 当前轮次的实时订阅端（见 `turn_origin_tx`）。
    pub fn turn_origin_watch(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<crate::agent::ActiveTurn>> {
        self.turn_origin_tx.subscribe()
    }

    fn set_turn_origin(&mut self, origin: Option<crate::types::InputOrigin>) {
        let active = origin.clone().map(|origin| {
            // 回写 turn_seq 时保留原开轮时间，「跑了多久」不跳变。
            let claimed_at = self
                .turn_origin_tx
                .borrow()
                .as_ref()
                .filter(|prev| prev.origin.same_source(&origin))
                .map_or_else(chrono::Utc::now, |prev| prev.claimed_at);
            crate::agent::ActiveTurn { origin, claimed_at }
        });
        self.turn_origin_tx.send_replace(active);
        self.turn_origin = origin;
    }

    /// Emit an event through the event sink.
    fn emit(&self, event: Event) {
        self.event_sink
            .emit(crate::event::Envelope::new(self.session_id.clone(), event));
    }

    /// Create a runtime `CancellationToken` linked to the Agent's custom `CancelToken`.
    ///
    /// This bridges the Agent layer (with reset support) to the Runtime layer
    /// (using tokio native `CancellationToken`).
    fn create_runtime_token(&self) -> tokio_util::sync::CancellationToken {
        // Obtain the parent agent's tokio CancellationToken directly
        // No bridge task needed since CancelToken internally wraps a CancellationToken
        self.cancel_token.runtime_token()
    }

    /// Clear the agent's context (messages, todos, persisted history).
    /// Keeps the system prompt message.
    pub(crate) async fn handle_clear(&mut self) {
        tracing::info!("clearing agent context");

        // 1. Keep the system prompt and the two fixed session messages
        // (env, skills) — they are session fixtures, not conversation.
        let head: Vec<Arc<Message>> = self
            .message_buffer
            .messages()
            .iter()
            .take(3)
            .filter(|m| {
                m.role == Role::System
                    || crate::prompt::is_session_env_message(m)
                    || crate::prompt::is_session_skills_message(m)
            })
            .cloned()
            .collect();

        // 2. Clear message buffer and push the kept head back
        self.message_buffer.clear();
        for m in head {
            self.message_buffer.push_arc(m);
        }

        // 3. Clear todo storage
        if let Some(ref store) = self.shared.todo_storage {
            if let Err(e) = store.clear(&self.session_id.0).await {
                tracing::warn!("failed to clear todo storage: {}", e);
            }
        }

        // 4. Replace persisted messages with just system prompt
        self.emit(Event::Internal(
            crate::event::InternalEvent::MessageReplaced {
                messages: self.message_buffer.messages().to_vec(),
            },
        ));
    }

    pub async fn start_loop(mut self) -> Result<(), AgentError> {
        let result = async move {

            // On startup, check if there are pending tool calls in the loaded
            // history (recovery after a mid-batch process kill).
            // TODO: 先注释掉这个功能，想清楚再加回来，目前不完备，比如cancel之后其实不需要这个行为
            // if self.pending_tool_calls().is_some() {
            //     tracing::info!("resuming interrupted tool execution from history");
            //     // Ensure the turn is recreated so that tools can track file edits
            //     // during the resumed batch (same user message as before the kill).
            //     self.start_turn_if_needed().await;
            //     self.context.transition_to(AgentState::ExecutingTool);
            // }

            loop {
                let state = self.context.current_state();

                if self.max_iterations > 0
                    && self.context.iteration_count() >= self.max_iterations
                    && self.context.current_state() == AgentState::Streaming
                {
                    tracing::warn!(
                        "reached max iterations during streaming, cancelling and returning to waiting for input"
                    );
                    // Notify TUI that max iterations reached
                    self.note_stopped(StopReason::MaxIterations {
                        reached: self.max_iterations,
                    });
                    // max_iterations 算 turn 结束（2026-09-21 拍板）：
                    // 走 WindingDown 统一收尾（checkpoint + turn_end
                    // hook + Stopped）。此前 continue 跳过收尾——
                    // checkpoint 不建、旧 turn 悬挂，下一条消息的 turn
                    // 还会锚到上一条消息上。
                    self.context.transition_to(AgentState::WindingDown);
                    continue;
                }

                // Note: cancel is handled during streaming via select!, not here
                let result = match state {
                    AgentState::Idle => {
                        // Once cancelled, the agent exits instead of resetting:
                        // the next input respawns it with freshly assembled
                        // context (system prompt, skills, project memory).
                        if self.cancel_token.is_cancelled() {
                            tracing::info!("agent cancelled, exiting loop");
                            break;
                        }
                        self.context.reset_iteration();
                        // 先同步认领 origin 再 emit，消除 CancelTask 竞态窗口。
                        let (steers, origin) = self.mailbox.try_pull_steer(20).await;
                        if !steers.is_empty() {
                            let proceed = self.track_turn_start(origin).await;
                            self.emit_mailbox_changed().await;
                            if !proceed {
                                continue;
                            }
                            self.inject_user_message(steers, true).await?;
                            continue; // inject_user_message already transitioned to Streaming
                        }
                        // 取一条普通消息
                        match self.mailbox.try_pull(1).await.into_iter().next() {
                            Some(input) => {
                                let result = self.handle_input(input).await;
                                self.emit_mailbox_changed().await;
                                result
                            }
                            None => {
                                tokio::select! {
                                    biased;
                                    () = self.cancel_token.cancelled() => {
                                        tracing::info!("agent cancelled while idle, exiting loop");
                                        break;
                                    }
                                    () = self.mailbox.wait_for_mail() => {
                                        continue;
                                    }
                                    () = tokio::time::sleep(std::time::Duration::from_mins(2)) => {
                                        if !self.mailbox.is_empty() {
                                            continue;
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    AgentState::Streaming => {
                        // Start new turn when entering Streaming
                        self.start_turn_if_needed().await;
                        tracing::debug!("starting streaming");
                        // Notify UI that streaming has started
                        self.emit(Event::Agent(AgentEvent::Lifecycle {
                            state: AgentStatus::Running,
                        }));
                        // 运行中只注入无来源或同任务的 steer，异任务留待空闲起轮。
                        let (steers, _) = self
                            .mailbox
                            .try_pull_turn_steer(20, self.turn_origin.as_ref())
                            .await;
                        if steers.is_empty() {
                            self.handle_streaming_with_retry().await
                        } else {
                            self.emit_mailbox_changed().await;
                            // 错误走臂内 result（不用 `?`）：`?` 会直接
                            // 退出 start_loop，跳过循环底部的 turn 收尾。
                            match self.inject_user_message(steers, true).await {
                                Ok(()) => self.handle_streaming_with_retry().await,
                                Err(e) => Err(e),
                            }
                        }
                    }
                    AgentState::ExecutingTool => {
                        tracing::debug!("executing tools");
                        self.handle_execute_tool().await
                    }
                    AgentState::Compacting => {
                        tracing::warn!("Unexpected Compacting state in main loop; winding down to Idle");
                        // 走 WindingDown 统一收尾（防御——若有悬挂 turn
                        // 在此关闭，保证 turn_end 恰好一次）。
                        self.context.transition_to(AgentState::WindingDown);
                        Ok(())
                    }
                    AgentState::WindingDown => {
                        // turn 收尾臂：checkpoint + turn_end hook 链 +
                        // Stopped 发射都在此，期间 session 对外保持非
                        // Idle（running 可见）——daemon 关停等得到、
                        // 渠道判死探针不误判、headless CLI 不错杀。
                        self.finish_turn_wind_down().await;
                        self.context.transition_to(AgentState::Idle);
                        Ok(())
                    }
                };

                // Handle state transition after execution
                if let Err(e) = result {
                    if e.is_shutdown() {
                        // 防御（AgentError::Shutdown 目前无构造点）：loop
                        // 退出前若有悬挂 turn 也按 shutdown 关闭——
                        // turn_start 发过就必须有 turn_end。原因（若有）
                        // 同样兑现为 Stopped，不带出循环。
                        self.complete_current_turn("shutdown", None).await;
                        if let Some(reason) = self.last_stop_reason.take() {
                            self.emit_lifecycle_stopped(reason);
                        }
                        break;
                    }
                    tracing::warn!("error in main loop: {}", e);
                    if let AgentError::Cancelled(ctx) = &e {
                        if let Err(e) = self.handle_cancel(ctx).await {
                            tracing::warn!("Failed to handle cancel: {}", e);
                        }
                    } else {
                        let phase = match state {
                            AgentState::Idle => crate::event::ErrorPhase::Idle,
                            AgentState::Streaming => crate::event::ErrorPhase::Streaming,
                            AgentState::ExecutingTool => crate::event::ErrorPhase::ToolExecution,
                            AgentState::Compacting => crate::event::ErrorPhase::Compaction,
                            // 收尾臂自身不产出 Err（hook fail-open、
                            // checkpoint 失败内部 warn）——防御映射。
                            AgentState::WindingDown => crate::event::ErrorPhase::Unknown,
                        };
                        self.emit_error(phase, &e.to_string(), false);

                        // 未经 fail_agent 的错误路径没有 Stopped 事件：
                        // 给 turn_end 补上 failed 原因（已有则不覆盖；
                        // 无 turn 活跃时不留，避免陈旧原因错配给下一 turn）。
                        if self.current_turn.is_some() && self.last_stop_reason.is_none() {
                            self.last_stop_reason = Some(StopReason::Failed {
                                error: e.to_string(),
                            });
                        }

                        // Recover：有 turn/原因待收尾走 WindingDown 统一
                        // 出口；干净状态直转 Idle。
                        if self.context.current_state() != AgentState::Idle {
                            if self.current_turn.is_some() || self.last_stop_reason.is_some() {
                                self.context.transition_to(AgentState::WindingDown);
                            } else {
                                self.context.transition_to(AgentState::Idle);
                            }
                        }
                    }
                }

                // 防御网：正常收尾已在 WindingDown 臂完成；这里只兜
                // "直转 Idle 且悬挂 turn/原因"的异常路径。
                self.complete_turn_if_needed().await;
                self.context.increment_iteration();
            }

            Ok(())
        }.await;

        result
    }

    /// Handle cancellation - notes the `Stopped` reason with the cancel
    /// origin (user /stop vs kernel shutdown; event deferred to turn
    /// wind-down), transitions state, Ok(())
    async fn handle_cancel(&mut self, context: &str) -> Result<(), AgentError> {
        tracing::info!("{} cancelled", context);
        if self.cancel_token.take_for_shutdown() {
            self.mark_interrupted("daemon shutdown", true).await;
            self.note_stopped_shutdown();
        } else {
            self.mark_interrupted("cancelled", false).await;
            // Emit cancellation event with operation name
            self.note_operation_cancelled(context);
        }
        self.context.transition_to(AgentState::WindingDown);
        Ok(())
    }

    /// Append a user-role interruption marker to the history (Claude Code
    /// 同款 `[Request interrupted by user]`): after an abort the model must
    /// not assume its last actions completed. The marker also trips the
    /// `has_user_after` guard in `pending_tool_calls`, so an interrupted tool
    /// batch is never silently re-executed after a respawn. Calls aborted
    /// mid-batch additionally get a synthesized cancelled result persisted
    /// at the abort site (`tool_exec::run_parallel`), keeping the
    /// assistant→tool chain complete; the marker remains the turn-level
    /// interrupt signal and the respawn guard.
    ///
    /// Persistence follows the cancel origin (`shutdown` flag):
    /// - user cancel: published through the `MessageAdded` bus like any
    ///   other message — the conductor's ordering invariant (单循环顺序
    ///   dispatch + 池 per-key FIFO + `Stopped` 臂 `wait_idle`) keeps it
    ///   ordered after the cancelled results emitted moments earlier and
    ///   durably written before the agent goes idle. Saturation caveat:
    ///   `EventSink::try_send` drops under a full bus, so the marker can
    ///   be lost there exactly like any other bus message (same blast
    ///   radius as the final-answer loss the pool design documents). A direct store append
    ///   here raced the pool worker and interleaved bytes on the same
    ///   jsonl line (2026-09-11 e2e: marker 与 cancelled 结果粘行，
    ///   `read_lines` 静默跳过 → 双丢)。双丢的最终兜底在 respawn 侧：
    ///   `MessageBuffer::close_dangling_tool_batches` 对任何缺口批统一
    ///   补合成 cancelled 结果，中断痕迹不会从模型上下文里消失。
    /// - daemon shutdown: the conductor (the bus's only persister) may
    ///   already be torn down, so the marker is a direct store append
    ///   after `wait_drained` — the guaranteed record on this path;
    ///   bus-published messages still in flight may be lost with the bus.
    ///   残余窗口：`wait_drained` 只覆盖**已 dispatch** 的写——仍堵在
    ///   conductor bus 队列里、尚未分发的 `MessageAdded` 会在 marker 直写
    ///   之后才入池落盘（shutdown 拆除竞速下多半直接丢失）。
    async fn mark_interrupted(&mut self, reason: &str, shutdown: bool) {
        let mut msg = Message::user(format!("[interrupted: {reason}]"));
        msg.metadata = Some(std::collections::HashMap::from([(
            crate::types::INTERRUPTED_META_KEY.to_string(),
            "true".to_string(),
        )]));
        if !shutdown {
            self.push_message(msg);
            return;
        }
        if let Some(store) = &self.shared.message_store {
            if let Some(ref pool) = self.shared.persist_pool {
                crate::kernel::persist_pool::wait_drained(
                    pool,
                    &self.session_id,
                    "interruption marker",
                )
                .await;
            }
            if let Err(e) = store.append(&self.session_id.0, &[msg.clone()]).await {
                tracing::warn!("failed to persist interruption marker: {e}");
            }
        }
        self.message_buffer.push_arc(Arc::new(msg));
    }

    /// turn 收尾（`WindingDown` 臂的唯一工作）：关 turn（checkpoint +
    /// `turn_end` hook 链）后发射 `Stopped`。期间 session 保持
    /// `WindingDown`（非 Idle）——`Stopped` 是"run 彻底结束"的对外
    /// 信号，必须晚于 hook 链（2026-09-21 拍板；headless CLI 见
    /// `Stopped` 即退出，顺序反了 hook 会被进程退出截断）。
    async fn finish_turn_wind_down(&mut self) {
        let reason = self.last_stop_reason.take();
        if self.current_turn.is_none() {
            // 无 turn 可关时的原因出口：idle 路径也会留 Stopped 原因
            // （如 standalone compact 被取消）——即发，不留给下一 turn。
            if let Some(reason) = reason {
                self.emit_lifecycle_stopped(reason);
            }
            return;
        }
        let (stop_reason, error) = match &reason {
            Some(StopReason::Completed { .. }) => ("completed", None),
            Some(StopReason::Cancelled { .. }) => ("cancelled", None),
            Some(StopReason::Shutdown) => ("shutdown", None),
            Some(StopReason::Failed { error }) => ("failed", Some(error.clone())),
            Some(StopReason::MaxIterations { .. }) => ("max_iterations", None),
            Some(StopReason::ToolLoop { .. }) => ("tool_loop", None),
            None => {
                // 防御兜底：正常出路都经 `note_stopped` / 循环底部 Err 臂
                // 留原因；走到这说明内核漏了路径，warn 留痕以便排查。
                tracing::warn!("turn ended without a recorded stop reason");
                ("unknown", None)
            }
        };
        self.complete_current_turn(stop_reason, error).await;
        self.emit_lifecycle_stopped(reason.unwrap_or(StopReason::Failed {
            error: "internal: turn ended without a recorded stop reason".to_string(),
        }));
    }

    /// 防御网（循环底部每次迭代调用）：正常收尾已在 `WindingDown` 臂
    /// 完成；这里只兜"直转 Idle 且悬挂 turn/原因"的异常路径。turn
    /// 悬挂 = 有代码绕过了 WindingDown，warn 留痕；仅原因残留（如
    /// standalone compact 被取消）是合法 idle 路径，静悄悄兑现即可。
    async fn complete_turn_if_needed(&mut self) {
        if self.context.current_state() != AgentState::Idle {
            return;
        }
        if self.current_turn.is_none() && self.last_stop_reason.is_none() {
            return;
        }
        if self.current_turn.is_some() {
            tracing::warn!("turn wind-down reached Idle directly (bypassed WindingDown arm)");
        }
        self.finish_turn_wind_down().await;
    }

    /// 关闭当前 turn：建 checkpoint（尽力）+ fire `turn_end` hook。
    /// "`turn_start` 恰好配一次 `turn_end`" 的主要兑现点（其余：`rewind` 的
    /// `cancel` 分支、loop 退出的 `is_shutdown` 防御）。
    async fn complete_current_turn(&mut self, stop_reason: &'static str, error: Option<String>) {
        let Some(turn) = self.current_turn.take() else {
            return;
        };
        if let Err(e) = turn.complete().await {
            tracing::warn!("Failed to complete turn: {}", e);
        }
        self.fire_turn_end(&turn, stop_reason, error).await;
    }

    /// fire `turn_end` hook：通知型、`fail-open`，await 全链兑现同 session
    /// 同点串行保序。checkpoint 建成与否都发——turn 结束是事实，
    /// checkpoint 失败已在上面留痕。
    async fn fire_turn_end(
        &self,
        turn: &super::turn::Turn,
        stop_reason: &str,
        error: Option<String>,
    ) {
        let payload = crate::hook::TurnEndInput {
            v: crate::utils::env::SPAWN_CONTRACT_VERSION,
            session_id: self.session_id.0.to_string(),
            cwd: self.working_dir.to_string_lossy().into_owned(),
            hook_event_name: crate::hook::POINT_TURN_END,
            user_msg_id: turn.user_msg_id.as_str().to_string(),
            stop_reason: stop_reason.to_string(),
            duration_ms: turn.elapsed_ms(),
            iterations: self.context.iteration_count(),
            error,
        };
        match serde_json::to_vec(&payload) {
            Ok(json) => {
                crate::hook::run_session_point(
                    &self.data_dir,
                    crate::hook::POINT_TURN_END,
                    self.session_id.as_str(),
                    &self.working_dir,
                    &json,
                )
                .await;
            }
            Err(e) => tracing::warn!("turn_end payload serialize failed: {e}"),
        }
    }

    /// Helper to note `Stopped(Failed)` (event deferred to turn wind-down)
    /// and return the error. This stops the agent gracefully without
    /// entering the outer error recovery loop.
    async fn fail_agent(&mut self, context: &str, error: AgentError) -> Result<(), AgentError> {
        let error_msg = format!("{context}: {error}");
        tracing::error!("failed: {}", error_msg);
        self.note_stopped(StopReason::Failed { error: error_msg });
        Err(error)
    }

    /// Emit error event (recoverable or not) and log it
    fn emit_error(&self, phase: crate::event::ErrorPhase, error: &str, is_recoverable: bool) {
        if is_recoverable {
            tracing::warn!("{:?} error (recoverable): {}", phase, error);
        } else {
            tracing::error!("{:?} error: {}", phase, error);
        }

        self.emit(Event::Agent(AgentEvent::Error {
            phase,
            error: error.to_string(),
            is_recoverable,
        }));
    }

    /// Emit retrying event
    fn emit_retrying(&self, attempt: u32, max_attempts: u32, reason: &str, wait: Duration) {
        self.emit(Event::Agent(AgentEvent::Retrying {
            attempt,
            max_attempts,
            reason: reason.to_string(),
            wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        }));
    }

    /// 记录 `Stopped` 原因（不发射）：lifecycle 事件统一推迟到 turn
    /// 收尾（checkpoint + `turn_end` hook）完成后发射——headless CLI
    /// 看到 `Stopped` 即退出关停 kernel，发射若早于收尾，hook 链会被
    /// 进程退出截断（2026-09-21 e2e 实证：checkpoint 落盘而
    /// `turn_end` 未触发）。**先记为准**：同一 turn 的后续 note（压缩取消后
    /// `fail_agent` 再记 Failed、shutdown 标记被消费后 `handle_cancel`
    /// 再记 Cancelled）多半是同一收尾的回声，首个终局信号才是真因
    /// （2026-09-21 评审：后者为准会反转用户取消意图）。消费即
    /// take——不会把上一 turn 的错配给下一 turn。
    fn note_stopped(&mut self, reason: StopReason) {
        if self.last_stop_reason.is_none() {
            self.last_stop_reason = Some(reason);
        }
    }

    /// `Stopped` lifecycle 事件的唯一发射口。`turn_origin` 消费即 take
    /// （与 `last_stop_reason` 同规约）：下一个不由 `User` 输入触发的
    /// turn（`/continue`、恢复重跑等）不得继承上一个 turn 的来源。
    fn emit_lifecycle_stopped(&mut self, reason: StopReason) {
        let origin = self.turn_origin.clone();
        self.set_turn_origin(None);
        self.emit(Event::Agent(AgentEvent::Lifecycle {
            state: AgentStatus::Stopped { reason, origin },
        }));
    }

    /// Note operation cancelled (event deferred to turn wind-down).
    fn note_operation_cancelled(&mut self, operation: &str) {
        self.note_stopped(StopReason::Cancelled {
            operation: Some(operation.to_string()),
        });
    }

    /// Note `Stopped` with the shutdown reason (kernel going down).
    fn note_stopped_shutdown(&mut self) {
        self.note_stopped(StopReason::Shutdown);
    }

    /// Note `Stopped` with completed reason.
    fn note_stopped_completed(&mut self, finish_reason: Option<crate::types::FinishReason>) {
        self.note_stopped(StopReason::Completed { finish_reason });
    }

    /// Emit user message event to frontend.
    fn emit_user_message_event(
        &self,
        message_id: &crate::types::MessageId,
        content: &[crate::types::ContentBlock],
        is_steer: bool,
    ) {
        // Annotations are model-context decor — the user's own bubble
        // must not show them (nor the host paths they carry).
        let content = crate::utils::asset::strip_image_annotations(content);
        let event = if is_steer {
            crate::event::UserEvent::Steer {
                message_id: message_id.clone(),
                content,
            }
        } else {
            crate::event::UserEvent::Message {
                message_id: message_id.clone(),
                content,
            }
        };
        self.emit(Event::User(event));
    }

    /// Push a message to buffer and emit the storage event (assistant/tool messages).
    fn push_message(&mut self, msg: Message) {
        let msg = Arc::new(msg);
        self.emit(Event::Internal(crate::event::InternalEvent::MessageAdded {
            message: msg.clone(),
        }));
        self.message_buffer.push_arc(msg);
    }

    /// Push a user message: emit frontend event, then push to buffer.
    fn push_user_message(&mut self, msg: Message) {
        let is_steer = msg
            .metadata
            .as_ref()
            .and_then(|meta| meta.get(crate::types::IS_STEER_META_KEY))
            .is_some_and(|value| value == "true");
        self.emit_user_message_event(&msg.id, &msg.content, is_steer);
        self.push_message(msg);
    }

    /// Extract text summary from content blocks for checkpoint display.
    /// Returns first 50 chars of the first text block, handling unicode boundaries.
    /// Replaces newlines with spaces to ensure single-line summary.
    fn extract_summary(content: &[crate::types::ContentBlock]) -> String {
        Self::extract_preview(content, 50)
    }

    /// 首个文本块的单行预览：先按字符截断再压平换行（UTF-8 安全，免全量拷贝）。
    fn extract_preview(content: &[crate::types::ContentBlock], max_chars: usize) -> String {
        let text = content
            .iter()
            .find_map(|block| match block {
                crate::types::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or("(no text)");

        let truncated = crate::utils::strs::truncate_by_chars(text, max_chars, "...");
        truncated.replace(['\n', '\r'], " ")
    }

    /// Start a new turn if not already in one.
    async fn start_turn_if_needed(&mut self) {
        if self.current_turn.is_some() {
            return;
        }
        // 在不可变借用内一次取齐，避免与后面对 self 的可变写入冲突。
        let found =
            self.message_buffer
                .messages()
                .iter()
                .rfind(|m| {
                    m.role == crate::types::Role::User
                        && !m.metadata.as_ref().is_some_and(|meta| {
                            meta.contains_key(crate::types::INTERRUPTED_META_KEY)
                        })
                })
                .map(|msg| {
                    let is_steer = msg
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta.get(crate::types::IS_STEER_META_KEY))
                        .is_some_and(|value| value == "true");
                    (
                        msg.id.clone(),
                        Self::extract_summary(&msg.content),
                        is_steer,
                        Self::extract_preview(&msg.content, TURN_HOOK_INPUT_PREVIEW_CHARS),
                    )
                });
        let Some((msg_id, summary, is_steer, input_preview)) = found else {
            return;
        };
        // 新 turn = 新原因周期：清掉可能残留（正常路径消费即 take，
        // 这里兜异常路径的保险）。
        self.last_stop_reason = None;
        let turn = Arc::new(super::turn::Turn::new(
            msg_id.clone(),
            self.session_id.0.clone(),
            summary,
            self.checkpoint_store.clone(),
            &self.data_dir,
        ));
        self.current_turn = Some(turn);

        // turn_start hook（通知型，fail-open）。锚定消息经 bus 异步
        // 落盘，此刻 `session cat` 可能还读不到它——preview 必须随
        // payload 自带。
        let payload = crate::hook::TurnStartInput {
            v: crate::utils::env::SPAWN_CONTRACT_VERSION,
            session_id: self.session_id.0.to_string(),
            cwd: self.working_dir.to_string_lossy().into_owned(),
            hook_event_name: crate::hook::POINT_TURN_START,
            user_msg_id: msg_id.as_str().to_string(),
            is_steer,
            input_preview,
        };
        match serde_json::to_vec(&payload) {
            Ok(json) => {
                crate::hook::run_session_point(
                    &self.data_dir,
                    crate::hook::POINT_TURN_START,
                    self.session_id.as_str(),
                    &self.working_dir,
                    &json,
                )
                .await;
            }
            Err(e) => tracing::warn!("turn_start payload serialize failed: {e}"),
        }
    }

    /// Rewind handler for `AgentInput::Rewind`: cancels any in-flight
    /// turn, then truncates context and files back to the checkpoint.
    async fn process_rewind(
        &mut self,
        message_id: MessageId,
        target: crate::checkpoint::RewindTarget,
        result_tx: tokio::sync::mpsc::Sender<Result<(), AgentError>>,
    ) -> Result<(), AgentError> {
        if let Some(turn) = self.current_turn.take() {
            if let Err(e) = turn.cancel().await {
                tracing::warn!("Failed to cancel turn on rewind: {}", e);
            }
            // rewind 取消的 turn 也算 turn 结束（reason=rewound）——
            // turn_start 发过就必须有 turn_end。原因槽一并清掉：本
            // turn 作废，里面的原因不得留给下一 turn。
            self.last_stop_reason = None;
            self.fire_turn_end(&turn, "rewound", None).await;
        }

        // Rewind is keyed by message id on two independent stores: the live
        // message buffer (context) and the checkpoint store (files). Either
        // side may be missing — compaction rewrites the buffer but keeps
        // checkpoints, while a message may exist without any checkpoint.
        // Process whichever side has the id; error only when neither does.
        let in_buffer = self
            .message_buffer
            .messages()
            .iter()
            .any(|m| m.id == message_id);

        let has_checkpoint = match self
            .checkpoint_store
            .get_session_checkpoints(&self.session_id)
            .await
        {
            Ok(checkpoints) => checkpoints
                .iter()
                .any(|c| c.message_id == message_id.as_str()),
            Err(e) => {
                // Treat a transient store error as "no checkpoint": context
                // truncation can still proceed, but keep it observable.
                tracing::warn!("Failed to list checkpoints on rewind: {}", e);
                false
            }
        };

        if !in_buffer && !has_checkpoint {
            let err =
                AgentError::Serialization(format!("Message {} not found", message_id.as_str()));
            let _ = result_tx.try_send(Err(err.clone()));
            return Err(err);
        }

        // Checkpoint first: on failure nothing has been mutated yet, so the
        // session stays consistent.
        if has_checkpoint {
            let result = super::turn::Turn::rewind_to_checkpoint(
                &self.session_id,
                &message_id,
                target,
                &self.checkpoint_store,
            )
            .await;

            if let Err(e) = &result {
                let err = AgentError::Serialization(e.to_string());
                let _ = result_tx.try_send(Err(err.clone()));
                return Err(err);
            }
        }

        if in_buffer && target.restore_conversation() {
            let truncated = self.truncate_at(&message_id);
            debug_assert!(truncated, "presence checked above");
        }

        // Always re-emit the authoritative in-memory history: the checkpoint
        // rewind restores an on-disk messages snapshot that may no longer
        // match the buffer (e.g. a pre-compaction snapshot), so the persister
        // must overwrite it with the current buffer.
        let updated_messages: Vec<Arc<Message>> = self.message_buffer.messages().to_vec();
        self.emit(Event::Internal(
            crate::event::InternalEvent::MessageReplaced {
                messages: updated_messages.clone(),
            },
        ));

        if let Err(e) = result_tx.try_send(Ok(())) {
            tracing::warn!("Failed to send rewind success result: {:?}", e);
        }
        Ok(())
    }

    /// Resolve the current provider and model config for this session from the session store.
    /// Caches the result in `current_provider` and `current_model_config`.
    async fn resolve_model(
        &mut self,
    ) -> Result<
        (
            Arc<dyn crate::provider::Provider>,
            Arc<crate::provider::ModelConfig>,
        ),
        AgentError,
    > {
        let (provider, model_config) = self
            .shared
            .resolve_model(&self.session_id)
            .await
            .map_err(|e| AgentError::Other(format!("Model resolution failed: {e}")))?;
        let mut effective_config = (*model_config).clone();
        effective_config.tool_support = crate::provider::tool_mode::session_tool_support(
            effective_config.tool_support,
            self.defer_active,
        );
        let model_config = Arc::new(effective_config);
        self.current_provider = Some(Arc::clone(&provider));
        self.current_model_config = Some(Arc::clone(&model_config));
        Ok((provider, model_config))
    }

    /// 开轮时登记任务轮次（`User` 与带任务来源的空闲 `Steer` 共用）：
    /// 先同步 `turn_origin`（输入已离开 mailbox，`CancelTask` 据此认领在跑
    /// 轮次），再记 `turn_started` 并把序号写回 origin。
    /// 返回 `false` 表示任务已结案或正处于 `review`/`blocked` 暂停态，调用方丢弃
    /// 该输入、不再执行。
    async fn track_turn_start(&mut self, mut origin: Option<crate::types::InputOrigin>) -> bool {
        self.auto_continue_used = false;
        let task_id = match &origin {
            Some(crate::types::InputOrigin::Task { task_id, .. }) => Some(*task_id),
            _ => None,
        };
        self.set_turn_origin(origin.clone());
        if let (Some(task_id), Some(tracker)) = (task_id, &self.turn_tracker) {
            let started = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                tracker.turn_started(&task_id, &self.session_id),
            )
            .await;
            let seq = match started {
                Ok(crate::tasks::TurnStart::Closed) => {
                    // 结案/进 review/blocked 与入队并发时信箱可能没撤到：不执行已暂停或结案任务的旧信封。
                    self.set_turn_origin(None);
                    return false;
                }
                Ok(crate::tasks::TurnStart::Started(seq)) => seq,
                Err(_) => {
                    tracing::warn!(task = %task_id, "turn start was not recorded");
                    None
                }
            };
            if let (Some(seq), Some(crate::types::InputOrigin::Task { turn_seq, .. })) =
                (seq, origin.as_mut())
            {
                *turn_seq = Some(seq);
                self.set_turn_origin(origin);
            }
        }
        true
    }

    async fn handle_input(&mut self, input: AgentInput) -> Result<(), AgentError> {
        match input {
            AgentInput::User { content, origin } => {
                if !self.track_turn_start(origin).await {
                    return Ok(());
                }
                // 来源标记随本 turn 走：终态事件带回给异步发起方对账。
                self.inject_user_message(content, false).await
            }
            AgentInput::Steer { content, .. } => self.inject_user_message(content, true).await,
            AgentInput::CancelTask { .. } => {
                // 由 Conductor 处理（mailbox 撤回 + 按在跑轮次取消），到不了 agent。
                Ok(())
            }
            AgentInput::Btw { .. } => {
                // 旁问由 conductor 直接应答（只读快照旁路，不经 agent
                // 输入流）——本臂结构性不可达，防御性 warn 不 panic。
                tracing::warn!("btw input reached agent handle_input; ignoring");
                Ok(())
            }
            AgentInput::Shutdown => {
                tracing::info!("received shutdown signal");
                self.cancel_token.cancel_for_shutdown();
                self.context.transition_to(AgentState::Idle);
                Ok(())
            }
            AgentInput::Compact => {
                tracing::info!("received compact request");
                match self
                    .force_full_compact(crate::hook::CompactTrigger::Manual)
                    .await
                {
                    Ok(_) => {}
                    Err(CompactError::Cancelled) => self.handle_cancel("compaction").await?,
                    Err(CompactError::Failed(e)) => {
                        tracing::warn!("force_full_compact failed: {}", e);
                    }
                }
                Ok(())
            }
            AgentInput::Continue => {
                // Do not reset a pending cancellation: it will be observed by
                // the upcoming streaming select and terminate the loop.
                self.context.transition_to(AgentState::Streaming);
                Ok(())
            }
            AgentInput::Rewind {
                message_id,
                target,
                result_tx,
            } => {
                tracing::info!("received rewind to {}", message_id.as_str());
                self.process_rewind(message_id, target, result_tx).await?;
                Ok(())
            }
            AgentInput::Clear => {
                self.handle_clear().await;
                Ok(())
            }
            AgentInput::PermissionResponse { .. } => {
                // Handled directly by Checker via input_bus subscription
                Ok(())
            }
            AgentInput::AskUserResponse { .. } => {
                // Handled directly by AskUserTool via input_bus subscription
                Ok(())
            }
            AgentInput::Cancel => {
                tracing::info!("received cancel signal");
                self.cancel_token.cancel();
                self.context.transition_to(AgentState::Idle);
                Ok(())
            }
        }
    }

    /// Inject a user message and transition to Streaming.
    /// Also creates a checkpoint for rewind support.
    async fn inject_user_message(
        &mut self,
        content: Vec<ContentBlock>,
        is_steer: bool,
    ) -> Result<(), AgentError> {
        // No cancel reset here: a cancellation that landed after the Idle
        // check must abort the upcoming stream, not be swallowed.
        let mut msg = Message::with_blocks(Role::User, content);
        if is_steer {
            let mut metadata = std::collections::HashMap::from([(
                crate::types::IS_STEER_META_KEY.to_string(),
                "true".to_string(),
            )]);
            // mid-turn steer 是 turn 内产物（能走到 Streaming 臂注入
            // 时 turn 已开始）：打 turn-internal 标记，循环哨兵扫描对
            // 它透明——与 max_iterations 不因 steer 重置对齐。Idle 臂
            // 注入的 steer 拉起新 turn（此处 current_turn 为空），
            // 不打标记，保持哨兵的 turn 硬边界。
            if self.current_turn.is_some() {
                metadata.insert(
                    crate::types::TURN_INTERNAL_META_KEY.to_string(),
                    "true".to_string(),
                );
            }
            msg.metadata = Some(metadata);
        }

        // Note: checkpoint record will be created when turn starts (in start_turn_if_needed)
        // We only persist the message here, the turn object is created later
        self.push_user_message(msg);
        self.context.transition_to(AgentState::Streaming);
        Ok(())
    }

    /// Truncate messages at the given message ID (remove it and everything after).
    /// This rewinds to the state just before this message was sent.
    /// Returns true if truncation was performed, false if message not found.
    fn truncate_at(&mut self, message_id: &MessageId) -> bool {
        let messages = self.message_buffer.messages_mut();

        // Find the index of the target message
        let target_index = messages.iter().position(|m| m.id == *message_id);

        if let Some(index) = target_index {
            // Truncate to keep messages before the target (remove target and everything after)
            messages.truncate(index);

            tracing::info!(
                "Truncated to before message {} (kept {} messages)",
                message_id.as_str(),
                messages.len()
            );
            true
        } else {
            false
        }
    }

    pub(crate) fn sync_dynamic_tools(&mut self) {
        for source in &self.shared.tool_catalogs {
            self.tool_registry
                .sync_catalog_add_only(source.catalog_tools(), |name| {
                    self.tool_exposure_policy.is_blocked(name)
                });
        }

        // Self-heal tool_search when deferred tools arrive after spawn; static
        // prompt namespaces intentionally stay a spawn-time snapshot for caching.
        let ts_name = crate::tools::tool_search::TOOL_SEARCH_TOOL_NAME;
        if !self.tool_registry.has(ts_name) && !self.tool_exposure_policy.is_blocked(ts_name) {
            let has_deferred = self.tool_registry.any_tool(|t| {
                self.tool_exposure_policy.exposure_of(t) == crate::tools::ToolExposure::Deferred
            });
            if has_deferred {
                self.tool_registry
                    .register(crate::tools::tool_search::ToolSearchTool::new(
                        self.tool_exposure_policy.clone(),
                    ));
            }
        }
    }

    pub(crate) fn current_declared_tools(&self) -> Vec<Arc<crate::types::ToolDefinition>> {
        self.tool_exposure_policy
            .declared_definitions_for_messages(&self.tool_registry, self.message_buffer.messages())
    }

    async fn handle_streaming(&mut self) -> Result<(), AgentError> {
        // Resolve current model for this session (cached in self.current_provider / current_model_config)
        let (provider, model_config) = self.resolve_model().await?;

        // 1. Check and run compaction if needed (at the very beginning)
        if self
            .maybe_compact_messages(&provider, &model_config)
            .await?
        {
            tracing::info!("performed auto-compaction before streaming");
        }

        // 2. Prepare streaming
        tracing::debug!(
            "iteration {}/{}",
            self.context.iteration_count(),
            self.max_iterations,
        );

        let assistant_msg_id = MessageId::new();
        self.emit(Event::Model(ModelEvent::Request {
            message_id: assistant_msg_id.clone(),
            message_count: self.message_buffer.len(),
        }));

        // Validate and clean message buffer before sending to provider
        self.message_buffer.sanitize();

        // Clone messages and tools for the spawned task (needs 'static)
        let messages: Vec<Arc<Message>> = self.message_buffer.messages().to_vec();
        let provider_messages: Vec<Arc<Message>> = messages
            .into_iter()
            .filter(|m| !matches!(m.role, Role::Internal))
            .collect();

        let tools = self.current_declared_tools();

        let request_config =
            crate::provider::resolve_request_config(&provider_messages, &tools, &model_config)
                .map_err(AgentError::Provider)?;

        // Spawn provider request in a separate task to allow cancellation
        let stream_task = tokio::spawn(
            async move {
                provider
                    .stream(&provider_messages, &tools, &request_config)
                    .await
            }
            .instrument(tracing::Span::current()),
        );
        let abort_handle = stream_task.abort_handle();

        tracing::debug!("waiting for model stream to start");

        let mut stream = tokio::select! {
            biased;
            () = self.cancel_token.cancelled() => {
                abort_handle.abort();
                return Err(AgentError::Cancelled("stream creation".into()));
            }
            result = stream_task => match result {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => return Err(AgentError::Provider(e)),
                Err(e) if e.is_cancelled() => {
                    return Err(AgentError::Cancelled("stream creation".into()));
                }
                Err(e) => return Err(AgentError::StreamTaskPanicked(e.to_string())),
            }
        };

        let mut result = self
            .collect_stream_output(&mut stream, assistant_msg_id.clone())
            .await?;

        // Track consecutive key-cap aborts (degenerate tool arguments). One
        // clean response resets the streak; hitting the limit stops the turn
        // with a visible error instead of looping abort-and-continue.
        if let Err(e) = self.record_key_cap_outcome(result.key_cap_aborted) {
            return Err(e);
        }

        // MaxTokens can interrupt mid-tool-call: never execute partial calls or
        // persist tool_calls followed by "continue" without tool results. If no
        // text was produced either, drop the thinking-only remnant too so we do
        // not persist an assistant with empty content on OpenAI (`content: []`).
        if result.finish_reason == Some(crate::types::FinishReason::MaxTokens)
            && !result.tool_calls.is_empty()
        {
            tracing::info!(
                dropped_tool_calls = result.tool_calls.len(),
                "dropping incomplete tool calls from MaxTokens-truncated response"
            );
            result.tool_calls.clear();
            let has_text = result.content_blocks.iter().any(
                |b| matches!(b, crate::types::ContentBlock::Text { text } if !text.is_empty()),
            );
            if !has_text {
                result.content_blocks.clear();
            }
        }

        let end_content = result.content_blocks.clone();
        let has_tool_calls = !result.tool_calls.is_empty();

        if result.has_persistable_payload() {
            let mut msg = Message::with_blocks(Role::Assistant, result.content_blocks);
            msg.id = assistant_msg_id.clone();
            if !result.tool_calls.is_empty() {
                msg.tool_calls = Some(result.tool_calls);
            }
            if let Some(usage) = result.token_usage {
                msg.token_usage = Some(MessageTokenUsage {
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    total_tokens: usage.total_tokens(),
                });
            }
            if let Some(response_id) = result.response_id {
                msg.response_id = Some(response_id);
            }
            msg.model_id = Some(model_config.model_id.clone());
            if let Some(fr) = result.finish_reason {
                msg.finish_reason = Some(fr);
            }

            self.push_message(msg);
        }

        self.emit(Event::Model(ModelEvent::End {
            message_id: assistant_msg_id.clone(),
            content: end_content,
        }));

        self.transition_after_streaming(result.finish_reason, has_tool_calls)
            .await
    }

    /// Record the outcome of one collected response for the key-cap
    /// (degenerate tool arguments) guard: increment the streak on abort,
    /// reset it on a clean response, and give up once the streak reaches
    /// the limit.
    fn record_key_cap_outcome(&mut self, aborted: bool) -> Result<(), AgentError> {
        if aborted {
            self.key_cap_streak += 1;
            if self.key_cap_streak >= KEY_CAP_STREAK_LIMIT {
                tracing::error!(
                    streak = self.key_cap_streak,
                    "tool call arguments kept exceeding the JSON key cap; \
                     giving up instead of retrying"
                );
                return Err(AgentError::DegenerateOutput {
                    attempts: self.key_cap_streak,
                });
            }
        } else {
            self.key_cap_streak = 0;
        }
        Ok(())
    }

    /// Collect all output from the stream until completion
    async fn collect_stream_output(
        &mut self,
        stream: &mut crate::provider::ModelStream,
        message_id: MessageId,
    ) -> Result<super::stream_collector::StreamCollectionResult, AgentError> {
        use super::stream_collector::StreamCollectorState;
        use crate::provider::ModelStreamItem;

        let mut state = StreamCollectorState::default();

        loop {
            tokio::select! {
                biased;
                () = self.cancel_token.cancelled() => {
                    return Err(AgentError::Cancelled("streaming".into()));
                }
                item = stream.try_next() => match item {
                    Ok(Some(item)) => match item {
                        ModelStreamItem::Chunk(chunk) => {
                            state.handle_chunk(&chunk);
                            self.emit(Event::Model(ModelEvent::Chunk {
                                message_id: message_id.clone(),
                                content: chunk,
                            }));
                        }
                        ModelStreamItem::ToolCallDelta { id, name, arguments_delta } => {
                            if let Some(summary) =
                                state.handle_tool_call_delta(&id, &name, &arguments_delta)
                            {
                                tracing::warn!("{}", summary);
                            }
                            if state.tool_call_key_limit_hit() {
                                // Degenerate argument output (e.g. thousands
                                // of repeated JSON keys). Aborting early and
                                // pretending MaxTokens truncation reuses the
                                // drop-partial-calls + auto-continue path
                                // instead of streaming garbage for minutes.
                                tracing::warn!(
                                    tool = %name,
                                    tool_id = %id,
                                    "tool call arguments exceeded JSON key cap; \
                                     aborting stream as degenerate output"
                                );
                                if state.finish_reason().is_none() {
                                    state.handle_response_meta(
                                        None,
                                        Some(crate::types::FinishReason::MaxTokens),
                                    );
                                }
                                state.mark_key_cap_abort();
                                break;
                            }
                            self.emit(Event::Model(ModelEvent::ToolCallDelta {
                                message_id: message_id.clone(),
                                tool_id: id,
                                tool_name: name,
                                arguments_delta,
                            }));
                        }
                        ModelStreamItem::ToolCall(request) => {
                            state.handle_tool_call(request);
                        }
                        ModelStreamItem::Complete => break,
                        ModelStreamItem::Fallback { from, to } => {
                            self.emit(Event::Model(ModelEvent::Fallback {
                                message_id: message_id.clone(),
                                from,
                                to,
                            }));
                        }
                        ModelStreamItem::TokenUsage(usage) => {
                            let total = usage.total_tokens();
                            state.handle_token_usage(usage);
                            // Context window from the model resolved at stream start;
                            // fall back to the default constant (should not happen).
                            let context_window = self
                                .current_model_config
                                .as_ref()
                                .map_or(crate::compactor::DEFAULT_CONTEXT_WINDOW, |c| {
                                    c.context_window
                                });
                            self.emit(Event::Model(ModelEvent::TokenUsage {
                                message_id: message_id.clone(),
                                prompt_tokens: usage.prompt_tokens,
                                completion_tokens: usage.completion_tokens,
                                total_tokens: total,
                                context_window,
                            }));
                        }
                        ModelStreamItem::ResponseMeta { response_id, finish_reason } => {
                            tracing::debug!(
                                "received response meta: id={:?}, finish_reason={:?}",
                                response_id,
                                finish_reason
                            );
                            state.handle_response_meta(response_id, finish_reason);
                        }
                    },
                    Ok(None) => break,
                    Err(e) => {
                        return Err(AgentError::Provider(e));
                    }
                }
            }
        }

        let result = state.build_result();

        // Record token usage once per stream. Providers may emit TokenUsage
        // multiple times per response (e.g. choice-level and top-level usage
        // chunks); the final event carries the complete values.
        if let (Some(usage), Some(store)) = (result.token_usage, &self.shared.usage_store) {
            if let Some(ref model_config) = self.current_model_config {
                let record = crate::storage::UsageRecord::new(
                    self.session_id.clone(),
                    usage,
                    model_config.model_id.clone(),
                    model_config.provider.to_string(),
                    crate::storage::UsageType::Normal,
                );
                if let Err(e) = store.record(&record).await {
                    tracing::warn!("Failed to record token usage: {}", e);
                }
            }
        }

        Ok(result)
    }

    /// Force full compaction (skip micro-compaction).
    pub(super) async fn force_full_compact(
        &mut self,
        trigger: crate::hook::CompactTrigger,
    ) -> Result<String, CompactError> {
        // Bracket the whole attempt (model resolution included) so every
        // manual compact — even one that fails up front — emits the event
        // pair status cards materialize and settle on. The agent state
        // stays `Compacting` until the outcome is OUT: a standalone
        // compact's prev state is Idle, and restoring early would let the
        // channel watchdog sweep the live compact card as a false
        // "session lost" timeout while result handling is still awaiting.
        let prev_state = self.begin_compaction();
        let (provider, model_config) = match self.resolve_model().await {
            Ok(resolved) => resolved,
            Err(e) => {
                let error = format!("Model resolution failed: {e}");
                self.emit_compaction_event(false);
                self.emit_compacted(&Err(error.clone()));
                self.restore_compaction_state(prev_state);
                return Err(CompactError::Failed(error));
            }
        };
        self.message_buffer.sanitize();
        self.sync_dynamic_tools();
        let Some(compactor) = self.shared.compactor.as_ref() else {
            let error = "No compactor configured".to_string();
            self.emit_compaction_event(false);
            self.emit_compacted(&Err(error.clone()));
            self.restore_compaction_state(prev_state);
            return Err(CompactError::Failed(error));
        };
        let old_count = self.message_buffer.len();
        let tools = self.current_declared_tools();
        self.run_pre_compact_hook(trigger, compactor, &tools, &model_config)
            .await;

        let result = compactor
            .full_compact(
                self.message_buffer.messages(),
                &tools,
                provider,
                &model_config,
                Some(self.cancel_token.runtime_token()),
            )
            .await
            .map(Some);

        self.emit_compaction_event(false);
        let outcome = self
            .handle_compaction_result(result, old_count, &model_config)
            .await;
        self.restore_compaction_state(prev_state);
        outcome
    }

    /// `pre_compact` 通知钩子（fail-open，同步 await）：在改写历史前给
    /// 脚本一次把任务状态落盘兜底的机会。token 与阈值口径与
    /// `Compactor::should_compact` 一致（provider 视角的净化历史）。
    /// 空会话（仅 System/Internal/两条固定会话消息）直接跳过；无钩子时由
    /// `run_session_notify` 在锁内扫目录后跳过负载构造。
    async fn run_pre_compact_hook(
        &self,
        trigger: crate::hook::CompactTrigger,
        compactor: &crate::compactor::Compactor,
        tools: &[Arc<crate::types::ToolDefinition>],
        model_config: &crate::provider::ModelConfig,
    ) {
        let messages = self.message_buffer.messages();
        if !messages.iter().any(|m| {
            !matches!(m.role, Role::System | Role::Internal)
                && !crate::prompt::is_session_env_message(m)
                && !crate::prompt::is_session_skills_message(m)
        }) {
            return;
        }
        crate::hook::run_session_notify(
            &self.data_dir,
            crate::hook::POINT_PRE_COMPACT,
            self.session_id.as_str(),
            &self.working_dir,
            || {
                let provider_messages = MessageBuffer::sanitized_model_messages(&messages);
                crate::hook::PreCompactInput {
                    v: crate::utils::env::SPAWN_CONTRACT_VERSION,
                    session_id: self.session_id.0.to_string(),
                    cwd: self.working_dir.to_string_lossy().into_owned(),
                    hook_event_name: crate::hook::POINT_PRE_COMPACT,
                    trigger,
                    estimated_tokens: crate::compactor::Compactor::calculate_tokens(
                        &provider_messages,
                        tools,
                        model_config,
                    ),
                    threshold: compactor.threshold(model_config),
                }
            },
            Some(&self.create_runtime_token()),
        )
        .await;
    }

    /// Transition into `Compacting` and emit the start event; returns the state
    /// to restore with [`Self::end_compaction`].
    fn begin_compaction(&self) -> AgentState {
        let prev_state = self.context.current_state();
        if !self.context.transition_to(AgentState::Compacting) {
            tracing::warn!("Failed to transition to Compacting from {:?}", prev_state);
        }
        self.emit_compaction_event(true);
        prev_state
    }

    /// Restore the pre-compaction state and emit the end event (auto
    /// compaction mid-run: the restored state is non-Idle, so restoring
    /// before result handling can't trip the channel watchdog).
    fn end_compaction(&self, prev_state: AgentState) {
        self.restore_compaction_state(prev_state);
        self.emit_compaction_event(false);
    }

    /// Restore the pre-compaction state without emitting — the event pair
    /// was already completed.
    fn restore_compaction_state(&self, prev_state: AgentState) {
        if !self.context.transition_to(prev_state) {
            tracing::warn!(
                "Failed to transition back to {:?} from Compacting",
                prev_state
            );
        }
    }

    /// Handle compaction result and persist every rewrite.
    /// Cancellation is returned as [`CompactError::Cancelled`] without side
    /// effects so every caller unwinds through `handle_cancel` exactly once.
    async fn handle_compaction_result(
        &mut self,
        result: Result<Option<crate::compactor::CompactionResult>, CompactionError>,
        old_count: usize,
        model_config: &crate::provider::ModelConfig,
    ) -> Result<String, CompactError> {
        let compact_result = match result {
            Ok(None) => Ok("No compaction needed".to_string()),
            Ok(Some(compaction_result)) => {
                // Record compactor token usage
                self.record_compactor_token_usage(compaction_result.token_usage, model_config)
                    .await;

                let rewritten = self
                    .apply_compacted_messages(compaction_result.messages)
                    .await;
                let new_count = self.message_buffer.len();
                let compacted_count = old_count.saturating_sub(new_count);

                Ok(if !rewritten {
                    "No compaction needed".to_string()
                } else if compacted_count > 0 {
                    info!(
                        "compaction completed: {} -> {} messages (compacted {})",
                        old_count, new_count, compacted_count
                    );
                    format!("Compacted {compacted_count} messages")
                } else {
                    "Compaction rewrite completed".to_string()
                })
            }
            Err(CompactionError::Cancelled) => {
                tracing::info!("compaction cancelled");
                Err(CompactError::Cancelled)
            }
            Err(CompactionError::Api(e) | CompactionError::ContextOverflow(e)) => {
                tracing::warn!("compaction failed: {}", e);
                self.emit_error(crate::event::ErrorPhase::Compaction, &e, false);
                Err(CompactError::Failed(format!("Compaction failed: {e}")))
            }
        };

        self.emit_compacted(&compact_result);
        compact_result
    }

    /// Emit the compaction outcome — always after the matching
    /// `Compacting { active: false }`, so consumers settle in order.
    fn emit_compacted<E: std::fmt::Display>(&self, result: &Result<String, E>) {
        let (summary, is_error) = match result {
            Ok(summary) => (summary.clone(), false),
            Err(error) => (error.to_string(), true),
        };
        self.emit(Event::Model(ModelEvent::Compacted { summary, is_error }));
    }

    /// Emit compaction start/end event.
    fn emit_compaction_event(&self, active: bool) {
        self.emit(Event::Model(ModelEvent::Compacting { active }));
    }

    /// Notify frontends that the mailbox shrank (this agent just consumed
    /// pending items); enqueues/consumes by other paths emit their own.
    async fn emit_mailbox_changed(&self) {
        let (steer, queued) = self.mailbox.lens().await;
        self.emit(Event::Agent(AgentEvent::MailboxChanged { steer, queued }));
    }

    /// Record compactor token usage
    async fn record_compactor_token_usage(
        &self,
        usage: crate::provider::TokenUsage,
        model_config: &crate::provider::ModelConfig,
    ) {
        if usage.prompt_tokens == 0 && usage.completion_tokens == 0 {
            return; // No usage to record
        }
        if let Some(store) = &self.shared.usage_store {
            let record = crate::storage::UsageRecord::new(
                self.session_id.clone(),
                usage,
                model_config.model_id.clone(),
                model_config.provider.to_string(),
                crate::storage::UsageType::Compactor,
            );
            if let Err(e) = store.record(&record).await {
                tracing::warn!("Failed to record compactor token usage: {}", e);
            }
        }
    }

    /// Apply compacted messages and persist every actual history rewrite.
    async fn apply_compacted_messages(&mut self, messages: Vec<Arc<Message>>) -> bool {
        // Keep the system message and the two fixed session messages
        // (env, skills) from the old buffer head — a compaction must not
        // strip the session of its environment/skills index for the rest of
        // the run. Their copies inside `messages` (partial-compact tails)
        // are dropped since the preserved head copies take their place.
        let new_messages: Vec<Arc<Message>> = self
            .message_buffer
            .messages()
            .iter()
            .filter(|message| message.role == Role::System)
            .take(1)
            .cloned()
            .chain(
                self.message_buffer
                    .messages()
                    .iter()
                    .filter(|m| {
                        crate::prompt::is_session_env_message(m)
                            || crate::prompt::is_session_skills_message(m)
                    })
                    .cloned(),
            )
            .chain(
                messages
                    .iter()
                    .filter(|message| {
                        !matches!(message.role, Role::System | Role::Internal)
                            && !crate::prompt::is_session_env_message(message)
                            && !crate::prompt::is_session_skills_message(message)
                    })
                    .cloned(),
            )
            .collect();
        if self.message_buffer.messages() == new_messages {
            return false;
        }

        // 两条固定会话消息（env、skills）是内存件（system 同理）：每轮
        // spawn 都经 upsert_session_messages 重插，持久化它们会让
        // list_messages 把环境块/skills 索引当用户消息漏给展示层
        // （compaction 后首次露出的即此因）。
        let replacement = new_messages
            .iter()
            .filter(|message| {
                message.role != Role::System
                    && !crate::prompt::is_session_env_message(message)
                    && !crate::prompt::is_session_skills_message(message)
            })
            .cloned()
            .collect();
        *self.message_buffer.messages_mut() = new_messages;
        self.emit(Event::Internal(
            crate::event::InternalEvent::MessageReplaced {
                messages: replacement,
            },
        ));
        true
    }

    /// Check and run compaction if needed.
    /// Returns `Ok(true)` if compaction occurred, or `Err(Cancelled)` so an
    /// active turn unwinds through `handle_cancel` without sending a request.
    async fn maybe_compact_messages(
        &mut self,
        provider: &Arc<dyn crate::provider::Provider>,
        model_config: &crate::provider::ModelConfig,
    ) -> Result<bool, AgentError> {
        self.message_buffer.sanitize();
        self.sync_dynamic_tools();
        let Some(compactor) = self.shared.compactor.as_ref() else {
            return Ok(false); // No compactor configured, skip
        };
        let tools = self.current_declared_tools();
        // Pre-check so quiet turns do not flash Compacting state; auto_compact
        // re-evaluates the threshold and then honors the micro-compaction
        // config before falling back to a full summary.
        if !compactor.should_compact(self.message_buffer.messages(), &tools, model_config) {
            return Ok(false);
        }
        let old_count = self.message_buffer.len();
        let prev_state = self.begin_compaction();
        self.run_pre_compact_hook(
            crate::hook::CompactTrigger::Auto,
            compactor,
            &tools,
            model_config,
        )
        .await;
        let result = compactor
            .auto_compact(
                self.message_buffer.messages(),
                &tools,
                Arc::clone(provider),
                model_config,
                Some(self.cancel_token.runtime_token()),
            )
            .await;
        self.end_compaction(prev_state);
        match self
            .handle_compaction_result(result, old_count, model_config)
            .await
        {
            Ok(_) => Ok(true),
            Err(CompactError::Cancelled) => Err(AgentError::Cancelled("compaction".into())),
            Err(CompactError::Failed(e)) => {
                tracing::warn!("auto-compaction failed: {}", e);
                Ok(false)
            }
        }
    }

    /// Transition to appropriate state after streaming completes.
    /// `has_tool_calls` describes the completion just collected — never
    /// sniff the buffer tail, which may be a stale earlier message when an
    /// empty completion persisted nothing.
    async fn transition_after_streaming(
        &mut self,
        finish_reason: Option<crate::types::FinishReason>,
        has_tool_calls: bool,
    ) -> Result<(), AgentError> {
        let is_consistent = is_stream_completion_consistent(finish_reason, has_tool_calls);

        if !is_consistent {
            let error = format!(
                "inconsistent model stream completion: finish_reason={finish_reason:?}, has_tool_calls={has_tool_calls}"
            );
            tracing::error!("{error}");
            self.note_stopped(StopReason::Failed {
                error: error.clone(),
            });
            self.context.transition_to(AgentState::WindingDown);
            return Ok(());
        }

        match finish_reason {
            Some(FinishReason::ToolCalls) => {
                let tool_count = self
                    .message_buffer
                    .messages()
                    .last()
                    .and_then(|m| m.tool_calls.as_ref())
                    .map_or(0, |v| v.len());
                tracing::debug!(
                    "detected {} tool call(s), transitioning to ExecutingTool",
                    tool_count
                );
                self.context.transition_to(AgentState::ExecutingTool);
                return Ok(());
            }
            Some(FinishReason::MaxTokens) => {
                if should_auto_continue(&mut self.auto_continue_used, finish_reason) {
                    tracing::info!(?finish_reason, "auto-injecting 'continue' user message");
                    // turn-internal 标记：turn 未结束（与 max_iterations
                    // 不因它重置一致），哨兵扫描对它透明。
                    let msg = Message::user_turn_internal("continue");
                    self.push_user_message(msg);
                    self.context.transition_to(AgentState::Streaming);
                } else {
                    tracing::warn!(
                        ?finish_reason,
                        "model stopped again after auto-continue; not continuing a second time"
                    );
                    self.note_stopped_completed(finish_reason);
                    self.context.transition_to(AgentState::WindingDown);
                }
                return Ok(());
            }
            Some(FinishReason::PauseTurn) => {
                let error = "Anthropic pause_turn requires preserving server-side tool state, which is not supported";
                tracing::error!("{error}");
                self.note_stopped(StopReason::Failed {
                    error: error.to_string(),
                });
                self.context.transition_to(AgentState::WindingDown);
                return Ok(());
            }
            Some(FinishReason::Refusal) => {
                self.note_stopped_completed(finish_reason);
                self.context.transition_to(AgentState::WindingDown);
                return Ok(());
            }
            Some(FinishReason::Stop | FinishReason::Repeat) => {}
            None | Some(FinishReason::ContentFilter | FinishReason::Unknown) => {
                unreachable!("inconsistent finish reasons returned above")
            }
        }

        self.note_stopped_completed(finish_reason);
        self.context.transition_to(AgentState::WindingDown);
        Ok(())
    }

    // handle_execute_tool is defined in tool_exec.rs

    #[tracing::instrument(skip(self))]
    async fn handle_streaming_with_retry(&mut self) -> Result<(), AgentError> {
        // Loose budget for rate limits (429): exponential backoff with
        // jitter, `Retry-After` honored. The counter is per turn — a
        // successful stream returns Ok and the next turn starts fresh.
        let max_retries = crate::utils::env::env_parse::<u32>(&format!(
            "{}STREAM_MAX_RETRIES",
            crate::ENV_PREFIX
        ))
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_STREAM_MAX_RETRIES);
        // Wall-clock budget for the whole retry loop (whichever limit hits
        // first ends the turn): without it, 20 retries × minute-scale
        // backoffs can spin a turn for over an hour during an upstream
        // outage — observed 2026-11-24: two unattended turns retried
        // 77/78 minutes and then vanished without a trace. Failing at a
        // bounded time produces a clear error that cron/GUI surfaces.
        let retry_budget = Duration::from_secs(
            crate::utils::env::env_parse::<u64>(&format!(
                "{}STREAM_RETRY_BUDGET_SECS",
                crate::ENV_PREFIX
            ))
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_STREAM_RETRY_BUDGET_SECS),
        );
        let retry_started = std::time::Instant::now();
        let mut attempt = 0;
        let mut context_recovery_attempted = false;

        loop {
            match self.handle_streaming().await {
                Ok(()) => return Ok(()),
                Err(e) if e.is_cancelled() => return Err(e),
                Err(e) if e.is_context_overflow() && !context_recovery_attempted => {
                    context_recovery_attempted = true;
                    tracing::warn!(
                        "streaming input exceeded the provider context window; forcing compaction"
                    );
                    match self
                        .force_full_compact(crate::hook::CompactTrigger::Auto)
                        .await
                    {
                        Ok(_) => {
                            tracing::info!(
                                "context overflow recovery compaction completed; retrying"
                            );
                        }
                        Err(CompactError::Cancelled) => {
                            return Err(AgentError::Cancelled("compaction".into()));
                        }
                        Err(CompactError::Failed(e)) => {
                            return self
                                .fail_agent(
                                    "Context overflow recovery compaction failed",
                                    AgentError::Other(e),
                                )
                                .await;
                        }
                    }
                }
                Err(e) if e.is_context_overflow() => {
                    return self
                        .fail_agent("Context overflow persisted after compaction", e)
                        .await;
                }
                Err(e) if attempt >= max_retries => {
                    return self
                        .fail_agent("Streaming failed after max retries", e)
                        .await;
                }
                // 不可重试的错误先于预算臂判定：预算耗尽后才到达的
                // 4xx 应报「不可重试」，不该冒名「预算耗尽」。
                Err(e) if !should_retry_streaming_error(attempt, e.is_retryable()) => {
                    return self
                        .fail_agent("Streaming failed with non-retryable error", e)
                        .await;
                }
                Err(e) if retry_started.elapsed() >= retry_budget => {
                    return self
                        .fail_agent(
                            &format!(
                                "Streaming failed: retry budget exhausted ({}s wall clock)",
                                retry_budget.as_secs()
                            ),
                            e,
                        )
                        .await;
                }
                Err(e) => {
                    attempt += 1;
                    // Clamp the backoff to the remaining budget: an
                    // uncapped `Retry-After` (up to 30 min) could otherwise
                    // overshoot the budget almost twofold before the next
                    // attempt gets a chance to fail.
                    let delay = retry_delay(attempt, e.retry_after())
                        .min(retry_budget.saturating_sub(retry_started.elapsed()));
                    tracing::warn!(
                        "Streaming failed (attempt {}/{}), retrying in {:?}: {}",
                        attempt,
                        max_retries,
                        delay,
                        e
                    );
                    // Error first, Retrying second: the status card keeps a
                    // single phase slot, and the Retrying phase (attempt
                    // count + delay + reason) is strictly more informative
                    // than the bare error line it would otherwise be
                    // overwritten by.
                    self.emit_error(crate::event::ErrorPhase::Streaming, &e.to_string(), true);
                    self.emit_retrying(attempt, max_retries, &e.to_string(), delay);
                    wait_for_retry(&self.cancel_token, delay).await?;
                }
            }
        }
    }
}

fn should_retry_streaming_error(attempt: u32, retryable: bool) -> bool {
    retryable || attempt == 0
}

/// Default streaming retry budget per turn (`YOMI_STREAM_MAX_RETRIES` overrides).
const DEFAULT_STREAM_MAX_RETRIES: u32 = 20;
/// Default wall-clock budget for the whole retry loop per turn
/// (`YOMI_STREAM_RETRY_BUDGET_SECS` overrides). 30 minutes: long enough to
/// ride out transient blips and short rate-limit windows, short enough that
/// an hours-long upstream outage fails the turn with a visible error
/// instead of spinning silently.
const DEFAULT_STREAM_RETRY_BUDGET_SECS: u64 = 30 * 60;
/// Consecutive key-cap aborts (degenerate tool arguments) before the turn
/// fails with `AgentError::DegenerateOutput` instead of retrying.
const KEY_CAP_STREAK_LIMIT: usize = 3;
/// Exponential backoff for retries without a server hint: 1s × 2^(n-1), capped.
const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
const RETRY_MAX_DELAY: Duration = Duration::from_mins(5);
/// Cap for server-provided `Retry-After` hints — window-based rate limits
/// (per-minute/hour quotas) legitimately ask for long waits.
const RETRY_AFTER_CAP: Duration = Duration::from_mins(30);
/// Floor for server-provided hints — `Retry-After: 0` must not spin a hot
/// retry loop.
const RETRY_AFTER_FLOOR: Duration = Duration::from_secs(1);

/// Delay before the next streaming retry (claude-code `withRetry.ts`
/// shape): a server `Retry-After` hint wins (clamped to [1s, 30min]);
/// otherwise exponential backoff. Both carry +0–25% jitter to avoid a
/// retry herd.
fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    use rand::RngExt;

    let base = if let Some(hint) = retry_after {
        hint.clamp(RETRY_AFTER_FLOOR, RETRY_AFTER_CAP)
    } else {
        let shift = attempt.saturating_sub(1).min(20);
        RETRY_BASE_DELAY
            .saturating_mul(1u32 << shift)
            .min(RETRY_MAX_DELAY)
    };
    let jitter_ms = rand::rng().random_range(0..=base.as_millis() as u64 / 4);
    (base + Duration::from_millis(jitter_ms)).min(RETRY_AFTER_CAP)
}

fn is_stream_completion_consistent(
    finish_reason: Option<FinishReason>,
    has_tool_calls: bool,
) -> bool {
    match finish_reason {
        Some(FinishReason::ToolCalls) => has_tool_calls,
        // `length`/MaxTokens can interrupt the model mid-tool-call; it is a
        // truncation signal, not an inconsistent protocol completion.
        Some(FinishReason::MaxTokens) => true,
        Some(
            FinishReason::Stop
            | FinishReason::PauseTurn
            | FinishReason::Refusal
            | FinishReason::Repeat,
        ) => !has_tool_calls,
        None | Some(FinishReason::ContentFilter | FinishReason::Unknown) => false,
    }
}

fn should_auto_continue(used: &mut bool, finish_reason: Option<FinishReason>) -> bool {
    if *used || finish_reason != Some(FinishReason::MaxTokens) {
        return false;
    }
    *used = true;
    true
}

async fn wait_for_retry(cancel_token: &CancelToken, delay: Duration) -> Result<(), AgentError> {
    tokio::select! {
        biased;
        () = cancel_token.cancelled() => {
            Err(AgentError::Cancelled("streaming retry".into()))
        }
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

#[cfg(test)]
#[path = "agent_test.rs"]
mod tests;
