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
`save_status` / `reopen_done` / `save_session` / `save_owner`，各自收下这次要写的
日志）：进程在中间死不会留下「状态改了、日志没写」的半截账；并发下也不会拿旧快照
把别人的列盖回去（`update` 曾能把 `done` 翻开）。`save_status` / `save_session` /
`save_owner` 带 `status NOT IN ('done','cancelled')` 条件，并发下晚到的那次不会把
`done` 翻回去。`save_status` 另带 `expected_seq` 做乐观并发控制：SQL 里要求当前
非轮次日志（排除 `turn_started`/`turn_ended`）的 `MAX(seq)` 等于调用前读到的
`max_activity_seq`，纯轮次开收口日志不算冲突，评论/状态/改绑/改文档冲突则拒写。

人重开 `done` 是唯一例外窄写 `reopen_done`（`WHERE id = ? AND status = 'done'`），
只被 `TaskService::status` 的「人 + 非空 `--note` 原因」分支调用；`cancelled` 没有
任何重开窄写。`TaskStore` 另有 `list_comments`（只查非空评论）、`last_status_note`
（最近一条非空 `status` 说明，可排除本轮 trigger seq）、`max_activity_seq`、
`has_open_turn_for_session`（查 `task_open_turn` 里指定会话是否有未收口轮）供服务层用。

`kind` 六种，`author` 三种：

| kind | 谁写 | 含义 |
|---|---|---|
| `comment` | 人 / agent | 一句人话 |
| `turn_started` | 内核 | 这一轮开始了，`session_id` 是它跑在哪个会话 |
| `turn_ended` | 内核 | 这一轮结束了，`reason` 是结局 |
| `status` | 人 / agent / 内核 | 状态变化，`reason` 是新状态（`blocked:human` 这样） |
| `assign` | 人 / agent / 内核 | 改绑会话，`session_id` 是新绑的那个（绑定的会话被回收后由内核重建时也记这条） |
| `edit` | 人 / agent | 改了标题、正文或 owner，`reason` 是被改的字段或 `owner → …` |

`comment` 与 `status` 日志的 `session_id` 写实际操作会话 `caller.session`（子代理记
子代理会话本身；无会话人操作为 `None`；`comment` 自动解封附带的 System `status(open)`
行 `session_id` 为 `None`）；`turn_started` 写实际跑轮会话；`assign` 写新绑定的执行会话。

任务编号是 `tasks.id` 的自增主键，不是 ULID：它要给人看、给人敲（`yomi task
show 12`、界面上 `#12`），31 个字符的 `task_01M9…` 在列表里挤掉标题、在聊天
里没法转述。账本只在一个 daemon 的一个库里，不需要全局唯一；代价是库重建后
编号从 1 重来，旧引用会指到别的任务。

## 状态机

task 五态：`open` / `blocked` / `review` / `done` / `cancelled`。`cancelled` 是
对所有人都不可逆的终态（要重做只能新建一条）。`done` 也是终态，但**人**可以带必填
`--note` 原因重开回 `open`（走 `reopen_done`，历史 `done` 日志保留；agent 含 owner/
creator 不能重开 `done`）。`blocked` 和 `review` 的非终态重开走 `status open`（相关方）
或人/非执行方 owner/creator 的评论解封：前者是「问题解决了继续」，后者是「验收方要求
修改/补充」。

**没有 doing。** 「正在做」（列表与详情上的 `running` / `running_since`）
是纯内存状态：由 `Conductor` 实现 `TaskRuntime`，看活跃 agent 当前持有的
轮次来源（出队即认领、`Stopped` 发射时清空）。daemon 重启后没有活跃 agent，
`running` 全为 `false`，不等历史轮次收口。落库的 `turn_started` / `turn_ended`
只作轮次历史账：轮次数 = `turn_started` 的条数；`last_turn` 只表示最近一条轮次
开关日志类型，自移除「跑过没结案」黄标后仅作兼容字段保留，界面不再读它判断状态。

