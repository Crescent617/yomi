use super::*;
use crate::commands::session::cat;
use clap::Parser;
use kernel::storage::NewSession;
use kernel::types::{Message, MessageId, SessionId, ToolCall};
use std::path::PathBuf;
use tempfile::TempDir;

fn sargs(q: &str) -> SearchArgs {
    SearchArgs {
        query: q.into(),
        session: None,
        origin: Vec::new(),
        parent: None,
        limit: 10,
        snippets: 3,
        verbose: false,
        format: TextJsonFormat::Text,
        json: false,
    }
}

fn write_jsonl(dir: &Path, sid: &str, msgs: &[Message]) -> PathBuf {
    let p = transcript_path(dir, sid);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let body: Vec<String> = msgs
        .iter()
        .map(|m| serde_json::to_string(m).unwrap())
        .collect();
    std::fs::write(&p, body.join("\n") + "\n").unwrap();
    p
}

fn call_cat_last_line(data_dir: &Path, search_text: &str) -> String {
    let last = search_text.lines().last().expect("non-empty output");
    assert!(
        last.starts_with("yomi session cat "),
        "last line must be pure command: {last}"
    );
    assert!(
        !last.contains("next:") && !last.contains('('),
        "no comment suffix: {last}"
    );
    let argv: Vec<String> = last.split_whitespace().map(str::to_string).collect();
    let parsed = crate::Args::try_parse_from(argv).expect("last line parses with clap");
    let Some(crate::Commands::Session(s)) = parsed.command else {
        panic!("expected session")
    };
    let crate::SessionsCommands::Cat(c) = s.command else {
        panic!("expected cat")
    };
    let sid = c
        .session_id
        .clone()
        .expect("next cmd has explicit session id");
    let w = cat::resolve_window(&c).unwrap();
    // Run synchronously via runtime handle (test is #[tokio::test] multi-thread or block_in_place)
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(cat::run_with(data_dir, &sid, w, &c))
    })
    .expect("cat from search last line succeeds")
}

