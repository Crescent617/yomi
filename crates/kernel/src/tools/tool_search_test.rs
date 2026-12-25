use super::*;
use crate::tools::ToolOutput;
use crate::types::{Message, Role};
use std::sync::Arc;

struct FakeMcpTool {
    name: &'static str,
    desc: &'static str,
    exposure: ToolExposure,
}

#[async_trait::async_trait]
impl Tool for FakeMcpTool {
    fn name(&self) -> &str {
        self.name
    }
    fn desc(&self) -> &str {
        self.desc
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"text": {"type": "string", "description": "input text"}}
        })
    }
    fn exposure(&self) -> ToolExposure {
        self.exposure
    }
    fn namespace(&self) -> Option<ToolNamespace> {
        Some(ToolNamespace {
            name: "mcp__mock".to_string(),
            description: Some("mock server tools".to_string()),
        })
    }
    async fn exec(&self, _args: Value, _ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        Ok(ToolOutput::text("executed"))
    }
}

struct StaticCatalog {
    tools: Vec<Arc<dyn Tool>>,
    deferred: bool,
    namespaces: Vec<ToolNamespace>,
}

impl ToolCatalog for StaticCatalog {
    fn catalog_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }
    fn has_deferred_tools(&self) -> bool {
        self.deferred
    }
    fn static_namespaces(&self) -> Vec<ToolNamespace> {
        self.namespaces.clone()
    }
}

fn ctx() -> ToolExecCtx<'static> {
    // Leak-free static str ref for unit test.
    static CALL_ID: &str = "call_test";
    ToolExecCtx::new(CALL_ID, ".", "sess_test")
}

#[tokio::test]
async fn search_loads_deferred_and_records_meta() {
    let reg_tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(FakeMcpTool {
            name: "mcp__mock__echo_text",
            desc: "Echo text back to the caller\nsecond line",
            exposure: ToolExposure::Deferred,
        }),
        Arc::new(FakeMcpTool {
            name: "read",
            desc: "Read a file from disk",
            exposure: ToolExposure::Direct,
        }),
        Arc::new(FakeMcpTool {
            name: "hidden_tool",
            desc: "echo hidden secret",
            exposure: ToolExposure::Hidden,
        }),
    ];
    let mut reg = ToolRegistry::new();
    for tool in reg_tools {
        reg.register_arc(tool);
    }
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let tool = ToolSearchTool::new(policy);

    assert_eq!(tool.exposure(), ToolExposure::Direct);
    assert_eq!(tool.level(), Some(Level::Safe));

    let out = tool
        .exec(json!({"query": "echo"}), ts_ctx(&reg, &[]))
        .await
        .unwrap();
    assert!(out.success(), "{}", out.text_content());
    assert_eq!(
        out.text_content(),
        "Loaded 1 tool. They are available from your next call:\n- mcp__mock__echo_text: Echo text back to the caller"
    );
    let meta = out.metadata.as_ref().unwrap();
    assert_eq!(
        meta.get(TOOL_ADDITIONS_META_KEY).map(String::as_str),
        Some("[\"mcp__mock__echo_text\"]")
    );

    // Direct and Hidden tools never match.
    let out_direct = tool
        .exec(json!({"query": "read"}), ts_ctx(&reg, &[]))
        .await
        .unwrap();
    assert_eq!(out_direct.text_content(), "No matching tools found.");
    let out_hidden = tool
        .exec(json!({"query": "hidden"}), ts_ctx(&reg, &[]))
        .await
        .unwrap();
    assert_eq!(out_hidden.text_content(), "No matching tools found.");
}

