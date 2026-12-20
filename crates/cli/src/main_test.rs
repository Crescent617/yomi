use super::*;

fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(argv.iter().map(|s| s.to_string()))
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
