use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::mcp::test_support::{
    mock_stdio_entry, output_text, pid_is_running, python3_available, read_pid_file,
    wait_pids_gone, write_mcp_toml, write_mock_script, write_plugin_mcp_text, PidGuard,
};

async fn build_kernel_with_mcp(
    dir: &Path,
    config_toml: &str,
) -> (std::sync::Arc<crate::kernel::Kernel>, PathBuf) {
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, config_toml).unwrap();
    let mut config = crate::config::Config::from_file(&config_path).unwrap();
    config.apply_env_overrides();
    config.finalize();
    let kernel = crate::build_kernel(&config, false, Some(&config_path))
        .await
        .unwrap();
    (kernel, config_path)
}

fn mcp_mgr(kernel: &crate::kernel::Kernel) -> std::sync::Arc<crate::mcp::McpManager> {
    kernel.mcp_manager.clone()
}

fn skip_without_python() -> bool {
    if python3_available() {
        false
    } else {
        eprintln!("skipping MCP stdio test: python3 not found on PATH");
        true
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // 进程 env 锁须持到 kernel 停止
async fn daemon_reload_applies_mcp_toml_even_when_config_toml_unchanged() {
    if skip_without_python() {
        return;
    }
    let _env_lock = crate::config::env_test_lock();
    let _dd = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _ld = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let _mi = crate::config::EnvGuard::remove("YOMI_MAX_ITERATIONS");

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = write_mock_script(dir);
    let pid1_file = dir.join("pid1.json");
    let pid2_file = dir.join("pid2.json");

    write_mcp_toml(
        dir,
        &json!({
            "enabled": true,
            "servers": {
                "srv": mock_stdio_entry(&script, json!({ "env": { "MOCK_PID_FILE": pid1_file } }))
            }
        }),
    );
    let config_toml = format!(
        "data_dir = \"{}\"\n\n[agent]\nmax_iterations = 5\n",
        dir.display()
    );
    let (kernel, _config_path) = build_kernel_with_mcp(dir, &config_toml).await;
    let mgr = mcp_mgr(&kernel);
    let mut pids = PidGuard::default();

    let out = mgr
        .call_tool("srv", "echo", json!({ "text": "v1" }), dir, None)
        .await
        .expect("v1 echo call");
    assert!(!out.is_error, "{}", output_text(&out));
    let (pid1, _) = read_pid_file(&pid1_file, Duration::from_secs(10)).await;
    pids.track(pid1);
    assert!(pid_is_running(pid1));

    // 只改 mcp.toml，config.toml 完全不动。
    write_mcp_toml(
        dir,
        &json!({
            "enabled": true,
            "servers": {
                "srv": mock_stdio_entry(&script, json!({
                    "env": { "MOCK_PID_FILE": pid2_file },
                    "description": "v2 description marker"
                }))
            }
        }),
    );
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["changed"], true, "{resp}");
    let applied: Vec<&str> = resp["applied"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(applied.contains(&"mcp"), "{resp}");
    assert!(wait_pids_gone(&[pid1], Duration::from_secs(10)).await);
    let (pid2, _) = read_pid_file(&pid2_file, Duration::from_secs(10)).await;
    pids.track(pid2);
    assert_ne!(pid1, pid2);
    assert!(pid_is_running(pid2));

    let out = mgr
        .call_tool("srv", "echo", json!({ "text": "v2" }), dir, None)
        .await
        .expect("v2 echo call");
    assert!(!out.is_error, "{}", output_text(&out));

    // 再次无差异 reload：不应重启进程，也不应报 changed。
    let resp2 = kernel.reload_config().await.unwrap();
    assert_eq!(resp2["changed"], false, "{resp2}");
    assert!(pid_is_running(pid2));

    kernel.stop().await;
    assert!(wait_pids_gone(&[pid2], Duration::from_secs(10)).await);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // 进程 env 锁须持到 kernel 停止
async fn daemon_reload_isolates_bad_plugin_mcp_from_config_toml() {
    if skip_without_python() {
        return;
    }
    let _env_lock = crate::config::env_test_lock();
    let _dd = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _ld = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let _mi = crate::config::EnvGuard::remove("YOMI_MAX_ITERATIONS");

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = write_mock_script(dir);
    let pid1_file = dir.join("pid1.json");
    let pid2_file = dir.join("pid2.json");

    write_mcp_toml(
        dir,
        &json!({
            "servers": {
                "srv": mock_stdio_entry(&script, json!({ "env": { "MOCK_PID_FILE": pid1_file } }))
            }
        }),
    );
    let base_toml = format!(
        "data_dir = \"{}\"\n\n[agent]\nmax_iterations = 5\n",
        dir.display()
    );
    let (kernel, config_path) = build_kernel_with_mcp(dir, &base_toml).await;
    let mgr = mcp_mgr(&kernel);
    let mut pids = PidGuard::default();

    let out = mgr
        .call_tool("srv", "echo", json!({ "text": "v1" }), dir, None)
        .await
        .expect("v1 echo call");
    assert!(!out.is_error);
    let (pid1, _) = read_pid_file(&pid1_file, Duration::from_secs(10)).await;
    pids.track(pid1);

    // 插件 mcp.toml 语法坏（含密钥哨兵）：config.toml 照常生效，坏包移除且错误不泄密。
    std::fs::write(
        &config_path,
        base_toml.replace("max_iterations = 5", "max_iterations = 7"),
    )
    .unwrap();
    let secret = "sk-live-mcp-secret-999";
    write_plugin_mcp_text(
        dir,
        "srv",
        &format!(
            "enabled = true\n[servers.srv]\ncommand = \"python3\"\nenv = {{ TOKEN = \"{secret}\" }}\nbroken line = = \"{secret}\"\n"
        ),
    );
    let resp_bad_pkg = kernel.reload_config().await.unwrap();
    assert_eq!(resp_bad_pkg["changed"], true, "{resp_bad_pkg}");
    assert_eq!(kernel.config_store().get().file.agent.max_iterations, 7);
    assert!(wait_pids_gone(&[pid1], Duration::from_secs(10)).await);
    assert!(!pid2_file.exists());
    let mcp_list = mgr.list_result();
    assert!(mcp_list.servers.is_empty(), "{mcp_list:?}");
    let mcp_err = mcp_list.config_error.as_deref().unwrap_or("");
    assert!(mcp_err.contains("mcp.toml"), "{mcp_err}");
    assert!(mcp_err.contains("line"), "{mcp_err}");
    assert!(!mcp_err.contains(secret), "leaked secret: {mcp_err}");
    assert!(!mcp_err.contains("broken line"), "source leaked: {mcp_err}");

    // config.toml 命中 restart_only：整次拒绝，磁盘 MCP 配置也不应用。
    write_mcp_toml(
        dir,
        &json!({
            "servers": {
                "srv": mock_stdio_entry(&script, json!({ "env": { "MOCK_PID_FILE": pid2_file } }))
            }
        }),
    );
    std::fs::write(
        &config_path,
        format!("log_dir = \"/tmp/yomi-reload-mcp-restart-only\"\n{base_toml}"),
    )
    .unwrap();
    let err2 = kernel.reload_config().await.unwrap_err().to_string();
    assert!(err2.contains("log_dir"), "{err2}");
    assert_eq!(kernel.config_store().get().file.agent.max_iterations, 7);
    assert!(mgr.list_result().servers.is_empty());
    assert!(!pid2_file.exists());

    // 修好 config.toml 后一次 reload 应用 MCP v2。
    std::fs::write(
        &config_path,
        base_toml.replace("max_iterations = 5", "max_iterations = 9"),
    )
    .unwrap();
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["changed"], true, "{resp}");
    assert_eq!(kernel.config_store().get().file.agent.max_iterations, 9);
    let (pid2, _) = read_pid_file(&pid2_file, Duration::from_secs(10)).await;
    pids.track(pid2);
    assert_ne!(pid1, pid2);

    let resp_unchanged = kernel.reload_config().await.unwrap();
    assert_eq!(resp_unchanged["changed"], false, "{resp_unchanged}");

    kernel.stop().await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // 进程 env 锁须持到 kernel 停止
async fn daemon_reload_isolates_per_server_type_error() {
    if skip_without_python() {
        return;
    }
    let _env_lock = crate::config::env_test_lock();
    let _dd = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _ld = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let _mi = crate::config::EnvGuard::remove("YOMI_MAX_ITERATIONS");

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = write_mock_script(dir);
    let good_pid_file = dir.join("good_pid.json");

    let mut bad_entry = mock_stdio_entry(&script, json!({}));
    bad_entry["args"] = Value::String("sk-type-secret-777".to_string());
    let good_entry = mock_stdio_entry(
        &script,
        json!({ "env": { "MOCK_PID_FILE": good_pid_file } }),
    );
    write_mcp_toml(dir, &json!({ "servers": { "good": good_entry.clone() } }));
    let config_toml = format!("data_dir = \"{}\"\n", dir.display());
    let (kernel, _config_path) = build_kernel_with_mcp(dir, &config_toml).await;
    let mgr = mcp_mgr(&kernel);
    let mut pids = PidGuard::default();

    write_mcp_toml(
        dir,
        &json!({ "servers": { "bad": bad_entry, "good": good_entry } }),
    );
    let resp = kernel.reload_config().await.unwrap();
    assert_eq!(resp["changed"], true, "{resp}");
    let applied = resp["applied"].as_array().expect("applied array");
    assert!(applied.iter().any(|v| v == "mcp"), "{resp}");

    let summaries = mgr.server_summaries();
    let bad = summaries
        .iter()
        .find(|s| s.name == "bad")
        .expect("bad summary");
    let bad_err = bad.error.as_deref().unwrap_or("");
    assert!(
        !bad_err.is_empty(),
        "expected config_error surfaced: {bad:?}"
    );
    assert!(
        !bad_err.contains("sk-type-secret-777"),
        "leaked secret: {bad_err}"
    );
    assert_eq!(bad.tool_count, 0);

    let good_out = mgr
        .call_tool("good", "echo", json!({ "text": "ok" }), dir, None)
        .await
        .expect("good server still works");
    assert!(!good_out.is_error, "{}", output_text(&good_out));
    let (good_pid, _) = read_pid_file(&good_pid_file, Duration::from_secs(10)).await;
    pids.track(good_pid);

    let resp_unchanged = kernel.reload_config().await.unwrap();
    assert_eq!(resp_unchanged["changed"], false, "{resp_unchanged}");

    kernel.stop().await;
    assert!(wait_pids_gone(&[good_pid], Duration::from_secs(10)).await);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // 进程 env 锁须持到 kernel 停止
async fn daemon_reload_config_parse_error_records_bare_last_error() {
    let _env_lock = crate::config::env_test_lock();
    let _dd = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _ld = crate::config::EnvGuard::remove("YOMI_LOG_DIR");
    let _mi = crate::config::EnvGuard::remove("YOMI_MAX_ITERATIONS");

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config_toml = format!("data_dir = \"{}\"\nmax_iterations = 5\n", dir.display());
    let (kernel, config_path) = build_kernel_with_mcp(dir, &config_toml).await;
    std::fs::write(&config_path, "[agent]\nmax_iterations = \"not-a-number\"\n").unwrap();

    let err = kernel.reload_config().await.unwrap_err().to_string();
    let last = kernel.config_status().last_error.expect("last_error set");
    assert!(!last.starts_with("Configuration error: "), "{last}");
    assert_eq!(
        err,
        format!("Configuration error: {last}"),
        "{err} vs {last}"
    );

    kernel.stop().await;
}
