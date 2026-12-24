use crate::agent::AgentInput;
use crate::comms::InputBus;
use crate::tools::helper::truncate::truncate_keep_edges;
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{KernelError, Result, SessionId, ToolOutput};
use crate::utils::id::gen_base56_id;

use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader,
};
use tokio::process::Command;
use tokio::time::timeout;

/// Regex to match ANSI escape sequences
static ANSI_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])").unwrap());

/// Strip ANSI escape sequences from text
#[inline]
fn strip_ansi(text: &str) -> Cow<'_, str> {
    ANSI_REGEX.replace_all(text, "")
}

/// 归一化命令输出：去 ANSI 转义，再折叠 `\r` 覆盖段（进度条只留最后
/// 一帧）。`git clone`/`curl` 一类每帧用 `\r` 回车重画而不换行，不折叠
/// 就会留下一条塞满重复文本的巨长行，把真正有用的输出挤掉。
fn clean_stream(text: &str) -> Cow<'_, str> {
    let stripped = strip_ansi(text);
    if !stripped.contains('\r') {
        return stripped;
    }
    let mut out = String::with_capacity(stripped.len());
    for (i, line) in stripped.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        // 行尾 `\r`（CRLF）先剥掉，否则「取最后一段」会得到空串。
        out.push_str(
            line.trim_end_matches('\r')
                .rsplit('\r')
                .next()
                .unwrap_or_default(),
        );
    }
    Cow::Owned(out)
}

pub const SHELL_TOOL_NAME: &str = "shell";

#[derive(Clone)]
pub struct ShellToolCtx {
    input_bus: Option<Arc<InputBus>>,
    background_tasks: Arc<crate::agent::BgTaskTracker>,
    data_dir: std::path::PathBuf,
}

impl ShellToolCtx {
    pub fn new(
        input_bus: Option<Arc<InputBus>>,
        background_tasks: Arc<crate::agent::BgTaskTracker>,
        data_dir: std::path::PathBuf,
    ) -> Self {
        Self {
            input_bus,
            background_tasks,
            data_dir,
        }
    }
}

#[derive(Clone)]
pub struct ShellTool {
    ctx: Option<ShellToolCtx>,
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellTool {
    pub fn new() -> Self {
        Self { ctx: None }
    }

    #[must_use]
    pub fn with_ctx(mut self, ctx: ShellToolCtx) -> Self {
        self.ctx = Some(ctx);
        self
    }

    fn gen_task_id() -> String {
        format!("sh-{}", gen_base56_id(12))
    }

    /// The daemon's data dir, when the tool was built with a context.
    fn data_dir(&self) -> Option<&std::path::Path> {
        self.ctx.as_ref().map(|c| c.data_dir.as_path())
    }

    fn log_path(task_id: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "{}{task_id}.log",
            crate::utils::spawn::SHELL_LOG_PREFIX
        ))
    }
}

/// 工具描述为平台无关文本：解释器种类与路径随机器变，由 base prompt 的
/// Environment 段（`prompt/mod.rs`）按会话告知模型，工具文档本身全平台
/// 一致（跨机器 prompt 缓存与快照稳定）。等待上限与默认寿命直接取自
/// 常量——文档与实现不留两份真值。
static DESC: LazyLock<String> = LazyLock::new(|| {
    format!(
        concat!(
            "Execute a shell command; use it only when genuinely needed — prefer read, edit, and grep for file work. Do not run dangerous operations (e.g. git push, rm -rf) unless the user asked. Commands run non-interactively (stdin closed, no terminal): sudo/password/ssh-confirmation prompts fail immediately.\n\n",
            "stdout and stderr are captured together; stderr lines are prefixed `[stderr] `. Set `background: true` only when you don't need the result now (servers, unknown-duration scripts). A synchronous call waits at most {}s, then detaches to the background — the result arrives later as a notification. ",
            "{}",
            " To stop a background shell, kill its whole process group: `kill -TERM -- -<pid>` (unix) or `taskkill /T /F /PID <pid>` (Windows) — a bare `kill <pid>` orphans children.",
            " Print `yomi://image/<path>` alone on a line to attach that image file to the result."
        ),
        FRONT_WAIT.as_secs(),
        crate::tools::ASYNC_LAUNCH_GUIDE,
    )
});

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &'static str {
        SHELL_TOOL_NAME
    }

    fn self_manages_truncation(&self) -> bool {
        true
    }

    fn desc(&self) -> &str {
        DESC.as_str()
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The shell command to execute"
                },
                "timeout": {
                    "type": "integer",
                    "description": format!(
                        "Maximum seconds the command may run before it is killed. Synchronous default {}s; background default: no limit.",
                        SYNC_DEFAULT_LIFETIME.as_secs(),
                    ),
                    "minimum": 1
                },
                "background": {
                    "type": "boolean",
                    "description": "Run command in background. When true, returns immediately with a shell id, pid, and output file path. Output will be sent via notification when complete.",
                    "default": false
                }
            },
            "required": ["command"]
        })
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let command = args["command"]
            .as_str()
            .ok_or_else(|| KernelError::tool("Missing 'command' argument"))?;
        let timeout_secs = args["timeout"]
            .as_u64()
            .and_then(|s| if s > 0 { Some(s) } else { None });
        let background = args["background"].as_bool().unwrap_or(false);

        tracing::debug!("Executing shell command");

        let opts = SpawnOpts::default();
        self.dispatch(
            command.to_string(),
            None,
            &opts,
            timeout_secs,
            background,
            &ctx,
        )
        .await
    }
}

/// 子进程 spawn 选项：`build_command` 的工具调用方上下文。
///
/// 单一正交字段：python 模式的 sdk 注入；`Default` 即「裸 default
/// 模式」，测试与 cron 等非工具调用路径用它。
#[derive(Default)]
pub(crate) struct SpawnOpts<'a> {
    /// python 模式：sdk 包父目录（`yomi` 包的上级），前置进 PYTHONPATH。
    pub python_sdk: Option<&'a std::path::Path>,
}

/// python 模式的平台解释器命令（`python3` 是 unix 事实标准；Windows
/// 官方安装只保证 `python` 在 PATH）。
#[cfg(windows)]
const fn python_bin() -> &'static str {
    "python"
}

/// python 模式的平台解释器命令。
#[cfg(not(windows))]
const fn python_bin() -> &'static str {
    "python3"
}

