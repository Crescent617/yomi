//! `channel_bind` 的 `[[channels]]` upsert 与域名解析单测。
//! HTTP 交互路径（begin/poll）需真机，此处只覆盖纯文本逻辑。

use super::*;

const BLOCK: &str = "[[channels]]\nname = \"feishu-bot\"\nenabled = true\nadmin_users = [\"ou_x\"]\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\n";

#[test]
fn upsert_appends_to_empty() {
    let (out, act) =
        upsert_credentials("", "feishu-bot", "feishu", "cli_a", "sec_a", Some("ou_x")).unwrap();
    assert_eq!(act, "appended");
    assert!(out.starts_with("[[channels]]"));
    assert!(out.contains("app_id = \"cli_a\""));
}

#[test]
fn upsert_replaces_same_name_preserving_rest() {
    let cfg = format!("# head\n[agent]\ndefault_model = \"m\"\n\n{BLOCK}\n[tasks]\nx = 1\n");
    let (out, act) =
        upsert_credentials(&cfg, "feishu-bot", "feishu", "cli_b", "sec_b", None).unwrap();
    assert_eq!(act, "replaced");
    assert!(out.contains("cli_b") && !out.contains("cli_a"));
    assert!(out.contains("sec_b") && !out.contains("sec_a"));
    assert!(out.starts_with("# head\n[agent]\ndefault_model = \"m\"\n"));
    assert!(out.contains("[tasks]\nx = 1\n"));
    assert_eq!(out.matches("[channels.platform]").count(), 1);
}

/// 换绑只重写 platform 子表的 type/app_id/app_secret：enabled、访问控制、
/// 自定义键与注释全部保留（整块替换会把它们冲掉、被 disable 的渠道还会
/// 自动上线）。
#[test]
fn upsert_rebind_preserves_access_control_and_comments() {
    let cfg = "# my bot\n[[channels]]\nname = \"feishu-bot\"\nenabled = false\nadmin_users = [\"ou_x\"]\nallowed_chats = [\"oc_1\"]\nrequire_mention = false\n# 平台凭据\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\ndomain = \"lark\"\n";
    let (out, act) = upsert_credentials(
        cfg,
        "feishu-bot",
        "feishu",
        "cli_b",
        "sec_b",
        Some("ou_new"),
    )
    .unwrap();
    assert_eq!(act, "replaced");
    // 凭据更新
    assert!(out.contains("app_id = \"cli_b\"") && out.contains("app_secret = \"sec_b\""));
    // 其余逐字节保留：enabled=false 不被翻回 true、访问控制与注释不丢、
    // admin_users 不被新 owner 覆盖、平台子表的额外键（domain）不动
    assert!(out.contains("enabled = false"));
    assert!(out.contains("admin_users = [\"ou_x\"]") && !out.contains("ou_new"));
    assert!(out.contains("allowed_chats = [\"oc_1\"]"));
    assert!(out.contains("require_mention = false"));
    assert!(out.contains("# my bot") && out.contains("# 平台凭据"));
    assert!(out.contains("domain = \"lark\""));
}

/// 块内没有 `[channels.platform]` 子表（手改残缺的块）：块尾补一个，
/// 其余内容不动。
#[test]
fn upsert_rebind_without_platform_table_appends_one() {
    let cfg = "[[channels]]\nname = \"feishu-bot\"\nenabled = true\n";
    let (out, act) =
        upsert_credentials(cfg, "feishu-bot", "feishu", "cli_b", "sec_b", None).unwrap();
    assert_eq!(act, "replaced");
    assert!(out.contains("enabled = true"));
    assert!(out.contains("[channels.platform]"));
    assert!(out.contains("type = \"feishu\""));
    assert!(out.contains("app_id = \"cli_b\"") && out.contains("app_secret = \"sec_b\""));
}

/// platform 子表缺 app_secret 行：补进子表而不是丢键。
#[test]
fn upsert_rebind_inserts_missing_keys_into_platform_table() {
    let cfg = "[[channels]]\nname = \"feishu-bot\"\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\n\n[channels.platform.extra]\nk = 1\n";
    let (out, _) = upsert_credentials(cfg, "feishu-bot", "feishu", "cli_b", "sec_b", None).unwrap();
    assert!(out.contains("app_id = \"cli_b\""));
    assert!(out.contains("app_secret = \"sec_b\""));
    // 插入位置在 platform 子表内、兄弟子表之前
    let secret_pos = out.find("app_secret").unwrap();
    let extra_pos = out.find("[channels.platform.extra]").unwrap();
    assert!(secret_pos < extra_pos, "{out}");
    assert!(out.contains("[channels.platform.extra]\nk = 1\n"));
}

