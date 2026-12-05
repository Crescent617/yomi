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

两张表进 `yomi.db`（`storage/task/`，迁移 v30 `task_ledger`）：

- `tasks`：`id`（自增主键，给人看也用它）/ `title` / `body` / `status` / `blocked_on` /
  `blocked_reason` / `blocked_at` / `parent_id` / `depth` / `session_id` /
  `template`（JSON）/ `project_id` / `working_dir` / `source` / 时间列
- `task_log`：`task_id` / `seq`（任务内自增，主键的一部分）/ `kind` /
  `author` / `body` / `session_id` / `reason` / `ref_seq`（收尾指回它关的那
  一轮）/ `created_at`

日志只追加，永不改写；`seq` 由 `MAX(seq)+1` 在同一事务里分配。「还没收口的
轮次」是读侧的核心定义（在跑 = 有它），四处查询要用，建成视图
`task_open_turn`，只有一份定义。

改任务行与写日志是**一个事务**（`TaskStore::save_task` 收下这次要写的日志）：
进程在中间死不会留下「状态改了、日志没写」的半截账。结案类写入带条件——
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
| `edit` | 人 / agent | 改了标题或正文，`reason` 是被改的字段 |

任务编号是 `tasks.id` 的自增主键，不是 ULID：它要给人看、给人敲（`yomi task
show 12`、界面上 `#12`），31 个字符的 `task_01M9…` 在列表里挤掉标题、在聊天
里没法转述。账本只在一个 daemon 的一个库里，不需要全局唯一；代价是库重建后
编号从 1 重来，旧引用会指到别的任务。

## 状态机

task 四态：`open` / `blocked` / `done` / `cancelled`。`done` / `cancelled`
是终态，不给 reopen（要重做就新建一条）。「Reopen」只出现在 `blocked` 上：
它是「这个问题解决了，回到 open 继续」，不是把结案翻回去。

**没有 doing。** 「正在做」= 有一轮开了还没收口（`turn_started` 在、且没有
一条指回它的 `turn_ended`）。列表上的 `running` 就是它；`last_turn` 给「跑过
但没结案」用（还在跑 = `turn_started`，跑过且没有开着的 = `turn_ended`）。
轮次数 = `turn_started` 的条数。

`blocked` 是唯一带附加字段的状态：`blocked_on` 说卡在谁身上
（`human` / `dependency` / `environment`），`blocked_reason` 说卡在什么上。

## 投递

任务绑定一个会话（`tasks.session_id`）。第一次需要投递时按 `template`
创建一个（标题 `task · <title>`，审批等级下限 `caution`），之后一直用它。
绑定的会话被回收（手动删或 gc）时，下一次投递按模板另建一个并记一条改绑
日志——任务不会因为会话没了就永久投不出去。

| 动作 | 谁做 | 结果 |
|---|---|---|
| 写评论 | 人 | 记日志 + 投一条 `AgentInput::User`（`origin: Task { task_id, turn_seq }`） |
| 写评论 | agent | 只记日志，不投递（它自己在跑，投递会自激） |
| 写评论 | 终态任务 | 只记日志，不唤醒 |
| 写评论 | blocked 任务 | 记日志 + 自动回到 `open`（记一条 `status` 日志）+ 投递 |

投递走普通队列：会话空闲就起一轮，正在跑就排在下一轮开始前。想插进当前
这一轮，用 `yomi session send --steer`（那是聊天面板的能力，不在任务面板）。
任务信封不参与 steer 提升——steer 不带 origin，提升后这一轮结束收不了口。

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
- 人结案时向那一轮所在的会话发 `Cancel`（看 `turn_started` 记的会话，不是
  任务当前绑定的会话——`assign` 之后旧会话上的轮次也要停得掉）。

**身份看调用方**：agent 的 shell 带着内核注入的 `YOMI_SESSION_ID`，人从终端
敲命令没有；「带着它、且这个 daemon 认得那个会话」= agent 写的。不看命令里给
没给 id，也不看任务绑定在哪个会话（`assign` 之后 agent 自己的命令仍算 agent）。
`SessionTasks` 只用来在轮次收口之后回查「说的是哪件事」，它回 `null` 表示这个
daemon 不认识该会话。

## 兜底

`Stopped` 不是可靠信号：

1. daemon 被 SIGKILL / OOM → 启动对账把「开着、且早于进程启动」的轮次
   补一条 `turn_ended(shutdown)`
   （`tasks::reconcile_at_startup`）。只有**独占 data_dir 的进程**（持 daemon
   锁的那个）做这件事：`yomi tui` 本地模式与 daemon 共用库，它对账会把
   daemon 正在跑的轮次标成中断。
2. 事件帧被丢弃 / 队列超时 → 那一轮停在 `turn_started`，下次启动由第 1 条
   收拾。不做运行期超时兜底（P1 再谈）。

