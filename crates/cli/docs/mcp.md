# MCP 与延迟工具加载

相关：`yomi doc config`（`[agent]`、`[[models]]` 与 `auto_approve`）、`yomi doc hooks`（`pre_tool_use` 等钩子）。详细协议与实现说明见仓库 `docs/MCP.md`。

## 配置文件与热加载

MCP 配置只读用户级 `<data_dir>/mcp.json`（默认 `~/.yomi/mcp.json`），兼容 `mcpServers` 结构，不读项目级文件。文件不自动监听，改完用 `yomi mcp reload` 热加载（走 daemon RPC，daemon 未运行时报错且不自动拉起）。整份 JSON 解析失败保留旧配置并在输出里给出 `config_error`；单个 server 字段非法只停用该 server。

- `exposure` 默认 `deferred`（延迟暴露），`level` 默认 `caution`（权限级别，不因 `readOnlyHint` 降为 `safe`）。
- `type` 支持 `stdio` 与 `http`（Streamable HTTP）；`stdio` 用 `command`/`args`/`env`/`cwd`，`http` 用 `url`/`headers`。
- `command`、`args`、`env` 值、`url`、`headers` 值支持 `${VAR}` 环境变量展开；引用不存在的变量会让该 server 报 `config_error`。
- 协议版本 `protocol` 默认 `2025-11-25`；支持 `2025-11-25`、`2025-06-18`、`2025-03-26`、`2024-11-05`（`initialize` 握手）与 `2026-07-28`（`Discover`）。

## stdio 与 HTTP 配置示例

```json
{
  "enabled": true,
  "mcpServers": {
    "files": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/dir"],
      "exposure": "deferred",
      "level": "caution"
    },
    "remote_docs": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": {"Authorization": "Bearer ${EXAMPLE_MCP_TOKEN}"},
      "exposure": "deferred",
      "description": "Example documentation search"
    }
  }
}
```

超时字段：`startup_timeout_secs`（默认 30）、`call_timeout_secs`（默认 60，收到进度通知重置）、`total_timeout_secs`（默认 `max(call_timeout_secs×4, 300)`）、`idle_timeout_secs`（默认 600，`0` 关闭空闲回收）。`disabled: true` 保留配置但停用连接与暴露；顶层 `enabled: false` 关闭全部 MCP。

## 暴露方式与激活规则

- `deferred`（默认）：不在首轮 `tools` 里。模型调用 `tool_search`（参数 `query`、可选 `limit` 默认 8，本地 BM25 匹配名称与描述）后，激活名单写入该工具结果的元数据，从下一次模型请求开始进入声明列表。
- 同一轮里和 `tool_search` 并排调用未激活工具会被执行闸拦截（在钩子与权限检查之前），返回提示下一轮再调的工具错误；猜名越权调用不会在后续轮次自动解锁。
- `direct`：server 目录连上后直接进顶层 `tools`。若会话开始时 server 还没连上，首轮 `tools` 不含它，连上后的下一轮才同步进来（顶层列表可能随之增长）。
- `hidden`：既不声明也不能被 `tool_search` 激活或执行。
- 激活记录随会话消息持久化：跨轮单调保留，`full_compact` 写进摘要元数据继续保留；`/clear` 与回退到搜索之前会清除对应激活。会话内工具表只增不换，server 撤回的工具调用时报不可用。
- 含严格 provider 不接受的属性名（非 `[a-zA-Z0-9_.-]` 或超 64 字符）的 schema 会被跳过（`skipped` 计数），不会被声明也不会被搜出。

## 权限、输出与连接行为

- MCP 工具名形如 `mcp__<server>__<tool>`（特殊字符替换为 `_`，过长或含特殊字符时带哈希后缀）。走与内置工具相同的 `pre_tool_use` 钩子、权限审批、按工具名记住批准、`tool_blocklist`（正则，大小写不敏感）、`agent.max_tool_output_length` 超限落盘与取消链。
- 结果映射：文本、图片块、嵌入资源与 resource link 进上下文，`isError` 映射为工具错误，`structuredContent` 只在没有文本块时兜底。MCP 工具不自行分页，超限由统一层落盘。
- HTTP 连接按 server 跨会话共享；stdio 按 `(server, cwd)` 建池（未设 `cwd` 时按会话工作目录分池）。`tools/call` 发出后绝不自动重试（含 HTTP 404 会话过期），只在发起前断线时重连一次。支持 `notifications/tools/list_changed` 防抖刷新目录。
- `stdio` 子进程环境先清空再按白名单加 `env` 重建；所有 stdio 连接在独立进程树中运行，关闭、回收、reload 或 daemon 停止时整棵树 SIGTERM → 宽限后 SIGKILL（取消宽限 1s、常规 3s）收尾。stderr 尾部与错误文本中的 `env`/`headers` 值及 Bearer token 会脱敏为 `***`。

