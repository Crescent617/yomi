//! 连接通道（`/channel connect <platform>`、`yomi channel connect <platform>`）：
//! 两条平台各有一条取凭据的路，落盘共用一套。
//!
//! - **feishu**：设备授权。`POST {accounts}/oauth/v1/app/registration`，form
//!   三个 action——`init` → `begin`（拿 `device_code` +
//!   `verification_uri_complete`）→ `poll`（授权后返回
//!   `client_id`/`client_secret`/`user_info.open_id`），平台侧自动建好机器人。
//! - **weixin**：腾讯 iLink 扫码（`weixin_login`）。取码 → 轮询状态 →
//!   `confirmed` 下发 bot token；风控时可能要求手机上输四位验证码。
//!
//! 两条都收敛到同一件事：把一段 `[[channels]]` 块写进配置（同名原位合并、
//! 写前备份），再由 daemon 重启/reconcile 让新通道上线。凭据只在内存流转，
//! 不写日志。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::channels::platform::weixin::login::{self as weixin_login, QrStatus};
use crate::types::{KernelError, Result};

#[cfg(test)]
#[path = "connect_test.rs"]
mod tests;

const ACCOUNTS_FEISHU: &str = "https://accounts.feishu.cn";
const ACCOUNTS_LARK: &str = "https://accounts.larksuite.com";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// 连接会话整体保留时长（略长于二维码有效期，过期清理）。
const SESSION_TTL: Duration = Duration::from_secs(3700);
/// 微信扫码每次轮询的等待上限。服务端会挂 30–35 秒，但 GUI 每两秒来一次，
/// 让 RPC 等 35 秒等于把界面按住；短超时按「还没变化」处理，状态不丢。
const WEIXIN_POLL_TIMEOUT: Duration = Duration::from_secs(3);
/// 微信二维码的有效期（服务端没给，按分钟级估；真的过期会回 expired）。
const WEIXIN_TICKET_TTL: Duration = Duration::from_mins(10);
const WEIXIN_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 能扫码连接的平台。wire 传入的字符串在 begin 边界解析成类型，落盘时的
/// 通道名与 platform type 都从它派生——新增平台时不会出现「begin 收了参数、
/// 落盘写死 feishu」的脱节。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectPlatform {
    Feishu,
    Weixin,
}

impl ConnectPlatform {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "feishu" => Ok(Self::Feishu),
            // wechat 是同一个东西的常用叫法，收下当别名。
            "weixin" | "wechat" => {
                // 扫码流程本身不依赖适配器，但写进配置的通道要能起得来——
                // feature 裁剪过的构建在这里就拒绝，别等到 daemon 报错。
                if !cfg!(feature = "weixin") {
                    return Err(KernelError::Config(
                        "platform 'weixin' is not compiled in this build (kernel feature `weixin`)"
                            .into(),
                    ));
                }
                Ok(Self::Weixin)
            }
            other => Err(KernelError::Config(format!(
                "platform '{other}' cannot be connected by QR \
                 (supported: feishu, weixin)"
            ))),
        }
    }

    /// `[[channels]]` 块里的 platform type。
    pub fn platform_type(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Weixin => "weixin",
        }
    }

    /// 默认通道名（`<platform>-bot`）。
    pub fn default_channel_name(self) -> String {
        format!("{}-bot", self.platform_type())
    }

    /// 界面上的平台名（卡片标题、CLI 提示用）。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Feishu => "Feishu",
            Self::Weixin => "WeChat",
        }
    }
}

impl std::fmt::Display for ConnectPlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.platform_type())
    }
}

/// 飞书的账户域名（国际版是 lark）。只对 feishu 有意义，weixin 忽略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectDomain {
    Feishu,
    Lark,
}

impl ConnectDomain {
    /// 该域名下的账户服务基址（设备授权接口就在这上面）。
    pub fn accounts_base(self) -> &'static str {
        match self {
            Self::Feishu => ACCOUNTS_FEISHU,
            Self::Lark => ACCOUNTS_LARK,
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "feishu" => Ok(Self::Feishu),
            "lark" => Ok(Self::Lark),
            other => Err(KernelError::Config(format!(
                "unknown bind domain '{other}' (expected feishu|lark)"
            ))),
        }
    }
}

// ── wire 载荷 ───────────────────────────────────────────────────────

/// begin 的返回。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectBegin {
    pub connect_id: String,
    /// 实际要连接的平台（`feishu` / `weixin`），界面据它选文案。
    #[serde(default)]
    pub platform: String,
    /// 渲染成二维码给人扫的内容（飞书授权链接 / 微信 liteapp 链接）。
    pub url: String,
    pub expires_in_secs: u64,
    pub poll_interval_ms: u64,
}

