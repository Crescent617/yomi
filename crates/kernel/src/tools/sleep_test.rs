use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

use super::{should_wake, SleepTool};
use crate::agent::AgentInput;
use crate::comms::InputBus;
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{ContentBlock, SessionId};

fn text_of(output: &crate::types::ToolOutput) -> String {
    output.contents.iter().filter_map(|b| b.as_text()).collect()
}

fn ctx(session_id: &str) -> ToolExecCtx<'static> {
    ToolExecCtx::new("call_1", "/tmp", session_id)
}

fn user_input() -> AgentInput {
    AgentInput::User {
        content: vec![ContentBlock::Text {
            text: "hello".to_string(),
        }],
        origin: None,
    }
}

#[tokio::test]
async fn test_definition() {
    let tool = SleepTool::new(None);

    assert_eq!(tool.name(), "sleep");
    assert!(tool.desc().contains("Wakes up early"));
    assert_eq!(tool.schema()["required"], json!(["seconds"]));
}

#[tokio::test]
async fn test_validation() {
    let tool = SleepTool::new(None);

    assert!(tool.exec(json!({}), ctx("s1")).await.is_err());
    assert!(tool.exec(json!({"seconds": "5"}), ctx("s1")).await.is_err());
    assert!(tool
        .exec(json!({"seconds": 3601}), ctx("s1"))
        .await
        .is_err());
}

#[tokio::test(start_paused = true)]
async fn test_sleeps_full_duration_without_bus() {
    let tool = SleepTool::new(None);

    let output = tool.exec(json!({"seconds": 5}), ctx("s1")).await.unwrap();

    assert_eq!(text_of(&output), "Slept for 5 seconds");
}

#[tokio::test(start_paused = true)]
async fn test_sleeps_full_duration_with_quiet_bus() {
    let bus = InputBus::new();
    let tool = SleepTool::new(Some(bus));

    let output = tool.exec(json!({"seconds": 5}), ctx("s1")).await.unwrap();

    assert_eq!(text_of(&output), "Slept for 5 seconds");
}

#[tokio::test(start_paused = true)]
async fn test_does_not_wake_on_user_input() {
    let bus = InputBus::new();
    let tool = SleepTool::new(Some(Arc::clone(&bus)));

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        bus.publish(SessionId::from("s1"), user_input()).unwrap();
    });

    let output = tool.exec(json!({"seconds": 60}), ctx("s1")).await.unwrap();

    assert_eq!(text_of(&output), "Slept for 60 seconds");
}

#[tokio::test(start_paused = true)]
async fn test_wakes_early_on_steer() {
    let bus = InputBus::new();
    let tool = SleepTool::new(Some(Arc::clone(&bus)));

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        bus.publish(
            SessionId::from("s1"),
            AgentInput::steer(vec![ContentBlock::Text {
                text: "background task done".to_string(),
            }]),
        )
        .unwrap();
    });

    let output = tool.exec(json!({"seconds": 60}), ctx("s1")).await.unwrap();

    let text = text_of(&output);
    assert!(
        text.contains("Sleep interrupted after 3 seconds (planned 60 seconds)"),
        "unexpected output: {text}"
    );
    assert!(text.contains("steer message"), "unexpected output: {text}");
}

#[tokio::test(start_paused = true)]
async fn test_ignores_other_sessions() {
    let bus = InputBus::new();
    let tool = SleepTool::new(Some(Arc::clone(&bus)));

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        bus.publish(SessionId::from("other_session"), AgentInput::steer(vec![]))
            .unwrap();
    });

    let output = tool.exec(json!({"seconds": 5}), ctx("s1")).await.unwrap();

    assert_eq!(text_of(&output), "Slept for 5 seconds");
}

