use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::McpManager;
use crate::permission::Level;
use crate::tools::exposure::ToolExposurePolicy;
use crate::tools::{ToolCatalog, ToolExposure, ToolRegistry};

use super::super::test_support::{
    ensure_sentinel_secret_env, fast_manager_config, find_tool, mock_stdio_entry, output_text,
    pid_is_running, poll_until, python3_available, read_call_log_names, read_pid_file,
    test_exec_ctx, wait_initial_catalog, wait_pids_gone, write_mcp_servers, write_mock_script,
    PidGuard,
};

fn live_pool_count(mgr: &McpManager, server: &str) -> usize {
    mgr.pool
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(k, c)| k.server() == server && c.is_alive())
        .count()
}

fn require_python() -> bool {
    if python3_available() {
        true
    } else {
        eprintln!("skipping MCP stdio test: python3 not found on PATH");
        false
    }
}

#[tokio::test]
async fn stdio_end_to_end_catalog_exec_and_probe() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({ "mock": mock_stdio_entry(&script, json!({})) }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);

        let catalog = mgr.catalog_tools();
        assert_eq!(catalog.len(), 11, "12 raw tools minus 1 bad schema");
        let echo = find_tool(&mgr, "mcp__mock__echo").expect("echo in catalog");
        let bad_yomi = crate::mcp::tool::mcp_tool_name("mock", "bad_schema_tool");
        assert!(find_tool(&mgr, &bad_yomi).is_none());

        assert_eq!(echo.level(), Some(Level::Caution));
        assert_eq!(echo.exposure(), ToolExposure::Deferred);
        assert!(!echo.self_manages_truncation());
        let ns = echo.namespace().unwrap();
        assert_eq!(ns.name, "mcp__mock");
        assert_eq!(ns.description.as_deref(), Some("Mock server instructions"));
        assert_eq!(echo.schema()["type"], "object");

        let read_only = find_tool(&mgr, "mcp__mock__read_only_tool").unwrap();
        assert_eq!(read_only.level(), Some(Level::Caution));
        let no_type = find_tool(&mgr, "mcp__mock__no_type_schema").unwrap();
        assert_eq!(no_type.schema()["type"], "object");

        let mut namespaces: Vec<_> = mgr
            .catalog_tools()
            .into_iter()
            .filter_map(|t| t.namespace())
            .collect();
        namespaces.sort_by(|a, b| a.name.cmp(&b.name));
        namespaces.dedup_by(|a, b| a.name == b.name);
        assert_eq!(namespaces.len(), 1);
        assert_eq!(namespaces[0].name, "mcp__mock");
        assert!(mgr.has_deferred_tools());

        let out = echo
            .exec(
                json!({"text": "hello mcp"}),
                test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(output_text(&out), "hello mcp");

        let structured = find_tool(&mgr, "mcp__mock__structured_only").unwrap();
        let out = structured
            .exec(json!({"text": "only"}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(!out.is_error);
        let parsed: Value = serde_json::from_str(&output_text(&out)).unwrap();
        assert_eq!(parsed, json!({"echoed": "only", "count": 3}));

        let fail = find_tool(&mgr, "mcp__mock__fail_tool").unwrap();
        let out = fail
            .exec(json!({}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(output_text(&out).contains("boom from fail_tool"));

        let rich = find_tool(&mgr, "mcp__mock__rich_content").unwrap();
        let out = rich
            .exec(json!({}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.contents.len(), 7);
        assert!(!output_text(&out).contains("should_not_appear"));

        let summaries = mgr.server_summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].state, crate::wire::mcp::McpServerState::Ready);
        assert_eq!(summaries[0].tool_count, 11);
        assert_eq!(summaries[0].skipped_tool_count, 1);
        assert_eq!(summaries[0].transport, "stdio");

        let report = mgr.test_server("mock").await.unwrap();
        assert!(report.ok, "test report error: {:?}", report.error);
        assert_eq!(report.server_info.as_deref(), Some("mock 1.0"));
        assert_eq!(report.protocol_version.as_deref(), Some("2025-11-25"));
        assert_eq!(report.tool_count, 11);
        assert_eq!(report.skipped_tools, vec!["bad_schema_tool".to_string()]);
        assert!(report
            .tools
            .iter()
            .any(|t| { t.name == "echo" && t.tool_name == "mcp__mock__echo" }));

        // 独立探测不影响池内连接。
        assert_eq!(live_pool_count(&mgr, "mock"), 1);
        let out = echo
            .exec(
                json!({"text": "still alive"}),
                test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(output_text(&out), "still alive");

        mgr.shutdown().await;
        mgr.shutdown().await;
        assert!(mgr.catalog_tools().is_empty());
        let out = echo
            .exec(json!({"text": "after"}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(output_text(&out).contains("shut down"));
    })
    .await
    .expect("stdio e2e test timed out");
}

#[tokio::test]
async fn stdio_env_isolation_and_secret_redaction() {
    if !require_python() {
        return;
    }
    ensure_sentinel_secret_env();
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let token_var = super::super::test_support::unique_env_name("E2E_TOKEN");
    let stderr_var = super::super::test_support::unique_env_name("E2E_STDERR");
    let token_secret = "tok-live-1234567890abcdef";
    let stderr_secret = "stderr-secret-abcdef987654";
    std::env::set_var(&token_var, token_secret);
    std::env::set_var(&stderr_var, stderr_secret);

    let cfg_path = dir.path().join("mcp.toml");
    write_mcp_servers(
        &cfg_path,
        json!({
            "mock": mock_stdio_entry(&script, json!({
                "env": {
                    "MOCK_ALLOWED": "allowed-explicit-42",
                    "MOCK_TOKEN": format!("${{{token_var}}}"),
                    "MOCK_STDERR_SECRET": format!("${{{stderr_var}}}")
                }
            }))
        }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let probe = mgr.test_server("mock").await.unwrap();
    assert!(probe.ok, "{:?}", probe.error);
    let stderr_tail = probe.stderr_tail.as_deref().unwrap_or("");
    assert!(stderr_tail.contains("***"), "stderr tail: {stderr_tail}");
    assert!(!stderr_tail.contains(stderr_secret));

    mgr.ensure_server_ready("mock", None).await.unwrap();
    let env_probe = find_tool(&mgr, "mcp__mock__env_probe").unwrap();
    let out = env_probe
        .exec(json!({}), test_exec_ctx(dir.path(), None))
        .await
        .unwrap();
    assert!(!out.is_error);
    let info: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(info["allowed"], "allowed-explicit-42");
    assert_eq!(info["token"], token_secret);
    assert!(info["secret"].is_null(), "parent secret leaked: {info}");
    assert!(info["yomi_var"].is_null(), "YOMI_* leaked: {info}");

    let secret_err = find_tool(&mgr, "mcp__mock__secret_error").unwrap();
    let out = secret_err
        .exec(json!({}), test_exec_ctx(dir.path(), None))
        .await
        .unwrap();
    assert!(out.is_error);
    let text = output_text(&out);
    assert!(!text.contains(token_secret), "secret not redacted: {text}");
    assert!(text.contains("***"));

    mgr.shutdown().await;
}

#[tokio::test]
async fn stdio_cancellation_is_prompt_and_server_survives() {
    if !require_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    write_mcp_servers(
        &dir.path().join("mcp.toml"),
        json!({
            "mock": mock_stdio_entry(&script, json!({"call_timeout_secs": 15}))
        }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    mgr.start();
    assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
    let slow = find_tool(&mgr, "mcp__mock__slow_tool").unwrap();

    let token = CancellationToken::new();
    let cancel_task = {
        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            t.cancel();
        })
    };
    let start = Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(3),
        slow.exec(json!({}), test_exec_ctx(dir.path(), Some(token))),
    )
    .await
    .expect("cancelled slow_tool did not return within 3s")
    .unwrap();
    cancel_task.await.unwrap();
    assert!(out.is_error);
    assert!(
        output_text(&out).contains("cancelled"),
        "{}",
        output_text(&out)
    );
    assert!(start.elapsed() < Duration::from_secs(2));

    let echo = find_tool(&mgr, "mcp__mock__echo").unwrap();
    let out = echo
        .exec(
            json!({"text": "after cancel"}),
            test_exec_ctx(dir.path(), None),
        )
        .await
        .unwrap();
    assert!(!out.is_error);
    assert_eq!(output_text(&out), "after cancel");

    mgr.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_sigkill_reconnects_before_next_call_without_process_leak() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(40), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("server-pids.json");
        let call_log = dir.path().join("calls.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_CALL_LOG": call_log.to_string_lossy()
                    }
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);

        let (pid1, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        guard.track(pid1);
        assert!(pid_is_running(pid1));
        assert_eq!(live_pool_count(&mgr, "mock"), 1);

        let echo = find_tool(&mgr, "mcp__mock__echo").unwrap();
        super::super::test_support::force_kill_pid(pid1);

        // 等 owner 感知子进程退出（避免与管道 EOF 竞态），随后下一次调用应重连成功。
        let saw_dead = poll_until(Duration::from_secs(5), || async {
            live_pool_count(&mgr, "mock") == 0
        })
        .await;
        assert!(saw_dead, "manager did not observe killed child exit");

        let out = echo
            .exec(
                json!({"text": "after-crash"}),
                test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "after-crash");

        let (pid2, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        guard.track(pid2);
        assert_ne!(pid1, pid2);
        assert!(pid_is_running(pid2));
        assert!(!pid_is_running(pid1));
        assert_eq!(live_pool_count(&mgr, "mock"), 1);

        // 并发调用命中同一池键时不重复起进程。
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let mgr = Arc::clone(&mgr);
                let dir = dir.path().to_path_buf();
                tokio::spawn(async move { mgr.ensure_server_ready("mock", Some(&dir)).await })
            })
            .collect();
        for h in handles {
            h.await.unwrap().unwrap();
        }
        assert_eq!(live_pool_count(&mgr, "mock"), 1);

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[pid1, pid2], Duration::from_secs(10)).await);
    })
    .await
    .expect("sigkill reconnect test timed out");
}

