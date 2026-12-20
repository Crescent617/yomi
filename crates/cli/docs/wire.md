# Wire 协议（插件与外部客户端）

相关：`yomi doc extensions`、`yomi doc config`（监听与鉴权配置）、`yomi doc channels`（通道配置）、`yomi doc debug`（`yomi rpc`/`events`）。

## 连接与鉴权

- 地址取 `YOMI_SOCKET`：`unix:///path/daemon.sock`、`ws://host:port`、`wss://host:port`。env `YOMI_EXTRA_SOCKET` 可给 daemon 另加一个监听（如本机 unix 之外再开 ws，共用同一鉴权；extra 绑定失败则启动失败）。
- daemon 只绑 unix/ws 监听，`wss` 由反代终结 TLS 转发到 ws；客户端可直连 `wss` 地址。unix socket 权限 `0600`，靠文件权限控制访问，无应用层鉴权。
- ws/wss 在 Upgrade 握手鉴权（未配哈希则开放，能连端口即可全量 RPC）：daemon 配 `socket_auth_hash`（`config.toml` 字段或 env `YOMI_SOCKET_AUTH_HASH`），值为 `blake3:<64 hex>` 哈希（`yomi daemon auth-hash [--generate]` 生成），格式非法启动报错；改动须 `yomi daemon restart`。
- 客户端 token 取 `YOMI_SOCKET_AUTH` 明文：原生客户端带 HTTP 头 `Authorization: Bearer <token>`，浏览器带 `Sec-WebSocket-Protocol: yomi.v1, yomi.auth.<token>`。两者任一通过即放行；服务端只在收到 `yomi.v1` 时回显它，浏览器不带 `yomi.v1` 会因无回显拒连。失败回 HTTP 401，服务端在下次 accept 前 sleep 300ms 限流爆破。

## 帧格式与握手

每帧 = 4 字节大端 `u32` 长度 + JSON payload（长度指 JSON 字节数不含前缀，WS 装在 binary message），单帧 ≤8 MiB：入站超 8 MiB 断连无错误响应，发送超 8 MiB 也报错断连：

```json
{"type":"request","id":1,"method":{"get_session":{"session_id":"sess_…"}}}
{"type":"response","id":1,"body":{"status":"ok","result":{}}}
{"type":"response","id":1,"body":{"status":"err","error":{"code":"session_error","message":"…"}}}
{"type":"event","session_id":"sess_…","event_id":"evt_…","event":{"model":{"compacting":{"active":true}}}}
{"type":"noti","title_updated":{"session_id":"sess_…","title":"…"}}
```

- `id`（`u64`）由响应原样带回配对；`method` 无参写字符串（`"method":"hello"`）、带参写对象。失败 `code` 如 `session_error`（此时 `detail` 带 `SessionError` JSON）、`<方法名>_failed` 或 `unsupported_method`；`detail` 为 `None` 时省略该键。
- `event` 是外部标签单键对象（空 `{}` 非法），外层键只有 `user`/`agent`/`model`/`tool`/`btw`（`Internal` 内部事件不上 wire）；`event_id` 按字符串序比较。
- `noti` 免订阅推给所有连接（`state_changed`/`title_updated`/`agent_activity`/`task_changed` 等）；`connection_lost` 仅 `RemoteKernel` 本地合成推送，daemon 不发。
- 服务端每 2s 独立发 `{"type":"ping"}` 保活，客户端回 `{"type":"pong"}`（客户端发 ping 服务端也回 pong）。长 RPC 以任意可解码入站帧判活（`RemoteKernel` 6s 无可解码帧才断连）。
- 连上先调 `hello`，`result` 例 `{"proto":36,"min_proto":36,"instance_id":"…","version":"0.13.22"}`；客户端自核窗口 `server.proto >= client.min_proto && server.min_proto <= client.proto`（响应缺 `min_proto` 按其 `proto` 计），daemon 不拒 `hello` 而不重叠须客户端断开（`RemoteKernel` 自行校验断开）。
- 纯增量不升 `proto`：未知方法回 `unsupported_method` 不断连（受下方阈值约束）。无法解码为 `WireMsg` 的坏帧在 daemon 与 `RemoteKernel` 读循环都计**连续坏帧数**：收到任意可解码帧即清零，连续第 17 帧（`>16`）断连。未超限时 daemon 对带可提取 `u64` `id` 的 request 回 `unsupported_method`、其余跳过，客户端跳过（均记 warn）。

## 方法发现与调用

```sh
yomi rpc --help                                  # 全部方法名（无需 daemon）
yomi rpc resolve_channel_session --help          # 参数 schema（无需 daemon；嵌套类型为示意）
yomi rpc get_session '{"session_id":"sess_…"}'   # 调用（参数也可管道 stdin 传入）
```

