# 会话

相关：`yomi doc channels`（通道与群会话）、`yomi doc tasks`（任务投递到会话）。

## 读取选路

- 找关键词、报错或工具调用：先 `yomi session search "<词>"`，再整行复制输出最后一行命令回读。
- 看某会话最近进展或结论：`yomi session cat <id>`（默认末 30 条、总输出封顶 12,000 字节）。
- daemon 在线且只要结论不要原文：`yomi session btw "<问题>" -s <id>`。
- 跨多个长会话核对细节：交给 `agent` 子代理分批读并要求短汇报，别把全部原文塞进主会话。
- 脚本处理一律用 `--json`（或 `--format json`、`cat` 的 `--format jsonl`），不要正则切文本模式。
- 外层 shell 输出默认超 16,000 字节会被留头尾砍中间：`list`/`search` 已封顶 14,000 字节；`cat` 默认 12,000 字节，加大 `--max-bytes` 或用 `--max-bytes 0` 时必须重定向到文件再分段读。

## 通用规则

- `seq` 是逻辑消息序号，从 1 开始连续（`1..=total`）：去掉 system/internal 行、把工具元数据并入工具结果、丢弃无配对孤儿工具结果后的顺序。运行中追加消息不改已有 `seq`；全量压缩、`/clear`、rewind 重写历史后 `seq` 重算。不再使用物理 JSONL 行号（`--line`、`--raw`、`cat -s` 已删除）。
- 指定会话的位置：`cat` 用位置参数 `cat [SESSION_ID]`；`search`/`send`/`btw` 等首参数已是文本的命令用 `-s/--session <id>`。
- 省略 id 时取 `-d/--dir <目录>`（未给 `-d` 则进程 cwd）的目录最近会话指针（只读 `app_data` 指针文件，不建目录）；无指针时报错（`cat`/`send` 等 exit 1，`wait` exit 2）。`yomi run --ephemeral` 等不更新指针的会话先用 `list`/`search` 找 id。
- `-d/--dir` 是全局参数，放在 `session` 前后或子命令后均可；`list`/`search` 中 `-d` 精确匹配会话 `working_dir` 的等价形式（组件规范化后的原路径串与 canonicalize 后的路径串）；`-d` 目录已删除/不存在时不报错，按原路径串匹配。
- `list`/`cat`/`search` 纯本地只读：不需要 daemon、不发 RPC、不建目录、不跑迁移、不写 `yomi.db` 主文件（WAL 模式下 SQLite 只读连接可能创建/更新 `yomi.db-wal`/`yomi.db-shm` 伴生文件）。`cat` 与 `search -s` 的存在性规则：JSONL 在 → 按文件读（库打不开也能读）；JSONL 不在但只读 sqlite 有记录 → 按 0 条消息正常输出；库打不开（含文件损坏）且 JSONL 不在 → exit 1 报数据库错误；库文件不存在或查询为 `None` 且 JSONL 不在 → exit 1 报 `session not found`。
- 退出码：`0` 成功（含 `search` 0 命中、`cat` 窗口或过滤后 0 条，均有文字说明或 JSON 计数）；`1` 运行错误（会话不存在、IO 错、`list` 库打不开、`search` 给了 `-d`/`--origin`/`--parent` 但库不可读等）；`2` 参数错误（clap 互斥/`requires`/范围/枚举校验、`--from > --to`、`search` 的 `-s` 会话 `working_dir` 非空且与 `-d` 各匹配形式均不符）。
- `--json` 是 `--format json` 的快捷写法，与 `--format` 同传 exit 2。

## `session list`（本地只读，无 daemon）

`yomi session list [QUERY] [-d <DIR>] [--origin <O>]... [--parent <ID>] [--sort <active|created|updated>] [--limit <N>] [--offset <N>] [--format <text|json>|--json]`

