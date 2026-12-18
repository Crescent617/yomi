# 任务系统（task + 日志）

任务 = 一件事，日志 = 这件事上发生过的所有事。**没有 run 表**：一次执行
就是日志里 `turn_started → turn_ended` 的一段。

## 为什么

派活原来只有「往会话发一条消息」一条路：任务本身没有记录，任务与执行不
分，说过的话散在会话里。任务账本把「这件事」单独记下来，人在列表上就能
判断要不要管；说过的每句话落成日志，换一个人（或换一个 agent）接手时不用
翻聊天记录。

不设 run 表的原因：会话的 mailbox 已经提供了排队与串行（一轮一条、忙时
排队、可插话），再记一张 run 只是把这套语义抄一遍，还要维护「活跃 run
唯一」这类不变量。轮次从日志里数得出来，不需要第二个状态机。

## 数据

两张表进 `yomi.db`（`storage/task/`，迁移 v30 `task_ledger` 建表，v31
`task_creator_session` 增加发起方列，v33 `task_owner_session` 增加 owner 列）：

- `tasks`：`id`（自增主键，给人看也用它）/ `title` / `body` / `status` / `blocked_on` /
  `blocked_reason` / `blocked_at` / `parent_id` / `depth` / `session_id`（执行方
  assignee）/ `creator_session_id`（发起方，可空，创建后不变）/
  `owner_session_id`（跟进/验收方，可空；为空表示跟随 creator）/
  `template`（JSON）/ `project_id` / `working_dir` / `source` / 时间列
- `task_log`：`task_id` / `seq`（任务内自增，主键的一部分）/ `kind` /
  `author` / `body` / `session_id` / `reason` / `ref_seq`（收尾指回它关的那
  一轮）/ `created_at`

日志只追加，永不改写；`seq` 由 `MAX(seq)+1` 在同一事务里分配。视图
`task_open_turn`（有 `turn_started` 且无指回它的 `turn_ended`）只用于
轮次历史账：幂等收口与启动对账。它不参与「在不在跑」的判定。

改任务行与写日志是**一个事务**，而且每个写入只动自己那几列（`save_doc` /
`save_status` / `save_session` / `save_owner`，各自收下这次要写的日志）：进程
在中间死不会留下「状态改了、日志没写」的半截账；并发下也不会拿旧快照把别人的
列盖回去（`update` 曾能把 `done` 翻开）。结案类写入带条件——
`status NOT IN ('done','cancelled')` 才生效，并发下晚到的那次（人结案、agent
同时报 blocked）不会把 `done` 翻回去。

`kind` 六种，`author` 三种：

| kind | 谁写 | 含义 |
|---|---|---|
| `comment` | 人 / agent | 一句人话 |
| `turn_started` | 内核 | 这一轮开始了，`session_id` 是它跑在哪个会话 |
| `turn_ended` | 内核 | 这一轮结束了，`reason` 是结局 |
| `status` | 人 / agent / 内核 | 状态变化，`reason` 是新状态（`blocked:human` 这样） |
| `assign` | 人 / agent / 内核 | 改绑会话，`session_id` 是新绑的那个（绑定的会话被回收后由内核重建时也记这条） |
| `edit` | 人 / agent | 改了标题、正文或 owner，`reason` 是被改的字段或 `owner → …` |

任务编号是 `tasks.id` 的自增主键，不是 ULID：它要给人看、给人敲（`yomi task
show 12`、界面上 `#12`），31 个字符的 `task_01M9…` 在列表里挤掉标题、在聊天
里没法转述。账本只在一个 daemon 的一个库里，不需要全局唯一；代价是库重建后
编号从 1 重来，旧引用会指到别的任务。

## 状态机

task 五态：`open` / `blocked` / `review` / `done` / `cancelled`。`done` /
`cancelled` 是终态，不给 reopen（要重做就新建一条）。「Reopen」出现在
`blocked` 和 `review` 上：前者是「问题解决了，回到 open 继续」，后者是
「验收方要求修改/继续推进」；都不是把结案翻回去。

**没有 doing。** 「正在做」（列表与详情上的 `running` / `running_since`）
是纯内存状态：由 `Conductor` 实现 `TaskRuntime`，看活跃 agent 当前持有的
轮次来源（出队即认领、`Stopped` 发射时清空）。daemon 重启后没有活跃 agent，
`running` 全为 `false`，不等历史轮次收口。落库的 `turn_started` / `turn_ended`
只作轮次历史账：`last_turn` 给「跑过但没结案」用（最近一轮未收口 =
`turn_started`，已收口 = `turn_ended`），轮次数 = `turn_started` 的条数。

`blocked` 是唯一带阻塞信息的状态：`blocked_on` 说卡在谁身上
（`human` / `dependency` / `environment`），`blocked_reason` 说卡在什么上。

