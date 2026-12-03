//! 扫码绑定渠道（`/bind feishu`）：设备授权流程申请绑定链接，用户扫码
//! 授权后平台自动创建机器人并下发凭据，内核写入 `[[channels]]` 配置。
//!
//! 流程（契约参照 dsh-im-connect src/channels/qr/feishu.ts）：
//! `POST {accounts}/oauth/v1/app/registration`，form 表单三个 action——
//! `init` → `begin`（拿 `device_code` + `verification_uri_complete`）→
//! `poll`（授权后返回 `client_id`/`client_secret`/`user_info.open_id`）。
//! 凭据只在内存流转，不写日志。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::types::{KernelError, Result};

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
    /// 凭据落盘与 reload 串行用的配置锁句柄（`None` = 测试/无内核
    /// 场景，落盘不加锁）。
    config_store: Option<crate::config::ConfigStore>,
}

impl BindSessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// 生产构造：凭据落盘与 reload 的 prepare→commit 共用一把锁
    /// （写盘不再被 reload 窗口静默架空/回滚抹掉）。
    pub fn with_config_store(store: crate::config::ConfigStore) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            config_store: Some(store),
        }
    }

    /// 申请绑定链接。`platform` 当前仅支持 "feishu"；`domain` 缺省 feishu。
    pub async fn begin(&self, platform: &str, domain: Option<&str>) -> Result<BindBegin> {
        let platform = BindPlatform::parse(platform)?;
        let domain = BindDomain::parse(domain.unwrap_or("feishu"))?;
        self.purge_expired();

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

        let bind_id = format!("bind_{}", ulid::Ulid::new());
        let session = BindSession {
            platform,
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
            "" | "authorization_pending" => Ok(BindPoll {
                status: "waiting".into(),
                app_id: None,
                owner_open_id: None,
                error: None,
                poll_interval_ms: interval.as_millis() as u64,
            }),
            "slow_down" => Ok(BindPoll {
                status: "waiting".into(),
                app_id: None,
                owner_open_id: None,
                error: None,
                poll_interval_ms: 10_000,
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
        let (platform, app_id, app_secret, owner_open_id) = {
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
                    s.platform,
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

        // 落盘路径与 reload 读盘同源（store.path() 是配置路径的单点
        // 事实源；无 store 的测试/无内核场景退回 write_path）。
        let path = match &self.config_store {
            Some(store) => store.path().to_path_buf(),
            None => crate::config::Config::write_path(),
        };
        // 与 reload 的 prepare→commit 串行（TOCTOU 修复）：落盘要么
        // 先于 reload 的读盘（被本次 reload 读到），要么后于其 commit
        // （留在盘上等待下次 reload）——不会被静默架空，也不会被
        // rollback_disk 无备份抹掉。guard 持有整个 read+upsert+write。
        let _guard = match &self.config_store {
            Some(store) => Some(store.reload_lock().await),
            None => None,
        };
        // 凭据快照移入阻塞任务，完成后随结果归还，避免额外克隆。
        let joined = tokio::task::spawn_blocking(move || {
            let r = apply_credentials(
                &path,
                &platform.default_channel_name(),
                platform.platform_type(),
                &app_id,
                &app_secret,
                owner_open_id.as_deref(),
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

    /// 取消并丢弃绑定会话。
    pub fn cancel(&self, bind_id: &str) {
        self.sessions.lock().unwrap().remove(bind_id);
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

/// 把绑定凭据写入 config.toml 的 `[[channels]]` 块（同名原位替换，其余
/// 内容与注释逐字节保留），随后触发 daemon 重启。写前留 `config.toml.bind-bak`
/// 备份。`channel_name` 与 `platform_type` 由调用方从绑定平台派生。
/// 返回替换/追加动作。
pub fn apply_credentials(
    config_path: &std::path::Path,
    channel_name: &str,
    platform_type: &str,
    app_id: &str,
    app_secret: &str,
    admin_open_id: Option<&str>,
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
    let block = render_channel_block(
        channel_name,
        platform_type,
        app_id,
        app_secret,
        admin_open_id,
    );
    let (new_text, action) = upsert_channel(&text, channel_name, &block);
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

/// 写含 secret 的私有文件：unix 下 0600（备份含 `app_secret` 明文，不能落
/// umask 默认的 0644）；Windows 无 unix mode 语义，按用户目录默认 ACL
/// 写入。
#[cfg(unix)]
pub(crate) fn write_private_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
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
                if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
                    return Some(rest[1..rest.len() - 1].to_string());
                }
            }
        }
    }
    None
}

/// 返回 (新文本, 动作)。动作 ∈ {"replaced", "appended"}。
fn upsert_channel(text: &str, name: &str, new_block: &str) -> (String, &'static str) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    for (start, end, bname) in find_channel_blocks(text) {
        if bname.as_deref() == Some(name) {
            let mut out = String::new();
            for l in &lines[..start] {
                out.push_str(l);
            }
            out.push_str(new_block);
            for l in &lines[end..] {
                out.push_str(l);
            }
            return (out, "replaced");
        }
    }
    let sep = if text.is_empty() || text.ends_with("\n\n") {
        ""
    } else if text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    (format!("{text}{sep}{new_block}"), "appended")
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
