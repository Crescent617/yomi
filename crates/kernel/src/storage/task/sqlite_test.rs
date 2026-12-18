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
    let seq = store.max_activity_seq(&done.id).await.unwrap();
    store.save_status(&done, &[], seq).await.unwrap();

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
    let expected = store.max_activity_seq(&item.id).await.unwrap();
    let seqs = store
        .save_status(
            &done,
            &[TaskLog::status(item.id, LogAuthor::Human, "done", "")],
            expected,
        )
        .await
        .unwrap();
    assert!(seqs.is_some(), "未结案时正常写入");

    // 结案之后再来的写入（晚到的 agent 上报）必须什么都没留下。
    let mut late = done.clone();
    late.set_status(TaskStatus::Blocked);
    late.blocked_on = Some(BlockedOn::Human);
    let expected = store.max_activity_seq(&item.id).await.unwrap();
    let seqs = store
        .save_status(
            &late,
            &[TaskLog::status(
                item.id,
                LogAuthor::Agent,
                "blocked:human",
                "晚了",
            )],
            expected,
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
    let expected = store.max_activity_seq(&item.id).await.unwrap();
    let seqs = store
        .save_status(&changed, &[entry], expected)
        .await
        .unwrap()
        .expect("未结案时正常写入");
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
    let seq = store.max_activity_seq(&blocked.id).await.unwrap();
    store.save_status(&blocked, &[], seq).await.unwrap();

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
    assert!(store.save_status(&changed, &[stray], 0).await.is_err());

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
    let seq = store.max_activity_seq(&closed.id).await.unwrap();
    store.save_status(&closed, &[], seq).await.unwrap();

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
    let seq = store.max_activity_seq(&closed.id).await.unwrap();
    store.save_status(&closed, &[], seq).await.unwrap();
    closed.owner_session_id = None;
    let saved = store.save_owner(&closed, &[]).await.unwrap();
    assert!(saved.is_none(), "终态任务不再允许改 owner");
}

#[tokio::test]
async fn save_status_cas_ignores_turn_logs_but_blocks_concurrent_activity() {
    let store = store().await;
    let item = insert(&store, task("CAS")).await;
    let s = session();

    let expected = store.max_activity_seq(&item.id).await.unwrap();
    assert_eq!(expected, 0);
    // 纯轮次开关账不改变非轮次水位：不应误伤并发的状态写入。
    let turn_seq = store
        .append_log(&TaskLog::turn_started(item.id, s.clone()))
        .await
        .unwrap();
    store
        .close_turn(&item.id, turn_seq, "completed")
        .await
        .unwrap();
    assert_eq!(store.max_activity_seq(&item.id).await.unwrap(), 0);

    // 读快照之后别人写了一条评论：晚到的状态写入必须整批回滚。
    store
        .append_log(&TaskLog::comment(item.id, LogAuthor::Human, "先别交"))
        .await
        .unwrap();
    let mut review = item.clone();
    review.set_status(TaskStatus::Review);
    let written = store
        .save_status(
            &review,
            &[TaskLog::status(
                item.id,
                LogAuthor::Agent,
                "review",
                "旧快照交件",
            )],
            expected,
        )
        .await
        .unwrap();
    assert!(written.is_none(), "并发评论之后迟到的 review 不该覆盖");

    let loaded = store.get_task(&item.id).await.unwrap().unwrap();
    assert_eq!(loaded.status, TaskStatus::Open);
    let log = store.list_log(&item.id, 20).await.unwrap();
    assert_eq!(log.len(), 3, "被拒的写入连日志也不追加");
}

