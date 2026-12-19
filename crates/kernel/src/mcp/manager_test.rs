use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::McpManager;
use crate::permission::Level;
use crate::tools::ToolExposure;

use super::super::test_support::{
    ensure_sentinel_secret_env, fast_manager_config, find_tool, mock_stdio_entry, output_text,
    pid_is_running, poll_until, python3_available, read_call_log_names, read_pid_file,
    test_exec_ctx, wait_pids_gone, write_mcp_servers, write_mock_script, PidGuard,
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
        let cfg_path = dir.path().join("mcp.json");
        write_mcp_servers(
            &cfg_path,
            json!({ "mock": mock_stdio_entry(&script, json!({})) }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        mgr.start();
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);

        let catalog = mgr.catalog_tools();
        assert_eq!(catalog.len(), 11, "12 raw tools minus 1 bad schema");
        let echo = find_tool(&mgr, "mcp__mock__echo").expect("echo in catalog");
        let bad_yomi = super::super::mcp_tool_name("mock", "bad_schema_tool");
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

        let namespaces = mgr.namespaces();
        assert_eq!(namespaces.len(), 1);
        assert_eq!(namespaces[0].name, "mcp__mock");
        assert!(mgr.has_deferred_exposure());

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

    let cfg_path = dir.path().join("mcp.json");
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
        &dir.path().join("mcp.json"),
        json!({
            "mock": mock_stdio_entry(&script, json!({"call_timeout_secs": 15}))
        }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    mgr.start();
    assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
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
            &dir.path().join("mcp.json"),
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);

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
            &dir.path().join("mcp.json"),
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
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
            &dir.path().join("mcp.json"),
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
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
        let cfg_path = dir.path().join("mcp.json");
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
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
async fn reload_diff_preserves_unchanged_pids_and_keeps_old_on_bad_json() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_mins(1), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let cfg_path = dir.path().join("mcp.json");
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
        assert!(find_tool(&mgr, "mcp__alpha__echo").is_some());
        assert!(find_tool(&mgr, "mcp__beta__echo").is_some());

        let alpha_pid_file = dir.path().join("alpha.pid");
        let beta_pid_file = dir.path().join("beta.pid");
        let (alpha_pid, _) = read_pid_file(&alpha_pid_file, Duration::from_secs(5)).await;
        let (beta_pid, _) = read_pid_file(&beta_pid_file, Duration::from_secs(5)).await;
        let mut guard = PidGuard::default();
        guard.track(alpha_pid);
        guard.track(beta_pid);

        // 坏 JSON：Err + 旧连接与目录不动。
        std::fs::write(&cfg_path, "{ invalid json\n").unwrap();
        let err = mgr.reload().await.expect_err("bad json must fail reload");
        assert!(err.contains("line"));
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
        assert!(mgr.has_deferred_exposure()); // gamma direct + alpha deferred

        let (gamma_pid, _) =
            read_pid_file(&dir.path().join("gamma.pid"), Duration::from_secs(5)).await;
        guard.track(gamma_pid);

        // 改 alpha 配置 -> 旧 PID 替换，has_deferred 更新为 false。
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
        assert!(!mgr.has_deferred_exposure());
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
        let cfg_path = dir.path().join("mcp.json");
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);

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
        &dir.path().join("mcp.json"),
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
    assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);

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
        &dir.path().join("mcp.json"),
        json!({ "mock": mock_stdio_entry(&script, json!({})) }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    mgr.ensure_all_started(dir.path()).await;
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
        &dir.path().join("mcp.json"),
        json!({
            "mock": mock_stdio_entry(&script, json!({
                "env": { "MOCK_PID_FILE": pid_file.to_string_lossy() }
            })),
            "off": mock_stdio_entry(&script, json!({ "disabled": true }))
        }),
    );

    let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    mgr.start();
    assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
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
async fn call_timeout_reports_seconds_and_does_not_retry() {
    if !require_python() {
        return;
    }
    tokio::time::timeout(Duration::from_secs(25), async {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_script(dir.path());
        let call_log = dir.path().join("timeout-calls.jsonl");
        write_mcp_servers(
            &dir.path().join("mcp.json"),
            json!({
                "mock": mock_stdio_entry(&script, json!({
                    "call_timeout_secs": 1,
                    "env": { "MOCK_CALL_LOG": call_log.to_string_lossy() }
                }))
            }),
        );

        let mgr = McpManager::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        mgr.start();
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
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
            &dir.path().join("mcp.json"),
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
            &dir.path().join("mcp.json"),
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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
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
    write_mcp_servers(&dir.path().join("mcp.json"), servers);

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
        assert!(mgr.wait_initial_catalog(Duration::from_secs(15)).await);
        assert!(find_tool(&mgr, "mcp__alpha_defer__echo").is_some());
        let dynamic_ns: Vec<_> = mgr
            .namespaces()
            .into_iter()
            .filter(|ns| ns.name == "mcp__alpha_defer")
            .map(|ns| ns.description)
            .collect();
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
        &off_dir.path().join("mcp.json"),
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
