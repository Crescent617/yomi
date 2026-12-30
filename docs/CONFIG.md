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

改完配置文件，`yomi daemon reload` 让运行中的 daemon 重读并应用 `config.toml`（并同时热重载插件 `mcp.toml`，见 `docs/MCP.md` 或运行 `yomi doc mcp`），不必重启。按 `config.toml` 锁 → MCP 锁（各 ≤30 秒）顺序读取：除 `config.toml` 锁排队超时不记 `last_error` 外，解析/校验失败、命中资源类字段、MCP 等锁超时等失败均整次拒绝并把原因记内存 `last_error`（`yomi daemon config` 可查，不改写文件）；失败时 `config.toml` 内存快照与 MCP 旧连接保持旧值；插件包级与单台 `config_error` 只隔离对应范围，不阻塞 `config.toml` 提交。
`config.toml` 字段只有两类：

| 分类 | 字段 | reload 行为 |
| --- | --- | --- |
| 值类 | 其余全部：`[agent]`（含 `[agent.compactor]`，新 run 用新值）、`[[models]]`、`[tasks]`、`[gc]`、`[cards]`、`[features]`、`[[channels]]`、`auto_approve` | 立即生效。`[[channels]]` 走实例级收敛：gate 参数就地换、增删启停与凭据轮换走蓝绿重建（先探活再切换，凭据改错保留旧连接；启动时无通道的 daemon 新增通道须 `daemon restart`） |
| 资源类 | `data_dir`、`log_dir`、`socket_auth_hash`、`[env]`、`skill_folders`、`skill_scan_depth`、`max_checkpoints` | 拒绝并点名，改完 `yomi daemon restart`。这些在进程启动时已构建（数据库句柄、日志订阅、监听器、进程环境、技能扫描器、检查点存储），换不掉 |

命中资源类字段时整份都不落——要么全部生效，要么全部不动。daemon 不改写你的文件：
reload 失败时盘上内容原样保留，原因见 `yomi daemon config`。只改插件 `mcp.toml` 也可单独用 `yomi mcp reload` 热重载；`yomi extension install`/`remove` 会自动热更插件 MCP。

---

## `[[models]]` — 模型

至少一个模型，运行时经 `agent.default_model` 选择。

| 字段 | 类型 | 说明 | 默认值 |
|---|---|---|---|
| `name` | string | 模型标识名 | `"default"` |
| `provider` | string | `openai` / `anthropic` / `openai_response` / `gemini` | `"openai"` |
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
| `gemini` | Gemini 原生 `generateContent` API（`streamGenerateContent?alt=sse`，`x-goog-api-key` 认证；`endpoint` 可指向支持 Gemini 协议的中转） |

### `tool_support` 增量声明格式

`models[].tool_support`（string，默认 `"auto"`，可选 `"none"`、`"system_tools"`、`"additional_tools"`、`"tool_search"`、`"inline_tools"`）配合 `agent.defer_tools` 与模型上下文协议（Model Context Protocol，MCP）的 `deferred` 工具使用。它只决定当前已声明工具集在请求体里的投影格式，不改变哪些工具被声明（声明集合仍由 `exposure`、`defer_tools`、激活记录与 `tool_blocklist` 决定）。

下文「基础工具」指每次请求按当前已声明工具重算的、未经激活记录解锁的工具（主要是内置非延迟工具与 `exposure = "direct"` 工具，随配置与连接热更增删，不是首轮冻结列表）；经激活记录解锁的工具进入增量集合。两者按名称不重叠，合起来恰好等于当前已声明工具集。增量插入不拆开同一批工具调用与连续工具结果段，首轮不要求先调 `tool_search`。

- 退回顶层 `tools` 的共性（下表规定的退回条件：`system_tools`/`tool_search` 增量为空、`inline_tools` 基础工具为空、`additional_tools` 基础与增量工具皆空、非加性收缩，以及 `"auto"` 未开启延迟时）：都在首次发送前完成、不增加往返，只发当前全部声明工具的普通顶层 `tools` 与常规消息，不发增量项、占位工具或自动附加的增量头（用户自配的 `anthropic-beta` 等 `headers` 仍发送）。注意显式 `"additional_tools"` 与 `"inline_tools"` 在有基础工具但无增量时不退回顶层，保持首轮与后续轮格式一致。
- 非加性收缩退回顶层：历史激活工具退出当前声明集（如 `tool_blocklist` 收紧后按新策略恢复含旧激活记录的会话历史，或 MCP server `exposure` 热更为 `"hidden"`、设 `disabled`、删 server、撤回工具）时，增量协议无移除表达，当次按上条发顶层全量 `tools`；已退出工具不会被重新加入。