#[tokio::test(flavor = "multi_thread")]
async fn search_filters_dir_origin_parent_and_db_failure_rules() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("da");
    let dir_b = tmp.path().join("db_dir");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let dir_a_c = dir_a.canonicalize().unwrap();
    let dir_b_c = dir_b.canonicalize().unwrap();

    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let store = storage.session_store();
    let sa = SessionId::new();
    let sb = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some(dir_a_c.to_string_lossy().to_string()),
            ..NewSession::new(sa.clone())
        })
        .await
        .unwrap();
    store
        .create(NewSession {
            working_dir: Some(dir_b_c.to_string_lossy().to_string()),
            ..NewSession::new(sb.clone())
        })
        .await
        .unwrap();
    store.update_title(&sa, "Alpha Title").await.unwrap();
    store.update_title(&sb, "Beta Title").await.unwrap();

    let sub_id = SessionId::from(format!("sub_{}", sa.as_str()));
    store
        .create(NewSession {
            id: sub_id.clone(),
            working_dir: Some(dir_a_c.to_string_lossy().to_string()),
            parent_id: Some(sa.clone()),
            origin: kernel::storage::SessionOrigin::Subagent,
            ..NewSession::new(sub_id.clone())
        })
        .await
        .unwrap();
    store.update_title(&sub_id, "Sub Title").await.unwrap();

    write_jsonl(
        tmp.path(),
        sa.as_str(),
        &[Message::user("sharedword alpha-marker")],
    );
    write_jsonl(
        tmp.path(),
        sb.as_str(),
        &[Message::user("sharedword beta-marker")],
    );
    write_jsonl(
        tmp.path(),
        sub_id.as_str(),
        &[Message::user("sharedword sub-marker")],
    );
    // Orphan JSONL not in DB
    write_jsonl(
        tmp.path(),
        "sess_orphan_file",
        &[Message::user("sharedword orphan-marker")],
    );

    // -d filters candidates in SQL (includes subagent rows of that dir since origins=None)
    let j_a = run_with(
        tmp.path(),
        Some(&dir_a_c),
        &SearchArgs {
            json: true,
            ..sargs("sharedword")
        },
    )
    .await
    .unwrap();
    let va: serde_json::Value = serde_json::from_str(&j_a).unwrap();
    let ids_a: Vec<&str> = va["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert!(
        ids_a.contains(&sa.as_str()) && ids_a.contains(&sub_id.as_str()),
        "{ids_a:?}"
    );
    assert!(
        !ids_a.contains(&sb.as_str()),
        "dir filter must exclude dir_b session: {ids_a:?}"
    );
    assert_eq!(va["candidate_logs"], 2);

    // No filters: searches all *.jsonl including sub_ and orphan files, with titles and active_at
    let j_all = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            json: true,
            limit: 50,
            ..sargs("sharedword")
        },
    )
    .await
    .unwrap();
    let va_all: serde_json::Value = serde_json::from_str(&j_all).unwrap();
    let arr = va_all["sessions"].as_array().unwrap();
    let ids_all: Vec<&str> = arr
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    for want in [
        sa.as_str(),
        sb.as_str(),
        sub_id.as_str(),
        "sess_orphan_file",
    ] {
        assert!(ids_all.contains(&want), "missing {want} in {ids_all:?}");
    }
    for s in arr {
        let sid = s["session_id"].as_str().unwrap();
        if sid == "sess_orphan_file" {
            assert_eq!(s["title"], serde_json::Value::Null);
            assert_eq!(s["origin"], "unknown");
        } else if sid == sub_id.as_str() {
            assert_eq!(s["title"], "Sub Title");
            assert_eq!(s["origin"], "subagent");
        }
        assert!(
            s["active_at"]
                .as_str()
                .is_some_and(|t| t.ends_with('Z') || t.contains('+'))
                || s["active_at"].is_string()
        );
    }

    // -s with mismatched -d -> usage error exit 2
    let err = run_with(
        tmp.path(),
        Some(&dir_b_c),
        &SearchArgs {
            session: Some(sa.as_str().into()),
            ..sargs("sharedword")
        },
    )
    .await
    .unwrap_err();
    match err {
        SearchFail::Usage(e) => assert_eq!(e.exit_code(), 2),
        SearchFail::Runtime(e) => panic!("expected usage error, got runtime {e}"),
    }

    // -s with matching -d works
    let ok_s = run_with(
        tmp.path(),
        Some(&dir_a_c),
        &SearchArgs {
            session: Some(sa.as_str().into()),
            ..sargs("alpha-marker")
        },
    )
    .await
    .unwrap();
    assert!(ok_s.contains(sa.as_str()));

    // Nonexistent -s exits with Runtime error (not fake No matches)
    let miss = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some("sess_does_not_exist".into()),
            ..sargs("sharedword")
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(miss, SearchFail::Runtime(_)));

    // DB unavailable: no-filter and -s work via pure files; -d/--origin fail with Runtime error
    let tmp2 = TempDir::new().unwrap();
    let wd2 = tmp2.path().join("wd");
    std::fs::create_dir_all(&wd2).unwrap();
    write_jsonl(
        tmp2.path(),
        "sess_nodb1",
        &[Message::user("nodb-token hello")],
    );
    let no_filter = run_with(tmp2.path(), None, &sargs("nodb-token"))
        .await
        .unwrap();
    assert!(no_filter.contains("sess_nodb1"));
    let scoped_file = run_with(
        tmp2.path(),
        None,
        &SearchArgs {
            session: Some("sess_nodb1".into()),
            ..sargs("nodb-token")
        },
    )
    .await
    .unwrap();
    assert!(scoped_file.contains("sess_nodb1"));

    let dir_err = run_with(tmp2.path(), Some(&wd2), &sargs("nodb-token"))
        .await
        .unwrap_err();
    assert!(
        matches!(dir_err, SearchFail::Runtime(_)),
        "unreadable db + -d must error"
    );
    let origin_err = run_with(
        tmp2.path(),
        None,
        &SearchArgs {
            origin: vec![super::super::OriginArg::User],
            ..sargs("nodb-token")
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(origin_err, SearchFail::Runtime(_)));
}

