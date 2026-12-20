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
# 用法：evals/task-ledger-e2e.sh    （约 12 分钟，十余次真实模型调用）
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
YOMI="${YOMI:-$ROOT/target/debug/yomi}"
[ -x "$YOMI" ] || { echo "build CLI first: cargo build -p cli"; exit 2; }
YOMI="$(cd "$(dirname "$YOMI")" && pwd)/$(basename "$YOMI")"

# ── 0. 隔离环境 ──
# 从 yomi 会话里跑时进程环境自带 YOMI_*，必须显式覆盖/剥离，避免场景 1–10
# 把外层会话误当调用方身份。
unset YOMI_SESSION_ID
E2E="$(mktemp -d /tmp/yomi-task-e2e.XXXXXX)"
# agent 的 shell 工具继承 daemon 的 PATH：把被测二进制放到最前，避免落到
# 系统里已安装的旧版 yomi（旧版不带 caller_session_id，测的就不是本代码）。
mkdir -p "$E2E/bin"
ln -sf "$YOMI" "$E2E/bin/yomi"
export PATH="$E2E/bin:$PATH"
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
# 列表是「一行一件、空格分列」：#12  open  3m ago  标题
status_of() { list_all | awk -v id="#$1" '$1==id {print $2}'; }
field_of()  { show "$1" | awk -F': *' -v key="$2" '{k=$1; gsub(/ +$/,"",k); if (k==key) print $2}'; }
owner_of()  { field_of "$1" owner | awk '{print $1}'; }
show_has()  { local out; out=$(show "$1"); [[ $out == *"$2"* ]]; }
log_has()   { local out; out=$(log_of "$1"); [[ $out == *"$2"* ]]; }
blocked_has() { local out; out=$("$YOMI" task list --status blocked 2>/dev/null); [[ $out == *"$1"* ]]; }
# session_has/session_lacks 只断言 cat 默认文本角色正文（user/steer/interrupted/assistant），
# 不含工具 args/result 与 thinking（断言这些字段会假绿）；stderr 保留，cat 失败靠非零退出码报失败。
session_has() { local out; out=$("$YOMI" session cat "$1" --from 1 --max-bytes 0 --item-bytes 0) || return 1; [[ $out == *"$2"* ]]; }
session_lacks() { local out; out=$("$YOMI" session cat "$1" --from 1 --max-bytes 0 --item-bytes 0) || return 1; [[ $out != *"$2"* ]]; }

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
[[ $HELP == *"--start"* && $HELP == *"--assignee"* && $HELP == *"--owner"* && $HELP == *"--json"* ]] \
  || { echo "stale binary (need task create --start/--assignee/--owner/--json): cargo build -p cli"; exit 2; }
"$YOMI" task set-owner --help >/dev/null 2>&1 \
  || { echo "stale binary (need task set-owner): cargo build -p cli"; exit 2; }

# 执行方交 review 后，由人（无 YOMI_SESSION_ID）或 creator 会话验收结案。
# 不等轮次收口直接 done：review → done 只撤排队信封、不停正在写收尾话的执行轮
# （stop_running=false），执行轮仍应按 completed 收口（场景 12/16b 直接验证这一点）。
wait_turn_idle() { # wait_turn_idle <task id>
  local id=$1 i=0
  while [ $i -lt 90 ]; do
    if ! show_has "$id" '(running)'; then return 0; fi
    sleep 2; i=$((i+2))
  done
  return 1
}
# creator/owner 会话本身也是真 agent，收到 review 通知后可能先一步自行 done。
# 前后都复核状态：已是 done 即验收目标达成，不因脚本与验收方模型抢跑而误报 FAIL。
approve() {
  [ "$(status_of "$1")" = done ] && return 0
  "$YOMI" task status done "$1" --note "验收通过（E2E）" >/dev/null 2>&1 || true
  [ "$(status_of "$1")" = done ]
}
approve_by() {
  [ "$(status_of "$2")" = done ] && return 0
  YOMI_SESSION_ID="$1" "$YOMI" task status done "$2" --note "验收通过（E2E）" >/dev/null 2>&1 || true
  [ "$(status_of "$2")" = done ]
}

test_daemon_pids() { # 只认本目录 data_dir 且 argv 含独立 daemon start 两个参数的 yomi 进程，别碰生产
  local pids=() p stat comm base self_base="${YOMI##*/}"
  for p in $(pgrep -f "daemon start" 2>/dev/null); do
    [[ "$p" =~ ^[0-9]+$ ]] || continue
    if [ "$p" = "$$" ] || [ "$p" = "$PPID" ]; then continue; fi
    kill -0 "$p" 2>/dev/null || continue
    stat=$(ps -o stat= -p "$p" 2>/dev/null) || continue
    case "$stat" in *Z*) continue ;; esac
    comm=$(ps -o comm= -p "$p" 2>/dev/null) || continue
    comm="${comm%%[[:space:]]*}"
    base="${comm##*/}"
    case "$base" in yomi|yomi-*|"$self_base") ;; *) continue ;; esac
    pids+=("$p")
  done
  [ "${#pids[@]}" -gt 0 ] || return 0
  # macOS ps -o command= 把含空格的单参数展开成普通空格，无法区分 'daemon start' 与 daemon start；
  # ps eww 同样按空格拼接且环境值含空格会断。改读内核 NUL 分隔的 argv/envp 精确核对，
  # 不匹配或读取失败一律不输出（宁可不杀也不错杀，优雅停机仍靠 "$YOMI" daemon stop）。
  python3 - "$DATA" "$self_base" "${pids[@]}" <<'PY'
import ctypes
import os
import struct
import sys


