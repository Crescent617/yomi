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
            signature: None,
        },
        ToolCall {
            id: "call-edit-old".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/old.rs"}),
            signature: None,
        },
    ]);
    let mut recent_calls = Message::assistant("recent work");
    recent_calls.tool_calls = Some(vec![
        ToolCall {
            id: "call-skill-path".to_string(),
            name: "skill".to_string(),
            arguments: serde_json::json!({"name": "ignored", "path": "/skills/yomi-dev/SKILL.md"}),
            signature: None,
        },
        ToolCall {
            id: "call-skill-dup".to_string(),
            name: "skill".to_string(),
            arguments: serde_json::json!({"name": "med-writing"}),
            signature: None,
        },
        ToolCall {
            id: "call-skill-failed".to_string(),
            name: "skill".to_string(),
            arguments: serde_json::json!({"name": "missing-skill"}),
            signature: None,
        },
        ToolCall {
            id: "call-edit-failed".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/rejected.rs"}),
            signature: None,
        },
        ToolCall {
            id: "call-write".to_string(),
            name: "write".to_string(),
            arguments: serde_json::json!({"file_path": "src/new.rs"}),
            signature: None,
        },
        ToolCall {
            id: "call-edit-dup".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/old.rs"}),
            signature: None,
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
            signature: None,
        },
        ToolCall {
            id: "call-read-nested".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/home/u/.agents/skills/suite/child/SKILL.md"}),
            signature: None,
        },
        ToolCall {
            id: "call-read-code".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "src/main.rs"}),
            signature: None,
        },
        ToolCall {
            id: "call-read-missing".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/home/u/.agents/skills/gone/SKILL.md"}),
            signature: None,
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
                signature: None,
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
        signature: None,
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
        signature: None,
    }]);
    let mut succeeded = Message::assistant("retry with reused provider id");
    succeeded.tool_calls = Some(vec![ToolCall {
        id: "call_1".to_string(),
        name: "edit".to_string(),
        arguments: serde_json::json!({"path": "src/retried.rs"}),
        signature: None,
    }]);
    let mut dangling = Message::assistant("crashed before dispatch");
    dangling.tool_calls = Some(vec![ToolCall {
        id: "call_dangling".to_string(),
        name: "write".to_string(),
        arguments: serde_json::json!({"file_path": "src/never_written.rs"}),
        signature: None,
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
fn test_trim_context_for_budget_single_small_round_trims_tail() {
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("only round")),
        Arc::new(Message::assistant("answer")),
    ];
    let trimmed = trim_context_for_budget(&messages, 50_000)
        .expect("drops the message after the user anchor");
    assert_eq!(trimmed.len(), 2);
    assert_eq!(trimmed[0].role, Role::System);
    assert_eq!(trimmed[1].role, Role::User);
    assert_eq!(trimmed[1].text_content(), "only round");
}

#[test]
fn test_trim_context_for_budget_returns_none_when_nothing_can_be_dropped() {
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("only round")),
    ];
    assert!(trim_context_for_budget(&messages, 50_000).is_none());
}

#[test]
fn test_trim_context_for_budget_keeps_contiguous_suffix_after_optional_anchor() {
    // One user round with 30 distinct large tool batches (step markers 0..30 in
    // assistant text) plus another earlier user round. Prefix cache invariant for
    // what remains: after `system` (and at most the last User anchor), messages form
    // an exact contiguous slice of the original non-system history (no holes or
    // rewritten bodies), which preserves cache-friendly prefix sharing.
    let mut messages = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("round-0-user")),
        Arc::new(Message::assistant("round-0-answer")),
        Arc::new(Message::user("round-1-anchor")),
    ];
    for i in 0..30 {
        messages.push(Arc::new(Message::assistant(format!(
            "step-{i} {}",
            "x".repeat(4_000)
        ))));
    }

    let trimmed = trim_context_for_budget(&messages, 3_000).expect("should trim");
    let ns: Vec<&Arc<Message>> = trimmed.iter().filter(|m| m.role != Role::System).collect();
    assert_eq!(ns[0].text_content(), "round-1-anchor");
    // Everything after the anchor must appear consecutively in the original order.
    let positions: Vec<usize> = ns[1..]
        .iter()
        .map(|m| {
            messages
                .iter()
                .position(|orig| Arc::ptr_eq(orig, m))
                .expect("retained message must be an untouched original Arc")
        })
        .collect();
    assert!(positions.windows(2).all(|w| w[1] == w[0] + 1));
    assert!(positions.len() < 30);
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
        signature: None,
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
fn test_trim_context_for_budget_preserves_system_and_user_boundary() {
    let messages = vec![
        Arc::new(Message::system("system")),
        Arc::new(Message::user("old")),
        Arc::new(Message::assistant("old answer")),
        Arc::new(Message::user("current")),
        Arc::new(Message::assistant("current answer")),
    ];

    let trimmed =
        trim_context_for_budget(&messages, 50_000).expect("multiple rounds can be trimmed");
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
        signature: None,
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
            signature: None,
        },
        ToolCall {
            id: "call-2".to_string(),
            name: "grep".to_string(),
            arguments: serde_json::json!({}),
            signature: None,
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
                signature: None,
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
        signature: None,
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
            signature: None,
        },
        ToolCall {
            id: "c-read".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "/skills/demo/SKILL.md"}),
            signature: None,
        },
        ToolCall {
            id: "c-legacy".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "src/legacy.rs"}),
            signature: None,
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