#[tokio::test]
async fn search_escaped_queries_and_rg_prefilter_large_set() {
    let tmp = TempDir::new().unwrap();
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for i in 0..80 {
        write_jsonl(
            tmp.path(),
            &format!("sess_bulk_{i:03}"),
            &[Message::user(format!("filler line {i}"))],
        );
    }
    write_jsonl(
        tmp.path(),
        "sess_special_escape",
        &[
            Message::user("prefix say \"hello\" and C:\\dir\\file suffix"),
            Message::assistant("mid calc_add value"),
        ],
    );

    // Quote + backslash query must not be dropped by rg prefilter or raw precheck
    let q1 = run_with(tmp.path(), None, &sargs("\"hello\""))
        .await
        .unwrap();
    assert!(
        q1.contains("sess_special_escape"),
        "quoted query must match decoded text: {q1}"
    );

    let q2 = run_with(tmp.path(), None, &sargs("c:\\dir\\file"))
        .await
        .unwrap();
    assert!(
        q2.contains("sess_special_escape"),
        "backslash query must match: {q2}"
    );

    // Escape-free query on >64 candidates (rg prefilter active when rg exists)
    let j = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            json: true,
            ..sargs("CALC_ADD")
        },
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(&j).unwrap();
    assert_eq!(
        v["candidate_logs"], 81,
        "candidate_logs counts pre-filter files"
    );
    assert_eq!(v["matched_sessions"], 1);
    assert_eq!(v["sessions"][0]["session_id"], "sess_special_escape");

    assert!(query_has_no_json_escape("abc-def_1.2:3"));
    assert!(!query_has_no_json_escape("a/b"));
    assert!(!query_has_no_json_escape("a\"b"));
    assert!(!query_has_no_json_escape("a\\b"));
    assert!(!query_has_no_json_escape("a\nb"));
    assert!(raw_may_contain(
        r#"{"text":"a\"b"}"#.as_bytes(),
        "a\"b",
        "a\"b"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn search_last_line_pure_command_roundtrip_and_fields() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_search_rt";
    let mut a1 = Message::assistant("assistant intro");
    a1.tool_calls = Some(vec![ToolCall {
        id: "pc1".into(),
        name: "shell".into(),
        arguments: serde_json::json!({"command": "run UNIQUE_ARG_TOKEN"}),
    }]);
    let a_think =
        Message::assistant_with_thinking("visible answer", "THINK_ONLY_TOKEN inside thinking");
    let t_res = Message::tool_result(
        MessageId::new(),
        "pc1",
        "tool result has UNIQUE_RES_TOKEN inside",
    );
    // Note: pc1 has a Tool result -> not pending. Add second assistant with unanswered call for pending test.
    let mut a2 = Message::assistant("second assistant");
    a2.tool_calls = Some(vec![ToolCall {
        id: "pc2".into(),
        name: "shell".into(),
        arguments: serde_json::json!({"command": "echo PENDING_ARG_TOKEN"}),
    }]);
    write_jsonl(
        tmp.path(),
        sid,
        &[Message::user("first user"), a1, t_res, a_think, a2],
    );

    // 1) pending args match (assistant item, not rendered without --tools)
    let out_p = run_with(tmp.path(), None, &sargs("pending_arg_token"))
        .await
        .unwrap();
    let cat_p = call_cat_last_line(tmp.path(), &out_p);
    assert!(
        cat_p.contains("PENDING_ARG_TOKEN"),
        "roundtrip shows pending args: {cat_p}"
    );

    // 2) tool result match -> snippet kind=tool, tool_name=shell; roundtrip has token
    let j_res = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            json: true,
            ..sargs("unique_res_token")
        },
    )
    .await
    .unwrap();
    let vr: serde_json::Value = serde_json::from_str(&j_res).unwrap();
    let sn = &vr["sessions"][0]["snippets"][0];
    assert_eq!(sn["kind"], "tool");
    assert_eq!(sn["tool_name"], "shell");
    let out_r = run_with(tmp.path(), None, &sargs("UNIQUE_RES_TOKEN"))
        .await
        .unwrap();
    let cat_r = call_cat_last_line(tmp.path(), &out_r);
    assert!(
        cat_r.contains("UNIQUE_RES_TOKEN"),
        "roundtrip shows tool result: {cat_r}"
    );

    // 3) thinking excluded by default, included with --verbose; next cmd forwards --verbose
    let t0 = run_with(tmp.path(), None, &sargs("THINK_ONLY_TOKEN"))
        .await
        .unwrap();
    assert!(t0.contains("matched_sessions=0 returned_sessions=0"));
    assert!(
        !t0.contains("yomi session cat"),
        "0-hit has no next command: {t0}"
    );
    let tv = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            verbose: true,
            ..sargs("THINK_ONLY_TOKEN")
        },
    )
    .await
    .unwrap();
    let last_tv = tv.lines().last().unwrap();
    assert!(last_tv.contains("--verbose") && last_tv.starts_with("yomi session cat "));
    let cat_v = call_cat_last_line(tmp.path(), &tv);
    assert!(
        cat_v.contains("THINK_ONLY_TOKEN"),
        "verbose roundtrip: {cat_v}"
    );

    // 4) Unsafe token query (CJK) omits --grep but still lands around matching item
    write_jsonl(
        tmp.path(),
        "sess_cjk",
        &[Message::user("前文 中文关键词 后文")],
    );
    let cjk = run_with(tmp.path(), None, &sargs("中文关键词"))
        .await
        .unwrap();
    let last_cjk = cjk.lines().last().unwrap();
    assert!(
        last_cjk.contains("--around") && last_cjk.contains("--grep"),
        "{last_cjk}"
    );
    let cat_cjk = call_cat_last_line(tmp.path(), &cjk);
    assert!(cat_cjk.contains("中文关键词"));
}

