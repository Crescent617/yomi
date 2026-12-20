use super::notify_tests::assert_steer_to;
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
    pub(super) fn start(&self, task_id: crate::types::TaskId, session: crate::types::SessionId) {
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
    pub(super) config_store: crate::config::ConfigStore,
}

async fn config_store_with(level: crate::permission::Level) -> crate::config::ConfigStore {
    let config = crate::config::Config {
        auto_approve: level,
        ..Default::default()
    };
    crate::config::ConfigStore::new(
        crate::config::derive(&config).await,
        std::path::PathBuf::from("config.toml"),
    )
}

impl Harness {
    pub(super) async fn new() -> Self {
        Self::with_custom_store(|inner| inner).await
    }

    pub(super) async fn with_custom_store<S, F>(wrap: F) -> Self
    where
        S: crate::storage::task::TaskStore + 'static,
        F: FnOnce(Arc<SqliteTaskStore>) -> Arc<S>,
    {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        run_migrations(&pool).await.unwrap();
        let inner = Arc::new(SqliteTaskStore::new(pool.clone()));
        let task_store: Arc<dyn crate::storage::task::TaskStore> = wrap(inner);
        let sessions: Arc<dyn crate::storage::SessionStore> =
            Arc::new(SqliteSessionStore::new(pool));
        let input_bus = InputBus::new();
        let subscriber = input_bus.subscribe_all();
        let notifications = Arc::new(NotificationBus::new());
        let config_store = config_store_with(crate::permission::Level::Caution).await;
        let service = TaskService::new(
            task_store,
            Arc::clone(&sessions),
            Arc::clone(&input_bus),
            Arc::clone(&notifications),
            config_store.clone(),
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
            config_store,
        }
    }

