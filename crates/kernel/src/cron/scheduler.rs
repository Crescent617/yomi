use crate::cron::store::CronStore;
use crate::cron::types::{CronError, CronJob, CronJobId, CronJobStatus, CronSchedule};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

/// 轻量级 cron 调度引擎
///
/// 维护一个按 `next_run_at` 排序的调度队列（`BTreeMap`），精确 sleep 到触发点。
/// 两类唤醒：任务增删改走 watch channel 全量 reload；`job_finished` /
/// `complete_job` 改队列后通过 `queue_wake` 唤醒循环重新评估（队列空时
/// 循环只等信号，没有这条路，重入队的任务会停摆）。
pub struct CronScheduler {
    store: Arc<dyn CronStore>,
    task_tx: mpsc::Sender<CronJob>,
    /// 按 `next_run_at` 排序的调度队列: `next_run` -> [`job_ids`]
    queue: Arc<RwLock<BTreeMap<DateTime<Utc>, Vec<CronJobId>>>>,
    /// 任务 ID -> 完整 `CronJob` 的缓存
    jobs: Arc<RwLock<HashMap<CronJobId, CronJob>>>,
    /// 正在执行中的任务 ID，防止重复调度
    running: Arc<RwLock<HashSet<CronJobId>>>,
    /// 有新任务变更时通知调度循环重新加载（watch channel 保证不丢信号）
    reload_tx: tokio::sync::watch::Sender<u64>,
    /// `job_finished` / `complete_job` 直接改了队列后唤醒调度循环重新评估。
    /// 没有它，循环在队列空转时只等 reload，重入队的任务会停摆到下次外部变更。
    queue_wake: tokio::sync::Notify,
    /// 串行化 `load_jobs` / `job_finished` / `complete_job` / `abandon_job` 的队列读写，
    /// 防旧快照把刚跑完重排的任务盖回过期时间或重复入队。锁顺序：本锁 → `running`/`queue`/`jobs`。
    lifecycle_lock: Mutex<()>,
}

impl CronScheduler {
    pub fn new(store: Arc<dyn CronStore>, task_tx: mpsc::Sender<CronJob>) -> Self {
        let (reload_tx, _reload_rx) = tokio::sync::watch::channel(0u64);
        Self {
            store,
            task_tx,
            queue: Arc::new(RwLock::new(BTreeMap::new())),
            jobs: Arc::new(RwLock::new(HashMap::new())),
            running: Arc::new(RwLock::new(HashSet::new())),
            reload_tx,
            queue_wake: tokio::sync::Notify::new(),
            lifecycle_lock: Mutex::new(()),
        }
    }

    /// 启动调度主循环
    pub async fn run(self: Arc<Self>, token: CancellationToken) {
        // 先订阅再加载，避免加载期间的 reload 信号丢失
        let mut reload_rx = self.reload_tx.subscribe();

        if let Err(e) = self.load_jobs(true).await {
            tracing::error!("Failed to load cron jobs: {e}");
        }

        loop {
            let (sleep_duration, has_jobs) = {
                let queue = self.queue.read().await;
                if let Some((next_run, _)) = queue.first_key_value() {
                    let now = Utc::now();
                    if *next_run <= now {
                        // 有任务已经到期，立即处理
                        (std::time::Duration::from_secs(0), true)
                    } else {
                        let dur = (*next_run - now)
                            .to_std()
                            .unwrap_or(std::time::Duration::from_secs(1));
                        (dur, true)
                    }
                } else {
                    // 没有任务，sleep 60 秒后重新检查
                    (std::time::Duration::from_mins(1), false)
                }
            };

            tokio::select! {
                biased;
                () = token.cancelled() => {
                    tracing::info!("Cron scheduler shutting down");
                    break;
                }
                () = tokio::time::sleep(sleep_duration), if has_jobs => {
                    if let Err(e) = self.fire_due_jobs().await {
                        tracing::error!("Failed to fire due jobs: {e}");
                    }
                }
                _ = reload_rx.changed() => {
                    let _ = reload_rx.borrow_and_update();
                    tracing::debug!("Cron scheduler reloading jobs");
                    if let Err(e) = self.load_jobs(false).await {
                        tracing::error!("Failed to reload cron jobs: {e}");
                    }
                }
                // job_finished/complete_job 重入队或移除了任务——立即重新评估
                // 队列（否则队列由空转非空时循环会一直睡在 reload 上）。
                () = self.queue_wake.notified() => {}
            }
        }
    }

