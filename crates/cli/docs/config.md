# 配置

相关：`yomi doc channels`（通道字段与 connect）、`yomi doc debug`（日志与 rpc）、`yomi doc websearch`（搜索类 env）。

## 命令与生效规则

配置文件默认 `~/.yomi/config.toml`（`YOMI_CONFIG` 或全局 `-c/--config` 可换）。`config` 子命令只读写本地文件，无需 daemon。

| 命令 | 作用 |
| --- | --- |
| `yomi config show` | 打印生效配置（含默认值） |
| `yomi config get <key>` | 读单值（如 `agent.default_model`）；不存在 exit 1 |
| `yomi config set <key> <value>` | 原地写值并保留注释与排版（如 `env.SEARXNG_URL`；数组用数字下标如 `models.0.max_tokens`） |
| `yomi config schema` | 打印 JSON Schema（代码生成） |
| `yomi daemon config` | 盘上与运行中差异、须重启项、reload/解析失败原因 |

- key 以 `.` 分隔；`config set` 与 `config get` 的数组均用数字下标（如 `models.0.max_tokens`），下标须已存在（越界、非数字或负下标报错，set 不改文件），新增数组元素仍需直接编辑文件；set 的值依次按 bool、整数、浮点解析，其余作字符串，写盘前整份校验。
- `yomi daemon reload` 应用盘上配置（不重启不断会话，同时热更插件 `mcp.toml`，见下文「延迟工具加载与 MCP」）：`config.toml` 命中资源类或解析失败则整份拒绝并点名（值类也不生效），内存与文件均不改：
  - **值类（其余字段）**：新工作单元用新快照（在跑轮不换）。`[[channels]]`：非 `platform` 字段就地换（不断连）；删除/停用直接停，新增/启用探活启动；`platform`（凭据）变更蓝绿重建（先探活再切，失败留旧连接）。启动时无 `channels` 则新增须重启。
  - **资源类（须 `yomi daemon restart`）**：`data_dir`、`log_dir`、`socket_auth_hash`、`[env]`、`skill_folders`、`skill_scan_depth`、`max_checkpoints`。
- `[env]`：启动时注入并覆盖宿主同名变量；删项在进程内留到退出，重启拉子进程前先清旧注入值再重读。
- GUI 启动另读 `~/.env`（Windows `%USERPROFILE%\.env`），改后重启 GUI。
- 出站代理：设 `HTTPS_PROXY`（含小写，`ALL_PROXY` 兜底）后飞书长连接与 REST 走该 HTTP 代理，`NO_PROXY` 主机直连，未设则直连；可配在 `[env]`。

## System prompt 模板

`[agent].system_prompt` 与子代理 `ROLE.md`（`$YOMI_DATA_DIR` 或工作区 `.yomi` 内 `agents/<name>/`，后者覆盖）支持 Jinja2，无 `{{`/`{%`/`{#` 按纯文本：前者改后须 `yomi daemon reload`，后者每次 spawn 读盘免 reload；均于下次 spawn 生效，在跑轮与 `/clear` 不换。

```toml
[agent]
system_prompt = '''
You are {{name}}.
{% if is_watch_mode %}
{{builtin_sp}}
当前在 {{platform}} 群 {{chat_id}} 观察，非必要不发言。
{% endif %}
{% include "extra-rules.md" %}
'''
```

| 变量 | 类型 | 含义 |
| --- | --- | --- |
| `name` | string | `[agent].name` |
| `builtin_sp` | string | 渲染好的内置 system prompt（`{{name}}` 已替换；`# Attachments`/`# Mentions`/`# Watch mode` 已按条件渲染） |
| `is_watch_mode` / `is_sub_agent` | bool | 是否 `/watch` 观察模式 / 是否子代理 |
| `channel_routed` / `enable_attachments` | bool | 是否通道会话 / 是否开启附件契约 |
| `channel` / `platform` / `chat_id` | string | 通道实例名 / 平台名 / 群 ID（子代理继承父会话）；非通道会话为 `""`（`{% if chat_id %}` 为 false） |

- `{% include "..." %}` 只读 `$YOMI_DATA_DIR/prompts/`（含子目录），拒绝对路径、`..` 与符号链接逃逸，单文件 ≤64 KiB。
- 语法错误在 `reload`/`config set` 等接口拒绝并保留旧配置（手改不预检）；运行期错误（如 include 被删、渲染超步数）记 warn 回退内置 system prompt。
- 自定义 `system_prompt` 或 `ROLE.md` 接管 base 段（`{{builtin_sp}}` 引入内置段）；其后依次追加群 rules、会话 rules、`AGENTS.md`（回退 `CLAUDE.md`）、项目指令（`projects.instruction`，超 4 KiB 截断）、扩展 snippets、`# Skills`、`# Environment`。
- 预览：`yomi rpc preview_system_prompt` 预览新会话（默认目录 `$YOMI_DATA_DIR/workspace`）；传 `'{"chat_id":"oc_…"}'` 按该群路由与 watch 预览（须通道在跑且已有映射）。

## socket 鉴权（ws 远端 attach）

`YOMI_SOCKET` 定监听/连接地址（未设用平台默认，Windows 为 `ws://127.0.0.1:57231`）：`tcp://` 已移除，裸 `host:port` 走明文 ws，`wss://` 不可监听（TLS 由反代终结）。unix socket 权限 `0600`、不查鉴权；ws 握手校验 `Authorization: Bearer`（失败 401）或子协议 token（见 `yomi doc wire`）。

1. daemon：`yomi daemon auth-hash --generate`（随机 token）或 `auth-hash [密码]`（省略从 stdin 读）均输出 blake3 哈希与配置指引，哈希写入 `socket_auth_hash`（或 env `YOMI_SOCKET_AUTH_HASH`）。
2. 客户端：env 设 `YOMI_SOCKET_AUTH` 为明文 token。