    /// 模拟热更新生效（只换内存快照）。
    pub(super) async fn set_config_auto_approve(&self, level: crate::permission::Level) {
        let mut config = self.config_store.get().file.clone();
        config.auto_approve = level;
        self.config_store
            .commit(crate::config::derive(&config).await);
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

    /// 排空当前已投递的全部输入，返回 `(收件会话, 输入)` 列表。
    pub(super) async fn drain_inputs(
        &mut self,
    ) -> Vec<(crate::types::SessionId, crate::agent::AgentInput)> {
        let mut out = Vec::new();
        while let Some(item) = self.next_input().await {
            out.push(item);
        }
        out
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

/// 无会话匿名 `author=agent` 调用方：只走第三方只记账评论路径，不代表执行方。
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
    let crate::agent::AgentInput::Steer {
        content, origin, ..
    } = input
    else {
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
            Caller::default(),
        )
        .await
        .unwrap();

    let reopened = h.service.comment(&task.id, "选 A").await.unwrap();
    assert_eq!(reopened.status, TaskStatus::Open);
    assert!(reopened.blocked_on.is_none());

    // 评论 + 自动解封日志；无 owner 的 blocked 另有一条系统断链说明。
    let log = h.log(&task.id).await;
    assert_eq!(log[0].kind, LogKind::Status);
    assert_eq!(log[0].reason.as_deref(), Some("open"));
    assert_eq!(log.last().unwrap().kind, LogKind::Status);
    assert_eq!(log.last().unwrap().reason.as_deref(), Some("blocked:human"));
    assert!(log
        .iter()
        .any(|e| e.kind == LogKind::Comment && e.body == "选 A"));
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
        crate::agent::AgentInput::CancelTask { task_id, stop_running: true, .. } if task_id == task.id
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

    // assign 自身先撤回旧会话未消费排队信封（不停旧轮），再向新会话投递信封。
    let (retract_sid, retract_input) = h.next_input().await.expect("assign 撤回旧会话排队信封");
    assert_eq!(retract_sid, old_session);
    assert!(matches!(
        retract_input,
        AgentInput::CancelTask {
            task_id,
            stop_running: false,
            ..
        } if task_id == task.id
    ));
    let (deliver_sid, deliver_input) = h.next_input().await.expect("assign 投递新会话");
    assert_eq!(deliver_sid, new_session);
    assert!(matches!(
        deliver_input,
        AgentInput::Steer {
            origin: Some(InputOrigin::Task { task_id, .. }),
            ..
        } if task_id == task.id
    ));
    assert!(h.next_input().await.is_none());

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
        crate::agent::AgentInput::CancelTask { task_id, stop_running: true, .. } if task_id == task.id
    ));
    // 当前绑定会话也收到定向撤回（清掉可能还在排队的本任务信封）。
    let (bound, input) = h.next_input().await.expect("绑定会话也撤回本任务排队信封");
    assert_eq!(bound, new_session);
    assert!(matches!(
        input,
        crate::agent::AgentInput::CancelTask { task_id, stop_running: true, .. } if task_id == task.id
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
    let AgentInput::Steer {
        content, origin, ..
    } = input
    else {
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
async fn open_only_applies_to_blocked_or_review_tasks() {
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
    assert!(
        err.to_string().contains("only blocked or review"),
        "got: {err}"
    );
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
            Caller::default(),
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
        crate::agent::AgentInput::CancelTask { task_id, stop_running: true, .. } if task_id == task.id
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
async fn assign_delivers_to_new_session_and_retracts_previous_queue() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let old_session = h.seed_session().await;
    let new_session = h.seed_session().await;
    let owner = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "巡检".into(),
            body: "正文".into(),
            session_id: Some(old_session.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    // 清掉 create 的首投信封与发给 owner 的接手通知。
    assert_eq!(h.drain_inputs().await.len(), 2);

    // 一条执行方普通评论（只记账，作为最近评论进入后续改派信封）。
    h.service
        .comment(
            &task.id,
            CommentInput::new(
                "已完成第一步排查",
                Caller::from_session(Some(old_session.clone())),
            ),
        )
        .await
        .unwrap();
    assert!(h.next_input().await.is_none());

    let moved = h
        .service
        .assign(
            &task.id,
            AssignTarget::Session(new_session.clone()),
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(moved.session_id, Some(new_session.clone()));
    assert_eq!(
        moved.owner_session_id,
        Some(owner.clone()),
        "assign 不动 owner"
    );

    // 先给旧会话发 stop_running=false 的 CancelTask 撤排队信封，再给新会话发 Steer 信封。
    let (retract_sid, retract_input) = h.next_input().await.expect("撤回旧会话排队信封");
    assert_eq!(retract_sid, old_session);
    assert!(matches!(
        retract_input,
        AgentInput::CancelTask {
            task_id,
            stop_running: false,
            ..
        } if task_id == task.id
    ));
    let (deliver_sid, deliver_input) = h.next_input().await.expect("投递新会话信封");
    assert_eq!(deliver_sid, new_session);
    let AgentInput::Steer {
        content, origin, ..
    } = deliver_input
    else {
        panic!("expected Steer envelope");
    };
    assert!(matches!(origin, Some(InputOrigin::Task { task_id, .. }) if task_id == task.id));
    let env = text_of(&content);
    assert!(
        env.contains("巡检") && env.contains("已完成第一步排查"),
        "{env}"
    );
    assert!(
        h.next_input().await.is_none(),
        "assign 不额外给 owner 发接手通知"
    );

    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.log[0].kind, LogKind::Assign);
    assert_eq!(detail.log[0].session_id.as_ref(), Some(&new_session));

    // 同值重复 assign 幂等：不写重复日志、不重复投递。
    h.service
        .assign(
            &task.id,
            AssignTarget::Session(new_session.clone()),
            Caller::default(),
        )
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "同值 assign 不重复投递");
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(
        detail
            .log
            .iter()
            .filter(|e| e.kind == LogKind::Assign)
            .count(),
        1,
        "同值 assign 不追加日志"
    );

    // 相关方（creator）把任务改派到自己当前会话：撤回原执行会话排队信封，但不往自己轮里塞重复信封。
    let self_claimer = creator.clone();
    h.service
        .assign(
            &task.id,
            AssignTarget::Session(self_claimer.clone()),
            Caller::from_session(Some(self_claimer.clone())),
        )
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("撤回上一执行会话信封");
    assert_eq!(sid, new_session);
    assert!(matches!(
        input,
        AgentInput::CancelTask {
            stop_running: false,
            ..
        }
    ));
    assert!(h.next_input().await.is_none(), "指派给自己不重复投递");
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.session_id,
        Some(self_claimer.clone())
    );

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
        Some(self_claimer),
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
    // 清掉 create 发给显式 owner 的接手通知（assign 前队列干净）。
    assert_eq!(h.drain_inputs().await.len(), 1);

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
    // assign 的投递只涉及新旧执行会话，不给 owner 发 TaskNotice。
    let assign_inputs = h.drain_inputs().await;
    assert_eq!(assign_inputs.len(), 2, "旧会话撤信封 + 新会话信封");
    assert!(assign_inputs.iter().all(|(sid, _)| sid != &owner));

    let changed = h
        .service
        .set_owner(&task.id, Some(first.clone()), Caller::default())
        .await
        .unwrap();
    assert_eq!(
        changed.session_id,
        Some(second.clone()),
        "改 owner 不动执行会话"
    );
    assert_eq!(changed.status, TaskStatus::Open);
    let (sid, input) = h
        .next_input()
        .await
        .expect("改派 owner 给新 owner 发接手通知");
    assert_eq!(sid, first, "只通知新 owner，不向执行方投递");
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer notice");
    };
    assert!(text_of(&content).contains("你已被设为 owner"));
    assert!(
        h.next_input().await.is_none(),
        "改 owner 只发一条通知、不投递给执行方"
    );

    // 待验收（review）是非终态：可以改 owner，且不改状态。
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
async fn envelope_keeps_the_trigger_apart_and_reports_only_abnormal_turn_end() {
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
        text.contains("上一次已收口轮次的异常结局：failed（非任务结案，供参考）"),
        "异常轮次结局不能被读成任务结案: {text}"
    );
    assert!(text.contains("--on human --reason"));
    assert!(
        text.contains("yomi doc tasks 执行方"),
        "flag 取值引导到按节文档: {text}"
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
        !text.contains("yomi task list --session"),
        "信封不再重复附同会话待办查询命令: {text}"
    );
    assert!(text.contains("交付内容与验证结果"), "{text}");
}

#[tokio::test]
async fn envelope_omits_completed_turn_end_and_turn_count_on_comment_steer() {
    let mut h = Harness::new().await;
    let owner = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "开发".into(),
            body: "实现功能 X".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(assignee.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let initial = h.drain_inputs().await;
    assert!(initial.iter().any(|(sid, _)| sid == &assignee));
    let turn = h.start_turn(&task.id, &assignee).await;
    h.end_turn(&task.id, &assignee, turn, "completed").await;

    // open 状态下 owner 评论（非解封）：以 Steer 投递给当前绑定执行方，但信封不得出现轮次计数或「上一轮结束」字样。
    h.service
        .comment(
            &task.id,
            CommentInput {
                body: "补充一条约束".into(),
                caller: Caller::from_session(Some(owner)),
            },
        )
        .await
        .unwrap();
    let inputs = h.drain_inputs().await;
    let Some((_, AgentInput::Steer { content, .. })) =
        inputs.iter().find(|(sid, _)| sid == &assignee)
    else {
        panic!("expected steer input to assignee");
    };
    let text = text_of(content);
    assert!(text.contains("补充一条约束"), "{text}");
    assert!(
        text.contains("实现功能 X"),
        "新轮/补充信封保持正文自包含: {text}"
    );
    assert!(!text.contains("此前已跑"), "不再输出轮次计数: {text}");
    assert!(
        !text.contains("上一轮结束于"),
        "completed 不再输出上一轮结束段: {text}"
    );
    assert!(!text.contains("上一次已收口轮次"), "{text}");
    assert!(text.contains("yomi doc tasks"), "信封指向权威文档: {text}");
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

// ── A3 并发 CAS：用包装 store 在第一次 save_status 前确定性地插入并发写 ──

use crate::storage::task::{TaskActivity, TaskStore};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

type SaveHook =
    Box<dyn FnOnce(Arc<SqliteTaskStore>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

struct HookStore {
    inner: Arc<SqliteTaskStore>,
    fire_on: TaskStatus,
    hooks: Mutex<std::collections::VecDeque<SaveHook>>,
}

impl HookStore {
    fn new(inner: Arc<SqliteTaskStore>, fire_on: TaskStatus, hook: SaveHook) -> Arc<Self> {
        Self::with_hooks(inner, fire_on, vec![hook])
    }

    fn with_hooks(
        inner: Arc<SqliteTaskStore>,
        fire_on: TaskStatus,
        hooks: Vec<SaveHook>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fire_on,
            hooks: Mutex::new(hooks.into()),
        })
    }
}

#[async_trait::async_trait]
impl TaskStore for HookStore {
    async fn insert_task(
        &self,
        task: &crate::storage::Task,
    ) -> crate::types::Result<crate::types::TaskId> {
        self.inner.insert_task(task).await
    }
    async fn get_task(
        &self,
        id: &crate::types::TaskId,
    ) -> crate::types::Result<Option<crate::storage::Task>> {
        self.inner.get_task(id).await
    }
    async fn list_tasks(
        &self,
        filter: &TaskFilter,
    ) -> crate::types::Result<Vec<crate::storage::Task>> {
        self.inner.list_tasks(filter).await
    }
    async fn counts(&self) -> crate::types::Result<crate::storage::TaskCounts> {
        self.inner.counts().await
    }
    async fn save_doc(
        &self,
        task: &crate::storage::Task,
        logs: &[crate::storage::TaskLog],
    ) -> crate::types::Result<Vec<i64>> {
        self.inner.save_doc(task, logs).await
    }
    async fn save_status(
        &self,
        task: &crate::storage::Task,
        logs: &[crate::storage::TaskLog],
        expected_seq: i64,
    ) -> crate::types::Result<Option<Vec<i64>>> {
        let hook = if task.status == self.fire_on {
            self.hooks.lock().unwrap().pop_front()
        } else {
            None
        };
        if let Some(f) = hook {
            f(Arc::clone(&self.inner)).await;
        }
        self.inner.save_status(task, logs, expected_seq).await
    }
    async fn reopen_done(
        &self,
        task: &crate::storage::Task,
        logs: &[crate::storage::TaskLog],
    ) -> crate::types::Result<Option<Vec<i64>>> {
        self.inner.reopen_done(task, logs).await
    }
    async fn save_session(
        &self,
        task: &crate::storage::Task,
        logs: &[crate::storage::TaskLog],
    ) -> crate::types::Result<Option<Vec<i64>>> {
        self.inner.save_session(task, logs).await
    }
    async fn save_owner(
        &self,
        task: &crate::storage::Task,
        logs: &[crate::storage::TaskLog],
    ) -> crate::types::Result<Option<Vec<i64>>> {
        self.inner.save_owner(task, logs).await
    }
    async fn append_log(&self, entry: &crate::storage::TaskLog) -> crate::types::Result<i64> {
        self.inner.append_log(entry).await
    }
    async fn list_log(
        &self,
        task_id: &crate::types::TaskId,
        limit: usize,
    ) -> crate::types::Result<Vec<crate::storage::TaskLog>> {
        self.inner.list_log(task_id, limit).await
    }
    async fn list_comments(
        &self,
        task_id: &crate::types::TaskId,
        limit: usize,
    ) -> crate::types::Result<Vec<crate::storage::TaskLog>> {
        self.inner.list_comments(task_id, limit).await
    }
    async fn last_status_note(
        &self,
        task_id: &crate::types::TaskId,
        exclude_seq: Option<i64>,
    ) -> crate::types::Result<Option<crate::storage::TaskLog>> {
        self.inner.last_status_note(task_id, exclude_seq).await
    }
    async fn max_activity_seq(&self, task_id: &crate::types::TaskId) -> crate::types::Result<i64> {
        self.inner.max_activity_seq(task_id).await
    }
    async fn has_open_turn_for_session(
        &self,
        task_id: &crate::types::TaskId,
        session_ids: &[crate::types::SessionId],
    ) -> crate::types::Result<bool> {
        self.inner
            .has_open_turn_for_session(task_id, session_ids)
            .await
    }
    async fn turn_count(&self, task_id: &crate::types::TaskId) -> crate::types::Result<usize> {
        self.inner.turn_count(task_id).await
    }
    async fn last_turn_end(
        &self,
        task_id: &crate::types::TaskId,
    ) -> crate::types::Result<Option<Option<String>>> {
        self.inner.last_turn_end(task_id).await
    }
    async fn close_turn(
        &self,
        task_id: &crate::types::TaskId,
        turn_seq: i64,
        reason: &str,
    ) -> crate::types::Result<bool> {
        self.inner.close_turn(task_id, turn_seq, reason).await
    }
    async fn activity(
        &self,
        task_ids: &[crate::types::TaskId],
    ) -> crate::types::Result<HashMap<crate::types::TaskId, TaskActivity>> {
        self.inner.activity(task_ids).await
    }
    async fn dangling_turns(
        &self,
        before: chrono::DateTime<Utc>,
    ) -> crate::types::Result<Vec<crate::storage::TaskLog>> {
        self.inner.dangling_turns(before).await
    }
    async fn tasks_bound_to_session(
        &self,
        session_id: &crate::types::SessionId,
    ) -> crate::types::Result<Vec<crate::types::TaskId>> {
        self.inner.tasks_bound_to_session(session_id).await
    }
}

#[tokio::test]
async fn late_status_review_cannot_clobber_concurrent_reopen_to_open() {
    // 模拟：执行方读快照后、写 review 前，人先把 blocked 解封回 open 并写了评论。
    let mut h = Harness::with_custom_store(|inner| {
        HookStore::new(
            inner,
            TaskStatus::Review,
            Box::new(|inner| {
                Box::pin(async move {
                    let tasks = inner.list_tasks(&TaskFilter::default()).await.unwrap();
                    let mut t = tasks[0].clone();
                    let expected = inner.max_activity_seq(&t.id).await.unwrap();
                    t.set_status(TaskStatus::Open);
                    inner
                        .save_status(
                            &t,
                            &[
                                crate::storage::TaskLog::comment(
                                    t.id,
                                    LogAuthor::Human,
                                    "先别停，按新范围做",
                                ),
                                crate::storage::TaskLog::status(
                                    t.id,
                                    LogAuthor::System,
                                    "open",
                                    "",
                                ),
                            ],
                            expected,
                        )
                        .await
                        .unwrap();
                })
            }),
        )
    })
    .await;

    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "并发解封".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.service
        .status(
            &task.id,
            StatusChange::Blocked {
                on: BlockedOn::Human,
                reason: Some("等范围".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    // 晚到的 status review：CAS 发现中间落了解封与评论，返回冲突报错，不把 open 盖回 review。
    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("迟到的交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .expect_err("并发冲突报错")
        .to_string();
    assert!(
        err.contains("changed concurrently") && err.contains("now open"),
        "{err}"
    );

    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(
        detail.task.status,
        TaskStatus::Open,
        "任务保持解封后的 open"
    );
    assert!(
        !detail
            .log
            .iter()
            .any(|e| e.reason.as_deref() == Some("review")),
        "迟到的 review 日志未写入"
    );
    assert!(detail.log.iter().any(|e| e.body == "先别停，按新范围做"));
    assert!(h.next_input().await.is_none(), "未发送 review 通知");
}

#[tokio::test]
async fn comment_reopen_retries_cas_once_without_losing_or_duplicating_comment() {
    let mut h = Harness::with_custom_store(|inner| {
        HookStore::new(
            inner,
            TaskStatus::Open,
            Box::new(|inner| {
                Box::pin(async move {
                    let tasks = inner.list_tasks(&TaskFilter::default()).await.unwrap();
                    // 模拟解封事务前，另一条评论先落库（状态仍是 review，日志 seq 前进）。
                    inner
                        .append_log(&crate::storage::TaskLog::comment(
                            tasks[0].id,
                            LogAuthor::Agent,
                            "并发插进来的一句进展",
                        ))
                        .await
                        .unwrap();
                })
            }),
        )
    })
    .await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "重试解封".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    h.service.comment(&task.id, "退回改按钮").await.unwrap();

    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Open);
    assert_eq!(
        detail.log.iter().filter(|e| e.body == "退回改按钮").count(),
        1,
        "重试不会重复写评论"
    );
    assert!(detail.log.iter().any(|e| e.body == "并发插进来的一句进展"));
    let mut saw_assignee = false;
    let mut saw_owner_note = false;
    while let Some((sid, input)) = h.next_input().await {
        let AgentInput::Steer { content, .. } = input else {
            panic!("expected Steer");
        };
        if sid == assignee {
            assert!(text_of(&content).contains("退回改按钮"));
            saw_assignee = true;
        } else if sid == creator {
            saw_owner_note = true;
        }
    }
    assert!(
        saw_assignee && saw_owner_note,
        "执行方收到信封，owner 收到知会"
    );
}

#[tokio::test]
async fn review_to_done_does_not_cancel_running_summary_turn() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "交件后收尾".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    let turn_seq = h.start_turn(&task.id, &assignee).await;

    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交付 v1".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap(); // owner review 通知

    // owner 立刻验收：执行方这一轮还在跑（未 Stopped），不能把它 cancel 成中断。
    h.service
        .status(
            &task.id,
            StatusChange::Done {
                note: Some("验收通过".into()),
            },
            Caller::from_session(Some(creator)),
        )
        .await
        .unwrap();

    let mut cancels = 0;
    while let Some((_, input)) = h.next_input().await {
        match input {
            crate::agent::AgentInput::CancelTask {
                task_id,
                stop_running,
                ..
            } if task_id == task.id => {
                assert!(!stop_running, "review → done 只撤排队信封，不停当前轮");
                cancels += 1;
            }
            _ => panic!("unexpected extra input after review -> done"),
        }
    }
    assert!(cancels >= 1, "至少向绑定会话发了撤回排队信封的 CancelTask");

    // 执行方收尾话正常说完：轮次按 completed 收口，任务已是 done，账目不矛盾。
    h.end_turn(&task.id, &assignee, turn_seq, "completed").await;
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Done);
    assert!(!detail.running);
    assert!(detail
        .log
        .iter()
        .any(|e| e.kind == LogKind::TurnEnded && e.reason.as_deref() == Some("completed")));
    assert!(!detail
        .log
        .iter()
        .any(|e| e.kind == LogKind::TurnEnded && e.reason.as_deref() == Some("cancelled")));

    // 对照：open 状态下非执行方 done 仍然停当前在跑轮（stop_running = true）。
    let t2 = h
        .service
        .create(NewTask {
            title: "open 结案对照".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(h.seed_session().await)),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.start_turn(&t2.id, &assignee).await;
    h.service
        .status(&t2.id, StatusChange::Done { note: None }, Caller::default())
        .await
        .unwrap();
    let mut saw_stop = false;
    while let Some((_, input)) = h.next_input().await {
        if matches!(
            input,
            crate::agent::AgentInput::CancelTask {
                stop_running: true,
                ..
            }
        ) {
            saw_stop = true;
        }
    }
    assert!(saw_stop, "open → done 仍停掉在跑轮");
}

#[tokio::test]
async fn reassigned_old_open_turn_can_review_but_not_done_or_reopen() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let old_exec = h.seed_session().await;
    let new_exec = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "改绑交件".into(),
            session_id: Some(old_exec.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    let turn_seq = h.start_turn(&task.id, &old_exec).await;

    h.service
        .assign(
            &task.id,
            AssignTarget::Session(new_exec.clone()),
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    // assign 撤回旧会话排队信封（旧会话在跑的轮不停），并把信封投给新执行会话。
    assert_eq!(h.drain_inputs().await.len(), 2, "撤旧 + 投新各一条");

    // 日志注明旧会话仍有在跑轮次，detail.running_sessions 如实反映。
    let detail = h.service.show(&task.id).await.unwrap();
    assert!(detail.log[0].body.contains("仍有本任务在跑轮次"));
    assert!(detail.running_sessions.contains(&old_exec));

    // 旧执行会话的未收口轮可以交 review，并通知有效 owner（creator）。
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("旧会话完成交件".into()),
            },
            Caller::from_session(Some(old_exec.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("旧会话完成交件"), "{text}");

    // 但没有 done 权，也没有 status open 解封权（只有交 review/blocked 的临时资格）。
    assert!(h
        .service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(old_exec.clone())),
        )
        .await
        .is_err());
    assert!(h
        .service
        .status(
            &task.id,
            StatusChange::Open { note: None },
            Caller::from_session(Some(old_exec.clone())),
        )
        .await
        .is_err());

    // 旧执行会话普通评论只记账：落时间线并记 session_id，不改状态、不唤醒 owner。
    h.service
        .comment(
            &task.id,
            CommentInput::new("补充旧轮说明", Caller::from_session(Some(old_exec.clone()))),
        )
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "旧会话普通评论不唤醒 owner");
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(
        detail.task.status,
        TaskStatus::Review,
        "旧会话评论不自动解封"
    );
    assert!(detail.log.iter().any(|e| {
        e.kind == LogKind::Comment
            && e.body == "补充旧轮说明"
            && e.session_id.as_ref() == Some(&old_exec)
    }));

    // 旧轮收口后临时交件资格消失。
    h.end_turn(&task.id, &old_exec, turn_seq, "completed").await;
    assert!(h
        .service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("收口后再交".into()),
            },
            Caller::from_session(Some(old_exec)),
        )
        .await
        .is_err());
}

#[tokio::test]
async fn repeated_review_with_same_or_empty_note_is_idempotent() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "幂等 review".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();

    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("v1 交付".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();
    let log_len = h.log(&task.id).await.len();

    for note in [None, Some("   ".to_string()), Some(" v1 交付 ".to_string())] {
        h.service
            .status(
                &task.id,
                StatusChange::Review { note },
                Caller::from_session(Some(assignee.clone())),
            )
            .await
            .unwrap();
        assert!(h.next_input().await.is_none(), "幂等 review 不再唤醒 owner");
        assert_eq!(
            h.log(&task.id).await.len(),
            log_len,
            "幂等 review 不追加日志"
        );
    }

    // 新的补充说明正常落账并通知 owner。
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("v2 补充产物路径".into()),
            },
            Caller::from_session(Some(assignee)),
        )
        .await
        .unwrap();
    assert!(h.next_input().await.is_some());
    assert_eq!(h.log(&task.id).await.len(), log_len + 1);
}