- `QUERY`：可选位置参数，标题子串（ASCII 忽略大小写，`%`/`_` 按字面）；纯空白 exit 2。
- `--origin`：`user|channel|cron|ext|subagent`，可重复。默认排除子代理；传了 `--origin` 按给定值；只传 `--parent` 不传 `--origin` 时按 `parent_id` 过滤且不限来源。
- `--sort`：默认 `active`（JSONL mtime 降序，无文件回退 `updated_at` 且 JSON `active_source="updated_at"`，正常为 `"mtime"`）；`created`/`updated` 按 `created_at`/`updated_at` 降序。同分按 session id 降序。`--limit` 默认 30（1..=1000），`--offset` 默认 0。
- 文本为表格（列 `SESSION ID ACTIVE ORIGIN SIZE TITLE DIR`），末行 `summary showing=<a>..<b> total_matched=<N> returned=<k> sort=<sort> truncated_by_budget=<bool>`（`showing=0..0` 为本页 0 条；翻页 `--offset` 加 `returned`）。输出封顶 14,000 字节，超预算时少装尾部条目并标 `truncated_by_budget=true`。
- JSON 信封 `{"total_matched","offset","limit","returned","truncated_by_budget","sessions":[...]}`，元素含 `session_id,title,origin,parent_id,working_dir,model_key,created_at,updated_at,active_at,active_source,jsonl_bytes`（`title`/`working_dir` 超 2,000 字节截断；无 JSONL 文件时 `jsonl_bytes=null`）。

## `session search`（本地只读，无 daemon）

`yomi session search <QUERY> [-s <ID>] [-d <DIR>] [--origin <O>]... [--parent <ID>] [--limit <N>] [--snippets <K>] [--verbose] [--format <text|json>|--json]`

- `<QUERY>`：非空白子串（大小写不敏感）。`-s <ID>` 只可与 `-d` 组合，与 `--origin`/`--parent` 同传 exit 2。省略 `-s` 且无元数据过滤时搜 `sessions/` 下全部 `*.jsonl`（含子代理与未入库文件）；给了 `-d`/`--origin`/`--parent` 时搜满足条件的入库会话 JSONL。`--limit` 默认 10（1..=100）个会话，`--snippets` 默认每会话 3（1..=50）条片段。坏行（撕裂写/非法 UTF-8）跳过不使整个会话失败。
- 匹配字段与 `cat` 文本模式实际渲染的字段一致（与 `cat --grep` 共用同一匹配函数）：正文文本（含图片路径占位）、`thinking`（仅 `--verbose`）、工具消息的 `tool_name`/`args`/`result` 以及 assistant 未应答调用（`pending`）的 `name`/`args`/`subagent_session_id` 值（工具与 pending 字段需选中 `tool` 种类：`cat` 传 `--tools` 或 `--role tool`，`search` 恒纳入）。不搜 `call_id`、`parent_tool_id`、`subagent_description` 等其他元数据键（文本不显示）；单字段只查前 64 KiB；不含 base64 与 signature。匹配对 ASCII 大小写不敏感，非 ASCII 按逐字符小写折叠（如 `Äpfel` 匹配 `äpfel`）。
- 计数与片段：一条逻辑消息（一个 `seq`）任一字段命中计 1 次 `matches`；片段取第一个命中字段前后各约 60 字符（压平空白），按 `seq` 升序取前 K 条、不去重。命中会话按 `active_at`（mtime，回退 `updated_at`）降序、并列按 id 降序排。
- 元数据与降级：有 `-d`/`--origin`/`--parent` 时库不可读或查询失败 exit 1（不退化为假 0 命中）；无这些条件时库不可读降级纯文件模式（`title=null`、`origin="unknown"`）。`-s` 会话不存在 exit 1（不打印 `No matches`）。
- 文本：每会话标题行（id、`active <MM-DD HH:MM>`、`origin`、`matches=M (showing K)`、`title=...`）加片段行 `#<seq>  [<kind 或 tool 名>]  <片段>`，然后 `summary candidate_logs=<预筛前候选文件数> matched_sessions=<命中会话总数> returned_sessions=<返回会话数> truncated_by_budget=<bool>`，最后一行是纯命令 `yomi session cat <id> --around <seq> --context 3 --tools [--verbose] [--grep <查询词>]`（`--grep` 规则：查询 ≤200 字节且无控制字符时完整带上，用单引号 shell 安全转义，中文/空格/引号均保留；超长或含控制字符时改带首个控制字符前、≤80 字节的非空前缀；纯控制字符等极端情况才省略 `--grep`。0 命中时无命令行，只输出 `No matches for ... (candidate_logs=...).` 与 `summary ...`）。输出封顶 14,000 字节。
- 末行命令只回读**第一个**返回会话的**首个**片段附近（`--around <seq> --context 3`）；要看其他返回会话或同会话其他片段，按片段行的 `#<seq>` 自行执行 `yomi session cat <id> --around <seq> --context 3 --tools --grep '<词>'`。
- JSON：`{"query","candidate_logs","matched_sessions","returned_sessions","truncated_by_budget","sessions":[{"session_id","title","origin","active_at","matches","snippets":[{"seq","kind","tool_name","snippet"}]}]}`（非工具消息 `tool_name=null`）。

