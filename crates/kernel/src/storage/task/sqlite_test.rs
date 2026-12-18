use super::*;
use crate::storage::migrations::run_migrations;
use crate::storage::{LogAuthor, LogKind, SqliteTaskStore, TaskStatus};
use chrono::Utc;
use sqlx::sqlite::SqlitePoolOptions;

async fn store() -> SqliteTaskStore {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    SqliteTaskStore::new(pool)
}

/// 插库并把库分配的编号写回任务对象（测试里都在内存库上跑）。
async fn insert(store: &SqliteTaskStore, mut item: Task) -> Task {
    item.id = store.insert_task(&item).await.unwrap();
    item
}

fn task(title: &str) -> Task {
    Task::new(title, "正文")
}

fn session() -> crate::types::SessionId {
    crate::types::SessionId::new()
}

#[tokio::test]
async fn task_roundtrip_keeps_blocked_fields() {
    let store = store().await;
    let mut item = task("巡检");
    item.status = TaskStatus::Blocked;
    item.blocked_on = Some(BlockedOn::Human);
    item.blocked_reason = Some("等确认".into());
    item.session_id = Some(session());
    item.creator_session_id = Some(session());
    item.owner_session_id = Some(session());
    let item = insert(&store, item).await;

    let loaded = store.get_task(&item.id).await.unwrap().expect("task");
    assert_eq!(loaded.status, TaskStatus::Blocked);
    assert_eq!(loaded.blocked_on, Some(BlockedOn::Human));
    assert_eq!(loaded.blocked_reason.as_deref(), Some("等确认"));
    assert_eq!(loaded.title, "巡检");
    assert_eq!(loaded.session_id, item.session_id);
    assert_eq!(loaded.creator_session_id, item.creator_session_id);
    assert_eq!(loaded.owner_session_id, item.owner_session_id);

    let listed = store.list_tasks(&TaskFilter::default()).await.unwrap();
    assert_eq!(listed[0].creator_session_id, item.creator_session_id);
    assert_eq!(listed[0].owner_session_id, item.owner_session_id);
}

#[tokio::test]
async fn append_log_numbers_entries_per_task() {
    let store = store().await;
    let first = insert(&store, task("一")).await;
    let second = insert(&store, task("二")).await;

    for body in ["a", "b", "c"] {
        let entry = TaskLog::comment(first.id, LogAuthor::Human, body);
        store.append_log(&entry).await.unwrap();
    }
    let entry = TaskLog::comment(second.id, LogAuthor::Agent, "x");
    let seq = store.append_log(&entry).await.unwrap();

    // seq 按任务各自从 1 开始。
    assert_eq!(seq, 1);
    let log = store.list_log(&first.id, 10).await.unwrap();
    assert_eq!(
        log.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![3, 2, 1],
        "log 是新 → 旧"
    );
}

#[tokio::test]
async fn turn_count_counts_turn_starts_only() {
    let store = store().await;
    let item = insert(&store, task("轮次")).await;
    let session = session();

    for _ in 0..2 {
        let seq = store
            .append_log(&TaskLog::turn_started(item.id, session.clone()))
            .await
            .unwrap();
        assert!(store.close_turn(&item.id, seq, "completed").await.unwrap());
    }
    store
        .append_log(&TaskLog::comment(item.id, LogAuthor::Human, "x"))
        .await
        .unwrap();

    assert_eq!(store.turn_count(&item.id).await.unwrap(), 2);
    assert_eq!(store.turn_count(&TaskId(9999)).await.unwrap(), 0);
}