/// poll 的返回。`status`: `waiting` / `need_verify_code` / `success` /
/// `expired` / `failed` / `pending_apply`（凭据已到手但写配置失败，重试中，
/// 客户端继续轮询）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectPoll {
    pub status: String,
    /// 账号身份（飞书 `app_id` / 微信 bot id）。
    #[serde(default, alias = "app_id", skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// 连接者身份（飞书 `open_id` / 微信 `ilink_user_id`）。
    #[serde(
        default,
        alias = "owner_open_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner_id: Option<String>,
    /// 二维码换新时带回新链接（微信过期自动换码）；其余情况为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub poll_interval_ms: u64,
}

impl ConnectPoll {
    fn waiting(interval: Duration) -> Self {
        Self {
            status: "waiting".into(),
            account_id: None,
            owner_id: None,
            url: None,
            error: None,
            poll_interval_ms: interval.as_millis() as u64,
        }
    }

    fn need_verify_code(interval: Duration) -> Self {
        Self {
            status: "need_verify_code".into(),
            error: Some("手机端要求输入四位验证码".into()),
            ..Self::waiting(interval)
        }
    }

    fn expired(interval: Duration) -> Self {
        Self {
            status: "expired".into(),
            error: Some("二维码已过期".into()),
            ..Self::waiting(interval)
        }
    }

    fn failed(message: impl Into<String>, interval: Duration) -> Self {
        Self {
            status: "failed".into(),
            error: Some(message.into()),
            ..Self::waiting(interval)
        }
    }

    /// 换码：把新链接一起带回，卡片据此重画二维码。
    fn refreshed(url: String, interval: Duration) -> Self {
        Self {
            url: Some(url),
            ..Self::waiting(interval)
        }
    }
}

// ── 飞书设备授权（CLI 与连接会话共用）────────────────────────────────

pub struct FeishuTicket {
    pub device_code: String,
    pub url: String,
    pub domain: ConnectDomain,
    pub expires_in: Duration,
    pub interval: Duration,
}

#[derive(Debug, Clone)]
pub enum FeishuStatus {
    /// 还没授权。
    Pending,
    /// 请求太频繁，服务端要求放慢。
    SlowDown,
    Granted {
        app_id: String,
        app_secret: String,
        owner_open_id: Option<String>,
    },
    Denied,
    Expired,
    Failed(String),
}

/// 申请一条设备授权链接。
pub async fn feishu_begin(domain: ConnectDomain) -> Result<FeishuTicket> {
    let base = domain.accounts_base();
    http_call(base, "init", &[]).await?;
    let r = http_call(
        base,
        "begin",
        &[
            ("archetype", "PersonalAgent"),
            ("auth_method", "client_secret"),
            ("request_user_info", "open_id"),
        ],
    )
    .await?;

    if let Some(err) = r.get("error").and_then(|e| e.as_str()) {
        return Err(KernelError::Config(format!("bind begin failed: {err}")));
    }
    let device_code = r
        .get("device_code")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let url = r
        .get("verification_uri_complete")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if device_code.is_empty() || url.is_empty() {
        return Err(KernelError::Config(
            "bind begin returned incomplete qr payload".into(),
        ));
    }
    let expires_in = r
        .get("expire_in")
        .or_else(|| r.get("expires_in"))
        .and_then(|v| v.as_u64())
        .unwrap_or(300)
        .max(1);
    let interval = r
        .get("interval")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .max(1);
    Ok(FeishuTicket {
        device_code,
        url,
        domain,
        expires_in: Duration::from_secs(expires_in),
        interval: Duration::from_secs(interval),
    })
}

/// 轮询一次授权状态。返回状态与「接下来该用的账户域名」——国际版租户在
/// 首次 poll 时才认得出来，之后的请求要换到 lark。
pub async fn feishu_poll(base_url: &str, device_code: &str) -> Result<(FeishuStatus, String)> {
    let r = http_call(base_url, "poll", &[("device_code", device_code)]).await?;
    let brand = r
        .pointer("/user_info/tenant_brand")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let next_base = if brand == "lark" && base_url != ACCOUNTS_LARK {
        ACCOUNTS_LARK.to_string()
    } else {
        base_url.to_string()
    };

    let app_id = r.get("client_id").and_then(|v| v.as_str()).unwrap_or("");
    let app_secret = r
        .get("client_secret")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !app_id.is_empty() && !app_secret.is_empty() {
        let owner = r
            .pointer("/user_info/open_id")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        return Ok((
            FeishuStatus::Granted {
                app_id: app_id.to_string(),
                app_secret: app_secret.to_string(),
                owner_open_id: owner,
            },
            next_base,
        ));
    }

    let status = match r.get("error").and_then(|v| v.as_str()).unwrap_or("") {
        "" | "authorization_pending" => FeishuStatus::Pending,
        "slow_down" => FeishuStatus::SlowDown,
        "access_denied" => FeishuStatus::Denied,
        "expired_token" => FeishuStatus::Expired,
        other => FeishuStatus::Failed(other.to_string()),
    };
    Ok((status, next_base))
}

// ── 连接会话 ────────────────────────────────────────────────────────

/// 凭据与它对应的落盘块。`block` 含 secret，只在本结构里流转，不进日志、
/// 不出 wire。
struct Credentials {
    channel_name: String,
    block: String,
    account: String,
    owner: Option<String>,
}

