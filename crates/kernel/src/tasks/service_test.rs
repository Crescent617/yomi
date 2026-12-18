use super::*;
use crate::agent::AgentInput;
use crate::comms::input_bus::InputBus;
use crate::notification::NotificationBus;
use crate::storage::migrations::run_migrations;
use crate::storage::{
    BlockedOn, LogAuthor, LogKind, SqliteSessionStore, SqliteTaskStore, TaskFilter, TaskStatus,
};
use crate::types::{ContentBlock, InputOrigin};
use chrono::Utc;
use sqlx::sqlite::SqlitePoolOptions;
use std::sync::Arc;

/// 内存活跃轮次 mock：对齐 `Conductor` 一个会话同一时刻只持有一个轮次。
#[derive(Default)]
pub(super) struct MockRuntime {
    active: std::sync::Mutex<
        std::collections::HashMap<
            crate::types::SessionId,
            (crate::types::TaskId, chrono::DateTime<Utc>),
        >,
    >,
}

impl MockRuntime {
    fn start(&self, task_id: crate::types::TaskId, session: crate::types::SessionId) {
        self.active
            .lock()
            .unwrap()
            .insert(session, (task_id, Utc::now()));
    }

    fn stop(&self, session: &crate::types::SessionId) {
        self.active.lock().unwrap().remove(session);
    }
}

#[async_trait::async_trait]
impl crate::tasks::TaskRuntime for MockRuntime {
    fn active_turns(
        &self,
    ) -> Vec<(
        crate::types::TaskId,
        crate::types::SessionId,
        chrono::DateTime<Utc>,
    )> {
        self.active
            .lock()
            .unwrap()
            .iter()
            .map(|(sid, (tid, since))| (*tid, sid.clone(), *since))
            .collect()
    }

    fn running_task_of(
        &self,
        session_id: &crate::types::SessionId,
    ) -> Option<crate::types::TaskId> {
        self.active
            .lock()
            .unwrap()
            .get(session_id)
            .map(|(tid, _)| *tid)
    }

    async fn cancel_targets(&self, task_id: &crate::types::TaskId) -> Vec<crate::types::SessionId> {
        self.active_turns()
            .into_iter()
            .filter(|(tid, _, _)| tid == task_id)
            .map(|(_, sid, _)| sid)
            .collect()
    }
}

pub(super) struct Harness {
    pub(super) service: Arc<TaskService>,
    /// 输入的订阅端（看投递了什么）。
    pub(super) subscriber: crate::comms::input_bus::InputBusSubscriber,
    pub(super) sessions: Arc<dyn crate::storage::SessionStore>,
    pub(super) input_bus: Arc<InputBus>,
    pub(super) notifications: Arc<NotificationBus>,
    pub(super) runtime: Arc<MockRuntime>,
}

impl Harness {
    pub(super) async fn new() -> Self {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        run_migrations(&pool).await.unwrap();
        let task_store = Arc::new(SqliteTaskStore::new(pool.clone()));
        let sessions: Arc<dyn crate::storage::SessionStore> =
            Arc::new(SqliteSessionStore::new(pool));
        let input_bus = InputBus::new();
        let subscriber = input_bus.subscribe_all();
        let notifications = Arc::new(NotificationBus::new());
        let service = TaskService::new(
            task_store,
            Arc::clone(&sessions),
            Arc::clone(&input_bus),
            Arc::clone(&notifications),
        );
        let runtime = Arc::new(MockRuntime::default());
        service.set_runtime(runtime.clone());
        Self {
            service,
            subscriber,
            sessions,
            input_bus,
            notifications,
            runtime,
        }
    }

    /// 模拟 agent 取走输入开轮：记历史 `turn_started` + 认领内存轮次。
    pub(super) async fn start_turn(
        &self,
        id: &crate::types::TaskId,
        session: &crate::types::SessionId,
    ) -> i64 {
        let seq = self.service.record_turn_started(id, session).await.unwrap();
        self.runtime.start(*id, session.clone());
        seq
    }

