//! `yomi mcp` — MCP server 列表、探测、重连与热加载。

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kernel::client::KernelApi;
use kernel::tools::ToolExposure;
use kernel::wire::mcp::{McpListResult, McpServerTestReport};

use crate::args::GlobalArgs;

#[derive(Parser)]
pub struct McpArgs {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: McpCommands,
}

#[derive(Subcommand)]
pub enum McpCommands {
    /// List configured MCP servers and their current state
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Probe one MCP server with an independent temporary connection
    Test {
        /// Server name in mcp.toml
        name: String,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Reconnect one MCP server or all enabled servers
    Reconnect {
        /// Server name to reconnect (omit with --all to reconnect all)
        #[arg(required_unless_present = "all")]
        name: Option<String>,
        /// Reconnect all enabled servers
        #[arg(long, conflicts_with = "name")]
        all: bool,
    },
    /// Reload mcp.toml from disk with diff-based hot apply
    Reload {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(args: McpArgs) -> Result<()> {
    let kernel = crate::daemon::connect_strict().await?;
    match args.command {
        McpCommands::List { json } => {
            let result = kernel
                .mcp_list()
                .await
                .context("Failed to list MCP servers")?;
            print_list(&result, json)?;
            Ok(())
        }
        McpCommands::Test { name, json } => {
            let report = kernel
                .mcp_test(name)
                .await
                .context("MCP test request failed")?;
            print_test(&report, json)?;
            if !report.ok {
                anyhow::bail!("MCP test failed for server '{}'", report.server_name);
            }
            Ok(())
        }
        McpCommands::Reconnect { name, all } => {
            let target = if all { None } else { name };
            let result = kernel
                .mcp_reconnect(target)
                .await
                .context("MCP reconnect failed")?;
            print_list(&result, false)?;
            Ok(())
        }
        McpCommands::Reload { json } => {
            let result = kernel.mcp_reload().await.context("MCP reload failed")?;
            print_list(&result, json)?;
            ensure_reload_ok(&result)
        }
    }
}

pub(crate) fn ensure_reload_ok(result: &McpListResult) -> Result<()> {
    if result.config_error.is_some() {
        anyhow::bail!("MCP configuration error; previous configuration kept");
    }
    Ok(())
}

fn print_list(result: &McpListResult, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(result)?);
    } else {
        print!("{}", render_list_text(result));
    }
    Ok(())
}

fn print_test(report: &McpServerTestReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        print!("{}", render_test_text(report));
    }
    Ok(())
}

pub(crate) fn render_list_text(result: &McpListResult) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "MCP config: {} (enabled: {})",
        result.path, result.enabled
    );
    if let Some(err) = &result.config_error {
        let _ = writeln!(out, "Config error: {err}");
    }
    if result.servers.is_empty() {
        out.push_str("No MCP servers configured.\n");
        let _ = writeln!(
            out,
            "Add entries under [servers.<name>] in {}.",
            result.path
        );
        return out;
    }

    for s in &result.servers {
        let _ = write!(
            out,
            "{}  {}  state={}  exposure={}  level={}  tools={}",
            s.name,
            s.transport,
            s.state.as_str(),
            exposure_label(s.exposure),
            s.level.as_str(),
            s.tool_count
        );
        if s.skipped_tool_count > 0 {
            let _ = write!(out, "  skipped={}", s.skipped_tool_count);
        }
        out.push('\n');
        if let Some(err) = &s.error {
            let _ = writeln!(out, "  error: {err}");
        }
    }
    out
}

pub(crate) fn render_test_text(report: &McpServerTestReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Server: {}\nStatus: {}",
        report.server_name,
        if report.ok { "ok" } else { "failed" }
    );
    if let Some(info) = &report.server_info {
        let _ = writeln!(out, "Server info: {info}");
    }
    if let Some(version) = &report.protocol_version {
        let _ = writeln!(out, "Protocol: {version}");
    }
    let _ = writeln!(
        out,
        "Tools: {} (skipped {})\nLatency: {} ms",
        report.tool_count,
        report.skipped_tools.len(),
        report.latency_ms
    );
    for tool in &report.tools {
        if tool.tool_name == tool.name {
            let _ = writeln!(out, "  - {}", tool.tool_name);
        } else {
            let _ = writeln!(out, "  - {} ({})", tool.tool_name, tool.name);
        }
    }
    if let Some(err) = &report.error {
        let _ = writeln!(out, "Error: {err}");
    }
    if let Some(tail) = &report.stderr_tail {
        if !tail.trim().is_empty() {
            let _ = writeln!(out, "Stderr (tail):\n{tail}");
        }
    }
    out
}

fn exposure_label(exposure: ToolExposure) -> &'static str {
    match exposure {
        ToolExposure::Direct => "direct",
        ToolExposure::Deferred => "deferred",
        ToolExposure::Hidden => "hidden",
    }
}

#[cfg(test)]
#[path = "mcp_test.rs"]
mod tests;
