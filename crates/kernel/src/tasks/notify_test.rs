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

fn assert_steer_to(got: Option<(SessionId, AgentInput)>, expected_sid: &SessionId) -> String {
    let (sid, input) = got.expect("expected a Steer notification");
    assert_eq!(&sid, expected_sid);
    let AgentInput::Steer { content, origin } = input else {
        panic!("expected Steer");
    };
    assert_eq!(origin, None, "回报 creator 不挂任务 origin，不污染其轮次账");
    text_of(&content)
}

#[tokio::test]
async fn create_records_valid_creator_and_ignores_stale_caller() {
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

    let stale = h
        .service
        .create(NewTask {
            title: "失效环境".into(),
            caller: Caller::from_session(Some(SessionId::new())),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(stale.creator_session_id, None);

    let human = h.new_task("人建的").await;
    assert_eq!(human.creator_session_id, None);
}

#[tokio::test]
async fn assignee_comment_steers_creator_without_task_origin() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "修登录页").await;

    h.service
        .comment(&id, comment_from("先用 mock 还是等网关？", assignee))
        .await
        .unwrap();

    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains(&format!("[task #{id}] 修登录页")), "{text}");
    assert!(text.contains("先用 mock 还是等网关？"), "{text}");
    assert!(text.contains("补充指示或要求修改"), "{text}");
    assert!(!text.contains("非必要不回复"), "{text}");
    assert!(!text.contains("执行方完成后会自行报"), "{text}");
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
    assert!(text.contains("blocked:human"), "{text}");
    assert!(text.contains("选 A 还是 B"), "{text}");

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
    let AgentInput::Steer { content, origin } = input else {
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
        AgentInput::CancelTask { task_id } if task_id == id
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
        let AgentInput::Steer { content, origin } = input else {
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
async fn stale_caller_session_is_treated_as_human() {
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

    // 会话已删的 `$YOMI_SESSION_ID`：按人处理，记 Human 并解封投递。
    h.service
        .comment(&id, comment_from("按原范围做", SessionId::new()))
        .await
        .unwrap();

    let detail = h.service.show(&id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Open);
    let comment = detail
        .log
        .iter()
        .find(|e| e.kind == LogKind::Comment)
        .unwrap();
    assert_eq!(comment.author, LogAuthor::Human);
    let (sid, input) = h.next_input().await.unwrap();
    assert_eq!(sid, assignee);
    assert!(matches!(
        input,
        AgentInput::Steer {
            origin: Some(InputOrigin::Task { .. }),
            ..
        }
    ));
}

#[tokio::test]
async fn direct_reopen_delivers_resume_envelope_but_self_reopen_does_not() {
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
            Caller::from_session(Some(creator)),
        )
        .await
        .unwrap();
    let (sid, input) = h.next_input().await.expect("creator 重开投复工信封");
    assert_eq!(sid, assignee);
    let AgentInput::User { content, origin } = input else {
        panic!("expected User input");
    };
    assert!(matches!(
        origin,
        Some(InputOrigin::Task { task_id, .. }) if task_id == id
    ));
    assert!(text_of(&content).contains("网络恢复，继续"));

    // assignee 自己重开：只改账，不重复投递。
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
            Caller::from_session(Some(assignee)),
        )
        .await
        .unwrap();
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
        AgentInput::CancelTask { task_id } if task_id == task.id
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
    assert!(text.contains("人：状态 → blocked:human") && text.contains("等确认"));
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
            assert!(matches!(input, AgentInput::CancelTask { task_id } if task_id == id));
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
async fn legacy_agent_without_session_is_assignee_and_needs_review() {
    let mut h = Harness::new().await;
    let (id, creator, assignee) = started_pair(&mut h, "旧客户端").await;
    h.start_turn(&id, &assignee).await;
    let legacy_agent = || Caller {
        session_id: None,
        fallback_author: Some(LogAuthor::Agent),
    };

    // 旧端执行方评论仍回报 creator（新的中性尾注）。
    h.service
        .comment(&id, CommentInput::new("旧端评论", legacy_agent()))
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("旧端评论") && text.contains("补充指示或要求修改"));
    assert!(!text.contains("非必要不回复"));

    // 旧端没有 caller_session_id，按执行方处理：不能自己 done，只能交 review。
    let err = h
        .service
        .status(&id, StatusChange::Done { note: None }, legacy_agent())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("owner or creator"), "{err}");
    h.service
        .status(
            &id,
            StatusChange::Review {
                note: Some("旧端交件".into()),
            },
            legacy_agent(),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("执行方提交待验收"), "{text}");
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
    let (id, _creator, assignee) = started_pair(&mut h, "无备注重开").await;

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
    let (sid, input) = h.next_input().await.expect("无备注重开也投复工信封");
    assert_eq!(sid, assignee);
    let AgentInput::User { content, .. } = input else {
        panic!("expected User input");
    };
    let text = text_of(&content);
    assert!(text.contains("这一轮的输入："), "{text}");
    assert!(text.contains("上次阻塞原因：缺网关凭证"), "{text}");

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
    h.next_input().await.unwrap();
    h.service
        .status(&id, StatusChange::Open { note: None }, Caller::default())
        .await
        .unwrap();
    let (_, input) = h.next_input().await.expect("第二次重开");
    let AgentInput::User { content, .. } = input else {
        panic!("expected User input");
    };
    assert!(text_of(&content).contains("上次阻塞于 dependency，未注明原因"));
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

    // 执行方子代理评论：归到执行方，回报 creator。
    h.service
        .comment(&id, comment_from("子代理查到一半", assignee_sub.clone()))
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(
        text.contains("执行方评论") && text.contains("子代理查到一半"),
        "{text}"
    );
    assert!(h.next_input().await.is_none());

    // 发起方子代理评论：归到发起方，steer 执行方。
    h.service
        .comment(&id, comment_from("按子代理说的方向继续", creator_sub))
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

    // 任务直接绑在子代理会话上并把它设为 owner：子代理本人可结案，且不自取消。
    let direct = h
        .service
        .create(NewTask {
            title: "直绑子代理".into(),
            session_id: Some(assignee_sub.clone()),
            owner_session_id: Some(assignee_sub.clone()),
            caller: Caller::from_session(Some(creator.clone())),
            ..Default::default()
        })
        .await
        .unwrap();
    h.start_turn(&direct.id, &assignee_sub).await;
    h.service
        .comment(
            &direct.id,
            comment_from("直绑子代理进展", assignee_sub.clone()),
        )
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "owner 就是执行会话时不给自己发通知"
    );
    h.service
        .status(
            &direct.id,
            StatusChange::Done { note: None },
            Caller::from_session(Some(assignee_sub)),
        )
        .await
        .unwrap();
    assert!(
        h.next_input().await.is_none(),
        "直绑子代理自报 done 不得自取消"
    );

    // 第三方 agent 改状态：回报里标明第三方 agent。
    let third = h.seed_session().await;
    h.service
        .status(
            &by_sub.id,
            StatusChange::Cancelled { note: None },
            Caller::from_session(Some(third)),
        )
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("第三方 agent：状态 → cancelled"), "{text}");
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
    assert!(h.next_input().await.is_none(), "转让 owner 不投递");

    // 执行方回报去新 owner，不去 creator。
    h.service
        .comment(&id, comment_from("进展 50%", assignee.clone()))
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &owner);
    assert!(text.contains("进展 50%"), "{text}");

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

    // 清空 owner：回报回到 creator；原 owner 变成第三方，只记账不投递。
    h.service
        .set_owner(&id, None, Caller::from_session(Some(creator.clone())))
        .await
        .unwrap();
    h.service
        .comment(&id, comment_from("回给 creator", assignee.clone()))
        .await
        .unwrap();
    let text = assert_steer_to(h.next_input().await, &creator);
    assert!(text.contains("回给 creator"), "{text}");
    h.service
        .comment(&id, comment_from("原 owner 说一句", owner))
        .await
        .unwrap();
    assert!(h.next_input().await.is_none(), "第三方评论只记账");

    // 缺会话报错；同值重复设置幂等。
    let err = h
        .service
        .set_owner(&id, Some(crate::types::SessionId::new()), Caller::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not exist"), "{err}");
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
