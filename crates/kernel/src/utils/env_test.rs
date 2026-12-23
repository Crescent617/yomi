use super::*;

#[cfg(unix)]
#[test]
fn inject_child_env_sets_only_given_vars() {
    let get = |cmd: &tokio::process::Command, key: &str| {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(key))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    };

    let mut cmd = tokio::process::Command::new("true");
    inject_child_env(
        &mut cmd,
        Some(std::path::Path::new("/data")),
        Some("sess_1"),
    );
    assert_eq!(get(&cmd, "YOMI_DATA_DIR").as_deref(), Some("/data"));
    assert_eq!(get(&cmd, "YOMI_SESSION_ID").as_deref(), Some("sess_1"));

    let mut cmd = tokio::process::Command::new("true");
    inject_child_env(&mut cmd, Some(std::path::Path::new("/data")), None);
    assert_eq!(get(&cmd, "YOMI_DATA_DIR").as_deref(), Some("/data"));
    assert_eq!(get(&cmd, "YOMI_SESSION_ID"), None);

    let mut cmd = tokio::process::Command::new("true");
    inject_child_env(&mut cmd, None, Some("sess_1"));
    assert_eq!(get(&cmd, "YOMI_DATA_DIR"), None);
    assert_eq!(get(&cmd, "YOMI_SESSION_ID").as_deref(), Some("sess_1"));
}

#[test]
fn yomi_env_var_names_use_prefix() {
    assert_eq!(YOMI_SESSION_ID, "YOMI_SESSION_ID");
    assert_eq!(YOMI_DATA_DIR, "YOMI_DATA_DIR");
}

#[test]
fn cli_exe_for_resolves_gui_sibling() {
    // Tauri sidecar 布局：yomi-gui 与 CLI yomi 同目录。GUI 入口必须解析
    // 出 CLI 兄弟——注入 yomi-gui 会让 sdk 的 `yomi tool call` stdout 恒空。
    let dir = tempfile::tempdir().unwrap();
    let mac_gui = dir.path().join("yomi-gui");
    let mac_cli = dir.path().join("yomi");
    std::fs::write(&mac_gui, b"").unwrap();
    std::fs::write(&mac_cli, b"").unwrap();
    assert_eq!(cli_exe_for(&mac_gui), mac_cli);
    // CLI 自身原样返回。
    assert_eq!(cli_exe_for(&mac_cli), mac_cli);

    // Windows 带扩展名：yomi-gui.exe → yomi.exe。
    let win_gui = dir.path().join("yomi-gui.exe");
    let win_cli = dir.path().join("yomi.exe");
    std::fs::write(&win_gui, b"").unwrap();
    std::fs::write(&win_cli, b"").unwrap();
    assert_eq!(cli_exe_for(&win_gui), win_cli);

    // GUI 命名但无 CLI 兄弟：退回原值（有 YOMI_EXE 好过没有，报错可见）。
    let lonely = dir.path().join("other-gui");
    std::fs::write(&lonely, b"").unwrap();
    assert_eq!(cli_exe_for(&lonely), lonely);
}

/// `None` 项是显式移除：测试进程自身带着这两个变量时（比如整个测试
/// 就跑在某个 yomi 会话的 shell 里），子进程不得继承到残留值。
#[cfg(unix)]
#[tokio::test]
async fn inject_child_env_removes_inherited_values() {
    std::env::set_var("YOMI_SESSION_ID", "sess_leak");
    std::env::set_var("YOMI_DATA_DIR", "/leak");
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg("echo \"sid=$YOMI_SESSION_ID\"; echo \"dir=$YOMI_DATA_DIR\"");
    inject_child_env(&mut cmd, None, None);
    let out = cmd.output().await.unwrap();
    std::env::remove_var("YOMI_SESSION_ID");
    std::env::remove_var("YOMI_DATA_DIR");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "sid=\ndir=\n");
}

#[test]
fn test_env_bool_parsing() {
    // Test via actual env var manipulation
    std::env::set_var("TEST_BOOL_TRUE", "true");
    std::env::set_var("TEST_BOOL_1", "1");
    std::env::set_var("TEST_BOOL_YES", "yes");
    std::env::set_var("TEST_BOOL_UPPER", "TRUE");
    std::env::set_var("TEST_BOOL_FALSE", "false");
    std::env::set_var("TEST_BOOL_0", "0");
    std::env::set_var("TEST_BOOL_EMPTY", "");

    assert!(env_bool("TEST_BOOL_TRUE"));
    assert!(env_bool("TEST_BOOL_1"));
    assert!(env_bool("TEST_BOOL_YES"));
    assert!(env_bool("TEST_BOOL_UPPER"));
    assert!(!env_bool("TEST_BOOL_FALSE"));
    assert!(!env_bool("TEST_BOOL_0"));
    assert!(!env_bool("TEST_BOOL_EMPTY"));
    assert!(!env_bool("TEST_BOOL_NONEXISTENT"));

    // Cleanup
    for key in [
        "TEST_BOOL_TRUE",
        "TEST_BOOL_1",
        "TEST_BOOL_YES",
        "TEST_BOOL_UPPER",
        "TEST_BOOL_FALSE",
        "TEST_BOOL_0",
        "TEST_BOOL_EMPTY",
    ] {
        std::env::remove_var(key);
    }
}

