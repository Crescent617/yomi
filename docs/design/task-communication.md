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
  - 执行方的 `review`/`blocked`/终态状态通知与解封知会只发给**有效 owner 一个会话**（经 `resolve_notify_target` 解析，见 §4）；执行方与持未收口轮旧会话的普通评论只记任务账本，不唤醒 owner。
  - 改 owner 用 `yomi task set-owner <id> (--session [sess_…] | --clear)`（服务层 `TaskService::set_owner`，RPC `TaskSetOwner`），没有 `task transfer` 命令。
  - **owner 必须是存在的顶层会话**：`create` 与 `set_owner` 都拒绝不存在的会话、子代理会话（`sub_…` 前缀或 `SessionOrigin::Subagent`）和空白字符串（清空走 `None` / `--clear`）。子代理文本回复会孤儿转给父会话，且权限主体对不上，所以不能做 owner。
- **assignee（执行方）**：`tasks.session_id` 列（RPC/DB 字段名不变）。`assign` 可改绑（不改状态、不取消旧会话在跑轮，但**投递任务信封给新会话并撤回旧会话未消费排队信封**，见 §5）；未绑会话的卡首次投递时按模板新建会话（不记 `assign`），原绑定会话被删后重建才记 `assign`。
- **身份解析（`resolve_caller`，fail-closed）**：
  - 传了非空 `caller_session_id`：必须是本 daemon 存在的会话，否则直接报错拒写（不会降级成 `Human` 放行）。CLI/dispatcher/`Caller::from_session` 统一 trim 并过滤空串，空串视同未传。
  - 未传 `caller_session_id`：按 `fallback_author`（缺省 `Human`），即 GUI / 人的终端。显式传 `author`/`by` 只接受 `human`/`agent`（`system` 拒绝，防外部伪造内核系统说明）；`author=agent` 但不带会话 id 时**不算执行方**（`is_assignee` 为 false，按无会话第三方 agent 只记账，不享有执行方/相关方权限）。
  - `ResolvedCaller` 含 `session`（实际操作会话）与 `actor`（归属会话：子代理归父会话，普通会话等于 `session`）。`matches_session` 同时匹配 `actor` 与 `session`，且要求目标非 `None`。
  - **子代理**：创建归属（`creator`）、`done`/`cancelled` 权限、`is_creator`/`is_owner` 判定按 `actor`（父会话）；`is_assignee` 另认 `session` 本人（任务直绑子代理会话时子代理也是执行方）；`notify_owner` 自跳过比较 `task.session_id` 与 `caller.session`（不折算父会话——直绑子代理的任务，子代理操作时父会话 owner 仍能收到通知）。
  - CLI 写操作的 `--session`（`assign`/`set-owner` 裸 `--session`）只认 `$YOMI_SESSION_ID`，没有则报错，不回退目录最近会话；只读的 `list --session` 保留目录回退。本权限体系是**协作护栏而非安全沙箱**（本机进程可显式不传会话身份以人身份调用）。

## 2. 投递通道

投递全部经 `InputBus` 进会话 mailbox，task 层不自建队列：

| 通道                                                               | 用于                                                                    | 语义                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------ | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `AgentInput::User` + `InputOrigin::Task`（`deliver(steer=false)`） | 仅 `create --start`                                                     | 排普通队列逐件独立起轮，记 `turn_started`/`turn_ended` 与 `running`，可按件撤回；**不提前唤醒 `sleep`**。                                                                                                                                                                                   |
| `AgentInput::Steer` + `InputOrigin::Task`（`deliver(steer=true)`） | 人/非执行方 owner/creator 的评论、`assign` 改派投递、`status open` 重开（含人重开 `done`） | 同任务运行中：下一步模型调用前注入当前轮纠偏（不覆盖当前轮 origin）；异任务运行中或空闲：留在 steer 队列，空闲起独立轮并记轮次；**能唤醒 `sleep`**。 |
| `AgentInput::Steer` + `InputOrigin::TaskNotice { task_id }`        | `notify_owner` 给有效 owner 的通知                                      | 不在 owner 会话记任务轮次、不占任务 `running`、不被 `Closed` 门禁或 `CancelTask` 停轮/撤信封；`DuringTurn` 只并入同 `task_id` 的 `TaskNotice`（或无来源 steer），不并入异任务轮或普通 `None` 聊天轮；空闲起独立普通模型轮。`Stopped.origin` 带回它供渠道/TUI/GUI 过滤完成信号（见 §4 末）。 |
| `AgentInput::CancelTask { task_id, stop_running, cutoff }` | 标 `done`/`cancelled` 后向 `caller.session` 以外的目标会话发；以及 `assign` 改绑后向原执行会话发（`stop_running=false` 只撤排队信封） | 见 §5「终态取消」与「`assign` 改派投递与撤回」。 |

