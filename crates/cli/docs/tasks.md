# 任务（task）

相关：`yomi doc cron`（按时间触发）、`yomi doc sessions`。

一件事（task）加上它上面发生过的所有事（日志）。agent 和人用的是同一套命令，
人也可以直接在 GUI 的 Tasks 面板里操作。

## 状态与日志

任务编号就是列表里那个 `#12`；命令里写 `12` 或 `#12` 都行。

任务四态：`open` / `blocked` / `done` / `cancelled`。`done` / `cancelled`
是终态；要重做就新建一条，body 里引用旧的。

没有「进行中」这个状态：「正在做」= 有一轮开了还没收口。详情页的 `turns`
是跑过多少轮。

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
                    [--session sess_…] [--parent 编号] [--project id]
                    [--source 标记] [--start]
yomi task list [--status open|blocked|done|cancelled] [--active]
               [--session [sess_…]] [--limit 50]
yomi task show <编号>                           # 状态、子任务、最近 200 条日志
yomi task comment [<编号>] "一句话"              # 长文本用 --file note.md
yomi task update <编号> [--title "…"] [--body "…"]      # 改标题/正文，不动状态
yomi task status done|blocked|cancelled|open [<编号>] [--note/--on/--reason]
                                                 # open 只用于把 blocked 拉回来
yomi task assign <编号> --session [sess_…] | --new      # 换绑会话（不投递）
```

`-d/--dir` 决定任务会话在哪个目录跑（与 `yomi run` 同一个含义）；不给就用
agent 的默认工作目录。`--start` 表示建完立刻交给 agent，不等第一条评论。
`create` 不给 `--session` 就是先建一张没绑会话的卡：谁认领谁 `assign`
（在会话里跑 `yomi task assign <编号> --session` 不带值，绑的就是自己这个
会话）。

`--session` 只看一个会话挂着的事：给编号就是那个会话，不给值就是「我这个
shell 的会话」——agent 的 shell 认 `YOMI_SESSION_ID`，人认当前目录最后用过
的会话；`--active` 只列还没结案的。`assign` 的 `--session` 是同一个认定。

`status open` 只对阻塞中的任务有意义：它是「问题解决了，回到 open 继续」，
不是把结案的任务翻回来。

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
`comment` / `status` 缺 task id 就用它回查「这个会话在说哪件事」：先看挂着
未收口轮次的那件；轮次刚收口、agent 还在接着说时，退到本会话唯一挂着的
那件。会话不在这个 daemon 里（比如脚本拿了别的环境的 `YOMI_SESSION_ID`）时
按人处理，并且要求显式给 id。

身份只看**调用方是谁**：带着 `YOMI_SESSION_ID`、而且这个 daemon 认得那个
会话，就是 agent 写的；否则算人。判据与取舍见 `docs/design/task-system.md`。

```bash
yomi task status done --note "三个文件都改完了，测试通过"
```

信封只催状态流转，不催评论：结论写进 `--note`，它就是人要读的那段；中间的
进展想要留痕再自己补 `yomi task comment`。

人和脚本在终端里操作，显式给 id：

```bash
yomi task comment 7 "按 A 方案做，B 先不做"
yomi task status cancelled 7 --note "方向变了"
```

## 投递

- 人写评论 = 记一笔 + 给任务的会话投一条消息。会话空闲就起一轮，正在跑就
  排在下一轮。
- agent 写评论只记账，不投递。
- 终态任务的评论只留字，不唤醒。
- 被阻塞（`blocked`）的任务，人一评论就自动回到 `open`——评论就是在回答它
  卡住的那个问题。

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

人在终态之前都可以改状态；人把任务改成 `done` / `cancelled` 时会停掉正在跑的
那一轮（agent 在轮内自己报 `done` 不停：它这一轮本来就要结束）。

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
