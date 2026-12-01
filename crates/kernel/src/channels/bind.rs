//! 扫码绑定渠道（`/bind feishu`）：设备授权流程申请绑定链接，用户扫码
//! 授权后平台自动创建机器人并下发凭据，内核写入 `[[channels]]` 配置。
//!
//! 流程（契约参照 dsh-im-connect src/channels/qr/feishu.ts）：
//! `POST {accounts}/oauth/v1/app/registration`，form 表单三个 action——
//! `init` → `begin`（拿 `device_code` + `verification_uri_complete`）→
//! `poll`（授权后返回 `client_id`/`client_secret`/`user_info.open_id`）。
//! 凭据只在内存流转，不写日志。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::types::{KernelError, Result};

/// config 读-改-写的进程内互斥：`apply_credentials` 与 `remove_channel`
/// 都是「读全文 → 改 → 原子写」，不串行的话并发两方各自基于旧快照写回，
/// 后到者静默丢掉先到者的更新。跨进程并发（两个本地模式 CLI 同时写）
/// 不在此锁覆盖范围——正常部署里 daemon 是唯一写者。
static CONFIG_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
#[path = "bind_test.rs"]
mod tests;

const ACCOUNTS_FEISHU: &str = "https://accounts.feishu.cn";
const ACCOUNTS_LARK: &str = "https://accounts.larksuite.com";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// 绑定会话整体保留时长（略长于二维码 1h 有效期，过期清理）
const SESSION_TTL: Duration = Duration::from_secs(3700);

/// 绑定目标平台。wire 传入的字符串在 begin 边界解析成类型，落盘时的
/// 通道名与 platform type 都从会话里的该值派生——新增平台时不会出现
/// 「begin 收了参数、落盘写死 feishu」的脱节。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindPlatform {
    Feishu,
}

impl BindPlatform {
    fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "feishu" => Ok(Self::Feishu),
            _ => Err(KernelError::Config(format!(
                "platform '{s}' does not support QR binding"
            ))),
        }
    }

    /// `[[channels]]` 块里的 platform type。
    fn platform_type(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
        }
    }

    /// 默认通道名（`<platform>-bot`）。
    fn default_channel_name(self) -> String {
        format!("{}-bot", self.platform_type())
    }
}

/// 进行中的绑定会话（`bind_id` 索引，daemon 级单例持有）
pub struct BindSession {
    platform: BindPlatform,
    /// 落盘目标通道名——begin 时解析固化（显式指定或自动编号），
    /// apply 不再回读平台缺省名。
    channel_name: String,
    /// begin 解析时该名字是否已存在于 config（force 换绑）。落盘时据此
    /// 识别并发绑定撞名：begin 时不存在、落盘时却存在 = 另一个会话抢先
    /// 落盘，拒绝覆盖（否则双方凭据互相覆盖且都显示成功）。
    name_was_present: bool,
    /// cancel 旗标：`cancel`/`cancel_by_channel_name` 置位。已进入
    /// `spawn_blocking` 的落盘任务在写盘锁内检查它，取消后的写回被拦截
    /// （仅删会话记录挡不住已出队的阻塞任务）。
    cancelled: Arc<AtomicBool>,
    device_code: String,
    base_url: String,
    expires_at: Instant,
    poll_interval: Duration,
    /// 绑定结果状态机：`Granted`（凭据到手待落盘）→ `Success` / `PendingApply` /
    /// `Failed`；终态保留供后续 poll 重放（success 后前端可能再拉一次）
    outcome: Option<BindOutcome>,
    /// daemon 重启只触发一次（dispatcher 据 `mark_restart_signalled` 判定）
    restart_signalled: bool,
    created: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindDomain {
    Feishu,
    Lark,
}

impl BindDomain {
    fn accounts_base(self) -> &'static str {
        match self {
            Self::Feishu => ACCOUNTS_FEISHU,
            Self::Lark => ACCOUNTS_LARK,
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "feishu" => Ok(Self::Feishu),
            "lark" => Ok(Self::Lark),
            other => Err(KernelError::Config(format!(
                "unknown bind domain '{other}' (expected feishu|lark)"
            ))),
        }
    }
}

/// begin 的返回（wire 载荷）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindBegin {
    pub bind_id: String,
    pub url: String,
    pub expires_in_secs: u64,
    pub poll_interval_ms: u64,
    /// 解析后的落盘通道名（前端展示「将保存为 …」）。旧 daemon 不返回
    /// 此字段，serde default 兼容。
    #[serde(default)]
    pub channel_name: String,
}

/// poll 的返回（wire 载荷）。`status`: waiting/success/expired/failed/
/// `pending_apply`（凭据已拿到但写配置失败，重试中——客户端继续轮询）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindPoll {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_open_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub poll_interval_ms: u64,
}