#[tokio::test]
async fn mid_call_crash_is_never_retried_and_later_call_recovers() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(40), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("pids.json");
        let call_log = dir.path().join("calls.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_CALL_LOG": call_log.to_string_lossy(),
                        "MOCK_TOKEN": "crash-secret-123456"
                    }
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        let (pid1, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        guard.track(pid1);

        let crash = find_tool(&mgr, "mcp__mock__crash_tool").unwrap();
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            crash.exec(json!({}), test_exec_ctx(dir.path(), None)),
        )
        .await
        .expect("crash_tool error should be prompt")
        .unwrap();
        assert!(out.is_error);
        assert!(!output_text(&out).contains("crash-secret-123456"));

        let log = read_call_log_names(&call_log);
        assert_eq!(
            log.iter().filter(|n| n.as_str() == "crash_tool").count(),
            1,
            "tools/call must never be retried after send: {log:?}"
        );

        let echo = find_tool(&mgr, "mcp__mock__echo").unwrap();
        let out = echo
            .exec(
                json!({"text": "recovered"}),
                test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "recovered");

        let log = read_call_log_names(&call_log);
        assert_eq!(log.iter().filter(|n| n.as_str() == "crash_tool").count(), 1);
        let (pid2, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        guard.track(pid2);
        assert_ne!(pid1, pid2);

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[pid1, pid2], Duration::from_secs(10)).await);
    })
    .await
    .expect("mid-call crash test timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_terminates_entire_process_tree() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("tree-pids.json");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_SPAWN_GRANDCHILD": "1"
                    }
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        let (main_pid, gc_pid) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc_pid = gc_pid.expect("mock grandchild pid recorded");
        let mut guard = PidGuard::default();
        guard.track(main_pid);
        guard.track(gc_pid);
        assert!(pid_is_running(main_pid));
        assert!(pid_is_running(gc_pid));

        mgr.shutdown().await;
        assert!(
            wait_pids_gone(&[main_pid, gc_pid], Duration::from_secs(10)).await,
            "main pid {main_pid} or grandchild {gc_pid} survived shutdown"
        );
    })
    .await
    .expect("process tree shutdown test timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn idle_reaper_terminates_tree_and_lazy_reconnect_recovers() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(35), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("idle-pids.json");
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "idle_timeout_secs": 1,
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_SPAWN_GRANDCHILD": "1"
                    }
                }))
            }),
        );

        let mgr = McpManager::with_config(fast_manager_config(cfg_path), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        let (pid1, gc1) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc1 = gc1.unwrap();
        let mut guard = PidGuard::default();
        guard.track(pid1);
        guard.track(gc1);

        assert!(
            wait_pids_gone(&[pid1, gc1], Duration::from_secs(10)).await,
            "idle reaper failed to clean main and grandchild"
        );

        // 目录保留供搜索；调用时懒重连。
        assert!(find_tool(&mgr, "mcp__mock__echo").is_some());
        let echo = find_tool(&mgr, "mcp__mock__echo").unwrap();
        let out = echo
            .exec(json!({"text": "lazy"}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "lazy");

        let (pid2, gc2) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc2 = gc2.unwrap();
        guard.track(pid2);
        guard.track(gc2);
        assert_ne!(pid2, pid1);
        assert!(pid_is_running(pid2));
        assert!(pid_is_running(gc2));

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[pid1, gc1, pid2, gc2], Duration::from_secs(10)).await);
    })
    .await
    .expect("idle reaper test timed out");
}

#[tokio::test]
async fn reload_diff_preserves_unchanged_pids_and_keeps_old_on_bad_toml() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_mins(1), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cfg_path = dir.path().join("mcp.toml");
        let alpha_entry = mock_stdio_entry(
            &script,
            json!({
                "env": { "MOCK_PID_FILE": dir.path().join("alpha.pid").to_string_lossy() }
            }),
        );
        let beta_entry = mock_stdio_entry(
            &script,
            json!({
                "env": { "MOCK_PID_FILE": dir.path().join("beta.pid").to_string_lossy() }
            }),
        );
        write_mcp_servers(
            &cfg_path,
            json!({ "alpha": alpha_entry, "beta": beta_entry }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        assert!(find_tool(&mgr, "mcp__alpha__echo").is_some());
        assert!(find_tool(&mgr, "mcp__beta__echo").is_some());

        let alpha_pid_file = dir.path().join("alpha.pid");
        let beta_pid_file = dir.path().join("beta.pid");
        let (alpha_pid, _) = read_pid_file(&alpha_pid_file, Duration::from_secs(5)).await;
        let (beta_pid, _) = read_pid_file(&beta_pid_file, Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        guard.track(alpha_pid);
        guard.track(beta_pid);

        // 坏 TOML：Ok(list) + config_error，旧连接与目录不动。
        std::fs::write(&cfg_path, "enabled = [\n").unwrap();
        let list = mgr
            .reload()
            .await
            .expect("bad toml reload returns Ok list with config_error");
        let err = list.config_error.expect("config_error populated");
        assert!(err.contains("line"), "{err}");
        assert!(pid_is_running(alpha_pid));
        assert!(pid_is_running(beta_pid));
        assert!(find_tool(&mgr, "mcp__alpha__echo").is_some());
        assert!(find_tool(&mgr, "mcp__beta__echo").is_some());
        assert!(mgr.list_result().config_error.is_some());

        // alpha 不变；beta 禁用；新增 gamma（direct）。
        let mut beta_disabled = beta_entry.clone();
        beta_disabled["disabled"] = json!(true);
        let gamma_entry = mock_stdio_entry(
            &script,
            json!({
                "exposure": "direct",
                "env": { "MOCK_PID_FILE": dir.path().join("gamma.pid").to_string_lossy() }
            }),
        );
        write_mcp_servers(
            &cfg_path,
            json!({ "alpha": alpha_entry, "beta": beta_disabled, "gamma": gamma_entry }),
        );
        mgr.reload().await.unwrap();

        let (alpha_after, _) = read_pid_file(&alpha_pid_file, Duration::from_secs(5)).await;
        assert_eq!(
            alpha_after, alpha_pid,
            "unchanged server PID must be preserved"
        );
        assert!(pid_is_running(alpha_pid));
        assert!(find_tool(&mgr, "mcp__alpha__echo").is_some());
        assert!(find_tool(&mgr, "mcp__beta__echo").is_none());
        assert!(find_tool(&mgr, "mcp__gamma__echo").is_some());
        assert!(wait_pids_gone(&[beta_pid], Duration::from_secs(10)).await);
        assert!(mgr.has_deferred_tools()); // gamma direct + alpha deferred
        assert!(mgr.list_result().config_error.is_none());

        let (gamma_pid, _) =
            read_pid_file(&dir.path().join("gamma.pid"), Duration::from_secs(5)).await;
        guard.track(gamma_pid);

        // 改 alpha 配置 -> 旧 PID 替换，exposure 更新为 direct。
        let mut alpha_direct = alpha_entry.clone();
        alpha_direct["exposure"] = json!("direct");
        write_mcp_servers(
            &cfg_path,
            json!({ "alpha": alpha_direct, "beta": beta_disabled, "gamma": gamma_entry }),
        );
        mgr.reload().await.unwrap();
        assert!(wait_pids_gone(&[alpha_pid], Duration::from_secs(10)).await);
        let (alpha_new, _) = read_pid_file(&alpha_pid_file, Duration::from_secs(5)).await;
        guard.track(alpha_new);
        assert_ne!(alpha_new, alpha_pid);
        assert!(pid_is_running(alpha_new));
        assert!(!mgr.has_deferred_tools());
        assert_eq!(
            find_tool(&mgr, "mcp__alpha__echo").unwrap().exposure(),
            ToolExposure::Direct
        );

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[alpha_new, gamma_pid], Duration::from_secs(10)).await);
    })
    .await
    .expect("reload diff test timed out");
}