def darwin_procargs(pid):
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    mib = (ctypes.c_int * 4)(1, 49, pid, 0)  # CTL_KERN, KERN_PROCARGS2
    size = ctypes.c_size_t(0)
    if libc.sysctl(mib, 4, None, ctypes.byref(size), None, 0) != 0 or size.value <= 4:
        return None
    buf = (ctypes.c_char * size.value)()
    if libc.sysctl(mib, 4, buf, ctypes.byref(size), None, 0) != 0 or size.value <= 4:
        return None
    raw = bytes(buf[:size.value])
    argc = struct.unpack_from("i", raw, 0)[0]
    if argc <= 0:
        return None
    rest = raw[4:]
    nul = rest.find(b"\0")
    if nul < 0:
        return None
    parts = rest[nul:].lstrip(b"\0").split(b"\0")
    return parts[:argc], parts[argc:]


def linux_procargs(pid):
    with open(f"/proc/{pid}/cmdline", "rb") as f:
        parts = f.read().split(b"\0")
    argv = parts[:-1] if parts and parts[-1] == b"" else parts
    with open(f"/proc/{pid}/environ", "rb") as f:
        envp = [e for e in f.read().split(b"\0") if e]
    return argv, envp


want_env = b"YOMI_DATA_DIR=" + os.fsencode(sys.argv[1])
self_base = os.fsencode(sys.argv[2])
for s in sys.argv[3:]:
    try:
        pid = int(s)
        if sys.platform == "darwin":
            got = darwin_procargs(pid)
        elif sys.platform.startswith("linux"):
            got = linux_procargs(pid)
        else:
            got = None
        if got is None:
            continue
        argv, envp = got
        if not argv:
            continue
        base = os.path.basename(argv[0])
        if not (base == b"yomi" or base.startswith(b"yomi-") or base == self_base):
            continue
        if want_env not in envp:
            continue
        if not any(argv[i] == b"daemon" and argv[i + 1] == b"start" for i in range(len(argv) - 1)):
            continue
        print(pid)
    except Exception:
        continue
PY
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
trap 'trap - EXIT; cleanup' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

"$YOMI" daemon start >>"$E2E/daemon.log" 2>&1 &
for _ in $(seq 1 50); do
  "$YOMI" task list --limit 1 >/dev/null 2>&1 && break
  sleep 0.2
done
if ! "$YOMI" task list --limit 1 >/dev/null 2>&1; then
  echo "isolated daemon failed to start"; cat "$E2E/daemon.log"; exit 2
fi
ok "起测试 daemon"

echo "== 场景 1：create --start → agent 交 review，人验收 done"
OUT=$("$YOMI" task create "E2E-1 一句话汇报" --body "不要调用任何工具，直接用一句话回答，然后用 CLI 声明 review（--note 写「收到」）。" --start)
T1=$(echo "$OUT" | awk '{print $1}' | tr -d '#')
[ -n "$T1" ] && ok "create --start 返回 id" || bad "create --start"
wait_for "任务变 review" 150 "[ \"\$(status_of $T1)\" = review ]"
log_has "$T1" "turn started" && ok "日志有一轮开始" || bad "日志有 turn_started"
wait_for "日志出现一轮结束" 60 "log_has $T1 'turn ended (completed)'"
log_has "$T1" "status → review" && ok "日志有 review 状态变化" || bad "日志有 status review"
approve "$T1" && ok "人验收结案" || bad "人验收结案"
wait_for "任务变 done" 60 "[ \"\$(status_of $T1)\" = done ]"
[ "$(turns_of "$T1")" = 1 ] && ok "轮次数 1" || bad "轮次数 ($(turns_of "$T1"))"

echo "== 场景 2：blocked → 人评论自动解封 → 再跑一轮 → review → done"
T2=$("$YOMI" task create "E2E-2 卡住路径" --body "用 CLI 声明 blocked：--on human --reason \"等确认范围\"，别做别的。" --start | awk '{print $1}' | tr -d '#')
wait_for "任务变 blocked:human" 150 "[ \"\$(status_of $T2)\" = blocked:human ]"
blocked_has "$T2" && ok "blocked 列表包含它" || bad "blocked 列表"
# 等这一轮真的收口再回答：轮次还在跑时投进来的评论会被并进当前轮，不开新一轮，
# 「跑了两轮」的断言就成了时序赌博。
wait_for "这一轮收口" 90 "log_has $T2 'turn ended' && ! show_has $T2 '(running)'"
"$YOMI" task comment "$T2" "范围定了：只发 kernel、不动 GUI、回滚窗口按一版算；照这个做，然后用 CLI 声明 review。" >/dev/null \
  && ok "人评论" || bad "人评论"
[ "$(status_of "$T2")" = open ] || [ "$(status_of "$T2")" = review ] && ok "评论后自动回到 open" || bad "评论后状态 ($(status_of "$T2"))"
wait_for "回答后任务变 review" 240 "[ \"\$(status_of $T2)\" = review ]"
log_has "$T2" "status → open" && ok "日志记了自动解封" || bad "日志有自动解封"
approve "$T2" && ok "人验收结案" || bad "人验收结案"
wait_for "任务变 done" 60 "[ \"\$(status_of $T2)\" = done ]"
[ "$(turns_of "$T2")" -ge 2 ] && ok "第二轮真的跑了" || bad "第二轮没跑 ($(turns_of "$T2"))"

echo "== 场景 3：agent 轮内不带 task id 也能评论与交 review"
T3=$("$YOMI" task create "E2E-3 轮内身份" --body "按顺序做两件事：1) 运行 \`yomi task comment \"轮内评论\"\`（不要带 task id）；2) 运行 \`yomi task status review --note \"轮内收尾\"\`（同样不带 id）。" --start | awk '{print $1}' | tr -d '#')
wait_for "任务变 review" 180 "[ \"\$(status_of $T3)\" = review ]"
log_has "$T3" "轮内评论" && ok "轮内评论落在本任务上" || bad "轮内评论 (log: $(log_of "$T3" | tr '\n' '/'))"
log_has "$T3" "轮内收尾" && ok "轮内收尾 note 落账" || bad "轮内收尾 note"
approve "$T3" && ok "轮内 review 被人验收" || bad "轮内 review 验收"
wait_for "任务变 done" 60 "[ \"\$(status_of $T3)\" = done ]"

