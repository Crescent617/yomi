use super::*;
use crate::provider::test_support::{self, drain_stream, sse_response, streamed_text};
use crate::types::ToolCall;

fn user(text: &str) -> Arc<Message> {
    Arc::new(Message::user(text))
}

fn assistant(text: &str) -> Arc<Message> {
    Arc::new(Message::assistant(text))
}

fn system(text: &str) -> Arc<Message> {
    Arc::new(Message::system(text))
}

fn assistant_with_tool_call(id: &str, name: &str, args: Value) -> Arc<Message> {
    let mut m = Message::assistant("");
    m.tool_calls = Some(vec![ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: args,
        signature: None,
    }]);
    Arc::new(m)
}

fn tool_result(id: &str, text: &str) -> Arc<Message> {
    let mut m = Message::user(text);
    m.role = Role::Tool;
    m.tool_call_id = Some(id.to_string());
    Arc::new(m)
}

#[test]
fn test_system_instruction_merged() {
    let messages = vec![system("be nice"), user("hi"), system("and brief")];
    let sys = GeminiProvider::convert_system_instruction(&messages).expect("system instruction");
    assert_eq!(sys.role, "system");
    assert_eq!(sys.parts.len(), 2);
    assert_eq!(
        sys.parts[0].text.as_deref(),
        Some("be nice"),
        "system text should merge into one instruction"
    );
    let contents = GeminiProvider::convert_contents(&messages);
    assert!(
        contents.iter().all(|c| c.role != "system"),
        "system role must not appear in contents"
    );
}

#[test]
fn test_contents_merge_adjacent_same_role() {
    let messages = vec![user("a"), assistant("b"), assistant("c"), user("d")];
    let contents = GeminiProvider::convert_contents(&messages);
    assert_eq!(contents.len(), 3, "adjacent model turns merge");
    assert_eq!(contents[0].role, "user");
    assert_eq!(contents[1].role, "model");
    assert_eq!(contents[1].parts.len(), 2);
    assert_eq!(contents[2].role, "user");
}

#[test]
fn test_tool_roundtrip_function_call_and_response() {
    let messages = vec![
        user("run ls"),
        assistant_with_tool_call("call_1", "bash", serde_json::json!({"cmd": "ls"})),
        tool_result("call_1", "file.txt"),
        user("thanks"),
    ];
    let contents = GeminiProvider::convert_contents(&messages);
    assert_eq!(contents.len(), 4);

    let call = &contents[1];
    assert_eq!(call.role, "model");
    let fc = call.parts[0]
        .function_call
        .as_ref()
        .expect("functionCall part");
    assert_eq!(fc.name.as_deref(), Some("bash"));
    assert_eq!(fc.args, Some(serde_json::json!({"cmd": "ls"})));

    let resp = &contents[2];
    assert_eq!(
        resp.role, "user",
        "functionResponse travels in a user content (role function is rejected)"
    );
    let fr = resp.parts[0]
        .function_response
        .as_ref()
        .expect("functionResponse part");
    assert_eq!(fr.name, "bash", "name resolved via tool_call_id lookup");
    assert_eq!(fr.response["result"], "file.txt");

    // The functionResponse turn must not be merged into the following user
    // message even though both are role user.
    assert_eq!(contents[3].role, "user");
    assert!(
        contents[3]
            .parts
            .iter()
            .all(|p| p.function_response.is_none()),
        "follow-up user message stays its own turn"
    );
}

#[test]
fn test_tool_result_falls_back_when_name_unknown() {
    let messages = vec![tool_result("orphan", "out")];
    let contents = GeminiProvider::convert_contents(&messages);
    assert_eq!(contents[0].role, "user");
    let fr = contents[0].parts[0].function_response.as_ref().unwrap();
    assert_eq!(fr.name, "tool");
}

#[test]
fn test_thinking_replayed_as_thought_part() {
    let mut m = Message::assistant("answer");
    m.content.push(ContentBlock::Thinking {
        thinking: "let me think".to_string(),
        signature: None,
    });
    let contents = GeminiProvider::convert_contents(&[Arc::new(m)]);
    assert_eq!(contents[0].role, "model");
    let thought = contents[0]
        .parts
        .iter()
        .find(|p| p.thought == Some(true))
        .expect("thought part");
    assert_eq!(thought.text.as_deref(), Some("let me think"));
}

