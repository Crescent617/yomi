use super::*;

use crate::types::{AudioData, ToolCall};
use chrono::Utc;

#[test]
fn test_extract_system_message() {
    let messages: Vec<Arc<Message>> = vec![
        Arc::new(Message::system("You are a helpful assistant")),
        Arc::new(Message::user("Hello")),
    ];

    let system = AnthropicProvider::extract_system_message(&messages);
    assert_eq!(system, Some("You are a helpful assistant".to_string()));
}

#[test]
fn test_convert_messages_filters_system() {
    let messages: Vec<Arc<Message>> = vec![
        Arc::new(Message::system("System prompt")),
        Arc::new(Message::user("Hello")),
        Arc::new(Message::assistant("Hi there")),
    ];

    let converted = AnthropicProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 2);
    assert_eq!(converted[0].role, "user");
    assert_eq!(converted[1].role, "assistant");
}

#[test]
fn test_stream_state_text_content() {
    let mut state = AnthropicStreamState::new();

    // Simulate content block start
    let event = r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Hello"}}"#;
    let items = state.process(event).unwrap();
    assert!(items.is_empty());

    // Simulate delta
    let event =
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" world"}}"#;
    let items = state.process(event).unwrap();
    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::Chunk(ContentChunk::Text(text)) => {
            assert_eq!(text, " world");
        }
        _ => panic!("Expected text chunk"),
    }
}

#[test]
fn test_stream_state_thinking_content() {
    let mut state = AnthropicStreamState::new();

    let event = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me think..."}}"#;
    let items = state.process(event).unwrap();

    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::Chunk(ContentChunk::Thinking { thinking, .. }) => {
            assert_eq!(thinking, "Let me think...");
        }
        _ => panic!("Expected thinking chunk"),
    }
}

#[test]
fn test_stream_state_tool_use() {
    let mut state = AnthropicStreamState::new();

    // Tool use starts
    let event = r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_123","name":"bash","input":{}}}"#;
    let items = state.process(event).unwrap();
    assert!(items.is_empty());

    // Input JSON delta - emits ToolCallDelta for UI feedback
    let event = r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}"#;
    let items = state.process(event).unwrap();
    assert_eq!(items.len(), 1);
    assert!(
        matches!(&items[0], ModelStreamItem::ToolCallDelta { id, arguments_delta, .. } if id == "tool_123" && arguments_delta == "{\"cmd\":\"ls\"}")
    );

    // Content block stop - should emit tool call
    let event = r#"{"type":"content_block_stop","index":0}"#;
    let items = state.process(event).unwrap();

    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::ToolCall(call) => {
            assert_eq!(call.id, "tool_123");
            assert_eq!(call.name, "bash");
            assert_eq!(call.arguments, serde_json::json!({"cmd":"ls"}));
        }
        _ => panic!("Expected tool call"),
    }
}

#[test]
fn test_stream_state_tool_use_completion_reports_tool_calls_finish_reason() {
    let mut state = AnthropicStreamState::new();

    state
        .process(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_123","name":"bash","input":{}}}"#,
        )
        .unwrap();
    state
        .process(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}"#,
        )
        .unwrap();

    let tool_items = state
        .process(r#"{"type":"content_block_stop","index":0}"#)
        .unwrap();
    assert!(tool_items
        .iter()
        .any(|item| matches!(item, ModelStreamItem::ToolCall(_))));

    state
        .process(
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":10}}"#,
        )
        .unwrap();
    let terminal_items = state.process(r#"{"type":"message_stop"}"#).unwrap();

    assert!(terminal_items.iter().any(|item| matches!(
        item,
        ModelStreamItem::ResponseMeta {
            response_id: None,
            finish_reason: Some(FinishReason::ToolCalls),
        }
    )));
    assert!(terminal_items
        .iter()
        .any(|item| matches!(item, ModelStreamItem::Complete)));
}

#[test]
fn test_anthropic_stop_reason_normalization() {
    for (provider_reason, expected) in [
        ("stop_sequence", FinishReason::Stop),
        ("pause_turn", FinishReason::PauseTurn),
        ("refusal", FinishReason::Refusal),
    ] {
        let mut state = AnthropicStreamState::new();
        state
            .process(&format!(
                r#"{{"type":"message_delta","delta":{{"stop_reason":"{provider_reason}","stop_sequence":null}}}}"#
            ))
            .unwrap();
        let items = state.process(r#"{"type":"message_stop"}"#).unwrap();

        assert!(items.iter().any(|item| matches!(
            item,
            ModelStreamItem::ResponseMeta {
                finish_reason: Some(reason),
                ..
            } if *reason == expected
        )));
        assert!(items
            .iter()
            .any(|item| matches!(item, ModelStreamItem::Complete)));
    }
}

#[test]
fn test_premature_end_is_retryable_and_does_not_flush_partial_tool_call() {
    let mut state = AnthropicStreamState::new();
    state
        .process(r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_123","name":"bash","input":{}}}"#)
        .unwrap();
    state
        .process(r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":"}}"#)
        .unwrap();

    for end in ["EOF", "[DONE]"] {
        let err = AnthropicStreamState::unexpected_end(end);
        assert!(matches!(err, ProviderError::Sse(_)));
        assert!(err.is_retryable());
    }
    assert!(state.current_tool_call.is_some());
    assert!(!state.done);
}

#[test]
fn test_stream_state_error_event_classification() {
    let mut state = AnthropicStreamState::new();
    let err = state
        .process(r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#)
        .unwrap_err();
    assert!(!err.is_context_overflow());
    assert!(err.is_retryable(), "{err}");

    let mut state = AnthropicStreamState::new();
    let err = state
        .process(r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213501 tokens > 200000 maximum"}}"#)
        .unwrap_err();
    assert!(err.is_context_overflow(), "{err}");
    assert!(!err.is_retryable());
}

#[test]
fn test_unknown_anthropic_content_block_is_a_parse_error() {
    let mut state = AnthropicStreamState::new();
    let error = state
        .process(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search","input":{}}}"#,
        )
        .unwrap_err();

    assert!(matches!(error, ProviderError::Parse(_)));
    assert!(!error.is_retryable());
}

#[test]
fn test_stream_state_message_stop() {
    let mut state = AnthropicStreamState::new();

    let event = r#"{"type":"message_stop"}"#;
    let items = state.process(event).unwrap();

    assert_eq!(items.len(), 1);
    assert!(matches!(items[0], ModelStreamItem::Complete));
}

#[test]
fn test_convert_tools() {
    use std::sync::Arc;
    let tools: Vec<Arc<ToolDefinition>> = vec![Arc::new(ToolDefinition {
        name: "bash".to_string(),
        description: "Execute bash commands".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "cmd": {"type": "string"}
            }
        }),
        estimated_tokens: 0,
    })];

    let converted = AnthropicProvider::convert_tools(&tools);
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].name, "bash");
    assert_eq!(converted[0].description, "Execute bash commands");
}

