use super::*;

use crate::cron::{CronAction, CronJobId, SqliteCronStore, NEVER_EXPIRES, UNLIMITED_MAX_RUNS};
use crate::storage::migrations::run_migrations;
use chrono::Utc;
use sqlx::sqlite::SqlitePoolOptions;

fn make_job(name: &str, session_id: Option<&str>, status: CronJobStatus) -> CronJob {
    CronJob {
        last_skipped_at: None,
        last_skip_reason: None,
        id: CronJobId::new(),
        name: name.to_string(),
        schedule: "0 9 * * 1-5".to_string(),
        action: CronAction::SendMessage {
            session_id: session_id.map(str::to_string),
            content: "日报 {{date}}".to_string(),
            session_template: None,
        },
        status,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        next_run_at: Some(Utc::now()),
        last_run_at: None,
        run_count: 0,
        max_runs: UNLIMITED_MAX_RUNS,
        expires_at: NEVER_EXPIRES,
        last_error: None,
        precheck: None,
    }
}

fn scope_all() -> CardScope {
    CardScope {
        chat_id: "chat-1".to_string(),
        session_id: None,
    }
}

fn scope_session(session_id: &str) -> CardScope {
    CardScope {
        chat_id: "chat-1".to_string(),
        session_id: Some(session_id.to_string()),
    }
}

async fn store_with(jobs: &[CronJob]) -> Arc<dyn CronStore> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let store = SqliteCronStore::new(pool);
    for job in jobs {
        store.create(job).await.unwrap();
    }
    Arc::new(store)
}

#[tokio::test]
async fn read_jobs_lists_all_active_first() {
    let target = make_job("目标", Some("sess_a"), CronJobStatus::Completed);
    let active = make_job("活跃", Some("sess_t1"), CronJobStatus::Active);
    let other = make_job("别人", Some("sess_b"), CronJobStatus::Active);
    let store = store_with(&[target.clone(), active.clone(), other]).await;

    // 全量列出（不筛归属）：completed 不显示（hrli 2026-08-22），
    // active 在前（组内时间戳秒级并列，不做次序断言）。
    let jobs = read_jobs(&store, None).await.unwrap();
    assert_eq!(jobs.len(), 2);
    assert!(jobs
        .iter()
        .all(|j| matches!(j.status, CronJobStatus::Active)));
}

#[test]
fn card_renders_rows_actions_and_empty_state() {
    let job = make_job("日报", Some("sess_a"), CronJobStatus::Active);
    let all = scope_all();
    let card = cron_card(&all, &[job], None);
    assert!(card.contains("⏰ Cron jobs · all chats"), "{card}");
    assert!(card.contains("日报"), "{card}");
    assert!(card.contains("0 9 * * 1-5"), "{card}");
    assert!(!card.contains("cron_trigger"), "no trigger button: {card}");
    assert!(card.contains("cron_pause"), "{card}");
    assert!(card.contains("cron_del_ask"), "{card}");
    assert!(card.contains("cron_refresh"), "{card}");

    let empty = cron_card(&all, &[], None);
    assert!(empty.contains("暂无定时任务"), "{empty}");

    let confirming = cron_card(&all, &[], Some(("cron_x", "日报")));
    assert!(confirming.contains("确认删除「日报」"), "{confirming}");
    assert!(confirming.contains("cron_del_do"), "{confirming}");

    let paused = make_job("暂停", Some("sess_a"), CronJobStatus::Paused);
    let paused_card = cron_card(&all, &[paused], None);
    assert!(paused_card.contains("cron_resume"), "{paused_card}");
    assert!(!paused_card.contains("cron_pause"), "{paused_card}");
}

#[test]
fn scope_from_value_keeps_session_and_falls_back_to_all() {
    // 新卡：作用域随卡片往返。
    let scoped = CardScope::from_value(&serde_json::json!({
        "scope": "chat-1", "session": "sess_a",
    }));
    assert_eq!(scoped.chat_id, "chat-1");
    assert_eq!(scoped.session_id.as_deref(), Some("sess_a"));

    // 老卡没有这个字段，显式 null 也一样：都当「全部」，行为与发版前一致。
    for value in [
        serde_json::json!({ "scope": "chat-1" }),
        serde_json::json!({ "scope": "chat-1", "session": null }),
        serde_json::json!({ "scope": "chat-1", "session": "" }),
    ] {
        assert_eq!(
            CardScope::from_value(&value).session_id,
            None,
            "缺字段 / null / 空串都回落成全部：{value}"
        );
    }
}

