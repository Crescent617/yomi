# 飞书卡片触发器契约

渠道侧注册表，按名路由：一个按钮一个处理器。执行位开关、符号链接
跟随与 hook 同约定。

## 目录布局

```
$YOMI_DATA_DIR/channels/feishu_card_triggers/
├── mark_done                        # 带执行位即生效
└── publish -> /opt/triggers/publish # 跟随符号链接（stow/nix 部署）
```

## 触发与路由

卡片按钮的 value 写 `{"action":"ext_<名>", ...}`，用户点击即执行对应
条目。`ext_` 是预留命名空间（内建：`ask_ mb_ act_ bg_ pg_ cfg_
cron_`；无前缀归审批）。名字约束：字母开头、仅 `[a-zA-Z0-9_-]`、
≤128（长度是自选值非 provider 约束——名字只进按钮 value 与文件
路径）——名字拼进文件路径，此校验挡路径穿越。点击未注册/非法名字回
一条 "Unknown card trigger"（非法名不 echo 原文）。无 reload：每次
点击实时解析，`chmod ±x` 即时生效。点击不过 channel 用户闸
（`blocked_users`/`allowed_users`/`chat_users` 不拦 `ext_`）：权限策略归脚本，
拿 `operator_open_id` 自行判断。

发卡不用 yomi 参与：同一 bot 任意方式发卡（lark-cli、OpenAPI），
回调按应用投递回 daemon。value 其余字段由发卡方自定义，kernel 不
解读、全文透传。

**回调写在组件的 `behaviors` 里**：路由键是 `behaviors[].value.action =
"ext_<名>"`，回调里 `value` 为空的内核不转发（只留一条 warn）。表单
提交是提交按钮的 `behaviors` 加 `form_action_type: "submit"`；下拉、
勾选框用组件自己的 `behaviors`。组件顶层的 `value` 只是随回调捎带的
数据，卡片 2.0 里它不负责触发——只写顶层 `value` 的卡点下去没有任何
回调（2026-12-02 实测）。

最小可用卡片（表单 + 密码框 + 提交按钮，实测可触发）：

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

发卡：同一 bot 调 `POST /open-apis/im/v1/messages`，`msg_type=interactive`，
`content` 是上面 JSON 的字符串。点完后脚本能从 `inputs.form_value`
拿到各字段值。独立输入框（不在 form 里）按飞书文档会以 `input_value`
回传，但 2026-12-02 的实机上点了没有回调，收集值请用 form。

## stdin schema

单行 compact JSON（`snake_case`，稳定契约只增不改）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `v` | number | spawn 契约版本（当前 1；只增不改承诺的协商通道） |
| `event` | string | 恒 `"card_trigger"` |
| `name` | string | 触发器名（`ext_` 已剥离） |
| `channel` | string | channel 名（多 channel 时分辨来源） |
| `operator_open_id` | string | 点击者 open_id（**不过** channel 用户闸，权限脚本自管） |
| `operator_union_id` | string\|null | 点击者 union_id |
| `chat_id` | string\|null | 回调所在聊天 |
| `message_id` | string\|null | 卡片消息 id（改卡定位） |
| `token` | string\|null | 回调 token（延时更新卡片，30 分钟有效） |
| `value` | object | 按钮 value 全文（含 `action` 键本身） |
| `inputs` | object\|null | 回调 `action` 对象原文（见下节） |

### `inputs`：输入类组件的值

`inputs` 是回调里 `action` 对象的原文，形状归飞书、内核不解读：

| 组件 | 值在 |
|---|---|
| `form` 内的任何组件（提交时） | `form_value`（键是组件 `name`） |
| 独立 `input` | `input_value` |
| `select_*` / `overflow` / 日期时间选择器 | `option`（选择器另带 `timezone`） |
| `multi_select_*` | `options` |
| 独立 `checker` | `checked` |

另带 `tag`（触发的组件类型）、`name`（组件 name）。飞书以后加组件
类型，这里不加字段也能拿到。`value` 里的 `option`/`checked` 折叠是
早期行为，保留兼容，新脚本读 `inputs`。

`inputs.value` 是飞书发来的原始按钮值，顶层 `value` 是内核处理过的
一份（多出 legacy 折叠）；两者平时相同，要原样核对就取 `inputs`。

凭证（Token、密码）可以经 `inputs` 进 stdin——前提是发卡方把密码框
放进卡片。内核保证它不进日志（日志只记顶层键名），触发器脚本自行
保证不打印、不落明文、不拼进命令行：脚本的 stdout/stderr 会被记进
触发器日志（stderr 截 64KB），别 `echo` stdin；按钮的 `value` 也别放
凭证，它同样会出现在日志与卡片明文里。`inputs` 与 `value` 一样是不可信
输入：聊天成员能填任意内容，别直接拼进 shell 命令或 SQL。

## 环境变量

| env | 值 | 用途 |
|---|---|---|
| `YOMI_EVENT` | `card_trigger` | 一脚本多用途时分辨 |
| `YOMI_DATA_DIR` | 数据目录 | 定位 yomi 资产 |
| `YOMI_STATE_DIR` | `<data_dir>/state/channels/feishu_card_triggers/<名>/` | 持久状态目录，daemon 惰性创建 |

无会话语义：`YOMI_SESSION_ID` 显式移除；进程 cwd = 数据目录。要
驱动 agent 走 `yomi session send`（sid 由发卡方自行塞进 value）。

## 改卡

| 路径 | 条件 | 接口 |
|---|---|---|
| 回调 token | 点击后 30 分钟内 | 延时更新消息卡片（token 即本次交互授权） |
| message_id | 任意时刻，卡未撤回 | `PATCH /open-apis/im/v1/messages/<id>` |

message_id 路径的发送者规则：**调用身份必须是消息发送者**——bot
发的卡只能 `--as bot` 改，且 lark-cli profile 必须指向发卡的那个
app（多 profile 环境 `lark-cli --profile <名> api …` 显式选）。
改卡与校验走 lark-cli / OpenAPI，应用身份由脚本自备，内核不注入。

## 退出码

通知型无否决：`0` 成功；非零 / 超时 30s / spawn 失败只记 warn 日志
（stderr 随日志，捕获上限 64KB）。at-least-once：重投或恢复后同一
点击可能再执行，有副作用的脚本自行幂等。
