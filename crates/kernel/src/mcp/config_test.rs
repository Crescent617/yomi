use rmcp::model::ProtocolVersion;
use rmcp::service::ClientLifecycleMode;
use serde_json::json;

use super::{
    namespace_name, parse_mcp_toml_text, read_extensions_config, redact_secrets, sanitize_segment,
    summary_text, McpTransportKind,
};
use crate::permission::Level;
use crate::tools::{ToolCatalog, ToolExposure};

use super::super::connection::lifecycle_for;
use super::super::test_support::{
    ensure_sentinel_secret_env, read_test_snapshot, unique_env_name, write_mcp_servers,
    write_plugin_mcp, write_plugin_mcp_text,
};

use super::super::McpManager;

#[test]
fn no_extension_mcp_is_empty_config() {
    let dir = tempfile::tempdir().unwrap();
    let snap = read_test_snapshot(dir.path());
    assert!(snap.enabled);
    assert!(snap.servers.is_empty());
    assert!(snap.config_error.is_none());

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    assert!(!mgr.has_deferred_tools());
    assert!(mgr.catalog_tools().is_empty());
    assert!(mgr.server_summaries().is_empty());
    let list = mgr.list_result();
    assert!(list.config_error.is_none());
    assert_eq!(
        list.path,
        dir.path().join("extensions").display().to_string()
    );
}

#[test]
fn auto_transport_detection_and_defaults() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_servers(
        dir.path(),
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

    let snap = read_test_snapshot(dir.path());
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
    assert!(mgr.has_deferred_tools());
    let disabled_only = tempfile::tempdir().unwrap();
    write_mcp_servers(
        disabled_only.path(),
        json!({ "d": { "command": "bin", "disabled": true } }),
    );
    let mgr2 = McpManager::new(
        disabled_only.path().to_path_buf(),
        disabled_only.path().to_path_buf(),
    );
    assert!(!mgr2.has_deferred_tools());
    let summaries = mgr.server_summaries();
    let d = summaries.iter().find(|s| s.name == "disabled_srv").unwrap();
    assert_eq!(d.state, crate::wire::mcp::McpServerState::Disabled);
}

