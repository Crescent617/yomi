use super::*;
use kernel::types::{ContentBlock, Message, MessageId, Role, ToolCall};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn write_jsonl(dir: &Path, sid: &str, lines: &[String]) -> PathBuf {
    let sessions = dir.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let p = sessions.join(format!("{sid}.jsonl"));
    std::fs::write(&p, lines.join("\n") + "\n").unwrap();
    p
}

fn to_line(m: &Message) -> String {
    serde_json::to_string(m).unwrap()
}

fn assistant_with_calls(calls: &[(&str, &str)]) -> Message {
    let mut m = Message::assistant("");
    m.content = vec![];
    m.tool_calls = Some(
        calls
            .iter()
            .map(|(id, name)| ToolCall {
                id: (*id).to_string(),
                name: (*name).to_string(),
                arguments: serde_json::json!({"command": format!("run-{id}")}),
            })
            .collect(),
    );
    m
}

#[test]
fn load_seq_pending_and_error_semantics() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_t1";

    let sys = Message::system("system prompt secret");
    let u = Message::user("hello task");
    let a = assistant_with_calls(&[("c1", "shell"), ("c2", "agent")]);
    let shared_mid = MessageId::new();
    let tool_res = Message::tool_result(shared_mid.clone(), "c1", "Error: boom failed");
    let mut internal_meta = Message {
        role: Role::Internal,
        id: shared_mid, // shares MessageId with Tool result
        content: vec![],
        tool_call_id: Some("c1".into()),
        ..Default::default()
    };
    internal_meta.metadata = Some(HashMap::from([(
        "subagent_session_id".into(),
        "sess_child1".into(),
    )]));
    // metadata placeholder for c2 without any Tool result
    let mut internal_c2 = Message {
        role: Role::Internal,
        id: MessageId::new(),
        content: vec![],
        tool_call_id: Some("c2".into()),
        ..Default::default()
    };
    internal_c2.metadata = Some(HashMap::from([(
        "subagent_session_id".into(),
        "sess_child2".into(),
    )]));
    let orphan_tool = Message::tool_result(MessageId::new(), "missing-call", "orphan text");

    let mut lines = vec![
        to_line(&sys),
        to_line(&u),
        to_line(&a),
        to_line(&tool_res),
        to_line(&internal_meta), // after Tool: must not corrupt anything
        to_line(&internal_c2),
        to_line(&orphan_tool),
    ];
    lines.push("{\"role\":\"assistant\"".to_string()); // malformed trailing line
    write_jsonl(tmp.path(), sid, &lines);

    let t = load(tmp.path(), sid).unwrap();
    assert_eq!(t.total, 3);
    assert_eq!(t.unparsed_count, 1);
    assert_eq!(
        t.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(t.items[0].kind, MsgKind::User);
    assert_eq!(t.items[1].kind, MsgKind::Assistant);
    assert_eq!(t.items[2].kind, MsgKind::Tool);
    assert_eq!(t.items[2].text, "");
    assert!(
        t.items[2].is_error,
        "legacy Error: prefix detected on Tool row"
    );
    assert!(
        t.items[1].pending.iter().all(|p| p.call_id != "c1"),
        "c1 has Tool result so not pending"
    );
    let p2 = t.items[1]
        .pending
        .iter()
        .find(|p| p.call_id == "c2")
        .expect("c2 pending despite Internal placeholder");
    assert_eq!(
        p2.meta.get("subagent_session_id").map(String::as_str),
        Some("sess_child2")
    );
    assert!(!t.items.iter().any(|i| i.text.contains("orphan text")));
}