- **ws 监听未配鉴权时，端口可达即可调全部 RPC（含 shell 执行）**，启动只告警。
- `YOMI_EXTRA_SOCKET` 可加第二个监听（如 `ws://0.0.0.0:57231`），共用 `socket_auth_hash` 校验。

## 延迟工具加载与 MCP

- `agent.defer_tools`（默认 `[]`）：glob（非正则）命中的非 `hidden` 工具改延迟暴露，经 `tool_search` 激活后下一模型请求才声明；`tool_search` 恒直接暴露不被延迟。
- `agent.tool_blocklist`（默认 `[]`，不分大小写正则）：命中不声明、不可执行，优先于 `exposure` 与激活记录。`tool_blocklist` 与 `defer_tools` 策略按 `Agent` 实例固定（存活期内含 `/clear` 不变），老会话下次重建 `Agent`（空闲 2 分钟退出、取消或重启后再唤醒）及新会话采用热更新值，`btw` 每次取最新；模型上下文协议（Model Context Protocol，MCP）工具的 `level`/`exposure`/启停与撤回对老会话现读生效。
- `tool_search` 注册与参数（权限 `safe` 免审批）：延迟开启（`agent.defer_tools` 非空或有生效 `deferred` MCP server）时注册；`tool_blocklist` 命中则不注册、不注入命名空间段。老会话未注册但策略未禁时出现未屏蔽 `deferred` 工具自动补注册。`limit` 默认 8（上限 50）。
- `tool_search` 选择与持久化：有未加载匹配且（最前未加载为精确命中，或无精确命中的已加载工具）时，取前 `limit` 项写激活记录并返回 `Loaded ...`（下轮生效，同批不可见）；否则有已加载匹配则只列前 `limit` 项已加载匹配（有精确命中已加载时只列前 `limit` 项精确命中项）提示直调、不写激活记录，都无匹配返回 `No matching tools found.`。激活记录持久化保存（压缩保留、回退与 `/clear` 回收），细则见 `yomi doc mcp`。
- `# Deferred tool namespaces` 静态段：延迟开启、`tool_search` 未禁且有生效 `deferred` 命名空间时注入（每条简介 ≤250 字节，整段 ≤4096 字节）；随 `Agent` 实例 system prompt 固定（存活期内不重写），老会话下次重建 `Agent` 时重写，`btw` 与预览每次取最新段。
- `models[].tool_support`（默认 `"auto"`，可选 `"none"`、`"system_tools"`、`"additional_tools"`、`"tool_search"`、`"inline_tools"`）：只改已声明工具集的请求体格式，不改声明集合。`"auto"` 仅在延迟开启（`defer_tools` 非空或有生效 `deferred` MCP server）且命中白名单时选增量格式，否则用顶层全量 `tools`（按 `Agent` 实例固定有效模式，`btw` 每次求值）；`"none"` 固定顶层全量 `tools`；`"system_tools"` 配 `openai`，`"additional_tools"`/`"tool_search"` 配 `openai_response`，`"inline_tools"` 配 `anthropic`，显式非 `auto` 模式与 `provider` 不符时退顶层全量。「基础工具」指当次已声明中未经激活解锁的工具（每请求重算）。
- `tool_support` 回退：`system_tools`/`tool_search` 无增量、`additional_tools` 基础与增量皆空、`inline_tools` 基础为空，或已激活工具退出声明集（非加性收缩）时，首发前退顶层全量 `tools`。
- `"auto"` 白名单（仅在延迟开启时按 `provider`、endpoint host 与 `model_id` 匹配，未开启延迟或未命中用顶层全量，`tool_search` 模式不进白名单）：Kimi/Moonshot 官方域名 `kimi-k3*`/`kimi-for-coding`（Chat）用 `system_tools`；`api.openai.com` 指定 GPT 型号或 `api.kimi.com` 精确 `kimi-for-coding`（Responses）用 `additional_tools`；`api.anthropic.com` 指定 Claude 型号用 `inline_tools`。
- `tool_support` 400 降级：非顶层模式响应头 HTTP 400 用顶层全量 `tools` 重发一次，仅 2xx 按 `(endpoint, model_id, 模式)` 记进程内共享缓存（重启清空；SSE 流内错误与 HTTP 200 不触发）。
- 兼容边界：HTTP 200 不代表遵循增量——`deepseek-v4.1-flash-1017` 对 `system_tools` 返回 200 但忽略增量，故 `"auto"` 不对 DeepSeek 或非 Kimi 官方域名开 `system_tools`；OpenAI/Anthropic 官方增量尚未做官方模型真机验证。弱搜索模型可设 `exposure = "direct"`。
- MCP 配置：只读 `<data_dir>/extensions/<目录名>/mcp.toml` 的 `[servers.<短名>]`（1 个 server 全局名为目录名，多个为 `<目录名>-<短名>`）。`yomi daemon reload` 在 `config.toml` 锁内校验后再拿 MCP 锁（各 ≤30 秒）扫描插件热更：`config.toml` 失败或 MCP 等锁超时整次拒绝（两快照不动、不写文件；除 `config.toml` 锁排队超时不记外，其余失败均把原因记入内存 `last_error`）；包级与单台 `config_error` 只隔离对应范围，不阻塞 `config.toml` 也不使 `daemon reload` 非零。单独热更用 `yomi mcp reload`（有包级全局 `config_error` 时其余包照常生效、先打印列表再非零；等锁超时 RPC 错误非零）。`yomi mcp add` 生成最小包并安装，`yomi extension remove` 卸载并自动热更。字段与 CLI 见 `yomi doc mcp`。
