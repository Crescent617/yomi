use super::*;
use crate::types::{ImageUrl, ToolCall};

// ==== helpers ====

fn user_msg(text: &str) -> Arc<Message> {
    Arc::new(Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
        ..Default::default()
    })
}

fn system_msg(text: &str) -> Arc<Message> {
    Arc::new(Message {
        role: Role::System,
        content: vec![ContentBlock::Text { text: text.into() }],
        ..Default::default()
    })
}

// ==== message conversion ====

#[test]
fn test_extract_instructions() {
    let messages = vec![
        system_msg("You are helpful."),
        user_msg("hi"),
        system_msg("Be concise."),
    ];
    let instructions = OpenAIResponseProvider::extract_instructions(&messages);
    assert_eq!(
        instructions.as_deref(),
        Some("You are helpful.\n\nBe concise.")
    );

    let messages = vec![user_msg("hi")];
    assert!(OpenAIResponseProvider::extract_instructions(&messages).is_none());
}

#[test]
fn test_convert_messages_system_excluded() {
    let messages = vec![system_msg("sys"), user_msg("hello")];
    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 1);
    match &items[0] {
        InputItem::Message { role, content } => {
            assert_eq!(role, "user");
            assert_eq!(content.len(), 1);
            assert!(matches!(&content[0], ContentPart::InputText { text } if text == "hello"));
        }
        other => panic!("Expected user message, got {other:?}"),
    }
}

#[test]
fn test_convert_messages_internal_filtered() {
    let messages = vec![
        Arc::new(Message {
            role: Role::Internal,
            content: vec![ContentBlock::Text {
                text: "internal".into(),
            }],
            ..Default::default()
        }),
        user_msg("hi"),
    ];
    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 1);
}

#[test]
fn test_convert_assistant_with_tool_calls() {
    let messages = vec![Arc::new(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "Let me check.".into(),
        }],
        tool_calls: Some(vec![ToolCall {
            id: "call_abc".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"cmd": "ls"}),
            signature: None,
        }]),
        ..Default::default()
    })];

    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 2);
    assert!(matches!(
        &items[0],
        InputItem::Message { role, .. } if role == "assistant"
    ));
    match &items[1] {
        InputItem::FunctionCall {
            call_id,
            name,
            arguments,
        } => {
            assert_eq!(call_id, "call_abc");
            assert_eq!(name, "bash");
            let parsed: Value = serde_json::from_str(arguments).unwrap();
            assert_eq!(parsed, serde_json::json!({"cmd": "ls"}));
        }
        other => panic!("Expected FunctionCall, got {other:?}"),
    }
}

#[test]
fn test_convert_tool_result() {
    let messages = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![ContentBlock::Text {
            text: "file1\nfile2".into(),
        }],
        tool_call_id: Some("call_abc".into()),
        ..Default::default()
    })];

    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 1);
    match &items[0] {
        InputItem::FunctionCallOutput { call_id, output } => {
            assert_eq!(call_id, "call_abc");
            assert!(
                matches!(output, ToolOutput::Text(t) if t == "file1\nfile2"),
                "Expected text output, got {output:?}"
            );
        }
        other => panic!("Expected FunctionCallOutput, got {other:?}"),
    }
}

#[test]
fn test_convert_tool_result_with_image() {
    // Tool result with text + image must use the array output form so the
    // image reaches the model (OpenAPI: output = string | [input_text |
    // input_image | input_file]).
    let messages = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![
            ContentBlock::Text {
                text: "screenshot captured".into(),
            },
            ContentBlock::ImageUrl {
                image_url: ImageUrl {
                    url: "data:image/png;base64,AAAA".into(),
                    detail: None,
                },
            },
        ],
        tool_call_id: Some("call_img".into()),
        ..Default::default()
    })];

    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 1);
    match &items[0] {
        InputItem::FunctionCallOutput { call_id, output } => {
            assert_eq!(call_id, "call_img");
            match output {
                ToolOutput::Parts(parts) => {
                    assert_eq!(parts.len(), 2, "Expected [InputText, InputImage]");
                    assert!(
                        matches!(&parts[0], ContentPart::InputText { text } if text == "screenshot captured")
                    );
                    assert!(
                        matches!(&parts[1], ContentPart::InputImage { image_url, .. } if image_url == "data:image/png;base64,AAAA")
                    );
                }
                ToolOutput::Text(_) => panic!("Expected Parts output, got {output:?}"),
            }

            // Wire format: output serializes as an array of typed parts
            let json = serde_json::to_value(&items[0]).unwrap();
            assert!(json["output"].is_array(), "got: {json}");
            assert_eq!(json["output"][0]["type"], "input_text");
            assert_eq!(json["output"][1]["type"], "input_image");
            assert_eq!(json["output"][1]["image_url"], "data:image/png;base64,AAAA");
        }
        other => panic!("Expected FunctionCallOutput, got {other:?}"),
    }
}

#[test]
fn test_convert_tool_result_without_call_id_skipped() {
    let messages = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![ContentBlock::Text {
            text: "orphan".into(),
        }],
        tool_call_id: None,
        ..Default::default()
    })];
    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert!(items.is_empty());
}

#[test]
fn test_convert_user_image() {
    let messages = vec![Arc::new(Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: "what is this?".into(),
            },
            ContentBlock::ImageUrl {
                image_url: ImageUrl {
                    url: "data:image/png;base64,AAAA".into(),
                    detail: Some("high".into()),
                },
            },
        ],
        ..Default::default()
    })];

    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 1);
    match &items[0] {
        InputItem::Message { content, .. } => {
            assert_eq!(content.len(), 2);
            assert!(matches!(&content[0], ContentPart::InputText { .. }));
            match &content[1] {
                ContentPart::InputImage { image_url, detail } => {
                    assert_eq!(image_url, "data:image/png;base64,AAAA");
                    assert_eq!(detail.as_deref(), Some("high"));
                }
                other => panic!("Expected InputImage, got {other:?}"),
            }
        }
        other => panic!("Expected Message, got {other:?}"),
    }
}

#[test]
fn test_convert_thinking_block_dropped() {
    let messages = vec![Arc::new(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                thinking: "hmm...".into(),
                signature: None,
            },
            ContentBlock::Text {
                text: "answer".into(),
            },
        ],
        ..Default::default()
    })];

    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 1);
    match &items[0] {
        InputItem::Message { content, .. } => {
            // Only the text remains; thinking is dropped (Phase 1)
            assert_eq!(content.len(), 1);
            assert!(matches!(&content[0], ContentPart::OutputText { text } if text == "answer"));
        }
        other => panic!("Expected Message, got {other:?}"),
    }
}

#[test]
fn test_convert_tools_flat_format() {
    let tools = vec![Arc::new(ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: serde_json::json!({"type": "object"}),
        estimated_tokens: 0,
    })];
    let converted = OpenAIResponseProvider::convert_tools(&tools);
    assert_eq!(converted.len(), 1);

    // Verify serialized wire format is flat (no nested "function" object)
    let json = serde_json::to_value(&converted[0]).unwrap();
    assert_eq!(json["type"], "function");
    assert_eq!(json["name"], "read");
    assert_eq!(json["description"], "Read a file");
    assert!(json.get("function").is_none());
}

// ==== request serialization ====

