use super::*;
use serde_json::json;

fn tool(name: &str) -> Arc<ToolDefinition> {
    Arc::new(ToolDefinition {
        name: name.to_string(),
        description: format!("desc {name}"),
        parameters: json!({"type": "object", "properties": {}}),
        estimated_tokens: 0,
    })
}

#[test]
fn deltas_by_index_maps_flush_positions() {
    let d1 = tool("d1");
    let d2 = tool("d2");
    let plan = ToolProjectionPlan {
        baseline: vec![tool("base")],
        deltas: vec![(2, vec![d1.clone()]), (5, vec![d2.clone()])],
        force_top_level: false,
    };
    let map = deltas_by_index(&plan);
    assert_eq!(map.len(), 2);
    assert_eq!(map[&2], &[d1][..]);
    assert_eq!(map[&5], &[d2][..]);
    assert!(deltas_by_index(&ToolProjectionPlan {
        baseline: vec![],
        deltas: vec![],
        force_top_level: false,
    })
    .is_empty());
}

#[test]
fn tool_search_call_id_is_deterministic_and_sorted() {
    let a = tool("alpha");
    let b = tool("beta");
    let names = sorted_tool_names(&[b.clone(), a.clone()]);
    assert_eq!(names, vec!["alpha", "beta"]);
    let id1 = tool_search_call_id(3, &names);
    let id2 = tool_search_call_id(3, &sorted_tool_names(&[a, b]));
    assert_eq!(id1, id2);
    assert!(id1.starts_with("yomi_tool_load_"));
    assert_eq!(id1.len(), "yomi_tool_load_".len() + 16);
    assert_ne!(id1, tool_search_call_id(4, &names));
    assert_ne!(
        id1,
        tool_search_call_id(3, &["alpha".to_string(), "gamma".to_string()])
    );
}
