# 任务验收（review）与负责人（owner）设计

> 状态：**已实施（2026-12-18）**。实施基线 `origin/main`（`bc722646`），分支
> `feat-task-review-owner`（worktree `~/repos/yomi-wt-task-review-owner`），迁移 v33、wire 36。
> 现行行为以 `task-system.md`、`task-communication.md` 和 `crates/cli/docs/tasks.md`
> （`yomi doc tasks`）为准；本文保留设计推理与实施核对清单，§1 的「当前」指实施前状态。

> **信封与 owner 通知文案精简修订（2026-12-18 后续，未改 wire/schema）**：
> 在下方第三轮修订基础上再做文案收敛：① 信封尾段删去 `此前已跑 {turns} 轮`（`turn_count` 含未收口轮与跨会话轮，轮内 steer 时会虚高），固定写「一轮结束不等于任务结案；{headline}」；② 「上一轮结束于」改为仅在非 `completed` 异常结局时输出「上一次已收口轮次的异常结局：…（非任务结案，供参考）」，避免轮内 steer 误示当前轮已结束；③ 尾段补 `yomi doc tasks` 指针；④ Review/Blocked 的 `OwnerNotice` 统一「投给当前绑定的执行方」「纯文本回复不进账本也不送执行方」，并把「最终回复写待确认问题」限定在有绑定聊天时（无绑定聊天改用 `post_message` 联系 creator）；⑤ `task show` 非 `assign` 日志行尾附会话 id 后 6 位；⑥ `crates/cli/docs/tasks.md` 瘦身为纯 CLI/agent 手册（GUI 与内核实现细节以 `task-system.md` / `task-communication.md` 为准，不再在 CLI 文档重复）。下文历史模板原文保留作溯源，冲突处以本块为准。

> **短消息与按节文档引导修订（2026-12-19，未改 wire/schema）**：
> 在上一轮精简基础上再收敛模型可见 prompt：① 信封尾段压成最小命令骨架 + 动态 `review_effect` + 静默坑护栏（勿 `comment` 提问后停等、报完 `review`/`blocked` 结束本轮），删去 `--on` 取值说明与 `yomi task list --session --active` 尾注，规则指针改为按节查询 `yomi doc tasks 执行方`（未读过请先读）；② `OwnerNotice::Review` 保留 `done`/`comment` 骨架与「退回 open」「纯文本回复不会送达执行方」提醒，`post_message` 拍板细节移交 `yomi doc tasks owner` 节；`OwnerChanged` 不再整段抄命令模板，统一指向 `yomi doc tasks owner`；③ 任务 CLI `status`/`assign` 回执删同义反复与 GUI `Tasks panel` 字样（保留 `end this turn now` 停轮提醒与 `binding updated only` 等脚本依赖子串），`main.rs` `--help` 子命令摘要改单行短句并在 `status --help` 写明 `--note`/`--reason` 互斥；④ `service.rs` 并发/结案重读报错直接给出 `yomi task show {id}`。下文历史模板原文保留作溯源，冲突处以本块与 `tasks/notify.rs` 现行代码为准。

> **第三轮修订（2026-12-18，设计复盘后最小收口，未发版仍搭 wire 36）**：
> 本节覆盖下文及第二轮修订块中与之冲突的条目（尤其是下文 `OwnerNotice::Comment`、`assign` 不投递/不改语义、§696「不改 `assign` 语义」与「执行方评论回报 owner」相关表述）：
>
> 1. **执行方普通评论不再唤醒 owner**：删除 `OwnerNotice::Comment`。执行方与 `is_open_turn` 旧会话的非解封评论只记 `comment` 日志 + `notify_changed`（面板刷新），不投递、不发 `Steer` 给 owner，省掉「无需回复确认」的知会拉起整轮 owner 模型的成本与上下文污染。owner 被 `Review`/`Blocked` 唤醒后按通知先 `task show`，或经发给执行方的信封最近评论看到；信封 `comment_effect` 固定写「只记账、不推送 owner」。需要 owner 立即处理时执行方应报 `review`/`blocked`（信封文案同步改为如此引导）。
> 2. **`assign` 改绑即投递并撤回旧会话排队信封**：不再「只改绑定不投递」。同值 `assign`（目标==当前 `session_id`）在写日志前幂等返回；改绑落库后先向原执行会话发 `AgentInput::CancelTask { stop_running: false, cutoff }`（只撤未消费旧排队信封，不停旧会话在跑轮、不唤醒旧会话模型），再向新执行会话 `deliver(steer=true)` 投标准任务信封（含最近评论与状态说明；失败返回已改绑但投递失败的错误）。`caller.session == 新会话`（指派给自己当前会话）时跳过新会话投递，CLI 提示直接开工交 `review`。`assign` 仍不改 owner、不给 owner 发 `TaskNotice`；旧会话未收口轮仍可交 `review`/`blocked`。
> 3. **`create` 显式 `--owner` 发接手通知**：建卡指定了显式 `owner_session_id` 时（区别于跟随 creator），落库后给 owner 发 `OwnerNotice::OwnerChanged`（`--start` 时先 `deliver` 给执行方成功再发；自跳过 owner==执行方或 owner==`caller.session`）。`OwnerChanged` 默认状态文案同步改为「`review`/`blocked`/结案会通知，普通评论用 `task show` 看」。
> 4. **人重开 `done` 顺序对齐**：与 `status open` 一致改为先 `deliver` 重开信封成功、再发 owner `Status` 知会（投递失败不发知会）。

