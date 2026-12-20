use super::*;
use crate::cron::types::{
    CronAction, CronJobId, CronJobStatus, UpdateCronJobInput, NEVER_EXPIRES, UNLIMITED_MAX_RUNS,
};
use crate::cron::{CronActionOutcome, CronScheduler};
use chrono::Utc;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// 跟踪 finalize 与闸门关心的副作用：执行记录、状态更新、跳过与开跑标记。
#[derive(Default)]
struct MockStore {
    jobs: Mutex<HashMap<String, CronJob>>,
    records: Mutex<Vec<Option<String>>>,
    enqueues: Mutex<Vec<Option<String>>>,
    updates: Mutex<Vec<UpdateCronJobInput>>,
    skips: Mutex<Vec<(String, String)>>,
    started: Mutex<Vec<String>>,
    completions: Mutex<Vec<String>>,
    fail_mark_started: AtomicBool,
    fail_record_execution: AtomicBool,
    fail_record_enqueue: AtomicBool,
    fail_complete_skipped: AtomicBool,
}

#[async_trait::async_trait]
impl CronStore for MockStore {
    async fn list_by_prefix(
        &self,
        _prefix: &str,
        _limit: usize,
    ) -> Result<Vec<crate::cron::CronJob>, crate::cron::CronError> {
        Ok(Vec::new())
    }
    async fn create(&self, job: &CronJob) -> Result<(), CronError> {
        self.jobs
            .lock()
            .unwrap()
            .insert(job.id.0.to_string(), job.clone());
        Ok(())
    }

    async fn get(&self, id: &CronJobId) -> Result<Option<CronJob>, CronError> {
        Ok(self.jobs.lock().unwrap().get(id.0.as_str()).cloned())
    }

    async fn get_by_name(&self, name: &str) -> Result<Option<CronJob>, CronError> {
        Ok(self
            .jobs
            .lock()
            .unwrap()
            .values()
            .find(|j| j.name == name)
            .cloned())
    }

    async fn list(
        &self,
        _status: Option<CronJobStatus>,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<CronJob>, CronError> {
        Ok(self.jobs.lock().unwrap().values().cloned().collect())
    }

    async fn update(&self, id: &CronJobId, input: &UpdateCronJobInput) -> Result<bool, CronError> {
        self.updates.lock().unwrap().push(input.clone());
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            if let Some(status) = &input.status {
                job.status = *status;
            }
            if input.clear_next_run_at {
                job.next_run_at = None;
            } else if let Some(next) = input.next_run_at {
                job.next_run_at = Some(next);
            }
        }
        Ok(true)
    }

    async fn delete(&self, id: &CronJobId) -> Result<bool, CronError> {
        Ok(self.jobs.lock().unwrap().remove(id.0.as_str()).is_some())
    }