`blocked` 是唯一带阻塞信息的状态：`blocked_on` 说卡在谁身上
（`human` / `dependency` / `environment`），`blocked_reason` 说卡在什么上。

`review` 是执行方交了阶段成果或成品、等有效 owner/creator/人验收的非终态：它不写
`closed_at`，进入时清掉 `blocked_*`；验收方（人，或自己不是执行方的 owner/creator）
评论会把它拉回 `open` 并投给执行方，验收通过才标 `done`。重复 `review`（空 note 或
与最近一条 review note 同文）幂等短路，不刷日志不重复通知。

权限集中在 `TaskRoles`（详见 `task-communication.md` §3）：`done` 在有效 owner、
creator 或人手里，普通执行方直接 `done` 被拒并提示走 `review`（自派或自任有效 owner
的执行方除外）；`review`/`blocked` 限执行方（含改绑后仍持有 `task_open_turn` 未收口
轮的旧执行会话）或人；`cancelled` 与 `blocked`/`review` 的 `status open` 限相关方
（执行方/有效 owner/creator/人），纯第三方 agent 不能越权取消或解封。`review` 与
`blocked` 暂停状态未解封前，mailbox 里旧的排队任务信封在 `turn_started` 返回
`TurnStart::Closed`（打 `warn!`）并被 agent 丢弃，不起新轮、不记新 `turn_started`，
并在账本写一条系统说明评论留痕（终态丢弃只 `warn` 不写评论）；正常解封先落库
`open` 再投递，不会被误拦。

## 投递

任务绑定一个会话（`tasks.session_id`）。第一次需要投递时按 `template`
创建一个（标题 `task · <title>`；审批级别取 `template.auto_approve_level` 的合法值，
缺省或非法时回落当前生效的 `config.auto_approve`，不设 `caution` 下限），之后一直用它。
绑定的会话被回收（手动删或 gc）时，下一次投递按模板另建一个并记一条改绑
日志——任务不会因为会话没了就永久投不出去。

| 动作 | 谁做 | 结果 |
|---|---|---|
| 写评论（`open`/`blocked`/`review`） | 人，或自己不是执行方的 owner / creator（`to_assignee`） | 记 `comment` + `Steer` 执行方（同任务运行中纠偏当前轮；异任务运行中或空闲时独立起轮，唤醒 `sleep`）；`blocked`/`review` 同事务先回 `open`（多记一条 `status(open)` 日志）再投递，跨角色解封另发 `OwnerNotice::Reopen` 知会有效 owner |
| 写评论 | 执行方或持本任务未收口轮的旧会话 | 只记 `comment`（`session_id` 记操作会话），不投递、不改状态、不唤醒 owner（owner 被后续 `review`/`blocked` 等通知唤醒后经 `task show` 或信封最近评论看到） |
| 写评论 | 第三方 agent（含无会话匿名 `author=agent`） | 只记日志，不投递、不解封、不通知 owner |
| 写评论 | 终态任务（任何人） | 只记日志，不投递、不改状态、不唤醒 |
| `status open`（`blocked`/`review` → `open`） | 相关方（执行方/owner/creator/人） | `save_status`（带 CAS）落 `open` + `Steer` 复工信封（无 note 带回上次阻塞原因；调用会话正在跑本任务轮时不重复投递）；非 owner 本人解封另发 `Reopen` 知会 |
| `status open`（`done` → `open`） | 仅人且 `--note` 非空 | `reopen_done` 窄写落 `open` → `deliver` 投 `Steer` 带原因信封给执行方 → 成功后发 `OwnerNotice::Status` 知会有效 owner（投递失败不发） |
| `assign` | 相关方，或未绑执行会话的卡上任何 agent 自认领 | 改 `session_id` 与 `assign` 日志（有别的会话在跑本任务轮时在日志注明未取消），不改状态；撤回原执行会话未消费排队信封（`CancelTask(stop_running=false)`），并向新执行会话投 `Steer` 任务信封（同值幂等不重复写日志/投递；指派给操作者自己当前会话时不重复投递） |
| `set-owner` | 有效 owner / creator / 人（非终态，目标须为存在的顶层会话） | 只改 `owner_session_id`（`None` 恢复跟随 creator）与 `edit` 日志（`reason` 为 `owner → …`），给新有效 owner 发 `OwnerChanged` 接手通知（自跳过时不发）；不向执行方投递 |

