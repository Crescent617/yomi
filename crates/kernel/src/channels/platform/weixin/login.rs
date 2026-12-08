//! 微信 `iLink`（`ClawBot`）扫码登录：取二维码 → 轮询状态 → 换 `bot_token` 写配置。
//!
//! 状态机与上游一致（`Tencent/openclaw-weixin`）：`wait` / `scaned` /
//! `confirmed` / `expired`，另外还有风控相关的一支——状态字符串**包含**
//! `need_verifycode` 时手机端要输四位数字，客户端把数字带回下一次轮询。
//! 匹配用「包含」而不是相等，上游两种写法都出现过。

use std::time::Duration;

use serde_json::{json, Value};

use super::api::{encode_query, ApiError, WeixinApi, LONG_POLL_TIMEOUT};
use crate::types::{KernelError, Result};

/// 一次二维码的生命周期内允许重取的次数（过期或被风控拦都算一次），
/// 超过就让人重开——与上游一致。
pub const MAX_QR_REFRESH: usize = 3;

#[derive(Debug, Clone)]
pub struct QrTicket {
    /// 轮询状态用的句柄。
    pub qrcode: String,
    /// 要渲染成二维码给人扫的内容（微信 liteapp 链接）。
    pub url: String,
}

/// 扫码成功后的凭据。
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    pub bot_token: String,
    /// bot 自己的身份，形如 `…@im.bot`，只用于日志与卡片署名。
    pub bot_id: String,
    /// 服务端下发的调用基址（数据中心可能不是登录用的那台）。
    pub base_url: String,
    /// 扫码那人（bot 的主人）的身份，形如 `…@im.wechat`。
    pub user_id: String,
}

#[derive(Debug, Clone)]
pub enum QrStatus {
    /// 还没人扫，继续轮。
    Wait,
    /// 已扫码，手机上可能还要点确认。
    Scanned,
    /// 成功，`baseurl` 已带回。
    Confirmed(Credentials),
    /// 二维码过期，需要重新取一张。
    Expired,
    /// 手机端要输四位数字，把数字带回来再轮。
    NeedVerifyCode,
    /// 输错太多次，需要重新取一张（通常还会撞风控）。
    Blocked,
    /// 这台机器之前绑过这个 bot，直接用配置里已有的 token 即可。
    AlreadyBound,
    /// 换数据中心，之后的请求打 `https://<host>`。
    Redirect(String),
}

/// 一次扫码登录的过程：持有二维码句柄与 iLink 客户端，换数据中心时自己跟。
/// CLI（以及以后的 GUI 卡）只需要看 `url()` 与 `poll()`。
pub struct LoginFlow {
    api: WeixinApi,
    ticket: QrTicket,
    known_tokens: Vec<String>,
    /// 单次轮询的等待上限。CLI 用长轮询（45s）自己独占终端；RPC/卡片侧每
    /// 两秒来一次，必须短超时（服务端侧超时按「还没变化」处理，状态不丢）。
    poll_timeout: Duration,
}

impl LoginFlow {
    /// 开一轮登录：带本机已有的 token，服务端认出「已绑过」时直接回
    /// `AlreadyBound`。
    // CLI（另一个 crate）用长轮询版本；kernel 内只有 RPC 那条走带超时的。
    #[cfg_attr(not(feature = "weixin"), allow(dead_code))]
    pub async fn start(base_url: Option<&str>, known_tokens: Vec<String>) -> Result<Self> {
        Self::start_with_timeout(base_url, known_tokens, LONG_POLL_TIMEOUT).await
    }

    /// 同 [`start`](Self::start)，另指定单次轮询的等待上限。
    pub async fn start_with_timeout(
        base_url: Option<&str>,
        known_tokens: Vec<String>,
        poll_timeout: Duration,
    ) -> Result<Self> {
        let api = super::api::anonymous_api(base_url)?;
        let ticket = Self::fetch_ticket(&api, &known_tokens).await?;
        Ok(Self {
            api,
            ticket,
            known_tokens,
            poll_timeout,
        })
    }

    /// 要渲染成二维码的内容（微信 liteapp 链接）。
    pub fn url(&self) -> &str {
        &self.ticket.url
    }

    /// 换一张二维码（过期或被风控拦之后）。
    pub async fn refresh(&mut self) -> Result<()> {
        self.ticket = Self::fetch_ticket(&self.api, &self.known_tokens).await?;
        Ok(())
    }

    /// 轮一次状态。换数据中心（`Redirect`）在这里就切好基址，调用方只当日志。
    pub async fn poll(&mut self, verify_code: Option<&str>) -> Result<QrStatus> {
        let status = self.poll_status(verify_code).await?;
        if let QrStatus::Redirect(host) = &status {
            self.api.switch_base_url(&format!("https://{host}"));
        }
        Ok(status)
    }

