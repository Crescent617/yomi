use super::*;
use crate::types::Message;
use std::sync::Arc;

fn config(context_window: u32, max_tokens: Option<u32>) -> ModelConfig {
    ModelConfig {
        max_tokens,
        context_window,
        ..ModelConfig::default()
    }
}

#[test]
fn provider_error_context_overflow_classification() {
    for (code, message) in [
        (Some("context_length_exceeded"), "too long"),
        (Some("request_too_large"), "request_too_large"),
        (None, "context window exceeded"),
        (None, "maximum context length is 128k"),
        (None, "input tokens exceed the model's maximum"),
    ] {
        let err =
            ProviderError::from_api_rejection(code.map(str::to_string), message.to_string(), false);
        assert!(err.is_context_overflow(), "{err}");
        assert!(!err.is_retryable());
    }

    let transient = ProviderError::from_api_rejection(
        Some("overloaded_error".to_string()),
        "overloaded".to_string(),
        is_transient_api_code(Some("overloaded_error")),
    );
    assert!(!transient.is_context_overflow());
    assert!(transient.is_retryable());
}

#[test]
fn resolve_request_config_uses_default_and_tool_estimate() {
    let messages = vec![Arc::new(Message::user("hello"))];
    let tools = vec![Arc::new(ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        estimated_tokens: 123,
    })];

    let model_config = config(100_000, None);
    let resolved = resolve_request_config(&messages, &tools, &model_config)
        .expect("enough context should remain");
    assert_eq!(resolved.max_tokens, Some(DEFAULT_MAX_OUTPUT_TOKENS));
    assert!(estimate_request_input_tokens(&messages, &tools, &model_config) >= 123);
}

#[test]
fn resolve_request_config_caps_custom_value_to_remaining_context() {
    let messages = vec![Arc::new(Message::user("x".repeat(3_000)))];
    let model_config = config(10_000, Some(9_000));
    let input_tokens = estimate_request_input_tokens(&messages, &[], &model_config);
    let resolved = resolve_request_config(&messages, &[], &model_config)
        .expect("some output context should remain");
    assert_eq!(
        resolved.max_tokens,
        Some(10_000 - input_tokens - CONTEXT_SAFETY_BUFFER_TOKENS)
    );
}

#[test]
fn resolve_request_config_errors_when_safety_buffer_exhausts_context() {
    let messages = vec![Arc::new(Message::user("x".repeat(30_000)))];
    let error = resolve_request_config(&messages, &[], &config(10_000, None))
        .expect_err("request must not be sent without output space");
    assert!(matches!(error, ProviderError::ContextOverflow(_)));
}

#[test]
fn anthropic_thinking_budget_must_fit_resolved_output() {
    let model_config = ModelConfig {
        provider: crate::config::ModelProvider::Anthropic,
        context_window: 6_000,
        thinking: ThinkingConfig {
            enabled: true,
            budget_tokens: 2_048,
            effort: None,
        },
        ..ModelConfig::default()
    };
    let error = resolve_request_config(
        &[Arc::new(Message::user("x".repeat(4_000)))],
        &[],
        &model_config,
    )
    .expect_err("thinking budget must fit resolved max_tokens");
    assert!(matches!(error, ProviderError::ContextOverflow(_)));
}

#[test]
fn resolve_request_config_rejects_explicit_zero_max_tokens() {
    let messages = vec![Arc::new(Message::user("hello"))];
    let error = resolve_request_config(&messages, &[], &config(100_000, Some(0)))
        .expect_err("zero max_tokens must not reach a provider");
    assert!(matches!(error, ProviderError::Config(_)));
}

#[test]
fn parse_retry_after_reads_seconds_form() {
    use reqwest::header::{HeaderMap, RETRY_AFTER};

    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, "12".parse().unwrap());
    assert_eq!(
        super::parse_retry_after(&headers),
        Some(std::time::Duration::from_secs(12))
    );

    // Non-numeric forms (e.g. HTTP-date) are ignored.
    headers.insert(
        RETRY_AFTER,
        "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
    );
    assert_eq!(super::parse_retry_after(&headers), None);

    assert_eq!(super::parse_retry_after(&HeaderMap::new()), None);
}

#[test]
fn http_error_carries_retry_after_into_provider_error() {
    let error = ProviderError::Http(HttpError::new(
        429,
        Some(std::time::Duration::from_secs(30)),
    ));
    assert!(error.is_retryable());
    assert_eq!(
        error.retry_after(),
        Some(std::time::Duration::from_secs(30))
    );

    let other = ProviderError::Timeout("stall".into());
    assert_eq!(other.retry_after(), None);
}

