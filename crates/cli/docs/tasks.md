# 任务（task）

相关：`yomi doc cron`（按时间触发）、`yomi doc sessions`。

一件事（task）加上它上面发生过的所有事（日志）。agent 和人用的是同一套命令，
人也可以直接在 GUI 的 Tasks 面板里操作。

怎么选工具：跨会话派活、需要跟踪进度与结局的事用 `task`；当前会话里拆出去
做的临时子任务用 `agent` 工具；会话之间点对点捎话用 `post_message`。

这套权限是**协作护栏，不是安全沙箱**：它防止守规矩的模型和脚本误关单、提前
交差或越权解封；本机进程仍可显式不传会话身份运行命令。因此**省略 id、裸
`--session` 这类便利写法只在明确属于自己的场景用**，下面各节写清了边界。

## 状态与角色

任务编号就是列表里那个 `#12`；命令里写 `12` 或 `#12` 都行。

任务五态：`open` / `blocked` / `review` / `done` / `cancelled`。

- `review`：执行方交了阶段成果或成品，等 owner / creator / 人验收的非终态。
  验收通过才标 `done`，不会自己结案；在 `review` 期间，未解封的旧排队信封不会起新轮
  （丢弃并在时间线记一条系统说明评论，`blocked` 暂停态同样处理）。
- `done`：验收结案。只有 owner、creator 或人（无会话身份的调用）能标；**只有人**
  能带原因把它重开回 `open`（`status open <编号> --note "原因"`），agent 不能重开 `done`。
- `cancelled`：取消结案，**对所有人都不可逆**（人和 agent 都不能重开）。
- 已结案任务上的评论只记账，不改状态、不唤醒任何会话。

没有「进行中」这个状态：「正在做」（`running`）= 内存里有活跃 agent 正在
跑这件事（重启后无活跃 agent 即为 `false`）；日志里的「一轮开始 / 一轮结束」
只作轮次历史账。详情里的 `turns` 是跑过的轮数，`running_sessions`（详情 JSON）
列出当前持有本任务活跃轮次的会话。

三个会话角色：

- **creator（发起方）**：创建任务时的 agent 会话（子代理归到父会话）；人经 GUI
  或无会话终端创建时为无。创建后不变。creator 不只是一个历史标签：它保留
  `done` 验收权、评论解封权和改派权。
- **assignee（执行方）**：任务绑定的执行会话（字段 `session_id`），谁干活。可用
  `assign` 改绑。执行方本人（以及改绑后仍持有本任务未收口轮次的旧执行会话）
  可以交 `review`、报 `blocked`、写进展评论留档，但普通执行方不能直接标 `done`。
- **owner（跟进/验收方）**：当前接收执行方 `review`、`blocked`、结案与解封知会等通知的会话
  （执行方普通评论不推送唤醒它，只留在任务里供查看）。
  建任务时不指定（或 `--owner` 留空）就跟随 creator；用 `yomi task set-owner` 改派
  或 `--clear` 恢复跟随 creator。有效 owner = 显式 `owner_session_id`（非空时），
  否则 `creator_session_id`。**owner 必须是顶层会话**（不能是 `sub_…` 子代理会话）。

日志是只追加的一条流，六种条目：

| 条目     | 谁写              | 含义                                                                                        |
| -------- | ----------------- | ------------------------------------------------------------------------------------------- |
| 评论     | 人 / agent / 系统 | 一句人话（系统也会写 owner 断链说明）                                                       |
| 一轮开始 | 内核              | agent 取走了输入，记下跑在哪个会话                                                          |
| 一轮结束 | 内核              | 这一轮怎么结束的（`completed` / `cancelled` / `max_iterations` …）                          |
| 状态变化 | 人 / agent / 内核 | `open` / `blocked:human` / `review` / `done` / `cancelled`，`body` 存 `--note` / `--reason` |
| 改绑     | 人 / agent / 内核 | 换执行会话（首次投递不记，换绑和会话被回收后重建才记）                                      |
| 改文档   | 人 / agent        | 改了标题、正文或 owner（`edited title` / `edited owner → sess_…`）                          |

## 权限速查（调用方 → 能做什么）