enum ConnectOutcome {
    /// 凭据已拿到、尚未落盘——瞬态，紧随其后的 apply 会转成下面三种之一。
    Granted(Credentials),
    /// 正在写配置。写盘在锁外做，所以这个状态必须显式存在：后到的 poll
    /// 看到它就等，既不重复打平台接口（微信会白换一张码），也不把它误判
    /// 成「没有 outcome」。
    Applying,
    /// 已拿到凭据但写配置失败——凭据留内存，重复 poll 重试落盘。
    PendingApply {
        creds: Credentials,
        error: String,
    },
    /// 凭据已写入配置（secret 不再留存）。
    Success {
        account: String,
        owner: Option<String>,
    },
    Failed(String),
}

/// 每个平台各自要记住的东西。
enum FlowState {
    Feishu {
        device_code: String,
        base_url: String,
    },
    Weixin {
        flow: weixin_login::LoginFlow,
        /// 已经换过几张二维码（连续过期就停手，与 CLI 一致）。
        refreshes: usize,
    },
}

struct ConnectSession {
    platform: ConnectPlatform,
    channel_name: String,
    state: FlowState,
    expires_at: Instant,
    poll_interval: Duration,
    outcome: Option<ConnectOutcome>,
    /// daemon 重启只触发一次（dispatcher 据 `mark_restart_signalled` 判定）
    restart_signalled: bool,
    created: Instant,
}

/// 连接会话表。daemon 级单例（Kernel 持有），进程内存即可——连接是分钟级
/// 一次性流程，daemon 重启丢弃可接受（重新 connect 即可）。
///
/// 用异步互斥锁：微信那条要发 3 秒的 HTTP 轮询，请求在锁内 await；同一时刻
/// 只可能有一个连接在进行，串行化没有代价。
pub struct ConnectSessions {
    sessions: Mutex<HashMap<String, ConnectSession>>,
    /// 配置路径与 reload 锁的唯一来源：凭据落盘写的就是 `path()`，
    /// 且与 reload 的读盘→换快照串行。
    config_store: crate::config::ConfigStore,
}

