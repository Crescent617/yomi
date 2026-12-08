//! 内核回复 → 微信出站消息。
//!
//! 两条硬约束决定了这个文件的样子：
//!
//! - **一条消息只能放一个 item**。说明文字与媒体必须分成两条发，混在
//!   一条里服务端回 `ret -2`。
//! - **一条文本不能太长**。没有公开的字数上限，按 2000 字切，切在换行处
//!   优先（手机上读长消息很难受）。
//!
//! item 形状照上游 `Tencent/openclaw-weixin`：图片 `type 2` / 视频 `type 5`
//! / 文件 `type 4`，媒体引用统一是 `media{encrypt_query_param, aes_key,
//! encrypt_type: 1}`，尺寸字段报的是**密文**长度（图片 `mid_size`、视频
//! `video_size`），文件另报明文 `len`。

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use super::api::{ApiError, WeixinApi};
use super::media::{self, MediaKind, Uploaded};

/// 单条文本的上限。微信没有公开的字数硬约束，取 2000 字：太长一条在手机上
/// 难读，超了按换行切条。
pub(crate) const MAX_TEXT_CHARS: usize = 2000;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// 发一段文本，返回服务端消息 id。
pub(crate) async fn send_text(
    api: &WeixinApi,
    user_id: &str,
    text: &str,
    context_token: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let item = json!({ "type": 1, "text_item": { "text": text } });
    send_item(api, user_id, item, context_token).await
}

/// 发一条只带一个 item 的消息。`context_token` 是回复的门票：不带或过期
/// 服务端按越权拒（`ret -2`）。
async fn send_item(
    api: &WeixinApi,
    user_id: &str,
    item: Value,
    context_token: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let body = json!({
        "msg": {
            "from_user_id": "",
            "to_user_id": user_id,
            "client_id": ulid::Ulid::new().to_string(),
            "message_type": 2,
            "message_state": 2,
            "context_token": context_token.unwrap_or_default(),
            "item_list": [item],
        }
    });
    let value = api
        .post("/ilink/bot/sendmessage", body, SEND_TIMEOUT)
        .await?;
    Ok(value.get("message_id").and_then(|v| {
        v.as_str()
            .map(str::to_string)
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    }))
}

/// 三种媒体 item 的形状。`plain_size` 只有文件用得上（服务端按明文长度
/// 显示大小，密文长度由 PKCS#7 补齐后固定多几个字节）。
fn media_item(kind: MediaKind, uploaded: &Uploaded, name: &str, plain_size: u64) -> Value {
    let media = json!({
        "encrypt_query_param": uploaded.download_param,
        "aes_key": uploaded.aes_key_b64,
        "encrypt_type": 1,
    });
    match kind {
        MediaKind::Image => json!({
            "type": 2,
            "image_item": { "media": media, "mid_size": uploaded.cipher_size },
        }),
        MediaKind::Video => json!({
            "type": 5,
            "video_item": { "media": media, "video_size": uploaded.cipher_size },
        }),
        MediaKind::File => json!({
            "type": 4,
            "file_item": {
                "media": media,
                "file_name": name,
                "len": plain_size.to_string(),
            },
        }),
    }
}

/// 发一个文件：先上传到 CDN，再发一条只带它的消息。图片/视频走各自的气泡，
/// 其余按文件发（微信客户端里点开才会打开）。
pub(crate) async fn send_file(
    api: &WeixinApi,
    user_id: &str,
    path: &Path,
    context_token: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let kind = MediaKind::from_path(path);
    let uploaded = media::upload(api, user_id, path, kind).await?;
    let name = path
        .file_name()
        .map_or_else(|| "file".to_string(), |n| n.to_string_lossy().into_owned());
    let plain_size = tokio::fs::metadata(path)
        .await
        .map(|m| m.len())
        .unwrap_or_default();
    let item = media_item(kind, &uploaded, &name, plain_size);
    send_item(api, user_id, item, context_token).await
}

/// 按换行切成不超过 `max` 字的多条，尽量不在行中间断开。单行超长才硬切。
pub(crate) fn chunk_text(text: &str, max: usize) -> Vec<String> {
    if text.chars().count() <= max {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for line in text.split_inclusive('\n') {
        if current.chars().count() + line.chars().count() > max && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        if line.chars().count() > max {
            // 单行就超了：硬切。
            let mut buf = String::new();
            for ch in line.chars() {
                if buf.chars().count() == max {
                    chunks.push(std::mem::take(&mut buf));
                }
                buf.push(ch);
            }
            current.push_str(&buf);
        } else {
            current.push_str(line);
        }
    }
    if !current.trim().is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
#[path = "outbound_test.rs"]
mod tests;
