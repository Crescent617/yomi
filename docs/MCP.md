# MCP（Model Context Protocol）接入

yomi 内置 MCP 客户端，支持 stdio 与 Streamable HTTP 两种传输，把外部 MCP server 的工具接入统一的工具调用链（钩子、权限审批、输出截断落盘、取消与按名禁用）。模型上下文中的工具数量可通过延迟暴露（`deferred`）配合 `tool_search` 按需加载来控制。

## 配置文件

MCP 使用独立的用户级 JSON 文件 `<data_dir>/mcp.json`（默认 `~/.yomi/mcp.json`，随 `config.toml` 的 `data_dir` 变化），不写在 `config.toml` 里，也不读取项目目录下的 `mcp.json`。格式与 Claude / Cursor 的 `mcpServers` 结构兼容。

- `mcp.json` 在 daemon 启动时读取一次，之后不会监听文件变化；修改后执行 `yomi mcp reload` 热加载。
- `mcp.json` 不存在时按「已启用、0 个 server」处理，不报错。
- 整个 JSON 文件解析失败（语法错误、顶层类型不对）时保留旧配置继续运行，`yomi mcp list` 与 `reload` 结果中会显示 `config_error`。
- 单个 server 配置非法（缺 `command`/`url`、`type` 不支持、`${VAR}` 引用了不存在的环境变量、`cwd` 不存在、`exposure`/`level`/`protocol` 取值非法）只影响该 server：它的 `config_error` 非空，不会被连接也不会暴露给模型，其余 server 照常工作。

### 顶层字段

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `enabled` | boolean | `true` | MCP 总开关；设为 `false` 时所有 server 都不连接、不暴露 |
| `mcpServers` | object | `{}` | server 名到配置的映射（兼容别名 `mcp_servers`） |

### 单个 server 字段

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `type` | string | 按 `command`/`url` 推断 | `"stdio"` 或 `"http"`（也接受 `"streamable_http"`、`"streamable-http"`）；两者都有且省略 `type` 时按 `stdio` 处理 |
| `command` | string | — | `stdio` 必填：可执行文件或命令名（不经过 shell），支持 `${VAR}` |
| `args` | string[] | `[]` | `stdio` 参数数组，支持 `${VAR}` |
| `env` | object | `{}` | 传给 `stdio` 子进程的额外环境变量；值支持 `${VAR}`，引用缺失变量时该 server 记 `config_error` |
| `cwd` | string | 会话工作目录 | `stdio` 子进程工作目录；相对路径相对 daemon 默认工作区解析并规范化，目录不存在记 `config_error` |
| `url` | string | — | `http` 必填：必须以 `http://` 或 `https://` 开头，支持 `${VAR}` |
| `headers` | object | `{}` | `http` 额外请求头，值支持 `${VAR}` |
| `exposure` | string | `"deferred"` | 工具暴露方式：`deferred` / `direct` / `hidden`，见下文 |
| `level` | string | `"caution"` | 权限级别：`safe` / `caution` / `dangerous`（不区分大小写）；不因 server 声明 `readOnlyHint` 自动降为 `safe` |
| `disabled` | boolean | `false` | 保留配置但停用该 server：不连接、不暴露，已有连接被回收 |
| `startup_timeout_secs` | integer | `30` | 启动与初始化握手超时秒数（最小 1） |
| `call_timeout_secs` | integer | `60` | 单次 `tools/call` 无进展超时秒数（最小 1）；收到 server 进度通知会重置该计时 |
| `total_timeout_secs` | integer | `max(call_timeout_secs×4, 300)` | 单次 `tools/call` 的总时长上限秒数（最小 1），进度续期也不能超过它 |
| `idle_timeout_secs` | integer | `600` | 空闲连接回收秒数；`0` 表示不做空闲回收。有正在执行的调用时不回收 |
| `protocol` | string | `"2025-11-25"` | 协议版本：`"2025-11-25"`、`"2025-06-18"`、`"2025-03-26"`、`"2024-11-05"`（以上走 `initialize` 握手）或 `"2026-07-28"`（走免握手 `Discover` 流程） |
| `description` | string | — | server 静态简介，用于 system prompt 的延迟命名空间说明（取首个非空行，最多 250 字符） |

