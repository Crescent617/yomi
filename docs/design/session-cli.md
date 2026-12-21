# `yomi session` 命令重构设计

## 目标

把 `yomi session` 读取面（`list` / `search` / `cat`）改造成模型在会话内经 shell 调用时，
一次调用即可拿到有界、可定位、可续读上下文的命令组，并统一目标会话解析与退出码语义。

验收口径：
1. 在外层默认 `agent.max_tool_output_length = 16,000` 配置下，默认预算输出低于外层 shell 阈值，
   不被外层 `... [truncated] ...` 头尾截断砍掉中间（外层阈值调小时需相应调低 `--max-bytes`）。
2. 窗口、过滤或预算导致内容未显示时，输出写明覆盖的 `seq` 区间或截断原因，并在末尾给出可直接
   复制执行的补读命令（会话 ID 含控制字符时不生成命令行）；不出现无说明的空输出。
3. 脚本解析使用 `--format json` / `--format jsonl`，不依赖正则切文本。
4. `list` / `search` / `cat` 纯本地只读（只读 sqlite 连接 + JSONL 文件 + 目录指针文件），
   不依赖 daemon 在线，不建目录、不跑迁移、不写库，不经过 wire RPC。

## 非目标

- 不改内核上下文压缩策略（`micro_compact_enabled`、`threshold_ratio`）、JSONL 落盘格式、
  全量压缩重写 JSONL 的行为。
- 不改 GUI / TUI 会话读取通道（GUI 走 `list_messages_window` 等 Tauri/RPC，不经 CLI）。
- 不给 `btw` 加模型覆盖参数（需改 wire 与 conductor 模型解析）；`KernelApi::btw` RPC 与
  GUI `/btw` 不变。
- 不改 `shell` 工具 `DESC` 与系统提示词（避免影响全会话工具声明与前缀缓存；截断事实写进
  `yomi doc sessions` 即可），因此无需跑 `harness-e2e.sh`。
- 不保留旧 flag 兼容别名（用户明确不考虑兼容性）；不改历史 CHANGELOG 条目。
- wire 协议零改动：`WIRE_VERSION` 与 `WIRE_MIN_COMPATIBLE_VERSION` 均不变。

## 现状问题与实证依据

1. **坐标不一致**：`search` 的 `L<n>` 和 `cat --line` 是物理 JSONL 行号（含 `System`/`Internal`
   行），而模型常用 `cat | sed -n '640,890p'` 按渲染后文本行切片，两套坐标无关；`--context`
   按物理行扩展，`Internal` 行多时窗口内凑不齐调用与结果。且 `search` 会命中 `System`
   行与 assistant `tool_calls` 参数：前者在 `cat` 中不渲染（`from_storage` 丢弃），后者在
   `cat` 里渲染在后面的 `ToolMsg` 段，`--line` 回读经常对不上。另外 `Internal` 元数据占位行
   与 `Tool` 结果共享 `MessageId`（`tool_exec.rs` 预分配同一 `MessageId`，`conductor.rs` 持久化
   `Internal` 占位），`cat.rs` 用 `HashMap<MessageId, usize>` 记行号会被后出现的行覆盖。
2. **静默失败与空结果误读**：
   - `yomi session cat sess_xxx`（位置参数）被 clap 拒绝（exit 2），接 `| grep` 后非零退出码
     被末段命令掩盖、错误文本被滤掉，模型误判为「会话里没这条记录」（MCP Eval S1 实测发生；
     生产会话同类误用 11 次）。
   - `session search -s <不存在的 id>` 静默打印 `No matches` 并 exit 0。
   - RPC `list_messages` 返回 `SessionMessage`（标签 `kind`，工具字段 `name`/`args`/`result`），
     按直觉写 `role`/`content[].type=="tool_use"` 过滤得到空结果且 exit 0（S1 实测踩中）。
   - `cat` 文本段头是 `## user`/`## assistant`，正文自带 `## ` 标题时朴素 `^## ` 正则切块误劈
     （`memory/lesson.md` 已记录）。
3. **截断丢关键尾部且漏未落结果调用**：
   - `cat --tools` 单条结果只留前 4,000 字节（工具报错摘要和结论常在尾部），总输出又无预算，
     超 16 KB 被外层 shell 砍中间后只剩一个不含坐标的日志路径。
   - `cat.rs` 的 `dangling_tool_calls` 用所有消息（含 `role=Internal` 的 `ToolEvent::Metadata`
     占位行）的 `tool_call_id` 判「已应答」，会把刚发出元数据但结果未落盘或已中断的调用误判
     为已有结果而漏显示。
4. **列表与检索元数据失真、过滤失效**：
   - `SessionStore::list` SQL 硬编码 `WHERE id NOT LIKE 'sub_%'`，`list` 永远列不出子代理会话。
   - `session list` 先拉全局最近 200 条再内存按 `-d` 过滤并 `.take(50)`，不在最近 200 条里的
     目录会话直接漏掉；无 `--limit`/JSON，本机实测输出 22.2 KB 超 shell 16 KB 被砍中间。
   - `AGE` 和 `search` 排序都取 sqlite `updated_at`，会被 `/set`/`cfg_model` 批量刷新失真；
     `search` 只拉前 1,000 个非 `sub_` 会话建标题表，`sub_` 会话与超出前 1,000 名的会话显示
     `(unknown session)` 和 `?`。
   - `-d/--dir` 在 `search` 中被接受但完全忽略；`resolve_session_id` 省略 `-s` 时用
     `std::env::current_dir()` 忽略 `global.dir`，且 `AppStorage::new` 会 `create_dir_all`
     （只读解析也建目录，目录只读时失败）。
5. **读取路径分叉与本地读副作用**：
   - `cat` 默认走 `store.get()`，`--line` 走 `read_to_string` 逐行解析，两条路径对坏行处理
     不一致（后者逐行调 `tracing::warn!`，但 CLI 未安装 `tracing` fmt subscriber）。
   - `list`/`search` 的 `open_storage` 走 `StorageSet::open_with_config`：会建目录、跑迁移、
     建 `workspace`/`checkpoints` 目录并初始化全部 store，纯本地只读查询带写副作用。

## 命令面总览

| 命令 | 作用 | 依赖 daemon | 输出格式 |
|---|---|---|---|
| `yomi session list [QUERY] ...` | 会话元数据列表（可选子代理、JSONL 大小） | 否（只读 sqlite + `stat`） | 表格 / `--format json` |
| `yomi session search <QUERY> ...` | 全文子串检索，返回 `seq` 与工具名片段 | 否（本地 JSONL + 可选 `rg` 预筛） | 分组文本 / `--format json` |
| `yomi session cat [SESSION_ID] ...` | 单会话逻辑消息窗口（默认末 30 条） | 否（本地 JSONL；必要时只读查库） | 文本 / `--format json` / `jsonl` |
| `yomi session btw <QUESTION>... [-s <ID>]` | 目标会话历史快照旁问（顶层 `btw` 迁入） | 是 | 纯文本答案到 stdout |

- 顶层 `Commands::Btw` 与 `BtwArgs` 删除，`yomi btw` 移除；实现移到
  `commands/session/btw.rs`，RPC 调用链不变。已核实 GUI `/btw` 走 `gui/src/commands/chat.rs`
  的 Tauri command 直接调 `KernelApi::btw`，不经 CLI；channel `/btw` 同理（`hub/btw.rs`）。
- `list` 的废弃 flag `-a/--all` 删除；`cat` 的 `-s`、`--line`、`--raw` 删除。
- 控制面子命令（`send`/`wait`/`cancel`/`ctx`/`mailbox`/`mailbox-remove`/`mailbox-clear`）
  名字与 flag 不变；`wait` 特殊退出码保持 0 静默 / 3 超时 / 2 会话解析失败、未连通或首次查询失败 /
  4 曾查询成功后确认会话被删（详见「退出码」），仅共享新的 `resolve_session_id` 默认目录规则
  （尊重 `-d`）与指针错误上下文。

## 统一契约

### 目标会话解析与存在性判定

- `cat` 用位置参数 `[SESSION_ID]`；`search`/`send`/`btw` 等首位置参数已是文本的命令用
  `-s/--session <ID>`。`cat` 位置参数 `session_id` 与 `search -s` 均加 `value_parser`：
  非空且不含 `char::is_control()`（违反由 clap 报 exit 2；正常 `sess_`/`sub_` id 不受影响）。
- `AppStorage` 新增不建目录的构造 `pub fn new_read_only(base_dir: impl AsRef<Path>) -> Self`
  （只拼 `base_dir.join(APP_DATA_DIR)`，不调用 `create_dir_all`）。`load_session` 内
  `read_to_string` 与 `serde_json::from_str` 各加带 `path.display()` 的 `.with_context(...)`，
  使坏 JSON 指针等错误链含指针文件路径。
- 路径规范化与目录变体（内部纯函数注入 `cwd: &Path`（须为绝对路径）便于无竞态测试，注入 `cwd`
  不改进程 cwd；外层薄包装取 `current_dir()`）：
  - `lexical_abs_with(dir: &Path, cwd: &Path) -> PathBuf`：非绝对 `dir` 先 `cwd.join(dir)`，再词法折叠
    `.`/`..`/重复分隔符（`ParentDir` 用 `out.pop()`），不触盘 canonicalize。`lexical_abs(dir)` 取
    `current_dir()` 调它（`current_dir()` 失败回退 `dir` 原路径，不冒充绝对路径）。
  - `dir_match_variants(dir: &Path) -> Vec<String>`：经 `dir_match_variants_with(dir, &cwd)` 依次推入
    非空原 `components` 串、`lexical_abs_with(dir, cwd)` 串、`dir.canonicalize()` 成功串、
    `abs.canonicalize()` 成功串，`push` 去重非空并保留 `out.is_empty()` 兜底（保证非空 `Vec`；
    `current_dir()` 失败时 `cwd` 传空串再兜底 `"."`）。
  - `resolve_lookup_dir`：取 `-d` 优先、否则 `cwd`；`raw.canonicalize()` 成功用 canonical
    绝对路径，失败回退 `lexical_abs(&raw)`（词法折叠后的绝对路径），不再返回裸相对路径导致
    指针哈希失配。
  - `GlobalArgs.dir` 加 `value_parser = non_empty_dir`（`s.is_empty()` 报错），`-d ""` 在全局
    参数解析层拒绝（clap exit 2）。
- 省略会话 id 时，共享 `resolve_session_id(global, session)`（单测注入目录与数据目录走
  `resolve_session_id_in(data_dir, dir, session)`，不读进程环境配置）的工作目录取
  `resolve_lookup_dir`，用 `AppStorage::new_read_only` 调 `load_session(dir)`。
  `load_session` 返回 `Err` 先 `.with_context(|| format!("failed to load session pointer for directory {}", dir.display()))?`，
  `Ok(None)` 再 `.context(...)` 报无最近会话指针 exit 1：错误附目录与文件路径并提示传会话 id
  （`cat` 用位置参数，其余用 `-s <id>`）或先跑 `yomi session list -d <dir>`。指针哈希按写入侧
  `working_dir`（canonical 绝对路径）计算：目录已删时 `resolve_lookup_dir` 回退 `lexical_abs`，
  若原路径经过已删符号链接且拼写不同，指针哈希可能不同（不承诺此时必能找回指针，但
  `dir_match_variants` 已覆盖原组件串与词法绝对串供 `list`/`search -d` 匹配）。
- 文档与 help 注明：默认取的是目录「最近会话指针」，`yomi run --ephemeral` 等不更新指针的
  会话要用 `list`/`search` 找。
- 本地只读命令的 `data_dir` 解析：同样经 `crate::utils::data_dir(global)`（内部 `load_config`
  解析 `config.toml` 并应用 `YOMI_DATA_DIR` 覆盖）取得，与 `run`/`tui` 写入侧一致，支持自定义
  `config.toml` `data_dir`、tilde 展开与环境变量优先级；`config.toml` 校验失败时报错退出（exit 1）。
- 存在性判定（`cat` 与 `search -s` 共用 `ensure_session_exists(data_dir, session_id,
  jsonl_exists, ro_store: Option<&dyn SessionStore>, open_err: Option<&str>)`，各调用方只开一次
  只读池复用，把 `open_read_only_session_store` 的 `Err` 格式化为 `open_err = Some(format!("{e:#}"))`
  传入；函数返回查到的 `Option<SessionInfo>` 供 `search -s` 复用）：
  - JSONL 存在时：`cat` 与不带 `-d`/`--origin`/`--parent` 的 `search -s` 优先读 JSONL，库不存在、
    打不开或查询出错也能正常读取（库元数据仅 best-effort 获取）。磁盘孤儿 JSONL（库内无该
    会话记录）同样正常读取 exit 0。
  - JSONL 存在但 `search` 带 `-d`/`--origin`/`--parent` 过滤时：需库可读，库不可用报错 exit 1
    并附 `open_err` 底层原因（`need_meta` 分支统一附原因）。
  - JSONL 不存在，且只读 sqlite 查 `get(id)` 返回 `Ok(None)` 或只读库文件本身不存在
    → 报 `session not found: <id>` 并提示 `yomi session list`/`search`，exit 1。
  - JSONL 不存在，但 `yomi.db` 文件存在且 `ro_store` 为 `None`（只读池打不开）→ 报
    `session database ... exists but cannot be opened read-only` 并附 `open_err` 底层原因；
    `ro_store` 的 `get(id)` 返回 `Err` → 报 `failed to query session database for <id>` 附底层原因。
    两者均 exit 1，不误报 `session not found`。
  - sqlite 有记录但 JSONL 不存在或 0 行 → 按「会话存在、0 条消息 / 0 命中」正常输出，exit 0。

### 坐标 `seq`

- `seq` 为从 1 开始的整数，等于 `SessionMessage::from_storage(raw_messages)` 输出序列的下标
  （1-based）：丢弃 `System`/`Internal`、把 `Internal` 元数据并入对应 `ToolMsg`、跳过无配对
  assistant `tool_call` 的孤儿 `Tool` 消息后的逻辑消息序号。无法解析的 JSONL 坏行跳过并累计
  `unparsed_count`，不占 `seq`。
- 连续无空洞（各 item 的 `seq` 恰为 `1..=total`）；运行中追加消息（含新增 `Internal` 元数据行）
  不改变已有消息的 `seq`。全量压缩、`/clear`、rewind 重写历史后 `seq` 重算（文档一句话注明）。
- `seq` 是唯一公开消息坐标；不使用、不输出物理 JSONL 行号。文本 header 在 `unparsed_count > 0`
  时末尾追加 ` unparsed=<n>`（计入预算），JSON/JSONL 信封带 `unparsed_lines`。

### 退出码

- `0`：命令成功执行，含 `search` 0 命中、`cat` 窗口/过滤后 0 条（均有明确文本说明或 JSON 计数
  字段为 0，不输出空白）。