#[test]
fn per_server_errors_do_not_break_other_servers() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_servers(
        dir.path(),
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
    let token_var = unique_env_name("TOKEN");
    let secret = "super-secret-token-value-abcdef";
    std::env::set_var(&token_var, secret);
    let missing_var = unique_env_name("MISSING");

    write_mcp_servers(
        dir.path(),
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

    let snap = read_test_snapshot(dir.path());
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
    write_mcp_servers(
        dir.path(),
        json!({
            "remote": {
                "url": "https://example.com/mcp",
                "headers": { "Authorization": "Bearer abcdef1234567890" }
            }
        }),
    );
    let snap = read_test_snapshot(dir.path());
    let secrets = snap.servers["remote"].secrets();
    let redacted = redact_secrets("401 bad token abcdef1234567890 rejected", &secrets);
    assert!(!redacted.contains("abcdef1234567890"));
    assert!(redacted.contains("***"));
}

#[test]
fn relative_cwd_resolves_against_plugin_dir() {
    let dir = tempfile::tempdir().unwrap();
    let default_cwd = dir.path().join("workspace");
    write_mcp_servers(
        dir.path(),
        json!({
            "rel": { "command": "python3", "cwd": "sub" },
            "missing_cwd": { "command": "python3", "cwd": "does-not-exist" },
            "default_cwd_srv": { "command": "python3" }
        }),
    );
    let plugin_sub = dir.path().join("extensions/rel/sub");
    std::fs::create_dir_all(&plugin_sub).unwrap();
    let snap = read_test_snapshot(dir.path());
    assert_eq!(
        snap.servers["rel"].cwd.as_deref(),
        Some(std::fs::canonicalize(&plugin_sub).unwrap().as_path())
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
    write_mcp_servers(
        dir.path(),
        json!({
            "default_proto": { "command": "python3" },
            "modern": { "command": "python3", "protocol": "2026-07-28" },
            "older": { "command": "python3", "protocol": "2025-06-18" },
            "bad_proto": { "command": "python3", "protocol": "2099-01-01" }
        }),
    );
    let snap = read_test_snapshot(dir.path());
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
async fn invalid_initial_toml_keeps_error_and_recovers_on_reload() {
    let dir = tempfile::tempdir().unwrap();
    write_plugin_mcp_text(dir.path(), "bad", "enabled = [\n");

    // 不依赖任何外部进程：server 命令指向不存在的二进制，连接即刻以
    // spawn 失败收场（原实现用真 python3，reload 会吃满 30s 启动超时）。
    // 本测试只断配置错误保留与恢复，不断连接行为。
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let list = mgr.list_result();
    assert!(list.config_error.is_some());
    assert!(list.config_error.as_deref().unwrap().contains("line"));
    assert!(list.servers.is_empty());

    write_plugin_mcp_text(
        dir.path(),
        "bad",
        "enabled = true\n[servers.inner]\ncommand = \"yomi-test-no-such-binary-xyz\"\n",
    );
    write_plugin_mcp(
        dir.path(),
        "ok",
        &json!({ "inner": { "command": "yomi-test-no-such-binary-xyz" } }),
    );
    mgr.reload().await.unwrap();
    let list = mgr.list_result();
    assert!(list.config_error.is_none());
    assert_eq!(list.servers.len(), 2);
    assert!(list.servers.iter().any(|s| s.name == "ok"));
}

#[test]
fn child_env_whitelist_drops_sensitive_parent_vars() {
    ensure_sentinel_secret_env();
    let dir = tempfile::tempdir().unwrap();
    write_mcp_servers(
        dir.path(),
        json!({
            "env_srv": {
                "command": "python3",
                "env": { "MOCK_ALLOWED": "explicit-allowed-value" }
            }
        }),
    );
    let snap = read_test_snapshot(dir.path());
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
    assert_eq!(namespace_name("github"), "mcp__github");
    let hashed = namespace_name("my.server");
    assert!(hashed.starts_with("mcp__my_server_"), "{hashed}");
    assert_ne!(namespace_name("my.server"), namespace_name("my_server"));
    assert_ne!(namespace_name("a.b"), namespace_name("a_b"));
    // 含 "__" 或超长（>32 字节）server 名同样走带哈希前缀，且 namespace_name 即工具名前缀来源。
    assert_eq!(namespace_name("a__b"), super::server_ns_prefix("a__b"));
    assert!(namespace_name("a__b").starts_with("mcp__a__b_"));
    assert_ne!(namespace_name("a__b"), namespace_name("a__c"));
    let long_ns = namespace_name(&"s".repeat(100));
    assert_eq!(long_ns.len(), 5 + 32 + 1 + 8, "{long_ns}");
    assert!(namespace_name("github").len() <= 37);
}

#[test]
fn blank_server_name_records_per_server_config_error() {
    let dir = tempfile::tempdir().unwrap();
    let (parsed, file_err) = parse_mcp_toml_text(
        "[servers.\"  \"]\ncommand = \"python3\"\n\n[servers.good]\ncommand = \"python3\"\n",
        dir.path(),
        "test",
    );
    assert!(file_err.is_none());
    let blank = parsed.get("  ").expect("blank server key preserved");
    assert!(blank
        .config_error
        .as_deref()
        .is_some_and(|e| e.contains("blank")));
    assert!(parsed["good"].config_error.is_none());

    write_plugin_mcp(
        dir.path(),
        "badurl",
        &json!({ "inner": { "url": "ftp://example.com", "type": "http" } }),
    );
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let summaries = mgr.server_summaries();
    let badurl_summary = summaries.iter().find(|s| s.name == "badurl").unwrap();
    assert_eq!(
        badurl_summary.state,
        crate::wire::mcp::McpServerState::Error
    );
    assert!(!mgr
        .static_namespaces()
        .iter()
        .any(|ns| ns.name == badurl_summary.namespace));
    assert_eq!(
        summary_text("\n  first line here\nsecond line", 250),
        "first line here"
    );
    assert_eq!(summary_text(&"x".repeat(300), 250).chars().count(), 250);
}

#[test]
fn handwritten_toml_with_comments_subtable_and_var_expansion() {
    let dir = tempfile::tempdir().unwrap();
    let var = super::super::test_support::unique_env_name("GH_TOKEN");
    let secret = "ghp_handwritten_secret_98765";
    std::env::set_var(&var, secret);

    let toml_text = format!(
        r#"# MCP configuration comments are supported
enabled = true

[servers.github] # inline comment
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
type = "stdio"
exposure = "deferred"
level = "caution"
startup_timeout_secs = 45

[servers.github.env]
GITHUB_TOKEN = "${{{var}}}"
PLAIN_FLAG = "yes"
"#
    );
    let (servers, file_err) = parse_mcp_toml_text(&toml_text, dir.path(), "test");
    assert!(file_err.is_none());
    let gh = &servers["github"];
    assert!(gh.config_error.is_none(), "{:?}", gh.config_error);
    assert_eq!(gh.command.as_deref(), Some("npx"));
    assert_eq!(gh.args, vec!["-y", "@modelcontextprotocol/server-github"]);
    assert_eq!(gh.env.get("GITHUB_TOKEN").map(String::as_str), Some(secret));
    assert_eq!(gh.env.get("PLAIN_FLAG").map(String::as_str), Some("yes"));
    assert_eq!(gh.startup_timeout_secs, 45);
    assert!(gh.secrets().iter().any(|s| s == secret));

    for alias in ["mcpServers", "mcp_servers"] {
        let (s, err) = parse_mcp_toml_text(
            &format!("[{alias}.aliased]\nurl = \"https://example.com/mcp\"\n"),
            dir.path(),
            "alias",
        );
        assert!(err.is_none());
        assert_eq!(s.len(), 1);
        assert!(s.contains_key("aliased"));
    }
    std::env::remove_var(&var);
}

#[test]
fn startup_timeout_secs_clamped_to_1_120() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_servers(
        dir.path(),
        json!({
            "high": { "command": "python3", "startup_timeout_secs": 999 },
            "zero": { "command": "python3", "startup_timeout_secs": 0 },
            "default": { "command": "python3" }
        }),
    );
    let snap = read_test_snapshot(dir.path());
    assert_eq!(snap.servers["high"].startup_timeout_secs, 120);
    assert_eq!(snap.servers["zero"].startup_timeout_secs, 1);
    assert_eq!(snap.servers["default"].startup_timeout_secs, 30);
}

#[tokio::test]
async fn per_server_field_type_errors_isolated_and_disabled_still_shows_error() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_servers(
        dir.path(),
        json!({
            "bad_args": { "command": "python3", "args": "--flag" },
            "bad_env": { "command": "python3", "env": { "TOKEN": 123 } },
            "bad_disabled": { "command": "python3", "args": "--flag", "disabled": true },
            "good": { "command": "python3" }
        }),
    );

    let snap = read_test_snapshot(dir.path());
    assert!(snap.config_error.is_none());
    assert!(snap.servers["bad_args"].config_error.is_some());
    assert!(snap.servers["bad_env"].config_error.is_some());
    assert!(snap.servers["bad_disabled"].config_error.is_some());
    assert!(snap.servers["good"].config_error.is_none());
    assert!(snap.servers["bad_args"].command.is_none());

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let summaries = mgr.server_summaries();
    for name in ["bad_args", "bad_env"] {
        let s = summaries.iter().find(|s| s.name == name).unwrap();
        assert_eq!(s.state, crate::wire::mcp::McpServerState::Error, "{s:?}");
        assert!(s.error.as_deref().is_some_and(|e| !e.is_empty()));
        assert_eq!(s.tool_count, 0);
    }
    let bd = summaries.iter().find(|s| s.name == "bad_disabled").unwrap();
    assert_eq!(bd.state, crate::wire::mcp::McpServerState::Disabled);
    assert!(bd.error.as_deref().is_some_and(|e| !e.is_empty()), "{bd:?}");
    let good = summaries.iter().find(|s| s.name == "good").unwrap();
    assert_ne!(good.state, crate::wire::mcp::McpServerState::Error);

    for srv in ["bad_args", "bad_disabled"] {
        let r = mgr.call_tool(srv, "t", json!({}), dir.path(), None).await;
        assert!(r.is_err(), "{srv} must be refused before connect");
    }
}

#[test]
fn serde_field_type_errors_never_leak_sentinel_values() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_servers(
        dir.path(),
        json!({
            "s1": { "command": "python3", "headers": "Bearer sk-sentinel-123" },
            "s2": { "command": "python3", "startup_timeout_secs": "new-secret-token" },
            "s3": { "command": "python3", "env": "TOKEN=sk-sentinel-456" },
            "ok": { "command": "python3" }
        }),
    );
    let sentinels = ["sk-sentinel-123", "new-secret-token", "sk-sentinel-456"];
    let snap = read_test_snapshot(dir.path());
    for name in ["s1", "s2", "s3"] {
        let cfg = &snap.servers[name];
        let err = cfg.config_error.as_deref().unwrap_or("");
        assert!(!err.is_empty(), "{name} expected config_error");
        for secret in sentinels {
            assert!(!err.contains(secret), "{name} leaked {secret}: {err}");
        }
    }

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    for s in mgr.server_summaries() {
        if let Some(err) = s.error {
            for secret in sentinels {
                assert!(!err.contains(secret), "summary leaked {secret}: {err}");
            }
        }
    }
}

