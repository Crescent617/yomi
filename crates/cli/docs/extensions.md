# 扩展点总览

脚本扩展走文件系统约定：目录即注册表，执行位即开关，无需集中配置（外挂 tool 仍需 `tool.json`）。

- **生效时机**：hook 与触发器每次事件实时检查文件系统（`chmod ±x` 即生效）；外挂 tool 在会话 agent spawn 时合并（新会话或 respawn 生效，`/clear` 不刷新）；插件 `mcp.toml` 在 `extension install`/`remove` 或 `yomi mcp reload`/`yomi daemon reload` 时热更。
- **公共 env 与契约**：hook/tool/触发器子进程注入 `YOMI_DATA_DIR`（`<data_dir>/bin` 进 PATH）与 `YOMI_STATE_DIR`；`YOMI_SESSION_ID` 仅在 `pre_tool_use`、4 个会话通知点与外挂 tool 注入，daemon 两点与触发器显式移除（防残留）。stdin 均单行 JSON 带 `"v":1`（只增不改）。

| 机制 | 位置 / 入口 | 触发 | 契约文档 |
|---|---|---|---|
| hook | `$YOMI_DATA_DIR/hooks/<事件>/` | `pre_tool_use`、turn/post_tool_use/pre_compact/daemon 事件 | `yomi doc hooks` |
| 外挂 tool | `$YOMI_DATA_DIR/tools/<名>/` | 模型工具调用 | `yomi doc tools` |
| 飞书卡片触发器 | `$YOMI_DATA_DIR/channels/feishu_card_triggers/` | 卡片回调 `value.action` 为 `ext_<名>` | `yomi doc card-triggers` |
| 扩展包 | GitHub 仓或本地目录 + `ext.toml`（可选 `mcp.toml`） | `yomi extension install\|list\|remove` | `yomi doc ext-pkg` |
| ext 会话路由 | `yomi rpc route_session`（无目录） | 外部系统按 `(source, key)` 路由会话 | `yomi doc sessions` |
| 外部插件（wire 长连接） | 任意进程，连 `YOMI_SOCKET` | `subscribe_channel_events` 订阅事件、RPC 驱动会话 | `yomi doc wire` |

扩展包是 cron/hooks/bin/snippets/mcp 的安装与生命周期层：实体复制进 `<data_dir>/extensions/<名>`，重装原位刷新（hooks/bin 以 symlink 挂载，cron 内容随包更新但不动 `schedule`/`max_runs`/`expires_at`）、统一卸载；包内 `mcp.toml` 声明 MCP server（见 `yomi doc mcp`），install/remove 后自动热更。v1 不挂载 `tools/`（外挂 tool）/`skills/`/触发器目录。

skill 是知识包而非可执行脚本，见 `yomi doc skills`。
