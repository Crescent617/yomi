use crate::event::ContentChunk;
use crate::types::{FinishReason, Message, ToolDefinition};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::pin::Pin;
use thiserror::Error;

pub mod anthropic;
pub mod gemini;
pub mod openai;
pub mod openai_response;
#[cfg(test)]
pub(crate) mod test_support;
pub mod tool_mode;
pub mod tool_wire;

pub use anthropic::AnthropicProvider;
pub use gemini::GeminiProvider;
pub use openai::OpenAIProvider;
pub use openai_response::OpenAIResponseProvider;
pub use tool_mode::{ToolSupportConfig, ToolWireMode};

/// Default output budget when the model config does not specify one.
/// Reasoning models spend part of this budget on thinking before emitting text
/// or tool arguments, so 8k easily truncates tool calls mid-JSON. Always
/// clamped to remaining context minus the safety buffer in `resolve_request_config`.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 32_768;
/// Headroom for provider formatting and local token-estimation error.
pub const CONTEXT_SAFETY_BUFFER_TOKENS: u32 = 4_096;

/// Estimate request input tokens using the shared token utilities.
pub fn estimate_request_input_tokens(
    messages: &[Arc<Message>],
    tools: &[Arc<ToolDefinition>],
    _config: &ModelConfig,
) -> u32 {
    crate::utils::tokens::estimate_request_input_tokens(messages, tools)
}

/// Resolve a request-specific model config at the call site.
///
/// Providers must not mutate or infer output limits. Callers resolve the limit
/// once from the exact messages/tools they are about to send, then pass the
/// returned config unchanged to the provider. Insufficient remaining context
/// returns [`ProviderError::ContextOverflow`]; contradictory static settings
/// return [`ProviderError::Config`].
pub fn resolve_request_config(
    messages: &[Arc<Message>],
    tools: &[Arc<ToolDefinition>],
    config: &ModelConfig,
) -> Result<ModelConfig, ProviderError> {
    let input_tokens = estimate_request_input_tokens(messages, tools, config);
    let available_output = config
        .context_window
        .saturating_sub(input_tokens)
        .saturating_sub(CONTEXT_SAFETY_BUFFER_TOKENS);
    if available_output == 0 {
        return Err(ProviderError::ContextOverflow(format!(
            "context_window={}, estimated_input={}, safety_buffer={}",
            config.context_window, input_tokens, CONTEXT_SAFETY_BUFFER_TOKENS
        )));
    }

    let requested_max_tokens = config.max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    if requested_max_tokens == 0 {
        return Err(ProviderError::Config(
            "max_tokens must be greater than 0".to_string(),
        ));
    }
    let resolved_max_tokens = requested_max_tokens.min(available_output);
    if let Some(budget) = config.thinking_budget() {
        if budget >= resolved_max_tokens {
            if resolved_max_tokens < requested_max_tokens {
                return Err(ProviderError::ContextOverflow(format!(
                    "remaining output ({resolved_max_tokens}) cannot fit thinking budget ({budget})"
                )));
            }
            return Err(ProviderError::Config(format!(
                "thinking budget ({budget}) must be smaller than max_tokens ({resolved_max_tokens})"
            )));
        }
    }

    let mut resolved = config.clone();
    resolved.max_tokens = Some(resolved_max_tokens);
    Ok(resolved)
}

#[cfg(test)]
#[path = "provider_test.rs"]
mod tests;

/// Global shared HTTP client for all providers.
static HTTP_CLIENT: std::sync::LazyLock<std::sync::Arc<reqwest::Client>> =
    std::sync::LazyLock::new(|| {
        std::sync::Arc::new(
            crate::utils::http::http_client_builder()
                .connect_timeout(std::time::Duration::from_mins(2))
                .build()
                .expect("failed to build global HTTP client"),
        )
    });

/// Get the global shared HTTP client used by all providers.
pub fn http_client() -> std::sync::Arc<reqwest::Client> {
    std::sync::Arc::clone(&HTTP_CLIENT)
}

/// Stream of model events
pub type ModelStream =
    Pin<Box<dyn futures::Stream<Item = Result<ModelStreamItem, ProviderError>> + Send>>;

/// Token usage information from API response
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// Cached tokens (for providers that support prompt caching)
    pub cached_tokens: Option<u32>,
}

impl TokenUsage {
    /// Create a new `TokenUsage`
    pub const fn new(
        prompt_tokens: u32,
        completion_tokens: u32,
        cached_tokens: Option<u32>,
    ) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            cached_tokens,
        }
    }

    /// Get total tokens (prompt + completion)
    pub const fn total_tokens(&self) -> u32 {
        self.prompt_tokens + self.completion_tokens
    }
}