#[tokio::test]
async fn reqwest_error_surfaces_cause_not_url_boilerplate() {
    // Port 9 (discard) is virtually never bound; connect fails fast and
    // offline. The display must name the cause, not reqwest's
    // "error sending request for url (…)" boilerplate.
    let err = reqwest::get("http://127.0.0.1:9/").await.unwrap_err();
    let msg = ProviderError::from(err).to_string();
    assert!(!msg.contains("error sending request"), "got: {msg}");
    assert!(!msg.contains("Request failed"), "got: {msg}");
}

#[test]
fn provider_error_display_has_no_doubled_prefix() {
    // Category prefix lives either in the template or in the message, never both.
    assert_eq!(
        ProviderError::Timeout("timed out".into()).to_string(),
        "timed out"
    );
    assert_eq!(ProviderError::Request("boom".into()).to_string(), "boom");
    assert_eq!(
        ProviderError::Sse("boom".into()).to_string(),
        "SSE error: boom"
    );
}

#[test]
fn api_error_display_drops_option_code_noise() {
    // `{code:?}` would print `Some("rate_limited")`, hiding the message
    // behind debug noise on tight surfaces like status card titles.
    let err = ProviderError::Api {
        code: Some("rate_limited".into()),
        message: "Rate limit reached".into(),
        retryable: true,
    };
    assert_eq!(err.to_string(), "API error: Rate limit reached");
}

#[test]
fn root_cause_message_drills_to_deepest_source() {
    #[derive(Debug)]
    struct Wrap(
        &'static str,
        Option<Box<dyn std::error::Error + Send + Sync>>,
    );
    impl std::fmt::Display for Wrap {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for Wrap {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match &self.1 {
                Some(e) => Some(e.as_ref()),
                None => None,
            }
        }
    }
    let leaf = Wrap("connection refused", None);
    let mid = Wrap("tcp connect error", Some(Box::new(leaf)));
    let top = Wrap(
        "error sending request for url (http://x)",
        Some(Box::new(mid)),
    );
    assert_eq!(root_cause_message(&top), "connection refused");
    // No source: falls back to the error's own message.
    let bare = Wrap("weird failure", None);
    assert_eq!(root_cause_message(&bare), "weird failure");
}

#[test]
fn reasoning_effort_explicit_none_wins_over_disabled() {
    use crate::provider::ThinkingConfig;

    let disabled = ThinkingConfig {
        enabled: false,
        effort: None,
        ..Default::default()
    };
    assert_eq!(disabled.reasoning_effort(), None);
    assert!(!disabled.is_reasoning_active());

    let enabled = ThinkingConfig {
        enabled: true,
        effort: None,
        ..Default::default()
    };
    assert_eq!(enabled.reasoning_effort(), Some("medium".to_string()));
    assert!(enabled.is_reasoning_active());

    let explicit_none = ThinkingConfig {
        enabled: false,
        effort: Some("none".to_string()),
        ..Default::default()
    };
    assert_eq!(explicit_none.reasoning_effort(), Some("none".to_string()));
    assert!(!explicit_none.is_reasoning_active());
}

#[test]
fn anthropic_thinking_budget_clamped_by_context_is_overflow() {
    use crate::config::ModelProvider;
    use crate::provider::ThinkingConfig;

    let messages = vec![Arc::new(Message::user("x".repeat(56_000)))];
    let mut model_config = ModelConfig {
        provider: ModelProvider::Anthropic,
        context_window: 20_000,
        max_tokens: None, // default 32,768 > 2,048 budget; only context clamps it
        thinking: ThinkingConfig {
            enabled: true,
            budget_tokens: 2_048,
            effort: None,
        },
        ..Default::default()
    };
    let err = resolve_request_config(&messages, &[], &model_config)
        .expect_err("remaining output is smaller than thinking budget");
    assert!(
        err.is_context_overflow(),
        "context-clamped thinking budget must allow trim-and-retry: {err}"
    );

    // Static misconfiguration: explicit max_tokens <= budget_tokens even with
    // an empty history is not fixable by trimming.
    model_config.max_tokens = Some(2_048);
    let err = resolve_request_config(&[], &[], &model_config)
        .expect_err("explicit max_tokens equal to thinking budget is invalid");
    assert!(!err.is_context_overflow(), "{err}");
}

