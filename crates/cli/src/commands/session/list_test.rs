use super::*;
use crate::args::GlobalArgs;
use clap::Parser;
use kernel::storage::{NewSession, SessionOrigin};
use kernel::types::SessionId;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn set_mtime(path: &Path, t: SystemTime) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(t))
        .unwrap();
}

#[tokio::test]
async fn list_excludes_subagents_by_default_and_sql_pushes_dir_beyond_200() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("dir_a");
    let dir_b = tmp.path().join("dir_b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let dir_a_s = dir_a.canonicalize().unwrap().to_string_lossy().to_string();
    let dir_b_s = dir_b.canonicalize().unwrap().to_string_lossy().to_string();

    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let store = storage.session_store();
    let target = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some(dir_a_s.clone()),
            ..NewSession::new(target.clone())
        })
        .await
        .unwrap();
    store
        .update_title(&target, "Target Alpha Task")
        .await
        .unwrap();

    // 210 newer sessions in dir_b push target out of global top 200.
    for i in 0..210 {
        let id = SessionId::new();
        store
            .create(NewSession {
                working_dir: Some(dir_b_s.clone()),
                ..NewSession::new(id.clone())
            })
            .await
            .unwrap();
        if i % 40 == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    let sub_id = SessionId::from(format!("sub_{}", target.as_str()));
    store
        .create(NewSession {
            id: sub_id.clone(),
            working_dir: Some(dir_a_s.clone()),
            parent_id: Some(target.clone()),
            origin: SessionOrigin::Subagent,
            ..NewSession::new(sub_id.clone())
        })
        .await
        .unwrap();

    let default_args = ListArgs {
        query: None,
        origin: Vec::new(),
        parent: None,
        sort: SortBy::Active,
        limit: 30,
        offset: 0,
        format: super::super::TextJsonFormat::Text,
        json: false,
    };
    let global_default = run_with(tmp.path(), None, &default_args, false)
        .await
        .unwrap();
    assert!(
        !global_default.contains(sub_id.as_str()),
        "default excludes subagent"
    );

    let scoped = run_with(tmp.path(), Some(&dir_a), &default_args, false)
        .await
        .unwrap();
    assert!(
        scoped.contains(target.as_str()),
        "SQL pushdown must find old dir session: {scoped}"
    );

    let q_args = ListArgs {
        query: Some("alpha".into()),
        ..clone_args(&default_args)
    };
    let q_out = run_with(tmp.path(), Some(&dir_a), &q_args, false)
        .await
        .unwrap();
    assert!(
        q_out.contains("total_matched=1"),
        "title filter works: {q_out}"
    );

    // --origin subagent includes subagent rows.
    let sub_args = ListArgs {
        origin: vec![super::super::OriginArg::Subagent],
        ..clone_args(&default_args)
    };
    let sub_out = run_with(tmp.path(), Some(&dir_a), &sub_args, false)
        .await
        .unwrap();
    assert!(sub_out.contains(sub_id.as_str()));
    assert!(!sub_out.contains(&format!(" {} ", target.as_str())));

    // --parent alone (origins=None) finds child.
    let p_args = ListArgs {
        parent: Some(target.as_str().to_string()),
        ..clone_args(&default_args)
    };
    let p_out = run_with(tmp.path(), Some(&dir_a), &p_args, false)
        .await
        .unwrap();
    assert!(p_out.contains("total_matched=1") && p_out.contains(sub_id.as_str()));
}

fn clone_args(a: &ListArgs) -> ListArgs {
    ListArgs {
        query: a.query.clone(),
        origin: a.origin.clone(),
        parent: a.parent.clone(),
        sort: a.sort,
        limit: a.limit,
        offset: a.offset,
        format: a.format,
        json: a.json,
    }
}

