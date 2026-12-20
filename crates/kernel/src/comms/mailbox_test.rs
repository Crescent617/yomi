use super::Mailbox;
use crate::types::ContentBlock;

fn text_of_user(blocks: &[ContentBlock]) -> String {
    match &blocks[0] {
        ContentBlock::Text { text } => text.clone(),
        _ => String::new(),
    }
}

fn text(value: &str) -> ContentBlock {
    ContentBlock::Text {
        text: value.to_string(),
    }
}

#[tokio::test]
async fn queued_steer_messages_are_joined_with_blank_lines() {
    let mailbox = Mailbox::new();
    mailbox.push_steer(vec![text("[From User] first")]).await;
    mailbox
        .push_steer(vec![text("[From Agent: sub_1] second")])
        .await;

    assert_eq!(
        mailbox.try_pull_steer(20).await,
        (
            vec![
                text("[From User] first"),
                text("\n\n"),
                text("[From Agent: sub_1] second"),
            ],
            None,
        )
    );
}

#[tokio::test]
async fn steer_limit_counts_messages_instead_of_content_blocks() {
    let mailbox = Mailbox::new();
    mailbox
        .push_steer(vec![text("first"), text(" continuation")])
        .await;
    mailbox.push_steer(vec![text("second")]).await;

    assert_eq!(
        mailbox.try_pull_steer(1).await,
        (vec![text("first"), text(" continuation")], None)
    );
    assert_eq!(
        mailbox.try_pull_steer(1).await,
        (vec![text("second")], None)
    );
}

// ── 管理面（snapshot / remove / clear_scope） ────────────────────────

use crate::agent::AgentInput;
use crate::comms::{MailboxItemKind, MailboxScope};

fn user_input(value: &str) -> AgentInput {
    AgentInput::User {
        origin: None,
        content: vec![text(value)],
    }
}

#[tokio::test]
async fn snapshot_exposes_steer_and_user_in_fifo_with_ids() {
    let mailbox = Mailbox::new();
    mailbox.push(user_input("first task")).await;
    mailbox.push_steer(vec![text("mid-run note")]).await;
    mailbox.push(AgentInput::Compact).await; // 控制输入不暴露
    mailbox.push(user_input("second task")).await;

    let snap = mailbox.snapshot().await;
    assert_eq!(snap.steer.len(), 1);
    assert_eq!(snap.queue.len(), 2, "Compact must stay hidden");
    assert_eq!(snap.steer[0].kind, MailboxItemKind::Steer);
    assert_eq!(snap.steer[0].preview, "mid-run note");
    assert_eq!(snap.queue[0].preview, "first task");
    assert_eq!(snap.queue[1].preview, "second task");
    assert!(snap.steer[0].id.as_str().starts_with("mbx_"));
    assert_ne!(snap.queue[0].id, snap.queue[1].id);
    assert_eq!(
        mailbox.lens().await,
        (1, 3),
        "lens counts control inputs too"
    );
}

#[tokio::test]
async fn remove_retracts_pending_and_fails_safely() {
    let mailbox = Mailbox::new();
    mailbox.push_steer(vec![text("s")]).await;
    mailbox.push(user_input("q")).await;
    let snap = mailbox.snapshot().await;

    assert!(mailbox.remove(&snap.steer[0].id).await.is_some());
    assert!(mailbox.remove(&snap.queue[0].id).await.is_some());
    // 已移除/已消费的 id 安全失败；clear 后旧 id 也不会误中
    assert!(mailbox.remove(&snap.steer[0].id).await.is_none());
    assert!(mailbox.is_empty());
}

#[tokio::test]
async fn clear_scope_drains_selected_queues() {
    let mailbox = Mailbox::new();
    mailbox.push_steer(vec![text("s1")]).await;
    mailbox.push_steer(vec![text("s2")]).await;
    mailbox.push(user_input("q1")).await;

    assert_eq!(mailbox.clear_scope(MailboxScope::Steer).await.len(), 2);
    assert!(mailbox.is_steer_empty());
    assert!(!mailbox.is_empty());
    assert_eq!(mailbox.clear_scope(MailboxScope::All).await.len(), 1);
    assert!(mailbox.is_empty());
}

