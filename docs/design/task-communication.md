# 任务通信设计（creator / owner / assignee）

> 覆盖 task 的输入来源、投递通道与接收方路由，以及同一会话执行多件任务时的隔离规则。
> 账本与状态机本身见 `task-system.md`；本文只定义「谁的什么动作，以什么方式发给谁」。
> 命令参数与逐条说明见 `crates/cli/docs/tasks.md`（`yomi doc tasks`）。
> 别名：task communication / creator owner assignee 路由。

## 1. 角色与身份判定

- **creator（发起方）**：`tasks.creator_session_id`（可空列）。
  - agent 会话创建任务时，CLI 把环境变量 `$YOMI_SESSION_ID` 作为 `caller_session_id` 透传给 daemon，落库 `caller.actor`（子代理归到父会话）。
  - 人在 GUI 面板或无 `$YOMI_SESSION_ID` 的终端直接创建时记为 `None`。
  - 创建后不再变。creator 不只是历史标签：保留 `done` 权、`comment`/`status open` 解封权、`assign` 权与 `set-owner` 权。
- **owner（跟进/验收方）**：`tasks.owner_session_id`（可空列，迁移 v33）。
  - 创建时可用 `--owner` 指定；不指定（`None` 或空串）表示跟随 `creator_session_id`。有效 owner `effective_owner()` = `owner_session_id` 非空取它，否则 `creator_session_id`。
  - 执行方与持未收口轮旧会话的评论、`review`/`blocked`/终态状态通知只发给**有效 owner 一个会话**（经 `resolve_notify_target` 解析，见 §4）。
  - 改 owner 用 `yomi task set-owner <id> (--session [sess_…] | --clear)`（服务层 `TaskService::set_owner`，RPC `TaskSetOwner`），没有 `task transfer` 命令。
  - **owner 必须是存在的顶层会话**：`create` 与 `set_owner` 都拒绝不存在的会话、子代理会话（`sub_…` 前缀或 `SessionOrigin::Subagent`）和空白字符串（清空走 `None` / `--clear`）。子代理文本回复会孤儿转给父会话，且权限主体对不上，所以不能做 owner。
- **assignee（执行方）**：`tasks.session_id` 列（RPC/DB 字段名不变）。`assign` 可改绑，但**只改绑定、不改状态、不投递、不取消旧轮**；未绑会话的卡首次投递时按模板新建会话（不记 `assign`），原绑定会话被删后重建才记 `assign`。
- **身份解析（`resolve_caller`，fail-closed）**：
  - 传了非空 `caller_session_id`：必须是本 daemon 存在的会话，否则直接报错拒写（不会降级成 `Human` 放行）。CLI/dispatcher/`Caller::from_session` 统一 trim 并过滤空串，空串视同未传。
  - 未传 `caller_session_id`：按 `fallback_author`（缺省 `Human`），即 GUI / 人的终端。显式传 `author`/`by` 只接受 `human`/`agent`（`system` 拒绝，防外部伪造内核系统说明）；`author=agent` 但不带会话 id 时**不算执行方**（`is_assignee` 为 false，按无会话第三方 agent 只记账，不享有执行方/相关方权限）。
  - `ResolvedCaller` 含 `session`（实际操作会话）与 `actor`（归属会话：子代理归父会话，普通会话等于 `session`）。`matches_session` 同时匹配 `actor` 与 `session`，且要求目标非 `None`。
  - **子代理**：创建归属（`creator`）、`done`/`cancelled` 权限、`is_creator`/`is_owner` 判定按 `actor`（父会话）；`is_assignee` 另认 `session` 本人（任务直绑子代理会话时子代理也是执行方）；`notify_owner` 自跳过比较 `task.session_id` 与 `caller.session`（不折算父会话——直绑子代理的任务，子代理操作时父会话 owner 仍能收到通知）。
  - CLI 写操作的 `--session`（`assign`/`set-owner` 裸 `--session`）只认 `$YOMI_SESSION_ID`，没有则报错，不回退目录最近会话；只读的 `list --session` 保留目录回退。本权限体系是**协作护栏而非安全沙箱**（本机进程可显式不传会话身份以人身份调用）。

## 2. 投递通道

投递全部经 `InputBus` 进会话 mailbox，task 层不自建队列：

