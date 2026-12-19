//! `mcp.json` 读取、`${VAR}` 展开与单 server 校验。

use crate::permission::Level;
use crate::tools::ToolExposure;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::str::FromStr;

const DEFAULT_PROTOCOL: &str = "2025-11-25";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    Http,
}

impl McpTransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

impl std::fmt::Display for McpTransportKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 解析后的单 server 配置（含展开后的值与配置错误）。
#[derive(Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpTransportKind,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub exposure: ToolExposure,
    pub level: Level,
    pub disabled: bool,
    pub startup_timeout_secs: u64,
    pub call_timeout_secs: u64,
    pub total_timeout_secs: u64,
    pub idle_timeout_secs: u64,
    pub protocol: String,
    pub description: Option<String>,
    pub config_error: Option<String>,
}

#[allow(clippy::missing_fields_in_debug)] // 刻意省略敏感字段
impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args_len", &self.args.len())
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("cwd", &self.cwd)
            .field("has_url", &self.url.is_some())
            .field("header_keys", &self.headers.keys().collect::<Vec<_>>())
            .field("exposure", &self.exposure)
            .field("level", &self.level)
            .field("disabled", &self.disabled)
            .field("startup_timeout_secs", &self.startup_timeout_secs)
            .field("call_timeout_secs", &self.call_timeout_secs)
            .field("total_timeout_secs", &self.total_timeout_secs)
            .field("idle_timeout_secs", &self.idle_timeout_secs)
            .field("protocol", &self.protocol)
            .field("config_error", &self.config_error)
            .finish()
    }
}

impl McpServerConfig {
    pub(crate) fn secrets(&self) -> Vec<String> {
        let mut out = Vec::new();
        for value in self.env.values().chain(self.headers.values()) {
            if value.len() >= 4 {
                out.push(value.clone());
            }
            if let Some((scheme, token)) = value.split_once(' ') {
                if scheme.eq_ignore_ascii_case("bearer") && token.len() >= 4 {
                    out.push(token.to_string());
                }
            }
        }
        out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        out.dedup();
        out
    }

    pub(crate) fn child_env_map(&self) -> BTreeMap<OsString, OsString> {
        let mut map = BTreeMap::new();
        let extra: &[&str] = if cfg!(windows) {
            WINDOWS_ENV_WHITELIST
        } else {
            &[]
        };
        for key in UNIX_ENV_WHITELIST.iter().chain(extra.iter()) {
            if let Some(val) = std::env::var_os(key) {
                map.insert(OsString::from(key), val);
            }
        }
        for (key, val) in &self.env {
            map.insert(OsString::from(key), OsString::from(val));
        }
        map
    }

    pub(crate) fn startup_cwd(&self, default_cwd: &Path) -> PathBuf {
        self.cwd
            .clone()
            .unwrap_or_else(|| default_cwd.to_path_buf())
    }
}

const UNIX_ENV_WHITELIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

const WINDOWS_ENV_WHITELIST: &[&str] = &[
    "SYSTEMROOT",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMDATA",
];

#[derive(Debug, Deserialize)]
struct RawMcpFile {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(rename = "mcpServers", alias = "mcp_servers", default)]
    servers: BTreeMap<String, RawServerConfig>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize)]
struct RawServerConfig {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    exposure: Option<String>,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    startup_timeout_secs: Option<u64>,
    #[serde(default)]
    call_timeout_secs: Option<u64>,
    #[serde(default)]
    total_timeout_secs: Option<u64>,
    #[serde(default)]
    idle_timeout_secs: Option<u64>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ConfigSnapshot {
    pub enabled: bool,
    pub servers: BTreeMap<String, McpServerConfig>,
    pub config_error: Option<String>,
}

impl ConfigSnapshot {
    pub(crate) fn error_fallback(error: String) -> Self {
        Self {
            enabled: false,
            servers: BTreeMap::new(),
            config_error: Some(error),
        }
    }
}

pub(crate) fn read_config_file(path: &Path, default_cwd: &Path) -> Result<ConfigSnapshot, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConfigSnapshot {
                enabled: true,
                ..ConfigSnapshot::default()
            });
        }
        Err(e) => {
            return Err(format!("failed to read {}: {e}", path.display()));
        }
    };
    let raw: RawMcpFile = serde_json::from_str(&text)
        .map_err(|e| format!("invalid MCP config {}: {e}", path.display()))?;
    let mut servers = BTreeMap::new();
    for (name, raw_server) in raw.servers {
        let cfg = resolve_server(&name, raw_server, default_cwd);
        servers.insert(name, cfg);
    }
    Ok(ConfigSnapshot {
        enabled: raw.enabled,
        servers,
        config_error: None,
    })
}

