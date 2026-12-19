use std::sync::Arc;

use rmcp::model::{
    CallToolResult, ContentBlock, Resource, ResourceContents, ServerResult, Tool as RmcpTool,
};
use serde_json::json;

use super::{mcp_tool_name, normalize_mcp_schema, McpTool};
use crate::permission::Level;
use crate::tools::{Tool, ToolExposure};
use crate::types::ToolOutputBlock;

use super::super::config::{read_config_file, McpServerConfig};
use super::super::test_support::{test_exec_ctx, write_mcp_servers};
use super::super::McpManager;

#[test]
fn redact_tool_output_empty_secrets_still_cleans_bearer_and_urls() {
    let mut err_out = crate::types::ToolOutput {
        contents: vec![ToolOutputBlock::Text {
            text: "auth failed with Bearer tok_abc123 at https://example.test/api?token=xyz#frag"
                .to_string(),
        }],
        is_error: true,
        metadata: None,
    };
    super::redact_tool_output(&mut err_out, &[]);
    let ToolOutputBlock::Text { text } = &err_out.contents[0] else {
        panic!("expected text block");
    };
    assert!(text.contains("Bearer ***"), "{text}");
    assert!(text.contains("https://example.test/api"), "{text}");
    assert!(!text.contains("tok_abc123"), "{text}");
    assert!(!text.contains("token=xyz"), "{text}");
    assert!(!text.contains("frag"), "{text}");

    let mut ok_out = crate::types::ToolOutput {
        contents: vec![ToolOutputBlock::Text {
            text: "Bearer keep_me https://example.test/api?keep=1".to_string(),
        }],
        is_error: false,
        metadata: None,
    };
    super::redact_tool_output(&mut ok_out, &["keep_me".to_string()]);
    let ToolOutputBlock::Text { text } = &ok_out.contents[0] else {
        panic!("expected text block");
    };
    assert_eq!(text, "Bearer keep_me https://example.test/api?keep=1");
}

fn assert_valid_name(name: &str) {
    assert!(name.starts_with("mcp__"), "{name}");
    assert!(name.len() <= 64, "{name} len={}", name.len());
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid chars in {name}"
    );
}

fn test_mcp_tool(
    mgr: &Arc<McpManager>,
    cfg: &McpServerConfig,
    raw_name: &str,
    desc: Option<&str>,
    schema: &serde_json::Value,
    ns_desc: &str,
) -> Arc<McpTool> {
    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), json!(raw_name));
    obj.insert("inputSchema".to_string(), schema.clone());
    if let Some(d) = desc {
        obj.insert("description".to_string(), json!(d));
    }
    let raw: RmcpTool =
        serde_json::from_value(serde_json::Value::Object(obj)).expect("valid RmcpTool json");
    McpTool::from_rmcp(Arc::downgrade(mgr), cfg, &raw, ns_desc)
}

