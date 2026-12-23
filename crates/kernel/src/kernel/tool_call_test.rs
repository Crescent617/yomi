//! `kernel::tool_call` 的信封投影单测（纯函数层，不起 kernel）。

use super::{build_envelope, EnvelopeImage, ToolCallEnvelope, ENVELOPE_TEXT_BUDGET};
use crate::types::{MessageId, SessionId, ToolOutput, ToolOutputBlock};

const SCHEMA: &str = r#"{"type":"object","properties":{"x":{"type":"string"}}}"#;

fn schema() -> serde_json::Value {
    serde_json::from_str(SCHEMA).unwrap()
}

fn ok_text(text: &str) -> ToolOutput {
    ToolOutput::text(text)
}

fn fail_text(text: &str) -> ToolOutput {
    ToolOutput::error(text)
}

async fn envelope_of(output: &ToolOutput) -> (tempfile::TempDir, ToolCallEnvelope) {
    let dir = tempfile::tempdir().unwrap();
    let env = build_envelope(
        dir.path(),
        &SessionId::from("sess_t"),
        "tc_t",
        &MessageId::default(),
        output,
        schema(),
    )
    .await;
    (dir, env)
}

#[tokio::test]
async fn json_stdout_becomes_structured_output() {
    let (_dir, env) = envelope_of(&ok_text(r#"{"files":["a.rs","b.rs"]}"#)).await;
    assert!(env.ok);
    assert_eq!(
        env.output_json,
        Some(serde_json::json!({"files": ["a.rs", "b.rs"]}))
    );
    assert!(!env.truncated);
    assert!(env.full_output_path.is_none());
    assert!(env.error_kind.is_none());
}

#[tokio::test]
async fn plain_text_stays_text_only() {
    let (_dir, env) = envelope_of(&ok_text("hello world")).await;
    assert!(env.ok);
    assert_eq!(env.output_text, "hello world");
    assert!(env.output_json.is_none());
}

#[tokio::test]
async fn over_budget_keeps_edges_spills_and_nukes_output_json() {
    // 预算边缘：构造一个「恰为 JSON 但超预算」的输出——截断后绝不允许
    // output_json 存在（半截 JSON 是静默数据损坏）。
    let mut text = String::from("{");
    while text.len() <= ENVELOPE_TEXT_BUDGET {
        text.push_str("\"pad\":\"0123456789\",");
    }
    text.push_str("\"end\":1}");
    let (dir, env) = envelope_of(&ok_text(&text)).await;
    assert!(env.ok);
    assert!(env.truncated);
    assert!(
        env.output_json.is_none(),
        "truncated envelope must not carry output_json"
    );
    assert!(env.output_text.len() < text.len());
    // 全文落盘且内容完整
    let spill = env.full_output_path.clone().unwrap();
    assert!(spill.starts_with(dir.path().to_string_lossy().as_ref()));
    let full = std::fs::read_to_string(&spill).unwrap();
    assert_eq!(full, text);
}

#[tokio::test]
async fn failure_error_is_clean_of_kernel_wrappers() {
    // 信封的 error 必须只带原文——kernel 内部包装前缀在产生处剥掉
    //（为什么不用 substring 匹配：跨层 substring 契约会随文案改动静默失效）。
    let (_dir, env) = envelope_of(&fail_text(
        "Tool execution error: Tool error: name is required",
    ))
    .await;
    assert_eq!(env.error.as_deref(), Some("name is required"));
}

#[tokio::test]
async fn failure_carries_kind_error_and_schema() {
    let (_dir, env) = envelope_of(&fail_text("boom")).await;
    assert!(!env.ok);
    assert_eq!(env.error_kind.as_deref(), Some("error"));
    assert_eq!(env.error.as_deref(), Some("boom"));
    assert_eq!(env.input_schema, Some(schema()));
}

#[tokio::test]
async fn base64_image_data_url_spills_to_file() {
    // 1x1 PNG
    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    let url = format!("data:image/png;base64,{PIXEL}");
    let output = ToolOutput {
        contents: vec![
            ToolOutputBlock::Text {
                text: "done".to_string(),
            },
            ToolOutputBlock::Image {
                url,
                mime_type: None,
            },
        ],
        is_error: false,
        metadata: None,
    };
    let (dir, env) = envelope_of(&output).await;
    let image: EnvelopeImage = env.output_image.expect("image in envelope");
    assert_eq!(image.mime.as_deref(), Some("image/png"));
    assert!(image
        .path
        .starts_with(dir.path().to_string_lossy().as_ref()));
    let bytes = std::fs::read(&image.path).unwrap();
    assert_eq!(
        bytes.len(),
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PIXEL.as_bytes(),)
            .unwrap()
            .len()
    );
}

#[test]
fn tool_event_parent_field_is_wire_compatible() {
    // 旧 daemon/TUI 发出的事件没有 parent_tool_call_id 字段——必须能反序列化。
    let old_json = serde_json::json!({
        "start": {
            "message_id": "m1",
            "tool_id": "tc_1",
            "tool_name": "read",
            "arguments": "{}"
        }
    });
    let event: crate::event::ToolEvent = serde_json::from_value(old_json).unwrap();
    match event {
        crate::event::ToolEvent::Start {
            parent_tool_call_id,
            ..
        } => assert!(parent_tool_call_id.is_none()),
        _ => panic!("expected start"),
    }
}
