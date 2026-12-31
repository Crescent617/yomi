//! Telegram Bot API 类型的最小自建实现——原先由 `teloxide-core` 提供，
//! 但它拖入整套 reqwest 0.11 / hyper 0.14 旧栈（与本 crate 的
//! reqwest 0.13 并存，纯为 5 个 API 方法付一份 HTTP 客户端的体积）。
//! 适配器只用到发送/轮询/回执这条窄面，类型的字段集以适配器实际读取
//! 为准（serde 忽略未知字段），不追求覆盖 Bot API 全量。

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct UserId(pub u64);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ChatId(pub i64);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct MessageId(pub i32);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct User {
    pub id: UserId,
    pub is_bot: bool,
    pub first_name: String,
    pub last_name: Option<String>,
    pub username: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct Chat {
    pub id: ChatId,
    #[serde(rename = "type")]
    pub kind: String,
}

impl Chat {
    pub fn is_private(&self) -> bool {
        self.kind == "private"
    }
}

/// 消息实体（`@mention` / `bot_command` / 格式化段等）。`offset`/`length`
/// 按 Telegram 约定是 UTF-16 code unit 偏移——消费方不要用它们直接
/// 切 Rust 字节串（CJK/emoji 上会错位），见 `is_mention_of_bot` 只用
/// 它做 mention 等值比较。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct MessageEntity {
    pub offset: usize,
    pub length: usize,
    #[serde(flatten)]
    pub kind: MessageEntityKind,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MessageEntityKind {
    Mention,
    Hashtag,
    BotCommand,
    Url,
    Email,
    Bold,
    Italic,
    Code,
    Pre,
    TextLink,
    TextMention,
    Cashtag,
    PhoneNumber,
    Underline,
    Strikethrough,
    Spoiler,
    Blockquote,
    CustomEmoji,
    #[serde(other)]
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct PhotoSize {
    pub file_id: String,
    pub file_unique_id: String,
    pub width: u32,
    pub height: u32,
    pub file_size: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct Document {
    pub file_id: String,
    pub file_unique_id: String,
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct Message {
    pub message_id: MessageId,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub date: chrono::DateTime<chrono::Utc>,
    pub chat: Chat,
    pub from: Option<User>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub entities: Option<Vec<MessageEntity>>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub caption_entities: Option<Vec<MessageEntity>>,
    #[serde(default)]
    pub photo: Option<Vec<PhotoSize>>,
    #[serde(default)]
    pub document: Option<Document>,
}

impl Message {
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    pub fn caption(&self) -> Option<&str> {
        self.caption.as_deref()
    }

    pub fn entities(&self) -> Option<&[MessageEntity]> {
        self.entities.as_deref()
    }

    pub fn caption_entities(&self) -> Option<&[MessageEntity]> {
        self.caption_entities.as_deref()
    }

    pub fn photo(&self) -> Option<&[PhotoSize]> {
        self.photo.as_deref()
    }
}

/// 一个 `getUpdates` 更新。kind 之外的字段结构由 Bot API 决定，
/// 未识别或解析失败的 kind 走 `Error` 并保留整个原始 update 对象
/// （原 teloxide-core `net/request.rs` 在 `Vec<Update>` 解码后把原始
/// body 回填进 `Error` 的行为，这里内化进反序列化）。
#[derive(Clone, Debug)]
pub(crate) struct Update {
    pub update_id: i64,
    pub kind: UpdateKind,
}

#[derive(Clone, Debug)]
pub(crate) enum UpdateKind {
    Message(Box<Message>),
    Error(serde_json::Value),
}

impl<'de> Deserialize<'de> for Update {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("update is not a JSON object"))?;
        let update_id = obj
            .get("update_id")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| serde::de::Error::custom("update missing update_id"))?;

        let mut kind = UpdateKind::Error(value.clone());
        if let Some((key, payload)) = obj.iter().find(|(k, _)| k.as_str() != "update_id") {
            if key == "message" {
                if let Ok(message) = serde_json::from_value::<Message>(payload.clone()) {
                    kind = UpdateKind::Message(Box::new(message));
                }
            }
        }
        Ok(Update { update_id, kind })
    }
}

impl Serialize for Update {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match &self.kind {
            // Error 持有的是完整原始 update 对象，原样送回。
            UpdateKind::Error(raw) => raw.serialize(serializer),
            UpdateKind::Message(message) => serde_json::json!({
                "update_id": self.update_id,
                "message": message,
            })
            .serialize(serializer),
        }
    }
}

/// `sendMessage` 的引用回复参数（部分字段，按需扩）。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) struct ReplyParameters {
    pub message_id: MessageId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_sending_without_reply: Option<bool>,
}

/// 反应类型（只实现 emoji 这一种适配器用到的）。
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ReactionType {
    Emoji { emoji: String },
}

#[derive(Serialize, Clone, Copy, Debug)]
pub(crate) enum ParseMode {
    #[serde(rename = "MarkdownV2")]
    MarkdownV2,
}

#[derive(Serialize, Clone, Copy, Debug)]
pub(crate) enum ChatAction {
    #[serde(rename = "typing")]
    Typing,
}

/// `getFile` 响应里的文件描述（只保留下载路径）。
#[derive(Deserialize)]
pub(crate) struct File {
    pub file_path: Option<String>,
}