#[tokio::test]
async fn unclosed_turn_survives_comments_written_inside_it() {
    let store = store().await;
    let item = insert(&store, task("跑着")).await;
    let turn = store
        .append_log(&TaskLog::turn_started(item.id, session()))
        .await
        .unwrap();
    // 轮内 agent 写评论：最后一条日志变了，但未收口的轮次记录仍在。
    store
        .append_log(&TaskLog::comment(item.id, LogAuthor::Agent, "进度"))
        .await
        .unwrap();
    let activity = store.activity(&[item.id]).await.unwrap();
    assert_eq!(activity[&item.id].last_turn, Some(LogKind::TurnStarted));
    assert_eq!(store.dangling_turns(Utc::now()).await.unwrap().len(), 1);

    assert!(store.close_turn(&item.id, turn, "completed").await.unwrap());
    let activity = store.activity(&[item.id]).await.unwrap();
    assert_eq!(activity[&item.id].last_turn, Some(LogKind::TurnEnded));
    assert!(store.dangling_turns(Utc::now()).await.unwrap().is_empty());
}

#[tokio::test]
async fn activity_reports_last_turn_from_turn_log() {
    let store = store().await;
    let a = insert(&store, task("a")).await;
    let b = insert(&store, task("b")).await; // 没有日志，不该出现在 activity 里
    store
        .append_log(&TaskLog::comment(a.id, LogAuthor::Human, "old"))
        .await
        .unwrap();
    store
        .append_log(&TaskLog::comment(a.id, LogAuthor::Human, "new"))
        .await
        .unwrap();

    let latest = store.activity(&[a.id, b.id]).await.unwrap();
    assert_eq!(latest.len(), 1, "没有日志的任务不出现在结果里");
    assert_eq!(latest[&a.id].last.body, "new");
    assert_eq!(latest[&a.id].last_turn, None);

    store
        .append_log(&TaskLog::turn_started(a.id, session()))
        .await
        .unwrap();
    // 轮次里插一条评论后，轮次记录仍是未收口。
    store
        .append_log(&TaskLog::comment(a.id, LogAuthor::Agent, "进度"))
        .await
        .unwrap();
    let latest = store.activity(&[a.id]).await.unwrap();
    assert_eq!(latest[&a.id].last_turn, Some(LogKind::TurnStarted));
    assert_eq!(latest[&a.id].last.body, "进度");
}

#[tokio::test]
async fn activity_only_reads_the_tasks_asked_for() {
    let store = store().await;
    let wanted = insert(&store, task("要看的")).await;
    let other = insert(&store, task("别处的")).await;
    for item in [&wanted, &other] {
        store
            .append_log(&TaskLog::comment(item.id, LogAuthor::Human, "x"))
            .await
            .unwrap();
    }

    let latest = store.activity(&[wanted.id]).await.unwrap();
    assert_eq!(latest.len(), 1);
    assert!(latest.contains_key(&wanted.id));
}

#[tokio::test]
async fn dangling_turns_respect_the_cutoff() {
    let store = store().await;
    let old = insert(&store, task("老")).await;
    let fresh = insert(&store, task("新")).await;
    let closed = insert(&store, task("已收口")).await;
    let cutoff = Utc::now() - chrono::Duration::minutes(5);

    let mut old_start = TaskLog::turn_started(old.id, session());
    old_start.created_at = Utc::now() - chrono::Duration::minutes(10);
    store.append_log(&old_start).await.unwrap();

    // 对账窗口内才开始的轮次可能正被 agent 执行，不能被收拾。
    store
        .append_log(&TaskLog::turn_started(fresh.id, session()))
        .await
        .unwrap();

    let mut closed_start = TaskLog::turn_started(closed.id, session());
    closed_start.created_at = Utc::now() - chrono::Duration::minutes(10);
    let closed_seq = store.append_log(&closed_start).await.unwrap();
    assert!(store
        .close_turn(&closed.id, closed_seq, "completed")
        .await
        .unwrap());

    let dangling = store.dangling_turns(cutoff).await.unwrap();
    assert_eq!(dangling.len(), 1, "只收拾 cutoff 之前开、还没收口的那一轮");
    assert_eq!(dangling[0].task_id, old.id);
    assert_eq!(
        store.dangling_turns(Utc::now()).await.unwrap().len(),
        2,
        "cutoff 放到现在，两轮都算悬空"
    );
}

