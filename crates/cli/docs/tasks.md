# 任务（task）

相关：`yomi doc cron`（按时间触发）、`yomi doc sessions`。

一件事（task）加上它上面发生过的所有事（日志）。agent 和人用的是同一套命令，
人也可以直接在 GUI 的 Tasks 面板里操作。

怎么选工具：跨会话派活、需要跟踪进度与结局的事用 `task`；当前会话里拆出去
做的临时子任务用 `agent` 工具；会话之间点对点捎话用 `post_message`。

## 状态与日志

任务编号就是列表里那个 `#12`；命令里写 `12` 或 `#12` 都行。

任务五态：`open` / `blocked` / `review` / `done` / `cancelled`。`done` / `cancelled`
是终态；要重做就新建一条，body 里引用旧的。`review` 是执行方交了阶段成果或
成品、等 owner 或 creator 验收的非终态；验收通过前任务不会自己结案。

没有「进行中」这个状态：「正在做」（`running`）= 内存里有活跃 agent 正在
跑这件事（重启后无活跃 agent 即为 `false`）；日志里的「一轮开始 / 一轮结束」
只作轮次历史账。详情页的 `turns` 是跑过多少轮。

任务里有三个会话角色：

- **creator（发起方）**：创建任务时的 agent 会话；人经 GUI 或无会话终端创建
  时为无。只记录最初是谁发起的，创建后不变。
- **assignee（执行方）**：任务绑定的会话（`session_id`），谁干活。
- **owner（跟进/验收方）**：当前接收执行方评论、`review`、`done` / `blocked` /
  `cancelled` 通知的会话。建任务时不指定就跟随 creator；可用 `transfer` 改派
  或恢复跟随 creator。

日志是只追加的一条流，六种条目：

| 条目 | 谁写 | 含义 |
|---|---|---|
| 评论 | 人 / agent | 一句人话 |
| 一轮开始 | 内核 | agent 取走了输入，记下跑在哪个会话 |
| 一轮结束 | 内核 | 这一轮怎么结束的（`completed` / `cancelled` / `max_iterations` …） |
| 状态变化 | 人 / agent / 内核 | `open` / `blocked:human` / `review` / `done` / `cancelled` |
| 改绑 | 人 / agent / 内核 | 换执行会话（首次投递不记，换绑和会话被回收后重建才记） |
| 改文档 | 人 / agent | 改了标题、正文或 owner（`edited title` / `edited owner → sess_…`） |

## 命令

```bash
yomi task create "…" [--body "目标、验收、约束"] [-d 工作目录]
                    [--assignee sess_…] [--owner sess_…] [--parent 编号]
                    [--project id] [--source 标记] [--start] [--json]
yomi task list [--status open|blocked|review|done|cancelled] [--active]
               [--session [sess_…]] [--limit 50]
yomi task show <编号>                           # 状态、子任务、最近 200 条日志
yomi task comment [<编号>] "一句话"             # 长文本用 --file note.md
yomi task update <编号> [--title "…"] [--body "…"]      # 改标题/正文，不动状态
yomi task status review|done|blocked|cancelled|open [<编号>] [--note/--on/--reason]
                                                 # open 只用于把 blocked 或 review 拉回来
yomi task assign <编号> --session [sess_…] | --new      # 换执行会话（不投递）
yomi task transfer <编号> --session [sess_…] | --clear  # 换 owner（不投递）
```

`-d/--dir` 决定任务会话在哪个目录跑（与 `yomi run` 同一个含义）；不给就用
agent 的默认工作目录。`--start` 表示建完立刻交给 agent，不等第一条评论。
`--assignee`（别名 `--session`）直接指定执行会话；不给就是先建一张没绑会话
的卡，首次投递时自动新建，或由谁认领谁 `assign`（在会话里跑
`yomi task assign <编号> --session` 不带值，绑的就是自己这个会话）。
`--owner` 指定跟进/验收会话；不给则跟随 creator（人建卡且 creator 为空时，
review 与回报不推会话，只在面板里等人处理）。

`create` 默认输出一行 `#12  标题  (assignee: sess_…)`（未绑会话时为
`(open — no assignee yet)`）；`--json` 输出完整任务 JSON（含 `id`、
`session_id` 与 `owner_session_id`），方便派单脚本直接解析。agent 在会话里
创建任务时，内核会把它的会话记为发起方（creator），见下文「投递」。

