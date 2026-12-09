//! 微信（个人号，走腾讯官方 `iLink` / `ClawBot` 机器人通道）适配器：把
//! [`inbound`](super::inbound)、[`outbound`](super::outbound)、
//! [`media`](super::media) 拼成 `PlatformAdapter`。
//!
//! 与 feishu / telegram 同一契约：只做协议转换与 IO，会话、门禁、投递都在
//! hub。能力边界是这个通道自带的，不是实现省事：
//!
//! - **只能单聊**。bot API 没有群聊，`is_group` 恒为 false，`require_mention`
//!   在私聊下本来也不生效。
//! - **只能被动回**。用户最后一条消息之后 24 小时内、条数有限；超了服务端
//!   回 `ret -2`，客户端无解。cron 主动投递不要指望这条路。
//! - **没有 thread**。`mapping_key` 落到 `from_user_id`，一个用户一个会话；
//!   `reply_in_thread` 语义在这里没有承载物，忽略。
//! - **没有卡片、没有表情回应**（`supports_status_card` 为 false、反应走
//!   默认空实现），运行进度靠 `正在输入` 提示。
//! - **媒体一条消息一个**。说明文字先单独发一条，再发媒体。
//!
//! 入站文本按现有信封格式加一行元数据头（`channels::header`），与 telegram
//! 一致——两个纯文本通道的头不能各写一套。

use std::collections::HashMap;
use std::io::Write as _;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::api::{ApiError, WeixinApi, LONG_POLL_TIMEOUT};
use super::inbound::{self, Inbound};
use super::media::{self, MediaKey};
use super::outbound;
use crate::channels::{ChannelError, ChannelEvent, PlatformAdapter};
use crate::types::ContentBlock;

/// token 失效后多久再试：只能靠人重扫，退避没有意义，但别把日志刷爆。
const STALE_TOKEN_BACKOFF: Duration = Duration::from_mins(5);
/// 连续失败时的退避上限。
const MAX_ERROR_BACKOFF: Duration = Duration::from_secs(30);

pub struct WeixinAdapter {
    api: WeixinApi,
    /// CDN 基址。正式跑固定官方域名，只有测试会改成假 CDN。
    cdn_base: String,
    /// `from_user_id` → 该用户最近一条入站消息的 `context_token`。回复必须
    /// 带回它，否则服务端按「越权发送」拒绝；重启后自然由下一条入站刷新。
    context_tokens: Mutex<HashMap<String, String>>,
    /// 每个用户的 `typing_ticket`（`正在输入` 用，取一次缓存）。
    typing_tickets: Mutex<HashMap<String, String>>,
    raw_subscribers: crate::channels::RawSubscriberState,
}

impl WeixinAdapter {
    pub fn new(
        bot_token: String,
        base_url: Option<&str>,
    ) -> std::result::Result<Self, ChannelError> {
        let api = WeixinApi::new(base_url, Some(bot_token))
            .map_err(|e| ChannelError::Config(e.to_string()))?;
        Ok(Self {
            api,
            cdn_base: media::CDN_BASE.to_string(),
            context_tokens: Mutex::new(HashMap::new()),
            typing_tickets: Mutex::new(HashMap::new()),
            raw_subscribers: crate::channels::RawSubscriberState::default(),
        })
    }

    /// 把下载指向假 CDN（CDN 域名白名单挡住了 127.0.0.1，测试只能从这里进）。
    #[cfg(test)]
    fn with_cdn_base(mut self, base: &str) -> Self {
        self.cdn_base = base.to_string();
        self
    }

