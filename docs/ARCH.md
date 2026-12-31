# Yomi 架构文档

> 基于仓库实际文件内容生成。版本：workspace `0.3.0`。

---

## 概述

**Yomi** 是一个 AI 编程助手（AI coding assistant），采用多 crate 工作空间结构，支持终端 TUI、桌面 GUI 和命令行 CLI 三种前端界面。核心架构为**基于事件总线的异步 Actor 模型**：

- 所有业务逻辑集中在 `kernel` crate 中，提供统一的会话管理、Agent 执行、工具调用、模型 Provider、持久化存储和跨进程通信（IPC）能力。
- 前端（TUI/GUI/CLI）通过 `KernelApi` 与 kernel 交互，支持**本地内联**（in-process）和**远程 IPC**（通过 Unix socket）两种模式。
- 内核以 **daemon** 形式常驻运行，前端可以连接、断开、重连，会话状态由内核维护。
- 事件驱动：`kernel` 内部使用 `PubSub` 泛型发布-订阅总线进行模块间通信，事件对外部 subscriber 支持自定义 filter（如过滤 `InternalEvent`）。

---

## Crate 结构

### `crates/kernel` — 核心引擎

| 模块 | 文件路径 | 职责 |
|------|---------|------|
| `agent` | `src/agent/` | Agent 生命周期、状态机（`AgentState`）、消息缓冲（`MessageBuffer`）、流收集（`StreamCollector`）、Turn 跟踪、compaction、取消逻辑 |
| `tools` | `src/tools/` | 工具实现：`shell`、`read`、`write`、`edit`、`grep`、`glob`、`websearch`、`subagent`、`reminder`、`sleep` 等（`ask_user` 已下线不注册，实现保留于 `ask_user.rs`；`todo` 已移除，仅保留历史数据读取；`web_fetch` 已移除，网页抓取走 shell curl，见 `docs/design/webfetch-removal.md`）；含 `ToolRegistry` 注册管理 |
| `providers` | `src/providers/` | LLM Provider 抽象：`OpenAIProvider`、`AnthropicProvider`；支持 SSE streaming、thinking、fallback、重试（`RetryingProvider`） |
| `storage` | `src/storage/` | 统一存储层：`StorageSet` 初始化所有后端；SQLite（session/usage/cron/project/channel/task）+ JSONL（message/todo/checkpoint） |
| `comms` | `src/comms/` | `PubSub` 事件总线（支持按 key 过滤订阅）、`InputBus`/`Mailbox` 输入通道、`EventSink` 事件接收器 |
| `event` | `src/event.rs` | 核心事件枚举：`Event`（`User`/`Agent`/`Model`/`Tool`/`System`/`Internal`）及 `ControlCommand` |
| `wire` | `src/wire.rs` | IPC 序列化协议（JSON），定义 `RequestMethod`/`ResponseBody`/`WireMsg`，当前协议版本 `WIRE_PROTOCOL_VERSION = 33`（版本号以 `crates/kernel/src/wire/mod.rs` 常量为准，本表不随版本维护） |
| `server` | `src/server/mod.rs` | Daemon 服务端：`KernelServer` 通过 Unix socket 监听客户端连接，管理 cron 调度器和 channel 生命周期 |
| `client` | `src/client/mod.rs` | 客户端：`KernelApi` trait + 基于 socket 的 IPC 实现，含心跳、重连、RPC 超时（30s） |
| `app` | `src/app/` | `Kernel`（会话/项目管理的对外 API）和 `Conductor`（Agent 生命周期唯一管理者） |
| `channels` | `src/channels/` | 外部渠道接入：飞书（Feishu）、Telegram；支持消息收发与会话映射 |
| `cron` | `src/cron/` | 定时任务系统：`CronScheduler` + `CronWorker`，支持 cron 表达式调度任务 |
| `tasks` | `src/tasks/`、`src/storage/task/` | 任务账本：`TaskService`（唯一写入口）+ 轮次结算器（订阅 `Stopped` 记一轮结束）；一次执行 = 日志里 `turn_started → turn_ended`；见 `docs/design/task-system.md` |
| `checkpoint` | `src/checkpoint/` | 会话检查点与回滚（`RewindTarget`：对话、文件、或两者） |
| `permissions` | `src/permissions/` | 工具权限分级（safe / caution / dangerous / ask）及 `Checker` 审批逻辑 |
| `compactor` | `src/compactor/` | 上下文压缩：当消息量接近上下文窗口阈值时自动 summary 压缩 |
| `config` | `src/config.rs` | TOML 配置 + 环境变量覆盖（前缀 `YOMI_`），支持 `ModelProvider::OpenAI` / `Anthropic` |
| `prompt` | `src/prompt.rs` | 系统提示构建（`SystemPromptBuilder`） |
| `skill` | `src/skill/` | 技能：`SkillScanner` 扫描磁盘 YAML 定义；`SkillLoader` 热加载（TTL 缓存 + 并发单飞 + 分层合并） |
| `transport` | `src/transport/` | IPC 底层传输：帧协议（长度前缀 + JSON） |
| `types` | `src/types.rs` | 核心类型：`SessionId`、`MessageId`、`Message`、`ContentBlock`、`ToolDefinition`、`ToolOutput`、ID 生成宏（`define_id!`） |
| `utils` | `src/utils/` | 搜索（Bing/Brave/DDG/SearXNG）、HTML 转文本、图片处理、路径工具、token 计数等 |

