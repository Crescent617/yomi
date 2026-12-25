//! `yomi tool call` 的 daemon 侧执行器：代表 live session 在 **Agent
//! 循环外**执行单次工具调用。
//!
//! 为什么不在 Agent 循环里执行：嵌套调用的典型发起方是正在跑的
//! shell 工具脚本——Agent 的并发池正被它占着，进循环执行就是死锁。
//! 这里走的是 daemon 侧独立执行：registry 按 spawn 同款路径现场组装
//! （`assemble_session_tools`，输入全是 kernel 级共享件），权限走
//! `Checker`（基于 `input_bus`，Agent 阻塞不影响弹卡审批），结果
//! **不落 transcript、也不发事件**（2026-12-23 hrli 拍板：嵌套调用是
//! 脚本的实现细节，事件流/卡片只呈现模型直调），只回给调用方脚本。

use crate::comms::EventBusHandle;
use crate::permission::{Checker, PermissionState};
use crate::tools::executor::{execute_single_tool, spill_tool_output, tool_outputs_dir};
use crate::tools::helper::truncate::{truncate_keep_edges, TRUNCATION_MESSAGE};
use crate::tools::tool_search::ToolSearchContext;
use crate::tools::{ToolExecCtx, ToolRegistry, ToolRegistryConfig};
use crate::types::{KernelError, MessageId, Result, SessionId, ToolCall, ToolOutput};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

/// 原始输出预算（内存安全闸）：工具自截断（`ctx.max_tool_output_length`）
/// 的上限。给宽是因为信封层还会按 [`ENVELOPE_TEXT_BUDGET`] 精修——
/// 内层防 OOM，外层给程序精确语义。嵌套执行无事件面（2026-12-23
/// hrli 拍板静默），此预算只约束回给脚本的内存占用。
const RAW_OUTPUT_BUDGET: usize = 4 * 1024 * 1024;

/// 信封文本预算（pi 同款 1 MiB）：程序可见的文本上限。超出保留首尾 +
/// omission 标记 + 全文落盘——对程序截断要宽（截断是静默数据损坏），
/// 但必须有上限和 `truncated` 标志兜底。
const ENVELOPE_TEXT_BUDGET: usize = 1024 * 1024;

/// `yomi tool call --format json` 的结果信封。`--format text` 由 CLI
/// 侧从同一结构投影（只要 `output_text` + exit code）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallEnvelope {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_text: String,
    /// stdout 恰为 JSON 时的解析结果；信封截断时必须为 `None`
    ///（半截 JSON 是静默数据损坏，宁可不给）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_json: Option<Value>,
    /// 第一个图像块：base64 data URL 已落盘为文件，此处只给路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_image: Option<EnvelopeImage>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    /// `denied`（权限拒绝/审批超时）或 `error`（工具执行失败）；
    /// 成功时缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 失败时带上该工具的 input schema，模型一轮自纠（pi 同款）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvelopeImage {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

