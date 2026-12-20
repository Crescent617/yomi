use super::*;

fn row(max_runs: Option<i64>, expires_at: Option<&str>) -> CronJobRow {
    CronJobRow {
        last_skipped_at: None,
        last_skip_reason: None,
        id: "cron_test".to_string(),
        name: "test".to_string(),
        schedule: "0 9 * * *".to_string(),
        action: r#"{"type":"shell","command":"true","working_dir":null}"#.to_string(),
        status: "active".to_string(),
        created_at: Utc::now().to_rfc3339(),
        updated_at: Utc::now().to_rfc3339(),
        next_run_at: None,
        last_run_at: None,
        run_count: 0,
        max_runs,
        expires_at: expires_at.map(str::to_string),
        last_error: None,
        precheck: None,
    }
}

#[test]
fn legacy_null_limits_read_as_sentinels() {
    let job: CronJob = row(None, None).into();
    assert_eq!(job.max_runs, UNLIMITED_MAX_RUNS);
    assert_eq!(job.expires_at, NEVER_EXPIRES);
    assert!(!job.has_max_runs());
    assert!(!job.has_expiry());
}

#[test]
fn stored_limits_round_trip() {
    let expires = "2027-01-01T00:00:00+00:00";
    let job: CronJob = row(Some(5), Some(expires)).into();
    assert_eq!(job.max_runs, 5);
    assert!(job.has_max_runs());
    assert!(job.has_expiry());
    assert_eq!(job.expires_at.to_rfc3339(), expires);
}

#[test]
fn sentinel_values_round_trip() {
    // A job written with the sentinels reads back as unlimited / never.
    let job: CronJob = row(Some(0), Some(&NEVER_EXPIRES.to_rfc3339())).into();
    assert_eq!(job.max_runs, UNLIMITED_MAX_RUNS);
    assert_eq!(job.expires_at, NEVER_EXPIRES);
}

// ── DB-backed tests (real SQLite, full migrations) ─────────────────────

async fn test_store() -> SqliteCronStore {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    SqliteCronStore::new(pool)
}

fn shell_job(name: &str) -> CronJob {
    let now = Utc::now();
    CronJob {
        last_skipped_at: None,
        last_skip_reason: None,
        id: CronJobId::new(),
        name: name.to_string(),
        schedule: "0 9 * * *".to_string(),
        action: CronAction::Shell {
            command: "true".to_string(),
            working_dir: None,
        },
        status: CronJobStatus::Active,
        created_at: now,
        updated_at: now,
        next_run_at: None,
        last_run_at: None,
        run_count: 0,
        max_runs: UNLIMITED_MAX_RUNS,
        expires_at: NEVER_EXPIRES,
        last_error: None,
        precheck: None,
    }
}

#[tokio::test]
async fn get_by_name_round_trip() {
    let store = test_store().await;
    assert!(store.get_by_name("daily").await.unwrap().is_none());

    let job = shell_job("daily");
    store.create(&job).await.unwrap();

    let found = store.get_by_name("daily").await.unwrap().unwrap();
    assert_eq!(found.id.0, job.id.0);
}

#[tokio::test]
async fn duplicate_name_create_is_duplicate_name_error() {
    let store = test_store().await;
    store.create(&shell_job("daily")).await.unwrap();

    let err = store.create(&shell_job("daily")).await.unwrap_err();
    assert!(matches!(err, CronError::DuplicateName(_)));
}

#[tokio::test]
async fn duplicate_name_update_is_duplicate_name_error() {
    let store = test_store().await;
    store.create(&shell_job("a")).await.unwrap();
    let b = shell_job("b");
    store.create(&b).await.unwrap();

    let input = UpdateCronJobInput {
        name: Some("a".to_string()),
        ..Default::default()
    };
    let err = store.update(&b.id, &input).await.unwrap_err();
    assert!(matches!(err, CronError::DuplicateName(_)));
}

