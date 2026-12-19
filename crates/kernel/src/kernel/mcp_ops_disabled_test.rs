use crate::client::KernelApi;
use crate::types::KernelError;

fn assert_mcp_disabled(err: &KernelError) {
    assert!(
        matches!(err, KernelError::Config(_)),
        "expected KernelError::Config, got {err:?}"
    );
    assert!(
        err.to_string().contains("mcp feature disabled"),
        "expected mcp feature disabled message, got {err}"
    );
}

#[tokio::test]
async fn mcp_inherent_rpcs_degrade_when_feature_disabled() {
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
        kernel
            .mcp_reconnect_rpc(Some("x".into()))
            .await
            .unwrap_err(),
        kernel.mcp_reload_rpc().await.unwrap_err(),
    ] {
        assert_mcp_disabled(&err);
    }
    kernel.stop().await;
}

#[tokio::test]
async fn mcp_kernel_api_trait_methods_degrade_when_feature_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    for err in [
        KernelApi::mcp_list(kernel.as_ref()).await.unwrap_err(),
        KernelApi::mcp_test(kernel.as_ref(), "x".into())
            .await
            .unwrap_err(),
        KernelApi::mcp_reconnect(kernel.as_ref(), None)
            .await
            .unwrap_err(),
        KernelApi::mcp_reconnect(kernel.as_ref(), Some("x".into()))
            .await
            .unwrap_err(),
        KernelApi::mcp_reload(kernel.as_ref()).await.unwrap_err(),
    ] {
        assert_mcp_disabled(&err);
    }
    kernel.stop().await;
}