/// python 模式的源码落盘：OS 临时目录 + ulid 文件名（与 run log 同
/// 目录同风格，排查时按时间相邻）。调用方负责生命周期：同步路径
/// 结果到手即删；后台路径交给 OS 回收。
/// run_code snippet 头部预导入：编排脚本 90% 会写的标准库一次给到，
/// 免模型每次重写、免忘 import 的 NameError。只进 snippet 文件——不
/// 走 sitecustomize builtins，不泄漏到 yomi 子进程里的其它 python
/// 程序（MCP server / hook / cron 脚本）。重复 import 无害（sys.modules）。
const PYTHON_PRELUDE: &str =
    "import json, os, re, subprocess, sys, time\nfrom pathlib import Path\n\n";

/// run_code snippet 组装。python 要求 `from __future__ import ...` 在
/// 一切其他语句之前（前导注释/空行/单行 docstring 允许）——模型源码
/// 若带了，把它连同前导部分提到预导入前；认不出安全提法的（多行
/// docstring 在前、反斜杠续行）干脆不拼 prelude：脚本少了预导入但
/// 仍能跑，比 SyntaxError 白跑一次编排强。
fn assemble_snippet(source: &str) -> String {
    match hoist_future_imports(source) {
        FutureHoist::Hoisted { head, rest } => format!("{head}\n{PYTHON_PRELUDE}{rest}"),
        FutureHoist::NoFuture => format!("{PYTHON_PRELUDE}{source}"),
        FutureHoist::Unsafe => source.to_string(),
    }
}

enum FutureHoist {
    /// future 行及其前导部分提到最前，其余源码为 rest。
    Hoisted { head: String, rest: String },
    /// 没有 future import，prelude 直接前置。
    NoFuture,
    /// 有 future import 但无法安全提取：放弃 prelude。
    Unsafe,
}

fn hoist_future_imports(source: &str) -> FutureHoist {
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;

    // 前导空行/注释/单行 docstring 允许先于 future import。
    while i < lines.len() {
        let t = lines[i].trim();
        if t.is_empty() || t.starts_with('#') {
            i += 1;
            continue;
        }
        let single_doc = ["\"\"\"", "'''"]
            .iter()
            .any(|q| t.starts_with(q) && t.len() > q.len() * 2 && t[q.len()..].contains(q));
        if single_doc {
            i += 1;
            continue;
        }
        break;
    }
    // 多行 docstring 开路：提取会把它拆到 future 之后，放弃。
    if i < lines.len() {
        let t = lines[i].trim();
        if t.starts_with("\"\"\"") || t.starts_with("'''") {
            return FutureHoist::Unsafe;
        }
    }

    // 收集连续的 future import 行（含圆括号多行形式；反斜杠续行放弃）。
    let start = i;
    let mut paren: i32 = 0;
    let mut started = false;
    while i < lines.len() {
        let t = lines[i].trim();
        if !started {
            let Some(after) = t.strip_prefix("from __future__ import") else {
                break;
            };
            started = true;
            paren = after.matches('(').count() as i32 - after.matches(')').count() as i32;
            if t.ends_with('\\') {
                return FutureHoist::Unsafe;
            }
            i += 1;
        } else {
            // 圆括号续行。
            paren += lines[i].matches('(').count() as i32;
            paren -= lines[i].matches(')').count() as i32;
            i += 1;
        }
        if paren <= 0 {
            break;
        }
    }
    if !started {
        return FutureHoist::NoFuture;
    }
    // 用字节偏移切片而非 lines().join()：保留原始换行（含结尾）。
    let split_at = lines[..i].iter().map(|l| l.len() + 1).sum::<usize>();
    FutureHoist::Hoisted {
        head: source[..split_at].trim_end_matches('\n').to_string(),
        rest: source[split_at..].to_string(),
    }
}

fn write_python_snippet(source: &str) -> Result<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!("yomi_snippet_{}.py", ulid::Ulid::new()));
    std::fs::write(&path, assemble_snippet(source)).map_err(|e| {
        KernelError::tool(format!(
            "cannot write python snippet {}: {e}",
            path.display()
        ))
    })?;
    Ok(path)
}

/// sdk 包（`from yomi import tools`）的惰性物化：源码打进 binary
///（`crates/kernel/sdk/`，可审查、随版本走），首次 python 模式调用
/// 时落到 `<data_dir>/lib/yomi-sdk/yomi/__init__.py`（tmp + 原子 rename），
/// 返回包父目录（PYTHONPATH 前置项）。内容一致跳过重写：文件小
///（~4KB）但调用可能并发，「升级 daemon 即升级 sdk」的无缓存语义
/// 由版本变化时必重写保住，稳态零 IO 且竞态窗口最小。
fn ensure_python_sdk(data_dir: &std::path::Path) -> Result<std::path::PathBuf> {
    /// (相对 sdk 根的文件, 内嵌源码)。两处都打进 binary：sitecustomize
    /// 是零 import 直用 `tools.xxx` 的注入钩子（PYTHONPATH 上 site 阶段
    /// 自动执行），yomi/__init__.py 是 sdk 本体；显式
    /// `from yomi import tools` 与裸 `tools.xxx` 等价。
    const FILES: &[(&str, &str)] = &[
        (
            "sitecustomize.py",
            include_str!("../../sdk/sitecustomize.py"),
        ),
        (
            "yomi/__init__.py",
            include_str!("../../sdk/yomi/__init__.py"),
        ),
    ];
    let root = data_dir.join("lib").join("yomi-sdk");
    for (rel, content) in FILES {
        let target = root.join(rel);
        // 内容一致跳过重写：稳态零 IO，也把「另一进程正 import 时被
        // rename 覆盖」的竞态窗口（Windows 会因此失败）收敛到升级后
        // 首调。读失败按不一致处理，走重写路径自愈。
        if let Ok(existing) = std::fs::read_to_string(&target) {
            if existing == *content {
                continue;
            }
        }
        let parent = target.parent().expect("rel path has parent");
        std::fs::create_dir_all(parent).map_err(|e| {
            KernelError::tool(format!("cannot create sdk dir {}: {e}", parent.display()))
        })?;
        let tmp = parent.join(format!(
            "{}.{}.tmp",
            target
                .file_name()
                .expect("rel path has name")
                .to_string_lossy(),
            ulid::Ulid::new()
        ));
        std::fs::write(&tmp, content)
            .map_err(|e| KernelError::tool(format!("cannot write sdk: {e}")))?;
        std::fs::rename(&tmp, &target)
            .map_err(|e| KernelError::tool(format!("cannot install sdk: {e}")))?;
    }
    Ok(root)
}

