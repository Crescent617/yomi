use super::{clean_stream, format_background_result, read_segment, RunOutcome, ShellTool, Tool};
use crate::tools::format_shell_message;
use std::ffi::OsStr;
use std::path::Path;
use tokio::io::BufReader;

/// 测试用的结局构造。
fn done(code: i32) -> RunOutcome {
    RunOutcome::Exited { code }
}

fn timed_out() -> RunOutcome {
    RunOutcome::TimedOut
}

fn cancelled() -> RunOutcome {
    RunOutcome::Cancelled
}

#[test]
fn background_shell_messages_include_task_id_once() {
    let (result, keep_log) =
        format_background_result(Ok(done(0)), Path::new("/tmp/task.log"), "hello", 1000);

    // 放得下就不留日志文件，文案里也就不给路径。
    assert!(!keep_log, "short output needs no log file");
    assert_eq!(
        format_shell_message("sh_123", result),
        "[From Shell: sh_123] [exit code: 0]\n[output]\nhello"
    );
}

#[test]
fn format_background_result_states_the_outcome() {
    let status = |outcome| format_background_result(Ok(outcome), Path::new("t.log"), "o", 1000).0;
    assert_eq!(status(done(0)), "[exit code: 0]\n[output]\no");
    assert_eq!(status(done(7)), "[exit code: 7]\n[output]\no");
    assert_eq!(
        status(RunOutcome::Signalled { signal: 9 }),
        "[killed by signal 9]\n[output]\no"
    );
    assert_eq!(status(timed_out()), "[timed out]\n[output]\no");
    assert_eq!(status(cancelled()), "[cancelled]\n[output]\no");
}

#[test]
fn format_background_error_result() {
    assert_eq!(
        format_background_result(
            Err("process unavailable".to_string()),
            Path::new("task.log"),
            "",
            1000,
        ),
        (
            "[failed: process unavailable]\n[No output]".to_string(),
            false
        )
    );
}

#[test]
fn format_background_empty_output() {
    assert_eq!(
        format_background_result(Ok(done(0)), Path::new("task.log"), "", 1000,),
        ("[exit code: 0]\n[No output]".to_string(), false)
    );
}

#[test]
fn format_background_truncates_long_output() {
    let output = "a".repeat(5000);
    let (result, keep_log) =
        format_background_result(Ok(done(0)), Path::new("task.log"), &output, 200);

    // 渲染截断了就要留日志，并把路径给出来。
    assert!(keep_log);
    assert!(result.contains("[truncated]"));
    assert!(result.starts_with("[exit code: 0] · Log file: task.log\n[output]\n"));
    assert!(result.len() <= 200, "结果不超预算: {}", result.len());
}