#[test]
fn test_data_url_parsed_to_inline_data() {
    let mut m = Message::user("look");
    m.content.push(ContentBlock::ImageUrl {
        image_url: crate::types::ImageUrl::from("data:image/png;base64,QUJD".to_string()),
    });
    let contents = GeminiProvider::convert_contents(&[Arc::new(m)]);
    let inline = contents[0]
        .parts
        .iter()
        .find_map(|p| p.inline_data.as_ref())
        .expect("inlineData part");
    assert_eq!(inline.mime_type, "image/png");
    assert_eq!(inline.data, "QUJD");
}

#[test]
fn test_remote_image_dropped_with_marker() {
    let mut m = Message::user("look");
    m.content.push(ContentBlock::ImageUrl {
        image_url: crate::types::ImageUrl::from("https://example.com/x.jpg".to_string()),
    });
    let contents = GeminiProvider::convert_contents(&[Arc::new(m)]);
    assert!(
        contents[0].parts.iter().any(|p| p
            .text
            .as_deref()
            .is_some_and(|t| t.contains("[image omitted:"))),
        "drop must be visible as text"
    );
}

#[test]
fn test_normalize_parameters_adds_object_type() {
    let params = serde_json::json!({"properties": {"x": {"type": "string"}}, "$schema": "http://json-schema.org/draft-07/schema#"});
    let normalized = normalize_parameters(&params);
    assert_eq!(normalized["type"], "OBJECT");
    assert!(normalized.get("$schema").is_none());
    assert_eq!(normalized["properties"]["x"]["type"], "string");
}

#[test]
fn test_normalize_parameters_strips_json_schema_only_keys_recursively() {
    let params = serde_json::json!({
        "properties": {
            "cmd": {"type": "string"},
            "opts": {
                "type": "object",
                "additionalProperties": {"type": "string"},
                "properties": {"x": {"type": "integer", "$schema": "http://json-schema.org/draft-07/schema#"}},
            },
        },
        "additionalProperties": false,
        "$schema": "http://json-schema.org/draft-07/schema#",
    });
    let normalized = normalize_parameters(&params);
    // Gateway: 'Unknown name "additionalProperties"' — stripped at every level.
    assert!(normalized.get("additionalProperties").is_none());
    assert!(normalized.get("$schema").is_none());
    assert!(normalized["properties"]["opts"]
        .get("additionalProperties")
        .is_none());
    assert!(normalized["properties"]["opts"]["properties"]["x"]
        .get("$schema")
        .is_none());
    assert_eq!(normalized["type"], "OBJECT");
    assert_eq!(normalized["properties"]["opts"]["type"], "object");
}

#[test]
fn test_normalize_parameters_collapses_union_type_with_null() {
    // Gateway rejects `type: ["integer", "null"]` (not a valid Schema type);
    // it becomes a single type plus `nullable: true`, recursively.
    let params = serde_json::json!({
        "type": "object",
        "properties": {
            "limit": {"type": ["integer", "null"]},
            "nested": {"type": ["string", "null", "string"]},
        },
    });
    let normalized = normalize_parameters(&params);
    assert_eq!(normalized["properties"]["limit"]["type"], "integer");
    assert_eq!(normalized["properties"]["limit"]["nullable"], true);
    assert_eq!(normalized["properties"]["nested"]["type"], "string");
    assert_eq!(normalized["properties"]["nested"]["nullable"], true);
    // Scalar types pass through untouched (no `nullable` added).
    assert!(normalized["properties"]["limit"].get("anyOf").is_none());
}

#[test]
fn test_normalize_parameters_union_type_without_null_becomes_anyof() {
    let params = serde_json::json!({
        "properties": {"x": {"type": ["string", "integer"]}},
    });
    let normalized = normalize_parameters(&params);
    assert!(normalized["properties"]["x"].get("type").is_none());
    assert_eq!(
        normalized["properties"]["x"]["anyOf"],
        serde_json::json!([{"type": "string"}, {"type": "integer"}])
    );
    assert!(normalized["properties"]["x"].get("nullable").is_none());
}

#[test]
fn test_normalize_parameters_null_only_type_dropped() {
    let params = serde_json::json!({
        "properties": {"x": {"type": ["null"]}},
    });
    let normalized = normalize_parameters(&params);
    assert!(normalized["properties"]["x"].get("type").is_none());
    assert_eq!(normalized["properties"]["x"]["nullable"], true);
}

