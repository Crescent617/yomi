//! `yomi tool call` 的 daemon 侧执行器：代表 live session 在 **Agent
//! 循环外**执行单次工具调用（`docs/design/code-mode.md` 最小集）。
//!
//! 为什么不在 Agent 循环里执行：嵌套调用的典型发起方是正在跑的
//! shell 工具脚本——Agent 的并发池正被它占着，进循环执行就是死锁。
//! 这里走的是 daemon 侧独立执行：registry 按 spawn 同款路径现场组装
//! （`ToolRegistry::assemble` + `build_session_tools`，输入全是
//! kernel 级共享件），权限走 `Checker`（基于 `input_bus`，Agent 阻塞
//! 不影响弹卡审批），结果**不落 transcript**（孤儿 Tool 消息会破坏
//! assistant→tool 链完整性），只发事件——"stream is reality" 由
//! `parent_tool_call_id` 串联的事件流承担。

use crate::comms::EventBusHandle;
use crate::event::{Envelope, Event, ToolEvent};
use crate::permission::{Checker, PermissionState};
use crate::tools::executor::{
    build_tool_result, execute_single_tool, spill_tool_output, tool_outputs_dir,
    ToolResultParams,
};
use crate::tools::helper::truncate::{truncate_keep_edges, TRUNCATION_MESSAGE};
use crate::tools::tool_search::{build_session_tools, ToolSearchContext};
use crate::tools::{ToolExecCtx, ToolFlags, ToolRegistry, ToolRegistryConfig};
use crate::types::{KernelError, MessageId, Result, SessionId, ToolCall, ToolOutput};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

/// 原始输出预算（内存安全闸）：工具自截断（`ctx.max_tool_output_length`）
/// 与 End 事件块截断（build_tool_result）共用的上限。给宽是因为信封层
/// 还会按 [`ENVELOPE_TEXT_BUDGET`] 精修，两层职责不同——内层防 OOM
/// 与事件总线洪峰，外层给程序精确语义。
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
        parent_tool_call_id: Option<String>,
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
        let event_tx = self.session_event_handle(&sid);

        // 与 spawn 同款的现场组装（conductor::gather 的窄版）：执行只看
        // 「工具存在 + permission 定级」，不看 prompt 声明态——
        // Direct/Deferred 均可脚本调用，Hidden 由 registry 直接拒名。
        let is_sub_agent = sid.0.starts_with(crate::types::SUB_PREFIX);
        let tool_blocklist = cfg.agent.tool_blocklist.clone();
        let flags = ToolFlags::new(cfg.agent.enable_subagent && !is_sub_agent)
            .with_cron(cfg.agent.enable_cron_tool && !is_sub_agent);
        let base_registry = ToolRegistry::assemble(
            &ToolRegistryConfig {
                shared: &self.agent_shared,
                event_bus: &event_tx,
                session_id: &sid.0,
                input_bus: Some(&self.input_bus),
                mailbox: None,
                tool_blocklist: tool_blocklist.clone(),
                flags,
            },
            crate::tools::ext::scan(data_dir).await,
        );
        let session_tools = build_session_tools(
            base_registry,
            &tool_blocklist,
            &cfg.agent.defer_tools,
            self.agent_shared.tool_catalogs.clone(),
        );
        // 子代理必须对话顶层调用：嵌套路径（脚本文）里 spawn 子代理会把
        // 一次完整 LLM 运行的成本藏进脚本循环。event 流可见性在嵌套
        // 路径上仍在，但成本逐项可见的原则要求此处硬拒（sdk 黑名单只是
        // 同一约束的 UX 层）。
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
        let emit = |event: Event| {
            if let Err(e) = event_tx.try_send(Envelope::new(sid.clone(), event)) {
                // try_send 失败（通道满）即丢事件——checker 用 send().await，
                // 这里不能阻塞执行管线，退而求其次留痕。
                tracing::warn!(session = %sid.0, "nested tool event dropped: {e}");
            }
        };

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
            // deny 也要在事件流留痕（stream is reality）：Start+End 一对，
            // 与 agent 路径对 denied 调用发事件的做法一致。
            emit(Event::Tool(ToolEvent::Start {
                message_id: message_id.clone(),
                tool_id: call_id.clone(),
                tool_name: tool_name.to_string(),
                arguments: serde_json::to_string(&arguments).ok(),
                parent_tool_call_id: parent_tool_call_id.clone(),
            }));
            emit(Event::Tool(ToolEvent::End {
                message_id: message_id.clone(),
                tool_id: call_id.clone(),
                tool_name: tool_name.to_string(),
                content_blocks: vec![crate::types::ToolOutputBlock::Text {
                    text: format!("Error: permission denied: {tool_name} (level {level:?}) not approved"),
                }],
                elapsed_ms: 0,
                is_error: true,
                parent_tool_call_id: parent_tool_call_id.clone(),
            }));
            return Ok(ToolCallEnvelope::failure(
                "denied",
                format!("permission denied: {tool_name} (level {level:?}) not approved"),
                schema,
            ));
        }

        emit(Event::Tool(ToolEvent::Start {
            message_id: message_id.clone(),
            tool_id: call_id.clone(),
            tool_name: tool_name.to_string(),
            arguments: serde_json::to_string(&arguments).ok(),
            parent_tool_call_id: parent_tool_call_id.clone(),
        }));

        let mut ctx = ToolExecCtx::new(&call_id, working_dir, sid.0.clone());
        ctx.cancel_token = Some(cancel);
        ctx.message_id = message_id.clone();
        ctx.max_tool_output_length = RAW_OUTPUT_BUDGET;
        ctx.tool_search_context = Some(Arc::new(ToolSearchContext {
            registry: session_tools.registry.clone(),
            unlocked: BTreeSet::new(),
        }));

        let started = Instant::now();
        // 与 agent 路径 execute_call_guarded 同款 containment：RPC 分发
        // 在连接读循环内联执行，工具 panic 甩出去会炸掉整条连接上的
        // 在途 RPC——「工具 panic-safe」是愿望不是事实。
        let self_manages_truncation = tool.self_manages_truncation();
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
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let envelope = build_envelope(data_dir, &sid, &call_id, &message_id, &output, schema).await;

        // End 事件走 build_tool_result 收口：与 agent 路径同一截断策略，
        // 非自截断工具（MCP/ext）的大输出不会全量进事件总线。
        let (mut end, _message) = build_tool_result(
            &ToolResultParams {
                call_id: call_id.clone(),
                tool_name: tool_name.to_string(),
                message_id: message_id.clone(),
                max_output_len: RAW_OUTPUT_BUDGET,
                self_manages_truncation,
            },
            &output,
            elapsed_ms,
            None,
        );
        if let ToolEvent::End {
            parent_tool_call_id: parent,
            ..
        } = &mut end
        {
            *parent = parent_tool_call_id.clone();
        }
        emit(Event::Tool(end));

        Ok(envelope)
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
