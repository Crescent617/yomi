use crate::event::ToolEvent;
use crate::tools::helper::truncate::{truncate_keep_edges, TRUNCATION_MESSAGE};
use crate::tools::{Tool, ToolExecCtx, READ_TOOL_NAME, SHELL_TOOL_NAME};
use crate::types::{ContentBlock, Message, MessageId, Role, ToolOutput};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The result of executing a single tool call, ready to emit and persist.
pub struct ToolExecutionResult {
    pub tool_call_id: String,
    pub message_id: MessageId,
    pub message: Message,
    pub event: ToolEvent,
    /// Generic output exceeded `max_tool_output_length` and was truncated
    /// (`read`/`shell` self-truncate and are not flagged).
    pub truncated: bool,
    /// Spill file holding the full output when `truncated` and the write succeeded.
    pub spill_path: Option<PathBuf>,
}

/// Check if a tool handles its own truncation.
fn tool_handles_truncation(tool_name: &str) -> bool {
    tool_name == READ_TOOL_NAME || tool_name == SHELL_TOOL_NAME
}

/// Whether generic output exceeds `max_len` without allocating the full text.
pub fn generic_output_exceeds_limit(tool_name: &str, output: &ToolOutput, max_len: usize) -> bool {
    if tool_handles_truncation(tool_name) {
        return false;
    }
    let len = if output.success() {
        output
            .contents
            .iter()
            .map(|block| match block {
                crate::types::ToolOutputBlock::Text { text } => text.len(),
                crate::types::ToolOutputBlock::Image { .. } => 0,
            })
            .sum()
    } else {
        "Error: ".len() + output.error_text().len()
    };
    len > max_len
}

/// Root directory of spilled tool outputs (`<data_dir>/run/tool_outputs/`), shared with session GC.
pub(crate) fn tool_outputs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("run").join("tool_outputs")
}