`${VAR}` 展开规则：支持 `"${VAR}"` 或字符串内嵌 `"prefix-${VAR}-suffix"`；不支持默认值语法；`${}`（空名）报错。字面量包含 `$` 但不形成 `${...}` 时原样保留。

## 配置示例

### stdio

```json
{
  "enabled": true,
  "mcpServers": {
    "files": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/allowed-dir"],
      "exposure": "deferred",
      "level": "caution"
    }
  }
}
```

### Streamable HTTP

```json
{
  "mcpServers": {
    "remote_docs": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": {
        "Authorization": "Bearer ${EXAMPLE_MCP_TOKEN}"
      },
      "protocol": "2025-11-25",
      "exposure": "deferred",
      "level": "caution",
      "description": "Example documentation search tools"
    }
  }
}
```

`EXAMPLE_MCP_TOKEN` 由 daemon 进程环境提供。`config.toml` 的 `[env]` 会在 daemon 启动构建 `Kernel` 前注入进程环境，因此 `[env]` 中的变量也能被 `mcp.json` 的 `${VAR}` 读到；但 `[env]` 属于 `daemon reload` 不可热更字段，修改后需 `yomi daemon restart` 才会重新注入并重新读取初始 `mcp.json`。不要把密钥硬编码进会被提交的仓库文件。

## 工具命名与暴露方式

MCP 工具在 `ToolRegistry` 中的名字形如 `mcp__<server>__<tool>`：server 名与工具名中的非字母数字、非 `_`、非 `-` 字符替换为 `_`；若原名含特殊字符或拼接后超长，会附加哈希后缀保证唯一。工具命名空间（namespace）为 `mcp__<清洗后的 server 名>`。

同一 server 的工具共用该 server 的 `exposure` 与 `level` 配置：

| `exposure` | 首轮顶层声明 | 可被 `tool_search` 搜到并激活 | 行为 |
|---|---|---|---|
| `deferred`（默认） | 否 | 是 | 初始不占模型 `tools` 列表；模型调 `tool_search` 后，从下一次模型请求开始声明 |
| `direct` | 是（连上目录后） | 不需要 | 工具目录可用后直接进顶层 `tools`，无需搜索 |
| `hidden` | 否 | 否 | 不对模型声明，也不允许执行；用于在 daemon 内保留 server 配置与连接但不对模型开放 |

`deferred` 与 `direct` 的补充规则：

- **激活只在下一轮生效**：同一轮里模型在 `tool_search` 旁边并排发起的对未激活工具的调用会被拦截（返回提示先用 `tool_search` 的工具错误结果），不会进入钩子、权限审批或实际执行。历史上曾越权调用过的工具名也不会因此自动解锁，必须出现在 `tool_search` 结果的激活记录里才会声明。
- **会话内单调与回退**：只要激活记录还在会话消息里，已激活工具就持续声明。`micro_compact` 不改激活记录；`full_compact` 会把压缩前已解锁的工具名单写到摘要消息的元数据里继续保留；`/clear` 与回退（rewind）到 `tool_search` 之前会把激活状态一并回退。跨会话或新建会话不共享激活状态。
- **进程内会话目录只增不换**：MCP 工具进入会话工具表后不会被同名替换；server 后续撤回的工具在调用时直接报不可用，不发送请求。
- **坏 schema 跳过**：输入 JSON Schema 含非法属性名（超过 64 字节或含 `[a-zA-Z0-9_.-]` 以外字符，例如部分严格 provider 拒绝的键）的工具会被跳过，计数显示在 `yomi mcp list` 的 `skipped` 列；没有 `type` 或缺 `properties` 的 object schema 会自动补全。非 `object` 或无 `type` 的 schema 会归一化为 `type: object` 后再判断。

