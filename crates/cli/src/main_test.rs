use super::*;

fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(argv.iter().map(|s| s.to_string()))
}

fn help_text(argv: &[&str]) -> String {
    let e = parse(argv).err().expect("--help must exit via clap error");
    assert_eq!(e.exit_code(), 0, "{argv:?}");
    e.to_string()
}

#[test]
fn empty_dir_and_control_char_session_ids_exit_2() {
    for argv in [
        vec!["yomi", "session", "list", "-d", ""],
        vec!["yomi", "session", "search", "q", "-d", ""],
        vec!["yomi", "session", "cat", "-d", ""],
        vec!["yomi", "-d", "", "session", "list"],
        vec!["yomi", "session", "cat", "bad\nid"],
        vec!["yomi", "session", "cat", ""],
        vec!["yomi", "session", "search", "q", "-s", "bad\u{1}id"],
        vec!["yomi", "session", "search", "q", "-s", "   "],
    ] {
        let err = parse(&argv)
            .err()
            .unwrap_or_else(|| panic!("must reject {argv:?}"));
        assert_eq!(err.exit_code(), 2, "{argv:?}");
    }

    // Leading-hyphen id after `--` is accepted as positional session id.
    let ok = parse(&["yomi", "session", "cat", "--", "-s"]).unwrap();
    let Some(Commands::Session(s)) = ok.command else {
        panic!("session")
    };
    match s.command {
        SessionsCommands::Cat(c) => assert_eq!(c.session_id.as_deref(), Some("-s")),
        _ => panic!("expected cat"),
    }
}

#[test]
fn session_help_texts_carry_ranges_and_boundaries() {
    let list_h = help_text(&["yomi", "session", "list", "--help"]);
    assert!(list_h.contains("1..=1000"), "{list_h}");
    let search_h = help_text(&["yomi", "session", "search", "--help"]);
    assert!(
        search_h.contains("1..=100") && search_h.contains("1..=50"),
        "{search_h}"
    );
    assert!(search_h.contains("skips self by default"), "{search_h}");
    let session_h = help_text(&["yomi", "session", "--help"]);
    assert!(session_h.contains("skips self by default"), "{session_h}");

    let cat_h = help_text(&["yomi", "session", "cat", "--help"]);
    assert!(
        !cat_h.contains("16000") && cat_h.contains("outer limit"),
        "{cat_h}"
    );
    assert!(
        cat_h.contains("min(I,500)") && cat_h.contains("min(I/2,800)"),
        "{cat_h}"
    );
    assert!(cat_h.contains("matched by --grep"), "{cat_h}");

    let btw_h = help_text(&["yomi", "session", "btw", "--help"]);
    assert!(btw_h.contains("10") && btw_h.contains("model"), "{btw_h}");
    assert!(
        btw_h.contains("summary")
            && btw_h.contains("stdin")
            && btw_h.contains("compressed sessions"),
        "{btw_h}"
    );
    let btw_short = help_text(&["yomi", "session", "btw", "-h"]);
    assert!(
        btw_short
            .lines()
            .next()
            .unwrap_or("")
            .contains("side question"),
        "{btw_short}"
    );
    assert!(
        !btw_short.contains("compressed sessions"),
        "short -h stays concise: {btw_short}"
    );

    let send_h = help_text(&["yomi", "session", "send", "--help"]);
    assert!(send_h.contains("next model call"), "{send_h}");
}

#[test]
fn top_level_btw_removed_and_session_btw_present() {
    let err = parse(&["yomi", "btw", "hello"])
        .err()
        .expect("top-level btw removed");
    assert_eq!(err.exit_code(), 2);

    let help = parse(&["yomi", "session", "btw", "--help"])
        .err()
        .expect("help exits");
    assert_eq!(help.exit_code(), 0);
    assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);

    let ok = parse(&["yomi", "session", "btw", "what", "changed", "-s", "sess_1"]).unwrap();
    let Some(Commands::Session(s)) = ok.command else {
        panic!("session")
    };
    match s.command {
        SessionsCommands::Btw(b) => {
            assert_eq!(b.question, vec!["what", "changed"]);
            assert_eq!(b.session.as_deref(), Some("sess_1"));
        }
        _ => panic!("expected Btw"),
    }
}

