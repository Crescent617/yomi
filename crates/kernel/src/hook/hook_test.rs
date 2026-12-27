use super::*;

use std::io::Write as _;

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// 写一个带 shebang 的脚本；`chmod +x` 由 `exec` 控制。
#[cfg(unix)]
fn write_script(dir: &Path, name: &str, body: &str, exec: bool) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(f, "#!/bin/sh").unwrap();
    write!(f, "{body}").unwrap();
    if exec {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// 在 tempdir 下建好 `hooks/pre_tool_use/` 并返回其路径。
fn point_dir_of(data_dir: &Path) -> PathBuf {
    let dir = point_dir(data_dir, POINT_PRE_TOOL_USE);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: serde_json::json!({"command": "echo hi"}),
        signature: None,
    }
}

fn no_cancel() -> CancellationToken {
    CancellationToken::new()
}

#[tokio::test]
async fn missing_dir_allows_all() {
    let tmp = tempdir();
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.approved.len(), 1);
    assert!(outcome.denied.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn allow_hook_passes() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    write_script(&dir, "10-ok", "exit 0\n", true);
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.approved.len(), 1);
    assert!(outcome.denied.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn deny_hook_blocks_with_stderr_reason() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    write_script(&dir, "10-guard", "echo 'no rm -rf' >&2; exit 2\n", true);
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert!(outcome.approved.is_empty());
    assert_eq!(outcome.denied.len(), 1);
    assert_eq!(outcome.denied[0].0.id, "c1");
    assert_eq!(outcome.denied[0].1, "[hook:10-guard] no rm -rf");
}

#[cfg(unix)]
#[tokio::test]
async fn deny_without_stderr_falls_back() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    write_script(&dir, "10-guard", "exit 2\n", true);
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.denied.len(), 1);
    assert_eq!(outcome.denied[0].1, "[hook:10-guard] denied without reason");
}

#[cfg(unix)]
#[tokio::test]
async fn first_deny_short_circuits() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    let marker = tmp.path().join("reached");
    write_script(&dir, "10-guard", "exit 2\n", true);
    write_script(
        &dir,
        "20-later",
        &format!("touch {}\nexit 0\n", marker.display()),
        true,
    );
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.denied.len(), 1);
    assert!(
        !marker.exists(),
        "second hook must not run after a deny (short-circuit)"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failing_hook_fails_open() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    write_script(&dir, "10-broken", "echo oops >&2; exit 1\n", true);
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.approved.len(), 1);
    assert!(outcome.denied.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn non_executable_hidden_and_subdir_skipped() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    write_script(&dir, "10-noexec", "exit 2\n", false);
    write_script(&dir, ".hidden", "exit 2\n", true);
    // 子目录（即使名字排在前面且内含脚本）不参与执行。
    let sub = dir.join("05-sub");
    std::fs::create_dir(&sub).unwrap();
    write_script(&sub, "inner", "exit 2\n", true);
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.approved.len(), 1);
}

/// symlink 是 stow/nix 式部署的常见安装方式，必须跟随。
#[cfg(unix)]
#[tokio::test]
async fn symlink_hook_is_followed() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    let real = write_script(tmp.path(), "real-guard", "exit 2\n", true);
    std::os::unix::fs::symlink(&real, dir.join("10-link")).unwrap();
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.denied.len(), 1);
}