/// 块尾行没有换行符时，补键不能粘连到上一行。
#[test]
fn upsert_rebind_appends_keys_without_gluing_lines() {
    let cfg = "[[channels]]\nname = \"feishu-bot\"\n[channels.platform]\ntype = \"feishu\"";
    let (out, _) = upsert_credentials(cfg, "feishu-bot", "feishu", "cli_b", "sec_b", None).unwrap();
    assert!(
        out.contains("type = \"feishu\"\napp_id = \"cli_b\"\n"),
        "{out}"
    );
    toml::from_str::<toml::Value>(&out).unwrap();
}

/// 行尾注释的 name 写法（`name = "x"  # 注释`）：列表与 upsert 都认，
/// 不再退化成追加同名块。
#[test]
fn upsert_rebind_with_trailing_comment_name_replaces_in_place() {
    let cfg = "[[channels]]\nname = \"feishu-bot\"  # 主机器人\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\n";
    let (out, act) =
        upsert_credentials(cfg, "feishu-bot", "feishu", "cli_b", "sec_b", None).unwrap();
    assert_eq!(act, "replaced");
    assert!(out.contains("app_id = \"cli_b\""));
    assert_eq!(out.matches("[[channels]]").count(), 1);
    assert!(out.contains("# 主机器人"));
}

/// toml 看得见、文本扫描定位不到的块写法（单行表）：拒绝追加同名块，
/// 报错指引人手改。
#[test]
fn upsert_unlocatable_toml_name_errors_instead_of_duplicating() {
    let cfg = "channels = [{name = \"feishu-bot\", enabled = true, platform = {type = \"feishu\", app_id = \"cli_a\", app_secret = \"sec_a\"}}]\n";
    let err = upsert_credentials(cfg, "feishu-bot", "feishu", "cli_b", "sec_b", None).unwrap_err();
    assert!(err.to_string().contains("not recognized"), "{err}");
}

#[test]
fn upsert_idempotent() {
    let (once, _) =
        upsert_credentials("", "feishu-bot", "feishu", "cli_a", "sec_a", Some("ou_x")).unwrap();
    let (twice, act) = upsert_credentials(
        &once,
        "feishu-bot",
        "feishu",
        "cli_a",
        "sec_a",
        Some("ou_x"),
    )
    .unwrap();
    assert_eq!(once, twice);
    assert_eq!(act, "replaced");
}

#[test]
fn upsert_different_name_appends() {
    let (once, _) =
        upsert_credentials("", "feishu-bot", "feishu", "cli_a", "sec_a", Some("ou_x")).unwrap();
    let (out, act) =
        upsert_credentials(&once, "feishu-2", "feishu", "cli_b", "sec_b", None).unwrap();
    assert_eq!(act, "appended");
    assert!(out.contains("feishu-bot") && out.contains("feishu-2"));
    assert!(out.contains("cli_a") && out.contains("cli_b"));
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

    apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_x",
        "sec_x",
        None,
        true,
        None,
    )
    .unwrap();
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

    apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_x",
        "sec_x",
        None,
        true,
        None,
    )
    .unwrap();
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

    // 无尾换行 + 无 platform 子表时原位重写不吞内容、补表不粘连
    let (out, act) = upsert_credentials(text, "a", "feishu", "cli_x", "sec_x", None).unwrap();
    assert_eq!(act, "replaced");
    assert!(out.contains("enabled = true"));
    assert!(out.contains("true\n\n[channels.platform]"), "{out}");
    toml::from_str::<toml::Value>(&out).unwrap();

    // 前置无 name 的块 + 命名块，替换只动命名块
    let text = "[[channels]]\nenabled = true\n\n[[channels]]\nname = \"b\"\nenabled = true\n";
    let blocks = find_channel_blocks(text);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].2, None);
    assert_eq!(blocks[1].2.as_deref(), Some("b"));
}

