# Config

支持 TOML 配置文件和环境变量两种方式。默认读取 `~/.yomi/config.toml`，可用 `--config` 或 `YOMI_CONFIG` 指定路径。

文件顶部可加 schema 指令以获得编辑器校验与补全：

```toml
#:schema https://raw.githubusercontent.com/Crescent617/yomi/main/docs/config-schema.json
```

> `docs/config-schema.json` 由代码生成，勿手改。查看：`yomi config schema`；
> 改动配置结构后重新生成：`cargo run -p cli -- config schema > docs/config-schema.json`（有测试防漂移）。

## 配置示例

```toml
auto_approve = "safe"
data_dir = "~/.yomi"

[[models]]
name = "default"
provider = "anthropic"
model_id = "claude-sonnet-4-5"
endpoint = "https://api.anthropic.com"
api_key = "sk-..."

[agent]
default_model = "default"
max_iterations = 100

[env]
KIMI_AGENT_API_KEY = "sk-..."
```

---

## 修改后如何生效

改完配置文件，`yomi daemon reload` 让运行中的 daemon 重读并应用，不必重启。
字段只有两类：

| 分类 | 字段 | reload 行为 |
| --- | --- | --- |
| 值类 | 其余全部：`[agent]`（含 `[agent.compactor]`，新 run 用新值）、`[[models]]`、`[tasks]`、`[gc]`、`[features]`、`[[channels]]`、`auto_approve` | 立即生效。`[[channels]]` 走实例级收敛：gate 参数就地换、增删启停与凭据轮换走蓝绿重建（先探活再切换，凭据改错保留旧连接；启动时无通道的 daemon 新增通道须 `daemon restart`） |
| 资源类 | `data_dir`、`log_dir`、`socket_auth_hash`、`[env]`、`skill_folders`、`skill_scan_depth`、`max_checkpoints` | 拒绝并点名，改完 `yomi daemon restart`。这些在进程启动时已构建（数据库句柄、日志订阅、监听器、进程环境、技能扫描器、检查点存储），换不掉 |

命中资源类字段时整份都不落——要么全部生效，要么全部不动。daemon 不改写你的文件：
reload 失败时盘上内容原样保留，原因见 `yomi daemon config`。

---

## `[[models]]` — 模型

至少一个模型，运行时经 `agent.default_model` 选择。

| 字段 | 类型 | 说明 | 默认值 |
|---|---|---|---|
| `name` | string | 模型标识名 | `"default"` |
| `provider` | string | `openai` / `anthropic` / `openai_response` | `"openai"` |
| `model_id` | string | 实际 API 模型 ID | 空（需配置） |
| `endpoint` | string | API 基础地址 | 空（需配置） |
| `api_key` | string | API 密钥 | 空（需配置） |
| `max_tokens` | integer | 单次最大输出 token（含思考 token；剩余上下文不足时自动按窗口压缩） | `32768` |
| `temperature` | float | 温度 | — |
| `sse_timeout_secs` | integer | SSE 流超时（秒） | `30` |
| `context_window` | integer | 上下文窗口大小；会话级覆盖用 `yomi session ctx` / TUI `/ctx` / GUI ctx 仪表 / 通道 `/settings` 卡 | `131072` |
| `headers` | object | 额外 HTTP 请求头 | `{}` |

| provider | 说明 |
|---|---|
| `openai` | Chat Completions API，兼容 Kimi 等 OpenAI 协议服务 |
| `openai_response` | Responses API，适用 GPT-5 / o 系列推理模型 |
| `anthropic` | Messages API |

**Thinking（按模型配置，块为 `[models.thinking]`）：**

| 字段 | 说明 | 适用 |
|---|---|---|
| `enabled` | 启用 thinking | Claude / o 系列 |
| `budget_tokens` | thinking token 预算 | Claude |
| `effort` | `low` / `medium` / `high`（OpenAI 另支持 `none` / `minimal`）；`enabled = false` 时显式设 `none` 可关闭 OpenAI 服务端默认推理（旧模型 400 报参数不支持时自动去掉重发） | o 系列 / Claude |

> `openai_response` 在发送推理参数（`thinking.enabled = true` 或显式设了非 `none` 的 `effort`）时不发送 `temperature`，也不请求推理摘要（`effort = "none"` 时保留 `temperature`）；其余 provider 原样发送。

---

## `[agent]` — Agent 行为

