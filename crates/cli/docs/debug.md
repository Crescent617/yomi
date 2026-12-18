# 调试

相关：`yomi doc daemon`、`yomi doc deployment`、`yomi doc wire`。

- `yomi run "<prompt>"`：headless 一次性运行。退出码 0 成功 / 1 启动、配置或用法错 / 2 失败 / 3 超迭代 / 124 超时（`--timeout <秒>`）/ 130 取消。默认 `safe` 审批（只读直接跑）；`-y`/`--yolo` 或 `--auto-approve dangerous` 全批准（含 `--resume`）；`--auto-approve safe|caution` 只设新会话，`--resume` 沿用原级别。`--fg` 用进程内核不经 daemon。
- shell 工具与 cron shell 子进程注入 `YOMI_DATA_DIR`（有会话加 `YOMI_SESSION_ID`），可用它回连 CLI（如 `yomi session cat -s "$YOMI_SESSION_ID"`）。
- `yomi events [-s <sid>]`：事件 NDJSON（默认当前目录最近会话）；`--all` 跨会话仅实时；`--after-event-id <id>` 断点续传（限单会话，与 `--all`/`--channels` 同给报错）；`--channels [--channel <name>] [--raw]` 入站通道事件。
- `yomi rpc <method> [params-json]`：wire 逃生舱口；`--help` 列方法、`<method> --help` 看参数 schema（无需 daemon）。流式方法只回 ack，事件用 `yomi events`。
- `yomi usage [-n 天数] [--model <名>] [--provider <名>]`：token 用量（默认 7 天）。
- `yomi gc [--yes] [--vacuum]`：清过期会话、无属主文件与过期缓存行，默认 dry-run、`--yes` 真删、`--vacuum` 压缩（`--days` 等见 `--help`）；`[gc] auto` 每日自动清。
- `yomi doctor`：自检 daemon/channels/cron/存储/配置，任一 ❌ exit 1（仅 ⚠️ 仍 exit 0）。
- 日志：`~/.yomi/logs/daemon.<date>.log`（`tui.`、`run.` 前缀同理）。
- **隔离测试 daemon**（与生产并行；`YOMI_CONFIG` 文件不存在时内核会静默回落 `~/.yomi/config.toml` 双开生产通道，必须先建目录并确保配置里删净 channels 段）：

  ```sh
  mkdir -p /tmp/yomi-test
  cp ~/.yomi/config.toml /tmp/yomi-test/config.toml   # 先删掉整个 [[channels]] 块（含 [channels.platform]）再继续
  export YOMI_DATA_DIR=/tmp/yomi-test YOMI_SOCKET=/tmp/yomi-test.sock YOMI_CONFIG=/tmp/yomi-test/config.toml
  test -f "$YOMI_CONFIG" && ! grep -Eq '^\[\[?channels' "$YOMI_CONFIG" || { echo "config 不存在或仍含 channels 段"; exit 1; }
  nohup yomi daemon start >/dev/null 2>&1 &
  for _ in $(seq 1 60); do yomi cron list >/dev/null 2>&1 && break; sleep 1; done
  yomi doctor
  ```

  - `daemon start` 是前台命令必须后台化；socket 已 bind 不代表存储就绪（上面用 `cron list` 轮询等就绪），直接跑 `doctor` 可能误报 ❌。
  - **停测试 daemon 必须先设对 `YOMI_DATA_DIR`**（unix 按 `<data_dir>` 单例锁定位进程，只设 `YOMI_SOCKET` 执行 `yomi daemon stop` 会误停生产）。
  - 测 agent 内的新 CLI：给 daemon 的 `PATH` 前置构建目录。要零 skill 加 `HOME=<隔离目录>`（`~/.agents/skills` 跟 `HOME`）。不动 daemon 用 `yomi run --fg` / `yomi tui --fg`。