#[test]
fn build_command_disables_interactive_prompters() {
    let cmd = ShellTool::build_command(
        "true",
        Path::new("/tmp"),
        "sess_test",
        Some(Path::new("/data")),
    );
    let env = |key: &str| {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == OsStr::new(key))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    };

    assert_eq!(env("GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
    assert_eq!(env("SSH_ASKPASS_REQUIRE").as_deref(), Some("never"));
    assert_eq!(env("GIT_PAGER").as_deref(), Some("cat"));
    assert_eq!(env("YOMI_SESSION_ID").as_deref(), Some("sess_test"));
    assert_eq!(env("YOMI_DATA_DIR").as_deref(), Some("/data"));

    // GIT_SSH_COMMAND is only injected when the user hasn't set their own.
    match std::env::var("GIT_SSH_COMMAND") {
        Ok(user_value) => {
            assert!(
                env("GIT_SSH_COMMAND").is_none() || env("GIT_SSH_COMMAND") == Some(user_value),
                "user GIT_SSH_COMMAND must not be overridden"
            );
        }
        Err(_) => {
            assert_eq!(
                env("GIT_SSH_COMMAND").as_deref(),
                Some("ssh -oBatchMode=yes")
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_command_cannot_open_controlling_tty() {
    // setsid（由 spawn_in_new_tree 建立）detaches the child from the
    // controlling terminal, so opening /dev/tty fails — this is what makes
    // sudo/ssh/gpg fail fast instead of blocking on a hidden password prompt.
    let mut cmd =
        ShellTool::build_command("echo x < /dev/tty", Path::new("/tmp"), "sess_test", None);
    let (child, _tree) = crate::utils::process::spawn_in_new_tree(&mut cmd).unwrap();
    let output = child.wait_with_output().await.unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("/dev/tty"), "unexpected stderr: {stderr}");
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_command_reads_eof_on_stdin() {
    let mut cmd = ShellTool::build_command(
        "read line; echo \"got:[$line]\"",
        Path::new("/tmp"),
        "sess_test",
        None,
    );
    let (child, _tree) = crate::utils::process::spawn_in_new_tree(&mut cmd).unwrap();
    let output = child.wait_with_output().await.unwrap();

    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "got:[]");
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_command_runs_normally() {
    let mut cmd = ShellTool::build_command("echo hello", Path::new("/tmp"), "sess_test", None);
    let (child, _tree) = crate::utils::process::spawn_in_new_tree(&mut cmd).unwrap();
    let output = child.wait_with_output().await.unwrap();

    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hello");
}

#[tokio::test]
async fn finish_sync_keeps_partial_output_on_timeout() {
    // 超时不再丢输出：进程死了，日志里的内容照样交回模型。
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("yomi_sh-x.log");
    tokio::fs::write(&log, "[stderr] error TS2322: bad type\n")
        .await
        .unwrap();

    let out = ShellTool::finish_sync(dir.path(), &log, Ok(Ok(timed_out())), 4000)
        .await
        .unwrap();
    let text = out.text_content();
    assert!(text.contains("error TS2322"), "{text}");
    assert!(text.contains("[timed out]"), "{text}");
}

#[tokio::test]
async fn finish_sync_notes_log_file_when_truncated() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("yomi_sh-x.log");
    tokio::fs::write(&log, "a".repeat(5000)).await.unwrap();

    let out = ShellTool::finish_sync(dir.path(), &log, Ok(Ok(done(0))), 500)
        .await
        .unwrap();
    let text = out.text_content();
    assert!(text.contains("[truncated]"), "{text}");
    assert!(text.contains("Log file:"), "{text}");
    assert!(text.contains("exit code: 0"), "{text}");
}

#[test]
fn desc_and_schema_quote_the_real_limits() {
    // 文档里的数字来自常量：改常量不更新文档，这条会红。
    let tool = ShellTool::new();
    let desc = crate::tools::Tool::desc(&tool);
    let schema = crate::tools::Tool::schema(&tool);
    let front = super::FRONT_WAIT.as_secs().to_string();
    let lifetime = super::SYNC_DEFAULT_LIFETIME.as_secs().to_string();
    assert!(desc.contains(&front), "desc: {desc}");
    let timeout_desc = schema["properties"]["timeout"]["description"]
        .as_str()
        .unwrap()
        .to_string();
    // 寿命上限数字来自常量：改常量不更新文档，这条会红。
    assert!(timeout_desc.contains(&lifetime), "{timeout_desc}");
}

#[test]
fn desc_is_platform_independent() {
    let tool = ShellTool::new();
    let desc = crate::tools::Tool::desc(&tool);
    // 解释器路径/种类走 base prompt 的 Environment 段，desc 保持静态。
    assert!(desc.contains("shell command"), "desc: {desc}");
    assert!(desc.contains("background"), "desc: {desc}");
    assert!(
        desc.contains(crate::tools::ASYNC_LAUNCH_GUIDE),
        "desc: {desc}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn exec_sync_image_marker_attaches_image() {
    // 协议见 utils::image_marker：marker 独占一行即随结果回传图片，
    // 相对路径按本次调用的工作目录解析。
    let dir = tempfile::TempDir::new().unwrap();
    let png = crate::utils::image::test_utils::noisy_png(16, 16);
    tokio::fs::write(dir.path().join("shot.png"), &png)
        .await
        .unwrap();

    let tool = ShellTool::new();
    let ctx = crate::tools::ToolExecCtx::new("call_1", dir.path(), "sess_test");
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"command": "echo yomi://image/shot.png"}),
        ctx,
    )
    .await
    .unwrap();

    assert!(out.success(), "{}", out.text_content());
    let text = out.text_content();
    let abs = dir.path().join("shot.png");
    assert!(
        text.contains(&format!(
            "[Image: {} | Size: {} bytes]",
            abs.display(),
            png.len()
        )),
        "{text}"
    );
    assert!(text.contains("exit code: 0"), "{text}");
    assert!(out.contents.iter().any(|b| b.is_image()), "{text}");
}

#[cfg(unix)]
#[tokio::test]
async fn exec_sync_without_marker_has_no_image_block() {
    let dir = tempfile::TempDir::new().unwrap();
    let tool = ShellTool::new();
    let ctx = crate::tools::ToolExecCtx::new("call_1", dir.path(), "sess_test");
    let out = crate::tools::Tool::exec(&tool, serde_json::json!({"command": "echo plain"}), ctx)
        .await
        .unwrap();

    assert!(out.success());
    assert!(!out.contents.iter().any(|b| b.is_image()));
    assert!(out.text_content().contains("plain"));
}

#[cfg(unix)]
#[tokio::test]
async fn exec_sync_marker_survives_text_truncation() {
    // marker 提取在文本截断之前：输出噪声把文本顶到截断，行尾 marker
    // 仍应交出图片 block。
    let dir = tempfile::TempDir::new().unwrap();
    let png = crate::utils::image::test_utils::noisy_png(16, 16);
    tokio::fs::write(dir.path().join("shot.png"), &png)
        .await
        .unwrap();

    let tool = ShellTool::new();
    let mut ctx = crate::tools::ToolExecCtx::new("call_1", dir.path(), "sess_test");
    ctx.max_tool_output_length = 1000;
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"command": "python3 -c \"print('a'*5000)\"; echo yomi://image/shot.png"}),
        ctx,
    )
    .await
    .unwrap();

    assert!(out.success(), "{}", out.text_content());
    assert!(
        out.contents.iter().any(|b| b.is_image()),
        "{}",
        out.text_content()
    );
    assert!(
        out.text_content().len() <= 1200,
        "{}",
        out.text_content().len()
    );
}