#[tokio::test]
async fn preview_flattens_and_truncates() {
    let mailbox = Mailbox::new();
    mailbox
        .push(user_input(&format!("multi\n  line {}", "x".repeat(120))))
        .await;
    let snap = mailbox.snapshot().await;
    assert!(snap.queue[0].preview.starts_with("multi line"));
    assert!(snap.queue[0].preview.ends_with('…'));
    assert!(snap.queue[0].preview.chars().count() <= 80);
}

#[tokio::test]
async fn snapshot_text_uses_user_block_without_context_or_header() {
    let mailbox = Mailbox::new();
    let header =
        "[2026-12-16 19:00:00][from: 李华儒 (ou_1)][chat_id: oc_1][msg_id: om_1][platform: feishu]";
    mailbox
        .push(AgentInput::User {
            origin: None,
            content: vec![
                text("<quoted_message>\n被引用的话\n</quoted_message>"),
                text("<recent_chat_history>\n别人说过的话\n</recent_chat_history>"),
                text(&format!("{header}\n用户真正排队的句子\n第二行")),
            ],
        })
        .await;
    let snap = mailbox.snapshot().await;
    assert_eq!(
        snap.queue[0].text.as_deref(),
        Some("用户真正排队的句子\n第二行")
    );
    assert_eq!(snap.queue[0].preview, "用户真正排队的句子 第二行");

    mailbox
        .push_steer(vec![text(&format!("[From User] {header}\n插一句"))])
        .await;
    let snap = mailbox.snapshot().await;
    assert_eq!(snap.steer[0].text.as_deref(), Some("插一句"));
}

#[tokio::test]
async fn snapshot_text_skips_image_annotations_and_notices() {
    let mailbox = Mailbox::new();
    let tmp = tempfile::tempdir().unwrap();
    let header =
        "[2026-12-16 19:00:00][from: 李华儒 (ou_1)][chat_id: oc_1][msg_id: om_1][platform: feishu]";
    let img = |url: &str| ContentBlock::ImageUrl {
        image_url: url.to_string().into(),
    };

    // 与 conductor 入队前一致走真实 process_image_blocks：用户正文后追加图片路径标注与缺失占位。
    let user_blocks = crate::utils::asset::process_image_blocks(
        vec![
            text("<quoted_message>\n被引用的话\n</quoted_message>"),
            text(&format!("{header}\n看图说话")),
            img("data:image/png;base64,aGVsbG8tcG5n"),
            img("asset://deadbeef0123456789abcdef0123456789abcdef0123456789abcdef0123456789.png"),
        ],
        tmp.path(),
    )
    .await;
    let mut content = user_blocks;
    // append_message_images 在末尾追加下载失败与超限省略提示 Text。
    content.push(text("[Failed to download image: timeout]"));
    content.push(text("[2 more image(s) omitted]"));
    mailbox
        .push(AgentInput::User {
            origin: None,
            content,
        })
        .await;

    // 纯图片普通消息：msg.content 的用户块只有单行 header，后接图片与路径标注。
    let pure_img = crate::utils::asset::process_image_blocks(
        vec![text(header), img("data:image/png;base64,aGVsbG8tcG5n")],
        tmp.path(),
    )
    .await;
    mailbox
        .push(AgentInput::User {
            origin: None,
            content: pure_img,
        })
        .await;

    // steer 用户块带 [From User] 前缀且尾置 [image N: ...] 标注。
    let steer_blocks = crate::utils::asset::process_image_blocks(
        vec![
            text(&format!("[From User] {header}\n插一句")),
            img("data:image/png;base64,aGVsbG8tcG5n"),
        ],
        tmp.path(),
    )
    .await;
    mailbox.push_steer(steer_blocks).await;

    let snap = mailbox.snapshot().await;
    assert_eq!(snap.queue[0].text.as_deref(), Some("看图说话"));
    assert_eq!(snap.queue[0].preview, "看图说话");
    assert!(snap.queue[0].has_image);

    assert_eq!(snap.queue[1].text, None);
    assert_eq!(snap.queue[1].preview, "[non-text content]");
    assert!(snap.queue[1].has_image);

    assert_eq!(snap.steer[0].text.as_deref(), Some("插一句"));
    assert_eq!(snap.steer[0].preview, "插一句");
}