| 字段 | 类型 | 说明 | 默认值 |
|---|---|---|---|
| `name` | string | Agent 身份名，作为 SP 模板的 `{{name}}` 变量 | `"Yomi"` |
| `default_model` | string | 默认模型标识名 | `"default"` |
| `max_iterations` | integer | 单轮最大迭代次数 | `100` |
| `tool_loop_warn_threshold` | integer | 同一调用（参数与结果均相同）连续重复该次数后注入警告（`0` 关闭，`1` 按 `2` 处理） | `2` |
| `tool_loop_break_threshold` | integer | 同一调用连续重复达到该次数即熔断结束本轮（`0` 关闭，`1` 按 `2` 处理） | `3` |
| `enable_subagent` | boolean | 允许 spawn 子 agent | `true` |
| `system_prompt` | string | 自定义系统提示模板（Jinja2：`{{name}}`、`{{builtin_sp}}`、`{% if is_watch_mode %}` 等，见 `yomi doc config`） | 内置 |
| `tool_blocklist` | string[] | 工具禁用列表（正则） | `[]` |
| `max_tool_output_length` | integer | 最大工具输出（字节），超限先落盘再保留头尾（`read`/`shell` 自管分页与日志） | `16000` |
| `grep_max_files` | integer | `grep` 目录搜索最多读取的候选文件数（`0` 不限）；超限后停止读取后续文件、返回已搜部分结果并在末尾提示未搜完（显式指定单个文件不受限） | `50000` |
| `grep_max_bytes` | integer | `grep` 目录搜索最多读取的候选文件累计字节数，规则同 `grep_max_files`（`0` 不限） | `536870912` |

**`[agent.compactor]` — 上下文压缩（新起的 run 用新值，进行中的 run 不变）：**

| 字段 | 类型 | 说明 | 默认值 |
|---|---|---|---|
| `micro_compact_enabled` | boolean | 全量压缩前先微压缩（改写旧工具结果，影响 prompt cache） | `false` |
| `threshold_ratio` | float | 触发压缩的上下文比例 | `0.9` |
| `keep_recent_messages` | integer | 全量压缩保留的最近消息数 | `0` |
| `keep_recent_tool_results` | integer | 微压缩保留的最近工具结果数 | `5` |

---

## 顶层字段

| 字段 | 类型 | 说明 | 默认值 |
|---|---|---|---|
| `auto_approve` | string | `safe` / `caution` / `dangerous` | `"safe"` |
| `data_dir` | string | 数据目录（支持 `~`） | `"~/.yomi"` |
| `log_dir` | string | 日志目录 | `<data_dir>/logs` |
| `skill_folders` | string[] | 技能目录，按优先级从低到高排列：同名 skill 由靠后的目录胜出 | `~/.agents/skills`、`<data_dir>/skills` |
| `skill_scan_depth` | integer | 技能目录扫描深度（相对各 skill 根目录向下的目录层数）：`1` 只索引 `<根>/<技能>/SKILL.md`，`2` 同时索引 `<根>/<分组>/<技能>/SKILL.md`（名为 `分组:技能`），以此类推；`0` 会被钳制为 `1` 并告警；改后需重启 daemon | `1` |
| `max_checkpoints` | integer | 每会话检查点上限；改后需重启 daemon（检查点存储按它构造） | `5` |
| `socket_auth_hash` | string | daemon socket 鉴权哈希（`blake3:<hex>`，`yomi daemon auth-hash --generate` 生成）；仅 ws/wss 监听校验，unix socket 靠文件权限；未配置 = 无鉴权。浏览器连不上自定义头，token 走子协议 `yomi.auth.<token>`（服务端回显 `yomi.v1`） | — |

---

## `[gc]` — 会话回收

| 字段 | 类型 | 说明 | 默认值 |
|---|---|---|---|
| `retention_days` | integer | 会话保留天数（按 `updated_at`） | `90` |
| `keep_pinned` | boolean | 跳过置顶会话 | `true` |
| `sweep_orphans` | boolean | 清扫孤儿文件 | `true` |
| `vacuum` | boolean | 删除后执行 VACUUM | `false` |
| `auto` | boolean | daemon 启动时 + 每日 0 点自动执行（真实删除）；每轮现读，改后下一轮生效（关掉立即停，打开要等到下一个 0 点） | `false` |

`yomi gc` 命令行参数未指定时回落到此配置。

---

## `[env]` — 环境变量注入

启动时注入进程环境（键名按原样写入，**覆盖**主机同名变量）：

```toml
[env]
KIMI_AGENT_API_KEY = "sk-..."
```

---

## `[tasks]` — 轻量任务

| 字段 | 说明 |
|---|---|
| `fast_model` | 后台轻量任务（如标题生成）用的模型标识名，省略则用会话当前模型 |