| 取值 | 适用 provider | 请求体行为 |
|---|---|---|
| `"auto"`（默认） | 全部 | 仅在该会话/旁问延迟开启（`agent.defer_tools` 非空或存在生效 `deferred` MCP server）时按下文白名单规则选择增量格式；未开启延迟或未命中白名单用顶层全量 `tools` |
| `"none"` | 全部 | 用顶层全量 `tools`，不使用中途增量格式（延迟工具仍在激活后进入 `tools`） |
| `"system_tools"` | `openai` | 顶层 `tools` 为基础工具（为空省略）；增量以只含 `role` 与 `tools` 的 system 消息插到对应连续 `tool` 结果段之后；无增量退顶层全量 `tools` |
| `"additional_tools"` | `openai_response` | 基础或增量非空时省略顶层 `tools`（基础非空放进 `input[0]`），皆空时用顶层全量 `tools`；增量以同类型项放在对应 `function_call_output` 段之后 |
| `"tool_search"` | `openai_response` | 顶层 `tools` 只放基础工具（为空省略）；增量在 `input` 中以合成的 `tool_search_call` / `tool_search_output` 对放在对应位置；无增量退顶层全量 `tools` |
| `"inline_tools"` | `anthropic` | 顶层 `tools` 为基础工具加占位工具 `__yomi_deferred_placeholder__`；增量以 `tool_addition` 块放在下一条 `assistant` 紧前方并带 `anthropic-beta` 头；基础为空退顶层全量 `tools` |

- provider 匹配：显式取值须配 `provider` 为上表「适用 provider」所列值，不匹配时退回顶层全量 `tools`。
- 各格式报文要点：
  - `"system_tools"`：增量 system 消息只含 `role: "system"` 与 `tools` 两字段；放在对应连续 `tool` 结果段后，前有工具图片结果先并入随后的 user 图片消息（位于该增量消息前）。
  - `"additional_tools"`：基础工具非空放 `input[0]` 的 `{"type":"additional_tools","role":"developer","tools":[...]}` 项，增量同类型项放对应 `function_call_output` 段后（`role` 恒 `"developer"`）；非首个 `additional_tools` 项前插说明先前工具仍可用、重复声明以最新定义替换的文本消息（带推理参数且推理激活时 `role` 为 `"developer"`，否则 `"system"`）。
  - `"tool_search"` 顶层与增量项：不声明 `{"type":"tool_search"}` 项；增量模式下顶层 `tools` 放基础工具的普通 `type:"function"` 项（不带 `defer_loading`，为空省略）。增量在 `input` 落点消息后插入 `tool_search_call` 与 `tool_search_output` 各一项（`type` 同此名，`execution="client"`、`status="completed"`，共用 `call_id`）：前者 `arguments` 含 `query`（排序工具名空格连接）与 `limit`（本批数量），后者 `tools` 为各带 `defer_loading: true` 的 `function` 定义。
  - `"tool_search"` 的 `call_id`：`yomi_tool_load_` 加 blake3 十六进制前 16 位，哈希输入为 `yomi_tool_load:<落点下标>:<逗号连接排序工具名>`（`<落点下标>` 为传入 provider 的原始消息列表的 0 起下标，不是序列化后 `input`/`messages` 数组的下标）。
  - `"inline_tools"` 报文体：占位 `__yomi_deferred_placeholder__` 带 `defer_loading: true`；增量在各落点组成 `role:"system"` 消息放入 `messages`，内容块为 `{"type":"tool_addition","tool":{"type":"tool_definition","definition":{"name":"...","description":"...","input_schema":{...}}}}`，整体放下一 `assistant` 紧前方（无则放末尾）。
  - `"inline_tools"` 请求头：`inline-tools-2026-09-15` 并入 `[[models]]` `headers` 的 `anthropic-beta`（头名不分大小写，值按逗号拆分去空白去重后以 `, ` 连接成单头），body 不写 `betas`；退回顶层 `tools` 时（含 `"auto"` 未开启延迟、基础工具为空、非加性收缩、provider 不符或 400 降级）不自动加该值，自配的 `anthropic-beta` 值仍发送；仅有基础工具但无增量时不退顶层。
