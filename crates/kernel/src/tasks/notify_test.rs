//! creator / assignee 通信路由矩阵（`notify.rs`）。

use super::tests::{text_of, Harness};
use super::{Caller, CommentInput, NewTask, StatusChange};
use crate::agent::AgentInput;
use crate::storage::{BlockedOn, LogAuthor, LogKind, TaskStatus};
use crate::types::{InputOrigin, SessionId, TaskId};

fn comment_from(body: &str, caller: SessionId) -> CommentInput {
    CommentInput::new(body, Caller::from_session(Some(caller)))
}

/// 建一个已绑定 creator + assignee 并立即投递的任务，返回 `(task_id, creator, assignee)`。
async fn started_pair(h: &mut Harness, title: &str) -> (TaskId, SessionId, SessionId) {
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: title.into(),
            body: "正文".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("首投");
    assert_eq!(sid, assignee);
    assert!(matches!(
        input,
        AgentInput::User {
            origin: Some(InputOrigin::Task {
                task_id,
                turn_seq: None,
            }),
            ..
        } if task_id == task.id
    ));
    (task.id, creator, assignee)
}

/// 信封投递给执行方的 `Steer` 带 `Task` origin（与 `notify_owner` 的通知来源区分）。
fn assert_envelope_steer_to(
    got: Option<(SessionId, AgentInput)>,
    expected_sid: &SessionId,
) -> String {
    let (sid, input) = got.expect("expected envelope Steer");
    assert_eq!(&sid, expected_sid);
    let AgentInput::Steer {
        content, origin, ..
    } = input
    else {
        panic!("expected envelope Steer");
    };
    assert!(
        matches!(origin, Some(InputOrigin::Task { .. })),
        "执行方信封带 Task origin: {origin:?}"
    );
    text_of(&content)
}

pub(super) fn assert_steer_to(
    got: Option<(SessionId, AgentInput)>,
    expected_sid: &SessionId,
) -> String {
    let (sid, input) = got.expect("expected a Steer notification");
    assert_eq!(&sid, expected_sid);
    let AgentInput::Steer {
        content, origin, ..
    } = input
    else {
        panic!("expected Steer");
    };
    assert!(
        matches!(origin, Some(InputOrigin::TaskNotice { .. })),
        "owner 通知挂 TaskNotice origin（不记任务轮次账、可过滤完成信号），实际 {origin:?}"
    );
    text_of(&content)
}

/// 排空本次投递产生的全部输入消息，返回 `(收件会话, 文本)`，便于按收件人断言。
async fn drain_texts(h: &mut Harness) -> Vec<(SessionId, String)> {
    let mut out = Vec::new();
    while let Some((sid, input)) = h.next_input().await {
        let text = match input {
            AgentInput::Steer { content, .. } | AgentInput::User { content, .. } => {
                text_of(&content)
            }
            _ => panic!("expected message input"),
        };
        out.push((sid, text));
    }
    out
}

#[tokio::test]
async fn create_records_valid_creator_and_rejects_stale_caller() {
    let h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;

    let task = h
        .service
        .create(NewTask {
            title: "派单".into(),
            session_id: Some(assignee),
            caller: Caller::from_session(Some(creator.clone())),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task.creator_session_id, Some(creator));

    let err = h
        .service
        .create(NewTask {
            title: "失效环境".into(),
            caller: Caller::from_session(Some(SessionId::new())),
            ..Default::default()
        })
        .await
        .expect_err("失效 caller_session_id 报错，不能静默当人或建无主任务");
    assert!(err.to_string().contains("does not exist"), "{err}");

    let human = h.new_task("人建的").await;
    assert_eq!(human.creator_session_id, None);
}

#[tokio::test]
async fn assignee_comment_only_logs_without_waking_owner() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "修登录页").await;

    // 执行方普通评论只记账：不往 creator/owner 邮箱塞 steer、不改状态、不占轮次。
    h.service
        .comment(
            &id,
            comment_from("先用 mock 还是等网关？", assignee.clone()),
        )
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "普通评论不唤醒 owner 模型");
    let detail = h.service.show(&id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Open);
    assert_eq!(detail.turns, 0);
    assert!(detail
        .log
        .iter()
        .any(|e| e.kind == LogKind::Comment && e.body == "先用 mock 还是等网关？"));

    // 随后交 review 才唤醒 owner，通知引导先 task show（能看到上面的评论）。
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("实现完成，细节见评论".into()),
            },
            Caller::from_session(Some(assignee)),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("提交待验收（状态 → review）"), "{text}");
    assert!(text.contains(&format!("yomi task show {id}")), "{text}");
    assert!(h.next_input().await.is_none());
}

#[tokio::test]
async fn assignee_comment_skips_missing_or_self_creator() {
    let mut h = Harness::new().await;
    let assignee = h.seed_session().await;

    // 人创建（无 creator）。
    let human_task = h
        .service
        .create(NewTask {
            title: "无发起方".into(),
            session_id: Some(assignee.clone()),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.service
        .comment(&human_task.id, comment_from("进度 50%", assignee.clone()))
        .await
        .unwrap();
    assert!(h.next_input().await.is_none());

    // 自己派给自己（creator == assignee）：防自激。
    let self_task = h
        .service
        .create(NewTask {
            title: "自派".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(assignee.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.service
        .comment(&self_task.id, comment_from("自言自语", assignee))
        .await
        .unwrap();
    assert!(h.next_input().await.is_none());
}

#[tokio::test]
async fn blocked_and_review_notify_creator_and_creator_reply_reopens() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "巡检").await;

    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Human,
                reason: Some("选 A 还是 B".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("报阻塞（状态 → blocked:human）"), "{text}");
    assert!(text.contains("选 A 还是 B"), "{text}");
    assert!(text.contains(&format!("yomi task comment {id}")), "{text}");
    assert!(text.contains("纯文本回复不会送达执行方"), "{text}");

    // creator 回答：自动解封并投给 assignee。
    h.service
        .comment(&id, comment_from("选 A", creator.clone()))
        .await
        .unwrap();
    let reopened = h.service.show(&id).await.unwrap().task;
    assert_eq!(reopened.status, TaskStatus::Open);
    assert!(reopened.blocked_on.is_none());
    let (sid, input) = h
        .next_input()
        .await
        .expect("creator 评论 steer 给 assignee");
    assert_eq!(sid, assignee);
    let AgentInput::Steer {
        content, origin, ..
    } = input
    else {
        panic!("expected Steer input");
    };
    assert!(matches!(
        origin,
        Some(InputOrigin::Task { task_id, .. }) if task_id == id
    ));
    assert!(text_of(&content).contains("选 A"));

    // assignee 提交 review：回报 creator，不取消自己那一轮。
    h.start_turn(&id, &assignee).await;
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("已修复，测试通过".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("执行方提交待验收（状态 → review）"), "{text}");
    assert!(text.contains("已修复，测试通过"), "{text}");
    assert!(
        text.contains(&format!("yomi task status done {id}")),
        "验收通知给 creator 可执行命令: {text}"
    );
    assert!(
        !text.contains("非必要不回复"),
        "状态回报不带回复引导: {text}"
    );
    assert!(
        h.next_input().await.is_none(),
        "自己提交 review 不发 CancelTask"
    );
}

#[tokio::test]
async fn creator_cancel_stops_assignee_without_steering_creator() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "取消").await;
    h.start_turn(&id, &assignee).await;

    h.service
        .status(
            &id,
            StatusChange::Cancelled {
                note: Some("方向变了".into()),
            },
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();

    let (sid, input) = h.next_input().await.expect("creator 结案应取消 assignee");
    assert_eq!(sid, assignee);
    assert!(matches!(
        input,
        AgentInput::CancelTask { task_id, stop_running: true, .. } if task_id == id
    ));
    assert!(
        h.next_input().await.is_none(),
        "操作者本人是 creator，不再 Steer 它"
    );
}

#[tokio::test]
async fn human_and_creator_comments_steer_assignee_with_task_origin() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "纠偏").await;

    h.service
        .comment(&id, comment_from("停下，先改方向", creator))
        .await
        .unwrap();
    h.service.comment(&id, "人也补一句").await.unwrap();

    for expected in ["停下，先改方向", "人也补一句"] {
        let (sid, input) = h.next_input().await.expect("人/creator 评论直接 steer");
        assert_eq!(sid, assignee);
        let AgentInput::Steer {
            content, origin, ..
        } = input
        else {
            panic!("expected Steer");
        };
        assert!(matches!(
            origin,
            Some(InputOrigin::Task { task_id, .. }) if task_id == id
        ));
        assert!(text_of(&content).contains(expected));
    }
}

