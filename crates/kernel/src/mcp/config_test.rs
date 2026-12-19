use rmcp::model::ProtocolVersion;
use rmcp::service::ClientLifecycleMode;
use serde_json::json;

use super::{
    namespace_name, read_config_file, redact_secrets, sanitize_segment, summary_text,
    McpTransportKind,
};
use crate::permission::Level;
use crate::tools::ToolExposure;

use super::super::connection::lifecycle_for;
use super::super::test_support::{ensure_sentinel_secret_env, unique_env_name, write_mcp_servers};
use super::super::McpManager;

#[test]
fn missing_mcp_json_is_empty_config() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    assert!(snap.enabled);
    assert!(snap.servers.is_empty());
    assert!(snap.config_error.is_none());

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    assert!(!mgr.has_deferred_exposure());
    assert!(mgr.catalog_tools().is_empty());
    assert!(mgr.server_summaries().is_empty());
    let list = mgr.list_result();
    assert!(list.config_error.is_none());
    assert_eq!(list.path, cfg_path.display().to_string());
}

#[test]
fn auto_transport_detection_and_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    write_mcp_servers(
        &cfg_path,
        json!({
            "fs": {
                "command": "npx",
                "args": ["-y", "pkg"],
                "alwaysLoad": true
            },
            "remote1": { "url": "https://example.com/mcp" },
            "remote2": { "type": "streamable_http", "url": "https://example.com/mcp" },
            "remote3": { "type": "streamable-http", "url": "https://example.com/mcp" },
            "remote4": { "type": "http", "url": "https://example.com/mcp" },
            "stdio_explicit": { "type": "stdio", "command": "server-bin" },
            "direct_srv": { "command": "bin", "exposure": "direct", "level": "safe" },
            "hidden_srv": { "command": "bin", "exposure": "hidden", "level": "dangerous" },
            "disabled_srv": { "command": "bin", "disabled": true }
        }),
    );

    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let fs = &snap.servers["fs"];
    assert_eq!(fs.transport, McpTransportKind::Stdio);
    assert_eq!(fs.exposure, ToolExposure::Deferred);
    assert_eq!(fs.level, Level::Caution);
    assert_eq!(fs.startup_timeout_secs, 30);
    assert_eq!(fs.call_timeout_secs, 60);
    assert_eq!(fs.total_timeout_secs, 300);
    assert_eq!(fs.idle_timeout_secs, 600);
    assert_eq!(fs.protocol, "2025-11-25");
    assert!(fs.config_error.is_none());

    assert_eq!(snap.servers["remote1"].transport, McpTransportKind::Http);
    assert_eq!(snap.servers["remote2"].transport, McpTransportKind::Http);
    assert_eq!(snap.servers["remote3"].transport, McpTransportKind::Http);
    assert_eq!(snap.servers["remote4"].transport, McpTransportKind::Http);
    assert_eq!(
        snap.servers["stdio_explicit"].transport,
        McpTransportKind::Stdio
    );
    assert_eq!(snap.servers["direct_srv"].exposure, ToolExposure::Direct);
    assert_eq!(snap.servers["direct_srv"].level, Level::Safe);
    assert_eq!(snap.servers["hidden_srv"].exposure, ToolExposure::Hidden);
    assert_eq!(snap.servers["hidden_srv"].level, Level::Dangerous);
    assert!(snap.servers["disabled_srv"].disabled);

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    assert!(mgr.has_deferred_exposure());
    let disabled_only = tempfile::tempdir().unwrap();
    write_mcp_servers(
        &disabled_only.path().join("mcp.json"),
        json!({ "d": { "command": "bin", "disabled": true } }),
    );
    let mgr2 = McpManager::new(
        disabled_only.path().to_path_buf(),
        disabled_only.path().to_path_buf(),
    );
    assert!(!mgr2.has_deferred_exposure());
    let summaries = mgr.server_summaries();
    let d = summaries.iter().find(|s| s.name == "disabled_srv").unwrap();
    assert_eq!(d.state, crate::wire::mcp::McpServerState::Disabled);
}