调用方身份只看 `caller_session_id`（CLI 自动传 `$YOMI_SESSION_ID`）：会话在
本 daemon 存在就是 agent（子代理归属到父会话 `actor`，同时 `is_assignee` 也认
子代理本身）；不传会话身份才是人。**传了已删除/不存在的会话 id 会直接报错**
（fail-closed），不会把你当人放行，也不会把状态改掉。

| 动作                                     | 允许谁（除「人」外指会话角色）                                  | 被拒绝的情况                                                            |
| ---------------------------------------- | --------------------------------------------------------------- | ----------------------------------------------------------------------- |
| `status review` / `status blocked`       | 执行方（含改绑后仍有本任务未收口轮的旧执行会话）、人            | 纯第三方 agent                                                          |
| `status done`                            | 有效 owner、creator、人                                         | 普通执行方（除非它自己也是有效 owner 或 creator）、第三方 agent         |
| `status cancelled`                       | 执行方、owner、creator、人                                      | 纯第三方 agent                                                          |
| `status open`（从 `blocked` / `review`） | owner、creator、assignee、人                                    | 纯第三方 agent；当前不在 `blocked`/`review` 时                          |
| `status open`（从 `done` 重开）          | 仅限人，且 `--note` 必填非空原因                                | 一切 agent（含 owner/creator）；`cancelled` 永远不可重开                |
| `comment` 触发解封                       | 人，或不是执行方本人的 owner / creator                          | 第三方 agent 不解封；执行方本人评论只记账不解封                         |
| `assign`（改执行方）                     | 相关方（执行方 / owner / creator / 人）；未绑会话的卡允许自认领 | 纯第三方 agent 改绑别人已绑定的任务                                     |
| `set-owner`（改 owner）                  | 当前有效 owner、creator、人                                     | 执行方自封 owner、第三方改派、目标为子代理会话或不存在会话、空白会话 id |

并发冲突保护：改状态（`status` 以及评论触发解封）在事务里带乐观并发守卫——
如果你读快照之后别人写了新评论、改了状态或改了绑定，晚到的状态写入不会覆盖
对方，而是报错 `task ... changed concurrently (now ...); reload it and retry`
（终态冲突报 `was closed meanwhile`）。遇到这个错先 `yomi task show <编号>` 重读
最新状态与日志，再决定下一步。`comment` 触发解封时遇并发冲突会自动重读重试一次；
第二次仍冲突会先把评论记账保住，再报 `comment saved, but task ... changed concurrently`
——这时**不要原样重发同一条评论**，先 `task show` 看状态，必要时再补 `status open`。
内核自己的轮次开始/结束日志与系统说明评论不算冲突（系统说明只进时间线，不顶并发冲突、不进信封评论窗口、不顶列表最近动静）。

## 命令

```bash
yomi task create "…" [--body "目标、验收、约束"] [-d 工作目录]
                    [--assignee sess_…] [--owner sess_…] [--parent 编号]
                    [--project id] [--source 标记] [--start] [--json]
yomi task list [--status open|blocked|review|done|cancelled] [--active]
               [--session [sess_…]] [--limit 50]
yomi task show <编号>                           # 状态、子任务、最近 200 条日志
yomi task comment <编号> "一句话"               # 轮内可省编号；长文本用 --file note.md
yomi task update <编号> [--title "…"] [--body "…"]      # 改标题/正文，不动状态
yomi task status review|done|blocked|cancelled <编号> [--note / --on / --reason]
yomi task status open <编号> [--note "复工或重开原因"]
yomi task assign <编号> (--session [sess_…] | --new)    # 换执行会话（投新会话、撤旧会话排队信封，不停旧轮）
yomi task set-owner <编号> (--session [sess_…] | --clear) # 换 owner（不向执行方投递）
```

`-d/--dir` 决定任务会话在哪个目录跑（与 `yomi run` 同一个含义）；不给就用
agent 的默认工作目录。`--start` 表示建完立刻交给 agent（走普通队列），不等评论。
`--assignee`（别名 `--session`）直接指定执行会话；不给就是先建一张没绑会话的
卡。`--owner` 指定顶层会话作跟进/验收方；不给或留空则跟随 creator。显式指定 `--owner`
时，若该 owner 不是执行方、也不是建卡操作者自己的会话，建卡后会给 owner 发一条
「你已被设为 owner」接手通知（`--start` 时先投执行方成功再发）。