mailbox 消费 steer 时按来源隔离（`same_source`：`Cron` 比 `job_id`、`Task` 比 `task_id`、`TaskNotice` 比 `task_id`，跨变体不匹配）：

- **空闲 `StartTurn` 前缀合并**：只合并开头同一来源的连续 steer（`(None, None)` 普通 steer 合并成一批；不同来源各自留队）。因此 `[甲1, 乙, 甲2]` 交错到达会分成甲1 → 乙 → 甲2 三轮 FIFO 执行，甲2 排在乙整轮之后——文档与使用者都按这个可预测语义理解。
- **运行中 `DuringTurn` 跳过扫描（`steer_accepted_during_turn`）**：只消费无来源 steer 或与当前轮 `same_source` 的 steer；遇到队头异来源 steer **跳过继续向后扫**（记录命中索引后倒序移除，未取项保持相对顺序），不再遇阻 `break`。所以排在队头的乙任务评论不会堵住后面的甲任务纠偏或人类无来源插话；异任务 steer 留待空闲独立起轮，不会被吞进当前轮或丢掉 origin。
- **`sleep` 唤醒谓词对齐**：`sleep` 工具的 `should_wake` 与 `DuringTurn` 共用 `steer_accepted_during_turn`（经 `ToolExecCtx.turn_origin` 取当前轮来源快照）：只有当前轮真能消费的无来源 steer / 同来源任务 steer 才提前唤醒 sleep；异任务 `Task` steer 与 `TaskNotice` steer 不唤醒 sleep（避免「叫醒了却说有消息、实际什么也没注入」的空转）。注：`SleepTool` 当前未注册进内建 `ToolRegistry`（commit `2d7f3afc`），此处保持实现一致以备启用。

## 3. 权限矩阵（`TaskRoles`）

`roles()` 一次算出：`is_human`（`author == Human`）、`is_assignee`（见 §1）、`is_open_turn`（非 `is_assignee` 时查 `task_open_turn` 视图，看 `caller.session` 或 `caller.actor` 是否仍持有本任务未收口轮）、`is_creator`（`matches_session(creator_session_id)`）、`is_owner`（`matches_session(effective_owner())`）。`can_done() = is_human || is_creator || is_owner`；`is_participant() = can_done() || is_assignee`。