#[test]
fn per_server_errors_do_not_break_other_servers() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    write_mcp_servers(
        &cfg_path,
        json!({
            "sse_srv": { "type": "sse", "url": "https://example.com/sse" },
            "ws_srv": { "type": "websocket", "url": "https://example.com/ws" },
            "empty_srv": {},
            "stdio_no_cmd": { "type": "stdio" },
            "bad_url": { "type": "http", "url": "ftp://example.com/mcp" },
            "bad_exposure": { "command": "bin", "exposure": "sometimes" },
            "bad_level": { "command": "bin", "level": "extreme" },
            "good": { "command": "python3" }
        }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let summaries = mgr.server_summaries();
    assert_eq!(summaries.len(), 8);
    for name in [
        "sse_srv",
        "ws_srv",
        "empty_srv",
        "stdio_no_cmd",
        "bad_url",
        "bad_exposure",
        "bad_level",
    ] {
        let s = summaries.iter().find(|s| s.name == name).unwrap();
        assert_eq!(
            s.state,
            crate::wire::mcp::McpServerState::Error,
            "{name} should be error"
        );
        assert!(s.error.is_some(), "{name} should have error message");
    }
    assert!(summaries
        .iter()
        .find(|s| s.name == "sse_srv")
        .unwrap()
        .error
        .as_deref()
        .unwrap()
        .contains("sse"));
    let good = summaries.iter().find(|s| s.name == "good").unwrap();
    assert_ne!(good.state, crate::wire::mcp::McpServerState::Error);
}

#[test]
fn var_expansion_and_missing_variable_errors() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    let token_var = unique_env_name("TOKEN");
    let secret = "super-secret-token-value-abcdef";
    std::env::set_var(&token_var, secret);
    let missing_var = unique_env_name("MISSING");

    write_mcp_servers(
        &cfg_path,
        json!({
            "remote": {
                "type": "http",
                "url": format!("https://example.com/mcp?key=${{{token_var}}}"),
                "headers": { "Authorization": format!("Bearer ${{{token_var}}}") },
                "env": { "ALSO": "${NOT_A_REAL_ENV_FOR_MCP_TEST}" }
            },
            "stdio": {
                "command": "python3",
                "args": ["--token", format!("${{{token_var}}}")],
                "env": {
                    "TOKEN_COPY": format!("prefix-${{{token_var}}}"),
                    "PLAIN": "literal-value"
                }
            },
            "missing": {
                "command": "python3",
                "env": {
                    "WANT": format!("${{{missing_var}}}"),
                    "OTHER": "other-secret-should-not-print-9999"
                }
            }
        }),
    );

    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let stdio = &snap.servers["stdio"];
    assert!(stdio.config_error.is_none());
    assert_eq!(stdio.args[1], secret);
    assert_eq!(stdio.env["TOKEN_COPY"], format!("prefix-{secret}"));
    assert_eq!(stdio.env["PLAIN"], "literal-value");
    let stdio_debug = format!("{stdio:?}");
    assert!(!stdio_debug.contains(secret));

    let missing = &snap.servers["missing"];
    let err = missing.config_error.as_deref().unwrap();
    assert!(
        err.contains(&missing_var),
        "error should name variable: {err}"
    );
    assert!(!err.contains("other-secret-should-not-print-9999"));
    // remote 含未设置变量，同样记配置错误。
    assert!(snap.servers["remote"].config_error.is_some());

    let secrets = missing.secrets();
    assert!(secrets
        .iter()
        .any(|s| s == "other-secret-should-not-print-9999"));
    let redacted = redact_secrets(
        "other-secret-should-not-print-9999 and other-secret-should-not-print-9999",
        &secrets,
    );
    assert_eq!(redacted, "*** and ***");
}

#[test]
fn bearer_token_substring_is_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    write_mcp_servers(
        &cfg_path,
        json!({
            "remote": {
                "url": "https://example.com/mcp",
                "headers": { "Authorization": "Bearer abcdef1234567890" }
            }
        }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let secrets = snap.servers["remote"].secrets();
    let redacted = redact_secrets("401 bad token abcdef1234567890 rejected", &secrets);
    assert!(!redacted.contains("abcdef1234567890"));
    assert!(redacted.contains("***"));
}

#[test]
fn relative_cwd_resolves_against_default_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let default_cwd = dir.path().join("workspace");
    let sub = default_cwd.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let cfg_path = dir.path().join("mcp.json");
    write_mcp_servers(
        &cfg_path,
        json!({
            "rel": { "command": "python3", "cwd": "sub" },
            "missing_cwd": { "command": "python3", "cwd": "does-not-exist" },
            "default_cwd_srv": { "command": "python3" }
        }),
    );
    let snap = read_config_file(&cfg_path, &default_cwd).unwrap();
    assert_eq!(
        snap.servers["rel"].cwd.as_deref(),
        Some(std::fs::canonicalize(&sub).unwrap().as_path())
    );
    assert!(snap.servers["missing_cwd"].config_error.is_some());
    assert_eq!(
        snap.servers["default_cwd_srv"].startup_cwd(&default_cwd),
        default_cwd
    );
}