enum BindOutcome {
    /// 凭据已拿到、尚未落盘——瞬态，紧随其后的 apply 会转成下面三种之一。
    /// secret 只在本变体与 `PendingApply` 中留存，写盘成功即丢弃。
    Granted {
        app_id: String,
        app_secret: String,
        owner_open_id: Option<String>,
    },
    /// 已拿到凭据但写配置失败——凭据保留在内存，重复 poll 重试落盘。
    PendingApply {
        app_id: String,
        app_secret: String,
        owner_open_id: Option<String>,
        error: String,
    },
    /// 凭据已写入配置（secret 不再留存）。
    Success {
        app_id: String,
        owner_open_id: Option<String>,
    },
    Failed(String),
}

/// 绑定会话表。daemon 级单例（Kernel 持有），进程内存即可——绑定是
/// 分钟级一次性流程，daemon 重启丢弃可接受（前端重新 /bind 即可）。
#[derive(Default)]
pub struct BindSessions {
    sessions: Mutex<HashMap<String, BindSession>>,
}

impl BindSessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// 申请绑定链接。`platform` 当前仅支持 "feishu"；`domain` 缺省 feishu。
    /// `name` 缺省时按现有 `[[channels]]` 块自动编号（feishu-bot、
    /// feishu-bot-2…）；显式 name 与现有块重名时需 `force`（re-bind
    /// 换凭据，落盘原位替换）。
    pub async fn begin(
        &self,
        platform: &str,
        domain: Option<&str>,
        name: Option<&str>,
        force: bool,
    ) -> Result<BindBegin> {
        let platform = BindPlatform::parse(platform)?;
        let domain = BindDomain::parse(domain.unwrap_or("feishu"))?;
        self.purge_expired();

        // 通道名在 begin 边界解析固化。读 config 失败（权限/IO）直接
        // 报错——名字解析依赖现有块列表，不能拿空文本猜。
        let config_path = crate::config::Config::write_path();
        let config_text = match tokio::fs::read_to_string(&config_path).await {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(KernelError::Config(format!(
                    "read config {}: {e}",
                    config_path.display()
                )))
            }
        };
        let (channel_name, name_was_present) =
            resolve_channel_name(&config_text, platform, name, force)?;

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
        // 飞书官方 SDK 契约：launcher 链接必须携带 from=sdk&tp=sdk&source=…。
        // 裸 user_code 链接在飞书 App 扫一扫会被退回主页，在浏览器打开也
        // 无法走完 PersonalAgent 创建回调（poll 永远 authorization_pending）。
        let url = with_sdk_source_params(&url);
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

        let bind_id = format!("bind_{}", ulid::Ulid::new());
        let session = BindSession {
            platform,
            channel_name: channel_name.clone(),
            name_was_present,
            cancelled: Arc::new(AtomicBool::new(false)),
            device_code,
            base_url: base.to_string(),
            expires_at: Instant::now() + Duration::from_secs(expires_in),
            poll_interval: Duration::from_secs(interval),
            outcome: None,
            restart_signalled: false,
            created: Instant::now(),
        };
        self.sessions
            .lock()
            .unwrap()
            .insert(bind_id.clone(), session);
        Ok(BindBegin {
            bind_id,
            url,
            expires_in_secs: expires_in,
            poll_interval_ms: interval * 1000,
            channel_name,
        })
    }

    /// 轮询一次。拿到凭据即写配置（重启由 daemon dispatcher 在 success
    /// 后额外触发，仅一次）；重复 poll 返回同一终态，幂等。
    pub async fn poll(&self, bind_id: &str) -> Result<BindPoll> {
        // 先取出需要的字段，锁不跨 await
        let (device_code, base_url, interval, expired) = {
            let sessions = self.sessions.lock().unwrap();
            let s = sessions
                .get(bind_id)
                .ok_or_else(|| KernelError::Config(format!("unknown bind session '{bind_id}'")))?;
            (
                s.device_code.clone(),
                s.base_url.clone(),
                s.poll_interval,
                Instant::now() >= s.expires_at,
            )
        };

        // 已有终态/待落盘凭据：不再向平台 poll，直接重放结果
        if let Some(poll) = self.replay_outcome(bind_id, interval).await {
            return Ok(poll);
        }
        if expired {
            return Ok(expired_poll(interval));
        }

        let r = http_call(&base_url, "poll", &[("device_code", &device_code)]).await?;
        // tenant_brand=lark → 后续 poll 切国际版域名
        let brand = r
            .pointer("/user_info/tenant_brand")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let new_base = if brand == "lark" && base_url != ACCOUNTS_LARK {
            ACCOUNTS_LARK.to_string()
        } else {
            base_url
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
            let outcome = BindOutcome::Granted {
                app_id: app_id.to_string(),
                app_secret: app_secret.to_string(),
                owner_open_id: owner,
            };
            self.store_outcome(bind_id, new_base, outcome);
            // 凭据落盘（daemon 与本地 in-process kernel 共用此路径；重启
            // 由 daemon dispatcher 额外触发）。写失败不丢凭据——outcome
            // 转为 PendingApply，后续 poll 重试落盘，前端能看到失败原因。
            return Ok(self.apply_outcome(bind_id, interval).await);
        }

        let err = r.get("error").and_then(|v| v.as_str()).unwrap_or("");
        match err {
            "" | "authorization_pending" => {
                // 既无凭据也无 error：可能是正常 pending，也可能是平台返回了
                // {code, msg} / {error_description} 等未识别结构。不能把异常
                // 静默吞成 waiting——提取可读摘要放进 detail 供前端展示。
                let hint = poll_pending_hint(&r);
                Ok(BindPoll {
                    status: "waiting".into(),
                    app_id: None,
                    owner_open_id: None,
                    error: hint,
                    poll_interval_ms: interval.as_millis() as u64,
                })
            }
            "slow_down" => Ok(BindPoll {
                status: "waiting".into(),
                app_id: None,
                owner_open_id: None,
                error: None,
                poll_interval_ms: (interval + Duration::from_secs(5)).as_millis() as u64,
            }),
            "access_denied" => {
                let outcome = BindOutcome::Failed("用户拒绝授权".into());
                let poll = outcome_to_poll(&outcome, interval);
                self.store_outcome(bind_id, new_base, outcome);
                Ok(poll)
            }
            "expired_token" => Ok(expired_poll(interval)),
            other => {
                let outcome = BindOutcome::Failed(other.to_string());
                let poll = outcome_to_poll(&outcome, interval);
                self.store_outcome(bind_id, new_base, outcome);
                Ok(poll)
            }
        }
    }

    /// 记录绑定结果状态（Granted/Failed），供后续 poll 重放或重试落盘。
    /// 仅在尚无 outcome 时写入（先到者赢）：平台分支只在 outcome 为
    /// None 时才会到达，但并发首次 poll 可能都在 replay 看到 None、
    /// 先后打到平台——后到者的平台错误不得覆盖先到者已推进的状态
    /// （否则可能用 error 盖掉已落盘的 Success）。
    fn store_outcome(&self, bind_id: &str, base_url: String, outcome: BindOutcome) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(s) = sessions.get_mut(bind_id) {
            if s.outcome.is_none() {
                s.base_url = base_url;
                s.outcome = Some(outcome);
            }
        }
    }

    /// 重放已有 outcome。终态（Success/Failed）直接重放；Granted 与
    /// PendingApply（凭据已拿到但落盘未完成/失败）走 apply 重试写配置——
    /// 写配置失败不该让凭据烂在内存里。
    async fn replay_outcome(&self, bind_id: &str, interval: Duration) -> Option<BindPoll> {
        let is_terminal = {
            let sessions = self.sessions.lock().unwrap();
            let outcome = sessions.get(bind_id)?.outcome.as_ref()?;
            matches!(
                outcome,
                BindOutcome::Success { .. } | BindOutcome::Failed(_)
            )
        };
        if is_terminal {
            let sessions = self.sessions.lock().unwrap();
            let outcome = sessions.get(bind_id)?.outcome.as_ref()?;
            return Some(outcome_to_poll(outcome, interval));
        }
        Some(self.apply_outcome(bind_id, interval).await)
    }

    /// 对 outcome 中的凭据执行落盘：成功 → `Success`（secret 随之丢弃），
    /// 失败 → `PendingApply`（保留凭据与错误，下次 poll 重试）。
    /// 返回给前端的 `BindPoll`。
    ///
    /// 锁内只取凭据快照，文件 I/O 在锁外（`spawn_blocking`）执行：并发
    /// poll 在落盘窗口内会看到 `Granted`/`PendingApply` 而加入重试——同内容
    /// 原子写幂等，后写覆盖先写，结果一致。
    async fn apply_outcome(&self, bind_id: &str, interval: Duration) -> BindPoll {
        let (
            channel_name,
            name_was_present,
            cancelled,
            platform_type,
            app_id,
            app_secret,
            owner_open_id,
        ) = {
            let sessions = self.sessions.lock().unwrap();
            let Some(s) = sessions.get(bind_id) else {
                return outcome_to_poll(
                    &BindOutcome::Failed(format!("unknown bind session '{bind_id}'")),
                    interval,
                );
            };
            match s.outcome.as_ref() {
                Some(
                    BindOutcome::Granted {
                        app_id,
                        app_secret,
                        owner_open_id,
                    }
                    | BindOutcome::PendingApply {
                        app_id,
                        app_secret,
                        owner_open_id,
                        ..
                    },
                ) => (
                    s.channel_name.clone(),
                    s.name_was_present,
                    Arc::clone(&s.cancelled),
                    s.platform.platform_type(),
                    app_id.clone(),
                    app_secret.clone(),
                    owner_open_id.clone(),
                ),
                Some(other) => return outcome_to_poll(other, interval),
                None => {
                    return outcome_to_poll(
                        &BindOutcome::Failed("bind session has no outcome".into()),
                        interval,
                    )
                }
            }
        };

        let path = crate::config::Config::write_path();
        // 凭据快照移入阻塞任务，完成后随结果归还，避免额外克隆。
        let joined = tokio::task::spawn_blocking(move || {
            let r = apply_credentials(
                &path,
                &channel_name,
                platform_type,
                &app_id,
                &app_secret,
                owner_open_id.as_deref(),
                !name_was_present,
                Some(&cancelled),
            );
            (app_id, app_secret, owner_open_id, r)
        })
        .await;
        let (app_id, app_secret, owner_open_id, applied) = match joined {
            Ok(t) => t,
            // join 失败（任务 panic）拿不到归还的凭据，但会话里的
            // Granted/PendingApply 仍持有凭据，下次 poll 会重试——
            // 按可重试状态返回。
            Err(e) => {
                return BindPoll {
                    status: "pending_apply".into(),
                    app_id: None,
                    owner_open_id: None,
                    error: Some(format!("apply task join failed: {e}")),
                    poll_interval_ms: interval.as_millis() as u64,
                }
            }
        };
        let applied = applied.map(|_| ()).map_err(|e| e.to_string());

        let outcome = match applied {
            Ok(()) => BindOutcome::Success {
                app_id,
                owner_open_id,
            },
            Err(e) => BindOutcome::PendingApply {
                app_id,
                app_secret,
                owner_open_id,
                error: format!("凭据写配置失败: {e}"),
            },
        };
        let poll = outcome_to_poll(&outcome, interval);
        // 落盘期间会话可能已被 cancel 丢弃——结果照常返回给本次调用者，
        // 只是不再留存。
        if let Some(s) = self.sessions.lock().unwrap().get_mut(bind_id) {
            s.outcome = Some(outcome);
        }
        poll
    }

    /// 取消并丢弃绑定会话。置位 cancel 旗标：已进入 `spawn_blocking`
    /// 的落盘任务会在写盘锁内看到它并中止（见 `apply_credentials`）。
    pub fn cancel(&self, bind_id: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(s) = sessions.remove(bind_id) {
            s.cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// 丢弃指定通道名的全部在途会话（`ChannelRemove` 前调用，防止
    /// 渠道删除后又被在途 QR 流程写回；与 `remove_channel` 共用
    /// `CONFIG_WRITE_LOCK`，写回要么先于删除完成、要么被旗标拦截）。
    pub fn cancel_by_channel_name(&self, channel_name: &str) {
        self.sessions.lock().unwrap().retain(|_, s| {
            if s.channel_name == channel_name {
                s.cancelled.store(true, Ordering::SeqCst);
                false
            } else {
                true
            }
        });
    }

    /// 置位「已触发 daemon 重启」标记，仅第一次调用返回 true——
    /// dispatcher 据此保证重启只触发一次（重复 poll 到 success 不再重启）。
    pub fn mark_restart_signalled(&self, bind_id: &str) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get_mut(bind_id) {
            Some(s) if !s.restart_signalled => {
                s.restart_signalled = true;
                true
            }
            _ => false,
        }
    }

    fn purge_expired(&self) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, s| s.created.elapsed() < SESSION_TTL);
    }
}

