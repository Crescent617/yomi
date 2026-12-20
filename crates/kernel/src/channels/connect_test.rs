//! `channel_bind` 的单测：`[[channels]]` 合并 upsert、平台解析、结果状态映射。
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

// ── 合并 upsert ────────────────────────────────────────────────────

#[test]
fn upsert_appends_to_empty() {
    let (out, act) = upsert_channel("", "feishu-bot", BLOCK).unwrap();
    assert_eq!(act, "appended");
    assert!(out.starts_with("[[channels]]"));
    assert!(out.contains("app_id = \"cli_a\""));
}

#[test]
fn upsert_replaces_same_name_preserving_rest() {
    let cfg = format!("# head\n[agent]\ndefault_model = \"m\"\n\n{BLOCK}\n[tasks]\nx = 1\n");
    let new_block = BLOCK.replace("cli_a", "cli_b");
    let (out, act) = upsert_channel(&cfg, "feishu-bot", &new_block).unwrap();
    assert_eq!(act, "replaced");
    assert!(out.contains("cli_b") && !out.contains("cli_a"));
    assert!(out.starts_with("# head\n[agent]\ndefault_model = \"m\"\n"));
    assert!(out.contains("[tasks]\nx = 1\n"));
    assert_eq!(out.matches("[channels.platform]").count(), 1);
}

#[test]
fn upsert_preserves_manual_fields_and_comments_in_channel() {
    let cfg = "# head\n[[channels]]\nname = \"feishu-bot\"\nenabled = false\nallowed_users = [\"ou_a\", \"ou_b\"] # keep users\n# why this user is here\nreply_in_thread = true\nobservability = false # keep obs\nadmin_users = [\"ou_admin0\"]\nallowed_chats = [\"oc_1\"] # keep chats\nchat_users = { oc_1 = [\"ou_a\"] } # keep chat users\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_a\" # app comment\napp_secret = \"sec_old\"\nbase_url = \"https://stale.example.com\"\n\n[tasks]\nx = 1\n";
    toml::from_str::<crate::config::Config>(cfg).unwrap();
    let (out, act) = upsert_channel(cfg, "feishu-bot", BLOCK).unwrap();
    assert_eq!(act, "replaced");
    assert!(out.contains("allowed_users = [\"ou_a\", \"ou_b\"] # keep users"));
    assert!(out.contains("# why this user is here"));
    assert!(out.contains("reply_in_thread = true"));
    assert!(out.contains("observability = false # keep obs"));
    assert!(out.contains("allowed_chats = [\"oc_1\"] # keep chats"));
    assert!(out.contains("chat_users = { oc_1 = [\"ou_a\"] } # keep chat users"));
    assert!(out.contains("app_id = \"cli_a\" # app comment"));
    assert!(out.contains("app_secret = \"sec_a\""));
    assert!(!out.contains("https://stale.example.com"));
    assert!(out.contains("[tasks]\nx = 1"));

    // 同 app_id 重扫：admin_users 并集，其余名单与手配项保留，platform 旧可选键清除
    let parsed: crate::config::Config = toml::from_str(&out).unwrap();
    let ch = &parsed.channels[0];
    assert!(ch.enabled);
    assert!(!ch.observability);
    assert_eq!(ch.allowed_users, vec!["ou_a", "ou_b"]);
    assert_eq!(ch.allowed_chats, vec!["oc_1"]);
    assert!(ch.chat_users.contains_key("oc_1"));
    assert_eq!(ch.admin_users.len(), 2);
    assert!(ch.admin_users.contains(&"ou_admin0".to_string()));
    assert!(ch.admin_users.contains(&"ou_x".to_string()));
    let v: toml::Value = toml::from_str(&out).unwrap();
    assert!(!v["channels"][0]["platform"]
        .as_table()
        .unwrap()
        .contains_key("base_url"));
    let crate::channels::PlatformConfig::Feishu { app_id, app_secret } = &ch.platform else {
        panic!("expected feishu channel");
    };
    assert_eq!((app_id.as_str(), app_secret.as_str()), ("cli_a", "sec_a"));
}