/// 卡片里所有按钮的 value（递归找出带 `action` 的对象）。
fn button_values(card: &str) -> Vec<serde_json::Value> {
    fn walk(node: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
        match node {
            serde_json::Value::Object(map) => {
                if map.contains_key("action") {
                    out.push(node.clone());
                }
                for value in map.values() {
                    walk(value, out);
                }
            }
            serde_json::Value::Array(items) => {
                for value in items {
                    walk(value, out);
                }
            }
            _ => {}
        }
    }
    let root: serde_json::Value = serde_json::from_str(card).expect("card is JSON");
    let mut out = Vec::new();
    walk(&root, &mut out);
    out
}

#[test]
fn every_button_carries_its_scope() {
    let job = make_job("本会话", Some("sess_a"), CronJobStatus::Active);
    let card = cron_card(
        &scope_session("sess_a"),
        std::slice::from_ref(&job),
        Some(("cron_x", "日报")),
    );
    let values = button_values(&card);

    // 行内暂停、删除、两段确认的确认/取消、底部刷新——一个都不许漏，
    // 漏了的那个点下去会把卡片刷回全量。
    for action in ["cron_pause", "cron_del_ask", "cron_del_do", "cron_refresh"] {
        let hits: Vec<&serde_json::Value> = values
            .iter()
            .filter(|v| v["action"].as_str() == Some(action))
            .collect();
        assert!(!hits.is_empty(), "卡片里没有 {action}: {card}");
        for hit in hits {
            assert_eq!(
                hit["session"].as_str(),
                Some("sess_a"),
                "{action} 丢了作用域: {hit}"
            );
            assert_eq!(hit["scope"].as_str(), Some("chat-1"), "{action} 丢了 chat");
        }
    }

    // 全量卡：session 为 null，读回来仍是全量。
    let all_card = cron_card(&scope_all(), &[job], None);
    assert!(button_values(&all_card)
        .iter()
        .all(|v| v.get("session").is_some_and(serde_json::Value::is_null)));
}

// ── apply_action 变更臂（整卷复审 should-fix #2 的回归网）────────────

#[tokio::test]
async fn apply_action_pause_resume_flip_status_and_mark_dirty() {
    let job = make_job("日报", Some("sess_a"), CronJobStatus::Active);
    let store = store_with(std::slice::from_ref(&job)).await;

    let outcome = apply_action(
        &store,
        &serde_json::json!({ "action": "cron_pause", "id": job.id.0 }),
    )
    .await
    .unwrap();
    assert!(outcome.scheduler_dirty && outcome.confirming.is_none());
    let got = store.get(&job.id).await.unwrap().unwrap();
    assert!(matches!(got.status, CronJobStatus::Paused));

    let outcome = apply_action(
        &store,
        &serde_json::json!({ "action": "cron_resume", "id": job.id.0 }),
    )
    .await
    .unwrap();
    assert!(outcome.scheduler_dirty && outcome.confirming.is_none());
    let got = store.get(&job.id).await.unwrap().unwrap();
    assert!(matches!(got.status, CronJobStatus::Active));
}

#[tokio::test]
async fn apply_action_delete_two_phase() {
    let job = make_job("日报", Some("sess_a"), CronJobStatus::Active);
    let store = store_with(std::slice::from_ref(&job)).await;

    // 第一段：只出确认态，不动数据、不标脏。
    let outcome = apply_action(
        &store,
        &serde_json::json!({ "action": "cron_del_ask", "id": job.id.0, "name": "日报" }),
    )
    .await
    .unwrap();
    assert!(!outcome.scheduler_dirty);
    assert_eq!(
        outcome.confirming,
        Some((job.id.0.to_string(), "日报".to_string()))
    );
    assert!(store.get(&job.id).await.unwrap().is_some());

    // 第二段：删除并标脏。
    let outcome = apply_action(
        &store,
        &serde_json::json!({ "action": "cron_del_do", "id": job.id.0 }),
    )
    .await
    .unwrap();
    assert!(outcome.scheduler_dirty && outcome.confirming.is_none());
    assert!(store.get(&job.id).await.unwrap().is_none());
}