/// 破损 symlink（目标不存在）跳过而非整批失败。
#[cfg(unix)]
#[tokio::test]
async fn broken_symlink_is_skipped() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    std::os::unix::fs::symlink(tmp.path().join("nonexistent"), dir.join("10-broken")).unwrap();
    write_script(&dir, "20-guard", "exit 2\n", true);
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(
        outcome.denied.len(),
        1,
        "guard after broken symlink must still run"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn hook_timeout_fails_open() {
    let tmp = tempdir();
    let script = write_script(tmp.path(), "slow", "sleep 5\n", true);
    let started = std::time::Instant::now();
    let verdict = run_one_hook(
        "slow",
        &script,
        b"{}",
        POINT_PRE_TOOL_USE,
        tmp.path(),
        tmp.path(),
        "sess_t",
        Duration::from_millis(200),
    )
    .await;
    assert_eq!(verdict, Verdict::Allow);
    assert!(started.elapsed() < Duration::from_secs(3));
}

/// 超时按进程组强杀：hook 的后裔（独立 sleep）也要一起死。
/// 不用固定墙钟等后裔 spawn——throttled 机器（后台调度策略下的开发
/// 机）上 sh 启动可能耗掉数秒。改为轮询 pidfile 确认后裔已 spawn
/// （超时给足 10s），再验证连坐：hook 被 timeout 强杀时后裔同组陪葬。
#[cfg(unix)]
#[tokio::test]
async fn timeout_kills_process_group() {
    let tmp = tempdir();
    let pidfile = tmp.path().join("child.pid");
    let script = write_script(
        tmp.path(),
        "spawner",
        &format!("sleep 60 & echo $! > {}; wait\n", pidfile.display()),
        true,
    );
    let data = tmp.path().to_path_buf();
    let gate = tokio::spawn(async move {
        run_one_hook(
            "spawner",
            &script,
            b"{}",
            POINT_PRE_TOOL_USE,
            &data,
            &data,
            "sess_t",
            Duration::from_secs(8),
        )
        .await
    });
    // 轮询等后裔 spawn（throttled 机器上 sh 启动可达数秒，全套并行更慢），
    // 确认后等超时强杀。预算 6.5s：够 throttled 启动，又不拖长本 case。
    let mut spawned = false;
    for _ in 0..65 {
        if pidfile.exists() {
            spawned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(spawned, "descendant did not spawn within 6.5s");
    let verdict = gate.await.unwrap();
    assert_eq!(verdict, Verdict::Allow);
    let pid = std::fs::read_to_string(&pidfile).unwrap();
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap()
        .success();
    assert!(!alive, "descendant must be killed with the process group");
}

/// 后裔继续持有 stderr 管道（不见 EOF）时，已写出的否决原因不丢。
#[cfg(unix)]
#[tokio::test]
async fn deny_reason_survives_descendant_holding_stderr() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    write_script(
        &dir,
        "10-guard",
        "echo 'real reason' >&2; sleep 30 >&2 2>&1 & exit 2\n",
        true,
    );
    let started = std::time::Instant::now();
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.denied.len(), 1);
    assert_eq!(outcome.denied[0].1, "[hook:10-guard] real reason");
    // drain 宽限（2s）会到期，但不能更久。
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// cancel 生效时：当前 hook 立即让位，剩余 call 全部 flush 进 approved
/// （下游持同一 token 在执行前拦下）。
#[cfg(unix)]
#[tokio::test]
async fn cancel_flushes_remaining_calls() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    write_script(&dir, "10-slow", "sleep 30\n", true);
    let cancel = CancellationToken::new();
    let cancel2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel2.cancel();
    });
    let started = std::time::Instant::now();
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell"), call("c2", "read")],
        &cancel,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(outcome.approved.len(), 2, "remaining calls flushed ungated");
    assert!(outcome.denied.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn stdin_payload_and_env() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    let dump = tmp.path().join("stdin.json");
    let envdump = tmp.path().join("env.txt");
    write_script(
        &dir,
        "10-dump",
        &format!(
            "cat > {}; printf '%s|%s|%s|%s|%s' \"$YOMI_HOOK_EVENT\" \"$YOMI_SESSION_ID\" \"$YOMI_DATA_DIR\" \"$YOMI_EVENT\" \"$YOMI_STATE_DIR\" > {}; exit 0\n",
            dump.display(),
            envdump.display()
        ),
        true,
    );
    let calls = [call("c1", "shell")];
    let outcome = run_pre_tool_use(tmp.path(), "sess_abc", tmp.path(), &calls, &no_cancel()).await;
    assert_eq!(outcome.approved.len(), 1);

    let payload: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&dump).unwrap()).unwrap();
    assert_eq!(payload["session_id"], "sess_abc");
    assert_eq!(payload["cwd"], tmp.path().to_string_lossy().as_ref());
    assert_eq!(payload["hook_event_name"], "pre_tool_use");
    assert_eq!(payload["tool_name"], "shell");
    assert_eq!(payload["tool_input"], calls[0].arguments);

    let env = std::fs::read_to_string(&envdump).unwrap();
    assert_eq!(
        env,
        format!(
            "pre_tool_use|sess_abc|{0}|pre_tool_use|{0}/state/hooks/pre_tool_use/10-dump",
            tmp.path().display()
        )
    );
    // state 目录已按 YOMI_STATE_DIR 惰性创建。
    assert!(tmp.path().join("state/hooks/pre_tool_use/10-dump").is_dir());
}

