# 任务（task）

相关：`yomi doc cron`（按时间触发）、`yomi doc sessions`。

一件事（task）加上它上面发生过的所有事（日志）。agent 和人用的是同一套命令，
人也可以直接在 GUI 的 Tasks 面板里操作。

怎么选工具：跨会话派活、需要跟踪进度与结局的事用 `task`；当前会话里拆出去
做的临时子任务用 `agent` 工具；会话之间点对点捎话用 `post_message`。

## 状态与日志

任务编号就是列表里那个 `#12`；命令里写 `12` 或 `#12` 都行。

任务四态：`open` / `blocked` / `done` / `cancelled`。`done` / `cancelled`
是终态；要重做就新建一条，body 里引用旧的。

没有「进行中」这个状态：「正在做」（`running`）= 内存里有活跃 agent 正在
跑这件事（重启后无活跃 agent 即为 `false`）；日志里的「一轮开始 / 一轮结束」
只作轮次历史账。详情页的 `turns` 是跑过多少轮。

日志是只追加的一条流，六种条目：

| 条目 | 谁写 | 含义 |
|---|---|---|
| 评论 | 人 / agent | 一句人话 |
| 一轮开始 | 内核 | agent 取走了输入，记下跑在哪个会话 |
| 一轮结束 | 内核 | 这一轮怎么结束的（`completed` / `cancelled` / `max_iterations` …） |
| 状态变化 | 人 / agent / 内核 | `open` / `blocked:human` / `done` / `cancelled` |
| 改绑 | 人 / agent / 内核 | 换到哪个会话（首次投递不记，换绑和会话被回收后重建才记） |
| 改文档 | 人 / agent | 改了标题还是正文（`edited title, body`） |

## 命令

```bash
yomi task create "…" [--body "目标、验收、约束"] [-d 工作目录]
                    [--assignee sess_…] [--parent 编号] [--project id]
                    [--source 标记] [--start] [--json]
yomi task list [--status open|blocked|done|cancelled] [--active]
               [--session [sess_…]] [--limit 50]
yomi task show <编号>                           # 状态、子任务、最近 200 条日志
yomi task comment [<编号>] "一句话"             # 长文本用 --file note.md
yomi task update <编号> [--title "…"] [--body "…"]      # 改标题/正文，不动状态
yomi task status done|blocked|cancelled|open [<编号>] [--note/--on/--reason]
                                                 # open 只用于把 blocked 拉回来
yomi task assign <编号> --session [sess_…] | --new      # 换绑会话（不投递）
```

`-d/--dir` 决定任务会话在哪个目录跑（与 `yomi run` 同一个含义）；不给就用
agent 的默认工作目录。`--start` 表示建完立刻交给 agent，不等第一条评论。
`--assignee`（别名 `--session`）直接指定执行会话；不给就是先建一张没绑会话
的卡，首次投递时自动新建，或由谁认领谁 `assign`（在会话里跑
`yomi task assign <编号> --session` 不带值，绑的就是自己这个会话）。

`create` 默认输出一行 `#12  标题  (assignee: sess_…)`（未绑会话时为
`(open — no assignee yet)`）；`--json` 输出完整任务 JSON（含 `id` 与
`session_id`），方便派单脚本直接解析。agent 在会话里创建任务时，内核会把
它的会话记为发起方（creator），见下文「投递」。

`list --session` 只看一个会话挂着的事：给编号就是那个会话，不给值就是「我
这个 shell 的会话」——agent 的 shell 认 `YOMI_SESSION_ID`，人认当前目录最后
用过的会话；`--active` 只列还没结案的。`assign` 的 `--session` 是同一个认定。

`status open` 只对阻塞中的任务有意义：它是「问题解决了，回到 open 继续」，
不是把结案的任务翻回来。人或发起方直接 `status open`（可带 `--note`）会向
执行方投一条复工信封。

`list` 按最近动静新 → 旧排（评论、轮次、状态变化都算动静），时刻相同的按编号
倒序；默认最多 50 条，到量会说明还有更多。

## 写进去多少字

标题 60 字、正文 800 字、评论与状态说明（`--note` / `--reason`）2000 字上限，
超了直接报错，报错里会提示把长材料写进文件、只在账本里留路径。

理由是正文每一轮都会整段进信封：账本存的是「要做的事」和指向细节的指针，材料
放在任务的工作目录里——那个目录就是 agent 跑命令的地方，它读得到。GUI 的建任务
和改文档框里，标题和正文旁边直接显示字数。

## 轮内与轮外

agent 在任务轮次里跑命令时，内核已经注入了 `YOMI_SESSION_ID`，
`comment` / `status` 缺 task id 就用它回查「这个会话在说哪件事」：先看当前
正在跑的那件（内存活跃轮次）；轮次刚收口、agent 还在接着说时，退到本会话
唯一挂着的那件。身份只看调用方：带着 `YOMI_SESSION_ID` 且本 daemon 认得该
会话就是 agent（子代理归到父会话，归属、回报与取消都按父会话算），否则按人
处理、要求显式给 id。

信封里的示例命令固定带上任务编号（如 `yomi task status done 12 --note "…"`），
避免同一会话挂多件任务时指代不清。轮内省略 id 仍然可用，同一会话挂着多件
未结案任务时命令会列出候选、要求显式给 id。

```bash
yomi task status done --note "三个文件都改完了，测试通过"
```

