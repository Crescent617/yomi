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
        signature: None,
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
    let gate = crate::tools::tool_search::gate_declared_names(&policy, &reg, &msgs);
    let declared = policy.declared_names_for_messages(&reg, &msgs);
    assert_eq!(gate, declared, "gate and declared sets must agree");
    assert!(gate.contains("mcp__s__alpha"));
    assert!(!gate.contains("mcp__s__beta"));
    assert!(!gate.contains("read"));
    assert!(!gate.contains("bash"));
    assert!(!gate.contains("secret"));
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
fn input_schema_declarable() {
    assert!(is_input_schema_declarable(&json!({
        "type": "object",
        "properties": {"a": {"type": "string"}}
    })));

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

#[test]
fn unlocked_skips_internal_and_keeps_user_and_system_summaries() {
    let mut internal = msg_with_additions(&["internal_only"]);
    internal.role = crate::types::Role::Internal;
    let mut user_summary = msg_with_additions(&["from_user_summary"]);
    user_summary.role = crate::types::Role::User;
    let mut sys_msg = msg_with_additions(&["from_system"]);
    sys_msg.role = crate::types::Role::System;

    let set = unlocked_tool_names([&internal, &user_summary, &sys_msg]);
    assert!(!set.contains("internal_only"));
    assert!(set.contains("from_user_summary"));
    assert!(set.contains("from_system"));

    // Folding full buffer matches folding provider_messages (Internal filtered out).
    let msgs = vec![
        Arc::new(internal),
        Arc::new(user_summary),
        Arc::new(sys_msg),
    ];
    let provider_msgs: Vec<Arc<Message>> = msgs
        .iter()
        .filter(|m| m.role != crate::types::Role::Internal)
        .cloned()
        .collect();
    let mut reg = ToolRegistry::new();
    for name in ["internal_only", "from_user_summary", "from_system"] {
        reg.register(StubTool {
            name,
            exposure: ToolExposure::Deferred,
        });
    }
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let full = policy.declared_names_for_messages(&reg, &msgs);
    let prov = policy.declared_names_for_messages(&reg, &provider_msgs);
    assert_eq!(full, prov);
    assert_eq!(full.len(), 2);
}

#[test]
fn tool_search_is_never_deferred_by_globs_and_respects_blocklist() {
    use crate::tools::tool_search::{gate_declared_names, TOOL_SEARCH_TOOL_NAME};

    let mut reg = ToolRegistry::new();
    reg.register(StubTool {
        name: TOOL_SEARCH_TOOL_NAME,
        exposure: ToolExposure::Direct,
    });
    reg.register(StubTool {
        name: "tool_other",
        exposure: ToolExposure::Direct,
    });
    reg.register(StubTool {
        name: "mcp__s__alpha",
        exposure: ToolExposure::Deferred,
    });

    for pat in ["*", "tool_*", "tool_search"] {
        let policy = ToolExposurePolicy::new(Vec::new(), vec![pat.to_string()]);
        let ts = reg.get(TOOL_SEARCH_TOOL_NAME).unwrap();
        assert_eq!(
            policy.exposure_of(ts.as_ref()),
            ToolExposure::Direct,
            "{pat}"
        );
        let unlocked = BTreeSet::new();
        let declared = policy.declared_names(&reg, &unlocked);
        assert!(declared.contains(TOOL_SEARCH_TOOL_NAME), "{pat}");
        assert_eq!(
            declared.contains("tool_other"),
            pat == "tool_search",
            "{pat}"
        );
        assert!(!declared.contains("mcp__s__alpha"), "{pat}");
        let msgs: Vec<Arc<Message>> = Vec::new();
        let gate = gate_declared_names(&policy, &reg, &msgs);
        assert_eq!(gate, declared, "{pat}");
        assert!(gate.contains(TOOL_SEARCH_TOOL_NAME));
        // Non-tool_search tools matched by "*" are Deferred.
        let other = reg.get("tool_other").unwrap();
        if pat != "tool_search" {
            assert_eq!(policy.exposure_of(other.as_ref()), ToolExposure::Deferred);
        }
    }

    // Blocklist still hides tool_search even when globs keep it Direct.
    let blocked = ToolExposurePolicy::new(vec!["^TOOL_SEARCH$".to_string()], vec!["*".to_string()]);
    let ts = reg.get(TOOL_SEARCH_TOOL_NAME).unwrap();
    assert!(blocked.is_blocked("tool_search"));
    assert!(!blocked.is_declared(ts.as_ref(), &BTreeSet::new()));
    assert!(!blocked
        .declared_names(&reg, &BTreeSet::new())
        .contains(TOOL_SEARCH_TOOL_NAME));
}

#[test]
fn blocklist_precompiled_skips_bad_regex_and_matches_case_insensitively() {
    let policy = ToolExposurePolicy::new(
        vec!["^BASH$".to_string(), "[invalid".to_string()],
        Vec::new(),
    );
    assert!(policy.is_blocked("bash"));
    assert!(policy.is_blocked("Bash"));
    assert!(!policy.is_blocked("read"));
}

#[tokio::test]
async fn jsonl_roundtrip_preserves_meta_unlocks_for_declared_and_gate() {
    use crate::storage::message::JsonlMessageStore;
    use crate::storage::MessageStore;
    use crate::tools::tool_search::gate_declared_names;

    let temp = tempfile::tempdir().unwrap();
    let store = JsonlMessageStore::new(temp.path(), temp.path());

    let mut search_tr = msg_with_additions(&["alpha", "blocked", "secret"]);
    search_tr.tool_call_id = Some("c_search".into());
    let mut internal = msg_with_additions(&["internal_only"]);
    internal.role = crate::types::Role::Internal;
    let msgs = vec![
        Message::user("go"),
        search_tr,
        internal,
        Message::assistant("done"),
    ];
    store.append("sess_meta", &msgs).await.unwrap();
    let loaded = store.get("sess_meta").await.unwrap();
    assert_eq!(loaded[1].role, crate::types::Role::Tool);
    assert!(loaded[1]
        .metadata
        .as_ref()
        .is_some_and(|m| m.contains_key(TOOL_ADDITIONS_META_KEY)));
    let arc_msgs: Vec<Arc<Message>> = loaded.into_iter().map(Arc::new).collect();

    let mut reg = ToolRegistry::new();
    reg.register(StubTool {
        name: "alpha",
        exposure: ToolExposure::Deferred,
    });
    reg.register(StubTool {
        name: "blocked",
        exposure: ToolExposure::Deferred,
    });
    reg.register(StubTool {
        name: "secret",
        exposure: ToolExposure::Hidden,
    });
    reg.register(StubTool {
        name: "internal_only",
        exposure: ToolExposure::Deferred,
    });

    let policy = ToolExposurePolicy::new(vec!["^blocked$".to_string()], Vec::new());
    let defs = policy.declared_definitions_for_messages(&reg, &arc_msgs);
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, vec!["alpha"]);
    let gate = gate_declared_names(&policy, &reg, &arc_msgs);
    assert_eq!(gate, BTreeSet::from(["alpha".to_string()]));
}
