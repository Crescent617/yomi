# MCP 服务器配置

模型上下文协议（Model Context Protocol，MCP）客户端由 `kernel` crate 的 Cargo feature `mcp` 门控（默认开；`cli` crate 无同名 feature），只接外部 server 的工具（tools）。MCP server 只由插件目录里的 `mcp.toml` 声明。`config.toml` 配置见 `yomi doc config`，扩展包见 `yomi doc ext-pkg`。

## 包内 mcp.toml 与字段

扫描 `<data_dir>/extensions/<目录名>/mcp.toml`（`<data_dir>` 取 `YOMI_DATA_DIR` > `config.toml` 的 `data_dir` > `~/.yomi`）。目录即注册表（不查 `ext.lock`，手放目录同样生效），不监听文件变化，改后须热更；`.` 开头目录、非目录项与破损 symlink 跳过（不进 `config_error`，不可 stat 项记告警日志）。server 写在 `[servers.<短名>]`（别名 `mcp_servers`、`mcpServers`）。

- 全局 server 名：包内仅 1 个 server 时为 `<目录名>`（短名忽略）；≥2 个时为 `<目录名>-<短名>`。跨包算出相同全局名时，按目录名（包内按短名）字典序保留先入库的一台，仅跳过后扫到的同名 server（同包其余照常），并记一条全局 `config_error`。目录名建议 `[a-z][a-z0-9-]`。
- 包级 `enabled = false` 等价于该包所有 server `disabled = true`；单个 server 用 `disabled = true` 停用。

```toml
# <data_dir>/extensions/fsdemo/mcp.toml
[servers.local]
command = "python3"
args = ["${EXT_DIR}/server.py"]
env = { TOKEN = "${FS_TOKEN}" }

[servers.remote]
type = "http"
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer ${MCP_TOKEN}" }
```

上例全局 server 名为 `fsdemo-local`、`fsdemo-remote`。Windows 下 `command` 不经 shell，`npx` 需写成 `"npx.cmd"`（或 `command = "cmd"`、`args = ["/c", "npx", ...]`）。

| 字段 | 默认值 / 取值 | 说明 |
|---|---|---|
| `type` | `"stdio"` 或 `"http"` | 别名 `streamable_http`/`streamable-http`；省略按 `command`/`url` 推断（`command` 优先） |
| `command`/`args`/`env` | stdio 必填 / `[]` / `{}` | `command` 不经 shell；包内程序用 `${EXT_DIR}` 写全路径；`env` 可用内联表、点号键或 `[servers.<name>.env]` |
| `url`/`headers` | http 必填 / `{}` | `url` 须 `http(s)://` 开头；`headers` 值按敏感信息处理 |
| `cwd` | 未设（按目录分池） | 支持 `${VAR}`/`${EXT_DIR}`；相对路径相对插件目录解析并规范化，失败记 `config_error`；配后共用该池 |
| `exposure` | `"deferred"` | 区分大小写：`"deferred"`/`"direct"`/`"hidden"`（见「工具暴露与 tool_search」） |
| `level`/`disabled` | `"caution"` / `false` | `level` 不分大小写取 `"safe"`/`"caution"`/`"dangerous"`，不因 `readOnlyHint` 降级 |
| `startup_timeout_secs` | `30`（1..=120） | 握手与首次拉目录共享秒数（`mcp test` 钳 1..=45） |
| `call_timeout_secs` | `60`（≥1） | `tools/call` 无进展超时、进度通知重置；拉目录单页取其 1..=30 秒值 |
| `total_timeout_secs`/`idle_timeout_secs` | `max(4×call,300)`/`600` | 调用总上限（≥1）/仅 stdio 空闲回收秒数（`0` 关；HTTP 不按空闲回收） |
| `protocol`/`description` | `"2025-11-25"`/自动 | `protocol` 另可选 `"2024-11-05"`、`"2025-03-26"`、`"2025-06-18"`、`"2026-07-28"`；简介取首个非空行 |