#[test]
fn unsupported_reasoning_param_ignores_invalid_values_and_other_params() {
    use crate::provider::is_unsupported_param;

    let reasoning_params = &["reasoning", "reasoning_effort"];
    assert!(is_unsupported_param(
        r#"{"error":{"message":"Unrecognized request argument supplied: reasoning_effort"}}"#,
        reasoning_params,
    ));
    assert!(is_unsupported_param(
        r#"{"error":{"param":"reasoning","code":"unsupported_parameter","message":"Unsupported parameter"}}"#,
        reasoning_params,
    ));
    // Invalid enum value (e.g. "none" on o1): dropping the field would
    // silently re-enable server-default reasoning, so do not retry.
    assert!(!is_unsupported_param(
        r#"{"error":{"param":"reasoning_effort","code":"unsupported_value","message":"Unsupported value: 'reasoning_effort' does not support 'none'"}}"#,
        reasoning_params,
    ));
    // Unrelated parameter whose message mentions reasoning.
    assert!(!is_unsupported_param(
        r#"{"error":{"param":"temperature","message":"temperature is unsupported for reasoning models"}}"#,
        reasoning_params,
    ));
    assert!(!is_unsupported_param(
        r#"{"error":{"message":"prompt is too long for this reasoning model"}}"#,
        reasoning_params,
    ));
}

#[test]
fn http_error_truncates_multibyte_body_without_panic() {
    let body = "错".repeat(200); // 600 bytes; byte 200 lands mid-character
    let err = http_error(
        reqwest::StatusCode::BAD_REQUEST,
        &body,
        &reqwest::header::HeaderMap::new(),
    );
    assert!(matches!(err, ProviderError::Http(_)));
}

#[test]
fn http_error_classifies_context_overflow_bodies() {
    let openai_400 = r#"{"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 128000 tokens"}}"#;
    let err = http_error(
        reqwest::StatusCode::BAD_REQUEST,
        openai_400,
        &reqwest::header::HeaderMap::new(),
    );
    assert!(err.is_context_overflow(), "{err}");
    assert!(!err.is_retryable());

    let anthropic_400 = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213501 tokens > 200000 maximum"}}"#;
    let err = http_error(
        reqwest::StatusCode::BAD_REQUEST,
        anthropic_400,
        &reqwest::header::HeaderMap::new(),
    );
    assert!(err.is_context_overflow(), "{err}");

    let other_400 = r#"{"error":{"code":"invalid_api_key","message":"bad key"}}"#;
    let err = http_error(
        reqwest::StatusCode::BAD_REQUEST,
        other_400,
        &reqwest::header::HeaderMap::new(),
    );
    assert!(matches!(err, ProviderError::Http(_)));
    assert!(!err.is_context_overflow());
}

#[test]
fn error_detail_accepts_coexisting_code_and_type_and_numeric_code() {
    // OpenAI / Responses 400 bodies carry both `type` and `code`; `code` wins.
    let both = r#"{"error":{"type":"invalid_request_error","code":"prompt_too_long","param":"input","message":"Too many tokens"}}"#;
    let err = http_error(
        reqwest::StatusCode::BAD_REQUEST,
        both,
        &reqwest::header::HeaderMap::new(),
    );
    assert!(err.is_context_overflow(), "{err}");
    assert!(matches!(err, ProviderError::ContextOverflow(ref m) if m == "Too many tokens"));

    // Null `code` falls back to `type`.
    let null_code =
        r#"{"error":{"type":"prompt_too_long","code":null,"message":"Too many tokens"}}"#;
    let err = http_error(
        reqwest::StatusCode::BAD_REQUEST,
        null_code,
        &reqwest::header::HeaderMap::new(),
    );
    assert!(err.is_context_overflow(), "{err}");

    // Numeric `code` on OpenAI-compatible providers must still parse the envelope.
    let numeric =
        r#"{"error":{"type":"invalid_request_error","code":40001,"message":"prompt is too long"}}"#;
    let err = http_error(
        reqwest::StatusCode::BAD_REQUEST,
        numeric,
        &reqwest::header::HeaderMap::new(),
    );
    assert!(err.is_context_overflow(), "{err}");
    assert!(matches!(err, ProviderError::ContextOverflow(ref m) if m == "prompt is too long"));

    // Coexisting `type` must not break `param` / `code` guards in `is_unsupported_param`.
    assert!(!is_unsupported_param(
        r#"{"error":{"type":"invalid_request_error","param":"temperature","code":"unsupported_parameter","message":"Unsupported parameter: reasoning_effort"}}"#,
        &["reasoning", "reasoning_effort"],
    ));
    assert!(is_unsupported_param(
        r#"{"error":{"type":"invalid_request_error","param":"reasoning_effort","code":"unsupported_parameter","message":"Unsupported parameter"}}"#,
        &["reasoning", "reasoning_effort"],
    ));
    assert!(is_transient_api_code(Some("api_timeout_error")));
}

