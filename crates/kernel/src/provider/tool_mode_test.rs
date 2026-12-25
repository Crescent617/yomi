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
        "custom-internal-model",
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
        signature: None,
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
    assert!(!plan.force_top_level);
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

#[test]
fn auto_rules_narrowed_negative_cases() {
    // DeepSeek never auto-selects SystemTools (nor any incremental mode).
    for id in ["deepseek-chat", "deepseek-reasoner"] {
        let m = model(ModelProvider::OpenAI, "https://api.deepseek.com/v1", id);
        assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel, "{id}");
    }
    // Non-Kimi model on Kimi host is not SystemTools either.
    let m = model(
        ModelProvider::OpenAI,
        "https://api.kimi.com/coding/v1",
        "deepseek-chat",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);
    let m = model(
        ModelProvider::OpenAI,
        "https://api.kimi.com/coding/v1",
        "kimi-k2-0905-preview",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);

    // Kimi Responses auto: only exact kimi-for-coding on api.kimi.com.
    for id in [
        "kimi-k2",
        "kimi-k2.5",
        "kimi-k3",
        "kimi-for-coding-highspeed",
        "KIMI-FOR-CODING",
    ] {
        let m = model(
            ModelProvider::OpenAIResponse,
            "https://api.kimi.com/coding/v1",
            id,
        );
        assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel, "{id}");
    }
    for endpoint in [
        "https://api.moonshot.cn/v1",
        "https://api.moonshot.ai/v1",
        "https://sub.kimi.com/coding/v1",
        "https://gateway.example.com/v1",
    ] {
        let m = model(ModelProvider::OpenAIResponse, endpoint, "kimi-for-coding");
        assert_eq!(
            resolve_tool_wire_mode(&m),
            ToolWireMode::TopLevel,
            "{endpoint}"
        );
    }

    // Anthropic InlineTools auto requires api.anthropic.com host.
    for endpoint in [
        "https://openrouter.ai/api/v1",
        "https://gateway.example.com",
        "https://anthropic.example.com/v1",
        "https://api.anthropic.com.evil.example",
    ] {
        for id in ["claude-opus-4-8", "claude-sonnet-5.5"] {
            let m = model(ModelProvider::Anthropic, endpoint, id);
            assert_eq!(
                resolve_tool_wire_mode(&m),
                ToolWireMode::TopLevel,
                "{endpoint} {id}"
            );
        }
    }

    // Responses auto never selects ToolSearch (OpenAI allowlist -> AdditionalTools).
    let m = model(
        ModelProvider::OpenAIResponse,
        "https://api.openai.com/v1",
        "gpt-5.5",
    );
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::TopLevel);
}

#[test]
fn explicit_tool_support_overrides_bypass_auto_narrowing() {
    let mut m = model(
        ModelProvider::Anthropic,
        "https://gateway.example.com",
        "claude-opus-4-8",
    );
    m.tool_support = ToolSupportConfig::InlineTools;
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::InlineTools);

    let mut m = model(
        ModelProvider::OpenAIResponse,
        "https://api.moonshot.cn/v1",
        "kimi-k2",
    );
    m.tool_support = ToolSupportConfig::AdditionalTools;
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::AdditionalTools);

    let mut m = model(
        ModelProvider::OpenAI,
        "https://api.deepseek.com/v1",
        "deepseek-chat",
    );
    m.tool_support = ToolSupportConfig::SystemTools;
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::SystemTools);

    let mut m = model(
        ModelProvider::OpenAIResponse,
        "https://custom.example.com/v1",
        "any",
    );
    m.tool_support = ToolSupportConfig::ToolSearch;
    assert_eq!(resolve_tool_wire_mode(&m), ToolWireMode::ToolSearch);
}