#[test]
fn mailbox_item_deserializes_without_has_image() {
    // 旧 daemon（0.7.96）的快照没有 has_image：新前端必须能反序列化。
    let json = serde_json::json!({
        "id": "mbx_1",
        "kind": "queue",
        "preview": "hello",
        "text": "hello",
        "blocks_len": 1,
        "enqueued_at": "2026-08-18T00:00:00Z"
    });
    let item: crate::comms::MailboxItem = serde_json::from_value(json).unwrap();
    assert!(!item.has_image);
}

#[tokio::test]
async fn retract_task_removes_only_matching_task_envelopes() {
    use crate::types::{InputOrigin, TaskId};

    let mailbox = Mailbox::new();
    let task_a = TaskId(1);
    let task_b = TaskId(2);
    let task_origin = |id| {
        Some(InputOrigin::Task {
            task_id: id,
            turn_seq: None,
        })
    };
    let user_for = |id, body: &str| AgentInput::User {
        content: vec![text(body)],
        origin: task_origin(id),
    };

    mailbox.push(user_for(task_a, "a-queued")).await;
    mailbox.push(user_for(task_b, "b-queued")).await;
    mailbox.push(user_input("plain")).await;
    mailbox
        .push(AgentInput::Steer {
            user_initiated: false,
            content: vec![text("a-steer")],
            origin: task_origin(task_a),
        })
        .await;
    mailbox.push_steer(vec![text("plain-steer")]).await;

    assert!(mailbox.has_task(task_a).await, "normal + steer 里有任务 A");
    assert!(mailbox.has_task(task_b).await);
    assert!(!mailbox.has_task(TaskId(99)).await);
    assert_eq!(mailbox.retract_task(task_a, chrono::Utc::now()).await, 2);
    assert!(!mailbox.has_task(task_a).await, "撤回后双队列都无任务 A");
    assert!(mailbox.has_task(task_b).await);
    assert_eq!(
        mailbox.retract_task(task_a, chrono::Utc::now()).await,
        0,
        "重复撤回幂等"
    );

    let (steers, origin) = mailbox.try_pull_steer(20).await;
    assert_eq!(steers, vec![text("plain-steer")]);
    assert_eq!(origin, None);
    let queued = mailbox.try_pull(10).await;
    assert_eq!(queued.len(), 2, "任务 B 与普通消息保留");
    assert!(matches!(
        &queued[0],
        AgentInput::User { origin: Some(InputOrigin::Task { task_id, .. }), .. } if *task_id == task_b
    ));
    assert!(matches!(&queued[1], AgentInput::User { origin: None, .. }));
}

#[tokio::test]
async fn idle_steer_batches_only_same_origin() {
    use crate::types::{InputOrigin, TaskId};

    let mailbox = Mailbox::new();
    let task_origin = |id| {
        Some(InputOrigin::Task {
            task_id: TaskId(id),
            turn_seq: None,
        })
    };
    let steer_for = |origin, body: &str| AgentInput::Steer {
        user_initiated: false,
        content: vec![text(body)],
        origin,
    };

    mailbox.push_steer(vec![text("plain-1")]).await;
    mailbox.push(steer_for(task_origin(7), "t7-a")).await;
    mailbox.push(steer_for(task_origin(7), "t7-b")).await;
    mailbox.push_steer(vec![text("plain-2")]).await;
    mailbox.push(steer_for(task_origin(8), "t8-a")).await;

    assert_eq!(
        mailbox.try_pull_steer(20).await,
        (vec![text("plain-1")], None)
    );
    let (batch, origin) = mailbox.try_pull_steer(20).await;
    assert_eq!(batch, vec![text("t7-a"), text("\n\n"), text("t7-b")]);
    assert!(matches!(
        origin,
        Some(InputOrigin::Task {
            task_id: TaskId(7),
            ..
        })
    ));
    assert_eq!(
        mailbox.try_pull_steer(20).await,
        (vec![text("plain-2")], None)
    );
    let (batch, origin) = mailbox.try_pull_steer(20).await;
    assert_eq!(batch, vec![text("t8-a")]);
    assert!(matches!(
        origin,
        Some(InputOrigin::Task {
            task_id: TaskId(8),
            ..
        })
    ));
    assert!(mailbox.is_steer_empty());
}

