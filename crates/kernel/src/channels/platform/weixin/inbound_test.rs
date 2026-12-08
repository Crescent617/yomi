//! 入站载荷解析测试：都是纯函数，不需要服务端。
//!
//! 这里钉的是「服务端给什么形状 → 内核收到什么」，包括媒体怎么变成
//! `image_keys` 与 `[file: … (key: …)]` 占位。

use serde_json::json;

use super::*;

fn inbound(value: serde_json::Value) -> Inbound {
    from_json(value).expect("inbound parses")
}

fn items(value: serde_json::Value) -> Vec<Item> {
    serde_json::from_value(value).expect("items parse")
}

// ── item → 文本行 / 图片 key ───────────────────────────────────────

#[test]
fn text_and_voice_transcripts_become_lines() {
    let parsed = parse_items(&items(json!([
        {"type": 1, "text_item": {"text": "你好"}},
        // 语音带转写时直接用转写。
        {"type": 3, "voice_item": {"text": "说了一句话"}},
        // 不带转写的语音只留一行说明。
        {"type": 3, "voice_item": {}},
    ])));
    assert_eq!(
        parsed.lines,
        vec![
            "你好".to_string(),
            "说了一句话".to_string(),
            "[语音]（这条通道拿不到语音本体）".to_string(),
        ]
    );
    assert!(parsed.image_keys.is_empty());
}

#[test]
fn images_become_opaque_keys_not_text() {
    let parsed = parse_items(&items(json!([{
        "type": 2,
        "image_item": {"media": {"encrypt_query_param": "qp", "aes_key": "k1"}},
    }])));
    assert!(parsed.lines.is_empty(), "图片不落文本");
    assert_eq!(parsed.image_keys.len(), 1);
    let key = MediaKey::decode(&parsed.image_keys[0]).expect("key round-trips");
    assert_eq!(key.encrypt_query_param, "qp");
    assert_eq!(key.aes_key, "k1");
}

#[test]
fn image_aeskey_field_wins_over_media_aes_key() {
    // 部分客户端把密钥放在 `image_item.aeskey`（十六进制）。
    let parsed = parse_items(&items(json!([{
        "type": 2,
        "image_item": {
            "media": {"encrypt_query_param": "qp", "aes_key": "from-media"},
            "aeskey": "00112233445566778899aabbccddeeff",
        },
    }])));
    let key = MediaKey::decode(&parsed.image_keys[0]).unwrap();
    assert_eq!(key.aes_key, "00112233445566778899aabbccddeeff");
}

#[test]
fn files_become_placeholders_the_hub_can_parse() {
    let parsed = parse_items(&items(json!([{
        "type": 4,
        "file_item": {
            "file_name": "报告.pdf",
            "media": {"encrypt_query_param": "qp", "aes_key": "k1"},
        },
    }])));
    assert_eq!(parsed.lines.len(), 1);
    let line = &parsed.lines[0];
    assert!(line.starts_with("[file: 报告.pdf (key: "), "{line}");
    // 占位必须能被 hub 的下载器认出来（`[file: 名 (key: …)]` 是那个约定）。
    let refs = crate::channels::hub::context::file_refs(line);
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].name, "报告.pdf");
    assert_eq!(
        MediaKey::decode(&refs[0].key)
            .expect("key round-trips")
            .aes_key,
        "k1"
    );
}

#[test]
fn videos_become_media_placeholders() {
    let parsed = parse_items(&items(json!([{
        "type": 5,
        "video_item": {"media": {"encrypt_query_param": "qp", "aes_key": "k1"}},
    }])));
    assert!(
        parsed.lines[0].starts_with("[media: video.mp4 (key: "),
        "{}",
        parsed.lines[0]
    );
    assert_eq!(
        crate::channels::hub::context::file_refs(&parsed.lines[0]).len(),
        1
    );
}

#[test]
fn media_without_a_download_param_degrades_to_one_line() {
    let parsed = parse_items(&items(json!([
        {"type": 2, "image_item": {"media": {"aes_key": "k1"}}},
        {"type": 4, "file_item": {"file_name": "a.txt"}},
        {"type": 5, "video_item": {}},
    ])));
    // 图片直接丢掉（没有占位可给）；文件与视频留一行说明。
    assert!(parsed.image_keys.is_empty());
    assert_eq!(
        parsed.lines,
        vec![
            "[file: a.txt]（拿不到下载地址）".to_string(),
            "[视频]（拿不到下载地址）".to_string(),
        ]
    );
}