    /// 外部调用：任务变更后通知调度器重新加载
    pub fn reload(&self) {
        self.reload_tx.send_modify(|v| *v += 1);
    }

    /// 任务执行完成后，重新将任务加入调度队列。
    /// 从数据库读取最新状态，检查 `run_count` / `expires_at` / `status`，决定是否继续调度。
    pub async fn job_finished(&self, job_id: &CronJobId) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.running.write().await.remove(job_id);
        self.remove_job(job_id).await;

        let now = Utc::now();
        let job = match self.store.get(job_id).await {
            Ok(Some(j)) => j,
            Ok(None) => {
                tracing::warn!("Cron job {} not found in store after execution", job_id.0);
                self.jobs.write().await.remove(job_id);
                self.queue_wake.notify_one();
                return;
            }
            Err(e) => {
                tracing::error!("Failed to reload cron job {}: {}", job_id.0, e);
                self.jobs.write().await.remove(job_id);
                self.queue_wake.notify_one();
                return;
            }
        };

        // 非 active 状态直接丢弃，不重新入队
        if !matches!(job.status, CronJobStatus::Active) {
            self.jobs.write().await.remove(job_id);
            self.queue_wake.notify_one();
            return;
        }

        // 过期或已达最大执行次数
        if (job.has_expiry() && now >= job.expires_at)
            || (job.has_max_runs() && job.run_count >= job.max_runs)
        {
            self.complete_job_inner(job_id).await;
            return;
        }

        // 重新计算 next_run 并更新数据库 + 缓存
        match CronSchedule::parse(&job.schedule) {
            Ok(schedule) => {
                if let Some(next) = schedule.next_after(now) {
                    if let Err(e) = self
                        .store
                        .update(
                            job_id,
                            &crate::cron::types::UpdateCronJobInput {
                                next_run_at: Some(next),
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        tracing::warn!("Failed to update next_run_at for job {}: {}", job_id.0, e);
                    }

                    // 持 lifecycle_lock 期间无并发 load_jobs/job_finished 插队：先清掉
                    // 本 job 全部旧 entry（含 load_jobs 可能留下的旧时间戳）再无条件写入 next。
                    {
                        let mut queue = self.queue.write().await;
                        queue.retain(|_, ids| {
                            ids.retain(|id| id != job_id);
                            !ids.is_empty()
                        });
                        queue.entry(next).or_default().push(job_id.clone());
                    }
                    let mut job = job;
                    job.next_run_at = Some(next);
                    self.jobs.write().await.insert(job_id.clone(), job);
                } else {
                    // 排期已无未来时点（如 7 字段年份已跑完）：清 DB 与缓存的 next_run_at，
                    // 防后续无关 reload 把旧过去时间重新入队反复触发（COALESCE 需 clear 标志）。
                    if let Err(e) = self
                        .store
                        .update(
                            job_id,
                            &crate::cron::types::UpdateCronJobInput {
                                clear_next_run_at: true,
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        tracing::warn!(
                            "Failed to clear next_run_at for exhausted job {}: {}",
                            job_id.0,
                            e
                        );
                    }
                    self.jobs.write().await.remove(job_id);
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Invalid schedule for cron job {}, skipping requeue: {}",
                    job_id.0,
                    e
                );
                if let Err(ue) = self
                    .store
                    .update(
                        job_id,
                        &crate::cron::types::UpdateCronJobInput {
                            clear_next_run_at: true,
                            ..Default::default()
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to clear next_run_at for invalid job {}: {}",
                        job_id.0,
                        ue
                    );
                }
                self.jobs.write().await.remove(job_id);
            }
        }

        self.queue_wake.notify_one();
    }

    /// 从数据库加载所有 active 任务，计算 `next_run_at`；错过判定与跑满收敛仅启动加载执行。
    pub(crate) async fn load_jobs(&self, startup: bool) -> Result<(), CronError> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        let active_jobs = self.store.list_active().await?;
        let now = Utc::now();

        // 先在本地构建，避免循环内 DB await 期间长时间占锁；lifecycle_lock 保证换入时不与
        // 并发 job_finished 交错，本地快照即最新重排结果。
        let mut new_queue: BTreeMap<DateTime<Utc>, Vec<CronJobId>> = BTreeMap::new();
        let mut new_jobs: HashMap<CronJobId, CronJob> = HashMap::new();

        for mut job in active_jobs {
            // 启动时收敛已记账跑满但未及收尾的行（如崩溃在 complete_job 前）；运行期 reload
            // 不做，防把刚 resume 重置前的旧快照行误收敛。
            if startup && job.has_max_runs() && job.run_count >= job.max_runs {
                if let Err(e) = self.store.complete_job(&job.id).await {
                    tracing::warn!("Failed to complete finished cron job {}: {}", job.id.0, e);
                }
                continue;
            }
            let next_run = Self::compute_next_run(&job, now, &self.store, startup).await;
            if let Some(next) = next_run {
                job.next_run_at = Some(next);
                new_queue.entry(next).or_default().push(job.id.clone());
                new_jobs.insert(job.id.clone(), job);
            }
        }

        let loaded = new_jobs.len();
        {
            let mut queue = self.queue.write().await;
            let mut jobs = self.jobs.write().await;
            *queue = new_queue;
            *jobs = new_jobs;
        }
        self.queue_wake.notify_one();
        tracing::info!("Loaded {loaded} active cron jobs");
        Ok(())
    }

