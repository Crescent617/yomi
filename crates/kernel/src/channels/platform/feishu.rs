//! Feishu channel adapter: websocket event intake + REST API client.
//!
//! ## Card design rules
//!
//! Verified against real clients (Android dark mode included); every card
//! rendered for this platform must follow them:
//!
//! - **Buttons**: always `size: "small"`; bordered type for real actions
//!   (`default`/`primary`/`danger`), `text` type only for inline row
//!   actions — on Android dark mode it renders as plain text, not a link.
//! - **Copy**: English everywhere. Acks: ✅ success / ⏹ stopped /
//!   🧹 cleared / ⚠️ refused.
//! - **Trace arrows**: `↑` prompt sent, `↓` completion received
//!   (user-centric, speedtest-style).
//! - **Panel titles**: `text_size: "notation"` for stats lines; small is
//!   enough, don't add grey.
//! - **Stateful widgets need a stable `element_id`**: the client tracks
//!   per-widget chosen state by it, and auto-assigned ids shift on every
//!   patch — without one the visible selection drifts to a wrong option
//!   and callbacks may be skipped ("no change"). Applies to
//!   `select_static`/`checker` & friends; buttons are stateless and
//!   don't care. Wide widgets (selects) also need a `weighted` column —
//!   `auto` works for narrow content (emoji buttons, short labels) but a
//!   wide auto column gets squeezed invisible in the thread side panel.
//! - **Read-back caveat**: the message GET API strips button `behaviors`
//!   and `text_size` — verify those by rendering and real clicks only.

use crate::types::ContentBlock;
use futures::{SinkExt, StreamExt};
use lru::LruCache;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use std::num::NonZeroUsize;
use tokio_tungstenite::tungstenite;

use tokio::sync::mpsc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::channels::feishu_events::{build_ping, FRAME_TIMEOUT, PING_INTERVAL};
use crate::channels::{
    ChannelError, ChannelEvent, DocPermissionRequest, PlatformAdapter, MAX_RETRY_DELAY,
};

const FEISHU_BASE_URL: &str = "https://open.feishu.cn";

/// Platform upload caps: images 10MB, files 30MB; empty uploads are also
/// rejected. All violations surface as Feishu's generic API error 234001,
/// so the adapter fails fast with a precise reason instead.
const IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;

const FILE_MAX_BYTES: usize = 30 * 1024 * 1024;

const RECEIVE_ID_TYPE: &str = "chat_id";

/// Platform error: whole-document comments take no thread replies — the
/// adapter falls back to posting a new whole comment instead.
const WHOLE_COMMENT_NO_REPLY: i64 = 1_069_302;

#[derive(Debug, Clone, Deserialize)]
struct TokenResp {
    code: i32,
    msg: String,
    tenant_access_token: Option<String>,
    expire: Option<i64>,
}

pub(crate) struct TokenCache {
    token: String,
    expires_at: std::time::Instant,
}

/// 去重表容量上限：覆盖重投窗口且内存有界。
const DEDUP_CAP: NonZeroUsize = NonZeroUsize::new(4096).unwrap();

/// Cap for the thread-root cache (`thread_id` → root message id). Threads
/// are few and long-lived; a miss just costs one API re-fetch.
const THREAD_ROOT_CAP: NonZeroUsize = DEDUP_CAP;

/// Cap for the user display-name cache (`open_id` → name). Users are
/// few and long-lived; a miss just costs one contact API re-fetch.
const USER_NAME_CAP: NonZeroUsize = DEDUP_CAP;

/// Excerpt length cap (chars) for a reaction target's body — enough for
/// the agent to recognize which message earned the reaction without
/// re-fetching; the full text is one `msg_id` away via the lark skill.
const REACTION_EXCERPT_CAP: usize = 200;

#[derive(Clone, Copy)]
struct DedupEntry {
    token: u64,
    expires_at: Option<std::time::Instant>,
}

/// 入站事件去重表，由同一通道实例的蓝绿 adapter 共享。
pub(crate) struct FeishuDedup {
    entries: std::sync::Mutex<LruCache<String, DedupEntry>>,
    next_token: std::sync::atomic::AtomicU64,
}

/// 未提交占位守卫：提前返回或失败时撤回本次占位。
pub(crate) struct DedupReservation<'a> {
    dedup: &'a FeishuDedup,
    key: Option<String>,
    token: u64,
}

impl DedupReservation<'_> {
    pub(crate) fn commit(mut self) {
        self.key = None;
    }
}

impl Drop for DedupReservation<'_> {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let mut entries = self.dedup.entries.lock().unwrap();
        if entries
            .peek(&key)
            .is_some_and(|entry| entry.token == self.token)
        {
            entries.pop(&key);
        }
    }
}

impl FeishuDedup {
    pub(crate) fn new() -> Self {
        Self::with_capacity(DEDUP_CAP)
    }

    fn with_capacity(cap: NonZeroUsize) -> Self {
        Self {
            entries: std::sync::Mutex::new(LruCache::new(cap)),
            next_token: std::sync::atomic::AtomicU64::new(1),
        }
    }

    pub(crate) fn reserve(
        &self,
        key: String,
        ttl: Option<std::time::Duration>,
    ) -> Option<DedupReservation<'_>> {
        self.reserve_at(key, ttl, std::time::Instant::now())
    }

    fn reserve_at(
        &self,
        key: String,
        ttl: Option<std::time::Duration>,
        now: std::time::Instant,
    ) -> Option<DedupReservation<'_>> {
        // 锁内原子检查并占位，临界区不跨 await。
        let mut entries = self.entries.lock().unwrap();
        if let Some(existing) = entries.get(&key).copied() {
            let live = existing.expires_at.is_none_or(|expires| expires > now);
            if live {
                return None;
            }
        }
        let token = self
            .next_token
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let expires_at = ttl.map(|duration| now + duration);
        entries.put(key.clone(), DedupEntry { token, expires_at });
        drop(entries);
        Some(DedupReservation {
            dedup: self,
            key: Some(key),
            token,
        })
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }
}

// ── Adapter ─────────────────────────────────────────────────────────

pub struct FeishuAdapter {
    app_id: String,
    app_secret: String,
    client: Client,
    base_url: String,
    token_cache: Mutex<Option<TokenCache>>, // tenant_access_token 内存缓存（2h 有效期）
    bot_open_id: tokio::sync::Mutex<Option<String>>,
    /// 入站去重表：同名蓝绿实例共享。
    pub(crate) dedup: std::sync::Arc<FeishuDedup>,
    /// Thread id → root message id, filled by `thread_root_id`. Memory
    /// only: a cold cache after restart costs one refetch per thread.
    thread_roots: tokio::sync::Mutex<LruCache<String, String>>,
    /// `open_id` → (`fetched_at`, display name), filled by `display_name`.
    /// Positive entries never expire (names change rarely; a restart or
    /// LRU eviction refreshes); negative ones (no contact permission,
    /// bot sender, transient failure — the `fetch_user_name` shape
    /// can't tell them apart) expire after an hour so a recovered API
    /// self-heals. Memory only: a cold cache after restart costs one
    /// contact call per user.
    user_names: tokio::sync::Mutex<LruCache<String, (std::time::Instant, Option<String>)>>,
    /// 蓝绿探活信号：receiver 首次「`ws_endpoint` + `connect_wss`」的结果
    /// （true=连上，false=明确失败——仅鉴权/凭据类；瞬时错误不锁存，
    /// 由探活超时兜底）。只记第一次——后续重连成败不改判。
    /// 凭据错误在 receiver 的重试循环里永不上浮，这是 reconcile 重建
    /// 探活（`await_ready`）唯一的诚实判据。
    ready: tokio::sync::watch::Sender<Option<bool>>,
    /// WS raw 订阅计数（hub 注入）；> 0 时才把未识别事件透传为 `Raw`。
    raw_subscribers: crate::channels::RawSubscriberState,
}