| 操作                                   | 允许谁                                                                         | 额外条件与说明                                                                                                                                                                |
| -------------------------------------- | ------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------ | --- | ----------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `status review`                        | 执行方、`is_open_turn` 会话、人                                                | 纯第三方 agent 拒。已在 `review` 时，空 `--note` 或与最近一条 `review` 日志同文（trim 后比较）幂等短路，不写日志不通知。                                                      |
| `status blocked`                       | 执行方、`is_open_turn` 会话、人                                                | 纯第三方 agent 拒；`--reason` 给原因（不收 `--note`）。                                                                                                                       |
| `status done`                          | 有效 owner、creator、人                                                        | 普通执行方拒（提示改用 `review`）；执行方自派/自任 owner 时可 `done`。                                                                                                        |
| `status cancelled`                     | `is_participant`（执行方、有效 owner、creator、人）                            | 纯第三方 agent 拒；**不可逆**，任何调用方（含人）都不能重开。                                                                                                                 |
| `status open`（从 `blocked`/`review`） | `is_participant`（含执行方本人）                                               | 当前状态必须是 `blocked` 或 `review`；纯第三方 agent 拒。                                                                                                                     |
| `status open`（重开 `done`）           | **仅限人**（`author == Human && session.is_none()`）且 `--note` 非空           | agent（含 owner/creator）一律拒；走专用窄写 `reopen_done`（SQL `WHERE status = 'done'`），不动通用终态守卫。                                                                  |
| `comment` 解封并投递（`to_assignee`）  | 人，或「自己不是执行方」的 owner / creator（`is_human                          |                                                                                                                                                                               | ((is_creator |     | is_owner) && !is_assignee)`） | 任务为 `blocked` 或 `review` 时同事务退回 `open`（记 `comment` + `status(open)` 两条日志）再 `Steer` 投递；否则只记 `comment` 后 `Steer` 投递。 |
| `comment` 只记账（执行方） | 执行方、`is_open_turn` 会话、自任执行方的 owner/creator | 只追加 `comment` 日志（`session_id = caller.session`），不改状态、不投递执行方、不发 `OwnerNotice`（不唤醒 owner 模型）。非终态解封只走 `to_assignee` 行。 |
| `comment` 只记账（第三方与终态） | 第三方 agent（含无会话匿名 `author=agent`）、终态任务上的任何评论 | 只追加 `comment` 日志（`session_id = caller.session`），不改状态、不投递、不通知。 |
| `assign` | `is_participant`，或未绑执行会话（`session_id` 为空）的卡允许任何 agent 自认领 | 终态拒；目标会话必须存在（或 `--new` 按模板新建）。同值幂等返回；改绑落库后撤回原会话排队信封并投递新会话（见 §5）。 |
| `set-owner`                            | 人、当前有效 owner、creator（守卫在幂等短路**之前**）                          | 非终态限定；目标须存在且为顶层会话；`None` 清空显式 owner 恢复跟随 creator；同值幂等不写日志不通知。                                                                          |

**并发控制（CAS）**：`status` 与 `comment` 解封读取 `max_activity_seq` 作为 `expected_seq`，`save_status` 在 SQL `WHERE` 里同时要求非终态与 `max_activity_seq = expected_seq`。水位只统计外部动静（人/agent 的 `comment`、`status`、`assign`、`edit` 等），排除 `turn_started`/`turn_ended` 轮次开关账与 `kind = 'comment' AND author = 'system'` 的内核系统说明评论——这两类都是内核记账/留痕，不让异步落地的系统说明把并发 `status` 或解封 `comment` 顶出伪冲突。同理，`list_comments` 只取 `kind = 'comment' AND author != 'system'`（信封评论窗口不被系统说明挤占），`list_tasks` 最近动静排序与 `activity()` 也排除系统说明；系统说明仍在 `list_log`（`task show` 时间线与 GUI 详情）完整可见。冲突时：

- `status`：直接报错（已结案报 `task {id} was closed meanwhile; reload it and decide again`，否则报 `task {id} changed concurrently (now ...); reload it and retry`），由调用方重读后重试。
- `comment` 解封：最多自动重读重试 1 次；第二次仍冲突时先把评论落库（不丢正文），返回 `comment saved, but task {id} changed concurrently (now ...); reload it and decide whether to deliver`——调用方不应盲目重发同一条评论。

## 4. 通知路由与文案（`notify_owner`）

`OwnerNotice` 共 6 个变体：