    async fn poll_status(&self, verify_code: Option<&str>) -> Result<QrStatus> {
        let mut path = format!(
            "/ilink/bot/get_qrcode_status?qrcode={}",
            encode_query(&self.ticket.qrcode)
        );
        if let Some(code) = verify_code.filter(|c| !c.is_empty()) {
            use std::fmt::Write as _;
            let _ = write!(path, "&verify_code={}", encode_query(code));
        }
        let value = match self.api.get_query(&path, self.poll_timeout).await {
            Ok(v) => v,
            // 长轮询超时/网络抖动都当作「还没变化」，下一轮接着问。
            Err(ApiError::Transport(e)) if e.contains("timed out") || e.contains("timeout") => {
                return Ok(QrStatus::Wait)
            }
            Err(e) => return Err(e.into()),
        };
        Ok(parse_status(&value))
    }

    async fn fetch_ticket(api: &WeixinApi, known_tokens: &[String]) -> Result<QrTicket> {
        let body = json!({ "local_token_list": known_tokens });
        let value = api
            .post(
                "/ilink/bot/get_bot_qrcode?bot_type=3",
                body,
                Duration::from_secs(20),
            )
            .await?;
        let qrcode = value
            .get("qrcode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                KernelError::Config(format!("取二维码失败：返回里没有 qrcode（{value}）"))
            })?;
        let url = value
            .get("qrcode_img_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                KernelError::Config(format!(
                    "取二维码失败：返回里没有 qrcode_img_content（{value}）"
                ))
            })?;
        Ok(QrTicket {
            qrcode: qrcode.to_string(),
            url: url.to_string(),
        })
    }
}

/// 状态解析单独拆出来：字段名没有公开文档，形状变了要在测试里先红。
fn parse_status(value: &Value) -> QrStatus {
    let status = value.get("status").and_then(Value::as_str).unwrap_or("");
    if status.contains("need_verifycode") {
        return QrStatus::NeedVerifyCode;
    }
    match status {
        "scaned" => QrStatus::Scanned,
        "expired" => QrStatus::Expired,
        "verify_code_blocked" => QrStatus::Blocked,
        "binded_redirect" => QrStatus::AlreadyBound,
        "scaned_but_redirect" => {
            match host_of(value) {
                Some(host) => QrStatus::Redirect(host),
                // 没给主机就原地继续轮，别把登录流程弄死。
                None => QrStatus::Wait,
            }
        }
        "confirmed" => match credentials_of(value) {
            Some(creds) => QrStatus::Confirmed(creds),
            None => QrStatus::Wait,
        },
        // `wait` 与腾讯新加的状态都按「还没变化」处理。
        _ => QrStatus::Wait,
    }
}

/// `confirmed` 的凭据字段在上游实现里是这几个名字；取不到 `bot_token` 就算
/// 还没成功（宁可多轮一轮，也不要写一条空凭据进配置）。
fn credentials_of(value: &Value) -> Option<Credentials> {
    let text = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| value.get(*k).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let bot_token = text(&["bot_token", "botToken"])?;
    Some(Credentials {
        bot_token,
        bot_id: text(&["ilink_bot_id", "bot_id", "ilinkBotId"]).unwrap_or_default(),
        base_url: text(&["baseurl", "base_url", "baseUrl"]).unwrap_or_default(),
        user_id: text(&["ilink_user_id", "user_id", "ilinkUserId"]).unwrap_or_default(),
    })
}

fn host_of(value: &Value) -> Option<String> {
    for key in ["redirect_host", "host", "dc_host", "baseurl"] {
        if let Some(raw) = value.get(key).and_then(Value::as_str) {
            let host = raw
                .trim()
                .trim_start_matches("https://")
                .trim_end_matches('/');
            if !host.is_empty() {
                return Some(host.to_string());
            }
        }
    }
    None
}

/// 写进配置的 `[[channels]]` 块。字段名与 `PlatformConfig::Weixin` 对齐；
/// 缩进与顺序跟 `bind` 写飞书那块保持一致。
pub fn render_channel_block(name: &str, creds: &Credentials) -> String {
    use std::fmt::Write as _;
    let mut out = format!(
        "[[channels]]\nname = \"{name}\"\nenabled = true\n\n[channels.platform]\ntype = \"weixin\"\nbot_token = \"{}\"\n",
        creds.bot_token
    );
    if !creds.base_url.is_empty() {
        let _ = writeln!(out, "base_url = \"{}\"", creds.base_url);
    }
    if !creds.bot_id.is_empty() {
        let _ = writeln!(out, "account_id = \"{}\"", creds.bot_id);
    }
    out
}

#[cfg(test)]
#[path = "login_test.rs"]
mod tests;
