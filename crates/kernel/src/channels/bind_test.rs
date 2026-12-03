//! `channel_bind` 的 `[[channels]]` upsert 与域名解析单测。
//! HTTP 交互路径（begin/poll）需真机，此处只覆盖纯文本逻辑。

use super::*;

const BLOCK: &str = "[[channels]]\nname = \"feishu-bot\"\nenabled = true\nadmin_users = [\"ou_x\"]\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\n";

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
fn platform_parse() {
    assert!(matches!(
        BindPlatform::parse("feishu"),
        Ok(BindPlatform::Feishu)
    ));
    assert!(matches!(
        BindPlatform::parse("Feishu"),
        Ok(BindPlatform::Feishu)
    ));
    let err = BindPlatform::parse("telegram").unwrap_err();
    assert!(err.to_string().contains("telegram"), "unexpected: {err}");
    assert_eq!(BindPlatform::Feishu.default_channel_name(), "feishu-bot");
}

#[test]
fn domain_parse() {
    assert!(matches!(
        BindDomain::parse("feishu"),
        Ok(BindDomain::Feishu)
    ));
    assert!(matches!(BindDomain::parse("lark"), Ok(BindDomain::Lark)));
    assert!(BindDomain::parse("telegram").is_err());
}

#[test]
fn apply_credentials_backs_up_existing_config() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    apply_credentials(&path, "feishu-bot", "feishu", "cli_x", "sec_x", None).unwrap();
    let backup = std::fs::read_to_string(dir.join("config.toml.bind-bak")).unwrap();
    assert_eq!(backup, "[agent]\ndefault_model = \"m\"\n");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn pending_apply_maps_to_retryable_status() {
    let outcome = BindOutcome::PendingApply {
        app_id: "cli_a".into(),
        app_secret: "sec_a".into(),
        owner_open_id: None,
        error: "disk full".into(),
    };
    let poll = outcome_to_poll(&outcome, Duration::from_secs(5));
    // 落盘失败必须可与终态 failed 区分，客户端据此继续轮询重试
    assert_eq!(poll.status, "pending_apply");
    assert_eq!(poll.app_id.as_deref(), Some("cli_a"));
    assert_eq!(poll.error.as_deref(), Some("disk full"));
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
    let mode = std::fs::metadata(dir.join("config.toml.bind-bak"))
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

#[test]
fn restart_signalled_is_one_shot() {
    let sessions = BindSessions::new(crate::config::test_store(
        std::sync::Arc::new(std::collections::BTreeMap::new()),
        "test",
    ));
    let bind_id = "bind_test".to_string();
    sessions.sessions.lock().unwrap().insert(
        bind_id.clone(),
        BindSession {
            platform: BindPlatform::Feishu,
            device_code: String::new(),
            base_url: String::new(),
            expires_at: Instant::now() + Duration::from_mins(1),
            poll_interval: Duration::from_secs(5),
            outcome: Some(BindOutcome::Success {
                app_id: "cli_a".into(),
                owner_open_id: None,
            }),
            restart_signalled: false,
            created: Instant::now(),
        },
    );
    // 仅第一次置位成功（触发重启），重复 poll 到 success 不再触发
    assert!(sessions.mark_restart_signalled(&bind_id));
    assert!(!sessions.mark_restart_signalled(&bind_id));
    // 未知会话不触发
    assert!(!sessions.mark_restart_signalled("bind_nonexistent"));
}

#[test]
fn store_outcome_first_writer_wins() {
    let sessions = BindSessions::new(crate::config::test_store(
        std::sync::Arc::new(std::collections::BTreeMap::new()),
        "test",
    ));
    let bind_id = "bind_test".to_string();
    sessions.sessions.lock().unwrap().insert(
        bind_id.clone(),
        BindSession {
            platform: BindPlatform::Feishu,
            device_code: String::new(),
            base_url: String::new(),
            expires_at: Instant::now() + Duration::from_mins(1),
            poll_interval: Duration::from_secs(5),
            outcome: None,
            restart_signalled: false,
            created: Instant::now(),
        },
    );
    sessions.store_outcome(
        &bind_id,
        "base".into(),
        BindOutcome::Success {
            app_id: "cli_a".into(),
            owner_open_id: None,
        },
    );
    // 并发首次 poll 的迟到平台错误不得覆盖已推进的状态
    sessions.store_outcome(&bind_id, "base".into(), BindOutcome::Failed("late".into()));
    let guard = sessions.sessions.lock().unwrap();
    match guard.get(&bind_id).unwrap().outcome.as_ref().unwrap() {
        BindOutcome::Success { app_id, .. } => assert_eq!(app_id, "cli_a"),
        _ => panic!("terminal outcome was overwritten"),
    }
}

#[test]
fn backup_path_appends_suffix_preserving_extension() {
    assert_eq!(
        backup_path(std::path::Path::new("/x/config.toml")),
        std::path::PathBuf::from("/x/config.toml.bind-bak")
    );
    assert_eq!(
        backup_path(std::path::Path::new("/x/custom.conf")),
        std::path::PathBuf::from("/x/custom.conf.bind-bak")
    );
}

#[test]
fn granted_maps_to_retryable_status() {
    // Granted（凭据到手、落盘进行中）按可重试状态呈现，客户端继续轮询
    let outcome = BindOutcome::Granted {
        app_id: "cli_a".into(),
        app_secret: "sec_a".into(),
        owner_open_id: None,
    };
    let poll = outcome_to_poll(&outcome, Duration::from_secs(5));
    assert_eq!(poll.status, "pending_apply");
    assert!(poll.error.is_none());
    // secret 不出内存
    let json = serde_json::to_string(&poll).unwrap();
    assert!(!json.contains("sec_a"));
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