#[test]
fn unknown_and_empty_items_are_dropped() {
    // 0 是空占位（只带 id 的引用消息），11/12 是 tool_call 相关，13 起未知。
    let parsed = parse_items(&items(json!([
        {"type": 0},
        {"type": 11},
        {"type": 12},
        {"type": 13},
        {"type": 99},
        {"type": 1, "text_item": {"text": "   "}},
    ])));
    assert!(parsed.lines.is_empty());
    assert!(parsed.image_keys.is_empty());
}

// ── 整条消息 ──────────────────────────────────────────────────────

#[test]
fn inbound_message_carries_the_standard_header() {
    let msg = to_channel_message(&inbound(json!({
        "message_id": u64::MAX,
        "from_user_id": "abc@im.wechat",
        "message_type": 1,
        "create_time_ms": 1_767_000_000_000i64,
        "context_token": "ctx-1",
        "item_list": [{"type": 1, "text_item": {"text": "在吗"}}],
    })))
    .expect("message built");

    assert_eq!(msg.external_chat_id, "abc@im.wechat");
    assert_eq!(msg.external_user_id, "abc@im.wechat");
    // uint64 上界也要原样保留（JS 侧会丢精度，Rust 不会）。
    assert_eq!(
        msg.external_message_id.as_deref(),
        Some("18446744073709551615")
    );
    assert!(msg.is_mention, "私聊收到即是对 bot 说的");
    assert!(!msg.is_group);
    assert!(msg.thread_id.is_none(), "iLink 没有 thread");

    let crate::types::ContentBlock::Text { text } = &msg.content[0] else {
        panic!("expected a text block");
    };
    assert!(text.contains("[platform: weixin]"), "{text}");
    assert!(text.contains("[chat_id: abc@im.wechat]"), "{text}");
    assert!(text.ends_with("在吗"), "{text}");
}

#[test]
fn a_pure_image_message_keeps_only_the_header_as_text() {
    let msg = to_channel_message(&inbound(json!({
        "message_id": 3,
        "from_user_id": "u@im.wechat",
        "message_type": 1,
        "item_list": [{
            "type": 2,
            "image_item": {"media": {"encrypt_query_param": "qp", "aes_key": "k"}},
        }],
    })))
    .expect("message built");

    assert_eq!(msg.image_keys.len(), 1);
    let crate::types::ContentBlock::Text { text } = &msg.content[0] else {
        panic!("expected a text block");
    };
    // 只有信封头，没有正文行（图片本体由 hub 下载成 image 块）。
    assert!(!text.contains('\n'), "{text}");
    assert!(text.contains("[platform: weixin]"), "{text}");
}

#[test]
fn bot_echoes_and_empty_messages_are_dropped() {
    // message_type 2 = bot 自己发的，进来就会自激。
    assert!(to_channel_message(&inbound(json!({
        "message_id": 1,
        "from_user_id": "bot@im.bot",
        "message_type": 2,
        "item_list": [{"type": 1, "text_item": {"text": "我说的话"}}],
    })))
    .is_none());
    assert!(to_channel_message(&inbound(json!({
        "message_id": 2,
        "from_user_id": "abc@im.wechat",
        "message_type": 1,
        "item_list": [],
    })))
    .is_none());
}

#[test]
fn raw_text_only_for_a_single_text_item() {
    let single = to_channel_message(&inbound(json!({
        "message_id": 1,
        "from_user_id": "u@im.wechat",
        "message_type": 1,
        "item_list": [{"type": 1, "text_item": {"text": "/status"}}],
    })))
    .unwrap();
    assert_eq!(single.raw_text.as_deref(), Some("/status"));

    // 多条（或多类型）合成一段时不给 raw_text——命令行解析不能拿拼接文本猜。
    let multi = to_channel_message(&inbound(json!({
        "message_id": 2,
        "from_user_id": "u@im.wechat",
        "message_type": 1,
        "item_list": [
            {"type": 1, "text_item": {"text": "看这个"}},
            {"type": 2},
        ],
    })))
    .unwrap();
    assert!(multi.raw_text.is_none());
}
