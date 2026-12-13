use super::*;

use crate::provider::{ModelStream, ProviderError};
use crate::types::{MessageId, MessageTokenUsage, ToolCall, ToolDefinition};
use async_trait::async_trait;
use futures::stream;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

#[test]
fn test_build_continuation_summary() {
    let message = build_continuation_summary(
        "Summary: keep the current task",
        &RecoveryContext::default(),
    );
    assert!(message.starts_with("This session is being continued"));
    assert!(message.contains("Summary: keep the current task"));
    assert!(message.contains("Resume the latest unfinished task directly"));
    assert!(message.contains("Re-read files and SKILL.md files"));
    assert!(!message.contains("Previously loaded skills"));
    assert!(!message.contains("Recently modified files"));
}

#[test]
fn test_summary_prompt_requests_single_summary_with_evidence_and_next_step() {
    assert!(SUMMARY_PROMPT.contains("exactly one <summary> block"));
    assert!(!SUMMARY_PROMPT.contains("<analysis>"));
    assert!(!SUMMARY_PROMPT.contains("</analysis>"));
    assert!(SUMMARY_PROMPT.contains("Record only facts directly supported"));
    assert!(SUMMARY_PROMPT.contains("never pending tasks or next steps"));
    assert!(SUMMARY_PROMPT.contains("Required when unfinished work or verification"));
}

#[test]
fn test_recovery_context_extracts_recent_successful_skills_and_files() {
    let mut old_calls = Message::assistant("old work");
    old_calls.tool_calls = Some(vec![
        ToolCall {
            id: "call-skill-old".to_string(),
            name: "skill".to_string(),
            arguments: serde_json::json!({"name": "med-writing"}),
        },
        ToolCall {
            id: "call-edit-old".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/old.rs"}),
        },
    ]);
    let mut recent_calls = Message::assistant("recent work");
    recent_calls.tool_calls = Some(vec![
        ToolCall {
            id: "call-skill-path".to_string(),
            name: "skill".to_string(),
            arguments: serde_json::json!({"name": "ignored", "path": "/skills/yomi-dev/SKILL.md"}),
        },
        ToolCall {
            id: "call-skill-dup".to_string(),
            name: "skill".to_string(),
            arguments: serde_json::json!({"name": "med-writing"}),
        },
        ToolCall {
            id: "call-skill-failed".to_string(),
            name: "skill".to_string(),
            arguments: serde_json::json!({"name": "missing-skill"}),
        },
        ToolCall {
            id: "call-edit-failed".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/rejected.rs"}),
        },
        ToolCall {
            id: "call-write".to_string(),
            name: "write".to_string(),
            arguments: serde_json::json!({"file_path": "src/new.rs"}),
        },
        ToolCall {
            id: "call-edit-dup".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/old.rs"}),
        },
    ]);
    let messages = vec![
        Arc::new(old_calls),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-skill-old",
            "ok",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-edit-old",
            "ok",
        )),
        Arc::new(recent_calls),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-skill-path",
            "ok",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-skill-dup",
            "ok",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-skill-failed",
            "Error: not found",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-edit-failed",
            "Error: no match",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-write",
            "ok",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-edit-dup",
            "ok",
        )),
    ];

    let recovery = RecoveryContext::extract(&messages);
    assert_eq!(
        recovery.skills,
        vec!["med-writing", "/skills/yomi-dev/SKILL.md"]
    );
    assert_eq!(recovery.files, vec!["src/old.rs", "src/new.rs"]);

    let message = build_continuation_summary("Summary: x", &recovery);
    assert!(message.contains(
        "Previously loaded skills (re-read SKILL.md at the given path or its `# Skills` index entry if still relevant): `med-writing`, `/skills/yomi-dev/SKILL.md`"
    ));
    assert!(message
        .contains("Recently modified files (re-read before editing): `src/old.rs`, `src/new.rs`"));
}

/// yomi loads skills via `read` on `*SKILL.md` (the `skill` tool is not
/// registered); those reads must enter the handoff with a readable path,
/// while ordinary file reads and failed skill reads stay out.
#[test]
fn test_recovery_context_extracts_skills_loaded_via_read() {
    let mut calls = Message::assistant("loading skills via read");
    calls.tool_calls = Some(vec![
        ToolCall {
            id: "call-read-skill".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/home/u/.agents/skills/coding-guideline/SKILL.md"}),
        },
        ToolCall {
            id: "call-read-nested".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/home/u/.agents/skills/suite/child/SKILL.md"}),
        },
        ToolCall {
            id: "call-read-code".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "src/main.rs"}),
        },
        ToolCall {
            id: "call-read-missing".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/home/u/.agents/skills/gone/SKILL.md"}),
        },
    ]);
    let messages = vec![
        Arc::new(calls),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-read-skill",
            "---\nname: coding-guideline",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-read-nested",
            "child body",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-read-code",
            "fn main() {}",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-read-missing",
            "Error: not found",
        )),
    ];

    let recovery = RecoveryContext::extract(&messages);
    assert_eq!(
        recovery.skills,
        vec![
            "child (/home/u/.agents/skills/suite/child/SKILL.md)",
            "coding-guideline (/home/u/.agents/skills/coding-guideline/SKILL.md)",
        ]
    );
    assert!(recovery.files.is_empty());
    let handoff = build_continuation_summary("Summary: x", &recovery);
    assert!(handoff.contains("re-read SKILL.md"));
}