#[tokio::test]
async fn apply_action_refresh_and_unknown_are_noop() {
    let job = make_job("日报", Some("sess_a"), CronJobStatus::Active);
    let store = store_with(std::slice::from_ref(&job)).await;

    let outcome = apply_action(&store, &serde_json::json!({ "action": "cron_refresh" }))
        .await
        .unwrap();
    assert!(!outcome.scheduler_dirty && outcome.confirming.is_none());

    let outcome = apply_action(
        &store,
        &serde_json::json!({ "action": "cron_explode", "id": job.id.0 }),
    )
    .await
    .unwrap();
    assert!(!outcome.scheduler_dirty && outcome.confirming.is_none());
    let got = store.get(&job.id).await.unwrap().unwrap();
    assert!(matches!(got.status, CronJobStatus::Active));
}

// ── 作用域：默认只看本会话 ───────────────────────────────────────────

#[tokio::test]
async fn read_jobs_scopes_to_the_current_session() {
    let mine = make_job("本会话", Some("sess_a"), CronJobStatus::Active);
    let other = make_job("别的会话", Some("sess_b"), CronJobStatus::Active);
    let per_run = make_job("每次新建会话", None, CronJobStatus::Active);
    let shell = CronJob {
        action: CronAction::Shell {
            command: "echo hi".to_string(),
            working_dir: None,
        },
        ..make_job("shell 活", None, CronJobStatus::Active)
    };
    let store = store_with(&[mine, other, per_run, shell]).await;

    let names = |jobs: &[CronJob]| {
        let mut v = jobs.iter().map(|j| j.name.clone()).collect::<Vec<_>>();
        v.sort();
        v
    };

    assert_eq!(
        names(&read_jobs(&store, Some("sess_a")).await.unwrap()),
        vec!["本会话".to_string()],
        "只留发往该会话的那一条"
    );
    assert_eq!(
        names(&read_jobs(&store, None).await.unwrap()).len(),
        4,
        "--all 看全部（含 per-run 与 shell job）"
    );
}

#[test]
fn scoped_card_says_so_and_carries_its_scope_in_buttons() {
    let job = make_job("本会话", Some("sess_a"), CronJobStatus::Active);
    let scope = scope_session("sess_a");
    let card = cron_card(&scope, &[job], None);
    assert!(card.contains("⏰ Cron jobs · this session"), "{card}");
    assert!(
        card.contains("\"session\":\"sess_a\""),
        "按钮要带回作用域，刷新才不会跳回全量: {card}"
    );

    let empty = cron_card(&scope, &[], None);
    assert!(empty.contains("本会话暂无定时任务"), "{empty}");
    assert!(empty.contains("/cron --all"), "{empty}");
}

// ── handle_card_action 失败反馈 ───────────────────────────────────────

#[derive(Default)]
struct RecordingAdapter {
    sent_messages: std::sync::Mutex<Vec<(String, String)>>,
    updated_cards: std::sync::Mutex<Vec<String>>,
    fail_update_card: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl crate::channels::PlatformAdapter for RecordingAdapter {
    async fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true
    }

    async fn run_receiver(
        &self,
        _incoming: tokio::sync::mpsc::Sender<crate::channels::ChannelEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(), crate::channels::ChannelError> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn send_message(
        &self,
        external_chat_id: &str,
        blocks: Vec<ContentBlock>,
        _reply_msg_id: Option<&str>,
    ) -> Result<Option<String>, crate::channels::ChannelError> {
        let text = blocks
            .into_iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.sent_messages
            .lock()
            .unwrap()
            .push((external_chat_id.to_string(), text));
        Ok(None)
    }

    async fn update_card(
        &self,
        message_id: &str,
        _card_json: &str,
    ) -> Result<(), crate::channels::ChannelError> {
        if self
            .fail_update_card
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(crate::channels::ChannelError::Platform(
                "injected update_card failure".into(),
            ));
        }
        self.updated_cards
            .lock()
            .unwrap()
            .push(message_id.to_string());
        Ok(())
    }
}

