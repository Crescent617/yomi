# 通道（channels）

相关：`yomi doc config`（reload 生效规则）、`yomi doc sessions`、`yomi doc wire`（事件帧与订阅）。

## 命令

| 命令 | 作用 |
| --- | --- |
| `yomi channel connect <feishu\|weixin>` | 扫码换凭据写进配置（无需 daemon）。`--qr-png <路径>`、`--timeout <秒>`（默认 300）通用；`feishu` 可加 `--domain lark`，`weixin` 可加 `--verify-code <数字>` |
| `yomi channel new-thread --chat <oc_> --text <任务>` | 飞书群开新话题、在新绑定会话执行，返回 `session_id`/`thread_url` |
| `yomi doctor` | channels 行只显示接收状态（`receiving`/`not receiving`/`error`），不验凭据、不探活 |

`/channel connect <platform>` 是 GUI/TUI 接入口，与改绑会话的 `/bind` 不同。

## 平台能力对照

| 能力 | feishu | telegram | weixin（个人号，iLink） |
| --- | --- | --- | --- |
| 群聊 | 有，默认需 @ | 有，默认需 @ | 无，只能单聊 |
| 主动推送（cron） | 可以 | 可以 | 不行（24h 内被动回） |
| 状态卡 | 有 | 无（进度仅「正在输入」） | 无（进度仅「正在输入」） |
| 回执表情 | 有（含完成态 ✅/😭） | 有（👀/👌/🙏） | 无 |
| 话题（thread） | 有 | 引用回复 | 无 |
| 图片 / 文件 | 双向 | 双向 | 双向，单条 ≤25 MiB |
| 云文档评论触发 | 有 | 无 | 无 |
| 运行轨迹 | 默认附折叠面板 | 默认不附 | 默认不附（`tool_trace=true` 可开） |

## 配置结构

```toml
[[channels]]
name = "weixin" # 唯一实例名
enabled = true
allowed_users = ["o9cq…@im.wechat"]

  [channels.platform]
  type = "weixin" # feishu | telegram | weixin
  bot_token = "…"
```

凭据：`feishu` 要 `app_id`+`app_secret`，`telegram` 要 `token`，`weixin` 要 `bot_token`（可选 `base_url`/`account_id`）。通道级字段默认值查 `yomi config schema`：

- 门禁顺序：`enabled`（`false` 不启用）→ `blocked_chats`/`blocked_users`（完全静默拒绝）→ `chat_users`（`chat_id = [用户]` 按群追加，命中即跳过 `allowed_*`；列表值 `"*"` 全放该群，键名写 `"*"` 无效）→ `allowed_chats`/`allowed_users`（空 = 全放；未放行收到 🙏 或无回复）→ `require_mention`（群聊需 @，默认开）。
- `admin_users`：鉴权 admin 命令、审批按钮与权限申请；**空列表全拒**（`allowed_*` 空则全放）。
- 行为：`observability`（状态卡与回执）、`tool_trace`、`history_context`（注入最近几条）、`reply_in_thread`、`mid_run_split`、`auto_approve_level`。
- `disabled_events`（飞书 `"reaction"`/`"doc_comment"`/`"welcome"`）：仅停内核消费（零平台 API 调用），不影响 WS 广播。
- `wake_on_reaction`（默认 `false`）：关闭时普通会话只把运行中收到的表情 steer 进当前轮、空闲丢弃；开启后空闲会话收到已映射消息的表情也 steer 起新轮并公开回复；`/watch` 会话不受影响（始终攒批静默镜像）。

生效走 `yomi daemon reload`（daemon 启动时无通道，新增通道须 `daemon restart`，`reload` 整份拒）。同名 `[[channels]]` 已存在时 `channel connect` **原位合并**：更新凭据与 `enabled` 等本次字段（`enabled` 恒置 `true`），`observability` 等非名单手配字段与注释保留，`platform` 子表以本次下发字段为准（新块未带的旧可选键如 `base_url` 会清掉回落默认，表头与行内注释保留）。同身份（`platform.type` 相同，飞书还须 `app_id` 相同）时 `admin_users` 取并集、名单沿用保留；换平台类型或飞书换 `app_id` 时 `allowed_users`/`allowed_chats`/`chat_users`/`blocked_users`/`blocked_chats` 重置为空默认、`admin_users` 用新块值（新块未下发则清空，如 weixin 块不写 `admin_users`；空 `admin_users` 全拒，防旧应用 `open_id` 拦新 owner）。备份在 `config.toml.bak`（含明文凭据，unix 0600，仅一份、再连覆盖）。