结论写进 `--note`，它就是人要读的那段；需要向发起方提问或汇报进展时，用
`yomi task comment <编号> "…"`。

人和脚本在终端里操作，显式给 id：

```bash
yomi task comment 7 "按 A 方案做，B 先不做"
yomi task comment 7 "先停一下，改按 C 方案"
yomi task status cancelled 7 --note "方向变了"
```

## 投递

发起方（creator）是创建任务时的 agent 会话（人经 GUI / 终端创建则无发起方）；
执行方（assignee）是任务绑定的会话。路由规则：

- **人 / 发起方写评论** = 记一笔 + 直接 steer 执行方（带任务来源）：执行方
  正在跑**同一件任务**时在下一步模型调用前注入当前轮纠偏（不中断在飞工具）；
  正在跑**别的任务**或空闲时，留在 steer 队列等空闲为该任务独立起轮（照常
  记轮次；同任务的连续评论可合并为一轮）。
- **新派任务（`create --start`）与直接重开（`blocked` 任务 `status open`）**
  = 记一笔 + 排队投给执行方（`User` + 任务来源）：空闲就起一轮，正在跑就
  排进队列等下一轮，逐件独立开轮。
- **执行方写评论** = 记一笔 + 通知发起方会话（不记任务轮次；发起方为空或等于
  执行方时不发）。
- **状态变化**（`done` / `cancelled` / `blocked`）= 记一笔 + 通知发起方（注明
  操作者是执行方、人还是第三方 agent，附 `--note` / `--reason`；由发起方本人
  操作时不再回发给它）。
- **第三方 agent 写评论**只记账，不投递、不解封；点对点沟通请直接用
  `post_message`。
- **终态任务**的评论只留字，不唤醒、不改状态。
- **被阻塞（`blocked`）的任务**，人或发起方一评论就自动回到 `open`——评论就是
  在回答它卡住的那个问题。

## 收尾

agent 必须在轮内声明结局，否则任务停在 `open`，日志里只留下「一轮结束
（completed）」：

- `yomi task status done --note "结论"` → 任务转 `done`
- `yomi task status blocked --on human --reason "需要你定什么"` → 任务转
  `blocked`。`--on` 记的是在等谁，判据是「解开它需要什么」：等一个人拍板或
  给信息给 `human`，等另一件事先做完给 `dependency`，等机器、凭证、外部服务
  给 `environment`（缺省 `human`）。`blocked` 不收 `--note`，要说的就写在
  `--reason` 里——它同时进日志，之后重开也翻得到。

note 可以多行：`--note $'第一行\n第二行'`。它整段显示在任务详情里。

非执行方（人或发起方等）在终态之前都可以改状态；非执行方把任务改成
`done` / `cancelled` 时，会撤回该任务在队列里还没跑的信封，并且只在当前正在
跑的那一轮属于该任务时才停轮——同一会话里排队的其他任务不受影响（执行方在
轮内自己报 `done` 不停：它这一轮本来就要结束）。从 `blocked` 直接 `open`
重开且没写 `--note` 时，复工信封会自动带上上次的阻塞原因。

daemon 重启或被杀会把没结束的轮次补一条「一轮结束（shutdown）」。

## 改标题和正文

`update` 只动 `--title` / `--body` 这两个字段：不改状态、不投递，跑着的那一轮
也不受影响（下一轮投递时信封里就是新内容）。结案的任务也能改——改的是文档
（标题打错了、验收条件补一句），不是历史。

每次改完在日志里留一条 `edited title` / `edited body`（一次改两样就是
`edited title, body`），时间线上看得见什么时候改的；任务也因此算「有新动静」，
会排到列表前面。

## 会话

任务会话标题形如 `task · <标题>`，方便在会话列表里区分。

绑定的会话被删（手动删或长期不用被 gc）之后，下一次投递会按模板另建一个
会话、记一条改绑日志，评论照常送出去。

`assign` 是显式改绑：换到已有会话，或按模板新建一个（`--new`）。它只改绑定、
不投递——要跑起来还是写一条评论。日志里留一条 `assigned → sess_…`。`--new`
建的会话按创建时配置重算审批等级、下限 `caution`；`--session` 换到哪个会话就
跟着那个会话的等级，任务不会成为绕过审批的口子。

## 子任务

`--parent <编号>` 挂到父任务下，深度上限 2（父 → 子 → 孙）。`show` 会列出
子任务；父任务结案不会连带子任务。

## GUI

侧边栏 Tasks 面板与 CLI 读同一份账本：卡片/列表两种视图，右上角能建任务
（标题、正文、工作目录、是否立刻交给 agent），详情页是一条时间线（评论 +
轮次 + 状态 + 改绑 + 改文档，最近 200 条），标题旁能改标题和正文，底部输入框
写评论，按钮改状态（Block / Done / Cancel，阻塞中的还有 Reopen）。

默认落在 Active 一格（还没结案的），Open / Blocked / Done / Cancelled 各占一格。
每格一页 200 条，到顶时末尾有「Load more」；`yomi task list` 仍然列全部状态。

会话和任务之间有两个方向的跳转：宽屏会话右侧「This session」栏第一段就是本
会话的任务（最多 5 条，多出来的走「All N tasks →」），窄屏是标题旁的任务气泡
（最多 20 条），点一行就切到 Tasks 面板并打开它；抽屉头部的会话按钮点回那个
会话。

改绑会话只在 CLI（`yomi task assign`）。
