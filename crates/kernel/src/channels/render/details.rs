//! `<details>/<summary>` folding blocks → card `collapsible_panel` elements.
//!
//! Feishu card markdown renders raw HTML as literal text, so a model-written
//! `<details>` block has to leave the markdown element before send: the block
//! is cut out (outside fenced code — an example stays literal) and rendered
//! as a collapsed `collapsible_panel` whose header title is the summary, so
//! the human gets the same one-click fold the GUI shows. Parsing rules mirror
//! the GUI's `markdown-details.ts`: line-anchored `<details>` (indentation
//! allowed), one optional single-line `<summary>`, the first balanced
//! `</details>` closes the block; an unclosed block stays text — the natural
//! state of a stream that has not reached the close line yet.
//!
//! Details panels carry `element_id` `yomi_details_<n>` (verified on the real
//! platform: accepted on `collapsible_panel`, and the get-message echo keeps
//! it). Ids must be unique within the card, so the counter is threaded from
//! the card builder through every block. The read path
//! (`extract_card_text`) folds exactly these panels back into the neutral
//! `<details>` markdown, while the run-trace panels (no such id) stay
//! stripped — their narrative is human-only.

use crate::utils::markdown::FenceTracker;
use serde_json::{json, Value};

/// `element_id` prefix identifying a details panel on the read path. Stable
/// wire-ish contract: cards already delivered keep it, so don't rename.
pub(crate) const ELEMENT_ID_PREFIX: &str = "yomi_details_";

/// Panel header title when the block has no summary.
const DEFAULT_SUMMARY: &str = "详情";

/// Disclosure chevron on the panel header (Feishu standard icon set): points
/// right while collapsed, rotates 90° down when expanded
/// (`icon_expanded_angle`).
const CHEVRON_ICON: &str = "right-small-ccm_outlined";

#[derive(Debug)]
enum Segment<'a> {
    Text(&'a str),
    Details { summary: &'a str, body: &'a str },
}

/// Push `text` as card elements in order. Plain runs go through `push_text` —
/// the caller owns how a text run renders (bare markdown, or split again at
/// attachment tokens so inline images keep their anchor). Details blocks
/// become collapsed panels whose bodies recurse through this same path, so
/// nested blocks nest and a body's images stay inside their panel.
///
/// `index` is the card-wide details counter: every panel takes the next id,
/// so callers sharing one card must share one counter.
pub(crate) fn push_blocks(
    elements: &mut Vec<Value>,
    text: &str,
    index: &mut usize,
    push_text: &mut dyn FnMut(&mut Vec<Value>, &str),
) {
    for segment in split(text) {
        match segment {
            Segment::Text(text) => push_text(elements, text),
            Segment::Details { summary, body } => {
                let body = body.trim();
                // Id assigned before recursing so numbering follows
                // outermost-first (rolled back when the block folds to
                // nothing: no body, no panel, no gap in the ids).
                let element_id = format!("{ELEMENT_ID_PREFIX}{index}");
                *index += 1;
                let mut inner = Vec::new();
                if !body.is_empty() {
                    push_blocks(&mut inner, body, index, push_text);
                }
                if inner.is_empty() {
                    *index -= 1;
                    continue;
                }
                let title = match summary.trim() {
                    "" => DEFAULT_SUMMARY,
                    summary => summary,
                };
                elements.push(json!({
                    "tag": "collapsible_panel",
                    "element_id": element_id,
                    "expanded": false,
                    "header": {
                        // notation 小字标题：摘要行是折起来时的唯一线索，
                        // 与 trace 面板的标题同一档（body 保持正文字号）。
                        "title": { "tag": "markdown", "text_size": "notation", "content": title },
                        // 标题前一枚箭头是「这里能点」的唯一提示（面板原生
                        // 不带手柄）；展开时转 90° 指向下方，与 GUI 的
                        // chevron 同一语义。
                        "icon": { "tag": "standard_icon", "token": CHEVRON_ICON },
                        "icon_position": "left",
                        "icon_expanded_angle": 90,
                        "vertical_align": "center",
                        "padding": "4px 0px 4px 8px",
                    },
                    "vertical_spacing": "4px",
                    "padding": "0px 0px 0px 8px",
                    "elements": inner,
                }));
            }
        }
    }
}

/// [`push_blocks`] for callers whose text runs are bare markdown (no
/// attachment tokens to anchor).
pub(crate) fn push_markdown(elements: &mut Vec<Value>, text: &str, index: &mut usize) {
    push_blocks(elements, text, index, &mut |elements, text| {
        let text = text.trim();
        if !text.is_empty() {
            elements.push(json!({ "tag": "markdown", "content": text }));
        }
    });
}

/// Line spans of `text` (byte ranges, newline included).
fn line_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut pos = 0usize;
    for line in text.split_inclusive('\n') {
        spans.push((pos, pos + line.len()));
        pos += line.len();
    }
    if spans.is_empty() {
        spans.push((0, 0));
    }
    spans
}

fn is_open(line: &str) -> bool {
    line.trim() == "<details>"
}

fn is_close(line: &str) -> bool {
    line.trim() == "</details>"
}

fn summary_of(line: &str) -> Option<&str> {
    let line = line.trim();
    line.strip_prefix("<summary>")?
        .strip_suffix("</summary>")
        .map(str::trim)
}

fn split(text: &str) -> Vec<Segment<'_>> {
    let spans = line_spans(text);
    let line_of = |i: usize| &text[spans[i].0..spans[i].1];

    let mut out = Vec::new();
    let mut fence = FenceTracker::new();
    // Start of the pending plain-text run (a slice boundary of `text`).
    let mut run_start = 0usize;
    let mut i = 0usize;
    while i < spans.len() {
        fence.feed(line_of(i));
        if fence.is_open() || !is_open(line_of(i)) {
            i += 1;
            continue;
        }
        // Balanced scan to the matching close line: nested `<details>` count;
        // fenced lines inside the block are examples (they neither open nor
        // close it). The block starts outside every fence, so the outer
        // tracker stays closed past its close line — no carry-over.
        let mut inner = fence;
        let mut depth = 1usize;
        let mut close = None;
        for j in (i + 1)..spans.len() {
            let line = line_of(j);
            inner.feed(line);
            if inner.is_open() {
                continue;
            }
            if is_open(line) {
                depth += 1;
            } else if is_close(line) {
                depth -= 1;
                if depth == 0 {
                    close = Some(j);
                    break;
                }
            }
        }
        let Some(close) = close else {
            // Unclosed (streaming cut, or a stray opener): stays text.
            i += 1;
            continue;
        };
        let (summary, body_start) = match summary_of(line_of(i + 1)) {
            Some(summary) => (summary, i + 2),
            None => ("", i + 1),
        };
        out.push(Segment::Text(&text[run_start..spans[i].0]));
        out.push(Segment::Details {
            summary,
            body: &text[spans[body_start].0..spans[close].0],
        });
        i = close + 1;
        run_start = spans[close].1;
    }
    out.push(Segment::Text(&text[run_start..]));
    out
}

#[cfg(test)]
#[path = "details_test.rs"]
mod tests;