#[cfg(unix)]
#[tokio::test]
async fn multiple_calls_independent() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    // 只否决 shell 工具：过滤下沉到脚本自身的示范。锚定相邻字段——
    // payload 字段序由 PreToolUseInput 结构体定义保证（tool_name 紧邻
    // tool_input），避免 tool_input 内容里的巧合子串误判。
    write_script(
        &dir,
        "10-shell-guard",
        "grep -q '\"tool_name\":\"shell\",\"tool_input\"' && { echo no >&2; exit 2; }; exit 0\n",
        true,
    );
    let outcome = run_pre_tool_use(
        tmp.path(),
        "sess_t",
        tmp.path(),
        &[call("c1", "shell"), call("c2", "read")],
        &no_cancel(),
    )
    .await;
    assert_eq!(outcome.approved.len(), 1);
    assert_eq!(outcome.approved[0].name, "read");
    assert_eq!(outcome.denied.len(), 1);
    assert_eq!(outcome.denied[0].0.name, "shell");
}

#[test]
fn truncate_reason_caps_long_text() {
    let short = "reason";
    assert_eq!(truncate_reason(short), short);
    let long = "x".repeat(MAX_REASON_CHARS + 100);
    let truncated = truncate_reason(&long);
    assert_eq!(truncated.chars().count(), MAX_REASON_CHARS + 1); // +1 为省略号
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_point_runs_in_order_and_delivers_contract() {
    let tmp = tempdir();
    let dir = point_dir(tmp.path(), POINT_DAEMON_UP);
    std::fs::create_dir_all(&dir).unwrap();
    let order = tmp.path().join("order.txt");
    write_script(
        &dir,
        "20-second",
        &format!(
            "echo second >> {}; cat > \"$YOMI_STATE_DIR/stdin.json\"; exit 0\n",
            order.display()
        ),
        true,
    );
    write_script(
        &dir,
        "10-first",
        &format!(
            "echo first >> {}; printf '%s|%s' \"$YOMI_EVENT\" \"${{YOMI_SESSION_ID:-unset}}\" > \"$YOMI_STATE_DIR/env\"; pwd > \"$YOMI_STATE_DIR/pwd\"; exit 0\n",
            order.display()
        ),
        true,
    );
    write_script(&dir, "30-off", "exit 0\n", false); // 无执行位：跳过
    run_daemon_point(tmp.path(), POINT_DAEMON_UP).await;

    // 字典序串行；无执行位的 30-off 未参与。
    assert_eq!(std::fs::read_to_string(&order).unwrap(), "first\nsecond\n");
    // env 契约：YOMI_EVENT=point；YOMI_SESSION_ID 显式移除（无会话语义）。
    let env =
        std::fs::read_to_string(tmp.path().join("state/hooks/daemon_up/10-first/env")).unwrap();
    assert_eq!(env, "daemon_up|unset");
    // 进程 cwd = 数据目录（不只是 payload 里的 cwd 字段）。pwd 是物理
    // 路径，macOS 上 /var → /private/var，比 canonicalize 后的形式。
    let pwd =
        std::fs::read_to_string(tmp.path().join("state/hooks/daemon_up/10-first/pwd")).unwrap();
    assert_eq!(
        pwd.trim(),
        std::fs::canonicalize(tmp.path())
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    // stdin 精简契约：event/cwd，无 session_id。
    let payload: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            tmp.path()
                .join("state/hooks/daemon_up/20-second/stdin.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["event"], "daemon_up");
    assert_eq!(payload["cwd"], tmp.path().to_string_lossy().as_ref());
    assert!(payload.get("session_id").is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_point_failure_does_not_break_chain() {
    let tmp = tempdir();
    let dir = point_dir(tmp.path(), POINT_DAEMON_DOWN);
    std::fs::create_dir_all(&dir).unwrap();
    let ran = tmp.path().join("ran.txt");
    write_script(&dir, "10-boom", "echo why >&2\nexit 3\n", true);
    write_script(
        &dir,
        "20-next",
        &format!("echo next >> {}; exit 0\n", ran.display()),
        true,
    );
    run_daemon_point(tmp.path(), POINT_DAEMON_DOWN).await;
    // 通知型语义：前者非零只留痕，不中断后续脚本。
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), "next\n");
}

/// 防残留是 daemon hook 的关键契约：父进程带着残留 `YOMI_SESSION_ID`
/// 时（daemon 从 hook/工具环境里被拉起的场景），子进程必须读不到——
/// `inject_child_env(None)` 是 `env_remove` 而非不设置。不清除则脚本读到
/// 残留值，断言必炸。
#[cfg(unix)]
#[tokio::test]
async fn daemon_point_removes_stale_session_env() {
    std::env::set_var("YOMI_SESSION_ID", "sess_stale");
    std::env::set_var("YOMI_HOOK_EVENT", "pre_tool_use");
    let tmp = tempdir();
    let dir = point_dir(tmp.path(), POINT_DAEMON_UP);
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "10-env",
        "printf '%s|%s' \"${YOMI_SESSION_ID:-unset}\" \"${YOMI_HOOK_EVENT:-unset}\" > \"$YOMI_STATE_DIR/env\"; exit 0\n",
        true,
    );
    run_daemon_point(tmp.path(), POINT_DAEMON_UP).await;
    std::env::remove_var("YOMI_SESSION_ID");
    std::env::remove_var("YOMI_HOOK_EVENT");
    let env = std::fs::read_to_string(tmp.path().join("state/hooks/daemon_up/10-env/env")).unwrap();
    assert_eq!(
        env, "unset|unset",
        "stale YOMI_SESSION_ID and YOMI_HOOK_EVENT must both be removed"
    );
}

/// 目录形态 hook（`<名>/run`）：与 tools 同约定——排序/state 目录按
/// 条目名（目录名而非 `run`），`dirname "$0"` 即包目录可带伴生文件；
/// 否决语义与文件形态一致；无执行位 `run` 的目录跳过。
#[cfg(unix)]
#[tokio::test]
async fn directory_form_hook_runs_and_denies() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    // 目录形态：20-guard/run + 伴生文件 patterns.txt。
    let pkg = dir.join("20-guard");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("patterns.txt"), "rm -rf").unwrap();
    write_script(
        &pkg,
        "run",
        "cat \"$(dirname \"$0\")/patterns.txt\" > \"$YOMI_STATE_DIR/companion\"\necho denied-by-pkg >&2\nexit 2\n",
        true,
    );
    // 无执行位 run 的目录：开关关，跳过。
    let off = dir.join("30-off");
    std::fs::create_dir_all(&off).unwrap();
    write_script(&off, "run", "exit 0\n", false);
    let calls = [call("c1", "shell")];
    let outcome = run_pre_tool_use(tmp.path(), "sess_x", tmp.path(), &calls, &no_cancel()).await;
    assert!(outcome.approved.is_empty());
    assert_eq!(outcome.denied.len(), 1, "dir-form hook must deny");
    assert!(outcome.denied[0].1.contains("denied-by-pkg"));
    // state 目录按目录名寻址；伴生文件经包目录引用。
    let companion = std::fs::read_to_string(
        tmp.path()
            .join("state/hooks/pre_tool_use/20-guard/companion"),
    )
    .unwrap();
    assert_eq!(companion, "rm -rf");
}