impl ConnectSessions {
    pub fn new(config_store: crate::config::ConfigStore) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            config_store,
        }
    }

    /// 申请二维码。`platform` = feishu | weixin；`domain` 只对 feishu 有意义
    /// （feishu | lark，缺省 feishu）。
    pub async fn begin(&self, platform: &str, domain: Option<&str>) -> Result<ConnectBegin> {
        let platform = ConnectPlatform::parse(platform)?;
        self.purge_expired().await;
        let channel_name = platform.default_channel_name();

        let (state, url, ttl, interval) = match platform {
            ConnectPlatform::Feishu => {
                let domain = ConnectDomain::parse(domain.unwrap_or("feishu"))?;
                let ticket = feishu_begin(domain).await?;
                (
                    FlowState::Feishu {
                        device_code: ticket.device_code,
                        base_url: ticket.domain.accounts_base().to_string(),
                    },
                    ticket.url,
                    ticket.expires_in,
                    ticket.interval,
                )
            }
            ConnectPlatform::Weixin => {
                let known = self.known_weixin_tokens();
                let flow =
                    weixin_login::LoginFlow::start_with_timeout(None, known, WEIXIN_POLL_TIMEOUT)
                        .await?;
                let url = flow.url().to_string();
                (
                    FlowState::Weixin { flow, refreshes: 0 },
                    url,
                    WEIXIN_TICKET_TTL,
                    WEIXIN_POLL_INTERVAL,
                )
            }
        };

        let connect_id = format!("bind_{}", ulid::Ulid::new());
        let session = ConnectSession {
            platform,
            channel_name,
            state,
            expires_at: Instant::now() + ttl,
            poll_interval: interval,
            outcome: None,
            restart_signalled: false,
            created: Instant::now(),
        };
        self.sessions
            .lock()
            .await
            .insert(connect_id.clone(), session);
        Ok(ConnectBegin {
            connect_id,
            platform: platform.platform_type().to_string(),
            url,
            expires_in_secs: ttl.as_secs(),
            poll_interval_ms: interval.as_millis() as u64,
        })
    }

    /// 轮询一次。拿到凭据即写配置（重启由 daemon dispatcher 在 success 后
    /// 额外触发，仅一次）；重复 poll 返回同一终态，幂等。
    ///
    /// 锁在整个轮询期间持有（含 3 秒的微信 HTTP 等待）：同一时刻只会有一个
    /// 连接在进行，串行化没有代价，反而省掉一堆「取出来再放回去」的状态。
    pub async fn poll(&self, connect_id: &str, verify_code: Option<&str>) -> Result<ConnectPoll> {
        let mut guard = self.sessions.lock().await;

        // 快照关键字段，避免后面的可变借用和它打架。
        let (platform, channel_name, interval, expired, replay) = {
            let Some(session) = guard.get(connect_id) else {
                return Err(KernelError::Config(format!(
                    "unknown bind session '{connect_id}'"
                )));
            };
            let replay = match &session.outcome {
                Some(o @ (ConnectOutcome::Success { .. } | ConnectOutcome::Failed(_))) => {
                    Some(outcome_to_poll(Some(o), session.poll_interval))
                }
                // 正在写盘：别去打平台接口，也别报错，让客户端再轮一次。
                Some(ConnectOutcome::Applying) => Some(ConnectPoll::waiting(session.poll_interval)),
                _ => None,
            };
            (
                session.platform,
                session.channel_name.clone(),
                session.poll_interval,
                Instant::now() >= session.expires_at,
                replay,
            )
        };
        if let Some(poll) = replay {
            return Ok(poll);
        }
        let awaiting_apply = matches!(
            guard.get(connect_id).map(|s| &s.outcome),
            Some(Some(
                ConnectOutcome::Granted(_) | ConnectOutcome::PendingApply { .. }
            ))
        );
        if awaiting_apply {
            drop(guard);
            return Ok(self.apply_outcome(connect_id, interval).await);
        }
        if expired {
            return Ok(ConnectPoll::expired(interval));
        }

        match platform {
            ConnectPlatform::Feishu => {
                let (device_code, base_url) = {
                    let Some(session) = guard.get(connect_id) else {
                        return Err(KernelError::Config(format!(
                            "unknown bind session '{connect_id}'"
                        )));
                    };
                    let FlowState::Feishu {
                        device_code,
                        base_url,
                    } = &session.state
                    else {
                        return Err(KernelError::Config("bind session kind mismatch".into()));
                    };
                    (device_code.clone(), base_url.clone())
                };
                let (status, next_base) = feishu_poll(&base_url, &device_code).await?;
                if let Some(s) = guard.get_mut(connect_id) {
                    if let FlowState::Feishu { base_url, .. } = &mut s.state {
                        *base_url = next_base;
                    }
                }
                match status {
                    FeishuStatus::Pending => Ok(ConnectPoll::waiting(interval)),
                    FeishuStatus::SlowDown => Ok(ConnectPoll::waiting(Duration::from_secs(10))),
                    FeishuStatus::Expired => Ok(ConnectPoll::expired(interval)),
                    FeishuStatus::Denied => {
                        let outcome = ConnectOutcome::Failed("用户拒绝授权".into());
                        let poll = outcome_to_poll(Some(&outcome), interval);
                        if let Some(s) = guard.get_mut(connect_id) {
                            s.outcome = Some(outcome);
                        }
                        Ok(poll)
                    }
                    FeishuStatus::Failed(e) => {
                        let outcome = ConnectOutcome::Failed(e);
                        let poll = outcome_to_poll(Some(&outcome), interval);
                        if let Some(s) = guard.get_mut(connect_id) {
                            s.outcome = Some(outcome);
                        }
                        Ok(poll)
                    }
                    FeishuStatus::Granted {
                        app_id,
                        app_secret,
                        owner_open_id,
                    } => {
                        let block = feishu_channel_block(
                            &channel_name,
                            &app_id,
                            &app_secret,
                            owner_open_id.as_deref(),
                        );
                        let creds = Credentials {
                            channel_name,
                            block,
                            account: app_id,
                            owner: owner_open_id,
                        };
                        if let Some(s) = guard.get_mut(connect_id) {
                            s.outcome = Some(ConnectOutcome::Granted(creds));
                        }
                        drop(guard);
                        Ok(self.apply_outcome(connect_id, interval).await)
                    }
                }
            }

            ConnectPlatform::Weixin => {
                let (status, new_url) = {
                    let Some(session) = guard.get_mut(connect_id) else {
                        return Err(KernelError::Config(format!(
                            "unknown bind session '{connect_id}'"
                        )));
                    };
                    let FlowState::Weixin { flow, refreshes } = &mut session.state else {
                        return Err(KernelError::Config("bind session kind mismatch".into()));
                    };
                    let status = flow.poll(verify_code).await?;
                    // 过期/被拦就换一张（有限次），换完把新链接带回客户端。
                    let mut new_url = None;
                    if matches!(
                        status,
                        weixin_login::QrStatus::Expired | weixin_login::QrStatus::Blocked
                    ) && *refreshes < weixin_login::MAX_QR_REFRESH
                    {
                        flow.refresh().await?;
                        *refreshes += 1;
                        new_url = Some(flow.url().to_string());
                    }
                    (status, new_url)
                };

                match status {
                    QrStatus::Wait | QrStatus::Scanned | QrStatus::Redirect(_) => {
                        Ok(ConnectPoll::waiting(interval))
                    }
                    QrStatus::NeedVerifyCode => Ok(ConnectPoll::need_verify_code(interval)),
                    QrStatus::Expired | QrStatus::Blocked => match new_url {
                        Some(url) => Ok(ConnectPoll::refreshed(url, interval)),
                        None => Ok(ConnectPoll::expired(interval)),
                    },
                    QrStatus::AlreadyBound => Ok(ConnectPoll::failed(
                        "这个微信 bot 已经绑过本机：配置里的 bot_token 仍然有效",
                        interval,
                    )),
                    QrStatus::Confirmed(creds) => {
                        let block = weixin_login::render_channel_block(&channel_name, &creds);
                        let owner = (!creds.user_id.is_empty()).then_some(creds.user_id);
                        let creds = Credentials {
                            channel_name,
                            block,
                            account: creds.bot_id,
                            owner,
                        };
                        if let Some(s) = guard.get_mut(connect_id) {
                            s.outcome = Some(ConnectOutcome::Granted(creds));
                        }
                        drop(guard);
                        Ok(self.apply_outcome(connect_id, interval).await)
                    }
                }
            }
        }
    }

    /// 对 outcome 中的凭据执行落盘：成功 → `Success`（secret 随之丢弃），
    /// 失败 → `PendingApply`（保留凭据与错误，下次 poll 重试）。
    ///
    /// 落盘路径与 reload 读盘同源（`store.path()` 是配置路径的单点事实源），
    /// 并与 reload 的「读盘 → 换快照」串行：落盘要么先于本次读盘（被读到），
    /// 要么后于换快照（留给下次）——不会被静默架空。
    async fn apply_outcome(&self, connect_id: &str, interval: Duration) -> ConnectPoll {
        let pending = {
            let mut guard = self.sessions.lock().await;
            let Some(session) = guard.get_mut(connect_id) else {
                return ConnectPoll::failed(
                    format!("unknown bind session '{connect_id}'"),
                    interval,
                );
            };
            match session.outcome.take() {
                Some(
                    ConnectOutcome::Granted(creds) | ConnectOutcome::PendingApply { creds, .. },
                ) => {
                    // 占位：写盘在锁外进行，期间的 poll 看到 Applying 就等。
                    session.outcome = Some(ConnectOutcome::Applying);
                    Some(creds)
                }
                Some(other) => {
                    let poll = outcome_to_poll(Some(&other), interval);
                    session.outcome = Some(other);
                    drop(guard);
                    return poll;
                }
                None => None,
            }
        };
        let Some(creds) = pending else {
            // 另一个 poll 刚把凭据取走（或本会话没有待落盘的凭据）：按「还在
            // 进行」处理，客户端下一次轮询会读到写盘结果。
            return ConnectPoll::waiting(interval);
        };

        let path = self.config_store.path().to_path_buf();
        let _guard = self.config_store.reload_lock().await;
        let channel_name = creds.channel_name.clone();
        let block = creds.block.clone();
        let write =
            tokio::task::spawn_blocking(move || apply_platform_block(&path, &channel_name, &block))
                .await;

        let outcome = match write {
            Ok(Ok(_)) => ConnectOutcome::Success {
                account: creds.account,
                owner: creds.owner,
            },
            Ok(Err(e)) => ConnectOutcome::PendingApply {
                error: format!("凭据写配置失败: {e}"),
                creds,
            },
            Err(e) => ConnectOutcome::PendingApply {
                error: format!("apply task join failed: {e}"),
                creds,
            },
        };
        let poll = outcome_to_poll(Some(&outcome), interval);
        // 落盘期间会话可能已被 cancel 丢弃——结果照常返回给本次调用者，
        // 只是不再留存。
        if let Some(s) = self.sessions.lock().await.get_mut(connect_id) {
            s.outcome = Some(outcome);
        }
        poll
    }

    /// 取消并丢弃连接会话。
    pub async fn cancel(&self, connect_id: &str) {
        self.sessions.lock().await.remove(connect_id);
    }

    /// 置位「已触发 daemon 重启」标记，仅第一次调用返回 true——
    /// dispatcher 据此保证重启只触发一次（重复 poll 到 success 不再重启）。
    pub async fn mark_restart_signalled(&self, connect_id: &str) -> bool {
        let mut guard = self.sessions.lock().await;
        match guard.get_mut(connect_id) {
            Some(s) if !s.restart_signalled => {
                s.restart_signalled = true;
                true
            }
            _ => false,
        }
    }

    async fn purge_expired(&self) {
        let mut guard = self.sessions.lock().await;
        guard.retain(|_, s| s.created.elapsed() < SESSION_TTL);
    }

    /// 配置里已有的微信 bot token（新的在前）——扫码时带给服务端，已绑过的
    /// bot 会被认出（`binded_redirect`），免得多扫一遍。读失败按空处理：
    /// 这只是省一步的信息，不该让连接流程失败。
    fn known_weixin_tokens(&self) -> Vec<String> {
        let Ok(content) = std::fs::read_to_string(self.config_store.path()) else {
            return Vec::new();
        };
        let Ok(config) = toml::from_str::<crate::config::Config>(&content) else {
            return Vec::new();
        };
        config
            .channels
            .iter()
            .filter_map(|channel| match &channel.platform {
                crate::channels::PlatformConfig::Weixin { bot_token, .. }
                    if !bot_token.is_empty() =>
                {
                    Some(bot_token.clone())
                }
                _ => None,
            })
            .take(10)
            .collect()
    }
}