**没有有效 owner 会话的卡**（人建卡且未指定 `--owner`）：执行方交 `review` 或报
`blocked` 不会推送给任何会话，只在任务时间线写一条「未推送给任何会话」的系统说明，
需要人在面板查看处理（GUI 详情页 `owner` 显示 `human / panel`，悬停有说明）。

**不传 `--start` 的 `create` 不会投递**：输出里会写明 `not delivered`。它等的是
人或「非执行方本人的 owner / creator」写评论（评论会投递并起轮）；它不会靠
`status open` 启动（`status open` 对 `open` 状态报错）。

`--start` 建卡默认输出一行 `#12  标题  (assignee: sess_…)`（未绑会话时为
`(open — no assignee yet)`）；`--json` 输出完整任务 JSON（含 `id`、`session_id`、
`owner_session_id` 等），方便派单脚本直接解析。agent 在会话里创建任务时，内核把
它的会话（子代理则其父会话）记为 creator。

`show` 的 `owner` 行总是打印：显式 owner 存活时就是它的会话 id；未指定显式
owner 时打印 `{creator} (follows creator)` 或
`(none — panel review only; review/blocked are not pushed to any session)`；显式
owner 会话已不存在时附 `(missing — falling back to creator …)`（回退要求 creator
存活、非该 owner 且不是任务执行方自身）或 `(missing — not notified)`。脚本取显式
owner 会话 id 用 `awk -F': *' '$1=="owner"{print $2}' | awk '{print $1}'`。

`list --session` 只看一个会话挂着的事：`--session <id>` 指定会话，裸 `--session`
在 agent shell 认 `$YOMI_SESSION_ID`、在人的终端回退到当前目录最后用过的会话；
`--active` 只列未结案的（`open` + `blocked` + `review`）。`list` 列
`ID / STATUS / AGE / TITLE / LAST`，`LAST` 是最近一条非轮次、非 system 评论日志摘要（没有时留空，不显示 `turn ended`），方便多候选时消歧。
列表排序与 `AGE`、卡片时间同口径：有上述日志按日志时间新 → 旧，纯轮次或仅系统说明的任务回退任务更新时间（纯轮次开关不把任务顶到最前）。

**写操作的裸 `--session` 不猜目录最近会话**：`assign` 和 `set-owner` 的
`--session` 不带值时只认 `$YOMI_SESSION_ID`；没有这个环境变量就报错
`no $YOMI_SESSION_ID for bare --session; pass --session <sess_…> explicitly`。

## 写进去多少字

标题 60 字、正文 800 字、评论与状态说明（`--note` / `--reason`）2000 字上限，
超了直接报错，报错里会提示把长材料写进文件、只在账本里留路径。两端的空白会去掉。

理由是正文每一轮都会整段进信封：账本存的是「要做的事」和指向细节的指针，材料
放在任务的工作目录里——那个目录就是 agent 跑命令的地方，它读得到。

## 省略任务 id 的规则与风险

`comment` / `status` 省略 `<编号>` 时，CLI 用**原始 `$YOMI_SESSION_ID`** 查
`TaskCurrent` 回查候选：

1. `running` 非空：取当前内存里正在跑的任务轮（只看 `origin = Task` 的活跃任务轮）。
2. `running` 为空：退到 `bound`——本会话绑定的所有未结案任务（含 `open`、
   `blocked`、`review`）——里唯一的那件；多件时列出候选并报错要求显式给 id。

**省略 id 仅限执行方在本任务轮次内使用。owner / creator / 人验收、回复、重开时
必须显式带 `<编号>`**，否则 `running` 里的另一件任务或唯一绑定的另一件未结案任务
会被你误关、误改状态（例如 owner 收到 #12 的 review 通知后不在 #12 的任务轮里，
省略 id 跑 `status done` 可能把 #99 关掉）。

**子代理注意**：子代理的身份归属（`actor`）归父会话，显式给 `<编号>` 时权限照常
按父会话判定；但省略 id 的回查用的是子代理自己的原始 `YOMI_SESSION_ID`（`sub_…`），
查不到绑在父会话上的任务。所以子代理操作父会话的任务**必须显式给编号**。

