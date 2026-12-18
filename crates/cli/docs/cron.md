# cron

相关：`yomi doc tasks`、`yomi doc sessions`。

`create` 须给 `--name`、`--schedule`，并在 message 类（`--message` 发消息触发 agent）与 shell 类（`--command` 跑 shell）中二选一互斥。

- `yomi cron list|get|create|update|pause|resume|delete`；`yomi cron trigger <id>` 手动触发（绕过 precheck）。schedule 为 5–7 字段（6 为前导秒、7 为秒+年），本地时区；一次性任务用 `--max-runs 1` 配近未来 schedule。
- `--precheck <命令>`：调度触发前先跑，exit 0 才执行（非空 stdout trim 后按 2048 字节预算截断再并入 message 类消息）；非零退出、超时（固定 60 秒不可配）或执行失败均静默跳过，不计 run 数、不记错误。precheck cwd 取 shell `--work-dir` 或 message 会话模板目录，缺省回退 daemon cwd（非会话 cwd），脚本用绝对路径。
- shell 类退出码 `42` = 自我完成（标 `Completed` 不再调度；仅调度执行兑现，手动 `trigger` 不生效）。
- `--work-dir`：shell 类为命令 cwd（缺省为 daemon 进程 cwd 而非会话 cwd，GUI 拉起时常为 `/`，勿直接依赖相对路径）；message 类（不给 `--session` 时每次新建独立会话）为新会话目录（缺省：会话内工具创建继承会话 cwd，CLI 创建落 `<data_dir>/workspace`）；与 `--session` 同给报错（`--session` 也仅限 message 类）。
- `--expires-at <RFC3339>` 设过期；`yomi cron update <id>` 用 `--max-runs 0`、`--expires-at never` 分别清次数与过期限制。