#[test]
fn test_convert_tool_result_message() {
    // Create a tool result message
    let messages: Vec<Arc<Message>> = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![ContentBlock::Text {
            text: "File contents here".to_string(),
        }],
        tool_calls: None,
        tool_call_id: Some("tool_123".to_string()),
        created_at: Utc::now(),
        token_usage: None,
        ..Default::default()
    })];

    let converted = AnthropicProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].role, "user");
    assert_eq!(converted[0].content.len(), 1);

    // Check that it's a ToolResult content block
    match &converted[0].content[0] {
        AnthropicContent::ToolResult {
            tool_use_id,
            content,
        } => {
            assert_eq!(tool_use_id, "tool_123");
            assert!(
                matches!(&content[..], [AnthropicContent::Text { text }] if text == "File contents here"),
                "Expected [Text] content, got {content:?}"
            );
        }
        _ => panic!(
            "Expected ToolResult content block, got {:?}",
            converted[0].content[0]
        ),
    }

    // Verify JSON serialization has correct field names
    let json = serde_json::to_string(&converted[0].content[0]).unwrap();
    assert!(
        json.contains("tool_use_id"),
        "JSON should contain 'tool_use_id' field, got: {json}"
    );
    assert!(
        json.contains("tool_123"),
        "JSON should contain the tool ID, got: {json}"
    );
    assert!(
        json.contains("\"type\":\"tool_result\""),
        "JSON should have correct type, got: {json}"
    );
}

#[test]
fn test_convert_tool_result_with_image() {
    // Tool result carrying text + an image: both must reach the model as
    // tool_result content blocks (image as base64 source).
    let messages: Vec<Arc<Message>> = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![
            ContentBlock::Text {
                text: "screenshot captured".to_string(),
            },
            ContentBlock::ImageUrl {
                image_url: crate::types::ImageUrl {
                    url: "data:image/png;base64,QUJD".to_string(),
                    detail: None,
                },
            },
        ],
        tool_calls: None,
        tool_call_id: Some("tool_img".to_string()),
        created_at: Utc::now(),
        token_usage: None,
        ..Default::default()
    })];

    let converted = AnthropicProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 1);
    match &converted[0].content[0] {
        AnthropicContent::ToolResult { content, .. } => {
            assert_eq!(content.len(), 2, "Expected [Text, Image], got {content:?}");
            assert!(
                matches!(&content[0], AnthropicContent::Text { text } if text == "screenshot captured")
            );
            match &content[1] {
                AnthropicContent::Image { source } => {
                    assert_eq!(source.type_, "base64");
                    assert_eq!(source.media_type, "image/png");
                    assert_eq!(source.data, "QUJD");
                }
                other => panic!("Expected Image block, got {other:?}"),
            }

            // Wire format: content serializes as an array of typed blocks
            let json = serde_json::to_value(&converted[0].content[0]).unwrap();
            assert!(json["content"].is_array(), "got: {json}");
            assert_eq!(json["content"][0]["type"], "text");
            assert_eq!(json["content"][1]["type"], "image");
            assert_eq!(json["content"][1]["source"]["media_type"], "image/png");
        }
        other => panic!("Expected ToolResult content block, got {other:?}"),
    }
}

#[test]
fn test_convert_tool_result_drops_thinking_and_falls_back_when_empty() {
    // Thinking blocks must not leak into tool_result content; if nothing
    // sendable remains, fall back to a "(no output)" placeholder.
    let messages: Vec<Arc<Message>> = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![
            ContentBlock::Thinking {
                thinking: "internal".to_string(),
                signature: Some("sig".to_string()),
            },
            ContentBlock::Text {
                text: String::new(),
            },
        ],
        tool_calls: None,
        tool_call_id: Some("tool_empty".to_string()),
        created_at: Utc::now(),
        token_usage: None,
        ..Default::default()
    })];

    let converted = AnthropicProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 1);
    match &converted[0].content[0] {
        AnthropicContent::ToolResult { content, .. } => {
            assert!(
                matches!(&content[..], [AnthropicContent::Text { text }] if text == "(no output)"),
                "Expected [(no output)] fallback, got {content:?}"
            );
        }
        other => panic!("Expected ToolResult content block, got {other:?}"),
    }
}

#[test]
fn test_convert_assistant_with_tool_calls() {
    // Create an assistant message with tool_calls
    let messages: Vec<Arc<Message>> = vec![Arc::new(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "I'll check that file for you.".to_string(),
        }],
        tool_calls: Some(vec![ToolCall {
            id: "tool_456".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/tmp/test.txt"}),
            signature: None,
        }]),
        tool_call_id: None,
        created_at: Utc::now(),
        token_usage: None,
        ..Default::default()
    })];

    let converted = AnthropicProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].role, "assistant");
    assert_eq!(converted[0].content.len(), 2); // Text + ToolUse

    // First block should be text
    match &converted[0].content[0] {
        AnthropicContent::Text { text } => {
            assert_eq!(text, "I'll check that file for you.");
        }
        _ => panic!("Expected Text content block"),
    }

    // Second block should be ToolUse
    match &converted[0].content[1] {
        AnthropicContent::ToolUse { id, name, input } => {
            assert_eq!(id, "tool_456");
            assert_eq!(name, "read");
            assert_eq!(input, &serde_json::json!({"path": "/tmp/test.txt"}));
        }
        _ => panic!("Expected ToolUse content block"),
    }
}