    /// 拉一批入站消息。返回 (下一轮游标, 原始消息)。游标为空表示服务端没给
    /// 新的，沿用旧值。
    async fn fetch_updates(
        &self,
        cursor: &str,
        incoming: &mpsc::Sender<ChannelEvent>,
    ) -> std::result::Result<(String, Vec<Inbound>), ApiError> {
        let value = self
            .api
            .post(
                "/ilink/bot/getupdates",
                json!({ "get_updates_buf": cursor }),
                LONG_POLL_TIMEOUT,
            )
            .await?;
        let cursor = value
            .get("get_updates_buf")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // 整批解析不能因为一条坏消息全丢：逐条反序列化，坏的记一条 warn。
        let msgs = match value.get("msgs") {
            Some(Value::Array(items)) => {
                let mut parsed = Vec::with_capacity(items.len());
                for item in items {
                    match serde_json::from_value::<Inbound>(item.clone()) {
                        Ok(m) => parsed.push(m),
                        Err(e) => {
                            warn!(error = %e, "skipping unparsable WeChat message");
                            if self.raw_subscribers.wants_raw()
                                && incoming
                                    .send(ChannelEvent::Raw {
                                        event_type: "msg".to_string(),
                                        payload: item.clone(),
                                    })
                                    .await
                                    .is_err()
                            {
                                warn!("incoming channel closed, dropping raw WeChat message");
                            }
                        }
                    }
                }
                parsed
            }
            _ => Vec::new(),
        };
        Ok((cursor, msgs))
    }

    /// 记下这个用户最新的 `context_token`——回复时要原样带回。
    async fn remember_context(&self, user_id: &str, token: &str) {
        if token.is_empty() {
            return;
        }
        self.context_tokens
            .lock()
            .await
            .insert(user_id.to_string(), token.to_string());
    }

    async fn context_token(&self, user_id: &str) -> Option<String> {
        self.context_tokens.lock().await.get(user_id).cloned()
    }

    /// `正在输入`。纯装饰：拿不到 ticket 或调用失败都静默——这条通道的
    /// 进度提示不能成为失败源。
    async fn typing(&self, user_id: &str) {
        let ticket = {
            let cached = self.typing_tickets.lock().await.get(user_id).cloned();
            match cached {
                Some(t) => Some(t),
                None => {
                    let context = self.context_token(user_id).await.unwrap_or_default();
                    let body = json!({
                        "ilink_user_id": user_id,
                        "context_token": context,
                    });
                    match self
                        .api
                        .post("/ilink/bot/getconfig", body, Duration::from_secs(10))
                        .await
                    {
                        Ok(v) => {
                            let ticket = v
                                .get("typing_ticket")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            if let Some(t) = &ticket {
                                self.typing_tickets
                                    .lock()
                                    .await
                                    .insert(user_id.to_string(), t.clone());
                            }
                            ticket
                        }
                        Err(e) => {
                            debug!(error = %e, "weixin getconfig failed (typing disabled)");
                            None
                        }
                    }
                }
            }
        };
        let Some(ticket) = ticket else { return };
        let body = json!({
            "ilink_user_id": user_id,
            "typing_ticket": ticket,
            "status": 1,
        });
        if let Err(e) = self
            .api
            .post("/ilink/bot/sendtyping", body, Duration::from_secs(10))
            .await
        {
            debug!(error = %e, "weixin sendtyping failed");
        }
    }

    /// 有序退避，可被取消。
    async fn sleep_or_cancel(cancel: &CancellationToken, delay: Duration) {
        tokio::select! {
            () = cancel.cancelled() => {},
            () = tokio::time::sleep(delay) => {},
        }
    }
}

/// 入站媒体 key → `MediaKey`。hub 只存不解释，所以格式不对就是真错误。
fn media_key(raw: &str) -> Result<MediaKey, ChannelError> {
    MediaKey::decode(raw)
        .ok_or_else(|| ChannelError::Platform("媒体引用解析失败（不是本通道发出的 key）".into()))
}

/// 落盘用的独占文件名：同名就加 `-1`、`-2`…，不覆盖已有文件。
fn claim_attachment_path(
    dir: &std::path::Path,
    name: &str,
) -> Result<(std::fs::File, std::path::PathBuf), ChannelError> {
    use std::io::ErrorKind;
    let open = |p: &std::path::Path| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
    };
    let base = std::path::Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "attachment".to_string());
    let candidate = dir.join(&base);
    match open(&candidate) {
        Ok(file) => return Ok((file, candidate)),
        Err(e) if e.kind() != ErrorKind::AlreadyExists => {
            return Err(ChannelError::Platform(format!("file create: {e}")));
        }
        Err(_) => {}
    }
    let stem = std::path::Path::new(&base)
        .file_stem()
        .map_or_else(|| base.clone(), |s| s.to_string_lossy().into_owned());
    let ext = std::path::Path::new(&base)
        .extension()
        .map_or_else(String::new, |s| format!(".{}", s.to_string_lossy()));
    for i in 1..1000 {
        let candidate = dir.join(format!("{stem}-{i}{ext}"));
        match open(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                return Err(ChannelError::Platform(format!("file create: {e}")));
            }
            Err(_) => {}
        }
    }
    Err(ChannelError::Platform(
        "file create: 同名文件太多（试了 1000 个）".into(),
    ))
}