| 变体                               | 触发时机                                                                                                     | 正文要点                                                                                                                                                                                                                                                                       |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Review { note, actor }`           | `status review` 落库（非幂等短路）                                                                           | `{actor}提交待验收（状态 → review）` + note（空则不附）+ 先 `yomi task show <id>` 核对完成标准、`done`/`comment` 命令、完成标准不清时的处理边界（缺交付细节 comment 执行方；需人拍板的验收标准在最终回复里写明或用 `post_message` 请 creator 转达，不直接 comment 触发返工）。 |
| `Blocked { label, reason, actor }` | `status blocked` 落库                                                                                        | `{actor}报阻塞（状态 → blocked:…）` + reason + 用 `yomi task comment` 解锁（直接在当前聊天回复不会送达执行方）。                                                                                                                                                               |
| `Status { label, note, actor }`    | `done`/`cancelled` 落库、人重开 `done`                                                                       | 纯状态回报（`状态 → {label}` + note），**不带回复引导**；人重开 `done` 的 label 写 `open（人重开已结案任务）`。                                                                                                                                                                |
| `Reopen { body, actor }`           | 非 owner 本人把 `review`/`blocked` 退回 `open`（`status open` 或 `comment` 解封）且**已实际 `deliver` 成功** | `{actor}退回继续处理（状态 → open）` + 退回说明 + 已重新投给执行方的知会（不用回复）。`deliver` 失败不发；`caller.session` 正在跑本任务轮而未重复投递时不发；有效 owner 本人退回时自跳过。                                                                                     |
| `OwnerChanged` | `set-owner` 改派成功、`create` 显式 `--owner` | 告知被设为有效 owner 与当前状态；`review`/`blocked` 时附对应处理命令，其余状态说明 `review`/`blocked`/结案时会通知它、普通评论用 `task show` 查看。 |

**目标解析（`resolve_notify_target`）与自跳过**：

1. 显式 `owner_session_id` 非空且会话仍存在 → 发给该 owner。
2. 显式 `owner_session_id` 会话已不存在 → 若 `creator_session_id` 存活、不等于该 owner、**且不等于任务执行会话 `task.session_id`**（回退给执行方自己只会再被自跳过），**回退发给 creator**，通知开头加一行横幅注明原 owner 会话已不存在、暂发 creator 并给出 `set-owner` 改派命令，投递成功后打一次 `warn!`。
3. 未指定显式 owner → 发给存活的 `creator_session_id`。
4. 以上都不满足 → 返回 `None`（**不做空白会话重建**，重建出的会话没有原渠道绑定与上下文）。`review`/`blocked` 这类等人处理的状态回报（`is_actionable_status`）在目标为 `None` 或 `input_bus.publish` 投递通道失败时，会在账本追加一条 `LogAuthor::System` 的 `comment` 说明未推送给任何会话（附具体原因）并提示用 `set-owner` 或面板处理；终态、解封与接手知会只打 `warn`（普通评论不调用 `notify_owner`），不刷账本。`resolve_notify_target` 本身纯解析不打 `warn!`（只读 `show`/`envelope` 也调它），回退成功的 `warn!` 在 `notify_owner` 实际投递处打一次。

自跳过条件：`target.session_id == task.session_id`（owner 就是执行会话）**或** `Some(target.session_id) == caller.session`（收件人就是本次实际操作会话）。注意自跳过只比较这两个，不用 `caller.actor`——否则子代理向父会话 owner 交件会被误跳过。`notify_owner` 投递失败打 `warn!`（状态类回报另落上述系统说明），不回滚已落库的状态。

**`TaskNotice` 轮的下游信号隔离（`Stopped.origin`）**：`notify_owner` 发送 `AgentInput::Steer { content, origin: Some(InputOrigin::TaskNotice { task_id }) }`。

- 轮次账与取消隔离：`track_turn_start` 只对 `InputOrigin::Task` 调 `TurnTracker`，`reaper` 只结算 `Task` origin 的 `Stopped`，`Conductor::active_task` 与 `mailbox::is_task_input` 只认 `Task`——所以 `TaskNotice` 轮不写 `turn_started`/`turn_ended`、不占 `running`/`running_sessions`、不会被任务处于 `review`/`blocked`/`done` 的 `Closed` 门禁丢弃，也不会被 `CancelTask` 停轮或从 mailbox 撤回。它也不走 `steer_mailbox_item` 提升（与 `Task` 一样拒绝提升成 `origin: None`）。
- `Review` 通知末尾给验收操作与 owner 职责说明：先 `task show` 核对再验收（`done` 结案 / `comment` 退回 `open` 并投给当前绑定的执行方 / 需人拍板事项按本会话有无绑定聊天分别走「回复里写明并保持 review」或 `post_message` 给任务发起方转达）；纯文本回复不写进账本也不投递给执行方（只留会话记录，有绑定聊天时才发到该聊天）。
- 渠道投递（`delivery_pool` → `settle_deliver` → `deliver_reply`，只作用于有路由且非 watch 会话；watch 会话与无渠道映射会话本就无渠道输出）：`TaskNotice` 轮强制把 `deliver_reply` 走「新发回复 + `freeze_with` 冻结状态卡」分支（与 mid-run posts / mention 同路），owner 回复以**新消息**发到 `external_chat_id` 而不是静默原地改卡，且 `freeze_card` 不发 `send_settle_reaction`（不在粘性 `last_user_msg` 旧消息上贴 DONE）；`settle_deliver` 对 `TaskNotice` 跳过 `notify_run_subscribers`（不发「run finished」订阅完成卡）。
- TUI（`tui/src/app/events.rs`）对原先发桌面通知的 `completed`/`failed`/`max_iterations`/`tool_loop` 分支、GUI（`events.ts`）对全部 5 个终态分支，在 `Stopped` 的 `origin` 为 `task_notice` 时跳过桌面通知（TUI 的 `cancelled`/`shutdown` 本就不发桌面通知）；UI 收尾、消息合并、错误气泡与应用内提示照常。例外（有意保留）：GUI 的 `AgentEvent::Error` 不携带 `origin`，非可恢复错误（`fail_agent` 失败、轮前自动压缩失败）仍会发桌面 `"Agent error"` 提醒——通知轮真失败时不能静默丢单（`Stopped::Failed` 的 guard 对无前置 `Error` 的直接失败路径仍生效）。TUI 的 `Error` 分支本就不发桌面通知（只更新应用内 info bar），两端差异在此。
- `InputOrigin` 只随 `Stopped.origin` 上事件总线与 wire（不写进会话 JSONL 消息 `_meta`；`Running` 不带 `origin`）。旧端若在 Hello 之后收到含 `task_notice` 的 `Stopped` 帧，会按 `Undecodable` 跳帧并由随后的 `StateChanged{Idle}` 复位相位——但按协议纪律 `task_notice` 变体属枚举 breaking，已记入 wire History 36（搭 #20 的 35→36 一起发布；若 #20 先合且中间另发版本，需重新评估是否抬协议号）。

`TaskDetail` 另带三个带 `#[serde(default)]` 的增量字段（wire 36 内不升版）：`owner_session_missing`（显式 owner 非空但会话已不存在）、`resolved_owner_session_id`（`resolve_notify_target` 解析出的目标会话：显式 owner 存活时为显式 owner，显式 owner 缺失且回退满足条件时为 creator，显式 owner 缺失且无回退时为 `None`；无显式 owner 的自派卡为 creator 但发送时按自跳过不推）、`running_sessions`（内存中当前持有本任务活跃轮次的会话列表，改绑后旧轮未结束时可能不止一个）。CLI `task show` 的 `owner` 行格式为 `owner    : <显式 owner id>`（冒号后首 token 恒为显式 owner id），失效回退说明放括号后缀里；脚本取 id 用 `awk -F': *' '$1=="owner"{print $2}' | awk '{print $1}'`。