#[test]
fn clean_stream_collapses_carriage_return_frames() {
    // 进度条每帧用 \r 回车重画：只留最后一帧。
    assert_eq!(clean_stream("10%\r55%\r100%\n"), "100%\n");
    // CRLF 常规行不受影响。
    assert_eq!(clean_stream("a\r\nb\r\n"), "a\nb\n");
    // ANSI 一并去掉。
    assert_eq!(clean_stream("\u{1b}[31mred\u{1b}[0m"), "red");
}

#[tokio::test(start_paused = true)]
async fn exec_sync_detaches_to_background_after_front_wait() {
    // 时钟被暂停：300s 前台等待瞬间到期，而子进程还在真实世界里跑 →
    // 走转后台分支。返回里必须给出 task 信息，且 tracker 记上了一笔。
    use crate::agent::BackgroundTaskKind;
    use crate::types::SessionId;
    use std::sync::Arc;

    let tracker = Arc::new(crate::agent::BgTaskTracker::default());
    let tool = ShellTool::new().with_ctx(super::ShellToolCtx::new(
        Some(crate::comms::InputBus::new()),
        Arc::clone(&tracker),
        std::env::temp_dir(),
        None,
    ));

    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", "sess_detach");
    ctx.max_tool_output_length = 1000;
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"command": "sleep 5; echo done"}),
        ctx,
    )
    .await
    .unwrap();

    let text = out.text_content();
    assert!(text.contains("detached to background"), "{text}");
    assert!(text.contains("Output file:"), "{text}");
    assert_eq!(
        tracker.count(
            &SessionId::from("sess_detach".to_string()),
            BackgroundTaskKind::Shell
        ),
        1
    );
}

