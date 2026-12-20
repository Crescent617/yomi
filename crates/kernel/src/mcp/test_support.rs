//! 测试共享工具：内嵌 Python MCP stdio server、PID 与临时配置辅助。

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::config::{redact_secrets, ConfigSnapshot};
use super::manager::McpManagerConfig;
use super::McpManager;
use crate::tools::{Tool, ToolCatalog, ToolExecCtx};
use crate::types::ToolOutput;

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(1);
static INIT_SENTINEL_ENV: Once = Once::new();

pub(crate) fn unique_env_name(prefix: &str) -> String {
    let n = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("YOMI_MCP_TEST_{prefix}_{}_{n}", std::process::id())
}

pub(crate) fn ensure_sentinel_secret_env() {
    INIT_SENTINEL_ENV.call_once(|| {
        std::env::set_var(
            "MOCK_SECRET_SHOULD_NOT_LEAK",
            "sentinel-secret-should-never-leak-12345",
        );
        std::env::set_var("YOMI_MCP_SENTINEL_PARENT", "sentinel-yomi-env-67890");
    });
}

pub(crate) fn redact_with(text: &str, secrets: &[&str]) -> String {
    let owned: Vec<String> = secrets.iter().map(|s| s.to_string()).collect();
    redact_secrets(text, &owned)
}

pub(crate) fn python3_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::process::Command::new("python3")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

pub(crate) const MOCK_SERVER_PY: &str = include_str!("test_support/mock_server.py");

pub(crate) fn write_mock_script(dir: &Path) -> PathBuf {
    let path = dir.join("mock_server.py");
    std::fs::write(&path, MOCK_SERVER_PY).expect("write mock python script");
    path
}

pub(crate) fn merge_object(base: &mut Value, overlay: Value) {
    if let (Some(b), Value::Object(o)) = (base.as_object_mut(), overlay) {
        for (k, v) in o {
            b.insert(k, v);
        }
    }
}

pub(crate) fn mock_stdio_entry(script: &Path, extra: Value) -> Value {
    let mut base = json!({
        "command": "python3",
        "args": [script.to_string_lossy().to_string()],
        "startup_timeout_secs": 10,
        "call_timeout_secs": 5,
        "idle_timeout_secs": 600,
    });
    merge_object(&mut base, extra);
    base
}

#[derive(Serialize)]
struct McpTomlDoc {
    enabled: bool,
    servers: BTreeMap<String, toml::Value>,
}

fn strip_json_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            for v in map.values_mut() {
                strip_json_nulls(v);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                strip_json_nulls(v);
            }
        }
        _ => {}
    }
}

pub(crate) fn extensions_dir_of(path: &Path) -> PathBuf {
    if path.file_name().is_some_and(|n| n == "extensions") {
        path.to_path_buf()
    } else {
        path.join("extensions")
    }
}

pub(crate) fn plugin_mcp_path(base: &Path, ext_dir_name: &str) -> PathBuf {
    extensions_dir_of(base).join(ext_dir_name).join("mcp.toml")
}

pub(crate) fn write_plugin_mcp_text(base: &Path, ext_dir_name: &str, text: &str) -> PathBuf {
    let path = plugin_mcp_path(base, ext_dir_name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create plugin dir");
    }
    std::fs::write(&path, text).expect("write plugin mcp.toml");
    path
}

/// 写入单个插件的 `mcp.toml`（不动其他插件目录）。`servers` 为 `<短名>: <配置>` 表。
pub(crate) fn write_plugin_mcp(base: &Path, ext_dir_name: &str, servers: &Value) -> PathBuf {
    let obj = servers.as_object().expect("servers map object");
    let mut map = BTreeMap::new();
    for (name, raw) in obj {
        let mut cleaned = raw.clone();
        strip_json_nulls(&mut cleaned);
        map.insert(
            name.clone(),
            toml::Value::try_from(&cleaned).expect("server toml"),
        );
    }
    let doc = McpTomlDoc {
        enabled: true,
        servers: map,
    };
    let text = toml::to_string_pretty(&doc).expect("serialize mcp.toml");
    write_plugin_mcp_text(base, ext_dir_name, &text)
}