    /// 模拟 `Stopped` 收尾：收口历史轮次 + 释放内存轮次。
    pub(super) async fn end_turn(
        &self,
        id: &crate::types::TaskId,
        session: &crate::types::SessionId,
        seq: i64,
        reason: &str,
    ) {
        self.service
            .record_turn_ended(id, seq, reason)
            .await
            .unwrap();
        self.runtime.stop(session);
    }

    /// 建一个空会话（`assign --session` 的目标）。
    pub(super) async fn seed_session(&self) -> crate::types::SessionId {
        let id = crate::types::SessionId::new();
        self.sessions
            .create(crate::storage::NewSession::new(id.clone()))
            .await
            .unwrap();
        id
    }

    pub(super) async fn new_task(&self, title: &str) -> crate::storage::Task {
        self.service
            .create(NewTask {
                title: title.into(),
                body: "正文".into(),
                ..Default::default()
            })
            .await
            .unwrap()
    }

    /// 取一条投递的输入（不阻塞过久：没人投就是 None）。
    pub(super) async fn next_input(
        &mut self,
    ) -> Option<(crate::types::SessionId, crate::agent::AgentInput)> {
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            self.subscriber.recv(),
        )
        .await
        .ok()
        .flatten()
    }

    pub(super) async fn log(&self, id: &crate::types::TaskId) -> Vec<crate::storage::TaskLog> {
        self.service.show(id).await.unwrap().log
    }
}

pub(super) fn text_of(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

pub(super) fn agent_caller() -> Caller {
    Caller {
        session_id: None,
        fallback_author: Some(LogAuthor::Agent),
    }
}

fn agent_comment(body: impl Into<String>) -> CommentInput {
    CommentInput {
        body: body.into(),
        caller: agent_caller(),
    }
}

#[tokio::test]
async fn human_comment_logs_and_delivers_with_task_origin() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;

    h.service.comment(&task.id, "先看这个").await.unwrap();

    let (session_id, input) = h.next_input().await.expect("评论应被投递");
    let crate::agent::AgentInput::Steer { content, origin } = input else {
        panic!("expected steer input");
    };
    assert_eq!(
        origin,
        Some(InputOrigin::Task {
            task_id: task.id,
            turn_seq: None,
        })
    );
    let text = text_of(&content);
    assert!(text.contains("[task"), "信封带任务身份: {text}");
    assert!(text.contains("先看这个"), "信封带最近评论: {text}");
    assert!(
        text.contains("yomi task status review"),
        "信封带验收命令: {text}"
    );

    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.session_id.as_ref(), Some(&session_id));
    assert_eq!(detail.log.len(), 1);
    assert_eq!(detail.log[0].kind, LogKind::Comment);
    assert_eq!(detail.log[0].body, "先看这个");
}

#[tokio::test]
async fn agent_comment_is_logged_without_delivery() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;

    h.service
        .comment(&task.id, agent_comment("跑完一半"))
        .await
        .unwrap();

    assert!(h.next_input().await.is_none(), "agent 自己写的评论只记账");
    assert_eq!(h.log(&task.id).await[0].author, LogAuthor::Agent);
}

#[tokio::test]
async fn comment_on_terminal_task_is_text_only() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap();

    h.service.comment(&task.id, "补一句").await.unwrap();
    assert!(h.next_input().await.is_none(), "终态任务不唤醒");
    let log = h.log(&task.id).await;
    assert_eq!(log[0].body, "补一句");
}

#[tokio::test]
async fn human_comment_reopens_blocked_task() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service
        .status(
            &task.id,
            StatusChange::Blocked {
                on: BlockedOn::Human,
                reason: Some("选 A 还是 B".into()),
            },
            agent_caller(),
        )
        .await
        .unwrap();

    let reopened = h.service.comment(&task.id, "选 A").await.unwrap();
    assert_eq!(reopened.status, TaskStatus::Open);
    assert!(reopened.blocked_on.is_none());

    // 评论 + 自动解封的日志 + 投递。
    let kinds: Vec<_> = h.log(&task.id).await.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        vec![LogKind::Status, LogKind::Comment, LogKind::Status],
        "新 → 旧：自动解封、评论、原先的 blocked"
    );
    assert!(h.next_input().await.is_some());
}