#[test]
fn test_recovery_context_caps_items_at_ten() {
    let mut assistant = Message::assistant("many edits");
    assistant.tool_calls = Some(
        (0..15)
            .map(|i| ToolCall {
                id: format!("call-{i}"),
                name: "edit".to_string(),
                arguments: serde_json::json!({"path": format!("src/f{i}.rs")}),
            })
            .collect(),
    );
    let mut messages = vec![Arc::new(assistant)];
    for i in 0..15 {
        messages.push(Arc::new(Message::tool_result(
            MessageId::default(),
            format!("call-{i}"),
            "ok",
        )));
    }
    let recovery = RecoveryContext::extract(&messages);
    assert_eq!(recovery.files.len(), MAX_RECOVERY_ITEMS);
    assert_eq!(recovery.files[0], "src/f14.rs");
    assert_eq!(recovery.files[9], "src/f5.rs");
}

#[test]
fn test_recovery_context_excludes_permission_denied() {
    let mut assistant = Message::assistant("denied edit");
    assistant.tool_calls = Some(vec![ToolCall {
        id: "call-denied".to_string(),
        name: "write".to_string(),
        arguments: serde_json::json!({"file_path": "src/secret.rs"}),
    }]);
    let messages = vec![
        Arc::new(assistant),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-denied",
            "Error: Permission denied: write tool (level: Dangerous) was not approved by user",
        )),
    ];
    assert!(RecoveryContext::extract(&messages).files.is_empty());
}

#[test]
fn test_recovery_context_excludes_dangling_calls_and_pairs_reused_ids_per_batch() {
    let mut failed = Message::assistant("first attempt");
    failed.tool_calls = Some(vec![ToolCall {
        id: "call_1".to_string(),
        name: "edit".to_string(),
        arguments: serde_json::json!({"path": "src/retried.rs"}),
    }]);
    let mut succeeded = Message::assistant("retry with reused provider id");
    succeeded.tool_calls = Some(vec![ToolCall {
        id: "call_1".to_string(),
        name: "edit".to_string(),
        arguments: serde_json::json!({"path": "src/retried.rs"}),
    }]);
    let mut dangling = Message::assistant("crashed before dispatch");
    dangling.tool_calls = Some(vec![ToolCall {
        id: "call_dangling".to_string(),
        name: "write".to_string(),
        arguments: serde_json::json!({"file_path": "src/never_written.rs"}),
    }]);
    let messages = vec![
        Arc::new(failed),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call_1",
            "Error: old_str not found",
        )),
        Arc::new(succeeded),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call_1",
            "edited ok",
        )),
        Arc::new(dangling),
    ];
    let recovery = RecoveryContext::extract(&messages);
    assert_eq!(recovery.files, vec!["src/retried.rs"]);
}

#[test]
fn test_trim_oldest_context_rounds_single_round_returns_none() {
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("only round")),
        Arc::new(Message::assistant("answer")),
    ];
    assert!(trim_oldest_context_rounds(&messages).is_none());
}

#[tokio::test]
async fn test_overflow_trimmed_round_still_contributes_to_handoff() {
    let provider = Arc::new(OverflowThenSuccessProvider {
        calls: AtomicUsize::new(0),
        message_counts: Mutex::new(Vec::new()),
        tool_counts: Mutex::new(Vec::new()),
        last_prompts: Mutex::new(Vec::new()),
    });
    let mut first = Message::assistant("load skill in first round");
    first.tool_calls = Some(vec![ToolCall {
        id: "call-first-skill".to_string(),
        name: "skill".to_string(),
        arguments: serde_json::json!({"name": "yomi-dev"}),
    }]);
    let mut messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("old goal")),
        Arc::new(first),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-first-skill",
            "ok",
        )),
    ];
    for i in 0..6 {
        messages.push(Arc::new(Message::user(format!("new goal {i}"))));
        messages.push(Arc::new(Message::assistant(format!("reply {i}"))));
    }

    let result = Compactor::default()
        .full_compact(
            &messages,
            &[],
            provider.clone(),
            &ModelConfig::default(),
            None,
        )
        .await
        .expect("overflow retry should succeed");

    let captured = provider.last_prompts.lock().expect("last prompts lock");
    assert!(!captured[1].contains("old goal"));
    assert!(result.messages[0].text_content().contains(
        "Previously loaded skills (re-read SKILL.md at the given path or its `# Skills` index entry if still relevant): `yomi-dev`"
    ));
}

#[test]
fn test_parse_summary_xml_strips_analysis_and_tags() {
    let raw = r"<analysis>draft reasoning that must not persist</analysis>
<summary>
1. Primary Request and Intent
Keep the cache-sharing prefix stable.
</summary>";

    let parsed = parse_summary_xml(raw).expect("valid summary XML");

    assert_eq!(
        parsed,
        "Summary:\n1. Primary Request and Intent\nKeep the cache-sharing prefix stable."
    );
    assert!(!parsed.contains("draft reasoning"));
    assert!(!parsed.contains("<summary>"));
}

#[test]
fn test_parse_summary_xml_accepts_plain_text_fallback() {
    let parsed = parse_summary_xml("plain summary").expect("plain text summary");
    assert_eq!(parsed, "plain summary");
}

#[test]
fn test_parse_summary_xml_rejects_empty_summary_block() {
    let error = parse_summary_xml("<analysis>draft</analysis><summary>  </summary>")
        .expect_err("empty summary must fail");
    assert!(error.to_string().contains("empty <summary>"));
}

