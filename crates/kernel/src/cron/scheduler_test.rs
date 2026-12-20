use super::*;

use crate::cron::store::CronStore;
use crate::cron::types::{
    CronAction, CronJob, CronJobId, CronJobStatus, UpdateCronJobInput, NEVER_EXPIRES,
    UNLIMITED_MAX_RUNS,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Mutex;

struct MockStore {
    jobs: Mutex<HashMap<String, CronJob>>,
    updates: Mutex<Vec<(String, UpdateCronJobInput)>>,
    completions: Mutex<Vec<String>>,
    failures: Mutex<Vec<(String, String)>>,
    set_last_error_calls: Mutex<usize>,
}

impl MockStore {
    fn new(jobs: HashMap<String, CronJob>) -> Self {
        Self {
            jobs: Mutex::new(jobs),
            updates: Mutex::new(Vec::new()),
            completions: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            set_last_error_calls: Mutex::new(0),
        }
    }

    fn updates(&self) -> Vec<(String, UpdateCronJobInput)> {
        self.updates.lock().unwrap().clone()
    }

    fn completions(&self) -> Vec<String> {
        self.completions.lock().unwrap().clone()
    }

    fn failures(&self) -> Vec<(String, String)> {
        self.failures.lock().unwrap().clone()
    }
}

#[async_trait]
impl CronStore for MockStore {
    async fn list_by_prefix(
        &self,
        _prefix: &str,
        _limit: usize,
    ) -> Result<Vec<crate::cron::CronJob>, crate::cron::CronError> {
        Ok(Vec::new())
    }
    async fn create(&self, _job: &CronJob) -> Result<(), CronError> {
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
        self.updates
            .lock()
            .unwrap()
            .push((id.0.to_string(), input.clone()));
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(job) = jobs.get_mut(id.0.as_str()) {
            if let Some(name) = &input.name {
                job.name.clone_from(name);
            }
            if let Some(schedule) = &input.schedule {
                job.schedule.clone_from(schedule);
            }
            if let Some(action) = &input.action {
                job.action = action.clone();
            }
            if let Some(status) = input.status {
                job.status = status;
            }
            if let Some(max_runs) = input.max_runs {
                job.max_runs = max_runs;
            }
            if let Some(expires_at) = input.expires_at {
                job.expires_at = expires_at;
            }
            if input.clear_next_run_at {
                job.next_run_at = None;
            } else if let Some(next_run) = input.next_run_at {
                job.next_run_at = Some(next_run);
            }
        }
        Ok(true)
    }

    async fn delete(&self, _id: &CronJobId) -> Result<bool, CronError> {
        Ok(true)
    }

    async fn list_active(&self) -> Result<Vec<CronJob>, CronError> {
        Ok(self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|j| matches!(j.status, CronJobStatus::Active))
            .cloned()
            .collect())
    }

    async fn record_execution(
        &self,
        _id: &CronJobId,
        _error: Option<String>,
    ) -> Result<(), CronError> {
        Ok(())
    }

    async fn set_last_error(&self, id: &CronJobId, error: Option<String>) -> Result<(), CronError> {
        *self.set_last_error_calls.lock().unwrap() += 1;
        if let Some(job) = self.jobs.lock().unwrap().get_mut(&id.0.to_string()) {
            job.last_error = error;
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

    async fn fail_job(&self, id: &CronJobId, reason: &str) -> Result<(), CronError> {
        self.failures
            .lock()
            .unwrap()
            .push((id.0.to_string(), reason.to_string()));
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.status = CronJobStatus::Failed;
            job.last_error = Some(reason.to_string());
            job.next_run_at = None;
        }
        Ok(())
    }

    async fn mark_started(&self, id: &CronJobId) -> Result<(), CronError> {
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            job.last_run_at = Some(Utc::now());
            job.last_error = None;
        }
        Ok(())
    }

    async fn record_enqueue(&self, id: &CronJobId, error: Option<String>) -> Result<(), CronError> {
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
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id.0.as_str()) {
            if job.status == CronJobStatus::Active && job.max_runs == 1 {
                job.status = CronJobStatus::Completed;
                job.next_run_at = None;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn record_skip(&self, _id: &CronJobId, _reason: &str) -> Result<(), CronError> {
        Ok(())
    }
}

fn make_job(
    id: &str,
    schedule: &str,
    next_run: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    max_runs: Option<u32>,
    run_count: u32,
) -> CronJob {
    CronJob {
        last_skipped_at: None,
        last_skip_reason: None,
        id: CronJobId::from(id.to_string()),
        name: "test".to_string(),
        schedule: schedule.to_string(),
        action: CronAction::Shell {
            command: "echo hi".to_string(),
            working_dir: None,
        },
        status: CronJobStatus::Active,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        next_run_at: next_run,
        last_run_at: None,
        run_count,
        max_runs: max_runs.unwrap_or(UNLIMITED_MAX_RUNS),
        last_error: None,
        expires_at: expires_at.unwrap_or(NEVER_EXPIRES),
        precheck: None,
    }
}

#[tokio::test]
async fn test_fire_due_jobs_triggers_expired() {
    let (tx, mut rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let job = make_job("j1", "0 0 9 * * *", Some(past), None, None, 0);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store, tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
    }

    scheduler.fire_due_jobs().await.unwrap();

    let received = rx.try_recv().unwrap();
    assert_eq!(received.id.0, "j1");

    let running = scheduler.running.read().await;
    assert!(running.contains(&job.id));

    let q = scheduler.queue.read().await;
    assert!(q.is_empty());
}

#[tokio::test]
async fn test_fire_due_jobs_skips_future() {
    let (tx, mut rx) = mpsc::channel(10);
    let future = Utc::now() + chrono::Duration::seconds(3600);
    let job = make_job("j1", "0 0 9 * * *", Some(future), None, None, 0);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store, tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(future).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
    }

    scheduler.fire_due_jobs().await.unwrap();

    assert!(rx.try_recv().is_err());

    let q = scheduler.queue.read().await;
    assert_eq!(q.len(), 1);
}

#[tokio::test]
async fn test_fire_due_jobs_skips_running() {
    let (tx, mut rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let job = make_job("j1", "0 0 9 * * *", Some(past), None, None, 0);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store, tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
        let mut r = scheduler.running.write().await;
        r.insert(job.id.clone());
    }

    scheduler.fire_due_jobs().await.unwrap();

    assert!(rx.try_recv().is_err());

    // 执行中的 job 的过期 entry 会被丢弃（避免调度循环空转），
    // 执行结束后由 job_finished 重新入队
    let q = scheduler.queue.read().await;
    assert!(q.is_empty());
}

#[tokio::test]
async fn test_fire_due_jobs_completes_expired_job() {
    let (tx, mut rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let expired = Utc::now() - chrono::Duration::seconds(30);
    let job = make_job("j1", "0 0 9 * * *", Some(past), Some(expired), None, 0);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store.clone(), tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
    }

    scheduler.fire_due_jobs().await.unwrap();

    assert!(rx.try_recv().is_err());

    let q = scheduler.queue.read().await;
    assert!(q.is_empty());

    let completions = store.completions();
    assert_eq!(completions, vec!["j1".to_string()]);
    assert!(store.updates().is_empty());
    let stored = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(stored.status, CronJobStatus::Completed);
    assert!(stored.next_run_at.is_none());
}

#[tokio::test]
async fn test_fire_due_jobs_completes_max_runs() {
    let (tx, mut rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let job = make_job("j1", "0 0 9 * * *", Some(past), None, Some(5), 5);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store.clone(), tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
    }

    scheduler.fire_due_jobs().await.unwrap();

    assert!(rx.try_recv().is_err());

    let q = scheduler.queue.read().await;
    assert!(q.is_empty());

    let completions = store.completions();
    assert_eq!(completions, vec!["j1".to_string()]);
    assert!(store.updates().is_empty());
    let stored = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(stored.status, CronJobStatus::Completed);
    assert!(stored.next_run_at.is_none());
}

#[tokio::test]
async fn test_fire_due_jobs_zero_sentinels_never_complete() {
    // max_runs = 0 (unlimited) and expires_at = zero timestamp (never): even
    // with run_count far beyond any limit and the sentinel date long past,
    // the job must still fire, never complete.
    let (tx, mut rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let job = make_job(
        "j1",
        "0 0 9 * * *",
        Some(past),
        Some(NEVER_EXPIRES),
        Some(UNLIMITED_MAX_RUNS),
        999,
    );

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store.clone(), tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
    }

    scheduler.fire_due_jobs().await.unwrap();

    // Fired, not completed.
    let received = rx.try_recv().unwrap();
    assert_eq!(received.id.0, "j1");
    assert!(
        store.completions().is_empty(),
        "sentinel-limited job must never be completed"
    );
}

#[tokio::test]
async fn test_remove_job_single_timestamp() {
    let (tx, _rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let job = make_job("j1", "0 0 9 * * *", Some(past), None, None, 0);

    let store = Arc::new(MockStore::new(HashMap::new()));
    let scheduler = Arc::new(CronScheduler::new(store, tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
    }

    scheduler.remove_job(&job.id).await;

    let q = scheduler.queue.read().await;
    assert!(q.is_empty());
}

#[tokio::test]
async fn test_remove_job_shared_timestamp() {
    let (tx, _rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let job1 = make_job("j1", "0 0 9 * * *", Some(past), None, None, 0);
    let job2 = make_job("j2", "0 0 9 * * *", Some(past), None, None, 0);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job1.clone());
    jobs.insert("j2".to_string(), job2.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store, tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job1.id.clone());
        q.entry(past).or_default().push(job2.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job1.id.clone(), job1.clone());
        j.insert(job2.id.clone(), job2.clone());
    }

    scheduler.remove_job(&job1.id).await;

    let q = scheduler.queue.read().await;
    assert_eq!(q.len(), 1);
    let ids = q.get(&past).unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0].0, "j2");
}

