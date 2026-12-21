# 会话

参数取值与默认值见 `yomi session <子命令> --help`。相关：`yomi doc channels`、`yomi doc tasks`。

## 怎么查会话

- 读会话内容用 `yomi session` 子命令，别直接读/grep `sessions/*.jsonl` 或查 `yomi.db`（损坏恢复、跨会话批统计除外）；核对条数与覆盖看 `cat` 首行 `total=` 和 `end` 行 `shown=`/`omitted=`（有 `omitted` 按提示续读）。
- 找关键词/报错/工具调用：`yomi session search "<词>"` → 整行复制输出末行的 `cat` 命令回读（只定位首个返回会话首片段）。看其它命中：按片段行 `#<seq>` 执行 `yomi session cat <id> --around <seq> --context 3 --tools --grep='<词>'`（原搜索带 `--verbose` 则补 `--verbose`；词含引号时建议直接改末行命令的 `--around/--context`）。
- 看某会话最近进展/收尾：`yomi session cat <id>`。找目录下会话：`yomi session list -d <目录>`（含子代理加 `--origin all`）。
- 只要结论不要原文（需 daemon）：`yomi session btw "<问题>" -s <id>`。跨多个长会话核对：派 `agent` 子代理分批读并短汇报，别全塞进主会话。
- 外层 shell 工具输出超 `agent.max_tool_output_length`（默认 30,000 字节）时留头尾砍中间，该配置调小时需相应调低 `--max-bytes`。`list`/`search` 封顶 14,000、`cat` 默认 12,000 字节，默认安全；**别随手 `--max-bytes 0` 打终端**，全量重定向到文件再切片或用 `--from/--to`/`--grep` 缩小。一条 shell 串联多条 `cat` 合计仍可能超外层上限（各加 `--max-bytes 5000` 或分开跑）。脚本用 `--json`（或 `cat --format jsonl`），别用正则切文本。

## 通用规则

- `seq` 是逻辑消息序号（1..=`total`，去掉 system/internal、并入工具元数据、去掉无配对孤儿 tool 结果后的顺序），不是 JSONL 物理行号，无法解析的坏行跳过不占 `seq`（`--line`/`--raw`/`cat -s` 已删）。追加消息不改已有 `seq`；压缩、`/clear`、rewind 后重算。
- `cat` 用位置参数 `cat [ID]`（ID 非空无控制字符）；`search`/`send`/`btw` 等用 `-s <id>`。省略 id 取 `-d`（默认 cwd）目录的最近会话指针（`run --ephemeral` 不更新指针；无指针/坏指针报错附路径并提示 `list -d`）。
- `-d/--dir` 是全局参数（`session` 前后或子命令后均可），在 `list`/`search` 中精确匹配 `working_dir`（相对路径先 join cwd，按原路径规范化串、折叠 `.`/`..` 的绝对路径串与 canonicalize 串去重匹配）；目录已删按规范化路径串匹配不报错；`-d ""` exit 2。
- `--origin` 可重复（`user|channel|cron|ext|subagent|all`）：`--origin` 未传或含 `all` 时不限来源（含子代理与 `sub_` 行），但 `list` 未传 `--origin` 与 `--parent` 时默认只列非子代理来源（排除子代理与 `sub_` 行）；单给 `--origin all` 不要求库可读。显式 `--origin` 非空且不含 `all` 时：不含 `subagent` 则限指定来源且排除 `sub_` 开头 id，含 `subagent` 则取指定来源与 `sub_` 开头行（含未回填来源行）的并集。
- `list`/`search`/`cat` 本地只读：不需 daemon、不建目录、不改 `yomi.db` 主文件（WAL 可能更新 `-wal`/`-shm`）。正文只读 JSONL，库仅判存在与取元数据。`cat` 与不带 `-d`/`--origin`/`--parent` 的 `search -s` 有 JSONL 时库坏也能读，带这些过滤需库可读（不可用 exit 1 附原因）；有库记录无 JSONL → 0 条/0 命中 exit 0；两者皆无 → `session not found` exit 1；库在但打不开/查询失败且无 JSONL → 库错误 exit 1。
- 退出码：`0` 成功（含 `search` 0 命中、`cat` 0 条）；`1` 运行错误（不存在、IO、库不可读无法过滤）；`2` 参数/用法错误（含 `--json` 与 `--format` 同传、`search -s` 参数/目录冲突、`--from > --to`、空 `-d`）；`wait` 特殊退出码见下表。
- 补读命令通用格式：行首 `yomi session cat`（无 `next:` 前缀），flags 在前、`-- <会话ID>` 在尾（shell 转义，`[...]` 表示按条件附带）；`--grep` 用附着形式 `--grep=<值>`（`=` 附着使以 `-` 开头的词如 `--grep=--foo` 也能作为一条命令直接执行），超 200B 或含控制字符取 ≤80B 非控制前缀（前缀空白则不带）。会话 ID 含控制字符时不给补读命令行（`cat` 末行保持 `end ...`，`search` 末行保持 `summary ...`）。