#[test]
fn test_parse_summary_xml_rejects_malformed_blocks() {
    for raw in [
        "<analysis>draft reasoning",
        "</analysis>orphan",
        "<summary>unfinished",
        "orphan</summary>",
    ] {
        parse_summary_xml(raw).expect_err("malformed compactor XML must fail");
    }
}

#[test]
fn test_trim_oldest_context_rounds_preserves_system_and_user_boundary() {
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("old")),
        Arc::new(Message::assistant("old answer")),
        Arc::new(Message::user("current")),
        Arc::new(Message::assistant("current answer")),
    ];

    let trimmed = trim_oldest_context_rounds(&messages).expect("multiple rounds can be trimmed");
    assert_eq!(trimmed[0].role, Role::System);
    assert_eq!(trimmed[1].role, Role::User);
    assert_eq!(trimmed[1].text_content(), "current");
}

#[test]
fn test_calculate_tokens_with_usage() {
    let model_config = ModelConfig::default();
    let mut assistant = Message::assistant("Let me help");
    assistant.token_usage = Some(MessageTokenUsage {
        prompt_tokens: 100,
        completion_tokens: 50,
        total_tokens: 150,
    });
    let messages = vec![Arc::new(Message::user("Hello")), Arc::new(assistant)];

    let tokens = Compactor::calculate_tokens(&messages, &[], &model_config);
    assert_eq!(tokens, 150);
}

#[test]
fn test_calculate_tokens_includes_tools_without_usage() {
    let messages = vec![Arc::new(Message::user("hello"))];
    let tools = vec![Arc::new(ToolDefinition {
        name: "read".to_string(),
        description: "Read a file".to_string(),
        parameters: serde_json::json!({"type": "object"}),
        estimated_tokens: 500,
    })];

    let tokens = Compactor::calculate_tokens(&messages, &tools, &ModelConfig::default());
    assert!(tokens >= 500);
}

#[test]
fn test_calculate_tokens_does_not_double_count_tools_with_usage() {
    let model_config = ModelConfig::default();
    let tools = vec![Arc::new(ToolDefinition {
        name: "large_tool".to_string(),
        description: "x".repeat(10_000),
        parameters: serde_json::json!({"type": "object"}),
        estimated_tokens: 50_000,
    })];
    let mut assistant = Message::assistant("done");
    assistant.token_usage = Some(MessageTokenUsage {
        prompt_tokens: 100,
        completion_tokens: 50,
        total_tokens: 150,
    });
    let messages = vec![Arc::new(Message::user("request")), Arc::new(assistant)];

    assert!(Compactor::calculate_tokens(&messages, &tools, &model_config) < 50_000);
}
#[test]
fn test_compactor_defaults_split_recent_windows() {
    let compactor = Compactor::default();

    assert!(!compactor.micro_compact_enabled);
    assert_eq!(compactor.keep_recent_messages, 0);
    assert_eq!(compactor.keep_recent_tool_results, 5);
}

#[test]
fn test_micro_compact_uses_tool_result_window_only() {
    let compactor = Compactor::new(0.5, 99, 0);
    let messages = vec![Arc::new(Message::tool_result(
        MessageId::default(),
        "call",
        "Result",
    ))];

    let compacted = compactor
        .micro_compact(&messages)
        .expect("tool result should be cleared");

    assert_eq!(
        compacted[0].text_content(),
        "[Old tool result content cleared]"
    );
}

#[test]
fn test_micro_compact_clears_stale_usage_baseline() {
    let compactor = Compactor::new(0.5, 0, 1);
    let mut assistant = Message::assistant("response");
    assistant.token_usage = Some(MessageTokenUsage {
        prompt_tokens: 100,
        completion_tokens: 50,
        total_tokens: 150,
    });
    let messages = vec![
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call",
            "old result",
        )),
        Arc::new(assistant),
    ];

    let compacted = compactor
        .micro_compact(&messages)
        .expect("old tool result should be compacted");
    assert!(compacted
        .iter()
        .all(|message| message.token_usage.is_none()));
}

#[test]
fn test_micro_compact() {
    use std::sync::Arc;

    let compactor = Compactor::new(0.5, 0, 2); // threshold=100, preserve tool results in last 2 messages
    let messages: Vec<Arc<Message>> = vec![
        Arc::new(Message::user("Task 1")),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-1",
            "Result 1",
        )), // will be cleared (index 1)
        Arc::new(Message::user("Task 2")),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-2",
            "Result 2",
        )), // kept (index 3, in keep_recent_tool_results)
        Arc::new(Message::user("Current task")), // kept (index 4)
    ];

    let compacted = compactor.micro_compact(&messages);
    assert!(compacted.is_some());
    let new_messages = compacted.unwrap();
    // Old tool result should be cleared
    assert_eq!(
        new_messages[1].text_content(),
        "[Old tool result content cleared]"
    );
    // Recent tool result should be preserved (keep_recent_tool_results = 2)
    assert_eq!(new_messages[3].text_content(), "Result 2");
    assert_eq!(new_messages[4].text_content(), "Current task");

    // Second compaction should return None (already cleared)
    let compacted_again = compactor.micro_compact(&new_messages);
    assert!(compacted_again.is_none());
}

