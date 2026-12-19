//! `McpTool` 代理、命名与 MCP 结果映射。

use std::path::Path;
use std::sync::{Arc, Weak};

use base64::Engine as _;
use rmcp::model::{ContentBlock, ResourceContents, ServerResult, Tool as RmcpTool};
use serde_json::Value;

use super::config::{namespace_name, sanitize_segment, McpServerConfig};
use super::manager::McpManager;
use crate::permission::Level;
use crate::tools::{Tool, ToolExecCtx, ToolExposure, ToolNamespace};
use crate::types::{Result, ToolOutput, ToolOutputBlock};

pub const MAX_TOOL_NAME_LEN: usize = 64;

/// 生成稳定的 yomi MCP 工具名（≤64 字节，字符集 `[A-Za-z0-9_-]`）。
pub fn mcp_tool_name(server_name: &str, raw_tool_name: &str) -> String {
    let s_san = sanitize_segment(server_name);
    let t_san = sanitize_segment(raw_tool_name);
    if s_san == server_name && t_san == raw_tool_name {
        let clean = format!("mcp__{s_san}__{t_san}");
        if clean.len() <= MAX_TOOL_NAME_LEN {
            return clean;
        }
    }

    let hash_hex = blake3::hash(format!("{server_name}\0{raw_tool_name}").as_bytes())
        .to_hex()
        .to_string();
    let hash8 = &hash_hex[..8];
    let s = if s_san.is_empty() {
        "_"
    } else {
        s_san.as_str()
    };
    let t = if t_san.is_empty() {
        "_"
    } else {
        t_san.as_str()
    };

    // 固定开销 16 字节，名字段预算 48，各至少 1。
    let budget = MAX_TOOL_NAME_LEN - 16;
    let mut s_len = s.len().min(budget / 2);
    let mut t_len = t.len().min(budget - s_len);
    let rem_t = budget - s_len - t_len;
    t_len += rem_t.min(t.len() - t_len);
    let rem_s = budget - s_len - t_len;
    s_len += rem_s.min(s.len() - s_len);

    format!("mcp__{}__{}_{}", &s[..s_len], &t[..t_len], hash8)
}

pub struct McpTool {
    manager: Weak<McpManager>,
    server_name: String,
    raw_tool_name: String,
    yomi_name: String,
    description: String,
    schema: Value,
    exposure: ToolExposure,
    level: Level,
    namespace: ToolNamespace,
}

#[allow(clippy::missing_fields_in_debug)] // 省略内部句柄
impl std::fmt::Debug for McpTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpTool")
            .field("yomi_name", &self.yomi_name)
            .field("server_name", &self.server_name)
            .field("raw_tool_name", &self.raw_tool_name)
            .field("exposure", &self.exposure)
            .field("level", &self.level)
            .finish()
    }
}