#[tokio::test]
async fn third_party_agent_comment_only_logs_without_reopen_or_delivery() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "第三方").await;
    let third = h.seed_session().await;

    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Dependency,
                reason: Some("等上游".into()),
            },
            Caller::from_session(Some(assignee)),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    h.service
        .comment(&id, comment_from("路过建议", third))
        .await
        .unwrap();

    assert!(h.next_input().await.is_none(), "第三方评论不投递、不回报");
    let detail = h.service.show(&id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Blocked, "第三方评论不解封");
    assert_eq!(detail.log[0].body, "路过建议");
    assert_eq!(detail.log[0].author, LogAuthor::Agent);
    let _ = creator;
}

#[tokio::test]
async fn stale_caller_session_is_rejected_not_treated_as_human() {
    let mut h = Harness::new().await;
    let (id, _creator, assignee) = started_pair(&mut h, "失效 env").await;
    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Human,
                reason: Some("等确认".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    // 会话已删的 `$YOMI_SESSION_ID`：fail-closed 报错，不升格为 Human 解封投递。
    let err = h
        .service
        .comment(&id, comment_from("按原范围做", SessionId::new()))
        .await
        .expect_err("失效会话不能按人处理")
        .to_string();
    assert!(err.contains("does not exist"), "{err}");
    let err = h
        .service
        .status(
            &id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(SessionId::new())),
        )
        .await
        .expect_err("失效会话不能按人标 done")
        .to_string();
    assert!(err.contains("does not exist"), "{err}");

    let detail = h.service.show(&id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Blocked, "状态未被改动");
    assert!(
        !detail.log.iter().any(|e| e.body == "按原范围做"),
        "失效会话的评论不落账"
    );
    assert!(h.next_input().await.is_none(), "不投递任何输入");
}

#[tokio::test]
async fn status_open_uses_steer_and_wakes_idle_self_unblock() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "重开").await;
    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Environment,
                reason: Some("网络断了".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    h.service
        .status(
            &id,
            StatusChange::Open {
                note: Some("网络恢复，继续".into()),
            },
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    let (sid, input) = h
        .next_input()
        .await
        .expect("creator 重开以 Steer 投复工信封");
    assert_eq!(sid, assignee);
    let AgentInput::Steer {
        content, origin, ..
    } = input
    else {
        panic!("expected Steer input");
    };
    assert!(matches!(
        origin,
        Some(InputOrigin::Task { task_id, .. }) if task_id == id
    ));
    let text = text_of(&content);
    assert!(text.contains("网络恢复，继续"), "{text}");
    assert_eq!(
        text.matches("网络恢复，继续").count(),
        1,
        "trigger 里的 note 不在状态说明段重复打印: {text}"
    );
    assert!(
        h.next_input().await.is_none(),
        "owner 本人解封不再回发知会给自己"
    );

    // 执行方自己在空闲时解封（例如环境恢复后无需等人）：状态回 open，
    // 同时以 Steer 投复工信封把它叫起来，并给 owner 发一条解封知会。
    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Environment,
                reason: None,
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();
    h.service
        .status(
            &id,
            StatusChange::Open { note: None },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let mut saw_steer = false;
    let mut saw_owner_notice = false;
    for _ in 0..2 {
        let (sid, input) = h.next_input().await.expect("自解封投递 + owner 知会");
        if sid == assignee {
            let AgentInput::Steer {
                content, origin, ..
            } = input
            else {
                panic!("expected Steer to assignee");
            };
            assert!(matches!(origin, Some(InputOrigin::Task { .. })));
            assert!(
                text_of(&content).contains("继续处理（上次阻塞于 environment，未注明原因）"),
                "{}",
                text_of(&content)
            );
            saw_steer = true;
        } else {
            assert_eq!(sid, creator);
            assert!(text_of(&match input {
                AgentInput::Steer { content, .. } => content,
                _ => panic!("expected Steer to owner"),
            })
            .contains("状态 → open"));
            saw_owner_notice = true;
        }
    }
    assert!(saw_steer && saw_owner_notice);
    assert!(h.next_input().await.is_none());
}

#[tokio::test]
async fn cancel_queued_task_without_open_turn_targets_bound_session() {
    let mut h = Harness::new().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "排队中取消".into(),
            session_id: Some(assignee.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(h.service.show(&task.id).await.unwrap().log.is_empty());

    h.service
        .status(
            &task.id,
            StatusChange::Cancelled { note: None },
            Caller::default(),
        )
        .await
        .unwrap();

    let (sid, input) = h
        .next_input()
        .await
        .expect("未开轮也要撤回绑定会话的排队信封");
    assert_eq!(sid, assignee);
    assert!(matches!(
        input,
        AgentInput::CancelTask { task_id, stop_running: true, .. } if task_id == task.id
    ));
}

#[tokio::test]
async fn deleted_creator_session_is_skipped_without_failing_comment() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "已删发起方").await;
    h.sessions.delete(&creator).await.unwrap();

    h.service
        .comment(&id, comment_from("进度同步", assignee.clone()))
        .await
        .expect("creator 会话已删不影响评论落库");
    assert!(
        h.next_input().await.is_none(),
        "已删 creator 不再投递 Steer"
    );
    assert!(h.log(&id).await.iter().any(|e| e.body == "进度同步"));
}

#[tokio::test]
async fn human_status_change_notifies_creator_and_cancels_assignee() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "人改状态").await;
    h.start_turn(&id, &assignee).await;

    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Human,
                reason: Some("等确认".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("人报阻塞（状态 → blocked:human）") && text.contains("等确认"));
    assert!(h.next_input().await.is_none(), "blocked 不取消 assignee");

    h.service
        .status(
            &id,
            StatusChange::Done {
                note: Some("验收通过".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    let mut got_cancel = false;
    let mut got_notice = false;
    for _ in 0..2 {
        let (sid, input) = h.next_input().await.expect("结案通知与定向取消");
        if sid == assignee {
            assert!(
                matches!(input, AgentInput::CancelTask { task_id, stop_running: true, .. } if task_id == id)
            );
            got_cancel = true;
        } else {
            assert_eq!(sid, creator);
            let text = assert_steer_to(Some((sid, input)), &creator);
            assert!(text.contains("人：状态 → done") && text.contains("验收通过"));
            got_notice = true;
        }
    }
    assert!(got_cancel && got_notice);
}

#[tokio::test]
async fn sessionless_agent_is_not_assignee() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "无会话 agent").await;
    h.start_turn(&id, &assignee).await;
    let anon = || Caller {
        session_id: None,
        fallback_author: Some(LogAuthor::Agent),
    };

    // 匿名 agent 评论只记账，不投递执行方、也不以「执行方评论」抬头回报 owner。
    h.service
        .comment(&id, CommentInput::new("匿名评论", anon()))
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "匿名评论不触发投递或 owner 通知"
    );

    for change in [
        StatusChange::Done { note: None },
        StatusChange::Review {
            note: Some("x".into()),
        },
        StatusChange::Blocked {
            on: BlockedOn::Human,
            reason: Some("x".into()),
        },
        StatusChange::Cancelled { note: None },
    ] {
        assert!(
            h.service.status(&id, change, anon()).await.is_err(),
            "无会话匿名 agent 不能执行执行方/相关方状态写"
        );
    }
    assert!(h.next_input().await.is_none());

    // 人先把任务置 blocked 后，匿名 agent 也不能解封或改绑。
    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Human,
                reason: Some("等人".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    let _ = h.next_input().await; // 人标 blocked 给 owner 的通知
    while h.next_input().await.is_some() {}
    assert!(h
        .service
        .status(&id, StatusChange::Open { note: None }, anon())
        .await
        .is_err());
    assert!(h
        .service
        .assign(
            &id,
            crate::tasks::AssignTarget::Session(creator.clone()),
            anon(),
        )
        .await
        .is_err());
}

