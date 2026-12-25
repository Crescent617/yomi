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
                signature: None,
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
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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

    let out = render_cat(
        "sess_w",
        None,
        &t,
        &CatOptions::default(),
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
            signature: None,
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
                let out = render_cat(&long_sid, Some(&long_title), &t, &opts, 16_000);
                assert!(out.len() <= b, "{fmt:?} B={b} ib={ib} got {}", out.len());
                match fmt {
                    OutFormat::Json => {
                        let v: Value = serde_json::from_str(&out).expect("valid closed json");
                        let msgs = v["messages"].as_array().unwrap();
                        assert_eq!(v["shown"].as_u64().unwrap() as usize, msgs.len());
                        assert!(msgs.len() <= v["matched"].as_u64().unwrap() as usize);
                        assert!(omitted_seq_set(&v).is_disjoint(&collect_seqs(&v)));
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
    let mut parts: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    if out.stdout.last() == Some(&0) {
        parts.pop();
    }
    parts
        .into_iter()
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
    let out = crate::commands::session::cat::run_with(tmp, &sid, w, &c_json, 16_000)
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
    let out_text = render_cat("sess_hostile", None, &t, &opts, 16_000);
    let v = {
        let mut j_opts = opts.clone();
        j_opts.format = OutFormat::Json;
        let j = render_cat("sess_hostile", None, &t, &j_opts, 16_000);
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
            signature: None,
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
    let out_text = render_cat("sess_grep_rt", None, &t, &opts, 16_000);
    assert!(out_text.len() <= 4000);
    let mut j_opts = opts.clone();
    j_opts.format = OutFormat::Json;
    let v: Value =
        serde_json::from_str(&render_cat("sess_grep_rt", None, &t, &j_opts, 16_000)).unwrap();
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
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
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
            signature: None,
        },
        ToolCall {
            id: "call_9f8e7d6c".into(),
            name: "agent".into(),
            arguments: serde_json::json!({"prompt": "hi"}),
            signature: None,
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
    let out_sub = render_cat(
        "sess_b2",
        None,
        &t,
        &opts_sub,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(
        out_sub.contains("matched=1 shown=1") && out_sub.contains("sess_child_meta_1"),
        "{out_sub}"
    );

    let opts_tn = CatOptions {
        tools: true,
        grep: Some("tool_needle_x".into()),
        ..Default::default()
    };
    let out_tn = render_cat(
        "sess_b2",
        None,
        &t,
        &opts_tn,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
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
        signature: None,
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
        args: 200,
        pending_max: 1,
        ..FieldCaps::for_item(&t.items[0], 2_000)
    };
    let prep = prepare_out(&t.items[0], one_cap, &opts, Some("late_pending_needle_99"));
    assert!(
        prep.body.contains("LATE_PENDING_NEEDLE_99"),
        "pending_max=1 must keep matching pending: {}",
        prep.body
    );
    let out = render_cat(
        "sess_many_pend",
        None,
        &t,
        &opts,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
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
                let out = render_cat(
                    &sid,
                    title.as_deref(),
                    &t,
                    &opts,
                    kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
                );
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

#[test]
fn cat_outer_cap_warning_on_first_line_within_budget() {
    let outer = kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH;
    let tmp = TempDir::new().unwrap();
    let body = "x".repeat(600);
    let lines: Vec<String> = (0..40)
        .map(|i| to_line(&Message::user(format!("row-{i:02} {body}"))))
        .collect();
    let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());

    // Default budget: no warning, strict <= 12000.
    let def = render_cat("sess_warn", None, &t, &CatOptions::default(), outer);
    assert!(def.len() <= DEFAULT_MAX_BYTES);
    assert!(!def.starts_with("warn "), "{def:.200}");

    // Unlimited budget on ~25KB natural output fits within default 30KB outer limit: no warning.
    let unlim = render_cat(
        "sess_warn",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Range {
                from: 1,
                to: Some(40),
            },
            max_bytes: 0,
            ..Default::default()
        },
        outer,
    );
    assert!(
        unlim.len() > 20_000 && unlim.len() < outer,
        "len={}",
        unlim.len()
    );
    assert!(!unlim.starts_with("warn "), "{unlim:.200}");
    assert!(unlim.contains("end shown=40 matched=40"), "{unlim:.200}");

    // Explicit budget 20_000 below default outer limit: budgeted without warning.
    let cap20k = render_cat(
        "sess_warn",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Range {
                from: 1,
                to: Some(40),
            },
            max_bytes: 20_000,
            ..Default::default()
        },
        outer,
    );
    assert!(!cap20k.starts_with("warn "), "{cap20k:.200}");
    assert!(cap20k.len() <= 20_000, "len={}", cap20k.len());

    // Larger fixture (~44KB natural > 30KB outer limit): warns on first line.
    let big_body = "x".repeat(1_100);
    let big_lines: Vec<String> = (0..40)
        .map(|i| to_line(&Message::user(format!("row-{i:02} {big_body}"))))
        .collect();
    let tb = parse_bytes(format!("{}\n", big_lines.join("\n")).as_bytes(), tmp.path());
    let natural_big = render_cat(
        "sess_warn",
        None,
        &tb,
        &CatOptions {
            window: WindowSpec::Range {
                from: 1,
                to: Some(40),
            },
            max_bytes: 0,
            ..Default::default()
        },
        1_000_000,
    );
    assert!(natural_big.len() > 40_000, "len={}", natural_big.len());
    let warn_prefix = format!(
        "warn output exceeds {outer}B outer shell limit; narrow --from/--to or --grep, or redirect to file\n"
    );

    let w0 = render_cat(
        "sess_warn",
        None,
        &tb,
        &CatOptions {
            window: WindowSpec::Range {
                from: 1,
                to: Some(40),
            },
            max_bytes: 0,
            ..Default::default()
        },
        outer,
    );
    assert!(w0.starts_with(&warn_prefix), "{w0:.200}");
    assert_eq!(w0.len(), warn_prefix.len() + natural_big.len());

    // Explicit budget above outer cap: single warning prepended AND total <= max_bytes.
    let w40 = render_cat(
        "sess_warn",
        None,
        &tb,
        &CatOptions {
            window: WindowSpec::Range {
                from: 1,
                to: Some(40),
            },
            max_bytes: 40_000,
            ..Default::default()
        },
        outer,
    );
    assert!(w40.starts_with(&warn_prefix), "{w40:.200}");
    assert!(w40.len() <= 40_000, "len={}", w40.len());
    assert!(
        !w40[warn_prefix.len()..].starts_with("warn output exceeds"),
        "duplicate warn prefix"
    );

    // Small output with unlimited budget: no warning.
    let small_t = parse_bytes(
        format!("{}\n", lines[..2].join("\n")).as_bytes(),
        tmp.path(),
    );
    let small = render_cat(
        "sess_warn",
        None,
        &small_t,
        &CatOptions {
            max_bytes: 0,
            ..Default::default()
        },
        outer,
    );
    assert!(!small.starts_with("warn "), "{small:.200}");
}
#[test]
fn cat_item_cut_note_lists_seqs_before_end_line_and_respects_budget() {
    let tmp = TempDir::new().unwrap();
    let long = format!("needle_mid_{}", "a".repeat(4800));
    let lines = [
        to_line(&Message::user("short one")),
        to_line(&Message::user(long)),
        to_line(&Message::assistant("short two")),
    ];
    let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());

    // Default item_bytes=2000 cuts seq 2 -> note appears once before end line.
    let out = render_cat(
        "sess_cut",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Tail(10),
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(out.len() <= DEFAULT_MAX_BYTES);
    let notes: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("note item-bytes cut seq "))
        .collect();
    assert_eq!(notes.len(), 1, "expected one note line: {out}");
    let note = notes[0];
    assert_eq!(note_seq_list(note), "2", "{note}");
    assert!(
        note.contains("--around 2")
            && note.contains("--context 0")
            && note.contains("--item-bytes 0 --max-bytes 0")
            && note.contains("; re-read one: yomi session cat "),
        "{note}"
    );
    let pos_note = out.find(note).unwrap();
    let pos_end = out.find("end shown=").unwrap();
    assert!(pos_note < pos_end, "note must precede end line: {out}");
    let last = out.lines().last().unwrap();
    assert!(
        last.starts_with("end") || last.starts_with("yomi session cat "),
        "last={last}"
    );

    // item_bytes=0 -> no note.
    let out0 = render_cat(
        "sess_cut",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Tail(10),
            item_bytes: 0,
            max_bytes: 0,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(!out0.contains("note item-bytes cut seq "), "{out0}");

    // Tight total budget with many cut items -> strict <= max_bytes and last line valid.
    let many_lines: Vec<String> = (0..30)
        .map(|i| to_line(&Message::user(format!("m{i} {}", "z".repeat(1500)))))
        .collect();
    let tm = parse_bytes(
        format!("{}\n", many_lines.join("\n")).as_bytes(),
        tmp.path(),
    );
    for budget in [2000usize, 3000, 12000, 20000] {
        let out_b = render_cat(
            "sess_cut_many",
            None,
            &tm,
            &CatOptions {
                window: WindowSpec::Tail(30),
                max_bytes: budget,
                ..Default::default()
            },
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
        );
        assert!(
            out_b.len() <= budget,
            "budget={budget} got len={}",
            out_b.len()
        );
        let last_b = out_b.lines().last().unwrap_or("");
        assert!(
            last_b.starts_with("end") || last_b.starts_with("yomi session cat "),
            "budget={budget} last={last_b}"
        );
        for l in out_b
            .lines()
            .filter(|l| l.starts_with("note item-bytes cut"))
        {
            assert!(out_b.find(l).unwrap() < out_b.find("end shown=").unwrap());
        }
    }
}

fn note_seq_list(line: &str) -> &str {
    let after = line.split_once(" cut seq ").expect("note has cut seq").1;
    let end = after.find([';', ' ']).unwrap_or(after.len());
    &after[..end]
}

#[cfg(unix)]
fn note_re_read_cmds(out: &str) -> Vec<String> {
    out.lines()
        .filter(|l| {
            l.starts_with("note item-bytes cut seq ") || l.starts_with("note budget cut seq ")
        })
        .filter_map(|l| l.split_once("; re-read one: ").map(|(_, c)| c.to_string()))
        .collect()
}

#[cfg(unix)]
async fn run_shell_cat_cmd(
    data_dir: &Path,
    cmd: &str,
) -> (crate::commands::session::cat::CatArgs, String) {
    assert!(cmd.starts_with("yomi session cat "), "{cmd}");
    assert!(
        !cmd.contains('\n') && !cmd.contains('\r'),
        "single line: {cmd:?}"
    );
    let mut argv = vec!["yomi".to_string()];
    argv.extend(sh_argv_tokens(cmd));
    let parsed = <crate::Args as clap::Parser>::try_parse_from(argv)
        .unwrap_or_else(|e| panic!("note/next cmd must parse with clap: {cmd}\n{e}"));
    let Some(crate::Commands::Session(s)) = parsed.command else {
        panic!("session")
    };
    let crate::SessionsCommands::Cat(c) = s.command else {
        panic!("cat")
    };
    let sid = c.session_id.clone().expect("explicit session id in cmd");
    let w = crate::commands::session::cat::resolve_window(&c).unwrap();
    let out = crate::commands::session::cat::run_with(
        data_dir,
        &sid,
        w,
        &c,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    (c, out)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cat_note_re_read_roundtrips_tool_thinking_and_pending() {
    let tmp = TempDir::new().unwrap();
    let sid = "sess note rt";
    let mut am_tool = Message::assistant("");
    am_tool.content = vec![];
    am_tool.tool_calls = Some(vec![ToolCall {
        id: "tc_long".into(),
        name: "shell".into(),
        arguments: serde_json::json!({"command": "run"}),
        signature: None,
    }]);
    let tool_res = Message::tool_result(
        MessageId::new(),
        "tc_long",
        format!("{}TAIL_MARKER_TOOL_END", "r".repeat(18_000)),
    );
    let think_body = format!("{}THINK_END_MARK", "t".repeat(1_500));
    let am_think = Message::assistant_with_thinking("visible answer", &think_body);
    let mut am_pend = Message::assistant("");
    am_pend.content = vec![];
    am_pend.tool_calls = Some(vec![ToolCall {
        id: "tc_pend".into(),
        name: "shell_long_pending".into(),
        arguments: serde_json::json!({"command": format!("{}PENDING_END_MARK", "p".repeat(2_500))}),
        signature: None,
    }]);
    write_jsonl(
        tmp.path(),
        sid,
        &[
            to_line(&am_tool),
            to_line(&tool_res),
            to_line(&am_think),
            to_line(&am_pend),
        ],
    );

    let args = crate::commands::session::cat::CatArgs {
        session_id: Some(sid.into()),
        tail: None,
        from: None,
        to: None,
        around: None,
        context: None,
        roles: Vec::new(),
        tools: true,
        verbose: true,
        grep: None,
        max_bytes: 12_000,
        item_bytes: 2_000,
        format: OutFormat::Text,
        json: false,
    };
    let w = crate::commands::session::cat::resolve_window(&args).unwrap();
    let out = crate::commands::session::cat::run_with(
        tmp.path(),
        sid,
        w,
        &args,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    )
    .await
    .unwrap();
    assert!(out.len() <= 12_000, "len={}", out.len());
    let note_line = out
        .lines()
        .find(|l| l.starts_with("note item-bytes cut seq "))
        .expect("item-bytes cut note expected");
    assert_eq!(note_seq_list(note_line), "2,3,4", "{note_line}");
    assert!(
        note_line.contains(" --tools") && note_line.contains(" --verbose"),
        "{note_line}"
    );
    assert!(out.find(note_line).unwrap() < out.find("end shown=").unwrap());

    let cmds = note_re_read_cmds(&out);
    assert_eq!(cmds.len(), 1);
    let base_cmd = &cmds[0];
    assert!(
        base_cmd.contains(" --item-bytes 0 --max-bytes 0 -- "),
        "{base_cmd}"
    );
    assert!(base_cmd.ends_with("-- 'sess note rt'"), "{base_cmd}");

    for (seq, marker) in [
        (2, "TAIL_MARKER_TOOL_END"),
        (3, "THINK_END_MARK"),
        (4, "PENDING_END_MARK"),
    ] {
        let c = if seq == 2 {
            base_cmd.clone()
        } else {
            base_cmd.replacen("--around 2", &format!("--around {seq}"), 1)
        };
        let (_, replay) = run_shell_cat_cmd(tmp.path(), &c).await;
        assert!(
            replay.contains(marker),
            "seq {seq} replay missing {marker}:\n{replay}"
        );
        assert!(
            !replay.contains("note item-bytes cut") && !replay.contains("note budget cut"),
            "re-read must not re-cut item (seq {seq}):\n{replay}"
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cat_note_distinguishes_budget_cut_and_item_bytes_zero() {
    let tmp = TempDir::new().unwrap();
    let lines: Vec<String> = (0..6)
        .map(|i| to_line(&Message::user(format!("m{i} {}", "z".repeat(1_490)))))
        .collect();
    write_jsonl(tmp.path(), "sess_bcut", &lines);
    let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());

    let budget_out = render_cat(
        "sess_bcut",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Tail(6),
            max_bytes: 4_500,
            item_bytes: 2_000,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(budget_out.len() <= 4_500, "len={}", budget_out.len());
    assert!(
        !budget_out.contains("note item-bytes cut seq "),
        "budget scaling must not be labeled item-bytes cut:\n{budget_out}"
    );
    let bnote = budget_out
        .lines()
        .find(|l| l.starts_with("note budget cut seq "))
        .expect("expected budget cut note");
    assert!(budget_out.find(bnote).unwrap() < budget_out.find("end shown=").unwrap());
    let cmds = note_re_read_cmds(&budget_out);
    assert_eq!(cmds.len(), 1);
    let (_, replay) = run_shell_cat_cmd(tmp.path(), &cmds[0]).await;
    assert!(!replay.contains("note budget cut"), "{replay}");
    assert!(!replay.contains("note item-bytes cut"), "{replay}");

    // item_bytes = 0 with tight budget never emits item-bytes cut note.
    let ib0 = render_cat(
        "sess_bcut",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Tail(6),
            max_bytes: 2_500,
            item_bytes: 0,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(ib0.len() <= 2_500);
    assert!(!ib0.contains("note item-bytes cut seq "), "{ib0}");
}

#[test]
fn item_bytes_zero_is_truly_uncapped_and_meta_overflow_marked() {
    let tmp = TempDir::new().unwrap();
    let long_tname = format!("tool_{}", "n".repeat(40));
    let mut am_t = Message::assistant("");
    am_t.content = vec![];
    am_t.tool_calls = Some(vec![ToolCall {
        id: "call_id_long_12345".into(),
        name: long_tname.clone(),
        arguments: serde_json::json!({"a": 1}),
        signature: None,
    }]);
    let trow = Message::tool_result(MessageId::new(), "call_id_long_12345", "ok");
    // Pending with 10 meta keys, long key, long value via two Internal rows? Use single Internal with all keys.
    let mut am_p = Message::assistant("");
    am_p.content = vec![];
    am_p.tool_calls = Some(vec![ToolCall {
        id: "pc_meta".into(),
        name: "pend_name_long".into(),
        arguments: serde_json::json!({"k": "v"}),
        signature: None,
    }]);
    let mut meta = HashMap::new();
    for i in 0..10 {
        meta.insert(format!("k{i}"), format!("val{i}"));
    }
    meta.insert("long_value_key".into(), "v".repeat(260));
    let long_key = "k".repeat(130);
    meta.insert(long_key.clone(), "short".into());
    let mut im = Message {
        role: Role::Internal,
        content: vec![],
        tool_call_id: Some("pc_meta".into()),
        ..Default::default()
    };
    im.metadata = Some(meta);
    write_jsonl(
        tmp.path(),
        "sess_i0",
        &[to_line(&am_t), to_line(&trow), to_line(&am_p), to_line(&im)],
    );
    let t = load(tmp.path(), "sess_i0").unwrap();
    assert_eq!(
        t.items.iter().filter(|i| i.kind == MsgKind::Tool).count(),
        1
    );

    // I = 0: nothing cut at base, even with short tool_result and long names/keys/meta values.
    let text0 = render_cat(
        "sess_i0",
        None,
        &t,
        &CatOptions {
            tools: true,
            item_bytes: 0,
            max_bytes: 0,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(!text0.contains("note item-bytes cut"), "{text0}");
    assert!(
        text0.contains(&format!("## tool {long_tname} #")),
        "{text0}"
    );
    assert!(text0.contains("result:\nok"), "{text0}");
    assert!(
        text0.contains("pending tool pend_name_long (no result):"),
        "{text0}"
    );

    let json0 = render_cat(
        "sess_i0",
        None,
        &t,
        &CatOptions {
            tools: true,
            item_bytes: 0,
            max_bytes: 0,
            format: OutFormat::Json,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    let v0: Value = serde_json::from_str(&json0).unwrap();
    for m in v0["messages"].as_array().unwrap() {
        assert!(m.get("truncated").is_none(), "I=0 must not truncate: {m}");
    }
    let pmsg = v0["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m.get("pending_calls").is_some())
        .expect("pending message")
        .clone();
    let meta_out = pmsg["pending_calls"][0]["meta"].as_object().unwrap();
    // 12 input keys -> at I=0 all preserved.
    assert_eq!(meta_out.len(), 12, "{meta_out:?}");
    assert_eq!(meta_out["long_value_key"].as_str().unwrap().len(), 260);
    assert_eq!(meta_out[long_key.as_str()].as_str().unwrap(), "short");

    // I = 2000: meta >8 keys or long value/key truncated -> truncated flags pending_calls.
    let json_def = render_cat(
        "sess_i0",
        None,
        &t,
        &CatOptions {
            tools: true,
            item_bytes: 2_000,
            max_bytes: 0,
            format: OutFormat::Json,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    let vd: Value = serde_json::from_str(&json_def).unwrap();
    let pdef = vd["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m.get("pending_calls").is_some())
        .expect("pending message");
    let trunc: Vec<&str> = pdef["truncated"]
        .as_array()
        .expect("meta cut must be flagged in truncated")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(trunc.contains(&"pending_calls"), "{trunc:?}");
}

#[test]
fn grep_and_budget_never_show_empty_or_needleless_blocks() {
    let tmp = TempDir::new().unwrap();
    let u = Message::user(format!("{}magicneedle{}", "a".repeat(900), "b".repeat(950)));
    let mut am = Message::assistant("");
    am.content = vec![];
    am.tool_calls = Some(vec![ToolCall {
        id: "pc_needle".into(),
        name: "shell".into(),
        arguments: serde_json::json!({"command": "magicneedle --flag value"}),
        signature: None,
    }]);
    write_jsonl(tmp.path(), "sess_b2repro", &[to_line(&u), to_line(&am)]);
    let t = load(tmp.path(), "sess_b2repro").unwrap();

    let out = render_cat(
        "sess_b2repro",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Range {
                from: 1,
                to: Some(2),
            },
            tools: true,
            grep: Some("magicneedle".into()),
            max_bytes: 2_400,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(out.len() <= 2_400, "len={}", out.len());
    let mut shown_blocks = 0;
    for chunk in out.split("\n\n") {
        if chunk.starts_with("## ") {
            shown_blocks += 1;
            assert!(
                chunk.to_lowercase().contains("magicneedle"),
                "shown block lost grep needle:\n{chunk}\nfull:\n{out}"
            );
        }
    }
    if out.contains("## assistant #2") {
        assert!(
            out.contains("pending tool shell") && shown_blocks >= 1,
            "seq2 pending must render with needle when shown: {out}"
        );
    }

    // Spec-1: non-grep budget scaling must not show bare-header blocks with all body fields empty.
    let big: Vec<String> = (0..8)
        .map(|i| to_line(&Message::user(format!("u{i} {}", "文".repeat(600)))))
        .collect();
    let tb = parse_bytes(format!("{}\n", big.join("\n")).as_bytes(), tmp.path());
    for budget in [2_050usize, 2_300, 2_600, 3_100] {
        let j = render_cat(
            "sess_empty_chk",
            None,
            &tb,
            &CatOptions {
                window: WindowSpec::Tail(8),
                max_bytes: budget,
                format: OutFormat::Json,
                ..Default::default()
            },
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
        );
        assert!(j.len() <= budget, "budget={budget} len={}", j.len());
        let v: Value = serde_json::from_str(&j).unwrap();
        for m in v["messages"].as_array().unwrap() {
            let text = m["text"].as_str().unwrap_or("");
            assert!(
                !text.is_empty(),
                "budget={budget} showed bare-header item with empty text: {m}\n{j}"
            );
        }
    }
}

#[test]
fn tool_is_error_per_row_pending_meta_last_map_and_thinking_join() {
    let tmp = TempDir::new().unwrap();
    let mut am = Message::assistant("t");
    am.content = vec![
        ContentBlock::Thinking {
            thinking: "foo".into(),
            signature: None,
        },
        ContentBlock::Thinking {
            thinking: "bar".into(),
            signature: None,
        },
        ContentBlock::Text { text: "t".into() },
    ];
    am.tool_calls = Some(vec![
        ToolCall {
            id: "c_dup".into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
            signature: None,
        },
        ToolCall {
            id: "c_prefix".into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
            signature: None,
        },
        ToolCall {
            id: "c_pend".into(),
            name: "agent".into(),
            arguments: serde_json::json!({}),
            signature: None,
        },
    ]);
    let mut t1 = Message::tool_result(MessageId::from("m_t1".to_string()), "c_dup", "failed body");
    t1.metadata = Some(HashMap::from([("tool_error".into(), "true".into())]));
    let t2 = Message::tool_result(MessageId::from("m_t2".to_string()), "c_dup", "ok body");
    let t3 = Message::tool_result(
        MessageId::from("m_t3".to_string()),
        "c_prefix",
        "Error: second failed",
    );
    let mk_internal = |id: &str, kv: &[(&str, &str)]| Message {
        role: Role::Internal,
        id: MessageId::from(id.to_string()),
        content: vec![],
        tool_call_id: Some("c_dup".into()),
        metadata: Some(
            kv.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        ),
        ..Default::default()
    };
    // Internal rows try to overwrite tool_error meta to "false" — must not affect original Tool row is_error.
    let im1 = mk_internal("im1", &[("tool_error", "false")]);
    let mk_pend_im = |id: &str, kv: &[(&str, &str)]| Message {
        role: Role::Internal,
        id: MessageId::from(id.to_string()),
        content: vec![],
        tool_call_id: Some("c_pend".into()),
        metadata: Some(
            kv.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        ),
        ..Default::default()
    };
    let ip1 = mk_pend_im(
        "ip1",
        &[("subagent_session_id", "s_old"), ("stale_key", "stale_val")],
    );
    let ip2 = mk_pend_im("ip2", &[("subagent_session_id", "s_new")]);

    write_jsonl(
        tmp.path(),
        "sess_perrow",
        &[
            to_line(&am),
            to_line(&t1),
            to_line(&t2),
            to_line(&t3),
            to_line(&im1),
            to_line(&ip1),
            to_line(&ip2),
        ],
    );
    let t = load(tmp.path(), "sess_perrow").unwrap();
    let tools: Vec<&Item> = t.items.iter().filter(|i| i.kind == MsgKind::Tool).collect();
    assert_eq!(tools.len(), 3, "3 tool items: {:#?}", t.items.len());
    assert_eq!(tools[0].tool_result, "failed body");
    assert!(tools[0].is_error, "row1 tool_error=true must stay true");
    assert_eq!(tools[1].tool_result, "ok body");
    assert!(
        !tools[1].is_error,
        "row2 ok body must be false despite same call id"
    );
    assert_eq!(tools[2].tool_result, "Error: second failed");
    assert!(tools[2].is_error, "Error: prefix row must stay true");

    assert_eq!(
        t.items[0].thinking, "foo\nbar",
        "thinking blocks joined by newline"
    );
    assert!(
        t.items[0]
            .first_match_field(&fold_lower("foobar"), true, false)
            .is_none(),
        "cross-block fake match must not occur"
    );
    assert!(t.items[0].first_match_field("bar", true, false).is_some());

    let pending = &t.items[0].pending;
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0]
            .meta
            .get("subagent_session_id")
            .map(String::as_str),
        Some("s_new")
    );
    assert!(
        !pending[0].meta.contains_key("stale_key"),
        "last Internal map replaces earlier map (from_storage tool_meta_index rule): {:?}",
        pending[0].meta
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn commands_handle_hyphen_and_control_char_session_ids() {
    let tmp = TempDir::new().unwrap();
    // Leading-hyphen session id (orphan file named `-s.jsonl`).
    let sid_hy = "-s";
    let msgs: Vec<Message> = (0..20)
        .map(|i| Message::user(format!("u{i} {}", "x".repeat(600))))
        .collect();
    let lines: Vec<String> = msgs.iter().map(to_line).collect();
    write_jsonl(tmp.path(), sid_hy, &lines);
    let out = render_cat(
        sid_hy,
        None,
        &parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path()),
        &CatOptions {
            window: WindowSpec::Tail(20),
            max_bytes: 2_500,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    let last = out.lines().last().unwrap();
    assert!(last.starts_with("yomi session cat "), "last={last}");
    assert!(
        last.ends_with(" -- -s"),
        "flags before `--` then id: {last}"
    );
    let (c, replay) = run_shell_cat_cmd(tmp.path(), last).await;
    assert_eq!(c.session_id.as_deref(), Some("-s"));
    assert!(!replay.trim().is_empty());

    // Control chars in orphan filename stem: no command lines emitted, last line stays `end`.
    for bad_sid in ["id\nwith_newline", "id\u{1b}esc", "id\rreturn"] {
        let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());
        let out_c = render_cat(
            bad_sid,
            None,
            &t,
            &CatOptions {
                window: WindowSpec::Tail(20),
                max_bytes: 2_500,
                ..Default::default()
            },
            kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
        );
        assert!(
            !out_c.lines().any(|l| l.starts_with("yomi session cat ")),
            "no command line for control-char session id: {out_c}"
        );
        assert!(
            out_c.lines().last().unwrap_or("").starts_with("end"),
            "{out_c}"
        );
        assert!(!out_c.contains(&format!("'{bad_sid}'")));
        for l in out_c.lines().filter(|l| l.starts_with("note ")) {
            assert!(
                !l.chars().any(|ch| ch.is_control()),
                "note line clean: {l:?}"
            );
        }
    }

    // Control chars in --grep next cmd never split last line; hyphen grep uses --grep= attached form.
    let hg_lines: Vec<String> = (0..20)
        .map(|i| {
            to_line(&Message::user(format!(
                "u{i} --line flag {}",
                "x".repeat(600)
            )))
        })
        .collect();
    write_jsonl(tmp.path(), "sess_hy_grep", &hg_lines);
    let t2 = parse_bytes(format!("{}\n", hg_lines.join("\n")).as_bytes(), tmp.path());
    let hyphen_grep = render_cat(
        "sess_hy_grep",
        None,
        &t2,
        &CatOptions {
            window: WindowSpec::Tail(20),
            max_bytes: 2_500,
            grep: Some("--line".into()),
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    let (c_g, _) = run_shell_cat_cmd(tmp.path(), hyphen_grep.lines().last().unwrap()).await;
    assert_eq!(c_g.grep.as_deref(), Some("--line"), "{hyphen_grep}");
}

#[test]
fn unparsed_count_appears_in_text_header_when_nonzero() {
    let tmp = TempDir::new().unwrap();
    let lines = [
        to_line(&Message::user("ok1")),
        "{\"role\":\"user\"".to_string(),
        to_line(&Message::user("ok2")),
    ];
    let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());
    assert_eq!(t.unparsed_count, 1);
    let out = render_cat(
        "sess_unp",
        None,
        &t,
        &CatOptions::default(),
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(out.lines().next().unwrap().contains(" unparsed=1"), "{out}");
    let clean = render_cat(
        "sess_unp",
        None,
        &parse_bytes(
            format!("{}\n", to_line(&Message::user("ok"))).as_bytes(),
            tmp.path(),
        ),
        &CatOptions::default(),
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(!clean.contains("unparsed="), "{clean}");
}

#[test]
fn outer_cap_warn_uses_given_outer_limit() {
    let default_outer = kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH;
    assert_eq!(default_outer, 30_000);
    let tmp = TempDir::new().unwrap();

    // Find natural body ~18KB (between legacy 16K and new 30K defaults).
    let mut chosen_lines = None;
    for n in (12_000..22_000).step_by(17) {
        let lines: Vec<String> = (0..8)
            .map(|i| to_line(&Message::user(format!("r{i} {}", "y".repeat(n / 8)))))
            .collect();
        let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());
        let natural = render_cat(
            "sess_w",
            None,
            &t,
            &CatOptions {
                window: WindowSpec::Range {
                    from: 1,
                    to: Some(8),
                },
                max_bytes: 0,
                item_bytes: 0,
                ..Default::default()
            },
            1_000_000,
        );
        if (17_500..=18_500).contains(&natural.len()) {
            chosen_lines = Some(lines);
            break;
        }
    }
    let lines = chosen_lines.expect("found natural size in 17.5k..18.5k");
    let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());

    // Default 30K outer limit: ~18KB output never warns, even with unlimited or >16K budget.
    for budget in [18_500usize, 20_000, 0] {
        let out = render_cat(
            "sess_w",
            None,
            &t,
            &CatOptions {
                window: WindowSpec::Range {
                    from: 1,
                    to: Some(8),
                },
                max_bytes: budget,
                item_bytes: 0,
                ..Default::default()
            },
            default_outer,
        );
        assert!(
            !out.starts_with("warn "),
            "must not warn at default 30K (B={budget}): {out:.120}"
        );
        if budget != 0 {
            assert!(out.len() <= budget, "len={} budget={budget}", out.len());
        }
    }

    // Custom outer_limit=20_000 respected: ~18KB below it stays clean at max_bytes=20_000 and 0.
    for budget in [20_000usize, 25_000, 0] {
        let out = render_cat(
            "sess_w",
            None,
            &t,
            &CatOptions {
                window: WindowSpec::Range {
                    from: 1,
                    to: Some(8),
                },
                max_bytes: budget,
                item_bytes: 0,
                ..Default::default()
            },
            20_000,
        );
        assert!(
            !out.starts_with("warn "),
            "20K outer limit ~18KB must not warn (B={budget})"
        );
        if budget != 0 {
            assert!(out.len() <= budget);
        }
    }

    // ~33KB natural fixture for custom outer_limit tests (between default 30K and 40K).
    let big: Vec<String> = (0..20)
        .map(|i| to_line(&Message::user(format!("r{i} {}", "y".repeat(1_600)))))
        .collect();
    let tb = parse_bytes(format!("{}\n", big.join("\n")).as_bytes(), tmp.path());
    let opts0 = CatOptions {
        window: WindowSpec::Range {
            from: 1,
            to: Some(20),
        },
        max_bytes: 0,
        item_bytes: 0,
        ..Default::default()
    };

    let natural_big = render_cat("sess_w", None, &tb, &opts0, 1_000_000);
    assert!(
        natural_big.len() > 30_000 && natural_big.len() < 40_000,
        "len={}",
        natural_big.len()
    );

    // outer_limit=20_000, max_bytes=0 -> exact 20000B warn line.
    let w0 = render_cat("sess_w", None, &tb, &opts0, 20_000);
    assert_eq!(
        w0.lines().next().unwrap(),
        "warn output exceeds 20000B outer shell limit; narrow --from/--to or --grep, or redirect to file"
    );

    // outer_limit=20_000, max_bytes=25_000 (> limit, natural > limit) -> warns and <= 25_000.
    let mut opts25 = opts0.clone();
    opts25.max_bytes = 25_000;
    let w25 = render_cat("sess_w", None, &tb, &opts25, 20_000);
    assert!(
        w25.starts_with("warn output exceeds 20000B outer shell limit"),
        "{w25:.120}"
    );
    assert!(w25.len() <= 25_000, "len={}", w25.len());

    // outer_limit=40_000 (raised above default 30K), max_bytes=0 -> ~33KB output no warn.
    let w40 = render_cat("sess_w", None, &tb, &opts0, 40_000);
    assert!(
        !w40.starts_with("warn "),
        "40K outer limit must not warn at ~32KB"
    );

    // Non-text format never prepends text warn header regardless of outer_limit.
    let mut jopts = opts0.clone();
    jopts.format = OutFormat::Json;
    let wj = render_cat("sess_w", None, &tb, &jopts, 20_000);
    assert!(wj.starts_with('{'), "{wj:.80}");
}
#[test]
fn field_caps_scale_keeps_pending_and_meta_counts_and_content_flag() {
    let item = Item {
        seq: 1,
        kind: MsgKind::Assistant,
        ts: chrono::Utc::now(),
        text: "hello world".into(),
        thinking: String::new(),
        tool_name: String::new(),
        tool_args: String::new(),
        tool_result: String::new(),
        tool_call_id: String::new(),
        is_error: false,
        pending: vec![PendingCall {
            call_id: "c1".into(),
            name: "shell".into(),
            args: "{}".into(),
            meta: HashMap::new(),
        }],
    };
    let caps = FieldCaps::for_item(&item, 2_000);
    let sc = caps.scale(0);
    assert_eq!(sc.pending_max, caps.pending_max);
    assert_eq!(sc.meta_max, caps.meta_max);
    assert_eq!(sc.text, 0);

    let opts = CatOptions {
        tools: true,
        ..Default::default()
    };
    let empty = prepare_out(&item, caps.scale(0), &opts, None);
    assert!(!empty.has_content, "zero text cap yields no body content");
    assert!(empty.grep_kept);

    let gopts = CatOptions {
        tools: true,
        grep: Some("shell".into()),
        ..Default::default()
    };
    // pending name "shell" is short and caps.name scales too at num=0; keep name cap positive:
    let name_only = FieldCaps {
        text: 0,
        args: 0,
        thinking: 0,
        name: 50,
        meta_val: 0,
        meta_key: 0,
        meta_max: 8,
        pending_max: 1,
    };
    let by_name = prepare_out(&item, name_only, &gopts, Some("shell"));
    assert!(by_name.grep_kept, "needle preserved in pending name counts");
    assert!(by_name.has_content);
}

#[test]
fn note_lists_over_8_cut_seqs_with_exact_more_suffix() {
    let tmp = TempDir::new().unwrap();
    let lines: Vec<String> = (0..12)
        .map(|i| to_line(&Message::user(format!("item{i} {}", "z".repeat(3_000)))))
        .collect();
    let t = parse_bytes(format!("{}\n", lines.join("\n")).as_bytes(), tmp.path());
    let out = render_cat(
        "sess_manycut",
        None,
        &t,
        &CatOptions {
            window: WindowSpec::Range {
                from: 1,
                to: Some(12),
            },
            max_bytes: 0,
            ..Default::default()
        },
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    let note = out
        .lines()
        .find(|l| l.starts_with("note item-bytes cut seq "))
        .expect("note present");
    assert_eq!(note_seq_list(note), "1,2,3,4,5,6,7,8,+4", "{note}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn budget_matrix_tail_range_replay_and_note_budget_bounds() {
    let tmp = TempDir::new().unwrap();
    let t = hostile_transcript(tmp.path());
    for window in [
        WindowSpec::Tail(25),
        WindowSpec::Range {
            from: 3,
            to: Some(28),
        },
        WindowSpec::Around {
            seq: 16,
            context: 15,
        },
    ] {
        for b in [2_000usize, 3_500, 12_000] {
            for ib in [0usize, 100, 2_000] {
                let opts = CatOptions {
                    window,
                    tools: true,
                    verbose: true,
                    max_bytes: b,
                    item_bytes: ib,
                    format: OutFormat::Text,
                    ..Default::default()
                };
                let out = render_cat(
                    "sess_hostile",
                    Some("title"),
                    &t,
                    &opts,
                    kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
                );
                assert!(out.len() <= b, "{window:?} b={b} ib={ib} len={}", out.len());
                if ib == 0 {
                    assert!(!out.contains("note item-bytes cut seq "), "{out}");
                }
                for l in out.lines().filter(|l| l.starts_with("note ")) {
                    let pos = out.find(l).unwrap();
                    let end_pos = out.find("end shown=").unwrap();
                    assert!(pos < end_pos, "note must precede end: {out}");
                }
                let last = out.lines().last().unwrap_or("");
                if last.starts_with("yomi session cat ") {
                    let (c, rv) = run_last_line_json(tmp.path(), last).await;
                    assert_eq!(c.session_id.as_deref(), Some("sess_hostile"));
                    let replay = collect_seqs(&rv);
                    assert!(!replay.is_empty());
                    let j0 = render_cat(
                        "sess_hostile",
                        Some("title"),
                        &t,
                        &CatOptions {
                            format: OutFormat::Json,
                            ..opts.clone()
                        },
                        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
                    );
                    let v0: Value = serde_json::from_str(&j0).unwrap();
                    assert!(replay.is_subset(&omitted_seq_set(&v0)));
                    assert!(replay.is_disjoint(&collect_seqs(&v0)));
                } else {
                    assert!(last.starts_with("end"), "last line: {last}");
                }
            }
        }
    }
}

#[test]
fn budget_too_small_for_any_item_reports_fit_reason() {
    let item = Item {
        seq: 1,
        kind: MsgKind::Assistant,
        ts: chrono::Utc::now(),
        text: String::new(),
        thinking: String::new(),
        tool_name: String::new(),
        tool_args: String::new(),
        tool_result: String::new(),
        tool_call_id: String::new(),
        is_error: false,
        pending: (0..80)
            .map(|i| PendingCall {
                call_id: format!("c{i}"),
                name: "shell".into(),
                args: "{}".into(),
                meta: HashMap::new(),
            })
            .collect(),
    };
    let t = Transcript {
        items: vec![item],
        total: 1,
        unparsed_count: 0,
        jsonl_bytes: 0,
    };
    let opts = CatOptions {
        tools: true,
        window: WindowSpec::Range {
            from: 1,
            to: Some(1),
        },
        max_bytes: 2_000,
        ..Default::default()
    };
    let out = render_cat(
        "sess_fit0",
        None,
        &t,
        &opts,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    assert!(out.len() <= 2_000, "len={}", out.len());
    assert!(out.contains("shown=0 matched=1"), "out={out}");
    assert!(
        out.contains("(no messages: no item fits max-bytes)"),
        "out={out}"
    );
    assert!(!out.contains("no messages match filter"), "out={out}");

    let jopts = CatOptions {
        format: OutFormat::Json,
        ..opts
    };
    let jout = render_cat(
        "sess_fit0",
        None,
        &t,
        &jopts,
        kernel::tools::DEFAULT_MAX_TOOL_OUTPUT_LENGTH,
    );
    let v: Value = serde_json::from_str(&jout).unwrap();
    assert_eq!(v["shown"], 0);
    assert_eq!(v["matched"], 1);
    assert_eq!(v["truncated_by_budget"], true);
}

#[test]
fn grep_kept_ignores_unrendered_meta_and_call_id() {
    let needle = "NEEDLE_TOKEN";
    let item = Item {
        seq: 1,
        kind: MsgKind::Tool,
        ts: chrono::Utc::now(),
        text: String::new(),
        thinking: String::new(),
        tool_name: "shell".into(),
        tool_args: "{}".into(),
        tool_result: format!("{needle} {}", "y".repeat(400)),
        tool_call_id: "call_NEEDLE_TOKEN_suffix".into(),
        is_error: false,
        pending: vec![],
    };
    let opts = CatOptions {
        tools: true,
        grep: Some(needle.into()),
        format: OutFormat::Text,
        ..Default::default()
    };
    let nl = fold_lower(needle);
    // Text cap below needle length cuts needle out of rendered result;
    // name cap keeps call_id (unrendered in Text body) with full needle.
    let caps = FieldCaps {
        text: 6,
        args: 50,
        thinking: 50,
        name: 100,
        meta_val: 100,
        meta_key: 100,
        meta_max: 8,
        pending_max: 10,
    };
    let p = prepare_out(&item, caps, &opts, Some(&nl));
    assert!(
        !p.grep_kept,
        "call_id is not rendered in Text body and must not keep grep_kept true"
    );
    // With enough text cap the rendered result keeps full needle -> grep_kept true.
    let p_ok = prepare_out(&item, FieldCaps { text: 2000, ..caps }, &opts, Some(&nl));
    assert!(p_ok.grep_kept);

    // Pending meta other than subagent_session_id is not a searchable rendered field.
    let pitem = Item {
        seq: 2,
        kind: MsgKind::Assistant,
        ts: chrono::Utc::now(),
        text: String::new(),
        thinking: String::new(),
        tool_name: String::new(),
        tool_args: String::new(),
        tool_result: String::new(),
        tool_call_id: String::new(),
        is_error: false,
        pending: vec![PendingCall {
            call_id: "c1".into(),
            name: "agent".into(),
            args: "{}".into(),
            meta: HashMap::from([(
                "subagent_description".into(),
                format!("task about {needle}"),
            )]),
        }],
    };
    let pp = prepare_out(&pitem, caps, &opts, Some(&nl));
    assert!(
        !pp.grep_kept,
        "unrendered meta values must not keep grep_kept true"
    );
    // subagent_session_id IS rendered and matched by first_match_field -> keeps true.
    let pitem_sub = Item {
        pending: vec![PendingCall {
            call_id: "c1".into(),
            name: "agent".into(),
            args: "{}".into(),
            meta: HashMap::from([("subagent_session_id".into(), format!("sub_{needle}"))]),
        }],
        ..pitem
    };
    let pp_sub = prepare_out(&pitem_sub, caps, &opts, Some(&nl));
    assert!(
        pp_sub.grep_kept,
        "rendered subagent_session_id needle counts"
    );
}

#[test]
fn compact_header_sid_keeps_real_id_for_commands_and_json() {
    let item = Item {
        seq: 1,
        kind: MsgKind::Assistant,
        ts: chrono::Utc::now(),
        text: "x".repeat(600),
        thinking: String::new(),
        tool_name: String::new(),
        tool_args: String::new(),
        tool_result: String::new(),
        tool_call_id: String::new(),
        is_error: false,
        pending: vec![],
    };
    let t = Transcript {
        items: vec![item],
        total: 1,
        unparsed_count: 0,
        jsonl_bytes: 0,
    };
    let base_opts = CatOptions {
        item_bytes: 100,
        ..Default::default()
    };
    let wmeta = WindowMeta {
        kind: "range",
        label: "range".into(),
        start: 1,
        end: 1,
        anchor: None,
        context: None,
    };

    // 1) Long plain id: header shortened, note/next commands and JSON keep full id.
    let full_plain = format!("{}-tail", "s".repeat(60));
    let compact = &full_plain[..40];
    let p = prepare_out(
        &t.items[0],
        FieldCaps::for_item(&t.items[0], 100),
        &base_opts,
        None,
    );
    assert!(p.item_cut);
    let env = Envelope {
        session_id: &full_plain,
        header_sid: compact,
        title: None,
        total: 1,
        unparsed_count: 0,
        jsonl_bytes: 0,
        wmeta: &wmeta,
    };
    let chosen = vec![Some(p.clone())];
    let out = build_output(&base_opts, &env, &[1], &chosen, &[true], None, true);
    let first = out.lines().next().unwrap();
    assert!(first.starts_with(&format!("session {compact} ")), "{first}");
    assert!(
        !first.contains(&full_plain),
        "header must use compact sid: {first}"
    );
    let note = out
        .lines()
        .find(|l| l.starts_with("note item-bytes cut "))
        .unwrap();
    let cmd = note.split("; re-read one: ").nth(1).unwrap();
    assert!(cmd.ends_with(&format!("-- {full_plain}")), "{cmd}");

    // 2) Control character after byte 40: both note and next must omit commands.
    let full_ctrl = format!("{}\nctrl", "s".repeat(50));
    let env_c = Envelope {
        session_id: &full_ctrl,
        header_sid: &full_ctrl[..40],
        ..env
    };
    let out_c = build_output(&base_opts, &env_c, &[1], &chosen, &[true], None, true);
    assert!(
        !out_c.contains("yomi session cat"),
        "no command may use truncated id: {out_c}"
    );
    assert!(out_c.contains("(command omitted)"), "{out_c}");

    // 3) JSON and JSONL envelopes carry the original session_id.
    for fmt in [OutFormat::Json, OutFormat::Jsonl] {
        let o = CatOptions {
            format: fmt,
            ..base_opts.clone()
        };
        let pf = prepare_out(&t.items[0], FieldCaps::for_item(&t.items[0], 100), &o, None);
        let chosen_f = vec![Some(pf)];
        let jout = build_output(&o, &env, &[1], &chosen_f, &[true], None, false);
        for line in jout.lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            if v.get("session_id").is_some() {
                assert_eq!(v["session_id"], full_plain.as_str());
            }
        }
    }
}
