#!/usr/bin/env bash
# task-ledger-e2e.sh — 任务账本端到端（真模型，喂的是真实使用姿势）。
#
# 何时跑：改了任务语义（投递、轮次配对、状态机、身份判定、update/assign）、
# 任务信封、任务 CLI 之后。断言全是确定性检查（查状态/日志/轮次数），
# 没有 LLM judge；模型只负责「照信封里的话做」。
#
# 环境：自起隔离 daemon（独立 data_dir + 独立 socket + 剥离 [[channels]]
# 的 config），随时可跑，不碰生产 data_dir / 生产 daemon / 任何 IM 平台。
# config 从 ~/.yomi/config.toml 复制并删除全部 [[channels]] 块（保留模型
# 凭证）——本套件需要真实模型调用，没有凭证会大面积超时。
#
# 需要：target/debug/yomi（先 `cargo build -p cli`）。
# 用法：evals/task-ledger-e2e.sh    （约 10 分钟，含 8 次真实模型调用）
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
YOMI="${YOMI:-$ROOT/target/debug/yomi}"
[ -x "$YOMI" ] || { echo "build CLI first: cargo build -p cli"; exit 2; }

# ── 0. 隔离环境 ──
# 从 yomi 会话里跑时进程环境自带 YOMI_DATA_DIR/YOMI_SOCKET，必须显式覆盖。
E2E="$(mktemp -d /tmp/yomi-task-e2e.XXXXXX)"
DATA="$E2E/data"; mkdir -p "$DATA"
SOCK="$E2E/daemon.sock"
REAL_CONFIG="$HOME/.yomi/config.toml"
if [ -f "$REAL_CONFIG" ]; then
  awk '/^\[\[channels\]\]/ { skip=1; next }
       skip && /^\[/ && $0 !~ /^\[channels[.\]]/ { skip=0 }
       !skip { print }' "$REAL_CONFIG" > "$E2E/config.toml"
else
  echo "WARN: no $REAL_CONFIG; no model credentials, most scenarios will time out" >&2
  printf '# empty\n' > "$E2E/config.toml"
fi
export YOMI_DATA_DIR="$DATA" YOMI_CONFIG="$E2E/config.toml" YOMI_SOCKET="unix://$SOCK"

PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "PASS  $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL  $1"; }

# 断言一律先取回整段输出再匹配：yomi 的 stdout 被下游提前关闭时按 SIGPIPE
# 退出（正确行为），而 `set -o pipefail` 会把这种 141 当成断言失败。
show()      { "$YOMI" task show "$1" 2>/dev/null; }
list_all()  { "$YOMI" task list --limit 200 2>/dev/null; }
log_of()    { show "$1" | sed -n '/^log /,$p'; }
turns_line(){ show "$1" | awk -F': *' '/^turns/{print $2}'; }
turns_of()  { turns_line "$1" | awk '{print $1}'; }
status_of() { list_all | awk -F'|' -v id="$1" '{gsub(/[ #]/,"",$2); gsub(/ /,"",$3); if($2==id) print $3}'; }
field_of()  { show "$1" | awk -F': *' -v key="$2" '{k=$1; gsub(/ +$/,"",k); if (k==key) print $2}'; }
show_has()  { local out; out=$(show "$1"); [[ $out == *"$2"* ]]; }
log_has()   { local out; out=$(log_of "$1"); [[ $out == *"$2"* ]]; }
blocked_has() { local out; out=$("$YOMI" task list --status blocked 2>/dev/null); [[ $out == *"$1"* ]]; }

wait_for() { # wait_for <描述> <超时秒> <命令>
  local desc=$1 timeout=$2; shift 2
  local i=0
  while [ $i -lt "$timeout" ]; do
    if eval "$@" >/dev/null 2>&1; then ok "$desc"; return 0; fi
    sleep 2; i=$((i+2))
  done
  bad "$desc (timeout ${timeout}s)"; return 1
}

HELP=$("$YOMI" task create --help 2>&1)
[[ $HELP == *"--start"* ]] || { echo "stale binary (no task create --start): cargo build -p cli"; exit 2; }

