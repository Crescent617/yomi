use super::*;
use serde_json::json;

struct NamedTool(&'static str);

#[async_trait::async_trait]
impl Tool for NamedTool {
    async fn exec(
        &self,
        _args: serde_json::Value,
        _ctx: crate::tools::ToolExecCtx<'_>,
    ) -> crate::types::Result<crate::types::ToolOutput> {
        Ok(crate::types::ToolOutput::text("ok"))
    }
    fn name(&self) -> &str {
        self.0
    }
    fn desc(&self) -> &str {
        "stub"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
}

struct DescTool(&'static str, String);

#[async_trait::async_trait]
impl Tool for DescTool {
    async fn exec(
        &self,
        _args: serde_json::Value,
        _ctx: crate::tools::ToolExecCtx<'_>,
    ) -> crate::types::Result<crate::types::ToolOutput> {
        Ok(crate::types::ToolOutput::text("ok"))
    }
    fn name(&self) -> &str {
        self.0
    }
    fn desc(&self) -> &str {
        &self.1
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
}

#[tokio::test]
async fn run_code_registration_is_gated_by_tool_flags() {
    // code mode 是显式信任开关：flags.run_code 关即不注册，shell 不受影响。
    let shared = Arc::new(crate::agent::AgentShared::new(
        Default::default(),
        String::new(),
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    ));
    let session_id = "sess_run_code_gate";
    let mk = |flags: ToolFlags| {
        let event_bus = Arc::new(crate::comms::EventBus::new());
        let cfg = ToolRegistryConfig {
            shared: &shared,
            event_bus: &event_bus.handle(crate::types::SessionId::from(session_id.to_string())),
            session_id,
            input_bus: None,
            mailbox: None,
            tool_blocklist: Vec::new(),
            flags,
        };
        ToolRegistry::new().with_standard_tools(&cfg)
    };

    let off = mk(ToolFlags::new(false));
    assert!(!off.has(crate::tools::RUN_CODE_TOOL_NAME));
    assert!(off.has(crate::tools::SHELL_TOOL_NAME));

    let on = mk(ToolFlags::new(false).with_run_code(true));
    assert!(on.has(crate::tools::RUN_CODE_TOOL_NAME));
    assert!(on.has(crate::tools::SHELL_TOOL_NAME));
}

#[test]
fn register_arc_if_absent_and_sync_preserve_existing() {
    let mut reg = ToolRegistry::new();
    reg.register(NamedTool("alpha"));
    assert!(!reg.register_arc_if_absent(Arc::new(NamedTool("alpha"))));
    assert!(reg.register_arc_if_absent(Arc::new(NamedTool("beta"))));
    reg.sync_catalog_add_only(
        vec![
            Arc::new(DescTool("alpha", "replacement desc".to_string())),
            Arc::new(NamedTool("gamma")),
            Arc::new(NamedTool("blocked_tool")),
        ],
        |name| name.starts_with("blocked_"),
    );
    let defs = reg.definitions_matching(|_| true);
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta", "gamma"]);
    assert_eq!(defs[0].description, "stub");
    assert!(reg.list().windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn definitions_matching_filters_and_cached_def_refreshes_on_overwrite() {
    let mut reg = ToolRegistry::new();
    reg.register(DescTool("zeta", "z desc".to_string()));
    reg.register(DescTool("alpha", "first description".to_string()));
    reg.register(DescTool("beta", "b desc".to_string()));

    let filtered = reg.definitions_matching(|t| t.name() != "beta");
    let names: Vec<&str> = filtered.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "zeta"]);
    assert!(reg.any_tool(|t| t.name() == "alpha"));
    assert!(!reg.any_tool(|t| t.name() == "gamma"));

    let before = reg.definitions_matching(|t| t.name() == "alpha")[0].clone();
    let longer_desc = format!("updated alpha description {}", "detail ".repeat(80));
    reg.register(DescTool("alpha", longer_desc.clone()));
    let after = reg.definitions_matching(|t| t.name() == "alpha")[0].clone();
    assert_eq!(after.description, longer_desc);
    assert_ne!(after.estimated_tokens, before.estimated_tokens);

    // Add-only paths must not overwrite cached definition either.
    assert!(!reg.register_arc_if_absent(Arc::new(DescTool("alpha", "ignored".to_string()))));
    reg.sync_catalog_add_only(
        vec![Arc::new(DescTool("alpha", "ignored sync".to_string()))],
        |_| false,
    );
    assert_eq!(
        reg.definitions_matching(|t| t.name() == "alpha")[0].description,
        longer_desc
    );

    assert!(reg.remove("alpha").is_some());
    assert!(reg.remove("alpha").is_none());
    assert!(!reg.any_tool(|t| t.name() == "alpha"));
    let names: Vec<String> = reg
        .definitions_matching(|_| true)
        .into_iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(names, vec!["beta", "zeta"]);
}