信封里的示例命令也固定带任务编号（如 `yomi task status review 12 --note "…"`）。
下面这个无编号写法只用于执行方在自己的任务轮次里：

```bash
yomi task status review --note "三个文件都改完了，测试通过，产物在 /tmp/out"
```

人和 owner/creator 在轮外操作，始终显式给 id：

```bash
yomi task comment 7 "按 A 方案做，B 先不做"
yomi task status done 7 --note "验收通过：完成标准 1–3 均已核对"
yomi task status cancelled 7 --note "方向变了"
```

## 投递与通知路由

投递与回报只走会话 mailbox，不另建队列。渠道分三种（都不抄送多人）：

- **`Steer` + `InputOrigin::Task`**（人/非执行方 owner/creator 评论、`assign` 改派投递、`status open` 重开）：同任务正在跑时下一步模型调用前
  注入当前轮纠偏（不覆盖当前轮 origin、不打断在飞工具）；正在跑别的任务或空闲时，
  留在 steer 队列等空闲为该任务独立起轮并记轮次。运行中消费 steer 采用**跳过不匹配项
  继续向后扫**：即使队头排着别的任务的评论，也不会堵住当前任务的纠偏或排在后面的人类
  无来源 steer（无来源 steer 总是可并入当前轮）。空闲起轮按到达顺序取同来源前缀批次：
  若 `[甲1, 乙, 甲2]` 交错到达，会分成甲1 → 乙 → 甲2 三轮依次执行，甲2 排在乙整轮之后。
- **`User` + `InputOrigin::Task`**（仅 `create --start`）：排普通队列逐件独立开轮。
- **`Steer` + `InputOrigin::TaskNotice { task_id }`**（`notify_owner` 发给 owner 的通知）：
  在 owner 会话**不记任务轮次账**（`turns` 不涨、不算任务 `running`、不被任务终态/`review`/
  `blocked` 门禁或 `CancelTask` 停轮/撤信封），且因为 `task_id` 不同或来源不同，不会并入 owner 正在跑的
  其他任务轮或普通聊天轮——空闲时独立起普通模型轮（同 `task_id` 的连续通知可合并）。
  `Stopped` 事件带回该 `origin`，下游据此隔离完成信号：
  - 绑定了飞书等聊天渠道（非 watch 会话）时：owner 的最终回复**强制以新消息发出**
    （而不是只原地 PATCH 状态卡导致飞书无新消息提醒），已物化的运行状态卡冻结为终态收据，
    **不在上一条真人用户消息上贴 DONE 表情**；
  - **不触发**「运行已完成」订阅者通知卡，TUI（原先发桌面通知的四个终态分支）与 GUI（全部 5 个 `Stopped` 分支）也**不弹**桌面通知
    （`"Task completed"` 及失败/异常等桌面提示，取消在 TUI 本就不弹；GUI 非可恢复的 `"Agent error"` 桌面错误提醒
    因 `Error` 事件不带 `origin` 仍保留，避免通知轮真失败时静默丢单）；
  - 注意：`Running` 期间实时状态卡仍会照常物化/更新（收尾冻结）；通知轮在 GUI 时间线里仍显示为
    steer 消息（模型看到的是通知正文与处理指引，owner 职责说明写在 review 通知末尾）。

具体路由（非终态任务）：

- **人写评论**，或 **owner / creator 在「自己不是执行方」时写评论**（`!is_assignee`）：
  记 `comment`（归属会话记入日志），直接 `Steer` 给执行方。若任务处于 `blocked` 或
  `review`，先在事务里把状态退回 `open` 再投递；此时若操作者不是有效 owner 本人，
  还给有效 owner 发一条简短知会（满足下面的自跳过条件时不发）。**owner/creator
  本人就是执行方时**，他的评论只记账，不投递、不解封。
- **执行方写评论**（含改绑后仍持有本任务未收口轮次的旧执行会话）：记 `comment`
  （`session_id` 记实际操作会话），**只进账本与时间线、不唤醒 owner 模型、不改状态不解封**。
  owner 后续被 `review`/`blocked`/解封等通知唤醒时，`yomi task show` 与发给执行方的信封里
  都会带上最近评论。需要 owner 立即处理时不要靠普通评论，报 `review` 或 `blocked`。
