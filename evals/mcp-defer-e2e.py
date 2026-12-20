#!/usr/bin/env python3
"""mcp-defer-e2e.py — 完全隔离的 MCP（stdio + Streamable HTTP）与 defer tool 端到端验证。

隔离保证：
- 绝不读取/复制 ~/.yomi/config.toml；测试 config.toml 完全手写，模型 endpoint 指向本进程内的
  127.0.0.1 mock server（OpenAI Chat Completions SSE），不含任何 [[channels]] 或真实凭据/内网域名。
- 所有 yomi 子进程使用白名单 env（PATH/HOME/USER/TMPDIR/LANG 等基础变量），显式设置：
    YOMI_CONFIG=<tmp>/config.toml
    YOMI_DATA_DIR=<tmp>/data
    YOMI_DB=<tmp>/data/yomi.db
    YOMI_SOCKET=unix://<tmp>/daemon.sock
  不继承任何 YOMI_* 注入变量、不继承 HTTP_PROXY/HTTPS_PROXY/ALL_PROXY 等代理变量，
  并额外给 daemon 注入 E2E_HTTP_TOKEN 用于验证 MCP headers 的 ${VAR} 展开。
- daemon 以 start_new_session=True 启动（独立进程组），stdout/stderr 写入 <tmp>/daemon.log，
  以 `yomi cron list` wire 往返成功作为就绪判据。
- 清理：try/finally 先 `yomi daemon stop`（同隔离 env），再对 daemon 进程组 SIGTERM→SIGKILL，
  并清理残留的测试 MCP python / 孙进程；成功且无残留时删除临时目录，失败时保留现场并打印路径。
- 不调用 cargo/npm/rustc/just，不运行 harness-e2e.sh，只执行已构建好的二进制。

运行方法：
    # 默认二进制：$CARGO_TARGET_DIR/debug/yomi（未设 CARGO_TARGET_DIR 时为 <repo>/target/debug/yomi）
    python3 evals/mcp-defer-e2e.py
    # 环境变量（均可选）：
    #   YOMI_BIN=/path/to/yomi   指定被测二进制（优先于 YOMI）
    #   YOMI=/path/to/yomi       指定被测二进制的备用变量名
    #   CARGO_TARGET_DIR=<dir>   指定默认二进制所在 target 目录
    #   注：脚本内部会把被测 daemon/CLI 的 YOMI_DATA_DIR/YOMI_CONFIG/YOMI_SOCKET/YOMI_DB
    #       全部隔离到临时目录，不继承外部 YOMI_DATA_DIR。

退出码：0 = 全部 PASS 且无 SKIP-BUG、无残留；1 = 有 FAIL 或 SKIP-BUG 或清理未净；2 = 环境/基础设施异常。
"""

import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = str(Path(__file__).resolve().parents[1])


def resolve_yomi_bin():
    override = os.environ.get("YOMI_BIN") or os.environ.get("YOMI")
    if override:
        return override
    target_root = os.environ.get("CARGO_TARGET_DIR") or os.path.join(REPO_ROOT, "target")
    return os.path.join(target_root, "debug", "yomi")


YOMI = resolve_yomi_bin()
MOCK_SERVER_PY_PATH = os.path.join(
    REPO_ROOT, "crates", "kernel", "src", "mcp", "test_support", "mock_server.py"
)

VALID_PNG_B64 = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk"
    "+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
)

# ─────────────────────────────────────────────────────────────────────────────
# 全局运行状态（在 main 中初始化）
# ─────────────────────────────────────────────────────────────────────────────
PASSES = []
FAILURES = []
SKIP_BUGS = []
CLEANUP_NOTES = []


class InfraError(RuntimeError):
    pass


class SkipBug(Exception):
    pass


def report_pass(name, detail=""):
    PASSES.append(name)
    line = f"PASS {name}"
    if detail:
        line += f" | {detail}"
    print(line, flush=True)


def report_fail(name, detail=""):
    FAILURES.append((name, detail))
    line = f"FAIL {name}"
    if detail:
        line += f" | {detail}"
    print(line, flush=True)


def report_skip_bug(name, detail=""):
    SKIP_BUGS.append((name, detail))
    print(f"SKIP-BUG {name} | {detail}", flush=True)


def check(name, cond, detail=""):
    if cond:
        report_pass(name, detail)
    else:
        report_fail(name, detail)
    return bool(cond)


def require(cond, msg):
    if not cond:
        raise AssertionError(msg)


# ─────────────────────────────────────────────────────────────────────────────
# 环境与子进程工具
# ─────────────────────────────────────────────────────────────────────────────
BASE_KEEP_ENV = (
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "SHELL",
    "TZ",
)


class Context:
    def __init__(self, yomi_bin, tmp_root, model_port, http_port):
        self.yomi = yomi_bin
        self.tmp_root = tmp_root
        self.data_dir = os.path.join(tmp_root, "data")
        self.config_path = os.path.join(tmp_root, "config.toml")
        self.mcp_ext_root = os.path.join(self.data_dir, "extensions")
        self.mcp_plugin_dirs = set()
        self.sock_path = os.path.join(tmp_root, "daemon.sock")
        self.work_dir = os.path.realpath(os.path.join(self.data_dir, "workspace"))
        self.daemon_log_path = os.path.join(tmp_root, "daemon.log")
        self.stdio_script = os.path.join(tmp_root, "stdio_mock.py")
        self.std_pid_file = os.path.join(tmp_root, "std_pid.json")
        self.std_call_log = os.path.join(tmp_root, "std_calls.jsonl")
        self.std_slow_mark = os.path.join(tmp_root, "slow_mark.txt")
        self.killer_pid_file = os.path.join(tmp_root, "killer_pid.json")
        self.model_port = model_port
        self.http_port = http_port
        self.daemon_proc = None
        self.daemon_log_fh = None
        self.daemon_stop_done = False
        self.extra_procs = []  # 本测试 Popen 启动的其他进程（如 yomi events）
        self.known_pids = set()

    def env(self, extra=None):
        env = {k: os.environ[k] for k in BASE_KEEP_ENV if k in os.environ}
        if "PATH" not in env or not env["PATH"]:
            env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
        env["LANG"] = env.get("LANG") or "en_US.UTF-8"
        env["YOMI_CONFIG"] = self.config_path
        env["YOMI_DATA_DIR"] = self.data_dir
        env["YOMI_DB"] = os.path.join(self.data_dir, "yomi.db")
        env["YOMI_SOCKET"] = f"unix://{self.sock_path}"
        if extra:
            env.update(extra)
        return env

    def cli(self, args, timeout=30, extra_env=None, check_rc=None):
        """运行 yomi 子命令（显式隔离 env、无代理、无 YOMI_* 残留），返回 CompletedProcess。"""
        cmd = [self.yomi] + list(args)
        p = subprocess.run(
            cmd,
            env=self.env(extra_env),
            cwd=self.work_dir if os.path.isdir(self.work_dir) else self.tmp_root,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if check_rc is not None:
            require(
                p.returncode == check_rc,
                f"yomi {' '.join(args)} rc={p.returncode} expected {check_rc}\n"
                f"stdout: {p.stdout[-2000:]}\nstderr: {p.stderr[-2000:]}",
            )
        return p

    def rpc(self, method, params=None, timeout=30):
        payload = "{}" if params is None else json.dumps(params)
        p = self.cli(["rpc", method, payload, "--compact"], timeout=timeout)
        if p.returncode != 0:
            raise RuntimeError(
                f"rpc {method} failed rc={p.returncode}: stdout={p.stdout[-1000:]} stderr={p.stderr[-1000:]}"
            )
        out = p.stdout.strip()
        if not out:
            return None
        return json.loads(out)


def pid_status(pid):
    """'dead' | 'zombie' | 'alive'"""
    if not pid or not isinstance(pid, int) or pid <= 0:
        return "dead"
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return "dead"
    except PermissionError:
        pass
    try:
        out = subprocess.run(
            ["ps", "-o", "stat=", "-p", str(pid)],
            capture_output=True,
            text=True,
            timeout=5,
        ).stdout.strip()
        if not out:
            return "dead"
        if out.startswith("Z"):
            return "zombie"
    except Exception:
        pass
    return "alive"


def pid_gone_or_zombie(pid):
    return pid_status(pid) in ("dead", "zombie")


def pgrep_tmp(tmp_root):
    """pgrep -f <tmp_root>，排除自身与父进程；返回 [(pid, command), ...]。"""
    p = subprocess.run(["pgrep", "-f", tmp_root], capture_output=True, text=True, timeout=5)
    pids = []
    for tok in p.stdout.split():
        try:
            pid = int(tok)
        except ValueError:
            continue
        if pid in (os.getpid(), os.getppid()):
            continue
        try:
            cmd = subprocess.run(
                ["ps", "-o", "command=", "-p", str(pid)],
                capture_output=True,
                text=True,
                timeout=5,
            ).stdout.strip()
        except Exception:
            cmd = ""
        if tmp_root in cmd:
            pids.append((pid, cmd))
    return pids


def kill_pid_tree_signal(pids, sig):
    for pid in pids:
        if pid in (os.getpid(), os.getppid()):
            continue
        try:
            os.kill(pid, sig)
        except (ProcessLookupError, PermissionError):
            pass


# ─────────────────────────────────────────────────────────────────────────────
# 会话与 JSONL 辅助
# ─────────────────────────────────────────────────────────────────────────────
def read_jsonl(ctx, sid):
    path = os.path.join(ctx.data_dir, "sessions", f"{sid}.jsonl")
    out = []
    if not os.path.exists(path):
        return out
    with open(path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict):
                out.append(obj)
    return out


def msg_text(m):
    c = m.get("content")
    if isinstance(c, str):
        return c
    if isinstance(c, list):
        parts = []
        for b in c:
            if isinstance(b, dict) and b.get("type") == "text" and isinstance(b.get("text"), str):
                parts.append(b["text"])
            elif isinstance(b, str):
                parts.append(b)
        return "\n".join(parts)
    return ""


def parse_meta_additions(msg):
    meta = msg.get("_meta") if isinstance(msg, dict) else None
    if not isinstance(meta, dict):
        return None
    raw = meta.get("tool_additions")
    if raw is None:
        return None
    if isinstance(raw, list):
        return raw
    if isinstance(raw, str):
        try:
            val = json.loads(raw)
            return val if isinstance(val, list) else None
        except Exception:
            return None
    return None


def tool_error_flag(msg):
    if not isinstance(msg, dict):
        return None
    meta = msg.get("_meta")
    if isinstance(meta, dict) and "tool_error" in meta:
        return str(meta["tool_error"]).lower() == "true"
    return msg_text(msg).startswith("Error: ")


def tool_msg_by_call_id(messages, call_id):
    for m in messages:
        if m.get("role") == "tool" and m.get("tool_call_id") == call_id:
            return m
    return None


def tool_msg_by_args(messages, tool_name, arg_substr):
    """找 JSONL assistant tool_call(name=tool_name 且参数含 arg_substr) 配对的 tool 消息。
    JSONL 存的是内部 Message：tool_calls 元素为 {"id","name","arguments"(dict)}。"""
    target_ids = []
    for m in messages:
        if m.get("role") == "assistant" and m.get("tool_calls"):
            for tc in m["tool_calls"]:
                if tc.get("name") != tool_name and (tc.get("function") or {}).get("name") != tool_name:
                    continue
                fn = tc.get("function") or {}
                name = tc.get("name") if tc.get("name") is not None else fn.get("name")
                if name != tool_name:
                    continue
                args_raw = tc.get("arguments")
                if args_raw is None:
                    args_raw = fn.get("arguments")
                if not isinstance(args_raw, str):
                    args_raw = json.dumps(args_raw or {}, ensure_ascii=False)
                if arg_substr in args_raw:
                    target_ids.append(tc.get("id"))
    for cid in reversed(target_ids):
        tm = tool_msg_by_call_id(messages, cid)
        if tm is not None:
            return tm
    return None


def get_phase(ctx, sid):
    obj = ctx.rpc("get_session", {"session_id": sid}, timeout=10)
    return obj.get("phase") if isinstance(obj, dict) else None


def create_session(ctx, auto_approve_level="caution", working_dir=None):
    params = {
        "working_dir": working_dir or ctx.work_dir,
        "auto_approve_level": auto_approve_level,
    }
    sid = ctx.rpc("create_session", params, timeout=20)
    require(isinstance(sid, str) and sid, f"create_session returned {sid!r}")
    return sid


def send_msg(ctx, sid, text, timeout=20):
    p = ctx.cli(["session", "send", "-s", sid, text], timeout=timeout)
    require(p.returncode == 0, f"session send failed rc={p.returncode}: {p.stderr[-500:]} {p.stdout[-500:]}")


def wait_idle(ctx, sid, timeout=60.0, initial_sleep=2.0, min_new_msgs=1, before_count=None):
    """等待会话 phase == 'idle' 且 JSONL 有新消息落盘（防 mailbox 投递竞态误判 idle）。"""
    if before_count is None:
        before_count = len(read_jsonl(ctx, sid))
    if initial_sleep > 0:
        time.sleep(initial_sleep)
    deadline = time.monotonic() + timeout
    last_phase = None
    while time.monotonic() < deadline:
        try:
            last_phase = get_phase(ctx, sid)
        except Exception:
            last_phase = "rpc_error"
        if last_phase == "idle":
            msgs = read_jsonl(ctx, sid)
            if len(msgs) >= before_count + min_new_msgs:
                # 再确认 0.2s 内 phase 保持 idle
                time.sleep(0.2)
                try:
                    if get_phase(ctx, sid) == "idle":
                        return True
                except Exception:
                    pass
        time.sleep(0.25)
    return False


def session_diagnostics(ctx, sid, tag=None):
    info = {"sid": sid}
    try:
        info["phase"] = get_phase(ctx, sid)
    except Exception as e:
        info["phase_err"] = str(e)
    try:
        info["mailbox"] = ctx.rpc("mailbox_snapshot", {"session_id": sid}, timeout=5)
    except Exception as e:
        info["mailbox_err"] = str(e)
    msgs = read_jsonl(ctx, sid)
    tail = []
    for m in msgs[-8:]:
        tail.append(
            {
                "role": m.get("role"),
                "tool_call_id": m.get("tool_call_id"),
                "text": msg_text(m)[:300],
                "tool_calls": [
                    (tc.get("function") or {}).get("name") for tc in (m.get("tool_calls") or [])
                ],
            }
        )
    info["jsonl_tail"] = tail
    if tag is not None:
        reqs = MODEL_STATE.reqs_for_tag(tag)
        info["model_req_count_for_tag"] = len(reqs)
        if reqs:
            last_msgs = reqs[-1].get("messages", [])
            info["last_model_req_tail"] = [
                {"role": m.get("role"), "text": msg_text(m)[:200]} for m in last_msgs[-6:]
            ]
    try:
        with open(ctx.daemon_log_path, "r", encoding="utf-8", errors="replace") as f:
            info["daemon_log_tail"] = f.read()[-3000:]
    except Exception as e:
        info["daemon_log_err"] = str(e)
    return info


def send_and_wait(ctx, sid, text, tag, timeout=60.0, initial_sleep=2.0):
    before = len(read_jsonl(ctx, sid))
    send_msg(ctx, sid, text)
    ok = wait_idle(ctx, sid, timeout=timeout, initial_sleep=initial_sleep, before_count=before)
    if not ok:
        diag = session_diagnostics(ctx, sid, tag)
        raise AssertionError(f"session {sid} did not reach idle after {text}: {json.dumps(diag, ensure_ascii=False)[:4000]}")
    return ok


def read_call_log(ctx):
    entries = []
    if not os.path.exists(ctx.std_call_log):
        return entries
    with open(ctx.std_call_log, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                try:
                    entries.append(json.loads(line))
                except Exception:
                    pass
    return entries


def call_log_count(ctx, name=None, text=None):
    n = 0
    for e in read_call_log(ctx):
        if name is not None and e.get("name") != name:
            continue
        if text is not None and (e.get("args") or {}).get("text") != text:
            continue
        n += 1
    return n


def read_pid_file(path):
    try:
        with open(path, "r", encoding="utf-8") as f:
            return json.load(f)
    except Exception:
        return None


def top_tool_names(body):
    tools = body.get("tools") or []
    names = []
    for t in tools:
        if isinstance(t, dict):
            fn = t.get("function") or {}
            names.append(fn.get("name") or t.get("name"))
    return names


# ─────────────────────────────────────────────────────────────────────────────
# stdio MCP mock（直接复制 crates/kernel/src/mcp/test_support/mock_server.py）
# ─────────────────────────────────────────────────────────────────────────────
def generate_stdio_mock(dst_path):
    shutil.copyfile(MOCK_SERVER_PY_PATH, dst_path)
    os.chmod(dst_path, 0o755)


# ─────────────────────────────────────────────────────────────────────────────
# Streamable HTTP MCP mock（ThreadingHTTPServer /mcp）
# ─────────────────────────────────────────────────────────────────────────────
class HttpMcpState:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests = []
        self.fail_next_call_404 = False
        self.session_counter = 0
        self.issued_sessions = set()
        self.invalidated_sessions = set()

    def snapshot(self):
        with self.lock:
            return list(self.requests)

    def count_rpc(self, rpc_method):
        with self.lock:
            return sum(
                1
                for r in self.requests
                if r["method"] == "POST" and (r["json"] or {}).get("method") == rpc_method
            )

    def set_fail_next_404(self, val):
        with self.lock:
            self.fail_next_call_404 = val

    def get_fail_next_404(self):
        with self.lock:
            return self.fail_next_call_404


class HttpMcpHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _send(self, status, content_type, body_bytes, extra_headers=None):
        self.send_response(status)
        if content_type:
            self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body_bytes)))
        self.send_header("Connection", "close")
        for k, v in extra_headers or []:
            self.send_header(k, v)
        self.end_headers()
        if body_bytes:
            self.wfile.write(body_bytes)
            self.wfile.flush()
        self.close_connection = True

    def _handle(self):
        st = self.server.state
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length > 0 else b""
        try:
            body = json.loads(raw.decode("utf-8")) if raw else None
        except Exception:
            body = None
        headers = {k.lower(): v for k, v in self.headers.items()}
        rec = {"method": self.command, "path": self.path, "headers": headers, "json": body}
        with st.lock:
            st.requests.append(rec)

        if self.command in ("GET", "DELETE"):
            self._send(405, "text/plain", b"")
            return
        if self.command != "POST":
            self._send(405, "text/plain", b"")
            return
        if not isinstance(body, dict) or body.get("id") is None:
            self._send(202, "application/json", b"")
            return

        req_id = body.get("id")
        rpc_method = body.get("method") or ""
        req_session = headers.get("mcp-session-id")

        if rpc_method != "initialize" and req_session:
            with st.lock:
                expired_session = req_session in st.invalidated_sessions
            if expired_session:
                self._send(404, "application/json", b'{"error":"session expired"}')
                return

        if rpc_method == "tools/call" and st.fail_next_call_404:
            with st.lock:
                if st.fail_next_call_404:
                    st.fail_next_call_404 = False
                    st.requests[-1]["got_404"] = True
                    if req_session:
                        st.invalidated_sessions.add(req_session)
                    do_404 = True
                else:
                    do_404 = False
            if do_404:
                self._send(404, "application/json", b'{"error":"session expired"}')
                return

        extra = []
        if rpc_method == "initialize":
            with st.lock:
                st.session_counter += 1
                new_session_id = f"test-session-{st.session_counter}"
                st.issued_sessions.add(new_session_id)
            extra.append(("Mcp-Session-Id", new_session_id))
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {"listChanged": True}},
                    "serverInfo": {"name": "http-mock", "version": "2.1"},
                    "instructions": "HTTP mock instructions",
                },
            }
            self._send(200, "application/json", json.dumps(resp).encode("utf-8"), extra)
            return

        if rpc_method == "tools/list":
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": [
                        {
                            "name": "echo",
                            "description": "http echo",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"text": {"type": "string"}},
                            },
                        },
                        {
                            "name": "fail_tool",
                            "description": "http fail",
                            "inputSchema": {"type": "object"},
                        },
                    ]
                },
            }
        elif rpc_method == "tools/call":
            params = body.get("params") or {}
            name = params.get("name") or ""
            args = params.get("arguments") or {}
            if name == "echo":
                text = args.get("text") if isinstance(args.get("text"), str) else ""
                result = {
                    "content": [{"type": "text", "text": f"http:{text}"}],
                    "isError": False,
                }
            else:
                result = {"content": [{"type": "text", "text": "http failure"}], "isError": True}
            resp = {"jsonrpc": "2.0", "id": req_id, "result": result}
        else:
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": "method not found"},
            }

        sse_body = ("event: message\ndata: " + json.dumps(resp) + "\n\n").encode("utf-8")
        self._send(200, "text/event-stream", sse_body, extra)

    def do_POST(self):
        self._handle()

    def do_GET(self):
        self._handle()

    def do_DELETE(self):
        self._handle()