#[tokio::test]
async fn test_auto_compact_honors_micro_compact_config() {
    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::Chunk(crate::event::ContentChunk::Text("summary".to_string())),
            ModelStreamItem::ResponseMeta {
                response_id: Some("summary-response".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            },
            ModelStreamItem::Complete,
        ],
    });
    let mut assistant = Message::assistant("using a tool");
    assistant.tool_calls = Some(vec![ToolCall {
        id: "call-1".to_string(),
        name: "read".to_string(),
        arguments: serde_json::json!({}),
    }]);
    let messages = vec![
        Arc::new(Message::user("read the file")),
        Arc::new(assistant),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-1",
            "x".repeat(10_000),
        )),
    ];
    let mut compactor = Compactor::new(0.9, 0, 0);
    compactor.micro_compact_enabled = true;
    let model_config = ModelConfig {
        context_window: 1_000,
        ..ModelConfig::default()
    };

    let result = compactor
        .auto_compact(&messages, &[], provider, &model_config, None)
        .await
        .expect("auto-compaction should succeed")
        .expect("micro-compaction should run");

    assert_eq!(
        result.messages[2].text_content(),
        "[Old tool result content cleared]"
    );
    assert_eq!(result.token_usage, crate::provider::TokenUsage::default());
}

#[derive(Debug)]
struct CapturingProvider {
    messages: Arc<Mutex<Vec<(Role, String)>>>,
    tool_names: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Provider for CapturingProvider {
    async fn stream(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        _config: &ModelConfig,
    ) -> Result<ModelStream, ProviderError> {
        *self.messages.lock().expect("messages lock") = messages
            .iter()
            .map(|message| (message.role, message.text_content()))
            .collect();
        *self.tool_names.lock().expect("tool names lock") =
            tools.iter().map(|tool| tool.name.clone()).collect();
        Ok(Box::pin(stream::iter(vec![
            Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                "summary".to_string(),
            ))),
            Ok(ModelStreamItem::ResponseMeta {
                response_id: Some("summary-response".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            }),
            Ok(ModelStreamItem::Complete),
        ])))
    }

    fn name(&self) -> &'static str {
        "capturing"
    }
}

#[tokio::test]
async fn test_full_compact_reuses_system_history_and_tools_prefix() {
    let captured_messages = Arc::new(Mutex::new(Vec::new()));
    let captured_tool_names = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn Provider> = Arc::new(CapturingProvider {
        messages: Arc::clone(&captured_messages),
        tool_names: Arc::clone(&captured_tool_names),
    });
    let tools = vec![Arc::new(ToolDefinition {
        name: "read".to_string(),
        description: "Read a file".to_string(),
        parameters: serde_json::json!({"type": "object"}),
        estimated_tokens: 0,
    })];
    let messages = vec![
        Arc::new(Message::system("normal agent system prompt")),
        Arc::new(Message::user("original user request")),
    ];

    let result = Compactor::default()
        .full_compact(&messages, &tools, provider, &ModelConfig::default(), None)
        .await
        .expect("full compaction should succeed");

    let compacted_summary = result.messages[0].text_content();
    assert!(compacted_summary.starts_with("This session is being continued"));
    assert!(compacted_summary.contains("summary"));
    assert!(compacted_summary.contains("Resume the latest unfinished task directly"));

    let captured = captured_messages.lock().expect("messages lock");
    assert_eq!(
        captured[0],
        (Role::System, "normal agent system prompt".to_string())
    );
    assert_eq!(
        captured[1],
        (Role::User, "original user request".to_string())
    );
    assert_eq!(captured.last().map(|item| item.0), Some(Role::User));
    assert_eq!(
        captured.last().map(|item| item.1.as_str()),
        Some(SUMMARY_PROMPT)
    );
    assert_eq!(
        *captured_tool_names.lock().expect("tool names lock"),
        vec!["read".to_string()]
    );
}

#[derive(Debug)]
struct OverflowThenSuccessProvider {
    calls: AtomicUsize,
    message_counts: Mutex<Vec<usize>>,
    tool_counts: Mutex<Vec<usize>>,
    last_prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl Provider for OverflowThenSuccessProvider {
    async fn stream(
        &self,
        messages: &[Arc<Message>],
        tools: &[Arc<ToolDefinition>],
        _config: &ModelConfig,
    ) -> Result<ModelStream, ProviderError> {
        self.message_counts
            .lock()
            .expect("message counts lock")
            .push(messages.len());
        self.tool_counts
            .lock()
            .expect("tool counts lock")
            .push(tools.len());
        self.last_prompts.lock().expect("last prompts lock").push(
            messages
                .last()
                .map_or_else(String::new, |m| m.text_content()),
        );
        if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(ProviderError::ContextOverflow(
                "input exceeds context window".to_string(),
            ));
        }
        Ok(Box::pin(stream::iter(vec![
            Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                "summary".to_string(),
            ))),
            Ok(ModelStreamItem::ResponseMeta {
                response_id: Some("summary-response".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            }),
            Ok(ModelStreamItem::Complete),
        ])))
    }

    fn name(&self) -> &'static str {
        "overflow-then-success"
    }
}