/// 为飞书 launcher 验证链接追加官方 SDK 要求的来源参数
/// （`from=sdk&tp=sdk&source=yomi`），保留服务端已有的全部查询参数。
/// 若平台未来已自带 `from`/`tp` 则尊重原值不重复添加。
fn with_sdk_source_params(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return raw.to_string();
    };
    let existing: std::collections::HashSet<String> =
        url.query_pairs().map(|(k, _)| k.into_owned()).collect();
    let missing: Vec<_> = [("from", "sdk"), ("tp", "sdk"), ("source", "yomi")]
        .into_iter()
        .filter(|(k, _)| !existing.contains(*k))
        .collect();
    if !missing.is_empty() {
        url.query_pairs_mut().extend_pairs(missing);
    }
    url.to_string()
}

/// 从「无凭据且无顶层 error」的 poll 响应里提取排障线索。
/// 标准 RFC 8628 pending 响应为 `{"error":"authorization_pending"}`，
/// 返回 None；其余结构（如飞书业务错误 `{code, msg}` 或
/// `error_description`）返回摘要，避免被静默当成 waiting 无限转圈。
fn poll_pending_hint(r: &serde_json::Value) -> Option<String> {
    if r.get("error")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    for key in ["error_description", "msg", "message"] {
        if let Some(s) = r.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() && s != "authorization_pending" {
                return Some(s.to_string());
            }
        }
    }
    if let Some(code) = r.get("code").and_then(|v| v.as_i64()) {
        if code != 0 {
            return Some(format!("platform returned code={code}"));
        }
    }
    // 既非标准 pending 也非已知错误结构：给出字段名提示（不含值，防泄露）
    let keys: Vec<&str> = r
        .as_object()
        .map(|o| o.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if keys.is_empty() || (keys.len() == 1 && keys[0] == "error") {
        None
    } else {
        Some(format!(
            "unrecognized poll response (fields: {})",
            keys.join(",")
        ))
    }
}