fn resolve_server(name: &str, raw: RawServerConfig, default_cwd: &Path) -> McpServerConfig {
    let mut errors = Vec::new();
    let mut issues = ExpandIssues::default();

    let transport = match raw.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if raw.command.is_some() {
                McpTransportKind::Stdio
            } else if raw.url.is_some() {
                McpTransportKind::Http
            } else {
                errors.push("server must specify command or url".to_string());
                McpTransportKind::Stdio
            }
        }
        Some("stdio") => McpTransportKind::Stdio,
        Some("http" | "streamable_http" | "streamable-http") => McpTransportKind::Http,
        Some(other) => {
            errors.push(format!("unsupported transport type '{other}'"));
            if raw.command.is_some() {
                McpTransportKind::Stdio
            } else {
                McpTransportKind::Http
            }
        }
    };

    let command = raw.command.map(|v| expand_vars(&v, &mut issues));
    let args = raw
        .args
        .iter()
        .map(|v| expand_vars(v, &mut issues))
        .collect::<Vec<_>>();
    let url = raw.url.map(|v| expand_vars(&v, &mut issues));
    let mut env = BTreeMap::new();
    for (k, v) in &raw.env {
        env.insert(k.clone(), expand_vars(v, &mut issues));
    }
    let mut headers = BTreeMap::new();
    for (k, v) in &raw.headers {
        headers.insert(k.clone(), expand_vars(v, &mut issues));
    }

    match transport {
        McpTransportKind::Stdio => {
            if command.as_deref().is_none_or(|c| c.trim().is_empty()) {
                errors.push("stdio server requires non-empty command".to_string());
            }
        }
        McpTransportKind::Http => match url.as_deref() {
            Some(u) if u.starts_with("http://") || u.starts_with("https://") => {}
            _ => errors.push("http server url must start with http:// or https://".to_string()),
        },
    }

    if issues.bad_placeholder {
        errors.push("invalid empty environment placeholder '${}'".to_string());
    }
    if !issues.missing.is_empty() {
        let names = issues.missing.into_iter().collect::<Vec<_>>().join(", ");
        errors.push(format!("missing environment variable(s): {names}"));
    }

    let cwd = raw
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|raw_cwd| {
            let p = PathBuf::from(raw_cwd);
            let full = if p.is_absolute() {
                p
            } else {
                default_cwd.join(p)
            };
            match std::fs::canonicalize(&full) {
                Ok(canon) => Some(canon),
                Err(e) => {
                    errors.push(format!("cannot resolve cwd '{}': {e}", full.display()));
                    None
                }
            }
        });

    let exposure = match raw.exposure.as_deref() {
        None | Some("deferred") => ToolExposure::Deferred,
        Some("direct") => ToolExposure::Direct,
        Some("hidden") => ToolExposure::Hidden,
        Some(other) => {
            errors.push(format!("invalid exposure '{other}'"));
            ToolExposure::Deferred
        }
    };
    let level = match raw.level.as_deref() {
        None => Level::Caution,
        Some(s) => Level::from_str(s).unwrap_or_else(|_| {
            errors.push(format!("invalid level '{s}'"));
            Level::Caution
        }),
    };
    let protocol = raw.protocol.unwrap_or_else(|| DEFAULT_PROTOCOL.to_string());
    if !matches!(
        protocol.as_str(),
        "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05" | "2026-07-28"
    ) {
        errors.push(format!("unsupported protocol '{protocol}'"));
    }

    let startup_timeout_secs = raw.startup_timeout_secs.unwrap_or(30).max(1);
    let call_timeout_secs = raw.call_timeout_secs.unwrap_or(60).max(1);
    let total_timeout_secs = raw
        .total_timeout_secs
        .unwrap_or_else(|| call_timeout_secs.saturating_mul(4).max(300))
        .max(1);

    McpServerConfig {
        name: name.to_string(),
        transport,
        command,
        args,
        env,
        cwd,
        url,
        headers,
        exposure,
        level,
        disabled: raw.disabled,
        startup_timeout_secs,
        call_timeout_secs,
        total_timeout_secs,
        idle_timeout_secs: raw.idle_timeout_secs.unwrap_or(600),
        protocol,
        description: raw.description.filter(|d| !d.trim().is_empty()),
        config_error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        },
    }
}

#[derive(Default)]
struct ExpandIssues {
    missing: BTreeSet<String>,
    bad_placeholder: bool,
}

fn expand_vars(input: &str, issues: &mut ExpandIssues) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        if name.is_empty() {
            issues.bad_placeholder = true;
        } else {
            match std::env::var(name) {
                Ok(value) => out.push_str(&value),
                Err(_) => {
                    issues.missing.insert(name.to_string());
                }
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

pub(crate) fn sanitize_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn namespace_name(server_name: &str) -> String {
    format!("mcp__{}", sanitize_segment(server_name))
}

pub(crate) fn summary_text(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(max_chars)
        .collect::<String>();
    line
}

#[cfg(test)]
#[path = "config_test.rs"]
mod tests;
