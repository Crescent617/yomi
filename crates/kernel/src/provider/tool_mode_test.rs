use super::*;
use crate::config::ModelProvider;
use serde_json::json;

fn model(provider: ModelProvider, endpoint: &str, id: &str) -> ModelConfig {
    ModelConfig {
        provider,
        endpoint: endpoint.to_string(),
        model_id: id.to_string(),
        tool_support: Default::default(),
        ..ModelConfig::default()
    }
}

fn def(name: &str) -> Arc<ToolDefinition> {
    Arc::new(ToolDefinition {
        name: name.to_string(),
        description: format!("desc {name}"),
        parameters: json!({"type": "object", "properties": {}}),
        estimated_tokens: 0,
    })
}

fn tool_msg(names: &[&str]) -> Arc<Message> {
    let list: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
    let mut m = Message {
        role: Role::Tool,
        tool_call_id: Some("c".into()),
        ..Default::default()
    };
    m.metadata = Some(std::collections::HashMap::from([(
        crate::types::TOOL_ADDITIONS_META_KEY.to_string(),
        serde_json::to_string(&list).unwrap(),
    )]));
    Arc::new(m)
}

fn plain(role: Role) -> Arc<Message> {
    Arc::new(Message {
        role,
        ..Default::default()
    })
}

#[test]
fn auto_rules_verified_families_only() {
    // Kimi coding Chat Completions verified -> SystemTools
    let m = model(
        ModelProvider::OpenAI,
        "https://api.kimi.com/coding/v1",
        "kimi-for-coding",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::SystemTools);
    // Highspeed not in allowlist -> TopLevel
    let m = model(
        ModelProvider::OpenAI,
        "https://api.kimi.com/coding/v1",
        "kimi-for-coding-highspeed",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);
    // DeepSeek silently ignores system.tools -> TopLevel
    let m = model(
        ModelProvider::OpenAI,
        "https://api.deepseek.com/v1",
        "deepseek-chat",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);
    // Custom gateway with verified non-kimi id still TopLevel unless explicit
    let m = model(
        ModelProvider::OpenAI,
        "https://gateway.example.com/v1",
        "coding-model-1217-xuande",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);

    // OpenAI Responses allowlisted models -> AdditionalTools
    let m = model(
        ModelProvider::OpenAIResponse,
        "https://api.openai.com/v1",
        "gpt-5.6-sol",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::AdditionalTools);
    let m = model(
        ModelProvider::OpenAIResponse,
        "https://api.openai.com/v1",
        "gpt-4.1",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);
    // Kimi Responses verified additional_tools
    let m = model(
        ModelProvider::OpenAIResponse,
        "https://api.kimi.com/coding/v1",
        "kimi-for-coding",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::AdditionalTools);

    // Anthropic pi family rules
    for id in [
        "claude-opus-4-8",
        "claude-opus-5-5",
        "claude-sonnet-5.5",
        "anthropic/claude-haiku-5-5",
    ] {
        let m = model(ModelProvider::Anthropic, "https://api.anthropic.com", id);
        assert_eq!(
            resolve_tool_wire_mode(&m),
            ToolWireMode::InlineTools,
            "{id}"
        );
    }
    for id in ["claude-sonnet-4-5", "claude-opus-4-6", "claude-3-5-sonnet"] {
        let m = model(ModelProvider::Anthropic, "https://api.anthropic.com", id);
        assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel, "{id}");
    }
}

#[test]
fn mismatched_explicit_mode_falls_back() {
    let mut m = model(ModelProvider::OpenAI, "https://example.com/v1", "x");
    m.tool_support = ToolSupportConfig::InlineTools;
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);
    m.tool_support = ToolSupportConfig::SystemTools;
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::SystemTools);
    m.tool_support = ToolSupportConfig::None;
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);
}

#[test]
fn plan_bijection_and_safe_flush_boundaries() {
    let tools: Vec<Arc<ToolDefinition>> = ["core_b", "core_a", "d1", "d2", "d3"]
        .into_iter()
        .map(def)
        .collect();
    // assistant(tool_calls) -> tool(d1) -> tool(d2) -> system(skipped) -> tool(unrelated) -> user -> assistant
    let mut assistant = Message {
        role: Role::Assistant,
        ..Default::default()
    };
    assistant.tool_calls = Some(vec![crate::types::ToolCall {
        id: "c1".into(),
        name: "core_a".into(),
        arguments: json!({}),
    }]);
    let msgs = vec![
        plain(Role::User),             // 0
        Arc::new(assistant),           // 1 (followed by Tool -> not boundary)
        tool_msg(&["d2", "d1", "d1"]), // 2 (followed by Tool -> not boundary)
        tool_msg(&["d2"]), // 3 (next non-sys is Tool -> not boundary? next is System then Tool -> skip sys sees Tool)
        plain(Role::System), // 4 (followed by Tool -> not boundary)
        tool_msg(&[]),     // 5 (followed by User -> boundary!)
        plain(Role::User), // 6
    ];
    // Note tool_msg(&[]) writes nothing into _meta; deltas for d1/d2 all flush at index 5.
    let plan = plan_tool_projection(&msgs, &tools);
    let b: Vec<_> = plan.baseline.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(b, vec!["core_a", "core_b", "d3"]);
    assert_eq!(plan.deltas.len(), 1);
    assert_eq!(plan.deltas[0].0, 5);
    let d: Vec<_> = plan.deltas[0].1.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(d, vec!["d1", "d2"]);

    // Bijection check
    let mut all: Vec<String> = plan.baseline.iter().map(|d| d.name.clone()).collect();
    for (_, list) in &plan.deltas {
        all.extend(list.iter().map(|d| d.name.clone()));
    }
    all.sort();
    assert_eq!(all, vec!["core_a", "core_b", "d1", "d2", "d3"]);

    // Delta on summary at head flushes before first user message (index 0 System not followed by Tool -> boundary 0)
    let summary = {
        let mut m = Message {
            role: Role::System,
            ..Default::default()
        };
        m.metadata = Some(std::collections::HashMap::from([(
            crate::types::TOOL_ADDITIONS_META_KEY.to_string(),
            "[\"d3\"]".to_string(),
        )]));
        Arc::new(m)
    };
    let msgs2 = vec![summary, plain(Role::User), tool_msg(&["d1"])];
    let plan2 = plan_tool_projection(&msgs2, &tools);
    assert_eq!(plan2.deltas.len(), 2);
    assert_eq!(plan2.deltas[0], (0, vec![def("d3")]));
    assert_eq!(plan2.deltas[1].0, 2);
    let b2: Vec<_> = plan2.baseline.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(b2, vec!["core_a", "core_b", "d2"]);
}

#[test]
fn fallback_cache_remembers_degrade() {
    let cache = ToolProjectionFallback::new();
    let m = model(
        ModelProvider::OpenAIResponse,
        "https://api.kimi.com/coding/v1",
        "kimi-for-coding",
    );
    assert_eq!(
        cache.effective_mode(&m, ToolWireMode::AdditionalTools),
        ToolWireMode::AdditionalTools
    );
    assert!(cache.mark_degraded(&m, ToolWireMode::AdditionalTools));
    assert!(!cache.mark_degraded(&m, ToolWireMode::AdditionalTools));
    assert_eq!(
        cache.effective_mode(&m, ToolWireMode::AdditionalTools),
        ToolWireMode::TopLevel
    );
    assert_eq!(
        cache.effective_mode(&m, ToolWireMode::TopLevel),
        ToolWireMode::TopLevel
    );
}
