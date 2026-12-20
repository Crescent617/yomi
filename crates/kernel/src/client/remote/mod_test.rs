//! Tests for the remote kernel client's pure helpers.

use super::resolve_auth_token;

#[test]
fn explicit_token_wins_over_env() {
    assert_eq!(
        resolve_auth_token(Some("explicit".to_string()), Some("env".to_string())),
        Some("explicit".to_string())
    );
}

#[test]
fn explicit_token_is_trimmed() {
    // GUI paste often carries a trailing newline; env values are trimmed
    // too, so both paths agree on the same wire token.
    assert_eq!(
        resolve_auth_token(Some("  abc\r\n".to_string()), None),
        Some("abc".to_string())
    );
}

#[test]
fn missing_explicit_falls_back_to_env() {
    assert_eq!(
        resolve_auth_token(None, Some("env".to_string())),
        Some("env".to_string())
    );
}

#[test]
fn blank_explicit_falls_back_to_env() {
    for blank in ["", "   ", "\t\n"] {
        assert_eq!(
            resolve_auth_token(Some(blank.to_string()), Some("env".to_string())),
            Some("env".to_string()),
            "blank token {blank:?} should fall back to env"
        );
    }
}

#[test]
fn no_token_anywhere_yields_none() {
    assert_eq!(resolve_auth_token(None, None), None);
    assert_eq!(resolve_auth_token(Some(" ".to_string()), None), None);
}

#[test]
fn dedicated_client_preserves_addr_token_and_isolates_connection() {
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::transport::SocketAddr;

    let addr = SocketAddr::Unix(PathBuf::from("/tmp/yomi-custom-daemon-9f3.sock"));
    let mut k = super::RemoteKernel::new(addr.clone());
    k.auth_token = Some("explicit-remote-token-xyz".to_string());
    k.reload_timeout = std::time::Duration::from_mins(9);

    let d = k.dedicated_client();
    assert_eq!(
        d.addr, addr,
        "dedicated client must keep current target addr"
    );
    assert_eq!(
        d.auth_token.as_deref(),
        Some("explicit-remote-token-xyz"),
        "dedicated client must keep explicit auth token"
    );
    assert_eq!(d.reload_timeout, k.reload_timeout);
    assert!(
        !Arc::ptr_eq(&d.connection, &k.connection),
        "dedicated client must own a separate connection slot"
    );

    let via_trait = crate::client::KernelApi::dedicated_client(&k)
        .expect("RemoteKernel implements dedicated_client");
    assert_eq!(via_trait.addr, addr);
    assert_eq!(
        via_trait.auth_token.as_deref(),
        Some("explicit-remote-token-xyz")
    );
}

#[cfg(all(unix, feature = "mcp"))]
#[tokio::test]
async fn dedicated_client_extension_install_does_not_block_shared_connection() {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::client::KernelApi;
    use crate::transport::SocketAddr;

    let tmp = tempfile::tempdir().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().join("data"),
        ..Default::default()
    };
    config.finalize();
    let config_path = tmp.path().join("config.toml");
    let kernel = crate::build_kernel(&config, true, Some(&config_path))
        .await
        .unwrap();

    let server = crate::server::KernelServer::with_lifecycle(Arc::clone(&kernel), None);
    server.start(&config).await;
    let listener = crate::transport::bind(&SocketAddr::Ws("127.0.0.1:0".into()), None)
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let addr = SocketAddr::Ws(format!("127.0.0.1:{port}"));
    let serve_cancel = tokio_util::sync::CancellationToken::new();
    let serve_cancel_bg = serve_cancel.clone();
    tokio::spawn(async move {
        let _ = server.serve(vec![listener], serve_cancel_bg).await;
    });

    let write_slow_pkg = |name: &str| -> String {
        let dir = tmp.path().join(format!("pkg-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ext.toml"),
            format!("[ext]\nname = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"slow\"\n"),
        )
        .unwrap();
        // `sleep` 不回应 MCP initialize，预连在 startup_timeout_secs=2 后超时，制造真实热更持锁窗口。
        std::fs::write(
            dir.join("mcp.toml"),
            "[servers.main]\ncommand = \"sleep\"\nargs = [\"30\"]\nstartup_timeout_secs = 2\n",
        )
        .unwrap();
        dir.to_string_lossy().to_string()
    };
    let pkg_a = write_slow_pkg("slowa");
    let pkg_b = write_slow_pkg("slowb");

    let shared = Arc::new(
        super::RemoteKernel::connect(&addr)
            .await
            .expect("connect shared remote client"),
    );
    shared.mcp_list().await.expect("initial mcp_list");

    // 对照组：同一底层连接上跑慢 install 时，后续 mcp_list 被服务端串行队列卡住。
    let s_bg = Arc::clone(&shared);
    let h1 = tokio::spawn(async move { s_bg.extension_install(pkg_a).await });
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !h1.is_finished(),
        "slowa install should still be preconnecting"
    );
    let blocked = tokio::time::timeout(Duration::from_millis(800), shared.mcp_list()).await;
    assert!(
        blocked.is_err(),
        "control group: same-connection mcp_list must queue behind slow install"
    );
    h1.await
        .expect("slowa task join")
        .expect("slowa install must succeed");

    // 实验组：用 dedicated_client 跑慢 install，共享连接上的 mcp_list 不受影响。
    let d = KernelApi::dedicated_client(shared.as_ref()).expect("dedicated client available");
    let h2 = tokio::spawn(async move { d.extension_install(pkg_b).await });
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !h2.is_finished(),
        "slowb install should still be preconnecting"
    );
    let list_during = tokio::time::timeout(Duration::from_millis(1500), shared.mcp_list())
        .await
        .expect("shared mcp_list must not block behind dedicated install")
        .expect("mcp_list rpc ok");
    assert!(
        !h2.is_finished(),
        "slowb install must still be in flight when shared mcp_list returns"
    );
    assert!(list_during.servers.iter().any(|s| s.name == "slowa"));

    h2.await
        .expect("slowb task join")
        .expect("slowb install must succeed");
    let after = shared.mcp_list().await.expect("final mcp_list");
    assert!(after.servers.iter().any(|s| s.name == "slowb"));

    serve_cancel.cancel();
    tokio::time::timeout(Duration::from_mins(1), kernel.stop())
        .await
        .expect("kernel.stop timed out");
}
