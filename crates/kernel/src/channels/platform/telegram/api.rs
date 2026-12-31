//! 自建 Telegram Bot API 客户端——替代 `teloxide-core` 的窄面封装
//! （适配器只用 5 个方法：getMe / getUpdates / sendMessage /
//! sendPhoto / sendDocument，外加 setMessageReaction、sendChatAction、
//! getFile + 文件下载）。复用 kernel 的 reqwest 0.13 客户端
//!（`utils::http::http_client_builder` 起步，Android webpki roots 回退
//! 自动生效），不再拖入第二套 reqwest/hyper/h2。

use super::types::{
    ChatAction, ChatId, File, MessageId, ParseMode, ReactionType, ReplyParameters, Update, User,
};
use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ApiError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("serialize: {0}")]
    Json(#[from] serde_json::Error),
    /// Telegram 业务错误（4xx/5xx 的 `{ok:false, description}`）。
    #[error("telegram api {error_code:?}: {description}")]
    Api {
        error_code: Option<i64>,
        description: String,
    },
    #[error("malformed response: {0}")]
    Malformed(String),
}

/// Bot API 响应信封：非 ok 时 `result` 缺席、`description` 给原因。
/// `result` 先落成 `Value` 再由调用方按目标类型二次解析——泛型
/// Envelope 直接 derive 会被 serde 加上 `T: Default` 的不完美边界
///（rust-lang/rust#26925）。
#[derive(Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    error_code: Option<i64>,
}

pub(crate) struct TgClient {
    client: reqwest::Client,
    /// `https://api.telegram.org/bot<token>`
    base: String,
    /// `https://api.telegram.org/file/bot<token>`
    file_base: String,
}

fn parse_mode_str(mode: Option<ParseMode>) -> Option<&'static str> {
    match mode {
        Some(ParseMode::MarkdownV2) => Some("MarkdownV2"),
        None => None,
    }
}

impl TgClient {
    pub(crate) fn new(client: reqwest::Client, token: &str) -> Self {
        Self {
            client,
            base: format!("https://api.telegram.org/bot{token}"),
            file_base: format!("https://api.telegram.org/file/bot{token}"),
        }
    }

    async fn call<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        form: reqwest::multipart::Form,
    ) -> Result<T, ApiError> {
        let envelope: Envelope = self
            .client
            .post(format!("{}/{}", self.base, method))
            .multipart(form)
            .send()
            .await?
            .json()
            .await?;
        if envelope.ok {
            serde_json::from_value(
                envelope
                    .result
                    .ok_or_else(|| ApiError::Malformed(format!("{method}: ok but no result")))?,
            )
            .map_err(|e| ApiError::Malformed(format!("{method}: result decode: {e}")))
        } else {
            Err(ApiError::Api {
                error_code: envelope.error_code,
                description: envelope
                    .description
                    .unwrap_or_else(|| format!("{method}: unknown error")),
            })
        }
    }

    pub(crate) async fn get_me(&self) -> Result<User, ApiError> {
        self.call("getMe", reqwest::multipart::Form::new()).await
    }

    /// 长轮询。`offset = None` 表示不传该参数：从最早未确认更新拉起
    /// （续传起点 / skip 失败兜底）。
    pub(crate) async fn get_updates(
        &self,
        offset: Option<i64>,
        limit: u8,
        timeout_secs: u64,
    ) -> Result<Vec<Update>, ApiError> {
        let mut form = reqwest::multipart::Form::new()
            .text("limit", limit.to_string())
            .text("timeout", timeout_secs.to_string());
        if let Some(offset) = offset {
            form = form.text("offset", offset.to_string());
        }
        self.call("getUpdates", form).await
    }

    pub(crate) async fn send_message(
        &self,
        chat_id: ChatId,
        text: &str,
        parse_mode: Option<ParseMode>,
        reply_parameters: Option<ReplyParameters>,
    ) -> Result<(), ApiError> {
        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.0.to_string())
            .text("text", text.to_string());
        if let Some(mode) = parse_mode_str(parse_mode) {
            form = form.text("parse_mode", mode.to_string());
        }
        if let Some(reply) = reply_parameters {
            form = form.text("reply_parameters", serde_json::to_string(&reply)?);
        }
        self.call("sendMessage", form).await
    }

    /// multipart 上传的公共骨架（sendPhoto/sendDocument 共用，字段名不同）。
    #[allow(clippy::too_many_arguments)] // 两路调用只有 method/field 两个分支参数
    async fn send_file(
        &self,
        method: &'static str,
        field: &'static str,
        chat_id: ChatId,
        bytes: Vec<u8>,
        file_name: String,
        caption: Option<&str>,
        reply_parameters: Option<ReplyParameters>,
    ) -> Result<(), ApiError> {
        let part = reqwest::multipart::Part::bytes(bytes).file_name(file_name);
        let mut form = reqwest::multipart::Form::new()
            .part(field, part)
            .text("chat_id", chat_id.0.to_string());
        if let Some(caption) = caption {
            form = form
                .text("caption", caption.to_string())
                .text("parse_mode", "MarkdownV2");
        }
        if let Some(reply) = reply_parameters {
            form = form.text("reply_parameters", serde_json::to_string(&reply)?);
        }
        self.call(method, form).await
    }

    pub(crate) async fn send_photo(
        &self,
        chat_id: ChatId,
        bytes: Vec<u8>,
        file_name: String,
        caption: Option<&str>,
        reply_parameters: Option<ReplyParameters>,
    ) -> Result<(), ApiError> {
        self.send_file(
            "sendPhoto",
            "photo",
            chat_id,
            bytes,
            file_name,
            caption,
            reply_parameters,
        )
        .await
    }

    pub(crate) async fn send_document(
        &self,
        chat_id: ChatId,
        bytes: Vec<u8>,
        file_name: String,
        caption: Option<&str>,
        reply_parameters: Option<ReplyParameters>,
    ) -> Result<(), ApiError> {
        self.send_file(
            "sendDocument",
            "document",
            chat_id,
            bytes,
            file_name,
            caption,
            reply_parameters,
        )
        .await
    }

    pub(crate) async fn set_message_reaction(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        reaction: Vec<ReactionType>,
    ) -> Result<(), ApiError> {
        let form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.0.to_string())
            .text("message_id", message_id.0.to_string())
            .text("reaction", serde_json::to_string(&reaction)?);
        self.call("setMessageReaction", form).await
    }

    pub(crate) async fn send_chat_action(
        &self,
        chat_id: ChatId,
        action: ChatAction,
    ) -> Result<(), ApiError> {
        let action = match action {
            ChatAction::Typing => "typing",
        };
        let form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.0.to_string())
            .text("action", action);
        self.call("sendChatAction", form).await
    }

    pub(crate) async fn get_file(&self, file_id: &str) -> Result<String, ApiError> {
        let form = reqwest::multipart::Form::new().text("file_id", file_id.to_string());
        let file: File = self.call("getFile", form).await?;
        file.file_path
            .ok_or_else(|| ApiError::Malformed("getFile: no file_path".to_string()))
    }

    pub(crate) async fn download_file(&self, file_path: &str) -> Result<Vec<u8>, ApiError> {
        let response = self
            .client
            .get(format!("{}/{}", self.file_base, file_path))
            .send()
            .await?;
        Ok(response.bytes().await?.to_vec())
    }
}
