//! `McpTool` 代理、命名与 MCP 结果映射。

use std::path::Path;
use std::sync::{Arc, Weak};

use base64::Engine as _;
use rmcp::model::{ContentBlock, ResourceContents, ServerResult, Tool as RmcpTool};
use serde_json::Value;

use super::config::{
    namespace_name, sanitize_segment, server_ns_prefix, short_hash8, McpServerConfig,
};
use super::manager::McpManager;
use crate::permission::Level;
use crate::tools::{Tool, ToolExecCtx, ToolExposure, ToolNamespace};
use crate::types::{Result, ToolOutput, ToolOutputBlock};

pub(crate) const MAX_TOOL_NAME_LEN: usize = 64;

/// 生成稳定的 yomi MCP 工具名（≤64 字节，字符集 `[A-Za-z0-9_-]`，前缀恒为 `{namespace}__`）。
pub(crate) fn mcp_tool_name(server_name: &str, raw_tool_name: &str) -> String {
    let ns = server_ns_prefix(server_name);
    let t = sanitize_segment(raw_tool_name);
    let clean_t = !t.is_empty() && t == raw_tool_name && !t.contains("__");
    let prefix_len = ns.len() + 2;
    if clean_t && prefix_len + t.len() <= MAX_TOOL_NAME_LEN {
        return format!("{ns}__{t}");
    }
    let hash8 = short_hash8(&format!("{server_name}\0{raw_tool_name}"));
    // "_hash8" 后缀 9 字节；ns ≤ 46 字节使 budget ≥ 16，t_budget ≥ 7。
    let budget = MAX_TOOL_NAME_LEN.saturating_sub(prefix_len);
    let t_budget = budget.saturating_sub(9).max(1);
    let t_base = if t.is_empty() {
        "_"
    } else {
        &t[..t.len().min(t_budget)]
    };
    format!("{ns}__{t_base}_{hash8}")
}

pub struct McpTool {
    manager: Weak<McpManager>,
    server_name: String,
    raw_tool_name: String,
    yomi_name: String,
    description: String,
    schema: Value,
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
            .field("exposure", &self.exposure())
            .field("level", &self.level())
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
        let server_name = cfg.name.as_str();
        let raw_tool_name = raw.name.as_ref();
        let description = raw
            .description
            .as_deref()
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
            schema: normalize_mcp_schema(&Value::Object(raw.input_schema.as_ref().clone())),
            level: cfg.level,
            namespace: ToolNamespace {
                name: namespace_name(server_name),
                description: Some(namespace_desc.to_string()),
            },
        })
    }

    pub(crate) fn is_declarable_schema(&self) -> bool {
        crate::tools::exposure::is_input_schema_declarable(&self.schema)
    }
}

pub(crate) fn normalize_mcp_schema(raw: &Value) -> Value {
    let mut map = raw.as_object().cloned().unwrap_or_default();
    map.insert("type".to_string(), Value::String("object".to_string()));
    if !map.get("properties").is_some_and(Value::is_object) {
        map.insert("properties".to_string(), Value::Object(Default::default()));
    }
    Value::Object(map)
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
        self.manager
            .upgrade()
            .and_then(|mgr| mgr.level_for_server(&self.server_name))
            .or(Some(self.level))
    }

    fn exposure(&self) -> ToolExposure {
        self.manager
            .upgrade()
            .filter(|mgr| mgr.has_catalog_tool(&self.server_name, &self.yomi_name))
            .and_then(|mgr| mgr.exposure_for_server(&self.server_name))
            .unwrap_or(ToolExposure::Hidden)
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

const MAX_TOOL_IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

fn approx_decoded_len(b64: &str) -> usize {
    let pad = if b64.ends_with("==") {
        2
    } else {
        usize::from(b64.ends_with('='))
    };
    b64.len().saturating_sub(pad) * 3 / 4
}

fn image_text(text: String) -> ToolOutputBlock {
    ToolOutputBlock::Text { text }
}

async fn map_validated_image(
    b64: &str,
    declared_mime: &str,
    image_count: &mut usize,
) -> ToolOutputBlock {
    // 先查数量上限再解码，避免超限图片白费解码开销。
    if *image_count >= crate::utils::image_marker::MAX_IMAGES_PER_RESULT {
        return image_text(format!(
            "[Image omitted: per-result image limit of {} reached]",
            crate::utils::image_marker::MAX_IMAGES_PER_RESULT
        ));
    }
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return image_text(format!(
            "[Image unavailable: {declared_mime}, invalid base64]"
        ));
    };
    if u64::try_from(bytes.len()).map_or(true, |len| len > crate::utils::image::MAX_IMAGE_SIZE) {
        return image_text(format!(
            "[Image unavailable: {declared_mime}, image too large]"
        ));
    }
    let sniffed = crate::utils::image::detect_mime_type(&bytes);
    if !MAX_TOOL_IMAGE_MIMES.contains(&declared_mime) || sniffed != Some(declared_mime) {
        return image_text(format!(
            "[Image unavailable: {declared_mime}, unsupported image format]"
        ));
    }
    match crate::utils::image::bytes_to_data_url_async(bytes).await {
        Ok(url) => {
            *image_count += 1;
            ToolOutputBlock::Image {
                url,
                mime_type: sniffed.map(str::to_string),
            }
        }
        Err(_) => image_text(format!(
            "[Image unavailable: {declared_mime}, invalid or corrupted image data]"
        )),
    }
}

pub(crate) async fn map_call_tool_result(result: ServerResult) -> ToolOutput {
    let ServerResult::CallToolResult(res) = result else {
        return ToolOutput::error(
            "MCP server returned an unsupported result type (tasks/elicitation/sampling are not supported)",
        );
    };

    let is_error = res.is_error.unwrap_or(false);
    let mut contents = Vec::new();
    let mut image_count = 0usize;
    // 只把真实文本正文算作 text，占位说明不抑制 structuredContent 兜底。
    let mut has_real_text = false;
    for block in res.content {
        match block {
            ContentBlock::Text(t) if !t.text.is_empty() => {
                has_real_text = true;
                contents.push(ToolOutputBlock::Text { text: t.text });
            }
            ContentBlock::Image(img) => {
                contents
                    .push(map_validated_image(&img.data, &img.mime_type, &mut image_count).await);
            }
            ContentBlock::Audio(audio) => {
                contents.push(ToolOutputBlock::Text {
                    text: format!(
                        "[audio omitted: {}, {} bytes]",
                        audio.mime_type,
                        approx_decoded_len(&audio.data)
                    ),
                });
            }
            ContentBlock::Resource(embedded) => match &embedded.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => {
                    if !text.is_empty() {
                        has_real_text = true;
                    }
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
                        contents.push(map_validated_image(blob, mime, &mut image_count).await);
                    } else {
                        let mime = mime_type.as_deref().unwrap_or("application/octet-stream");
                        contents.push(ToolOutputBlock::Text {
                            text: format!(
                                "[binary resource: {uri} ({mime}), {} bytes]",
                                approx_decoded_len(blob)
                            ),
                        });
                    }
                }
                _ => {}
            },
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

    if !has_real_text {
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

pub(crate) fn redact_tool_output(output: &mut ToolOutput, secrets: &[String]) {
    if !output.is_error {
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
