//! Tool execution logic for `Agent`.
//!
//! Extracted from `agent.rs` so that the main loop stays readable.
//!
//! # Flow
//!
//! ```text
//! handle_execute_tool()
//!   └─ collect_pending_tool_calls()   — skip already-completed calls (resume)
//!   └─ execute_tools()
//!        ├─ emit ToolEvent::Start     — for every pending call
//!        ├─ pre_tool_use hooks        — filesystem gate, first veto
//!        ├─ permission check          — split into approved / denied
//!        ├─ emit + save denied        — immediately persisted
//!        └─ dispatch by purity:
//!             ├─ all calls resolve to Level::Safe (read-only)
//!             │    → JoinSet (parallel exec), results buffered and
//!             │      emitted + persisted in CALL order
//!             └─ any side-effecting call (Caution/Dangerous)
//!                  → strictly sequential in call order
//!             on cancel: abort what is running, persist what finished,
//!             then persist a synthesized cancelled result for every
//!             call that never did — the assistant→tool chain stays
//!             complete, so `sanitize` keeps the batch in context
//!   └─ finish_tool_batch()           — loop guard (warn / break), then back
//!                                      to Streaming for the next model round
//! ```
//!
//! # Scheduling semantics
//!
//! Kernel-defined, not model-convention: an executed batch's results are
//! persisted in the order the calls were issued ("先出先执行" holds on the
//! result side; hook/permission-denied results still land first, as
//! before), and a batch containing any side-effecting call executes
//! strictly in issue order — `write A` followed by `edit A` in one
//! message can no longer race. Batches of pure queries keep full
//! concurrency (wall time max instead of sum). Purity reuses the
//! permission resolver's chokepoint (`Level::Safe`), minus tools that
//! declare kernel-state side effects (`Tool::side_effects`, e.g.
//! todo/reminder).

use crate::event::{Event, StopReason, ToolEvent};
use crate::tools::executor::{
    build_tool_result, execute_single_tool, log_tool_result, ToolExecutionResult,
};
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{Message, MessageId, Role, ToolCall};
use futures::FutureExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::task::JoinSet;
use tracing::Instrument;

use super::super::AgentError;
use super::Agent;
use crate::agent::AgentState;

/// Grace for an in-flight sequential call to finish wrapping its result
/// after cancel fires (the tool holds the same cancel token and usually
/// winds down immediately) — side effects may already have happened, so
/// the transcript should prefer the real result over a placeholder.
const SERIAL_CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

impl Agent {
    /// Entry point called from the main loop when in `ExecutingTool` state.
    ///
    /// Skips tool calls whose results are already present in the message buffer
    /// (recovery after a mid-batch process kill), then delegates to
    /// `execute_tools` for the remaining pending calls.
    pub(super) async fn handle_execute_tool(&mut self) -> Result<(), AgentError> {
        if self.cancel_token.is_cancelled() {
            return Err(AgentError::Cancelled("tool execution".into()));
        }

        let Some((_, pending)) = self.pending_tool_calls() else {
            // No resumable tool batch found — nothing to do.
            self.context.transition_to(AgentState::Streaming);
            return Ok(());
        };

        if pending.is_empty() {
            // All results already persisted (pure recovery path).
            self.finish_tool_batch();
            return Ok(());
        }

        self.execute_tools(pending).await?;
        self.finish_tool_batch();
        Ok(())
    }