#[tokio::test]
async fn delivery_failure_keeps_saved_comment_and_emits_task_changed() {
    let mut h = Harness::new().await;
    let (id, _creator, _assignee) = started_pair(&mut h, "投递失败").await;
    let mut noti_rx = h.notifications.subscribe();
    h.input_bus.shutdown();

    let err = h
        .service
        .comment(&id, "总线关停前的补充")
        .await
        .expect_err("总线关停时投递报错");
    assert!(err.to_string().contains("saved"), "报错须说明已落库: {err}");
    assert!(
        h.log(&id)
            .await
            .iter()
            .any(|e| e.body == "总线关停前的补充"),
        "投递失败不回滚已落库评论"
    );
    let noti = noti_rx.try_recv().expect("投递失败也应刷新 GUI 任务计数");
    assert!(matches!(
        noti,
        crate::notification::Notification::TaskChanged { ref task_id } if task_id == &id.to_string()
    ));
}

async fn seed_subagent(h: &Harness, parent: &SessionId) -> SessionId {
    let id = SessionId::new_subagent();
    h.sessions
        .create(crate::storage::NewSession {
            parent_id: Some(parent.clone()),
            origin: crate::storage::SessionOrigin::Subagent,
            ..crate::storage::NewSession::new(id.clone())
        })
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn reopen_without_note_carries_previous_block_reason() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "无备注重开").await;

    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Environment,
                reason: Some("缺网关凭证".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap();

    h.service
        .status(&id, StatusChange::Open { note: None }, Caller::default())
        .await
        .unwrap();
    let texts = drain_texts(&mut h).await;
    assert_eq!(texts.len(), 2, "执行方信封 + owner 知会各一条");
    let text = &texts.iter().find(|(sid, _)| sid == &assignee).unwrap().1;
    assert!(text.contains("这一轮的输入："), "{text}");
    assert!(text.contains("上次阻塞原因：缺网关凭证"), "{text}");
    assert_eq!(
        text.matches("上次阻塞原因：缺网关凭证").count(),
        1,
        "trigger 与状态说明段不重复同一句话: {text}"
    );
    let owner_text = &texts.iter().find(|(sid, _)| sid == &creator).unwrap().1;
    assert!(owner_text.contains("状态 → open"), "{owner_text}");

    // 未填原因时退到 blocked_on，不编造原因。
    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Dependency,
                reason: None,
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    drain_texts(&mut h).await; // 清掉 blocked 回报
    h.service
        .status(&id, StatusChange::Open { note: None }, Caller::default())
        .await
        .unwrap();
    let texts = drain_texts(&mut h).await;
    let text = &texts.iter().find(|(sid, _)| sid == &assignee).unwrap().1;
    assert!(text.contains("上次阻塞于 dependency，未注明原因"), "{text}");
}