#[tokio::test]
async fn list_changed_debounce_refreshes_catalog_and_blocks_withdrawn_tool() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(35), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let call_log = dir.path().join("calls.jsonl");
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "env": { "MOCK_CALL_LOG": call_log.to_string_lossy() }
                }))
            }),
        );

        let mut mgr_cfg = fast_manager_config(cfg_path);
        mgr_cfg.list_changed_debounce = Duration::from_millis(50);
        let mgr = McpManager::with_config(mgr_cfg, dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);

        let old_echo = find_tool(&mgr, "mcp__mock__echo").unwrap();
        let notify = find_tool(&mgr, "mcp__mock__notify_change").unwrap();
        let out = notify
            .exec(json!({}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(!out.is_error);

        let refreshed = poll_until(Duration::from_secs(5), || async {
            let tools = mgr.catalog_tools();
            let has_new = tools
                .iter()
                .any(|t| t.name() == "mcp__mock__added_after_change");
            let has_old = tools.iter().any(|t| t.name() == "mcp__mock__echo");
            has_new && !has_old
        })
        .await;
        assert!(refreshed, "list_changed debounce did not refresh catalog");

        let out = old_echo
            .exec(json!({"text": "stale"}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(output_text(&out).contains("no longer available"));

        let calls = read_call_log_names(&call_log);
        assert!(calls.contains(&"notify_change".to_string()));
        assert!(
            !calls.contains(&"echo".to_string()),
            "blind call sent: {calls:?}"
        );

        let added = find_tool(&mgr, "mcp__mock__added_after_change").unwrap();
        let out = added
            .exec(json!({}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(output_text(&out), "added_after_change");

        mgr.shutdown().await;
    })
    .await
    .expect("list_changed test timed out");
}

#[tokio::test]
async fn pagination_and_no_tools_capability() {
    if !require_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    write_mcp_servers(
        &dir.path().join("mcp.toml"),
        json!({
            "paged": mock_stdio_entry(&script, json!({
                "env": { "MOCK_PAGINATE": "1" }
            })),
            "notools": mock_stdio_entry(&script, json!({
                "env": { "MOCK_NO_TOOLS_CAP": "1" }
            }))
        }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    mgr.start();
    assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);

    assert!(find_tool(&mgr, "mcp__paged__echo").is_some());
    let paged_summary = mgr
        .server_summaries()
        .into_iter()
        .find(|s| s.name == "paged")
        .unwrap();
    assert_eq!(paged_summary.tool_count, 11);
    assert_eq!(paged_summary.skipped_tool_count, 1);

    let notools_summary = mgr
        .server_summaries()
        .into_iter()
        .find(|s| s.name == "notools")
        .unwrap();
    assert_eq!(
        notools_summary.state,
        crate::wire::mcp::McpServerState::Ready
    );
    assert_eq!(notools_summary.tool_count, 0);
    assert_eq!(notools_summary.skipped_tool_count, 0);

    let report = mgr.test_server("notools").await.unwrap();
    assert!(report.ok);
    assert_eq!(report.tool_count, 0);
    assert!(mgr.test_server("unknown").await.is_err());

    mgr.shutdown().await;
}

#[tokio::test]
async fn stdio_pool_is_keyed_by_resolved_working_dir() {
    if !require_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let cwd_a = dir.path().join("a");
    let cwd_b = dir.path().join("b");
    std::fs::create_dir_all(&cwd_a).unwrap();
    std::fs::create_dir_all(&cwd_b).unwrap();
    write_mcp_servers(
        &dir.path().join("mcp.toml"),
        json!({ "mock": mock_stdio_entry(&script, json!({})) }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    mgr.ensure_server_ready("mock", Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(live_pool_count(&mgr, "mock"), 1);
    let probe = find_tool(&mgr, "mcp__mock__env_probe").unwrap();

    let out_a = probe
        .exec(json!({}), test_exec_ctx(&cwd_a, None))
        .await
        .unwrap();
    assert_eq!(live_pool_count(&mgr, "mock"), 2);
    let out_b = probe
        .exec(json!({}), test_exec_ctx(&cwd_b, None))
        .await
        .unwrap();
    assert_eq!(live_pool_count(&mgr, "mock"), 3);
    let va: Value = serde_json::from_str(&output_text(&out_a)).unwrap();
    let vb: Value = serde_json::from_str(&output_text(&out_b)).unwrap();
    assert_eq!(
        va["cwd"].as_str().unwrap(),
        std::fs::canonicalize(&cwd_a).unwrap().to_str().unwrap()
    );
    assert_eq!(
        vb["cwd"].as_str().unwrap(),
        std::fs::canonicalize(&cwd_b).unwrap().to_str().unwrap()
    );

    // 相同 cwd 再次调用复用池内连接，不新增进程。
    let _ = probe
        .exec(json!({}), test_exec_ctx(&cwd_a, None))
        .await
        .unwrap();
    assert_eq!(live_pool_count(&mgr, "mock"), 3);

    mgr.shutdown().await;
}

#[tokio::test]
async fn reconnect_server_replaces_process_and_reports_missing() {
    if !require_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let pid_file = dir.path().join("reconnect.pid");
    write_mcp_servers(
        &dir.path().join("mcp.toml"),
        json!({
            "mock": mock_stdio_entry(&script, json!({
                "env": { "MOCK_PID_FILE": pid_file.to_string_lossy() }
            })),
            "off": mock_stdio_entry(&script, json!({ "disabled": true }))
        }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    mgr.start();
    assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
    let (pid1, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
    let mut guard = PidGuard::default();
    guard.track(pid1);

    mgr.reconnect_server("mock").await.unwrap();
    assert!(wait_pids_gone(&[pid1], Duration::from_secs(10)).await);
    let (pid2, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
    guard.track(pid2);
    assert_ne!(pid1, pid2);
    assert!(pid_is_running(pid2));
    assert!(mgr.reconnect_server("off").await.is_err());
    assert!(mgr.reconnect_server("missing").await.is_err());

    mgr.shutdown().await;
    assert!(wait_pids_gone(&[pid2], Duration::from_secs(10)).await);
}

#[tokio::test]
async fn reconnect_and_reload_preconnect_failure_keep_catalog_for_lazy_connect() {
    use crate::wire::mcp::McpServerState;

    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_mins(1), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cfg_path = dir.path().join("mcp.toml");
        let pid_file = dir.path().join("lazy-recover.pid");
        let pid_env = json!({ "MOCK_PID_FILE": pid_file.to_string_lossy() });
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "exposure": "deferred",
                    "env": pid_env,
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        let (pid1, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        guard.track(pid1);
        assert!(pid_is_running(pid1));

        let held_echo = find_tool(&mgr, "mcp__mock__echo").expect("echo in initial catalog");
        assert_eq!(held_echo.exposure(), ToolExposure::Deferred);
        let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
        let unlocked: BTreeSet<String> = ["mcp__mock__echo".to_string()].into_iter().collect();
        assert!(policy.is_declared(held_echo.as_ref(), &unlocked));

        // 删除脚本文件但保持 mcp.toml 不变：reconnect 必失败，目录与 live exposure 保留。
        std::fs::remove_file(&script).unwrap();
        mgr.reconnect_server("mock")
            .await
            .expect_err("reconnect without script must fail");
        assert!(wait_pids_gone(&[pid1], Duration::from_secs(10)).await);
        assert!(mgr.has_catalog_tool("mock", "mcp__mock__echo"));
        assert_eq!(held_echo.exposure(), ToolExposure::Deferred);
        assert!(policy.is_declared(held_echo.as_ref(), &unlocked));
        let sum1 = mgr
            .server_summaries()
            .into_iter()
            .find(|s| s.name == "mock")
            .expect("mock summary");
        assert!(sum1.tool_count > 0);
        assert!(
            matches!(sum1.state, McpServerState::Error),
            "state={:?}",
            sum1.state
        );
        assert!(sum1.error.is_some());

        // 仍处于断连与无脚本状态：修改非传输字段触发 to_restart 预连失败，同样保留旧目录。
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "exposure": "deferred",
                    "description": "changed while server script missing",
                    "env": { "MOCK_PID_FILE": pid_file.to_string_lossy() },
                }))
            }),
        );
        let reload_list = mgr
            .reload()
            .await
            .expect("reload RPC returns Ok on isolated connect failure");
        assert!(reload_list.config_error.is_none());
        assert!(mgr.has_catalog_tool("mock", "mcp__mock__echo"));
        assert_eq!(held_echo.exposure(), ToolExposure::Deferred);
        assert!(policy.is_declared(held_echo.as_ref(), &unlocked));

        // 恢复脚本后直接调工具触发懒连（不手动 reconnect）：成功建连并执行。
        let restored = write_mock_script(dir.path());
        assert_eq!(restored, script);
        let out = mgr
            .call_tool(
                "mock",
                "echo",
                json!({ "text": "lazy-after-failed-reconnect" }),
                dir.path(),
                None,
            )
            .await
            .expect("lazy connect after restoring script succeeds");
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "lazy-after-failed-reconnect");

        let (pid2, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        guard.track(pid2);
        assert_ne!(pid1, pid2);
        assert!(pid_is_running(pid2));

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[pid2], Duration::from_secs(10)).await);
    })
    .await
    .expect("failed reconnect lazy recovery test timed out");
}

#[tokio::test]
async fn call_timeout_reports_seconds_and_does_not_retry() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(25), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let call_log = dir.path().join("timeout-calls.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "call_timeout_secs": 1,
                    "env": { "MOCK_CALL_LOG": call_log.to_string_lossy() }
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        let slow = find_tool(&mgr, "mcp__mock__slow_tool").unwrap();
        let start = Instant::now();
        let out = slow
            .exec(json!({}), test_exec_ctx(dir.path(), None))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(
            output_text(&out).contains("timed out after 1s"),
            "unexpected timeout text: {}",
            output_text(&out)
        );
        assert!(start.elapsed() < Duration::from_secs(4));

        let calls = read_call_log_names(&call_log);
        assert_eq!(
            calls.iter().filter(|n| n.as_str() == "slow_tool").count(),
            1,
            "timed-out tools/call must not be retried: {calls:?}"
        );

        let echo = find_tool(&mgr, "mcp__mock__echo").unwrap();
        let out = echo
            .exec(
                json!({"text": "ok-after-timeout"}),
                test_exec_ctx(dir.path(), None),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        mgr.shutdown().await;
    })
    .await
    .expect("call timeout test timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn startup_timeout_cleans_whole_tree_in_test_and_pool_paths() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(35), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("hang-pids.json");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "startup_timeout_secs": 1,
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_HANG_INIT": "1",
                        "MOCK_SPAWN_GRANDCHILD": "1"
                    }
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        let mut guard = PidGuard::default();

        let report = mgr.test_server("mock").await.unwrap();
        assert!(!report.ok);
        let err = report.error.as_deref().unwrap_or("");
        assert!(err.contains("timed out after 1s"), "error: {err}");
        let (pid1, gc1) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc1 = gc1.unwrap();
        guard.track(pid1);
        guard.track(gc1);
        assert!(wait_pids_gone(&[pid1, gc1], Duration::from_secs(10)).await);

        // 池内建连超时同样整组收尾。
        let res = mgr.ensure_server_ready("mock", None).await;
        assert!(res.is_err());
        let (pid2, gc2) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc2 = gc2.unwrap();
        guard.track(pid2);
        guard.track(gc2);
        assert_ne!(pid1, pid2);
        assert!(wait_pids_gone(&[pid2, gc2], Duration::from_secs(10)).await);
        assert_eq!(
            mgr.server_summaries()[0].state,
            crate::wire::mcp::McpServerState::Error
        );

        mgr.shutdown().await;
    })
    .await
    .expect("startup timeout tree test timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn term_ignoring_process_tree_escalates_to_sigkill() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("ignore-term-pids.json");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_IGNORE_TERM": "1",
                        "MOCK_SPAWN_GRANDCHILD": "1"
                    }
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        let (main_pid, gc_pid) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc_pid = gc_pid.unwrap();
        let mut guard = PidGuard::default();
        guard.track(main_pid);
        guard.track(gc_pid);

        let start = Instant::now();
        mgr.shutdown().await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(2500) && elapsed < Duration::from_secs(10),
            "expected SIGTERM grace then SIGKILL escalation, got {elapsed:?}"
        );
        assert!(wait_pids_gone(&[main_pid, gc_pid], Duration::from_secs(5)).await);
    })
    .await
    .expect("SIGKILL escalation test timed out");
}