impl<'a> SpawnOpts<'a> {
    /// python 模式：sdk 注入置位、无嵌套链的构造助手。
    fn python(sdk_dir: &'a std::path::Path) -> Self {
        Self {
            python_sdk: Some(sdk_dir),
        }
    }
}

/// `exec_sync`/`exec_async` 共享的运行上下文（`exec` 组装一次）——把散参数
/// 收拢成单一来源，两个入口各自只剩 (command, ctx)。
struct ShellRunCtx<'a> {
    working_dir: &'a std::path::Path,
    session_id: &'a str,
    timeout_secs: Option<u64>,
    cancel_token: Option<tokio_util::sync::CancellationToken>,
    max_tool_output_length: usize,
    opts: &'a SpawnOpts<'a>,
}

impl ShellTool {
    /// Build the base `Command` for shell execution, hardened for
    /// non-interactive use:
    ///
    /// - 解释器由 `utils::shell::detect()` 统一选择（bash 优先，Windows
    ///   Git Bash → pwsh → powershell → cmd），命令文本经
    ///   `wrap_command` 注入 UTF-8 输出前缀；
    /// - stdin is null, so reads get immediate EOF;
    /// - env vars disable the remaining interactive prompters (git, ssh);
    /// - yomi 标准环境变量（`YOMI_SESSION_ID` / `YOMI_DATA_DIR`，见
    ///   [`crate::utils::env::inject_child_env`]）让脚本回连 yomi。
    ///
    /// 进程树（unix setsid / windows Job Object，让子进程没有控制终端、
    /// 超时能连后裔一起收）由 `utils::process::spawn_in_new_tree` 在
    /// spawn 时统一建立，本函数不管。
    fn build_command(
        command: &str,
        working_dir: &std::path::Path,
        session_id: &str,
        data_dir: Option<&std::path::Path>,
        opts: &SpawnOpts<'_>,
    ) -> Command {
        Self::build_command_with_shell(
            crate::utils::shell::detect(),
            command,
            working_dir,
            session_id,
            data_dir,
            opts,
        )
    }

    /// 用指定的 shell 构造命令（`build_command` 的探测解耦版：Windows
    /// 实机测试需要逐档 shell 验证，而 `detect()` 是进程级缓存）。
    fn build_command_with_shell(
        shell: &crate::utils::shell::AgentShell,
        command: &str,
        working_dir: &std::path::Path,
        session_id: &str,
        data_dir: Option<&std::path::Path>,
        opts: &SpawnOpts<'_>,
    ) -> Command {
        let wrapped = shell.wrap_command(command);
        let mut cmd = Command::new(&shell.path);
        cmd.args(shell.leading_args());
        Self::append_wrapped(&mut cmd, shell.kind, &wrapped);
        cmd.current_dir(working_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_PAGER", "cat")
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("PAGER", "cat")
            .env("EDITOR", "true")
            .kill_on_drop(true);
        crate::utils::env::inject_child_env(&mut cmd, data_dir, Some(session_id));
        // python 模式的 sdk 注入：PYTHONPATH 前置 sdk 包父目录（保留继承值）。
        // join_paths 处理平台分隔符（unix `:` / windows `;`）与转义——
        // 硬编码 `:` 会让 Windows 上整个串变成非法条目、sdk 静默失效。
        if let Some(sdk_dir) = opts.python_sdk {
            let mut paths = vec![sdk_dir.to_path_buf()];
            if let Some(existing) = std::env::var_os("PYTHONPATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(merged) = std::env::join_paths(paths) {
                cmd.env("PYTHONPATH", merged);
            } else {
                // 跑了但没注入比直接报错更难查（脚本在 tools.xxx 处吃
                // NameError），warn 里带路径详情定位继承值问题。
                tracing::warn!(
                    sdk_dir = %sdk_dir.display(),
                    "PYTHONPATH join failed (check inherited value for the platform separator); sdk injection skipped"
                );
            }
        }

        // BatchMode makes ssh fail instead of prompting (host-key confirm,
        // passphrase). Only set when the user hasn't configured their own,
        // since GIT_SSH_COMMAND may carry functional settings (key, port).
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            cmd.env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes");
        }

        cmd
    }

    /// 追加包装后的命令串。Windows 上 cmd 的 `/C` 串须 `raw_arg`
    /// 直传：std 的 argv 转义把内嵌 `"` 变成 `\"`，而 cmd 只做首尾
    /// 引号剥离、不认该转义（`echo "a b"` 会残留反斜杠、带引号的
    /// 程序路径启动失败）。pwsh/powershell 按 CommandLineToArgvW
    /// 规则解析 argv，std 转义能被正确还原，保持 `.arg`。
    #[cfg(windows)]
    fn append_wrapped(cmd: &mut Command, kind: crate::utils::shell::ShellKind, wrapped: &str) {
        use std::os::windows::process::CommandExt;
        match kind {
            crate::utils::shell::ShellKind::Cmd => {
                cmd.as_std_mut().raw_arg(wrapped);
            }
            _ => {
                cmd.arg(wrapped);
            }
        }
    }

    #[cfg(not(windows))]
    fn append_wrapped(cmd: &mut Command, _kind: crate::utils::shell::ShellKind, wrapped: &str) {
        cmd.arg(wrapped);
    }

    /// 拉起命令并开始记录。sync 与 background 共用同一条管线：进程独立
    /// 进程组、输出逐行落 temp 日志，区别只在调用方等不等它。
    ///
    /// 日志文件是输出回传的唯一载体，先在启动命令**之前**建好：temp 不可
    /// 写就直接报错，而不是让命令跑完却拿不到任何输出。
    async fn start_run(
        command: &str,
        working_dir: &std::path::Path,
        session_id: &str,
        data_dir: Option<&std::path::Path>,
        lifetime_secs: Option<u64>,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
        opts: &SpawnOpts<'_>,
    ) -> Result<ShellRun> {
        let task_id = Self::gen_task_id();
        let output_path = Self::log_path(&task_id);
        let log = crate::utils::spawn::open_log_file(&output_path)
            .await
            .map_err(|error| {
                KernelError::tool(format!(
                    "Cannot create run log {}: {error}",
                    output_path.display()
                ))
            })?;

        let mut cmd = Self::build_command(command, working_dir, session_id, data_dir, opts);
        let (child, tree) = crate::utils::process::spawn_in_new_tree(&mut cmd)?;
        let pid = child.id().unwrap_or(0);
        let done = tokio::spawn(wait_for_child(
            child,
            tree,
            lifetime_secs,
            log,
            cancel_token,
        ));
        Ok(ShellRun {
            task_id,
            pid,
            output_path,
            done,
        })
    }