pub(crate) fn cached_token(cache: Option<&TokenCache>) -> Option<String> {
    cache.and_then(|c| {
        if std::time::Instant::now() < c.expires_at {
            Some(c.token.clone())
        } else {
            None
        }
    })
}

pub(crate) fn api_err(action: &str, e: impl std::fmt::Display) -> ChannelError {
    let e = format!("{e}");
    if e.is_empty() {
        ChannelError::Platform(action.to_string())
    } else {
        ChannelError::Platform(format!("{action}: {e}"))
    }
}

/// Extract `data.<key>` as an owned string from a Feishu API response.
pub(crate) fn resp_data_str(resp: &serde_json::Value, key: &str) -> Option<String> {
    resp["data"][key].as_str().map(str::to_string)
}

pub(crate) fn check_api_resp(resp: serde_json::Value) -> Result<serde_json::Value, ChannelError> {
    let code = resp["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        return Err(ChannelError::Platform(format!(
            "API error {code}: {}",
            resp["msg"].as_str().unwrap_or("unknown")
        )));
    }
    Ok(resp)
}

/// ws endpoint 已知的瞬时业务码（HTTP 200 + 业务码形态）：
/// `99_991_400` = request trigger frequency limit（平台限流）。
const TRANSIENT_WS_CODES: &[i64] = &[99_991_400];

/// `ws_endpoint` 失败的可重试性：决定 receiver 是否把这次失败锁存为
/// 探活「明确失败」（`note_ready(false)`）。瞬时错误（网络抖动、5xx）
/// 锁存会让 `await_ready` 立刻判死，而 receiver 的退避重试本可成功——
/// 只有明确的鉴权/业务拒绝才锁存，其余交给探活超时兜底。
#[derive(Debug)]
struct WsEndpointError {
    error: ChannelError,
    /// true = 可重试（网络错误 / HTTP 5xx / 响应体解析失败）；
    /// false = 明确失败（HTTP 4xx / 业务码非 0，多为凭据问题）。
    transient: bool,
}

impl std::fmt::Display for WsEndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl WsEndpointError {
    fn transient(error: ChannelError) -> Self {
        Self {
            error,
            transient: true,
        }
    }

    fn fatal(error: ChannelError) -> Self {
        Self {
            error,
            transient: false,
        }
    }
}

impl FeishuAdapter {
    pub fn new(app_id: String, app_secret: String) -> Self {
        Self {
            app_id,
            app_secret,
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("reqwest client build"),
            base_url: FEISHU_BASE_URL.to_string(),
            token_cache: Mutex::new(None),
            bot_open_id: tokio::sync::Mutex::new(None),
            dedup: std::sync::Arc::new(FeishuDedup::new()),
            thread_roots: tokio::sync::Mutex::new(LruCache::new(THREAD_ROOT_CAP)),
            user_names: tokio::sync::Mutex::new(LruCache::new(USER_NAME_CAP)),
            ready: tokio::sync::watch::channel(None).0,
            raw_subscribers: crate::channels::RawSubscriberState::default(),
        }
    }

    pub(crate) fn with_dedup(mut self, dedup: std::sync::Arc<FeishuDedup>) -> Self {
        self.dedup = dedup;
        self
    }

    pub(crate) fn wants_raw(&self) -> bool {
        self.raw_subscribers.wants_raw()
    }

    /// 落首次探活结果（set-once：只记第一次，后续重连不改判）。
    /// 只被「连上」与「明确失败（鉴权/凭据类）」调用——瞬时错误
    /// 不落槽，否则一次 5xx/网络抖动就让 `await_ready` 误判死刑。
    fn note_ready(&self, ok: bool) {
        self.ready.send_if_modified(|slot| {
            if slot.is_none() {
                *slot = Some(ok);
                true
            } else {
                false
            }
        });
    }

    /// Point the adapter at a different API base URL (tests only).
    #[cfg(test)]
    fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    pub(crate) async fn ensure_bot_open_id(&self, token: &str) -> Option<String> {
        // Fast path: check cache.
        {
            let guard = self.bot_open_id.lock().await;
            if let Some(ref id) = *guard {
                return Some(id.clone());
            }
        }

        // Slow path: fetch from API (no lock held).
        let resp = self
            .client
            .get(format!("{}/open-apis/bot/v3/info", self.base_url))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .ok()?;
        let json: serde_json::Value = resp.json().await.ok()?;
        let open_id = json["bot"]["open_id"].as_str().map(|s| s.to_string());

        // Store in cache.
        let mut guard = self.bot_open_id.lock().await;
        guard.clone_from(&open_id);
        open_id
    }

    // ── Token ────────────────────────────────────────────────────────

    pub(crate) async fn get_token(&self) -> Result<String, ChannelError> {
        // Try cache first.
        {
            let cache = self.token_cache.lock().await;
            if let Some(t) = cached_token(cache.as_ref()) {
                return Ok(t);
            }
        }

        // Fetch new token.
        let resp: TokenResp = self
            .client
            .post(format!(
                "{}/open-apis/auth/v3/tenant_access_token/internal",
                self.base_url
            ))
            .json(&json!({ "app_id": self.app_id, "app_secret": self.app_secret }))
            .send()
            .await
            .map_err(|e| api_err("token request", e))?
            .json()
            .await
            .map_err(|e| api_err("token parse", e))?;

        if resp.code != 0 {
            return Err(ChannelError::Platform(format!(
                "token API error: {} - {}",
                resp.code, resp.msg
            )));
        }

        let token = resp
            .tenant_access_token
            .ok_or_else(|| api_err("no token", ""))?;
        let expires = std::time::Instant::now()
            + std::time::Duration::from_secs(resp.expire.unwrap_or(7200) as u64 * 9 / 10);

        // Double-check: another task may have refreshed while we were fetching.
        let mut cache = self.token_cache.lock().await;
        if let Some(t) = cached_token(cache.as_ref()) {
            return Ok(t);
        }
        *cache = Some(TokenCache {
            token: token.clone(),
            expires_at: expires,
        });
        Ok(token)
    }

    // ── HTTP helpers ─────────────────────────────────────────────────