#[test]
fn restart_signalled_is_one_shot() {
    let sessions = BindSessions::new();
    let bind_id = "bind_test".to_string();
    sessions.sessions.lock().unwrap().insert(
        bind_id.clone(),
        BindSession {
            platform: BindPlatform::Feishu,
            channel_name: "feishu-bot".into(),
            name_was_present: false,
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            device_code: String::new(),
            base_url: String::new(),
            expires_at: Instant::now() + Duration::from_secs(60),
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
    let sessions = BindSessions::new();
    let bind_id = "bind_test".to_string();
    sessions.sessions.lock().unwrap().insert(
        bind_id.clone(),
        BindSession {
            platform: BindPlatform::Feishu,
            channel_name: "feishu-bot".into(),
            name_was_present: false,
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            device_code: String::new(),
            base_url: String::new(),
            expires_at: Instant::now() + Duration::from_secs(60),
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

    let err = apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_x",
        "sec_x",
        None,
        true,
        None,
    )
    .unwrap_err();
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
        true,
        None,
    )
    .unwrap();
    assert_eq!(act, "appended");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("app_id = \"cli_x\""));
    assert!(text.contains("type = \"feishu\""));
    assert!(text.contains("admin_users = [\"ou_owner\"]"));
    assert!(text.contains("default_model = \"m\""));

    // 换绑（expect_fresh=false）：只重写 platform 凭据，admin_users 等
    // 访问控制保留——整块替换会把它们冲掉。
    let act = apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_y",
        "sec_y",
        None,
        false,
        None,
    )
    .unwrap();
    assert_eq!(act, "replaced");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("cli_y") && !text.contains("cli_x"));
    assert!(text.contains("admin_users = [\"ou_owner\"]"));

    std::fs::remove_dir_all(&dir).ok();
}

/// 并发撞名守卫：begin 时名字不存在（expect_fresh=true），落盘时已被
/// 另一个会话抢先写入——拒绝覆盖，双方都得到明确结果而不是互相覆盖。
#[test]
fn apply_credentials_refuses_to_overwrite_concurrent_bind() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_a",
        "sec_a",
        None,
        true,
        None,
    )
    .unwrap();

    let err = apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_b",
        "sec_b",
        None,
        true,
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("concurrent"), "{err}");
    // 先到者的凭据原样保留
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("cli_a") && !text.contains("cli_b"));

    std::fs::remove_dir_all(&dir).ok();
}

/// cancel 旗标在写盘锁内检查：会话被取消后（含 `ChannelRemove` 联动），
/// 已出队的落盘任务不再写回。
#[test]
fn apply_credentials_aborts_when_cancelled() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    let cancelled = std::sync::atomic::AtomicBool::new(true);
    let err = apply_credentials(
        &path,
        "feishu-bot",
        "feishu",
        "cli_a",
        "sec_a",
        None,
        true,
        Some(&cancelled),
    )
    .unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("cli_a"));

    std::fs::remove_dir_all(&dir).ok();
}

// ── 通道名解析（resolve_channel_name）──────────────────────────────

#[test]
fn resolve_auto_numbers_from_empty() {
    let (name, present) = resolve_channel_name("", BindPlatform::Feishu, None, false).unwrap();
    assert_eq!(name, "feishu-bot");
    assert!(!present);
}

#[test]
fn resolve_auto_skips_occupied_and_disabled() {
    // disabled 块同样占位（扫 config 而非运行时状态）
    let text = "[[channels]]\nname = \"feishu-bot\"\nenabled = false\n\n[[channels]]\nname = \"feishu-bot-2\"\nenabled = true\n";
    let (name, _) = resolve_channel_name(text, BindPlatform::Feishu, None, false).unwrap();
    assert_eq!(name, "feishu-bot-3");
}

#[test]
fn resolve_auto_fills_gap() {
    let text = "[[channels]]\nname = \"feishu-bot\"\n\n[[channels]]\nname = \"feishu-bot-3\"\n";
    let (name, _) = resolve_channel_name(text, BindPlatform::Feishu, None, false).unwrap();
    assert_eq!(name, "feishu-bot-2");
}

/// 自动编号把 toml 视角的名字也计入占用（行尾注释写法不再被跳过）。
#[test]
fn resolve_auto_counts_toml_only_names_as_occupied() {
    let text = "[[channels]]\nname = 'feishu-bot'\n";
    let (name, _) = resolve_channel_name(text, BindPlatform::Feishu, None, false).unwrap();
    assert_eq!(name, "feishu-bot-2");
}