fn extract_servers(value: &Value) -> (bool, BTreeMap<String, toml::Value>) {
    let enabled = value
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let servers_val = value
        .get("servers")
        .or_else(|| value.get("mcp_servers"))
        .or_else(|| value.get("mcpServers"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut servers = BTreeMap::new();
    if let Some(map) = servers_val.as_object() {
        for (name, raw) in map {
            let mut cleaned = raw.clone();
            strip_json_nulls(&mut cleaned);
            let tv = toml::Value::try_from(&cleaned).expect("server entry toml value");
            servers.insert(name.clone(), tv);
        }
    }
    (enabled, servers)
}

/// 全量重写测试 `extensions/`：每个短名 server 写进同名插件目录（全局名 = 目录名 = 短名）。
/// 参数可传 `data_dir` 或 `extensions` 目录，返回 `extensions` 目录路径。
pub(crate) fn write_mcp_toml(path: &Path, value: &Value) -> PathBuf {
    let ext_root = extensions_dir_of(path);
    if ext_root.exists() {
        std::fs::remove_dir_all(&ext_root).expect("reset test extensions dir");
    }
    std::fs::create_dir_all(&ext_root).expect("create extensions dir");
    let (enabled, servers) = extract_servers(value);
    for (name, tv) in &servers {
        let mut single = BTreeMap::new();
        single.insert(name.clone(), tv.clone());
        let doc = McpTomlDoc {
            enabled,
            servers: single,
        };
        let text = toml::to_string_pretty(&doc).expect("serialize mcp.toml");
        let p = ext_root.join(name).join("mcp.toml");
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("create plugin dir");
        }
        std::fs::write(&p, text).expect("write plugin mcp.toml");
    }
    ext_root
}

pub(crate) fn write_mcp_servers(path: &Path, servers: Value) -> PathBuf {
    let mut map = serde_json::Map::new();
    map.insert("enabled".to_string(), Value::Bool(true));
    map.insert("servers".to_string(), servers);
    write_mcp_toml(path, &Value::Object(map))
}

pub(crate) fn write_mcp_root(path: &Path, root: &Value) -> PathBuf {
    write_mcp_toml(path, root)
}

/// 测试辅助：读取合并快照（短名目录下全局名与短名一致）。
pub(crate) fn read_test_snapshot(config_like: &Path) -> ConfigSnapshot {
    super::config::read_extensions_config(&extensions_dir_of(config_like))
}

pub(crate) fn fast_manager_config(path: PathBuf) -> McpManagerConfig {
    McpManagerConfig {
        extensions_dir: extensions_dir_of(&path),
        idle_scan_interval: Duration::from_millis(500),
        auto_retry_delays: Vec::new(),
        connect_concurrency: 4,
        close_timeout: Duration::from_secs(3),
        list_changed_debounce: Duration::from_millis(60),
    }
}

pub(crate) fn find_tool(manager: &McpManager, name: &str) -> Option<Arc<dyn Tool>> {
    manager
        .catalog_tools()
        .into_iter()
        .find(|t| t.name() == name)
}

/// 测试同步辅助：轮询首轮 prewarm 批完成标记（初轮完成后置位，停机也置位）。
pub(crate) async fn wait_initial_catalog(mgr: &McpManager, timeout: Duration) -> bool {
    poll_until(timeout, || async {
        mgr.initial_batch_done.load(Ordering::Acquire)
    })
    .await
}

pub(crate) fn output_text(out: &ToolOutput) -> String {
    out.contents
        .iter()
        .filter_map(|b| b.as_text())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn test_exec_ctx(
    working_dir: &Path,
    cancel: Option<CancellationToken>,
) -> ToolExecCtx<'static> {
    ToolExecCtx::new(
        "mcp-test-call",
        working_dir.to_path_buf(),
        "mcp-test-session",
    )
    .with_cancel_token(cancel)
}

pub(crate) fn pid_is_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let output = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match output {
            Ok(out) if out.status.success() => {
                let stat = String::from_utf8_lossy(&out.stdout);
                let stat = stat.trim();
                !stat.is_empty() && !stat.starts_with('Z')
            }
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        let filter = format!("PID eq {pid}");
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match output {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                let needle = pid.to_string();
                text.lines().any(|line| {
                    line.split(',')
                        .nth(1)
                        .is_some_and(|f| f.trim_matches('"') == needle)
                })
            }
            _ => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

pub(crate) fn force_kill_pid(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[derive(Default)]
pub(crate) struct PidGuard {
    pub pids: Vec<u32>,
}

impl PidGuard {
    pub fn track(&mut self, pid: u32) {
        if pid != 0 && !self.pids.contains(&pid) {
            self.pids.push(pid);
        }
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        for &pid in &self.pids {
            if pid_is_running(pid) {
                force_kill_pid(pid);
            }
        }
    }
}

pub(crate) async fn read_pid_file(path: &Path, timeout: Duration) -> (u32, Option<u32>) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(pid) = v.get("pid").and_then(Value::as_u64) {
                    let gc = v
                        .get("grandchild")
                        .and_then(Value::as_u64)
                        .map(|g| g as u32);
                    return (pid as u32, gc);
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn wait_pids_gone(pids: &[u32], timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pids.iter().all(|&p| !pid_is_running(p)) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) fn read_call_log_names(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
        .collect()
}

pub(crate) async fn poll_until<F, Fut>(timeout: Duration, mut f: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if f().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}