#[tokio::test]
async fn bound_tasks_follow_the_session_column() {
    let store = store().await;
    let session = session();
    let mut bound_task = task("绑着");
    bound_task.session_id = Some(session.clone());
    let bound = insert(&store, bound_task).await;
    let other = insert(&store, task("没绑")).await;
    let mut closed_task = task("已结案");
    closed_task.session_id = Some(session.clone());
    let closed = insert(&store, closed_task).await;
    let mut done = closed.clone();
    done.set_status(TaskStatus::Done);
    store.save_status(&done, &[]).await.unwrap();

    let listed = store.tasks_bound_to_session(&session).await.unwrap();
    assert_eq!(listed, vec![bound.id], "只看 tasks.session_id，不看轮次");
    assert!(!listed.contains(&other.id));
    assert!(!listed.contains(&closed.id), "结案的不再参与回查");
}

#[tokio::test]
async fn save_status_leaves_closed_tasks_alone() {
    let store = store().await;
    let item = insert(&store, task("做完了")).await;

    let mut done = item.clone();
    done.set_status(TaskStatus::Done);
    let seqs = store
        .save_status(
            &done,
            &[TaskLog::status(item.id, LogAuthor::Human, "done", "")],
        )
        .await
        .unwrap();
    assert!(seqs.is_some(), "未结案时正常写入");

    // 结案之后再来的写入（晚到的 agent 上报）必须什么都没留下。
    let mut late = done.clone();
    late.set_status(TaskStatus::Blocked);
    late.blocked_on = Some(BlockedOn::Human);
    let seqs = store
        .save_status(
            &late,
            &[TaskLog::status(
                item.id,
                LogAuthor::Agent,
                "blocked:human",
                "晚了",
            )],
        )
        .await
        .unwrap();
    assert!(seqs.is_none(), "终态不可改写");
    let loaded = store.get_task(&item.id).await.unwrap().expect("task");
    assert_eq!(loaded.status, TaskStatus::Done);
    let log = store.list_log(&item.id, 10).await.unwrap();
    assert_eq!(log.len(), 1, "被拒的写入不追加日志");
}

#[tokio::test]
async fn save_status_writes_the_row_and_the_logs_in_one_transaction() {
    let store = store().await;
    let item = insert(&store, task("一起写")).await;
    let mut changed = item.clone();
    changed.set_status(TaskStatus::Done);

    let entry = TaskLog::status(item.id, LogAuthor::Human, "done", "改完了");
    let seqs = store.save_status(&changed, &[entry]).await.unwrap();
    let seqs = seqs.expect("未结案时正常写入");
    assert_eq!(seqs, vec![1]);

    let loaded = store.get_task(&item.id).await.unwrap().expect("task");
    assert_eq!(loaded.status, TaskStatus::Done);
    assert!(loaded.closed_at.is_some());
    let log = store.list_log(&item.id, 10).await.unwrap();
    assert_eq!(log[0].reason.as_deref(), Some("done"));
}

#[tokio::test]
async fn save_doc_rejects_writes_that_hit_nothing() {
    let store = store().await;
    // 没插库的任务编号是 0：静默成功会让「改了」变成假话。
    let mut ghost = task("不存在");
    ghost.id = TaskId(4242);
    assert!(store.save_doc(&ghost, &[]).await.is_err());
}

#[tokio::test]
async fn saving_the_doc_does_not_clobber_a_concurrent_status_change() {
    let store = store().await;
    let item = insert(&store, task("并发")).await;
    let stale = item.clone();

    // 别处把状态改成了「等我定」。
    let mut blocked = item.clone();
    blocked.set_status(TaskStatus::Blocked);
    blocked.blocked_on = Some(BlockedOn::Human);
    blocked.blocked_reason = Some("等我定".to_string());
    store.save_status(&blocked, &[]).await.unwrap();

    // 拿着旧快照改标题：只该动标题那几列。
    let mut edited = stale;
    edited.title = "并发改标题".to_string();
    store
        .save_doc(
            &edited,
            &[TaskLog::edit(item.id, LogAuthor::Human, "title")],
        )
        .await
        .unwrap();

    let loaded = store.get_task(&item.id).await.unwrap().expect("task");
    assert_eq!(loaded.title, "并发改标题");
    assert_eq!(loaded.status, TaskStatus::Blocked, "改文档不该把状态带回去");
    assert_eq!(loaded.blocked_on, Some(BlockedOn::Human));
}

