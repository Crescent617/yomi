# 飞书卡片触发器契约

相关：`yomi doc channels`、`yomi doc extensions`。

## 注册与路由

`$YOMI_DATA_DIR/channels/feishu_card_triggers/<名>` 的**带执行位裸文件**（无 `<名>/run` 目录形态）即触发器：跟随符号链接（破损视为未注册），执行位即开关，`chmod ±x` 即时生效（每次点击实时解析，无 reload）。

- 命名：字母开头、`[a-zA-Z0-9_-]`、≤128 字符。非法名回 `Unknown card trigger.`（不回显原名），未注册回 ``Unknown card trigger: `<名>`.``（向 `chat_id` 发聊天消息，发送失败或无 `chat_id` 仅 warn）。
- `value.action` 前缀路由：`ext_` 进触发器（剥离 `ext_` 作名）；`ask_`/`mb_`/`act_`/`bg_`/`pg_`/`cfg_`/`cron_` 归内建卡片；其余动作（不限无前缀，`else` 兜底）归审批路由。
- **`ext_` 点击不过 channel 用户闸**（`blocked_users`/`allowed_users`/`chat_users` 不拦）：脚本须拿 `operator_open_id` 自行鉴权。

## 发卡与回调

用 daemon 接入的同一 bot 发卡（lark-cli 或 `POST /open-apis/im/v1/messages`，`msg_type=interactive`，`content` 为卡片 JSON 字符串），回调按该应用回 daemon。组件用 `behaviors` 挂回调：

```json
{"behaviors": [{"type": "callback", "value": {"action": "ext_<名>"}}]}
```

| 组件 | 触发方式 | 用户输入位置 |
|---|---|---|
| 表单 | 放进 `form`，按钮加 `form_action_type: "submit"` + `behaviors` | `inputs.form_value`（键为组件 `name`） |
| 独立输入框 | `behaviors` 后回车 | `inputs.input_value` |
| 下拉 / 勾选框 / 日期时间选择器 | 组件自身 `behaviors` | `inputs.option`（多选 `options`、勾选 `checked`，选择器另带 `timezone`） |

静态 `value` 不触发回调只捎带：为对象时内核把 `inputs`（回调 `action`）顶层的 `option`（字符串）/`checked`（布尔）覆盖写入 `value` 同名字段供旧内建卡片读（多选 `options` 不折叠）。独立输入框写 `value` 多渲染一个无效提交按钮。`value` 为 `null` 或 `operator_open_id` 为空时不转发只记 warn（只记 `chat_id`/`message_id`/`inputs` 键名）。

最小可用卡片（form + 密码框 + 提交按钮）：

```json
{"schema":"2.0","config":{"update_multi":true},"header":{"title":{"tag":"plain_text","content":"填值"}},
 "body":{"elements":[{"tag":"form","name":"f","elements":[
   {"tag":"input","name":"token","input_type":"password","required":true,
    "placeholder":{"tag":"plain_text","content":"粘贴 token"},"label":{"tag":"plain_text","content":"Token"}},
   {"tag":"button","name":"submit","type":"primary","text":{"tag":"plain_text","content":"提交"},
    "form_action_type":"submit","behaviors":[{"type":"callback","value":{"action":"ext_collect"}}]}]}]}}
```

## stdin schema

单行 compact JSON（`snake_case`，契约只增不改）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `v` | number | spawn 契约版本（当前 1） |
| `event` | string | 恒 `"card_trigger"` |
| `name` | string | 触发器名（已去 `ext_`） |
| `channel` | string | channel 实例名 |
| `operator_open_id` | string | 操作者 open_id（非空，未过用户闸） |
| `operator_union_id` | string\|null | 操作者 union_id |
| `chat_id` | string\|null | 回调聊天 id |
| `message_id` | string\|null | 卡片消息 id |
| `token` | string\|null | 回调 token（30 分钟内可延时改卡） |
| `value` | object | 静态 `value`（含 `action`，`option`/`checked` 已覆盖折叠） |
| `inputs` | object\|null | 回调 `action` 原文（含未折叠 `value` 与输入；类型可空，实际到触发器必为对象） |

`inputs` 形状归飞书、内核不解读（新组件类型不改内核），核对原始回调取 `inputs`。

**安全**：`inputs` 可含凭证，内核只记键名，但非零退出会把 stderr 写进 warn——脚本勿打印/落明文，`value` 也别放（非法名会把 `value` 记进 warn）。`inputs`/`value` 皆不可信，勿直接拼 shell 或 SQL。

## 环境变量与改卡

| env | 值 / 路径 | 说明 |
|---|---|---|
| `YOMI_EVENT` | `card_trigger` | `YOMI_HOOK_EVENT` 同时显式移除 |
| `YOMI_DATA_DIR` | 数据目录 | 进程 cwd 同此（`<data_dir>/bin` 进 PATH） |
| `YOMI_STATE_DIR` | `<data_dir>/state/channels/feishu_card_triggers/<名>/` | 持久状态目录（运行前创建，跨点击共享） |

`YOMI_SESSION_ID` 显式移除（防残留）；驱动 agent 用 `yomi session send -s <sid> <文本>`（sid 由发卡方放进 `value`）。各次点击并发执行、无锁，共享 `YOMI_STATE_DIR` 须防并发写冲突。

改卡两条路（`token`/`message_id` 可空，先判非空；调用身份脚本自备，内核不注入）：

- `token`：点击后 30 分钟内调飞书延时更新卡片接口（`token` 即本次授权）。
- `message_id`：卡未撤回时 ``lark-cli [--profile <名>] api PATCH /open-apis/im/v1/messages/<message_id> --as bot --data '<body>'``（`[...]` 可选；profile 指向发卡 app 且放 `api` 前；`<body>` 为 `{"content":"<卡片 JSON 字符串>"}`）。调用身份须为消息发送者（bot 卡 `--as bot`，否则用发卡用户身份）；接口失败只进 warn 不通知点击者。

## 退出码

无否决，结果不回流点击者：`0` 成功（stdout/stderr 丢弃）；非零或信号终止记 warn（含 stderr，捕获 ≤64KB，头尾各 32KB，超出丢中间）；超时（30s，进程组 SIGTERM 3s 后 SIGKILL）与 spawn 失败记 warn（不含 stderr），均不影响 daemon。

不保证必达，也不保证只执行一次：回调先 ACK 再入内存队列、不持久化，ACK 后崩溃可丢（一次不跑），ACK 前平台重投/重试可重复——副作用须幂等。
