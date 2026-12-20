# `yomi session` 命令重构设计

## 目标

把 `yomi session` 读取面（`list` / `search` / `cat`）改造成模型在会话内经 shell 调用时，
一次调用即可拿到有界、可定位、可续读上下文的命令组，并统一目标会话解析与退出码语义。

验收口径：
1. 默认预算下输出低于外层 shell 的 `agent.max_tool_output_length`（默认 16,000 字节），
   不被外层 `... [truncated] ...` 头尾截断砍掉中间。
2. 窗口、过滤或预算导致内容未显示时，输出写明覆盖的 `seq` 区间，并在最后一行给出可直接
   复制执行的补读命令；不出现无说明的空输出。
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
  名字、flag 与退出码特例（`wait` 超时 exit 3、未连通 exit 2、会话被删 exit 4）不变，
  仅共享新的 `resolve_session_id` 默认目录规则。

## 统一契约

### 目标会话解析与存在性判定

- `cat` 用位置参数 `[SESSION_ID]`；`search`/`send`/`btw` 等首位置参数已是文本的命令用
  `-s/--session <ID>`。
- `AppStorage` 新增不建目录的构造 `pub fn new_read_only(base_dir: impl AsRef<Path>) -> Self`
  （只拼 `base_dir.join(APP_DATA_DIR)`，不调用 `create_dir_all`；`load_session` 与私有
  `proj_meta_path` 逻辑不变）。
- 省略会话 id 时，共享 `resolve_session_id(global, session)`（单测注入目录走
  `resolve_session_id_in(data_dir, dir, session)`，不读进程环境配置）的工作目录取
  `resolve_lookup_dir(global)`（`-d` 优先，否则进程 cwd，canonicalize 失败时用未 canonicalize
  路径兜底查指针或报错），用 `AppStorage::new_read_only` 调 `load_session(dir)`。无记录时报错 exit 1，错误信息写明：当前目录无最近会话指针，
  请传会话 id（`cat` 用位置参数，其余用 `-s <id>`）或先跑 `yomi session list -d <dir>`。
- 文档与 help 注明：默认取的是目录「最近会话指针」，`yomi run --ephemeral` 等不更新指针的
  会话要用 `list`/`search` 找。
- 存在性判定（`cat` 与 `search -s` 共用 `ensure_session_exists`，各调用方只开一次只读池复用）：
  - JSONL 文件不存在，且只读 sqlite 查 `get(id)` 返回 `Ok(None)` 或只读库文件本身不存在
    → 报 `session not found: <id>` 并提示 `yomi session list`/`search`，exit 1。
  - JSONL 文件不存在，但 `yomi.db` 存在且只读池打不开，或 `get(id)` 返回 `Err` → 报数据库
    查询/打开失败错误（含底层原因），exit 1，不误报 `session not found`。
  - sqlite 有记录但 JSONL 不存在或 0 行 → 按「会话存在、0 条消息」正常输出说明，exit 0。
  - 库不存在、打不开或查询出错但 JSONL 存在 → 照常按 JSONL 读取成功。

### 坐标 `seq`

- `seq` 为从 1 开始的整数，等于 `SessionMessage::from_storage(raw_messages)` 输出序列的下标
  （1-based）：丢弃 `System`/`Internal`、把 `Internal` 元数据并入对应 `ToolMsg`、跳过无配对
  assistant `tool_call` 的孤儿 `Tool` 消息后的逻辑消息序号。
- 连续无空洞（各 item 的 `seq` 恰为 `1..=total`）；运行中追加消息（含新增 `Internal` 元数据行）
  不改变已有消息的 `seq`。全量压缩、`/clear`、rewind 重写历史后 `seq` 重算（文档一句话注明）。
- `seq` 是唯一公开消息坐标；不使用、不输出物理 JSONL 行号。

### 退出码

- `0`：命令成功执行，含 `search` 0 命中、`cat` 窗口/过滤后 0 条（均有明确文本说明或 JSON 计数
  字段为 0，不输出空白）。
- `1`：运行错误（会话不存在、JSONL IO 失败、daemon 连接失败、`list` 只读打开库失败、
  `search` 指定元数据过滤但库不可读等），沿用 `main -> anyhow::Result<()>` 默认退出码 1。
- `2`：参数用法错误。静态规则用 clap 声明（`ArgGroup` 互斥、`requires`、`value_parser`、
  `ValueEnum`）由 clap 自动 exit 2；需比较多个参数值或查库判定的规则（`--from > --to`、
  `search` 的 `-s` 与 `-d` 目录不一致）在运行时用 `clap::Error::raw(ErrorKind::InvalidValue, msg).exit()`
  输出标准 clap 错误并 exit 2，不改 `main` 签名。
- `wait` 的 exit 3/2/4 特例不变。

### 格式参数与通用输出上限

- `list`/`search` 支持 `--format <text|json>`；`cat` 支持 `--format <text|json|jsonl>`。默认均为
  `text`；三者另提供 `--json` 快捷 flag（等价 `--format json`，与 `--format` 同传 exit 2）。
- JSON 用 `serde_json` 紧凑序列化（`to_string` / `to_string` 值），字段 `snake_case`，时间戳为
  RFC3339 UTC 字符串。文本表格继续走 `crate::output::print_table`（TTY 带框线、管道无框线且
  去行尾空格）。
- **`list` 与 `search` 的硬输出预算**：无论 `--limit`/`--snippets` 调多大，两者的 `text` 与
  `--format json` 完整输出都封顶 **14,000 字节**（低于 shell 默认 16,000 字节）。实现用与 `cat`
  相同的「纯函数生成完整输出、每次试装实测 `out.len()`」机制按排序顺序连续保留前若干完整条目，
  超出时在文本汇总行或 JSON `truncated_by_budget: true` 字段如实标明（JSON 始终完整闭合）。
  默认参数远低于此上限。

### 可复制的 `next` 命令行约定

凡输出给补读/回读命令（`search` 末尾、`cat` 预算省略时），遵守：
- **命令独占最后一行（或最后两行各一条命令），行首就是 `yomi session cat`，不带 `next:` 前缀、
  不带 `end` 前缀、不带行尾括号注释**，保证模型整行复制即为合法 shell 命令。