#[tokio::test]
async fn human_only_reopens_done_with_note_and_cancelled_is_irreversible() {
    let mut h = Harness::new().await;
    let owner = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "误关重开".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(owner.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();

    h.service
        .status(
            &task.id,
            StatusChange::Done {
                note: Some("先关了".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    while h.next_input().await.is_some() {}

    // agent（含 owner / creator）不能重开 done。
    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("agent 想重开".into()),
            },
            Caller::from_session(Some(owner.clone())),
        )
        .await
        .expect_err("agent 不能重开 done")
        .to_string();
    assert!(err.contains("only a human"), "{err}");

    // 人不写原因不能重开。
    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("  ".into()),
            },
            Caller::default(),
        )
        .await
        .expect_err("缺原因拒绝")
        .to_string();
    assert!(err.contains("requires a reason"), "{err}");
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Done
    );

    // 人带原因重开：回 open、closed_at 清空、历史 done 保留、给执行方 Steer 投递原因。
    h.service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("还差边界用例没过".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Open);
    assert!(detail.task.closed_at.is_none());
    assert!(detail
        .log
        .iter()
        .any(|e| e.reason.as_deref() == Some("done")));
    assert!(detail.log.iter().any(|e| e.kind == LogKind::Status
        && e.reason.as_deref() == Some("open")
        && e.body == "还差边界用例没过"));
    let mut got_resume = false;
    while let Some((sid, input)) = h.next_input().await {
        if sid == assignee {
            if let AgentInput::Steer {
                content, origin, ..
            } = input
            {
                assert!(matches!(origin, Some(InputOrigin::Task { .. })));
                assert!(text_of(&content).contains("还差边界用例没过"));
                got_resume = true;
            }
        }
    }
    assert!(got_resume, "重开后执行方收到含原因的复工信封");

    // cancelled 对所有人都不可逆（包括人）。
    h.service
        .status(
            &task.id,
            StatusChange::Cancelled { note: None },
            Caller::default(),
        )
        .await
        .unwrap();
    while h.next_input().await.is_some() {}
    assert!(h
        .service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("人想重开 cancelled".into()),
            },
            Caller::default(),
        )
        .await
        .is_err());
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Cancelled
    );
}