#[tokio::test]
async fn done_closes_task_and_stops_running_turn() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service.comment(&task.id, "开工").await.unwrap();
    let (session_id, _) = h.next_input().await.unwrap();
    let turn = h.start_turn(&task.id, &session_id).await;

    h.service
        .status(
            &task.id,
            StatusChange::Done {
                note: Some("做完了".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();

    let (cancelled_session, input) = h.next_input().await.expect("结案应停掉这一轮");
    assert_eq!(cancelled_session, session_id);
    assert!(matches!(
        input,
        crate::agent::AgentInput::CancelTask { task_id } if task_id == task.id
    ));

    // 内存轮次尚未释放（agent 还在收尾）时仍算在跑；释放后即不在跑。
    assert!(h.service.show(&task.id).await.unwrap().running);
    h.end_turn(&task.id, &session_id, turn, "cancelled").await;

    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Done);
    assert!(detail.task.closed_at.is_some());
    assert!(!detail.running);
    let last = detail
        .log
        .iter()
        .find(|entry| entry.kind == LogKind::Status)
        .expect("状态日志");
    assert_eq!(last.reason.as_deref(), Some("done"));
    assert_eq!(last.body, "做完了");
}

#[tokio::test]
async fn closing_stops_the_turn_in_the_session_it_runs_in() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service.comment(&task.id, "开工").await.unwrap();
    let (old_session, _) = h.next_input().await.unwrap();
    h.start_turn(&task.id, &old_session).await;

    // 换绑到另一个会话：正在跑的那一轮还在旧会话里。
    let new_session = h.seed_session().await;
    h.service
        .assign(
            &task.id,
            AssignTarget::Session(new_session.clone()),
            Caller::default(),
        )
        .await
        .unwrap();

    h.service
        .status(
            &task.id,
            StatusChange::Cancelled { note: None },
            Caller::default(),
        )
        .await
        .unwrap();

    let (stopped, input) = h.next_input().await.expect("停的是旧会话上的那一轮");
    assert_eq!(
        stopped, old_session,
        "按内存活跃轮次所在会话停，不看当前绑定"
    );
    assert!(matches!(
        input,
        crate::agent::AgentInput::CancelTask { task_id } if task_id == task.id
    ));
    // 当前绑定会话也收到定向撤回（清掉可能还在排队的本任务信封）。
    let (bound, input) = h.next_input().await.expect("绑定会话也撤回本任务排队信封");
    assert_eq!(bound, new_session);
    assert!(matches!(
        input,
        crate::agent::AgentInput::CancelTask { task_id } if task_id == task.id
    ));
}

#[tokio::test]
async fn a_closed_task_does_not_start_a_new_turn() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap();

    let session = h.seed_session().await;
    assert!(
        h.service
            .record_turn_started(&task.id, &session)
            .await
            .is_err(),
        "结案的任务不该再记新的一轮"
    );
}

#[tokio::test]
async fn review_is_non_terminal_and_human_comment_reopens_it() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service.comment(&task.id, "开工").await.unwrap();
    let (session, _) = h.next_input().await.unwrap();
    h.start_turn(&task.id, &session).await;

    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("第一阶段完成".into()),
            },
            Caller::from_session(Some(session.clone())),
        )
        .await
        .unwrap();
    let reviewing = h.service.show(&task.id).await.unwrap().task;
    assert_eq!(reviewing.status, TaskStatus::Review);
    assert!(reviewing.closed_at.is_none());
    assert!(
        h.next_input().await.is_none(),
        "没有 owner 会话时 review 不发 Steer"
    );

    h.service.comment(&task.id, "继续改按钮").await.unwrap();
    let reopened = h.service.show(&task.id).await.unwrap().task;
    assert_eq!(reopened.status, TaskStatus::Open);
    let (sid, input) = h.next_input().await.expect("review 评论应投给执行方");
    assert_eq!(sid, session);
    let AgentInput::Steer { content, origin } = input else {
        panic!("expected Steer input");
    };
    assert!(matches!(
        origin,
        Some(InputOrigin::Task { task_id, .. }) if task_id == task.id
    ));
    assert!(text_of(&content).contains("继续改按钮"));
    let log = h.service.show(&task.id).await.unwrap().log;
    assert!(
        log.iter()
            .any(|entry| entry.kind == LogKind::Status && entry.reason.as_deref() == Some("open")),
        "review 评论解封要留一条 status open 日志"
    );
}