impl McpTool {
    pub(crate) fn from_rmcp(
        manager: Weak<McpManager>,
        cfg: &McpServerConfig,
        raw: &RmcpTool,
        namespace_desc: &str,
    ) -> Arc<Self> {
        Self::build(
            manager,
            &cfg.name,
            &raw.name,
            raw.description.as_deref(),
            &Value::Object(raw.input_schema.as_ref().clone()),
            cfg.exposure,
            cfg.level,
            namespace_desc,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build(
        manager: Weak<McpManager>,
        server_name: &str,
        raw_tool_name: &str,
        description: Option<&str>,
        raw_schema: &Value,
        exposure: ToolExposure,
        level: Level,
        namespace_desc: &str,
    ) -> Arc<Self> {
        let description = description
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map_or_else(
                || format!("MCP tool {raw_tool_name} from server {server_name}"),
                str::to_string,
            );
        Arc::new(Self {
            manager,
            server_name: server_name.to_string(),
            raw_tool_name: raw_tool_name.to_string(),
            yomi_name: mcp_tool_name(server_name, raw_tool_name),
            description,
            schema: normalize_mcp_schema(raw_schema),
            exposure,
            level,
            namespace: ToolNamespace {
                name: namespace_name(server_name),
                description: Some(namespace_desc.to_string()),
            },
        })
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn raw_tool_name(&self) -> &str {
        &self.raw_tool_name
    }

    pub fn is_declarable_schema(&self) -> bool {
        crate::tools::exposure::is_input_schema_declarable(&self.schema)
    }
}

pub(crate) fn normalize_mcp_schema(raw: &Value) -> Value {
    let mut normalized = crate::tools::exposure::normalize_input_schema(raw);
    if let Some(map) = normalized.as_object_mut() {
        map.insert("type".to_string(), Value::String("object".to_string()));
        if !map.get("properties").is_some_and(Value::is_object) {
            map.insert("properties".to_string(), Value::Object(Default::default()));
        }
    }
    normalized
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.yomi_name
    }

    fn desc(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> Value {
        self.schema.clone()
    }

    fn level(&self) -> Option<Level> {
        Some(self.level)
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<ToolNamespace> {
        Some(self.namespace.clone())
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let Some(manager) = self.manager.upgrade() else {
            return Ok(ToolOutput::error("MCP runtime is unavailable"));
        };
        match manager
            .call_tool(
                &self.server_name,
                &self.raw_tool_name,
                args,
                &ctx.working_dir,
                ctx.cancel_token.clone(),
            )
            .await
        {
            Ok(output) => Ok(output),
            Err(msg) => Ok(ToolOutput::error(msg)),
        }
    }
}

pub(crate) fn map_call_tool_result(result: ServerResult) -> ToolOutput {
    let ServerResult::CallToolResult(res) = result else {
        return ToolOutput::error(
            "MCP server returned an unsupported result type (tasks/elicitation/sampling are not supported)",
        );
    };

    let is_error = res.is_error.unwrap_or(false);
    let mut contents = Vec::new();
    for block in res.content {
        match block {
            ContentBlock::Text(t) if !t.text.is_empty() => {
                contents.push(ToolOutputBlock::Text { text: t.text });
            }
            ContentBlock::Image(img) => {
                contents.push(ToolOutputBlock::Image {
                    url: format!("data:{};base64,{}", img.mime_type, img.data),
                    mime_type: Some(img.mime_type),
                });
            }
            ContentBlock::Audio(audio) => {
                contents.push(ToolOutputBlock::Text {
                    text: format!(
                        "[audio omitted: {}, {} base64 bytes]",
                        audio.mime_type,
                        audio.data.len()
                    ),
                });
            }
            ContentBlock::Resource(embedded) => {
                push_resource(&mut contents, &embedded.resource);
            }
            ContentBlock::ResourceLink(link) => {
                let suffix = link
                    .description
                    .as_deref()
                    .filter(|d| !d.trim().is_empty())
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                contents.push(ToolOutputBlock::Text {
                    text: format!("[resource link: {} ({}){suffix}]", link.name, link.uri),
                });
            }
            _ => {}
        }
    }

    let has_text = contents.iter().any(ToolOutputBlock::is_text);
    // 无文本块时才用 structuredContent 兜底，省 token。
    if !has_text {
        if let Some(value) = &res.structured_content {
            if let Ok(text) = serde_json::to_string(value) {
                contents.push(ToolOutputBlock::Text { text });
            }
        }
    }
    if contents.is_empty() {
        contents.push(ToolOutputBlock::Text {
            text: "(no output)".to_string(),
        });
    }

    ToolOutput {
        contents,
        is_error,
        metadata: None,
    }
}

fn push_resource(contents: &mut Vec<ToolOutputBlock>, resource: &ResourceContents) {
    match resource {
        ResourceContents::TextResourceContents { uri, text, .. } => {
            contents.push(ToolOutputBlock::Text {
                text: format!("[resource: {uri}]\n{text}"),
            });
        }
        ResourceContents::BlobResourceContents {
            uri,
            mime_type,
            blob,
            ..
        } => {
            if let Some(mime) = mime_type.as_deref().filter(|m| m.starts_with("image/")) {
                contents.push(ToolOutputBlock::Image {
                    url: format!("data:{mime};base64,{blob}"),
                    mime_type: Some(mime.to_string()),
                });
            } else {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(blob.as_bytes())
                    .map_or(blob.len(), |b| b.len());
                let mime = mime_type.as_deref().unwrap_or("application/octet-stream");
                contents.push(ToolOutputBlock::Text {
                    text: format!("[binary resource: {uri} ({mime}), {bytes} bytes]"),
                });
            }
        }
        _ => {}
    }
}

pub(crate) fn redact_tool_output(output: &mut ToolOutput, secrets: &[String]) {
    if !output.is_error || secrets.is_empty() {
        return;
    }
    for block in &mut output.contents {
        if let ToolOutputBlock::Text { text } = block {
            *text = super::config::redact_secrets(text, secrets);
        }
    }
}

pub(crate) fn resolve_working_dir(cwd: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

#[cfg(test)]
#[path = "tool_test.rs"]
mod tests;
