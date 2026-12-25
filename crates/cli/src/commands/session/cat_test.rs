use super::*;
use clap::Parser;
use kernel::storage::NewSession;
use kernel::types::{Message, MessageId, SessionId};
use std::path::PathBuf;
use tempfile::TempDir;

fn write_log(dir: &Path, sid: &str, msgs: &[Message]) -> PathBuf {
    let p = transcript_path(dir, sid);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let body: Vec<String> = msgs
        .iter()
        .map(|m| serde_json::to_string(m).unwrap())
        .collect();
    std::fs::write(&p, body.join("\n") + "\n").unwrap();
    p
}

fn args_from(argv: &[&str]) -> CatArgs {
    match crate::Args::try_parse_from(argv.iter().map(|s| s.to_string())) {
        Ok(a) => match a.command {
            Some(crate::Commands::Session(s)) => match s.command {
                crate::SessionsCommands::Cat(c) => c,
                _ => panic!("expected cat subcommand"),
            },
            _ => panic!("expected session command"),
        },
        Err(e) => panic!("clap parse failed for {argv:?}: {e}"),
    }
}

fn try_cat(argv: &[&str]) -> std::result::Result<CatArgs, clap::Error> {
    crate::Args::try_parse_from(argv.iter().map(|s| s.to_string())).map(|a| match a.command {
        Some(crate::Commands::Session(s)) => match s.command {
            crate::SessionsCommands::Cat(c) => c,
            _ => panic!("not cat"),
        },
        _ => panic!("not session"),
    })
}