- 统计信息放在命令行之前的一行 `summary ...`（或 `cat` 的 `end ...` 行）里。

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
     - `title_like: Option<String>`：子串匹配 `title`；SQL 写 `LOWER(title) LIKE ? ESCAPE '\'`，
       绑定参数在 Rust 侧先 `to_ascii_lowercase()`（与 SQLite `LOWER`/`LIKE` 只折叠 ASCII 对齐，
       非 ASCII 子串精确匹配）再转义 `\`、`%`、`_` 并包上 `%...%`。
     - `working_dir: Option<Vec<String>>`：多值 `working_dir IN (...)` 精确匹配（空 `Some(vec![])`
       直接返回空）。CLI 由 `dir_match_variants(dir)` 生成匹配形式：组件规范化后的原路径串与
       `canonicalize()` 后的路径串（去重）；目录已删除/不存在时不报错，仅用规范化原串。
     - `origins: Option<Vec<SessionOrigin>>`：`None` = 不限 `origin`（含 `subagent`）；
       `Some(v)` = `origin IN (...)`（空 `v` 直接返回空 `Vec`）；当 `v` 不含
       `SessionOrigin::Subagent` 时同时加 `AND id NOT GLOB 'sub_*'`（字面 `sub_` 前缀，
       避免 `_` 通配符误排 `subX...`）。
     - `parent_id: Option<String>`：`WHERE parent_id = ?`（不再硬编码排除 `sub_`）。
   - `SqliteSessionStore` 用 `sqlx::QueryBuilder` 拼条件，返回所有匹配行（不预 `LIMIT`，由 CLI
     排序后切片）。原 `SessionStore::list` 保留给 GUI/kernel 现有调用方不动，签名不变。

## 共享加载器（`commands/session/transcript.rs`）

新增内部模块与 `transcript_test.rs`，作为 `cat` 与 `search` 唯一消息加载与文本提取入口：

- `load(data_dir, session_id) -> Result<Transcript>`：按字节读 `<data_dir>/sessions/<safe_id>.jsonl`
  （路径规则复用 `JsonlMessageStore::file_path`），委托 `parse_bytes(raw: &[u8], data_dir)`：
  按 `b'\n'` 切行，空白行跳过，`serde_json::from_slice::<Message>` 解析；撕裂写/非法 UTF-8 半行
  只累计 `unparsed_count` 并跳过，不使整个会话失败（不调 `tracing::warn!`）。`search` 同样用
  `std::fs::read` + `parse_bytes`。
- 先扫一遍原始 `Vec<Message>` 建立两个**只基于 `Role` 与 `tool_call_id`** 的索引（不建
  `MessageId -> line_no` 映射，规避 `Internal` 与 `Tool` 共享 `MessageId` 的碰撞）：
  - `answered_ids: HashSet<&str>`：只收 `m.role == Role::Tool` 的 `tool_call_id`（`Internal`
    占位行不算已应答）。
  - `tool_error_by_call: HashMap<&str, bool>`：只收 `Role::Tool` 行，值为原始
    `m.is_tool_error()`（保留 `tool_error` 元数据优先、`"Error: "` 前缀兜底逻辑）。
  - `meta_by_call: HashMap<&str, Map<String, Value>>`：按 `SessionMessage::from_storage` 的
    合并顺序合并 `Internal` 与 `Tool` 行的 `metadata`（字符串键值存入 `meta`）。
- 调 `SessionMessage::from_storage(raw)` 得到逻辑消息序列（保序），按下标 `i` 赋 `seq = i + 1`，
  生成 `Item`：
  - `seq`（`1..=total` 连续）、`msg: SessionMessage`、`is_error`（`kind == tool` 时从
    `tool_error_by_call[tool_call_id]` 取，其余 false）；
  - `pending_calls`：对每条 assistant 原始消息的 `tool_calls`，挑出 `call.id` 不在
    `answered_ids` 中的调用，每项 `{call_id, name, args, meta}`（`meta` 取自 `meta_by_call`，
    如 `subagent_session_id`）。挂在其所属 assistant item 下，不额外占 `seq`。
- `Transcript` 汇总：`items`（`total == items.len()`，各 `item.seq == index + 1`）、`unparsed_count`、
  `jsonl_bytes`。
- `Item` 扁平字段：`seq`、`kind`（`MsgKind`：`user|steer|interrupted|assistant|tool`）、`ts`、
  `text`、`thinking`、`tool_name`、`tool_args`、`tool_result`、`tool_call_id`、`is_error`、
  `pending: Vec<PendingCall>`（每项 `{call_id, name, args, meta: HashMap<String, String>}`）。
  - `text`：`kind != tool` 时为 text 块拼接（图片块用 `asset_path` 解析为路径 `[image: <路径>]`
    或 `(inline base64 image)` 占位）；`kind == tool` 时 `text` 恒为 `""`（结果在 `tool_result`）。
  - **永不输出 base64 图片数据或 `signature` 字段**。
- **统一匹配入口** `Item::first_match_field(needle_lower, include_thinking, include_tools) -> Option<&str>`：
  只查 `cat` 文本模式实际渲染且未做改变匹配子串替换的字段，按以下顺序返回第一个命中字段引用：
  1. `text`（非空）；
  2. `thinking`（`include_thinking` 且非空）；
  3. `kind == tool && include_tools` 时的 `tool_name`、`tool_args`、`tool_result`；
  4. `include_tools` 时 `pending` 各项的 `name`、`args`、`meta["subagent_session_id"]`（若存在）。
  不查 `call_id` 与 `parent_tool_id`/`subagent_description` 等其他 `meta` 键（文本不渲染它们，
  避免命中后文本回读看不到匹配子串）。每个字段只查前 64 KiB（`MATCH_FIELD_LIMIT`）。
- 大小写折叠 `fold_lower` 与查找 `find_ci_span`：查询与文本都用逐字符 `char::to_lowercase`
  无上下文折叠（避免 `str::to_lowercase` 的希腊末位 sigma 上下文规则与逐字符源折叠不一致）。
  `find_ci_span` ASCII 走字节快路径；非 ASCII 建 `lower` 时记录每个源字符在 `lower` 的起始字节
  偏移与源字节起止表，只有匹配起点与终点都精确落在源字符边界上才返回 `(src_start, src_end)`，
  否则前进到下一个 `lower` 字符边界继续找——保证不产生零宽区间（如 `"İ"` 不匹配 `"i"`，与
  `rg -iF` 一致），且不产生半个字符展开区间。片段函数 `snippet_around`/`snippet_for_field`
  压平空白后取命中点前后各 N 字符（needle 含连续空白压平后失配则退回原字段片段）。
- `load` 内部 `a_idx` 对齐依据：`SessionMessage::from_storage` 对 `Role::Assistant` 严格 1:1
  按序产出（`System`/`Internal` 丢弃、`User` 1:1、孤儿 `Tool` 跳过），故 assistant 原始
  `tool_calls` 序列第 `a_idx` 项与第 `a_idx` 个 assistant `Item` 一一对应。

## `yomi session list` 设计

签名：

```
yomi session list [QUERY] [-d <DIR>] [--origin <ORIGIN>]... [--parent <ID>]
                  [--sort <active|created|updated>] [--limit <N>] [--offset <N>]
                  [--format <text|json>]