#[tokio::test]
async fn test_full_compact_trims_oldest_round_after_context_overflow() {
    let provider = Arc::new(OverflowThenSuccessProvider {
        calls: AtomicUsize::new(0),
        message_counts: Mutex::new(Vec::new()),
        tool_counts: Mutex::new(Vec::new()),
        last_prompts: Mutex::new(Vec::new()),
    });
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("old")),
        Arc::new(Message::assistant("old answer")),
        Arc::new(Message::user("current")),
        Arc::new(Message::assistant("current answer")),
    ];

    let result = Compactor::default()
        .full_compact(
            &messages,
            &[],
            provider.clone(),
            &ModelConfig::default(),
            None,
        )
        .await
        .expect("overflow retry should compact successfully");

    let counts = provider.message_counts.lock().expect("message counts lock");
    assert_eq!(counts.len(), 2);
    assert!(counts[1] < counts[0]);
    assert_eq!(result.messages.len(), 1);
    assert!(result.messages[0].text_content().contains("summary"));
    let prompts = provider.last_prompts.lock().expect("last prompts lock");
    assert_eq!(prompts[0], SUMMARY_PROMPT);
    assert!(prompts[1].starts_with(SUMMARY_PROMPT));
    assert!(prompts[1].contains(TRUNCATED_HISTORY_NOTE));
}

#[tokio::test]
async fn test_full_compact_drops_tools_on_overflow_retry() {
    let provider = Arc::new(OverflowThenSuccessProvider {
        calls: AtomicUsize::new(0),
        message_counts: Mutex::new(Vec::new()),
        tool_counts: Mutex::new(Vec::new()),
        last_prompts: Mutex::new(Vec::new()),
    });
    let tools = vec![Arc::new(ToolDefinition {
        name: "read".to_string(),
        description: "Read a file".to_string(),
        parameters: serde_json::json!({"type": "object"}),
        estimated_tokens: 500,
    })];
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("old")),
        Arc::new(Message::assistant("old answer")),
        Arc::new(Message::user("current")),
    ];

    Compactor::default()
        .full_compact(
            &messages,
            &tools,
            provider.clone(),
            &ModelConfig::default(),
            None,
        )
        .await
        .expect("overflow retry should compact successfully");

    let tool_counts = provider.tool_counts.lock().expect("tool counts lock");
    assert_eq!(tool_counts.as_slice(), &[1, 0]);
}

#[derive(Debug)]
struct FixedStreamProvider {
    items: Vec<ModelStreamItem>,
}

#[async_trait]
impl Provider for FixedStreamProvider {
    async fn stream(
        &self,
        _messages: &[Arc<Message>],
        _tools: &[Arc<ToolDefinition>],
        _config: &ModelConfig,
    ) -> Result<ModelStream, ProviderError> {
        Ok(Box::pin(stream::iter(
            self.items.clone().into_iter().map(Ok),
        )))
    }

    fn name(&self) -> &'static str {
        "fixed-stream"
    }
}

#[tokio::test]
async fn test_full_compact_recent_suffix_keeps_tool_batch_intact() {
    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::Chunk(crate::event::ContentChunk::Text("summary".to_string())),
            ModelStreamItem::ResponseMeta {
                response_id: Some("summary-response".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            },
            ModelStreamItem::Complete,
        ],
    });
    let mut assistant = Message::assistant("using tools");
    assistant.tool_calls = Some(vec![
        ToolCall {
            id: "call-1".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({}),
        },
        ToolCall {
            id: "call-2".to_string(),
            name: "grep".to_string(),
            arguments: serde_json::json!({}),
        },
    ]);
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("request")),
        Arc::new(assistant),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-1",
            "read result",
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "call-2",
            "grep result",
        )),
    ];

    let result = Compactor::new(0.5, 1, 5)
        .full_compact(&messages, &[], provider, &ModelConfig::default(), None)
        .await
        .expect("full compaction should succeed");

    assert_eq!(result.messages.len(), 4);
    assert_eq!(result.messages[1].role, Role::Assistant);
    assert_eq!(result.messages[2].tool_call_id.as_deref(), Some("call-1"));
    assert_eq!(result.messages[3].tool_call_id.as_deref(), Some("call-2"));
}

#[tokio::test]
async fn test_full_compact_rejects_tool_calls() {
    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::ToolCall(crate::provider::ToolCallRequest {
                id: "call-1".to_string(),
                name: "read".to_string(),
                arguments: serde_json::json!({}),
            }),
            ModelStreamItem::ResponseMeta {
                response_id: Some("tool-summary".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            },
            ModelStreamItem::Complete,
        ],
    });

    let error = Compactor::default()
        .full_compact(
            &[Arc::new(Message::user("preserve me"))],
            &[],
            provider,
            &ModelConfig::default(),
            None,
        )
        .await
        .expect_err("summary tool calls must fail compaction");
    assert!(error.to_string().contains("attempted to call a tool"));
}

#[tokio::test]
async fn test_full_compact_rejects_truncated_summary() {
    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::Chunk(crate::event::ContentChunk::Text("partial".to_string())),
            ModelStreamItem::ResponseMeta {
                response_id: Some("truncated-summary".to_string()),
                finish_reason: Some(crate::types::FinishReason::MaxTokens),
            },
            ModelStreamItem::Complete,
        ],
    });

    let error = Compactor::default()
        .full_compact(
            &[Arc::new(Message::user("preserve me"))],
            &[],
            provider,
            &ModelConfig::default(),
            None,
        )
        .await
        .expect_err("truncated summary must not replace history");

    assert!(error.to_string().contains("MaxTokens"));
}