#[tokio::test]
async fn mid_turn_steer_takes_only_plain_or_running_task() {
    use crate::types::{InputOrigin, TaskId};

    let mailbox = Mailbox::new();
    let running = Some(InputOrigin::Task {
        task_id: TaskId(7),
        turn_seq: Some(3),
    });
    let task_origin = |id| {
        Some(InputOrigin::Task {
            task_id: TaskId(id),
            turn_seq: None,
        })
    };
    let steer_for = |origin, body: &str| AgentInput::Steer {
        user_initiated: false,
        content: vec![text(body)],
        origin,
    };

    mailbox.push_steer(vec![text("plain")]).await;
    mailbox
        .push(steer_for(task_origin(7), "t7-correction"))
        .await;
    mailbox.push(steer_for(task_origin(8), "t8-comment")).await;

    let (batch, _) = mailbox.try_pull_turn_steer(20, running.as_ref()).await;
    assert_eq!(
        batch,
        vec![text("plain"), text("\n\n"), text("t7-correction")]
    );
    assert_eq!(mailbox.lens().await.0, 1, "异任务 steer 留待空闲起轮");

    let (batch, origin) = mailbox.try_pull_steer(20).await;
    assert_eq!(batch, vec![text("t8-comment")]);
    assert!(matches!(
        origin,
        Some(InputOrigin::Task {
            task_id: TaskId(8),
            ..
        })
    ));
}

#[tokio::test]
async fn plain_chat_turn_defers_task_steer() {
    use crate::types::{InputOrigin, TaskId};

    let mailbox = Mailbox::new();
    mailbox.push_steer(vec![text("chat-steer")]).await;
    mailbox
        .push(AgentInput::Steer {
            user_initiated: false,
            content: vec![text("t8-comment")],
            origin: Some(InputOrigin::Task {
                task_id: TaskId(8),
                turn_seq: None,
            }),
        })
        .await;

    let (batch, _) = mailbox.try_pull_turn_steer(20, None).await;
    assert_eq!(batch, vec![text("chat-steer")]);
    assert_eq!(mailbox.lens().await.0, 1, "普通对话轮不吞任务 steer");
}

#[tokio::test]
async fn retract_task_only_removes_entries_at_or_before_cutoff() {
    use crate::types::{InputOrigin, TaskId};

    let mailbox = Mailbox::new();
    let task_a = TaskId(7);
    let task_b = TaskId(8);
    let task_user = |id, body: &str| AgentInput::User {
        content: vec![text(body)],
        origin: Some(InputOrigin::Task {
            task_id: id,
            turn_seq: None,
        }),
    };

    mailbox.push(task_user(task_a, "a-old-normal")).await;
    mailbox
        .push(AgentInput::Steer {
            user_initiated: false,
            content: vec![text("a-old-steer")],
            origin: Some(InputOrigin::Task {
                task_id: task_a,
                turn_seq: None,
            }),
        })
        .await;
    let cutoff = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    mailbox.push(task_user(task_a, "a-new-normal")).await;
    mailbox
        .push(AgentInput::Steer {
            user_initiated: false,
            content: vec![text("a-new-steer")],
            origin: Some(InputOrigin::Task {
                task_id: task_a,
                turn_seq: None,
            }),
        })
        .await;
    mailbox.push(task_user(task_b, "b-normal")).await;

    assert_eq!(
        mailbox.retract_task(task_a, cutoff).await,
        2,
        "只撤水位前两件 A"
    );
    assert!(mailbox.has_task(task_a).await, "水位后新投的 A 信封仍保留");
    assert!(mailbox.has_task(task_b).await);

    let (steers, _) = mailbox.try_pull_steer(10).await;
    assert_eq!(steers, vec![text("a-new-steer")]);
    let queued = mailbox.try_pull(10).await;
    assert_eq!(queued.len(), 2);
    assert!(
        matches!(&queued[0], AgentInput::User { content, .. } if text_of_user(content) == "a-new-normal")
    );
    assert!(
        matches!(&queued[1], AgentInput::User { content, .. } if text_of_user(content) == "b-normal")
    );
}