```

- 参数与默认值：
  - `[QUERY]`：可选位置参数，非空白子串过滤 `title`（纯空白用 `value_parser` 拒绝，exit 2）。
  - `-d/--dir`：按 `dir_match_variants`（规范化原串 + canonicalize 串）`IN` 精确匹配 `working_dir`
    （下推 SQL）；目录不存在不报错。
  - `--origin`：本地 `#[derive(clap::ValueEnum)] enum OriginArg { User, Channel, Cron, Ext, Subagent }`
    （实现 `From<OriginArg> for SessionOrigin`），可重复。默认（未传 `--origin` 且未传 `--parent`）
    传 `origins = Some([User, Channel, Cron, Ext])`（排除子代理）；传了 `--origin` 按用户值传；
    只传 `--parent` 时 `origins = None`（全部 origin 按 `parent_id` 过滤）。
  - `--parent <ID>`：映射 `parent_id`；与 `--origin`/`--dir` 同传时 SQL 条件取交集。
  - `--sort`：默认 `active`（`active_at` 降序），可选 `created`（`created_at` 降序）、`updated`
    （`updated_at` 降序）。`active_at` 取 JSONL 文件 mtime，文件不存在时回退 `updated_at` 并标
    `active_source="updated_at"`（正常为 `"mtime"`）。排序键相同时按 `session_id` 降序兜底。
  - `--limit` 默认 **30**（`value_parser` `1..=1000`），`--offset` 默认 0（`0..`）。
- 执行流程：只读 store 调 `query`（库打不开直接报错 exit 1）取全量匹配元数据 →
  `std::fs::metadata` 取 JSONL mtime 与大小 → 内存排序 → `--offset`/`--limit` 切片得候选页 `P`
  （`total_matched` 为切片前匹配总数）。
- 预算装入：从 `P` 顺序连续装入条目（每条渲染成一行表格行或一个 JSON 元素字符串并缓存），
  用最终输出构造函数 `build_list_output` 实测完整输出（含表头/汇总行或 JSON 信封）字节数，
  保留能全部放进 **14,000 字节** 的最长前缀。因单条表格行 ≤300B、单条 JSON 元素未截断字段在
  常规路径下数千字节内，若第一条就超 14,000B（极端长路径）则该条 JSON 字段按 4,000B 截断或
  跳过该条并在 `truncated_by_budget=true` 中体现（实现上对每条先做单项安全上限：文本行各列已
  定长截断，JSON 的 `title`/`working_dir` 各限 2,000 原始字节——正常路径不会触发）。
- 文本输出：表格列为 `SESSION ID`、`ACTIVE`（本地 `MM-DD HH:MM`）、`ORIGIN`、
  `SIZE`（JSONL 大小如 `18K`/`1.2M`，无文件为 `-`）、`TITLE`（≤40 字符，先 `flatten_ws`
  剥离控制字符并压平空白）。`message_count` 生产环境从不维护（恒 0），故文本与 JSON 均不输出。
  `DIR`（home 缩写为 `~`，超长保留尾部目录段，≤40 字符）。表后固定一行汇总：
  `summary showing=<a>..<b> total_matched=<N> returned=<k> sort=<sort> truncated_by_budget=<bool>`；
  0 条时只打印 `No sessions matched (...).` 与汇总行。
- `--format json`：
  `{"total_matched":N,"offset":0,"limit":30,"returned":k,"truncated_by_budget":false,"sessions":[...]}`，
  元素字段为 `session_id`、`title`（≤2,000 原始字节）、`origin`、`parent_id`、`working_dir`
  （≤2,000 原始字节）、`model_key`、`created_at`、`updated_at`、`active_at`、`active_source`、
  `jsonl_bytes`（无文件为 `null`）。
- 过滤器说明与 `flatten_ws`：`describe_filters` 中 `dir`/`parent`/`query` 预览经 `flatten_ws` 后
  分别限 120/120/60 字符；`flatten_ws` 先剔除 `is_control() && !is_whitespace()` 的字符（含 ESC，
  防终端转义注入）再 `split_whitespace` 连接。0 行文本输出带 `filter_desc` 仍保证 ≤14,000B（超预算
  回退 `build(0)`）。

## `yomi session search` 设计

签名：

```
yomi session search <QUERY> [-s <ID>] [-d <DIR>] [--origin <ORIGIN>]... [--parent <ID>]
                     [--limit <N>] [--snippets <K>] [--verbose] [--format <text|json>]
```

- 查询词校验：`<QUERY>` 用 clap `value_parser` 拒绝纯空白（exit 2）。
- 元数据加载与过滤失败规则：
  - 用只读 store 的 `query`（`SessionQuery::default()` 即全量含 `sub_`、无 1,000 条上限）建
    `session_id -> SessionInfo` 表。
  - 若给了 `-d`/`--origin`/`--parent` 任一过滤条件而只读库打不开或 `query` 失败：**直接报错
    exit 1**（无法执行元数据过滤时不退化为「0 命中」误导调用者）。
  - 若无任何元数据过滤条件（含只给 `-s` 的情况）而库打不开：降级为纯文件模式（`meta` 表为空，
    `title` 输出 `null`、`origin` 输出 `"unknown"`），继续按 JSONL 文件处理。
- 候选文件集合 `candidate_files`（`K = candidate_files.len()` 为预筛前候选日志文件数）：
  - `-s <ID>` 给定时：与 `--origin`/`--parent` 互斥（clap `conflicts_with_all`，exit 2）；只可与
    `-d` 组合。走统一存在性判定（复用同一个只读池句柄，不重复开池）；若同时给了 `-d` 且库中
    该会话 `working_dir` 为 `Some(meta_wd)` 且不在 `dir_match_variants` 中，报 clap `InvalidValue`
    exit 2（`meta_wd` 为 `None` 时跳过一致性核对）。
    候选文件为该会话的 JSONL 文件（存在时 1 个，否则 0 个——「库有记录但无 JSONL」按 0 命中
    正常输出 `searched/candidate=0` 并 exit 0，或扫描 0 文件）。
  - 有 `-d`/`--origin`/`--parent` 过滤条件时：候选文件 = 满足过滤条件的 `session_id` 对应且
    存在的 JSONL 文件集合。
  - 无任何过滤条件且未给 `-s` 时：候选文件 = `sessions/` 下全部 `*.jsonl`（含未入库孤儿文件与
    `sub_` 文件）。