#[tokio::test]
async fn test_full_compact_rejects_non_final_anthropic_terminals() {
    for finish_reason in [
        crate::types::FinishReason::PauseTurn,
        crate::types::FinishReason::Refusal,
    ] {
        let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
            items: vec![
                ModelStreamItem::Chunk(crate::event::ContentChunk::Text("partial".to_string())),
                ModelStreamItem::ResponseMeta {
                    response_id: Some("non-final-summary".to_string()),
                    finish_reason: Some(finish_reason),
                },
                ModelStreamItem::Complete,
            ],
        });

        let error = Compactor::default()
            .full_compact(
                &[Arc::new(Message::user("preserve me"))],
                &[],
                provider,
                &ModelConfig::default(),
                None,
            )
            .await
            .expect_err("non-final summary must not replace history");

        assert!(error.to_string().contains(&format!("{finish_reason:?}")));
    }
}

#[tokio::test]
async fn test_full_compact_rejects_empty_summary() {
    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::ResponseMeta {
                response_id: Some("empty-summary".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            },
            ModelStreamItem::Complete,
        ],
    });

    let error = Compactor::default()
        .full_compact(
            &[Arc::new(Message::user("preserve me"))],
            &[],
            provider,
            &ModelConfig::default(),
            None,
        )
        .await
        .expect_err("empty summary must not replace history");

    assert!(error.to_string().contains("empty summary"));
}

#[test]
fn test_threshold_triggers_with_25k_remaining_for_200k_context() {
    let compactor = Compactor::new(0.9, 0, 5);
    let model_config = ModelConfig {
        context_window: 200_000,
        ..Default::default()
    };

    assert_eq!(compactor.threshold(&model_config), 174_400);
}

#[test]
fn test_threshold_reserves_summary_context() {
    let compactor = Compactor::new(0.9, 0, 5);
    let model_config = ModelConfig {
        context_window: 32_768,
        ..Default::default()
    };
    let threshold = compactor.threshold(&model_config);
    let prompt_tokens = crate::utils::tokens::estimate_tokens(SUMMARY_PROMPT) as u32;

    assert!(
        threshold + CONTEXT_SAFETY_BUFFER_TOKENS + prompt_tokens + MIN_SUMMARY_OUTPUT_TOKENS
            <= 32_768
    );
}

#[test]
fn test_threshold_does_not_collapse_for_small_context() {
    let compactor = Compactor::new(0.9, 0, 5);
    let model_config = ModelConfig {
        context_window: 4_000,
        ..Default::default()
    };
    assert_eq!(compactor.threshold(&model_config), 3_600);
}

/// Compaction passes the session's `ModelConfig` through `resolve_request_config`
/// unchanged for every provider dialect: no overriding `max_tokens`, disabling
/// thinking, or injecting `effort`.
#[tokio::test]
async fn summary_preserves_session_model_config() {
    use crate::config::ModelProvider;
    use crate::provider::ThinkingConfig;

    #[derive(Debug)]
    struct CaptureConfigProvider {
        seen: Mutex<Vec<ModelConfig>>,
    }

    #[async_trait]
    impl Provider for CaptureConfigProvider {
        async fn stream(
            &self,
            _messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            self.seen.lock().unwrap().push(config.clone());
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                    "summary".to_string(),
                ))),
                Ok(ModelStreamItem::ResponseMeta {
                    response_id: Some("r1".to_string()),
                    finish_reason: Some(crate::types::FinishReason::Stop),
                }),
                Ok(ModelStreamItem::Complete),
            ])))
        }

        fn name(&self) -> &'static str {
            "capture-config"
        }
    }

    let messages = vec![
        Arc::new(Message::system("system prompt")),
        Arc::new(Message::user("task")),
    ];
    let mut expected_messages = messages.clone();
    expected_messages.push(Arc::new(Message::user(SUMMARY_PROMPT)));

    for dialect in [
        ModelProvider::OpenAI,
        ModelProvider::OpenAIResponse,
        ModelProvider::Anthropic,
    ] {
        for thinking in [
            ThinkingConfig {
                enabled: true,
                budget_tokens: 2_048,
                effort: Some("high".to_string()),
            },
            ThinkingConfig {
                enabled: false,
                budget_tokens: 0,
                effort: Some("none".to_string()),
            },
            ThinkingConfig::default(),
        ] {
            let provider = Arc::new(CaptureConfigProvider {
                seen: Mutex::new(Vec::new()),
            });
            let model_config = ModelConfig {
                provider: dialect,
                context_window: 100_000,
                max_tokens: Some(16_384),
                temperature: Some(0.3),
                thinking: thinking.clone(),
                ..Default::default()
            };
            Compactor::default()
                .full_compact(&messages, &[], provider.clone(), &model_config, None)
                .await
                .expect("summary succeeds");

            let expected =
                crate::provider::resolve_request_config(&expected_messages, &[], &model_config)
                    .expect("valid request config");
            let seen = provider.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0], expected, "{dialect:?} {thinking:?}");
            assert_eq!(seen[0].max_tokens, Some(16_384));
            assert_eq!(seen[0].temperature, Some(0.3));
            assert_eq!(seen[0].thinking, thinking);
        }
    }
}