### 连接时机对 `direct` 与命名空间列表的影响

- daemon 启动 `McpManager` 后会在后台并发预连所有启用且未 `disabled` 的 server（并发度 4，不是纯按需冷启动）；初始连接失败的 server 会在约 5 秒、30 秒后各自动重试一次，之后仍失败的 server 可手动 `yomi mcp reconnect`，或在模型实际调用其工具时按需触发连接。
- `deferred` server 即使尚未连上，只要配置中有启用且合法的 `deferred` server，会话就会注册 `tool_search`，并在 system prompt 中列出静态命名空间（`mcp__<server>` 与 `description`，不随连接状态或 server `instructions` 改变）。模型搜索时现拉已连接 server 的实时目录，因此后连上的工具也能被搜到。
- `direct` server 若在会话开始时尚未连上，其工具第一轮不在顶层 `tools` 中；连接完成后的下一轮会被同步进会话工具表并出现在顶层 `tools` 中。若使用 `top_level` 线协议模式（多数模型的默认），这意味着顶层 `tools` 会随 `direct` server 上线而增长。需要首轮顶层列表绝对稳定时，把这类工具设为 `deferred`。
- `tool_search` 本身也会受 `agent.tool_blocklist` 与 `agent.defer_tools` 影响：`tool_search` 被 `tool_blocklist` 命中时不会注册。`agent.defer_tools`（glob 模式）可以把 `direct` 工具（包括 MCP 工具或内置工具）改成 `deferred` 行为，但不会覆盖 `hidden`。

## 权限、钩子与执行结果

MCP 工具与内置工具走同一条执行链：

- 调用前钩子（`pre_tool_use`）、权限检查、批准后钩子与结果处理全部生效。延迟加载的执行闸在钩子与权限检查之前运行。
- 默认权限级别 `level = "caution"`：当会话自动批准阈值（顶层 `auto_approve`）为 `safe` 时会弹审批；批准阈值 ≥ `caution` 时按阈值自动放行。审批记忆与工具按名批准机制以完整工具名（如 `mcp__files__write_file`）为粒度。
- 工具结果中的文本、图片（base64 图片块转为图片内容交给模型）、嵌入文本资源（`[resource: uri]` 前缀）、嵌入二进制/图片资源与 resource link 都会映射为统一输出；`isError = true` 映射为工具错误结果。`structuredContent` 仅在没有任何文本块时序列化为 JSON 文本兜底，避免重复占 token；音频块以占位说明文本省略。
- 大输出走统一的超限落盘与头尾保留机制（`agent.max_tool_output_length`），与内置工具一致。

## 连接池、重连与重试边界

- **HTTP 连接**：按 server 名跨会话共享（同一 server 的全局连接），支持 Streamable HTTP 的 JSON 与 SSE 响应、无状态（stateless）server 以及分页 `tools/list`。
- **stdio 连接**：按 `(server, 规范化后的 cwd)` 建池。未指定 `cwd` 时不同工作目录的会话各自持有独立 stdio 进程；指定相同 `cwd` 的会话共享同一进程。
- **崩溃与断线**：仅在发起 `tools/call` 之前的连接阶段发现断线时自动重连一次；一旦 `tools/call` 请求发出，任何超时、连接中断或 HTTP 404 会话过期都不会自动重发该调用（避免有副作用的工具被执行两次）。HTTP 客户端关闭了「会话过期自动重新初始化并重发」行为。stdio 进程退出后，下次调用按需重新拉起。
- **工具列表变更**：server 发来 `notifications/tools/list_changed` 时自动防抖刷新工具目录，不需要手动 reload。
- **取消**：会话取消信号会终止等待 `tools/call` 返回，向模型返回取消错误结果。
- **热加载 `yomi mcp reload`**：按配置 diff 应用——配置未变的 server 保留现有连接与进程 PID；新增或变更的 server 重建连接；移除或 `disabled` 的 server 关闭连接。坏 JSON 不覆盖当前生效配置。

