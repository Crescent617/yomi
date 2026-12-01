//! spawn/ — 外挂执行引擎：hooks / tools 共用的子进程运行管线。
//!
//! 一次 spawn = 一次调用：stdin 喂字节、stdout/stderr 双管排空（开头
//! 与结尾各保留 [`DRAIN_CAP`] 的一半、超出丢中间）、超时按进程树收尾
//! （先 SIGTERM 再 SIGKILL，见 `process::terminate_tree`；setsid/Job Object 由
//! [`crate::utils::process::spawn_in_new_tree`] 统一建立）、主进程死后
//! 双管共享 [`DRAIN_GRACE`] 宽限收尾。调用方只配 `Command` 的
//! program / cwd / env——stdio 与树管理由引擎接管。
//!
//! 故障分两层，调用方各自定策略（hook fail-open、tool fail-closed）：
//! - [`SpawnError`]：进程没起来 / wait 异常——引擎自身故障；
//! - [`Captured::timed_out`] / 非零 `exit_code`：外挂的回答。

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::utils::process::{spawn_in_new_tree, terminate_tree, CANCEL_GRACE, TERMINATE_GRACE};

/// drain 缓冲的默认累积上限：超出继续读（防管道阻塞）但停止累积——
/// 坏脚本 `cat hugefile >&2` 不会撑爆内存。
pub(crate) const DRAIN_CAP: usize = 64 * 1024;

/// 主进程退出/被杀后 drain 收尾的宽限期。
pub(crate) const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// shell 运行日志在 temp 目录里的统一前缀。命名与清理共用这一个常量：
/// 改前缀不会让清理静默失效。
pub(crate) const SHELL_LOG_PREFIX: &str = "yomi_sh-";

/// 临时日志保留期。shell 的每次调用都会留一份（未截断的同步结果收尾
/// 即删），落在系统 temp 目录；不清理会一直堆着。
pub(crate) const LOG_RETENTION: Duration = Duration::from_hours(168);

/// 删除 temp 目录里超过 [`LOG_RETENTION`] 的 shell 输出日志
/// （`yomi_sh-*.log`），返回删除条数。daemon 启动时跑一次。注意 mtime 只
/// 反映最后一次写：一个长时间静默、却仍活着的任务（重启前拉起的后台
/// 进程）日志也可能被删——代价是丢掉那份输出，比让它无限堆积小。
pub fn sweep_stale_logs(temp: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(SHELL_LOG_PREFIX) || !name.ends_with(".log") {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > LOG_RETENTION)
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// 一次 spawn 的捕获结果。
#[derive(Debug)]
pub struct Captured {
    /// 退出码；超时强杀（或信号终止）为 `None`。
    pub exit_code: Option<i32>,
    /// 终止信号编号（unix 以外恒 `None`）。
    pub signal: Option<i32>,
    /// 是否因超时被进程树强杀。
    pub timed_out: bool,
    /// 是否因取消被进程树强杀（与超时同路径，但语义分开：
    /// 调用方通常要把取消翻译成自己的取消语义而非"超时"）。
    pub cancelled: bool,
    /// stdout 捕获（≤ drain cap；用途由调用方决定）。
    pub stdout: Vec<u8>,
    /// stderr 捕获（≤ drain cap）。
    pub stderr: Vec<u8>,
}

/// spawn 自身失败（与"外挂执行失败"分层）。
#[derive(Debug)]
pub enum SpawnError {
    /// 进程没起来（找不到文件、权限、shebang 坏……）。
    Spawn(std::io::Error),
    /// wait 异常。
    Wait(std::io::Error),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "spawn failed: {e}"),
            Self::Wait(e) => write!(f, "wait failed: {e}"),
        }
    }
}

impl std::error::Error for SpawnError {}

/// select 的归一支点：退出/超时/取消三个等待臂的统一返回型。
enum Stop {
    Exited(std::process::ExitStatus),
    WaitErr(std::io::Error),
    Timeout,
    Cancelled,
}