#[test]
fn tool_name_clean_path_and_boundaries() {
    assert_eq!(
        mcp_tool_name("github", "create_issue"),
        "mcp__github__create_issue"
    );
    // 干净 server 段上限 32 字节：mcp__(5) + 32 + __(2) + 25 = 64。
    let exact_64 = mcp_tool_name(&"s".repeat(32), &"t".repeat(25));
    assert_eq!(exact_64.len(), 64);
    assert_eq!(
        exact_64,
        format!("mcp__{}__{}", "s".repeat(32), "t".repeat(25))
    );

    let over_64 = mcp_tool_name(&"s".repeat(32), &"t".repeat(26));
    assert_eq!(over_64.len(), 64);
    assert!(over_64 != format!("mcp__{}__{}", "s".repeat(32), "t".repeat(26)));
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
fn tool_name_always_prefixed_by_namespace() {
    let long_srv = format!("a__{}", "b".repeat(40));
    let long_clean_srv = "s".repeat(32);
    let too_long_clean_srv = "s".repeat(33);
    for (s, t) in [
        ("github", "echo"),
        ("my.server", "do.thing"),
        ("a__b", "foo"),
        ("a", "b__foo"),
        ("", "t"),
        ("", ""),
        ("  ", "t"),
        ("s", ""),
        (long_srv.as_str(), "tool"),
        (long_srv.as_str(), &"t".repeat(300)),
        (long_clean_srv.as_str(), &"t".repeat(25)),
        (long_clean_srv.as_str(), &"t".repeat(26)),
        (too_long_clean_srv.as_str(), "echo"),
    ] {
        let ns = super::super::config::namespace_name(s);
        let full = mcp_tool_name(s, t);
        assert!(
            full.starts_with(&format!("{ns}__")),
            "server={s:?} tool={t:?}: {full} missing prefix {ns}__"
        );
        assert!(full.len() <= 64, "{full} len={}", full.len());
        assert_valid_name(&full);
    }
    // 脏前缀碰撞防护：my.server 的命名空间与 my_server 的命名空间不同，工具前缀也不同。
    let ns_dot = super::super::config::namespace_name("my.server");
    let ns_us = super::super::config::namespace_name("my_server");
    assert_ne!(ns_dot, ns_us);
    assert!(mcp_tool_name("my.server", "search").starts_with(&format!("{ns_dot}__")));
    assert!(mcp_tool_name("my_server", "search").starts_with(&format!("{ns_us}__")));
}

#[test]
fn normalize_mcp_schema_forces_object_root_and_object_properties() {
    let keep_props = normalize_mcp_schema(&json!({
        "type": "object",
        "properties": { "a": { "type": "string" } },
        "required": ["a"]
    }));
    assert_eq!(keep_props["type"], "object");
    assert_eq!(keep_props["properties"]["a"]["type"], "string");
    assert_eq!(keep_props["required"], json!(["a"]));

    let no_type = normalize_mcp_schema(&json!({ "properties": { "a": { "type": "string" } } }));
    assert_eq!(no_type["type"], "object");
    assert_eq!(no_type["properties"]["a"]["type"], "string");

    for raw in [
        json!({ "type": "string", "properties": [] }),
        json!({ "properties": "not-a-map" }),
        json!({ "properties": null }),
    ] {
        let norm = normalize_mcp_schema(&raw);
        assert_eq!(norm["type"], "object");
        assert_eq!(norm["properties"], json!({}));
    }

    for raw in [json!("str"), json!(null), json!([1, 2]), json!(42)] {
        assert_eq!(
            normalize_mcp_schema(&raw),
            json!({ "type": "object", "properties": {} })
        );
    }
}

#[test]
fn schema_normalization_and_declarable_check() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_mcp_servers(
        &dir.path().join("mcp.toml"),
        json!({ "srv": { "command": "python3" } }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let cfg = &snap.servers["srv"];
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());

    let t = test_mcp_tool(
        &mgr,
        cfg,
        "raw",
        None,
        &json!({"type": "string", "properties": {"ok": {"type": "string"}}}),
        "ns",
    );
    assert_eq!(t.schema()["type"], "object");
    assert!(t.schema()["properties"].is_object());
    assert!(t.is_declarable_schema());

    let t2 = test_mcp_tool(&mgr, cfg, "raw", Some("  "), &json!({}), "ns");
    assert_eq!(t2.desc(), "MCP tool raw from server srv");
    assert!(t2.is_declarable_schema());

    for bad_prop in [
        json!({"$vectorSearch": {"type": "string"}}),
        json!({"bad name": {"type": "string"}}),
        json!({("x".repeat(65)): {"type": "string"}}),
    ] {
        let schema = json!({"type": "object", "properties": bad_prop});
        let t3 = test_mcp_tool(&mgr, cfg, "bad", None, &schema, "ns");
        assert!(!t3.is_declarable_schema());
    }

    // enum 字面量里的特殊字符串不影响可声明性。
    let enum_schema = json!({
        "type": "object",
        "properties": { "choice": { "enum": ["$bad key", "other"] } }
    });
    let t4 = test_mcp_tool(&mgr, cfg, "enum_tool", None, &enum_schema, "ns");
    assert!(t4.is_declarable_schema());
}

#[test]
fn tool_metadata_matches_config_and_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_mcp_servers(
        &dir.path().join("mcp.toml"),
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
    let tool = test_mcp_tool(
        &mgr,
        cfg,
        "do.thing",
        Some("Does things"),
        &json!({"properties": {"a": {"type": "number"}}}),
        "Server summary",
    );

    assert_eq!(tool.name(), mcp_tool_name("my.server", "do.thing"));
    assert_eq!(tool.desc(), "Does things");
    assert_eq!(tool.level(), Some(Level::Dangerous));
    // 不在 catalog 中的工具（未连接或已被撤回）exposure 为 Hidden。
    assert_eq!(tool.exposure(), ToolExposure::Hidden);
    assert!(!tool.self_manages_truncation());
    let ns = tool.namespace().unwrap();
    assert_eq!(ns.name, super::super::config::namespace_name("my.server"));
    assert!(ns.name.starts_with("mcp__my_server_"));
    assert!(tool.name().starts_with(&format!("{}__", ns.name)));
    assert_eq!(ns.description.as_deref(), Some("Server summary"));
    assert_eq!(tool.schema()["type"], "object");
}

#[tokio::test]
async fn exec_fails_cleanly_when_manager_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_mcp_servers(
        &dir.path().join("mcp.toml"),
        json!({ "srv": { "command": "python3" } }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let cfg = &snap.servers["srv"];

    let tool = {
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        test_mcp_tool(&mgr, cfg, "echo", None, &json!({}), "ns")
    };
    assert_eq!(tool.exposure(), ToolExposure::Hidden);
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

#[tokio::test]
async fn result_mapping_covers_all_content_and_fallbacks() {
    let mut res = CallToolResult::default();
    res.content = vec![ContentBlock::text("hello")];
    res.structured_content = Some(json!({"ignored_when_text_exists": true}));
    res.is_error = Some(false);
    let out = super::map_call_tool_result(ServerResult::CallToolResult(res)).await;
    assert!(!out.is_error);
    assert_eq!(out.contents.len(), 1);
    assert_eq!(out.contents[0].as_text(), Some("hello"));

    let mut structured_only = CallToolResult::default();
    structured_only.content = Vec::new();
    structured_only.structured_content = Some(json!({"ok": true, "n": 1}));
    let out = super::map_call_tool_result(ServerResult::CallToolResult(structured_only)).await;
    assert_eq!(out.contents.len(), 1);
    assert_eq!(out.contents[0].as_text(), Some(r#"{"n":1,"ok":true}"#));

    let mut empty = CallToolResult::default();
    empty.content = Vec::new();
    let out = super::map_call_tool_result(ServerResult::CallToolResult(empty)).await;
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
    let out = super::map_call_tool_result(ServerResult::CallToolResult(mixed)).await;
    assert!(out.is_error);
    assert_eq!(out.metadata, None);
    let texts: Vec<&str> = out.contents.iter().filter_map(|b| b.as_text()).collect();
    assert_eq!(
        texts,
        vec![
            "[Image unavailable: image/png, invalid or corrupted image data]",
            "[audio omitted: audio/wav, 3 bytes]",
            "[resource: file:///a.txt]\nabc",
            "[binary resource: file:///b.bin (application/octet-stream), 3 bytes]",
            "[Image unavailable: image/png, invalid or corrupted image data]",
            "[resource link: link1 (https://example.com/r) — desc]",
        ]
    );
    let image_count = out.contents.iter().filter(|b| b.is_image()).count();
    assert_eq!(image_count, 0);

    let unsupported = super::map_call_tool_result(ServerResult::empty(())).await;
    assert!(unsupported.is_error);
    assert!(
        super::super::test_support::output_text(&unsupported).contains("unsupported result type")
    );

    // 纯无效图片占位 + structured_content：占位不算真实文本，仍追加 JSON 兜底。
    let mut img_struct = CallToolResult::default();
    img_struct.content = vec![ContentBlock::image("QUJD", "image/png")];
    img_struct.structured_content = Some(json!({"w": 2}));
    let out = super::map_call_tool_result(ServerResult::CallToolResult(img_struct)).await;
    assert_eq!(out.contents.len(), 2);
    assert_eq!(
        out.contents[0].as_text(),
        Some("[Image unavailable: image/png, unsupported image format]")
    );
    assert_eq!(out.contents[1].as_text(), Some(r#"{"w":2}"#));
}

fn tiny_png_bytes(seed: u8) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(2, 2, image::Rgb([seed, 128, 255]));
    let dyn_img = image::DynamicImage::ImageRgb8(img);
    let mut cursor = std::io::Cursor::new(Vec::new());
    dyn_img
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode tiny png");
    cursor.into_inner()
}

fn tiny_png_b64(seed: u8) -> String {
    base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        tiny_png_bytes(seed),
    )
}

fn assert_valid_png_data_url(url: &str) {
    let b64 = url
        .split_once("base64,")
        .map(|(_, b)| b)
        .expect("data url has base64 marker");
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64)
        .expect("data url base64 decodes");
    assert!(
        image::load_from_memory(&bytes).is_ok(),
        "data url pixels decode"
    );
}

fn image_urls_of(out: &crate::types::ToolOutput) -> Vec<&str> {
    out.contents
        .iter()
        .filter_map(|b| match b {
            ToolOutputBlock::Image { url, .. } => Some(url.as_str()),
            ToolOutputBlock::Text { .. } => None,
        })
        .collect()
}

#[test]
fn tool_name_double_underscore_and_clean_stability() {
    let a = mcp_tool_name("a__b", "foo");
    let b = mcp_tool_name("a", "b__foo");
    assert_ne!(a, b);
    assert_valid_name(&a);
    assert_valid_name(&b);
    assert_eq!(
        mcp_tool_name("teapot", "teapot_echo"),
        "mcp__teapot__teapot_echo"
    );
    assert_eq!(
        mcp_tool_name("teapot", "teapot_echo").len(),
        "mcp__teapot__teapot_echo".len()
    );
}

#[tokio::test]
async fn image_validation_rejects_bad_inputs_and_caps_count() {
    let mut res = CallToolResult::default();

    // 1. invalid base64
    res.content
        .push(ContentBlock::image("!!!not-base64!!!", "image/png"));
    // 2. valid base64 non-image bytes
    let non_img = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"plain text payload not an image",
    );
    res.content.push(ContentBlock::image(&non_img, "image/png"));
    // 3. declared image/svg+xml with PNG bytes AND with SVG text; declared image/bmp
    let png_b64 = tiny_png_b64(7);
    res.content
        .push(ContentBlock::image(&png_b64, "image/svg+xml"));
    let svg_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
    );
    res.content
        .push(ContentBlock::image(&svg_b64, "image/svg+xml"));
    let bmp_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"BM0000000000000000",
    );
    res.content.push(ContentBlock::image(&bmp_b64, "image/bmp"));
    // 4. truncated PNG with full valid IHDR chunk (first 33 bytes), and corrupted body
    let png_bytes = tiny_png_bytes(9);
    assert!(png_bytes.len() > 40);
    let trunc_b64 =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png_bytes[..33]);
    res.content
        .push(ContentBlock::image(&trunc_b64, "image/png"));
    let mut corrupt = png_bytes.clone();
    let n = corrupt.len();
    for b in &mut corrupt[33..n - 12] {
        *b = 0xAA;
    }
    let corrupt_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &corrupt);
    res.content
        .push(ContentBlock::image(&corrupt_b64, "image/png"));

    // 以上 7 个图片均应失败，Image 块数为 0。
    let out = super::map_call_tool_result(ServerResult::CallToolResult(res)).await;
    assert_eq!(image_urls_of(&out).len(), 0, "{:?}", out.contents);
    let texts: Vec<&str> = out.contents.iter().filter_map(|b| b.as_text()).collect();
    assert_eq!(texts.len(), 7);
    assert_eq!(texts[0], "[Image unavailable: image/png, invalid base64]");
    assert_eq!(
        texts[1],
        "[Image unavailable: image/png, unsupported image format]"
    );
    assert_eq!(
        texts[2],
        "[Image unavailable: image/svg+xml, unsupported image format]"
    );
    assert_eq!(
        texts[3],
        "[Image unavailable: image/svg+xml, unsupported image format]"
    );
    assert_eq!(
        texts[4],
        "[Image unavailable: image/bmp, unsupported image format]"
    );
    assert_eq!(
        texts[5],
        "[Image unavailable: image/png, invalid or corrupted image data]"
    );
    assert_eq!(
        texts[6],
        "[Image unavailable: image/png, invalid or corrupted image data]"
    );

    // 5. 超过 MAX_IMAGE_SIZE 的字节直接报 too large（无需可解码像素）。
    let oversize_len = crate::utils::image::MAX_IMAGE_SIZE as usize + 1;
    let mut oversize = vec![0u8; oversize_len];
    oversize[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let oversize_b64 =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &oversize);
    let mut big_res = CallToolResult::default();
    big_res.content = vec![ContentBlock::image(&oversize_b64, "image/png")];
    let big_out = super::map_call_tool_result(ServerResult::CallToolResult(big_res)).await;
    assert_eq!(image_urls_of(&big_out).len(), 0);
    assert_eq!(
        big_out.contents[0].as_text(),
        Some("[Image unavailable: image/png, image too large]")
    );

    // 6. 11 张合法 PNG + BlobResourceContents 图片同样经过校验与上限。
    let mut many = CallToolResult::default();
    for i in 0..11u8 {
        if i == 10 {
            many.content.push(ContentBlock::resource(
                ResourceContents::blob(tiny_png_b64(i), "file:///blob.png")
                    .with_mime_type("image/png"),
            ));
        } else {
            many.content
                .push(ContentBlock::image(tiny_png_b64(i), "image/png"));
        }
    }
    let many_out = super::map_call_tool_result(ServerResult::CallToolResult(many)).await;
    let urls = image_urls_of(&many_out);
    assert_eq!(
        urls.len(),
        crate::utils::image_marker::MAX_IMAGES_PER_RESULT
    );
    for u in &urls {
        assert_valid_png_data_url(u);
    }
    let omitted: Vec<&str> = many_out
        .contents
        .iter()
        .filter_map(|b| b.as_text())
        .filter(|t| t.contains("per-result image limit"))
        .collect();
    assert_eq!(
        omitted,
        vec!["[Image omitted: per-result image limit of 10 reached]"]
    );
}

