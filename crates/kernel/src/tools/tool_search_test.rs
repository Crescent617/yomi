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
}

impl ToolCatalog for StaticCatalog {
    fn catalog_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }
    fn has_deferred_tools(&self) -> bool {
        true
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
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let tool = ToolSearchTool::new(policy, reg_tools, Vec::new());

    assert_eq!(tool.exposure(), ToolExposure::Direct);
    assert_eq!(tool.level(), Some(Level::Safe));

    let out = tool.exec(json!({"query": "echo"}), ctx()).await.unwrap();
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
    let out_direct = tool.exec(json!({"query": "read"}), ctx()).await.unwrap();
    assert_eq!(out_direct.text_content(), "No matching tools found.");
    let out_hidden = tool.exec(json!({"query": "hidden"}), ctx()).await.unwrap();
    assert_eq!(out_hidden.text_content(), "No matching tools found.");
}

#[tokio::test]
async fn search_uses_live_catalog_and_validates_input() {
    let live: Vec<Arc<dyn Tool>> = vec![Arc::new(FakeMcpTool {
        name: "mcp__mock__later_tool",
        desc: "Late arriving remote tool",
        exposure: ToolExposure::Deferred,
    })];
    let catalog = Arc::new(StaticCatalog { tools: live });
    let policy = ToolExposurePolicy::new(Vec::new(), Vec::new());
    let tool = ToolSearchTool::new(policy, Vec::new(), vec![catalog]);

    let out = tool.exec(json!({"query": "remote"}), ctx()).await.unwrap();
    assert!(out.success());
    assert!(out.text_content().contains("mcp__mock__later_tool"));

    for bad in [
        json!({"query": "  "}),
        json!({"query": "remote", "limit": 0}),
        json!({"query": "remote", "limit": -1}),
    ] {
        let res = tool.exec(bad, ctx()).await.unwrap();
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