- `"auto"` 白名单（前提是本次会话/旁问延迟开启，且只看 `provider`、endpoint host 与 `model_id`；host 比较前转小写）：在单个 `Agent` 实例内按实例创建时的延迟开启状态固定有效模式，避免会话中途切换工具声明位置破坏前缀稳定；延迟开启状态变化在该 `Agent` 下次重建时重新求值。`btw` 旁问每次请求按其最新延迟开启状态求值：
  - `openai`：host 等于 `api.kimi.com` 或以 `.kimi.com` 结尾，或等于 `api.moonshot.ai` / `api.moonshot.cn`；且 `model_id` 转小写后以 `kimi-k3` 开头或等于 `kimi-for-coding`（`kimi-for-coding-highspeed` 不匹配）→ `"system_tools"`；其余用顶层全量 `tools`。
  - `openai_response`：host 为 `api.openai.com` 且 `model_id` 精确等于以下 11 个 ID 之一（区分大小写）：`gpt-5.6-sol`、`gpt-5.6-terra`、`gpt-5.6-luna`、`gpt-6-astra`、`gpt-6-sol`、`gpt-6-luna`、`gpt-6.1-sol`、`gpt-6.1-terra`、`gpt-6.2-astra`、`gpt-6.2-sol`、`gpt-6.3-astra`；或 host 为 `api.kimi.com` 且 `model_id` 精确等于 `kimi-for-coding`（区分大小写）→ `"additional_tools"`。其余用顶层全量 `tools`。`"tool_search"` 不参与 `"auto"`，只能显式配置。
  - `anthropic`：host 为 `api.anthropic.com`，且 `model_id` 转小写并剥离一次前缀 `anthropic/` 或 `~anthropic/` 后匹配以下任一正则 → `"inline_tools"`：`^claude-opus-(?:4[.-]8|5(?:[.-]5)?)(?:-\d{8})?$`、`^claude-(?:sonnet|haiku)-5[.-]5(?:-\d{8})?$`、`^claude-(?:fable|mythos)-5(?:[.-][12])?(?:-\d{8})?$`。非官方 Anthropic 域名（第三方网关需显式配 `"inline_tools"`）或不匹配正则时用顶层全量 `tools`。
- HTTP 400 回退与缓存：非顶层全量模式收到响应头 HTTP 400 时（不按错误文本过滤），改用顶层全量 `tools` 重建请求体重发一次。仅当重发返回 2xx 时，才按 `(endpoint, model_id, 模式)` 记入进程内共享缓存（跨每次请求新建的 provider 实例、跨会话/子代理/`btw` 生效，进程重启后清空），后续请求直接发顶层全量 `tools`。重发仍返回非 2xx 或网络错误时不记入缓存；工具回退与 reasoning 参数 400 重试各自每次请求最多一次。HTTP 200 之后 SSE 流内出现的错误事件不触发该回退。
- 验证边界（HTTP 200 不等于遵循增量）：`deepseek-v4.1-flash-1017` 对照验证中，默认 `"auto"`（走顶层全量 `tools`）下模型能正常调用 `tool_search` 并在下一轮调用激活的 MCP 工具；显式设 `"system_tools"` 时网关返回 200、`tool_search` 返回 `Loaded ...`，但模型连续 3 次搜索都自述函数列表未更新，而 HTTP 200 不触发 400 回退。因此 `"auto"` 不为 DeepSeek 或非 Kimi 官方域名网关选择 `"system_tools"`，自建网关须验证后再显式开启。
- 已验证范围与客户端机制：`kimi-for-coding`（`api.kimi.com`）Chat Completions 的 `system.tools` 通过真模型链路验证，Responses `additional_tools` 探针返回 200 生效，而 `tool_search_call`/`tool_search_output` 与 `defer_loading: true` 返回 400（故 `"auto"` 不选 `"tool_search"`）；OpenAI 官方 Responses 增量与 Anthropic 官方 `inline_tools` 未经官方模型真机验证，以线格式单元测试与 400 回退兜底。延迟加载是客户端机制：模型走顶层全量 `tools` 时，解锁工具也会加进下一轮 `tools`，只要模型支持函数调用即可使用延迟工具。

### `[models.thinking]` 思考参数

