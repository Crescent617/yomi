# 任务（task）

一件事（task）加它上面发生过的账本记录。agent 和人用同一套 CLI，操作都经 daemon 落库。
相关文档：`yomi doc cron`（定时触发）、`yomi doc sessions`（会话）。

怎么选工具：跨会话派活、需要跟踪进度与验收结论用 `task`；当前会话里拆出去做的临时子任务用
`agent` 工具；会话之间点对点捎话用 `post_message`。

权限是协作护栏不是安全沙箱：防止误关单、越权改状态。省略任务编号、裸 `--session` 只在明确
属于自己的场景用；不确定时**始终显式写 `<编号>`**（`12` 或 `#12` 均可）。

## 执行方速查

收到 `[task #N]` 信封就是任务轮次：「这一轮的输入」是本次触发内容，另有任务正文、最近评论与
最近状态说明；完整历史跑 `yomi task show <编号>`。**你的最终回复文本不进账本也不进通知**，
owner 只看得到 `--note`/`--reason`、评论和任务日志——交付内容与验证结果务必写进 note/reason，
长材料写进文件留路径。

按结果三选一（都建议显式带 `<编号>`）：

- **交阶段成果或成品验收**：
  `yomi task status review <编号> --note "交付内容、验证结果、产物路径"`
  任务转 `review`（非终态），通知有效 owner。CLI 提示停轮后**立即结束本轮等反馈**，不要继续改、
  不要 sleep 或轮询。
- **需要对方回答、拍板或外部恢复才能继续**：
  `yomi task status blocked <编号> --on human --reason "卡在什么上，需要定什么"`
  任务转 `blocked`，通知有效 owner。`--on` 取 `human`（默认，等人拍板/给信息）、`dependency`
  （等另一件事完成）、`environment`（等机器/凭证/外部服务）；`blocked` 用 `--reason` 不用
  `--note`。**报完结束本轮，别 sleep 或轮询**——解封评论或 `status open` 会把复工输入送来叫醒你。
- **只是留档进展，不需要 owner 处理且本轮继续干**：
  `yomi task comment <编号> "进展摘要"`
  只记账不推送 owner，**发完接着干、别结束本轮**。owner 之后被 `review`/`blocked` 唤醒时能看到。
  不要用 `comment` 提问然后停手等回答（叫不醒 owner），需要等答案就报 `blocked`。

其他硬规则：

- **没有 `failed` 状态**：做不了选 `blocked` 或 `review`（说明情况），不要跑 `status failed`。
- **`done` 不归普通执行方标**：`done` 限有效 owner、creator 或人；只有当你这个会话本身也是
  creator 或有效 owner（自派任务等）时才能自己 `yomi task status done <编号> --note "..."`。
- **显式写编号**：`comment`/`status` 省略 `<编号>` 只限执行方在自己的当前任务轮内；owner、
  creator、人必须带编号，子代理操作父会话的任务也必须带编号（省略会拿子代理自己的会话 id 查，
  查不到或误改别的任务）。
- **被报错了怎么办**：
  - 权限或参数错误：按报错信息里给出的正确命令重发（如普通执行方报 `done` 会提示改用 `review`）。
  - `task ... changed concurrently (now ...)` 或 `was closed meanwhile`：说明别人在你读取后改了
    任务，先 `yomi task show <编号>` 重读最新状态再决定，不要盲目重试。
  - 评论解封第二次仍冲突时报 `comment saved, but task ... changed concurrently`：评论**已经
    记账保住，不要原样重发同一条评论**；先 `task show`，必要时补 `status open`。

## owner 与 creator 速查

通知发给**有效 owner**：指定了 `--owner` 就是该会话，没指定则跟随 creator（creator 会话被删或
指定 owner 会话被删时按存活情况回退，都不可达则不推任何会话、只在账本留系统说明由人在面板看）。
不会通知给当前绑定执行会话自己，也不会通知给发起本次操作的那个会话（自跳过）。

收到 `review` 通知后：

1. 先 `yomi task show <编号>` 核对正文完成标准、交付 `--note` 与最近日志，不要只看通知摘要就结案，
   不要省略编号。
2. 通过：`yomi task status done <编号> --note "验收结论"`。执行方还没说完的收尾话不会被掐断，
   会正常收口；结案后任务上的评论只记账、不通知任何人。
3. 要修改或补交付细节：`yomi task comment <编号> "修改要求"`（见下面评论规则，会退回 `open` 并
   投给执行方），也可 `yomi task status open <编号> --note "..."`。退回意见尽量一次写清。