### `crates/cli` — 命令行界面

- 入口：`src/main.rs`（`bin: yomi`）
- 使用 `clap` 定义子命令：`tui`（默认）、`session`、`skill`、`config`、`usage`、`version`、`daemon`
- 默认行为：启动 TUI（`tui::run`）
- 提供 `GlobalArgs` 供各命令共享参数

### `crates/gui` — 桌面 GUI（Tauri v2）

- 入口：`src/main.rs`
- 使用 **Tauri v2** 框架，前端为 Web 技术栈
- 插件：`tauri-plugin-dialog`、`fs`、`opener`、`store`、`notification`、`pilot`（debug 构建）
- 命令（`#[tauri::command(rename_all = "snake_case")]`）：项目/会话/聊天/自动化/检查点/技能/系统管理，共 50+ 个 IPC 命令
- 启动时初始化 `Kernel`（通过 `daemon::get_coordinator`），将状态挂载到 Tauri 管理器
- 支持 `fix-path-env` 修复 PATH 环境变量（跨平台）
- 通过 `portable-pty` 支持内置终端

### `crates/tui` — 终端 UI

- 入口：`src/lib.rs` → `app::run_tui`
- 使用 **tuirealm** 声明式组件框架 + **crossterm** 跨平台终端控制
- 核心组件：`ChatView`（聊天渲染）、`Input`（编辑器）、`StatusBar`、`FuzzyPicker`、`Banner` 等
- 支持：streaming markdown 实时渲染、图片剪贴板（`arboard` + `image`）、桌面通知（`notify-rust`）、模糊搜索（`nucleo`）
- 通过 `EventPump` 从 kernel 订阅事件流，维护 `Model` 状态并驱动 `View` 更新
- 支持 checkpoint 选择器、todo 列表、帮助对话框、展开/折叠等交互

---

## 依赖关系

```mermaid
graph TD
    kernel["crates/kernel<br/>核心引擎"]
    cli["crates/cli<br/>命令行"]
    tui["crates/tui<br/>终端 UI"]
    gui["crates/gui<br/>桌面 GUI<br/>(Tauri v2)"]

    cli --> tui
    cli --> kernel
    tui --> kernel
    gui --> kernel

    subgraph "kernel 内部依赖"
        agent["agent"]
        tools["tools"]
        providers["providers"]
        storage["storage"]
        comms["comms<br/>(PubSub / InputBus)"]
        event["event"]
        wire["wire<br/>(IPC 协议)"]
        server["server"]
        client["client"]
        app["app<br/>(Kernel / Conductor)"]
        channels["channels"]
        cron["cron"]
        task["task"]
        checkpoint["checkpoint"]
        permissions["permissions"]
        compactor["compactor"]
    end

    kernel --> agent
    kernel --> tools
    kernel --> providers
    kernel --> storage
    kernel --> comms
    kernel --> event
    kernel --> wire
    kernel --> server
    kernel --> client
    kernel --> app
    kernel --> channels
    kernel --> cron
    kernel --> task
    kernel --> checkpoint
    kernel --> permissions
    kernel --> compactor
```

