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
