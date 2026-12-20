use super::*;

fn cron_job(next_run_at: Option<chrono::DateTime<chrono::Utc>>) -> kernel::cron::CronJob {
    kernel::cron::CronJob {
        id: kernel::cron::CronJobId::from("j1".to_string()),
        name: "test".to_string(),
        schedule: "0 9 * * *".to_string(),
        action: kernel::cron::CronAction::Shell {
            command: "true".to_string(),
            working_dir: None,
        },
        status: kernel::cron::CronJobStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        next_run_at,
        last_run_at: None,
        run_count: 0,
        max_runs: 0,
        expires_at: chrono::Utc::now() + chrono::Duration::days(365),
        last_error: None,
        precheck: None,
        last_skipped_at: None,
        last_skip_reason: None,
    }
}

#[test]
fn cron_check_levels_and_next_only_from_active() {
    let now = chrono::Utc::now();
    let ok = cron_check(
        &[cron_job(Some(now + chrono::Duration::minutes(10)))],
        &[],
        now,
        1000,
    );
    assert_eq!(ok.level, Level::Ok);
    assert_eq!(ok.detail, "1 active, 0 failed, next in 10m");

    // failed 里有更早（甚至已过期）的 next_run_at 也不影响 next，且 level 变 Warn
    let mut f1 = cron_job(Some(now - chrono::Duration::hours(2)));
    f1.status = kernel::cron::CronJobStatus::Failed;
    let mut f2 = cron_job(Some(now + chrono::Duration::minutes(1)));
    f2.status = kernel::cron::CronJobStatus::Failed;
    let warn = cron_check(
        &[
            cron_job(Some(now + chrono::Duration::minutes(10))),
            cron_job(Some(now + chrono::Duration::minutes(5))),
        ],
        &[f1, f2],
        now,
        1000,
    );
    assert_eq!(warn.level, Level::Warn);
    assert_eq!(warn.detail, "2 active, 2 failed, next in 5m");
}

#[test]
fn cron_check_empty_active_and_short_overdue() {
    let now = chrono::Utc::now();
    let mut f = cron_job(None);
    f.status = kernel::cron::CronJobStatus::Failed;
    let none_sched = cron_check(&[], &[f], now, 1000);
    assert_eq!(none_sched.level, Level::Warn);
    assert_eq!(none_sched.detail, "0 active, 1 failed, none scheduled");

    // 逾期 30 秒：不能被 num_minutes() 截成 0 误报 "next in 0m"
    let overdue = cron_check(
        &[cron_job(Some(now - chrono::Duration::seconds(30)))],
        &[],
        now,
        1000,
    );
    assert_eq!(overdue.detail, "1 active, 0 failed, overdue");
}

#[test]
fn cron_check_marks_counts_at_limit_as_lower_bound() {
    let now = chrono::Utc::now();
    let capped = cron_check(
        &[cron_job(None), cron_job(None)],
        &[cron_job(None), cron_job(None)],
        now,
        2,
    );
    assert_eq!(capped.detail, "2+ active, 2+ failed, none scheduled");

    let below = cron_check(&[cron_job(None)], &[], now, 2);
    assert_eq!(below.detail, "1 active, 0 failed, none scheduled");
}

#[test]
fn load_config_unfinalized_preserves_bad_default_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut def = kernel::config::Config::default();
    def.agent.default_model = "missing-model".to_string();
    std::fs::write(&path, toml::to_string(&def).unwrap()).unwrap();
    let global = crate::args::GlobalArgs {
        config: Some(path),
        dir: None,
    };
    let raw = load_config_unfinalized(&global).unwrap();
    assert_eq!(raw.agent.default_model, "missing-model");
    assert!(!raw.models.iter().any(|m| m.name == raw.agent.default_model));
}