#[test]
fn plan_shrink_guard_forces_top_level_and_skips_internal() {
    let mut asst = Message {
        role: Role::Assistant,
        ..Default::default()
    };
    asst.tool_calls = Some(vec![crate::types::ToolCall {
        id: "c_x".into(),
        name: "d1".into(),
        arguments: json!({}),
        signature: None,
    }]);
    let base_msgs = vec![
        plain(Role::User),
        Arc::new(asst),
        tool_msg(&["d1"]),
        plain(Role::User),
    ];

    // d1 unlocked in _meta and present in tool_use/tool_result, but tools no longer has d1.
    let shrunk_tools = vec![def("base_a"), def("base_b")];
    let plan = plan_tool_projection(&base_msgs, &shrunk_tools);
    assert!(plan.force_top_level);
    assert!(plan.deltas.is_empty());
    let b: Vec<&str> = plan.baseline.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(b, vec!["base_a", "base_b"]);

    // Summary _meta unlock (User and System roles) also triggers shrink guard.
    for role in [Role::User, Role::System] {
        let mut summary = Message {
            role,
            ..Default::default()
        };
        summary.metadata = Some(std::collections::HashMap::from([(
            crate::types::TOOL_ADDITIONS_META_KEY.to_string(),
            "[\"d1\"]".to_string(),
        )]));
        let msgs = vec![Arc::new(summary), plain(Role::User)];
        let p = plan_tool_projection(&msgs, &shrunk_tools);
        assert!(p.force_top_level, "{role:?}");
        assert!(p.deltas.is_empty());
    }

    // Additive normal case unchanged: d1 present in tools.
    let full_tools = vec![def("base_a"), def("d1")];
    let p = plan_tool_projection(&base_msgs, &full_tools);
    assert!(!p.force_top_level);
    assert_eq!(p.deltas.len(), 1);
    assert_eq!(p.deltas[0].1[0].name, "d1");

    // Internal messages: _meta on Internal neither anchors deltas nor triggers shrink guard.
    let mut internal = Message {
        role: Role::Internal,
        ..Default::default()
    };
    internal.metadata = Some(std::collections::HashMap::from([(
        crate::types::TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"d1\",\"missing_tool\"]".to_string(),
    )]));
    let msgs = vec![plain(Role::User), Arc::new(internal), plain(Role::User)];
    let p = plan_tool_projection(&msgs, &full_tools);
    assert!(
        !p.force_top_level,
        "Internal _meta must not trigger shrink guard"
    );
    assert!(p.deltas.is_empty(), "Internal must not anchor deltas");
    let b: Vec<&str> = p.baseline.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(b, vec!["base_a", "d1"]);
}