## 5. 状态迁移后的执行方投递与取消

- **暂停态（`review`/`blocked`）与终态拦旧轮 + 账本留痕**：`turn_started`（`TurnTracker`）与 `record_turn_started` 在任务终态、`review` 或 `blocked` 时拒绝开轮；`TurnTracker::turn_started` 对这三类返回 `TurnStart::Closed` 并打 `warn!`（`drop queued task input: task is closed` / `task is paused`），`agent.rs` 收到 `Closed` 后清掉 turn origin 并直接丢弃该批输入（不起轮、不记新 `turn_started`）。其中 **`review`/`blocked` 暂停态丢弃**额外由 `note_skipped_queued_input` 在 `task_log` 写一条 `LogAuthor::System` 的 `comment`（说明有一条排队输入因暂停未执行、如何重发或解封）并 `notify_changed`——在面板时间线（`list_log`/`task show`）可见；这类系统说明不进 `list_comments` 信封评论窗口、不推进 `max_activity_seq` CAS、不参与列表最近动静排序。每批被拒开轮写一条（交错来源或超批量上限拆成多批时各写一条）。终态丢弃只 `warn` 不刷系统评论（结案后清理迟到信封是常态）。正常解封（`comment` 解封、`status open`、人重开 `done`）都**先在事务里把状态改回 `open` 再投递**，主竞态由 CAS 拦截、不会被这道守卫误拦（残余极端交错窗口见 §6）。被丢弃信封若含未落成评论/状态说明的新指令，仍不做自动重排队（见 §6）。
- **`status open`（`blocked`/`review` → `open`）**：落库后用 `Steer` + `Task` origin 投复工信封。无 `--note` 时带回上次阻塞原因（`继续处理。上次阻塞原因：{reason}`；有 `on` 无 reason 时写 `继续处理（上次阻塞于 {on}，未注明原因）`；`review` 无阻塞信息则为 `继续处理。`）。若 `caller.session` 本身正在跑本任务轮（`running_task_of(sid) == Some(task.id)`，如执行方自解封），不再往自己当前轮塞重复信封，也不发 `OwnerNotice::Reopen`（状态与日志照写）；其余情况先 `deliver` 成功后再发 `OwnerNotice::Reopen`（非 owner 本人解封且满足自跳过条件时不发）。
- **`comment` 解封**：`reopen` 分支在同事务里写 `[comment, status(open, "")]` 两条日志（`comment` 的 `session_id` 写实际操作会话 `caller.session`，自动解封的 System `status(open)` 行 `session_id` 为 `None`）并 `Steer` 投递（trigger 为原评论正文，`seq` 取 `comment` 那条日志的 seq 用于信封去重）；跨角色解封在 `deliver` 成功后再发 `OwnerNotice::Reopen`（投递失败直接返回错误、不发「已重新投」知会），不再额外发 `Review` 提醒。
- **终态取消（`done` / `cancelled`）**：先 `save_status` 落终态与 `notify_changed`，然后调 `cancel_task_turn`：
  - `stop_running`：`prior_status == Review && change == Done` 时为 `false`（`review → done` 只撤排队信封，让执行方收尾轮正常说完，按原轮结局收口为 `completed`，不写 `cancelled`）；其余终态（`open`/`blocked` → `done`/`cancelled`）为 `true`。
  - `cancel_task_turn` 在函数入口取签发水位 `cutoff = Utc::now()`；目标集合 = `runtime.cancel_targets(&task.id)`（内存中正在跑该任务的会话 + mailbox 里还有该任务未消费信封的会话）∪ 当前 `task.session_id` 兜底，**排除 `caller.session` 自身**（发起这次 RPC 的会话当前轮不自停，由它正常说完收尾话；子代理代父会话结案时只排除子代理自身，仍向父会话发 `CancelTask` 停父会话执行轮）。向其余目标发 `AgentInput::CancelTask { task_id, stop_running, cutoff }`。
  - conductor 处理 `CancelTask`：先 `mb.retract_task(task_id, cutoff)` **只撤回入队 `enqueued_at <= cutoff` 的本任务未消费信封**（只匹配 `InputOrigin::Task` 的 `User`/`Steer`，含 steer；保留其他任务排队项、`TaskNotice` 通知与水位后新投的信封，有撤回才 `emit_mailbox_changed`）；仅当 `stop_running == true` 且该会话 `active_task()` 为 `(task_id, claimed_at)` 且 `claimed_at <= cutoff` 时才 `cancel_active(&sid, mailbox, false, false)` 停当前轮（不清 mailbox 其余项、不中止 `/btw` 旁问、不停 `TaskNotice` 通知轮）。`stop_running == false` 时不停轮。
  - **为什么带 `cutoff`**：Conductor 对 `input_bus` 每条输入独立 `tokio::spawn`，「先 `done` 撤旧信封/停轮，紧接重开 `open` 投复工信封」在接收有序但执行并发时，旧 `CancelTask` 可能晚于新信封入队甚至晚于新轮认领才跑。水位保证晚到的旧取消只影响它签发前已入队/已认领的工作，不撤复工信封、不停重开新轮（否则任务已 `open` 却无人执行）。`cutoff` 只存在于进程内 `AgentInput`，不进 wire。
