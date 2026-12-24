# Code Mode（程序式工具编排）设计

> 状态（2026-12-23）：**全部设计已落地并两轮评测收敛**——最小集
> （`yomi tool call`）、run_code 工具 + sdk、tools.map 并发均在 main；
> pi codemode 矩阵对比 7 场景产物打平（外部断言 7/7）。
> token 效率实测：sdk 臂较直调逐轮 prompt 12.6×↓、轮数 10.5×↓、
> 墙钟 7.5×↓（evals/yomi-token-eval.sh，n=1）。
> 已知边界：常驻 context 比 pi 大 ~0.7-1.3k/轮（skills 清单 3.4k
> 是主项，重设计挂起中）；cron 已默认 defer（CONFIG.md）。
> 本文是唯一事实源。

## 两轮决策史料

- **2026-09-30（第一轮）**：调研 pi codemode（QuickJS 沙箱）与 DSH PTC
  （run_code/Node worker），当时 kernel 无 MCP。结论：概念已想透、
  实施暂缓；否决内嵌 QuickJS（前提不成立：yomi 已有全信任 shell）；
  选定 `yomi tool call` CLI 路线；shell `interpreter` 参数做了一版
  又撤（「大多用 skill 和 cli，没必要单独加」）。留下的增量认知：
  脚本喂解释器的通用约定是「临时文件 + `<解释器> <文件>`」，优于 `-c`。
- **2026-12-23（第二轮）**：kernel 已落地内置 MCP client、
  `ToolExposure` 三级（Direct/Deferred/Hidden）、内置 `tool_search`
  （BM25 + `_meta` 激活）、`inject_child_env` 已注入
  `YOMI_SESSION_ID`/`YOMI_DATA_DIR`。本轮调研 PTC 模式一手资料并
  核验关键数据，把设计收敛为「最小集 + 触发候选 + 已论证不做」。

## PTC 模式调研（一手资料 + 核验）

PTC（Program Tool Call，程序式工具调用）：模型写一段程序在受控
运行时里编排多个工具调用，只有脚本最终输出回模型。买的是
**O(n) 工具往返压成 1 次模型往返 + 中间结果不进 context**，不买新能力。

| 实现 | 运行时 | 要点 |
|---|---|---|
| Cloudflare Code Mode | V8 isolate（Dynamic Worker） | 2,500+ 端点经 search()/execute() 两入口，schema 足迹 ~1,000 token |
| DeepSeek Harness ptc | Node worker（信任级=bash） | TS 函数体 + 生成类型声明 + Promise.all；较标准 preset 砍 workflow 工具 |
| pi codemode | QuickJS 沙箱 | 无 OS/网络/定时器，唯一出口 tools.*/models.*；输出 10k token 封顶、全文落盘 |
| Anthropic code execution + MCP | 代码执行环境 | MCP 呈现代码 API；`allowed_callers` opt-in；工具搜索按需发现 |

核验过的数据：

- Anthropic：工具定义 150,000 → 2,000 token（-98.7%，engineering 博文原文）。
- Pydantic 基准（pydantic.dev/articles/why-code-mode-is-the-future，
  5,276 次评分跑、8 模型、CRUD 小工具）：**长任务成本 -58%、墙钟 -51%、
  成功率 +16 分；但 5 条规模 3/5 任务更贵（+21%~+38%）**——
  收益集中在批量/多跳，零星调用直接调工具更省。
- pi 文档的关键语义：工具调用真实不可回滚；失败脚本保留部分输出 +
  traceback；脚本侧 bash 输出预算 1 MiB（模型直调仅 2000 行/50KB）——
  「同一输出、程序看宽预算、模型看紧预算」的双层截断出处。

## 最终设计

### 理念分层

- **CLI/skill 不需要桥**：编排程序 spawn CLI 本来就是 PTC 的正当形态，
  shell+真 python 是最适合 CLI 生态的运行时（沙箱 JS 反而够不着进程）。
- **缺口只在 registry 可达性**：脚本够不着内核/ext/MCP 工具——
  唯一要造的东西是 `yomi tool call`。