#[tokio::test]
async fn search_budget_14k_and_clap_validation() {
    let tmp = TempDir::new().unwrap();
    for s in 0..40 {
        let msgs: Vec<Message> = (0..30)
            .map(|i| Message::user(format!("bulkneedle s{s} i{i} {}", "汉x\"\\".repeat(120))))
            .collect();
        write_jsonl(tmp.path(), &format!("sess_bulk_{s:02}"), &msgs);
    }
    let txt = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            limit: 100,
            snippets: 50,
            ..sargs("bulkneedle")
        },
    )
    .await
    .unwrap();
    assert!(txt.len() <= 14_000, "search text budget: {}", txt.len());
    assert!(txt.lines().last().unwrap().starts_with("yomi session cat "));

    let js = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            json: true,
            limit: 100,
            snippets: 50,
            ..sargs("bulkneedle")
        },
    )
    .await
    .unwrap();
    assert!(js.len() <= 14_000, "search json budget: {}", js.len());
    let v: serde_json::Value = serde_json::from_str(&js).unwrap();
    assert_eq!(v["matched_sessions"], 40);
    let arr = v["sessions"].as_array().unwrap();
    assert_eq!(v["returned_sessions"].as_u64().unwrap() as usize, arr.len());

    for argv in [
        vec!["yomi", "session", "search"],
        vec!["yomi", "session", "search", "   "],
        vec!["yomi", "session", "search", "x", "--limit", "0"],
        vec!["yomi", "session", "search", "x", "--limit", "101"],
        vec!["yomi", "session", "search", "x", "--snippets", "0"],
        vec!["yomi", "session", "search", "x", "--snippets", "51"],
        vec![
            "yomi", "session", "search", "x", "--json", "--format", "json",
        ],
    ] {
        let err = crate::Args::try_parse_from(argv.iter().map(|s| s.to_string()))
            .err()
            .unwrap_or_else(|| panic!("must reject {argv:?}"));
        assert_eq!(err.exit_code(), 2, "{argv:?}");
    }
}

/// Execute the search last line through real /bin/sh to obtain exact argv tokens (after program name).
#[cfg(unix)]
fn shell_argv_tokens(cmd_line: &str) -> Vec<String> {
    let rest = cmd_line.strip_prefix("yomi ").expect("starts with yomi ");
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("printf '%s\\000' {rest}"))
        .output()
        .expect("run /bin/sh");
    assert!(
        out.status.success(),
        "shell failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8(s.to_vec()).expect("utf8 arg"))
        .collect()
}

#[cfg(unix)]
async fn replay_last_line(data_dir: &Path, search_out: &str) -> (Vec<String>, String) {
    let last = search_out.lines().last().expect("non-empty search output");
    assert!(
        last.starts_with("yomi session cat "),
        "last line pure command: {last}"
    );
    assert!(
        !last.contains('\n') && !last.contains('\r'),
        "command must stay on one line"
    );
    let tokens = shell_argv_tokens(last);
    let mut argv = vec!["yomi".to_string()];
    argv.extend(tokens.iter().cloned());
    let parsed = crate::Args::try_parse_from(argv).expect("shell tokens parse with clap");
    let Some(crate::Commands::Session(s)) = parsed.command else {
        panic!("session")
    };
    let crate::SessionsCommands::Cat(c) = s.command else {
        panic!("cat")
    };
    let sid = c.session_id.clone().expect("sid");
    let w = cat::resolve_window(&c).unwrap();
    let out = cat::run_with(data_dir, &sid, w, &c).await.unwrap();
    (tokens, out)
}