test_daemon_pids() { # 只认本目录 data_dir 的那个 daemon，别碰生产
  pgrep -f "target/debug/yomi daemon start" 2>/dev/null | while read -r p; do
    ps eww -p "$p" 2>/dev/null | grep -q "YOMI_DATA_DIR=$DATA" && echo "$p"
  done
}

kill_test_daemons() {
  local pids; pids=$(test_daemon_pids)
  [ -n "$pids" ] && kill -9 $pids 2>/dev/null
  sleep 1
}

cleanup() {
  "$YOMI" daemon stop >/dev/null 2>&1 || true
  kill_test_daemons
  # 失败时留着现场（data dir + daemon 日志），方便回看哪一轮没照约定收尾
  if [ "$FAIL" -gt 0 ]; then
    echo "现场保留在 $E2E"
  else
    rm -rf "$E2E"
  fi
}
trap cleanup EXIT

# 跑前清场：上一轮遗留的 daemon 会占着同一个 socket，让「重启」断言失真
kill_test_daemons
rm -f "$SOCK"
"$YOMI" daemon start >>"$E2E/daemon.log" 2>&1 &
for _ in $(seq 1 50); do
  "$YOMI" task list --limit 1 >/dev/null 2>&1 && break
  sleep 0.2
done
if ! "$YOMI" task list --limit 1 >/dev/null 2>&1; then
  echo "isolated daemon failed to start"; cat "$E2E/daemon.log"; exit 2
fi
ok "起测试 daemon"

echo "== 场景 1：create --start → agent 收尾 done"
OUT=$("$YOMI" task create "E2E-1 一句话汇报" --body "不要调用任何工具，直接用一句话回答，然后用 CLI 声明 done（--note 写「收到」）。" --start)
T1=$(echo "$OUT" | awk '{print $1}' | tr -d '#')
[ -n "$T1" ] && ok "create --start 返回 id" || bad "create --start"
wait_for "任务变 done" 150 "[ \"\$(status_of $T1)\" = done ]"
log_has "$T1" "turn started" && ok "日志有一轮开始" || bad "日志有 turn_started"
wait_for "日志出现一轮结束" 60 "log_has $T1 'turn ended (completed)'"
log_has "$T1" "status → done" && ok "日志有状态变化" || bad "日志有 status done"
[ "$(turns_of "$T1")" = 1 ] && ok "轮次数 1" || bad "轮次数 ($(turns_of "$T1"))"

echo "== 场景 2：blocked → 人评论自动解封 → 再跑一轮 → done"
T2=$("$YOMI" task create "E2E-2 卡住路径" --body "用 CLI 声明 blocked：--on human --reason \"等确认范围\"，别做别的。" --start | awk '{print $1}' | tr -d '#')
wait_for "任务变 blocked:human" 150 "[ \"\$(status_of $T2)\" = blocked:human ]"
blocked_has "$T2" && ok "blocked 列表包含它" || bad "blocked 列表"
# 等这一轮真的收口再回答：轮次还在跑时投进来的评论会被并进当前轮，不开新一轮，
# 「跑了两轮」的断言就成了时序赌博。
wait_for "这一轮收口" 90 "log_has $T2 'turn ended' && ! show_has $T2 '(running)'"
"$YOMI" task comment "$T2" "范围定了：只发 kernel、不动 GUI、回滚窗口按一版算；照这个做，然后用 CLI 声明 done。" >/dev/null \
  && ok "人评论" || bad "人评论"
[ "$(status_of "$T2")" = open ] || [ "$(status_of "$T2")" = done ] && ok "评论后自动回到 open" || bad "评论后状态 ($(status_of "$T2"))"
wait_for "回答后任务变 done" 240 "[ \"\$(status_of $T2)\" = done ]"
log_has "$T2" "status → open" && ok "日志记了自动解封" || bad "日志有自动解封"
[ "$(turns_of "$T2")" -ge 2 ] && ok "第二轮真的跑了" || bad "第二轮没跑 ($(turns_of "$T2"))"