#[test]
fn test_convert_redacted_thinking() {
    let blocks = vec![ContentBlock::RedactedThinking {
        data: "redacted_data_123".to_string(),
    }];

    let converted = AnthropicProvider::convert_content_blocks(&blocks);
    assert_eq!(converted.len(), 1);

    match &converted[0] {
        AnthropicContent::RedactedThinking { data } => {
            assert_eq!(data, "redacted_data_123");
        }
        _ => panic!("Expected RedactedThinking content block"),
    }
}

#[test]
fn test_convert_thinking_preserved() {
    let blocks = vec![ContentBlock::Thinking {
        thinking: "Let me analyze this...".to_string(),
        signature: Some("sig_abc".to_string()),
    }];

    let converted = AnthropicProvider::convert_content_blocks(&blocks);
    assert_eq!(converted.len(), 1);

    match &converted[0] {
        AnthropicContent::Thinking {
            thinking,
            signature,
        } => {
            assert_eq!(thinking, "Let me analyze this...");
            assert_eq!(signature, "sig_abc");
        }
        _ => panic!("Expected Thinking content block, got {:?}", converted[0]),
    }
}

#[test]
fn test_convert_audio_skipped() {
    let blocks = vec![
        ContentBlock::Text {
            text: "Hello".to_string(),
        },
        ContentBlock::Audio {
            audio: AudioData {
                data: "base64audio".to_string(),
                format: "mp3".to_string(),
            },
        },
    ];

    let converted = AnthropicProvider::convert_content_blocks(&blocks);
    assert_eq!(converted.len(), 1);

    match &converted[0] {
        AnthropicContent::Text { text } => assert_eq!(text, "Hello"),
        _ => panic!("Expected only Text content block, audio should be skipped"),
    }
}

#[test]
fn test_multi_turn_tool_conversation() {
    // Simulate a full tool use conversation flow
    let messages: Vec<Arc<Message>> = vec![
        // User asks a question
        Arc::new(Message::user("What's the weather?")),
        // Assistant responds with a tool call
        Arc::new(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "I'll check the weather for you.".to_string(),
            }],
            tool_calls: Some(vec![ToolCall {
                id: "weather_1".to_string(),
                name: "get_weather".to_string(),
                arguments: serde_json::json!({"location": "New York"}),
                signature: None,
            }]),
            tool_call_id: None,
            created_at: Utc::now(),
            token_usage: None,
            ..Default::default()
        }),
        // Tool result
        Arc::new(Message {
            role: Role::Tool,
            content: vec![ContentBlock::Text {
                text: "72°F and sunny".to_string(),
            }],
            tool_calls: None,
            tool_call_id: Some("weather_1".to_string()),
            created_at: Utc::now(),
            token_usage: None,
            ..Default::default()
        }),
        // Final assistant response
        Arc::new(Message::assistant("It's 72°F and sunny in New York!")),
    ];

    let converted = AnthropicProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 4);

    // Check user message
    assert_eq!(converted[0].role, "user");
    assert!(matches!(
        converted[0].content[0],
        AnthropicContent::Text { .. }
    ));

    // Check assistant with tool_use
    assert_eq!(converted[1].role, "assistant");
    assert_eq!(converted[1].content.len(), 2);
    assert!(matches!(
        converted[1].content[0],
        AnthropicContent::Text { .. }
    ));
    assert!(matches!(
        converted[1].content[1],
        AnthropicContent::ToolUse { .. }
    ));

    // Check tool result
    assert_eq!(converted[2].role, "user");
    assert!(matches!(
        converted[2].content[0],
        AnthropicContent::ToolResult { .. }
    ));

    // Check final assistant response
    assert_eq!(converted[3].role, "assistant");
    assert!(matches!(
        converted[3].content[0],
        AnthropicContent::Text { .. }
    ));
}

#[test]
fn test_full_request_serialization() {
    // Test the full request body serialization to catch any JSON structure issues
    use std::sync::Arc;

    let messages: Vec<Arc<Message>> = vec![
        Arc::new(Message::user("What's the weather?")),
        Arc::new(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "I'll check that for you.".to_string(),
            }],
            tool_calls: Some(vec![ToolCall {
                id: "toolu_01D7FLrfh4GYq7yT1ULFeyMV".to_string(),
                name: "get_weather".to_string(),
                arguments: serde_json::json!({"location": "NYC"}),
                signature: None,
            }]),
            tool_call_id: None,
            created_at: Utc::now(),
            token_usage: None,
            ..Default::default()
        }),
        Arc::new(Message::tool_result(
            crate::types::MessageId::default(),
            "toolu_01D7FLrfh4GYq7yT1ULFeyMV",
            "72°F and sunny",
        )),
    ];

    let anthropic_messages = AnthropicProvider::convert_messages(&messages);
    let request = AnthropicRequest {
        model: "claude-3-sonnet-20240229".to_string(),
        max_tokens: None,
        messages: anthropic_messages,
        system: None,
        tools: None,
        stream: true,
        temperature: None,
        thinking: None,
        output_config: None,
    };

    let json = serde_json::to_string_pretty(&request).unwrap();

    // Debug: print the JSON
    println!("Request JSON:\n{json}");

    // Verify the JSON structure (with spaces as serde_json pretty-prints)
    assert!(
        json.contains("\"type\": \"tool_use\""),
        "Should contain tool_use block"
    );
    assert!(
        json.contains("\"type\": \"tool_result\""),
        "Should contain tool_result block"
    );
    assert!(
        json.contains("\"tool_use_id\": \"toolu_01D7FLrfh4GYq7yT1ULFeyMV\""),
        "Should contain tool_use_id with correct value"
    );
    assert!(
        json.contains("\"id\": \"toolu_01D7FLrfh4GYq7yT1ULFeyMV\""),
        "Should contain tool_use id"
    );

    // Ensure no empty tool_use_id
    assert!(
        !json.contains("\"tool_use_id\": \"\""),
        "Should not contain empty tool_use_id"
    );
    assert!(
        !json.contains("\"tool_use_id\": null"),
        "Should not contain null tool_use_id"
    );
}