/// Anthropic thinking is passed through unchanged, and `summary_reserve`
/// accounts for `budget_tokens` so the first untrimmed attempt fits both
/// thinking and the visible summary on a small 16k window.
#[tokio::test]
async fn anthropic_thinking_reserve_fits_first_summary_attempt() {
    use crate::config::ModelProvider;
    use crate::provider::ThinkingConfig;

    let compactor = Compactor::new(0.9, 0, 5);
    let model_config = ModelConfig {
        provider: ModelProvider::Anthropic,
        context_window: 16_384,
        max_tokens: None,
        thinking: ThinkingConfig {
            enabled: true,
            budget_tokens: 2_048,
            effort: None,
        },
        ..Default::default()
    };
    let seed = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("seed")),
    ];
    let base_tokens = Compactor::calculate_tokens(&seed, &[], &model_config);
    let pad_bytes = (compactor
        .threshold(&model_config)
        .saturating_sub(base_tokens) as usize)
        * 4
        + 64;
    let history = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("x".repeat(pad_bytes))),
    ];
    assert!(compactor.should_compact(&history, &[], &model_config));

    let mut probe = history.clone();
    probe.push(Arc::new(Message::user(SUMMARY_PROMPT)));
    let resolved = crate::provider::resolve_request_config(&probe, &[], &model_config)
        .expect("thinking reserve must leave room for the first untrimmed attempt");
    assert!(resolved.max_tokens.unwrap() > 2_048);
    assert!(resolved.thinking.enabled);

    #[derive(Debug)]
    struct CountingProvider {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Provider for CountingProvider {
        async fn stream(
            &self,
            _messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            _config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                    "summary".to_string(),
                ))),
                Ok(ModelStreamItem::ResponseMeta {
                    response_id: Some("r1".to_string()),
                    finish_reason: Some(crate::types::FinishReason::Stop),
                }),
                Ok(ModelStreamItem::Complete),
            ])))
        }
        fn name(&self) -> &'static str {
            "counting"
        }
    }

    let provider = Arc::new(CountingProvider {
        calls: AtomicUsize::new(0),
    });
    compactor
        .auto_compact(&history, &[], provider.clone(), &model_config, None)
        .await
        .expect("auto compact succeeds")
        .expect("compaction ran");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

/// Build 4 user-led rounds whose estimated size leaves `0 < available_output <= 2048`
/// in a 10k context window, so the first summary attempt is context-clamped.
fn clamped_four_round_history() -> Vec<Arc<Message>> {
    let mut history = vec![Arc::new(Message::system("sys"))];
    for i in 0..4 {
        history.push(Arc::new(Message::user(format!(
            "round {i}: {}",
            "u".repeat(2_000)
        ))));
        history.push(Arc::new(Message::assistant(format!(
            "answer {i}: {}",
            "a".repeat(2_000)
        ))));
    }
    history
}

#[tokio::test]
async fn anthropic_clamped_thinking_budget_triggers_trim_retry() {
    use crate::config::ModelProvider;
    use crate::provider::ThinkingConfig;

    let history = clamped_four_round_history();
    let input_tokens = Compactor::calculate_tokens(&history, &[], &ModelConfig::default());
    assert!(
        (3_800..5_900).contains(&input_tokens),
        "fixture should leave 0 < available_output <= 2048, got {input_tokens}"
    );

    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::Chunk(crate::event::ContentChunk::Text("summary".to_string())),
            ModelStreamItem::ResponseMeta {
                response_id: Some("r1".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            },
            ModelStreamItem::Complete,
        ],
    });
    let model_config = ModelConfig {
        provider: ModelProvider::Anthropic,
        context_window: 10_000,
        max_tokens: None,
        thinking: ThinkingConfig {
            enabled: true,
            budget_tokens: 2_048,
            effort: None,
        },
        ..Default::default()
    };

    let result = Compactor::new(0.9, 0, 5)
        .full_compact(&history, &[], provider, &model_config, None)
        .await
        .expect("clamped thinking budget must trim oldest rounds and retry");
    assert!(result.messages[0].text_content().contains("summary"));
}

#[tokio::test]
async fn clamped_max_tokens_finish_reason_triggers_trim_retry() {
    use crate::config::ModelProvider;

    #[derive(Debug)]
    struct MaxTokensThenStopProvider {
        seen_counts: Mutex<Vec<usize>>,
        seen_prompts: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl Provider for MaxTokensThenStopProvider {
        async fn stream(
            &self,
            messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            _config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            let call = self.seen_counts.lock().unwrap().len();
            self.seen_counts.lock().unwrap().push(messages.len());
            self.seen_prompts.lock().unwrap().push(
                messages
                    .last()
                    .map_or_else(String::new, |m| m.text_content()),
            );
            let finish = if call == 0 {
                crate::types::FinishReason::MaxTokens
            } else {
                crate::types::FinishReason::Stop
            };
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                    "summary".to_string(),
                ))),
                Ok(ModelStreamItem::ResponseMeta {
                    response_id: Some(format!("r{call}")),
                    finish_reason: Some(finish),
                }),
                Ok(ModelStreamItem::Complete),
            ])))
        }
        fn name(&self) -> &'static str {
            "max-tokens-then-stop"
        }
    }

    let history = clamped_four_round_history();
    let provider = Arc::new(MaxTokensThenStopProvider {
        seen_counts: Mutex::new(Vec::new()),
        seen_prompts: Mutex::new(Vec::new()),
    });
    let model_config = ModelConfig {
        provider: ModelProvider::OpenAI,
        context_window: 10_000,
        max_tokens: Some(8_192),
        ..Default::default()
    };

    Compactor::new(0.9, 0, 5)
        .full_compact(&history, &[], provider.clone(), &model_config, None)
        .await
        .expect("context-clamped MaxTokens must trim and retry");

    let counts = provider.seen_counts.lock().unwrap();
    assert_eq!(counts.len(), 2, "expected one trim retry");
    assert!(counts[1] < counts[0]);
    let prompts = provider.seen_prompts.lock().unwrap();
    assert!(prompts[0].ends_with(SUMMARY_PROMPT));
    assert!(prompts[1].ends_with(TRUNCATED_HISTORY_NOTE));
}

