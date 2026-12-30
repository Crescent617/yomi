//! 微信 iLink（ClawBot）HTTP 层：基址、请求头、长轮询与错误码集中在这里，
//! 扫码登录（`weixin_login`）与通道适配器（`weixin`）共用一份。
//!
//! 这条 API 没有公开文档：字段名、状态名、返回码照 `Tencent/openclaw-weixin`
//! 的实现与第三方 SDK 的 `docs/protocol.md`（2026-12-08 核对）。腾讯侧改动无
//! 公告，所以解析一律宽松——缺字段给默认值、未知类型跳过，坏一条不许整批失败。

use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::types::{KernelError, Result};

/// 登录与发消息都指向这个基址；扫码成功后服务端会下发 `baseurl`，
/// 之后的调用以它为准（数据中心可能不同）。
pub(crate) const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";

/// 服务端把 `channel_version` 的前三段数字读成 openclaw-weixin 的版本号，
/// 低于门槛就判「客户端不支持」；`iLink-App-ClientVersion` 是同一个版本号的
/// `0x00MMNNPP` 十进制形式（3.0.0 → 196608）。两者都得照填。
///
/// 也就是说 yomi 必须自称 openclaw-weixin 3.0.0——这条路的前提，写在这里
/// 免得以后被当成笔误改掉。
const UPSTREAM_VERSION: &str = "3.0.0";
const APP_CLIENT_VERSION: &str = "196608";

/// 普通调用超时；长轮询单独放宽（服务端挂 30–35 秒）。
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
// 只有扫码登录（CLI 用）与适配器用到；feature 裁剪掉的 kernel 构建里
// 看起来「没人用」，不是死代码。
#[cfg_attr(not(feature = "weixin"), allow(dead_code))]
pub(crate) const LONG_POLL_TIMEOUT: Duration = Duration::from_secs(45);

/// `ret` / `errcode` = -14：`bot_token` 失效，只能重新扫码。
pub(crate) const RET_STALE_TOKEN: i64 = -14;
/// `sendmessage` 的 -2：越权发送（用户 24 小时内没说话、条数用尽、
/// 或一条消息里混了文本与媒体）。客户端无解，只能等用户再说话。
pub(crate) const RET_REJECTED: i64 = -2;

/// `base_info`：服务端靠它认客户端。`channel_version` 的前三段是上游版本，
/// 自己的版本作为后缀附上（服务端只读前三段）。
fn base_info() -> Value {
    json!({
        "channel_version": format!("{UPSTREAM_VERSION}/yomi-{}", env!("CARGO_PKG_VERSION")),
        "bot_agent": format!("yomi/{}", env!("CARGO_PKG_VERSION")),
    })
}