- `yomi rpc` 只回 `result` JSON，对订阅方法只拿 ack 不跟流；跟流用 `yomi events`（见 `yomi doc debug`），其输出为 NDJSON **内层对象**（无外层 `type:"event"`/`"channel_event"` 包装）。
- Rust 插件用 `kernel::client::{KernelApi, RemoteKernel}`：`RemoteKernel` 封装 hello 校验、心跳与断线重订阅。

## 订阅模型

| 方法 | 参数与回放 |
|---|---|
| `subscribe` | `session_id` 必填、`after_event_id` 可选（回放其后缓冲，省略则回放全部当前缓冲；id 不在缓冲时从二分查找下标起回放当前缓冲尾部，非从头全量，也不严格过滤 `event_id`），回放后转实时 |
| `subscribe_all` | 无参数；无回放，实时推全部会话事件 |
| `subscribe_channel_events` | `channel`/`raw` 见 `yomi doc wire 通道事件`；无回放，只推通道事件（无通道管理器时报 `subscribe_channel_events_failed`） |

- 订阅键按连接隔离：`subscribe` 按 `session_id` 并存、同会话替换重放，`subscribe_all` 与通道订阅各占固定键替换。三类键互不冲突——同连接混用 `subscribe` 与 `subscribe_all` 时重叠事件各推一次，须按 `event_id` 去重。取消：`unsubscribe`（`session_id`）/`unsubscribe_all`/`unsubscribe_channel_events`；断开全清。
- 合并与交接去重只在回放阶段：合并连续流式 chunk（同 `message_id` 的文本/思考 chunk、同 `message_id` 和 `tool_id` 的工具调用 delta，合并后保留末条 `event_id`），回放与实时交接的重叠事件按 `event_id` 去重；转纯实时后不再合并或去重。`btw` 只实时推不缓冲。
- 回放缓冲不是离线历史：每会话上限 1 万条，System/User/Assistant 消息入库（`MessageAdded`）即清空，`Stopped` 生命周期事件即删除缓冲（`Stopped` 本身仍实时推），daemon 重启即失。断线补历史消息用 `list_messages`，回放只补当前轮次的在途事件。
- 消费慢导致发送队列满，或通道事件序列化单帧 >4 MiB 时，丢帧记 warn、保连接（消费慢导致上游广播队列溢出时同样丢事件记 warn、继续收后续事件）。非 `RemoteKernel` 客户端断线重连须重订阅。

## 通道事件格式

`subscribe_channel_events`：`channel` 省略或 `null` 收全部，字符串精确匹配 `[[channels]].name`；`raw` 默认 `false`（只决定是否附加 raw 帧，6 类已解析事件照收）。名单/@ 门禁与 hub 判重前广播（被拦的也推；平台重投或重复到达的副本也会下发，内置 hub 的消费判重不影响本订阅，订阅方据此驱动副作用须自行幂等或按业务标识去重，注意 `card_action` 推送字段不含 `event_id`），不透传机器人聊天消息与 reaction 回声（bot 自发 @ 评论回复也滤掉）；raw 帧只给 WS 订阅者，不进 hub 分发。

下表列出 6 类已解析 `event.type`（除 `message` 外均为飞书；`event` 内为 `"type"` 加平铺字段）：所有列出字段的键都存在，标「可空」的 `Option` 字段值为 `null`（不省略键），Vec 字段为数组，其余列出字段非 null。

| `event.type` | 主要字段 |
|---|---|
| `message` | `external_chat_id`、`external_user_id`、`is_group`、`is_mention`、`content`（`ContentBlock[]` 非字符串，文本项 `{"type":"text","text":"…"}`）；可空：`external_message_id`、`thread_id`、`root_id`、`raw_text`。飞书 `content` 的 `text` 是加工后文本（带元数据头，含 bot 与他人的 @ 标签），不是原始输入；剥掉 bot @ 的正文在 `raw_text`（其他用户 @ 仍保留为 `<@open_id>名字`） |
| `message_reaction` | `message_id`（无 `chat_id`）、`emoji_type`、`operator_open_id`；可空：`action_time`（毫秒）。仅用户新增表情，取消表情走 raw |
| `doc_comment_added` | `file_token`、`file_type`、`comment_id`、`commenter_open_id`、`is_mentioned`（未 @ 的评论也推，值为 `false`）、`notice_type`；可空：`reply_id`（未 @ 及其他 `notice_type` 在广播后由 hub 过滤） |
| `doc_permission_applied` | `file_token`、`file_type`、`permission`、`applicant_users`、`applicant_chats`、`applicant_departments`（后三者数组非 null；纯部门申请时前两者为 `[]` 非 null） |
| `card_action` | `operator_open_id`、`value`（非 null JSON）；可空：`chat_id`、`message_id`、`token`、`inputs`（回调 `action` 原始 JSON，含表单输入） |
| `bot_added_to_chat` | `chat_id` |