---

## Kernel 内部架构

```mermaid
graph TD
    subgraph "Frontend Layer"
        CLI["CLI / TUI / GUI"]
    end

    subgraph "IPC / API Layer"
        Client["client::KernelApi<br/>IPC 客户端"]
        Server["server::KernelServer<br/>Unix Socket 监听"]
        Wire["wire::WireMsg<br/>JSON 帧协议 v6"]
    end

    subgraph "Application Layer"
        Kernel["app::Kernel<br/>会话/项目管理"]
        Conductor["app::Conductor<br/>Agent 生命周期管理者"]
    end

    subgraph "Communication Layer"
        EventBus["comms::EventBus<br/>(PubSub&lt;Event, SessionId&gt;)"]
        InputBus["comms::InputBus<br/>(mpsc 通道)"]
        Mailbox["comms::Mailbox<br/>每会话输入队列"]
    end

    subgraph "Agent Layer"
        Agent["agent::Agent<br/>状态机 + 执行循环"]
        MessageBuffer["agent::MessageBuffer<br/>消息历史"]
        StreamCollector["agent::StreamCollector<br/>流式响应收集"]
        Turn["agent::Turn<br/>文件跟踪"]
        Compactor["compactor::Compactor<br/>上下文压缩"]
        Interceptor["agent::Interceptor<br/>前置/后置拦截"]
    end

    subgraph "Tool Layer"
        ToolRegistry["tools::ToolRegistry<br/>工具注册表"]
        Executor["tools::executor<br/>单个工具执行"]
        Subagent["tools::SubagentTool<br/>子 Agent 启动"]
        Shell["ShellTool"]
        Read["ReadTool"]
        Write["WriteTool"]
        Edit["EditTool"]
        Grep["GrepTool"]
        Web["WebFetch/WebSearch"]
        AskUser["AskUserTool"]
    end

    subgraph "Provider Layer"
        ProviderTrait["Provider trait<br/>stream()"]
        OpenAI["OpenAIProvider"]
        Anthropic["AnthropicProvider"]
        Retrying["RetryingProvider<br/>指数退避重试"]
        NoKey["NoKeyProvider<br/>无 API Key 占位"]
    end

    subgraph "Storage Layer"
        StorageSet["storage::StorageSet<br/>统一存储初始化"]
        SQLite[(SQLite<br/>session / usage / cron / project / channel / task)]
        JSONL[(JSONL<br/>message / todo / checkpoint)]
    end

    subgraph "Extension Layer"
        Channels["channels::ChannelHub<br/>飞书 / Telegram"]
        Cron["cron::CronScheduler + CronWorker<br/>定时任务"]
        Checkpoint["checkpoint::CheckpointStore<br/>回滚"]
        Permissions["permissions::Checker<br/>权限审批"]
    end

    CLI --> Client
    Client --> Wire
    Wire --> Server
    Server --> Kernel
    Kernel --> Conductor
    Conductor --> InputBus
    InputBus --> Mailbox
    Mailbox --> Agent
    Agent --> MessageBuffer
    Agent --> StreamCollector
    Agent --> Turn
    Agent --> Compactor
    Agent --> Interceptor
    Agent --> ToolRegistry
    Agent --> ProviderTrait
    ToolRegistry --> Executor
    Executor --> Subagent
    Executor --> Shell
    Executor --> Read
    Executor --> Write
    Executor --> Edit
    Executor --> Grep
    Executor --> Web
    Executor --> AskUser
    ProviderTrait --> OpenAI
    ProviderTrait --> Anthropic
    ProviderTrait --> Retrying
    ProviderTrait --> NoKey
    Agent --> EventBus
    Conductor --> EventBus
    Channels --> EventBus
    Cron --> Kernel
    Checkpoint --> StorageSet
    Permissions --> Agent
    StorageSet --> SQLite
    StorageSet --> JSONL
```