    /// sync 的收尾：取日志正文（有界），按输出预算截断，附结局行。超时
    /// 与取消不再丢弃已产生的输出——进程死了，日志还在。
    async fn finish_sync(
        working_dir: &std::path::Path,
        output_path: &std::path::Path,
        joined: std::result::Result<Result<RunOutcome>, tokio::task::JoinError>,
        max_tool_output_length: usize,
    ) -> Result<ToolOutput> {
        let outcome = match joined {
            Ok(inner) => inner?,
            Err(e) => return Err(KernelError::tool(format!("Process error: {e}"))),
        };
        let footer = format!("\n\n---\n[{}]", outcome.headline());

        // 日志读不出来（被外部删、读失败）：如实说明，并按错误上报——输出
        // 丢了的结果不能报成「一切正常、只是没有输出」。
        let Some((body, cut, images)) =
            read_run_output(output_path, working_dir, max_tool_output_length).await
        else {
            let text = format!("{footer}\nOutput unavailable: run log is unreadable.");
            return Ok(with_images(text, Vec::new(), true));
        };

        let log_note = format!("\nLog file: {}", output_path.display());
        let budget = max_tool_output_length.saturating_sub(footer.len());
        let mut content = format_stream(&body, budget);
        let text = if cut || content.len() < body.len() {
            // 提示行也占预算：确定要截断后按剩下的空间重排一次。
            content = format_stream(&body, budget.saturating_sub(log_note.len()));
            format!("{content}{footer}{log_note}")
        } else {
            // 未截断时日志没有留存价值，且可能含敏感输出。
            let _ = tokio::fs::remove_file(output_path).await;
            format!("{content}{footer}")
        };
        Ok(with_images(text, images, outcome.is_error()))
    }

    /// 后台收尾：把结果（含 `yomi://image/` 图片）作为 Steer 送回会话。
    async fn publish_run_result(
        input_bus: Arc<InputBus>,
        session_id: SessionId,
        run: ShellRun,
        working_dir: std::path::PathBuf,
        max_tool_output_length: usize,
        tracker_guard: crate::agent::BgTaskGuard,
    ) {
        let ShellRun {
            task_id,
            output_path,
            done,
            ..
        } = run;
        let flat: std::result::Result<RunOutcome, String> = match done.await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(format!("shell join failed: {e}")),
        };
        let (output, cut, images) =
            match read_run_output(&output_path, &working_dir, max_tool_output_length).await {
                Some((body, cut, images)) => (body, cut, images),
                // 读不出来时按「有用例外的」处理：留着文件，别把仅存的线索删了。
                None => (
                    "Output unavailable: run log is unreadable.".to_string(),
                    true,
                    Vec::new(),
                ),
            };
        let (text, keep_log) =
            format_background_result(flat, &output_path, &output, max_tool_output_length);
        let text = crate::tools::format_shell_message(&task_id, text);
        let mut contents = vec![crate::types::ContentBlock::Text { text }];
        contents.extend(image_blocks_to_content(images));

        // 与 sync 同一口径：结果没被截断就不留日志（可能含敏感输出）。
        // 「没截断」按最终渲染判断——正文读全了但排版放不下时日志还得留。
        // 停机时保留日志供中断说明里的 log= 查证。
        if !tracker_guard.is_shutting_down() && !cut && !keep_log {
            let _ = tokio::fs::remove_file(&output_path).await;
        }