#[tokio::test]
async fn envelope_includes_status_note_and_describes_real_notify_effects() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;

    // 1) 人建卡无 creator / owner：信封明确写「不通知任何会话 / 只记账、不推送」。
    let human_task = h
        .service
        .create(NewTask {
            title: "人建无 owner".into(),
            session_id: Some(assignee.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    h.service.comment(&human_task.id, "开工").await.unwrap();
    let (_, input) = h.next_input().await.unwrap();
    let env = text_of(&match input {
        AgentInput::Steer { content, .. } => content,
        _ => panic!("expected Steer"),
    });
    assert!(
        env.contains("不通知任何会话，留在 review 等人查看"),
        "{env}"
    );
    assert!(env.contains("只记账、不推送"), "{env}");
    assert!(
        !env.contains("联系发起方"),
        "不再写名不副实的 contact 文案: {env}"
    );

    // 2) 显式 owner == 执行方（creator 是另一会话 S1）：信封按实际自跳过写「owner 是你自己 / 只记账」。
    let self_owner_task = h
        .service
        .create(NewTask {
            title: "owner 即执行方".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    // create --start 的信封在 session_for 后生成，task.session_id 已是执行会话。
    let (_, input) = h.next_input().await.unwrap();
    let env = text_of(&match input {
        AgentInput::User { content, .. } => content,
        _ => panic!("expected User"),
    });
    assert!(
        env.contains("yomi task status done"),
        "owner==执行方有 done 命令: {env}"
    );
    assert!(env.contains("owner 是你自己（不另发通知）"), "{env}");
    assert!(
        env.contains("只记账、不推送"),
        "owner==执行方评论不推送: {env}"
    );

    // 3) 换会话/长窗口后仍能拿到上一轮交付说明（最近一条非空状态说明）。
    h.service
        .status(
            &self_owner_task.id,
            StatusChange::Review {
                note: Some("v1 交付：改了 parser，新增 12 个用例".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    // owner==执行方时 review 通知自跳过，无通知。
    assert!(h.next_input().await.is_none());
    // 评论把 review 退回 open（creator 是另一会话）：trigger 是新评论，状态说明段带 v1 note。
    h.service
        .comment(
            &self_owner_task.id,
            CommentInput::new(
                "补充一条修改意见",
                Caller::from_session(Some(creator.clone())),
            ),
        )
        .await
        .unwrap();
    // 投递给 assignee；中间无其他会话消息。
    let mut found = String::new();
    while let Some((sid, input)) = h.next_input().await {
        if sid == assignee {
            if let AgentInput::Steer { content, .. } = input {
                found = text_of(&content);
            }
        }
    }
    assert!(
        found.contains("最近一条状态说明（status → review"),
        "{found}"
    );
    assert!(
        found.contains("v1 交付：改了 parser，新增 12 个用例"),
        "{found}"
    );
    assert!(found.contains(&format!("yomi task show {}", self_owner_task.id)));

    // 4) 有正常 owner 时，信封也明确写评论只记账不推送，不再写「通知 owner」。
    let owned = h
        .service
        .create(NewTask {
            title: "有 owner".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(creator),
            ..Default::default()
        })
        .await
        .unwrap();
    h.service.comment(&owned.id, "人触发投递").await.unwrap();
    let envs = h.drain_inputs().await;
    let env = envs
        .iter()
        .find_map(|(sid, input)| {
            if sid != &assignee {
                return None;
            }
            match input {
                AgentInput::Steer { content, .. } => Some(text_of(content)),
                _ => None,
            }
        })
        .expect("给执行方的信封");
    assert!(env.contains("（只记账、不推送 owner"), "{env}");
    assert!(
        !env.contains("（通知 owner）"),
        "评论不再声称通知 owner: {env}"
    );
}

#[tokio::test]
async fn comment_reopen_second_cas_conflict_saves_comment_once_and_does_not_deliver() {
    let mut h = Harness::with_custom_store(|inner| {
        let hooks: Vec<SaveHook> = vec![
            Box::new(|inner| {
                Box::pin(async move {
                    let tasks = inner.list_tasks(&TaskFilter::default()).await.unwrap();
                    inner
                        .append_log(&crate::storage::TaskLog::comment(
                            tasks[0].id,
                            LogAuthor::Human,
                            "第一次并发评论",
                        ))
                        .await
                        .unwrap();
                })
            }),
            Box::new(|inner| {
                Box::pin(async move {
                    let tasks = inner.list_tasks(&TaskFilter::default()).await.unwrap();
                    inner
                        .append_log(&crate::storage::TaskLog::comment(
                            tasks[0].id,
                            LogAuthor::Human,
                            "第二次并发评论",
                        ))
                        .await
                        .unwrap();
                })
            }),
        ];
        HookStore::with_hooks(inner, TaskStatus::Open, hooks)
    })
    .await;

    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "二次冲突".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    let err = h
        .service
        .comment(&task.id, "必须落库但不投递的退回")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("comment saved"), "{err}");
    assert!(err.contains("changed concurrently"), "{err}");

    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Review, "二次冲突不改状态");
    assert_eq!(
        detail
            .log
            .iter()
            .filter(|e| e.body == "必须落库但不投递的退回" && e.kind == LogKind::Comment)
            .count(),
        1,
        "失败事务回滚后只补落一次评论"
    );
    assert!(detail.log.iter().any(|e| e.body == "第一次并发评论"));
    assert!(detail.log.iter().any(|e| e.body == "第二次并发评论"));
    assert!(
        h.next_input().await.is_none(),
        "未解封成功不投递执行方，也不发 Reopen 知会"
    );
}

#[tokio::test]
async fn comment_reopen_concurrent_terminal_race_saves_comment_without_delivery() {
    let mut h = Harness::with_custom_store(|inner| {
        HookStore::new(
            inner,
            TaskStatus::Open,
            Box::new(|inner| {
                Box::pin(async move {
                    let tasks = inner.list_tasks(&TaskFilter::default()).await.unwrap();
                    let mut t = tasks[0].clone();
                    let expected = inner.max_activity_seq(&t.id).await.unwrap();
                    t.set_status(TaskStatus::Done);
                    inner
                        .save_status(
                            &t,
                            &[crate::storage::TaskLog::status(
                                t.id,
                                LogAuthor::Human,
                                "done",
                                "并发验收",
                            )],
                            expected,
                        )
                        .await
                        .unwrap();
                })
            }),
        )
    })
    .await;

    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "并发结案".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    let returned = h
        .service
        .comment(&task.id, "撞上结案也要留下的评论")
        .await
        .expect("并发已结案降级为只落评论");
    assert_eq!(returned.status, TaskStatus::Done);
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Done);
    assert_eq!(
        detail
            .log
            .iter()
            .filter(|e| e.body == "撞上结案也要留下的评论" && e.kind == LogKind::Comment)
            .count(),
        1
    );
    assert!(
        h.next_input().await.is_none(),
        "终态不投递也不发 owner 通知"
    );
}

#[tokio::test]
async fn set_owner_permission_guard_runs_before_same_value_idempotency() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let owner2 = h.seed_session().await;
    let third = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "owner 守卫顺序".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.owner_session_id, None);

    let exec_caller = || Caller::from_session(Some(assignee.clone()));
    assert!(
        h.service
            .set_owner(&task.id, None, exec_caller())
            .await
            .is_err(),
        "owner 已是 None 时未授权执行方传同值 None 也不能被幂等短路放行"
    );

    h.service
        .set_owner(&task.id, Some(owner2.clone()), Caller::default())
        .await
        .unwrap();
    h.next_input().await.unwrap(); // OwnerChanged 通知

    assert!(h
        .service
        .set_owner(&task.id, Some(owner2.clone()), exec_caller())
        .await
        .is_err());
    assert!(h
        .service
        .set_owner(
            &task.id,
            Some(owner2.clone()),
            Caller::from_session(Some(third.clone()))
        )
        .await
        .is_err());
    assert!(
        h.service
            .set_owner(
                &task.id,
                Some(owner2.clone()),
                Caller::from_session(Some(owner2.clone()))
            )
            .await
            .is_ok(),
        "有权限的当前 owner 同值设置仍允许幂等通过"
    );
}

#[tokio::test]
async fn subagent_cancelling_parent_bound_task_stops_parent_turn_not_subagent() {
    let mut h = Harness::new().await;
    let parent = h.seed_session().await;
    let sub = crate::types::SessionId::new_subagent();
    h.sessions
        .create(crate::storage::NewSession {
            parent_id: Some(parent.clone()),
            origin: crate::storage::SessionOrigin::Subagent,
            ..crate::storage::NewSession::new(sub.clone())
        })
        .await
        .unwrap();

    let task = h
        .service
        .create(NewTask {
            title: "父会话绑定子代理取消".into(),
            session_id: Some(parent.clone()),
            caller: Caller::from_session(Some(parent.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap(); // 首投
    h.start_turn(&task.id, &parent).await;

    let cancelled = h
        .service
        .status(
            &task.id,
            StatusChange::Cancelled {
                note: Some("子代理代为取消".into()),
            },
            Caller::from_session(Some(sub.clone())),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);

    let mut cancel_to_parent = 0;
    while let Some((sid, input)) = h.next_input().await {
        if let crate::agent::AgentInput::CancelTask {
            task_id,
            stop_running,
            ..
        } = input
        {
            assert_eq!(task_id, task.id);
            assert!(stop_running, "cancelled 要停在跑轮");
            assert_eq!(sid, parent, "CancelTask 应发给父会话而不是子代理自身");
            cancel_to_parent += 1;
        } else {
            panic!("unexpected non-CancelTask input after cancel");
        }
    }
    assert_eq!(cancel_to_parent, 1, "父会话收到一次定向取消");
}

#[tokio::test]
async fn blocked_and_review_pause_queue_gate_and_log_skipped_input_note() {
    let h = Harness::new().await;
    let task = h.new_task("暂停门禁").await;
    let session = h.seed_session().await;
    let tracker = h.service.tracker();

    // blocked 与 review 一样视为暂停态：旧排队信封拒开轮。
    h.service
        .status(
            &task.id,
            StatusChange::Blocked {
                on: crate::storage::task::BlockedOn::Human,
                reason: Some("等凭证".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        tracker.turn_started(&task.id, &session).await,
        crate::tasks::TurnStart::Closed
    );
    let err = h
        .service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("is blocked"), "{err}");

    let detail = h.service.show(&task.id).await.unwrap();
    let notes: Vec<&str> = detail
        .log
        .iter()
        .filter(|l| {
            l.kind == crate::storage::LogKind::Comment
                && l.author == crate::storage::LogAuthor::System
                && l.body.contains("已跳过开轮")
        })
        .map(|l| l.body.as_str())
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("blocked（阻塞中）") && notes[0].contains("未执行"),
        "{notes:?}"
    );

    // 正常解封先落 open 再投递：解封后的 turn_started 不被门禁误拦。
    h.service.comment(&task.id, "凭证已给，继续").await.unwrap();
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Open
    );
    assert!(matches!(
        tracker.turn_started(&task.id, &session).await,
        crate::tasks::TurnStart::Started(_)
    ));

    // review 暂停同样落系统说明日志；终态 Closed 丢弃只 warn 不刷账本评论。
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交件".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        tracker.turn_started(&task.id, &session).await,
        crate::tasks::TurnStart::Closed
    );
    h.service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        tracker.turn_started(&task.id, &session).await,
        crate::tasks::TurnStart::Closed
    );

    let detail = h.service.show(&task.id).await.unwrap();
    let sys_notes: Vec<&str> = detail
        .log
        .iter()
        .filter(|l| {
            l.kind == crate::storage::LogKind::Comment
                && l.author == crate::storage::LogAuthor::System
                && l.body.contains("已跳过开轮")
        })
        .map(|l| l.body.as_str())
        .collect();
    assert_eq!(
        sys_notes.len(),
        2,
        "blocked 与 review 各一条，终态不加：{sys_notes:?}"
    );
    assert!(sys_notes.iter().any(|b| b.contains("review（待验收）")));
}

#[tokio::test]
async fn skipped_pause_notes_stay_in_timeline_without_cas_or_window_side_effects() {
    let captured: Arc<Mutex<Option<Arc<SqliteTaskStore>>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&captured);
    let mut h = Harness::with_custom_store(move |inner| {
        *slot.lock().unwrap() = Some(inner.clone());
        inner
    })
    .await;
    let inner = captured.lock().unwrap().clone().unwrap();

    let owner = h.seed_session().await;
    let assignee = h.seed_session().await;
    let third = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "暂停丢弃留痕边界".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(owner.clone())),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    while h.next_input().await.is_some() {}

    // 写 7 条第三方评论（只记账不改 review 状态），超过信封 6 条评论窗口。
    for i in 0..7 {
        h.service
            .comment(
                &task.id,
                CommentInput::new(
                    format!("真实评论{i}"),
                    Caller::from_session(Some(third.clone())),
                ),
            )
            .await
            .unwrap();
    }
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Review
    );
    while h.next_input().await.is_some() {}

    let seq_before = inner.max_activity_seq(&task.id).await.unwrap();
    // 连续两批被拒开轮（模拟交错队列拆批），各写一条 System 说明。
    assert!(matches!(
        h.service.turn_started(&task.id, &assignee).await,
        crate::tasks::TurnStart::Closed
    ));
    assert!(matches!(
        h.service.turn_started(&task.id, &assignee).await,
        crate::tasks::TurnStart::Closed
    ));

    assert_eq!(
        inner.max_activity_seq(&task.id).await.unwrap(),
        seq_before,
        "System 跳过说明不推进 max_activity_seq 水位"
    );

    // 用跳过说明之前的 expected_seq 直接做 SQL CAS：不应误报并发冲突。
    let mut reopened = h.service.show(&task.id).await.unwrap().task;
    reopened.set_status(TaskStatus::Open);
    assert!(inner
        .save_status(
            &reopened,
            &[crate::storage::TaskLog::status(
                task.id,
                LogAuthor::Human,
                "open",
                "",
            )],
            seq_before,
        )
        .await
        .unwrap()
        .is_some());

    // 信封评论窗口（limit = 6）与人/agent 评论查询均不含 System 跳过说明，真实评论不被挤掉。
    let window = inner.list_comments(&task.id, 6).await.unwrap();
    assert_eq!(window.len(), 6);
    assert!(window.iter().all(|e| e.author != LogAuthor::System));
    for i in 1..=6 {
        assert!(
            window.iter().any(|e| e.body == format!("真实评论{i}")),
            "缺真实评论 {i}"
        );
    }

    // 完整时间线仍保留两条 System 跳过说明。
    let timeline = h.log(&task.id).await;
    let notes: Vec<_> = timeline
        .iter()
        .filter(|e| e.kind == LogKind::Comment && e.body.contains("已跳过开轮"))
        .collect();
    assert_eq!(notes.len(), 2, "两批跳过各留一条时间线说明: {notes:?}");
}
#[tokio::test]
async fn list_pure_turn_task_has_no_turn_log_preview_and_keeps_updated_at() {
    let h = Harness::new().await;
    let task = h.new_task("纯轮次任务").await;
    let session = crate::types::SessionId::from("sess_pure_turn");
    let seq = h.start_turn(&task.id, &session).await;
    h.end_turn(&task.id, &session, seq, "completed").await;

    let all = h.service.list(&TaskFilter::default()).await.unwrap();
    let row = all.iter().find(|r| r.task.id == task.id).unwrap();
    assert!(
        row.last.is_none(),
        "纯轮次任务 last 应为 None，由展示层回退正文与 updated_at"
    );
    assert_eq!(row.last_turn, Some(LogKind::TurnEnded));
    assert_eq!(
        row.task.updated_at, task.updated_at,
        "轮次开关日志不改任务 updated_at"
    );

    h.service.comment(&task.id, "补充说明").await.unwrap();
    let all = h.service.list(&TaskFilter::default()).await.unwrap();
    let row = all.iter().find(|r| r.task.id == task.id).unwrap();
    assert_eq!(
        row.last.as_ref().map(|l| l.body.as_str()),
        Some("补充说明"),
        "有非轮次日志后恢复显示该日志"
    );
}

