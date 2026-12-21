# MCP 接入

yomi 内置模型上下文协议（Model Context Protocol，MCP）客户端，支持标准输入输出（Standard Input/Output，stdio）与流式 HTTP（Streamable HTTP）两种传输，把外部工具接入统一调用链（钩子、权限审批与按名批准、截断落盘、取消、`tool_blocklist`）。工具默认延迟暴露（`deferred`），经 `tool_search` 按需激活。本版只接工具（tools）原语；`config.toml` 侧配置见 `docs/CONFIG.md`。

## 配置文件

MCP server 只由插件目录里的 `<data_dir>/extensions/<目录名>/mcp.toml` 声明（默认 `~/.yomi/extensions/<目录名>/mcp.toml`）。`data_dir` 优先级：`YOMI_DATA_DIR` 环境变量 > `config.toml` 的 `data_dir` > 默认 `~/.yomi`（支持 `~` 展开）。文件支持注释，未知键忽略；不读项目目录下的配置，不监听文件变化。

- 目录即注册表：扫 `extensions/` 下非 `.` 开头的目录（允许指向目录的 symlink；非目录项与破损 symlink 跳过且不进 `config_error`，不可 stat 项记告警日志；不查 `ext.lock`，手放目录同样生效），只读其中的常规文件 `mcp.toml`（跟随 symlink 判目标，≤1 MiB，超限或非普通文件按该包文件错误处理）；无 `mcp.toml` 或 `servers` 为空的包跳过。`extensions/` 不存在按 0 个 server 处理；删掉某包的 `mcp.toml` 后热更即移除该包全部 server，删掉包目录即移除整个扩展。
- server 写在 `[servers.<短名>]` 下（接受顶层别名 `mcp_servers`、`mcpServers`）。**全局 server 名**：包内仅 1 个 server 时为 `<目录名>`（忽略短名）；≥2 个时为 `<目录名>-<短名>`。`yomi mcp list` 的 `name` 与合并表键均为全局 server 名，目录名建议 `[a-z][a-z0-9-]`。跨包算出相同全局名时，按目录名字典序（包内按短名字典序）保留先入库的一台，仅跳过后扫到的同名 server（同包其余照常），并记一条全局 `config_error`。
- 包级 `enabled`（默认 `true`）为 `false` 时该包所有 server 转为 `disabled = true`；合并快照的 `enabled` 恒为 `true`（`mcp list` 的 `enabled` 与 `path` 分别恒为 `true` 与 `<data_dir>/extensions` 路径）。
- `${VAR}` 与 `${EXT_DIR}` 支持 `"${VAR}"` 与 `"prefix-${VAR}-suffix"`，作用于 `command`、`args`、`env` 值、`url`、`headers` 值与 `cwd`（不含 `description`）。`${EXT_DIR}` 展开为 canonicalize 后的插件目录绝对路径，不查环境变量、不计入缺失变量与脱敏集。`${VAR}` 不支持默认值语法；`${}` 空名报错，未闭合 `${` 按字面量保留；缺失变量展开为空串并记该台 `config_error`。变量取自 daemon 进程环境；`config.toml` 的 `[env]` 启动时注入，属重启生效字段，改后须 `yomi daemon restart`。

### 传输与启动字段

下列字段的类型或取值不合法时，除另述外均记该 server 的 `config_error`。

- `type`：`"stdio"` 或 `"http"`（别名 `"streamable_http"`、`"streamable-http"`）；省略时按 `command`/`url` 推断（`command` 优先，两者都有按 `stdio`）。
- `command`（stdio 必填）：可执行文件或命令名，不经 shell，空白视为缺失，不做 `./` 隐式改写（包内程序用 `${EXT_DIR}` 写全路径）。`args`（默认 `[]`）：参数数组。`env`（默认 `{}`）：子进程额外环境表，可用 `[servers.<name>.env]` 子表。
- `cwd`（可选）：stdio 工作目录。显式配置时支持 `${VAR}`/`${EXT_DIR}`，相对路径相对插件目录解析（绝对路径直接用）并规范化（解析符号链接与 `.`/`..`），目录不存在或不可规范化记 `config_error`；成功后所有会话与预连共用该目录建池。未配置时按工作目录分池：会话调用用会话工作目录，预连（启动与 reload）、`reconnect` 与 `mcp test` 用 `<data_dir>/workspace` 默认池（非默认目录会话可能另建进程，默认池按 `idle_timeout_secs` 闲置回收）。启动子进程前目标目录不存在或不是目录时直接报错、不启动进程、不回退到 daemon 当前目录。
- `url`（http 必填）：须以 `http://` 或 `https://` 开头。`headers`（默认 `{}`）：HTTP 请求头表，值支持 `${VAR}`，全部标记敏感以防进入普通调试输出。

### 暴露、权限与超时字段

