use crate::agent::{AgentShared, SubAgentMode};
use crate::comms::InputBus;
use crate::event::{AgentEvent, AgentStatus, Event, StopReason};
use crate::tools::{format_agent_message, Tool, ToolExecCtx};
use crate::types::{ContentBlock, EventId, KernelError, Result, SessionId, ToolOutput};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

pub const SUBAGENT_TOOL_NAME: &str = "agent";

/// sync/async 取消返回的统一提示：取消 ≠ 失败（e2e 实证：不点明是用户
/// 打断时 parent 会虚构任务级原因并当真汇报），会话与上下文保留，
/// parent 可用 `post_message` 以同一 agent id 唤醒续做（2026-09-13）。
const RESUME_HINT: &str = "cancelled by the user — session preserved; \
    use `post_message` with this agent's ID to resume or redirect it";

/// Tool for spawning sub-agents to handle specific tasks
#[derive(Clone)]
pub struct SubagentTool {
    shared: Arc<AgentShared>,
    /// `InputBus` for forwarding async sub-agent results
    input_bus: Arc<InputBus>,
    /// Parent session ID for task store sharing
    parent_session_id: SessionId,
}

/// Parameters for executing a sub-agent via `run_subagent`.
struct RunSubagentParams {
    session_id: SessionId,
    prompt: String,
}

/// Prefix `text` with the subagent session id so callers can correlate results.
fn agent_prefix(sid: &SessionId, text: impl std::fmt::Display) -> String {
    format_agent_message(sid, text)
}

fn subagent_prompt(prompt: String, mode: SubAgentMode, parent_session_id: &SessionId) -> String {
    if mode == SubAgentMode::Sync {
        return prompt;
    }

    format!(
        "You are running asynchronously. Your parent agent ID is `{parent_session_id}`. Use the `post_message` tool with this ID to coordinate with the parent agent, ask for help, or report important progress.\n\n{prompt}"
    )
}

impl SubagentTool {
    pub fn new(
        shared: Arc<AgentShared>,
        input_bus: Arc<InputBus>,
        parent_session_id: SessionId,
    ) -> Self {
        Self {
            shared,
            input_bus,
            parent_session_id,
        }
    }

