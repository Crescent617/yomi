//! 配置热更的两条不变式：
//!
//! 1. **分类只有两类**——资源类（要重启）与值类（派生后即生效），新增字段默认落值类。
//! 2. **盘是意图**——任何失败路径都不改磁盘，只经 `status()` 如实报告差异。

use super::{derive, diff, ConfigStore};
use crate::config::{parse_effective_config, Config};

fn with_default_model(mut config: Config) -> Config {
    if config.models.is_empty() {
        config.models.push(crate::provider::ModelConfig::default());
    }
    config
}

/// 重名模型在解析阶段就被拒（唯一那道校验门），派生阶段不重复校验。
#[test]
fn parse_rejects_duplicate_model_names() {
    let toml = "[[models]]\nname = \"dup\"\n[[models]]\nname = \"dup\"\n";
    let err = parse_effective_config(toml).unwrap_err().to_string();
    assert!(err.contains("duplicate model name"), "{err}");
}

#[tokio::test]
async fn derive_carries_values_the_consumers_read() {
    let mut config = with_default_model(Config::default());
    config.agent.max_iterations = 7;
    config.agent.name = "小嘟".to_string();
    let snapshot = derive(&config).await;
    assert_eq!(snapshot.agent.max_iterations, 7);
    assert_eq!(snapshot.agent.name, "小嘟");
    assert_eq!(snapshot.auto_approve, config.auto_approve);
    // 消费侧（`agent`）与意图侧（`file`）同源：前者给运行期读，后者给 diff 用
    assert_eq!(
        snapshot.agent.max_iterations,
        snapshot.file.agent.max_iterations
    );
    assert!(snapshot.models.contains_key(&config.agent.default_model));
}

#[test]
fn channel_card_section_diffs_hot_and_parses_from_toml() {
    let config: Config = toml::from_str(
        "[channel_card]\npanel_text_max_chars = 100\nlive_card_max_bytes = 30000\nfinal_text_max_bytes = 20000\n",
    )
    .unwrap();
    assert_eq!(config.channel_card.panel_text_max_chars, Some(100));
    assert_eq!(config.channel_card.live_card_max_bytes, Some(30_000));
    assert_eq!(config.channel_card.final_text_max_bytes, Some(20_000));

    // 缺省即 None：部分配置回落内置默认，不报错。
    let bare: Config = toml::from_str("").unwrap();
    assert_eq!(
        bare.channel_card,
        crate::config::ChannelCardConfig::default()
    );

    // 差异归值类：渲染时现读活快照，reload 后下一张卡生效。
    let mut changed = bare.clone();
    changed.channel_card.live_card_max_bytes = Some(1);
    let d = diff(&bare, &changed);
    assert_eq!(d.hot, vec!["channel_card"]);
    assert!(d.restart_only.is_empty());
}

#[test]
fn restart_only_covers_exactly_the_built_resources() {
    let base = with_default_model(Config::default());

    // 值类：一个都不该被判成「需重启」
    let mut values = base.clone();
    values.agent.max_iterations = 42;
    values.features.all = !values.features.all;
    values.gc.auto = !values.gc.auto;
    values.tasks.fast_model = Some("other".to_string());
    values.channel_card.panel_text_max_chars = Some(100);
    values.models.push(crate::provider::ModelConfig {
        name: "extra".to_string(),
        ..crate::provider::ModelConfig::default()
    });
    let value_diff = diff(&base, &values);
    assert!(value_diff.restart_only.is_empty(), "{value_diff:?}");
    assert!(!value_diff.hot.is_empty(), "{value_diff:?}");

    // 资源类：逐个命中
    let mut data_dir = base.clone();
    data_dir.data_dir = std::path::PathBuf::from("/tmp/other-data-dir");
    assert_eq!(diff(&base, &data_dir).restart_only, vec!["data_dir"]);

    let mut env = base.clone();
    env.env.insert("FOO".to_string(), "bar".to_string());
    assert_eq!(diff(&base, &env).restart_only, vec!["env"]);

    let mut scan = base.clone();
    scan.skill_scan_depth = 2;
    assert_eq!(diff(&base, &scan).restart_only, vec!["skill_scan_depth"]);

    let mut checkpoints = base.clone();
    checkpoints.max_checkpoints = 9;
    assert_eq!(
        diff(&base, &checkpoints).restart_only,
        vec!["max_checkpoints"]
    );

    let mut socket = base.clone();
    socket.socket_auth_hash = Some("blake3:00".to_string());
    assert_eq!(diff(&base, &socket).restart_only, vec!["socket_auth_hash"]);
}

#[tokio::test]
async fn store_reports_drift_and_never_touches_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "[agent]\nmax_iterations = 3\n".to_string();
    std::fs::write(&path, &original).unwrap();

    let config = with_default_model(parse_effective_config(&original).unwrap());
    let store = ConfigStore::new(derive(&config).await, path.clone());
    assert_eq!(store.path(), path.as_path());

    // 盘没变：无漂移
    let status = store.status();
    assert!(!status.drift, "{status:?}");

    // 值类漂移：hot 列出段名，盘上内容原样保留
    let edited = "[agent]\nmax_iterations = 9\n".to_string();
    std::fs::write(&path, &edited).unwrap();
    let status = store.status();
    assert!(status.drift);
    assert_eq!(status.hot, vec!["agent".to_string()]);
    assert!(status.restart_only.is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);

    // 资源类漂移：restart_only 列出段名
    std::fs::write(&path, "max_checkpoints = 3\n").unwrap();
    let status = store.status();
    assert_eq!(status.restart_only, vec!["max_checkpoints".to_string()]);
    assert!(status.hot.contains(&"agent".to_string()), "{status:?}");

    // 盘上配置坏了：如实报 invalid，且不改盘
    std::fs::write(&path, "max_checkpoints = \"not a number\"\n").unwrap();
    let status = store.status();
    assert!(status.drift);
    assert!(status.invalid.is_some(), "{status:?}");
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("not a number"));
}

#[tokio::test]
async fn commit_swaps_the_snapshot_and_clears_last_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "[agent]\nmax_iterations = 1\n".to_string();
    std::fs::write(&path, &original).unwrap();
    let config = with_default_model(parse_effective_config(&original).unwrap());
    let store = ConfigStore::new(derive(&config).await, path.clone());
    assert_eq!(store.get().file.agent.max_iterations, 1);

    store.note_error("boom".to_string());
    assert_eq!(store.status().last_error.as_deref(), Some("boom"));

    let edited = "[agent]\nmax_iterations = 5\n".to_string();
    std::fs::write(&path, &edited).unwrap();
    let next = derive(&parse_effective_config(&edited).unwrap()).await;
    store.commit(next);
    assert_eq!(store.get().file.agent.max_iterations, 5);
    assert!(!store.status().drift, "commit 之后盘与内存应一致");
    assert!(
        store.status().last_error.is_none(),
        "成功应用后清空 last_error"
    );
}

#[tokio::test]
async fn set_config_guarded_writes_the_store_path_without_applying() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let store = ConfigStore::new(
        derive(&with_default_model(Config::default())).await,
        path.clone(),
    );
    store
        .set_config_guarded("[agent]\nmax_iterations = 4\n")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[agent]\nmax_iterations = 4\n"
    );
    // 写盘不动内存：生效仍走 reload（下一个工作单元）
    let default_max_iterations = crate::agent::AgentConfig::default().max_iterations;
    assert_eq!(
        store.get().file.agent.max_iterations,
        default_max_iterations
    );
}