/// 文件与目录形态混挂：按条目名字典序交错执行。
#[cfg(unix)]
#[tokio::test]
async fn file_and_dir_forms_interleave_by_entry_name() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    let order = tmp.path().join("order.txt");
    let pkg = dir.join("20-pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    write_script(
        &pkg,
        "run",
        &format!("echo pkg >> {}; exit 0\n", order.display()),
        true,
    );
    write_script(
        &dir,
        "10-file",
        &format!("echo file >> {}; exit 0\n", order.display()),
        true,
    );
    let calls = [call("c1", "shell")];
    let outcome = run_pre_tool_use(tmp.path(), "sess_x", tmp.path(), &calls, &no_cancel()).await;
    assert_eq!(outcome.approved.len(), 1);
    assert_eq!(std::fs::read_to_string(&order).unwrap(), "file\npkg\n");
}

/// 符号链接形态全跟随：point 下挂指向目录的链接（stow 部署形态），
/// 目录形态照常生效，state 目录按链接条目名寻址。
#[cfg(unix)]
#[tokio::test]
async fn symlink_to_dir_form_is_followed() {
    let tmp = tempdir();
    let dir = point_dir_of(tmp.path());
    let real = tmp.path().join("elsewhere/pkg");
    std::fs::create_dir_all(&real).unwrap();
    write_script(
        &real,
        "run",
        "echo linked >> \"$YOMI_STATE_DIR/ran\"; exit 0\n",
        true,
    );
    std::os::unix::fs::symlink(&real, dir.join("10-link")).unwrap();
    let calls = [call("c1", "shell")];
    let outcome = run_pre_tool_use(tmp.path(), "sess_x", tmp.path(), &calls, &no_cancel()).await;
    assert_eq!(outcome.approved.len(), 1);
    // 目录形态经符号链接生效；state 目录按链接条目名（10-link）寻址。
    let ran =
        std::fs::read_to_string(tmp.path().join("state/hooks/pre_tool_use/10-link/ran")).unwrap();
    assert_eq!(ran, "linked\n");
}