#[tokio::test]
async fn static_namespaces_are_config_only_and_stable_across_connect() {
    use super::super::test_support::write_mcp_root;
    use crate::tools::ToolCatalog;

    let dir = tempfile::tempdir().unwrap();
    let python_ok = require_python();
    let script = if python_ok {
        Some(write_mock_script(dir.path()))
    } else {
        None
    };
    let entry = |extra: Value| match &script {
        Some(s) => mock_stdio_entry(s, extra),
        None => {
            let mut base = json!({"command": "/nonexistent/yomi-mcp-static-ns", "args": []});
            if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
                for (k, v) in e {
                    b.insert(k.clone(), v.clone());
                }
            }
            base
        }
    };
    let servers = json!({
        "zeta_defer": entry(json!({"exposure": "deferred"})),
        "alpha_defer": entry(json!({
            "exposure": "deferred",
            "description": "Alpha static summary\nsecond line ignored"
        })),
        "direct_srv": entry(json!({"exposure": "direct"})),
        "hidden_srv": entry(json!({"exposure": "hidden"})),
        "disabled_srv": entry(json!({"exposure": "deferred", "disabled": true})),
        "bad_srv": entry(json!({"exposure": "deferred", "level": "not_a_level"}))
    });
    write_mcp_servers(&dir.path().join("mcp.toml"), servers);

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    let summarize = |list: Vec<crate::tools::ToolNamespace>| {
        list.into_iter()
            .map(|ns| (ns.name, ns.description))
            .collect::<Vec<_>>()
    };
    let before = mgr.static_namespaces();
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].name, "mcp__alpha_defer");
    assert_eq!(
        before[0].description.as_deref(),
        Some("Alpha static summary")
    );
    assert_eq!(before[1].name, "mcp__zeta_defer");
    assert_eq!(
        before[1].description.as_deref(),
        Some("MCP tools from server zeta_defer")
    );
    assert!(mgr.has_deferred_tools());
    assert_eq!(
        summarize(<McpManager as ToolCatalog>::static_namespaces(&mgr)),
        summarize(before.clone())
    );

    if python_ok {
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        assert!(find_tool(&mgr, "mcp__alpha_defer__echo").is_some());
        let mut dynamic_ns: Vec<_> = mgr
            .catalog_tools()
            .into_iter()
            .filter_map(|t| t.namespace())
            .filter(|ns| ns.name == "mcp__alpha_defer")
            .map(|ns| ns.description)
            .collect();
        dynamic_ns.sort();
        dynamic_ns.dedup();
        assert_eq!(dynamic_ns.len(), 1);
        assert_eq!(
            dynamic_ns[0].as_deref(),
            Some("Mock server instructions"),
            "live namespace uses initialize instructions after connect"
        );
        assert_eq!(
            summarize(mgr.static_namespaces()),
            summarize(before.clone()),
            "static namespaces must not change after connect"
        );
        mgr.shutdown().await;
        assert_eq!(summarize(mgr.static_namespaces()), summarize(before));
    }

    let off_dir = tempfile::tempdir().unwrap();
    write_mcp_root(
        &off_dir.path().join("mcp.toml"),
        &json!({
            "enabled": false,
            "mcpServers": {
                "alpha_defer": entry(json!({"exposure": "deferred"}))
            }
        }),
    );
    let off_mgr = McpManager::new(off_dir.path().to_path_buf(), off_dir.path().to_path_buf());
    assert!(off_mgr.static_namespaces().is_empty());
    assert!(!off_mgr.has_deferred_tools());
}

fn read_pid_log(path: &std::path::Path) -> Vec<u32> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect()
}

