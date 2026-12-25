use super::*;
use crate::types::{ContentBlock, ImageUrl, ToolCall};

#[test]
fn test_parse_choice_level_usage_with_cached_tokens() {
    // Real SSE data from an OpenAI-compatible API - usage is in choices[0].usage
    // Note: usage is INSIDE choices, not at top level
    let data = r#"{"id":"chatcmpl-69f75d4e42d433402b5cfc09","object":"chat.completion.chunk","created":1777818959,"model":"test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop","usage":{"prompt_tokens":8,"completion_tokens":113,"total_tokens":121,"prompt_tokens_details":{"cached_tokens":8}}}]}"#;

    let response: OpenAIStreamResponse = serde_json::from_str(data).unwrap();

    let choice = response
        .choices
        .into_iter()
        .next()
        .expect("should have one choice");
    assert!(choice.usage.is_some(), "choice.usage should be present");
    let usage = choice.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 8);
    assert_eq!(usage.completion_tokens, 113);
    assert_eq!(usage.cached_tokens(), Some(8), "cached_tokens should be 8");
}

#[test]
fn test_parse_openai_usage_with_cached_tokens() {
    // OpenAI format: cached_tokens in prompt_tokens_details (nested)
    // Note: OpenAI puts usage INSIDE choices
    let data = r#"{"id":"chatcmpl-xxx","object":"chat.completion.chunk","created":1777819000,"model":"gpt-4","choices":[{"index":0,"delta":{},"finish_reason":"stop","usage":{"prompt_tokens":19,"completion_tokens":10,"total_tokens":29,"prompt_tokens_details":{"cached_tokens":5}}}]}"#;

    let response: OpenAIStreamResponse = serde_json::from_str(data).unwrap();

    let choice = response
        .choices
        .into_iter()
        .next()
        .expect("should have one choice");
    assert!(choice.usage.is_some(), "choice.usage should be present");
    let usage = choice.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 19);
    assert_eq!(usage.completion_tokens, 10);
    assert_eq!(usage.cached_tokens(), Some(5), "cached_tokens should be 5");
}

#[test]
fn test_parse_top_level_usage_with_cached_tokens() {
    // Some providers put usage at TOP LEVEL instead of inside choices
    let data = r#"{"id":"chatcmpl-xxx","object":"chat.completion.chunk","created":1777819000,"model":"test","usage":{"prompt_tokens":100,"completion_tokens":50,"total_tokens":150,"prompt_tokens_details":{"cached_tokens":25}},"choices":[]}"#;

    let response: OpenAIStreamResponse = serde_json::from_str(data).unwrap();

    // Top-level usage should be detected
    assert!(
        response.usage.is_some(),
        "top-level usage should be present"
    );
    let usage = response.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 100);
    assert_eq!(usage.completion_tokens, 50);
    assert_eq!(
        usage.cached_tokens(),
        Some(25),
        "cached_tokens should be 25"
    );
}

fn create_test_response(delta: OpenAIDelta) -> OpenAIStreamResponse {
    OpenAIStreamResponse {
        id: None,
        choices: vec![OpenAIChoice {
            delta: Some(delta),
            usage: None,
            finish_reason: None,
        }],
        usage: None,
    }
}

fn create_tool_call_delta(
    index: usize,
    id: Option<&str>,
    name: Option<&str>,
    args: Option<&str>,
) -> OpenAIDelta {
    OpenAIDelta {
        content: None,
        thinking: None,
        reasoning: None,
        reasoning_content: None,
        thinking_signature: None,
        thinking_redacted: None,
        tool_calls: Some(vec![OpenAIToolCall {
            index: Some(index),
            id: id.map(|s| s.to_string()),
            type_: Some("function".to_string()),
            function: OpenAIFunction {
                name: name.map(|s| s.to_string()),
                arguments: args.map(|s| s.to_string()),
            },
        }]),
    }
}

#[test]
fn test_assembler_single_tool_call() {
    let mut assembler = MsgChunkAssembler::new();

    // First chunk: tool call starts
    let delta = create_tool_call_delta(0, Some("call_123"), Some("bash"), Some("{\"cmd\":\""));
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    // ToolCallDelta is emitted for UI feedback since id is available
    assert_eq!(items.len(), 1);
    assert!(matches!(&items[0], ModelStreamItem::ToolCallDelta { id, .. } if id == "call_123"));

    // Second chunk: arguments continue
    let delta = create_tool_call_delta(0, None, None, Some("ls"));
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    // ToolCallDelta is emitted for the argument delta
    assert_eq!(items.len(), 1);
    assert!(
        matches!(&items[0], ModelStreamItem::ToolCallDelta { arguments_delta, .. } if arguments_delta == "ls")
    );

    // Third chunk: arguments complete
    let delta = create_tool_call_delta(0, None, None, Some("\"}"));
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    // ToolCallDelta is emitted for the argument delta
    assert_eq!(items.len(), 1);
    assert!(
        matches!(&items[0], ModelStreamItem::ToolCallDelta { arguments_delta, .. } if arguments_delta == "\"}")
    );

    // Finish should emit the completed tool call
    let items = assembler.finish();
    assert_eq!(items.len(), 2); // ToolCall + Complete

    match &items[0] {
        ModelStreamItem::ToolCall(call) => {
            assert_eq!(call.id, "call_123");
            assert_eq!(call.name, "bash");
            assert_eq!(call.arguments, serde_json::json!({"cmd":"ls"}));
        }
        _ => panic!("Expected ToolCall, got {:?}", items[0]),
    }
    assert!(matches!(items[1], ModelStreamItem::Complete));
}

