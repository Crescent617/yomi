use super::render_test_text;
use super::{ensure_reload_ok, render_list_text};
use crate::Args;
use clap::Parser;
use kernel::permission::Level;
use kernel::tools::ToolExposure;
use kernel::wire::mcp::{
    McpListResult, McpServerState, McpServerSummary, McpServerTestReport, McpToolInfo,
};

fn sample_list() -> McpListResult {
    McpListResult {
        enabled: true,
        path: "/tmp/example/mcp.toml".to_string(),
        servers: vec![
            McpServerSummary {
                name: "fs".to_string(),
                namespace: "mcp__fs".to_string(),
                description: "files".to_string(),
                exposure: ToolExposure::Deferred,
                level: Level::Caution,
                state: McpServerState::Ready,
                tool_count: 2,
                skipped_tool_count: 1,
                error: None,
                transport: "stdio".to_string(),
            },
            McpServerSummary {
                name: "broken".to_string(),
                namespace: "mcp__broken".to_string(),
                description: String::new(),
                exposure: ToolExposure::Direct,
                level: Level::Dangerous,
                state: McpServerState::Error,
                tool_count: 0,
                skipped_tool_count: 0,
                error: Some("missing environment variable(s): DEMO_TOKEN".to_string()),
                transport: "http".to_string(),
            },
        ],
        config_error: Some("previous parse warning".to_string()),
    }
}

#[test]
fn list_render_handles_empty_and_populated_states() {
    let empty = McpListResult {
        enabled: true,
        path: "/tmp/example/mcp.toml".to_string(),
        servers: Vec::new(),
        config_error: None,
    };
    let text = render_list_text(&empty);
    assert!(text.contains("No MCP servers configured"));
    assert!(text.contains("/tmp/example/mcp.toml"));

    let full = sample_list();
    let text = render_list_text(&full);
    assert!(text.contains("fs  stdio  state=ready  exposure=deferred"));
    assert!(text.contains("tools=2  skipped=1"));
    assert!(text.contains("state=error  exposure=direct"));
    assert!(text.contains("missing environment variable(s): DEMO_TOKEN"));
    assert!(text.contains("Config error: previous parse warning"));
}

#[test]
fn test_render_shows_tool_names_and_diagnostics() {
    let report = McpServerTestReport {
        ok: false,
        server_name: "fs".to_string(),
        server_info: Some("mock 1.0".to_string()),
        protocol_version: Some("2025-11-25".to_string()),
        latency_ms: 42,
        tool_count: 2,
        tools: vec![
            McpToolInfo {
                name: "echo".to_string(),
                tool_name: "mcp__fs__echo".to_string(),
                description: "echo".to_string(),
            },
            McpToolInfo {
                name: "same".to_string(),
                tool_name: "same".to_string(),
                description: "same".to_string(),
            },
        ],
        skipped_tools: vec!["bad$".to_string()],
        error: Some("timeout".to_string()),
        stderr_tail: Some("last line".to_string()),
    };
    let text = render_test_text(&report);
    assert!(text.contains("Status: failed"));
    assert!(text.contains("- mcp__fs__echo (echo)"));
    assert!(text.contains("- same\n"));
    assert!(text.contains("Error: timeout"));
    assert!(text.contains("Stderr (tail):\nlast line"));
}

#[test]
fn mcp_cli_arg_parsing_enforces_reconnect_target() {
    let parse = |argv: &[&str]| Args::try_parse_from(argv.iter().copied());

    assert!(parse(&["yomi", "mcp", "list", "--json"]).is_ok());
    assert!(parse(&["yomi", "mcp", "test", "fs"]).is_ok());
    assert!(parse(&["yomi", "mcp", "reload"]).is_ok());
    assert!(parse(&["yomi", "mcp", "reconnect"]).is_err());
    assert!(parse(&["yomi", "mcp", "reconnect", "fs", "--all"]).is_err());
    assert!(parse(&["yomi", "mcp", "reconnect", "--all"]).is_ok());
    assert!(parse(&["yomi", "mcp", "reconnect", "fs"]).is_ok());

    // Clap 接受 " " 作为位置参数（形状合法），语义空白校验由 manager 单点拒绝。
    let parsed = parse(&["yomi", "mcp", "reconnect", " "]).unwrap();
    match parsed.command {
        Some(crate::Commands::Mcp(mcp)) => match mcp.command {
            super::McpCommands::Reconnect { name, all } => {
                assert!(!all);
                assert_eq!(name.as_deref(), Some(" "));
            }
            _ => panic!("expected reconnect subcommand"),
        },
        _ => panic!("expected mcp command"),
    }
}

#[test]
fn reload_gate_errors_on_config_error_while_json_stays_clean() {
    let bad = sample_list();
    let rendered = render_list_text(&bad);
    assert!(rendered.contains("Config error: previous parse warning"));
    assert!(ensure_reload_ok(&bad).is_err());

    let clean = McpListResult {
        config_error: None,
        ..bad
    };
    assert!(ensure_reload_ok(&clean).is_ok());
    let json = serde_json::to_string(&clean).unwrap();
    let back: McpListResult = serde_json::from_str(&json).unwrap();
    assert!(back.config_error.is_none());
    assert_eq!(back.path, "/tmp/example/mcp.toml");
}