4. 完成标准不清楚：缺交付细节就 `comment` 让执行方补充（会退回 `open` 继续改）。**属于人要拍板的
   标准不要直接 comment 问执行方**（会触发返工）：本会话绑定了聊天渠道时在回复里写明待确认问题
   并保持 `review`（回复会发到该聊天）；未绑定聊天渠道时纯文本没人看得到，改用 `post_message`
   （`agent_id` 填 creator 会话 id）请 creator 转达。没人确认前保持 `review`。

收到 `blocked` 通知后：能回答或协调就用 `yomi task comment <编号> "回答/指示"` 解锁；如果只是
知会或需要别人处理，忽略本条即可，不必回复确认。

**评论与解封规则（owner / creator / 人）**：

- 非执行方本人的 owner/creator 或人写评论：任务在 `blocked`/`review` 时退回 `open` 并把评论投给
  **当前绑定的执行方**；任务已是 `open` 时状态不变，但**同样会投递**给当前绑定执行方（执行方在跑
  本任务轮时作为本轮补充输入注入，空闲时唤起新轮）。任务已改派时也是投给当前绑定的新会话。
- 执行方本人（含改派后仍持有旧轮次的会话）和第三方 agent 评论只记账，不投递、不解封、不通知 owner。
- **你的纯文本回复不写进账本、也不投递给执行方**（只留在本会话记录；有绑定聊天时才发到该聊天）。
  要执行方看到的内容必须落在 `task comment` 或 `task status` 上。

`review` 下重复交相同 `--note` 或空 `--note` 会幂等忽略（不刷日志、不重复叫醒 owner）；带新说明
则正常记录并通知。

## 状态与权限

任务五态：`open`（待处理/可执行）、`blocked`（阻塞待解）、`review`（已交验收，非终态）、
`done`（验收结案）、`cancelled`（取消结案，对所有人不可逆）。「正在跑」指内存里有活跃 agent
轮次，不是独立状态；账本里的「一轮开始/结束」只是轮次历史，`turns` 是累计轮数，一轮结束不等于
任务结案。

三个会话角色（子代理归属父会话，但直绑子代理会话时子代理本人也算执行方）：

- **creator（发起方）**：建卡时确定、不变；保留 `done` 验收权、评论解封权和改派权。
- **assignee（执行方）**：当前绑定的执行会话（字段 `session_id`），谁干活；`assign` 可改绑。
- **owner（跟进/验收方）**：接收 `review`/`blocked`/结案通知与解封知会的会话；必须是顶层会话
  （不能是 `sub_…` 子代理会话），`set-owner` 可改，未指定时跟随 creator。有效 owner = 显式
  `owner_session_id`（非空）否则 `creator_session_id`。

身份只看 `$YOMI_SESSION_ID`（CLI 自动传）：传了就必须是存在的会话（失效 id 直接报错拒绝，不会
把人权限放给你）；不传才是「人」。权限速查（下表「人」指无会话身份的调用）：

| 动作 | 允许谁 | 主要被拒情况 |
| --- | --- | --- |
| `status review` / `status blocked` | 执行方、仍持有本任务未收口轮次的旧执行会话、人 | 纯第三方 agent |
| `status done` | 有效 owner、creator、人 | 普通执行方（兼任 owner/creator 除外）、第三方 agent |
| `status cancelled` | 执行方、owner、creator、人 | 纯第三方 agent |
| `status open`（从 `blocked`/`review`） | owner、creator、assignee、人 | 第三方 agent；当前已是 `open` 或终态 |
| `status open`（从 `done` 重开） | 仅限人，且 `--note` 必填非空原因 | 一切 agent；`cancelled` 永不可重开 |
| `comment` 解封/投递 | 人，或非执行方本人的 owner / creator | 执行方本人与第三方 agent（只记账） |
| `assign` | 相关方（执行方/owner/creator/人）；未绑会话的卡允许自认领 | 第三方 agent 改派别人已绑定的卡 |
| `set-owner` | 当前有效 owner、creator、人 | 执行方自封、第三方改派、目标非顶层存活会话、终态 |

## 命令参考

```bash
yomi task create "标题" [--body "目标、验收、约束"] [-d 工作目录] [--assignee sess_…] [--owner sess_…] [--parent 编号] [--start] [--json]
yomi task list [--status open|blocked|review|done|cancelled] [--active] [--session [sess_…]] [--limit 50]
yomi task show <编号>
yomi task comment <编号> "内容"                  # 长文本可用 --file note.md
yomi task update <编号> [--title "…"] [--body "…"]
yomi task status review|done|cancelled <编号> [--note "…"]
yomi task status blocked <编号> [--on human|dependency|environment] [--reason "…"]
yomi task status open <编号> [--note "…"]
yomi task assign <编号> (--session [sess_…] | --new)
yomi task set-owner <编号> (--session [sess_…] | --clear)
```

