use super::*;
use serde_json::Value;

fn render(text: &str) -> Vec<Value> {
    let mut index = 0usize;
    render_with(&mut index, text)
}

fn render_with(index: &mut usize, text: &str) -> Vec<Value> {
    let mut elements = Vec::new();
    push_markdown(&mut elements, text, index);
    elements
}

#[test]
fn split_cuts_block_with_summary() {
    let segments =
        split("before\n<details>\n<summary>S</summary>\n\nbody line\n</details>\nafter\n");
    assert_eq!(segments.len(), 3);
    assert!(matches!(segments[0], Segment::Text(t) if t == "before\n"));
    match segments[1] {
        Segment::Details { summary, body } => {
            assert_eq!(summary, "S");
            assert_eq!(body.trim(), "body line");
        }
        Segment::Text(_) => panic!("expected details"),
    }
    assert!(matches!(segments[2], Segment::Text(t) if t == "after\n"));
}

#[test]
fn split_without_summary_keeps_body() {
    let segments = split("<details>\n只有正文\n</details>");
    let Some(Segment::Details { summary, body }) = segments
        .iter()
        .find(|s| matches!(s, Segment::Details { .. }))
    else {
        panic!("expected details");
    };
    assert_eq!(*summary, "");
    assert_eq!(body.trim(), "只有正文");
}

#[test]
fn unclosed_block_stays_text() {
    let segments = split("intro\n<details>\n<summary>S</summary>\nbody");
    assert!(segments.iter().all(|s| matches!(s, Segment::Text(_))));
}

#[test]
fn fenced_details_is_an_example() {
    let text = "```\n<details>\n<summary>S</summary>\nbody\n</details>\n```\n";
    let segments = split(text);
    assert_eq!(segments.len(), 1);
    assert!(matches!(segments[0], Segment::Text(t) if t == text));
}

#[test]
fn fence_inside_block_does_not_close_it() {
    let text = "<details>\n<summary>S</summary>\n```\n</details>\n```\nreal body\n</details>\n";
    let segments = split(text);
    let Some(Segment::Details { body, .. }) = segments
        .iter()
        .find(|s| matches!(s, Segment::Details { .. }))
    else {
        panic!("expected details");
    };
    assert!(body.contains("real body"), "body: {body}");
    assert!(body.contains("```"), "body: {body}");
}

#[test]
fn nested_blocks_render_nested_panels() {
    let text = "<details>\n<summary>outer</summary>\nouter body\n<details>\n<summary>inner</summary>\ninner body\n</details>\n</details>\n";
    let elements = render(text);
    assert_eq!(elements.len(), 1);
    let outer = &elements[0];
    assert_eq!(outer["tag"], "collapsible_panel");
    assert_eq!(outer["element_id"], "yomi_details_0");
    assert_eq!(outer["header"]["title"]["content"], "outer");
    let inner_els = outer["elements"].as_array().unwrap();
    let inner = inner_els
        .iter()
        .find(|e| e["tag"] == "collapsible_panel")
        .expect("nested panel");
    assert_eq!(inner["element_id"], "yomi_details_1");
    assert_eq!(inner["header"]["title"]["content"], "inner");
    // The outer body's plain run stays a sibling markdown element.
    assert!(inner_els
        .iter()
        .any(|e| e["tag"] == "markdown" && e["content"] == "outer body"));
}

#[test]
fn panel_is_collapsed_with_default_summary() {
    let elements = render("<details>\nbody\n</details>");
    let panel = &elements[0];
    assert_eq!(panel["expanded"], false);
    assert_eq!(panel["header"]["title"]["content"], DEFAULT_SUMMARY);
    // Disclosure affordance: chevron before the title, rotating on expand.
    assert_eq!(panel["header"]["icon"]["token"], CHEVRON_ICON);
    assert_eq!(panel["header"]["icon_position"], "left");
    assert_eq!(panel["header"]["icon_expanded_angle"], 90);
    assert_eq!(panel["elements"][0]["tag"], "markdown");
    assert_eq!(panel["elements"][0]["content"], "body");
}

#[test]
fn empty_body_leaves_no_panel() {
    let elements = render("a\n<details>\n<summary>empty</summary>\n</details>\nb");
    assert!(
        elements.iter().all(|e| e["tag"] == "markdown"),
        "{elements:?}"
    );
    assert_eq!(elements.len(), 2);
}

#[test]
fn surrounding_text_survives_in_order() {
    let elements = render("head\n<details>\n<summary>S</summary>\nbody\n</details>\ntail");
    let tags: Vec<&str> = elements
        .iter()
        .map(|e| e["tag"].as_str().unwrap())
        .collect();
    assert_eq!(tags, ["markdown", "collapsible_panel", "markdown"]);
    assert_eq!(elements[0]["content"], "head");
    assert_eq!(elements[2]["content"], "tail");
}

/// `~~~` fences are examples too (same fence rules as `balance_fences`):
/// a `</details>` inside one must not close the block early.
#[test]
fn tilde_fence_is_an_example() {
    let text = "~~~\n<details>\n<summary>S</summary>\nbody\n</details>\n~~~\n";
    let segments = split(text);
    assert_eq!(segments.len(), 1, "{segments:?}");
    assert!(matches!(segments[0], Segment::Text(t) if t == text));

    let text = "<details>\n<summary>S</summary>\n~~~\n</details>\n~~~\nreal body\n</details>\n";
    let segments = split(text);
    let Some(Segment::Details { body, .. }) = segments
        .iter()
        .find(|s| matches!(s, Segment::Details { .. }))
    else {
        panic!("expected details");
    };
    assert!(body.contains("real body"), "body: {body}");
}

/// CRLF text: the fence state machine sees `\r`-terminated lines from
/// `split_inclusive`, so a fence must still close and later blocks still
/// fold (the outer fence state must not stick open).
#[test]
fn crlf_fence_still_closes() {
    let text = "```\r\n<details>\r\n示例\r\n</details>\r\n```\r\n<details>\r\n<summary>S</summary>\r\n正文\r\n</details>\r\n";
    let segments = split(text);
    let Some(Segment::Details { body, .. }) = segments
        .iter()
        .find(|s| matches!(s, Segment::Details { .. }))
    else {
        panic!("expected details after the fenced example: {segments:?}");
    };
    assert_eq!(body.trim(), "正文");
}