#[test]
fn internal_after_tool_does_not_break_tool_is_error_or_seq() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_t2";
    let a = assistant_with_calls(&[("k1", "shell")]);
    let mut tool = Message::tool_result(MessageId::from("msg_same".to_string()), "k1", "ok output");
    tool.metadata = Some(HashMap::from([("tool_error".into(), "true".into())]));
    let internal = Message {
        role: Role::Internal,
        id: MessageId::from("msg_same".to_string()),
        content: vec![],
        tool_call_id: Some("k1".into()),
        ..Default::default()
    };
    // put Internal AFTER Tool and give it different meta
    write_jsonl(
        tmp.path(),
        sid,
        &[to_line(&a), to_line(&tool), to_line(&internal)],
    );
    let t = load(tmp.path(), sid).unwrap();
    assert_eq!(t.total, 2);
    assert!(t.items[1].is_error, "is_error read from Role::Tool row");
    assert!(
        t.items[0].pending.is_empty(),
        "answered call is not pending even with later Internal row"
    );

    // base64 / signature must never appear in outputs
    let img = Message::user_with_image("look", "data:image/png;base64,QUJDQUJD");
    let mut asg = Message::assistant_with_thinking("done", "think body");
    if let Some(ContentBlock::Thinking { signature, .. }) = asg.content.iter_mut().next() {
        *signature = Some("SIGSECRET123".to_string());
    }
    write_jsonl(tmp.path(), sid, &[to_line(&img), to_line(&asg)]);
    let t2 = load(tmp.path(), sid).unwrap();
    for format in [OutFormat::Text, OutFormat::Json, OutFormat::Jsonl] {
        let out = render_cat(
            sid,
            Some("标题"),
            &t2,
            &CatOptions {
                format,
                tools: true,
                verbose: true,
                ..Default::default()
            },
        );
        assert!(!out.contains("SIGSECRET123"), "no signature in {format:?}");
        assert!(!out.contains("QUJDQUJD"), "no base64 in {format:?}");
    }
}

fn make_simple_transcript(tmp: &Path, sid: &str, n: usize) -> Transcript {
    let lines: Vec<String> = (0..n)
        .map(|i| to_line(&Message::user(format!("token-{i:02}"))))
        .collect();
    write_jsonl(tmp, sid, &lines);
    load(tmp, sid).unwrap()
}

#[test]
fn window_and_role_filter_rules() {
    let tmp = TempDir::new().unwrap();
    let t = make_simple_transcript(tmp.path(), "sess_w", 40);
    assert_eq!(t.total, 40);

    let out = render_cat("sess_w", None, &t, &CatOptions::default());
    assert!(
        out.contains("token-39") && out.contains("token-10"),
        "default last 30 of 40: {out}"
    );
    assert!(!out.contains("token-09"));

    let t3 = render_cat(
        "sess_w",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Tail(3),
            ..Default::default()
        },
    );
    assert!(t3.contains("token-37") && t3.contains("token-39") && !t3.contains("token-36"));

    // seq is 1-based: seq=5 is token-04, so ±1 covers seq 4..=6 (token-03..token-05).
    let ta = render_cat(
        "sess_w",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Around { seq: 5, context: 1 },
            ..Default::default()
        },
    );
    assert!(ta.contains("token-03") && ta.contains("token-04") && ta.contains("token-05"));
    assert!(!ta.contains("token-02") && !ta.contains("token-06"));

    let huge = render_cat(
        "sess_w",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Tail(usize::MAX),
            max_bytes: 0,
            ..Default::default()
        },
    );
    assert!(huge.contains("token-00") && huge.contains("token-39"));

    let over = render_cat(
        "sess_w",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Around {
                seq: usize::MAX,
                context: usize::MAX,
            },
            ..Default::default()
        },
    );
    assert!(over.contains("matched=0") && over.contains("shown=0"));
    let over_j = render_cat(
        "sess_w",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Around {
                seq: 999,
                context: 2,
            },
            format: OutFormat::Json,
            ..Default::default()
        },
    );
    let v: Value = serde_json::from_str(&over_j).unwrap();
    assert_eq!(v["matched"], 0);
    assert_eq!(v["shown"], 0);
    assert_eq!(v["messages"].as_array().unwrap().len(), 0);

    // explicit --role tool without --tools includes tool messages
    let pair_a = assistant_with_calls(&[("r1", "shell")]);
    let pair_t = Message::tool_result(MessageId::new(), "r1", "tool-out-token");
    write_jsonl(
        tmp.path(),
        "sess_r",
        &[
            to_line(&Message::user("user-token")),
            to_line(&pair_a),
            to_line(&pair_t),
        ],
    );
    let tr = load(tmp.path(), "sess_r").unwrap();
    let only_tool = render_cat(
        "sess_r",
        None,
        &tr,
        &CatOptions {
            roles: vec![MsgKind::Tool],
            ..Default::default()
        },
    );
    assert!(only_tool.contains("tool-out-token") && !only_tool.contains("user-token"));

    // Role values serialize as snake_case strings
    assert_eq!(MsgKind::Steer.as_str(), "steer");
    assert_eq!(
        serde_json::to_string(&MsgKind::Interrupted).unwrap(),
        "\"interrupted\""
    );
}