    /// Run a sub-agent and wait for it to finish via the event bus.
    /// No intermediate progress is collected; the final output is read from the message store.
    async fn run_subagent(&self, params: RunSubagentParams) -> (String, SubAgentStatus) {
        let RunSubagentParams { session_id, prompt } = params;

        let session_id_str = session_id.as_str();

        // 声明本次完成的回信所有权（sync/async 都经此）：conductor 的
        // Stopped 分支消费 claim 后跳过转运；未声明的（post-completion
        // follow-up、重启恢复的无主完成）才由 conductor 转运给 parent。
        self.shared.subagent_claims.insert(session_id.clone());

        // Subscribe to the event bus and wait for the subagent to finish.
        let event_bus = self
            .shared
            .event_bus
            .as_ref()
            .expect("event_bus must be configured");
        let mut subscriber = event_bus.subscribe(session_id.clone());

        // Send the task to the subagent session via the input bus.
        // The Conductor will create the agent if it doesn't exist yet.
        if let Err(e) = self.input_bus.publish(
            session_id.clone(),
            crate::agent::AgentInput::Steer(vec![ContentBlock::Text { text: prompt }]),
        ) {
            // 任务未发出，回收刚声明的 claim（避免残留吞掉下一次转运）。
            self.shared.subagent_claims.remove(&session_id);
            tracing::warn!("Failed to publish subagent input: {}", e);
            return (
                format!("Failed to queue the subagent: {e}"),
                SubAgentStatus::Failed(format!("InputBus full: {e}")),
            );
        }

        let mut status = SubAgentStatus::Completed;
        // 从事件流直接捕获最终答案（"流即现实"）：Stopped 后再读
        // store 与 conductor 的异步落盘是同 bus 独立 listener 竞态
        // （sync 首轮返回偶发为空的既有 bug，2026-08-21 e2e 实锤）；
        // MessageAdded 携带消息本体，订阅又在 publish 之前，零竞态。
        // 取最后一条**非空**文本（中间轮空文本不覆盖）——与 conductor
        // 的 orphan 转运（取最后一条 assistant、空则 warn 丢弃）在
        // "文本为空的终答案"病态边缘行为有意分歧：这里要返回内容，
        // 那里要避免转运空壳。
        let mut last_answer = String::new();

        while let Some((sid, envelope)) = subscriber.recv().await {
            if sid.0 != session_id.0 {
                continue;
            }
            let event = envelope.event;

            if let Event::Internal(crate::event::InternalEvent::MessageAdded { message }) = &event {
                if message.role == crate::types::Role::Assistant {
                    let text = message
                        .content
                        .iter()
                        .filter_map(|b| b.as_text())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.is_empty() {
                        last_answer = text;
                    }
                }
            }

            // Forward ask_user and permission events to the parent session so
            // UI layers (TUI/GUI) can display them in the same event stream.
            // Also forward acks so the parent can clean up stale pending requests.
            match &event {
                Event::Agent(AgentEvent::AskUserQuestion {
                    req_id, questions, ..
                }) => {
                    if let Some(ref bus) = self.shared.event_bus {
                        let _ = bus.publish(
                            self.parent_session_id.clone(),
                            crate::event::Envelope {
                                session_id: self.parent_session_id.clone(),
                                event_id: EventId::new(),
                                event: Event::Agent(AgentEvent::AskUserQuestion {
                                    req_id: req_id.clone(),
                                    session_id: session_id.0.to_string(),
                                    questions: questions.clone(),
                                }),
                            },
                        );
                    }
                    continue;
                }
                Event::Agent(AgentEvent::PermissionRequest {
                    req_id,
                    tool_id,
                    tool_name,
                    tool_args,
                    tool_level,
                    reason,
                    ..
                }) => {
                    if let Some(ref bus) = self.shared.event_bus {
                        let _ = bus.publish(
                            self.parent_session_id.clone(),
                            crate::event::Envelope {
                                session_id: self.parent_session_id.clone(),
                                event_id: EventId::new(),
                                event: Event::Agent(AgentEvent::PermissionRequest {
                                    req_id: req_id.clone(),
                                    session_id: session_id.0.to_string(),
                                    tool_id: tool_id.clone(),
                                    tool_name: tool_name.clone(),
                                    tool_args: tool_args.clone(),
                                    tool_level: tool_level.clone(),
                                    reason: reason.clone(),
                                }),
                            },
                        );
                    }
                    continue;
                }
                Event::Agent(AgentEvent::PermissionAck { req_id }) => {
                    if let Some(ref bus) = self.shared.event_bus {
                        let _ = bus.publish(
                            self.parent_session_id.clone(),
                            crate::event::Envelope {
                                session_id: self.parent_session_id.clone(),
                                event_id: EventId::new(),
                                event: Event::Agent(AgentEvent::PermissionAck {
                                    req_id: req_id.clone(),
                                }),
                            },
                        );
                    }
                    continue;
                }
                Event::Agent(AgentEvent::AskUserAck { req_id }) => {
                    if let Some(ref bus) = self.shared.event_bus {
                        let _ = bus.publish(
                            self.parent_session_id.clone(),
                            crate::event::Envelope {
                                session_id: self.parent_session_id.clone(),
                                event_id: EventId::new(),
                                event: Event::Agent(AgentEvent::AskUserAck {
                                    req_id: req_id.clone(),
                                }),
                            },
                        );
                    }
                    continue;
                }
                _ => {}
            }

            if let Event::Agent(AgentEvent::Lifecycle {
                state: AgentStatus::Stopped { reason, .. },
                ..
            }) = event
            {
                match &reason {
                    StopReason::Completed { .. } => {
                        status = SubAgentStatus::Completed;
                        break;
                    }
                    StopReason::Cancelled { .. } | StopReason::Shutdown => {
                        status = SubAgentStatus::Cancelled;
                        break;
                    }
                    StopReason::Failed { error } => {
                        status = SubAgentStatus::Failed(error.clone());
                        break;
                    }
                    StopReason::MaxIterations { .. } => {
                        status = SubAgentStatus::Failed(
                            "The subagent did not finish within the allowed iterations. \
                             Consider: 1) Breaking the work into smaller steps, \
                             or 2) Adjusting the iteration limit if needed."
                                .to_string(),
                        );
                        break;
                    }
                    StopReason::ToolLoop { tool, count } => {
                        status = SubAgentStatus::Failed(format!(
                            "Stopped: `{tool}` was called {count} times in a row with \
                             identical arguments and identical results. Change approach \
                             or give it a narrower goal."
                        ));
                        break;
                    }
                }
            }
        }

        // 优先用事件流捕获的答案；store 读取只做兜底（订阅前的事件
        // 或 MessageAdded 缺失的异常路径）。
        let output_text = if !last_answer.is_empty() {
            last_answer
        } else if let Some(ref store) = self.shared.message_store {
            // 兜底读前显式排空持久化池：已 dispatch 的落盘写必完
            // 成（收敛"答案在飞"窗口；conductor 尚未分发到的事件不
            // 在此保证内——主路径是事件流捕获，store 仅异常兜底）。
            if let Some(ref pool) = self.shared.persist_pool {
                crate::kernel::persist_pool::wait_drained(pool, &session_id, "subagent fallback")
                    .await;
            }
            match store.get(session_id_str).await {
                Ok(msgs) => msgs
                    .iter()
                    .rev()
                    .find(|m| m.role == crate::types::Role::Assistant)
                    .map(|m| {
                        m.content
                            .iter()
                            .filter_map(|b| b.as_text())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default(),
                Err(e) => {
                    tracing::warn!("failed to get subagent final output: {}", e);
                    String::new()
                }
            }
        } else {
            String::new()
        };

        (output_text, status)
    }
}

/// Sub-agent completion status
#[derive(Debug)]
enum SubAgentStatus {
    Completed,
    Failed(String),
    Cancelled,
}

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &'static str {
        SUBAGENT_TOOL_NAME
    }

