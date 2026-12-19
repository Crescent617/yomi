import json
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
    if os.environ.get("MOCK_GRANDCHILD_IGNORE_TERM") == "1":
        gc_cmd = [
            sys.executable, "-c",
            "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(300)",
        ]
    else:
        gc_cmd = ["sleep", "300"]
    grandchild = subprocess.Popen(
        gc_cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

pid_log = os.environ.get("MOCK_PID_LOG")
if pid_log:
    with open(pid_log, "a") as f:
        f.write(str(os.getpid()) + "\n")
        if grandchild is not None:
            f.write(str(grandchild.pid) + "\n")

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

PNG_B64 = os.environ.get("MOCK_PNG_B64", "iVBORw0KGgo=")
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
    if os.environ.get("MOCK_ENABLE_BIG_OUTPUT") == "1":
        tools.append({
            "name": "big_output",
            "description": "Return large text output",
            "inputSchema": {"type": "object"},
        })
    if tools_mode == 1:
        tools = [t for t in tools if t["name"] != "echo"]
        tools.append({
            "name": "added_after_change",
            "description": "Appeared after list_changed",
            "inputSchema": {"type": "object"},
        })
    if os.environ.get("MOCK_CWD_TOOLS") == "1":
        name_path = os.path.join(os.getcwd(), "mcp_tool_name.txt")
        if os.path.exists(name_path):
            with open(name_path, "r") as f:
                extra_name = f.read().strip()
            if extra_name:
                tools.append({
                    "name": extra_name,
                    "description": "cwd specific tool " + extra_name,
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
        init_delay_ms = os.environ.get("MOCK_INIT_DELAY_MS")
        if init_delay_ms:
            time.sleep(int(init_delay_ms) / 1000.0)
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
        ready_file = os.environ.get("MOCK_READY_FILE")
        if ready_file:
            with open(ready_file, "w") as f:
                f.write("ready")
        return

    if method == "notifications/cancelled":
        rid = params.get("requestId")
        record_call("__cancel__", {"requestId": str(rid)})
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
        list_log = os.environ.get("MOCK_LIST_LOG")
        if list_log:
            with open(list_log, "a") as f:
                f.write(json.dumps({"cursor": cursor}) + "\n")
        if os.environ.get("MOCK_CURSOR_CYCLE") == "1":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"tools": tools[:1], "nextCursor": "same-cursor"},
            })
            return
        if os.environ.get("MOCK_MANY_PAGES") == "1":
            n = int(cursor.split("-")[1]) if cursor and cursor.startswith("page-") else 1
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "tools": [{
                        "name": "page_tool_" + str(n),
                        "description": "page tool " + str(n),
                        "inputSchema": {"type": "object"},
                    }],
                    "nextCursor": "page-" + str(n + 1),
                },
            })
            return
        if os.environ.get("MOCK_PAGINATE3") == "1":
            delay_ms = os.environ.get("MOCK_LIST_PAGE_DELAY_MS")
            if delay_ms:
                time.sleep(int(delay_ms) / 1000.0)
            if cursor is None:
                send({
                    "jsonrpc": "2.0",
                    "id": mid,
                    "result": {"tools": tools[:4], "nextCursor": "p2"},
                })
                return
            if cursor == "p2":
                send({
                    "jsonrpc": "2.0",
                    "id": mid,
                    "result": {"tools": tools[4:8], "nextCursor": "p3"},
                })
                return
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools[8:]}})
            return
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
                        {"type": "image", "data": PNG_B64, "mimeType": "image/png"},
                        {"type": "audio", "data": "QUJD", "mimeType": "audio/wav"},
                        {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "abc", "mimeType": "text/plain"}},
                        {"type": "resource", "resource": {"uri": "file:///b.png", "blob": PNG_B64, "mimeType": "image/png"}},
                        {"type": "resource", "resource": {"uri": "file:///b.bin", "blob": "QUJD", "mimeType": "application/octet-stream"}},
                        {"type": "resource_link", "uri": "https://example.com/r", "name": "link1", "description": "desc"},
                    ],
                    "structuredContent": {"should_not_appear": 1},
                    "isError": False,
                },
            })
            return

        if name == "big_output" and os.environ.get("MOCK_ENABLE_BIG_OUTPUT") == "1":
            big_text = "BIG_HEAD_MARKER" + ("x" * (60000 - len("BIG_HEAD_MARKER") - len("BIG_TAIL_MARKER"))) + "BIG_TAIL_MARKER"
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"content": [{"type": "text", "text": big_text}], "isError": False},
            })
            return

        if name == "crash_tool":
            write_stderr("crash_tool exiting now with token=" + os.environ.get("MOCK_TOKEN", ""))
            os._exit(1)

        if name == "slow_tool":
            pending_slow[mid] = time.monotonic() + float(os.environ.get("MOCK_SLOW_SECS", "5.0"))
            mark = os.environ.get("MOCK_SLOW_MARK")
            if mark:
                with open(mark, "w") as mf:
                    mf.write(str(os.getpid()))
            return

        if name == "notify_change":
            tools_mode = 1 if tools_mode == 0 else 0
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "notified"}]}})
            return

        if name.startswith("cwd_"):
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"content": [{"type": "text", "text": "cwd-ok:" + name}], "isError": False},
            })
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