#[tokio::test]
async fn search_uses_live_registry_context_and_validates_input() {
    let mut reg = ToolRegistry::new();
    reg.register(FakeMcpTool {
        name: "mcp__mock__later_tool",
        desc: "Late arriving remote tool",
        exposure: ToolExposure::Deferred,
    });
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let tool = ToolSearchTool::new(policy);
    let live_ctx = ts_ctx(&reg, &[]);

    let missing_ctx = tool.exec(json!({"query": "remote"}), ctx()).await.unwrap();
    assert!(missing_ctx.is_error);
    assert!(missing_ctx
        .text_content()
        .contains("tool_search execution context missing"));
    assert!(missing_ctx.metadata.is_none());

    let out = tool
        .exec(json!({"query": "remote"}), live_ctx)
        .await
        .unwrap();
    assert!(out.success());
    assert!(out.text_content().contains("mcp__mock__later_tool"));

    for bad in [
        json!({"query": "  "}),
        json!({"query": "remote", "limit": 0}),
        json!({"query": "remote", "limit": -1}),
        json!({"query": "remote", "limit": 1.5}),
        json!({"query": "remote", "limit": "2"}),
        json!({"query": "remote", "limit": false}),
    ] {
        let res = tool.exec(bad, ts_ctx(&reg, &[])).await.unwrap();
        assert!(res.is_error, "expected error for bad input");
        assert!(res.metadata.is_none());
    }
}

#[test]
fn gate_requires_meta_unlock_not_prior_tool_calls() {
    let mut reg = ToolRegistry::new();
    reg.register(FakeMcpTool {
        name: "mcp__mock__echo_text",
        desc: "echo",
        exposure: ToolExposure::Deferred,
    });
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let mut assistant = Message {
        role: Role::Assistant,
        ..Default::default()
    };
    assistant.tool_calls = Some(vec![crate::types::ToolCall {
        id: "c1".into(),
        name: "mcp__mock__echo_text".into(),
        arguments: json!({}),
        signature: None,
    }]);
    let messages = vec![Arc::new(Message::user("go")), Arc::new(assistant)];
    let gate = gate_declared_names(&policy, &reg, &messages);
    assert!(
        !gate.contains("mcp__mock__echo_text"),
        "pending call must not self-authorize"
    );

    // Once unlocked by a tool_search result, gate allows it.
    let mut tr = Message {
        role: Role::Tool,
        tool_call_id: Some("c0".into()),
        ..Default::default()
    };
    tr.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"mcp__mock__echo_text\"]".to_string(),
    )]));
    let after_unlock = vec![
        Arc::new(Message::user("go")),
        Arc::new(tr),
        Arc::new(messages[1].as_ref().clone()),
    ];
    assert!(gate_declared_names(&policy, &reg, &after_unlock).contains("mcp__mock__echo_text"));
}

fn ts_ctx(registry: &ToolRegistry, unlocked: &[&str]) -> ToolExecCtx<'static> {
    let mut c = ctx();
    c.tool_search_context = Some(Arc::new(ToolSearchContext {
        registry: registry.clone(),
        unlocked: unlocked.iter().map(|s| (*s).to_string()).collect(),
    }));
    c
}

#[tokio::test]
async fn search_excludes_unlocked_from_limit_and_reports_already_loaded() {
    let mut reg = ToolRegistry::new();
    reg.register(FakeMcpTool {
        name: "mcp__mock__alpha",
        desc: "shared widget alpha",
        exposure: ToolExposure::Deferred,
    });
    reg.register(FakeMcpTool {
        name: "mcp__mock__beta",
        desc: "shared widget beta",
        exposure: ToolExposure::Deferred,
    });
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let tool = ToolSearchTool::new(policy);

    // alpha already unlocked: limit=1 goes to beta (not consumed by alpha).
    let out = tool
        .exec(
            json!({"query": "shared widget", "limit": 1}),
            ts_ctx(&reg, &["mcp__mock__alpha"]),
        )
        .await
        .unwrap();
    assert!(
        out.text_content().contains("mcp__mock__beta"),
        "{}",
        out.text_content()
    );
    assert!(
        !out.text_content().contains("mcp__mock__alpha"),
        "{}",
        out.text_content()
    );
    assert_eq!(
        out.metadata
            .as_ref()
            .and_then(|m| m.get(TOOL_ADDITIONS_META_KEY))
            .map(String::as_str),
        Some("[\"mcp__mock__beta\"]")
    );

    // Query matching only already-loaded alpha -> clear already-loaded reply, no _meta.
    let out = tool
        .exec(
            json!({"query": "alpha", "limit": 5}),
            ts_ctx(&reg, &["mcp__mock__alpha"]),
        )
        .await
        .unwrap();
    assert!(out.success());
    assert!(
        out.text_content().contains("already loaded"),
        "{}",
        out.text_content()
    );
    assert!(out.text_content().contains("mcp__mock__alpha"));
    assert!(
        out.metadata.is_none(),
        "already-loaded reply must not add _meta: {:?}",
        out.metadata
    );

    // Query matching only an already-unlocked tool while nothing else matches:
    // never returns "No matching tools found." if loaded pool matches.
    let out = tool
        .exec(
            json!({"query": "alpha"}),
            ts_ctx(&reg, &["mcp__mock__alpha"]),
        )
        .await
        .unwrap();
    assert!(out.text_content().contains("already loaded"));

    // Neither pool matches.
    let out = tool
        .exec(
            json!({"query": "zzzznotfound"}),
            ts_ctx(&reg, &["mcp__mock__alpha"]),
        )
        .await
        .unwrap();
    assert_eq!(out.text_content(), "No matching tools found.");
    assert!(out.metadata.is_none());
}

