//! 插件包内 `mcp.toml` 解析、`${VAR}`/`${EXT_DIR}` 展开与跨包合并。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use crate::permission::Level;
use crate::tools::ToolExposure;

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
    /// `${VAR}` 展开出的敏感值（不落 Debug/serde）。
    expanded_secrets: Vec<String>,
}

#[allow(clippy::missing_fields_in_debug)] // 刻意省略敏感字段
impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("has_command", &self.command.is_some())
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
        let mut out: Vec<String> = Vec::new();
        let mut push = |s: &str, min_len: usize| {
            if s.len() >= min_len {
                out.push(s.to_string());
            }
        };
        for value in self.env.values().chain(self.headers.values()) {
            push(value, 4);
            if let Some((_, token)) = value.split_once(char::is_whitespace) {
                push(token.trim(), 4);
            }
            if let Some((_, rhs)) = value.split_once('=') {
                push(rhs.trim(), 4);
            }
        }
        for value in &self.expanded_secrets {
            push(value, 4);
        }
        if let Some(url) = self
            .url
            .as_deref()
            .and_then(|u| reqwest::Url::parse(u).ok())
        {
            if let Some(password) = url.password() {
                push(password, 1);
            }
            for (_, value) in url.query_pairs() {
                push(value.as_ref(), 4);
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
                // Windows 环境键大小写不敏感，统一大写保证配置恒覆盖白名单。
                let key = if cfg!(windows) {
                    key.to_ascii_uppercase()
                } else {
                    (*key).to_string()
                };
                map.insert(OsString::from(key), val);
            }
        }
        for (key, val) in &self.env {
            let key = if cfg!(windows) {
                key.to_ascii_uppercase()
            } else {
                key.clone()
            };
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

pub(crate) fn is_active_cfg(global_enabled: bool, cfg: &McpServerConfig) -> bool {
    global_enabled && !cfg.disabled && cfg.config_error.is_none()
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
    #[serde(
        rename = "servers",
        alias = "mcp_servers",
        alias = "mcpServers",
        default
    )]
    servers: BTreeMap<String, toml::Value>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigSnapshot {
    /// 恒为 true；包级 `enabled = false` 已折叠进各 server 的 `disabled`。
    pub enabled: bool,
    pub servers: BTreeMap<String, McpServerConfig>,
    pub config_error: Option<String>,
}

/// 解析单个包内 `mcp.toml` 文本，返回短名 server 表。文件级 TOML 错误返回 Err 文本。
pub(crate) fn parse_mcp_toml_text(
    text: &str,
    ext_dir: &Path,
    source_label: &str,
) -> (BTreeMap<String, McpServerConfig>, Option<String>) {
    let raw: RawMcpFile = match toml::from_str(text) {
        Ok(raw) => raw,
        Err(e) => {
            let msg = redact_secrets(
                &format!(
                    "invalid MCP config {source_label}: {}",
                    sanitize_toml_error(text, &e)
                ),
                &[],
            );
            return (BTreeMap::new(), Some(msg));
        }
    };
    let mut servers = BTreeMap::new();
    for (name, tv) in raw.servers {
        let mut cfg = match serde_json::to_value(&tv) {
            Ok(val) => match serde_json::from_value::<RawServerConfig>(val.clone()) {
                Ok(raw_server) => resolve_server(&name, raw_server, ext_dir),
                Err(e) => placeholder_server_config(&name, &val, &e),
            },
            Err(e) => placeholder_server_config(&name, &Value::Null, &e),
        };
        if !raw.enabled {
            cfg.disabled = true;
        }
        servers.insert(name, cfg);
    }
    (servers, None)
}

