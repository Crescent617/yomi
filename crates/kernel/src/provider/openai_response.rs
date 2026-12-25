//! Implementation of the `Provider` trait for `OpenAI`'s Responses API (`/v1/responses`).
//!
//! The Responses API is `OpenAI`'s newer streaming API used by GPT-5 / o-series
//! reasoning models. Compared to Chat Completions it uses:
//! - `input` items instead of `messages` (tool calls are standalone items)
//! - semantic SSE events (`response.output_text.delta`, ...) instead of `choices[].delta`
//! - a top-level `instructions` field for the system prompt
//!
//! This provider is stateless: `store: false` is always sent and the kernel
//! provides the full conversation history on every request.
use super::tool_mode::{
    plan_tool_projection, resolve_tool_wire_mode, ToolProjectionFallback, ToolProjectionPlan,
    ToolWireMode,
};
use super::tool_wire::{deltas_by_index, sorted_tool_names, tool_search_call_id};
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

// 2-minute idle timeout to detect stalled connections
const IDLE_TIMEOUT: Duration = Duration::from_mins(2);

fn body_mode(mode: ToolWireMode, plan: &ToolProjectionPlan) -> ToolWireMode {
    let empty_additional =
        mode == ToolWireMode::AdditionalTools && plan.baseline.is_empty() && plan.deltas.is_empty();
    if plan.force_top_level
        || empty_additional
        || (mode == ToolWireMode::ToolSearch && plan.deltas.is_empty())
    {
        ToolWireMode::TopLevel
    } else {
        mode
    }
}

/// pi `renderIncrementalToolsNotice` (yomi never removes tools, so unavailable set is empty).
const INCREMENTAL_TOOLS_NOTICE: &str = "This is an incremental tools update. Previously declared tools remain available unless explicitly marked unavailable. A tool declared again here is available again, and its latest definition replaces the earlier one.";

pub struct OpenAIResponseProvider {
    client: Arc<Client>,
    name: String,
    tool_fallback: ToolProjectionFallback,
}