/// sync 前台等待期收到 user steer：立即转后台，工具返回「moved to
/// background」；命令继续跑，结果稍后以 steer 送回会话。内部 steer
/// （后台结果回信等非用户消息）不触发转后台。
#[tokio::test]
async fn exec_sync_hands_off_on_user_steer() {
    use crate::agent::{AgentInput, BackgroundTaskKind};
    use crate::comms::Mailbox;
    use crate::types::{ContentBlock, SessionId};
    use std::sync::Arc;
    use std::time::Duration;

    let tracker = Arc::new(crate::agent::BgTaskTracker::default());
    let bus = crate::comms::InputBus::new();
    let session = SessionId::from("sess_steer_handoff".to_string());
    let mut subscriber = bus.subscribe_all();
    let mailbox = Arc::new(Mailbox::new());
    let tool = ShellTool::new().with_ctx(super::ShellToolCtx::new(
        Some(bus.clone()),
        Arc::clone(&tracker),
        std::env::temp_dir(),
        Some(mailbox.clone()),
    ));

    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", session.as_str());
    ctx.max_tool_output_length = 1000;
    let tool_a = tool.clone();
    let exec = tokio::spawn(async move {
        crate::tools::Tool::exec(
            &tool_a,
            serde_json::json!({"command": "sleep 2; echo steer-done"}),
            ctx,
        )
        .await
    });

    // 等工具进入前台等待，先投一条内部 steer：不得触发转后台。
    tokio::time::sleep(Duration::from_millis(300)).await;
    mailbox
        .push(AgentInput::steer(vec![ContentBlock::Text {
            text: "internal note".into(),
        }]))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !exec.is_finished(),
        "non-user steer must not hand off sync shell"
    );

    mailbox
        .push(AgentInput::user_steer(vec![ContentBlock::Text {
            text: "user urgent".into(),
        }]))
        .await;

    let out = tokio::time::timeout(Duration::from_secs(10), exec)
        .await
        .expect("user steer must release sync wait")
        .unwrap()
        .unwrap();
    let text = out.text_content();
    assert!(
        text.contains("moved to background on a user steer"),
        "{text}"
    );
    assert_eq!(tracker.count(&session, BackgroundTaskKind::Shell), 1);

    // 命令继续跑完，结果以普通 steer 送回（真实时间的 sleep，兜一层超时）。
    let (target, input) = tokio::time::timeout(Duration::from_secs(10), subscriber.recv())
        .await
        .expect("result steer must arrive")
        .unwrap();
    assert_eq!(target, session);
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected result steer");
    };
    let result_text: String = content.iter().filter_map(|b| b.as_text()).collect();
    assert!(
        result_text.contains("steer-done"),
        "result steer must carry command output: {result_text}"
    );

    // 显式短寿命（< 前台等待上限）也不挡 steer 转后台：插话就该立刻让出前台，
    // 剩余寿命内命令跑完照样回投结果。
    let mut ctx = crate::tools::ToolExecCtx::new("call_2", "/tmp", session.as_str());
    ctx.max_tool_output_length = 1000;
    let tool = tool.clone();
    let exec = tokio::spawn(async move {
        crate::tools::Tool::exec(
            &tool,
            serde_json::json!({"command": "sleep 2; echo short-done", "timeout": 60}),
            ctx,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    mailbox
        .push(AgentInput::user_steer(vec![ContentBlock::Text {
            text: "user urgent again".into(),
        }]))
        .await;
    let out = tokio::time::timeout(Duration::from_secs(10), exec)
        .await
        .expect("user steer must release sync wait on short lifetime")
        .unwrap()
        .unwrap();
    assert!(
        out.text_content()
            .contains("moved to background on a user steer"),
        "{}",
        out.text_content()
    );
    let (target, input) = tokio::time::timeout(Duration::from_secs(10), subscriber.recv())
        .await
        .expect("short-lifetime result steer must arrive")
        .unwrap();
    assert_eq!(target, session);
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected result steer");
    };
    let result_text: String = content.iter().filter_map(|b| b.as_text()).collect();
    assert!(
        result_text.contains("short-done"),
        "result steer must carry command output: {result_text}"
    );
}

/// `set_cwd` 切换会话工作目录；命令内的 `cd` 只对该命令生效，不跨
/// 调用泄漏。执行器把当前工作目录注入 `ctx.working_dir`——单测里用
/// `anchor` 模拟注入值。
#[tokio::test]
async fn set_cwd_drives_shell_start_and_cd_does_not_leak() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let shell = ShellTool::new().with_ctx(super::ShellToolCtx::new(
        None,
        Arc::new(crate::agent::BgTaskTracker::default()),
        std::env::temp_dir(),
        None,
    ));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let store: std::sync::Arc<dyn crate::storage::SessionStore> =
        std::sync::Arc::new(crate::storage::SqliteSessionStore::new(pool));
    store
        .create(crate::storage::NewSession::new(
            crate::types::SessionId::from("sess_x".to_string()),
        ))
        .await
        .unwrap();
    let set_cwd = crate::tools::SetCwdTool::new(crate::cwd::SessionCwds::new(Some(store)));
    let anchor = dir.path().to_path_buf();

    // anchor = 执行器注入的当前工作目录（生产里来自 SessionCwds 快照）。
    let exec_shell = |session: &str, anchor: &std::path::Path, command: &str| {
        let shell = shell.clone();
        let anchor = anchor.to_path_buf();
        let command = command.to_string();
        let session = session.to_string();
        async move {
            crate::tools::Tool::exec(
                &shell,
                serde_json::json!({"command": command}),
                crate::tools::ToolExecCtx::new("call_sh", anchor, session),
            )
            .await
            .unwrap()
            .text_content()
        }
    };

    // 断言用目录名片段，避开 macOS /var ↔ /private/var 符号链接前缀差异。
    let anchor_name = anchor.file_name().unwrap().to_string_lossy().to_string();
    let sub = sub.canonicalize().unwrap();
    let pwd0 = exec_shell("sess_x", &anchor, "pwd").await;
    assert!(pwd0.contains(&anchor_name), "{pwd0}");
    crate::tools::Tool::exec(
        &set_cwd,
        serde_json::json!({"path": sub.to_string_lossy()}),
        crate::tools::ToolExecCtx::new("call_cd", anchor.clone(), "sess_x".to_string()),
    )
    .await
    .unwrap();
    // 执行器下一批注入的已是 set_cwd 后的目录。
    let pwd1 = exec_shell("sess_x", &sub, "pwd").await;
    assert!(pwd1.contains("sub"), "{pwd1}");

    // 命令内 cd 正常生效（同命令内），但不泄漏到下一条。
    let back = anchor.display().to_string();
    let pwd2 = exec_shell("sess_x", &sub, &format!("cd {back:?} && pwd")).await;
    assert!(pwd2.contains(&anchor_name), "{pwd2}");
    let pwd3 = exec_shell("sess_x", &sub, "pwd").await;
    assert!(pwd3.contains("sub"), "{pwd3}");

    // 其他会话的注入值不受 sess_x 的 set_cwd 影响。
    let pwd4 = exec_shell("sess_y", &anchor, "pwd").await;
    assert!(pwd4.contains(&anchor_name), "{pwd4}");
}

