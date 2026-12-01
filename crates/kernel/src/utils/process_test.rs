use super::*;

#[cfg(unix)]
#[tokio::test]
async fn child_becomes_session_leader() {
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "test \"$$\" = \"$(ps -o pgid= -p $$ | tr -d ' ')\""])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    pre_exec_new_session(&mut cmd);
    let status = cmd.spawn().unwrap().wait().await.unwrap();
    assert!(
        status.success(),
        "child pid must equal its pgid (group leader)"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_tree_reaps_whole_group() {
    // 子进程后台再留一个后裔；terminate_tree 应把整个进程组收掉（只杀主
    // 进程的话，后裔会让进程组继续存在）。
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "sleep 60 & sleep 60"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, tree) = spawn_in_new_tree(&mut cmd).unwrap();
    let pid = child.id().unwrap();
    // 给 sh 一点时间把后台 sleep fork 出来。
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    terminate_tree(&mut child, &tree, TERMINATE_GRACE).await;

    // 进程组已不存在：kill(1) 信号 0 探测不到任何成员。SIGKILL 后
    // init 收割僵尸是异步的，轮询而非单发（负载下收割有延迟）。
    let mut reaped = false;
    for _ in 0..20 {
        let probe = std::process::Command::new("kill")
            .args(["-0", "--", &format!("-{pid}")])
            .status()
            .unwrap();
        if !probe.success() {
            reaped = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(reaped, "process group must be fully reaped");
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_tree_by_pid_errors_on_missing_group() {
    // 不存在的进程组：ESRCH 透传为 Err（调用方按「任务已不在」处理）。
    assert!(terminate_tree_by_pid(4_000_000).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_tree_by_pid_escalates_when_term_is_ignored() {
    // 管理面只知 pid：忽略 TERM 的组必须在宽限期后被 SIGKILL 收掉，
    // 否则会话删除 / daemon 停机 / gc 都杀不动它，tracker 永久挂账。
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "trap '' TERM; while true; do sleep 0.05; done"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, _tree) = spawn_in_new_tree(&mut cmd).unwrap();
    let pid = child.id().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    terminate_tree_by_pid(pid).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;

    // 组已不存在：kill(1) 信号 0 探测不到任何成员（init 收割有延迟，
    // 轮询而非单发）。
    let mut reaped = false;
    for _ in 0..20 {
        let probe = std::process::Command::new("kill")
            .args(["-0", "--", &format!("-{pid}")])
            .status()
            .unwrap();
        if !probe.success() {
            reaped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        reaped,
        "TERM-ignoring group must be killed after the grace period"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_tree_lets_child_clean_up_on_term() {
    // 捕获 TERM 后自行退出的子进程：应当真的收到 TERM（留下 marker），
    // 且不把 3s 宽限走满。
    let dir = tempfile::TempDir::new().unwrap();
    let marker = dir.path().join("term_received");
    let ready = dir.path().join("ready");
    let script = dir.path().join("grace.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ntrap 'touch {}; exit 0' TERM\ntouch {}\nwhile true; do sleep 0.05; done\n",
            marker.display(),
            ready.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut cmd = tokio::process::Command::new(&script);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, tree) = spawn_in_new_tree(&mut cmd).unwrap();
    // 等 script 真正跑起来再发信号：macOS 对新文件首次 exec 有安全评估
    // 串行化，固定 sleep 会在 trap 装好之前就杀掉（无 marker 假失败）。
    let mut waited = Duration::ZERO;
    while !ready.exists() {
        assert!(waited < Duration::from_secs(30), "script never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += Duration::from_millis(50);
    }

    let started = std::time::Instant::now();
    terminate_tree(&mut child, &tree, TERMINATE_GRACE).await;

    assert!(marker.exists(), "child must receive SIGTERM before SIGKILL");
    assert!(
        started.elapsed() < TERMINATE_GRACE,
        "grace must not be exhausted when the child exits on TERM"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_tree_escalates_when_term_is_ignored() {
    // 忽略 TERM 的子进程：宽限期满后必须被 SIGKILL 收掉。
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "trap '' TERM; while true; do sleep 0.05; done"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, tree) = spawn_in_new_tree(&mut cmd).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = std::time::Instant::now();
    terminate_tree(&mut child, &tree, TERMINATE_GRACE).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed >= TERMINATE_GRACE,
        "grace period must be honoured, elapsed {elapsed:?}"
    );
    assert!(
        elapsed < TERMINATE_GRACE + Duration::from_secs(5),
        "escalation must not hang, elapsed {elapsed:?}"
    );
}