    async fn api_post(
        &self,
        token: &str,
        url: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, ChannelError> {
        self.api_json(self.client.post(url), token, body).await
    }

    async fn api_patch(
        &self,
        token: &str,
        url: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, ChannelError> {
        self.api_json(self.client.patch(url), token, body).await
    }

    async fn update_card_with_timeout(
        &self,
        message_id: &str,
        card_json: &str,
        timeout: std::time::Duration,
    ) -> Result<(), ChannelError> {
        // Token fetch rides inside the same budget: an expired-token hang
        // on the auth endpoint must not outlive the PATCH budget either.
        tokio::time::timeout(timeout, async {
            let token = self.get_token().await?;
            self.api_patch(
                &token,
                &format!("{}/open-apis/im/v1/messages/{message_id}", self.base_url),
                json!({ "content": card_json }),
            )
            .await
        })
        .await
        .map_err(|_| ChannelError::Platform("card update timed out".into()))??;
        Ok(())
    }

    async fn api_get(
        &self,
        token: &str,
        url: &str,
        query: &[(&str, String)],
    ) -> Result<serde_json::Value, ChannelError> {
        let resp = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .query(query)
            .send()
            .await
            .map_err(|e| api_err("API request", e))?
            .json::<serde_json::Value>()
            .await
            .map_err(|e| api_err("API parse", e))?;
        check_api_resp(resp)
    }

    async fn api_delete(&self, token: &str, url: &str) -> Result<serde_json::Value, ChannelError> {
        let resp = self
            .client
            .delete(url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| api_err("API request", e))?
            .json::<serde_json::Value>()
            .await
            .map_err(|e| api_err("API parse", e))?;
        check_api_resp(resp)
    }

    async fn api_json(
        &self,
        builder: reqwest::RequestBuilder,
        token: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, ChannelError> {
        let resp = builder
            .header("Authorization", format!("Bearer {token}"))
            .json(&body)
            .send()
            .await
            .map_err(|e| api_err("API request", e))?
            .json::<serde_json::Value>()
            .await
            .map_err(|e| api_err("API parse", e))?;

        check_api_resp(resp)
    }

    async fn upload(
        &self,
        token: &str,
        url: &str,
        form: reqwest::multipart::Form,
    ) -> Result<serde_json::Value, ChannelError> {
        let resp = self
            .client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| api_err("upload request", e))?
            .json::<serde_json::Value>()
            .await
            .map_err(|e| api_err("upload parse", e))?;

        check_api_resp(resp)
    }

    /// Download an image from a received message and encode it as a
    /// base64 data URL (mirrors the Telegram adapter), so it can ride
    /// along as an `ImageUrl` content block for the model.
    ///
    /// Message resources (including images) must go through the message
    /// resources endpoint — `/im/v1/images/{key}` only serves images the
    /// app uploaded itself and rejects message keys with HTTP 400.
    async fn download_image(
        &self,
        token: &str,
        message_id: &str,
        image_key: &str,
    ) -> Result<String, ChannelError> {
        let resp = self
            .client
            .get(format!(
                "{}/open-apis/im/v1/messages/{message_id}/resources/{image_key}",
                self.base_url
            ))
            .query(&[("type", "image")])
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| api_err("image download", e))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let body = crate::utils::strs::truncate_with_suffix(&body, 200, "...");
            return Err(ChannelError::Platform(format!(
                "image download HTTP {status}: {body}"
            )));
        }
        let bytes = resp.bytes().await.map_err(|e| api_err("image read", e))?;
        if bytes.len() as u64 > crate::utils::image::MAX_IMAGE_SIZE {
            return Err(ChannelError::Platform(format!(
                "image too large: {} bytes (max: {})",
                bytes.len(),
                crate::utils::image::MAX_IMAGE_SIZE
            )));
        }
        // A rejected key comes back as a JSON error body, which fails
        // magic-byte detection inside bytes_to_data_url.
        let compressed = crate::utils::image::needs_compression(&bytes);
        let data_url = crate::utils::image::bytes_to_data_url_async(bytes.clone())
            .await
            .map_err(|e| ChannelError::Platform(format!("image download: {e}")))?;
        info!(
            image_key,
            bytes = bytes.len(),
            compressed,
            "image downloaded"
        );
        Ok(data_url)
    }

    // ── Send helpers ─────────────────────────────────────────────────

    /// Upload and message a single file. Feishu expects `file_type` +
    /// `file_name` (or `image_type` for images) as multipart **form
    /// fields** — putting them in the URL query or omitting them yields
    /// API error 234001.
    async fn send_one_file(
        &self,
        token: &str,
        chat_id: &str,
        path: &std::path::Path,
        caption: Option<&str>,
        reply_msg_id: Option<&str>,
    ) -> Result<(), ChannelError> {
        let upload = crate::channels::utils::read_upload(
            path,
            IMAGE_MAX_BYTES,
            FILE_MAX_BYTES,
            "image",
            "file",
        )
        .await?;
        let kind = if upload.is_image { "image" } else { "file" };
        let part =
            reqwest::multipart::Part::bytes(upload.bytes).file_name(upload.file_name.clone());
        let (form, upload_url, key_field) = if upload.is_image {
            (
                reqwest::multipart::Form::new()
                    .text("image_type", "message")
                    .part("image", part),
                format!("{}/open-apis/im/v1/images", self.base_url),
                "image_key",
            )
        } else {
            (
                reqwest::multipart::Form::new()
                    .text("file_type", "stream")
                    .text("file_name", upload.file_name)
                    .part("file", part),
                format!("{}/open-apis/im/v1/files", self.base_url),
                "file_key",
            )
        };
        let resp = self.upload(token, &upload_url, form).await?;

        let key = resp["data"][key_field]
            .as_str()
            .ok_or_else(|| api_err("no upload key", ""))?;
        let content = json!({ key_field: key }).to_string();

        let _ = self
            .send_or_reply(token, chat_id, reply_msg_id, &content, kind)
            .await?;

        if let Some(caption) = caption {
            if !caption.is_empty() {
                let content = Self::build_card(caption);
                // The file itself is already delivered — a caption failure
                // must not mark the file as undelivered.
                if let Err(e) = self
                    .send_or_reply(token, chat_id, reply_msg_id, &content, "interactive")
                    .await
                {
                    warn!(error = %e, "failed to send file caption");
                }
            }
        }
        Ok(())
    }

    /// Send or reply; returns the platform message ID when available.
    async fn send_or_reply(
        &self,
        token: &str,
        chat_id: &str,
        reply_msg_id: Option<&str>,
        content: &str,
        msg_type: &str,
    ) -> Result<Option<String>, ChannelError> {
        if let Some(msg_id) = reply_msg_id {
            self.reply_msg(token, msg_id, content, msg_type).await
        } else {
            self.send_msg(token, chat_id, content, msg_type).await
        }
    }

    async fn send_msg(
        &self,
        token: &str,
        chat_id: &str,
        content: &str,
        msg_type: &str,
    ) -> Result<Option<String>, ChannelError> {
        self.send_msg_to(token, RECEIVE_ID_TYPE, chat_id, content, msg_type)
            .await
    }

    /// Send a message to an arbitrary receive id type (`chat_id` for group
    /// or p2p chats, `open_id` to DM a user directly — the p2p chat is
    /// used/created implicitly).
    async fn send_msg_to(
        &self,
        token: &str,
        receive_id_type: &str,
        receive_id: &str,
        content: &str,
        msg_type: &str,
    ) -> Result<Option<String>, ChannelError> {
        let resp = self
            .api_post(
                token,
                &format!(
                    "{}/open-apis/im/v1/messages?receive_id_type={receive_id_type}",
                    self.base_url
                ),
                json!({ "receive_id": receive_id, "content": content, "msg_type": msg_type }),
            )
            .await?;
        let id = resp_data_str(&resp, "message_id");
        Ok(id)
    }

    async fn reply_msg(
        &self,
        token: &str,
        msg_id: &str,
        content: &str,
        msg_type: &str,
    ) -> Result<Option<String>, ChannelError> {
        let resp = self
            .api_post(
                token,
                &format!("{}/open-apis/im/v1/messages/{msg_id}/reply", self.base_url),
                json!({
                    "content": content,
                    "msg_type": msg_type,
                    "reply_in_thread": true,
                }),
            )
            .await?;
        let id = resp_data_str(&resp, "message_id");
        Ok(id)
    }

    // ── WebSocket helpers ───────────────────────────────────────────