- 匹配方式（**保证命中内容可在 `cat` 中复现**）：
  - 预筛（两层，均保证不漏真实命中）：
    - `rg` 预筛 `rg_prefilter`：仅当 `candidate_logs > 64`、未指定 `-s`、`query.is_ascii()` 且
      `query_has_no_json_escape(query)`（不含 `"`、`\`、`/`、`< 0x20` 控制字符；排除 `/` 是因为
      RFC 8259 允许 `\/` solidus 转义使原始字节不含连续 `/`）时启用。启用后跑两次 `rg -l --null -a --no-config --no-messages --glob '*.jsonl'`（`-a` 防止撕裂/预分配文件里的 NUL 字节触发 `rg` 二进制检测整文件跳过；`--no-config` 忽略 `RIPGREP_CONFIG_PATH` 避免用户配置改预筛语义）：① `-F -i` 查 `query`；② `-F`（不带 `-i`）查字面两字节 `\u`，
      把含 `\uXXXX` 转义的文件并入候选集（覆盖 Go/PHP 把 `<` 等 ASCII 转义成 `\u003c` 的外部文件）。
      结果按 `--null` 的 `\0` 分隔解析 basename（文件名含空格/换行也不拆错）；任一 `rg` spawn 失败
      或退出码非 0/1 返回 `None` 退回全量扫描；非 ASCII 查询不用 `rg`（避免折叠差异）。
    - 字节预检 `raw_may_contain(raw: &[u8], query, needle_lower)`（读 `std::fs::read` 字节）：
      ① 查询含 JSON 转义字符 → `true`；② `raw` 含 `query.as_bytes()` 子串 → `true`；③ `raw` 含
      `\u` 子串（外部 `\uXXXX` 转义文件）→ `true`；④ `raw.is_ascii()` 且 `needle_lower` 为 ASCII
      → 按 ASCII 大小写不敏感子串判定；⑤ 其余（`raw` 含非 ASCII 字节）→ `true`，交给解析后的
      `first_match_field` 权威判定（覆盖 `K`→`k`、希腊 sigma 折叠、`\uXXXX` 等全部边界）。
  - 对每个候选文件读字节、过 `raw_may_contain` 后调 `parse_bytes` 得 `Transcript`，按 `items`
    的 `seq` 升序遍历，用 `item.first_match_field(&needle_lower, args.verbose, true)` 判定
    （`needle_lower = fold_lower(query)`；单字段只查前 64 KiB，字段与口径见上文统一匹配入口）。
  - 每个 item 只要任一字段命中即计 1 次命中（`matches` 累加），若当前已收集片段数 `< snippets`
    则生成 1 条片段（取**第一个**命中字段的命中点前后各 60 字符），记录 `seq`、`kind`、
    `tool_name`（`kind == tool` 时为工具名，否则为 `None`/`null`）。片段不做跨 item 去重、
    不需要再排序（本身即按 `seq` 升序产生前 K 条），处理完该文件即可释放其 `Transcript`。
- 排序与截取：把「`matches > 0` 的会话」收集为轻量摘要（`session_id`、`matches`、前 K 条片段、
  `active_at`），按 `active_at` 降序（并列按 `session_id` 降序）排序后截取前 `--limit`
  （默认 10，范围 `1..=100`）个会话。会话的 `title`/`origin` 从全量元数据表查（查不到时
  `title=null`、`origin="unknown"`）。`--snippets` 默认 3（范围 `1..=50`）。
- 预算装入与输出（总输出封顶 **14,000 字节**）：按会话顺序连续装入完整会话块（一个标题行 +
  其片段行，或 JSON 中一个完整会话元素字符串），用最终输出构造函数实测总字节数决定能装几个；
  若某会话整块放不下剩余额度则停止装入后续会话（若第一个会话就超 14 KB——默认 `snippets<=50`
  时单块上限约 50×160B≈8 KB 不会超——对超 50 条的大 `--snippets` 也先在单块内按片段连续装入
  到 12 KB 上限并标明该会话片段被截断）。
- 文本格式：
  ```
  sess_01MA9...  active 12-20 21:23  origin=user  matches=42 (showing 3)  title="..."
    #42  [tool shell]  …前面的命令 … calc_add … {"a":1234,"b":5678} …
  ...
  summary candidate_logs=<K> matched_sessions=<T> returned_sessions=<X> truncated_by_budget=<bool>
  yomi session cat <首个返回会话的session_id> --around <首个返回片段seq> --context 3 --tools [--verbose] [--grep <query若满足安全条件>]
  ```
  - 最后一行是纯可执行命令（`yomi session cat ...` 开头，无任何后缀注释）：恒带 `--tools`；
    `--verbose` 在原 `search` 用了 `--verbose` 时带上；`--grep` 由 `grep_flag_arg(query)` 生成：
    查询 ≤200 字节且无控制字符时完整内嵌（`shell_arg` 单引号包裹并转义 `'`，shell 安全，中文、
    空格、引号、`$()`、反引号均原样保留，配合 `truncate_field` 居中截断保证长字段命中点可见）；
    超长或含控制字符时取首个控制字符前、≤80 字节字符边界的非空前缀内嵌；仅当查询全为控制字符
    等极端情况返回 `None` 不带 `--grep`。末行只回读首个返回会话的首片段，文档提示其他会话/片段
    按 `#seq` 自行 `cat --around`。无命中会话时不输出 `summary` 后的命令行，只输出
    `No matches for "<query>" (candidate_logs=<K>).` 与 `summary ... returned_sessions=0`，exit 0。
  - `title` 在文本标题行截断显示到 60 字符，避免超长标题撑行。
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