#[test]
fn test_assembler_tool_completion_reports_tool_calls_finish_reason() {
    let mut assembler = MsgChunkAssembler::new();

    let delta = create_tool_call_delta(0, Some("call_123"), Some("bash"), Some(r#"{"cmd":"ls"}"#));
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    assembler.process(&json);

    let terminal = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#;
    assembler.process(terminal);
    let items = assembler.finish();

    assert!(items
        .iter()
        .any(|item| matches!(item, ModelStreamItem::ToolCall(_))));
    assert!(items.iter().any(|item| matches!(
        item,
        ModelStreamItem::ResponseMeta {
            response_id: None,
            finish_reason: Some(FinishReason::ToolCalls),
        }
    )));
}

#[test]
fn test_assembler_multiple_tool_calls() {
    let mut assembler = MsgChunkAssembler::new();

    // First tool call starts
    let delta = create_tool_call_delta(
        0,
        Some("call_1"),
        Some("read"),
        Some("{\"path\":\"file.txt\"}"),
    );
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);
    // ToolCallDelta is emitted for UI feedback
    assert_eq!(items.len(), 1);
    assert!(matches!(&items[0], ModelStreamItem::ToolCallDelta { id, .. } if id == "call_1"));

    // Second tool call starts - this should complete the first one
    let delta = create_tool_call_delta(
        1,
        Some("call_2"),
        Some("write"),
        Some("{\"path\":\"out.txt\"}"),
    );
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    // Should emit first tool call immediately when second starts (ToolCall)
    // and ToolCallDelta for the second call
    assert_eq!(items.len(), 2);
    assert!(matches!(&items[0], ModelStreamItem::ToolCall(call) if call.id == "call_1"));
    assert!(matches!(&items[1], ModelStreamItem::ToolCallDelta { id, .. } if id == "call_2"));

    // Finish should emit second tool call
    let items = assembler.finish();
    assert_eq!(items.len(), 2); // ToolCall + Complete
    match &items[0] {
        ModelStreamItem::ToolCall(call) => {
            assert_eq!(call.id, "call_2");
            assert_eq!(call.name, "write");
        }
        _ => panic!("Expected ToolCall"),
    }
}

#[test]
fn test_assembler_text_content() {
    let mut assembler = MsgChunkAssembler::new();

    let delta = OpenAIDelta {
        content: Some("Hello".to_string()),
        thinking: None,
        reasoning: None,
        reasoning_content: None,
        thinking_signature: None,
        thinking_redacted: None,
        tool_calls: None,
    };
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::Chunk(ContentChunk::Text(text)) => {
            assert_eq!(text, "Hello");
        }
        _ => panic!("Expected Text chunk"),
    }
}

#[test]
fn test_assembler_thinking_content() {
    let mut assembler = MsgChunkAssembler::new();

    let delta = OpenAIDelta {
        content: None,
        thinking: Some("Let me think...".to_string()),
        reasoning: None,
        reasoning_content: None,
        thinking_signature: Some("sig123".to_string()),
        thinking_redacted: None,
        tool_calls: None,
    };
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::Chunk(ContentChunk::Thinking {
            thinking,
            signature,
        }) => {
            assert_eq!(thinking, "Let me think...");
            assert_eq!(signature.as_deref(), Some("sig123"));
        }
        _ => panic!("Expected Thinking chunk, got {:?}", items[0]),
    }
}

#[test]
fn test_assembler_reasoning_content_fallback() {
    let mut assembler = MsgChunkAssembler::new();

    // Test reasoning field (used by some providers)
    let delta = OpenAIDelta {
        content: None,
        thinking: None,
        reasoning: Some("Reasoning step".to_string()),
        reasoning_content: None,
        thinking_signature: None,
        thinking_redacted: None,
        tool_calls: None,
    };
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::Chunk(ContentChunk::Thinking { thinking, .. }) => {
            assert_eq!(thinking, "Reasoning step");
        }
        _ => panic!("Expected Thinking chunk"),
    }
}

#[test]
fn test_assembler_redacted_thinking() {
    let mut assembler = MsgChunkAssembler::new();

    let delta = OpenAIDelta {
        content: None,
        thinking: None,
        reasoning: None,
        reasoning_content: None,
        thinking_signature: None,
        thinking_redacted: Some(true),
        tool_calls: None,
    };
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    assert_eq!(items.len(), 1);
    assert!(matches!(
        items[0],
        ModelStreamItem::Chunk(ContentChunk::RedactedThinking)
    ));
}

#[test]
fn test_assembler_premature_end_is_retryable_and_does_not_flush_partial_call() {
    let mut assembler = MsgChunkAssembler::new();
    let delta = create_tool_call_delta(0, Some("call_123"), Some("bash"), Some("{\"cmd\":"));
    assembler.process(&serde_json::to_string(&create_test_response(delta)).unwrap());

    let err = assembler.finish_stream("EOF").unwrap_err();
    assert!(matches!(err, ProviderError::Sse(_)));
    assert!(err.is_retryable());
    assert!(!assembler.finished);
    assert_eq!(assembler.partials.len(), 1);
}