#[tokio::test(flavor = "multi_thread")]
async fn search_b1_b2_non_ascii_space_quote_and_meta_roundtrips() {
    let tmp = TempDir::new().unwrap();
    // Long tool result with needle in middle (byte ~4000) and query containing spaces + CJK.
    let res = format!(
        "{}报错原因 详情{}{}",
        "x".repeat(4000),
        " filler ",
        "y".repeat(4000) + "尾部结论"
    );
    let mut am = Message::assistant("执行");
    am.tool_calls = Some(vec![ToolCall {
        id: "b1c1".into(),
        name: "shell".into(),
        arguments: serde_json::json!({"cmd": "run"}),
    }]);
    let tm = Message::tool_result(MessageId::new(), "b1c1", &res);

    // Quote/injection query in args
    let inj_target = tmp.path().join("pwned_marker");
    let inj_q = format!("a'b\"c $(touch {}) `id` 尾巴", inj_target.display());
    // Plain assistant text keeps shell metacharacters verbatim (JSON tool args escape quotes).
    let am2 = Message::assistant(format!("second {inj_q}"));

    // Pending meta-only values (parent_tool_id / description) must NOT produce false-positive matches.
    let mut am3 = Message::assistant("third pending");
    am3.tool_calls = Some(vec![ToolCall {
        id: "call_9f8e7d6c".into(),
        name: "agent".into(),
        arguments: serde_json::json!({"prompt": "plain prompt"}),
    }]);
    let mut im = Message {
        role: kernel::types::Role::Internal,
        content: vec![],
        tool_call_id: Some("call_9f8e7d6c".into()),
        ..Default::default()
    };
    im.metadata = Some(HashMap::from([
        (
            "subagent_session_id".to_string(),
            "sess_sub_real_id".to_string(),
        ),
        ("parent_tool_id".to_string(), "call_9f8e7d6c".to_string()),
        (
            "subagent_description".to_string(),
            "查 \"A\" 文件".to_string(),
        ),
    ]));

    write_jsonl(
        tmp.path(),
        "sess_b1_long",
        &[Message::user("start"), am, tm, am2, am3, im],
    );

    for q in ["报错原因 详情", inj_q.as_str(), "报错原因"] {
        let s_out = run_with(tmp.path(), None, &sargs(q)).await.unwrap();
        assert!(
            s_out.contains("returned_sessions=1")
                || s_out.contains("\"returned_sessions\":1")
                || !s_out.contains("returned_sessions=0"),
            "search must find {q}: {s_out}"
        );
        let (tokens, cat_out) = replay_last_line(tmp.path(), &s_out).await;
        let gpos = tokens
            .iter()
            .position(|t| t == "--grep")
            .expect("next cmd must embed --grep");
        let grep_val = &tokens[gpos + 1];
        assert!(cat_out.contains(grep_val.as_str()), "replay cat output must contain embedded --grep value {grep_val:?} for query {q:?}:\n{cat_out}");
    }
    assert!(
        !inj_target.exists(),
        "shell injection in query must never execute"
    );

    // Meta fields not rendered by text cat must not produce unverifiable matches.
    for meta_only_q in ["call_9f8e7d6c", "查 \"A\" 文件"] {
        let j = run_with(
            tmp.path(),
            None,
            &SearchArgs {
                json: true,
                ..sargs(meta_only_q)
            },
        )
        .await
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(
            v["matched_sessions"], 0,
            "meta-only non-rendered value {meta_only_q} must not match: {j}"
        );
    }
    // subagent_session_id IS rendered in text and must round-trip.
    let sub_s = run_with(tmp.path(), None, &sargs("sess_sub_real_id"))
        .await
        .unwrap();
    let (_, sub_cat) = replay_last_line(tmp.path(), &sub_s).await;
    assert!(sub_cat.contains("sess_sub_real_id"), "{sub_cat}");

    // Long thinking query with --verbose at middle of >800B thinking block
    let long_think = format!(
        "{}{}{}",
        "t".repeat(1500),
        "思考 中段关键词",
        "u".repeat(1500)
    );
    write_jsonl(
        tmp.path(),
        "sess_think_long",
        &[Message::assistant_with_thinking("visible", &long_think)],
    );
    let st_out = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            verbose: true,
            ..sargs("思考 中段关键词")
        },
    )
    .await
    .unwrap();
    let (_, st_cat) = replay_last_line(tmp.path(), &st_out).await;
    assert!(
        st_cat.contains("思考 中段关键词"),
        "verbose thinking round-trip must keep query: {st_cat}"
    );
}