## `session cat`（本地只读，无 daemon）

`yomi session cat [SESSION_ID] [-d <DIR>] [--tools] [--verbose] [--tail <N> | --from <F> [--to <T>] | --around <S> [--context <K>]] [--role <KIND>]... [--grep <TEXT>] [--max-bytes <B>] [--item-bytes <I>] [--format <text|json|jsonl>|--json]`

- 窗口（`--tail`/`--from`/`--around` 互斥，默认 `--tail 30`）：`--tail N` 末 N 条（N≥1，从新到旧试装）；`--from F [--to T]` 从 F 到 T（`--to` 需配 `--from`，T 默认 `total`，F>T exit 2，从旧到新试装）；`--around S [--context K]` 中心 S 前后各 K 条（K 默认 3，取值 ≥0 整数，`--context` 需配 `--around`，先试装锚点再左右交替）。窗口超出 `1..=total` 时 0 条、exit 0。
- 种类：未传 `--role` 默认 `{user,steer,interrupted,assistant}`，`--tools` 加入 `tool`；传了 `--role`（`user|steer|interrupted|assistant|tool`，可重复）严格按集合（`--role tool` 不必加 `--tools`）。assistant 未拿到 `Tool` 结果的调用以 `pending` 挂在所属 assistant 段（选中集合含 `tool` 时渲染与匹配，不占 `seq`；只把 `Role::Tool` 结果算作已应答）。`--verbose` 纳入 `thinking` 匹配与渲染。`--role` 重复传同一值自动去重。
- `--grep <TEXT>`：非空白子串，只保留命中消息（匹配字段与大小写折叠规则同 `search`，见上节）。超上限字段在命中 `--grep` 且上限 ≥ 命中词字节数时围绕首次命中截取并完整保留命中词（前后有余量时加 `...[+NB]...` 标记）；超上限但未命中 `--grep` 时头 60% 尾 40% 截断（`cap` 放不下标记时纯取头部）；上限放不下命中词时从命中起点截取 `cap` 字节；未超上限原样输出。
- 预算：`--max-bytes` 默认 12,000（0 不限，其余须 ≥2000），严格保证完整输出 ≤ B（JSON 永远闭合；若 `session_id`/`title` 异常长导致常规信封放不下，回退精简信封：缩短 `session_id`、省略 `title` 与补读命令行）；`--item-bytes` 默认 2,000（`text`/`result` 上限，0 不限，其余须 ≥100），`args` 上限 `min(I,500)`，`thinking` 上限 `min(I/2,800)`，`tool_name`/`call_id` 上限 `min(I,200)`，`pending` 每项 `meta` 最多 8 键（优先保留 `subagent_session_id`）、单值限 200B，被截断字段名记入 JSON `truncated`（`text`/`thinking`/`tool_name`/`args`/`result`/`call_id`/`pending_calls`）。超预算未装入的候选在文本里标 `[omitted seq a..b by max-bytes]`，尾行先写 `end shown=<k> matched=<m>`（有省略时附 ` omitted=<a>..<b>[, ...]`），随后 1～2 行纯 `yomi session cat ... --from <lo> --to <hi> ...` 命令：1 段带原 `--tools`/`--verbose`/去重后 `--role`/按上述规则生成的 `--grep`/非默认预算参数，重放原过滤条件；2 段精简只带 `--from`/`--to` 与 `--tools`，仅按区间翻页（可能混入被原过滤排除的消息）。无省略时末行就是 `end shown=<k> matched=<m>`；空结果首行含 `matched=0 shown=0`、正文一行原因、末行 `end shown=0 matched=0`（极端长 id 回退精简信封时亦无补读命令行）。
- `--format json` 信封：`session_id,title,total,window{kind,start,end,anchor,context},matched,shown,omitted_ranges,unparsed_lines,truncated_by_budget,content_bytes,jsonl_bytes,max_bytes,messages`。`messages` 元素必有 `seq,kind,ts,text`（tool 的 `text` 恒为 `""`），按需有 `thinking`、`tool:{name,call_id,args,result,is_error}`、`pending_calls:[{call_id,name,args,meta?}]`、`truncated`（`thinking` 截断后为空则不输出）。`omitted_ranges` 是未装入候选的 `seq` 区间列表（0～2 段），用 `--from lo --to hi` 重放可取回。
- `--format jsonl`：首行 `{"type":"header",...信封除 messages 外字段...}`，中间每条 `{"type":"message",...单条字段...}`，末行 `{"type":"summary","shown","omitted_ranges","truncated_by_budget","content_bytes"}`；每行都是完整 JSON。