| 通道 | 用于 | 语义 |
|---|---|---|
| `AgentInput::User` + `InputOrigin::Task`（`deliver(steer=false)`） | 仅 `create --start` | 排普通队列逐件独立起轮，记 `turn_started`/`turn_ended` 与 `running`，可按件撤回；**不提前唤醒 `sleep`**。 |
| `AgentInput::Steer` + `InputOrigin::Task`（`deliver(steer=true)`） | 人/非执行方 owner/creator 的评论、`status open` 重开（含人重开 `done`） | 同任务运行中：下一步模型调用前注入当前轮纠偏（不覆盖当前轮 origin）；异任务运行中或空闲：留在 steer 队列，空闲起独立轮并记轮次；**能唤醒 `sleep`**。 |
| `AgentInput::steer`（`AgentInput::Steer`，无任务 origin，`origin: None`） | `notify_owner` 给有效 owner 的通知 | 不在 owner 会话记任务轮次；忙时注入当前轮，闲时唤醒起普通回合；在当前版本 GUI 里显示为用户气泡（后续用 `InputOrigin::TaskNotice` 隔离，见 §6）。 |
| `AgentInput::CancelTask { task_id, stop_running, cutoff }` | 标 `done`/`cancelled` 后向 `caller.session` 以外的目标会话发 | 见 §5「终态取消」。 |

mailbox 消费 steer 时按来源隔离：空闲起轮只合并同一来源的连续 steer；运行中只消费无来源 steer 或与当前轮同任务的 steer，异任务评论留待空闲起轮，不会被吞进当前轮或丢掉 origin。

## 3. 权限矩阵（`TaskRoles`）

`roles()` 一次算出：`is_human`（`author == Human`）、`is_assignee`（见 §1）、`is_open_turn`（非 `is_assignee` 时查 `task_open_turn` 视图，看 `caller.session` 或 `caller.actor` 是否仍持有本任务未收口轮）、`is_creator`（`matches_session(creator_session_id)`）、`is_owner`（`matches_session(effective_owner())`）。`can_done() = is_human || is_creator || is_owner`；`is_participant() = can_done() || is_assignee`。

| 操作 | 允许谁 | 额外条件与说明 |
|---|---|---|
| `status review` | 执行方、`is_open_turn` 会话、人 | 纯第三方 agent 拒。已在 `review` 时，空 `--note` 或与最近一条 `review` 日志同文（trim 后比较）幂等短路，不写日志不通知。 |
| `status blocked` | 执行方、`is_open_turn` 会话、人 | 纯第三方 agent 拒；`--reason` 给原因（不收 `--note`）。 |
| `status done` | 有效 owner、creator、人 | 普通执行方拒（提示改用 `review`）；执行方自派/自任 owner 时可 `done`。 |
| `status cancelled` | `is_participant`（执行方、有效 owner、creator、人） | 纯第三方 agent 拒；**不可逆**，任何调用方（含人）都不能重开。 |
| `status open`（从 `blocked`/`review`） | `is_participant`（含执行方本人） | 当前状态必须是 `blocked` 或 `review`；纯第三方 agent 拒。 |
| `status open`（重开 `done`） | **仅限人**（`author == Human && session.is_none()`）且 `--note` 非空 | agent（含 owner/creator）一律拒；走专用窄写 `reopen_done`（SQL `WHERE status = 'done'`），不动通用终态守卫。 |
| `comment` 解封并投递（`to_assignee`） | 人，或「自己不是执行方」的 owner / creator（`is_human || ((is_creator || is_owner) && !is_assignee)`） | 任务为 `blocked` 或 `review` 时同事务退回 `open`（记 `comment` + `status(open)` 两条日志）再 `Steer` 投递；否则只记 `comment` 后 `Steer` 投递。 |
| `comment` 回报 owner | 执行方或 `is_open_turn` 会话 | 只记 `comment`，发 `OwnerNotice::Comment` 给有效 owner，不改状态、不投递执行方。 |
| `comment` 只记账 | 第三方 agent（含无会话匿名 `author=agent`）、终态任务上的任何评论 | 只追加 `comment` 日志（`session_id = caller.session`），不改状态、不投递、不通知。执行方本人（兼 owner/creator）写评论也属于此类（`to_assignee` 因 `is_assignee` 为 false）。 |
| `assign` | `is_participant`，或未绑执行会话（`session_id` 为空）的卡允许任何 agent 自认领 | 终态拒；目标会话必须存在（或 `--new` 按模板新建）。 |
| `set-owner` | 人、当前有效 owner、creator（守卫在幂等短路**之前**） | 非终态限定；目标须存在且为顶层会话；`None` 清空显式 owner 恢复跟随 creator；同值幂等不写日志不通知。 |

