# 飞书卡片触发器契约

相关：`yomi doc channels`（飞书通道）、`yomi doc extensions`（总览）。

`$YOMI_DATA_DIR/channels/feishu_card_triggers/<名>` 一个带执行位的文件
就是一只触发器，按名路由。执行位开关与符号链接跟随同 hook 约定；名字
字母开头、仅 `[a-zA-Z0-9_-]`、≤128（拼进文件路径，此校验挡穿越）；点击
未注册的名字回一条 "Unknown card trigger"（非法名不 echo 原文）。无
reload，`chmod ±x` 即时生效。`ext_` 是预留命名空间（内建：`ask_ mb_
act_ bg_ pg_ cfg_ cron_`；无前缀归审批），点击不过 channel 用户闸
（`blocked_users`/`allowed_users`/`chat_users`）——权限归脚本，拿
`operator_open_id` 自行判断。

```
$YOMI_DATA_DIR/channels/feishu_card_triggers/
├── mark_done                        # 带执行位即生效
└── publish -> /opt/triggers/publish # 跟随符号链接
```

## 发卡与触发

同一 bot 任意方式发卡（lark-cli，或 `POST /open-apis/im/v1/messages`，
`msg_type=interactive`，`content` 是卡片 JSON 字符串），回调按应用投递回
daemon。回调挂在组件的 `behaviors` 上：

```json
"behaviors": [{"type": "callback", "value": {"action": "ext_<名>"}}]
```

| 组件 | 怎么触发 | 用户的值在 |
|---|---|---|
| 表单 | 组件放进 `form`，提交按钮加 `form_action_type: "submit"` + `behaviors` | `inputs.form_value`（键是组件 `name`） |
| 独立输入框 | `behaviors` + 回车提交 | `inputs.input_value` |
| 下拉 / 勾选框 / 日期时间选择器 | 组件自己的 `behaviors` | `inputs.option`（多选 `options`、勾选框 `checked`，选择器另带 `timezone`） |

组件顶层的 `value` 不触发回调，只随回调原样捎带；独立输入框写它会多渲染
一个点了没反应的提交按钮。回调里 `value` 为空的内核不转发，只留一条
warn。最小可用卡片（form + 密码框 + 提交按钮，实测）：

```json
{
  "schema": "2.0",
  "config": {"update_multi": true},
  "header": {"title": {"tag": "plain_text", "content": "🔑 填个值"}},
  "body": {"elements": [
    {"tag": "markdown", "content": "在密码框里填值后提交。"},
    {"tag": "form", "name": "f", "elements": [
      {"tag": "input", "name": "token", "input_type": "password", "required": true,
       "placeholder": {"tag": "plain_text", "content": "粘贴 token"},
       "label": {"tag": "plain_text", "content": "Token"}},
      {"tag": "button", "name": "submit", "type": "primary",
       "text": {"tag": "plain_text", "content": "提交"},
       "form_action_type": "submit",
       "behaviors": [{"type": "callback", "value": {"action": "ext_collect"}}]}
    ]}
  ]}
}
```

## stdin schema

单行 compact JSON（`snake_case`，稳定契约只增不改）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `v` | number | spawn 契约版本（当前 1；只增不改承诺的协商通道） |
| `event` | string | 恒 `"card_trigger"` |
| `name` | string | 触发器名（`ext_` 已剥离） |
| `channel` | string | channel 名（多 channel 时分辨来源） |
| `operator_open_id` | string | 操作者 open_id（**不过** channel 用户闸，权限脚本自管） |
| `operator_union_id` | string\|null | 操作者 union_id |
| `chat_id` | string\|null | 回调所在聊天 |
| `message_id` | string\|null | 卡片消息 id（改卡定位） |
| `token` | string\|null | 回调 token（延时更新卡片，30 分钟有效） |
| `value` | object | 组件 value 全文（发卡方自定义，含 `action` 键本身） |
| `inputs` | object\|null | 回调 `action` 对象原文（畸形回调时为 `null`） |

`inputs` 的形状归飞书、内核不解读，飞书新增组件类型不用改内核；`tag` 与
`name` 标明触发它的组件。里面含一份原始 `value`，顶层 `value` 是内核
处理过的一份（多出早期折叠的 `option`/`checked`，内建卡片在读），要原样
核对取 `inputs`。

**凭证**：Token 之类可以经 `inputs` 进 stdin（发卡方把密码框放进卡片
即可）。内核不把它写进日志（只记键名），脚本自己保证不打印、不落明文：
脚本 stdout/stderr 会进触发器日志（stderr 截 64KB），别 `echo` stdin；
组件的 `value` 也别放凭证。`inputs` 与 `value` 都是聊天成员可填的内容，
非可信输入，别直接拼进 shell 命令或 SQL。

## 环境变量

| env | 值 | 用途 |
|---|---|---|
| `YOMI_EVENT` | `card_trigger` | 一脚本多用途时分辨 |
| `YOMI_DATA_DIR` | 数据目录 | 定位 yomi 资产 |
| `YOMI_STATE_DIR` | `<data_dir>/state/channels/feishu_card_triggers/<名>/` | 持久状态目录，daemon 惰性创建 |

无会话语义：`YOMI_SESSION_ID` 显式移除；进程 cwd = 数据目录。要驱动
agent 走 `yomi session send`（sid 由发卡方自行塞进 value）。

## 改卡

| 路径 | 条件 | 接口 |
|---|---|---|
| 回调 token | 点击后 30 分钟内 | 延时更新消息卡片（token 即本次交互授权） |
| message_id | 任意时刻，卡未撤回 | `PATCH /open-apis/im/v1/messages/<id>` |

message_id 路径要求调用身份是消息发送者：bot 发的卡只能 `--as bot` 改，
且 lark-cli profile 必须指向发卡那个 app（多 profile 环境
`lark-cli --profile <名> api …` 显式选）。应用身份由脚本自备，内核不注入。

## 退出码

通知型无否决：`0` 成功；非零 / 超时 30s / spawn 失败只记 warn 日志
（stderr 随日志，捕获上限 64KB）。at-least-once：重投或恢复后同一点击
可能再执行，有副作用的脚本自行幂等。