#[test]
fn test_replayed_function_call_carries_thought_signature() {
    let mut m = Message::assistant("");
    m.tool_calls = Some(vec![ToolCall {
        id: "call_1".into(),
        name: "write".into(),
        arguments: serde_json::json!({"path": "a.txt"}),
        signature: Some("sig-abc".into()),
    }]);
    let contents = GeminiProvider::convert_contents(&[Arc::new(m)]);
    let part = &contents[0].parts[0];
    assert_eq!(
        part.thought_signature.as_deref(),
        Some("sig-abc"),
        "thoughtSignature must ride the same part as the replayed functionCall"
    );
}

#[test]
fn test_replayed_thought_carries_thought_signature() {
    let mut m = Message::assistant("answer");
    m.content.push(ContentBlock::Thinking {
        thinking: "hmm".to_string(),
        signature: Some("sig-thought".to_string()),
    });
    let contents = GeminiProvider::convert_contents(&[Arc::new(m)]);
    let thought = contents[0]
        .parts
        .iter()
        .find(|p| p.thought == Some(true))
        .expect("thought part");
    assert_eq!(thought.thought_signature.as_deref(), Some("sig-thought"));
}

#[test]
fn test_assembler_captures_thought_signatures() {
    let mut assembler = GeminiChunkAssembler::new();
    assembler
        .process(&chunk(serde_json::json!(
            [{"text": "thinking", "thought": true, "thoughtSignature": "sig-t"}]
        )))
        .unwrap();
    assembler
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            })
            .to_string(),
        )
        .unwrap();
    // (signature capture on thought chunks is asserted via the collector in
    // agent tests; here we assert the functionCall path end to end)
    let mut assembler = GeminiChunkAssembler::new();
    assembler
        .process(&chunk(serde_json::json!(
            [{"functionCall": {"name": "write", "args": {"path": "a"}}, "thoughtSignature": "sig-fc"}]
        )))
        .unwrap();
    assembler
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            })
            .to_string(),
        )
        .unwrap();
    let items = assembler.finish_stream("EOF").unwrap();
    let call = items
        .iter()
        .find_map(|i| match i {
            ModelStreamItem::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("complete tool call");
    assert_eq!(
        call.signature.as_deref(),
        Some("sig-fc"),
        "functionCall thoughtSignature must survive into the persisted call"
    );
}

#[test]
fn test_assembler_parallel_calls_keep_own_signatures() {
    let mut assembler = GeminiChunkAssembler::new();
    assembler
        .process(&chunk(serde_json::json!(
            [{"functionCall": {"name": "read", "args": {"path": "a"}}, "thoughtSignature": "sig-1"},
             {"functionCall": {"name": "write", "args": {"path": "b"}}, "thoughtSignature": "sig-2"}]
        )))
        .unwrap();
    assembler
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            })
            .to_string(),
        )
        .unwrap();
    let items = assembler.finish_stream("EOF").unwrap();
    let sigs: Vec<Option<&str>> = items
        .iter()
        .filter_map(|i| match i {
            ModelStreamItem::ToolCall(c) => Some(c.signature.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        sigs,
        vec![Some("sig-1"), Some("sig-2")],
        "each parallel call keeps its own part-level signature"
    );
}

#[test]
fn test_tool_call_ids_unique_across_rounds() {
    // Regression: every round's assembler used to emit `gemini-fn-0`, so the
    // id->name lookup rewrote all historical functionResponse names to the
    // latest tool's name (wrong semantics + implicit KV-cache miss).
    let mut first = GeminiChunkAssembler::new();
    first
        .process(&chunk(
            serde_json::json!([{"functionCall": {"name": "bash", "args": {"cmd": "ls"}}}]),
        ))
        .unwrap();
    first
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            })
            .to_string(),
        )
        .unwrap();
    let first_id = match first
        .finish_stream("EOF")
        .unwrap()
        .iter()
        .find_map(|i| match i {
            ModelStreamItem::ToolCall(c) => Some(c.id.clone()),
            _ => None,
        }) {
        Some(id) => id,
        None => panic!("first round tool call"),
    };

    let mut second = GeminiChunkAssembler::new();
    second
        .process(&chunk(
            serde_json::json!([{"functionCall": {"name": "read", "args": {"path": "a"}}}]),
        ))
        .unwrap();
    second
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            })
            .to_string(),
        )
        .unwrap();
    let second_id = match second
        .finish_stream("EOF")
        .unwrap()
        .iter()
        .find_map(|i| match i {
            ModelStreamItem::ToolCall(c) => Some(c.id.clone()),
            _ => None,
        }) {
        Some(id) => id,
        None => panic!("second round tool call"),
    };
    assert_ne!(first_id, second_id, "ids must not collide across rounds");

    // The full history keeps each functionResponse bound to its own tool name.
    let messages = vec![
        user("run ls"),
        assistant_with_tool_call(&first_id, "bash", serde_json::json!({"cmd": "ls"})),
        tool_result(&first_id, "file.txt"),
        user("now read"),
        assistant_with_tool_call(&second_id, "read", serde_json::json!({"path": "a"})),
        tool_result(&second_id, "content"),
    ];
    let contents = GeminiProvider::convert_contents(&messages);
    let names: Vec<&str> = contents
        .iter()
        .filter_map(|c| c.parts[0].function_response.as_ref())
        .map(|fr| fr.name.as_str())
        .collect();
    assert_eq!(names, vec!["bash", "read"]);
}