/// Spill oversized output before truncation via `<name>.tmp` + atomic rename.
/// Returns `None` on write failure so the caller falls back to lossy truncation
/// without exposing a partial file.
pub async fn spill_tool_output(
    data_dir: &Path,
    session_id: &str,
    call_id: &str,
    message_id: &MessageId,
    full_text: &str,
) -> Option<PathBuf> {
    let dir = tool_outputs_dir(data_dir).join(sanitize_path_component(session_id, 128));
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        tracing::warn!(
            "Failed to create tool output spill dir {}: {e}",
            dir.display()
        );
        return None;
    }
    let path = dir.join(spill_file_name(call_id, message_id));
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = PathBuf::from(tmp_name);
    // 0600: spilled output can carry sensitive content.
    let write_result = match crate::utils::spawn::open_log_file(&tmp_path).await {
        Ok(mut file) => {
            use tokio::io::AsyncWriteExt as _;
            match file.write_all(full_text.as_bytes()).await {
                Ok(()) => tokio::fs::rename(&tmp_path, &path).await,
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    if let Err(e) = write_result {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        tracing::warn!("Failed to spill tool output to {}: {e}", path.display());
        return None;
    }
    Some(path)
}

fn spill_file_name(call_id: &str, message_id: &MessageId) -> String {
    // Unique `message_id` suffix keeps repeated provider `call_id`s from overwriting.
    format!(
        "{}-{}.txt",
        sanitize_path_component(call_id, 96),
        sanitize_path_component(message_id.as_str(), 128)
    )
}

/// Sanitize an ID into a single filename component capped at `max` ASCII chars.
pub(crate) fn sanitize_path_component(raw: &str, max: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(max)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

/// Truncate tool output blocks, skipping tools that manage truncation themselves.
/// Generic text blocks are combined and truncated once against the total budget
/// (attaching `Full output:` when spilled), keeping image blocks in place.
fn truncate_blocks(
    blocks: &[crate::types::ToolOutputBlock],
    tool_name: &str,
    max_len: usize,
    spill_path: Option<&Path>,
) -> Vec<crate::types::ToolOutputBlock> {
    if tool_handles_truncation(tool_name) {
        return blocks.to_vec();
    }
    let notice = spill_path.map_or_else(
        || TRUNCATION_MESSAGE.to_string(),
        |path| {
            format!(
                "\n\n[Output truncated due to limit. Full output: {}]",
                path.display()
            )
        },
    );
    let text = truncate_keep_edges(&content_blocks_to_text(blocks), max_len, &notice);
    let mut out = Vec::with_capacity(blocks.len());
    let mut text_emitted = false;
    for block in blocks {
        match block {
            crate::types::ToolOutputBlock::Text { .. } => {
                if !text_emitted {
                    out.push(crate::types::ToolOutputBlock::Text { text: text.clone() });
                    text_emitted = true;
                }
            }
            image @ crate::types::ToolOutputBlock::Image { .. } => out.push(image.clone()),
        }
    }
    out
}

/// Convert `ToolOutputBlock`s to `ContentBlock`s for the message.
/// Image blocks are NOT normalized here — this builder is sync and
/// recompression needs the blocking pool; the real-execution call site
/// in `tool_exec` normalizes via `utils::image::normalize_image_blocks`
/// (error outputs carry no images and skip it).
fn to_content_blocks(blocks: &[crate::types::ToolOutputBlock]) -> Vec<ContentBlock> {
    blocks
        .iter()
        .map(|block| match block {
            crate::types::ToolOutputBlock::Text { text } => {
                ContentBlock::Text { text: text.clone() }
            }
            crate::types::ToolOutputBlock::Image { url, mime_type: _ } => ContentBlock::ImageUrl {
                image_url: crate::types::ImageUrl {
                    url: url.clone(),
                    detail: None,
                },
            },
        })
        .collect()
}

/// Build the `ToolEvent::End` + `Role::Tool` message pair from a raw `ToolOutput`,
/// applying head+tail truncation and attaching `Full output:` when spilled.
pub fn build_tool_result(
    call_id: &str,
    tool_name: &str,
    output: &ToolOutput,
    elapsed_ms: u64,
    message_id: MessageId,
    max_tool_output_length: usize,
    spill_path: Option<&Path>,
) -> (ToolEvent, Message) {
    let (blocks, content, is_error) = if output.success() {
        let truncated = truncate_blocks(
            &output.contents,
            tool_name,
            max_tool_output_length,
            spill_path,
        );
        let content = to_content_blocks(&truncated);
        (truncated, content, false)
    } else {
        // `read`/`shell` format errors (including footers such as
        // `Log file: <path>`) within `max_tool_output_length` themselves;
        // prepending `Error: ` must not head-truncate that footer away.
        let full_err = full_output_text(output);
        let text = if tool_handles_truncation(tool_name) {
            full_err
        } else if let Some(path) = spill_path {
            let notice = format!(
                "\n\n[Output truncated due to limit. Full output: {}]",
                path.display()
            );
            truncate_keep_edges(&full_err, max_tool_output_length, &notice)
        } else {
            truncate_keep_edges(&full_err, max_tool_output_length, TRUNCATION_MESSAGE)
        };
        let blocks = vec![crate::types::ToolOutputBlock::Text { text: text.clone() }];
        let content = vec![ContentBlock::Text { text }];
        (blocks, content, true)
    };

    let event = ToolEvent::End {
        message_id: message_id.clone(),
        tool_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        content_blocks: blocks,
        elapsed_ms,
        is_error,
    };

    let message = Message {
        id: message_id,
        role: Role::Tool,
        content,
        tool_call_id: Some(call_id.to_string()),
        ..Default::default()
    };

    (event, message)
}

/// Error text for synthesized cancelled tool results. Neutral on the
/// cancel origin — user interrupt, daemon shutdown and respawn-side
/// close-out all flow through here; `build_tool_result` prepends
/// "Error: ".
pub const CANCELLED_TOOL_OUTPUT_TEXT: &str = "Tool execution cancelled";

/// Build the `End` event + persisted message pair for a cancelled tool
/// call: an error `ToolOutput` plus a metadata flag so transcripts and
/// UIs can tell a cancellation apart from a genuine tool error. Single
/// source for both the abort site (`tool_exec`) and the respawn-side
/// close-out (`MessageBuffer::close_dangling_tool_batches`).
pub fn build_cancelled_result(
    call_id: &str,
    tool_name: &str,
    message_id: MessageId,
    max_tool_output_length: usize,
) -> (ToolEvent, Message) {
    let output = ToolOutput::error(CANCELLED_TOOL_OUTPUT_TEXT);
    let (event, mut message) = build_tool_result(
        call_id,
        tool_name,
        &output,
        0,
        message_id,
        max_tool_output_length,
        None,
    );
    message.metadata = Some(std::collections::HashMap::from([(
        crate::types::TOOL_CANCELLED_META_KEY.to_string(),
        "true".to_string(),
    )]));
    (event, message)
}

/// Log a completed tool result.
pub fn log_tool_result(result: &ToolExecutionResult) {
    if let ToolEvent::End {
        elapsed_ms,
        is_error,
        content_blocks,
        ..
    } = &result.event
    {
        if *is_error {
            let text = content_blocks_to_text(content_blocks);
            tracing::warn!(
                "Tool {} failed in {}ms: {}",
                result.tool_call_id,
                elapsed_ms,
                text
            );
        } else {
            tracing::debug!("Tool {} completed in {}ms", result.tool_call_id, elapsed_ms);
        }
    }
}

/// Model-facing plain text of a tool output (also written verbatim to spill files).
pub(crate) fn full_output_text(output: &ToolOutput) -> String {
    if output.success() {
        content_blocks_to_text(&output.contents)
    } else {
        format!("Error: {}", output.error_text())
    }
}

/// Extract plain text from tool output blocks (for logging).
fn content_blocks_to_text(blocks: &[crate::types::ToolOutputBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            crate::types::ToolOutputBlock::Text { text } => Some(text.as_str()),
            crate::types::ToolOutputBlock::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .concat()
}

/// Execute a single tool and return its raw output.
/// This is the pure execution primitive — no emit or persistence.
pub async fn execute_single_tool(
    tool: Arc<dyn Tool>,
    arguments: serde_json::Value,
    ctx: ToolExecCtx<'_>,
) -> ToolOutput {
    match tool.exec(arguments, ctx).await {
        Ok(output) => output,
        Err(e) => ToolOutput::error(format!("Tool execution error: {e}")),
    }
}

#[cfg(test)]
#[path = "executor_test.rs"]
mod tests;