#[test]
fn test_input_item_wire_format() {
    let item = InputItem::FunctionCallOutput {
        call_id: "call_1".into(),
        output: ToolOutput::Text("ok".into()),
    };
    let json = serde_json::to_value(&item).unwrap();
    assert_eq!(json["type"], "function_call_output");
    assert_eq!(json["call_id"], "call_1");
    assert_eq!(json["output"], "ok");

    let item = InputItem::Message {
        role: "user".into(),
        content: vec![ContentPart::InputText { text: "hi".into() }],
    };
    let json = serde_json::to_value(&item).unwrap();
    assert_eq!(json["type"], "message");
    assert_eq!(json["content"][0]["type"], "input_text");
}

#[test]
fn test_request_max_output_tokens_is_optional() {
    let request = ResponsesRequest {
        model: "gpt-test".into(),
        input: Vec::new(),
        instructions: None,
        tools: None,
        stream: true,
        store: false,
        max_output_tokens: None,
        temperature: None,
        reasoning: None,
    };
    let json = serde_json::to_value(request).unwrap();
    assert!(json.get("max_output_tokens").is_none());

    let request = ResponsesRequest {
        model: "gpt-test".into(),
        input: Vec::new(),
        instructions: None,
        tools: None,
        stream: true,
        store: false,
        max_output_tokens: Some(1234),
        temperature: None,
        reasoning: None,
    };
    let json = serde_json::to_value(request).unwrap();
    assert_eq!(json["max_output_tokens"], 1234);
}

// ==== assembler: text streaming ====

#[test]
fn test_assembler_text_stream() {
    let mut assembler = ResponseAssembler::new();

    let items = assembler
        .process(
            r#"{"type":"response.created","response":{"id":"resp_123","status":"in_progress"}}"#,
        )
        .unwrap();
    assert!(items.is_empty());

    let items = assembler
        .process(r#"{"type":"response.output_text.delta","output_index":0,"delta":"Hello"}"#)
        .unwrap();
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::Chunk(ContentChunk::Text(t)) if t == "Hello"
    ));

    let items = assembler
        .process(r#"{"type":"response.output_text.delta","output_index":0,"delta":" world"}"#)
        .unwrap();
    assert_eq!(items.len(), 1);

    let items = assembler
        .process(
            r#"{"type":"response.completed","response":{"id":"resp_123","status":"completed","usage":{"input_tokens":10,"output_tokens":5,"input_tokens_details":{"cached_tokens":3}}}}"#,
        )
        .unwrap();

    // TokenUsage + ResponseMeta + Complete
    assert_eq!(items.len(), 3);
    assert!(matches!(
        &items[0],
        ModelStreamItem::TokenUsage(crate::provider::TokenUsage {
            prompt_tokens: 10,
            completion_tokens: 5,
            cached_tokens: Some(3),
        })
    ));
    assert!(matches!(
        &items[1],
        ModelStreamItem::ResponseMeta {
            response_id,
            finish_reason: Some(FinishReason::Stop),
        } if response_id.as_deref() == Some("resp_123")
    ));
    assert!(matches!(items[2], ModelStreamItem::Complete));
    assert!(assembler.done);

    // Double finish is guarded
    assert!(assembler.finish().is_empty());
}

// ==== assembler: reasoning summary ====

#[test]
fn test_assembler_reasoning_summary_delta() {
    let mut assembler = ResponseAssembler::new();
    let items = assembler
        .process(
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"Thinking..."}"#,
        )
        .unwrap();
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::Chunk(ContentChunk::Thinking { thinking, signature: None }) if thinking == "Thinking..."
    ));
}

// ==== assembler: tool calls ====

#[test]
fn test_assembler_single_tool_call() {
    let mut assembler = ResponseAssembler::new();

    // Tool call item added
    let items = assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_123","name":"bash","arguments":""}}"#,
        )
        .unwrap();
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::ToolCallDelta { id, name, arguments_delta }
            if id == "call_123" && name == "bash" && arguments_delta.is_empty()
    ));

    // Arguments stream in
    let items = assembler
        .process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"cmd\":\""}"#,
        )
        .unwrap();
    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        ModelStreamItem::ToolCallDelta { arguments_delta, .. } if arguments_delta == "{\"cmd\":\""
    ));

    let items = assembler
        .process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"ls\"}"}"#,
        )
        .unwrap();
    assert_eq!(items.len(), 1);

    // Item done -> complete ToolCall with call_id as id
    let items = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_123","name":"bash","arguments":"{\"cmd\":\"ls\"}"}}"#,
        )
        .unwrap();
    assert_eq!(items.len(), 1);
    match &items[0] {
        ModelStreamItem::ToolCall(call) => {
            assert_eq!(call.id, "call_123");
            assert_eq!(call.name, "bash");
            assert_eq!(call.arguments, serde_json::json!({"cmd": "ls"}));
        }
        other => panic!("Expected ToolCall, got {other:?}"),
    }

    // completed -> finish_reason synthesized as ToolCalls
    let items = assembler
        .process(r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed"}}"#)
        .unwrap();
    assert!(items.iter().any(|i| matches!(
        i,
        ModelStreamItem::ResponseMeta {
            finish_reason: Some(FinishReason::ToolCalls),
            ..
        }
    )));
}

#[test]
fn test_assembler_parallel_tool_calls() {
    let mut assembler = ResponseAssembler::new();

    let _ = assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"read","arguments":""}}"#,
        )
        .unwrap();
    let _ = assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_2","name":"write","arguments":""}}"#,
        )
        .unwrap();

    // Interleaved argument deltas
    let _ = assembler
        .process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":\"a\"}"}"#,
        )
        .unwrap();
    let _ = assembler
        .process(
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":\"b\"}"}"#,
        )
        .unwrap();

    let items = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a\"}"}}"#,
        )
        .unwrap();
    assert!(
        matches!(&items[0], ModelStreamItem::ToolCall(c) if c.id == "call_1" && c.arguments == serde_json::json!({"path": "a"}))
    );

    let items = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"call_2","name":"write","arguments":"{\"path\":\"b\"}"}}"#,
        )
        .unwrap();
    assert!(
        matches!(&items[0], ModelStreamItem::ToolCall(c) if c.id == "call_2" && c.arguments == serde_json::json!({"path": "b"}))
    );
}

#[test]
fn test_assembler_tool_call_from_deltas_when_done_has_no_arguments() {
    // output_item.done without arguments field -> fall back to accumulated deltas
    let mut assembler = ResponseAssembler::new();

    let _ = assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_9","name":"grep","arguments":""}}"#,
        )
        .unwrap();
    let _ = assembler
        .process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"pattern\":\"foo\"}"}"#,
        )
        .unwrap();

    let items = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_9","name":"grep"}}"#,
        )
        .unwrap();
    assert!(
        matches!(&items[0], ModelStreamItem::ToolCall(c) if c.arguments == serde_json::json!({"pattern": "foo"}))
    );
}

#[test]
fn test_assembler_invalid_arguments_are_parse_error() {
    let mut assembler = ResponseAssembler::new();

    let _ = assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":""}}"#,
        )
        .unwrap();
    let err = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":"not json"}}"#,
        )
        .unwrap_err();
    assert!(matches!(err, ProviderError::Parse(_)));
    assert!(!err.is_retryable());
}

