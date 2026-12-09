use crate::types::ContentBlock;
use teloxide_core::net::Download;
use teloxide_core::requests::{Request, Requester};
use teloxide_core::types::{ChatId, InputFile, MessageEntityKind, ParseMode, Recipient};
use teloxide_core::Bot;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::channels::{ChannelError, ChannelEvent, ChannelMessage, PlatformAdapter};

pub struct TelegramAdapter {
    bot: Bot,
    bot_username: tokio::sync::OnceCell<String>,
    /// 蓝绿重建的接班 receiver 置 true：服务端确认位点即旧实例的
    /// 处理位点，未确认的更新是重建窗口的在途消息——续传，不能像
    /// 冷启动那样 `skip_backlog` 确认丢弃。
    resume_pending: bool,
    raw_subscribers: crate::channels::RawSubscriberState,
}

/// Display name for a message header — Telegram carries it in the
/// payload for free: "First Last", else the @username, else `None`
/// (anonymous / channel posts) and the header keeps the bare id.
fn tg_display_name(user: Option<&teloxide_core::types::User>) -> Option<String> {
    let u = user?;
    let full = format!("{} {}", u.first_name, u.last_name.as_deref().unwrap_or(""));
    let full = full.trim();
    if full.is_empty() {
        u.username.clone()
    } else {
        Some(full.to_string())
    }
}

/// 消息头时间戳渲染：UTC 事件时间转指定时区（生产路径固定传
/// `chrono::Local`，与 feishu 信封头一致；测试传固定 offset 以钉住
/// 行为，不依赖宿主时区）。
fn format_header_ts<Tz: chrono::TimeZone>(dt: chrono::DateTime<chrono::Utc>, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    dt.with_timezone(tz).format("%Y-%m-%d %H:%M:%S").to_string()
}

impl TelegramAdapter {
    pub fn new(token: String, resume_pending: bool) -> Self {
        let client = teloxide_core::net::default_reqwest_settings()
            .timeout(std::time::Duration::from_mins(1))
            .build()
            .expect("creating reqwest client");
        let bot = Bot::with_client(token, client);

        Self {
            bot,
            bot_username: tokio::sync::OnceCell::new(),
            resume_pending,
            raw_subscribers: crate::channels::RawSubscriberState::default(),
        }
    }

    async fn ensure_username(&self) -> &str {
        // Nothing is cached on failure, so a failed get_me retries on the
        // next batch: an empty username would degrade the mention check
        // to "any @mention counts" for the process lifetime.
        match self
            .bot_username
            .get_or_try_init(|| async {
                self.bot
                    .get_me()
                    .send()
                    .await
                    .map(|me| me.username.clone().unwrap_or_default())
            })
            .await
        {
            Ok(name) => name.as_str(),
            Err(e) => {
                warn!("get_me failed; mention detection degraded this batch: {e}");
                ""
            }
        }
    }

    async fn download_photo(&self, file_id: &str) -> Result<String, ChannelError> {
        let file = self
            .bot
            .get_file(file_id)
            .send()
            .await
            .map_err(|e| ChannelError::Platform(format!("get_file failed: {e}")))?;

        let mut buf = Vec::new();
        self.bot
            .download_file(&file.path, &mut buf)
            .await
            .map_err(|e| ChannelError::Platform(format!("download_file failed: {e}")))?;

        crate::utils::image::bytes_to_data_url_async(buf)
            .await
            .map_err(|e| ChannelError::Platform(format!("photo encode: {e}")))
    }

    /// Merge consecutive non-command messages into one channel message.
    /// Commands are always isolated, and a batch never crosses senders —
    /// access control and reactions target the (single) sender of each
    /// merged message.
    fn split_command_batches<T>(
        items: Vec<T>,
        is_command: impl Fn(&T) -> bool,
        sender_key: impl Fn(&T) -> u64,
    ) -> Vec<Vec<T>> {
        let mut batches = Vec::new();
        let mut regular_items = Vec::new();
        let mut regular_sender: Option<u64> = None;
        for item in items {
            if is_command(&item) {
                if !regular_items.is_empty() {
                    batches.push(std::mem::take(&mut regular_items));
                    regular_sender = None;
                }
                batches.push(vec![item]);
            } else {
                let sender = sender_key(&item);
                if regular_sender.is_some_and(|s| s != sender) {
                    batches.push(std::mem::take(&mut regular_items));
                }
                regular_sender = Some(sender);
                regular_items.push(item);
            }
        }
        if !regular_items.is_empty() {
            batches.push(regular_items);
        }
        batches
    }

