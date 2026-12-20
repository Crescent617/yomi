use crate::client::KernelApi;
use crate::tools::ToolCatalog;

#[cfg(unix)]
#[tokio::test]
async fn kernel_local_and_remote_mcp_rpc_consistent_and_stop_cleans_processes() {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::mcp::test_support::{
        pid_is_running, python3_available, read_pid_file, wait_pids_gone, write_mcp_servers,
        write_mock_script, write_plugin_mcp_text, PidGuard,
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
        tmp.path().join("extensions").display().to_string()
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
        write_mcp_servers(tmp.path(), valid_servers.clone());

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

        // 另一坏包 broken_pkg TOML reload：RPC Ok + 全局 config_error，未坏包 mock 的旧进程与 Ready 保持，秘密与源码行不外泄。
        let secret_marker = "sentinel-secret-xyz-987";
        write_plugin_mcp_text(
            tmp.path(),
            "broken_pkg",
            &format!("[servers.mock]\ncommand = \"python3\"\nlevel = [\"{secret_marker}\"\n"),
        );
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
        write_mcp_servers(tmp.path(), valid_servers);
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
        tmp.path(),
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

#[cfg(unix)]
#[tokio::test]
async fn extension_install_and_remove_drive_plugin_mcp_lifecycle() {
    use std::time::Duration;

    use crate::mcp::test_support::{
        find_tool, pid_is_running, python3_available, read_pid_file, wait_pids_gone,
        write_mock_script, PidGuard,
    };
    use crate::tools::ToolCatalog;

    if !python3_available() {
        return;
    }
    let _env_lock = crate::config::env_test_lock();
    let _dd = crate::config::EnvGuard::remove("YOMI_DATA_DIR");
    let _ld = crate::config::EnvGuard::remove("YOMI_LOG_DIR");

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let mut config = crate::config::Config {
        data_dir: data_dir.clone(),
        ..Default::default()
    };
    config.finalize();
    let config_path = tmp.path().join("config.toml");
    let kernel = crate::build_kernel(&config, true, Some(&config_path))
        .await
        .unwrap();
    let mgr = kernel.mcp_manager.clone();
    let mut pids = PidGuard::default();

    // 单 server 插件：内层短名 inner 与插件名不同，命令用 ${EXT_DIR} 指包内脚本。
    let pkg1 = tmp.path().join("pkg-fsdemo");
    std::fs::create_dir_all(&pkg1).unwrap();
    let script = write_mock_script(&pkg1);
    let script_in_pkg = pkg1.join("mock_server.py");
    assert_eq!(script, script_in_pkg);
    std::fs::write(
        pkg1.join("ext.toml"),
        "[ext]\nname = \"fsdemo\"\nversion = \"0.1.0\"\ndescription = \"Filesystem demo plugin\"\n",
    )
    .unwrap();
    let pid1_file = tmp.path().join("fsdemo.pid");
    std::fs::write(
        pkg1.join("mcp.toml"),
        format!(
            "[servers.inner]\ncommand = \"python3\"\nargs = [\"${{EXT_DIR}}/mock_server.py\"]\nstartup_timeout_secs = 10\n[servers.inner.env]\nMOCK_PID_FILE = \"{}\"\n",
            pid1_file.display()
        ),
    )
    .unwrap();

    kernel
        .extension_install(pkg1.to_string_lossy().to_string())
        .await
        .expect("install fsdemo plugin");
    let summaries = mgr.server_summaries();
    let s1 = summaries
        .iter()
        .find(|s| s.name == "fsdemo")
        .expect("fsdemo server loaded");
    assert_eq!(s1.exposure, crate::tools::ToolExposure::Deferred);
    // mcp list 的 description 在握手返回 instructions 时优先取 instructions。
    assert_eq!(s1.description, "Mock server instructions");

    let ns = mgr
        .static_namespaces()
        .into_iter()
        .find(|n| n.name == "mcp__fsdemo")
        .expect("fsdemo namespace present");
    assert_eq!(ns.description.as_deref(), Some("Filesystem demo plugin"));
    let echo_tool = find_tool(&mgr, "mcp__fsdemo__echo").expect("echo tool in catalog");
    assert_eq!(echo_tool.exposure(), crate::tools::ToolExposure::Deferred);

    let out = mgr
        .call_tool(
            "fsdemo",
            "echo",
            serde_json::json!({ "text": "hello-from-plugin" }),
            tmp.path(),
            None,
        )
        .await
        .expect("call plugin MCP tool");
    assert!(!out.is_error, "call failed: {out:?}");
    let (pid1, _) = read_pid_file(&pid1_file, Duration::from_secs(10)).await;
    pids.track(pid1);
    assert!(pid_is_running(pid1));

    // 多 server 插件：一个启用 + 一个 disabled，验证 <插件>-<短名> 命名与不影响已有连接。
    let pkg2 = tmp.path().join("pkg-multidem");
    std::fs::create_dir_all(&pkg2).unwrap();
    std::fs::write(
        pkg2.join("ext.toml"),
        "[ext]\nname = \"multidem\"\nversion = \"0.1.0\"\ndescription = \"Multi demo\"\n",
    )
    .unwrap();
    std::fs::write(
        pkg2.join("mcp.toml"),
        "[servers.a]\ncommand = \"/nonexistent/multidem-a-bin\"\n\n[servers.b]\ncommand = \"/nonexistent/multidem-b-bin\"\ndisabled = true\n",
    )
    .unwrap();
    kernel
        .extension_install(pkg2.to_string_lossy().to_string())
        .await
        .expect("install multidem plugin");
    {
        let list = mgr.list_result();
        let a = list
            .servers
            .iter()
            .find(|s| s.name == "multidem-a")
            .expect("multidem-a present");
        let b = list
            .servers
            .iter()
            .find(|s| s.name == "multidem-b")
            .expect("multidem-b present");
        assert_eq!(b.state, crate::wire::mcp::McpServerState::Disabled);
        assert_ne!(a.state, crate::wire::mcp::McpServerState::Disabled);
        assert!(
            pid_is_running(pid1),
            "adding another plugin must not restart fsdemo"
        );
    }

    // 非法 mcp.toml 插件：install 直接拒绝，不碰已装目录与现有连接。
    let bad_pkg = tmp.path().join("pkg-badmcp");
    std::fs::create_dir_all(&bad_pkg).unwrap();
    std::fs::write(
        bad_pkg.join("ext.toml"),
        "[ext]\nname = \"badmcp\"\nversion = \"0.1.0\"\ndescription = \"Bad MCP\"\n",
    )
    .unwrap();
    std::fs::write(bad_pkg.join("mcp.toml"), "servers = {}\n").unwrap();
    let err = kernel
        .extension_install(bad_pkg.to_string_lossy().to_string())
        .await
        .expect_err("empty servers mcp.toml must fail install");
    assert!(err.to_string().contains("mcp.toml"), "{err}");
    assert!(!data_dir.join("extensions/badmcp").exists());
    assert!(pid_is_running(pid1));

    // 卸载 fsdemo：server 移除、子进程回收，multidem 不受影响。
    kernel
        .extension_remove("fsdemo".to_string())
        .await
        .expect("remove fsdemo");
    assert!(
        wait_pids_gone(&[pid1], Duration::from_secs(10)).await,
        "fsdemo MCP process survived uninstall"
    );
    let after_remove = mgr.list_result();
    assert!(after_remove.servers.iter().all(|s| s.name != "fsdemo"));
    assert!(after_remove.servers.iter().any(|s| s.name == "multidem-a"));
    let after_call = mgr
        .call_tool(
            "fsdemo",
            "echo",
            serde_json::json!({ "text": "x" }),
            tmp.path(),
            None,
        )
        .await;
    assert!(after_call.is_err() || after_call.unwrap().is_error);

    // 卸载另一个插件只清理自身配置（不存在 server 连接也幂等）。
    kernel
        .extension_remove("multidem".to_string())
        .await
        .expect("remove multidem");
    assert!(mgr.list_result().servers.is_empty());

    tokio::time::timeout(Duration::from_mins(1), kernel.stop())
        .await
        .expect("kernel.stop timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn extension_lifecycle_mcp_hot_reload_waits_and_surfaces_timeout() {
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let mut config = crate::config::Config {
        data_dir: data_dir.clone(),
        ..Default::default()
    };
    config.finalize();
    let config_path = tmp.path().join("config.toml");
    let kernel = crate::build_kernel(&config, true, Some(&config_path))
        .await
        .unwrap();
    let mgr = kernel.mcp_manager.clone();

    let write_pkg = |name: &str| -> std::path::PathBuf {
        let dir = tmp.path().join(format!("pkg-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ext.toml"),
            format!("[ext]\nname = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"demo\"\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("mcp.toml"),
            "[servers.main]\ncommand = \"/nonexistent/bin\"\ndisabled = true\n",
        )
        .unwrap();
        dir
    };

    // 默认等锁预算须覆盖最长持锁方（如 mcp reconnect 批超时 180s），否则长操作后热更仍会放弃。
    assert!(
        mgr.ext_change_lock_wait() >= Duration::from_secs(180),
        "ext-change lock wait {:?} too short",
        mgr.ext_change_lock_wait()
    );

    // 1. 无锁竞争：热更成功，无告警。
    let p1 = write_pkg("hrdemo1");
    let r1 = tokio::time::timeout(
        Duration::from_secs(10),
        kernel.extension_install(p1.to_string_lossy().to_string()),
    )
    .await
    .expect("install hrdemo1 must not block")
    .expect("install hrdemo1");
    assert!(
        r1.mcp_reload_warning.is_none(),
        "{:?}",
        r1.mcp_reload_warning
    );
    assert!(mgr
        .list_result()
        .servers
        .iter()
        .any(|s| s.name == "hrdemo1"));

    // 2. 锁被占用且超出内部热更预算：包变更照常落盘、退出成功，但报告带可行动告警；
    //    释放锁后手动 mcp reload 可收敛到磁盘状态。
    let orig_wait = mgr.ext_change_lock_wait();
    mgr.set_ext_change_lock_wait(Duration::from_millis(50));
    let held = mgr.begin_reload().await.unwrap();
    let p2 = write_pkg("hrdemo2");
    let r2 = tokio::time::timeout(
        Duration::from_secs(10),
        kernel.extension_install(p2.to_string_lossy().to_string()),
    )
    .await
    .expect("install hrdemo2 must time out lock wait, not hang")
    .expect("install hrdemo2");
    assert!(data_dir.join("extensions/hrdemo2").is_dir());
    let warn2 = r2
        .mcp_reload_warning
        .expect("install hot-reload timeout must surface warning");
    assert!(warn2.contains("yomi mcp reload"), "{warn2}");
    assert!(!mgr
        .list_result()
        .servers
        .iter()
        .any(|s| s.name == "hrdemo2"));

    let r_rm = tokio::time::timeout(
        Duration::from_secs(10),
        kernel.extension_remove("hrdemo1".to_string()),
    )
    .await
    .expect("remove hrdemo1 must time out lock wait, not hang")
    .expect("remove hrdemo1");
    assert!(r_rm.ext_dir_removed);
    assert!(r_rm.mcp_reload_warning.is_some());
    assert!(mgr
        .list_result()
        .servers
        .iter()
        .any(|s| s.name == "hrdemo1"));
    drop(held);

    mgr.set_ext_change_lock_wait(orig_wait);
    mgr.reload().await.expect("manual mcp reload converges");
    let after_manual = mgr.list_result();
    assert!(after_manual.servers.iter().any(|s| s.name == "hrdemo2"));
    assert!(!after_manual.servers.iter().any(|s| s.name == "hrdemo1"));

    // 3. 锁在预算内释放：热更等到锁并完成，无告警。
    let held2 = mgr.begin_reload().await.unwrap();
    let release_task = async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        drop(held2);
    };
    let install_task = {
        let p3 = write_pkg("hrdemo3");
        kernel.extension_install(p3.to_string_lossy().to_string())
    };
    let ((), r3) = tokio::join!(release_task, install_task);
    let r3 = r3.expect("install hrdemo3");
    assert!(
        r3.mcp_reload_warning.is_none(),
        "{:?}",
        r3.mcp_reload_warning
    );
    assert!(mgr
        .list_result()
        .servers
        .iter()
        .any(|s| s.name == "hrdemo3"));

    tokio::time::timeout(Duration::from_mins(1), kernel.stop())
        .await
        .expect("kernel.stop timed out");
}