**并发控制（CAS）**：`status` 与 `comment` 解封读取 `max_activity_seq` 作为 `expected_seq`，`save_status` 在 SQL `WHERE` 里同时要求非终态与 `max_activity_seq = expected_seq`。水位只统计外部动静（人/agent 的 `comment`、`status`、`assign`、`edit` 等），排除 `turn_started`/`turn_ended` 轮次开关账与 `kind = 'comment' AND author = 'system'` 的内核系统说明评论——这两类都是内核记账/留痕，不让异步落地的系统说明把并发 `status` 或解封 `comment` 顶出伪冲突。同理，`list_comments` 只取 `kind = 'comment' AND author != 'system'`（信封评论窗口不被系统说明挤占），`list_tasks` 最近动静排序与 `activity()` 也排除系统说明；系统说明仍在 `list_log`（`task show` 时间线与 GUI 详情）完整可见。冲突时：
- `status`：直接报错（已结案报 `task {id} was closed meanwhile; reload it and decide again`，否则报 `task {id} changed concurrently (now ...); reload it and retry`），由调用方重读后重试。
- `comment` 解封：最多自动重读重试 1 次；第二次仍冲突时先把评论落库（不丢正文），返回 `comment saved, but task {id} changed concurrently (now ...); reload it and decide whether to deliver`——调用方不应盲目重发同一条评论。

## 4. 通知路由与文案（`notify_owner`）

`OwnerNotice` 共 6 个变体：

| 变体 | 触发时机 | 正文要点 |
|---|---|---|
| `Comment { body }` | 执行方 / `is_open_turn` 会话写评论 | `执行方评论：…` + 提示用 `yomi task comment <id> "修改意见"` 投给执行方（`blocked`/`review` 会退回 `open`）；知会类无需回复确认。 |
| `Review { note, actor }` | `status review` 落库（非幂等短路） | `{actor}提交待验收（状态 → review）` + note（空则不附）+ 先 `yomi task show <id>` 核对完成标准、`done`/`comment` 命令、完成标准不清时的处理边界（缺交付细节 comment 执行方；需人拍板的验收标准在最终回复里写明或用 `post_message` 请 creator 转达，不直接 comment 触发返工）。 |
| `Blocked { label, reason, actor }` | `status blocked` 落库 | `{actor}报阻塞（状态 → blocked:…）` + reason + 用 `yomi task comment` 解锁（直接在当前聊天回复不会送达执行方）。 |
| `Status { label, note, actor }` | `done`/`cancelled` 落库、人重开 `done` | 纯状态回报（`状态 → {label}` + note），**不带回复引导**；人重开 `done` 的 label 写 `open（人重开已结案任务）`。 |
| `Reopen { body, actor }` | 非 owner 本人把 `review`/`blocked` 退回 `open`（`status open` 或 `comment` 解封）且**已实际 `deliver` 成功** | `{actor}退回继续处理（状态 → open）` + 退回说明 + 已重新投给执行方的知会（不用回复）。`deliver` 失败不发；`caller.session` 正在跑本任务轮而未重复投递时不发；有效 owner 本人退回时自跳过。 |
| `OwnerChanged` | `set-owner` 改派成功 | 告知被设为有效 owner 与当前状态；`review`/`blocked` 时附对应处理命令，其余状态说明后续回报会发给它。 |

**目标解析（`resolve_notify_target`）与自跳过**：
1. 显式 `owner_session_id` 非空且会话仍存在 → 发给该 owner。
2. 显式 `owner_session_id` 会话已不存在 → 若 `creator_session_id` 存活、不等于该 owner、**且不等于任务执行会话 `task.session_id`**（回退给执行方自己只会再被自跳过），**回退发给 creator**，通知开头加一行横幅注明原 owner 会话已不存在、暂发 creator 并给出 `set-owner` 改派命令，投递成功后打一次 `warn!`。
3. 未指定显式 owner → 发给存活的 `creator_session_id`。
4. 以上都不满足 → 返回 `None`（**不做空白会话重建**，重建出的会话没有原渠道绑定与上下文）。`review`/`blocked` 这类等人处理的状态回报（`is_actionable_status`）在目标为 `None` 或 `input_bus.publish` 投递通道失败时，会在账本追加一条 `LogAuthor::System` 的 `comment` 说明未推送给任何会话（附具体原因）并提示用 `set-owner` 或面板处理；日常评论与终态知会只打 `warn`，不刷账本。`resolve_notify_target` 本身纯解析不打 `warn!`（只读 `show`/`envelope` 也调它），回退成功的 `warn!` 在 `notify_owner` 实际投递处打一次。