    fn format_message_line(
        msg: &teloxide_core::types::Message,
        chat_id: &str,
        user_id: &str,
    ) -> Option<String> {
        let text = msg.text().or_else(|| msg.caption())?;
        if text.is_empty() {
            return None;
        }
        // 渲染前转本地时区（与 feishu 信封头一致——否则混合渠道部署下
        // telegram 头慢 8 小时，正是 header.rs 单点化要杜绝的漂移）。
        let ts = format_header_ts(msg.date, &chrono::Local);
        let sender_name = tg_display_name(msg.from.as_ref());
        let header = crate::channels::header::metadata_header(
            &ts,
            crate::channels::header::HeaderSender::User {
                name: sender_name.as_deref(),
                id: user_id,
            },
            chat_id,
            &msg.id.0.to_string(),
            None,
            None,
            "telegram",
        );
        Some(format!("{header}\n{text}"))
    }

    async fn build_channel_message(
        &self,
        chat_id: &str,
        msgs: &[teloxide_core::types::Message],
        bot_username: &str,
    ) -> Option<ChannelMessage> {
        let is_mention = msgs
            .iter()
            .any(|m| Self::is_mention_of_bot(m, bot_username));
        let mut lines = Vec::new();
        let mut image_keys = Vec::new();

        for msg in msgs {
            let user_id = msg
                .from
                .as_ref()
                .map_or_else(|| chat_id.to_string(), |u| u.id.0.to_string());

            if let Some(line) = Self::format_message_line(msg, chat_id, &user_id) {
                lines.push(line);
            }

            // Largest size only. Photos are NOT downloaded here — keys
            // travel with the message for post-gate download (see
            // `ChannelMessage::image_keys`).
            if let Some(photo) = msg.photo().and_then(|p| p.last()) {
                image_keys.push(photo.file.id.clone());
            }
        }

        if lines.is_empty() && image_keys.is_empty() {
            return None;
        }

        let mut content: Vec<ContentBlock> = Vec::new();
        if !lines.is_empty() {
            content.push(ContentBlock::Text {
                text: lines.join("\n"),
            });
        }

        let user_id = msgs
            .last()
            .and_then(|m| m.from.as_ref())
            .map_or_else(|| chat_id.to_string(), |u| u.id.0.to_string());

        let raw_text = (msgs.len() == 1)
            .then(|| msgs[0].text().or_else(|| msgs[0].caption()))
            .flatten()
            .map(|text| strip_bot_mention(text, bot_username));

        let is_group = msgs.last().is_some_and(|m| !m.chat.is_private());

        Some(ChannelMessage {
            external_chat_id: chat_id.to_string(),
            external_user_id: user_id,
            external_message_id: msgs.last().map(|m| m.id.0.to_string()),
            is_mention,
            raw_text,
            content,
            image_keys,
            thread_id: None,
            root_id: None,
            parent_id: None,
            is_group,
            create_time: None,
            doc_comment: None,
        })
    }