按模型配置的 `[models.thinking]` 块字段如下。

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
| `tool_blocklist` | string[] | 工具禁用列表（正则，不区分大小写；对内置、MCP、扩展与 `tool_search` 工具统一生效） | `[]` |
| `defer_tools` | string[] | 延迟暴露的工具名或 glob 通配符模式列表（语法为 glob 非正则），如 `["grep", "mcp__github__*"]`；命中且非 `"hidden"` 的工具需经 `tool_search` 激活后下一轮才可用，有延迟候选时注册 `tool_search`（细则见下）。**默认 `["cron"]`**：`cron` 交互低频且 schema 体积最大，常驻成本不抵按需发现（脚本编排经 `yomi tool call cron` 不受声明态影响）。显式配置本项会整体覆盖默认值——要保留 cron 延迟需在自己的列表里写上 `"cron"` | `["cron"]` |
| `max_tool_output_length` | integer | 最大工具输出（字节），超限先落盘再保留头尾（`read`/`shell` 自管分页与日志） | `30000` |
| `grep_max_files` | integer | `grep` 目录搜索最多读取的候选文件数（`0` 不限）；超限后停止读取后续文件、返回已搜部分结果并在末尾提示未搜完（显式指定单个文件不受限） | `50000` |
| `grep_max_bytes` | integer | `grep` 目录搜索最多读取的候选文件累计字节数，规则同 `grep_max_files`（`0` 不限） | `536870912` |

### `defer_tools` 与 `tool_search` 行为细则

- 延迟来源：`agent.defer_tools` 用 glob（非正则）匹配完整工具名，把命中的非 `"hidden"` 工具改为 `deferred`（`tool_search` 自身恒 `"direct"`，`["*"]` 也不延迟它）；MCP `exposure` 默认 `"deferred"`，故 `defer_tools = []` 时仍可能有延迟工具。「延迟开启」指 `defer_tools` 非空或存在生效 `deferred` MCP server（非 `disabled`、无 `config_error`）。
- `tool_blocklist` 与快照：`agent.tool_blocklist`（不区分大小写正则，非法跳过告警）命中即不声明、不可执行，优先于 `exposure` 与激活记录。`tool_blocklist` 与 `defer_tools` 在每个 `Agent` 实例创建时编译为策略快照，该实例存活期内（含存活期内 `/clear`）不变；热更只对新会话、新建 `btw` 旁问及老会话下次重建 `Agent`（空闲 2 分钟退出、取消退出或 daemon 重启后再次唤醒）生效。`tool_search` 被命中时不注册并告警、不注入命名空间段；`Agent` 存活期内仅当创建实例时未禁它且因初始无延迟工具未注册时，才在出现未屏蔽 `deferred` 工具后下一轮自动补注册。
- `tool_search` 参数与候选：权限 `level` 为 `safe` 免审批，描述固定。`limit` 省略/`null` 默认 8（正整数 `n` 取 `min(n, 50)`，其他值报 `limit must be a positive integer`），`query` 去空白为空报 `query must not be empty`。候选为会话工具表中有效 `deferred`、未命中本会话 `tool_blocklist` 且输入 schema 可声明的工具。
- `tool_search` 选择顺序：依次判定——（1）有精确命中已加载且最前未加载非精确命中（含无未加载）→ 列前 `limit` 条精确命中已加载项；（2）否则有未加载匹配 → 取前 `limit` 项写激活记录并返回 `Loaded ...`（下轮生效，同批不可见）；（3）否则有已加载匹配 → 列前 `limit` 条已加载匹配；（4）都无 → 返回 `No matching tools found.`。仅（2）写激活记录，（1）（3）提示已加载项可直调（排序、精确命中定义与 schema 细则见 `docs/MCP.md`，或运行 `yomi doc mcp`）。
- 激活与执行同源：激活只认非内部角色消息上的激活记录（`assistant` 调用记录不解锁）。全量压缩汇总清理后可见历史写摘要记录，微压缩保留；回退与 `/clear` 随消息截断回收，JSONL 重载恢复，新会话不继承。未声明调用在钩子与权限前返回配对错误结果（不中断回合），仅当目标 `deferred`、未被 `tool_blocklist` 禁用且会话已注册 `tool_search` 时提示先搜索。
- 老会话热更与命名空间段：会话工具表只增不换同名 schema；MCP 的 `level`/`exposure`/启停与目录存活现读，新增或改 `deferred` 下轮可搜，改 `hidden`/停用/删除/撤回下轮停声明、搜索与执行（按 `hidden`）。`# Deferred tool namespaces` 静态段在延迟开启、`tool_search` 未禁且静态命名空间非空时注入（只列生效 `deferred` MCP server 含未连上者；简介每条 ≤250 字节含 `...`，整段 ≤4096 字节），随 `Agent` 实例的 system prompt 固定（实例存活期内不重写），老会话下次重建 `Agent` 时按最新配置重写 system prompt（含该段），`btw` 与 `yomi rpc preview_system_prompt` 每次取最新。弱搜索模型可将关键 server 设 `exposure = "direct"`。