#[test]
fn upsert_feishu_app_id_change_resets_acl_lists() {
    // 换 app_id 重置名单防旧 open_id 拦新 owner
    let cfg = "[[channels]]\nname = \"feishu-bot\"\nenabled = false\nobservability = false # keep obs\nreply_in_thread = true\nallowed_users = [\"ou_old\"]\nallowed_chats = [\"oc_old\"]\nchat_users = { oc_old = [\"ou_old\"] }\nblocked_users = [\"ou_blk\"]\nblocked_chats = [\"oc_blk\"]\nadmin_users = [\"ou_old_owner\", \"ou_admin0\"] # old admins\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_old\"\napp_secret = \"sec_old\"\n";
    toml::from_str::<crate::config::Config>(cfg).unwrap();
    let block = feishu_channel_block("feishu-bot", "cli_new", "sec_new", Some("ou_new_owner"));
    let (out, act) = upsert_channel(cfg, "feishu-bot", &block).unwrap();
    assert_eq!(act, "replaced");
    assert!(!out.contains("ou_old_owner") && !out.contains("ou_admin0"));
    assert!(
        out.contains("admin_users = [\"ou_new_owner\"] # old admins"),
        "admin line decor kept: {out}"
    );

    let parsed: crate::config::Config = toml::from_str(&out).unwrap();
    let ch = &parsed.channels[0];
    assert!(ch.enabled);
    assert!(!ch.observability);
    assert!(ch.reply_in_thread);
    assert!(ch.allowed_users.is_empty());
    assert!(ch.allowed_chats.is_empty());
    assert!(ch.chat_users.is_empty());
    assert!(ch.blocked_users.is_empty());
    assert!(ch.blocked_chats.is_empty());
    assert_eq!(ch.admin_users, vec!["ou_new_owner"]);
    let crate::channels::PlatformConfig::Feishu { app_id, app_secret } = &ch.platform else {
        panic!("expected feishu channel");
    };
    assert_eq!(
        (app_id.as_str(), app_secret.as_str()),
        ("cli_new", "sec_new")
    );

    // 新块未带 admin_users 时移除旧 admin_users
    let no_admin = feishu_channel_block("feishu-bot", "cli_new2", "sec_new2", None);
    let (out2, _) = upsert_channel(cfg, "feishu-bot", &no_admin).unwrap();
    let parsed2: crate::config::Config = toml::from_str(&out2).unwrap();
    assert!(parsed2.channels[0].admin_users.is_empty());
    assert!(!out2.contains("admin_users"));
}

#[test]
fn upsert_platform_type_change_replaces_platform_subtable_only() {
    let cfg = "[[channels]]\nname = \"bot\"\nenabled = false\nallowed_users = [\"ou_a\"]\nadmin_users = [\"111\"]\n\n[channels.platform]\ntype = \"telegram\"\n# old bot token comment\ntoken = \"tg-token\"\n";
    toml::from_str::<crate::config::Config>(cfg).unwrap();
    let block = BLOCK.replace("feishu-bot", "bot");
    let (out, act) = upsert_channel(cfg, "bot", &block).unwrap();
    assert_eq!(act, "replaced");
    assert!(!out.contains("tg-token"));
    assert!(
        !out.contains("old bot token comment"),
        "stale key comment leaked: {out}"
    );
    let v: toml::Value = toml::from_str(&out).unwrap();
    assert_eq!(v["channels"][0]["enabled"].as_bool(), Some(true));
    let plat = v["channels"][0]["platform"].as_table().unwrap();
    assert!(
        !plat.contains_key("token"),
        "stale platform key kept: {out}"
    );
    assert!(
        !plat.contains_key("bot_token"),
        "unexpected key kept: {out}"
    );
    assert_eq!(plat["type"].as_str(), Some("feishu"));
    assert_eq!(plat["app_id"].as_str(), Some("cli_a"));
    assert_eq!(plat["app_secret"].as_str(), Some("sec_a"));

    // telegram → feishu 属换身份：名单重置，admin_users 取新块值
    let cfg_parsed: crate::config::Config = toml::from_str(&out).unwrap();
    let ch = &cfg_parsed.channels[0];
    assert!(ch.allowed_users.is_empty(), "换平台类型须重置名单: {out}");
    assert_eq!(ch.admin_users, vec!["ou_x"]);
    let crate::channels::PlatformConfig::Feishu { app_id, app_secret } = &ch.platform else {
        panic!("expected feishu platform");
    };
    assert_eq!((app_id.as_str(), app_secret.as_str()), ("cli_a", "sec_a"));
}

