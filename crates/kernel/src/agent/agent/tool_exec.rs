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
//!        └─ dispatch (see "Scheduling semantics")
//!             ├─ pool tasks spawned for the slow tools
//!             ├─ inline tools run in issue order
//!             ├─ results buffered as they complete
//!             └─ emitted + persisted in CALL order once the batch settles
//!             on cancel: abort all, drain what finished, then persist a
//!             synthesized cancelled result for every call that never did —
//!             the assistant→tool chain stays complete, so `sanitize` keeps
//!             the batch in context
//!   └─ finish_tool_batch()           — loop guard (warn / break), then back
//!                                      to Streaming for the next model round
//! ```
//!
//! # Scheduling semantics
//!
//! Two classes, one ordering contract.
//!
//! Calls to local, millisecond-scale tools ([`INLINE_TOOL_NAMES`]) run
//! inline — one after another, in the order the model issued them. Two
//! edits to the same file, or a `write` followed by a `read` of the same
//! path, then resolve in a fixed order instead of by task scheduling;
//! with a pool they race, and the loser of a same-file pair fails on a
//! stale `old_string`.
//!
//! Everything that can block — shells, subagents, network, MCP/extension
//! tools — is spawned into a concurrent pool capped at
//! [`MAX_CONCURRENT_TOOL_CALLS`] (a safety valve, not a typical
//! constraint). The pool is spawned *before* the inline phase, so a slow
//! call never waits behind the fast ones.
//!
//! Results are buffered and persisted in CALL order either way: the
//! transcript is deterministic regardless of which call finishes first.
//! Hook/permission-denied results still land before the executed ones, as
//! before.
//!
//! The split is about *duration*, not safety — the sibling harnesses
//! classify by per-call safety (Claude Code), per-tool declaration (Codex)
//! or an exclusion list (Gemini CLI), which costs more for no ordering
//! guarantee. Nothing inline waits on a network, a process, or a person;
//! nothing pooled is assumed fast. `edit`/`write` keep their per-path
//! lock: it still guards against concurrent agents on the same file.
//! Cross-tool dependencies remain the model's contract to split into
//! separate turns (see the Tool Usage section of the system prompt).

use crate::event::{Event, StopReason, ToolEvent};
use crate::tools::executor::{
    build_tool_result, execute_single_tool, log_tool_result, ToolExecutionResult,
};
use crate::tools::{
    Tool, ToolExecCtx, CRON_TOOL_NAME, EDIT_TOOL_NAME, READ_TOOL_NAME, REMINDER_TOOL_NAME,
    SKILL_TOOL_NAME, TODO_TOOL_NAME, WRITE_TOOL_NAME,
};
use crate::types::{Message, MessageId, Role, ToolCall};
use futures::FutureExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::task::JoinSet;
use tracing::Instrument;

use super::super::AgentError;
use super::Agent;
use crate::agent::AgentState;

/// Upper bound on tool calls running at the same time within one batch —
/// a safety valve for pathological batches (a 20-call response must not
/// spawn 20 processes); normal batches are 3-5 calls and never queue.
const MAX_CONCURRENT_TOOL_CALLS: usize = 10;

/// Tools that touch only local files or in-memory session state and finish
/// in milliseconds. They run inline, in issue order — see the module
/// docs. Everything else goes to the concurrent pool.
const INLINE_TOOL_NAMES: &[&str] = &[
    READ_TOOL_NAME,
    EDIT_TOOL_NAME,
    WRITE_TOOL_NAME,
    TODO_TOOL_NAME,
    REMINDER_TOOL_NAME,
    SKILL_TOOL_NAME,
];