#[tokio::test]
async fn during_turn_steer_skips_blocker_and_keeps_remaining_order() {
    use crate::types::{InputOrigin, TaskId};

    let mailbox = Mailbox::new();
    let running = Some(InputOrigin::Task {
        task_id: TaskId(7),
        turn_seq: Some(3),
    });
    let task_steer = |id: i64, body: &str| AgentInput::Steer {
        user_initiated: false,
        content: vec![text(body)],
        origin: Some(InputOrigin::Task {
            task_id: TaskId(id),
            turn_seq: None,
        }),
    };

    // 队头是异任务 Task 8：旧逻辑在第一个不匹配项 break，把后面的 Task{7}
    // 纠偏和普通人类 steer 全堵在队列里（C2 队头阻塞回归）。
    mailbox.push(task_steer(8, "t8-a")).await;
    mailbox.push_steer(vec![text("plain-1")]).await;
    mailbox.push(task_steer(7, "t7-a")).await;
    mailbox.push(task_steer(8, "t8-b")).await;
    mailbox.push(task_steer(7, "t7-b")).await;
    mailbox.push_steer(vec![text("plain-2")]).await;

    let (batch, _) = mailbox.try_pull_turn_steer(20, running.as_ref()).await;
    assert_eq!(
        batch,
        vec![
            text("plain-1"),
            text("\n\n"),
            text("t7-a"),
            text("\n\n"),
            text("t7-b"),
            text("\n\n"),
            text("plain-2"),
        ],
        "同任务纠偏与无来源插话跨过队头异任务 steer 被消费"
    );

    let snap = mailbox.snapshot().await;
    let left: Vec<&str> = snap
        .steer
        .iter()
        .filter_map(|i| i.text.as_deref())
        .collect();
    assert_eq!(left, vec!["t8-a", "t8-b"], "未消费项保持原相对顺序");

    // count 上限同样按匹配项计，不消耗配额在不匹配项上。
    let (capped, _) = mailbox.try_pull_turn_steer(1, running.as_ref()).await;
    assert!(capped.is_empty(), "队列里只剩 Task 8 时不应取到任何条目");
    assert_eq!(mailbox.lens().await.0, 2);
}

