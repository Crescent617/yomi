# 任务通信设计（creator / assignee）

> 覆盖 task 的输入来源、投递通道与接收方路由，以及同一会话执行多件任务时的隔离规则。
> 账本与状态机本身见 `task-system.md`；本文只定义「谁的什么动作，以什么方式发给谁」。
> 别名：task communication / creator assignee 路由。

## 1. 角色与前提

- **creator（发起方）**：`tasks.creator_session_id`（可空列）。
  - agent 会话创建任务时，CLI 把环境变量 `YOMI_SESSION_ID` 作为 `caller_session_id` 透传给 daemon；daemon 校验该会话属于本 daemon 后落库。
  - 人在 GUI 面板或终端直接创建时（无有效 `caller_session_id`），记为 `None`。
  - 创建后不再变，只作历史记录。
- **owner（跟进/验收方）**：`tasks.owner_session_id`（可空列，迁移 v33）。
  - 创建时可用 `--owner` 指定；不指定（`None`）表示跟随 `creator_session_id`。有效 owner = `owner_session_id` 或回退 `creator_session_id`。
  - 执行方的评论、`review`、`done` / `blocked` / `cancelled` 通知固定发给有效 owner 一个会话；可用 `yomi task transfer` 改派或 `--clear` 恢复跟随 creator。
- **assignee（执行方）**：沿用现有 `tasks.session_id` 列（概念上即 assignee；数据库列名与 RPC 字段保持 `session_id` 不变，避免存量数据与 wire 字段改名）。可 `assign` 改绑；未绑定时首次投递按模板自动建会话（不记 `assign`），原绑定会话被删后重建才记 `assign`。
- **`task_log` 是唯一事实源**：所有动作先在同一个事务里落库并发出 `TaskChanged`，再投递；投递失败只影响通知，不回滚已提交的账本。
- **身份判定**：`caller_session_id` 经 daemon 校验存在即为 `Agent`，失效按 `Human`；`System` 为内核记账。子代理（`origin = subagent` 且有 `parent_id`）归一到父会话：创建归属、评论/结案路由与定向取消都以父会话为准，避免子代理代报结案误停父轮次；任务直接绑在子代理会话上时，子代理本人仍视为执行方，不自取消。旧客户端只传 `author=agent` 而无 `caller_session_id` 时按执行方处理（这种调用几乎都来自任务轮内 shell，评论仍能发到 owner；代价是它不能自行 `done`，只能交 `review`）。CLI 不做预校验。

## 2. 投递通道

| 场景 | 通道 | 为什么 |
|---|---|---|
| **新派任务 / 直接重开**（`create --start`、`blocked` 或 `review` 任务 `status open`）→ assignee | `AgentInput::User` + `InputOrigin::Task` | 正式工作输入：mailbox 排队、逐件独立起轮并记 `turn_started` / `turn_ended` / `running` / `turns`；可按件撤回；不提前唤醒 `sleep`。 |
| **人 / owner / creator 写评论** → assignee | `AgentInput::Steer` + `InputOrigin::Task` | 同任务运行中：下一步模型调用前注入当前轮纠偏，不覆盖当前轮 origin。异任务运行中或会话空闲：留在 steer 队列，空闲时独立起轮并记该任务的轮次账。`blocked` / `review` 评论先同事务回 `open` 再投。 |
| **回报有效 owner**（assignee 评论、`review` / 状态变化） | `AgentInput::Steer`（无任务 origin，与 `post_message` / 异步子代理回信同一原语） | 只是进展或结果通知，不在 owner 会话记任务轮次；忙时注入，闲时唤醒起普通回合。 |

task 层不自建队列：投递即调用 `InputBus`，缓冲与串行复用会话 mailbox。mailbox 消费 steer 时按来源隔离：空闲起轮只合并同一来源的连续 steer；运行中只消费无来源 steer 或与当前轮同任务的 steer，异任务评论留待空闲起轮，不会被吞进当前轮或丢掉 origin。

## 3. 路由表（谁 → 什么动作 → 发给谁）

| 输入来源 | 动作 | 账本处理 | 发送方式 | 接收方 | 不发送的条件 |
|---|---|---|---|---|---|
| 人 / owner / creator | 写评论 | 记 `comment`；若 `blocked` 或 `review` 自动回 `open` | `Steer` + `Task` origin（`[task #N]` 信封） | **assignee** | 已结案只留字；操作者即 assignee 时不发；不抄送 owner |
| **assignee**（执行 agent） | 写评论 | 记 `comment` | `Steer`（无 origin：`#id + 标题 + 执行方评论 + 补充指示提示`） | **有效 owner** | 无有效 owner、等于 assignee、或会话已删 |
| 第三方 agent 会话 | 写评论 | 记 `comment` | 不发送、不解封、不回报 | — | 点对点沟通直接用 `post_message` |
| assignee 或人 | 状态 → `review` | 记 `status`（`reason="review"`，note 为交付说明） | `Steer`（无 origin：`#id + 标题 + 操作者提交待验收 + note + done/comment 指引`） | **有效 owner** | 同上 |
| owner / creator / 人 | 状态 → `done` | 记 `status` + `closed_at`；非执行方定向取消本任务 | `Steer`（无 origin：`#id + 标题 + 操作者 + note`） | **有效 owner** | 同上；接收方等于本次操作者时不发 |
| 任意调用方 | 状态 → `cancelled` | 记 `status` + `closed_at`；非执行方定向取消本任务 | `Steer`（无 origin：`#id + 标题 + 操作者 + note`） | **有效 owner** | 同上 |
| 任意调用方 | 状态 → `blocked` | 记 `status` + `blocked_on` / `reason` | `Steer`（无 origin：`#id + 标题 + 操作者 + reason`） | **有效 owner** | 同上 |
| 非执行方 | 状态 → `open`（仅限 `blocked` / `review` → `open`） | 记 `status` | `User` + `Task` origin（复工信封：`--note` 作为本轮输入；从 `blocked` 且无 `--note` 时带回上次阻塞原因） | **assignee** | 操作者即 assignee 时不发；由评论触发的解封不重复发送 |
| 人 / agent | 改文档 `update` / 改执行方 `assign` / 改 owner `transfer` | 记 `edit` / `assign` / `edit(owner → …)` | 只发 `Notification::TaskChanged` 刷新 GUI | — | 下一轮信封自然携带新文档；有效 owner 的变更影响之后的通知 |
| 内核 | `turn_started` / `turn_ended` / 重启对账 | 记轮次日志 | 不发送 | — | 避免多轮对话每轮都打扰 owner；`review` 未解封的旧输入由 `TurnStart::Closed` 丢弃 |

