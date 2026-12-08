//! `channel_bind` 的单测：`[[channels]]` 文本 upsert、平台解析、结果状态映射。
//! HTTP 交互（真取码/真轮询）要人扫码，这里只覆盖纯逻辑。

use super::*;

const BLOCK: &str = "[[channels]]\nname = \"feishu-bot\"\nenabled = true\nadmin_users = [\"ou_x\"]\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\n";

fn test_sessions() -> ConnectSessions {
    ConnectSessions::new(crate::config::test_store(
        std::sync::Arc::new(std::collections::BTreeMap::new()),
        "test",
    ))
}

fn creds() -> Credentials {
    Credentials {
        channel_name: "feishu-bot".into(),
        block: BLOCK.to_string(),
        account: "cli_a".into(),
        owner: Some("ou_owner".into()),
    }
}

fn session(
    platform: ConnectPlatform,
    state: FlowState,
    outcome: Option<ConnectOutcome>,
) -> ConnectSession {
    ConnectSession {
        platform,
        channel_name: platform.default_channel_name(),
        state,
        expires_at: Instant::now() + Duration::from_mins(1),
        poll_interval: Duration::from_secs(5),
        outcome,
        restart_signalled: false,
        created: Instant::now(),
    }
}

fn feishu_state() -> FlowState {
    FlowState::Feishu {
        device_code: "dc".into(),
        base_url: ACCOUNTS_FEISHU.to_string(),
    }
}

// ── 文本 upsert ────────────────────────────────────────────────────

#[test]
fn upsert_appends_to_empty() {
    let (out, act) = upsert_channel("", "feishu-bot", BLOCK);
    assert_eq!(act, "appended");
    assert!(out.starts_with("[[channels]]"));
    assert!(out.contains("app_id = \"cli_a\""));
}

#[test]
fn upsert_replaces_same_name_preserving_rest() {
    let cfg = format!("# head\n[agent]\ndefault_model = \"m\"\n\n{BLOCK}\n[tasks]\nx = 1\n");
    let new_block = BLOCK.replace("cli_a", "cli_b");
    let (out, act) = upsert_channel(&cfg, "feishu-bot", &new_block);
    assert_eq!(act, "replaced");
    assert!(out.contains("cli_b") && !out.contains("cli_a"));
    assert!(out.starts_with("# head\n[agent]\ndefault_model = \"m\"\n"));
    assert!(out.contains("[tasks]\nx = 1\n"));
    assert_eq!(out.matches("[channels.platform]").count(), 1);
}

#[test]
fn upsert_idempotent() {
    let (once, _) = upsert_channel("", "feishu-bot", BLOCK);
    let (twice, act) = upsert_channel(&once, "feishu-bot", BLOCK);
    assert_eq!(once, twice);
    assert_eq!(act, "replaced");
}

#[test]
fn upsert_different_name_appends() {
    let (once, _) = upsert_channel("", "feishu-bot", BLOCK);
    let other = BLOCK.replace("feishu-bot", "feishu-2");
    let (out, act) = upsert_channel(&once, "feishu-2", &other);
    assert_eq!(act, "appended");
    assert!(out.contains("feishu-bot") && out.contains("feishu-2"));
}

#[test]
fn find_channel_blocks_edge_cases() {
    // 块在文件首、无尾换行
    let text = "[[channels]]\nname = \"a\"\nenabled = true";
    let blocks = find_channel_blocks(text);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].2.as_deref(), Some("a"));

    // 无尾换行时替换不吞内容
    let (out, act) = upsert_channel(text, "a", "[[channels]]\nname = \"a\"\nenabled = false\n");
    assert_eq!(act, "replaced");
    assert!(out.contains("enabled = false") && !out.contains("enabled = true"));

    // 前置无 name 的块 + 命名块，替换只动命名块
    let text = "[[channels]]\nenabled = true\n\n[[channels]]\nname = \"b\"\nenabled = true\n";
    let blocks = find_channel_blocks(text);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].2, None);
    assert_eq!(blocks[1].2.as_deref(), Some("b"));
}

// ── 平台与域名 ─────────────────────────────────────────────────────