- `exposure`（默认 `"deferred"`，区分大小写）：`"deferred"`、`"direct"`、`"hidden"`。`level`（默认 `"caution"`，不区分大小写）：`"safe"`、`"caution"`、`"dangerous"`，不因 `readOnlyHint` 降为 `safe`。`disabled`（默认 `false`）：保留配置但停用。
- `startup_timeout_secs`（默认 `30`，钳 `1..=120`）：池内握手与首次 `tools/list` 总预算秒数（`mcp test` 另钳 `1..=45` 秒并加余量）。`call_timeout_secs`（默认 `60`，最小 `1`）：`tools/call` 无进展超时，进度通知重置计时；`tools/list` 单页超时取其 `1..=30` 秒值。`total_timeout_secs`（默认 `max(call_timeout_secs×4, 300)`，最小 `1`）：`tools/call` 总时长上限，续期不超此值。
- `idle_timeout_secs`（默认 `600`，`0` 不回收）：仅回收空闲 stdio 连接，有在途调用或拉 `tools/list` 不回收；HTTP 为复用会话与流式响应不做空闲回收。
- `protocol`（默认 `"2025-11-25"`）：`"2025-11-25"`、`"2025-06-18"`、`"2025-03-26"`、`"2024-11-05"` 走 `initialize`，`"2026-07-28"` 走 `server/discover`（Discover 流程）；握手钉住该版本，服务端回不同版本则握手失败。
- `description`（可选）：静态简介，取首个非空行（先 trim）。未配置或全空白时依次回退：同目录 `ext.toml` 的 `ext.description`（单 server 直接用；多 server 用 `<插件 description>: <短名>`）→ `MCP tools from server <全局 server 名>`。system prompt 的 `# Deferred tool namespaces` 段与未连接时的 `namespace_desc` 只用静态简介；`yomi mcp list` 的 `description` 字段在连接握手返回非空 `instructions` 时优先取 `instructions` 摘要。写入 `# Deferred tool namespaces` 段时折叠连续空白为单空格，单条截断到 250 字节内（含 `...`，中文约 82 字）；整段含标记与省略行严格不超过 4096 字节（放不下后续条目时以 `- ...` 省略行收尾；连 `- ...` 也放不下时直接省略该行，不截出半截条目）。

### 配置错误的两种粒度

- 单台 `config_error`：server 条目值非表或其字段类型/取值错误、短名全空白（`server name must not be blank`）、stdio 缺非空 `command`、http `url` 非 `http(s)://` 开头、`${}`/`${VAR}` 展开失败、显式 `cwd` 不存在或不可规范化等。错误显示在 `yomi mcp list` 的 `error` 字段（同时 `disabled` 时也显示，`state` 为 `disabled`）；该 server 不预连、不懒连、不被 `reconnect` 或 reload 激活，不进目录、搜索与静态命名空间，`mcp test` 拒绝为其建连。其余 server 正常生效，`yomi mcp reload` 退出码仍为 0。
- 单包文件失败：读取失败（`NotFound` 除外）、非常规文件或超 1 MiB、TOML 语法或顶层结构解析失败（含 `servers`/`mcp_servers`/`mcpServers` 多键同写、`enabled` 非 bool、`servers` 非表）时跳过该包全部 server（热更时关闭其旧 server），不应用半份配置；错误只含 `<目录名>/mcp.toml`、脱敏类别（TOML 语法错误附行列号），不含源码行或字段原值。错误汇入合并快照的全局 `config_error`（多包错误以 `; ` 连接），其他正常包照常热更生效；下一次无错误的热更自动清除全局 `config_error`。`extensions/` 根目录读取失败（`NotFound` 除外）同样只记全局 `config_error` 并给出空 `servers`（热更按空快照 diff）。

## 热加载入口与生命周期

热更入口共用 diff 规则：未变激活 server 保留连接（stdio 含 PID）与代际；新增或变更的激活 server 关闭其跨工作目录池的旧连接并并发预连（变更 server 在下次成功拉取前保留旧目录供懒连）；移除、`disabled` 或 `config_error` 的 server 关闭连接并移除运行项与目录。旧配置在途连接入池前复核配置与代际，过期连接关闭、不入池、不覆盖新配置。热更预连批预算 90 秒、并发度默认 4；未连上的记告警，不影响其他 server 或已提交快照，状态与原因见 `yomi mcp list` 的 `state`/`error`（连接失败且无活连接为 `error`）。

### 安装与卸载联动

- `yomi extension install` 预校验包内 `mcp.toml`（仅 install 执行的文件与格式检查，已装目录的 `list`/`remove` 不跑，也不受 `mcp` feature 开关影响）：存在时须为常规文件（跟随 symlink 判目标，破损 symlink 或目录拒绝）、≤1 MiB、合法 UTF-8 TOML，`servers`/`mcp_servers`/`mcpServers` 三键恰好出现其一且值为非空表（每项值为表，严于运行时对空表的跳过），顶层 `enabled` 若写须为 bool，否则拒绝安装、不改动目标槽位目录与现有 MCP 连接（失败 stdout 为空、退出非零）。单台字段级错误不在 install 硬拒，留给运行时记该台 `config_error`。已装后手改 `mcp.toml`（无论改成什么）不影响包归属识别与 `extension remove` 卸载；运行时按上文规则产生包级 `config_error` 或按跳过规则处理，health 按目录哈希规则变化（见 `yomi doc ext-pkg` 或扩展包文档）。
- `yomi extension install` 与 `yomi extension remove` 成功后自动热更 MCP（仅 `mcp` feature 开启时）：热更最长等锁 240 秒（覆盖重连等长持锁窗口），等锁超时未完成时不回滚安装结果、命令仍成功退出，同时记 daemon 告警日志，并在 RPC 报告的可选字段 `mcp_reload_warning` 返回说明（未超时则省略该字段），CLI 在 stderr 打印 `Warning: ...` 提示执行 `yomi mcp reload`（手动 reload 会按磁盘最新状态重新扫描收敛）。注意 install 若在复制换目录之后于挂载/init/cron 阶段失败，不触发自动热更，修好重跑 `install` 或手动 `yomi mcp reload` 收敛（diff 规则同上）。
- 不经 install 直接手放/手改 `<data_dir>/extensions/<目录名>/` 后，须执行 `yomi mcp reload` 或 `yomi daemon reload` 生效（运行期无文件监听）。
- 热更生效后，下一次模型请求前已把新工具同步进内存目录，`tool_search` 即可搜到（若初始未注册且未被 `tool_blocklist` 禁用会自动补注册；搜到加载的工具声明仍需下一次模型请求才可调用），无需重启 daemon 或另起会话。