---

## `[features]` — 实验特性

| 字段 | 说明 | 默认值 |
|---|---|---|
| `all` | 开启所有未被单项覆盖的 feature | `false` |
| `update_session_title` | 模型自动生成会话标题 | 继承 `all` |
| `cron_tool` | 暴露 cron 工具（定时任务） | 继承 `all` |
| `todo_tool` | 暴露 todo 工具 + 提醒拦截器 | 继承 `all` |
| `attachments` | 教 agent `<yomi_attachments>` 附件语法 | `true`（不受 `all` 影响） |

---

## `[[channels]]` — IM 通道

```toml
[[channels]]
name = "feishu-bot"
enabled = true

[channels.platform]
type = "feishu"
app_id = "..."
app_secret = "..."
```

微信通道（个人号，走腾讯官方 iLink / ClawBot）没有后台可申请凭据，**凭据
就是扫码那一刻下发的 bot token**，用 `yomi channel connect weixin` 扫码写入：

```toml
[[channels]]
name = "weixin"
enabled = true

[channels.platform]
type = "weixin"
bot_token = "..."        # 扫码得到
base_url = "..."         # 扫码时服务端下发，可省（默认官方地址）
account_id = "..."       # bot 自身身份 `…@im.bot`，仅日志用
```

这条通道自带三条限制，不是配置项：只能单聊（bot API 没有群聊）；只能在用户
最后一条消息后 **24 小时内**回复（超时服务端拒绝，客户端无解，所以别拿它做
cron 主动投递）；没有卡片与表情回应，运行进度只用「正在输入」提示。
媒体可以收发：入站图片会下载并交进上下文，文件与视频下载到本地后按文件占位
处理；出站可发图片、视频与文件（按扩展名决定气泡），单条上限 25 MiB，说明
文字会先单独发一条。语音只取微信自带的转写文字，没有转写就留一行说明——
语音本体不下载，也不出站语音。

`yomi channel connect` 写配置是**整块替换**：同名通道块里手写的字段
（`allowed_users`、`observability`、`enabled = false` 等）会被覆盖掉，写前的
原文件留在 `config.toml.bak`（含凭据明文，权限 0600；只有一份，再连一次会覆盖），需要的话从那里找回。

| 字段 | 说明 | 默认值 |
|---|---|---|
| `name` | 通道名称 | 必填 |
| `enabled` | 是否启用 | 必填 |
| `platform` | 平台配置：`telegram` 需 `token`；`feishu` 需 `app_id` + `app_secret`；`weixin` 需 `bot_token`（可选 `base_url` / `account_id`） | 必填 |
| `allowed_chats` / `allowed_users` | 允许名单；名单外 @ 机器人收到 🙏 婉拒，无回复 | `[]` |
| `blocked_chats` / `blocked_users` | 屏蔽名单；完全静默 | `[]` |
| `chat_users` | 按群追加允许名单（`chat_id → 用户列表`，`"*"` = 该群对所有人开放）：名单内用户仅在这些群（含群内 thread）可用，其余群与私聊仍按全局名单判定；屏蔽名单优先 | `{}` |
| `require_mention` | 群聊需 @ 触发（斜杠命令任何模式下都要 @，不受此开关影响） | `true` |
| `reply_in_thread` | 群聊回复锚定触发消息的 thread（飞书话题 / Telegram 引用） | `false` |
| `auto_approve_level` | 通道级自动批准：`safe`/`caution`/`dangerous` | `safe` |
| `observability` | 状态卡片 + 运行回执 | `true` |
| `tool_trace` | 最终回复附运行轨迹：飞书是折叠面板，纯文本平台（telegram / weixin）默认不附（一整段工具行贴进聊天没法看），可显式设 `true` 打开 | 飞书 `true`，其余 `false` |
| `history_context` | 触发时注入的最近聊天记录条数（0 关闭） | `20` |
| `admin_users` | 管理员 `open_id` 列表（`/restart`、`/permits` 等命令与审批按钮鉴权） | `[]` |
| `approval_chat_id` | 飞书云文档权限申请的通知群；未配置则私聊 `admin_users` | — |
| `disabled_events` | 运行时停用的平台事件（飞书支持 `reaction` / `doc_comment` / `welcome`） | `[]` |
| `wake_on_reaction` | 普通会话空闲时收到表情是否 steer 起新轮并公开回复（运行中始终 steer；watch 会话始终攒批镜像，不受此项影响） | `false` |

运行期命令：`/thread <文本>` 一次性开话题回复；`/threads on|off|reset` 按群覆盖 `reply_in_thread`（admin）。