/// Reproduces the failure shape from the field: one user message ("继续")
/// followed by dozens of tool steps forms a single `Role::User` round whose
/// tool-call payloads push local `estimate_request_input_tokens` past
/// `context_window - safety_buffer` (258,048), while the preceding `User` round
/// is tiny. Trimming must shed complete tool batches inside that last round so
/// the summary request actually passes local budget checks and reaches the model.
#[tokio::test]
async fn full_compact_local_overflow_in_single_huge_round_is_trimmed_and_sent() {
    #[derive(Debug, Default)]
    struct StrictBudgetSummaryProvider {
        calls: AtomicUsize,
        seen_payload_messages: Mutex<Vec<Vec<Arc<Message>>>>,
    }

    #[async_trait]
    impl Provider for StrictBudgetSummaryProvider {
        async fn stream(
            &self,
            messages: &[Arc<Message>],
            tools: &[Arc<ToolDefinition>],
            config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            // Mirror handle_streaming's local budget gate: if the summary
            // request cannot fit the configured context_window minus safety
            // buffer, it fails locally before reaching the model API.
            crate::provider::resolve_request_config(messages, tools, config)?;
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_payload_messages
                .lock()
                .unwrap()
                .push(messages.to_vec());
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                    "<summary>done</summary>".to_string(),
                ))),
                Ok(ModelStreamItem::ResponseMeta {
                    response_id: Some("summary-1".to_string()),
                    finish_reason: Some(FinishReason::Stop),
                }),
                Ok(ModelStreamItem::Complete),
            ])))
        }

        fn name(&self) -> &'static str {
            "strict-budget-summary"
        }
    }

    let model_config = ModelConfig {
        context_window: 262_144,
        ..Default::default()
    };

    let mut history = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("最初任务")),
        Arc::new(Message::assistant("好的")),
        Arc::new(Message::user("继续")),
    ];
    let big_content = "a".repeat(20_000);
    for i in 0..40 {
        let mut asst = Message::assistant("");
        asst.tool_calls = Some(vec![ToolCall {
            id: format!("call_{i}"),
            name: "write_file".to_string(),
            arguments: serde_json::json!({
                "file_path": format!("src/f{i}.rs"),
                "content": big_content,
            }),
            signature: None,
        }]);
        history.push(Arc::new(asst));
        history.push(Arc::new(Message::tool_result(
            MessageId::default(),
            format!("call_{i}"),
            "ok",
        )));
    }

    let sanitized = crate::agent::MessageBuffer::sanitized_model_messages(&history);
    let pre_err = crate::provider::resolve_request_config(&sanitized, &[], &model_config)
        .expect_err("untrimmed summary input must exceed the 262k configured budget");
    assert!(
        matches!(pre_err, crate::provider::ProviderError::ContextOverflow(_)),
        "expected local ContextOverflow, got {pre_err:?}"
    );

    let provider = Arc::new(StrictBudgetSummaryProvider::default());
    let compactor = Compactor::default();
    let result = compactor
        .full_compact(&history, &[], provider.clone(), &model_config, None)
        .await
        .expect("overflow recovery must trim intra-round batches and produce a summary");

    assert!(result.messages[0].text_content().contains("done"));
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "summary request must reach provider once after trimming"
    );

    let seen = provider.seen_payload_messages.lock().unwrap();
    let summary_input = &seen[0][..seen[0].len() - 1];
    // Every remaining non-system message must belong to a complete tool chain
    // (sanitized_model_messages strips dangling assistant/tool pairs; it must strip none).
    let non_system: Vec<Arc<Message>> = summary_input
        .iter()
        .filter(|m| m.role != Role::System)
        .cloned()
        .collect();
    assert_eq!(non_system[0].role, Role::User);
    assert_eq!(non_system[0].text_content(), "继续");
    let sanitized_again = crate::agent::MessageBuffer::sanitized_model_messages(&non_system);
    assert_eq!(
        sanitized_again.len(),
        non_system.len(),
        "trimmed summary input must keep complete assistant/tool batches"
    );
    let kept_call_ids: Vec<&str> = summary_input
        .iter()
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();
    assert!(
        !kept_call_ids.is_empty() && kept_call_ids.len() < 40 && !kept_call_ids.contains(&"call_0"),
        "oldest tool batches of the single huge round must be dropped: kept {kept_call_ids:?}"
    );
    assert_eq!(
        kept_call_ids.last().copied(),
        Some("call_39"),
        "the newest tool steps must survive trimming"
    );
}

