#!/usr/bin/env bash
set -uo pipefail
ROOT="$HOME/repos/yomi"
YOMI="$ROOT/target/debug/yomi"
E2E="$(mktemp -d /tmp/yomi-toolcall-e2e.XXXXXX)"
DATA="$E2E/data"; mkdir -p "$DATA"
SOCK="$E2E/daemon.sock"
REAL_CONFIG="$HOME/.yomi/config.toml"
if [ ! -f "$REAL_CONFIG" ]; then
  echo "need $REAL_CONFIG (model credentials)" >&2; exit 2
fi
awk '/^\[\[channels\]\]/ { skip=1; next }
     skip && /^\[/ && $0 !~ /^\[channels[.\]]/ { skip=0 }
     !skip { print }' "$REAL_CONFIG" > "$E2E/config.toml"
export YOMI_DATA_DIR="$DATA" YOMI_CONFIG="$E2E/config.toml" YOMI_SOCKET="unix://$SOCK"
# code mode 是显式信任开关（不受 features.all 覆盖），eval 显式打开
export YOMI_ENABLE_RUN_CODE=true
PASS=0; FAIL=0
ok()   { PASS=$((PASS+1)); echo "PASS  $1"; }
bad()  { FAIL=$((FAIL+1)); echo "FAIL  $1 — $2"; }

cat > "$E2E/check_env.py" << 'PY'
import sys, json
e = json.load(sys.stdin)
missing = [k for k in ("ok","output_text","truncated") if k not in e]
sys.exit(0 if not missing and e["ok"] is True and e["truncated"] is False else 1)
PY
cat > "$E2E/check_schema.py" << 'PY'
import sys, json
e = json.load(sys.stdin)
sys.exit(0 if e.get("ok") is False and e.get("input_schema") else 1)
PY

cleanup() { "$YOMI" daemon stop >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

"$YOMI" daemon start >>"$E2E/daemon.log" 2>&1 &
for i in $(seq 1 50); do "$YOMI" rpc hello >/dev/null 2>&1 && break; sleep 0.2; done

SID=$("$YOMI" rpc create_session '{}' | python3 -c 'import sys,json;print(json.load(sys.stdin))')
echo "session: $SID"

out=$(env -u YOMI_SESSION_ID "$YOMI" tool call cron '{"action":"list"}' 2>&1); code=$?
[ $code -eq 4 ] && ok "fail-closed 无 session exit 4" || bad "fail-closed" "exit=$code out=$out"

out=$(YOMI_SESSION_ID=$SID "$YOMI" tool call cron '{"action":"list"}' 2>&1); code=$?
[ $code -eq 0 ] && ok "text 模式 cron list exit 0" || bad "text cron list" "exit=$code out=$out"

if YOMI_SESSION_ID=$SID "$YOMI" tool call cron '{"action":"list"}' --format json | python3 "$E2E/check_env.py"; then
  ok "json envelope 形状"
else
  bad "json envelope" "shape check failed"
fi

out=$(YOMI_SESSION_ID=$SID "$YOMI" tool call no_such_tool '{}' 2>&1); code=$?
[ $code -eq 4 ] && ok "未知工具 exit 4" || bad "未知工具" "exit=$code out=$(echo "$out"|head -c 120)"

YOMI_SESSION_ID=$SID "$YOMI" tool call cron '{"action":42}' --format json > "$E2E/badargs.json" 2>/dev/null
if python3 "$E2E/check_schema.py" < "$E2E/badargs.json"; then
  ok "校验失败带 input_schema"
else
  bad "校验失败" "no input_schema"
fi
YOMI_SESSION_ID=$SID "$YOMI" tool call cron '{"action":42}' >/dev/null 2>&1
[ $? -eq 1 ] && ok "校验失败 exit 1" || bad "校验失败 exit" "exit=$?"

# 嵌套调用静默：脚本/CLI 经 yomi tool call 的执行不发 tool event
#（2026-12-23 hrli 拍板——事件流只呈现模型直调）。捕获窗口内只有
# 这一次嵌套调用在跑，出现任何 tool start 事件即违规。
"$YOMI" events --all > "$E2E/events.ndjson" 2>&1 &
EVPID=$!
sleep 0.5
YOMI_SESSION_ID=$SID "$YOMI" tool call cron '{"action":"list"}' >/dev/null
sleep 0.5
kill $EVPID 2>/dev/null
if grep -q '"start":{' "$E2E/events.ndjson"; then
  bad "嵌套静默" "嵌套调用发了 tool event: $(grep '"start":{' "$E2E/events.ndjson" | head -c 120)"
else
  ok "嵌套调用不发 tool event"
fi

# serve 常驻通道：顺序调用复用单进程单连接（连接内 3 连发应远快于
# 逐调用 subprocess），通道运行期存活、脚本结束即退出；降级开关与
# 错误契约（input_schema 一轮自纠）同路径验证。
cat > "$E2E/serve_check.py" << 'PY'
import os, subprocess as sp, time
from yomi import tools, ToolError
t0 = time.perf_counter()
for _ in range(3):
    assert isinstance(tools.cron(action="list"), list)
dt = time.perf_counter() - t0
alive = bool(sp.run(["pgrep", "-f", "yomi tool serve"],
                    capture_output=True, text=True).stdout.strip())
assert alive, "serve channel not running during script"
os.environ["YOMI_TOOL_SERVE"] = "off"
assert isinstance(tools.cron(action="list"), list), "subprocess fallback broken"
del os.environ["YOMI_TOOL_SERVE"]
try:
    tools.cron(action=42)
    raise SystemExit("schema error not raised")
except ToolError as e:
    assert "input schema" in str(e), f"no input_schema in: {e}"
print(f"serve e2e ok ({dt:.3f}s/3 calls)")
PY
src_json=$(python3 -c 'import json,sys;print(json.dumps(open(sys.argv[1]).read()))' "$E2E/serve_check.py")
out=$(YOMI_SESSION_ID=$SID "$YOMI" tool call run_code "{\"source\": $src_json, \"timeout\": 120}" --format json 2>&1)
if echo "$out" | grep -q "serve e2e ok"; then
  ok "serve 通道 + 降级 + 错误契约"
  echo "$out" | grep -o "serve e2e ok.*" | head -1
else
  bad "serve 通道" "$(echo "$out" | head -c 300)"
fi

# tools.help：编排脚本的契约发现面（desc + input_schema），未知工具
# 报错不伪装。
cat > "$E2E/help_check.py" << 'PY'
from yomi import tools, ToolError
h = tools.help("cron")
assert isinstance(h, dict) and "description" in h and "input_schema" in h
assert "action" in h["input_schema"]["required"]
try:
    tools.help("no_such_tool")
    raise SystemExit("unknown tool did not raise")
except ToolError:
    pass
print("help e2e ok")
PY
src_json=$(python3 -c 'import json,sys;print(json.dumps(open(sys.argv[1]).read()))' "$E2E/help_check.py")
out=$(YOMI_SESSION_ID=$SID "$YOMI" tool call run_code "{\"source\": $src_json, \"timeout\": 120}" --format json 2>&1)
if echo "$out" | grep -q "help e2e ok"; then
  ok "tools.help 契约发现"
else
  bad "tools.help" "$(echo "$out" | head -c 300)"
fi

# 本轮 fix 批次的脚本契约（嵌套调用 for_script 路径）：
# - glob 返回结构化 dict（files/total/truncated），绝对路径，无展示层头部
# - read 整读保留文件尾换行（bytes 级一致）
# - ToolError 是裸全局名（sitecustomize 注入），except 零 import
# - glob truncated=true 按数据损坏 raise；infra 失败明示同参数重试安全
cat > "$E2E/script_contract.py" << 'PY'
import os, tempfile, pathlib

# infra 失败（CLI 无 JSON 信封）：明示「同参数重试安全」，不误读为参数错。
# 关掉 serve 通道 + 指到必然失败的二进制，确保走 subprocess 降级路径。
os.environ["YOMI_TOOL_SERVE"] = "off"
os.environ["YOMI_EXE"] = "/usr/bin/false"
try:
    tools.cron(action="list")
    raise SystemExit("expected ToolError for infra failure")
except ToolError as e:
    assert "retrying with the same arguments is safe" in str(e), e
os.environ.pop("YOMI_EXE")
os.environ.pop("YOMI_TOOL_SERVE")

d = tempfile.mkdtemp()
pathlib.Path(d, "a.txt").write_text("x\n")
pathlib.Path(d, "b.txt").write_text("y\n")
r = tools.glob(pattern="*.txt", path=d)
assert isinstance(r, dict), f"glob script output must be a dict: {r!r}"
assert r["total"] == 2 and r["truncated"] is False, r
assert all(os.path.isabs(p) for p in r["files"]), r["files"]
assert not any("Found " in p for p in r["files"])
# truncated=true = 不完整子集：按数据损坏 raise，不许静默进汇总
try:
    tools.glob(pattern="*.txt", path=d, limit=1)
    raise SystemExit("expected ToolError for truncated glob")
except ToolError as e:
    assert "truncated" in str(e), e
c = tools.read(path=os.path.join(d, "a.txt"))
assert c == "x\n", repr(c)
try:
    tools.cron(action=42)
    raise SystemExit("expected ToolError")
except ToolError:
    pass
print("script contract e2e ok")
PY
src_json=$(python3 -c 'import json,sys;print(json.dumps(open(sys.argv[1]).read()))' "$E2E/script_contract.py")
out=$(YOMI_SESSION_ID=$SID "$YOMI" tool call run_code "{\"source\": $src_json, \"timeout\": 120}" --format json 2>&1)
if echo "$out" | grep -q "script contract e2e ok"; then
  ok "for_script 契约（glob 结构化/read 尾换行/ToolError 裸名）"
else
  bad "for_script 契约" "$(echo "$out" | head -c 300)"
fi

prompt='用 shell 工具（command 参数）执行，不要直接调用其他工具：运行 `yomi tool call cron "{\"action\":\"list\"}" --format json`，告诉我 exit code 和输出第一行。'
result=$(cd "$E2E" && "$YOMI" run "$prompt" 2>&1 | tail -30)
if echo "$result" | grep -qi "exit code.*0\|exit.*0.*{"; then
  ok "真模型 shell 内嵌套 yomi tool call"
  echo "----- 模型回答尾部 -----"; echo "$result" | tail -6
else
  bad "真模型嵌套编排" "$(echo "$result" | tail -3 | head -c 300)"
fi

echo "== $PASS passed, $FAIL failed =="
echo "E2E dir: $E2E"
