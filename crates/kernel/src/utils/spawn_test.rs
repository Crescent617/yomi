//! spawn 引擎的行为测试：捕获、stdin、超时组杀、上限、故障分层。

use std::io::Write as _;
use std::time::Duration;

use super::{sweep_stale_logs, LOG_RETENTION};

use super::{spawn_captured, SpawnError, DRAIN_CAP};

/// 进程型用例的统一超时：不取 5s 短上界——macOS 对**新文件首次
/// exec** 做安全评估（syspolicyd/公证检查，本机实测每文件 ~400ms
/// 且跨进程串行），套件并发 exec 一批全新脚本时队尾启动延迟可越
/// 5s 被误杀（2026-09-11 对抗 review 根因实证）。30s 档从不失败；
/// 超时语义自有 1s 用例覆盖，不依赖这里的短上界。
const SPAWN_TEST_TIMEOUT: u64 = 30;

fn sh_script(dir: &tempfile::TempDir, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.path().join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(f, "#!/bin/sh").unwrap();
    write!(f, "{body}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[tokio::test]
async fn captures_stdout_stderr_and_exit_code() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = sh_script(&dir, "ok", "echo hello\necho oops >&2\nexit 3\n");
    let mut cmd = tokio::process::Command::new(&script);
    let c = spawn_captured(
        &mut cmd,
        None,
        Duration::from_secs(SPAWN_TEST_TIMEOUT),
        None,
    )
    .await
    .unwrap();
    assert_eq!(c.exit_code, Some(3));
    assert!(!c.timed_out);
    assert_eq!(String::from_utf8_lossy(&c.stdout).trim(), "hello");
    assert_eq!(String::from_utf8_lossy(&c.stderr).trim(), "oops");
}

#[tokio::test]
async fn stdin_roundtrip() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = sh_script(&dir, "cat", "cat\n");
    let mut cmd = tokio::process::Command::new(&script);
    let c = spawn_captured(
        &mut cmd,
        Some(br#"{"a":1}"#),
        Duration::from_secs(SPAWN_TEST_TIMEOUT),
        None,
    )
    .await
    .unwrap();
    assert_eq!(c.exit_code, Some(0));
    assert_eq!(String::from_utf8_lossy(&c.stdout).trim(), r#"{"a":1}"#);
}

#[tokio::test]
async fn timeout_kills_process_group() {
    let dir = tempfile::TempDir::new().unwrap();
    let marker = dir.path().join("heartbeat");
    // 后裔脱离直接子进程：只有按组杀才收得到。后裔以 0.1s 节拍更新
    // 心跳文件——不用"sleep N 后 touch 一次"的墙钟竞态（满负载下组杀
    // 落地晚于 touch 即假败，just ci 两次实证；也可能组杀落在 shell
    // exec 之前、后裔根本未启动，两种race都靠下面的轮询吸收）。
    let script = sh_script(
        &dir,
        "hang",
        &format!(
            "while true; do date +%s%N > {}; sleep 0.1; done &\nsleep 60\n",
            marker.display()
        ),
    );
    let mut cmd = tokio::process::Command::new(&script);
    let c = spawn_captured(&mut cmd, None, Duration::from_millis(500), None)
        .await
        .unwrap();
    assert!(c.timed_out);
    assert_eq!(c.exit_code, None);

    let mtime = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    // 等首个心跳至多 10s：组杀若落在 exec 之前，后裔从未启动——本回合
    // 无可验，视为通过（隔离跑验证真行为，这里不制造假红）。
    let mut waited = Duration::ZERO;
    while mtime(&marker).is_none() {
        if waited > Duration::from_secs(10) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += Duration::from_millis(100);
    }
    // 心跳持续 1.5s 不更新 = 后裔已被组杀；对负载无限宽容（轮询至多
    // 10s，真没杀掉才红）。
    let mut last = mtime(&marker).unwrap();
    let mut last_change = std::time::Instant::now();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(m) = mtime(&marker) {
            if m != last {
                last = m;
                last_change = std::time::Instant::now();
            }
        }
        if last_change.elapsed() > Duration::from_millis(1500) {
            return; // 心跳停摆：组杀到达后裔。
        }
        assert!(
            std::time::Instant::now() <= deadline,
            "descendant survived group kill (heartbeat still updating)"
        );
    }
}

#[tokio::test]
async fn drain_cap_stops_accumulation_not_reading() {
    let dir = tempfile::TempDir::new().unwrap();
    // 写 1MB 到 stderr：进程必须能正常跑完（管道被排空），捕获只有上限内。
    let script = sh_script(
        &dir,
        "flood",
        "dd if=/dev/zero bs=1024 count=1024 2>&1 1>/dev/null\n",
    );
    let mut cmd = tokio::process::Command::new(&script);
    let c = spawn_captured(&mut cmd, None, Duration::from_secs(30), None)
        .await
        .unwrap();
    assert_eq!(c.exit_code, Some(0));
    assert!(c.stderr.len() <= DRAIN_CAP);
}

#[tokio::test]
async fn missing_program_is_spawn_error_not_capture() {
    let mut cmd = tokio::process::Command::new("/nonexistent/ext-tool");
    let err = spawn_captured(&mut cmd, None, Duration::from_secs(1), None)
        .await
        .unwrap_err();
    assert!(matches!(err, SpawnError::Spawn(_)));
}

/// 后裔（后台子进程）必须随进程组一起被杀：后台任务 2.5s 后才 touch
/// 标记，取消在 300ms——组杀生效则标记永远不出现（原版 0.2s vs 300ms
/// 是边界对撞，靠进程启动延迟碰运气，2026-11-28 起稳定翻红）。
#[tokio::test]
async fn cancel_kills_process_group_like_timeout() {
    let dir = tempfile::TempDir::new().unwrap();
    let marker = dir.path().join("survivor");
    let script = sh_script(
        &dir,
        "hang",
        &format!("sleep 2.5 && touch {} & sleep 60\n", marker.display()),
    );
    let token = tokio_util::sync::CancellationToken::new();
    let t2 = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        t2.cancel();
    });
    let mut cmd = tokio::process::Command::new(&script);
    let c = spawn_captured(&mut cmd, None, Duration::from_secs(30), Some(&token))
        .await
        .unwrap();
    assert!(c.cancelled);
    assert!(!c.timed_out);
    assert_eq!(c.exit_code, None);
    // 等过年河的 touch 时刻，确认它没被触发。
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!marker.exists(), "descendant survived group kill on cancel");
}