- `[SESSION_ID]`：位置参数，省略时按统一 `resolve_session_id`（尊重 `-d`）解析。
- 范围参数（clap `ArgGroup::new("range").args(["tail", "from", "around"])` 互斥，多个同传 exit 2）：
  - 默认（不传范围参数）：等价 `--tail 30`。
  - `--tail N`：`N >= 1`（clap `value_parser` `1..`），窗口下界 `total.saturating_sub(N).saturating_add(1).max(1)`，
    窗口 `seq ∈ [下界, total]`（`total == 0` 为空窗口）。
  - `--from F [--to T]`：`F >= 1`；`--to` 声明 `requires = "from"`（`T >= 1`）；`T` 未给时取 `total`；
    运行时校验 `F <= T`（违反则 `clap::Error::raw(ErrorKind::InvalidValue, ...)` exit 2）；
    `F > total` 为空窗口；否则窗口 `seq ∈ [F, min(T, total)]`。
  - `--around S [--context K]`：`S >= 1`；`--context` 声明 `requires = "around"`，默认 3、
    值范围 `0..`；窗口 `seq ∈ [S.saturating_sub(K).max(1), S.saturating_add(K).min(total)]`；
    `S > total` 时为空窗口。
- 种类过滤 `--role <KIND>`：可重复，`KIND` 为 clap `ValueEnum`：`user|steer|interrupted|assistant|tool`。
  - 传了 `--role`：严格按 `--role` 集合（`--role tool` 不需要再加 `--tools`）。
  - 未传 `--role`：默认集合 `{user, steer, interrupted, assistant}`，传了 `--tools` 时加入 `tool`。
  - `pending` 仅当所属 assistant item 被选中且当前集合包含 `tool` 时纳入渲染与 `--grep` 匹配
    （不单独占 `seq`）；`thinking` 仅 `--verbose` 时纳入。
- `--grep <TEXT>`：`value_parser` 拒绝纯空白（exit 2）。用与 `search` 相同的
  `first_match_field`（口径 `include_thinking = opts.verbose`、`include_tools =
  opts.include_tools_fields()`，即选中集合含 `tool` 时含工具字段与 `pending`；单字段前 64 KiB），
  保证文本模式能复现匹配。`--role` 在渲染前去重（保持首次出现顺序）。
- 执行顺序固定：**按 `seq` 圈定窗口 → 种类过滤 → `--grep` 过滤得候选列表 `C`**
  （`matched = C.len()`，各项索引 `0..C.len()`，对应 `seq` 严格升序）→ 预算装配。

### 字段上限与截断算法

所有字节数为 UTF-8 字节数；切片用 `kernel::utils::strs::floor_char_boundary` 保证字符边界安全
（不改 `kernel::utils::strs` 现有函数）。

- `--max-bytes <B>`：默认 **12,000**；`value_parser` 允许 `0`（不限总预算）或 `>= 2000`
  （其余 exit 2）。`B > 0` 时严格保证最终完整输出 `out.len() <= B`。
- `--item-bytes <I>`：单条 `text` 或单条 `result` 的字节上限，默认 **2,000**；`value_parser`
  允许 `0`（不做单项截断）或 `>= 100`（其余 exit 2）。
- `FieldCaps` 结构（字段：`text`、`args`、`thinking`、`pending_max: usize`）：
  - `I > 0` 时基准值：`text = I`（同时作 `text` 与 `result` 上限）、`args = min(I, 500)`（工具 `args`
    与 `pending` 每项 `args` 共用）、`thinking = min(I/2, 800)`、`pending_max = pending_calls.len()`。
  - `I == 0` 时不做单项截断：`text`/`args`/`thinking` 取对应内容长度（下限 1）、`pending_max` 取列表长度。
  - `tool_name` 与 `call_id` 上限 `min(caps.text, 200)`，同样用 `truncate_field`（传 `grep_lower`
    使长 `tool_name` 命中居中保留），截断时分别记 `"tool_name"`/`"call_id"`。
  - `pending` 列表：当有 `grep_lower` 时先做稳定排序把含命中的调用排前（`sort_by_key` 稳定，
    防止 `pending_max` 缩放把排后面的匹配调用丢掉），再按 `pending_max` 取前若干项。每项 `name`
    按 `min(caps.text,200)` 截断、`args` 按 `args` 上限截断（均传 `grep_lower`）；`meta` 先放
    `subagent_session_id`（保证不被 8 键上限挤掉），再按 key 排序补足到共 ≤8 键（key 限 100B，
    `subagent_session_id` 值传 `grep_lower` 截断、其余值 `None` 截断），单值限 200B。有字段被
    截断或 `pending` 被减项时记入 `"pending_calls"`；全部截断标记名为
    `text`/`thinking`/`tool_name`/`args`/`result`/`call_id`/`pending_calls`。
  - 文本渲染中 `pending` 行的 `name`/`args`/`subagent` 值不做换行替换等改动匹配子串的处理，
    保证 `first_match_field` 命中的子串原样出现在文本块里。
- 单字段截断函数 `truncate_field(s, cap, needle_lower: Option<&str>) -> (String, bool)`：
  - 不变量：`out.len() <= cap` 恒成立；当 `needle_lower` 非空且字段前 64 KiB 内命中 `[ms, me)`
    且 `cap >= me - ms` 时，`out` **必含完整原文命中子串** `&s[ms..me]`。
  - `s.len() <= cap` 原样返回；`cap == 0` 返回空串。`max_marker = "...[+{s.len()}B]...".len()`。
  - grep 分支：`cap < mlen` 返回命中点起 `cap` 字节安全前缀；`cap > 2*max_marker` 且
    `cb = cap - 2*max_marker >= mlen` 时，用 `window_around` 在 `cb` 内围绕命中开窗并加两侧
    `...[+NB]...` 标记（每侧标记 ≤ `max_marker`，总长 ≤ `2*max_marker + cb = cap`）；其余
    `cap >= mlen` 情形直接 `cb = cap` 开窗不加标记。`window_around(s, ms, me, cb)` 先保留
    `kb = min(cb, mlen)` 向下对齐的命中字节 `kept_end = ms + kb`，剩余 `room = cb - kb` 按 30%
    给命中点前、70% 给 `kept_end` 后（`floor`/`ceil` 字符边界夹紧到 `[0, ms]` 与 `[kept_end, len]`），
    数学上保证 `ws <= ms`、`we >= kept_end`、`we - ws <= cb`。
  - 非 grep 分支（或无命中）：头 60% + 尾 40%，中间插 `...[+NB]...`；`cap <= max_marker` 时
    纯头部 UTF-8 安全切片。