        drop(tracker_guard);
        if let Err(error) = input_bus.publish(session_id.clone(), AgentInput::steer(contents)) {
            tracing::warn!(
                session = %session_id.0,
                task = %task_id,
                error = %error,
                "failed to publish shell result"
            );
        }
    }

    /// python 编排入口（run_code 工具）：`source` 是 python 源码，
    /// 落临时文件后交给平台 python 解释器跑——sync/background/日志/
    /// 截断整条管线与 shell 共用（`dispatch`），只是命令行变成
    /// `python3 <file>`（临时文件优于 `-c`：免引号转义与平台差异）。
    pub(crate) async fn exec_python(
        &self,
        source: &str,
        timeout_secs: Option<u64>,
        background: bool,
        ctx: &ToolExecCtx<'_>,
    ) -> Result<ToolOutput> {
        let sdk_dir = ensure_python_sdk(
            self.data_dir()
                .ok_or_else(|| KernelError::tool("run_code needs a data dir (kernel context)"))?,
        )?;
        let opts = SpawnOpts::python(sdk_dir.as_path());
        let snippet = write_python_snippet(source)?;
        // 路径加引号：temp 目录含空格时（Windows 用户目录常见）裸拼接必挂
        // ——snippet 方案初衷就是免引号问题。
        let command = format!("{} \"{}\"", python_bin(), snippet.display());
        tracing::debug!(snippet = %snippet.display(), "python mode");
        self.dispatch(command, Some(snippet), &opts, timeout_secs, background, ctx)
            .await
    }

    /// exec 与 exec_python 共用的执行尾段：ShellRunCtx 组装 +
    /// sync/background 分派 + snippet 生命周期。
    async fn dispatch(
        &self,
        command: String,
        snippet: Option<std::path::PathBuf>,
        opts: &SpawnOpts<'_>,
        timeout_secs: Option<u64>,
        background: bool,
        ctx: &ToolExecCtx<'_>,
    ) -> Result<ToolOutput> {
        let rc = ShellRunCtx {
            working_dir: &ctx.working_dir,
            session_id: &ctx.session_id,
            timeout_secs,
            cancel_token: ctx.cancel_token.clone(),
            max_tool_output_length: ctx.max_tool_output_length,
            opts,
        };
        if background {
            // 后台模式：snippet 文件生命周期交给 OS 临时目录回收（进程
            // 组可能跑到调用方早已离场，这里不追着删）。但拉起失败
            // （无 input_bus、log 建不了、spawn 失败）时进程根本没起，
            // 删掉——与同步分支「失败也清理」同口径。
            let out = self.exec_async(&command, &rc).await;
            if out.is_err() {
                if let Some(path) = &snippet {
                    if let Err(e) = std::fs::remove_file(path) {
                        tracing::debug!(path = %path.display(), "snippet cleanup: {e}");
                    }
                }
            }
            out
        } else {
            let out = self.exec_sync(&command, &rc).await;
            // 同步路径：结果到手，snippet 使命完成。解释器启动时已
            // 打开文件描述符，此刻删除无竞态。
            if let Some(path) = snippet {
                if let Err(e) = std::fs::remove_file(&path) {
                    tracing::debug!(path = %path.display(), "snippet cleanup: {e}");
                }
            }
            out
        }
    }

    /// Execute command synchronously: wait in the foreground, and detach to
    /// the background if it outlives [`FRONT_WAIT`].
    async fn exec_sync(&self, command: &str, rc: &ShellRunCtx<'_>) -> Result<ToolOutput> {
        let ShellRunCtx {
            working_dir,
            session_id,
            timeout_secs,
            cancel_token,
            max_tool_output_length,
            opts,
        } = rc;
        let timeout_secs = *timeout_secs;
        let max_tool_output_length = *max_tool_output_length;
        let cancel_token = cancel_token.clone();
        let lifetime = timeout_secs.unwrap_or(SYNC_DEFAULT_LIFETIME.as_secs());
        let run = Self::start_run(
            command,
            working_dir,
            session_id,
            self.data_dir(),
            Some(lifetime),
            cancel_token,
            opts,
        )
        .await?;
        let ShellRun {
            task_id,
            pid,
            output_path,
            mut done,
        } = run;

        // 有通知通道、且寿命长于前台等待，才有可交接的余量。subagent 也有
        // 自己的 InputBus：结果以「新一轮 turn」的形式到达，再由 conductor
        // 转运给 parent（与 `background: true` 同一套路径）。
        let handoff = self
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.input_bus.clone())
            .filter(|_| lifetime > FRONT_WAIT.as_secs());
        let Some(input_bus) = handoff else {
            let joined = done.await;
            return Self::finish_sync(working_dir, &output_path, joined, max_tool_output_length)
                .await;
        };

        match timeout(FRONT_WAIT, &mut done).await {
            Ok(joined) => {
                Self::finish_sync(working_dir, &output_path, joined, max_tool_output_length).await
            }
            Err(_) => {
                // 还在跑：交接给后台跟踪，结果以 Steer 通知送回。进程与
                // 日志都还在，输出不丢；调用方立刻拿到 task 信息。
                let ctx = self
                    .ctx
                    .as_ref()
                    .ok_or_else(|| KernelError::tool("Shell tool context missing"))?;
                tracing::info!(task = %task_id, pid, "shell command detached after front wait");
                // 附上最后一段输出：模型据此判断是「构建到 80%，继续等」
                // 还是「卡住了，停掉」。
                let tail = read_log_tail(&output_path, DETACH_TAIL_BYTES).await;
                let text = detach_notice(
                    &task_id,
                    pid,
                    &output_path,
                    tail.as_deref(),
                    max_tool_output_length,
                );
                Self::hand_off(
                    ctx,
                    input_bus,
                    session_id,
                    command,
                    ShellRun {
                        task_id,
                        pid,
                        output_path,
                        done,
                    },
                    working_dir,
                    max_tool_output_length,
                );
                Ok(ToolOutput::text(text))
            }
        }
    }

    /// Execute command in background and send its completion as a steer message.
    async fn exec_async(&self, command: &str, rc: &ShellRunCtx<'_>) -> Result<ToolOutput> {
        let ShellRunCtx {
            working_dir,
            session_id,
            timeout_secs,
            cancel_token,
            max_tool_output_length,
            opts,
        } = rc;
        let timeout_secs = *timeout_secs;
        let max_tool_output_length = *max_tool_output_length;
        let cancel_token = cancel_token.clone();
        // 后台模式靠 Steer 投递结果：没有 InputBus 的调用方（嵌入式、
        // 测试）无处投递，只能用同步路径。
        let ctx = self
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.input_bus.clone().map(|bus| (ctx, bus)))
            .ok_or_else(|| KernelError::tool("Background mode not supported here"))?;
        let (ctx, input_bus) = ctx;

        let run = Self::start_run(
            command,
            working_dir,
            session_id,
            Some(&ctx.data_dir),
            timeout_secs,
            cancel_token,
            opts,
        )
        .await?;
        let text = format!(
            "Background shell {} started (PID: {}).\nOutput file: {}\n{}\nYou will be notified when it completes.",
            run.task_id,
            run.pid,
            run.output_path.display(),
            crate::tools::ASYNC_LAUNCH_GUIDE
        );
        Self::hand_off(
            ctx,
            input_bus,
            session_id,
            command,
            run,
            working_dir,
            max_tool_output_length,
        );
        Ok(ToolOutput::text(text))
    }

    /// 交给后台：登记 tracker（决定会话删除/daemon 停机时收谁），完成
    /// 后把结果作为 Steer 投递。`background: true` 与 sync 转后台共用
    /// 这一条尾段。
    fn hand_off(
        ctx: &ShellToolCtx,
        input_bus: Arc<InputBus>,
        session_id: &str,
        command: &str,
        run: ShellRun,
        working_dir: &std::path::Path,
        max_tool_output_length: usize,
    ) {
        let guard = ctx
            .background_tasks
            .start_shell(crate::agent::BackgroundShellTask {
                task_id: run.task_id.clone(),
                session_id: SessionId::from(session_id.to_string()),
                pid: run.pid,
                command: command.to_string(),
                output_path: run.output_path.to_string_lossy().to_string(),
                started_at: chrono::Utc::now(),
            });
        tokio::spawn(Self::publish_run_result(
            input_bus,
            SessionId::from(session_id.to_string()),
            run,
            working_dir.to_path_buf(),
            max_tool_output_length,
            guard,
        ));
    }
}

/// 前台等待上限：sync 调用最多阻塞这么久，之后转后台继续跑，结果以
/// Steer 通知送回。与命令寿命（`timeout`）是两件事。
const FRONT_WAIT: Duration = Duration::from_mins(5);

/// sync 未显式给 `timeout` 时的寿命上限。失控命令总要有个回收点——没有
/// 它，一条死循环会一直活到会话删除或 daemon 停机。
pub(crate) const SYNC_DEFAULT_LIFETIME: Duration = Duration::from_hours(1);
/// 一次已经拉起并开始记录的运行：进程、日志与完成句柄。sync 与
/// background 共用同一条管线，区别只在调用方等不等它。
///
/// 调用方的 future 被丢弃（工具批被 abort）时 `done` 随之 drop，但任务照
/// 跑：命令继续写日志，收尾靠取消 token 或寿命上限；没有人读它，日志就
/// 留到 sweep。
struct ShellRun {
    task_id: String,
    pid: u32,
    output_path: std::path::PathBuf,
    done: tokio::task::JoinHandle<Result<RunOutcome>>,
}