fn expired_poll(interval: Duration) -> BindPoll {
    BindPoll {
        status: "expired".into(),
        app_id: None,
        owner_open_id: None,
        error: Some("二维码已过期".into()),
        poll_interval_ms: interval.as_millis() as u64,
    }
}

fn outcome_to_poll(outcome: &BindOutcome, interval: Duration) -> BindPoll {
    let ms = interval.as_millis() as u64;
    match outcome {
        BindOutcome::Success {
            app_id,
            owner_open_id,
            ..
        } => BindPoll {
            status: "success".into(),
            app_id: Some(app_id.clone()),
            owner_open_id: owner_open_id.clone(),
            error: None,
            poll_interval_ms: ms,
        },
        BindOutcome::Failed(e) => BindPoll {
            status: "failed".into(),
            app_id: None,
            owner_open_id: None,
            error: Some(e.clone()),
            poll_interval_ms: ms,
        },
        BindOutcome::PendingApply {
            app_id,
            owner_open_id,
            error,
            ..
        } => BindPoll {
            // pending_apply 而非 failed：凭据已拿到、落盘失败会重试，
            // 客户端应继续轮询而不是终止。
            status: "pending_apply".into(),
            app_id: Some(app_id.clone()),
            owner_open_id: owner_open_id.clone(),
            error: Some(error.clone()),
            poll_interval_ms: ms,
        },
        BindOutcome::Granted { .. } => BindPoll {
            // Granted 是落盘进行中的瞬态（正常路径不会对外呈现）——按
            // 可重试状态处理，客户端继续轮询即可拿到终态。
            status: "pending_apply".into(),
            app_id: None,
            owner_open_id: None,
            error: None,
            poll_interval_ms: ms,
        },
    }
}