### `[agent.compactor]` 上下文压缩

新起的 run 使用新值，进行中的 run 不变。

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
| `auto_approve` | string | 自动审批阈值（`safe`/`caution`/`dangerous`）：工具 `level` 不超阈值或不超已记住批准级别时免审批；无头 `yomi run` 对进入权限询问的调用立即应答，仅生效值为 `"dangerous"`（含 `--yolo`、`--auto-approve dangerous`）时批准，否则拒绝 | `"safe"` |
| `data_dir` | string | 数据目录（支持 `~`；`YOMI_DATA_DIR` 环境变量优先于本项） | `"~/.yomi"` |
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

## `[cards]` — 卡片渲染上限

平台状态卡 / 回复卡的渲染截断上限。全部可选：缺省的字段回落内置默认值，改动经 `yomi daemon reload` 后立即生效（每次渲染现读配置快照，下一张卡应用新值）。

| 字段 | 类型 | 说明 | 默认值 |
|---|---|---|---|
| `panel_text_max_chars` | integer | 暂态卡单段正文（含流式段）与最终卡过程面板叙述的字符上限，超出留尾 + 标记 | `2400` |
| `live_card_max_bytes` | integer | 暂态卡整卡序列化字节预算，超出从最旧元素开始裁 + 标记（兜底平台 payload 上限，防 PATCH 失败卡死） | `24000` |
| `final_text_max_bytes` | integer | 最终回复卡正文总字节预算，多段正文之间可互相让渡 | `28000` |

```toml
[cards]
panel_text_max_chars = 4000
live_card_max_bytes = 24000
final_text_max_bytes = 28000
```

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
| `attachments` | 教 agent `<yomi_attachments>` 附件语法 | `true`（不受 `all` 影响） |
| `set_cwd` | 注册 set_cwd 工具：显式切换会话工作目录，shell 与文件工具的相对路径跟随当前值 | `false`（不受 `all` 影响，须显式开启） |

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

`yomi channel connect` 对同名 `[[channels]]` **原位合并**：更新本次下发字段（`enabled` 恒写 `true`，原
`enabled = false` 会被打开），`observability` 等非名单手配字段与注释保留；`platform` 以本次下发字段为准
（新块未带的旧可选键如 `base_url` 会清掉回落默认）。同身份（`platform.type` 相同，飞书还须 `app_id`
相同）时 `admin_users` 取并集、`allowed_users` 等名单沿用；换平台类型或飞书换 `app_id` 时五类名单
（`allowed_users`/`allowed_chats`/`chat_users`/`blocked_users`/`blocked_chats`）重置为空默认、`admin_users`
采用新块值（新块未下发则清空，如 weixin；空 `admin_users` 全拒，防旧应用 `open_id` 拦新 owner）。写前原文件留在 `config.toml.bak`（含凭据明文，权限 0600；只有一份，再连一次会覆盖）。

| 字段 | 说明 | 默认值 |
|---|---|---|
| `name` | 通道名称 | 必填 |
| `enabled` | 是否启用 | 必填 |
| `platform` | 平台配置：`telegram` 需 `token`；`feishu` 需 `app_id` + `app_secret`；`weixin` 需 `bot_token`（可选 `base_url` / `account_id`） | 必填 |
| `allowed_chats` / `allowed_users` | 允许名单；名单外 @ 机器人收到 🙏 婉拒，无回复 | `[]` |
| `blocked_chats` / `blocked_users` | 屏蔽名单；静默忽略 | `[]` |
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
| `wake_on_reaction` | 普通会话空闲时收到表情是否 steer 起新轮并公开回复（运行中一律 steer；watch 会话一律攒批镜像，不受此项影响） | `false` |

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
| `YOMI_MAX_TOOL_OUTPUT_LENGTH` | 最大工具输出（字节） | `30000` |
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
