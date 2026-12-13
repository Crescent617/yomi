//! Context compression for managing long conversations
//!
//! Implements two strategies:
//! 1. Micro-compaction: Clear old tool result content (fast, no API call)
//! 2. Full summarization: Use API to generate conversation summary

use crate::provider::{ModelConfig, ModelStreamItem, Provider, CONTEXT_SAFETY_BUFFER_TOKENS};
use crate::types::{ContentBlock, FinishReason, Message, Role};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Default threshold ratio to trigger compaction (90% of context window)
pub const DEFAULT_THRESHOLD_RATIO: f32 = 0.9;
/// Default number of context-window tokens to keep available before compaction.
pub const DEFAULT_COMPACTION_REMAINING_TOKENS: u32 = 25_600; // ~25k
/// Default context window size
pub const DEFAULT_CONTEXT_WINDOW: u32 = 204_800; // 200k

/// Number of recent steps when do full compaction
const KEEP_RECENT_MESSAGES: usize = 0;
/// Number of recent messages whose tool results survive micro-compaction
const KEEP_RECENT_TOOL_RESULTS: usize = 5;
/// Max tokens for summary generation
const SUMMARY_MAX_TOKENS: u32 = 10_240; // 8k tokens for summary
/// Minimum useful summary output reserved before compaction is triggered.
const MIN_SUMMARY_OUTPUT_TOKENS: u32 = 2_048;
/// Maximum retries after a provider reports that the summary input is too large.
const MAX_CONTEXT_OVERFLOW_RETRIES: usize = 3;
/// Fraction of the oldest conversation rounds removed for each overflow retry.
const CONTEXT_OVERFLOW_TRIM_PERCENT: usize = 20;
/// Summary prompt for full compaction
const SUMMARY_PROMPT: &str = include_str!("summary_prompt.txt");
/// Appended to the summary prompt on overflow retries after trimming history.
const TRUNCATED_HISTORY_NOTE: &str = "\n\n[Note: The oldest portion of the conversation was truncated to fit the context window. Do not infer or reconstruct the missing beginning; summarize only from the available history.]";
/// Maximum number of recently loaded skills / modified files listed in the handoff.
const MAX_RECOVERY_ITEMS: usize = 10;

/// Deterministic handoff hints extracted from history so post-compaction
/// recovery does not rely on the summarizer remembering them.
#[derive(Debug, Default, PartialEq, Eq)]
struct RecoveryContext {
    skills: Vec<String>,
    files: Vec<String>,
}