    /// 计算 `next_run`：启动加载时一次性班未开跑按宽限补跑、超窗标 `failed`；
    /// 运行期 reload 不重排逾期班，原样入队交给 `fire_due_jobs`。
    async fn compute_next_run(
        job: &CronJob,
        now: DateTime<Utc>,
        store: &Arc<dyn CronStore>,
        startup: bool,
    ) -> Option<DateTime<Utc>> {
        if let Some(t) = job.next_run_at {
            if t > now {
                return Some(t);
            }
            if !startup {
                // 运行期 reload 对逾期班原样入队交 fire_due_jobs，但不重排「已无下一时点」
                // 或排期非法的行（否则年份耗尽的排期会在每次无关 reload 后重复触发）。
                return match CronSchedule::parse(&job.schedule) {
                    Ok(schedule) if schedule.next_after(now).is_some() => Some(t),
                    Ok(_) => None,
                    Err(e) => {
                        tracing::error!("Invalid schedule for job {}: {}", job.id.0, e);
                        None
                    }
                };
            }
        }
        match CronSchedule::parse(&job.schedule) {
            Ok(schedule) => {
                if startup && job.max_runs == 1 {
                    if let Some(missed_at) = job.next_run_at.filter(|t| *t <= now) {
                        // 本次排期已开跑但被停机打断：标失败不重跑，防双份副作用
                        if let Some(started_at) = job.last_run_at.filter(|t| *t >= missed_at) {
                            let reason = format!(
                                "one-shot run started at {} was interrupted by daemon shutdown; not re-run",
                                started_at.to_rfc3339()
                            );
                            if let Err(e) = store.fail_job(&job.id, &reason).await {
                                tracing::warn!(
                                    "Failed to mark interrupted one-shot job {} failed: {}",
                                    job.id.0,
                                    e
                                );
                            }
                            tracing::warn!(job = %job.id.0, "{}", reason);
                            return None;
                        }
                        let late_secs = (now - missed_at).num_seconds();
                        if late_secs <= crate::cron::ONE_SHOT_MISSED_GRACE_SECS {
                            tracing::warn!(
                                job = %job.id.0,
                                scheduled_at = %missed_at,
                                "one-shot cron job missed during downtime; firing late within grace window"
                            );
                            return Some(missed_at);
                        }
                        let reason = format!(
                            "missed one-shot schedule at {} by {late_secs}s while daemon was down; left unrun",
                            missed_at.to_rfc3339()
                        );
                        if let Err(e) = store.fail_job(&job.id, &reason).await {
                            tracing::warn!(
                                "Failed to mark missed one-shot job {} failed: {}",
                                job.id.0,
                                e
                            );
                        }
                        tracing::warn!(job = %job.id.0, "{}", reason);
                        return None;
                    }
                }
                let next = schedule.next_after(now);
                if let Err(e) = store
                    .update(
                        &job.id,
                        &crate::cron::types::UpdateCronJobInput {
                            next_run_at: next,
                            ..Default::default()
                        },
                    )
                    .await
                {
                    tracing::warn!("Failed to update next_run_at for job {}: {}", job.id.0, e);
                }
                next
            }
            Err(e) => {
                tracing::error!("Invalid schedule for job {}: {}", job.id.0, e);
                None
            }
        }
    }