## `session list` / `session search`

- `list`：默认按 `active`（JSONL mtime，无文件回退 `updated_at`）降序，`--sort` 可选 `created`/`updated`，`--limit` 默认 30、`--offset` 默认 0。`QUERY` 过滤标题子串（字面子串不 trim，英文不区分大小写，`%`/`_`/`\` 转义，全空白 exit 2）。文本表格末行 `summary` 含 `total_matched` 与 `truncated_by_budget`；`--json` 含 `sessions[]`（`session_id,title,origin,parent_id,working_dir,active_at,active_source,jsonl_bytes` 等）。
- `search` 范围：`-s` 只搜该会话（不存在 exit 1；与 `--origin`/`--parent` 互斥 exit 2；库内 `working_dir` 非空且与 `-d` 变体不符也 exit 2，孤儿 JSONL 或 `working_dir` 空不核对 `-d`）。无 `-s` 且无 `-d`、`--parent`，且 `--origin` 为空或含 `all` 时搜 `sessions/` 下全部 JSONL（含子代理与未入库文件），否则只搜库内匹配会话。批量读遇 NotFound 跳过，其余 IO 错误 exit 1。
- 当前会话自排除：环境变量 `YOMI_SESSION_ID` 非空白（agent shell）且未显式 `-s`、未传 `--include-self` 时，`search` 默认排除当前会话，避免自身 prompt 自匹配抢占 `--limit`。
- `search` 匹配：大小写不敏感子串（非正则），只匹配 `cat` 文本渲染的字段（正文、`thinking`（需 `--verbose`）、tool 的 `name`/`args`/`result`、pending 的 `name`/`args`/`subagent_session_id`；`search` 恒含工具字段），不搜 `call_id` 等未渲染 meta。`matches` 计命中消息条数。
- `search` 片段：取首个命中字段前后约 60 字符，按 `seq` 升序取前 `--snippets` 条（每会话条数默认 3，非字符数；单会话块封顶 12,000 字节，超出二分减片段条数）。会话按 `active_at` 降序，`--limit` 默认 10。文本每会话首行 `<id>  active <时间>  origin=<来源>  matches=<命中条数> (showing <m>)  title=...`，下接 `  #<seq>  [<标签>]  <片段>`，末尾恒有 `summary candidate_logs=... matched_sessions=... returned_sessions=... truncated_by_budget=...`；仅当 `returned_sessions>0` 且会话 ID 不含控制字符时，末行才是补读命令 `yomi session cat --around <seq> --context 3 --tools [--verbose] [--grep=<值>] -- <会话ID>`（按原命令带 `--verbose` 与 `--grep`，只定位首个返回会话首片段；否则末行保持 `summary`，0 命中另打 `No matches for ...` 行）。`--json` 顶层含 `sessions[]`，每项 `snippets` 元素为 `{seq,kind,tool_name,snippet}`。

## `session cat`