// ── run_session_point（turn_start/turn_end 通知点）────────────────────

/// 会话级通知点：字典序串行、payload 原样送达、env 契约（`YOMI_EVENT`=
/// point、`YOMI_SESSION_ID` 注入、`YOMI_HOOK_EVENT` 显式移除）、进程
/// cwd = 会话工作目录（区别于数据目录）。
#[cfg(unix)]
#[tokio::test]
async fn session_point_runs_in_order_and_delivers_contract() {
    let data = tempdir();
    let work = tempdir();
    let dir = point_dir(data.path(), POINT_TURN_START);
    std::fs::create_dir_all(&dir).unwrap();
    let order = data.path().join("order.txt");
    write_script(
        &dir,
        "20-second",
        &format!(
            "echo second >> {}; cat > \"$YOMI_STATE_DIR/stdin.json\"; exit 0\n",
            order.display()
        ),
        true,
    );
    write_script(
        &dir,
        "10-first",
        &format!(
            "echo first >> {}; printf '%s|%s|%s' \"$YOMI_EVENT\" \"${{YOMI_HOOK_EVENT:-unset}}\" \"$YOMI_SESSION_ID\" > \"$YOMI_STATE_DIR/env\"; pwd > \"$YOMI_STATE_DIR/pwd\"; exit 0\n",
            order.display()
        ),
        true,
    );
    write_script(&dir, "30-off", "exit 0\n", false); // 无执行位：跳过

    let payload = serde_json::to_vec(&TurnStartInput {
        v: crate::utils::env::SPAWN_CONTRACT_VERSION,
        session_id: "sess_t1".to_string(),
        cwd: work.path().to_string_lossy().into_owned(),
        hook_event_name: POINT_TURN_START,
        user_msg_id: "msg_42".to_string(),
        is_steer: false,
        input_preview: "hello".to_string(),
    })
    .unwrap();
    run_session_point(
        data.path(),
        POINT_TURN_START,
        "sess_t1",
        work.path(),
        &payload,
    )
    .await;

    assert_eq!(std::fs::read_to_string(&order).unwrap(), "first\nsecond\n");
    let env =
        std::fs::read_to_string(data.path().join("state/hooks/turn_start/10-first/env")).unwrap();
    assert_eq!(env, "turn_start|unset|sess_t1");
    // 进程 cwd = 会话工作目录（macOS /var → /private/var，比 canonicalize）。
    let pwd =
        std::fs::read_to_string(data.path().join("state/hooks/turn_start/10-first/pwd")).unwrap();
    assert_eq!(
        pwd.trim(),
        std::fs::canonicalize(work.path())
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    // payload 原样送达每条 hook。
    let got: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            data.path()
                .join("state/hooks/turn_start/20-second/stdin.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(got["hook_event_name"], "turn_start");
    assert_eq!(got["user_msg_id"], "msg_42");
    assert_eq!(got["session_id"], "sess_t1");
    assert_eq!(got["cwd"], work.path().to_string_lossy().as_ref());
    assert_eq!(got["is_steer"], false);
    assert_eq!(got["input_preview"], "hello");
}

/// 通知型语义：前者非零只留痕，不中断后续脚本（fail-open，无短路）。
#[cfg(unix)]
#[tokio::test]
async fn session_point_failure_does_not_break_chain() {
    let tmp = tempdir();
    let dir = point_dir(tmp.path(), POINT_TURN_END);
    std::fs::create_dir_all(&dir).unwrap();
    let ran = tmp.path().join("ran.txt");
    write_script(&dir, "10-boom", "echo why >&2\nexit 3\n", true);
    write_script(
        &dir,
        "20-next",
        &format!("echo next >> {}; exit 0\n", ran.display()),
        true,
    );
    run_session_point(tmp.path(), POINT_TURN_END, "sess_t", tmp.path(), b"{}").await;
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), "next\n");
}