#[test]
fn trim_context_for_budget_keeps_parallel_tool_batch_intact() {
    let mut multi = Message::assistant("");
    multi.tool_calls = Some(vec![
        ToolCall {
            id: "t1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a"}),
            signature: None,
        },
        ToolCall {
            id: "t2".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "b"}),
            signature: None,
        },
    ]);
    let batch_a: Vec<Arc<Message>> = vec![
        Arc::new(multi.clone()),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "t1",
            "a".repeat(40_000),
        )),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "t2",
            "a".repeat(40_000),
        )),
    ];
    let mut messages = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("任务")),
    ];
    messages.extend(batch_a.clone());
    // Several smaller single batches after it so trimming drops batch_a first.
    for i in 0..6 {
        let mut m = Message::assistant(format!("answer {i}"));
        m.token_usage = Some(MessageTokenUsage {
            prompt_tokens: 999_999,
            completion_tokens: 1,
            total_tokens: 1_000_000,
        });
        messages.push(Arc::new(m));
    }

    // Target budget sized well below the huge parallel batch (~20k est tokens)
    // but enough for the small trailing batches (~hundreds of est tokens).
    let trimmed = trim_context_for_budget(&messages, 2_000).expect("trimmed");
    assert!(trimmed.iter().all(|m| m.token_usage.is_none()));
    let non_system: Vec<Arc<Message>> = trimmed
        .iter()
        .filter(|m| m.role != Role::System)
        .cloned()
        .collect();
    assert_eq!(non_system[0].role, Role::User);
    let again = crate::agent::MessageBuffer::sanitized_model_messages(&non_system);
    assert_eq!(
        again.len(),
        non_system.len(),
        "oversized first batch must be dropped whole, not leaving orphan t1/t2 tools"
    );
    assert!(
        !trimmed.iter().any(|m| m
            .tool_call_id
            .as_deref()
            .is_some_and(|id| id == "t1" || id == "t2")),
        "batch_a's tool results must be gone together with its assistant tool_calls"
    );
}