impl OpenAIResponseProvider {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: crate::provider::http_client(),
            name: "openai-response".to_string(),
            tool_fallback: ToolProjectionFallback::new(),
        })
    }

    #[must_use]
    pub fn with_tool_fallback(mut self, fb: ToolProjectionFallback) -> Self {
        self.tool_fallback = fb;
        self
    }

    /// Extract and concatenate all system messages into the top-level `instructions` field.
    fn extract_instructions(messages: &[Arc<Message>]) -> Option<String> {
        let parts: Vec<String> = messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.text_content())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    /// Convert kernel messages into Responses API input items.
    ///
    /// - System messages are excluded (they go to `instructions`)
    /// - Assistant tool calls become standalone `function_call` items
    /// - Tool results become `function_call_output` items
    /// - Thinking blocks are dropped (Phase 1: no reasoning replay)
    fn convert_messages(messages: &[Arc<Message>]) -> Vec<InputItem> {
        let mut items = Vec::new();
        for m in messages {
            Self::convert_message_items(m, &mut items);
        }
        items
    }

    fn convert_input_items(
        messages: &[Arc<Message>],
        mode: ToolWireMode,
        plan: &ToolProjectionPlan,
        instruction_role: &str,
    ) -> Vec<InputItem> {
        if mode == ToolWireMode::TopLevel {
            return Self::convert_messages(messages);
        }
        let mut items = Vec::new();
        let mut declared_additional_tools = false;
        if mode == ToolWireMode::AdditionalTools && !plan.baseline.is_empty() {
            items.push(InputItem::AdditionalTools {
                role: "developer".into(),
                tools: Self::convert_tools(&plan.baseline),
            });
            declared_additional_tools = true;
        }
        let delta_map = deltas_by_index(plan);
        for (i, m) in messages.iter().enumerate() {
            Self::convert_message_items(m, &mut items);
            let Some(bucket) = delta_map.get(&i) else {
                continue;
            };
            match mode {
                ToolWireMode::AdditionalTools => {
                    if declared_additional_tools {
                        items.push(InputItem::Message {
                            role: instruction_role.to_string(),
                            content: vec![ContentPart::InputText {
                                text: INCREMENTAL_TOOLS_NOTICE.to_string(),
                            }],
                        });
                    }
                    declared_additional_tools = true;
                    items.push(InputItem::AdditionalTools {
                        role: "developer".into(),
                        tools: Self::convert_tools(bucket),
                    });
                }
                ToolWireMode::ToolSearch => {
                    let names = sorted_tool_names(bucket);
                    let call_id = tool_search_call_id(i, &names);
                    items.push(InputItem::ToolSearchCall {
                        call_id: call_id.clone(),
                        execution: "client".into(),
                        status: "completed".into(),
                        arguments: ToolSearchArguments {
                            query: names.join(" "),
                            limit: names.len(),
                        },
                    });
                    items.push(InputItem::ToolSearchOutput {
                        call_id,
                        execution: "client".into(),
                        status: "completed".into(),
                        tools: Self::convert_deferred_tools(bucket),
                    });
                }
                ToolWireMode::TopLevel | ToolWireMode::SystemTools | ToolWireMode::InlineTools => {}
            }
        }
        items
    }

    fn convert_message_items(m: &Message, items: &mut Vec<InputItem>) {
        match m.role {
            Role::System | Role::Internal => {}
            Role::Tool => {
                if let Some(ref call_id) = m.tool_call_id {
                    if call_id.is_empty() {
                        tracing::warn!(
                            "Tool message with empty tool_call_id, skipping for Responses API"
                        );
                        return;
                    }
                    let parts = Self::convert_user_content(&m.content);
                    let output = if parts
                        .iter()
                        .any(|p| matches!(p, ContentPart::InputImage { .. }))
                    {
                        ToolOutput::Parts(parts)
                    } else {
                        ToolOutput::Text(m.text_content())
                    };
                    items.push(InputItem::FunctionCallOutput {
                        call_id: call_id.clone(),
                        output,
                    });
                } else {
                    tracing::warn!("Tool message without tool_call_id, skipping for Responses API");
                }
            }
            Role::User => {
                let content = Self::convert_user_content(&m.content);
                if !content.is_empty() {
                    items.push(InputItem::Message {
                        role: "user".into(),
                        content,
                    });
                }
            }
            Role::Assistant => {
                let text = m.text_content();
                if !text.is_empty() {
                    items.push(InputItem::Message {
                        role: "assistant".into(),
                        content: vec![ContentPart::OutputText { text }],
                    });
                }
                if let Some(ref tool_calls) = m.tool_calls {
                    for call in tool_calls {
                        items.push(InputItem::FunctionCall {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.to_string(),
                        });
                    }
                }
            }
        }
    }

    fn convert_user_content(blocks: &[ContentBlock]) -> Vec<ContentPart> {
        blocks
            .iter()
            .filter_map(|c| match c {
                ContentBlock::Text { text } if !text.is_empty() => {
                    Some(ContentPart::InputText { text: text.clone() })
                }
                ContentBlock::ImageUrl { image_url } => Some(ContentPart::InputImage {
                    image_url: image_url.url.clone(),
                    detail: image_url.detail.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// Convert tool definitions to the Responses API flat format
    /// (unlike Chat Completions, there is no nested `function` object).
    fn convert_tools(tools: &[Arc<ToolDefinition>]) -> Vec<ResponsesTool> {
        tools
            .iter()
            .map(|t| ResponsesTool {
                type_: "function".to_string(),
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.parameters.clone(),
                defer_loading: None,
            })
            .collect()
    }

    fn convert_deferred_tools(tools: &[Arc<ToolDefinition>]) -> Vec<ResponsesTool> {
        tools
            .iter()
            .map(|t| ResponsesTool {
                type_: "function".to_string(),
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.parameters.clone(),
                defer_loading: Some(true),
            })
            .collect()
    }
}

#[async_trait]
impl Provider for OpenAIResponseProvider {
    async fn stream(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        config: &ModelConfig,
    ) -> std::result::Result<ModelStream, ProviderError> {
        let url = if config.endpoint.is_empty() {
            "https://api.openai.com/v1/responses".to_string()
        } else {
            format!("{}/responses", config.endpoint.trim_end_matches('/'))
        };

        tracing::debug!(
            "OpenAI Responses API request: model={}, messages={}, tools={}, thinking={}",
            config.model_id,
            messages.len(),
            tools.len(),
            config.thinking.enabled
        );

        let effort = config.thinking.reasoning_effort();
        // Reasoning models reject `temperature` whenever an active reasoning
        // effort is sent; explicit `effort = "none"` disables reasoning.
        let reasoning_active = config.thinking.is_reasoning_active();
        let temperature = if reasoning_active {
            if config.temperature.is_some() {
                tracing::debug!(
                    "Dropping temperature for reasoning model {} (reasoning active)",
                    config.model_id
                );
            }
            None
        } else {
            config.temperature
        };

        // Calls from Agent/Compactor resolve this before entering the provider.
        // The provider itself only serializes the supplied config.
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
        let build_body = |mode: ToolWireMode, with_reasoning: bool| {
            let reasoning = if with_reasoning {
                effort.clone().map(|effort| ReasoningParam {
                    effort,
                    summary: reasoning_active.then_some("auto"),
                })
            } else {
                None
            };
            let wire_tools = match mode {
                ToolWireMode::AdditionalTools => None,
                ToolWireMode::ToolSearch => match plan_holder.as_ref() {
                    Some(plan) if !plan.baseline.is_empty() => {
                        Some(Self::convert_tools(&plan.baseline))
                    }
                    _ => None,
                },
                ToolWireMode::TopLevel | ToolWireMode::SystemTools | ToolWireMode::InlineTools => {
                    if tools.is_empty() {
                        None
                    } else {
                        Some(Self::convert_tools(tools))
                    }
                }
            };
            let input = match plan_holder.as_ref() {
                Some(plan) if mode != ToolWireMode::TopLevel => Self::convert_input_items(
                    messages,
                    mode,
                    plan,
                    if with_reasoning && reasoning_active {
                        "developer"
                    } else {
                        "system"
                    },
                ),
                _ => Self::convert_messages(messages),
            };
            ResponsesRequest {
                model: config.model_id.clone(),
                input,
                instructions: Self::extract_instructions(messages),
                tools: wire_tools,
                stream: true,
                store: false,
                max_output_tokens: config.max_tokens,
                temperature,
                reasoning,
            }
        };

        let send = |body: &ResponsesRequest| {
            let req = self
                .client
                .post(&url)
                .header("Authorization", format!("Bearer {}", config.api_key))
                .header("Content-Type", "application/json")
                .json(body);
            config
                .headers
                .iter()
                .fold(req, |req, (k, v)| req.header(k, v))
                .send()
        };
        let mut request_body = build_body(mode, true);
        let mut response = send(&request_body).await?;
        if response.status() == reqwest::StatusCode::BAD_REQUEST && mode != ToolWireMode::TopLevel {
            let failed_mode = mode;
            let text = response.text().await.unwrap_or_default();
            tracing::debug!(
                "Responses tool projection rejected ({}); retrying top-level tools",
                text.chars().take(200).collect::<String>()
            );
            mode = ToolWireMode::TopLevel;
            request_body = build_body(mode, true);
            response = send(&request_body).await?;
            if response.status().is_success() {
                self.tool_fallback.mark_degraded(config, failed_mode);
            }
        }
        if response.status() == reqwest::StatusCode::BAD_REQUEST && request_body.reasoning.is_some()
        {
            let status = response.status();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            if super::is_unsupported_param(&text, &["reasoning", "reasoning_effort"]) {
                // Older / non-reasoning models reject `reasoning`.
                tracing::debug!("Responses endpoint rejected reasoning; retrying without it");
                request_body.reasoning = None;
                response = send(&request_body).await?;
            } else {
                return Err(super::http_error(status, &text, &headers));
            }
        }
        if !response.status().is_success() {
            let status = response.status();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            return Err(super::http_error(status, &text, &headers));
        }

        tracing::debug!("OpenAI Responses API response received, starting stream processing");

        let eventsource = response.bytes_stream().eventsource();

        let stream = stream::try_unfold(
            (
                eventsource,
                ResponseAssembler::new(),
                tokio::time::Instant::now(),
            ),
            |(mut eventsource, mut assembler, last_content_time)| async move {
                loop {
                    if assembler.done {
                        return Ok(None);
                    }
                    let elapsed = last_content_time.elapsed();
                    let Some(remaining) = IDLE_TIMEOUT.checked_sub(elapsed) else {
                        tracing::error!(
                            "OpenAI Responses SSE content stall: no content for {}s",
                            elapsed.as_secs()
                        );
                        return Err(ProviderError::Timeout(format!(
                            "Content stall: no meaningful data received for {} seconds",
                            elapsed.as_secs()
                        )));
                    };
                    match timeout(remaining, eventsource.try_next()).await {
                        Ok(Ok(Some(event))) => {
                            let items = assembler.process_stream_data(&event.data)?;
                            if !items.is_empty() {
                                return Ok(Some((
                                    items,
                                    (eventsource, assembler, tokio::time::Instant::now()),
                                )));
                            }
                            // No content produced, continue loop with same timer
                        }
                        Ok(Ok(None)) => {
                            tracing::debug!("OpenAI Responses stream ended");
                            return Err(ResponseAssembler::unexpected_end("EOF"));
                        }
                        Ok(Err(e)) => {
                            tracing::error!("OpenAI Responses SSE error: {}", e);
                            return Err(ProviderError::Sse(root_cause_message(&e)));
                        }
                        Err(_) => {
                            tracing::error!(
                                "OpenAI Responses SSE idle timeout after {}s",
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

/// Assembles Responses API SSE events into `ModelStreamItem`s.
///
/// Unlike Chat Completions, the Responses API emits explicit lifecycle events
/// for each output item (`response.output_item.added` / `.done`), so tool call
/// completion does not need to be inferred heuristically.
struct ResponseAssembler {
    /// Partial function calls keyed by `output_index`
    partial_calls: HashMap<u64, PartialCall>,
    /// API response ID (e.g., "`resp_xxx`")
    response_id: Option<String>,
    /// True once any `function_call` item completed (used to synthesize `FinishReason::ToolCalls`)
    saw_function_call: bool,
    /// True once terminal event (`response.completed` / `.incomplete` / `.failed`) was seen
    done: bool,
    /// True once `finish()` emitted the final items (guards against double-finish)
    finished: bool,
    /// Finish reason determined by terminal event
    finish_reason: Option<FinishReason>,
    /// Usage captured from terminal event
    usage: Option<crate::provider::TokenUsage>,
}

/// Accumulated state for a single function call item
#[derive(Default)]
struct PartialCall {
    call_id: String,
    name: String,
    arguments: String,
}

impl ResponseAssembler {
    fn new() -> Self {
        Self {
            partial_calls: HashMap::new(),
            response_id: None,
            saw_function_call: false,
            done: false,
            finished: false,
            finish_reason: None,
            usage: None,
        }
    }

    fn process_stream_data(
        &mut self,
        data: &str,
    ) -> std::result::Result<Vec<ModelStreamItem>, ProviderError> {
        // Responses API has no [DONE] sentinel. If a proxy sends one, it is only
        // harmless after a terminal event, when this assembler is no longer polled.
        if data == "[DONE]" {
            return Err(Self::unexpected_end("[DONE]"));
        }
        if let Some(error) = Self::parse_wrapped_stream_error(data) {
            return Err(error);
        }
        self.process(data)
    }

    fn parse_wrapped_stream_error(data: &str) -> Option<ProviderError> {
        let payload: Value = serde_json::from_str(data).ok()?;
        let event_type = payload.get("type").and_then(Value::as_str);
        if event_type
            .is_some_and(|event_type| !matches!(event_type, "error" | "invalid_request_error"))
        {
            return None;
        }

        let outer_message = payload.get("message").and_then(Value::as_str)?;
        let inner = outer_message
            .find('{')
            .and_then(|start| serde_json::from_str::<Value>(&outer_message[start..]).ok());
        let code = inner
            .as_ref()
            .and_then(|value| value.get("code"))
            .and_then(Value::as_str)
            .or_else(|| payload.get("code").and_then(Value::as_str))
            .map(str::to_string);
        let message = inner
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or(outer_message)
            .to_string();
        if code.is_none() && !super::is_context_overflow_rejection(None, &message) {
            return None;
        }
        let retryable = super::is_transient_api_code(code.as_deref());
        Some(ProviderError::from_api_rejection(code, message, retryable))
    }

    /// Process one SSE event's data payload.
    fn process(&mut self, data: &str) -> std::result::Result<Vec<ModelStreamItem>, ProviderError> {
        let event: ResponsesStreamEvent = serde_json::from_str(data).map_err(|e| {
            ProviderError::Parse(format!("invalid Responses SSE JSON: {e}. raw: {data}"))
        })?;

        let mut items = Vec::new();

        match event.type_.as_str() {
            "response.created" => {
                if let Some(resp) = event.response {
                    if let Some(id) = resp.id {
                        self.response_id = Some(id);
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = event.delta.filter(|d| !d.is_empty()) {
                    items.push(ModelStreamItem::Chunk(ContentChunk::Text(delta)));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = event.delta.filter(|d| !d.is_empty()) {
                    items.push(ModelStreamItem::Chunk(ContentChunk::Thinking {
                        thinking: delta,
                        signature: None,
                    }));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = event.item {
                    if item.type_.as_deref() == Some("function_call") {
                        let index = event.output_index.unwrap_or(0);
                        let call_id = item.call_id.unwrap_or_default();
                        let name = item.name.unwrap_or_default();
                        // Notify UI that a tool call started (empty delta)
                        if !call_id.is_empty() {
                            items.push(ModelStreamItem::ToolCallDelta {
                                id: call_id.clone(),
                                name: name.clone(),
                                arguments_delta: String::new(),
                            });
                        }
                        self.partial_calls.insert(
                            index,
                            PartialCall {
                                call_id,
                                name,
                                arguments: String::new(),
                            },
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = event.delta.filter(|d| !d.is_empty()) {
                    let index = event.output_index.unwrap_or(0);
                    let partial = self.partial_calls.entry(index).or_default();
                    partial.arguments.push_str(&delta);
                    if !partial.call_id.is_empty() {
                        items.push(ModelStreamItem::ToolCallDelta {
                            id: partial.call_id.clone(),
                            name: partial.name.clone(),
                            arguments_delta: delta,
                        });
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = event.item {
                    if item.type_.as_deref() == Some("function_call") {
                        let index = event.output_index.unwrap_or(0);
                        if let Some(call) = self.complete_call(index, item)? {
                            items.push(ModelStreamItem::ToolCall(call));
                            self.saw_function_call = true;
                        }
                    }
                }
            }
            "response.incomplete" => {
                self.done = true;
                let response = event.response;
                if let Some(resp) = response {
                    if let Some(id) = resp.id {
                        self.response_id = Some(id);
                    }
                    if let Some(usage) = resp.usage {
                        self.usage = Some(crate::provider::TokenUsage::new(
                            usage.input_tokens,
                            usage.output_tokens,
                            usage.cached_tokens(),
                        ));
                    }
                    self.finish_reason = Some(self.normalize_finish_reason(
                        Some("incomplete"),
                        resp.incomplete_details.as_ref(),
                    ));
                } else {
                    self.finish_reason =
                        Some(self.normalize_finish_reason(Some("incomplete"), None));
                }
                // An authoritative incomplete response may contain completed calls followed by
                // a truncated call. Preserve the completed calls and discard any partial one.
                if self.saw_function_call {
                    self.partial_calls.clear();
                    self.finish_reason = Some(FinishReason::ToolCalls);
                }
                items.extend(self.finish());
            }
            "response.completed" => {
                if !self.partial_calls.is_empty() {
                    return Err(ProviderError::Sse(format!(
                        "protocol error: {} arrived before response.output_item.done for {} function call(s)",
                        event.type_,
                        self.partial_calls.len()
                    )));
                }

                self.done = true;
                if let Some(resp) = event.response {
                    if let Some(id) = resp.id {
                        self.response_id = Some(id);
                    }
                    if let Some(usage) = resp.usage {
                        self.usage = Some(crate::provider::TokenUsage::new(
                            usage.input_tokens,
                            usage.output_tokens,
                            usage.cached_tokens(),
                        ));
                    }
                }
                self.finish_reason = Some(self.normalize_finish_reason(Some("completed"), None));
                items.extend(self.finish());
            }
            "response.failed" | "error" => {
                let nested_error = event.response.and_then(|r| r.error);
                let code = nested_error
                    .as_ref()
                    .and_then(|e| e.code.clone())
                    .or(event.code);
                let message = nested_error
                    .map(|e| e.message)
                    .or(event.message)
                    .unwrap_or_else(|| "unknown error".to_string());
                let retryable = super::is_transient_api_code(code.as_deref());
                tracing::error!(
                    "OpenAI Responses API stream error: code={:?}, message={}",
                    code,
                    message
                );
                return Err(ProviderError::from_api_rejection(code, message, retryable));
            }
            // Known-but-ignored lifecycle events: response.in_progress,
            // response.output_text.done, response.content_part.*,
            // response.reasoning_summary_part.*, response.function_call_arguments.done, ...
            _ => {}
        }

        Ok(items)
    }

    /// Complete a function call from its `output_item.done` event.
    /// Prefers the final item payload (authoritative), falling back to accumulated deltas.
    fn complete_call(
        &mut self,
        index: u64,
        item: OutputItem,
    ) -> std::result::Result<Option<ToolCallRequest>, ProviderError> {
        let partial = self.partial_calls.remove(&index).unwrap_or_default();

        let call_id = item
            .call_id
            .filter(|s| !s.is_empty())
            .unwrap_or(partial.call_id);
        let name = item.name.filter(|s| !s.is_empty()).unwrap_or(partial.name);
        let arguments_str = item
            .arguments
            .filter(|s| !s.is_empty())
            .unwrap_or(partial.arguments);

        if call_id.is_empty() || name.is_empty() {
            tracing::warn!(
                "Incomplete function_call item (call_id or name missing), dropping: index={index}"
            );
            return Ok(None);
        }

        let arguments = serde_json::from_str(&arguments_str).map_err(|e| {
            ProviderError::Parse(format!("invalid function call arguments for {name}: {e}"))
        })?;

        Ok(Some(ToolCallRequest {
            id: call_id,
            name,
            arguments,
            signature: None,
        }))
    }

    fn unexpected_end(end: &str) -> ProviderError {
        ProviderError::Sse(format!(
            "protocol error: {end} before response.completed or response.incomplete"
        ))
    }

    fn normalize_finish_reason(
        &self,
        status: Option<&str>,
        incomplete: Option<&IncompleteDetails>,
    ) -> FinishReason {
        match status {
            Some("completed") => {
                if self.saw_function_call {
                    // Responses API has no "tool_calls" finish reason; synthesize it
                    // so the agent loop continues to tool execution.
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }
            }
            Some("incomplete") => match incomplete.and_then(|d| d.reason.as_deref()) {
                Some("max_output_tokens") => FinishReason::MaxTokens,
                Some("content_filter") => FinishReason::ContentFilter,
                other => {
                    tracing::warn!("Unknown incomplete reason: {other:?}");
                    FinishReason::Unknown
                }
            },
            other => {
                tracing::warn!("Unknown response status: {other:?}");
                FinishReason::Unknown
            }
        }
    }

    /// Emit final metadata and Complete after a successful terminal event.
    fn finish(&mut self) -> Vec<ModelStreamItem> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        // Ensure the unfold loop terminates on the next iteration
        self.done = true;

        let mut items = Vec::new();

        // Only output_item.done is authoritative enough to emit a tool call.
        // Drop partial calls so incomplete/truncated arguments are never executed.
        self.partial_calls.clear();

        if let Some(usage) = self.usage.take() {
            items.push(ModelStreamItem::TokenUsage(usage));
        }

        if self.response_id.is_some() || self.finish_reason.is_some() {
            items.push(ModelStreamItem::ResponseMeta {
                response_id: self.response_id.take(),
                finish_reason: self.finish_reason.take(),
            });
        }

        items.push(ModelStreamItem::Complete);
        items
    }
}

// ==== Request types ====

#[derive(Debug, Serialize)]
struct ResponsesRequest {
    model: String,
    input: Vec<InputItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ResponsesTool>>,
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningParam>,
}

#[derive(Debug, Serialize)]
struct ReasoningParam {
    effort: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InputItem {
    Message {
        role: String,
        content: Vec<ContentPart>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        /// JSON-encoded arguments string
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: ToolOutput,
    },
    AdditionalTools {
        role: String,
        tools: Vec<ResponsesTool>,
    },
    ToolSearchCall {
        call_id: String,
        execution: String,
        status: String,
        arguments: ToolSearchArguments,
    },
    ToolSearchOutput {
        call_id: String,
        execution: String,
        status: String,
        tools: Vec<ResponsesTool>,
    },
}

#[derive(Debug, Serialize)]
struct ToolSearchArguments {
    query: String,
    limit: usize,
}

/// Output of a `function_call_output` item. Per `OpenAI`'s `OpenAPI` spec
/// (`FunctionToolCallOutput.output`), this is `oneOf` a plain string or a
/// list of `input_text` / `input_image` / `input_file` parts; images in
/// tool results therefore require the array form. Pure-text results keep
/// the string form for wire compatibility.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ToolOutput {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentPart {
    InputText {
        text: String,
    },
    OutputText {
        text: String,
    },
    InputImage {
        image_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

/// Flat tool definition (no nested `function` object, unlike Chat Completions)
#[derive(Debug, Serialize)]
struct ResponsesTool {
    #[serde(rename = "type")]
    type_: String,
    name: String,
    description: String,
    parameters: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    defer_loading: Option<bool>,
}

// ==== SSE event types ====

#[derive(Debug, Deserialize)]
struct ResponsesStreamEvent {
    #[serde(rename = "type")]
    type_: String,
    /// Text delta for `*.delta` events
    delta: Option<String>,
    /// Output item for `output_item.added` / `output_item.done`
    item: Option<OutputItem>,
    /// Index of the output item this event belongs to
    output_index: Option<u64>,
    /// Full response snapshot for lifecycle events (created/completed/...)
    response: Option<ResponseObject>,
    /// Error code and message for top-level `error` events
    code: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OutputItem {
    #[serde(rename = "type")]
    type_: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponseObject {
    id: Option<String>,
    usage: Option<ResponsesUsage>,
    incomplete_details: Option<IncompleteDetails>,
    error: Option<ResponseError>,
}

#[derive(Debug, Deserialize)]
struct IncompleteDetails {
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponseError {
    code: Option<String>,
    message: String,
}

#[derive(Debug, Deserialize)]
struct ResponsesUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    input_tokens_details: Option<InputTokensDetails>,
}

impl ResponsesUsage {
    fn cached_tokens(&self) -> Option<u32> {
        self.input_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
    }
}

#[derive(Debug, Deserialize)]
struct InputTokensDetails {
    cached_tokens: Option<u32>,
}

#[cfg(test)]
#[path = "openai_response_test.rs"]
mod tests;