impl crate::kernel::Kernel {
    /// Execute one tool call on behalf of a session, outside the Agent loop.
    ///
    /// Fail-closed by construction: the session must exist, and permission
    /// checking always runs (`Checker` is always constructed — no YOLO
    /// path); above-threshold levels require interactive approval and
    /// time out to deny after the checker's built-in grace period.
    pub async fn execute_tool_call(
        &self,
        session_id: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<ToolCallEnvelope> {
        let sid = SessionId::from(session_id);
        let session_info = self
            .agent_shared
            .session_store
            .as_ref()
            .ok_or_else(|| KernelError::Storage("session store unavailable".into()))?
            .get(&sid)
            .await?
            .ok_or_else(|| {
                KernelError::Session(crate::types::SessionError::NotFound {
                    session_id: session_id.to_string(),
                })
            })?;

        let cfg = self.config_store.get();
        let data_dir = &self.agent_shared.data_dir;
        let working_dir = crate::utils::path::session_workspace_dir(
            data_dir,
            session_info
                .working_dir
                .clone()
                .map(std::path::PathBuf::from),
        );
        // 与会话内工具执行同锚点：特性开启时 `set_cwd` 写入的当前工作
        // 目录优先（脚本里的相对路径同样跟随）；未开启锚会话工作目录。
        let working_dir = if cfg.file.features.set_cwd_enabled() {
            self.agent_shared.cwds.current(&sid.0, &working_dir).await
        } else {
            working_dir
        };
        let event_tx = self.session_event_handle(&sid);
        let session_tools = self.assemble_script_tools(&cfg, &sid, &event_tx).await?;
        // 子代理必须对话顶层调用：嵌套路径（脚本文）里 spawn 子代理会把
        // 一次完整 LLM 运行的成本藏进脚本循环。成本逐项可见的原则要求
        // 此处硬拒（sdk 黑名单只是同一约束的 UX 层）。
        if tool_name == crate::tools::subagent::SUBAGENT_TOOL_NAME {
            return Ok(ToolCallEnvelope::failure(
                "denied",
                "subagent must be called at the conversation top level, not from a script"
                    .to_string(),
                serde_json::json!({"type": "object"}),
            ));
        }
        let tool = session_tools
            .registry
            .get(tool_name)
            .ok_or_else(|| KernelError::Tool(format!("unknown tool: {tool_name}")))?;

        let call_id = format!("tc_{}", ulid::Ulid::new());
        let message_id = MessageId::default();

        // 权限：优先 live session 的 PermissionState（「remember」记忆
        // 对嵌套调用同样生效），不在跑则按 session 记录重建。
        let permission_state = self
            .conductor
            .active_permission_state(&sid)
            .unwrap_or_else(|| {
                let level = session_info
                    .auto_approve_level
                    .as_deref()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_default();
                PermissionState::new(level)
            });
        let checker = Checker::new(
            permission_state,
            event_tx.clone(),
            self.input_bus.clone(),
            sid.clone(),
        );
        let level = crate::permission::resolve_level(tool.level(), tool_name, &arguments);
        let call = ToolCall {
            id: call_id.clone(),
            name: tool_name.to_string(),
            arguments: arguments.clone(),
            signature: None,
        };
        let schema = tool.schema();
        let cancel = tokio_util::sync::CancellationToken::new();
        let permitted = match checker.check_permission(&call, level, &cancel).await {
            Ok(p) => p,
            Err(e) => {
                // 与 agent 路径同语义：checker 的 Err（唯一来源是审批请求
                // 发送失败）归 denied，而不是「调用不成立」——掩盖执行
                // 中途失败会误导排障。
                tracing::warn!(session = %sid.0, "nested permission check failed: {e}");
                false
            }
        };
        if !permitted {
            // 嵌套调用全程静默（无事件、无 transcript），deny 也一样——
            // 调用方脚本从信封 error_kind="denied" 自感知。
            return Ok(ToolCallEnvelope::failure(
                "denied",
                format!("permission denied: {tool_name} (level {level:?}) not approved"),
                schema,
            ));
        }

        let mut ctx = ToolExecCtx::new(&call_id, working_dir, sid.0.clone());
        ctx.cancel_token = Some(cancel);
        ctx.message_id = message_id.clone();
        ctx.max_tool_output_length = RAW_OUTPUT_BUDGET;
        ctx.for_script = true;
        ctx.tool_search_context = Some(Arc::new(ToolSearchContext {
            registry: session_tools.registry.clone(),
            unlocked: BTreeSet::new(),
        }));

        // 与 agent 路径 execute_call_guarded 同款 containment：RPC 分发
        // 在连接读循环内联执行，工具 panic 甩出去会炸掉整条连接上的
        // 在途 RPC——「工具 panic-safe」是愿望不是事实。
        let output = match std::panic::AssertUnwindSafe(execute_single_tool(tool, arguments, ctx))
            .catch_unwind()
            .await
        {
            Ok(out) => out,
            Err(payload) => {
                let msg = Self::panic_message(&payload);
                tracing::error!("nested tool '{tool_name}' panicked: {msg}");
                ToolOutput::error(format!("Tool panicked: {msg}"))
            }
        };

        Ok(build_envelope(data_dir, &sid, &call_id, &message_id, &output, schema).await)
    }

    /// Extract a human-readable string from a panic payload
    /// （tool_exec::execute_call_guarded 同款）。
    fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
        if let Some(s) = payload.downcast_ref::<&str>() {
            return s.to_string();
        }
        if let Some(s) = payload.downcast_ref::<String>() {
            return s.clone();
        }
        "unknown panic".to_string()
    }

