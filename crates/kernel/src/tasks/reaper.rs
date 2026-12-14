//! 轮次结算器：把「这一轮结束了」写成日志里的 `turn_ended`。
//!
//! `Stopped` 是每 turn 一条事件，带 `InputOrigin::Task { task_id, turn_seq }`
//! ——按「哪一轮」对账，既不看会话也不看时序：同一会话连跑两轮时，前一轮
//! 迟到的收尾不会关掉后一轮。daemon 被杀留下的悬空轮次由启动对账收拾。

use super::TaskService;
use crate::comms::EventBus;
use crate::event::{AgentEvent, AgentStatus, Event, StopReason};
use crate::types::InputOrigin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// 订阅事件总线，直到 daemon 关停。
pub fn spawn_turn_reaper(
    service: Arc<TaskService>,
    event_bus: &Arc<EventBus>,
    shutdown: CancellationToken,
) {
    // 只收 `Stopped`，但下游每条都要落一次库：容量按突发留足，别让结算
    // 掉在某次大批量停机里（丢一条 = 那一轮在历史账里永远缺结局）。
    let mut subscriber = event_bus.subscribe_all_filtered_with_capacity(1024, |envelope| {
        matches!(
            &envelope.event,
            Event::Agent(AgentEvent::Lifecycle {
                state: AgentStatus::Stopped { .. }
            })
        )
    });

    tokio::spawn(async move {
        loop {
            let received = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                item = subscriber.recv() => item,
            };
            let Some((_session, envelope)) = received else {
                break;
            };
            let Event::Agent(AgentEvent::Lifecycle {
                state: AgentStatus::Stopped { reason, origin },
            }) = envelope.event
            else {
                continue;
            };
            let Some(InputOrigin::Task { task_id, turn_seq }) = origin else {
                continue;
            };
            // 认不出是哪一轮（开轮那笔没记上）就不猜：关错比留着更糟，
            // 悬空的那一轮由下次启动对账收拾。
            let Some(turn_seq) = turn_seq else {
                tracing::warn!(task = %task_id, "stopped turn carried no sequence; left open");
                continue;
            };
            if let Err(e) = service
                .record_turn_ended(&task_id, turn_seq, reason_label(&reason))
                .await
            {
                tracing::warn!("failed to close task turn for {task_id}: {e}");
            }
        }
    });
}

/// 启动对账：daemon 刚起来，启动前就在跑的轮次不可能还在跑（agent 随
/// 进程一起没了），补一条 `turn_ended(shutdown)`。
pub async fn reconcile_at_startup(
    service: &Arc<TaskService>,
    started_at: chrono::DateTime<chrono::Utc>,
) -> crate::types::Result<usize> {
    service.reconcile(started_at).await
}

/// `StopReason` → 日志里的结局标签。
fn reason_label(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::Completed { .. } => "completed",
        StopReason::Cancelled { .. } => "cancelled",
        StopReason::Shutdown => "shutdown",
        StopReason::Failed { .. } => "failed",
        StopReason::MaxIterations { .. } => "max_iterations",
        StopReason::ToolLoop { .. } => "tool_loop",
    }
}

#[cfg(test)]
#[path = "reaper_test.rs"]
mod tests;