mailbox 被清（`/stop`、撤条目）不需要额外记账：输入还没被取走就没有
`turn_started`，日志里只剩那条评论，本来就如实反映「没跑」。

## 命令

每个子命令只干一件事：

```bash
yomi task create "…" [--body "…"] [-d …] [--session …] [--parent …] [--start]
yomi task list [--status blocked] [--active] [--session [sess_…]] [--limit 50]
yomi task show <编号>                     # 状态、子任务、最近 200 条日志
yomi task comment [<编号>] "一句话" [--file note.md]
yomi task update <编号> [--title "…"] [--body "…"]
yomi task status done|blocked|cancelled|open [<编号>] [--note/--on/--reason]
yomi task assign <编号> --session sess_… | --new
```

**轮内不需要 id。** 内核给 shell 注入 `YOMI_SESSION_ID`（已有），
`comment` / `status` 缺 task id 时用 `TaskCurrent` 回查「这个会话在说哪件
事」：先看 `running`（挂着未收口轮次的那件），轮次收口之后退到 `bound`
（本会话绑着、还没结案的任务）里唯一的那件。同一会话挂着多件时命令列出候选、
要求显式给 id。

**身份看调用方。** 带着 `YOMI_SESSION_ID` 且本 daemon 认得该会话 = agent，
否则是人。错法踩过两次：拿「命令里给没给 id」当身份（信封里印着任务 id，agent 顺手带上时被记成
人，它自己的 `status done` 于是把这一轮取消掉）；用「任务是否绑在本会话」当
身份（agent 把任务 `assign` 走之后，它自己的命令又变回人了）。

信封里，人刚写的那条评论单独列在「这一轮的输入」，更早的评论按旧 → 新
排在后面，并说明这一页只看日志——回复正文不进账本。

账本故意不进系统提示：它要说的事全部随 `[task #N]` 信封逐轮到达，而系统提示
讲的是「agent 怎么工作」这类长期不变的东西。一条规则只写一处，政策变了不会
出现两版说法。

agent 在信封里只被告知状态流转：进展不催它写评论，结论就写在 `--note` 里，
账本里少一半重复。note 是给人读的结论，几行都行；长材料写文件、note 里给路径。

```bash
yomi task status done --note "结论"
yomi task status blocked --on human --reason "需要你定什么"
```

## 界面

侧边栏 Tasks 面板与 CLI 读同一份账本：卡片/列表两种视图，右上角能建任务
（标题、正文、工作目录、是否立刻交给 agent，`source` 记 `gui`），点开是一条
时间线（评论 + 轮次 + 状态 + 改绑 + 改文档，最近 200 条，抽屉上会注明窗口），底部输入
框写评论，按钮改状态（Block / Done / Cancel，阻塞中的还有 Reopen），状态副作用
与 CLI 的 `status` 完全一致（写日志、人结案会停那一轮、评论能重开）。

标签页按「还没结案 / 四个状态」分格，默认落在 Active（open + blocked）：

```
Active    Open    Blocked    Done    Cancelled
```

每格的任务由后端筛（`TaskFilter::active_only` / `status`），列表
条数不被结案的任务占掉；格上那个数字来自一次按状态分组的计数
（`TaskStore::counts`），与列表的条数上限无关。搜索只在当前这一格的结果里找。

一次取 200 条；到顶时列表末尾给「Load more」，把上限加一页重取——顺序在后端
且稳定，重取等价于翻页，所以没做游标。抽屉展开时这一行不折行：格子横向滚动。

会话与任务互相跳转两处：

- 会话右上角的气泡栏有一个任务气泡，列出绑定在当前会话上、还没结案的任务
  （`TaskFilter::bound_to` + `active_only`），点一行切到 Tasks 面板并打开它的
  详情；没有这类任务时气泡不出现。
- 抽屉头部的会话按钮点回那个会话。

账本变更由中央通知监听器计数（`taskRevision`），面板与会话气泡都看这个计数
重拉，不在各自组件里重复 `listen` 同一个事件。

## 不做

- 没有 attempt 上限、没有 daemon 级并发上限：会话本身串行，重复催只是排队。
- 没有自动重试：失败的事实留在日志里，要不要再跑是人（或 cron）的决定。
- 没有 run 级的 token 记账：用量仍挂在会话上。
- 子任务只有 `parent_id`（深度上限 2），父状态不联动子。
- 改文档只记「改了哪几项」，不留旧值：日志是事件流，不是版本库。
- 字数在写入口卡死（标题 60 / 正文 800 / 评论 2000），信封不再二次截断：账本
  存指针，材料放任务工作目录里的文件。
- GUI 没有改绑入口：`assign` 只在 CLI，面板里的会话按钮只负责跳到对话。