### 关键设计要点

1. **PubSub 事件总线**：`comms::bus::PubSub<T, K>` 是泛型发布-订阅通道，支持按 `SessionId` 过滤的订阅和全局订阅。`EventBus = PubSub<Event, SessionId>`。每个 listener 可配置 `filter: Arc<dyn Fn(&T) -> bool>`，在 `forwarder` 分发前过滤，保护外部 subscriber 的 channel 带宽。
2. **Conductor 是 Agent 生命周期的唯一管理者**：`InputBus` 的唯一消费者，负责 `Mailbox` 管理、Agent 懒启动、取消信号分发。
3. **Agent 状态机**：`AgentState`（Idle / Streaming / ExecutingTool / Compacting / Closed）+ `AgentStatus`（Running / Stopped），通过 `event_bus` 对外广播状态变化。
4. **流式处理**：Provider 返回 `ModelStream`（`Pin<Box<dyn Stream>>`），`StreamCollector` 实时收集 `ContentChunk`（Text / Thinking / RedactedThinking），同时通过 `event_bus` 发送增量事件供 TUI 渲染。
5. **工具上下文继承**：`ToolExecCtx` 携带 `parent_messages`（父消息历史）、`cancel_token`（取消令牌）、`working_dir`、`session_id`、`turn`（文件跟踪），支持 `SubagentTool` 的上下文传递。
6. **存储混合策略**：元数据和高频查询用 SQLite（`sqlx` + WAL 模式），消息历史、文件状态、检查点用 JSONL 文件存储，兼顾关系查询和灵活序列化。

### 取消与归属

"取消到底取消什么"的现行承诺（改动取消语义时同步更新本节）：