/// 把绑定凭据写入 config.toml 的 `[[channels]]` 块，随后触发 daemon 重启。
/// 写前留 `config.toml.bind-bak` 备份。`channel_name` 与 `platform_type`
/// 由调用方从绑定平台派生。返回替换/追加动作。
///
/// 同名块已存在（force 换绑）时**只原位重写** `[channels.platform]` 子表的
/// `type`/`app_id`/`app_secret`——`enabled`、allow/block 列表、`admin_users`
/// 等访问控制与块内注释逐字节保留（整块替换会把它们一起冲掉，被 disable
/// 的渠道还会换绑后自动上线）。
///
/// `expect_fresh`（begin 时名字尚不存在）为真而落盘时名字已出现 = 另一个
/// 绑定会话抢先落盘，拒绝覆盖并报错。`cancelled` 旗标在写盘锁内检查，
/// 取消（含 `ChannelRemove` 联动）后不再写回。
pub fn apply_credentials(
    config_path: &std::path::Path,
    channel_name: &str,
    platform_type: &str,
    app_id: &str,
    app_secret: &str,
    admin_open_id: Option<&str>,
    expect_fresh: bool,
    cancelled: Option<&AtomicBool>,
) -> Result<&'static str> {
    let _write_guard = CONFIG_WRITE_LOCK.lock().unwrap();
    if cancelled.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(KernelError::Config(format!(
            "bind session for channel '{channel_name}' was cancelled; credentials not written"
        )));
    }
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
    let appeared_meanwhile = expect_fresh
        && (text_channel_names(&text).contains(channel_name)
            || toml_channel_names(&text).contains(channel_name));
    if appeared_meanwhile {
        return Err(KernelError::Config(format!(
            "channel '{channel_name}' appeared in config while binding (concurrent \
             bind?); refusing to overwrite — bind again to pick a fresh name"
        )));
    }
    let (new_text, action) = upsert_credentials(
        &text,
        channel_name,
        platform_type,
        app_id,
        app_secret,
        admin_open_id,
    )?;
    // 备份是安全网不是硬门槛：失败（如只读目录）只告警不阻断——
    // 真正的写入仍走 atomic_write，不会撕裂。
    let backup = backup_path(config_path);
    if !text.is_empty() {
        if let Err(e) = write_private_file(&backup, &text) {
            tracing::warn!("bind: backup config to {} failed: {e}", backup.display());
        }
    }
    crate::config::Config::set_kernel_config_at(config_path, &new_text)?;
    Ok(action)
}