fn platform_err(e: ApiError) -> ChannelError {
    ChannelError::Platform(e.into_kernel().to_string())
}

#[async_trait::async_trait]
impl PlatformAdapter for WeixinAdapter {
    fn set_raw_subscriber_count(&self, count: crate::channels::RawEventCounter) {
        self.raw_subscribers.set(count);
    }

    async fn run_receiver(
        &self,
        incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        info!("starting WeChat (iLink) long-poll receiver");
        // 告诉服务端「客户端在」——失败不致命，只是影响服务端侧的心跳统计。
        let start = self
            .api
            .post(
                "/ilink/bot/msg/notifystart",
                json!({}),
                Duration::from_secs(10),
            )
            .await;
        if let Err(e) = start {
            debug!(error = %e, "weixin notifystart failed");
        }

        let mut cursor = String::new();
        let mut backoff = Duration::from_secs(1);

        loop {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    info!("WeChat receiver cancelled, exiting");
                    break;
                }
                r = self.fetch_updates(&cursor, &incoming) => r,
            };

            match result {
                Ok((next_cursor, msgs)) => {
                    backoff = Duration::from_secs(1);
                    if !next_cursor.is_empty() {
                        cursor = next_cursor;
                    }
                    for raw in msgs {
                        let Some(message) = inbound::to_channel_message(&raw) else {
                            continue;
                        };
                        self.remember_context(&raw.from_user_id, &raw.context_token)
                            .await;
                        if incoming.send(ChannelEvent::Message(message)).await.is_err() {
                            warn!("incoming channel closed, stopping WeChat receiver");
                            return Ok(());
                        }
                    }
                }
                Err(ApiError::StaleToken) => {
                    // 重扫之前这条通道不会好，长时间重试只会刷日志。
                    error!(
                        "微信 bot token 已失效（ret -14）：重新扫码 `yomi channel connect weixin`；\
                         这条通道在重扫前不会收到消息"
                    );
                    Self::sleep_or_cancel(&cancel, STALE_TOKEN_BACKOFF).await;
                }
                Err(e) => {
                    debug!(error = %e, "WeChat getupdates failed, retrying");
                    Self::sleep_or_cancel(&cancel, backoff).await;
                    backoff = (backoff * 2).min(MAX_ERROR_BACKOFF);
                }
            }
        }

        // 收尾同样 best-effort：告诉服务端停止推送，好让它在下次启动时从头来。
        let _ = self
            .api
            .post(
                "/ilink/bot/msg/notifystop",
                json!({}),
                Duration::from_secs(5),
            )
            .await;
        Ok(())
    }

    /// 探活：`notifystart` 只带 `base_info`，不消费消息游标——正适合当
    /// 凭据好坏的判据（`ret -14` 即坏 token）。不能拿 `getupdates` 探活：
    /// 那会推进游标、把消息吃掉。
    async fn await_ready(&self, timeout: Duration) -> bool {
        match tokio::time::timeout(
            timeout,
            self.api
                .post("/ilink/bot/msg/notifystart", json!({}), timeout),
        )
        .await
        {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => {
                debug!(error = %e, "WeChat readiness probe failed");
                false
            }
            Err(_) => {
                debug!("WeChat readiness probe timed out");
                false
            }
        }
    }

    async fn send_message(
        &self,
        external_chat_id: &str,
        blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        let text = crate::channels::blocks_to_text(&blocks);
        if text.trim().is_empty() {
            return Ok(None);
        }
        let context = self.context_token(external_chat_id).await;
        let mut last_id = None;
        for chunk in outbound::chunk_text(&text, outbound::MAX_TEXT_CHARS) {
            if chunk.trim().is_empty() {
                continue;
            }
            match outbound::send_text(&self.api, external_chat_id, &chunk, context.as_deref()).await
            {
                Ok(id) => last_id = id.or(last_id),
                Err(e) => return Err(platform_err(e)),
            }
        }
        Ok(last_id)
    }

    /// 逐个发文件。一条消息只能放一个 item，所以说明文字（caption）先单独
    /// 发一条；某个文件失败不影响后面的，最后把失败的都报出来。
    async fn send_files(
        &self,
        external_chat_id: &str,
        files: &[(&std::path::Path, Option<&str>)],
        _reply_msg_id: Option<&str>,
    ) -> Result<(), ChannelError> {
        let context = self.context_token(external_chat_id).await;
        let mut failures = Vec::new();
        for (path, caption) in files {
            let name = path
                .file_name()
                .map_or_else(|| "file".to_string(), |n| n.to_string_lossy().into_owned());
            if let Some(caption) = caption.filter(|c| !c.trim().is_empty()) {
                if let Err(e) =
                    outbound::send_text(&self.api, external_chat_id, caption, context.as_deref())
                        .await
                {
                    warn!(error = %e, "failed to send WeChat caption");
                }
            }
            match outbound::send_file(&self.api, external_chat_id, path, context.as_deref()).await {
                Ok(_) => {}
                Err(e) => {
                    warn!(error = %e, file = %path.display(), "failed to send WeChat file");
                    failures.push(format!("{name} ({e})"));
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(ChannelError::Platform(format!(
                "附件没发出去：{}",
                failures.join("；")
            )))
        }
    }

    /// 入站图片：`image_key` 是本适配器发的 CDN 引用，下载解密后转成
    /// `ImageUrl` 块（与 telegram 一致，交 data URL 给模型）。
    async fn download_message_image(
        &self,
        _message_id: &str,
        image_key: &str,
    ) -> Result<ContentBlock, ChannelError> {
        let key = media_key(image_key)?;
        let bytes = media::download(&self.cdn_base, &key, media::MAX_MEDIA_BYTES)
            .await
            .map_err(platform_err)?;
        let data_url = crate::utils::image::bytes_to_data_url_async(bytes)
            .await
            .map_err(|e| ChannelError::Platform(format!("图片编码失败: {e}")))?;
        Ok(ContentBlock::ImageUrl {
            image_url: data_url.into(),
        })
    }

    /// 入站文件：下载解密后落到 `dest_dir`，超过 `max_bytes` 一个字节都不写。
    /// 全程在内存里（单媒体上限 25 MiB），省一次临时文件。
    async fn download_message_file(
        &self,
        _message_id: &str,
        file_key: &str,
        name: &str,
        dest_dir: &std::path::Path,
        max_bytes: u64,
    ) -> Result<crate::channels::FileFetch, ChannelError> {
        let key = media_key(file_key)?;
        let bytes = match media::download(&self.cdn_base, &key, max_bytes).await {
            Ok(bytes) => bytes,
            // 超上限不是失败：调用方要知道的是「这个文件没下来」，好让它
            // 在占位后面标注原因。
            Err(ApiError::TooLarge { .. }) => return Ok(crate::channels::FileFetch::Oversize),
            Err(e) => return Err(platform_err(e)),
        };
        if bytes.len() as u64 > max_bytes {
            return Ok(crate::channels::FileFetch::Oversize);
        }
        std::fs::create_dir_all(dest_dir)
            .map_err(|e| ChannelError::Platform(format!("file dir create: {e}")))?;
        let (mut file, path) = claim_attachment_path(dest_dir, name)?;
        if let Err(e) = file.write_all(&bytes) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(ChannelError::Platform(format!("file write: {e}")));
        }
        info!(
            path = %path.display(),
            bytes = bytes.len(),
            "weixin file attachment downloaded"
        );
        Ok(crate::channels::FileFetch::Saved(path))
    }

    async fn send_typing(&self, external_chat_id: &str) -> Result<(), ChannelError> {
        self.typing(external_chat_id).await;
        Ok(())
    }
}

#[cfg(test)]
#[path = "adapter_test.rs"]
mod tests;