    async fn ws_endpoint(&self) -> Result<(String, i32), WsEndpointError> {
        let resp = self
            .client
            .post(format!("{}/callback/ws/endpoint", self.base_url))
            .json(&json!({ "AppID": self.app_id, "AppSecret": self.app_secret }))
            .send()
            .await
            // 网络层失败（连不上/超时）：瞬时，重试可愈。
            .map_err(|e| WsEndpointError::transient(api_err("ws endpoint request", e)))?;

        // HTTP 状态先行分流：5xx 是平台侧故障（可重试）；429 限流 /
        // 408 超时 / 407 代理鉴权（部署环境问题，与凭据无关）是瞬时
        // 故障（重试可愈）；其余 4xx 是请求/凭据被明确拒绝。
        let status = resp.status();
        if status.is_server_error()
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED
        {
            return Err(WsEndpointError::transient(api_err(
                "ws endpoint",
                format!("HTTP {status}"),
            )));
        }
        if status.is_client_error() {
            return Err(WsEndpointError::fatal(api_err(
                "ws endpoint",
                format!("HTTP {status}"),
            )));
        }

        let body = resp
            .json::<serde_json::Value>()
            .await
            // 2xx 但 body 解析失败：平台返回异常内容，按瞬时分流——
            // 锁存会把一次抖动误判成凭据死刑。
            .map_err(|e| WsEndpointError::transient(api_err("ws endpoint parse", e)))?;

        let Some(code) = body["code"].as_i64() else {
            // 2xx 却没有 code 字段：响应被中间层（代理/WAF）改写，
            // 协议异常而非凭据问题，按瞬时分流。
            return Err(WsEndpointError::transient(api_err(
                "ws endpoint",
                "missing code in response body",
            )));
        };
        if code != 0 {
            // 飞书的限流走 200+业务码而非 HTTP 429——已知瞬时码必须
            // 放行重试，否则一次限流被 set-once 锁存放大成永久死刑。
            if TRANSIENT_WS_CODES.contains(&code) {
                return Err(WsEndpointError::transient(ChannelError::Platform(format!(
                    "ws endpoint transient error (code {code})"
                ))));
            }
            // 其余业务码非 0：该 endpoint 的业务拒绝几乎只有凭据一类
            // （app_id/app_secret 无效），按明确失败锁存。
            let msg = body["msg"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            return Err(WsEndpointError::fatal(ChannelError::Platform(format!(
                "ws endpoint error (code {code}): {msg}"
            ))));
        }

        let url = body["data"]["URL"]
            .as_str()
            // code 0 却没有 URL：协议异常而非凭据问题，按瞬时分流。
            .ok_or_else(|| WsEndpointError::transient(api_err("no ws URL", "")))?
            .to_string();

        let service_id = url
            .find("service_id=")
            .and_then(|i| url[i + 11..].split('&').next()?.parse().ok())
            .unwrap_or(0);

        Ok((url, service_id))
    }

    /// Post a new whole-document comment carrying `body` (a reply-shaped
    /// content payload) and return its comment id.
    async fn create_whole_comment(
        &self,
        token: &str,
        file_token: &str,
        file_type: &str,
        body: &serde_json::Value,
    ) -> Result<Option<String>, ChannelError> {
        // The create-comment API wraps the reply in a `reply_list`
        // (E2E-verified: a bare `{content}` body is rejected with
        // 9499 "Missing required parameter: ReplyList").
        let create_body = json!({ "reply_list": { "replies": [body] } });
        let resp = self
            .api_post(
                token,
                &format!(
                    "{}/open-apis/drive/v1/files/{file_token}/comments?file_type={file_type}&user_id_type=open_id",
                    self.base_url
                ),
                create_body,
            )
            .await?;
        Ok(resp_data_str(&resp, "comment_id"))
    }

    /// The working body of `fetch_doc_comment` (split out so the caller
    /// can wrap the whole thing in one 5s timeout).
    async fn fetch_doc_comment_inner(
        &self,
        token: &str,
        file_token: &str,
        file_type: &str,
        comment_id: &str,
    ) -> Result<Option<crate::channels::DocCommentDetail>, ChannelError> {
        let replies_url = format!(
            "{}/open-apis/drive/v1/files/{file_token}/comments/{comment_id}/replies",
            self.base_url
        );
        let batch_url = format!(
            "{}/open-apis/drive/v1/files/{file_token}/comments/batch_query?file_type={file_type}&user_id_type=open_id",
            self.base_url
        );
        let mut query = vec![
            ("file_type", file_type.to_string()),
            ("user_id_type", "open_id".to_string()),
            ("page_size", "50".to_string()),
        ];
        // The timeline (list endpoint) is required; quote/is_whole ride
        // batch_query (its only source). Both lag the event — the caller
        // retries while the trigger reply or is_whole is unreadable.
        let (first_page, batch_resp) = tokio::join!(
            self.api_get(token, &replies_url, &query),
            self.api_post(token, &batch_url, json!({ "comment_ids": [comment_id] })),
        );
        let batch_item = batch_resp.ok().and_then(|resp| {
            resp["data"]["items"]
                .as_array()
                .and_then(|a| a.first().cloned())
        });
        // Pages are chronological; long threads need the later pages (the
        // triggering reply is the newest). Bounded at 5 pages.
        let mut page = first_page?;
        let mut reply_items = Vec::new();
        for _ in 0..5 {
            let Some(items) = page["data"]["items"].as_array() else {
                break;
            };
            reply_items.extend(items.iter().cloned());
            if !page["data"]["has_more"].as_bool().unwrap_or(false) {
                break;
            }
            let Some(page_token) = page["data"]["page_token"].as_str().map(str::to_string) else {
                break;
            };
            query.retain(|(k, _)| *k != "page_token");
            query.push(("page_token", page_token));
            page = self.api_get(token, &replies_url, &query).await?;
        }
        if reply_items.is_empty() {
            return Ok(None);
        }
        let bot_open_id = self.ensure_bot_open_id(token).await;
        let replies = reply_items
            .iter()
            .map(|r| {
                let user_id = r["user_id"].as_str().unwrap_or_default().to_string();
                crate::channels::DocCommentReplyLite {
                    is_from_bot: bot_open_id.as_deref() == Some(user_id.as_str())
                        && !user_id.is_empty(),
                    user_id,
                    reply_id: r["reply_id"].as_str().unwrap_or_default().to_string(),
                    create_time: r["create_time"]
                        .as_i64()
                        .or_else(|| r["create_time"].as_str()?.parse().ok())
                        .unwrap_or_default(),
                    text: Self::extract_reply_text(
                        r["content"]["elements"].as_array(),
                        bot_open_id.as_deref(),
                    ),
                }
            })
            .collect();
        Ok(Some(crate::channels::DocCommentDetail {
            // None = batch_query has not caught up with the event yet
            // (the caller retries — the session mapping keys off this).
            is_whole: batch_item
                .as_ref()
                .map(|item| item["is_whole"].as_bool().unwrap_or_default()),
            quote: batch_item.as_ref().and_then(|item| {
                item["quote"]
                    .as_str()
                    .filter(|q| !q.is_empty())
                    .map(str::to_string)
            }),
            replies,
        }))
    }
    /// Header display name: cached `fetch_user_name` (see `user_names`).
    /// `None` keeps the bare `open_id` in the header — name resolution
    /// must never block or lose a message.
    pub(crate) async fn display_name(&self, open_id: &str) -> Option<String> {
        /// Re-fetch interval for negative entries (see `user_names`).
        const NEGATIVE_TTL: std::time::Duration = std::time::Duration::from_hours(1);
        if open_id.is_empty() || open_id == "unknown" {
            return None;
        }
        {
            let mut cache = self.user_names.lock().await;
            if let Some((fetched_at, name)) = cache.get(open_id) {
                if name.is_some() || fetched_at.elapsed() < NEGATIVE_TTL {
                    return name.clone();
                }
            }
        }
        let name = self.fetch_user_name(open_id).await;
        self.user_names.lock().await.put(
            open_id.to_string(),
            (std::time::Instant::now(), name.clone()),
        );
        name
    }
}

#[async_trait::async_trait]
impl PlatformAdapter for FeishuAdapter {
    fn set_raw_subscriber_count(&self, count: crate::channels::RawEventCounter) {
        self.raw_subscribers.set(count);
    }