    async fn list_active(&self) -> Result<Vec<CronJob>, CronError> {
        Ok(self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|j| j.status == CronJobStatus::Active)
            .cloned()
            .collect())
    }

    async fn record_execution(
        &self,
        id: &CronJobId,
        error: Option<String>,
    ) -> Result<(), CronError> {
        if self.fail_record_execution.load(Ordering::SeqCst) {
            return Err(CronError::Storage(
                "injected record_execution failure".into(),
            ));
        }
        self.records.lock().unwrap().push(error.clone());
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.run_count += 1;
            job.last_error = error;
            job.last_run_at = Some(Utc::now());
        }
        Ok(())
    }

    async fn set_last_error(&self, id: &CronJobId, error: Option<String>) -> Result<(), CronError> {
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.last_error = error;
        }
        Ok(())
    }

    async fn record_skip(&self, id: &CronJobId, reason: &str) -> Result<(), CronError> {
        self.skips
            .lock()
            .unwrap()
            .push((id.0.to_string(), reason.to_string()));
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.last_skipped_at = Some(Utc::now());
            job.last_skip_reason = Some(reason.to_string());
        }
        Ok(())
    }

    async fn complete_job(&self, id: &CronJobId) -> Result<(), CronError> {
        self.completions.lock().unwrap().push(id.0.to_string());
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            if job.status == CronJobStatus::Active {
                job.status = if job.last_error.is_some() {
                    CronJobStatus::Failed
                } else {
                    CronJobStatus::Completed
                };
                job.next_run_at = None;
            }
        }
        Ok(())
    }

    async fn mark_started(&self, id: &CronJobId) -> Result<(), CronError> {
        if self.fail_mark_started.load(Ordering::SeqCst) {
            return Err(CronError::Storage("injected mark_started failure".into()));
        }
        self.started.lock().unwrap().push(id.0.to_string());
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.last_run_at = Some(Utc::now());
            job.last_error = None;
        }
        Ok(())
    }

    async fn fail_job(&self, id: &CronJobId, reason: &str) -> Result<(), CronError> {
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.status = CronJobStatus::Failed;
            job.last_error = Some(reason.to_string());
            job.next_run_at = None;
        }
        Ok(())
    }

    async fn record_enqueue(&self, id: &CronJobId, error: Option<String>) -> Result<(), CronError> {
        if self.fail_record_enqueue.load(Ordering::SeqCst) {
            return Err(CronError::Storage("injected record_enqueue failure".into()));
        }
        self.enqueues.lock().unwrap().push(error.clone());
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.run_count += 1;
            job.last_run_at = Some(Utc::now());
            if error.is_some() {
                job.last_error = error;
            }
        }
        Ok(())
    }

    async fn complete_skipped_one_shot(&self, id: &CronJobId) -> Result<bool, CronError> {
        if self.fail_complete_skipped.load(Ordering::SeqCst) {
            return Err(CronError::Storage(
                "injected complete_skipped_one_shot failure".into(),
            ));
        }
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            if job.status == CronJobStatus::Active && job.max_runs == 1 {
                job.status = CronJobStatus::Completed;
                job.next_run_at = None;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl MockStore {
    fn records(&self) -> Vec<Option<String>> {
        self.records.lock().unwrap().clone()
    }

    fn updates(&self) -> Vec<UpdateCronJobInput> {
        self.updates.lock().unwrap().clone()
    }

    fn skips(&self) -> Vec<(String, String)> {
        self.skips.lock().unwrap().clone()
    }

    fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }

    fn completions(&self) -> Vec<String> {
        self.completions.lock().unwrap().clone()
    }
}

fn make_job(id: &str) -> CronJob {
    CronJob {
        last_skipped_at: None,
        last_skip_reason: None,
        id: CronJobId::from(id.to_string()),
        name: "test".to_string(),
        schedule: "0 0 9 * * *".to_string(),
        action: CronAction::Shell {
            command: "true".to_string(),
            working_dir: None,
        },
        status: CronJobStatus::Active,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        next_run_at: Some(Utc::now() + chrono::Duration::hours(1)),
        last_run_at: None,
        run_count: 0,
        max_runs: UNLIMITED_MAX_RUNS,
        expires_at: NEVER_EXPIRES,
        last_error: None,
        precheck: None,
    }
}

async fn fixture() -> (Arc<MockStore>, CronJob, Arc<CronScheduler>) {
    let store = Arc::new(MockStore::default());
    let job = make_job("j1");
    store.create(&job).await.unwrap();
    let (tx, _rx) = mpsc::channel(1);
    let scheduler = Arc::new(CronScheduler::new(store.clone(), tx));
    (store, job, scheduler)
}

#[tokio::test]
async fn finalize_done_records_success_and_keeps_job_active() {
    let (store, job, scheduler) = fixture().await;

    CronWorker::finalize(
        store.clone(),
        Some(scheduler),
        &job,
        Ok(CronActionOutcome::Done),
    )
    .await;

    assert_eq!(store.records(), &[None]);
    assert!(
        store.updates().iter().all(|u| u.status.is_none()),
        "Done must not touch job status"
    );
}

#[tokio::test]
async fn finalize_self_complete_marks_completed() {
    let (store, job, scheduler) = fixture().await;

    CronWorker::finalize(
        store.clone(),
        Some(scheduler),
        &job,
        Ok(CronActionOutcome::SelfComplete),
    )
    .await;

    assert_eq!(store.records(), &[None], "self-complete is not an error");
    assert_eq!(store.completions(), vec!["j1".to_string()]);
    let stored = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(stored.status, CronJobStatus::Completed);
}

#[tokio::test]
async fn finalize_error_unlimited_job_stays_active() {
    let (store, job, scheduler) = fixture().await;

    CronWorker::finalize(
        store.clone(),
        Some(scheduler),
        &job,
        Err(CronError::ShellFailed("boom".to_string())),
    )
    .await;

    let records = store.records();
    assert!(
        matches!(records.first(), Some(Some(e)) if e.contains("boom")),
        "failure must be recorded, got {records:?}"
    );
    let stored = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(stored.status, CronJobStatus::Active);
    assert_eq!(stored.run_count, 1);
    assert!(store.completions().is_empty());
    assert!(
        store.updates().iter().all(|u| u.status.is_none()),
        "unlimited job failure must reschedule, not complete"
    );
}

#[tokio::test]
async fn finalize_skipped_records_nothing_and_keeps_job_active() {
    let (store, job, scheduler) = fixture().await;

    CronWorker::finalize(
        store.clone(),
        Some(scheduler),
        &job,
        Ok(CronActionOutcome::Skipped),
    )
    .await;

    assert!(
        store.records().is_empty(),
        "a gate-skipped trigger is not an execution: no run_count/last_run_at"
    );
    assert_eq!(
        store.get(&job.id).await.unwrap().unwrap().status,
        CronJobStatus::Active
    );
    assert!(
        store.updates().iter().all(|u| u.status.is_none()),
        "periodic skip must not touch job status"
    );
}

// ── precheck 闸门（execute_gated） ─────────────────────────────────────

/// 记录每次被调用的 job，供闸门测试断言"放行/没放行"。
#[derive(Default)]
struct MockExecutor {
    calls: Mutex<Vec<CronJob>>,
}

#[async_trait::async_trait]
impl CronExecutor for MockExecutor {
    async fn execute_cron_action(&self, job: &CronJob) -> Result<CronActionOutcome, CronError> {
        self.calls.lock().unwrap().push(job.clone());
        Ok(CronActionOutcome::Done)
    }
}

#[tokio::test]
async fn gate_closed_skips_without_calling_executor() {
    let executor = MockExecutor::default();
    let mut job = make_job("j-gate");
    job.precheck = Some("exit 1".to_string());

    let store = Arc::new(MockStore::default());
    let r = CronWorker::execute_gated(&executor, &job, &std::env::temp_dir(), store.as_ref())
        .await
        .unwrap();

    assert_eq!(r, CronActionOutcome::Skipped);
    assert!(
        executor.calls.lock().unwrap().is_empty(),
        "gate closed must not run the action"
    );
    let skips = store.skips();
    assert_eq!(skips.len(), 1);
    assert_eq!(skips[0].0, "j-gate");
    assert!(skips[0].1.contains('1'), "skip reason kept: {}", skips[0].1);
    assert!(store.records().is_empty(), "skip must not record execution");
    assert!(
        store.started().is_empty(),
        "precheck skip must not mark job started"
    );
}

#[tokio::test]
async fn gate_open_appends_sensor_stdout_to_message() {
    let executor = MockExecutor::default();
    let mut job = make_job("j-gate");
    job.precheck = Some("echo 3-new-papers".to_string());
    job.action = CronAction::SendMessage {
        session_id: Some("sess-1".to_string()),
        content: "check inbox".to_string(),
        session_template: None,
    };

    let store = Arc::new(MockStore::default());
    let r = CronWorker::execute_gated(&executor, &job, &std::env::temp_dir(), store.as_ref())
        .await
        .unwrap();

    assert_eq!(r, CronActionOutcome::Done);
    assert!(store.skips().is_empty());
    assert_eq!(store.started(), vec!["j-gate".to_string()]);
    let calls = executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let CronAction::SendMessage { content, .. } = &calls[0].action else {
        panic!("action type must be preserved");
    };
    assert!(content.starts_with("check inbox"), "got: {content}");
    assert!(content.contains("3-new-papers"), "got: {content}");
    assert!(content.contains("Precheck output"), "got: {content}");
}

#[tokio::test]
async fn no_precheck_passes_through_unmodified() {
    let executor = MockExecutor::default();
    let job = make_job("j-plain");

    let store = Arc::new(MockStore::default());
    let r = CronWorker::execute_gated(&executor, &job, &std::env::temp_dir(), store.as_ref())
        .await
        .unwrap();

    assert_eq!(r, CronActionOutcome::Done);
    assert!(store.skips().is_empty());
    assert_eq!(store.started(), vec!["j-plain".to_string()]);
    let calls = executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].precheck.is_none());
}