/// 扫描 `<data_dir>/extensions/*/mcp.toml` 合并快照。目录即注册表，不依赖 `ext.lock`。
/// 单个包文件错误只跳过该包并汇总进 `config_error`，不影响其他包生效。
pub(crate) fn read_extensions_config(extensions_dir: &Path) -> ConfigSnapshot {
    let mut snapshot = ConfigSnapshot {
        enabled: true,
        servers: BTreeMap::new(),
        config_error: None,
    };
    let mut errors: Vec<String> = Vec::new();
    let rd = match std::fs::read_dir(extensions_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return snapshot,
        Err(e) => {
            snapshot.config_error = Some(format!(
                "read extensions dir {}: {e}",
                extensions_dir.display()
            ));
            return snapshot;
        }
    };
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd {
        match entry {
            Ok(entry) => {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                match std::fs::metadata(&path) {
                    Ok(md) if md.is_dir() => dirs.push((name, path)),
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(path = %path.display(), error = %e, "skipping unreadable extensions entry");
                    }
                }
            }
            Err(e) => errors.push(format!("readdir entry failed: {e}")),
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    for (dir_name, dir_path) in dirs {
        let label = format!("{dir_name}/{}", crate::extension::MCP_FILE_NAME);
        let mcp_path = dir_path.join(crate::extension::MCP_FILE_NAME);
        let md = match std::fs::metadata(&mcp_path) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                errors.push(format!("{label}: stat failed: {e}"));
                continue;
            }
        };
        if !md.is_file() {
            errors.push(format!("{label}: not a regular file"));
            continue;
        }
        if md.len() > 1024 * 1024 {
            errors.push(format!("{label}: exceeds 1 MiB"));
            continue;
        }
        let text = match std::fs::read_to_string(&mcp_path) {
            Ok(text) => text,
            Err(e) => {
                errors.push(format!("{label}: read failed: {e}"));
                continue;
            }
        };
        let ext_dir = std::fs::canonicalize(&dir_path).unwrap_or_else(|_| dir_path.clone());
        let (parsed, file_err) = parse_mcp_toml_text(&text, &ext_dir, &label);
        if let Some(err) = file_err {
            errors.push(err);
            continue;
        }
        if parsed.is_empty() {
            continue;
        }
        let plugin_desc = read_plugin_description(&dir_path);
        let single = parsed.len() == 1;
        for (short_name, mut cfg) in parsed {
            let global_name = if single {
                dir_name.clone()
            } else {
                format!("{dir_name}-{short_name}")
            };
            if snapshot.servers.contains_key(&global_name) {
                errors.push(format!(
                    "duplicate MCP server name '{global_name}' from {label}"
                ));
                continue;
            }
            cfg.name.clone_from(&global_name);
            if cfg.description.is_none() {
                if let Some(pd) = &plugin_desc {
                    cfg.description = Some(if single {
                        pd.clone()
                    } else {
                        format!("{pd}: {short_name}")
                    });
                }
            }
            snapshot.servers.insert(global_name, cfg);
        }
    }
    snapshot.config_error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    snapshot
}

fn read_plugin_description(dir_path: &Path) -> Option<String> {
    let path = dir_path.join(crate::extension::MANIFEST_FILE);
    let md = std::fs::metadata(&path).ok()?;
    if !md.is_file() || md.len() > 1024 * 1024 {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let val: toml::Value = toml::from_str(&raw).ok()?;
    val.get("ext")?
        .get("description")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 单 server 字段 JSON/TOML 类型错误时的不可连接占位配置。
fn placeholder_server_config(name: &str, val: &Value, err: &serde_json::Error) -> McpServerConfig {
    let transport = match val.get("type").and_then(Value::as_str) {
        Some("http" | "streamable_http" | "streamable-http") => McpTransportKind::Http,
        _ => McpTransportKind::Stdio,
    };
    let exposure = match val.get("exposure").and_then(Value::as_str) {
        Some("direct") => ToolExposure::Direct,
        Some("hidden") => ToolExposure::Hidden,
        _ => ToolExposure::Deferred,
    };
    let level = val
        .get("level")
        .and_then(Value::as_str)
        .and_then(|s| Level::from_str(s).ok())
        .unwrap_or(Level::Caution);
    let protocol = val
        .get("protocol")
        .and_then(Value::as_str)
        .filter(|p| {
            matches!(
                *p,
                "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05" | "2026-07-28"
            )
        })
        .unwrap_or(DEFAULT_PROTOCOL)
        .to_string();
    McpServerConfig {
        name: name.to_string(),
        transport,
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: None,
        url: None,
        headers: BTreeMap::new(),
        exposure,
        level,
        disabled: val
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        startup_timeout_secs: 30,
        call_timeout_secs: 60,
        total_timeout_secs: 300,
        idle_timeout_secs: 600,
        protocol,
        description: None,
        config_error: Some(redact_secrets(&sanitize_json_error(err), &[])),
        expanded_secrets: Vec::new(),
    }
}

fn resolve_server(name: &str, raw: RawServerConfig, ext_dir: &Path) -> McpServerConfig {
    let mut errors = Vec::new();
    if name.trim().is_empty() {
        errors.push("server name must not be blank".to_string());
    }
    let mut issues = ExpandIssues::default();
    let mut expanded = BTreeSet::new();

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

    let command = raw
        .command
        .map(|v| expand_vars(&v, ext_dir, &mut issues, &mut expanded));
    let args = raw
        .args
        .iter()
        .map(|v| expand_vars(v, ext_dir, &mut issues, &mut expanded))
        .collect::<Vec<_>>();
    let url = raw
        .url
        .map(|v| expand_vars(&v, ext_dir, &mut issues, &mut expanded));
    let mut env = BTreeMap::new();
    for (k, v) in &raw.env {
        env.insert(
            k.clone(),
            expand_vars(v, ext_dir, &mut issues, &mut expanded),
        );
    }
    let mut headers = BTreeMap::new();
    for (k, v) in &raw.headers {
        headers.insert(
            k.clone(),
            expand_vars(v, ext_dir, &mut issues, &mut expanded),
        );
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

    let cwd = raw
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|raw_cwd| {
            let expanded_cwd = expand_vars(raw_cwd, ext_dir, &mut issues, &mut expanded);
            let p = PathBuf::from(&expanded_cwd);
            let full = if p.is_absolute() { p } else { ext_dir.join(p) };
            match std::fs::canonicalize(&full) {
                Ok(canon) => Some(canon),
                Err(e) => {
                    errors.push(format!("cannot resolve cwd '{}': {e}", full.display()));
                    None
                }
            }
        });

    if issues.bad_placeholder {
        errors.push("invalid empty environment placeholder '${}'".to_string());
    }
    if !issues.missing.is_empty() {
        let names = issues.missing.into_iter().collect::<Vec<_>>().join(", ");
        errors.push(format!("missing environment variable(s): {names}"));
    }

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

    let startup_timeout_secs = raw.startup_timeout_secs.unwrap_or(30).clamp(1, 120);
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
        expanded_secrets: expanded.into_iter().collect(),
    }
}

#[derive(Default)]
struct ExpandIssues {
    missing: BTreeSet<String>,
    bad_placeholder: bool,
}

fn expand_vars(
    input: &str,
    ext_dir: &Path,
    issues: &mut ExpandIssues,
    expanded: &mut BTreeSet<String>,
) -> String {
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
        } else if name == "EXT_DIR" {
            out.push_str(&ext_dir.to_string_lossy());
        } else {
            match std::env::var(name) {
                Ok(value) => {
                    if value.len() >= 4 {
                        expanded.insert(value.clone());
                    }
                    out.push_str(&value);
                }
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

static BEARER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)Bearer\s+[A-Za-z0-9._~+/=-]+").expect("static bearer regex")
});
static URL_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"https?://[^\s)"'<>]+"#).expect("static url regex"));