- **人重开 `done` 的知会顺序**：先 `deliver` 投递重开信封给执行方，成功后再给有效 owner 发 `OwnerNotice::Status`（`open（人重开已结案任务）`，`caller_session` 传 `None`，只按 owner==执行方自跳过）；投递失败返回错误、不发知会（与 `status open` 口径一致）。
- **`set-owner` 与 `create --owner` 的接手通知**：`set-owner` 只给改派后的**新有效 owner** 发 `OwnerNotice::OwnerChanged`（不给旧 owner 单独发通知；若新有效 owner 等于执行方或等于 `caller.session` 则被自跳过）。`create` 显式指定 `owner_session_id` 时也在建卡后给 owner 发 `OwnerChanged`（`--start` 时先 `deliver` 给执行方成功再发；未指定显式 owner 即跟随 creator 时不发；同样走自跳过）。
- **`assign` 改派投递与撤回**：`assign` 落库 `session_id` 与 `assign` 日志后（同值 `task.session_id == 目标` 在写日志前幂等返回，不写重复日志、不投递）：先向原执行会话（`previous` 存在且不等于新会话）发 `AgentInput::CancelTask { task_id, stop_running: false, cutoff }`（conductor 走 `retract_task` 撤回其 mailbox 里入队 `enqueued_at <= cutoff` 的本任务 `User`/`Steer` 排队信封，**不停旧会话在跑轮、不拉起新模型轮**，`publish` 失败只 `warn`），随后仅当 `task.status == Open` 且 `caller.session != 新会话` 时向新执行会话 `deliver(steer=true)` 投递标准任务信封（含正文、最近评论、状态说明；失败返回带恢复指引的 `task ... reassigned to ... but handing it to the agent failed` 错误，绑定已落库不回滚，重跑同值 `assign` 幂等不补投，需由人或非执行方 owner/creator 评论触发 `open` 任务投递）。`caller.session == 新会话`（投给自己当前会话）或任务处于 `review`/`blocked`（暂停门禁会丢弃任务输入并写「已跳过开轮」说明）时跳过本次投递（撤回旧会话排队信封仍执行），前者 CLI 提示直接干活交 `review`，后者留待解封（`status open`/评论解封）时投递。`assign` 不给 owner 发 `TaskNotice`；若改绑时其他会话仍有本任务在跑轮次，日志 `body` 与 CLI 输出注明未取消（其未收口轮仍可交 `review`/`blocked`）。