#[test]
fn upsert_platform_type_change_from_feishu_to_telegram() {
    let cfg = "[[channels]]\nname = \"bot\"\nenabled = true\nallowed_users = [\"ou_a\"]\nallowed_chats = [\"oc_a\"]\nadmin_users = [\"ou_admin\"]\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_old\"\napp_secret = \"sec_old\"\n";
    toml::from_str::<crate::config::Config>(cfg).unwrap();
    let block = "[[channels]]\nname = \"bot\"\nenabled = true\nadmin_users = [\"222\"]\n\n[channels.platform]\ntype = \"telegram\"\ntoken = \"tg_new\"\n";
    let (out, act) = upsert_channel(cfg, "bot", block).unwrap();
    assert_eq!(act, "replaced");
    let v: toml::Value = toml::from_str(&out).unwrap();
    let plat = v["channels"][0]["platform"].as_table().unwrap();
    assert!(!plat.contains_key("app_id"), "stale app_id kept: {out}");
    assert!(
        !plat.contains_key("app_secret"),
        "stale app_secret kept: {out}"
    );
    assert_eq!(plat["token"].as_str(), Some("tg_new"));

    let parsed: crate::config::Config = toml::from_str(&out).unwrap();
    let ch = &parsed.channels[0];
    assert!(ch.allowed_users.is_empty() && ch.allowed_chats.is_empty());
    assert_eq!(ch.admin_users, vec!["222"]);
    let crate::channels::PlatformConfig::Telegram { token } = &ch.platform else {
        panic!("expected telegram platform");
    };
    assert_eq!(token, "tg_new");
}

#[test]
fn upsert_inline_channel_array_same_name_merges_in_place() {
    let cfg = "channels = [\n  { name = \"feishu-bot\", enabled = false, allowed_users = [\"ou_a\"], # keep inline users\n    observability = false, platform = { type = \"feishu\", app_id =  \"cli_a\", app_secret = \"sec_old\", base_url = \"https://old.example.com\" } },\n] # chan\n";
    toml::from_str::<crate::config::Config>(cfg).unwrap();
    let block = BLOCK.replace("sec_a", "sec_new");
    let (out, act) = upsert_channel(cfg, "feishu-bot", &block).unwrap();
    assert_eq!(act, "replaced");
    assert!(
        out.starts_with("channels = ["),
        "inline array shape kept: {out}"
    );
    assert!(!out.contains("[[channels]]"), "{out}");
    assert!(!out.contains("[channels.platform]"), "{out}");
    assert!(
        out.contains("# keep inline users"),
        "inner comment kept: {out}"
    );
    assert!(out.contains("# chan"), "outer trailing comment kept: {out}");
    assert!(
        out.contains("app_id =  \"cli_a\""),
        "value decor kept: {out}"
    );
    assert!(
        !out.contains("https://old.example.com"),
        "stale platform key removed: {out}"
    );

    let parsed: crate::config::Config = toml::from_str(&out).unwrap();
    assert_eq!(
        parsed.channels.len(),
        1,
        "no duplicate channel appended: {out}"
    );
    let ch = &parsed.channels[0];
    assert_eq!(ch.name, "feishu-bot");
    assert_eq!(ch.allowed_users, vec!["ou_a"]);
    assert!(!ch.observability);
    assert!(ch.enabled);
    let crate::channels::PlatformConfig::Feishu { app_id, app_secret } = &ch.platform else {
        panic!("expected feishu channel");
    };
    assert_eq!((app_id.as_str(), app_secret.as_str()), ("cli_a", "sec_new"));
}

#[test]
fn upsert_inline_channel_array_appends_new_channel() {
    let cfg = "channels = [{ name = \"other\", enabled = true, platform = { type = \"feishu\", app_id = \"cli_o\", app_secret = \"sec_o\" } }]\n";
    toml::from_str::<crate::config::Config>(cfg).unwrap();
    let (out, act) = upsert_channel(cfg, "feishu-bot", BLOCK).unwrap();
    assert_eq!(act, "appended");
    assert!(out.starts_with("channels = ["), "{out}");
    assert!(!out.contains("[[channels]]"), "{out}");

    let parsed: crate::config::Config = toml::from_str(&out).unwrap();
    assert_eq!(parsed.channels.len(), 2);
    assert_eq!(parsed.channels[0].name, "other");
    assert_eq!(parsed.channels[1].name, "feishu-bot");
    let crate::channels::PlatformConfig::Feishu { app_id, .. } = &parsed.channels[1].platform
    else {
        panic!("expected feishu channel 1");
    };
    assert_eq!(app_id, "cli_a");
}