#[test]
fn test_convert_tools_skipped_when_empty() {
    assert!(GeminiProvider::convert_tools(&[]).is_none());
}

#[test]
fn test_assembler_usage_frame_without_prompt_tokens_keeps_function_call() {
    // Proxy-injected intermediate frames (e.g. Gemini Neon) carry only
    // `trafficType` in usageMetadata; a hard `promptTokenCount` requirement
    // used to drop the whole frame, losing its functionCall parts.
    let mut assembler = GeminiChunkAssembler::new();
    let items = assembler
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": "bash", "args": {"cmd": "ls"}}}]}}],
                "usageMetadata": {"trafficType": "ON_DEMAND"},
            })
            .to_string(),
        )
        .unwrap();
    assert!(
        !items
            .iter()
            .any(|i| matches!(i, ModelStreamItem::TokenUsage(_))),
        "usage without promptTokenCount yields no usage item"
    );
    assembler
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5},
            })
            .to_string(),
        )
        .unwrap();
    let items = assembler.finish_stream("EOF").unwrap();
    let call = items
        .iter()
        .find_map(|i| match i {
            ModelStreamItem::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("functionCall from the trafficType-only frame survives");
    assert_eq!(call.name, "bash");
}

#[test]
fn test_map_finish_reasons() {
    assert_eq!(map_finish_reason("STOP"), Some(FinishReason::Stop));
    assert_eq!(
        map_finish_reason("MAX_TOKENS"),
        Some(FinishReason::MaxTokens)
    );
    assert_eq!(
        map_finish_reason("SAFETY"),
        Some(FinishReason::ContentFilter)
    );
    assert_eq!(
        map_finish_reason("MALFORMED_FUNCTION_CALL"),
        Some(FinishReason::Unknown)
    );
}

fn chunk(parts: Value) -> String {
    serde_json::json!({
        "candidates": [{"content": {"role": "model", "parts": parts}}],
    })
    .to_string()
}

#[test]
fn test_assembler_text_and_thinking() {
    let mut assembler = GeminiChunkAssembler::new();

    let items = assembler
        .process(&chunk(serde_json::json!(
            [{"text": "hel", "thought": true}]
        )))
        .unwrap();
    assert!(
        matches!(&items[0], ModelStreamItem::Chunk(ContentChunk::Thinking { thinking, .. }) if thinking == "hel")
    );

    let items = assembler
        .process(&chunk(serde_json::json!([{"text": "lo"}])))
        .unwrap();
    assert!(matches!(&items[0], ModelStreamItem::Chunk(ContentChunk::Text(t)) if t == "lo"));

    assembler
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            })
            .to_string(),
        )
        .unwrap();

    let items = assembler
        .finish_stream("EOF")
        .expect("finish after finishReason");
    assert!(
        items.iter().any(|i| matches!(
            i,
            ModelStreamItem::ResponseMeta {
                finish_reason: Some(FinishReason::Stop),
                ..
            }
        )),
        "STOP maps to Stop"
    );
    assert!(items.iter().any(|i| matches!(i, ModelStreamItem::Complete)));
}

