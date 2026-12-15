# 通道（channels）

相关：`yomi doc config`（配置字段与改完怎么生效）、`yomi doc sessions`（会话与 `/bind`）。

## 命令

| 命令 | 作用 |
| --- | --- |
| `yomi channel connect <feishu\|weixin>` | 扫码换凭据并写进配置（进程内跑完，不需要 daemon 在跑）。`feishu` 可加 `--domain lark`；`weixin` 支持 `--qr-png <路径>`、`--verify-code <数字>`、`--timeout <秒>` |
| `yomi channel new-thread --chat <oc_> --text <任务>` | 在飞书群起一个新话题，并在绑定该话题的新会话里执行任务；返回 `session_id` / `thread_url` |
| `yomi doctor` | channels 行只显示实例接收状态（`receiving` / `not receiving` / `error`），不验凭据、不探活 |

IM 内的命令（通道会话里发）：`/bind <session_id>` 把本对话改绑到已有会话（admin）；`/thread <文本>` 一次性开话题，`/threads on\|off\|reset` 按群覆盖话题回复；`/settings`（飞书，admin）改 @、话题回复（话题内不显示）、模型、ctx 比例、watch（仅群）；云文档权限申请用 `/permits` `/approve` `/deny` 处理；`/cron` 只看发往本会话的定时任务，`--all` 看全部。

`/channel connect <platform>` 是 GUI 与 TUI 里的同一个入口。注意区分：`/bind` 是「把这段聊天绑到某个会话」，`/channel connect` 是「接入一个新的平台通道」。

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