- **run 与旁问属会话**：`AgentInput::Cancel`（Esc / 通道 /stop / RPC 同路径）取消当前 run + abort 在飞旁问 + 清 mailbox。
- **任务结案、验收与定向取消**：任务状态写入只走 `TaskService`，存储窄写 `save_status` 在 SQL 层同时拒写终态行并做非轮次日志序号 CAS（`expected_seq`），人重开 `done` 走专用窄写 `reopen_done`。`done` 只有有效 owner、creator 或人（无会话身份）能标，普通执行方交件走非终态 `review`；`review`/`blocked` 限执行方（含改绑后仍持有本任务未收口轮的旧会话）或人；`cancelled` 限相关方且对所有人不可逆；人可带必填 `--note` 原因重开 `done`（agent 不可）。`cancelled` 与非终态 `open`/`review`/`blocked` 下的 `status` 权限矩阵统一走 `TaskRoles`，`assign` 限相关方或未绑卡自认领（改绑落库后撤回旧会话未消费排队信封并向新会话投递任务信封，同值幂等、指派给自己当前会话不重复投递，旧会话在跑轮不停），`set-owner`（CLI `yomi task set-owner`）限人/有效 owner/creator 且目标须为存在的顶层会话。失效 `caller_session_id` fail-closed 报错（不升格为人）；无会话匿名 `author=agent` 不算执行方，`author`/`by` 拒绝 `system`。身份归属上子代理归父会话（`actor`），但 `is_assignee` 与 `notify_owner` 自跳过同时认 `session` 本人。终态落库后：调 `cancel_task_turn` 向目标会话（`runtime.cancel_targets` ∪ 当前绑定会话，排除 `caller.session` 自身）发带签发水位 `cutoff` 的 `AgentInput::CancelTask { task_id, stop_running, cutoff }`——conductor 只撤 `enqueued_at <= cutoff` 且来源为 `Task` 的排队信封（保留 `TaskNotice` 通知与水位后新投信封），`stop_running = true`（非 `review → done`）且当前在跑轮次属该任务且 `claimed_at <= cutoff` 时才 `cancel_active` 停轮；`review → done` 传 `stop_running = false`，让执行方收尾话正常说完、按原轮结局收口。任务处于 `review`/`blocked` 暂停态或终态时，`turn_started` 返回 `TurnStart::Closed` 并 `warn!`，agent 丢弃迟到的旧信封不起轮（`review`/`blocked` 另写一条系统说明评论留痕，终态只 `warn`；不自动重排队）。执行方普通评论只记账不唤醒 owner（owner 被后续通知唤醒后经 `task show` 或信封最近评论看到）；`notify_owner` 给 owner 的通知（`review`/`blocked`/终态/`Reopen`/`OwnerChanged`）发带 `InputOrigin::TaskNotice { task_id }` 的 `Steer`：不记任务轮次账、不占 `running`、不被 `Closed`/`CancelTask` 误伤，也不并入异任务轮；渠道对 `TaskNotice` 轮强制新发 owner 回复消息并冻结状态卡（不贴 DONE 表情、不发订阅完成卡），TUI/GUI 不弹「Task completed」桌面通知。mailbox `DuringTurn` 跳过异来源 steer 继续向后扫描（不堵队头），与 `sleep` 唤醒共用 `steer_accepted_during_turn` 谓词。路由与回报规则详见 `docs/design/task-communication.md`。
- **subagent 树随父取消**：conductor spawn 子 agent 时，其 cancel token 派生自父 agent token（`child_token()`），父取消级联整棵子树；级联覆盖 spawn 时父仍在 active 的子——prepare 竞态窗口内幸存的子由 conductor 孤儿转运兜底（async 取消路径主动移除 `subagent_claims` 放行转运，答案不蒸发；sync 转后台取消见下条）。
- **sync 子代理遇用户 steer 转后台**：`wait_for_completion: true` 等待期间，可消费的用户 steer（`user_initiated=true`，由 `send_steer`/`steer_mailbox_item` 产生）使子代理转后台继续跑、工具立即返回说明，父轮在紧接着的模型调用前注入该 steer（`DuringTurn` 优先挑 `user_initiated` 占名额、批内按原 FIFO 合并，溢出项留后续批次）；完成后结果以普通 steer（`user_initiated=false`）回传父会话，claim 仍由 conductor `Stopped` 臂消费跳过孤儿转运。父轮取消（含 `/stop`）时 continuation 只撤后台计数退出并保留 claim，本次结果不回投、不重唤醒父会话（与上条 async 取消后靠孤儿转运兜底不同）。
- **后台 shell / 异步 subagent 属会话但不属 turn**：后台 = 活得比当前 turn 长，是有意设计；计数与展示走 `BgTaskTracker`。daemon 退出时：普通 shell 由 `kill_on_drop` 兜底，后台 shell 已脱离句柄（独立进程组），靠显式 `terminate_tree` / OS 回收兜底。
- **sync shell 可以转后台**：前台等待上限 300s（`shell::FRONT_WAIT`），到点命令未死即登记进 `BgTaskTracker` 继续跑、结果以 Steer 送回——所以一次 sync 调用也可能活得比 turn 长。前台等待期间来了当前轮可消费的用户 steer（判定与 sync 子代理转后台同口径）也会立即转后台、工具先返回说明。`timeout` 只表示命令寿命（sync 默认 3600s，background 不传则无限）。
- **会话工作目录单锚点**：shell 状态零持久化（每条命令新进程，`cd` 仅命令内生效）；跨调用的工作目录由 `set_cwd` 工具显式改写，窄写会话设置袋 `settings.cwd` 键（免 migration）——DB 是唯一真源，无内存缓存，每次执行批现查；无会话存储的环境回落会话工作目录、set_cwd 如实报错。按 `session_id` 分桶，subagent 天然隔离；fork/频道 thread 随袋继承。set_cwd 是显式 opt-in 实验特性（`[features] set_cwd` 默认关、不跟随 `all`）：未开启不注册工具、锚点注入也不发生。工具执行器（`tool_exec.rs` `run_batch`）每批开头解析一次有效 cwd 注入 `ToolExecCtx.working_dir`——批内快照（批间 set_cwd 生效），shell 与全部文件工具的相对路径共用这一锚点（SP 的 `Workspace` 行）。
- **会话删除 = 该会话的一切不要了**：`delete_session` 先 cancel 在跑 run（级联子树）+ 杀掉该会话全部后台 shell 进程树，再删 store 行。
- **cron job 归 daemon/调度器**：跨会话存活、跨重启恢复是特性，与任何会话的生命周期无关。