#[tokio::test]
async fn test_job_finished_requeues() {
    let (tx, _rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let job = make_job("j1", "0 0 9 * * *", Some(past), None, None, 0);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store.clone(), tx));

    {
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
        let mut r = scheduler.running.write().await;
        r.insert(job.id.clone());
    }

    scheduler.job_finished(&job.id).await;

    let running = scheduler.running.read().await;
    assert!(!running.contains(&job.id));

    let q = scheduler.queue.read().await;
    assert_eq!(q.len(), 1);
    // next_run 应该是明天 9:00，在 future
    let (next_run, ids) = q.first_key_value().unwrap();
    assert!(*next_run > Utc::now());
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0].0, "j1");

    let updates = store.updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, "j1");
    assert!(updates[0].1.next_run_at.is_some());
}

#[tokio::test]
async fn test_stale_removal_preserves_concurrent_requeue() {
    let (tx, mut rx) = mpsc::channel(10);
    let past = Utc::now() - chrono::Duration::seconds(60);
    let future = Utc::now() + chrono::Duration::seconds(60);
    let job = make_job("j1", "0 0 9 * * *", Some(future), None, None, 0);

    let mut jobs = HashMap::new();
    jobs.insert("j1".to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let scheduler = Arc::new(CronScheduler::new(store, tx));

    // The job is running; a stale due entry exists (reload re-queued it),
    // and job_finished has already pushed a fresh entry at a later time.
    {
        let mut running = scheduler.running.write().await;
        running.insert(job.id.clone());
        let mut q = scheduler.queue.write().await;
        q.entry(past).or_default().push(job.id.clone());
        q.entry(future).or_default().push(job.id.clone());
        let mut j = scheduler.jobs.write().await;
        j.insert(job.id.clone(), job.clone());
    }

    scheduler.fire_due_jobs().await.unwrap();

    // The stale entry is dropped, but the fresh requeue at the different
    // timestamp survives the scoped removal; nothing fired.
    let q = scheduler.queue.read().await;
    assert!(q.get(&past).is_none(), "stale entry removed");
    assert_eq!(
        q.get(&future).map(|ids| ids.len()),
        Some(1),
        "fresh requeue preserved"
    );
    assert!(rx.try_recv().is_err(), "nothing fired");
}

#[tokio::test]
async fn job_finished_wakes_scheduler_loop() {
    // Regression: a requeued job must wake the run loop. Without the notify,
    // the loop parks on an empty queue (sleep branch disabled) and recurring
    // jobs stall after their first fire until an unrelated reload.
    let job = make_job("j1", "0 0 9 * * *", None, None, None, 0);
    let mut jobs = HashMap::new();
    jobs.insert(job.id.0.to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let (tx, _rx) = mpsc::channel(1);
    let scheduler = CronScheduler::new(store, tx);

    scheduler.job_finished(&job.id).await;

    tokio::time::timeout(
        std::time::Duration::from_millis(50),
        scheduler.queue_wake.notified(),
    )
    .await
    .expect("job_finished must wake the scheduler loop");
}

#[tokio::test]
async fn load_jobs_one_shot_misfire_grace_runs_late_and_beyond_marks_failed() {
    let now = Utc::now();

    // 1) 迟到 5 分钟（< 15 分钟宽限）：入队立即补跑，状态仍 active，不清 next_run_at
    let late_ok_at = now - chrono::Duration::minutes(5);
    let j_late = make_job("late-ok", "0 9 2 9 *", Some(late_ok_at), None, Some(1), 0);

    // 2) 迟到 2 小时（> 15 分钟宽限）：不推到次年，标 failed 并写明原因、清空 next_run_at
    let late_bad_at = now - chrono::Duration::hours(2);
    let mut j_miss = make_job("missed", "18 9 2 9 *", Some(late_bad_at), None, Some(1), 0);
    j_miss.name = "missed".to_string();

    // 3) 周期任务迟到 2 小时：照旧推进到下一个未来时点
    let mut j_periodic = make_job("periodic", "0 * * * *", Some(late_bad_at), None, None, 0);
    j_periodic.name = "periodic".to_string();

    let mut jobs = HashMap::new();
    for j in [&j_late, &j_miss, &j_periodic] {
        jobs.insert(j.id.0.to_string(), j.clone());
    }
    let store = Arc::new(MockStore::new(jobs));
    let (tx, _rx) = mpsc::channel(10);
    let scheduler = CronScheduler::new(store.clone(), tx);

    scheduler.load_jobs(true).await.unwrap();

    let queue = scheduler.queue.read().await;
    let cached_ids: Vec<String> = queue
        .values()
        .flat_map(|v| v.iter().map(|id| id.0.to_string()))
        .collect();
    assert!(
        cached_ids.contains(&j_late.id.0.to_string()),
        "grace-window one-shot queued for late run"
    );
    assert!(
        cached_ids.contains(&j_periodic.id.0.to_string()),
        "periodic job rescheduled"
    );
    assert!(
        !cached_ids.contains(&j_miss.id.0.to_string()),
        "stale one-shot must NOT be queued"
    );
    drop(queue);

    let stored_miss = store.get(&j_miss.id).await.unwrap().unwrap();
    assert_eq!(stored_miss.status, CronJobStatus::Failed);
    assert!(
        stored_miss.next_run_at.is_none(),
        "failed misfire clears next_run_at"
    );
    let expected_prefix = format!(
        "missed one-shot schedule at {} by ",
        late_bad_at.to_rfc3339()
    );
    let reason = stored_miss.last_error.as_deref().unwrap();
    let secs_str = reason
        .strip_prefix(&expected_prefix)
        .and_then(|rest| rest.strip_suffix("s while daemon was down; left unrun"))
        .expect("exact misfire reason format without next occurrence");
    let late_secs: i64 = secs_str.parse().unwrap();
    assert!((7200..=7205).contains(&late_secs), "late_secs={late_secs}");
    // 单条 fail_job SQL 落库：不走 update(status=Failed)，也不另调 set_last_error
    assert_eq!(store.failures().len(), 1);
    assert_eq!(store.failures()[0].0, j_miss.id.0.as_str());
    assert_eq!(*store.set_last_error_calls.lock().unwrap(), 0);
    assert!(store
        .updates()
        .iter()
        .all(|(_, u)| u.status != Some(CronJobStatus::Failed)));
    assert!(store.completions().is_empty());

    let stored_periodic = store.get(&j_periodic.id).await.unwrap().unwrap();
    assert_eq!(stored_periodic.status, CronJobStatus::Active);
    assert!(stored_periodic.next_run_at.is_some_and(|t| t > Utc::now()));
}

#[tokio::test]
async fn complete_job_clears_next_run_at_in_store() {
    let next = Utc::now() + chrono::Duration::days(300);
    let job = make_job("done", "18 9 2 9 *", Some(next), None, Some(1), 1);
    let mut jobs = HashMap::new();
    jobs.insert(job.id.0.to_string(), job.clone());
    let store = Arc::new(MockStore::new(jobs));
    let (tx, _rx) = mpsc::channel(10);
    let scheduler = CronScheduler::new(store.clone(), tx);

    scheduler.complete_job(&job.id).await;
    assert_eq!(store.completions(), vec!["done".to_string()]);
    assert!(store.updates().is_empty());
    let stored = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(stored.status, CronJobStatus::Completed);
    assert!(stored.next_run_at.is_none());
}

#[tokio::test]
async fn load_jobs_runtime_reload_does_not_mark_overdue_one_shot_failed() {
    let now = Utc::now();
    let late_at = now - chrono::Duration::minutes(20);
    let mut j_overdue = make_job("overdue", "0 9 2 9 *", Some(late_at), None, Some(1), 0);
    j_overdue.name = "overdue".to_string();
    // 已开跑但在跑的逾期一次性班（合盖休眠等场景）
    let mut j_started = make_job(
        "started",
        "0 10 2 9 *",
        Some(now - chrono::Duration::minutes(30)),
        None,
        Some(1),
        0,
    );
    j_started.name = "started".to_string();
    j_started.last_run_at = Some(now - chrono::Duration::minutes(29));

    let mut jobs = HashMap::new();
    jobs.insert(j_overdue.id.0.to_string(), j_overdue.clone());
    jobs.insert(j_started.id.0.to_string(), j_started.clone());
    let store = Arc::new(MockStore::new(jobs));
    let (tx, mut rx) = mpsc::channel(10);
    let scheduler = CronScheduler::new(store.clone(), tx);

    // 模拟 j_started 正在本进程 worker 中执行
    scheduler.running.write().await.insert(j_started.id.clone());

    scheduler.load_jobs(false).await.unwrap();

    assert!(
        store.failures().is_empty(),
        "runtime reload must not fail jobs"
    );
    assert!(store.completions().is_empty());
    assert_eq!(*store.set_last_error_calls.lock().unwrap(), 0);

    let stored = store.get(&j_overdue.id).await.unwrap().unwrap();
    assert_eq!(stored.status, CronJobStatus::Active);
    assert_eq!(stored.last_error, None);
    assert_eq!(
        stored.next_run_at,
        Some(late_at),
        "runtime reload must not push overdue one-shot to next cycle"
    );

    let started_stored = store.get(&j_started.id).await.unwrap().unwrap();
    assert_eq!(started_stored.status, CronJobStatus::Active);
    assert_eq!(started_stored.last_error, None);

    // 逾期班按到期入队交 fire_due_jobs：未在跑的发出，在跑的当 stale 丢弃不重复发
    scheduler.fire_due_jobs().await.unwrap();
    let fired = rx.try_recv().expect("overdue unstarted job dispatched");
    assert_eq!(fired.id, j_overdue.id);
    assert!(
        rx.try_recv().is_err(),
        "already running job not re-dispatched"
    );
}

#[tokio::test]
async fn load_jobs_startup_one_shot_misfire_branch_order() {
    let now = Utc::now();

    // 未开跑且迟到 5 分钟：宽限内补跑
    let grace_at = now - chrono::Duration::minutes(5);
    let j_grace = make_job("grace", "0 9 2 9 *", Some(grace_at), None, Some(1), 0);

    // 上一轮 last_run_at 早于本次 missed_at：视为本次未开跑，仍享宽限
    let mut j_prev_run = make_job("prev-run", "0 9 3 9 *", Some(grace_at), None, Some(1), 0);
    j_prev_run.last_run_at = Some(grace_at - chrono::Duration::hours(25));

    // 未开跑且迟到 20 分钟：单条 fail_job 标 failed
    let stale_at = now - chrono::Duration::minutes(20);
    let j_stale = make_job("stale", "0 9 4 9 *", Some(stale_at), None, Some(1), 0);

    // 已开跑（started_at >= missed_at）且在 15 分钟宽限内：先判已开跑，不补跑，标 interrupted
    let interrupted_at = now - chrono::Duration::minutes(5);
    let mut j_interrupted = make_job(
        "interrupted",
        "0 9 5 9 *",
        Some(interrupted_at),
        None,
        Some(1),
        0,
    );
    j_interrupted.last_run_at = Some(interrupted_at + chrono::Duration::seconds(20));

    // 已记账跑满但未来得及 complete_job：直接 complete_job 收敛，不重跑也不写错过原因
    let counted_at = now - chrono::Duration::minutes(30);
    let mut j_counted_ok = make_job(
        "counted-ok",
        "0 9 6 9 *",
        Some(counted_at),
        None,
        Some(1),
        1,
    );
    j_counted_ok.last_run_at = Some(counted_at + chrono::Duration::seconds(5));

    let mut j_counted_err = make_job(
        "counted-err",
        "0 9 7 9 *",
        Some(counted_at),
        None,
        Some(1),
        1,
    );
    j_counted_err.last_run_at = Some(counted_at + chrono::Duration::seconds(5));
    j_counted_err.last_error = Some("Shell command failed: exit 1".into());

    let mut jobs = HashMap::new();
    for j in [
        &j_grace,
        &j_prev_run,
        &j_stale,
        &j_interrupted,
        &j_counted_ok,
        &j_counted_err,
    ] {
        jobs.insert(j.id.0.to_string(), j.clone());
    }
    let store = Arc::new(MockStore::new(jobs));
    let (tx, _rx) = mpsc::channel(10);
    let scheduler = CronScheduler::new(store.clone(), tx);

    scheduler.load_jobs(true).await.unwrap();

    let queued_ids: Vec<String> = scheduler
        .queue
        .read()
        .await
        .values()
        .flat_map(|ids| ids.iter().map(|id| id.0.to_string()))
        .collect();
    assert!(queued_ids.contains(&"grace".to_string()));
    assert!(queued_ids.contains(&"prev-run".to_string()));
    assert_eq!(queued_ids.len(), 2, "only never-started grace jobs queued");

    assert_eq!(
        store.get(&j_grace.id).await.unwrap().unwrap().status,
        CronJobStatus::Active
    );
    assert_eq!(
        store.get(&j_prev_run.id).await.unwrap().unwrap().status,
        CronJobStatus::Active
    );

    // 未开跑超窗：文案精确，单条 fail_job（无 update status、无 set_last_error）
    let stale = store.get(&j_stale.id).await.unwrap().unwrap();
    assert_eq!(stale.status, CronJobStatus::Failed);
    assert!(stale.next_run_at.is_none());
    let stale_reason = stale.last_error.as_deref().unwrap();
    assert!(stale_reason.starts_with(&format!(
        "missed one-shot schedule at {} by ",
        stale_at.to_rfc3339()
    )));
    assert!(stale_reason.ends_with("s while daemon was down; left unrun"));
    assert!(!stale_reason.contains("next occurrence"));

    // 已开跑被打断：优先于宽限判定，标 failed 且写明 interrupted、不补跑
    let interrupted = store.get(&j_interrupted.id).await.unwrap().unwrap();
    assert_eq!(interrupted.status, CronJobStatus::Failed);
    assert!(interrupted.next_run_at.is_none());
    let ireason = interrupted.last_error.as_deref().unwrap();
    assert!(
        ireason.contains("was interrupted by daemon shutdown; not re-run"),
        "{ireason}"
    );
    assert!(ireason.contains(&interrupted.last_run_at.unwrap().to_rfc3339()));

    let failures = store.failures();
    assert_eq!(failures.len(), 2, "only stale and interrupted use fail_job");
    assert_eq!(*store.set_last_error_calls.lock().unwrap(), 0);
    assert!(store.updates().iter().all(|(_, u)| u.status.is_none()));

    // 已记账跑满：complete_job 收敛（last_error 空→completed，非空→failed 且保留原错）
    let counted_ok = store.get(&j_counted_ok.id).await.unwrap().unwrap();
    assert_eq!(counted_ok.status, CronJobStatus::Completed);
    assert_eq!(counted_ok.last_error, None);
    assert!(counted_ok.next_run_at.is_none());

    let counted_err = store.get(&j_counted_err.id).await.unwrap().unwrap();
    assert_eq!(counted_err.status, CronJobStatus::Failed);
    assert_eq!(
        counted_err.last_error.as_deref(),
        Some("Shell command failed: exit 1")
    );
    assert!(counted_err.next_run_at.is_none());

    let mut completions = store.completions();
    completions.sort();
    assert_eq!(
        completions,
        vec!["counted-err".to_string(), "counted-ok".to_string()]
    );
}

async fn real_cron_store() -> Arc<crate::cron::SqliteCronStore> {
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

#[tokio::test]
async fn resume_failed_one_shot_resets_count_and_fires_when_due() {
    let store = real_cron_store().await;
    let mut job = make_job(
        "resume-e2e",
        "0 9 * * *",
        Some(Utc::now() - chrono::Duration::hours(1)),
        None,
        Some(1),
        0,
    );
    job.name = "resume-e2e".into();
    job.action = CronAction::SendMessage {
        session_id: Some("sess-resume".into()),
        content: "ping".into(),
        session_template: None,
    };
    store.create(&job).await.unwrap();

    // 走一遍真实 send_message 流程（入队记账）后被失败回执翻成 failed
    store.mark_started(&job.id).await.unwrap();
    store.record_enqueue(&job.id, None).await.unwrap();
    store.complete_job(&job.id).await.unwrap();
    store
        .set_last_error(&job.id, Some("cron turn failed: endpoint down".into()))
        .await
        .unwrap();
    let failed = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(failed.status, CronJobStatus::Failed);
    assert_eq!(failed.run_count, 1);
    assert_eq!(failed.next_run_at, None);

    // resume：恢复 active 重算未来 next_run_at、清错、重置 run_count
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
    let next = resumed.next_run_at.expect("resume sets next_run_at");
    assert!(
        next > Utc::now(),
        "next_run_at must be in future, got {next}"
    );

    // 置为已到期后走运行期 reload + 到点派发，不依赖墙钟 sleep（resume 生产路径即 load_jobs(false)）
    let due_at = Utc::now() - chrono::Duration::seconds(1);
    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                next_run_at: Some(due_at),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let (tx, mut rx) = mpsc::channel(4);
    let store_dyn: Arc<dyn CronStore> = store.clone();
    let scheduler = Arc::new(CronScheduler::new(store_dyn, tx));
    scheduler.load_jobs(false).await.unwrap();

    scheduler.fire_due_jobs().await.unwrap();
    let fired = rx.try_recv().expect("resumed one-shot fires when due");
    assert_eq!(fired.id, job.id);
    let mid = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(mid.status, CronJobStatus::Active);
    assert!(mid.next_run_at.is_some(), "not completed by max_runs gate");

    // 本次跑完计次 → completed
    store.record_enqueue(&job.id, None).await.unwrap();
    scheduler.job_finished(&job.id).await;
    let done = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(done.status, CronJobStatus::Completed);
    assert_eq!(done.run_count, 1);
    assert!(done.next_run_at.is_none());
}

#[tokio::test]
async fn runtime_reload_does_not_converge_maxed_out_rows() {
    let now = Utc::now();
    let j = make_job(
        "maxed-runtime",
        "0 9 * * *",
        Some(now - chrono::Duration::minutes(1)),
        None,
        Some(1),
        1,
    );
    let mut jobs = HashMap::new();
    jobs.insert(j.id.0.to_string(), j.clone());
    let store = Arc::new(MockStore::new(jobs));
    let (tx, _rx) = mpsc::channel(10);
    let scheduler = CronScheduler::new(store.clone(), tx);

    scheduler.load_jobs(false).await.unwrap();
    assert!(
        store.completions().is_empty(),
        "runtime reload must not complete maxed-out row from a possibly stale snapshot"
    );
    assert_eq!(
        store.get(&j.id).await.unwrap().unwrap().status,
        CronJobStatus::Active
    );

    // 对照：startup 加载会收敛
    scheduler.load_jobs(true).await.unwrap();
    assert_eq!(store.completions(), vec!["maxed-runtime".to_string()]);
}

/// 包装真实 `SQLite` store，在第一次 `list_active` 读取快照后挂起，直到测试放行。
struct StaleSnapshotStore {
    inner: Arc<crate::cron::SqliteCronStore>,
    taken_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release_rx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    get_calls_tx: tokio::sync::watch::Sender<usize>,
}

#[async_trait]
impl CronStore for StaleSnapshotStore {
    async fn create(&self, job: &CronJob) -> Result<(), CronError> {
        self.inner.create(job).await
    }
    async fn get(&self, id: &CronJobId) -> Result<Option<CronJob>, CronError> {
        self.get_calls_tx.send_modify(|n| *n += 1);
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
        let snap = self.inner.list_active().await?;
        let tx = self.taken_tx.lock().await.take();
        if let Some(tx) = tx {
            let _ = tx.send(());
            let rx = self.release_rx.lock().await.take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
        }
        Ok(snap)
    }
    async fn record_execution(
        &self,
        id: &CronJobId,
        error: Option<String>,
    ) -> Result<(), CronError> {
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
    async fn mark_started(&self, id: &CronJobId) -> Result<(), CronError> {
        self.inner.mark_started(id).await
    }
    async fn record_enqueue(&self, id: &CronJobId, error: Option<String>) -> Result<(), CronError> {
        self.inner.record_enqueue(id, error).await
    }
    async fn complete_skipped_one_shot(&self, id: &CronJobId) -> Result<bool, CronError> {
        self.inner.complete_skipped_one_shot(id).await
    }
}

#[tokio::test]
async fn concurrent_load_jobs_and_job_finished_never_requeue_stale_past() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let inner = Arc::new(crate::cron::SqliteCronStore::new(pool));

    let past = Utc::now() - chrono::Duration::seconds(30);
    let mut job = make_job("race-requeue", "0 * * * * *", Some(past), None, Some(0), 0);
    job.name = "race-requeue".into();
    inner.create(&job).await.unwrap();

    let (taken_tx, taken_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (get_calls_tx, mut get_calls_rx) = tokio::sync::watch::channel(0usize);
    let wrapped = Arc::new(StaleSnapshotStore {
        inner: inner.clone(),
        taken_tx: tokio::sync::Mutex::new(Some(taken_tx)),
        release_rx: tokio::sync::Mutex::new(Some(release_rx)),
        get_calls_tx,
    });
    let (tx, mut rx) = mpsc::channel(10);
    let store_dyn: Arc<dyn CronStore> = wrapped;
    let scheduler = Arc::new(CronScheduler::new(store_dyn, tx));

    let load_handle = tokio::spawn({
        let scheduler = Arc::clone(&scheduler);
        async move { scheduler.load_jobs(false).await }
    });
    // load_jobs 已取到含过期 T_past 的快照（或已持有 lifecycle_lock 阻塞在 list_active）
    taken_rx.await.unwrap();

    let jf_handle = tokio::spawn({
        let scheduler = Arc::clone(&scheduler);
        let id = job.id.clone();
        async move { scheduler.job_finished(&id).await }
    });
    // 先证互斥：load_jobs 仍卡在 list_active（持 lifecycle_lock）时，job_finished 不得进入 store.get。
    // 若无 lifecycle_lock，job_finished 首次 poll 即同步调到 get，wait_for 立即返回 Ok 使断言失败。
    let entered_get = tokio::time::timeout(std::time::Duration::from_millis(100), async {
        let _ = get_calls_rx.wait_for(|n| *n >= 1).await;
    })
    .await;
    assert!(
        entered_get.is_err(),
        "job_finished must block on lifecycle_lock until load_jobs finishes"
    );
    assert_eq!(get_calls_rx.borrow_and_update().to_owned(), 0);

    release_tx.send(()).unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        load_handle.await.unwrap().unwrap();
        jf_handle.await.unwrap();
    })
    .await
    .expect("no deadlock between load_jobs and job_finished");

    let now = Utc::now();
    let entries: Vec<(DateTime<Utc>, Vec<CronJobId>)> = scheduler
        .queue
        .read()
        .await
        .iter()
        .filter_map(|(ts, ids)| {
            let hit = ids.iter().filter(|id| **id == job.id).count();
            (hit > 0).then(|| (*ts, vec![job.id.clone(); hit]))
        })
        .collect();
    assert_eq!(
        entries.iter().map(|(_, ids)| ids.len()).sum::<usize>(),
        1,
        "job must appear exactly once in queue: {entries:?}"
    );
    let queued_at = entries[0].0;
    assert!(
        queued_at > now,
        "queued next_run must be in future, got {queued_at}"
    );

    let db_job = inner.get(&job.id).await.unwrap().unwrap();
    assert_eq!(
        db_job.next_run_at,
        Some(queued_at),
        "DB and queue next_run agree"
    );
    assert_eq!(
        scheduler
            .jobs
            .read()
            .await
            .get(&job.id)
            .and_then(|j| j.next_run_at),
        Some(queued_at)
    );

    scheduler.fire_due_jobs().await.unwrap();
    assert!(
        rx.try_recv().is_err(),
        "freshly finished job must not be dispatched again immediately"
    );
}

#[tokio::test]
async fn exhausted_year_schedule_not_requeued_after_finish_or_runtime_reload() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let store = Arc::new(crate::cron::SqliteCronStore::new(pool));

    // 7 字段带 4 位年份（2020 年已耗尽），max_runs=0 不限次数
    let past = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00+00:00")
        .unwrap()
        .with_timezone(&Utc);
    let mut job = make_job(
        "exhausted-year",
        "0 0 0 1 1 * 2020",
        Some(past),
        None,
        Some(0),
        1,
    );
    job.name = "exhausted-year".into();
    store.create(&job).await.unwrap();

    let (tx, mut rx) = mpsc::channel(8);
    let store_dyn: Arc<dyn CronStore> = store.clone();
    let scheduler = CronScheduler::new(store_dyn, tx);

    scheduler.job_finished(&job.id).await;
    let after_finish = store.get(&job.id).await.unwrap().unwrap();
    assert_eq!(
        after_finish.next_run_at, None,
        "exhausted schedule clears next_run_at in DB"
    );

    // 无关 reload（运行期 load_jobs(false)）不得把旧过去时间重新入队
    scheduler.load_jobs(false).await.unwrap();
    scheduler.fire_due_jobs().await.unwrap();
    assert!(
        rx.try_recv().is_err(),
        "exhausted schedule must not fire after runtime reload"
    );

    // 直接构造一行 next_run_at 仍在过去的 active 脏数据，load_jobs(false) 也不应入队
    store
        .update(
            &job.id,
            &UpdateCronJobInput {
                next_run_at: Some(past),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    scheduler.load_jobs(false).await.unwrap();
    scheduler.fire_due_jobs().await.unwrap();
    assert!(
        rx.try_recv().is_err(),
        "load_jobs(false) must skip rows whose schedule has no future occurrence"
    );
}

#[tokio::test]
async fn job_finished_then_runtime_reload_keeps_single_future_entry() {
    let store = real_cron_store().await;
    let past = Utc::now() - chrono::Duration::minutes(1);
    let mut job = make_job(
        "jf-then-reload",
        "0 * * * * *",
        Some(past),
        None,
        Some(0),
        0,
    );
    job.name = "jf-then-reload".into();
    store.create(&job).await.unwrap();

    let (tx, mut rx) = mpsc::channel(8);
    let store_dyn: Arc<dyn CronStore> = store.clone();
    let scheduler = CronScheduler::new(store_dyn, tx);

    scheduler.job_finished(&job.id).await;
    scheduler.load_jobs(false).await.unwrap();

    let now = Utc::now();
    let queue = scheduler.queue.read().await;
    let count: usize = queue
        .values()
        .map(|ids| ids.iter().filter(|id| **id == job.id).count())
        .sum();
    assert_eq!(
        count, 1,
        "exactly one queue entry after job_finished then reload"
    );
    drop(queue);
    let cached_next = scheduler
        .jobs
        .read()
        .await
        .get(&job.id)
        .and_then(|j| j.next_run_at)
        .expect("job cached");
    assert!(cached_next > now);

    scheduler.fire_due_jobs().await.unwrap();
    assert!(
        rx.try_recv().is_err(),
        "future next_run must not fire immediately"
    );
}