/// Simulates provider-side overflow when local estimates underestimate real tokens:
/// server keeps returning ContextOverflow above a 160k "real token" threshold even
/// while local estimates already fit the compactor's threshold. Progressive target
/// shrink must drive retries down to fit within MAX_CONTEXT_OVERFLOW_RETRIES.
#[tokio::test]
async fn full_compact_provider_only_overflow_shrinks_each_retry_and_succeeds() {
    #[derive(Default)]
    struct ServerOverflowProvider {
        seen_estimates: Mutex<Vec<u32>>,
    }

    #[async_trait]
    impl Provider for ServerOverflowProvider {
        async fn stream(
            &self,
            messages: &[Arc<Message>],
            tools: &[Arc<ToolDefinition>],
            config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            crate::provider::resolve_request_config(messages, tools, config)?;
            let est = crate::utils::tokens::estimate_request_input_tokens(messages, tools);
            self.seen_estimates.lock().unwrap().push(est);
            if est > 160_000 {
                return Err(ProviderError::ContextOverflow(
                    "simulated server window exceeded".to_string(),
                ));
            }
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                    "<summary>ok</summary>".to_string(),
                ))),
                Ok(ModelStreamItem::ResponseMeta {
                    response_id: Some("summary-1".to_string()),
                    finish_reason: Some(FinishReason::Stop),
                }),
                Ok(ModelStreamItem::Complete),
            ])))
        }

        fn name(&self) -> &str {
            "server-overflow"
        }
    }

    // One user round ("继续") with 60 tool batches of ~6k estimated tokens each
    // (~360k local tokens total), far above the 262k local budget and threshold.
    let mut history = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("继续")),
    ];
    for i in 0..60 {
        let mut asst = Message::assistant("");
        asst.tool_calls = Some(vec![ToolCall {
            id: format!("c{i}"),
            name: "write_file".to_string(),
            arguments: serde_json::json!({"path": format!("f{i}.txt"), "data": "a".repeat(12_000)}),
            signature: None,
        }]);
        history.push(Arc::new(asst));
        history.push(Arc::new(Message::tool_result(
            MessageId::default(),
            format!("c{i}"),
            "ok",
        )));
    }

    let provider = Arc::new(ServerOverflowProvider::default());
    let model_config = ModelConfig {
        context_window: 262_144,
        ..Default::default()
    };
    let result = Compactor::default()
        .full_compact(&history, &[], provider.clone(), &model_config, None)
        .await
        .expect("progressive budget shrink must succeed within 3 retries");

    assert!(result.messages[0].text_content().contains("ok"));
    let seen = provider.seen_estimates.lock().unwrap();
    assert_eq!(seen.len(), 3, "expected 3 summary attempts, saw {seen:?}");
    assert!(
        seen[0] > seen[1] && seen[1] > seen[2] && seen[1] < seen[0] * 9 / 10,
        "each retry must shrink input substantially, saw {seen:?}"
    );
}

#[tokio::test]
async fn full_compact_preserves_unlocked_deferred_tools_via_summary_meta() {
    #[derive(Debug)]
    struct SummaryStub;
    #[async_trait]
    impl Provider for SummaryStub {
        async fn stream(
            &self,
            _messages: &[Arc<Message>],
            _tools: &[Arc<ToolDefinition>],
            _config: &ModelConfig,
        ) -> Result<ModelStream, ProviderError> {
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamItem::Chunk(crate::event::ContentChunk::Text(
                    "summary body".into(),
                ))),
                Ok(ModelStreamItem::ResponseMeta {
                    response_id: Some("r-sum".into()),
                    finish_reason: Some(crate::types::FinishReason::Stop),
                }),
                Ok(ModelStreamItem::Complete),
            ])))
        }
        fn name(&self) -> &'static str {
            "summary-stub"
        }
    }

    use crate::provider::tool_mode::plan_tool_projection;
    use crate::tools::exposure::{unlocked_tool_names, ToolExposurePolicy};
    use crate::tools::{Tool, ToolExecCtx, ToolExposure, ToolRegistry};
    use crate::types::{ToolOutput, TOOL_ADDITIONS_META_KEY, TOOL_ERROR_META_KEY};

    struct StubDefTool {
        name: &'static str,
        exposure: ToolExposure,
    }
    #[async_trait]
    impl Tool for StubDefTool {
        fn name(&self) -> &'static str {
            self.name
        }
        fn desc(&self) -> &'static str {
            "stub tool"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn exposure(&self) -> ToolExposure {
            self.exposure
        }
        async fn exec(
            &self,
            _args: serde_json::Value,
            _ctx: ToolExecCtx<'_>,
        ) -> crate::types::Result<ToolOutput> {
            Ok(ToolOutput::text("ok"))
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register(StubDefTool {
        name: "read",
        exposure: ToolExposure::Direct,
    });
    registry.register(StubDefTool {
        name: "mcp__s__echo",
        exposure: ToolExposure::Deferred,
    });
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());

    let mk_call_msg = |id: &str, name: &str| {
        Arc::new(Message {
            role: Role::Assistant,
            tool_calls: Some(vec![crate::types::ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments: serde_json::json!({}),
                signature: None,
            }]),
            ..Default::default()
        })
    };
    let search_result = {
        let mut m = Message {
            role: Role::Tool,
            tool_call_id: Some("c_search".into()),
            content: vec![crate::types::ContentBlock::Text {
                text: "Loaded 1 tool.".into(),
            }],
            ..Default::default()
        };
        m.metadata = Some(std::collections::HashMap::from([
            (
                TOOL_ADDITIONS_META_KEY.to_string(),
                "[\"mcp__s__echo\"]".to_string(),
            ),
            (TOOL_ERROR_META_KEY.to_string(), "false".to_string()),
        ]));
        Arc::new(m)
    };
    let messages = vec![
        Arc::new(Message::system("sys prompt")),
        Arc::new(Message::user("start")),
        mk_call_msg("c_search", "tool_search"),
        search_result,
        mk_call_msg("c_exec", "mcp__s__echo"),
        Arc::new(Message {
            role: Role::Tool,
            tool_call_id: Some("c_exec".into()),
            content: vec![crate::types::ContentBlock::Text {
                text: "echoed".into(),
            }],
            ..Default::default()
        }),
        Arc::new(Message::user("continue")),
    ];
    let unlocked_before = unlocked_tool_names(messages.iter().map(|m| m.as_ref()));
    let tools_before = policy.declared_definitions_for_messages(&registry, &messages);
    assert_eq!(
        tools_before
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["mcp__s__echo", "read"]
    );

    let compactor = Compactor::new(0.9, 2, 10);
    let result = compactor
        .full_compact(
            &messages,
            &tools_before,
            Arc::new(SummaryStub),
            &ModelConfig::default(),
            None,
        )
        .await
        .expect("full_compact succeeds");

    // Summary is Role::User at head and carries the unlocked names on _meta.
    assert_eq!(result.messages[0].role, Role::User);
    assert!(result.messages[0]
        .metadata
        .as_ref()
        .is_some_and(|m| m.contains_key(TOOL_ADDITIONS_META_KEY)));
    // Serde roundtrip keeps _meta (JSONL persistence guarantee).
    let encoded = serde_json::to_string(&result.messages[0]).unwrap();
    let decoded: Message = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.metadata, result.messages[0].metadata);

    let unlocked_after = unlocked_tool_names(result.messages.iter().map(|m| m.as_ref()));
    assert_eq!(
        unlocked_after, unlocked_before,
        "fold after compaction equals fold before"
    );

    let tools_after = policy.declared_definitions_for_messages(&registry, &result.messages);
    assert_eq!(
        tools_after
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["mcp__s__echo", "read"]
    );
    let plan = plan_tool_projection(&result.messages, &tools_after);
    assert_eq!(
        plan.baseline
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["read"]
    );
    assert_eq!(plan.deltas.len(), 1);
    assert_eq!(
        plan.deltas[0].0, 0,
        "summary-anchored delta flushes at head position 0"
    );
    assert_eq!(plan.deltas[0].1[0].name, "mcp__s__echo");
}