    /// 工具批收尾：先过循环哨兵——熔断（L2）记 `StopReason::ToolLoop`
    /// 走 `WindingDown` 统一收尾（与 `max_iterations` 同路径，绝不
    /// auto-continue）；警告（L1）注入 user 提醒后照常开下一轮模型
    /// 调用，给模型一次自纠机会。
    fn finish_tool_batch(&mut self) {
        use crate::agent::loop_detect::{detect, LoopSignal};
        match detect(self.message_buffer.messages(), self.tool_loop_guard) {
            LoopSignal::Break { tool, streak } => {
                tracing::warn!(
                    tool = %tool,
                    streak,
                    "tool call loop detected, ending turn"
                );
                self.note_stopped(StopReason::ToolLoop {
                    tool,
                    count: streak,
                });
                self.context.transition_to(AgentState::WindingDown);
            }
            LoopSignal::Warn { tool, streak } => {
                tracing::warn!(
                    tool = %tool,
                    streak,
                    "repeated identical tool call, injecting loop warning"
                );
                // turn-internal 标记：哨兵扫描对这条警告保持透明
                //（否则警告本身成了 turn 边界，L1→L2 梯子断裂），
                // transcript 与 UI 也可辨识。
                let note = Message::user_turn_internal(format!(
                    "[loop guard] `{tool}` has been called {streak} times in a row with \
                     identical arguments and identical results — another identical retry \
                     cannot produce new information. Stop retrying: diagnose why the \
                     result does not advance the task, change your approach, or report \
                     the blockage to the user."
                ));
                self.push_user_message(note);
                self.context.transition_to(AgentState::Streaming);
            }
            LoopSignal::None => {
                self.context.transition_to(AgentState::Streaming);
            }
        }
    }

    // ── helpers ──────────────────────────────────────────────────────────────

    /// Find the pending tool calls that still need to be executed.
    ///
    /// Looks for the last Assistant message that carries `tool_calls`, then
    /// verifies the messages that follow it contain no User message (which
    /// would mean we are already in a new turn and should not resume here).
    ///
    /// Returns `None` when there is nothing to execute:
    /// - no Assistant message with `tool_calls` found, or
    /// - a User message appears after that Assistant (already moved on).
    ///
    /// Otherwise returns `(all_calls, pending_calls)` where `pending_calls`
    /// is `all_calls` minus those that already have a matching Tool result.
    pub(super) fn pending_tool_calls(&self) -> Option<(Vec<ToolCall>, Vec<ToolCall>)> {
        let messages = self.message_buffer.messages();

        // Find the last Assistant message that has tool_calls.
        let (assistant_idx, all_calls) = messages.iter().enumerate().rev().find_map(|(i, m)| {
            m.tool_calls
                .as_ref()
                .filter(|tc| !tc.is_empty())
                .map(|tc| (i, tc.clone()))
        })?;

        // If any User message appears after that Assistant, we are in a new
        // turn — do not resume the old tool batch.
        let has_user_after = messages[assistant_idx + 1..]
            .iter()
            .any(|m| m.role == Role::User);
        if has_user_after {
            return None;
        }

        // Collect tool_call_ids that already have a result.
        let already_done: HashSet<&str> = messages[assistant_idx + 1..]
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();

        let pending: Vec<ToolCall> = all_calls
            .iter()
            .filter(|c| !already_done.contains(c.id.as_str()))
            .cloned()
            .collect();

        Some((all_calls, pending))
    }