/// 端到端：非 UTF-8 输出（二进制、GBK 文本）不能让整条流停摆。
/// 用 `lines()` 读的实现会在这里挂死到寿命上限。
#[tokio::test]
async fn exec_sync_survives_non_utf8_output() {
    let tool = ShellTool::new();
    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", "sess_bytes");
    ctx.max_tool_output_length = 4000;
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::tools::Tool::exec(
            &tool,
            serde_json::json!({"command": "printf '\\377\\376ok\\n'"}),
            ctx,
        ),
    )
    .await
    .expect("non-utf8 output must not stall the stream")
    .unwrap();

    assert!(out.text_content().contains("ok"), "{}", out.text_content());
}

/// 单段读取：长行被上限切开，短行仍按换行成段（顺序与内容不变）。
#[tokio::test]
async fn read_segment_caps_long_lines_and_keeps_short_ones_whole() {
    let mut payload = b"short\nand a long one: ".to_vec();
    payload.extend(std::iter::repeat_n(b'a', super::MAX_SEGMENT_BYTES * 3 + 17));
    let mut reader = BufReader::new(&payload[..]);
    let mut buf = Vec::new();
    let mut segments = Vec::new();
    loop {
        let len = read_segment(&mut reader, &mut buf).await.unwrap();
        if len == 0 {
            break;
        }
        assert!(len <= super::MAX_SEGMENT_BYTES, "segment must stay bounded");
        segments.push(buf.clone());
    }
    assert_eq!(segments[0], b"short\n");
    assert_eq!(segments.iter().map(Vec::len).sum::<usize>(), payload.len());
    assert_eq!(segments.concat(), payload);
}

/// 端到端：不换行的巨行（`base64 -w0`、`printf` 刷一个大串）不能让内存
/// 随行长增长——旧实现把整行读进 `Vec` 再复制两三份。
#[cfg(unix)]
#[tokio::test]
async fn exec_sync_handles_one_huge_unterminated_line() {
    let tool = ShellTool::new();
    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", "sess_huge_line");
    ctx.max_tool_output_length = 4000;
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"command": "head -c 2000000 /dev/zero | tr '\\0' 'a'"}),
        ctx,
    );
    let out = tokio::time::timeout(std::time::Duration::from_secs(30), out)
        .await
        .expect("huge single-line output must not stall")
        .unwrap();

    let text = out.text_content();
    assert!(text.contains("aaaa"), "{text}");
    assert!(
        text.contains("Log file:"),
        "truncated output must point at the log: {text}"
    );
}

/// 端到端：`\r` 进度条在真实执行路径上被折叠（不是只测纯函数）。
#[tokio::test]
async fn exec_sync_collapses_carriage_returns_end_to_end() {
    let tool = ShellTool::new();
    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", "sess_cr");
    ctx.max_tool_output_length = 4000;
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"command": "printf 'progress 10%%\\rprogress 100%%\\n'"}),
        ctx,
    )
    .await
    .unwrap();

    let text = out.text_content();
    assert!(!text.contains('\r'), "CR must be folded: {text:?}");
    assert!(text.contains("progress 100%"), "{text}");
    assert!(!text.contains("progress 10%"), "{text}");
}

/// 端到端：超时不再丢输出——已产生的 stdout 必须交回，且结果标成错误。
#[tokio::test]
async fn exec_sync_timeout_keeps_partial_output() {
    let tool = ShellTool::new();
    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", "sess_timeout");
    ctx.max_tool_output_length = 4000;
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"command": "echo before-timeout; sleep 30", "timeout": 1}),
        ctx,
    )
    .await
    .unwrap();

    let text = out.text_content();
    assert!(text.contains("before-timeout"), "{text}");
    assert!(text.contains("[timed out]"), "{text}");
    assert!(out.is_error, "timeout must still be flagged as an error");
}

/// 端到端：转后台之后，完成结果真的以 Steer 送达会话（含 task id、退出码
/// 与命令输出）。只断言返回文案的测试在 `done` 被丢弃时也会全绿。
#[tokio::test(start_paused = true)]
async fn exec_sync_detach_delivers_result_as_steer() {
    use crate::comms::InputBus;
    use crate::types::SessionId;
    use std::sync::Arc;

    let bus = InputBus::new();
    let session = SessionId::from("sess_steer".to_string());
    let mut subscriber = bus.subscribe(session.clone());
    let tracker = Arc::new(crate::agent::BgTaskTracker::default());
    let tool = ShellTool::new().with_ctx(super::ShellToolCtx::new(
        Some(Arc::clone(&bus)),
        tracker,
        std::env::temp_dir(),
        None,
    ));

    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", "sess_steer");
    ctx.max_tool_output_length = 4000;
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"command": "sleep 1; echo detached-done"}),
        ctx,
    )
    .await
    .unwrap();
    assert!(out.text_content().contains("detached to background"));

    // 这里是真实时间（子进程的 sleep），所以用阻塞线程兜超时——暂停的
    // tokio 时钟会把 timeout 立即烧掉。注意不能用 spawn_blocking：
    // runtime teardown 会等它跑完，断言 1s 已赢、收尾却白等 20s。std
    // 线程 + try_recv 轮询代替：线程睡着不挡 teardown。
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let _fallback_thread = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(20));
        let _ = tx.send(());
    });
    let received = tokio::select! {
        message = subscriber.recv() => message,
        _ = async {
            loop {
                match rx.try_recv() {
                    Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        tokio::task::yield_now().await;
                    }
                }
            }
        } => None,
    };
    let (_, input) = received.expect("detached result must be delivered as a steer");
    let crate::agent::AgentInput::Steer {
        content: blocks, ..
    } = input
    else {
        panic!("expected a steer message");
    };
    let text: String = blocks
        .iter()
        .filter_map(|block| block.as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("[From Shell: sh-"), "{text}");
    assert!(text.contains("detached-done"), "{text}");
    assert!(text.contains("exit code: 0"), "{text}");
}

