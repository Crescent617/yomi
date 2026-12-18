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
