# hook 契约

相关：`yomi doc extensions`（总览）、`yomi doc tools`（外挂 tool 契约；stdin 键与退出码不同）。

## 目录与执行顺序

事件点：`pre_tool_use`（唯一可否决点）、会话通知 `turn_start/turn_end/post_tool_use/pre_compact`、daemon 通知 `daemon_up/daemon_down`。目录即注册表，执行位即开关，无 reload（每次触发链重扫，`pre_tool_use` 按批扫一次）。

```text
$YOMI_DATA_DIR/hooks/<事件点>/
├── 10-guard  # 带执行位裸文件
├── 15-pkg/   # 目录形态：内含可执行 run，伴生文件同目录（dirname "$0" 即包目录）
└── 20-audit -> /opt/hooks/audit  # 跟随符号链接；.draft 等 . 开头项跳过
```

- 按条目名（目录形态为目录名）字典序串行；`pre_tool_use` 单 call 首个否决短路，多 call 间也串行。跳过 `.` 开头隐藏项、无执行位文件、缺可执行 `run` 的目录与破损链接。
- 均无持久重投，副作用须幂等：通知点 SIGKILL/崩溃可一次不跑；`pre_tool_use` 跑完后工具仍可能被后续 hook、权限、取消或崩溃拦下未执行，模型重发同操作又会再过闸。
- 进程 cwd = 会话工作目录（daemon 为数据目录）。超时均 30s（非到点即死）：unix setsid 进程组 SIGTERM（3s 宽限）后 SIGKILL（Windows Job 强杀），另有 ≤1s 收割与共享 ≤2s 排空宽限。

## stdin schema

仅 `pre_tool_use`：单行 compact JSON（`snake_case`，契约只增不改）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `v` | number | spawn 契约版本（当前 1） |
| `session_id` | string | 会话 id（查历史用 `yomi session cat -s "$YOMI_SESSION_ID"`） |
| `cwd` | string | 会话 working_dir（同进程 cwd） |
| `hook_event_name` | string | 恒 `"pre_tool_use"` |
| `tool_name` | string | 工具名（`shell`/`read`/`write`/`grep` 等） |
| `tool_input` | object | 模型工具参数原始 JSON，不校验不裁剪 |

## 环境变量

| env | 值 | 说明 |
|---|---|---|
| `YOMI_HOOK_EVENT` | `pre_tool_use` | 仅 `pre_tool_use` 注入，其余点显式移除防残留 |
| `YOMI_EVENT` | 事件点名 | 各点均注入 |
| `YOMI_SESSION_ID` | 会话 id | `pre_tool_use` 与 4 个会话通知点注入（同 stdin `session_id`）；daemon 两点显式移除 |
| `YOMI_DATA_DIR` | 数据目录 | 定位资产（`<data_dir>/bin` 前置进 PATH） |
| `YOMI_STATE_DIR` | `<data_dir>/state/hooks/<事件点>/<条目名>` | 持久状态目录（运行前创建，失败不致命），按点隔离、同名跨点不共享 |

## 退出码

仅 `pre_tool_use` 有否决，唯一方式 `exit 2` + stderr（stdout 丢弃不解析 JSON）：

| 码 | 语义 |
|---|---|
| `0` | 放行（stdout/stderr 均丢弃） |
| `2` | 否决（权限审批前拦截，不弹审批卡）：`[hook:<条目名>] <原因>` 作 tool error 喂回 agent |
| 其他非零 / 超时 30s / spawn 失败 / 列目录失败 | fail-open 放行 + warn 日志（否决须显式；仅日志可见，不进事件流） |

`2` 的原因取 stderr trim（截 2000 字符补 `…`，空则 `denied without reason`）。超时 unix 进程组 SIGTERM 3s 宽限后 SIGKILL（Windows Job 强杀，收割/排空宽限 ≤1s/≤2s）；非 0/2 的 warn 含 stderr，超时/spawn 失败不含（捕获 ≤64KB，头尾各 32KB，超出丢中间）。

## 工具过滤

无 matcher，脚本自判 `tool_name`，无关的 `exit 0`：

```sh
#!/bin/sh
# 只拦 shell 里的 rm -rf
jq -e '.tool_name == "shell" and (.tool_input.command | type == "string" and contains("rm -rf"))' >/dev/null || exit 0
echo 'refused: rm -rf' >&2
exit 2
```

stdin 只读一次：需复用先 `cat > 文件` 存盘再读。`jq` 报错或未安装也会被 `|| exit 0` 放行（fail-open），guard 部署后须实测。