- **第三方 agent 写评论**：只记 `comment` 到账本，不投递、不解封、不通知 owner。
  点对点沟通请直接用 `post_message`。
- **`create --start`**：投 `User` + `Task` 信封给执行方（未绑会话时新建会话并回写绑定）。
- **`status open`（把 `blocked` / `review` 拉回 `open`）**：记 `status` 日志（`--note`
  进日志），以 `Steer` + `Task` origin 给执行方投复工信封；若调用会话本身正在跑这个
  任务的轮次则不重复投递（状态已改）。没写 `--note` 时，从 `blocked` 重开会自动带回
  上次阻塞原因（`继续处理。上次阻塞原因：…`），从 `review` 重开用 `继续处理。`。
  非 owner 本人解封同样给有效 owner 发一条简短知会。
- **执行方（或持有本任务未收口轮的会话）/ 人报 `review`**：记 `status`（`reason="review"`，
  `body` 为 `--note`），给有效 owner 发 `提交待验收（状态 → review）` 通知（附 `note`、
  `task show` 入口、`done` 与 `comment` 命令与确认路径，以及 owner 职责说明——纯文本回复只发
  到本会话绑定聊天（如有）并留会话记录、不写进任务账本），不投给执行方、不停执行方轮。
  任务已在 `review` 时重复提交**空 `--note` 或与最近一条 review 说明相同**的 `review`
  会幂等短路（不写日志、不重复唤醒 owner）；带新说明则正常记录并通知。
- **报 `blocked`**：记 `status`（`reason="blocked:<on>"`），给有效 owner 发带解封命令
  指引的 `报阻塞` 通知。
- **报 `done` / `cancelled`**：记 `status` + `closed_at`，给有效 owner 发终态状态通知
  （不带回复引导）。非执行方报终态时的轮次处理见下节。
- **人带原因重开 `done`（`status open <id> --note "原因"`）**：走专用窄写从 `done` 回
  `open`（历史日志保留 `done` 记录），先给执行方投带该原因的 `Steer` 复工信封，投递成功
  后再给有效 owner 发一条状态通知（满足自跳过条件时不发；投递失败不发知会）。

通知发给谁（有效 owner 解析与自跳过）：

1. 显式 `owner_session_id` 非空且会话仍存在 → 发给该 owner。
2. 显式 `owner_session_id` 会话已不存在（被删）→ **回退发给仍存活的 creator**，
   通知开头注明原 owner 已不存在；`task show` 与 GUI 抽屉会标出 owner 已失效，
   并打服务端 `warn` 日志。
3. 未指定显式 owner → 发给存活的 creator。
4. 以上都不可达 → 不推任何会话；`review` / `blocked` 这类需要处理的状态回报会在
   账本追加一条 `系统` 说明日志说明「未推送给任何会话」，任务在面板对应状态格可见。

防自跳过（`notify_owner`）：解析出的收件会话等于任务的执行会话（`task.session_id`，
即 owner 就是执行方），或等于本次实际操作会话（`caller.session`，子代理不折算父
会话——直绑在子代理会话上的任务由子代理操作时，父会话 owner 仍会收到通知）时不发。

`assign` 与 `set-owner` 都不改任务状态，也不互相改对方的绑定列：

- `assign`（换执行会话）：改绑并记 `assigned → …` 日志后，向原执行会话发
  `CancelTask`（只撤排队、不停在跑轮）**尽力撤回其未消费的旧任务排队信封**（撤回失败只记后台日志），
  避免新旧执行方重复开工。任务为 `open` 且目标不是操作者当前会话时，**向新执行会话投递任务信封**
  （`Steer` + `Task`，含正文、最近评论与上次阻塞说明，会正常记任务轮次）。例外：
  - 目标会话与当前绑定相同时幂等返回（不写重复日志、不重复投递）；
  - 操作者把任务指派给自己的当前会话时，不往自己正在跑的轮里塞重复信封（撤回旧会话排队信封仍执行），
    CLI 提示直接开始干活并交 `review`；
  - 任务处于 `review`/`blocked` 时只改绑与撤回旧排队信封，**不投递**（暂停门禁会丢弃任务输入并写
    「已跳过开轮」说明）；后续解封（`yomi task status open` 或评论解封）会带最新上下文投递给新执行方。
  投递失败时绑定与日志已落库不回滚，报 `reassigned … but handing it to the agent failed`：
  重跑同值 `assign` 不会再投递；`open` 任务需由人或非执行方 owner/creator 写一条评论触发投递。
  旧会话已经在跑的轮次不会被取消（日志与 CLI 输出会注明哪些会话仍在跑），其未收口轮仍可交
  `review` 或报 `blocked`，其普通评论只记账不解封。`assign` 不改 owner，不给 owner 发接手通知。