    fn desc(&self) -> &'static str {
        r#"Launch a new agent to handle complex, multi-step work autonomously.

## When to Use
- Research requiring multiple file reads or searches
- Implementation across multiple files
- Complex analysis that would clutter context
- Work that can be parallelized — call this tool multiple times in one response to launch independent subagents concurrently

## Execution Mode
- Defaults to async (`wait_for_completion: false`): returns an agent ID immediately; result is delivered on completion. Coordinate via `post_message`.
- Pass `wait_for_completion: true` only when you must wait for the result.

## When NOT to Use
- Read a specific file → use read tool
- Search code → use grep tool
- 1-2 quick edits → do them directly

## Prompt Tips
Brief the agent like a smart colleague who just walked in — it has no context.
- Explain what to do and why
- State what you've already ruled out
- Give exact commands for lookups, open-ended questions for investigations
- Request short responses explicitly when needed ("report in under 200 words")

## Templates
- `template`: name of a reusable role; the role file becomes the subagent's system prompt.
- Optional: omit it (or pass an empty string) to spawn a plain subagent with no role.
- Where roles live: builtins (no file needed) — `planner`, `verifier`, `explorer`, `reviewer`; custom — `<name>/ROLE.md` under `~/.yomi/agents/` (global) or `.yomi/agents/` (workspace, wins on name clash).
- Choosing: usually obvious from the name; otherwise glob the directory and read the file — the first line is the role statement.
- Creating: pure markdown, first line = one-line role statement; default to the workspace dir (global only when the user asks).
- One-off roles: skip templates — write the role directly into `prompt`.

## Model
- Optional `model`: configured model key to run this subagent on a different model (e.g. a cheaper/faster model for simple subtasks). Unknown keys fail with the list of available models.
- Omit to inherit the parent session's model (default)."#
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "Short summary (3-5 words) of what the agent will do, e.g., 'Audit dependencies', 'Refactor auth module'"
                },
                "prompt": {
                    "type": "string",
                    "description": "Instructions for the agent. Brief clearly - what to do, why, and expected output."
                },
                "wait_for_completion": {
                    "type": "boolean",
                    "description": "Wait for the subagent to finish before returning (default: false)",
                    "default": false
                },
                "template": {
                    "type": "string",
                    "description": "Optional role template name (builtin: planner/verifier/explorer, or a name under ~/.yomi/agents/ or .yomi/agents/ — convention详见工具描述). Omit or pass an empty string to spawn without a role."
                },
                "model": {
                    "type": "string",
                    "description": "Optional configured model key for this subagent. Omit or pass an empty string to inherit the parent session's model."
                }
            },
            "required": ["description", "prompt"]
        })
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        // Extract and clone all values from args first to avoid lifetime issues
        let description = args["description"]
            .as_str()
            .ok_or_else(|| KernelError::tool("Missing 'description' argument"))?
            .to_string();
        let prompt = args["prompt"]
            .as_str()
            .ok_or_else(|| KernelError::tool("Missing 'prompt' argument"))?
            .to_string();

        let wait = args["wait_for_completion"].as_bool().unwrap_or(false);
        let mode = if wait {
            SubAgentMode::Sync
        } else {
            SubAgentMode::Async
        };

        // `template` 是可选参数：缺省、空串与纯空白一律归一为「无角色」，
        // 走裸 base prompt（不报错），与 schema 里 required 只有两项一致。
        let template_name = args["template"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        tracing::info!("spawning sub-agent");

        // Prevent recursive spawning
        if self.parent_session_id.starts_with(crate::types::SUB_PREFIX) {
            return Ok(ToolOutput::error(
                "Sub-agents cannot spawn other sub-agents. Let the parent agent coordinate the pieces.",
            ));
        }

        let session_id = SessionId::new_subagent();
        let prompt = subagent_prompt(prompt, mode, &self.parent_session_id);

        // Parent metadata: inherited fields + the workspace dir used to
        // resolve workspace-layer templates.
        let parent = match self.shared.session_store.as_ref() {
            Some(store) => match store.get(&self.parent_session_id).await {
                Ok(info @ Some(_)) => info,
                Ok(None) => {
                    tracing::warn!(
                        "parent session {} not found; creating subagent session without \
                         inherited metadata",
                        self.parent_session_id.0
                    );
                    None
                }
                Err(e) => {
                    tracing::warn!("failed to get parent session metadata: {}", e);
                    None
                }
            },
            None => None,
        };

        // Resolve the role template (live from disk). Unknown names are a
        // tool error listing what's available — nothing is spawned.
        let template = match template_name.as_deref() {
            Some(name) => {
                // 与 conductor 的 spawn 语义对齐：working_dir 缺省回落 data_dir/workspace。
                let dir = crate::utils::path::session_workspace_dir(
                    &self.shared.data_dir,
                    parent
                        .as_ref()
                        .and_then(|p| p.working_dir.clone())
                        .map(std::path::PathBuf::from),
                );
                let agents_dir = crate::agent_tmpl::global_dir(&self.shared.data_dir);
                match crate::agent_tmpl::resolve(name, &agents_dir, Some(dir.as_path())).await {
                    Some(t) => Some(t),
                    None => {
                        let available =
                            crate::agent_tmpl::available_summary(&agents_dir, Some(dir.as_path()))
                                .await;
                        return Ok(ToolOutput::error(format!(
                            "unknown template '{name}'. Available: {available}. \
                             The 'template' argument is optional — omit it to spawn a \
                             subagent without a role."
                        )));
                    }
                }
            }
            None => None,
        };

        let requested_model = args["model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(key) = requested_model {
            let models = self.shared.models_map();
            if !models.contains_key(key) {
                let available = models.keys().cloned().collect::<Vec<_>>().join(", ");
                return Ok(ToolOutput::error(format!(
                    "unknown model '{key}'. Available models: {available}. \
                     Omit 'model' to inherit the parent session's model."
                )));
            }
        }

        // Emit metadata event immediately so UI can show jump link before subagent finishes
        if let Some(ref bus) = self.shared.event_bus {
            let mut metadata = std::collections::HashMap::new();
            metadata.insert("subagent_session_id".to_string(), session_id.to_string());
            metadata.insert("subagent_description".to_string(), description.clone());
            metadata.insert(
                "parent_session_id".to_string(),
                self.parent_session_id.to_string(),
            );
            metadata.insert("parent_tool_id".to_string(), ctx.tool_call_id.to_string());
            if let Err(e) = bus.publish(
                self.parent_session_id.clone(),
                crate::event::Envelope {
                    session_id: self.parent_session_id.clone(),
                    event_id: EventId::new(),
                    event: crate::event::Event::Tool(crate::event::ToolEvent::Metadata {
                        message_id: ctx.message_id.clone(),
                        tool_id: ctx.tool_call_id.to_string(),
                        metadata,
                    }),
                },
            ) {
                tracing::warn!("Failed to publish subagent metadata: {}", e);
            }
        }

        // Persist the new subagent session to the database.
        // Store failures are non-fatal: warn and continue so the subagent can still run.
        if let Some(ref store) = self.shared.session_store {
            let runtime_auto_approve_level = match self.shared.permission_state.as_ref() {
                Some(state) => Some(state.get_auto_approve_level().await.to_string()),
                None => None,
            };
            let (project_id, working_dir, persisted_auto_approve_level, parent_model_key) =
                match parent {
                    Some(p) => (
                        p.project_id,
                        p.working_dir,
                        p.auto_approve_level,
                        p.model_key,
                    ),
                    None => (None, None, None, None),
                };
            let auto_approve_level = runtime_auto_approve_level.or(persisted_auto_approve_level);
            // 缺省继承父会话；指定默认模型不钉选。
            let model_key = match requested_model {
                Some(key) if key != self.shared.default_model_name() => Some(key.to_string()),
                Some(_) => None,
                None => parent_model_key,
            };
            // 模板名落库，conductor spawn 时据此应用角色（skills 继承父 session）。
            if let Err(e) = store
                .create(crate::storage::NewSession {
                    project_id,
                    working_dir,
                    auto_approve_level,
                    parent_id: Some(self.parent_session_id.clone()),
                    model_key,
                    template: template.map(|t| t.name),
                    origin: crate::storage::SessionOrigin::Subagent,
                    ..crate::storage::NewSession::new(session_id.clone())
                })
                .await
            {
                tracing::warn!("failed to create subagent session record: {}", e);
            }
        }
        if let Some(ref store) = self.shared.session_store {
            if let Err(e) = store.update_title(&session_id, &description).await {
                tracing::warn!("failed to set subagent session title: {}", e);
            }
        }

        let params = RunSubagentParams {
            session_id: session_id.clone(),
            prompt,
        };

        let result = match mode {
            SubAgentMode::Async => {
                let result_text = agent_prefix(
                    &session_id,
                    format!(
                        "Subagent '{description}' spawned in background. {} Results will be sent automatically when complete.",
                        crate::tools::ASYNC_LAUNCH_GUIDE
                    ),
                );
                let cancel = ctx
                    .cancel_token
                    .expect("cancel_token must be available for subagent tool");
                let tracker_guard = self.shared.background_tasks.start(
                    self.parent_session_id.clone(),
                    crate::agent::BackgroundTaskKind::Subagent,
                );
                let self_clone = self.clone();
                tokio::spawn(async move {
                    let tracker_guard = tracker_guard;
                    let (output, status) = tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            // 等待被取消：run_subagent 随之丢弃，回收
                            // 它声明的 claim——否则 subagent 若幸存并
                            // 随后自行完成，conductor 会消费残留
                            // claim 跳过转运，最终答案蒸发（发版评审
                            // should-fix；sync 路径无此问题——父代理
                            // 取消经 child token 级联取消 subagent，
                            // claim 会被 Stopped(Cancelled) 正常消费）。
                            self_clone.shared.subagent_claims.remove(&session_id);
                            (String::new(), SubAgentStatus::Cancelled)
                        }
                        result = self_clone.run_subagent(params) => result,
                    };
                    drop(tracker_guard);
                    let steer = match &status {
                        SubAgentStatus::Completed => agent_prefix(
                            &session_id,
                            format!("Subagent '{description}' completed:\n{output}"),
                        ),
                        SubAgentStatus::Failed(e) => agent_prefix(
                            &session_id,
                            format!("Subagent '{description}' failed:\n{output}\n[error: {e}]"),
                        ),
                        SubAgentStatus::Cancelled => {
                            if output.is_empty() {
                                agent_prefix(
                                    &session_id,
                                    format!("Subagent '{description}' {RESUME_HINT}"),
                                )
                            } else {
                                agent_prefix(
                                    &session_id,
                                    format!(
                                        "Subagent '{description}' cancelled:\n{output}\n[{RESUME_HINT}]"
                                    ),
                                )
                            }
                        }
                    };
                    if let Err(e) = self_clone.input_bus.publish(
                        self_clone.parent_session_id.clone(),
                        crate::agent::AgentInput::Steer(vec![ContentBlock::Text { text: steer }]),
                    ) {
                        tracing::warn!("Failed to publish subagent async result: {}", e);
                    }
                });

                ToolOutput::text(result_text)
            }
            SubAgentMode::Sync => {
                let (output, status) = self.run_subagent(params).await;
                match &status {
                    SubAgentStatus::Completed => {
                        ToolOutput::text(agent_prefix(&session_id, &output))
                    }
                    SubAgentStatus::Failed(e) => {
                        if output.is_empty() {
                            ToolOutput::error(agent_prefix(&session_id, e))
                        } else {
                            ToolOutput::text(agent_prefix(
                                &session_id,
                                format!("{output}\n\n[error: {e}]"),
                            ))
                        }
                    }
                    SubAgentStatus::Cancelled => {
                        if output.is_empty() {
                            ToolOutput::text(agent_prefix(&session_id, RESUME_HINT))
                        } else {
                            ToolOutput::text(agent_prefix(
                                &session_id,
                                format!("{output}\n\n[{RESUME_HINT}]"),
                            ))
                        }
                    }
                }
            }
        };

        Ok(result)
    }
}

#[cfg(test)]
#[path = "subagent_test.rs"]
mod tests;