#[tokio::test]
async fn exact_loaded_match_beats_weak_unloaded_match_without_meta_unlock() {
    let tool = ToolSearchTool::new(ToolExposurePolicy::new(Vec::new(), Vec::new()));

    for (loaded_name, weak_name) in [("alpha", "beta"), ("mcp__srv__alpha", "mcp__srv__beta")] {
        let mut reg = ToolRegistry::new();
        reg.register(FakeMcpTool {
            name: loaded_name,
            desc: "exact alpha tool",
            exposure: ToolExposure::Deferred,
        });
        reg.register(FakeMcpTool {
            name: weak_name,
            desc: "a helper mentioning alpha once",
            exposure: ToolExposure::Deferred,
        });
        let out = tool
            .exec(json!({"query": "alpha"}), ts_ctx(&reg, &[loaded_name]))
            .await
            .unwrap();
        assert!(out.success());
        assert!(
            out.text_content().contains("already loaded"),
            "{}",
            out.text_content()
        );
        assert!(
            out.text_content().contains(loaded_name),
            "{}",
            out.text_content()
        );
        assert!(
            !out.text_content().contains(weak_name),
            "{}",
            out.text_content()
        );
        assert!(
            !out.text_content().contains("Loaded "),
            "{}",
            out.text_content()
        );
        assert!(out
            .metadata
            .as_ref()
            .and_then(|m| m.get(TOOL_ADDITIONS_META_KEY))
            .is_none());
    }

    // Unloaded exact match is not blocked by an already-loaded exact match.
    let mut reg2 = ToolRegistry::new();
    reg2.register(FakeMcpTool {
        name: "alpha",
        desc: "loaded exact alpha",
        exposure: ToolExposure::Deferred,
    });
    reg2.register(FakeMcpTool {
        name: "mcp__srv2__alpha",
        desc: "unloaded exact alpha segment",
        exposure: ToolExposure::Deferred,
    });
    let out = tool
        .exec(json!({"query": "alpha"}), ts_ctx(&reg2, &["alpha"]))
        .await
        .unwrap();
    assert!(
        out.text_content().starts_with("Loaded 1 tool."),
        "{}",
        out.text_content()
    );
    assert!(out.text_content().contains("mcp__srv2__alpha"));
    assert_eq!(
        out.metadata
            .as_ref()
            .and_then(|m| m.get(TOOL_ADDITIONS_META_KEY))
            .map(String::as_str),
        Some("[\"mcp__srv2__alpha\"]")
    );
}

#[test]
fn plan_session_defer_registers_search_without_static_namespaces() {
    let sources: Vec<Arc<dyn crate::tools::ToolCatalog>> = Vec::new();
    let plan = plan_session_defer(&[], &["mcp__*".to_string()], &sources);
    assert!(plan.defer_active);
    assert!(plan.register_tool_search);
    assert!(plan.namespaces.is_empty());

    let set = build_session_tools(ToolRegistry::new(), &[], &["mcp__*".to_string()], sources);
    assert!(set.registry.has(TOOL_SEARCH_TOOL_NAME));
    assert!(set.namespaces.is_empty());
}

