//! Shared stream collection logic for Agent
//!
//! This module provides common functionality for collecting model stream output,
//! handling thinking content, text chunks, tool calls, and token usage.

use crate::event::ContentChunk;
use crate::types::{ContentBlock, FinishReason, ToolCall};

/// Interval (estimated tokens) at which streaming tool-call arguments emit a
/// progress summary. Large arguments (e.g. big file writes) otherwise stream
/// for a long time without leaving any trace in the logs.
const TOOL_CALL_SUMMARY_TOKEN_INTERVAL: usize = 4_096;

/// Max chars kept for the head/tail argument snippets in the summary.
const TOOL_CALL_SUMMARY_SNIPPET_CHARS: usize = 80;

/// Hard cap on JSON keys in one streaming tool call's arguments, at any
/// depth. Legitimate tool schemas have a handful; degenerate model output
/// repeats `"keyN":false` thousands of times and would otherwise stream
/// until `MaxTokens` — minutes of stall before the partial call is dropped.
/// 500 keys of garbage is still only ~15KB (~4K tokens), so the abort lands
/// within seconds.
///
/// Tradeoff: all built-in tools take flat args (a few string fields), but an
/// MCP tool legitimately passing an array of objects can exceed the cap
/// (e.g. 250 records x 2 fields). Such a call is aborted mid-stream and
/// retried via auto-continue — wasted round-trips, never corruption; the
/// `KEY_CAP_STREAK_LIMIT` guard caps the total damage. Raise the cap or
/// exempt specific tools here if that ever becomes real.
const TOOL_CALL_MAX_JSON_KEYS: usize = 500;

/// Accumulator for one streaming tool call's argument deltas.
#[derive(Debug)]
struct ToolCallDeltaTracker {
    id: String,
    name: String,
    /// Accumulated argument bytes; estimated tokens = bytes / 4.
    bytes: usize,
    /// Head snippet of the arguments (identifies what the call targets).
    head: String,
    /// Tail snippet of the arguments (shows what is being written now).
    tail: String,
    /// Next estimated-token threshold that triggers a summary.
    next_threshold: usize,
    /// Counts JSON keys in the streamed args; degenerate output trips the cap.
    key_scanner: crate::utils::json_key_scanner::JsonKeyScanner,
    /// Set once the JSON key cap is exceeded; the caller aborts the stream
    /// instead of waiting for `MaxTokens`.
    key_limit_hit: bool,
}

impl ToolCallDeltaTracker {
    fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            bytes: 0,
            head: String::new(),
            tail: String::new(),
            next_threshold: TOOL_CALL_SUMMARY_TOKEN_INTERVAL,
            key_scanner: crate::utils::json_key_scanner::JsonKeyScanner::new(),
            key_limit_hit: false,
        }
    }
}

/// Result of collecting stream output
#[derive(Debug, Default)]
pub struct StreamCollectionResult {
    pub content_blocks: Vec<ContentBlock>,
    pub tool_calls: Vec<ToolCall>,
    /// Token usage
    pub token_usage: Option<crate::provider::TokenUsage>,
    /// API response ID (e.g., "chatcmpl-xxx" or "`msg_xxx`")
    pub response_id: Option<String>,
    /// Finish/stop reason (normalized across providers)
    pub finish_reason: Option<FinishReason>,
    /// Set when the stream was aborted early because a streaming tool call's
    /// arguments exceeded the JSON key cap (degenerate output).
    pub key_cap_aborted: bool,
}

impl StreamCollectionResult {
    /// Whether this result carries payload worth persisting as an assistant
    /// message. Only content blocks or tool calls make a message — metadata
    /// alone (usage / response id / finish reason) must not: an empty
    /// assistant message replayed to strict gateways fails every subsequent
    /// request ("assistant must not be empty"), permanently poisoning the
    /// session.
    pub(crate) fn has_persistable_payload(&self) -> bool {
        !self.content_blocks.is_empty() || !self.tool_calls.is_empty()
    }
}

/// Internal state for stream collection
#[derive(Default)]
pub struct StreamCollectorState {
    current_text: String,
    current_thinking: String,
    thinking_signature: Option<String>,
    has_redacted_thinking: bool,
    pending_tool_calls: Vec<ToolCall>,
    /// Token usage
    token_usage: Option<crate::provider::TokenUsage>,
    /// API response ID
    response_id: Option<String>,
    /// Finish/stop reason
    finish_reason: Option<FinishReason>,
    /// Accumulator for the tool call currently streaming. Deltas for one
    /// call arrive contiguously, so a new tool call id replaces this state.
    tool_call_delta: Option<ToolCallDeltaTracker>,
    /// Set by the key-cap abort path in `collect_stream_output`.
    key_cap_aborted: bool,
}

impl StreamCollectorState {
    /// Handle a content chunk, updating internal state
    pub(crate) fn handle_chunk(&mut self, chunk: &ContentChunk) {
        match chunk {
            ContentChunk::Text(text) => {
                self.current_text.push_str(text);
            }
            ContentChunk::Thinking {
                thinking,
                signature,
            } => {
                self.current_thinking.push_str(thinking);
                if signature.is_some() {
                    self.thinking_signature.clone_from(signature);
                }
            }
            ContentChunk::RedactedThinking => {
                self.has_redacted_thinking = true;
            }
        }
    }

