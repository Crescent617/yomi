use std::sync::Arc;

use rmcp::model::{CallToolResult, ContentBlock, Resource, ResourceContents, ServerResult};
use serde_json::json;

use super::{mcp_tool_name, McpTool};
use crate::permission::Level;
use crate::tools::{Tool, ToolExposure};
use crate::types::ToolOutputBlock;

use super::super::config::read_config_file;
use super::super::test_support::{test_exec_ctx, write_mcp_servers};
use super::super::McpManager;

fn assert_valid_name(name: &str) {
    assert!(name.starts_with("mcp__"), "{name}");
    assert!(name.len() <= 64, "{name} len={}", name.len());
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid chars in {name}"
    );
}

#[test]
fn tool_name_clean_path_and_boundaries() {
    assert_eq!(
        mcp_tool_name("github", "create_issue"),
        "mcp__github__create_issue"
    );
    let exact_64 = mcp_tool_name(&"s".repeat(51), &"t".repeat(6));
    assert_eq!(exact_64.len(), 64);
    assert_eq!(
        exact_64,
        format!("mcp__{}__{}", "s".repeat(51), "t".repeat(6))
    );

    let over_64 = mcp_tool_name(&"s".repeat(52), &"t".repeat(6));
    assert_eq!(over_64.len(), 64);
    assert!(over_64 != format!("mcp__{}__{}", "s".repeat(52), "t".repeat(6)));
    assert_valid_name(&over_64);
}

#[test]
fn tool_name_sanitizes_hashes_and_avoids_collisions() {
    let a = mcp_tool_name("foo.bar", "baz");
    let b = mcp_tool_name("foo_bar", "baz");
    assert_ne!(a, b);
    assert_ne!(mcp_tool_name("a.b", "t"), mcp_tool_name("a-b", "t"));
    assert_ne!(mcp_tool_name("s", "x.y"), mcp_tool_name("s", "x_y"));
    assert_ne!(mcp_tool_name("s", "x.y"), mcp_tool_name("s", "x-y"));

    for name in [
        mcp_tool_name("foo.bar", "baz"),
        mcp_tool_name("服务.器", "工具:名"),
        mcp_tool_name(&"s".repeat(200), &"t".repeat(300)),
        mcp_tool_name("", "t"),
        mcp_tool_name("s", ""),
        mcp_tool_name("短", &"长".repeat(100)),
    ] {
        assert_valid_name(&name);
    }

    let long_a = mcp_tool_name(&"s".repeat(200), &"t".repeat(300));
    let long_b = mcp_tool_name(&"s".repeat(200), &"t".repeat(300));
    assert_eq!(long_a, long_b);
    assert_eq!(long_a.len(), 64);

    let short_s = mcp_tool_name("ab", &"t".repeat(100));
    assert_eq!(short_s.len(), 64);
    assert!(short_s.starts_with("mcp__ab__"));
}