自跳过条件：`target.session_id == task.session_id`（owner 就是执行会话）**或** `Some(target.session_id) == caller.session`（收件人就是本次实际操作会话）。注意自跳过只比较这两个，不用 `caller.actor`——否则子代理向父会话 owner 交件会被误跳过。`notify_owner` 投递失败打 `warn!`（状态类回报另落上述系统说明），不回滚已落库的状态。

`TaskDetail` 另带三个带 `#[serde(default)]` 的增量字段（wire 36 内不升版）：`owner_session_missing`（显式 owner 非空但会话已不存在）、`resolved_owner_session_id`（`resolve_notify_target` 解析出的目标会话：显式 owner 存活时为显式 owner，显式 owner 缺失且回退满足条件时为 creator，显式 owner 缺失且无回退时为 `None`；无显式 owner 的自派卡为 creator 但发送时按自跳过不推）、`running_sessions`（内存中当前持有本任务活跃轮次的会话列表，改绑后旧轮未结束时可能不止一个）。CLI `task show` 的 `owner` 行格式为 `owner    : <显式 owner id>`（冒号后首 token 恒为显式 owner id），失效回退说明放括号后缀里；脚本取 id 用 `awk -F': *' '$1=="owner"{print $2}' | awk '{print $1}'`。

## 5. 状态迁移后的执行方投递与取消

- **`review` 拦旧轮**：`turn_started`（`TurnTracker`）与 `record_turn_started` 在任务终态或 `review` 时拒绝开轮；前者返回 `TurnStart::Closed` 并打 `warn!`（`drop queued task input: task is closed` / `task is in review`），`agent.rs` 收到 `Closed` 后清掉 turn origin 并直接丢弃该条输入（返回 `false` 不起轮、不记新 `turn_started`）。正常解封（`comment` 解封、`status open`、人重开 `done`）都**先在事务里把状态改回 `open` 再投递**，所以不会被这道守卫误拦。守卫只防「`review`/结案前已排进 mailbox 的旧信封」；被丢弃信封若带来新指令且未落成评论/状态说明，当前不做自动重排队（见 §6）。
- **`status open`（`blocked`/`review` → `open`）**：落库后用 `Steer` + `Task` origin 投复工信封。无 `--note` 时带回上次阻塞原因（`继续处理。上次阻塞原因：{reason}`；有 `on` 无 reason 时写 `继续处理（上次阻塞于 {on}，未注明原因）`；`review` 无阻塞信息则为 `继续处理。`）。若 `caller.session` 本身正在跑本任务轮（`running_task_of(sid) == Some(task.id)`，如执行方自解封），不再往自己当前轮塞重复信封，也不发 `OwnerNotice::Reopen`（状态与日志照写）；其余情况先 `deliver` 成功后再发 `OwnerNotice::Reopen`（非 owner 本人解封且满足自跳过条件时不发）。
- **`comment` 解封**：`reopen` 分支在同事务里写 `[comment, status(open, "")]` 两条日志（`comment` 的 `session_id` 写实际操作会话 `caller.session`，自动解封的 System `status(open)` 行 `session_id` 为 `None`）并 `Steer` 投递（trigger 为原评论正文，`seq` 取 `comment` 那条日志的 seq 用于信封去重）；跨角色解封在 `deliver` 成功后再发 `OwnerNotice::Reopen`（投递失败直接返回错误、不发「已重新投」知会），不再额外发 `Review` 提醒。
- **终态取消（`done` / `cancelled`）**：先 `save_status` 落终态与 `notify_changed`，然后调 `cancel_task_turn`：
  - `stop_running`：`prior_status == Review && change == Done` 时为 `false`（`review → done` 只撤排队信封，让执行方收尾轮正常说完，按原轮结局收口为 `completed`，不写 `cancelled`）；其余终态（`open`/`blocked` → `done`/`cancelled`）为 `true`。
  - `cancel_task_turn` 在函数入口取签发水位 `cutoff = Utc::now()`；目标集合 = `runtime.cancel_targets(&task.id)`（内存中正在跑该任务的会话 + mailbox 里还有该任务未消费信封的会话）∪ 当前 `task.session_id` 兜底，**排除 `caller.session` 自身**（发起这次 RPC 的会话当前轮不自停，由它正常说完收尾话；子代理代父会话结案时只排除子代理自身，仍向父会话发 `CancelTask` 停父会话执行轮）。向其余目标发 `AgentInput::CancelTask { task_id, stop_running, cutoff }`。
  - conductor 处理 `CancelTask`：先 `mb.retract_task(task_id, cutoff)` **只撤回入队 `enqueued_at <= cutoff` 的本任务未消费信封**（含 steer，保留其他任务排队项与水位后新投的信封，有撤回才 `emit_mailbox_changed`）；仅当 `stop_running == true` 且该会话 `active_task()` 为 `(task_id, claimed_at)` 且 `claimed_at <= cutoff` 时才 `cancel_active(&sid, mailbox, false, false)` 停当前轮（不清 mailbox 其余项、不中止 `/btw` 旁问）。`stop_running == false` 时不停轮。
  - **为什么带 `cutoff`**：Conductor 对 `input_bus` 每条输入独立 `tokio::spawn`，「先 `done` 撤旧信封/停轮，紧接重开 `open` 投复工信封」在接收有序但执行并发时，旧 `CancelTask` 可能晚于新信封入队甚至晚于新轮认领才跑。水位保证晚到的旧取消只影响它签发前已入队/已认领的工作，不撤复工信封、不停重开新轮（否则任务已 `open` 却无人执行）。`cutoff` 只存在于进程内 `AgentInput`，不进 wire。