#[test]
fn projection_dedups_first_anchor_and_reports_mixed_missing_unlocks() {
    let with_meta = |role: Role, names: &str| {
        let mut m = Message {
            role,
            ..Default::default()
        };
        m.metadata = Some(std::collections::HashMap::from([(
            crate::types::TOOL_ADDITIONS_META_KEY.to_string(),
            names.to_string(),
        )]));
        Arc::new(m)
    };

    // d1/d2 first anchor at idx 1 (next non-System/Internal msg idx 2 is Assistant, so flush_idx=1);
    // repeated d2 at idx 4 must not move anchor to idx 4, and names dedup within bucket.
    let msgs = vec![
        plain(Role::User),
        with_meta(Role::Tool, r#"["d2","d1","d2"]"#),
        plain(Role::Assistant),
        plain(Role::Tool),
        with_meta(Role::User, r#"["d2"]"#),
    ];
    let tools = vec![def("base"), def("d2"), def("d1")];
    let p = plan_tool_projection(&msgs, &tools);
    assert!(!p.force_top_level);
    assert_eq!(p.baseline.len(), 1);
    assert_eq!(p.baseline[0].name, "base");
    assert_eq!(p.deltas.len(), 1);
    assert_eq!(p.deltas[0].0, 1);
    let delta_names: Vec<&str> = p.deltas[0].1.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(delta_names, vec!["d1", "d2"]);

    // Non-Internal missing name mixed with present name still triggers full shrink plan.
    let mixed = vec![
        plain(Role::User),
        with_meta(Role::User, r#"["d1"]"#),
        plain(Role::User),
        with_meta(Role::User, r#"["missing_x"]"#),
    ];
    let p2 = plan_tool_projection(&mixed, &tools);
    assert!(p2.force_top_level);
    assert!(p2.deltas.is_empty());
    let p2_names: Vec<&str> = p2.baseline.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(p2_names, vec!["base", "d1", "d2"]);
}

#[test]
fn fallback_cache_tuple_keys_do_not_collide_on_pipe_separator() {
    let cache = ToolProjectionFallback::new();
    let a = model(
        ModelProvider::OpenAIResponse,
        "https://example.com/a|b",
        "model-c",
    );
    let b = model(
        ModelProvider::OpenAIResponse,
        "https://example.com/a",
        "b|model-c",
    );
    assert!(cache.mark_degraded(&a, ToolWireMode::AdditionalTools));
    assert_eq!(
        cache.effective_mode(&a, ToolWireMode::AdditionalTools),
        ToolWireMode::TopLevel
    );
    assert_eq!(
        cache.effective_mode(&b, ToolWireMode::AdditionalTools),
        ToolWireMode::AdditionalTools
    );
}

#[test]
fn fallback_cache_isolation_clone_and_shared() {
    let m = model(
        ModelProvider::OpenAIResponse,
        "https://isolated-fallback.example.com/v1",
        "kimi-for-coding",
    );
    let a = ToolProjectionFallback::new();
    let b = ToolProjectionFallback::new();
    assert!(a.mark_degraded(&m, ToolWireMode::AdditionalTools));
    assert_eq!(
        b.effective_mode(&m, ToolWireMode::AdditionalTools),
        ToolWireMode::AdditionalTools,
        "separate new() caches must be isolated"
    );
    let c = a.clone();
    assert_eq!(
        c.effective_mode(&m, ToolWireMode::AdditionalTools),
        ToolWireMode::TopLevel,
        "cloned fallback shares Arc"
    );

    let s1 = ToolProjectionFallback::shared();
    let s2 = ToolProjectionFallback::shared();
    let uniq = format!(
        "https://shared-{}.example.com/v1",
        crate::types::SessionId::new()
    );
    let sm = model(ModelProvider::OpenAIResponse, &uniq, "m");
    assert!(s1.mark_degraded(&sm, ToolWireMode::ToolSearch));
    assert_eq!(
        s2.effective_mode(&sm, ToolWireMode::ToolSearch),
        ToolWireMode::TopLevel
    );
}

#[test]
fn session_tool_support_gates_auto_on_defer_active() {
    // (provider, endpoint, model_id, expected incremental mode when defer active)
    let cases = [
        (
            ModelProvider::OpenAIResponse,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
            ToolWireMode::AdditionalTools,
        ),
        (
            ModelProvider::OpenAIResponse,
            "https://api.kimi.com/v1",
            "kimi-for-coding",
            ToolWireMode::AdditionalTools,
        ),
        (
            ModelProvider::Anthropic,
            "https://api.anthropic.com",
            "claude-sonnet-5-5",
            ToolWireMode::InlineTools,
        ),
        (
            ModelProvider::OpenAI,
            "https://api.kimi.com/coding/v1",
            "kimi-for-coding",
            ToolWireMode::SystemTools,
        ),
    ];
    for (provider, endpoint, id, expected_incremental) in cases {
        let m = model(provider, endpoint, id); // tool_support defaults to Auto
        assert_eq!(m.tool_support, ToolSupportConfig::Auto);

        // Without defer active: Auto degrades to None -> TopLevel wire mode.
        let support = session_tool_support(m.tool_support, false);
        assert_eq!(support, ToolSupportConfig::None);
        let mut cfg = m.clone();
        cfg.tool_support = support;
        assert_eq!(resolve_tool_wire_mode(&cfg), ToolWireMode::TopLevel);

        // With defer active: Auto keeps whitelist incremental format.
        let support = session_tool_support(m.tool_support, true);
        assert_eq!(support, ToolSupportConfig::Auto);
        cfg.tool_support = support;
        assert_eq!(resolve_tool_wire_mode(&cfg), expected_incremental);

        // Explicit non-Auto mode is respected regardless of defer_active.
        cfg.tool_support = ToolSupportConfig::AdditionalTools;
        assert_eq!(
            session_tool_support(cfg.tool_support, false),
            ToolSupportConfig::AdditionalTools
        );
        cfg.tool_support = ToolSupportConfig::None;
        assert_eq!(
            session_tool_support(cfg.tool_support, true),
            ToolSupportConfig::None
        );
    }
}