### `yomi daemon reload`

`yomi daemon reload`（RPC `Reload`）重读 `config.toml` 并同时热更插件 MCP：

1. 先拿 `config.toml` 热更锁（上限 30 秒）；超时直接报错非零退出，不改状态、不记 `last_error`。
2. 锁内读盘解析 `config.toml`，校验仅重启字段与通道约束（含启动无通道却新增）；失败不改内存并记 `last_error`（整次拒绝，不进入 MCP 热更）。
3. 再拿 MCP 热更锁（上限 30 秒），持锁扫描 `extensions/*/mcp.toml` 生成合并快照并与内存快照比较：等锁超时拒绝整个热更（两快照均不变）；扫描所得全局 `config_error` 不阻塞流程，照常参与 diff（坏包旧 server 关闭，正常包应用）；与当前快照无差异立即放 MCP 锁，有差异持锁往下走。
4. 派生配置快照；通道有变化时做实例收敛，失败按旧配置回滚（回滚也失败则提示运行态可能不一致、建议重启）。
5. 全部通过后提交 `config.toml` 快照（如有变化）并应用 MCP 变更，随后放锁。

除第 1 步配置锁排队超时（不记 `last_error`）外，第 2–4 步失败（含第 3 步 MCP 等锁超时）均以裸文本（不加 `Configuration error:` 前缀）记内存 `last_error`；两类失败都非零退出并写 stderr、不改写 `config.toml` 文件、保持 `config.toml` 内存快照与 MCP 旧连接（第 4 步通道回滚也失败时运行态可能不一致，提示重启）。原因可用 `yomi daemon config` 查看。包级与单台 `config_error`（含汇入全局 `config_error` 的包错误）不阻塞整体热更，也不使 `daemon reload` 非零退出（通过 `yomi mcp list` 查看）。

输出：`config.toml` 与 MCP 快照均无差异时返回 `changed: false`、不动连接并输出 `Config unchanged; nothing to reload`；`applied` 含 `"mcp"` 输出 `MCP reloaded`；含非 `"mcp"` 段另输出 `Config reloaded` 与 `applied: <非 MCP 段列表>`（两份都改则两组都打印；`applied` 为空且非 `changed: false` 时打印 `Config unchanged`）。

### `yomi mcp reload`

`yomi mcp reload`（`mcp_reload` RPC）只重扫插件 `mcp.toml`，不拿 `config.toml` 锁：

- 先拿 MCP 热更锁（上限 30 秒）；超时返回 RPC 错误，CLI 非零退出、stdout 无输出，内存不改写。
- 锁内读盘生成合并快照并总是执行 diff 应用：正常包与未变 server 照常生效或保留连接，坏包旧 server 被关闭，合并后的全局 `config_error` 写入内存并随正常列表返回（RPC 正常返回）。若结果 `config_error` 非空，CLI 先打印该结果（`--json` 为合法 JSON，否则文本列表）再非零退出并写 stderr；下一次无错误热更清除该 `config_error`。
- 单台 `config_error` 隔离该台、应用其余，且顶层 `config_error` 为空，CLI 退出码 0。
- RPC 错误只来自等锁超时、`mcp` feature 关闭、daemon 未运行或传输失败。`--json` 与 stdout 规则见「CLI 与 RPC」。

## 配置示例

### stdio

```toml
# ~/.yomi/extensions/files/mcp.toml（单 server，全局 server 名为目录名 files）
[servers.inner]
type = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "${EXT_DIR}/data"]
exposure = "deferred"
level = "caution"

[servers.inner.env]
# 支持 ${VAR} 引用 daemon 环境变量，避免明文写密钥
EXAMPLE_TOKEN = "${EXAMPLE_MCP_TOKEN}"
```

### Streamable HTTP

```toml
# ~/.yomi/extensions/remote-docs/mcp.toml（单 server，全局 server 名为 remote-docs）
[servers.http]
type = "http"
url = "https://mcp.example.com/mcp?tenant=demo"
headers = { Authorization = "Bearer ${EXAMPLE_MCP_TOKEN}" }
protocol = "2025-11-25"
exposure = "deferred"
level = "caution"
description = "Example documentation search tools"
```

