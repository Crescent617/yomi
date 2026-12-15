# 通道（channels）

相关：`yomi doc config`（配置字段与改完怎么生效）、`yomi doc sessions`（会话与 `/bind`）。

## 命令

| 命令 | 作用 |
| --- | --- |
| `yomi channel connect <feishu\|weixin>` | 扫码换凭据并写进配置（进程内跑完，不需要 daemon 在跑）。`feishu` 可加 `--domain lark`；`weixin` 支持 `--qr-png <路径>`、`--verify-code <数字>`、`--timeout <秒>` |
| `yomi channel new-thread --chat <oc_> --text <任务>` | 在飞书群起一个新话题，并在绑定该话题的新会话里执行任务；返回 `session_id` / `thread_url` |
| `yomi doctor` | channels 行只显示实例接收状态（`receiving` / `not receiving` / `error`），不验凭据、不探活 |

IM 斜杠命令在通道会话里发，飞书命令表与 watch 玩法见下文「飞书玩法」。`/channel connect <platform>` 是 GUI/TUI 接入通道的入口，与改绑会话的 `/bind` 不同。

## 平台能力对照

| 能力 | feishu | telegram | weixin（个人号，腾讯 iLink） |
| --- | --- | --- | --- |
| 群聊 | 有，默认需 @ 触发 | 有，默认需 @ 触发 | 没有，只能单聊 |
| 主动推送（cron 投递） | 可以 | 可以 | **不行**：只能在你最后一条消息后 24 小时内回 |
| 状态卡片 / 表情回应 | 有 | 无 | 无（进度只用「正在输入」） |
| 话题（thread） | 有 | 引用回复 | 无 |
| 图片 / 文件 | 双向 | 双向 | 双向，单条上限 25 MiB；语音只取微信自带转写 |
| 云文档评论触发 | 有 | 无 | 无 |
| 运行轨迹 | 默认附折叠面板 | 默认不附 | 默认不附（`tool_trace = true` 可开） |

## 配置结构

```toml
[[channels]]
name = "weixin"          # 通道实例名，唯一
enabled = true
allowed_users = ["o9cq…@im.wechat"]   # 空 = 不限制

  [channels.platform]
  type = "weixin"        # feishu | telegram | weixin
  bot_token = "…"        # 扫码得到
```

`feishu` 要 `app_id` + `app_secret`，`telegram` 要 `token`，`weixin` 要 `bot_token`（可选 `base_url` / `account_id`）。门禁与观察项都是通道级字段，不写就是默认值：

- 名单：`allowed_users` / `allowed_chats`（空 = 全放行）、`blocked_users` / `blocked_chats`（最高优先）、`chat_users`（按群追加 `chat_id → [用户]`，`"*"` = 该群全放）、`admin_users`（`/restart`、`/permits`、审批按钮的鉴权）。
- 观察项：`observability`（状态卡与运行回执）、`tool_trace`、`history_context`（触发时注入最近几条）、`reply_in_thread`、`mid_run_split`、`auto_approve_level`。
- 事件开关：`disabled_events`（飞书可写 `"reaction"` / `"doc_comment"` / `"welcome"`）：只关 yomi 内核对该事件的消费（零平台 API 调用），不影响 WS 订阅广播。
- 表情唤醒：`wake_on_reaction`（默认 `false`）——普通会话只在运行中把表情 steer 进当前轮，空闲时丢弃；设为 `true` 后，空闲会话收到已映射消息上的表情也会 steer 起新轮并公开回复（`/watch` 会话不受此开关影响，始终攒批静默镜像）。

字段全量用 `yomi config schema` 查（由代码生成）。

## 生效方式

门禁参数改完 `reload` 就地生效；增删启停、换凭据走蓝绿重建（凭据改错保留旧连接）。启动时无通道的 daemon 新增通道（含首次 `channel connect`）须 `daemon restart`，`reload` 会整份拒绝。分段规则见 `yomi doc config`。

`yomi channel connect` 写配置是**整块替换**同名通道块：手写的名单、`observability`、`enabled = false` 都会被覆盖，写前原文件留在 `config.toml.bak`（含凭据明文，权限 0600；只有一份，再连一次会覆盖它）。

## 飞书玩法

### 会话与作用域

- **话题绑定会话**：默认每个话题（thread）绑定独立会话，不开话题则全群共用一个会话；`/thread <任务>`（`/t`）从当前消息开新话题执行。
- **群内命令必须 @**：群里任何斜杠命令都要 `@机器人`，私聊直接发。`/help` 看常用命令，`/help all` 看完整列表。
- **作用域跟随位置**：话题内发 `/model`、`/mention` 只改当前话题，群顶层发改全群；`/watch`、`/threads` 仅群顶层有效。
- **群规则文件**：`~/.yomi/channels/rules/<chat_id>.md` 管全群会话，`~/.yomi/sessions/rules/<session_id>.md` 管单个会话（ID 用 `/info` 查）；`/rules` 查看当前生效规则。