#[tokio::test]
async fn exec_sync_reports_signal_termination() {
    let tool = ShellTool::new();
    let mut ctx = crate::tools::ToolExecCtx::new("call_1", "/tmp", "sess_signal");
    ctx.max_tool_output_length = 4000;
    let out = crate::tools::Tool::exec(&tool, serde_json::json!({"command": "kill -9 $$"}), ctx)
        .await
        .unwrap();

    assert!(
        out.text_content().contains("killed by signal 9"),
        "{}",
        out.text_content()
    );
}

/// 日志本体是纯输出：截断读取只给头尾，不留 NUL 空洞。
#[tokio::test]
async fn read_log_body_takes_head_and_tail_without_padding() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("yomi_sh-x.log");
    let body = format!("{}MID{}", "a".repeat(4000), "z".repeat(4000));
    tokio::fs::write(&log, body).await.unwrap();

    let (text, cut) = super::read_log_body(&log, 500).await.unwrap();

    assert!(cut, "over-budget log must be reported as truncated");
    assert!(text.contains("[truncated]"), "{text}");
    assert!(text.starts_with('a'), "{text:.60}");
    assert!(text.trim_end().ends_with('z'), "{text:.60}");
    assert!(!text.contains('\0'), "short reads must not leak NUL bytes");
    assert!(
        text.len() <= 500 + 64,
        "head+tail must respect the budget, got {} bytes",
        text.len()
    );
}

/// 未截断的同步结果收尾时把日志删掉（避免敏感输出常驻）；被截断时保留，
/// 供 read 回查。
#[tokio::test]
async fn finish_sync_deletes_log_only_when_not_truncated() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("yomi_sh-a.log");
    tokio::fs::write(&log, "short output\n").await.unwrap();

    let out = ShellTool::finish_sync(dir.path(), &log, Ok(Ok(done(0))), 4000)
        .await
        .unwrap();
    assert!(out.text_content().contains("short output"));
    assert!(!log.exists(), "untruncated log must be cleaned up");

    let log = dir.path().join("yomi_sh-b.log");
    tokio::fs::write(&log, "a".repeat(5000)).await.unwrap();
    let out = ShellTool::finish_sync(dir.path(), &log, Ok(Ok(done(0))), 500)
        .await
        .unwrap();
    assert!(out.text_content().contains("Log file:"));
    assert!(
        log.exists(),
        "truncated log must be kept for follow-up reads"
    );
}

#[tokio::test]
async fn publish_run_result_keeps_log_when_shutting_down() {
    use crate::agent::{BackgroundShellTask, BackgroundTaskKind, BgTaskTracker};
    use crate::comms::InputBus;
    use crate::types::SessionId;
    use std::sync::Arc;

    for shutting_down in [false, true] {
        let dir = tempfile::TempDir::new().unwrap();
        let log = dir.path().join("output.log");
        tokio::fs::write(&log, "short output\n").await.unwrap();

        let tracker = Arc::new(BgTaskTracker::default());
        let session_id = SessionId::from("sess_bg".to_string());
        let task_id = format!("sh_test_{shutting_down}");
        let guard = tracker.start_shell(BackgroundShellTask {
            task_id: task_id.clone(),
            session_id: session_id.clone(),
            pid: 12345,
            command: "echo short output".to_string(),
            output_path: log.to_string_lossy().to_string(),
            started_at: chrono::Utc::now(),
        });
        if shutting_down {
            tracker.mark_shutting_down();
        }
        let done_handle = tokio::spawn(async { Ok(done(0)) });
        ShellTool::publish_run_result(
            InputBus::new(),
            session_id.clone(),
            super::ShellRun {
                task_id,
                pid: 12345,
                output_path: log.clone(),
                done: done_handle,
            },
            dir.path().to_path_buf(),
            16_000,
            guard,
        )
        .await;

        assert_eq!(
            log.exists(),
            shutting_down,
            "log retention mismatch for shutting_down={shutting_down}"
        );
        if shutting_down {
            assert_eq!(
                tokio::fs::read_to_string(&log).await.unwrap(),
                "short output\n"
            );
        }
        assert_eq!(
            tracker.count(&session_id, BackgroundTaskKind::Shell),
            0,
            "guard must be dropped after publishing"
        );
    }
}