    fn session_event_handle(&self, sid: &SessionId) -> EventBusHandle {
        self.agent_shared.event_bus.as_ref().map_or_else(
            || {
                // fail-closed 的两条路径别混：自建 bus 在闭包结束即
                // drop，checker 发送立即失败 → 上面的 Err→denied 分支；
                // 共享 bus 无 listener 时才真「空等超时 deny」。两种都
                // 安全，调试方向不同。
                tracing::warn!(
                    session = %sid.0,
                    "no event bus configured; nested tool events and permission requests go nowhere"
                );
                crate::comms::EventBus::new().handle(sid.clone())
            },
            |eb| eb.handle(sid.clone()),
        )
    }

    /// 脚本路径的 registry 现场组装（`execute_tool_call` 与
    /// `describe_tool` 共用）：执行与查询看同一份「工具存在」真值。
    async fn assemble_script_tools(
        &self,
        cfg: &crate::config::Snapshot,
        sid: &SessionId,
        event_tx: &EventBusHandle,
    ) -> Result<crate::tools::tool_search::SessionToolSet> {
        let flags = crate::tools::ToolFlags::for_session(&cfg.agent, sid);
        Ok(ToolRegistry::assemble_session_tools(
            &ToolRegistryConfig {
                shared: &self.agent_shared,
                event_bus: event_tx,
                session_id: &sid.0,
                input_bus: Some(&self.input_bus),
                mailbox: None,
                tool_blocklist: cfg.agent.tool_blocklist.clone(),
                flags,
            },
            &cfg.agent.defer_tools,
            crate::tools::ext::scan(&self.agent_shared.data_dir).await,
        ))
    }

    /// 查询工具的输入 schema 与描述（`yomi tool describe` / sdk
    /// `tools.help(name)` 的 daemon 面）：编排脚本写主逻辑前查契约，
    /// 返回形状对模型不再是黑盒（pi codemode `describeTool` 同款）。
    /// 与执行同一条 fail-closed：session 必须存在，未知工具是 RPC 错。
    pub async fn describe_tool(&self, session_id: &str, name: &str) -> Result<Value> {
        let sid = SessionId::from(session_id);
        self.agent_shared
            .session_store
            .as_ref()
            .ok_or_else(|| KernelError::Storage("session store unavailable".into()))?
            .get(&sid)
            .await?
            .ok_or_else(|| {
                KernelError::Session(crate::types::SessionError::NotFound {
                    session_id: session_id.to_string(),
                })
            })?;
        let cfg = self.config_store.get();
        let event_tx = self.session_event_handle(&sid);
        let session_tools = self.assemble_script_tools(&cfg, &sid, &event_tx).await?;
        let tool = session_tools
            .registry
            .get(name)
            .ok_or_else(|| KernelError::Tool(format!("unknown tool: {name}")))?;
        Ok(serde_json::json!({
            "name": name,
            "description": tool.desc(),
            "input_schema": tool.schema(),
        }))
    }
}

impl ToolCallEnvelope {
    fn failure(kind: &str, error: String, input_schema: Value) -> Self {
        Self {
            ok: false,
            output_text: String::new(),
            output_json: None,
            output_image: None,
            truncated: false,
            full_output_path: None,
            error_kind: Some(kind.to_string()),
            error: Some(error),
            input_schema: Some(input_schema),
        }
    }
}