#[test]
fn global_dir_propagates_before_and_after_subcommand() {
    for argv in [
        vec!["yomi", "-d", "/tmp", "session", "list"],
        vec!["yomi", "session", "-d", "/tmp", "list"],
        vec!["yomi", "session", "list", "-d", "/tmp"],
        vec!["yomi", "session", "cat", "sess_x", "-d", "/tmp"],
        vec!["yomi", "session", "search", "q", "-d", "/tmp"],
    ] {
        let ok = parse(&argv).unwrap_or_else(|e| panic!("{argv:?} failed: {e}"));
        let Some(Commands::Session(s)) = ok.command else {
            panic!("session")
        };
        assert_eq!(
            s.global.dir.as_deref(),
            Some(std::path::Path::new("/tmp")),
            "{argv:?}"
        );
    }
}

#[test]
fn read_commands_new_surface_and_control_surface_unchanged() {
    assert!(parse(&["yomi", "session", "cat", "sess_x"]).is_ok());
    assert!(parse(&["yomi", "session", "list"]).is_ok());
    assert!(parse(&["yomi", "session", "list", "kw"]).is_ok());
    assert!(parse(&["yomi", "session", "search", "kw"]).is_ok());
    assert!(parse(&["yomi", "session", "search", "kw", "-s", "sess_x"]).is_ok());

    for bad in [
        vec!["yomi", "session", "cat", "-s", "sess_x"],
        vec!["yomi", "session", "list", "-a"],
        vec!["yomi", "session", "list", "--all"],
        vec!["yomi", "session", "search"],
    ] {
        let err = parse(&bad)
            .err()
            .unwrap_or_else(|| panic!("reject {bad:?}"));
        assert_eq!(err.exit_code(), 2, "{bad:?}");
    }

    for ok in [
        vec!["yomi", "session", "send", "hi", "-s", "sess_x"],
        vec!["yomi", "session", "wait", "-s", "sess_x", "--timeout", "5"],
        vec!["yomi", "session", "cancel", "-s", "sess_x"],
        vec!["yomi", "session", "ctx", "-s", "sess_x"],
        vec!["yomi", "session", "mailbox", "-s", "sess_x"],
        vec!["yomi", "session", "mailbox-remove", "mbx_1", "-s", "sess_x"],
        vec!["yomi", "session", "mailbox-clear", "-s", "sess_x"],
    ] {
        assert!(
            parse(&ok).is_ok(),
            "control command must still parse: {ok:?}"
        );
    }
}

#[test]
fn global_config_and_dir_propagate_everywhere() {
    for argv in [
        vec![
            "yomi",
            "-c",
            "/tmp/cfg.toml",
            "-d",
            "/tmp",
            "session",
            "list",
        ],
        vec![
            "yomi",
            "session",
            "list",
            "-c",
            "/tmp/cfg.toml",
            "-d",
            "/tmp",
        ],
        vec![
            "yomi",
            "session",
            "cat",
            "sess_x",
            "-c",
            "/tmp/cfg.toml",
            "-d",
            "/tmp",
        ],
        vec![
            "yomi",
            "session",
            "search",
            "q",
            "-c",
            "/tmp/cfg.toml",
            "-d",
            "/tmp",
        ],
        vec![
            "yomi",
            "session",
            "btw",
            "q",
            "-s",
            "sess_x",
            "-c",
            "/tmp/cfg.toml",
            "-d",
            "/tmp",
        ],
        vec![
            "yomi",
            "session",
            "send",
            "hi",
            "-s",
            "sess_x",
            "-c",
            "/tmp/cfg.toml",
            "-d",
            "/tmp",
        ],
        vec![
            "yomi",
            "session",
            "wait",
            "-s",
            "sess_x",
            "-c",
            "/tmp/cfg.toml",
            "-d",
            "/tmp",
        ],
    ] {
        let ok = parse(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        let Some(Commands::Session(s)) = ok.command else {
            panic!("session")
        };
        assert_eq!(
            s.global.config.as_deref(),
            Some(std::path::Path::new("/tmp/cfg.toml")),
            "{argv:?}"
        );
        assert_eq!(
            s.global.dir.as_deref(),
            Some(std::path::Path::new("/tmp")),
            "{argv:?}"
        );
    }
}