- 块渲染纯函数 `prepare_out(item, caps, opts, grep_lower) -> PreparedOut`（derive `Clone`）：
  - 产出三种模式各自可直接拼接的精确片段：
    - `text`：完整 section 字符串（含 section 头、各字段正文、末尾空行；省略标记直接嵌在被截断
      字段内，不另打 `truncated` 文本行）。
    - `json`：`serde_json::to_string` 后的完整 message JSON 字符串（不含首尾数组括号与逗号）。
    - `jsonl`：完整的 `{"type":"message",...}\n` 一行字符串（含换行与外层字段名开销）。
  - 同时给出 `content_len`（本条正文字段 `text`/`result`/`args`/`thinking` 截断后字节和，供汇总
    `content_bytes` 使用）。

### 总预算装配（纯函数实测，无估算常数）

定义纯函数 `build_output(opts, session_id, title, total, unparsed_count, jsonl_bytes, wmeta,
cands_seq, slots, store, empty_note, include_next) -> String`（`slots[i] = Some(arena_idx)` 表示
候选 `i` 选用 arena 中哪份渲染块，`None` 表示未装入；`title` 内部限 100 原始字节）：
- `text` 模式：`build_output` 用各块的精确字符串拼接，并在被跳过的相邻块之间插入省略标记行
  `[omitted seq <lo>..<hi> by max-bytes]\n`（`<lo>..<hi>` 由 `selected` 中实际相邻两项之间的
  `C` 下标空隙直接算出，是精确未装入候选 `seq` 区间，天然连续），加上首行 header 与尾行
  `end ...` / 纯命令行。`content_bytes` 取各块 `content_len` 之和（先算好再拼首行，无自引用）。
- `json` 模式：把各块缓存的 JSON 字符串用 `,` 连接嵌入完整信封字符串（信封数值字段先从
  `selected` 与各 `content_len` 算出，再一次性格式化生成最终 `String`），永远闭合合法。
- `jsonl` 模式：header 行 + 各块缓存的 `message` 行直接拼接 + summary 行，每行独立完整 JSON。

装配算法（在 `assemble(sid, title, include_next) -> Option<String>` 闭包内执行；`B == 0` 时
直接全选 `C` 返回 `Some(build_output(...))`；`B > 0` 时执行）：
1. 基准 `FieldCaps` 渲染 `C` 各项块并缓存（记录每项 `base_caps`）。
2. 选择装入顺序（只决定尝试顺序，输出时 `selected` 始终按 `C` 下标升序）：
   - `tail`（含默认）：下标从 `C.len()-1` 递减到 0。
   - `from`：下标从 `0` 递增到 `C.len()-1`。
   - `around`：锚点下标 `a`（`C` 中首个 `seq >= S` 的项，若都 `< S` 则取最后一项；`C` 为空直接
     走空结果输出），尝试顺序为 `a, a-1, a+1, a-2, a+2, ...`（越界跳过）。
3. 试装循环：维护 `selected`（下标集合）与 `per_item_caps`（初始全为 `base_caps`）。
   按上面的顺序依次尝试把下一个下标 `i` 加入 `selected`（`blocked[side]` 标记的方向直接跳过）：
   - 先放入基准 `base_slots[i]` 调 `build_output` 实测（含当前 `include_next` 对应的补读命令行），
     若 `<= B` 接受并继续下一个。
   - 若 `> B`：把 `slots[i]` 暂置 `None`，对**这一项**的 `FieldCaps` 按整数缩放因子
     `scale ∈ [0, 1024]` 二分（各字段上限乘 `scale/1024`，`scale = 0` 时所有文本字段为 `""`、
     `pending` 为空列表，块只剩固定结构），每次用真实 `prepare_out` 重渲染该项并用
     `build_output` 实测总 `out.len() <= B`，记录满足条件的最大 `best_slot: Option<usize>`
     （初始 `None`，只有实测 `<= B` 才记录，`scale(0)` 超预算时保持 `None`）：
     - `best_slot = Some(bs)`：`slots[i] = Some(bs)`（与已装入项共存也实测 `<= B`），继续。
     - `best_slot = None`：`slots[i] = None`；若尚无任何已装入项则 `break` 结束装配（全 `None`
       走 `shown=0` 小输出）；否则 `blocked[side] = true`（`tail`/`from` 直接 `break`，`around`
       关闭该侧继续另一侧）。因此 `None` 只出现在两侧尾部，`omitted_ranges` 恒为 0～2 段连续区间。
4. 最终再算一次 `final_out = build_with(...)`，仅当 `final_out.len() <= B` 时返回
   `Some(final_out)`，否则返回 `None`。
5. 外层 `render_cat` 先试常规信封 `assemble(session_id, title, true)`；返回 `None`（含 `matched == 0`
   且常规信封装不下极端长 `session_id`/`title`）时改用精简信封参数
   `compact_sid = &session_id[..floor_boundary(session_id, 40)]`、`title = None`、
   `include_next = false` 重跑装配；仍失败（数学上 `B >= 2000` 不会到这步）保底返回精简空槽位
   字符串。`--max-bytes 0` 不受预算限制直接返回全量。`--role` 去重后 `--role` 最多 5 个值，
   防止重复 `--role` 撑爆 header 与补读命令行。

外包络说明：`selected` 的下标在 `C` 中连续（`tail` 为后缀、`from` 为前缀、`around` 为含锚点
的一段连续下标区间），因此省略区间在 `C` 中天然是 0、1（`tail`/`from`）或 2（`around`）段连续
`seq` 区间；当相邻候选间夹有被过滤消息时，区间端点仍是精确的未装入候选 `seq`，用 `--from lo
--to hi` 重放原过滤条件会恰好取回这些未装入候选。

### 文本模式格式细节

- 首行（单行紧凑）：
  `session <id前64字符> total=<total> window=<标签> range=<a>..<b> matched=<m> shown=<k> content_bytes=<CB>`
  （非默认的 `--tools`/`--verbose`/`--role`/`--grep` 以简短 `filter=...` 附在尾部，`--grep` 值最多
  显示前 40 字符；空窗口 `range=empty`、`matched=0 shown=0 content_bytes=0`）。
- section 头：
  - `## user #18 · 12-20 21:20:01`、`## assistant #19 · 12-20 21:20:03`（`steer`/`interrupted`
    用对应 `kind`；本地时间 `MM-DD HH:MM:SS`）。
  - 工具消息：`## tool shell #21 · 12-20 21:23:10 · err=false`，下接 `args: <...>` 与
    `result:\n<...>`。
  - assistant 段内的 `pending`（仅渲染 `tool` 时）接在该段正文后，每项一行
    `pending tool <name> (no result[, subagent=<subagent_session_id>]): <args>`。