#[tokio::test]
async fn list_active_sort_uses_mtime_not_updated_at() {
    let tmp = TempDir::new().unwrap();
    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let store = storage.session_store();
    let a = SessionId::new();
    store.create(NewSession::new(a.clone())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let b = SessionId::new();
    store.create(NewSession::new(b.clone())).await.unwrap();

    let pa = transcript_path(tmp.path(), a.as_str());
    let pb = transcript_path(tmp.path(), b.as_str());
    std::fs::write(&pa, "{}\n").unwrap();
    std::fs::write(&pb, "{}\n").unwrap();
    let now = SystemTime::now();
    // A has newer mtime despite older updated_at.
    set_mtime(&pb, now - Duration::from_mins(10));
    set_mtime(&pa, now);

    let base = ListArgs {
        query: None,
        origin: Vec::new(),
        parent: None,
        sort: SortBy::Active,
        limit: 30,
        offset: 0,
        format: super::super::TextJsonFormat::Json,
        json: false,
    };
    let out = run_with(tmp.path(), None, &base, false).await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let ids: Vec<&str> = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![a.as_str(), b.as_str()], "active sorts by mtime");
    assert_eq!(v["sessions"][0]["active_source"], "mtime");
    assert_eq!(v["sessions"][0]["jsonl_bytes"], 3);

    let upd = ListArgs {
        sort: SortBy::Updated,
        ..base
    };
    let out_u = run_with(tmp.path(), None, &upd, false).await.unwrap();
    let vu: serde_json::Value = serde_json::from_str(&out_u).unwrap();
    let ids_u: Vec<&str> = vu["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids_u,
        vec![b.as_str(), a.as_str()],
        "updated sorts by updated_at"
    );
}

#[tokio::test]
async fn list_budget_14k_and_json_contract() {
    let tmp = TempDir::new().unwrap();
    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let store = storage.session_store();
    let long_dir = "/very/long/working/directory/path/".repeat(10);
    for i in 0..120 {
        let id = SessionId::new();
        store
            .create(NewSession {
                working_dir: Some(format!("{long_dir}{i}")),
                ..NewSession::new(id.clone())
            })
            .await
            .unwrap();
        store
            .update_title(&id, &format!("会话标题 {i} ").repeat(15))
            .await
            .unwrap();
    }
    let base = ListArgs {
        query: None,
        origin: Vec::new(),
        parent: None,
        sort: SortBy::Active,
        limit: 1000,
        offset: 0,
        format: super::super::TextJsonFormat::Text,
        json: false,
    };
    for for_humans in [false, true] {
        let out = run_with(tmp.path(), None, &base, for_humans).await.unwrap();
        assert!(
            out.len() <= 14_000,
            "text budget for_humans={for_humans}: {}",
            out.len()
        );
        assert!(out.lines().last().unwrap().starts_with("summary showing="));
    }
    let jout = run_with(tmp.path(), None, &ListArgs { json: true, ..base }, false)
        .await
        .unwrap();
    assert!(jout.len() <= 14_000);
    let v: serde_json::Value = serde_json::from_str(&jout).unwrap();
    assert_eq!(v["total_matched"], 120);
    assert_eq!(v["truncated_by_budget"], true);
    let arr = v["sessions"].as_array().unwrap();
    assert_eq!(v["returned"].as_u64().unwrap() as usize, arr.len());
    assert!(!arr.is_empty() && arr.len() < 120);
}

#[test]
fn list_helpers_and_clap_validation() {
    #[derive(Parser)]
    struct LCli {
        #[command(flatten)]
        g: GlobalArgs,
        #[command(flatten)]
        a: ListArgs,
    }

    assert_eq!(human_size(None), "-");
    assert_eq!(human_size(Some(512)), "512B");
    assert_eq!(human_size(Some(18 * 1024)), "18K");
    assert_eq!(human_size(Some(18 * 1024 * 1024)), "18M");
    assert_eq!(short_dir("/a/b", 10), "/a/b");
    let sd = short_dir("/very/long/path/to/some/project/dir", 12);
    assert!(sd.chars().count() <= 12 && sd.starts_with('…') && sd.ends_with("dir"));
    assert!(head_chars(&"汉".repeat(50), 40).chars().count() <= 40);
    assert_eq!(flatten_ws("a\n  b\tc"), "a b c");
    assert_eq!(flatten_ws("\x1b[31mred\x1b[0m\u{7}x"), "[31mred[0mx");

    let ok = LCli::try_parse_from(["yomi", "kw", "-d", "/tmp"]).unwrap();
    assert_eq!(ok.a.query.as_deref(), Some("kw"));
    assert_eq!(ok.g.dir.as_deref(), Some(Path::new("/tmp")));

    for argv in [
        vec!["yomi", "   "],
        vec!["yomi", "--limit", "0"],
        vec!["yomi", "--limit", "1001"],
        vec!["yomi", "--json", "--format", "text"],
        vec!["yomi", "--origin", "bogus"],
        vec!["yomi", "-a"],
        vec!["yomi", "--sort", "weird"],
    ] {
        let err = LCli::try_parse_from(argv.clone())
            .err()
            .unwrap_or_else(|| panic!("{argv:?} must fail"));
        assert_eq!(err.exit_code(), 2, "{argv:?}");
    }
}