#[tokio::test]
async fn unclamped_max_tokens_finish_reason_fails_without_retry() {
    #[derive(Debug)]
    struct AlwaysMaxTokensProvider {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Provider for AlwaysMaxTokensProvider {
        async fn stream(
            &self,
            _messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            _config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                    "partial".to_string(),
                ))),
                Ok(ModelStreamItem::ResponseMeta {
                    response_id: Some("r1".to_string()),
                    finish_reason: Some(crate::types::FinishReason::MaxTokens),
                }),
                Ok(ModelStreamItem::Complete),
            ])))
        }
        fn name(&self) -> &'static str {
            "always-max-tokens"
        }
    }

    let provider = Arc::new(AlwaysMaxTokensProvider {
        calls: AtomicUsize::new(0),
    });
    let model_config = ModelConfig {
        context_window: 100_000,
        max_tokens: Some(64),
        ..Default::default()
    };
    let err = Compactor::new(0.9, 0, 5)
        .full_compact(
            &clamped_four_round_history(),
            &[],
            provider.clone(),
            &model_config,
            None,
        )
        .await
        .expect_err("unclamped MaxTokens cannot be fixed by trimming");
    assert!(err.to_string().contains("MaxTokens"), "{err}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recent_suffix_uses_sanitized_history_and_clears_usage() {
    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::Chunk(crate::event::ContentChunk::Text("summary".to_string())),
            ModelStreamItem::ResponseMeta {
                response_id: Some("r1".to_string()),
                finish_reason: Some(crate::types::FinishReason::Stop),
            },
            ModelStreamItem::Complete,
        ],
    });
    let mut dangling = Message::assistant("");
    dangling.tool_calls = Some(vec![ToolCall {
        id: "dangling".to_string(),
        name: "read".to_string(),
        arguments: serde_json::json!({}),
    }]);
    let empty = Message {
        role: Role::Assistant,
        content: vec![],
        ..Default::default()
    };
    let orphan_tool = Arc::new(Message::tool_result(
        MessageId::default(),
        "orphan",
        "orphan result",
    ));
    let mut final_answer = Message::assistant("kept answer");
    final_answer.token_usage = Some(MessageTokenUsage {
        prompt_tokens: 50,
        completion_tokens: 5,
        total_tokens: 55,
    });
    let history = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("old task")),
        Arc::new(Message::assistant("old answer")),
        Arc::new(Message::user("recent task")),
        Arc::new(dangling),
        Arc::new(empty),
        orphan_tool,
        Arc::new(final_answer),
    ];

    let result = Compactor::new(0.9, 2, 5)
        .full_compact(&history, &[], provider, &ModelConfig::default(), None)
        .await
        .expect("full compact succeeds");

    assert_eq!(result.messages.len(), 3);
    assert_eq!(result.messages[1].text_content(), "recent task");
    assert_eq!(result.messages[2].text_content(), "kept answer");
    assert!(result.messages.iter().all(|m| m.token_usage.is_none()));
}

/// `RecoveryContext` reads the structured `tool_error` flag rather than
/// sniffing `"Error: "`: successful reads whose content starts with
/// `"Error: "` still count, while legacy unflagged `"Error: "` results fail.
#[test]
fn recovery_context_uses_structured_tool_error_flag() {
    let mut calls = Message::assistant("calls");
    calls.tool_calls = Some(vec![
        ToolCall {
            id: "c-edit".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/a.rs"}),
        },
        ToolCall {
            id: "c-read".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/skills/demo/SKILL.md"}),
        },
        ToolCall {
            id: "c-legacy".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/legacy.rs"}),
        },
    ]);
    let build = |call_id: &str, tool_name: &str, output: crate::types::ToolOutput| {
        crate::tools::executor::build_tool_result(
            &crate::tools::executor::ToolResultParams {
                call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
                message_id: MessageId::new(),
                max_output_len: 4096,
                self_manages_truncation: false,
            },
            &output,
            0,
            None,
        )
        .1
    };
    let ok_edit = build("c-edit", "edit", crate::types::ToolOutput::text("edited"));
    let error_prefixed_success = build(
        "c-read",
        "read",
        crate::types::ToolOutput::text("Error: handling guide"),
    );
    assert!(!ok_edit.is_tool_error());
    assert!(!error_prefixed_success.is_tool_error());
    let legacy_failure =
        Message::tool_result(MessageId::default(), "c-legacy", "Error: old failure");
    let messages = vec![
        Arc::new(calls),
        Arc::new(ok_edit),
        Arc::new(error_prefixed_success),
        Arc::new(legacy_failure),
    ];

    let recovery = RecoveryContext::extract(&messages);
    assert_eq!(recovery.files, vec!["src/a.rs".to_string()]);
    assert_eq!(
        recovery.skills,
        vec!["demo (/skills/demo/SKILL.md)".to_string()]
    );
}