## 环境变量与进程收尾

- `stdio` 子进程先清空环境（`env_clear`），再注入最小白名单（unix：`PATH`、`HOME`、`USER`、`LOGNAME`、`SHELL`、`TMPDIR`、`TEMP`、`TMP`、`LANG`、`LC_ALL`、`LC_CTYPE`、`TERM`、`XDG_*`、大小写代理变量；Windows 另含 `SYSTEMROOT`、`COMSPEC`、`USERPROFILE` 等系统目录变量）和该 server 配置的 `env`。因此依赖未列入白名单也未在 `env` 里显式给出的变量时，请在 `env` 中用 `${VAR}` 显式传入。
- stdio 子进程全部在独立进程组（unix `setsid`）或 Windows Job Object 中启动。daemon 停止、连接关闭、空闲回收、`reload`/`reconnect` 替换或 stdio 异常退出收尾时，会对整棵进程树先发 SIGTERM（常规宽限 3 秒、取消场景 1 秒），忽略 SIGTERM 或宽限后仍存活的进程树升级 SIGKILL（Windows Job 强杀），孙进程一并清理。
- 捕获的 stderr 尾部（用于 `mcp test` 与错误诊断）以及 MCP 错误文本中的 `env`/`headers` 配置值与 Bearer token 会替换为 `***` 脱敏（长度小于 4 的值不做替换）。

## CLI 与 RPC

`yomi mcp` 子命令通过 wire RPC 连接正在运行的 daemon（与 TUI/GUI/远端客户端看到的状态一致）。daemon 未运行时命令报错退出，不会自动拉起 daemon。

| 命令 | 说明 | 退出码 |
|---|---|---|
| `yomi mcp list [--json]` | 列出配置路径、`enabled`、全局 `config_error` 与各 server 状态、传输、`exposure`、`level`、工具数、`skipped` 与错误信息 | 正常为 0 |
| `yomi mcp test <name> [--json]` | 用独立临时连接探测指定 server（不影响连接池现有连接），输出 server 信息、协议版本、工具清单、耗时、错误与脱敏后的 stderr 尾部 | 探测 `ok=false` 时非零退出 |
| `yomi mcp reconnect <name>` / `yomi mcp reconnect --all` | 重连指定 server 或全部启用的 server（`--all` 与 `<name>` 互斥），随后打印列表 | 正常为 0 |
| `yomi mcp reload [--json]` | 从磁盘重新读取 `mcp.json` 并 diff 热加载，打印最新列表 | 正常为 0 |

对应 wire RPC 方法为 `mcp_list`、`mcp_test`、`mcp_reconnect`、`mcp_reload`（纯增量方法，wire 协议版本号不变）。编译 kernel 时关闭 `mcp` cargo feature 后这 4 个 RPC 仍保留在协议中，但调用返回 `mcp feature disabled` 的配置错误。

## 当前范围与后置项

当前版本已实现：stdio 与 Streamable HTTP 传输、`mcp.json` 用户级配置与热加载、`deferred`/`direct`/`hidden` 暴露、BM25 `tool_search` 激活与执行闸、多模型工具增量投影与降级、权限/钩子/截断/取消链集成、`yomi mcp` CLI 与对应 RPC。

以下能力本版未实现，属后续工作：

- OAuth 授权流程（需要认证的 HTTP server 目前只能通过 `headers` 配静态 token）
- MCP `resources` 与 `prompts` 原语（嵌入在工具结果里的 resource 内容仍会映射；独立的资源/提示词列表与读取不开放）
- `sampling`（server 反向请求模型）与 `elicitation`（server 向用户索要输入）
- MCP `tasks`（长任务原语；server 返回 tasks/elicitation/sampling 类型结果时返回不支持错误）
- 旧版 HTTP+SSE（legacy SSE）传输
- 项目级 `mcp.json`（当前只读用户级 `<data_dir>/mcp.json`）
- GUI 的 MCP 配置面板