## CLI 命令

| 命令 | 作用 |
|---|---|
| `yomi mcp list [--json]` | 查看各 server 连接状态、工具数、`skipped` 与错误 |
| `yomi mcp test <name> [--json]` | 独立临时连接探测（不动连接池）；`ok=false` 非零退出，附 stderr 尾部 |
| `yomi mcp reconnect <name>` 或 `--all` | 重连指定或全部启用 server，打印最新列表 |
| `yomi mcp reload [--json]` | 重读 `mcp.json` 并按 diff 热加载（未变 server 保留 PID），打印最新列表 |

## 延迟工具线协议配置

`[models]`（数组元素 `[[models]]`）的 `tool_support` 控制已激活工具如何写进请求体，默认 `"auto"`：

- `auto`：按 provider、endpoint host 与模型 ID 选已验证格式；无法确认的一律退回顶层全量 `tools`（`top_level`）。auto 规则见 `yomi doc config` 或 `docs/CONFIG.md`。
- `none`：始终顶层全量 `tools`。
- `system_tools`（Chat Completions）：顶层 `tools` 保持基线不变，增量以只含 `role`/`tools` 的 `system` 消息追加在连续 tool 结果之后（适用于验证过该语义的 Kimi 模型）。
- `additional_tools`（Responses）：顶层省略 `tools`，基线与各次增量都用 `input` 里的 `additional_tools` 项声明（不要与顶层同名工具混发，部分网关会报重复工具名）。
- `tool_search`（Responses）：顶层只放基线，增量以合成的 `tool_search_call`/`tool_search_output` 项投影。
- `inline_tools`（Anthropic Messages）：顶层 `tools` 放基线工具并追加一个 `__yomi_deferred_placeholder__`（`defer_loading: true`），增量用 `tool_addition` 内容块，并在合并后的单个 `anthropic-beta` 头中发送 `inline-tools-2026-09-15`（body 不写 `betas` 字段）；仅基线非空时启用，基线为空当次退回顶层 `tools`。

`auto` 细则：`openai` 仅对 Kimi/Moonshot 域（`api.kimi.com`、`*.kimi.com`、`api.moonshot.ai`、`api.moonshot.cn`）且 `model_id` 为 `kimi-k3*` 或精确 `kimi-for-coding`（不含 `-highspeed`）开 `system_tools`；`openai_response` 对 `api.openai.com` 上的内置 GPT-5.6/6.x 名单模型（`gpt-5.6-sol`/`terra`/`luna`、`gpt-6-astra`/`sol`/`luna`、`gpt-6.1-sol`/`terra`/`luna` 的其余两个、`gpt-6.2-astra`/`sol`、`gpt-6.3-astra`）或 Kimi/Moonshot 域 `kimi*` 模型开 `additional_tools`；`anthropic` 对 `model_id`（转小写、剥离 `anthropic/` 或 `~anthropic/` 前缀）匹配 `^claude-opus-(?:4[.-]8|5(?:[.-]5)?)(?:-\d{8})?$`、`^claude-(?:sonnet|haiku)-5[.-]5(?:-\d{8})?$`、`^claude-(?:fable|mythos)-5(?:[.-][12])?(?:-\d{8})?$` 的开 `inline_tools`（不限 endpoint host）；其余一律顶层 `tools`。显式配置与 provider 类型不匹配时也退回顶层 `tools`。

非 `top_level` 模式收到 HTTP 400 时自动改用 `top_level` 重发一次，并在该 provider 实例内记住降级（按 endpoint、模型与模式缓存），不重试第二次增量格式。HTTP 200 不代表模型一定遵循增量语义（部分网关或模型会忽略 `system.tools`），`auto` 不会仅凭接口兼容就为未知模型开启增量。

## 未实现项

OAuth（HTTP 认证目前只能配静态 `headers`）、独立 `resources`/`prompts` 原语、`sampling`/`elicitation`、MCP `tasks`、legacy SSE、项目级 `mcp.json`、GUI MCP 面板均后置未做。