fn connecting_count(mgr: &McpManager, server: &str) -> usize {
    mgr.runtimes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(server)
        .map_or(0, |rt| {
            rt.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .connecting_count
        })
}

#[tokio::test]
async fn live_policy_config_error_and_removal_apply_on_reload() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_mins(1), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cfg_path = dir.path().join("mcp.toml");
        let bad_log = dir.path().join("bad-pids.log");
        let alpha_v1 = mock_stdio_entry(
            &script,
            json!({
                "level": "caution",
                "exposure": "deferred",
                "env": { "MOCK_PID_FILE": dir.path().join("alpha.pid").to_string_lossy() }
            }),
        );
        let bad_v1 = mock_stdio_entry(
            &script,
            json!({
                "env": {
                    "MOCK_PID_FILE": dir.path().join("bad.pid").to_string_lossy(),
                    "MOCK_PID_LOG": bad_log.to_string_lossy()
                }
            }),
        );
        let beta_v1 = mock_stdio_entry(
            &script,
            json!({
                "env": { "MOCK_PID_FILE": dir.path().join("beta.pid").to_string_lossy() }
            }),
        );
        let gone_v1 = mock_stdio_entry(
            &script,
            json!({
                "env": { "MOCK_PID_FILE": dir.path().join("gone.pid").to_string_lossy() }
            }),
        );
        let removed_disabled = mock_stdio_entry(&script, json!({ "disabled": true }));
        write_mcp_servers(
            &cfg_path,
            json!({
                "alpha": alpha_v1,
                "bad_srv": bad_v1,
                "beta": beta_v1,
                "gone": gone_v1,
                "removed_disabled": removed_disabled,
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);

        let held_echo = find_tool(&mgr, "mcp__alpha__echo").expect("alpha echo held");
        assert_eq!(held_echo.level(), Some(Level::Caution));
        assert_eq!(held_echo.exposure(), ToolExposure::Deferred);

        let (alpha_pid, _) =
            read_pid_file(&dir.path().join("alpha.pid"), Duration::from_secs(5)).await;
        let (bad_pid, _) = read_pid_file(&dir.path().join("bad.pid"), Duration::from_secs(5)).await;
        let (beta_pid, _) =
            read_pid_file(&dir.path().join("beta.pid"), Duration::from_secs(5)).await;
        let (gone_pid, _) =
            read_pid_file(&dir.path().join("gone.pid"), Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        for pid in [alpha_pid, bad_pid, beta_pid, gone_pid] {
            guard.track(pid);
        }
        assert_eq!(read_pid_log(&bad_log), vec![bad_pid]);

        // alpha 改策略；bad_srv 变为字段错误（旧 PID 关闭且绝不重启）；beta 不动；gone/removed_disabled 删除。
        let mut alpha_v2 = alpha_v1.clone();
        alpha_v2["level"] = json!("dangerous");
        alpha_v2["exposure"] = json!("direct");
        let mut bad_v2 = bad_v1.clone();
        bad_v2["level"] = json!("not_a_valid_level");
        write_mcp_servers(
            &cfg_path,
            json!({ "alpha": alpha_v2, "bad_srv": bad_v2, "beta": beta_v1 }),
        );
        mgr.reload().await.unwrap();

        assert_eq!(held_echo.level(), Some(Level::Dangerous));
        assert_eq!(held_echo.exposure(), ToolExposure::Direct);
        assert!(wait_pids_gone(&[bad_pid, gone_pid], Duration::from_secs(10)).await);
        assert_eq!(
            read_pid_log(&bad_log),
            vec![bad_pid],
            "config_error server must never be spawned"
        );
        let bad_summary = mgr
            .server_summaries()
            .into_iter()
            .find(|s| s.name == "bad_srv")
            .unwrap();
        assert_eq!(bad_summary.state, crate::wire::mcp::McpServerState::Error);
        assert!(bad_summary.error.is_some());
        assert!(mgr
            .call_tool("bad_srv", "echo", json!({"text": "x"}), dir.path(), None)
            .await
            .is_err());

        {
            let runtimes = mgr.runtimes.lock().unwrap_or_else(|e| e.into_inner());
            assert!(!runtimes.contains_key("gone"));
            assert!(!runtimes.contains_key("removed_disabled"));
        }
        assert!(mgr
            .call_tool("gone", "echo", json!({"text": "x"}), dir.path(), None)
            .await
            .is_err());
        assert!(pid_is_running(beta_pid));

        // alpha 改为 hidden 与 disabled 后旧 Arc 与 call_tool 同步生效。
        let mut alpha_hidden = alpha_v1.clone();
        alpha_hidden["level"] = json!("safe");
        alpha_hidden["exposure"] = json!("hidden");
        write_mcp_servers(
            &cfg_path,
            json!({ "alpha": alpha_hidden, "bad_srv": bad_v2, "beta": beta_v1 }),
        );
        mgr.reload().await.unwrap();
        assert_eq!(held_echo.exposure(), ToolExposure::Hidden);
        let hidden_err = mgr
            .call_tool("alpha", "echo", json!({"text": "x"}), dir.path(), None)
            .await
            .expect_err("hidden server tool call must fail");
        assert!(hidden_err.contains("hidden"), "{hidden_err}");

        let mut alpha_disabled = alpha_v1.clone();
        alpha_disabled["disabled"] = json!(true);
        write_mcp_servers(
            &cfg_path,
            json!({ "alpha": alpha_disabled, "bad_srv": bad_v2, "beta": beta_v1 }),
        );
        mgr.reload().await.unwrap();
        assert_eq!(held_echo.exposure(), ToolExposure::Hidden);
        assert!(mgr
            .call_tool("alpha", "echo", json!({"text": "x"}), dir.path(), None)
            .await
            .is_err());

        // 删除 alpha 后旧 Arc exposure 回落 Hidden。
        write_mcp_servers(&cfg_path, json!({ "beta": beta_v1 }));
        mgr.reload().await.unwrap();
        assert_eq!(held_echo.exposure(), ToolExposure::Hidden);
        assert!(pid_is_running(beta_pid));

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[beta_pid], Duration::from_secs(10)).await);
    })
    .await
    .expect("live policy reload test timed out");
}

#[tokio::test]
async fn inflight_old_config_connect_converges_after_reload() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cfg_path = dir.path().join("mcp.toml");
        let pid_log = dir.path().join("pids.log");
        let pid_file = dir.path().join("cur.pid");
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "startup_timeout_secs": 20,
                    "env": {
                        "MOCK_INIT_DELAY_MS": "1500",
                        "MOCK_TOKEN": "old-token-111",
                        "MOCK_PID_LOG": pid_log.to_string_lossy(),
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                    }
                }))
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        let call_mgr = Arc::clone(&mgr);
        let call_dir = dir.path().to_path_buf();
        let inflight = tokio::spawn(async move {
            call_mgr
                .call_tool("mock", "env_probe", json!({}), &call_dir, None)
                .await
        });

        assert!(
            poll_until(Duration::from_secs(10), || async {
                !read_pid_log(&pid_log).is_empty()
            })
            .await
        );
        tokio::time::sleep(Duration::from_millis(200)).await;

        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "startup_timeout_secs": 20,
                    "level": "dangerous",
                    "env": {
                        "MOCK_TOKEN": "new-token-222",
                        "MOCK_PID_LOG": pid_log.to_string_lossy(),
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                    }
                }))
            }),
        );
        mgr.reload().await.unwrap();

        let out = inflight
            .await
            .expect("inflight task join")
            .expect("inflight call should converge to new config");
        assert!(!out.is_error, "{}", output_text(&out));
        let info: Value = serde_json::from_str(&output_text(&out)).unwrap();
        assert_eq!(info["token"], "new-token-222");

        assert_eq!(live_pool_count(&mgr, "mock"), 1);
        assert_eq!(
            find_tool(&mgr, "mcp__mock__echo").unwrap().level(),
            Some(Level::Dangerous)
        );
        assert_eq!(connecting_count(&mgr, "mock"), 0);
        assert_eq!(
            mgr.server_summaries()[0].state,
            crate::wire::mcp::McpServerState::Ready
        );

        let all_pids = read_pid_log(&pid_log);
        let mut guard = PidGuard::default();
        for p in &all_pids {
            guard.track(*p);
        }
        assert!(
            all_pids.len() >= 2,
            "expected old and new pids: {all_pids:?}"
        );
        let (new_pid, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        assert!(pid_is_running(new_pid));
        for old_pid in all_pids.iter().filter(|p| **p != new_pid) {
            assert!(
                !pid_is_running(*old_pid)
                    || wait_pids_gone(&[*old_pid], Duration::from_secs(10)).await,
                "stale old-config pid {old_pid} still running"
            );
        }

        mgr.shutdown().await;
    })
    .await
    .expect("inflight reload convergence test timed out");
}