/// 备份路径：配置文件名后追加 `.bind-bak`（`config.toml` →
/// `config.toml.bind-bak`），对任意扩展名的配置路径都成立。
fn backup_path(config_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = config_path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_default();
    name.push(".bind-bak");
    config_path.with_file_name(name)
}

// ── [[channels]] 文本级 upsert（移植自 feishu-bind，逐字节保留其他内容）──

/// 通道名合法性：小写字母/数字/中划线，字母或数字开头，最长 32——
/// TOML basic string 与日志/卡片展示双安全。
fn valid_channel_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// 自动编号：`feishu-bot` 起，占用则 `feishu-bot-2`、`-3`…首个空位。
fn auto_channel_name(existing: &std::collections::HashSet<String>, base: &str) -> String {
    if !existing.contains(base) {
        return base.to_string();
    }
    let mut n: u32 = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// toml 视角的 `[[channels]]` 名称集合（与 `list_channel_configs` 同源）。
/// 文本扫描（`find_channel_blocks`）认不出的写法（行尾注释、字面字符串
/// 等）由它兜底——两个视角取并集，避免「列表看得见、upsert 认不出」的
/// 双解析漂移。config 已损坏（toml 解析失败）时返回空集：文本扫描仍
/// 可用，写盘前的 `validate_editable_config` 会拦住坏配置。
fn toml_channel_names(text: &str) -> std::collections::HashSet<String> {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return std::collections::HashSet::new();
    };
    value
        .get("channels")
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|ch| ch.get("name").and_then(|n| n.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 文本扫描视角的 `[[channels]]` 名称集合（upsert/remove 能定位的块）。
fn text_channel_names(text: &str) -> std::collections::HashSet<String> {
    find_channel_blocks(text)
        .into_iter()
        .filter_map(|(_, _, name)| name)
        .collect()
}

/// 解析落盘通道名：显式 name 校验合法性、重名需 force（re-bind）；
/// 缺省按现有块（含 disabled）自动编号。占用集合取文本扫描与 toml
/// 解析的并集。返回 `(名字, begin 时是否已存在)`——后者供落盘时的
/// 并发撞名守卫使用。
fn resolve_channel_name(
    config_text: &str,
    platform: BindPlatform,
    requested: Option<&str>,
    force: bool,
) -> Result<(String, bool)> {
    let text_names = text_channel_names(config_text);
    let toml_names = toml_channel_names(config_text);
    let existing: std::collections::HashSet<String> =
        text_names.union(&toml_names).cloned().collect();
    match requested {
        Some(name) => {
            if !valid_channel_name(name) {
                return Err(KernelError::Config(format!(
                    "invalid channel name '{name}' (lowercase letters, digits and \
                     hyphens, starting with a letter or digit, max 32 chars)"
                )));
            }
            let present = existing.contains(name);
            if present && !force {
                return Err(KernelError::Config(format!(
                    "channel '{name}' already exists (choose another name, or \
                     re-bind with force to overwrite its credentials)"
                )));
            }
            // toml 看得见、文本扫描定位不到的块写法（如单行表），force
            // 换绑会在落盘时退化成追加同名块——在 begin 边界就拒绝。
            if present && !text_names.contains(name) {
                return Err(KernelError::Config(format!(
                    "channel '{name}' exists in config but its [[channels]] block \
                     is not recognized by the text scanner; edit config.toml manually"
                )));
            }
            Ok((name.to_string(), present))
        }
        None => Ok((
            auto_channel_name(&existing, &platform.default_channel_name()),
            false,
        )),
    }
}

/// 自动编号建议名（TUI 命名输入框预填）：与 begin 缺省解析同一规则，
/// 避免前端各自实现漂移。`existing` 为现有 `[[channels]]` 块名。
pub fn suggest_channel_name(existing: &[String], platform: &str) -> String {
    let base = BindPlatform::parse(platform)
        .map_or_else(|_| "feishu-bot".to_string(), |p| p.default_channel_name());
    let set: std::collections::HashSet<String> = existing.iter().cloned().collect();
    auto_channel_name(&set, &base)
}

/// config 级渠道条目（`ChannelListConfig` 的返回元素）：来自
/// `[[channels]]` 配置而非运行时状态，disabled 的块也在列。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelConfigEntry {
    pub name: String,
    pub platform_type: String,
    /// `app_id` 非机密（飞书后台可见）；无 `app_id` 字段的平台（telegram）
    /// 为空串。`app_secret` 绝不返回。
    pub app_id: String,
    pub enabled: bool,
    pub admin_users: Vec<String>,
}

/// 列出 config 里的全部 `[[channels]]` 块（含 disabled）。用 toml 解析
/// （daemon 能运行说明 config 是合法 TOML）；文件不存在返回空列表。
pub fn list_channel_configs(config_path: &std::path::Path) -> Result<Vec<ChannelConfigEntry>> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(KernelError::Config(format!(
                "read config {}: {e}",
                config_path.display()
            )))
        }
    };
    let value: toml::Value = toml::from_str(&text)
        .map_err(|e| KernelError::Config(format!("parse config {}: {e}", config_path.display())))?;
    let mut out = Vec::new();
    if let Some(channels) = value.get("channels").and_then(|c| c.as_array()) {
        for ch in channels {
            let Some(name) = ch.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            let platform = ch.get("platform");
            let platform_type = platform
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            let app_id = platform
                .and_then(|p| p.get("app_id"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let enabled = ch
                .get("enabled")
                .and_then(toml::Value::as_bool)
                .unwrap_or(true);
            let admin_users = ch
                .get("admin_users")
                .and_then(toml::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            out.push(ChannelConfigEntry {
                name: name.to_string(),
                platform_type,
                app_id,
                enabled,
                admin_users,
            });
        }
    }
    Ok(out)
}

/// 从 config.toml 文本级删除名为 `name` 的 `[[channels]]` 块（含归属的
/// `[channels.*]` 子表），其余内容与注释逐字节保留；写前留
/// `.bind-bak` 备份。块不存在时报错。
pub fn remove_channel(config_path: &std::path::Path, name: &str) -> Result<()> {
    // 与 apply_credentials 同一把写锁：删除与在途落盘串行，要么删在
    // 写后（渠道消失），要么写被 cancel 旗标拦在删除之后。
    let _write_guard = CONFIG_WRITE_LOCK.lock().unwrap();
    // 读径与 apply_credentials 同一纪律：仅 NotFound 可容忍（报
    // 「config 不存在」），其余读失败直接报错，绝不以空文本覆盖。
    let text = match std::fs::read_to_string(config_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KernelError::Config(format!(
                "config {} not found",
                config_path.display()
            )))
        }
        Err(e) => {
            return Err(KernelError::Config(format!(
                "read config {}: {e}",
                config_path.display()
            )))
        }
    };
    let new_text = remove_channel_block(&text, name)
        .ok_or_else(|| KernelError::Config(format!("channel '{name}' not found in config")))?;
    let backup = backup_path(config_path);
    if let Err(e) = write_private_file(&backup, &text) {
        tracing::warn!("bind: backup config to {} failed: {e}", backup.display());
    }
    crate::config::Config::set_kernel_config_at(config_path, &new_text)?;
    Ok(())
}

