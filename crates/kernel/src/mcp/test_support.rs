//! 测试共享工具：内嵌 Python MCP stdio server、PID 与临时配置辅助。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::config::redact_secrets;
use super::McpManager;
use crate::tools::{Tool, ToolExecCtx};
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

pub(crate) const MOCK_SERVER_PY: &str = r#"import json
import os
import select
import signal
import subprocess
import sys
import time

def write_stderr(text):
    os.write(2, (text + "\n").encode("utf-8", "replace"))

def send(obj):
    data = (json.dumps(obj, separators=(",", ":")) + "\n").encode("utf-8")
    os.write(1, data)

def on_term(signum, frame):
    sys.exit(0)

signal.signal(signal.SIGTERM, on_term)
if os.environ.get("MOCK_IGNORE_TERM") == "1":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)

grandchild = None
if os.environ.get("MOCK_SPAWN_GRANDCHILD") == "1":
    grandchild = subprocess.Popen(
        ["sleep", "300"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

pid_file = os.environ.get("MOCK_PID_FILE")
if pid_file:
    payload = json.dumps({
        "pid": os.getpid(),
        "grandchild": grandchild.pid if grandchild else None,
    })
    tmp = pid_file + ".tmp." + str(os.getpid())
    with open(tmp, "w") as f:
        f.write(payload)
    os.replace(tmp, pid_file)

secret_for_stderr = os.environ.get("MOCK_STDERR_SECRET")
if secret_for_stderr:
    write_stderr("boot diagnostic token=" + secret_for_stderr)

if os.environ.get("MOCK_NO_TOOLS_CAP") == "1":
    SERVER_CAPS = {}
else:
    SERVER_CAPS = {"tools": {"listChanged": True}}

pending_slow = {}
cancelled_ids = set()
tools_mode = 0
call_counter = 0

def all_tools():
    global tools_mode
    tools = [
        {
            "name": "echo",
            "description": "Echo input text",
            "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            },
        },
        {
            "name": "structured_only",
            "description": "Return only structured content",
            "inputSchema": {"type": "object"},
        },
        {
            "name": "no_type_schema",
            "description": "Schema without root type",
            "inputSchema": {"properties": {"value": {"type": "string"}}},
        },
        {
            "name": "fail_tool",
            "description": "Always fails",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        },
        {
            "name": "slow_tool",
            "description": "Sleeps until cancelled or timeout",
            "inputSchema": {"type": "object"},
        },
        {
            "name": "env_probe",
            "description": "Inspect child environment",
            "inputSchema": {"type": "object"},
        },
        {
            "name": "secret_error",
            "description": "Fails with configured token in message",
            "inputSchema": {"type": "object"},
        },
        {
            "name": "rich_content",
            "description": "Multiple content block kinds",
            "inputSchema": {"type": "object"},
        },
        {
            "name": "read_only_tool",
            "description": "Annotated readOnlyHint true",
            "annotations": {"readOnlyHint": True},
            "inputSchema": {"type": "object"},
        },
        {
            "name": "bad_schema_tool",
            "description": "Has dollar property name",
            "inputSchema": {
                "type": "object",
                "properties": {"$vectorSearch": {"type": "string"}, "ok": {"type": "string"}},
            },
        },
        {
            "name": "crash_tool",
            "description": "Exits process immediately",
            "inputSchema": {"type": "object"},
        },
        {
            "name": "notify_change",
            "description": "Emits tools/list_changed and toggles catalog",
            "inputSchema": {"type": "object"},
        },
    ]
    if tools_mode == 1:
        tools = [t for t in tools if t["name"] != "echo"]
        tools.append({
            "name": "added_after_change",
            "description": "Appeared after list_changed",
            "inputSchema": {"type": "object"},
        })
    return tools

def record_call(name, args):
    global call_counter
    call_counter += 1
    path = os.environ.get("MOCK_CALL_LOG")
    if path:
        with open(path, "a") as f:
            f.write(json.dumps({"seq": call_counter, "name": name, "args": args}) + "\n")

def handle(msg):
    global tools_mode
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        if os.environ.get("MOCK_HANG_INIT") == "1":
            return
        req_ver = params.get("protocolVersion", "2025-11-25")
        known = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"]
        ver = req_ver if req_ver in known else "2025-11-25"
        instructions = os.environ.get("MOCK_INSTRUCTIONS", "Mock server instructions\nSecond line should not appear")
        result = {
            "protocolVersion": ver,
            "capabilities": SERVER_CAPS,
            "serverInfo": {"name": os.environ.get("MOCK_SERVER_NAME", "mock"), "version": "1.0"},
            "instructions": instructions,
        }
        send({"jsonrpc": "2.0", "id": mid, "result": result})
        return

    if method == "notifications/initialized":
        return

    if method == "notifications/cancelled":
        rid = params.get("requestId")
        cancelled_ids.add(rid)
        if rid in pending_slow:
            del pending_slow[rid]
            send({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {"code": -32800, "message": "Request cancelled by peer"},
            })
        return

    if method == "ping":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
        return

    if method == "tools/list":
        tools = all_tools()
        cursor = params.get("cursor")
        if os.environ.get("MOCK_PAGINATE") == "1":
            page1 = tools[:3]
            if cursor is None:
                send({
                    "jsonrpc": "2.0",
                    "id": mid,
                    "result": {"tools": page1, "nextCursor": "page-2"},
                })
                return
            tools = tools[3:]
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools}})
        return

    if method == "tools/call":
        name = params.get("name", "")
        args = params.get("arguments") or {}
        record_call(name, args)

        if name == "echo":
            text = args.get("text", "")
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "content": [{"type": "text", "text": text}],
                    "structuredContent": {"echoed": text},
                    "isError": False,
                },
            })
            return

        if name == "structured_only":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "content": [],
                    "structuredContent": {"echoed": args.get("text", "structured-default"), "count": 3},
                    "isError": False,
                },
            })
            return

        if name == "no_type_schema" or name == "read_only_tool" or name == "added_after_change":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"content": [{"type": "text", "text": name}], "isError": False},
            })
            return

        if name == "fail_tool":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"content": [{"type": "text", "text": "boom from fail_tool"}], "isError": True},
            })
            return

        if name == "env_probe":
            info = {
                "allowed": os.environ.get("MOCK_ALLOWED"),
                "secret": os.environ.get("MOCK_SECRET_SHOULD_NOT_LEAK"),
                "yomi_var": os.environ.get("YOMI_MCP_SENTINEL_PARENT"),
                "token": os.environ.get("MOCK_TOKEN"),
                "cwd": os.getcwd(),
            }
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"content": [{"type": "text", "text": json.dumps(info)}]},
            })
            return

        if name == "secret_error":
            tok = os.environ.get("MOCK_TOKEN", "")
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"content": [{"type": "text", "text": "failed using token " + tok}], "isError": True},
            })
            return

        if name == "rich_content":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "content": [
                        {"type": "text", "text": "rich text"},
                        {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
                        {"type": "audio", "data": "QUJD", "mimeType": "audio/wav"},
                        {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "abc", "mimeType": "text/plain"}},
                        {"type": "resource", "resource": {"uri": "file:///b.png", "blob": "iVBORw0KGgo=", "mimeType": "image/png"}},
                        {"type": "resource", "resource": {"uri": "file:///b.bin", "blob": "QUJD", "mimeType": "application/octet-stream"}},
                        {"type": "resource_link", "uri": "https://example.com/r", "name": "link1", "description": "desc"},
                    ],
                    "structuredContent": {"should_not_appear": 1},
                    "isError": False,
                },
            })
            return

        if name == "crash_tool":
            write_stderr("crash_tool exiting now with token=" + os.environ.get("MOCK_TOKEN", ""))
            os._exit(1)

        if name == "slow_tool":
            pending_slow[mid] = time.monotonic() + 5.0
            return

        if name == "notify_change":
            tools_mode = 1 if tools_mode == 0 else 0
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "notified"}]}})
            return

        send({
            "jsonrpc": "2.0",
            "id": mid,
            "error": {"code": -32602, "message": "unknown tool " + name},
        })
        return

    if mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}})

