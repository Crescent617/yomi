# 配置

相关：`yomi doc channels`（通道字段、门禁与 connect）、`yomi doc debug`（日志与 rpc）。

## 命令

| 命令 | 作用 |
| --- | --- |
| `yomi config show` | 打印生效配置（含全部默认值） |
| `yomi config get <key>` | 读单值（嵌套 key 如 `agent.default_model`）；不存在即 exit 1 |
| `yomi config set <key> <value>` | 写值（支持嵌套 key，如 `env.SEARXNG_URL`）；改完 `yomi daemon reload` 生效（分段规则见下） |
| `yomi config schema` | 打印配置的 JSON Schema（由代码生成，永不漂移；仓库 `docs/config-schema.json` 即其输出，有测试锁定） |

这四个子命令都只动文件，不需要 daemon 在跑。生效与差异查询在 `yomi daemon` 下：`reload`（应用盘上那份）、`config`（盘上与运行中的差异）。

相关：`yomi daemon auth-hash [密码]`——算 socket 密码的 blake3 哈希。省略密码则从 stdin 读（不进 shell history）；`--generate` 生成随机高熵 token，输出明文 token + 哈希 + 配置指引（抗暴力破解全靠 token 熵，推荐）。

## 行为要点

- 配置文件默认 `~/.yomi/config.toml`（`-c/--config` 全局可换）。
- `get`/`set` 按 `.` 分隔走 JSON 对象取值，数组字段（如 `[[models]]`）无法按键索引——改数组请直接编辑配置文件。
- `[env]` 段：启动时注入进程环境且**覆盖宿主同名变量**；改与删都须 `daemon restart` 才生效——重启子进程会先清掉旧注入值再重读 `[env]`。
- 改完配置如何生效（`yomi daemon reload` 的分段规则）：
  - **值类（其余全部）**：立即生效。`[[channels]]` 走实例级收敛——gate 参数（`require_mention`、白名单等）就地换；增删启停与凭据轮换走蓝绿重建（先探活再切换，凭据改错保留旧连接）。
  - **资源类**：`data_dir`、`log_dir`、`socket_auth_hash`、`[env]`、`skill_folders`、`skill_scan_depth`、`max_checkpoints`——进程启动时已构建，reload 拒绝并点名，改完 `yomi daemon restart`。
  - 没有部分生效：命中资源类时值类改动也不落。daemon 不改你的文件，失败原因见 `yomi daemon config`，盘上内容原样保留。
- GUI 另从 `~/.env`（Windows 为 `%USERPROFILE%\.env`）读环境变量，改后重启 GUI。
- 出站连接遵循标准代理环境变量：`[env]` 里设 `HTTPS_PROXY`（大小写皆可，`ALL_PROXY` 兜底）后，飞书长连接与 REST 调用一起走该 HTTP 代理；`NO_PROXY` 列出的主机直连。都未设时全部直连。
- 字段全量参考：仓库 `docs/CONFIG.md`；搜索类 env（SearXNG/Kimi/Serper/Brave）见 `yomi doc websearch`。

## System prompt 模板

`[agent].system_prompt` 与子代理 `agents/<name>/ROLE.md` 支持 Jinja2 语法；不含 `{{` / `{%` / `{#` 时按纯文本原样使用。改完 `yomi daemon reload` 热生效，下一轮会话 spawn 用新模板（正在跑的 turn 与 `/clear` 不换）。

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
| `builtin_sp` | string | 内置 SP（`{{name}}` 已替换为 `name`，直接输出即可） |
| `is_watch_mode` | bool | 当前会话是否处于 `/watch` 观察模式 |
| `is_sub_agent` | bool | 是否子代理 |
| `channel_routed` / `enable_attachments` | bool | 是否通道会话 / 是否开启附件契约 |
| `channel` / `platform` / `chat_id` | string | 通道实例名 / 平台名 / 群 ID（子代理继承父会话）；非通道会话为 `""`（`{% if chat_id %}` 为 false） |

- **include 路径**：`{% include "extra-rules.md" %}` 只从 `$YOMI_DATA_DIR/prompts/` 读取（支持子目录），拒绝绝对路径、`..` 与符号链接逃逸，单文件上限 64 KiB。
- **报错与兜底**：模板语法错误在 `reload` / 写盘时直接拒绝并保留旧配置；运行期错误（如 include 文件事后被删、循环超步数上限）记 warn 并回退内置 SP。
- **预览**：`yomi rpc preview_system_prompt` 预览本地新会话；加 `'{"chat_id":"oc_…"}'` 按该群实际路由与 watch 状态预览（该群须已有会话映射）。
- `# Attachments`、`# Mentions`、`# Watch mode` 已内置在 `sp.md` 里按条件渲染；自定义 `system_prompt` 完整接管 base 段，用 `{{builtin_sp}}` 可继承当前模式下渲染好的完整内置 SP。模板之后仍由系统追加群/会话 rules、`AGENTS.md`、项目指令（GUI 项目面板配置，存 `projects.instruction`，上限 4 KiB）、扩展 snippets、`# Skills`、`# Environment`。

## socket 鉴权（ws 远端 attach）

daemon 只听 unix socket 或明文 ws——TLS 靠反代终结，客户端连 `wss://`。鉴权在 ws Upgrade 握手查 `Authorization: Bearer`，不过即 401（映射 PermissionDenied）。

1. daemon 端：`yomi daemon auth-hash --generate`，把输出的哈希写入 `socket_auth_hash`（或 env `YOMI_SOCKET_AUTH_HASH`）。
2. 客户端：env 设 `YOMI_SOCKET_AUTH` 为明文 token。

边界与坑：

- unix socket 不查鉴权（靠文件权限）。
- **ws 监听未配鉴权 = 端口可达即完整 RPC（含 shell 执行）**，daemon 启动会警告。
- `YOMI_EXTRA_SOCKET` 可加第二个监听（如 `ws://0.0.0.0:57231` 供反代），同样按 `socket_auth_hash` 校验。
- `tcp://` 已移除，裸 `host:port` 一律按 ws 解析；Windows 默认 IPC = `ws://127.0.0.1:57231`。
- 设计决策见仓库 `docs/design/socket-auth.md`。
