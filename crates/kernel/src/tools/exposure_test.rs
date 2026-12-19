use super::*;
use crate::tools::ToolExposure;
use serde_json::json;

struct StubTool {
    name: &'static str,
    exposure: ToolExposure,
}

#[async_trait::async_trait]
impl Tool for StubTool {
    async fn exec(
        &self,
        _args: Value,
        _ctx: crate::tools::ToolExecCtx<'_>,
    ) -> crate::types::Result<crate::types::ToolOutput> {
        Ok(crate::types::ToolOutput::text("ok"))
    }
    fn name(&self) -> &str {
        self.name
    }
    fn desc(&self) -> &str {
        "stub"
    }
    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn exposure(&self) -> ToolExposure {
        self.exposure
    }
}

fn msg_with_additions(names: &[&str]) -> Message {
    let list: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
    let mut m = Message {
        role: crate::types::Role::Tool,
        ..Default::default()
    };
    if let Some(enc) = encode_tool_additions(&list) {
        m.metadata = Some(std::collections::HashMap::from([(
            TOOL_ADDITIONS_META_KEY.to_string(),
            enc,
        )]));
    }
    m
}

#[test]
fn fold_unlocked_handles_invalid_and_merges_meta() {
    let mut bad = Message {
        role: crate::types::Role::Tool,
        ..Default::default()
    };
    bad.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "not json".to_string(),
    )]));
    let mut m1 = msg_with_additions(&["b", "a"]);
    m1.metadata
        .as_mut()
        .unwrap()
        .insert("tool_error".into(), "false".into());
    let m2 = msg_with_additions(&["a", "c"]);
    let set = unlocked_tool_names([&bad, &m1, &m2]);
    assert_eq!(
        set.into_iter().collect::<Vec<_>>(),
        vec!["a".to_string(), "b".into(), "c".into()]
    );
    assert_eq!(
        m1.metadata
            .as_ref()
            .unwrap()
            .get("tool_error")
            .map(String::as_str),
        Some("false")
    );
}

#[test]
fn policy_declared_and_gate_agree() {
    let mut reg = ToolRegistry::new();
    reg.register(StubTool {
        name: "read",
        exposure: ToolExposure::Direct,
    });
    reg.register(StubTool {
        name: "mcp__s__alpha",
        exposure: ToolExposure::Deferred,
    });
    reg.register(StubTool {
        name: "mcp__s__beta",
        exposure: ToolExposure::Deferred,
    });
    reg.register(StubTool {
        name: "bash",
        exposure: ToolExposure::Direct,
    });
    reg.register(StubTool {
        name: "secret",
        exposure: ToolExposure::Hidden,
    });
    let policy = ToolExposurePolicy::new(vec!["^bash$".to_string()], vec!["read".to_string()]);
    assert_eq!(
        policy.exposure_of(reg.get("read").unwrap().as_ref()),
        ToolExposure::Deferred
    );
    assert_eq!(
        policy.exposure_of(reg.get("secret").unwrap().as_ref()),
        ToolExposure::Hidden
    );

    let mut m = Message {
        role: crate::types::Role::Assistant,
        ..Default::default()
    };
    m.tool_calls = Some(vec![crate::types::ToolCall {
        id: "c1".into(),
        name: "mcp__s__beta".into(),
        arguments: json!({}),
    }]);
    let msgs = vec![
        Arc::new(m),
        Arc::new(msg_with_additions(&["mcp__s__alpha"])),
    ];
    let defs = policy.declared_definitions_for_messages(&reg, &msgs);
    let names: Vec<_> = defs.iter().map(|d| d.name.as_str()).collect();
    // `mcp__s__beta` appears only in assistant `tool_calls` (e.g. a gated call from
    // an earlier turn) without a `tool_search` `_meta` unlock: it must NOT become
    // declared or executable, otherwise guessing a name would self-activate it.
    assert_eq!(names, vec!["mcp__s__alpha"]);
    assert!(policy.can_execute(&reg, "mcp__s__alpha", &msgs));
    assert!(!policy.can_execute(&reg, "mcp__s__beta", &msgs));
    assert!(!policy.can_execute(&reg, "read", &msgs));
    assert!(!policy.can_execute(&reg, "bash", &msgs));
    assert!(!policy.can_execute(&reg, "secret", &msgs));
}

#[test]
fn glob_defer_pattern_matches_prefix() {
    let policy = ToolExposurePolicy::new(Vec::new(), vec!["mcp__github__*".to_string()]);
    let t = StubTool {
        name: "mcp__github__create_issue",
        exposure: ToolExposure::Direct,
    };
    assert_eq!(policy.exposure_of(&t), ToolExposure::Deferred);
}

#[test]
fn schema_normalization_and_declarable() {
    let norm = normalize_input_schema(&json!({"properties": {"a": {"type": "string"}}}));
    assert_eq!(norm["type"], "object");
    assert!(is_input_schema_declarable(&norm));

    assert!(!is_input_schema_declarable(&json!({
        "type": "object",
        "properties": {"$vectorSearch": {"type": "string"}}
    })));
    assert!(!is_input_schema_declarable(&json!({
        "type": "object",
        "properties": {"a": {"properties": {"bad name": {"type": "number"}}}}
    })));
    // Literal values under enum/default are not property maps.
    assert!(is_input_schema_declarable(&json!({
        "type": "object",
        "properties": {"a": {"enum": ["$ok", "StartTime<"], "default": {"$weird": 1}}}
    })));
    assert!(!is_input_schema_declarable(&json!({
        "properties": {"": {"type": "string"}}
    })));
    let long = "x".repeat(65);
    assert!(!is_input_schema_declarable(&json!({
        "properties": {(long): {"type": "string"}}
    })));
}