- `set-owner` 改派成功后给**新的有效 owner** 发一条接手通知（写明当前状态；若当前是
  `review`/`blocked` 附对应处理命令），除非新 owner 就是操作者本人或执行方会话。

## 收尾与验收（执行方与验收方）

一轮结束不等于任务完成。交件后**你的最终回复文本不会进通知也不会进账本**——
对方看到的是 `note` 和任务日志，所以交付内容、验证结果、产物路径务必写进 `--note`
（长材料写文件留路径）。按结果选一个出口，发完就结束本轮：

- 交阶段成果或成品验收：
  `yomi task status review <编号> --note "交付内容、验证结果、产物路径"`
  → 任务转 `review`（非终态）。CLI 在 agent shell 里会额外打印一行提示你立即结束
  本轮等反馈，不要再继续改这个任务，不要 sleep 或轮询。
- 需要对方回答、拍板或外部恢复才能继续：
  `yomi task status blocked <编号> --on human --reason "卡在什么上，需要定什么"`
  → 任务转 `blocked`，通知有效 owner。`--on` 取值：`human`（等人拍板/给信息）、
  `dependency`（等另一件事先完成）、`environment`（等机器/凭证/外部服务），缺省
  `human`。`blocked` 不收 `--note`，解释写进 `--reason`。报完结束本轮，别 sleep
  或轮询——解封评论或 `status open` 会以 `Steer` 送来，能把你叫醒。
- 只是中途留档进展、**不需要 owner 立即处理**且本轮继续干：
  `yomi task comment <编号> "进展摘要"`（只记进任务账本与时间线，不推送唤醒 owner；owner 后续
  被 `review`/`blocked` 唤醒时会看到），发完接着干、别结束本轮。不要用 `comment` 提问然后
  停手等回答（普通评论叫不醒 owner，owner 也不会自动回评论 steer 你；真正需要停下来等答案用
  `blocked`，交成果等验收用 `review`）。
- 没有 `failed` 状态：做不了就按上面选 `blocked`（需要外部条件/答案）或 `review`
  （把已有成果交上去说明情况），不要猜 `status failed`（CLI 会直接报错并给出这两条命令）。

`done` 由有效 owner、creator 或人来标：
`yomi task status done <编号> --note "验收结论"`。
普通派单的执行方直接 `done` 会被拒绝并提示改用 `status review`；只有执行会话本身
也是 creator 或有效 owner 时（自派任务，或显式 `--owner` 设为执行会话，或子代理
代表父会话且父会话是 owner/creator），它才可以自己 `done`。这段交付 `note` 会放进
发给有效 owner 的 review 通知里，也会作为「最近一条状态说明」进入后续信封（creator
不等于有效 owner 时 creator 不收推送，但仍可用 `task show` 查看并有 `done` 权）。

owner / creator 收到 review 通知后：

1. 先 `yomi task show <编号>` 核对正文完成标准、交付说明与最近日志，不要凭通知
   摘要一句话就结案，也不要用省略 id 的命令。
2. 通过 → `yomi task status done <编号> --note "验收结论"`。此时若执行方的收尾话
   还没说完，**不会被打断**：只撤回该任务还没消费的排队信封，执行方当前轮正常按
   `completed` 收口（不会出现 `turn ended (cancelled)` 或打断标记）。
3. 需要修改 → `yomi task comment <编号> "修改要求"`（你作为非执行方的 owner/creator
   评论会把任务退回 `open` 并投给执行方）。也可以 `status open <编号> --note "…"`。