#[test]
fn grep_centers_excerpt_on_match() {
    let tmp = TempDir::new().unwrap();
    let a = assistant_with_calls(&[("g1", "shell")]);
    let res = format!("{}MAGIC_TOKEN_123{}", "x".repeat(5000), "y".repeat(5000));
    let tmsg = Message::tool_result(MessageId::new(), "g1", &res);
    write_jsonl(tmp.path(), "sess_g", &[to_line(&a), to_line(&tmsg)]);
    let t = load(tmp.path(), "sess_g").unwrap();

    let no_grep = render_cat(
        "sess_g",
        None,
        &t,
        &CatOptions {
            tools: true,
            ..Default::default()
        },
    );
    assert!(
        !no_grep.contains("MAGIC_TOKEN_123"),
        "head/tail truncation drops middle without grep"
    );

    let with_grep = render_cat(
        "sess_g",
        None,
        &t,
        &CatOptions {
            tools: true,
            grep: Some("magic_token_123".into()),
            ..Default::default()
        },
    );
    assert!(
        with_grep.contains("MAGIC_TOKEN_123"),
        "grep excerpt must contain needle: {}",
        &with_grep[..with_grep.len().min(600)]
    );
    assert!(
        with_grep.contains("matched=1 shown=1"),
        "non-matching assistant text excluded"
    );
}

#[test]
fn truncate_field_utf8_and_caps() {
    for cap in [0usize, 1, 2, 3, 5, 7, 13, 50, 200, 1000] {
        for s in [
            "汉字🙂emoji🚀结尾ENDMARK".repeat(50),
            "quote \" and \\ slash \n newline \u{1} ctrl".repeat(80),
        ] {
            let (out, cut) = truncate_field(&s, cap, None);
            assert!(out.len() <= cap, "cap={cap} got {} ({out:?})", out.len());
            assert!(cut, "longer input must report truncated");
        }
    }
    let (o, cut) = truncate_field("short", 100, None);
    assert_eq!(o, "short");
    assert!(!cut);
    let (g, _) = truncate_field(
        &format!("{}NEEDLE{}", "a".repeat(3000), "b".repeat(3000)),
        400,
        Some("needle"),
    );
    assert!(g.len() <= 400);
    assert!(g.contains("NEEDLE"), "grep excerpt keeps needle: {g}");
}

fn hostile_transcript(tmp: &Path) -> Transcript {
    let mut lines = Vec::new();
    let mut asg = Message::assistant("短说明");
    let mut calls = Vec::new();
    for i in 0..30 {
        calls.push(ToolCall {
            id: format!("hc{i}"),
            name: "shell".into(),
            arguments: serde_json::json!({"command": "x".repeat(1500)}),
        });
    }
    asg.tool_calls = Some(calls);
    lines.push(to_line(&asg));
    for i in 0..30 {
        let body = format!(
            "第{i}条\n\"quote\" \\slash \u{1}\n{}",
            "\\\"🙂".repeat(3000)
        );
        let mut tm = Message::tool_result(MessageId::new(), format!("hc{i}"), body);
        tm.metadata = Some(HashMap::from([("tool_error".into(), "false".into())]));
        lines.push(to_line(&tm));
    }
    write_jsonl(tmp, "sess_hostile", &lines);
    load(tmp, "sess_hostile").unwrap()
}