/// 目录不存在/为空 = 无操作（agent 热路径上不得因此失败）。
#[tokio::test]
async fn session_point_missing_dir_is_noop() {
    let tmp = tempdir();
    run_session_point(tmp.path(), POINT_TURN_END, "sess_t", tmp.path(), b"{}").await;
}

/// 单条超时被强杀、不阻塞后续（直接用短超时跑底层 runner）。
#[cfg(unix)]
#[tokio::test]
async fn session_point_timeout_kills_and_continues() {
    let tmp = tempdir();
    let slow = write_script(tmp.path(), "slow", "sleep 5\n", true);
    let started = std::time::Instant::now();
    run_one_notify_hook(
        "slow",
        &slow,
        b"{}",
        POINT_TURN_END,
        tmp.path(),
        tmp.path(),
        Some("sess_t"),
        Duration::from_millis(200),
        None,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(3));
}

/// 可取消通知点：在跑脚本被立即终止，后续脚本不再启动，会话锁随即释放。
#[cfg(unix)]
#[tokio::test]
async fn session_notify_cancels_in_flight_hook_and_skips_rest() {
    let data = tempdir();
    let dir = point_dir(data.path(), POINT_POST_TOOL_USE);
    std::fs::create_dir_all(&dir).unwrap();
    let started = data.path().join("started");
    let second_ran = data.path().join("second_ran");
    write_script(
        &dir,
        "10-slow",
        &format!("touch {}; sleep 5\n", started.display()),
        true,
    );
    write_script(
        &dir,
        "20-next",
        &format!("touch {}\n", second_ran.display()),
        true,
    );

    let cancel = CancellationToken::new();
    let watcher = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        })
    };
    let t0 = std::time::Instant::now();
    run_session_notify(
        data.path(),
        POINT_POST_TOOL_USE,
        "sess_cancel",
        data.path(),
        || serde_json::json!({}),
        Some(&cancel),
    )
    .await;
    watcher.await.unwrap();

    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "cancel must kill hook"
    );
    assert!(!second_ran.exists(), "remaining hooks skipped after cancel");
    // 会话锁已释放：先直接断言锁可立即获取（`run_session_notify` 返回时 `_chain` 已 drop）。
    // 后续跑 `20-next` 的 timeout 预算还需覆盖 spawn/shell/touch，全量并发测试下 500ms 易抖动误报。
    let chain_lock = session_chain_lock("sess_cancel");
    drop(
        chain_lock
            .try_lock()
            .expect("session lock released after cancel"),
    );
    std::fs::remove_file(dir.join("10-slow")).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        run_session_point(
            data.path(),
            POINT_POST_TOOL_USE,
            "sess_cancel",
            data.path(),
            b"{}",
        ),
    )
    .await
    .expect("second hook should finish within 5s");
    assert!(second_ran.exists());
}