echo "== 场景 4：终态任务的评论只留字、不唤醒"
BEFORE=$(turns_of "$T1")
"$YOMI" task comment "$T1" "补一句备忘" >/dev/null && ok "终态评论成功" || bad "终态评论"
sleep 8
log_has "$T1" "补一句备忘" && ok "终态评论进日志" || bad "终态评论进日志"
[ "$(turns_of "$T1")" = "$BEFORE" ] && ok "没有起新一轮" || bad "被唤醒了 ($BEFORE → $(turns_of "$T1"))"
[ "$(status_of "$T1")" = done ] && ok "状态仍是 done" || bad "状态被改"

echo "== 场景 5：cancel 停掉正在跑的一轮"
T5=$("$YOMI" task create "E2E-5 取消" --body "先运行 sleep 120，然后再说 review。别提前结束。" --start | awk '{print $1}' | tr -d '#')
wait_for "任务进入跑着状态" 90 "[ \"\$(status_of $T5)\" = open ] && log_has $T5 'turn started' && show_has $T5 '(running)'"
sleep 5
"$YOMI" task status cancelled "$T5" --note "方向变了" >/dev/null && ok "cancel" || bad "cancel"
[ "$(status_of "$T5")" = cancelled ] && ok "状态 cancelled" || bad "状态 ($(status_of "$T5"))"
wait_for "日志出现 turn ended (cancelled)" 60 "log_has $T5 'turn ended (cancelled)'"

echo "== 场景 6：assign 换绑即投递新会话 + 同值幂等不重复投递"
T6=$("$YOMI" task create "E2E-6 换绑" --body "收到本任务执行信封后，不要调用任何工具或 yomi 命令，只回复一句「6已收到改派」并结束本轮。" | awk 'NR==1 {print $1}' | tr -d '#')
if [ -n "$T6" ]; then
  OUT6A=$("$YOMI" task assign "$T6" --new)
  SID6=$(field_of "$T6" session)
  [[ $OUT6A == *"task envelope delivered to the new session"* ]] && ok "6 assign --new 输出说明已投递" || bad "6 assign 输出（$OUT6A）"
  log_has "$T6" "assigned" && ok "日志记了改绑" || bad "改绑日志"
  [ -n "$SID6" ] && ok "assign --new 绑定了新会话" || bad "assign 后 session 为空"
  wait_for "6 assign 后新会话开任务轮并跑完" 120 "[ \"\$(turns_of $T6)\" = 1 ] && log_has $T6 'turn ended (completed)'"
  # 同值重复 assign：幂等返回，不写第二条改绑日志、不再起新一轮。
  OUT6B=$("$YOMI" task assign "$T6" --session "$SID6")
  [[ $OUT6B == *"already bound to the target session"* ]] && ok "6 同值 assign 输出说明未重复投递" || bad "6 同值 assign 输出（$OUT6B）"
  sleep 4
  [ "$(turns_of "$T6")" = 1 ] && [ "$(log_of "$T6" | grep -c 'assigned')" = 1 ] \
    && ok "6 同值重复 assign 幂等（不重复起轮/写日志）" || bad "6 同值 assign 不幂等（turns=$(turns_of "$T6")）"
  env -u YOMI_SESSION_ID "$YOMI" task status cancelled "$T6" --note "场景6完成清理" >/dev/null \
    && [ "$(status_of "$T6")" = cancelled ] && ok "6 收尾取消测试任务" || bad "6 收尾取消"
else
  bad "assign 前置（T6=${T6}）"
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
  # kill -9 后该轮 agent shell 工具留下的孤儿 sleep 600 最长约 10 分钟自行退出，属预期，不另追杀。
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

echo "== 场景 8：连发两条评论（直接 steer），开轮与收口必须配对"
T8=$("$YOMI" task create "E2E-8 连发" --body "每次收到消息都只回一句话，不要调用任何工具，也不要改任务状态。" --start | awk '{print $1}' | tr -d '#')
S8=$(field_of "$T8" session)
sleep 1
"$YOMI" task comment "$T8" "第二条：再回一句话就行。" >/dev/null
"$YOMI" task comment "$T8" "第三条：同样只回一句话。" >/dev/null
# 评论走 steer：可能并入当前轮或合并起一轮，不保证一条评论一轮；
# 不变量是两条都送达、开轮数 = 收口数、排空后不留半截轮次。
pairs=0
for i in $(seq 1 60); do
  L=$(log_of "$T8")
  started=$(echo "$L" | grep -c 'turn started')
  ended=$(echo "$L" | grep -c 'turn ended')
  if [ "$started" -ge 1 ] && [ "$started" = "$ended" ] && session_has "$S8" "第三条"; then
    pairs=$((pairs+1))
  else
    pairs=0
  fi
  [ "$pairs" -ge 3 ] && break
  sleep 2
done
L=$(log_of "$T8")
started=$(echo "$L" | grep -c 'turn started')
ended=$(echo "$L" | grep -c 'turn ended')
session_has "$S8" "第二条" && session_has "$S8" "第三条" && ok "两条 steer 评论都送达会话" || bad "评论未全部送达"
[ "$started" -ge 1 ] && ok "至少跑了一轮（${started}）" || bad "没有开轮"
[ "$started" = "$ended" ] && ok "开轮与收口配对（${started}/${ended}）" || bad "开轮 ${started} / 收口 ${ended} 不配对"
show_has "$T8" "(running)" && bad "队列排空后仍显示在跑" || ok "队列排空后不在跑"

# 确定性的空闲兜底：会话已空闲时人评论，必须独立起一轮并配对收口。
BEFORE8=$(turns_of "$T8")
"$YOMI" task comment "$T8" "第四条：空闲时再回一句话。" >/dev/null
wait_for "空闲时人评论兜底起新轮并收口（轮次 +1）" 90 "[ \"\$(turns_of $T8)\" = \"$((BEFORE8+1))\" ] && [ \"\$(log_of $T8 | grep -c 'turn ended')\" = \"$((BEFORE8+1))\" ] && ! show_has $T8 '(running)'"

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