#[test]
fn schema_normalization_and_declarable_check() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_mcp_servers(
        &dir.path().join("mcp.json"),
        json!({ "srv": { "command": "python3" } }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let cfg = &snap.servers["srv"];
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let weak = Arc::downgrade(&mgr);

    let t = McpTool::build(
        weak.clone(),
        "srv",
        "raw",
        None,
        &json!({"type": "string", "properties": {"ok": {"type": "string"}}}),
        cfg.exposure,
        cfg.level,
        "ns",
    );
    assert_eq!(t.schema()["type"], "object");
    assert!(t.schema()["properties"].is_object());
    assert!(t.is_declarable_schema());

    let t2 = McpTool::build(
        weak.clone(),
        "srv",
        "raw",
        Some("  "),
        &json!({}),
        cfg.exposure,
        cfg.level,
        "ns",
    );
    assert_eq!(t2.desc(), "MCP tool raw from server srv");
    assert!(t2.is_declarable_schema());

    for bad_prop in [
        json!({"$vectorSearch": {"type": "string"}}),
        json!({"bad name": {"type": "string"}}),
        json!({("x".repeat(65)): {"type": "string"}}),
    ] {
        let schema = json!({"type": "object", "properties": bad_prop});
        let t3 = McpTool::build(
            weak.clone(),
            "srv",
            "bad",
            None,
            &schema,
            cfg.exposure,
            cfg.level,
            "ns",
        );
        assert!(!t3.is_declarable_schema());
    }

    // enum 字面量里的特殊字符串不影响可声明性。
    let enum_schema = json!({
        "type": "object",
        "properties": { "choice": { "enum": ["$bad key", "other"] } }
    });
    let t4 = McpTool::build(
        weak,
        "srv",
        "enum_tool",
        None,
        &enum_schema,
        cfg.exposure,
        cfg.level,
        "ns",
    );
    assert!(t4.is_declarable_schema());
}

#[test]
fn tool_metadata_matches_config_and_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_mcp_servers(
        &dir.path().join("mcp.json"),
        json!({
            "my.server": {
                "command": "python3",
                "exposure": "direct",
                "level": "dangerous"
            }
        }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let cfg = &snap.servers["my.server"];
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let tool = McpTool::build(
        Arc::downgrade(&mgr),
        "my.server",
        "do.thing",
        Some("Does things"),
        &json!({"properties": {"a": {"type": "number"}}}),
        cfg.exposure,
        cfg.level,
        "Server summary",
    );

    assert_eq!(tool.name(), mcp_tool_name("my.server", "do.thing"));
    assert_eq!(tool.desc(), "Does things");
    assert_eq!(tool.level(), Some(Level::Dangerous));
    assert_eq!(tool.exposure(), ToolExposure::Direct);
    assert!(!tool.self_manages_truncation());
    let ns = tool.namespace().unwrap();
    assert_eq!(ns.name, "mcp__my_server");
    assert_eq!(ns.description.as_deref(), Some("Server summary"));
    assert_eq!(tool.schema()["type"], "object");
}

#[tokio::test]
async fn exec_fails_cleanly_when_manager_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_mcp_servers(
        &dir.path().join("mcp.json"),
        json!({ "srv": { "command": "python3" } }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let cfg = &snap.servers["srv"];

    let tool = {
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        McpTool::build(
            Arc::downgrade(&mgr),
            "srv",
            "echo",
            None,
            &json!({}),
            cfg.exposure,
            cfg.level,
            "ns",
        )
    };
    let out = tool
        .exec(json!({}), test_exec_ctx(dir.path(), None))
        .await
        .unwrap();
    assert!(out.is_error);
    assert_eq!(
        super::super::test_support::output_text(&out),
        "MCP runtime is unavailable"
    );
}

#[test]
fn result_mapping_covers_all_content_and_fallbacks() {
    let mut res = CallToolResult::default();
    res.content = vec![ContentBlock::text("hello")];
    res.structured_content = Some(json!({"ignored_when_text_exists": true}));
    res.is_error = Some(false);
    let out = super::map_call_tool_result(ServerResult::CallToolResult(res));
    assert!(!out.is_error);
    assert_eq!(out.contents.len(), 1);
    assert_eq!(out.contents[0].as_text(), Some("hello"));

    let mut structured_only = CallToolResult::default();
    structured_only.content = Vec::new();
    structured_only.structured_content = Some(json!({"ok": true, "n": 1}));
    let out = super::map_call_tool_result(ServerResult::CallToolResult(structured_only));
    assert_eq!(out.contents.len(), 1);
    assert_eq!(out.contents[0].as_text(), Some(r#"{"n":1,"ok":true}"#));

    let mut empty = CallToolResult::default();
    empty.content = Vec::new();
    let out = super::map_call_tool_result(ServerResult::CallToolResult(empty));
    assert_eq!(out.contents[0].as_text(), Some("(no output)"));

    let mut mixed = CallToolResult::default();
    mixed.content = vec![
        ContentBlock::image("iVBORw0KGgo=", "image/png"),
        ContentBlock::audio("QUJD", "audio/wav"),
        ContentBlock::embedded_text("file:///a.txt", "abc"),
        ContentBlock::resource(
            ResourceContents::blob("QUJD", "file:///b.bin")
                .with_mime_type("application/octet-stream"),
        ),
        ContentBlock::resource(
            ResourceContents::blob("iVBORw0KGgo=", "file:///b.png").with_mime_type("image/png"),
        ),
        ContentBlock::resource_link({
            let mut r = Resource::new("https://example.com/r", "link1");
            r.description = Some("desc".to_string());
            r
        }),
    ];
    mixed.is_error = Some(true);
    let out = super::map_call_tool_result(ServerResult::CallToolResult(mixed));
    assert!(out.is_error);
    assert_eq!(out.metadata, None);
    let texts: Vec<&str> = out.contents.iter().filter_map(|b| b.as_text()).collect();
    assert_eq!(
        texts,
        vec![
            "[audio omitted: audio/wav, 4 base64 bytes]",
            "[resource: file:///a.txt]\nabc",
            "[binary resource: file:///b.bin (application/octet-stream), 3 bytes]",
            "[resource link: link1 (https://example.com/r) — desc]",
        ]
    );
    let image_urls: Vec<&str> = out
        .contents
        .iter()
        .filter_map(|b| match b {
            ToolOutputBlock::Image { url, .. } => Some(url.as_str()),
            ToolOutputBlock::Text { .. } => None,
        })
        .collect();
    assert_eq!(
        image_urls,
        vec![
            "data:image/png;base64,iVBORw0KGgo=",
            "data:image/png;base64,iVBORw0KGgo=",
        ]
    );

    let unsupported = super::map_call_tool_result(ServerResult::empty(()));
    assert!(unsupported.is_error);
    assert!(
        super::super::test_support::output_text(&unsupported).contains("unsupported result type")
    );

    // 无文本块但有 structured_content（如纯图片）时追加 compact JSON。
    let mut img_struct = CallToolResult::default();
    img_struct.content = vec![ContentBlock::image("QUJD", "image/png")];
    img_struct.structured_content = Some(json!({"w": 2}));
    let out = super::map_call_tool_result(ServerResult::CallToolResult(img_struct));
    assert_eq!(out.contents.len(), 2);
    assert_eq!(out.contents[1].as_text(), Some(r#"{"w":2}"#));
}