#[test]
fn test_output_config_serialization() {
    let request = AnthropicRequest {
        model: "claude-sonnet-4-20250514".to_string(),
        max_tokens: Some(8192),
        messages: vec![AnthropicMessage {
            role: "user".to_string(),
            content: vec![AnthropicContent::Text {
                text: "Hello".to_string(),
            }],
        }],
        system: None,
        tools: None,
        stream: true,
        temperature: None,
        thinking: None,
        output_config: Some(AnthropicOutputConfig {
            effort: "high".to_string(),
        }),
    };

    let json = serde_json::to_string_pretty(&request).unwrap();
    println!("Request with output_config: {json}");

    assert!(
        json.contains("\"output_config\""),
        "Should contain output_config"
    );
    assert!(
        json.contains("\"effort\": \"high\""),
        "Should contain effort: high"
    );
}

#[test]
fn test_stream_state_token_usage() {
    let mut state = AnthropicStreamState::new();

    // Simulate message_start with input_tokens (no cache)
    let event = r#"{"type":"message_start","message":{"id":"msg_123","type":"message","role":"assistant","content":[],"model":"claude-3","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":100,"output_tokens":1}}}"#;
    let items = state.process(event).unwrap();
    assert!(items.is_empty()); // No items emitted on message_start

    // Simulate message_delta with output_tokens
    let event = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":0,"output_tokens":55}}"#;
    let items = state.process(event).unwrap();

    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::TokenUsage(usage) => {
            // prompt_tokens should come from message_start (100), not message_delta (0)
            assert_eq!(
                usage.prompt_tokens, 100,
                "prompt_tokens should be from message_start"
            );
            assert_eq!(
                usage.completion_tokens, 55,
                "completion_tokens should be from message_delta"
            );
            assert_eq!(usage.cached_tokens, None, "no cache tokens");
        }
        _ => panic!("Expected TokenUsage item, got {:?}", items[0]),
    }
}

#[test]
fn test_stream_state_token_usage_with_cache() {
    let mut state = AnthropicStreamState::new();

    // Simulate message_start with cache tokens
    let event = r#"{"type":"message_start","message":{"id":"msg_456","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":50,"output_tokens":0,"cache_read_input_tokens":100,"cache_creation_input_tokens":25}}}"#;
    let items = state.process(event).unwrap();
    assert!(items.is_empty());

    // Simulate message_delta with output_tokens
    let event = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":30}}"#;
    let items = state.process(event).unwrap();

    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::TokenUsage(usage) => {
            // prompt_tokens includes uncached, cache-read, and cache-created input.
            assert_eq!(
                usage.prompt_tokens, 175,
                "prompt_tokens should include all Anthropic input token classes"
            );
            assert_eq!(
                usage.completion_tokens, 30,
                "completion_tokens should be from message_delta"
            );
            assert_eq!(
                usage.cached_tokens,
                Some(100),
                "cached_tokens should be cache_read_input_tokens"
            );
        }
        _ => panic!("Expected TokenUsage item, got {:?}", items[0]),
    }
}

#[test]
fn test_convert_tool_result_http_image_dropped_text_kept() {
    // http URL 图无法转 base64 source：丢弃（有 warn 日志），文本保留。
    let messages: Vec<Arc<Message>> = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![
            ContentBlock::Text {
                text: "see attached".to_string(),
            },
            ContentBlock::ImageUrl {
                image_url: crate::types::ImageUrl {
                    url: "https://example.com/x.png".to_string(),
                    detail: None,
                },
            },
        ],
        tool_call_id: Some("tool_http".to_string()),
        created_at: Utc::now(),
        token_usage: None,
        ..Default::default()
    })];

    let converted = AnthropicProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 1);
    match &converted[0].content[0] {
        AnthropicContent::ToolResult { content, .. } => {
            assert!(
                matches!(&content[..], [AnthropicContent::Text { text }] if text == "see attached"),
                "http image must be dropped, text kept; got {content:?}"
            );
        }
        other => panic!("expected ToolResult, got {other:?}"),
    }
}

// ==== tool projection (InlineTools) and 400 fallback ====

mod tool_projection {
    use super::*;
    use crate::config::ModelProvider;
    use crate::provider::test_support::{
        drain_stream, error_400, spawn_mock_server, sse_response, streamed_text, CapturedRequest,
    };
    use crate::provider::tool_mode::ToolSupportConfig;
    use crate::types::{ContentBlock, TOOL_ADDITIONS_META_KEY};
    use serde_json::{json, Value};

