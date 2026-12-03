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
fn prepare_reload_missing_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir); // 不存在
                                       // 与生产一致：初始快照是 effective 配置（init_kernel 已 finalize）
    let initial = crate::config::parse_effective_config("").unwrap();
    let store = ConfigStore::new(initial, path);
    // review S1：缺文件直接报错、保持现状——「按默认收敛」会停掉全部 channel。
    let err = store
        .prepare_reload()
        .err()
        .expect("missing config file must fail prepare_reload");
    assert!(err.to_string().contains("not found"), "{err}");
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
    let backup = store.rollback_disk().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 5\n"
    );
    // 被拒版本（9）留有备份。
    let backup = backup.expect("rejected content must be backed up");
    assert_eq!(
        std::fs::read_to_string(&backup).unwrap(),
        "max_checkpoints = 9\n"
    );

    // 回滚后 re-prepare：与快照一致，空 diff
    assert!(store.prepare_reload().unwrap().diff.is_empty());

    // 盘上内容与回滚目标一致：无被拒版本，不产生备份。
    assert!(store.rollback_disk().unwrap().is_none());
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
    assert!(store.rollback_disk().unwrap().is_some());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 7\n"
    );
}

// ── Adversarial: 边界与不变量守护（SDET 追加） ───────────────────────

/// 守护故障：log_dir / skill_folders 被意外移出 C 类——storage/log 句柄
/// 与 skill 扫描器都按启动路径打开，热换路径而进程不重启 = 静默写错位置。
/// （diff_restart_required_fields 未覆盖这两个字段。）
#[test]
fn diff_restart_required_covers_log_dir_and_skill_folders() {
    let old = Config::default();

    let mut new = old.clone();
    new.log_dir = Some("/tmp/elsewhere-logs".into());
    assert_eq!(diff_configs(&old, &new).restart_required, ["log_dir"]);

    let mut new = old.clone();
    new.skill_folders = Some(vec!["/tmp/extra-skills".to_string()]);
    assert_eq!(diff_configs(&old, &new).restart_required, ["skill_folders"]);
    assert!(!diff_configs(&old, &new).is_empty());
}

/// 守护故障：配置文件被删后 reload 的两处破坏力——(a) 按默认配置收敛
/// 会停掉全部 channel（误删文件不能造成这种破坏，review S1：直接报错、
/// 保持现状）；(b) 回滚路径在文件缺失时不该报错或复活陈旧配置——
/// 写回 last_good 即可。
#[test]
fn deleted_config_file_errors_and_rollback_restores_last_good() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "max_checkpoints = 9\n").unwrap();
    let initial = crate::config::parse_effective_config("max_checkpoints = 9\n").unwrap();
    let store = ConfigStore::new(initial, path.clone());

    // 文件被删：prepare_reload 直接报错、不产出计划（快照与磁盘都不动）。
    std::fs::remove_file(&path).unwrap();
    let err = store
        .prepare_reload()
        .err()
        .expect("missing config file must fail prepare_reload");
    assert!(
        err.to_string().contains("not found"),
        "missing config file must be an explicit error: {err}"
    );
    assert_eq!(
        store.get().max_checkpoints,
        9,
        "missing file must not touch the running snapshot"
    );

    // 失败应用的磁盘回滚：文件已不在，无被拒版本可备份（None），
    // 写回 last_good 重建文件。
    assert!(store.rollback_disk().unwrap().is_none());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 9\n",
        "rollback must restore last_good even when the file was deleted"
    );
    assert!(
        store.prepare_reload().unwrap().diff.is_empty(),
        "rolled-back disk must match the committed snapshot"
    );
}

// ── Adversarial: 写盘串行化与回滚备份（SDET P1-2 追加） ─────────────

/// 守护故障（review M2）：盘上内容读不出（如编辑器存成非 UTF-8）时，
/// 无备份直接覆盖与「覆盖前备份」的承诺相反——用户那次编辑没有任何
/// 副本。必须拒绝覆盖、原样保留盘上字节。
#[test]
fn rollback_disk_refuses_to_overwrite_unreadable_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "max_checkpoints = 5\n").unwrap();
    let initial = crate::config::parse_effective_config("max_checkpoints = 5\n").unwrap();
    let store = ConfigStore::new(initial, path.clone());

    let bad: &[u8] = &[0xff, 0xfe, 0x66, 0x6f]; // 非 UTF-8
    std::fs::write(&path, bad).unwrap();
    let err = store.rollback_disk().unwrap_err();
    assert!(
        err.to_string().contains("rollback refused"),
        "unreadable disk content must refuse the overwrite: {err}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bad,
        "refused rollback must leave the user's bytes untouched"
    );
}

/// 守护故障：写盘与 reload 的 TOCTOU——reload prepare→commit 窗口内
/// 落盘的修改被静默架空（快照按旧盘内容 commit，写入要等下次 reload
/// 才生效，甚至可能被回滚抹掉）。串行化后：写盘阻塞在 reload 锁后，
/// 锁释放才落盘，结果可预期。
#[tokio::test]
async fn set_config_during_reload_is_serialized() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "max_checkpoints = 5\n").unwrap();
    let initial = crate::config::parse_effective_config("max_checkpoints = 5\n").unwrap();
    let store = ConfigStore::new(initial, path.clone());

    // 模拟 reload 的 prepare→commit 窗口持锁。
    let guard = store.reload_lock().await;
    let store2 = store.clone();
    let writer =
        tokio::spawn(async move { store2.set_config_guarded("max_checkpoints = 7\n").await });

    // 写盘必须阻塞在 reload 锁后，盘保持旧内容。
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !writer.is_finished(),
        "set_config must wait for the in-flight reload to finish"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 5\n",
        "no write may land inside the reload window"
    );

    // reload 结束（锁释放）：写盘落定，内容可预期。
    drop(guard);
    writer.await.unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 7\n"
    );
}

/// 守护故障：rollback_disk 把盘上修改（bind 新落的凭据、用户手编
/// 草稿）无备份抹掉。回滚必须先把被拒版本备份到
/// `{config}.rejected-{ts}.bak` 并如实返回路径。
#[test]
fn failed_reload_preserves_rejected_content_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_config_path(&dir);
    std::fs::write(&path, "max_checkpoints = 5\n").unwrap();
    let initial = crate::config::parse_effective_config("max_checkpoints = 5\n").unwrap();
    let store = ConfigStore::new(initial, path.clone());

    // 被拒版本：含「用户编辑成果」的草稿。
    let rejected = "max_checkpoints = 9\n# 还没保存进快照的手编草稿\n";
    std::fs::write(&path, rejected).unwrap();

    let backup = store
        .rollback_disk()
        .unwrap()
        .expect("rejected content must be backed up before rollback");
    assert_eq!(
        std::fs::read_to_string(&backup).unwrap(),
        rejected,
        "backup must hold the rejected version byte-for-byte"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "max_checkpoints = 5\n",
        "disk rolls back to last good"
    );
    let fname = backup.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        fname.starts_with("config.toml.rejected-") && fname.ends_with(".bak"),
        "unexpected backup name: {fname}"
    );
}