## 控制面与旁问（需要 daemon 在线）

下列命令接受 `-s/--session <id>`（省略时取目录最近会话指针），底层经 daemon RPC，参数与旧版一致：

| 命令 | 说明与退出码 |
|---|---|
| `session send <消息> [-s <id>] [--steer]` | 默认排队成新消息（空闲立即起新轮，运行中排在当前轮后）；`--steer` 在下一步模型调用前注入当前轮（不打断执行中的工具，空闲同样起新轮） |
| `session wait [-s <id>] [--interval <秒>] [--timeout <秒>]` | 轮询至静默（`phase=idle`、无 running 子 agent、无后台 shell）。静默 exit 0；超时 exit 3（`--timeout` 默认不限时，`--interval` 默认 10 秒）；未连通前失败 exit 2（无目录指针、daemon 不在或首查失败）；连通后会话被删 exit 4。静默不含 pending 邮箱 |
| `session cancel [-s <id>]` | 停 agent loop，会话保留 |
| `session ctx [-s <id>] [值\|reset]` | 查/改上下文窗口覆盖（`512k`、`1m` 等，`reset` 恢复模型默认） |
| `session mailbox` / `mailbox-remove <mbx_>` / `mailbox-clear [--steer\|--queue]` | 查看、撤回、清空 pending 邮箱（不杀 run） |
| `session btw <问题>... [-s <id>]` | 旁问：按当前历史快照发一轮无工具请求，只输出到终端、不落会话记录，agent 运行中可用。省略问题从 stdin 读；默认答案 ≤10 行；用目标会话模型与整段模型可见历史（长会话单次输入开销大，已压缩会话只有摘要）；需 daemon 在线 |

- 新建/驱动群话题与空会话：`yomi channel new-thread --chat <oc_> --text <任务>` 返回 `session_id`/`thread_url`，可接 `session send --steer`/`session wait`；`yomi rpc create_session '{}'` 新建空会话（可选 `working_dir`/`model_key`/`auto_approve_level`）。
- 群观察模式：`yomi rpc set_channel_watch '{"chat_id":"oc_…","on":true}'`（普通消息与表情镜像进观察者会话，返回 `{on, session_id}`；`on` 省略则查询）；`system_prompt` 可用 `{% if is_watch_mode %}` 分支，`yomi rpc preview_system_prompt '{"chat_id":"oc_…"}'` 预览（见 `yomi doc config`）。
- 运行态走 `yomi rpc`：`get_session '{"session_id":"sess_…"}'` 看 `phase`；`list_running_sessions` 看在跑会话（后台 shell 在 `background_shells` 字段）；`list_subagents '{"parent_session_id":"sess_…"}'` 看直接子 agent。
- checkpoint：`yomi rpc get_checkpoints '{"session_id":"sess_…"}'` 列该会话 checkpoint；回滚在 TUI `/rewind`。
- 规则文件两层（spawn 时原文注入 system prompt，只在用户要求时改；ID 用 `/info` 查）：`<data_dir>/channels/rules/<chat_id>.md`（全群）、`<data_dir>/sessions/rules/<session_id>.md`（单会话）；IM `/rules` 查看生效规则。
- `yomi rpc route_session '{"source":"<源>","key":"<键>"}'`：外部系统按 `(source, key)` get-or-create 会话，返回 `{"session_id":"sess_…","created":bool}`（`created:true` 仅本次新建，并发首调也只有一方为 `true`）。
  - 映射经 `get_or_create_session`：有渠道存储时持久化、重启不丢；指向会话被删（手动或 `gc`）时弃旧映射自动建新会话；无渠道存储时退化为内存表（重启即失）。
  - 经渠道存储新建的会话 `auto_approve_level` 为 `Dangerous`（内存回退为默认审批级），且无渠道绑定（headless）：`session send` 注入的内容会被无人值守执行，调用方须把关内容。
  - 驱动用 `yomi session send/wait`；核对回执用 `session cat`/`session search`。适合一实体一会话，由 cron/hook 轮询到新事件后按键注入。