- 窗口与过滤（默认 `--tail 30`；`--tail`/`--from`/`--around` 互斥，`--to` 需配 `--from`，`--context` 需配 `--around`）：先按 `seq` 圈窗口（`--tail N` 取末 N 条序号，N>total 取全部；`--from F [--to T]` 取 F..=T；`--around S [--context K]` 取夹紧到 1..=total 的 S-K..=S+K，K 默认 3，S>total 为空窗口），再按 `--role`/`--grep` 过滤。超预算试装顺序：`tail` 从尾往前、`from` 从头往后、`around` 从首个 `seq>=S` 候选左右交替；最终按 `seq` 升序输出。窗口与 `1..=total` 无交集（含 `total=0`）或过滤后无候选时 0 条、exit 0，正文打 `(no messages: <原因>)` 与 `end shown=0 matched=0`。
- 种类：默认只含 `user/steer/interrupted/assistant` 文本；`--tools` 加工具消息与 pending 调用；`--role <kind>` 传了严格按集合（`--role tool` 无需 `--tools`）；`--verbose` 加 `thinking`。
- pending 与中断：未获 `Tool` 结果的调用挂在所属 assistant 段（不占 `seq`），渲染为 `pending tool <name> (no result[, subagent=<子会话id>]): <args>`；`interrupted` 行是落盘的中断标记（正文形如 `[interrupted: ...]`）。`pending` 只按落盘 JSONL 判定；`pending` 与随后的 `interrupted` 行同现，通常说明中断时工具结果尚未落盘。追子代理：`list --parent <父id>` 找子会话，或按 `subagent=<id>` 直接 `cat <子会话id> --tools`。
- 字段上限（`--item-bytes` 记为 `I`，默认 2,000）：`I>0` 时 `text`/`result` 限 `I`、`args=min(I,500)`、`thinking=min(I/2,800)`、工具名/`call_id`/pending 名 `min(I,200)`，meta 值 200B/键名 100B/每调用最多 8 键；`I=0` 单条字段基准不截断但仍受 `--max-bytes` 约束（`--item-bytes 0 --max-bytes 0` 才不受预算二次缩放）。meta 超键数或键名/值被截时 `truncated` 数组含 `"pending_calls"` 并计入文本提示，被截处标 `...[+NB]...`。
- `note` 截断提示（仅文本，在 `end` 行前，计入 `max_bytes`）：基准 `--item-bytes` 截断行 `note item-bytes cut seq <csv>; re-read one: <cmd>`，预算缩放截断行（不含基准已截项）`note budget cut seq <csv>; re-read one: <cmd>`，最多各一行按此序。`<csv>` 为前 8 个 seq 逗号分隔、超出 `,+N`；`<cmd>` 为 `yomi session cat --around <首个seq> --context 0 [--tools] [--verbose] --item-bytes 0 --max-bytes 0 -- <会话ID>`（`--tools`/`--verbose` 按原命令含工具字段/带 `--verbose` 附带）。会话 ID 含控制字符时以 ` (command omitted)` 替代 `; re-read one: ...`；JSON/JSONL 不出 `note`。（执行时复制 `re-read one: ` 之后的命令部分）。也可加 `--grep '<词>'` 围绕命中补读，**别对大区间整体 `--item-bytes 0`**（易超外层上限被砍中间）。
- 总预算（`--max-bytes` 记为 `B`，默认 12,000，0 不限）：`B>0` 时严格 `<= B` 且 JSON 闭合。缩放只缩字段字节上限（不缩 pending 条数与 meta 键数上限），且不输出丢失 `--grep` 命中词的块，也不把有内容的非空消息缩成只剩标题的空头块计入 `shown`（实际显示候选数）；试装遇连缩放也装不下的项即停该方向后续试装（`around` 只停该侧，其余未试项一并计入省略段）；装不下标 `[omitted seq a..b by max-bytes]`，`end` 行写 `end shown=<k> matched=<m>`（有省略附 ` omitted=<a..b,c..d>`），随后每段一行 `yomi session cat --from <lo> --to <hi> [--tools] [过滤旗标] -- <会话ID>`（`--tools` 按含工具字段附带，`[过滤旗标]` 仅单段省略时带：`--verbose`、各 `--role`、附着 `--grep=<值>`、非默认 `--max-bytes`/`--item-bytes`；无省略则无补读命令）。补读只取 `[lo,hi]` 内未显示项（不重复已显示项），但 `--grep` 截短前缀或多段省略精简参数时可能多带区间内原被过滤排除项。预算连单条最小渲染都装不下时早退（正文打 `(no messages: no item fits max-bytes)`、`end shown=0 matched=<m>`，无 `note`/补读命令），调大 `--max-bytes` 或缩小窗口。
- 文本 header 在有坏行时末尾追加 ` unparsed=<n>`（JSON/JSONL 有 `unparsed_lines`）。仅文本、`--max-bytes` 为 0 或大于 `agent.max_tool_output_length` 且文本输出超该配置值时，首行加 `warn output exceeds <配置值>B outer shell limit; narrow --from/--to or --grep, or redirect to file`（`--max-bytes` 非 0 时总长 `<= --max-bytes`，JSON/JSONL 不加）。
- `--json`：`messages[]` 必有 `seq,kind,ts,text`，tool 项另有 `tool:{name,call_id,args,result,is_error}`，未应答调用在 `pending_calls`，截断字段在 `truncated`，另有 `omitted_ranges` 等；`truncated_by_budget` 在有省略或预算缩放截断时为 `true`（JSONL header/summary 同）。`jsonl` 逐行为 header/message/summary JSON。

