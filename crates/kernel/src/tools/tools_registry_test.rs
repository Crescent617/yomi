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

#[test]
fn register_arc_if_absent_and_sync_preserve_existing() {
    let mut reg = ToolRegistry::new();
    reg.register(NamedTool("alpha"));
    assert!(!reg.register_arc_if_absent(Arc::new(NamedTool("alpha"))));
    assert!(reg.register_arc_if_absent(Arc::new(NamedTool("beta"))));
    reg.sync_catalog_add_only(
        vec![
            Arc::new(NamedTool("gamma")),
            Arc::new(NamedTool("blocked_tool")),
        ],
        &["^blocked_".to_string()],
    );
    let names: Vec<String> = reg.definitions().iter().map(|d| d.name.clone()).collect();
    assert_eq!(names, vec!["alpha", "beta", "gamma"]);
}