#[tokio::test]
async fn search_truncates_first_line_on_char_boundary_and_clamps_limit() {
    struct LongDescTool(String);
    #[async_trait::async_trait]
    impl Tool for LongDescTool {
        fn name(&self) -> &'static str {
            "mcp__mock__long_desc"
        }
        fn desc(&self) -> &str {
            &self.0
        }
        fn schema(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }
        fn exposure(&self) -> ToolExposure {
            ToolExposure::Deferred
        }
        async fn exec(&self, _a: Value, _c: ToolExecCtx<'_>) -> Result<ToolOutput> {
            Ok(ToolOutput::text("ok"))
        }
    }
    assert_eq!(
        ToolSearchTool::new(ToolExposurePolicy::new(Vec::new(), Vec::new())).schema()["properties"]
            ["limit"]["maximum"],
        json!(50)
    );

    // Long multibyte first line: 159 ASCII + '界' (char 160) + tail.
    let long_first = format!("{}界TRAILING_CHARS_THAT_MUST_BE_CUT", "a".repeat(159));
    let mut long_reg = ToolRegistry::new();
    long_reg.register(LongDescTool(format!("{long_first}\nsecond line")));
    let tool = ToolSearchTool::new(ToolExposurePolicy::new(Vec::new(), Vec::new()));
    let out = tool
        .exec(
            json!({"query": "mcp__mock__long_desc"}),
            ts_ctx(&long_reg, &[]),
        )
        .await
        .unwrap();
    let line = out.text_content().lines().nth(1).unwrap().to_string();
    let desc_part = line.strip_prefix("- mcp__mock__long_desc: ").unwrap();
    assert_eq!(desc_part.chars().count(), 160);
    assert!(!desc_part.contains("TRAILING"));

    // limit > 50 clamps to 50.
    let mut reg = ToolRegistry::new();
    for i in 0..60 {
        let name: &'static str = Box::leak(format!("mcp__mock__tool_{i:02}").into_boxed_str());
        reg.register(FakeMcpTool {
            name,
            desc: "common batch keyword",
            exposure: ToolExposure::Deferred,
        });
    }
    let tool = ToolSearchTool::new(ToolExposurePolicy::new(Vec::new(), Vec::new()));
    let out = tool
        .exec(
            json!({"query": "common batch keyword", "limit": 500}),
            ts_ctx(&reg, &[]),
        )
        .await
        .unwrap();
    let loaded = out
        .text_content()
        .lines()
        .filter(|l| l.starts_with("- "))
        .count();
    assert_eq!(loaded, 50, "limit must clamp to 50: {}", out.text_content());
}

#[test]
fn build_session_tools_blocklist_and_namespace_rules() {
    let base = || {
        let mut r = ToolRegistry::new();
        r.register(FakeMcpTool {
            name: "read",
            desc: "read file",
            exposure: ToolExposure::Direct,
        });
        r
    };
    let ns = vec![
        ToolNamespace {
            name: "mcp__z".into(),
            description: Some("z".into()),
        },
        ToolNamespace {
            name: "mcp__a".into(),
            description: Some("a".into()),
        },
    ];
    let cat = Arc::new(StaticCatalog {
        tools: vec![Arc::new(FakeMcpTool {
            name: "mcp__a__remote",
            desc: "remote deferred",
            exposure: ToolExposure::Deferred,
        })],
        deferred: true,
        namespaces: ns,
    });

    // Blocklisted tool_search + non-empty defer_tools: no tool_search, no namespaces.
    let set = build_session_tools(
        base(),
        &["search".to_string()],
        &["mcp__*".to_string()],
        vec![cat.clone()],
    );
    assert!(!set.registry.has(TOOL_SEARCH_TOOL_NAME));
    assert!(set.namespaces.is_empty());

    // Allowed tool_search: registered and static namespaces sorted by name.
    let set = build_session_tools(base(), &[], &[], vec![cat.clone()]);
    assert!(set.registry.has(TOOL_SEARCH_TOOL_NAME));
    let ns_names: Vec<&str> = set.namespaces.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(ns_names, vec!["mcp__a", "mcp__z"]);

    // Neither defer_tools nor deferred sources: defer_active false -> no namespaces, no tool_search.
    let inactive_cat = Arc::new(StaticCatalog {
        tools: Vec::new(),
        deferred: false,
        namespaces: vec![ToolNamespace {
            name: "mcp__unused".into(),
            description: None,
        }],
    });
    let set = build_session_tools(base(), &[], &[], vec![inactive_cat]);
    assert!(!set.registry.has(TOOL_SEARCH_TOOL_NAME));
    assert!(set.namespaces.is_empty());
}