// ── 真实 SQLite + 真实 CronScheduler 的端到端闭环 ─────────────────────

async fn real_store() -> Arc<crate::cron::SqliteCronStore> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    Arc::new(crate::cron::SqliteCronStore::new(pool))
}

struct RealShellExecutor;

#[async_trait::async_trait]
impl CronExecutor for RealShellExecutor {
    async fn execute_cron_action(&self, job: &CronJob) -> Result<CronActionOutcome, CronError> {
        let CronAction::Shell {
            command,
            working_dir,
        } = &job.action
        else {
            return Err(CronError::UnsupportedAction("expected shell".into()));
        };
        let out = crate::cron::run_shell_command(
            command,
            working_dir.as_deref(),
            std::path::Path::new("/tmp"),
        )
        .await?;
        Ok(if out.self_complete {
            CronActionOutcome::SelfComplete
        } else {
            CronActionOutcome::Done
        })
    }
}

struct StubExecutor(Result<CronActionOutcome, String>);

#[async_trait::async_trait]
impl CronExecutor for StubExecutor {
    async fn execute_cron_action(&self, _job: &CronJob) -> Result<CronActionOutcome, CronError> {
        self.0.clone().map_err(CronError::ShellFailed)
    }
}

async fn run_worker_once(
    store: &Arc<crate::cron::SqliteCronStore>,
    scheduler: &Arc<CronScheduler>,
    executor: &dyn CronExecutor,
    job: &CronJob,
) {
    let result =
        CronWorker::execute_gated(executor, job, &std::env::temp_dir(), store.as_ref()).await;
    CronWorker::finalize(store.clone(), Some(scheduler.clone()), job, result).await;
}