#[tokio::test]
async fn cat_windows_filters_and_existence() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_cat_w";
    let msgs: Vec<Message> = (0..40)
        .map(|i| Message::user(format!("msg-{i:02}")))
        .collect();
    write_log(tmp.path(), sid, &msgs);

    // Default last 30 (seq 11..=40 -> msg-10..=msg-39)
    let a = args_from(&["yomi", "session", "cat", sid]);
    let w = resolve_window(&a).unwrap();
    let out = run_with(
        tmp.path(),
        sid,
        w,
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out.contains("msg-10") && out.contains("msg-39"));
    assert!(!out.contains("msg-09") && !out.contains("msg-40"));

    // --around 20 --context 2 -> seq 18..=22 -> msg-17..=msg-21
    let a2 = args_from(&[
        "yomi",
        "session",
        "cat",
        sid,
        "--around",
        "20",
        "--context",
        "2",
    ]);
    let out2 = run_with(
        tmp.path(),
        sid,
        resolve_window(&a2).unwrap(),
        &a2,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out2.contains("msg-17") && out2.contains("msg-21"));
    assert!(!out2.contains("msg-16") && !out2.contains("msg-22"));

    // --role user excludes assistant; --role tool includes tool without --tools
    let sid_r = "sess_cat_roles";
    let mut am = Message::assistant("assistant-say");
    am.tool_calls = Some(vec![kernel::types::ToolCall {
        id: "tc1".into(),
        name: "shell".into(),
        arguments: serde_json::json!({"command": "echo hi"}),
        signature: None,
    }]);
    write_log(
        tmp.path(),
        sid_r,
        &[
            Message::user("user-say"),
            am,
            Message::tool_result(MessageId::new(), "tc1", "tool-say"),
        ],
    );
    let at = args_from(&["yomi", "session", "cat", sid_r, "--role", "tool"]);
    let outt = run_with(
        tmp.path(),
        sid_r,
        resolve_window(&at).unwrap(),
        &at,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(
        outt.contains("tool-say") && !outt.contains("user-say") && !outt.contains("assistant-say")
    );

    // --json shortcut maps to OutFormat::Json
    let aj = args_from(&["yomi", "session", "cat", sid, "--json"]);
    let outj = run_with(
        tmp.path(),
        sid,
        resolve_window(&aj).unwrap(),
        &aj,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(&outj).unwrap();
    assert_eq!(v["session_id"], sid);
    assert_eq!(v["shown"], 30);

    // Out-of-range window exits 0 with explicit explanation
    let ao = args_from(&["yomi", "session", "cat", sid, "--from", "999"]);
    let outo = run_with(
        tmp.path(),
        sid,
        resolve_window(&ao).unwrap(),
        &ao,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(outo.contains("matched=0 shown=0") && !outo.trim().is_empty());
}

#[tokio::test]
async fn cat_existence_rules_with_and_without_db() {
    let tmp = TempDir::new().unwrap();
    // Neither db nor jsonl -> Err
    let a = args_from(&["yomi", "session", "cat", "sess_missing"]);
    assert!(run_with(
        tmp.path(),
        "sess_missing",
        resolve_window(&a).unwrap(),
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH
    )
    .await
    .is_err());

    // DB record without JSONL -> Ok, empty transcript message
    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let sid = SessionId::from("sess_db_only".to_string());
    storage
        .session_store()
        .create(NewSession::new(sid.clone()))
        .await
        .unwrap();
    storage
        .session_store()
        .update_title(&sid, "DB Only Title")
        .await
        .unwrap();

    let out = run_with(
        tmp.path(),
        sid.as_str(),
        WindowSpec::Tail(30),
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out.contains("total=0") && out.contains("matched=0") && out.contains("end "));
    let aj = args_from(&["yomi", "session", "cat", "--json"]);
    let jout = run_with(
        tmp.path(),
        sid.as_str(),
        WindowSpec::Tail(30),
        &aj,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(&jout).unwrap();
    assert_eq!(v["title"], "DB Only Title");
    assert_eq!(v["total"], 0);

    // JSONL present but DB unreadable (point data_dir at dir without db after moving jsonl)
    let tmp2 = TempDir::new().unwrap();
    write_log(
        tmp2.path(),
        "sess_file_only",
        &[Message::user("file-only-token")],
    );
    let out2 = run_with(
        tmp2.path(),
        "sess_file_only",
        WindowSpec::Tail(30),
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out2.contains("file-only-token"));

    // Directory pointer resolution is read-only and honors dir
    let work = tmp.path().join("proj");
    std::fs::create_dir_all(&work).unwrap();
    let work_c = work.canonicalize().unwrap();
    let tmp3 = TempDir::new().unwrap();
    let ro = crate::storage::AppStorage::new_read_only(tmp3.path());
    assert!(ro.load_session(&work_c).await.unwrap().is_none());
    assert!(!tmp3.path().join("app_data").exists());
    let rw = crate::storage::AppStorage::new(tmp.path()).unwrap();
    rw.save_session(&work_c, "sess_ptr_1").await.unwrap();
    let resolved = super::super::resolve_session_id_in(tmp.path(), &work_c, None)
        .await
        .unwrap();
    assert_eq!(resolved, "sess_ptr_1");
    assert_eq!(
        super::super::resolve_session_id_in(tmp.path(), &work_c, Some("sess_explicit".into()))
            .await
            .unwrap(),
        "sess_explicit"
    );
}

#[test]
fn cat_clap_rejections_and_value_errors_exit_2() {
    for argv in [
        vec!["yomi", "session", "cat", "sess_x", "-s", "sess_x"],
        vec!["yomi", "session", "cat", "--line", "3"],
        vec!["yomi", "session", "cat", "--raw"],
        vec!["yomi", "session", "cat", "--tail", "5", "--from", "2"],
        vec!["yomi", "session", "cat", "--tail", "5", "--around", "3"],
        vec!["yomi", "session", "cat", "--from", "2", "--around", "3"],
        vec!["yomi", "session", "cat", "--context", "2"],
        vec!["yomi", "session", "cat", "--to", "5"],
        vec!["yomi", "session", "cat", "--max-bytes", "1999"],
        vec!["yomi", "session", "cat", "--item-bytes", "99"],
        vec!["yomi", "session", "cat", "--grep", " "],
        vec!["yomi", "session", "cat", "--tail", "0"],
        vec!["yomi", "session", "cat", "--role", "bogus"],
        vec!["yomi", "session", "cat", "--format", "yaml"],
        vec!["yomi", "session", "cat", "--json", "--format", "jsonl"],
    ] {
        let err = try_cat(&argv)
            .err()
            .unwrap_or_else(|| panic!("must reject {argv:?}"));
        assert_eq!(err.exit_code(), 2, "{argv:?}");
    }

    // --max-bytes 0 and --item-bytes 0 accepted
    assert!(try_cat(&[
        "yomi",
        "session",
        "cat",
        "--max-bytes",
        "0",
        "--item-bytes",
        "0"
    ])
    .is_ok());

    // from > to is a runtime clap InvalidValue (exit code 2)
    let a = args_from(&["yomi", "session", "cat", "--from", "10", "--to", "3"]);
    let err = resolve_window(&a).unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);

    // extreme values do not overflow
    let huge = args_from(&[
        "yomi",
        "session",
        "cat",
        "--around",
        &usize::MAX.to_string(),
        "--context",
        &usize::MAX.to_string(),
    ]);
    assert!(resolve_window(&huge).is_ok());
}

#[tokio::test]
async fn cat_next_command_round_trips_via_clap_parser() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_roundtrip";
    let mut lines = Vec::new();
    let mut am = Message::assistant("");
    am.tool_calls = Some(
        (0..40)
            .map(|i| kernel::types::ToolCall {
                id: format!("rt{i}"),
                name: "shell".into(),
                arguments: serde_json::json!({"command": "ls"}),
                signature: None,
            })
            .collect(),
    );
    lines.push(serde_json::to_string(&am).unwrap());
    for i in 0..40 {
        let body = format!("row {i} unique-tok-{i} {}", "内容🙂\"\\".repeat(500));
        lines.push(
            serde_json::to_string(&Message::tool_result(
                MessageId::new(),
                format!("rt{i}"),
                body,
            ))
            .unwrap(),
        );
    }
    let p = transcript_path(tmp.path(), sid);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, lines.join("\n") + "\n").unwrap();

    let a = args_from(&[
        "yomi",
        "session",
        "cat",
        sid,
        "--tools",
        "--from",
        "1",
        "--max-bytes",
        "6000",
    ]);
    let w = resolve_window(&a).unwrap();
    let out = run_with(
        tmp.path(),
        sid,
        w,
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out.len() <= 6000);
    let last = out.lines().last().unwrap();
    assert!(last.starts_with("yomi session cat "), "last line: {last}");

    // Parse the emitted command line with the real clap parser and re-run.
    let argv: Vec<String> = last.split_whitespace().map(str::to_string).collect();
    let parsed = crate::Args::try_parse_from(&argv).expect("emitted command must parse");
    let Some(crate::Commands::Session(s)) = parsed.command else {
        panic!("expected session")
    };
    let crate::SessionsCommands::Cat(c2) = s.command else {
        panic!("expected cat")
    };
    assert_eq!(c2.session_id.as_deref(), Some(sid));
    let w2 = resolve_window(&c2).unwrap();
    let mut j_opts = c2.clone();
    j_opts.format = OutFormat::Json;
    let j2 = run_with(
        tmp.path(),
        sid,
        w2,
        &j_opts,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    let v2: serde_json::Value = serde_json::from_str(&j2).unwrap();
    let replay_seqs: std::collections::BTreeSet<u64> = v2["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["seq"].as_u64().unwrap())
        .collect();
    // Compare against original window's omitted set: run original args in JSON mode.
    let mut j1_opts = a.clone();
    j1_opts.format = OutFormat::Json;
    let j1 = run_with(
        tmp.path(),
        sid,
        w,
        &j1_opts,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    let v1: serde_json::Value = serde_json::from_str(&j1).unwrap();
    let shown1: std::collections::BTreeSet<usize> = v1["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["seq"].as_u64().unwrap() as usize)
        .collect();
    let omitted_ranges = v1["omitted_ranges"].as_array().unwrap();
    assert!(
        !omitted_ranges.is_empty(),
        "budget 6000 must omit some messages: {j1}"
    );
    let mut expected_omitted = std::collections::BTreeSet::new();
    for r in omitted_ranges {
        let arr = r.as_array().unwrap();
        for x in arr[0].as_u64().unwrap() as usize..=arr[1].as_u64().unwrap() as usize {
            expected_omitted.insert(x);
        }
    }
    assert!(j2.len() <= c2.max_bytes);
    assert!(!replay_seqs.is_empty(), "replay must return messages");
    let replay_usize: std::collections::BTreeSet<usize> =
        replay_seqs.iter().map(|s| *s as usize).collect();
    assert!(
        replay_usize.is_subset(&expected_omitted),
        "replay seqs {replay_usize:?} must come from omitted {expected_omitted:?}"
    );
    assert!(
        replay_usize.is_disjoint(&shown1),
        "replay must not overlap shown messages"
    );
}

#[tokio::test]
async fn corrupt_db_with_missing_jsonl_reports_db_error_not_session_not_found() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("yomi.db"),
        b"not a sqlite database at all \x00\x01\x02",
    )
    .unwrap();
    let a = args_from(&["yomi", "session", "cat", "sess_any_id"]);
    let err = run_with(
        tmp.path(),
        "sess_any_id",
        WindowSpec::Tail(30),
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        !msg.contains("session not found"),
        "DB corruption must not be misreported as missing session: {msg}"
    );

    let s_err = crate::commands::session::search::run_with(
        tmp.path(),
        None,
        &crate::commands::session::search::SearchArgs {
            query: "x".into(),
            session: Some("sess_any_id".into()),
            origin: Vec::new(),
            parent: None,
            limit: 10,
            snippets: 3,
            verbose: false,
            format: crate::commands::session::TextJsonFormat::Text,
            json: false,
            include_self: false,
        },
    )
    .await
    .unwrap_err();
    match s_err {
        crate::commands::session::search::SearchFail::Runtime(e) => {
            assert!(
                !format!("{e:#}").contains("session not found"),
                "search -s corrupt db misreported: {e:#}"
            );
        }
        crate::commands::session::search::SearchFail::Usage(e) => {
            panic!("expected runtime error, got usage {e}")
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cat_on_disk_control_char_filename_respects_budget() {
    let tmp = TempDir::new().unwrap();
    let sid = "\u{1}".repeat(249); // 249 + 6 (.jsonl) = 255 bytes filename
    let msgs: Vec<Message> = (0..30)
        .map(|i| Message::user(format!("u{i} {}", "x".repeat(100))))
        .collect();
    write_log(tmp.path(), &sid, &msgs);
    for fmt in [OutFormat::Text, OutFormat::Json, OutFormat::Jsonl] {
        let a = args_from(&[
            "yomi",
            "session",
            "cat",
            "--format",
            match fmt {
                OutFormat::Text => "text",
                OutFormat::Json => "json",
                OutFormat::Jsonl => "jsonl",
            },
            "--max-bytes",
            "2000",
        ]);
        let out = run_with(
            tmp.path(),
            &sid,
            WindowSpec::Around {
                seq: 15,
                context: 5,
            },
            &a,
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
        )
        .await
        .unwrap();
        assert!(out.len() <= 2000, "{fmt:?} got {}", out.len());
        match fmt {
            OutFormat::Json => {
                let _: serde_json::Value = serde_json::from_str(&out).unwrap();
            }
            OutFormat::Jsonl => {
                for l in out.lines() {
                    let _: serde_json::Value = serde_json::from_str(l).unwrap();
                }
            }
            OutFormat::Text => {}
        }
    }
}

#[tokio::test]
async fn corrupt_db_with_existing_jsonl_still_reads_transcript() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("yomi.db"),
        b"not a sqlite database \x00\x01",
    )
    .unwrap();
    write_log(
        tmp.path(),
        "sess_jsonl_only",
        &[Message::user("jsonl survives corrupt db")],
    );
    let a = args_from(&["yomi", "session", "cat", "sess_jsonl_only"]);
    let out = run_with(
        tmp.path(),
        "sess_jsonl_only",
        WindowSpec::Tail(30),
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out.contains("jsonl survives corrupt db"), "{out}");
}

#[tokio::test]
async fn cat_db_open_failure_includes_underlying_reason_and_orphan_rules() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("yomi.db");
    std::fs::write(
        &db_path,
        b"not a sqlite database header at all \x00\x01\x02\x03",
    )
    .unwrap();

    if let Err(open_e) = kernel::storage::open_read_only_session_store(tmp.path()).await {
        let cause = format!("{open_e:#}");
        let a = args_from(&["yomi", "session", "cat", "sess_missing_jsonl"]);
        let err = run_with(
            tmp.path(),
            "sess_missing_jsonl",
            WindowSpec::Tail(30),
            &a,
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
        )
        .await
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(!chain.contains("session not found"), "{chain}");
        assert!(
            chain.contains(&cause)
                || cause
                    .split(": ")
                    .next()
                    .is_some_and(|head| chain.contains(head) && chain.len() > 120),
            "error must carry underlying open cause ({cause}), got: {chain}"
        );
    }

    // Orphan JSONL with readable DB that has no row -> exit 0 and reads content.
    let tmp2 = TempDir::new().unwrap();
    let storage = kernel::storage::StorageSet::open(tmp2.path())
        .await
        .unwrap();
    drop(storage);
    write_log(
        tmp2.path(),
        "sess_orphan_only_jsonl",
        &[Message::user("orphan_body_token")],
    );
    let ao = args_from(&["yomi", "session", "cat", "sess_orphan_only_jsonl"]);
    let out = run_with(
        tmp2.path(),
        "sess_orphan_only_jsonl",
        WindowSpec::Tail(30),
        &ao,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out.contains("orphan_body_token"), "{out}");

    // Neither file nor db row -> error names session and hints list/search.
    let err_nf = run_with(
        tmp2.path(),
        "sess_definitely_absent",
        WindowSpec::Tail(30),
        &ao,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap_err();
    let m_nf = format!("{err_nf:#}");
    assert!(
        m_nf.contains("session not found: sess_definitely_absent"),
        "{m_nf}"
    );
    assert!(m_nf.contains("session list"), "{m_nf}");
}

#[cfg(unix)]
#[tokio::test]
async fn cat_unopenable_db_file_permission_includes_open_cause() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    drop(storage);
    let db = tmp.path().join("yomi.db");
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o000)).unwrap();
    if let Err(open_e) = kernel::storage::open_read_only_session_store(tmp.path()).await {
        let cause = format!("{open_e:#}");
        let a = args_from(&["yomi", "session", "cat", "sess_perm_missing"]);
        let err = run_with(
            tmp.path(),
            "sess_perm_missing",
            WindowSpec::Tail(30),
            &a,
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
        )
        .await
        .unwrap_err();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
        let chain = format!("{err:#}");
        assert!(!chain.contains("session not found"), "{chain}");
        assert!(chain.contains(&cause), "expected cause {cause} in {chain}");
    } else {
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[tokio::test]
async fn cat_run_with_honors_outer_limit_param() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_cat_outer_cfg";
    let msgs: Vec<Message> = (0..20)
        .map(|i| Message::user(format!("m{i} {}", "z".repeat(1_800))))
        .collect();
    write_log(tmp.path(), sid, &msgs);
    let a = args_from(&[
        "yomi",
        "session",
        "cat",
        sid,
        "--from",
        "1",
        "--to",
        "20",
        "--max-bytes",
        "0",
    ]);
    let w = resolve_window(&a).unwrap();
    let natural = run_with(tmp.path(), sid, w, &a, 1_000_000).await.unwrap();
    assert!(
        natural.len() > 30_000 && natural.len() < 40_000,
        "len={}",
        natural.len()
    );
    let out_default = run_with(
        tmp.path(),
        sid,
        w,
        &a,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(
        out_default.starts_with("warn output exceeds 30000B outer shell limit"),
        "{out_default:.120}"
    );
    let out_raised = run_with(tmp.path(), sid, w, &a, 40_000).await.unwrap();
    assert!(
        !out_raised.starts_with("warn "),
        "40K outer limit should not warn: {out_raised:.120}"
    );
}