def process_slow_timeouts():
    now = time.monotonic()
    for rid, deadline in list(pending_slow.items()):
        if now >= deadline:
            del pending_slow[rid]
            if rid in cancelled_ids:
                continue
            send({
                "jsonrpc": "2.0",
                "id": rid,
                "result": {"content": [{"type": "text", "text": "slow finished"}]},
            })

buf = bytearray()
while True:
    timeout_s = 0.05 if pending_slow else 0.5
    ready, _, _ = select.select([0], [], [], timeout_s)
    if ready:
        chunk = os.read(0, 65536)
        if not chunk:
            if os.environ.get("MOCK_IGNORE_TERM") == "1":
                time.sleep(0.2)
                continue
            break
        buf.extend(chunk)
        messages = []
        while True:
            idx = buf.find(b"\n")
            if idx < 0:
                break
            line = bytes(buf[:idx])
            del buf[:idx + 1]
            if line.strip():
                messages.append(json.loads(line.decode("utf-8")))
        for m in messages:
            handle(m)
    process_slow_timeouts()
"#;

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

pub(crate) fn write_mcp_servers(path: &Path, servers: Value) -> PathBuf {
    let mut map = serde_json::Map::new();
    map.insert("enabled".to_string(), Value::Bool(true));
    map.insert("mcpServers".to_string(), servers);
    let root = Value::Object(map);
    std::fs::write(path, serde_json::to_string_pretty(&root).unwrap()).expect("write mcp.json");
    path.to_path_buf()
}

pub(crate) fn write_mcp_root(path: &Path, root: &Value) -> PathBuf {
    std::fs::write(path, serde_json::to_string_pretty(root).unwrap()).expect("write mcp.json root");
    path.to_path_buf()
}

pub(crate) fn fast_manager_config(config_path: PathBuf) -> super::McpManagerConfig {
    super::McpManagerConfig {
        config_path,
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
    #[cfg(not(unix))]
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