#[test]
fn test_assembler_completed_with_partial_call_is_retryable_protocol_error() {
    let mut assembler = ResponseAssembler::new();

    let _ = assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_x","name":"bash","arguments":""}}"#,
        )
        .unwrap();
    let _ = assembler
        .process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{}"}"#,
        )
        .unwrap();

    let err = assembler
        .process(r#"{"type":"response.completed","response":{"status":"completed"}}"#)
        .unwrap_err();

    assert!(matches!(err, ProviderError::Sse(_)));
    assert!(err.is_retryable());
    assert!(err.to_string().contains("response.completed"));
    assert!(err.to_string().contains("response.output_item.done"));
    assert!(!assembler.done);
    assert!(!assembler.finished);
    assert_eq!(assembler.partial_calls.len(), 1);
}

// ==== assembler: terminal states & errors ====

#[test]
fn test_assembler_incomplete_max_tokens() {
    let mut assembler = ResponseAssembler::new();
    let items = assembler
        .process(
            r#"{"type":"response.incomplete","response":{"id":"resp_2","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":100,"output_tokens":50}}}"#,
        )
        .unwrap();

    assert!(items.iter().any(|i| matches!(
        i,
        ModelStreamItem::ResponseMeta {
            finish_reason: Some(FinishReason::MaxTokens),
            ..
        }
    )));
    assert!(items.iter().any(|i| matches!(
        i,
        ModelStreamItem::TokenUsage(crate::provider::TokenUsage {
            prompt_tokens: 100,
            completion_tokens: 50,
            cached_tokens: None,
        })
    )));
}

#[test]
fn test_assembler_idless_incomplete_propagates_finish_reason() {
    let mut assembler = ResponseAssembler::new();
    let items = assembler
        .process(
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
        )
        .unwrap();

    assert!(matches!(
        &items[0],
        ModelStreamItem::ResponseMeta {
            response_id: None,
            finish_reason: Some(FinishReason::MaxTokens),
        }
    ));
    assert!(matches!(items[1], ModelStreamItem::Complete));
}

#[test]
fn test_terminal_event_type_is_authoritative() {
    let mut assembler = ResponseAssembler::new();
    let items = assembler
        .process(
            r#"{"type":"response.completed","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
        )
        .unwrap();

    assert!(matches!(
        &items[0],
        ModelStreamItem::ResponseMeta {
            response_id: None,
            finish_reason: Some(FinishReason::Stop),
        }
    ));
}

#[test]
fn test_incomplete_with_completed_call_preserves_tool_calls() {
    let mut assembler = ResponseAssembler::new();
    assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_done","name":"read"}}"#,
        )
        .unwrap();
    let completed_items = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_done","name":"read","arguments":"{}"}}"#,
        )
        .unwrap();
    assert!(matches!(
        &completed_items[0],
        ModelStreamItem::ToolCall(call) if call.id == "call_done"
    ));

    let items = assembler
        .process(
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        )
        .unwrap();

    assert!(items.iter().any(|item| matches!(
        item,
        ModelStreamItem::ResponseMeta {
            finish_reason: Some(FinishReason::ToolCalls),
            ..
        }
    )));
    assert!(items
        .iter()
        .any(|item| matches!(item, ModelStreamItem::Complete)));
    assert!(assembler.partial_calls.is_empty());
}

#[test]
fn test_incomplete_with_partial_call_preserves_completed_call_and_discards_partial_call() {
    let mut assembler = ResponseAssembler::new();
    assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_done","name":"read"}}"#,
        )
        .unwrap();
    let completed_items = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_done","name":"read","arguments":"{}"}}"#,
        )
        .unwrap();
    assert!(matches!(
        &completed_items[0],
        ModelStreamItem::ToolCall(call) if call.id == "call_done"
    ));

    assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_partial","name":"bash"}}"#,
        )
        .unwrap();
    assembler
        .process(
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"cmd\":"}"#,
        )
        .unwrap();

    let items = assembler
        .process(
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        )
        .unwrap();

    assert!(items.iter().any(|item| matches!(
        item,
        ModelStreamItem::ResponseMeta {
            finish_reason: Some(FinishReason::ToolCalls),
            ..
        }
    )));
    assert!(items
        .iter()
        .any(|item| matches!(item, ModelStreamItem::Complete)));
    assert!(assembler.saw_function_call);
    assert!(assembler.partial_calls.is_empty());
    assert!(assembler.done);
    assert!(assembler.finished);
}

#[test]
fn test_assembler_premature_end_is_retryable_and_does_not_flush_partial_call() {
    for end in ["EOF", "[DONE]"] {
        let mut assembler = ResponseAssembler::new();
        assembler
            .process(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_x","name":"bash"}}"#,
            )
            .unwrap();
        assembler
            .process(
                r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"cmd\":"}"#,
            )
            .unwrap();

        let err = if end == "[DONE]" {
            assembler.process_stream_data(end).unwrap_err()
        } else {
            ResponseAssembler::unexpected_end(end)
        };
        assert!(matches!(err, ProviderError::Sse(_)));
        assert!(err.is_retryable());
        assert!(err.to_string().contains("before response.completed"));
        assert!(!assembler.finished);
        assert_eq!(assembler.partial_calls.len(), 1);
    }
}

#[test]
fn test_assembler_semantic_error_is_not_retryable() {
    let mut assembler = ResponseAssembler::new();
    let err = assembler
        .process(
            r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"context_length_exceeded","message":"too much input"}}}"#,
        )
        .unwrap_err();

    assert!(!err.is_retryable());
    assert!(matches!(err, ProviderError::ContextOverflow(_)));
}

#[test]
fn test_assembler_failed_event_is_error() {
    let mut assembler = ResponseAssembler::new();
    let result = assembler.process(
        r#"{"type":"response.failed","response":{"id":"resp_3","status":"failed","error":{"code":"server_error","message":"boom"}}}"#,
    );
    let err = result.unwrap_err();
    assert!(err.to_string().contains("boom"));
    assert!(err.is_retryable());
    assert!(matches!(
        err,
        ProviderError::Api {
            code: Some(ref code),
            retryable: true,
            ..
        } if code == "server_error"
    ));
}