- **声明态与执行解耦**：`yomi tool call` 执行只看「工具存在 +
  permission 定级」，不看 prompt 声明态；Direct/Deferred 脚本均可调，
  Hidden 双路径封死。脚本内发现 = 调 `tool_search` 工具；嵌套路径的
  激活是 ephemeral（结果不落 transcript，`_meta` 持久化是 no-op），
  脚本直接按名调用即可，不依赖声明态。参数 schema 走校验错误自带，
  不单独设 schema 命令。

### 最小集（~~触发前唯一实施范围~~ 2026-12-23 已落地）

实现要点（与下述设计一一对应）：`kernel::tool_call` 在 Agent 循环外
执行（registry 现场组装、Checker 基于 input_bus——shell 阻塞时审批
照常弹卡）；执行错误是信封 `ok:false` 而非 RPC 错误；`text` 模式
exit code 语义 0/1/2/3/4；`ActiveAgent.permission_state` 已有字段
直接复用，嵌套调用继承「remember」记忆；E2E（隔离 daemon）8 项断言
含真模型 shell 内嵌套调用。

1. **`yomi tool call <name> '<json>' [--format text|json]`**
   daemon 的 RPC client，挂 live session 由 `tool_exec` 管线执行——
   参数校验、permission 定级、checker/conductor 审批照常。
   无可挂 session 时 fail-closed，无 `--yolo`。
   - `text`（默认）：原样吐工具输出，exit code 表成败（截断用非零值
     如 3），stderr 带原因与 `full_output_path`。人/管道/简单 bash 用。
   - `json`：信封 `{ok, output_text, output_json, output_image
     {path,mime}, truncated, full_output_path, error_kind, error,
     input_schema}`。python 编排用。
   - **双层截断**：内层（CLI→程序）预算 1 MiB，保留首尾 +
     omission 标记 + `truncated` + 全文落盘；截断时 `output_json`
     必须为 null（半截 JSON 是静默数据损坏）；图像只给
     `{path, mime}` 不进信封。外层（脚本输出→模型）沿用 shell 现有
     紧截断。
   - 失败分类 `denied | error`（审批超时并入 denied——checker 返回值
     不区分两者，要区分得动 Checker 返回类型，留待真需求）；参数校验
     失败时错误体带 `input_schema`（模型一轮自纠，pi 同款）。
   - checker 非交互等待超时 → deny。
2. ~~**`parent_tool_call_id` 上 ToolEvent/wire**~~——**2026-12-23 发版当晚
   被 hrli 撤掉**：嵌套调用（脚本内经 `yomi tool call`）**完全静默**——
   不发事件、不落 transcript，结果只回给调用方脚本。理由：嵌套调用是
   脚本的实现细节，事件流/卡片只呈现模型直调；一批 20 连发会把卡片
   刷成 20 行幻影工具。曾经落地过的形态：事件带 parent 字段、渲染层
   按 parent 折叠——整条链（env → CLI → wire → ToolEvent）已删除。
   已知边界：**嵌套调用不可中途取消**（cancel token 每次新建）；真
   出现长工具挂在嵌套路径的需求，再在 dispatcher 挂客户端断连 watcher。
3. **工具描述补编排指引**：适用判据（批量/多跳/大输出才编排，
   零星调用直接调工具）与零 import/返回规则/tools.map 全由
   run_code desc 承载；**shell desc 保持原样**（2026-12-23 hrli 拍板：
   最开始的简洁状态，不提 run_code、不提 code-mode——编排发现走
   工具列表本身）。评测证实指引足够模型一次写对（矩阵 7/7）。
4. ~~shell 注入 `YOMI_SESSION_ID`~~——已由 `inject_child_env` 覆盖，划掉。

### run_code 工具 + sdk（2026-12-23 已落地，曾 defer、评测信号触发）

