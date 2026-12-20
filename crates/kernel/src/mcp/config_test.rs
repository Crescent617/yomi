use rmcp::model::ProtocolVersion;
use rmcp::service::ClientLifecycleMode;
use serde_json::json;

use super::{
    namespace_name, read_config_file, redact_secrets, sanitize_segment, summary_text,
    McpTransportKind,
};
use crate::permission::Level;
use crate::tools::{ToolCatalog, ToolExposure};

use super::super::connection::lifecycle_for;
use super::super::test_support::{ensure_sentinel_secret_env, unique_env_name, write_mcp_servers};
use super::super::McpManager;

#[test]
fn missing_mcp_toml_is_empty_config() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    assert!(snap.enabled);
    assert!(snap.servers.is_empty());
    assert!(snap.config_error.is_none());

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    assert!(!mgr.has_deferred_tools());
    assert!(mgr.catalog_tools().is_empty());
    assert!(mgr.server_summaries().is_empty());
    let list = mgr.list_result();
    assert!(list.config_error.is_none());
    assert_eq!(list.path, cfg_path.display().to_string());
}

#[test]
fn auto_transport_detection_and_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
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
    assert!(mgr.has_deferred_tools());
    let disabled_only = tempfile::tempdir().unwrap();
    write_mcp_servers(
        &disabled_only.path().join("mcp.toml"),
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
    let cfg_path = dir.path().join("mcp.toml");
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
    let cfg_path = dir.path().join("mcp.toml");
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
    let cfg_path = dir.path().join("mcp.toml");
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
    let cfg_path = dir.path().join("mcp.toml");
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
    let cfg_path = dir.path().join("mcp.toml");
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
async fn invalid_initial_toml_keeps_error_and_recovers_on_reload() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
    std::fs::write(&cfg_path, "enabled = [\n").unwrap();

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
    let cfg_path = dir.path().join("mcp.toml");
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
    let cfg_path = dir.path().join("mcp.toml");
    std::fs::write(
        &cfg_path,
        "[servers.\"  \"]\ncommand = \"python3\"\n\n[servers.good]\ncommand = \"python3\"\n",
    )
    .unwrap();
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    assert!(
        snap.config_error.is_none(),
        "per-server error must not fail whole file"
    );
    let blank = snap.servers.get("  ").expect("blank server key preserved");
    assert!(blank
        .config_error
        .as_deref()
        .is_some_and(|e| e.contains("blank")));
    assert!(snap.servers["good"].config_error.is_none());

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let summaries = mgr.server_summaries();
    let blank_summary = summaries.iter().find(|s| s.name == "  ").unwrap();
    assert_eq!(blank_summary.state, crate::wire::mcp::McpServerState::Error);
    assert!(!mgr
        .static_namespaces()
        .iter()
        .any(|ns| ns.name == blank_summary.namespace));
    assert_eq!(
        summary_text("\n  first line here\nsecond line", 250),
        "first line here"
    );
    assert_eq!(summary_text(&"x".repeat(300), 250).chars().count(), 250);
}

#[test]
fn handwritten_toml_with_comments_subtable_and_var_expansion() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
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
    std::fs::write(&cfg_path, &toml_text).unwrap();
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    let gh = &snap.servers["github"];
    assert!(gh.config_error.is_none(), "{:?}", gh.config_error);
    assert_eq!(gh.command.as_deref(), Some("npx"));
    assert_eq!(gh.args, vec!["-y", "@modelcontextprotocol/server-github"]);
    assert_eq!(gh.env.get("GITHUB_TOKEN").map(String::as_str), Some(secret));
    assert_eq!(gh.env.get("PLAIN_FLAG").map(String::as_str), Some("yes"));
    assert_eq!(gh.startup_timeout_secs, 45);
    assert!(gh.secrets().iter().any(|s| s == secret));

    // 别名 mcpServers / mcp_servers 也可解析。
    for alias in ["mcpServers", "mcp_servers"] {
        let alias_path = dir.path().join(format!("{alias}.toml"));
        std::fs::write(
            &alias_path,
            format!("[{alias}.aliased]\nurl = \"https://example.com/mcp\"\n"),
        )
        .unwrap();
        let s = read_config_file(&alias_path, dir.path()).unwrap();
        assert_eq!(s.servers.len(), 1);
        assert!(s.servers.contains_key("aliased"));
    }
    std::env::remove_var(&var);
}