- `1`：运行错误（会话不存在、JSONL 读取 IO 失败、`search` 批量读取非 `NotFound` 的 IO 失败、
  daemon 连接失败、`list` 只读打开库失败、`search` 指定元数据过滤但库不可读等），沿用
  `main -> anyhow::Result<()>` 默认退出码 1，库不可用错误附 `open_err` 底层原因。
- `2`：参数或用法错误。静态规则用 clap 声明（`ArgGroup` 互斥、`requires`、`value_parser`、
  `conflicts_with_all`、`ValueEnum`）由 clap 自动 exit 2（含 `--json` 与 `--format` 同传、
  `search -s` 与 `--origin`/`--parent` 互斥、`-d ""`、空或含控制字符的显式会话 id、超范围数值）；
  需比较多个参数值或查库判定的规则（`--from > --to`、`search -s` 库内非空 `working_dir` 与 `-d`
  变体不符）在运行时用 `clap::Error::raw(ErrorKind::InvalidValue, msg).exit()` 输出标准 clap
  错误并 exit 2，不改 `main` 签名。
- `wait` 特殊退出码与静默定义（`commands/session/wait.rs` 现状不变，`sessions.md` 表格完整写明）：
  静默指 `phase == idle`、无 running 子 agent、无后台 shell，**不含 pending 邮箱**（邮箱有排队
  消息未消费也可判静默），首次静默后 1s 复检再确认；`0` 静默；`3` 超时（默认不限时）；`2` 会话
  解析失败（含无目录指针或指针读取失败）、未连通 daemon、或 daemon 已连通但首次探测失败（含会话
  ID 不存在，`bad session id or daemon down`）；`4` 曾查询成功（`reachable_once`）后探测返回
  `is_session_gone`（确认会话被删），连通后其它查询/复检失败按忙继续等（daemon 重启中不退出）。

### 格式参数与通用输出上限

- `list`/`search` 支持 `--format <text|json>`；`cat` 支持 `--format <text|json|jsonl>`。默认均为
  `text`；三者另提供 `--json` 快捷 flag（等价 `--format json`，与 `--format` 同传 exit 2）。
  基线 `search` 已有 `--json`、`--limit`（默认 10）、`--snippets`（默认 3）、`--verbose`、`-s`，
  本次新增 `--format`、`--origin`、`--parent`、`--include-self`；`cat` 基线已有 `--tools`、
  `--verbose`、`--context`，本次移除 `-s`/`--line`/`--raw` 并新增其余窗口与预算参数。
- JSON 用 `serde_json` 紧凑序列化（`to_string` / `to_string` 值），字段 `snake_case`，时间戳为
  RFC3339 UTC 字符串。文本表格继续走 `crate::output::print_table`（TTY 带框线、管道无框线且
  去行尾空格）。
- **`list` 与 `search` 的硬输出预算**：无论 `--limit`/`--snippets` 调多大，两者的 `text` 与
  `--format json` 完整输出都封顶 **14,000 字节**（`LIST_SEARCH_BUDGET`，低于 shell 默认 16,000
  字节）。实现用「纯函数生成完整输出、每次试装实测 `out.len()`」机制按排序顺序连续保留前若干
  完整条目，超出时在文本汇总行或 JSON `truncated_by_budget: true` 字段如实标明（JSON 始终完整
  闭合）；`list` 的 `filter_desc` 限长保证 0 行 `build(0)` 也恒小于 14,000 字节；`search` 的
  `q_preview` 限 80 字符、JSON `query`/`title` 各经 `truncate_field(..., 1000, None)` 限 1,000 原始字节；
  `build(0)` 不含会话块、仅含限长 `query` 预览与汇总/信封，恒远小于 14,000 字节（单会话块另有 12,000B
  上限且 `sid` 显示限 64 字符；代码保留 `if out.len() > LIST_SEARCH_BUDGET { out = build(0); }` 兜底与 `debug_assert!`）。
- 参数范围与 help 文案同步（clap 自动附 `[default: ...]`，doc 注释不手写重复 default）：
  - `list --limit` 范围 `1..=1000`（默认 30）；`search --limit` `1..=100`（默认 10）、
    `--snippets` `1..=50`（默认 3）；`cat --tail`/`--from`/`--to`/`--around` `>= 1`，
    `--context` `0..`（默认 3）；`cat --max-bytes` `0` 或 `>= 2000`（默认 12000），help 写
    `Total output byte budget (0 = unlimited, otherwise >= 2000; exceeding outer limit warns)`；
    `cat --item-bytes` `0` 或 `>= 100`（默认 2000），help 写
    `Text/result cap (0 = no per-item cut, else >=100); args=min(I,500), thinking=min(I/2,800)`。
    优先用 `clap::value_parser!(usize).range(...)` 替换手写校验函数（类型不匹配则保留小函数仅改
    doc，保持 exit 2 行为与测试一致）。
  - `list`/`search`/`cat` 的 `QUERY`/`query`/`--grep`/`--parent` 等文本参数 `value_parser = non_blank`
    拒绝纯空白（exit 2，原值不 trim 传入）；`cat --verbose` help 改为
    `Include thinking blocks (also matched by --grep)`；`main.rs` `Search` variant about 缩为
    `Search session histories (seq snippets + cat command; skips self by default)`；`send --steer`
    doc 改为 `Inject into the current run before its next model call (does not interrupt running tools) instead of queueing`。

### 可复制的 `next` 命令行约定

凡输出给补读/回读命令（`search` 末行、`cat` 的 `note` 内命令与 `end` 后的补读行），统一遵守：
- **flags 在前、位置参数会话 ID 放最后并加 `--`**：`yomi session cat ... -- {shell_arg(session_id)}`。
  `shell_arg(s)`：`s` 非空且全为 ASCII 字母数字或 `_`/`.`/`:`/`/`/`-` 时原样输出，否则单引号包裹
  并将内部 `'` 替换为 `'\''`（安全 shell 转义；`--` 保证前导 `-` 的孤儿文件名 stem 也按位置参数
  解析，行首仍是 `yomi session cat `）。
- `--grep` 一律写**附着形式** ` --grep={g}`，其中 `g = grep_flag_arg(query)`：`query` 为空或截短后
  前缀 `trim().is_empty()` 时返回 `None`（不带 `--grep`）；`query.len() <= 200` 且无控制字符时
  `g = shell_arg(query)` 完整内嵌；否则取首个控制字符前、`min(ctrl_idx, 80)` 字节向下字符边界的
  前缀再 `shell_arg`。shell 把 `--grep=` 与单引号 token 拼成单个 argv（如 `--grep=--line`），
  clap 按附着值接收，查询词以 `-` 开头也无需 `allow_hyphen_values`。`grep_flag_arg` doc 注释写明
  `--grep=<arg>` 附着形式。
- **会话 ID 含控制字符时不生成命令行**（正常显式参数已被 `value_parser` 拒绝，只可能来自磁盘孤儿
  文件名）：`search` 的 `build_search_next_cmd` 返回 `None`，文本末行保持 `summary ...` 不追加
  命令行；`cat` 不输出 `end` 后的补读命令行（末行保持 `end ...`），`note` 行以 ` (command omitted)`
  替代 `; re-read one: ...`。任何输出都不把含原始控制字符的会话 ID 拼进命令行。
- `search` 末行与 `cat` 的补读行（`end` 之后，每段一行）是**独占一行的纯命令**，行首就是
  `yomi session cat`，不带 `next:` 前缀、不带 `end` 前缀、不带行尾括号注释，整行复制即为合法
  shell 命令；统计信息放在命令行之前的 `summary ...`（或 `cat` 的 `end ...` 行）里。`cat` 的
  `note` 行位于 `end` 之前，格式为 `note ... seq <csv>; re-read one: <cmd>`，`<cmd>` 本身是完整
  `yomi session cat ...` 命令（取 `re-read one: ` 后部分复制执行即可）。

## 只读存储与查询接口（kernel 侧）

不引入 `sqlx` 到 `cli`（当前 `cli/Cargo.toml` 无 `sqlx` 依赖），在 kernel storage 提供：

1. `pub async fn open_read_only_session_store(data_dir: &Path) -> Result<Arc<dyn SessionStore>>`
   （在 `kernel::storage` 导出）：
   - 用 `SqliteConnectOptions::new().filename(data_dir.join("yomi.db")).read_only(true)` 加
     `SqlitePoolOptions::new().max_connections(2)` 建池（`busy_timeout` 2 秒）；不建目录、
     不跑迁移、不写默认 project、不开其他库文件。
   - `yomi.db` 不存在或打不开时返回 Err，由 CLI 按存在性/过滤规则处理（`list` 报错 exit 1；
     `cat`/`search -s` 在 JSONL 存在时按纯 JSONL 处理、无 JSONL 时报数据库错误）。
   - SQLite WAL 固有行为：只读连接不改 `yomi.db` 主文件字节与 mtime，不建目录不迁移；但可能
     创建/更新 `yomi.db-wal`/`yomi.db-shm` 伴生文件并写 `-shm` read-mark（不用 `immutable=1`，
     以免漏读活跃 writer 尚未 checkpoint 的 WAL 帧；已有测试覆盖活跃 writer 未 checkpoint 场景）。
   - 返回 `Arc::new(SqliteSessionStore::new(pool))`。