新派任务（`create --start`）走普通队列（`AgentInput::User` + `Task` origin）：
会话空闲就起一轮，正在跑就排在下一轮开始前，逐件独立开轮，不提前唤醒 `sleep`。
评论与 `status open` 重开（含人重开 `done`）走带 `Task` origin 的 `Steer`：mailbox
运行中只把同任务评论并入当前轮，异任务评论与同来源批次留待空闲各自独立起轮，不丢
origin、不串轮次账，且能唤醒 `sleep` 中的执行方；发给 owner 的回报走带 `InputOrigin::TaskNotice`
的 `Steer`：不污染 owner 的任务轮次账、不被任务 `CancelTask`/终态门禁误伤，
并由 `Stopped.origin` 驱动渠道新消息投递（不贴 DONE 表情）与订阅卡/桌面完成
通知过滤（详见 `task-communication.md` §4）。完整的角色、路由表与多任务隔离规则见
`task-communication.md`。

`creator_session_id` 只记最初谁发起（人经 GUI / 无会话终端创建为空），创建后
不变；`owner_session_id` 是当前跟进/验收方，为空时跟随 creator，可用
`yomi task set-owner` 改派或 `--clear` 清空。owner 目标必须是存在的顶层会话
（不能是子代理会话）。执行方普通评论只记账不唤醒 owner；状态回报（`review`/`blocked`/终态）只发给有效 owner 一个会话（经 `resolve_notify_target`
解析：显式 owner 已删时回退仍存活的 creator 并在通知开头注明，都不存活时 `review`/
`blocked` 在账本写一条 System 说明而不乱建会话）；但 `done` 的权限同时属于有效 owner、
creator 和人，人始终可用 GUI/终端结案。

**先建卡、后绑会话**：`create` 不给 `--assignee` 时 `tasks.session_id` 是空的，
首次投递时按模板新建，或由谁认领就 `assign`（在会话里跑
`yomi task assign <编号> --session`，不带值绑的是自己那个会话）。`assign` 改绑后
尽力撤回原执行会话未消费的旧任务排队信封；任务为 `open` 且目标不是操作者当前会话时，把任务信封
`Steer` 投给目标会话、正常起任务轮（记 `turn_started`、`turns` 与面板「在跑」）。指派给自己当前
会话不重复投递（当前普通对话轮继续干，后续评论/重开再走任务信封）；`review`/`blocked` 改绑不投递，
解封时投递。投递失败不回滚绑定，重跑同值 `assign` 不补投，需靠评论触发 `open` 任务投递。
`set-owner` 只改 owner（并知会新 owner），不碰执行绑定，也不向执行方投递。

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
- 结案时调 `cancel_task_turn` 发 `AgentInput::CancelTask { task_id, stop_running, cutoff }`
  （发往内存中正在跑该任务的会话、mailbox 里还有该任务未消费信封的会话，以及当前
  绑定会话，排除发起本次状态变更的 `caller.session` 自身——子代理代父会话操作只排除
  子代理自身）：先撤回入队时间不晚于 `cutoff` 的本任务排队信封（保留其他任务排队项、
  保留 `cutoff` 后新投的复工信封、不中止旁问）；`stop_running = true`（非 `review → done`）
  且当前在跑轮次属于该任务、认领时间不晚于 `cutoff` 时才停轮；`review → done` 传
  `stop_running = false`，只撤水位前排队信封、让执行方收尾轮正常按 `completed` 收口。
  水位 `cutoff` 保证 `done` 后立即重开的新信封与新轮不被迟到的旧 `CancelTask` 误撤/误停。
  agent 取到迟到旧信封时若任务已是终态或 `review`，按 `TurnStart::Closed` 丢弃（打 `warn!`），不起轮。

