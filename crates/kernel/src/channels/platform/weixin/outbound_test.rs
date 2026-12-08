//! 出站侧纯函数测试：文本切条与三种媒体 item 的形状。
//!
//! item 形状照上游实现，字段名写错就是服务端静默丢弃或 `ret -2`，所以这里
//! 逐个字段钉住。

use super::*;

// ── 文本切条 ──────────────────────────────────────────────────────

#[test]
fn short_text_is_one_chunk() {
    assert_eq!(chunk_text("一句话", 100), vec!["一句话".to_string()]);
}

#[test]
fn long_text_splits_on_line_boundaries() {
    let line = "一".repeat(60);
    let text = (0..5).map(|_| line.as_str()).collect::<Vec<_>>().join("\n");
    let chunks = chunk_text(&text, 100);
    assert!(chunks.len() > 1);
    for chunk in &chunks {
        assert!(
            chunk.chars().count() <= 100,
            "超长：{}",
            chunk.chars().count()
        );
    }
    // 一条都没丢。
    let joined: String = chunks.concat();
    assert_eq!(joined.chars().filter(|c| *c == '一').count(), 300);
}

#[test]
fn an_overlong_single_line_is_hard_split() {
    let chunks = chunk_text(&"字".repeat(250), 100);
    assert_eq!(chunks.len(), 3);
    assert!(chunks.iter().all(|c| c.chars().count() <= 100));
}

// ── 媒体 item 形状 ────────────────────────────────────────────────

fn uploaded() -> Uploaded {
    Uploaded {
        aes_key_b64: "a2V5".to_string(),
        download_param: "dl".to_string(),
        cipher_size: 32,
    }
}

#[test]
fn image_items_carry_the_cipher_size() {
    let item = media_item(MediaKind::Image, &uploaded(), "图.png", 20);
    assert_eq!(item["type"], 2);
    let image = &item["image_item"];
    assert_eq!(image["media"]["encrypt_query_param"], "dl");
    assert_eq!(image["media"]["aes_key"], "a2V5");
    assert_eq!(image["media"]["encrypt_type"], 1);
    // 密文长度（服务端按它算进度），不是明文。
    assert_eq!(image["mid_size"], 32);
}

#[test]
fn video_items_use_the_video_field_name() {
    let item = media_item(MediaKind::Video, &uploaded(), "a.mp4", 20);
    assert_eq!(item["type"], 5);
    assert_eq!(item["video_item"]["video_size"], 32);
    assert_eq!(item["video_item"]["media"]["encrypt_query_param"], "dl");
}

#[test]
fn file_items_report_the_plain_size_as_a_string() {
    let item = media_item(MediaKind::File, &uploaded(), "报告.pdf", 1234);
    assert_eq!(item["type"], 4);
    let file = &item["file_item"];
    assert_eq!(file["file_name"], "报告.pdf");
    // 文件报明文长度，且服务端按字符串收。
    assert_eq!(file["len"], "1234");
    assert!(file["len"].is_string());
}