echo "== 场景 3：agent 轮内不带 task id 也能评论与收尾"
T3=$("$YOMI" task create "E2E-3 轮内身份" --body "按顺序做两件事：1) 运行 \`yomi task comment \"轮内评论\"\`（不要带 task id）；2) 运行 \`yomi task status done --note \"轮内收尾\"\`（同样不带 id）。" --start | awk '{print $1}' | tr -d '#')
wait_for "任务变 done" 180 "[ \"\$(status_of $T3)\" = done ]"
log_has "$T3" "轮内评论" && ok "轮内评论落在本任务上" || bad "轮内评论 (log: $(log_of "$T3" | tr '\n' '/'))"
log_has "$T3" "轮内收尾" && ok "轮内收尾 note 落账" || bad "轮内收尾 note"

echo "== 场景 4：终态任务的评论只留字、不唤醒"
BEFORE=$(turns_of "$T1")
"$YOMI" task comment "$T1" "补一句备忘" >/dev/null && ok "终态评论成功" || bad "终态评论"
sleep 8
log_has "$T1" "补一句备忘" && ok "终态评论进日志" || bad "终态评论进日志"
[ "$(turns_of "$T1")" = "$BEFORE" ] && ok "没有起新一轮" || bad "被唤醒了 ($BEFORE → $(turns_of "$T1"))"
[ "$(status_of "$T1")" = done ] && ok "状态仍是 done" || bad "状态被改"

echo "== 场景 5：cancel 停掉正在跑的一轮"
T5=$("$YOMI" task create "E2E-5 取消" --body "先运行 sleep 120，然后再说 done。别提前结束。" --start | awk '{print $1}' | tr -d '#')
wait_for "任务进入跑着状态" 90 "[ \"\$(status_of $T5)\" = open ] && log_has $T5 'turn started' && show_has $T5 '(running)'"
sleep 5
"$YOMI" task status cancelled "$T5" --note "方向变了" >/dev/null && ok "cancel" || bad "cancel"
[ "$(status_of "$T5")" = cancelled ] && ok "状态 cancelled" || bad "状态 ($(status_of "$T5"))"
wait_for "日志出现 turn ended (cancelled)" 60 "log_has $T5 'turn ended (cancelled)'"

echo "== 场景 6：assign 换绑会话（不投递）"
T6=$("$YOMI" task create "E2E-6 换绑" --body "占位，不会被派发。" | awk 'NR==1 {print $1}' | tr -d '#')
SID=$("$YOMI" session list 2>/dev/null | awk '/^sess_/ {print $1; exit}')
if [ -n "$T6" ] && [ -n "$SID" ]; then
  "$YOMI" task assign "$T6" --session "$SID" >/dev/null && ok "assign 到已有会话" || bad "assign"
  log_has "$T6" "assigned" && ok "日志记了改绑" || bad "改绑日志"
  [ "$(turns_of "$T6")" = 0 ] && ok "改绑没起轮次" || bad "改绑起了轮次"
else
  bad "assign 前置（T6=${T6} SID=${SID}）"
fi

echo "== 场景 7：daemon 被杀 → 重启补一条 turn ended(shutdown)"
# agent 不一定老老实实跑 sleep，抢在轮结束前杀掉才算测到；抢不到就重来
T7=""
for attempt in 1 2 3; do
  C=$("$YOMI" task create "E2E-7 中断$attempt" --body "用 bash 工具执行这条命令，必须真的执行，别跳过：sleep 600。跑完再用一句话回答。" --start | awk '{print $1}' | tr -d '#')
  started=0
  for i in $(seq 1 300); do
    if log_has "$C" "turn started"; then started=1; break; fi
    sleep 0.3
  done
  if [ "$started" != 1 ]; then bad "任务开跑（第 $attempt 次）"; continue; fi
  if log_has "$C" "turn ended"; then echo "  第 $attempt 次：轮已自行结束，重来"; continue; fi
  PID=$(test_daemon_pids | head -1)
  if [ -n "$PID" ]; then kill -9 "$PID"; ok "kill -9 daemon (pid $PID)"; else bad "找不到 daemon pid"; fi
  sleep 2
  ps -p "$PID" >/dev/null 2>&1 && bad "daemon 还在（kill 无效）" || ok "daemon 确实死了"
  T7=$C; break