## 6. 已知边界与明确不做

- **协作护栏而非安全沙箱**：不传 `caller_session_id` 即视为人，本机任何进程都能以人身份调用；护栏防的是守规矩的模型与脚本误操作。
- **`TaskNotice` 残余边界**：
  - 通知轮在 GUI/历史里仍是普通 steer 外观（`is_steer` 元数据，无专属气泡样式）；`Running` 期间实时状态卡照常物化与 PATCH（`Stopped` 时冻结并新发回复消息）。
  - 冻结的状态卡面文案用各 split 轮共用的轮次收据 `✅ **Done** — …`（表示这一轮跑完，卡面无任务编号，下方紧跟 owner 的新回复消息），只是不贴 DONE emoji reaction、不原地改写旧消息。
  - 若 `Stopped` 事件极端丢失，渠道 `tick` 巡检按 `Timeout` 兜底结算残余 buffer 时拿不到 `origin`（传 `None`）：该窄路径仍可能走 `settle_card` 贴 `SOB`（😭）表情、卡面写 `⏰ Timed out` / `⏰ Session lost (timed out)`，并在 `reply_msg_id` 非空时发 `RunEndStatus::Failed`（`failed` 文案，不是 `finished`）订阅卡。`obs.sweep_dead_sessions` 孤儿卡清扫同属无 `origin` 的 `Timeout` 路径（有 `is_quiet`/`has_buffer` 让步，仅在异常残留孤儿卡时触发）。
  - GUI 的 `AgentEvent::Error` 非可恢复错误仍发桌面 `"Agent error"` 提醒（见 §4 末，通知失败不静默）。
  - GUI 内轻提示不按 `origin` 区分：owner 会话标未读与 `attentionItems` 完成记录（均由 `state_changed` → `idle` 驱动，进 `AttentionBox`）以及桌面宠物 `Completed` notice / `Happy` 心情（`Notification::AgentActivity::Stopped` 驱动，`conductor` 镜像不带 `origin`）。这些是会话级「有动静/回完一轮」提示而非外部强提醒，保留。
  - `TaskNotice` 轮运行中并入人类无来源 steer 时，整轮 `turn_origin` 仍为 `TaskNotice`（每轮单一 origin，与 `Task` 轮吸收人类 steer 同粒度）：该混合轮按通知轮收尾（新发回复、不贴 DONE、不弹完成 toast），人类侧仍收到新消息回复。
  - 无渠道映射的纯内部/headless owner 会话收到 `TaskNotice` 仍会拉起一轮模型处理（owner 可能是另一个干活的 agent，不做静默丢弃防断链；模型回复只写会话记录）。