#[tokio::test]
async fn review_blocks_a_stale_turn_until_reopened() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service.comment(&task.id, "开工").await.unwrap();
    let (session, _) = h.next_input().await.unwrap();
    h.start_turn(&task.id, &session).await;

    h.service
        .status(
            &task.id,
            StatusChange::Review { note: None },
            Caller::from_session(Some(session.clone())),
        )
        .await
        .unwrap();

    let err = h
        .service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("in review"), "{err}");
    let tracker = h.service.tracker();
    assert_eq!(
        tracker.turn_started(&task.id, &session).await,
        crate::tasks::TurnStart::Closed
    );

    h.service.comment(&task.id, "继续").await.unwrap();
    assert!(matches!(
        tracker.turn_started(&task.id, &session).await,
        crate::tasks::TurnStart::Started(_)
    ));
}

#[tokio::test]
async fn open_only_applies_to_blocked_tasks() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Open { note: None },
            Caller::default(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("only blocked"), "got: {err}");
}

#[tokio::test]
async fn agent_declaring_done_does_not_cancel_its_own_turn() {
    let mut h = Harness::new().await;
    let session_id = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "巡检".into(),
            body: "正文".into(),
            session_id: Some(session_id.clone()),
            caller: Caller::from_session(Some(session_id.clone())),
            ..Default::default()
        })
        .await
        .unwrap();
    h.service.comment(&task.id, "开工").await.unwrap();
    h.next_input().await.unwrap();
    h.start_turn(&task.id, &session_id).await;

    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(session_id)),
        )
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "agent 自己收尾不该收到 Cancel"
    );
}

#[tokio::test]
async fn terminal_task_rejects_status_changes() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service
        .status(
            &task.id,
            StatusChange::Cancelled { note: None },
            Caller::default(),
        )
        .await
        .unwrap();
    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already"), "got: {err}");
}

#[tokio::test]
async fn turn_ended_is_idempotent_and_clears_running() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    let session = crate::types::SessionId::new();

    let turn = h.start_turn(&task.id, &session).await;
    assert!(h.service.show(&task.id).await.unwrap().running);

    h.end_turn(&task.id, &session, turn, "completed").await;
    h.service
        .record_turn_ended(&task.id, turn, "completed")
        .await
        .unwrap();

    let detail = h.service.show(&task.id).await.unwrap();
    assert!(!detail.running);
    assert_eq!(detail.turns, 1);
    assert_eq!(
        detail
            .log
            .iter()
            .filter(|e| e.kind == LogKind::TurnEnded)
            .count(),
        1,
        "重复上报不会写出第二条"
    );
}