- `raw: true` 额外补未进 6 类的事件（飞书未识别事件、Telegram 非 `Message` update 等），6 类不重复发。raw 帧例 `{"type":"channel_event","channel":"my-feishu","platform":"feishu","event":{"type":"raw","event_type":"im.message.reaction.deleted_v1","payload":{}}}`；飞书 `payload` 已剔除 `header.token` 与顶层 `token`。
- `card_action.token` 为 30 分钟改卡授权，`inputs` 可能含凭证：WS 帧不脱敏，须自行保密；`yomi events --channels` 把 `event.token` 换成 `"<redacted>"`（`inputs` 不脱敏）。
- Telegram reaction 只走 `raw: true` 的 raw 帧（`event_type="message_reaction"`），须 `allowed_updates` 放行（yomi `getUpdates` 不设，默认收不到）；未知 update 可能仅带 `update_id`、`event_type` 为 `"unknown"`。

## resolve_channel_session

通道事件不带 `session_id`，先调它查/建会话再 `send_message`、steer 或 `subscribe`。wire 无独立 `send_steer` 方法：steer 用 `command` 方法传 `cmd`，其值为 JSON `{"type":"steer","content":[{"type":"text","text":"…"}]}`（CLI 用 `yomi session send --steer -s <id>`）。本 RPC 错误 `code` 为 `resolve_channel_session_failed`。

| 参数 | 默认 | 说明 |
|---|---|---|
| `channel` | 必填 | `[[channels]].name` |
| `chat_id` | `null` | `create=true` 必填非空（空串报错），纯查询可省略 |
| `thread_id`/`root_id`/`message_id` | `null` | 推导 key 用；空串按缺失（只去空串、不去空白字符；回复锚点规则见下） |
| `is_group` | `true` | 私聊必传 `false`（飞书私聊群聊同 `oc_`，影响默认开话题） |
| `mapping_key` | `null` | 非空白（trim 后非空）则跳过推导直接用原字符串 |
| `create` | `false` | `false` 只读不改映射（未命中 `session_id=null`）；`true` 未命中创建绑定 |

返回 `{"session_id":"sess_…","mapping_key":"…","created":false}`（`session_id` 为字符串或 `null`；`create=false` 恒 `created=false`，`create=true` 复用已有会话也 `created=false`）。

`reply_in_thread`（开话题）：群聊默认随通道配置、私聊默认关，`/threads on|off` 按 `chat_id` 覆盖优先。`mapping_key` 非空白时直接用表中给的原字符串，否则按下面规则推导：

- 开话题且 `thread_id` 非空：基础键取 `root_id`（无则 `thread_id`）。
- 开话题但 `thread_id` 缺失或为空（顶层或普通引用回复，引用回复带 `root_id` 也不并入被引用会话）：基础键取 `message_id`（无则 `chat_id`），不做下一步归一。
- 不开话题：基础键取 `thread_id`（无则 `chat_id`）。
- 已有映射归一（只要 `thread_id` 非空就执行，不论开不开话题）：按 `[基础键, root_id, thread_id]`（去空去重）顺序查首个已有映射并采用该映射的键；未命中且 `root_id` 非空用基础键；`root_id` 为空则查平台根消息（根有映射用根键，查询失败或无映射用基础键）。
- `create=true` 新建会话的 `auto_approve_level` 为 `Dangerous`；映射指向已删除会话时自动重建。

回复锚点与云文档评论：

- 回复锚点（映射 `reply_msg_id` 列，仅 `create=true` 写入）：`thread_id` 非 `null`（含 `""`）或 `reply_in_thread` 生效时原样取 `message_id`（含 `""`），否则为 `null`（不引用原消息）。复用已有会话也会用本次值覆盖旧锚点；只查不改用 `create=false`。
- 云文档评论：key 为 `doc:{file_type}:{file_token}`（一文档一会话），本 RPC 推导不出。查已有显式传 `mapping_key="doc:…"` 且 `create=false`（纯只读安全），新建走入站评论流程。
- **勿用 `create=true` 传 `doc:…` 键**：不报错但会建错或改坏绑定——评论会话的 `reply_msg_id` 存的是当前投递目标 `comment_id`（或整文档 `whole` 哨兵），本 RPC 会把它覆成 `message_id` 或 `null`；未命中还会建出无评论投递标记、绑定在聊天 `chat_id` 上的普通会话。
