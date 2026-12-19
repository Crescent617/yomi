# 配置

相关：`yomi doc channels`（通道字段与 connect）、`yomi doc debug`（日志与 rpc）、`yomi doc websearch`（搜索类 env）。

## 命令与生效规则

配置文件默认 `~/.yomi/config.toml`（`YOMI_CONFIG` 或全局 `-c/--config` 可换）。`config` 子命令只读写本地文件，无需 daemon。

| 命令 | 作用 |
| --- | --- |
| `yomi config show` | 打印生效配置（含默认值） |
| `yomi config get <key>` | 读单值（如 `agent.default_model`）；不存在 exit 1 |
| `yomi config set <key> <value>` | 写值（如 `env.SEARXNG_URL`） |
| `yomi config schema` | 打印 JSON Schema（代码生成） |
| `yomi daemon config` | 盘上与运行中差异、须重启项、reload/解析失败原因 |

- key 以 `.` 分隔；数组（如 `[[models]]`）不能按键索引，直接编辑文件。
- `yomi daemon reload` 应用盘上配置（不重启不断会话），**没有部分生效**：命中资源类则整份拒绝并点名（值类也不生效），内存与文件均不改：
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

- `agent.defer_tools`（默认 `[]`）：把指定工具或 glob（如 `"mcp__github__*"`）改为延迟暴露，不进首轮 `tools`；模型需先调 `tool_search`，下一轮才声明。`models[].tool_support`（默认 `"auto"`）控制已激活工具在请求体里的增量声明格式与 400 自动降级。
- MCP server 配在用户级 `<data_dir>/mcp.json`（默认 `~/.yomi/mcp.json`），不随 `daemon reload` 热更，改完用 `yomi mcp reload`；查看与探测用 `yomi mcp list` / `yomi mcp test <name>`。
- 完整说明见 `yomi doc mcp`（字段、暴露方式、超时、权限与重连边界、CLI）与仓库 `docs/MCP.md`、`docs/CONFIG.md`。