/// Items emitted by model stream
#[derive(Debug, Clone)]
pub enum ModelStreamItem {
    Chunk(ContentChunk),
    /// Incremental tool call update (for UI feedback during argument streaming)
    /// Only contains the newly added fragment, not the accumulated arguments.
    ToolCallDelta {
        id: String,
        name: String,
        /// Newly added argument fragment (delta), not the full accumulated string
        arguments_delta: String,
    },
    /// Complete tool call (final)
    ToolCall(ToolCallRequest),
    Complete,
    Fallback {
        from: String,
        to: String,
    },
    TokenUsage(TokenUsage),
    /// API response metadata (id, `finish_reason`, etc.)
    /// Emitted when the stream ends with the final chunk's metadata
    ResponseMeta {
        /// API response ID (e.g., "chatcmpl-xxx"), if provided by the API
        response_id: Option<String>,
        /// Finish reason (normalized across providers)
        finish_reason: Option<FinishReason>,
    },
}

/// Tool call request from model
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Thought signature from the provider (Gemini `thoughtSignature` on
    /// functionCall parts); carried into the persisted `ToolCall` for replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// Thinking configuration for supported models
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ThinkingConfig {
    /// Enable thinking/reasoning output
    pub enabled: bool,
    /// Maximum tokens for thinking (Anthropic `budget_tokens`)
    pub budget_tokens: u32,
    /// Reasoning effort / output quality level (`low`/`medium`/`high`, plus OpenAI `none`/`minimal`).
    /// Sent whenever set (even with `enabled = false`, e.g. OpenAI `"none"` to disable
    /// server-default reasoning); when `None`, defaults to `"medium"` only if `enabled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ThinkingConfig {
    /// Resolve the OpenAI `reasoning_effort` / Responses `reasoning.effort` value.
    /// `None` omits the field so non-reasoning models (e.g. `gpt-4o`) are unaffected.
    pub fn reasoning_effort(&self) -> Option<String> {
        self.effort
            .clone()
            .or_else(|| self.enabled.then(|| "medium".to_string()))
    }

    /// Whether the resolved effort turns reasoning on (`"none"` explicitly disables it).
    pub fn is_reasoning_active(&self) -> bool {
        self.reasoning_effort().is_some_and(|e| e != "none")
    }
}

/// Structured error detail shared by OpenAI (`error.code`) and Anthropic (`error.type`).
#[derive(Debug, serde::Deserialize)]
struct ApiErrorEnvelope {
    error: Option<ApiErrorDetail>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiErrorDetail {
    /// OpenAI `error.code` (string, or numeric on OpenAI-compatible APIs).
    code: Option<serde_json::Value>,
    /// Anthropic `error.type`; Responses errors can carry both `code` and `type`.
    #[serde(rename = "type")]
    kind: Option<String>,
    param: Option<String>,
    message: Option<String>,
}

impl ApiErrorDetail {
    /// Specific `code` when present, falling back to `type`.
    fn code(&self) -> Option<String> {
        match &self.code {
            Some(serde_json::Value::String(code)) => Some(code.clone()),
            Some(serde_json::Value::Number(code)) => Some(code.to_string()),
            _ => self.kind.clone(),
        }
    }
}

impl ApiErrorEnvelope {
    fn parse(body: &str) -> Option<Self> {
        serde_json::from_str(body).ok()
    }
}

/// Whether a 400 body says one of `params` is unrecognized (as on gpt-4o),
/// rather than an invalid value (e.g. `"none"` on o1) or an unrelated parameter
/// error — dropping the field on the latter would silently change semantics.
pub(crate) fn is_unsupported_param(body: &str, params: &[&str]) -> bool {
    if let Some(envelope) = ApiErrorEnvelope::parse(body) {
        if let Some(detail) = envelope.error {
            if let Some(param) = detail.param.as_deref() {
                if !params.contains(&param) {
                    return false;
                }
            }
            if detail
                .code()
                .as_deref()
                .is_some_and(|c| matches!(c, "unsupported_parameter" | "unknown_parameter"))
            {
                return true;
            }
            return detail
                .message
                .as_deref()
                .is_some_and(|m| is_unrecognized_param_message(m, params));
        }
    }
    is_unrecognized_param_message(body, params)
}

fn is_unrecognized_param_message(message: &str, params: &[&str]) -> bool {
    let lower = message.to_ascii_lowercase();
    params
        .iter()
        .any(|p| lower.contains(&p.to_ascii_lowercase()))
        && (lower.contains("unrecognized request argument")
            || lower.contains("unknown parameter")
            || lower.contains("unsupported parameter")
            || lower.contains("unknown name")
            || lower.contains("cannot find field"))
}

impl Default for ThinkingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            budget_tokens: 2048,
            effort: None,
        }
    }
}