`EXAMPLE_MCP_TOKEN` 由 daemon 环境提供（启动环境或 `config.toml` 的 `[env]`）。不要把真实密钥提交进仓库。

Windows 注意：`command` 不经 shell 且按 `.exe` 解析，`npx` 这类 `.cmd` 包装脚本直接写 `"npx"` 会报找不到程序，需写 `command = "npx.cmd"`（或 `command = "cmd"`、`args = ["/c", "npx", ...]`）。

## 工具命名与暴露方式

工具名形如 `<命名空间>__<工具段>`，以 `命名空间 + "__"` 开头。下文短哈希均为 blake3 十六进制摘要的前 8 位：server 哈希输入为全局 server 名，工具哈希输入为全局 server 名、一个 NUL 字节（`0x00`）与原工具名依次拼接的字节。`yomi mcp list` 的 `namespace` 与 prompt 命名空间同名。

- 命名空间：server 段把非 ASCII 字母数字（`A-Za-z0-9`）、非 `_`、非 `-` 字符替换为 `_`。结果与全局 server 名一致、非空、不含 `__` 且不超过 32 字节时为 `mcp__<清洗段>`；否则为 `mcp__<清洗段前 32 字节>_<server 哈希>`（清洗段为空时取 `_`），避免不同 server 名清洗后拼名碰撞（如 `my.server` 与 `my_server`）。
- 工具名：工具段同规则清洗。与原工具名一致、非空、不含 `__` 且与命名空间拼接后不超 64 字节时为 `<命名空间>__<清洗工具段>`；否则为 `<命名空间>__<截断的清洗工具段>_<工具哈希>`（清洗段为空时取 `_`，否则按剩余预算截断）。工具名全为 ASCII、总长不超过 64 字节。例如 server `files` 的工具 `read` 为 `mcp__files__read`，命名空间 `mcp__files`。`agent.defer_tools` 与 `tool_blocklist` 匹配完整工具名。

| `exposure` | 首轮声明 | 可被 `tool_search` 搜到并激活 | 行为 |
|---|---|---|---|
| `deferred`（默认） | 否 | 是 | 初始不声明；调 `tool_search` 后下一次模型请求起声明 |
| `direct` | 是（目录可用后） | 不需要 | 目录可用后进声明列表，无需搜索 |
| `hidden` | 否 | 否 | 不声明，也不允许执行 |

下文「延迟开启」指 `agent.defer_tools` 非空或存在生效的 `deferred` MCP server（非 `disabled`、无 `config_error` 且 `exposure = "deferred"`）。

- 热更与旧会话：会话工具目录只增同步、不替换同名已注册工具定义（保留原 schema 快照）；新工具与改为 `deferred` 的 MCP 工具在下一轮请求前补进老会话工具目录。`level` 与 `exposure` 每次声明和执行前现读当前配置：改严 `level`、改 `hidden`、`disabled`、删除 server 或工具从对外目录撤回后，老会话下一轮停止声明、搜索与执行（句柄留在表里也按 `hidden` 处理；发送前还复查激活与撤回状态，目录规则见「连接池、重连、取消与协议细节」）。
- `tool_search` 自身属性与参数：权限 `level` 为 `safe`（任何 `auto_approve` 阈值下免审批），`exposure` 恒为 `direct`，不被 `agent.defer_tools`（含 `["*"]`）延迟。`query` 去首尾空白为空报 `query must not be empty`；`limit` 省略或 `null` 默认 8，正整数 `n` 取 `min(n, 50)`，其他值（`0`、负数、浮点、字符串等）报 `limit must be a positive integer`。
- 激活生效与未声明拦截：激活名单写入该工具结果消息持久化的激活记录，下一次模型请求才生效。同批与 `tool_search` 并排的未声明调用在钩子与权限检查前被拦截并落配对错误结果；`assistant` 工具调用记录不解锁。执行闸拒绝未声明工具时，仅当目标为 `deferred`、未被 `tool_blocklist` 禁用且当前会话已注册 `tool_search` 才提示先搜索，否则给通用未声明理由。
- `tool_search` 候选与选择：候选为当前会话运行实例内存工具目录中有效暴露 `deferred`、未被 `tool_blocklist` 禁用且输入 schema 可声明的工具（已加载与未加载都在池内，`hidden`/`direct` 不进）。按关键词相关性一次排序；精确命中指工具全名或末个 `__` 后短名与去空白 `query` 忽略 ASCII 大小写相等：
  1. 有精确命中的已加载工具，且最前未加载匹配非精确命中（含无未加载匹配）：只列出前 `limit` 条精确命中的已加载工具，提示可直接调用，不写激活记录。
  2. 否则有未加载匹配：取前 `limit` 个未加载工具写入激活记录并返回 `Loaded ...`（同批并行调用看不到本次刚解锁的）。
  3. 否则有已加载匹配（此时无未加载匹配且已加载中无精确命中）：列出前 `limit` 条已加载匹配并提示可直接调用，不写激活记录。
  4. 都无匹配（含候选池为空）：返回固定文本 `No matching tools found.`，不写激活记录。

