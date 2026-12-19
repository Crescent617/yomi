# 任务（task）

任务状态、评论与轮次日志的共享账本，agent 与人经 daemon 落库、共用 CLI。

相关：`yomi doc cron`、`yomi doc sessions`。

## 执行方

跨会话派活与验收用 `task`；会话内临时子任务用 `agent` 工具；点对点捎话用 `post_message`。

`[task #N]` 信封含正文、最近评论、最近状态说明与出口说明，触发输入（评论/解封说明）另列「这一轮的输入」；更多日志 `yomi task show <编号>`。**最终回复不进账本也不进通知**：结论写 `--note`/`--reason`，长材料写文件留绝对路径。

按结果三选一：

- `yomi task status review <编号> --note "交付内容、验证结果、产物路径"`：交阶段/成品验收，转 `review` 通知有效 owner；CLI 提示停轮后立即结束本轮，不改代码、不 sleep 轮询。已在 `review` 时 `--note` 为空或与上次 review 说明相同则幂等返回，不写日志、不重复通知 owner。
- `yomi task status blocked <编号> --on human --reason "卡在什么上、需要定什么"`：需对方答复、拍板或外部恢复才能继续才用。`--on` 取 `human`（默认）/`dependency`/`environment`；理由用 `--reason` 不用 `--note`。报完结束本轮、别 sleep 轮询；解封输入会叫醒。
- `yomi task comment <编号> "进展摘要"`：执行方只记账不推 owner（`show`/信封可见），不改状态也不结束本轮；不要 comment 提问后停手等回答。

- 没有 `failed` 状态：做不了报 `blocked` 或 `review`；`done` 限 owner/creator/人（兼任时信封会给 `done` 命令）。
- 编号可写 `12` 或 `#12`。`comment`/`status` 可省 `<编号>`：按 `$YOMI_SESSION_ID` 取在跑轮任务，无则取唯一未结案绑定任务（0 件或多件报错）；非绑定执行会话（owner/creator/人/子代理）须带编号。
- 报错：权限/参数错按提示改。`changed concurrently`/`was closed meanwhile` 先 `task show` 重读再定；若错误以 `comment saved, but` 开头，则评论已落账但状态未改，勿重发评论，必要时补 `status open`。

## owner 与 creator

有效 owner = 显式 `--owner`（`owner_session_id` 非空）否则 creator。通知取存活会话：显式 owner 被删则回退 creator（须存活、非绑定执行会话，开头注明）；无存活接收方则不推会话（仅 `review`/`blocked` 留系统说明）。收件人等于绑定执行会话或本次操作会话（`caller.session`）时自跳过。

收到 `review`：

1. 先 `yomi task show <编号>` 核对完成标准、`--note` 与日志，不凭摘要结案。
2. 通过：`yomi task status done <编号> --note "验收结论"`。
3. 退回修改：`yomi task comment <编号> "修改要求"` 或 `yomi task status open <编号> --note "…"`，一次写全意见。
4. 标准不清：缺交付细节用 `comment` 让执行方补；**需人拍板的标准不要 `comment` 问执行方**——有绑定聊天时回复写明待确认问题到该聊天；无绑定聊天且 creator 为另一存活会话（≠本会话）时用 `post_message`（`agent_id` 填该 creator id）请其转达；本人即 creator 或无此会话时勿给自己发 `post_message`（会自发自收唤醒自己），纯 headless 无聊天绑定时也不会自动推给真人。确认前保持 `review`。

收到 `blocked`：能答或协调就 `yomi task comment <编号> "回答/指示"` 解封；纯知会忽略即可。

- 非执行方 owner/creator 或人评论：`blocked`/`review` 退回 `open`（`open` 不变）并投当前绑定执行方（本任务轮在跑则注入本轮，否则起新轮）；执行方本人、第三方与结案后评论只记账，不投递、解封或通知 owner（结案时 CLI 注明）。
- **owner 纯文本回复不进账本也不送执行方**（只留会话记录，有绑定聊天才发到聊天）；要送达执行方须用非执行方 owner/creator 或人的评论，或 `task status open`。

## 状态与权限

权限是协作护栏非安全沙箱。身份只看 `$YOMI_SESSION_ID`（CLI 自动传）：传了须是存在的会话（失效报错），不传视为人。

五态：`open`、`blocked`、`review`（均非终态）、`done`（可由人重开）、`cancelled`（不可逆）。「正在跑」是内存活跃轮次而非状态；`turns` 为累计轮数（一轮结束≠结案）；`--active` = `open`+`blocked`+`review`。

角色（子代理归属父会话 `actor`）：creator 为建卡会话（人建卡为空），建后不变；执行方为当前绑定会话 `session_id`（调用方 `session` 或 `actor` 等于它即算）；owner 须顶层会话（非 `sub_…`），未指定跟 creator，收 `review`/`blocked`/结案/解封知会。