- 静态简介 `description` 取值：先取 server `description`（首个非空行），未写则取同目录 `ext.toml` 的 `ext.description`（单 server 直接用；多 server 用 `<插件 description>: <短名>`），再缺省 `MCP tools from server <全局 server 名>`。system prompt 的 `# Deferred tool namespaces` 段只用静态简介；`yomi mcp list` 的 `description` 在 server 握手返回非空 `instructions` 时优先显示 `instructions` 摘要。
- `cwd` 未配时按目录分池：会话用会话目录，预连/reload/`reconnect`/`test` 用 `<data_dir>/workspace`；运行期目录非目录报错不启动、不换目录。`idle_timeout_secs` 只回收空闲 stdio。
- `${VAR}` 与 `${EXT_DIR}` 作用于 `command`/`args`/`env` 值/`url`/`headers` 值/`cwd`（不含 `description`）。`${EXT_DIR}` 为插件目录规范化绝对路径，恒可展开；`${VAR}` 取 daemon 环境，不支持默认值语法，`${}` 空名报错，未闭合 `${` 按字面保留，缺失变量记该台 `config_error`（`config.toml` 的 `[env]` 启动时注入，改后须 `yomi daemon restart`）。
- 命名 `<命名空间>__<工具段>`：各段非 `[A-Za-z0-9_-]` 字符换 `_`，短哈希为 blake3 十六进制前 8 位（server 哈希输入为全局 server 名，工具哈希输入为全局 server 名、NUL 字节 `0x00` 与原工具名依次拼接）。清洗段与原名一致、非空、不含 `__` 且 ≤32 字节时命名空间为 `mcp__<清洗段>`，否则 `mcp__<清洗段前 32 字节>_<server 哈希>`（清洗段为空时取 `_`）；工具段满足「与原名一致、非空、不含 `__`」且拼入后总长 ≤64 字节时不加哈希，否则截断加 `_<工具哈希>`（总长 ≤64 字节，清洗工具段为空时取 `_`）。
- 脱敏：脱敏集含 ≥4 字节的 `env`/`headers` 值、首个空白后与首个 `=` 后去空白子段（子段也须 ≥4 字节）、≥4 字节的 `${VAR}` 展开值与 URL query 解码值，以及 ≥1 字节的 URL 密码。文本命中按字节长度从长到短换 `***`（`Bearer <token>` 形式换 `Bearer ***`）；低于上述各自阈值的值不做精确替换，但 `Bearer` 形式替换与 URL 清理仍生效。只处理错误文本、`isError` 文本块与 stderr（先脱敏再截末 2048 字符），正常业务文本不脱敏；URL 本身剥除密码/query/片段，调试输出不含 `args`/`env`/`headers` 值与 `url`/`command` 原值。

## 错误与热更

- 错误隔离：单包 `mcp.toml` 读取失败（`NotFound` 除外）、非普通文件、超 1 MiB，或 TOML 语法/顶层结构解析失败（含 `servers`/`mcp_servers`/`mcpServers` 多键同写、`enabled` 非 bool、`servers` 非表）只跳过该包（热更时关闭其旧 server），脱敏错误汇入顶层全局 `config_error`（含 `<目录名>/mcp.toml` 与脱敏类别，语法错误附行列号，不含源码行与字段值），其余包正常生效，下次无错误热更自动清除。`servers` 内单台值非表或字段非法记该台 `config_error`（在 `yomi mcp list` 的 `error` 显示），该台不预连/懒连/进目录与搜索，`test`/`reconnect` 拒绝建连，不影响其他 server，也不使 `reload` 退出非零。无 `mcp.toml` 或 `servers` 为空（缺省或空表）的包忽略。
- 热更 diff：未变 server 保留连接（stdio 含 PID）与代际；变更/新增关旧预连新（批 ≤90 秒、并发默认 4，单台失败记 `state`/`error`，变更 server 旧目录保留到下次成功拉取供懒连）；删除/停用/配置非法（`config_error`）server 关连清目录。`list`/`test`/`reconnect` 只读内存，改磁盘须先热更。
- 安装联动：`yomi extension install` 与 `yomi extension remove` 成功后自动重扫并 diff 应用（仅 `mcp` feature 开启时）；热更最长等锁 240 秒，超时未完成仅记 daemon 告警、不回滚安装结果，命令仍成功退出，同时 RPC 报告带可选 `mcp_reload_warning`、CLI 在 stderr 打印 `Warning:` 提示执行 `yomi mcp reload`（install 换目录后在挂载/init/cron 阶段失败则不触发自动热更，重跑 install 或手动 reload 收敛）。install 预校验包内 `mcp.toml`（仅 install 跑，已装 `list`/`remove` 不跑）：须为 ≤1 MiB 常规文件（跟随 symlink 判目标）、合法 UTF-8 TOML、`servers`/`mcp_servers`/`mcpServers` 三键恰好出现其一且为非空表（每项为表）、顶层 `enabled` 若写须为 bool，否则拒绝安装（单台字段错误不硬拒）。已装后手改 `mcp.toml`（无论改成什么）不影响包归属与 `yomi extension remove` 卸载；运行时按上文包级错误/跳过规则处理，health 按目录哈希规则变化。手改 `extensions/` 目录后用 `yomi mcp reload` 或 `yomi daemon reload`。
- 热更生效后，下一次模型请求前已把新工具同步进内存目录，`tool_search` 即可搜到（若初始未注册且未被 `tool_blocklist` 禁用会自动补注册；搜到加载的工具声明仍需下一次模型请求才可调用），无需重启 daemon 或另起会话。
- `yomi daemon reload`：先拿 `config.toml` 锁（≤30 秒）锁内读校验 `config.toml`，再拿 MCP 锁（≤30 秒）读合并快照，两份快照都无差异即放锁短路，有差异持锁协调后提交。
  - 失败语义：除 `config.toml` 锁排队超时不写 `last_error` 外，其余失败（`config.toml` 读取/解析/资源类/通道校验失败、MCP 锁超时、通道协调或回滚失败）都整次拒绝并写内存 `last_error`（`yomi daemon config` 查看，不写文件），非零退出、stdout 空；`config.toml` 内存快照与 MCP 旧连接保留（通道回滚也失败时运行态可能不一致，提示重启）。包级与单台 `config_error`（含汇入全局 `config_error` 的包错误）不阻塞 `config.toml` 提交，也不使 `daemon reload` 失败。
  - 成功输出：无变化 `Config unchanged; nothing to reload`；非 MCP 段有变化输出 `Config reloaded` 与 `applied: <非 MCP 段列表>`；MCP 有变化输出 `MCP reloaded`（两者都变都打印；`applied` 为空且非无变化短路时打印 `Config unchanged`）。