4. 完成标准不清楚：缺交付细节可以 `comment` 让执行方补充（会退回 `open` 继续改）；
   属于人要拍板的验收标准，不要直接 `comment` 问执行方（那会触发返工），在回复里
   写明待确认问题（绑定了聊天渠道的会话会发到该聊天）或用 `post_message` 请 creator
   转达；没确认前保持 `review`。

任务改成 `done` / `cancelled` 时，会向除操作者当前会话外的相关目标会话发定向取消
（`CancelTask`）：撤回该任务在这次取消签发前已入队、还没消费的本任务信封（保留 owner
通知轮 `TaskNotice` 的输入），并且只在 `open` / `blocked`（非 `review`）结案时停掉签发前
已在跑、属于该任务的轮次；同一会话里排队的其他任务不受影响。操作者自己的当前会话不给
自己发取消（由它正常说完收尾话）；子代理代父会话取消时只跳过子代理自身，仍停父会话的
执行轮。`review → done` 只撤排队信封、不停在跑轮。因为定向取消只认「签发前已入队/已认领」
的部分，所以刚 `done` 又立刻重开 `open` 时，晚到的旧取消不会撤掉新投的复工信封、也不会
停掉新起的轮次。
若因极端并发仍有旧信封被 agent 从邮箱取出，内核在 `review`/`blocked`（暂停态）或终态
守卫下丢弃它（不执行）并打 `warn` 日志；其中 `review`/`blocked` 暂停态丢弃会在账本追加
一条 `系统` 评论说明「有一条排队输入因暂停未执行」（在面板时间线可见；它属于系统说明，
不进信封的最近评论窗口、不干扰并发版本校验，也不顶列表最近动静）。正常解封均先落库
`open` 再投递（主竞态由版本校验拦截）。被丢弃旧信封里未写成评论/状态说明的新指令不做
自动重排队。若某个会话开启了 `sleep` 工具（当前版本未默认注册），其提前唤醒也使用同一
套「当前轮可消费」谓词：异任务 steer 不会把它叫醒。

daemon 重启或被杀会把没结束的轮次补一条「一轮结束（shutdown）」。`review` 状态
不会因轮次结束被改写：它表示停在验收点，不是「正在跑」。

## 改标题和正文

`update` 只动 `--title` / `--body` 这两个字段：不改状态、不投递，跑着的那一轮
也不受影响（下一轮投递时信封里就是新内容）。结案的任务也能改——改的是文档，
不是历史。

每次改完在日志里留一条 `edit`（`reason` 为 `title` / `body` / `title, body`），时间线上
看得见什么时候改的；owner 变更也走 `edit` 日志（`reason` 为 `owner → …`），通过
`set-owner` 改，不走 `update`。

## 会话与改派

任务会话标题形如 `task · <标题>`，方便在会话列表里区分。

绑定的执行会话被删之后，下一次投递会按模板另建一个会话、记一条改绑日志，评论照常
送出去；owner / creator 会话被删不做空白重建，按上文「通知发给谁」回退或落系统说明。

`assign` 换执行会话：`--session <sess_…>` 换到已有会话（`--session` 不带值只在 agent
shell 绑 `$YOMI_SESSION_ID`），`--new` 按模板新建一个会话。`--new` 建的会话按创建时
配置重算审批等级、下限 `caution`；`--session` 换到哪个会话就跟着那个会话的等级。
`assign` 不取消旧执行会话还在跑的轮次：旧会话把那一轮做完时仍可交 `review`（用
`task_open_turn` 里未收口轮判定，轮次收口后该资格自动失效），但仍不能 `done` 或
自解封；新执行方的投递时机与失败恢复见上文 `assign` 条目。

`set-owner` 换跟进/验收方：`--session <sess_…>` 指定新 owner（必须是存在的顶层会话），
`--clear` 清空显式 owner、恢复跟随 creator。日志记 `edited owner → …`；重复设同值幂等
不记日志；终态任务不能改 owner。权限限当前有效 owner、creator 或人。`assign` 不动
owner，`set-owner` 不动执行会话。

## 信封里有什么