#[tokio::test]
async fn precheck_round_trip_and_three_state_update() {
    let store = test_store().await;
    let mut job = shell_job("sensor");
    job.precheck = Some("test -f /tmp/new".to_string());
    store.create(&job).await.unwrap();
    assert_eq!(
        store
            .get(&job.id)
            .await
            .unwrap()
            .unwrap()
            .precheck
            .as_deref(),
        Some("test -f /tmp/new")
    );

    // None = 不变
    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                name: Some("sensor2".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .get(&job.id)
            .await
            .unwrap()
            .unwrap()
            .precheck
            .as_deref(),
        Some("test -f /tmp/new")
    );

    // Some(cmd) = 设置
    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                precheck: Some("exit 0".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .get(&job.id)
            .await
            .unwrap()
            .unwrap()
            .precheck
            .as_deref(),
        Some("exit 0")
    );

    // Some("") = 清除（落 NULL）
    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                precheck: Some(String::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(store.get(&job.id).await.unwrap().unwrap().precheck, None);
}

#[tokio::test]
async fn precheck_update_whitespace_only_clears() {
    let store = test_store().await;
    let mut job = shell_job("ws-gate");
    job.precheck = Some("exit 0".to_string());
    store.create(&job).await.unwrap();

    // 各种 Unicode 空白（空格/tab/换行）都归一为清除——Rust 侧归一，
    // 不依赖 SQL TRIM（它只剥 U+0020）
    for ws in ["", "\t", "  \n\t "] {
        store
            .update(
                &job.id,
                &UpdateCronJobInput {
                    precheck: Some("exit 0".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update(
                &job.id,
                &UpdateCronJobInput {
                    precheck: Some(ws.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.get(&job.id).await.unwrap().unwrap().precheck,
            None,
            "whitespace {ws:?} must clear the gate"
        );
    }
}

#[tokio::test]
async fn list_by_prefix_filters_and_escapes() {
    let store = test_store().await;
    for name in [
        "ext:demo:dream",
        "ext:demo:janitor",
        "ext:demolition:x",
        "user:job",
    ] {
        CronStore::create(&store, &shell_job(name)).await.unwrap();
    }

    let got = CronStore::list_by_prefix(&store, "ext:demo:", 10)
        .await
        .unwrap();
    let mut names: Vec<String> = got.into_iter().map(|j| j.name).collect();
    names.sort();
    // "ext:demolition:x" 不匹配（前缀边界在冒号）；LIKE 通配符被 ESCAPE。
    assert_eq!(names, vec!["ext:demo:dream", "ext:demo:janitor"]);

    // LIKE 特殊字符（名字规则其实不允许，ESCAPE 兜底防御）：
    // 注入 % 不会变成"匹配一切"。
    assert!(CronStore::list_by_prefix(&store, "ext:%:", 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn set_last_error_writes_without_touching_run_stats() {
    let store = test_store().await;
    let job = shell_job("digest");
    store.create(&job).await.unwrap();

    // 入队记账（worker 同步路径）：run_count 1、无错误。
    store.record_execution(&job.id, None).await.unwrap();
    // 异步回执（watcher 路径）：turn 失败只写 last_error。
    store
        .set_last_error(&job.id, Some("cron turn failed: boom".to_string()))
        .await
        .unwrap();

    let found = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(found.run_count, 1, "receipt must not double-count the run");
    assert!(found.last_run_at.is_some());
    assert_eq!(found.last_error.as_deref(), Some("cron turn failed: boom"));

    // SendMessage 成功记账：run_count 增但不碰 last_error（成败/清错
    // 归异步回执，避免与回执反序覆盖）。
    store.record_execution_keeping_error(&job.id).await.unwrap();
    let found = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(found.run_count, 2);
    assert_eq!(found.last_error.as_deref(), Some("cron turn failed: boom"));

    // 回执判定完成 → 清错。
    store.set_last_error(&job.id, None).await.unwrap();
    let found = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(found.run_count, 2);
    assert_eq!(found.last_error, None);

    // Shell 类同步记账仍自带错误写。
    store
        .record_execution(&job.id, Some("shell failed".to_string()))
        .await
        .unwrap();
    let found = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(found.run_count, 3);
    assert_eq!(found.last_error.as_deref(), Some("shell failed"));
}

#[tokio::test]
async fn receipt_failure_marks_completed_job_failed_but_not_active_or_clear() {
    let store = test_store().await;
    let mut job = shell_job("one-shot-msg");
    job.max_runs = 1;
    job.next_run_at = Some(Utc::now() + chrono::Duration::hours(1));
    store.create(&job).await.unwrap();

    // 入队即计次 + complete_job 标 completed（scheduler 路径经 store.update）
    store.record_execution_keeping_error(&job.id).await.unwrap();
    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                status: Some(CronJobStatus::Completed),
                clear_next_run_at: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let done = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(done.status, CronJobStatus::Completed);
    assert!(done.next_run_at.is_none(), "completed clears next_run_at");

    // 异步失败回执晚到：completed → failed，写 last_error
    store
        .set_last_error(&job.id, Some("cron turn failed: delivery boom".into()))
        .await
        .unwrap();
    let failed = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(failed.status, CronJobStatus::Failed);
    assert_eq!(
        failed.last_error.as_deref(),
        Some("cron turn failed: delivery boom")
    );

    // 之后手动重跑成功：成功回执把状态对称恢复回 completed、清掉错误，不改动计次与 next_run_at
    store.set_last_error(&job.id, None).await.unwrap();
    let recovered = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(recovered.status, CronJobStatus::Completed);
    assert_eq!(recovered.last_error, None);
    assert_eq!(recovered.run_count, 1);
    assert!(recovered.next_run_at.is_none());

    // active 周期任务失败只写 last_error，不改 active 状态（避免退出调度）
    let mut periodic = shell_job("periodic-msg");
    periodic.action = CronAction::SendMessage {
        session_id: None,
        content: "hi".into(),
        session_template: None,
    };
    store.create(&periodic).await.unwrap();
    store
        .set_last_error(&periodic.id, Some("cron turn failed".into()))
        .await
        .unwrap();
    assert_eq!(
        store.get(&periodic.id).await.unwrap().unwrap().status,
        CronJobStatus::Active
    );
}

#[tokio::test]
async fn success_receipt_does_not_complete_failed_jobs_below_max_runs() {
    let store = test_store().await;
    // 停机错过标记的 failed：run_count=0 < max_runs=1，清错但保持 failed
    let mut missed = shell_job("missed-one-shot");
    missed.max_runs = 1;
    missed.run_count = 0;
    missed.status = CronJobStatus::Failed;
    missed.last_error = Some("missed one-shot schedule".into());
    store.create(&missed).await.unwrap();

    store.set_last_error(&missed.id, None).await.unwrap();
    let after = store.get(&missed.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Failed);
    assert_eq!(after.last_error, None);

    // 不限次数周期任务（max_runs=0）即使曾被标 failed 也不因回执成功被改成 completed
    let mut periodic = shell_job("periodic-failed");
    periodic.max_runs = 0;
    periodic.run_count = 3;
    periodic.status = CronJobStatus::Failed;
    store.create(&periodic).await.unwrap();
    store.set_last_error(&periodic.id, None).await.unwrap();
    assert_eq!(
        store.get(&periodic.id).await.unwrap().unwrap().status,
        CronJobStatus::Failed
    );
}

#[tokio::test]
async fn record_skip_persists_reason_without_touching_run_stats_or_status() {
    let store = test_store().await;
    let mut job = shell_job("gated");
    job.precheck = Some("exit 1".into());
    job.next_run_at = Some(Utc::now() + chrono::Duration::minutes(5));
    store.create(&job).await.unwrap();
    store.record_execution(&job.id, None).await.unwrap();

    store
        .record_skip(&job.id, "precheck exited with code Some(1): no new items")
        .await
        .unwrap();
    let found = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(found.run_count, 1, "skip does not increment run_count");
    assert_eq!(found.status, CronJobStatus::Active);
    assert_eq!(found.last_error, None, "skip does not write last_error");
    assert!(found.last_skipped_at.is_some());
    assert_eq!(
        found.last_skip_reason.as_deref(),
        Some("precheck exited with code Some(1): no new items")
    );

    // 后续真正执行也不被旧的 skip 字段干扰
    store.record_execution(&job.id, None).await.unwrap();
    let found = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(found.run_count, 2);
    assert!(found.last_skipped_at.is_some());
}

// ── update 收口的排期校验与 next_run_at 规则（所有入口共用） ───────────

#[tokio::test]
async fn update_resume_active_recomputes_past_next_run_at() {
    let store = test_store().await;
    let mut job = shell_job("paused-one-shot");
    job.schedule = "0 9 * * *".into();
    job.max_runs = 1;
    job.status = CronJobStatus::Paused;
    job.next_run_at = Some(Utc::now() - chrono::Duration::hours(3));
    store.create(&job).await.unwrap();

    let ok = store
        .update(
            &job.id,
            &UpdateCronJobInput {
                status: Some(CronJobStatus::Active),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(ok);
    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Active);
    let next = after.next_run_at.expect("resume must set next_run_at");
    assert!(
        next > Utc::now(),
        "resumed next_run_at must be in the future, got {next}"
    );
}

#[tokio::test]
async fn update_already_active_does_not_push_next_run_at() {
    let store = test_store().await;
    let mut job = shell_job("active-keep");
    job.next_run_at = Some(Utc::now() + chrono::Duration::hours(5));
    let original_next = job.next_run_at;
    store.create(&job).await.unwrap();

    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                name: Some("renamed".to_string()),
                status: Some(CronJobStatus::Active),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.name, "renamed");
    assert_eq!(after.next_run_at, original_next);
}

#[tokio::test]
async fn update_schedule_change_recomputes_next_run_at_when_not_given() {
    let store = test_store().await;
    let mut job = shell_job("change-sched");
    job.next_run_at = Some(Utc::now() + chrono::Duration::days(2));
    store.create(&job).await.unwrap();

    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                schedule: Some("0 10 * * *".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.schedule, "0 10 * * *");
    let next = after.next_run_at.unwrap();
    assert!(next > Utc::now() && next != job.next_run_at.unwrap());
}

#[tokio::test]
async fn update_resume_rejects_far_one_shot_even_when_caller_bypasses_tool() {
    let store = test_store().await;
    // 存量脏数据：模拟历史上被静默推到明年的固定日期一次性班（裸 create 落库，绕过 create_cron_job 校验）
    let far = (chrono::Local::now() + chrono::Duration::days(200))
        .format("%M %H %d %m *")
        .to_string();
    let mut job = shell_job("legacy-far");
    job.schedule = far;
    job.max_runs = 1;
    job.status = CronJobStatus::Paused;
    store.create(&job).await.unwrap();

    // 直接 store.update(status=Active)，与卡片 cron_resume 完全同形
    let err = store
        .update(
            &job.id,
            &UpdateCronJobInput {
                status: Some(CronJobStatus::Active),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("45 days"), "{err}");
    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(
        after.status,
        CronJobStatus::Paused,
        "rejected resume must not change status"
    );
}

#[tokio::test]
async fn update_missing_job_with_schedule_still_returns_false() {
    let store = test_store().await;
    let missing = CronJobId::new();
    let ok = store
        .update(
            &missing,
            &UpdateCronJobInput {
                schedule: Some("0 10 * * *".to_string()),
                status: Some(CronJobStatus::Active),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!ok);
}