#[tokio::test(start_paused = true)]
async fn test_does_not_wake_on_non_steer_inputs() {
    let bus = InputBus::new();
    let tool = SleepTool::new(Some(Arc::clone(&bus)));

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        for input in [
            user_input(),
            AgentInput::Cancel,
            AgentInput::Continue,
            AgentInput::Shutdown,
            AgentInput::Compact,
            AgentInput::Clear,
            AgentInput::PermissionResponse {
                req_id: "r1".to_string(),
                approved: true,
                remember: false,
            },
            AgentInput::AskUserResponse {
                req_id: "r2".to_string(),
                response: crate::tools::AskUserResponse {
                    answers: Default::default(),
                },
            },
        ] {
            bus.publish(SessionId::from("s1"), input).unwrap();
        }
    });

    // No cancel token in ctx: non-steer inputs must not wake the sleep.
    let output = tool.exec(json!({"seconds": 5}), ctx("s1")).await.unwrap();

    assert_eq!(text_of(&output), "Slept for 5 seconds");
}

#[tokio::test(start_paused = true)]
async fn test_cancel_token_still_wakes() {
    let tool = SleepTool::new(None);
    let token = tokio_util::sync::CancellationToken::new();

    tokio::spawn({
        let token = token.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            token.cancel();
        }
    });

    let output = tool
        .exec(
            json!({"seconds": 60}),
            ctx("s1").with_cancel_token(Some(token)),
        )
        .await
        .unwrap();

    assert_eq!(
        text_of(&output),
        "Sleep cancelled after 5 seconds (planned 60 seconds, not completed)"
    );
}

#[test]
fn test_should_wake_filter() {
    assert!(should_wake(&AgentInput::steer(vec![]), None));
    assert!(!should_wake(&user_input(), None));
    assert!(!should_wake(&AgentInput::Continue, None));
    assert!(!should_wake(&AgentInput::Shutdown, None));
    assert!(!should_wake(&AgentInput::Compact, None));
    assert!(!should_wake(&AgentInput::Clear, None));
    assert!(!should_wake(&AgentInput::Cancel, None));
    assert!(!should_wake(
        &AgentInput::PermissionResponse {
            req_id: "r".to_string(),
            approved: true,
            remember: false,
        },
        None
    ));
    assert!(!should_wake(
        &AgentInput::AskUserResponse {
            req_id: "r".to_string(),
            response: crate::tools::AskUserResponse {
                answers: Default::default(),
            },
        },
        None
    ));
}

fn task_steer(task_id: i64) -> AgentInput {
    AgentInput::Steer {
        user_initiated: false,
        content: vec![ContentBlock::Text {
            text: "task steer".into(),
        }],
        origin: Some(crate::types::InputOrigin::Task {
            task_id: crate::types::TaskId(task_id),
            turn_seq: None,
        }),
    }
}

#[test]
fn test_should_wake_matches_only_consumable_task_steers() {
    let t1 = crate::types::InputOrigin::Task {
        task_id: crate::types::TaskId(1),
        turn_seq: Some(9),
    };
    // 同任务 steer 唤醒（same_source 忽略 turn_seq）；异任务不唤醒；TaskNotice 不并入任务轮。
    assert!(should_wake(&task_steer(1), Some(&t1)));
    assert!(!should_wake(&task_steer(2), Some(&t1)));
    assert!(should_wake(&AgentInput::steer(vec![]), Some(&t1)));

    let notice = crate::types::InputOrigin::TaskNotice {
        task_id: crate::types::TaskId(1),
    };
    let notice_steer = AgentInput::Steer {
        user_initiated: false,
        content: vec![],
        origin: Some(notice.clone()),
    };
    assert!(
        !should_wake(&notice_steer, Some(&t1)),
        "TaskNotice 不应唤醒 Task 任务轮 sleep"
    );
    assert!(
        !should_wake(&notice_steer, None),
        "TaskNotice 不应唤醒普通轮 sleep"
    );
    assert!(
        should_wake(&notice_steer, Some(&notice)),
        "同 task_id 通知轮可消费同来源通知"
    );
}