#[tokio::test]
async fn search_prefilter_unicode_and_json_escape_no_false_negatives() {
    let tmp = TempDir::new().unwrap();
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();

    // 1) Kelvin sign K lowercases to ASCII k -> old ASCII byte precheck missed it.
    write_jsonl(
        tmp.path(),
        "sess_kelvin",
        &[Message::user("温度单位 \u{212A}elvin 开尔文")],
    );
    let k_out = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some("sess_kelvin".into()),
            ..sargs("kelvin")
        },
    )
    .await
    .unwrap();
    assert!(
        k_out.contains("sess_kelvin"),
        "kelvin query must match U+212A elvin via -s"
    );

    // 2) Greek final sigma: raw.to_lowercase() turns ΟΣ into ος, per-char fold is οσ.
    write_jsonl(tmp.path(), "sess_sigma", &[Message::user("希腊语 ΟΣ 结尾")]);
    let s_out = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some("sess_sigma".into()),
            ..sargs("οσ")
        },
    )
    .await
    .unwrap();
    assert!(s_out.contains("sess_sigma"), "sigma query must match ΟΣ");

    // 3) External JSONL written with \uXXXX escapes (Python json.dumps default ensure_ascii=True).
    let p_esc = sessions.join("sess_unicode_escaped.jsonl");
    let m_esc = serde_json::json!({"id":"m_esc1","role":"user","content":"中文转义内容 marker_u","created_at":"2026-12-20T00:00:00Z"});
    // serde_json doesn't escape CJK; manually encode non-ASCII to \uXXXX like Python ensure_ascii=True.
    let compact = m_esc.to_string();
    let mut ascii_json = String::new();
    for ch in compact.chars() {
        if (ch as u32) > 127 {
            let _ =
                std::fmt::Write::write_fmt(&mut ascii_json, format_args!("\\u{:04x}", ch as u32));
        } else {
            ascii_json.push(ch);
        }
    }
    std::fs::write(&p_esc, format!("{ascii_json}\n")).unwrap();
    let u_out = run_with(tmp.path(), None, &sargs("中文转义内容"))
        .await
        .unwrap();
    assert!(
        u_out.contains("sess_unicode_escaped"),
        "escaped \\uXXXX file must still match CJK query: {u_out}"
    );

    // 4) >64 candidates + ASCII query 'i' vs text containing 'İ': rg prefilter must agree with find_ci_span.
    for i in 0..70 {
        write_jsonl(
            tmp.path(),
            &format!("sess_rg_{i:03}"),
            &[Message::user(format!("filler {i}"))],
        );
    }
    write_jsonl(tmp.path(), "sess_dotted_i", &[Message::user("İ")]);
    let rg_out = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            limit: 100,
            ..sargs("i")
        },
    )
    .await
    .unwrap();
    // Whatever find_ci_span decides on "İ" with needle "i", rg prefilter must not cause a divergence:
    // compare with -s direct search on the same file (bypasses rg).
    let direct = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some("sess_dotted_i".into()),
            ..sargs("i")
        },
    )
    .await
    .unwrap();
    let direct_hit = !direct.contains("returned_sessions=0");
    let bulk_hit = rg_out.contains("sess_dotted_i");
    assert_eq!(bulk_hit, direct_hit, "rg prefilter must not drop files that -s search matches (rg={bulk_hit}, direct={direct_hit})");
}

#[tokio::test]
async fn search_torn_utf8_line_does_not_hide_session() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_torn_search";
    let p = transcript_path(tmp.path(), sid);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let l1 = serde_json::to_string(&Message::user("needle_before_torn VALID_ONE")).unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(l1.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(b"{\"role\":\"user\",\"content\":\"broken \xf0\x9f");
    bytes.push(b'\n');
    std::fs::write(&p, bytes).unwrap();

    let s_all = run_with(tmp.path(), None, &sargs("VALID_ONE"))
        .await
        .expect("bulk search tolerates torn line");
    assert!(
        s_all.contains(sid),
        "bulk search must still search session with torn tail: {s_all}"
    );
    let s_one = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some(sid.into()),
            ..sargs("VALID_ONE")
        },
    )
    .await
    .expect("scoped search tolerates torn line");
    assert!(s_one.contains(sid));
}

#[test]
fn search_session_conflicts_with_origin_and_parent_exit_2() {
    for argv in [
        vec![
            "yomi", "session", "search", "q", "-s", "s1", "--origin", "user",
        ],
        vec![
            "yomi", "session", "search", "q", "-s", "s1", "--parent", "p1",
        ],
        vec![
            "yomi",
            "session",
            "search",
            "q",
            "--session",
            "s1",
            "--origin",
            "cron",
            "--parent",
            "p1",
        ],
    ] {
        let err = crate::Args::try_parse_from(argv.iter().map(|s| s.to_string()))
            .err()
            .unwrap_or_else(|| panic!("must conflict: {argv:?}"));
        assert_eq!(err.exit_code(), 2, "{argv:?}");
    }
}

