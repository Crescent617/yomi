# AGENTS.md

## Design Philosophy

> **The stream is reality.**

1. **Everything is stream** — in as messages, out as events, borne by
   sessions; nothing lives off-stream.
2. **State is cache** — discarded at will, restored at a fold.
3. **Model is suspect** — bounded by design, not by hope.
4. **One data dir, one cron kernel** — `daemon_lock`（flock on `<data_dir>/run/daemon.lock`，仅 enable_cron 的 kernel 获取，`Kernel::stop()` 释放）；环境隔离靠不同 `YOMI_DATA_DIR` 天然并行。锁与 `*.meta` 是运行时文件，归拢在 `run/` 子目录。无跨版本兼容负担（不与旧版互斥，升级靠自杀式 restart 原地换版本）。"daemon 是否在跑"的判定以 wire hello 通过为准（`cli::daemon::try_connect_hello`），socket 可连不算数；unix 上停机/持有者的判定一律走锁探针（`daemon_lock::acquire` 试抢：Free = 无 cron daemon，Held 的 meta pid = 持有者本人——flock 被持有则 pid 必然未回收），任何路径不得拿 pid 活性当判据（容器里 pid namespace 复用会让"pid 活着"撒谎）；pid 文件仅 Windows 停机路径使用（信号靶标，退出判据以 socket 应答为准——该平台上进程活性无可靠判定）。取消与归属语义见 `docs/ARCH.md`「取消与归属」。

### Extension: four ports, no fifth

| Port | Chokepoint | Examples (in-proc / out-of-proc) |
|---|---|---|
| Source (messages in) | input bus | cron, channels / webhook bridge, RPC clients |
| Sink (events out) | event bus | obs cards, persistence / events followers |
| Gate (veto) | conductor | permission checker, interceptors / hook scripts |
| Capability (tools) | ToolRegistry | built-in tools / MCP servers, skills |

In-proc and out-of-proc share one contract (the wire protocol is the bus,
projected over a socket). Default to out-of-proc; promote only when usage
proves out. Extension state lives in sqlite/config — never private.

## Build Commands

```bash
# Build the project
cargo build

# Build release
cargo build --release

# Run linting
cargo clippy --all-targets --all-features

# Auto-fix clippy warnings
cargo clippy --fix --allow-dirty

# Format code
cargo fmt

# Check formatting
cargo fmt -- --check

# Harness 回归冒烟（改 prompt 装配/工具 desc/内置模板/conductor/cron 后跑；
# 自建隔离 daemon，不碰生产）
evals/harness-e2e.sh

# daemon 单例锁改动后跑（自建隔离环境）
evals/daemon-lock-e2e.sh

# 通道类改动（slash 命令、卡片、回复行为）：另需真链路验证（测试账号，见 .agents/skills/yomi-dev）

# running before commit
just ci
```

e2e/调试起 daemon 必须三重隔离：`YOMI_DATA_DIR`（数据）、`YOMI_SOCKET`（socket/pid）、`YOMI_CONFIG`（**config 也必须隔离**——只隔离前两个的话，daemon 按默认发现读 `~/.yomi/config.toml`，以真 bot 身份连渠道 ws，测试实例与生产同号在线抢消息）。`evals/ext-e2e.sh` 已内置空 config 范例。

### Release CI

- `release.yml`（tag `v*` 触发）三平台各自编译、即建即发；release profile 用 `thin` LTO + 默认并行 codegen（勿回退 fat LTO + `codegen-units=1`，单线程链接曾占发版耗时一半以上）。
- Actions 缓存按 ref 隔离，tag 只能回退读默认分支 `main`。`cache-warm.yml` 在 `main` 保持依赖缓存：精确命中即跳过构建，仅依赖/编译配置/rustc 变更时补编；其 job id 与 `Swatinem/rust-cache` 配置须与 `release.yml` 对齐，避免缓存键漂移。

## Architecture Overview

### Crate Structure