#[tokio::test]
async fn broken_package_toml_strips_secret_and_isolates_package() {
    let dir = tempfile::tempdir().unwrap();
    write_plugin_mcp(
        dir.path(),
        "alpha",
        &json!({ "a": { "command": "python3" } }),
    );
    write_plugin_mcp(
        dir.path(),
        "beta",
        &json!({ "b": { "command": "python3" } }),
    );
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    assert_eq!(mgr.list_result().servers.len(), 2);

    let syntax_bad = concat!(
        "enabled = true\n",
        "[servers.srv]\n",
        "command = \"python3\"\n",
        "env = { TOKEN = \"sk-toml-env-secret-111\" }\n",
        "broken = = \"sk-toml-sentinel-123\"\n"
    );
    write_plugin_mcp_text(dir.path(), "beta", syntax_bad);

    let (_, direct_err_opt) = parse_mcp_toml_text(syntax_bad, dir.path(), "beta/mcp.toml");
    let direct_err = direct_err_opt.unwrap();
    for bad in ["sk-toml-sentinel-123", "sk-toml-env-secret-111", "broken ="] {
        assert!(
            !direct_err.contains(bad),
            "direct_err leaked {bad}: {direct_err}"
        );
    }
    assert!(direct_err.contains("line"), "{direct_err}");
    assert!(direct_err.contains("invalid MCP config"), "{direct_err}");

    let list = mgr.reload().await.expect("bad toml reload returns Ok list");
    let reload_err = list.config_error.as_deref().unwrap_or("");
    for bad in ["sk-toml-sentinel-123", "sk-toml-env-secret-111", "broken ="] {
        assert!(
            !reload_err.contains(bad),
            "reload_err leaked {bad}: {reload_err}"
        );
    }
    assert!(reload_err.contains("line"), "{reload_err}");
    assert!(list.config_error.is_some());
    assert_eq!(list.servers.len(), 1);
    assert_eq!(list.servers[0].name, "alpha");

    for bad_toml in [
        "enabled = \"sk-top-bool-sentinel-999\"\n",
        "servers = \"sk-top-table-sentinel-888\"\n",
    ] {
        let (_, err_opt) = parse_mcp_toml_text(bad_toml, dir.path(), "bad");
        let err = err_opt.unwrap();
        assert!(!err.contains("sentinel"), "{err}");
        assert!(err.contains("line"), "{err}");
        assert!(!err.contains("= \""), "source snippet leaked: {err}");
    }
}