每封投给执行方的 `[task #N]` 信封包含：任务标题与正文、本轮触发输入（`这一轮的输入`）、
最近 6 条历史评论（按评论类型查询，不被轮次日志挤掉；排除本轮触发那条，标注「你
（执行方）/ owner / creator / 人 / 系统」，旧 → 新各一行）、最近一条非空的状态说明
（`status → …` 的 `--note`/`--reason` 说明，排除本轮触发 seq，避免换会话/压缩后丢
交付说明）、上一轮轮次结局（`上一轮结束于：…（轮次结局，不是任务结案）`），以及按
**真实通知效果**生成的 `review` / `blocked` / `comment` 出口说明（谁会收到通知、
`review`/`blocked` 要结束本轮别 sleep、`comment` 继续干）。信封末尾附 `yomi task show <id>`
完整历史指针和 `yomi task list --session --active`。普通执行方的信封**不包含**
`yomi task status done` 命令串，防照抄。

## GUI

侧边栏 Tasks 入口在有待验收任务时显示 `review` 数量角标（仅计数，不推系统通知）。
侧边栏 Tasks 面板与 CLI 读同一份账本：卡片/列表两种视图，右上角建任务（标题、正文、
工作目录、owner——留空表示只在面板处理不推会话、是否立刻交给 agent）。

默认落在 Active 一格（`open` + `blocked` + `review`，tab 悬停提示说明），Open / Blocked /
Review / Done / Cancelled 各占一格，共六格。每格一页 200 条，到顶有「Load more」。
`review` 状态徽章与圆点用警示色（`warning`）以便和「在跑」区分；**没有** `no outcome`
黄标（跑完一轮未报状态不猜异常，后台任务/手动停轮都可能正常停在 `open`）。

详情抽屉时间线显示评论 + 轮次 + 状态（含 `--note`/`--reason`）+ 改绑 + 改文档（最近 200 条）；
标题旁能改标题和正文；头部能查看和修改 owner（placeholder 按是否有 creator 提示
`follows creator` 或 `panel only`；显式 owner 会话已删除时显示黄色失效提示与
回退对象；点 owner 短 id 复制完整 id，箭头按钮跳到该会话）。底部输入框写评论：
处于 `blocked` / `review` 时提示 `answering also reopens the task`（优先于 running 提示）。

抽屉状态按钮按当前状态显示：

- `open`：`Block`（弹窗填阻塞原因）/ `Done` / `Cancel`。
- `blocked`：`Reopen`（草稿非空时把草稿作为回答走评论解封投递；为空时走 `status open`
  自动带回上次阻塞原因）/ `Done` / `Cancel`。
- `review`：`Request changes`（警示色；把评论框草稿作为修改要求走评论退回 `open` 并投递，
  成功后清空草稿；草稿为空时聚焦输入框提示先写退回原因，不再发无信息的「继续处理」）/
  `Done` / `Cancel`。
- `done`：`Reopen`（弹窗要求必填重开原因，仅人可用）。
- `cancelled`：不显示重开按钮（不可逆），仍可留只记账的评论。

`Done` / `Cancel` 弹窗带可选说明输入框（`Status note`）：若抽屉评论框里有草稿，会自动
带进弹窗说明框（可改可清空），确认成功后作为 `--note` 写进状态日志并清空抽屉草稿与
弹窗说明；`done` 的 `Reopen` 弹窗同样会把草稿带进原因框（原因必填，确认按钮文案
`Reopen task`）。`blocked` 的 `Reopen` 在草稿非空但超过字数上限时不执行重开并保留草稿（底部提示超限），空草稿才走无说明重开。若提交失败（例如并发冲突 `changed concurrently` 或权限报错），
弹窗保持打开、说明与草稿都保留，可修改后直接重试。`Done` 弹窗文案说明正在收尾的
review 轮不会被掐断。

会话和任务之间两个方向跳转：宽屏会话右侧「This session」栏第一段列出本会话任务
（最多 5 条，多出来的走「All N tasks →」），窄屏是标题旁任务气泡（最多 20 条），点一行
切到 Tasks 面板并打开它；抽屉头部会话按钮点回那个会话（显式 owner 已失效时「打开负责人会话」跳到回退接收方，无回退时禁用）。改执行绑定在 CLI 用 `yomi task assign`，
改 owner 在 CLI 用 `yomi task set-owner` 或在详情页头部直接改。