impl RecoveryContext {
    /// Collect recently loaded skills and modified files (most recent first).
    /// Only calls with a matching successful tool result in the same batch
    /// are included, so rejected writes and dangling calls never enter the
    /// handoff list.
    fn extract(messages: &[Arc<Message>]) -> Self {
        let mut skills = Vec::new();
        let mut files = Vec::new();
        for (idx, message) in messages.iter().enumerate().rev() {
            if message.role != Role::Assistant {
                continue;
            }
            let Some(calls) = &message.tool_calls else {
                continue;
            };
            // Callers pass sanitized history, where a valid tool-call batch
            // is immediately followed by its results. Match within this
            // batch so a `call_id` reused in a later turn is not excluded
            // by an earlier turn's failure.
            let batch_end = (idx + 1 + calls.len()).min(messages.len());
            let results = &messages[idx + 1..batch_end];
            for call in calls.iter().rev() {
                let succeeded = results.iter().any(|result| {
                    result.role == Role::Tool
                        && result.tool_call_id.as_deref() == Some(call.id.as_str())
                        && !result.text_content().starts_with("Error: ")
                });
                if !succeeded {
                    continue;
                }
                match call.name.as_str() {
                    "skill" => {
                        // Removed `skill` tool (pre-removal transcripts only);
                        // skills now load via `read` on `*SKILL.md`.
                        let target = call.arguments["path"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| call.arguments["name"].as_str().filter(|s| !s.is_empty()));
                        if let Some(target) = target {
                            push_unique_capped(&mut skills, target.to_string());
                        }
                    }
                    "read" => {
                        // yomi loads skills by reading SKILL.md from the
                        // `# Skills` index.
                        if let Some(label) = call.arguments["path"]
                            .as_str()
                            .and_then(skill_label_from_read)
                        {
                            push_unique_capped(&mut skills, label);
                        }
                    }
                    "edit" => {
                        if let Some(path) =
                            call.arguments["path"].as_str().filter(|s| !s.is_empty())
                        {
                            push_unique_capped(&mut files, path.to_string());
                        }
                    }
                    "write" => {
                        if let Some(path) = call.arguments["file_path"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                        {
                            push_unique_capped(&mut files, path.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        Self { skills, files }
    }

    fn append_handoff(&self, out: &mut String) {
        if !self.skills.is_empty() {
            out.push_str(
                "\n\nPreviously loaded skills (re-read SKILL.md at the given path or its `# Skills` index entry if still relevant): ",
            );
            out.push_str(
                &self
                    .skills
                    .iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        if !self.files.is_empty() {
            out.push_str("\n\nRecently modified files (re-read before editing): ");
            out.push_str(
                &self
                    .files
                    .iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
    }
}

/// Label a `read` of `*SKILL.md` as `<dir-name> (<path>)` so the handoff
/// carries both the index name and a directly readable path (nested suite
/// skills are not listed in `# Skills`). Non-skill reads return `None`.
fn skill_label_from_read(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    if !p
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.ends_with(crate::skill::SKILL_FILENAME))
    {
        return None;
    }
    match p
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|s| s.to_str())
    {
        Some(dir) => Some(format!("{dir} ({path})")),
        None => Some(path.to_string()),
    }
}

fn push_unique_capped(items: &mut Vec<String>, item: String) {
    let item = item.replace(['\r', '\n'], " ");
    if items.len() < MAX_RECOVERY_ITEMS && !items.contains(&item) {
        items.push(item);
    }
}

/// Compaction result containing compacted messages and token usage
#[derive(Debug, Clone)]
pub struct CompactionResult {
    pub messages: Vec<Arc<Message>>,
    pub token_usage: crate::provider::TokenUsage,
}

impl CompactionResult {
    /// Create a new compaction result
    pub fn new(messages: Vec<Arc<Message>>, token_usage: crate::provider::TokenUsage) -> Self {
        Self {
            messages,
            token_usage,
        }
    }
}

/// Errors that can occur during compaction
#[derive(Debug, thiserror::Error)]
pub enum CompactionError {
    #[error("Compaction was cancelled")]
    Cancelled,
    #[error("Context overflow: {0}")]
    ContextOverflow(String),
    #[error("API error: {0}")]
    Api(String),
}

impl CompactionError {
    fn is_context_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(_))
    }
}

impl From<crate::provider::ProviderError> for CompactionError {
    fn from(error: crate::provider::ProviderError) -> Self {
        if error.is_context_overflow() {
            Self::ContextOverflow(error.to_string())
        } else {
            Self::Api(error.to_string())
        }
    }
}

fn clear_stale_token_usage(messages: &mut [Arc<Message>]) {
    for message in messages {
        if message.token_usage.is_some() {
            Arc::make_mut(message).token_usage = None;
        }
    }
}

fn trim_oldest_context_rounds(messages: &[Arc<Message>]) -> Option<Vec<Arc<Message>>> {
    let mut system = Vec::new();
    let mut rounds: Vec<Vec<Arc<Message>>> = Vec::new();
    for message in messages {
        if message.role == Role::System {
            system.push(Arc::clone(message));
        } else if message.role == Role::User || rounds.is_empty() {
            rounds.push(vec![Arc::clone(message)]);
        } else {
            rounds
                .last_mut()
                .expect("round exists")
                .push(Arc::clone(message));
        }
    }

    if rounds.len() <= 1 {
        return None;
    }
    let drop_count = (rounds.len() * CONTEXT_OVERFLOW_TRIM_PERCENT / 100).max(1);
    let keep_from = drop_count.min(rounds.len() - 1);
    let mut trimmed = system;
    trimmed.extend(rounds.into_iter().skip(keep_from).flatten());
    clear_stale_token_usage(&mut trimmed);

    let first_non_system = trimmed.iter().find(|message| message.role != Role::System);
    if first_non_system.is_some_and(|message| message.role != Role::User) {
        trimmed.insert(
            trimmed
                .iter()
                .position(|message| message.role != Role::System)
                .unwrap_or(trimmed.len()),
            Arc::new(Message::user(
                "[Earlier conversation was truncated for compaction retry.]",
            )),
        );
    }
    Some(trimmed)
}

/// Compactor for managing conversation context
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Compactor {
    /// Whether client-side micro-compaction is enabled
    pub micro_compact_enabled: bool,
    /// Ratio (0.0–1.0) of the context window at which compaction is triggered
    pub threshold_ratio: f32,
    /// Number of recent messages to preserve during full compaction
    pub keep_recent_messages: usize,
    /// Number of recent messages whose tool results survive micro-compaction
    pub keep_recent_tool_results: usize,
    /// Max tokens for summary
    pub summary_max_tokens: u32,
}

impl Default for Compactor {
    fn default() -> Self {
        Self {
            micro_compact_enabled: false,
            threshold_ratio: DEFAULT_THRESHOLD_RATIO,
            keep_recent_messages: KEEP_RECENT_MESSAGES,
            keep_recent_tool_results: KEEP_RECENT_TOOL_RESULTS,
            summary_max_tokens: SUMMARY_MAX_TOKENS,
        }
    }
}

impl Compactor {
    /// Create a new compactor with custom settings
    pub const fn new(
        threshold_ratio: f32,
        keep_recent_messages: usize,
        keep_recent_tool_results: usize,
        summary_max_tokens: u32,
    ) -> Self {
        Self {
            micro_compact_enabled: false,
            threshold_ratio,
            keep_recent_messages,
            keep_recent_tool_results,
            summary_max_tokens,
        }
    }

    fn summary_reserve(&self) -> u32 {
        CONTEXT_SAFETY_BUFFER_TOKENS
            .saturating_add(crate::utils::tokens::estimate_tokens(SUMMARY_PROMPT) as u32)
            .saturating_add(MIN_SUMMARY_OUTPUT_TOKENS.min(self.summary_max_tokens))
    }

    /// The fixed remaining-token and summary reserves are applied only when the
    /// context window can fit them. Smaller windows retain the ratio policy and
    /// let request budgeting report insufficient context explicitly.
    #[allow(clippy::cast_precision_loss)]
    pub fn threshold(&self, context_window: u32) -> u32 {
        let ratio_threshold = (context_window as f32 * self.threshold_ratio) as u32;
        let remaining_tokens_threshold = context_window
            .checked_sub(DEFAULT_COMPACTION_REMAINING_TOKENS)
            .filter(|&threshold| threshold > 0)
            .unwrap_or(u32::MAX);
        let summary_threshold = context_window
            .checked_sub(self.summary_reserve())
            .filter(|&threshold| threshold > 0)
            .unwrap_or(u32::MAX);

        ratio_threshold
            .min(remaining_tokens_threshold)
            .min(summary_threshold)
    }

    /// Calculate total tokens from message history and, when no real assistant
    /// usage exists, the tool definitions that will be sent with the request.
    /// Actual API usage already includes tools and assistant completion, so never
    /// add either again when a validated baseline is available.
    pub fn calculate_tokens(
        messages: &[Arc<Message>],
        tools: &[Arc<crate::types::ToolDefinition>],
        _model_config: &ModelConfig,
    ) -> u32 {
        crate::utils::tokens::estimate_request_input_tokens(messages, tools)
    }

    /// Check whether compaction is needed using the exact provider-facing view.
    ///
    /// Internal metadata and incomplete tool groups are removed before token
    /// estimation, so callers do not need to duplicate request sanitization.
    /// The threshold is the earliest of the configured ratio, fixed remaining
    /// context reserve, and the reserve required for a usable summary request.
    pub fn should_compact(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<crate::types::ToolDefinition>],
        model_config: &ModelConfig,
    ) -> bool {
        let provider_messages = crate::agent::MessageBuffer::sanitized_model_messages(messages);
        let estimated_tokens = Self::calculate_tokens(&provider_messages, tools, model_config);
        let threshold = self.threshold(model_config.context_window);
        let should_compact = estimated_tokens >= threshold;
        if should_compact {
            tracing::info!(
                estimated_tokens,
                threshold,
                context_window = model_config.context_window,
                threshold_ratio = self.threshold_ratio,
                remaining_tokens_reserve = DEFAULT_COMPACTION_REMAINING_TOKENS,
                summary_reserve = self.summary_reserve(),
                "auto-compaction threshold reached"
            );
        }
        should_compact
    }

    /// Try micro-compaction: clear old tool results
    /// Returns `Some(new_messages)` if compaction was performed, None otherwise
    pub fn micro_compact(&self, messages: &[Arc<Message>]) -> Option<Vec<Arc<Message>>> {
        const CLEARED_MARKER: &str = "[Old tool result content cleared]";

        let keep_start = messages.len().saturating_sub(self.keep_recent_tool_results);
        if keep_start == 0 {
            return None;
        }

        let mut modified = false;
        let mut result = Vec::with_capacity(messages.len());

        for (idx, msg) in messages.iter().enumerate() {
            if idx < keep_start
                && msg.role == Role::Tool
                && msg.content.first().is_some_and(|c| {
                    if let ContentBlock::Text { text } = c {
                        text != CLEARED_MARKER
                    } else {
                        false
                    }
                })
            {
                // Need to clear this message
                let mut new_msg = (**msg).clone();
                new_msg.content = vec![ContentBlock::Text {
                    text: CLEARED_MARKER.to_string(),
                }];
                result.push(Arc::new(new_msg));
                modified = true;
            } else {
                result.push(Arc::clone(msg));
            }
        }

        if modified {
            clear_stale_token_usage(&mut result);
            Some(result)
        } else {
            None
        }
    }

    /// Perform full compaction: generate summary using API.
    ///
    /// Returns `CompactionResult` containing messages in order: [summary] + recent
    /// Note: System messages are NOT included in the returned result - they are
    /// recreated by the agent on session restore to avoid duplication.
    ///
    /// Supports cancellation via `cancel_token`.
    pub async fn full_compact(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<crate::types::ToolDefinition>],
        provider: Arc<dyn Provider>,
        model_config: &ModelConfig,
        cancel_token: Option<CancellationToken>,
    ) -> Result<CompactionResult, CompactionError> {
        // System messages stay in the summary request for prompt-cache sharing,
        // but are not returned because Agent::apply_compacted_messages preserves
        // the original system prompt separately.
        let non_system: Vec<_> = messages
            .iter()
            .filter(|message| !matches!(message.role, Role::System | Role::Internal))
            .cloned()
            .collect();

        if non_system.len() <= self.keep_recent_messages {
            return Ok(CompactionResult::new(
                non_system,
                crate::provider::TokenUsage::default(),
            ));
        }

        // Preserve complete assistant/tool batches in the recent suffix.
        let mut recent_start = non_system.len() - self.keep_recent_messages;
        if recent_start < non_system.len() && non_system[recent_start].role == Role::Tool {
            while recent_start > 0 && non_system[recent_start].role == Role::Tool {
                recent_start -= 1;
            }
            if non_system[recent_start].role != Role::Assistant {
                while recent_start < non_system.len() && non_system[recent_start].role == Role::Tool
                {
                    recent_start += 1;
                }
            }
        }
        let recent = non_system[recent_start..].to_vec();
        let mut summary_input = crate::agent::MessageBuffer::sanitized_model_messages(messages);
        // Extract before overflow trimming; sanitized batches exclude dangling calls.
        let recovery = RecoveryContext::extract(&summary_input);

        let mut overflow_retries = 0;
        let (summary_text, token_usage) = loop {
            // Overflow retries already broke the shared prompt-cache prefix, so
            // shed the tool definitions to leave more room for history.
            let attempt_tools: &[Arc<crate::types::ToolDefinition>] =
                if overflow_retries == 0 { tools } else { &[] };
            match generate_summary(
                &summary_input,
                attempt_tools,
                Arc::clone(&provider),
                model_config,
                self.summary_max_tokens,
                overflow_retries > 0,
                cancel_token.clone(),
            )
            .await
            {
                Ok(result) => break result,
                Err(error) if error.is_context_overflow() => {
                    if overflow_retries >= MAX_CONTEXT_OVERFLOW_RETRIES {
                        return Err(error);
                    }
                    let Some(trimmed) = trim_oldest_context_rounds(&summary_input) else {
                        return Err(error);
                    };
                    overflow_retries += 1;
                    tracing::warn!(
                        retry = overflow_retries,
                        previous_messages = summary_input.len(),
                        remaining_messages = trimmed.len(),
                        "summary input exceeded context window; trimming oldest context and retrying"
                    );
                    summary_input = trimmed;
                }
                Err(error) => return Err(error),
            }
        };

        // Store a continuation instruction with the durable summary so the next
        // normal turn resumes the unfinished task instead of acknowledging the
        // compaction event.
        let summary = Message::user(build_continuation_summary(&summary_text, &recovery));
        // Reconstruct: summary + recent (system_msgs NOT included)
        let mut result: Vec<Arc<Message>> =
            std::iter::once(Arc::new(summary)).chain(recent).collect();
        clear_stale_token_usage(&mut result);

        Ok(CompactionResult::new(result, token_usage))
    }

    /// Auto-compact: try micro first, then full if needed.
    ///
    /// Returns `Some(CompactionResult)` if compaction was performed, `None` otherwise.
    /// Supports cancellation via `cancel_token`.
    pub async fn auto_compact(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<crate::types::ToolDefinition>],
        provider: Arc<dyn Provider>,
        model_config: &ModelConfig,
        cancel_token: Option<CancellationToken>,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        if !self.should_compact(messages, tools, model_config) {
            return Ok(None);
        }

        // Client-side micro-compaction rewrites old tool results and therefore
        // breaks the stable message prefix needed for prompt-cache sharing.
        if self.micro_compact_enabled {
            // Try micro-compaction first
            if let Some(after_micro) = self.micro_compact(messages) {
                // Check if micro-compaction was sufficient
                if !self.should_compact(&after_micro, tools, model_config) {
                    return Ok(Some(CompactionResult::new(
                        after_micro,
                        crate::provider::TokenUsage::default(),
                    )));
                }
                // Need full compaction on top of micro results
                return self
                    .full_compact(
                        &after_micro,
                        tools,
                        Arc::clone(&provider),
                        model_config,
                        cancel_token,
                    )
                    .await
                    .map(Some);
            }
        }

        // Cache-first path: summarize the unmodified history so the request
        // can reuse the normal agent prompt prefix.
        self.full_compact(
            messages,
            tools,
            Arc::clone(&provider),
            model_config,
            cancel_token,
        )
        .await
        .map(Some)
    }
}

/// Generate summary using API call.
/// Returns (summary, `token_usage`) or Err if cancelled or API fails.
#[allow(clippy::semicolon_if_nothing_returned)]
async fn generate_summary(
    messages: &[Arc<Message>],
    tools: &[Arc<crate::types::ToolDefinition>],
    provider: Arc<dyn Provider>,
    model_config: &ModelConfig,
    summary_max_tokens: u32,
    history_truncated: bool,
    cancel_token: Option<CancellationToken>,
) -> Result<(String, crate::provider::TokenUsage), CompactionError> {
    use crate::agent::MessageBuffer;

    let messages = MessageBuffer::sanitized_model_messages(messages);

    // Reuse the normal conversation system prompt and history so the compactor
    // request can share the provider's prompt cache prefix. Compact-specific
    // instructions are appended as the final user message.
    let mut summary_messages = messages;
    let prompt = if history_truncated {
        format!("{SUMMARY_PROMPT}{TRUNCATED_HISTORY_NOTE}")
    } else {
        SUMMARY_PROMPT.to_string()
    };
    summary_messages.push(Arc::new(Message::user(prompt)));

    let summary_config = crate::provider::resolve_request_config(
        &summary_messages,
        tools,
        &ModelConfig {
            max_tokens: Some(summary_max_tokens),
            thinking: match model_config.provider {
                crate::config::ModelProvider::OpenAI
                | crate::config::ModelProvider::OpenAIResponse => {
                    crate::provider::ThinkingConfig {
                        enabled: false,
                        budget_tokens: 0,
                        // Reasoning models otherwise burn `summary_max_tokens`
                        // on hidden reasoning and truncate `<summary>`.
                        effort: Some("none".to_string()),
                    }
                }
                // Anthropic already disables thinking when `thinking` is omitted.
                crate::config::ModelProvider::Anthropic => {
                    crate::provider::ThinkingConfig::default()
                }
            },
            ..model_config.clone()
        },
    )
    .map_err(CompactionError::from)?;

    // Spawn provider request in a separate task to allow cancellation
    let summary_messages_clone = summary_messages;
    let tools_clone = tools.to_vec();
    let summary_config_clone = summary_config;
    let provider_clone = Arc::clone(&provider);
    let stream_task = tokio::spawn(async move {
        provider_clone
            .stream(&summary_messages_clone, &tools_clone, &summary_config_clone)
            .await
    });
    let abort_handle = stream_task.abort_handle();

    // Call API with cancellation support
    let mut stream = tokio::select! {
        biased;
        () = async {
            if let Some(ref t) = cancel_token {
                t.cancelled().await
            } else {
                std::future::pending().await
            }
        } => {
            abort_handle.abort();
            return Err(CompactionError::Cancelled);
        }
        result = stream_task => match result {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => return Err(e.into()),
            Err(e) if e.is_cancelled() => return Err(CompactionError::Cancelled),
            Err(e) => return Err(CompactionError::Api(format!("Summary stream task panicked: {e}"))),
        }
    };

    // Collect response with cancellation check
    let mut summary = String::new();
    let mut token_usage = crate::provider::TokenUsage::default();
    let mut finish_reason = None;

    loop {
        let item = tokio::select! {
            biased;
            () = async {
                if let Some(ref t) = cancel_token {
                    t.cancelled().await
                } else {
                    std::future::pending().await
                }
            } => {
                return Err(CompactionError::Cancelled);
            }
            item = stream.try_next() => match item {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(e) => return Err(e.into()),
            }
        };

        match item {
            ModelStreamItem::Chunk(crate::event::ContentChunk::Text(text)) => {
                summary.push_str(&text);
            }
            ModelStreamItem::TokenUsage(usage) => {
                token_usage = usage;
            }
            ModelStreamItem::ResponseMeta {
                finish_reason: reason,
                ..
            } => {
                finish_reason = reason;
            }
            ModelStreamItem::ToolCall(_) | ModelStreamItem::ToolCallDelta { .. } => {
                return Err(CompactionError::Api(
                    "Summary generation attempted to call a tool".to_string(),
                ));
            }
            ModelStreamItem::Complete => break,
            _ => {}
        }
    }
    if finish_reason != Some(FinishReason::Stop) {
        return Err(CompactionError::Api(format!(
            "Summary generation did not finish normally: {finish_reason:?}"
        )));
    }
    if summary.trim().is_empty() {
        return Err(CompactionError::Api(
            "Summary generation returned an empty summary".to_string(),
        ));
    }
    let summary = parse_summary_xml(&summary)?;
    Ok((summary, token_usage))
}

/// Build the user-facing continuation message stored after compaction.
fn build_continuation_summary(summary: &str, recovery: &RecoveryContext) -> String {
    let mut out = format!(
        "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n{summary}"
    );
    recovery.append_handoff(&mut out);
    out.push_str(
        "\n\nContinue the conversation from where it left off without asking the user to repeat information already included here. Resume the latest unfinished task directly. Re-read files and SKILL.md files mentioned in the summary or handoff lists above before relying on their contents. Do not acknowledge this summary, do not recap the conversation, and do not preface the response with phrases such as \"I'll continue\".",
    );
    out
}

/// Extract the durable summary from the model's XML response. If a model still
/// emits a legacy `<analysis>` block out of habit, discard it; when the model
/// omits XML wrappers entirely, keep the plain text.
fn parse_summary_xml(raw: &str) -> Result<String, CompactionError> {
    if let Some(summary_start) = raw.find("<summary>") {
        let content_start = summary_start + "<summary>".len();
        let end = raw[content_start..]
            .find("</summary>")
            .map(|offset| content_start + offset)
            .ok_or_else(|| {
                CompactionError::Api(
                    "Summary generation returned an unclosed <summary> block".to_string(),
                )
            })?;
        let summary = raw[content_start..end].trim();
        if summary.is_empty() {
            return Err(CompactionError::Api(
                "Summary generation returned an empty <summary> block".to_string(),
            ));
        }
        return Ok(format!("Summary:\n{summary}"));
    }

    if raw.contains("<analysis>") || raw.contains("</analysis>") || raw.contains("</summary>") {
        return Err(CompactionError::Api(
            "Summary generation returned malformed XML".to_string(),
        ));
    }

    let summary = raw.trim();
    if summary.is_empty() {
        return Err(CompactionError::Api(
            "Summary generation returned an empty summary".to_string(),
        ));
    }
    Ok(summary.to_string())
}

#[cfg(test)]
mod tests;