/// 纯投影：`ToolOutput` → 信封。内层截断（spill + 保留首尾 + JSON
/// 置空）在这里收口，事件侧只认 `output.contents`，两侧互不重算。
async fn build_envelope(
    data_dir: &std::path::Path,
    sid: &SessionId,
    call_id: &str,
    message_id: &MessageId,
    output: &ToolOutput,
    schema: Value,
) -> ToolCallEnvelope {
    let text = output.text_content();
    let (visible_text, truncated, full_output_path) = if text.len() > ENVELOPE_TEXT_BUDGET {
        let spill = spill_tool_output(data_dir, &sid.0, call_id, message_id, &text).await;
        if spill.is_none() {
            // 落盘失败只剩有损截断——程序侧必须留痕。
            tracing::warn!(
                session = %sid.0,
                call = call_id,
                "envelope truncated but spill to file failed; only head+tail retained"
            );
        }
        (
            truncate_keep_edges(&text, ENVELOPE_TEXT_BUDGET, TRUNCATION_MESSAGE),
            true,
            spill.map(|p| p.to_string_lossy().into_owned()),
        )
    } else {
        (text, false, None)
    };
    // 截断时 output_json 必须为 null（设计约束）；未截断时尽力解析。
    let output_json = (!truncated)
        .then(|| serde_json::from_str(visible_text.trim()).ok())
        .flatten();

    if output.success() {
        ToolCallEnvelope {
            ok: true,
            output_text: visible_text,
            output_json,
            output_image: first_image(output, data_dir, sid, call_id).await,
            truncated,
            full_output_path,
            error_kind: None,
            error: None,
            input_schema: None,
        }
    } else {
        // 报错只给原文：kernel 内部的包装前缀（Tool execution error 等）
        // 在信封层剥掉——跨层 substring 契约（sdk 剥前缀）会随文案改动
        // 静默失效，原文边界收在产生处。
        ToolCallEnvelope {
            error_kind: Some("error".to_string()),
            error: Some(crate::tools::executor::clean_error_text(&visible_text)),
            input_schema: Some(schema),
            ..ToolCallEnvelope::failure_stub(visible_text, truncated, full_output_path)
        }
    }
}

impl ToolCallEnvelope {
    /// 成功路径之外的公共尾部字段（失败路径在 `build_envelope` 内覆写
    /// `error_kind`/`input_schema`）。
    fn failure_stub(
        output_text: String,
        truncated: bool,
        full_output_path: Option<String>,
    ) -> Self {
        Self {
            ok: false,
            output_text,
            output_json: None,
            output_image: None,
            truncated,
            full_output_path,
            error_kind: None,
            error: None,
            input_schema: None,
        }
    }
}

/// 第一个图像块投影成 `{path, mime}`：base64 data URL 落盘
/// （大图不进信封），已经是路径/URL 的原样传。
async fn first_image(
    output: &ToolOutput,
    data_dir: &std::path::Path,
    sid: &SessionId,
    call_id: &str,
) -> Option<EnvelopeImage> {
    let block = output.contents.iter().find(|b| b.is_image())?;
    // `is_image()` 已筛过——直接取字段，不走通配分支。
    let crate::types::ToolOutputBlock::Image { url, mime_type } = block else {
        return None;
    };
    let (mime, data) = match url.split_once(";base64,") {
        Some((head, data)) => match head.strip_prefix("data:") {
            Some(mime) => (Some(mime), Some(data)),
            None => (None, None),
        },
        None => (None, None),
    };
    match (mime, data) {
        // base64 data URL → 落盘给路径（信封不背 base64 体积）
        (Some(mime), Some(data)) => {
            let bytes = match base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                data.as_bytes(),
            ) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(session = %sid.0, "image data URL decode failed: {e}");
                    return None;
                }
            };
            let ext = match mime.rsplit_once('/') {
                Some((_, s)) => crate::tools::executor::sanitize_path_component(s, 16),
                None => "img".to_string(),
            };
            let path = tool_outputs_dir(data_dir)
                .join(crate::tools::executor::sanitize_path_component(&sid.0, 128))
                .join(format!("{call_id}.{ext}"));
            if let Some(parent) = path.parent() {
                if let Err(e) = tokio::fs::create_dir_all(parent).await {
                    tracing::warn!(session = %sid.0, path = %parent.display(), "image dir create failed: {e}");
                    return None;
                }
            }
            if let Err(e) = tokio::fs::write(&path, &bytes).await {
                tracing::warn!(session = %sid.0, path = %path.display(), "image write failed: {e}");
                return None;
            }
            Some(EnvelopeImage {
                path: path.to_string_lossy().into_owned(),
                mime: Some(mime.to_string()),
            })
        }
        // 已是路径或 http(s) URL：原样给，mime 跟随工具声明
        _ => Some(EnvelopeImage {
            path: url.clone(),
            mime: mime_type.clone(),
        }),
    }
}

#[cfg(test)]
#[path = "tool_call_test.rs"]
mod tests;