#[test]
fn startup_timeout_secs_clamped_to_1_120() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
    write_mcp_servers(
        &cfg_path,
        json!({
            "high": { "command": "python3", "startup_timeout_secs": 999 },
            "zero": { "command": "python3", "startup_timeout_secs": 0 },
            "default": { "command": "python3" }
        }),
    );
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
    assert_eq!(snap.servers["high"].startup_timeout_secs, 120);
    assert_eq!(snap.servers["zero"].startup_timeout_secs, 1);
    assert_eq!(snap.servers["default"].startup_timeout_secs, 30);
}

#[tokio::test]
async fn per_server_field_type_errors_isolated_and_disabled_still_shows_error() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
    write_mcp_servers(
        &cfg_path,
        json!({
            "bad_args": { "command": "python3", "args": "--flag" },
            "bad_env": { "command": "python3", "env": { "TOKEN": 123 } },
            "bad_disabled": { "command": "python3", "args": "--flag", "disabled": true },
            "good": { "command": "python3" }
        }),
    );

    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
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
    let cfg_path = dir.path().join("mcp.toml");
    write_mcp_servers(
        &cfg_path,
        json!({
            "s1": { "command": "python3", "headers": "Bearer sk-sentinel-123" },
            "s2": { "command": "python3", "startup_timeout_secs": "new-secret-token" },
            "s3": { "command": "python3", "env": "TOKEN=sk-sentinel-456" },
            "ok": { "command": "python3" }
        }),
    );
    let sentinels = ["sk-sentinel-123", "new-secret-token", "sk-sentinel-456"];
    let snap = read_config_file(&cfg_path, dir.path()).unwrap();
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
async fn whole_file_toml_errors_strip_secret_and_source_line_and_keep_old_config() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
    write_mcp_servers(&cfg_path, json!({ "old_srv": { "command": "python3" } }));
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());

    let syntax_bad = concat!(
        "enabled = true\n",
        "[servers.srv]\n",
        "command = \"python3\"\n",
        "env = { TOKEN = \"sk-toml-env-secret-111\" }\n",
        "broken = = \"sk-toml-sentinel-123\"\n"
    );
    std::fs::write(&cfg_path, syntax_bad).unwrap();

    let direct_err = read_config_file(&cfg_path, dir.path()).unwrap_err();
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
    let list = mgr.list_result();
    let list_err = list.config_error.as_deref().unwrap_or("");
    for bad in ["sk-toml-sentinel-123", "sk-toml-env-secret-111", "broken ="] {
        assert!(!list_err.contains(bad), "list_err leaked {bad}: {list_err}");
    }
    assert!(list.enabled);
    assert_eq!(list.servers.len(), 1);
    assert_eq!(list.servers[0].name, "old_srv");

    // 顶层字段类型错误（非逐 server 表内字段错误）同样整文件报错且不泄密。
    for bad_toml in [
        "enabled = \"sk-top-bool-sentinel-999\"\n",
        "servers = \"sk-top-table-sentinel-888\"\n",
    ] {
        std::fs::write(&cfg_path, bad_toml).unwrap();
        let err = read_config_file(&cfg_path, dir.path()).unwrap_err();
        assert!(!err.contains("sentinel"), "{err}");
        assert!(err.contains("line"), "{err}");
        assert!(!err.contains("= \""), "source snippet leaked: {err}");
    }
}