    pub(crate) fn handle_tool_call(&mut self, request: crate::provider::ToolCallRequest) {
        self.pending_tool_calls.push(ToolCall {
            id: request.id,
            name: request.name,
            arguments: request.arguments,
            signature: request.signature,
        });
    }

    /// Accumulate a streaming tool-call argument delta. Returns a summary
    /// string each time the accumulated size crosses another
    /// [`TOOL_CALL_SUMMARY_TOKEN_INTERVAL`] estimated-token boundary.
    pub(crate) fn handle_tool_call_delta(
        &mut self,
        id: &str,
        name: &str,
        delta: &str,
    ) -> Option<String> {
        let tracker = self
            .tool_call_delta
            .get_or_insert_with(|| ToolCallDeltaTracker::new(id, name));
        if tracker.id != id {
            *tracker = ToolCallDeltaTracker::new(id, name);
        }
        // The name chunk may arrive after the first args delta (providers
        // emit an empty name until then); fill it in once known.
        if tracker.name.is_empty() && !name.is_empty() {
            name.clone_into(&mut tracker.name);
        }
        tracker.bytes += delta.len();

        // Degenerate output trips the key cap quickly; the caller aborts the
        // stream instead of waiting for MaxTokens to truncate it.
        if !tracker.key_limit_hit
            && tracker
                .key_scanner
                .process(delta.as_bytes(), TOOL_CALL_MAX_JSON_KEYS)
        {
            tracker.key_limit_hit = true;
        }

        // Grow the head snippet up to the cap (first deltas may be empty).
        let head_len = tracker.head.chars().count();
        if head_len < TOOL_CALL_SUMMARY_SNIPPET_CHARS {
            tracker.head.extend(
                delta
                    .chars()
                    .take(TOOL_CALL_SUMMARY_SNIPPET_CHARS - head_len),
            );
        }

        // Keep only the tail of the stream, trimmed at a char boundary.
        tracker.tail.push_str(delta);
        let tail_len = tracker.tail.chars().count();
        if tail_len > TOOL_CALL_SUMMARY_SNIPPET_CHARS {
            let skip = tail_len - TOOL_CALL_SUMMARY_SNIPPET_CHARS;
            if let Some((idx, _)) = tracker.tail.char_indices().nth(skip) {
                tracker.tail.drain(..idx);
            }
        }

        // 4 bytes ≈ 1 token, same heuristic as `utils::tokens::estimate_tokens`.
        let tokens = tracker.bytes / 4;
        if tokens < tracker.next_threshold {
            return None;
        }
        // Advance past the current token count so one huge delta logs once.
        tracker.next_threshold = tokens / TOOL_CALL_SUMMARY_TOKEN_INTERVAL
            * TOOL_CALL_SUMMARY_TOKEN_INTERVAL
            + TOOL_CALL_SUMMARY_TOKEN_INTERVAL;
        // Debug-format the snippets to keep the summary on a single line.
        Some(format!(
            "tool call `{}` ({id}) streaming: {} tokens accumulated, args head: {:?}, tail: {:?}",
            tracker.name,
            crate::utils::tokens::format_estimated_tokens(tokens),
            tracker.head,
            tracker.tail
        ))
    }

    /// Whether the currently streaming tool call exceeded the JSON key cap
    /// (degenerate argument output). The caller should abort the stream.
    pub(crate) fn tool_call_key_limit_hit(&self) -> bool {
        self.tool_call_delta
            .as_ref()
            .is_some_and(|tracker| tracker.key_limit_hit)
    }

    pub(crate) fn finish_reason(&self) -> Option<FinishReason> {
        self.finish_reason
    }

    /// Mark the stream as aborted by the key-cap guard (degenerate tool
    /// arguments); surfaced on the built result.
    pub(crate) fn mark_key_cap_abort(&mut self) {
        self.key_cap_aborted = true;
    }

    pub(crate) fn handle_token_usage(&mut self, usage: crate::provider::TokenUsage) {
        self.token_usage = Some(usage);
    }

    pub(crate) fn handle_response_meta(
        &mut self,
        response_id: Option<String>,
        finish_reason: Option<FinishReason>,
    ) {
        // Merge, never clobber: providers emit meta once at the end with
        // both fields, but an early abort (e.g. key-cap detection) sets only
        // finish_reason and must not wipe a response id already received.
        if response_id.is_some() {
            self.response_id = response_id;
        }
        if finish_reason.is_some() {
            self.finish_reason = finish_reason;
        }
    }

    /// Build content blocks, tool calls, and token usage from collected state
    pub(crate) fn build_result(self) -> StreamCollectionResult {
        let mut content_blocks = Vec::new();

        // Add redacted thinking if present (before regular thinking)
        if self.has_redacted_thinking {
            content_blocks.push(ContentBlock::RedactedThinking {
                data: String::new(),
            });
        }

        // Add thinking content first (if present)
        if !self.current_thinking.is_empty() {
            content_blocks.push(ContentBlock::Thinking {
                thinking: self.current_thinking,
                signature: self.thinking_signature,
            });
        }

        // Add text content
        if !self.current_text.is_empty() {
            content_blocks.push(ContentBlock::Text {
                text: self.current_text,
            });
        }

        StreamCollectionResult {
            content_blocks,
            tool_calls: self.pending_tool_calls,
            token_usage: self.token_usage,
            response_id: self.response_id,
            finish_reason: self.finish_reason,
            key_cap_aborted: self.key_cap_aborted,
        }
    }
}

#[cfg(test)]
#[path = "stream_collector_test.rs"]
mod tests;
