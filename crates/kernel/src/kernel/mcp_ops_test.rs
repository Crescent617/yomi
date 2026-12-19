use crate::client::KernelApi;

#[cfg(not(feature = "mcp"))]
#[tokio::test]
async fn mcp_rpcs_degrade_when_feature_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    for err in [
        kernel.mcp_list_rpc().await.unwrap_err(),
        kernel.mcp_test_rpc("x".into()).await.unwrap_err(),
        kernel.mcp_reconnect_rpc(None).await.unwrap_err(),
        kernel.mcp_reload_rpc().await.unwrap_err(),
        KernelApi::mcp_list(kernel.as_ref()).await.unwrap_err(),
    ] {
        assert!(err.to_string().contains("mcp feature disabled"), "{err}");
    }
    kernel.stop().await;
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn kernel_local_and_remote_mcp_rpc_consistent_and_stop_cleans_processes() {
    use std::sync::Arc;
    use std::time::Duration;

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
    assert!(!local_empty.has_deferred);
    assert_eq!(
        local_empty.path,
        tmp.path().join("mcp.json").display().to_string()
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

    let python_ok = crate::mcp::test_support::python3_available();
    let mut tracked_pids = Vec::new();
    if python_ok {
        let script = crate::mcp::test_support::write_mock_script(tmp.path());
        let pid_file = tmp.path().join("kernel-mcp.pid");
        crate::mcp::test_support::write_mcp_servers(
            &tmp.path().join("mcp.json"),
            serde_json::json!({
                "mock": {
                    "command": "python3",
                    "args": [script.to_string_lossy()],
                    "startup_timeout_secs": 10,
                    "env": { "MOCK_PID_FILE": pid_file.to_string_lossy() }
                }
            }),
        );

        let reloaded = remote.mcp_reload().await.unwrap();
        assert!(reloaded.config_error.is_none());
        assert_eq!(reloaded.servers.len(), 1);
        assert_eq!(
            reloaded.servers[0].state,
            crate::wire::mcp::McpServerState::Ready
        );
        assert!(reloaded.has_deferred);
        assert!(reloaded.servers[0].tool_count > 0);

        let local_after = KernelApi::mcp_list(kernel.as_ref()).await.unwrap();
        assert_eq!(local_after, reloaded);
        assert_eq!(remote.mcp_list().await.unwrap(), local_after);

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
        assert_eq!(decoded, local_after);

        // 坏 JSON reload：远端收到错误，旧目录保持。
        std::fs::write(tmp.path().join("mcp.json"), "{ broken").unwrap();
        let reload_err = remote.mcp_reload().await.unwrap_err();
        assert!(reload_err.to_string().contains("line"), "{reload_err}");
        assert!(remote.mcp_list().await.unwrap().config_error.is_some());

        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(p) = v.get("pid").and_then(|p| p.as_u64()) {
                    tracked_pids.push(p as u32);
                }
            }
        }
    } else {
        eprintln!("python3 unavailable: skipped stdio portion of kernel MCP RPC test");
    }

    serve_cancel.cancel();
    drop(remote);
    // Kernel::stop 在排空后关闭 MCP manager。
    kernel.stop().await;
    for pid in tracked_pids {
        assert!(
            crate::mcp::test_support::wait_pids_gone(&[pid], Duration::from_secs(10),).await,
            "MCP child pid {pid} survived Kernel::stop"
        );
    }
    let mgr = kernel.mcp_manager().unwrap();
    assert!(mgr.catalog_tools().is_empty());
}