/// Whether a call runs inline (in issue order) instead of in the pool.
///
/// `cron` is the one tool whose cost depends on its arguments: `trigger`
/// runs the job's action in-process and a shell job may take up to
/// `cron::worker::EXECUTION_TIMEOUT_SECS` (five minutes), so only its CRUD
/// actions are inline.
fn runs_inline(call: &ToolCall) -> bool {
    if call.name == CRON_TOOL_NAME {
        return call.arguments["action"].as_str() != Some("trigger");
    }
    INLINE_TOOL_NAMES.contains(&call.name.as_str())
}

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

    /// Execute `pending_calls` after the pre-tool-use hooks and the
    /// permission check, then dispatch the approved ones (see the module
    /// docs for scheduling).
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

        // Dispatch every approved call (results land in call order).
        if approved.is_empty() {
            return Ok(());
        }
        self.run_batch(approved, &message_ids).await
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

    /// Dispatch the batch and persist its results in call order.
    ///
    /// The pool starts first (its calls are the long poles), then the
    /// inline calls run sequentially in issue order, then the pool is
    /// drained. Results are buffered whichever phase produced them and
    /// emitted + persisted once the batch settles.
    async fn run_batch(
        &mut self,
        approved: Vec<ToolCall>,
        message_ids: &BTreeMap<String, MessageId>,
    ) -> Result<(), AgentError> {
        let cancel_token = self.create_runtime_token();
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
        let mut join_set = self.spawn_pool_tasks(&approved, message_ids, &cancel_token, permits);
        let mut results: HashMap<String, ToolExecutionResult> = HashMap::new();

        // Inline phase: no `spawn`, ordering is the whole point. A cancel
        // is only observable between calls — these tools are milliseconds
        // of `tokio::fs`, not pre-emptible work — but the pool is already
        // running, so a cancel here still owes every unexecuted call a
        // placeholder.
        for call in approved.iter().filter(|c| runs_inline(c)) {
            if self.cancel_token.is_cancelled() {
                return Err(self
                    .cancel_batch(&approved, &mut results, message_ids, &mut join_set)
                    .await);
            }
            let params = self.params_for(call, message_ids, &cancel_token);
            let result = execute_call_guarded(params).await;
            results.insert(result.tool_call_id.clone(), result);
        }

        // Pool phase: collect the rest.
        loop {
            tokio::select! {
                biased;
                () = self.cancel_token.cancelled() => {
                    return Err(self
                        .cancel_batch(&approved, &mut results, message_ids, &mut join_set)
                        .await);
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

    /// Cancel path, shared by both phases: abort the pool, drain whatever
    /// finished before the abort propagated, then persist real results and
    /// synthesized cancelled placeholders interleaved in call order (the
    /// assistant→tool chain stays complete — see `persist_batch_in_order`).
    async fn cancel_batch(
        &mut self,
        approved: &[ToolCall],
        results: &mut HashMap<String, ToolExecutionResult>,
        message_ids: &BTreeMap<String, MessageId>,
        join_set: &mut JoinSet<ToolExecutionResult>,
    ) -> AgentError {
        join_set.abort_all();
        while let Some(outcome) = join_set.join_next().await {
            if let Some(result) = Self::unwrap_join_outcome(outcome) {
                results.insert(result.tool_call_id.clone(), result);
            }
        }
        // On the daemon-shutdown path these bus-published messages may be
        // lost with the conductor — the direct-written interruption marker
        // remains the guaranteed record.
        self.persist_batch_in_order(approved, results, Some(message_ids));
        AgentError::Cancelled("tool execution".into())
    }

    /// Assemble the execution params for one call.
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

    /// Spawn one pool task per approved call that is not inline.
    fn spawn_pool_tasks(
        &self,
        calls: &[ToolCall],
        message_ids: &BTreeMap<String, MessageId>,
        cancel_token: &tokio_util::sync::CancellationToken,
        permits: Arc<tokio::sync::Semaphore>,
    ) -> JoinSet<ToolExecutionResult> {
        let mut join_set = JoinSet::new();
        for call in calls.iter().filter(|c| !runs_inline(c)) {
            let params = self.params_for(call, message_ids, cancel_token);
            let permits = Arc::clone(&permits);
            join_set.spawn(
                async move {
                    // 并发阀门：超过上限的调用排队等待，取消时随 aborted
                    // task 一起退出（许可由任务持有，drop 即归还）。
                    let _permit = permits
                        .acquire_owned()
                        .await
                        .expect("tool concurrency semaphore is never closed");
                    execute_call_guarded(params).await
                }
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