fn card_action(action_name: &str, job_id: &str) -> CardAction {
    CardAction {
        operator_open_id: "ou_admin".to_string(),
        operator_union_id: None,
        chat_id: Some("chat-1".to_string()),
        message_id: Some("om_msg_1".to_string()),
        token: None,
        value: serde_json::json!({
            "action": action_name,
            "scope": "chat-1",
            "id": job_id,
        }),
        inputs: None,
        event_id: None,
    }
}

#[tokio::test]
async fn card_resume_rejected_by_45_day_rule_sends_reason_to_chat() {
    let tmp = tempfile::tempdir().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, true, None).await.unwrap();
    let store = kernel.cron_store().expect("cron enabled");

    // 远期固定日期一次性暂停班：点 ▶️ 恢复触发 45 天拒绝
    let far = (chrono::Local::now() + chrono::Duration::days(200))
        .format("%M %H %d %m *")
        .to_string();
    let mut far_job = make_job("远期提醒", Some("sess_a"), CronJobStatus::Paused);
    far_job.schedule = far;
    far_job.max_runs = 1;
    far_job.next_run_at = None;
    store.create(&far_job).await.unwrap();

    let config = crate::channels::ChannelConfig {
        admin_users: vec!["ou_admin".to_string()],
        ..crate::channels::ChannelConfig::default()
    };
    let concrete = Arc::new(RecordingAdapter::default());
    let adapter: Arc<dyn crate::channels::PlatformAdapter> = concrete.clone();

    handle_card_action(
        "test",
        &config,
        &kernel,
        &adapter,
        card_action("cron_resume", &far_job.id.0),
    )
    .await;

    {
        let sent = concrete.sent_messages.lock().unwrap();
        assert_eq!(sent.len(), 1, "expected one denial message, got {sent:?}");
        assert_eq!(sent[0].0, "chat-1");
        assert!(sent[0].1.contains("操作未生效"), "{}", sent[0].1);
        assert!(sent[0].1.contains("45 days"), "{}", sent[0].1);
    }
    assert!(concrete.updated_cards.lock().unwrap().is_empty());
    assert_eq!(
        store.get(&far_job.id).await.unwrap().unwrap().status,
        CronJobStatus::Paused,
        "rejected resume must keep status paused"
    );

    // 正常动作（暂停一个普通 active 任务）不发失败提示，且原地刷新卡片
    let normal = make_job("日常", Some("sess_a"), CronJobStatus::Active);
    store.create(&normal).await.unwrap();
    handle_card_action(
        "test",
        &config,
        &kernel,
        &adapter,
        card_action("cron_pause", &normal.id.0),
    )
    .await;
    assert_eq!(
        concrete.sent_messages.lock().unwrap().len(),
        1,
        "success action must not send denial message"
    );
    assert_eq!(concrete.updated_cards.lock().unwrap().len(), 1);

    kernel.stop().await;
}

#[tokio::test]
async fn card_pause_update_card_failure_reports_already_applied_once() {
    let tmp = tempfile::tempdir().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, true, None).await.unwrap();
    let store = kernel.cron_store().expect("cron enabled");

    let job = make_job("日常", Some("sess_a"), CronJobStatus::Active);
    store.create(&job).await.unwrap();

    let config = crate::channels::ChannelConfig {
        admin_users: vec!["ou_admin".to_string()],
        ..crate::channels::ChannelConfig::default()
    };
    let concrete = Arc::new(RecordingAdapter::default());
    concrete
        .fail_update_card
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let adapter: Arc<dyn crate::channels::PlatformAdapter> = concrete.clone();

    handle_card_action(
        "test",
        &config,
        &kernel,
        &adapter,
        card_action("cron_pause", &job.id.0),
    )
    .await;

    assert_eq!(
        store.get(&job.id).await.unwrap().unwrap().status,
        CronJobStatus::Paused,
        "DB change committed before card refresh"
    );
    {
        let sent = concrete.sent_messages.lock().unwrap();
        assert_eq!(
            sent.len(),
            1,
            "exactly one post-commit notice, got {sent:?}"
        );
        assert!(sent[0].1.contains("操作已生效"), "{}", sent[0].1);
        assert!(!sent[0].1.contains("操作未生效"), "{}", sent[0].1);
    }
    assert!(concrete.updated_cards.lock().unwrap().is_empty());

    // 非 admin 点击：权限拒绝只发 1 条 denial、不改库（外层不重复发）。
    let mut non_admin = card_action("cron_pause", &job.id.0);
    non_admin.operator_open_id = "ou_stranger".to_string();
    let job2 = make_job("日常2", Some("sess_a"), CronJobStatus::Active);
    store.create(&job2).await.unwrap();
    handle_card_action("test", &config, &kernel, &adapter, non_admin).await;
    assert_eq!(
        store.get(&job2.id).await.unwrap().unwrap().status,
        CronJobStatus::Active
    );
    assert_eq!(concrete.sent_messages.lock().unwrap().len(), 2);

    kernel.stop().await;
}