#[tokio::test]
async fn reconcile_closes_turns_older_than_startup() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    let session = crate::types::SessionId::new();
    h.service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();

    // 用「未来」做分界：这条轮次在启动之前就开始了。
    let closed = h
        .service
        .reconcile(chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(closed, 1);
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.log[0].reason.as_deref(), Some("shutdown"));

    // 已经收口的不再重复结。
    assert_eq!(
        h.service
            .reconcile(chrono::Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn list_marks_running_from_live_runtime_only() {
    let h = Harness::new().await;
    let idle = h.new_task("闲着").await;
    let waiting = h.new_task("等人").await;
    h.service
        .status(
            &waiting.id,
            StatusChange::Blocked {
                on: BlockedOn::Human,
                reason: None,
            },
            agent_caller(),
        )
        .await
        .unwrap();
    let session = crate::types::SessionId::new();
    assert!(matches!(
        h.service.turn_started(&idle.id, &session).await,
        crate::tasks::TurnStart::Started(Some(_))
    ));
    // 只写历史 `turn_started` 不算在跑；内存认领后才算。
    assert!(
        !h.service
            .list(&TaskFilter::default())
            .await
            .unwrap()
            .iter()
            .find(|row| row.task.id == idle.id)
            .unwrap()
            .running
    );

    h.runtime.start(idle.id, session.clone());
    let all = h.service.list(&TaskFilter::default()).await.unwrap();
    let running = all.iter().find(|row| row.task.id == idle.id).unwrap();
    assert!(running.running);
    assert!(running.running_since.is_some());
    let blocked = all.iter().find(|row| row.task.id == waiting.id).unwrap();
    assert!(!blocked.running);

    // 内存轮次释放（如 daemon 重启后活跃表清空）即不在跑，不等历史轮次收口。
    h.runtime.stop(&session);
    assert!(
        !h.service.show(&idle.id).await.unwrap().running,
        "running 只看内存活跃轮次，不看未收口的 turn_started"
    );
}

#[tokio::test]
async fn running_tasks_of_session_reads_live_turn() {
    let h = Harness::new().await;
    let session = h.seed_session().await;
    let first = h.new_task("一").await;
    let second = h.new_task("二").await;

    assert!(h
        .service
        .running_tasks_of(&session)
        .await
        .unwrap()
        .is_empty());
    let turn = h.start_turn(&first.id, &session).await;
    assert_eq!(
        h.service.running_tasks_of(&session).await.unwrap(),
        vec![first.id]
    );
    assert_eq!(
        h.service.current(&session).await.unwrap().unwrap().running,
        vec![first.id]
    );

    // 一个会话同一时刻只跑一轮：切到第二件后只报当前那件，收口后为空。
    h.runtime.start(second.id, session.clone());
    assert_eq!(
        h.service.running_tasks_of(&session).await.unwrap(),
        vec![second.id]
    );
    h.end_turn(&first.id, &session, turn, "completed").await;
    assert!(h
        .service
        .running_tasks_of(&session)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn empty_comment_is_rejected() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    assert!(h.service.comment(&task.id, "   ").await.is_err());
}

#[tokio::test]
async fn human_done_stops_the_turn_even_after_agent_commented() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service.comment(&task.id, "开工").await.unwrap();
    let (session_id, _) = h.next_input().await.unwrap();
    h.start_turn(&task.id, &session_id).await;
    // 轮内 agent 写了一条评论：最后一条日志不再是轮次日志。
    h.service
        .comment(&task.id, agent_comment("正在跑"))
        .await
        .unwrap();

    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap();

    let (target, input) = h.next_input().await.expect("人结案应当停掉这一轮");
    assert_eq!(target, session_id);
    assert!(matches!(
        input,
        crate::agent::AgentInput::CancelTask { task_id } if task_id == task.id
    ));
}

#[tokio::test]
async fn list_orders_by_last_activity_not_by_status_update() {
    let h = Harness::new().await;
    let older = h.new_task("先说过的").await;
    let newer = h.new_task("后来建的").await;

    // 第二条任务只是更晚建出来，但第一条刚有人说过话：列表要按动静排。
    h.service
        .comment(&older.id, agent_comment("刚更新过"))
        .await
        .unwrap();

    let all = h.service.list(&TaskFilter::default()).await.unwrap();
    let ids: Vec<_> = all.iter().map(|row| row.task.id.clone()).collect();
    assert_eq!(ids, vec![older.id.clone(), newer.id.clone()]);
}

#[tokio::test]
async fn update_rewrites_title_and_body_and_logs_what_changed() {
    let mut h = Harness::new().await;
    let task = h.new_task("旧标题").await;

    let updated = h
        .service
        .update(
            &task.id,
            TaskEdit {
                title: Some("  新标题  ".into()),
                body: Some("新的正文".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(updated.title, "新标题", "两头的空白去掉");
    assert_eq!(updated.body, "新的正文");
    assert_eq!(updated.status, TaskStatus::Open, "改文档不动状态");

    let log = h.log(&task.id).await;
    let last = &log[0];
    assert_eq!(last.kind, LogKind::Edit);
    assert_eq!(last.reason.as_deref(), Some("title, body"));
    assert_eq!(last.author, LogAuthor::Human);
    assert!(h.next_input().await.is_none(), "改文档不投递");
}

#[tokio::test]
async fn update_rejects_empty_title_and_no_op_edits() {
    let h = Harness::new().await;
    let task = h.new_task("标题").await;

    let empty = h
        .service
        .update(
            &task.id,
            TaskEdit {
                title: Some("   ".into()),
                body: None,
            },
            Caller::default(),
        )
        .await
        .unwrap_err();
    assert!(empty.to_string().contains("title must not be empty"));

    // 只给同样的值：什么都不用写，也就不该留一条空日志。
    let same = h
        .service
        .update(
            &task.id,
            TaskEdit {
                title: Some("标题".into()),
                body: Some("正文".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap_err();
    assert!(same.to_string().contains("nothing to update"));
    assert!(h.log(&task.id).await.is_empty());
}

#[tokio::test]
async fn update_works_on_a_closed_task() {
    let h = Harness::new().await;
    let task = h.new_task("写错的标题").await;
    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap();

    let updated = h
        .service
        .update(
            &task.id,
            TaskEdit {
                title: Some("改对的标题".into()),
                body: None,
            },
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(updated.title, "改对的标题");
    assert_eq!(updated.status, TaskStatus::Done, "结案状态不变");
}

#[tokio::test]
async fn assign_moves_the_task_without_delivering() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    let session = h.seed_session().await;

    let moved = h
        .service
        .assign(
            &task.id,
            AssignTarget::Session(session.clone()),
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(moved.session_id, Some(session.clone()));
    assert!(h.next_input().await.is_none(), "改绑不该顺手派活");

    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.log[0].kind, LogKind::Assign);
    assert_eq!(detail.log[0].session_id.as_ref(), Some(&session));

    // 换绑到不存在的会话要报错，且不改动。
    let err = h
        .service
        .assign(
            &task.id,
            AssignTarget::Session(crate::types::SessionId::new()),
            Caller::default(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not exist"), "got: {err}");
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.session_id,
        Some(session),
        "失败的改绑不该动绑定"
    );
}

#[tokio::test]
async fn assign_to_new_session_creates_one() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    assert!(task.session_id.is_none());

    let moved = h
        .service
        .assign(&task.id, AssignTarget::New, Caller::default())
        .await
        .unwrap();
    assert!(moved.session_id.is_some(), "应当按模板建一个新会话");
}

#[tokio::test]
async fn assign_rejects_terminal_tasks() {
    let h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap();
    let err = h
        .service
        .assign(&task.id, AssignTarget::New, Caller::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already"), "got: {err}");
}

#[tokio::test]
async fn assign_and_set_owner_change_only_their_own_session_field() {
    let mut h = Harness::new().await;
    let owner = h.seed_session().await;
    let first = h.seed_session().await;
    let second = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "跨会话跟进".into(),
            session_id: Some(first.clone()),
            owner_session_id: Some(owner.clone()),
            ..Default::default()
        })
        .await
        .unwrap();

    let moved = h
        .service
        .assign(
            &task.id,
            AssignTarget::Session(second.clone()),
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(moved.session_id, Some(second.clone()));
    assert_eq!(
        moved.owner_session_id,
        Some(owner.clone()),
        "assign 不动 owner"
    );

    let transferred = h
        .service
        .set_owner(&task.id, Some(first.clone()), Caller::default())
        .await
        .unwrap();
    assert_eq!(
        transferred.session_id,
        Some(second.clone()),
        "转让不动执行会话"
    );
    assert_eq!(transferred.status, TaskStatus::Open);
    assert!(h.next_input().await.is_none(), "assign / transfer 都不投递");

    // 待验收（review）是非终态：可以转让 owner，且转让不改状态。
    h.service
        .status(
            &task.id,
            StatusChange::Review { note: None },
            Caller::default(),
        )
        .await
        .unwrap();
    let in_review = h
        .service
        .set_owner(&task.id, None, Caller::default())
        .await
        .unwrap();
    assert_eq!(in_review.status, TaskStatus::Review);
    assert_eq!(in_review.owner_session_id, None, "--clear 恢复跟随 creator");

    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap();
    let err = h
        .service
        .set_owner(&task.id, None, Caller::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already done"), "got: {err}");

    // create --owner 指向不存在的会话时直接报错。
    let bad = h
        .service
        .create(NewTask {
            title: "坏 owner".into(),
            owner_session_id: Some(crate::types::SessionId::new()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(bad.to_string().contains("does not exist"), "got: {bad}");
}

#[tokio::test]
async fn a_deleted_session_is_replaced_on_the_next_delivery() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service.comment(&task.id, "开工").await.unwrap();
    let (first_session, _) = h.next_input().await.unwrap();

    // 会话被回收：下一次投递不能卡死在「会话没了」，要按模板另建并改绑。
    h.sessions.delete(&first_session).await.unwrap();
    h.service.comment(&task.id, "还在吗").await.unwrap();

    let (second_session, _) = h.next_input().await.expect("改绑到新会话后照常投递");
    assert_ne!(second_session, first_session);
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.session_id.as_ref(), Some(&second_session));
    assert_eq!(detail.log[0].kind, LogKind::Assign, "改绑要留下一条日志");
    assert_eq!(detail.log[0].author, LogAuthor::System);
}

#[tokio::test]
async fn show_lists_child_tasks() {
    let h = Harness::new().await;
    let parent = h.new_task("父").await;
    let child = h
        .service
        .create(NewTask {
            title: "子".into(),
            parent_id: Some(parent.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(child.depth, 1);

    let detail = h.service.show(&parent.id).await.unwrap();
    assert_eq!(
        detail
            .children
            .iter()
            .map(|task| task.id)
            .collect::<Vec<_>>(),
        vec![child.id]
    );
}

#[tokio::test]
async fn subtasks_stop_at_the_depth_limit() {
    let h = Harness::new().await;
    let root = h.new_task("根").await;
    let first = h
        .service
        .create(NewTask {
            title: "一".into(),
            parent_id: Some(root.id),
            ..Default::default()
        })
        .await
        .unwrap();
    let second = h
        .service
        .create(NewTask {
            title: "二".into(),
            parent_id: Some(first.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(second.depth, 2);

    let err = h
        .service
        .create(NewTask {
            title: "三".into(),
            parent_id: Some(second.id),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("depth limit"), "got: {err}");
}

#[tokio::test]
async fn envelope_keeps_the_trigger_apart_and_names_the_previous_outcome() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service.comment(&task.id, "第一句").await.unwrap();
    let (session, _) = h.next_input().await.unwrap();
    let turn = h
        .service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();
    h.service
        .record_turn_ended(&task.id, turn, "failed")
        .await
        .unwrap();

    h.service.comment(&task.id, "第二句").await.unwrap();
    let (_, input) = h.next_input().await.unwrap();
    let crate::agent::AgentInput::Steer { content, .. } = input else {
        panic!("expected steer input");
    };
    let text = text_of(&content);

    assert!(text.contains("这一轮的输入"), "当前这条单独列");
    assert!(text.contains("第二句"));
    assert!(text.contains("更早的评论（旧 → 新）"));
    assert!(text.contains("第一句"));
    assert!(
        text.contains("上一轮结束于：failed（轮次结局，不是任务结案）"),
        "轮次结局不能被读成任务结案: {text}"
    );
    assert!(text.contains("--on human --reason"));
    assert!(
        text.contains("human / dependency / environment"),
        "取值的说明还在，只是不再写成 shell 管道的形状"
    );
}

#[tokio::test]
async fn envelope_carries_explicit_task_id_commands() {
    let mut h = Harness::new().await;
    let task = h.new_task("查天气").await;
    h.service
        .comment(&task.id, "查一下明天的天气")
        .await
        .unwrap();
    let (_, input) = h.next_input().await.unwrap();
    let crate::agent::AgentInput::Steer { content, .. } = input else {
        panic!("expected steer input");
    };
    let text = text_of(&content);

    assert!(
        text.contains(&format!("yomi task status review {} --note", task.id)),
        "验收命令带任务编号，同会话多任务不歧义: {text}"
    );
    assert!(
        text.contains(&format!("yomi task status blocked {}", task.id)),
        "阻塞命令同样带编号: {text}"
    );
    assert!(
        !text.contains(&format!("yomi task status done {}", task.id)),
        "普通执行方的信封不提供 done 命令: {text}"
    );
    assert!(
        text.contains(&format!("yomi task comment {}", task.id)),
        "信封给出联系发起方的评论命令: {text}"
    );
    assert!(
        text.contains("yomi task list --session --active"),
        "信封附同会话待办查询: {text}"
    );
    assert!(text.contains("交付内容与验证结果"), "{text}");
}

#[tokio::test]
async fn text_limits_keep_the_ledger_to_pointers() {
    let h = Harness::new().await;

    // 刚好到限写得进去：上限是「超过才报错」，不是「到了就报错」。
    let task = h
        .service
        .create(NewTask {
            title: "标".repeat(TITLE_MAX_CHARS),
            body: "文".repeat(BODY_MAX_CHARS),
            ..Default::default()
        })
        .await
        .unwrap();

    let long_title = h
        .service
        .create(NewTask {
            title: "标".repeat(TITLE_MAX_CHARS + 1),
            ..Default::default()
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        long_title.contains("title is 61 characters (limit 60)"),
        "{long_title}"
    );
    assert!(long_title.contains("file"), "报错要指向文件：{long_title}");

    let long_body = h
        .service
        .create(NewTask {
            title: "标题".into(),
            body: "文".repeat(BODY_MAX_CHARS + 1),
            ..Default::default()
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        long_body.contains("body is 801 characters (limit 800)"),
        "{long_body}"
    );

    let long_comment = h
        .service
        .comment(&task.id, "评".repeat(COMMENT_MAX_CHARS + 1))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        long_comment.contains("comment is 2001 characters (limit 2000)"),
        "{long_comment}"
    );

    // update 与 create 走同一处校验：改文档也绕不过去。
    let long_edit = h
        .service
        .update(
            &task.id,
            TaskEdit {
                title: None,
                body: Some("文".repeat(BODY_MAX_CHARS + 1)),
            },
            Caller::default(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(long_edit.contains("limit 800"), "{long_edit}");
    assert_eq!(h.log(&task.id).await.len(), 0, "被拒的改动不留日志");
}

#[tokio::test]
async fn envelope_collapses_multiline_history_to_one_line() {
    let mut h = Harness::new().await;
    let task = h.new_task("巡检").await;
    h.service
        .comment(&task.id, "第一行\n第二行\n\n第三行")
        .await
        .unwrap();
    h.next_input().await.unwrap();

    h.service.comment(&task.id, "接着说").await.unwrap();
    let (_, input) = h.next_input().await.unwrap();
    let crate::agent::AgentInput::Steer { content, .. } = input else {
        panic!("expected steer input");
    };
    let text = text_of(&content);

    assert!(
        text.contains("人：第一行 第二行 第三行"),
        "历史评论压成一行，别把列表的破折号打断: {text}"
    );
}

#[tokio::test]
async fn show_marks_a_truncated_log() {
    let h = Harness::new().await;
    let task = h.new_task("长日志").await;
    // 内核的详情窗口是 200 条：写满再多写一条，才该说「还有更早的」。
    for i in 0..201 {
        h.service
            .comment(&task.id, agent_comment(format!("第 {i} 条")))
            .await
            .unwrap();
    }
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.log.len(), 200, "窗口内只带回 200 条");
    assert!(detail.log_truncated, "超出窗口要标记截断");

    let short = h.new_task("短日志").await;
    h.service
        .comment(&short.id, agent_comment("一条"))
        .await
        .unwrap();
    let detail = h.service.show(&short.id).await.unwrap();
    assert!(!detail.log_truncated, "没超出窗口不能说截断");
}