    /// 触发所有到期的任务
    pub(crate) async fn fire_due_jobs(&self) -> Result<(), CronError> {
        let now = Utc::now();
        let mut due_jobs = Vec::new();
        let mut stale = Vec::new();

        // 收集所有到期且未在执行中的任务
        {
            let queue = self.queue.read().await;
            let jobs = self.jobs.read().await;
            let running = self.running.read().await;

            let mut seen = std::collections::HashSet::new();
            for (next_run, job_ids) in queue.iter() {
                if *next_run > now {
                    break;
                }
                for job_id in job_ids {
                    if running.contains(job_id) {
                        // 执行中的 job 被 reload 重新入队后到期：entry 已过期，
                        // 丢弃它（job_finished 会重新入队），避免调度循环空转
                        stale.push((*next_run, job_id.clone()));
                        continue;
                    }
                    // 并发 reload 可能留下重复 entry，同一轮只取一次
                    if !seen.insert(job_id.clone()) {
                        continue;
                    }
                    if let Some(job) = jobs.get(job_id) {
                        due_jobs.push(job.clone());
                    }
                }
            }
        }

        // 只移除本轮收集到的过期 entry（按时间戳精确匹配）：job_finished
        // 可能同时在为同一个 job 重新入队，全量 remove_job 会误删它刚放入
        // 的 entry，任务将一直静默到下次全量 reload。
        {
            let mut queue = self.queue.write().await;
            for (ts, job_id) in stale {
                if let Some(ids) = queue.get_mut(&ts) {
                    ids.retain(|id| id != &job_id);
                    if ids.is_empty() {
                        queue.remove(&ts);
                    }
                }
            }
        }

        for job in due_jobs {
            // 检查是否过期或达到最大执行次数
            if job.has_expiry() && now >= job.expires_at {
                self.complete_job(&job.id).await;
                continue;
            }

            if job.has_max_runs() && job.run_count >= job.max_runs {
                self.complete_job(&job.id).await;
                continue;
            }

            // 标记为执行中，防止重复调度
            {
                let mut running = self.running.write().await;
                if !running.insert(job.id.clone()) {
                    // 已在执行中（并发路径下的重复 entry），跳过
                    continue;
                }
            }

            // 从队列中移除（避免重复触发）
            self.remove_job(&job.id).await;

            // 发送任务到 worker
            if let Err(e) = self.task_tx.send(job.clone()).await {
                tracing::error!("Failed to send cron job to worker: {}", e);
                // 发送失败（worker 已关闭）：移出 running，延迟 60s 重新入队重试
                let mut running = self.running.write().await;
                running.remove(&job.id);
                drop(running);
                let retry_at = Utc::now() + chrono::Duration::seconds(60);
                let mut queue = self.queue.write().await;
                queue.entry(retry_at).or_default().push(job.id.clone());
            }
        }

        Ok(())
    }

    /// 将任务标记为完成，清 `running`、从队列和缓存移除并更新数据库
    pub(crate) async fn complete_job(&self, job_id: &CronJobId) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.complete_job_inner(job_id).await;
    }

    async fn complete_job_inner(&self, job_id: &CronJobId) {
        self.running.write().await.remove(job_id);
        self.remove_job(job_id).await;
        if let Err(e) = self.store.complete_job(job_id).await {
            tracing::warn!("Failed to complete cron job {}: {}", job_id.0, e);
        }
        self.jobs.write().await.remove(job_id);
        self.queue_wake.notify_one();
    }

    /// 执行记账写库失败后的内存清理：移出 `running`/队列/缓存，不改 DB 状态也不重排
    /// （避免一次性班计数未落库却被按周期重排并绕过启动期校验）。
    pub(crate) async fn abandon_job(&self, job_id: &CronJobId) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.running.write().await.remove(job_id);
        self.remove_job(job_id).await;
        self.jobs.write().await.remove(job_id);
        self.queue_wake.notify_one();
    }

    /// 从队列中移除指定任务（扫描所有 key，避免缓存的 `next_run_at`
    /// 与队列不一致时留下残留 entry）
    async fn remove_job(&self, job_id: &CronJobId) {
        let mut queue = self.queue.write().await;
        queue.retain(|_, ids| {
            ids.retain(|id| id != job_id);
            !ids.is_empty()
        });
    }
}

#[cfg(test)]
#[path = "scheduler_test.rs"]
mod tests;
