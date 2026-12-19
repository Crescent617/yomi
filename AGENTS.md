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
- **Env Vars**: should follow prefix `kernel::ENV_PREFIX`
- **Shell/子进程**: 「执行命令文本」的入口（shell 工具、cron shell job 等）一律经 `utils::shell::detect()` 选解释器（bash 优先；Windows Git Bash→pwsh→powershell→cmd；`YOMI_SHELL` 覆盖）；需要整体收尾的 spawn 一律走 `utils::process::spawn_in_new_tree`（unix setsid 进程组 / windows Job Object），收尾走 `terminate_tree`（unix SIGTERM → 宽限 3s、取消 1s → SIGKILL；windows Job 强杀）/ `terminate_tree_by_pid`。禁止在调用点自写 setsid、extern kill、taskkill。
- **Channel features**: 平台适配器按同名 cargo feature 裁剪（`feishu` / `telegram` / `weixin`，默认 `all-channels` 全开）；`PlatformConfig` 等 serde 类型不随 feature 门控，编译外平台在 `build_adapter` 报 Config 错误。内建 `web_search` 工具同理（feature `websearch`，默认开；`WEBSEARCH_TOOL_NAME` 不门控，权限解析对扩展提供的同名工具仍生效）
- **MCP feature**: MCP 客户端按 cargo feature `mcp` 裁剪（默认开，官方 `rmcp` 3.16，只用 stdio + Streamable HTTP）；`kernel::mcp` 与 `Kernel::mcp_manager()` 随 feature 门控，`wire::mcp` DTO 与 4 个 wire 方法（`mcp_list`/`mcp_test`/`mcp_reconnect`/`mcp_reload`）不门控，非 `mcp` 编译下 RPC 返回 `mcp feature disabled` 的 Config 错误（纯增量不升 wire 版本）。配置只读用户级 `<data_dir>/mcp.json`，不读项目级 `mcp.json`，不 watch 文件，改后走 `yomi mcp reload` diff 热更（未变 server 保留 PID）。stdio 子进程一律走 `spawn_in_new_tree`/`terminate_tree` 整树收尾，env 先 `env_clear` 再按白名单 + 配置 `env` 重建，stderr 尾部与错误文本中的 `env`/`headers` 值及 Bearer token 脱敏为 `***`。`tools/call` 发出后绝不自动重试（含 HTTP 404 session 过期；rmcp 关闭 `reinit_on_expired_session`），仅发起前发现断线重连一次。MCP 工具统一经 `McpTool: Tool` 进 `ToolRegistry` 走原 hooks/权限/按名批准/`tool_blocklist`/截断落盘/取消链，默认 `exposure = deferred`、`level = caution`（不因 `readOnlyHint` 降 `safe`）。`ToolCatalog` 动态源对会话 `ToolRegistry` 只增不替换（`sync_catalog_add_only`）；system prompt 的 `# Deferred tool namespaces` 段只取 `ToolCatalog::static_namespaces()`（纯 `mcp.json` 静态字段，禁止混入 `initialize` instructions 或连接状态，保证 prompt 不随连接先后变化）。
- **Deferred tools 激活与执行闸**: 激活的唯一事实源是 `tool_search` 的 `Role::Tool` 结果消息持久化的 `Message.metadata`（serde `_meta`）中的 `TOOL_ADDITIONS_META_KEY`（`"tool_additions"`，工具名 JSON 数组），与 `TOOL_ERROR_META_KEY` 共存；声明集 = `Direct ∪ (Deferred ∩ unlocked)` 且全程过 `tool_blocklist`（正则），`Hidden` 永不声明。**`assistant.tool_calls` 不计入激活**（否则同批或历史越权调用会自我解锁，并把未锚定 `_meta` 的工具漏进 provider 投影 `baseline` 导致顶层 `tools` 中途变化）。声明计算与 `execute_tools` 开头的执行闸共用当前 `message_buffer` 现场 fold（不跨轮缓存快照，避免动态注册/手动注册被旧快照误闸）；执行闸在 `run_pre_tool_use` 与权限检查之前拦截并落配对错误结果（`build_denied_result`）。`full_compact` 把压缩前 `unlocked` 写到 summary `_meta`（`attach_unlocks_to_message`），`micro_compact` 不动 `_meta`，rewind/`/clear` 随消息回退自然回退。`Agent::new` 与 `conductor::start_btw` 必须共用 `build_session_tools`（`tools/tool_search.rs`）组装 `ToolRegistry`、`ToolExposurePolicy`、静态 namespace 与 `ToolSearchTool` 注册，保证 `btw` 与主会话一致；`agent_shared.tool_catalogs` 在 `kernel/mod.rs` 把 `McpManager` 作为 catalog 注入（`Arc` 冻结前），主会话/子代理/`btw` 共享。
- **`tool_support` 线协议投影**: `models[].tool_support`（默认 `auto`）解析为 `ToolWireMode`（`TopLevel`/`SystemTools`/`AdditionalTools`/`ToolSearch`/`InlineTools`），显式模式与 provider 不匹配时退回 `TopLevel`。`plan_tool_projection`（`provider/tool_mode.rs`）保证 `baseline = tools − _meta 解锁集合`（按名排序）且 `baseline ∪ deltas == tools`、桶互不重叠；delta 锚定 `_meta` 首现下标，经 `is_flush_boundary` 顺延到连续 `tool` 段之后（跳过 `System`/`Internal` 向前看，绝不拆开 `assistant(tool_calls)` 与 `tool` 或连续 `tool` 段；Chat Completions 含图片 flush 顺序）。`SystemTools` 的增量消息严格只含 `{role, tools}`（无 `content`）；`AdditionalTools` 顶层恒省略 `tools`、基线在 `input[0]`；`ToolSearch` 顶层只放基线、增量为合成 `tool_search_call`/`tool_search_output`（确定性 `call_id`）；`InlineTools` 仅基线非空启用（否则当次 `TopLevel`），顶层为基线 + `__yomi_deferred_placeholder__`（`defer_loading: true`），beta 头 `inline-tools-2026-09-15` 合并为单个 `anthropic-beta` 头且 body 无 `betas`。非 `TopLevel` 遇 HTTP 400（不按关键字过滤）重建 `TopLevel` 重发一次并用 `ToolProjectionFallback` 按 `(endpoint, model_id, mode)` 缓存降级（与 reasoning 400 重试各自最多一次）。**HTTP 200 ≠ 模型遵循增量**（DeepSeek 等会忽略 `system.tools`），`auto` 只对白名单 host+模型开启，不为 DeepSeek/未知网关猜开 `system_tools`。

### gui
- using tauri with npm as pkg manager
- **Design**: Follow [`crates/gui/DESIGN.md`](./crates/gui/DESIGN.md) for GUI visual language and interaction principles.
- **Colors**: 禁止硬编码 Tailwind 颜色值（如 `text-red-500`）和 `dark:` 前缀。一律使用语义化颜色，由 `app.css` 的 `@theme` 变量统一提供。可用语义色包括 `primary`, `secondary`, `destructive`, `success`, `warning`, `error`, `info`, `overlay`, `subtle`, `code-bg` 等。示例：`text-error`（light/dark 自动适配）、`bg-success/10`、`border-subtle`。

### tui
- **Unicode Handling**: must carefully handling of unicode width in TUI

## Docs

- Design: ./docs/design
- `docs/config-schema.json` 由代码生成，勿手改：改了 Config 结构后跑 `cargo run -p cli -- config schema > docs/config-schema.json`（drift 测试兜底）