- 结果文本与简介：第 2 种以 `Loaded <N> tools. They are available from your next call:`（`N=1` 时为 `tool`）开头并写激活记录；第 1、3 种以 `Matching tools are already loaded and available to call directly:` 开头，不写激活记录。两种首行之后都逐行输出 `- <工具全名>: <简介>`，简介取工具自身描述去首尾空白后的首行、最多 160 字符。
- 自身描述与 schema 规则：`tool_search` 描述固定（说明搜索延迟工具、下一轮生效、同批不可调、已声明工具无需搜索），不随候选改写。MCP 工具入参 schema 在入目录前先归一化：根非表按空表处理，`type` 恒置 `"object"`，`properties` 缺失或非表时补空表。目录构建与 `tool_search` 共用同一可声明校验：递归检查所有 `properties` 下的属性名（跳过 `const`/`enum`/`default`/`examples` 键下的子树），每个属性名须 1–64 字节且只含 ASCII 字母数字与 `_`/`.`/`-`；不合规工具不进目录（计入 `mcp list` 的 `skipped_tool_count`），也不进 `tool_search` 候选。
- 激活持久化与回退：只统计非内部角色消息上的激活记录。微压缩保留记录；全量压缩从清理后的模型可见历史汇总激活集写入摘要记录，使压缩后折叠结果与压缩前一致（孤立或无效工具结果的记录不因此固化）。回退到搜索之前与 `/clear` 随消息截断回收，JSONL 重载恢复（`hidden` 与 `tool_blocklist` 独立拦截），新会话不继承。
- `tool_blocklist` 与补注册：`agent.tool_blocklist` 为不区分大小写正则（非法正则跳过并告警），与 `agent.defer_tools` 一起在每个 `Agent` 实例创建时编译为策略快照，该实例存活期内（含存活期内 `/clear`）不变；热更这两项只对新会话、新建 `btw` 旁问及老会话下次重建 `Agent`（空闲 2 分钟退出、取消退出或 daemon 重启后再次唤醒）生效。`btw` 旁问每次取最新配置。创建 `Agent` 实例时 `tool_blocklist` 命中 `tool_search`（如 `"search"`）且延迟开启时，不注册、告警说明无法经它激活且不注入命名空间段——此时可把相关工具设为 `exposure = "direct"`，或调整 `tool_blocklist` 后新建会话（或等老会话下次重建 `Agent` 时生效）。同一 `Agent` 实例存活期内若初始无延迟工具未注册 `tool_search`、之后出现未被策略拦截的 `deferred` 工具，会在下一轮模型请求前自动补注册。
- `# Deferred tool namespaces` 段：在延迟开启、`tool_search` 未禁且静态命名空间非空时注入（只延迟内置工具而无 `deferred` MCP server 时列表为空、不注入，靠 `tool_search` 自身描述引导）。条目按命名空间名排序去重，简介取静态 `description` 或默认简介（不混握手 `instructions` 与连接状态），未连上的生效 `deferred` server 也列出，`direct`/`hidden` 不列。该段随 `Agent` 实例的 system prompt 固定（实例存活期内不重写以保缓存前缀）；老会话在下次重建 `Agent` 时按最新配置重写 system prompt，新会话、`btw` 旁问与 `yomi rpc preview_system_prompt` 预览每次带最新段。`tool_search` 只搜当前会话运行实例已同步到内存目录的工具（纯内存匹配，不触发建连），不受该段更新时机影响（未拉过目录的 server 只在简介出现、搜不到工具）。

## 延迟加载的模型兼容性与取舍

延迟激活在客户端完成，与 `exposure` 是否 `deferred` 相互独立，不要求模型原生支持增量声明协议：

- 线上声明格式由 `models[].tool_support`（默认 `"auto"`）决定。请求使用顶层全量 `tools` 时（`"none"`、`"auto"` 未开启延迟或未命中白名单，或 `"system_tools"`/`"tool_search"` 当次无增量内容），激活工具作为普通函数定义进入下一轮顶层 `tools`，任何支持函数调用的模型都能用。中途连上的 `direct` 工具下一轮进入声明与基础工具集（当轮列表变化影响前缀缓存，要求缓存稳定优先 `deferred`）；已激活工具退出当前声明集（非加性收缩）时，增量模式当次首发前直接按顶层全量 `tools` 构建（不多付往返，不发增量项、占位工具或增量请求头，详见 `docs/CONFIG.md`）。
- `"auto"` 只在延迟开启时按已验证的 provider、域名与 `model_id` 白名单选择增量格式（白名单见 `docs/CONFIG.md`），未开启延迟或未命中白名单用顶层全量 `tools`，因此未配延迟工具的用户请求格式不因 `"auto"` 改变。有效模式按 `Agent` 实例创建时的延迟开启状态固定（`btw` 每次求值），避免中途切换声明位置。增量遇响应头 HTTP 400 自动用顶层全量 `tools` 重发一次，仅重发 2xx 记入进程内共享缓存（跨请求、会话、子代理与旁问共享，daemon 重启清空）。HTTP 200 不代表遵循增量：DeepSeek 对 `system_tools` 返回 200 但忽略增量、400 降级不触发，故 `"auto"` 不为 DeepSeek 或非 Kimi 官方域名开启 `system_tools`。
- 何时选 `direct` 或 `deferred`（纯文本模型不能调工具）：模型工具调用或主动搜索能力弱时优先保证可用，常用 server 设 `exposure = "direct"`（或缩小 `agent.defer_tools`）；模型能正常使用 `tool_search` 时，小工具池短任务且更在意单次总 token/延迟可设 `direct`（搜索往返重发的前缀可能超过省下的 schema token），其余情况（工具多、schema 大、多轮会话或在意前缀缓存稳定）保持 `deferred`。