pub(crate) fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut sorted: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    sorted.dedup();

    let mut out = text.to_string();
    for secret in sorted {
        out = out.replace(secret, "***");
    }
    out = BEARER_RE.replace_all(&out, "Bearer ***").into_owned();
    redact_urls(&out)
}

fn redact_urls(text: &str) -> String {
    URL_RE
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let token = &caps[0];
            match reqwest::Url::parse(token) {
                Ok(mut url) => {
                    let _ = url.set_password(None);
                    url.set_query(None);
                    url.set_fragment(None);
                    url.to_string()
                }
                Err(_) => {
                    let cut = token.find(['?', '#']).unwrap_or(token.len());
                    token[..cut].to_string()
                }
            }
        })
        .into_owned()
}

/// 替换 `"..."`/`'...'`/反引号片段内容，处理反斜杠转义防止 `\"` 后残余泄漏。
fn redact_quoted_literals(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            out.push(quote);
            let mut escaped = false;
            let mut closed = false;
            for inner in chars.by_ref() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if inner == '\\' {
                    escaped = true;
                    continue;
                }
                if inner == quote {
                    closed = true;
                    break;
                }
            }
            out.push_str("***");
            out.push(quote);
            if !closed {
                break;
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn sanitize_error_message(msg: &str) -> String {
    let raw = msg.split_once(" at line ").map_or(msg, |(head, _)| head);
    let cleaned = if let Some((before, expected)) = raw.split_once(", expected") {
        format!("{}, expected{}", redact_quoted_literals(before), expected)
    } else {
        redact_quoted_literals(raw)
    };
    cleaned.replace(['\r', '\n'], " ")
}

pub(crate) fn sanitize_json_error(e: &serde_json::Error) -> String {
    format!(
        "{} at line {} column {}",
        sanitize_error_message(&e.to_string()),
        e.line(),
        e.column()
    )
}

/// toml 错误 Display 带源码行片段，只用 message 与 span 位置。
pub(crate) fn sanitize_toml_error(text: &str, e: &toml::de::Error) -> String {
    let (line, column) = e.span().map_or((1, 1), |span| {
        let mut idx = span.start.min(text.len());
        while idx > 0 && !text.is_char_boundary(idx) {
            idx -= 1;
        }
        let prefix = &text[..idx];
        let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
        let column = prefix.rsplit_once('\n').map_or_else(
            || prefix.chars().count() + 1,
            |(_, tail)| tail.chars().count() + 1,
        );
        (line, column)
    });
    format!(
        "{} at line {} column {}",
        sanitize_error_message(e.message()),
        line,
        column
    )
}

pub(crate) fn short_hash8(input: &str) -> String {
    let hex = blake3::hash(input.as_bytes()).to_hex().to_string();
    hex[..8].to_string()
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

pub(crate) const MAX_NS_SEG_LEN: usize = 32;

/// 命名空间前缀（不含尾随 `__`），`namespace_name` 与 `mcp_tool_name` 共用同一来源。
pub(crate) fn server_ns_prefix(server_name: &str) -> String {
    let seg = sanitize_segment(server_name);
    if !seg.is_empty() && seg == server_name && !seg.contains("__") && seg.len() <= MAX_NS_SEG_LEN {
        format!("mcp__{seg}")
    } else {
        let base = if seg.is_empty() {
            "_".to_string()
        } else {
            seg.chars().take(MAX_NS_SEG_LEN).collect()
        };
        format!("mcp__{base}_{}", short_hash8(server_name))
    }
}

pub(crate) fn namespace_name(server_name: &str) -> String {
    server_ns_prefix(server_name)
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