#[test]
fn upsert_inline_channel_array_adds_missing_platform_and_keys() {
    let cfg = "channels = [{ name = \"feishu-bot\" }]\n";
    let (out, act) = upsert_channel(cfg, "feishu-bot", BLOCK).unwrap();
    assert_eq!(act, "replaced");
    let parsed: crate::config::Config = toml::from_str(&out).unwrap();
    assert_eq!(parsed.channels.len(), 1);
    assert!(parsed.channels[0].enabled);
    let crate::channels::PlatformConfig::Feishu { app_id, app_secret } =
        &parsed.channels[0].platform
    else {
        panic!("expected feishu channel");
    };
    assert_eq!((app_id.as_str(), app_secret.as_str()), ("cli_a", "sec_a"));

    let partial = "channels = [{ name = \"feishu-bot\", enabled = true, platform = { type = \"feishu\", app_id = \"cli_a\" } }]\n";
    let (out2, act2) = upsert_channel(partial, "feishu-bot", BLOCK).unwrap();
    assert_eq!(act2, "replaced");
    assert!(
        out2.contains("platform = {"),
        "inline platform form kept: {out2}"
    );
    let parsed2: crate::config::Config = toml::from_str(&out2).unwrap();
    let crate::channels::PlatformConfig::Feishu { app_secret, .. } = &parsed2.channels[0].platform
    else {
        panic!("expected feishu channel");
    };
    assert_eq!(app_secret, "sec_a");
}

#[test]
fn same_channel_identity_handles_missing_or_non_table_platform() {
    let new_doc: toml_edit::DocumentMut = BLOCK.parse().unwrap();
    let new_table = new_doc["channels"][0].as_table_like().unwrap();
    let old_no_plat: toml_edit::DocumentMut =
        "[[channels]]\nname = \"feishu-bot\"\n".parse().unwrap();
    assert!(!same_channel_identity(
        old_no_plat["channels"][0].as_table_like().unwrap(),
        new_table
    ));
    let old_str_plat: toml_edit::DocumentMut =
        "[[channels]]\nname = \"feishu-bot\"\nplatform = \"oops\"\n"
            .parse()
            .unwrap();
    assert!(!same_channel_identity(
        old_str_plat["channels"][0].as_table_like().unwrap(),
        new_table
    ));
}

#[test]
fn upsert_idempotent() {
    let (once, _) = upsert_channel("", "feishu-bot", BLOCK).unwrap();
    let (twice, act) = upsert_channel(&once, "feishu-bot", BLOCK).unwrap();
    assert_eq!(once, twice);
    assert_eq!(act, "replaced");
}

#[test]
fn upsert_different_name_appends() {
    let (once, _) = upsert_channel("", "feishu-bot", BLOCK).unwrap();
    let other = BLOCK
        .replace("feishu-bot", "feishu-2")
        .replace("cli_a", "cli_c")
        .replace("sec_a", "sec_c");
    let (out, act) = upsert_channel(&once, "feishu-2", &other).unwrap();
    assert_eq!(act, "appended");
    let cfg: crate::config::Config = toml::from_str(&out).unwrap();
    assert_eq!(cfg.channels.len(), 2);
    assert_eq!(cfg.channels[0].name, "feishu-bot");
    assert_eq!(cfg.channels[1].name, "feishu-2");
    let crate::channels::PlatformConfig::Feishu { app_id: id0, .. } = &cfg.channels[0].platform
    else {
        panic!("expected feishu channel 0");
    };
    let crate::channels::PlatformConfig::Feishu { app_id: id1, .. } = &cfg.channels[1].platform
    else {
        panic!("expected feishu channel 1");
    };
    assert_eq!(id0, "cli_a");
    assert_eq!(id1, "cli_c");
}