## 权限、钩子与工具结果

- 声明检查与审批链：声明检查在 `pre_tool_use` 钩子与权限检查前；权限审批、完整工具名批准记忆（如 `mcp__files__write_file`）、超时取消与落盘复用内置链。
- 审批阈值：工具 `level` 不超 `auto_approve` 阈值（`safe` < `caution` < `dangerous`，默认 `"safe"`），或不超该工具已记住的批准级别时免审批；`auto_approve` 为 `"safe"` 时 `caution` 与 `dangerous` 均需审批。
- 无头 `yomi run` 审批：对进入权限询问的调用立即应答，仅本次运行 `auto_approve` 为 `"dangerous"`（`--yolo`、`--auto-approve dangerous` 或 `config.toml` 设 `auto_approve = "dangerous"`）时批准，否则自动拒绝。只放行 `caution` 用 `--auto-approve caution`（或 `config.toml` 设 `"caution"`），不必用 `--yolo` 连 `dangerous` 一起放行。
- 结果映射：`isError = true` 为工具错误；非空文本块保留（空文本忽略）；嵌入文本资源输出 `[resource: <uri>]` 加换行与文本；音频输出 `[audio omitted: <mime>, <字节数> bytes]`；非图片二进制输出 `[binary resource: <uri> (<mime>), <字节数> bytes]`（`mime` 默认 `application/octet-stream`）；resource link 输出 `[resource link: <name> (<uri>)]`（非空白描述追加 ` — <描述>`）。没有非空文本块与嵌入文本资源文本时补上 `structuredContent` 的 JSON 文本；最终列表仍空则输出 `(no output)`。占位说明文本不算正文，不阻止该兜底。
- 图片块与 `image/` 资源 blob 先 base64 解码查大小（上限 10 MiB），要求声明 `mimeType` 属于 `image/png`、`image/jpeg`、`image/gif`、`image/webp` 且等于魔数嗅探结果（SVG、BMP 与声明不符的不进模型请求），再像素解码校验并重编码为 data URL（阻塞线程池执行）。失败转 `[Image unavailable: ...]` 文本不出图，避免坏图入历史致后续每轮 HTTP 400。单结果最多保留 10 张校验通过的图片（只计通过者），超出在 base64 解码前转 `[Image omitted: per-result image limit of 10 reached]`。
- 大文本按 `agent.max_tool_output_length`（默认 30000 字节）超限落盘留头尾。

## 连接池、重连、取消与协议细节

- 池与懒连：HTTP 按 server 跨会话共享；stdio 按 `(server, 规范化 cwd)` 分池，同池键并发只建一条连接。启动预连并发默认 4，初始失败约 5 秒、30 秒各重试一次（成功即停）。目录已有工具的 server（曾成功 `tools/list`）在连接全断后可由模型调用其已可用工具懒连；从未拉取目录的 server 目录无工具，模型与 `tool_search` 都看不到，须先 `yomi mcp reconnect <name>`（或修改该 server 配置后成功热更、重启 daemon；仅热更未变配置不会重连它）拉目录。
- 分页：`tools/list` 计入活跃计数不被空闲回收，单页超时 `1..=30` 秒且不超总截止，首次握手与拉目录共享 `startup_timeout_secs`。游标重复/成环报错；最多 64 页，超限保留已收集目录并告警截断。
- `list_changed` 与撤回：通知按 `(server, 连接 id)` 记脏集合去重并唤醒任务，防抖合并后取批次，由单事件循环有界并发刷新整批、等完成再处理下一批；同连接拉取串行，不丢非重复触发。只重拉来源连接，失败保留旧目录，`tools/list` 不走调用重试。server 对外目录合并存活池连接与在途额外连接目录去重（无活连接或重连/热更预连失败时保留旧目录供懒连，下次成功拉取后整体替换）。不在对外目录或 server 未激活即 `hidden`；仍在目录但目标连接最近一次成功 `tools/list` 已不含它时，发送前报不可用不发请求（其他目录进程没列不误拦）。
- 重发与 404：交传输层前失败（如连接被回收）且未取消最多自动重连一次（前查取消、激活、`hidden`、撤回）；交传输层后超时、断线、HTTP 404 均不重发（关闭了过期自动重建重发；服务器发送事件（Server-Sent Events，SSE）断流只重连事件流不重发工具请求）。404 或流内会话过期使当次报错并关闭池内连接，下次全新调用发送前重新握手取新会话。
- 取消：入口、重连与发送前检查取消，已取消不发出；等待时取消优先，取消后发 `notifications/cancelled` 清本地在途，任务被强杀也在清理时补发；主动取消不重连。

## 凭据脱敏