#[test]
fn resolve_explicit_valid() {
    let (name, present) =
        resolve_channel_name("", BindPlatform::Feishu, Some("my-bot-2"), false).unwrap();
    assert_eq!(name, "my-bot-2");
    assert!(!present);
}

#[test]
fn resolve_explicit_rejects_bad_chars() {
    for bad in ["", "Feishu", "-bot", "my_bot", "my bot", "my.bot", "名字"] {
        let err = resolve_channel_name("", BindPlatform::Feishu, Some(bad), false).unwrap_err();
        assert!(
            err.to_string().contains("invalid channel name"),
            "{bad}: {err}"
        );
    }
    // 超长（33 字符）拒绝；边界 32 字符合法
    let too_long = "a".repeat(33);
    assert!(resolve_channel_name("", BindPlatform::Feishu, Some(&too_long), false).is_err());
    let ok = "a".repeat(32);
    assert!(resolve_channel_name("", BindPlatform::Feishu, Some(&ok), false).is_ok());
}

#[test]
fn resolve_explicit_collision_needs_force() {
    let text = "[[channels]]\nname = \"feishu-bot\"\n";
    let err =
        resolve_channel_name(text, BindPlatform::Feishu, Some("feishu-bot"), false).unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    // force 放行（re-bind 换凭据，落盘原位替换）；已存在标记供并发守卫用
    let (name, present) =
        resolve_channel_name(text, BindPlatform::Feishu, Some("feishu-bot"), true).unwrap();
    assert_eq!(name, "feishu-bot");
    assert!(present);
}

/// force 换绑一个 toml 看得见、文本扫描定位不到的块（单行表写法）：
/// begin 边界直接拒绝，而不是扫完码落盘时退化成追加同名块。
#[test]
fn resolve_force_unlocatable_block_errors_at_begin() {
    let text = "channels = [{name = \"feishu-bot\", platform = {type = \"feishu\"}}]\n";
    let err =
        resolve_channel_name(text, BindPlatform::Feishu, Some("feishu-bot"), true).unwrap_err();
    assert!(err.to_string().contains("not recognized"), "{err}");
}

// ── 文本级删除（remove_channel_block / remove_channel）──────────────

#[test]
fn remove_block_first_middle_last() {
    let text = "# head\n[agent]\ndefault_model = \"m\"\n\n[[channels]]\nname = \"a\"\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"s\"\n\n[[channels]]\nname = \"b\"\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_b\"\napp_secret = \"s\"\n\n[[channels]]\nname = \"c\"\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_c\"\napp_secret = \"s\"\n\n[tasks]\nx = 1\n";
    // 删中间块：头尾与其他块逐字节保留，子表随块移除
    let out = remove_channel_block(text, "b").unwrap();
    assert!(out.contains("cli_a") && out.contains("cli_c") && !out.contains("cli_b"));
    assert!(out.starts_with("# head\n[agent]\ndefault_model = \"m\"\n"));
    assert!(out.ends_with("[tasks]\nx = 1\n"));
    assert!(!out.contains("\n\n\n"), "no triple blank left: {out:?}");
    // 删首块（前面无空行可吸收）
    let out = remove_channel_block(text, "a").unwrap();
    assert!(!out.contains("cli_a") && out.contains("cli_b"));
    // 删尾块
    let out = remove_channel_block(text, "c").unwrap();
    assert!(!out.contains("cli_c") && out.contains("cli_a"));
    assert!(out.contains("[tasks]\nx = 1\n"));
}

#[test]
fn remove_block_not_found() {
    let text = "[[channels]]\nname = \"a\"\n";
    assert!(remove_channel_block(text, "nope").is_none());
    assert!(remove_channel_block("", "a").is_none());
}

#[test]
fn remove_channel_writes_backup_and_removes() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let text = "[agent]\ndefault_model = \"m\"\n\n[[channels]]\nname = \"feishu-bot\"\nenabled = true\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\n";
    std::fs::write(&path, text).unwrap();

    remove_channel(&path, "feishu-bot").unwrap();
    let out = std::fs::read_to_string(&path).unwrap();
    assert_eq!(out, "[agent]\ndefault_model = \"m\"\n");
    // 备份留存删除前内容
    let backup = std::fs::read_to_string(dir.join("config.toml.bind-bak")).unwrap();
    assert_eq!(backup, text);

    // 再删一次 → not found
    let err = remove_channel(&path, "feishu-bot").unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn remove_channel_missing_config_errors() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    let path = dir.join("config.toml");
    let err = remove_channel(&path, "feishu-bot").unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
}