## 与 Claude Code 的差异

无 `transcript_path`；超时固定 30s（CC 默认 60s：30–60s 慢 guard 在 CC 超时否决、此处超时 fail-open）；不支持 CC stdout JSON 协议（`permissionDecision`/`hookSpecificOutput` 等，stdout 丢弃），否决只能 `exit 2`；非 0/2 stderr 只进 warn 日志不进用户界面（CC 展示）。

## 通知型公共契约

适用 `turn_start/turn_end/post_tool_use/pre_compact`：

- 执行：每次重扫 `<data_dir>/hooks/<事件点>/`，按条目名字典序串行跑可执行裸文件或含可执行 `run` 的目录（跟随符号链接；跳过 `.` 开头项、无执行位项、缺可执行 `run` 的目录与破损链接）；stdout 丢弃。
- 失败/超时：无否决（exit 2 不否决）；非零、超时 30s、spawn 失败仅 warn 不中断后续；超时按进程组 SIGTERM 3s 后 SIGKILL 并 fail-open 放行（另有收割与 ≤2s 排空宽限）。stderr 捕获 ≤64KB（头尾各 32KB），非零 warn 含 stderr，超时/spawn 失败不含。
- 锁与状态：同 session 各通知点共用一锁串行（跨 respawn 不并发、不保因果序），跨 session 并发；`YOMI_STATE_DIR`（`<data_dir>/state/hooks/<事件点>/<条目名>`，运行前创建）同点同名跨 session 共享，落盘按 `session_id` 分文件。
- stdin/env/cwd：进程 cwd = 会话工作目录；stdin 单行 compact JSON 含 `v:1/session_id/cwd/hook_event_name`（`hook_event_name` = 事件点名，只增不改）；env 注入 `YOMI_SESSION_ID`（= `session_id`）、`YOMI_EVENT`（= 事件点名）、`YOMI_DATA_DIR`（`<data_dir>/bin` 进 PATH）、`YOMI_STATE_DIR`，移除 `YOMI_HOOK_EVENT`。
- 回连：锁内同步跑，可用非阻塞 `yomi session cat -s <id>`、`session send -s <id> <文本>`；勿对本会话同步 `yomi session wait`（默认无限等）或 RPC `command` 的 `rewind`（等 agent 循环处理），否则卡到 hook 超时。

## turn 生命周期点（turn_start / turn_end）

公共见 `yomi doc hooks 公共`（无否决、同 session 串行锁、30s 超时 fail-open）。

turn = 锚定一条 user 消息到回到 Idle 的周期（checkpoint 粒度）。

| 点 | 触发 |
|---|---|
| `turn_start` | 锚定 user 消息开工（Idle→Streaming，`Turn` 创建成功） |
| `turn_end` | turn 关闭（非 Idle→Idle、rewind 取消、loop 退出防御） |

- 每次 `turn_start` 恰配一次 `turn_end`（SIGKILL/崩溃除外，以 `turn_start` 为持久标记）。subagent 也触发（`session_id` 区分）；`/stop` 与 daemon 关停不取消这两点。
- 收尾状态 `winding_down`（算 running）：daemon 关停并行等最多 35s（超时继续拆除可截断超长链）；渠道回复、subagent 转运、`Stopped` 均在链后发（headless `yomi run` 见 `Stopped` 退出不截断正常链）。
- `/stop` 后 conductor 等退出 5s（已处 `winding_down` 时再等至多 30s）才 detach；有排队输入即 respawn，旧 `Stopped` 可能落进新 turn（脚本宜短小）。

```json
{"v":1,"session_id":"sess_…","cwd":"/work/dir","hook_event_name":"turn_start","user_msg_id":"msg_…","is_steer":false,"input_preview":"前 200 字符…"}
{"v":1,"session_id":"sess_…","cwd":"/work/dir","hook_event_name":"turn_end","user_msg_id":"msg_…","stop_reason":"completed","duration_ms":12345,"iterations":7}
```

- `is_steer`：锚定消息是否 steer——mid-turn steer 不新开 turn（无 `turn_start`）；idle steer 新开且 `is_steer:true`；普通消息锚定为 `is_steer:false`。
- `user_msg_id` 可重复（`/continue`、rewind 重做同锚消息，去重勿只看 msg id）；`input_preview` 为首文本块前 200 字符（超长补 `...`、压平换行，无文本为 `(no text)`，取自内存 payload，`session cat` 此刻可能读不到）。
- `turn_end` 另有 `duration_ms`/`iterations`（`error` 仅 `failed` 时出现）；`stop_reason`：`completed/failed/cancelled/shutdown/max_iterations/tool_loop/rewound`（`unknown` 兜底，正常不出现）。