- 集合与替换：字节 ≥4 的 `env`/`headers` 值（含首个空白后剩余段、首个 `=` 后值段，去空白后各段也须 ≥4 字节）、≥4 字节 `${VAR}` 展开值、URL 密码（≥1 字节）与 query 值（≥4 字节）按长度从长到短换成 `***`；`Bearer <token>` 换成 `Bearer ***`；URL 的 query、密码、片段一律剥除。HTTP 错误在进入协议库与日志前剥掉错误 URL 的 query、片段、密码。stderr 先对覆盖窗口完整缓冲脱敏（含边缘截断片段）再截末 2048 字符。
- 边界：配置调试输出不含 `args`/`env`/`headers` 的值、`url` 或 `command` 原值（只暴露键名、长度或是否存在等元信息）；TOML/类型错误不含引号内值与源码行。错误离开连接/管理边界、进入 `yomi mcp list` 输出与工具错误结果（`isError = true`）输出前均脱敏；正常业务文本不做全文脱敏，server 新生成且不在集合、不符 `Bearer` 模式的密钥不保证识别。

## 环境变量与进程收尾

- 子进程先清空继承环境，只注入白名单加 `env`：Unix 含 `PATH`、`HOME`、`USER`、`LOGNAME`、`SHELL`、`TMPDIR`、`TEMP`、`TMP`、`LANG`、`LC_ALL`、`LC_CTYPE`、`TERM`、`XDG_CACHE_HOME`、`XDG_CONFIG_HOME`、`XDG_DATA_HOME` 与大小写代理变量；Windows 另含 `SYSTEMROOT`、`COMSPEC`、`PATHEXT`、`USERPROFILE`、`APPDATA`、`LOCALAPPDATA`、`PROGRAMFILES`、`PROGRAMDATA`（键名大写归并以便 `env` 覆盖）。其余变量用 `${VAR}` 显式传入。
- stdio 在独立进程组（Windows Job Object）运行。正常关闭先关传输与标准输入等待，再整组 SIGTERM 按组存活等宽限（已建连关闭或停机最多 3 秒，主进程先退也为组内后代保留宽限；握手途中取消或停机导致握手失败等未进入已建连收尾的进程组宽限为 1 秒），最后残余 SIGKILL 并回收；Windows 直接强杀整组。
- 子进程组带同步兜底清理：进程异常中止或退出、握手或收尾被取消/中止时同步对进程组发 SIGKILL，清理可能遗留的后代。池内、未入池在途与 `mcp test` 临时连接都挂 daemon 停机信号：`yomi daemon stop`、强停与内核停机取消触发全部连接关闭并在统一预算内等收尾，超预算后台任务显式中止。

## CLI 与 RPC

`yomi mcp` 各子命令都要求 daemon 在运行（未运行非零退出，不自动拉起）：`list`/`test`/`reconnect`/`reload` 经 MCP RPC，`add` 在本地生成临时包后调扩展安装 RPC。除表内「先打印再非零」外，失败一律 stdout 为空、原因在 stderr、非零退出（`--json` 同；正常输出 `--json` 为合法 JSON，`reconnect` 输出文本列表）。`state`：`connecting`（建连/拉目录）、`ready`（有活连接）、`error`（失败，`error` 给原因）、`disabled`（停用）、`closed`（未连接待懒连）。

| 命令 | 作用 | 退出码（除注明外 RPC 错误非零） |
|---|---|---|
| `yomi mcp add <name> [--description <文本>] [--env K=V]... -- <cmd> [args...]` 或 `--url <URL>` | 生成含 `ext.toml` 与 `mcp.toml`（`[servers.main]`）的最小扩展包并安装，server 名即 `<name>` | 安装成功 0；参数非法或安装失败非零（失败 stdout 空） |
| `yomi mcp list [--json]` | `extensions` 目录路径、`enabled`（恒 `true`）、全局与单台错误、状态、命名空间、`description`（握手 `instructions` 摘要优先，否则静态简介）、工具数、跳过工具数等 | 0（含单台或全局 `config_error`） |
| `yomi mcp test <name> [--json]` | 临时连接探测后关闭（不动池内连接），输出工具、版本、耗时、错误与 stderr 尾 | 拿到报告 `ok=false`（含 `config_error`）先打印报告再非零；server 不存在直接非零 |
| `yomi mcp reconnect <name>` | 关闭该 server 连接按内存配置重建，打印文本列表 | 成功 0；空白名、不存在、停用、`config_error`、连接失败、180 秒超时非零 |
| `yomi mcp reconnect --all` | 有界并发重连启用且无 `config_error` 的 server（与名字互斥，无名须加 `--all`） | 拿到锁后尽力完成退出 0（单台失败/180 秒批超时记告警并在 `state`/`error` 体现）；等锁超时非零 |
| `yomi mcp reload [--json]` | 重扫插件 `mcp.toml` 热更并打印列表 | 0（含单台隔离错）；有全局 `config_error`（坏包等）先打印结果再非零 |