#[tokio::test]
async fn subagent_acts_on_behalf_of_parent_session() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "子代理").await;
    let assignee_sub = seed_subagent(&h, &assignee).await;
    let creator_sub = seed_subagent(&h, &creator).await;

    // 子代理派单：creator 记到父会话。
    let by_sub = h
        .service
        .create(NewTask {
            title: "子代理派单".into(),
            caller: Caller::from_session(Some(creator_sub.clone())),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by_sub.creator_session_id, Some(creator.clone()));

    // 执行方子代理普通评论：归到执行方记账，不唤醒 creator。
    h.service
        .comment(&id, comment_from("子代理查到一半", assignee_sub.clone()))
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "执行方子代理普通评论不唤醒 owner"
    );
    assert!(h.log(&id).await.iter().any(|e| e.body == "子代理查到一半"));

    // 发起方子代理评论：归到发起方，steer 执行方。
    h.service
        .comment(
            &id,
            comment_from("按子代理说的方向继续", creator_sub.clone()),
        )
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("发起方子代理评论投给执行方");
    assert_eq!(sid, assignee);
    assert!(matches!(
        input,
        AgentInput::Steer {
            origin: Some(InputOrigin::Task { task_id, .. }),
            ..
        } if task_id == id
    ));
    assert!(h.next_input().await.is_none());

    // 执行方子代理代交 review：归到执行方，回报 creator，不发 CancelTask。
    h.start_turn(&id, &assignee).await;
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("子代理验收完".into()),
            },
            Caller::from_session(Some(assignee_sub.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("执行方提交待验收（状态 → review）"), "{text}");
    assert!(
        h.next_input().await.is_none(),
        "子代理代交 review 不得取消父轮次"
    );

    // 直绑子代理会话（task.session_id = creator_sub，其父会话 creator 为有效 owner）：
    // 子代理交 review 回报父会话 owner（不被 caller.actor == owner 误吞，A5）；普通评论只记账。
    let direct = h
        .service
        .create(NewTask {
            title: "直绑子代理".into(),
            session_id: Some(creator_sub.clone()),
            owner_session_id: None,
            caller: Caller::from_session(Some(creator.clone())),
            ..Default::default()
        })
        .await
        .unwrap();
    h.start_turn(&direct.id, &creator_sub).await;
    h.service
        .comment(
            &direct.id,
            comment_from("直绑子代理进展", creator_sub.clone()),
        )
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "直绑子代理普通评论只记账、不唤醒 owner"
    );
    assert!(h
        .log(&direct.id)
        .await
        .iter()
        .any(|e| e.body == "直绑子代理进展"));

    // 信封的 assignee_can_done 与 status done 同口径（子代理 actor == owner/creator）：
    // 父会话写评论触发投递时，信封里应给直绑子代理 done 命令（A5 子项 3）。
    h.service
        .comment(
            &direct.id,
            CommentInput::new(
                "父会话补充约束",
                Caller::from_session(Some(creator.clone())),
            ),
        )
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("owner 评论投给执行方");
    assert_eq!(sid, creator_sub);
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer");
    };
    let last_env = text_of(&content);
    assert!(
        last_env.contains(&format!("yomi task status done {}", direct.id)),
        "子代理 actor 是 owner 时信封给 done 命令: {last_env}"
    );

    // 直绑子代理交 review：回报父会话 owner（不被 task.session_id 自跳过误伤——owner 是父会话）。
    h.service
        .status(
            &direct.id,
            StatusChange::Review {
                note: Some("子代理交件".into()),
            },
            Caller::from_session(Some(creator_sub.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("子代理交件"), "{text}");

    // 直绑子代理自报 done：can_done 经 actor 通过，且不自取消在跑轮。
    h.service
        .status(
            &direct.id,
            StatusChange::Done {
                note: Some("完成".into()),
            },
            Caller::from_session(Some(creator_sub.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("状态 → done"), "{text}");
    assert!(h.next_input().await.is_none(), "自报 done 不发 CancelTask");

    // 子代理会话不能被设为 owner（A5 子项 2）。
    let err = h
        .service
        .set_owner(
            &by_sub.id,
            Some(creator_sub.clone()),
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .expect_err("子代理不能做 owner")
        .to_string();
    assert!(err.contains("top-level session"), "{err}");

    // 纯第三方 agent 不能取消任务（D5）。
    let third = h.seed_session().await;
    let err = h
        .service
        .status(
            &by_sub.id,
            StatusChange::Cancelled { note: None },
            Caller::from_session(Some(third)),
        )
        .await
        .expect_err("纯第三方不能 cancel")
        .to_string();
    assert!(err.contains("assignee, owner or creator"), "{err}");
    assert_eq!(
        h.service.show(&by_sub.id).await.unwrap().task.status,
        TaskStatus::Open
    );
}

#[tokio::test]
async fn owner_transfer_routes_reports_and_keeps_creator_right() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "跟进").await;
    let owner = h.seed_session().await;

    h.service
        .set_owner(
            &id,
            Some(owner.clone()),
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    let moved = h.service.show(&id).await.unwrap();
    assert_eq!(moved.task.owner_session_id, Some(owner.clone()));
    assert_eq!(moved.log[0].kind, LogKind::Edit);
    assert!(moved.log[0]
        .reason
        .as_deref()
        .unwrap_or("")
        .starts_with("owner →"));
    let text = assert_steer_to(h.next_input().await, &owner);
    assert!(text.contains("你已被设为 owner"), "{text}");
    assert!(
        h.next_input().await.is_none(),
        "只给新 owner 发一条通知，不投递执行方"
    );

    // 执行方普通评论只记账不唤醒；交 review 的状态通知去新 owner、不去 creator。
    h.service
        .comment(&id, comment_from("进展 50%", assignee.clone()))
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "普通评论不唤醒新 owner");
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("进展 50% 交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &owner);
    assert!(text.contains("进展 50% 交件"), "{text}");
    assert!(h.next_input().await.is_none(), "review 通知不去 creator");

    // 新 owner 的评论能直接 steer 执行方。
    h.service
        .comment(&id, comment_from("按 B 方案继续", owner.clone()))
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("owner 评论应投给执行方");
    assert_eq!(sid, assignee);
    assert!(matches!(
        input,
        AgentInput::Steer {
            origin: Some(InputOrigin::Task { task_id, .. }),
            ..
        } if task_id == id
    ));

    // 清空 owner：状态通知回到 creator（caller==creator 的接手知会自跳过）；原 owner 变成第三方，只记账不投递。
    h.service
        .set_owner(&id, None, Caller::from_session(Some(creator.clone())))
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "owner 本人操作无接手自通知");
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("回给 creator".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("回给 creator"), "{text}");
    assert!(h.next_input().await.is_none(), "只通知 creator 一次");
    h.service
        .comment(&id, comment_from("原 owner 说一句", owner))
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "第三方评论只记账");

    // 执行方自封 owner 被拒（A1）；第三方改派被拒（A1）。
    let err = h
        .service
        .set_owner(
            &id,
            Some(assignee.clone()),
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .expect_err("执行方不能自封 owner")
        .to_string();
    assert!(err.contains("owner or creator"), "{err}");
    let third = h.seed_session().await;
    let err = h
        .service
        .set_owner(&id, Some(third.clone()), Caller::from_session(Some(third)))
        .await
        .expect_err("第三方不能改派 owner")
        .to_string();
    assert!(err.contains("owner or creator"), "{err}");

    // 缺会话报错；空白 owner 报明确错误；同值重复设置幂等。
    let err = h
        .service
        .set_owner(&id, Some(crate::types::SessionId::new()), Caller::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not exist"), "{err}");
    let err = h
        .service
        .set_owner(
            &id,
            Some(SessionId::from("   ")),
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("must not be empty"), "{err}");
    let count_before = h.service.show(&id).await.unwrap().log.len();
    h.service
        .set_owner(&id, None, Caller::from_session(Some(creator.clone())))
        .await
        .unwrap();
    assert_eq!(h.service.show(&id).await.unwrap().log.len(), count_before);
}

#[tokio::test]
async fn done_requires_owner_creator_or_human() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "验收").await;

    let err = h
        .service
        .status(
            &id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("owner or creator"), "{err}");

    let third = h.seed_session().await;
    let err = h
        .service
        .status(
            &id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(third)),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("owner or creator"), "{err}");

    h.service
        .status(
            &id,
            StatusChange::Done {
                note: Some("验收通过".into()),
            },
            Caller::from_session(Some(creator)),
        )
        .await
        .unwrap();
    assert_eq!(
        h.service.show(&id).await.unwrap().task.status,
        TaskStatus::Done
    );
}