fn real_scheduler(
    store: &Arc<crate::cron::SqliteCronStore>,
) -> (Arc<CronScheduler>, mpsc::Receiver<CronJob>) {
    let (tx, rx) = mpsc::channel(16);
    let store_dyn: Arc<dyn CronStore> = store.clone();
    (Arc::new(CronScheduler::new(store_dyn, tx)), rx)
}

#[tokio::test]
async fn one_shot_shell_exit1_ends_failed_with_error_and_no_next_run() {
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut job = make_job("one-shot-fail");
    job.max_runs = 1;
    job.action = CronAction::Shell {
        command: "echo boom-stderr >&2; exit 1".into(),
        working_dir: None,
    };
    job.next_run_at = Some(Utc::now() + chrono::Duration::minutes(5));
    store.create(&job).await.unwrap();

    run_worker_once(&store, &scheduler, &RealShellExecutor, &job).await;

    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Failed);
    assert_eq!(after.run_count, 1);
    assert!(
        after.next_run_at.is_none(),
        "failed one-shot clears next_run_at"
    );
    assert!(
        after
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("boom-stderr")),
        "stderr preserved in last_error: {:?}",
        after.last_error
    );
    assert!(after.last_run_at.is_some());
}

#[tokio::test]
async fn unlimited_shell_exit1_stays_active_and_reschedules() {
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut job = make_job("periodic-fail");
    job.max_runs = UNLIMITED_MAX_RUNS;
    job.action = CronAction::Shell {
        command: "exit 1".into(),
        working_dir: None,
    };
    store.create(&job).await.unwrap();

    run_worker_once(&store, &scheduler, &RealShellExecutor, &job).await;

    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Active);
    assert_eq!(after.run_count, 1);
    assert!(after.last_error.is_some());
    assert!(after.next_run_at.is_some_and(|t| t > Utc::now()));
}

#[tokio::test]
async fn one_shot_shell_exit0_and_exit42_complete_cleanly() {
    for cmd in ["exit 0", "exit 42"] {
        let store = real_store().await;
        let (scheduler, _rx) = real_scheduler(&store);
        let mut job = make_job("one-shot-ok");
        job.max_runs = 1;
        job.last_error = Some("stale error from earlier manual trigger".into());
        job.action = CronAction::Shell {
            command: cmd.into(),
            working_dir: None,
        };
        store.create(&job).await.unwrap();

        run_worker_once(&store, &scheduler, &RealShellExecutor, &job).await;

        let after = store.get(&job.id).await.unwrap().unwrap();
        assert_eq!(after.status, CronJobStatus::Completed, "cmd={cmd}");
        assert_eq!(after.run_count, 1);
        assert_eq!(after.last_error, None);
        assert!(after.next_run_at.is_none());
    }
}

#[tokio::test]
async fn one_shot_send_message_enqueue_failure_ends_failed() {
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut job = make_job("msg-enqueue-fail");
    job.max_runs = 1;
    job.action = CronAction::SendMessage {
        session_id: Some("sess-1".into()),
        content: "hi".into(),
        session_template: None,
    };
    store.create(&job).await.unwrap();

    let exec = StubExecutor(Err("InputBus full: channel full".into()));
    run_worker_once(&store, &scheduler, &exec, &job).await;

    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Failed);
    assert_eq!(after.run_count, 1);
    assert!(after.next_run_at.is_none());
    assert!(after
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("InputBus full")));
}