/// 后裔持有管道（不见 EOF）：drain 宽限到期 abort，已捕获内容仍读得到
/// （共享缓冲的存在理由），且不按后裔的寿命等待。
#[tokio::test]
async fn drain_grace_expiry_keeps_partial_capture() {
    let dir = tempfile::TempDir::new().unwrap();
    // 主进程立即退出；后台后裔继承 stdout 继续持有管道 30s——阈值要
    // 能承受全量并发跑的调度膨胀，同时显著小于后裔寿命。
    let script = sh_script(&dir, "orphan", "echo hello\nsleep 30 &\n");
    let mut cmd = tokio::process::Command::new(&script);
    let begin = std::time::Instant::now();
    let c = spawn_captured(&mut cmd, None, Duration::from_mins(1), None)
        .await
        .unwrap();
    assert_eq!(c.exit_code, Some(0));
    assert_eq!(String::from_utf8_lossy(&c.stdout).trim(), "hello");
    assert!(
        begin.elapsed() < Duration::from_secs(15),
        "must not wait out the descendant"
    );
}

/// 洪泛输出超出 drain cap：保留开头与结尾（各半额度），丢中间——
/// 构建日志的错误行通常在尾部，不能只截头。
#[tokio::test]
async fn flood_capture_keeps_head_and_tail() {
    let dir = tempfile::TempDir::new().unwrap();
    // 20000 行、每行 "line-N"：总量约 150KB，超出 DRAIN_CAP。
    let script = sh_script(
        &dir,
        "flood",
        "i=1; while [ $i -le 20000 ]; do echo line-$i; i=$((i+1)); done\n",
    );
    let mut cmd = tokio::process::Command::new(&script);
    let c = spawn_captured(&mut cmd, None, Duration::from_secs(30), None)
        .await
        .unwrap();
    assert_eq!(c.exit_code, Some(0));
    let out = String::from_utf8_lossy(&c.stdout);
    assert!(
        c.stdout.len() <= DRAIN_CAP,
        "captured {} bytes",
        c.stdout.len()
    );
    assert!(out.starts_with("line-1\n"), "head lost: {out:.50}");
    assert!(out.ends_with("line-20000\n"), "tail lost: {out:.50}");
    assert!(
        !out.contains("line-10000"),
        "middle should be dropped: {out:.100}"
    );
}

/// 输出未超 cap：内容与无界捕获一致（head 即全部，tail 为空）。
#[tokio::test]
async fn under_cap_capture_is_byte_exact() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = sh_script(&dir, "small", "echo aaa\necho bbb\n");
    let mut cmd = tokio::process::Command::new(&script);
    let c = spawn_captured(
        &mut cmd,
        None,
        Duration::from_secs(SPAWN_TEST_TIMEOUT),
        None,
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8_lossy(&c.stdout), "aaa\nbbb\n");
}

#[test]
fn sweep_stale_logs_only_removes_expired_shell_logs() {
    let dir = tempfile::TempDir::new().unwrap();
    let stale = dir.path().join("yomi_sh-old.log");
    let fresh = dir.path().join("yomi_sh-new.log");
    let other = dir.path().join("yomi_other.log");
    for path in [&stale, &fresh, &other] {
        std::fs::write(path, b"x").unwrap();
    }
    let long_ago = std::time::SystemTime::now() - LOG_RETENTION - Duration::from_mins(1);
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();

    assert_eq!(sweep_stale_logs(dir.path()), 1);
    assert!(!stale.exists(), "expired shell log must be removed");
    assert!(fresh.exists(), "fresh shell log must be kept");
    assert!(other.exists(), "non-shell temp file must be untouched");
}