- `yomi mcp reload` 只拿 MCP 锁（≤30 秒）重扫插件并 diff 应用：等锁超时 RPC 错误（非零、stdout 空）不改内存；有全局 `config_error`（坏包等）先打印列表再非零退出（其余正常包已生效），无全局 `config_error` 退出 0。

## 工具暴露与 tool_search

- `exposure`：`deferred` 激活后下轮声明，`direct` 直声明，`hidden` 不声明不执行。`agent.defer_tools`（默认 `[]`，glob）把命中非 `hidden` 工具改延迟（`direct` 命中也延迟）。
- 何时选 `direct` 或 `deferred`：模型工具调用或主动搜索能力弱时优先保证可用，常用 server 设 `exposure = "direct"`（客户端激活不依赖原生增量协议）；模型能正常用 `tool_search` 时，小工具池短任务且在意单次总 token/延迟可设 `direct`（搜索往返重发的前缀可能超过省下的 schema token），工具多/schema 大、多轮会话或在意前缀缓存稳定时保持 `deferred`。
- `agent.tool_blocklist`（默认 `[]`，不分大小写正则）：命中不声明不可执行。`tool_blocklist` 与 `defer_tools` 策略按 `Agent` 实例固定（存活期内含 `/clear` 不变），热更对老会话下次重建 `Agent`（空闲 2 分钟退出、取消或重启后再唤醒）、新会话与新 `btw` 生效；MCP `level`/`exposure`/启停与撤回对老会话现读（老会话工具目录只增，新增/改延迟下轮可搜，撤回/隐藏下轮停用）。
- `tool_search`（权限 `safe` 免审批，恒 `direct`）：延迟开启（`defer_tools` 非空或有生效 `deferred` server）时注册；被 `tool_blocklist` 禁时不注册、不注入命名空间段；老会话未注册但策略未禁时出现 `deferred` 工具自动补注册。
  - 参数：`query` 去空白为空报 `query must not be empty`；`limit` 默认 8（省略/`null`）、上限 50（正整数取 `min(n, 50)`），其他值报 `limit must be a positive integer`。候选为当前会话运行实例内存工具目录中未禁 `deferred` 且输入 schema 属性名合规的工具（属性名 1–64 字节、仅含 `[A-Za-z0-9_.-]`，递归查 `properties` 并跳过 `const`/`enum`/`default`/`examples` 键下子树；不合规不进目录也不进候选），简介每条 ≤160 字符。
  - 选择（精确命中指全名或末个 `__` 短名与去空白 `query` 忽略 ASCII 大小写相等）：有未加载匹配且（最前未加载为精确命中，或无精确命中的已加载工具）时，取前 `limit` 项未加载匹配写激活记录并返回 `Loaded ...`（下轮生效，同批不可见）；否则有已加载匹配时列前 `limit` 项已加载匹配（有精确命中已加载时只列前 `limit` 项精确命中项）提示直调、不写激活记录，都无匹配返回 `No matching tools found.`。