- 尾行与纯命令末行：
  - 无预算省略（`B == 0` 或全部候选均装入）：最后一行是 `end shown=<k> matched=<m>`。
  - 有预算省略（1 段或 2 段）：倒数第（1 + 命令条数）行起先写
    `end shown=<k> matched=<m> omitted=<lo>..<hi>[, <lo2>..<hi2>]`，随后最后一行（2 段省略时为
    最后两行，各一条）直接写纯命令：
    - 1 段：`yomi session cat <id> --from <lo> --to <hi>` 加原 `--tools`（若包含 `tool`）、原
      `--verbose`、原去重后 `--role`（若有）、`grep_flag_arg` 生成的 `--grep`（若有）、非默认
      `--max-bytes`/`--item-bytes`（不含原范围参数与 `--context`）。重放原过滤条件，返回项属于
      未装入候选（`next_command_line_restores_omitted_candidates` 测试断言其为省略集非空子集
      且与已显示集不交）。
    - 2 段（`around` 左右各一段）：两条精简命令，每条只带 `--from <lo> --to <hi>` 和原 `--tools`
      （若包含 `tool`），不带 `--grep`/`--role`/`--verbose` 以控制行长；仅按区间翻页，可能混入
      被原过滤排除的消息（已在 `sessions.md` 说明）。
- 空结果（窗口为空或 `matched=0`）：首行照常打印（`shown=0 matched=0 content_bytes=0`），正文
  一行 `(no messages: <窗口超出 total=... / 过滤在窗口 seq a..b 内命中 0 条>)`，最后一行
  `end shown=0 matched=<m>`（`m` 为过滤后候选数，窗口为空或无命中时为 0），无纯命令行，exit 0。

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
  整数，其余为 `null`；`omitted_ranges` 为未装入候选的连续区间列表，长度 0～2。）
- `messages` 元素（扁平 snake_case，按 `seq` 升序；被过滤掉的不进数组）：
  - 必有：`seq`（整数）、`kind`（`user|steer|interrupted|assistant|tool`）、`ts`（RFC3339 UTC）、
    `text`（字符串，始终存在；`kind == "tool"` 或无文本时为 `""`）。
  - `thinking`：截断后 `thinking_out` 非空时存在（字符串）。
  - `tool`：仅 `kind == "tool"` 时存在：`{"name":"shell","call_id":"...","args":"...","result":"...","is_error":false}`。
  - `pending_calls`：仅按规则渲染且非空时存在：`[{"call_id":"...","name":"...","args":"...","meta":{...}}]`
    （`meta` 为空对象时省略该键）。
  - `truncated`：仅本条有字段被截断时存在（字段名数组，取值于
    `text`/`thinking`/`tool_name`/`args`/`result`/`call_id`/`pending_calls`）。
- `--format jsonl`（NDJSON，每行一个完整 JSON 对象，消息按 `seq` 升序）：
  - 首行 `{"type":"header", ...信封除 messages 外的字段...}`（含 `jsonl_bytes`，其中 `omitted_ranges` 为最终装配结果）
  - 中间每行 `{"type":"message", ...单条 message 字段...}`
  - 末行 `{"type":"summary","shown":k,"omitted_ranges":[...],"truncated_by_budget":bool,"content_bytes":CB}`

## `session btw` 与文档同步

- `yomi session btw <QUESTION>... [-s <SESSION_ID>]`：代码由 `commands/btw.rs` 迁入并保留 stdin
  读问题、订阅事件与 watchdog 逻辑；help 与 `yomi doc sessions` 写清三点边界：默认答案 ≤10 行；
  用目标会话模型与整段模型可见历史跑一次单轮请求（长会话单次输入开销大、已压缩会话只有摘要）；
  需要 daemon 在线。
- `yomi doc sessions`（`crates/cli/docs/sessions.md`）重写：开头给不超过 6 行的按目的选路说明：
  - 找关键词/工具调用：`session search "<词>"` → 直接复制输出最后一行命令回读。
  - 看最近进展/结论：`session cat <id>`（默认末 30 条、12,000 字节预算）。
  - 只要结论不要原文且 daemon 在线：`session btw "<问题>" -s <id>`。
  - 跨多个长会话核对：交给 `agent` 子代理读并要求短汇报；脚本处理一律用 `--format json` 或
    `jsonl`，不要正则切文本模式或直接 `cat` 原始 JSONL（并注明 shell 输出默认超 16 KB 会被外层
    留头尾砍中间，所以不要把 `cat --max-bytes 0` 直接打到管道里，应重定向落盘）。
  - 其余各命令用紧凑列表写清参数、默认值、互斥、`seq` 定义（含压缩/rewind 后重算与省略区间
    含义）、退出码与是否依赖 daemon；控制面命令与 `wait` 特殊退出码保留成一张小表。
- 同步更新仓库内引用旧写法的活文档与注释：`crates/cli/docs/debug.md`、`hooks.md`、`tools.md`、
  `docs/EXTENSIONS.md`、`crates/kernel/src/hook/mod.rs` 注释、`commands/session/search.rs` 与
  `cat.rs` 顶部注释（只改活文档/注释，不改历史 CHANGELOG）。
