//! MCP client 运行时与工具桥接。

mod config;
mod connection;
mod manager;
mod tool;

#[cfg(test)]
pub(crate) mod test_support;

pub use crate::wire::mcp::{
    McpListResult, McpServerState, McpServerSummary, McpServerTestReport, McpToolInfo,
};
pub use config::{McpServerConfig, McpTransportKind};
pub use manager::{McpManager, McpManagerConfig};
pub use tool::{mcp_tool_name, McpTool};