#[tokio::test]
async fn multi_cwd_catalog_union_and_per_connection_withdrawal() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cwd_a = dir.path().join("a");
        let cwd_b = dir.path().join("b");
        std::fs::create_dir_all(&cwd_a).unwrap();
        std::fs::create_dir_all(&cwd_b).unwrap();
        std::fs::write(cwd_a.join("mcp_tool_name.txt"), "cwd_alpha").unwrap();
        std::fs::write(cwd_b.join("mcp_tool_name.txt"), "cwd_beta").unwrap();
        let call_log = dir.path().join("calls.jsonl");
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "env": {
                        "MOCK_CWD_TOOLS": "1",
                        "MOCK_CALL_LOG": call_log.to_string_lossy()
                    }
                }))
            }),
        );

        let mut mcfg = fast_manager_config(cfg_path);
        mcfg.list_changed_debounce = Duration::from_millis(50);
        let mgr = McpManager::with_config(mcfg, dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);

        let out_a = mgr
            .call_tool("mock", "cwd_alpha", json!({}), &cwd_a, None)
            .await
            .unwrap();
        assert!(!out_a.is_error, "{}", output_text(&out_a));
        assert_eq!(output_text(&out_a), "cwd-ok:cwd_alpha");

        let out_b = mgr
            .call_tool("mock", "cwd_beta", json!({}), &cwd_b, None)
            .await
            .unwrap();
        assert!(!out_b.is_error, "{}", output_text(&out_b));
        assert_eq!(output_text(&out_b), "cwd-ok:cwd_beta");

        assert!(find_tool(&mgr, "mcp__mock__cwd_alpha").is_some());
        assert!(find_tool(&mgr, "mcp__mock__cwd_beta").is_some());

        let canon_a = std::fs::canonicalize(&cwd_a).unwrap();
        let conn_a_id = {
            let pool = mgr.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.iter()
                .find_map(|(k, c)| match k {
                    super::PoolKey::Stdio { server, cwd }
                        if server == "mock" && cwd == &canon_a =>
                    {
                        Some(c.id)
                    }
                    _ => None,
                })
                .expect("conn for cwd_a in pool")
        };

        // cwd_a 文件改名后只刷新 conn_a：旧工具仅在该连接撤回，cwd_b 工具与调用不受影响。
        std::fs::write(cwd_a.join("mcp_tool_name.txt"), "cwd_alpha2").unwrap();
        mgr.refresh_one_connection_tools("mock", conn_a_id).await;

        assert!(find_tool(&mgr, "mcp__mock__cwd_alpha2").is_some());
        assert!(find_tool(&mgr, "mcp__mock__cwd_alpha").is_none());
        assert!(find_tool(&mgr, "mcp__mock__cwd_beta").is_some());

        std::fs::write(&call_log, "").unwrap();
        let withdrawn = mgr
            .call_tool("mock", "cwd_alpha", json!({}), &cwd_a, None)
            .await;
        assert!(
            withdrawn
                .as_ref()
                .is_err_and(|e| e.contains("no longer available")),
            "expected withdrawal error, got {withdrawn:?}"
        );
        let calls = read_call_log_names(&call_log);
        assert!(!calls.contains(&"cwd_alpha".to_string()), "{calls:?}");

        let out_b2 = mgr
            .call_tool("mock", "cwd_beta", json!({}), &cwd_b, None)
            .await
            .unwrap();
        assert!(!out_b2.is_error, "{}", output_text(&out_b2));

        // CatalogChangeBus 按 (server, conn_id) 路由 list_changed，同样只刷新目标连接。
        std::fs::write(cwd_a.join("mcp_tool_name.txt"), "cwd_alpha3").unwrap();
        mgr.changes.notify("mock", conn_a_id);
        assert!(
            poll_until(Duration::from_secs(5), || async {
                find_tool(&mgr, "mcp__mock__cwd_alpha3").is_some()
                    && find_tool(&mgr, "mcp__mock__cwd_alpha2").is_none()
            })
            .await,
            "conn_id routed list_changed refresh did not update catalog"
        );
        assert!(find_tool(&mgr, "mcp__mock__cwd_beta").is_some());

        mgr.shutdown().await;
    })
    .await
    .expect("multi-cwd union test timed out");
}

#[tokio::test]
async fn pre_cancelled_token_never_sends_or_spawns() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("never.pid");
        let call_log = dir.path().join("calls.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "call_timeout_secs": 10,
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_CALL_LOG": call_log.to_string_lossy()
                    }
                }))
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());

        let ct = CancellationToken::new();
        ct.cancel();
        let out = mgr
            .call_tool("mock", "echo", json!({"text": "x"}), dir.path(), Some(ct))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(output_text(&out).contains("cancelled"));
        assert!(!pid_file.exists(), "pre-cancelled call spawned a process");

        // 已建连后预取消同样不发 tools/call。
        mgr.ensure_server_ready("mock", None).await.unwrap();
        let (pid, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        guard.track(pid);

        let ct2 = CancellationToken::new();
        ct2.cancel();
        let out2 = mgr
            .call_tool("mock", "slow_tool", json!({}), dir.path(), Some(ct2))
            .await
            .unwrap();
        assert!(out2.is_error);
        assert!(output_text(&out2).contains("cancelled"));
        let calls = read_call_log_names(&call_log);
        assert!(!calls.contains(&"slow_tool".to_string()), "{calls:?}");

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[pid], Duration::from_secs(10)).await);
    })
    .await
    .expect("pre-cancelled test timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn abort_during_handshake_resets_connecting_and_kills_tree() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("handshake.pid");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "startup_timeout_secs": 15,
                    "env": {
                        "MOCK_INIT_DELAY_MS": "4000",
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_SPAWN_GRANDCHILD": "1"
                    }
                }))
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        let m2 = Arc::clone(&mgr);
        let handle = tokio::spawn(async move { m2.ensure_server_ready("mock", None).await });

        let (main_pid, gc_pid) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc_pid = gc_pid.expect("grandchild pid");
        let mut guard = PidGuard::default();
        guard.track(main_pid);
        guard.track(gc_pid);

        assert!(
            poll_until(Duration::from_secs(5), || async {
                connecting_count(&mgr, "mock") > 0
            })
            .await
        );
        assert_eq!(
            mgr.server_summaries()[0].state,
            crate::wire::mcp::McpServerState::Connecting
        );

        handle.abort();
        let _ = handle.await;

        assert!(
            poll_until(Duration::from_secs(5), || async {
                connecting_count(&mgr, "mock") == 0
            })
            .await
        );
        assert_ne!(
            mgr.server_summaries()[0].state,
            crate::wire::mcp::McpServerState::Connecting
        );
        assert!(
            wait_pids_gone(&[main_pid, gc_pid], Duration::from_secs(10)).await,
            "aborted handshake left process tree alive: {main_pid}, {gc_pid}"
        );

        mgr.shutdown().await;
    })
    .await
    .expect("handshake abort test timed out");
}

#[tokio::test]
async fn task_abort_mid_call_emits_cancel_and_server_survives() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("survive.pid");
        let call_log = dir.path().join("calls.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "call_timeout_secs": 15,
                    "env": {
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_CALL_LOG": call_log.to_string_lossy()
                    }
                }))
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.ensure_server_ready("mock", None).await.unwrap();
        let (pid, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        guard.track(pid);

        let m2 = Arc::clone(&mgr);
        let d = dir.path().to_path_buf();
        let call =
            tokio::spawn(
                async move { m2.call_tool("mock", "slow_tool", json!({}), &d, None).await },
            );
        assert!(
            poll_until(Duration::from_secs(5), || async {
                read_call_log_names(&call_log).contains(&"slow_tool".to_string())
            })
            .await
        );

        call.abort();
        let _ = call.await;
        assert!(
            poll_until(Duration::from_secs(5), || async {
                read_call_log_names(&call_log).contains(&"__cancel__".to_string())
            })
            .await,
            "drop of in-flight call did not emit cancelled notification: {:?}",
            read_call_log_names(&call_log)
        );

        let out = mgr
            .call_tool("mock", "echo", json!({"text": "alive"}), dir.path(), None)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "alive");
        assert!(pid_is_running(pid), "server process should survive cancel");

        mgr.shutdown().await;
        assert!(wait_pids_gone(&[pid], Duration::from_secs(10)).await);
    })
    .await
    .expect("task abort mid-call test timed out");
}