    async fn run_receiver(
        &self,
        incoming: mpsc::Sender<ChannelEvent>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        let mut retry = std::time::Duration::from_secs(5);

        loop {
            if cancel.is_cancelled() {
                break;
            }

            let (url, service_id) = match self.ws_endpoint().await {
                Ok(ep) => ep,
                Err(failure) => {
                    // 只有明确失败（鉴权/凭据类）才锁存探活判死；瞬时
                    // 错误（5xx/网络抖动）交给退避重试与探活超时兜底。
                    if !failure.transient {
                        self.note_ready(false);
                    }
                    error!(error = %failure.error, "ws endpoint failed, retrying");
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = tokio::time::sleep(retry) => {},
                    }
                    retry = (retry * 2).min(MAX_RETRY_DELAY);
                    continue;
                }
            };

            let ws_stream = match crate::utils::http::connect_wss(&url).await {
                Ok(stream) => {
                    info!("Feishu ws connected");
                    self.note_ready(true);
                    retry = std::time::Duration::from_secs(5);
                    stream
                }
                Err(e) => {
                    // endpoint 已成功证明凭据有效——ws 连接失败是网络类
                    // 瞬时错误，不锁存探活，交给重试与超时兜底。
                    error!(error = %e, "ws connect failed, retrying");
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = tokio::time::sleep(retry) => {},
                    }
                    retry = (retry * 2).min(MAX_RETRY_DELAY);
                    continue;
                }
            };

            let (write, mut read) = ws_stream.split();
            let write = std::sync::Arc::new(Mutex::new(write));