- 激活与持久化：只认非内部角色消息上的激活记录（`assistant` 调用记录不解锁）；全量压缩写摘要记录、微压缩保留，回退与 `/clear` 回收，JSONL 恢复。未声明调用在钩子与权限前返回错误结果（不中断回合），仅目标 `deferred`、未被 `tool_blocklist` 禁用且会话已注册 `tool_search` 时提示先搜。
- `# Deferred tool namespaces` 静态段：延迟开启、`tool_search` 未禁且有静态命名空间时注入（只列生效 `deferred` server，简介每条 ≤250 字节、整段 ≤4096 字节）；随 `Agent` 实例 system prompt 固定，老会话下次重建 `Agent` 时重写，新会话/`btw`/预览每次取新段。`tool_search` 只搜当前会话运行实例已同步到内存目录的工具（纯内存匹配，不触发建连），不受静态段更新时机影响（未拉目录的 server 只列简介、搜不到）。线上声明格式由 `models[].tool_support`（默认 `"auto"`）决定，只改投影不改声明集合（`direct` 工具中途进声明会改变工具列表、影响前缀缓存），细则见 `yomi doc config`。

## 连接、权限与输出边界

- 池与目录：HTTP 按 server 共享，stdio 按 `(server, 规范化 cwd)` 分池；曾拉目录的 server 在无活连接或重连/预连失败时保留旧目录可懒连，从未拉到的须先 `reconnect`。`list_changed` 防抖刷新并合并存活目录（失败留旧目录）；撤回工具报不可用。
- 重发与取消：`tools/call` 交传输层后超时/断线/404 不重发（交传输层前失败未取消最多重连 1 次）；404/会话过期当次报错关旧连、下次新握手；等待中取消发 `notifications/cancelled`，主动取消不重连。
- 权限审批：声明检查在 `pre_tool_use` 钩子与权限前（见 `yomi doc hooks`），支持按名记住批准；工具 `level` 不超 `auto_approve` 阈值（默认 `"safe"`）免审批，MCP 默认 `caution` 故需审批。无头 `yomi run` 对进入权限询问的调用仅 `auto_approve="dangerous"`（`--yolo`、`--auto-approve dangerous` 或 `config.toml` 的 `auto_approve = "dangerous"`）批准，否则拒绝；放行 `caution` 用 `--auto-approve caution`。
- 子进程环境与收尾：只留白名单环境与 `env`，独立进程组在关闭/停机时按 SIGTERM 宽限后 SIGKILL 整树收尾。
- 输出：非空文本与文本资源保留，`isError` 为工具错误，无正文补 `structuredContent` JSON 或 `(no output)`；超 `agent.max_tool_output_length`（默认 16000 字节）落盘。图片须 png/jpeg/gif/webp MIME 与嗅探一致、≤10 MiB、像素解码通过（单结果 ≤10 张合格图），不合格转文字。

## CLI 命令

`yomi mcp` 全部子命令都要求 daemon 在运行。`list`/`test`/`reconnect`/`reload` 经 RPC 连 daemon：除表内「先打印再非零」外，一切失败（含 RPC 错误）stdout 空、stderr 给原因、非零退出（`--json` 同）。`add` 在本地生成临时扩展包后调 `extension install`（经 daemon 安装）。`state`：`connecting`/`ready`/`error`/`disabled`/`closed`（原因看 `error`；`disabled` 与 `config_error` 并存时 `state` 为 `disabled`）。