    const ANTHROPIC_SSE: &str = concat!(
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    fn def(name: &str) -> Arc<ToolDefinition> {
        Arc::new(ToolDefinition {
            name: name.to_string(),
            description: format!("desc {name}"),
            parameters: json!({"type": "object", "properties": {}}),
            estimated_tokens: 0,
        })
    }

    fn defs(names: &[&str]) -> Vec<Arc<ToolDefinition>> {
        let mut list: Vec<Arc<ToolDefinition>> = names.iter().map(|n| def(n)).collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    fn with_unlocks(msg: Message, names: &[&str]) -> Arc<Message> {
        let mut msg = msg;
        if !names.is_empty() {
            let list: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
            msg.metadata = Some(std::collections::HashMap::from([(
                TOOL_ADDITIONS_META_KEY.to_string(),
                serde_json::to_string(&list).unwrap(),
            )]));
        }
        Arc::new(msg)
    }

    fn assistant_calls(calls: &[(&str, &str)]) -> Message {
        Message {
            role: Role::Assistant,
            tool_calls: Some(
                calls
                    .iter()
                    .map(|(id, name)| ToolCall {
                        id: (*id).to_string(),
                        name: (*name).to_string(),
                        arguments: json!({}),
                        signature: None,
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn tool_msg(call_id: &str, text: &str) -> Message {
        Message {
            role: Role::Tool,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            tool_call_id: Some(call_id.to_string()),
            ..Default::default()
        }
    }

    fn config(endpoint: &str, support: ToolSupportConfig) -> ModelConfig {
        ModelConfig {
            provider: ModelProvider::Anthropic,
            model_id: "stub".to_string(),
            endpoint: endpoint.to_string(),
            api_key: "test-key".to_string(),
            max_tokens: Some(512),
            tool_support: support,
            ..Default::default()
        }
    }

    fn placeholder_json() -> Value {
        json!({
            "name": "__yomi_deferred_placeholder__",
            "description": "Reserved placeholder. Never available. Never call this.",
            "input_schema": {"type": "object", "properties": {}, "required": []},
            "defer_loading": true
        })
    }

    fn has_tool_addition(body: &Value) -> bool {
        body["messages"].as_array().unwrap().iter().any(|m| {
            m["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_addition"))
        })
    }

    fn beta_tokens(req: &CapturedRequest) -> Vec<String> {
        let values = req.header_values("anthropic-beta");
        assert!(
            values.len() <= 1,
            "expected at most one anthropic-beta header, got {values:?}"
        );
        values
            .first()
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn run_ok(
        provider: &AnthropicProvider,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        cfg: &ModelConfig,
    ) {
        let stream = provider.stream(messages, tools, cfg).await.unwrap();
        let items = drain_stream(stream).await.unwrap();
        assert_eq!(streamed_text(&items), "ok");
    }

    type Round = (Vec<Arc<Message>>, Vec<Arc<ToolDefinition>>);

    async fn capture_bodies(
        support: ToolSupportConfig,
        headers: Vec<(&str, &str)>,
        rounds: &[Round],
    ) -> Vec<CapturedRequest> {
        let srv = spawn_mock_server(|_, _| sse_response(ANTHROPIC_SSE)).await;
        let provider = AnthropicProvider::new().unwrap();
        let mut cfg = config(&srv.endpoint, support);
        for (k, v) in headers {
            cfg.headers.insert(k.to_string(), v.to_string());
        }
        for (msgs, tools) in rounds {
            run_ok(&provider, msgs, tools, &cfg).await;
        }
        srv.captured()
    }

    #[tokio::test]
    async fn inline_tools_exact_payload_and_beta_header() {
        let messages = vec![
            Arc::new(Message::system("system prompt")),
            Arc::new(Message::user("hello")),
            Arc::new(assistant_calls(&[("c1", "base_a"), ("c2", "base_b")])),
            with_unlocks(tool_msg("c1", "out1"), &["late_b", "late_a"]),
            Arc::new(tool_msg("c2", "out2")),
            Arc::new(Message::user("next")),
        ];
        let tools = defs(&["late_b", "base_b", "late_a", "base_a"]);
        let captured = capture_bodies(
            ToolSupportConfig::InlineTools,
            vec![
                (
                    "Anthropic-Beta",
                    "custom-beta-1, inline-tools-2026-09-15, custom-beta-1",
                ),
                ("X-Custom", "keep-me"),
            ],
            &[(messages, tools)],
        )
        .await;
        assert_eq!(captured.len(), 1);
        let req = &captured[0];
        let body = &req.body;

        assert!(body.get("betas").is_none());
        assert_eq!(body["system"], "system prompt");
        assert_eq!(
            body["tools"],
            json!([
                {
                    "name": "base_a",
                    "description": "desc base_a",
                    "input_schema": {"type": "object", "properties": {}}
                },
                {
                    "name": "base_b",
                    "description": "desc base_b",
                    "input_schema": {"type": "object", "properties": {}}
                },
                placeholder_json()
            ])
        );

        let wire = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = wire.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            vec!["user", "assistant", "user", "user", "user", "system"]
        );
        // tool_result blocks immediately follow assistant tool_use with no system between;
        // buffered system addition flushes at end, after trailing user steer.
        assert_eq!(wire[1]["content"][0]["type"], "tool_use");
        assert_eq!(wire[2]["content"][0]["type"], "tool_result");
        assert_eq!(wire[2]["content"][0]["tool_use_id"], "c1");
        assert_eq!(wire[3]["content"][0]["tool_use_id"], "c2");
        assert_eq!(wire[4]["content"][0]["text"], "next");

        assert_eq!(
            wire[5],
            json!({
                "role": "system",
                "content": [
                    {
                        "type": "tool_addition",
                        "tool": {
                            "type": "tool_definition",
                            "definition": {
                                "name": "late_a",
                                "description": "desc late_a",
                                "input_schema": {"type": "object", "properties": {}}
                            }
                        }
                    },
                    {
                        "type": "tool_addition",
                        "tool": {
                            "type": "tool_definition",
                            "definition": {
                                "name": "late_b",
                                "description": "desc late_b",
                                "input_schema": {"type": "object", "properties": {}}
                            }
                        }
                    }
                ]
            })
        );

        let mut tokens = beta_tokens(req);
        tokens.sort();
        assert_eq!(
            tokens,
            vec![
                "custom-beta-1".to_string(),
                "inline-tools-2026-09-15".to_string()
            ]
        );
        assert_eq!(req.header_values("x-custom"), vec!["keep-me"]);
    }

    #[tokio::test]
    async fn inline_tools_keeps_tool_results_adjacent_past_system_message() {
        let messages = vec![
            Arc::new(Message::user("hi")),
            Arc::new(assistant_calls(&[("c1", "base_a"), ("c2", "base_a")])),
            with_unlocks(tool_msg("c1", "r1"), &["d1"]),
            Arc::new(Message::system("mid system note")),
            Arc::new(tool_msg("c2", "r2")),
            Arc::new(Message::user("after")),
        ];
        let tools = defs(&["base_a", "d1"]);
        let captured =
            capture_bodies(ToolSupportConfig::InlineTools, vec![], &[(messages, tools)]).await;
        let wire = captured[0].body["messages"].as_array().unwrap();
        // Delta flushes at index 4 into pending; tool results stay consecutive
        // and buffered system addition lands at end (after user steer).
        assert_eq!(
            wire.iter()
                .map(|m| m["role"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["user", "assistant", "user", "user", "user", "system"]
        );
        assert_eq!(wire[2]["content"][0]["type"], "tool_result");
        assert_eq!(wire[2]["content"][0]["tool_use_id"], "c1");
        assert_eq!(wire[3]["content"][0]["type"], "tool_result");
        assert_eq!(wire[3]["content"][0]["tool_use_id"], "c2");
        assert_eq!(wire[4]["content"][0]["text"], "after");
        assert_eq!(wire[5]["content"][0]["type"], "tool_addition");
        assert_eq!(wire[5]["content"][0]["tool"]["definition"]["name"], "d1");
    }

    #[tokio::test]
    async fn inline_tools_empty_baseline_falls_back_to_top_level() {
        let messages = vec![
            Arc::new(Message::user("hi")),
            Arc::new(assistant_calls(&[("c1", "d1")])),
            with_unlocks(tool_msg("c1", "out"), &["d1", "d2"]),
        ];
        let tools = defs(&["d2", "d1"]);
        let captured = capture_bodies(
            ToolSupportConfig::InlineTools,
            vec![("anthropic-beta", "custom-beta")],
            &[(messages, tools)],
        )
        .await;
        assert_eq!(captured.len(), 1);
        let body = &captured[0].body;
        assert!(!has_tool_addition(body));
        assert_eq!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["d1", "d2"]
        );
        for t in body["tools"].as_array().unwrap() {
            assert!(t.get("defer_loading").is_none());
        }
        assert_eq!(beta_tokens(&captured[0]), vec!["custom-beta".to_string()]);
    }

    #[tokio::test]
    async fn anthropic_top_level_body_unchanged() {
        let srv = spawn_mock_server(|_, _| sse_response(ANTHROPIC_SSE)).await;
        let provider = AnthropicProvider::new().unwrap();
        let tools = defs(&["base_a"]);
        let messages = vec![Arc::new(Message::user("hi"))];

        let mut cfg_none = config(&srv.endpoint, ToolSupportConfig::None);
        cfg_none
            .headers
            .insert("anthropic-beta".to_string(), "custom-beta".to_string());
        let mut cfg_auto = config(&srv.endpoint, ToolSupportConfig::Auto);
        cfg_auto
            .headers
            .insert("anthropic-beta".to_string(), "custom-beta".to_string());

        for cfg in [&cfg_none, &cfg_auto] {
            let stream = provider.stream(&messages, &tools, cfg).await.unwrap();
            drain_stream(stream).await.unwrap();
        }
        let captured = srv.captured();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].body, captured[1].body);
        assert_eq!(
            captured[0].body,
            json!({
                "model": "stub",
                "max_tokens": 512,
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
                "tools": [{
                    "name": "base_a",
                    "description": "desc base_a",
                    "input_schema": {"type": "object", "properties": {}}
                }],
                "stream": true
            })
        );
        assert_eq!(beta_tokens(&captured[0]), vec!["custom-beta".to_string()]);
    }

    fn growth_rounds() -> Vec<Round> {
        let base_msgs = vec![
            Arc::new(Message::system("base prompt")),
            Arc::new(Message::user("first")),
        ];
        let base_names = ["base_a", "base_b", "search_tools"];

        let msgs1 = base_msgs.clone();
        let tools1 = defs(&base_names);

        let mut msgs2 = msgs1.clone();
        msgs2.push(Arc::new(assistant_calls(&[("c1", "search_tools")])));
        msgs2.push(with_unlocks(tool_msg("c1", "found d1"), &["d1"]));
        msgs2.push(Arc::new(Message::user("after first load")));
        let tools2 = defs(&["base_a", "base_b", "d1", "search_tools"]);

        let mut msgs3 = msgs2.clone();
        msgs3.push(Arc::new(assistant_calls(&[
            ("c2a", "search_tools"),
            ("c2b", "base_a"),
        ])));
        msgs3.push(with_unlocks(tool_msg("c2a", "two"), &["d2_b", "d2_a"]));
        msgs3.push(Arc::new(tool_msg("c2b", "plain")));
        msgs3.push(Arc::new(Message::user("after second load")));
        let tools3 = defs(&["base_a", "base_b", "d1", "d2_a", "d2_b", "search_tools"]);

        vec![(msgs1, tools1), (msgs2, tools2), (msgs3, tools3)]
    }

    #[tokio::test]
    async fn inline_tools_growing_prefix_and_summary_at_head() {
        let reqs = capture_bodies(ToolSupportConfig::InlineTools, vec![], &growth_rounds()).await;
        for req in &reqs {
            assert_eq!(
                beta_tokens(req),
                vec!["inline-tools-2026-09-15".to_string()]
            );
            let names: Vec<&str> = req.body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            assert_eq!(
                names,
                vec![
                    "base_a",
                    "base_b",
                    "search_tools",
                    "__yomi_deferred_placeholder__"
                ]
            );
        }
        for pair in reqs.windows(2) {
            assert_eq!(pair[0].body["tools"], pair[1].body["tools"]);
            assert_eq!(pair[0].body["system"], pair[1].body["system"]);
            let prev = pair[0].body["messages"].as_array().unwrap();
            let next = pair[1].body["messages"].as_array().unwrap();
            assert!(next.len() >= prev.len());
            assert_eq!(&next[..prev.len()], &prev[..]);
        }

        // Compaction summary at head with _meta (System and User roles).
        for role in [Role::System, Role::User] {
            let summary = with_unlocks(
                Message {
                    role,
                    content: vec![ContentBlock::Text {
                        text: "summary text".to_string(),
                    }],
                    ..Default::default()
                },
                &["d1", "d2"],
            );
            let m1 = vec![summary.clone(), Arc::new(Message::user("after compact"))];
            let t1 = defs(&["base_a", "d1", "d2"]);
            let mut m2 = m1.clone();
            m2.push(Arc::new(assistant_calls(&[("c9", "d1")])));
            m2.push(Arc::new(tool_msg("c9", "ran d1")));
            m2.push(Arc::new(Message::user("more")));
            let reqs = capture_bodies(
                ToolSupportConfig::InlineTools,
                vec![],
                &[(m1, t1.clone()), (m2, t1)],
            )
            .await;
            assert_eq!(reqs[0].body["tools"], reqs[1].body["tools"]);
            let prev = reqs[0].body["messages"].as_array().unwrap();
            let next = reqs[1].body["messages"].as_array().unwrap();
            assert_eq!(prev[0]["role"], "user");
            assert_eq!(&next[..prev.len()], &prev[..]);
            let all_names: Vec<&str> = prev
                .iter()
                .flat_map(|m| m["content"].as_array().unwrap().iter())
                .filter(|b| b["type"] == "tool_addition")
                .map(|b| b["tool"]["definition"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(all_names, vec!["d1", "d2"]);
        }
    }

    #[tokio::test]
    async fn inline_tools_400_degrades_and_caches_without_beta() {
        let srv = spawn_mock_server(|_, body| {
            if has_tool_addition(body) {
                error_400("Invalid request Error")
            } else {
                sse_response(ANTHROPIC_SSE)
            }
        })
        .await;
        let provider = AnthropicProvider::new().unwrap();
        let mut cfg = config(&srv.endpoint, ToolSupportConfig::InlineTools);
        cfg.headers
            .insert("anthropic-beta".to_string(), "user-custom-beta".to_string());
        let messages = vec![
            Arc::new(Message::user("hi")),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
            Arc::new(Message::user("continue")),
        ];
        let tools = defs(&["base_a", "d1"]);

        run_ok(&provider, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 2);
        let captured = srv.captured();

        // First attempt used inline tools + beta header.
        assert!(has_tool_addition(&captured[0].body));
        assert!(beta_tokens(&captured[0]).contains(&"inline-tools-2026-09-15".to_string()));
        assert!(beta_tokens(&captured[0]).contains(&"user-custom-beta".to_string()));
        assert_eq!(
            captured[0].body["tools"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["name"],
            "__yomi_deferred_placeholder__"
        );

        // Fallback attempt is pure TopLevel without inline-tools beta.
        for req in [&captured[1]] {
            assert!(!has_tool_addition(&req.body));
            assert_eq!(
                req.body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["name"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec!["base_a", "d1"]
            );
            for t in req.body["tools"].as_array().unwrap() {
                assert!(t.get("defer_loading").is_none());
            }
            let tokens = beta_tokens(req);
            assert_eq!(tokens, vec!["user-custom-beta".to_string()]);
            assert!(!req.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "system"));
        }

        // Second stream() uses cache: exactly 1 new HTTP request, TopLevel directly.
        run_ok(&provider, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 3);
        let captured = srv.captured();
        assert!(!has_tool_addition(&captured[2].body));
        assert_eq!(
            beta_tokens(&captured[2]),
            vec!["user-custom-beta".to_string()]
        );
    }

    #[tokio::test]
    async fn anthropic_top_level_400_no_retry() {
        let srv = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let provider = AnthropicProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::None);
        let err = provider
            .stream(&[Arc::new(Message::user("hi"))], &defs(&["base_a"]), &cfg)
            .await
            .err()
            .expect("TopLevel 400 must fail");
        assert!(matches!(err, ProviderError::Http(_)));
        assert_eq!(srv.call_count(), 1);
    }

    fn assert_no_user_system_user_and_system_placement(wire: &[Value]) {
        for w in wire.windows(3) {
            let roles: Vec<&str> = w.iter().map(|m| m["role"].as_str().unwrap()).collect();
            assert_ne!(
                roles,
                ["user", "system", "user"],
                "user->system->user in {wire:?}"
            );
        }
        for (i, m) in wire.iter().enumerate() {
            if m["role"] == "system" {
                let at_end = i + 1 == wire.len();
                let before_assistant = !at_end && wire[i + 1]["role"].as_str() == Some("assistant");
                assert!(
                    at_end || before_assistant,
                    "system must precede assistant or sit at end: {wire:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn inline_tools_parallel_batch_never_splits_tool_use_and_results() {
        let asst = assistant_calls(&[("t1", "base_a"), ("t2", "base_b")]);
        let base = vec![
            Arc::new(asst),
            Arc::new(tool_msg("t1", "r1")),
            Arc::new(tool_msg("t2", "r2")),
        ];
        let bucket = vec![def("d1")];
        // Both manual anchor placements (first vs last tool result index).
        for idx in [1usize, 2usize] {
            let mut deltas: std::collections::HashMap<usize, &[Arc<ToolDefinition>]> =
                std::collections::HashMap::new();
            deltas.insert(idx, bucket.as_slice());
            let wire: Vec<Value> =
                AnthropicProvider::convert_messages_with_additions(&base, &deltas)
                    .into_iter()
                    .map(|m| serde_json::to_value(m).unwrap())
                    .collect();
            let roles: Vec<&str> = wire.iter().map(|m| m["role"].as_str().unwrap()).collect();
            assert_eq!(
                roles,
                vec!["assistant", "user", "user", "system"],
                "{wire:?}"
            );
            assert_eq!(wire[1]["content"][0]["tool_use_id"], "t1");
            assert_eq!(wire[2]["content"][0]["tool_use_id"], "t2");
            assert_eq!(wire[3]["content"][0]["type"], "tool_addition");
            assert_no_user_system_user_and_system_placement(&wire);
        }

        // End-to-end via plan_tool_projection + stream with _meta on first tool of parallel pair.
        let messages = vec![
            Arc::new(assistant_calls(&[("t1", "base_a"), ("t2", "base_b")])),
            with_unlocks(tool_msg("t1", "r1"), &["d1"]),
            Arc::new(tool_msg("t2", "r2")),
        ];
        let tools = defs(&["base_a", "base_b", "d1"]);
        let captured =
            capture_bodies(ToolSupportConfig::InlineTools, vec![], &[(messages, tools)]).await;
        let wire = captured[0].body["messages"].as_array().unwrap();
        let roles: Vec<&str> = wire.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            vec!["assistant", "user", "user", "system"],
            "{wire:?}"
        );
        assert_eq!(wire[1]["content"][0]["tool_use_id"], "t1");
        assert_eq!(wire[2]["content"][0]["tool_use_id"], "t2");
        assert_no_user_system_user_and_system_placement(wire);
    }

    #[tokio::test]
    async fn inline_tools_s2_summary_meta_and_none_conversions() {
        // [System("sum", _meta=["d1"]), Assistant(tool_calls=[c1]), Tool(c1)]
        let summary = with_unlocks(
            Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "sum".to_string(),
                }],
                ..Default::default()
            },
            &["d1"],
        );
        let m = vec![
            summary,
            Arc::new(assistant_calls(&[("c1", "d1")])),
            Arc::new(tool_msg("c1", "ran")),
        ];
        let tools = defs(&["base_a", "d1"]);
        let captured = capture_bodies(
            ToolSupportConfig::InlineTools,
            vec![],
            &[(m, tools.clone())],
        )
        .await;
        let body = &captured[0].body;
        assert_eq!(body["system"], "sum");
        let wire = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = wire.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["system", "assistant", "user"], "{wire:?}");
        assert_eq!(wire[0]["content"][0]["type"], "tool_addition");
        assert_eq!(wire[1]["content"][0]["type"], "tool_use");
        assert_eq!(wire[2]["content"][0]["type"], "tool_result");

        // [System("sum", _meta=["d1"]), User("")] — User("") converts to None; pending not dropped.
        let summary2 = with_unlocks(
            Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "sum".to_string(),
                }],
                ..Default::default()
            },
            &["d1"],
        );
        let m2 = vec![summary2, Arc::new(Message::user(""))];
        let captured2 =
            capture_bodies(ToolSupportConfig::InlineTools, vec![], &[(m2, tools)]).await;
        let wire2 = captured2[0].body["messages"].as_array().unwrap();
        assert_eq!(wire2.len(), 1, "{wire2:?}");
        assert_eq!(wire2[0]["role"], "system");
        assert_eq!(wire2[0]["content"][0]["type"], "tool_addition");
        assert_eq!(wire2[0]["content"][0]["tool"]["definition"]["name"], "d1");
    }

    #[tokio::test]
    async fn inline_tools_s3_prefix_stability_and_role_rules() {
        // Case 1: Role::User compaction summary with _meta + recent[0] User, then more _meta on tail.
        let mut summary = Message::user("compact summary");
        summary.metadata = Some(std::collections::HashMap::from([(
            TOOL_ADDITIONS_META_KEY.to_string(),
            "[\"d1\"]".to_string(),
        )]));
        let m1 = vec![
            Arc::new(summary.clone()),
            Arc::new(Message::user("recent user")),
        ];
        let t1 = defs(&["base_a", "d1"]);
        let mut m2 = m1.clone();
        m2.push(Arc::new(assistant_calls(&[("c1", "d1")])));
        m2.push(with_unlocks(tool_msg("c1", "out"), &["d2"]));
        m2.push(Arc::new(Message::user("steer")));
        let t2 = defs(&["base_a", "d1", "d2"]);

        // Case 2: tool_search result with _meta followed by user steer, then more on tail.
        let n1 = vec![
            Arc::new(Message::user("go")),
            Arc::new(assistant_calls(&[("s1", "tool_search")])),
            with_unlocks(tool_msg("s1", "loaded"), &["d1"]),
            Arc::new(Message::user("steer right after search")),
        ];
        let mut n2 = n1.clone();
        n2.push(Arc::new(assistant_calls(&[("s2", "tool_search")])));
        n2.push(with_unlocks(tool_msg("s2", "loaded2"), &["d2"]));
        n2.push(Arc::new(Message::user("another steer")));

        let all = vec![
            (m1, t1.clone()),
            (m2, t2.clone()),
            (n1.clone(), t1),
            (n2.clone(), t2.clone()),
            // Also with a mid-transcript System message that converts to None while pending non-empty.
            (
                {
                    let mut v = n1.clone();
                    v.insert(3, Arc::new(Message::system("mid sys")));
                    v
                },
                defs(&["base_a", "d1"]),
            ),
        ];
        let reqs = capture_bodies(ToolSupportConfig::InlineTools, vec![], &all).await;
        for (prev_req, next_req) in [(&reqs[0], &reqs[1]), (&reqs[2], &reqs[3])] {
            let prev = prev_req.body["messages"].as_array().unwrap();
            let next = next_req.body["messages"].as_array().unwrap();
            assert_eq!(
                &next[..prev.len()],
                &prev[..],
                "prefix changed: {prev:?} vs {next:?}"
            );
            assert_no_user_system_user_and_system_placement(prev);
            assert_no_user_system_user_and_system_placement(next);
        }
        // Case 3 internal consistency (roles and placement).
        let w3 = reqs[4].body["messages"].as_array().unwrap();
        assert_no_user_system_user_and_system_placement(w3);

        // Prefix stability with Internal messages interleaved (provider filters Internal).
        let mut with_internal = n1.clone();
        with_internal.insert(
            3,
            Arc::new(Message {
                role: Role::Internal,
                ..Default::default()
            }),
        );
        let filtered: Vec<Arc<Message>> = with_internal
            .iter()
            .filter(|m| m.role != Role::Internal)
            .cloned()
            .collect();
        assert_eq!(filtered.len(), n1.len());
    }

    #[tokio::test]
    async fn inline_tools_shrink_guard_uses_top_level_without_beta() {
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "d1")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
            Arc::new(Message::user("continue")),
        ];
        let tools = defs(&["base_a"]);
        let inline = capture_bodies(
            ToolSupportConfig::InlineTools,
            vec![("anthropic-beta", "custom-beta")],
            &[(messages.clone(), tools.clone())],
        )
        .await;
        let top = capture_bodies(
            ToolSupportConfig::None,
            vec![("anthropic-beta", "custom-beta")],
            &[(messages, tools)],
        )
        .await;
        assert_eq!(inline.len(), 1);
        assert_eq!(inline[0].body, top[0].body);
        assert!(!has_tool_addition(&inline[0].body));
        assert_eq!(beta_tokens(&inline[0]), vec!["custom-beta".to_string()]);
        assert_eq!(
            inline[0].body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["base_a"]
        );
    }

