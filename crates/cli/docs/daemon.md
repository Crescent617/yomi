# daemon

相关：`yomi doc config`（reload 规则与 auth-hash）、`yomi doc debug`（日志与隔离测试）、`yomi doc deployment`（探针）。

- `yomi daemon status|stop|restart|lock-path`（`start` 内部命令）：unix `stop` 按 `data_dir` 锁找进程（不看 `YOMI_SOCKET`）；`restart` 先按 `YOMI_SOCKET`（缺省默认 socket）发 wire `restart`，失败或未停妥才回退 `stop` 再拉起。
- 另开 socket 的实例须同时设对 `YOMI_SOCKET` 与 `YOMI_DATA_DIR`：只漏前者，`restart` 连默认 socket，默认实例在跑且 wire 成功即误重启它；只漏后者，wire `restart` 仍命中目标，但 `stop` 与回退路径按默认 `data_dir` 锁停进程（默认实例在跑即误停）。
- `yomi daemon reload`：应用盘上 `config.toml`（不重启不断会话，命中资源类或解析失败则整份拒绝）并热更插件 `mcp.toml`（单包/单台 `config_error` 只隔离不阻塞）；资源类改动须 `restart`。输出无变化 `Config unchanged; nothing to reload`、配置变化 `Config reloaded` + `applied: ...`、MCP 变化 `MCP reloaded`。
- `yomi daemon config`：盘上与运行中差异、生效方式、上次 reload/解析失败原因。
- `restart` 打断在跑轮次，先 `yomi rpc list_running_sessions` 确认。IM `/restart` 限 `admin_users`；GUI Restart 同为重启（限 GUI 托管 daemon）。
- `yomi daemon auth-hash [密码]` / `--generate`：用法与配置指引见 `yomi doc config`。
- **自杀式重启（agent 重启自己）**：`restart` 生效时本进程即死——命令须立即 exit 0，别在同条命令里 `sleep` + 验证（会误报诱发重试）。先建一次性 cron 自检（重启后照跑），再后台延迟 restart 并结束本轮：

  ```bash
  yomi cron create --name restart-self-check-<版本号> --session <本会话id> --max-runs 1 \
    --schedule "$(date -v+2M '+%-M %-H %-d %-m *')" \
    --message '自检重启：yomi doctor + yomi --version，简报结果'
  nohup sh -c 'sleep 8; yomi daemon restart' >/dev/null 2>&1 &
  ```

  `date -v+2M` 是 macOS 写法，Linux 换 `date -d '+2 min'`。
