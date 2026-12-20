//! MCP client 运行时与工具桥接。

mod config;
mod connection;
mod manager;
mod tool;

#[cfg(test)]
pub(crate) mod test_support;

pub(crate) use manager::McpManager;
pub(crate) use manager::{
    MCP_EXT_CHANGE_SERVER_WORST_SECS, MCP_RECONNECT_SERVER_WORST_SECS,
    MCP_RELOAD_SERVER_WORST_SECS, MCP_TEST_SERVER_WORST_SECS,
};