- `mcp add` 参数：`<name>` 须匹配 `[a-z][a-z0-9-]` 且 ≤32 字符；`--url`（trim 后须以 `http://` 或 `https://` 开头，写入 trim 后值）与 `-- <cmd>`（首元素非空白，按原值写入）恰好二选一；`--env KEY=VALUE` 可重复、仅限 stdio（按首个 `=` 拆分，key 非空且不 trim，value 可空或含 `=`，重复 key 后者覆盖前者）；`--description` trim 后非空白、安装时校验 ≤256 字符（写入 `ext.description` 的 trim 后值）。生成的包版本为 `0.1.0`，`--description` 缺省为 `MCP server <name>`，server 未写 `exposure`/`level` 走默认 `"deferred"`/`"caution"`。`mcp add` 不支持自定义 HTTP 请求头；需要时在 `mcp add` 生成的扩展包内文件 `<data_dir>/extensions/<name>/mcp.toml` 加 `[servers.main.headers]`（如 `Authorization = "Bearer <token>"` 或 `"Bearer ${MCP_TOKEN}"` 引用 daemon 环境变量）并执行 `yomi mcp reload`（`${VAR}` 展开规则见上文）。

- JSON 字段：文本首行为 `MCP dir: <扩展目录>`；`mcp list --json` 顶层为 `enabled`（恒 `true`）、`path`（`extensions` 目录路径）、`servers`、`config_error`；`servers` 每项含 `name`、`namespace`、`description`、`exposure`、`level`、`state`、`tool_count`、`skipped_tool_count`、`error`、`transport` 等（单台 `config_error` 在 `error`，不含工具声明数组）。`mcp test --json` 含 `ok`、`server_name`、`protocol_version`、`latency_ms`、`tool_count`、`tools`、`skipped_tools`、`error`、`stderr_tail` 等（`tools` 项含 `name`/`tool_name`/`description`）。
- 边界：`mcp test` 拒绝为 `config_error` server 建连（给 `ok=false` 报告），但允许探测 `disabled = true`（含包级 `enabled = false` 转成的 `disabled`，纳入停机跟踪）；运行期预连、懒连与调用严格拦截 `disabled`。`reconnect` 空白名由后端拒绝（CLI 不单独预检，`" "` 也非零且不触发全量）；不带名不加 `--all` 参数解析报错非零。
- 超时预算：客户端 RPC 超时均大于服务端最坏耗时之和，正常等待不会先被客户端超时打断；超时后 daemon 后台可能仍在收尾，重试前先 `yomi mcp list`。预算构成（服务端最坏约值，客户端预算）：
  - `mcp test`：约 108 秒（建连上限 55 秒含握手钳 `1..=45` 秒与 10 秒余量，拉目录 30 秒，关闭约 23 秒为 15+8 秒），客户端 120 秒。
  - `mcp reload`：约 143 秒（等锁 30 + 关闭约 23 + 预连批 90 秒），客户端 300 秒。
  - `yomi mcp reconnect`（含 `--all`）：约 210 秒（等锁 30 + 批次 180 秒，批次内已含关闭），客户端 300 秒。
  - `yomi daemon reload`：服务端合计约 293 秒（配置锁 30 + 通道应用/回滚各 60 + MCP 热更约 143 秒），客户端 360 秒。
  - `extension install` / `extension remove`（含 `yomi mcp add` 内嵌的 install）：单次服务端最坏约 653 秒（clone 180 + init 120 + MCP 热更约 353＝等锁 240 + 关闭约 23 + 预连批 90，remove 无 clone/init 更短），另加 60 秒本地 IO 余量预算，客户端统一 900 秒（15 分钟）。若因其他慢 install 持有注册表锁排队导致超时，重试前先查 `yomi extension list` 与 `yomi mcp list` 确认后台状态。

- feature 门控：`mcp` 是 `kernel` crate 的 Cargo feature（默认开；`cli` crate 无 `[features]` 段，`cargo build -p cli --no-default-features` 不会关闭它，须在依赖配置中关闭 `kernel` 的 `mcp` feature）。关闭后 `mcp list`/`test`/`reconnect`/`reload` 仍保留并返回 `mcp feature disabled` 配置错误，CLI 非零退出且无 stdout 成功结果。`mcp add` 只走扩展安装：在无 `mcp` feature 的 daemon 上仍会安装扩展包并提示 `yomi mcp list`，但不加载 MCP server、不产生 `mcp_reload_warning` 告警，随后执行 `yomi mcp list` 报 `mcp feature disabled`。

- 版本混跑：wire 协议版本保持 36 不变。v0.13.25 CLI（同为 wire 36）连接新版 daemon 时：`mcp list` 文本首行标签仍显示 `MCP config:`（路径已是扩展目录）；`mcp reload` 遇到包级全局 `config_error` 仍报 `previous configuration kept`（实际正常包已生效，不是保留旧配置）；`extension install`/`remove` 客户端仍在 30 秒超时断开（daemon 后台继续执行）且不显示热更告警（旧客户端忽略报告新增的 `mcp_reload_warning` 字段，不报错；v0.13.25 尚无 `mcp add` 子命令）。升级 daemon 后请同步升级 CLI 并重启 GUI。

## 本版未实现的范围

- OAuth 授权（HTTP 认证现用 `headers` 静态令牌或 `${VAR}`）。
- 独立 `resources`/`prompts` 接口（工具结果内嵌 resource 仍映射）。
- `sampling`（server 请求模型）与 `elicitation`（server 索要输入）。
- MCP `tasks` 长任务（返回 `tasks`/`elicitation`/`sampling` 结果时报不支持错误）。
- 旧版 HTTP+SSE 传输（SSE 仅作 Streamable HTTP 响应流正常使用）。
- 项目级 MCP 配置与 GUI 配置面板。