> **第二轮修订（2026-12-18，四路复审后落地，同 PR #20）**：初版实施后按评审结论做了权限、身份、并发与文案收口。
> 本节是现行行为的权威补充，**覆盖下文与之冲突的初版设计条目**；下文保留初版推理与核对清单供溯源（其中 `transfer` 一律已改名为 `set-owner`，不设 alias）。
>
> 1. **命令命名（覆盖 §2、§6、§7.1、§7.3、§8、§9）**：`yomi task transfer` 改名 **`yomi task set-owner`**（子命令 `SetOwner`，无 `transfer` alias；`main.rs` command map 同步改）。
>    - `set-owner` 权限限**人、当前有效 owner 或 creator**（不是初版 `:515` 写的「owner 转让本身不限制调用方」，执行方不能自封 owner 绕过 `done` 门禁）；权限守卫在「同值幂等短路」**之前**，终态拒改。
>    - owner 目标必须是**存在的顶层会话**：拒绝 `sub_…` 前缀或 `SessionOrigin::Subagent` 会话、不存在的会话与空白字符串（`Some("")` 报错 `pass null to clear`，清空走 `--clear` / `None`）。`create --owner` 同一校验，空串视同未指定。
>    - 改 owner 成功后给**新的有效 owner** 发 `OwnerNotice::OwnerChanged` 接手通知（附当前状态与 `review`/`blocked` 对应指引；新 owner 等于执行方或 `caller.session` 时自跳过）。初版 §6 表格里「不发 `Steer` 通知任何人」作废。
>    - `TaskSetOwner` 与 `TaskCreate` 的 `owner_session_id` 在 dispatcher 与服务层统一 trim。
> 2. **身份与护栏定位（覆盖 §4.3、§5.1 身份描述，补 D4/D8）**：
>    - `resolve_caller` 对非空 `caller_session_id` **fail-closed**：会话在本 daemon 不存在直接报错拒写，**不再按 `Human` 处理**；只有未传或空白（trim 后为空）会话 id 才是人（或旧客户端 `fallback_author`）。`Caller::from_session` 与 `parse_task_caller` 统一 trim 过滤空串。
>    - CLI `assign`/`set-owner` 的裸 `--session`（不带值）只认 `$YOMI_SESSION_ID`（`own_session_for_write`），无则报错 `no $YOMI_SESSION_ID for bare --session...`，**不回退目录最近会话**；只读 `list --session` 保留目录回退。
>    - 文档与错误信息明确：这是**协作护栏而非安全沙箱**（本机进程不传会话身份即为人）。owner 下拉/会话候选 GUI 选择器后置不做，owner 输入仍是手填 `sess_…`。
> 3. **权限矩阵收口（覆盖 §4.4 表与 §10「`blocked`/`cancelled` 权限不动」）**：集中在 `TaskRoles`（`notify.rs`）+ `roles()`：
>    - `review` / `blocked`：限执行方、**`is_open_turn` 会话**（改绑后仍持有本任务 `task_open_turn` 未收口轮的旧会话）或人；纯第三方 agent 拒。
>    - `cancelled`：限 `is_participant()`（执行方 / 有效 owner / creator / 人），**纯第三方 agent 拒**；且 `cancelled` **对所有人不可逆**。
>    - `status open`（`blocked`/`review` → `open`）：限 `is_participant()`（**含执行方本人**），纯第三方拒。
>    - `done` → `open`（D2）：**仅限人**（`author == Human && caller.session.is_none()`）且 `--note` trim 后非空，走专用窄写 `TaskStore::reopen_done`（SQL `WHERE id = ? AND status = 'done'`），不改 `save_status` 的通用终态守卫。重开后给执行方 `Steer` 带原因信封，并发 `OwnerNotice::Status { label: "open（人重开已结案任务）", .. }`。
>    - `assign`：限 `is_participant()`，或 `task.session_id` 为空（未绑执行方）时允许任何 agent 自认领；终态拒；改绑**不取消旧会话在跑轮**，若 `runtime.active_turns()` 有其他会话仍在跑本任务，在 `assign` 日志 body 与 CLI 输出第二行注明（其未收口轮仍可交 `review`，`done`/`open` 权不给它）。
>    - `comment`：`to_assignee = is_human || ((is_creator || is_owner) && !is_assignee)`，`reopen = to_assignee && matches!(status, Blocked | Review)`（初版 §4.4 代码块口径保持）；`report_to_owner = is_assignee || is_open_turn`（持未收口轮旧会话的评论也回报 owner）；`comment`/`status` 日志的 `session_id` 写 `caller.actor`。
> 4. **并发与幂等（覆盖 §4.4、§9「失败回退只记评论」）**：
>    - `TaskStore::save_status(task, logs, expected_seq)` 增加 CAS：SQL 子查询比较 `MAX(seq)`（**排除 `turn_started`/`turn_ended`** 的 `max_activity_seq`）。纯轮次开收口不触发伪冲突；并发评论/状态/改绑/编辑不被旧快照覆盖。
>    - `status` CAS 失败直接报错：`was closed meanwhile`（已被结案）或 `changed concurrently (now ...); reload it and retry`。
>    - `comment` 解封 CAS 失败自动重读重试最多 1 次；第二次仍失败时**先把评论 `append_log` 落库**再返回 `comment saved, but task ... changed concurrently ...; reload it and decide whether to deliver`（不再静默把评论当普通评论投给执行方）。
>    - `review → review` 幂等短路：已在 `review` 时，`--note` trim 后为空**或**与最近一条 `reason = "review"` 日志 body（trim）相同 → 直接返回，不写日志、不重复唤醒 owner（带新说明的正常记录并通知）。
> 5. **终态取消粒度（覆盖 §4.4 `done` 行、§7.3 `ConfirmDialog` 文案）**：
>    - `AgentInput::CancelTask` 改为 `{ task_id, stop_running: bool, cutoff: DateTime<Utc> }`（复审补充 `cutoff`）。conductor 只 `retract_task` 撤入队 `enqueued_at <= cutoff` 的本任务信封；仅当 `stop_running && running_this`（当前活跃轮 `task_id` 匹配且 `claimed_at <= cutoff`）才 `cancel_active`。
>    - `TaskService::status` 终态时调 `cancel_task_turn` 但**排除 `caller.session` 自身**（不再按 `is_assignee` 整体跳过——子代理代父会话结案时仍停父会话轮）：`review → done` 传 `stop_running = false`（**只撤排队信封，不打断执行方收尾轮**，按原轮 `completed` 收口）；`open`/`blocked` → `done`/`cancelled` 传 `true`。操作者自己的会话不收 `CancelTask`，正常结束本轮。
> 6. **重开投递与知会（覆盖 §4.2.6、§4.4 `status open` 行、§5.1 `OwnerNotice` 枚举）**：
>    - `OwnerNotice` 共 6 个变体：`Comment`、`Review`、`Blocked`（从 `Status` 拆出，文案带 `报阻塞（状态 → blocked:…）` 与解锁指引）、`Status`（`done`/`cancelled`/人重开 `done`，无回复引导）、`Reopen { body, actor }`（非 owner 本人解封且实际投递成功后知会有效 owner，自跳过生效；未投递不发）、`OwnerChanged`。
>    - `status open`（`blocked`/`review` → `open`）改用 **`deliver(..., steer = true)`（`Steer` + `Task` origin）** 而非初版的 `User`（`User` 只留 `create --start`），可唤醒 `sleep`；若 `caller.session` 正在跑本任务轮（`running_task_of` 命中）则不重复投递；无 note 时 fallback 带回上次 `blocked_on`/`blocked_reason`（`review` 无阻塞信息为 `继续处理。`）。
>    - `notify_owner` 自跳过比较 `task.session_id` 与传入的 **`caller.session`**（不是初版写的 `caller.actor`），避免子代理向父会话 owner 交件被误吞。`actor_label` 第 6 档返回 `"agent"`。
>    - owner 通知仍用 `origin: None` 的 `AgentInput::steer`（`InputOrigin::TaskNotice` 隔离留后续独立 PR）。
> 7. **owner 可达性与信封（覆盖 §2、§5.1、§5.3）**：
>    - `resolve_notify_target`：显式 owner 会话存在用它；不存在则回退仍存活的 `creator`（不等时），通知开头加横幅注明原 owner 已不存在并给出 `set-owner` 命令，打 `warn!`；都没有返回 `None`（不重建空白会话）。`review`/`blocked`（`is_actionable_status`）在 `None` 时往账本写一条 `LogAuthor::System` 的 `comment` 说明未推送并提示 `set-owner`；其他类型只 `warn`。
>    - `TaskDetail` 新增带 `#[serde(default)]` 字段：`owner_session_missing`、`resolved_owner_session_id`、`running_sessions`（wire 36 内增量不升版）。`task show` 的 `owner` 行恒打，首 token 为 owner id（或 creator；无 owner/creator id 时为 `(none …)`，不再写面板指引），失效回退放括号后缀（如 `(missing — falling back to creator …)`），便于脚本取 `$2` 首词。
>    - 信封 `envelope()`：评论改走 `list_comments` 专查（不被轮次日志挤掉），归属标签按 `entry.session_id` 比对 `task.session_id`/`effective_owner()`/`creator_session_id`（标注「你（执行方）/ owner / creator / agent」，人/系统另标）；新增 `last_status_note` 段（排除 trigger seq，跨会话/压缩找回交付说明与阻塞原因）与 `last_turn_end` 上一轮结局；`review`/`blocked`/`comment` 后缀按 `resolve_notify_target` 与 `session_can_done` 写**真实通知效果**（通知 owner / creator（发起方）/ owner 是自己不另发 / 不通知任何会话）。`session_can_done` 走完整角色口径（子代理经 `actor` 匹配父会话 creator/owner）。
> 8. **列表与 GUI（覆盖 §7.3 第 2–4 条）**：
>    - `list_tasks` 排序与 `activity()` 的 `last` 取最近一条**非轮次**日志（无则回退最新日志 / `updated_at`），同刻 `id DESC`；`last_turn` 仍按 `task_open_turn`/`turn_ended` 另算。CLI `task list` 五列 `ID / STATUS / AGE / TITLE / LAST`，`AGE` 取 `running_since` 或 `last.created_at`。
>    - `review` 色改 `warning`（`statusPill`/`accent`/`entryDot`，不用 `info`），Review tab 计数 >0 时 `text-warning font-medium`；**删除 `outcomeMissing` 与全部 `no outcome` 黄标**；Active tab 加 tooltip；侧边栏 `ActivityBar` 在 `taskRevision` 变化时（带请求序号竞态守卫、不轮询）拉 `taskCounts` 给 Tasks 图标加 `review` 计数角标（`99+` 封顶）。
>    - 抽屉按钮：`review` = `Request changes`（草稿作评论解封投递，空草稿聚焦并提示）/ `Done` / `Cancel`（无 `Reopen`）；`blocked` = `Reopen`（草稿非空走 `comment`，空走 `status open`）/ `Done` / `Cancel`；`done` = `Reopen`（弹必填原因 Modal，`pending.kind = "open-done"`）；`cancelled` 无状态按钮。`Done`/`Cancel`/`Reopen(done)` 统一用 `<Modal>` + `Status note` textarea（`ConfirmDialog` 不再用于 `pending`），草稿预填进 `pendingNote`；**`act` 返回 `Promise<boolean>`，失败时弹窗不关、说明与草稿保留**。
>    - owner 输入 placeholder：有 creator 时 `sess_… (blank = follows creator)`，无 creator 时 `sess_… (blank = panel only)`；新建任务框 placeholder `sess_… (blank = panel Review only, not pushed to a session)`。owner 短 id 点击复制、箭头打开会话、显式 owner 缺失时显示 `owner session missing — falls back to … / not notified`。
> 9. **CLI 输出与文档（覆盖 §7.1）**：`status` 成功首行保持 `#id  status`，在 agent shell（有 `$YOMI_SESSION_ID`）追加第二行停轮提示（`review`/`blocked`/`done|cancelled`）；`blocked` 的说明走 `--reason` 不走 `--note`（`StatusChange::parse` 对误传 `--note` 报错指明 `--reason`）。`create` 非 `--start` 输出注明 `not delivered` 及触发投递的条件；`assign` 输出首行 `#id status session` 后附「只改绑定未投递 + 自干交 review」提示与旧会话在跑提醒；`set-owner` 输出 `#id  title  (owner: <有效 owner>)`，无 owner/creator 时附只在面板处理的提示。`scripts/client.py` 协议号同步 36，`wire/mod.rs` History 36 注释写准权限与增量字段。`evals/task-ledger-e2e.sh` 用 `set-owner` 并补真 owner 路由、收尾轮立即 `done` 不停轮、纯 CLI 权限/D2/D4/B7/B1 场景。