#[test]
fn build_session_tools_main_and_btw_parity() {
    // Agent::new and start_btw both assemble via build_session_tools with the
    // same inputs; identical calls must yield identical declarations/policy.
    let build_one = || {
        let mut r = ToolRegistry::new();
        r.register(FakeMcpTool {
            name: "direct_a",
            desc: "direct",
            exposure: ToolExposure::Direct,
        });
        r.register(FakeMcpTool {
            name: "cfg_def",
            desc: "cfg deferred",
            exposure: ToolExposure::Direct,
        });
        let cat = Arc::new(StaticCatalog {
            tools: vec![Arc::new(FakeMcpTool {
                name: "mcp__mock__remote",
                desc: "remote deferred",
                exposure: ToolExposure::Deferred,
            })],
            deferred: true,
            namespaces: vec![ToolNamespace {
                name: "mcp__mock".into(),
                description: Some("mock".into()),
            }],
        });
        build_session_tools(
            r,
            &["blocked_tool".to_string()],
            &["cfg_def".to_string()],
            vec![cat],
        )
    };
    let s1 = build_one();
    let s2 = build_one();
    assert_eq!(
        s1.registry.has(TOOL_SEARCH_TOOL_NAME),
        s2.registry.has(TOOL_SEARCH_TOOL_NAME)
    );
    assert!(s1.registry.has(TOOL_SEARCH_TOOL_NAME));

    let mut tr = Message {
        role: Role::Tool,
        ..Default::default()
    };
    tr.metadata = Some(std::collections::HashMap::from([(
        TOOL_ADDITIONS_META_KEY.to_string(),
        "[\"cfg_def\",\"mcp__mock__remote\"]".to_string(),
    )]));
    let msgs = vec![Arc::new(Message::user("hi")), Arc::new(tr)];
    let d1 = s1
        .policy
        .declared_definitions_for_messages(&s1.registry, &msgs);
    let d2 = s2
        .policy
        .declared_definitions_for_messages(&s2.registry, &msgs);
    let names1: Vec<&str> = d1.iter().map(|d| d.name.as_str()).collect();
    let names2: Vec<&str> = d2.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names1, names2);
    assert_eq!(
        names1,
        vec!["cfg_def", "direct_a", "mcp__mock__remote", "tool_search"]
    );
    assert_eq!(s1.namespaces, s2.namespaces);

    // Gate agrees with declared definitions on the same fold.
    let gate1 = gate_declared_names(&s1.policy, &s1.registry, &msgs);
    assert_eq!(gate1, names1.iter().map(|s| (*s).to_string()).collect());
}

#[tokio::test]
async fn search_script_path_is_honest_and_meta_free() {
    let mut reg = ToolRegistry::new();
    reg.register(FakeMcpTool {
        name: "mcp__mock__echo_text",
        desc: "Echo text back to the caller\nsecond line",
        exposure: ToolExposure::Deferred,
    });
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let tool = ToolSearchTool::new(policy);

    let mut c = ts_ctx(&reg, &[]);
    c.for_script = true;
    let out = tool.exec(json!({"query": "echo"}), c).await.unwrap();
    assert!(out.success(), "{}", out.text_content());
    // 脚本路径：无激活承诺、无 _meta（嵌套调用每次独立上下文，激活本就不生效）
    assert_eq!(
        out.text_content(),
        "Top 1 match (call any of these directly by name in your script — no activation needed):\n- mcp__mock__echo_text: Echo text back to the caller"
    );
    assert!(out.metadata.is_none());
}