#[tokio::test]
async fn one_shot_send_message_late_failure_receipt_flips_completed_to_failed() {
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut job = make_job("msg-late-receipt");
    job.max_runs = 1;
    job.last_error = Some("stale error".into());
    job.action = CronAction::SendMessage {
        session_id: Some("sess-1".into()),
        content: "hi".into(),
        session_template: None,
    };
    store.create(&job).await.unwrap();

    // 入队成功：run_count=1、旧错清掉、worker 先把任务收为 completed
    run_worker_once(
        &store,
        &scheduler,
        &StubExecutor(Ok(CronActionOutcome::Done)),
        &job,
    )
    .await;
    let mid = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(mid.status, CronJobStatus::Completed);
    assert_eq!(mid.last_error, None);

    // 失败回执晚到 → completed 且跑满次数 → failed
    let outcome = crate::cron::receipt_outcome(&crate::event::StopReason::Failed {
        error: "provider 503".into(),
    });
    let crate::cron::ReceiptOutcome::Error(err) = outcome else {
        panic!("expected Error outcome");
    };
    store.set_last_error(&job.id, Some(err)).await.unwrap();
    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Failed);
    assert!(after
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("provider 503")));
    assert!(after.next_run_at.is_none());
}

#[tokio::test]
async fn precheck_skip_one_shot_completes_with_reason_and_zero_run_count() {
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut job = make_job("one-shot-skip");
    job.max_runs = 1;
    job.precheck = Some("echo no-new-items >&2; exit 3".into());
    store.create(&job).await.unwrap();

    let exec = MockExecutor::default();
    let r = CronWorker::execute_gated(&exec, &job, &std::env::temp_dir(), store.as_ref())
        .await
        .unwrap();
    assert_eq!(r, CronActionOutcome::Skipped);
    CronWorker::finalize(store.clone(), Some(scheduler), &job, Ok(r)).await;

    assert!(
        exec.calls.lock().unwrap().is_empty(),
        "executor not called on skip"
    );
    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Completed);
    assert!(after.next_run_at.is_none());
    assert_eq!(after.run_count, 0);
    assert_eq!(after.last_run_at, None, "skip does not mark started");
    assert_eq!(after.last_error, None);
    assert!(after.last_skipped_at.is_some());
    let reason = after.last_skip_reason.as_deref().unwrap();
    assert!(reason.contains("precheck exited with code 3"), "{reason}");
    assert!(reason.contains("no-new-items"), "{reason}");
}

#[tokio::test]
async fn precheck_skip_periodic_job_reschedules_and_keeps_reason() {
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut job = make_job("periodic-skip");
    job.max_runs = 0;
    job.precheck = Some("exit 1".into());
    job.next_run_at = Some(Utc::now() - chrono::Duration::minutes(1));
    store.create(&job).await.unwrap();

    run_worker_once(&store, &scheduler, &MockExecutor::default(), &job).await;

    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Active);
    assert_eq!(after.run_count, 0);
    assert_eq!(after.last_run_at, None);
    assert_eq!(after.last_error, None);
    assert!(after.last_skip_reason.is_some());
    assert!(after.next_run_at.is_some_and(|t| t > Utc::now()));
}

/// 在 `execute_cron_action` 内（`mark_started` 之后、worker `finalize` 记账之前）模拟
/// 异步失败回执抢先落库：还原「回执先到、入队记账后到」的竞态。
struct EarlyReceiptExecutor {
    store: Arc<crate::cron::SqliteCronStore>,
}

#[async_trait::async_trait]
impl CronExecutor for EarlyReceiptExecutor {
    async fn execute_cron_action(&self, job: &CronJob) -> Result<CronActionOutcome, CronError> {
        self.store
            .set_last_error(&job.id, Some("provider 429 early receipt".to_string()))
            .await
            .unwrap();
        Ok(CronActionOutcome::Done)
    }
}