echo "== 场景 11：creator 派单（--assignee / --json）+ 同会话多任务取消隔离 + 评论落账与 review 回报"
S1=$(field_of "$T1" session)
J11A=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-11a 多任务甲" --body "用 shell 运行 sleep 60，跑完再声明 review，不要提前结束。" --start --json)
T11A=$(echo "$J11A" | sed -n 's/.*"id": \([0-9][0-9]*\).*/\1/p' | head -1)
S2=$(echo "$J11A" | sed -n 's/.*"session_id": "\(sess_[^"]*\)".*/\1/p' | head -1)
if [ -n "$T11A" ] && [ -n "$S2" ]; then
  ok "--json 返回任务编号与 assignee 会话"
else
  bad "--json 解析（T11A=$T11A S2=$S2）"
  echo "结果：PASS=${PASS} FAIL=${FAIL}"
  exit 1
fi
[ -n "$S1" ] && [ "$(field_of "$T11A" creator)" = "$S1" ] && ok "agent 创建记下发起了 creator" || bad "creator 落库 ($(field_of "$T11A" creator))"

OUT11B=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-11b 多任务乙" --body "按顺序做两件事：1) 运行 \`yomi task comment \"乙有疑问\"\`；2) 运行 \`yomi task status review --note \"乙完成\"\`。不要做别的。" --assignee "$S2" --start)
T11B=$(echo "$OUT11B" | awk '{print $1}' | tr -d '#')
[[ $OUT11B == *"(assignee: $S2)"* ]] && ok "默认输出末尾带 assignee id" || bad "默认输出带 assignee ($OUT11B)"

wait_for "甲开跑" 90 "log_has $T11A 'turn started' && show_has $T11A '(running)'"
"$YOMI" task status cancelled "$T11A" --note "取消甲" >/dev/null && ok "取消在跑的甲" || bad "取消甲"
wait_for "甲轮次按 cancelled 收口" 60 "log_has $T11A 'turn ended (cancelled)'"
wait_for "同会话排队的乙交 review" 180 "[ \"\$(status_of $T11B)\" = review ]"
approve_by "$S1" "$T11B" && ok "creator 验收乙并结案" || bad "creator 验收乙"
wait_for "乙转 done" 60 "[ \"\$(status_of $T11B)\" = done ]"
[ "$(status_of "$T11A")" = cancelled ] && [ "$(turns_of "$T11A")" = 1 ] && ok "甲未复活、未多跑" || bad "甲状态异常 ($(status_of "$T11A") / $(turns_of "$T11A"))"
log_has "$T11B" "乙有疑问" && ok "乙的普通评论落在任务账本" || bad "乙的评论落账"
wait_for "乙交 review 的通知送达 creator" 90 "session_has '$S1' '乙完成'"

echo "== 场景 12：creator 评论直接纠偏执行方当前轮"
# steer 在下一步模型调用前注入：让执行方反复跑短命令，下一次迭代即吃到纠偏。
T12=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-12 运行中纠偏" --assignee "$S2" --body "用 shell 运行 sleep 3，跑完一次再单独发起下一次 sleep 3（不要合并成一条命令），连续跑满 20 次后才能用 CLI 声明 review。" --start | awk '{print $1}' | tr -d '#')
wait_for "12 进入运行中" 90 "log_has $T12 'turn started' && show_has $T12 '(running)'"
sleep 3
if [ "$(status_of "$T12")" = open ] && show_has "$T12" "(running)"; then
  ok "12 评论前仍在跑首轮"
else
  bad "12 评论前首轮已提前结束，无法验证运行中纠偏"
fi
YOMI_SESSION_ID="$S1" "$YOMI" task comment "$T12" "停止循环，直接运行 yomi task status review --note \"已纠偏\"" >/dev/null \
  && ok "发送 creator 评论" || bad "发送 creator 评论"
wait_for "纠偏后不等 20 次循环即交 review" 90 "[ \"\$(status_of $T12)\" = review ]"
log_has "$T12" "status → review  已纠偏" && ok "纠偏指令进入当前轮并生效" || bad "纠偏 note 落账"
approve_by "$S1" "$T12" && ok "creator 验收 12" || bad "creator 验收 12"
wait_for "12 转 done" 60 "[ \"\$(status_of $T12)\" = done ]"
wait_for "12 唯一一轮按 completed 收口" 60 "log_has $T12 'turn ended (completed)' && ! show_has $T12 '(running)'"
[ "$(turns_of "$T12")" = 1 ] && ok "纠偏并入当前轮，未另起第二轮" || bad "纠偏另起了轮次 ($(turns_of "$T12"))"

echo "== 场景 13：执行方在跑甲时收到乙的评论，乙不被吞进甲当前轮、随后独立起轮"
T13B=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-13b 待办乙" --assignee "$S2" --body "只回一句话，然后用 CLI 声明 review（--note 写「乙独立跑完」）。" | awk '{print $1}' | tr -d '#')
T13A=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-13a 在跑甲" --assignee "$S2" --body "用 shell 运行 sleep 3，跑完一次再单独发起下一次 sleep 3，连续跑满 5 次后用一句话回答「甲收到」。不要调用任何 yomi task 命令。" --start | awk '{print $1}' | tr -d '#')
wait_for "13a 进入运行中" 90 "log_has $T13A 'turn started' && show_has $T13A '(running)'"
YOMI_SESSION_ID="$S1" "$YOMI" task comment "$T13B" "现在轮到乙了。" >/dev/null \
  && ok "13a 运行中评论 13b" || bad "13a 运行中评论 13b"
wait_for "13b 在 13a 收口后独立跑完并交 review" 180 "[ \"\$(status_of $T13B)\" = review ]"
wait_for "13b 唯一一轮按 completed 收口" 60 "log_has $T13B 'turn ended (completed)' && ! show_has $T13B '(running)'"
[ "$(turns_of "$T13B")" = 1 ] && ok "13b 拿到自己的一轮（未被吞进 13a）" || bad "13b 轮次数异常 ($(turns_of "$T13B"))"
approve_by "$S1" "$T13B" && ok "creator 验收 13b" || bad "creator 验收 13b"
wait_for "13b 转 done" 60 "[ \"\$(status_of $T13B)\" = done ]"
[ "$(turns_of "$T13A")" = 1 ] && ok "13a 也恰好一轮" || bad "13a 轮次数异常 ($(turns_of "$T13A"))"

echo "== 场景 14：blocked 无备注重开带回阻塞原因 + creator 回报带操作者"
T14=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-14 无备注重开" --assignee "$S2" --body "第一步：运行 yomi task status blocked --on environment --reason \"缺网关凭证X\"，然后结束本轮。之后若收到复工信封，按信封「这一轮的输入」处理，直接用 CLI 声明 review（--note 写「已继续」），不要做别的。" --start | awk '{print $1}' | tr -d '#')
wait_for "14 报阻塞且 creator 收到带操作者与解封指引的回报" 150 "[ \"\$(status_of $T14)\" = blocked:environment ] && session_has $S1 '执行方报阻塞（状态 → blocked:environment）'"
wait_for "14 首轮收口" 60 "log_has $T14 'turn ended (completed)' && ! show_has $T14 '(running)'"
if session_has "$S2" '继续处理。上次阻塞原因：缺网关凭证X'; then
  bad "14 前置：首轮不应出现重开触发语"
else
  ok "14 首轮不含重开触发语"
fi
"$YOMI" task status open "$T14" >/dev/null && ok "14 无备注 status open" || bad "14 status open"
wait_for "复工信封带回上次阻塞原因" 60 "session_has $S2 '继续处理。上次阻塞原因：缺网关凭证X'"
wait_for "14 据阻塞上下文继续并交 review（第二轮）" 150 "[ \"\$(status_of $T14)\" = review ] && [ \"\$(turns_of $T14)\" = 2 ]"
wait_for "creator 收到执行方 review 回报" 60 "session_has $S1 '执行方提交待验收（状态 → review）'"
approve_by "$S1" "$T14" && ok "creator 验收 14" || bad "creator 验收 14"
wait_for "14 转 done" 60 "[ \"\$(status_of $T14)\" = done ]"

echo "== 场景 15：执行方不能直接 done + set-owner / assign / 评论通知路由（CLI 与账本断言）"
T15=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-15 owner 改派" --assignee "$S2" | awk '{print $1}' | tr -d '#')
ERR15=$(YOMI_SESSION_ID="$S2" "$YOMI" task status done "$T15" --note "自作主张" 2>&1)
RC15=$?
[ "$RC15" -ne 0 ] && [[ $ERR15 == *"status review"* ]] && ok "15 执行方直接 done 被拒并提示 review" || bad "15 执行方 done（rc=$RC15: $ERR15）"
[ "$(status_of "$T15")" = open ] && ok "15 被拒的 done 没改状态" || bad "15 被拒的 done 改了状态（$(status_of "$T15")）"
ERR15B=$(YOMI_SESSION_ID="$S1" "$YOMI" task set-owner "$T15" --session sess_doesnotexist 2>&1)
[ $? -ne 0 ] && [[ $ERR15B == *"does not exist"* ]] && ok "15 转让给不存在的会话报错" || bad "15 转让给不存在会话（$ERR15B）"
[ "$(owner_of "$T15")" = "$S1" ] && ok "15 失败的改派没改 owner（仍跟随 creator）" || bad "15 失败改派改了 owner（$(field_of "$T15" owner)）"
OUT15=$(YOMI_SESSION_ID="$S1" "$YOMI" task set-owner "$T15" --session "$S2")
[[ $OUT15 == *"(owner: $S2)"* ]] && ok "15 set-owner --session 输出新 owner" || bad "15 set-owner 输出（$OUT15）"
[ "$(owner_of "$T15")" = "$S2" ] && ok "15 owner 落库为执行会话" || bad "15 owner 落库（$(field_of "$T15" owner)）"
[ "$(log_of "$T15" | grep -c "edited owner → $S2")" = 1 ] && ok "15 改派记一条 edited 日志" || bad "15 改派日志（$(log_of "$T15" | grep -c 'edited owner')）"
YOMI_SESSION_ID="$S1" "$YOMI" task set-owner "$T15" --session "$S2" >/dev/null
[ "$(log_of "$T15" | grep -c 'edited owner')" = 1 ] && ok "15 重复改派同值不追加日志" || bad "15 幂等转让追加了日志"
YOMI_SESSION_ID="$S2" "$YOMI" task status done "$T15" --note "owner 就是执行方，直接结案" >/dev/null \
  && ok "15 owner == 执行方时执行方能 done" || bad "15 owner == 执行方 done"
[ "$(status_of "$T15")" = done ] && ok "15 结案" || bad "15 状态（$(status_of "$T15")）"
ERR15C=$(YOMI_SESSION_ID="$S1" "$YOMI" task set-owner "$T15" --clear 2>&1)
[ $? -ne 0 ] && [[ $ERR15C == *"already done"* ]] && ok "15 终态任务不可改 owner" || bad "15 终态改 owner（$ERR15C）"

T15B=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-15b assign 不动 owner" --assignee "$S2" | awk '{print $1}' | tr -d '#')
YOMI_SESSION_ID="$S1" "$YOMI" task set-owner "$T15B" --session "$S2" >/dev/null
OUT15B=$(YOMI_SESSION_ID="$S1" "$YOMI" task assign "$T15B" --session "$S1")
[[ $OUT15B == *"bound to your current session"* ]] && ok "15b 指派给自己当前会话不重复投递" || bad "15b 自指派输出（$OUT15B）"
[ "$(field_of "$T15B" session)" = "$S1" ] && [ "$(owner_of "$T15B")" = "$S2" ] \
  && ok "15b assign 只换执行方、不动 owner" || bad "15b assign 串列（session=$(field_of "$T15B" session) owner=$(field_of "$T15B" owner)）"
YOMI_SESSION_ID="$S1" "$YOMI" task set-owner "$T15B" --clear >/dev/null
[ "$(owner_of "$T15B")" = "$S1" ] && log_has "$T15B" "edited owner → creator (default)" \
  && ok "15b --clear 恢复跟随 creator" || bad "15b --clear 后 owner（$(field_of "$T15B" owner)）"
ERR15D=$(YOMI_SESSION_ID="$S2" "$YOMI" task status review "$T15B" --note "非执行方交件" 2>&1)
[ $? -ne 0 ] && [[ $ERR15D == *"assignee"* ]] && ok "15b 非执行方不能交 review" || bad "15b 非执行方 review（$ERR15D）"

# 15c 普通评论不唤醒 owner（唯一 token 确定性验证；T15C 的 owner==建卡会话 S1，建卡接手通知自跳过，零初始输入）。
T15C=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-15c 评论不唤醒" --assignee "$S2" --owner "$S1" --body "纯 CLI 路由验证任务。" | awk '{print $1}' | tr -d '#')
"$YOMI" session wait --session "$S1" --timeout 60 --interval 2 >/dev/null 2>&1 || true
"$YOMI" session wait --session "$S2" --timeout 60 --interval 2 >/dev/null 2>&1 || true
YOMI_SESSION_ID="$S2" "$YOMI" task comment "$T15C" "COMMENT_NOWAKE_15C_TOKEN" >/dev/null
sleep 4
log_has "$T15C" "COMMENT_NOWAKE_15C_TOKEN" && ok "15c 执行方普通评论落账" || bad "15c 评论落账"
session_lacks "$S1" "COMMENT_NOWAKE_15C_TOKEN" && ok "15c 普通评论未推送 owner 会话" || bad "15c 普通评论不应推送给 owner S1"
YOMI_SESSION_ID="$S2" "$YOMI" task status review "$T15C" --note "REVIEW_WAKE_15C_TOKEN" >/dev/null \
  && ok "15c 随后交 review 成功" || bad "15c 交 review"
wait_for "15c review 通知送达 owner S1" 90 "session_has '$S1' 'REVIEW_WAKE_15C_TOKEN'"
env -u YOMI_SESSION_ID "$YOMI" task status done "$T15C" --note "15c 验证完验收" >/dev/null \
  && [ "$(status_of "$T15C")" = done ] && ok "15c 人验收结案" || bad "15c 结案"

echo "== 场景 16：create 真传 --owner 路由验收通知 + creator 双 done + review 收尾轮不被 done 打断"
# 用 T3 自己的顶层会话（非 S1/S2）作显式 owner；先等它静止。
S3=$(field_of "$T3" session)
if [ -z "$S3" ] || [ "$S3" = "$S1" ] || [ "$S3" = "$S2" ]; then
  bad "16 前置：找不到独立的 S3 会话（S3=$S3）"
  S3=""
else
  "$YOMI" session wait --session "$S3" --timeout 60 --interval 2 >/dev/null 2>&1 || true
  wait_for "16 前置：S2 空闲" 60 "! show_has $T13B '(running)' && ! show_has $T14 '(running)'"
fi
J16=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-16 指定owner" --assignee "$S2" --owner "$S3" --body "用 CLI 声明 review：--note 写「OWNER_ROUTE_16_TOKEN 已完成」。不要做别的，交完结束本轮。" --start --json)
T16=$(echo "$J16" | sed -n 's/.*"id": \([0-9][0-9]*\).*/\1/p' | head -1)
if [ -n "$T16" ] && [ -n "$S3" ] && echo "$J16" | grep -q "\"owner_session_id\": \"$S3\""; then
  ok "16 create --owner 写入 owner_session_id 且 --json 返回"
else
  bad "16 create --owner JSON（$J16）"
fi
[ -n "$T16" ] && [ "$(owner_of "$T16")" = "$S3" ] && ok "16 show 的 owner 是显式 owner S3" || bad "16 show owner"
if [ -n "$S3" ]; then
  wait_for "16 create 显式 --owner 即给 S3 发接手通知" 90 "session_has '$S3' '你已被设为 owner' && session_has '$S3' 'E2E-16 指定owner'"
  # S3 收到通知后会自己起模型轮（甚至可能自行 done），这里只断言「通知到 S3 且没到 S1」。
  wait_for "16 交件进 review 且通知送达显式 owner S3" 180 "log_has $T16 'status → review' && session_has '$S3' 'OWNER_ROUTE_16_TOKEN'"
  sleep 3
  session_lacks "$S1" "OWNER_ROUTE_16_TOKEN" && ok "16 creator S1 未收到日常 review 通知" || bad "16 creator S1 不应收到日常 review 通知"
  env -u YOMI_SESSION_ID "$YOMI" task status done "$T16" --note "E2E 人收尾" >/dev/null 2>&1 || true
  wait_for "16 进入终态" 30 "[ \"\$(status_of $T16)\" = done ] || [ \"\$(status_of $T16)\" = cancelled ]"
fi

# creator 双 done（显式 owner 是 S3、creator 是 S1）：不 --start 不起执行轮；owner 接手与结案知会不影响 S1 的 creator done 权。
T16C=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-16c 双done" --assignee "$S2" --owner "$S3" | awk '{print $1}' | tr -d '#')
YOMI_SESSION_ID="$S1" "$YOMI" task status done "$T16C" --note "creator 双 done 权" >/dev/null 2>&1   && [ "$(status_of "$T16C")" = done ] && ok "16 creator 在显式 owner≠creator 时仍能 done（D3）" || bad "16 creator 双 done（$(status_of "$T16C")）"

# 等 S2 把 16 的收尾轮收干净，再开 16b，避免跨任务排队干扰「恰好一轮」断言。
"$YOMI" session wait --session "$S2" --timeout 60 --interval 2 >/dev/null 2>&1 || true
T16B=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-16b 收尾不被打断" --assignee "$S2" --body "严格按顺序执行三步，不许合并跳过：1) 用 shell 运行 yomi task status review --note \"A4_16B 已交件\"；2) 再用 shell 运行 sleep 6；3) sleep 结束后用一句话回复「收尾完成」。三步都要做。" --start | awk '{print $1}' | tr -d '#')
wait_for "16b 状态落 review 且执行轮仍在收尾运行" 150 "[ \"\$(status_of $T16B)\" = review ] && show_has $T16B '(running)'"
env -u YOMI_SESSION_ID "$YOMI" task status done "$T16B" --note "趁收尾即验收" >/dev/null && ok "16b review 期间立即验收 done" || bad "16b 立即 done"
wait_for "16b 执行轮不被掐断，按 completed 收口" 90 "log_has $T16B 'turn ended (completed)'"
log_has "$T16B" "turn ended (cancelled)" && bad "16b 出现了 turn ended (cancelled)（收尾轮被停）" || ok "16b 无 cancelled 轮次"
[ "$(turns_of "$T16B")" = 1 ] && ok "16b 恰好一轮" || bad "16b 轮次数 ($(turns_of "$T16B"))"

echo "== 场景 17：CLI 权限护栏、D2/D4/B7（owner==执行方自跳过，不起模型轮）"
T17=$("$YOMI" task create "E2E-17 CLI护栏" --assignee "$S2" --owner "$S2" 2>"$E2E/create17.err")
T17=$(echo "$T17" | awk '{print $1}' | tr -d '#')
OUT17B=$(env -u YOMI_SESSION_ID "$YOMI" task create "E2E-17b 未start提示2" --assignee "$S2")
[[ $OUT17B == *"not delivered"* ]] && ok "17 非 --start create 输出说明未投递" || bad "17 非 --start 输出（$OUT17B）"

# 第三方（S3，非 creator/owner/assignee）不能做各种角色动作
ERR=$(YOMI_SESSION_ID="$S3" "$YOMI" task status review "$T17" --note "第三方交件" 2>&1)
[ $? -ne 0 ] && [[ $ERR == *"assignee"* ]] && ok "17 纯第三方交 review 被拒" || bad "17 第三方 review（$ERR）"
ERR=$(YOMI_SESSION_ID="$S3" "$YOMI" task status cancelled "$T17" --note "第三方取消" 2>&1)
[ $? -ne 0 ] && ok "17 纯第三方取消被拒（D5）" || bad "17 第三方取消未被拒"
ERR=$(YOMI_SESSION_ID="$S3" "$YOMI" task set-owner "$T17" --session "$S3" 2>&1)
[ $? -ne 0 ] && ok "17 纯第三方改 owner 被拒（A1）" || bad "17 第三方 set-owner 未被拒"
# 执行方自封 owner 绕过 done：被拒（T17C 的 owner 为空，S2 只是执行方）
T17C=$(env -u YOMI_SESSION_ID "$YOMI" task create "E2E-17c 自封测试" --assignee "$S2" | awk '{print $1}' | tr -d '#')
ERR=$(YOMI_SESSION_ID="$S2" "$YOMI" task set-owner "$T17C" --session "$S2" 2>&1)
[ $? -ne 0 ] && [[ $ERR == *"owner or creator"* ]] && ok "17 执行方自封 owner 被拒（A1）" || bad "17 执行方自封 owner（$ERR）"

# 执行方交 review（owner==S2==执行方 → 不发任何通知，纯账本操作）
YOMI_SESSION_ID="$S2" "$YOMI" task status review "$T17" --note "CLI护栏交件" >"$E2E/st17.out" 2>"$E2E/st17.err" \
  && ok "17 执行方交 review" || bad "17 执行方交 review"
[ "$(status_of "$T17")" = review ] && ok "17 状态为 review" || bad "17 状态（$(status_of "$T17")）"
grep -q "end this turn now" "$E2E/st17.out" && ok "17 agent shell status review 输出停轮提示（A12）" || bad "17 stdout 第二行（$(cat "$E2E/st17.out")）"

# 第三方 status open 不能解封也不能投指令（A2）
ERR=$(YOMI_SESSION_ID="$S3" "$YOMI" task status open "$T17" --note "第三方注入指令" 2>&1)
[ $? -ne 0 ] && [ "$(status_of "$T17")" = review ] && ok "17 第三方 status open 被拒且状态未变（A2）" || bad "17 第三方 status open（$ERR）"

# 重复 review 同 note 幂等：日志里 review 状态只有 1 条（B1）
YOMI_SESSION_ID="$S2" "$YOMI" task status review "$T17" --note "CLI护栏交件" >/dev/null 2>&1
[ "$(log_of "$T17" | grep -c 'status → review')" = 1 ] && ok "17 重复同 note review 幂等（B1）" || bad "17 幂等 review（$(log_of "$T17")）"

# 人验收 done → agent（带 YOMI_SESSION_ID）status open 被拒 → 人无 note 重开被拒 → 人带 note 重开成功
env -u YOMI_SESSION_ID "$YOMI" task status done "$T17" --note "验收通过" >/dev/null && ok "17 人验收 done" || bad "17 人 done"
ERR=$(env -u YOMI_SESSION_ID YOMI_SESSION_ID="$S1" "$YOMI" task status open "$T17" --note "agent 重开" 2>&1)
[ $? -ne 0 ] && [[ $ERR == *"only a human"* ]] && [ "$(status_of "$T17")" = done ] && ok "17 agent 不能重开 done（D2）" || bad "17 agent 重开 done（$ERR）"
ERR=$(env -u YOMI_SESSION_ID "$YOMI" task status open "$T17" 2>&1)
[ $? -ne 0 ] && [ "$(status_of "$T17")" = done ] && ok "17 人无原因重开 done 被拒（D2）" || bad "17 无原因重开（$ERR）"

# 失效 YOMI_SESSION_ID 报错而非按人放行（D4）
ERR=$(YOMI_SESSION_ID="sess_stale_dead_000" "$YOMI" task comment "$T17" "失效会话留言" 2>&1)
[ $? -ne 0 ] && [[ $ERR == *"does not exist"* ]] && ok "17 失效 YOMI_SESSION_ID 报错（D4）" || bad "17 失效会话（$ERR）"

# 写操作裸 --session 在无 YOMI_SESSION_ID 时不猜目录最近会话（B7）
ERR=$(env -u YOMI_SESSION_ID "$YOMI" task set-owner "$T17C" --session 2>&1)
[ $? -ne 0 ] && [[ $ERR == *"no \$YOMI_SESSION_ID for bare --session"* ]] && ok "17 写操作裸 --session 拒绝目录回退（B7）" || bad "17 裸 --session（$ERR）"

# 人带原因重开 done 成功，随后取消清理（停掉可能刚起的执行轮，不留后台模型轮）
env -u YOMI_SESSION_ID "$YOMI" task status open "$T17" --note "重开补一个边界用例" >/dev/null \
  && [ "$(status_of "$T17")" = open ] && ok "17 人带原因重开 done 回 open（D2）" || bad "17 人重开 done"

# M1 复审回归：连跑「done → 立即带 note 重开」多轮，迟到的旧 CancelTask 不能撤掉或停掉新复工信封。
M1_OK=1
for i in 1 2 3 4; do
  env -u YOMI_SESSION_ID "$YOMI" task status done "$T17" --note "循环结案$i" >/dev/null 2>&1 || M1_OK=0
  env -u YOMI_SESSION_ID "$YOMI" task status open "$T17" --note "循环重开指令M1R${i}" >/dev/null 2>&1 || M1_OK=0
done
[ "$M1_OK" = 1 ] && [ "$(status_of "$T17")" = open ] && ok "17 done 后立即重开多轮状态保持 open" || bad "17 done 后立即重开循环状态异常"
for i in 1 2 3 4; do
  wait_for "17 第 $i 轮重开指令进入执行会话上下文（未被旧取消吞掉）" 60 "session_has '$S2' '循环重开指令M1R${i}'"
done

env -u YOMI_SESSION_ID "$YOMI" task status cancelled "$T17" --note "测试收尾清理" >/dev/null \
  && [ "$(status_of "$T17")" = cancelled ] && ok "17 清理取消测试任务" || bad "17 清理取消"
env -u YOMI_SESSION_ID "$YOMI" task status open "$T17" --note "想重开 cancelled" >/dev/null 2>&1 \
  && bad "17 cancelled 不应可重开" || ok "17 cancelled 不可逆"
for tid in "$T17C" $(echo "$OUT17B" | awk '{print $1}' | tr -d '#'); do
  [ -n "$tid" ] && env -u YOMI_SESSION_ID "$YOMI" task status cancelled "$tid" --note "清理" >/dev/null 2>&1 || true
done

echo "== 场景 18：C2 mailbox DuringTurn 队头阻塞修复（异任务 steer 排头不堵同任务纠偏）"
"$YOMI" session wait --session "$S2" --timeout 60 --interval 2 >/dev/null 2>&1 || true
T18B=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-18b 队头异任务" --assignee "$S2" --body "收到本任务执行信封后，直接用一句话回复「乙已处理」并结束本轮，不要调用任何 yomi task 命令。" | awk '{print $1}' | tr -d '#')
T18A=$(YOMI_SESSION_ID="$S1" "$YOMI" task create "E2E-18a 在跑被纠偏" --assignee "$S2" --body "用 shell 连续执行 15 次 sleep 3（每次一条独立命令，不要合并成一条），全部跑完才允许调用 yomi task status review。中途不要提前交 review。" --start | awk '{print $1}' | tr -d '#')
wait_for "18a 开跑在跑" 90 "log_has $T18A 'turn started' && show_has $T18A '(running)'"
# 先塞乙的 steer（成为队头），紧接着塞甲的同任务纠偏 steer（排第二）。
YOMI_SESSION_ID="$S1" "$YOMI" task comment "$T18B" "乙的独立意见HEAD18" >/dev/null
YOMI_SESSION_ID="$S1" "$YOMI" task comment "$T18A" "停止sleep循环，现在直接运行 yomi task status review --note \"跨头纠偏成功\"" >/dev/null
wait_for "18a 当前轮跨过队头乙吃到纠偏并交 review" 120 "[ \"\$(status_of $T18A)\" = review ] && log_has $T18A '跨头纠偏成功'"
log_has "$T18A" "status → review  跨头纠偏成功" && ok "18a 纠偏说明落账" || bad "18a 纠偏 note（$(log_of "$T18A")）"
wait_for "18b 留队 steer 随后独立起轮跑完" 120 "[ \"\$(turns_of $T18B)\" = 1 ] && log_has $T18B 'turn ended (completed)'"
S2_TXT=$("$YOMI" session cat "$S2" --from 1 --max-bytes 0 --item-bytes 0)
L_A=$(printf '%s\n' "$S2_TXT" | grep -n "跨头纠偏成功" | head -1 | cut -d: -f1)
L_B=$(printf '%s\n' "$S2_TXT" | grep -n "乙的独立意见HEAD18" | head -1 | cut -d: -f1)
if [ -n "$L_A" ] && [ -n "$L_B" ] && [ "$L_A" -lt "$L_B" ]; then
  ok "18 乙虽先入队（队头）却在甲纠偏之后才独立起轮，未串轮未丢件"
else
  bad "18 会话内输入顺序异常（L_A=$L_A L_B=$L_B）"
fi
[ "$(status_of "$T18B")" = open ] && ok "18b 乙的评论未被吞进甲轮触发额外状态变化" || bad "18b 状态异常（$(status_of "$T18B")）"

echo
echo "结果：PASS=${PASS} FAIL=${FAIL}"
[ "${FAIL}" = 0 ]