`list --session` 只看一个会话挂着的事：给编号就是那个会话，不给值就是「我
这个 shell 的会话」——agent 的 shell 认 `YOMI_SESSION_ID`，人认当前目录最后
用过的会话；`--active` 只列还没结案的（`open` + `blocked` + `review`）。
`assign` / `transfer` 的 `--session` 是同一个认定。

`status open` 只对阻塞中或待验收的任务有意义：它是「问题解决了/按意见继续」，
不是把结案的任务翻回来。人、owner 或 creator 直接 `status open`（可带
`--note`）会向执行方投一条复工信封。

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

信封里的示例命令固定带上任务编号（如 `yomi task status review 12 --note "…"`），
避免同一会话挂多件任务时指代不清。轮内省略 id 仍然可用，同一会话挂着多件
未结案任务时命令会列出候选、要求显式给 id。

```bash
yomi task status review --note "三个文件都改完了，测试通过，产物在 /tmp/out"
```

交阶段成果或整体验收时写 `review`，`--note` 写交付内容、验证结果和产物路径，
它就是 owner/creator 要读的那段；整体完成且执行会话本身是 owner/creator 时
才用 `status done`。需要中途知会进展、不用等回复时，用
`yomi task comment <编号> "…"`，保持 `open`，发完在当前轮继续干。

人和脚本在终端里操作，显式给 id：

```bash
yomi task comment 7 "按 A 方案做，B 先不做"
yomi task comment 7 "先停一下，改按 C 方案"
yomi task status cancelled 7 --note "方向变了"
```

## 投递

发起方（creator）是创建任务时的 agent 会话（人经 GUI / 终端创建则无发起方）；
执行方（assignee）是任务绑定的会话；有效 owner 是显式 `owner` 会话，没指定时
回退为 creator。路由规则：

- **人 / owner / creator 写评论** = 记一笔 + 直接 steer 执行方（带任务来源）：
  执行方正在跑**同一件任务**时在下一步模型调用前注入当前轮纠偏（不中断在飞
  工具）；正在跑**别的任务**或空闲时，留在 steer 队列等空闲为该任务独立起轮
  （照常记轮次；同任务的连续评论可合并为一轮）。任务处于 `blocked` 或
  `review` 时，评论会先把状态改回 `open`，再按这条路径投递。
- **新派任务（`create --start`）与直接重开（`blocked` / `review` 任务
  `status open`）** = 记一笔 + 排队投给执行方（`User` + 任务来源）：空闲就起
  一轮，正在跑就排进队列等下一轮，逐件独立开轮。
- **执行方写评论** = 记一笔 + 通知有效 owner 会话（不记任务轮次；没有有效
  owner、或它等于执行方时不发）。
- **状态变化**（`review` / `done` / `cancelled` / `blocked`）= 记一笔 + 通知
  有效 owner（注明操作者是执行方、owner、creator、人还是第三方 agent，附
  `--note` / `--reason`；由接收方本人操作时不再回发给它）。`review` 通知会附
  「验收用 `status done` / 退回用 `comment`」的指引。
- **第三方 agent 写评论**只记账，不投递、不解封；点对点沟通请直接用
  `post_message`。
- **终态任务**的评论只留字，不唤醒、不改状态。
- **被阻塞（`blocked`）或待验收（`review`）的任务**，人或 owner/creator 一
  评论就自动回到 `open`——评论就是在回答它卡住的问题或提出修改要求。

回报只发给一个会话（有效 owner），不同时发给 creator 和 owner，避免两个会话
同时被唤醒各自回话。但 `done` 的操作权同时属于 owner 和 creator：任一方的
会话都能验收结案；人始终可以用 GUI 或终端结案。

## 收尾与验收

一轮结束不等于任务完成。执行方按结果选出口：

- 交阶段成果或成品验收：`yomi task status review --note "交付内容、验证结果、
  产物路径"` → 任务转 `review`（非终态），通知有效 owner；提交后结束本轮，
  等对方看，不要在本轮继续往下做。
- 只是中途知会进展、不需要等回复：`yomi task comment <编号> "…"`，保持
  `open`，发完在当前轮继续干。
- 确实无法继续：`yomi task status blocked --on human --reason "需要你定什么"`
  → 任务转 `blocked`。`--on` 记的是在等谁：等人拍板或给信息给 `human`，等
  另一件事先做完给 `dependency`，等机器、凭证、外部服务给 `environment`
  （缺省 `human`）。`blocked` 不收 `--note`，要说的就写在 `--reason` 里。