#[test]
fn upsert_adding_platform_subtable_to_middle_channel_does_not_leak_into_next() {
    // A 起初没有 platform（中间通道新增子表是最容易串位的位置），B 在 A 之后。
    let base = "[[channels]]\nname = \"a\"\nenabled = true\n\n[[channels]]\nname = \"b\"\nenabled = true\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_b\"\napp_secret = \"sec_b\"\n";
    let block_b = BLOCK.replace("feishu-bot", "a").replace("cli_a", "cli_a2");
    let (out, act) = upsert_channel(base, "a", &block_b).unwrap();
    assert_eq!(act, "replaced");
    let doc: toml_edit::DocumentMut = out.parse().unwrap();
    let arr = doc["channels"].as_array_of_tables().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(
        arr.get(0).unwrap()["platform"]["app_id"].as_str(),
        Some("cli_a2")
    );
    assert_eq!(
        arr.get(1).unwrap()["platform"]["app_id"].as_str(),
        Some("cli_b")
    );
    // 全文只允许出现两个 platform 表头，且各归各的通道
    assert_eq!(out.matches("[channels.platform]").count(), 2);
}

#[test]
fn upsert_inline_weixin_platform_replaces_keys_without_stale_base_url() {
    // 手写内联 platform：新块带新 base_url 时覆盖旧值并保持内联格式与行尾注释；
    // 新块省略 base_url/account_id 时清掉旧值回落默认（不残留旧基址给新 token 用）。
    let base = "[[channels]]\nname = \"weixin\"\nenabled = true\nplatform = { type = \"weixin\", bot_token = \"tok_old\", base_url = \"https://old.example.com\", account_id = \"old_bot\" } # manual\n";
    let with_url = "[[channels]]\nname = \"weixin\"\nenabled = true\n[channels.platform]\ntype = \"weixin\"\nbot_token = \"tok_mid\"\nbase_url = \"https://new.example.com\"\naccount_id = \"mid_bot\"\n";
    let (out, act) = upsert_channel(base, "weixin", with_url).unwrap();
    assert_eq!(act, "replaced");
    assert!(!out.contains("[channels.platform]"), "{out}");
    assert!(
        out.contains("# manual"),
        "outer item trailing comment kept: {out}"
    );
    let cfg: crate::config::Config = toml::from_str(&out).unwrap();
    let crate::channels::PlatformConfig::Weixin {
        bot_token,
        base_url,
        account_id,
    } = &cfg.channels[0].platform
    else {
        panic!("expected weixin channel");
    };
    assert_eq!(bot_token, "tok_mid");
    assert_eq!(base_url.as_deref(), Some("https://new.example.com"));
    assert_eq!(account_id.as_deref(), Some("mid_bot"));

    let omit_optional = "[[channels]]\nname = \"weixin\"\nenabled = true\n[channels.platform]\ntype = \"weixin\"\nbot_token = \"tok_new\"\n";
    let (out_omit, act_omit) = upsert_channel(base, "weixin", omit_optional).unwrap();
    assert_eq!(act_omit, "replaced");
    assert!(!out_omit.contains("[channels.platform]"), "{out_omit}");
    let cfg_omit: crate::config::Config = toml::from_str(&out_omit).unwrap();
    assert_eq!(cfg_omit.channels.len(), 1);
    let crate::channels::PlatformConfig::Weixin {
        bot_token,
        base_url,
        account_id,
    } = &cfg_omit.channels[0].platform
    else {
        panic!("expected weixin channel");
    };
    assert_eq!(bot_token, "tok_new");
    assert!(
        base_url.is_none(),
        "omitted base_url must not reuse old value"
    );
    assert!(
        account_id.is_none(),
        "omitted account_id must not reuse old value"
    );

    // 异类型替换内联 platform：清掉旧平台专属键且不产生孤立表
    let feishu_block = BLOCK.replace("feishu-bot", "weixin");
    let (out2, _) = upsert_channel(base, "weixin", &feishu_block).unwrap();
    let cfg2: crate::config::Config = toml::from_str(&out2).unwrap();
    let crate::channels::PlatformConfig::Feishu { app_id, .. } = &cfg2.channels[0].platform else {
        panic!("expected feishu channel");
    };
    assert_eq!(app_id, "cli_a");
    assert!(!out2.contains("base_url"), "{out2}");
}

