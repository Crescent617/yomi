# daemon

相关：`yomi doc config`（reload 的分段规则）、`yomi doc debug`（headless 与日志内容）。

- `yomi daemon status` / `restart` / `stop`（`start` 仅供内部调用）。
- `yomi daemon reload`：重读 `config.toml` 并应用到运行中的 daemon，不重启、不断会话。值类字段立即生效；命中资源类字段（`data_dir`、`log_dir`、`socket_auth_hash`、`[env]`、技能目录与扫描深度、`max_checkpoints`）则整份拒绝并点名，改完走 `yomi daemon restart`。分段规则见 `yomi doc config`。
- `yomi daemon config`：盘上配置与运行中的差异——哪些段 reload 即可生效、哪些要重启、盘上那份解析不了的原因、上次 reload 失败原因。
- `yomi doctor`：daemon、channels、cron、存储、配置整体自检，任一 ❌ 即 exit 1——重启后自检、发版门禁用它。
- 重启路径：CLI `yomi daemon restart`、IM `/restart`（限 `admin_users`）、GUI 配置页的 Restart——只有资源类字段改动才需要；值类字段在配置页点 Apply 即可（`yomi daemon reload` 同义）。**进行中的 run 会被打断**——先 `yomi rpc list_running_sessions` 确认没在跑。
- **自杀式重启**（agent 重启自己）：restart 生效时本进程即死——命令必须**立即 exit 0**，不在同一条命令里 `sleep` + 验证（必误报，诱导重试）。先排一次性 cron 自检（重启后照跑），再 `nohup sh -c 'sleep 8; yomi daemon restart' >/dev/null 2>&1 &` 直接结束：

  ```
  yomi cron create --name restart-self-check-<版本号> --session <本会话id> --max-runs 1 \
    --schedule "$(date -v+2M '+%-M %-H %-d %-m *')" \
    --message '自检重启：yomi doctor + yomi --version，简报结果'
  ```

- 日志：`~/.yomi/logs/daemon.<date>.log`（`tui.`/`run.` 前缀同理）。
- `yomi daemon auth-hash [密码]`：算 socket 密码哈希；`--generate` 生成随机 token + 哈希 + 配置指引。鉴权全貌见 `yomi doc config` 的 socket 鉴权节。
- 容器/K8s 部署与 readiness 探针：`yomi doc deployment`。
