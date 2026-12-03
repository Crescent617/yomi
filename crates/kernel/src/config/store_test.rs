use super::{diff_configs, ConfigStore};
use crate::config::Config;

fn temp_config_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("config.toml")
}

#[test]
fn diff_no_change_is_empty() {
    let config = Config::default();
    let diff = diff_configs(&config, &config.clone());
    assert!(diff.is_empty());
}

#[test]
fn diff_restart_required_fields() {
    let old = Config::default();

    let mut new = old.clone();
    new.data_dir = "/tmp/elsewhere".into();
    assert_eq!(diff_configs(&old, &new).restart_required, ["data_dir"]);

    let mut new = old.clone();
    new.env.insert("FOO".to_string(), "bar".to_string());
    assert_eq!(diff_configs(&old, &new).restart_required, ["env"]);

    let mut new = old.clone();
    new.socket_auth_hash = Some("blake3:deadbeef".to_string());
    assert_eq!(
        diff_configs(&old, &new).restart_required,
        ["socket_auth_hash"]
    );

    let mut new = old.clone();
    new.skill_scan_depth += 1;
    assert_eq!(
        diff_configs(&old, &new).restart_required,
        ["skill_scan_depth"]
    );
    assert!(!diff_configs(&old, &new).is_empty());
}

#[test]
fn diff_channels_changed() {
    let old = Config::default();
    let mut new = old.clone();
    let mut channel = crate::channels::ChannelConfig::default();
    channel.name = "feishu-bot".to_string();
    channel.enabled = true;
    new.channels.push(channel);
    let diff = diff_configs(&old, &new);
    assert!(diff.channels_changed);
    assert!(diff.restart_required.is_empty());
    assert!(diff.pending_restart.is_empty());
}

#[test]
fn diff_pending_restart_fields() {
    let old = Config::default();
    let mut new = old.clone();
    new.max_checkpoints += 1;
    let diff = diff_configs(&old, &new);
    assert_eq!(diff.pending_restart, ["max_checkpoints"]);
    assert!(diff.restart_required.is_empty());
    assert!(!diff.channels_changed);
}

#[test]
fn prepare_reload_parses_and_diffs() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "max_checkpoints = 5\n").unwrap();
    let initial = crate::config::parse_effective_config("max_checkpoints = 5\n").unwrap();
    let store = ConfigStore::new(initial, path.clone());

    // 未修改：空 diff
    assert!(store.prepare_reload().unwrap().diff.is_empty());

    // 热更项：pending
    std::fs::write(&path, "max_checkpoints = 7\n").unwrap();
    let plan = store.prepare_reload().unwrap();
    assert_eq!(plan.diff.pending_restart, ["max_checkpoints"]);
    assert_eq!(plan.new_config.max_checkpoints, 7);
    // 未 commit：快照仍是旧值
    assert_eq!(store.get().max_checkpoints, 5);

    store.commit(plan);
    assert_eq!(store.get().max_checkpoints, 7);
}

#[test]
fn prepare_reload_rejects_invalid_toml() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "not [valid toml").unwrap();
    let store = ConfigStore::new(Config::default(), path);
    assert!(store.prepare_reload().is_err());
}

#[test]
fn prepare_reload_missing_file_is_default_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir); // 不存在
    // 与生产一致：初始快照是 effective 配置（init_kernel 已 finalize）
    let initial = crate::config::parse_effective_config("").unwrap();
    let store = ConfigStore::new(initial, path);
    let plan = store.prepare_reload().unwrap();
    assert!(plan.diff.is_empty());
}

#[test]
fn rollback_disk_restores_last_good() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "max_checkpoints = 5\n").unwrap();
    let initial = crate::config::parse_effective_config("max_checkpoints = 5\n").unwrap();
    let store = ConfigStore::new(initial, path.clone());

    // 模拟：写入新配置 → prepare → 应用失败 → 磁盘回滚
    std::fs::write(&path, "max_checkpoints = 9\n").unwrap();
    let _plan = store.prepare_reload().unwrap();
    store.rollback_disk().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 5\n"
    );

    // 回滚后 re-prepare：与快照一致，空 diff
    assert!(store.prepare_reload().unwrap().diff.is_empty());
}

#[test]
fn commit_updates_last_good_for_next_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "max_checkpoints = 5\n").unwrap();
    let initial = crate::config::parse_effective_config("max_checkpoints = 5\n").unwrap();
    let store = ConfigStore::new(initial, path.clone());

    std::fs::write(&path, "max_checkpoints = 7\n").unwrap();
    let plan = store.prepare_reload().unwrap();
    store.commit(plan);

    // 第二次变更应用失败：回滚到 7（上一次成功应用的），不是 5
    std::fs::write(&path, "max_checkpoints = 9\n").unwrap();
    store.rollback_disk().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 7\n"
    );
}