#[test]
fn test_assembler_done_sentinel_requires_finish_reason() {
    let mut assembler = MsgChunkAssembler::new();
    let err = assembler.finish_stream("[DONE]").unwrap_err();
    assert!(matches!(err, ProviderError::Sse(_)));
    assert!(err.is_retryable());
    assert!(!assembler.finished);
}
#[test]
fn test_assembler_done_sentinel_after_finish_reason_completes() {
    let mut assembler = MsgChunkAssembler::new();
    assembler.process(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#);

    let items = assembler.finish_stream("[DONE]").unwrap();
    assert!(assembler.finished);
    assert!(items.iter().any(|item| matches!(
        item,
        ModelStreamItem::ResponseMeta {
            finish_reason: Some(FinishReason::Stop),
            ..
        }
    )));
    assert!(items
        .iter()
        .any(|item| matches!(item, ModelStreamItem::Complete)));
}

#[test]
fn test_assembler_empty_content_filtered() {
    let mut assembler = MsgChunkAssembler::new();
    let delta = OpenAIDelta {
        content: Some(String::new()),
        thinking: None,
        reasoning: None,
        reasoning_content: None,
        thinking_signature: None,
        thinking_redacted: None,
        tool_calls: None,
    };
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let items = assembler.process(&json);

    assert!(items.is_empty());
}

#[test]
fn test_assembler_no_choices() {
    let mut assembler = MsgChunkAssembler::new();

    let response = OpenAIStreamResponse {
        id: None,
        choices: vec![],
        usage: None,
    };
    let json = serde_json::to_string(&response).unwrap();
    let items = assembler.process(&json);

    assert!(items.is_empty());
}

#[test]
fn test_assembler_no_delta() {
    let mut assembler = MsgChunkAssembler::new();

    let response = OpenAIStreamResponse {
        id: None,
        choices: vec![OpenAIChoice {
            delta: None,
            usage: None,
            finish_reason: None,
        }],
        usage: None,
    };
    let json = serde_json::to_string(&response).unwrap();
    let items = assembler.process(&json);

    assert!(items.is_empty());
}

#[test]
fn test_assembler_invalid_json_ignored() {
    let mut assembler = MsgChunkAssembler::new();

    let items = assembler.process("invalid json");
    assert!(
        items.is_empty(),
        "invalid JSON should be ignored with warning"
    );
}

#[test]
fn test_assembler_incomplete_tool_call_finish() {
    let mut assembler = MsgChunkAssembler::new();

    // Start a tool call but never complete it
    let delta = create_tool_call_delta(0, Some("call_1"), None, None); // missing name
    let json = serde_json::to_string(&create_test_response(delta)).unwrap();
    let _ = assembler.process(&json);

    // Finish should not emit incomplete tool call (no name)
    let items = assembler.finish();
    assert_eq!(items.len(), 1); // Just Complete, no ToolCall
    assert!(matches!(items[0], ModelStreamItem::Complete));
}

#[test]
fn test_assembler_finish_reason_and_usage_in_same_chunk() {
    let mut assembler = MsgChunkAssembler::new();

    // Real data from an OpenAI-compatible proxy: last chunk has both finish_reason and top-level usage
    let data = r#"{"id":"chatcmpl-test","object":"chat.completion.chunk","created":1234567890,"model":"test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":16,"total_tokens":27}}"#;

    let items = assembler.process(data);
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::TokenUsage(crate::provider::TokenUsage {
            prompt_tokens: 11,
            completion_tokens: 16,
            ..
        })
    ));

    // finish() should emit ResponseMeta with captured finish_reason
    let items = assembler.finish();
    assert_eq!(items.len(), 2); // ResponseMeta + Complete
    assert!(matches!(
        &items[0],
        ModelStreamItem::ResponseMeta {
            response_id,
            finish_reason: Some(FinishReason::Stop),
        } if response_id.as_deref() == Some("chatcmpl-test")
    ));
    assert!(matches!(items[1], ModelStreamItem::Complete));
}

#[test]
fn test_assembler_choice_usage_only() {
    let mut assembler = MsgChunkAssembler::new();

    // Some providers put usage only inside the choice
    let data = r#"{"id":"chatcmpl-test","object":"chat.completion.chunk","created":1234567890,"model":"test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop","usage":{"prompt_tokens":8,"completion_tokens":113,"total_tokens":121}}]}"#;

    let items = assembler.process(data);
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::TokenUsage(crate::provider::TokenUsage {
            prompt_tokens: 8,
            completion_tokens: 113,
            ..
        })
    ));

    let items = assembler.finish();
    assert_eq!(items.len(), 2);
    assert!(matches!(
        &items[0],
        ModelStreamItem::ResponseMeta {
            response_id,
            finish_reason: Some(FinishReason::Stop),
        } if response_id.as_deref() == Some("chatcmpl-test")
    ));
    assert!(matches!(items[1], ModelStreamItem::Complete));
}

#[test]
fn test_assembler_empty_choices_with_usage() {
    let mut assembler = MsgChunkAssembler::new();

    // Some proxies send a chunk with empty choices but usage after the finish_reason chunk
    let data = r#"{"id":"chatcmpl-test","object":"chat.completion.chunk","created":1234567890,"model":"test-model","choices":[],"usage":{"prompt_tokens":11,"completion_tokens":16,"total_tokens":27}}"#;

    let items = assembler.process(data);
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::TokenUsage(crate::provider::TokenUsage {
            prompt_tokens: 11,
            completion_tokens: 16,
            ..
        })
    ));
}

#[test]
fn test_assembler_usage_without_delta() {
    let mut assembler = MsgChunkAssembler::new();

    // Chunk with finish_reason but no delta (empty delta object)
    let data = r#"{"id":"chatcmpl-test","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4","choices":[{"index":0,"delta":{},"finish_reason":"length","usage":null}],"usage":{"prompt_tokens":100,"completion_tokens":50,"total_tokens":150}}"#;

    let items = assembler.process(data);
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::TokenUsage(crate::provider::TokenUsage {
            prompt_tokens: 100,
            completion_tokens: 50,
            ..
        })
    ));

    let items = assembler.finish();
    assert_eq!(items.len(), 2); // ResponseMeta + Complete
    assert!(matches!(
        &items[0],
        ModelStreamItem::ResponseMeta {
            response_id,
            finish_reason: Some(FinishReason::MaxTokens),
        } if response_id.as_deref() == Some("chatcmpl-test")
    ));
}

// ==== convert_messages: tool-result image handling ====

fn assistant_with_tool_call(call_id: &str) -> Arc<Message> {
    Arc::new(Message {
        role: Role::Assistant,
        content: vec![],
        tool_calls: Some(vec![ToolCall {
            id: call_id.into(),
            name: "screenshot".into(),
            arguments: serde_json::json!({}),
            signature: None,
        }]),
        ..Default::default()
    })
}

fn tool_msg(call_id: &str, content: Vec<ContentBlock>) -> Arc<Message> {
    Arc::new(Message {
        role: Role::Tool,
        content,
        tool_call_id: Some(call_id.into()),
        ..Default::default()
    })
}

fn image_block(url: &str) -> ContentBlock {
    ContentBlock::ImageUrl {
        image_url: ImageUrl {
            url: url.into(),
            detail: None,
        },
    }
}

fn blocks_of(msg: &OpenAIMessage) -> &[OpenAIContentBlock] {
    match &msg.content {
        OpenAIContent::Blocks(blocks) => blocks,
        OpenAIContent::Text(_) => panic!("Expected Blocks content, got {:?}", msg.content),
    }
}

#[test]
fn test_convert_tool_message_with_image_moves_image_to_user_message() {
    let messages = vec![
        assistant_with_tool_call("call_1"),
        tool_msg(
            "call_1",
            vec![
                ContentBlock::Text {
                    text: "screenshot captured".into(),
                },
                image_block("data:image/png;base64,QUJD"),
            ],
        ),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 3);
    assert_eq!(converted[0].role, "assistant");

    // Tool message keeps only text; the API rejects image_url in tool messages
    assert_eq!(converted[1].role, "tool");
    let blocks = blocks_of(&converted[1]);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].type_, "text");
    assert!(blocks[0].image_url.is_none());

    // The image is flushed as a trailing user message
    assert_eq!(converted[2].role, "user");
    assert!(converted[2].tool_call_id.is_none());
    assert!(converted[2].tool_calls.is_none());
    assert!(converted[2].reasoning_content.is_none());
    let blocks = blocks_of(&converted[2]);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].type_, "text");
    assert_eq!(
        blocks[0].text.as_deref(),
        Some("[Images from preceding tool results]")
    );
    assert_eq!(blocks[1].type_, "image_url");
    assert_eq!(
        blocks[1].image_url.as_ref().unwrap().url,
        "data:image/png;base64,QUJD"
    );
}