`review` 是执行方交了阶段成果或成品、等 owner/creator 验收的非终态：它不写
`closed_at`，进入时清掉 `blocked_*`；验收方评论会把它拉回 `open` 并投给执行方，
验收通过才标 `done`。`done` 的操作权在 owner、creator 或人（GUI/终端）手里，
普通执行方直接报 `done` 会被拒绝并提示走 `review`；执行会话本身也是 creator
或有效 owner 时（自派/显式 owner）可以直接 `done`。`review` 状态未解封前，
即使 mailbox 里还有旧的排队任务信封，`turn_started` 也会丢弃它，不起新轮。

## 投递

任务绑定一个会话（`tasks.session_id`）。第一次需要投递时按 `template`
创建一个（标题 `task · <title>`，审批等级下限 `caution`），之后一直用它。
绑定的会话被回收（手动删或 gc）时，下一次投递按模板另建一个并记一条改绑
日志——任务不会因为会话没了就永久投不出去。

| 动作 | 谁做 | 结果 |
|---|---|---|
| 写评论 | 人 / owner / creator | 记日志 + 直接 `Steer` 执行方（同任务运行中纠偏当前轮；异任务运行中或空闲时独立起轮） |
| 写评论 | 执行方 | 记日志 + 通知有效 owner 会话（无任务 origin 的 `Steer`） |
| 写评论 | 第三方 agent | 只记日志，不投递、不解封 |
| 写评论 | 终态任务 | 只记日志，不唤醒 |
| 写评论 | blocked / review 任务 | 人 / owner / creator 评论时记日志 + 自动回到 `open`（记一条 `status` 日志）+ 投递 |

新派任务（`create --start`）与直接重开（仅限 `blocked` / `review` 任务
`status open`）走普通队列（`AgentInput::User` + `Task` origin）：会话空闲就起
一轮，正在跑就排在下一轮开始前，逐件独立开轮。评论走带 `Task` origin 的
`Steer`：mailbox 运行中只把同任务评论并入当前轮，异任务评论与同来源批次留待
空闲各自独立起轮，不丢 origin、不串轮次账；发给 owner 的回报走无 origin 的
`Steer`，不污染 owner 的轮次账。完整的角色、路由表与多任务隔离规则见
`task-communication.md`。

`creator_session_id` 只记最初谁发起（人经 GUI / 无会话终端创建为空），创建后
不变；`owner_session_id` 是当前跟进/验收方，为空时跟随 creator，可用
`yomi task transfer` 改派或清空。执行方回报只发给有效 owner 一个会话；但
`done` 的权限同时属于 owner 和 creator，人始终可用 GUI/终端结案。

**先建卡、后绑会话**：`create` 不给 `--assignee` 时 `tasks.session_id` 是空的，
首次投递时按模板新建，或由谁认领就 `assign`（在会话里跑
`yomi task assign <编号> --session`，不带值绑的是自己那个会话）。`assign` 只改
执行绑定、不投递：绑完之后那个会话里的普通对话轮不是任务轮——不记
`turn_started`、`turns` 不涨、面板上也不会显示「在跑」。要正规的任务轮，让
人或 owner/creator 写一条评论（会投递，带 `origin`）。`transfer` 只改 owner，
不碰执行绑定，也不投递。

## 执行身份

`InputOrigin::Task { task_id, turn_seq }` 随 `AgentInput::User` 穿过 bus /
mailbox / turn，`AgentStatus::Stopped` 原样带回。三个用处：

- agent 取走输入时记 `turn_started`，拿到它的 `seq` 并写回来源标记
  （`TurnTracker::turn_started`，不是 spawn 时——会话已有活跃 agent 时不会
  spawn）；
- 一轮结束时记 `turn_ended`（结算器订阅 `Stopped`），**指回 `turn_seq` 那一
  轮**：同一会话连跑两轮时，前一轮晚到的收尾关它自己，既不会关掉后一轮，也
  不会因为「已经不是最新一轮」被丢掉。认不出是哪一轮（记开始那笔失败/超时）
  就不猜，留着让启动对账收拾；
- 非执行方结案时发 `AgentInput::CancelTask { task_id }`（发往内存中正在跑
  该任务的会话、mailbox 里还有该任务未消费信封的会话，以及当前绑定会话）：
  只撤回该任务的排队信封，且仅在在跑轮次属于该任务时停轮，保留同会话其他
  任务的排队项。

**身份看调用方**：agent 的 shell 带着内核注入的 `YOMI_SESSION_ID`，人从终端
敲命令没有；「带着它、且这个 daemon 认得那个会话」= agent 写的。子代理
（subagent）归到它的父会话：子代理代报评论或结案等同父会话本人操作。不看
命令里给没给 id，也不看任务绑定在哪个会话（`assign` 之后 agent 自己的命令
仍算 agent）。`SessionTasks` 只用来在轮次收口之后回查「说的是哪件事」，它回
`null` 表示这个 daemon 不认识该会话。