    fn is_mention_of_bot(msg: &teloxide_core::types::Message, bot_username: &str) -> bool {
        if msg.chat.is_private() {
            return true;
        }

        let check_entities = |entities: &[teloxide_core::types::MessageEntity], text: &str| {
            entities.iter().any(|e| {
                if let MessageEntityKind::Mention = e.kind {
                    let mention = &text[e.offset..e.offset + e.length];
                    mention == format!("@{bot_username}")
                } else {
                    false
                }
            })
        };

        if bot_username.is_empty() {
            let text_entities = msg.entities().is_some_and(|e| {
                e.iter()
                    .any(|e| matches!(e.kind, MessageEntityKind::Mention))
            });
            let caption_entities = msg.caption_entities().is_some_and(|e| {
                e.iter()
                    .any(|e| matches!(e.kind, MessageEntityKind::Mention))
            });
            return text_entities || caption_entities;
        }

        if let Some(text) = msg.text() {
            if directed_at_bot(text, bot_username) {
                return true;
            }
            if let Some(entities) = msg.entities() {
                if check_entities(entities, text) {
                    return true;
                }
            }
        }
        if let Some(caption) = msg.caption() {
            if directed_at_bot(caption, bot_username) {
                return true;
            }
            if let Some(entities) = msg.caption_entities() {
                if check_entities(entities, caption) {
                    return true;
                }
            }
        }
        false
    }
}