- **丢弃旧信封不做自动重排队**：`TurnStart::Closed` 丢弃输入，`review`/`blocked` 会写一条不含原文摘要的系统说明评论（`TurnTracker::turn_started` 只收 `task_id`/`session_id` 不收正文；该说明只进时间线，不进信封评论窗、不触发 CAS），不自动把旧信封内容转存为新任务输入或重排队；正常解封先落 `open` 再投递、主竞态由 CAS 拦截，仅剩「旧轮在解封 commit 之后才重新发起交件」的极端交错窗口（见 §5 守卫说明）。
- **普通评论不唤醒 owner 的代价**：执行方中途普通评论只进账本，若执行方随后交 `review`/`blocked` 或人触发解封，owner 会在通知后通过 `task show`/信封看到评论；若执行方只写评论不报状态就结束等待，owner 不会被叫去看（所以信封已提示需要 owner 处理就报 `review`/`blocked`）。且 owner 收到通知后的纯文本回复只发绑定聊天与留会话记录、不写进任务账本也不投递给执行方，闭环仍需 owner agent 调 CLI 或人在面板操作。
- **无显式 owner 的人建卡不推会话提醒**：人（GUI/无会话终端）建卡未指定 `--owner` 时 `creator`/`owner` 均为空，交 `review`/`blocked` 只落 System 断链说明与面板 `review` 角标（GUI 详情页 `owner` 行 `human / panel` 附悬停说明，CLI `show` 附说明后缀），需人在面板处理或先 `set-owner`。
- **owner 通知不做空白重建**：owner/creator 会话全灭时只落 System 评论与 `warn`，需要人或 `set-owner` 指定新 owner。
- 不做第三方 `task subscribe` 订阅表；不做 task 专属飞书卡片（owner 是渠道会话时由 owner 自己回复渠道）；不引入新的通知总线；不提供 `--as-human` 开关；不内置 `task wait`；不对「一轮跑完但未报状态」做猜测性黄标提醒（已移除 `no outcome` 标记）。