/// 删除 name 块，返回新文本；未找到返回 None。块区间含 `[channels.*]`
/// 子表（`find_channel_blocks` 已保证归属）；块前的一个分隔空行一并
/// 吸收，避免留下连续空行。
fn remove_channel_block(text: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    for (start, end, bname) in find_channel_blocks(text) {
        if bname.as_deref() == Some(name) {
            let mut start = start;
            if start > 0 && lines[start - 1].trim().is_empty() {
                start -= 1;
            }
            let mut out = String::new();
            for l in &lines[..start] {
                out.push_str(l);
            }
            for l in &lines[end..] {
                out.push_str(l);
            }
            return Some(out);
        }
    }
    None
}

/// 写含 secret 的私有文件：unix 下 0600（备份含 `app_secret` 明文，不能落
/// umask 默认的 0644）；Windows 无 unix mode 语义，按用户目录默认 ACL
/// 写入。
#[cfg(unix)]
fn write_private_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(content.as_bytes())
}

#[cfg(windows)]
fn write_private_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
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

/// 返回 `[(start_line, end_line, name)]`，end 为开区间。块从 `[[channels]]`
/// 行开始，到下一个顶层表头结束；`[channels.*]` 子表归属当前块。
fn find_channel_blocks(text: &str) -> Vec<(usize, usize, Option<String>)> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut blocks = Vec::new();
    let mut start: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        let s = line.trim();
        if s == CHANNELS_HEADER {
            if let Some(st) = start {
                blocks.push((st, i, block_name(&lines[st..i])));
            }
            start = Some(i);
        } else if start.is_some() && is_header(s) && !s.starts_with("[channels.") {
            let st = start.unwrap();
            blocks.push((st, i, block_name(&lines[st..i])));
            start = None;
        }
    }
    if let Some(st) = start {
        blocks.push((st, lines.len(), block_name(&lines[st..])));
    }
    blocks
}

