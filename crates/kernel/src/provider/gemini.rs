//! Google Gemini native protocol provider (`generateContent` / `streamGenerateContent`).
//!
//! Wire shape: `POST {endpoint}/v1beta/models/{model_id}:streamGenerateContent?alt=sse`
//! with the `x-goog-api-key` header. System prompts go into `systemInstruction`,
//! tools into `tools[].functionDeclarations`, and thinking models take
//! `generationConfig.thinkingConfig` (`thinkingBudget` must stay below
//! `maxOutputTokens`; it and `thinkingLevel` are mutually exclusive, the
//! latter carrying the effort level when set).
//! Tool results travel as `functionResponse` parts in
//! `"function"`-role contents; thought summaries are replayed as parts with
//! `thought: true` so 2.5-pro conversations stay continuous.

use super::{is_transient_api_code, is_unsupported_param, root_cause_message};
use crate::event::ContentChunk;
use crate::provider::{
    http_error, ModelConfig, ModelStream, ModelStreamItem, Provider, ProviderError, ToolCallRequest,
};
use crate::types::{ContentBlock, FinishReason, Message, Role, ToolDefinition};
use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::stream::{self, StreamExt, TryStreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

/// Default endpoint for the Gemini API.
const DEFAULT_ENDPOINT: &str = "https://generativelanguage.googleapis.com";
/// Stream transformer idle timeout: SSE -> ModelStreamItem.
const IDLE_TIMEOUT: Duration = Duration::from_mins(2);

/// Process-wide sequence for generated `tool_call_id`s. Each round builds a
/// fresh `GeminiChunkAssembler`, so without this every round would reuse
/// `gemini-fn-{part index}` (always `gemini-fn-0` for a single call) and the
/// id->name lookup in `convert_contents` would rewrite every historical
/// `functionResponse.name` to the latest tool's name — wrong semantics and a
/// guaranteed implicit KV-cache miss on every tool switch.
static TOOL_CALL_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct GeminiProvider {
    client: Arc<Client>,
    name: String,
}

impl GeminiProvider {
    pub fn new() -> crate::types::Result<Self> {
        Ok(Self {
            client: crate::provider::http_client(),
            name: "gemini".to_string(),
        })
    }

    /// Merge all system-role text into a single `systemInstruction` content.
    fn convert_system_instruction(messages: &[Arc<Message>]) -> Option<GeminiContent> {
        let parts: Vec<GeminiPart> = messages
            .iter()
            .filter(|m| m.role == Role::System)
            .flat_map(|m| {
                m.content.iter().filter_map(|c| match c {
                    ContentBlock::Text { text } if !text.is_empty() => {
                        Some(GeminiPart::text(text.clone()))
                    }
                    _ => None,
                })
            })
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(GeminiContent {
                role: "system".to_string(),
                parts,
            })
        }
    }

    /// Convert conversation messages to Gemini `contents`.
    ///
    /// Roles map to `user`/`model` (tool results ride in `user` contents as
    /// `functionResponse` parts — the gateway rejects role `function`).
    /// Adjacent same-role contents are merged to satisfy strict
    /// user/model alternation, except `functionResponse`-bearing contents,
    /// which always stay in their own turn.
    fn convert_contents(messages: &[Arc<Message>]) -> Vec<GeminiContent> {
        // tool_call_id -> tool name, for naming `functionResponse` parts.
        let mut names_by_call_id: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::new();
        for m in messages.iter() {
            if let Some(calls) = &m.tool_calls {
                for c in calls {
                    names_by_call_id.insert(c.id.as_str(), c.name.as_str());
                }
            }
        }

        let mut out: Vec<GeminiContent> = Vec::with_capacity(messages.len());
        for m in messages.iter() {
            if matches!(m.role, Role::System | Role::Internal) {
                continue;
            }
            let content = if m.role == Role::Tool {
                Self::convert_tool_message(m, &names_by_call_id)
            } else {
                Self::convert_one_message(m)
            };
            if content.parts.is_empty() {
                continue;
            }
            if let Some(last) = out.last_mut() {
                // Never merge functionResponse-bearing contents into a
                // neighbor: the gateway expects each functionResponse in its
                // own user turn, not mixed with adjacent text.
                let mergeable = last.role == content.role
                    && !last.parts.iter().any(|p| p.function_response.is_some())
                    && !content.parts.iter().any(|p| p.function_response.is_some());
                if mergeable {
                    last.parts.extend(content.parts);
                    continue;
                }
            }
            out.push(content);
        }
        out
    }

    fn convert_one_message(m: &Message) -> GeminiContent {
        let mut parts: Vec<GeminiPart> = Vec::new();
        for c in &m.content {
            match c {
                ContentBlock::Text { text } if !text.is_empty() => {
                    parts.push(GeminiPart::text(text.clone()));
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } if !thinking.is_empty() => {
                    // Thought summaries must be replayed with `thought: true`
                    // and their thoughtSignature or thinking gateways reject
                    // the follow-up request.
                    parts.push(GeminiPart::thought(thinking.clone(), signature.clone()));
                }
                ContentBlock::ImageUrl { image_url } => {
                    if let Some((mime_type, data)) = parse_data_url(&image_url.url) {
                        parts.push(GeminiPart {
                            text: None,
                            inline_data: Some(GeminiInlineData { mime_type, data }),
                            function_call: None,
                            function_response: None,
                            thought: None,
                            thought_signature: None,
                        });
                    } else {
                        // Non-data URLs are not forwarded; make the drop visible.
                        tracing::warn!(
                            "Gemini provider only supports inline (data URL) images; dropping {}",
                            image_url.url.chars().take(80).collect::<String>()
                        );
                        parts.push(GeminiPart::text(format!(
                            "[image omitted: {}]",
                            image_url.url
                        )));
                    }
                }
                _ => {}
            }
        }

        if let Role::Assistant = m.role {
            if let Some(calls) = &m.tool_calls {
                for call in calls {
                    parts.push(GeminiPart {
                        text: None,
                        inline_data: None,
                        function_call: Some(GeminiFunctionCall {
                            // History replay: the id is not echoed (the
                            // functionResponse pairing is positional).
                            id: None,
                            name: Some(call.name.clone()),
                            args: Some(call.arguments.clone()),
                        }),
                        function_response: None,
                        thought: None,
                        // Thinking gateways enforce thoughtSignature on
                        // replayed functionCall parts (same part it was
                        // generated on).
                        thought_signature: call.signature.clone(),
                    });
                }
            }
        }

        if matches!(m.role, Role::User) && parts.is_empty() {
            parts.push(GeminiPart::text("(no output)".to_string()));
        }

        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "model",
            Role::Tool | Role::System | Role::Internal => {
                unreachable!("filtered or handled by caller")
            }
        };
        GeminiContent {
            role: role.to_string(),
            parts,
        }
    }

    fn convert_tool_result_text(m: &Message) -> String {
        let text: String = m
            .content
            .iter()
            .filter_map(|c| c.as_text())
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            "(no output)".to_string()
        } else {
            text
        }
    }

    /// `functionResponse` part for a tool message. The tool name comes from the
    /// originating assistant `tool_calls` entry (matched by `tool_call_id`).
    fn convert_tool_message(
        m: &Message,
        names_by_call_id: &std::collections::HashMap<&str, &str>,
    ) -> GeminiContent {
        let name = m
            .tool_call_id
            .as_deref()
            .and_then(|id| names_by_call_id.get(id).copied())
            .unwrap_or("tool")
            .to_string();
        GeminiContent {
            // Gemini's only valid roles are user/model; functionResponse
            // parts travel inside a "user" content (verified against the
            // gateway: role "function" is rejected).
            role: "user".to_string(),
            parts: vec![GeminiPart {
                text: None,
                inline_data: None,
                function_call: None,
                function_response: Some(GeminiFunctionResponse {
                    name,
                    response: serde_json::json!({
                        "result": Self::convert_tool_result_text(m),
                    }),
                }),
                thought: None,
                thought_signature: None,
            }],
        }
    }

    fn convert_tools(tools: &[Arc<ToolDefinition>]) -> Option<Vec<GeminiTool>> {
        if tools.is_empty() {
            return None;
        }
        Some(vec![GeminiTool {
            function_declarations: tools
                .iter()
                .map(|t| GeminiFunctionDeclaration {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters: normalize_parameters(&t.parameters),
                })
                .collect(),
        }])
    }
}

