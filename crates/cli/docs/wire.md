# Wire 协议（插件与外部客户端）

yomi CLI、TUI、GUI 与 daemon 之间的 JSON 协议，外部插件可用来订阅事件、驱动会话。相关：`yomi doc extensions`、`yomi doc channels`、`yomi doc debug`。

## 连接与鉴权

- 地址由 `YOMI_SOCKET` 指定，支持 `unix:///path/daemon.sock`、`ws://host:port`、`wss://host:port`。
- Unix socket 靠文件系统权限控制访问，不做应用层鉴权。
- ws/wss 在升级握手时鉴权：daemon 侧配置 `socket_auth_hash`（用 `yomi daemon auth-hash` 生成），客户端带明文 token（环境变量 `YOMI_SOCKET_AUTH`）。
  - 原生客户端：HTTP 头 `Authorization: Bearer <token>`。
  - 浏览器：无法设自定义头，改用子协议 `Sec-WebSocket-Protocol: yomi.v1, yomi.auth.<token>`。

## 帧格式与握手

每帧为 4 字节大端 `u32` 长度 + JSON payload（WebSocket 下装在 binary message 里），单帧上限 8 MiB。帧类型由 `type` 字段区分：

```json
// 请求（无参数方法 method 直接写字符串，如 "method":"hello"）
{"type":"request","id":1,"method":{"get_session":{"session_id":"sess_…"}}}
// 成功响应
{"type":"response","id":1,"body":{"status":"ok","result":{}}}
// 失败响应（code 如 session_error / unsupported_method / resolve_channel_session_failed）
{"type":"response","id":1,"body":{"status":"err","error":{"code":"…","message":"…","detail":null}}}
// 服务端推送：会话事件 / 通知 / 通道事件 / 心跳
{"type":"event","session_id":"sess_…","event_id":"evt_…","event":{}}
{"type":"noti","connection_lost":{"session_id":"sess_…"}}
{"type":"channel_event","channel":"my-feishu","platform":"feishu","event":{"type":"bot_added_to_chat","chat_id":"oc_…"}}
{"type":"ping"}
```

连上后先调 `hello`：

```json
{"type":"response","id":1,"body":{"status":"ok","result":{"proto":35,"min_proto":35,"instance_id":"…","version":"0.13.13"}}}
```

- 兼容判定是窗口重叠（`server.proto >= client.min_proto && server.min_proto <= client.proto`），不是相等。
- 纯增量改动（新方法、新事件变体、带默认值的新可选字段）不升 `proto`：daemon 收到不认识的方法回 `unsupported_method` 而不断连；客户端收到不认识的事件/通知帧跳过即可。
- 服务端发 `ping` 保活，客户端回 `pong`；长 RPC 期间以收到任意帧判活。

## 方法发现

方法名与参数 schema 由代码里的 `ReqMethod` 生成：

```sh
yomi rpc --help                                  # 列出全部方法名
yomi rpc resolve_channel_session --help          # 单个方法的参数 JSON Schema（无需 daemon）
yomi rpc get_session '{"session_id":"sess_…"}'   # 直接调用
```

## 订阅模型

| 方法 | 范围 | 回放 | 说明 |
| --- | --- | --- | --- |
| `subscribe` | 单个 `session_id` | 支持 `after_event_id` | 先补缓冲历史再切实时，按 `event_id` 去重 |
| `subscribe_all` | 全部会话 | 无 | 实时事件流 |
| `subscribe_channel_events` | 入站通道事件 | 无 | `unsubscribe_channel_events` 取消 |

- 每条 WS 连接只保留一个通道事件订阅：不同连接互不影响，可同时订阅；同一连接再次调用 `subscribe_channel_events` 会替换上一个，断开自动清理。
- 订阅方消费慢导致服务端发送队列满时，丢弃该帧并记 warn；通道事件单帧超 4 MiB 同样丢帧保连接。
- 断线重连需重新订阅。Rust `RemoteKernel` 会自动重订阅活跃会话与通道事件，并把多个本地订阅合并成一条 WS 订阅（并集过滤、本地分发）。

## 通道事件格式

`subscribe_channel_events { channel?: string, raw?: bool }`：`channel` 省略为全部通道，`raw` 默认 `false`。事件在通道收到后、门禁（名单 / @ 判断）之前广播，被门禁拦下的消息也会推送；机器人自己的回声不透传。