#[tokio::test]
async fn assign_on_review_defers_delivery_until_reopen() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let old_session = h.seed_session().await;
    let new_session = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "评审期改派".into(),
            session_id: Some(old_session.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!h.drain_inputs().await.is_empty());

    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("先交一版".into()),
            },
            Caller::from_session(Some(old_session.clone())),
        )
        .await
        .unwrap();
    assert!(
        !h.drain_inputs().await.is_empty(),
        "交 review 给 owner 发通知"
    );

    let moved = h
        .service
        .assign(
            &task.id,
            AssignTarget::Session(new_session.clone()),
            Caller::default(),
        )
        .await
        .unwrap();
    assert_eq!(moved.status, TaskStatus::Review);
    assert_eq!(moved.session_id, Some(new_session.clone()));
    let inputs = h.drain_inputs().await;
    assert!(
        inputs.iter().all(|(sid, _)| sid == &old_session),
        "review 改绑只向旧会话发撤队列撤回，不向新会话投会被门禁丢弃的信封"
    );
    assert!(
        !h.log(&task.id)
            .await
            .iter()
            .any(|e| e.body.contains("已跳过开轮")),
        "不应产生已跳过开轮系统说明"
    );

    h.service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("按新会话继续改".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    let after_reopen = h.drain_inputs().await;
    assert!(
        after_reopen.iter().any(|(sid, _)| sid == &new_session),
        "解封后应向新绑定的执行会话投递信封"
    );
}

#[tokio::test]
async fn assign_delivery_failure_saves_binding_and_same_value_retry_is_noop() {
    let h = Harness::new().await;
    let old_session = h.seed_session().await;
    let new_session = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "投递失败半态".into(),
            session_id: Some(old_session.clone()),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();

    h.input_bus.shutdown();
    let err = h
        .service
        .assign(
            &task.id,
            AssignTarget::Session(new_session.clone()),
            Caller::default(),
        )
        .await
        .expect_err("总线关停时 assign 投递报错");
    let msg = err.to_string();
    assert!(msg.contains("reassigned to"), "报错说明绑定已改: {msg}");
    assert!(
        msg.contains("repeating the same assign will not redeliver"),
        "报错带恢复指引: {msg}"
    );
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.session_id,
        Some(new_session.clone()),
        "投递失败不回滚绑定"
    );

    let retry = h
        .service
        .assign(
            &task.id,
            AssignTarget::Session(new_session.clone()),
            Caller::default(),
        )
        .await
        .expect("同值重跑命中幂等早退，不再触碰已关停总线");
    assert_eq!(retry.session_id, Some(new_session));
}