#[tokio::test]
async fn explicit_owner_missing_falls_back_to_creator_and_logs_when_all_dead() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let owner = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "owner 回退".into(),
            body: "验收标准：跑通测试".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        h.next_input().await.unwrap().0,
        assignee,
        "首投信封先给执行方"
    );
    assert_steer_to(h.next_input().await, &owner); // create 显式 owner 接手通知
    assert!(h.next_input().await.is_none());

    // 显式 owner 会话被删：show 标出缺失与回退目标，交 review 回退通知 creator。
    h.sessions.delete(&owner).await.unwrap();
    let detail = h.service.show(&task.id).await.unwrap();
    assert!(detail.owner_session_missing);
    assert_eq!(
        detail.task.owner_session_id,
        Some(owner.clone()),
        "原始列不篡改"
    );
    assert_eq!(detail.resolved_owner_session_id, Some(creator.clone()));

    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("已交付，测试全过".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("已不存在"), "说明发生了回退: {text}");
    assert!(text.contains("已交付，测试全过"), "{text}");
    assert!(
        h.next_input().await.is_none(),
        "只回退发给 creator 一个会话"
    );

    // 信封对「实际通知效果」的描述与回退一致（通知 creator 而非不存在的 owner）。
    h.service
        .comment(
            &task.id,
            CommentInput::new(
                "补充一点验收说明",
                Caller::from_session(Some(creator.clone())),
            ),
        )
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("creator 评论重开投给执行方");
    assert_eq!(sid, assignee);
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer");
    };
    let env = text_of(&content);
    assert!(env.contains("通知 creator（发起方）"), "{env}");

    // 连 creator 也不在了：没有任何可投递目标，不静默——账本留系统说明且 detail 标 None。
    h.sessions.delete(&creator).await.unwrap();
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("第二次交件".into()),
            },
            Caller::from_session(Some(assignee)),
        )
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "没有存活会话可通知");
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.resolved_owner_session_id, None);
    assert!(detail.owner_session_missing);
    assert!(
        detail
            .log
            .iter()
            .any(|e| e.author == LogAuthor::System && e.body.contains("未推送给任何会话")),
        "断链在账本可见: {:?}",
        detail.log.iter().map(|e| &e.body).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn owner_self_or_subagent_done_and_third_party_matrix() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let owner = h.seed_session().await;
    let third = h.seed_session().await;

    // 显式 owner ≠ creator：review 权限仅限执行方（或持有未收口轮的旧会话）/人。
    let task = h
        .service
        .create(NewTask {
            title: "权限矩阵".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(h.next_input().await.unwrap().0, assignee, "首投给执行方");
    assert_steer_to(h.next_input().await, &owner); // create 显式 owner 接手通知
    assert!(h.next_input().await.is_none());

    for change in [
        StatusChange::Review { note: None },
        StatusChange::Blocked {
            on: BlockedOn::Human,
            reason: Some("第三方乱报".into()),
        },
        StatusChange::Done { note: None },
        StatusChange::Cancelled { note: None },
        StatusChange::Open {
            note: Some("第三方指令".into()),
        },
    ] {
        let err = h
            .service
            .status(&task.id, change, Caller::from_session(Some(third.clone())))
            .await
            .expect_err("纯第三方不能改状态")
            .to_string();
        assert!(err.contains("only "), "报错说明权限或状态限制: {err}");
    }
    // 第三方 assign 改绑被拒，执行方绑定不变。
    let err = h
        .service
        .assign(
            &task.id,
            super::AssignTarget::Session(third.clone()),
            Caller::from_session(Some(third.clone())),
        )
        .await
        .expect_err("纯第三方不能改绑")
        .to_string();
    assert!(err.contains("reassign"), "{err}");
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.session_id,
        Some(assignee.clone())
    );
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Open
    );

    // 交 review 后第三方 status open 也不能解封投指令（A2）；owner 本人可以。
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交付".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &owner);
    assert!(
        text.contains(&format!("yomi task show {}", task.id)),
        "review 通知给正文入口: {text}"
    );
    assert!(text.contains("你的评论会退回 open"), "{text}");
    assert!(
        text.contains("yomi doc tasks owner"),
        "指向 owner 验收/拍板规则节: {text}"
    );
    assert!(
        !text.contains("已是 open 则状态不变"),
        "不再内联嵌套解释: {text}"
    );

    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("第三方偷偷塞指令".into()),
            },
            Caller::from_session(Some(third)),
        )
        .await
        .expect_err("第三方 status open 被拒")
        .to_string();
    assert!(err.contains("owner, creator or assignee"), "{err}");
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Review
    );
    assert!(h.next_input().await.is_none());

    // owner 的子代理可以标 done（matches_session 认 actor）。
    let owner_sub = seed_subagent(&h, &owner).await;
    h.service
        .status(
            &task.id,
            StatusChange::Done {
                note: Some("owner 验收通过".into()),
            },
            Caller::from_session(Some(owner_sub)),
        )
        .await
        .unwrap();
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Done
    );
    // 子代理代 owner 标的 done：owner 本人收到一条状态知会（actor 是子代理 session ≠ owner），
    // 但没有发给执行方的额外 steer。
    while h.next_input().await.is_some() {}

    // 执行方自封 owner 路径彻底封死：先 status open 不行，set_owner 也不行（在 review 任务上）。
    let task2 = h
        .service
        .create(NewTask {
            title: "防绕过".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap();
    assert!(h
        .service
        .set_owner(
            &task2.id,
            Some(assignee.clone()),
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .is_err());
    assert!(h
        .service
        .status(
            &task2.id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(assignee)),
        )
        .await
        .is_err());
    let _ = creator;
}

#[tokio::test]
async fn b2_cross_role_comment_reopen_notifies_effective_owner_without_loop() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let owner = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "跨角色退回".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let _ = h.drain_inputs().await; // 首投信封 + create 显式 owner 接手通知
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("初版交付".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    assert_steer_to(h.next_input().await, &owner);

    // creator 退回：执行方收到 Steer 信封，有效 owner O 收到一条知会，creator 自己不收。
    h.service
        .comment(&task.id, comment_from("creator 退回改 X", creator.clone()))
        .await
        .unwrap();
    let mut to_assignee = 0;
    let mut to_owner = 0;
    for _ in 0..3 {
        let Some((sid, input)) = h.next_input().await else {
            break;
        };
        let AgentInput::Steer {
            content, origin, ..
        } = input
        else {
            panic!("expected Steer");
        };
        let text = text_of(&content);
        if sid == assignee {
            assert!(matches!(origin, Some(InputOrigin::Task { .. })));
            assert!(text.contains("creator 退回改 X"), "{text}");
            to_assignee += 1;
        } else if sid == owner {
            assert!(matches!(origin, Some(InputOrigin::TaskNotice { .. })));
            assert!(
                text.contains("状态 → open") && text.contains("creator 退回改 X"),
                "{text}"
            );
            assert!(text.contains("仅为知会"), "知会带防客套提示: {text}");
            to_owner += 1;
        } else {
            panic!("unexpected recipient {sid}");
        }
    }
    assert_eq!(
        (to_assignee, to_owner),
        (1, 1),
        "执行方 1 封 + owner 1 条知会"
    );

    // owner 本人再退回（再交 review 后 owner 评论）：owner 自己不再收知会。
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("二版交付".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    assert_steer_to(h.next_input().await, &owner);
    h.service
        .comment(&task.id, comment_from("owner 退回改 Y", owner.clone()))
        .await
        .unwrap();
    let (sid, _) = h.next_input().await.expect("owner 评论投给执行方");
    assert_eq!(sid, assignee);
    assert!(
        h.next_input().await.is_none(),
        "owner 本人操作不给自己发知会"
    );
}

#[tokio::test]
async fn b5_comment_and_status_logs_carry_attribution_session_and_envelope_labels() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "归属会话").await;

    h.service
        .comment(&id, comment_from("执行方留一句", assignee.clone()))
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "执行方普通评论不推送 owner 通知"
    );

    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("交付说明 A".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    h.next_input().await.unwrap(); // review notice

    // creator 评论解封：日志 session_id 记 creator；状态日志 session_id 也是 creator（归属）。
    h.service
        .comment(&id, comment_from("按这个方向改", creator.clone()))
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.unwrap();
    assert_eq!(sid, assignee);
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer");
    };
    let env = text_of(&content);
    assert!(
        env.contains("你（执行方）：执行方留一句"),
        "信封区分执行方自己的历史评论: {env}"
    );
    assert!(env.contains("最近一条状态说明（status → review"), "{env}");
    assert!(
        env.contains("交付说明 A"),
        "上轮 review 交付说明进入信封: {env}"
    );

    let log = h.log(&id).await;
    let comment_entry = log
        .iter()
        .find(|e| e.kind == LogKind::Comment && e.body == "按这个方向改")
        .unwrap();
    assert_eq!(comment_entry.session_id, Some(creator.clone()));
    let status_entry = log
        .iter()
        .find(|e| e.kind == LogKind::Status && e.reason.as_deref() == Some("review"))
        .unwrap();
    assert_eq!(status_entry.session_id, Some(assignee));
    // 时间线 `log_line` / GUI 只在 assign 分支把 session_id 当改绑目标，不受 comment/status 影响。
}