/// 结局口径：被信号打死算错误（OOM / 外部 kill），普通非零退出不算。
#[test]
fn run_outcome_error_semantics() {
    let signal_death = RunOutcome::Signalled { signal: 9 };
    assert!(signal_death.is_error());
    assert_eq!(signal_death.headline(), "killed by signal 9");
    assert_eq!(done(0).headline(), "exit code: 0");
    assert!(!done(1).is_error(), "grep-style exit 1 is not a tool error");
    assert!(timed_out().is_error());
    assert!(cancelled().is_error());
}

/// 日志封顶：超限后停写并留一行说明，但队列照样排空（否则子进程被满
/// 管道卡住）。断言体积与说明行，而不是只看「没 panic」。
#[tokio::test]
async fn append_to_log_caps_size_and_keeps_draining() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("yomi_sh-cap.log");
    let file = crate::utils::spawn::open_log_file(&path).await.unwrap();

    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let writer = tokio::spawn(super::append_to_log(file, rx));
    let chunk = "x".repeat(1024 * 1024);
    let sent = (super::MAX_LOG_BYTES / (1024 * 1024)) as usize + 3;
    for _ in 0..sent {
        tx.send(chunk.clone()).await.unwrap();
    }
    drop(tx);
    writer.await.unwrap();

    let body = tokio::fs::read_to_string(&path).await.unwrap();
    assert!(body.contains("log capped at"), "cap note missing");
    assert!(
        body.len() as u64 >= super::MAX_LOG_BYTES,
        "cap must not cut in earlier: {} bytes",
        body.len()
    );
    assert!(
        body.len() as u64 <= super::MAX_LOG_BYTES + 128,
        "log must stop at the cap: {} bytes",
        body.len()
    );
}

/// 分段读取要保留跨段状态：多字节字符不被切开、`\r` 进度条只留最后一帧。
#[test]
fn stream_cleaner_keeps_cross_chunk_state() {
    // 多字节字符被 7 字节的切法拦腰截断：必须还原成完整的「中」，不能出
    // 现替换字符。
    let text = format!("{}结束\n", "中".repeat(4000));
    let mut cleaner = super::StreamCleaner::new();
    let mut out = String::new();
    for chunk in text.as_bytes().chunks(7) {
        out.push_str(&cleaner.push(chunk));
    }
    out.push_str(&cleaner.finish());
    assert!(
        !out.contains('\u{FFFD}'),
        "multibyte char was split: {out:.80}"
    );
    assert!(out.ends_with("结束\n"), "{out:.80}");
    assert_eq!(out.matches('中').count(), 4000);

    // 进度条跨段：每段都吐半帧再首尾相接会变成 `p:1p:2…`，这里只留最后
    // 一帧。
    let mut cleaner = super::StreamCleaner::new();
    let mut out = String::new();
    for i in 0..6000 {
        out.push_str(&cleaner.push(format!("p:{i}\r").as_bytes()));
    }
    out.push_str(&cleaner.push(b"\n"));
    out.push_str(&cleaner.finish());
    assert_eq!(out.trim_end_matches('\n'), "p:5999");
}

/// 读日志末尾：从中间切进去时丢掉被截断的首行，短行不拼半截。
#[tokio::test]
async fn read_log_tail_starts_at_a_line_boundary() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("yomi_sh-tail.log");
    let mut body = String::new();
    for i in 0..500 {
        use std::fmt::Write as _;
        writeln!(body, "line-{i:03}").unwrap();
    }
    tokio::fs::write(&log, &body).await.unwrap();

    let tail = super::read_log_tail(&log, 200).await.unwrap();
    assert!(tail.len() <= 200, "tail must stay bounded: {}", tail.len());
    // 首行必须完整：不能出现 `ne-451` 这种半截。
    assert!(tail.starts_with("line-"), "{tail:.40}");
    assert!(tail.ends_with("line-499\n"), "{tail:.40}");

    // 文件比上限小：整份返回。
    let whole = super::read_log_tail(&log, 100_000).await.unwrap();
    assert_eq!(whole, body);

    // 空日志没有可给的进展。
    tokio::fs::write(&log, "").await.unwrap();
    assert!(super::read_log_tail(&log, 200).await.is_none());
}

