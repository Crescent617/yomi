//! `yomi tool serve` 协议解析单测（`run_serve` 的循环主体需真
//! daemon，走 evals E2E 覆盖；这里钉行协议的契约）。

use super::parse_serve_request;

#[test]
fn serve_request_parses_name_and_arguments() {
    let (name, args) =
        parse_serve_request(r#"{"name":"read","arguments":{"path":"/tmp/x"}}"#).unwrap();
    assert_eq!(name, "read");
    assert_eq!(args["path"], "/tmp/x");

    // arguments 缺省 = {}
    let (name, args) = parse_serve_request(r#"{"name":"cron.list"}"#).unwrap();
    assert_eq!(name, "cron.list");
    assert_eq!(args, serde_json::json!({}));
}

#[test]
fn serve_request_rejects_garbage() {
    assert!(parse_serve_request("").is_err());
    assert!(parse_serve_request("not json").is_err());
    assert!(parse_serve_request("{}").is_err(), "missing name");
    assert!(parse_serve_request(r#"{"name":""}"#).is_err(), "empty name");
    assert!(
        parse_serve_request(r#"{"name":42}"#).is_err(),
        "non-string name"
    );
}