#[test]
fn test_convert_consecutive_tool_messages_flush_single_user_message() {
    let messages = vec![
        assistant_with_tool_call("call_1"),
        tool_msg(
            "call_1",
            vec![
                ContentBlock::Text { text: "one".into() },
                image_block("https://example.com/a.png"),
            ],
        ),
        tool_msg(
            "call_2",
            vec![
                ContentBlock::Text { text: "two".into() },
                image_block("data:image/png;base64,QUJD"),
            ],
        ),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    // assistant, tool, tool, user — the tool run stays contiguous
    assert_eq!(converted.len(), 4);
    assert_eq!(converted[0].role, "assistant");
    assert_eq!(converted[1].role, "tool");
    assert_eq!(converted[2].role, "tool");
    assert_eq!(converted[3].role, "user");

    let blocks = blocks_of(&converted[3]);
    assert_eq!(blocks.len(), 3, "header text + 2 images");
    assert_eq!(
        blocks[1].image_url.as_ref().unwrap().url,
        "https://example.com/a.png"
    );
    assert_eq!(
        blocks[2].image_url.as_ref().unwrap().url,
        "data:image/png;base64,QUJD"
    );
}

#[test]
fn test_convert_tool_message_without_image_unchanged() {
    let messages = vec![
        assistant_with_tool_call("call_1"),
        tool_msg(
            "call_1",
            vec![ContentBlock::Text {
                text: "plain output".into(),
            }],
        ),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 2);
    assert_eq!(converted[1].role, "tool");
    let blocks = blocks_of(&converted[1]);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].text.as_deref(), Some("plain output"));
}

#[test]
fn test_convert_tool_image_flushed_before_next_non_tool_message() {
    let messages = vec![
        assistant_with_tool_call("call_1"),
        tool_msg("call_1", vec![image_block("data:image/png;base64,QUJD")]),
        Arc::new(Message::assistant("done")),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    // assistant, tool, user(images), assistant — flush lands right after the
    // tool run, before the following non-tool message
    assert_eq!(converted.len(), 4);
    assert_eq!(converted[0].role, "assistant");
    assert_eq!(converted[1].role, "tool");
    assert_eq!(converted[2].role, "user");
    assert_eq!(converted[3].role, "assistant");

    // The image-only tool message got a placeholder text
    let blocks = blocks_of(&converted[1]);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].text.as_deref(),
        Some("[image(s) attached in the following user message]")
    );
}

#[test]
fn test_convert_flushes_pending_images_before_following_user_message() {
    let messages = vec![
        assistant_with_tool_call("call_1"),
        tool_msg("call_1", vec![image_block("data:image/png;base64,QUJD")]),
        Arc::new(Message::user("next question")),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 4);
    assert_eq!(converted[1].role, "tool");
    assert_eq!(converted[2].role, "user");
    assert!(blocks_of(&converted[2])
        .iter()
        .any(|b| b.type_ == "image_url"));
    assert_eq!(converted[3].role, "user");
    assert!(
        blocks_of(&converted[3]).iter().all(|b| b.type_ == "text"),
        "original user message must not gain images"
    );
}

#[test]
fn test_convert_internal_message_does_not_break_tool_run() {
    let messages = vec![
        Arc::new(Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: Some(vec![
                ToolCall {
                    id: "call_1".into(),
                    name: "a".into(),
                    arguments: serde_json::json!({}),
                    signature: None,
                },
                ToolCall {
                    id: "call_2".into(),
                    name: "b".into(),
                    arguments: serde_json::json!({}),
                    signature: None,
                },
            ]),
            ..Default::default()
        }),
        tool_msg("call_1", vec![ContentBlock::Text { text: "one".into() }]),
        Arc::new(Message {
            role: Role::Internal,
            content: vec![ContentBlock::Text {
                text: "internal note".into(),
            }],
            ..Default::default()
        }),
        tool_msg("call_2", vec![image_block("data:image/png;base64,QUJD")]),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    // Internal 被过滤且不打断 tool run：assistant, tool, tool, flushed user。
    assert_eq!(converted.len(), 4);
    assert_eq!(converted[1].role, "tool");
    assert_eq!(converted[2].role, "tool");
    assert_eq!(converted[3].role, "user");
    assert!(blocks_of(&converted[3])
        .iter()
        .any(|b| b.type_ == "image_url"));
}

#[test]
fn test_convert_two_tool_runs_each_flush_their_own_images() {
    let messages = vec![
        assistant_with_tool_call("call_1"),
        tool_msg("call_1", vec![image_block("data:image/png;base64,QQ==")]),
        Arc::new(Message::user("between runs")),
        assistant_with_tool_call("call_2"),
        tool_msg("call_2", vec![image_block("data:image/png;base64,Qg==")]),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    let roles: Vec<&str> = converted.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        [
            "assistant",
            "tool",
            "user",
            "user",
            "assistant",
            "tool",
            "user"
        ]
    );
    // 第一段 run 的 flush 只含第一张图，第二段 flush 只含第二张。
    let first = blocks_of(&converted[2]);
    let last = blocks_of(&converted[6]);
    assert_eq!(
        first[1].image_url.as_ref().unwrap().url,
        "data:image/png;base64,QQ=="
    );
    assert_eq!(
        last[1].image_url.as_ref().unwrap().url,
        "data:image/png;base64,Qg=="
    );
}

#[test]
fn test_convert_empty_tool_message_gets_no_output_placeholder() {
    let messages = vec![
        assistant_with_tool_call("call_1"),
        tool_msg("call_1", vec![]),
    ];

    let converted = OpenAIProvider::convert_messages(&messages);
    assert_eq!(converted.len(), 2);
    let blocks = blocks_of(&converted[1]);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].text.as_deref(), Some("(no output)"));
}

