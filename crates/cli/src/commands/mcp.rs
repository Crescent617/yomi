//! `yomi mcp` — 插件 MCP server 的列表、添加、探测、重连与热加载。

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
    /// Create and install a minimal extension wrapping one MCP server
    ///
    /// Custom HTTP headers (e.g. Authorization) have no flag: after install, add [servers.main.headers]
    /// to <data_dir>/extensions/<name>/mcp.toml and run `yomi mcp reload`.
    Add {
        /// Extension and server name ([a-z][a-z0-9-], <=32); tool namespace is mcp__<name>
        name: String,
        /// Server summary for extension list and prompt namespace list (defaults to "MCP server <name>")
        #[arg(long)]
        description: Option<String>,
        /// Streamable HTTP MCP URL (omit to pass a stdio command after `--`)
        #[arg(long, conflicts_with = "command")]
        url: Option<String>,
        /// Stdio env entry KEY=VALUE (repeatable)
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Stdio command and args (after `--`)
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Probe one MCP server with an independent temporary connection
    Test {
        /// Server name (see `yomi mcp list`)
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
    /// Rescan extension mcp.toml files and hot-apply diffs
    Reload {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(args: McpArgs) -> Result<()> {
    match args.command {
        McpCommands::List { json } => {
            let kernel = crate::daemon::connect_strict().await?;
            let result = kernel
                .mcp_list()
                .await
                .context("Failed to list MCP servers")?;
            print_list(&result, json)?;
            Ok(())
        }
        McpCommands::Test { name, json } => {
            let kernel = crate::daemon::connect_strict().await?;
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
            let kernel = crate::daemon::connect_strict().await?;
            let target = if all { None } else { name };
            let result = kernel
                .mcp_reconnect(target)
                .await
                .context("MCP reconnect failed")?;
            print_list(&result, false)?;
            Ok(())
        }
        McpCommands::Reload { json } => {
            let kernel = crate::daemon::connect_strict().await?;
            let result = kernel.mcp_reload().await.context("MCP reload failed")?;
            print_list(&result, json)?;
            ensure_reload_ok(&result)
        }
        McpCommands::Add {
            name,
            description,
            url,
            env,
            command,
        } => {
            let (ext_toml, mcp_toml) = build_mcp_add_tomls(
                &name,
                description.as_deref(),
                url.as_deref(),
                &env,
                &command,
            )?;
            let tmp = tempfile::tempdir().context("create temp package dir")?;
            std::fs::write(tmp.path().join("ext.toml"), ext_toml)?;
            std::fs::write(tmp.path().join("mcp.toml"), mcp_toml)?;
            crate::commands::extension::install(
                &args.global,
                tmp.path().to_string_lossy().into_owned(),
            )
            .await?;
            println!("MCP tools default to deferred. Inspect: yomi mcp list; remove: yomi extension remove {name}");
            Ok(())
        }
    }
}

fn build_mcp_add_tomls(
    name: &str,
    description: Option<&str>,
    url: Option<&str>,
    env: &[String],
    command: &[String],
) -> Result<(String, String)> {
    if name.is_empty()
        || !name.starts_with(|c: char| c.is_ascii_lowercase())
        || name.len() > 32
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        anyhow::bail!("name must match [a-z][a-z0-9-] and be <=32 chars");
    }
    if url.is_some() != command.is_empty() {
        anyhow::bail!("specify either --url <URL> or a stdio command after `--`");
    }
    if url.is_some() && !env.is_empty() {
        anyhow::bail!("--env is only valid with a stdio command");
    }
    let desc = match description.map(str::trim).filter(|s| !s.is_empty()) {
        Some(d) => d.to_string(),
        None if description.is_some() => anyhow::bail!("--description must not be blank"),
        None => format!("MCP server {name}"),
    };

    let mut ext = toml::Table::new();
    let mut ext_meta = toml::Table::new();
    ext_meta.insert("name".into(), toml::Value::String(name.to_string()));
    ext_meta.insert("version".into(), toml::Value::String("0.1.0".into()));
    ext_meta.insert("description".into(), toml::Value::String(desc));
    ext.insert("ext".into(), toml::Value::Table(ext_meta));

    let mut server = toml::Table::new();
    if let Some(u) = url {
        let u = u.trim();
        if !u.starts_with("http://") && !u.starts_with("https://") {
            anyhow::bail!("--url must start with http:// or https://");
        }
        server.insert("type".into(), toml::Value::String("http".into()));
        server.insert("url".into(), toml::Value::String(u.to_string()));
    } else {
        if command[0].trim().is_empty() {
            anyhow::bail!("stdio command must not be blank");
        }
        server.insert("command".into(), toml::Value::String(command[0].clone()));
        server.insert(
            "args".into(),
            toml::Value::Array(
                command[1..]
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
        if !env.is_empty() {
            let mut env_table = toml::Table::new();
            for entry in env {
                let Some((k, v)) = entry.split_once('=') else {
                    anyhow::bail!("--env expects KEY=VALUE, got '{entry}'");
                };
                if k.is_empty() {
                    anyhow::bail!("--env key must not be empty");
                }
                env_table.insert(k.to_string(), toml::Value::String(v.to_string()));
            }
            server.insert("env".into(), toml::Value::Table(env_table));
        }
    }
    let mut servers = toml::Table::new();
    servers.insert("main".into(), toml::Value::Table(server));
    let mut root = toml::Table::new();
    root.insert("servers".into(), toml::Value::Table(servers));

    Ok((
        toml::to_string_pretty(&toml::Value::Table(ext))?,
        toml::to_string_pretty(&toml::Value::Table(root))?,
    ))
}

pub(crate) fn ensure_reload_ok(result: &McpListResult) -> Result<()> {
    if result.config_error.is_some() {
        anyhow::bail!("MCP configuration has errors (see config_error above)");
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
    let _ = writeln!(out, "MCP dir: {}", result.path);
    if let Some(err) = &result.config_error {
        let _ = writeln!(out, "Config error: {err}");
    }
    if result.servers.is_empty() {
        out.push_str("No MCP servers. Add with: yomi mcp add <name> -- <cmd> (or put mcp.toml in an extension package)\n");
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
