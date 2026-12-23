#!/usr/bin/env bash
# token 效率三臂 eval：同一批任务、同模型、三策略（直调逐轮 / shell 裸编排 / python sdk）
# 正确性不对脚本断言：各臂答案对 GROUND_TRUTH 人工核验（token 数是主指标）。
set -uo pipefail
ROOT="$HOME/repos/yomi"
YOMI="$ROOT/target/debug/yomi"
E2E="$(mktemp -d /tmp/yomi-token-eval.XXXXXX)"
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
DB="$DATA/yomi.db"
WD="$E2E/work"; mkdir -p "$WD"

# ── 任务夹具：20 个文件，TODO 次数 = (i*7)%6（0..5）──
python3 - << PY
total = 0; ge3 = []
for i in range(1, 21):
    n = (i * 7) % 6
    total += n
    if n >= 3: ge3.append(f"data_{i:02d}.txt")
    with open(f"$WD/data_{i:02d}.txt", "w") as f:
        f.write("\n".join(f"line {j} " + ("TODO item" if j < n else "note") for j in range(20)))
print(f"GROUND_TRUTH total={total} ge3={','.join(ge3)}")
PY

cleanup() { "$YOMI" daemon stop >/dev/null 2>&1 || true; }
trap cleanup EXIT INT TERM

"$YOMI" daemon start >>"$E2E/daemon.log" 2>&1 &
for i in $(seq 1 50); do "$YOMI" rpc hello >/dev/null 2>&1 && break; sleep 0.2; done

run_arm() {  # $1=arm名 $2=prompt
  local arm="$1" prompt="$2" t0 t1 sid
  t0=$(date +%s)
  (cd "$WD" && "$YOMI" run "$prompt" > "$E2E/out_$arm.txt" 2>&1)
  t1=$(date +%s)
  sid=$(grep -oE 'sess_[A-Za-z0-9]+' "$E2E/out_$arm.txt" | head -1)
  sqlite3 "$DB" "SELECT '$arm', SUM(prompt_tokens), SUM(completion_tokens), SUM(COALESCE(cached_tokens,0)), COUNT(*), $((t1-t0)), '$sid' FROM token_usage WHERE session_id='$sid' AND usage_type='normal';"
}

COMMON='工作目录里有 data_01.txt 到 data_20.txt 共 20 个文件，每个 20 行。统计每个文件中 "TODO" 出现的次数，最后给出两项：TODO 总次数、次数≥3 的文件名列表。数字必须准确，只报最终结果即可。'

run_arm "A_direct" "$COMMON 要求：逐个用 read 工具读取每个文件（一次一个文件，不要用 shell、不要写脚本）。"

run_arm "B_shell"  "$COMMON 要求：写一个 bash 脚本用 shell 工具（default 模式）执行——脚本里在循环中用 yomi tool call read '{\"path\":...}' --format json 逐文件读取（session 已注入），python3 或 jq 解析汇总。"

run_arm "C_python" "$COMMON 要求：用 run_code 工具——from yomi import tools，循环 tools.read(path=...) 逐文件读取并汇总，print 结果。"

echo "E2E dir: $E2E"