`done` 由 owner、creator 或人（GUI / 终端里的你）来标：
`yomi task status done --note "结论"`。普通派单里执行方直接报 `done` 会被拒绝，
并提示改用 `status review`；只有执行会话本身也是 creator 或有效 owner 时
（自派任务，或显式用 `--owner` 把执行会话设成 owner），它才可以自己 `done`。

验收通过后，owner/creator 在 `review` 上标 `done` 即结案；需要修改就用
`yomi task comment`，任务自动退回 `open` 并投给执行方；也可以显式
`status open`（限 `blocked` / `review`）。

note 可以多行：`--note $'第一行\n第二行'`。它整段显示在任务详情里。

非执行方把任务改成 `done` / `cancelled` 时，会撤回该任务在队列里还没跑的信封，
并且只在当前正在跑的那一轮属于该任务时才停轮——同一会话里排队的其他任务不受
影响。执行方自己提交 `review` 或（在自派/ owner 就是自己的情况下）报 `done`
不会触发这条取消，它这一轮本来就要正常结束。从 `blocked` 直接 `open` 重开且
没写 `--note` 时，复工信封会自动带上上次的阻塞原因；从 `review` 重开没写
`--note` 时用通用的「继续处理」。

daemon 重启或被杀会把没结束的轮次补一条「一轮结束（shutdown）」。`review`
状态不会因轮次结束被改写：它表示停在验收点，不是「正在跑」。

## 改标题和正文

`update` 只动 `--title` / `--body` 这两个字段：不改状态、不投递，跑着的那一轮
也不受影响（下一轮投递时信封里就是新内容）。结案的任务也能改——改的是文档
（标题打错了、验收条件补一句），不是历史。

每次改完在日志里留一条 `edited title` / `edited body`（一次改两样就是
`edited title, body`），时间线上看得见什么时候改的；任务也因此算「有新动静」，
会排到列表前面。owner 的变更也记在 `edited owner → …` 里，但它走 `transfer`，
不走 `update`。

## 会话

任务会话标题形如 `task · <标题>`，方便在会话列表里区分。

绑定的会话被删（手动删或长期不用被 gc）之后，下一次投递会按模板另建一个
会话、记一条改绑日志，评论照常送出去。

`assign` 是显式改绑执行会话：换到已有会话，或按模板新建一个（`--new`）。它
只改绑定、不投递——要跑起来还是写一条评论。日志里留一条 `assigned → sess_…`。
`--new` 建的会话按创建时配置重算审批等级、下限 `caution`；`--session` 换到
哪个会话就跟着那个会话的等级，任务不会成为绕过审批的口子。

`transfer` 换的是 owner（跟进/验收方），与执行会话无关：`--session` 指定新
owner（不带值就是当前 shell 的会话），`--clear` 清空显式 owner、恢复跟随
creator。它同样只改绑定、不投递、不改状态；日志记 `edited owner → sess_…`。
指定不存在的会话会直接报错，终态任务不能转让。`assign` 不会顺手改 owner，
`transfer` 也不会改执行会话。

## 子任务

`--parent <编号>` 挂到父任务下，深度上限 2（父 → 子 → 孙）。`show` 会列出
子任务；父任务结案不会连带子任务。

## GUI

侧边栏 Tasks 面板与 CLI 读同一份账本：卡片/列表两种视图，右上角能建任务
（标题、正文、工作目录、owner、是否立刻交给 agent），详情页是一条时间线
（评论 + 轮次 + 状态 + 改绑 + 改文档，最近 200 条），标题旁能改标题和正文，
头部能看和修改 owner，底部输入框写评论，按钮改状态（Block / Done / Cancel，
阻塞中或待验收的还有 Reopen）。

默认落在 Active 一格（还没结案的），Open / Blocked / Review / Done / Cancelled
各占一格。每格一页 200 条，到顶时末尾有「Load more」；`yomi task list` 仍然
列全部状态。

会话和任务之间有两个方向的跳转：宽屏会话右侧「This session」栏第一段就是本
会话的任务（最多 5 条，多出来的走「All N tasks →」），窄屏是标题旁的任务气泡
（最多 20 条），点一行就切到 Tasks 面板并打开它；抽屉头部的会话按钮点回那个
会话。

改绑执行会话只在 CLI（`yomi task assign`）；改 owner 可以用
`yomi task transfer`，也可以在详情页头部直接改。