fn outcome_to_poll(outcome: Option<&ConnectOutcome>, interval: Duration) -> ConnectPoll {
    let Some(outcome) = outcome else {
        return ConnectPoll::waiting(interval);
    };
    match outcome {
        ConnectOutcome::Success { account, owner } => ConnectPoll {
            status: "success".into(),
            account_id: Some(account.clone()),
            owner_id: owner.clone(),
            ..ConnectPoll::waiting(interval)
        },
        ConnectOutcome::Failed(e) => ConnectPoll::failed(e.clone(), interval),
        ConnectOutcome::PendingApply { creds, error } => ConnectPoll {
            // pending_apply 而非 failed：凭据已拿到、落盘失败会重试，
            // 客户端应继续轮询而不是终止。
            status: "pending_apply".into(),
            account_id: Some(creds.account.clone()),
            owner_id: creds.owner.clone(),
            error: Some(error.clone()),
            ..ConnectPoll::waiting(interval)
        },
        ConnectOutcome::Granted(creds) => ConnectPoll {
            // Granted 是落盘进行中的瞬态——按可重试状态处理，客户端继续轮询。
            status: "pending_apply".into(),
            account_id: Some(creds.account.clone()),
            owner_id: creds.owner.clone(),
            ..ConnectPoll::waiting(interval)
        },
        // 另一个 poll 正在写盘：让它写完，这一个是「还在跑」。
        ConnectOutcome::Applying => ConnectPoll::waiting(interval),
    }
}