#[test]
fn platform_parse_accepts_both_platforms() {
    assert!(matches!(
        ConnectPlatform::parse("feishu"),
        Ok(ConnectPlatform::Feishu)
    ));
    assert!(matches!(
        ConnectPlatform::parse("Feishu"),
        Ok(ConnectPlatform::Feishu)
    ));
    // weixin 只在编进该 feature 的构建里能扫码连接（没编进来要明确报错，
    // 不能静默降级成别的平台）。
    if cfg!(feature = "weixin") {
        assert!(matches!(
            ConnectPlatform::parse("weixin"),
            Ok(ConnectPlatform::Weixin)
        ));
        // wechat 是同一个东西的常用叫法。
        assert!(matches!(
            ConnectPlatform::parse("WeChat"),
            Ok(ConnectPlatform::Weixin)
        ));
    } else {
        let err = ConnectPlatform::parse("weixin").unwrap_err();
        assert!(err.to_string().contains("weixin"), "unexpected: {err}");
    }

    // 能扫码连接的只有这两个；别的平台要说清支持什么。
    let err = ConnectPlatform::parse("telegram").unwrap_err();
    assert!(err.to_string().contains("telegram"), "unexpected: {err}");
    assert!(err.to_string().contains("weixin"), "unexpected: {err}");

    assert_eq!(ConnectPlatform::Feishu.default_channel_name(), "feishu-bot");
    assert_eq!(ConnectPlatform::Weixin.default_channel_name(), "weixin-bot");
    assert_eq!(ConnectPlatform::Weixin.platform_type(), "weixin");
}

#[test]
fn domain_parse() {
    assert!(matches!(
        ConnectDomain::parse("feishu"),
        Ok(ConnectDomain::Feishu)
    ));
    assert!(matches!(
        ConnectDomain::parse("lark"),
        Ok(ConnectDomain::Lark)
    ));
    assert!(ConnectDomain::parse("telegram").is_err());
}

// ── 结果状态映射 ───────────────────────────────────────────────────

#[test]
fn pending_apply_maps_to_retryable_status() {
    let outcome = ConnectOutcome::PendingApply {
        creds: creds(),
        error: "disk full".into(),
    };
    let poll = outcome_to_poll(Some(&outcome), Duration::from_secs(5));
    // 落盘失败必须与终态 failed 区分，客户端据此继续轮询重试
    assert_eq!(poll.status, "pending_apply");
    assert_eq!(poll.account_id.as_deref(), Some("cli_a"));
    assert_eq!(poll.owner_id.as_deref(), Some("ou_owner"));
    assert_eq!(poll.error.as_deref(), Some("disk full"));
    // secret 不出 wire
    let json = serde_json::to_string(&poll).unwrap();
    assert!(!json.contains("sec_a"), "{json}");
}

#[test]
fn granted_maps_to_retryable_status() {
    // Granted（凭据到手、落盘进行中）按可重试状态呈现，客户端继续轮询
    let poll = outcome_to_poll(
        Some(&ConnectOutcome::Granted(creds())),
        Duration::from_secs(5),
    );
    assert_eq!(poll.status, "pending_apply");
    assert!(poll.error.is_none());
    let json = serde_json::to_string(&poll).unwrap();
    assert!(!json.contains("sec_a"), "{json}");
}

#[test]
fn no_outcome_is_waiting() {
    let poll = outcome_to_poll(None, Duration::from_secs(2));
    assert_eq!(poll.status, "waiting");
    assert!(poll.account_id.is_none() && poll.error.is_none());
}

// ── 会话行为（不碰网络）─────────────────────────────────────────────

#[tokio::test]
async fn a_finished_session_replays_without_touching_the_platform() {
    let sessions = test_sessions();
    let connect_id = "connect_test".to_string();
    sessions.sessions.lock().await.insert(
        connect_id.clone(),
        session(
            ConnectPlatform::Feishu,
            feishu_state(),
            Some(ConnectOutcome::Success {
                account: "cli_a".into(),
                owner: None,
            }),
        ),
    );
    // 真会去打网络的话这里会失败（假域名）——重放路径必须在平台调用之前返回。
    let poll = sessions.poll(&connect_id, None).await.unwrap();
    assert_eq!(poll.status, "success");
    assert_eq!(poll.account_id.as_deref(), Some("cli_a"));
}

#[tokio::test]
async fn an_expired_session_reports_expired() {
    let sessions = test_sessions();
    let connect_id = "bind_expired".to_string();
    let mut s = session(ConnectPlatform::Feishu, feishu_state(), None);
    s.expires_at = Instant::now() - Duration::from_secs(1);
    sessions.sessions.lock().await.insert(connect_id.clone(), s);

    let poll = sessions.poll(&connect_id, None).await.unwrap();
    assert_eq!(poll.status, "expired");
    assert!(poll.error.is_some());
}

#[tokio::test]
async fn unknown_session_is_an_error() {
    let sessions = test_sessions();
    let err = sessions.poll("bind_nope", None).await.unwrap_err();
    assert!(err.to_string().contains("unknown bind session"), "{err}");
}

