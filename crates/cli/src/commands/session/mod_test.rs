use super::transcript::is_case_invariant;
use super::*;
use tempfile::TempDir;

#[test]
fn dir_match_variants_deleted_relative_dir_includes_lexical_abs() {
    let cwd = std::env::current_dir().unwrap();
    let rel = Path::new(".yomi-gone-test-rel-dir");
    let variants = dir_match_variants(rel);
    let expected_abs = cwd.join(rel).to_string_lossy().to_string();
    assert!(
        variants.contains(&expected_abs),
        "relative deleted -d must include absolute form {expected_abs}, got {variants:?}"
    );

    // Dot-dot folding on a deleted path (parent exists, child gone).
    let dotdot_rel = Path::new("crates/nonexistent_sub/../gone_target");
    let v_dd = dir_match_variants(dotdot_rel);
    let expected_folded = cwd.join("crates/gone_target").to_string_lossy().to_string();
    assert!(
        v_dd.contains(&expected_folded),
        "expected folded abs {expected_folded} in {v_dd:?}"
    );

    // Direct empty path never yields empty variants vec.
    assert!(!dir_match_variants(Path::new("")).is_empty());
}

#[test]
fn resolve_lookup_dir_deleted_relative_returns_absolute() {
    let g = GlobalArgs {
        config: None,
        dir: Some(PathBuf::from(".yomi-gone-lookup-rel")),
    };
    let got = resolve_lookup_dir(&g).unwrap();
    assert!(
        got.is_absolute(),
        "lookup dir for deleted relative -d must be absolute, got {got:?}"
    );
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(got, cwd.join(".yomi-gone-lookup-rel"));
}

#[tokio::test]
async fn resolve_session_id_in_corrupt_pointer_error_names_dir_and_path() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let rw = crate::storage::AppStorage::new(tmp.path()).unwrap();
    rw.save_session(&dir, "sess_good").await.unwrap();
    drop(rw);
    let proj = tmp.path().join("app_data/projects");
    let ptr_path = std::fs::read_dir(&proj)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .expect("one pointer json");
    std::fs::write(&ptr_path, b"{not valid json").unwrap();

    let err = resolve_session_id_in(tmp.path(), &dir, None)
        .await
        .unwrap_err();
    let chain = format!("{err:#}");
    assert!(chain.contains(&dir.display().to_string()), "{chain}");
    assert!(chain.contains(&ptr_path.display().to_string()), "{chain}");

    // Missing pointer (Ok(None)): message names directory, reason, and list -d hint.
    let empty_dir = tmp.path().join("no_ptr_dir");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let err2 = resolve_session_id_in(tmp.path(), &empty_dir, None)
        .await
        .unwrap_err();
    let chain2 = format!("{err2:#}");
    assert!(
        chain2.contains(&empty_dir.display().to_string()),
        "{chain2}"
    );
    assert!(chain2.contains("No recent session pointer"), "{chain2}");
    assert!(chain2.contains("yomi session list -d"), "{chain2}");
}

#[tokio::test]
async fn ensure_session_exists_open_err_and_variants_end_to_end() {
    let tmp = TempDir::new().unwrap();
    // ro_store = None + db file exists + open_err provided -> cause included.
    std::fs::write(tmp.path().join("yomi.db"), b"not sqlite").unwrap();
    let err = ensure_session_exists(
        tmp.path(),
        "sess_x",
        false,
        None,
        Some("underlying: disk I/O error (code 10)"),
    )
    .await
    .unwrap_err();
    let chain = format!("{err:#}");
    assert!(
        chain.contains("underlying: disk I/O error (code 10)"),
        "{chain}"
    );

    // jsonl exists -> ro_store None still Ok(None).
    assert!(
        ensure_session_exists(tmp.path(), "sess_x", true, None, Some("ignored"))
            .await
            .unwrap()
            .is_none()
    );

    // Deleted directory relative -d variants match canonical stored working_dir in SQL.
    let tmp2 = TempDir::new().unwrap();
    let real_base = tmp2.path().join("base");
    let wt = real_base.join("wt1");
    std::fs::create_dir_all(&wt).unwrap();
    let wt_canon = wt.canonicalize().unwrap();
    let canon_s = wt_canon.to_string_lossy().to_string();
    let sid = SessionId::from("sess_deleted_wt".to_string());
    let storage = kernel::storage::StorageSet::open(tmp2.path())
        .await
        .unwrap();
    storage
        .session_store()
        .create(kernel::storage::NewSession {
            id: sid.clone(),
            working_dir: Some(canon_s.clone()),
            ..kernel::storage::NewSession::new(sid.clone())
        })
        .await
        .unwrap();
    drop(storage);

    let variants = dir_match_variants_with(Path::new("sub/../wt1"), &real_base);
    assert!(variants.contains(&canon_s), "{variants:?}");
    let ro = kernel::storage::open_read_only_session_store(tmp2.path())
        .await
        .unwrap();
    let rows = ro
        .query(&kernel::storage::SessionQuery {
            title_like: None,
            working_dir: Some(variants),
            origins: None,
            parent_id: None,
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id.as_str(), "sess_deleted_wt");
}

#[test]
fn case_invariant_and_lexical_abs_helpers_truth_table() {
    assert!(is_case_invariant("12345-678"));
    assert!(is_case_invariant("中文 123"));
    assert!(is_case_invariant("!@#🙂"));
    assert!(!is_case_invariant("abc"));
    assert!(!is_case_invariant("\u{212A}"));
    assert!(!is_case_invariant("ſ"));
    assert!(!is_case_invariant("ß"));
    assert!(!is_case_invariant("ς"));
    assert!(!is_case_invariant("İ"));
    assert!(!is_case_invariant(""));

    let cwd = Path::new("/base/work");
    assert_eq!(
        lexical_abs_with(Path::new("../sib/./x"), cwd),
        PathBuf::from("/base/sib/x")
    );
    assert_eq!(
        lexical_abs_with(Path::new("../../.."), Path::new("/")),
        PathBuf::from("/")
    );
    assert_eq!(
        lexical_abs_with(Path::new("/a/b/../../c"), cwd),
        PathBuf::from("/c")
    );
}