def start_http_server(handler_cls, state):
    srv = ThreadingHTTPServer(("127.0.0.1", 0), handler_cls)
    srv.daemon_threads = True
    srv.state = state
    t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
    t.start()
    return srv, srv.server_address[1]


# ─────────────────────────────────────────────────────────────────────────────
# 模型 mock（OpenAI Chat Completions SSE，按 [CASE_XXX] 内容标签路由）
# ─────────────────────────────────────────────────────────────────────────────
def last_case_tag(messages):
    tag = None
    for m in messages:
        if m.get("role") == "user":
            t = msg_text(m)
            if "[CASE_" in t:
                found = re.findall(r"\[CASE_[A-Z0-9_]+\]", t)
                if found:
                    tag = found[-1][1:-1]
    return tag


def parse_results(messages):
    call_map = {}
    for m in messages:
        if m.get("role") == "assistant" and m.get("tool_calls"):
            for tc in m["tool_calls"]:
                fn = tc.get("function") or {}
                args = fn.get("arguments") or "{}"
                if isinstance(args, str):
                    try:
                        args = json.loads(args)
                    except Exception:
                        pass
                if not isinstance(args, dict):
                    args = {}
                call_map[tc.get("id")] = (fn.get("name"), args)
    out = []
    last_case_user_idx = -1
    for i, m in enumerate(messages):
        if m.get("role") == "user" and "[CASE_" in msg_text(m):
            last_case_user_idx = i
    for i, m in enumerate(messages):
        if m.get("role") == "tool":
            name, args = call_map.get(m.get("tool_call_id"), (None, {}))
            out.append(
                {
                    "idx": i,
                    "call_id": m.get("tool_call_id"),
                    "name": name,
                    "args": args,
                    "text": msg_text(m),
                    "after_case_user": i > last_case_user_idx,
                }
            )
    return out


def by_name(results, name):
    return [r for r in results if r["name"] == name]


