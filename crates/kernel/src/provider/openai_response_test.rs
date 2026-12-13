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
    assert!(matches!(
        err,
        ProviderError::Api {
            code: Some(ref code),
            retryable: false,
            ..
        } if code == "context_length_exceeded"
    ));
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
    assert!(matches!(
        err,
        ProviderError::Api {
            code: Some(ref code),
            retryable: false,
            ..
        } if code == "context_length_exceeded"
    ));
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
    assert!(matches!(
        err,
        ProviderError::Api {
            code: Some(ref code),
            retryable: false,
            ..
        } if code == "input_too_long"
    ));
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