done
[ -n "$T7" ] || bad "三轮都没抢到运行中的轮"
if [ -n "$T7" ]; then
  "$YOMI" daemon start >>"$E2E/daemon2.log" 2>&1 &
  sleep 8
  grep -q "already running" "$E2E/daemon2.log" && bad "旧 daemon 没死（重启无效）" || ok "daemon 重启"
  wait_for "重启后补 turn ended(shutdown)" 60 "log_has $T7 'turn ended (shutdown)'"
  [ "$(status_of "$T7")" = open ] && ok "任务仍 open（没被误关）" || bad "任务状态 ($(status_of "$T7"))"
fi

echo "== 场景 8：连发两条评论，开轮与收口必须配对"
T8=$("$YOMI" task create "E2E-8 连发" --body "每次收到消息都只回一句话，不要调用任何工具，也不要改任务状态。" --start | awk '{print $1}' | tr -d '#')
sleep 1
"$YOMI" task comment "$T8" "第二条：再回一句话就行。" >/dev/null
"$YOMI" task comment "$T8" "第三条：同样只回一句话。" >/dev/null
# 队列排空后：开轮数 = 收口数，且没有半截的轮次
pairs=0
for i in $(seq 1 60); do
  L=$(log_of "$T8")
  started=$(echo "$L" | grep -c 'turn started')
  ended=$(echo "$L" | grep -c 'turn ended')
  if [ "$started" -ge 2 ] && [ "$started" = "$ended" ]; then pairs=$((pairs+1)); else pairs=0; fi
  [ "$pairs" -ge 3 ] && break
  sleep 2
done
L=$(log_of "$T8")
started=$(echo "$L" | grep -c 'turn started')
ended=$(echo "$L" | grep -c 'turn ended')
[ "$started" -ge 2 ] && ok "跑了两轮以上（${started}）" || bad "只跑了 ${started} 轮"
[ "$started" = "$ended" ] && ok "开轮与收口配对（${started}/${ended}）" || bad "开轮 ${started} / 收口 ${ended} 不配对"
show_has "$T8" "(running)" && bad "队列排空后仍显示在跑" || ok "队列排空后不在跑"

echo "== 场景 9：改标题与正文（不动状态、不投递）"
T9=$("$YOMI" task create "E2E-9 旧标题" --body "旧正文" | awk '{print $1}' | tr -d '#')
TURNS_BEFORE=$(turns_of "$T9")
"$YOMI" task update "$T9" --title "E2E-9 新标题" --body "新正文" >/dev/null && ok "update 成功" || bad "update"
show_has "$T9" "E2E-9 新标题" && ok "标题改了" || bad "标题没改"
show_has "$T9" "新正文" && ok "正文改了" || bad "正文没改"
log_has "$T9" "edited title, body" && ok "日志记了改了哪几项" || bad "日志没有 edit"
[ "$(field_of "$T9" status)" = open ] && ok "状态没变" || bad "状态被改了"
TURNS_AFTER=$(turns_of "$T9")
[ "$TURNS_BEFORE" = "$TURNS_AFTER" ] && ok "没有因此起一轮" || bad "改文档触发了投递"
"$YOMI" task update "$T9" >/dev/null 2>&1 && bad "空 update 应报错" || ok "空 update 报错"
"$YOMI" task update "$T9" --title "   " >/dev/null 2>&1 && bad "空标题应报错" || ok "空标题报错"

echo "== 场景 10：字数上限（超了报错，指向文件）"
LONG_TITLE=$(printf '标%.0s' $(seq 1 61))
LONG_BODY=$(printf '文%.0s' $(seq 1 801))
ERR=$("$YOMI" task create "$LONG_TITLE" 2>&1 >/dev/null; )
[[ $ERR == *"limit 60"* ]] && ok "超长标题报错并给出上限" || bad "超长标题（$ERR）"
[[ $ERR == *"file"* ]] && ok "报错指向文件" || bad "报错没指向文件（$ERR）"
ERR=$("$YOMI" task update "$T9" --body "$LONG_BODY" 2>&1 >/dev/null; )
[[ $ERR == *"limit 800"* ]] && ok "超长正文报错并给出上限" || bad "超长正文（$ERR）"
[ "$(field_of "$T9" status)" = open ] && ok "被拒的改动没落库" || bad "被拒的改动改了状态"

echo
echo "结果：PASS=${PASS} FAIL=${FAIL}"
[ "${FAIL}" = 0 ]