fn is_header(s: &str) -> bool {
    s.starts_with('[') && !s.starts_with('#')
}

fn block_name(block_lines: &[&str]) -> Option<String> {
    for line in block_lines {
        let s = line.trim();
        if s.starts_with('[') {
            continue;
        }
        if let Some(rest) = s.strip_prefix("name") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim();
                // 取到闭合引号为止，容忍行尾注释/空白（`name = "x"  # 注释`）。
                if let Some(inner) = rest.strip_prefix('"') {
                    if let Some(end) = inner.find('"') {
                        return Some(inner[..end].to_string());
                    }
                }
            }
        }
    }
    None
}

/// 同名块存在则原位重写平台凭据（`replaced`），否则渲染新块追加
/// （`appended`）。动作 ∈ {"replaced", "appended"}。
///
/// toml 视角存在、文本扫描却定位不到的 name 直接报错——追加会产生
/// 同名重复块，`start_all` 对重复名静默 skip，换绑将永久无效却报成功。
fn upsert_credentials(
    text: &str,
    name: &str,
    platform_type: &str,
    app_id: &str,
    app_secret: &str,
    admin_open_id: Option<&str>,
) -> Result<(String, &'static str)> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    for (start, end, bname) in find_channel_blocks(text) {
        if bname.as_deref() == Some(name) {
            let block: String = lines[start..end].concat();
            let rewritten = rewrite_channel_credentials(&block, platform_type, app_id, app_secret);
            let mut out = String::new();
            for l in &lines[..start] {
                out.push_str(l);
            }
            out.push_str(&rewritten);
            for l in &lines[end..] {
                out.push_str(l);
            }
            return Ok((out, "replaced"));
        }
    }
    if toml_channel_names(text).contains(name) {
        return Err(KernelError::Config(format!(
            "channel '{name}' exists in config but its [[channels]] block is not \
             recognized by the text scanner; edit config.toml manually"
        )));
    }
    let block = render_channel_block(name, platform_type, app_id, app_secret, admin_open_id);
    let sep = if text.is_empty() || text.ends_with("\n\n") {
        ""
    } else if text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    Ok((format!("{text}{sep}{block}"), "appended"))
}

/// 块内原位重写 `[channels.platform]` 子表的 `type`/`app_id`/`app_secret`
/// （缺失的键补进子表；没有子表则在块尾补一个），其余行逐字节保留。
fn rewrite_channel_credentials(
    block: &str,
    platform_type: &str,
    app_id: &str,
    app_secret: &str,
) -> String {
    let mut lines: Vec<String> = block.split_inclusive('\n').map(str::to_string).collect();
    let Some(table_start) = lines.iter().position(|l| l.trim() == "[channels.platform]") else {
        // 块内没有 platform 子表（手改残缺的块）：块尾补一个。
        let mut out = block.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!(
            "\n[channels.platform]\ntype = \"{platform_type}\"\napp_id = \"{app_id}\"\napp_secret = \"{app_secret}\"\n"
        ));
        return out;
    };
    // 子表区间：表头下一行到下一个表头（`[channels.*]` 兄弟子表也算）或块尾。
    let table_end = lines[table_start + 1..]
        .iter()
        .position(|l| is_header(l.trim()))
        .map_or(lines.len(), |i| table_start + 1 + i);

    let mut missing: Vec<(&str, &str)> = vec![
        ("type", platform_type),
        ("app_id", app_id),
        ("app_secret", app_secret),
    ];
    for line in &mut lines[table_start + 1..table_end] {
        let hit = {
            let s = line.trim_start();
            if s.starts_with('#') {
                None
            } else {
                missing.iter().position(|(key, _)| {
                    s.strip_prefix(key)
                        .is_some_and(|r| r.trim_start().starts_with('='))
                })
            }
        };
        if let Some(i) = hit {
            let (key, value) = missing.remove(i);
            *line = format!("{key} = \"{value}\"\n");
        }
    }
    // 缺失键插在子表末尾（保持既有键的原位不动）。块尾行缺换行时先补
    // 换行，否则插入的键会粘连到上一行。
    if !missing.is_empty() && table_end == lines.len() {
        if let Some(last) = lines.last_mut() {
            if !last.ends_with('\n') {
                last.push('\n');
            }
        }
    }
    let insert_at = table_end;
    for (offset, (key, value)) in missing.into_iter().enumerate() {
        lines.insert(insert_at + offset, format!("{key} = \"{value}\"\n"));
    }
    lines.concat()
}

async fn http_call(
    base_url: &str,
    action: &str,
    extra: &[(&str, &str)],
) -> Result<serde_json::Value> {
    let mut params = Vec::with_capacity(extra.len() + 1);
    params.push(("action", action));
    params.extend_from_slice(extra);
    let client = reqwest::Client::builder()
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