#[tokio::test]
async fn card_action_notice_falls_back_to_scope_chat_and_non_mutating_refresh_text() {
    let tmp = tempfile::tempdir().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, true, None).await.unwrap();
    let store = kernel.cron_store().expect("cron enabled");

    let far = (chrono::Local::now() + chrono::Duration::days(200))
        .format("%M %H %d %m *")
        .to_string();
    let mut far_job = make_job("远期提醒", Some("sess_a"), CronJobStatus::Paused);
    far_job.schedule = far;
    far_job.max_runs = 1;
    far_job.next_run_at = None;
    store.create(&far_job).await.unwrap();

    let normal = make_job("日常", Some("sess_a"), CronJobStatus::Active);
    store.create(&normal).await.unwrap();

    let config = crate::channels::ChannelConfig {
        admin_users: vec!["ou_admin".to_string()],
        ..crate::channels::ChannelConfig::default()
    };
    let concrete = Arc::new(RecordingAdapter::default());
    let adapter: Arc<dyn crate::channels::PlatformAdapter> = concrete.clone();

    // 1) action.chat_id 缺失（事件未带 open_chat_id）：投递目标回落到已校验的 scope.chat_id
    let mut a1 = card_action("cron_resume", &far_job.id.0);
    a1.chat_id = None;
    handle_card_action("test", &config, &kernel, &adapter, a1).await;

    let mut a2 = card_action("cron_pause", &normal.id.0);
    a2.operator_open_id = "ou_stranger".to_string();
    a2.chat_id = None;
    handle_card_action("test", &config, &kernel, &adapter, a2).await;

    {
        let sent = concrete.sent_messages.lock().unwrap();
        assert_eq!(
            sent.len(),
            2,
            "both notices delivered via scope chat: {sent:?}"
        );
        assert!(sent.iter().all(|(c, _)| c == "chat-1"), "{sent:?}");
        assert!(sent[0].1.contains("45 days"), "{}", sent[0].1);
    }
    assert_eq!(
        store.get(&normal.id).await.unwrap().unwrap().status,
        CronJobStatus::Active
    );

    // 2) cron_del_ask 不改库，刷新卡片失败只提示「卡片刷新失败」，不误报「操作已生效」
    concrete
        .fail_update_card
        .store(true, std::sync::atomic::Ordering::SeqCst);
    handle_card_action(
        "test",
        &config,
        &kernel,
        &adapter,
        card_action("cron_del_ask", &normal.id.0),
    )
    .await;

    assert!(
        store.get(&normal.id).await.unwrap().is_some(),
        "del_ask must not delete row"
    );
    {
        let sent = concrete.sent_messages.lock().unwrap();
        assert_eq!(
            sent.len(),
            3,
            "exactly one extra refresh-failure notice: {sent:?}"
        );
        assert!(sent[2].1.contains("卡片刷新失败"), "{}", sent[2].1);
        assert!(!sent[2].1.contains("操作已生效"), "{}", sent[2].1);
        assert!(!sent[2].1.contains("操作未生效"), "{}", sent[2].1);
    }

    kernel.stop().await;
}