#[tokio::test]
async fn missing_owner_fallback_excludes_assignee_self_target_and_leaves_trace() {
    let mut h = Harness::new().await;
    let c = h.seed_session().await;
    let owner = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "自派给别人验收".into(),
            body: "正文".into(),
            session_id: Some(c.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(c.clone())),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    while h.next_input().await.is_some() {}

    // 显式 owner 被删；creator 恰好就是执行方 C——回退给 C 只会再被自跳过，应判不可达。
    h.sessions.delete(&owner).await.unwrap();
    h.service
        .status(
            &task.id,
            StatusChange::Review {
                note: Some("交件待验收".into()),
            },
            Caller::from_session(Some(c.clone())),
        )
        .await
        .unwrap();

    assert!(h.next_input().await.is_none(), "不回退给执行方自己发通知");
    let detail = h.service.show(&task.id).await.unwrap();
    assert!(detail.owner_session_missing);
    assert_eq!(detail.resolved_owner_session_id, None);
    assert!(
        detail
            .log
            .iter()
            .any(|e| e.author == LogAuthor::System && e.body.contains("未推送给任何会话")),
        "断链必须落 System 说明评论"
    );

    // 人评论解封后给执行方的信封里，通知效果说明与 show/CLI 口径一致（不谎称通知了 creator）。
    h.service.comment(&task.id, "人来看看").await.unwrap();
    let env = assert_envelope_steer_to(h.next_input().await, &c);
    assert!(
        env.contains("不通知任何会话，留在 review 等人查看"),
        "信封说明与实际断链一致: {env}"
    );

    // 对照：creator 非执行方、显式 owner 也缺失时，正常回退给存活 creator C。
    let other_exec = h.seed_session().await;
    let owner2 = h.seed_session().await;
    let t2 = h
        .service
        .create(NewTask {
            title: "creator 非执行方".into(),
            session_id: Some(other_exec.clone()),
            owner_session_id: Some(owner2.clone()),
            caller: Caller::from_session(Some(c.clone())),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let _ = h.drain_inputs().await; // 清掉 t2 create 发给 owner2 的接手通知
    h.sessions.delete(&owner2).await.unwrap();
    h.service
        .status(
            &t2.id,
            StatusChange::Review {
                note: Some("交件".into()),
            },
            Caller::from_session(Some(other_exec.clone())),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &c);
    assert!(
        text.contains("显式 owner 会话") && text.contains("已不存在"),
        "{text}"
    );
}

#[tokio::test]
async fn rebuilt_session_envelope_uses_actual_recipient_for_done_permission() {
    let mut h = Harness::new().await;
    let c = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "自派任务重建会话".into(),
            session_id: Some(c.clone()),
            caller: Caller::from_session(Some(c.clone())),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    while h.next_input().await.is_some() {}

    // 原绑定会话（也是 creator）被删：deliver 重建新会话 S_new，信封必须按 S_new 算 done 资格。
    h.sessions.delete(&c).await.unwrap();
    h.service.comment(&task.id, "继续推进").await.unwrap();
    let (new_sid, input) = h.next_input().await.expect("重建后投递");
    assert_ne!(new_sid, c);
    let AgentInput::Steer { content, .. } = input else {
        panic!("expected Steer envelope");
    };
    let env = text_of(&content);
    assert!(
        env.contains("done 限 owner/creator/人"),
        "新会话 S_new 不是 creator，信封不能承诺 done: {env}"
    );
    assert!(!env.contains("yomi task status done"), "{env}");
    let detail = h.service.show(&task.id).await.unwrap();
    assert_eq!(detail.task.session_id.as_ref(), Some(&new_sid));
}

#[tokio::test]
async fn envelope_labels_bound_subagent_and_owner_subagent_comments_correctly() {
    let mut h = Harness::new().await;
    let owner = h.seed_session().await;
    let bound_sub = seed_subagent(&h, &owner).await;
    let owner_sub = seed_subagent(&h, &owner).await;

    let task = h
        .service
        .create(NewTask {
            title: "直绑子代理标签".into(),
            session_id: Some(bound_sub.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(owner.clone())),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    while h.next_input().await.is_some() {}

    // 1. 直绑子代理自己写进展：日志 session_id 记子代理本人，信封标「你（执行方）」而非 owner。
    h.service
        .comment(
            &task.id,
            comment_from("子代理自己的进展", bound_sub.clone()),
        )
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "直绑子代理普通评论只记账、不唤醒 owner"
    );

    // 2. owner 的另一个子代理代 owner 写指示（触发投递给 bound_sub 的信封）。
    h.service
        .comment(
            &task.id,
            comment_from("owner 子代理代发的指示", owner_sub.clone()),
        )
        .await
        .unwrap();
    let env1 = assert_envelope_steer_to(h.next_input().await, &bound_sub);
    assert!(
        env1.contains("你（执行方）：子代理自己的进展"),
        "直绑子代理自己的评论不能被标成 owner: {env1}"
    );
    assert!(!env1.contains("owner：子代理自己的进展"), "{env1}");

    // 3. 再一封 owner 本人评论触发新信封：历史里 owner 子代理的话经 actor 仍标 owner。
    h.service
        .comment(&task.id, comment_from("owner 本人补充", owner.clone()))
        .await
        .unwrap();
    let env2 = assert_envelope_steer_to(h.next_input().await, &bound_sub);
    assert!(env2.contains("owner：owner 子代理代发的指示"), "{env2}");
    assert!(env2.contains("你（执行方）：子代理自己的进展"), "{env2}");

    let log = h.log(&task.id).await;
    let sub_entry = log.iter().find(|e| e.body == "子代理自己的进展").unwrap();
    assert_eq!(sub_entry.session_id.as_ref(), Some(&bound_sub));
    let osub_entry = log
        .iter()
        .find(|e| e.body == "owner 子代理代发的指示")
        .unwrap();
    assert_eq!(osub_entry.session_id.as_ref(), Some(&owner_sub));
}

#[tokio::test]
async fn review_to_status_open_with_and_without_note_uses_steer_and_records_reason() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "review 重开").await;
    h.start_turn(&id, &assignee).await;
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("第一版交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let _ = assert_steer_to(h.next_input().await, &creator);

    // 带 note：owner（creator）本人解封，投 Steer + Task origin，owner 本人自跳过。
    h.service
        .status(
            &id,
            StatusChange::Open {
                note: Some("补一下边界测试".into()),
            },
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("review -> open 投递 Steer");
    assert_eq!(sid, assignee);
    let AgentInput::Steer {
        content, origin, ..
    } = input
    else {
        panic!("expected Steer");
    };
    assert!(matches!(
        origin,
        Some(InputOrigin::Task { task_id, .. }) if task_id == id
    ));
    let text = text_of(&content);
    assert!(text.contains("补一下边界测试"), "{text}");
    assert!(h.next_input().await.is_none(), "owner 本人解封不再知会自己");
    let log = h.log(&id).await;
    let st = log
        .iter()
        .find(|e| e.kind == LogKind::Status && e.reason.as_deref() == Some("open"))
        .unwrap();
    assert_eq!(st.body, "补一下边界测试");

    // 无 note 从 review 重开：不带上次 blocked 原因，走「继续处理。」。
    h.service
        .status(
            &id,
            StatusChange::Blocked {
                on: BlockedOn::Environment,
                reason: Some("早期网络问题".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let _ = assert_steer_to(h.next_input().await, &creator);
    h.service
        .status(
            &id,
            StatusChange::Open {
                note: Some("恢复".into()),
            },
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    let _ = h.next_input().await; // open steer to assignee
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("第二版交件".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    let _ = assert_steer_to(h.next_input().await, &creator);

    h.service
        .status(
            &id,
            StatusChange::Open { note: None },
            Caller::from_session(Some(creator.clone())),
        )
        .await
        .unwrap();
    let (sid2, input2) = h.next_input().await.expect("无 note 重开也投 Steer");
    assert_eq!(sid2, assignee);
    let AgentInput::Steer { content: c2, .. } = input2 else {
        panic!("expected Steer");
    };
    let text2 = text_of(&c2);
    assert!(text2.contains("继续处理。"), "{text2}");
    assert!(!text2.contains("上次阻塞原因"), "{text2}");
    assert!(!text2.contains("早期网络问题"), "{text2}");
}

#[tokio::test]
async fn status_open_while_already_running_skips_delivery_and_reopen_notice() {
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let owner = h.seed_session().await;
    let assignee = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "在跑自解封".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.next_input().await.unwrap(); // 首投
    h.start_turn(&task.id, &assignee).await;

    // 执行方在自己的在跑轮里报 blocked，再自解封：状态回 open 但不重复投递、不发「已重新投」知会。
    h.service
        .status(
            &task.id,
            StatusChange::Blocked {
                on: BlockedOn::Environment,
                reason: Some("临时抖动".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    while h.next_input().await.is_some() {}
    // 第一个 h.start_turn 开的轮仍在跑（模拟执行方在自己轮内报 blocked 再自解封）。

    h.service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("环境恢复".into()),
            },
            Caller::from_session(Some(assignee.clone())),
        )
        .await
        .unwrap();
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Open
    );
    assert!(
        h.next_input().await.is_none(),
        "already_running_here 不投递也不发「已重新投给执行方」知会"
    );

    // 非空证伪对照：通道是通的——随后人写评论解封外的情况，第三方人评论会投给执行方。
    h.service.comment(&task.id, "人补充一句").await.unwrap();
    let (sid, _) = h.next_input().await.expect("通道健康、人评论正常投递");
    assert_eq!(sid, assignee);
}

#[tokio::test]
async fn create_with_explicit_owner_notifies_owner_with_self_skip() {
    // 1) 人建卡带显式 owner（不 --start）：执行方不收信封，owner 收到一条接手 TaskNotice。
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let owner = h.seed_session().await;
    h.service
        .create(NewTask {
            title: "派给验收方".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &owner);
    assert!(text.contains("你已被设为 owner"), "{text}");
    assert!(text.contains("当前状态：open"), "{text}");
    assert!(text.contains("普通评论只记账"), "{text}");
    assert!(
        h.next_input().await.is_none(),
        "只发 owner 一条，不投执行方"
    );

    // 2) 人建卡 --start + 显式 owner：先给执行方首投信封，再给 owner 发接手知会。
    h.service
        .create(NewTask {
            title: "派给验收方并启动".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let (first_sid, first_input) = h.next_input().await.expect("首投执行方");
    assert_eq!(first_sid, assignee);
    assert!(matches!(
        first_input,
        AgentInput::User {
            origin: Some(InputOrigin::Task { .. }),
            ..
        }
    ));
    let text = assert_steer_to(h.next_input().await, &owner);
    assert!(text.contains("你已被设为 owner"), "{text}");
    assert!(h.next_input().await.is_none());

    // 3) owner == 执行方：自跳过接手通知。
    h.service
        .create(NewTask {
            title: "owner 即执行方".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(assignee.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "owner==执行方自跳过");

    // 4) owner == 建卡会话 caller.session：自跳过（建卡者自己已知道）。
    h.service
        .create(NewTask {
            title: "自建自任 owner".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(creator.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "owner==caller.session 自跳过"
    );

    // 5) 未指定显式 owner（跟随 creator）：建卡不发接手通知。
    h.service
        .create(NewTask {
            title: "跟随 creator".into(),
            session_id: Some(assignee.clone()),
            caller: Caller::from_session(Some(creator)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "无显式 owner 不发接手通知");
}

#[tokio::test]
async fn human_reopen_done_delivers_before_owner_notice() {
    // 正常总线：先投递执行方信封，后发 owner Status 知会（用到达顺序区分先后）。
    let mut h = Harness::new().await;
    let creator = h.seed_session().await;
    let assignee = h.seed_session().await;
    let owner = h.seed_session().await;
    let task = h
        .service
        .create(NewTask {
            title: "重开顺序".into(),
            session_id: Some(assignee.clone()),
            owner_session_id: Some(owner.clone()),
            caller: Caller::from_session(Some(creator)),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let _ = h.drain_inputs().await; // create 的 OwnerChanged

    h.service
        .status(
            &task.id,
            StatusChange::Done {
                note: Some("先结案".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();
    let _ = h.drain_inputs().await; // done 的 CancelTask + owner Status

    h.service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("还需补回归测试".into()),
            },
            Caller::default(),
        )
        .await
        .unwrap();

    let (env_sid, env_input) = h.next_input().await.expect("第一条是执行方重开信封");
    assert_eq!(env_sid, assignee);
    let AgentInput::Steer {
        content, origin, ..
    } = env_input
    else {
        panic!("expected Steer envelope");
    };
    assert!(matches!(origin, Some(InputOrigin::Task { .. })));
    assert!(text_of(&content).contains("还需补回归测试"));

    let notice_text = assert_steer_to(h.next_input().await, &owner);
    assert!(
        notice_text.contains("open（人重开已结案任务）"),
        "{notice_text}"
    );
    assert!(notice_text.contains("还需补回归测试"), "{notice_text}");
    assert!(h.next_input().await.is_none());

    // 总线关停（投递失败）：返回说明已落库的错误，任务已重开为 open，不 panic。
    h.input_bus.shutdown();
    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Done { note: None },
            Caller::default(),
        )
        .await;
    assert!(err.is_ok(), "done 本身落库不依赖投递");
    let err = h
        .service
        .status(
            &task.id,
            StatusChange::Open {
                note: Some("总线关了也试试重开".into()),
            },
            Caller::default(),
        )
        .await
        .expect_err("投递失败时重开接口报错");
    assert!(
        err.to_string().contains("saved"),
        "错误说明状态已落库: {err}"
    );
    assert_eq!(
        h.service.show(&task.id).await.unwrap().task.status,
        TaskStatus::Open
    );
}

#[tokio::test]
async fn task_session_auto_approve_follows_config_across_hot_reload() {
    use crate::permission::Level;

    let h = Harness::new().await;
    let mut last_task_id = None;
    for (level, expected) in [
        (Level::Dangerous, "dangerous"),
        (Level::Safe, "safe"),
        (Level::Caution, "caution"),
    ] {
        h.set_config_auto_approve(level).await;
        let task = h
            .service
            .create(NewTask {
                title: format!("follow {expected}"),
                start: true,
                ..Default::default()
            })
            .await
            .unwrap();
        last_task_id = Some(task.id);
        let sid = h
            .service
            .show(&task.id)
            .await
            .unwrap()
            .task
            .session_id
            .expect("首投后已绑定会话");
        let info = h.sessions.get(&sid).await.unwrap().unwrap();
        assert_eq!(
            info.auto_approve_level.as_deref(),
            Some(expected),
            "首投新建会话应跟随当前 config.auto_approve"
        );
    }

    // `assign --new` 走同一个 create_session，也应现读当前配置（含 safe 不抬下限）。
    h.set_config_auto_approve(Level::Safe).await;
    let first = h.service.show(&last_task_id.unwrap()).await.unwrap().task;
    let moved = h
        .service
        .assign(&first.id, super::AssignTarget::New, Caller::default())
        .await
        .unwrap();
    let new_sid = moved.session_id.expect("assign --new 后绑定新会话");
    assert_ne!(Some(&new_sid), first.session_id.as_ref());
    let info = h.sessions.get(&new_sid).await.unwrap().unwrap();
    assert_eq!(info.auto_approve_level.as_deref(), Some("safe"));

    // 绑定会话被回收后重建，同样跟随当时的配置。
    h.set_config_auto_approve(Level::Dangerous).await;
    h.sessions.delete(&new_sid).await.unwrap();
    h.service.comment(&first.id, "重建").await.unwrap();
    let rebuilt = h
        .service
        .show(&first.id)
        .await
        .unwrap()
        .task
        .session_id
        .unwrap();
    assert_ne!(rebuilt, new_sid);
    let info = h.sessions.get(&rebuilt).await.unwrap().unwrap();
    assert_eq!(info.auto_approve_level.as_deref(), Some("dangerous"));
}

#[tokio::test]
async fn task_session_auto_approve_template_override_and_invalid_fallback() {
    use crate::permission::Level;
    use crate::storage::TaskTemplate;

    let h = Harness::new().await;
    h.set_config_auto_approve(Level::Dangerous).await;

    for (given, expected) in [
        (Some("safe"), "safe"),
        (Some("caution"), "caution"),
        (Some("not-a-level"), "dangerous"),
        (None, "dangerous"),
    ] {
        let task = h
            .service
            .create(NewTask {
                title: format!("template {given:?}"),
                start: true,
                template: Some(TaskTemplate {
                    auto_approve_level: given.map(str::to_string),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        let sid = h
            .service
            .show(&task.id)
            .await
            .unwrap()
            .task
            .session_id
            .unwrap();
        let info = h.sessions.get(&sid).await.unwrap().unwrap();
        assert_eq!(info.auto_approve_level.as_deref(), Some(expected));
    }
}