---

## 数据流

### 一次用户对话的完整数据流（TUI → Kernel → Provider → TUI）

```mermaid
sequenceDiagram
    autonumber
    participant User as 用户
    participant TUI as TUI (tuirealm)
    participant Client as client::KernelApi
    participant Wire as wire::WireMsg
    participant Server as server::KernelServer
    participant Coord as app::Kernel
    participant Cond as app::Conductor
    participant IB as InputBus
    participant Agent as agent::Agent
    participant MB as MessageBuffer
    participant Provider as Provider (OpenAI/Anthropic)
    participant Tools as tools::ToolRegistry
    participant EB as EventBus (PubSub)
    participant Storage as storage::StorageSet

    User->>TUI: 输入消息并发送
    TUI->>Client: send_message(blocks)
    Client->>Wire: 序列化 RequestMethod::SendMessage
    Wire->>Server: 通过 Unix Socket 发送
    Server->>Coord: 路由到 Kernel
    Coord->>Cond: 写入 InputBus
    Cond->>IB: 分发到对应 Mailbox
    IB->>Agent: Agent 从 Mailbox 取出 AgentInput::User
    Agent->>MB: 追加用户消息
    Agent->>EB: 发送 Event::User(...)
    Agent->>Provider: stream(messages, tools, config)
    Provider-->>Agent: 返回 ModelStream (SSE)
    loop Streaming
        Provider-->>Agent: ModelStreamItem::Chunk(Text/Thinking)
        Agent->>EB: Event::Model(Chunk)
        EB-->>TUI: TUI subscriber 实时接收
        TUI->>User: 渲染 streaming 文本
    end
    alt 工具调用
        Agent->>Tools: 解析 ToolCallRequest
        Agent->>EB: Event::Tool(Start)
        Tools->>Tools: 快工具按发出序依次执行 + 慢工具并发池
        Tools->>Agent: 返回 ToolOutput
        Agent->>EB: Event::Tool(End)
        Agent->>MB: 追加工具结果消息
        Agent->>Provider: 新一轮 stream
    end
    Provider-->>Agent: ModelStreamItem::Complete / ResponseMeta
    Agent->>EB: Event::Agent(Lifecycle { Stopped })
    Agent->>Cond: 发送 InternalEvent::MessageAdded
    Cond->>Storage: message_store.append()
    Storage->>Storage: JSONL 持久化
    EB-->>TUI: 最终状态事件
    TUI->>User: 渲染完整对话
```

### 关键数据流说明

1. **IPC 层**：TUI/GUI 与 daemon 通过 Unix socket 通信，使用 `wire.rs` 定义的 JSON 帧协议（版本 6）。每条请求包含 `request_id`，响应通过 `oneshot` 通道回传。事件流通过 `subscribe` 建立独立 channel，支持心跳检测（2s 间隔，6s 超时）和自动重连。
2. **事件广播**：`EventBus` 同时服务多个 subscriber：
   - **TUI subscriber**：过滤掉 `InternalEvent`，只接收 `User`/`Agent`/`Model`/`Tool`/`System` 事件。
   - **Conductor subscriber**：订阅全部事件（含 `InternalEvent`），用于消息持久化（`MessageAdded` / `MessageReplaced`）。
   - **ChannelHub subscriber**：接收特定事件用于外部渠道回复。
   - **Wire server forwarder**：不向 wire 客户端转发 `InternalEvent`（也不进 replay buffer），避免携带全量消息历史的 `MessageReplaced` 超过帧上限；历史变更由 Conductor 重发的轻量 `AgentEvent::MessageReplaced` 通知，客户端自行拉取消息。