#[async_trait]
impl Provider for GeminiProvider {
    async fn stream(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        config: &ModelConfig,
    ) -> std::result::Result<ModelStream, ProviderError> {
        let base = if config.endpoint.is_empty() {
            DEFAULT_ENDPOINT
        } else {
            config.endpoint.trim_end_matches('/')
        };
        let url = format!(
            "{base}/v1beta/models/{}:streamGenerateContent?alt=sse",
            config.model_id
        );

        tracing::debug!(
            "Gemini API request: model={}, messages={}, tools={}, thinking={}",
            config.model_id,
            messages.len(),
            tools.len(),
            config.thinking.enabled
        );

        let messages = &crate::utils::image::cap_request_images(
            messages,
            crate::utils::image::MAX_REQUEST_IMAGES,
        );

        let build_body = |with_thinking: bool| GeminiRequest {
            contents: Self::convert_contents(messages),
            system_instruction: Self::convert_system_instruction(messages),
            tools: Self::convert_tools(tools),
            generation_config: GeminiGenerationConfig {
                max_output_tokens: config.max_tokens,
                temperature: config.temperature,
                thinking_config: (with_thinking && config.thinking.enabled).then(|| {
                    // Gemini rejects sending both fields ("You can only set
                    // only one of thinking budget and thinking level"):
                    // thinkingLevel carries the effort when configured,
                    // thinkingBudget remains the fallback otherwise.
                    let thinking_level = config
                        .thinking
                        .effort
                        .as_deref()
                        .filter(|e| !e.eq_ignore_ascii_case("none"))
                        .map(str::to_ascii_uppercase);
                    GeminiThinkingConfig {
                        thinking_budget: thinking_level
                            .is_none()
                            .then_some(config.thinking.budget_tokens),
                        thinking_level,
                        include_thoughts: true,
                    }
                }),
            },
        };

        let send = |body: &GeminiRequest| {
            let req = self
                .client
                .post(&url)
                .header("x-goog-api-key", &config.api_key)
                .header("Content-Type", "application/json")
                .json(body);
            config
                .headers
                .iter()
                .fold(req, |req, (k, v)| req.header(k, v))
                .send()
        };

        let mut request_body = build_body(true);
        let mut response = send(&request_body).await?;

        // Thinking is only available on 2.5+ models; older models reject the
        // field with 400 — retry without it like OpenAI `reasoning_effort`.
        if response.status() == reqwest::StatusCode::BAD_REQUEST
            && request_body.generation_config.thinking_config.is_some()
        {
            let status = response.status();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            if is_unsupported_param(&text, &["thinkingConfig", "thinking_config", "thinking"]) {
                tracing::debug!("Gemini endpoint rejected thinkingConfig; retrying without it");
                request_body = build_body(false);
                response = send(&request_body).await?;
            } else {
                return Err(http_error(status, &text, &headers));
            }
        }
        if !response.status().is_success() {
            let status = response.status();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            return Err(http_error(status, &text, &headers));
        }

        tracing::debug!("Gemini API response received, starting stream processing");

        let eventsource = response.bytes_stream().eventsource();

        let stream = stream::try_unfold(
            (
                eventsource,
                GeminiChunkAssembler::new(),
                tokio::time::Instant::now(),
            ),
            |(mut eventsource, mut assembler, last_content_time)| async move {
                loop {
                    if assembler.finished {
                        return Ok(None);
                    }
                    let elapsed = last_content_time.elapsed();
                    let Some(remaining) = IDLE_TIMEOUT.checked_sub(elapsed) else {
                        tracing::error!(
                            "Gemini SSE content stall: no content for {}s",
                            elapsed.as_secs()
                        );
                        return Err(ProviderError::Timeout(format!(
                            "Content stall: no meaningful data received for {} seconds",
                            elapsed.as_secs()
                        )));
                    };
                    match timeout(remaining, eventsource.try_next()).await {
                        Ok(Ok(Some(event))) => {
                            let items = assembler.process(&event.data)?;
                            if !items.is_empty() {
                                return Ok(Some((
                                    items,
                                    (eventsource, assembler, tokio::time::Instant::now()),
                                )));
                            }
                        }
                        // Gemini's SSE stream has no [DONE] marker; EOF after a
                        // finishReason is the normal terminator.
                        Ok(Ok(None)) => {
                            let items = assembler.finish_stream("EOF")?;
                            return Ok(Some((items, (eventsource, assembler, last_content_time))));
                        }
                        Ok(Err(e)) => {
                            tracing::error!("Gemini SSE error: {}", e);
                            return Err(ProviderError::Sse(root_cause_message(&e)));
                        }
                        Err(_) => {
                            tracing::error!(
                                "Gemini SSE idle timeout after {}s",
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

/// Map Gemini `finishReason` strings to the normalized `FinishReason`.
fn map_finish_reason(reason: &str) -> Option<FinishReason> {
    match reason {
        "STOP" => Some(FinishReason::Stop),
        "MAX_TOKENS" => Some(FinishReason::MaxTokens),
        "SAFETY"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "RECITATION" => Some(FinishReason::ContentFilter),
        "" => {
            tracing::warn!("empty finishReason");
            None
        }
        other => {
            tracing::warn!("unknown Gemini finishReason {other}");
            Some(FinishReason::Unknown)
        }
    }
}

/// Assembles Gemini SSE chunks into `ModelStreamItem`s.
///
/// Gemini streams `functionCall` args as progressively growing partial JSON
/// objects (re-serialization is not prefix-stable: a growing value or a new
/// key rewrites the tail of the previous serialization), so unlike OpenAI's
/// raw-string fragments there is no safe incremental delta — completed calls
/// are emitted only when the stream terminates (there is no [DONE] marker;
/// EOF after a `finishReason` ends the stream).
struct GeminiChunkAssembler {
    /// Partial function calls by part position within a chunk.
    partials: std::collections::HashMap<usize, PartialFunctionCall>,
    /// Finish reason from the final chunk.
    finish_reason: Option<String>,
    /// Whether the authoritative stream terminator has been processed.
    finished: bool,
}

#[derive(Default)]
struct PartialFunctionCall {
    /// Upstream `functionCall.id` when the gateway provides one.
    id: Option<String>,
    name: Option<String>,
    /// Latest partial args object seen for this call.
    args: Option<Value>,
    /// `thoughtSignature` from the functionCall part (thinking gateways
    /// enforce it on replayed history).
    signature: Option<String>,
}

impl GeminiChunkAssembler {
    fn new() -> Self {
        Self {
            partials: std::collections::HashMap::new(),
            finish_reason: None,
            finished: false,
        }
    }

    fn process(&mut self, data: &str) -> std::result::Result<Vec<ModelStreamItem>, ProviderError> {
        let response: GeminiStreamResponse = match serde_json::from_str(data) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("Failed to parse Gemini SSE chunk: {e} - data: {data}");
                return Ok(Vec::new());
            }
        };

        // In-stream error chunk (mid-stream quota/throttle): surface the real
        // cause instead of degrading to "EOF before final finishReason".
        if let Some(error) = response.error {
            let code = error.code_string();
            let retryable = is_transient_api_code(code.as_deref())
                || error.status.as_deref().is_some_and(|s| {
                    matches!(
                        s,
                        "RESOURCE_EXHAUSTED" | "UNAVAILABLE" | "INTERNAL" | "ABORTED"
                    )
                });
            return Err(ProviderError::from_api_rejection(
                code,
                error.message.unwrap_or_else(|| data.to_string()),
                retryable,
            ));
        }

        // Prompt blocked before generation: fail with the block reason
        // instead of the generic missing-finishReason protocol error.
        if response.candidates.as_ref().is_none_or(|c| c.is_empty()) {
            if let Some(reason) = response
                .prompt_feedback
                .as_ref()
                .and_then(|f| f.block_reason.as_deref())
            {
                return Err(ProviderError::Api {
                    code: Some("prompt_blocked".to_string()),
                    message: format!("promptFeedback.blockReason: {reason}"),
                    retryable: false,
                });
            }
        }

        let mut items = Vec::new();

        if let Some(usage) = response.usage_metadata {
            // Intermediate frames (e.g. proxy-injected SSE frames) may carry
            // only `trafficType` and no `promptTokenCount`; skip the usage
            // item instead of dropping the whole frame (which can carry
            // functionCall parts).
            if let Some(prompt) = usage.prompt_token_count {
                items.push(ModelStreamItem::TokenUsage(
                    crate::provider::TokenUsage::new(
                        prompt,
                        usage.candidates_token_count.unwrap_or(0),
                        usage.cached_content_token_count,
                    ),
                ));
            }
        }

        let Some(candidate) = response.candidates.into_iter().flatten().next() else {
            return Ok(items);
        };

        if let Some(reason) = candidate.finish_reason {
            self.finish_reason = Some(reason);
        }

        if let Some(content) = candidate.content {
            // Part position within the chunk is the call index: progressive
            // args re-arrive at the same position across chunks, and parallel
            // calls appear as multiple parts in one chunk.
            for (index, part) in content.parts.into_iter().enumerate() {
                let part_signature = part.thought_signature.clone();
                if let Some(function_call) = part.function_call {
                    let partial = self.partials.entry(index).or_default();
                    if let Some(id) = function_call.id.filter(|s| !s.is_empty()) {
                        partial.id = Some(id);
                    }
                    if let Some(name) = function_call.name.filter(|s| !s.is_empty()) {
                        partial.name = Some(name);
                    }
                    if part_signature.is_some() {
                        partial.signature = part_signature;
                    }
                    if let Some(args) = function_call.args {
                        // Keep the latest partial args object; only the final
                        // ToolCall is authoritative (re-serialization of the
                        // growing object is not prefix-stable, so no safe
                        // incremental delta exists for UI streaming).
                        partial.args = Some(args);
                    }
                } else if part.thought == Some(true) {
                    if let Some(text) = part.text.filter(|t| !t.is_empty()) {
                        items.push(ModelStreamItem::Chunk(ContentChunk::Thinking {
                            thinking: text,
                            signature: part.thought_signature,
                        }));
                    }
                } else if let Some(text) = part.text {
                    if !text.is_empty() {
                        items.push(ModelStreamItem::Chunk(ContentChunk::Text(text)));
                    }
                }
            }
        }

        Ok(items)
    }

    fn finish_stream(
        &mut self,
        end: &str,
    ) -> std::result::Result<Vec<ModelStreamItem>, ProviderError> {
        if self.finish_reason.is_none() {
            return Err(ProviderError::Sse(format!(
                "protocol error: {end} before final finishReason"
            )));
        }
        self.finished = true;
        Ok(self.finish())
    }

    fn finish(&mut self) -> Vec<ModelStreamItem> {
        let mut items = Vec::new();

        // Unique across rounds (see TOOL_CALL_SEQ): the id keys the
        // id->tool-name lookup used to name replayed functionResponse parts.
        let seq = TOOL_CALL_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut indices: Vec<_> = self.partials.keys().copied().collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(partial) = self.partials.remove(&idx) {
                if let (Some(name), Some(args)) = (partial.name, partial.args) {
                    items.push(ModelStreamItem::ToolCall(ToolCallRequest {
                        // Prefer the upstream functionCall.id; the generated
                        // fallback stays unique across rounds (TOOL_CALL_SEQ)
                        // so the id->name lookup never collides.
                        id: partial
                            .id
                            .unwrap_or_else(|| format!("gemini-fn-{seq}-{idx}")),
                        name,
                        arguments: args,
                        signature: partial.signature,
                    }));
                }
            }
        }

        // Gemini reports "STOP" even when the turn ends on functionCall parts;
        // normalize to ToolCalls so the agent-level consistency check passes.
        let has_calls = items
            .iter()
            .any(|i| matches!(i, ModelStreamItem::ToolCall(_)));
        let finish_reason = self
            .finish_reason
            .take()
            .and_then(|r| map_finish_reason(&r));
        let finish_reason = match (finish_reason, has_calls) {
            (Some(FinishReason::Stop), true) => Some(FinishReason::ToolCalls),
            (other, _) => other,
        };
        items.push(ModelStreamItem::ResponseMeta {
            response_id: None,
            finish_reason,
        });
        items.push(ModelStreamItem::Complete);
        items
    }
}

/// Parse a `data:image/{format};base64,{data}` URL into (mime_type, data).
fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:image/")?;
    let (format, data) = rest.split_once(";base64,")?;
    Some((format!("image/{format}"), data.to_string()))
}

/// Gemini rejects function-declaration schemas with JSON-Schema-only keys:
/// `additionalProperties` and `$schema` are not fields of its Schema type
/// (gateway: 'Unknown name "additionalProperties"'), and JSON-Schema union
/// types (`type: ["integer", "null"]`) are not valid values for its `type`
/// enum. Strip the unsupported keys recursively through `properties`/`items`,
/// ensure the top level names an object type (common for MCP tools), and
/// collapse union types into a single `type` plus `nullable: true` (or
/// `anyOf` when several non-null types remain).
fn normalize_parameters(params: &Value) -> Value {
    let mut params = params.clone();
    strip_unsupported_schema_keys(&mut params);
    params
}

fn strip_unsupported_schema_keys(value: &mut Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    obj.remove("$schema");
    obj.remove("additionalProperties");
    if obj.get("type").is_none() && obj.contains_key("properties") {
        obj.insert("type".to_string(), Value::String("OBJECT".to_string()));
    }
    collapse_union_type(obj);
    for child in obj.values_mut() {
        strip_unsupported_schema_keys(child);
    }
}

/// `type: ["integer", "null"]` -> `type: "integer", nullable: true`.
/// Several non-null types -> `anyOf: [{type: A}, {type: B}]` (plus
/// `nullable: true` when "null" was one of the union members).
fn collapse_union_type(obj: &mut serde_json::Map<String, Value>) {
    let Some(arr) = obj.get("type").and_then(Value::as_array) else {
        return;
    };
    let mut types: Vec<Value> = Vec::new();
    let mut nullable = false;
    for t in arr {
        if t.as_str() == Some("null") {
            nullable = true;
        } else if !types.contains(t) {
            types.push(t.clone());
        }
    }
    match types.len() {
        0 => {
            obj.remove("type");
        }
        1 => {
            obj.insert("type".to_string(), types.into_iter().next().unwrap());
        }
        _ => {
            obj.remove("type");
            obj.insert(
                "anyOf".to_string(),
                Value::Array(
                    types
                        .into_iter()
                        .map(|t| serde_json::json!({ "type": t }))
                        .collect(),
                ),
            );
        }
    }
    if nullable {
        obj.entry("nullable").or_insert(Value::Bool(true));
    }
}

// Gemini API wire types (camelCase per the REST reference).

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<GeminiTool>>,
    generation_config: GeminiGenerationConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiContent {
    role: String,
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_data: Option<GeminiInlineData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<GeminiFunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<GeminiFunctionResponse>,
    /// `true` marks a thought summary (2.5-pro); must be replayed as-is.
    #[serde(skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
    /// Signature of a thought or functionCall part; thinking gateways enforce
    /// its presence on replayed history.
    #[serde(skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
}

impl GeminiPart {
    fn text(text: String) -> Self {
        Self {
            text: Some(text),
            inline_data: None,
            function_call: None,
            function_response: None,
            thought: None,
            thought_signature: None,
        }
    }

    fn thought(text: String, signature: Option<String>) -> Self {
        Self {
            text: Some(text),
            inline_data: None,
            function_call: None,
            function_response: None,
            thought: Some(true),
            thought_signature: signature,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiInlineData {
    mime_type: String,
    data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionCall {
    /// Present on 3.x responses; the most stable `tool_call_id` source
    /// (generated ids only fill in when the gateway omits it).
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionResponse {
    name: String,
    response: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiTool {
    function_declarations: Vec<GeminiFunctionDeclaration>,
}

#[derive(Debug, Serialize)]
struct GeminiFunctionDeclaration {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_config: Option<GeminiThinkingConfig>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiThinkingConfig {
    /// Fallback when no effort level is configured; mutually exclusive with
    /// `thinking_level` on the wire (Gemini 400s when both are set).
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_budget: Option<u32>,
    /// Gemini 3.x effort level (LOW/MEDIUM/HIGH/MINIMAL/XHIGH/DYNAMIC);
    /// omitted for pre-3.x models that only know `thinkingBudget`.
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<String>,
    include_thoughts: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiStreamResponse {
    candidates: Option<Vec<GeminiCandidate>>,
    usage_metadata: Option<GeminiUsageMetadata>,
    /// Mid-stream error chunk (`{"error": {...}}`); surfaced as `ProviderError`.
    error: Option<GeminiStreamError>,
    /// Set instead of candidates when the prompt is blocked before generation.
    prompt_feedback: Option<GeminiPromptFeedback>,
}

/// Google API error shape (`error.code` may be numeric; `error.status` is the
/// canonical enum name like `RESOURCE_EXHAUSTED`).
#[derive(Debug, Deserialize)]
struct GeminiStreamError {
    code: Option<serde_json::Value>,
    message: Option<String>,
    status: Option<String>,
}

impl GeminiStreamError {
    fn code_string(&self) -> Option<String> {
        match &self.code {
            Some(serde_json::Value::String(code)) => Some(code.clone()),
            Some(serde_json::Value::Number(code)) => Some(code.to_string()),
            _ => self.status.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPromptFeedback {
    block_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: Option<GeminiContent>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadata {
    /// Optional: intermediate frames (e.g. Neon proxy SSE frames) carry only
    /// `trafficType`, no `promptTokenCount`.
    prompt_token_count: Option<u32>,
    candidates_token_count: Option<u32>,
    cached_content_token_count: Option<u32>,
}

#[cfg(test)]
#[path = "gemini_test.rs"]
mod tests;