/// 运行一个命令并捕获其输出（两管各保留 [`DRAIN_CAP`]：头尾各半，
/// 超出丢中间）。
///
/// `cmd` 应已配好 program / cwd / env；stdio 由引擎接管（`stdin_bytes`
/// 为 `Some` 时管道写入，写遇 `BrokenPipe` 静默——脚本不读 stdin 是正常
/// 场景）。进程树由引擎统一建立，调用方不要再加 setsid。`cancel` 生效
/// 时与超时同路径按树收尾，返回 [`Captured::cancelled`]。
pub async fn spawn_captured(
    cmd: &mut tokio::process::Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Captured, SpawnError> {
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let (mut child, tree) = spawn_in_new_tree(cmd).map_err(SpawnError::Spawn)?;
    // 两管各自持续读空（管道不排空，写多的脚本会阻塞）：状态共享——
    // 即使 drain 宽限到期被迫 abort，已捕获的部分仍读得到（后裔持有
    // 管道不见 EOF 的场景）。
    let out_state = Arc::new(tokio::sync::Mutex::new(DrainBuf::default()));
    let err_state = Arc::new(tokio::sync::Mutex::new(DrainBuf::default()));
    let mut drain_out = tokio::spawn(drain(
        child.stdout.take().expect("stdout piped"),
        Arc::clone(&out_state),
    ));
    let mut drain_err = tokio::spawn(drain(
        child.stderr.take().expect("stderr piped"),
        Arc::clone(&err_state),
    ));
    // spawn 要求 'static：字节复制一份（memcpy 廉价；昂贵的序列化已在
    // 调用方按批只做一次）。
    let write = stdin_bytes.map(|bytes| {
        let mut stdin = child.stdin.take().expect("stdin piped");
        let bytes = bytes.to_vec();
        tokio::spawn(async move {
            let _ = stdin.write_all(&bytes).await;
            let _ = stdin.shutdown().await;
        })
    });
    let stop = {
        let wait = child.wait();
        tokio::pin!(wait);
        // biased：同时就绪按书写顺序归类——已退出 > 取消 > 超时；误归类
        // 会把已成功退出错报成超时（exit_code 随之丢失）。
        tokio::select! {
            biased;
            r = &mut wait => match r {
                Ok(status) => Stop::Exited(status),
                Err(e) => Stop::WaitErr(e),
            },
            () = async { match cancel { Some(c) => c.cancelled().await, None => std::future::pending().await } } => Stop::Cancelled,
            () = tokio::time::sleep(timeout) => Stop::Timeout,
        }
    };
    let (exit_code, signal, timed_out, cancelled) = match stop {
        Stop::Exited(status) => {
            #[cfg(unix)]
            let signal = {
                use std::os::unix::process::ExitStatusExt as _;
                status.signal()
            };
            #[cfg(not(unix))]
            let signal = None;
            (status.code(), signal, false, false)
        }
        Stop::WaitErr(e) => {
            // wait 异常 = 子进程状态未知：按树尽力杀（与超时同路径），
            // 不留后裔。
            terminate_tree(&mut child, &tree, TERMINATE_GRACE).await;
            if let Some(w) = &write {
                w.abort();
            }
            drain_out.abort();
            drain_err.abort();
            return Err(SpawnError::Wait(e));
        }
        Stop::Timeout | Stop::Cancelled => {
            let is_cancel = matches!(stop, Stop::Cancelled);
            let grace = if is_cancel {
                CANCEL_GRACE
            } else {
                TERMINATE_GRACE
            };
            terminate_tree(&mut child, &tree, grace).await;
            (None, None, !is_cancel, is_cancel)
        }
    };
    if let Some(w) = &write {
        w.abort();
    }
    // 主进程已死：两管共享一段 drain 宽限收尾，到期放弃（detach 前显式
    // abort）；缓冲是共享的，abort 后已捕获内容仍在。
    let _ = tokio::join!(
        tokio::time::timeout(DRAIN_GRACE, &mut drain_out),
        tokio::time::timeout(DRAIN_GRACE, &mut drain_err),
    );
    drain_out.abort();
    drain_err.abort();
    let out_buf = std::mem::take(&mut *out_state.lock().await);
    let err_buf = std::mem::take(&mut *err_state.lock().await);
    Ok(Captured {
        exit_code,
        signal,
        timed_out,
        cancelled,
        stdout: out_buf.assemble(),
        stderr: err_buf.assemble(),
    })
}

/// drain 缓冲：开头与结尾各保留一半额度，超出后丢中间（不插标记，
/// 截断呈现由调用方负责）——洪泛输出的头（启动信息）与尾（错误行）
/// 通常都最有价值；无界缓冲则会被 `cat hugefile >&2` 型脚本撑爆内存。
#[derive(Default)]
struct DrainBuf {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
}

impl DrainBuf {
    fn push(&mut self, bytes: &[u8], half: usize) {
        let head_room = half.saturating_sub(self.head.len());
        let (to_head, rest) = bytes.split_at(head_room.min(bytes.len()));
        self.head.extend_from_slice(to_head);
        if !rest.is_empty() {
            self.tail.extend(rest);
            while self.tail.len() > half {
                self.tail.pop_front();
            }
        }
    }

    fn assemble(self) -> Vec<u8> {
        let mut out = self.head;
        out.extend(self.tail);
        out
    }
}

/// 以 0600（unix）权限创建日志文件：命令输出可能含敏感内容。
/// spawn 引擎的溢出落盘与 shell 工具的 background 日志共用。
pub(crate) async fn open_log_file(path: &std::path::Path) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path).await
}

/// 持续读空一根管道：内容入内存缓冲（[`DrainBuf`] 规则）。读不停——
/// 管道不排空，写多的脚本会阻塞在 write 上。
async fn drain<R>(mut pipe: R, state: Arc<tokio::sync::Mutex<DrainBuf>>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut chunk = [0u8; 8192];
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        state.lock().await.push(&chunk[..n], DRAIN_CAP / 2);
    }
}

#[cfg(all(test, unix))]
#[path = "spawn_test.rs"]
mod tests;
