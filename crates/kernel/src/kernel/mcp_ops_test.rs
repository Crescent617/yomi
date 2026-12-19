use crate::client::KernelApi;
use crate::tools::ToolCatalog;

#[cfg(unix)]
#[tokio::test]
async fn kernel_local_and_remote_mcp_rpc_consistent_and_stop_cleans_processes() {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::mcp::test_support::{
        pid_is_running, python3_available, read_pid_file, wait_pids_gone, write_mcp_servers,
        write_mock_script, PidGuard,
    };
    use crate::wire::ReqMethod;

    let tmp = tempfile::tempdir().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let local_empty = KernelApi::mcp_list(kernel.as_ref()).await.unwrap();
    assert!(local_empty.servers.is_empty());
    assert!(local_empty.config_error.is_none());
    assert_eq!(
        local_empty.path,
        tmp.path().join("mcp.toml").display().to_string()
    );

    let server = crate::server::KernelServer::with_lifecycle(Arc::clone(&kernel), None);
    server.start(&config).await;
    let listener = crate::transport::bind(
        &crate::transport::SocketAddr::Ws("127.0.0.1:0".into()),
        None,
    )
    .await
    .unwrap();
    let port = listener.local_addr().unwrap().port();
    let addr = crate::transport::SocketAddr::Ws(format!("127.0.0.1:{port}"));
    let serve_cancel = tokio_util::sync::CancellationToken::new();
    let serve_cancel_clone = serve_cancel.clone();
    tokio::spawn(async move {
        let _ = server.serve(vec![listener], serve_cancel_clone).await;
    });

    let remote = crate::client::RemoteKernel::connect(&addr).await.unwrap();
    let remote_empty = remote.mcp_list().await.unwrap();
    assert_eq!(remote_empty, local_empty);

    // 未建连的 server 重连报错走 RPC Err 透传。
    let missing_err = remote.mcp_reconnect(Some("does_not_exist".into())).await;
    assert!(missing_err.is_err());

    // 空白 server 名由 manager 单点拒绝：本地为 Config Err，远端经 RPC Err 透传为 Session(Other)。
    for blank in ["", "   "] {
        for err in [
            KernelApi::mcp_reconnect(kernel.as_ref(), Some(blank.to_string()))
                .await
                .unwrap_err(),
            kernel
                .mcp_reconnect_rpc(Some(blank.to_string()))
                .await
                .unwrap_err(),
        ] {
            assert!(
                matches!(err, crate::types::KernelError::Config(_)),
                "expected local Config error: {err:?}"
            );
            assert_eq!(
                err.to_string().matches("Configuration error:").count(),
                1,
                "single config prefix: {err}"
            );
            assert!(err
                .to_string()
                .contains("MCP server name must not be empty"));
        }
        let remote_err = remote
            .mcp_reconnect(Some(blank.to_string()))
            .await
            .unwrap_err();
        assert!(
            matches!(remote_err, crate::types::KernelError::Session(_)),
            "remote non-session RPC code maps to Session(Other): {remote_err:?}"
        );
        assert!(
            remote_err.to_string().contains("mcp_reconnect_failed")
                && remote_err
                    .to_string()
                    .contains("MCP server name must not be empty"),
            "unexpected remote blank-name error: {remote_err}"
        );
    }

    let python_ok = python3_available();
    let mut guard = PidGuard::default();
    let mut all_spawned_pids: Vec<u32> = Vec::new();
    if python_ok {
        let script = write_mock_script(tmp.path());
        let pid_file = tmp.path().join("kernel-mcp.pid");
        let pid_log = tmp.path().join("kernel-mcp-pids.log");
        let toml_path = tmp.path().join("mcp.toml");
        let valid_servers = serde_json::json!({
            "mock": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "startup_timeout_secs": 10,
                "env": {
                    "MOCK_PID_FILE": pid_file.to_string_lossy(),
                    "MOCK_PID_LOG": pid_log.to_string_lossy()
                }
            }
        });
        write_mcp_servers(&toml_path, valid_servers.clone());

        let reloaded = remote.mcp_reload().await.unwrap();
        assert!(reloaded.config_error.is_none());
        assert_eq!(reloaded.servers.len(), 1);
        assert_eq!(
            reloaded.servers[0].state,
            crate::wire::mcp::McpServerState::Ready
        );
        assert!(reloaded.servers[0].tool_count > 0);

        let local_after = KernelApi::mcp_list(kernel.as_ref()).await.unwrap();
        assert_eq!(local_after, reloaded);
        assert_eq!(remote.mcp_list().await.unwrap(), local_after);

        let (pool_pid, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        guard.track(pool_pid);
        assert!(pid_is_running(pool_pid));

        // 空白重连拒绝且不影响运行中的进程。
        assert!(remote.mcp_reconnect(Some(" ".into())).await.is_err());
        assert!(pid_is_running(pool_pid));
        let (still_pool_pid, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        assert_eq!(still_pool_pid, pool_pid);

        let test_report = remote.mcp_test("mock".to_string()).await.unwrap();
        assert!(test_report.ok, "{:?}", test_report.error);
        assert!(
            KernelApi::mcp_test(kernel.as_ref(), "mock".into())
                .await
                .unwrap()
                .ok
        );

        let reconn_one = remote.mcp_reconnect(Some("mock".into())).await.unwrap();
        assert_eq!(
            reconn_one.servers[0].state,
            crate::wire::mcp::McpServerState::Ready
        );
        let reconn_all = remote.mcp_reconnect(None).await.unwrap();
        assert_eq!(
            reconn_all.servers[0].state,
            crate::wire::mcp::McpServerState::Ready
        );

        // 原始 ReqMethod 也走通（yomi rpc mcp_list 路径）。
        let raw = remote.call(ReqMethod::McpList).await.unwrap();
        let decoded: crate::wire::mcp::McpListResult = serde_json::from_value(raw).unwrap();
        let local_now = KernelApi::mcp_list(kernel.as_ref()).await.unwrap();
        assert_eq!(decoded, local_now);

        if let Ok(text) = std::fs::read_to_string(&pid_log) {
            for line in text.lines() {
                if let Ok(pid) = line.trim().parse::<u32>() {
                    guard.track(pid);
                    if !all_spawned_pids.contains(&pid) {
                        all_spawned_pids.push(pid);
                    }
                }
            }
        }
        assert!(
            all_spawned_pids.len() >= 4,
            "expected reload + 2 temp tests + 2 reconnects to spawn >=4 processes, got {all_spawned_pids:?}"
        );

        // 坏 TOML reload（方案 A）：RPC Ok + config_error，旧进程与 Ready 状态保持，秘密与源码行不外泄。
        let secret_marker = "sentinel-secret-xyz-987";
        std::fs::write(
            &toml_path,
            format!("[servers.mock]\ncommand = \"python3\"\nlevel = [\"{secret_marker}\"\n"),
        )
        .unwrap();
        let reload_res = remote.mcp_reload().await.unwrap();
        let cfg_err = reload_res
            .config_error
            .as_deref()
            .expect("bad toml must surface config_error");
        assert!(cfg_err.contains("line"), "{cfg_err}");
        assert!(!cfg_err.contains(secret_marker), "secret leaked: {cfg_err}");
        assert!(
            !cfg_err.contains("level = ["),
            "source line leaked: {cfg_err}"
        );
        assert_eq!(reload_res.servers.len(), 1);
        assert_eq!(
            reload_res.servers[0].state,
            crate::wire::mcp::McpServerState::Ready
        );
        assert!(KernelApi::mcp_list(kernel.as_ref())
            .await
            .unwrap()
            .config_error
            .is_some());

        let (live_after_bad, _) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
        let current_pids: Vec<u32> = all_spawned_pids
            .iter()
            .copied()
            .filter(|p| pid_is_running(*p))
            .collect();
        assert_eq!(live_after_bad, current_pids.last().copied().unwrap_or(0));
        assert_eq!(
            current_pids.len(),
            1,
            "only pool server should stay alive after bad reload: {current_pids:?}"
        );

        // 恢复合法 TOML 后 reload 清除 config_error。
        write_mcp_servers(&toml_path, valid_servers);
        let recovered = remote.mcp_reload().await.unwrap();
        assert!(recovered.config_error.is_none());
    } else {
        eprintln!("python3 unavailable: skipped stdio portion of kernel MCP RPC test");
    }

    serve_cancel.cancel();
    drop(remote);
    // Kernel::stop 在排空后关闭 MCP manager。
    kernel.stop().await;
    if python_ok {
        assert!(
            wait_pids_gone(&all_spawned_pids, Duration::from_secs(15)).await,
            "MCP child pids survived Kernel::stop: {all_spawned_pids:?}"
        );
        for pid in &all_spawned_pids {
            assert!(!pid_is_running(*pid), "pid {pid} still running after stop");
        }
    }
    let mgr = kernel.mcp_manager.clone();
    assert!(mgr.catalog_tools().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn close_tokens_terminates_mcp_process_tree_without_manager_shutdown() {
    use std::time::Duration;

    use crate::mcp::test_support::{
        pid_is_running, python3_available, read_pid_file, wait_pids_gone, write_mcp_servers,
        write_mock_script, PidGuard,
    };

    if !python3_available() {
        eprintln!("skipping close_tokens MCP tree test: python3 unavailable");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let script = write_mock_script(tmp.path());
    let pid_file = tmp.path().join("close-tokens.pid");
    write_mcp_servers(
        &tmp.path().join("mcp.toml"),
        serde_json::json!({
            "mock": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "startup_timeout_secs": 10,
                "env": {
                    "MOCK_PID_FILE": pid_file.to_string_lossy(),
                    "MOCK_SPAWN_GRANDCHILD": "1"
                }
            }
        }),
    );

    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let mgr = kernel.mcp_manager.clone();

    // 不调 kernel.start()，懒建连同样被 close_tokens 收掉。
    let out = mgr
        .call_tool(
            "mock",
            "echo",
            serde_json::json!({"text": "hi"}),
            tmp.path(),
            None,
        )
        .await
        .unwrap();
    assert!(!out.is_error);

    let (main_pid, gc_pid) = read_pid_file(&pid_file, Duration::from_secs(5)).await;
    let gc_pid = gc_pid.expect("grandchild pid recorded");
    let mut guard = PidGuard::default();
    guard.track(main_pid);
    guard.track(gc_pid);
    assert!(pid_is_running(main_pid) && pid_is_running(gc_pid));

    // 同步 close_tokens（不 await mgr.shutdown()）即触发整棵树终止。
    kernel.close_tokens();

    assert!(
        wait_pids_gone(&[main_pid, gc_pid], Duration::from_secs(12)).await,
        "close_tokens left MCP process tree running: main={main_pid}, gc={gc_pid}"
    );
    assert!(!pid_is_running(main_pid));
    assert!(!pid_is_running(gc_pid));
    assert!(mgr
        .call_tool(
            "mock",
            "echo",
            serde_json::json!({"text": "after"}),
            tmp.path(),
            None
        )
        .await
        .is_err());

    tokio::time::timeout(Duration::from_mins(1), kernel.stop())
        .await
        .expect("kernel.stop timed out after close_tokens");
}