`run_code` 是 python 编排的专属工具（`{source, timeout?,
background?}`）——**显式信任开关**：`[features] run_code = true` 或
`YOMI_ENABLE_RUN_CODE=true` 才注册，不受 `features.all` 覆盖。source 当
python 源码，落临时文件 + spawn python3（9-30 结论：临时文件优于 -c），
**整条 sync/background/日志/截断管线复用 shell**——实现上是组合（持有
ShellTool 实例调 `exec_python`），不是复制。注入 `PYTHONPATH`（sdk 物化于
`<data_dir>/lib/yomi-sdk`，打进 binary、内容一致跳过重写=升级即更新）。
权限定级与 shell 同一套 dangerous-pattern 扫描，只是文本取自 `source`
（子串命中可能误伤源码字面量，保守方向，只影响审批级别）。

> 形态史：同日先以 `interpreter=python` 参数寄居 shell 工具落地，
> 评审后同日拆为独立工具——interpreter 让 ~700 字符的编排段常驻
> 最高频工具 desc，拆出后 shell desc 回到纯命令执行，编排文案只在
> 用到时才进 context（触发信号驱动的形态修正，见「已论证不做」）。

sdk 形态（`crates/kernel/sdk/`）：
- **零 import 直用**：`sitecustomize.py` 门控 `YOMI_SESSION_ID` 注进
  builtins（pi codemode 同款 DX）；`from yomi import tools` 仍可用
  （sdk 包与注入无关）；`python -S` 跳过 site 时退回显式 import。
- `tools.<name>(**kwargs)` 惰性代理（`__getattr__` 接动态工具名），
  内部走 `yomi tool call --format json` + 信封；docstring 含信封
  契约。拿不准工具的返回形状与参数时先 `tools.help(name)`——
  返回 {"name", "description", "input_schema"}（pi codemode
  describeTool 同款发现模式）。
- 失败带 `input_schema` 一轮自纠；kernel 包装前缀在 ToolError 剥掉。
- 黑名单 `{agent}`：子代理必须顶层调用（保成本逐项可见）。
- `tools.map(call, items, concurrency=4)`：线程池宽扇出，只用于
  独立无序批量（评测信号：10 次顺序 RPC ~5s → map 0.12s）。
- CLI 解析：`YOMI_EXE` 注入（daemon 自身路径；GUI 形态先解析同目录
  CLI 兄弟——`yomi-gui` 跑 CLI 子命令 stdout 恒空，2026-12-23 实机踩坑）
  优先于 PATH——防 PATH 上的旧版 GUI app 被调到。
- 传输分层（2026-12-24）：顺序调用走 `yomi tool serve` 常驻通道
  （一进程一连接复用，免每调用 fork+握手；行协议 stdin/stdout 逐行
  JSON，任何语言可用），通道死后一次性降级 subprocess（契约一致，
  实测 3 连发 14ms vs 39ms）；`tools.map` 恒走多进程并发——通道是
  顺序一问一答，并发只能来自进程并行。`YOMI_TOOL_SERVE=off` 禁用。
- snippet 头部预导入（2026-12-24）：`json/os/re/subprocess/sys/time/
  pathlib.Path` 由 kernel 拼进临时文件——免模型每次重写、免忘
  import；只影响 snippet，不泄漏其它 python 子进程；源码自带
  `from __future__` 时自动让位（语法要求最前）。
- 契约发现（2026-12-24）：`yomi tool describe <名>` / 脚本内
  `tools.help(name)` 返回 {description, input_schema}——编排写主逻辑
  前查返回形状（pi codemode describeTool 同款；wire 纯增量变体
  ToolDescribe）。核心工具 desc 补 Returns 行（cron/read/grep/glob），
  输出形状对模型不再是黑盒。
- 真实 case 评测（2026-12-24，隔离 daemon + 生产 daemon 各一轮）：
  模型对 CLI 可达的任务**默认选 shell**——包括自己 `yomi cron
  --help` 探索出 CLI 后用 bash 循环删 94 条 cron（28 调用 0 次
  run_code）；shell 单管道能解决的聚合任务（git log | sort | uniq）
  直调与编排无差。run_code 被自然选中的场景是 **python 表达力胜
  bash 的结构化处理**（55 个 md 提取标题：1 次 run_code 一轮搞定）。
  结论：PTC 的真实差异面 = 结构化信封数据流（免解析表格输出）+
  registry 独占工具（MCP/ext，本机暂无）+ 复杂数据处理，不是「批量」
  本身——shell 批量已经很能打。
