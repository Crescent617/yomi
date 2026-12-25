//! Implementation of the `Provider` trait for Anthropic's API
use super::tool_mode::{
    plan_tool_projection, resolve_tool_wire_mode, ToolProjectionFallback, ToolProjectionPlan,
    ToolWireMode,
};
use super::tool_wire::deltas_by_index;
use crate::event::ContentChunk;
use crate::provider::{
    root_cause_message, ModelConfig, ModelStream, ModelStreamItem, Provider, ProviderError,
    ToolCallRequest,
};
use crate::types::{ContentBlock, FinishReason, Message, Result, Role, ToolDefinition};
use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::stream::{self, StreamExt, TryStreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

const IDLE_TIMEOUT: Duration = Duration::from_mins(2);

fn body_mode(mode: ToolWireMode, plan: &ToolProjectionPlan) -> ToolWireMode {
    if plan.force_top_level || (mode == ToolWireMode::InlineTools && plan.baseline.is_empty()) {
        ToolWireMode::TopLevel
    } else {
        mode
    }
}

pub struct AnthropicProvider {
    client: Arc<Client>,
    name: String,
    tool_fallback: ToolProjectionFallback,
}

impl AnthropicProvider {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: crate::provider::http_client(),
            name: "anthropic".to_string(),
            tool_fallback: ToolProjectionFallback::new(),
        })
    }

    #[must_use]
    pub fn with_tool_fallback(mut self, fb: ToolProjectionFallback) -> Self {
        self.tool_fallback = fb;
        self
    }

    fn convert_messages(messages: &[Arc<Message>]) -> Vec<AnthropicMessage> {
        messages
            .iter()
            .filter_map(|m| Self::convert_message(m))
            .collect()
    }

    fn convert_messages_with_additions(
        messages: &[Arc<Message>],
        deltas: &HashMap<usize, &[Arc<ToolDefinition>]>,
    ) -> Vec<AnthropicMessage> {
        let mut out = Vec::with_capacity(messages.len());
        let mut pending = Vec::new();
        for (i, m) in messages.iter().enumerate() {
            // Flush buffered system additions only before assistant or at end (pi #11091).
            if let Some(bucket) = deltas.get(&i) {
                pending.push(Self::tool_addition_message(bucket));
            }
            if let Some(am) = Self::convert_message(m) {
                if am.role == "assistant" {
                    out.append(&mut pending);
                }
                out.push(am);
            }
        }
        out.append(&mut pending);
        out
    }

    fn tool_addition_message(tools: &[Arc<ToolDefinition>]) -> AnthropicMessage {
        let content = Self::convert_tools(tools)
            .into_iter()
            .map(|definition| AnthropicContent::ToolAddition {
                tool: serde_json::json!({
                    "type": "tool_definition",
                    "definition": definition,
                }),
            })
            .collect();
        AnthropicMessage {
            role: "system".to_string(),
            content,
        }
    }

    fn convert_message(m: &Message) -> Option<AnthropicMessage> {
        let role = match m.role {
            Role::System | Role::Internal => return None, // System is handled separately
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
        };

        // Handle tool result messages - wrap content in tool_result blocks
        let content = if let Some(ref tool_call_id) = m.tool_call_id {
            if tool_call_id.is_empty() {
                tracing::warn!(
                    "Tool result message has empty tool_call_id, treating as regular user message"
                );
                Self::convert_content_blocks(&m.content)
            } else {
                tracing::debug!(
                    "Converting tool result message with tool_call_id: {}",
                    tool_call_id
                );
                // tool_result content is a block array so images in the
                // tool result reach the model. Thinking blocks must not
                // leak into tool results — keep only text/image blocks.
                let mut blocks = Self::convert_content_blocks(&m.content);
                blocks.retain(|b| {
                    matches!(
                        b,
                        AnthropicContent::Text { .. } | AnthropicContent::Image { .. }
                    )
                });
                if blocks.is_empty() {
                    blocks.push(AnthropicContent::Text {
                        text: "(no output)".to_string(),
                    });
                }
                vec![AnthropicContent::ToolResult {
                    tool_use_id: tool_call_id.clone(),
                    content: blocks,
                }]
            }
        } else {
            let mut content = Self::convert_content_blocks(&m.content);

            if m.role == Role::Assistant {
                if let Some(ref tool_calls) = m.tool_calls {
                    for tool_call in tool_calls {
                        content.push(AnthropicContent::ToolUse {
                            id: tool_call.id.clone(),
                            name: tool_call.name.clone(),
                            input: tool_call.arguments.clone(),
                        });
                    }
                }
            }

            content
        };

        if content.is_empty() {
            return None;
        }

        Some(AnthropicMessage {
            role: role.to_string(),
            content,
        })
    }

    /// Parse a data URL to extract media type and base64 data
    /// Format: data:image/{format};base64,{data}
    fn parse_data_url(url: &str) -> Option<(String, String)> {
        if !url.starts_with("data:image/") {
            // Not a data URL, skip
            return None;
        }

        // Remove "data:image/" prefix
        let without_prefix = &url[11..];

        // Find the semicolon separating media type from base64
        let semicolon_pos = without_prefix.find(';')?;
        let media_type = format!("image/{}", &without_prefix[..semicolon_pos]);

        // Check for base64 marker
        let after_semicolon = &without_prefix[semicolon_pos + 1..];
        if !after_semicolon.starts_with("base64,") {
            return None;
        }

        // Extract base64 data
        let base64_data = &after_semicolon[7..]; // Skip "base64,"

        Some((media_type, base64_data.to_string()))
    }

    fn convert_content_blocks(blocks: &[ContentBlock]) -> Vec<AnthropicContent> {
        let mut content = Vec::new();

        // Add content blocks
        for block in blocks {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    content.push(AnthropicContent::Text { text: text.clone() });
                }
                ContentBlock::Thinking {
                    thinking,
                    signature: Some(ref sig),
                } if !thinking.is_empty() && !sig.is_empty() => {
                    // Preserve thinking blocks for conversation continuity,
                    // but only if we have a valid signature. Anthropic rejects
                    // thinking blocks with missing or empty signatures.
                    content.push(AnthropicContent::Thinking {
                        thinking: thinking.clone(),
                        signature: sig.clone(),
                    });
                }
                ContentBlock::RedactedThinking { data } => {
                    content.push(AnthropicContent::RedactedThinking { data: data.clone() });
                }
                ContentBlock::ImageUrl { image_url } => {
                    // Parse data URL to extract media type and base64 data
                    // Format: data:image/{format};base64,{data}
                    if let Some((media_type, base64_data)) = Self::parse_data_url(&image_url.url) {
                        content.push(AnthropicContent::Image {
                            source: AnthropicImageSource {
                                type_: "base64".to_string(),
                                media_type,
                                data: base64_data,
                            },
                        });
                    } else {
                        // Non-data URLs (http/https) are not forwarded; make
                        // the drop visible instead of silently losing context.
                        tracing::warn!(
                            url = %image_url.url,
                            "image dropped: only data: URLs are forwarded to Anthropic"
                        );
                    }
                }
                // ContentBlock::Audio is not supported by Anthropic API, skip it
                // ContentBlock::Text with empty text is intentionally skipped
                _ => {}
            }
        }

        content
    }

    fn convert_tools(tools: &[Arc<ToolDefinition>]) -> Vec<AnthropicTool> {
        tools
            .iter()
            .map(|t| AnthropicTool {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.parameters.clone(),
                defer_loading: None,
            })
            .collect()
    }

    // Scaffold for cache prefix only: defer_loading: true hides it from the model.
    fn deferred_placeholder_tool() -> AnthropicTool {
        AnthropicTool {
            name: "__yomi_deferred_placeholder__".to_string(),
            description: "Reserved placeholder. Never available. Never call this.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "required": [],
            }),
            defer_loading: Some(true),
        }
    }

    fn beta_header(config: &ModelConfig, include_inline_tools: bool) -> Option<String> {
        const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
        let mut values: Vec<&str> = Vec::new();
        for (k, v) in &config.headers {
            if k.eq_ignore_ascii_case("anthropic-beta") {
                for part in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !values.contains(&part) {
                        values.push(part);
                    }
                }
            }
        }
        if include_inline_tools && !values.contains(&INLINE_TOOLS_BETA) {
            values.push(INLINE_TOOLS_BETA);
        }
        if values.is_empty() {
            None
        } else {
            Some(values.join(", "))
        }
    }

    fn extract_system_message(messages: &[Arc<Message>]) -> Option<String> {
        messages.iter().find_map(|m| {
            if m.role == Role::System {
                Some(m.text_content())
            } else {
                None
            }
        })
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn stream(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        config: &ModelConfig,
    ) -> std::result::Result<ModelStream, ProviderError> {
        let url = if config.endpoint.is_empty() {
            "https://api.anthropic.com/v1/messages".to_string()
        } else {
            format!("{}/messages", config.endpoint.trim_end_matches('/'))
        };

        tracing::debug!(
            "Anthropic API request: model={}, messages={}, tools={}, thinking={}",
            config.model_id,
            messages.len(),
            tools.len(),
            config.thinking.enabled
        );

        let system = Self::extract_system_message(messages);

        // Debug: log original messages before conversion
        tracing::debug!(
            "Anthropic original messages: {:?}",
            messages
                .iter()
                .map(|m| {
                    (
                        m.role,
                        m.tool_call_id.clone(),
                        m.tool_calls
                            .as_ref()
                            .map(|tc| tc.iter().map(|t| t.id.clone()).collect::<Vec<_>>()),
                    )
                })
                .collect::<Vec<_>>()
        );

        let messages = &crate::utils::image::cap_request_images(
            messages,
            crate::utils::image::MAX_REQUEST_IMAGES,
        );
        let requested = resolve_tool_wire_mode(config);
        let effective = self.tool_fallback.effective_mode(config, requested);
        let plan_holder = if effective == ToolWireMode::TopLevel {
            None
        } else {
            Some(plan_tool_projection(messages, tools))
        };
        let mut mode = match &plan_holder {
            Some(plan) => body_mode(effective, plan),
            None => ToolWireMode::TopLevel,
        };
        let build_body = |mode: ToolWireMode| {
            let (wire_tools, converted) = match (mode, plan_holder.as_ref()) {
                (ToolWireMode::InlineTools, Some(plan)) => {
                    let mut list = Self::convert_tools(&plan.baseline);
                    list.push(Self::deferred_placeholder_tool());
                    (
                        Some(list),
                        Self::convert_messages_with_additions(messages, &deltas_by_index(plan)),
                    )
                }
                _ => (
                    if tools.is_empty() {
                        None
                    } else {
                        Some(Self::convert_tools(tools))
                    },
                    Self::convert_messages(messages),
                ),
            };
            let mut request_body = AnthropicRequest {
                model: config.model_id.clone(),
                max_tokens: config.max_tokens,
                messages: converted,
                system: system.clone(),
                tools: wire_tools,
                stream: true,
                temperature: config.temperature,
                thinking: None,
                output_config: None,
            };

            if config.thinking.enabled {
                request_body.thinking = Some(AnthropicThinking {
                    type_: "adaptive".to_string(),
                    budget_tokens: config.thinking.budget_tokens,
                });
            }
            if let Some(ref effort) = config.thinking.effort {
                request_body.output_config = Some(AnthropicOutputConfig {
                    effort: effort.clone(),
                });
            }
            request_body
        };

        let send = |body: &AnthropicRequest, inline_beta: bool| {
            let mut req = self
                .client
                .post(&url)
                .header("x-api-key", &config.api_key)
                .header("anthropic-version", "2023-06-01")
                .header("Content-Type", "application/json")
                .json(body);
            for (k, v) in &config.headers {
                if !k.eq_ignore_ascii_case("anthropic-beta") {
                    req = req.header(k, v);
                }
            }
            if let Some(beta) = Self::beta_header(config, inline_beta) {
                req = req.header("anthropic-beta", beta);
            }
            req.send()
        };

        let mut request_body = build_body(mode);
        tracing::debug!(
            "Anthropic converted messages: {}",
            serde_json::to_string_pretty(&request_body.messages).unwrap_or_default()
        );
        tracing::debug!("Sending request to Anthropic API at {}", url);

        let mut response = send(&request_body, mode == ToolWireMode::InlineTools).await?;

        if response.status() == reqwest::StatusCode::BAD_REQUEST && mode != ToolWireMode::TopLevel {
            let failed_mode = mode;
            let text = response.text().await.unwrap_or_default();
            tracing::debug!(
                "Anthropic inline tools rejected ({}); retrying top-level tools",
                text.chars().take(200).collect::<String>()
            );
            mode = ToolWireMode::TopLevel;
            request_body = build_body(mode);
            response = send(&request_body, false).await?;
            if response.status().is_success() {
                self.tool_fallback.mark_degraded(config, failed_mode);
            }
        }

        if !response.status().is_success() {
            let status = response.status();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            return Err(super::http_error(status, &text, &headers));
        }

        tracing::debug!("Anthropic API response received, starting stream processing");

        let eventsource = response.bytes_stream().eventsource();

        let stream = stream::try_unfold(
            (
                eventsource,
                AnthropicStreamState::new(),
                tokio::time::Instant::now(),
            ),
            |(mut eventsource, mut state, last_content_time)| async move {
                loop {
                    if state.done {
                        return Ok(None);
                    }
                    let elapsed = last_content_time.elapsed();
                    // Adjust timeout based on elapsed time since last content
                    let Some(remaining) = IDLE_TIMEOUT.checked_sub(elapsed) else {
                        tracing::error!(
                            "Anthropic SSE content stall: no content for {}s",
                            elapsed.as_secs()
                        );
                        return Err(ProviderError::Timeout(format!(
                            "Content stall: no meaningful data received for {} seconds",
                            elapsed.as_secs()
                        )));
                    };
                    match timeout(remaining, eventsource.try_next()).await {
                        Ok(Ok(Some(event))) => {
                            if event.data == "[DONE]" {
                                return Err(AnthropicStreamState::unexpected_end("[DONE]"));
                            }

                            let items = state.process(&event.data)?;
                            if !items.is_empty() {
                                // Reset content timer when we actually produce items
                                return Ok(Some((
                                    items,
                                    (eventsource, state, tokio::time::Instant::now()),
                                )));
                            }
                            // No content produced, continue loop with same timer
                        }
                        Ok(Ok(None)) => {
                            tracing::error!("Anthropic stream ended before message_stop");
                            return Err(AnthropicStreamState::unexpected_end("EOF"));
                        }
                        Ok(Err(e)) => {
                            tracing::error!("Anthropic SSE error: {}", e);
                            return Err(ProviderError::Sse(root_cause_message(&e)));
                        }
                        Err(_) => {
                            tracing::error!(
                                "Anthropic SSE idle timeout after {}s",
                                IDLE_TIMEOUT.as_secs()
                            );
                            return Err(ProviderError::Timeout(format!(
                                "no data received for {} seconds",
                                IDLE_TIMEOUT.as_secs()
                            )));
                        }
                    }
                }
            },
        )
        .flat_map(
            |result: std::result::Result<Vec<ModelStreamItem>, ProviderError>| {
                let items: Vec<std::result::Result<ModelStreamItem, ProviderError>> = match result {
                    Ok(items) => items.into_iter().map(Ok).collect(),
                    Err(e) => vec![Err(e)],
                };
                stream::iter(items)
            },
        )
        .boxed();

        Ok(stream)
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Tracks the state of an Anthropic streaming response
struct AnthropicStreamState {
    current_tool_call: Option<PartialToolCall>,
    accumulated_text: String,
    accumulated_thinking: String,
    input_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    /// API response ID (from `message_start` event)
    response_id: Option<String>,
    /// Stop reason from `message_delta` (e.g., "`end_turn`", "`max_tokens`", "`stop_sequence`")
    stop_reason: Option<String>,
    /// Whether the authoritative `message_stop` event has been processed
    done: bool,
}

struct PartialToolCall {
    id: String,
    name: String,
    input_json: String,
}

impl AnthropicStreamState {
    const fn new() -> Self {
        Self {
            current_tool_call: None,
            accumulated_text: String::new(),
            accumulated_thinking: String::new(),
            input_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: None,
            response_id: None,
            stop_reason: None,
            done: false,
        }
    }

    fn process(&mut self, data: &str) -> std::result::Result<Vec<ModelStreamItem>, ProviderError> {
        let event: AnthropicStreamEvent = match serde_json::from_str(data) {
            Ok(e) => e,
            Err(e) => {
                return Err(ProviderError::Parse(format!(
                    "invalid Anthropic SSE JSON: {e}"
                )));
            }
        };

        let mut items = Vec::new();

        match event {
            AnthropicStreamEvent::MessageStart { message } => {
                // Store input tokens and cache read tokens from message_start event
                self.input_tokens = Some(message.usage.input_tokens);
                self.cache_read_input_tokens = Some(message.usage.cache_read_input_tokens);
                self.cache_creation_input_tokens = Some(message.usage.cache_creation_input_tokens);
                // Capture response ID from message_start
                self.response_id = Some(message.id);
                // Capture stop_reason if already set (usually null at start)
                self.stop_reason = message.stop_reason;
            }
            AnthropicStreamEvent::Ping => {}
            AnthropicStreamEvent::ContentBlockStart { content_block, .. } => match content_block {
                AnthropicContent::Text { text } => {
                    self.accumulated_text = text;
                }
                AnthropicContent::ToolUse { id, name, .. } => {
                    self.current_tool_call = Some(PartialToolCall {
                        id,
                        name,
                        input_json: String::new(),
                    });
                }
                _ => {}
            },
            AnthropicStreamEvent::ContentBlockDelta { delta, .. } => {
                match delta {
                    AnthropicDelta::TextDelta { text } => {
                        self.accumulated_text.push_str(&text);
                        items.push(ModelStreamItem::Chunk(ContentChunk::Text(text)));
                    }
                    AnthropicDelta::ThinkingDelta { thinking } => {
                        self.accumulated_thinking.push_str(&thinking);
                        items.push(ModelStreamItem::Chunk(ContentChunk::Thinking {
                            thinking,
                            signature: None,
                        }));
                    }
                    AnthropicDelta::SignatureDelta { .. } => {
                        // Signature is stored but not emitted as a separate event
                    }
                    AnthropicDelta::InputJsonDelta { partial_json } => {
                        if let Some(ref mut tool) = self.current_tool_call {
                            // `partial_json` is the delta fragment from SSE
                            tool.input_json.push_str(&partial_json);
                            items.push(ModelStreamItem::ToolCallDelta {
                                id: tool.id.clone(),
                                name: tool.name.clone(),
                                arguments_delta: partial_json,
                            });
                        }
                    }
                }
            }
            AnthropicStreamEvent::ContentBlockStop { .. } => {
                // Emit accumulated thinking if any
                if !self.accumulated_thinking.is_empty() {
                    self.accumulated_thinking.clear();
                }

                // Emit tool call if we have one
                if let Some(tool) = self.current_tool_call.take() {
                    let arguments = serde_json::from_str(&tool.input_json)
                        .unwrap_or(Value::String(tool.input_json));

                    items.push(ModelStreamItem::ToolCall(ToolCallRequest {
                        id: tool.id,
                        name: tool.name,
                        arguments,
                        signature: None,
                    }));
                }
            }
            AnthropicStreamEvent::MessageDelta { delta, usage } => {
                // Capture stop_reason from message_delta
                if let Some(reason) = delta.stop_reason {
                    self.stop_reason = Some(reason);
                }
                // Extract token usage from the message delta
                // Note: message_start provides input_tokens and cache tokens;
                // message_delta provides output_tokens (and may repeat cache info)
                if let Some(usage) = usage {
                    self.output_tokens = Some(usage.output_tokens);
                    let input_tokens = self.input_tokens.unwrap_or(usage.input_tokens);
                    let cache_read = self
                        .cache_read_input_tokens
                        .unwrap_or(usage.cache_read_input_tokens);
                    let cache_creation = self
                        .cache_creation_input_tokens
                        .unwrap_or(usage.cache_creation_input_tokens);
                    let prompt_tokens = input_tokens
                        .saturating_add(cache_read)
                        .saturating_add(cache_creation);
                    let cached_tokens = if cache_read > 0 {
                        Some(cache_read)
                    } else {
                        None
                    };
                    items.push(ModelStreamItem::TokenUsage(
                        crate::provider::TokenUsage::new(
                            prompt_tokens,
                            usage.output_tokens,
                            cached_tokens,
                        ),
                    ));
                } else if self.input_tokens.is_some() {
                    // message_delta without usage - fallback to stored values
                    let cache_read = self.cache_read_input_tokens.unwrap_or(0);
                    let cache_creation = self.cache_creation_input_tokens.unwrap_or(0);
                    let prompt_tokens = self
                        .input_tokens
                        .unwrap_or(0)
                        .saturating_add(cache_read)
                        .saturating_add(cache_creation);
                    let cached_tokens = if cache_read > 0 {
                        Some(cache_read)
                    } else {
                        None
                    };
                    items.push(ModelStreamItem::TokenUsage(
                        crate::provider::TokenUsage::new(
                            prompt_tokens,
                            self.output_tokens.unwrap_or(0),
                            cached_tokens,
                        ),
                    ));
                }
            }
            AnthropicStreamEvent::MessageStop => {
                self.done = true;
                let finish_reason = self
                    .stop_reason
                    .take()
                    .and_then(|s| FinishReason::from_provider_str(&s));
                if self.response_id.is_some() || finish_reason.is_some() {
                    items.push(ModelStreamItem::ResponseMeta {
                        response_id: self.response_id.take(),
                        finish_reason,
                    });
                }
                items.push(ModelStreamItem::Complete);
            }
            AnthropicStreamEvent::Error { error } => {
                let retryable = super::is_transient_api_code(Some(&error.kind));
                return Err(ProviderError::from_api_rejection(
                    Some(error.kind),
                    error.message,
                    retryable,
                ));
            }
        }

        Ok(items)
    }

    fn unexpected_end(end: &str) -> ProviderError {
        ProviderError::Sse(format!("protocol error: {end} before message_stop"))
    }
}

// Anthropic API types
#[derive(Debug, Serialize)]
struct AnthropicRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<AnthropicTool>>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<AnthropicThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthropicOutputConfig>,
}

#[derive(Debug, Serialize)]
struct AnthropicOutputConfig {
    effort: String,
}

#[derive(Debug, Serialize)]
struct AnthropicThinking {
    #[serde(rename = "type")]
    type_: String,
    budget_tokens: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicMessage {
    role: String,
    content: Vec<AnthropicContent>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContent {
    Text {
        text: String,
    },
    Image {
        source: AnthropicImageSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        #[serde(rename = "tool_use_id")]
        tool_use_id: String,
        /// The Anthropic API accepts a block array here (text/image);
        /// using it so tool results can carry images back to the model.
        content: Vec<AnthropicContent>,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolAddition {
        tool: Value,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AnthropicImageSource {
    #[serde(rename = "type")]
    type_: String,
    #[serde(rename = "media_type")]
    media_type: String,
    data: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicTool {
    name: String,
    description: String,
    #[serde(rename = "input_schema")]
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    defer_loading: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicStreamEvent {
    MessageStart {
        #[serde(rename = "message")]
        message: AnthropicMessageStart,
    },
    ContentBlockStart {
        #[serde(rename = "index")]
        _index: usize,
        content_block: AnthropicContent,
    },
    ContentBlockDelta {
        #[serde(rename = "index")]
        _index: usize,
        delta: AnthropicDelta,
    },
    ContentBlockStop {
        #[serde(rename = "index")]
        _index: usize,
    },
    MessageDelta {
        delta: AnthropicMessageDelta,
        usage: Option<AnthropicUsage>,
    },
    MessageStop,
    Ping,
    Error {
        error: AnthropicError,
    },
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageStart {
    id: String,
    #[serde(rename = "type")]
    _type_: String,
    #[serde(rename = "role")]
    _role: String,
    #[serde(rename = "content")]
    _content: Vec<AnthropicContent>,
    #[serde(rename = "model")]
    _model: String,
    #[serde(rename = "stop_reason")]
    stop_reason: Option<String>,
    #[serde(rename = "stop_sequence")]
    _stop_sequence: Option<String>,
    #[serde(rename = "usage")]
    usage: AnthropicUsage,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::enum_variant_names)]
enum AnthropicDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        #[serde(rename = "signature")]
        _signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageDelta {
    stop_reason: Option<String>,
    #[serde(rename = "stop_sequence")]
    _stop_sequence: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    #[serde(default)]
    cache_read_input_tokens: u32,
    #[serde(default)]
    cache_creation_input_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct AnthropicError {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "message")]
    message: String,
}

#[cfg(test)]
#[path = "anthropic_test.rs"]
mod tests;