    /// Execute `pending_calls` after permission checks (dispatch by
    /// purity: concurrent when all read-only, sequential otherwise).
    async fn execute_tools(&mut self, pending_calls: Vec<ToolCall>) -> Result<(), AgentError> {
        // Pre-assign MessageIds so Start/End events share one stable ID.
        let message_ids = assign_message_ids(&pending_calls);

        self.emit_start_events(&pending_calls, &message_ids);

        // Filesystem hooks (pre_tool_use) run before the permission prompt:
        // a hook-denied call must not bother the user with an approval
        // request. Hook denials share the denied-result channel (tool error
        // fed back to the agent), no new event type.
        let hook = crate::hook::run_pre_tool_use(
            &self.data_dir,
            self.session_id.as_str(),
            &self.working_dir,
            &pending_calls,
            &self.create_runtime_token(),
        )
        .await;
        let hook_denied: Vec<_> = hook
            .denied
            .into_iter()
            .map(|(call, reason)| {
                self.build_denied_result(&call.id, &call.name, reason, &message_ids)
            })
            .collect();

        // Permission check → approved / denied split.
        let (approved, mut denied) = self.check_permissions(&hook.approved, &message_ids).await;
        denied.extend(hook_denied);
        // 呈现序归并为 call 序（hook 否决在前、权限拒绝在后是闸次序，
        // 不是 call 次序；provider 按 tool_call_id 匹配，纯 UI/transcript 序）。
        let order: std::collections::HashMap<&str, usize> = pending_calls
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.as_str(), i))
            .collect();
        denied.sort_by_key(|r| {
            order
                .get(r.tool_call_id.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });

        // Persist denied results immediately.
        self.emit_and_save_results(denied);

        // Dispatch approved calls (concurrent or sequential by purity).
        self.run_parallel(approved, &message_ids).await
    }

    /// Emit `ToolEvent::Start` for every pending call.
    fn emit_start_events(&self, calls: &[ToolCall], message_ids: &BTreeMap<String, MessageId>) {
        for call in calls {
            let message_id = message_ids[&call.id].clone();
            let args_str = serde_json::to_string(&call.arguments).ok();
            self.emit(Event::Tool(ToolEvent::Start {
                message_id,
                tool_id: call.id.clone(),
                tool_name: call.name.clone(),
                arguments: args_str,
            }));
        }
    }

    /// Build a cancelled tool result for a call aborted mid-batch (user
    /// interrupt or shutdown). Thin wrapper over the shared
    /// `executor::build_cancelled_result`, binding the pre-assigned
    /// `MessageId` (shared with the `Start` event) and this agent's
    /// output cap.
    fn build_cancelled_result(
        &self,
        call_id: &str,
        tool_name: &str,
        message_ids: &BTreeMap<String, MessageId>,
    ) -> ToolExecutionResult {
        let message_id = message_ids[call_id].clone();
        let (event, message) = crate::tools::executor::build_cancelled_result(
            call_id,
            tool_name,
            message_id.clone(),
            self.max_tool_output_length,
        );
        ToolExecutionResult {
            tool_call_id: call_id.to_string(),
            message_id,
            event,
            message,
        }
    }

    /// Run the permission checker; returns `(approved, denied_results)`.
    async fn check_permissions(
        &self,
        calls: &[ToolCall],
        message_ids: &BTreeMap<String, MessageId>,
    ) -> (Vec<ToolCall>, Vec<ToolExecutionResult>) {
        let perm = crate::permission::check_tool_permissions(
            calls,
            self.permission_checker.as_deref(),
            &self.create_runtime_token(),
            &self.tool_registry,
        )
        .await;

        let denied = perm
            .denied
            .into_iter()
            .map(|(call_id, error_msg)| {
                let tool_name = calls
                    .iter()
                    .find(|c| c.id == call_id)
                    .map(|c| c.name.clone())
                    .unwrap_or_default();
                self.build_denied_result(&call_id, &tool_name, error_msg, message_ids)
            })
            .collect();

        (perm.approved, denied)
    }

    /// Build a denied tool result (permission- or hook-denied): an error
    /// `ToolOutput` wrapped into the `End` event + persisted message pair.
    fn build_denied_result(
        &self,
        call_id: &str,
        tool_name: &str,
        error_msg: String,
        message_ids: &BTreeMap<String, MessageId>,
    ) -> ToolExecutionResult {
        let message_id = message_ids[call_id].clone();
        let output = crate::types::ToolOutput::error(error_msg);
        let (event, message) = build_tool_result(
            call_id,
            tool_name,
            &output,
            0,
            message_id.clone(),
            self.max_tool_output_length,
        );
        ToolExecutionResult {
            tool_call_id: call_id.to_string(),
            message_id,
            event,
            message,
        }
    }

    /// Emit + persist a batch of results immediately.
    fn emit_and_save_results(&mut self, results: Vec<ToolExecutionResult>) {
        for result in results {
            log_tool_result(&result);
            self.emit(Event::Tool(result.event));
            self.push_message(result.message);
        }
    }

    /// Dispatch an approved batch by purity: an all-read-only batch runs
    /// concurrently; a batch containing any side-effecting call runs
    /// strictly in issue order. Either way results land in call order.
    async fn run_parallel(
        &mut self,
        approved: Vec<ToolCall>,
        message_ids: &BTreeMap<String, MessageId>,
    ) -> Result<(), AgentError> {
        if approved.is_empty() {
            return Ok(());
        }
        if approved.iter().all(|c| self.is_pure_call(c)) {
            self.run_pure_concurrent(approved, message_ids).await
        } else {
            self.run_serial(approved, message_ids).await
        }
    }

    /// Purity reuses the permission resolver's single chokepoint
    /// (`Level::Safe` = read-only per the builtin table / declared level /
    /// shell command text), minus tools that declare kernel-state side
    /// effects (todo/reminder): those auto-approve as Safe but mutate
    /// session state, so a batch of them must keep issue-order execution.
    fn is_pure_call(&self, call: &ToolCall) -> bool {
        let tool = self.tool_registry.get(&call.name);
        let declared = tool.as_ref().and_then(|tool| tool.level());
        crate::permission::resolve_level(declared, &call.name, &call.arguments)
            == crate::permission::Level::Safe
            && !tool.is_some_and(|tool| tool.side_effects())
    }

    /// Run an all-read-only batch in a `JoinSet`. Results are buffered as
    /// they complete and emitted + persisted in CALL order once the batch
    /// settles — the transcript order is deterministic and matches the
    /// order the model issued the calls.
    async fn run_pure_concurrent(
        &mut self,
        approved: Vec<ToolCall>,
        message_ids: &BTreeMap<String, MessageId>,
    ) -> Result<(), AgentError> {
        let cancel_token = self.create_runtime_token();
        let mut join_set = self.spawn_tool_tasks(&approved, message_ids, &cancel_token);
        let mut results: HashMap<String, ToolExecutionResult> = HashMap::new();

        loop {
            tokio::select! {
                biased;
                () = self.cancel_token.cancelled() => {
                    join_set.abort_all();
                    // Drain completed tasks before bailing so we don't lose
                    // results that finished before the abort propagated.
                    while let Some(outcome) = join_set.join_next().await {
                        if let Some(result) = Self::unwrap_join_outcome(outcome) {
                            results.insert(result.tool_call_id.clone(), result);
                        }
                    }
                    // Real results interleave with synthesized cancelled
                    // placeholders in call order — see
                    // `persist_batch_in_order` for the chain-completeness
                    // contract. On the daemon-shutdown path these
                    // bus-published messages may be lost with the conductor —
                    // the direct-written interruption marker remains the
                    // guaranteed record.
                    self.persist_batch_in_order(&approved, &mut results, Some(message_ids));
                    return Err(AgentError::Cancelled("tool execution".into()));
                }
                outcome = join_set.join_next() => {
                    match outcome {
                        None => break,   // JoinSet exhausted
                        Some(r) => {
                            let Some(result) = Self::unwrap_join_outcome(r) else { continue; };
                            results.insert(result.tool_call_id.clone(), result);
                        }
                    }
                }
            }
        }

        self.persist_batch_in_order(&approved, &mut results, None);
        Ok(())
    }

    /// Run a batch containing side-effecting calls strictly in issue order:
    /// `write A` followed by `edit A` in one message can no longer race.
    /// Each result is emitted + persisted as soon as its call finishes —
    /// sequential execution IS call order, so no buffering is needed.
    async fn run_serial(
        &mut self,
        approved: Vec<ToolCall>,
        message_ids: &BTreeMap<String, MessageId>,
    ) -> Result<(), AgentError> {
        let cancel_token = self.create_runtime_token();

        let mut index = 0;
        while index < approved.len() {
            let params = self.params_for(&approved[index], message_ids, &cancel_token);
            let mut in_flight = std::pin::pin!(execute_call_guarded(params));
            let result = tokio::select! {
                biased;
                () = self.cancel_token.cancelled() => {
                    // 副作用可能已发生：给在途调用一段宽限把真实结果收尾
                    //（工具持有同一个 cancel token，通常会立刻自行了断），
                    // 宽限耗尽才按未完成处理——transcript 尽量记真实结果。
                    tokio::time::timeout(SERIAL_CANCEL_GRACE, &mut in_flight)
                        .await
                        .ok()
                }
                result = &mut in_flight => Some(result),
            };
            let Some(result) = result else {
                // Current + remaining calls never produced a result —
                // cancelled placeholders in call order (see
                // `persist_batch_in_order`).
                self.persist_batch_in_order(
                    &approved[index..],
                    &mut HashMap::new(),
                    Some(message_ids),
                );
                return Err(AgentError::Cancelled("tool execution".into()));
            };
            self.emit_and_save_results(vec![result]);
            index += 1;
        }
        Ok(())
    }

    /// Assemble the execution params for one call (shared by the
    /// concurrent and sequential dispatch paths).
    fn params_for(
        &self,
        call: &ToolCall,
        message_ids: &BTreeMap<String, MessageId>,
        cancel_token: &tokio_util::sync::CancellationToken,
    ) -> RunSingleToolParams {
        let tool_opt = self.tool_registry.get(&call.name);
        if tool_opt.is_none() {
            tracing::error!(
                "Tool '{}' not found in registry. Available: {:?}",
                call.name,
                self.tool_registry.list()
            );
        }
        RunSingleToolParams {
            tool_opt,
            call_id: call.id.clone(),
            call_name: call.name.clone(),
            arguments: call.arguments.clone(),
            message_id: message_ids[&call.id].clone(),
            cancel_token: cancel_token.clone(),
            working_dir: self.working_dir.clone(),
            session_id: self.session_id.0.to_string(),
            turn: self.current_turn.clone(),
            max_tool_output_length: self.max_tool_output_length,
        }
    }

    /// Emit + persist buffered results in call order. With `cancelled_for`
    /// (cancel path), calls without a real result get a synthesized
    /// cancelled result, interleaved with the real ones in call order:
    /// the assistant→tool chain stays complete, so `sanitize` keeps the
    /// batch in the provider-facing context and the model sees what it
    /// attempted and where it was interrupted. Without `cancelled_for` a
    /// missing result is a bug and is logged (the batch then has a
    /// dangling call — `sanitize` strips it).
    fn persist_batch_in_order(
        &mut self,
        approved: &[ToolCall],
        results: &mut HashMap<String, ToolExecutionResult>,
        cancelled_for: Option<&BTreeMap<String, MessageId>>,
    ) {
        for call in approved {
            let result = match results.remove(&call.id) {
                Some(result) => result,
                None => match cancelled_for {
                    Some(message_ids) => {
                        self.build_cancelled_result(&call.id, &call.name, message_ids)
                    }
                    None => {
                        tracing::error!("tool call {} produced no result", call.id);
                        continue;
                    }
                },
            };
            log_tool_result(&result);
            self.emit(Event::Tool(result.event));
            self.push_message(result.message);
        }
    }

    /// Spawn one task per approved call.
    fn spawn_tool_tasks(
        &self,
        calls: &[ToolCall],
        message_ids: &BTreeMap<String, MessageId>,
        cancel_token: &tokio_util::sync::CancellationToken,
    ) -> JoinSet<ToolExecutionResult> {
        let mut join_set = JoinSet::new();
        for call in calls {
            let params = self.params_for(call, message_ids, cancel_token);
            join_set.spawn(
                async move { execute_call_guarded(params).await }
                    .instrument(tracing::Span::current()),
            );
        }
        join_set
    }

    /// Unwrap a `JoinSet` outcome. Returns `None` only for cancelled tasks
    /// (panics are caught inside the task itself and turned into error results).
    fn unwrap_join_outcome(
        outcome: Result<ToolExecutionResult, tokio::task::JoinError>,
    ) -> Option<ToolExecutionResult> {
        match outcome {
            Ok(r) => Some(r),
            Err(e) if e.is_cancelled() => None,
            Err(e) => {
                // Should not happen since panics are caught inside the task,
                // but handle defensively.
                tracing::error!("Unexpected JoinError (not a panic or cancel): {e}");
                None
            }
        }
    }
}