#[tokio::test]
async fn create_provider_for_model_shares_tool_fallback_cache_across_instances() {
    use crate::config::ModelProvider;
    use crate::provider::test_support::{drain_stream, error_400, spawn_mock_server};
    use crate::provider::tool_mode::ToolSupportConfig;
    use crate::types::TOOL_ADDITIONS_META_KEY;
    use serde_json::{json, Value};

    const CHAT_SSE: &str = concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    const RESP_SSE: &str = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\"}}\n\n",
    );
    const ANT_SSE: &str = concat!(
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    fn def(name: &str) -> Arc<ToolDefinition> {
        Arc::new(ToolDefinition {
            name: name.to_string(),
            description: format!("desc {name}"),
            parameters: json!({"type": "object"}),
            estimated_tokens: 0,
        })
    }

    let mut asst = Message::assistant("calling");
    asst.tool_calls = Some(vec![crate::types::ToolCall {
        id: "c1".into(),
        name: "base_a".into(),
        arguments: json!({}),
        signature: None,
    }]);
    let mut tr = Message::tool_result(crate::types::MessageId::default(), "c1", "out");
    tr.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"d1\"]".to_string(),
    )]));
    let messages = vec![Arc::new(Message::user("hi")), Arc::new(asst), Arc::new(tr)];
    let tools = vec![def("base_a"), def("d1")];

    for (provider_kind, support, sse) in [
        (
            ModelProvider::OpenAI,
            ToolSupportConfig::SystemTools,
            CHAT_SSE,
        ),
        (
            ModelProvider::OpenAIResponse,
            ToolSupportConfig::AdditionalTools,
            RESP_SSE,
        ),
        (
            ModelProvider::Anthropic,
            ToolSupportConfig::InlineTools,
            ANT_SSE,
        ),
    ] {
        let srv = spawn_mock_server(move |_, body: &Value| {
            let incremental = match provider_kind {
                ModelProvider::OpenAI => body["messages"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|x| x.get("tools").is_some())),
                ModelProvider::OpenAIResponse => body["input"].as_array().is_some_and(|items| {
                    items.iter().any(|i| {
                        matches!(
                            i["type"].as_str(),
                            Some("additional_tools" | "tool_search_call" | "tool_search_output")
                        )
                    })
                }),
                ModelProvider::Anthropic => body["messages"].as_array().is_some_and(|m| {
                    m.iter().any(|x| {
                        x["content"]
                            .as_array()
                            .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_addition"))
                    })
                }),
                // Gemini only has TopLevel; nothing is incremental.
                ModelProvider::Gemini => false,
            };
            if incremental {
                error_400("incremental rejected")
            } else {
                ("200 OK", "text/event-stream", sse.to_string())
            }
        })
        .await;

        let cfg = ModelConfig {
            provider: provider_kind,
            model_id: "stub-shared-factory".to_string(),
            endpoint: srv.endpoint.clone(),
            api_key: "test-key".to_string(),
            max_tokens: Some(128),
            tool_support: support,
            ..ModelConfig::default()
        };

        let p1 = crate::create_provider_for_model(&cfg).unwrap();
        let s1 = p1.stream(&messages, &tools, &cfg).await.unwrap();
        drain_stream(s1).await.unwrap();
        assert_eq!(
            srv.call_count(),
            2,
            "{provider_kind:?}: 400 then TopLevel 200"
        );

        // Brand-new provider instance from factory must reuse shared degrade cache.
        let p2 = crate::create_provider_for_model(&cfg).unwrap();
        let s2 = p2.stream(&messages, &tools, &cfg).await.unwrap();
        drain_stream(s2).await.unwrap();
        assert_eq!(
            srv.call_count(),
            3,
            "{provider_kind:?}: second instance makes only 1 TopLevel request"
        );

        let captured = srv.captured();
        let last = &captured[2].body;
        let top_names: Vec<&str> = last["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                if provider_kind == ModelProvider::OpenAI {
                    t["function"]["name"].as_str().unwrap()
                } else {
                    t["name"].as_str().unwrap()
                }
            })
            .collect();
        assert_eq!(top_names, vec!["base_a", "d1"]);
        let has_incr = match provider_kind {
            ModelProvider::OpenAI => last["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|x| x.get("tools").is_some()),
            ModelProvider::OpenAIResponse => last["input"].as_array().unwrap().iter().any(|i| {
                matches!(
                    i["type"].as_str(),
                    Some("additional_tools" | "tool_search_call" | "tool_search_output")
                )
            }),
            ModelProvider::Anthropic => last["messages"].as_array().unwrap().iter().any(|x| {
                x["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_addition"))
            }),
            // Gemini only has TopLevel; nothing is incremental.
            ModelProvider::Gemini => false,
        };
        assert!(
            !has_incr,
            "{provider_kind:?}: second request must be pure TopLevel"
        );
        if provider_kind == ModelProvider::Anthropic {
            let beta: Vec<&str> = captured[2]
                .header_values("anthropic-beta")
                .into_iter()
                .collect();
            assert!(!beta.iter().any(|v| v.contains("inline-tools")), "{beta:?}");
        }
    }
}