## 1. 背景与已确认的原则

当前任务的落库状态只有 `open` / `blocked` / `done` / `cancelled`（`running` 仅在内存）。
存在的问题：

1. 信封要求「收尾必须声明结局」且只列 `status done` 和 `status blocked` 两条正式命令；
   `done` 又不可逆、终态评论只记账不投递，长程任务的执行方一旦把阶段成果报成 `done`，
   创建方就接不回去了。
2. 现在 `task status done` 对调用方不设身份限制：执行方、creator、人、第三方 agent 都能把
   非终态任务标成 `done`（见 `service.rs` `status()`）。`status open` 只放行 `blocked`，
   `comment()` 只对 `blocked` 做评论自动解封。
3. 执行方的评论和 `done` / `blocked` / `cancelled` 通知固定发给 `creator_session_id`
   （发起会话）。`creator_session_id` 创建时写入后不变，且人直接在 GUI 或无会话终端建卡时
   它是 `None`。现有的 `yomi task assign` 改的是 `tasks.session_id`（执行会话），不改
   跟进/回报接收方，也不投递、不停旧执行方的轮次。

hrli 于 2026-12-18 拍板的方向：**`done` 由 owner 或 creator 来标（人操作也能标 `done`），
不由执行方直接给自己的交付关单**。配套结论：

- 新增一个非终态 `review`：执行方交件后进入 `review` 并结束本轮、等验收；退回继续走
  评论或 `status open`；验收通过由 owner / creator / 人标 `done`。
- 新增可空字段 `owner_session_id` 表示当前跟进与验收会话，默认跟随 `creator_session_id`，
  支持显式指定和转让。执行方回报只发给一个会话（有效 owner），避免同时唤醒两个会话各自转达。
- 保留现有四种身份/投递主通道与日志只追加原则，不引入 `doing` 状态、不改 `done` 终态不可逆。

## 2. 角色、字段与术语

| 角色 | 落库字段 | 含义 | 可变性 |
|---|---|---|---|
| creator（发起方） | `tasks.creator_session_id`（已有） | 谁建的任务：agent 建卡取 `caller.actor`（子代理归父会话）；人经 GUI 或无 `YOMI_SESSION_ID` 的终端建卡为 `None` | 创建后不变（历史事实） |
| assignee（执行方） | `tasks.session_id`（已有列名不改） | 谁干活、任务信封与解封评论投给谁 | `task assign` 改绑 |
| owner（跟进/验收方） | `tasks.owner_session_id`（新增，`Option<SessionId>`） | 当前跟进、收执行方回报的会话；`None` 表示「跟随 creator」 | `task transfer` 改派或清空恢复跟随 |

**有效 owner（effective owner）** 唯一定义：

```rust
impl Task {
    /// 当前接收回报的会话：显式指定的 owner_session_id 优先，为 None 时跟随 creator_session_id。
    pub fn effective_owner(&self) -> Option<&SessionId> {
        self.owner_session_id.as_ref().or(self.creator_session_id.as_ref())
    }
}
```

为什么 `owner_session_id` 默认存 `NULL` 而不把 `creator_session_id` 的值复制进去：
`NULL` 本身就能表达「跟随 creator」，只有一处理念来源；不需要担心以后改 `creator` 时两边不一致，
也省去迁移时给历史行回填会话 id（旧行 `owner_session_id` 天然为 `NULL`，读取时自动回退 creator）。

`owner_session_id` 里存的是**会话 ID（`sess_…`）**，不是飞书 `open_id`：

- 发给有效 owner = 向该会话发一条 `AgentInput::Steer`（无任务 `Task` origin），由该会话的模型
  收到通知后处理或在它的渠道（如飞书私聊/话题）转达。
- 若任务没有有效 owner 会话（`owner_session_id` 和 `creator_session_id` 都为 `None`）：
  不 `Steer` 任何会话，只在账本和 GUI 面板里更新（`Notification::TaskChanged` 触发前端刷新），
  此时任务的验收人是人本人（在 GUI 点 Done 或在终端 `yomi task status done`）。
- 有效 owner 会话只是通知接收方；`done` 的权限看第 4 节（owner 和 creator 都有权标 `done`，
  即使通知只发给了有效 owner 一人）。

## 3. 数据库与存储层改动

### 3.1 迁移

`crates/kernel/src/storage/migrations.rs` 当前最新版本是 **v32**（`add_project_instruction`）。
新增 **v33**：

```rust
Migration {
    version: 33,
    name: "task_owner_session",
    sqls: &["ALTER TABLE tasks ADD COLUMN owner_session_id TEXT;"],
},
```

- v30 建表时 `status TEXT NOT NULL` 没有 `CHECK` 约束，加 `review` 状态值**不需要重建 `tasks` 表**。
- 不需要数据回填：旧行 `owner_session_id = NULL` 自动跟随 `creator_session_id`。

### 3.2 类型与窄写入

- `storage/task/mod.rs`：
  - `TaskStatus` 新增 `Review`：`as_str` / `parse` 映射 `"review"`；`is_terminal()` 保持
    只匹配 `Done | Cancelled`（`review` 非终态）。更新模块头注释和枚举 doc 注释里的四态说明。
  - `Task::set_status` **无需加分支**：现有 `if status == Blocked { ... } else { 清 blocked_* }`
    会自动给 `review` 清掉 `blocked_on` / `blocked_reason` / `blocked_at`，
    且 `closed_at = self.is_terminal().then_some(now)` 为 `None`。
  - `Task` 新增 `#[serde(default)] pub owner_session_id: Option<SessionId>`，并在 `Task::new`
    初始化为 `None`。`#[serde(default)]` 保证缺字段反序列化兼容和 `NewTask::default()` 不被破坏。
  - `TaskCounts` 新增 `#[serde(default)] pub review: usize`。
  - 辅助方法 `Task::effective_owner()`（见上节）。
- `storage/task/sqlite.rs`：
  - `TaskRow` 加 `owner_session_id: Option<String>`；`SQL_GET_TASK`、列表 `SELECT` 列清单、`insert_task`
    列与绑定值、`TryFrom<TaskRow>` 同步带上 `owner_session_id`。
  - `counts()` 的 `match status.as_str()` 加 `"review" => counts.review = n`（漏加会落到 `other` 分支
    只打 `"unknown task status in the ledger"` warn 日志并漏掉该状态计数）。
  - 以下 SQL **不用改**（已按「非终态」定义，`review` 自动被包含）：
    - `active_only` 过滤：`AND status NOT IN ('done', 'cancelled')`；
    - `SQL_BOUND_TASKS`（`tasks_bound_to_session`）：`status NOT IN ('done', 'cancelled')`；
    - `SQL_SAVE_STATUS` 的并发守卫：`AND status NOT IN ('done', 'cancelled')`。
  - 新增窄写入 `TaskStore::save_owner`（trait 声明在 `storage/task/mod.rs`，实现在 `sqlite.rs`）：

    ```sql
    UPDATE tasks SET owner_session_id = ?, updated_at = ?
    WHERE id = ? AND status NOT IN ('done', 'cancelled')
    ```

    签名照 `save_session`：`async fn save_owner(&self, task: &Task, logs: &[TaskLog]) -> Result<Option<Vec<i64>>>`，
    内部直接复用现有的 `write(query, task.id, logs).await?` 事务（同事务更新该列并追加日志，
    `rows_affected == 0` 时不写日志）。
  - 确认旁路不会串列：现有 `SQL_SAVE_DOC` 只写 `title, body, updated_at`，`SQL_SAVE_SESSION` 只写
    `session_id, updated_at`，因此 `update` 和 `assign` 不会用旧快照把 `owner_session_id` 盖掉。

## 4. 状态机、权限与轮次规则

### 4.1 五个落库状态

| 状态 | 终态 | 含义 | `closed_at` | `blocked_*` |
|---|---|---|---|---|
| `open` | 否 | 未结案：可能正在跑（看内存 `running`），也可能本轮汇报完保持打开等下一步 | `None` | 清空 |
| `blocked` | 否 | 按当前计划走不下去（`human` / `dependency` / `environment`） | `None` | 记录原因与时刻 |
| `review` | 否 | 执行方已提交阶段成果或成品待验收，暂停等 owner/creator/人反馈 | `None` | 清空 |
| `done` | 是 | 整件事验收通过、完成 | 写入当前时间 | 清空 |
| `cancelled` | 是 | 取消 | 写入当前时间 | 清空 |

