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
    let dir = std::env::temp_dir().join(format!("cfg-set-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");

    let base = toml::to_string(&kernel::config::Config::default())
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with("channels = "))
        .collect::<Vec<_>>()
        .join("\n");
    let fixture = format!(
        "# 顶部注释：不要丢\n{base}\n[[channels]]\nname = \"feishu\"\nenabled = true\nallowed_users = [\"ou_a\"] # 白名单注释\n\n[channels.platform]\ntype = \"feishu\"\napp_id = \"cli_x\"\napp_secret = \"sec\"\n"
    );
    std::fs::write(&path, &fixture).unwrap();

    let global = crate::args::GlobalArgs {
        config: Some(path.clone()),
        dir: None,
    };
    let model_name = kernel::config::Config::default().models[0].name.clone();
    set(&global, "agent.default_model", model_name.clone()).unwrap();
    set(&global, "models.0.max_tokens", "64000".to_string()).unwrap();
    set(&global, "agent.max_iterations", "77".to_string()).unwrap();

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

    let cfg = kernel::config::Config::from_file(&path).unwrap();
    assert_eq!(cfg.agent.default_model, model_name);
    assert_eq!(cfg.models[0].max_tokens, Some(64000));
    assert_eq!(cfg.agent.max_iterations, 77);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn config_set_rejects_bad_input_without_touching_file() {
    let dir = std::env::temp_dir().join(format!("cfg-set-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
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
    assert!(set(&global, "agent.max_iterations", "abc".to_string()).is_err());
    assert!(set(&global, "agent..max_iterations", "1".to_string()).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), fixture);

    std::fs::remove_dir_all(&dir).ok();
}