- A 组真实翻车反馈与修复（2026-12-24，PTC 跑分 session）：脚本路径
  （`ctx.for_script`，嵌套调用置位）与展示路径的输出契约分离——
  展示文本给模型看（相对路径、"Found N files" 头、分页提示），脚本
  要的是结构化数据。具体：glob script 路径返回 `{"files": [绝对路径],
  "total", "truncated"}` dict，limit=0=不限（硬顶 100k），带 +1 探针
  修掉「恰好等于上限误报截断」；cron list script 路径自动翻页拉全
  （205 条实测）；tool_search script 路径无 _meta、文案诚实（嵌套每次
  独立上下文，激活本就不生效）；sdk 对 `truncated: true` 的 dict
  负载按数据损坏原则 raise。配套：read 整读补回文件尾换行
  （lines/join 重构丢了，bytes 级一致）；sitecustomize 并列注入
  `builtins.ToolError`（except 零 import）；infra 失败（无 JSON 信封）
  明示「同参数重试安全」。审计过同类面：task 系列不在 registry
  （wire 层）无同病；grep limit=0 已是不限语义。

### 已论证不做（重提时直接引用）

- **内嵌 QuickJS / RustPython / MicroPython / Lua**：yomi 信任模型下
  沙箱收益为零（隔壁 shell 全开）；Lua 语料少无正则，LLM 编排语言
  死路；嵌入式 Python 要么不能沙箱要么能力残缺。若将来信任模型收紧
  （多用户/不可信代码），QuickJS 是唯一候选，届时另立 `run_js`。
- **run_code 独立工具**：~~与 shell+interpreter 能力等价，仅多一个
  工具定义；被 interpreter 形态取代。~~ **2026-12-23 同日反转**：
  评审证据（编排段常驻最高频工具 desc）支持拆出，interpreter 参数
  移除（未发版，无兼容负担），run_code 落地。原论证记录在案：
  能力等价时少一个工具定义更省——该论证忽略了 desc 常驻成本。
- **默认并发**：曾论证「顺序为默认」，评测后升级——`tools.map`
  已提供受限并发（独立无序批量专用）；不限并发池、不做 asyncio。
- **store/load**：pi 的 store 是「无文件系统时的文件系统」；yomi
  脚本自带真文件系统，scratch 落 `.yomi/` 即可。
- **classify / model_call**：pi 的模型目录是产品化资产，yomi 无此
  infra；将来真需要时做通用 `model_call`（复用模型注册表 +
  `resolve_model`），一个工具覆盖 classify/图像判断/生成。
- **第四级 exposure（codemode-only）**：三级已闭合（脚本不看声明态）。
- **解释器枚举/自定义路径**：9-30 已否，不借尸还魂（run_code 只支持
  系统 python3，不加枚举参数）。

### 触发信号（满足任一即上马最小集或候选）

- session 记录里模型烧 10+ 轮机械工具往返（心疼 token 时刻）；
- ext/MCP 工具需要被脚本循环编排（真实任务出现）;
- 模型反复手写 subprocess 样板或该编排没编排（→ run_code 工具
  候选）;
- 多用户/不可信代码执行需求（→ QuickJS/run_js 单独立项）。

## 落地清单（2026-12-23，main）

`yomi tool call` → ~~`parent_tool_call_id`~~（当晚被 hrli 撤，嵌套静默）
→ 工具描述编排指引 → run_code 工具 + sdk（评测信号触发；同日评审后
从 shell interpreter 参数拆出）→ tools.map / 信封契约 / 报错去包装
（对比评测修复）→ cron 默认 defer + desc 瘦身（常驻瘦身线，详见
CONFIG.md）→ registry 组装收口 `assemble_session_tools` +
`ToolFlags::for_session`（三处复制跨 blocklist 安全边界，架构评审后
纯搬移）→ `[features] run_code` 显式信任开关（不受 all 覆盖）。
evals/ 下有三个 E2E 脚本可回归。