`event.type` 共 6 种已解析事件：

| `event.type` | 平台 | 主要字段 |
| --- | --- | --- |
| `message` | 全部 | `external_chat_id`、`external_user_id`、`external_message_id`、`content`、`is_group`、`thread_id`、`root_id`、`raw_text` |
| `message_reaction` | 飞书 | `message_id`、`emoji_type`、`operator_open_id`、`action_time`（毫秒） |
| `doc_comment_added` | 飞书 | `file_token`、`file_type`、`comment_id`、`reply_id`、`commenter_open_id` |
| `doc_permission_applied` | 飞书 | `file_token`、`file_type`、`permission`、`applicant_users`、`applicant_chats` |
| `card_action` | 飞书 | `operator_open_id`、`chat_id`、`message_id`、`token`、`value`、`inputs` |
| `bot_added_to_chat` | 飞书 | `chat_id` |

`raw: true` 只额外补 yomi 不解析的平台事件（如飞书 `im.message.reaction.deleted_v1`、已读回执，Telegram 非 `Message` 的 update），已解析的 6 类不重复发。飞书原始事件的 `header.token` 与顶层 `token` 已剔除：

```json
{"type":"channel_event","channel":"my-feishu","platform":"feishu","event":{"type":"raw","event_type":"im.message.reaction.deleted_v1","payload":{}}}
```

- `card_action.token` 是 30 分钟有效的改卡授权，`inputs` 可能含用户表单输入；`yomi events --channels` 输出会把 `token` 替换为 `"<redacted>"`。
- 飞书 `message_reaction` 入站只有 `message_id`，不带 `chat_id`。
- Telegram `getUpdates` 默认不下发 `message_reaction`，需在 Bot API 侧配置 `allowed_updates`；未知 update 依赖 teloxide 回填原始 JSON，未回填时只带 `update_id`，`event_type` 为 `"unknown"`。

## 按通道解析会话（resolve_channel_session）

通道事件不带 `session_id`（广播时可能尚未建会话）。用 `resolve_channel_session` 按入站路由规则查/建会话，再调 `send_message` / `send_steer` 或订阅会话输出：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `channel` | 必填 | `[[channels]].name` |
| `chat_id` | `null` | `create = true` 时必填（作为回复目标）；纯查询可省 |
| `thread_id` / `root_id` / `message_id` | `null` | 话题与消息 ID，用于推导 mapping key |
| `is_group` | `true` | 是否群聊。私聊必须传 `false`（飞书私聊与群聊同为 `oc_` 前缀，私聊默认不开话题，除非单独 `/threads on`） |
| `mapping_key` | `null` | 非空时跳过推导，直接按该 key 查/建 |
| `create` | `false` | `false` 只读查询；`true` 未命中时创建会话并绑定 |

返回 `{ "session_id": "sess_…" | null, "mapping_key": "…", "created": bool }`。`create = false` 未命中时 `session_id` 为 `null`；`create = true` 复用已有会话时 `created` 为 `false`。

mapping key 规则：

- `reply_in_thread` 生效时（群聊默认跟随通道配置，或 `/threads on` 覆盖）：话题内先按推导键（有 `root_id` 用 `root_id`，否则用 `thread_id`）查映射，未命中再回退查载荷内另一别名（`thread_id` / `root_id`）的已有映射；仍无映射且事件缺 `root_id` 时经平台解析根消息，根消息已有会话映射则归一到该根键，否则按推导键新建。顶层消息按 `message_id`。
- 不开话题：按 `thread_id`（无话题则 `chat_id`）。
- 云文档评论会话：按 `doc:{file_type}:{file_token}`，一文档一会话。
- 新建会话的回复锚点与入站一致：仅在话题内或 `reply_in_thread` 生效时记录 `message_id`，否则主流程回复不引用原消息。

## Rust 客户端

进程内或 Rust 插件用 `kernel::client::{KernelApi, RemoteKernel}`（本地 `Kernel` 与 `RemoteKernel` 实现同一 trait）：

```rust
let client = RemoteKernel::connect(&addr).await?;
let mut rx = client.subscribe_channel_events(Some("my-feishu".into()), false).await?;
while let Some(ev) = rx.recv().await {
    // ev.channel / ev.platform / ev.event
}
```