#[test]
fn budget_strict_across_formats_and_extreme_inputs() {
    let tmp = TempDir::new().unwrap();
    let t = hostile_transcript(tmp.path());
    let long_sid = "sess_".to_string() + &"s".repeat(100);
    let long_title = "标题\"\\".repeat(80);

    for b in [2000usize, 2001, 2600, 4096, 12000, 30000] {
        for ib in [0usize, 100, 2000] {
            for fmt in [OutFormat::Text, OutFormat::Json, OutFormat::Jsonl] {
                let opts = CatOptions {
                    window: WindowSpec::Around {
                        seq: 16,
                        context: 15,
                    },
                    tools: true,
                    verbose: true,
                    max_bytes: b,
                    item_bytes: ib,
                    format: fmt,
                    ..Default::default()
                };
                let out = render_cat(&long_sid, Some(&long_title), &t, &opts);
                assert!(out.len() <= b, "{fmt:?} B={b} ib={ib} got {}", out.len());
                match fmt {
                    OutFormat::Json => {
                        let v: Value = serde_json::from_str(&out).expect("valid closed json");
                        let msgs = v["messages"].as_array().unwrap();
                        assert_eq!(v["shown"].as_u64().unwrap() as usize, msgs.len());
                        assert!(msgs.len() <= v["matched"].as_u64().unwrap() as usize);
                        assert!(v["omitted_ranges"].as_array().unwrap().len() <= 2);
                        let seqs: Vec<u64> =
                            msgs.iter().map(|m| m["seq"].as_u64().unwrap()).collect();
                        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq ascending");
                        assert_eq!(v["session_id"], long_sid.as_str());
                    }
                    OutFormat::Jsonl => {
                        let lines: Vec<&str> = out.lines().collect();
                        assert!(lines.len() >= 2);
                        let h: Value = serde_json::from_str(lines[0]).unwrap();
                        assert_eq!(h["type"], "header");
                        let s: Value = serde_json::from_str(lines[lines.len() - 1]).unwrap();
                        assert_eq!(s["type"], "summary");
                        assert_eq!(s["shown"].as_u64().unwrap() as usize, lines.len() - 2);
                        for l in &lines[1..lines.len() - 1] {
                            let _: Value = serde_json::from_str(l).unwrap();
                        }
                    }
                    OutFormat::Text => {
                        let last = out.lines().last().unwrap_or("");
                        assert!(
                            last.starts_with("end") || last.starts_with("yomi session cat "),
                            "unexpected last line: {last}"
                        );
                        if last.starts_with("yomi session cat ") {
                            assert!(
                                !last.contains("next:") && !last.contains('('),
                                "pure command line: {last}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Extract real argv tokens after program name via `/bin/sh` (handles single-quote escaping).
#[cfg(unix)]
fn sh_argv_tokens(cmd_line: &str) -> Vec<String> {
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
async fn run_last_line_json(
    tmp: &Path,
    cmd_line: &str,
) -> (crate::commands::session::cat::CatArgs, Value) {
    assert!(cmd_line.starts_with("yomi session cat "));
    assert!(!cmd_line.contains('\n') && !cmd_line.contains('\r'));
    let mut argv = vec!["yomi".to_string()];
    argv.extend(sh_argv_tokens(cmd_line));
    let parsed = <crate::Args as clap::Parser>::try_parse_from(argv)
        .expect("emitted last line must parse with clap");
    let Some(crate::Commands::Session(s)) = parsed.command else {
        panic!("expected session command")
    };
    let crate::SessionsCommands::Cat(c) = s.command else {
        panic!("expected cat subcommand")
    };
    let sid = c.session_id.clone().expect("next cmd carries session id");
    let w = crate::commands::session::cat::resolve_window(&c).unwrap();
    let mut c_json = c.clone();
    c_json.format = OutFormat::Json;
    c_json.json = false;
    let out = crate::commands::session::cat::run_with(tmp, &sid, w, &c_json)
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&out).expect("valid json from replay");
    (c, v)
}

fn collect_seqs(v: &Value) -> BTreeSet<u64> {
    v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["seq"].as_u64().unwrap())
        .collect()
}

fn omitted_seq_set(v: &Value) -> BTreeSet<u64> {
    let mut set = BTreeSet::new();
    for r in v["omitted_ranges"].as_array().unwrap() {
        for x in r[0].as_u64().unwrap()..=r[1].as_u64().unwrap() {
            set.insert(x);
        }
    }
    set
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn next_command_line_restores_omitted_candidates() {
    let tmp = TempDir::new().unwrap();
    let t = hostile_transcript(tmp.path());
    let opts = CatOptions {
        window: WindowSpec::Tail(20),
        tools: true,
        max_bytes: 6000,
        item_bytes: 2000,
        format: OutFormat::Text,
        ..Default::default()
    };
    let out_text = render_cat("sess_hostile", None, &t, &opts);
    let v = {
        let mut j_opts = opts.clone();
        j_opts.format = OutFormat::Json;
        let j = render_cat("sess_hostile", None, &t, &j_opts);
        serde_json::from_str::<Value>(&j).unwrap()
    };
    let shown_seqs = collect_seqs(&v);
    assert!(
        !v["omitted_ranges"].as_array().unwrap().is_empty(),
        "budget must omit some candidates"
    );
    let expected_omitted = omitted_seq_set(&v);
    let last = out_text.lines().last().unwrap();
    let (c, rv) = run_last_line_json(tmp.path(), last).await;
    let _ = c;
    let replay_seqs = collect_seqs(&rv);
    assert!(
        !replay_seqs.is_empty(),
        "next command must show new messages"
    );
    assert!(
        replay_seqs.is_subset(&expected_omitted),
        "next command only returns omitted candidates: {replay_seqs:?} vs {expected_omitted:?}"
    );
    assert!(
        replay_seqs.is_disjoint(&shown_seqs),
        "no overlap with shown"
    );
    if rv["omitted_ranges"].as_array().unwrap().is_empty() {
        assert_eq!(replay_seqs, expected_omitted);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn next_command_full_flags_grep_spaces_quotes_budgets_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let needle = "魔力 'quote' 词";
    // Tool messages need matching assistant tool_calls so they are not orphaned.
    let mut with_assistants = Vec::new();
    for i in 0..30 {
        let mut am = Message::assistant("");
        am.tool_calls = Some(vec![ToolCall {
            id: format!("nq{i}"),
            name: "shell".into(),
            arguments: serde_json::json!({"command": "echo"}),
        }]);
        with_assistants.push(to_line(&am));
        let body = format!(
            "{} {} {}",
            "前".repeat(80),
            needle,
            format!("尾{i}").repeat(120)
        );
        with_assistants.push(to_line(&Message::tool_result(
            MessageId::new(),
            format!("nq{i}"),
            body,
        )));
    }
    write_jsonl(tmp.path(), "sess_grep_rt", &with_assistants);
    let t = load(tmp.path(), "sess_grep_rt").unwrap();
    assert_eq!(t.total, 60);

    let opts = CatOptions {
        window: WindowSpec::Range { from: 1, to: None },
        tools: true,
        verbose: true,
        grep: Some(needle.into()),
        roles: vec![MsgKind::Tool],
        max_bytes: 4000,
        item_bytes: 200,
        format: OutFormat::Text,
    };
    let out_text = render_cat("sess_grep_rt", None, &t, &opts);
    assert!(out_text.len() <= 4000);
    let mut j_opts = opts.clone();
    j_opts.format = OutFormat::Json;
    let v: Value = serde_json::from_str(&render_cat("sess_grep_rt", None, &t, &j_opts)).unwrap();
    let omitted = omitted_seq_set(&v);
    assert!(
        !omitted.is_empty() && v["omitted_ranges"].as_array().unwrap().len() == 1,
        "expected single omitted range for full-flag next cmd: {v}"
    );
    let shown = collect_seqs(&v);

    let last = out_text.lines().last().unwrap();
    let (c, rv) = run_last_line_json(tmp.path(), last).await;
    assert_eq!(
        c.grep.as_deref(),
        Some(needle),
        "exact grep string round-trips shell+clap"
    );
    assert_eq!(c.max_bytes, 4000);
    assert_eq!(c.item_bytes, 200);
    assert!(c.tools, "--tools carried");
    assert_eq!(c.roles, vec![MsgKind::Tool], "--role round-trips");

    let replay_seqs = collect_seqs(&rv);
    assert!(!replay_seqs.is_empty());
    assert!(
        replay_seqs.is_subset(&omitted),
        "replay {replay_seqs:?} subset of omitted {omitted:?}"
    );
    assert!(replay_seqs.is_disjoint(&shown));
    // Every replayed message must contain the grep needle (filter was really applied).
    for m in rv["messages"].as_array().unwrap() {
        let tr = m["tool"]["result"].as_str().unwrap_or("");
        assert!(
            tr.contains(needle),
            "replay message missing grep needle: {m}"
        );
    }
}

#[test]
fn unicode_case_insensitive_snippet_and_find() {
    let s = format!("前导{}尾部", "Äpfel");
    let needle = "äpfel".to_string();
    let span = find_ci_span(&s, &needle).expect("unicode case match");
    assert_eq!(&s[span.0..span.1], "Äpfel");
    let sn = snippet_around(&s, span, 5);
    assert!(sn.contains("Äpfel"), "snippet: {sn}");
    assert!(sn.starts_with('…') || sn.contains("前导"));

    let long = format!("{}NEEDLE{}", "汉".repeat(200), "尾".repeat(200));
    let nl = "needle".to_string();
    let sp = find_ci_span(&long, &nl).unwrap();
    let sn2 = snippet_around(&long, sp, 10);
    assert!(sn2.contains("NEEDLE") && sn2.chars().count() < long.chars().count());
    assert!(sn2.starts_with('…') && sn2.ends_with('…'));

    // ASCII fast path span
    assert_eq!(find_ci_span("abcCALCdef", "calc"), Some((3, 7)));
    assert_eq!(find_ci_span("abc", ""), None);

    // Context-free fold_lower: Greek capital sigma folds to non-final sigma consistently.
    assert_eq!(fold_lower("ΟΣ"), "οσ");
    assert_eq!(find_ci_span("希腊 ΟΣ 尾", &fold_lower("ΟΣ")), Some((7, 11)));

    // snippet_for_field: flattened match branch, whitespace-run raw fallback, and None branch.
    let sn_flat = snippet_for_field("alpha   beta   gamma", "beta", 3).unwrap();
    assert!(sn_flat.contains("beta"), "flattened snippet: {sn_flat}");
    let raw_field = "head aaa   bbb tail";
    let sn_raw = snippet_for_field(raw_field, "aaa   bbb", 2)
        .expect("raw fallback when flattening breaks needle");
    assert!(
        sn_raw.contains("aaa   bbb"),
        "raw fallback snippet must keep raw whitespace needle: {sn_raw}"
    );
    assert_eq!(snippet_for_field("plain text", "absent", 5), None);
}

#[test]
fn empty_and_all_skipped_transcript_outputs() {
    let tmp = TempDir::new().unwrap();
    write_jsonl(
        tmp.path(),
        "sess_e",
        &[to_line(&Message::system("only system"))],
    );
    let t = load(tmp.path(), "sess_e").unwrap();
    assert_eq!(t.total, 0);
    for fmt in [OutFormat::Text, OutFormat::Json, OutFormat::Jsonl] {
        let out = render_cat(
            "sess_e",
            None,
            &t,
            &CatOptions {
                format: fmt,
                max_bytes: 2000,
                ..Default::default()
            },
        );
        assert!(!out.trim().is_empty());
        assert!(out.len() <= 2000);
        match fmt {
            OutFormat::Json => {
                let _: Value = serde_json::from_str(&out).unwrap();
            }
            OutFormat::Jsonl => {
                for l in out.lines() {
                    let _: Value = serde_json::from_str(l).unwrap();
                }
            }
            OutFormat::Text => {}
        }
    }
}

#[test]
fn transcript_path_sanitizes_separators() {
    let p: PathBuf = transcript_path(Path::new("/tmp/data"), "a/b\\c");
    assert!(p.ends_with("sessions/a_b_c.jsonl"));
}

#[test]
fn truncate_field_small_cap_keeps_full_needle_whenever_cap_ge_mlen() {
    let needle = "深层错误原因"; // 18 bytes
    let s = format!("{} {} {}", "前".repeat(500), needle, "后".repeat(800));
    for cap in [
        needle.len(),
        needle.len() + 3,
        25,
        28,
        29,
        30,
        31,
        32,
        40,
        100,
        500,
        1000,
    ] {
        let (out, cut) = truncate_field(&s, cap, Some(needle));
        assert!(cut);
        assert!(out.len() <= cap, "cap={cap} out.len()={}", out.len());
        assert!(
            out.contains(needle),
            "cap={cap} must keep full needle: {out}"
        );
    }
    // ASCII needle at byte 5000
    let s2 = format!("{}{}{}", "x".repeat(5000), "NEEDLE", "y".repeat(5000));
    for cap in [6, 10, 15, 20, 28, 29, 30, 31, 32, 50, 2000] {
        let (out, _) = truncate_field(&s2, cap, Some("needle"));
        assert!(out.len() <= cap, "ascii cap={cap}");
        assert!(out.contains("NEEDLE"), "ascii cap={cap} lost needle: {out}");
    }
}

#[test]
fn find_ci_span_no_partial_expansion_or_zero_width_match() {
    assert_eq!(
        find_ci_span("İ", "i"),
        None,
        "partial expansion of İ must not match bare i"
    );
    assert_eq!(find_ci_span("xİy", "i"), None);
    let s = "Äpfel";
    let (a, b) = find_ci_span(s, "äpfel").expect("Äpfel matches äpfel");
    assert_eq!(&s[a..b], "Äpfel");
    assert!(b > a);
    assert_eq!(find_ci_span("abcCALCdef", "calc"), Some((3, 7)));
}

#[test]
fn grep_matches_only_text_rendered_fields_and_keeps_needle() {
    let tmp = TempDir::new().unwrap();
    let long_tool_name = format!("{}TOOL_NEEDLE_X", "t".repeat(300));
    let mut am = Message::assistant("");
    am.tool_calls = Some(vec![
        ToolCall {
            id: "c_pt".into(),
            name: long_tool_name.clone(),
            arguments: serde_json::json!({"x": 1}),
        },
        ToolCall {
            id: "call_9f8e7d6c".into(),
            name: "agent".into(),
            arguments: serde_json::json!({"prompt": "hi"}),
        },
    ]);
    let mut internal = Message {
        role: Role::Internal,
        content: vec![],
        tool_call_id: Some("call_9f8e7d6c".into()),
        ..Default::default()
    };
    internal.metadata = Some(HashMap::from([
        (
            "subagent_session_id".to_string(),
            "sess_child_meta_1".to_string(),
        ),
        ("parent_tool_id".to_string(), "call_9f8e7d6c".to_string()),
        (
            "subagent_description".to_string(),
            "查 \"A\" 文件".to_string(),
        ),
    ]));
    write_jsonl(tmp.path(), "sess_b2", &[to_line(&am), to_line(&internal)]);
    let t = load(tmp.path(), "sess_b2").unwrap();

    // Fields not rendered by text cat must not match.
    assert!(
        t.items[0]
            .first_match_field("call_9f8e7d6c", false, true)
            .is_none(),
        "parent_tool_id not rendered in text must not match"
    );
    assert!(
        t.items[0]
            .first_match_field("查 \"A\" 文件", false, true)
            .is_none(),
        "description not rendered in text must not match"
    );
    // Fields rendered by text cat must match and survive truncation under cat --grep.
    let opts_sub = CatOptions {
        tools: true,
        grep: Some("sess_child_meta_1".into()),
        ..Default::default()
    };
    let out_sub = render_cat("sess_b2", None, &t, &opts_sub);
    assert!(
        out_sub.contains("matched=1 shown=1") && out_sub.contains("sess_child_meta_1"),
        "{out_sub}"
    );

    let opts_tn = CatOptions {
        tools: true,
        grep: Some("tool_needle_x".into()),
        ..Default::default()
    };
    let out_tn = render_cat("sess_b2", None, &t, &opts_tn);
    assert!(
        out_tn.contains("TOOL_NEEDLE_X"),
        "long tool_name match must survive 200B cap centering: {out_tn}"
    );
}

#[test]
fn grep_keeps_matching_pending_call_under_tight_budget() {
    let tmp = TempDir::new().unwrap();
    let calls: Vec<ToolCall> = (0..40).map(|i| ToolCall {
        id: format!("pc{i}"),
        name: "shell".into(),
        arguments: serde_json::json!({"command": format!("cmd_{i} {}", if i == 39 { "LATE_PENDING_NEEDLE_99" } else { "filler" }) + &"z".repeat(300)}),
    }).collect();
    let mut am = Message::assistant("assistant with many pending");
    am.tool_calls = Some(calls);
    write_jsonl(tmp.path(), "sess_many_pend", &[to_line(&am)]);
    let t = load(tmp.path(), "sess_many_pend").unwrap();
    let opts = CatOptions {
        tools: true,
        grep: Some("LATE_PENDING_NEEDLE_99".into()),
        max_bytes: 2500,
        ..Default::default()
    };
    // Directly force pending_max=1: matching pending call must be selected first.
    let one_cap = FieldCaps {
        text: 2000,
        args: 200,
        thinking: 800,
        pending_max: 1,
    };
    let prep = prepare_out(&t.items[0], one_cap, &opts, Some("late_pending_needle_99"));
    assert!(
        prep.text_block.contains("LATE_PENDING_NEEDLE_99"),
        "pending_max=1 must keep matching pending: {}",
        prep.text_block
    );
    let out = render_cat("sess_many_pend", None, &t, &opts);
    assert!(out.len() <= 2500);
    assert!(
        out.contains("LATE_PENDING_NEEDLE_99"),
        "matching pending call must not be dropped by pending_max scaling: {out}"
    );
}

#[test]
fn budget_strict_with_hostile_session_id_title_and_empty_match() {
    let tmp = TempDir::new().unwrap();
    let sid = "\u{1}".repeat(249);
    let mut msgs = Vec::new();
    for i in 0..100 {
        let mut m = Message::assistant(format!("reply {i} {}", "正文".repeat(200)));
        m.content = vec![
            ContentBlock::Text {
                text: format!("reply {i} {}", "正文".repeat(200)),
            },
            ContentBlock::Thinking {
                thinking: "思考".repeat(200),
                signature: None,
            },
        ];
        msgs.push(to_line(&m));
    }
    write_jsonl(tmp.path(), &sid, &msgs);
    let t = load(tmp.path(), &sid).unwrap();
    for title in [None, Some("\u{1}".repeat(100)), Some("\\".repeat(50))] {
        for fmt in [OutFormat::Text, OutFormat::Json, OutFormat::Jsonl] {
            for window in [
                WindowSpec::Around {
                    seq: 50,
                    context: 10,
                },
                WindowSpec::Around {
                    seq: 9999,
                    context: 2,
                },
                WindowSpec::Range {
                    from: 50,
                    to: Some(50),
                },
            ] {
                let opts = CatOptions {
                    window,
                    tools: true,
                    verbose: true,
                    max_bytes: 2000,
                    item_bytes: 100,
                    format: fmt,
                    ..Default::default()
                };
                let out = render_cat(&sid, title.as_deref(), &t, &opts);
                assert!(
                    out.len() <= 2000,
                    "{fmt:?} window={window:?} got {}",
                    out.len()
                );
                match fmt {
                    OutFormat::Json => {
                        let _: Value = serde_json::from_str(&out).expect("closed json");
                    }
                    OutFormat::Jsonl => {
                        for l in out.lines() {
                            let _: Value = serde_json::from_str(l).unwrap();
                        }
                    }
                    OutFormat::Text => assert!(!out.trim().is_empty()),
                }
            }
        }
    }
}

#[test]
fn load_skips_torn_invalid_utf8_line_and_keeps_rest() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess_torn";
    let p = transcript_path(tmp.path(), sid);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let l1 = serde_json::to_string(&Message::user("first valid 中文 token_one")).unwrap();
    let l3 = serde_json::to_string(&Message::user("last valid token_two")).unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(l1.as_bytes());
    bytes.push(b'\n');
    // Half-written JSON ending mid-way inside a 3-byte UTF-8 char (torn write on SIGKILL)
    bytes.extend_from_slice(b"{\"role\":\"user\",\"content\":\"\xe4\xb8");
    bytes.push(b'\n');
    bytes.extend_from_slice(l3.as_bytes());
    bytes.push(b'\n');
    std::fs::write(&p, bytes).unwrap();

    let t = load(tmp.path(), sid).expect("torn invalid utf8 line must not fail whole load");
    assert_eq!(t.total, 2, "valid lines preserved");
    assert_eq!(t.unparsed_count, 1, "torn line counted as unparsed");
    assert!(t.items[0].text.contains("token_one") && t.items[1].text.contains("token_two"));
}
