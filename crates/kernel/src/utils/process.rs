//! 子进程树生命周期管理：spawn 收口与整体收尾。
//!
//! 所有需要「超时/取消时把整棵树收干净」的 spawn 点统一走
//! [`spawn_in_new_tree`] + [`terminate_tree`]；只知 pid 的外部管理面
//! （后台任务 tracker）走 [`terminate_tree_by_pid`]。平台各一个正解：
//!
//! - unix：`setsid` 让子进程成为新进程组组长（pgid == 子 pid），
//!   按组发信号，连 `sleep 60 &` 型后裔一起收——只杀直接子进程会让
//!   后裔继续持有管道/资源；收尾先 SIGTERM 等宽限期
//!   （超时 [`TERMINATE_GRACE`] / 取消 [`CANCEL_GRACE`]），仍在才 SIGKILL；
//! - windows：子进程挂进配置了 `KILL_ON_JOB_CLOSE` 的 Job Object，
//!   [`terminate_tree`] 走 `TerminateJobObject`（无温和档）；
//!   [`ProcessTree`] drop 关闭句柄时内核回收 job 内残余进程，daemon
//!   退出同理（句柄被系统收走）。job 创建/挂载失败时降级为只杀主
//!   进程（日志 debug）。
//!
//! 平台语义差异（有意为之）：windows 上命令结束后残留的后裔会被
//! job 回收；unix 上按现状保留（session 不归我们管）。

use std::io;
use std::time::Duration;