// ── free functions ────────────────────────────────────────────────────────────

/// Assign a fresh `MessageId` to every tool call so that `Start` and `End`
/// events for the same call share one stable identifier.
fn assign_message_ids(calls: &[ToolCall]) -> BTreeMap<String, MessageId> {
    calls
        .iter()
        .map(|c| (c.id.clone(), MessageId::new()))
        .collect()
}

/// All parameters needed to execute one tool, bundled so the closure that
/// moves into `JoinSet::spawn` doesn't capture many individual values.
struct RunSingleToolParams {
    tool_opt: Option<Arc<dyn Tool>>,
    call_id: String,
    call_name: String,
    arguments: serde_json::Value,
    message_id: MessageId,
    cancel_token: tokio_util::sync::CancellationToken,
    working_dir: std::path::PathBuf,
    session_id: String,
    turn: Option<Arc<crate::agent::Turn>>,
    max_tool_output_length: usize,
}

/// Execute one tool call with panic containment: a panicking tool becomes
/// an error result instead of crashing the agent. Shared by the concurrent
/// (`JoinSet`) and sequential dispatch paths.
///
/// SAFETY: `run_single_tool` only touches stack-local data and the
/// `ToolExecCtx` (which is owned for the call). All `Tool` implementations
/// are expected to be panic-safe (no shared mutable state without poisoning
/// protection).
async fn execute_call_guarded(p: RunSingleToolParams) -> ToolExecutionResult {
    let call_id = p.call_id.clone();
    let call_name = p.call_name.clone();
    let message_id = p.message_id.clone();
    let max_len = p.max_tool_output_length;
    let result = std::panic::AssertUnwindSafe(run_single_tool(p))
        .catch_unwind()
        .await;

    match result {
        Ok(r) => r,
        Err(e) => {
            let msg = panic_message(&e);
            tracing::error!("Tool '{}' panicked: {}", call_name, msg);
            let output = crate::types::ToolOutput::error(format!("Tool panicked: {msg}"));
            let (event, message) = build_tool_result(
                &call_id,
                &call_name,
                &output,
                0,
                message_id.clone(),
                max_len,
            );
            ToolExecutionResult {
                tool_call_id: call_id,
                message_id,
                message,
                event,
            }
        }
    }
}