#[tokio::test]
async fn task_notice_steer_isolated_during_turn_and_batched_by_source_when_idle() {
    use crate::types::{InputOrigin, TaskId};

    let notice = |id: i64, body: &str| AgentInput::Steer {
        user_initiated: false,
        content: vec![text(body)],
        origin: Some(InputOrigin::TaskNotice {
            task_id: TaskId(id),
        }),
    };

    // 普通轮（origin=None）运行中：TaskNotice 不并入，只取普通 steer。
    let mb = Mailbox::new();
    mb.push(notice(1, "notice-1")).await;
    mb.push_steer(vec![text("human")]).await;
    let (batch, _) = mb.try_pull_turn_steer(20, None).await;
    assert_eq!(batch, vec![text("human")]);
    assert_eq!(mb.lens().await.0, 1);

    // 任务轮运行中：TaskNotice{1} 不并入 Task{1}（避免共享任务轮预算/污染当前轮）。
    let task1 = Some(InputOrigin::Task {
        task_id: TaskId(1),
        turn_seq: Some(2),
    });
    let (batch, _) = mb.try_pull_turn_steer(20, task1.as_ref()).await;
    assert!(batch.is_empty(), "Task 轮不消费 TaskNotice steer");
    assert_eq!(mb.lens().await.0, 1);

    // TaskNotice{1} 轮运行中：同 task_id 通知与普通 steer 可并入，异 task_id 通知留下。
    mb.push(notice(1, "notice-1-more")).await;
    mb.push(notice(2, "notice-2")).await;
    let current_notice = Some(InputOrigin::TaskNotice { task_id: TaskId(1) });
    let (batch, _) = mb.try_pull_turn_steer(20, current_notice.as_ref()).await;
    assert_eq!(
        batch,
        vec![text("notice-1"), text("\n\n"), text("notice-1-more")]
    );
    assert_eq!(mb.lens().await.0, 1, "只剩 notice-2");

    // 空闲 StartTurn：相同 task_id 的 TaskNotice 合并起一轮，不同 task_id 与普通 steer 各自后续起轮。
    let mb2 = Mailbox::new();
    mb2.push(notice(5, "n5-a")).await;
    mb2.push(notice(5, "n5-b")).await;
    mb2.push(notice(6, "n6")).await;
    mb2.push_steer(vec![text("plain")]).await;

    let (b1, o1) = mb2.try_pull_steer(20).await;
    assert_eq!(b1, vec![text("n5-a"), text("\n\n"), text("n5-b")]);
    assert_eq!(o1, Some(InputOrigin::TaskNotice { task_id: TaskId(5) }));

    let (b2, o2) = mb2.try_pull_steer(20).await;
    assert_eq!(b2, vec![text("n6")]);
    assert_eq!(o2, Some(InputOrigin::TaskNotice { task_id: TaskId(6) }));

    let (b3, o3) = mb2.try_pull_steer(20).await;
    assert_eq!(b3, vec![text("plain")]);
    assert_eq!(o3, None);
    assert!(mb2.is_steer_empty());

    // wire 外部标签名固定为 snake_case `task_notice`（前端 `origin` 按此键判断）。
    let v = serde_json::to_value(&InputOrigin::TaskNotice {
        task_id: TaskId(12),
    })
    .unwrap();
    assert_eq!(v, serde_json::json!({"task_notice": {"task_id": 12}}));
}

#[tokio::test]
async fn retract_task_and_has_task_preserve_task_notice() {
    use crate::types::{InputOrigin, TaskId};

    let mailbox = Mailbox::new();
    let task_id = TaskId(42);
    mailbox
        .push(AgentInput::Steer {
            user_initiated: false,
            content: vec![text("owner 通知一")],
            origin: Some(InputOrigin::TaskNotice { task_id }),
        })
        .await;
    mailbox
        .push(AgentInput::Steer {
            user_initiated: false,
            content: vec![text("执行方信封")],
            origin: Some(InputOrigin::Task {
                task_id,
                turn_seq: None,
            }),
        })
        .await;

    assert!(
        mailbox.has_task(task_id).await,
        "有 Task 信封时 has_task 为真"
    );
    let cutoff = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    assert_eq!(
        mailbox.retract_task(task_id, cutoff).await,
        1,
        "只撤 Task 信封"
    );
    assert!(
        !mailbox.has_task(task_id).await,
        "只剩 TaskNotice 时 has_task 为 false（不把它当任务待跑信封）"
    );
    assert_eq!(
        mailbox.retract_task(task_id, chrono::Utc::now()).await,
        0,
        "再次 retract_task 也不会撤回 TaskNotice"
    );

    let (batch, origin) = mailbox.try_pull_steer(10).await;
    assert_eq!(batch, vec![text("owner 通知一")]);
    assert_eq!(origin, Some(InputOrigin::TaskNotice { task_id }));
}

// ── user-triggered steer detection & broadcast wait ───────────────────────

use crate::types::{InputOrigin, TaskId};
use std::time::Duration;

fn task_origin(id: i64) -> InputOrigin {
    InputOrigin::Task {
        task_id: TaskId(id),
        turn_seq: None,
    }
}

