# 会话

相关：`yomi doc channels`（通道与群会话）、`yomi doc tasks`（任务投递到会话）。

`-s <id>` 指定会话：`cat`/`send`/`wait`/`ctx`/`mailbox*`/`cancel`/`btw` 省略 `-s` 时取当前目录最近会话；`search` 给 `-s` 只搜该会话，**省略 `-s` 搜全部工作目录的全部会话**。

- `yomi session list`：全部会话；`-d/--dir` 按工作目录过滤。
- `yomi session cat [-s <id>]`：读消息记录（直接读文件，daemon 不在也能用）。默认不含 thinking；`--tools` 加工具调用行、`--verbose` 加 thinking、`--raw` 出 JSONL；`--line <n> [--context <k>]` 取窗口（默认前后 2 行）。
- `yomi session search <词> [-s <id>]`：全文检索（含工具参数与结果），按 `sess_…` 分组输出，每行 `L<行号> [role] 片段`；行号是所属会话 JSONL 行号，回读须 `yomi session cat -s <session_id> --line <n>`（不带 `-s` 会套到当前目录最近会话上）。
- `yomi session send <消息> [-s <id>]`：默认排队成新消息（空闲立即起新轮，运行中排在当前轮后）；`--steer` 纠偏（运行中在下一步模型调用前注入当前轮、不打断执行中的工具，空闲同样起新轮）。
- `yomi session wait [-s <id>]`：轮询至静默（`phase=idle`、无 running 子 agent、无后台 shell）exit 0；`--interval <秒>`（默认 10），`--timeout <秒>`（默认不限时）超时 exit 3。未连通前失败（当前目录无会话记录、daemon 不在或首次查询失败）exit 2；连通后会话被删 exit 4，其余故障按忙继续等。静默判定不含 pending 邮箱（静默时可能仍有排队消息未消费）；配 `send` 驱动其他会话。
- `yomi session mailbox` 查看、`yomi session mailbox-remove <mbx_>` 撤回、`yomi session mailbox-clear [--steer|--queue]` 清空——只动 pending 邮箱，不杀 run。
- `yomi session cancel [-s <id>]`：停 agent loop，会话保留。
- `yomi session ctx [-s <id>] [值|reset]`：查/改上下文窗口覆盖（`512k`、`1m` 等，`reset` 恢复模型默认）。
- `yomi btw "<问题>" [-s <id>]`（顶层命令，省略问题从 stdin 读）：按当前历史快照无工具旁问，只输出到终端、不落会话记录，运行中可用。
- 新话题新会话：`yomi channel new-thread --chat <oc_> --text <任务>` 返回 `session_id`/`thread_url`，可接 `session send --steer`/`session wait`。
- 新建空会话：`yomi rpc create_session '{}'` 返回 session_id（可选 `working_dir`/`model_key`/`auto_approve_level`）。
- 群观察模式：`yomi rpc set_channel_watch '{"chat_id":"oc_…","on":true}'`（普通消息与表情镜像进观察者会话，返回 `{on, session_id}`；`on` 省略则查询）；`system_prompt` 可用 `{% if is_watch_mode %}` 分支，`yomi rpc preview_system_prompt '{"chat_id":"oc_…"}'` 预览（见 `yomi doc config`）。
- 运行态走 `yomi rpc`：`get_session '{"session_id":"sess_…"}'` 看 `phase`；`list_running_sessions` 看在跑会话（后台 shell 在 `background_shells` 字段）；`list_subagents '{"parent_session_id":"sess_…"}'` 看直接子 agent。
- checkpoint：`yomi rpc get_checkpoints '{"session_id":"sess_…"}'` 列该会话 checkpoint；回滚在 TUI `/rewind`。
- 规则文件两层（spawn 时原文注入 system prompt，只在用户要求时改；ID 用 `/info` 查）：`<data_dir>/channels/rules/<chat_id>.md`（全群）、`<data_dir>/sessions/rules/<session_id>.md`（单会话）；IM `/rules` 查看生效规则。
- `yomi rpc route_session '{"source":"<源>","key":"<键>"}'`：外部系统按 `(source, key)` get-or-create 会话，返回 `{"session_id":"sess_…","created":bool}`（`created:true` 仅本次新建，并发首调也只有一方为 `true`）。
  - 映射经 `get_or_create_session`：有渠道存储时持久化、重启不丢；指向会话被删（手动或 `gc`）时弃旧映射自动建新会话；无渠道存储时退化为内存表（重启即失）。
  - 经渠道存储新建的会话 `auto_approve_level` 为 `Dangerous`（内存回退为默认审批级），且无渠道绑定（headless）：`session send` 注入的内容会被无人值守执行，调用方须把关内容。
  - 驱动用 `yomi session send/wait/cat`；适合一实体一会话，由 cron/hook 轮询到新事件后按键注入。