#[tokio::test]
async fn search_d_flag_variants_deleted_dir_and_raw_symlink_and_meta_wd_none() {
    let tmp = TempDir::new().unwrap();
    let real_dir = tmp.path().join("real_work");
    std::fs::create_dir_all(&real_dir).unwrap();
    let raw_dir = tmp.path().join("link_work");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_dir, &raw_dir).unwrap();
    let canon_s = real_dir
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let raw_s = raw_dir.to_string_lossy().to_string();

    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let store = storage.session_store();
    // Row A recorded with non-canonical symlink path (cron/task path).
    let sa = SessionId::new();
    store
        .create(NewSession {
            id: sa.clone(),
            working_dir: Some(raw_s.clone()),
            ..NewSession::new(sa.clone())
        })
        .await
        .unwrap();
    // Row B recorded with canonical path.
    let sb = SessionId::new();
    store
        .create(NewSession {
            id: sb.clone(),
            working_dir: Some(canon_s.clone()),
            ..NewSession::new(sb.clone())
        })
        .await
        .unwrap();
    // Row C has working_dir = None.
    let sc = SessionId::new();
    store
        .create(NewSession {
            id: sc.clone(),
            working_dir: None,
            ..NewSession::new(sc.clone())
        })
        .await
        .unwrap();
    drop(store);
    drop(storage);

    write_jsonl(
        tmp.path(),
        &sa.to_string(),
        &[Message::user("dirvariant token")],
    );
    write_jsonl(
        tmp.path(),
        &sb.to_string(),
        &[Message::user("dirvariant token")],
    );
    write_jsonl(
        tmp.path(),
        &sc.to_string(),
        &[Message::user("dirvariant token")],
    );

    // -d raw symlink path matches row A (raw) AND row B (canonical variant included).
    let out = run_with(tmp.path(), Some(&raw_dir), &sargs("dirvariant"))
        .await
        .unwrap();
    assert!(
        out.contains(&sa.to_string()) && out.contains(&sb.to_string()),
        "variants must match both raw and canonical working_dir: {out}"
    );
    assert!(
        !out.contains(&sc.to_string()),
        "bulk -d excludes NULL working_dir rows"
    );

    // -s + -d where meta working_dir is NULL: skip consistency error per contract.
    let scoped_c = run_with(
        tmp.path(),
        Some(&raw_dir),
        &SearchArgs {
            session: Some(sc.to_string()),
            ..sargs("dirvariant")
        },
    )
    .await
    .unwrap();
    assert!(
        scoped_c.contains(&sc.to_string()),
        "meta_wd=None with -s + -d should skip check: {scoped_c}"
    );

    // -s + -d mismatched non-None meta working_dir still exit-2 usage error.
    let mismatch = run_with(
        tmp.path(),
        Some(&real_dir),
        &SearchArgs {
            session: Some(sa.to_string()),
            ..sargs("dirvariant")
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(mismatch, SearchFail::Usage(_)),
        "mismatched meta_wd must still be usage error"
    );

    // Deleted directory: -d no longer errors with exit 1; matches lexical string form.
    let gone = tmp.path().join("gone_dir");
    std::fs::create_dir_all(&gone).unwrap();
    let gone_s = gone.to_string_lossy().to_string();
    let sg = SessionId::new();
    let storage2 = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    storage2
        .session_store()
        .create(NewSession {
            id: sg.clone(),
            working_dir: Some(gone_s.clone()),
            ..NewSession::new(sg.clone())
        })
        .await
        .unwrap();
    drop(storage2);
    write_jsonl(
        tmp.path(),
        &sg.to_string(),
        &[Message::user("dirvariant token")],
    );
    std::fs::remove_dir(&gone).unwrap();
    let gone_out = run_with(tmp.path(), Some(&gone), &sargs("dirvariant"))
        .await
        .unwrap();
    assert!(
        gone_out.contains(&sg.to_string()),
        "deleted -d directory must still match stored working_dir string: {gone_out}"
    );

    // list -d with deleted dir also succeeds.
    let l_out = crate::commands::session::list::run_with(
        tmp.path(),
        Some(&gone),
        &crate::commands::session::list::ListArgs {
            query: None,
            origin: Vec::new(),
            parent: None,
            sort: crate::commands::session::list::SortBy::Active,
            limit: 30,
            offset: 0,
            format: TextJsonFormat::Json,
            json: true,
        },
        false,
    )
    .await
    .unwrap();
    assert!(
        l_out.contains(&sg.to_string()),
        "list -d deleted dir: {l_out}"
    );
}