**身份看调用方（fail-closed）**：agent 的 shell 带着内核注入的 `YOMI_SESSION_ID`，
人从终端敲命令没有；带了非空 `caller_session_id` 就必须是本 daemon 存在的会话，
是 agent 写的——传了已删除/伪造的会话 id 会直接报错拒写（不再静默当成人放行），
只有没带会话 id 才是人。子代理（subagent）归属 `actor` 归父会话：`done`/`cancelled`/
`is_owner`/`is_creator` 按父会话算，但 `is_assignee` 也认子代理本身（任务直绑子代理
时它是执行方），`notify_owner` 自跳过比较实际操作会话 `caller.session`。不看任务
绑定在哪个会话（`assign` 之后原执行会话自己的命令仍可能是 `is_open_turn` 而非
`is_assignee`）。CLI 写操作的裸 `--session` 只认 `$YOMI_SESSION_ID`（不回退目录最近
会话）；这套权限是协作护栏而非安全沙箱。`SessionTasks` 只用来在轮次收口之后回查
「说的是哪件事」，它回 `null` 表示这个 daemon 不认识该会话。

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
线：`assign` 改执行绑定、投新会话信封并撤回旧会话排队信封、不停旧会话在跑轮（同值幂等、指派给自己当前会话不重复投递），`set-owner` 只改验收 owner（知会新
owner，不向执行方投递），`status open` 把 `blocked` / `review` 拉回 `open`（相关方），
只有人能带 `--note` 原因重开 `done`，`cancelled` 永不重开。没有 `task transfer`
命令（未发布前已由 `set-owner` 取代）。

**省略 id 仅限执行方在自己的任务轮内。** 内核给 shell 注入 `YOMI_SESSION_ID`，
`comment` / `status` 缺 task id 时 CLI 用原始 `$YOMI_SESSION_ID` 调 `TaskCurrent`
回查：先看 `running`（内存中正在跑的任务轮），为空则退到 `bound`（本会话绑着、
还没结案的任务）里唯一的那件；多件时列出候选要求显式给 id。owner / creator / 人在
轮外操作**必须显式给 id**（否则可能误关 `running` 或唯一绑定的另一件任务）；子代理
省略 id 时用的是它自己的 `sub_…` 会话去查，查不到绑在父会话上的任务，也必须显式给 id。

信封里，本轮触发的那条评论（或重开说明）单独列在「这一轮的输入」，更早的评论专查
`list_comments` 取最近 6 条按旧 → 新排在后面（每条压成一行并标注归属「你（执行方）/
owner / creator / 人 / 系统」），再附最近一条非空状态说明（`last_status_note`，排除本轮
trigger）、仅非 `completed` 时输出的上次已收口异常轮次结局（`last_turn_end` 过滤
`completed`，避免轮内 steer 时误示当前轮已结束，文案为「上一次已收口轮次的异常结局」），
以及按 `resolve_notify_target` 真实结果生成的 `review` 通知效果说明
（`review_effect`：通知 owner / creator（发起方）/ owner 是自己不另发 / 不通知任何会话）。
尾段只保留「一轮结束不等于任务结案」首句、`review`/`blocked`/`comment` 三行最小命令
骨架（`session_can_done` 为真时多给一行 `done` 命令骨架）与无 CLI 报错兜底的短护栏，
不再输出 `turn_count` 轮次计数、`--on` 取值枚举或同会话任务查询命令；flag 取值与完整
规则统一指向 `yomi doc tasks 执行方` 按节读取。普通执行方（`session_can_done` 为假）的
信封不出现 `yomi task status done` 完整命令串，防模型照抄。CLI `list` 输出五列
`ID / STATUS / AGE / TITLE / LAST`，`last` 与排序都取最近一条非轮次、非 system 评论
日志（没有则 `last` 为 `None`，展示层回退正文与 `updated_at`，排序键回退 `updated_at`），
纯轮次开关账不把卡片顶到最前。

