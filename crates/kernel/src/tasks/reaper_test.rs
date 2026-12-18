use super::{reason_label, spawn_turn_reaper};
use crate::comms::{EventBus, InputBus};
use crate::event::{AgentEvent, AgentStatus, Envelope, Event, StopReason};
use crate::notification::NotificationBus;
use crate::storage::migrations::run_migrations;
use crate::storage::{LogKind, SqliteSessionStore, SqliteTaskStore};
use crate::tasks::{NewTask, TaskService};
use crate::types::InputOrigin;
use sqlx::sqlite::SqlitePoolOptions;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

async fn service() -> Arc<TaskService> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let sessions: Arc<dyn crate::storage::SessionStore> =
        Arc::new(SqliteSessionStore::new(pool.clone()));
    TaskService::new(
        Arc::new(SqliteTaskStore::new(pool)),
        sessions,
        InputBus::new(),
        Arc::new(NotificationBus::new()),
    )
}

#[test]
fn stop_reasons_map_to_log_labels() {
    assert_eq!(
        reason_label(&StopReason::Completed {
            finish_reason: None
        }),
        "completed"
    );
    assert_eq!(
        reason_label(&StopReason::Cancelled { operation: None }),
        "cancelled"
    );
    assert_eq!(reason_label(&StopReason::Shutdown), "shutdown");
    assert_eq!(
        reason_label(&StopReason::Failed { error: "x".into() }),
        "failed"
    );
    assert_eq!(
        reason_label(&StopReason::MaxIterations { reached: 3 }),
        "max_iterations"
    );
    assert_eq!(
        reason_label(&StopReason::ToolLoop {
            tool: "bash".into(),
            count: 3
        }),
        "tool_loop"
    );
}