/// 飞书的 `[[channels]]` 块。CLI 的 `channel connect feishu` 与连接会话共用
/// 同一个渲染，避免两边写出不一样的字段集。
pub fn feishu_channel_block(
    channel_name: &str,
    app_id: &str,
    app_secret: &str,
    owner_open_id: Option<&str>,
) -> String {
    render_channel_block(
        channel_name,
        ConnectPlatform::Feishu.platform_type(),
        app_id,
        app_secret,
        owner_open_id,
    )
}

/// 把已渲染的 `[[channels]]` 块原位合并进配置：更新本次下发字段（含 `enabled`），保留其余顶层键与注释；
/// `platform` 子表以新块字段为准删未下发旧键。同身份（`platform.type` 相同，飞书还须 `app_id` 相同）下
/// `admin_users` 取并集、名单沿用；换身份时名单清空、`admin_users` 用新块值（新块未下发则清空）。写前留 `<文件名>.bak`，
/// 返回 `"replaced"`（同名合并）或 `"appended"`（新增）。
pub fn apply_platform_block(
    config_path: &std::path::Path,
    channel_name: &str,
    block: &str,
) -> Result<&'static str> {
    // 仅「文件不存在」按空配置处理；读失败（权限/IO）直接报错，绝不
    // 以空文本为基础覆盖用户配置。
    let text = match std::fs::read_to_string(config_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(KernelError::Config(format!(
                "read config {}: {e}",
                config_path.display()
            )))
        }
    };
    let (new_text, action) = upsert_channel(&text, channel_name, block)?;
    // 备份是安全网不是硬门槛：失败（如只读目录）只告警不阻断——
    // 真正的写入仍走 atomic_write，不会撕裂。
    let backup = backup_path(config_path);
    if !text.is_empty() {
        if let Err(e) = write_private_file(&backup, &text) {
            tracing::warn!("connect: 备份配置到 {} 失败：{e}", backup.display());
        }
    }
    crate::config::Config::set_kernel_config_at(config_path, &new_text)?;
    Ok(action)
}

/// 备份路径：配置文件名后追加 `.bak`（`config.toml` → `config.toml.bak`），
/// 对任意扩展名的配置路径都成立。不带命令名：备份就是备份，将来别的写配置
/// 路径要用同一个名字。
fn backup_path(config_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = config_path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_default();
    name.push(".bak");
    config_path.with_file_name(name)
}

// ── [[channels]] 合并写入（toml_edit 保留注释与排版）──

