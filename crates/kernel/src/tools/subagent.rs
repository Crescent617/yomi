use crate::agent::{AgentShared, SubAgentMode};
use crate::comms::InputBus;
use crate::event::{AgentEvent, AgentStatus, Event, StopReason};
use crate::tools::{format_agent_message, Tool, ToolExecCtx};
use crate::types::{
    ContentBlock, EventId, KernelError, Message, Result, Role, SessionId, ToolOutput,
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

pub const SUBAGENT_TOOL_NAME: &str = "agent";

const RESUME_SUFFIX: &str =
    "session preserved; use `post_message` with this agent's ID to resume or redirect it";

/// Tool for spawning sub-agents to handle specific tasks
#[derive(Clone)]
pub struct SubagentTool {
    shared: Arc<AgentShared>,
    /// `InputBus` for forwarding async sub-agent results
    input_bus: Arc<InputBus>,
    /// Parent session ID for task store sharing
    parent_session_id: SessionId,
    /// 会话收件箱（仅 sync 等用户 steer 用；旁问等不执行工具的注册传 None）。
    mailbox: Option<std::sync::Arc<crate::comms::Mailbox>>,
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

/// 子代理运行结局（终因 + 文本）
#[derive(Debug)]
pub(crate) struct SubagentOutcome {
    pub(crate) text: String,
    pub(crate) reason: StopReason,
}

impl SubagentOutcome {
    /// 对齐 cron：关停算错，取消不算
    fn is_error(&self) -> bool {
        !matches!(
            self.reason,
            StopReason::Completed { .. } | StopReason::Cancelled { .. }
        )
    }

    fn state_word(&self) -> &'static str {
        match &self.reason {
            StopReason::Completed { .. } => "completed",
            StopReason::Failed { .. }
            | StopReason::MaxIterations { .. }
            | StopReason::ToolLoop { .. } => "failed",
            StopReason::Cancelled { .. } => "cancelled",
            StopReason::Shutdown => "interrupted",
        }
    }

    fn status_line(&self) -> Option<String> {
        match &self.reason {
            StopReason::Completed { .. } => None,
            StopReason::Failed { error } => Some(format!("[error: {error}]")),
            StopReason::MaxIterations { reached } => Some(format!(
                "[max iterations reached: {reached}; break the work into smaller steps or raise the iteration limit]"
            )),
            StopReason::ToolLoop { tool, count } => Some(format!(
                "[tool loop: `{tool}` called {count} times with identical arguments and results; change approach or narrow the goal]"
            )),
            StopReason::Cancelled { .. } => Some(format!("[cancelled by the user; {RESUME_SUFFIX}]")),
            StopReason::Shutdown => Some(format!("[daemon shutdown; {RESUME_SUFFIX}]")),
        }
    }

    fn body(&self) -> String {
        let mut parts = Vec::with_capacity(2);
        if let Some(line) = self.status_line() {
            parts.push(line);
        }
        if !self.text.is_empty() {
            parts.push(self.text.clone());
        }
        if parts.is_empty() {
            parts.push("[completed with no text output]".to_string());
        }
        parts.join("\n\n")
    }

    fn to_tool_output(&self, sid: &SessionId) -> ToolOutput {
        let text = agent_prefix(sid, self.body());
        if self.is_error() {
            ToolOutput::error(text)
        } else {
            ToolOutput::text(text)
        }
    }

    fn to_async_text(&self, sid: &SessionId, description: &str) -> String {
        agent_prefix(
            sid,
            format!(
                "Subagent '{description}' {}:\n{}",
                self.state_word(),
                self.body()
            ),
        )
    }

    pub(crate) fn to_follow_up_text(&self, sid: &SessionId) -> String {
        agent_prefix(sid, format!("Follow-up reply\n{}", self.body()))
    }
}

fn assistant_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|b| b.as_text())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 最近一条非空 assistant 文本
pub(crate) fn last_assistant_text(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant)
        .map(assistant_text)
        .find(|text| !text.is_empty())
        .unwrap_or_default()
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
            mailbox: None,
        }
    }

    #[must_use]
    pub fn with_mailbox(mut self, mailbox: Option<Arc<crate::comms::Mailbox>>) -> Self {
        self.mailbox = mailbox;
        self
    }

    /// 订阅事件流等终态；Err 表示投递失败
    async fn run_subagent(
        &self,
        params: RunSubagentParams,
    ) -> std::result::Result<SubagentOutcome, String> {
        let RunSubagentParams { session_id, prompt } = params;

        let session_id_str = session_id.as_str();

        // 声明回信所有权，避免重复转运
        self.shared.subagent_claims.insert(session_id.clone());

        // 先订阅再投递，避免漏掉早到的事件
        let event_bus = self
            .shared
            .event_bus
            .as_ref()
            .expect("event_bus must be configured");
        let mut subscriber = event_bus.subscribe(session_id.clone());

        if let Err(e) = self.input_bus.publish(
            session_id.clone(),
            crate::agent::AgentInput::steer(vec![ContentBlock::Text { text: prompt }]),
        ) {
            self.shared.subagent_claims.remove(&session_id);
            tracing::warn!("Failed to publish subagent input: {}", e);
            return Err(format!("Failed to queue subagent: {e}"));
        }

        // 事件流优先取正文，store 仅兜底
        let mut last_answer = String::new();
        let reason = loop {
            let Some((sid, envelope)) = subscriber.recv().await else {
                // 未收到 Stopped 的流关闭不算成功
                break StopReason::Shutdown;
            };
            if sid.0 != session_id.0 {
                continue;
            }
            let event = envelope.event;

            if let Event::Internal(crate::event::InternalEvent::MessageAdded { message }) = &event {
                if message.role == Role::Assistant {
                    let text = assistant_text(message);
                    if !text.is_empty() {
                        last_answer = text;
                    }
                }
            }

            // 权限与提问事件转发给父会话展示并回 ack
            let forward = match &event {
                Event::Agent(AgentEvent::AskUserQuestion {
                    req_id, questions, ..
                }) => Some(AgentEvent::AskUserQuestion {
                    req_id: req_id.clone(),
                    session_id: session_id.0.to_string(),
                    questions: questions.clone(),
                }),
                Event::Agent(AgentEvent::PermissionRequest {
                    req_id,
                    tool_id,
                    tool_name,
                    tool_args,
                    tool_level,
                    reason,
                    ..
                }) => Some(AgentEvent::PermissionRequest {
                    req_id: req_id.clone(),
                    session_id: session_id.0.to_string(),
                    tool_id: tool_id.clone(),
                    tool_name: tool_name.clone(),
                    tool_args: tool_args.clone(),
                    tool_level: tool_level.clone(),
                    reason: reason.clone(),
                }),
                Event::Agent(AgentEvent::PermissionAck { req_id }) => {
                    Some(AgentEvent::PermissionAck {
                        req_id: req_id.clone(),
                    })
                }
                Event::Agent(AgentEvent::AskUserAck { req_id }) => Some(AgentEvent::AskUserAck {
                    req_id: req_id.clone(),
                }),
                _ => None,
            };
            if let Some(forward_event) = forward {
                let _ = event_bus.publish(
                    self.parent_session_id.clone(),
                    crate::event::Envelope {
                        session_id: self.parent_session_id.clone(),
                        event_id: EventId::new(),
                        event: Event::Agent(forward_event),
                    },
                );
                continue;
            }

            if let Event::Agent(AgentEvent::Lifecycle {
                state: AgentStatus::Stopped { reason, .. },
                ..
            }) = event
            {
                break reason;
            }
        };

        let text = if !last_answer.is_empty() {
            last_answer
        } else if let Some(ref store) = self.shared.message_store {
            // 读前显式排空持久化池，收敛答案在飞窗口
            if let Some(ref pool) = self.shared.persist_pool {
                crate::kernel::persist_pool::wait_drained(pool, &session_id, "subagent fallback")
                    .await;
            }
            match store.get(session_id_str).await {
                Ok(msgs) => last_assistant_text(&msgs),
                Err(e) => {
                    tracing::warn!("failed to get subagent final output: {}", e);
                    String::new()
                }
            }
        } else {
            String::new()
        };

        Ok(SubagentOutcome { text, reason })
    }

    /// 投递后台子代理结果：先 publish 回信再撤后台计数
    fn deliver_background_result(
        &self,
        session_id: &SessionId,
        description: &str,
        result: std::result::Result<SubagentOutcome, String>,
        tracker_guard: crate::agent::BgTaskGuard,
    ) {
        let text = match result {
            Ok(outcome) => outcome.to_async_text(session_id, description),
            Err(error) => agent_prefix(
                session_id,
                format!("Subagent '{description}' failed to start:\n[error: {error}]"),
            ),
        };
        let published = self.input_bus.publish(
            self.parent_session_id.clone(),
            crate::agent::AgentInput::steer(vec![ContentBlock::Text { text }]),
        );
        drop(tracker_guard);
        if let Err(e) = published {
            tracing::warn!("Failed to publish subagent async result: {}", e);
        }
    }

    /// sync 等待：子代理先完成则直接返回结果；用户 steer 先到则移交后台继续跑
    async fn exec_sync(
        &self,
        params: RunSubagentParams,
        description: &str,
        session_id: &SessionId,
        ctx: &ToolExecCtx<'_>,
    ) -> ToolOutput {
        let sync_output = |result: std::result::Result<SubagentOutcome, String>| match result {
            Ok(outcome) => outcome.to_tool_output(session_id),
            Err(error) => ToolOutput::error(agent_prefix(session_id, error)),
        };
        let Some(mailbox) = self.mailbox.clone() else {
            return sync_output(self.run_subagent(params).await);
        };

        // async move 自持 tool 使 future 为 'static，才能原样移交 spawn 续跑而不重发 prompt
        let tool = self.clone();
        let mut run = Box::pin(async move { tool.run_subagent(params).await });
        let turn_origin = ctx.turn_origin.clone();
        tokio::select! {
            biased;
            result = &mut run => sync_output(result),
            () = mailbox.wait_for_user_steer(turn_origin.as_ref()) => {
                let tracker_guard = self.shared.background_tasks.start(
                    self.parent_session_id.clone(),
                    crate::agent::BackgroundTaskKind::Subagent,
                );
                let this = self.clone();
                let sid = session_id.clone();
                let desc_for_task = description.to_string();
                // None 时给一个永不取消的新 token，统一走同一 select!
                let cancel = ctx.cancel_token.clone().unwrap_or_default();
                tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        // 留 claim 给 conductor 跳过无主转运；guard 随 return 自动 drop
                        () = cancel.cancelled() => return,
                        result = &mut run => result,
                    };
                    this.deliver_background_result(&sid, &desc_for_task, result, tracker_guard);
                });
                ToolOutput::text(agent_prefix(
                    session_id,
                    format!(
                        "Subagent '{description}' moved to background because a user message arrived. \
                         It is still running — handle the user's message now, and do not sleep, poll, or \
                         re-launch this subagent. Its result will be sent automatically when complete."
                    ),
                ))
            }
        }
    }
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
- Pass `wait_for_completion: true` only when you must wait for the result. If a user message arrives while you are waiting, the subagent keeps running in the background, this call returns a handoff note immediately so you can reply to the user, and the subagent's result is later delivered to you as a steer message.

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
                    "description": "Wait for the subagent to finish before returning (default: false). When true, an arriving user message switches the wait to background and delivers the result later as a steer message",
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
                    let result = tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            // 回收 claim，幸存子代理由无主转运接管
                            self_clone.shared.subagent_claims.remove(&session_id);
                            Ok(SubagentOutcome {
                                text: String::new(),
                                reason: StopReason::Cancelled { operation: None },
                            })
                        }
                        result = self_clone.run_subagent(params) => result,
                    };
                    self_clone.deliver_background_result(
                        &session_id,
                        &description,
                        result,
                        tracker_guard,
                    );
                });

                ToolOutput::text(result_text)
            }
            SubAgentMode::Sync => {
                self.exec_sync(params, &description, &session_id, &ctx)
                    .await
            }
        };

        Ok(result)
    }
}

#[cfg(test)]
#[path = "subagent_test.rs"]
mod tests;
