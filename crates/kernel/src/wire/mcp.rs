//! MCP RPC 共享 DTO（不随 `mcp` feature 门控）。

use crate::permission::Level;
use crate::tools::ToolExposure;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerState {
    Connecting,
    Ready,
    Error,
    Disabled,
    Closed,
}

impl McpServerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::Error => "error",
            Self::Disabled => "disabled",
            Self::Closed => "closed",
        }
    }
}

impl std::fmt::Display for McpServerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpServerSummary {
    pub name: String,
    pub namespace: String,
    pub description: String,
    pub exposure: ToolExposure,
    pub level: Level,
    pub state: McpServerState,
    pub tool_count: usize,
    pub skipped_tool_count: usize,
    pub error: Option<String>,
    pub transport: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpToolInfo {
    /// 原始 MCP 工具名。
    pub name: String,
    /// yomi 侧工具名。
    pub tool_name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpServerTestReport {
    pub ok: bool,
    pub server_name: String,
    pub server_info: Option<String>,
    pub protocol_version: Option<String>,
    pub latency_ms: u64,
    pub tool_count: usize,
    pub tools: Vec<McpToolInfo>,
    pub skipped_tools: Vec<String>,
    pub error: Option<String>,
    pub stderr_tail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpListResult {
    pub enabled: bool,
    pub path: String,
    pub servers: Vec<McpServerSummary>,
    pub config_error: Option<String>,
    pub has_deferred: bool,
}