#[tokio::test]
async fn cursor_cycle_fails_fast_and_many_pages_caps_at_64() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cycle_log = dir.path().join("cycle-list.jsonl");
        let many_log = dir.path().join("many-list.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "cycle": mock_stdio_entry(&script, json!({
                    "env": {
                        "MOCK_CURSOR_CYCLE": "1",
                        "MOCK_LIST_LOG": cycle_log.to_string_lossy()
                    }
                })),
                "many": mock_stdio_entry(&script, json!({
                    "env": {
                        "MOCK_MANY_PAGES": "1",
                        "MOCK_LIST_LOG": many_log.to_string_lossy()
                    }
                })),
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());

        let report = mgr.test_server("cycle").await.unwrap();
        assert!(!report.ok);
        let err = report.error.as_deref().unwrap_or("");
        assert!(err.contains("cursor cycle"), "error: {err}");
        let cycle_lines = std::fs::read_to_string(&cycle_log).unwrap().lines().count();
        assert!(
            cycle_lines < 5,
            "cursor cycle did not stop early: {cycle_lines}"
        );

        mgr.ensure_server_ready("many", None).await.unwrap();
        let summary = mgr
            .server_summaries()
            .into_iter()
            .find(|s| s.name == "many")
            .unwrap();
        assert_eq!(summary.state, crate::wire::mcp::McpServerState::Ready);
        assert_eq!(summary.tool_count, 64);
        let many_lines = std::fs::read_to_string(&many_log).unwrap().lines().count();
        assert_eq!(many_lines, 64);
        assert!(find_tool(&mgr, "mcp__many__page_tool_64").is_some());
        assert!(find_tool(&mgr, "mcp__many__page_tool_65").is_none());

        mgr.shutdown().await;
    })
    .await
    .expect("pagination bounds test timed out");
}

#[tokio::test]
async fn slow_three_page_list_within_total_budget_passes_test_server() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let list_log = dir.path().join("three-list.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.toml"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "call_timeout_secs": 3,
                    "env": {
                        "MOCK_PAGINATE3": "1",
                        "MOCK_LIST_PAGE_DELAY_MS": "1800",
                        "MOCK_LIST_LOG": list_log.to_string_lossy()
                    }
                }))
            }),
        );
        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        let start = Instant::now();
        let report = mgr.test_server("mock").await.unwrap();
        assert!(report.ok, "test_server failed: {:?}", report.error);
        assert_eq!(report.tool_count, 11);
        assert!(start.elapsed() >= Duration::from_millis(4500));
        let lines = std::fs::read_to_string(&list_log).unwrap().lines().count();
        assert_eq!(lines, 3);

        mgr.shutdown().await;
    })
    .await
    .expect("slow 3-page list test timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn concurrent_shutdown_waits_for_temp_test_server_process_trees() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_file = dir.path().join("temp.pid");
        let ready_file = dir.path().join("ready.flag");
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "startup_timeout_secs": 15,
                    "call_timeout_secs": 10,
                    "env": {
                        "MOCK_PAGINATE3": "1",
                        "MOCK_LIST_PAGE_DELAY_MS": "4000",
                        "MOCK_PID_FILE": pid_file.to_string_lossy(),
                        "MOCK_READY_FILE": ready_file.to_string_lossy(),
                        "MOCK_SPAWN_GRANDCHILD": "1"
                    }
                }))
            }),
        );
        let mgr = McpManager::with_config(fast_manager_config(cfg_path), dir.path().to_path_buf());

        let m2 = Arc::clone(&mgr);
        let test_task = tokio::spawn(async move { m2.test_server("mock").await });
        assert!(
            poll_until(Duration::from_secs(10), || {
                let f = ready_file.clone();
                async move { f.exists() }
            })
            .await
        );

        let (main_pid, gc_pid) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let gc_pid = gc_pid.expect("grandchild pid");
        let mut guard = PidGuard::default();
        guard.track(main_pid);
        guard.track(gc_pid);
        assert_eq!(live_pool_count(&mgr, "mock"), 0, "test conn is not pooled");
        assert!(pid_is_running(main_pid) && pid_is_running(gc_pid));

        let s1_mgr = Arc::clone(&mgr);
        let s2_mgr = Arc::clone(&mgr);
        let s1 = tokio::spawn(async move { s1_mgr.shutdown().await });
        let s2 = tokio::spawn(async move { s2_mgr.shutdown().await });
        let start = Instant::now();
        s1.await.unwrap();
        s2.await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(20));

        assert!(
            wait_pids_gone(&[main_pid, gc_pid], Duration::from_secs(5)).await,
            "temp test_server process tree survived concurrent shutdown: {main_pid}, {gc_pid}"
        );
        assert!(!pid_is_running(main_pid));
        assert!(!pid_is_running(gc_pid));

        test_task.abort();
        let _ = test_task.await;
    })
    .await
    .expect("concurrent shutdown temp conn test timed out");
}

#[tokio::test]
async fn catalog_change_bus_coalesces_without_256_cap() {
    let bus = super::super::connection::CatalogChangeBus::new();
    for i in 0..600u64 {
        bus.notify(&format!("srv_{i}"), i);
    }
    for _ in 0..10 {
        bus.notify("dup", 7);
    }
    {
        let dirty = bus.dirty.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            dirty.len(),
            601,
            "keys beyond old 256 channel cap must not be dropped"
        );
        assert!(dirty.contains(&("srv_599".to_string(), 599)));
        assert!(dirty.contains(&("dup".to_string(), 7)));
    }
    // 无等待者时 notify_one 存下一个 permit，下一轮事件循环立即消费，不丢唤醒。
    tokio::time::timeout(Duration::from_millis(100), bus.wake.notified())
        .await
        .expect("stored wake permit is consumed immediately");
}

#[tokio::test]
async fn reload_lock_timeout_keeps_old_config_error_and_servers() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("mcp.toml");
    write_mcp_servers(
        &cfg_path,
        json!({ "alpha": { "command": "/nonexistent/yomi-lock-test-bin", "exposure": "deferred" } }),
    );
    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());

    // 坏 TOML 走持锁 reload：返回 Ok(list) 且 config_error 落内存，旧 servers 快照不变。
    std::fs::write(&cfg_path, "enabled = [\n").unwrap();
    let list = mgr.reload().await.expect("bad toml returns Ok list");
    let prior_err = list.config_error.clone().expect("prior config_error set");
    let before_snap = mgr.current_config_snapshot();
    assert_eq!(
        before_snap.config_error.as_deref(),
        Some(prior_err.as_str())
    );

    // 磁盘换成另一份合法配置；另一持有者占住 reload_lock 时 reload 超时返回 Err 且零改动。
    write_mcp_servers(
        &cfg_path,
        json!({ "beta": { "command": "/nonexistent/yomi-lock-test-bin" } }),
    );
    let _hold = mgr.reload_lock.lock().await;
    let err = mgr
        .reload_with_lock_wait(Duration::from_millis(50))
        .await
        .expect_err("lock wait timeout returns Err");
    assert!(err.contains("lock wait timed out"), "{err}");
    drop(_hold);

    let after_snap = mgr.current_config_snapshot();
    assert!(
        after_snap == before_snap,
        "lock timeout must not mutate snapshot or config_error"
    );
    assert_eq!(
        mgr.list_result().config_error.as_deref(),
        Some(prior_err.as_str())
    );
    assert!(mgr.server_summaries().iter().all(|s| s.name == "alpha"));

    let guard = mgr.begin_reload().await.unwrap();
    let disk = guard.read_disk().unwrap();
    assert!(
        !guard.matches_current(&disk),
        "disk has beta while memory has alpha"
    );
    assert!(guard.matches_current(&before_snap));
    drop(guard);

    for blank in ["", "  "] {
        let err = mgr.reconnect_server(blank).await.unwrap_err();
        assert_eq!(err, "MCP server name must not be empty");
    }
    mgr.shutdown().await;
}