#[test]
fn micro_compact_preserves_meta_unlocks_on_cleared_and_retained_results() {
    use crate::tools::exposure::unlocked_tool_names;
    use crate::types::{TOOL_ADDITIONS_META_KEY, TOOL_ERROR_META_KEY};

    let compactor = Compactor::new(0.5, 0, 2);
    let mut old_search = Message::tool_result(MessageId::default(), "c1", "old search output");
    old_search.metadata = Some(std::collections::HashMap::from([
        (
            TOOL_ADDITIONS_META_KEY.to_string(),
            "[\"mcp__s__echo\"]".to_string(),
        ),
        (TOOL_ERROR_META_KEY.to_string(), "false".to_string()),
    ]));
    let mut retained_search = Message::tool_result(MessageId::default(), "c3", "recent output");
    retained_search.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"mcp__s__other\"]".to_string(),
    )]));

    let messages: Vec<Arc<Message>> = vec![
        Arc::new(Message::user("start")),
        Arc::new(old_search),
        Arc::new(Message::tool_result(
            MessageId::default(),
            "c2",
            "old plain output",
        )),
        Arc::new(retained_search.clone()),
        Arc::new(Message::user("continue")),
    ];
    let unlocked_before = unlocked_tool_names(messages.iter().map(|m| m.as_ref()));
    assert_eq!(unlocked_before.len(), 2);

    let compacted = compactor
        .micro_compact(&messages)
        .expect("old tool results cleared");
    // Index 1 cleared: content replaced but metadata (_meta + tool_error) intact.
    assert_eq!(
        compacted[1].text_content(),
        "[Old tool result content cleared]"
    );
    assert_eq!(compacted[1].metadata, messages[1].metadata);
    // Retained index 3 untouched including _meta.
    assert_eq!(compacted[3].metadata, messages[3].metadata);
    assert_eq!(compacted[3].text_content(), "recent output");

    let unlocked_after = unlocked_tool_names(compacted.iter().map(|m| m.as_ref()));
    assert_eq!(unlocked_after, unlocked_before);
}