#[test]
fn protocol_selection_and_lifecycle_modes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    write_mcp_servers(
        &cfg_path,
        json!({
            "default_proto": { "command": "python3" },
            "modern": { "command": "python3", "protocol": "2026-07-28" },
            "older": { "command": "python3", "protocol": "2025-06-18" },
            "bad_proto": { "command": "python3", "protocol": "2099-01-01" }
        }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    assert!(snap.servers["modern"].config_error.is_none());
    assert!(snap.servers["bad_proto"].config_error.is_some());

    let (mode, pv) = lifecycle_for(&snap.servers["default_proto"]);
    assert_eq!(mode, ClientLifecycleMode::Initialize);
    assert_eq!(pv, ProtocolVersion::LATEST_WITH_INITIALIZE);
    assert_eq!(pv.as_str(), "2025-11-25");

    let (mode, pv) = lifecycle_for(&snap.servers["modern"]);
    assert_eq!(
        mode,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28]
        }
    );
    assert_eq!(pv, ProtocolVersion::V_2026_07_28);

    let (mode, pv) = lifecycle_for(&snap.servers["older"]);
    assert_eq!(mode, ClientLifecycleMode::Initialize);
    assert_eq!(pv, ProtocolVersion::V_2025_06_18);
}

#[tokio::test]
async fn invalid_initial_json_keeps_error_and_recovers_on_reload() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    std::fs::write(&cfg_path, "{\n  \"mcpServers\": { bad json").unwrap();

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let list = mgr.list_result();
    assert!(list.config_error.is_some());
    assert!(list.config_error.as_deref().unwrap().contains("line"));
    assert!(list.servers.is_empty());

    write_mcp_servers(&cfg_path, json!({ "ok": { "command": "python3" } }));
    mgr.reload().await.unwrap();
    let list = mgr.list_result();
    assert!(list.config_error.is_none());
    assert_eq!(list.servers.len(), 1);
    assert_eq!(list.servers[0].name, "ok");
}

#[test]
fn child_env_whitelist_drops_sensitive_parent_vars() {
    ensure_sentinel_secret_env();
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.json");
    write_mcp_servers(
        &cfg_path,
        json!({
            "env_srv": {
                "command": "python3",
                "env": { "MOCK_ALLOWED": "explicit-allowed-value" }
            }
        }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let cfg = &snap.servers["env_srv"];
    let env = cfg.child_env_map();
    assert!(env
        .keys()
        .all(|k| !k.to_string_lossy().starts_with("YOMI_")));
    assert!(env.keys().all(|k| {
        let key = k.to_string_lossy();
        !key.starts_with("OPENAI_") && !key.starts_with("ANTHROPIC_")
    }));
    assert!(!env.contains_key(std::ffi::OsStr::new("MOCK_SECRET_SHOULD_NOT_LEAK")));
    assert_eq!(
        env.get(std::ffi::OsStr::new("MOCK_ALLOWED"))
            .map(|v| v.to_string_lossy().to_string()),
        Some("explicit-allowed-value".to_string())
    );
    if std::env::var_os("PATH").is_some() {
        assert!(env.contains_key(std::ffi::OsStr::new("PATH")));
    }
    assert!(!format!("{cfg:?}").contains("explicit-allowed-value"));
}

#[test]
fn naming_and_summary_helpers() {
    assert_eq!(sanitize_segment("foo.bar"), "foo_bar");
    assert_eq!(sanitize_segment("中文.a-b_c"), "___a-b_c");
    assert_eq!(namespace_name("my.server"), "mcp__my_server");
    assert_eq!(
        summary_text("\n  first line here\nsecond line", 250),
        "first line here"
    );
    assert_eq!(summary_text(&"x".repeat(300), 250).chars().count(), 250);
}