#[tokio::test]
async fn stopped_event_closes_the_turn_of_its_own_task() {
    let service = service().await;
    let task = service
        .create(NewTask {
            title: "巡检".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let other = service
        .create(NewTask {
            title: "别人的任务".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let session = crate::types::SessionId::new();
    let seq = service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();
    let other_seq = service
        .record_turn_started(&other.id, &session)
        .await
        .unwrap();

    let event_bus = Arc::new(EventBus::new());
    let shutdown = CancellationToken::new();
    spawn_turn_reaper(Arc::clone(&service), &event_bus, shutdown.clone());

    event_bus
        .publish(
            session.clone(),
            Envelope::new(
                session,
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Stopped {
                        reason: StopReason::MaxIterations { reached: 3 },
                        origin: Some(InputOrigin::Task {
                            task_id: task.id,
                            turn_seq: Some(seq),
                        }),
                    },
                }),
            ),
        )
        .unwrap();

    // 结算器是异步的：等到日志里出现收口。
    for _ in 0..50 {
        if service
            .show(&task.id)
            .await
            .unwrap()
            .log
            .iter()
            .any(|entry| entry.kind == LogKind::TurnEnded)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let detail = service.show(&task.id).await.unwrap();
    assert_eq!(
        (detail.log[0].kind, detail.log[0].ref_seq),
        (LogKind::TurnEnded, Some(seq)),
        "Stopped 应当把这一轮收口"
    );
    assert_eq!(
        detail.log[0].reason.as_deref(),
        Some("max_iterations"),
        "结局取自 StopReason"
    );
    let other_detail = service.show(&other.id).await.unwrap();
    assert_eq!(
        (other_detail.log[0].kind, other_detail.log[0].seq),
        (LogKind::TurnStarted, other_seq),
        "同会话里别的任务不该被这条 Stopped 收口"
    );
    assert_eq!(other_detail.log.len(), 1, "别人那一轮还开着");
    shutdown.cancel();
}

/// 收尾事件重放（同一轮报两次）只写一条。
#[tokio::test]
async fn a_duplicate_stopped_event_writes_nothing() {
    let service = service().await;
    let task = service
        .create(NewTask {
            title: "连跑两轮".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let session = crate::types::SessionId::new();
    let first = service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();
    service
        .record_turn_ended(&task.id, first, "completed")
        .await
        .unwrap();
    let second = service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();

    let event_bus = Arc::new(EventBus::new());
    let shutdown = CancellationToken::new();
    spawn_turn_reaper(Arc::clone(&service), &event_bus, shutdown.clone());

    // 第一轮的收尾事件现在才到。
    event_bus
        .publish(
            session.clone(),
            Envelope::new(
                session,
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Stopped {
                        reason: StopReason::Completed {
                            finish_reason: None,
                        },
                        origin: Some(InputOrigin::Task {
                            task_id: task.id,
                            turn_seq: Some(first),
                        }),
                    },
                }),
            ),
        )
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let detail = service.show(&task.id).await.unwrap();
    let ended = detail
        .log
        .iter()
        .find(|entry| entry.kind == LogKind::TurnEnded)
        .expect("第一轮已收口");
    assert_eq!(ended.ref_seq, Some(first), "重放不该动到第二轮");
    assert_eq!(
        (detail.log[0].kind, detail.log[0].seq),
        (LogKind::TurnStarted, second),
        "第二轮还开着，重放的收尾不该写出第二条"
    );
    assert_eq!(
        detail
            .log
            .iter()
            .filter(|entry| entry.kind == LogKind::TurnEnded)
            .count(),
        1
    );
    shutdown.cancel();
}

/// 两轮都开着时第一轮的收尾才到：关它自己，不动第二轮，也不把它丢掉。
///
/// 这条是端到端抓到的真实时序：连发两条评论，前一轮的 `Stopped` 在后一轮
/// 开始之后 0.5ms 才到。
#[tokio::test]
async fn a_late_stopped_event_closes_its_own_turn_only() {
    let service = service().await;
    let task = service
        .create(NewTask {
            title: "连跑两轮".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let session = crate::types::SessionId::new();
    let first = service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();
    // 第二轮也开着：收尾事件来之前谁都没关。
    let second = service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();

    let event_bus = Arc::new(EventBus::new());
    let shutdown = CancellationToken::new();
    spawn_turn_reaper(Arc::clone(&service), &event_bus, shutdown.clone());
    event_bus
        .publish(
            session.clone(),
            Envelope::new(
                session,
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Stopped {
                        reason: StopReason::Completed {
                            finish_reason: None,
                        },
                        origin: Some(InputOrigin::Task {
                            task_id: task.id,
                            turn_seq: Some(first),
                        }),
                    },
                }),
            ),
        )
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let detail = service.show(&task.id).await.unwrap();
    let ended = detail
        .log
        .iter()
        .find(|entry| entry.kind == LogKind::TurnEnded)
        .expect("第一轮要收口");
    assert_eq!(ended.ref_seq, Some(first), "结束事件指回它自己那一轮");
    assert_ne!(ended.ref_seq, Some(second), "不能误关第二轮");
    assert_eq!(
        detail
            .log
            .iter()
            .filter(|entry| entry.kind == LogKind::TurnStarted)
            .count(),
        2
    );
    assert_eq!(detail.turns, 2);
    shutdown.cancel();
}

#[tokio::test]
async fn stopped_with_task_notice_origin_does_not_close_task_turn() {
    let service = service().await;
    let task = service
        .create(NewTask {
            title: "任务A".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let other = service
        .create(NewTask {
            title: "对照任务B".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let session = crate::types::SessionId::new();
    service
        .record_turn_started(&task.id, &session)
        .await
        .unwrap();
    service
        .record_turn_started(&other.id, &session)
        .await
        .unwrap();

    let event_bus = Arc::new(EventBus::new());
    let shutdown = CancellationToken::new();
    spawn_turn_reaper(Arc::clone(&service), &event_bus, shutdown.clone());

    // 先发一条带 TaskNotice origin 的 Stopped（owner 会话的通知轮收尾），
    // 再发一条正常 Task origin 的 Stopped 作 FIFO 水位线：订阅通道有序，
    // 等第二条结算落库即可确定第一条已被 reaper 处理且跳过。
    for origin in [
        Some(InputOrigin::TaskNotice { task_id: task.id }),
        None,
        Some(InputOrigin::Task {
            task_id: other.id,
            turn_seq: None,
        }),
    ] {
        let target_seq = match &origin {
            Some(InputOrigin::Task { task_id, .. }) => service
                .show(task_id)
                .await
                .unwrap()
                .log
                .iter()
                .find(|l| l.kind == LogKind::TurnStarted)
                .map(|l| l.seq)
                .unwrap(),
            _ => 0,
        };
        let _ = target_seq;
        let origin = match origin {
            Some(InputOrigin::Task { task_id, .. }) => Some(InputOrigin::Task {
                task_id,
                turn_seq: service
                    .show(&other.id)
                    .await
                    .unwrap()
                    .log
                    .iter()
                    .find(|l| l.kind == LogKind::TurnStarted)
                    .map(|l| l.seq),
            }),
            other => other,
        };
        event_bus
            .publish(
                session.clone(),
                Envelope::new(
                    session.clone(),
                    Event::Agent(AgentEvent::Lifecycle {
                        state: AgentStatus::Stopped {
                            reason: StopReason::Completed {
                                finish_reason: None,
                            },
                            origin,
                        },
                    }),
                ),
            )
            .unwrap();
    }

    for _ in 0..50 {
        if service
            .show(&other.id)
            .await
            .unwrap()
            .log
            .iter()
            .any(|l| l.kind == LogKind::TurnEnded)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        service
            .show(&other.id)
            .await
            .unwrap()
            .log
            .iter()
            .any(|l| l.kind == LogKind::TurnEnded),
        "对照任务轮次应正常收口"
    );
    let a_log = service.show(&task.id).await.unwrap().log;
    assert!(
        !a_log.iter().any(|l| l.kind == LogKind::TurnEnded),
        "TaskNotice 或无 origin 的 Stopped 不得结算任务轮次：{a_log:?}"
    );
}