字数上限：标题 60、正文 800、评论与 `--note`/`--reason` 2000（首尾空白去掉，超限报错）。
账本只放结论与摘要，长材料写进任务工作目录的文件留路径（正文每轮会进信封）。

各命令关键行为（flag 细节同时可看 `yomi task <子命令> --help`）：

- **`create`**：`-d` 指定执行工作目录（缺省用 agent 默认目录）。`--assignee`（别名 `--session`）
  指定执行会话，不指定则先建未绑会话的卡（首次投递时新建会话）。只有 `--start` 会立刻投递执行方；
  **不带 `--start` 不投递**，等人或非执行方 owner/creator 写评论触发，也不能用 `status open` 启动
  （`status open` 对 `open` 报错）。人建卡且不指定 `--owner` 时没有有效 owner 会话（review/blocked
  不推送任何会话，需人在面板看）。显式 `--owner` 且不是执行方或建卡人自己时，建卡发一条 owner 接手
  知会。`--parent` 建子任务（层级深度上限 2）；`--project`、`--source` 见 `--help`。`--json`
  输出任务 JSON（含 `id`、`session_id`、`owner_session_id`）。
- **`comment`**：普通文本参数；轮内省略编号仅限执行方自己（规则见上节）。结案任务上评论只记账，
  CLI 会注明未通知任何人。
- **`status open`**：把 `blocked`/`review` 拉回 `open` 并投递复工信封（`Steer`）。无 `--note` 时
  从 `blocked` 重开自动带回上次阻塞原因。调用方会话本身正在跑本任务轮时不重复往当前轮塞信封。
  非 owner 本人解封会给有效 owner 发一条「退回继续处理」知会（标明知会、不用回复）。
- **`status review` / `blocked` / `done` / `cancelled`**：按角色与状态校验（见上表）。`review`
  保持非终态并通知有效 owner（附 `--note`）；`blocked` 记 `blocked:<on>` 并通知有效 owner；
  `done`/`cancelled` 结案，撤回未消费的本任务排队信封（`review → done` 不打断执行方正在收尾的
  当前轮），结案通知不带回复要求。
- **`assign`**（改派执行方，不改状态与 owner）：
  - `open` 状态：改绑、尽力撤回旧会话未消费的排队信封，并把信封投给新会话（目标就是当前绑定会话
    时幂等不重复投递；指派给操作者自己的当前会话时不重复投）。
  - `review` / `blocked` 状态：**只改绑与撤回旧排队信封、不投递**（CLI 会打印 `binding updated only`），
    等后续 `status open` 或非执行方评论解封时投给**当前绑定的新会话**。
  - 旧会话正在跑的轮次不会被取消，其未收口轮仍可交 `review`/`blocked`（普通评论仍只记账）；CLI 与
    日志会注明哪些会话仍在跑。投递失败时改绑已保存，重跑同值 `assign` 不会补投，需在 `open` 下由人
    或非执行方 owner/creator 评论触发投递。`--new` 新建会话审批等级下限 `caution`，`--session` 沿用
    目标会话等级。
- **`set-owner`**：换有效 owner（`--session` 指定存活顶层会话，`--clear` 清空恢复跟随 creator），
  不改执行绑定、不投给执行方；成功后给新有效 owner 发接手通知（自跳过时不发）。同值重复设置幂等。
- **`update`**：只改 `--title`/`--body`，不改状态、不投递（下次投递信封用新内容），记 `edit` 日志。
- **`list` / `show`**：`--active` 只列未结案（`open`+`blocked`+`review`）；`--session <id>` 过滤
  某会话的任务，裸 `--session` 在 `list` 里 agent shell 认 `$YOMI_SESSION_ID`、人的终端回退当前目录
  最近会话（写操作 `assign`/`set-owner` 的裸 `--session` 只认 `$YOMI_SESSION_ID`，没有则报错）。
  `show` 打印状态、`session`（当前绑定执行会话）、`creator`、`owner`、工作目录与最近日志（最多
  200 条）；日志行尾的 `(…xxxxxx)` 是该条记录关联会话 id 的后 6 位，`assigned →` 行直接给出目标
  会话全 id。绑定会话被删后下次投递会按模板新建会话并记 `assign`；owner/creator 被删不重建，按
  通知回退规则处理。
