use super::*;
use serde_json::json;

fn doc(name: &str, text: &str) -> SearchDocument {
    SearchDocument {
        name: name.to_string(),
        text: text.to_string(),
        namespace_text: None,
    }
}

#[test]
fn tokenize_camel_snake_stopwords_stem_and_cjk() {
    assert_eq!(tokenize("getIssues"), vec!["get", "issue"]);
    assert_eq!(
        tokenize("HTTPServerRequest"),
        vec!["http", "server", "request"]
    );
    assert_eq!(
        tokenize("mcp__github__search_issues"),
        vec!["mcp", "github", "search", "issue"]
    );
    assert_eq!(tokenize("a tool for the window"), vec!["tool", "window"]);
    assert_eq!(
        tokenize("searches boxes classes"),
        vec!["search", "box", "class"]
    );
    let cjk = tokenize("创建文件");
    assert!(cjk.contains(&"创建".to_string()) && cjk.contains(&"文件".to_string()));
    assert!(tokenize("!!!").is_empty());
}

#[test]
fn name_weight_coverage_and_exact_rules() {
    // Name match beats many description mentions.
    let docs = vec![
        doc("window", "window window window window"),
        doc("app_screenshot", "take screenshot of window"),
    ];
    assert_eq!(rank_documents("window", &docs, 8)[0], "window");

    // Coverage beats raw score: doc matching both terms beats doc repeating one.
    let docs = vec![
        doc("window", "window"),
        doc("capture_screen", "screenshot of a desktop window area"),
    ];
    assert_eq!(
        rank_documents("screenshot window", &docs, 8)[0],
        "capture_screen"
    );

    // Full local name bonus: peekaboo app over others matching both terms in text.
    let docs = vec![
        doc("mcp__other__tool", "peekaboo app launcher helper"),
        doc("mcp__peekaboo__app", "manage things"),
    ];
    assert_eq!(
        rank_documents("peekaboo app", &docs, 8)[0],
        "mcp__peekaboo__app"
    );

    // Exact name or suffix after __ ranks first before coverage.
    let docs = vec![
        doc("other", "thread read messages"),
        doc("mcp__app__thread_read", "read"),
    ];
    assert_eq!(
        rank_documents("thread_read", &docs, 8)[0],
        "mcp__app__thread_read"
    );
    assert_eq!(
        rank_documents("mcp__app__thread_read", &docs, 8)[0],
        "mcp__app__thread_read"
    );
}

#[test]
fn namespace_text_and_tiebreak_and_limit() {
    let mut a = doc("t_one", "alpha");
    a.namespace_text = Some("mcp__beta beta server".to_string());
    let mut b = doc("t_two", "alpha");
    b.namespace_text = Some("mcp__beta beta server".to_string());
    let docs = vec![b, a];
    // Identical scores keep document order (t_two first).
    assert_eq!(rank_documents("alpha", &docs, 8), vec!["t_two", "t_one"]);
    assert_eq!(rank_documents("beta", &docs, 1).len(), 1);
    assert!(rank_documents("nomatch", &docs, 8).is_empty());
    assert!(rank_documents("alpha", &docs, 0).is_empty());
}

#[test]
fn schema_text_follows_local_refs_and_avoids_cycles() {
    let schema = json!({
        "type": "object",
        "properties": {
            "filter": {"$ref": "#/$defs/Filter"},
            "node": {"properties": {"next": {"$ref": "#/$defs/Node"}}}
        },
        "$defs": {
            "Filter": {
                "description": "Filter issues by label",
                "properties": {"label_name": {"type": "string", "description": "issue label tag"}}
            },
            "Node": {
                "properties": {"child": {"$ref": "#/$defs/Node"}}
            }
        }
    });
    let text = tool_search_text("Search things", &schema);
    assert!(text.contains("label_name"), "{text}");
    assert!(text.contains("label"), "{text}");
    assert!(text.contains("tag"), "{text}");
    assert!(text.contains("child"), "{text}");
    let docs = vec![doc("search_issues", &text)];
    assert_eq!(rank_documents("label tag", &docs, 8), vec!["search_issues"]);
}

#[test]
fn schema_ref_chain_depth_is_capped() {
    let mut defs = serde_json::Map::new();
    for i in 0..5000 {
        if i + 1 < 5000 {
            defs.insert(
                format!("d{i}"),
                json!({
                    "description": format!("node_{i}_marker"),
                    "$ref": format!("#/$defs/d{}", i + 1),
                }),
            );
        } else {
            defs.insert(
                format!("d{i}"),
                json!({"description": format!("node_{i}_marker")}),
            );
        }
    }
    let schema = json!({
        "type": "object",
        "properties": {"root": {"$ref": "#/$defs/d0"}},
        "$defs": serde_json::Value::Object(defs),
    });
    // Runs on default test stack and must terminate quickly (depth capped at 64).
    let text = tool_search_text("chain", &schema);
    assert!(text.contains("node_0_marker"), "{text}");
    assert!(
        !text.contains("node_4999_marker"),
        "chain must stop at depth cap"
    );
}

#[test]
fn schema_deep_properties_nesting_is_capped() {
    let mut node = json!({"type": "string", "description": "deep_leaf_marker"});
    for i in (0..500).rev() {
        node = json!({
            "description": format!("level_{i}_marker"),
            "properties": {"child": node},
        });
    }
    let schema = json!({"type": "object", "properties": {"root": node}});
    let text = tool_search_text("deep", &schema);
    assert!(text.contains("level_0_marker"));
    assert!(!text.contains("deep_leaf_marker"));
}