#[test]
fn package_server_naming_and_default_descriptions() {
    let dir = tempfile::tempdir().unwrap();
    let ext_root = dir.path().join("extensions");
    std::fs::create_dir_all(ext_root.join("solo")).unwrap();
    std::fs::write(
        ext_root.join("solo/ext.toml"),
        "[ext]\nname = \"solo\"\nversion = \"0.1.0\"\ndescription = \"Solo plugin tools\"\n",
    )
    .unwrap();
    write_plugin_mcp(
        dir.path(),
        "solo",
        &json!({ "inner": { "command": "python3" } }),
    );
    write_plugin_mcp(
        dir.path(),
        "multi",
        &json!({
            "a": { "command": "python3" },
            "b": { "command": "python3", "description": "Custom B" }
        }),
    );
    std::fs::create_dir_all(ext_root.join("multi")).unwrap();
    std::fs::write(
        ext_root.join("multi/ext.toml"),
        "[ext]\nname = \"multi\"\nversion = \"0.1.0\"\ndescription = \"Multi plugin\"\n",
    )
    .unwrap();

    let snap = read_extensions_config(&ext_root);
    assert!(snap.config_error.is_none());
    assert_eq!(snap.servers.len(), 3);
    assert_eq!(snap.servers["solo"].name, "solo");
    assert_eq!(
        snap.servers["solo"].description.as_deref(),
        Some("Solo plugin tools")
    );
    assert_eq!(snap.servers["multi-a"].name, "multi-a");
    assert_eq!(
        snap.servers["multi-a"].description.as_deref(),
        Some("Multi plugin: a")
    );
    assert_eq!(
        snap.servers["multi-b"].description.as_deref(),
        Some("Custom B")
    );
}