`review` 状态在 `running` 为 true 时也会短暂存在吗？不会作为常态存在：执行方在本轮内调用
`status review` 落库为 `review` 后立即收尾结束本轮，`turn_ended` 落账后 `running` 变 `false`；
即使重新查列表的这一瞬 `running` 还没清，`review` 也只是状态，与内存 `running` 可并存一瞬，
GUI 卡片既有 `running` 圆点也不影响。

### 4.2 `StatusChange` 扩展（`service.rs` 共 6 处 match）

新增变体：

```rust
StatusChange::Review {
    note: Option<String>,
}
```

需要同步改的分支：

1. `StatusChange::parse(status, note, on, reason)`：`"review"` 接受 `note`，带 `on` 或 `reason` 报错
   `` `review` takes no on/reason ``（与 `done` 一样）；`unknown status` 错误信息改为
   `unknown status: {other} (open / blocked / review / done / cancelled)`。
2. `label()`：`Self::Review { .. } => "review".to_string()`（落日志 `reason` 列即为 `"review"`，
   面板的 `reasonLabel` 已有 default 原样返回，时间线直接显示 `status → review`）。
3. `note()`：并入 `Done | Cancelled | Open` 那一组 `Self::Done { note } | Self::Cancelled { note } | Self::Open { note } | Self::Review { note }`，复用现有 `check_chars("note", ..., COMMENT_MAX_CHARS)`（2000 字上限）。
4. `status()` 中 `task.set_status(match change { ... })`：加 `StatusChange::Review { .. } => TaskStatus::Review`。
5. `status()` 中 `status open` 前置条件：把 `task.status != TaskStatus::Blocked` 改为
   `!matches!(task.status, TaskStatus::Blocked | TaskStatus::Review)`，报错文本改为
   `` format!("task is {}; only blocked or review tasks can be reopened", task.status.as_str()) ``。
6. `status()` 末尾非终态分支的 `match &change`：加 `StatusChange::Review { .. }` 分支调用 `notify_owner`
   发 `review` 专用通知（见 5.2）；`StatusChange::Open { .. } if !is_assignee` 分支不动
   （无 `note` 时现有 `prior_block` 对来自 `review` 的重开为 `(None, None)`，自然落到 fallback
   `"继续处理。"`，不会误说「上次阻塞原因」）。

### 4.3 身份辅助函数（None 安全）

`ResolvedCaller`（`notify.rs`）含 `author`、`session`（实际调用会话）、`actor`（归属会话，
子代理归父会话）。统一用下面的小函数判断会话角色，避免 `None == None` 误判（现有 `comment()` 的
`caller.actor.is_some()` 就是防这个）：

```rust
pub(super) fn matches_session(target: Option<&SessionId>, caller: &ResolvedCaller) -> bool {
    target.is_some() && (target == caller.actor.as_ref() || target == caller.session.as_ref())
}
```

在 `status()` 和 `comment()` 里共用：
- `is_assignee`：沿用现有 `Self::is_assignee(task, &caller)` 不变。
- `is_creator`：`matches_session(task.creator_session_id.as_ref(), caller)`。
- `is_owner`：`matches_session(task.effective_owner(), caller)`（`effective_owner` 已含回退 creator）。

### 4.4 动作权限与路由表

所有改动都保留 `status()` 顶部的终态检查（`task.is_terminal()` 报错）和 `save_status` 的并发终态守卫。

| 操作 | 允许的调用方 | 状态变化与日志 | 发送行为 |
|---|---|---|---|
| `status review --note ...` | `is_assignee` 或 `Human`（第三方 agent 不可）；允许从任何非终态（`open`/`blocked`/`review`）进入 | `open`/`blocked`→`review` 或 `review`→`review`（重复提交用于补充交付说明）；`set_status` 自动清 `blocked_*`；写一条 `status` 日志（`reason="review"`，`body=note`） | 发一条 `OwnerNotice::Review` 给有效 owner；**不发 `comment` 通知**；**不调 `cancel_task_turn`**；不改状态为 `open` |
| `status done --note ...` | `caller.author == Human` **或** `is_owner` **或** `is_creator`（含对应会话的子代理经 `actor` 匹配）。其余一律拒绝 | 任意非终态→`done`，`closed_at` 写入；写 `status` 日志（`reason="done"`） | 非执行方（`!is_assignee`）照旧 `cancel_task_turn` 定向停/撤本任务轮次与排队信封；再向有效 owner 发状态通知（收件方等于本次操作者本人时不发） |
| `status cancelled` | **保持现状**（所有调用方可） | 非终态→`cancelled` | 非执行方 `cancel_task_turn`；状态通知发给有效 owner（不是写死 creator） |
| `status blocked` | **保持现状**（所有调用方可） | →`blocked` | 状态通知发给有效 owner |
| `status open` | 所有非终态校验照旧，但当前状态必须是 `blocked` 或 `review` | `blocked`/`review`→`open` | `caller.session` 未在跑本任务轮时 `deliver(steer=true)` 投复工信封（`Steer` + Task origin）给执行方；已在跑本任务轮时不重复投递（现行口径以顶部修订块与 `task-communication.md` 为准） |
| `comment`（`open`/`review`/`blocked`） | 见下表拆分 | 终态只记 `comment`（不动）；其余按 `to_assignee` / `is_assignee` 走 | 见下 |

`comment()` 的精确布尔逻辑（替换 `service.rs` 现有 `is_creator` / `to_assignee` / `reopen` 三行）：

```rust
let is_assignee = Self::is_assignee(&task, &caller);
let is_creator = matches_session(task.creator_session_id.as_ref(), &caller);
let is_owner = matches_session(task.effective_owner(), &caller);
let to_assignee = caller.author == LogAuthor::Human || ((is_creator || is_owner) && !is_assignee);
let reopen = to_assignee && matches!(task.status, TaskStatus::Blocked | TaskStatus::Review);
```

- `to_assignee` 为 true（人、creator 或有效 owner）：
  - 若 `reopen` 为 true：和 `blocked` 解封完全一样，`task.set_status(Open)` 后一次性 `save_status`
    写入 `[TaskLog::comment(...), TaskLog::status(..., "open", "")]`（失败回退只记评论），随后
    `deliver(&task, Some(Trigger { seq, body }), true)`（`Steer` + Task origin）。
  - 否则照旧只记 `comment` 日志、`notify_changed`，再 `deliver(..., steer = true)`。
- 非 `to_assignee` 且 `is_assignee`（执行方自己写评论）：只记评论，`notify_owner` 发
  `OwnerNotice::Comment` 给有效 owner（不投递给自己，`open`/`review`/`blocked` 状态均不变）。
  - 注意一个细节：如果执行方同时也是 `owner` 或 `creator`（自派任务，`session_id` 等于它们），
    这里的 `to_assignee` 因 `!is_assignee` 为 false，而 `is_assignee` 分支里 `notify_owner` 会因
    「收件人 == `task.session_id`」跳过——结果就是**只记账、不给自己投递**，符合防自激预期。

### 4.5 为什么 `review` 需要拦开轮（关键防漏）

现状两处只看终态，不看 `review`：
- `TaskService::record_turn_started`（`service.rs`）：`if task.is_terminal()` 报错；
- `impl TurnTracker for TaskService` 的 `turn_started`（`service.rs`）：`Ok(task) if task.is_terminal()`
  返回 `TurnStart::Closed`，`agent/agent.rs` 取到 `TurnStart::Closed` 会丢弃这条输入、不起轮。

若不处理 `review`，一条进入 `review` 之前已排进 mailbox 的本任务输入（或绕过 `TaskService.comment`
直接带 Task origin 发来的消息）会在 `review` 状态下把执行方拉起来跑一轮，而任务状态还挂着 `review`。

设计规则：
- 在这两处把拒绝条件扩展为 `task.is_terminal() || task.status == TaskStatus::Review`；
  `turn_started` 遇到 `review` 返回 `TurnStart::Closed` 并打 debug 日志（日志写明 `review`，不要照抄
  `drop input for closed`），`TurnStart::Closed` 的 doc 注释补一句「或任务处于 `review` 未解封」。
- **这不会误丢正常复工**，因为两条正常 `review → open` 路径都是**先在事务里把落库状态改成 `open`、
  提交后再投递**：`comment()` 的 `reopen` 先 `save_status` 再 `deliver`；`status open` 先 `save_status`
  再 `deliver`。等 agent 取走输入调用 `turn_started` 时，库里已经是 `open`。

### 4.6 关于执行方报 `done` 被拒后的表现（含存量任务）

