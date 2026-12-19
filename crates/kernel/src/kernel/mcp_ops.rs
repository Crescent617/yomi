//! `Kernel` 的 MCP RPC 方法（非 `mcp` feature 下返回禁用错误）。

use super::Kernel;
use crate::types::{KernelError, Result};
use crate::wire::mcp::{McpListResult, McpServerTestReport};

#[cfg(feature = "mcp")]
impl Kernel {
    fn mcp_handle(&self) -> std::sync::Arc<crate::mcp::McpManager> {
        self.mcp_manager.clone()
    }

    pub async fn mcp_list_rpc(&self) -> Result<McpListResult> {
        Ok(self.mcp_handle().list_result())
    }

    pub async fn mcp_test_rpc(&self, name: String) -> Result<McpServerTestReport> {
        self.mcp_handle()
            .test_server(&name)
            .await
            .map_err(KernelError::config)
    }

    pub async fn mcp_reconnect_rpc(&self, name: Option<String>) -> Result<McpListResult> {
        let mgr = self.mcp_handle();
        match name {
            Some(server) => mgr
                .reconnect_server(&server)
                .await
                .map_err(KernelError::config)?,
            None => mgr.reconnect_all().await.map_err(KernelError::config)?,
        }
        Ok(mgr.list_result())
    }

    pub async fn mcp_reload_rpc(&self) -> Result<McpListResult> {
        self.mcp_handle()
            .reload()
            .await
            .map_err(KernelError::config)
    }
}

#[cfg(not(feature = "mcp"))]
impl Kernel {
    pub async fn mcp_list_rpc(&self) -> Result<McpListResult> {
        Err(mcp_disabled_err())
    }

    pub async fn mcp_test_rpc(&self, _name: String) -> Result<McpServerTestReport> {
        Err(mcp_disabled_err())
    }

    pub async fn mcp_reconnect_rpc(&self, _name: Option<String>) -> Result<McpListResult> {
        Err(mcp_disabled_err())
    }

    pub async fn mcp_reload_rpc(&self) -> Result<McpListResult> {
        Err(mcp_disabled_err())
    }
}

#[cfg(not(feature = "mcp"))]
fn mcp_disabled_err() -> KernelError {
    KernelError::config("mcp feature disabled")
}

#[cfg(all(test, feature = "mcp"))]
#[path = "mcp_ops_test.rs"]
mod tests;

#[cfg(all(test, not(feature = "mcp")))]
#[path = "mcp_ops_disabled_test.rs"]
mod disabled_tests;