#[tokio::test]
async fn restart_signalled_is_one_shot() {
    let sessions = test_sessions();
    let connect_id = "connect_test".to_string();
    sessions.sessions.lock().await.insert(
        connect_id.clone(),
        session(
            ConnectPlatform::Feishu,
            feishu_state(),
            Some(ConnectOutcome::Success {
                account: "cli_a".into(),
                owner: None,
            }),
        ),
    );
    // 仅第一次置位成功（触发重启），重复 poll 到 success 不再触发
    assert!(sessions.mark_restart_signalled(&connect_id).await);
    assert!(!sessions.mark_restart_signalled(&connect_id).await);
    // 未知会话不触发
    assert!(!sessions.mark_restart_signalled("bind_nonexistent").await);
}

#[tokio::test]
async fn cancel_drops_the_session() {
    let sessions = test_sessions();
    let connect_id = "connect_test".to_string();
    sessions.sessions.lock().await.insert(
        connect_id.clone(),
        session(ConnectPlatform::Feishu, feishu_state(), None),
    );
    sessions.cancel(&connect_id).await;
    assert!(sessions.sessions.lock().await.get(&connect_id).is_none());
}

// ── 落盘 ───────────────────────────────────────────────────────────

#[test]
fn apply_credentials_writes_and_replaces() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    let act = apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_x",
        "sec_x",
        Some("ou_owner"),
    )
    .unwrap();
    assert_eq!(act, "appended");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("app_id = \"cli_x\""));
    assert!(text.contains("type = \"feishu\""));
    assert!(text.contains("admin_users = [\"ou_owner\"]"));
    assert!(text.contains("default_model = \"m\""));

    let act = apply_credentials(&path, "feishu-bot", "feishu", "cli_y", "sec_y", None).unwrap();
    assert_eq!(act, "replaced");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("cli_y") && !text.contains("cli_x"));
    assert!(!text.contains("admin_users"));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn weixin_credentials_land_as_a_weixin_channel() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    let creds = weixin_login::Credentials {
        bot_token: "bot:token".into(),
        bot_id: "789b@im.bot".into(),
        base_url: "https://ilinkai.weixin.qq.com".into(),
        user_id: "me@im.wechat".into(),
    };
    let block = weixin_login::render_channel_block("weixin-bot", &creds);
    apply_platform_block(&path, "weixin-bot", &block).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("name = \"weixin-bot\""));
    assert!(text.contains("type = \"weixin\""));
    assert!(text.contains("bot_token = \"bot:token\""));
    // 写出来的配置必须能被正常解析成通道。
    let config: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(config.channels.len(), 1);
    assert!(matches!(
        config.channels[0].platform,
        crate::channels::PlatformConfig::Weixin { .. }
    ));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn apply_credentials_backs_up_existing_config() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    apply_credentials(&path, "feishu-bot", "feishu", "cli_x", "sec_x", None).unwrap();
    let backup = std::fs::read_to_string(dir.join("config.toml.bak")).unwrap();
    assert_eq!(backup, "[agent]\ndefault_model = \"m\"\n");

    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn backup_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    apply_credentials(&path, "feishu-bot", "feishu", "cli_x", "sec_x", None).unwrap();
    let mode = std::fs::metadata(dir.join("config.toml.bak"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o600,
        "backup contains plaintext secret, must be 0600"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn apply_credentials_read_failure_does_not_clobber() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // root 绕过权限位检查，chmod 000 拦不住读取——前提不成立时跳过
    // （非 root 的 CI 行为不变）。
    if std::fs::read_to_string(&path).is_ok() {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        return;
    }

    let err = apply_credentials(&path, "feishu-bot", "feishu", "cli_x", "sec_x", None).unwrap_err();
    assert!(err.to_string().contains("read config"), "unexpected: {err}");

    // 恢复原权限后确认内容未被覆盖
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "[agent]\ndefault_model = \"m\"\n");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn backup_path_appends_suffix_preserving_extension() {
    assert_eq!(
        backup_path(std::path::Path::new("/x/config.toml")),
        std::path::PathBuf::from("/x/config.toml.bak")
    );
    assert_eq!(
        backup_path(std::path::Path::new("/x/custom.conf")),
        std::path::PathBuf::from("/x/custom.conf.bak")
    );
}

#[test]
fn an_in_flight_apply_reports_waiting_not_failure() {
    // 凭据落盘在锁外进行。写盘期间后到的 poll 看到的是 Applying（或凭据
    // 已被取走 = None）：必须回「继续轮」，不能回 failed——否则同一件事在
    // GUI 与 TUI 两张卡上一成一败，用户看到的是自相矛盾的结果。
    let interval = Duration::from_secs(2);
    let applying = outcome_to_poll(Some(&ConnectOutcome::Applying), interval);
    assert_eq!(applying.status, "waiting");
    assert!(applying.error.is_none());
    assert_eq!(outcome_to_poll(None, interval).status, "waiting");
}