- `CHANGELOG.md` 在 `[Unreleased]` 加 1～2 条简短条目：`yomi session` 读取命令参数与坐标改为
  `seq` 体系（不兼容变更），顶层 `yomi btw` 移至 `yomi session btw`。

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
     - `seq` 跳过 `System`/`Internal` 严格为 `1..=total`；`pending_calls` 只认 `Role::Tool` 为已应答
       （构造同 `tool_call_id` 且共享 `MessageId` 的 `Internal` 占位行在 `Tool` 之后或之前的两种
       顺序，验证无 `Tool` 结果时进 `pending_calls` 且带 `subagent_session_id` meta，有 `Tool`
       结果时 `is_error` 取 `Role::Tool` 行的真实值不受 `Internal` 覆盖影响）；孤儿 `Tool` 不进 items。
     - 尾部坏 JSON 行计入 `unparsed_count` 且不 panic；任何输出不含 `signature` 与 base64；
       `kind == "tool"` 的 JSON `text` 为 `""`。
     - 字段截断（含中文/emoji/大量 `\n` 与 `"` 的 JSON 易转义膨胀文本）在 `truncate_field` 与
       整体 JSON 序列化后均满足预算；`--grep` 命中字段超上限时输出包含查询词。
     - 预算构造保证：`--max-bytes` 取 `2000`（及随机多组 `2000..50000` 值）配 `--item-bytes`
       `0`/`100`/`2000`，对满屏 `\u0001` 与 `"` 的恶意转义膨胀数据、多段长 `session_id`/`title`、
       多个 `pending_calls` 的极端输入，三种 `--format` 的最终 `out.len()` 全部 `<= max_bytes`，
       且 `json` 整体、`jsonl` 逐行 `serde_json` 解析通过；`selected` 下标连续、`omitted_ranges`
       长度 ≤2 且为真实未装入候选区间；1 段省略时的纯命令末行在 shell 里真跑能取回对应候选。
   - `sqlite_test.rs` / `list_test.rs`：`query` 的 `title_like` 大小写与 `%`/`_` 转义、SQL 下推
     `working_dir`（第 201 条以外的目录会话不漏、多值 `IN`、空 `vec![]` 返回空）、非 ASCII 标题
     精确子串与 ASCII 大小写折叠、`GLOB 'sub_*'` 不误排 `subX...`、`origins` 与 `parent_id` 过滤；
     只读工厂不跑迁移、
     不在缺失 `yomi.db` 时创建库文件（断言打开失败后磁盘仍无 `yomi.db`）；活跃 writer 未
     checkpoint 的 WAL 行只读可见且 `yomi.db` mtime 与字节不变；`AppStorage::new_read_only`
     不创建目录；`list` 默认排除子代理、`--origin subagent`/`--parent` 能列出；`active`（mtime）
     排序不受 `updated_at` 刷新影响；大 `--limit` 时 `text`/`json` 均 ≤14,000 字节且 JSON 合法。
   - `search_test.rs`：`-d` 真实过滤文件；只给 `-s` 时库不可读降级正常搜文件、给了 `-d`/`--origin`
     而库不可读时报错不返回假 `No matches`；含 `"`/`\` 的查询跳过 `rg` 预筛不漏文件；`sub_` 与
     前 1,000 名之外的会话有真实标题和 `active_at`；命中 assistant `pending` 参数或 tool result 时，
     最后一行经真 `/bin/sh` 取 argv 后 `--grep` 必在且回放输出含该 `--grep` 值（含中文/空格/
     单引号/`$()`/反引号注入查询、长 thinking）；非渲染 meta 字段不命中；`İ`/sigma/`K`/`\uXXXX`
     转义文件预筛不漏；撕裂非法 UTF-8 行跳过；末行不含 `next:` 或行尾括号注释；
     0 命中含 `candidate_logs` 且正常返回；大 `--limit`/`--snippets` 时输出 ≤14,000 字节且 JSON 合法。
   - `cat_test.rs` 与 clap 解析测试：位置参数与省略时 `-d` 生效；`cat` 传 `-s`/`--line`/`--raw`、
     多范围参数同传、`--context` 脱离 `--around`、`--max-bytes 1999`（非 0）、`--item-bytes 99`（非 0）、
     `--grep " "` 均 exit 2；`S=usize::MAX`、`N=usize::MAX` 时 `saturating_*` 计算不溢出 panic；
     `yomi btw` 报未知子命令 exit 2，`yomi session btw --help` 正常。
2. 仓库检查：`cargo fmt --all -- --check`、`cargo clippy --all-targets --all-features`、
   `cargo test -p cli session`、`cargo test -p kernel storage`，提交前 `just ci`。
3. 隔离端到端（三重隔离 `YOMI_DATA_DIR`/`YOMI_SOCKET`/`YOMI_CONFIG`，不碰生产 `~/.yomi`）：
   - 构造含 >200 个会话、`sub_` 子代理、共享 `MessageId` 的 `Internal` 元数据行、超长中文与大量
     引号转义工具结果、正文 `## ` 标题的隔离数据与本地 daemon，真 shell 跑 `list` → `search` →
     原样复制最后一行执行：验证输出无外层 `... [truncated] ...`、最后一行命令直接 exit 0 且含
     搜索词、各 `--format` 全部解析通过；验证 `cat`/`list`/`search` 在 daemon 停止时同样可用，
     且运行前后 `yomi.db` 主文件 mtime 与字节不变、目录下未新建 `app_data` 等目录（只读主文件
     无副作用；WAL/SHM 伴生文件可能被 SQLite 只读连接创建或更新）。
   - 模型对照复测（可选后续对照，本轮未执行；需真实模型调用预算）：在隔离 daemon 新会话里只给
     自然语言核验任务（不提示具体命令），观察 agent 是否直接走通 `search`/`cat`（不再位置参数误调
     `cat`、不再调 `list_messages` 过滤空、不再无谓另起 `yomi run` 子会话翻记录），对比修改前后
     工具调用轮数与工具结果字节数。`evals/task-ledger-e2e.sh`（依赖真实模型凭证）本轮也只做了
     `bash -n` 与静态审查、未实跑。

## 仓库外活引用同步（发版部署后执行）

只改会被未来 agent 当指令读取的活文件；`worklog/`、`diary/`、`archive.md`、`janitor/`、`dream/`、
历史任务评审文档只追加不改原文。严格顺序：**先让本机 `yomi` 二进制升级到含新命令的版本，
再更新下列指令**，避免新指令跑在旧二进制上。

1. 工作区 skills（`~/.yomi/workspace/.agents/skills/`）：`session-timeline-recovery/SKILL.md`
   （改用 `list` 的 `active` 排序、`search` 的 `seq` 与 `cat --around`/`--format json`）、
   `cron-audit/SKILL.md`、`recording-xiaomiao-digests/SKILL.md`。
2. 记忆活档案（`~/.yomi/memory/`）：`lesson.md` 中 5 处相关条目（`AGE` 失真规避改为默认 `active`
   排序说明、`^## ` 正则切块改为用 `--format json`/`jsonl` 等）；`knowledge/` 与 `friend/hrli.md`
   中仍作操作指引的引用逐条核对更新（历史叙述不改）。
3. janitor 与 cron prompt：
   - 改源文件 `~/.yomi/extensions/memory-system/prompts/janitor.txt:9` 后，通过正式 cron `update`
     同步数据库中 `ext:memory-system:janitor` 的 `action.content`（不直接手改生产 sqlite）。
   - 顺手通过 cron `update` 更新 paused 的 `daily-task-recap-baishui`（`cron_01M0VS045NM15BKCE0EH0YTWCQ`）
     中的旧命令写法；两条 `completed` 历史 cron 不动。
