# 微信通道（iLink / ClawBot）

> 微信个人号通道的实现边界与协议前提。改这条通道、排查「微信里没反应 /
> 发不出去」、或评估要不要加附件时读。别名：weixin、微信、iLink、ClawBot。

## 为什么是这条

个人微信没有官方开放接口。腾讯另开了一条「ClawBot」机器人通道，后端是
`ilinkai.weixin.qq.com`（iLink）：扫码换 bot token，然后长轮询收、HTTP POST
发。它不挂微信客户端、不需要公网回调地址，是 macOS 本机上唯一能做到这两点
的路线；企业微信「微信客服」与公众号都要公网 HTTPS 回调 + 企业主体认证，
挂客户端那类（iPad 协议）有封号风险。

代价是这条 API **没有公开文档**，客户端必须自称 openclaw-weixin 的版本号（见
下面「冒充版本号」）。腾讯改契约不会有公告。

## 三条硬限制（不是实现选择）

| 限制 | 后果 |
|---|---|
| 只单聊，bot API 没有群聊 | `is_group` 恒 false，`require_mention` 无意义 |
| 只能在用户最后一条消息后 24 小时内回，且条数有限 | 超了 `sendmessage` 回 `ret -2`，客户端无解。**不要用这条通道做 cron 主动投递** |
| 没有卡片、没有表情回应 | `supports_status_card` false；进度只用 `正在输入` |

另外：一条消息只能放一个 item（文本与图片必须分条，混了回 `-2`）；出站不发
语音条；单媒体上限 25 MiB；文本按 Markdown 渲染（代码外的 `_` 会变斜体）。

## 协议要点

- 头：`iLink-App-Id: bot`、`iLink-App-ClientVersion: 196608`（0x00MMNNPP 的
  十进制）、`AuthorizationType: ilink_bot_token`、`X-WECHAT-UIN`（随机
  uint32 的 base64）、鉴权调用再加 `Authorization: Bearer <bot_token>`。
- 每个 JSON POST 体带 `base_info: { channel_version, bot_agent }`。
- 端点：`get_bot_qrcode`（POST，取码）→ `get_qrcode_status`（GET 长轮询 35s）
  → `getupdates`（长轮询）收、`sendmessage` 发、`notifystart`/`notifystop`
  报存活、`getconfig`/`sendtyping` 出「正在输入」。
- 返回码：`0` 成功、`-14` token 失效（只能重扫）、`-2` 越权发送。
- 入站 `message_type`：`1` 用户、`2` bot 自己（必须跳过，否则自激）。
- `message_id` 是 uint64，必须原样保留（JS 侧会丢精度，Rust 不会）。

## 冒充版本号（这条通道的前提）

服务端把 `base_info.channel_version` 的**前三段数字**读成 openclaw-weixin 的
版本号，低于门槛就判「客户端不支持」；`iLink-App-ClientVersion` 是同一个数。
所以 yomi 必须填 `3.0.0/yomi-x.y.z`（自己的版本只作为后缀）。

这是有意为之，不是笔误：改小会被拒。腾讯改判据的那天，这条通道整条失效，
把配置里的通道 `enabled = false` 即可关掉，kernel 侧没有别的耦合。

## 状态放哪

| 状态 | 位置 | 重启后 |
|---|---|---|
| bot token / base_url / account_id | 配置 `[channels.platform]` | 保留 |
| `get_updates_buf`（轮询游标） | 适配器内存 | 丢失，从头拉（可能重放少量历史） |
| `context_token`（回复必须带） | 适配器内存，按用户 | 丢失，等下一条入站刷新 |
| `typing_ticket` | 适配器内存，按用户 | 丢失，下次取「正在输入」时重取 |

游标只放内存是有意的：这条通道是 1:1、量小，为了它引入一份磁盘状态不划算；
代价是重启后可能重放少量旧消息。

## 探活用 `notifystart`

蓝绿重建靠 `await_ready` 判断「新连接就绪没有」。iLink 没有握手，能选的只有：
拿 `getupdates` 探——那会推进游标、把消息吃掉；用 `notifystart`——只带
`base_info`，`ret -14` 就是坏 token。所以探活固定用 `notifystart`。

## 登录