/// Execute one tool and wrap the output in a `ToolExecutionResult`.
async fn run_single_tool(p: RunSingleToolParams) -> ToolExecutionResult {
    let start = std::time::Instant::now();

    let mut ctx = ToolExecCtx::new(&p.call_id, &p.working_dir, p.session_id)
        .with_cancel_token(Some(p.cancel_token));
    ctx.message_id = p.message_id.clone();
    ctx.turn = p.turn;
    ctx.max_tool_output_length = p.max_tool_output_length;

    let output = match p.tool_opt {
        Some(tool) => execute_single_tool(tool, p.arguments, ctx).await,
        None => crate::types::ToolOutput::error(format!("Unknown tool: {}", p.call_name)),
    };

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let (event, mut message) = build_tool_result(
        &p.call_id,
        &p.call_name,
        &output,
        elapsed_ms,
        p.message_id.clone(),
        p.max_tool_output_length,
    );
    // Recompress over-cap inline images (any tool, not just Read) so the
    // persisted context stays within provider image limits; runs on the
    // blocking pool. Once per tool result, before persistence.
    crate::utils::image::normalize_image_blocks(&mut message.content).await;

    ToolExecutionResult {
        tool_call_id: p.call_id,
        message_id: p.message_id,
        message,
        event,
    }
}

#[cfg(test)]
#[path = "tool_exec_test.rs"]
mod tests;

/// Extract a human-readable string from a panic payload.
fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return s.to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "unknown panic".to_string()
}