// POSIX `setsid(2)`/`kill(2)`：与 libc 同 linker 命名空间，unix 上
// 始终已链接，手动声明以避免 libc/nix 依赖。
#[cfg(unix)]
extern "C" {
    fn setsid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const ESRCH: i32 = 3;

#[cfg(windows)]
mod windows_job;

/// Windows `CREATE_NO_WINDOW`：spawn console 子进程时不为其创建可
/// 见控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Windows：spawn console 子进程时抑制系统为其弹出的新控制台窗口
/// （`CREATE_NO_WINDOW`）。GUI 是 windows-subsystem 进程、自身无
/// console——默认行为下系统会给每个 console 子进程（bash/cmd/git/
/// taskkill……）分配一个可见窗口（2026-09-12 Windows GUI 实测：
/// shell 探测、agent 命令执行把 terminal 拉了起来）。本仓库所有
/// spawn 点的 stdio 均已 pipe/null、不依赖 console 交互，故 CLI
/// 场景（子进程不再继承父 console）亦无行为差异。unix 无此概
/// 念，no-op。返回 `&mut` 便于链式（同 [`pre_exec_new_session`]）。
///
/// 一般不需要直接调用：[`spawn_in_new_tree`] 已在 spawn 前统一处
/// 理；直 spawn 的少数点（cron、探测、taskkill、GUI git）用本函
/// 数或 [`no_console_window_std`]。
pub fn no_console_window(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// [`no_console_window`] 的 std 版本（同步 spawn 点：shell 探测、
/// taskkill、GUI 侧 git/编辑器 shim）。
pub fn no_console_window_std(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 让子进程独立成新 session（`setsid`）：子进程成为新进程组的组长
/// （pgid == 子 pid），超时/收尾时按组发信号能连后裔一起收。unix
/// 之外为 no-op。
///
/// 一般不需要直接调用：[`spawn_in_new_tree`] 已在 spawn 前统一处理。
/// 返回 `&mut` 便于链式（同 `utils::env::inject_child_env`）。
pub fn pre_exec_new_session(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(unix)]
    unsafe {
        // SAFETY: `pre_exec` 在 fork 出的子进程中、exec 之前运行，只允许
        // async-signal-safe 操作；setsid 符合。
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

/// 一次 spawn 的收尾凭据：unix 为进程组 id（== 子进程 pid），windows
/// 为 Job Object（`None` = 挂载失败，kill 降级为只杀主进程）。
pub struct ProcessTree {
    #[cfg(unix)]
    pgid: i32,
    #[cfg(windows)]
    job: Option<windows_job::JobObject>,
}

/// spawn 一个子进程并建立整体收尾能力（见模块文档）。
///
/// 调用方负责 `kill_on_drop` 与 stdio；本函数只管「树」的建立。
pub fn spawn_in_new_tree(
    cmd: &mut tokio::process::Command,
) -> io::Result<(tokio::process::Child, ProcessTree)> {
    #[cfg(unix)]
    {
        pre_exec_new_session(cmd);
        let child = cmd.spawn()?;
        let tree = ProcessTree {
            pgid: child.id().map_or(0, |pid| pid as i32),
        };
        Ok((child, tree))
    }
    #[cfg(windows)]
    {
        no_console_window(cmd);
        // 先 spawn 再 assign：CREATE_SUSPENDED 路线需要主线程句柄才能
        // resume，std/tokio 均不暴露；spawn 与 assign 之间微秒级的窗口
        // 里子进程建出的后裔不进 job，可接受。tokio 的 Child 在 Windows
        // 不暴露进程句柄，按 pid 自行 OpenProcess（子进程在此间已退出
        // 则打开失败，同样降级）。
        let child = cmd.spawn()?;
        let job = child.id().and_then(|pid| {
            match windows_job::ProcessHandle::open_for_job_assign(pid).and_then(|proc| {
                let job = windows_job::JobObject::new_kill_on_close()?;
                // SAFETY: proc 是有效的进程句柄（存活于本闭包期间），
                // job 挂载后内核自持进程引用，proc 句柄随闭包结束关闭。
                unsafe { job.assign_raw(proc.raw()) }?;
                Ok(job)
            }) {
                Ok(job) => Some(job),
                Err(e) => {
                    tracing::debug!(error = %e, "job object unavailable; tree-kill degraded to main process");
                    None
                }
            }
        });
        Ok((child, ProcessTree { job }))
    }
}

/// 超时/异常收尾的宽限期：先 SIGTERM 让程序自行清理（半写文件、锁文件），
/// 到期仍未退出才 SIGKILL。
pub const TERMINATE_GRACE: Duration = Duration::from_secs(3);

/// 用户取消的宽限期。有人在等这个结果（按了停止），清理时间短一些：
/// 只给能秒退的程序机会，剩下的直接强杀。
pub const CANCEL_GRACE: Duration = Duration::from_secs(1);

/// SIGKILL 之后收割僵尸的等待上限。正常情况下瞬间完成；进程卡在不可中断
/// 睡眠（D 状态）时不能把收尾方一起挂住。
const REAP_GRACE: Duration = Duration::from_secs(1);

/// 同步向进程组发 SIGKILL（非阻塞）：供 Drop 兜底在 future 被取消或
/// runtime 退出时仍能清掉整组；windows 终止 Job Object。
pub fn kill_process_tree_sync(tree: &ProcessTree) {
    #[cfg(unix)]
    {
        if tree.pgid > 0 {
            // SAFETY: 对进程组发信号，组不存在时返回 ESRCH，无副作用。
            unsafe { kill(-tree.pgid, SIGKILL) };
        }
    }
    #[cfg(windows)]
    {
        if let Some(job) = &tree.job {
            let _ = job.terminate(1);
        }
    }
}

/// 探测 unix 进程组是否仍有成员（信号 0 只探测存在性，不投递信号）。
#[cfg(unix)]
pub fn process_group_alive(tree: &ProcessTree) -> bool {
    if tree.pgid <= 0 {
        return false;
    }
    // SAFETY: 信号 0 无副作用；EPERM 表示组仍在，仅 ESRCH 表示组不存在。
    if unsafe { kill(-tree.pgid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(ESRCH)
}

/// 收掉整棵树并收割主进程。unix：先向进程组发 SIGTERM，轮询组存活最多等
/// `grace`（超时用 [`TERMINATE_GRACE`]、用户取消用 [`CANCEL_GRACE`]；主进程
/// 先退也为后裔保留宽限）；组散尽或宽限期满后补组 SIGKILL，再收割主进程。
/// windows：Job Object 无温和档，`TerminateJobObject` 一步到位，无 job 时
/// 退化为只杀主进程。
pub async fn terminate_tree(
    child: &mut tokio::process::Child,
    tree: &ProcessTree,
    grace: Duration,
) {
    #[cfg(unix)]
    {
        if tree.pgid > 0 {
            // SAFETY: 对进程组发信号，pid 无效时返回 ESRCH，无副作用。
            unsafe { kill(-tree.pgid, SIGTERM) };
        }
        // 先收割已退出的主进程，避免组长僵尸让 kill(-pgid, 0) 恒真。
        let deadline = tokio::time::Instant::now() + grace;
        let mut reaped = false;
        while tokio::time::Instant::now() < deadline {
            if !reaped {
                reaped = matches!(child.try_wait(), Ok(Some(_)));
            }
            if !process_group_alive(tree) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !reaped {
            reaped = matches!(child.try_wait(), Ok(Some(_)));
        }
        if tree.pgid > 0 {
            // SAFETY: 同上。
            unsafe { kill(-tree.pgid, SIGKILL) };
        }
        if !reaped {
            let _ = tokio::time::timeout(REAP_GRACE, child.wait()).await;
        }
    }
    #[cfg(windows)]
    {
        if let Some(job) = &tree.job {
            let _ = job.terminate(1);
        }
        // terminate 与「主进程已自行退出」竞态并存：kill 已退出进程返
        // 回 Err，忽略；同时完成收割。
        let _ = child.kill().await;
    }
}

/// 按 pid 终止整棵树（只知 pid 的管理面用，如后台任务 tracker、会话
/// 删除、daemon 停机）：unix 假定 pid 是 [`spawn_in_new_tree`] 拉起的进程
/// 组组长，先向全组 SIGTERM，宽限期内组没散就补 SIGKILL——只发 TERM 的
/// 版本对忽略 TERM 的进程等于没杀，任务会永远挂在 tracker 里。windows
/// 用 `taskkill /T /F`（按树强杀，无温和档）。
///
/// 组长已成僵尸（尚未被本进程收割）时 `kill(-pgid, 0)` 仍报成功，宽限
/// 会走满——代价上界就是 [`TERMINATE_GRACE`]。
pub async fn terminate_tree_by_pid(pid: u32) -> io::Result<()> {
    // unix 上 kill(0, sig) 打的是「调用方自身进程组」——tracker 在
    // child.id() 缺失时会存入 0，这里兜底防自残。
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pid 0 has no process tree",
        ));
    }
    #[cfg(unix)]
    {
        // SAFETY: 对进程组发信号，组不存在返回 ESRCH，由调用方按失败处理。
        if unsafe { kill(-(pid as i32), SIGTERM) } == -1 {
            return Err(io::Error::last_os_error());
        }
        // 组散尽（ESRCH）即结束；宽限期满仍在就强杀。`kill(pid, 0)` 只
        // 探测存在性，不投递信号。
        let deadline = std::time::Instant::now() + TERMINATE_GRACE;
        while std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            // SAFETY: 同上；信号 0 不投递。
            if unsafe { kill(-(pid as i32), 0) } == -1 {
                // EPERM 表示组还在（只是无权发信号），只有 ESRCH 才是没了。
                if io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
                    return Ok(());
                }
            }
        }
        // SAFETY: 宽限期满，整组强杀。
        unsafe { kill(-(pid as i32), SIGKILL) };
        Ok(())
    }
    #[cfg(windows)]
    {
        // 异步跑：会话删除/daemon 停机现在会并发收多个任务，阻塞调用会
        // 占满 runtime 的 worker。
        let mut taskkill = tokio::process::Command::new("taskkill");
        taskkill
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        no_console_window(&mut taskkill);
        let status = taskkill.status().await?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("taskkill exited with {status}")))
        }
    }
}

#[cfg(all(test, unix))]
#[path = "process_test.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "process_windows_test.rs"]
mod windows_tests;