/// Explicitly configured `reasoning_effort` is sent to stop server-default
/// reasoning; endpoints that reject the field (e.g. gpt-4o) get one retry
/// without it, while unconfigured models never send it.
#[tokio::test]
async fn reasoning_effort_sent_and_dropped_on_400() {
    use crate::provider::ThinkingConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = Arc::clone(&calls);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let calls = Arc::clone(&calls_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                    {
                        break pos;
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let content_length: usize = headers
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while buf.len() - header_end < content_length {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body: serde_json::Value =
                    serde_json::from_slice(&buf[header_end..header_end + content_length]).unwrap();
                let n = calls.fetch_add(1, Ordering::SeqCst);
                let (status, resp_body) = if n == 0 {
                    assert_eq!(body["reasoning_effort"], "none");
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"Unrecognized request argument supplied: reasoning_effort"}}"#.to_string(),
                    )
                } else {
                    assert!(body.get("reasoning_effort").is_none());
                    (
                        "200 OK",
                        concat!(
                            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<summary>ok</summary>\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n",
                        )
                        .to_string(),
                    )
                };
                let content_type = if n == 0 {
                    "application/json"
                } else {
                    "text/event-stream"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let provider = OpenAIProvider::new().unwrap();
    let config = ModelConfig {
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "k".to_string(),
        max_tokens: Some(512),
        thinking: ThinkingConfig {
            enabled: false,
            budget_tokens: 0,
            effort: Some("none".to_string()),
        },
        ..Default::default()
    };
    let messages = vec![Arc::new(Message::user("hi"))];
    let mut stream = provider.stream(&messages, &[], &config).await.unwrap();
    let mut text = String::new();
    while let Some(item) = stream.next().await {
        if let ModelStreamItem::Chunk(ContentChunk::Text(t)) = item.unwrap() {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "<summary>ok</summary>");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

// ==== tool projection (SystemTools) and 400 fallback ====

mod tool_projection {
    use super::super::*;
    use crate::config::ModelProvider;
    use crate::provider::test_support::{
        drain_stream, error_400, spawn_mock_server, sse_response, streamed_text, MockServer,
    };
    use crate::provider::tool_mode::ToolSupportConfig;
    use crate::provider::tool_wire::deltas_by_index;
    use crate::types::{ContentBlock, TOOL_ADDITIONS_META_KEY};
    use serde_json::{json, Value};

    const OPENAI_SSE: &str = concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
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

    fn tool_names_json(tools: &Value) -> Vec<String> {
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn with_unlocks(mut msg: Message, names: &[&str]) -> Arc<Message> {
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
                    .map(|(id, name)| crate::types::ToolCall {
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

    fn tool_result(call_id: &str, text: &str) -> Message {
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
            provider: ModelProvider::OpenAI,
            model_id: "stub".to_string(),
            endpoint: endpoint.to_string(),
            api_key: "test-key".to_string(),
            max_tokens: Some(512),
            tool_support: support,
            ..Default::default()
        }
    }

    fn is_system_tools_msg(m: &Value) -> bool {
        m.get("tools").is_some()
    }

    fn has_system_tools(body: &Value) -> bool {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(is_system_tools_msg)
    }

    #[test]
    fn system_tools_exact_payload_parallel_tool_results() {
        let messages = vec![
            Arc::new(Message::system("sys")),
            Arc::new(Message::user("run two")),
            Arc::new(assistant_calls(&[
                ("c1", "alpha_base"),
                ("c2", "zeta_base"),
            ])),
            with_unlocks(tool_result("c1", "first"), &["gamma_unlock", "beta_unlock"]),
            with_unlocks(tool_result("c2", "second"), &["gamma_unlock"]),
            Arc::new(Message::user("next question")),
            Arc::new(Message::assistant("ok")),
        ];
        let tools = defs(&["zeta_base", "gamma_unlock", "alpha_base", "beta_unlock"]);
        let plan = plan_tool_projection(&messages, &tools);
        assert_eq!(
            plan.baseline
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha_base", "zeta_base"]
        );
        assert_eq!(plan.deltas.len(), 1);
        assert_eq!(plan.deltas[0].0, 4);

        let wire = OpenAIProvider::convert_messages_with_deltas(&messages, &deltas_by_index(&plan));
        let body = json!({
            "tools": OpenAIProvider::convert_tools(&plan.baseline),
            "messages": wire,
        });
        assert_eq!(
            tool_names_json(&body["tools"]),
            vec!["alpha_base", "zeta_base"]
        );

        let wire_msgs = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = wire_msgs
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            vec![
                "system",
                "user",
                "assistant",
                "tool",
                "tool",
                "system",
                "user",
                "assistant"
            ]
        );
        assert!(wire_msgs[3].get("tools").is_none());
        assert!(wire_msgs[4].get("tools").is_none());
        assert_eq!(wire_msgs[2]["tool_calls"].as_array().unwrap().len(), 2);

        let delta = &wire_msgs[5];
        let keys: std::collections::BTreeSet<&str> = delta
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, std::collections::BTreeSet::from(["role", "tools"]));
        assert_eq!(
            delta["tools"],
            json!([
                {
                    "type": "function",
                    "function": {
                        "name": "beta_unlock",
                        "description": "desc beta_unlock",
                        "parameters": {"type": "object", "properties": {}}
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "gamma_unlock",
                        "description": "desc gamma_unlock",
                        "parameters": {"type": "object", "properties": {}}
                    }
                }
            ])
        );
    }

    #[test]
    fn system_tools_image_flush_order_and_growing_prefix_with_images() {
        let image = ContentBlock::ImageUrl {
            image_url: crate::types::ImageUrl {
                url: "data:image/png;base64,QUJD".to_string(),
                detail: None,
            },
        };
        let mut t1 = tool_result("c1", "");
        t1.content.push(image);
        let round1 = vec![
            Arc::new(assistant_calls(&[("c1", "search_tools")])),
            Arc::new(t1.clone()),
        ];
        let round2 = vec![
            Arc::new(assistant_calls(&[("c1", "search_tools")])),
            with_unlocks(t1, &["d_img"]),
            Arc::new(Message::assistant("looked at image")),
            Arc::new(Message::user("next")),
        ];
        let tools1 = defs(&["core", "search_tools"]);
        let tools2 = defs(&["core", "d_img", "search_tools"]);

        let send_round = |msgs: &[Arc<Message>], tools: &[Arc<ToolDefinition>]| {
            let plan = plan_tool_projection(msgs, tools);
            let wire: Vec<Value> =
                OpenAIProvider::convert_messages_with_deltas(msgs, &deltas_by_index(&plan))
                    .into_iter()
                    .map(|m| serde_json::to_value(m).unwrap())
                    .collect();
            (
                serde_json::to_value(OpenAIProvider::convert_tools(&plan.baseline)).unwrap(),
                wire,
            )
        };

        let (top1, w1) = send_round(&round1, &tools1);
        let (top2, w2) = send_round(&round2, &tools2);
        assert_eq!(top1, top2);
        assert_eq!(&w2[..w1.len()], &w1[..]);
        let roles2: Vec<&str> = w2.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles2,
            vec!["assistant", "tool", "user", "system", "assistant", "user"]
        );
        assert_eq!(
            w2[2]["content"][0]["text"],
            "[Images from preceding tool results]"
        );
        assert_eq!(w2[3]["tools"][0]["function"]["name"], "d_img");
    }

    #[test]
    fn system_tools_growing_prefix_across_turns_and_compaction_summary() {
        let base_msgs = vec![
            Arc::new(Message::system("base prompt")),
            Arc::new(Message::user("first")),
        ];
        let tools_r1 = defs(&["search_tools", "base_b", "base_a"]);

        // Round 2: append tool result unlocking d1.
        let mut msgs_r2 = base_msgs.clone();
        msgs_r2.push(Arc::new(assistant_calls(&[("c1", "search_tools")])));
        msgs_r2.push(with_unlocks(tool_result("c1", "found d1"), &["d1"]));
        msgs_r2.push(Arc::new(Message::user("after first load")));
        let tools_r2 = defs(&["base_a", "base_b", "d1", "search_tools"]);

        // Round 3: parallel tool results, second unlocks two tools.
        let mut msgs_r3 = msgs_r2.clone();
        msgs_r3.push(Arc::new(assistant_calls(&[
            ("c2a", "search_tools"),
            ("c2b", "base_a"),
        ])));
        msgs_r3.push(with_unlocks(
            tool_result("c2a", "found two"),
            &["d2_b", "d2_a"],
        ));
        msgs_r3.push(tool_result_arc("c2b", "plain"));
        msgs_r3.push(Arc::new(Message::user("after second load")));
        let tools_r3 = defs(&["base_a", "base_b", "d1", "d2_a", "d2_b", "search_tools"]);

        let render = |msgs: &[Arc<Message>], tools: &[Arc<ToolDefinition>]| {
            let plan = plan_tool_projection(msgs, tools);
            let body = json!({
                "tools": if plan.baseline.is_empty() {
                    Value::Null
                } else {
                    serde_json::to_value(OpenAIProvider::convert_tools(&plan.baseline)).unwrap()
                },
                "messages": OpenAIProvider::convert_messages_with_deltas(
                    msgs,
                    &deltas_by_index(&plan),
                ),
            });
            body
        };

        let bodies = [
            render(&base_msgs, &tools_r1),
            render(&msgs_r2, &tools_r2),
            render(&msgs_r3, &tools_r3),
        ];
        for pair in bodies.windows(2) {
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            let prev = pair[0]["messages"].as_array().unwrap();
            let next = pair[1]["messages"].as_array().unwrap();
            assert_eq!(&next[..prev.len()], &prev[..]);
        }
        // Unlocked tools never re-enter top-level tools.
        for b in &bodies {
            assert_eq!(
                tool_names_json(&b["tools"]),
                vec!["base_a", "base_b", "search_tools"]
            );
        }

        // Compaction summary at head carries unlocked tool _meta.
        let mut summary = Message {
            role: Role::System,
            content: vec![ContentBlock::Text {
                text: "compacted summary".to_string(),
            }],
            ..Default::default()
        };
        summary.metadata = Some(std::collections::HashMap::from([(
            TOOL_ADDITIONS_META_KEY.to_string(),
            "[\"d1\",\"d2_a\",\"d2_b\"]".to_string(),
        )]));
        let sum_msgs_1 = vec![
            Arc::new(summary.clone()),
            Arc::new(Message::user("after compact")),
        ];
        let sum_msgs_2 = vec![
            Arc::new(summary),
            Arc::new(Message::user("after compact")),
            Arc::new(Message::assistant("continuing")),
            Arc::new(Message::user("more")),
        ];
        let s_tools1 = defs(&["base_a", "base_b", "d1", "d2_a", "d2_b", "search_tools"]);
        let s_tools2 = defs(&["base_a", "base_b", "d1", "d2_a", "d2_b", "search_tools"]);
        let sb1 = render(&sum_msgs_1, &s_tools1);
        let sb2 = render(&sum_msgs_2, &s_tools2);
        assert_eq!(sb1["tools"], sb2["tools"]);
        assert_eq!(
            tool_names_json(&sb1["tools"]),
            vec!["base_a", "base_b", "search_tools"]
        );
        let p1 = sb1["messages"].as_array().unwrap();
        let p2 = sb2["messages"].as_array().unwrap();
        assert_eq!(&p2[..p1.len()], &p1[..]);
    }

    fn tool_result_arc(call_id: &str, text: &str) -> Arc<Message> {
        Arc::new(tool_result(call_id, text))
    }

    #[tokio::test]
    async fn top_level_wire_json_matches_legacy_shape() {
        let srv = spawn_mock_server(|_, _| sse_response(OPENAI_SSE)).await;
        let provider = OpenAIProvider::new().unwrap();
        let tools = defs(&["core_a"]);
        let messages = vec![Arc::new(Message::user("hi"))];

        for support in [ToolSupportConfig::None, ToolSupportConfig::Auto] {
            let cfg = config(&srv.endpoint, support);
            let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
            let items = drain_stream(stream).await.unwrap();
            assert_eq!(streamed_text(&items), "ok");
        }

        let captured = srv.captured();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].body, captured[1].body);
        assert_eq!(
            captured[0].body,
            json!({
                "model": "stub",
                "messages": [{
                    "role": "user",
                    "content": [{"type": "text", "text": "hi"}],
                    "reasoning_content": ""
                }],
                "tools": [{
                    "type": "function",
                    "function": {
                        "name": "core_a",
                        "description": "desc core_a",
                        "parameters": {"type": "object", "properties": {}}
                    }
                }],
                "stream": true,
                "stream_options": {"include_usage": true},
                "max_tokens": 512
            })
        );
    }

    async fn run_stream_ok(
        provider: &OpenAIProvider,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        cfg: &ModelConfig,
    ) {
        let stream = provider.stream(messages, tools, cfg).await.unwrap();
        let items = drain_stream(stream).await.unwrap();
        assert_eq!(streamed_text(&items), "ok");
    }

    #[tokio::test]
    async fn system_tools_400_degrades_once_and_caches() {
        let srv: MockServer = spawn_mock_server(|_, body| {
            if has_system_tools(body) {
                error_400("Invalid request Error")
            } else {
                sse_response(OPENAI_SSE)
            }
        })
        .await;
        let provider = OpenAIProvider::new().unwrap();
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_result("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);
        let cfg = config(&srv.endpoint, ToolSupportConfig::SystemTools);

        run_stream_ok(&provider, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 2);
        let captured = srv.captured();
        assert!(has_system_tools(&captured[0].body));
        assert_eq!(tool_names_json(&captured[0].body["tools"]), vec!["base_a"]);

        assert!(!has_system_tools(&captured[1].body));
        assert_eq!(
            tool_names_json(&captured[1].body["tools"]),
            vec!["base_a", "d1"]
        );

        run_stream_ok(&provider, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 3);
        let captured = srv.captured();
        assert!(!has_system_tools(&captured[2].body));
        assert_eq!(
            tool_names_json(&captured[2].body["tools"]),
            vec!["base_a", "d1"]
        );
    }

    #[tokio::test]
    async fn top_level_400_does_not_trigger_tool_retry() {
        let srv = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let provider = OpenAIProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::None);
        let messages = vec![Arc::new(Message::user("hi"))];
        let err = provider
            .stream(&messages, &defs(&["base_a"]), &cfg)
            .await
            .err()
            .expect("TopLevel 400 must fail");
        assert!(matches!(err, ProviderError::Http(_)));
        assert_eq!(srv.call_count(), 1);
    }

    #[tokio::test]
    async fn system_tools_fallback_combines_with_reasoning_effort_retry() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let rejected_once = AtomicBool::new(false);
        let srv = spawn_mock_server(move |_, body| {
            let has_effort = body.get("reasoning_effort").is_some();
            if has_system_tools(body) {
                error_400("Invalid request Error")
            } else if has_effort && !rejected_once.swap(true, Ordering::SeqCst) {
                (
                    "400 Bad Request",
                    "application/json",
                    json!({
                        "error": {
                            "param": "reasoning_effort",
                            "code": "unsupported_parameter",
                            "message": "Unrecognized request argument supplied: reasoning_effort"
                        }
                    })
                    .to_string(),
                )
            } else {
                sse_response(OPENAI_SSE)
            }
        })
        .await;
        let provider = OpenAIProvider::new().unwrap();
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_result("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);
        let mut cfg = config(&srv.endpoint, ToolSupportConfig::SystemTools);
        cfg.thinking.effort = Some("medium".to_string());

        run_stream_ok(&provider, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 3);
        let captured = srv.captured();
        assert!(has_system_tools(&captured[0].body));
        assert_eq!(captured[0].body["reasoning_effort"], "medium");
        assert!(!has_system_tools(&captured[1].body));
        assert_eq!(captured[1].body["reasoning_effort"], "medium");
        assert_eq!(
            tool_names_json(&captured[1].body["tools"]),
            vec!["base_a", "d1"]
        );
        assert!(!has_system_tools(&captured[2].body));
        assert!(captured[2].body.get("reasoning_effort").is_none());
        assert_eq!(
            tool_names_json(&captured[2].body["tools"]),
            vec!["base_a", "d1"]
        );

        // TopLevel retry above got 400 from reasoning_effort (not from tools), so
        // tool degradation is NOT cached. Second call tries SystemTools again;
        // its TopLevel retry now succeeds (reasoning was rejected only once),
        // which causally confirms the tool-mode failure and caches TopLevel.
        run_stream_ok(&provider, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 5);
        let captured = srv.captured();
        assert!(has_system_tools(&captured[3].body));
        assert_eq!(captured[3].body["reasoning_effort"], "medium");
        assert!(!has_system_tools(&captured[4].body));
        assert_eq!(captured[4].body["reasoning_effort"], "medium");

        // Third stream call: now cached TopLevel directly (1 new request).
        run_stream_ok(&provider, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 6);
        let captured = srv.captured();
        assert!(!has_system_tools(&captured[5].body));
        assert_eq!(captured[5].body["reasoning_effort"], "medium");
    }

    #[tokio::test]
    async fn auto_kimi_config_resolves_system_tools_in_wire() {
        let cfg = ModelConfig {
            provider: ModelProvider::OpenAI,
            model_id: "kimi-for-coding".to_string(),
            endpoint: "https://api.kimi.com/coding/v1".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_tool_wire_mode(&cfg), ToolWireMode::SystemTools);
        let auto_cfg = config("http://127.0.0.1:9/v1", ToolSupportConfig::Auto);
        assert_eq!(resolve_tool_wire_mode(&auto_cfg), ToolWireMode::TopLevel);
    }

    #[tokio::test]
    async fn system_tools_deltas_empty_uses_top_level_directly() {
        let srv = spawn_mock_server(|_, _| sse_response(OPENAI_SSE)).await;
        let provider = OpenAIProvider::new().unwrap();
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            Arc::new(tool_result("c1", "out")),
        ];
        let tools = defs(&["base_a", "d1"]);

        run_stream_ok(
            &provider,
            &messages,
            &tools,
            &config(&srv.endpoint, ToolSupportConfig::SystemTools),
        )
        .await;
        run_stream_ok(
            &provider,
            &messages,
            &tools,
            &config(&srv.endpoint, ToolSupportConfig::None),
        )
        .await;

        assert_eq!(srv.call_count(), 2, "empty deltas must not trigger retry");
        let captured = srv.captured();
        assert_eq!(captured[0].body, captured[1].body);
        assert!(!has_system_tools(&captured[0].body));
        assert_eq!(
            tool_names_json(&captured[0].body["tools"]),
            vec!["base_a", "d1"]
        );

        // Even if plain TopLevel body gets 400, SystemTools empty-deltas does not mark degrade.
        let srv400 = spawn_mock_server(|_, _| error_400("bad request")).await;
        let cfg = config(&srv400.endpoint, ToolSupportConfig::SystemTools);
        for _ in 0..2 {
            let err = provider
                .stream(&messages, &tools, &cfg)
                .await
                .err()
                .unwrap();
            assert!(matches!(err, ProviderError::Http(_)));
        }
        assert_eq!(
            srv400.call_count(),
            2,
            "each call makes 1 plain TopLevel attempt"
        );
        for req in srv400.captured() {
            assert!(!has_system_tools(&req.body));
        }
    }

    #[tokio::test]
    async fn system_tools_400_retry_also_400_not_cached() {
        let srv = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let provider = OpenAIProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::SystemTools);
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_result("c1", "out"), &["d1"]),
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
            assert!(
                has_system_tools(&captured[2 * round].body),
                "uncached failure must retry incremental on next call"
            );
            assert!(!has_system_tools(&captured[2 * round + 1].body));
        }
    }

    #[tokio::test]
    async fn system_tools_500_does_not_mark_degraded() {
        let srv = spawn_mock_server(|_, _| {
            (
                "500 Internal Server Error",
                "application/json",
                json!({"error": {"message": "boom"}}).to_string(),
            )
        })
        .await;
        let provider = OpenAIProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::SystemTools);
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_result("c1", "out"), &["d1"]),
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
            assert!(has_system_tools(&srv.captured()[round].body));
        }
    }

    #[tokio::test]
    async fn system_tools_shrink_guard_emits_top_level_body() {
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "d1")])),
            with_unlocks(tool_result("c1", "out"), &["d1"]),
        ];
        // d1 was unlocked in _meta but removed from current tools (blocklist/hidden/unload).
        let tools = defs(&["base_a", "base_b"]);

        let srv = spawn_mock_server(|_, _| sse_response(OPENAI_SSE)).await;
        let provider = OpenAIProvider::new().unwrap();
        run_stream_ok(
            &provider,
            &messages,
            &tools,
            &config(&srv.endpoint, ToolSupportConfig::SystemTools),
        )
        .await;
        run_stream_ok(
            &provider,
            &messages,
            &tools,
            &config(&srv.endpoint, ToolSupportConfig::None),
        )
        .await;
        let captured = srv.captured();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].body, captured[1].body);
        assert!(!has_system_tools(&captured[0].body));
        assert_eq!(
            tool_names_json(&captured[0].body["tools"]),
            vec!["base_a", "base_b"]
        );
    }

    #[test]
    fn convert_messages_with_deltas_planner_never_anchors_on_internal() {
        let mut internal = Message {
            role: Role::Internal,
            content: vec![ContentBlock::Text {
                text: "internal note".to_string(),
            }],
            ..Default::default()
        };
        internal.metadata = Some(std::collections::HashMap::from([(
            TOOL_ADDITIONS_META_KEY.to_string(),
            "[\"late_ignored\"]".to_string(),
        )]));

        let img = ContentBlock::ImageUrl {
            image_url: crate::types::ImageUrl {
                url: "data:image/png;base64,QUJD".to_string(),
                detail: None,
            },
        };
        let mut t1 = tool_result("c1", "out1");
        t1.content.push(img.clone());
        let t1 = with_unlocks(t1, &["late_x"]);
        let mut t2 = tool_result("c2", "out2");
        t2.content.push(img);
        let msgs = vec![t1, Arc::new(internal), Arc::new(t2)];
        let tools = defs(&["base", "late_x"]);
        let plan = crate::provider::tool_mode::plan_tool_projection(&msgs, &tools);
        assert!(!plan.force_top_level);
        let deltas = deltas_by_index(&plan);
        assert_eq!(deltas.len(), 1);
        assert!(deltas.keys().all(|&i| msgs[i].role != Role::Internal));

        let wire: Vec<Value> = OpenAIProvider::convert_messages_with_deltas(&msgs, &deltas)
            .into_iter()
            .map(|m| serde_json::to_value(m).unwrap())
            .collect();
        let roles: Vec<&str> = wire.iter().map(|m| m["role"].as_str().unwrap()).collect();
        let sys_positions: Vec<usize> = roles
            .iter()
            .enumerate()
            .filter(|(_, r)| **r == "system")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(sys_positions.len(), 1, "{wire:?}");
        let sys_pos = sys_positions[0];
        let last_tool_pos = roles.iter().rposition(|r| *r == "tool").unwrap();
        assert!(sys_pos > last_tool_pos, "{wire:?}");
        assert_eq!(wire[sys_pos]["tools"][0]["function"]["name"], "late_x");

        // baseline ∪ emitted covers every tool, nothing lost.
        let baseline = defs(&["base"]);
        let mut all: Vec<String> = baseline.iter().map(|t| t.name.clone()).collect();
        for m in &wire {
            if let Some(ts) = m.get("tools").and_then(Value::as_array) {
                for t in ts {
                    all.push(t["function"]["name"].as_str().unwrap().to_string());
                }
            }
        }
        all.sort();
        assert_eq!(all, vec!["base", "late_x"]);
    }

    #[tokio::test]
    async fn with_tool_fallback_builder_shares_cloned_cache() {
        let srv = spawn_mock_server(|_, body| {
            if has_system_tools(body) {
                error_400("bad system tools")
            } else {
                sse_response(OPENAI_SSE)
            }
        })
        .await;
        let fb = crate::provider::tool_mode::ToolProjectionFallback::new();
        let p1 = OpenAIProvider::new()
            .unwrap()
            .with_tool_fallback(fb.clone());
        let p2 = OpenAIProvider::new().unwrap().with_tool_fallback(fb);
        let messages = vec![
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_result("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);
        let cfg = config(&srv.endpoint, ToolSupportConfig::SystemTools);

        run_stream_ok(&p1, &messages, &tools, &cfg).await;
        assert_eq!(srv.call_count(), 2);
        run_stream_ok(&p2, &messages, &tools, &cfg).await;
        assert_eq!(
            srv.call_count(),
            3,
            "cloned fallback cache shared via builder"
        );
        assert!(!has_system_tools(&srv.captured()[2].body));
    }
}