/// Model configuration
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ModelConfig {
    /// 模型的唯一标识名（如 "`claude_sonnet"、"gpt4o`"）
    pub name: String,
    pub provider: crate::config::ModelProvider,
    /// Model identifier sent to the provider API
    pub model_id: String,
    /// API base URL of the provider
    pub endpoint: String,
    /// API key for the provider
    pub api_key: String,
    /// Maximum output tokens per request
    pub max_tokens: Option<u32>,
    /// Sampling temperature
    pub temperature: Option<f32>,
    /// SSE stream read timeout in seconds
    pub sse_timeout_secs: u64,
    pub thinking: ThinkingConfig,
    /// Extra HTTP headers sent with every request
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub headers: HashMap<String, String>,
    /// 该模型对应的上下文窗口大小
    pub context_window: u32,
    /// How active tools are declared on the wire (auto/none/system_tools/etc.).
    #[serde(default)]
    pub tool_support: ToolSupportConfig,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            provider: crate::config::ModelProvider::default(),
            model_id: String::new(),
            endpoint: String::new(),
            api_key: String::new(),
            max_tokens: None,
            temperature: None,
            sse_timeout_secs: 30,
            thinking: ThinkingConfig::default(),
            headers: HashMap::new(),
            context_window: 131_072, // 128k
            tool_support: ToolSupportConfig::default(),
        }
    }
}

impl ModelConfig {
    /// 检查 API key 是否配置
    #[inline]
    pub const fn has_api_key(&self) -> bool {
        !self.api_key.is_empty()
    }

    /// Provider-enforced thinking budget that `max_tokens` must strictly exceed
    /// (Anthropic extended thinking; Gemini `thinkingBudget` must likewise stay
    /// below `maxOutputTokens`). Used by both request budgeting and the
    /// compactor's trigger reserve so the constraint lives in one place.
    pub fn thinking_budget(&self) -> Option<u32> {
        (matches!(
            self.provider,
            crate::config::ModelProvider::Anthropic | crate::config::ModelProvider::Gemini
        ) && self.thinking.enabled)
            .then_some(self.thinking.budget_tokens)
    }
}

/// HTTP error with status code for retry decisions
#[derive(Error, Debug, Clone)]
#[error("HTTP error {status}")]
pub struct HttpError {
    pub status: u16,
    /// Server-provided `Retry-After` hint (seconds form), when present.
    pub retry_after: Option<std::time::Duration>,
}

impl HttpError {
    pub const fn new(status: u16, retry_after: Option<std::time::Duration>) -> Self {
        Self {
            status,
            retry_after,
        }
    }

    /// Returns true if this error is retryable
    /// Retryable: 5xx, 429 rate limit
    /// Not retryable: other 4xx
    pub const fn is_retryable(&self) -> bool {
        matches!(self.status, 429 | 500..=599)
    }
}

/// Parse the `Retry-After` response header (seconds form; the HTTP-date
/// form is not emitted by LLM APIs and is ignored).
pub(crate) fn parse_retry_after(
    headers: &reqwest::header::HeaderMap,
) -> Option<std::time::Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(std::time::Duration::from_secs)
}

/// Build a provider error from a non-2xx response (UTF-8-safe log truncation).
/// Context-window rejections (HTTP 400/413) become [`ProviderError::ContextOverflow`];
/// everything else stays [`ProviderError::Http`] with its `Retry-After` hint.
pub(crate) fn http_error(
    status: reqwest::StatusCode,
    body: &str,
    headers: &reqwest::header::HeaderMap,
) -> ProviderError {
    let truncated: String = body.chars().take(200).collect();
    let suffix = if body.chars().count() > 200 {
        "... (truncated)"
    } else {
        ""
    };
    tracing::error!("Provider API error: {status} - {truncated}{suffix}");

    if status == reqwest::StatusCode::BAD_REQUEST
        || status == reqwest::StatusCode::PAYLOAD_TOO_LARGE
    {
        let detail = ApiErrorEnvelope::parse(body).and_then(|e| e.error);
        let code = detail.as_ref().and_then(ApiErrorDetail::code);
        let message = detail
            .and_then(|d| d.message)
            .unwrap_or_else(|| body.to_string());
        if is_context_overflow_rejection(code.as_deref(), &message) {
            return ProviderError::ContextOverflow(message);
        }
    }

    ProviderError::Http(HttpError::new(status.as_u16(), parse_retry_after(headers)))
}

/// Shared classification of provider error codes (OpenAI `code` / Anthropic `type`).
pub(crate) fn is_transient_api_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "server_error"
                | "internal_server_error"
                | "api_error"
                | "rate_limit_exceeded"
                | "rate_limited"
                | "rate_limit_error"
                | "overloaded"
                | "overloaded_error"
                | "service_unavailable"
                | "temporarily_unavailable"
                | "timeout"
                | "api_timeout_error"
        )
    )
}