#[tokio::test]
async fn structured_content_not_suppressed_by_placeholders_only() {
    use base64::Engine as _;
    let bin_b64 = base64::engine::general_purpose::STANDARD.encode(b"binary-bytes");
    let mut only_placeholders = CallToolResult::default();
    only_placeholders.content = vec![
        ContentBlock::image("bad!", "image/png"),
        ContentBlock::audio(&bin_b64, "audio/wav"),
        ContentBlock::resource(
            ResourceContents::blob(&bin_b64, "file:///x.bin")
                .with_mime_type("application/octet-stream"),
        ),
    ];
    only_placeholders.structured_content = Some(json!({"structured_only": true, "k": 1}));
    let out = super::map_call_tool_result(ServerResult::CallToolResult(only_placeholders)).await;
    assert!(
        out.contents
            .iter()
            .any(|b| b.as_text() == Some(r#"{"k":1,"structured_only":true}"#)),
        "{:?}",
        out.contents
    );

    let mut with_text = CallToolResult::default();
    with_text.content = vec![ContentBlock::text("real answer")];
    with_text.structured_content = Some(json!({"structured_only": true}));
    let out = super::map_call_tool_result(ServerResult::CallToolResult(with_text)).await;
    assert_eq!(out.contents.len(), 1);
    assert_eq!(out.contents[0].as_text(), Some("real answer"));
}

#[tokio::test]
async fn mapped_images_survive_executor_from_output_without_invalid_image_urls() {
    use crate::tools::executor::{ToolExecutionResult, ToolResultParams};
    use crate::types::MessageId;

    let mut res = CallToolResult::default();
    for i in 0..13u8 {
        res.content
            .push(ContentBlock::image(tiny_png_b64(i), "image/png"));
    }
    res.content
        .push(ContentBlock::image("not-base64", "image/png"));
    res.content
        .push(ContentBlock::image("<svg/>", "image/svg+xml"));
    let mapped = super::map_call_tool_result(ServerResult::CallToolResult(res)).await;

    let finalized = ToolExecutionResult::from_output(
        ToolResultParams {
            call_id: "call_img_1".to_string(),
            tool_name: "mcp__srv__img".to_string(),
            message_id: MessageId::new(),
            max_output_len: 1_000_000,
            self_manages_truncation: true,
        },
        mapped,
        5,
        None,
    )
    .await;

    let image_blocks: Vec<_> = finalized
        .message
        .content
        .iter()
        .filter_map(|b| match b {
            crate::types::ContentBlock::ImageUrl { image_url } => Some(&image_url.url),
            _ => None,
        })
        .collect();
    assert_eq!(
        image_blocks.len(),
        crate::utils::image_marker::MAX_IMAGES_PER_RESULT
    );
    for url in image_blocks {
        assert_valid_png_data_url(url);
    }
    let all_text = finalized
        .message
        .content
        .iter()
        .filter_map(|b| b.as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("per-result image limit of 10 reached"));
}

#[tokio::test]
async fn mcp_tool_dynamic_level_and_uncatalogued_exposure() {
    use std::collections::BTreeMap;

    use super::super::config::{ConfigSnapshot, McpServerConfig};

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_mcp_servers(
        &dir.path().join("mcp.toml"),
        json!({
            "srv": { "command": "/nonexistent/yomi-mcp-test-bin", "level": "safe", "exposure": "direct" }
        }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let cfg: McpServerConfig = snap.servers["srv"].clone();
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let tool = test_mcp_tool(&mgr, &cfg, "echo", None, &json!({}), "ns");
    assert_eq!(tool.level(), Some(Level::Safe));
    assert_eq!(tool.exposure(), ToolExposure::Hidden);

    // 改为 dangerous + hidden（不可执行，且无真实子进程可起）。
    let mut changed = cfg.clone();
    changed.level = Level::Dangerous;
    changed.exposure = ToolExposure::Hidden;
    mgr.apply_loaded_config(ConfigSnapshot {
        enabled: true,
        servers: BTreeMap::from([("srv".to_string(), changed)]),
        config_error: None,
    })
    .await
    .unwrap();
    assert_eq!(tool.level(), Some(Level::Dangerous));
    assert_eq!(tool.exposure(), ToolExposure::Hidden);
    let err = mgr
        .call_tool("srv", "echo", json!({}), dir.path(), None)
        .await
        .unwrap_err();
    assert!(err.contains("hidden"), "{err}");

    // 禁用后 level 仍读配置，exposure 变 Hidden；移除后 level 回退快照、exposure Hidden。
    let mut disabled = cfg.clone();
    disabled.disabled = true;
    disabled.level = Level::Caution;
    mgr.apply_loaded_config(ConfigSnapshot {
        enabled: true,
        servers: BTreeMap::from([("srv".to_string(), disabled)]),
        config_error: None,
    })
    .await
    .unwrap();
    assert_eq!(tool.level(), Some(Level::Caution));
    assert_eq!(tool.exposure(), ToolExposure::Hidden);

    mgr.apply_loaded_config(ConfigSnapshot {
        enabled: true,
        servers: BTreeMap::new(),
        config_error: None,
    })
    .await
    .unwrap();
    assert_eq!(tool.exposure(), ToolExposure::Hidden);
    assert_eq!(tool.level(), Some(Level::Safe));
    assert!(mgr
        .call_tool("srv", "echo", json!({}), dir.path(), None)
        .await
        .is_err());
}