#[test]
fn test_assembler_function_call_accumulates_args() {
    let mut assembler = GeminiChunkAssembler::new();

    // Progressive partial args across chunks: re-serialization is not
    // prefix-stable, so no incremental ToolCallDelta is emitted (the final
    // ToolCall is the only authoritative payload).
    let items = assembler
        .process(&chunk(serde_json::json!(
            [{"functionCall": {"name": "bash", "args": {"cmd": "l"}}}]
        )))
        .unwrap();
    assert!(items.is_empty(), "no safe delta: {items:?}");

    let items = assembler
        .process(&chunk(serde_json::json!(
            [{"functionCall": {"name": "bash", "args": {"cmd": "ls", "cwd": "/"}}}]
        )))
        .unwrap();
    assert!(items.is_empty(), "no safe delta: {items:?}");

    let items = assembler
        .process(
            &serde_json::json!({
                "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            })
            .to_string(),
        )
        .unwrap();
    assert!(items.is_empty());

    let items = assembler.finish_stream("EOF").unwrap();
    let call = items
        .iter()
        .find_map(|i| match i {
            ModelStreamItem::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("complete tool call");
    assert_eq!(call.name, "bash");
    assert_eq!(call.arguments, serde_json::json!({"cmd": "ls", "cwd": "/"}));
    assert!(
        call.id.starts_with("gemini-fn-"),
        "generated ids stay stable for the id->name lookup: {}",
        call.id
    );
    // Gemini reports STOP for turns ending in functionCall parts; the provider
    // must normalize to ToolCalls for the agent's consistency check.
    let meta = items
        .iter()
        .find_map(|i| match i {
            ModelStreamItem::ResponseMeta { finish_reason, .. } => Some(*finish_reason),
            _ => None,
        })
        .expect("response meta");
    assert_eq!(meta, Some(FinishReason::ToolCalls));
}

#[test]
fn test_assembler_usage_and_cached_tokens() {
    let mut assembler = GeminiChunkAssembler::new();
    let items = assembler.process(
        &serde_json::json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "x"}]}, "finishReason": "STOP"}],
            "usageMetadata": {
                "promptTokenCount": 100,
                "candidatesTokenCount": 20,
                "cachedContentTokenCount": 30,
            },
        })
        .to_string(),
    ).unwrap();
    let usage = items
        .iter()
        .find_map(|i| match i {
            ModelStreamItem::TokenUsage(u) => Some(*u),
            _ => None,
        })
        .expect("usage item");
    assert_eq!(usage.prompt_tokens, 100);
    assert_eq!(usage.completion_tokens, 20);
    assert_eq!(usage.cached_tokens, Some(30));
}

#[test]
fn test_assembler_in_stream_error_and_prompt_feedback() {
    let mut assembler = GeminiChunkAssembler::new();
    let err = assembler
        .process(
            &serde_json::json!({
                "error": {"code": 429, "message": "quota exceeded", "status": "RESOURCE_EXHAUSTED"},
            })
            .to_string(),
        )
        .unwrap_err();
    assert!(
        matches!(
            &err,
            ProviderError::Api {
                retryable: true,
                ..
            }
        ),
        "mid-stream 429 must be retryable: {err}"
    );

    let mut assembler = GeminiChunkAssembler::new();
    let err = assembler
        .process(
            &serde_json::json!({
                "promptFeedback": {"blockReason": "SAFETY"},
            })
            .to_string(),
        )
        .unwrap_err();
    assert!(
        matches!(
            &err,
            ProviderError::Api {
                retryable: false,
                ..
            }
        ) && err.to_string().contains("SAFETY"),
        "prompt block must surface the block reason: {err}"
    );
}

#[test]
fn test_is_unsupported_param_google_style_wording() {
    // Google-style JSON error ("Unknown name ... Cannot find field") counts
    // as an unsupported-param signal; a genuine invalid-value error does not.
    assert!(super::is_unsupported_param(
        "Invalid JSON payload received. Unknown name \"thinkingConfig\": Cannot find field.",
        &["thinkingConfig", "thinking_config", "thinking"]
    ));
    assert!(!super::is_unsupported_param(
        "Invalid value for reasoning_effort: \"extreme\"",
        &["reasoning_effort"]
    ));
}

#[test]
fn test_assembler_eof_before_finish_reason_errors() {
    let mut assembler = GeminiChunkAssembler::new();
    assembler.process(&chunk(serde_json::json!([{"text": "hi"}])));
    let err = assembler.finish_stream("EOF").unwrap_err();
    assert!(
        matches!(err, ProviderError::Sse(_)),
        "unexpected EOF is an SSE protocol error: {err}"
    );
}