#[tokio::test]
async fn a_log_for_another_task_aborts_the_whole_write() {
    let store = store().await;
    let item = insert(&store, task("本任务")).await;
    let other = insert(&store, task("别的任务")).await;
    let mut changed = item.clone();
    changed.set_status(TaskStatus::Done);

    let stray = TaskLog::comment(other.id, LogAuthor::Human, "串了");
    assert!(store.save_status(&changed, &[stray]).await.is_err());

    let loaded = store.get_task(&item.id).await.unwrap().expect("task");
    assert_eq!(loaded.status, TaskStatus::Open, "整次写入都回滚");
}

#[tokio::test]
async fn list_puts_most_recent_activity_first() {
    let store = store().await;
    let mut quiet = task("没动静");
    quiet.updated_at = Utc::now() - chrono::Duration::days(30);
    let quiet = insert(&store, quiet).await;
    let talked = insert(&store, task("刚说过话")).await;
    let stale = insert(&store, task("很早说过话")).await;

    // 评论不更新 `updated_at`，排序只认「最近动静」。
    for (id, minutes_ago) in [(talked.id, 1_i64), (stale.id, 600)] {
        let mut entry = TaskLog::comment(id, LogAuthor::Human, "一句");
        entry.created_at = Utc::now() - chrono::Duration::minutes(minutes_ago);
        store.append_log(&entry).await.unwrap();
    }

    let listed = store
        .list_tasks(&TaskFilter {
            limit: 10,
            ..TaskFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(
        listed.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![talked.id, stale.id, quiet.id]
    );
}

#[tokio::test]
async fn a_late_end_for_the_previous_turn_leaves_the_next_one_open() {
    let store = store().await;
    let item = insert(&store, task("连跑两轮")).await;
    let session = session();

    let first = store
        .append_log(&TaskLog::turn_started(item.id, session.clone()))
        .await
        .unwrap();
    let second = store
        .append_log(&TaskLog::turn_started(item.id, session.clone()))
        .await
        .unwrap();

    // 第一轮的收尾事件现在才到：关的必须是第一轮，第二轮仍未收口。
    assert!(store
        .close_turn(&item.id, first, "completed")
        .await
        .unwrap());
    let dangling = store.dangling_turns(Utc::now()).await.unwrap();
    assert_eq!(dangling.len(), 1);
    assert_eq!(dangling[0].seq, second);
    assert_eq!(
        store.activity(&[item.id]).await.unwrap()[&item.id].last_turn,
        Some(LogKind::TurnStarted)
    );

    // 同一轮再关一次是重复上报，不写第二条。
    assert!(!store
        .close_turn(&item.id, first, "completed")
        .await
        .unwrap());
    // 根本没有的轮次也不写。
    assert!(!store.close_turn(&item.id, 999, "completed").await.unwrap());
    let ends = store
        .list_log(&item.id, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == LogKind::TurnEnded)
        .count();
    assert_eq!(ends, 1);

    assert!(store
        .close_turn(&item.id, second, "completed")
        .await
        .unwrap());
    assert!(store.dangling_turns(Utc::now()).await.unwrap().is_empty());
    assert_eq!(
        store.activity(&[item.id]).await.unwrap()[&item.id].last_turn,
        Some(LogKind::TurnEnded)
    );
}

#[tokio::test]
async fn bound_filter_lists_the_open_tasks_of_one_session() {
    let store = store().await;
    let home = session();
    let other = session();
    let mine = insert(&store, task("本会话")).await;
    let done = insert(&store, task("本会话已结案")).await;
    let elsewhere = insert(&store, task("别的会话")).await;

    for (item, session_id) in [
        (&mine, Some(home.clone())),
        (&done, Some(home.clone())),
        (&elsewhere, Some(other)),
    ] {
        let mut linked = item.clone();
        linked.session_id = session_id;
        store.save_session(&linked, &[]).await.unwrap();
    }
    // 结案那步单独走：`save_session` 只写绑定，`save_status` 才写状态。
    let mut closed = done.clone();
    closed.set_status(TaskStatus::Done);
    store.save_status(&closed, &[]).await.unwrap();

    let listed = store
        .list_tasks(&TaskFilter {
            bound_to: Some(home.clone()),
            active_only: true,
            limit: 10,
            ..TaskFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(
        listed.iter().map(|task| task.id).collect::<Vec<_>>(),
        vec![mine.id],
        "本会话、没结案的那条"
    );

    // 不带 `active_only` 时 `bound_to` 只管会话，结案的也在。
    let all = store
        .list_tasks(&TaskFilter {
            bound_to: Some(home),
            limit: 10,
            ..TaskFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(
        all.iter().map(|task| task.id).collect::<Vec<_>>(),
        vec![done.id, mine.id]
    );
}

#[tokio::test]
async fn counts_group_tasks_by_status() {
    let store = store().await;
    let mut waiting = task("等我");
    waiting.status = TaskStatus::Blocked;
    waiting.blocked_on = Some(BlockedOn::Human);
    let mut dependency = task("等依赖");
    dependency.status = TaskStatus::Blocked;
    dependency.blocked_on = Some(BlockedOn::Dependency);
    let mut done = task("做完了");
    done.status = TaskStatus::Done;
    let mut review = task("待验收");
    review.status = TaskStatus::Review;
    for item in [task("待办"), waiting, dependency, done, review] {
        insert(&store, item).await;
    }

    assert_eq!(
        store.counts().await.unwrap(),
        TaskCounts {
            open: 1,
            blocked: 2,
            review: 1,
            done: 1,
            cancelled: 0,
        }
    );
}

#[tokio::test]
async fn active_filter_includes_review_tasks() {
    let store = store().await;
    let mut reviewing = task("待验收");
    reviewing.status = TaskStatus::Review;
    let reviewing = insert(&store, reviewing).await;

    let listed = store
        .list_tasks(&TaskFilter {
            active_only: true,
            limit: 10,
            ..TaskFilter::default()
        })
        .await
        .unwrap();
    assert!(listed.iter().any(|item| item.id == reviewing.id));
}

#[tokio::test]
async fn save_owner_writes_only_the_owner_column_and_respects_terminal() {
    let store = store().await;
    let mut item = task("巡检");
    item.session_id = Some(session());
    item.creator_session_id = Some(session());
    let item = insert(&store, item).await;
    let old_owner = item.owner_session_id.clone();

    let mut changed = item.clone();
    let new_owner = session();
    changed.owner_session_id = Some(new_owner.clone());
    changed.updated_at = Utc::now();
    let entry = TaskLog::edit(changed.id, LogAuthor::Human, "owner → sess_test");
    let seqs = store.save_owner(&changed, &[entry]).await.unwrap();
    assert_eq!(seqs.expect("owner update should land").len(), 1);
    assert!(old_owner.is_none());

    let loaded = store.get_task(&item.id).await.unwrap().expect("task");
    assert_eq!(loaded.owner_session_id, Some(new_owner));
    assert_eq!(loaded.session_id, item.session_id);
    assert_eq!(loaded.creator_session_id, item.creator_session_id);
    assert_eq!(loaded.title, item.title);
    assert_eq!(loaded.body, item.body);
    assert_eq!(loaded.status, TaskStatus::Open);
    let log = store.list_log(&item.id, 10).await.unwrap();
    assert_eq!(log[0].kind, LogKind::Edit);

    let mut closed = loaded.clone();
    closed.set_status(TaskStatus::Done);
    store.save_status(&closed, &[]).await.unwrap();
    closed.owner_session_id = None;
    let saved = store.save_owner(&closed, &[]).await.unwrap();
    assert!(saved.is_none(), "终态任务不再允许改 owner");
}
