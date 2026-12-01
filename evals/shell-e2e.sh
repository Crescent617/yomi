#!/usr/bin/env bash
# shell-e2e.sh — shell 工具执行语义的端到端回归（无真实模型调用）。
#
# 隔离方式：独立 data_dir + 独立 config + 本地桩模型（evals/stub_model.py
# 实现 OpenAI chat/completions SSE），`yomi run --fg` 起进程内 kernel，
# 桩模型只发一条 shell 工具调用、随后把工具结果原样回显成回答——断言全部
# 落在「工具真的做了什么」上。
#
# 覆盖：正常退出、非零退出、信号终止、显式 timeout 保留部分输出、
# 非 UTF-8 输出、后台启动 + 完成通知。
#
# 用法：evals/shell-e2e.sh    （需 target/debug/yomi；约 30 秒，无模型调用）

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
YOMI="${YOMI:-$ROOT/target/debug/yomi}"
[ -x "$YOMI" ] || { echo "build CLI first: cargo build -p cli"; exit 2; }
command -v python3 >/dev/null || { echo "need python3"; exit 2; }

E2E="$(mktemp -d /tmp/yomi-shell-e2e.XXXXXX)"
DATA="$E2E/data"
WORK="$E2E/work"
mkdir -p "$DATA" "$WORK"
export TMPDIR="$E2E/tmp"
mkdir -p "$TMPDIR"
SPEC="$E2E/spec.json"
STUB_LOG="$E2E/requests.ndjson"
export STUB_SPEC="$SPEC" STUB_LOG="$STUB_LOG"

PORT="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"

STUB_PID=""
cleanup() {
  [ -n "$STUB_PID" ] && kill "$STUB_PID" 2>/dev/null
  rm -rf "$E2E"
}
trap cleanup EXIT

python3 "$ROOT/evals/stub_model.py" "$PORT" &
STUB_PID=$!
for _ in $(seq 1 50); do
  if python3 - "$PORT" <<'PY' >/dev/null 2>&1
import socket, sys
s = socket.socket()
s.settimeout(0.2)
sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)
PY
  then break; fi
  sleep 0.1
done

CONFIG="$E2E/config.toml"
cat >"$CONFIG" <<EOF
auto_approve = "dangerous"

[agent]
max_iterations = 0
name = "eval"
default_model = "stub"

[[models]]
name = "stub"
provider = "openai"
model_id = "stub-model"
endpoint = "http://127.0.0.1:$PORT/v1"
api_key = "stub-key"
max_tokens = 4096
context_window = 64000
EOF

PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "PASS  $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL  $1 — $2"; }

# run_case <名字> <工具调用 JSON> <必须出现的片段...>
run_case() {
  local name="$1" spec="$2"; shift 2
  printf '%s' "$spec" >"$SPEC"
  local out
  out="$("$YOMI" run --fg -c "$CONFIG" -d "$WORK" "run it" 2>&1)"
  local needle
  for needle in "$@"; do
    if ! printf '%s' "$out" | grep -qF -- "$needle"; then
      bad "$name" "missing [$needle]; output: $(printf '%s' "$out" | tr '\n' ' ' | cut -c1-400)"
      return
    fi
  done
  ok "$name"
}

# 正常退出：输出原样交回，状态行是 completed。
run_case "sync 正常退出" \
  '{"tool":"shell","arguments":{"command":"echo hello-from-eval"}}' \
  "TOOL_RESULT_START" "hello-from-eval" "exit code: 0"

# 非零退出：不算工具错误，但状态行如实写。
run_case "sync 非零退出" \
  '{"tool":"shell","arguments":{"command":"echo partial; exit 3"}}' \
  "partial" "exit code: 3"

# 信号终止：必须报出信号号（OOM / kill -9 排查靠这行）。
run_case "sync 信号终止" \
  '{"tool":"shell","arguments":{"command":"kill -9 $$"}}' \
  "killed by signal 9"

# 显式 timeout：到点收掉，但已产生的输出要交回。
run_case "sync 超时保留输出" \
  '{"tool":"shell","arguments":{"command":"echo before-timeout; sleep 30","timeout":1}}' \
  "before-timeout" "[timed out]"

# 非 UTF-8 输出不能把流读死。
run_case "sync 非 UTF-8" \
  '{"tool":"shell","arguments":{"command":"printf \u0027\\377\\376ok\\n\u0027"}}' \
  "ok" "[exit code: 0]"

# 后台启动：立刻返回 task 信息与日志路径。
run_case "background 启动" \
  '{"tool":"shell","arguments":{"command":"sleep 0.2; echo bg-done","background":true}}' \
  "started (PID:" "Output file:"

# 截断输出：结果里给出的日志路径必须真实存在、且比返回的正文长。
printf '%s' '{"tool":"shell","arguments":{"command":"python3 -c \"print(chr(120)*200000)\""}}' >"$SPEC"
OUT="$("$YOMI" run --fg -c "$CONFIG" -d "$WORK" "run it" 2>&1)"
LOGPATH="$(printf '%s' "$OUT" | sed -n 's/.*Log file: \([^ "]*\).*/\1/p' | head -1)"
if [ -n "$LOGPATH" ] && [ -s "$LOGPATH" ] && [ "$(wc -c <"$LOGPATH")" -gt 100000 ]; then
  ok "截断输出保留日志（${LOGPATH}）"
else
  bad "截断输出保留日志" "path=[$LOGPATH] exists=$([ -n "$LOGPATH" ] && [ -f "$LOGPATH" ] && echo yes || echo no); got: $(printf '%s' "$OUT" | tr '\n' ' ' | cut -c1-300)"
fi

echo
echo "== $PASS passed, $FAIL failed =="
[ "$FAIL" -eq 0 ]