#[test]
fn test_assembler_top_level_error_event() {
    let mut assembler = ResponseAssembler::new();
    let result = assembler
        .process(r#"{"type":"error","code":"rate_limited","message":"slow down","param":null}"#);
    let err = result.unwrap_err();
    assert!(err.to_string().contains("slow down"));
    assert!(err.is_retryable());
    assert!(matches!(
        err,
        ProviderError::Api {
            code: Some(ref code),
            retryable: true,
            ..
        } if code == "rate_limited"
    ));
}

#[test]
fn test_assembler_unknown_events_ignored() {
    let mut assembler = ResponseAssembler::new();
    for data in [
        r#"{"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}"#,
        r#"{"type":"response.output_text.done","output_index":0,"text":"full text"}"#,
        r#"{"type":"response.content_part.added","output_index":0,"part":{"type":"output_text","text":""}}"#,
        r#"{"type":"response.function_call_arguments.done","output_index":0,"arguments":"{}"}"#,
        r#"{"type":"response.some_future_event"}"#,
    ] {
        let items = assembler.process(data).unwrap();
        assert!(items.is_empty(), "event should be ignored: {data}");
    }
}

#[test]
fn test_assembler_wrapped_context_error_is_normalized() {
    let mut assembler = ResponseAssembler::new();
    let err = assembler
        .process_stream_data(
            r#"{"message":"received error while streaming: {\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\",\"message\":\"Your input exceeds the context window of this model.\",\"param\":\"input\"}"}"#,
        )
        .unwrap_err();

    assert!(err.is_context_overflow());
    assert!(!err.is_retryable());
    assert!(matches!(err, ProviderError::ContextOverflow(_)));
}

#[test]
fn test_assembler_typed_wrapped_context_error_is_normalized() {
    let mut assembler = ResponseAssembler::new();
    let err = assembler
        .process_stream_data(
            r#"{"type":"error","message":"received error while streaming: {\"code\":\"input_too_long\",\"message\":\"input tokens exceed the model's maximum\"}"}"#,
        )
        .unwrap_err();

    assert!(err.is_context_overflow());
    assert!(matches!(err, ProviderError::ContextOverflow(_)));
}

#[test]
fn test_assembler_invalid_json_is_parse_error() {
    let mut assembler = ResponseAssembler::new();
    let err = assembler.process("not json").unwrap_err();
    assert!(matches!(err, ProviderError::Parse(_)));
    assert!(!err.is_retryable());
}

#[test]
fn test_assembler_non_function_call_items_ignored() {
    let mut assembler = ResponseAssembler::new();
    // message / reasoning output items should not create partial calls
    let items = assembler
        .process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant"}}"#,
        )
        .unwrap();
    assert!(items.is_empty());
    let items = assembler
        .process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
        )
        .unwrap();
    assert!(items.is_empty());
    assert!(assembler.partial_calls.is_empty());
}

#[test]
fn test_convert_tool_output_image_only_uses_parts() {
    // 纯图无文本的 tool 结果：output 必须用数组形式（string 形式会丢图）。
    let messages = vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![ContentBlock::ImageUrl {
            image_url: ImageUrl {
                url: "data:image/png;base64,QUJD".into(),
                detail: None,
            },
        }],
        tool_call_id: Some("call_1".into()),
        ..Default::default()
    })];

    let items = OpenAIResponseProvider::convert_messages(&messages);
    assert_eq!(items.len(), 1);
    match &items[0] {
        InputItem::FunctionCallOutput {
            output: ToolOutput::Parts(parts),
            ..
        } => {
            assert_eq!(parts.len(), 1);
            assert!(
                matches!(&parts[0], ContentPart::InputImage { image_url, .. } if image_url == "data:image/png;base64,QUJD"),
                "expected InputImage part, got {parts:?}"
            );
        }
        other => panic!("expected FunctionCallOutput Parts, got {other:?}"),
    }
}

