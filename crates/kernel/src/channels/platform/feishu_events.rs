//! Feishu incoming-event pipeline: websocket frames → parsed events.

use crate::types::ContentBlock;
use futures::SinkExt;
use prost::Message as ProstMessage;
use tokio_tungstenite::tungstenite;

use tokio::sync::mpsc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::channels::{
    CardAction, ChannelError, ChannelEvent, ChannelMessage, DocPermissionRequest, PlatformAdapter,
};

pub(crate) const FRAME_TYPE_CONTROL: i32 = 0;

pub(crate) const FRAME_TYPE_DATA: i32 = 1;

pub(crate) const HEADER_TYPE: &str = "type";

pub(crate) const MSG_TYPE_EVENT: &str = "event";

pub(crate) const MSG_TYPE_CARD: &str = "card";

pub(crate) const MSG_TYPE_PING: &str = "ping";

pub(crate) const MSG_TYPE_PONG: &str = "pong";

pub(crate) const PAYLOAD_GZIP: u8 = 1;

pub(crate) const PAYLOAD_PB: u8 = 2;

/// Feishu v2 envelopes carry the verification token in `header.token`;
/// v1 envelopes put it at the top level. Neither belongs on the wire.
fn strip_verification_tokens(payload: &mut serde_json::Value) {
    if let Some(header) = payload.get_mut("header").and_then(|h| h.as_object_mut()) {
        header.remove("token");
    }
    if let Some(obj) = payload.as_object_mut() {
        obj.remove("token");
    }
}

/// Application-level ping cadence; the gateway answers every ping with a pong.
pub(crate) const PING_INTERVAL: std::time::Duration = std::time::Duration::from_mins(1);

/// No inbound frame (pongs included) for this long means a zombie
/// connection (half-open TCP never errors) — reconnect. 2.5× ping interval.
pub(crate) const FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);

// ── Types ────────────────────────────────────────────────────────────

use crate::channels::feishu::{api_err, FeishuAdapter};
use crate::channels::feishu_text::{rewrite_user_mention_keys, strip_bot_mention};

