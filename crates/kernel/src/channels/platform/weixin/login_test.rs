//! 扫码登录的解析与渲染测试。网络部分（取码、轮询）在真机上验，
//! 这里钉住的是「服务端返回什么形状 → 我们认成什么状态」。

use super::*;
use serde_json::json;

#[test]
fn wait_and_scan_states_pass_through() {
    assert!(matches!(
        parse_status(&json!({"status": "wait"})),
        QrStatus::Wait
    ));
    assert!(matches!(
        parse_status(&json!({"status": "scaned"})),
        QrStatus::Scanned
    ));
    assert!(matches!(
        parse_status(&json!({"status": "expired"})),
        QrStatus::Expired
    ));
    assert!(matches!(
        parse_status(&json!({"status": "verify_code_blocked"})),
        QrStatus::Blocked
    ));
    assert!(matches!(
        parse_status(&json!({"status": "binded_redirect"})),
        QrStatus::AlreadyBound
    ));
}

#[test]
fn need_verifycode_matches_on_substring() {
    // 上游两种写法都出现过，必须按「包含」判。
    for status in ["need_verifycode", "confirmed_but_need_verifycode"] {
        assert!(
            matches!(
                parse_status(&json!({ "status": status })),
                QrStatus::NeedVerifyCode
            ),
            "{status} 应判为要验证码"
        );
    }
}

#[test]
fn unknown_status_is_treated_as_still_waiting() {
    // 腾讯加新状态时不该让登录流程直接崩掉，最多多轮一次。
    assert!(matches!(
        parse_status(&json!({"status": "something_new"})),
        QrStatus::Wait
    ));
    assert!(matches!(parse_status(&json!({})), QrStatus::Wait));
}

#[test]
fn confirmed_carries_the_credentials() {
    let status = parse_status(&json!({
        "status": "confirmed",
        "bot_token": "bt-123",
        "ilink_bot_id": "bot@im.bot",
        "baseurl": "https://ilinkai.weixin.qq.com",
        "ilink_user_id": "me@im.wechat",
    }));
    let QrStatus::Confirmed(creds) = status else {
        panic!("expected confirmed");
    };
    assert_eq!(creds.bot_token, "bt-123");
    assert_eq!(creds.bot_id, "bot@im.bot");
    assert_eq!(creds.base_url, "https://ilinkai.weixin.qq.com");
    assert_eq!(creds.user_id, "me@im.wechat");
}

#[test]
fn confirmed_without_a_token_stays_waiting() {
    // 宁可多轮一次，也不要写一条空凭据进配置。
    assert!(matches!(
        parse_status(&json!({"status": "confirmed", "ilink_bot_id": "bot@im.bot"})),
        QrStatus::Wait
    ));
}

#[test]
fn redirect_names_the_data_center() {
    let status = parse_status(&json!({
        "status": "scaned_but_redirect",
        "redirect_host": "https://ilinkai-sg.weixin.qq.com/",
    }));
    let QrStatus::Redirect(host) = status else {
        panic!("expected redirect");
    };
    // 协议里 Host 已经是 `https://…` 的形式，落成纯主机名再拼回去。
    assert_eq!(host, "ilinkai-sg.weixin.qq.com");
    // 没给主机就原地继续轮。
    assert!(matches!(
        parse_status(&json!({"status": "scaned_but_redirect"})),
        QrStatus::Wait
    ));
}

#[test]
fn config_block_matches_the_platform_config_shape() {
    let creds = Credentials {
        bot_token: "bt-123".into(),
        bot_id: "bot@im.bot".into(),
        base_url: "https://ilinkai.weixin.qq.com".into(),
        user_id: "me@im.wechat".into(),
    };
    let block = render_channel_block("weixin", &creds);
    assert!(block.starts_with("[[channels]]\nname = \"weixin\"\nenabled = true\n"));
    assert!(block.contains("[channels.platform]"));
    assert!(block.contains("type = \"weixin\""));
    assert!(block.contains("bot_token = \"bt-123\""));
    assert!(block.contains("base_url = \"https://ilinkai.weixin.qq.com\""));
    assert!(block.contains("account_id = \"bot@im.bot\""));

    // 解析回来的类型必须能直接跑：块里字段名与 `PlatformConfig::Weixin` 对齐。
    let parsed: crate::config::Config = toml::from_str(&block).expect("block parses into a config");
    let channel = parsed.channels.first().expect("one channel");
    match &channel.platform {
        crate::channels::PlatformConfig::Weixin { bot_token, .. } => {
            assert_eq!(bot_token, "bt-123");
        }
        other => panic!("wrong platform: {other:?}"),
    }
    assert!(channel.enabled);
    assert_eq!(channel.name, "weixin");
}