`yomi channel connect weixin`：取码 → 终端出二维码（`--qr-png` 另存 PNG，方便
在聊天窗口里贴图扫）→ 长轮询 → `confirmed` 后把凭据写进配置（走 `channel
connect` 的文本级 upsert，同名块原位替换，写前留 `config.toml.bak`）。

风控相关状态也有处理：状态字符串包含 `need_verifycode` 时要输手机上的四位
数字（`--verify-code`，终端里会提示输入）；`verify_code_blocked` 与 `expired`
换码，连续三次就停手（`MAX_QR_REFRESH`）；`binded_redirect` 说明这台机器已经
绑过，直接沿用配置里的 token；`scaned_but_redirect` 说明换了数据中心，登录流
自己跟过去。

## 媒体（图片 / 文件 / 视频）

一条消息只能放一个 item，所以出站的说明文字先单独发一条，再发媒体。

**加密方式**（服务端约定，照 `openclaw-weixin`）：AES-128-ECB + PKCS#7。
`getuploadurl` 里 `rawsize` 报明文长度、`filesize` 报**密文**长度（补齐到
16 字节的整数倍，整块也补一整块）；上传成功的标志是 200 且响应头带
`x-encrypted-param`——那个值就是之后的下载参数。下载先看 `media.full_url`，
没有就拼 `<cdn>/download?encrypted_query_param=…`。CDN 基址
`https://novac2c.cdn.weixin.qq.com/c2c`。

`aes_key` 见过两种编码：base64(16 字节原始密钥) 与 base64(32 位十六进制
字符串)，解析两种都收；出站自己发的是后者。

| 方向 | 形状 |
|---|---|
| 入站图片 | 编成不透明 key 放进 `image_keys`（base64 的 `{q,k,u}`），hub 过门禁后下载解密成 image 块 |
| 入站文件 | 文本占位 `[file: 名 (key: …)]`，hub 按既有占位机制下载落盘 |
| 入站视频 | 文本占位 `[media: video.mp4 (key: …)]`，同上 |
| 出站 | 按扩展名分流：图片 `type 2` / 视频 `type 5` / 其余 `type 4`，都带 `media{encrypt_query_param, aes_key, encrypt_type: 1}` |
| 语音 | 入站有微信自带转写就用转写，没有留一行说明；出站不发语音（上游也没做） |

单媒体上限 25 MiB（服务端限制），超了在本地就拒，不浪费一次上传。

**解析是宽松的**：`image_item.aeskey` 与 `media.aes_key` 两个位置都认
（前者优先），缺下载参数的媒体退化成一行说明而不是整条消息失败。

**下载地址要当不可信输入**：媒体 key 会以占位符形式回到用户可写的文本里
（`[file: 名 (key: …)]`），hub 会在消息原文上扫占位再调下载——也就是任何人
给 bot 发一句手写的占位符，就能让 daemon 去下载他指定的地址。所以 key 里的
`full_url` 只认 `https` + `weixin.qq.com` 域，其余退回 CDN 拼接；媒体客户端
不跟随重定向（跟 302 走等于绕过白名单）。改这条链路时别把这两道去掉。

真机上核对过的路径：文本、图片、文件收发。字段名若被腾讯改掉，症状是媒体
退化成一行说明（不会整条失败），此时抓一帧原始 JSON 对一下。

## 没做的（降级点）

- **语音本体**：微信有自带转写，取那句文字就够了；下载语音要另一条解码链，
  价值不大。
- **群聊**：服务端没有，做不了。
- **卡片与表情**：服务端没有。
- **Markdown 下划线**：上游有 opt-in 的 `_` → `＿` 替换，这里没做。

## 验证

源码在 `crates/kernel/src/channels/platform/weixin/`，按职责分文件：
`api`（HTTP 层）、`login`（扫码）、`inbound`（载荷解析）、`outbound`（出站）、
`media`（CDN 与加解密）、`adapter`（拼装）。测试与实现同目录同名加 `_test`，
假服务端在 `test_server.rs`（iLink 走 JSON 路由，CDN 单独回原始字节）。

网络往返只覆盖「我们发得对不对、返回认得对不对」，真实收发要人扫码后手测：
扫码 → 微信里发一句 → 看回复 → 发一张图片与一个文件（看是否下载下来）→
隔 24 小时再发一句（超窗口那次会报 `-2`）。
