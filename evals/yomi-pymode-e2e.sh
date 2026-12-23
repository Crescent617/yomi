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
# code mode 是显式信任开关（不受 features.all 覆盖），eval 显式打开
export YOMI_ENABLE_RUN_CODE=true
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "PASS  $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL  $1 — $2"; }

cleanup() { "$YOMI" daemon stop >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

"$YOMI" daemon start >>"$E2E/daemon.log" 2>&1 &
for i in $(seq 1 50); do "$YOMI" rpc hello >/dev/null 2>&1 && break; sleep 0.2; done

# 1. run_code + sdk：真模型驱动，COUNT=0 为预期（隔离环境无 cron）
prompt='用 run_code 工具，source 是：
from yomi import tools
jobs = tools.cron(action="list")
print("COUNT=" + str(len(jobs)))
把这次调用的输出原样告诉我。'
result=$(cd "$E2E" && "$YOMI" run "$prompt" 2>&1 | tail -20)
if echo "$result" | grep -q "COUNT=0"; then
  ok "run_code 工具 + from yomi import tools（COUNT=0 正确，无 cron）"
else
  bad "run_code sdk" "$(echo "$result" | tail -5 | head -c 300)"
fi

# 2. sdk 物化检查
if [ -f "$DATA/lib/yomi-sdk/yomi/__init__.py" ]; then
  ok "sdk 物化到 <data_dir>/lib/yomi-sdk"
else
  bad "sdk 物化" "文件不存在"
fi

# 3. 黑名单：agent 必须顶层调用
prompt2='用 run_code 工具，source 是：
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
