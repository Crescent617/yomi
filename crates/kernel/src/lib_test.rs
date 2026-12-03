use super::*;

fn hermetic_config() -> Config {
    // Keep the test hermetic: no skill folders from the host machine.
    let mut config = Config {
        skill_folders: Some(vec![]),
        ..Config::default()
    };
    config.finalize();
    config
}

#[tokio::test]
async fn build_agent_config_renders_default_name() {
    let config = hermetic_config();
    let agent = build_agent_config(&config).await;
    assert!(agent.system_prompt.starts_with("You are Yomi,"));
    assert!(!agent.system_prompt.contains("{{name}}"));
}

#[tokio::test]
async fn build_agent_config_renders_configured_name() {
    let mut config = hermetic_config();
    config.agent.name = "Claw".to_string();
    let agent = build_agent_config(&config).await;
    assert!(agent.system_prompt.starts_with("You are Claw,"));
}

#[tokio::test]
async fn build_kernel_applies_configured_skill_scan_depth() {
    let tmp = tempfile::TempDir::new().unwrap();
    let skill_dir = tmp.path().join(".agents/skills/group/child");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: grouped child skill\n---\nbody\n",
    )
    .unwrap();

    let mut shallow = hermetic_config();
    shallow.data_dir = tmp.path().join("data-shallow");
    let kernel = build_kernel(&shallow, false, None).await.unwrap();
    let prompt = kernel
        .preview_system_prompt(Some(tmp.path().to_string_lossy().into_owned()), None)
        .await
        .unwrap();
    assert!(!prompt.contains("group:child"));

    let mut deep = hermetic_config();
    deep.data_dir = tmp.path().join("data-deep");
    deep.skill_scan_depth = 2;
    let kernel = build_kernel(&deep, false, None).await.unwrap();
    let prompt = kernel
        .preview_system_prompt(Some(tmp.path().to_string_lossy().into_owned()), None)
        .await
        .unwrap();
    assert!(prompt.contains("name: group:child\n"));
    assert!(prompt.contains("description: grouped child skill\n"));
}