/// marker 收集到的图片块 → Steer 用的内容块（与工具结果同一种图片
/// 表示，见 `tools::executor` 的同名转换）。
fn image_blocks_to_content(
    images: Vec<crate::types::ToolOutputBlock>,
) -> Vec<crate::types::ContentBlock> {
    images
        .into_iter()
        .filter_map(|block| match block {
            crate::types::ToolOutputBlock::Image { url, .. } => {
                Some(crate::types::ContentBlock::ImageUrl {
                    image_url: crate::types::ImageUrl { url, detail: None },
                })
            }
            crate::types::ToolOutputBlock::Text { .. } => None,
        })
        .collect()
}

/// 后台结果的文案。第二项表示日志文件要保留：正文按预算放得下时不留
/// 日志文件，文案里也就不给路径（文件随后就删）。
fn format_background_result(
    result: std::result::Result<RunOutcome, String>,
    output_path: &std::path::Path,
    output: &str,
    max_output_length: usize,
) -> (String, bool) {
    let status = match result {
        Ok(outcome) => outcome.headline(),
        Err(error) => format!("failed: {error}"),
    };

    let output = output.trim();
    if output.is_empty() {
        return (format!("[{status}]\n[No output]"), false);
    }

    // 先按带日志路径的表头排版：放不下才需要保留日志。
    let prefix = format!(
        "[{status}] · Log file: {}\n[output]\n",
        output_path.display()
    );
    let body = format_stream(output, max_output_length.saturating_sub(prefix.len()));
    if body.len() < output.len() {
        return (format!("{prefix}{body}"), true);
    }
    (format!("[{status}]\n[output]\n{body}"), false)
}

/// 拼工具结果：正文一块，图片块跟在后面。
fn with_images(
    text: String,
    images: Vec<crate::types::ToolOutputBlock>,
    is_error: bool,
) -> ToolOutput {
    let mut contents = vec![crate::types::ToolOutputBlock::Text { text }];
    contents.extend(images);
    ToolOutput {
        contents,
        is_error,
        metadata: None,
    }
}

/// 收尾公共段：读日志（有界）并提取 `yomi://image/` 图片。`None` 表示
/// 日志不可读（temp 不可写或被外部删掉）——调用方要如实说明，不能把它
/// 当成「命令没有输出」。
async fn read_run_output(
    output_path: &std::path::Path,
    working_dir: &std::path::Path,
    budget: usize,
) -> Option<(String, bool, Vec<crate::types::ToolOutputBlock>)> {
    let (body, cut) = read_log_body(output_path, budget).await?;
    let collected = crate::utils::image_marker::collect_image_markers(&body, working_dir).await;
    let mut images = collected.images;
    if cut {
        // 正文只剩头尾：中间段的 marker 行扫不到，单独扫一遍全文件补上。
        // 去重用 marker 行原文——同一张图被打印多次不该挤掉别的图。
        let seen: std::collections::HashSet<String> = body
            .lines()
            .filter(|line| line.starts_with(crate::utils::image_marker::IMAGE_MARKER_PREFIX))
            .map(str::to_string)
            .collect();
        images.extend(markers_from_log(output_path, working_dir, &seen).await);
        images.truncate(crate::utils::image_marker::MAX_IMAGES_PER_RESULT);
    }
    Some((collected.text, cut, images))
}

/// 流式扫日志补收集 marker 行（只读前缀匹配的行，内存有界）。`seen` 是
/// 已从正文收下的 marker 行原文，同一条不再重复加载。
async fn markers_from_log(
    output_path: &std::path::Path,
    working_dir: &std::path::Path,
    seen: &std::collections::HashSet<String>,
) -> Vec<crate::types::ToolOutputBlock> {
    let Ok(file) = tokio::fs::File::open(output_path).await else {
        return Vec::new();
    };
    let prefix = crate::utils::image_marker::IMAGE_MARKER_PREFIX;
    let limit = crate::utils::image_marker::MAX_IMAGES_PER_RESULT;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut text = String::new();
    let mut found = 0usize;
    let mut loaded: std::collections::HashSet<String> = std::collections::HashSet::new();
    while found < limit {
        let len = match read_segment(&mut reader, &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(len) => len,
        };
        // 顶到上限又没有换行的碎片是巨行的中段，不可能是完整的 marker 行。
        if len == MAX_SEGMENT_BYTES && !buf.ends_with(b"\n") {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches('\n');
        if !line.starts_with(prefix) || seen.contains(line) || !loaded.insert(line.to_string()) {
            continue;
        }
        found += 1;
        text.push_str(line);
        text.push('\n');
    }
    if text.is_empty() {
        return Vec::new();
    }
    crate::utils::image_marker::collect_image_markers(&text, working_dir)
        .await
        .images
}

/// 读日志正文，最多取 `budget` 字节（头尾各半）：日志可能是几百 MB 的
/// 构建输出，整份读进内存会打爆 daemon。返回 (正文, 是否截断)；文件
/// 读不出来是 `None`。
async fn read_log_body(path: &std::path::Path, budget: usize) -> Option<(String, bool)> {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!("failed to open shell log {}: {error}", path.display());
            return None;
        }
    };
    let len = match file.metadata().await {
        Ok(meta) => meta.len() as usize,
        Err(_) => 0,
    };
    if len <= budget {
        let mut buf = Vec::with_capacity(len);
        if let Err(error) = file.read_to_end(&mut buf).await {
            tracing::warn!("failed to read shell log {}: {error}", path.display());
            return None;
        }
        return Some((String::from_utf8_lossy(&buf).to_string(), false));
    }

    // 超大：头尾各取一半（头是启动信息，尾是错误行），中间用标记代替。
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;
    let head = read_exact_prefix(&mut file, head_budget).await;
    let tail = if file
        .seek(std::io::SeekFrom::End(-(tail_budget as i64)))
        .await
        .is_ok()
    {
        read_exact_prefix(&mut file, tail_budget).await
    } else {
        String::new()
    };
    Some((format!("{head}\n... [truncated] ...\n{tail}"), true))
}

/// detach 时回给模型的进展上限。够看清「跑到哪一步」，又不挤占结果预算。
const DETACH_TAIL_BYTES: usize = 2 * 1024;