/// `@my_bot /help` keeps the mention in the raw text — strip it (Feishu
/// does the same in `feishu_text::strip_bot_mention`) so command parsing
/// sees the bare command. Case-insensitive (Telegram usernames are), and
/// a longer handle sharing the prefix (`@my_bot2`) is left alone.
fn strip_bot_mention(text: &str, bot_username: &str) -> String {
    if bot_username.is_empty() {
        return text.trim().to_string();
    }
    let handle = format!("@{bot_username}");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('@') {
        let candidate = &rest[pos..];
        let is_bot = candidate.len() >= handle.len()
            && candidate.is_char_boundary(handle.len())
            && candidate[..handle.len()].eq_ignore_ascii_case(&handle)
            && candidate[handle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        if is_bot {
            out.push_str(&rest[..pos]);
            rest = &candidate[handle.len()..];
        } else {
            out.push_str(&rest[..=pos]);
            rest = &rest[pos + 1..];
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Telegram's native directed-command form `/cmd@my_bot`: the
/// `BotCommand` entity carries no Mention, but the @-suffix addresses the bot
/// directly. Checked on whitespace tokens — entity spans are UTF-16
/// offsets, which misalign with Rust's byte indices on CJK text.
fn directed_at_bot(text: &str, bot_username: &str) -> bool {
    if bot_username.is_empty() {
        return false;
    }
    text.split_whitespace().any(|tok| {
        tok.strip_prefix('/')
            .and_then(|rest| rest.split_once('@'))
            .is_some_and(|(cmd, user)| {
                !cmd.is_empty()
                    && cmd.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && user.eq_ignore_ascii_case(bot_username)
            })
    })
}

#[cfg(test)]
#[path = "telegram_test.rs"]
mod tests;

use teloxide_core::payloads::SetMessageReactionSetters;
use teloxide_core::types::{ReactionType, ReplyParameters};

/// Build quote-reply parameters for a platform message ID. Returns `None`
/// when the ID is absent or not a valid Telegram message ID.
/// `allow_sending_without_reply` keeps the reply functional when the original
/// message was deleted.
fn reply_parameters(reply_msg_id: Option<&str>) -> Option<ReplyParameters> {
    let msg_id = reply_msg_id?.parse::<i32>().ok()?;
    let mut params = ReplyParameters::new(teloxide_core::types::MessageId(msg_id));
    params.allow_sending_without_reply = Some(true);
    Some(params)
}

/// Telegram bot upload caps: photos 10MB, documents 50MB; empty uploads are
/// rejected — all with a generic 400, so fail fast with a precise reason.
const PHOTO_MAX_BYTES: usize = 10 * 1024 * 1024;
const DOCUMENT_MAX_BYTES: usize = 50 * 1024 * 1024;

/// Upload a single file as a photo (image MIME) or document, preserving
/// the original file name for the download.
async fn send_one_file(
    bot: &Bot,
    recipient: &Recipient,
    path: &std::path::Path,
    caption: Option<&str>,
    reply_msg_id: Option<&str>,
) -> Result<(), ChannelError> {
    let upload = crate::channels::utils::read_upload(
        path,
        PHOTO_MAX_BYTES,
        DOCUMENT_MAX_BYTES,
        "photo",
        "document",
    )
    .await?;
    let input = InputFile::memory(upload.bytes).file_name(upload.file_name);

    if upload.is_image {
        let mut req = bot.send_photo(recipient.clone(), input);
        if let Some(caption) = caption {
            req.caption = Some(caption.to_string());
            req.parse_mode = Some(ParseMode::MarkdownV2);
        }
        req.reply_parameters = reply_parameters(reply_msg_id);
        req.send()
            .await
            .map_err(|e| ChannelError::Platform(format!("send_photo failed: {e}")))?;
    } else {
        let mut req = bot.send_document(recipient.clone(), input);
        if let Some(caption) = caption {
            req.caption = Some(caption.to_string());
            req.parse_mode = Some(ParseMode::MarkdownV2);
        }
        req.reply_parameters = reply_parameters(reply_msg_id);
        req.send()
            .await
            .map_err(|e| ChannelError::Platform(format!("send_document failed: {e}")))?;
    }
    Ok(())
}

/// Telegram caps message text at 4096 UTF-16 code units; oversize texts fail
/// the whole send. Truncate with a marker instead — measured in UTF-16 units,
/// not chars, so non-BMP text (emoji) can't slip past the cap.
const MAX_MESSAGE_UTF16_UNITS: usize = 4000;

/// Telegram render for the `<@USER_ID>` mention contract. User ids are
/// numeric; anything else (e.g. a feishu `open_id` seen in history) is left
/// as-is — a `[text](url)` body with unescaped `MarkdownV2` specials would
/// fail the whole send into plain-text fallback.
fn telegram_mention(id: &str) -> String {
    if id.bytes().all(|b| b.is_ascii_digit()) {
        format!("[{id}](tg://user?id={id})")
    } else {
        format!("<@{id}>")
    }
}

fn cap_message_length(text: &str) -> String {
    crate::utils::strs::truncate_by_utf16(text, MAX_MESSAGE_UTF16_UNITS, "\n\n...(内容已截断)")
}

/// Confirm all pending updates (a negative offset makes `getUpdates`
/// return only the latest one, confirming everything before it) and
/// return the offset to poll from. Failure degrades to 0 — the old
/// behavior of replaying the backlog.
async fn skip_backlog(bot: &teloxide_core::Bot) -> i64 {
    let mut req = bot.get_updates();
    req.offset = Some(-1);
    req.limit = Some(1);
    req.timeout = Some(0);
    match req.send().await {
        Ok(updates) => updates.last().map_or(0, |u| i64::from(u.id.0) + 1),
        Err(e) => {
            warn!("failed to skip Telegram update backlog: {e}");
            0
        }
    }
}

/// Serialize a non-`Message` update for raw subscribers. For unknown or
/// failed-to-parse kinds, teloxide deserializes `UpdateKind::Error({})` and
/// its `getUpdates` response path (`net/request.rs`, `Vec<Update>` fill-in
/// hack) repopulates `Error` with the raw update object, so the payload and
/// kind key survive. If that fill-in ever stops happening, the frame
/// degrades to `event_type = "unknown"` with only `update_id`.
fn raw_telegram_update(update: &teloxide_core::types::Update) -> Option<ChannelEvent> {
    let serde_json::Value::Object(map) = serde_json::to_value(update).ok()? else {
        return None;
    };
    let event_type = map
        .keys()
        .find(|k| k.as_str() != "update_id")
        .cloned()
        .unwrap_or_else(|| "unknown".to_string());
    Some(ChannelEvent::Raw {
        event_type,
        payload: serde_json::Value::Object(map),
    })
}

#[async_trait::async_trait]
impl PlatformAdapter for TelegramAdapter {
    fn set_raw_subscriber_count(&self, count: crate::channels::RawEventCounter) {
        self.raw_subscribers.set(count);
    }

    async fn run_receiver(
        &self,
        incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        // Skip the update backlog: Telegram keeps unconfirmed updates for
        // up to 24h and the polling offset lives only in memory, so a
        // restart would otherwise replay the last unconfirmed batch —
        // duplicate steers, replies, and reactions for messages already
        // handled. 蓝绿重建的接班 receiver 除外：此刻的未确认更新是
        // 重建窗口的在途消息，从服务端确认位点续传（offset 0 = 不确认
        // 任何东西、从最早未确认更新拉起）。
        let mut offset: i64 = if self.resume_pending {
            0
        } else {
            skip_backlog(&self.bot).await
        };

        info!("starting Telegram long polling receiver");

        loop {
            let mut req = self.bot.get_updates();
            // offset 0（续传起点 / skip 失败兜底）= 不传：从最早未确认
            // 更新拉起，且不确认任何更新。
            req.offset = (offset > 0).then_some(offset as i32);
            req.limit = Some(100);
            req.timeout = Some(30);

            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    info!("Telegram receiver cancelled, exiting");
                    break;
                }
                r = req.send() => r,
            };

            match result {
                Ok(updates) => {
                    let mut messages = Vec::new();
                    let mut raws = Vec::new();
                    for update in updates {
                        offset = offset.max(i64::from(update.id.0) + 1);
                        if let teloxide_core::types::UpdateKind::Message(ref m) = update.kind {
                            let text = m
                                .text()
                                .or_else(|| m.caption())
                                .unwrap_or_default()
                                .to_string();
                            if text.is_empty() && m.photo().is_none() {
                                continue;
                            }
                            messages.push(m.clone());
                        } else if self.raw_subscribers.wants_raw() {
                            if let Some(raw) = raw_telegram_update(&update) {
                                raws.push(raw);
                            }
                        }
                    }

                    for raw in raws {
                        if incoming.send(raw).await.is_err() {
                            warn!("incoming channel closed, stopping Telegram receiver");
                            return Ok(());
                        }
                    }

                    if messages.is_empty() {
                        continue;
                    }

                    let mut by_chat: std::collections::HashMap<
                        String,
                        Vec<teloxide_core::types::Message>,
                    > = std::collections::HashMap::new();
                    for msg in messages {
                        by_chat
                            .entry(msg.chat.id.0.to_string())
                            .or_default()
                            .push(msg);
                    }

                    let bot_username = self.ensure_username().await;

                    for (chat_id, msgs) in by_chat {
                        let batches = Self::split_command_batches(
                            msgs,
                            |msg| {
                                let raw_text =
                                    msg.text().or_else(|| msg.caption()).unwrap_or_default();
                                // Strip the bot's own handle first so
                                // `@bot /cmd` isolates like `/cmd` —
                                // an unstripped batch would merge and
                                // lose the command (raw_text is None for
                                // multi-message batches).
                                crate::channels::hub_command::has_channel_command_prefix(
                                    &strip_bot_mention(raw_text, bot_username),
                                )
                            },
                            |msg| msg.from.as_ref().map_or(0, |u| u.id.0),
                        );

                        for batch in batches {
                            let Some(channel_msg) = self
                                .build_channel_message(&chat_id, &batch, bot_username)
                                .await
                            else {
                                continue;
                            };

                            if incoming
                                .send(ChannelEvent::Message(channel_msg))
                                .await
                                .is_err()
                            {
                                warn!("incoming channel closed, stopping receiver");
                                return Ok(());
                            }
                        }
                    }
                }
                Err(e) => {
                    debug!(error = %e, "Telegram getUpdates failed, retrying");
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = tokio::time::sleep(std::time::Duration::from_secs(2)) => {},
                    }
                }
            }
        }

        Ok(())
    }

    /// 真探活（review M1）：一次 getMe 即可分辨坏 token——getUpdates
    /// 的 401 在 receiver 里只打 debug 每 2s 重试、永不上浮，蓝绿
    /// 切换全靠这个信号兜底，缺了它凭据改错就是盲切。网络类失败
    /// 同样报 false：探活窗口短，保守保留旧连接。
    async fn await_ready(&self, timeout: std::time::Duration) -> bool {
        match tokio::time::timeout(timeout, self.bot.get_me().send()).await {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => {
                debug!(error = %e, "Telegram readiness probe (getMe) failed");
                false
            }
            Err(_) => {
                debug!("Telegram readiness probe (getMe) timed out");
                false
            }
        }
    }

    async fn send_message(
        &self,
        external_chat_id: &str,
        blocks: Vec<ContentBlock>,
        reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        let chat_id: i64 = external_chat_id
            .parse()
            .map_err(|e| ChannelError::Platform(format!("invalid chat_id: {e}")))?;

        let text = crate::channels::blocks_to_text(&blocks);
        if text.is_empty() {
            return Ok(None);
        }
        // Platform-neutral `<@USER_ID>` contract → tg://user?id= link.
        let text = crate::channels::utils::rewrite_mentions(&text, &telegram_mention);
        let text = cap_message_length(&text);

        let recipient = Recipient::Id(ChatId(chat_id));

        let mut req = self.bot.send_message(recipient.clone(), text.clone());
        req.parse_mode = Some(ParseMode::MarkdownV2);
        req.reply_parameters = reply_parameters(reply_msg_id);
        if let Err(e) = req.send().await {
            warn!(error = %e, "MarkdownV2 send failed, falling back to plain text");
            let mut req = self.bot.send_message(recipient, text);
            req.reply_parameters = reply_parameters(reply_msg_id);
            req.send()
                .await
                .map_err(|e| ChannelError::Platform(format!("send_message failed: {e}")))?;
        }

        // Telegram reactions/ids are not tracked for observability.
        Ok(None)
    }

    async fn send_files(
        &self,
        external_chat_id: &str,
        files: &[(&std::path::Path, Option<&str>)],
        reply_msg_id: Option<&str>,
    ) -> Result<(), ChannelError> {
        let chat_id: i64 = external_chat_id
            .parse()
            .map_err(|e| ChannelError::Platform(format!("invalid chat_id: {e}")))?;
        let recipient = Recipient::Id(ChatId(chat_id));

        // Per-file resilience: one bad file must not block the rest; the
        // aggregated error names every failure so the caller can surface it.
        let mut failures = Vec::new();
        for (path, caption) in files {
            if let Err(e) = send_one_file(&self.bot, &recipient, path, *caption, reply_msg_id).await
            {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
                warn!(error = %e, file = %path.display(), "failed to send file");
                failures.push(format!("{name} ({e})"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(ChannelError::Platform(format!(
                "attachment(s) not delivered: {}",
                failures.join("; ")
            )))
        }
    }

    async fn download_message_image(
        &self,
        _message_id: &str,
        image_key: &str,
    ) -> Result<ContentBlock, ChannelError> {
        let data_url = self.download_photo(image_key).await?;
        Ok(ContentBlock::ImageUrl {
            image_url: data_url.into(),
        })
    }

    async fn send_reaction(
        &self,
        external_chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<Option<String>, ChannelError> {
        let chat_id: i64 = external_chat_id
            .parse()
            .map_err(|e| ChannelError::Platform(format!("invalid chat_id: {e}")))?;
        let msg_id: i32 = message_id
            .parse()
            .map_err(|e| ChannelError::Platform(format!("invalid message_id: {e}")))?;

        self.bot
            .set_message_reaction(
                Recipient::Id(ChatId(chat_id)),
                teloxide_core::types::MessageId(msg_id),
            )
            .reaction(vec![ReactionType::Emoji {
                emoji: emoji.to_string(),
            }])
            .send()
            .await
            .map_err(|e| ChannelError::Platform(format!("set_message_reaction failed: {e}")))?;
        // Telegram reactions carry no removable ID.
        Ok(None)
    }

    async fn send_typing(&self, external_chat_id: &str) -> Result<(), ChannelError> {
        let chat_id: i64 = external_chat_id
            .parse()
            .map_err(|e| ChannelError::Platform(format!("invalid chat_id: {e}")))?;

        self.bot
            .send_chat_action(
                Recipient::Id(ChatId(chat_id)),
                teloxide_core::types::ChatAction::Typing,
            )
            .send()
            .await
            .map_err(|e| ChannelError::Platform(format!("send_chat_action failed: {e}")))?;
        Ok(())
    }
}