/// 写含 secret 的私有文件：unix 下 0600（备份含 `app_secret` 明文，不能落
/// umask 默认的 0644）；Windows 无 unix mode 语义，按用户目录默认 ACL
/// 写入。
#[cfg(unix)]
pub(crate) fn write_private_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` 只在创建时生效：覆盖一份已存在的 0644 文件（比如用户自己 cp 的
    // 同名备份）后权限不会跟着收，而里面是凭据明文，所以显式再设一次。
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(content.as_bytes())
}

#[cfg(windows)]
pub(crate) fn write_private_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    std::fs::write(path, content)
}

const CHANNELS_HEADER: &str = "[[channels]]";

fn render_channel_block(
    name: &str,
    platform_type: &str,
    app_id: &str,
    app_secret: &str,
    admin_open_id: Option<&str>,
) -> String {
    use std::fmt::Write as _;
    let mut out = format!("{CHANNELS_HEADER}\nname = \"{name}\"\nenabled = true\n");
    if let Some(oid) = admin_open_id {
        let _ = writeln!(out, "admin_users = [\"{oid}\"]");
    }
    let _ = write!(
        out,
        "\n[channels.platform]\ntype = \"{platform_type}\"\napp_id = \"{app_id}\"\napp_secret = \"{app_secret}\"\n"
    );
    out
}

/// 同名原位合并、无同名追加（支持 `[[channels]]` 与内联表数组 `channels = [...]`），
/// 返回 `(新文本, "replaced" | "appended")`。
fn upsert_channel(text: &str, name: &str, new_block: &str) -> Result<(String, &'static str)> {
    let mut doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| KernelError::Config(format!("parse config TOML: {e}")))?;
    let block_doc = new_block
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| KernelError::Config(format!("parse channel block TOML: {e}")))?;
    let new_table = block_doc
        .get("channels")
        .and_then(toml_edit::Item::as_array_of_tables)
        .and_then(|a| a.get(0))
        .ok_or_else(|| KernelError::Config("channel block missing [[channels]]".into()))?;

    let item = doc
        .as_table_mut()
        .entry("channels")
        .or_insert(toml_edit::Item::ArrayOfTables(
            toml_edit::ArrayOfTables::new(),
        ));
    if item.is_array() && item.as_array().is_some_and(toml_edit::Array::is_empty) {
        *item = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    if let Some(arr) = item.as_array_of_tables_mut() {
        let pos = arr
            .iter()
            .position(|t| t.get("name").and_then(toml_edit::Item::as_str) == Some(name));
        let action = match pos {
            Some(idx) => {
                let existing = arr.get_mut(idx).expect("index from position");
                merge_channel_table(existing, new_table, false);
                "replaced"
            }
            None => {
                arr.push(new_table.clone());
                "appended"
            }
        };
        renumber_table_positions(&mut doc);
        return Ok((doc.to_string(), action));
    }
    if let Some(arr) = item.as_array_mut() {
        if !arr.iter().all(|v| v.as_inline_table().is_some()) {
            return Err(KernelError::Config(
                "config 'channels' is not an array of tables (contains non-table elements)".into(),
            ));
        }
        let pos = arr.iter().position(|v| {
            v.as_inline_table()
                .and_then(|t| t.get("name"))
                .and_then(toml_edit::Value::as_str)
                == Some(name)
        });
        let action = match pos {
            Some(idx) => {
                let inline = arr
                    .get_mut(idx)
                    .and_then(toml_edit::Value::as_inline_table_mut)
                    .expect("index from inline position");
                merge_channel_table(inline, new_table, true);
                "replaced"
            }
            None => {
                let inline = table_to_inline(new_table);
                arr.push(toml_edit::Value::InlineTable(inline));
                "appended"
            }
        };
        renumber_table_positions(&mut doc);
        return Ok((doc.to_string(), action));
    }
    Err(KernelError::Config(
        "config 'channels' is not an array of tables".into(),
    ))
}

fn table_to_inline(table: &toml_edit::Table) -> toml_edit::InlineTable {
    let mut out = toml_edit::InlineTable::new();
    for (key, item) in table {
        let val = match item {
            toml_edit::Item::Value(v) => v.clone(),
            toml_edit::Item::Table(t) => toml_edit::Value::InlineTable(table_to_inline(t)),
            _ => continue,
        };
        out.insert(key, val);
    }
    out
}

const ACL_LIST_KEYS: [&str; 5] = [
    "allowed_users",
    "allowed_chats",
    "chat_users",
    "blocked_users",
    "blocked_chats",
];

fn same_channel_identity(
    existing: &dyn toml_edit::TableLike,
    new_table: &dyn toml_edit::TableLike,
) -> bool {
    let (Some(old_p), Some(new_p)) = (
        existing
            .get("platform")
            .and_then(toml_edit::Item::as_table_like),
        new_table
            .get("platform")
            .and_then(toml_edit::Item::as_table_like),
    ) else {
        return false;
    };
    let (Some(old_ty), Some(new_ty)) = (
        old_p.get("type").and_then(toml_edit::Item::as_str),
        new_p.get("type").and_then(toml_edit::Item::as_str),
    ) else {
        return false;
    };
    if old_ty.is_empty() || old_ty != new_ty {
        return false;
    }
    if new_ty == "feishu" {
        let (Some(a), Some(b)) = (
            old_p.get("app_id").and_then(toml_edit::Item::as_str),
            new_p.get("app_id").and_then(toml_edit::Item::as_str),
        ) else {
            return false;
        };
        return !a.is_empty() && a == b;
    }
    true
}

fn merge_channel_table(
    existing: &mut dyn toml_edit::TableLike,
    new_table: &dyn toml_edit::TableLike,
    inline_channel: bool,
) {
    let same_identity = same_channel_identity(existing, new_table);
    if !same_identity {
        for key in ACL_LIST_KEYS {
            existing.remove(key);
        }
    }
    for (key, item) in new_table.iter() {
        match key {
            "name" => {}
            "admin_users" if same_identity => merge_admin_users(existing, item, inline_channel),
            "admin_users" => {
                set_item_preserving_decor(existing, "admin_users", item, inline_channel);
            }
            "platform" => merge_platform_item(existing, item, inline_channel),
            _ => set_item_preserving_decor(existing, key, item, inline_channel),
        }
    }
    if !same_identity && new_table.get("admin_users").is_none() {
        existing.remove("admin_users");
    }
}

fn merge_admin_users(
    existing: &mut dyn toml_edit::TableLike,
    new_item: &toml_edit::Item,
    inline_channel: bool,
) {
    let Some(new_arr) = new_item.as_array() else {
        set_item_preserving_decor(existing, "admin_users", new_item, inline_channel);
        return;
    };
    if let Some(arr) = existing
        .get_mut("admin_users")
        .and_then(toml_edit::Item::as_array_mut)
    {
        for val in new_arr.iter() {
            let Some(s) = val.as_str() else { continue };
            if !arr.iter().any(|v| v.as_str() == Some(s)) {
                arr.push(s);
            }
        }
    } else {
        insert_item(existing, "admin_users", new_item.clone(), inline_channel);
    }
}

/// `platform` 子表以本次下发字段为准：删掉新块未带的旧键（如 `base_url` 省略时回落默认
/// 基址），写入新键并保留已有行内注释；复用原表/内联表容器保留表头与内联形式。
fn merge_platform_item(
    existing: &mut dyn toml_edit::TableLike,
    new_item: &toml_edit::Item,
    inline_channel: bool,
) {
    let Some(new_plat) = new_item.as_table_like() else {
        set_item_preserving_decor(existing, "platform", new_item, inline_channel);
        return;
    };
    let old_inline = existing
        .get("platform")
        .is_some_and(|p| p.as_inline_table().is_some());
    if let Some(old) = existing
        .get_mut("platform")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        let stale: Vec<String> = old
            .iter()
            .map(|(k, _)| k.to_string())
            .filter(|k| new_plat.get(k).is_none())
            .collect();
        for key in stale {
            old.remove(&key);
        }
        for (key, item) in new_plat.iter() {
            set_item_preserving_decor(old, key, item, old_inline);
        }
    } else {
        insert_item(existing, "platform", new_item.clone(), inline_channel);
    }
}

/// `toml_edit` 编码按 `Table::position` 全局排序输出表；按文档顺序（先父后子）重编号，
/// 防 clone/新建子表带旧 position 错位到其他 `[[channels]]` 后面。
fn renumber_table_positions(doc: &mut toml_edit::DocumentMut) {
    fn table(t: &mut toml_edit::Table, next: &mut isize) {
        t.set_position(Some(*next));
        *next += 1;
        for (_, child) in t.iter_mut() {
            item(child, next);
        }
    }
    fn item(it: &mut toml_edit::Item, next: &mut isize) {
        if let Some(t) = it.as_table_mut() {
            table(t, next);
        } else if let Some(aot) = it.as_array_of_tables_mut() {
            for t in aot.iter_mut() {
                table(t, next);
            }
        }
    }
    let mut next = 0;
    for (_, it) in doc.iter_mut() {
        item(it, &mut next);
    }
}

fn set_item_preserving_decor(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    item: &toml_edit::Item,
    inline_table: bool,
) {
    if let Some(existing) = table.get_mut(key) {
        if let (Some(old_v), Some(new_v)) = (existing.as_value(), item.as_value()) {
            let mut nv = new_v.clone();
            *nv.decor_mut() = old_v.decor().clone();
            *existing = toml_edit::Item::Value(nv);
            return;
        }
    }
    insert_item(table, key, item.clone(), inline_table);
}

// InlineTable 内子表用内联值存放，避免 TableLike::insert 对 Item::Table 的 unwrap panic。
fn insert_item(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    item: toml_edit::Item,
    inline_table: bool,
) {
    let item = if inline_table {
        match item {
            toml_edit::Item::Table(t) => {
                toml_edit::Item::Value(toml_edit::Value::InlineTable(table_to_inline(&t)))
            }
            other => other,
        }
    } else {
        item
    };
    if let Some(slot) = table.get_mut(key) {
        *slot = item;
    } else {
        table.entry(key).or_insert(item);
    }
}

async fn http_call(
    base_url: &str,
    action: &str,
    extra: &[(&str, &str)],
) -> Result<serde_json::Value> {
    let mut params = Vec::with_capacity(extra.len() + 1);
    params.push(("action", action));
    params.extend_from_slice(extra);
    let client = crate::utils::http::http_client_builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| KernelError::Config(format!("http client: {e}")))?;
    let resp = client
        .post(format!("{base_url}/oauth/v1/app/registration"))
        .form(&params)
        .send()
        .await
        .map_err(|e| KernelError::Config(format!("bind {action} request: {e}")))?;
    // 业务错误（authorization_pending/slow_down/...）也走非 2xx + JSON
    // body，故不按 status 截断——只要 body 是 JSON 就交给上层按 error 字段
    // 分支；仅网络层失败与非法 JSON 才算错误。
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| KernelError::Config(format!("bind {action} bad json: {e}")))?;
    Ok(body)
}