3. **持久化**：`Conductor` 在收到 `InternalEvent::MessageAdded` 时，将消息追加到 `MessageStore`（JSONL）；`InternalEvent::MessageReplaced` 用于 compaction 后的全量替换。
4. **取消传播**：用户按 `Ctrl-C` 时，TUI 发送 `ControlCommand::Cancel`，经 `Kernel` → `Conductor` → `Agent` 的 `cancel_token`（自定义 `CancelToken`，ArcSwap 包装的可重置令牌）传播，Agent 在 `stream` 或 `tool_exec` 中检查取消状态并优雅退出。

---

## 技术栈

| 类别 | 依赖 | 用途 |
|------|------|------|
| **异步运行时** | `tokio` (full) | 异步任务、IO、定时器、channel |
| **序列化** | `serde` / `serde_json` / `serde_yaml` / `toml` | 配置、事件、IPC 的序列化/反序列化 |
| **HTTP / SSE** | `reqwest` (stream, json, multipart) / `eventsource-stream` | Provider API 调用、SSE 流式响应 |
| **数据库** | `sqlx` (sqlite, runtime-tokio, tls-rustls, migrate, chrono) | SQLite 存储（session、usage、cron 等） |
| **错误处理** | `thiserror` / `anyhow` | 结构化错误（kernel）和快速错误传播（CLI） |
| **日志/追踪** | `tracing` / `tracing-subscriber` / `tracing-appender` | 结构化日志，支持 env-filter 和文件输出 |
| **TUI 框架** | `tuirealm` / `tui-realm-stdlib` / `crossterm` | 声明式终端 UI 组件框架 |
| **GUI 框架** | `tauri` v2 + `tauri-build` + 多个官方插件 | 跨平台桌面应用 |
| **WebSocket** | `tokio-tungstenite` | 飞书实时消息推送 |
| **定时任务** | `cron` | cron 表达式解析 |
| **终端** | `portable-pty` | GUI 内置伪终端 |
| **剪贴板/图片** | `arboard` / `image` / `base64` | TUI 图片粘贴和剪贴板操作 |
| **搜索** | `nucleo` / `ignore` / `regex` / `globset` | 模糊搜索、gitignore 目录遍历、正则 |
| **HTML/网页** | `scraper` / `html2text` / `urlencoding` | 网页抓取和文本提取 |
| **网络搜索** | `duckduckgo` | DuckDuckGo 搜索工具 |
| **通知** | `notify-rust` | 跨平台桌面通知 |
| **即时通讯** | 自研 Bot API 客户端（`telegram/{api,types}.rs`）/ `lark-websocket-protobuf` | Telegram Bot 和飞书集成 |
| **ID 生成** | `ulid` / `smol_str` | 全局唯一 ID（前缀 + ULID）和短字符串优化 |
| **哈希** | `blake3` / `md5` | 文件内容校验 |
| **其他** | `chrono` / `dashmap` / `arc-swap` / `lru` / `futures` / `tokio-util` | 时间、并发映射、原子指针交换、缓存、流工具 |

---

## 设计文档索引

| 文档 | 路径 | 主题 |
|------|------|------|
| Event Bus 架构重构 | `docs/archive/event-bus-subagent-observability.md` | PubSub filter 机制、Event 结构体自描述化、`EventPayload` 拆分、TUI 动态订阅与 Subagent 实时渲染 |
| 执行计划 | `docs/archive/execution-plan-subagent-observability.md` | 上述重构的 Phase 1~4 执行计划、验收标准、风险回退策略 |

---

*文档生成基于对以下文件的实际读取：*

- `Cargo.toml`（workspace 根）
- `crates/{kernel,cli,gui,tui}/Cargo.toml`
- `crates/kernel/src/lib.rs`
- `crates/kernel/src/{agent,comms,event,types,providers,tools,storage,wire,server,client,app,config,channels,cron,task,checkpoint,permissions,compactor}/mod.rs` 或核心文件
- `crates/cli/src/main.rs`
- `crates/gui/src/main.rs`
- `crates/tui/src/lib.rs`
- `docs/design/*.md` / `docs/archive/*.md`