    #[tokio::test]
    async fn inline_tools_400_top_level_also_400_not_cached() {
        let srv = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let provider = AnthropicProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::InlineTools);
        let messages = vec![
            Arc::new(Message::user("hi")),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);

        for round in 0..2 {
            let err = provider
                .stream(&messages, &tools, &cfg)
                .await
                .err()
                .unwrap();
            assert!(matches!(err, ProviderError::Http(_)));
            assert_eq!(srv.call_count(), 2 * (round + 1));
            let captured = srv.captured();
            assert!(has_tool_addition(&captured[2 * round].body));
            assert!(!has_tool_addition(&captured[2 * round + 1].body));
            assert!(!beta_tokens(&captured[2 * round + 1])
                .contains(&"inline-tools-2026-09-15".to_string()));
        }
    }

    #[tokio::test]
    async fn inline_tools_500_does_not_mark_degraded() {
        let srv = spawn_mock_server(|_, _| {
            (
                "500 Internal Server Error",
                "application/json",
                json!({"error": {"type": "api_error", "message": "boom"}}).to_string(),
            )
        })
        .await;
        let provider = AnthropicProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::InlineTools);
        let messages = vec![
            Arc::new(Message::user("hi")),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);

        for round in 0..2 {
            let err = provider
                .stream(&messages, &tools, &cfg)
                .await
                .err()
                .unwrap();
            assert!(matches!(err, ProviderError::Http(_)));
            assert_eq!(srv.call_count(), round + 1);
            assert!(has_tool_addition(&srv.captured()[round].body));
        }
    }
}