- **crates/kernel/** - Core agent system, tools, providers, and business logic
- **crates/cli/** - Command-line interface and main entry point
- **crates/gui/** - Desktop GUI built with Tauri v2
- **crates/tui/** - Terminal UI components using tuirealm

## Rules
### Protocol
- **统一 `snake_case`。** 全项目（Wire、Tauri IPC、数据库、前端 TypeScript）使用 `snake_case`。Rust 类型用 `#[serde(rename_all = "snake_case")]`；Tauri 命令加 `#[tauri::command(rename_all = "snake_case")]`。前端 TS 接口与 Rust serde 输出直接对齐，不做二次映射。内核核心数据结构（如 `Message`）本身不挂 `rename_all`，默认即 `snake_case`，与数据库一致。仅在需要格式化转换时（如审批级别枚举→显示字符串），由 GUI wrapper 层处理
- **Wire 版本纪律**：协议版本号只在破坏性变更时提升并同步抬高兼容下限 `WIRE_MIN_COMPATIBLE_VERSION`；纯增量变更（新方法/新事件变体/带 default 的新可选字段）不升版，靠帧层容错兼容。细则与判定函数见 `crates/kernel/src/wire/mod.rs` 头注释。

### Rust
- write ut in separate test file.
    - e.g. a.rs with a_test.rs. use `#[cfg(test)]`
- **结构性搜索/重构**: 批量查找或改写代码模式优先用 `ast-grep`（本机已装，命令名即 `ast-grep`）而非文本 grep；写 scan 规则时用 `ignores: ["**/*_test.rs", "**/tests/**"]` 排除测试。

### kernel
- **Android (Termux) 平台约束**: `aarch64-linux-android` 是一等编译目标（CI `android-check.yml` 门禁）。不变量：kernel 内所有 `reqwest::Client` 必须从 `utils::http::http_client_builder()` 起步——Android 无 JVM，`rustls-platform-verifier` 会挂，该 helper 注入 webpki-roots 的 rustls config（`tls_backend_preconfigured`，注意它不设 ALPN，config 需自备 `alpn_protocols`）；wss 连接同理走 `connect_wss`（android 用 webpki roots 的 `Connector::Rustls`）。teloxide-core 必须保持 `default-features = false, features = ["rustls"]`（native-tls 链含 openssl-sys，android 编不过）。arboard/image 依赖按 `cfg(not(target_os = "android"))` 裁剪（arboard 上游 platform 模块显式排除 android，编译期即报错）。新增平台相关代码用 `cfg(unix)` 时先确认 bionic 是否支持（flock/setsid/UDS 都在；`/proc` 大部分可读）。
- **Prompt 分层不变量**: 系统提示只放机器级静态段（base prompt + 扩展 snippets + 工具命名空间），必须跨项目逐字节一致（provider 前缀缓存全机共享）；会话/项目级内容（`# Environment`、Project Rules(AGENTS.md)、Project Instruction、memory 指针、skills 索引）一律进 spawn 时固化的两条 marked user 消息（`session-env` / `session-skills`），resume 时 upsert 刷新。分层判据是「变化维度」不是「静态与否」——机器级内容挪进 user 消息反而损失跨项目缓存。
- **Env Vars**: should follow prefix `kernel::ENV_PREFIX`
- **Shell/子进程**: 「执行命令文本」的入口（shell 工具、cron shell job 等）一律经 `utils::shell::detect()` 选解释器（bash 优先；Windows Git Bash→pwsh→powershell→cmd；`YOMI_SHELL` 覆盖）；需要整体收尾的 spawn 一律走 `utils::process::spawn_in_new_tree`（unix setsid 进程组 / windows Job Object），收尾走 `terminate_tree`（unix SIGTERM → 宽限 3s、取消 1s → SIGKILL；windows Job 强杀）/ `terminate_tree_by_pid`。禁止在调用点自写 setsid、extern kill、taskkill。shell 状态零持久化（每条命令新进程，`cd` 仅命令内生效）；跨调用工作目录只由 `set_cwd` 工具改写（窄写会话设置袋 `settings.cwd`，DB 为唯一真源、每次现查），工具执行器每批解析一次有效 cwd 注入 `ToolExecCtx.working_dir`，shell 与文件工具共用这一锚点；set_cwd 是显式 opt-in 实验特性（`[features] set_cwd` 默认关、不跟随 all，未开启不注册工具、注入也不发生）。
- **Channel features**: 平台适配器按同名 cargo feature 裁剪（`feishu` / `telegram` / `weixin`，默认 `all-channels` 全开）；`PlatformConfig` 等 serde 类型不随 feature 门控，编译外平台在 `build_adapter` 报 Config 错误。内建 `web_search` 工具同理（feature `websearch`，默认开；`WEBSEARCH_TOOL_NAME` 不门控，权限解析对扩展提供的同名工具仍生效）
- **MCP feature**: 由 Cargo feature `mcp` 门控（默认开），server 只由 `<data_dir>/extensions/<目录名>/mcp.toml` 声明（目录即注册表、不查 `ext.lock`、跳 `.` 开头目录/非目录项/破损 symlink，不读全局 `<data_dir>/mcp.toml`）。全局 server 名：包内 1 台为目录名，多台为 `<目录名>-<短名>`；包级 `enabled=false` 折叠为各台 `disabled=true`；`${EXT_DIR}` 展开为插件目录绝对路径，相对 `cwd` 按插件目录解析。install/remove 成功后自动 reload（独立等锁 240s，超时未完成仍返回 `Ok` 并在报告可选字段 `mcp_reload_warning` 与 CLI stderr `Warning:` 提示 `yomi mcp reload`，install/remove 客户端超时 900s）；`yomi daemon reload` 在 `config.toml` reload 锁内校验通过后取 MCP `reload_lock`（均 30s）扫描 diff：`config.toml` 失败整次拒绝，单包坏 TOML 跳过该包（热更关闭其旧 server）并汇入全局 `config_error`（其余包照常 diff，CLI `mcp reload` 先打印再非零，`daemon reload` 仍 0），单台 `config_error` 只隔离该台（退出 0），等锁超时 RPC `Err` 不改内存（除 `config.toml` 锁排队超时不记外均记 `last_error`）。`mcp.toml` 装前预校验仅 install 走 `parse_manifest_for_install`，已装 `parse_manifest`/`read_installed` 不跑以免坏文件阻断 `remove`。仅支持 tools（stdio/Streamable HTTP），工具默认 `exposure="deferred"`。详见 `docs/MCP.md`。
- **Deferred tools 不变量**: 会话表 add-only，`level`/`exposure`/存活现读（撤回/停用按 `Hidden`）；激活只认非 `Internal` `_meta.tool_additions` 折叠（压缩折 sanitize 后输入，声明/搜索/闸同源）。`tool_search` 恒 `Direct`，延迟开启且未禁时注册或下轮自愈。`tool_blocklist`/`defer_tools` 策略与命名空间段随 `Agent` 实例固定（存活期内含 `/clear` 不变），老会话下次重建 `Agent` 时按最新配置重算，`btw`/preview 每次取最新。`tool_search` 单次排序：有未加载匹配且（最前未加载精确命中或无精确命中已加载）时取前 `limit` 写 `_meta`；否则有已加载匹配则列出（有精确命中已加载时只列精确命中项）提示直调、不写 `_meta`，都无匹配返回无匹配提示。见 `docs/MCP.md`。
- **`tool_support` 投影**: `models[].tool_support` 默认 `"auto"`（另有 `none`/`system_tools`/`additional_tools`/`tool_search`/`inline_tools`），只改 wire 投影不改声明集合。`auto` 仅在延迟开启（`defer_tools` 非空或有生效 `deferred` MCP server）时按 provider + endpoint host + `model_id` 白名单选增量模式，未开启延迟用顶层全量 `tools`。非加性收缩（历史 `_meta` 解锁名不在当前声明集）、模式与 provider 不符或空载荷（`system_tools`/`tool_search` 空增量、`inline_tools` 空基线、`additional_tools` 基线与增量皆空）首发前退顶层全量 `tools`（不发增量项或 `tool_removal`）；非顶层 HTTP 400 重发 2xx 才记进程内共享降级缓存（重启清空）。见 `docs/CONFIG.md`。

### gui
- using tauri with npm as pkg manager
- 扩展 `install_extension`/`remove_extension` 从当前 `KernelApi` 经 `dedicated_client()` 派生同 `addr`/token 的独立短连接调 RPC（不阻塞共享连接，兼容 `connect_remote`），前端不叠 JS `withTimeout`（后端预算 900s），并展示 `mcp_reload_warning`。
- **Design**: Follow [`crates/gui/DESIGN.md`](./crates/gui/DESIGN.md) for GUI visual language and interaction principles.
- **Colors**: 禁止硬编码 Tailwind 颜色值（如 `text-red-500`）和 `dark:` 前缀。一律使用语义化颜色，由 `app.css` 的 `@theme` 变量统一提供。可用语义色包括 `primary`, `secondary`, `destructive`, `success`, `warning`, `error`, `info`, `overlay`, `subtle`, `code-bg` 等。示例：`text-error`（light/dark 自动适配）、`bg-success/10`、`border-subtle`。

### tui
- **Unicode Handling**: must carefully handling of unicode width in TUI

## Docs

- Design: ./docs/design
- `docs/config-schema.json` 由代码生成，勿手改：改了 Config 结构后跑 `cargo run -p cli -- config schema > docs/config-schema.json`（drift 测试兜底）