- **`set-owner` 与 `assign` 的通知**：`set-owner` 只给改派后的**新有效 owner** 发 `OwnerNotice::OwnerChanged`（不给旧 owner 单独发通知；若新有效 owner 等于执行方或等于 `caller.session` 则被自跳过）。`assign` 不发任何 `Steer`/`User` 投递，只写 `assign` 日志；若改绑时 `runtime.active_turns()` 显示其他会话仍有本任务在跑轮次，日志 `body` 追加说明哪些会话仍在跑、未取消（其未收口轮仍可交 `review`），CLI `assign` 输出也会附第二行说明。

## 6. 已知边界与明确不做

- **协作护栏而非安全沙箱**：不传 `caller_session_id` 即视为人，本机任何进程都能以人身份调用；护栏防的是守规矩的模型与脚本误操作。
- **内部 Steer 的通知副作用**：`notify_owner` 用 `origin: None` 的 `Steer`，在 owner 会话的 GUI/`/history` 里渲染为用户消息，且会触发针对用户输入的 DONE 表情、桌面「Task completed」通知、订阅方 finished 卡片等行为（若 owner 正在 `sleep` 也会被唤醒）。隔离方案（`InputOrigin::TaskNotice`）放在后续独立改动，本版未做。
- **丢弃旧信封不做重排队**：`TurnStart::Closed` 只记 `warn!` 并丢弃输入，不自动把旧信封内容转存为新评论（跨轮账本留痕列后续项）；正常解封先落 `open` 再投递，主竞态已由 CAS 拦截，仅剩「旧轮在解封 commit 之后才重新发起交件」的极端交错窗口（见 §5 守卫说明）。
- **mailbox 队头阻塞与 `sleep` 唤醒谓词**：`DuringTurn` steer 扫描遇异任务队头与 `sleep` 唤醒条件的对齐在后续改动处理。
- **owner 通知不做空白重建**：owner/creator 会话全灭时只落 System 评论与 `warn`，需要人或 `set-owner` 指定新 owner。
- 不做第三方 `task subscribe` 订阅表；不做 task 专属飞书卡片（owner 是渠道会话时由 owner 自己回复渠道）；不引入新的通知总线；不提供 `--as-human` 开关；不内置 `task wait`；不对「一轮跑完但未报状态」做猜测性黄标提醒（已移除 `no outcome` 标记）。