## 4. 典型时序

### 4.1 飞书派单、提问与结案

1. 人在飞书让 creator（S1）派活 → S1 执行 `yomi task create "修登录页" --assignee S2 --start --json`，立即拿到 `id=12` 与 `session_id=S2`；内核用 `User` + `Task` origin 把信封投给 S2。
2. S2 遇到问题执行 `yomi task comment 12 "先用 mock 还是等网关？"` → 记账，并 `Steer` S1。
3. S1 在飞书向人确认（或自行作答）后执行 `yomi task comment 12 "先用 mock"` → 记账，并用 `Steer` + `Task` origin 投给 S2（若处于 `blocked` 一并拉回 `open`；S2 正在跑 #12 时下一步注入纠偏，正在跑别的任务或空闲时等空闲独立起轮）。
4. S2 完成执行 `yomi task status review 12 --note "已修复，测试通过"` → 记账，并 `Steer` 有效 owner（默认 S1）；S1 核验后执行 `yomi task status done 12 --note "验收通过"` 结案并把结论回复到飞书；需要返工则 S1 评论一句，任务回 `open` 并投给 S2。

### 4.2 一个 creator 给同一 assignee 连派多件任务

1. S1 连续执行 `task create ... --assignee S2 --start` 派出 #1、#2、#3，全部立即返回，不等待前一件完成。
2. S2 按 mailbox 到达顺序逐件执行，每件独立记 `turn_started` / `turn_ended`。
3. 某件任务评论或结案时，`Steer` 有效 owner 的通知固定带 `#id + 标题`；owner/creator 用 `yomi task comment <id> "..."` 回复：若 S2 正在跑该任务则并入当前轮纠偏，否则留在 steer 队列等空闲为该任务独立起轮并记轮次。
4. 人中途取消 #1：只停 #1 正在运行的轮次、只从 mailbox 撤回 #1 的排队信封；#2、#3 不受影响，继续执行。
5. 任务转给另一个会话跟进：`yomi task transfer <id> --session S3` 后，执行方的评论与 `review` / 状态通知只发 S3；S3 的评论能直接 steer S2；creator S1 仍保有 `done` 与评论权，但不再收日常回报。

## 5. 防护与边界

- **防自激**：发送方等于接收方（含有效 owner == assignee、creator == assignee）时不发送；已结案（`done`/`cancelled`）任务的评论只留字，不投递、不改状态。
- **防客套循环**：给 owner 的评论通知注明「补充指示或要求修改用 `yomi task comment …`」，不承诺执行方会自动结案；状态回报不带回复引导。
- **信封命令带编号**：发往 assignee 的信封里，`comment` / `status` 示例命令固定带 `#id`（普通执行方为 `yomi task status review 12 --note "..."`，自派/owner 情形才附 `done`），并附 `yomi task list --session --active`；无有效 owner 时提示留言由人在面板查看。
- **`done` 权限**：人、有效 owner、creator 可结案；普通执行方直接 `done` 被拒并提示 `review`。通知仍只发给有效 owner 一个会话，避免两个会话同时醒来回话。
- **定向取消**：非执行方把任务改为终态时，向内存中正在跑该任务的会话、mailbox 里还有该任务未消费信封的会话，以及当前绑定会话发 `AgentInput::CancelTask { task_id }`：只撤回该任务的排队信封（含 steer），仅在在跑轮次属于该任务时停轮，保留其他排队项且不中止 `/btw` 旁问。若结案与入队并发导致信封漏撤，agent 取到已结案任务的输入时直接丢弃、不执行。`/stop`、删会话、daemon 关停仍走会话级 `Cancel`。
- **review 停轮**：`review` 未解封时，`turn_started` / `record_turn_started` 丢弃该任务的旧排队输入，避免状态显示待验收而 agent 又跑起来；正常解封先落库 `open` 再投递，不受影响。
- **同会话多任务**：同一 assignee 同一时刻只跑一轮 agent loop，多件任务串行推进；同一任务的连续评论可合并起一轮，不同任务的评论各自独立起轮、各记各的轮次账。
- **有效 owner 会话已删**：跳过 `Steer`，不影响账本写入；只要 creator 或人在，仍可结案。

## 6. 明确不做

- 不做第三方 `task subscribe` 订阅表或命令。
- 不做 task 专属飞书通知卡片（owner 是飞书会话时，由 owner 自己回复到飞书）。
- 不引入新的通知总线。
- 不对「一轮跑完但未报状态」做猜测性提醒。
- 不提供 `--as-human` 身份伪装开关。
- 不内置 `task wait`；如脚本需要阻塞等待，后续可单独加只读轮询的 CLI 命令。