/// `turn_end` payload 序列化契约：`error` 仅 failed 时出现（`skip_serializing_if`）。
#[test]
fn turn_end_payload_omits_error_unless_failed() {
    let mk = |stop_reason: &str, error: Option<String>| TurnEndInput {
        v: crate::utils::env::SPAWN_CONTRACT_VERSION,
        session_id: "s".to_string(),
        cwd: "w".to_string(),
        hook_event_name: POINT_TURN_END,
        user_msg_id: "m".to_string(),
        stop_reason: stop_reason.to_string(),
        duration_ms: 3,
        iterations: 1,
        error,
    };
    let ok = serde_json::to_value(mk("completed", None)).unwrap();
    assert!(ok.get("error").is_none());
    let failed = serde_json::to_value(mk("failed", Some("boom".to_string()))).unwrap();
    assert_eq!(failed["error"], "boom");
}

/// 同 session 的链串行是结构保证（2026-09-21 评审 M2 根治）：两个
/// 并发 `run_session_point` 持同一 `session_id` 时必须先后跑完；不同
/// `session_id` 必须真并发（不被锁串成排队）。
#[cfg(unix)]
#[tokio::test]
async fn session_point_chains_serialize_per_session_only() {
    let tmp = tempdir();
    let dir = point_dir(tmp.path(), POINT_TURN_END);
    std::fs::create_dir_all(&dir).unwrap();
    let log = tmp.path().join("chain.log");
    write_script(
        &dir,
        "10-slow",
        &format!(
            "echo \"start $YOMI_SESSION_ID\" >> {}; sleep 1; echo \"end $YOMI_SESSION_ID\" >> {}; exit 0\n",
            log.display(),
            log.display()
        ),
        true,
    );

    // 同 session：两条链并发发起，日志必须 start,end,start,end 有序。
    let (d, w) = (tmp.path().to_path_buf(), tmp.path().to_path_buf());
    let (d2, w2) = (d.clone(), w.clone());
    let (a, b) = tokio::join!(
        tokio::spawn(async move {
            run_session_point(&d, POINT_TURN_END, "sess_same", &w, b"{}").await;
        }),
        tokio::spawn(async move {
            run_session_point(&d2, POINT_TURN_END, "sess_same", &w2, b"{}").await;
        }),
    );
    a.unwrap();
    b.unwrap();
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "start sess_same",
            "end sess_same",
            "start sess_same",
            "end sess_same"
        ],
        "same-session chains must not interleave"
    );

    // 不同 session：B 的 start 必须出现在 A 的 end 之前（真并发）。
    std::fs::remove_file(&log).unwrap();
    let (d, w) = (tmp.path().to_path_buf(), tmp.path().to_path_buf());
    let (d2, w2) = (d.clone(), w.clone());
    let (a, b) = tokio::join!(
        tokio::spawn(async move {
            run_session_point(&d, POINT_TURN_END, "sess_a", &w, b"{}").await;
        }),
        tokio::spawn(async move {
            run_session_point(&d2, POINT_TURN_END, "sess_b", &w2, b"{}").await;
        }),
    );
    a.unwrap();
    b.unwrap();
    let text = std::fs::read_to_string(&log).unwrap();
    // 只断言两链时间段**重叠**（跨 session 不串行化是本测试的实质）；
    // 不断言先后次序——tokio::join 不保证 spawn 顺序，满负载下后 spawn
    // 的链先拿到执行，次序断言会成偶发假败（连续两次在 just ci 下复现）。
    let pos = |s: &str| {
        (
            text.find(&format!("start {s}")).unwrap(),
            text.find(&format!("end {s}")).unwrap(),
        )
    };
    let (a_start, a_end) = pos("sess_a");
    let (b_start, b_end) = pos("sess_b");
    assert!(
        a_start < b_end && b_start < a_end,
        "different sessions must run concurrently: {text}"
    );
}

// ── post_tool_use / pre_compact 通知点（契约与 fail-open）──────────────────