            // Ping loop
            let write_ping = write.clone();
            let ping_cancel = cancel.clone();
            let ping = tokio::spawn(async move {
                let mut interval = tokio::time::interval(PING_INTERVAL);
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            let mut w = write_ping.lock().await;
                            let ping = build_ping(service_id);
                            let _ = w.send(tungstenite::Message::Binary(ping.into())).await;
                        }
                        () = ping_cancel.cancelled() => break,
                    }
                }
            });

            // Receive loop. The timeout catches zombie connections: any
            // inbound frame (a pong every PING_INTERVAL) proves liveness;
            // silence means half-open TCP — break to reconnect.
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    msg = tokio::time::timeout(FRAME_TIMEOUT, read.next()) => {
                        let msg = match msg {
                            Ok(Some(msg)) => msg,
                            Ok(None) => {
                                warn!("ws stream ended");
                                break;
                            }
                            Err(_) => {
                                warn!(
                                    timeout_secs = FRAME_TIMEOUT.as_secs(),
                                    "no frame within timeout (pong overdue), reconnecting"
                                );
                                break;
                            }
                        };
                        match msg {
                            Ok(tungstenite::Message::Binary(data)) => {
                                if let Err(e) = self.handle_binary(&data, &incoming, &write).await {
                                    warn!(error = %e, "handle binary failed");
                                }
                            }
                            Ok(tungstenite::Message::Text(text)) => {
                                // 卡回调也会走 text 帧（handle_text），
                                // 原文里有用户填的值：只记长度。
                                debug!(bytes = text.len(), "ws text msg");
                                if let Err(e) = self.handle_text(&text, &incoming).await {
                                    warn!(error = %e, "handle text failed");
                                }
                            }
                            Ok(tungstenite::Message::Ping(_)) => {
                                let mut w = write.lock().await;
                                let _ = w.send(tungstenite::Message::Pong(Vec::new().into())).await;
                            }
                            Ok(tungstenite::Message::Close(_)) => {
                                warn!("ws closed by server");
                                break;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                error!(error = %e, "ws read error");
                                break;
                            }
                        }
                    }
                }
            }

            ping.abort();
        }

        Ok(())
    }

    /// 蓝绿重建探活：等待首次「`ws_endpoint` + `connect_wss`」的结果。
    /// 连上 `true`；明确失败（鉴权/凭据类）或超时 `false`——凭据错误
    /// 时 receiver 会无限重试，探活方不能把「还在重试」当成「已就绪」；
    /// 瞬时错误不锁存，靠超时兜底。
    async fn await_ready(&self, timeout: std::time::Duration) -> bool {
        let mut rx = self.ready.subscribe();
        tokio::time::timeout(timeout, async move {
            loop {
                if let Some(ready) = *rx.borrow_and_update() {
                    return ready;
                }
                // sender 与 adapter 同寿命，closed 实际不可达；按未就绪兜底。
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    async fn send_message(
        &self,
        external_chat_id: &str,
        blocks: Vec<ContentBlock>,
        reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        // Feishu rejects oversized card payloads; cap the markdown body at
        // 30KB (bytes, UTF-8 safe — a char count would undercut CJK text).
        const MAX_MD: usize = 30_000;
        let token = self.get_token().await?;
        let text = crate::channels::blocks_to_text(&blocks);
        if text.is_empty() {
            return Ok(None);
        }
        let text = crate::utils::strs::truncate_with_suffix(&text, MAX_MD, "\n\n...(truncated)");

        let content = Self::build_card(&text);

        self.send_or_reply(
            &token,
            external_chat_id,
            reply_msg_id,
            &content,
            "interactive",
        )
        .await
    }

    async fn send_card(
        &self,
        external_chat_id: &str,
        card_json: &str,
        reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, ChannelError> {
        let token = self.get_token().await?;
        self.send_or_reply(
            &token,
            external_chat_id,
            reply_msg_id,
            card_json,
            "interactive",
        )
        .await
    }

    /// DM a card to a user by `open_id` (`receive_id_type=open_id`).
    async fn send_direct_card(
        &self,
        user_id: &str,
        card_json: &str,
    ) -> Result<Option<String>, ChannelError> {
        let token = self.get_token().await?;
        self.send_msg_to(&token, "open_id", user_id, card_json, "interactive")
            .await
    }

    /// Grant collaborator permission to all applicants of the request in
    /// one batch call. `need_notification=true` lets Feishu notify approved
    /// users itself; denial has no API (not approving *is* the denial).
    async fn grant_doc_permission(
        &self,
        file_token: &str,
        file_type: &str,
        req: &DocPermissionRequest,
        perm: &str,
    ) -> Result<(), ChannelError> {
        let mut members = Vec::new();
        members.extend(req.applicant_users.iter().map(
            |id| json!({ "member_type": "openid", "member_id": id, "perm": perm, "type": "user" }),
        ));
        members.extend(req.applicant_chats.iter().map(|id| {
            json!({ "member_type": "openchat", "member_id": id, "perm": perm, "type": "chat" })
        }));
        members.extend(req.applicant_departments.iter().map(|id| {
            json!({ "member_type": "opendepartmentid", "member_id": id, "perm": perm, "type": "department" })
        }));
        if members.is_empty() {
            return Err(ChannelError::Platform("no applicants to grant".into()));
        }
        let token = self.get_token().await?;
        let resp = self
            .api_post(
                &token,
                &format!(
                    "{}/open-apis/drive/v1/permissions/{file_token}/members/batch_create?type={file_type}&need_notification=true",
                    self.base_url
                ),
                json!({ "members": &members }),
            )
            .await?;
        // Partial grant failures (R4) are handled manually for now — the
        // response data is logged so a mismatch is at least visible.
        debug!(
            file_token,
            requested = members.len(),
            response = %resp["data"],
            "doc permission grant response"
        );
        Ok(())
    }

    /// Resolve a document's display title via the drive meta API (for
    /// human-friendly notification cards).
    async fn fetch_doc_title(&self, file_token: &str, file_type: &str) -> Option<String> {
        let token = self.get_token().await.ok()?;
        let resp = self
            .api_post(
                &token,
                &format!("{}/open-apis/drive/v1/metas/batch_query", self.base_url),
                json!({
                    "request_docs": [{ "doc_token": file_token, "doc_type": file_type }],
                    "with_url": false,
                }),
            )
            .await
            .ok()?;
        resp["data"]["metas"][0]["title"]
            .as_str()
            .map(str::to_string)
    }

    /// refer: replies list <https://open.feishu.cn/document/server-docs/docs/CommentAPI/list>;
    /// `batch_query` <https://open.feishu.cn/document/server-docs/docs/CommentAPI/batch_query>
    /// The replies timeline comes from the list endpoint (fresh reads),
    /// while `quote`/`is_whole` ride `batch_query` (the only source for
    /// them). E2E-verified: `batch_query`'s `reply_list` lags the event by
    /// seconds to minutes — fetching the timeline from it injected STALE
    /// text. Bounded at 5s overall: this runs on the hub's dispatch path.
    async fn fetch_doc_comment(
        &self,
        file_token: &str,
        file_type: &str,
        comment_id: &str,
    ) -> Result<Option<crate::channels::DocCommentDetail>, ChannelError> {
        let token = self.get_token().await?;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.fetch_doc_comment_inner(&token, file_token, file_type, comment_id),
        )
        .await
        .map_err(|_| ChannelError::Platform("comment fetch timed out".into()))?
    }

    /// refer: <https://open.feishu.cn/document/server-docs/docs/CommentAPI/reply>
    /// Whole comments take no thread replies (platform error 1069302) —
    /// the answer goes out as a new whole comment. The
    /// [`crate::channels::WHOLE_COMMENT_ID`] sentinel (a whole-comment
    /// trigger's delivery target) skips the doomed reply attempt and
    /// creates the new comment directly.
    async fn reply_doc_comment(
        &self,
        file_token: &str,
        file_type: &str,
        comment_id: &str,
        text: &str,
    ) -> Result<Option<String>, ChannelError> {
        let token = self.get_token().await?;
        let body = json!({
            "content": { "elements": [{ "type": "text_run", "text_run": { "text": text } }] }
        });
        if comment_id == crate::channels::WHOLE_COMMENT_ID {
            return self
                .create_whole_comment(&token, file_token, file_type, &body)
                .await;
        }
        let url = format!(
            "{}/open-apis/drive/v1/files/{file_token}/comments/{comment_id}/replies?file_type={file_type}&user_id_type=open_id",
            self.base_url
        );
        // Raw post (not `api_post`): the 1069302 fallback needs the code.
        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .json(&body)
            .send()
            .await
            .map_err(|e| api_err("comment reply request", e))?
            .json::<serde_json::Value>()
            .await
            .map_err(|e| api_err("comment reply parse", e))?;
        if resp["code"].as_i64() == Some(WHOLE_COMMENT_NO_REPLY) {
            return self
                .create_whole_comment(&token, file_token, file_type, &body)
                .await;
        }
        let resp = check_api_resp(resp)?;
        Ok(resp_data_str(&resp, "reply_id").or_else(|| resp_data_str(&resp, "comment_id")))
    }

    /// refer: <https://open.feishu.cn/document/server-docs/docs/CommentAPI/reaction>
    /// E2E-verified: keyed by **reply** id (a comment id is rejected with
    /// 1061001), and the IM emoji vocabulary applies (`OneSecond`/…).
    async fn react_doc_comment(
        &self,
        file_token: &str,
        file_type: &str,
        reply_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        let token = self.get_token().await?;
        self.api_post(
            &token,
            &format!(
                "{}/open-apis/drive/v2/files/{file_token}/comments/reaction?file_type={file_type}",
                self.base_url
            ),
            json!({ "action": "add", "reply_id": reply_id, "reaction_type": emoji }),
        )
        .await?;
        Ok(())
    }

    /// refer: <https://open.feishu.cn/document/server-docs/im-v1/message-card/patch>
    async fn update_card(&self, message_id: &str, card_json: &str) -> Result<(), ChannelError> {
        // Bounded well below the 30s client default: live patches run on the
        // session delivery actor and hold `patch_lock`, so a hung Feishu call
        // must not stall run settlement. Settle failure falls back to a new
        // message in the caller.
        self.update_card_with_timeout(message_id, card_json, std::time::Duration::from_secs(5))
            .await
    }

    async fn send_files(
        &self,
        external_chat_id: &str,
        files: &[(&std::path::Path, Option<&str>)],
        reply_msg_id: Option<&str>,
    ) -> Result<(), ChannelError> {
        let token = self.get_token().await?;
        // Per-file resilience: one bad file must not block the rest; the
        // aggregated error names every failure so the caller can surface it.
        let mut failures = Vec::new();
        for (path, caption) in files {
            if let Err(e) = self
                .send_one_file(&token, external_chat_id, path, *caption, reply_msg_id)
                .await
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

    /// Upload-only half of the image branch of `send_one_file`: the
    /// returned `image_key` rides the reply card as an inline `img`
    /// element instead of a separate message. Non-images return
    /// `Ok(None)`; cap/format violations surface as errors (the caller
    /// keeps the file on the regular send path, which re-reports them).
    async fn upload_image(&self, path: &std::path::Path) -> Result<Option<String>, ChannelError> {
        let upload = crate::channels::utils::read_upload(
            path,
            IMAGE_MAX_BYTES,
            FILE_MAX_BYTES,
            "image",
            "file",
        )
        .await?;
        if !upload.is_image {
            return Ok(None);
        }
        let token = self.get_token().await?;
        let part = reqwest::multipart::Part::bytes(upload.bytes).file_name(upload.file_name);
        let form = reqwest::multipart::Form::new()
            .text("image_type", "message")
            .part("image", part);
        let url = format!("{}/open-apis/im/v1/images", self.base_url);
        let resp = self.upload(&token, &url, form).await?;
        let key = resp["data"]["image_key"]
            .as_str()
            .ok_or_else(|| api_err("no upload key", ""))?;
        Ok(Some(key.to_string()))
    }

    /// refer: <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/emojis-introduce?lang=zh-CN>
    async fn send_reaction(
        &self,
        _external_chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<Option<String>, ChannelError> {
        let token = self.get_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages/{message_id}/reactions",
            self.base_url
        );

        let resp = self
            .api_post(
                &token,
                &url,
                json!({ "reaction_type": { "emoji_type": emoji } }),
            )
            .await?;

        Ok(resp_data_str(&resp, "reaction_id"))
    }

    /// refer: <https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/reference/im-v1/message-reaction/delete>
    async fn delete_reaction(
        &self,
        _external_chat_id: &str,
        message_id: &str,
        reaction_id: &str,
    ) -> Result<(), ChannelError> {
        let token = self.get_token().await?;
        self.api_delete(
            &token,
            &format!(
                "{}/open-apis/im/v1/messages/{message_id}/reactions/{reaction_id}",
                self.base_url
            ),
        )
        .await?;
        Ok(())
    }

    fn supports_status_card(&self) -> bool {
        true
    }

    /// refer: <https://open.feishu.cn/document/server-docs/im-v1/message/list>
    async fn fetch_history(
        &self,
        container: &crate::channels::HistoryContainer,
        since_ts: Option<i64>,
        limit: usize,
    ) -> Result<Vec<crate::channels::HistoryMessage>, ChannelError> {
        let (id_type, id) = match container {
            crate::channels::HistoryContainer::Chat(id) => ("chat", id),
            crate::channels::HistoryContainer::Thread(id) => ("thread", id),
        };
        let token = self.get_token().await?;

        let mut query = vec![
            ("container_id_type", id_type.to_string()),
            ("container_id", id.clone()),
            ("sort_type", "ByCreateTimeDesc".to_string()),
            ("page_size", limit.clamp(1, 50).to_string()),
            // Echo real card bodies (not the legacy placeholder) so card
            // history keeps its markdown; collapsed panels stay excluded.
            ("card_msg_content_type", "user_card_content".to_string()),
        ];
        if let Some(ts) = since_ts {
            // start_time is a unix timestamp in seconds; the cursor keeps
            // millisecond precision so same-second messages aren't lost.
            query.push(("start_time", (ts / 1000).to_string()));
        }

        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/im/v1/messages", self.base_url),
                &query,
            ),
        )
        .await
        .map_err(|_| ChannelError::Platform("history fetch timed out".into()))??;

        let Some(items) = resp["data"]["items"].as_array() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(items.len());
        // App senders (other bots) can't be resolved via the contact
        // API — tracked here so name resolution skips them outright
        // instead of paying one doomed call per bot per negative-TTL.
        let mut app_senders: std::collections::HashSet<String> = std::collections::HashSet::new();
        for item in items {
            if item["deleted"].as_bool().unwrap_or(false) {
                continue;
            }
            // create_time is already milliseconds — keep the precision
            // (second-granularity cursors would drop same-second messages).
            let create_time = item["create_time"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or_default();
            if since_ts.is_some_and(|ts| create_time <= ts) {
                continue;
            }
            // Skip only ourselves — our own replies are already in the
            // session's conversation, re-injecting them as chat history
            // is pure duplication. Other apps' messages stay: they can
            // be real context (CI bots, other assistants).
            let sender = &item["sender"];
            if sender["sender_type"].as_str() == Some("app")
                && sender["id"].as_str() == Some(self.app_id.as_str())
            {
                continue;
            }
            let (text, image_keys) = Self::extract_history_content(item);
            if text.trim().is_empty() {
                continue;
            }
            if sender["sender_type"].as_str() == Some("app") {
                app_senders.insert(sender["id"].as_str().unwrap_or("").to_string());
            }
            out.push(crate::channels::HistoryMessage {
                message_id: item["message_id"].as_str().unwrap_or("").to_string(),
                create_time,
                sender_id: sender["id"].as_str().unwrap_or("").to_string(),
                sender_name: None,
                text,
                image_keys,
                parent_id: item["parent_id"].as_str().map(str::to_string),
            });
        }
        // The API returns newest-first; assemble chronologically.
        out.reverse();
        // Resolve sender display names: unique ids only, concurrent,
        // LRU-cached (`display_name`) — steady state costs zero API
        // calls; a cold cache costs one contact call per distinct
        // sender (bounded by the page size), all in flight at once.
        let unique: std::collections::HashSet<&str> = out
            .iter()
            .map(|m| m.sender_id.as_str())
            .filter(|id| !app_senders.contains(*id))
            .collect();
        let names: std::collections::HashMap<String, Option<String>> = futures::future::join_all(
            unique
                .into_iter()
                .map(|id| async move { (id.to_string(), self.display_name(id).await) }),
        )
        .await
        .into_iter()
        .collect();
        for m in &mut out {
            m.sender_name = names.get(&m.sender_id).cloned().flatten();
        }
        Ok(out)
    }

    /// refer: <https://open.feishu.cn/document/server-docs/im-v1/message/list>
    /// The thread's root is its earliest message — one ascending fetch,
    /// cached per thread so repeat calls are free.
    async fn thread_root_id(&self, thread_id: &str) -> Result<Option<String>, ChannelError> {
        if let Some(root) = self.thread_roots.lock().await.get(thread_id) {
            return Ok(Some(root.clone()));
        }
        let token = self.get_token().await?;
        let query = [
            ("container_id_type", "thread".to_string()),
            ("container_id", thread_id.to_string()),
            ("sort_type", "ByCreateTimeAsc".to_string()),
            ("page_size", "1".to_string()),
        ];
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/im/v1/messages", self.base_url),
                &query,
            ),
        )
        .await
        .map_err(|_| ChannelError::Platform("thread root fetch timed out".into()))??;
        let root = resp["data"]["items"]
            .as_array()
            .and_then(|items| items.first())
            .and_then(|m| m["message_id"].as_str())
            .map(str::to_string);
        if let Some(root) = &root {
            self.thread_roots
                .lock()
                .await
                .put(thread_id.to_string(), root.clone());
        }
        Ok(root)
    }

    /// refer: <https://open.feishu.cn/document/server-docs/im-v1/message/get>
    async fn fetch_message(
        &self,
        message_id: &str,
    ) -> Result<Option<crate::channels::HistoryMessage>, ChannelError> {
        let token = self.get_token().await?;
        // `card_msg_content_type=user_card_content` (undocumented but stable,
        // verified) makes interactive cards echo their real schema 2.0 body
        // instead of the legacy "请升级至最新版本客户端" placeholder — for any
        // sender, not just our own cards.
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/im/v1/messages/{message_id}", self.base_url),
                &[("card_msg_content_type", "user_card_content".to_string())],
            ),
        )
        .await
        .map_err(|_| ChannelError::Platform("message fetch timed out".into()))??;
        let items = resp["data"]["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let Some(item) = items.first() else {
            return Ok(None);
        };
        if item["deleted"].as_bool().unwrap_or(false) {
            return Ok(None);
        }
        // No sender filter here — quoting the bot's own answer is a
        // primary use case. With `card_msg_content_type` the API echoes the
        // real card body for any sender, no local cache needed.
        // A merge_forward's sub-messages ride the same response right
        // after the parent — expansion costs no extra call.
        let (text, image_keys) = if item["msg_type"].as_str() == Some("merge_forward") {
            Self::format_merge_forward(&items)
        } else {
            Self::extract_history_content(item)
        };
        // Single sender — one cached `display_name` lookup (a hit is
        // free; quote chains resolve every link this way). App senders
        // (quoting our own card is a primary use case) can't be
        // resolved via the contact API — skip the doomed call.
        let sender_id = item["sender"]["id"].as_str().unwrap_or("").to_string();
        let sender_name = if item["sender"]["sender_type"].as_str() == Some("app") {
            None
        } else {
            self.display_name(&sender_id).await
        };
        Ok(Some(crate::channels::HistoryMessage {
            message_id: item["message_id"]
                .as_str()
                .unwrap_or(message_id)
                .to_string(),
            create_time: item["create_time"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or_default(),
            sender_id,
            sender_name,
            text,
            image_keys,
            parent_id: item["parent_id"].as_str().map(str::to_string),
        }))
    }

    /// Locate a reaction target's chat/thread plus a body excerpt (the
    /// reaction event carries only the message id). Same GET as
    /// [`fetch_message`](Self::fetch_message); `merge_forward` expansion is
    /// skipped — the excerpt stays the parent's own body.
    async fn fetch_reaction_target(
        &self,
        message_id: &str,
    ) -> Result<Option<crate::channels::ReactionTarget>, ChannelError> {
        let token = self.get_token().await?;
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/im/v1/messages/{message_id}", self.base_url),
                &[("card_msg_content_type", "user_card_content".to_string())],
            ),
        )
        .await
        .map_err(|_| ChannelError::Platform("reaction target fetch timed out".into()))??;
        let Some(item) = resp["data"]["items"].as_array().and_then(|a| a.first()) else {
            return Ok(None);
        };
        if item["deleted"].as_bool().unwrap_or(false) {
            return Ok(None);
        }
        let chat_id = item["chat_id"].as_str().unwrap_or_default();
        if chat_id.is_empty() {
            return Ok(None);
        }
        let (text, _) = Self::extract_history_content(item);
        Ok(Some(crate::channels::ReactionTarget {
            chat_id: chat_id.to_string(),
            thread_id: item["thread_id"].as_str().map(str::to_string),
            root_id: item["root_id"].as_str().map(str::to_string),
            excerpt: crate::utils::strs::truncate_by_chars(text.trim(), REACTION_EXCERPT_CAP, "…"),
        }))
    }

    /// refer: <https://open.feishu.cn/document/server-docs/contact-v3/user/get>
    async fn fetch_user_name(&self, open_id: &str) -> Option<String> {
        if open_id.is_empty() {
            return None;
        }
        let token = self.get_token().await.ok()?;
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/contact/v3/users/{open_id}", self.base_url),
                &[("user_id_type", "open_id".to_string())],
            ),
        )
        .await
        .map_err(|_| ChannelError::Platform("user fetch timed out".into()))
        .ok()?
        .ok()?;
        // Deployments without contact permission get code 0 but no name.
        resp["data"]["user"]["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_string)
    }

    /// Build a click-to-jump applink for a message (no official
    /// get-message-link API; the client-copied link is an opaque token).
    /// Same construction as Feishu's own lark-cli: the jump targets a
    /// message by its **position** — `message_position` at chat level,
    /// `thread_message_position` inside a thread — fetched with one extra
    /// get-message call.
    async fn message_link(&self, chat_id: &str, message_id: &str) -> Option<String> {
        let token = self.get_token().await.ok()?;
        // Bounded like the history/message fetches: this runs on the hub's
        // single event-forwarding loop — a hung API must not stall it.
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/im/v1/messages/{message_id}", self.base_url),
                &[],
            ),
        )
        .await
        .map_err(|_| warn!(message_id, "message_link fetch timed out"))
        .ok()?
        .map_err(|e| warn!(error = %e, message_id, "message_link fetch failed"))
        .ok()?;
        let item = resp["data"]["items"].as_array()?.first()?;
        // A thread's root message shows up in the main chat flow with a
        // normal (non-negative) position — the verified chat link applies.
        // Messages inside a thread have a negative chat position; there
        // the thread link (positioned within the thread) must be used.
        let chat_pos = item["message_position"]
            .as_str()
            .and_then(|p| p.parse::<i64>().ok());
        if let Some(pos) = chat_pos {
            if pos >= 0 {
                return Some(format!(
                    "https://applink.feishu.cn/client/chat/open?openChatId={chat_id}&position={pos}"
                ));
            }
        }
        if let Some(thread_id) = item["thread_id"].as_str() {
            // thread_position: the root is -1, replies count from 0.
            let pos = item["thread_message_position"].as_str().unwrap_or("0");
            return Some(format!(
                "https://applink.feishu.cn/client/thread/open?open_chat_id={chat_id}&open_thread_id={thread_id}&openchatid={chat_id}&openthreadid={thread_id}&thread_position={pos}"
            ));
        }
        None
    }

    /// The plain chat applink — no API call, the construction is the one
    /// `message_link`'s chat branch uses.
    async fn chat_link(&self, chat_id: &str) -> Option<String> {
        Some(format!(
            "https://applink.feishu.cn/client/chat/open?openChatId={chat_id}"
        ))
    }

    /// The position-less thread applink (jumps to the thread, not a
    /// specific message): the thread id is read off any message in the
    /// thread (one fetch; a thread's root has it backfilled).
    async fn thread_link(&self, chat_id: &str, message_id: &str) -> Option<String> {
        let token = self.get_token().await.ok()?;
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/im/v1/messages/{message_id}", self.base_url),
                &[],
            ),
        )
        .await
        .map_err(|_| warn!(message_id, "thread_link fetch timed out"))
        .ok()?
        .map_err(|e| warn!(error = %e, message_id, "thread_link fetch failed"))
        .ok()?;
        let thread_id = resp["data"]["items"].as_array()?.first()?["thread_id"].as_str()?;
        Some(format!(
            "https://applink.feishu.cn/client/thread/open?open_chat_id={chat_id}&open_thread_id={thread_id}&openchatid={chat_id}&openthreadid={thread_id}"
        ))
    }

    /// The chat's display name for notification text; p2p chats have no
    /// name (the caller falls back to a generic wording).
    async fn fetch_chat_name(&self, chat_id: &str) -> Option<String> {
        let token = self.get_token().await.ok()?;
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.api_get(
                &token,
                &format!("{}/open-apis/im/v1/chats/{chat_id}", self.base_url),
                &[],
            ),
        )
        .await
        .map_err(|_| warn!(chat_id, "chat name fetch timed out"))
        .ok()?
        .map_err(|e| warn!(error = %e, chat_id, "chat name fetch failed"))
        .ok()?;
        resp["data"]["name"]
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
    }

    async fn download_message_image(
        &self,
        message_id: &str,
        image_key: &str,
    ) -> Result<ContentBlock, ChannelError> {
        let token = self.get_token().await?;
        let data_url = self.download_image(&token, message_id, image_key).await?;
        Ok(ContentBlock::ImageUrl {
            image_url: data_url.into(),
        })
    }

    async fn download_message_file(
        &self,
        message_id: &str,
        file_key: &str,
        name: &str,
        dest_dir: &std::path::Path,
        max_bytes: u64,
    ) -> Result<crate::channels::FileFetch, ChannelError> {
        let token = self.get_token().await?;
        // Message attachments must go through the message resources
        // endpoint — `/im/v1/files/{key}` only serves files the app
        // uploaded itself (message keys get 234008 "not the resource
        // sender"), verified against the live API 2026-09-29.
        let resp = self
            .client
            .get(format!(
                "{}/open-apis/im/v1/messages/{message_id}/resources/{file_key}",
                self.base_url
            ))
            .query(&[("type", "file")])
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| api_err("file download", e))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let body = crate::utils::strs::truncate_with_suffix(&body, 200, "...");
            return Err(ChannelError::Platform(format!(
                "file download HTTP {status}: {body}"
            )));
        }
        // Known-length oversize: reject before touching the disk.
        if let Some(len) = resp.content_length() {
            if len > max_bytes {
                return Ok(crate::channels::FileFetch::Oversize);
            }
        }
        std::fs::create_dir_all(dest_dir)
            .map_err(|e| ChannelError::Platform(format!("file dir create: {e}")))?;
        let (mut file, path) = claim_attachment_path(dest_dir, name, file_key)?;
        let (complete, written) = write_capped(resp.bytes_stream(), &mut file, max_bytes).await?;
        if !complete {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Ok(crate::channels::FileFetch::Oversize);
        }
        info!(
            file_key,
            path = %path.display(),
            bytes = written,
            "file attachment downloaded"
        );
        Ok(crate::channels::FileFetch::Saved(path))
    }
}