## 工具与压缩通知点（post_tool_use / pre_compact）

公共见 `yomi doc hooks 公共`（与 turn 点同锁；无否决、30s 超时 fail-open）。

与 turn 点不同：这两点响应取消（`/stop` 或 daemon 关停终止在跑脚本进程组并跳过后续脚本，取消宽限 1s、记 debug 日志）。

| 点 | 触发 | 说明 |
|---|---|---|
| `post_tool_use` | 一批工具结果写入内存缓冲后 | 按调用顺序逐个 await；否决/权限拒绝与取消批次不触发；不能改写输出 |
| `pre_compact` | 进 `Compacting` 后、改历史前 | 同步 await；空会话（仅 System/Internal）不触发 |

```json
{"v":1,"session_id":"sess_…","cwd":"/work/dir","hook_event_name":"post_tool_use","tool_call_id":"call_…","tool_name":"web_search","tool_input":{"query":"rust"},"tool_output_preview":"HEAD…","is_error":false,"duration_ms":123,"truncated":true,"full_output_path":"/data/run/tool_outputs/sess_…/call_…-msg_….txt"}
{"v":1,"session_id":"sess_…","cwd":"/work/dir","hook_event_name":"pre_compact","trigger":"auto","estimated_tokens":180000,"threshold":179200}
```

- `post_tool_use` 结果刚写内存、bus 异步落盘未完成，`session cat` 可能读不到（以 stdin 为准）；hook 中途取消时已写缓冲但未跑到的结果不补触发。
- `tool_output_preview`：首文本块前 2000 字符（超长补 `...`、压平换行，无文本为 `(no text)`，错误文本带 `Error: ` 前缀）；`duration_ms` 为工具耗时。
- `truncated`/`full_output_path`：超 `max_tool_output_length` 截断时 `truncated=true`，落盘成功附路径（`<call_id>-<message_id>.txt`，0600，上下文带 `Full output: <路径>`），落盘失败无此键；`read/shell` 自管分页不置位。
- `pre_compact`：`trigger` 为 `auto`（阈值/溢出恢复）/`manual`（`/compact`）；`estimated_tokens/threshold` 同压缩口径（净化历史 + 工具定义估算、最早触发阈值）。

## daemon 生命周期点（daemon_up / daemon_down）

无否决 fail-open：非零、超时 30s 或 spawn 失败仅 warn 并继续后续，不影响 daemon（非零 warn 含 stderr，超时/spawn 不含；捕获 ≤64KB）；超时 unix 进程组 SIGTERM 3s 宽限后 SIGKILL（Windows Job 强杀，收割/排空宽限 ≤1s/≤2s）。不响应 `/stop` 取消，无会话上下文：

| 点 | 触发 | daemon 是否等待 |
|---|---|---|
| `daemon_up` | 服务就绪后（socket 在服务可回连） | 不等（后台跑，不挡开机） |
| `daemon_down` | 关停信号后、kernel 拆除前（socket 在服务可回连） | 等（先等可能在飞的 up 链跑完，up/down 不并发） |

stdin 为 `{"v":1,"event":"daemon_up","cwd":"<data_dir>"}`（`event` 键非 `hook_event_name`，无 `session_id`）；env 注入 `YOMI_EVENT/YOMI_DATA_DIR/YOMI_STATE_DIR`（`<data_dir>/bin` 进 PATH），移除 `YOMI_SESSION_ID/YOMI_HOOK_EVENT`；cwd = 数据目录。崩溃可未跑；启动窗口关停会跳过 up 直跑 down，须容忍对方未执行。

常驻脚本须立即返回，后台子进程重定向 stdout/stderr（与脚本同进程组，脚本超时组杀会连坐）；两点幂等且只停自己拉起的（正常重启先全跑 down 再全跑 up）：

```sh
# <data_dir>/hooks/daemon_up/10-ollama
if ! pgrep -x ollama >/dev/null 2>&1; then
    nohup ollama serve >/dev/null 2>&1 &
    touch "$YOMI_STATE_DIR/started-by-hook"
fi
exit 0
```

```sh
# <data_dir>/hooks/daemon_down/10-ollama（跨点读 up 的 state）
MARK="$YOMI_DATA_DIR/state/hooks/daemon_up/10-ollama/started-by-hook"
if [ -f "$MARK" ]; then pkill -x ollama 2>/dev/null; rm -f "$MARK"; fi
exit 0
```