#[tokio::test]
async fn list_changed_burst_beyond_256_keeps_refreshing() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cwd_a = dir.path().join("a");
        std::fs::create_dir_all(&cwd_a).unwrap();
        std::fs::write(cwd_a.join("mcp_tool_name.txt"), "cwd_burst_v1").unwrap();
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({ "env": { "MOCK_CWD_TOOLS": "1" } }))
            }),
        );

        let mut mcfg = fast_manager_config(cfg_path);
        mcfg.list_changed_debounce = Duration::from_millis(40);
        let mgr = McpManager::with_config(mcfg, cwd_a.clone());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);
        assert!(find_tool(&mgr, "mcp__mock__cwd_burst_v1").is_some());

        let conn_id = {
            let pool = mgr.pool.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(pool.len(), 1);
            pool.values().next().unwrap().id
        };

        // 超过旧 mpsc 容量 256 的密集通知突发：脏集合按键去重合并，不丢最终刷新。
        std::fs::write(cwd_a.join("mcp_tool_name.txt"), "cwd_burst_v2").unwrap();
        for _ in 0..600 {
            mgr.changes.notify("mock", conn_id);
        }
        assert!(
            poll_until(Duration::from_secs(10), || async {
                find_tool(&mgr, "mcp__mock__cwd_burst_v2").is_some()
                    && find_tool(&mgr, "mcp__mock__cwd_burst_v1").is_none()
            })
            .await,
            "burst did not converge to cwd_burst_v2"
        );

        // 第二轮突发：事件循环未被卡死或丢失唤醒。
        std::fs::write(cwd_a.join("mcp_tool_name.txt"), "cwd_burst_v3").unwrap();
        for _ in 0..600 {
            mgr.changes.notify("mock", conn_id);
        }
        assert!(
            poll_until(Duration::from_secs(10), || async {
                find_tool(&mgr, "mcp__mock__cwd_burst_v3").is_some()
                    && find_tool(&mgr, "mcp__mock__cwd_burst_v2").is_none()
            })
            .await,
            "second burst did not converge to cwd_burst_v3"
        );

        let out = mgr
            .call_tool("mock", "cwd_burst_v3", json!({}), &cwd_a, None)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "cwd-ok:cwd_burst_v3");

        mgr.shutdown().await;
    })
    .await
    .expect("list_changed burst test timed out");
}

#[tokio::test]
async fn withdrawn_single_tool_hidden_to_policy_search_and_declaration() {
    use crate::tools::tool_search::{ToolSearchContext, ToolSearchTool};
    use crate::tools::Tool;

    async fn search_text(
        policy: &ToolExposurePolicy,
        reg: &ToolRegistry,
        unlocked: &BTreeSet<String>,
        cwd: &std::path::Path,
    ) -> String {
        let ts = ToolSearchTool::new(policy.clone());
        let ctx = crate::tools::ToolExecCtx {
            tool_search_context: Some(Arc::new(ToolSearchContext {
                registry: reg.clone(),
                unlocked: unlocked.clone(),
            })),
            ..test_exec_ctx(cwd, None)
        };
        let out = ts
            .exec(json!({"query": "mcp__mock__echo", "limit": 5}), ctx)
            .await
            .unwrap();
        output_text(&out)
    }

    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({ "mock": mock_stdio_entry(&script, json!({ "exposure": "deferred" })) }),
        );

        let mut mcfg = fast_manager_config(cfg_path);
        mcfg.list_changed_debounce = Duration::from_millis(40);
        let mgr = McpManager::with_config(mcfg, dir.path().to_path_buf());
        mgr.start();
        assert!(wait_initial_catalog(&mgr, Duration::from_secs(15)).await);

        let held_echo = find_tool(&mgr, "mcp__mock__echo").expect("echo in initial catalog");
        assert_eq!(held_echo.exposure(), ToolExposure::Deferred);

        // add-only session registry 保留旧 Arc 与 unlocked 记录；撤回后必须退出声明与 tool_search。
        let mut reg = ToolRegistry::new();
        reg.register_arc(held_echo.clone());
        let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
        let mut unlocked = BTreeSet::new();
        unlocked.insert("mcp__mock__echo".to_string());

        assert_eq!(
            policy.exposure_of(held_echo.as_ref()),
            ToolExposure::Deferred
        );
        assert!(policy.is_declared(held_echo.as_ref(), &unlocked));
        assert!(policy
            .declared_names(&reg, &unlocked)
            .contains("mcp__mock__echo"));
        assert_eq!(policy.declared_definitions(&reg, &unlocked).len(), 1);
        assert!(search_text(&policy, &reg, &unlocked, dir.path())
            .await
            .contains("mcp__mock__echo"));

        // 撤回单个 echo：exposure 变 Hidden，即便 unlocked 含该名也不声明、不被 tool_search 命中。
        let out = mgr
            .call_tool("mock", "notify_change", json!({}), dir.path(), None)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(
            poll_until(Duration::from_secs(5), || async {
                find_tool(&mgr, "mcp__mock__echo").is_none()
                    && !mgr.has_catalog_tool("mock", "mcp__mock__echo")
            })
            .await,
            "echo was not withdrawn from catalog after notify_change"
        );
        assert_eq!(held_echo.exposure(), ToolExposure::Hidden);
        assert_eq!(policy.exposure_of(held_echo.as_ref()), ToolExposure::Hidden);
        assert!(!policy.is_declared(held_echo.as_ref(), &unlocked));
        assert!(!policy
            .declared_names(&reg, &unlocked)
            .contains("mcp__mock__echo"));
        assert!(policy.declared_definitions(&reg, &unlocked).is_empty());
        assert_eq!(
            search_text(&policy, &reg, &unlocked, dir.path()).await,
            "No matching tools found."
        );

        // 再次 toggle 恢复 echo：同一个旧 Arc 恢复 live exposure 与声明/tool_search 可见性。
        let out = mgr
            .call_tool("mock", "notify_change", json!({}), dir.path(), None)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(
            poll_until(Duration::from_secs(5), || async {
                find_tool(&mgr, "mcp__mock__echo").is_some()
                    && mgr.has_catalog_tool("mock", "mcp__mock__echo")
            })
            .await,
            "echo did not reappear in catalog after second notify_change"
        );
        assert_eq!(held_echo.exposure(), ToolExposure::Deferred);
        assert!(policy.is_declared(held_echo.as_ref(), &unlocked));
        assert!(policy
            .declared_names(&reg, &unlocked)
            .contains("mcp__mock__echo"));
        assert_eq!(policy.declared_definitions(&reg, &unlocked).len(), 1);
        assert!(search_text(&policy, &reg, &unlocked, dir.path())
            .await
            .contains("mcp__mock__echo"));

        mgr.shutdown().await;
    })
    .await
    .expect("withdrawn single tool test timed out");
}

#[tokio::test]
async fn open_stdio_missing_cwd_fails_without_spawning() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let pid_log = dir.path().join("pids.log");
        let cfg_path = dir.path().join("mcp.toml");
        write_mcp_servers(
            &cfg_path,
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "env": { "MOCK_PID_LOG": pid_log.to_string_lossy() }
                }))
            }),
        );
        let mgr = McpManager::with_config(fast_manager_config(cfg_path), dir.path().to_path_buf());

        // 会话 working_dir 不存在：open_stdio 在 spawn 前拒绝，不回落 daemon cwd、不占连接池槽位。
        let missing = dir.path().join("no_such_workdir");
        let err = mgr
            .call_tool("mock", "echo", json!({"text": "x"}), &missing, None)
            .await
            .unwrap_err();
        assert!(err.contains(&missing.display().to_string()), "{err}");
        assert!(
            err.contains("does not exist or is not a directory"),
            "{err}"
        );
        assert!(
            !pid_log.exists(),
            "no child process may be spawned for missing cwd"
        );
        assert_eq!(live_pool_count(&mgr, "mock"), 0);

        // cwd 指向普通文件同样拒绝，错误中带 canonical 后的路径。
        let file_cwd = dir.path().join("a_file");
        std::fs::write(&file_cwd, b"not a dir").unwrap();
        let canon_file = std::fs::canonicalize(&file_cwd).unwrap();
        let err = mgr
            .call_tool("mock", "echo", json!({"text": "x"}), &file_cwd, None)
            .await
            .unwrap_err();
        assert!(err.contains(&canon_file.display().to_string()), "{err}");
        assert!(
            err.contains("does not exist or is not a directory"),
            "{err}"
        );
        assert!(!pid_log.exists());
        assert_eq!(live_pool_count(&mgr, "mock"), 0);

        // 健康 cwd 正常建连与调用（同时证明 MOCK_PID_LOG 配置生效），随后 shutdown 清理。
        let out = mgr
            .call_tool("mock", "echo", json!({"text": "ok"}), dir.path(), None)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", output_text(&out));
        assert_eq!(output_text(&out), "ok");
        assert!(
            pid_log.exists(),
            "healthy call must have spawned mock process"
        );
        assert_eq!(live_pool_count(&mgr, "mock"), 1);

        mgr.shutdown().await;
    })
    .await
    .expect("missing cwd test timed out");
}