/// Write a byte stream into `file`. Returns `(complete, written)`:
/// `complete: false` the moment `max_bytes` would be exceeded (the
/// caller deletes the partial file); `true` when the stream finished
/// under the cap, with the byte count.
async fn write_capped<S, B>(
    mut stream: S,
    file: &mut std::fs::File,
    max_bytes: u64,
) -> Result<(bool, u64), ChannelError>
where
    S: futures::Stream<Item = Result<B, reqwest::Error>> + Unpin,
    B: AsRef<[u8]>,
{
    use futures::StreamExt as _;
    use std::io::Write as _;
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ChannelError::Platform(format!("file download: {e}")))?;
        written += chunk.as_ref().len() as u64;
        if written > max_bytes {
            return Ok((false, written));
        }
        file.write_all(chunk.as_ref())
            .map_err(|e| ChannelError::Platform(format!("file write: {e}")))?;
    }
    Ok((true, written))
}

/// Atomically claim an attachment landing path: the bare file-name part
/// of `name` (path components and `..` dropped), falling back to the
/// file key; suffixed `-1`, `-2`, … on collision. `create_new(true)`
/// makes the claim one atomic step — `process_files_in_text` downloads
/// a message's attachments concurrently, so a check-then-create would
/// race two same-named files into clobbering each other. Returns the
/// open exclusive file plus its path.
fn claim_attachment_path(
    dir: &std::path::Path,
    name: &str,
    key: &str,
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
        .unwrap_or_else(|| key.to_string());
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
    Err(ChannelError::Platform(format!(
        "no free attachment path for {base}"
    )))
}

// ── Message handlers ────────────────────────────────────────────────

#[cfg(test)]
#[path = "feishu_test.rs"]
mod tests;