fn is_context_overflow_code(code: &str) -> bool {
    matches!(
        code.to_ascii_lowercase().as_str(),
        "context_length_exceeded" | "input_too_long" | "prompt_too_long" | "request_too_large"
    )
}

fn is_context_overflow_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("context_length_exceeded")
        || message.contains("input_too_long")
        || message.contains("context window")
        || message.contains("context length")
        || message.contains("maximum context")
        || message.contains("max context")
        || message.contains("input tokens exceed")
        || message.contains("input exceeds")
        || message.contains("prompt is too long")
        || message.contains("insufficient context")
}

fn is_context_overflow_rejection(code: Option<&str>, message: &str) -> bool {
    code.is_some_and(is_context_overflow_code) || is_context_overflow_message(message)
}

/// Provider error type using thiserror
#[derive(Error, Debug, Clone)]
pub enum ProviderError {
    /// HTTP error with status code (retryable based on code)
    #[error("{0}")]
    Http(#[from] HttpError),

    /// Request building or sending failed
    #[error("{0}")]
    Request(String),

    /// SSE/streaming error
    #[error("SSE error: {0}")]
    Sse(String),

    /// Timeout error
    #[error("{0}")]
    Timeout(String),

    /// JSON parse error
    #[error("Parse error: {0}")]
    Parse(String),

    /// API response error with provider code and explicit retry classification
    #[error("API error: {message}")]
    Api {
        code: Option<String>,
        message: String,
        retryable: bool,
    },

    /// Input exceeded the context window, or remaining context cannot fit the
    /// configured output/thinking budget. Trimming history can make room.
    #[error("Context overflow: {0}")]
    ContextOverflow(String),

    /// Configuration error
    #[error("Configuration error: {0}")]
    Config(String),
}

impl ProviderError {
    /// Classify a provider-reported API error (HTTP body or in-stream error event).
    pub(crate) fn from_api_rejection(
        code: Option<String>,
        message: String,
        retryable: bool,
    ) -> Self {
        if is_context_overflow_rejection(code.as_deref(), &message) {
            Self::ContextOverflow(message)
        } else {
            Self::Api {
                code,
                message,
                retryable,
            }
        }
    }

    /// Returns true when the request exceeded the context window or remaining
    /// context cannot fit the configured output budget.
    pub const fn is_context_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(_))
    }

    /// Returns true if this error is retryable
    pub const fn is_retryable(&self) -> bool {
        match self {
            ProviderError::Http(e) => e.is_retryable(),
            ProviderError::Timeout(_) | ProviderError::Request(_) | ProviderError::Sse(_) => true,
            ProviderError::Api { retryable, .. } => *retryable,
            ProviderError::ContextOverflow(_)
            | ProviderError::Parse(_)
            | ProviderError::Config(_) => false,
        }
    }

    /// Server-provided retry delay hint (`Retry-After` header), when present.
    pub const fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            ProviderError::Http(e) => e.retry_after,
            _ => None,
        }
    }
}

impl From<reqwest::Error> for ProviderError {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() {
            ProviderError::Timeout("timed out".into())
        } else if let Some(status) = e.status() {
            // reqwest::Error carries no response headers — no Retry-After.
            ProviderError::Http(HttpError::new(status.as_u16(), None))
        } else {
            ProviderError::Request(root_cause_message(&e))
        }
    }
}

/// Message for retry/log surfaces: wrapper layers around a transport
/// failure tend to be boilerplate ("error sending request for url …"),
/// while the deepest source names the actual cause.
pub(crate) fn root_cause_message<E: std::error::Error + ?Sized>(e: &E) -> String {
    let mut cause = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        cause = s.to_string();
        src = s.source();
    }
    cause
}

use std::sync::Arc;

/// Core trait for model providers
#[async_trait]
pub trait Provider: Send + Sync {
    async fn stream(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        config: &ModelConfig,
    ) -> Result<ModelStream, ProviderError>;

    fn supports_streaming(&self) -> bool {
        true
    }

    fn name(&self) -> &str;
}

/// A provider that always returns a configuration error (no API key).
/// Used so the GUI can start even when the API key is missing.
#[derive(Debug)]
pub struct NoKeyProvider;

#[async_trait]
impl Provider for NoKeyProvider {
    async fn stream(
        &self,
        _messages: &[Arc<Message>],
        _tools: &[Arc<ToolDefinition>],
        _config: &ModelConfig,
    ) -> Result<ModelStream, ProviderError> {
        tracing::error!("NoKeyProvider.stream called — API key not configured");
        Err(ProviderError::Config(
            "API key not configured. Please set it via the config editor or environment variable."
                .into(),
        ))
    }

    fn name(&self) -> &'static str {
        "no-key"
    }
}
