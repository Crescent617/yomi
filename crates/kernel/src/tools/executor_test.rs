use super::*;
use crate::types::ToolOutputBlock;
use crate::utils::image::test_utils::{noisy_png, to_data_url};

fn image_url_of(msg: &Message) -> &str {
    msg.content
        .iter()
        .find_map(|b| {
            if let ContentBlock::ImageUrl { image_url } = b {
                Some(image_url.url.as_str())
            } else {
                None
            }
        })
        .expect("image block")
}

#[tokio::test]
async fn tool_result_image_stays_within_provider_cap() {
    let png = noisy_png(2000, 1300);
    let url = to_data_url("image/png", &png);
    let output = ToolOutput::image(url);

    let (_, mut msg) = build_tool_result(
        "call-1",
        "screenshot",
        &output,
        0,
        MessageId::new(),
        10_000,
        None,
    );
    // Mirror the tool_exec call site: normalization is a separate step.
    crate::utils::image::normalize_image_blocks(&mut msg.content).await;

    let url = image_url_of(&msg);
    assert!(
        url.starts_with("data:image/jpeg;base64,"),
        "recompressed: {}...",
        &url[..30]
    );
    let b64 = url.split_once(',').unwrap().1;
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).unwrap();
    assert!(
        bytes.len() <= crate::utils::image::MAX_EMBED_IMAGE_BYTES,
        "{} bytes",
        bytes.len()
    );
}