#[test]
fn post_tool_use_and_pre_compact_wire_shape() {
    let post = serde_json::to_value(PostToolUseInput {
        v: crate::utils::env::SPAWN_CONTRACT_VERSION,
        session_id: "sess_1".to_string(),
        cwd: "/work".to_string(),
        hook_event_name: POINT_POST_TOOL_USE,
        tool_call_id: "call_1".to_string(),
        tool_name: "web_search".to_string(),
        tool_input: serde_json::json!({"query": "rust"}),
        tool_output_preview: "HEAD...".to_string(),
        is_error: false,
        duration_ms: 42,
        truncated: true,
        full_output_path: Some("/data/spill.txt".to_string()),
    })
    .unwrap();
    assert_eq!(post["v"], 1);
    assert_eq!(post["hook_event_name"], "post_tool_use");
    assert_eq!(post["tool_call_id"], "call_1");
    assert_eq!(post["tool_name"], "web_search");
    assert_eq!(post["tool_input"]["query"], "rust");
    assert_eq!(post["tool_output_preview"], "HEAD...");
    assert_eq!(post["is_error"], false);
    assert_eq!(post["duration_ms"], 42);
    assert_eq!(post["truncated"], true);
    assert_eq!(post["full_output_path"], "/data/spill.txt");

    let no_spill = serde_json::to_value(PostToolUseInput {
        v: crate::utils::env::SPAWN_CONTRACT_VERSION,
        session_id: "sess_1".to_string(),
        cwd: "/work".to_string(),
        hook_event_name: POINT_POST_TOOL_USE,
        tool_call_id: "call_2".to_string(),
        tool_name: "read".to_string(),
        tool_input: serde_json::json!({}),
        tool_output_preview: "ok".to_string(),
        is_error: false,
        duration_ms: 1,
        truncated: false,
        full_output_path: None,
    })
    .unwrap();
    assert!(no_spill.get("full_output_path").is_none());

    let pre = serde_json::to_value(PreCompactInput {
        v: crate::utils::env::SPAWN_CONTRACT_VERSION,
        session_id: "sess_1".to_string(),
        cwd: "/work".to_string(),
        hook_event_name: POINT_PRE_COMPACT,
        trigger: crate::hook::CompactTrigger::Auto,
        estimated_tokens: 180_000,
        threshold: 179_200,
    })
    .unwrap();
    assert_eq!(pre["v"], 1);
    assert_eq!(pre["hook_event_name"], "pre_compact");
    assert_eq!(pre["trigger"], "auto");
    assert_eq!(pre["estimated_tokens"], 180_000);
    assert_eq!(pre["threshold"], 179_200);
}

/// 新通知点走同一 `run_session_point` 语义：前一条故障不短路，stdin
/// JSON 原样送达，`YOMI_EVENT` 为触发点名。
#[cfg(unix)]
#[tokio::test]
async fn run_session_notify_delivers_payload_and_fails_open() {
    let data = tempdir();
    let work = tempdir();
    let dir = point_dir(data.path(), POINT_POST_TOOL_USE);
    std::fs::create_dir_all(&dir).unwrap();
    write_script(&dir, "05-boom", "echo nope >&2; exit 3\n", true);
    write_script(
        &dir,
        "10-record",
        "cat > \"$YOMI_STATE_DIR/stdin.json\"; printf '%s' \"$YOMI_EVENT\" > \"$YOMI_STATE_DIR/event\"\n",
        true,
    );

    let payload = PostToolUseInput {
        v: crate::utils::env::SPAWN_CONTRACT_VERSION,
        session_id: "sess_nt".to_string(),
        cwd: work.path().to_string_lossy().into_owned(),
        hook_event_name: POINT_POST_TOOL_USE,
        tool_call_id: "call_grep".to_string(),
        tool_name: "grep".to_string(),
        tool_input: serde_json::json!({"pattern": "foo"}),
        tool_output_preview: "foo.rs:1:foo".to_string(),
        is_error: false,
        duration_ms: 7,
        truncated: false,
        full_output_path: None,
    };
    run_session_notify(
        data.path(),
        POINT_POST_TOOL_USE,
        "sess_nt",
        work.path(),
        || payload,
        None,
    )
    .await;

    let state = data.path().join("state/hooks/post_tool_use/10-record");
    let got: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.join("stdin.json")).unwrap()).unwrap();
    assert_eq!(got["hook_event_name"], "post_tool_use");
    assert_eq!(got["tool_name"], "grep");
    assert_eq!(got["tool_input"]["pattern"], "foo");
    assert_eq!(
        std::fs::read_to_string(state.join("event")).unwrap(),
        "post_tool_use"
    );
}