| 动作 | 允许谁 | 被拒或边界 |
| --- | --- | --- |
| `status review` / `status blocked` | 当前执行方、持本任务未收口轮的会话、人 | 第三方 |
| `status done` | 有效 owner、creator、人 | 普通执行方（兼任 owner/creator 除外）、第三方 |
| `status cancelled` | 执行方、有效 owner、creator、人 | 第三方 |
| `status open`（`blocked`/`review`） | 有效 owner、creator、执行方、人 | 第三方；当前已 `open` 或终态 |
| `status open`（`done` 重开） | 仅限人，`--note` 必填非空原因 | 一切 agent；`cancelled` 不可重开 |
| `comment` 解封/投递 | 人、非执行方本人的有效 owner/creator | 其余角色（只记账） |
| `assign` | 执行方/有效 owner/creator/人；未绑卡不限 | 终态；目标会话不存在；第三方改派已绑卡 |
| `set-owner` | 当前有效 owner、creator、人 | 其余角色；目标非顶层存活会话；终态 |

## 命令参考

```bash
yomi task create "标题" [--body "…"] [-d 目录] [--assignee sess_…] [--owner sess_…] [--parent 编号] [--project id] [--source 标记] [--start] [--json]
yomi task list [--status open|blocked|review|done|cancelled] [--active] [--session [sess_…]] [--limit 50]
yomi task show <编号>
yomi task comment [<编号>] "内容"  # 或 --file note.md
yomi task update <编号> [--title "…"] [--body "…"]
yomi task status review|done|cancelled [<编号>] [--note "…"]
yomi task status blocked [<编号>] [--on human|dependency|environment] [--reason "…"]
yomi task status open [<编号>] [--note "…"]
yomi task assign <编号> (--session [sess_…] | --new)
yomi task set-owner <编号> (--session [sess_…] | --clear)
```

字数上限（去首尾空白）：标题 60、正文 800、评论与 `--note`/`--reason` 2000；`--parent` 子任务深度上限 2。flag 见 `yomi task <子命令> --help`。

- `create`：`-d` 缺省用 agent 默认工作目录；`--assignee`（别名 `--session`）缺省则首投新建会话（审批级别未在模板指定时跟随当前 `auto_approve` 配置）。不加 `--start` 不投递，由人/非执行方 owner/creator 评论或 `assign` 触发投递。显式 `--owner` 发接手知会；`--json` 含 `id`、`session_id`、`owner_session_id`。
- `status open`：拉回 `open` 并 `Steer` 投复工信封。无 `--note` 时：`blocked` 有原因填「继续处理。上次阻塞原因：…」，无原因填「继续处理（上次阻塞于 <on>，未注明原因）」，皆无填「继续处理。」（同 `review`）；调用方正跑本任务轮不投也不通知，否则给有效 owner 发解封知会（收件人等于本会话时自跳过，不用回）。
- `status done|cancelled`：撤未消费的本任务排队信封并停签发前已认领的在跑轮，仅 `review → done` 例外（只撤信封不停轮，按 `completed` 收口）；操作者当前会话跳过取消与撤队列。结案通知有效 owner（不用回）。
- `assign`：不改状态与 owner。同值幂等（目标已是绑定会话）不改不投不撤；其余改绑并尽力撤旧会话未消费信封（撤失败仅记 warn）：`open` 且目标非操作者当前会话时投新会话，非 `open`（CLI 打 `binding updated only`）或目标为操作者当前会话时不投（后者直接开工交 `review`），后续解封投当前绑定会话。旧会话在跑轮不取消，未收口轮仍可报 `review`/`blocked`。投递失败绑定已存，重跑同值不补投，须 `open` 下人/非执行方 owner/creator 评论触发。`--new` 审批级别同样缺省跟随 `auto_approve`。
- `set-owner`：只换 owner（`--clear` 恢复跟 creator），不投执行方；给新有效 owner 发接手通知，同值幂等。
- `update`：只改标题/正文，不投递（下次信封用新内容），记 `edit` 日志；不限角色、结案卡也可改；未给字段或值未变报 `nothing to update`。
- 裸 `--session`：只取 `$YOMI_SESSION_ID`；无则 `list` 回退当前目录最近会话，`assign`/`set-owner` 报错。
- `show`：恒打状态与 `owner`，有则打 `session`、`creator`、目录等，另打最多 200 条日志（行尾 `(…xxxxxx)` 为会话 id 后 6 位，`assigned →` 行给目标全 id）。
- 绑定会话被删：下次投递按模板新建会话并记 `assign`；owner/creator 被删不重建。