### 常用命令

| 分类 | 命令 | 作用 |
| --- | --- | --- |
| 对话控制 | `/steer <文本>`、`/queue <文本>`（`/q`）、`/stop`（`/s`） | 运行中插话纠偏 / 排队等下轮 / 停止当前轮 |
| 上下文 | `/compact`、`/clear`（`/c`）、`/btw <问题>` | 压缩上下文 / 清空重来 / 带完整历史无工具旁问，不落会话记录 |
| 模型 | `/models`（`/ml`）、`/model [key]`（`/m`） | 列出模型 / 查看或切换当前话题（或群）的模型 |
| 设置面板 | `/settings`（`/set`，admin） | 下拉卡片改：是否需 @、话题回复、模型、上下文窗口（25%/50%/75%/100%）、watch |
| 群设置 | `/mention on\|off\|reset`、`/threads on\|off\|reset`、`/bind [session_id]` | 按群或话题覆盖 @ 开关 / 按群覆盖话题回复 / 查看或改绑会话（改绑限 admin） |
| 自动化 | `/cron [--all]`、`/subscribe [chat_id] [-r]`、`/unsubscribe` | 暂停/恢复/删除定时任务卡片 / 跑完私聊通知（`-r` 含本群话题）/ 取消通知 |
| 后台与队列 | `/mailbox`、`/bg [--all]` | 查看、撤回或清空排队的 steer/queue 消息 / 查看并停止后台 shell 与子代理 |
| 状态 | `/info`（`/i`）、`/sessions [offset]`、`/status`、`/usage [天数]` | 查会话与群 ID / 最近会话跳转链接 / daemon 运行概况 / token 用量（默认 7 天，上限 90） |
| 云文档权限 | `/permits`、`/approve <id> [view\|edit\|full_access]`、`/deny <id>`（admin） | 查看 / 批准（可指定级别）/ 拒绝云文档权限申请 |
| 运维 | `/restart`（admin） | 重启 daemon（进行中的轮次会中断） |

### Watch 模式

1. 群顶层发 `@机器人 /watch on`（admin，或 `/settings` 里选 watch）开启：全群消息（无需 @）与表情回应都镜像给观察者会话，不再一问一答。
2. **攒批与截断**：按 3 秒窗口或满 50 条攒批注入；单条超 2048 字符截断，图片/文件只镜像占位符，需要时凭 `msg_id` 用 skill 拉取。
3. **静默观察**：watch 期间不发状态卡、不流式输出、不自动回复、不触发订阅通知；需要回复时由 bot 调 `lark` skill 发言，无对应 skill 则纯只读。
4. `@机器人 /watch off` 切回普通模式，复用同一会话，观察期的上下文保留。

### 表情回应与云文档评论

- **表情纠偏**：给已映射消息加表情会 steer 进当前轮；空闲唤醒与关闭开关（`wake_on_reaction`、`disabled_events`）见上节。
- **云文档评论**：在云文档（docx / sheet / bitable）评论里 `@机器人`，按「每文档一个会话」处理，回复落在对应评论串（全文评论新开全文评论）。

## 微信通道要记住的三件事

1. **只能被动回**：用户最后一条消息之后 24 小时内、条数有限。超窗口服务端拒绝，客户端无解——别用它做定时任务的主动投递。
2. **一条消息一个 item**：文本与媒体分两条发，说明文字先单独发一条。
3. **token 会失效**：服务端回 `ret -14` 时只能重新扫码 `yomi channel connect weixin`；`ret -2` 是超出 24 小时窗口或越权发送。

媒体：入站图片下载后进上下文，文件与视频下载到工作区附件目录；出站按扩展名自动选图片/视频/文件气泡。语音只取微信自带的转写文字，没有转写就留一行说明。

## 插件订阅通道事件

- `yomi events --channels [--channel <name>] [--raw]`：把入站通道事件按 NDJSON 打到终端（门禁前广播，未 @ 的消息也能看到；卡片回调的 `token` 输出时脱敏）。
- WS 协议提供 `subscribe_channel_events` / `unsubscribe_channel_events` 订阅事件，`resolve_channel_session` 按入站路由规则查/建会话。

帧格式、事件字段、raw 语义、订阅与重连规则、mapping key 参数详见 `yomi doc wire`。

## 排查

- 日志里通道起没起：`starting channel channel=<name>`；微信另有 `starting WeChat (iLink) long-poll receiver`。
- 凭据坏：飞书看 daemon 日志与发送失败回执（`doctor` 不验凭据、不探活）；微信看 `ret -14`。
- 消息进不来：先看 `allowed_users` / `blocked_users` / `require_mention` 三道门（名单外收到 🙏 或无回复，屏蔽名单完全静默），再看通道是否在线。
- 回复发不出去：微信多为 24 小时窗口；飞书多为应用缺权限（看发送错误回执与 daemon 日志）。
