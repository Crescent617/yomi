use super::*;

/// `docs/config-schema.json` must be the verbatim output of
/// `yomi config schema`; regenerate with:
/// `cargo run -p cli -- config schema > docs/config-schema.json`
#[test]
fn docs_config_schema_in_sync() {
    let docs_path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/config-schema.json");
    let on_disk = std::fs::read_to_string(docs_path).expect("docs/config-schema.json missing");
    let generated = format!("{}\n", schema_json_string());
    assert_eq!(
        on_disk, generated,
        "docs/config-schema.json is stale; regenerate with \
         `cargo run -p cli -- config schema > docs/config-schema.json`"
    );
}

#[test]
fn schema_is_deterministic_and_machine_independent() {
    let schema = schema_json_string();
    // Same output on every invocation.
    assert_eq!(schema, schema_json_string());
    // No machine-specific paths or inline default values leak in.
    assert!(!schema.contains("\"default\""));
    let parsed: serde_json::Value = serde_json::from_str(&schema).unwrap();
    let properties = parsed["properties"].as_object().unwrap();
    for key in ["agent", "models", "channels", "gc", "features"] {
        assert!(properties.contains_key(key), "missing top-level key {key}");
    }
}

#[test]
fn config_set_preserves_comments_and_supports_array_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let mut def = kernel::config::Config::default();
    def.models[0].max_tokens = Some(8192);
    let mut saw_iter = false;
    let mut saw_max_tokens = false;
    let mut saw_blocklist = false;
    let base = toml::to_string(&def)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with("channels = "))
        .map(|l| {
            if l.starts_with("max_iterations = ") {
                saw_iter = true;
                "max_iterations = 100 # 轮数上限".to_string()
            } else if l.starts_with("max_tokens = ") {
                saw_max_tokens = true;
                "max_tokens = 8192 # 原上限".to_string()
            } else if l.starts_with("tool_blocklist = ") {
                saw_blocklist = true;
                "tool_blocklist = [\"old\", \"keep\"] # list".to_string()
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert!(saw_iter && saw_max_tokens && saw_blocklist);

    // 追加第二个真实存在的模型 m2，确保 default_model 改成与初值不同的名字
    let models_pos = base.find("[[models]]").unwrap();
    let m2_block = base[models_pos..].replacen("name = \"default\"", "name = \"m2\"", 1);
    assert!(m2_block.starts_with("[[models]]\nname = \"m2\""));

    let fixture = format!(
        "# 顶部注释：不要丢\n{base}{m2_block}\n[[channels]]\nname = \"feishu\"\nenabled = true\nallowed_users = [\"ou_a\"] # 白名单注释\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_x\"\napp_secret = \"sec\"\n"
    );
    toml::from_str::<kernel::config::Config>(&fixture).unwrap();
    std::fs::write(&path, &fixture).unwrap();

    let global = crate::args::GlobalArgs {
        config: Some(path.clone()),
        dir: None,
    };
    set(&global, "agent.default_model", "m2".to_string()).unwrap();
    set(&global, "models.0.max_tokens", "64000".to_string()).unwrap();
    set(&global, "agent.max_iterations", "77".to_string()).unwrap();
    set(&global, "agent.tool_blocklist.0", "bash*".to_string()).unwrap();

    let out = std::fs::read_to_string(&path).unwrap();
    assert!(
        out.contains("# 顶部注释：不要丢"),
        "top comment lost:\n{out}"
    );
    assert!(
        out.contains("allowed_users = [\"ou_a\"] # 白名单注释"),
        "inline comment lost:\n{out}"
    );
    assert!(out.contains("app_id = \"cli_x\""));
    assert!(
        out.contains("max_iterations = 77 # 轮数上限"),
        "max_iterations decor lost:\n{out}"
    );
    assert!(
        out.contains("max_tokens = 64000 # 原上限"),
        "max_tokens decor lost:\n{out}"
    );
    assert!(
        out.contains("tool_blocklist = [\"bash*\", \"keep\"] # list"),
        "array element replace lost value or decor:\n{out}"
    );

    let cfg = kernel::config::Config::from_file(&path).unwrap();
    assert_eq!(cfg.agent.default_model, "m2");
    assert_eq!(cfg.models[0].max_tokens, Some(64000));
    assert_eq!(cfg.agent.max_iterations, 77);
    assert_eq!(cfg.agent.tool_blocklist, vec!["bash*", "keep"]);

    // config get 支持数字下标（找到时返回 Ok，不 exit）
    get(&global, "models.0.max_tokens").unwrap();
}

#[test]
fn config_set_rejects_bad_input_without_touching_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let fixture = format!(
        "# c\n{}",
        toml::to_string(&kernel::config::Config::default()).unwrap()
    );
    std::fs::write(&path, &fixture).unwrap();

    let global = crate::args::GlobalArgs {
        config: Some(path.clone()),
        dir: None,
    };
    assert!(set(&global, "models.99.max_tokens", "1".to_string()).is_err());
    assert!(set(&global, "models.notanum.max_tokens", "1".to_string()).is_err());
    assert!(set(&global, "models.-1.max_tokens", "1".to_string()).is_err());
    assert!(set(&global, "agent.max_iterations.foo", "1".to_string()).is_err());
    assert!(set(&global, "agent.max_iterations", "abc".to_string()).is_err());
    assert!(set(&global, "agent..max_iterations", "1".to_string()).is_err());
    assert!(set(&global, "agent.tool_blocklist.5", "1".to_string()).is_err());

    let err = set(&global, "models.0", "1".to_string()).unwrap_err();
    assert!(
        !err.to_string().contains("Empty config key"),
        "misleading error: {err}"
    );
    let err = set(&global, "models.99", "1".to_string()).unwrap_err();
    assert!(
        err.to_string().contains("out of bounds"),
        "misleading error: {err}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), fixture);
}

#[test]
fn set_nested_value_handles_inline_table_arrays_and_errors() {
    let mut doc: toml_edit::DocumentMut = "models = [{ name = \"m\", max_tokens =  10 }] # arr\n"
        .parse()
        .unwrap();
    set_nested_value(&mut doc, "models.0.max_tokens", "20").unwrap();
    let out = doc.to_string();
    assert!(out.contains("max_tokens =  20"), "value decor lost: {out}");
    assert!(out.contains("# arr"), "outer comment lost: {out}");

    assert!(set_nested_value(&mut doc, "models.1.max_tokens", "30").is_err());

    let mut nested_arr: toml_edit::DocumentMut = "a = [[1, 2]]\n".parse().unwrap();
    let err = set_nested_value(&mut nested_arr, "a.0.1", "9").unwrap_err();
    assert!(
        err.to_string().contains("Array element 0 is not a table"),
        "unexpected error: {err}"
    );
}

#[test]
fn get_nested_value_supports_array_indices() {
    let v = serde_json::json!({
        "models": [{"max_tokens": 8192}, {"max_tokens": 4096}],
        "channels": [{"platform": {"app_id": "cli_a"}}],
    });
    assert_eq!(
        get_nested_value(&v, "models.0.max_tokens").and_then(|x| x.as_u64()),
        Some(8192)
    );
    assert_eq!(
        get_nested_value(&v, "models.1.max_tokens").and_then(|x| x.as_u64()),
        Some(4096)
    );
    assert_eq!(
        get_nested_value(&v, "channels.0.platform.app_id").and_then(|x| x.as_str()),
        Some("cli_a")
    );
    assert!(get_nested_value(&v, "models.2.max_tokens").is_none());
    assert!(get_nested_value(&v, "models.-1.max_tokens").is_none());
    assert!(get_nested_value(&v, "models.abc.max_tokens").is_none());
}