/// detach 的返回文案：任务信息 + 日志尾部。尾部只是「还在跑、大概跑到
/// 哪」，不替代最终结果。
fn detach_notice(
    task_id: &str,
    pid: u32,
    output_path: &std::path::Path,
    tail: Option<&str>,
    max_tool_output_length: usize,
) -> String {
    let head = format!(
        "Background shell {task_id} still running after {}s — detached to background (PID: {pid}).\nOutput file: {}\n{}\nThe result will be sent as a notification when it finishes.",
        FRONT_WAIT.as_secs(),
        output_path.display(),
        crate::tools::ASYNC_LAUNCH_GUIDE
    );
    let Some(tail) = tail.filter(|tail| !tail.trim().is_empty()) else {
        return head;
    };
    // 分隔行也算在预算里：整条 notice 不该超过调用方给的输出上限。
    const SEP: &str = "\n\n--- last output (may be incomplete) ---\n";
    let budget = max_tool_output_length.saturating_sub(head.len() + SEP.len());
    if budget == 0 {
        return head;
    }
    format!("{head}{SEP}{}", format_stream(tail, budget))
}

/// 读日志末尾最多 `max_bytes` 字节（从中间切进去时丢掉被截断的首行）。
async fn read_log_tail(path: &std::path::Path, max_bytes: usize) -> Option<String> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start as u64))
            .await
            .ok()?;
    }
    let text = read_exact_prefix(&mut file, len - start).await;
    if start == 0 {
        return Some(text);
    }
    // 首行多半是从半截开始的，丢掉；只剩半行时不如不给。
    let text = match text.find('\n') {
        Some(index) => text[index + 1..].to_string(),
        None => String::new(),
    };
    (!text.is_empty()).then_some(text)
}

/// 顺序读最多 `limit` 字节（短读即返回实际读到的量，不留 NUL 空洞）。
async fn read_exact_prefix(file: &mut tokio::fs::File, limit: usize) -> String {
    let mut buf = vec![0u8; limit];
    let mut filled = 0;
    while filled < limit {
        match file.read(&mut buf[filled..]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
    }
    String::from_utf8_lossy(&buf[..filled]).to_string()
}

/// 单段文本的上限。`read_until(b'\n')` 碰到不换行的巨行（`base64 -w0`、
/// 只靠 `\r` 刷新的进度条、`printf 'a%.0s' {1..1e9}`）会把整行读进内存，
/// 再经 `from_utf8_lossy` + `clean_stream` 复制两三份——一条命令就能把
/// daemon 撑爆。按上限切段，长行切成若干段顺序发出，正文顺序不变。
const MAX_SEGMENT_BYTES: usize = 8 * 1024;

/// 把字节流整理成可读文本，跨段保留状态：半个多字节字符、未成行的尾巴
/// 都留到下一段再处理。成行后交给 [`clean_stream`]（去 ANSI、只留最后
/// 一个 `\r` 帧）。
///
/// 不保留状态的版本会把 8 KiB 边界当行尾：进度条每段吐半帧再首尾相接，
/// 多字节字符被切成替换字符，颜色转义被拦腰截断。
struct StreamCleaner {
    /// 还没凑齐的多字节字符（< 4 字节）。
    utf8_tail: Vec<u8>,
    /// 当前未成行的文本（已解码）。
    line: String,
}

impl StreamCleaner {
    fn new() -> Self {
        Self {
            utf8_tail: Vec::new(),
            line: String::new(),
        }
    }

    /// 收一段字节，返回此刻可以发出的文本（可能为空）。
    fn push(&mut self, bytes: &[u8]) -> String {
        let decoded = self.decode(bytes);
        self.line.push_str(&decoded);
        self.drain_lines()
    }

    /// 流结束：残留的半行不再等换行，直接交出去。
    fn finish(&mut self) -> String {
        if !self.utf8_tail.is_empty() {
            let tail = std::mem::take(&mut self.utf8_tail);
            let text = String::from_utf8_lossy(&tail).into_owned();
            self.line.push_str(&text);
        }
        let rest = std::mem::take(&mut self.line);
        if rest.is_empty() {
            String::new()
        } else {
            clean_stream(&rest).into_owned()
        }
    }

    fn decode(&mut self, bytes: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.utf8_tail);
        data.extend_from_slice(bytes);
        match std::str::from_utf8(&data) {
            Ok(text) => text.to_string(),
            Err(error) => {
                let valid = error.valid_up_to();
                let head = String::from_utf8_lossy(&data[..valid]).into_owned();
                // 尾部是「还没传完」的多字节序列就留到下一段；真·非法
                // 字节（`cat` 二进制、GBK 文本）就地按替换字符收下，不留账。
                if error.error_len().is_none() {
                    self.utf8_tail = data[valid..].to_vec();
                    return head;
                }
                format!("{head}{}", String::from_utf8_lossy(&data[valid..]))
            }
        }
    }

    /// 成行的发出去；未成行的尾巴先按最后一个 `\r` 折叠（进度条只有最后
    /// 一帧有意义），仍超上限（一整行巨行）就按上限切开，内存不随行长
    /// 增长。
    fn drain_lines(&mut self) -> String {
        let mut out = String::new();
        while let Some(index) = self.line.find('\n') {
            let line: String = self.line.drain(..=index).collect();
            out.push_str(&clean_stream(&line));
        }
        if self.line.len() > MAX_SEGMENT_BYTES {
            match self.line.rfind('\r') {
                // 进度条：前面的帧已被覆盖，整段丢掉，只留最后一帧。
                Some(cr) => {
                    self.line.drain(..=cr);
                }
                // 一整行巨行（没有回车可折叠）：按上限切开先吐出去。
                None => {
                    let cut = floor_char_boundary(&self.line, MAX_SEGMENT_BYTES);
                    let head: String = self.line.drain(..cut).collect();
                    out.push_str(&clean_stream(&head));
                }
            }
        }
        out
    }
}

/// 不超过 `limit` 的最大字符边界（调用方已保证流里没有断掉的多字节序列）。
fn floor_char_boundary(text: &str, limit: usize) -> usize {
    let mut end = limit.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// 读下一段文本：优先停在换行处（含换行符），最长 [`MAX_SEGMENT_BYTES`]。
/// 返回 0 表示 EOF。被上限截断的段不保证以 `\n` 结尾，调用方按「不完整
/// 行」处理即可。
async fn read_segment<R>(reader: &mut R, buf: &mut Vec<u8>) -> std::io::Result<usize>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(buf.len());
        }
        let room = MAX_SEGMENT_BYTES - buf.len();
        let (take, stops_at_newline) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        let take = take.min(room);
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if stops_at_newline || buf.len() >= MAX_SEGMENT_BYTES {
            return Ok(buf.len());
        }
    }
}

fn format_stream(text: &str, budget: usize) -> String {
    if text.len() > budget {
        truncate_keep_edges(text, budget, "\n... [truncated] ...\n")
    } else {
        text.to_string()
    }
}