fn write_raw_jsonl_lines(dir: &Path, sid: &str, raw_lines: &[&str]) {
    let p = transcript_path(dir, sid);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, format!("{}\n", raw_lines.join("\n"))).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn search_prefilter_go_u003c_ascii_query_and_solidus_slash_escape() {
    let tmp = TempDir::new().unwrap();
    // Raw literal \u003c in file bytes (Go encoding/json escapes < > & to \u003c \u003e \u0026).
    write_raw_jsonl_lines(
        tmp.path(),
        "sess_go_u003c",
        &[
            r#"{"id":"m_go","role":"user","content":"exit if a \u003c b then stop","created_at":"2026-12-20T00:00:00Z"}"#,
        ],
    );
    // Raw literal \/ solidus escape, and NO \u sequence in the file.
    write_raw_jsonl_lines(
        tmp.path(),
        "sess_solidus_esc",
        &[
            r#"{"id":"m_sol","role":"user","content":"path a\/b failed","created_at":"2026-12-20T00:00:00Z"}"#,
        ],
    );
    // Sanity: raw bytes on disk really have the escapes, not plain '<' or 'a/b'.
    let go_raw = std::fs::read_to_string(transcript_path(tmp.path(), "sess_go_u003c")).unwrap();
    assert!(
        go_raw.contains(r"\u003c") && !go_raw.contains("a < b"),
        "{go_raw}"
    );
    let sol_raw = std::fs::read_to_string(transcript_path(tmp.path(), "sess_solidus_esc")).unwrap();
    assert!(
        sol_raw.contains(r"a\/b") && !sol_raw.contains("a/b") && !sol_raw.contains(r"\u"),
        "{sol_raw}"
    );

    // >64 filler files so rg prefilter is active.
    for i in 0..70 {
        write_jsonl(
            tmp.path(),
            &format!("sess_fill_pre_{i:03}"),
            &[Message::user(format!("filler {i}"))],
        );
    }

    // (a) ASCII query 'a < b' on >64 candidates (rg active) must match \u003c-escaped file.
    let q_ascii = sargs("a < b");
    let bulk = run_with(tmp.path(), None, &q_ascii).await.unwrap();
    assert!(
        bulk.contains("sess_go_u003c"),
        "ASCII query must find \\u003c file under rg prefilter: {bulk}"
    );
    let (_, cat_out) = replay_last_line(tmp.path(), &bulk).await;
    assert!(
        cat_out.contains("a < b"),
        "replay last line must show decoded 'a < b': {cat_out}"
    );
    let scoped = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some("sess_go_u003c".into()),
            ..sargs("a < b")
        },
    )
    .await
    .unwrap();
    assert!(
        scoped.contains("sess_go_u003c"),
        "-s must find \\u003c file: {scoped}"
    );

    // (b) query 'a/b' must match a\/b in BOTH -s (raw_may_contain only) and bulk (>64) modes.
    let s_sol = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some("sess_solidus_esc".into()),
            ..sargs("a/b")
        },
    )
    .await
    .unwrap();
    assert!(
        s_sol.contains("sess_solidus_esc"),
        "-s query 'a/b' must match a\\/b: {s_sol}"
    );
    let b_sol = run_with(tmp.path(), None, &sargs("a/b")).await.unwrap();
    assert!(
        b_sol.contains("sess_solidus_esc"),
        "bulk query 'a/b' must match a\\/b: {b_sol}"
    );
    let (_, sol_cat) = replay_last_line(tmp.path(), &b_sol).await;
    assert!(
        sol_cat.contains("a/b"),
        "replay last line must show decoded 'a/b': {sol_cat}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn search_rg_prefilter_does_not_drop_nul_containing_torn_jsonl() {
    let tmp = TempDir::new().unwrap();
    // First line has a NUL byte (sparse/preallocated torn write) + broken JSON; second line valid.
    let l2 = serde_json::to_string(&Message::user("hello world from after nul")).unwrap();
    let mut raw = Vec::new();
    raw.extend_from_slice(b"\x00{\"role\":\"user\",\"content\":\"partial\0broken");
    raw.push(b'\n');
    raw.extend_from_slice(l2.as_bytes());
    raw.push(b'\n');
    let p = transcript_path(tmp.path(), "sess_nul_torn");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, &raw).unwrap();

    for i in 0..70 {
        write_jsonl(
            tmp.path(),
            &format!("sess_nul_fill_{i:03}"),
            &[Message::user(format!("filler {i}"))],
        );
    }

    // -s bypasses rg prefilter and must find it.
    let scoped = run_with(
        tmp.path(),
        None,
        &SearchArgs {
            session: Some("sess_nul_torn".into()),
            ..sargs("hello world from after nul")
        },
    )
    .await
    .unwrap();
    assert!(
        scoped.contains("sess_nul_torn"),
        "-s must find session with NUL line: {scoped}"
    );

    // Bulk (>64 candidates -> rg active unless rg unavailable) must match -s and find it too.
    let bulk = run_with(tmp.path(), None, &sargs("hello world from after nul"))
        .await
        .unwrap();
    assert!(
        bulk.contains("sess_nul_torn"),
        "bulk rg prefilter must not drop NUL-containing file that -s finds: {bulk}"
    );
}