#[test]
fn ext_dir_var_and_relative_cwd_resolve_against_plugin_dir() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("pkg");
    std::fs::create_dir_all(ext_dir.join("work")).unwrap();
    let ext_dir = std::fs::canonicalize(&ext_dir).unwrap();
    let (map, file_err) = parse_mcp_toml_text(
        "[servers.s]\ncommand = \"${EXT_DIR}/bin/run\"\nargs = [\"${EXT_DIR}/main.py\"]\ncwd = \"work\"\n",
        &ext_dir,
        "test",
    );
    assert!(file_err.is_none(), "{file_err:?}");
    let s = &map["s"];
    assert!(s.config_error.is_none(), "{:?}", s.config_error);
    let expected_cmd = format!("{}/bin/run", ext_dir.display());
    assert_eq!(s.command.as_deref(), Some(expected_cmd.as_str()));
    assert_eq!(s.args, vec![format!("{}/main.py", ext_dir.display())]);
    assert_eq!(
        s.cwd.as_deref(),
        Some(ext_dir.join("work").canonicalize().unwrap().as_path())
    );
    assert!(!s
        .secrets()
        .iter()
        .any(|v| v.contains(&ext_dir.display().to_string())));
}

#[test]
fn cross_package_global_name_collision_is_reported_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    write_plugin_mcp(
        dir.path(),
        "foo",
        &json!({ "bar": { "command": "python3" }, "baz": { "command": "python3" } }),
    );
    write_plugin_mcp(
        dir.path(),
        "foo-bar",
        &json!({ "only": { "command": "other" } }),
    );
    let snap = read_test_snapshot(dir.path());
    assert_eq!(snap.servers.len(), 2, "{:?}", snap.servers.keys());
    assert_eq!(snap.servers["foo-bar"].command.as_deref(), Some("python3"));
    let err = snap.config_error.expect("collision error");
    assert!(err.contains("duplicate MCP server name 'foo-bar'"), "{err}");
    assert!(err.contains("foo-bar/mcp.toml"), "{err}");
}

#[cfg(unix)]
#[test]
fn broken_symlink_in_extensions_dir_is_skipped_without_global_error() {
    let dir = tempfile::tempdir().unwrap();
    write_plugin_mcp(
        dir.path(),
        "good",
        &json!({ "s": { "command": "python3" } }),
    );
    let ext_root = dir.path().join("extensions");
    std::os::unix::fs::symlink(ext_root.join("no_such_target"), ext_root.join("dangling")).unwrap();
    std::fs::write(ext_root.join("plain_file"), "ignored").unwrap();

    let snap = read_extensions_config(&ext_root);
    assert!(snap.config_error.is_none(), "{:?}", snap.config_error);
    assert_eq!(snap.servers.len(), 1);
    assert!(snap.servers.contains_key("good"));
}

#[test]
fn extensions_path_being_a_file_reports_global_config_error() {
    let dir = tempfile::tempdir().unwrap();
    let ext_path = dir.path().join("extensions");
    std::fs::write(&ext_path, "not a dir").unwrap();
    let snap = read_extensions_config(&ext_path);
    assert!(snap.enabled);
    assert!(snap.servers.is_empty());
    let err = snap.config_error.expect("global config_error");
    assert!(err.contains("read extensions dir"), "{err}");
}

#[test]
fn non_regular_or_oversized_mcp_toml_is_isolated_to_package() {
    let dir = tempfile::tempdir().unwrap();
    write_plugin_mcp(
        dir.path(),
        "good",
        &json!({ "s": { "command": "python3" } }),
    );
    let ext_root = dir.path().join("extensions");
    std::fs::create_dir_all(ext_root.join("dirpkg/mcp.toml")).unwrap();
    std::fs::create_dir_all(ext_root.join("bigpkg")).unwrap();
    std::fs::write(
        ext_root.join("bigpkg/mcp.toml"),
        format!(
            "[servers.a]\ncommand = \"x\"\n# {}\n",
            "y".repeat(1024 * 1024)
        ),
    )
    .unwrap();

    let snap = read_extensions_config(&ext_root);
    assert_eq!(snap.servers.len(), 1);
    assert!(snap.servers.contains_key("good"));
    let err = snap.config_error.expect("global config_error");
    assert!(err.contains("dirpkg/mcp.toml: not a regular file"), "{err}");
    assert!(err.contains("bigpkg/mcp.toml: exceeds 1 MiB"), "{err}");
}