#[tokio::test]
async fn tool_result_small_image_and_remote_url_untouched() {
    let small = to_data_url("image/png", &noisy_png(16, 16));
    let output = ToolOutput {
        contents: vec![
            ToolOutputBlock::Image {
                url: small.clone(),
                mime_type: None,
            },
            ToolOutputBlock::Image {
                url: "https://example.com/x.png".into(),
                mime_type: None,
            },
        ],
        is_error: false,
    };

    let (_, mut msg) = build_tool_result(
        "call-1",
        "screenshot",
        &output,
        0,
        MessageId::new(),
        10_000,
        None,
    );
    crate::utils::image::normalize_image_blocks(&mut msg.content).await;

    let urls: Vec<&str> = msg
        .content
        .iter()
        .filter_map(|b| {
            if let ContentBlock::ImageUrl { image_url } = b {
                Some(image_url.url.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(urls, [small.as_str(), "https://example.com/x.png"]);
}

fn message_text(msg: &Message) -> &str {
    msg.content
        .iter()
        .find_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("text block")
}

#[tokio::test]
async fn oversized_output_spills_full_text_and_truncates_with_path() {
    let data_dir = tempfile::tempdir().unwrap();
    let full = format!("HEAD{}TAIL", "x".repeat(2_000));
    let output = ToolOutput::text(&full);
    let max_len = 256;
    let msg_id = MessageId::new();

    let spill = spill_tool_output(data_dir.path(), "sess-1", "call-1", &msg_id, &full)
        .await
        .expect("oversized output should spill");

    assert_eq!(
        spill,
        data_dir
            .path()
            .join("run")
            .join("tool_outputs")
            .join("sess-1")
            .join(format!("call-1-{}.txt", msg_id.as_str()))
    );
    assert_eq!(tokio::fs::read_to_string(&spill).await.unwrap(), full);

    let (event, msg) = build_tool_result(
        "call-1",
        "web_search",
        &output,
        3,
        msg_id,
        max_len,
        Some(&spill),
    );
    let text = message_text(&msg);
    assert!(text.len() <= max_len, "{} bytes", text.len());
    assert!(text.starts_with("HEAD"), "{text}");
    assert!(text.contains("TAIL"), "{text}");
    assert!(
        text.contains(&format!("Full output: {}", spill.display())),
        "{text}"
    );

    match event {
        ToolEvent::End {
            content_blocks,
            is_error,
            ..
        } => {
            assert!(!is_error);
            assert_eq!(
                content_blocks,
                vec![ToolOutputBlock::Text {
                    text: text.to_string()
                }]
            );
        }
        other => panic!("expected End event, got {other:?}"),
    }
}

#[test]
fn generic_limit_skips_small_output_and_self_truncating_tools() {
    let small = ToolOutput::text("short");
    assert!(!generic_output_exceeds_limit("web_search", &small, 256));

    let large = ToolOutput::text("y".repeat(2_000));
    assert!(generic_output_exceeds_limit("web_search", &large, 256));
    for tool in ["read", "shell"] {
        assert!(!generic_output_exceeds_limit(tool, &large, 256));
    }
}

#[tokio::test]
async fn spill_sanitizes_path_traversal_in_ids() {
    let data_dir = tempfile::tempdir().unwrap();
    let full = "z".repeat(2_000);
    let msg_id = MessageId::from("msg_../1");

    let spill = spill_tool_output(
        data_dir.path(),
        "../../outside",
        "../nested/call",
        &msg_id,
        &full,
    )
    .await
    .expect("sanitized spill should succeed");

    let base = data_dir
        .path()
        .join("run")
        .join("tool_outputs")
        .join("______outside");
    assert_eq!(spill, base.join("___nested_call-msg____1.txt"));
    assert!(spill.starts_with(data_dir.path()));
    assert_eq!(tokio::fs::read_to_string(&spill).await.unwrap(), full);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = tokio::fs::metadata(&spill)
            .await
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "spilled output must be private");
    }
}

#[tokio::test]
async fn repeated_call_id_across_turns_does_not_overwrite_spill() {
    let data_dir = tempfile::tempdir().unwrap();
    let first = ToolOutput::text("a".repeat(2_000));
    let second = ToolOutput::text("b".repeat(2_000));

    let p1 = spill_tool_output(
        data_dir.path(),
        "sess-1",
        "call_0",
        &MessageId::new(),
        &full_output_text(&first),
    )
    .await
    .unwrap();
    let p2 = spill_tool_output(
        data_dir.path(),
        "sess-1",
        "call_0",
        &MessageId::new(),
        &full_output_text(&second),
    )
    .await
    .unwrap();

    assert_ne!(p1, p2);
    assert_eq!(
        tokio::fs::read_to_string(&p1).await.unwrap(),
        "a".repeat(2_000)
    );
    assert_eq!(
        tokio::fs::read_to_string(&p2).await.unwrap(),
        "b".repeat(2_000)
    );
}

#[tokio::test]
async fn oversized_error_output_spills_and_truncates() {
    let data_dir = tempfile::tempdir().unwrap();
    let output = ToolOutput::error("boom ".repeat(100));
    let max_len = 200;
    let msg_id = MessageId::new();

    let spill = spill_tool_output(
        data_dir.path(),
        "sess-1",
        "call-err",
        &msg_id,
        &full_output_text(&output),
    )
    .await
    .expect("oversized error should spill");
    assert_eq!(
        tokio::fs::read_to_string(&spill).await.unwrap(),
        format!("Error: {}", output.error_text())
    );

    let (event, msg) = build_tool_result(
        "call-err",
        "web_search",
        &output,
        0,
        msg_id,
        max_len,
        Some(&spill),
    );
    let text = message_text(&msg);
    assert!(text.len() <= max_len);
    assert!(text.starts_with("Error: boom"), "{text}");
    assert!(
        text.contains(&format!("Full output: {}", spill.display())),
        "{text}"
    );
    match event {
        ToolEvent::End { is_error, .. } => assert!(is_error),
        other => panic!("expected End event, got {other:?}"),
    }
}

#[tokio::test]
async fn spill_write_failure_falls_back_to_plain_truncation() {
    // `data_dir` is a regular file, so `create_dir_all` under it fails.
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("not-a-dir");
    tokio::fs::write(&file_path, "x").await.unwrap();
    let output = ToolOutput::text(format!("{}TAIL", "q".repeat(2_000)));

    let spill = spill_tool_output(
        &file_path,
        "sess-1",
        "call-1",
        &MessageId::new(),
        &full_output_text(&output),
    )
    .await;
    assert!(spill.is_none());

    let (_, msg) = build_tool_result(
        "call-1",
        "web_search",
        &output,
        0,
        MessageId::new(),
        256,
        spill.as_deref(),
    );
    let text = message_text(&msg);
    assert!(text.len() <= 256);
    assert!(text.contains(TRUNCATION_MESSAGE));
    assert!(text.ends_with("TAIL"), "fallback keeps tail: {text}");

    // Directory creation succeeds, but `open_log_file` fails because a
    // directory already sits at the target spill file path.
    let data_dir = tempfile::tempdir().unwrap();
    let msg_id = MessageId::new();
    let blocked = data_dir
        .path()
        .join("run/tool_outputs/sess-1")
        .join(spill_file_name("call-1", &msg_id));
    tokio::fs::create_dir_all(&blocked).await.unwrap();
    let spill = spill_tool_output(
        data_dir.path(),
        "sess-1",
        "call-1",
        &msg_id,
        &full_output_text(&output),
    )
    .await;
    assert!(
        spill.is_none(),
        "open failure must not expose a partial path"
    );
    let mut tmp_name = blocked.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    assert!(
        !std::path::Path::new(&tmp_name).exists(),
        "failed rename must clean up the temporary spill file"
    );
}

#[test]
fn multi_block_without_spill_respects_total_budget() {
    let output = ToolOutput {
        contents: vec![
            ToolOutputBlock::Text {
                text: format!("FIRST{}", "a".repeat(600)),
            },
            ToolOutputBlock::Image {
                url: "data:image/png;base64,AAAA".into(),
                mime_type: Some("image/png".into()),
            },
            ToolOutputBlock::Text {
                text: format!("{}SECOND", "b".repeat(600)),
            },
        ],
        is_error: false,
    };
    let (_, msg) = build_tool_result(
        "call-multi",
        "screenshot",
        &output,
        0,
        MessageId::new(),
        1_000,
        None,
    );
    assert_eq!(msg.content.len(), 2, "one text block + one image block");
    let text = message_text(&msg);
    assert!(text.len() <= 1_000, "{} bytes", text.len());
    assert!(text.starts_with("FIRST"));
    assert!(text.ends_with("SECOND"));
    assert!(text.contains(TRUNCATION_MESSAGE));
    assert!(matches!(msg.content[1], ContentBlock::ImageUrl { .. }));
}

#[tokio::test]
async fn multi_block_text_with_image_spills_combined_text_once() {
    let data_dir = tempfile::tempdir().unwrap();
    let output = ToolOutput {
        contents: vec![
            ToolOutputBlock::Text {
                text: format!("FIRST{}", "a".repeat(600)),
            },
            ToolOutputBlock::Image {
                url: "data:image/png;base64,AAAA".into(),
                mime_type: Some("image/png".into()),
            },
            ToolOutputBlock::Text {
                text: format!("{}SECOND", "b".repeat(600)),
            },
        ],
        is_error: false,
    };
    let max_len = 1_000;
    let msg_id = MessageId::new();

    let spill = spill_tool_output(
        data_dir.path(),
        "sess-1",
        "call-multi",
        &msg_id,
        &full_output_text(&output),
    )
    .await
    .expect("combined text exceeds budget");
    let spilled = tokio::fs::read_to_string(&spill).await.unwrap();
    assert!(spilled.starts_with("FIRST"));
    assert!(spilled.ends_with("SECOND"));
    assert!(!spilled.contains("base64"));

    let (_, msg) = build_tool_result(
        "call-multi",
        "screenshot",
        &output,
        0,
        msg_id,
        max_len,
        Some(&spill),
    );
    assert_eq!(msg.content.len(), 2, "one text block + one image block");
    let text = message_text(&msg);
    assert!(text.len() <= max_len);
    assert!(text.starts_with("FIRST"));
    assert!(text.ends_with("SECOND"));
    assert!(text.contains("Full output:"));
    assert!(matches!(msg.content[1], ContentBlock::ImageUrl { .. }));
}

#[test]
fn shell_error_keeps_log_file_footer() {
    // Mirrors `shell::finish_sync`: body + footer + log path already fit
    // `max_len`; the executor's `"Error: "` prefix must not trigger a
    // second head-truncation that chops off the `Log file:` path.
    let max_len = 200;
    let output = ToolOutput::error(format!(
        "{}\n\n---\n[timed out]\nLog file: /tmp/yomi-shell-123.log",
        "line\n".repeat(30)
    ));
    let raw_len = format!("Error: {}", output.error_text()).len();
    assert!(raw_len > max_len && raw_len <= max_len + 16);

    let (_, msg) = build_tool_result(
        "call-sh",
        "shell",
        &output,
        0,
        MessageId::new(),
        max_len,
        None,
    );
    let text = message_text(&msg);
    assert!(text.starts_with("Error: line\n"));
    assert!(text.contains("[timed out]"));
    assert!(text.ends_with("Log file: /tmp/yomi-shell-123.log"));
}

#[test]
fn oversized_output_without_spill_uses_plain_truncation() {
    let output = ToolOutput::text("q".repeat(2_000));
    let (_, msg) = build_tool_result(
        "call-1",
        "web_search",
        &output,
        0,
        MessageId::new(),
        256,
        None,
    );
    let text = message_text(&msg);
    assert!(text.len() <= 256);
    assert!(text.contains(TRUNCATION_MESSAGE));
    assert!(!text.contains("Full output:"));
}