#[test]
fn test_env_var_and_first() {
    std::env::set_var("TEST_VAR_1", "value1");
    std::env::set_var("TEST_VAR_2", "value2");

    assert_eq!(env_var("TEST_VAR_1"), Some("value1".to_string()));
    assert_eq!(env_var("TEST_VAR_2"), Some("value2".to_string()));
    assert_eq!(env_var("TEST_VAR_NONEXISTENT"), None);

    // Test env_first
    assert_eq!(
        env_first(&["TEST_VAR_NONEXISTENT", "TEST_VAR_1"]),
        Some("value1".to_string())
    );
    assert_eq!(
        env_first(&["TEST_VAR_1", "TEST_VAR_2"]),
        Some("value1".to_string())
    );
    assert_eq!(env_first(&["TEST_VAR_NONEXISTENT"]), None);

    // Cleanup
    std::env::remove_var("TEST_VAR_1");
    std::env::remove_var("TEST_VAR_2");
}

#[test]
fn test_env_parse() {
    std::env::set_var("TEST_PARSE_INT", "42");
    std::env::set_var("TEST_PARSE_FLOAT", "3.14");
    std::env::set_var("TEST_PARSE_INVALID", "not_a_number");

    assert_eq!(env_parse::<i32>("TEST_PARSE_INT"), Some(42));
    assert_eq!(env_parse::<i32>("TEST_PARSE_INVALID"), None);
    assert_eq!(env_parse::<i32>("TEST_PARSE_NONEXISTENT"), None);

    // Cleanup
    for key in ["TEST_PARSE_INT", "TEST_PARSE_FLOAT", "TEST_PARSE_INVALID"] {
        std::env::remove_var(key);
    }
}

#[test]
fn test_env_bool_opt() {
    std::env::set_var("TEST_OPT_TRUE", "true");
    std::env::set_var("TEST_OPT_FALSE", "false");

    assert_eq!(env_bool_opt("TEST_OPT_TRUE"), Some(true));
    assert_eq!(env_bool_opt("TEST_OPT_FALSE"), Some(false));
    assert_eq!(env_bool_opt("TEST_OPT_NONEXISTENT"), None);

    // Cleanup
    std::env::remove_var("TEST_OPT_TRUE");
    std::env::remove_var("TEST_OPT_FALSE");
}

#[test]
fn test_parse_number_with_unit() {
    // Plain numbers
    assert_eq!(parse_number_with_unit("131072"), Some(131_072));
    assert_eq!(parse_number_with_unit("200000"), Some(200_000));
    assert_eq!(parse_number_with_unit("1000"), Some(1000));

    // k suffix
    assert_eq!(parse_number_with_unit("128k"), Some(128_000));
    assert_eq!(parse_number_with_unit("200k"), Some(200_000));
    assert_eq!(parse_number_with_unit("1.5k"), Some(1500));

    // m suffix
    assert_eq!(parse_number_with_unit("1m"), Some(1_000_000));
    assert_eq!(parse_number_with_unit("2m"), Some(2_000_000));

    // With whitespace
    assert_eq!(parse_number_with_unit(" 128k "), Some(128_000));

    // Invalid values
    assert_eq!(parse_number_with_unit("invalid"), None);
    assert_eq!(parse_number_with_unit(""), None);
}

#[test]
fn inject_child_env_prepends_data_dir_bin_to_path() {
    let get = |cmd: &tokio::process::Command, key: &str| {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(key))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    };

    let old_path = std::env::var("PATH").unwrap_or_default();
    let mut cmd = tokio::process::Command::new("true");
    let data_dir = std::path::Path::new("/data");
    inject_child_env(&mut cmd, Some(data_dir), Some("sess_1"));
    let path = get(&cmd, "PATH").expect("PATH injected");
    // PATH 分隔符平台相关（Windows 是 ';'）；bin 路径用 display 渲染
    // （Windows 下是 `\` 分隔），不断言字面量。
    let list_sep = if cfg!(windows) { ';' } else { ':' };
    let bin = data_dir.join("bin");
    assert!(
        path.starts_with(&format!("{}{list_sep}", bin.display())),
        "data_dir/bin prepended: {path}"
    );
    assert!(path.contains(&old_path), "original PATH preserved");

    // data_dir = None：不动 PATH。
    let mut cmd = tokio::process::Command::new("true");
    inject_child_env(&mut cmd, None, Some("sess_1"));
    assert_eq!(get(&cmd, "PATH"), None);
}