def route_model(tag, messages, body, uid):
    """返回 ('text', str) 或 ('tools', [(call_id, tool_name, args_dict), ...])。"""
    tr = [r for r in parse_results(messages) if r["after_case_user"]]

    if tag == "CASE_GATE":
        if any(r["call_id"] == "call_real" for r in tr):
            return ("text", "GATE_DONE")
        if any(r["call_id"] == "call_s" for r in tr):
            return ("tools", [("call_real", "mcp__std__echo", {"text": "AFTER_SEARCH_OK"})])
        return (
            "tools",
            [
                ("call_s", "tool_search", {"query": "Echo input text", "limit": 1}),
                ("call_early", "mcp__std__echo", {"text": "EARLY_SHOULD_NOT_RUN"}),
                ("call_probe", "mcp__std__env_probe", {}),
            ],
        )

    if tag == "CASE_SYS_TOOLS":
        if by_name(tr, "mcp__std__echo"):
            return ("text", "SYS_TOOLS_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("echo"), "mcp__std__echo", {"text": "SYS_TOOLS_AFTER_SEARCH"})])
        return ("tools", [(uid("s"), "tool_search", {"query": "Echo input text", "limit": 1})])

    if tag == "CASE_HTTP":
        if by_name(tr, "mcp__httpd__echo"):
            return ("text", "HTTP_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("e"), "mcp__httpd__echo", {"text": "from_e2e"})])
        return ("tools", [(uid("s"), "tool_search", {"query": "http echo", "limit": 1})])

    if tag == "CASE_HTTP_404":
        if by_name(tr, "mcp__httpd__echo"):
            return ("text", "DONE_404")
        return ("tools", [(uid("e404"), "mcp__httpd__echo", {"text": "should_404"})])

    if tag == "CASE_HTTP_AFTER_404":
        if by_name(tr, "mcp__httpd__echo"):
            return ("text", "DONE_AFTER_404")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("ea404"), "mcp__httpd__echo", {"text": "after_404_recovery"})])
        return ("tools", [(uid("sa404"), "tool_search", {"query": "http echo", "limit": 1})])

    if tag == "CASE_PERM":
        if by_name(tr, "mcp__std__echo"):
            return ("text", "PERM_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("pe"), "mcp__std__echo", {"text": "PERM_DENY_MARKER_123"})])
        return ("tools", [(uid("ps"), "tool_search", {"query": "Echo input text", "limit": 1})])

    if tag == "CASE_PERM_YOLO":
        if by_name(tr, "mcp__std__echo"):
            return ("text", "PERM_ALLOW_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("pye"), "mcp__std__echo", {"text": "PERM_ALLOW_MARKER_456"})])
        return ("tools", [(uid("pys"), "tool_search", {"query": "Echo input text", "limit": 1})])

    if tag in ("CASE_REMEMBER", "CASE_REMEMBER_2"):
        all_r = parse_results(messages)
        echo_rs = [
            r for r in by_name(all_r, "mcp__std__echo") if not r["text"].startswith("Error")
        ]
        search_done = bool(by_name(all_r, "tool_search"))
        if not search_done:
            return ("tools", [(uid("rs"), "tool_search", {"query": "Echo input text", "limit": 1})])
        if len(echo_rs) == 0:
            return ("tools", [(uid("r1"), "mcp__std__echo", {"text": "REM_1"})])
        if len(echo_rs) == 1:
            if tag == "CASE_REMEMBER_2":
                return ("tools", [(uid("r2"), "mcp__std__echo", {"text": "REM_2"})])
            return ("text", "REM_TURN1_DONE")
        return ("text", "REM_TURN2_DONE")

    if tag == "CASE_HOOK":
        if by_name(tr, "mcp__std__fail_tool"):
            return ("text", "HOOK_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("hf"), "mcp__std__fail_tool", {})])
        return ("tools", [(uid("hs"), "tool_search", {"query": "Always fails", "limit": 1})])

    if tag == "CASE_BLOCKLIST":
        if by_name(tr, "mcp__std__env_probe"):
            return ("text", "BLOCKLIST_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("bp"), "mcp__std__env_probe", {})])
        return ("tools", [(uid("bs"), "tool_search", {"query": "Inspect child environment", "limit": 5})])

    if tag == "CASE_BIG_OUTPUT":
        if by_name(tr, "mcp__std__big_output"):
            return ("text", "BIG_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("bo"), "mcp__std__big_output", {})])
        return ("tools", [(uid("bos"), "tool_search", {"query": "Return large text output", "limit": 1})])

    if tag == "CASE_RICH":
        if by_name(tr, "mcp__std__rich_content"):
            return ("text", "RICH_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("rc"), "mcp__std__rich_content", {})])
        return (
            "tools",
            [(uid("rcs"), "tool_search", {"query": "Multiple content block kinds", "limit": 1})],
        )

    if tag == "CASE_SLOW":
        if by_name(tr, "mcp__std__slow_tool"):
            return ("text", "SLOW_RETURNED")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("sl"), "mcp__std__slow_tool", {})])
        return ("tools", [(uid("sls"), "tool_search", {"query": "Sleeps until cancelled", "limit": 1})])

    if tag == "CASE_ECHO_AFTER_CANCEL":
        if by_name(tr, "mcp__std__echo"):
            return ("text", "ECHO_HEALTHY_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("ec"), "mcp__std__echo", {"text": "ECHO_AFTER_CANCEL_OK"})])
        return ("tools", [(uid("ecs"), "tool_search", {"query": "Echo input text", "limit": 1})])

    if tag == "CASE_CRASH_WARM":
        if by_name(tr, "mcp__std__echo"):
            return ("text", "CRASH_WARM_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("we"), "mcp__std__echo", {"text": "CRASH_WARM_ECHO"})])
        return ("tools", [(uid("ws"), "tool_search", {"query": "Echo input text", "limit": 1})])

    if tag == "CASE_CRASH":
        if by_name(tr, "mcp__std__crash_tool"):
            return ("text", "CRASH_TURN_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("cc"), "mcp__std__crash_tool", {})])
        return (
            "tools",
            [(uid("cs"), "tool_search", {"query": "Exits process immediately", "limit": 1})],
        )

    if tag == "CASE_CRASH_ECHO":
        if by_name(tr, "mcp__std__echo"):
            return ("text", "CRASH_ECHO_DONE")
        return ("tools", [(uid("ce"), "mcp__std__echo", {"text": "AFTER_CRASH_OK"})])

    if tag == "CASE_NOTIFY_EMIT":
        if by_name(tr, "mcp__std__notify_change"):
            return ("text", "NOTIFY_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("nc"), "mcp__std__notify_change", {})])
        return (
            "tools",
            [
                (
                    uid("ns"),
                    "tool_search",
                    {"query": "Emits tools/list_changed and toggles catalog", "limit": 1},
                )
            ],
        )

    if tag == "CASE_LIST_CHANGED":
        if by_name(tr, "mcp__std__added_after_change"):
            return ("text", "ALC_DONE")
        sr = by_name(tr, "tool_search")
        if sr:
            if "mcp__std__added_after_change" in sr[-1]["text"]:
                return ("tools", [(uid("ac"), "mcp__std__added_after_change", {})])
            return ("text", "ALC_NOT_YET")
        return ("tools", [(uid("as"), "tool_search", {"query": "added_after_change", "limit": 1})])

    if tag and tag.startswith("CASE_CMP_") and tag.endswith("_P1"):
        if by_name(tr, "mcp__std__echo"):
            return ("text", f"{tag}_DONE")
        if by_name(tr, "tool_search"):
            return ("tools", [(uid("c1e"), "mcp__std__echo", {"text": tag})])
        return ("tools", [(uid("c1s"), "tool_search", {"query": "Echo input text", "limit": 1})])

    if tag and tag.startswith("CASE_CMP_") and tag.endswith("_P2"):
        if by_name(tr, "mcp__std__echo"):
            return ("text", f"{tag}_DONE")
        return ("tools", [(uid("c2e"), "mcp__std__echo", {"text": tag})])

    if tag and tag.startswith("CASE_CMP_") and tag.endswith("_P3"):
        e_ok = [r for r in by_name(tr, "mcp__std__echo") if not r["text"].startswith("Error")]
        p_ok = [r for r in by_name(tr, "mcp__std__env_probe") if not r["text"].startswith("Error")]
        if e_ok and p_ok:
            return ("text", f"{tag}_DONE")
        if by_name(tr, "tool_search"):
            calls = []
            if not e_ok:
                calls.append((uid("c3e"), "mcp__std__echo", {"text": f"{tag}_E"}))
            if not p_ok:
                calls.append((uid("c3p"), "mcp__std__env_probe", {}))
            return ("tools", calls)
        return ("tools", [(uid("c3s"), "tool_search", {"query": "Inspect child environment", "limit": 5})])

    return ("text", "NOOP")


SUMMARY_PROMPT_HEAD = "You are the conversation compactor."
SUMMARY_REPLY = "<summary>e2e compacted handoff without case tag</summary>"


def is_summary_body(body):
    ms = body.get("messages") or []
    return bool(
        ms
        and ms[-1].get("role") == "user"
        and msg_text(ms[-1]).startswith(SUMMARY_PROMPT_HEAD)
    )


class ModelMockState:
    def __init__(self):
        self.lock = threading.Lock()
        self.records = []  # [{"tag":..., "body":..., "ts":...}]
        self.errors = []
        self._counter = 0

    def uid(self, prefix):
        with self.lock:
            self._counter += 1
            n = self._counter
        return f"{prefix}_{n}"

    def add_record(self, tag, body):
        with self.lock:
            self.records.append({"tag": tag, "body": body, "ts": time.time()})

    def reqs_for_tag(self, tag):
        with self.lock:
            return [r["body"] for r in self.records if r["tag"] == tag]


MODEL_STATE = ModelMockState()


class ModelHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _send(self, status, content_type, body_bytes):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body_bytes)))
        self.send_header("Connection", "close")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        if body_bytes:
            self.wfile.write(body_bytes)
            self.wfile.flush()
        self.close_connection = True

    def do_GET(self):
        self._send(404, "application/json", b'{"error":"not found"}')

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length > 0 else b""
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self._send(404, "application/json", b'{"error":"unknown path"}')
            return
        try:
            body = json.loads(raw.decode("utf-8"))
        except Exception as e:
            self._send(400, "application/json", json.dumps({"error": f"bad json: {e}"}).encode())
            return

        messages = body.get("messages") or []
        tag = last_case_tag(messages)
        MODEL_STATE.add_record(tag, body)
        if is_summary_body(body):
            kind, payload = "text", SUMMARY_REPLY
        else:
            try:
                kind, payload = route_model(tag, messages, body, MODEL_STATE.uid)
            except Exception as e:
                with MODEL_STATE.lock:
                    MODEL_STATE.errors.append(f"tag={tag} route error: {e}\n{traceback.format_exc()}")
                kind, payload = "text", f"MODEL_MOCK_ROUTE_ERROR: {e}"

        chunks = []
        if kind == "tools":
            for i, (cid, name, args) in enumerate(payload):
                chunks.append(
                    {
                        "id": "c1",
                        "object": "chat.completion.chunk",
                        "choices": [
                            {
                                "index": 0,
                                "delta": {
                                    "tool_calls": [
                                        {
                                            "index": i,
                                            "id": cid,
                                            "type": "function",
                                            "function": {
                                                "name": name,
                                                "arguments": json.dumps(args),
                                            },
                                        }
                                    ]
                                },
                                "finish_reason": None,
                            }
                        ],
                    }
                )
            term_reason = "tool_calls"
        else:
            chunks.append(
                {
                    "id": "c1",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"content": str(payload)}, "finish_reason": None}],
                }
            )
            term_reason = "stop"

        sse_parts = []
        for ch in chunks:
            sse_parts.append("data: " + json.dumps(ch) + "\n\n")
        term = {
            "id": "c1",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": term_reason}],
        }
        sse_parts.append("data: " + json.dumps(term) + "\n\n")
        sse_parts.append("data: [DONE]\n\n")
        self._send(200, "text/event-stream", "".join(sse_parts).encode("utf-8"))


# ─────────────────────────────────────────────────────────────────────────────
# 配置文件构造（完全手写，无任何真实凭据/渠道/内网域名）
# ─────────────────────────────────────────────────────────────────────────────
def render_config_toml(ctx, tool_support="none", tool_blocklist=None):
    if tool_blocklist is None:
        tool_blocklist = []
    bl = ", ".join(json.dumps(p) for p in tool_blocklist)
    return f'''auto_approve = "safe"

[agent]
default_model = "mock"
max_iterations = 20
tool_blocklist = [{bl}]
tool_loop_warn_threshold = 0
tool_loop_break_threshold = 0

[features]
update_session_title = false

[[models]]
name = "mock"
provider = "openai"
model_id = "mock-model"
endpoint = "http://127.0.0.1:{ctx.model_port}/v1"
api_key = "test-key"
context_window = 128000
tool_support = "{tool_support}"
'''


def default_mcp_servers(ctx):
    return {
        "std": {
            "type": "stdio",
            "command": "python3",
            "args": [ctx.stdio_script],
            "env": {
                "MOCK_PID_FILE": ctx.std_pid_file,
                "MOCK_CALL_LOG": ctx.std_call_log,
                "MOCK_SLOW_SECS": "30",
                "MOCK_SLOW_MARK": ctx.std_slow_mark,
                "MOCK_PNG_B64": VALID_PNG_B64,
                "MOCK_ENABLE_BIG_OUTPUT": "1",
                "MOCK_TOKEN": "mock-tok-123456",
            },
            "exposure": "deferred",
            "level": "caution",
            "startup_timeout_secs": 15,
            "idle_timeout_secs": 600,
        },
        "httpd": {
            "type": "http",
            "url": f"http://127.0.0.1:{ctx.http_port}/mcp",
            "headers": {"Authorization": "Bearer ${E2E_HTTP_TOKEN}"},
            "exposure": "deferred",
            "level": "caution",
        },
        "killer": {
            "type": "stdio",
            "command": "python3",
            "args": [ctx.stdio_script],
            "env": {
                "MOCK_PID_FILE": ctx.killer_pid_file,
                "MOCK_SPAWN_GRANDCHILD": "1",
                "MOCK_IGNORE_TERM": "1",
            },
            "exposure": "direct",
            "level": "caution",
            "disabled": True,
            "startup_timeout_secs": 15,
        },
    }


def _toml_key(k):
    if re.match(r"^[A-Za-z0-9_-]+$", k):
        return k
    return json.dumps(k, ensure_ascii=False)


def _toml_value(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, str):
        return json.dumps(v, ensure_ascii=False)
    if isinstance(v, list):
        return "[" + ", ".join(_toml_value(x) for x in v) + "]"
    if isinstance(v, dict):
        inner = ", ".join(f"{_toml_key(str(k))} = {_toml_value(val)}" for k, val in v.items())
        return "{ " + inner + " }"
    raise TypeError(f"unsupported TOML value: {type(v).__name__}")


def _root_to_toml(root):
    servers = root.get("servers")
    if servers is None:
        servers = root.get("mcpServers") or {}
    enabled = root.get("enabled", True)
    lines = [f"enabled = {_toml_value(enabled)}", ""]
    for name in sorted(servers.keys()):
        lines.append(f"[servers.{_toml_key(name)}]")
        for k, v in servers[name].items():
            lines.append(f"{_toml_key(k)} = {_toml_value(v)}")
        lines.append("")
    return "\n".join(lines)


def write_default_mcp_toml(ctx, servers=None):
    if servers is None:
        servers = default_mcp_servers(ctx)
    write_mcp_root(ctx, {"enabled": True, "servers": servers})


def read_mcp_servers(ctx):
    merged = {}
    for name in sorted(ctx.mcp_plugin_dirs):
        with open(plugin_mcp_file(ctx, name), "rb") as f:
            merged.update(tomllib.load(f).get("servers") or {})
    return {"enabled": True, "servers": merged}


def write_mcp_root(ctx, root):
    """每个短名 server 写进同名插件目录（全局名 = 目录名 = 短名），全量替换脚本管理的目录。"""
    servers = root.get("servers") or {}
    enabled = root.get("enabled", True)
    os.makedirs(ctx.mcp_ext_root, exist_ok=True)
    for old_name in ctx.mcp_plugin_dirs - set(servers.keys()):
        shutil.rmtree(os.path.join(ctx.mcp_ext_root, old_name), ignore_errors=True)
    new_dirs = set()
    for name, cfg in servers.items():
        pdir = os.path.join(ctx.mcp_ext_root, name)
        os.makedirs(pdir, exist_ok=True)
        with open(os.path.join(pdir, "mcp.toml"), "w", encoding="utf-8") as f:
            f.write(_root_to_toml({"enabled": enabled, "servers": {name: cfg}}))
        new_dirs.add(name)
    ctx.mcp_plugin_dirs = new_dirs


def plugin_mcp_file(ctx, plugin_name):
    return os.path.join(ctx.mcp_ext_root, plugin_name, "mcp.toml")


def mcp_list(ctx):
    p = ctx.cli(["mcp", "list", "--json"], timeout=20)
    require(p.returncode == 0, f"mcp list rc={p.returncode}: {p.stderr[-500:]}")
    return json.loads(p.stdout)


def server_by_name(lst, name):
    for s in lst.get("servers", []):
        if s.get("name") == name:
            return s
    return None


# ─────────────────────────────────────────────────────────────────────────────
# 事件递归提取 permission_request
# ─────────────────────────────────────────────────────────────────────────────
def extract_perm_requests(obj):
    found = []

    def walk(x):
        if isinstance(x, dict):
            if "req_id" in x and "tool_name" in x and isinstance(x.get("req_id"), str):
                found.append(x)
            for v in x.values():
                walk(v)
        elif isinstance(x, list):
            for it in x:
                walk(it)

    walk(obj)
    return found


def stop_popen_group(proc, term_timeout=3.0):
    if proc is None:
        return
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            pass
        deadline = time.monotonic() + term_timeout
        while time.monotonic() < deadline and proc.poll() is None:
            time.sleep(0.05)
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
    try:
        proc.wait(timeout=5)
    except Exception:
        pass


# ─────────────────────────────────────────────────────────────────────────────
# 场景 1：MCP CLI 与生命周期
# ─────────────────────────────────────────────────────────────────────────────
def scenario_1(ctx, http_state):
    # 1.1 轮询 std / httpd ready
    deadline = time.monotonic() + 20.0
    lst = None
    std_s = http_s = killer_s = None
    while time.monotonic() < deadline:
        try:
            lst = mcp_list(ctx)
            std_s = server_by_name(lst, "std")
            http_s = server_by_name(lst, "httpd")
            killer_s = server_by_name(lst, "killer")
            if (
                std_s
                and http_s
                and std_s.get("state") == "ready"
                and http_s.get("state") == "ready"
            ):
                break
        except Exception:
            pass
        time.sleep(0.4)
    check(
        "1.1 mcp list std/httpd ready within 20s",
        bool(std_s and http_s and std_s.get("state") == "ready" and http_s.get("state") == "ready"),
        f"std={std_s} httpd={http_s}",
    )
    require(lst is not None, "mcp list never succeeded")

    check(
        "1.2 std exposure/level/skipped_tool_count",
        std_s.get("exposure") == "deferred"
        and std_s.get("level") == "caution"
        and (std_s.get("skipped_tool_count") or 0) >= 1,
        f"exposure={std_s.get('exposure')} level={std_s.get('level')} skipped={std_s.get('skipped_tool_count')} tool_count={std_s.get('tool_count')}",
    )
    check(
        "1.3 killer initially disabled",
        killer_s is not None and killer_s.get("state") == "disabled" and not os.path.exists(ctx.killer_pid_file),
        f"killer={killer_s}",
    )

    # 1.4 mcp test std / 不存在 server
    p_test = ctx.cli(["mcp", "test", "std", "--json"], timeout=30)
    ok_test = False
    test_detail = f"rc={p_test.returncode} stderr={p_test.stderr[-500:]}"
    if p_test.returncode == 0:
        try:
            rep = json.loads(p_test.stdout)
            ok_test = bool(rep.get("ok")) and len(rep.get("tools") or []) > 0
            tnames = [t.get("name") for t in rep.get("tools") or []]
            ok_test = ok_test and "echo" in tnames and "big_output" in tnames and "bad_schema_tool" in (rep.get("skipped_tools") or [])
            test_detail = f"ok={rep.get('ok')} tools={rep.get('tool_count')} skipped={rep.get('skipped_tools')}"
        except Exception as e:
            test_detail = f"json parse error {e}: {p_test.stdout[-500:]}"
    check("1.4 mcp test std --json ok with non-empty tools", ok_test, test_detail)

    p_missing = ctx.cli(["mcp", "test", "does_not_exist"], timeout=20)
    check(
        "1.5 mcp test does_not_exist exits non-zero",
        p_missing.returncode != 0,
        f"rc={p_missing.returncode} stderr={p_missing.stderr[-300:]}",
    )

    # 1.6 reload diff：先 reconnect std 让 MOCK_PID_FILE 精确指向池内常驻 stdio 主进程
    # （test_server 的独立临时连接也会写同一 MOCK_PID_FILE，reconnect 后最后一个写入者就是池进程）
    p_rc0 = ctx.cli(["mcp", "reconnect", "std"], timeout=30)
    require(p_rc0.returncode == 0, f"reconnect std before reload failed: {p_rc0.stderr}")
    pid1 = None
    dl = time.monotonic() + 10.0
    while time.monotonic() < dl:
        info = read_pid_file(ctx.std_pid_file)
        if info and pid_status(info.get("pid")) == "alive":
            pid1 = info["pid"]
            break
        time.sleep(0.2)
    require(pid1 is not None, "live pool stdio PID not found in MOCK_PID_FILE after reconnect std")

    root = read_mcp_servers(ctx)
    root["servers"]["httpd"]["description"] = "httpd description changed by e2e"
    write_mcp_root(ctx, root)
    p_rel1 = ctx.cli(["mcp", "reload", "--json"], timeout=30)
    pid_after1 = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    rel1_json = None
    if p_rel1.returncode == 0:
        try:
            rel1_json = json.loads(p_rel1.stdout)
        except Exception:
            pass
    http_after = server_by_name(rel1_json or {}, "httpd") or {}
    check(
        "1.6 reload with only httpd.description changed keeps std PID alive & unchanged",
        p_rel1.returncode == 0
        and pid_after1 == pid1
        and pid_status(pid1) == "alive"
        and http_after.get("state") == "ready",
        f"rc={p_rel1.returncode} pid_before={pid1} pid_after={pid_after1} pid1_status={pid_status(pid1)} httpd_state={http_after.get('state')} stderr={p_rel1.stderr[-300:]}",
    )

    # 1.7 坏插件包隔离：mcp reload --json 输出 config_error JSON、rc!=0，坏包跳过且好包改动照常生效、不泄密
    good_root = read_mcp_servers(ctx)
    bad_toml_secret = "sk-bad-toml-secret-12345"
    os.makedirs(os.path.join(ctx.mcp_ext_root, "badpkg"), exist_ok=True)
    with open(plugin_mcp_file(ctx, "badpkg"), "w", encoding="utf-8") as f:
        f.write(
            '[servers.std]\ncommand = "python3"\n'
            f'env = {{ TOKEN = "{bad_toml_secret}" }}\nbroken = = "{bad_toml_secret}"\n'
        )
    good_root["servers"]["httpd"]["level"] = "safe"
    write_mcp_root(ctx, good_root)
    p_bad = ctx.cli(["mcp", "reload", "--json"], timeout=30)
    lst_bad = mcp_list(ctx)
    std_bad = server_by_name(lst_bad, "std")
    http_bad = server_by_name(lst_bad, "httpd")
    pid_bad = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    bad_stdout_json = None
    try:
        bad_stdout_json = json.loads(p_bad.stdout)
    except Exception:
        pass
    bad_all_err_text = (p_bad.stdout or "") + (p_bad.stderr or "") + str(lst_bad.get("config_error"))
    check(
        "1.7 bad plugin mcp.toml isolates only that package on reload: config_error JSON, rc!=0, good packages apply, no leak",
        p_bad.returncode != 0
        and isinstance(bad_stdout_json, dict)
        and bool(bad_stdout_json.get("config_error"))
        and "badpkg/mcp.toml" in str(bad_stdout_json.get("config_error"))
        and bool(lst_bad.get("config_error"))
        and server_by_name(lst_bad, "badpkg") is None
        and std_bad is not None
        and std_bad.get("state") == "ready"
        and pid_bad == pid1
        and http_bad is not None
        and http_bad.get("level") == "safe"
        and bad_toml_secret not in bad_all_err_text
        and "broken =" not in bad_all_err_text,
        f"rc={p_bad.returncode} cfg_err={str(lst_bad.get('config_error'))[:160]!r} std_state={std_bad and std_bad.get('state')} http_level={http_bad and http_bad.get('level')} pid={pid_bad} vs {pid1}",
    )

    shutil.rmtree(os.path.join(ctx.mcp_ext_root, "badpkg"), ignore_errors=True)
    good_root["servers"]["httpd"]["level"] = "caution"
    write_mcp_root(ctx, good_root)
    p_rel2 = ctx.cli(["mcp", "reload", "--json"], timeout=30)
    lst_rec = mcp_list(ctx) if p_rel2.returncode == 0 else {}
    pid_rec = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    check(
        "1.8 removing bad plugin package and reload clears config_error",
        p_rel2.returncode == 0 and lst_rec.get("config_error") is None and pid_rec == pid1,
        f"rc={p_rel2.returncode} config_error={lst_rec.get('config_error')} pid={pid_rec} stderr={p_rel2.stderr[-300:]}",
    )

    # 1.9 reconnect std 与 reconnect --all
    p_re_std = ctx.cli(["mcp", "reconnect", "std"], timeout=30)
    check(
        "1.9 mcp reconnect std rc=0 and mentions server",
        p_re_std.returncode == 0 and "std" in p_re_std.stdout,
        f"rc={p_re_std.returncode} out={p_re_std.stdout[:300]!r} err={p_re_std.stderr[-300:]}",
    )
    p_re_all = ctx.cli(["mcp", "reconnect", "--all"], timeout=45)
    check(
        "1.10 mcp reconnect --all rc=0, mentions std/httpd, keeps killer disabled",
        p_re_all.returncode == 0
        and "std" in p_re_all.stdout
        and "httpd" in p_re_all.stdout
        and not os.path.exists(ctx.killer_pid_file),
        f"rc={p_re_all.returncode} out={p_re_all.stdout[:400]!r} err={p_re_all.stderr[-300:]}",
    )
    p_test2 = ctx.cli(["mcp", "test", "std"], timeout=30)
    check(
        "1.11 mcp test std after reconnect still ok",
        p_test2.returncode == 0 and "Status: ok" in p_test2.stdout,
        f"rc={p_test2.returncode} out={p_test2.stdout[:300]!r}",
    )

    # 1.12 只改 mcp.toml（config.toml 不动）跑 daemon reload：MCP 也热更，且未改动的 std 不重启
    before_drel_root = read_mcp_servers(ctx)
    std_pid_before_drel = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    drel_pid_file = os.path.join(ctx.tmp_root, "drel_pid.json")
    drel_call_log = os.path.join(ctx.tmp_root, "drel_calls.jsonl")
    drel_entry = json.loads(json.dumps(default_mcp_servers(ctx)["std"]))
    drel_entry["env"] = {
        "MOCK_PID_FILE": drel_pid_file,
        "MOCK_CALL_LOG": drel_call_log,
    }
    drel_entry["exposure"] = "direct"
    root_with_drel = json.loads(json.dumps(before_drel_root))
    root_with_drel["servers"]["drel"] = drel_entry
    write_mcp_root(ctx, root_with_drel)
    with open(ctx.config_path, "r", encoding="utf-8") as f:
        cfg_before_dr = f.read()
    p_dr_mcp = ctx.cli(["daemon", "reload"], timeout=60)
    with open(ctx.config_path, "r", encoding="utf-8") as f:
        cfg_after_dr = f.read()
    drel_pid = None
    drel_ready = False
    dl_drel = time.monotonic() + 15.0
    while time.monotonic() < dl_drel:
        lst_drel = mcp_list(ctx)
        s_drel = server_by_name(lst_drel, "drel")
        info_drel = read_pid_file(drel_pid_file)
        if info_drel and info_drel.get("pid") and pid_status(int(info_drel["pid"])) == "alive":
            drel_pid = int(info_drel["pid"])
            ctx.known_pids.add(drel_pid)
            if s_drel and s_drel.get("state") == "ready":
                drel_ready = True
                break
        time.sleep(0.3)
    std_pid_during_drel = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    check(
        "1.12 daemon reload reloads mcp.toml when config.toml unchanged (adds drel, keeps std PID)",
        p_dr_mcp.returncode == 0
        and "MCP reloaded" in p_dr_mcp.stdout
        and cfg_before_dr == cfg_after_dr
        and drel_ready
        and drel_pid is not None
        and pid_status(drel_pid) == "alive"
        and std_pid_during_drel == std_pid_before_drel,
        f"rc={p_dr_mcp.returncode} out={p_dr_mcp.stdout[-300:]!r} err={p_dr_mcp.stderr[-300:]!r} drel_ready={drel_ready} drel_pid={drel_pid} std_pid={std_pid_during_drel} vs {std_pid_before_drel}",
    )

    # 1.13 daemon reload 遇坏插件包：rc=0、坏包旧 server（drel）被隔离关闭、好包（std）保留且不泄密
    drel_secret = "sk-drel-secret-999888"
    with open(plugin_mcp_file(ctx, "drel"), "w", encoding="utf-8") as f:
        f.write(
            f'[servers.drel]\nenv = {{ T = "{drel_secret}" }}\nbad = = "{drel_secret}"\n'
        )
    p_dr_bad = ctx.cli(["daemon", "reload"], timeout=60)
    lst_after_bad_dr = mcp_list(ctx)
    s_drel_bad = server_by_name(lst_after_bad_dr, "drel")
    cfg_err_dr_bad = str(lst_after_bad_dr.get("config_error") or "")
    drel_closed = drel_pid is not None and pid_status(drel_pid) != "alive"
    check(
        "1.13 daemon reload with bad plugin mcp.toml: rc=0, bad pkg removed without secret leak, good std PID kept",
        p_dr_bad.returncode == 0
        and drel_secret not in ((p_dr_bad.stdout or "") + (p_dr_bad.stderr or "") + cfg_err_dr_bad)
        and "drel/mcp.toml" in cfg_err_dr_bad
        and s_drel_bad is None
        and drel_closed
        and (read_pid_file(ctx.std_pid_file) or {}).get("pid") == std_pid_before_drel,
        f"rc={p_dr_bad.returncode} cfg_err={cfg_err_dr_bad[:120]!r} drel_in_list={s_drel_bad is not None} drel_alive={not drel_closed} err={(p_dr_bad.stderr or '')[-250:]!r}",
    )

    # 1.14 恢复好配置后再次 daemon reload：config_error 清除且不复活已移除的 drel，std 仍不动
    write_mcp_root(ctx, before_drel_root)
    p_dr_restore = ctx.cli(["daemon", "reload"], timeout=60)
    lst_restored = mcp_list(ctx)
    s_drel_gone = server_by_name(lst_restored, "drel") is None
    drel_gone = drel_pid is not None and pid_status(drel_pid) != "alive"
    std_pid_final = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    check(
        "1.14 daemon reload after restoring good plugin files clears config_error, keeps drel closed and std PID",
        p_dr_restore.returncode == 0
        and lst_restored.get("config_error") is None
        and s_drel_gone
        and drel_gone
        and std_pid_final == std_pid_before_drel,
        f"rc={p_dr_restore.returncode} cfg_err={lst_restored.get('config_error')} drel_in_list={not s_drel_gone} drel_pid_status={pid_status(drel_pid) if drel_pid else None} std_pid={std_pid_final}",
    )

    # 1.15 mcp reconnect 传空白名字报错且绝不触发 reconnect --all
    p_blank = ctx.cli(["mcp", "reconnect", " "], timeout=15)
    check(
        "1.15 mcp reconnect blank name exits non-zero and does not restart std",
        p_blank.returncode != 0 and std_pid_final is not None and (read_pid_file(ctx.std_pid_file) or {}).get("pid") == std_pid_final,
        f"rc={p_blank.returncode} std_pid_after={(read_pid_file(ctx.std_pid_file) or {}).get('pid')} std_pid_before={std_pid_final}",
    )


# ─────────────────────────────────────────────────────────────────────────────
# 场景 2：Defer 激活、执行闸与顶层投影（含 system_tools 投影验证）
# ─────────────────────────────────────────────────────────────────────────────
def scenario_2(ctx, http_state):
    sid = create_session(ctx, auto_approve_level="caution")
    env_probe_before = call_log_count(ctx, name="env_probe")
    send_and_wait(ctx, sid, "[CASE_GATE] exercise defer gate", "CASE_GATE", timeout=60.0)

    msgs = read_jsonl(ctx, sid)
    reqs = MODEL_STATE.reqs_for_tag("CASE_GATE")
    assistant_texts = [msg_text(m) for m in msgs if m.get("role") == "assistant"]
    check(
        "2.1 CASE_GATE session completes with GATE_DONE",
        any("GATE_DONE" in t for t in assistant_texts),
        f"assistant_texts={assistant_texts[-3:]} model_reqs={len(reqs)}",
    )

    t0 = top_tool_names(reqs[0]) if len(reqs) >= 1 else []
    t1 = top_tool_names(reqs[1]) if len(reqs) >= 2 else []
    check(
        "2.2 top-level tools gate: req1 has tool_search without mcp__std__echo; req2 adds mcp__std__echo",
        len(reqs) >= 2
        and "tool_search" in t0
        and "mcp__std__echo" not in t0
        and "mcp__std__echo" in t1,
        f"n_reqs={len(reqs)} req1_has_search={'tool_search' in t0} req1_has_echo={'mcp__std__echo' in t0} req2_has_echo={'mcp__std__echo' in t1}",
    )

    tm_s = tool_msg_by_call_id(msgs, "call_s")
    adds = parse_meta_additions(tm_s) if tm_s else None
    premise_ok = isinstance(adds, list) and "mcp__std__echo" in adds and "mcp__std__env_probe" not in adds
    check(
        "2.3 tool_search _meta.tool_additions unlocks mcp__std__echo only (not env_probe)",
        premise_ok,
        f"adds={adds} search_text={msg_text(tm_s)[:400] if tm_s else None}",
    )

    tm_e = tool_msg_by_call_id(msgs, "call_early")
    tm_p = tool_msg_by_call_id(msgs, "call_probe")
    check(
        "2.4 call_early and call_probe paired with gate error results mentioning tool_search",
        tm_e is not None
        and "tool_search" in msg_text(tm_e)
        and tool_error_flag(tm_e) is True
        and tm_p is not None
        and "tool_search" in msg_text(tm_p)
        and tool_error_flag(tm_p) is True,
        f"early_text={msg_text(tm_e)[:250] if tm_e else None} probe_text={msg_text(tm_p)[:250] if tm_p else None}",
    )

    n_ok_echo = call_log_count(ctx, "echo", "AFTER_SEARCH_OK")
    n_early_echo = call_log_count(ctx, "echo", "EARLY_SHOULD_NOT_RUN")
    n_probe = call_log_count(ctx, name="env_probe") - env_probe_before
    check(
        "2.5 MOCK_CALL_LOG: only AFTER_SEARCH_OK echo ran; EARLY & env_probe never reached server",
        n_ok_echo == 1 and n_early_echo == 0 and n_probe == 0,
        f"AFTER_SEARCH_OK={n_ok_echo} EARLY_SHOULD_NOT_RUN={n_early_echo} env_probe_delta={n_probe}",
    )

    # 2b. system_tools 线协议投影（改 config.toml tool_support 后 daemon reload，新会话验证）
    with open(ctx.config_path, "r", encoding="utf-8") as f:
        orig_cfg = f.read()
    try:
        with open(ctx.config_path, "w", encoding="utf-8") as f:
            f.write(render_config_toml(ctx, tool_support="system_tools"))
        p_dr = ctx.cli(["daemon", "reload"], timeout=20)
        check("2.6 daemon reload for tool_support=system_tools rc=0", p_dr.returncode == 0, f"rc={p_dr.returncode} err={p_dr.stderr[-300:]}")

        sid_sys = create_session(ctx, auto_approve_level="caution")
        send_and_wait(ctx, sid_sys, "[CASE_SYS_TOOLS] system_tools projection", "CASE_SYS_TOOLS", timeout=60.0)
        reqs_s = MODEL_STATE.reqs_for_tag("CASE_SYS_TOOLS")
        msgs_s = read_jsonl(ctx, sid_sys)
        done_s = any("SYS_TOOLS_DONE" in msg_text(m) for m in msgs_s if m.get("role") == "assistant")
        check(
            "2.7 system_tools session executes unlocked mcp__std__echo and finishes",
            done_s and call_log_count(ctx, "echo", "SYS_TOOLS_AFTER_SEARCH") == 1,
            f"done={done_s} echo_calls={call_log_count(ctx, 'echo', 'SYS_TOOLS_AFTER_SEARCH')}",
        )

        proj_ok = False
        proj_detail = f"n_reqs={len(reqs_s)}"
        if len(reqs_s) >= 2:
            r0_tools = top_tool_names(reqs_s[0])
            r1_tools = top_tool_names(reqs_s[1])
            m1 = reqs_s[1].get("messages") or []
            sys_deltas = [
                (i, m)
                for i, m in enumerate(m1)
                if isinstance(m, dict) and m.get("role") == "system" and "tools" in m
            ]
            target_deltas = [
                (i, m)
                for i, m in sys_deltas
                if "mcp__std__echo" in [((t.get("function") or {}).get("name")) for t in (m.get("tools") or [])]
            ]
            strict_shape = all(set(m.keys()) == {"role", "tools"} for _, m in sys_deltas)
            search_tool_idx = next(
                (i for i, m in enumerate(m1) if m.get("role") == "tool"), None
            )
            pos_ok = False
            if target_deltas and search_tool_idx is not None:
                di = target_deltas[0][0]
                prev = m1[di - 1] if di > 0 else {}
                prev_is_assistant_calls = prev.get("role") == "assistant" and bool(prev.get("tool_calls"))
                pos_ok = di > search_tool_idx and not prev_is_assistant_calls
            proj_ok = (
                "tool_search" in r0_tools
                and "mcp__std__echo" not in r0_tools
                and "mcp__std__echo" not in r1_tools
                and bool(target_deltas)
                and strict_shape
                and pos_ok
            )
            proj_detail = (
                f"r0_has_echo={'mcp__std__echo' in r0_tools} r1_top_has_echo={'mcp__std__echo' in r1_tools} "
                f"delta_count={len(target_deltas)} strict_shape={strict_shape} pos_ok={pos_ok} search_tool_idx={search_tool_idx}"
            )
        check(
            "2.8 system_tools wire projection: baseline top-level without unlocked tool + strict {role,tools} delta after tool results",
            proj_ok,
            proj_detail,
        )
    finally:
        with open(ctx.config_path, "w", encoding="utf-8") as f:
            f.write(render_config_toml(ctx, tool_support="none"))
        p_dr2 = ctx.cli(["daemon", "reload"], timeout=20)
        check("2.9 restore tool_support=none daemon reload rc=0", p_dr2.returncode == 0, f"rc={p_dr2.returncode}")


# ─────────────────────────────────────────────────────────────────────────────
# 场景 3：Streamable HTTP + header ${VAR} 展开 + 404 不重发
# ─────────────────────────────────────────────────────────────────────────────
def scenario_3(ctx, http_state):
    sid = create_session(ctx, auto_approve_level="caution")
    send_and_wait(ctx, sid, "[CASE_HTTP] call http echo", "CASE_HTTP", timeout=60.0)

    msgs = read_jsonl(ctx, sid)
    tm_http = tool_msg_by_args(msgs, "mcp__httpd__echo", "from_e2e")
    unlocked_http = any(
        m.get("role") == "tool" and "mcp__httpd__echo" in (parse_meta_additions(m) or [])
        for m in msgs
    )
    check(
        "3.1 HTTP echo SSE roundtrip: search unlocks mcp__httpd__echo, result http:from_e2e, HTTP_DONE",
        tm_http is not None
        and "http:from_e2e" in msg_text(tm_http)
        and tool_error_flag(tm_http) is False
        and unlocked_http
        and any("HTTP_DONE" in msg_text(m) for m in msgs if m.get("role") == "assistant"),
        f"tool_text={msg_text(tm_http)[:200] if tm_http else None} is_err={tool_error_flag(tm_http) if tm_http else None} unlocked={unlocked_http}",
    )

    recs = http_state.snapshot()
    echo_calls = [
        r
        for r in recs
        if r["method"] == "POST"
        and (r["json"] or {}).get("method") == "tools/call"
        and ((r["json"].get("params") or {}).get("name")) == "echo"
        and ((r["json"].get("params") or {}).get("arguments") or {}).get("text") == "from_e2e"
    ]
    list_calls = [
        r
        for r in recs
        if r["method"] == "POST" and (r["json"] or {}).get("method") == "tools/list"
    ]
    auth_ok = bool(echo_calls) and all(
        r["headers"].get("authorization") == "Bearer e2e-secret-token-12345" for r in echo_calls
    )
    sess_ok = bool(echo_calls) and all(
        (r["headers"].get("mcp-session-id") or "").startswith("test-session-") for r in echo_calls
    )
    check(
        "3.2 HTTP Authorization Bearer ${E2E_HTTP_TOKEN} expanded and Mcp-Session-Id sent on tools/call",
        auth_ok and sess_ok,
        f"echo_calls={len(echo_calls)} auth_ok={auth_ok} sess_ok={sess_ok} sample_headers={echo_calls[0]['headers'] if echo_calls else None}",
    )
    list_headers_ok = bool(list_calls) and all(
        r["headers"].get("authorization") == "Bearer e2e-secret-token-12345"
        and (r["headers"].get("mcp-session-id") or "").startswith("test-session-")
        for r in list_calls
    )
    check(
        "3.3 HTTP tools/list SSE decoded and carries session/auth headers",
        list_headers_ok and tm_http is not None,
        f"tools/list count={len(list_calls)} headers_ok={list_headers_ok} (tools/list & tools/call responses are text/event-stream)",
    )

    # 404 不重发当前调用；下一次全新调用前自动重连初始化（会话已真失效）
    prior_call_sessions = [
        r["headers"].get("mcp-session-id")
        for r in http_state.snapshot()
        if r["method"] == "POST" and (r["json"] or {}).get("method") == "tools/call"
    ]
    old_session_id = prior_call_sessions[-1] if prior_call_sessions else None
    http_state.set_fail_next_404(True)
    calls_before = http_state.count_rpc("tools/call")
    init_before = http_state.count_rpc("initialize")
    send_and_wait(ctx, sid, "[CASE_HTTP_404] trigger 404", "CASE_HTTP_404", timeout=60.0)
    calls_after = http_state.count_rpc("tools/call")
    init_after = http_state.count_rpc("initialize")
    flag_consumed = not http_state.get_fail_next_404()

    check(
        "3.4 HTTP 404 does NOT retry tools/call within failing turn",
        calls_after - calls_before == 1 and init_after == init_before and flag_consumed,
        f"tools/call delta={calls_after - calls_before} (expected 1), initialize delta={init_after - init_before} (expected 0), flag_consumed={flag_consumed}",
    )

    tm_404 = tool_msg_by_args(read_jsonl(ctx, sid), "mcp__httpd__echo", "should_404")
    done_404 = any("DONE_404" in msg_text(m) for m in read_jsonl(ctx, sid) if m.get("role") == "assistant")
    check(
        "3.5 model received error tool result for 404 and finished turn (DONE_404)",
        tm_404 is not None and tool_error_flag(tm_404) is True and len(msg_text(tm_404)) > 0 and done_404,
        f"tool_err={tool_error_flag(tm_404) if tm_404 else None} text={msg_text(tm_404)[:300] if tm_404 else None} done={done_404}",
    )

    sid_rec = create_session(ctx, auto_approve_level="caution")
    calls_b4_rec = http_state.count_rpc("tools/call")
    init_b4_rec = http_state.count_rpc("initialize")
    send_and_wait(ctx, sid_rec, "[CASE_HTTP_AFTER_404] recover after 404", "CASE_HTTP_AFTER_404", timeout=60.0)
    calls_rec = http_state.count_rpc("tools/call") - calls_b4_rec
    init_rec = http_state.count_rpc("initialize") - init_b4_rec
    all_reqs_now = http_state.snapshot()
    recent_tool_calls = []
    tc_seen = 0
    for r in all_reqs_now:
        if r["method"] == "POST" and (r["json"] or {}).get("method") == "tools/call":
            tc_seen += 1
            if tc_seen > calls_b4_rec:
                recent_tool_calls.append(r)
    new_sess_ids = {(r["headers"].get("mcp-session-id")) for r in recent_tool_calls}
    tm_rec = tool_msg_by_args(read_jsonl(ctx, sid_rec), "mcp__httpd__echo", "after_404_recovery")
    done_rec = any("DONE_AFTER_404" in msg_text(m) for m in read_jsonl(ctx, sid_rec) if m.get("role") == "assistant")
    with http_state.lock:
        old_invalidated = old_session_id in http_state.invalidated_sessions
    check(
        "3.6 next fresh call after HTTP 404 re-initializes once with new session and succeeds",
        calls_rec == 1
        and init_rec == 1
        and len(new_sess_ids) == 1
        and None not in new_sess_ids
        and old_session_id not in new_sess_ids
        and old_invalidated
        and tm_rec is not None
        and not tool_error_flag(tm_rec)
        and "http:after_404_recovery" in msg_text(tm_rec)
        and done_rec,
        f"tools/call delta={calls_rec} init delta={init_rec} new_sessions={new_sess_ids} old_invalidated={old_invalidated} tool_err={tool_error_flag(tm_rec) if tm_rec else None} done={done_rec}",
    )


# ─────────────────────────────────────────────────────────────────────────────
# 场景 4：权限链（caution + safe 非 yolo 拒绝 / yolo 批准 / remember 按工具名记住）
# ─────────────────────────────────────────────────────────────────────────────
def scenario_4(ctx, http_state):
    # 4a 非 yolo 拒绝
    p_deny = ctx.cli(
        ["run", "--timeout", "90", "--format", "json", "-d", ctx.work_dir, "[CASE_PERM] permission deny"],
        timeout=120,
    )
    deny_json = None
    try:
        deny_json = json.loads(p_deny.stdout)
    except Exception:
        try:
            s = p_deny.stdout
            deny_json = json.loads(s[s.index("{"): s.rindex("}") + 1])
        except Exception:
            pass
    sid_deny = deny_json.get("session_id") if isinstance(deny_json, dict) else None
    check(
        "4.1 non-yolo yomi run exits 0 with status completed",
        p_deny.returncode == 0 and isinstance(deny_json, dict) and deny_json.get("status") == "completed" and bool(sid_deny),
        f"rc={p_deny.returncode} status={deny_json and deny_json.get('status')} stdout={p_deny.stdout[-500:]!r} stderr={p_deny.stderr[-500:]!r}",
    )
    n_deny_server = call_log_count(ctx, "echo", "PERM_DENY_MARKER_123")
    check(
        "4.2 denied PERM_DENY_MARKER_123 never reaches MCP server",
        n_deny_server == 0,
        f"server PERM_DENY_MARKER_123 count={n_deny_server}",
    )
    msgs_deny = read_jsonl(ctx, sid_deny) if sid_deny else []
    tm_deny = tool_msg_by_args(msgs_deny, "mcp__std__echo", "PERM_DENY_MARKER_123") if msgs_deny else None
    search_before_deny = any(
        m.get("role") == "tool" and "mcp__std__echo" in (parse_meta_additions(m) or [])
        for m in msgs_deny
    )
    check(
        "4.3 denied echo has paired permission-denied error result after prior tool_search unlock",
        tm_deny is not None
        and tool_error_flag(tm_deny) is True
        and "Permission denied" in msg_text(tm_deny)
        and search_before_deny,
        f"text={msg_text(tm_deny)[:250] if tm_deny else None} tool_err={tool_error_flag(tm_deny) if tm_deny else None} search_unlocked={search_before_deny}",
    )

    # 4b yolo 批准
    p_allow = ctx.cli(
        ["run", "--yolo", "--timeout", "90", "--format", "json", "-d", ctx.work_dir, "[CASE_PERM_YOLO] permission allow"],
        timeout=120,
    )
    allow_json = None
    try:
        allow_json = json.loads(p_allow.stdout)
    except Exception:
        try:
            s = p_allow.stdout
            allow_json = json.loads(s[s.index("{"): s.rindex("}") + 1])
        except Exception:
            pass
    sid_allow = allow_json.get("session_id") if isinstance(allow_json, dict) else None
    n_allow_server = call_log_count(ctx, "echo", "PERM_ALLOW_MARKER_456")
    msgs_allow = read_jsonl(ctx, sid_allow) if sid_allow else []
    tm_allow = tool_msg_by_args(msgs_allow, "mcp__std__echo", "PERM_ALLOW_MARKER_456") if msgs_allow else None
    check(
        "4.4 yolo yomi run approves echo: PERM_ALLOW_MARKER_456 executed once and succeeded",
        p_allow.returncode == 0
        and isinstance(allow_json, dict)
        and allow_json.get("status") == "completed"
        and n_allow_server == 1
        and tm_allow is not None
        and tool_error_flag(tm_allow) is False
        and "PERM_ALLOW_MARKER_456" in msg_text(tm_allow),
        f"rc={p_allow.returncode} status={allow_json and allow_json.get('status')} server_count={n_allow_server} tool_text={msg_text(tm_allow)[:150] if tm_allow else None} stderr={p_allow.stderr[-400:]}",
    )

    # 4c remember=true 按工具名记住
    sid_rem = create_session(ctx, auto_approve_level="safe")
    ev_proc = subprocess.Popen(
        [ctx.yomi, "events", "-s", sid_rem],
        env=ctx.env(),
        cwd=ctx.work_dir,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
        start_new_session=True,
    )
    ctx.extra_procs.append(ev_proc)
    ev_rows = []
    ev_lock = threading.Lock()

    def _reader():
        try:
            for line in ev_proc.stdout:
                line = line.strip()
                if not line:
                    continue
                try:
                    obj = json.loads(line)
                except Exception:
                    continue
                with ev_lock:
                    ev_rows.append(obj)
        except Exception:
            pass

    t_reader = threading.Thread(target=_reader, daemon=True)
    t_reader.start()

    perm_found = False
    approve_ok = False
    t1_idle = t2_idle = False
    perm_ids = []
    try:
        time.sleep(1.0)
        before1 = len(read_jsonl(ctx, sid_rem))
        send_msg(ctx, sid_rem, "[CASE_REMEMBER] first turn")

        first_req = None
        dl = time.monotonic() + 30.0
        while time.monotonic() < dl:
            with ev_lock:
                perms = [
                    p
                    for row in ev_rows
                    for p in extract_perm_requests(row)
                    if p.get("tool_name") == "mcp__std__echo"
                ]
            if perms:
                first_req = perms[0]
                break
            time.sleep(0.1)
        perm_found = first_req is not None
        if first_req is not None:
            try:
                ctx.rpc(
                    "command",
                    {
                        "session_id": sid_rem,
                        "cmd": {
                            "type": "response",
                            "req_id": first_req["req_id"],
                            "approved": True,
                            "remember": True,
                        },
                    },
                    timeout=15,
                )
                approve_ok = True
            except Exception as e:
                approve_ok = False
                print(f"approve rpc error: {e}", flush=True)
            # 等第一轮 idle（以 JSONL 至少新增 user+若干条为准）
            t1_idle = wait_idle(ctx, sid_rem, timeout=60.0, initial_sleep=2.0, min_new_msgs=4, before_count=before1)
            before2 = len(read_jsonl(ctx, sid_rem))
            send_msg(ctx, sid_rem, "[CASE_REMEMBER_2] second turn")
            t2_idle = wait_idle(ctx, sid_rem, timeout=60.0, initial_sleep=2.0, min_new_msgs=2, before_count=before2)
            time.sleep(1.0)
            with ev_lock:
                perms_all = [
                    p
                    for row in ev_rows
                    for p in extract_perm_requests(row)
                    if p.get("tool_name") == "mcp__std__echo"
                ]
            perm_ids = [p.get("req_id") for p in perms_all]
    finally:
        stop_popen_group(ev_proc, term_timeout=3.0)
        if ev_proc in ctx.extra_procs:
            ctx.extra_procs.remove(ev_proc)

    check(
        "4.5 remember flow: first permission_request approved(remember=true) and both turns reach idle",
        perm_found and approve_ok and t1_idle and t2_idle,
        f"perm_found={perm_found} approve_ok={approve_ok} t1_idle={t1_idle} t2_idle={t2_idle}",
    )
    check(
        "4.6 remember=true auto-approves second mcp__std__echo call without new permission_request",
        len(perm_ids) == 1,
        f"permission_request count for mcp__std__echo={len(perm_ids)} req_ids={perm_ids}",
    )
    n_rem1 = call_log_count(ctx, "echo", "REM_1")
    n_rem2 = call_log_count(ctx, "echo", "REM_2")
    check(
        "4.7 REM_1 and REM_2 each executed exactly once on MCP server",
        n_rem1 == 1 and n_rem2 == 1,
        f"REM_1={n_rem1} REM_2={n_rem2}",
    )


# ─────────────────────────────────────────────────────────────────────────────
# 场景 5：Hook 否决与 tool_blocklist
# ─────────────────────────────────────────────────────────────────────────────
def scenario_5(ctx, http_state):
    hook_dir = os.path.join(ctx.data_dir, "hooks", "pre_tool_use")
    os.makedirs(hook_dir, exist_ok=True)
    hook_path = os.path.join(hook_dir, "10-mcp-guard")
    hook_script = (
        "#!/bin/sh\n"
        "if python3 -c 'import sys, json; data = sys.stdin.read(); d = json.loads(data) if data.strip() else {}; sys.exit(0 if d.get(\"tool_name\") == \"mcp__std__fail_tool\" else 1)'; then\n"
        "    echo 'blocked by mcp guard' >&2\n"
        "    exit 2\n"
        "fi\n"
        "exit 0\n"
    )
    with open(hook_path, "w", encoding="utf-8") as f:
        f.write(hook_script)
    os.chmod(hook_path, 0o755)

    ft_before = call_log_count(ctx, name="fail_tool")
    sid_hook = create_session(ctx, auto_approve_level="safe")
    hook_err = None
    try:
        # auto_approve_level=safe：若 hook 未在权限前否决，caution 工具会卡权限审批导致超时。
        send_and_wait(ctx, sid_hook, "[CASE_HOOK] invoke fail_tool", "CASE_HOOK", timeout=45.0, initial_sleep=1.5)
    except Exception as e:
        hook_err = str(e)
    msgs_h = read_jsonl(ctx, sid_hook)
    tm_fail = tool_msg_by_args(msgs_h, "mcp__std__fail_tool", "")
    fail_unlocked = any(
        m.get("role") == "tool" and "mcp__std__fail_tool" in (parse_meta_additions(m) or [])
        for m in msgs_h
    )
    check(
        "5.1 hook vetoes mcp__std__fail_tool before permission: turn idle without prompt, tool error has hook reason",
        hook_err is None
        and fail_unlocked
        and tm_fail is not None
        and tool_error_flag(tm_fail) is True
        and "blocked by mcp guard" in msg_text(tm_fail)
        and "[hook:" in msg_text(tm_fail),
        f"err={hook_err} unlocked={fail_unlocked} text={msg_text(tm_fail)[:300] if tm_fail else None} tool_err={tool_error_flag(tm_fail) if tm_fail else None}",
    )
    ft_after = call_log_count(ctx, name="fail_tool")
    check(
        "5.2 hook-denied fail_tool never reaches MCP server (0 calls)",
        ft_after - ft_before == 0,
        f"fail_tool server call delta={ft_after - ft_before}",
    )
    try:
        os.remove(hook_path)
    except OSError:
        pass

    # tool_blocklist
    try:
        with open(ctx.config_path, "w", encoding="utf-8") as f:
            f.write(render_config_toml(ctx, tool_support="none", tool_blocklist=["^mcp__std__env_probe$"]))
        p_dr = ctx.cli(["daemon", "reload"], timeout=20)
        check("5.3 daemon reload with tool_blocklist env_probe rc=0", p_dr.returncode == 0, f"rc={p_dr.returncode} err={p_dr.stderr[-300:]}")

        env_before = call_log_count(ctx, name="env_probe")
        sid_bl = create_session(ctx, auto_approve_level="dangerous")
        send_and_wait(ctx, sid_bl, "[CASE_BLOCKLIST] try env_probe", "CASE_BLOCKLIST", timeout=45.0, initial_sleep=1.5)
        msgs_bl = read_jsonl(ctx, sid_bl)
        tm_bs = tool_msg_by_args(msgs_bl, "tool_search", "Inspect child environment")
        bs_adds = parse_meta_additions(tm_bs) if tm_bs else None
        bl_search_clean = (
            tm_bs is not None
            and "env_probe" not in msg_text(tm_bs)
            and "mcp__std__env_probe" not in (bs_adds or [])
        )
        check(
            "5.4 tool_search excludes blocklisted mcp__std__env_probe from text and _meta additions",
            bl_search_clean,
            f"search_text={msg_text(tm_bs)[:300] if tm_bs else None} additions={bs_adds}",
        )

        tm_bp = tool_msg_by_args(msgs_bl, "mcp__std__env_probe", "")
        env_after = call_log_count(ctx, name="env_probe")
        check(
            "5.5 blocklisted env_probe never executes on server and direct call gets error result",
            env_after - env_before == 0 and tm_bp is not None and tool_error_flag(tm_bp) is True,
            f"env_probe server delta={env_after - env_before} call_err={tool_error_flag(tm_bp) if tm_bp else None} call_text={msg_text(tm_bp)[:200] if tm_bp else None}",
        )
    finally:
        with open(ctx.config_path, "w", encoding="utf-8") as f:
            f.write(render_config_toml(ctx, tool_support="none", tool_blocklist=[]))
        p_dr2 = ctx.cli(["daemon", "reload"], timeout=20)
        check("5.6 restore tool_blocklist=[] daemon reload rc=0", p_dr2.returncode == 0, f"rc={p_dr2.returncode}")


# ─────────────────────────────────────────────────────────────────────────────
# 场景 6：输出映射（大输出截断落盘 + rich_content 多块映射）
# ─────────────────────────────────────────────────────────────────────────────
def scenario_6(ctx, http_state):
    sid_big = create_session(ctx, auto_approve_level="caution")
    send_and_wait(ctx, sid_big, "[CASE_BIG_OUTPUT] big output spill", "CASE_BIG_OUTPUT", timeout=60.0)
    msgs_b = read_jsonl(ctx, sid_big)
    tm_big = tool_msg_by_args(msgs_b, "mcp__std__big_output", "")
    txt = msg_text(tm_big) if tm_big else ""
    m = re.search(r"Full output:\s*([^\]\n]+)", txt)
    spill_path = m.group(1).strip() if m else None

    check(
        "6.1 big_output tool result truncated (<60000 chars) with Full output path and is_error=False",
        tm_big is not None
        and tool_error_flag(tm_big) is False
        and "Output truncated" in txt
        and spill_path is not None
        and len(txt) < 20000
        and txt.startswith("BIG_HEAD_MARKER"),
        f"len(text)={len(txt)} has_notice={'Output truncated' in txt} spill_path={spill_path} tool_err={tool_error_flag(tm_big) if tm_big else None}",
    )

    spill_ok = False
    spill_detail = f"spill_path={spill_path}"
    if spill_path and os.path.isfile(spill_path):
        with open(spill_path, "r", encoding="utf-8") as f:
            full = f.read()
        spill_ok = (
            len(full) >= 60000
            and full.startswith("BIG_HEAD_MARKER")
            and full.endswith("BIG_TAIL_MARKER")
            and "BIG_HEAD_MARKER" in full
            and "BIG_TAIL_MARKER" in full
        )
        spill_detail = f"file exists, len={len(full)}, head_ok={full.startswith('BIG_HEAD_MARKER')}, tail_ok={full.endswith('BIG_TAIL_MARKER')}"
    else:
        spill_detail += " file missing"
    check("6.2 spill file exists with full >=60000 chars containing BIG_HEAD_MARKER and BIG_TAIL_MARKER", spill_ok, spill_detail)

    reqs_b = MODEL_STATE.reqs_for_tag("CASE_BIG_OUTPUT")
    model_tm_txt = None
    if tm_big is not None:
        cid = tm_big.get("tool_call_id")
        for r in reqs_b:
            for m in r.get("messages") or []:
                if m.get("role") == "tool" and m.get("tool_call_id") == cid:
                    model_tm_txt = msg_text(m)
    done_big = any("BIG_DONE" in msg_text(m) for m in msgs_b if m.get("role") == "assistant")
    check(
        "6.3 subsequent model request receives truncated tool result (<60000, with Full output path) and model finishes",
        model_tm_txt is not None and len(model_tm_txt) < 20000 and "Full output:" in model_tm_txt and done_big,
        f"model_tool_text_len={len(model_tm_txt) if model_tm_txt is not None else None} done={done_big}",
    )

    # rich_content
    sid_rich = create_session(ctx, auto_approve_level="caution")
    send_and_wait(ctx, sid_rich, "[CASE_RICH] rich content mapping", "CASE_RICH", timeout=60.0)
    msgs_r = read_jsonl(ctx, sid_rich)
    tm_rich = tool_msg_by_args(msgs_r, "mcp__std__rich_content", "")
    rtxt = msg_text(tm_rich) if tm_rich else ""
    has_all_rich = all(s in rtxt for s in ("rich text", "[resource: file:///a.txt]", "link1"))
    check(
        "6.4 rich_content result maps text/resource/resource_link and suppresses structuredContent fallback, is_error=False",
        tm_rich is not None
        and tool_error_flag(tm_rich) is False
        and has_all_rich
        and "should_not_appear" not in rtxt,
        f"tool_err={tool_error_flag(tm_rich) if tm_rich else None} text_preview={rtxt[:500]!r}",
    )

    reqs_r = MODEL_STATE.reqs_for_tag("CASE_RICH")
    model_rtxt = None
    if tm_rich is not None:
        cid = tm_rich.get("tool_call_id")
        for r in reqs_r:
            for m in r.get("messages") or []:
                if m.get("role") == "tool" and m.get("tool_call_id") == cid:
                    model_rtxt = msg_text(m)
    done_rich = any("RICH_DONE" in msg_text(m) for m in msgs_r if m.get("role") == "assistant")
    check(
        "6.5 model receives mapped rich text without should_not_appear and completes normally (RICH_DONE)",
        model_rtxt is not None
        and all(s in model_rtxt for s in ("rich text", "[resource: file:///a.txt]", "link1"))
        and "should_not_appear" not in model_rtxt
        and done_rich,
        f"model_has_all={model_rtxt is not None and all(s in model_rtxt for s in ('rich text', '[resource: file:///a.txt]', 'link1'))} done={done_rich}",
    )


# ─────────────────────────────────────────────────────────────────────────────
# 场景 7：取消、崩溃恢复与 tools/list_changed 动态目录刷新
# ─────────────────────────────────────────────────────────────────────────────
def scenario_7(ctx, http_state):
    # 7a 取消 slow_tool
    if os.path.exists(ctx.std_slow_mark):
        os.remove(ctx.std_slow_mark)
    sid_slow = create_session(ctx, auto_approve_level="caution")
    send_msg(ctx, sid_slow, "[CASE_SLOW] run slow tool then cancel")
    mark_seen = False
    dl = time.monotonic() + 25.0
    while time.monotonic() < dl:
        if os.path.exists(ctx.std_slow_mark) and os.path.getsize(ctx.std_slow_mark) > 0:
            mark_seen = True
            break
        time.sleep(0.1)
    slow_server_pid = None
    if mark_seen:
        try:
            slow_server_pid = int(open(ctx.std_slow_mark, "r").read().strip())
        except Exception:
            slow_server_pid = None

    cancel_rc = None
    idle_after_cancel = False
    if mark_seen:
        p_cancel = ctx.cli(["session", "cancel", "-s", sid_slow], timeout=15)
        cancel_rc = p_cancel.returncode
        dl2 = time.monotonic() + 15.0
        while time.monotonic() < dl2:
            try:
                if get_phase(ctx, sid_slow) == "idle":
                    idle_after_cancel = True
                    break
            except Exception:
                pass
            time.sleep(0.2)

    check(
        "7.1 slow_tool reached MCP server (MOCK_SLOW_MARK written)",
        mark_seen and call_log_count(ctx, name="slow_tool") >= 1,
        f"mark_seen={mark_seen} server_pid={slow_server_pid} slow_tool_calls={call_log_count(ctx, name='slow_tool')}",
    )
    check(
        "7.2 session cancel rc=0 and phase returns to idle within 15s",
        cancel_rc == 0 and idle_after_cancel,
        f"cancel_rc={cancel_rc} idle_within_15s={idle_after_cancel} phase_now={get_phase(ctx, sid_slow) if mark_seen else None}",
    )

    slow_server_still_alive = pid_status(slow_server_pid) == "alive" if slow_server_pid else False
    sid_health = create_session(ctx, auto_approve_level="caution")
    health_err = None
    try:
        send_and_wait(ctx, sid_health, "[CASE_ECHO_AFTER_CANCEL] verify pool healthy", "CASE_ECHO_AFTER_CANCEL", timeout=45.0)
    except Exception as e:
        health_err = str(e)
    msgs_hc = read_jsonl(ctx, sid_health)
    tm_hc = tool_msg_by_args(msgs_hc, "mcp__std__echo", "ECHO_AFTER_CANCEL_OK")
    check(
        "7.3 after cancel, std server process still alive and mcp__std__echo succeeds",
        health_err is None
        and slow_server_still_alive
        and tm_hc is not None
        and tool_error_flag(tm_hc) is False
        and "ECHO_AFTER_CANCEL_OK" in msg_text(tm_hc),
        f"slow_server_alive={slow_server_still_alive} echo_text={msg_text(tm_hc)[:150] if tm_hc else None} err={health_err}",
    )

    # 7b 崩溃重连：先 reconnect std 让 MOCK_PID_FILE 精确对应池内 stdio 进程，再同会话解锁 echo
    p_rc = ctx.cli(["mcp", "reconnect", "std"], timeout=30)
    require(p_rc.returncode == 0, f"reconnect std before crash test failed: {p_rc.stderr[-300:]}")
    sid_crash = create_session(ctx, auto_approve_level="caution")
    send_and_wait(ctx, sid_crash, "[CASE_CRASH_WARM] unlock and run echo before crash", "CASE_CRASH_WARM", timeout=45.0)
    msgs_c0 = read_jsonl(ctx, sid_crash)
    warm_ok = any("CRASH_WARM_DONE" in msg_text(m) for m in msgs_c0 if m.get("role") == "assistant") and any(
        "mcp__std__echo" in (parse_meta_additions(m) or []) for m in msgs_c0 if m.get("role") == "tool"
    )
    old_pid = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    require(warm_ok and old_pid and pid_status(old_pid) == "alive", f"crash warm failed: warm_ok={warm_ok} old_pid={old_pid}")

    send_and_wait(ctx, sid_crash, "[CASE_CRASH] invoke crash_tool", "CASE_CRASH", timeout=45.0)
    msgs_c1 = read_jsonl(ctx, sid_crash)
    tm_crash = tool_msg_by_args(msgs_c1, "mcp__std__crash_tool", "")

    dl3 = time.monotonic() + 5.0
    while time.monotonic() < dl3 and pid_status(old_pid) == "alive":
        time.sleep(0.1)
    old_died = pid_status(old_pid) in ("dead", "zombie")

    check(
        "7.4 crash_tool returns is_error result without hanging and old server process exited",
        tm_crash is not None and tool_error_flag(tm_crash) is True and len(msg_text(tm_crash)) > 0 and old_died,
        f"tool_err={tool_error_flag(tm_crash) if tm_crash else None} text={msg_text(tm_crash)[:250] if tm_crash else None} old_pid={old_pid} old_status={pid_status(old_pid)}",
    )

    # 同会话跨轮声明保持：直接调已激活的 mcp__std__echo，不再 tool_search
    send_and_wait(ctx, sid_crash, "[CASE_CRASH_ECHO] direct echo after crash", "CASE_CRASH_ECHO", timeout=45.0)
    msgs_c2 = read_jsonl(ctx, sid_crash)
    tm_ce = tool_msg_by_args(msgs_c2, "mcp__std__echo", "AFTER_CRASH_OK")
    reqs_ce = MODEL_STATE.reqs_for_tag("CASE_CRASH_ECHO")
    t_ce0 = top_tool_names(reqs_ce[0]) if reqs_ce else []

    # turn 2 内 assistant 调用的工具名集合
    turn2_names = []
    seen_case2 = False
    for m in msgs_c2:
        if m.get("role") == "user" and "[CASE_CRASH_ECHO]" in msg_text(m):
            seen_case2 = True
        if seen_case2 and m.get("role") == "assistant" and m.get("tool_calls"):
            for tc in m["tool_calls"]:
                turn2_names.append(tc.get("name") or (tc.get("function") or {}).get("name"))

    check(
        "7.5 after crash, already-unlocked echo is declared in top-level tools and executes without re-search",
        tm_ce is not None
        and tool_error_flag(tm_ce) is False
        and "AFTER_CRASH_OK" in msg_text(tm_ce)
        and "mcp__std__echo" in t_ce0
        and "tool_search" not in turn2_names
        and "mcp__std__echo" in turn2_names,
        f"echo_text={msg_text(tm_ce)[:150] if tm_ce else None} declared_echo={'mcp__std__echo' in t_ce0} turn2_calls={turn2_names}",
    )

    new_pid = None
    dl4 = time.monotonic() + 5.0
    while time.monotonic() < dl4:
        new_pid = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
        if new_pid and new_pid != old_pid and pid_status(new_pid) == "alive":
            break
        time.sleep(0.1)
    check(
        "7.6 MCP stdio reconnected with new live PID different from crashed old PID",
        new_pid is not None and new_pid != old_pid and pid_status(new_pid) == "alive" and pid_status(old_pid) != "alive",
        f"old_pid={old_pid} (status {pid_status(old_pid)}) new_pid={new_pid} (status {pid_status(new_pid)})",
    )

    # 7c tools/list_changed 动态刷新
    sid_notify = create_session(ctx, auto_approve_level="caution")
    send_and_wait(ctx, sid_notify, "[CASE_NOTIFY_EMIT] emit tools/list_changed", "CASE_NOTIFY_EMIT", timeout=45.0)
    msgs_n = read_jsonl(ctx, sid_notify)
    tm_notify = tool_msg_by_args(msgs_n, "mcp__std__notify_change", "")
    check(
        "7.7 notify_change executes and emits notifications/tools/list_changed",
        tm_notify is not None and tool_error_flag(tm_notify) is False and "notified" in msg_text(tm_notify),
        f"text={msg_text(tm_notify)[:150] if tm_notify else None} server_notify_calls={call_log_count(ctx, name='notify_change')}",
    )

    found_alc = False
    attempts = 0
    tm_alc = None
    dl5 = time.monotonic() + 10.0
    while time.monotonic() < dl5 and not found_alc:
        attempts += 1
        try:
            send_and_wait(
                ctx,
                sid_notify,
                f"[CASE_LIST_CHANGED] find added_after_change attempt {attempts}",
                "CASE_LIST_CHANGED",
                timeout=20.0,
                initial_sleep=0.8,
            )
        except Exception as e:
            print(f"list_changed poll attempt {attempts} error: {e}", flush=True)
            break
        tm_alc = tool_msg_by_args(read_jsonl(ctx, sid_notify), "mcp__std__added_after_change", "")
        found_alc = (
            call_log_count(ctx, name="added_after_change") >= 1
            and tm_alc is not None
            and tool_error_flag(tm_alc) is False
            and "added_after_change" in msg_text(tm_alc)
        )
        if not found_alc:
            time.sleep(0.2)

    check(
        "7.8 dynamic catalog refresh: tool_search finds added_after_change and executes it within 10s polling",
        found_alc,
        f"attempts={attempts} server_calls={call_log_count(ctx, name='added_after_change')} text={msg_text(tm_alc)[:150] if tm_alc else None}",
    )


# ─────────────────────────────────────────────────────────────────────────────
# 插件 MCP 生命周期：mcp add、extension install/remove 自动热更、命名、${EXT_DIR}、坏包隔离
# ─────────────────────────────────────────────────────────────────────────────
PLUGIN_SRV_PY = r'''#!/usr/bin/env python3
import json
import os
import sys

pid_file = sys.argv[1]
tool_name = sys.argv[2] if len(sys.argv) > 2 else "ping"
with open(pid_file, "w", encoding="utf-8") as f:
    f.write(str(os.getpid()))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        m = json.loads(line)
    except Exception:
        continue
    method = m.get("method")
    mid = m.get("id")
    if method == "initialize":
        params = m.get("params") or {}
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": params.get("protocolVersion", "2025-11-25"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "plugin-srv", "version": "1.0"},
        }})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{
            "name": tool_name,
            "description": "plugin tool " + tool_name,
            "inputSchema": {"type": "object", "properties": {}},
        }]}})
    elif method == "tools/call":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "content": [{"type": "text", "text": "ok:" + str((m.get("params") or {}).get("name"))}],
            "isError": False,
        }})
    elif method == "ping" and mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
'''


def _wait_until(fn, timeout=15.0, interval=0.25):
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        v = fn()
        if v:
            return v
        time.sleep(interval)
    return fn()


def _read_plain_pid(path):
    try:
        with open(path, "r", encoding="utf-8") as f:
            return int(f.read().strip())
    except Exception:
        return None


def scenario_plugin_mcp_lifecycle(ctx, http_state):
    std_pid0 = (read_pid_file(ctx.std_pid_file) or {}).get("pid")

    # P1: yomi mcp add stdio（含 --env）→ 自动安装即生效、默认 deferred
    add_srv = os.path.join(ctx.tmp_root, "plugin_srv_add.py")
    with open(add_srv, "w", encoding="utf-8") as f:
        f.write(PLUGIN_SRV_PY)
    add_pid_file = os.path.join(ctx.tmp_root, "addstd.pid")
    p_add = ctx.cli([
        "mcp", "add", "addstd", "--description", "Add stdio demo",
        "--env", "ADD_TOKEN=tok123456", "--", "python3", add_srv, add_pid_file, "ping_add",
    ], timeout=60)
    add_lst = mcp_list(ctx)
    add_s = server_by_name(add_lst, "addstd") or {}
    add_pid = _wait_until(lambda: _read_plain_pid(add_pid_file))
    if add_pid:
        ctx.known_pids.add(add_pid)
    check(
        "P1 mcp add stdio installs package and auto-applies deferred server",
        p_add.returncode == 0
        and os.path.isfile(os.path.join(ctx.data_dir, "extensions", "addstd", "ext.toml"))
        and os.path.isfile(os.path.join(ctx.data_dir, "extensions", "addstd", "mcp.toml"))
        and add_s.get("state") == "ready"
        and add_s.get("exposure") == "deferred"
        and add_s.get("tool_count") == 1
        and add_s.get("namespace") == "mcp__addstd"
        and add_s.get("description") == "Add stdio demo"
        and add_pid is not None
        and pid_status(add_pid) == "alive"
        and add_lst.get("config_error") is None,
        f"rc={p_add.returncode} err={p_add.stderr[-200:]!r} srv={json.dumps(add_s)[:300]} pid={add_pid}",
    )

    # P2: extension remove addstd → 自动关闭连接并回收 stdio 子进程
    p_rm_add = ctx.cli(["extension", "remove", "addstd"], timeout=60)
    add_gone = _wait_until(lambda: server_by_name(mcp_list(ctx), "addstd") is None, timeout=10)
    add_dead = _wait_until(lambda: add_pid is not None and pid_status(add_pid) != "alive", timeout=10)
    check(
        "P2 extension remove addstd auto-closes server and reaps stdio process",
        p_rm_add.returncode == 0 and bool(add_gone) and bool(add_dead),
        f"rc={p_rm_add.returncode} gone={add_gone} pid_status={pid_status(add_pid) if add_pid else None}",
    )

    # P3: yomi mcp add HTTP (--url) → 安装即 ready，transport=http
    p_add_h = ctx.cli([
        "mcp", "add", "addhttp", "--url", f"http://127.0.0.1:{ctx.http_port}/mcp",
    ], timeout=60)
    h_srv = _wait_until(lambda: (
        lambda s: s if s and s.get("state") == "ready" else None
    )(server_by_name(mcp_list(ctx), "addhttp")), timeout=15)
    check(
        "P3 mcp add --url installs HTTP server and auto-connects ready",
        p_add_h.returncode == 0
        and h_srv is not None
        and h_srv.get("transport") == "http"
        and h_srv.get("exposure") == "deferred"
        and h_srv.get("tool_count") >= 1,
        f"rc={p_add_h.returncode} err={p_add_h.stderr[-200:]!r} srv={json.dumps(h_srv)[:300]}",
    )
    p_rm_h = ctx.cli(["extension", "remove", "addhttp"], timeout=60)
    h_gone = _wait_until(lambda: server_by_name(mcp_list(ctx), "addhttp") is None, timeout=10)
    check("P3b remove addhttp cleans up", p_rm_h.returncode == 0 and bool(h_gone),
          f"rc={p_rm_h.returncode} gone={h_gone}")

    # P4: 多 server 本地源包 extension install（${EXT_DIR} 指向包内脚本、默认 description、多 server 命名）
    src_multi = os.path.join(ctx.tmp_root, "src-multidem")
    os.makedirs(src_multi, exist_ok=True)
    with open(os.path.join(src_multi, "srv.py"), "w", encoding="utf-8") as f:
        f.write(PLUGIN_SRV_PY)
    with open(os.path.join(src_multi, "ext.toml"), "w", encoding="utf-8") as f:
        f.write('[ext]\nname = "multidem"\nversion = "0.1.0"\ndescription = "Multi demo plugin"\n')
    with open(os.path.join(src_multi, "mcp.toml"), "w", encoding="utf-8") as f:
        f.write(
            '[servers.alpha]\ncommand = "python3"\nargs = ["${EXT_DIR}/srv.py", "${EXT_DIR}/alpha.pid", "ta"]\n\n'
            '[servers.beta]\ncommand = "python3"\nargs = ["${EXT_DIR}/srv.py", "${EXT_DIR}/beta.pid", "tb"]\n'
        )
    p_inst = ctx.cli(["extension", "install", src_multi], timeout=90)
    ext_root = os.path.join(ctx.data_dir, "extensions", "multidem")

    def _both_ready():
        lst = mcp_list(ctx)
        a = server_by_name(lst, "multidem-alpha")
        b = server_by_name(lst, "multidem-beta")
        if a and b and a.get("state") == "ready" and b.get("state") == "ready":
            return lst
        return None

    lst_multi = _wait_until(_both_ready, timeout=20)
    a_pid = _read_plain_pid(os.path.join(ext_root, "alpha.pid"))
    b_pid = _read_plain_pid(os.path.join(ext_root, "beta.pid"))
    for p_ in (a_pid, b_pid):
        if p_:
            ctx.known_pids.add(p_)
    a_info = server_by_name(lst_multi or {}, "multidem-alpha") or {}
    b_info = server_by_name(lst_multi or {}, "multidem-beta") or {}
    check(
        "P4 multi-server extension install auto-applies with <dir>-<short> names, ${EXT_DIR} args and default descriptions",
        p_inst.returncode == 0
        and a_info.get("namespace") == "mcp__multidem-alpha"
        and b_info.get("namespace") == "mcp__multidem-beta"
        and a_info.get("description") == "Multi demo plugin: alpha"
        and b_info.get("description") == "Multi demo plugin: beta"
        and server_by_name(lst_multi or {}, "alpha") is None
        and a_pid is not None and pid_status(a_pid) == "alive"
        and b_pid is not None and pid_status(b_pid) == "alive",
        f"rc={p_inst.returncode} err={p_inst.stderr[-200:]!r} a={json.dumps(a_info)[:240]} b={json.dumps(b_info)[:240]} pids={(a_pid, b_pid)}",
    )
    p_test_ma = ctx.cli(["mcp", "test", "multidem-alpha", "--json"], timeout=30)
    test_ma_ok = False
    try:
        test_ma_ok = bool(json.loads(p_test_ma.stdout).get("ok"))
    except Exception:
        pass
    check("P5 mcp test multidem-alpha probes package ${EXT_DIR} script ok", p_test_ma.returncode == 0 and test_ma_ok,
          f"rc={p_test_ma.returncode} out={p_test_ma.stdout[:200]!r}")

    # P6: 源包改为单 server 重装 → 全局名变回目录名 multidem，旧两个 server 与其进程被 diff 回收
    with open(os.path.join(src_multi, "mcp.toml"), "w", encoding="utf-8") as f:
        f.write('[servers.inner]\ncommand = "python3"\nargs = ["${EXT_DIR}/srv.py", "${EXT_DIR}/single.pid", "ts"]\n')
    p_reinst = ctx.cli(["extension", "install", src_multi], timeout=90)

    def _single_ready():
        lst = mcp_list(ctx)
        s = server_by_name(lst, "multidem")
        if s and s.get("state") == "ready":
            return lst
        return None

    lst_single = _wait_until(_single_ready, timeout=20)
    single_s = server_by_name(lst_single or {}, "multidem") or {}
    single_pid = _read_plain_pid(os.path.join(ext_root, "single.pid"))
    if single_pid:
        ctx.known_pids.add(single_pid)
    old_dead = _wait_until(
        lambda: a_pid is not None and b_pid is not None and all(pid_status(p_) != "alive" for p_ in (a_pid, b_pid)),
        timeout=10,
    )
    check(
        "P6 reinstall with 1 server renames to dir name multidem, drops old names and reaps old PIDs",
        p_reinst.returncode == 0
        and server_by_name(lst_single or {}, "multidem-alpha") is None
        and server_by_name(lst_single or {}, "multidem-beta") is None
        and single_s.get("namespace") == "mcp__multidem"
        and single_s.get("description") == "Multi demo plugin"
        and single_pid is not None and pid_status(single_pid) == "alive"
        and bool(old_dead),
        f"rc={p_reinst.returncode} single={json.dumps(single_s)[:240]} old_alive={[pid_status(p_) for p_ in (a_pid, b_pid) if p_]}",
    )

    # P7: 手改已装包 mcp.toml 写坏后 mcp reload → 坏包隔离（multidem 下线、PID 回收、不泄密、rc!=0）；修好后恢复
    bad_secret = "sk-live-badpkg-secret-777"
    installed_mcp = os.path.join(ext_root, "mcp.toml")
    with open(installed_mcp, "r", encoding="utf-8") as f:
        good_installed_text = f.read()
    with open(installed_mcp, "w", encoding="utf-8") as f:
        f.write(f'[servers.inner]\nenv = {{ T = "{bad_secret}" }}\nx = = "{bad_secret}"\n')
    p_bad_rel = ctx.cli(["mcp", "reload", "--json"], timeout=30)
    bad_lst = mcp_list(ctx)
    bad_err_txt = str(bad_lst.get("config_error") or "")
    bad_leak_check = bad_secret not in ((p_bad_rel.stdout or "") + (p_bad_rel.stderr or "") + bad_err_txt)
    dead_after_bad = _wait_until(lambda: single_pid is not None and pid_status(single_pid) != "alive", timeout=10)
    check(
        "P7 broken installed mcp.toml isolates package on mcp reload (rc!=0, config_error, server closed, no leak)",
        p_bad_rel.returncode != 0
        and bool(bad_err_txt)
        and "multidem/mcp.toml" in bad_err_txt
        and bad_leak_check
        and server_by_name(bad_lst, "multidem") is None
        and bool(dead_after_bad)
        and (read_pid_file(ctx.std_pid_file) or {}).get("pid") == std_pid0,
        f"rc={p_bad_rel.returncode} cfg_err={bad_err_txt[:140]!r} leak_ok={bad_leak_check} pid_alive={pid_status(single_pid)}",
    )

    with open(installed_mcp, "w", encoding="utf-8") as f:
        f.write(good_installed_text)
    p_fix_rel = ctx.cli(["mcp", "reload", "--json"], timeout=30)
    new_single_pid = None

    def _restarted():
        nonlocal new_single_pid
        p_ = _read_plain_pid(os.path.join(ext_root, "single.pid"))
        s = server_by_name(mcp_list(ctx), "multidem")
        if p_ and s and s.get("state") == "ready" and pid_status(p_) == "alive":
            new_single_pid = p_
            return True
        return False

    _wait_until(_restarted, timeout=15)
    if new_single_pid:
        ctx.known_pids.add(new_single_pid)
    check(
        "P7b restoring mcp.toml and mcp reload recovers server and clears config_error",
        p_fix_rel.returncode == 0 and new_single_pid is not None,
        f"rc={p_fix_rel.returncode} new_pid={new_single_pid}",
    )

    # P8: 坏 mcp.toml 源包 install 预校验拒绝、不建目标目录、不影响已装 server
    bad_src = os.path.join(ctx.tmp_root, "src-badmcp")
    os.makedirs(bad_src, exist_ok=True)
    with open(os.path.join(bad_src, "ext.toml"), "w", encoding="utf-8") as f:
        f.write('[ext]\nname = "badmcp"\nversion = "0.1.0"\ndescription = "bad"\n')
    with open(os.path.join(bad_src, "mcp.toml"), "w", encoding="utf-8") as f:
        f.write("servers = {}\n")
    p_bad_inst = ctx.cli(["extension", "install", bad_src], timeout=60)
    check(
        "P8 install rejects invalid mcp.toml package without touching existing servers",
        p_bad_inst.returncode != 0
        and not os.path.exists(os.path.join(ctx.data_dir, "extensions", "badmcp"))
        and server_by_name(mcp_list(ctx), "multidem") is not None,
        f"rc={p_bad_inst.returncode} out={p_bad_inst.stdout[-200:]!r} err={p_bad_inst.stderr[-200:]!r}",
    )

    # P9: extension remove multidem → 目录删除、自动热更移除 server、回收当前 PID，std PID 全程未变
    p_rm_multi = ctx.cli(["extension", "remove", "multidem"], timeout=60)
    rm_dead = _wait_until(lambda: new_single_pid is not None and pid_status(new_single_pid) != "alive", timeout=10)
    check(
        "P9 extension remove multidem auto-closes MCP server, reaps process and removes slot",
        p_rm_multi.returncode == 0
        and server_by_name(mcp_list(ctx), "multidem") is None
        and not os.path.exists(ext_root)
        and bool(rm_dead)
        and (read_pid_file(ctx.std_pid_file) or {}).get("pid") == std_pid0
        and mcp_list(ctx).get("config_error") is None,
        f"rc={p_rm_multi.returncode} pid_status={pid_status(new_single_pid) if new_single_pid else None} slot_exists={os.path.exists(ext_root)}",
    )

    # P10: 已装后手改坏 mcp.toml → 包级隔离但归属/health 不丢，extension remove 可彻底卸载并清除 config_error
    c_pid_file = os.path.join(ctx.tmp_root, "corruptme.pid")
    p_c_add = ctx.cli([
        "mcp", "add", "corruptme", "--", "python3", add_srv, c_pid_file, "ping_c",
    ], timeout=60)
    c_dir = os.path.join(ctx.data_dir, "extensions", "corruptme")
    c_pid = _wait_until(lambda: _read_plain_pid(c_pid_file))
    if c_pid:
        ctx.known_pids.add(c_pid)
    with open(os.path.join(c_dir, "mcp.toml"), "w", encoding="utf-8") as f:
        f.write("enabled = [\n")
    p_c_rel = ctx.cli(["mcp", "reload", "--json"], timeout=30)
    lst_c = mcp_list(ctx)
    c_pid_dead = _wait_until(lambda: c_pid is not None and pid_status(c_pid) != "alive", timeout=10)
    p_c_list = ctx.cli(["extension", "list"], timeout=30)
    c_row = next((ln for ln in p_c_list.stdout.splitlines() if "corruptme" in ln), "")
    check(
        "P10a syntax-broken installed mcp.toml isolates package and keeps health modified",
        p_c_add.returncode == 0
        and p_c_rel.returncode != 0
        and "corruptme/mcp.toml" in str(lst_c.get("config_error") or "")
        and server_by_name(lst_c, "corruptme") is None
        and bool(c_pid_dead)
        and p_c_list.returncode == 0
        and "modified" in c_row.lower()
        and "foreign" not in c_row.lower(),
        f"add_rc={p_c_add.returncode} rel_rc={p_c_rel.returncode} cfg_err={lst_c.get('config_error')!r} row={c_row!r}",
    )
    p_c_rm = ctx.cli(["extension", "remove", "corruptme"], timeout=60)
    lst_after_c = mcp_list(ctx)
    p_c_list_after = ctx.cli(["extension", "list"], timeout=30)
    check(
        "P10b extension remove uninstalls package with broken mcp.toml and clears config_error",
        p_c_rm.returncode == 0
        and not os.path.exists(c_dir)
        and "corruptme" not in p_c_list_after.stdout
        and lst_after_c.get("config_error") is None
        and server_by_name(lst_after_c, "corruptme") is None,
        f"rm_rc={p_c_rm.returncode} rm_err={p_c_rm.stderr[-200:]!r} slot_exists={os.path.exists(c_dir)} cfg_err={lst_after_c.get('config_error')!r}",
    )


# ─────────────────────────────────────────────────────────────────────────────
# 场景 8：进程树整树收尾（含忽略 SIGTERM 的 killer 与 sleep 300 孙进程）
# ─────────────────────────────────────────────────────────────────────────────
def scenario_8(ctx, http_state):
    root = read_mcp_servers(ctx)
    root["servers"]["killer"]["disabled"] = False
    write_mcp_root(ctx, root)
    p_rel = ctx.cli(["mcp", "reload", "--json"], timeout=30)

    killer_pid = gc_pid = None
    dl = time.monotonic() + 15.0
    while time.monotonic() < dl:
        info = read_pid_file(ctx.killer_pid_file)
        if info and info.get("pid") and info.get("grandchild"):
            kp, gp = int(info["pid"]), int(info["grandchild"])
            if pid_status(kp) == "alive" and pid_status(gp) == "alive":
                killer_pid, gc_pid = kp, gp
                break
        time.sleep(0.2)

    std_pid = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    if pid_status(std_pid) != "alive":
        p_rc = ctx.cli(["mcp", "reconnect", "std"], timeout=30)
        time.sleep(0.3)
        std_pid = (read_pid_file(ctx.std_pid_file) or {}).get("pid")
    if killer_pid:
        ctx.known_pids.add(killer_pid)
    if gc_pid:
        ctx.known_pids.add(gc_pid)
    if std_pid:
        ctx.known_pids.add(std_pid)

    check(
        "8.1 killer enabled via reload; killer main PID, sleep-300 grandchild PID and std PID all alive",
        p_rel.returncode == 0
        and killer_pid is not None
        and gc_pid is not None
        and pid_status(killer_pid) == "alive"
        and pid_status(gc_pid) == "alive"
        and pid_status(std_pid) == "alive",
        f"reload_rc={p_rel.returncode} killer_pid={killer_pid} ({pid_status(killer_pid) if killer_pid else None}) gc_pid={gc_pid} ({pid_status(gc_pid) if gc_pid else None}) std_pid={std_pid} ({pid_status(std_pid)})",
    )

    stop_rc = None
    stop_err = ""
    t0 = time.monotonic()
    try:
        p_stop = ctx.cli(["daemon", "stop"], timeout=20)
        stop_rc = p_stop.returncode
        stop_err = (p_stop.stderr or "")[-400:] + (p_stop.stdout or "")[-200:]
    except subprocess.TimeoutExpired as e:
        stop_rc = -999
        stop_err = f"TimeoutExpired after 20s: {e}"
    stop_elapsed = time.monotonic() - t0
    if stop_rc == 0:
        ctx.daemon_stop_done = True

    if ctx.daemon_proc is not None:
        try:
            ctx.daemon_proc.wait(timeout=5)
        except Exception:
            pass

    check(
        "8.2 yomi daemon stop exits 0 within 20s and daemon process itself exited",
        stop_rc == 0 and (ctx.daemon_proc is None or ctx.daemon_proc.poll() is not None),
        f"rc={stop_rc} elapsed={stop_elapsed:.2f}s daemon_poll={ctx.daemon_proc.poll() if ctx.daemon_proc else None} out={stop_err!r}",
    )

    targets = [("killer_main", killer_pid), ("killer_grandchild", gc_pid), ("std_main", std_pid)]
    dl2 = time.monotonic() + 15.0
    while time.monotonic() < dl2:
        if all(pid_gone_or_zombie(p) for _, p in targets if p):
            break
        time.sleep(0.2)

    statuses = {name: pid_status(p) for name, p in targets}
    for name, st in statuses.items():
        if st == "zombie":
            CLEANUP_NOTES.append(f"{name} pid={dict((n, p) for n, p in targets)[name]} is zombie (dead, awaiting reaper)")
    all_gone = all(st in ("dead", "zombie") for st in statuses.values()) and None not in (
        killer_pid,
        gc_pid,
        std_pid,
    )
    check(
        "8.3 within 15s after daemon stop, killer main, grandchild and std main are all dead (non-zombie gone or zombie)",
        all_gone,
        f"statuses={statuses} (zombie = dead, pending reaper)",
    )

    leftovers = pgrep_tmp(ctx.tmp_root)
    check(
        "8.4 no residual test python processes matching temp dir after daemon stop",
        len(leftovers) == 0,
        f"leftover pgrep entries={leftovers[:10]}",
    )


# ─────────────────────────────────────────────────────────────────────────────
# daemon 启停与全局兜底清理
# ─────────────────────────────────────────────────────────────────────────────
def tail_file(path, n=5000):
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            data = f.read()
        return data[-n:]
    except Exception as e:
        return f"<cannot read {path}: {e}>"


def start_daemon(ctx):
    os.makedirs(ctx.data_dir, exist_ok=True)
    os.makedirs(ctx.work_dir, exist_ok=True)
    ctx.daemon_log_fh = open(ctx.daemon_log_path, "wb")
    ctx.daemon_proc = subprocess.Popen(
        [ctx.yomi, "daemon", "start"],
        env=ctx.env({"E2E_HTTP_TOKEN": "e2e-secret-token-12345"}),
        cwd=ctx.tmp_root,
        stdout=ctx.daemon_log_fh,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    deadline = time.monotonic() + 30.0
    last_err = ""
    while time.monotonic() < deadline:
        if ctx.daemon_proc.poll() is not None:
            raise InfraError(
                f"daemon exited prematurely rc={ctx.daemon_proc.returncode}; log tail:\n{tail_file(ctx.daemon_log_path, 6000)}"
            )
        try:
            p = ctx.cli(["cron", "list"], timeout=5)
            if p.returncode == 0:
                return
            last_err = f"rc={p.returncode} err={p.stderr[-300:]}"
        except Exception as e:
            last_err = str(e)
        time.sleep(0.25)
    raise InfraError(f"daemon not ready within 30s ({last_err}); log tail:\n{tail_file(ctx.daemon_log_path, 6000)}")


def cleanup_all(ctx):
    report = {}
    for p in list(ctx.extra_procs):
        stop_popen_group(p, term_timeout=3.0)
    ctx.extra_procs.clear()

    if ctx.daemon_proc is not None and not ctx.daemon_stop_done:
        try:
            p = ctx.cli(["daemon", "stop"], timeout=20)
            report["daemon_stop_rc"] = p.returncode
            if p.returncode == 0:
                ctx.daemon_stop_done = True
        except Exception as e:
            report["daemon_stop_err"] = str(e)

    if ctx.daemon_proc is not None:
        if ctx.daemon_proc.poll() is None:
            stop_popen_group(ctx.daemon_proc, term_timeout=3.0)
        else:
            try:
                ctx.daemon_proc.wait(timeout=2)
            except Exception:
                pass
        report["daemon_poll_after"] = ctx.daemon_proc.poll()
    if ctx.daemon_log_fh is not None:
        try:
            ctx.daemon_log_fh.close()
        except Exception:
            pass
        ctx.daemon_log_fh = None

    known = set(ctx.known_pids)
    for pf in (ctx.std_pid_file, ctx.killer_pid_file):
        info = read_pid_file(pf) or {}
        for k in ("pid", "grandchild"):
            v = info.get(k)
            if isinstance(v, int) and v > 0:
                known.add(v)

    before_pg = pgrep_tmp(ctx.tmp_root)
    report["pgrep_before_fallback_cleanup"] = before_pg

    def _safe_known_targets():
        out = []
        for pid in sorted(known):
            if pid in (os.getpid(), os.getppid()) or pid_status(pid) != "alive":
                continue
            try:
                cmd = (
                    subprocess.run(
                        ["ps", "-o", "command=", "-p", str(pid)],
                        capture_output=True,
                        text=True,
                        timeout=5,
                    ).stdout.strip()
                )
            except Exception:
                cmd = ""
            if ctx.tmp_root in cmd or cmd.startswith("sleep 300") or "python" in cmd:
                out.append(pid)
        return out

    targets1 = sorted({pid for pid, _ in before_pg} | set(_safe_known_targets()))
    kill_pid_tree_signal(targets1, signal.SIGTERM)
    if targets1:
        time.sleep(1.0)
    after_term = [pid for pid in targets1 if pid_status(pid) == "alive"]
    kill_pid_tree_signal(after_term, signal.SIGKILL)
    if after_term:
        time.sleep(0.5)

    after_pg = pgrep_tmp(ctx.tmp_root)
    still_known = [pid for pid in known if pid_status(pid) == "alive"]
    report["fallback_killed_pids"] = targets1
    report["pgrep_after_cleanup"] = after_pg
    report["known_pids_still_alive"] = still_known
    report["clean"] = len(after_pg) == 0 and len(still_known) == 0
    return report


def run_scenario(name, fn, ctx, http_state):
    print(f"\n--- {name} ---", flush=True)
    try:
        fn(ctx, http_state)
    except SkipBug as e:
        report_skip_bug(name, str(e))
    except Exception as e:
        report_fail(
            f"{name} (scenario exception)",
            f"{type(e).__name__}: {e}\n{traceback.format_exc()[-2500:]}",
        )


# ─────────────────────────────────────────────────────────────────────────────
# 场景：full_compact 后 MCP 解锁保留与直接调用（top_level 与 system_tools 两种投影）
# ─────────────────────────────────────────────────────────────────────────────
def normal_reqs_for_tag(tag):
    return [b for b in MODEL_STATE.reqs_for_tag(tag) if not is_summary_body(b)]


def compact_and_wait(ctx, sid, tag, timeout=40.0):
    before_sum = sum(1 for b in MODEL_STATE.reqs_for_tag(tag) if is_summary_body(b))
    ctx.rpc("command", {"session_id": sid, "cmd": {"type": "compact"}}, timeout=10)
    time.sleep(0.2)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            ph = get_phase(ctx, sid)
        except Exception:
            ph = None
        now_sum = sum(1 for b in MODEL_STATE.reqs_for_tag(tag) if is_summary_body(b))
        if now_sum > before_sum and ph == "idle":
            time.sleep(0.4)
            if get_phase(ctx, sid) == "idle":
                return True
        time.sleep(0.2)
    return False


def system_delta_msgs(body):
    out = []
    for i, m in enumerate(body.get("messages") or []):
        if isinstance(m, dict) and m.get("role") == "system" and "tools" in m:
            out.append((i, m))
    return out


def sys_delta_names(m):
    return [((t.get("function") or {}).get("name")) for t in (m.get("tools") or [])]


def system_tools_invariants(body):
    """system.tools 形状严格、不落在 tool_calls 与 tool 结果之间、不落在连续 tool 段中间。"""
    ms = body.get("messages") or []
    deltas = system_delta_msgs(body)
    shape_ok = all(set(m.keys()) == {"role", "tools"} for _, m in deltas)
    pos_ok = True
    for i, _ in deltas:
        prev_non_sys = None
        for j in range(i - 1, -1, -1):
            if ms[j].get("role") != "system":
                prev_non_sys = ms[j]
                break
        next_non_sys = None
        for j in range(i + 1, len(ms)):
            if ms[j].get("role") != "system":
                next_non_sys = ms[j]
                break
        if prev_non_sys is not None and prev_non_sys.get("role") == "assistant" and prev_non_sys.get("tool_calls"):
            pos_ok = False
        if next_non_sys is not None and next_non_sys.get("role") == "tool":
            pos_ok = False
    return shape_ok and pos_ok, len(deltas), shape_ok, pos_ok


def wire_msgs_have_prefix(shorter_body, longer_body):
    a = shorter_body.get("messages") or []
    b = longer_body.get("messages") or []
    return len(a) <= len(b) and b[: len(a)] == a


def declared_in_body(body, name):
    if name in top_tool_names(body):
        return True
    return any(name in sys_delta_names(m) for _, m in system_delta_msgs(body))


def scenario_compaction(ctx, http_state):
    # 场景 7c 的 notify_change 会把池内 std 进程切到 tools_mode=1（移除 echo）；
    # 先 reconnect 重启 std 进程恢复初始目录，确保 compaction 用例从含 echo 的目录开始。
    p_rc = ctx.cli(["mcp", "reconnect", "std"], timeout=30)
    require(p_rc.returncode == 0, f"reconnect std before compaction failed: {p_rc.stderr[-300:]}")

    labels = {"TL": "none", "ST": "system_tools"}
    try:
        for kind, label in labels.items():
            mode = "system_tools" if kind == "ST" else "none"
            with open(ctx.config_path, "w", encoding="utf-8") as f:
                f.write(render_config_toml(ctx, tool_support=mode))
            p_dr = ctx.cli(["daemon", "reload"], timeout=20)
            check(
                f"8-{kind}-0 daemon reload tool_support={mode} rc=0",
                p_dr.returncode == 0,
                f"rc={p_dr.returncode} err={p_dr.stderr[-300:]}",
            )

            sid = create_session(ctx, auto_approve_level="caution")
            tag1 = f"CASE_CMP_{kind}_P1"
            tag2 = f"CASE_CMP_{kind}_P2"
            tag3 = f"CASE_CMP_{kind}_P3"

            send_and_wait(ctx, sid, f"[{tag1}] unlock and call echo", tag1, timeout=60.0)
            msgs1 = read_jsonl(ctx, sid)
            reqs1 = normal_reqs_for_tag(tag1)
            check(
                f"8-{kind}-1 pre-compact turn unlocks via tool_search and runs mcp__std__echo",
                any(f"{tag1}_DONE" in msg_text(m) for m in msgs1 if m.get("role") == "assistant")
                and call_log_count(ctx, "echo", tag1) == 1
                and len(reqs1) >= 3,
                f"n_reqs={len(reqs1)} echo_calls={call_log_count(ctx, 'echo', tag1)}",
            )

            compact_ok = compact_and_wait(ctx, sid, tag1)
            summary_meta_ok = False
            summary_meta_detail = ""
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline:
                msgs_c = read_jsonl(ctx, sid)
                s_msg = next(
                    (
                        m for m in msgs_c
                        if m.get("role") == "user"
                        and "This session is being continued from a previous conversation" in msg_text(m)
                    ),
                    None,
                )
                if s_msg is not None:
                    adds = parse_meta_additions(s_msg) or []
                    summary_meta_ok = "mcp__std__echo" in adds
                    summary_meta_detail = f"adds={adds}"
                    if summary_meta_ok:
                        break
                time.sleep(0.3)
            check(
                f"8-{kind}-2 manual full_compact completes and writes summary _meta with mcp__std__echo",
                compact_ok and summary_meta_ok,
                f"compact_ok={compact_ok} {summary_meta_detail}",
            )

            # P2: 不调 tool_search，直接调用已解锁 MCP 工具
            send_and_wait(ctx, sid, f"[{tag2}] call echo directly without search", tag2, timeout=60.0)
            msgs2 = read_jsonl(ctx, sid)
            reqs2 = normal_reqs_for_tag(tag2)
            tm2 = tool_msg_by_args(msgs2, "mcp__std__echo", tag2)
            no_search_after_tag2 = True
            summary_collapsed = True
            if reqs2:
                r_last = parse_results(reqs2[-1].get("messages") or [])
                no_search_after_tag2 = not any(
                    r["name"] == "tool_search" and r["after_case_user"] for r in r_last
                )
                users = [m for m in (reqs2[-1].get("messages") or []) if m.get("role") == "user"]
                summary_collapsed = (
                    len(users) == 2
                    and msg_text(users[0]).startswith("This session is being continued")
                    and f"[{tag2}]" in msg_text(users[1])
                )
            check(
                f"8-{kind}-3 post-compact direct mcp__std__echo runs without tool_search and history collapsed to summary",
                any(f"{tag2}_DONE" in msg_text(m) for m in msgs2 if m.get("role") == "assistant")
                and tm2 is not None
                and tool_error_flag(tm2) is not True
                and call_log_count(ctx, "echo", tag2) == 1
                and no_search_after_tag2
                and summary_collapsed,
                f"tm2_err={tool_error_flag(tm2) if tm2 else None} echo_calls={call_log_count(ctx, 'echo', tag2)} "
                f"no_search={no_search_after_tag2} collapsed={summary_collapsed} n_reqs2={len(reqs2)}",
            )

            decl_ok = bool(reqs2) and all(
                declared_in_body(b, "mcp__std__echo")
                and not declared_in_body(b, "mcp__std__env_probe")
                for b in reqs2
            )
            extra_ok = True
            inv_detail = ""
            if kind == "TL":
                extra_ok = all(not system_delta_msgs(b) for b in reqs2)
            else:
                invs = [system_tools_invariants(b) for b in reqs2]
                extra_ok = all(x[0] for x in invs)
                inv_detail = f"invs={invs}"
                # 每个请求里 echo 的增量锚点紧跟 summary 之后
                anchor_after_summary = True
                for b in reqs2:
                    ms = b.get("messages") or []
                    si = next(
                        (i for i, m in enumerate(ms) if m.get("role") == "user" and msg_text(m).startswith("This session is being continued")),
                        None,
                    )
                    if si is None or si + 1 >= len(ms):
                        anchor_after_summary = False
                        break
                    nxt = ms[si + 1]
                    if nxt.get("role") != "system" or "mcp__std__echo" not in sys_delta_names(nxt):
                        anchor_after_summary = False
                        break
                extra_ok = extra_ok and anchor_after_summary
                inv_detail += f" anchor_after_summary={anchor_after_summary}"
            prefix_ok2 = all(
                wire_msgs_have_prefix(reqs2[i], reqs2[i + 1]) for i in range(len(reqs2) - 1)
            )
            check(
                f"8-{kind}-4 post-compact projection keeps echo declared (top-level or summary-anchored delta) with stable prefix",
                decl_ok and extra_ok and prefix_ok2,
                f"decl_ok={decl_ok} extra_ok={extra_ok} prefix_ok={prefix_ok2} {inv_detail}",
            )

            # P3: 再解锁第二个延迟工具，与压缩前解锁的工具同时声明并同批调用
            send_and_wait(ctx, sid, f"[{tag3}] unlock env_probe and call both", tag3, timeout=60.0)
            msgs3 = read_jsonl(ctx, sid)
            reqs3 = normal_reqs_for_tag(tag3)
            tm3e = tool_msg_by_args(msgs3, "mcp__std__echo", f"{tag3}_E")
            tm3p = next(
                (
                    m for m in msgs3
                    if m.get("role") == "tool"
                    and m.get("tool_call_id") in {
                        tc.get("id")
                        for a in msgs3 if a.get("role") == "assistant"
                        for tc in (a.get("tool_calls") or [])
                        if (tc.get("function") or {}).get("name") == "mcp__std__env_probe"
                        or tc.get("name") == "mcp__std__env_probe"
                    }
                ),
                None,
            )
            both_decl_last = bool(reqs3) and declared_in_body(reqs3[-1], "mcp__std__echo") and declared_in_body(reqs3[-1], "mcp__std__env_probe")
            coexist_detail = ""
            coexist_ok = True
            if kind == "TL":
                coexist_ok = all(
                    "mcp__std__echo" in top_tool_names(b) and "mcp__std__env_probe" in top_tool_names(b)
                    for b in reqs3[-2:]
                )
            elif reqs3:
                b_last = reqs3[-1]
                d_counts_echo = sum(1 for _, m in system_delta_msgs(b_last) if "mcp__std__echo" in sys_delta_names(m))
                d_counts_probe = sum(1 for _, m in system_delta_msgs(b_last) if "mcp__std__env_probe" in sys_delta_names(m))
                not_in_top = "mcp__std__echo" not in top_tool_names(b_last) and "mcp__std__env_probe" not in top_tool_names(b_last)
                invs3 = [system_tools_invariants(b) for b in reqs3]
                coexist_ok = (
                    not_in_top
                    and d_counts_echo == 1
                    and d_counts_probe == 1
                    and all(x[0] for x in invs3)
                )
                coexist_detail = f"not_in_top={not_in_top} cnt_echo={d_counts_echo} cnt_probe={d_counts_probe} invs={invs3}"
            prefix_ok3 = all(
                wire_msgs_have_prefix(reqs3[i], reqs3[i + 1]) for i in range(len(reqs3) - 1)
            )
            check(
                f"8-{kind}-5 second deferred unlock coexists with pre-compact unlock (both called, non-overlapping deltas)",
                any(f"{tag3}_DONE" in msg_text(m) for m in msgs3 if m.get("role") == "assistant")
                and tm3e is not None
                and tool_error_flag(tm3e) is not True
                and tm3p is not None
                and tool_error_flag(tm3p) is not True
                and both_decl_last
                and coexist_ok
                and prefix_ok3,
                f"done={any(f'{tag3}_DONE' in msg_text(m) for m in msgs3 if m.get('role') == 'assistant')} "
                f"tm3e={tm3e is not None} tm3p={tm3p is not None} both_decl={both_decl_last} prefix={prefix_ok3} {coexist_detail}",
            )
    finally:
        with open(ctx.config_path, "w", encoding="utf-8") as f:
            f.write(render_config_toml(ctx, tool_support="none"))
        ctx.cli(["daemon", "reload"], timeout=20)


def main():
    global MODEL_STATE
    MODEL_STATE = ModelMockState()

    if not os.path.isfile(YOMI) or not os.access(YOMI, os.X_OK):
        print(f"FATAL: YOMI binary not found or not executable: {YOMI}", flush=True)
        return 2

    tmp_root = os.path.realpath(tempfile.mkdtemp(prefix="yomi-mcp-defer-e2e-"))
    print(f"TMP_ROOT={tmp_root}", flush=True)
    print(f"YOMI_BIN={YOMI}", flush=True)

    http_state = HttpMcpState()
    http_srv = model_srv = None
    ctx = None
    infra_fatal = False

    try:
        http_srv, http_port = start_http_server(HttpMcpHandler, http_state)
        model_srv, model_port = start_http_server(ModelHandler, None)
        ctx = Context(YOMI, tmp_root, model_port, http_port)
        os.makedirs(ctx.data_dir, exist_ok=True)
        os.makedirs(ctx.work_dir, exist_ok=True)

        generate_stdio_mock(ctx.stdio_script)
        cfg_text = render_config_toml(ctx, tool_support="none", tool_blocklist=[])
        require("[[channels]]" not in cfg_text, "config must not contain [[channels]]")
        require("127.0.0.1" in cfg_text, "model endpoint must point at 127.0.0.1")
        with open(ctx.config_path, "w", encoding="utf-8") as f:
            f.write(cfg_text)
        write_default_mcp_toml(ctx, default_mcp_servers(ctx))

        p_ver = ctx.cli(["--version"], timeout=10)
        print(f"YOMI_VERSION={p_ver.stdout.strip()} rc={p_ver.returncode}", flush=True)
        if p_ver.returncode != 0:
            raise InfraError(f"yomi --version failed: {p_ver.stderr}")

        start_daemon(ctx)
        print("Daemon started and ready (cron list wire roundtrip OK).", flush=True)

        scenarios = [
            ("Scenario 1: MCP CLI and lifecycle", scenario_1),
            ("Scenario 2: Defer activation, execution gate and projection", scenario_2),
            ("Scenario 3: Streamable HTTP, header ${VAR}, 404 no-retry", scenario_3),
            ("Scenario 4: Permission chain (deny/yolo/remember)", scenario_4),
            ("Scenario 5: Hook veto and tool_blocklist", scenario_5),
            ("Scenario 6: Output mapping (big output spill + rich_content)", scenario_6),
            ("Scenario 7: Cancel, crash recovery, tools/list_changed", scenario_7),
            ("Scenario 8: Compaction preserves MCP unlocks and projection", scenario_compaction),
            ("Scenario 9: Plugin MCP lifecycle (mcp add, install/remove, isolation)", scenario_plugin_mcp_lifecycle),
            ("Scenario 10: Process tree teardown on daemon stop", scenario_8),
        ]
        for name, fn in scenarios:
            run_scenario(name, fn, ctx, http_state)
    except InfraError as e:
        infra_fatal = True
        print(f"INFRA_FATAL: {e}", flush=True)
    except Exception as e:
        infra_fatal = True
        print(f"UNEXPECTED_FATAL: {type(e).__name__}: {e}\n{traceback.format_exc()}", flush=True)
    finally:
        if ctx is not None:
            cleanup_rep = cleanup_all(ctx)
        else:
            cleanup_rep = {"clean": True}
        for srv in (http_srv, model_srv):
            if srv is not None:
                try:
                    srv.shutdown()
                    srv.server_close()
                except Exception:
                    pass

        if MODEL_STATE.errors:
            print(f"MODEL_MOCK_ERRORS ({len(MODEL_STATE.errors)}): {MODEL_STATE.errors[:3]}", flush=True)
        print("CLEANUP_REPORT=" + json.dumps(cleanup_rep, ensure_ascii=False), flush=True)
        if cleanup_rep.get("clean") is not True:
            report_fail("cleanup: no residual test processes after fallback cleanup", json.dumps(cleanup_rep, ensure_ascii=False))
        print(f"\n== {len(PASSES)} passed, {len(FAILURES)} failed ==", flush=True)
        if SKIP_BUGS:
            print(f"SKIP-BUG count: {len(SKIP_BUGS)}", flush=True)
            for n, d in SKIP_BUGS:
                print(f"  SKIP-BUG {n}: {d}", flush=True)
        print(f"CLEANUP_CLEAN={cleanup_rep.get('clean')}", flush=True)

        ok = (
            not infra_fatal
            and len(FAILURES) == 0
            and len(SKIP_BUGS) == 0
            and cleanup_rep.get("clean") is True
        )
        if not ok and ctx is not None:
            print("----- daemon.log tail (last 4000 chars) -----", flush=True)
            print(tail_file(ctx.daemon_log_path, 4000), flush=True)

        if ok and ctx is not None:
            shutil.rmtree(tmp_root, ignore_errors=True)
            print(f"TMP_DIR_REMOVED={tmp_root}", flush=True)
        else:
            print(f"TMP_DIR_PRESERVED={tmp_root}", flush=True)

        exit_code = 2 if infra_fatal else (0 if ok else 1)
        print(f"EXIT_CODE={exit_code}", flush=True)
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