/// detach 文案带最后一段输出，且整体不超输出预算。
#[test]
fn detach_notice_includes_tail_within_budget() {
    use super::DetachReason;

    let path = Path::new("/tmp/yomi_sh-task.log");
    let notice =
        DetachReason::FrontWaitElapsed.notice("sh-1", 42, path, Some("building 9/10\n"), 4000);
    assert!(notice.contains("detached to background"), "{notice}");
    assert!(notice.contains("building 9/10"), "{notice}");

    // 没有输出时不硬凑一个空小节。
    let plain = DetachReason::FrontWaitElapsed.notice("sh-1", 42, path, None, 4000);
    assert!(!plain.contains("last output"), "{plain}");
    let blank = DetachReason::FrontWaitElapsed.notice("sh-1", 42, path, Some("  \n"), 4000);
    assert!(!blank.contains("last output"), "{blank}");

    // 预算连正文都放不下时不塞尾部：回给模型的是完整正文（含去处与提示），
    // 而不是半截输出。
    let tail = "x".repeat((super::DETACH_TAIL_BYTES).min(1000));
    let squeezed = DetachReason::FrontWaitElapsed.notice("sh-1", 42, path, Some(&tail), 300);
    assert!(
        !squeezed.contains("last output"),
        "got {} bytes",
        squeezed.len()
    );
    assert!(squeezed.contains("Output file:"), "{squeezed}");

    // 预算够时整条 notice 受上限约束（正文 + 分隔行 + 尾部）。
    let roomy = DetachReason::FrontWaitElapsed.notice("sh-1", 42, path, Some(&tail), 2000);
    assert!(roomy.len() <= 2000, "got {} bytes", roomy.len());
    assert!(roomy.contains("last output"), "{roomy}");

    // steer 场景口径：事实行 + 引导模型先处理用户消息。
    let steer = DetachReason::UserSteer.notice("sh-1", 42, path, None, 4000);
    assert!(
        steer.contains("moved to background on a user steer"),
        "{steer}"
    );
    assert!(steer.contains("Handle the user's message now"), "{steer}");
}

/// 日志读不出来（被外部删、temp 不可写）时如实说明，不当成「没有输出」。
#[tokio::test]
async fn finish_sync_reports_missing_log() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("yomi_sh-gone.log");

    let out = ShellTool::finish_sync(dir.path(), &log, Ok(Ok(done(0))), 4000)
        .await
        .unwrap();
    let text = out.text_content();
    assert!(text.contains("Output unavailable"), "{text}");
    assert!(text.contains("exit code: 0"), "{text}");
}

/// 截断后正文只剩头尾：中间的 `yomi://image/` 行仍要补收上来。
#[tokio::test]
async fn read_run_output_finds_markers_beyond_the_truncated_window() {
    let dir = tempfile::TempDir::new().unwrap();
    let png = crate::utils::image::test_utils::noisy_png(16, 16);
    tokio::fs::write(dir.path().join("mid.png"), &png)
        .await
        .unwrap();
    let log = dir.path().join("yomi_sh-mid.log");
    let body = format!(
        "{}\nyomi://image/mid.png\n{}",
        "a".repeat(4000),
        "z".repeat(4000)
    );
    tokio::fs::write(&log, body).await.unwrap();

    let (_, cut, images) = super::read_run_output(&log, dir.path(), 500)
        .await
        .expect("log readable");
    assert!(cut);
    assert_eq!(
        images.len(),
        1,
        "marker in the dropped middle must be collected"
    );
}

/// 同一张图的 marker 重复出现十次，不能把后面另一张图挤掉——去重按 marker
/// 行原文做，且只计新行。
#[tokio::test]
async fn markers_from_log_dedupes_repeated_markers() {
    let dir = tempfile::TempDir::new().unwrap();
    let png = crate::utils::image::test_utils::noisy_png(16, 16);
    for name in ["same.png", "other.png"] {
        tokio::fs::write(dir.path().join(name), &png).await.unwrap();
    }
    let log = dir.path().join("yomi_sh-dup.log");
    let mut body = "a".repeat(4000);
    for _ in 0..10 {
        body.push_str("\nyomi://image/same.png");
    }
    body.push_str("\nyomi://image/other.png\n");
    body.push_str(&"z".repeat(4000));
    tokio::fs::write(&log, body).await.unwrap();

    let (_, cut, images) = super::read_run_output(&log, dir.path(), 500)
        .await
        .expect("log readable");
    assert!(cut);
    assert_eq!(
        images.len(),
        2,
        "distinct images must both survive repeated markers"
    );
}

#[tokio::test]
async fn exec_ignores_unknown_args() {
    // args 里多出的键不影响执行（历史 transcript 可能带旧参数），不报错。
    let tool = ShellTool::new();
    let dir = tempfile::TempDir::new().unwrap();
    let ctx = crate::tools::ToolExecCtx::new("tc_t", dir.path(), "sess_test");
    let out = tool
        .exec(
            serde_json::json!({"command": "echo legacy", "interpreter": "python"}),
            ctx,
        )
        .await
        .unwrap();
    assert!(out.success(), "{}", out.text_content());
    assert!(
        out.text_content().contains("legacy"),
        "{}",
        out.text_content()
    );
}