账本故意不进系统提示：它要说的事全部随 `[task #N]` 信封逐轮到达，而系统提示
讲的是「agent 怎么工作」这类长期不变的东西。一条规则只写一处，政策变了不会
出现两版说法。

信封示例命令显式带任务编号（`{id}`，`parse_id` 兼容 `12`/`#12`，同会话多任务不歧义）；
note 是给人读的结论（几行都行，与评论同一个 2000 字上限），长材料写文件、note 里给路径。
信封与投递路由的原文在 `tasks/notify.rs`。

## 界面

面板与 CLI 读同一份账本，看得见的功能面见 `yomi doc tasks`；这里只记设计约束：

- 每格的任务由后端筛（`TaskFilter::active_only` / `status`），列表条数不被结案
  的任务占掉；格上那个数字来自一次按状态分组的计数（`TaskStore::counts`），与
  列表的条数上限无关。搜索只在当前这一格的结果里找。
- 一次取 200 条；到顶时列表末尾给「Load more」，把上限加一页重取——顺序在后端
  且稳定，重取等价于翻页，所以没做游标。抽屉展开时这一行不折行：格子横向滚动。
- 面板里的状态按钮与 CLI 的 `status` 同一条路径（面板以 `Caller::default()` 即人身份
  调用，写日志、`review → done` 不打断收尾轮、其余非执行方结案停本任务在跑轮）；
  建任务时 `source` 记 `gui`。六格为 Active（`open`+`blocked`+`review`，带悬停说明）、
  Open、Blocked、Review、Done、Cancelled；Review tab 计数在 >0 时加粗警示色强调，
  侧边栏 Tasks 图标在 `review > 0` 时显示计数角标（>99 显示 `99+`，随 `taskRevision`
  刷新、带竞态守卫，不轮询）。`review` 徽章、左侧竖条与时间线圆点统一用 `warning`
  语义色，与「在跑」（`info`）区分；**已移除 `no outcome` 黄标**（不猜「跑完没报状态」）。
- 抽屉按钮按状态给：`review` 是 `Request changes`（草稿作评论解封投递并清空草稿，空草稿
  聚焦输入框提示先写修改要求）/ `Done` / `Cancel`（右侧常驻），不再放无说明的 `Reopen`；
  `blocked` 是 `Reopen`（草稿非空走评论解封，为空走 `status open`）/ `Done` / `Cancel`；
  `open` 是 `Block` / `Done` / `Cancel`；`done` 有 `Reopen`（弹 `<Modal>` 填必填原因，走
  `open` + `note`）且无 `Cancel`；`cancelled` 无状态按钮只留只记账评论。`Done`/`Cancel`/
  `Reopen(done)` 都用带 `Status note` 输入框的 `<Modal>`（不用无说明框的 `ConfirmDialog`），
  草稿自动带入说明框；**RPC 失败（如并发冲突报错）时弹窗保持打开、说明与草稿保留**，
  只有成功才关窗清空。抽屉头部 owner 行支持内联编辑（目标由后端校验）、点短 id 复制完整
  id、箭头跳转会话，显式 owner 已删时显示失效与回退提示（读 `owner_session_missing` /
  `resolved_owner_session_id`）。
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
  owner 可在面板查看/修改，CLI `set-owner` 与之改的是同一列（面板以人身份调，CLI
  按 `$YOMI_SESSION_ID` 判定权限）。