普通派单里执行方 B 只是 `task.session_id`，既不是 `creator_session_id` 也不是有效 owner，
此时 B 调 `yomi task status done <id>` 返回 `KernelError::Task`，错误消息用英文（与 `service.rs`
现有错误风格一致）并直接给出正确命令：

```text
only the task's owner or creator (or a human) can mark task {id} done; submit deliverables for review with `yomi task status review {id} --note "..."`
```

存量任务平滑过渡：升级前由人创建（`creator_session_id = NULL`）或存量在跑任务里的 agent，信封里可能
还是旧指引让它报 `done`。被拒后这条错误文本会作为 shell 工具结果回到它当前轮里，它照提示改调
`status review` 即可把任务送进 `review`（人创建的卡进 GUI `Review` 格，由人在 GUI 点 Done），不会
永久卡死，也不需要给旧数据回填会话 id。

如果某类任务本来就希望执行方自己干完直接 `done`（免验收），不用加开关，规则本身已自然支持两种写法：
1. **自派**：`creator_session_id == task.session_id`（`is_creator` 对执行方成立）；
2. **把 owner 指定为执行方会话**：`task create ... --owner <执行会话>` 或 `task transfer <id> --session <执行会话>`（有效 owner 等于 `task.session_id`，`is_owner` 对执行方成立；同时 `notify_owner` 因为收件人等于执行会话而不会给它自己发 `Steer`）。

## 5. 通知路由、通知文案与信封（`notify.rs`）

### 5.1 路由调整

把 `notify_creator` 改名为 `notify_owner`（`pub(super)` 内部函数，不进 wire），`CreatorNotice`
改名 `OwnerNotice` 并新增 `Review` 分支：

```rust
pub(super) enum OwnerNotice<'a> {
    Comment { body: &'a str },
    Review { note: &'a str, actor: &'static str },
    Status { label: &'a str, note: &'a str, actor: &'static str },
}
```

**`notify_owner` 的收件人是有效 owner `task.effective_owner()`（不是 `creator_session_id`）**。
沿用现有跳过条件（只需把比较对象换成 `owner`）：
- 有效 owner 为 `None`（例如人建卡且未指定 owner）→ 不发；
- 有效 owner == `task.session_id`（owner 就是执行会话）→ 不发；
- `actor_session`（调用 `notify_owner` 时传 `caller.actor.as_ref()`，与现有一致）等于有效 owner → 不发；
- 该 `session_id` 在 `self.sessions.get(...)` 查不到（会话已删）→ 不发。

发送通道保持 `self.input_bus.publish(owner.clone(), AgentInput::steer(...))`：`AgentInput::Steer`、
**不带任务 origin**（不在 owner 会话记任务轮次）、失败只记 `warn` 不影响已落库的账本。

`actor` 标签（替换或扩展 `actor_label`）按以下优先级给：

| 判断顺序 | 条件 | 标签字符串 |
|---|---|---|
| 1 | `is_assignee` | `执行方` |
| 2 | `author == Human` | `人` |
| 3 | `is_owner`（匹配有效 owner 会话） | `owner` |
| 4 | `is_creator`（匹配 `creator_session_id`） | `creator` |
| 5 | `author == System` | `系统` |
| 6 | 其余（既非执行方也非 owner/creator 的 agent） | `第三方 agent` |

### 5.2 各类通知正文（可直接照抄实现的格式）