#[tokio::test]
async fn reopen_done_reopens_only_done_never_cancelled() {
    let store = store().await;
    let item = insert(&store, task("做完了")).await;
    let mut done = item.clone();
    done.set_status(TaskStatus::Done);
    store
        .save_status(
            &done,
            &[TaskLog::status(item.id, LogAuthor::Human, "done", "先关")],
            0,
        )
        .await
        .unwrap();

    // 通用 save_status 仍然不许把 done 翻回 open。
    let mut generic = done.clone();
    generic.set_status(TaskStatus::Open);
    assert!(store.save_status(&generic, &[], 1).await.unwrap().is_none());

    let mut reopened = done.clone();
    reopened.set_status(TaskStatus::Open);
    let saved = store
        .reopen_done(
            &reopened,
            &[TaskLog::status(
                item.id,
                LogAuthor::Human,
                "open",
                "还差边界测试",
            )],
        )
        .await
        .unwrap();
    assert!(saved.is_some());
    let loaded = store.get_task(&item.id).await.unwrap().unwrap();
    assert_eq!(loaded.status, TaskStatus::Open);
    assert!(loaded.closed_at.is_none());
    // 历史里 done 记录仍在（只追加，不改写）。
    let reasons: Vec<_> = store
        .list_log(&item.id, 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == LogKind::Status)
        .filter_map(|e| e.reason)
        .collect();
    assert_eq!(reasons, vec!["open", "done"]);

    let other = insert(&store, task("已取消")).await;
    let mut cancelled = other.clone();
    cancelled.set_status(TaskStatus::Cancelled);
    store.save_status(&cancelled, &[], 0).await.unwrap();
    assert!(store
        .reopen_done(&reopened_with(other.id), &[])
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        store.get_task(&other.id).await.unwrap().unwrap().status,
        TaskStatus::Cancelled
    );
}

fn reopened_with(id: TaskId) -> Task {
    let mut t = Task::new("x", "");
    t.id = id;
    t.set_status(TaskStatus::Open);
    t
}

#[tokio::test]
async fn envelope_queries_pick_comments_and_status_notes_beyond_turn_logs() {
    let store = store().await;
    let item = insert(&store, task("上下文")).await;
    let s = session();

    store
        .append_log(&TaskLog::comment(item.id, LogAuthor::Human, "第一条评论"))
        .await
        .unwrap();
    let st = store
        .append_log(&TaskLog::status(
            item.id,
            LogAuthor::Agent,
            "blocked:human",
            "卡在凭证",
        ))
        .await
        .unwrap();
    store
        .append_log(&TaskLog::status(item.id, LogAuthor::System, "open", ""))
        .await
        .unwrap();
    // 60 条轮次与空 note 日志，足以把混合窗口（50 条）里的评论与状态说明挤光。
    for _ in 0..60 {
        store
            .append_log(&TaskLog::turn_started(item.id, s.clone()))
            .await
            .unwrap();
    }

    let comments = store.list_comments(&item.id, 6).await.unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].body, "第一条评论");

    let note = store
        .last_status_note(&item.id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(note.seq, st);
    assert_eq!(note.body, "卡在凭证");
    assert!(
        store
            .last_status_note(&item.id, Some(st))
            .await
            .unwrap()
            .is_none(),
        "排除触发 seq 后没有更早的非空状态说明"
    );
}

