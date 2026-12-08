//! iLink HTTP 层的纯函数测试：返回码分流、错误文案、查询串编码。
//! 端到端的请求/响应往返在 `weixin_test.rs` 的假服务端上跑。

use super::*;
use serde_json::json;

#[test]
fn ret_and_errcode_are_both_understood() {
    assert_eq!(ret_code(&json!({"ret": 0})), Some(0));
    // 失败时服务端给的是 errcode。
    assert_eq!(ret_code(&json!({"errcode": -14})), Some(-14));
    // 两个都没有 = 不认识返回码，按成功处理（宽松解析）。
    assert_eq!(ret_code(&json!({"status": "wait"})), None);
}

#[test]
fn error_message_prefers_errmsg_then_msg() {
    assert_eq!(
        message_of(&json!({"errmsg": "session timeout", "msg": "别的"})),
        "session timeout"
    );
    assert_eq!(message_of(&json!({"msg": "second"})), "second");
    assert_eq!(message_of(&json!({})), "（服务端未给错误信息）");
}

#[test]
fn stale_token_maps_to_a_rescan_instruction() {
    let err = ApiError::StaleToken.into_kernel().to_string();
    assert!(err.contains("channel connect"), "{err}");
    assert!(err.contains("-14"), "{err}");
}

#[test]
fn rejection_maps_window_and_generic_cases_differently() {
    let window = ApiError::Rejected {
        code: -2,
        message: "user not active".into(),
    }
    .into_kernel()
    .to_string();
    assert!(window.contains("24 小时"), "{window}");
    assert!(window.contains("user not active"), "{window}");

    let other = ApiError::Rejected {
        code: -3,
        message: "bad args".into(),
    }
    .into_kernel()
    .to_string();
    assert!(other.contains("-3"), "{other}");
    assert!(!other.contains("24 小时"), "{other}");
}

#[test]
fn query_values_are_percent_encoded() {
    // qrcode 是十六进制、verify_code 是数字，正常情况原样；特殊字符兜底。
    assert_eq!(encode_query("abc123"), "abc123");
    assert_eq!(encode_query("a b"), "a%20b");
    assert_eq!(encode_query("a&b=c"), "a%26b%3Dc");
}

#[test]
fn base_info_declares_the_upstream_version_first() {
    let info = base_info();
    let channel_version = info["channel_version"].as_str().unwrap();
    assert!(
        channel_version.starts_with("3.0.0/"),
        "服务端只读前三段当 openclaw-weixin 版本：{channel_version}"
    );
    assert!(info["bot_agent"].as_str().unwrap().starts_with("yomi/"));
}

#[test]
fn adapter_probe_reports_a_bad_base_url_without_panicking() {
    // 地址写坏时构造仍成功（错误留到请求时才出），这是适配器的既定行为：
    // 构造不该因为配置拼错就 panic。
    let api = WeixinApi::new(Some("not a url"), Some("t".into()));
    assert!(api.is_ok());
}