| 命令 | 作用 | 退出码（另：RPC 错误一律非零、stdout 空） |
|---|---|---|
| `yomi mcp add <name> [--description <文本>] [--env K=V]... -- <cmd> [args...]` | 生成 `ext.toml` 与 `mcp.toml`（`[servers.main]`）的最小包并安装；server 名即 `<name>` | 安装成功 0；参数非法或安装失败非零（失败 stdout 为空） |
| `yomi mcp add <name> [--description <文本>] --url <URL>` | 同上，声明 HTTP server（`--env` 仅限 stdio） | 同上 |
| `yomi mcp list [--json]` | `extensions` 目录路径、`enabled`（恒 `true`）、全局与各台错误、状态、命名空间、工具数、`skipped` 等 | 0（含全局或单台 `config_error`） |
| `yomi mcp test <name> [--json]` | 临时连接探测后关闭（可测停用台；`config_error` 不建连给 `ok=false`） | `ok=false` 先打印报告再非零；其余非零 |
| `yomi mcp reconnect <name>` | 按内存配置重连并打印文本列表（无 `--json`） | 成功 0；空白名（含 `" "`）、不存在、停用、`config_error`、连接/等锁/批超时非零 |
| `yomi mcp reconnect --all` | 有界并发尽力重连启用且无 `config_error` 的 server（与名字互斥） | 等锁超时/RPC 错误非零；拿到锁后单台失败/批超时记 `state`/`error` 退出 0 |
| `yomi mcp reload [--json]` | 重扫插件 `mcp.toml` 热更并打印列表 | 无全局 `config_error` 为 0；有全局错先打印再非零 |

- `mcp add` 参数：`<name>` 须匹配 `[a-z][a-z0-9-]` 且 ≤32 字符；`--url`（trim 后以 `http://` 或 `https://` 开头，写入 trim 后值）与 `-- <cmd>`（首元素非空白）二选一；`--env KEY=VALUE` 仅限 stdio（按首个 `=` 拆分，key 非空不 trim，value 可空或含 `=`，重 key 后者覆盖）；`--description` trim 后非空白、安装时校验 ≤256 字符。添加的 server 默认 `exposure = "deferred"`（`level = "caution"`）。`mcp add` 不支持自定义 HTTP 请求头；需要时在 `mcp add` 生成的扩展包内文件 `<data_dir>/extensions/<name>/mcp.toml` 加 `[servers.main.headers]`（如 `Authorization = "Bearer <token>"` 或 `"Bearer ${MCP_TOKEN}"` 引用 daemon 环境变量）并执行 `yomi mcp reload`（`${VAR}` 展开规则见上文）。
- 删除方式：卸载整个扩展包（连同其全部 MCP server）用 `yomi extension remove <name>`（自动热更并回收 stdio 进程）；只删单台时删包内 `mcp.toml` 对应 `[servers.<短名>]` 表后执行 `yomi mcp reload`；删掉整个 `mcp.toml` 则移除该包全部 MCP server。
- JSON 与预算：文本首行为 `MCP dir: <扩展目录>`；`list --json` 顶层 `enabled`（恒 `true`）/`path`（`extensions` 目录路径）/`servers`/`config_error`（单台错在 `error`）；`test --json` 含 `ok`/`tools`/`error`/`stderr_tail` 等。客户端超时大于服务端最坏耗时（test 120 秒对约 108、reload/reconnect 300 秒对约 143/210、`daemon reload` 360 秒对约 293、`extension install`/`remove`（含 `mcp add`）900 秒对约 653 另加 60 秒余量）；超时后后台可能仍在收尾，重试前先 `mcp list`。`reconnect` 不带名也不加 `--all` 参数报错非零；无 `mcp` feature 编译时 `list`/`test`/`reconnect`/`reload` 返回 `mcp feature disabled` 错误，而 `mcp add` 只走扩展安装仍会装包（不加载 server、无热更告警），随后 `mcp list` 报该错误。
- 版本混跑：wire 保持 36 不变；v0.13.25 CLI 连新 daemon 时 `list` 首行仍写 `MCP config:`、`reload` 遇全局 `config_error` 仍提示 `previous configuration kept`（实际正常包已生效）、`extension install`/`remove` 仍在 30 秒客户端超时断开且不显示热更告警（忽略 `mcp_reload_warning`，不报错；v0.13.25 无 `mcp add` 子命令）；升级 daemon 后请同步升级 CLI 并重启 GUI。

## 本版未实现的范围

- OAuth 授权（HTTP 认证配静态 `headers` 或 `${VAR}`）、独立 `resources`/`prompts` 接口（工具内嵌 resource 仍映射）。
- `sampling`、`elicitation`、MCP `tasks`（server 返回这些类型结果时报不支持错误）。
- 旧版 HTTP+SSE 传输（服务器发送事件（Server-Sent Events，SSE）仅作 Streamable HTTP 响应流格式使用）、项目级 MCP 配置与 GUI 面板。