#[tokio::test]
async fn list_budget_parent_20k_and_no_constant_zero_msgs_column() {
    let tmp = TempDir::new().unwrap();
    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let sid = SessionId::new();
    storage
        .session_store()
        .create(NewSession::new(sid.clone()))
        .await
        .unwrap();
    storage
        .session_store()
        .update_title(&sid, "普通标题")
        .await
        .unwrap();

    // Huge non-matching --parent must not blow the 14,000B cap on the 0-row branch.
    let big_parent = "a".repeat(20_000);
    let args = ListArgs {
        query: None,
        origin: Vec::new(),
        parent: Some(big_parent.clone()),
        sort: SortBy::Active,
        limit: 30,
        offset: 0,
        format: super::super::TextJsonFormat::Text,
        json: false,
    };
    let out = run_with(tmp.path(), None, &args, false).await.unwrap();
    assert!(
        out.len() <= 14_000,
        "0-row text output must respect 14k cap: {}",
        out.len()
    );

    // MSGS / message_count are never maintained in production (always 0) -> must not be shown.
    let base = ListArgs {
        parent: None,
        ..clone_args(&args)
    };
    let txt = run_with(tmp.path(), None, &base, false).await.unwrap();
    assert!(
        !txt.contains("MSGS"),
        "MSGS column is constant 0 in production: {txt}"
    );
    let jout = run_with(
        tmp.path(),
        None,
        &ListArgs {
            json: true,
            ..clone_args(&base)
        },
        false,
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(&jout).unwrap();
    assert!(
        v["sessions"][0].get("message_count").is_none(),
        "message_count is constant 0: {jout}"
    );
}

#[tokio::test]
async fn list_origin_all_includes_subagents_and_channels() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("d");
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.canonicalize().unwrap().to_string_lossy().to_string();

    let storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let store = storage.session_store();
    let u = SessionId::from("sess_lu_user".to_string());
    let sub = SessionId::from("sub_lu_child".to_string());
    let ch = SessionId::from("sess_lu_chan".to_string());
    store
        .create(NewSession {
            working_dir: Some(dir_s.clone()),
            ..NewSession::new(u.clone())
        })
        .await
        .unwrap();
    store
        .create(NewSession {
            id: sub.clone(),
            working_dir: Some(dir_s.clone()),
            parent_id: Some(u.clone()),
            origin: SessionOrigin::Subagent,
            ..NewSession::new(sub.clone())
        })
        .await
        .unwrap();
    store
        .create(NewSession {
            working_dir: Some(dir_s.clone()),
            origin: SessionOrigin::Channel,
            ..NewSession::new(ch.clone())
        })
        .await
        .unwrap();

    let base = ListArgs {
        query: None,
        origin: vec![super::super::OriginArg::All],
        parent: None,
        sort: SortBy::Active,
        limit: 30,
        offset: 0,
        format: super::super::TextJsonFormat::Text,
        json: true,
    };
    let out = run_with(tmp.path(), Some(&dir), &base, false)
        .await
        .unwrap();
    for sid in [u.as_str(), sub.as_str(), ch.as_str()] {
        assert!(out.contains(sid), "expected {sid} in {out}");
    }
    assert!(out.contains("\"total_matched\":3"), "{out}");

    let parsed = crate::Args::try_parse_from(["yomi", "session", "list", "--origin", "all"])
        .expect("clap parses --origin all");
    let Some(crate::Commands::Session(s)) = parsed.command else {
        panic!("expected session")
    };
    let crate::SessionsCommands::List(l) = s.command else {
        panic!("expected list")
    };
    assert_eq!(l.origin, vec![super::super::OriginArg::All]);
}

#[tokio::test]
async fn describe_filters_caps_origin_repeats_and_list_budget_holds() {
    let tmp = TempDir::new().unwrap();
    let _storage = kernel::storage::StorageSet::open(tmp.path()).await.unwrap();
    let args = ListArgs {
        query: None,
        origin: vec![OriginArg::User; 3_000],
        parent: None,
        sort: SortBy::Active,
        limit: 30,
        offset: 0,
        format: super::super::TextJsonFormat::Text,
        json: false,
    };
    let fd = describe_filters(&args, None);
    assert!(
        fd.len() < 1_000,
        "filter_desc must be bounded: len={}",
        fd.len()
    );
    let out = run_with(tmp.path(), None, &args, false).await.unwrap();
    assert!(
        out.len() <= 14_000,
        "0-row list output must respect budget: {}",
        out.len()
    );
}