/// 一次运行的结局。信号与被杀的区分单独成态：`OOM`/外部 kill 的排查
/// 线索只有信号号。
#[derive(Clone, Copy, Debug)]
enum RunOutcome {
    /// 自己退出（含非零）：退出码就是脚本的答案。
    Exited { code: i32 },
    /// 被信号打死。
    Signalled { signal: i32 },
    /// 活到寿命上限，被内核收走。
    TimedOut,
    /// 用户取消。
    Cancelled,
}

impl RunOutcome {
    /// 结局的一句话（sync 的 footer 与后台的 header 共用同一口径）。
    fn headline(self) -> String {
        match self {
            Self::Exited { code } => format!("exit code: {code}"),
            Self::Signalled { signal } => format!("killed by signal {signal}"),
            Self::TimedOut => "timed out".to_string(),
            Self::Cancelled => "cancelled".to_string(),
        }
    }

    /// 工具结果是否算错误：取消、超时、被信号打死都算；普通非零退出不
    /// 算——`grep` 无匹配、`git diff --exit-code` 都是正常回答。
    fn is_error(self) -> bool {
        !matches!(self, Self::Exited { .. })
    }
}

/// Parse a successful `child.wait()` result.
fn parse_wait_result(
    result: std::result::Result<std::process::ExitStatus, std::io::Error>,
) -> Result<RunOutcome> {
    match result {
        Ok(status) => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt as _;
                if let Some(signal) = status.signal() {
                    return Ok(RunOutcome::Signalled { signal });
                }
            }
            Ok(RunOutcome::Exited {
                code: status.code().unwrap_or(-1),
            })
        }
        Err(e) => Err(KernelError::tool(format!("Process error: {e}"))),
    }
}

async fn wait_for_child(
    mut child: tokio::process::Child,
    tree: crate::utils::process::ProcessTree,
    timeout_secs: Option<u64>,
    log: File,
    cancel_token: Option<tokio_util::sync::CancellationToken>,
) -> Result<RunOutcome> {
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let (tx, rx) = tokio::sync::mpsc::channel::<String>(1000);
    let writer = tokio::spawn(append_to_log(log, rx));

    let tx_out = tx.clone();
    let mut out_reader = tokio::spawn(async move {
        // 非 UTF-8 字节（`cat` 二进制、GBK 文本）按替换字符收下，整条流
        // 照样排空：用 `lines()` 会报错停下，管道不排空即挂死。
        let mut reader = BufReader::new(stdout);
        let mut buf = vec![0u8; MAX_SEGMENT_BYTES];
        let mut cleaner = StreamCleaner::new();
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = cleaner.push(&buf[..n]);
                    if !text.is_empty() && tx_out.send(text).await.is_err() {
                        break;
                    }
                }
            }
        }
        let tail = cleaner.finish();
        if !tail.is_empty() {
            let _ = tx_out.send(tail).await;
        }
    });

    let tx_err = tx.clone();
    let mut err_reader = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut buf = vec![0u8; MAX_SEGMENT_BYTES];
        let mut cleaner = StreamCleaner::new();
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = cleaner.push(&buf[..n]);
                    if !text.is_empty() && tx_err.send(format!("[stderr] {text}")).await.is_err() {
                        break;
                    }
                }
            }
        }
        let tail = cleaner.finish();
        if !tail.is_empty() {
            let _ = tx_err.send(format!("[stderr] {tail}")).await;
        }
    });

    let outcome = match cancel_token {
        // 取消优先：用户按了停止就不必再等寿命判据。
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => Ok(cancel_run(&mut child, &tree).await),
            result = wait_with_lifetime(&mut child, &tree, timeout_secs) => result,
        },
        None => wait_with_lifetime(&mut child, &tree, timeout_secs).await,
    };

    // 主进程已死，后裔可能仍持有管道（setsid 逃逸的服务）：读任务等不到
    // EOF。给一段宽限后 abort——调用方要的是这条命令的结果，不是后裔。
    let drained = tokio::time::timeout(crate::utils::spawn::DRAIN_GRACE, async {
        let _ = (&mut out_reader).await;
        let _ = (&mut err_reader).await;
    })
    .await;
    if drained.is_err() {
        out_reader.abort();
        err_reader.abort();
    }
    drop(tx);
    let _ = writer.await;

    outcome
}

/// 等进程结束：给了寿命就带上限，到点收整棵树并记 [`RunOutcome::TimedOut`]。
async fn wait_with_lifetime(
    child: &mut tokio::process::Child,
    tree: &crate::utils::process::ProcessTree,
    lifetime_secs: Option<u64>,
) -> Result<RunOutcome> {
    let Some(secs) = lifetime_secs else {
        return parse_wait_result(child.wait().await);
    };
    match timeout(Duration::from_secs(secs), child.wait()).await {
        Ok(result) => parse_wait_result(result),
        Err(_) => {
            crate::utils::process::terminate_tree(
                child,
                tree,
                crate::utils::process::TERMINATE_GRACE,
            )
            .await;
            Ok(RunOutcome::TimedOut)
        }
    }
}

/// 用户取消：短宽限收树，记 [`RunOutcome::Cancelled`]。
async fn cancel_run(
    child: &mut tokio::process::Child,
    tree: &crate::utils::process::ProcessTree,
) -> RunOutcome {
    crate::utils::process::terminate_tree(child, tree, crate::utils::process::CANCEL_GRACE).await;
    RunOutcome::Cancelled
}

/// 单个运行日志的体积上限。内存有界不够：`yes`、死循环打印这类命令能把
/// temp 目录写到满盘、波及整机，而日志要留到 sweep（7 天）才清。
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;

/// 把收到的片段追加进日志。超过 [`MAX_LOG_BYTES`] 后停写并留一行说明；
/// 写失败或已封顶都继续排空 `rx`——子进程写满管道会阻塞。
async fn append_to_log(mut file: File, mut rx: tokio::sync::mpsc::Receiver<String>) {
    let mut written: u64 = 0;
    let mut alive = true;
    while let Some(chunk) = rx.recv().await {
        if !alive {
            continue;
        }
        if written + chunk.len() as u64 > MAX_LOG_BYTES {
            let note = format!(
                "\n... [log capped at {} MiB; further output dropped] ...\n",
                MAX_LOG_BYTES / (1024 * 1024)
            );
            let _ = file.write_all(note.as_bytes()).await;
            alive = false;
            continue;
        }
        if file.write_all(chunk.as_bytes()).await.is_ok() {
            written += chunk.len() as u64;
        } else {
            alive = false;
        }
    }
}

#[cfg(test)]
#[path = "shell_test.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "shell_windows_test.rs"]
mod windows_tests;