飞书云文档评论触发（评论 @ 机器人即起会话、回复投递为评论回复）等进阶玩法见 `docs/archive/feishu-doc-comment.md`。

---

## 环境变量

`YOMI_` 前缀变量启动时覆盖配置文件对应值。

### 模型

下列变量（含应用节的 `YOMI_CONTEXT_WINDOW`）组装为 `from_env` 模型追加到 `[[models]]`，不改已有模型；须设 `YOMI_DEFAULT_MODEL=from_env` 才会启用。

| 变量 | 说明 |
|---|---|
| `YOMI_PROVIDER` | 模型提供商 |
| `YOMI_API_KEY` | 通用 API 密钥 |
| `YOMI_MODEL` | 模型 ID |
| `YOMI_API_BASE` | 自定义 API 地址 |
| `YOMI_MAX_TOKENS` | 最大输出 token |
| `YOMI_TEMPERATURE` | 温度 |
| `YOMI_THINKING` / `YOMI_THINKING_BUDGET` / `YOMI_THINKING_EFFORT` | thinking 开关 / 预算 / effort |

### 应用

| 变量 | 说明 | 默认值 |
|---|---|---|
| `YOMI_CONFIG` | 配置文件路径 | — |
| `YOMI_DATA_DIR` | 数据目录 | `~/.yomi` |
| `YOMI_AUTO_APPROVE` | 自动批准级别 | `safe` |
| `YOMI_MAX_ITERATIONS` | 最大迭代次数 | `100` |
| `YOMI_TOOL_LOOP_WARN` | 工具循环警告阈值（覆盖 `agent.tool_loop_warn_threshold`） | `2` |
| `YOMI_TOOL_LOOP_BREAK` | 工具循环熔断阈值（覆盖 `agent.tool_loop_break_threshold`） | `3` |
| `YOMI_ENABLE_SUB_AGENTS` | 启用子 agent | `true` |
| `YOMI_CONTEXT_WINDOW` | 上下文窗口（写入 `from_env` 模型） | `131072` |
| `YOMI_COMPACTOR_RATIO` | 压缩阈值比例 | `0.9` |
| `YOMI_MAX_TOOL_OUTPUT_LENGTH` | 最大工具输出（字节） | `16000` |
| `YOMI_MAX_CHECKPOINTS` | 最大检查点数 | `5` |
| `YOMI_TOOL_BLOCKLIST` | 工具禁用列表（逗号分隔正则） | — |
| `YOMI_DEFAULT_MODEL` | 默认模型标识名（用模型环境变量时设为 `from_env`） | — |
| `YOMI_SKILL_FOLDERS` | 技能目录（逗号分隔） | — |
| `YOMI_SKILL_SCAN_DEPTH` | 技能目录扫描深度（覆盖 `skill_scan_depth`） | `1` |
| `YOMI_STREAM_MAX_RETRIES` | 单轮 streaming 重试上限 | `20` |
| `YOMI_STREAM_RETRY_BUDGET_SECS` | 单轮 streaming 重试的墙钟总预算（秒），超过即判本轮失败 | `1800` |
| `YOMI_SOCKET` | daemon socket 地址 | — |
| `YOMI_EXTRA_SOCKET` | daemon 额外监听地址（单值，如 `ws://0.0.0.0:57231` 供反代/远端访问，与主 ws 一样按 `socket_auth_hash` 校验） | — |
| `YOMI_SOCKET_AUTH_HASH` | socket 鉴权哈希（覆盖 `socket_auth_hash`） | — |
| `YOMI_SOCKET_AUTH` | 客户端连 ws/wss daemon 的明文 token（浏览器改用子协议 `yomi.auth.<token>`） | — |
| `YOMI_GC_RETENTION_DAYS` / `YOMI_GC_AUTO` | 同 `[gc]` 配置 | — |
| `RUST_LOG` | 日志级别 | — |

### 搜索（无前缀）

| 变量 | 说明 |
|---|---|
| `SEARXNG_URL` | SearXNG 实例地址 |
| `KIMI_AGENT_API_KEY` / `KIMI_SEARCH_ENDPOINT` | Kimi Search 密钥 / 端点覆盖 |
| `SERPER_API_KEY` | Serper.dev 密钥 |
| `BRAVE_API_KEY` | Brave Search 密钥 |

---

## 优先级

`YOMI_XXX` 环境变量 > 配置文件 > 默认值

## `.env` 文件

GUI 启动时自动加载 `~/.env`（Windows 为 `%USERPROFILE%\.env`），修改后重启 GUI 生效。
