//! iLink 入站载荷解析：一条 `WeixinMessage` → 内核 `ChannelMessage`。
//!
//! 字段名照腾讯 `openclaw-weixin` 的实现，一律 `default`：缺字段不许整条
//! 失败，未知 item 类型跳过（服务端加新类型时旧客户端不该断）。
//!
//! 媒体不在这里下载（照 `ChannelMessage::image_keys` 的既有约定）：图片把
//! CDN 引用编成不透明 key 塞进 `image_keys`，文件/视频在文本里留
//! `[file: 名 (key: …)]` 占位，hub 过完门禁再回来取。

use serde::Deserialize;

use super::media::MediaKey;
use crate::channels::ChannelMessage;
use crate::types::ContentBlock;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct Inbound {
    #[serde(default)]
    pub message_id: u64,
    #[serde(default)]
    pub from_user_id: String,
    /// 1 = 用户发的，2 = bot 发的（含本 bot 自己的回显）。
    #[serde(default)]
    pub message_type: i64,
    #[serde(default)]
    pub create_time_ms: i64,
    #[serde(default)]
    pub context_token: String,
    #[serde(default)]
    pub item_list: Vec<Item>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct Item {
    #[serde(default, rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub text_item: Option<TextItem>,
    #[serde(default)]
    pub voice_item: Option<VoiceItem>,
    #[serde(default)]
    pub image_item: Option<ImageItem>,
    #[serde(default)]
    pub file_item: Option<FileItem>,
    #[serde(default)]
    pub video_item: Option<VideoItem>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TextItem {
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct VoiceItem {
    /// 微信自带的语音转写（用户开了语音转文字时才有）。
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct CdnMedia {
    #[serde(default)]
    pub encrypt_query_param: String,
    /// `aes_key` 编码两种都见过，原样留着交给 `media::parse_aes_key` 判。
    #[serde(default)]
    pub aes_key: String,
    #[serde(default)]
    pub full_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ImageItem {
    #[serde(default)]
    pub media: Option<CdnMedia>,
    /// 部分客户端把密钥放在 `image_item.aeskey`（十六进制），优先于 media。
    #[serde(default)]
    pub aeskey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct FileItem {
    #[serde(default, alias = "file_name", alias = "name")]
    pub file_name_text: String,
    #[serde(default)]
    pub media: Option<CdnMedia>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct VideoItem {
    #[serde(default)]
    pub media: Option<CdnMedia>,
}

impl CdnMedia {
    /// 组装成可回传的不透明 key；缺下载参数就返回 None（这条媒体就别要了）。
    pub(crate) fn to_key(&self, aes_override: Option<&str>) -> Option<MediaKey> {
        if self.encrypt_query_param.trim().is_empty() {
            return None;
        }
        Some(MediaKey {
            encrypt_query_param: self.encrypt_query_param.clone(),
            aes_key: aes_override
                .filter(|k| !k.trim().is_empty())
                .unwrap_or(&self.aes_key)
                .to_string(),
            full_url: self.full_url.clone().filter(|u| !u.trim().is_empty()),
        })
    }
}

/// 一条入站消息的解析结果：文本行、图片 key、以及是否只含媒体。
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub lines: Vec<String>,
    pub image_keys: Vec<String>,
}

/// 把 item 序列解析成「文本行 + 图片 key」。
pub(crate) fn parse_items(items: &[Item]) -> Parsed {
    let mut parsed = Parsed::default();
    for item in items {
        match item.kind {
            1 => {
                if let Some(text) = item.text_item.as_ref().map(|t| t.text.as_str()) {
                    if !text.trim().is_empty() {
                        parsed.lines.push(text.to_string());
                    }
                }
            }
            2 => {
                // 图片：不落文本，交给 image_keys（hub 会下载成真正的图片块）。
                if let Some(key) = item
                    .image_item
                    .as_ref()
                    .and_then(|i| i.media.as_ref())
                    .and_then(|m| {
                        m.to_key(item.image_item.as_ref().and_then(|i| i.aeskey.as_deref()))
                    })
                {
                    parsed.image_keys.push(key.encode());
                }
            }
            3 => {
                // 语音：有转写就当文本用，没有只能说明收到过一条语音。
                let transcript = item
                    .voice_item
                    .as_ref()
                    .map(|v| v.text.trim())
                    .filter(|t| !t.is_empty());
                parsed.lines.push(match transcript {
                    Some(text) => text.to_string(),
                    None => "[语音]（这条通道拿不到语音本体）".to_string(),
                });
            }
            4 => {
                let name = item
                    .file_item
                    .as_ref()
                    .map(|f| f.file_name_text.trim())
                    .filter(|n| !n.is_empty())
                    .unwrap_or("文件");
                match item
                    .file_item
                    .as_ref()
                    .and_then(|f| f.media.as_ref())
                    .and_then(|m| m.to_key(None))
                {
                    Some(key) => parsed
                        .lines
                        .push(format!("[file: {name} (key: {})]", key.encode())),
                    None => parsed
                        .lines
                        .push(format!("[file: {name}]（拿不到下载地址）")),
                }
            }
            5 => {
                let name = item
                    .video_item
                    .as_ref()
                    .and_then(|v| v.media.as_ref())
                    .and_then(|m| m.to_key(None))
                    .map(|key| format!("[media: video.mp4 (key: {})]", key.encode()));
                parsed
                    .lines
                    .push(name.unwrap_or_else(|| "[视频]（拿不到下载地址）".to_string()));
            }
            // 0 是空占位（只带 id 的引用消息），11/12 是 tool_call 相关，13 起未知。
            _ => {}
        }
    }
    parsed
}

/// 一条入站消息 → 内核消息。返回 None 表示这条不该进 agent（bot 自己的
/// 回显、或没有任何可用内容）。
pub(crate) fn to_channel_message(inbound: &Inbound) -> Option<ChannelMessage> {
    if inbound.message_type == 2 || inbound.from_user_id.is_empty() {
        return None;
    }
    let parsed = parse_items(&inbound.item_list);
    if parsed.lines.is_empty() && parsed.image_keys.is_empty() {
        return None;
    }

    let ts = chrono::DateTime::from_timestamp_millis(inbound.create_time_ms).map_or_else(
        || chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        |dt| {
            use chrono::TimeZone as _;
            chrono::Local
                .from_utc_datetime(&dt.naive_utc())
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        },
    );

    let chat_id = inbound.from_user_id.clone();
    let msg_id = inbound.message_id.to_string();
    let header = crate::channels::header::metadata_header(
        &ts,
        crate::channels::header::HeaderSender::User {
            // iLink 不给昵称，只有 `…@im.wechat` 形式的 id。
            name: None,
            id: &chat_id,
        },
        &chat_id,
        &msg_id,
        None,
        None,
        "weixin",
    );

    // 只有单条纯文本时才把原文交给命令解析——拼接文本里猜命令会猜错。
    let raw_text = (inbound.item_list.len() == 1 && inbound.item_list[0].kind == 1)
        .then(|| parsed.lines.join("\n"));
    let body = if parsed.lines.is_empty() {
        // 纯图片消息：内容块里只有图片，文本行只留信封头。
        String::new()
    } else {
        parsed.lines.join("\n")
    };
    let text = if body.is_empty() {
        header
    } else {
        format!("{header}\n{body}")
    };

    Some(ChannelMessage {
        external_chat_id: chat_id,
        external_user_id: inbound.from_user_id.clone(),
        external_message_id: Some(msg_id),
        // 私聊收到即是对 bot 说的。
        is_mention: true,
        raw_text,
        content: vec![ContentBlock::Text { text }],
        image_keys: parsed.image_keys,
        thread_id: None,
        root_id: None,
        parent_id: None,
        is_group: false,
        create_time: (inbound.create_time_ms > 0).then_some(inbound.create_time_ms),
        doc_comment: None,
    })
}

/// 供测试与调试：把原始 JSON 反序列化成一条入站消息。
#[cfg(test)]
pub(crate) fn from_json(value: serde_json::Value) -> Option<Inbound> {
    serde_json::from_value(value).ok()
}

#[cfg(test)]
#[path = "inbound_test.rs"]
mod tests;