## 兜底

`Stopped` 不是可靠信号：

1. daemon 被 SIGKILL / OOM → 启动对账把「开着、且早于进程启动」的轮次
   补一条 `turn_ended(shutdown)`
   （`tasks::reconcile_at_startup`）。只有**独占 data_dir 的进程**（持 daemon
   锁的那个）做这件事：`yomi tui` 本地模式与 daemon 共用库，它对账会把
   daemon 正在跑的轮次标成中断。
2. 事件帧被丢弃 / 队列超时 → 那一轮停在 `turn_started`，下次启动由第 1 条
   收拾。不做运行期超时兜底。

mailbox 被清（`/stop`、撤条目）不需要额外记账：输入还没被取走就没有
`turn_started`，日志里只剩那条评论，本来就如实反映「没跑」。

## 命令

每个子命令只干一件事。命令面（参数、默认值、示例）只有一份，随二进制走：
`yomi doc tasks`（源文件 `crates/cli/docs/tasks.md`）；这里只记会影响设计的黑
线：`assign` 只改执行绑定、不投递，`transfer` 只改 owner、不投递，
`status open` 只用于把 `blocked` / `review` 拉回来。

**轮内不需要 id。** 内核给 shell 注入 `YOMI_SESSION_ID`（已有），
`comment` / `status` 缺 task id 时用 `TaskCurrent` 回查「这个会话在说哪件
事」：先看 `running`（内存中正在跑的那件），轮次收口之后退到 `bound`
（本会话绑着、还没结案的任务）里唯一的那件。同一会话挂着多件时命令列出候选、
要求显式给 id。

信封里，本轮触发的那条评论（或重开说明）单独列在「这一轮的输入」，更早的
评论按旧 → 新排在后面，每条压成一行（多行会把列表的破折号打断）。

账本故意不进系统提示：它要说的事全部随 `[task #N]` 信封逐轮到达，而系统提示
讲的是「agent 怎么工作」这类长期不变的东西。一条规则只写一处，政策变了不会
出现两版说法。

信封示例命令固定带 `#id`（同会话多任务不歧义），并附
`yomi task list --session --active`；note 是给人读的结论（几行都行，与评论
同一个 2000 字上限），长材料写文件、note 里给路径。信封与投递路由的原文在
`tasks/notify.rs`。

## 界面

面板与 CLI 读同一份账本，看得见的功能面见 `yomi doc tasks`；这里只记设计约束：

- 每格的任务由后端筛（`TaskFilter::active_only` / `status`），列表条数不被结案
  的任务占掉；格上那个数字来自一次按状态分组的计数（`TaskStore::counts`），与
  列表的条数上限无关。搜索只在当前这一格的结果里找。
- 一次取 200 条；到顶时列表末尾给「Load more」，把上限加一页重取——顺序在后端
  且稳定，重取等价于翻页，所以没做游标。抽屉展开时这一行不折行：格子横向滚动。
- 面板里的状态按钮与 CLI 的 `status` 同一条路径（写日志、非执行方结案定向停该任务轮次、
  评论能重开）；建任务时 `source` 记 `gui`。`review` 卡在 Active 和 Review 两格
  都能看到，按钮是 Reopen / Done / Cancel；抽屉头部显示并允许修改 owner。
- 账本变更由中央通知监听器计数（`taskRevision`），面板与会话气泡都看这个计数
  重拉，不在各自组件里重复 `listen` 同一个事件。

会话与任务互相跳转两处：

- 宽屏会话右侧的「This session」栏第一段列出绑定在当前会话上、还没结案的任务
  （`TaskFilter::bound_to` + `active_only`，最多 5 条，多出来的折到 Tasks 面板），
  点一行切到 Tasks 面板并打开它的详情；窄屏是标题旁的任务气泡（最多 20 条，
  没有这类任务时不出现）。
- 抽屉头部的会话按钮点回那个会话。

## 不做

- 没有 attempt 上限、没有 daemon 级并发上限：会话本身串行，重复催只是排队。
- 没有自动重试：失败的事实留在日志里，要不要再跑是人（或 cron）的决定。
- 没有 run 级的 token 记账：用量仍挂在会话上。
- 子任务只有 `parent_id`（深度上限 2），父状态不联动子。
- 改文档只记「改了哪几项」，不留旧值：日志是事件流，不是版本库。
- 字数在写入口卡死（标题 60 / 正文 800 / 评论 2000），信封不再二次截断：账本
  存指针，材料放任务工作目录里的文件。
- GUI 没有改执行绑定的入口：`assign` 只在 CLI，面板里的会话按钮只负责跳到对话；
  owner 可在面板查看/修改，`transfer` 的 CLI 入口与之等价。