## 控制面命令（需 daemon 在线；-s 省略时取目录指针）

| 命令 | 说明与退出码 |
|---|---|
| `session send <消息>... [-s <id>] [--steer]` | 空闲立即起新轮，忙时排队；`--steer` 在下一步模型调用前注入当前轮（不打断执行中工具） |
| `session wait [-s <id>] [--timeout <秒>]` | 轮询至静默（`idle`、无 running 子 agent 与后台 shell，不含 pending 邮箱；首次静默 1s 后复检）：0 静默；3 超时（默认不限时）；2 会话解析失败（含无指针）、未连通 daemon 或首次查询失败（含会话 ID 不存在）；4 曾查询成功后确认会话被删（期间其它探测故障按忙继续等） |
| `session cancel [-s <id>]` | 停 agent loop，会话保留 |
| `session ctx [-s <id>] [值\|reset]` | 查/改上下文窗口覆盖 |
| `session mailbox [-s <id>]` / `mailbox-remove <ITEM_ID>` / `mailbox-clear [--steer\|--queue]` | 查看、按 id 撤回（id 先由 `session mailbox` 查得）、清空 pending 邮箱 |
| `session btw <问题>... [-s <id>]` | 用目标会话模型与整段模型可见历史跑单轮旁问（不执行工具但保留工具声明，不落盘；提示词默认 ≤10 行非硬截断，长会话输入开销大，压缩会话只有摘要；问题省略时读 stdin） |

## 运行态、路由 route_session、规则文件与 watch 模式

- 运行态 RPC：`get_session`（`phase`）、`list_running_sessions`、`list_subagents`、`get_checkpoints`（回滚在 TUI `/rewind`）。新建会话：`channel new-thread --chat <oc_> --text <任务>` 或 `rpc create_session '{}'`。
- 外部路由 `rpc route_session '{"source":"<源>","key":"<键>"}'`：按 `(source,key)` get-or-create 返回 `{session_id,created}`（有渠道存储时持久化、被删自动重建；无渠道存储为内存表）。渠道存储新建会话 `auto_approve_level=Dangerous` 且 headless 无渠道绑定，`session send` 内容会被无人值守执行，调用方须把关内容。
- 规则文件（spawn 注入 system prompt，只在用户要求时改）：`<data_dir>/channels/rules/<chat_id>.md`、`<data_dir>/sessions/rules/<session_id>.md`。群观察模式：`rpc set_channel_watch '{"chat_id":"oc_…","on":true}'`（`on` 省略为查询），`system_prompt` 可用 `{% if is_watch_mode %}`（见 `yomi doc config`）。
