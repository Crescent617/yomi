# 配置

## 命令

| 命令 | 作用 |
| --- | --- |
| `yomi config show` | 打印生效配置（含全部默认值） |
| `yomi config get <key>` | 读单值（嵌套 key 如 `agent.default_model`）；不存在即 exit 1 |
| `yomi config set <key> <value>` | 写值（支持嵌套 key，如 `env.SEARXNG_URL`）；改完 `yomi config reload` 生效（分段规则见下） |
| `yomi config reload` | 让 daemon 从磁盘热更配置（不重启）：channels 段即时生效；结构性字段保持原值并点名提示需重启 |
| `yomi config schema` | 打印配置的 JSON Schema（由代码生成，永不漂移；仓库 `docs/config-schema.json` 即其输出，有测试锁定） |

相关：`yomi daemon auth-hash [密码]`——算 socket 密码的 blake3 哈希。省略密码则从 stdin 读（不进 shell history）；`--generate` 生成随机高熵 token，输出明文 token + 哈希 + 配置指引（抗暴力破解全靠 token 熵，推荐）。

## 行为要点

- 配置文件默认 `~/.yomi/config.toml`（`-c/--config` 全局可换）。
- `get`/`set` 按 `.` 分隔走 JSON 对象取值，数组字段（如 `[[models]]`）无法按键索引——改数组请直接编辑配置文件。
- `[env]` 段：启动时注入进程环境且**覆盖宿主同名变量**；改与删都须 `daemon restart` 才生效——重启子进程会先清掉旧注入值再重读 `[env]`。
- 改完配置如何生效（`yomi config reload` 的分段规则）：
  - **即时生效**：`[[channels]]` 全段——gate 参数（`require_mention`、白名单等）就地热更；增删启停与凭据轮换走实例级重建（先探活再切换，凭据改错保留旧连接）。
  - **只更新快照、下次重启才完全生效**：`[agent]`、`[tasks]`、`[[models]]`、`[gc]`、`[features]`、`auto_approve`、`max_checkpoints`——reload 响应里列在 `pending_restart`。
  - **必须重启**：`data_dir`、`log_dir`、`socket_auth_hash`、`[env]`、`skill_folders`、`skill_scan_depth`——reload 不拒绝，这些字段保持当前生效值并在输出里点名（`requires daemon restart`），磁盘保留你的修改，重启后生效。
  - 失败语义：应用失败时内存保持旧配置、磁盘回滚到上一份生效内容（被拒的盘上内容备份为 `config.toml.rejected-<时间>.bak`，路径在错误消息里）；配置文件缺失时 reload 直接报错、保持现状。
- GUI 另从 `~/.env`（Windows 为 `%USERPROFILE%\.env`）读环境变量，改后重启 GUI。
- 出站连接遵循标准代理环境变量：`[env]` 里设 `HTTPS_PROXY`（大小写皆可，`ALL_PROXY` 兜底）后，飞书长连接与 REST 调用一起走该 HTTP 代理；`NO_PROXY` 列出的主机直连。都未设时全部直连。
- 通道访问控制：`allowed_*`/`blocked_*` 是全局名单；`chat_users` 按群追加授权（`chat_id → 用户列表`，`"*"` = 该群全员开放，thread 继承，blocked 优先）。
- 字段全量参考：仓库 `docs/CONFIG.md`；搜索类 env（SearXNG/Kimi/Serper/Brave）见 `yomi doc websearch`。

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