#[tokio::test]
async fn responses_reasoning_retry_and_temperature_gating() {
    use crate::provider::{ModelConfig, ThinkingConfig};
    use futures::StreamExt as _;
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
                let (status, content_type, resp_body) = match n {
                    0 => {
                        assert_eq!(body["reasoning"]["effort"], "none");
                        assert!(body["reasoning"].get("summary").is_none());
                        assert_eq!(body["temperature"], 0.4);
                        (
                            "400 Bad Request",
                            "application/json",
                            r#"{"error":{"message":"Unrecognized request argument supplied: reasoning"}}"#.to_string(),
                        )
                    }
                    1 => {
                        assert!(body.get("reasoning").is_none());
                        assert_eq!(body["temperature"], 0.4);
                        (
                            "200 OK",
                            "text/event-stream",
                            concat!(
                                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}\n\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\"}}\n\n",
                            )
                            .to_string(),
                        )
                    }
                    2 => {
                        assert_eq!(body["reasoning"]["effort"], "high");
                        assert_eq!(body["reasoning"]["summary"], "auto");
                        assert!(body.get("temperature").is_none());
                        (
                            "400 Bad Request",
                            "application/json",
                            r#"{"error":{"param":"reasoning","code":"unsupported_value","message":"Unsupported value: 'high'"}}"#.to_string(),
                        )
                    }
                    other => panic!("unexpected call {other}"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let provider = OpenAIResponseProvider::new().unwrap();
    let base = ModelConfig {
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "k".to_string(),
        max_tokens: Some(512),
        temperature: Some(0.4),
        ..Default::default()
    };
    let messages = vec![user_msg("hi")];

    // Disabled thinking with explicit "none" keeps temperature and drops summary;
    // unrecognized reasoning field retries once without it.
    let mut stream = provider
        .stream(
            &messages,
            &[],
            &ModelConfig {
                thinking: ThinkingConfig {
                    enabled: false,
                    budget_tokens: 0,
                    effort: Some("none".to_string()),
                },
                ..base.clone()
            },
        )
        .await
        .unwrap();
    let mut text = String::new();
    while let Some(item) = stream.next().await {
        if let crate::provider::ModelStreamItem::Chunk(crate::event::ContentChunk::Text(t)) =
            item.unwrap()
        {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "ok");

    // Invalid reasoning value must NOT be retried (would silently re-enable reasoning).
    let err = provider
        .stream(
            &messages,
            &[],
            &ModelConfig {
                thinking: ThinkingConfig {
                    enabled: true,
                    budget_tokens: 0,
                    effort: Some("high".to_string()),
                },
                ..base
            },
        )
        .await
        .err()
        .expect("invalid reasoning value must fail");
    assert!(matches!(err, crate::provider::ProviderError::Http(_)));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

// ==== tool projection (AdditionalTools / ToolSearch) and 400 fallback ====

mod tool_projection {
    use super::*;
    use crate::config::ModelProvider;
    use crate::provider::test_support::{
        drain_stream, error_400, spawn_mock_server, sse_response, streamed_text,
    };
    use crate::provider::tool_mode::ToolSupportConfig;
    use crate::types::TOOL_ADDITIONS_META_KEY;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};

    const RESPONSES_SSE: &str = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\"}}\n\n",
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
            provider: ModelProvider::OpenAIResponse,
            model_id: "stub".to_string(),
            endpoint: endpoint.to_string(),
            api_key: "test-key".to_string(),
            max_tokens: Some(512),
            tool_support: support,
            ..Default::default()
        }
    }

    fn has_projection_input(body: &Value) -> bool {
        body["input"].as_array().unwrap().iter().any(|item| {
            matches!(
                item["type"].as_str(),
                Some("additional_tools" | "tool_search_call" | "tool_search_output")
            )
        })
    }

    fn top_level_tool_names(body: &Value) -> Vec<String> {
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn flat_tool(name: &str) -> Value {
        json!({
            "type": "function",
            "name": name,
            "description": format!("desc {name}"),
            "parameters": {"type": "object", "properties": {}}
        })
    }

    type Round = (Vec<Arc<Message>>, Vec<Arc<ToolDefinition>>);

    async fn capture_bodies(support: ToolSupportConfig, rounds: &[Round]) -> Vec<Value> {
        let srv = spawn_mock_server(|_, _| sse_response(RESPONSES_SSE)).await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let cfg = config(&srv.endpoint, support);
        for (msgs, tools) in rounds {
            let stream = provider.stream(msgs, tools, &cfg).await.unwrap();
            let items = drain_stream(stream).await.unwrap();
            assert_eq!(streamed_text(&items), "ok");
        }
        srv.captured().into_iter().map(|r| r.body).collect()
    }

    #[tokio::test]
    async fn additional_tools_exact_payload_and_positions() {
        let messages = vec![
            system_msg("instructions text"),
            user_msg("before"),
            Arc::new(assistant_calls(&[
                ("c1", "alpha_base"),
                ("c2", "beta_base"),
            ])),
            with_unlocks(tool_msg("c1", "out1"), &["late_b", "late_a"]),
            Arc::new(tool_msg("c2", "out2")),
            user_msg("after"),
        ];
        let tools = defs(&["beta_base", "late_b", "alpha_base", "late_a"]);
        let bodies = capture_bodies(ToolSupportConfig::AdditionalTools, &[(messages, tools)]).await;
        let body = &bodies[0];

        assert!(body.get("tools").is_none());
        assert_eq!(body["instructions"], "instructions text");
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            input[0],
            json!({
                "type": "additional_tools",
                "role": "developer",
                "tools": [flat_tool("alpha_base"), flat_tool("beta_base")]
            })
        );

        // Order: baseline, user before, 2 calls, 2 outputs, notice, delta, user after.
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["call_id"], "c1");
        assert_eq!(input[5]["type"], "function_call_output");
        assert_eq!(input[5]["call_id"], "c2");
        assert_eq!(
            input[6],
            json!({
                "type": "message",
                "role": "system",
                "content": [{
                    "type": "input_text",
                    "text": crate::provider::openai_response::INCREMENTAL_TOOLS_NOTICE
                }]
            })
        );
        assert_eq!(
            input[7],
            json!({
                "type": "additional_tools",
                "role": "developer",
                "tools": [flat_tool("late_a"), flat_tool("late_b")]
            })
        );
        assert_eq!(input[8]["role"], "user");
        assert_eq!(input[8]["content"][0]["text"], "after");
        assert_eq!(input.len(), 9);

        let mut all_names: Vec<&str> = Vec::new();
        for item in input {
            if item["type"] == "additional_tools" {
                for t in item["tools"].as_array().unwrap() {
                    assert!(t.get("strict").is_none());
                    assert!(t.get("defer_loading").is_none());
                    assert!(t.get("function").is_none());
                    all_names.push(t["name"].as_str().unwrap());
                }
            }
        }
        all_names.sort_unstable();
        assert_eq!(
            all_names,
            vec!["alpha_base", "beta_base", "late_a", "late_b"]
        );
    }

    #[tokio::test]
    async fn additional_tools_delta_after_skipped_system_index() {
        let summary = with_unlocks(
            Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "internal summary".to_string(),
                }],
                ..Default::default()
            },
            &["d_sys"],
        );
        let messages = vec![user_msg("u0"), summary, user_msg("u1")];
        let tools = defs(&["base_a", "d_sys"]);
        let bodies = capture_bodies(ToolSupportConfig::AdditionalTools, &[(messages, tools)]).await;
        let input = bodies[0]["input"].as_array().unwrap();
        // u0 at original index 0; summary at original index 1 converts to no item
        // (its text goes to top-level instructions) and anchors delta 1.
        assert_eq!(input.len(), 5);
        assert_eq!(input[0]["type"], "additional_tools");
        assert_eq!(input[1]["content"][0]["text"], "u0");
        assert_eq!(input[2]["type"], "message");
        assert_eq!(
            input[2]["content"][0]["text"],
            crate::provider::openai_response::INCREMENTAL_TOOLS_NOTICE
        );
        assert_eq!(input[3]["type"], "additional_tools");
        assert_eq!(input[3]["tools"][0]["name"], "d_sys");
        assert_eq!(input[4]["content"][0]["text"], "u1");
    }

    #[tokio::test]
    async fn tool_search_exact_payload_and_stable_call_id() {
        let messages = vec![
            user_msg("hi"),
            Arc::new(assistant_calls(&[("c1", "alpha_base")])),
            with_unlocks(tool_msg("c1", "loaded"), &["late_b", "late_a"]),
            user_msg("next"),
        ];
        let tools = defs(&["late_b", "alpha_base", "late_a"]);
        let bodies = capture_bodies(
            ToolSupportConfig::ToolSearch,
            &[(messages.clone(), tools.clone()), (messages, tools)],
        )
        .await;
        assert_eq!(bodies.len(), 2);
        for body in &bodies {
            assert_eq!(top_level_tool_names(body), vec!["alpha_base"]);
            assert_eq!(body["tools"][0]["defer_loading"], Value::Null);
            assert!(body["tools"][0].get("defer_loading").is_none());
        }

        let input = bodies[0]["input"].as_array().unwrap();
        let call_pos = input
            .iter()
            .position(|i| i["type"] == "tool_search_call")
            .expect("tool_search_call present");
        assert_eq!(input[call_pos]["execution"], "client");
        assert_eq!(input[call_pos]["status"], "completed");
        assert_eq!(
            input[call_pos]["arguments"],
            json!({"query": "late_a late_b", "limit": 2})
        );
        let call_id = input[call_pos]["call_id"].as_str().unwrap();
        assert!(call_id.starts_with("yomi_tool_load_"));
        assert_eq!(call_id.len(), "yomi_tool_load_".len() + 16);

        let output = &input[call_pos + 1];
        assert_eq!(output["type"], "tool_search_output");
        assert_eq!(output["call_id"], call_id);
        assert_eq!(output["execution"], "client");
        assert_eq!(output["status"], "completed");
        assert_eq!(
            output["tools"],
            json!([
                {
                    "type": "function",
                    "name": "late_a",
                    "description": "desc late_a",
                    "parameters": {"type": "object", "properties": {}},
                    "defer_loading": true
                },
                {
                    "type": "function",
                    "name": "late_b",
                    "description": "desc late_b",
                    "parameters": {"type": "object", "properties": {}},
                    "defer_loading": true
                }
            ])
        );
        assert_eq!(input[call_pos - 1]["type"], "function_call_output");
        assert_eq!(input[call_pos + 2]["type"], "message");

        // Identical call_id across two stream calls (prefix cache stability).
        let call_id_2 = bodies[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "tool_search_call")
            .unwrap()["call_id"]
            .as_str()
            .unwrap();
        assert_eq!(call_id, call_id_2);
    }

    #[tokio::test]
    async fn responses_top_level_body_unchanged_for_none_and_auto() {
        let messages = vec![
            system_msg("sys"),
            user_msg("hi"),
            with_unlocks(tool_msg("c0", "orphan"), &["d1"]),
        ];
        // Orphan tool result has tool_call_id c0 without prior assistant call;
        // convert_messages still emits function_call_output in TopLevel.
        let tools = defs(&["base_a", "d1"]);
        let bodies = capture_bodies(
            ToolSupportConfig::None,
            &[(messages.clone(), tools.clone())],
        )
        .await;
        let bodies_auto = capture_bodies(ToolSupportConfig::Auto, &[(messages, tools)]).await;
        assert_eq!(bodies[0], bodies_auto[0]);
        assert!(!has_projection_input(&bodies[0]));
        assert_eq!(top_level_tool_names(&bodies[0]), vec!["base_a", "d1"]);
        for tool in bodies[0]["tools"].as_array().unwrap() {
            assert!(tool.get("defer_loading").is_none());
        }
    }

    fn growth_rounds() -> Vec<Round> {
        let base_msgs = vec![system_msg("sys"), user_msg("first")];
        let base_names = ["base_a", "base_b", "search_tools"];

        let msgs1 = base_msgs.clone();
        let tools1 = defs(&base_names);

        let mut msgs2 = msgs1.clone();
        msgs2.push(Arc::new(assistant_calls(&[("c1", "search_tools")])));
        msgs2.push(with_unlocks(tool_msg("c1", "found d1"), &["d1"]));
        msgs2.push(user_msg("after first load"));
        let tools2 = defs(&["base_a", "base_b", "d1", "search_tools"]);

        let mut msgs3 = msgs2.clone();
        msgs3.push(Arc::new(assistant_calls(&[
            ("c2a", "search_tools"),
            ("c2b", "base_a"),
        ])));
        msgs3.push(with_unlocks(tool_msg("c2a", "two"), &["d2_b", "d2_a"]));
        msgs3.push(Arc::new(tool_msg("c2b", "plain")));
        msgs3.push(user_msg("after second load"));
        let tools3 = defs(&["base_a", "base_b", "d1", "d2_a", "d2_b", "search_tools"]);

        vec![(msgs1, tools1), (msgs2, tools2), (msgs3, tools3)]
    }

    fn summary_rounds(summary_role: Role) -> Vec<Round> {
        let summary = with_unlocks(
            Message {
                role: summary_role,
                content: vec![ContentBlock::Text {
                    text: "summary of earlier turns".to_string(),
                }],
                ..Default::default()
            },
            &["d1", "d2"],
        );
        let m1 = vec![summary.clone(), user_msg("after compact")];
        let t1 = defs(&["base_a", "d1", "d2", "search_tools"]);
        let mut m2 = m1.clone();
        m2.push(Arc::new(assistant_calls(&[("c9", "d1")])));
        m2.push(Arc::new(tool_msg("c9", "ran d1")));
        m2.push(user_msg("more"));
        let t2 = t1.clone();
        vec![(m1, t1), (m2, t2)]
    }

    fn assert_prefix_growth(prev: &[Value], next: &[Value]) {
        assert!(next.len() >= prev.len());
        assert_eq!(&next[..prev.len()], prev);
    }

    #[tokio::test]
    async fn additional_tools_growing_prefix_and_summary() {
        let bodies = capture_bodies(ToolSupportConfig::AdditionalTools, &growth_rounds()).await;
        for b in &bodies {
            assert!(b.get("tools").is_none());
        }
        for pair in bodies.windows(2) {
            assert_prefix_growth(
                pair[0]["input"].as_array().unwrap(),
                pair[1]["input"].as_array().unwrap(),
            );
        }

        for role in [Role::System, Role::User] {
            let sb =
                capture_bodies(ToolSupportConfig::AdditionalTools, &summary_rounds(role)).await;
            assert!(sb[0].get("tools").is_none());
            assert!(sb[1].get("tools").is_none());
            assert_prefix_growth(
                sb[0]["input"].as_array().unwrap(),
                sb[1]["input"].as_array().unwrap(),
            );
        }
    }

    #[tokio::test]
    async fn tool_search_growing_prefix_and_summary() {
        let bodies = capture_bodies(ToolSupportConfig::ToolSearch, &growth_rounds()).await;
        for b in &bodies {
            assert_eq!(
                top_level_tool_names(b),
                vec!["base_a", "base_b", "search_tools"]
            );
        }
        for pair in bodies.windows(2) {
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            assert_prefix_growth(
                pair[0]["input"].as_array().unwrap(),
                pair[1]["input"].as_array().unwrap(),
            );
        }

        let sb = capture_bodies(ToolSupportConfig::ToolSearch, &summary_rounds(Role::System)).await;
        assert_eq!(sb[0]["tools"], sb[1]["tools"]);
        assert_prefix_growth(
            sb[0]["input"].as_array().unwrap(),
            sb[1]["input"].as_array().unwrap(),
        );
    }

    #[tokio::test]
    async fn additional_tools_empty_payload_is_top_level_without_retry_or_degrade() {
        use crate::provider::tool_mode::{ToolProjectionFallback, ToolWireMode};

        let messages = vec![system_msg("sys"), user_msg("hi")];
        let srv = spawn_mock_server(|_, _| sse_response(RESPONSES_SSE)).await;
        let fb = ToolProjectionFallback::new();
        let p_add = OpenAIResponseProvider::new()
            .unwrap()
            .with_tool_fallback(fb.clone());
        let cfg_add = config(&srv.endpoint, ToolSupportConfig::AdditionalTools);
        let stream = p_add.stream(&messages, &[], &cfg_add).await.unwrap();
        drain_stream(stream).await.unwrap();

        let p_top = OpenAIResponseProvider::new().unwrap();
        let cfg_top = config(&srv.endpoint, ToolSupportConfig::None);
        let stream = p_top.stream(&messages, &[], &cfg_top).await.unwrap();
        drain_stream(stream).await.unwrap();

        assert_eq!(srv.call_count(), 2);
        let captured = srv.captured();
        assert_eq!(captured[0].body, captured[1].body);
        assert_eq!(
            serde_json::to_vec(&captured[0].body).unwrap(),
            serde_json::to_vec(&captured[1].body).unwrap()
        );
        assert!(captured[0].body.get("tools").is_none());
        assert!(!has_projection_input(&captured[0].body));
        assert_eq!(
            fb.effective_mode(&cfg_add, ToolWireMode::AdditionalTools),
            ToolWireMode::AdditionalTools
        );

        // Even when the server answers 400, an already-TopLevel body must not retry or degrade.
        let srv_400 = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let fb_400 = ToolProjectionFallback::new();
        let p_400 = OpenAIResponseProvider::new()
            .unwrap()
            .with_tool_fallback(fb_400.clone());
        let cfg_400 = config(&srv_400.endpoint, ToolSupportConfig::AdditionalTools);
        assert!(
            p_400.stream(&messages, &[], &cfg_400).await.is_err(),
            "400 TopLevel body must return Err"
        );
        assert_eq!(srv_400.call_count(), 1);
        assert_eq!(
            fb_400.effective_mode(&cfg_400, ToolWireMode::AdditionalTools),
            ToolWireMode::AdditionalTools
        );
    }

    #[tokio::test]
    async fn additional_tools_nonempty_baseline_empty_deltas_keeps_additional_tools() {
        use crate::provider::tool_mode::{ToolProjectionFallback, ToolWireMode};

        let srv = spawn_mock_server(|_, body| {
            if has_projection_input(body) {
                error_400("Invalid request Error")
            } else {
                sse_response(RESPONSES_SSE)
            }
        })
        .await;
        let fb = ToolProjectionFallback::new();
        let provider = OpenAIResponseProvider::new()
            .unwrap()
            .with_tool_fallback(fb.clone());
        let messages = vec![user_msg("hi")];
        let tools = defs(&["base_a"]);
        let cfg = config(&srv.endpoint, ToolSupportConfig::AdditionalTools);

        let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
        let items = drain_stream(stream).await.unwrap();
        assert_eq!(streamed_text(&items), "ok");
        assert_eq!(srv.call_count(), 2);
        let captured = srv.captured();
        assert!(captured[0].body.get("tools").is_none());
        assert_eq!(captured[0].body["input"][0]["type"], "additional_tools");
        assert_eq!(captured[0].body["input"][0]["tools"][0]["name"], "base_a");
        assert!(!has_projection_input(&captured[1].body));
        assert_eq!(top_level_tool_names(&captured[1].body), vec!["base_a"]);
        assert_eq!(
            fb.effective_mode(&cfg, ToolWireMode::AdditionalTools),
            ToolWireMode::TopLevel
        );

        let p2 = OpenAIResponseProvider::new()
            .unwrap()
            .with_tool_fallback(fb);
        let stream = p2.stream(&messages, &tools, &cfg).await.unwrap();
        drain_stream(stream).await.unwrap();
        assert_eq!(
            srv.call_count(),
            3,
            "second request uses cached TopLevel degrade"
        );
    }

    #[tokio::test]
    async fn additional_tools_400_degrades_and_caches() {
        let srv = spawn_mock_server(|_, body| {
            if has_projection_input(body) {
                error_400("Invalid request Error")
            } else {
                sse_response(RESPONSES_SSE)
            }
        })
        .await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let messages = vec![
            user_msg("hi"),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);
        let cfg = config(&srv.endpoint, ToolSupportConfig::AdditionalTools);

        for _ in 0..2 {
            let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
            let items = drain_stream(stream).await.unwrap();
            assert_eq!(streamed_text(&items), "ok");
        }

        // First call: 2 HTTP requests; second call: 1 cached TopLevel request.
        assert_eq!(srv.call_count(), 3);
        let captured = srv.captured();
        assert!(has_projection_input(&captured[0].body));
        assert!(captured[0].body.get("tools").is_none());

        for req in &captured[1..] {
            assert!(!has_projection_input(&req.body));
            assert_eq!(top_level_tool_names(&req.body), vec!["base_a", "d1"]);
        }
    }

    #[tokio::test]
    async fn tool_search_400_degrades_and_caches() {
        let srv = spawn_mock_server(|_, body| {
            if has_projection_input(body) {
                error_400("Invalid request Error")
            } else {
                sse_response(RESPONSES_SSE)
            }
        })
        .await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let messages = vec![
            user_msg("hi"),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);
        let cfg = config(&srv.endpoint, ToolSupportConfig::ToolSearch);

        for _ in 0..2 {
            let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
            let items = drain_stream(stream).await.unwrap();
            assert_eq!(streamed_text(&items), "ok");
        }

        assert_eq!(srv.call_count(), 3);
        let captured = srv.captured();
        assert!(has_projection_input(&captured[0].body));
        assert_eq!(top_level_tool_names(&captured[0].body), vec!["base_a"]);
        for req in &captured[1..] {
            assert!(!has_projection_input(&req.body));
            assert_eq!(top_level_tool_names(&req.body), vec!["base_a", "d1"]);
            for tool in req.body["tools"].as_array().unwrap() {
                assert!(tool.get("defer_loading").is_none());
            }
        }
    }

    #[tokio::test]
    async fn tool_fallback_combines_with_reasoning_400_retry() {
        let rejected_reasoning_once = AtomicBool::new(false);
        let srv = spawn_mock_server(move |_, body| {
            let has_reasoning = body.get("reasoning").is_some();
            if has_projection_input(body) {
                // Generic 400 text without parameter keywords.
                error_400("Invalid request Error")
            } else if has_reasoning && !rejected_reasoning_once.swap(true, Ordering::SeqCst) {
                (
                    "400 Bad Request",
                    "application/json",
                    json!({
                        "error": {
                            "param": "reasoning",
                            "code": "unsupported_parameter",
                            "message": "Unrecognized request argument supplied: reasoning"
                        }
                    })
                    .to_string(),
                )
            } else {
                sse_response(RESPONSES_SSE)
            }
        })
        .await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let messages = vec![
            user_msg("hi"),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
        ];
        let tools = defs(&["base_a", "d1"]);
        let mut cfg = config(&srv.endpoint, ToolSupportConfig::AdditionalTools);
        cfg.thinking.effort = Some("medium".to_string());

        // Request 1 (AdditionalTools+reasoning) 400 -> Request 2 (TopLevel+reasoning)
        // 400 on reasoning -> Request 3 (TopLevel without reasoning) 200.
        let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
        let items = drain_stream(stream).await.unwrap();
        assert_eq!(streamed_text(&items), "ok");
        assert_eq!(srv.call_count(), 3);

        let captured = srv.captured();
        assert!(has_projection_input(&captured[0].body));
        assert!(captured[0].body.get("reasoning").is_some());
        assert!(!has_projection_input(&captured[1].body));
        assert!(captured[1].body.get("reasoning").is_some());
        assert!(!has_projection_input(&captured[2].body));
        assert!(captured[2].body.get("reasoning").is_none());

        // Causal rule: request 2 (TopLevel+reasoning) failed with 400 because of
        // `reasoning`, not tools — tool degradation must NOT be cached. Locking
        // into TopLevel here would wrongly penalize tools for a reasoning error.
        // Next stream call tries AdditionalTools again: request 4 gets generic
        // projection 400 -> request 5 (TopLevel+reasoning) now returns 200
        // (reasoning rejected only once), which confirms tools caused request 4's
        // 400 and caches TopLevel degradation.
        let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
        let items = drain_stream(stream).await.unwrap();
        assert_eq!(streamed_text(&items), "ok");
        assert_eq!(srv.call_count(), 5);
        let captured = srv.captured();
        assert!(
            has_projection_input(&captured[3].body),
            "next request may try incremental again when tool degrade was not cached"
        );
        assert!(captured[3].body.get("reasoning").is_some());
        assert!(!has_projection_input(&captured[4].body));
        assert!(captured[4].body.get("reasoning").is_some());

        // Now degradation IS cached: third stream call goes TopLevel directly (1 request).
        let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
        let items = drain_stream(stream).await.unwrap();
        assert_eq!(streamed_text(&items), "ok");
        assert_eq!(srv.call_count(), 6);
        let captured = srv.captured();
        assert!(!has_projection_input(&captured[5].body));
    }

    #[tokio::test]
    async fn responses_top_level_400_no_tool_retry() {
        let srv = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::None);
        let err = provider
            .stream(&[user_msg("hi")], &defs(&["base_a"]), &cfg)
            .await
            .err()
            .expect("TopLevel 400 must fail");
        assert!(matches!(err, ProviderError::Http(_)));
        assert_eq!(srv.call_count(), 1);
    }

    const NOTICE: &str = crate::provider::openai_response::INCREMENTAL_TOOLS_NOTICE;

    fn notice_count(input: &[Value]) -> usize {
        input
            .iter()
            .filter(|i| {
                i["type"] == "message"
                    && i["content"]
                        .as_array()
                        .is_some_and(|c| c.iter().any(|p| p["text"] == NOTICE))
            })
            .count()
    }

    fn multi_delta_messages() -> Vec<Arc<Message>> {
        vec![
            system_msg("sys instructions"),
            user_msg("u0"),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            with_unlocks(tool_msg("c1", "out1"), &["d1"]),
            user_msg("u1"),
            Arc::new(assistant_calls(&[("c2", "base_a")])),
            with_unlocks(tool_msg("c2", "out2"), &["d2"]),
        ]
    }

    #[tokio::test]
    async fn additional_tools_notice_placement_and_instruction_role() {
        let messages = multi_delta_messages();
        let tools = defs(&["base_a", "d1", "d2"]);

        // Non-reasoning: instructionRole = system; additional_tools role stays developer (pi).
        let bodies = capture_bodies(
            ToolSupportConfig::AdditionalTools,
            &[(messages.clone(), tools.clone())],
        )
        .await;
        let body = &bodies[0];
        assert_eq!(body["instructions"], "sys instructions");
        let input = body["input"].as_array().unwrap();
        let at_positions: Vec<usize> = input
            .iter()
            .enumerate()
            .filter(|(_, v)| v["type"] == "additional_tools")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(at_positions.len(), 3, "baseline + 2 deltas: {input:?}");
        assert_eq!(at_positions[0], 0);
        assert_eq!(
            notice_count(input),
            2,
            "notice only before non-first additional_tools"
        );
        for &p in &at_positions[1..] {
            assert_eq!(input[p - 1]["type"], "message");
            assert_eq!(input[p - 1]["role"], "system");
            assert_eq!(input[p - 1]["content"][0]["text"], NOTICE);
            assert_eq!(input[p]["role"], "developer");
        }
        assert_eq!(input[at_positions[0]]["role"], "developer");

        // Reasoning active: notice role = developer.
        let srv = spawn_mock_server(|_, _| sse_response(RESPONSES_SSE)).await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let mut cfg = config(&srv.endpoint, ToolSupportConfig::AdditionalTools);
        cfg.thinking.effort = Some("medium".to_string());
        let stream = provider.stream(&messages, &tools, &cfg).await.unwrap();
        drain_stream(stream).await.unwrap();
        let captured = srv.captured();
        let r_input = captured[0].body["input"].as_array().unwrap();
        assert_eq!(notice_count(r_input), 2);
        for item in r_input {
            if item["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|p| p["text"] == NOTICE))
            {
                assert_eq!(item["role"], "developer", "{item}");
            }
            if item["type"] == "additional_tools" {
                assert_eq!(item["role"], "developer", "{item}");
            }
        }

        // Multi-turn prefix stability with notices (two anchors + appended turn).
        let mut m_next = messages.clone();
        m_next.push(user_msg("u2"));
        m_next.push(Arc::new(assistant_calls(&[("c3", "d1")])));
        m_next.push(with_unlocks(tool_msg("c3", "out3"), &["d3"]));
        m_next.push(user_msg("u3"));
        let t_next = defs(&["base_a", "d1", "d2", "d3"]);
        let grow = capture_bodies(
            ToolSupportConfig::AdditionalTools,
            &[(messages, tools), (m_next, t_next)],
        )
        .await;
        assert_prefix_growth(
            grow[0]["input"].as_array().unwrap(),
            grow[1]["input"].as_array().unwrap(),
        );
    }

    #[tokio::test]
    async fn additional_tools_first_item_without_baseline_has_no_notice() {
        // pi omits notice when declaredAdditionalTools is still false (no baseline additional_tools).
        let messages = vec![
            user_msg("hi"),
            Arc::new(assistant_calls(&[("c1", "d1")])),
            with_unlocks(tool_msg("c1", "loaded"), &["d1"]),
        ];
        let tools = defs(&["d1"]); // baseline empty (all tools unlocked via _meta)
        let bodies = capture_bodies(ToolSupportConfig::AdditionalTools, &[(messages, tools)]).await;
        let input = bodies[0]["input"].as_array().unwrap();
        assert_eq!(
            notice_count(input),
            0,
            "no notice before very first additional_tools: {input:?}"
        );
        assert_eq!(
            input
                .iter()
                .filter(|i| i["type"] == "additional_tools")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn tool_search_deltas_empty_uses_top_level_directly() {
        let srv = spawn_mock_server(|_, _| sse_response(RESPONSES_SSE)).await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let messages = vec![
            user_msg("hi"),
            Arc::new(assistant_calls(&[("c1", "base_a")])),
            Arc::new(tool_msg("c1", "out")),
        ];
        let tools = defs(&["base_a", "d1"]);

        for support in [ToolSupportConfig::ToolSearch, ToolSupportConfig::None] {
            let stream = provider
                .stream(&messages, &tools, &config(&srv.endpoint, support))
                .await
                .unwrap();
            drain_stream(stream).await.unwrap();
        }
        assert_eq!(srv.call_count(), 2);
        let captured = srv.captured();
        assert_eq!(captured[0].body, captured[1].body);
        assert!(!has_projection_input(&captured[0].body));
        assert_eq!(
            top_level_tool_names(&captured[0].body),
            vec!["base_a", "d1"]
        );

        // Plain TopLevel-equivalent body 400 -> 1 attempt per call, no synthetic items, no degrade cache.
        let srv400 = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let cfg = config(&srv400.endpoint, ToolSupportConfig::ToolSearch);
        for _ in 0..2 {
            let err = provider
                .stream(&messages, &tools, &cfg)
                .await
                .err()
                .unwrap();
            assert!(matches!(err, ProviderError::Http(_)));
        }
        assert_eq!(srv400.call_count(), 2);
        for req in srv400.captured() {
            assert!(!has_projection_input(&req.body));
        }
    }

    #[tokio::test]
    async fn responses_shrink_guard_uses_top_level_for_additional_and_search() {
        let messages = vec![
            user_msg("hi"),
            Arc::new(assistant_calls(&[("c1", "d1")])),
            with_unlocks(tool_msg("c1", "out"), &["d1"]),
            user_msg("continue"),
        ];
        let tools = defs(&["base_a"]);
        for support in [
            ToolSupportConfig::AdditionalTools,
            ToolSupportConfig::ToolSearch,
        ] {
            let bodies = capture_bodies(support, &[(messages.clone(), tools.clone())]).await;
            let top = capture_bodies(
                ToolSupportConfig::None,
                &[(messages.clone(), tools.clone())],
            )
            .await;
            assert_eq!(
                bodies[0], top[0],
                "{support:?} must emit pure TopLevel body"
            );
            assert!(!has_projection_input(&bodies[0]));
            assert_eq!(top_level_tool_names(&bodies[0]), vec!["base_a"]);
        }
    }

    #[tokio::test]
    async fn additional_tools_400_top_level_also_400_not_cached() {
        let srv = spawn_mock_server(|_, _| error_400("Invalid request Error")).await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::AdditionalTools);
        let messages = vec![
            user_msg("hi"),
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
            assert!(has_projection_input(&captured[2 * round].body));
            assert!(!has_projection_input(&captured[2 * round + 1].body));
        }
    }

    #[tokio::test]
    async fn additional_tools_500_does_not_mark_degraded() {
        let srv = spawn_mock_server(|_, _| {
            (
                "500 Internal Server Error",
                "application/json",
                json!({"error": {"message": "boom"}}).to_string(),
            )
        })
        .await;
        let provider = OpenAIResponseProvider::new().unwrap();
        let cfg = config(&srv.endpoint, ToolSupportConfig::AdditionalTools);
        let messages = vec![
            user_msg("hi"),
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
            assert!(has_projection_input(&srv.captured()[round].body));
        }
    }
}