/// 调用失败的三类，分开是因为处理方式不同：token 失效要人重扫、
/// 业务拒绝要回给用户看、传输错误可以退避重试。
#[derive(Debug)]
pub(crate) enum ApiError {
    /// `ret`/`errcode` = -14：凭据失效，重试无意义。
    StaleToken,
    /// 服务端明确拒绝（-2 最常见的含义写在 `message` 里）。
    Rejected { code: i64, message: String },
    /// 媒体超过调用方给的上限：不是错误，是「别下这个」——下载文件那条路径
    /// 要把它翻成 `FileFetch::Oversize`，别当失败记日志。只有媒体链路（受
    /// `weixin` feature 门控）会构造它。
    #[cfg_attr(not(feature = "weixin"), allow(dead_code))]
    TooLarge { size: u64, cap: u64 },
    /// 网络、超时、坏 JSON、坏 HTTP 状态。
    Transport(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleToken => write!(f, "bot token 失效（ret {RET_STALE_TOKEN}）"),
            Self::Rejected { code, message } => write!(f, "ret {code}：{message}"),
            Self::TooLarge { size, cap } => write!(f, "媒体 {size} 字节，超过上限 {cap}"),
            Self::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

impl ApiError {
    /// 转成内核错误时把「怎么办」写进消息里——这条通道的错误几乎都是
    /// 使用侧要动作的，不是内部 bug。
    pub(crate) fn into_kernel(self) -> KernelError {
        match self {
            Self::StaleToken => KernelError::Config(format!(
                "微信 bot token 已失效（ret {RET_STALE_TOKEN}）：重新扫码 `yomi channel connect weixin`"
            )),
            Self::Rejected { code, message } if code == RET_REJECTED => {
                KernelError::Tool(format!(
                    "微信拒绝发送（ret {code}）：只能在本通道用户最后一条消息后 24 小时内回复，条数也有限；等用户再说话。原始信息：{message}"
                ))
            }
            Self::Rejected { code, message } => {
                KernelError::Tool(format!("微信接口返回 ret {code}：{message}"))
            }
            Self::TooLarge { size, cap } => {
                KernelError::Tool(format!("微信媒体 {size} 字节，超过本通道上限 {cap} 字节"))
            }
            Self::Transport(msg) => KernelError::Tool(format!("微信接口调用失败：{msg}")),
        }
    }
}

impl From<ApiError> for KernelError {
    fn from(e: ApiError) -> Self {
        e.into_kernel()
    }
}

/// 带凭据的 iLink 客户端。`bot_token` 为 `None` 时只用于扫码登录的
/// 匿名调用（取二维码、查扫码状态）。
pub(crate) struct WeixinApi {
    client: reqwest::Client,
    base_url: String,
    bot_token: Option<String>,
}

impl WeixinApi {
    pub(crate) fn new(base_url: Option<&str>, bot_token: Option<String>) -> Result<Self> {
        let client = crate::utils::http::http_client_builder()
            .timeout(CALL_TIMEOUT)
            .build()
            .map_err(|e| KernelError::Config(format!("微信 http client: {e}")))?;
        Ok(Self {
            client,
            base_url: trim_base(base_url.unwrap_or(DEFAULT_BASE_URL)),
            bot_token,
        })
    }

    /// 扫码成功后按服务端下发的 `baseurl` 换基址。
    pub(crate) fn switch_base_url(&mut self, base_url: &str) {
        if !base_url.trim().is_empty() {
            self.base_url = trim_base(base_url);
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut rb = self
            .client
            .request(method, format!("{}{}", self.base_url, path))
            .header("Content-Type", "application/json")
            .header("iLink-App-Id", "bot")
            .header("iLink-App-ClientVersion", APP_CLIENT_VERSION)
            .header("AuthorizationType", "ilink_bot_token")
            // 服务端要一个随机 uint32 的 base64，用来区分客户端实例。
            .header(
                "X-WECHAT-UIN",
                base64::engine::general_purpose::STANDARD.encode(rand::random::<u32>().to_string()),
            );
        if let Some(token) = &self.bot_token {
            rb = rb.header("Authorization", format!("Bearer {token}"));
        }
        rb
    }

    /// 已鉴权的 JSON POST：自动带 `base_info`，按返回码分流错误。
    pub(crate) async fn post(
        &self,
        path: &str,
        body: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, ApiError> {
        let mut body = body;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("base_info".into(), base_info());
        }
        let resp = self
            .request(reqwest::Method::POST, path)
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        decode(resp).await
    }

    /// 明文 GET（扫码状态轮询用：这条不带 Authorization）。
    pub(crate) async fn get_query(
        &self,
        path_with_query: &str,
        timeout: Duration,
    ) -> std::result::Result<Value, ApiError> {
        let resp = self
            .request(reqwest::Method::GET, path_with_query)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        decode(resp).await
    }
}

/// `base_url` 去掉结尾斜杠：拼 `path` 时不多出一条 `/`。
fn trim_base(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

/// 未鉴权请求也要带 `base_info` 之外的那几个头——`get_bot_qrcode` 是 POST
/// 但不带 Authorization，由 `request` 的 `bot_token: None` 自然满足。
pub(crate) fn anonymous_api(base_url: Option<&str>) -> Result<WeixinApi> {
    WeixinApi::new(base_url, None)
}

/// 解析响应：空体（服务端对不支持的 item 类型回 200 空体）当成功，
/// 有 `ret`/`errcode` 就按码分流。
///
/// 非 2xx 一律按传输错误处理，即使体是空的：只看 `ret` 的话，网关故障期
/// 的「500 + 空体」会被当成成功，接收循环随即重新长轮询并把退避归零，变成
/// 没有间隔的请求风暴。
async fn decode(resp: reqwest::Response) -> std::result::Result<Value, ApiError> {
    let status = resp.status();
    let ok = status.is_success();
    let text = resp
        .text()
        .await
        .map_err(|e| ApiError::Transport(e.to_string()))?;
    let preview: String = text.chars().take(200).collect();
    if text.trim().is_empty() {
        return if ok {
            Ok(Value::Null)
        } else {
            Err(ApiError::Transport(format!("HTTP {status}：空响应")))
        };
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| ApiError::Transport(format!("HTTP {status} 返回非 JSON（{e}）：{preview}")))?;
    // token 失效优先：某些网关把 -14 放在非 2xx 响应里，仍要能识别成重扫。
    if ret_code(&value) == Some(RET_STALE_TOKEN) {
        return Err(ApiError::StaleToken);
    }
    if !ok {
        return Err(ApiError::Transport(format!("HTTP {status}：{preview}")));
    }
    match ret_code(&value) {
        Some(0) | None => Ok(value),
        Some(code) => Err(ApiError::Rejected {
            code,
            message: message_of(&value),
        }),
    }
}

/// `ret` 与 `errcode` 都可能出现，谁先出现用谁。
fn ret_code(value: &Value) -> Option<i64> {
    value
        .get("ret")
        .and_then(Value::as_i64)
        .or_else(|| value.get("errcode").and_then(Value::as_i64))
}

fn message_of(value: &Value) -> String {
    for key in ["errmsg", "msg", "err_msg"] {
        if let Some(s) = value.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    "（服务端未给错误信息）".to_string()
}

/// 查询串里的值只允许 `qrcode`（十六进制）与 `verify_code`（数字），
/// 但仍按百分号编码走一遍——手拼 URL 最容易在换字段时出事。
pub(crate) fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
#[path = "api_test.rs"]
mod tests;
