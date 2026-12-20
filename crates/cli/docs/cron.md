# cron

相关：`yomi doc tasks`、`yomi doc sessions`。

`create` 须给 `--name`、`--schedule`，并在 message 类（`--message` 发消息触发 agent）与 shell 类（`--command` 跑 shell）中二选一互斥。

- `yomi cron list|get|create|update|pause|resume|delete`；`yomi cron trigger <id>` 手动触发（绕过 precheck）。schedule 为 5–7 字段（6 为前导秒、7 为秒+年），本地时区；一次性任务用 `--max-runs 1` 配近未来 schedule。
- 一次性任务（`max_runs=1`）停机错过排期：重启加载时迟到 ≤15 分钟立即补跑一次；迟到 >15 分钟标 `failed`、写 `last_error` 原因并清空 `next_run_at`（不静默推到明年）。日/月具体且无显式年份的一次性排期，下次触发距今 >45 天会在创建、改排期/次数或恢复 active 时报错（含卡片 ▶️ 恢复；跨年元旦提醒 45 天内不受影响；更远未来用 7 字段 cron 显式写年份）。暂停后恢复 active 会按当前时间重算 `next_run_at`（不补跑暂停期间错过的触发），不会被当成停机错过。
- `--precheck <命令>`：调度触发前先跑，exit 0 才执行（非空 stdout trim 后按 2048 字节预算截断再并入 message 类消息）；非零退出、超时（固定 60 秒不可配）或执行失败均跳过本次触发，不计 run 数、不写 `last_error`，但记 `last_skipped_at`/`last_skip_reason`（`cron list` 的 LAST SKIP 列、`cron get` JSON 与工具 `list`/`get` 可见，原因含退出码与 stderr 摘要）。precheck cwd 取 shell `--work-dir` 或 message 会话模板目录，缺省回退 daemon cwd（非会话 cwd），脚本用绝对路径。
- `send_message` 入队即计 `run_count`；异步轮次回执失败写 `last_error`，若任务已达 `max_runs` 被标 `completed` 则改标 `failed`（不自动重跑，防重复副作用）；之后重跑成功回执会把这类已达 `max_runs` 的 `failed` 对称恢复为 `completed`（`run_count` 未达 `max_runs` 的失败如停机错过不恢复）。任务转 `completed` 时清空 `next_run_at`。
- shell 类退出码 `42` = 自我完成（标 `Completed` 不再调度；仅调度执行兑现，手动 `trigger` 不生效）。
- `--work-dir`：shell 类为命令 cwd（缺省为 daemon 进程 cwd 而非会话 cwd，GUI 拉起时常为 `/`，勿直接依赖相对路径）；message 类（不给 `--session` 时每次新建独立会话）为新会话目录（缺省：会话内工具创建继承会话 cwd，CLI 创建落 `<data_dir>/workspace`）；与 `--session` 同给报错（`--session` 也仅限 message 类）。
- `--expires-at <RFC3339>` 设过期；`yomi cron update <id>` 用 `--max-runs 0`、`--expires-at never` 分别清次数与过期限制。