impl FeishuAdapter {
    /// Handle one binary frame. The `write` lock is held only around the
    /// ACK send — parsing (token HTTP, queue send) must not starve pings.
    pub(crate) async fn handle_binary<S>(
        &self,
        data: &[u8],
        incoming: &mpsc::Sender<ChannelEvent>,
        write: &Mutex<S>,
    ) -> Result<(), ChannelError>
    where
        S: futures::Sink<tungstenite::Message, Error = tungstenite::Error> + Unpin,
    {
        if data.is_empty() {
            return Ok(());
        }

        let (body, is_gzip) =
            if data.len() > 1 && (data[0] == PAYLOAD_GZIP || data[0] == PAYLOAD_PB) {
                (&data[1..], data[0] == PAYLOAD_GZIP)
            } else {
                (data, false)
            };

        if is_gzip {
            warn!("gzip protobuf not supported");
            return Ok(());
        }

        let frame = lark_websocket_protobuf::pbbp2::Frame::decode(body)
            .map_err(|e| api_err("protobuf decode", e))?;

        let msg_type = frame
            .headers
            .iter()
            .find(|h| h.key == HEADER_TYPE)
            .map_or("", |h| h.value.as_str());

        match frame.method {
            FRAME_TYPE_CONTROL if msg_type == MSG_TYPE_PONG => {
                debug!("pong received");
            }
            FRAME_TYPE_DATA => {
                let ack = build_ack(&frame);
                write
                    .lock()
                    .await
                    .send(tungstenite::Message::Binary(ack.into()))
                    .await
                    .map_err(|e| api_err("ACK", e))?;

                let Some(ref payload) = frame.payload else {
                    return Ok(());
                };
                let text = String::from_utf8_lossy(payload);
                match msg_type {
                    MSG_TYPE_EVENT => {
                        // 帧已 ACK：解析失败就永久丢事件。原文不整段
                        // 记——卡片回调可容忍走事件帧交付，正文里会是
                        // 用户填的表单值。
                        debug!(bytes = text.len(), "event payload");
                        if let Err(e) = self.parse_event(&text, incoming).await {
                            warn!(error = %e, "event parse failed, event lost");
                        }
                    }
                    MSG_TYPE_CARD => {
                        debug!(bytes = text.len(), "card callback payload");
                        if let Err(e) = self.forward_card_action_str(&text, incoming).await {
                            warn!(error = %e, "card action parse failed, action lost");
                        }
                    }
                    _ => {
                        debug!(msg_type, "ignoring unknown data frame type");
                        if self.wants_raw() {
                            if let Ok(mut payload) =
                                serde_json::from_str::<serde_json::Value>(&text)
                            {
                                strip_verification_tokens(&mut payload);
                                let event_type = payload["header"]["event_type"]
                                    .as_str()
                                    .or_else(|| payload["type"].as_str())
                                    .unwrap_or(msg_type)
                                    .to_string();
                                let _ = incoming
                                    .send(ChannelEvent::Raw {
                                        event_type,
                                        payload,
                                    })
                                    .await;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) async fn handle_text(
        &self,
        text: &str,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<(), ChannelError> {
        let msg: serde_json::Value =
            serde_json::from_str(text).map_err(|e| api_err("JSON parse", e))?;
        match msg["type"].as_str().unwrap_or("") {
            "event" => {
                let _ = self.parse_event_json(&msg, incoming).await;
                Ok(())
            }
            MSG_TYPE_CARD => self.forward_card_action(&msg, incoming).await,
            "ping" | "pong" | "auth_result" => {
                debug!(msg_type = msg["type"].as_str(), "control msg");
                Ok(())
            }
            _ => {
                if self.wants_raw() {
                    let event_type = msg["type"].as_str().unwrap_or("unknown").to_string();
                    let mut payload = msg;
                    strip_verification_tokens(&mut payload);
                    let _ = incoming
                        .send(ChannelEvent::Raw {
                            event_type,
                            payload,
                        })
                        .await;
                }
                Ok(())
            }
        }
    }

    /// Parse event from protobuf payload (JSON string).
    pub(crate) async fn parse_event(
        &self,
        payload: &str,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<Option<String>, ChannelError> {
        let msg: serde_json::Value =
            serde_json::from_str(payload).map_err(|e| api_err("event JSON", e))?;
        self.parse_event_json(&msg, incoming).await
    }

    pub(crate) async fn parse_event_json(
        &self,
        msg: &serde_json::Value,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<Option<String>, ChannelError> {
        // v2.0: header.event_type; v1.x: type
        let event_type = msg["header"]["event_type"]
            .as_str()
            .or_else(|| msg["type"].as_str())
            .unwrap_or("");

        match event_type {
            "im.message.receive_v1" => {} // parsed below
            "drive.file.permission_member_applied_v1" => {
                return Self::forward_doc_permission_event(&msg["event"], incoming).await;
            }
            "drive.notice.comment_add_v1" => {
                return self.forward_doc_comment_event(msg, incoming).await;
            }
            "im.chat.member.bot.added_v1" => {
                Self::forward_bot_added_event(&msg["event"], incoming).await;
                return Ok(None);
            }
            "im.message.reaction.created_v1" => {
                return self.forward_reaction_event(msg, incoming).await;
            }
            // Card callbacks are normally delivered as `card` data frames,
            // but tolerate delivery as a plain event too.
            "card.action.trigger" => {
                self.forward_card_action(msg, incoming).await?;
                return Ok(None);
            }
            _ => {
                debug!(event_type, "ignoring event");
                if self.wants_raw() && !event_type.is_empty() {
                    let mut payload = msg.clone();
                    strip_verification_tokens(&mut payload);
                    if incoming
                        .send(ChannelEvent::Raw {
                            event_type: event_type.to_string(),
                            payload,
                        })
                        .await
                        .is_err()
                    {
                        return Err(api_err("incoming channel closed", ""));
                    }
                }
                return Ok(None);
            }
        }

        let event = &msg["event"];
        let message = &event["message"];
        let sender = &event["sender"];
        let chat_id = message["chat_id"]
            .as_str()
            .ok_or_else(|| api_err("missing chat_id", ""))?;
        let msg_id = message["message_id"]
            .as_str()
            .ok_or_else(|| api_err("missing message_id", ""))?
            .to_string();
        // 首次见到即原子占位，并发重投只有一个实例放行。
        let Some(reservation) = self.dedup.reserve(format!("message:{msg_id}"), None) else {
            info!(chat_id, msg_id, "duplicate event delivery, skipped");
            return Ok(None);
        };
        let user_id = sender["sender_id"]["open_id"].as_str().unwrap_or("unknown");
        let content_str = message["content"]
            .as_str()
            .ok_or_else(|| api_err("missing content", ""))?;
        let msg_type = message["message_type"].as_str().unwrap_or("");
        let content_json: serde_json::Value = match serde_json::from_str(content_str) {
            Ok(v) => v,
            // merge_forward event content is a fixed plain string
            // ("Merged and Forwarded Message"), not JSON; the real body
            // is fetched below. Other types keep failing hard on
            // corrupt content.
            Err(_) if msg_type == "merge_forward" => serde_json::Value::Null,
            Err(e) => return Err(api_err("content JSON", e)),
        };
        // Rich-text (post) content has no top-level `text` — its body lives
        // in per-locale paragraphs; images ride along as `img` runs there
        // or as the whole body of an `image` message.
        // Interactive (card) messages: the event content is only a legacy
        // placeholder, never the real card body — the text is fetched later
        // via `fetch_message` (with `card_msg_content_type`), but only after
        // the mention gate so group cards that don't @ the bot stay ignored.
        let is_card = msg_type == "interactive";
        // merge_forward events also carry only the fixed placeholder — the
        // sub-messages are fetched below like cards, but WITHOUT the
        // adapter-side mention gate: hub policy (incl. watch mirroring)
        // applies to it like any normal message.
        let is_merge_forward = msg_type == "merge_forward";
        let (text, image_keys) = match msg_type {
            "text" => (
                content_json["text"].as_str().unwrap_or("").to_string(),
                Vec::new(),
            ),
            "post" => (
                Self::extract_post_text(&content_json, message["mentions"].as_array()),
                Self::extract_post_image_keys(&content_json),
            ),
            "image" => (
                String::new(),
                content_json["image_key"]
                    .as_str()
                    .map(|k| vec![k.to_string()])
                    .unwrap_or_default(),
            ),
            // Stickers carry their key inline so the agent can echo the
            // same sticker back (lark send needs the file_key).
            "sticker" => (
                content_json["file_key"]
                    .as_str()
                    .map_or_else(|| "[sticker]".to_string(), |k| format!("[sticker: {k}]")),
                Vec::new(),
            ),
            // Attachments keep their key inline so the agent can download
            // the body itself (lark im dl with the header's msg_id).
            "file" | "audio" | "media" => (
                Self::attachment_placeholder(msg_type, &content_json),
                Vec::new(),
            ),
            _ => (String::new(), Vec::new()),
        };
        // Cards and merge_forwards defer their content to the fetch below,
        // so they are exempt from the empty-content drop here.
        if !is_card && !is_merge_forward && text.is_empty() && image_keys.is_empty() {
            debug!(chat_id, msg_type, "ignoring message without usable content");
            return Ok(None);
        }

        let thread_id = message["thread_id"].as_str().map(|s| s.to_string());
        let root_id = message["root_id"].as_str().map(|s| s.to_string());
        let parent_id = message["parent_id"].as_str().map(|s| s.to_string());

        let ts = Self::parse_feishu_timestamp(&message["create_time"]);

        let token = self.get_token().await?;
        let bot_open_id = self.ensure_bot_open_id(&token).await;

        let chat_type = message["chat_type"].as_str().unwrap_or("");
        let is_mention = if chat_type == "p2p" {
            true
        } else if let Some(ref bot_id) = bot_open_id {
            message["mentions"].as_array().is_some_and(|a| {
                a.iter()
                    .any(|m| m["id"]["open_id"].as_str() == Some(bot_id))
            })
        } else {
            false
        };

        // Card messages follow mention semantics: p2p always, group only when
        // the bot is @'d. Fetch the real body (best-effort); on failure fall
        // back to the `[interactive]` placeholder but still trigger — never
        // silently swallow like before.
        // merge_forward: same fetch-and-degrade shape, but no mention gate —
        // the expansion also carries any sub-message image keys along.
        let (text, image_keys) = if is_card {
            if !is_mention {
                debug!(chat_id, msg_id, "ignoring group card without bot mention");
                return Ok(None);
            }
            let t = match self.fetch_message(&msg_id).await {
                Ok(Some(h)) if !h.text.is_empty() => h.text,
                Ok(_) => {
                    debug!(
                        chat_id,
                        msg_id, "card body empty on fetch, using placeholder"
                    );
                    "[interactive]".to_string()
                }
                Err(e) => {
                    warn!(chat_id, msg_id, error = %e, "card fetch failed, using placeholder");
                    "[interactive]".to_string()
                }
            };
            (t, image_keys)
        } else if is_merge_forward {
            match self.fetch_message(&msg_id).await {
                Ok(Some(h)) if !h.text.is_empty() => (h.text, h.image_keys),
                Ok(_) => {
                    debug!(
                        chat_id,
                        msg_id, "merge_forward body empty on fetch, using placeholder"
                    );
                    ("[merge_forward]".to_string(), image_keys)
                }
                Err(e) => {
                    warn!(chat_id, msg_id, error = %e, "merge_forward fetch failed, using placeholder");
                    ("[merge_forward]".to_string(), image_keys)
                }
            }
        } else {
            (text, image_keys)
        };

        let sender_name = self.display_name(user_id).await;
        let header = crate::channels::header::metadata_header(
            &ts,
            crate::channels::header::HeaderSender::User {
                name: sender_name.as_deref(),
                id: user_id,
            },
            chat_id,
            &msg_id,
            thread_id.as_deref(),
            root_id.as_deref(),
            "feishu",
        );
        // 入站 mention 占位符（`@_user_N`）统一落成中性契约
        // `<@open_id>名字`：content 用全量改写（含 bot 自己的 key——
        // agent 看得见自己被 @）；raw_text 先剥 bot key（闸与命令解析
        // 的既有语义）再改写其余。
        let readable_text = rewrite_user_mention_keys(&text, message["mentions"].as_array());
        let formatted = if readable_text.is_empty() {
            header
        } else {
            format!("{header}\n{readable_text}")
        };

        info!(
            chat_id,
            msg_id,
            user_id,
            is_mention,
            thread_id = thread_id.as_deref().unwrap_or(""),
            root_id = root_id.as_deref().unwrap_or(""),
            text,
            image_count = image_keys.len(),
            "Feishu message"
        );

        let raw_text = {
            let stripped = strip_bot_mention(
                &text,
                message["mentions"].as_array(),
                bot_open_id.as_deref(),
            );
            rewrite_user_mention_keys(&stripped, message["mentions"].as_array())
        };

        // Images are NOT downloaded here — keys travel with the message
        // for post-gate download (see `ChannelMessage::image_keys`).
        let channel_msg = ChannelMessage {
            external_chat_id: chat_id.to_string(),
            external_user_id: user_id.to_string(),
            external_message_id: Some(msg_id.clone()),
            is_mention,
            raw_text: Some(raw_text),
            content: vec![ContentBlock::Text { text: formatted }],
            image_keys,
            thread_id,
            root_id,
            parent_id,
            is_group: chat_type == "group",
            create_time: message["create_time"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok()),
            doc_comment: None,
        };

        if incoming
            .send(ChannelEvent::Message(channel_msg))
            .await
            .is_err()
        {
            return Err(ChannelError::Platform("incoming closed".to_string()));
        }

        reservation.commit();

        Ok(Some(msg_id))
    }

    /// Parse a `drive.notice.comment_add_v1` event and forward it as a
    /// [`ChannelEvent::DocCommentAdded`]. Ids only — the comment content is
    /// fetched by the hub post-policy (deferred, like image keys). The only
    /// adapter-side filter beyond dedup is the self-authored check (the
    /// bot's own comment replies must not retrigger it); it needs the bot
    /// identity, which is adapter domain knowledge, and only costs the
    /// (cached) bot-info call for mention events — non-mention events are
    /// forwarded untouched and filtered by the hub's policy instead.
    pub(crate) async fn forward_doc_comment_event(
        &self,
        msg: &serde_json::Value,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<Option<String>, ChannelError> {
        let event = &msg["event"];
        let meta = &event["notice_meta"];
        let comment_id = event["comment_id"].as_str().unwrap_or_default();
        let reply_id = event["reply_id"].as_str().unwrap_or_default();
        // 原子占位去重，失败或忽略时不保留占位。
        let dedup_key = format!("doc_comment:{comment_id}:{reply_id}");
        let Some(reservation) = self.dedup.reserve(dedup_key, None) else {
            info!(
                comment_id,
                reply_id, "duplicate comment event delivery, skipped"
            );
            return Ok(None);
        };
        let commenter = meta["from_user_id"]["open_id"].as_str().unwrap_or_default();
        let file_token = meta["file_token"].as_str().unwrap_or_default();
        let file_type = meta["file_type"].as_str().unwrap_or_default();
        if comment_id.is_empty() || commenter.is_empty() || file_token.is_empty() {
            warn!(payload = %msg, "comment event missing ids, ignored");
            return Ok(None);
        }
        let is_mentioned = event["is_mentioned"].as_bool().unwrap_or(false);
        if is_mentioned {
            let token = self.get_token().await?;
            if let Some(bot_id) = self.ensure_bot_open_id(&token).await {
                if bot_id == commenter {
                    debug!(comment_id, "self-authored comment event, skipped");
                    return Ok(None);
                }
            }
        }
        let notice = crate::channels::DocCommentNotice {
            file_token: file_token.to_string(),
            file_type: file_type.to_string(),
            comment_id: comment_id.to_string(),
            reply_id: if reply_id.is_empty() {
                None
            } else {
                Some(reply_id.to_string())
            },
            commenter_open_id: commenter.to_string(),
            is_mentioned,
            notice_type: meta["notice_type"].as_str().unwrap_or_default().to_string(),
            create_time: msg["header"]["create_time"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok()),
        };
        info!(
            comment_id,
            reply_id, commenter, is_mentioned, file_type, "Feishu doc comment event"
        );
        if incoming
            .send(ChannelEvent::DocCommentAdded(notice))
            .await
            .is_err()
        {
            return Err(ChannelError::Platform("incoming closed".to_string()));
        }
        reservation.commit();
        Ok(None)
    }

    /// Parse an `im.message.reaction.created_v1` event and forward it as
    /// a [`ChannelEvent::MessageReaction`]. Ids only — the target
    /// message's chat/thread is resolved by the hub post-filter (same
    /// deferred pattern as doc comments). The bot's own reactions
    /// (`operator_type = "app"`: every ack/queue/settle it adds) are
    /// dropped here unconditionally — they are pure echo, half the
    /// traffic. Reaction removals (`deleted_v1`) are not subscribed.
    pub(crate) async fn forward_reaction_event(
        &self,
        msg: &serde_json::Value,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<Option<String>, ChannelError> {
        let event = &msg["event"];
        // 优先事件 id，缺失时用 reaction 自然键。
        let dedup_key = match msg["header"]["event_id"].as_str() {
            Some(event_id) if !event_id.is_empty() => format!("reaction:{event_id}"),
            _ => format!(
                "reaction:{}:{}:{}",
                event["message_id"].as_str().unwrap_or_default(),
                event["user_id"]["open_id"].as_str().unwrap_or_default(),
                event["action_time"].as_str().unwrap_or_default()
            ),
        };
        let Some(reservation) = self.dedup.reserve(dedup_key.clone(), None) else {
            info!(dedup_key, "duplicate reaction event delivery, skipped");
            return Ok(None);
        };
        if event["operator_type"].as_str() != Some("user") {
            debug!(
                operator_type = event["operator_type"].as_str().unwrap_or(""),
                "reaction event ignored (not a user reaction)"
            );
            return Ok(None);
        }
        let message_id = event["message_id"].as_str().unwrap_or_default();
        let emoji_type = event["reaction_type"]["emoji_type"]
            .as_str()
            .unwrap_or_default();
        let operator = event["user_id"]["open_id"].as_str().unwrap_or_default();
        if message_id.is_empty() || emoji_type.is_empty() || operator.is_empty() {
            warn!(payload = %msg, "reaction event missing ids, ignored");
            return Ok(None);
        }
        let notice = crate::channels::ReactionNotice {
            message_id: message_id.to_string(),
            emoji_type: emoji_type.to_string(),
            operator_open_id: operator.to_string(),
            action_time: event["action_time"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok()),
        };
        info!(
            message_id,
            emoji_type, operator, "Feishu message reaction event"
        );
        if incoming
            .send(ChannelEvent::MessageReaction(notice))
            .await
            .is_err()
        {
            return Err(ChannelError::Platform("incoming closed".to_string()));
        }
        reservation.commit();
        Ok(None)
    }

    /// `im.chat.member.bot.added_v1`: the bot joined a chat — forward the
    /// chat id for the one-shot welcome card. Ids only; the card needs
    /// nothing else.
    async fn forward_bot_added_event(
        event: &serde_json::Value,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) {
        let chat_id = event["chat_id"].as_str().unwrap_or_default();
        if chat_id.is_empty() {
            warn!("bot-added event missing chat_id");
            return;
        }
        let _ = incoming
            .send(ChannelEvent::BotAddedToChat {
                chat_id: chat_id.to_string(),
            })
            .await;
    }

    /// Parse a `drive.file.permission_member_applied_v1` event and forward
    /// it as a [`ChannelEvent::DocPermissionApplied`]. The applicant can be
    /// any mix of users / chats / departments; all three lists ride along.
    pub(crate) async fn forward_doc_permission_event(
        event: &serde_json::Value,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<Option<String>, ChannelError> {
        let open_ids = |key: &str| {
            event[key]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m["open_id"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let id_strings = |key: &str| {
            event[key]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let req = DocPermissionRequest {
            file_token: event["file_token"].as_str().unwrap_or_default().to_string(),
            file_type: event["file_type"].as_str().unwrap_or_default().to_string(),
            permission: event["permission"].as_str().unwrap_or_default().to_string(),
            remark: event["application_remark"].as_str().map(str::to_string),
            applicant_users: open_ids("application_user_list"),
            applicant_chats: id_strings("application_chat_list"),
            applicant_departments: id_strings("application_department_list"),
        };
        if req.file_token.is_empty() {
            warn!("doc permission event missing file_token, ignored");
            return Ok(None);
        }
        info!(
            file_token = %req.file_token,
            file_type = %req.file_type,
            permission = %req.permission,
            users = req.applicant_users.len(),
            chats = req.applicant_chats.len(),
            departments = req.applicant_departments.len(),
            "doc permission applied"
        );
        if incoming
            .send(ChannelEvent::DocPermissionApplied(req))
            .await
            .is_err()
        {
            return Err(ChannelError::Platform("incoming closed".to_string()));
        }
        Ok(None)
    }

    /// 解析 `card` 帧里的 `card.action.trigger` 回调（JSON 字符串）。
    pub(crate) async fn forward_card_action_str(
        &self,
        payload: &str,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<(), ChannelError> {
        let msg: serde_json::Value =
            serde_json::from_str(payload).map_err(|e| api_err("card action JSON", e))?;
        self.forward_card_action(&msg, incoming).await
    }

    /// 转发卡片回调为 [`ChannelEvent::CardAction`]。
    /// 兼容 v2 信封与裸回调体；`action` 原文进 `inputs`，`value` 保留
    /// 静态按钮值与 legacy `option`/`checked` 折叠。
    pub(crate) async fn forward_card_action(
        &self,
        payload: &serde_json::Value,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> Result<(), ChannelError> {
        let body = if payload["event"].is_object() {
            &payload["event"]
        } else {
            payload
        };
        let raw = &body["action"];
        // Legacy fold: select/checker report the chosen state NEXT TO
        // the static button value (`option` = chosen option value,
        // `checked` = post-click state). Built-in cards read
        // `value.option` (cards/settings.rs), so the fold stays — but
        // user input is never folded in beyond these two: the raw
        // object is passed through as `inputs` instead.
        let mut value = raw["value"].clone();
        if value.is_object() {
            if let Some(opt) = raw["option"].as_str() {
                value["option"] = serde_json::json!(opt);
            }
            if let Some(checked) = raw["checked"].as_bool() {
                value["checked"] = serde_json::json!(checked);
            }
        }
        let action = CardAction {
            operator_open_id: body["operator"]["open_id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            operator_union_id: body["operator"]["union_id"].as_str().map(str::to_string),
            chat_id: body["context"]["open_chat_id"].as_str().map(str::to_string),
            message_id: body["context"]["open_message_id"]
                .as_str()
                .map(str::to_string),
            token: body["token"].as_str().map(str::to_string),
            value,
            inputs: raw.is_object().then(|| raw.clone()),
        };
        if action.operator_open_id.is_empty() || action.value.is_null() {
            // 不带回调原文：表单值可能装着用户填的凭证（密码框），
            // 这里曾经把整个 payload 打进 WARN 日志。
            warn!(
                chat_id = ?action.chat_id,
                message_id = ?action.message_id,
                inputs = ?action.inputs.as_ref().map(crate::channels::input_keys),
                "card action missing operator or value, ignored"
            );
            return Ok(());
        }
        let (dedup_key, ttl) = card_dedup_key(payload, body, &action);
        let Some(reservation) = self.dedup.reserve(dedup_key, ttl) else {
            info!(
                message_id = ?action.message_id,
                "duplicate card action delivery, skipped"
            );
            return Ok(());
        };
        info!(
            operator = %action.operator_open_id,
            action = action.value["action"].as_str().unwrap_or_default(),
            inputs = ?action.inputs.as_ref().map(crate::channels::input_keys),
            "card action received"
        );
        if incoming
            .send(ChannelEvent::CardAction(action))
            .await
            .is_err()
        {
            return Err(ChannelError::Platform("incoming closed".to_string()));
        }
        reservation.commit();
        Ok(())
    }
}

const CARD_FALLBACK_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// 卡片去重键：`event_id` 优先，缺失走短窗口。
pub(crate) fn card_dedup_key(
    payload: &serde_json::Value,
    body: &serde_json::Value,
    action: &CardAction,
) -> (String, Option<std::time::Duration>) {
    if let Some(event_id) = payload["header"]["event_id"]
        .as_str()
        .filter(|id| !id.is_empty())
    {
        return (format!("card_event:{event_id}"), None);
    }
    // token 是改卡凭证，非每次点击的唯一 id。
    // 缺 event_id 时按 (消息 id, 操作者 id, action) 去重 5 秒。
    // 局限：无 event_id 时，5 秒内相同点击只放行一次。
    let material = serde_json::json!([
        action.message_id.as_deref(),
        action.operator_open_id.as_str(),
        &body["action"],
    ]);
    // 哈希定长，且不在缓存键里明文保存表单值。
    let digest = blake3::hash(material.to_string().as_bytes()).to_hex();
    (format!("card_fallback:{digest}"), Some(CARD_FALLBACK_TTL))
}

pub(crate) fn build_ping(service_id: i32) -> Vec<u8> {
    let frame = lark_websocket_protobuf::pbbp2::Frame {
        seq_id: 0,
        log_id: 0,
        service: service_id,
        method: FRAME_TYPE_CONTROL,
        headers: vec![lark_websocket_protobuf::pbbp2::Header {
            key: HEADER_TYPE.to_string(),
            value: MSG_TYPE_PING.to_string(),
        }],
        payload_encoding: None,
        payload_type: None,
        payload: None,
        log_id_new: None,
    };
    let mut buf = Vec::new();
    frame.encode(&mut buf).expect("protobuf encode");
    buf
}

pub(crate) fn build_ack(original: &lark_websocket_protobuf::pbbp2::Frame) -> Vec<u8> {
    let mut ack = original.clone();
    ack.payload = Some(r#"{"code":200}"#.as_bytes().to_vec());
    let mut buf = Vec::new();
    ack.encode(&mut buf).expect("protobuf encode");
    buf
}

// ── Small helpers ──────────────────────────────────────────────────