## 飞书用法

- 默认每话题独立会话，不开话题全群共用；话题内 `/model`、`/mention` 只改本话题，群顶层改全群；`/watch`、`/threads` 仅群顶层有效。`/thread <任务>`（`/t`）开新话题执行。
- 群内斜杠命令须 `@机器人`（私聊直接发）；`/help` 常用命令，`/help all` 全部。
- 规则文件分全群与单会话两层（路径见 `yomi doc sessions`），`/rules` 查看生效规则。
- 云文档 docx/sheet/bitable 评论 `@机器人` 触发，一文档一会话，回复落对应评论串（全文评论新开全文评论）。

IM 命令表（标 admin 的须发送者在 `admin_users` 内）：

| 分类 | 命令 | 作用 |
| --- | --- | --- |
| 对话 | `/steer <文本>`、`/queue <文本>`（`/q`）、`/stop`（`/s`） | 纠偏 / 排队下轮 / 停当前轮 |
| 上下文 | `/compact`、`/clear`（`/c`）、`/btw <问题>` | 压缩 / 清空 / 带历史无工具旁问（不落记录） |
| 模型 | `/models`（`/ml`）、`/model [key]`（`/m`） | 列模型 / 查看/切换当前话题（或群）模型 |
| 设置 | `/settings`（`/set`，admin） | 下拉卡改 @、话题回复、模型、上下文窗口、watch |
| 群设置 | `/mention [on\|off\|reset]`（改限 admin）、`/threads [on\|off\|reset]`（改限 admin，仅群顶层）、`/bind [session_id]`（改绑限 admin） | 查看/覆盖话题或群 @ / 查看/覆盖群话题回复 / 查看/改绑会话 |
| 自动化 | `/cron [--all]`（admin）、`/subscribe [chat_id] [-r]`、`/unsubscribe` | 定时任务暂停/恢复/删除卡 / 本话题或本群 run 完成通知（默认私聊，给 `chat_id` 发至该群；`-r` 含本群话题，限群顶层）/ 取消本作用域通知 |
| 队列后台 | `/mailbox`、`/bg [--all]`（均 admin） | 查看/撤回/清空 steer/queue / 查看/停止后台 shell 与子代理 |
| 状态 | `/info`（`/i`）、`/sessions [offset]`、`/status`、`/usage [天数]`（后三条 admin） | 会话/群 ID / 最近会话链接 / daemon 概况 / token 用量（默认 7 天，上限 90） |
| 云文档权限 | `/permits`、`/approve <id> [view\|edit\|full_access]`、`/deny <id>`（均 admin） | 查看 / 批准（可指定级别）/ 拒绝申请 |
| 运维 | `/restart`（admin） | 重启 daemon（打断在跑轮） |

Watch（群顶层 `@机器人 /watch on`、`@机器人 /watch off` 开关，限 admin，`/settings` 面板亦可改）：

- 全群普通消息（无需 @）与表情镜像给观察者会话；3 秒窗口或满 50 条攒批注入，单条超 2048 字符截断；图片/文件只镜像占位符（凭 `msg_id` 用 skill 拉）。
- 期间不发状态卡、不流式、不自动回复、不触发订阅通知；发言由 bot 调 `lark` skill（无 skill 则只读）。
- 关闭后切回普通模式，复用同一会话并保留观察上下文。

## 微信限制

- 用户最后一条消息后 24 小时内可回、条数有限，超窗服务端拒绝（`ret -2` 为超窗或越权）。
- `ret -14` = token 失效，只能重跑 `yomi channel connect weixin` 扫码。
- 一条消息一个 item：文本与媒体分开发，说明文字先发。入站图片进上下文、文件/视频下载到工作区附件目录；出站按扩展名选气泡；语音只取微信自带转写（无转写留一行说明）。

## 事件订阅与排查

- `yomi events --channels [--channel <name>] [--raw]`：入站事件 NDJSON（门禁前广播，卡片 `token` 脱敏 `<redacted>`）。WS 订阅与 `resolve_channel_session` 见 `yomi doc wire`。
- 排查：启动日志看 `starting channel channel=<name>`（微信另有 `starting WeChat (iLink) long-poll receiver`）；进不来按 `yomi doc channels 配置结构` 的门禁顺序与通道在线状态查；发不出微信查 24h 窗口、飞书查应用权限（看错误回执与 daemon 日志）。