#[tokio::test]
async fn full_compact_ignores_orphan_meta_unlocks_outside_recent() {
    use crate::tools::exposure::unlocked_tool_names;
    use crate::types::{FinishReason, Role, TOOL_ADDITIONS_META_KEY};

    let provider: Arc<dyn Provider> = Arc::new(FixedStreamProvider {
        items: vec![
            ModelStreamItem::Chunk(crate::event::ContentChunk::Text("summary text".to_string())),
            ModelStreamItem::ResponseMeta {
                response_id: Some("r-orphan".to_string()),
                finish_reason: Some(FinishReason::Stop),
            },
            ModelStreamItem::Complete,
        ],
    });

    let asst_call = |id: &str| {
        Arc::new(Message {
            role: Role::Assistant,
            tool_calls: Some(vec![ToolCall {
                id: id.to_string(),
                name: "tool_search".to_string(),
                arguments: serde_json::json!({"query": "keep"}),
                signature: None,
            }]),
            ..Default::default()
        })
    };
    let tool_msg = |call_id: &str, text: &str, unlocks: &[&str]| {
        let mut m = Message {
            role: Role::Tool,
            tool_call_id: Some(call_id.to_string()),
            content: vec![crate::types::ContentBlock::Text {
                text: text.to_string(),
            }],
            ..Default::default()
        };
        if !unlocks.is_empty() {
            let list: Vec<String> = unlocks.iter().map(|s| (*s).to_string()).collect();
            m.metadata = Some(std::collections::HashMap::from([(
                TOOL_ADDITIONS_META_KEY.to_string(),
                serde_json::to_string(&list).unwrap(),
            )]));
        }
        Arc::new(m)
    };

    let history = vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("old task")),
        asst_call("c_search"),
        tool_msg("c_search", "loaded keep", &["mcp__srv__keep"]),
        // Duplicate id after a completed assistant batch: sanitize drops the extra result.
        tool_msg(
            "c_search",
            "late duplicate with meta",
            &["mcp__srv__dup_orphan"],
        ),
        // Plain orphan tool result with no preceding assistant call.
        tool_msg("c_orphan_none", "orphan result", &["mcp__srv__orphan"]),
        Arc::new(Message::assistant("old answer")),
        Arc::new(Message::user("recent 1")),
        Arc::new(Message::assistant("recent answer 1")),
        Arc::new(Message::user("recent 2")),
    ];

    let mk_def = |name: &str| {
        Arc::new(ToolDefinition {
            name: name.to_string(),
            description: "deferred stub".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            estimated_tokens: 8,
        })
    };
    let tools = vec![
        mk_def("mcp__srv__keep"),
        mk_def("mcp__srv__orphan"),
        mk_def("mcp__srv__dup_orphan"),
    ];

    let sanitized = crate::agent::MessageBuffer::sanitized_model_messages(&history);
    let expected_unlocked = unlocked_tool_names(sanitized.iter().map(|m| m.as_ref()));
    assert_eq!(
        expected_unlocked,
        std::collections::BTreeSet::from(["mcp__srv__keep".to_string()])
    );
    // Without sanitization the raw fold would pick up the orphan unlocks (bug trigger).
    let raw_unlocked = unlocked_tool_names(history.iter().map(|m| m.as_ref()));
    assert!(raw_unlocked.contains("mcp__srv__orphan"));
    assert!(raw_unlocked.contains("mcp__srv__dup_orphan"));

    let result = Compactor::new(0.9, 3, 5)
        .full_compact(&history, &tools, provider, &ModelConfig::default(), None)
        .await
        .expect("full compact succeeds");

    let summary = &result.messages[0];
    assert_eq!(summary.role, Role::User);
    let summary_unlocks = unlocked_tool_names([summary.as_ref()]);
    assert!(summary_unlocks.contains("mcp__srv__keep"));
    assert!(!summary_unlocks.contains("mcp__srv__orphan"));
    assert!(!summary_unlocks.contains("mcp__srv__dup_orphan"));

    let post_unlocked = unlocked_tool_names(result.messages.iter().map(|m| m.as_ref()));
    assert_eq!(post_unlocked, expected_unlocked);
}