2. `SessionStore` trait 新增必需方法 `async fn query(&self, q: &SessionQuery) -> Result<Vec<SessionInfo>>`
   （不设默认实现：当前全仓仅 `SqliteSessionStore` 一个实现，避免默认实现退回调用旧 `list`
   继承其硬编码 `id NOT LIKE 'sub_%'` 和过滤缺失）。
   - `SessionQuery` 字段（定义在 `kernel::storage::session`，`Clone`/`Debug`/`Default`）：
     - `title_like: Option<String>`：字面匹配 `title`、**不 trim**（Rust 侧 `.map(String::as_str)
       .filter(|s| !s.is_empty())`；`" foo "` 按含空格字面子串匹配）；SQL 写
       `LOWER(title) LIKE ? ESCAPE '\'`，绑定参数在 Rust 侧先 `to_ascii_lowercase()`（与 SQLite
       `LOWER`/`LIKE` 只折叠 ASCII 对齐，非 ASCII 子串精确匹配）再转义 `\`、`%`、`_` 并包上
       `%...%`。纯空白字符串由 CLI `value_parser = non_blank` 拒绝（exit 2）。
     - `working_dir: Option<Vec<String>>`：多值 `working_dir IN (...)` 精确匹配（空 `Some(vec![])`
       直接返回空 `Vec`）。CLI 由 `dir_match_variants(dir)` 生成匹配形式：非空原 `components`
       串、`lexical_abs` 绝对路径串、`dir.canonicalize()` 与 `abs.canonicalize()` 成功串（去重
       非空，相对路径先 join cwd）；目录已删除/不存在时不报错，按规范化路径串匹配（不承诺已删符号链接场景指针
       哈希必能找回）。
     - `origins: Option<Vec<SessionOrigin>>`：`None` 不加 `origin` 条件（不限来源，含 `sub_` id
       行）；`Some([])` 空集直接返回空 `Vec`；`Some(v)` 非空且含 `SessionOrigin::Subagent` 时拼
       `(origin IN (...) OR id GLOB 'sub_*')`（所以 `--origin subagent` 也含历史未回填 `origin`
       但 id 以 `sub_` 开头的行，与其它 origin 同给时同样取并集）；`Some(v)` 非空且不含
       `Subagent` 时拼 `origin IN (...) AND id NOT GLOB 'sub_*'`（`GLOB` 中 `_` 是字面字符而非
       通配符，不误排 `subX...`）。
     - `parent_id: Option<String>`：`WHERE parent_id = ?`（不再硬编码排除 `sub_`）。
   - `SqliteSessionStore` 用 `sqlx::QueryBuilder` 拼条件，返回所有匹配行（不预 `LIMIT`，SQL **不
     带 `ORDER BY`**：trait 注释注明「不保证返回顺序，由调用方排序」，`list`/`search` 各自在内存
     排序后切片/截取，非测试 `.query(` 调用方已核实仅 `list` 与 `search`）。`SessionQuery` doc
     注释为 `/// 会话元数据查询条件`。原 `SessionStore::list` 保留给 GUI/kernel 现有调用方不动，
     签名不变。

## 共享加载器（`commands/session/transcript.rs`）

新增内部模块与 `transcript_test.rs`，作为 `cat` 与 `search` 唯一消息加载与文本提取入口：

- `load(data_dir, session_id) -> Result<Transcript>`：按字节读 `<data_dir>/sessions/<safe_id>.jsonl`
  （路径规则复用 `JsonlMessageStore::file_path`），委托 `parse_bytes(raw: &[u8], data_dir)`：
  按 `b'\n'` 切行，空白行跳过，`serde_json::from_slice::<Message>` 解析；撕裂写/非法 UTF-8 半行
  只累计 `unparsed_count` 并跳过，不使整个会话失败（不调 `tracing::warn!`）。`search` 同样读字节
  + `parse_bytes`（非 `-s` 批量读取遇 `NotFound` 跳过、其余 IO 错误 exit 1，见 `search` 节）；
  `cat` 无 JSONL 分支复用共享空 `Transcript` 构造（与 `load` 同一构造口径）。
- 先扫一遍原始 `&[Message]` 建立以下索引（不建 `MessageId -> line_no` 映射，规避 `Internal` 与
  `Tool` 共享 `MessageId` 的碰撞，也不靠 `tool_call_id` 队列顺序对齐）：
  - `answered_ids`：只收 `m.role == Role::Tool` 行的 `tool_call_id`（`Internal` 元数据占位行不算
    已应答）。
  - `tool_error_by_id: HashMap<MessageId, bool>`：扫描 `Role::Tool` 行时
    `tool_error_by_id.insert(m.id, m.is_tool_error())`（保留 `tool_error` 元数据优先、`"Error: "`
    前缀兜底逻辑）。生成 `Item` 时在 `SessionMessage::Tool(tm)` 分支用
    `tool_error_by_id.get(&tm.id).copied().unwrap_or(false)`——`ToolMsg.id` 就是原 `Role::Tool`
    行的 `msg.id`，避开 `Internal` meta 覆盖 `Tool` meta、重复 `tool_call_id` 与孤儿 `Tool` 跳过
    导致的错位（不用 `tool_error_by_call` 与 `VecDeque`，也不读 `tm.meta["tool_error"]`）。
  - `meta_by_call: HashMap<String, HashMap<String, String>>`：**仅** `Role::Internal` 且
    `tool_call_id` 与 `metadata` 均为 `Some` 时执行
    `meta_by_call.insert(tid.clone(), meta.clone())`——后一条 `Internal` **整条 map 覆盖**前一条
    （与 `from_storage` 第 81 行 `tool_meta_index.insert` 一致），不收 `Role::Tool` 分支、不逐
    key 循环合并，只给 `pending_calls` 的 `meta` 用（`ToolMsg.meta` 自身仍由 `from_storage` 合并，
    不受此影响）。
  - `assistant_tool_calls: Vec<Vec<ToolCall>>`：按 `raw_msgs` 中 `Role::Assistant` 原始行顺序收集
    `m.tool_calls.clone().unwrap_or_default()`。
- 调 `SessionMessage::from_storage(raw)` 得到逻辑消息序列 `converted`（保序），按下标 `i` 赋
  `seq = i + 1` 生成 `Item`：
  - 遍历 `converted` 前 `let mut assistant_calls = assistant_tool_calls.into_iter();`，在每个
    `Assistant` 分支用 `let calls = assistant_calls.next().unwrap_or_default();` **顺序消费**
    （删 `a_idx` 与 `.get(a_idx).cloned()`）。对齐依据：`from_storage` 对 `Role::Assistant`
    严格 1:1 按序产出（`System`/`Internal` 丢弃、`User` 1:1、孤儿 `Tool` 跳过），故第 `k` 个
    assistant `Item` 恰好对应第 `k` 个原始 `Assistant` 行的 `tool_calls`。
  - `seq`（`1..=total` 连续）、`msg: SessionMessage`、`is_error`（tool 项按上述 `tm.id` 查
    `tool_error_by_id`，其余 false）。
  - `pending_calls`：对当前 assistant 的 `calls`，挑出 `call.id` 不在 `answered_ids` 中的调用，
    每项 `{call_id, name, args, meta}`（`meta` 仅对过滤后幸存的 pending 项做
    `meta_by_call.get(&c.id).cloned()` 或等价默认值，如 `subagent_session_id`）。挂在所属
    assistant item 下，不额外占 `seq`。
- `Transcript` 汇总：`items`（`total == items.len()`，各 `item.seq == index + 1`）、`unparsed_count`、
  `jsonl_bytes`。
- `Item` 扁平字段：`seq`、`kind`（`MsgKind`：`user|steer|interrupted|assistant|tool`）、`ts`、
  `text`、`thinking`、`tool_name`、`tool_args`、`tool_result`、`tool_call_id`、`is_error`、
  `pending: Vec<PendingCall>`（每项 `{call_id, name, args, meta: HashMap<String, String>}`）。
  - `text`：`kind != tool` 时为 text 块拼接（图片块用 `asset_path` 解析为路径 `[image: <路径>]`
    或 `(inline base64 image)` 占位）；`kind == tool` 时 `text` 恒为 `""`（结果在 `tool_result`）。
  - `thinking`：assistant 的多个 thinking 块用 `"\n"` 连接（过滤 `ContentBlock` thinking 块收集
    后 `.join("\n")`，如 `"foo"`/`"bar"` 输出 `foo\nbar` 而非 `foobar`，`--grep foobar` 不命中）。
  - **永不输出 base64 图片数据或 `signature` 字段**。
- **统一匹配入口** `Item::first_match_field(needle_lower, include_thinking, include_tools) -> Option<&str>`：
  只查 `cat` 文本模式实际渲染且未做改变匹配子串替换的字段，按原优先级顺序**短路判断**直接返回
  第一个命中字段引用（删除每 item 的 `Vec<&str>` 分配，字段优先级与 snippet 逻辑逐字不变）：
  1. `text`（非空）；
  2. `thinking`（`include_thinking` 且非空）；
  3. `kind == tool && include_tools` 时的 `tool_name`、`tool_args`、`tool_result`；
  4. `include_tools` 时 `pending` 各项的 `name`、`args`、`meta["subagent_session_id"]`（若存在）。
  不查 `call_id` 与 `parent_tool_id`/`subagent_description` 等其他 `meta` 键（文本不渲染它们，
  避免命中后文本回读看不到匹配子串）。每个字段只查前 64 KiB（`MATCH_FIELD_LIMIT`）。
- `is_case_invariant(s: &str) -> bool`：非空且每个字符 `c` 满足 `c.to_lowercase()` 与
  `c.to_uppercase()` 序列都恰好等于单字符 `[c]`（用 `eq` 迭代器比较避免每字符分配 String）。
  CJK/数字/常见标点/emoji 为 `true`；`'k'`、`'K'`、`'ſ'`、`'ß'`、`'ς'`、`'İ'` 均为 `false`。
- 大小写折叠 `fold_lower` 与查找 `find_ci_span`：查询与文本都用逐字符 `char::to_lowercase`
  无上下文折叠（避免 `str::to_lowercase` 的希腊末位 sigma 上下文规则与逐字符源折叠不一致）。
  `find_ci_span` ASCII 走字节快路径；当 `needle_lower` 满足 `is_case_invariant` 时直接
  `prefix.find(needle_lower).map(|p| (p, p + needle_lower.len()))` 返回（零分配）；其余非 ASCII
  建 `lower` 时记录每个源字符在 `lower` 的起始字节偏移与源字节起止表，只有匹配起点与终点都精确
  落在源字符边界上才返回 `(src_start, src_end)`，否则前进到下一个 `lower` 字符边界继续找——
  保证不产生零宽区间（如 `"İ"` 不匹配 `"i"`，与 `rg -iF` 一致），且不产生半个字符展开区间。
  片段函数 `snippet_around`/`snippet_for_field` 压平空白后取命中点前后各 N 字符（needle 含连续
  空白压平后失配则退回原字段片段）。

## `yomi session list` 设计

签名：

```
yomi session list [QUERY] [-d <DIR>] [--origin <ORIGIN>]... [--parent <ID>]
                  [--sort <active|created|updated>] [--limit <N>] [--offset <N>]
                  [--format <text|json>]
```

- 参数与默认值：
  - `[QUERY]`：可选位置参数，字面标题子串过滤（`title_like` 不 trim，英文 ASCII 不区分大小写，
    `%`/`_`/`\` 转义；`" foo "` 按含空格子串匹配），纯空白用 `value_parser = non_blank` 拒绝（exit 2），
    默认 `None` 不过滤。
  - `-d/--dir`：按 `dir_match_variants`（非空原 `components` 串 + `lexical_abs` 绝对路径串 +
    `dir`/`abs` canonicalize 成功串，去重非空；相对路径先 join cwd）`IN` 精确匹配 `working_dir`（下推 SQL）；
    目录已删除按规范化路径串匹配不报错；`-d ""` 由全局 `value_parser` 拒绝（exit 2）。
  - `--origin`：本地 `#[derive(clap::ValueEnum)] enum OriginArg { User, Channel, Cron, Ext, Subagent, All }`
    （`as_str` 返回小写名；`origins_query(&[OriginArg]) -> Option<Vec<SessionOrigin>>` 统一转换：
    空切片或含 `All` 返回 `None`，否则 `Some(去重前列表)`），可重复。`list` 默认（未传 `--origin`
    且未传 `--parent`）传 `origins = Some([User, Channel, Cron, Ext])`（排除子代理）；传了 `--origin`
    按 `origins_query` 结果传（含 `All` 时为 `None`）；只传 `--parent` 时 `origins = None`
    （全部 origin 按 `parent_id` 过滤）。`--origin all` 与其它 `--origin` 同传时按 `all` 处理（不限来源）。
    SQL 对 `subagent` 与 `sub_` 前缀的对称识别见 kernel 查询节（`--origin subagent` 含历史未回填行）。
  - `--parent <ID>`：映射 `parent_id`（`value_parser = non_blank`）；与 `--origin`/`--dir` 同传时
    SQL 条件取交集。
  - `--sort`：默认 `active`（`active_at` 降序），可选 `created`（`created_at` 降序）、`updated`
    （`updated_at` 降序）。`active_at` 取 JSONL 文件 mtime，文件不存在时回退 `updated_at` 并标
    `active_source="updated_at"`（正常为 `"mtime"`）。排序键相同时按 `session_id` 降序兜底。
  - `--limit` 默认 **30**（范围 `1..=1000` 写进 doc/`--help`），`--offset` 默认 **0**（`0..`）。
- 执行流程：只读 store 调 `query`（库打不开直接报错 exit 1；`query` 不保证返回顺序）取全量匹配
  元数据 → `std::fs::metadata` 取 JSONL mtime 与大小 → 内存按 `--sort` 键与 `session_id` 兜底排序
  → `--offset`/`--limit` 切片得候选页 `P`（`total_matched` 为切片前匹配总数）。
- 预算装入：文本与 JSON 输出均以最终构造函数 `build(mid)` 实测完整输出字节数（含表头/汇总行或
  JSON 信封），二分取能放进 `LIST_SEARCH_BUDGET`（**14,000 字节**）的最长连续前缀 `best`。单条
  放不下则不进前缀（回退 `best` 前缀），并在汇总行或 JSON 信封置 `truncated_by_budget=true`，
  **不做二次 4,000B 截断**。单项安全上限：文本行各列定长截断（单条表格行 ≤300B），JSON 的
  `title`/`working_dir`/`model_key` 各限 2,000 原始字节；超预算回退 `build(0)` 时由 `filter_desc`
  限长保证 `build(0).len() <= 14_000`（`debug_assert!` 恒成立）。
- 文本输出：表格列为 `SESSION ID`、`ACTIVE`（本地 `MM-DD HH:MM`）、`ORIGIN`、
  `SIZE`（JSONL 大小如 `18K`/`1.2M`，无文件为 `-`）、`TITLE`（≤40 字符，先 `flatten_ws`
  剥离控制字符并压平空白）。`message_count` 生产环境从不维护（恒 0），故文本与 JSON 均不输出。
  `DIR`（home 缩写为 `~`，超长保留尾部目录段，≤40 字符）。表后固定一行汇总：
  `summary showing=<a>..<b> total_matched=<N> returned=<k> sort=<sort> truncated_by_budget=<bool>`；
  `total_matched == 0` 时打印 `No sessions matched (<filter_desc>).` 与汇总行；`total_matched > 0` 但当前页
  为空（如 `--offset` 越过末尾）时打印 `No sessions shown (offset=<offset>, total_matched=<N>).` 与汇总行。
- `--format json`：
  `{"total_matched":N,"offset":0,"limit":30,"returned":k,"truncated_by_budget":false,"sessions":[...]}`，
  元素字段为 `session_id`、`title`（≤2,000 原始字节）、`origin`、`parent_id`、`working_dir`
  （≤2,000 原始字节）、`model_key`（≤2,000 原始字节）、`created_at`、`updated_at`、`active_at`、
  `active_source`、`jsonl_bytes`（无文件为 `null`）。
- 过滤器说明与 `flatten_ws`：`flatten_ws`/`head_chars` 上移到 `session/mod.rs` 为 `pub(crate)`
  供 `list`/`search` 共用（消除 `search -> list` 横向依赖）。`describe_filters` 中 `dir`/`parent`/
  `query` 预览经 `flatten_ws` 后分别限 120/120/60 字符，`origin` 先去重再 join 并同样限长（如
  120 字符），整体返回值再经 `head_chars` 限长（如 400 字符，或等效字节上限确保余量充足）。
  `flatten_ws` 先剔除 `is_control() && !is_whitespace()` 的字符（含 ESC，防终端转义注入）再
  `split_whitespace` 连接。0 行文本输出带 `filter_desc` 仍保证 `build(0)` ≤14,000B。

## `yomi session search` 设计

签名：

```
yomi session search <QUERY> [-s <ID>] [-d <DIR>] [--origin <ORIGIN>]... [--parent <ID>]
                     [--include-self] [--limit <N>] [--snippets <K>] [--verbose] [--format <text|json>]
```

- 查询与参数校验：`<QUERY>` 用 `value_parser = non_blank` 拒绝纯空白（exit 2，原值不 trim）；`-s`
  位置/选项值加 `value_parser`（非空且不含 `char::is_control()`，exit 2），与 `--origin`/`--parent`
  经 clap `conflicts_with_all` 互斥（exit 2）；`--limit` 范围 `1..=100`（默认 10）、`--snippets`
  范围 `1..=50`（默认 3）写进 doc 与 `--help`；`--parent` 参数 `non_blank`。
- 元数据加载、`need_meta` 与失败规则（`open_read_only_session_store` 只开一次，保留 `open_err`）：
  - `need_meta` 定义为 `dir_variants.is_some() || has_origin_filter || args.parent.is_some()`，其中
    `has_origin_filter = !args.origin.is_empty() && !args.origin.contains(&OriginArg::All)`（`--origin`
    含 `all` 时 `origins_query` 也返回 `None` 不限来源，两者一致；混传 `--origin all --origin user`
    同样视为不限来源）。`need_meta` 时先检查 `ro_store` 可用（`None` 即报错 exit 1 并附 `open_err`
    底层原因，`-s` 模式也在 `ensure_session_exists` 前先做此检查）；**仅当
    `args.session.is_none()`** 才执行 `store.query(&q)`（`SessionQuery` 带 `working_dir`/
    `origins`/`parent_id` 条件）填 `filtered_ids` 与批量 `meta_map`，`query` 失败同样报错 exit 1
    并附底层原因（无法执行过滤时不退化为「0 命中」误导调用者）。
  - 非 `need_meta` 且无 `-s`（含只给 `--origin all` 或全默认）时：`ro_store` 可用才 best-effort
    调 `store.query(&SessionQuery::default())`（全量含 `sub_`、无 1,000 条上限，不保证顺序但此处
    只建 `session_id -> SessionInfo` 映射）填 `meta_map` 供标题/`origin` 展示；库打不开或查询失败
    降级 `meta_map` 为空（`title` 输出 `null`、`origin` 输出 `"unknown"`），继续按 JSONL 文件搜索。
  - 单给 `--origin all`（解析为 `None`）不触发 `need_meta`，不要求库可读；但若与 `-d` 或非空
    `--parent` 同给，仍按上述 `need_meta` 规则要求库可读。
- 当前会话自排除与候选文件集合（`K = candidate_logs.len()` 为排除自身后、预筛前的候选日志文件数）：
  - 自排除：`run` 读取环境变量 `YOMI_SESSION_ID`（`kernel::utils::env::YOMI_SESSION_ID`）传给
    `run_with_env` 并以 `.ok().filter(|s| !s.trim().is_empty())` 得到 `self_id`（空串或全空白不算）；
    当未显式给 `-s`、未传 `--include-self` 且 `self_id` 为 `Some` 时，在候选路径上按文件名 stem
    剔除当前会话文件（`candidate_logs` 计数与扫描集合均基于剔除后的列表）。显式 `-s` 指定当前会话
    或 `--include-self` 时保留。纯函数测试入口 `run_with`（`#[cfg(test)]`）恒传 `self_id = None`。
  - `-s <ID>` 给定时：走 `ensure_session_exists`（复用同一 `ro_store` 与 `open_err`）并用其返回的
    `info` 核对 `-d` 与填元数据，不再额外 `store.query` 或 `meta_map.entry(...).or_insert` 往返：
    `dir_variants`（给了 `-d`）存在且 `info.as_ref().and_then(|i| i.working_dir.as_deref())` 为
    `Some(meta_wd)` 且 `meta_wd` 非空、不在 `dir_match_variants` 中时，报 clap `InvalidValue` exit 2。
    孤儿 JSONL（`info` 为 `None`）或 `working_dir` 为 `None`/空串时跳过 `-d` 一致性核对；仅当
    `info` 为 `Some(i)` 时把 `i` 插入 `meta_map`（供命中展示 `title`/`origin`）。候选文件为该会话
    的 JSONL 文件（存在 1 个，否则 0 个——「库有记录但无 JSONL」按 0 命中输出 `candidate_logs=0`
    并 exit 0；会话不存在已在 `ensure_session_exists` exit 1）。
  - `need_meta` 且未给 `-s` 时：候选文件 = `filtered_ids` 中对应且存在的 JSONL 文件集合。
  - 非 `need_meta` 且未给 `-s` 时：候选文件 = `sessions/` 下非递归 `read_dir` 中 `p.is_file()`
    （跟随符号链接）的全部 `*.jsonl`（含未入库孤儿文件、`sub_` 文件、隐藏 `.jsonl` 与符号链接
    `.jsonl`，不递归进 `file_states/` 等子目录）。
- 匹配方式（**保证命中内容可在 `cat` 中复现**）：
  - `exact_caseless` 判定：`query_has_no_json_escape(&args.query) && is_case_invariant(&args.query)`
    （`query_has_no_json_escape` 指不含 `"`、`\`、`/`、`< 0x20` 控制字符；排除 `/` 是因为 RFC 8259
    允许 `\/` solidus 转义使原始字节不含连续 `/`）。中文、数字、常见标点、emoji 等通常满足
    `exact_caseless`；`K`/`ſ`/`ς`/`İ`/`ß` 或 ASCII 字母不满足 `is_case_invariant`。
  - 预筛（两层，均保证不漏真实命中）：
    - `rg` 预筛 `rg_prefilter`：当 `candidate_logs > 64`、未指定 `-s` 且满足
      `（query.is_ascii() && query_has_no_json_escape(query)）|| exact_caseless` 时启用（中文等
      `exact_caseless` 查询也走 `rg`；`K`/`ſ`/`ς`/`İ` 等非 ASCII 且非 `is_case_invariant` 查询不走
      `rg`，直接全量候选保守扫描）。两次 `rg` 统一带基础参数
      `rg -l --null -a --no-config --no-messages --max-depth 1 --hidden --no-ignore --follow --glob '*.jsonl'`
      （`-a` 防 NUL 字节触发二进制跳过；`--no-config` 忽略 `RIPGREP_CONFIG_PATH`；
      `--max-depth 1 --hidden --no-ignore --follow` 与非递归 `read_dir` + `is_file()` 跟随符号链接的
      候选集合对齐：不扫 `sessions/file_states/*.jsonl` 等同名子目录文件、不漏隐藏或符号链接
      `.jsonl`、不受 ignore 规则影响）。沿用现有 `-e`/`--` 防 pattern 前导 `-` 误解析的传参方式：
      - 常规 ASCII 分支（非 `exact_caseless`）：① `-F -i` 查 `query`；② `-F`（不带 `-i`）查字面
        两字节 `\u`，两者取并集（并集覆盖 `\/` 之外的 `\u003c` 等 `\uXXXX` 转义）。
      - `exact_caseless` 分支：① **不带 `-i`** 的 `-F` 精确查 `query`（UTF-8 字节）；② `-F`（不带
        `-i`）查字面 `\u`，两者取并集。
      结果按 `--null` 的 `\0` 分隔解析 basename（文件名含空格/换行也不拆错）；任一 `rg` spawn 失败
      或退出码非 0/1 返回 `None` 回退全量扫描。
    - 字节预检 `raw_may_contain(raw: &[u8], query, needle_lower)`（读 `std::fs::read` 字节）：
      - 当 `query_has_no_json_escape(query) && is_case_invariant(query)`（即 `exact_caseless`）时：
        `raw` 含精确 `query.as_bytes()` 子串或含 `\u` 子串返回 `true`，**两者都不含直接返回 `false`**
        （不再落第⑤条非 ASCII 保守 `true`，可直接排除不含精确子串与 `\u` 的文件）。
      - 其它查询保持保守规则：① 查询含 JSON 转义字符 → `true`；② `raw` 含 `query.as_bytes()` 子串
        → `true`；③ `raw` 含 `\u` 子串 → `true`；④ `raw.is_ascii()` 且 `needle_lower` 为 ASCII → 按
        ASCII 大小写不敏感子串判定；⑤ 其余（`raw` 含非 ASCII 字节）→ `true`，交给解析后的
        `first_match_field` 权威判定（覆盖 `K`→`k`、希腊 sigma 折叠、`\uXXXX` 等全部边界）。
  - 文件读取与解析错误：非 `-s` 批量读取 `std::fs::read` 出错时，`ErrorKind::NotFound`（并发删除）
    `continue` 跳过，其余 IO 错误返回
    `SearchFail::Runtime(anyhow::Error::new(e).context(format!("failed to read {}", path.display())))`
    （exit 1，与 `cat`/`search -s` 一致，不再静默当 0 命中）；`-s` 单文件读取失败同样 exit 1。
    过 `raw_may_contain` 的文件调 `parse_bytes` 得 `Transcript`，按 `items` 的 `seq` 升序遍历，用
    `item.first_match_field(&needle_lower, args.verbose, true)` 判定（`needle_lower = fold_lower(query)`；
    `include_tools` 恒 `true` 即工具字段恒匹配；`thinking` 需 `args.verbose`；单字段只查前 64 KiB）。
  - 每个 item 只要任一字段命中即计 1 次命中（`matches` 累加，语义为命中消息条数而非子串出现次数），
    若当前已收集片段数 `< snippets` 则生成 1 条片段（取**第一个**命中字段的命中点前后各 60 字符），
    记录 `seq`、`kind`、`tool_name`（`kind == tool` 时为工具名，否则为 `None`/`null`）。片段不做跨
    item 去重、不需要再排序（本身即按 `seq` 升序产生前 K 条），处理完该文件即可释放其 `Transcript`。
- 排序与截取：把「`matches > 0` 的会话」收集为轻量摘要（`session_id`、`matches`、前 K 条片段、
  `active_at`），按 `active_at` 降序（并列按 `session_id` 降序）排序后截取前 `--limit`
  （默认 10，范围 `1..=100`）个会话。会话的 `title`/`origin` 从 `meta_map` 查（查不到时
  `title=null`、`origin="unknown"`）。`--snippets` 默认 3（范围 `1..=50`）。
- 预算装入与输出（总输出封顶 **14,000 字节**）：按会话顺序以最终构造函数 `build(mid)` 实测完整
  字节数二分取能放进 14,000B 的最长连续完整会话块前缀（一个标题行 + 其片段行，或 JSON 中一个完整
  会话元素字符串）；放不下的会话块不进前缀并在 `summary`/JSON 信封标 `truncated_by_budget=true`，
  JSON 始终完整闭合（`--snippets` 上限 50，默认参数远低于上限）。
- 文本格式：
  ```
  sess_01MA9...  active 12-20 21:23  origin=user  matches=42 (showing 3)  title="..."
    #42  [tool shell]  …前面的命令 … calc_add … {"a":1234,"b":5678} …
  ...
  summary candidate_logs=<K> matched_sessions=<T> returned_sessions=<X> truncated_by_budget=<bool>
  yomi session cat --around <首个返回片段seq> --context 3 --tools [--verbose] [--grep=<query>] -- <首个返回会话的session_id>
  ```
  - `build_search_next_cmd(session_id, seq, verbose, query) -> Option<String>`：若 `session_id` 含
    控制字符返回 `None`；否则精确拼接为
    `yomi session cat --around {seq} --context 3 --tools` +（`verbose` 时 ` --verbose`）+
    （`grep_flag_arg(query)` 为 `Some(g)` 时 ` --grep={g}`）+ ` -- {shell_arg(session_id)}`。
    `search` 文本输出在 `returned > 0` 且返回 `Some(cmd)` 时把该命令放最后一行（纯命令、无 `next:`
    前缀或行尾注释）；返回 `None` 时不追加命令行（最后一行保持 `summary ...`）。
  - 末行恒带 `--tools`，`--verbose` 在原 `search` 带 `--verbose` 时附带；`--grep=<g>` 为附着形式
    （`g` 由 `grep_flag_arg` 生成并经 `shell_arg` 安全转义：安全 token 原样输出，其余单引号包裹、
    内部单引号替换为 `'\''`，故 `$()`、反引号在单引号内不被 shell 展开，shell 解析后完整还原为原参数值；
    查询词 `--line` 这类前导 `-` 字符串经 `/bin/sh` 与 clap 解析后仍完整进入 `--grep` 值，
    配合 `truncate_field` 居中截断保证长字段命中点可见）。`grep_flag_arg` 超长/控制字符截短规则见
    「可复制的 `next` 命令行约定」（>200B 或含控制字符取 ≤80B 非控制前缀，前缀空白则不带 `--grep`）。
    末行只回读首个返回会话的首片段，`sessions.md` 提示其他会话/片段按 `#seq` 自行 `cat --around`。
    未输出返回会话（`returned == 0`）时不输出命令行（末行保持 `summary`）：0 命中打
    `No matches for "<q_preview>" (candidate_logs=<K>).` 后接 `summary ... returned_sessions=0`；
    `matched_sessions > 0` 但全被预算挡下时打 `Matched sessions exist but none fit budget (...)`
    后接 `summary ... returned_sessions=0`，均 exit 0。
  - 文本每会话块：`head_line` 为 `<safe_id(sid)>  active <本地MM-DD HH:MM>  origin=<origin>  matches=<M> (showing <m>)  title=<title_disp:?>`（`safe_id` 去控制字符取前 64 字符，`title_disp` 取 `flatten_ws` 后 60 字符），
    片段行 `  #<seq>  [<tag>]  <snippet>`（`<tag>` 为 `tool <name前40字符>`/`tool`/`<kind>`）；单会话块上限
    `PER_SESSION_BLOCK_CAP = 12_000` 字节（`fit_single` 二分该会话片段条数 `m`，`best_m < h.snippets.len()`
    记 `snips_truncated = true`）。`search` 整体 `truncated_by_budget`（JSON 信封、文本 `summary`）条件为
    `k < hits.len() || hits[..k].iter().any(|h| h.snips_truncated)`（含单会话片段数被砍的情况）。
    `title` 在 JSON 中经 `truncate_field(t, 1000, None)` 截断，`active_at` 取 JSONL `mtime` 回退库 `updated_at`
    再回退 UNIX_EPOCH，按 `active_at` 降序、同值按 `session_id` 降序排序；元数据 `meta_map` 仅按
    `session_id` 建索引，库 `query` 不带 `ORDER BY` 不影响映射或排序结果。
- `--format json`：
  `{"query":"...","candidate_logs":K,"matched_sessions":T,"returned_sessions":X,"truncated_by_budget":false,"sessions":[{"session_id":"...","title":"...","origin":"...","active_at":"...Z","matches":M,"snippets":[{"seq":42,"kind":"tool","tool_name":"shell","snippet":"..."}]}]}`。

## `yomi session cat` 设计

签名：

```
yomi session cat [SESSION_ID] [-d <DIR>] [--tools] [--verbose]
                 [--tail <N> | --from <SEQ> [--to <SEQ>] | --around <SEQ>]
                 [--context <K>] [--role <KIND>]... [--grep <TEXT>]
                 [--max-bytes <B>] [--item-bytes <B>]
                 [--format <text|json|jsonl>]
```

### 参数与窗口规则

- `[SESSION_ID]`：位置参数，`value_parser` 要求非空且不含 `char::is_control()`（exit 2），省略时
  按统一 `resolve_session_id`（尊重 `-d`）解析。
- 范围参数（clap `ArgGroup::new("range").args(["tail", "from", "around"])` 互斥，多个同传 exit 2）：
  - 默认（不传范围参数）：等价 `--tail 30`。
  - `--tail N`：`N >= 1`（doc/`--help` 注明 `>= 1`），窗口下界 `total.saturating_sub(N).saturating_add(1).max(1)`，
    窗口 `seq ∈ [下界, total]`（`total == 0` 或 `N` 正常夹紧；`N > total` 时取全部 `1..=total`）。
  - `--from F [--to T]`：`F >= 1`；`--to` 声明 `requires = "from"`（`T >= 1`）；`T` 未给时取 `total`；
    运行时校验 `F <= T`（违反则 `clap::Error::raw(ErrorKind::InvalidValue, ...)` exit 2）；
    `F > total` 为空窗口；否则窗口 `seq ∈ [F, min(T, total)]`。
  - `--around S [--context K]`：`S >= 1`；`--context` 声明 `requires = "around"`，默认 3、
    值范围 `0..`；窗口 `seq ∈ [S.saturating_sub(K).max(1), S.saturating_add(K).min(total)]`；
    `S > total` 时为空窗口（即使 `S-K <= total` 也返回空窗口，`window_bounds` 先判 `seq > total`）。
- 种类过滤 `--role <KIND>`：可重复，`KIND` 为 clap `ValueEnum`：`user|steer|interrupted|assistant|tool`。
  - 传了 `--role`：严格按 `--role` 集合（`--role tool` 不需要再加 `--tools`）。
  - 未传 `--role`：默认集合 `{user, steer, interrupted, assistant}`，传了 `--tools` 时加入 `tool`。
  - `opts.include_tools_fields()` 表示最终选中种类集合包含 `tool`（`--tools` 或 `--role` 含 `tool`）：
    为真时纳入工具字段渲染与 `pending` 渲染/匹配。`pending` 仅当所属 assistant item 被选中且
    `include_tools_fields()` 为真时纳入（不单独占 `seq`）；`thinking` 仅 `--verbose` 时纳入。
- `--grep <TEXT>`：`value_parser = non_blank` 拒绝纯空白（exit 2）。用与 `search` 相同的
  `first_match_field`（口径 `include_thinking = opts.verbose`、`include_tools =
  opts.include_tools_fields()`，单字段前 64 KiB），保证文本模式能复现匹配。`--role` 在渲染前
  去重（保持首次出现顺序，最多 5 个值防止撑爆 header 与命令行）。
- 执行顺序固定：**按 `seq` 圈定窗口 → 种类过滤 → `--grep` 过滤得候选列表 `C`**
  （`matched = C.len()`，各项索引 `0..C.len()`，对应 `seq` 严格升序）→ 预算装配。试装顺序只决定
  装入先后，最终输出始终按 `seq` 升序；窗口与 `1..=total` 无交集（含 `total == 0`）或过滤后无
  候选时 `matched = 0 shown = 0`，exit 0。

### 字段上限与截断算法

所有字节数为 UTF-8 字节数；切片用 `kernel::utils::strs::floor_char_boundary` 保证字符边界安全
（不改 `kernel::utils::strs` 现有函数）。

- `--max-bytes <B>`：默认 **12,000**；`value_parser` 允许 `0`（不限总预算）或 `>= 2000`
  （其余 exit 2），help 写明超外层上限会告警但不写死阈值数值（阈值随配置）。`B > 0` 时严格保证最终完整输出 `out.len() <= B`。
- `--item-bytes <I>`：单条 `text`/`result` 的基准字节上限，默认 **2,000**；`value_parser` 允许
  `0`（基准不做单条字段截断）或 `>= 100`（其余 exit 2）。help 写
  `Text/result cap (0 = no per-item cut, else >=100); args=min(I,500), thinking=min(I/2,800)`。
  **注意**：`I = 0` 只解除基准单条字段上限，不等于不受 `--max-bytes` 总预算二次缩放；只有
  `--item-bytes 0 --max-bytes 0` 同给才既无基准字段截断也无预算二次缩放。
- `FieldCaps` 结构共 8 个 `usize` 字段：
  `text, args, thinking, name, meta_val, meta_key, meta_max, pending_max`。
  - `for_item(item, I)` 在 `I > 0` 时的基准值：`text = I`（`text` 与 `tool_result` 共用）、
    `args = min(I, 500)`（工具 `args` 与 pending 每项 `args` 共用）、`thinking = min(I/2, 800)`、
    `name = min(I, 200)`（供 `tool_name`/`call_id`/pending `name` 三类共用）、`meta_val = 200`、
    `meta_key = 100`、`meta_max = 8`、`pending_max = item.pending.len()`。
  - `for_item(item, I)` 在 `I == 0` 时（真正不限单条字段，基准 `item_cut` 恒 `false`）各上限取
    该 item 对应实际最大字节数/条数（`max` 含 0 下界，配合 `truncate_field` 首行判空不截断）：
    - `text = max(item.text.len(), tool_result.len())`；
    - `args = max(tool_args.len(), max pending args.len())`；
    - `thinking = item.thinking.len()`；
    - `name = max(tool_name.len(), tool_call_id.len(), max pending name.len())`（三者各自不再被
      `caps.text` 或常量 200 误压）；
    - `meta_val` = 所有 pending `meta` 值的最大字节长度（无 meta 则 0）；
    - `meta_key` = 所有 pending `meta` 键的最大字节长度（无 meta 则 0）；
    - `meta_max` = 单条 item 各 pending 调用 `meta` 键数的最大值（无 pending 则 0）；
    - `pending_max = item.pending.len()`。
  - `scale(num)`（`num ∈ 0..=1024`）：`text`/`args`/`thinking`/`name`/`meta_val`/`meta_key` 按
    `v * num / 1024` 等比缩放（可用 `u128` 或 `saturating_mul` 防溢出）；**`pending_max` 与
    `meta_max` 不缩放**（保持 `self.pending_max` 与 `self.meta_max`，避免紧预算下 pending 条数
    或 meta 键数立刻归 0）。`num <= 1024` 保证各字节上限对 `num` 单调不减。
- 单字段截断函数 `truncate_field(s, cap, needle_lower: Option<&str>) -> (String, bool)`：
  - 不变量：`out.len() <= cap` 恒成立；当 `needle_lower` 非空且字段前 64 KiB 内命中 `[ms, me)`
    且 `cap >= me - ms` 时，`out` **必含完整原文命中子串** `&s[ms..me]`。
  - **首行先判 `s.len() <= cap` 原样返回 `(s.to_string(), false)`**（空串配 `cap == 0` 也在此返回，
    不判截断），再判 `cap == 0` 返回 `("", true)`（非空串被截空才 `cut = true`）。
    `max_marker = "...[+{s.len()}B]...".len()`。
  - grep 分支：`cap < mlen` 返回命中点起 `cap` 字节安全前缀；`cap > 2*max_marker` 且
    `cb = cap - 2*max_marker >= mlen` 时，用 `window_around` 在 `cb` 内围绕命中开窗并加两侧
    `...[+NB]...` 标记（每侧标记 ≤ `max_marker`，总长 ≤ `2*max_marker + cb = cap`）；其余
    `cap >= mlen` 情形直接 `cb = cap` 开窗不加标记。`window_around(s, ms, me, cb)` 先保留
    `kb = min(cb, mlen)` 向下对齐的命中字节 `kept_end = ms + kb`，剩余 `room = cb - kb` 按 30%
    给命中点前、70% 给 `kept_end` 后（`floor`/`ceil` 字符边界夹紧到 `[0, ms]` 与 `[kept_end, len]`），
    数学上保证 `ws <= ms`、`we >= kept_end`、`we - ws <= cb`。
  - 非 grep 分支（或无命中）：头 60% + 尾 40%，中间插 `...[+NB]...`；`cap <= max_marker` 时
    纯头部 UTF-8 安全切片。
- `prepare_out` 内的字段截断与标记规则：
  - `tool_name`、`call_id`、pending `name` 统一按 `caps.name` 调 `truncate_field`（前两者与
    pending `name`/`args` 传 `grep_lower` 使长字段命中居中保留），截断分别记 `"tool_name"`、
    `"call_id"` 或计入 `tr_pending`（pending 名截断置 `tr_pending = true`）；工具 `args` 与
    pending `args` 按 `caps.args`；`text`/`tool_result` 按 `caps.text`；`thinking` 按 `caps.thinking`
    （仅 `--verbose` 渲染）。
  - `pending` 列表：当有 `grep_lower` 时先做稳定排序把含命中的调用排前（`sort_by_key` 稳定），
    再按 `pending_max` 取前若干项（因 `pending_max` 不随 `scale` 归 0，仅基准 `pending.len()`
    超上限时不发生——正常 `pending_max = pending.len()` 故仅调用方显式构造更小 `pending_max`
    时减项）。每项 `meta` 先放 `subagent_session_id`（优先保留），再按 key 排序补足到最多
    `caps.meta_max` 个键：键名用 `truncate_field(k, caps.meta_key, None)` 且**键被截置
    `tr_pending = true`**（不再丢弃 key 的 `cut` 标志），值用 `caps.meta_val` 截断
    （`subagent_session_id` 值传 `grep_lower`、其余值 `None`，值被截同样置 `tr_pending = true`）；
    `meta_out` 构建后若 `meta_out.len() < p.meta.len()`（键数超 `meta_max` 丢弃了剩余键）**也置
    `tr_pending = true`**（键数超限不再静默漏报）。`pending` 被减项也置 `tr_pending = true`。
  - `item_cut = !truncated.is_empty()`，其中 `tr_pending` 为真把 `"pending_calls"` 加入 `truncated`；
    全部截断标记名为 `text`/`thinking`/`tool_name`/`args`/`result`/`call_id`/`pending_calls`。
  - 文本渲染中 `pending` 行的 `name`/`args`/`subagent` 值不做换行替换等改动匹配子串的处理，
    保证 `first_match_field` 命中的子串原样出现在文本块里。
- 块渲染纯函数 `prepare_out(item, caps, opts, grep_lower) -> PreparedOut`（`#[derive(Clone)]`）：
  - `PreparedOut` 字段（单格式载荷，不再同时缓存三种格式字符串）：
    - `body: String`：按 `opts.format` 只生成一种可直接拼接的载荷——`Text` 为完整 section
      字符串（含 section 头、各字段正文、末尾空行；省略标记嵌在被截字段内，不另打 `truncated`
      文本行）；`Json` 为 `serde_json::to_string` 的完整 message JSON 对象串（不含数组括号与
      逗号）；`Jsonl` 为带 `\n` 的完整 `{"type":"message",...}\n` 行字符串（含外层字段名开销）。
    - `content_len: usize`：本条正文字段 `text`/`result`/`args`/`thinking` 截断后字节和（供汇总
      `content_bytes` 使用）。
    - `item_cut: bool`：本条字段截断标记（`!truncated.is_empty()`）。
    - `scaled_by_budget: bool`：`prepare_out` 内恒置 `false`，仅预算二分 `mid < 1024` 产生的缩放
      产物由装配层置 `true`。
    - `grep_kept: bool`：`grep_lower` 为 `None` 时恒 `true`；否则用 `find_ci_span` 检查渲染后字段
      （`text_out`、`thinking_out`、`is_tool` 时的 `tool_name_out`/`tool_args_out`/`tool_result_out`，
      以及保留 `pending_out` 中各项的 `name`/`args`/`meta["subagent_session_id"]`）任一仍含完整
      needle（字段集合与 `first_match_field` 一致，不含 `call_id` 与其它未渲染 meta 键）。
    - `has_content: bool`：`text_out`/`thinking_out`/`tool_args_out`/`tool_result_out` 任一非空，
      或任一保留 pending 的 `name`/`args` 非空（**`tool_name`/`call_id` 不算正文内容**）。

### 总预算装配（纯函数实测，无估算常数）

类型与纯函数签名（收敛参数个数，去掉 `#[allow(clippy::too_many_arguments)]`）：
- `Envelope { session_id: &'a str, header_sid: &'a str, title: Option<&'a str>, total: usize, unparsed_count: usize, jsonl_bytes: u64, wmeta: &'a WindowMeta }`
  （`title` 内部限 100 原始字节）。`session_id` 恒为原始会话 ID，供 `note`/`next` 命令、控制字符命令省略
  判断及 JSON/JSONL `session_id` 使用；`header_sid` 仅供 Text header 经 `safe_id` 展示（常规路径等于
  `session_id`，精简回退时为 `compact_sid`）。
- `compute_omitted_runs(chosen: &[Option<PreparedOut>], cands_seq: &[usize]) -> Vec<(usize, usize)>`：
  扫描 `chosen` 中连续的 `None` 段，返回各段首末候选在 `cands_seq` 中的真实 `seq` 区间
  `[(lo, hi), ...]`，支持任意 0～N 段（不假设只有 0～2 段），端点都是真实未装入候选的 `seq`。
- `build_output(opts, env: &Envelope, cands_seq: &[usize], chosen: &[Option<PreparedOut>],
  base_cut: &[bool], empty_note: Option<&str>, include_next: bool) -> String`（7 个参数，`cands_seq`
  保留传入；`chosen[i] = Some(p)` 表示候选 `i` 装入渲染块 `p`，`None` 表示未装入；`base_cut[i]`
  为候选 `i` 基准渲染的 `item_cut`）：
  - 已装入集合 `shown_list` 始终按 `cands_seq`（即 `seq`）升序，`shown = shown_list.len()`，
    `content_bytes` 取已装入块 `content_len` 之和（先算好再拼首行，无自引用），`omitted_ranges`
    由 `compute_omitted_runs(chosen, cands_seq)` 得出。
  - `truncated_by_budget`（JSON 信封、JSONL header 与 JSONL summary 共用）：
    `!omitted_ranges.is_empty() || chosen.iter().flatten().any(|p| p.scaled_by_budget)`——预算
    缩放截断即使未产生 `omitted` 也在 JSON/JSONL 如实标 `true`。JSON/JSONL **不输出**任何 `note`
    或 `warn` 文本行（字段截断见每项 `truncated` 数组）。
  - `text` 模式：首行 header 后按候选顺序拼接 `Some` 块的 `body`，并在相邻已装入块之间（或首块
    之前/末块之后）对应的 `None` 空隙插入 `[omitted seq <lo>..<hi> by max-bytes]\n`；随后按下文
    规则在 `end` 前输出 `note` 行、`end ...` 行与 `end` 后的纯命令行（`include_next` 控制）。
  - `json` 模式：把已装入项 `body` 用 `,` 连接嵌入完整信封字符串（信封数值字段先从 `chosen`
    与各 `content_len`/`omitted_ranges` 算出再一次性格式化），永远闭合合法。
  - `jsonl` 模式：header 行 + 各已装入块 `body`（自带换行）直接拼接 + summary 行，每行独立完整
    JSON。

装配算法（`render_cat_budgeted` 在 `assemble` 外只建一次不可变基准 `base_arena: Vec<PreparedOut>`
（按 `FieldCaps::for_item(item, opts.item_bytes)` 渲染，含基准 `item_cut`/`has_content`）与
`base_cut: Vec<bool>`（各项基准 `item_cut`），避免每次装配重复基准序列化；`assemble(sid, title,
include_next) -> Option<String>` 执行）：
1. `let mut chosen: Vec<Option<PreparedOut>> = base_arena.iter().cloned().map(Some).collect();`；
   若 `opts.max_bytes == 0` 直接返回 `Some(build_output(..., include_next))` 全量输出。
2. 构造 `attempts: Vec<(usize, usize)>`（元素为 `(下标 idx, side)`，只决定试装顺序，最终输出始终
   按 `C` 下标升序）：
   - `tail`（含默认）：下标从 `C.len()-1` 递减到 0（`side = 0`）。
   - `from`（`Range`）：下标从 `0` 递增到 `C.len()-1`（`side = 0`）。
   - `around`：锚点下标 `a`（`C` 中首个 `seq >= S` 的项，若都 `< S` 则取最后一项；`C` 为空直接走
     空结果早退），尝试顺序 `a`（`side = 0`）后按 `a-1, a+1, a-2, a+2, ...` 左右交替（左侧 `l`
     标 `side = 0`，右侧 `r` 标 `side = 1`，越界跳过）。
3. 定义闭包 `build_with`（调 `build_output(opts, &env, &cands_seq, chosen, &base_cut, Some("no item fits max-bytes"), include_next)`；
   `assemble` 只在 `matched > 0` 时调用，故 `shown == 0` 时原因恒为预算装不下）与缩放项保真闭包
   `keeps_budget_fidelity(idx: usize, p: &PreparedOut) -> bool`：
   `p.grep_kept && (p.has_content || !base_arena[idx].has_content)`。后两个条件是内容保真约束：预算缩放不能
   输出丢失 `--grep` 完整命中词的块（`grep_kept`，字段集合与候选匹配的 `first_match_field` 一致：正文、
   开启 `--verbose` 时的 thinking、工具 name/args/result、pending name/args/`subagent_session_id`，不含
   `call_id` 与其它未渲染 meta 键），也不能把基准有内容的非空消息缩成只剩标题的
   空头块计入 `shown`（基准本就无内容时即 `base_has_content` 为假才不要求 `has_content`）。
   预算缩放 trial 的装入判定为 `keeps_budget_fidelity(idx, &cand) && build_with(&chosen).len() <= opts.max_bytes`。
4. 试装循环维护 `blocked = [false, false]`，按 `attempts` 顺序处理 `(idx, side)`（`blocked[side]`
   为真直接跳过）：
   - 先把基准 `base_arena[idx].clone()` 放进 `chosen[idx]`，只测 `build_with(&chosen).len() <= opts.max_bytes`
     （基准块不做预算保真判定），满足则保留并 `continue` 下一项。
   - 不满足则 `chosen[idx] = None`（释放基准块）并记 `any_chosen = chosen.iter().any(Option::is_some)`，
     对 `mid ∈ [0, 1024]` 二分缩放因子，`sc = base_caps.scale(mid)`，每次 trial 直接调
     `prepare_out(cands[idx], sc, opts, grep_lower)`（设 `trial.scaled_by_budget = mid < 1024`）
     放进 `chosen[idx]` 覆盖上一次 trial（旧 trial 立即释放，不累积 arena），满足 `keeps_budget_fidelity`
     且总长在预算内时把
     `chosen[idx].take()` 移动保存到局部 `best: Option<PreparedOut>` 并令 `lo = mid + 1`，否则
     `hi = mid.saturating_sub(1)`（`mid == 0` 不满足时 `break`）。二分结束把 `best` 放回
     `chosen[idx]`（`None` 则保持 `None`）。
   - 二分后再对最终 `chosen[idx]` 做一次不变量兜底校验（`grep_kept` 与 `has_content ||
     !base_has_content`，防极小 cap 下 UTF-8 边界导致的轻微非单调），不满足则置 `None`。
   - 若最终 `chosen[idx]` 为 `None`：若 `!any_chosen` 则 `break` 结束装配（全 `None` 走 `shown=0`
     小输出）；否则 `blocked[side] = true`（`tail`/`from` 直接 `break`，`around` 关闭该侧继续
     另一侧）。
5. 最终再算一次 `final_out = build_with(&chosen)`，仅当 `final_out.len() <= opts.max_bytes` 时返回
   `Some(final_out)`，否则返回 `None`。
6. 外层先试常规信封 `assemble(session_id, title, true)`；返回 `None` 时改用精简信封参数
   `header_sid = compact_sid = &session_id[..floor_boundary(session_id, 40)]`、`title = None`、`include_next =
   false` 重跑装配；仍失败（`B >= 2000` 正常不会到这步）用全 `None` 的 `chosen` 调 `build_output`
   保底返回精简空槽位字符串。`compact_sid` 只缩短 Text header 展示，命令目标（`note`/`next`）与
   JSON/JSONL `session_id` 始终为原始 `session_id`。`--role` 去重后最多 5 个值，防止重复 `--role` 撑爆 header 与补读行。

外包络与补读性质说明：
- 由于保真兜底与方向阻塞，`chosen` 中 `None` 可出现在任意候选位置，`omitted_ranges` 由
  `compute_omitted_runs` 给出任意 0～N 段精确未装入候选 `seq` 区间（相邻候选间夹有被 `--grep`/
  `--role` 过滤掉的消息时，端点仍是未装入候选的真实 `seq`）。补读行数等于 `omitted_ranges.len()`，
  `full_flags = omitted_ranges.len() == 1`。
- 每个 `shown` 块都保留 `--grep` 完整命中词（若指定 `--grep`）且不丢基准非空内容；装不下的候选
  一律进入 `omitted` 区间并由对应补读命令取回，`shown` 只统计实际显示的非空/合规候选块数。

### 文本模式格式细节

- 首行（单行紧凑）：
  `session <safe_id(id)> total=<total> window=<标签> range=<a>..<b> matched=<m> shown=<k> content_bytes=<CB>`
  （`safe_id` 剔除控制字符并取前 64 字符，防孤儿文件名控制字符污染文本行；非默认的 `--tools`/
  `--verbose`/`--role`/`--grep` 以简短 `filter=...` 附在尾部，`--grep` 值最多显示前 40 字符；
  **首行末尾**在 `unparsed_count > 0` 时追加 ` unparsed=<n>`，否则不加，计入预算；空窗口
  `range=empty`、`matched=0 shown=0 content_bytes=0`）。
- section 头：
  - `## user #18 · 12-20 21:20:01`、`## assistant #19 · 12-20 21:20:03`（`steer`/`interrupted`
    用对应 `kind`；本地时间 `MM-DD HH:MM:SS`）。
  - 工具消息：`## tool shell #21 · 12-20 21:23:10 · err=false`，下接 `args: <...>` 与
    `result:\n<...>`。
  - assistant 段内的 `pending`（仅 `include_tools_fields()` 时渲染）接在该段正文后，每项一行
    `pending tool <name> (no result[, subagent=<subagent_session_id>]): <args>`。
- `note` 截断提示行（**仅文本格式**，`shown == 0` 时不输出）：
  - 当 `shown > 0` 时，在全部消息块与 `[omitted seq ...]` 标记之后、`end` 行**之前**按下列顺序
    输出最多两行，两行都在 `build_output` 内生成并计入 `max_bytes` 预算：
    1. `item_cut_seqs` = `chosen` 中 `Some(_)` 且 `base_cut[i] == true` 的候选 `seq`（按候选顺序，
       即基准 `--item-bytes` 已截断的已显示项）。非空时输出
       `note item-bytes cut seq {csv}; re-read one: {cmd}`。
    2. `budget_cut_seqs` = `chosen` 中 `Some(p)` 且 `p.scaled_by_budget && !base_cut[i]` 的候选
       `seq`（预算缩放截断且不含已在第 1 行列出的基准截断项，避免同一 seq 重复出现）。非空时输出
       `note budget cut seq {csv}; re-read one: {cmd}`。
  - `{csv}` = 本行 seq 列表前 8 个 `seq` 用 `,`（无空格）相连，若 `len > 8` 再追加 `,+{len-8}`。
  - `{cmd}` 精确拼接为：
    `yomi session cat --around {首个seq} --context 0` +（`opts.include_tools_fields()` 时
    ` --tools`）+（`opts.verbose` 时 ` --verbose`）+ ` --item-bytes 0 --max-bytes 0 -- {shell_arg(session_id)}`
    （`{首个seq}` 取本行 `{csv}` 列表的第一个 seq）。
    - 可完整重读且不循环的依据：窗口 `--around <seq> --context 0` 恰好只含该 `seq`，该条本就在
      过滤后候选 `C` 中故种类过滤必通过；条件 `--tools`/`--verbose` 保证被截的工具 result/args、
      pending 或 thinking 在补读中渲染；`--item-bytes 0` 使基准字段零截断（`base_cut` 恒 false），
      `--max-bytes 0` 关闭总预算二次缩放，因此重放同一命令不会再出现该 seq 的截断提示。
    - 当 `opts.item_bytes == 0` 时基准 `item_cut` 恒 `false`，绝不出现 `item-bytes cut`（预算紧时
      只可能出现 `budget cut`）。
  - 若 `session_id` 含控制字符：两行 note 均不生成补读命令，行尾以 ` (command omitted)` 结尾
    （即 `note item-bytes cut seq {csv} (command omitted)`，省略 `; re-read one: ...`）。
  - `Json`/`Jsonl` 不输出 `note` 文本行；每项字段截断由 JSON `truncated` 数组表达，预算缩放/省略
    由 `truncated_by_budget` 表达。`shown == 0` 时走早退分支，不输出 `note` 或 `next` 命令。
- 尾行 `end` 与补读命令行（`next` 行，均仅文本格式）：
  - `omitted_ranges` 为空（`B == 0` 或全部候选均装入）：最后一行是
    `end shown=<k> matched=<m>`，无补读命令行（也无 `omitted=`）。
  - `omitted_ranges` 非空（0～N 段）：先写
    `end shown=<k> matched=<m> omitted=<lo>..<hi>,<lo2>..<hi2>`（多段用 `,` 无空格连接），随后当
    `include_next && session_id 不含控制字符` 时按段顺序每段输出一行 `build_next_cmd(...)` 纯命令
    （最后 N 行各一条，行首 `yomi session cat`，无 `next:` 前缀与行尾注释）；若 `include_next` 为
    假或 `session_id` 含控制字符则不输出任何 `next` 行，最后一行保持 `end ...`。
  - `build_next_cmd(session_id, lo, hi, opts, full_flags) -> String` 精确拼接（flags 在前、`--` 与
    会话 ID 在最后，`full_flags = omitted_ranges.len() == 1`）：
    `yomi session cat --from {lo} --to {hi}` +（`opts.include_tools_fields()` 时 ` --tools`）+
    （`full_flags` 为真时按序追加：` --verbose`（若 `opts.verbose`）、各 ` --role {r}`（原去重后
    `--role`）、` --grep={g}`（若 `grep_flag_arg(opts.grep)` 为 `Some(g)`）、` --max-bytes {B}`
    （若 `B != 12000`）、` --item-bytes {I}`（若 `I != 2000`））+ ` -- {shell_arg(session_id)}`。
    不带原范围参数与 `--context`。
  - 补读集合与过滤重放边界（`sessions.md` 同步简洁说明）：
    - 省略段 `[lo, hi]` 对应的候选槽位在 `chosen` 中全为 `None`（已显示项都占据 `Some` 槽位），
      所以补读**只针对区间内未显示候选，不会重复已显示项**。
    - 1 段省略且 `--grep` 未被 `grep_flag_arg` 截短时（`full_flags = true` 完整重放过滤条件），
      返回项属于未装入候选（省略集的子集，与已显示集不交）。
    - 两种情况可能**多带 `[lo, hi]` 内原被过滤排除的项**（方向安全，只是变宽）：① `--grep` 超
      200B 或含控制字符被 `grep_flag_arg` 截成 ≤80B 前缀（或全空白前缀不带 `--grep`），前缀匹配
      比原查询宽；② 多段省略（`full_flags = false`）精简命令只带 `--from/--to` 与 `--tools`，
      不带 `--grep`/`--role`/`--verbose`。文档不得写「补读严格等于省略集」。
- 外层 shell 截断首行警告（`render_cat` 包装层，`render_cat_budgeted` 做内层装配）：
  - 外层上限不单独设常量：`cat::run` 复用一次 `load_config` 得到的 `Config` 同时取 `data_dir` 与
    `config.agent.max_tool_output_length`（含 `YOMI_MAX_TOOL_OUTPUT_LENGTH` 环境变量覆盖），作为
    `outer_limit` 传给 `cat::run_with` 与 `render_cat`。默认值来自单一常量
    `kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH = 30_000`（`AgentConfig`/`ToolContext` 默认均引用它）。
  - `outer_cap_warn(outer_limit)` 动态生成
    `"warn output exceeds {outer_limit}B outer shell limit; narrow --from/--to or --grep, or redirect to file\n"`
    （不断言外层已砍中间，只陈述超阈值事实；文案不含硬编码数值）。
  - 仅当 `OutFormat::Text` 且 `unbounded = raw_opts.max_bytes == 0 || raw_opts.max_bytes > outer_limit`
    时进入外层检查：先跑一次内层装配，首轮结果 `first.len() <= outer_limit` 直接返回**不加前缀**；
    仅当 `first.len() > outer_limit` 时加 warn 前缀。
  - `max_bytes == 0` 直接拼接前缀；`max_bytes > outer_limit` 时用
    `max_bytes.saturating_sub(warn.len())` 作为内层预算重算再拼前缀，保证总长度仍
    `<= max_bytes`。`OutFormat::Json`/`Jsonl` 一律不加此前缀。默认预算 12,000 路径只装配一次、
    零额外开销。
- 空结果早退（窗口为空或过滤后 `matched == 0`，或预算连单条最小渲染都装不下导致 `shown == 0`）：首行照常打印
  （含 `unparsed` 后缀若有），正文一行 `(no messages: <empty_note 原因>)`（`matched == 0` 时为窗口超出
  `total` 或窗口内过滤命中 0 条，`matched > 0` 且 `shown == 0` 时为 `no item fits max-bytes`），最后一行
  `end shown=0 matched=<m>`，无 `note`、无补读命令行，exit 0。

### JSON 与 JSONL 字段契约

- `--format json` 信封（紧凑 JSON、永远语法闭合）：
  ```
  {"session_id":"...","title":"...(<=100原始字节截断)","total":24,
   "window":{"kind":"tail|range|around","start":18,"end":24,"anchor":null,"context":null},
   "matched":7,"shown":5,"omitted_ranges":[[18,19]],
   "unparsed_lines":0,"truncated_by_budget":true,"content_bytes":5120,"jsonl_bytes":123456,"max_bytes":12000,
   "messages":[...]}
  ```
  （`window.start/end` 为夹紧后的请求窗口，空窗口写 `0`；`anchor`/`context` 仅 `around` 时给
  整数，其余为 `null`；`omitted_ranges` 为未装入候选的连续区间列表，**长度 0～N 段**；JSON/JSONL
  信封的 `session_id` 为原始 `session_id` 经 `serde_json` 序列化（控制字符自动转义，不破坏 JSON
  语法），仅文本 header 用 `safe_id` 去控制字符截 64 字符。）
- `messages` 元素（扁平 snake_case，按 `seq` 升序；被过滤掉的不进数组）：
  - 必有：`seq`（整数）、`kind`（`user|steer|interrupted|assistant|tool`）、`ts`（RFC3339 UTC）、
    `text`（字符串，始终存在；`kind == "tool"` 或无文本时为 `""`）。
  - `thinking`：截断后 `thinking_out` 非空时存在（字符串）。
  - `tool`：仅 `kind == "tool"` 时存在：`{"name":"shell","call_id":"...","args":"...","result":"...","is_error":false}`。
  - `pending_calls`：仅按规则渲染且非空时存在：`[{"call_id":"...","name":"...","args":"...","meta":{...}}]`
    （`meta` 为空对象时省略该键）。
  - `truncated`：仅本条有字段被截断时存在（字段名数组，取值于
    `text`/`thinking`/`tool_name`/`args`/`result`/`call_id`/`pending_calls`；meta 键名/值截断或键数
    超限归入 `"pending_calls"`）。
- `--format jsonl`（NDJSON，每行一个完整 JSON 对象，消息按 `seq` 升序）：
  - 首行 `{"type":"header", ...信封除 messages 外的字段...}`（含 `jsonl_bytes`、`unparsed_lines` 与
    `truncated_by_budget`，其中 `omitted_ranges` 与 `truncated_by_budget` 为最终装配结果）
  - 中间每行 `{"type":"message", ...单条 message 字段...}`
  - 末行 `{"type":"summary","shown":k,"omitted_ranges":[...],"truncated_by_budget":bool,"content_bytes":CB}`
    （summary 的 `truncated_by_budget` 与 header 同条件：有 `omitted_ranges` 或有已装入缩放截断项）。

## `session btw` 与文档同步

- `yomi session btw <QUESTION>... [-s <SESSION_ID>]`：代码在 `commands/session/btw.rs`（顶层
  `commands/btw.rs` 迁入，`run_question` 内联进 `run`），保留问题省略时读 stdin、订阅事件与
  watchdog 逻辑；需 daemon 在线，stdout 输出纯文本答案（无 `--format`/`--json`）。
  `main.rs` `SessionsCommands::Btw` doc comment 用两段：首段短 `about` 保持原单行旁问说明（含 side question
  与 needs daemon，`-h` 只显示该单行），空行后段落作 `long_about` 在 `--help` 展示完整边界（目标会话模型、
  ≤10 行软约束、单轮不执行工具但保留声明、整段模型可见历史与开销、压缩摘要、stdin）；`btw.rs` 参数 doc 保持简洁。help 与 `yomi doc sessions` 写清边界：
  - 用**目标会话模型**与**整段模型可见历史**跑**一次单轮请求**（单 step；已压缩会话在默认配置
    下只有摘要，长会话单次输入 token 开销大）。
  - **不执行工具调用但保留工具声明**（请求与主 loop 同源组装 tools/system/messages 前缀以保
    前缀缓存，单轮下 `tool_use` 不执行）；不落盘、不进会话历史与 agent 状态机。
  - 提示词要求默认答案 **≤10 行是软约束而非硬截断**；问题省略时读 stdin；需要 daemon 在线。
- `yomi doc sessions`（`crates/cli/docs/sessions.md`）面向 agent 实战手册：
  - 章节结构：开头按目的选路与外层预算安全（含 `list -d` 找目录会话加 `--origin all`、外层
    `max_tool_output_length` 调小时需相应调低 `--max-bytes`）；`通用规则`（`seq`/坏行跳过、`-d`
    规范化与已删目录与 `-d ""` exit 2、`--origin`/`sub_` 历史行、只读存在性矩阵、`0/1/2` 退出码、
    补读命令通用格式）；`list`/`search`（自排除 `YOMI_SESSION_ID` 非空白、`-s` 互斥与 `-d` 核对
    条件、IO 错误规则）；`cat`（窗口/过滤/试装顺序、pending 精确格式与中断判读、`FieldCaps` 与
    `I=0` 真不限、两类 `note` 与完整补读命令、预算保真与 `omitted`/`next`、外层 `warn`）；
    `## 控制面命令（需 daemon 在线；-s 省略时取目录指针）` 小表（`send --steer` 下一步模型调用前
    注入不打断工具、`wait` 完整特殊退出码与不含 pending 邮箱的静默定义、`mailbox-remove
    <ITEM_ID>` 与 clap `item_id` 字段真实占位符一致、`mailbox-clear [--steer\|--queue]` 表内 `\|`
    转义、`btw` 精确边界）；`## 运行态、路由 route_session、规则文件与 watch 模式`。
  - 保留与检索事实：`doc.rs` 的 `render_section` 按二/三级标题文本子串（小写化）匹配，**不是
    Markdown `#slug` 锚点跳转**。仓库内 `channels.md`/`extensions.md` 均通过**整篇** `yomi doc
    sessions`（不带节名）引用规则文件路径与 `route_session` 安全提示，不存在外链到具体锚点。
    运行态 RPC、`route_session` 的 `Dangerous` 无人值守执行安全警告、两条规则文件路径与
    `{% if is_watch_mode %}` 正文必须完整保留；放入含 `route_session`/`规则`/`watch` 的二级标题后，
    `yomi doc sessions route_session`/`路由`/`watch` 均能按标题子串唯一命中该节。
    `doc.rs` 的 `sessions` 索引 summary 同步为含 `ctx`/`mailbox`/`运行态`/`route_session` 触发词的
    版本（`会话：检索回读（list/search/cat）、子代理追踪、驱动（btw/send/wait/cancel/ctx/mailbox）、运行态、规则文件与 route_session`，
    已在当前工作树 `doc.rs:48` 核实一致）。
  - 篇幅与检索实测（评审复审修复后私有构建二进制 R6 在隔离环境实测，非模拟估算）：`yomi doc sessions`
    直接 `print!("{}", topic.content)`（`include_str!` 内嵌，无额外包装），输出字节数等于
    `sessions.md` 文件字节数 = **13,854B**（低于外层默认 `agent.max_tool_output_length = 16_000`，常量
    `DEFAULT_MAX_TOOL_OUTPUT_LENGTH = 16_000` 见 `crates/kernel/src/tools/helper/truncate.rs:8`）。
    `yomi doc sessions <节名子串>` 走 `render_section` 匹配**所有**命中标题并 `hits.join("\n")` 拼接
    （非只取首个）：实测 `route_session`/`watch` 唯一命中运行态节（各 1,115B），`list`/`search`
    均唯一命中 `` `session list` / `session search` `` 节，`cat` 唯一命中 `` `session cat` ``
    节（4,853B），`控制面` 唯一命中控制面节（1,384B）；`规则` 同时命中 `通用规则` 与运行态节
    （合计 3,903B，含目标节且 <16KB，只读运行态节宜用 `route_session` 或 `watch`）。
    参数范围与默认值在 `--help` 与正文关键默认值中一致给出，测试契约级规格留在本设计稿。
  - `doc sessions` 与 `session --help` 单次组合连读预算（R6 二进制实测）：`yomi session --help` 输出
    **1,190B**，与 `yomi doc sessions`（13,854B）之间加 1 个换行单次组合连读共 **15,045B**（约 15.0KB），
    低于外层默认 16,000B（余量约 0.95KB）；不承诺把 `list`/`search`/`cat` 等全部子命令 `--help` 任意拼接
    进同一 shell 仍不超 16KB。
    后续追加会话读取边界句并将默认外层上限调为 30,000 后，上述 R6 数字（含当时默认 16,000）保留为历史
    实测；当前分支私有构建实测（sha256 `2501bfd7db260ae001706ec18568d2c3d9c4c9bb6fe9c9808bff5944eb0356f7`）：
    `yomi doc sessions` = **14,149B**，`session --help`（1,190B）+ 换行 + `doc sessions` = **15,340B**
    （既低于新默认 30,000B，也仍低于旧 16,000B、余量 660B），`list`/`search` 节 2,559B，`cat` 节 4,873B，
    `route_session`/`控制面`/`规则` 各节字节数不变；`doc.rs` 的 `sessions_doc_stays_under_16000_bytes`
    测试守住 `<16_000` 紧凑体积上限。
- 同步更新仓库内引用旧写法的活文档与注释：`crates/cli/docs/debug.md`、`hooks.md`、`tools.md`、
  `mcp.md`/`docs/MCP.md`（MCP 包内 headers 完整路径与热更内存目录口径）、`docs/EXTENSIONS.md`
  （第 129 行 `session rewind` 改为 `RPC \`command\` 的 \`rewind\``，对齐 `hooks.md` 写法）、
  `crates/kernel/src/hook/mod.rs` 注释（`cat "$YOMI_SESSION_ID"` 与消息在 JSONL 的事实）、
  `commands/session/search.rs` 与 `cat.rs` 顶部注释（只改活文档/注释，不改历史 CHANGELOG）。
- `CHANGELOG.md` 的 `[Unreleased]` 严格遵循文件顶部《编写要求》：按 `Added` → `Changed` →
  `Removed` 分类排序，**一条一行一句话**拆分（每条恰一个 `。`、零 `；`、不堆从句、不写内部结构体
  字段名/函数名，命令名、flag 名、公开环境变量 `YOMI_SESSION_ID` 点名并写默认值），覆盖全部行为
  与默认值变化、命令/参数移除及脚本迁移要点，控制篇幅、不重复；相对基线 `c9dbf91a` 已有行为不
  写成新增（如 `search` 的 `--json`/`--limit`/`--snippets`/`--verbose`/`-s`、`cat` 的 `--tools`/
  `--verbose`/`--context`），`e848d7ba` 的 MCP 纯文档措辞完善不记条目。

## 实施文件与改动边界

- `crates/kernel/src/storage/session/mod.rs`、`sqlite.rs`（+ `sqlite_test.rs`）、`storage/init.rs`
  或 `storage/mod.rs` 导出：`SessionQuery`、`SessionStore::query`（必需方法）、
  `open_read_only_session_store`。不改 `SessionInfo` 字段，不改数据库 schema，无新迁移。
- `crates/cli/src/storage.rs`：`AppStorage::new_read_only`（不建目录构造）。
- `crates/cli/src/main.rs`：`SessionsCommands` 更新（`List`/`Search`/`Cat`/`Btw` 参数结构体），
  删顶层 `Btw`/`BtwArgs`，更新 `run_session` 分发。
- `crates/cli/src/commands/session/`：
  - 新增 `transcript.rs` + `transcript_test.rs`（加载与索引、`seq`/`pending_calls` 构建、
    `Item`/`first_match_field` 提取、`find_ci_span`/`snippet_*` 与 `fold_lower`、`FieldCaps` 与
    `truncate_field`、`prepare_out` 与 `build_output` 纯函数、预算装配）。
  - 新增 `list.rs` + 更新 `list_test.rs`（从 `mod.rs` 拆出并删掉旧 `filter_by_dir`）。
  - 重写 `cat.rs`（更新 `cat_test.rs`）、`search.rs`（更新 `search_test.rs`）。
  - 新增 `btw.rs`（迁自 `commands/btw.rs`），删 `commands/btw.rs` 与 `commands/mod.rs` 声明。
  - `mod.rs`：更新 `resolve_session_id`（用 `resolve_lookup_dir` + `new_read_only`，单测注入走
    `resolve_session_id_in`）、`ensure_session_exists`（区分库错误与不存在）、`dir_match_variants`。
- 文档：`crates/cli/docs/sessions.md`、`debug.md`、`hooks.md`、`tools.md`、`docs/EXTENSIONS.md`、
  `kernel/src/hook/mod.rs` 注释、`CHANGELOG.md`。
- 不新增外部 crate 依赖（`cli` 不引入 `sqlx`，直接用 kernel 返回的 `Arc<dyn SessionStore>`）。
  单测全部放独立 `*_test.rs`（遵循 `AGENTS.md`）。

## 测试与验收

1. 单元测试（TDD，先写失败测试）：
   - `transcript_test.rs`：
     - `seq` 跳过 `System`/`Internal` 严格为 `1..=total`（坏行计入 `unparsed_count` 不占 `seq`，
       文本 header 仅在 `unparsed_count > 0` 带 `unparsed=<n>`，JSON/JSONL 带 `unparsed_lines`）；
       任何输出不含 `signature` 与 base64；`kind == "tool"` 的 JSON `text` 为 `""`。
     - 加载索引与 `from_storage` 对齐：`pending_calls` 只认 `Role::Tool` 为已应答（共享
       `MessageId` 的 `Internal` 占位行在 `Tool` 前/后两种顺序均不误判已应答）；`is_error` 用
       `tool_error_by_id` 按 `tm.id` 查（同 `tool_call_id` 先 err 后 ok 两条 `Tool` 行各自
       `is_error` 正确，`Internal` 带 `tool_error` 覆盖不污染 `is_error`）；`meta_by_call` 仅
       `Role::Internal` 且后一条整条 map 覆盖先 map（与 `tool_meta_index` 一致）；孤儿 `Tool`
       不进 items；`assistant_tool_calls` 顺序消费与 assistant item 1:1 对齐；两个 thinking 块
       `"foo"`/`"bar"` 输出 `foo\nbar` 且 `--grep foobar` 不命中。
     - `FieldCaps` 与 `I=0` 真不限：短 `result` + 长 `tool_name`/`call_id` 在 `I=0` 下无 `truncated`、
       无 `note`；空 `text` assistant + pending 长工具名在 `I=0` 下不截断 pending 名；>8 个 meta
       键、>100B 键名、>200B 值在 `I>0` 下截断且 `truncated` 如实含 `pending_calls`；`scale` 后
       `pending_max`/`meta_max` 不归 0；`I=0` 配小 `max_bytes` 时无 `item-bytes cut`（可有
       `budget cut` 且总长 `<= max_bytes`）。
     - 两类 `note` 与单条回放：`note item-bytes cut` 与 `note budget cut` 精确截取 `seq` 列表断言
       （含 >8 条基准截断时 `,+{n-8}` 精确计数、不含基准截断项混入 `budget cut`、在 `end` 前且计入
       预算、`shown=0` 不出 note）；回放测试用 `/bin/sh` 从 `note` 提取 `re-read one: ` 后的完整
       命令，经 `CatArgs::try_parse_from` + 实际 `cat` 执行，覆盖 tool result（原命令带 `--tools`
       或 `--role tool` 使 `include_tools_fields()` 为真）、thinking（带 `--verbose`）、pending
       args、含空格/单引号/前导 `-` 的 session id（`shell_arg`）与单项 >12,000B 字段，断言 exit 0、
       含完整被截内容、且不再出现同一 seq 的 `item-bytes cut`。`sh_argv_tokens` 测试 helper 改为
       `split('\0')` 后只 `pop` 末尾一个空元素，不再 `.filter(!is_empty)` 误删真实空参数。
     - 预算保真与严格上限矩阵：`--max-bytes` 取 `2000`（及随机多组 `2000..50000` 值）配
       `--item-bytes` `0`/`100`/`2000` 与 `Tail`/`Range`/`Around` 窗口，对满屏 `\u0001` 与 `"` 的
       转义膨胀、多段长 `session_id`/`title`、多 `pending_calls` 极端输入，三种 `--format` 最终
       `out.len()` 全部 `<= max_bytes` 且 `json` 整体、`jsonl` 逐行 `serde_json` 解析通过；
       `omitted_ranges` 由 `compute_omitted_runs` 给出真实未装入候选区间（允许 >2 段）。
       保真红灯用例（seq1 约 1861B 长正文后段含 `magicneedle`、seq2 空正文仅 pending `args`
       含 `magicneedle`，`--from 1 --to 2 --tools --grep magicneedle --max-bytes 2400`）断言每个
       `shown` 块都含完整命中词（大小写不敏感）或该 seq 出现在 `omitted` 且有补读命令，不得出现
       丢命中词或只剩标题的空头 `shown` 块；`truncated_by_budget` 在有 `omitted` 或有
       `scaled_by_budget` 项时为 `true`（含 JSONL header 与 summary）。
     - `next` 与 `search` 末行命令约定：所有命令 flags 在前、`-- <会话ID>` 在最后（前导 `-` 的
       孤儿 id 经 `--` 后 clap 解析回原 id）；`--grep=` 附着形式；1 段省略且 `--grep` 未截短时
       回放为省略集非空子集且与已显示集不交（`next_command_line_restores_omitted_candidates`），
       补读均不重复已显示项；`--grep` 截短前缀与多段精简命令按文档口径允许变宽；会话 ID 含
       `\n`/ESC 等控制字符时 `note` 以 ` (command omitted)` 结尾、不输出 `next` 行（末行保持
       `end ...`）且无裸控制字符进命令行。
     - 外层 `warn` 阈值边界（`cat_outer_cap_warning_on_first_line_within_budget`、
       `outer_cap_warn_uses_given_outer_limit`、`cat_run_with_honors_outer_limit_param`）：
       默认 `outer_limit=30_000` 下自然输出约 18KB/25KB 在 `max_bytes` 为 `0` 或大于旧 16K 预算时
       均不 warn；自然输出 >40KB 时 `max_bytes=0` 首行 warn 且保留全文、`max_bytes=40_000` 首行单条
       warn 且总长 `<=40_000`；自定义 `outer_limit=20_000`/`40_000` 按传入值判定并格式化对应数值
       （自定义 `20000B` 与默认 `30000B` 精确文案断言）；`--max-bytes 12_000` 默认不 warn；JSON/JSONL 不加 `warn`
       前缀；`main_test` 断言 `cat --help` 不含 `16000` 且含 `outer limit`。
   - `sqlite_test.rs` / `list_test.rs`：`query` 不保证 SQL 顺序（测试排序后比较或断言集合，不依赖
     旧 `ORDER BY`）；`title_like` 大小写与 `%`/`_`/`\`（含结尾 `\`）转义、不 trim（`" foo "` 字面
     匹配）；SQL 下推 `working_dir`（第 201 条以外目录不漏、多值 `IN`、空 `vec![]` 返回空）、非 ASCII
     标题精确子串；`GLOB 'sub_*'` 不误排 `subX...`；`origins` 含 `Subagent` 时 `id="sub_legacy",
     origin=User` 行命中，不含 `Subagent` 时该行被 `id NOT GLOB 'sub_*'` 排除，`Some([])` 空集与
     `None` 不限、`parent_id` 过滤；只读工厂不跑迁移、不在缺失 `yomi.db` 时创建库文件；活跃 writer
     未 checkpoint 的 WAL 行只读可见且 `yomi.db` mtime 与字节不变；`AppStorage::new_read_only`
     不创建目录；`list` 默认排除子代理、`--origin subagent`/`--parent` 能列出；`active`（mtime）
     排序不受 `updated_at` 刷新影响；大 `--limit` 与**数千次重复 `--origin`** 下 `text`/`json` 均
     ≤14,000 字节（`filter_desc` 限长使 `build(0)` 恒达标）且 JSON 合法、`model_key` 限长生效。
   - `search_test.rs`：`-d` 真实过滤文件；`need_meta` 且 `args.session.is_none()` 才跑 `store.query`
     建 `filtered_ids`；只给 `-s`（不带 `-d`/`--origin`/`--parent`）或有 JSONL 时库坏正常搜文件，
     带 `-d`/`--origin`/`--parent` 而库不可读时报错 exit 1 附 `open_err` 原因（不返回假 `No matches`）；
     `search -s` 库内 `working_dir` 非空且与 `-d` 不符 exit 2，孤儿 JSONL 或 `working_dir`
     `NULL`/空串不核对 `-d`；`-s` 不存在 exit 1；`-s` 与 `--origin`/`--parent` 互斥 exit 2；
     `YOMI_SESSION_ID` 为 `""`/全空白不自排除、非空白默认自排除且 `-s`/`--include-self` 覆盖；
     批量读遇 `NotFound` 跳过、其余 IO 错误 exit 1。
     `is_case_invariant` 真值表（CJK/数字/标点/emoji true；`k`/`K`/`ſ`/`ß`/`ς`/`İ` false）与
     `query_has_no_json_escape` 真值表；`exact_caseless` 中文查询在字面命中、`\u4e2d` 转义命中、
     含 `\u` 未命中、其它汉字未命中文件上的 `rg_prefilter` 并集与 `raw_may_contain` 精确真值
     （不含精确子串与 `\u` 直接 false）；`'K'`/`'ſ'`/`'ς'`/`'İ'` 查询结果与旧保守路径一致；
     `find_ci_span` 快路径与慢路径在一组字符串/needle 组合上的等价性单测（含边界与多字节）；
     `raw_may_contain` 保守分支全组合真值表。
     `rg_prefilter`（`rg --version` 可用时）带 `--max-depth 1 --hidden --no-ignore --follow`
     返回 `Some` 且集合精确：含直接命中、含 `\u` 转义、隐藏 `.hidden.jsonl` 与符号链接 `.jsonl`
     （unix），不含非命中文件，`sub/file_states` 子目录同名干扰 `.jsonl` 不把非命中顶层文件带入；
     经 `search` 路径 `>64` 候选文件的 `.hidden.jsonl` 命中一致性测试（`search_over_64_candidates_finds_hidden_jsonl_like_scoped`，
     `-s` 能搜到批量也能搜到）；含 `"`/`\`/`/` 查询跳过 `rg` 不漏文件（由 `query_has_no_json_escape`
     真值表与触发条件覆盖）；`rg` 非 0/1 退出码回退全量（回退分支未做单测故障注入）。
     末行经真 `/bin/sh` 取 argv + clap 解析 + 实跑 `cat` 回放：查询列表含中文、
     空格、单引号、`$()`、反引号、`"--line"`、`"-n"`、`"--verbose"`，直接断言解析出的 `grep` 字段
     等于预期且输出含查询词（含长 thinking 带 `--verbose`）；非渲染 meta 字段不命中；撕裂非法
     UTF-8 行跳过；末行不含 `next:` 或行尾括号注释；控制字符 session id 不输出末行命令（末行
     保持 `summary ...`）；`0` 命中含 `candidate_logs` 正常返回；大 `--limit`/`--snippets` 输出
     ≤14,000 字节且 JSON 合法。
   - `mod_test.rs` / `storage_test.rs` / `cat_test.rs` / clap 与 help 测试：
     `lexical_abs` 折叠 `.`/`..`/重复分隔符，`dir_match_variants` 覆盖相对已删目录 `cwd.join(rel)`
     折叠串与 `../`、非空去重（`""` 不产空 variants），`resolve_lookup_dir` canonicalize 失败回退
     词法绝对路径并尊重 `global.dir`；`lexical_abs_with`/`dir_match_variants_with` 支持注入 `cwd`
     （不改进程 cwd）；`-d ""` 走 clap exit 2。
     `ensure_session_exists` 各存在性分支与 `open_err` 透传（含「库可读但无该行 + 磁盘孤儿 JSONL
     → exit 0 读到内容」、「库在但 `ro_store=None` 报错附底层原因」与 `session not found` 提示）；
     坏 JSON 指针文件错误链含目录与指针文件路径，`resolve_session_id_in` 无指针错误含目录与
     `list -d` 提示。
     `cat` 传 `-s`/`--line`/`--raw`、多范围参数同传、`--context` 脱离 `--around`、`--from > --to`、
     `--max-bytes 1999`（非 0）、`--item-bytes 99`（非 0）、`--grep " "`、空或含控制字符（`\n`/ESC）
     的显式会话 id、`--limit`/`--snippets`/`--tail`/`--from`/`--to`/`--around` 超范围均 exit 2；
     `S=usize::MAX`、`N=usize::MAX` 时 `saturating_*` 不溢出 panic；`yomi btw` 报未知子命令 exit 2，
     `yomi session btw --help` 正常；`Btw` 短 `about`（`-h`）保持单行且不含 `compressed sessions`，
     `long_about`（`--help`）含 side question/目标模型/≤10 行/单轮/整段可见历史/长会话开销/压缩摘要/
     daemon 关键信息；`cat --max-bytes`/`--item-bytes`/
     `--verbose`、`search` about、`send --steer` help 文案与本文一致。
2. 仓库检查：`cargo fmt --all -- --check`、`cargo clippy --all-targets --all-features`、
   `cargo test -p cli session`、`cargo test -p kernel storage`，提交前 `just ci`。
3. 隔离端到端（三重隔离 `YOMI_DATA_DIR`/`YOMI_SOCKET`/`YOMI_CONFIG`，不碰生产 `~/.yomi`）：
   - 构造含 >200 个会话、`sub_` 子代理、共享 `MessageId` 的 `Internal` 元数据行、超长中文与大量
     引号转义工具结果、正文 `## ` 标题的隔离数据与本地 daemon，真 shell 跑 `list` → `search` →
     原样复制最后一行执行：验证输出无外层 `... [truncated] ...`、最后一行命令直接 exit 0 且含
     搜索词、各 `--format` 全部解析通过；验证 `cat`/`list`/`search` 在 daemon 停止时同样可用，
     且运行前后 `yomi.db` 主文件 mtime 与字节不变、目录下未新建 `app_data` 等目录（只读主文件
     无副作用；WAL/SHM 伴生文件可能被 SQLite 只读连接创建或更新）。
   - 模型对照复测（已执行，R1–R4）：自然语言核验任务、不给具体命令提示，R4（`coding-model`，
     每臂 10 次）两臂内容正确率均 10/10、工具错误率均 0；新版相对旧版总耗时 -29.3%
     （424.74s vs 600.38s）、输入 token -25.1%（1,734,140 vs 2,314,050）、工具调用次数 -29.8%
     （120 vs 171）、工具结果字节 -38.9%、外层 16KB 截断 32→10 次（-68.8%）。
   - 集成与全量验证终态（评审修复及 5 片复审修复全部合入后）：5 片独立评审初审与 `docs-eval`/`arch`
     二次复核全部 `APPROVE`（剩余 blocker 0、should 0）。`cargo test -p cli --bins` 195 passed / 0 failed，
     `cargo test -p kernel --lib storage::` 128 passed / 0 failed；完整 `just ci` 在包含最终代码的工作树
     通过（exit 0，7 个测试套件合计 3118 passed / 0 failed，feature check、clippy、`cargo fmt --check`、
     Prettier 全过，日志 `output/session-cli-eval/build/just_ci_r6.log`，位于工作区 workspace 下；
     commit 后 `git diff HEAD` 为空即同一棵树）。`evals/task-ledger-e2e.sh` 用最终私有构建二进制 R6
     （`/tmp/yomi_session_eval/bin_r6/yomi`）与加固后脚本在独立数据目录/socket/剥离 channels 的 config
     下实跑通过（exit 0，`PASS=161 FAIL=0`，日志 `output/session-cli-eval/e2e_r6.log`；测试临时目录自动
     清理、无测试 daemon 残留，生产 `config.toml` sha 与生产 GUI/其他会话 daemon 均未变）。私有二进制
     R5 同版本脚本也曾实跑 `PASS=161 FAIL=0`（`e2e_r5.log`）。按发版纪律，bump 形成 release commit 后
     打 tag 前在 HEAD 再确认 `just ci` 全绿。本次对 `task-ledger-e2e.sh` 的加固：EXIT trap 首句 `trap - EXIT` 防重入，
     HUP/INT/TERM 分别 `exit 129/130/143` 交 EXIT trap 统一收尾；`test_daemon_pids` 初筛排除
     自身/父进程/僵尸与非 `yomi`（及非 `$YOMI` basename）进程后，用 Python 读内核 NUL 分隔的
     argv/envp（macOS `sysctl` `KERN_PROCARGS2`、Linux `/proc/<pid>/cmdline|environ`）精确核对
     相邻 `daemon` `start` 两参数与完整 `YOMI_DATA_DIR=<DATA>` 环境项（`ps -o command=` 无法区分
     单参数 `'daemon start'` 与两个参数，`ps eww` 会被含空格 env 值干扰），读取失败一律不匹配不杀；
     删除跑前按模式 `kill -9` 清场三行；场景 7 `kill -9` daemon 后该轮 agent shell 工具留下的孤儿
     `sleep 600` 最长约 10 分钟自行退出，属预期不另追杀；`session_has`/`session_lacks` 与场景 18
     `S2_TXT` 去掉 `2>/dev/null`（前两者只断言默认文本角色正文，不含工具 args/result 与 thinking）。

## 仓库外活引用同步（发版部署后执行）

只改会被未来 agent 当指令读取的活文件；`worklog/`、`diary/`、`archive.md`、`janitor/`、`dream/`、
历史任务评审文档只追加不改原文。严格顺序：**先让本机 `yomi` 二进制升级到含新命令的版本，
再更新下列指令**，避免新指令跑在旧二进制上。

同步时逐条核对以下新契约要点（旧指令里命中任意一条都要改）：
- `cat` 会话 ID 改**位置参数**（`yomi session cat <id>`，旧 `cat -s <id>` 已删）；`--line`/`--raw`
  已删，按逻辑序号定位用 `cat <id> --around <seq> --context <K>` 或 `--from/--to`，工具字段需
  `--tools`、思考需 `--verbose`；脚本结构化解析用 `--format json`/`--format jsonl`（`list`/`search`
  仅 `text`/`json`），需要原文文件行时直读 `<data_dir>/sessions/<id>.jsonl` 而非 `--format jsonl`。
- `search` 优先整行复制输出末行的 `yomi session cat ...` 命令回读（片段坐标是逻辑序号 `#<seq>`
  而非物理行号）；agent shell 中 `YOMI_SESSION_ID` 非空白时 `search` **默认自排除当前会话**
  （确需搜当前会话用显式 `-s` 或 `--include-self`）；`list` 找子代理加 `--origin all` 或 `--parent`，
  跨全部来源搜索/列出用 `--origin all`；`list` 默认 `active` 排序、`--limit` 默认 30（旧 `AGE`
  排序与固定 200/50 条假设失效）；`cat` 默认只取末 30 条且单条/总预算默认截断（长文用末行或
  `note` 补读命令，别对大区间整体 `--item-bytes 0`）；顶层 `yomi btw` 改为 `yomi session btw`。

1. 工作区 skills（`~/.yomi/workspace/.agents/skills/`）：`session-timeline-recovery/SKILL.md`
   （含 `cat -s` 残留改为位置参数与 `--around`、`list` 的 `active` 排序、`search` 的 `seq` 与
   末行 `cat` 命令、`--format json`）、`cron-audit/SKILL.md`、`recording-xiaomiao-digests/SKILL.md`
   （含 `cat -s` 残留改为位置参数），并按上述要点核对自排除与 `--origin all` 说明。
2. 记忆活档案（`~/.yomi/memory/`）：`lesson.md` 中相关条目（`AGE` 失真规避改为默认 `active`
   排序说明、`^## ` 正则切块改为用 `--format json`/`jsonl` 等）；`knowledge/` 与 `friend/hrli.md`
   中仍作操作指引的引用逐条核对更新（历史叙述不改）。
3. janitor 与 cron prompt：
   - 改源文件 `~/.yomi/extensions/memory-system/prompts/janitor.txt:9` 后，通过正式 cron `update`
     同步数据库中 `ext:memory-system:janitor` 的 `action.content`（不直接手改生产 sqlite）。
   - 顺手通过 cron `update` 更新 paused 的 `daily-task-recap-baishui`（`cron_01M0VS045NM15BKCE0EH0YTWCQ`）
     中的旧命令写法；两条 `completed` 历史 cron 不动。
