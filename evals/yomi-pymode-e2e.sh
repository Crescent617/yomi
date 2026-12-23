#!/usr/bin/env bash
set -uo pipefail
ROOT="$HOME/repos/yomi"
YOMI="$ROOT/target/debug/yomi"
E2E="$(mktemp -d /tmp/yomi-pymode-e2e.XXXXXX)"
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
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "PASS  $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL  $1 — $2"; }

cleanup() { "$YOMI" daemon stop >/dev/null 2>&1 || true; }
trap cleanup EXIT

"$YOMI" daemon start >>"$E2E/daemon.log" 2>&1 &
for i in $(seq 1 50); do "$YOMI" rpc hello >/dev/null 2>&1 && break; sleep 0.2; done
SID=$("$YOMI" rpc create_session '{}' | python3 -c 'import sys,json;print(json.load(sys.stdin))')
echo "session: $SID"

# 1. 裸 python：print 走 stdout，exit 0
out=$("$YOMI" rpc send_message "{\"session_id\":\"$SID\",\"blocks\":[{\"type\":\"text\",\"text\":\"占位\"}]}" >/dev/null 2>&1; true)
# 直接经 RPC 调 shell 工具更确定性——用 tool_call RPC 本身不行（那是本特性）。
# 用真模型驱动更真实，但先用 yomi run 的确定性变体：让模型跑一次 python 模式。
prompt='用 shell 工具，interpreter 参数设为 python，command 是：
from yomi import tools
jobs = tools.cron(action="list")
print("COUNT=" + str(len(jobs)))
把这次 shell 调用的输出原样告诉我。'
result=$(cd "$E2E" && "$YOMI" run "$prompt" 2>&1 | tail -20)
if echo "$result" | grep -q "COUNT=0"; then
  ok "python 模式 + from yomi import tools（COUNT=0 正确，无 cron）"
else
  bad "python 模式 sdk" "$(echo "$result" | tail -5 | head -c 300)"
fi

# 2. sdk 物化检查
if [ -f "$DATA/lib/yomi-sdk/yomi/__init__.py" ]; then
  ok "sdk 物化到 <data_dir>/lib/yomi-sdk"
else
  bad "sdk 物化" "文件不存在"
fi

# 3. 黑名单：agent 必须顶层调用
prompt2='用 shell 工具，interpreter 设为 python，command 是：
from yomi import tools
try:
    tools.agent(instruction="x", description="x")
    print("NO_ERROR")
except Exception as e:
    print("BLOCKED:" + str(e)[:80])
告诉我输出。'
result2=$(cd "$E2E" && "$YOMI" run "$prompt2" 2>&1 | tail -20)
if echo "$result2" | grep -q "BLOCKED"; then
  ok "agent 黑名单拦截"
else
  bad "agent 黑名单" "$(echo "$result2" | tail -5 | head -c 300)"
fi

echo "== $PASS passed, $FAIL failed =="
echo "E2E dir: $E2E"