#[test]
fn upsert_rejects_non_array_channels_field() {
    for bad in [
        "channels = \"oops\"\n",
        "channels = [1, 2]\n",
        "channels = [{ name = \"a\" }, 1]\n",
    ] {
        let err = upsert_channel(bad, "feishu-bot", BLOCK).unwrap_err();
        assert!(
            err.to_string().contains("not an array of tables"),
            "{bad} -> {err}"
        );
    }
}

#[test]
fn upsert_handles_empty_channels_array_field() {
    let cfg = "# before channels\nchannels = []\n[agent]\ndefault_model = \"m\"\n";
    let (out, act) = upsert_channel(cfg, "feishu-bot", BLOCK).unwrap();
    assert_eq!(act, "appended");
    assert!(
        out.contains("# before channels"),
        "key leading comment kept: {out}"
    );
    let parsed: crate::config::Config = toml::from_str(&out).unwrap();
    assert_eq!(parsed.channels.len(), 1);
    assert_eq!(parsed.agent.default_model, "m");
}

#[test]
fn upsert_edge_cases_no_trailing_newline_and_unnamed_block() {
    let text = "[[channels]]\nname = \"a\"\nenabled = true";
    let (out, act) =
        upsert_channel(text, "a", "[[channels]]\nname = \"a\"\nenabled = false\n").unwrap();
    assert_eq!(act, "replaced");
    let v: toml::Value = toml::from_str(&out).unwrap();
    assert_eq!(v["channels"][0]["enabled"].as_bool(), Some(false));

    let text = "[[channels]]\nenabled = true\n\n[[channels]]\nname = \"b\"\nenabled = true";
    let (out, act) =
        upsert_channel(text, "b", "[[channels]]\nname = \"b\"\nenabled = false\n").unwrap();
    assert_eq!(act, "replaced");
    let v: toml::Value = toml::from_str(&out).unwrap();
    let chans = v["channels"].as_array().unwrap();
    assert_eq!(chans.len(), 2);
    assert_eq!(chans[0]["enabled"].as_bool(), Some(true));
    assert_eq!(chans[1]["enabled"].as_bool(), Some(false));

    // 非空且无换行的前置配置追加后仍是合法 TOML
    let (out, act) = upsert_channel("[agent]\ndefault_model = \"m\"", "a", BLOCK).unwrap();
    assert_eq!(act, "appended");
    let cfg: crate::config::Config = toml::from_str(&out).unwrap();
    assert_eq!(cfg.channels.len(), 1);
    assert_eq!(cfg.agent.default_model, "m");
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
fn apply_platform_block_writes_and_merges() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    let act = apply_platform_block(
        &path,
        "feishu-bot",
        &feishu_channel_block("feishu-bot", "cli_x", "sec_x", Some("ou_owner")),
    )
    .unwrap();
    assert_eq!(act, "appended");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("app_id = \"cli_x\""));
    assert!(text.contains("type = \"feishu\""));
    assert!(text.contains("admin_users = [\"ou_owner\"]"));
    assert!(text.contains("default_model = \"m\""));

    // 同 app_id 重扫：手配名单保留，admin_users 并集
    let text = text.replace(
        "enabled = true",
        "enabled = true\nallowed_users = [\"ou_allow\"]",
    );
    std::fs::write(&path, text).unwrap();
    let act = apply_platform_block(
        &path,
        "feishu-bot",
        &feishu_channel_block("feishu-bot", "cli_x", "sec_x2", Some("ou_owner2")),
    )
    .unwrap();
    assert_eq!(act, "replaced");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("sec_x2") && !text.contains("sec_x\""));
    assert!(text.contains("allowed_users = [\"ou_allow\"]"));
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(cfg.channels[0].admin_users.len(), 2);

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
fn apply_platform_block_backs_up_existing_config() {
    let dir = std::env::temp_dir().join(format!("bind-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[agent]\ndefault_model = \"m\"\n").unwrap();

    apply_platform_block(
        &path,
        "feishu-bot",
        &feishu_channel_block("feishu-bot", "cli_x", "sec_x", None),
    )
    .unwrap();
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

    apply_platform_block(
        &path,
        "feishu-bot",
        &feishu_channel_block("feishu-bot", "cli_x", "sec_x", None),
    )
    .unwrap();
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
fn apply_platform_block_read_failure_does_not_clobber() {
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

    let err = apply_platform_block(
        &path,
        "feishu-bot",
        &feishu_channel_block("feishu-bot", "cli_x", "sec_x", None),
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