- **执行方评论 `OwnerNotice::Comment`**（改掉旧尾注里「执行方完成后会自行报 `done`」和
  「非必要不回复」）：

  ```rust
  format!(
      "[task #{}] {} — 执行方评论：\n{body}\n\n（补充指示或要求修改用 `yomi task comment {} \"...\"`，会直接投给执行方。）",
      task.id, task.title, task.id
  )
  ```

- **提交验收 `OwnerNotice::Review`**（`note` 非空时带上说明段，为空时不带说明段）：

  ```rust
  let mut text = format!(
      "[task #{}] {} — {actor}提交待验收（状态 → review）",
      task.id, task.title
  );
  if !note.is_empty() {
      let _ = write!(text, "：\n{note}");
  }
  let _ = write!(
      text,
      "\n\n当前为 review（非终态）。对照任务正文的完成标准验收：确认完成用 `yomi task status done {} --note \"...\"`；需要修改或继续推进用 `yomi task comment {} \"...\"`（会自动回到 open 并投给执行方）。若完成标准不明确，先向人确认再决定是否结案。",
      task.id, task.id
  );
  ```

  （注意：如果调用 `status review` 的是 Human，这条通知也可能发给 owner/creator，`actor` 标签会如实写 `人`，
  措辞统一用 `{actor}提交待验收（状态 → review）` 即可；其中「向人确认」一句对人是自己看也没有副作用，
  或写成「若完成标准不明确，先确认再决定是否结案」更通用——推荐短句 **`若完成标准不明确，先确认再决定是否结案。`**）

- **其他状态 `done` / `cancelled` / `blocked`（`OwnerNotice::Status`）**：正文格式保持现有不变
  （`[task #id] title — {actor}：状态 → {label}`，`note` 非空时追加 `：\n{note}`），只是收件人改成有效 owner。

### 5.3 给执行方的信封 `envelope()`

保留以下头部与上下文结构不动：首行 `[task #{id}] {title}`、非空 `body` 段、`trigger` 的
`这一轮的输入：` 段、最近评论 `更早的评论（旧 → 新）：`（上限 6 条规则不变）、
`上一轮结束于：{reason}（轮次结局，不是任务结案）`。

`contact` 变量按有效 owner 来源生成（默认情况下文案与今天完全一致，减少对老测试的冲击）：

```rust
let contact = if task.owner_session_id.as_ref().is_some_and(|o| Some(o) != task.session_id.as_ref()) {
    "联系 owner"
} else if task.creator_session_id.as_ref().is_some_and(|c| Some(c) != task.session_id.as_ref()) {
    "联系发起方"
} else {
    "记在账本，由人在面板查看"
};
```

收尾命令段按「执行会话本身是否兼为 creator 或有效 owner」分两种模板：

```rust
let assignee_can_done = task.session_id.as_ref().is_some_and(|sid| {
    Some(sid) == task.creator_session_id.as_ref() || task.effective_owner() == Some(sid)
});
```

- **`assignee_can_done == false`**（普通派单，`A` 派给 `B` 等场景）：

  ```text
  此前已跑 {turns} 轮。一轮结束不等于任务完成。交阶段成果或交整体验收用下面的 review 命令，提交后结束本轮、等待验收（done 由 owner 或 creator 设置，不能由你直接标 done）：
    yomi task status review {id} --note "交付内容与验证结果"
    yomi task status blocked {id} --on human --reason "卡在什么上"   （--on 取 human / dependency / environment，仅在确实无法继续时用）

  只是中途汇报进展、不需要等回复时，用 `yomi task comment {id} "..."` {contact}，发完在当前轮继续干，不要因汇报结束本轮。note 和评论里写摘要与路径，长材料写进文件；同会话多件任务见 `yomi task list --session --active`。
  ```

- **`assignee_can_done == true`**（自派任务，或显式把 owner 设成了执行方）：

  ```text
  此前已跑 {turns} 轮。一轮结束不等于任务完成；整体目标和正文的完成标准都已满足才报 done，只做了一部分用 review 或 comment：
    yomi task status done {id} --note "对照完成标准的结果与验证"
    yomi task status review {id} --note "阶段性交付内容与下一步"   （交中间成果、想让人或 owner 先看时）
    yomi task status blocked {id} --on human --reason "卡在什么上"   （--on 取 human / dependency / environment）

  只是中途知会进展时，用 `yomi task comment {id} "..."` {contact}，发完在当前轮继续干。长材料写进文件并给路径；同会话多件任务见 `yomi task list --session --active`。
  ```

注：`body`（上限 800 字）承载整体目标、完成标准和约束；长程任务的明细进度放工作目录进度文件
（如 `progress.md`），`review --note` 写摘要和路径（和现有字数上限一致，不在提示里另建一套限制）。

## 6. `owner` 转让与执行方改绑的关系

两者分开，命令含义互不覆盖：

| 操作 | 修改字段 | 作用 | 是否投递给新目标 | 是否动执行方绑定/状态 |
|---|---|---|---|---|
| `yomi task assign <id> --session ... \| --new` | `session_id`（执行方） | 换谁干活（现有行为不变） | 不投递（保持现状；新执行方靠后续评论/重开拿到信封） | 只改 `session_id`，不改 owner/creator |
| `yomi task transfer <id> (--session [<sess_…>] \| --clear)` | `owner_session_id`（有效 owner） | 换谁收执行方的评论/`review`/状态通知（`--clear` 恢复跟随 creator） | 不投递、不发 `Steer` 通知任何人；只发 `TaskChanged` 刷 GUI | 不改 `session_id`、不改 `creator_session_id`、不改状态 |

`TaskService::set_owner`：

```rust
pub async fn set_owner(
    &self,
    id: &TaskId,
    owner_session_id: Option<SessionId>, // Some = 指定 owner；None = 清空显式 owner（恢复跟随 creator）
    caller: Caller,
) -> Result<Task>
```

规则：
- 非终态限定：终态任务报错 `` format!("task is already {}", task.status.as_str()) ``（与 `assign` 一致）。
- `owner_session_id` 为 `Some(sid)` 时：立即查 `self.sessions.get(&sid).await?`，不存在就报
  `` format!("session {sid} does not exist") ``（与 `create` 对 `input.session_id` 的校验一致，不等以后发通知失败）。
- 幂等：新 `owner_session_id` 与当前 `task.owner_session_id` 相等时直接返回原任务，不刷 `updated_at`、不追加重复日志。
- 变化时：`task.owner_session_id` 设为给定值、`task.updated_at = Utc::now()`，调 `self.store.save_owner(&task, &[log])`
  （`WHERE status NOT IN ('done','cancelled')` 防并发结案）。若并发结案导致 `save_owner` 返回 `None`，
  照 `assign` 的模式重读任务并报 `task {id} was closed meanwhile`（若行已不存在报 `does not exist`）。
- **日志 kind 复用 `LogKind::Edit`，不新增 `LogKind` 变体**。原因：
  1. `TaskLog.kind` 也是嵌在 RPC 响应（`TaskDetail.log`、`TaskSummary.last`）里的枚举，少加一个变体就少一处兼容破坏；
  2. `LogKind::Assign` 在 CLI 和 GUI 已写死渲染成 `assigned → <session_id>`（表示执行方改绑），拿去记 owner 变化会被误读成换了执行人；
  3. 现有 `Edit` 日志三处渲染都是直接读 `reason` 字段拼 `edited {reason}`：CLI `log_line` 打 `edited {what}`、
     GUI `TaskDrawer.svelte` 打 `edited{reason}`、`format.ts` `lastLine` 打 `edited ${last.reason}`，都不读 `body`。
  因此用 `TaskLog::edit(task.id, caller.author, reason_text)`，其中 `reason_text` 传：
  - `Some(sid)` 时：`format!("owner → {sid}")`
  - `None` 时：`"owner → creator (default)"`（如果 creator 为 `None` 也通用，字面意思是回到默认跟随发起方）
  落库后现成界面直接显示 `edited owner → sess_…`。`LogKind::Edit` 的 doc 注释把 `reason` 说明从「`title` / `body`」补成「字段名或 owner 变更说明」。

`task create --owner`：
- `NewTask` 加 `pub owner_session_id: Option<SessionId>`（`NewTask` 已 derive `Default`，`None` 即跟随 creator；
  `NewTask` 是进程内结构，RPC 走 `ReqMethod::TaskCreate` 的显式字段，所以 `NewTask` 加字段本身不影响 wire）。
- `service.create` 里 `task.creator_session_id = caller.actor;` 之后加：
  - 若 `input.owner_session_id` 为 `Some(sid)`：先检查会话存在（同上面的 `set_owner` 校验），存在才赋给
    `task.owner_session_id = Some(sid)`；`None` 保持 `None`（跟随 creator）。
- `task show`：在 `creator` 行附近，当 `task.effective_owner()` 为 `Some(owner)` 时多打一行
  `println!("owner    : {owner}")`（`owner` 5 字母 + 4 空格与 `creator  :` 同列对齐；为 `None` 时不打该行，
  与 `session` / `creator` 行风格一致）。

## 7. CLI、Wire/RPC、GUI 改动清单

### 7.1 CLI（`crates/cli/src/main.rs`、`crates/cli/src/commands/task.rs`）

- `TaskCommands::Create` 新增：
  ```rust
  /// Set the follow-up/review owner session (default: creator session)
  #[arg(long)]
  owner: Option<String>,
  ```
  `task::create` 把它映射进 `NewTask.owner_session_id`（`Some(raw)` 去 trim 后转 `SessionId::from`）。
- 新增子命令（紧跟 `Assign` 位置）：
  ```rust
  /// Change who receives follow-up notifications and reviews the task (owner session); does not deliver
  Transfer {
      /// Task id
      id: String,
      /// Owner session (`--session` with no value = this shell's session)
      #[arg(long, num_args = 0..=1, default_missing_value = "")]
      session: Option<String>,
      /// Clear explicit owner so owner follows creator again
      #[arg(long, conflicts_with = "session")]
      clear: bool,
  }
  ```
  处理逻辑照 `task::assign`（`task.rs:500-512`）的匹配方式：`--session` 值 trim 后为空串时调
  `current_session(global)`（优先 `YOMI_SESSION_ID`，无则本目录最近会话）；`--clear` 给 `None`；
  两者都不给时报错 `pass exactly one of --session [<sess_…>] / --clear`。成功输出一行
  `#<id>  <status>  (owner: <有效 owner 或 "creator (none)">)` 或直接照 `create` 简洁风格打
  `#<id>  <title>  (owner: <有效 owner 或 "none">)`——实现统一用后者，展示有效接收方最直观。
- `main.rs` 的 `long_about` command map 在 `task ... | assign` 后加 ` | transfer`；
  `list --status` 和 `status` 的参数 doc 注释改为 `open / blocked / review / done / cancelled`
  （`status open` 括号说明同步改成 `(open only reopens a blocked or review task)`）。
- `task.rs` 里 `list` 对 `TaskStatus::parse` 失败的手写报错字符串 `(open/blocked/done/cancelled)`
  改为 `(open/blocked/review/done/cancelled)`。

### 7.2 Wire 与 RPC（共 5 层都要打通）

**协议版本必须升（破坏性变更）**：
- `Task.status` 类型是 `TaskStatus` 枚举，嵌在 RPC 响应 `Task` / `TaskSummary` / `TaskDetail` 里返回。
  `crates/kernel/src/wire/mod.rs` 头注释明确规定不能给响应内嵌枚举加变体（旧客户端会按单次调用严格解析失败，
  帧层容错救不了），属于 breaking。
- 按 breaking 规则处理（AGENTS.md「wire 版本纪律」）：
  - `WIRE_PROTOCOL_VERSION`: `35` → **`36`**；
  - `WIRE_MIN_COMPATIBLE_VERSION`: `35` → **`36`**（同步抬高下限，迫使新旧 GUI/CLI 与 daemon 在 Hello 握手处对齐，
    而不是连上后每次 `task list/show` 报反序列化错误）；
  - `wire/mod.rs` 顶部 `History` 加 `36` 条目说明原因；`wire/mod_test.rs` 里窗口矩阵测试用的是测试内部字面量
    `35/36/37`，不引用常量，核对保持通过即可。
- 请求侧好消息：`ReqMethod::TaskStatus` 的 `status` 字段本来就是 **`String`**（daemon 在 `dispatcher.rs`
  用 `StatusChange::parse` 解析），所以改 `review` 不需要给请求里的枚举加变体。

字段与 RPC 条目：
1. `ReqMethod::TaskCreate` 新增 `#[serde(default)] owner_session_id: Option<String>`。
2. 新增顶层方法变体 `ReqMethod::TaskSetOwner`（新顶层方法变体属于 additive，本次随 wire 36 一起发布）：

   ```rust
   /// 设置任务的 owner 会话。Result: `Task`。
   /// `owner_session_id` 为 `None`（JSON null）表示清空显式 owner、恢复跟随 creator；
   /// 本方法只改 owner，不存在「None 表示不改」的歧义。
   TaskSetOwner {
       id: i64,
       #[serde(default)]
       owner_session_id: Option<String>,
       #[serde(default)]
       by: Option<String>,
       #[serde(default)]
       caller_session_id: Option<String>,
   },
   ```

3. 同步各层（漏一层就会编译不过或运行时找不到方法）：
   - `crates/kernel/src/wire/mod.rs`：上述两个变体/字段及 `task` 相关注释里的四态说明。
   - `crates/kernel/src/server/dispatcher.rs`：
     - `ReqMethod::TaskCreate` 解构出 `owner_session_id` 并填进 `NewTask.owner_session_id`；
     - 新增 `ReqMethod::TaskSetOwner` 分支：caller 用现成的 `parse_task_caller(caller_session_id, by, "task_set_owner_failed")`，
       调 `self.kernel.task_set_owner(&TaskId(id), owner_session_id.map(SessionId::from), caller)`；
       `list` 路径的 `TaskStatus::parse` 已是枚举方法，自动支持 `"review"`（`dispatcher.rs:884` 附近）。
   - `crates/kernel/src/kernel/mod.rs`：`Kernel` 门面加 `pub async fn task_set_owner(...)`，委托给 `TaskService::set_owner`
     （参照现有 `task_assign` 写法）。
   - `crates/kernel/src/client/mod.rs`：`KernelApi` trait 加 `async fn task_set_owner(&self, id: &TaskId, owner_session_id: Option<SessionId>, caller: Caller) -> Result<Task>;`。
   - `crates/kernel/src/client/local.rs`：`impl KernelApi for Kernel` 加 `task_set_owner` 委托。
   - `crates/kernel/src/client/remote/api.rs`：
     - `impl KernelApi for RemoteKernel` 实现 `task_set_owner` 发 `ReqMethod::TaskSetOwner`（带上 `caller_session_id` 和 `by`）；
     - `task_create` 把 `input.owner_session_id` 转成字符串放进 `ReqMethod::TaskCreate`（注意把 `input` 其余字段的 move 顺序理顺，不要提前部分移动导致借用报错）；
     - `task_status` 里把 `StatusChange` 转成字符串元组的 `match`（`client/remote/api.rs:1085` 附近）加
       `crate::tasks::StatusChange::Review { note } => ("review", note, None, None)`——这一处不在 kernel 宏推导里，必须手动加。

### 7.3 GUI Rust 命令与前端（`crates/gui`）

Tauri 命令（`crates/gui/src/commands/task.rs`，均在 `crates/gui/src/main.rs` 的 `tauri::generate_handler!` 注册，约第 204 行起）：
- 现有 `list_tasks` 用的是 `TaskStatus::parse`、现有 `set_task_status` 用的是 `StatusChange::parse`，后端两处改好后它们自动支持 `"review"`。
- `create_task` 新增参数 `owner_session_id: Option<String>`（Tauri 已 `rename_all = "snake_case"`，前端传 `owner_session_id`），填进 `NewTask.owner_session_id`。
- 新增 `set_task_owner(state: State<'_, AppState>, id: i64, owner_session_id: Option<String>) -> Result<Task, GuiError>`：
  调 `task_set_owner(&TaskId(id), owner_session_id.map(|s| SessionId::from(s.trim())), Caller::default())`。
  注意：`owner_session_id` 传空字符串时前端先 trim、空串给 `None`（恢复跟随 creator）；传具体 `sess_...` 时
  `Caller::default()` 在 `resolve_caller` 里会判为 `LogAuthor::Human`（owner 转让本身不限制调用方，所以没问题）。

前端 TS 与组件（所有颜色只用 `app.css` 语义 token，禁止硬编码 Tailwind 色值和 `dark:`；控件高 28–36px；错误就近显示）：

1. `src/lib/api.ts`：
   - `export type TaskStatus = "open" | "blocked" | "review" | "done" | "cancelled";`（`TaskDrawer` 的
     `onstatus` 类型 `"open" | "done" | "cancelled"` 不需要扩，review 页面上按钮仍只发这三种）。
   - `Task` 接口（`creator_session_id` 下面）加 `owner_session_id: string | null;`。
   - `TaskCounts` 接口加 `review: number;`（required 字段能让编译器直接指出所有 mock 漏加了 `review`）。
   - `listTasks` 里 `active_only` 的注释改为「只看没结案的（open / blocked / review）」。
   - `createTask` 的 `input` 类型加 `owner_session_id?: string;`。
   - 新增：
     ```ts
     export async function setTaskOwner(id: number, ownerSessionId: string | null): Promise<Task> {
       return invokeCmd("set_task_owner", { id, owner_session_id: ownerSessionId });
     }
     ```
2. `src/lib/components/tasks/TasksPanel.svelte`：
   - `filters` 数组顺序改为 `Active` → `Open` → `Blocked` → `Review`（`{ id: "review", label: "Review" }`）→ `Done` → `Cancelled`。
   - `total` 改为 `counts ? counts.open + counts.blocked + counts.review + counts.done + counts.cancelled : 0`。
   - `tabCounts` 里 `active` 改为 `counts.open + counts.blocked + counts.review`，并加 `review: counts?.review ?? 0`。
     （后端 `active_only` 已经是 `status NOT IN ('done','cancelled')`，这样列表内容与 tab 数字一致。）
   - `query()` 的 `default: return listTasks({ status: f, limit })` 不用改，`f = "review"` 自动走后端按状态筛。
   - `changeStatus` 和 `<ConfirmDialog>` 不用改：review 上的 Reopen 走 `status === "open"` 分支直接 `setTaskStatus(id, "open")`；
     Done 走确认弹窗（`Done is terminal...` 文案也适用）；`set_task_status` 用 `Caller::default()`（人身份）调后端，能通过 `done` 权限检查。
   - 建任务框（`newTitle` / `newBody` / `newDir` / `newStart` 那块）：加一个可选小输入框 `Owner session`（placeholder `sess_…`，提示留空跟随 creator），创建时 `owner_session_id: newOwner.trim() || undefined` 传给 `createTask`。
     （人直接在 GUI 建卡时 `creator_session_id` 为 `None`：不填 owner 的话执行方回报不 Steer 任何会话、由人在 `Review` 格处理；填了一个 bot/人常用会话作 owner，就能在飞书里收到该会话转达的验收提醒。）
3. `src/lib/components/tasks/TaskDrawer.svelte`：
   - 底部按钮区 `{#if task.status === "blocked"}` 改为 `{#if task.status === "blocked" || task.status === "review"}`：
     这样 `review` 卡显示 **Reopen**（调 `status open`）和 **Done**（确认后关单）两个主按钮，不显示 Block；
     右侧 Cancel 因 `!task.closed_at` 对 `review` 为 true 而照常显示。
   - 评论框下方提示 `{#else if task.status === "blocked"}` 改为 `{#else if task.status === "blocked" || task.status === "review"}`，复用现成的 `answering also reopens the task` 文案。
   - 元数据/会话跳转区域（进度条或子任务附近、符合现有排版的位置）加一行 `Owner`：
     - 显示有效 owner 会话 short id（mono 字体）加安静来源说明：`task.owner_session_id ? "" : (task.creator_session_id ? "(follows creator)" : "(human in panel)")`；
     - 行内一个 `Edit` 小按钮，点开一个 28–32px 高的输入框（预填 `task.owner_session_id ?? ""`，placeholder `sess_…`，留空保存 = 恢复跟随 creator）加 `Save` / `Cancel`；保存调 `setTaskOwner` 成功后刷新 detail，失败信息直接显示在该行下方（Feedback stays local）。
4. `src/lib/components/tasks/format.ts`：
   - `outcomeMissing()` **保持不变**（它只查 `status === "open"`，所以 `review` 卡不会被打 `no outcome` 黄标）。
   - `statusPill` 和 `accent`：在 switch 里给 `case "review"` 加分支，用语义色 `info`（和 `open` 的默认 `primary`、
     `blocked:human` 的 `warning`、`done` 的 `success` 区分开）：
     - `statusPill`：`case "review": return "bg-info/10 text-info";`
     - `accent`：`case "review": return "bg-info";`
   - `entryDot`：在 `kind === "status"` 分支里加 `if (reason === "review") return "bg-info";`（一行即可）。
   - `TaskStatus` 其他 switch（`accent`、`statusPill` 有 `default`）检查编译通过。
   - 转让日志用了 `Edit` kind，`lastLine` 与 `TaskDrawer` 的 `edit` 分支不需要改代码即可显示 `edited owner → …`。
5. 测试夹具同步：
   - `api.ts` 的 `TaskCounts.review` 设为必填后，`src/lib/components/tasks/format.test.ts` 和
     `e2e/tasks-panel.spec.ts`（`task_counts` mock 返回 `{ open, blocked, done, cancelled }`）都会编译/运行报错，
     给这些 mock 补 `review: 0`（以及 `Task` mock 补 `owner_session_id: null`，如果 fixture 类型要求必填则一并加）。
   - 注意：`~/repos/yomi` 主工作区当前有**别的会话未提交的 6 个前端文件改动**（搜索功能：
     `TasksPanel.svelte`、`TaskCard.svelte`、`TaskRow.svelte`、`format.ts`、`format.test.ts`、`tasks-panel.spec.ts`）。
     **实施本设计时不要直接在这些脏文件上叠加修改或覆盖它们**：按 `yomi-worktree-isolation` 的用法另开干净 worktree
     基于 `origin/main` 分支实现，或等那批改动提交合入后再做。

## 8. 文档同步清单（代码落地时一起改）

以下文档描述现行行为，已随实施同步改写：

- `crates/cli/docs/tasks.md`（即 `yomi doc tasks`）：
  - 「四态」改「五态」（`open` / `blocked` / `review` / `done` / `cancelled`），写清 `review` 非终态、
    `done` 只能由 owner 或 creator 或人标、执行方交件用 `review`；
  - 命令块加 `task create ... [--owner sess_…]` 和 `yomi task transfer <id> (--session [sess_…] | --clear)`；
  - 「轮内与轮外」「投递」「收尾」「会话」「GUI」各节同步改规则、有效 owner、路由矩阵和 tab 数量（Active/Open/Blocked/Review/Done/Cancelled 六格）。
- `docs/design/task-system.md`：状态机一节、表字段列表（加 `owner_session_id`）、`TaskCounts`、窄写入（加 `save_owner`）、tab 列表。
- `docs/design/task-communication.md`：角色一节（`creator_session_id` 仍是创建时不变的历史记录，新增「owner 可转让，`owner_session_id` 为 NULL 时跟随 creator」）、投递通道和路由表（回报给有效 owner；done 权限规则；review 进出）。第 6 节「明确不做」保持仍适用的边界。
- `docs/ARCH.md`：搜到的一处直接相关文字在约第 248 行——「人、creator 或第三方 agent 写的 `yomi task status done|cancelled` 会向……发 `CancelTask`」，要把 `done` 的权限改成「人、有效 owner 或 creator（`done`；`cancelled` 维持原调用范围）」，并补一句执行方报 `done` 会被拒、应走 `status review`。
- `AGENTS.md`：已通读核对，里面没有写死任务四态或 creator 路由，**不用改**。
- `CHANGELOG.md`：已按仓库「写给用户」惯例在 `[Unreleased]` 补 `Added` / `Changed`（含协议 35→36 需一起升级的提示）。

## 9. 测试与验收计划

### 9.1 单元测试（`#[cfg(test)]` 独立 `*_test.rs`，遵循 AGENTS.md）

- `storage/migrations_test.rs`：
  - 仿照 `migration_31_adds_creator_session_id_preserving_existing_tasks` 加 `migration_33_adds_owner_session_id`：
    迁移前插一行任务（含 `creator_session_id` 有值和无值两例），迁移后 `owner_session_id` 为 `None`，
    其他列不变，`effective_owner()` 回退到 `creator_session_id`。
- `storage/task/sqlite_test.rs`：
  - `save_owner` 只改 `owner_session_id` / `updated_at`，不动 `status`、`session_id`、`title`、`body`；
  - 任务已 `done` 时 `save_owner` 返回 `None` 且不写日志（终态并发守卫）；
  - `counts()` 包含 `review`；`TaskFilter { active_only: true }` 列表包含 `review`。
- `tasks/service_test.rs` 与 `tasks/notify_test.rs`：
  - 新增权限矩阵测试：
    - 普通 `A`（creator）派给 `B`（assignee）的任务：B 报 `done` 返回 `Err` 且提示含 `status review`，状态仍 `open`；
      A（`creator`）能 `done`；显式设了 owner C 时 C（`is_owner`）和 A（`is_creator`）都能 `done`，C 能收到 review 通知；
      第三方 agent D 报 `done` 也 `Err`。
    - 人（`Caller::default()`）在任何非终态（含 `review`）都能 `done` 和 `status review`。
    - 自派（`session_id == creator_session_id`）或 `owner_session_id == session_id` 时执行方能直接 `done`，且信封含 `status done`。
  - `review` 进出全流程：
    - `open` → 执行方 `status review` → `review` 非终态、`closed_at` 为 None、`blocked_*` 为 None、`running` 在轮次结束后变 false、有效 owner 收到一条且仅一条含 `yomi task status done` 和 `yomi task comment` 的 `Steer`（无 Task origin）；
    - 在 `review` 上人/creator/owner `comment`：状态同事务回 `open`、日志有 `comment` 和 `status(open)`、执行方收到 `Steer` + Task origin 且信封含「这一轮的输入」；
    - 在 `review` 上非执行方 `status open --note "..."`：`open` 且执行方收到 `Steer` + Task origin 复工信封；无 `note` 时含 `"继续处理。"`；
    - `review` 保持非终态、不进 `done`（`TaskStatus::is_terminal()` 为 false，面板归 Active/Review 不进 Done）；轮次结束 `record_turn_ended` 不改 `review` 状态；
    - `review` 状态下直接塞一条旧的排队 Task 信封：agent 调 `turn_started` 拿到 `TurnStart::Closed`（不开轮、不记新 `turn_started`）；
      而正常走 `comment` 解封后，因落库先改 `open`，后续投递不被拦截（专门测这个顺序）。
  - `set_owner` 测试：指定新 owner 后执行方评论/`review` 通知只发新 owner、不发旧 creator；新 owner 的 `comment`
    能 Steer 执行方（验证 `is_owner` 在 `comment` 生效，不只改了通知）；`set_owner(None)` 恢复发 creator；
    转让日志为 `LogKind::Edit` 且 `reason` 以 `owner` 开头；`assign` 换执行方不改 `owner_session_id`；
    给不存在的 `sess_` 设 owner 报错且原值不变；幂等重复设同值不加日志。
  - 现有测试需要调整的地方（已排查）：
    - `notify_test.rs` 里写死了「assignee 自己报 `StatusChange::Done` 成功并通知 creator」的断言（如
      `blocked_and_done_notify_creator_and_creator_reply_reopens` 里的 done 段、`legacy_agent_without_session_keeps_assignee_compatibility`
      ——旧无会话 `author=agent` 按 `is_assignee` 语义属于执行方，现在会被拒）：改为这些调用方做 `review` 并由 creator/`Human` `done`，
      同时保留断言「执行方自己报 `done` 时不调用 `cancel_task_turn`」改为测「自派/owner==assignee 的执行方报 `done` 时不自取消」。
    - `service_test.rs` 大多数 `StatusChange::Done` 用的是 `Caller::default()`（Human），不会受影响；
      少数显式传 `assignee` 会话的按上面规则改写。

### 9.2 E2E（`evals/task-ledger-e2e.sh`）

这个脚本大量场景由脚本 shell 直接跑 `yomi task create`（没有 `YOMI_SESSION_ID`，`creator_session_id = None`），
并在任务 `body` 里叫 agent 跑 `yomi task status done`（例如场景 1、3、11b、12、13b、14）。新规则下执行方
不能直接 `done`，必须改脚本，否则等 `done` 会一直超时。改法：

实施结果（`evals/task-ledger-e2e.sh` 已按此改写）：

- 场景 1/2/3/11b/12/13b/14 改为交 `review`，再由人（`approve`）或 creator（`approve_by`）`status done` 验收结案；
  场景 5 文案同步改为「跑完再交 review」。
- 新增场景 15（不起轮、纯账本断言）：
  - 普通派单里执行方 `status done` 非 0 退出且提示含 `status review`，任务仍是 `open`；
  - `transfer` 到不存在的会话报错且不改 owner；`transfer --session` 落库并记一条 `edited owner → …` 日志，
    重复设同值不追加日志；`owner == 执行方` 时执行方能直接 `done`；终态任务不可转让；
  - `assign` 只换执行方、不动 `owner_session_id`；`transfer --clear` 恢复跟随 creator 并记
    `edited owner → creator (default)`；非执行方交 `review` 被拒。

跑 E2E 前按仓库与记忆里的坑遵守：
- 三重隔离 `YOMI_DATA_DIR` / `YOMI_SOCKET` / `YOMI_CONFIG`（参考脚本自带的隔离目录做法），脚本跑真模型需凭证；
- 先 `cargo build -p cli` 并确认 `./target/debug/yomi task create --help` 里有 `--owner`、`yomi task transfer --help` 存在（防旧二进制）；
- 脚本断言先取整段输出再匹配，避免 `pipefail` 撞上 CLI SIGPIPE 141；
- 脚本里 `$VAR` 后跟中文括号等字符时写 `${VAR}`；
- `just ci`（含 fmt/clippy/test/feature check）跑通；GUI 前端跑 vitest、`svelte-check` 及任务面板 Playwright E2E（用隔离环境或 worktree）。

## 10. 明确不做（本期边界，已按第二轮修订更新）

- 不加 `doing` / `in_progress` 状态；`running` 继续只看内存活跃轮次。
- `cancelled` 永不重开；`done` 只允许**人**带必填 `--note` 原因重开（agent 不可）；终态评论仍然只留字、不投递、不唤醒。
- 不做 `TaskNotice` 来源隔离（`notify_owner` 仍用无 origin `Steer`）、不改 mailbox 队头阻塞与 `sleep` 唤醒谓词、不做丢弃旧信封的账本重排队——这三项明确放到后续独立 PR（C1/C2/C4）。
- 不把 `review` 的通知做成直接给飞书 `open_id` 发消息/卡片，也不加 macOS 系统通知；通知只走现有的会话 `Steer`
  和 GUI `TaskChanged` 刷新。也就是说：人自己在 GUI 建卡且不指定 `owner_session_id` 时，执行方交 `review` 后
  任务进入面板的 `Review` 格由人点 Done，不会自动推送到飞书（想推飞书就给任务指定一个飞书会话作 owner）。
- 不改 `yomi task assign` 的语义（仍是只改执行绑定、不投递），不自动把执行方改绑等同于 owner 转让。
- `blocked` 与 `cancelled` 权限按第二轮修订收紧（见顶部修订第 3 条），不再是「所有调用方开放」。