#[tokio::test]
async fn one_shot_send_message_early_failure_receipt_survives_enqueue_and_finalize() {
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut job = make_job("msg-early-receipt");
    job.max_runs = 1;
    job.last_error = Some("stale error from prior run".into());
    job.action = CronAction::SendMessage {
        session_id: Some("sess-1".into()),
        content: "hi".into(),
        session_template: None,
    };
    store.create(&job).await.unwrap();

    run_worker_once(
        &store,
        &scheduler,
        &EarlyReceiptExecutor {
            store: store.clone(),
        },
        &job,
    )
    .await;

    let after = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(after.status, CronJobStatus::Failed);
    assert_eq!(after.run_count, 1);
    assert!(after.next_run_at.is_none());
    assert!(
        after
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("provider 429 early receipt")),
        "early receipt error must not be wiped by enqueue accounting: {:?}",
        after.last_error
    );
}

#[tokio::test]
async fn self_complete_exit42_clears_running_and_resume_fires_again() {
    let store = real_store().await;
    let (scheduler, mut rx) = real_scheduler(&store);
    let mut job = make_job("exit42-resume");
    job.max_runs = 1;
    job.action = CronAction::Shell {
        command: "exit 42".into(),
        working_dir: None,
    };
    job.next_run_at = Some(Utc::now() - chrono::Duration::seconds(1));
    store.create(&job).await.unwrap();

    run_worker_once(&store, &scheduler, &RealShellExecutor, &job).await;
    let done = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(done.status, CronJobStatus::Completed);
    assert_eq!(done.run_count, 1);

    // resume：恢复 active 后重置 run_count 并清错；置为已到期后走 load_jobs(false) + fire_due_jobs
    // （running 若未清会被 fire_due_jobs 当 stale 吞掉，rx 收不到）。不用墙钟 sleep 避免跨秒停顿。
    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                status: Some(CronJobStatus::Active),
                schedule: Some("0 9 * * *".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let resumed = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(resumed.status, CronJobStatus::Active);
    assert_eq!(resumed.run_count, 0);
    assert_eq!(resumed.last_error, None);

    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                next_run_at: Some(Utc::now() - chrono::Duration::seconds(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    scheduler.load_jobs(false).await.unwrap();

    scheduler.fire_due_jobs().await.unwrap();
    let fired = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("resumed exit-42 job dispatched after self-complete")
        .expect("task channel open");
    assert_eq!(fired.id, job.id);
}

#[tokio::test]
async fn precheck_skip_one_shot_respects_concurrent_pause_or_max_runs_change() {
    // A: 跳过收尾前已被并发 Paused → 不覆盖成 Completed
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut j_a = make_job("skip-pause");
    j_a.max_runs = 1;
    j_a.precheck = Some("exit 1".into());
    store.create(&j_a).await.unwrap();
    let stale_snap_a = store.get(&j_a.id).await.unwrap().unwrap();

    store
        .update(
            &j_a.id,
            &UpdateCronJobInput {
                status: Some(CronJobStatus::Paused),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    CronWorker::finalize(
        store.clone(),
        Some(scheduler),
        &stale_snap_a,
        Ok(CronActionOutcome::Skipped),
    )
    .await;
    let after_a = store.get(&j_a.id).await.unwrap().unwrap();
    assert_eq!(
        after_a.status,
        CronJobStatus::Paused,
        "concurrent Paused preserved"
    );

    // B: 跳过收尾前 max_runs 被改为 0（仍 active）→ 不标 Completed，按周期班重排
    let store = real_store().await;
    let (scheduler, _rx) = real_scheduler(&store);
    let mut j_b = make_job("skip-max0");
    j_b.max_runs = 1;
    j_b.precheck = Some("exit 1".into());
    store.create(&j_b).await.unwrap();
    let stale_snap_b = store.get(&j_b.id).await.unwrap().unwrap();

    store
        .update(
            &j_b.id,
            &UpdateCronJobInput {
                max_runs: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    CronWorker::finalize(
        store.clone(),
        Some(scheduler),
        &stale_snap_b,
        Ok(CronActionOutcome::Skipped),
    )
    .await;
    let after_b = store.get(&j_b.id).await.unwrap().unwrap();
    assert_eq!(
        after_b.status,
        CronJobStatus::Active,
        "max_runs=0 row stays active"
    );
    assert_eq!(after_b.max_runs, 0);
    assert!(after_b.next_run_at.is_some_and(|t| t > Utc::now()));
}

#[tokio::test]
async fn mark_started_failure_blocks_action_execution() {
    let executor = MockExecutor::default();
    let job = make_job("mark-fail");
    let store = Arc::new(MockStore::default());
    store.create(&job).await.unwrap();
    store.fail_mark_started.store(true, Ordering::SeqCst);

    let err = CronWorker::execute_gated(&executor, &job, &std::env::temp_dir(), store.as_ref())
        .await
        .expect_err("mark_started failure must fail closed");
    assert!(err.to_string().contains("mark_started"), "{err}");
    assert!(
        executor.calls.lock().unwrap().is_empty(),
        "action must not run"
    );
    assert!(store.records().is_empty());
}

#[tokio::test]
async fn finalize_accounting_write_failure_abandons_without_requeue_and_clears_running() {
    for kind in ["shell", "send_message", "skip_one_shot"] {
        let store = Arc::new(MockStore::default());
        let mut job = make_job("abandon-me");
        job.next_run_at = Some(Utc::now() - chrono::Duration::seconds(5));
        match kind {
            "send_message" => {
                job.action = CronAction::SendMessage {
                    session_id: Some("sess-1".into()),
                    content: "hi".into(),
                    session_template: None,
                };
            }
            "skip_one_shot" => {
                job.max_runs = 1;
            }
            _ => {}
        }
        store.create(&job).await.unwrap();

        let (tx, mut rx) = mpsc::channel(8);
        let store_dyn: Arc<dyn CronStore> = store.clone();
        let scheduler = Arc::new(CronScheduler::new(store_dyn, tx));
        scheduler.load_jobs(false).await.unwrap();
        scheduler.fire_due_jobs().await.unwrap();
        let dispatched = rx.try_recv().expect("job dispatched to worker");

        let result = if kind == "skip_one_shot" {
            store.fail_complete_skipped.store(true, Ordering::SeqCst);
            Ok(CronActionOutcome::Skipped)
        } else if kind == "send_message" {
            store.fail_record_enqueue.store(true, Ordering::SeqCst);
            Ok(CronActionOutcome::Done)
        } else {
            store.fail_record_execution.store(true, Ordering::SeqCst);
            Ok(CronActionOutcome::Done)
        };
        CronWorker::finalize(store.clone(), Some(scheduler.clone()), &job, result).await;

        assert!(
            store.updates().iter().all(|u| u.next_run_at.is_none()),
            "[{kind}] write failure must not run job_finished next_run_at update"
        );
        let mid = store.get(&job.id).await.unwrap().unwrap();
        assert_eq!(
            mid.status,
            CronJobStatus::Active,
            "[{kind}] DB status untouched"
        );
        assert_eq!(mid.run_count, 0, "[{kind}] run_count not incremented");

        // running 必须已清：DB 的 next_run_at 仍是原过期值，重新 load 入队后能再次派发
        scheduler.load_jobs(false).await.unwrap();
        scheduler.fire_due_jobs().await.unwrap();
        let redispatched = rx.try_recv().unwrap_or_else(|e| {
            panic!("[{kind}] not redispatched after abandon (requeued to future or running leaked): {e}")
        });
        assert_eq!(redispatched.id, dispatched.id);
    }
}

/// 包装真实 `SQLite` store：注入 `mark_started` 失败（及可选记账写失败），其余方法透传真实库。
struct FailStartStore {
    inner: Arc<crate::cron::SqliteCronStore>,
    fail_accounting: AtomicBool,
}

#[async_trait::async_trait]
impl CronStore for FailStartStore {
    async fn create(&self, job: &CronJob) -> Result<(), CronError> {
        self.inner.create(job).await
    }
    async fn get(&self, id: &CronJobId) -> Result<Option<CronJob>, CronError> {
        self.inner.get(id).await
    }
    async fn get_by_name(&self, name: &str) -> Result<Option<CronJob>, CronError> {
        self.inner.get_by_name(name).await
    }
    async fn list(
        &self,
        status: Option<CronJobStatus>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<CronJob>, CronError> {
        self.inner.list(status, limit, offset).await
    }
    async fn update(&self, id: &CronJobId, input: &UpdateCronJobInput) -> Result<bool, CronError> {
        self.inner.update(id, input).await
    }
    async fn delete(&self, id: &CronJobId) -> Result<bool, CronError> {
        self.inner.delete(id).await
    }
    async fn list_by_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<CronJob>, CronError> {
        self.inner.list_by_prefix(prefix, limit).await
    }
    async fn list_active(&self) -> Result<Vec<CronJob>, CronError> {
        self.inner.list_active().await
    }
    async fn record_execution(
        &self,
        id: &CronJobId,
        error: Option<String>,
    ) -> Result<(), CronError> {
        if self.fail_accounting.load(Ordering::SeqCst) {
            return Err(CronError::Storage("injected accounting failure".into()));
        }
        self.inner.record_execution(id, error).await
    }
    async fn set_last_error(&self, id: &CronJobId, error: Option<String>) -> Result<(), CronError> {
        self.inner.set_last_error(id, error).await
    }
    async fn record_skip(&self, id: &CronJobId, reason: &str) -> Result<(), CronError> {
        self.inner.record_skip(id, reason).await
    }
    async fn complete_job(&self, id: &CronJobId) -> Result<(), CronError> {
        self.inner.complete_job(id).await
    }
    async fn fail_job(&self, id: &CronJobId, reason: &str) -> Result<(), CronError> {
        self.inner.fail_job(id, reason).await
    }
    async fn mark_started(&self, _id: &CronJobId) -> Result<(), CronError> {
        Err(CronError::Storage("injected mark_started failure".into()))
    }
    async fn record_enqueue(&self, id: &CronJobId, error: Option<String>) -> Result<(), CronError> {
        if self.fail_accounting.load(Ordering::SeqCst) {
            return Err(CronError::Storage("injected accounting failure".into()));
        }
        self.inner.record_enqueue(id, error).await
    }
    async fn complete_skipped_one_shot(&self, id: &CronJobId) -> Result<bool, CronError> {
        self.inner.complete_skipped_one_shot(id).await
    }
}

#[tokio::test]
async fn mark_started_failure_full_worker_path_records_failure_without_running_action() {
    for (kind, max_runs, fail_accounting) in [
        ("shell", 1_u32, false),
        ("shell", 0_u32, false),
        ("send_message", 1_u32, false),
        ("shell", 1_u32, true),
        ("send_message", 1_u32, true),
    ] {
        let inner = real_store().await;
        let store = Arc::new(FailStartStore {
            inner: inner.clone(),
            fail_accounting: AtomicBool::new(fail_accounting),
        });
        let mut job = make_job(&format!("mark-fail-{kind}-{max_runs}-{fail_accounting}"));
        job.name = job.id.0.to_string();
        job.max_runs = max_runs;
        job.next_run_at = Some(Utc::now() - chrono::Duration::seconds(1));
        if kind == "send_message" {
            job.action = CronAction::SendMessage {
                session_id: Some("sess-1".into()),
                content: "hi".into(),
                session_template: None,
            };
        }
        store.create(&job).await.unwrap();

        let (tx, mut rx) = mpsc::channel(8);
        let store_dyn: Arc<dyn CronStore> = store.clone();
        let scheduler = Arc::new(CronScheduler::new(store_dyn.clone(), tx));
        scheduler.load_jobs(false).await.unwrap();
        scheduler.fire_due_jobs().await.unwrap();
        let dispatched = rx.try_recv().expect("job dispatched to worker");

        let exec = MockExecutor::default();
        let result = CronWorker::execute_gated(
            &exec,
            &dispatched,
            &std::env::temp_dir(),
            store_dyn.as_ref(),
        )
        .await;
        assert!(result.is_err(), "mark_started failure returns Err");
        CronWorker::finalize(
            store_dyn.clone(),
            Some(scheduler.clone()),
            &dispatched,
            result,
        )
        .await;

        assert!(
            exec.calls.lock().unwrap().is_empty(),
            "[{kind}] action must never execute when mark_started fails"
        );
        let after = store.get(&job.id).await.unwrap().unwrap();
        if fail_accounting {
            // 记账也失败：abandon 不改 DB、不计次、不重排；running 已清（重新 load 可再派发）
            assert_eq!(after.status, CronJobStatus::Active);
            assert_eq!(after.run_count, 0);
            assert_eq!(after.last_error, None);
            scheduler.load_jobs(false).await.unwrap();
            scheduler.fire_due_jobs().await.unwrap();
            let again = rx.try_recv().expect("running cleared by abandon_job");
            assert_eq!(again.id, job.id);
        } else if max_runs == 1 {
            assert_eq!(
                after.status,
                CronJobStatus::Failed,
                "[{kind}] one-shot ends failed"
            );
            assert_eq!(after.run_count, 1);
            assert!(after.next_run_at.is_none());
            assert!(after
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("mark_started")));
        } else {
            assert_eq!(
                after.status,
                CronJobStatus::Active,
                "unlimited stays active"
            );
            assert_eq!(after.run_count, 1);
            assert!(after.next_run_at.is_some_and(|t| t > Utc::now()));
            assert!(after
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("mark_started")));
        }
    }
}