// ── config 级列表（list_channel_configs）────────────────────────────

#[test]
fn list_configs_includes_disabled_and_skips_secret() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "[[channels]]\nname = \"feishu-bot\"\nenabled = false\nadmin_users = [\"ou_a\", \"ou_b\"]\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\"\napp_secret = \"sec_a\"\n\n[[channels]]\nname = \"tg\"\nenabled = true\n\n[channels.platform]\ntype = \"telegram\"\ntoken = \"tok\"\n",
    )
    .unwrap();

    let list = list_channel_configs(&path).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].name, "feishu-bot");
    assert!(!list[0].enabled);
    assert_eq!(list[0].platform_type, "feishu");
    assert_eq!(list[0].app_id, "cli_a");
    assert_eq!(list[0].admin_users, vec!["ou_a", "ou_b"]);
    // telegram 无 app_id → 空串；token（secret）绝不返回
    assert_eq!(list[1].app_id, "");
    let json = serde_json::to_string(&list).unwrap();
    assert!(!json.contains("sec_a") && !json.contains("tok"), "{json}");

    // 文件不存在 → 空列表
    std::fs::remove_file(&path).unwrap();
    assert!(list_channel_configs(&path).unwrap().is_empty());

    std::fs::remove_dir_all(&dir).ok();
}

// ── 在途会话按通道名取消 ────────────────────────────────────────────

#[test]
fn cancel_by_channel_name_drops_matching_sessions() {
    let sessions = BindSessions::new();
    for (id, ch) in [("bind_1", "feishu-bot"), ("bind_2", "feishu-bot-2")] {
        sessions.sessions.lock().unwrap().insert(
            id.to_string(),
            BindSession {
                platform: BindPlatform::Feishu,
                channel_name: ch.into(),
                name_was_present: false,
                cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                device_code: String::new(),
                base_url: String::new(),
                expires_at: Instant::now() + Duration::from_secs(60),
                poll_interval: Duration::from_secs(5),
                outcome: None,
                restart_signalled: false,
                created: Instant::now(),
            },
        );
    }
    sessions.cancel_by_channel_name("feishu-bot");
    let guard = sessions.sessions.lock().unwrap();
    assert!(!guard.contains_key("bind_1"));
    assert!(guard.contains_key("bind_2"));
}

#[test]
fn pending_hint_distinguishes_standard_pending_from_unknown_errors() {
    // 标准 RFC 8628 pending：不额外提示
    assert_eq!(
        poll_pending_hint(&serde_json::json!({"error": "authorization_pending"})),
        None
    );
    // 飞书业务错误 {code, msg}：提取 msg，绝不静默成 waiting
    assert_eq!(
        poll_pending_hint(&serde_json::json!({"code": 99_991_663, "msg": "invalid device_code"})),
        Some("invalid device_code".to_string())
    );
    // OAuth error_description：提取描述
    assert_eq!(
        poll_pending_hint(&serde_json::json!({"error_description": "device flow disabled"})),
        Some("device flow disabled".to_string())
    );
    // 仅有非零 code：给出 code
    assert_eq!(
        poll_pending_hint(&serde_json::json!({"code": 403})),
        Some("platform returned code=403".to_string())
    );
    // 空对象：不提示
    assert_eq!(poll_pending_hint(&serde_json::json!({})), None);
}

#[test]
fn sdk_source_params_appended_and_preserve_existing() {
    let out = with_sdk_source_params("https://open.feishu.cn/page/launcher?user_code=AB12-CD34");
    let u = reqwest::Url::parse(&out).unwrap();
    let pairs: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    assert_eq!(
        pairs.get("user_code").map(String::as_str),
        Some("AB12-CD34")
    );
    assert_eq!(pairs.get("from").map(String::as_str), Some("sdk"));
    assert_eq!(pairs.get("tp").map(String::as_str), Some("sdk"));
    assert_eq!(pairs.get("source").map(String::as_str), Some("yomi"));

    // 平台已带 from 时不覆盖
    let out =
        with_sdk_source_params("https://open.feishu.cn/page/launcher?user_code=X&from=custom");
    let u = reqwest::Url::parse(&out).unwrap();
    let pairs: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    assert_eq!(pairs.get("from").map(String::as_str), Some("custom"));
    assert_eq!(pairs.get("tp").map(String::as_str), Some("sdk"));
}