#[tokio::test]
async fn has_user_steer_only_matches_user_initiated_accepted_steer() {
    let mb = Mailbox::new();
    assert!(!mb.has_user_steer(None).await);

    // 内部回信 / 后台任务 steer（非用户触发）不算。
    mb.push(AgentInput::steer(vec![text("[From Agent: sub_1] done")]))
        .await;
    mb.push(AgentInput::Steer {
        content: vec![text("[From User] internal with user prefix")],
        origin: None,
        user_initiated: false,
    })
    .await;
    assert!(!mb.has_user_steer(None).await);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), mb.wait_for_user_steer(None))
            .await
            .is_err(),
        "non-user steer must not wake user-steer waiter"
    );

    // 用户触发但来源在轮中不可消费的 steer 也不算（防御性；当前用户 steer 均 origin=None）。
    mb.push(AgentInput::Steer {
        content: vec![text("foreign task comment")],
        origin: Some(task_origin(2)),
        user_initiated: true,
    })
    .await;
    assert!(!mb.has_user_steer(Some(&task_origin(1))).await);

    // 用户触发且无来源：无论当前轮来源是什么都可消费。
    mb.push(AgentInput::user_steer(vec![text("human插话")]))
        .await;
    assert!(mb.has_user_steer(None).await);
    assert!(mb.has_user_steer(Some(&task_origin(1))).await);
    tokio::time::timeout(
        Duration::from_millis(40),
        mb.wait_for_user_steer(Some(&task_origin(1))),
    )
    .await
    .expect("queued user steer returns immediately");

    // 只 peek 不 pop：队列长度不变，拉取仍归 Streaming / Idle 臂统一做。
    assert_eq!(mb.lens().await.0, 4);
}

#[tokio::test]
async fn wait_for_user_steer_wakes_all_concurrent_waiters() {
    let mb = std::sync::Arc::new(Mailbox::new());
    let mut handles = Vec::new();
    for _ in 0..5 {
        let mb = std::sync::Arc::clone(&mb);
        handles.push(tokio::spawn(async move {
            mb.wait_for_user_steer(None).await;
        }));
    }
    // 先推非用户 steer：不应唤醒任何 waiter。
    mb.push(AgentInput::steer(vec![text("bg shell result")]))
        .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        handles.iter().all(|h| !h.is_finished()),
        "internal steer woke a user-steer waiter"
    );

    mb.push(AgentInput::user_steer(vec![text("wake everyone")]))
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        for h in handles {
            h.await.unwrap();
        }
    })
    .await
    .expect("all concurrent user-steer waiters must wake on one push");
}

#[tokio::test]
async fn wait_for_user_steer_handles_racing_push_before_registration() {
    for _ in 0..20 {
        let mb = std::sync::Arc::new(Mailbox::new());
        let mb2 = std::sync::Arc::clone(&mb);
        let pusher = tokio::spawn(async move {
            tokio::task::yield_now().await;
            mb2.push(AgentInput::user_steer(vec![text("race")])).await;
        });
        tokio::time::timeout(Duration::from_secs(1), mb.wait_for_user_steer(None))
            .await
            .expect("must not miss push racing with wait registration");
        pusher.await.unwrap();
    }
}

#[tokio::test]
async fn user_steer_behind_internal_backlog_still_peeks_and_pulls_in_first_batch() {
    let mb = Mailbox::new();
    for i in 0..20 {
        mb.push(AgentInput::steer(vec![text(&format!("internal-{i}"))]))
            .await;
    }
    mb.push(AgentInput::user_steer(vec![text("urgent-user")]))
        .await;

    // 第 21 条用户 steer 也必须 peek 命中（否则 ExecutingTool 中无人拉前 20 条会自锁）。
    assert!(mb.has_user_steer(None).await);
    assert_eq!(mb.lens().await.0, 21);

    // 下一次轮内拉取当批即包含用户 steer，其余名额留给前 19 条内部 steer，合并仍按原顺序。
    let (merged, _) = mb.try_pull_turn_steer(20, None).await;
    let merged_text: String = merged.iter().filter_map(|b| b.as_text()).collect();
    assert!(merged_text.contains("urgent-user"), "{merged_text}");
    assert!(merged_text.contains("internal-0"), "{merged_text}");
    assert!(merged_text.contains("internal-18"), "{merged_text}");
    assert!(!merged_text.contains("internal-19"), "{merged_text}");
    assert!(
        merged_text.find("internal-18").unwrap() < merged_text.find("urgent-user").unwrap(),
        "merged text keeps queue FIFO order: {merged_text}"
    );
    assert_eq!(mb.lens().await.0, 1);
    assert!(!mb.has_user_steer(None).await);
}