#[tokio::test]
async fn activity_and_order_prefer_non_turn_logs() {
    let store = store().await;
    let now = Utc::now();
    let mut a0 = task("先交付后关轮");
    a0.updated_at = now - chrono::Duration::minutes(30);
    let a = insert(&store, a0).await;
    let mut b0 = task("只有轮次的新卡");
    b0.updated_at = now - chrono::Duration::minutes(10);
    let b = insert(&store, b0).await;

    let mut st = TaskLog::status(a.id, LogAuthor::Agent, "review", "交付说明 v1");
    st.created_at = now - chrono::Duration::minutes(5);
    store.append_log(&st).await.unwrap();
    let mut ts = TaskLog::turn_started(a.id, session());
    ts.created_at = now - chrono::Duration::minutes(2);
    let ts_seq = store.append_log(&ts).await.unwrap();

    let map = store.activity(&[a.id, b.id]).await.unwrap();
    let a_act = &map[&a.id];
    assert_eq!(
        a_act.last.kind,
        LogKind::Status,
        "预览不被 turn_started 盖掉"
    );
    assert_eq!(a_act.last.body, "交付说明 v1");
    assert_eq!(
        a_act.last_turn,
        Some(LogKind::TurnStarted),
        "last_turn 仍反映轮次状态"
    );

    // 补上 turn_ended（更晚），预览仍保持交付说明，排序也不被收尾时间顶动。
    store.close_turn(&a.id, ts_seq, "completed").await.unwrap();
    let map = store.activity(&[a.id, b.id]).await.unwrap();
    assert_eq!(map[&a.id].last.body, "交付说明 v1");
    assert_eq!(map[&a.id].last_turn, Some(LogKind::TurnEnded));

    // b 在 now-10 分钟建（updated_at），a 的非轮次动静在 now-5 分钟：
    // 即使 a 的轮次日志更新，a 仍应排在 b 前面；只有轮次日志的任务回退到 updated_at。
    let listed = store
        .list_tasks(&TaskFilter {
            limit: 10,
            ..TaskFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(
        listed.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![a.id, b.id]
    );
}

#[tokio::test]
async fn open_turn_session_survives_reassign_until_turn_closes() {
    let store = store().await;
    let old_s = session();
    let new_s = session();
    let mut item = task("改绑");
    item.session_id = Some(old_s.clone());
    let item = insert(&store, item).await;

    let turn_seq = store
        .append_log(&TaskLog::turn_started(item.id, old_s.clone()))
        .await
        .unwrap();

    let mut moved = item.clone();
    moved.session_id = Some(new_s.clone());
    store.save_session(&moved, &[]).await.unwrap();

    assert!(store
        .has_open_turn_for_session(&item.id, &[old_s.clone()])
        .await
        .unwrap());
    assert!(!store
        .has_open_turn_for_session(&item.id, &[new_s])
        .await
        .unwrap());
    assert!(!store
        .has_open_turn_for_session(&item.id, &[])
        .await
        .unwrap());

    store
        .close_turn(&item.id, turn_seq, "completed")
        .await
        .unwrap();
    assert!(!store
        .has_open_turn_for_session(&item.id, &[old_s])
        .await
        .unwrap());
}

#[tokio::test]
async fn system_note_comments_stay_in_timeline_but_not_cas_comments_or_recency() {
    let store = store().await;
    let first = insert(&store, task("甲")).await;
    let second = insert(&store, task("乙")).await;

    store
        .append_log(&TaskLog::comment(first.id, LogAuthor::Human, "甲的人评论"))
        .await
        .unwrap();
    let expected = store.max_activity_seq(&first.id).await.unwrap();
    let before_list = store.list_tasks(&TaskFilter::default()).await.unwrap();
    assert_eq!(before_list[0].id, first.id, "刚有人评论的甲排在最前");

    // 内核 System 说明评论：seq 自增但不推进 CAS 水位、不进评论窗口、不顶榜。
    store
        .append_log(&TaskLog::comment(
            first.id,
            LogAuthor::System,
            "本次状态回报未推送给任何会话（测试说明）",
        ))
        .await
        .unwrap();
    assert_eq!(store.max_activity_seq(&first.id).await.unwrap(), expected);

    // 用系统说明前的 expected_seq 做 CAS 状态写入不应误报冲突。
    let mut review = first.clone();
    review.set_status(TaskStatus::Review);
    let saved = store
        .save_status(
            &review,
            &[TaskLog::status(first.id, LogAuthor::Agent, "review", "")],
            expected,
        )
        .await
        .unwrap();
    assert!(saved.is_some(), "System 说明不阻塞并发 CAS");

    let comments = store.list_comments(&first.id, 10).await.unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].body, "甲的人评论");
    let timeline = store.list_log(&first.id, 20).await.unwrap();
    assert!(
        timeline
            .iter()
            .any(|e| e.author == LogAuthor::System && e.body.contains("测试说明")),
        "System 说明仍在完整时间线可见"
    );

    // 乙刚有人评论：甲即使刚落了 System 说明，也不能靠它压过乙。
    store
        .append_log(&TaskLog::comment(second.id, LogAuthor::Human, "乙刚说的"))
        .await
        .unwrap();
    let after_list = store.list_tasks(&TaskFilter::default()).await.unwrap();
    assert_eq!(after_list[0].id, second.id);
    let acts = store.activity(&[first.id, second.id]).await.unwrap();
    let last = &acts.get(&first.id).expect("activity of first").last;
    assert!(
        last.kind == LogKind::Status && last.reason.as_deref() == Some("review"),
        "列表最近动静取 status 记录而非 System 说明: {last:?}"
    );
}