#[tokio::test]
async fn test_stream_end_to_end_with_mock_server() {
    let server = test_support::spawn_mock_server(|_n, _body| {
        let body = "event: message\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":1}}\n\n";
        sse_response(body)
    })
    .await;

    let provider = GeminiProvider::new().unwrap();
    let mut config = ModelConfig {
        name: "g".into(),
        provider: crate::config::ModelProvider::Gemini,
        model_id: "gemini-2.5-flash".into(),
        endpoint: server.endpoint.clone(),
        api_key: "test-key".into(),
        max_tokens: Some(1024),
        ..Default::default()
    };
    config.context_window = 100_000;

    let items = drain_stream(
        provider
            .stream(&[user("hello")], &[], &config)
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(streamed_text(&items), "hi");

    let captured = server.captured();
    assert_eq!(captured.len(), 1);
    let req = &captured[0];
    assert_eq!(
        req.header_values("x-goog-api-key"),
        vec!["test-key"],
        "auth goes in the x-goog-api-key header"
    );
}

#[tokio::test]
async fn test_stream_sends_tools_and_thinking_config() {
    let server = test_support::spawn_mock_server(|_n, body| {
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            "bash",
            "tools declared natively"
        );
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["parameters"]["type"], "OBJECT");
        assert!(
            body["generationConfig"]["thinkingConfig"].get("thinkingBudget").is_none(),
            "thinkingLevel and thinkingBudget are mutually exclusive on the wire"
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH",
            "effort maps to Gemini's uppercase thinkingLevel"
        );
        assert!(body["generationConfig"]["thinkingConfig"]["includeThoughts"].as_bool().unwrap());
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be nice");
        let body = "event: message\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        sse_response(body)
    })
    .await;

    let provider = GeminiProvider::new().unwrap();
    let mut config = ModelConfig {
        name: "g".into(),
        provider: crate::config::ModelProvider::Gemini,
        model_id: "gemini-2.5-pro".into(),
        endpoint: server.endpoint.clone(),
        api_key: "k".into(),
        max_tokens: Some(4096),
        ..Default::default()
    };
    config.thinking.enabled = true;
    config.thinking.budget_tokens = 512;
    config.thinking.effort = Some("high".to_string());
    config.context_window = 100_000;

    let tools = vec![Arc::new(ToolDefinition {
        name: "bash".into(),
        description: "run shell".into(),
        parameters: serde_json::json!({"properties": {"cmd": {"type": "string"}}}),
        estimated_tokens: 0,
    })];

    let items = drain_stream(
        provider
            .stream(&[system("be nice"), user("hi")], &tools, &config)
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(streamed_text(&items), "ok");
}

#[tokio::test]
async fn test_thinking_config_400_retries_without() {
    let server = test_support::spawn_mock_server(|n, body| {
        if n == 0 {
            assert_eq!(
                body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                2048,
                "no effort configured: thinkingBudget is the fallback"
            );
            assert!(
                body["generationConfig"]["thinkingConfig"]
                    .get("thinkingLevel")
                    .is_none()
            );
            test_support::error_400(
                "Invalid JSON payload received. Unknown name \"thinkingConfig\": Cannot find field.",
            )
        } else {
            let body = "event: message\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
            sse_response(body)
        }
    })
    .await;

    let provider = GeminiProvider::new().unwrap();
    let mut config = ModelConfig {
        name: "g".into(),
        provider: crate::config::ModelProvider::Gemini,
        model_id: "gemini-old".into(),
        endpoint: server.endpoint.clone(),
        api_key: "k".into(),
        max_tokens: Some(1024),
        ..Default::default()
    };
    config.thinking.enabled = true;
    config.context_window = 100_000;

    let items = drain_stream(provider.stream(&[user("hi")], &[], &config).await.unwrap())
        .await
        .unwrap();
    assert_eq!(streamed_text(&items), "ok");
    assert_eq!(
        server.call_count(),
        2,
        "thinkingConfig 400 retries without it"
    );
    let retry = &server.captured()[1];
    assert!(
        retry.body["generationConfig"]
            .get("thinkingConfig")
            .is_none(),
        "retry must drop thinkingConfig"
    );
}
