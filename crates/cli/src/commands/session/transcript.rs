//! Shared loading, `seq` coordinates, truncation and budget rendering for session read commands.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use kernel::types::{ContentBlock, Role, SessionMessage, ToolCall};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_BYTES: usize = 12_000;
pub const DEFAULT_ITEM_BYTES: usize = 2_000;
pub const LIST_SEARCH_BUDGET: usize = 14_000;
const MATCH_FIELD_LIMIT: usize = 64 * 1024;
const META_VALUE_CAP: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MsgKind {
    User,
    Steer,
    Interrupted,
    Assistant,
    Tool,
}

impl MsgKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Steer => "steer",
            Self::Interrupted => "interrupted",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutFormat {
    Text,
    Json,
    Jsonl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSpec {
    Tail(usize),
    Range { from: usize, to: Option<usize> },
    Around { seq: usize, context: usize },
}

#[derive(Debug, Clone)]
pub struct CatOptions {
    pub window: WindowSpec,
    pub roles: Vec<MsgKind>,
    pub tools: bool,
    pub verbose: bool,
    pub grep: Option<String>,
    pub max_bytes: usize,
    pub item_bytes: usize,
    pub format: OutFormat,
}

impl Default for CatOptions {
    fn default() -> Self {
        Self {
            window: WindowSpec::Tail(30),
            roles: Vec::new(),
            tools: false,
            verbose: false,
            grep: None,
            max_bytes: DEFAULT_MAX_BYTES,
            item_bytes: DEFAULT_ITEM_BYTES,
            format: OutFormat::Text,
        }
    }
}

impl CatOptions {
    pub fn includes_kind(&self, kind: MsgKind) -> bool {
        if !self.roles.is_empty() {
            return self.roles.contains(&kind);
        }
        kind != MsgKind::Tool || self.tools
    }

    pub fn include_tools_fields(&self) -> bool {
        self.includes_kind(MsgKind::Tool)
    }
}

#[derive(Debug, Clone)]
pub struct PendingCall {
    pub call_id: String,
    pub name: String,
    pub args: String,
    pub meta: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub seq: usize,
    pub kind: MsgKind,
    pub ts: DateTime<Utc>,
    pub text: String,
    pub thinking: String,
    pub tool_name: String,
    pub tool_args: String,
    pub tool_result: String,
    pub tool_call_id: String,
    pub is_error: bool,
    pub pending: Vec<PendingCall>,
}

impl Item {
    pub fn first_match_field<'a>(
        &'a self,
        needle_lower: &str,
        include_thinking: bool,
        include_tools: bool,
    ) -> Option<&'a str> {
        if needle_lower.is_empty() {
            return None;
        }
        let mut fields: Vec<&str> = Vec::with_capacity(6 + self.pending.len() * 2);
        if !self.text.is_empty() {
            fields.push(&self.text);
        }
        if include_thinking && !self.thinking.is_empty() {
            fields.push(&self.thinking);
        }
        if include_tools && self.kind == MsgKind::Tool {
            for s in [&self.tool_name, &self.tool_args, &self.tool_result] {
                if !s.is_empty() {
                    fields.push(s.as_str());
                }
            }
        }
        if include_tools {
            for p in &self.pending {
                if !p.name.is_empty() {
                    fields.push(p.name.as_str());
                }
                if !p.args.is_empty() {
                    fields.push(p.args.as_str());
                }
                if let Some(v) = p.meta.get("subagent_session_id") {
                    if !v.is_empty() {
                        fields.push(v.as_str());
                    }
                }
            }
        }
        fields
            .into_iter()
            .find(|f| find_ci_span(f, needle_lower).is_some())
    }
}

#[derive(Debug, Clone)]
pub struct Transcript {
    pub items: Vec<Item>,
    pub total: usize,
    pub unparsed_count: usize,
    pub jsonl_bytes: u64,
}

pub fn transcript_path(data_dir: &Path, session_id: &str) -> PathBuf {
    kernel::storage::JsonlMessageStore::new(data_dir.join("sessions"), data_dir)
        .file_path(session_id)
}

pub fn load(data_dir: &Path, session_id: &str) -> Result<Transcript> {
    let path = transcript_path(data_dir, session_id);
    if !path.exists() {
        return Ok(Transcript {
            items: Vec::new(),
            total: 0,
            unparsed_count: 0,
            jsonl_bytes: 0,
        });
    }
    let raw = std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok(parse_bytes(&raw, data_dir))
}

pub(crate) fn parse_bytes(raw: &[u8], data_dir: &Path) -> Transcript {
    let jsonl_bytes = raw.len() as u64;
    let mut raw_msgs = Vec::new();
    let mut unparsed_count = 0usize;
    for line in raw.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<kernel::types::Message>(line) {
            Ok(m) => raw_msgs.push(m),
            Err(_) => unparsed_count += 1,
        }
    }

    // Only Role::Tool counts as answered; Internal metadata placeholders do not.
    let answered_ids: HashSet<String> = raw_msgs
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    let mut tool_error_by_call: HashMap<String, bool> = HashMap::new();
    let mut meta_by_call: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut assistant_tool_calls: Vec<Vec<ToolCall>> = Vec::new();
    for m in &raw_msgs {
        match m.role {
            Role::Tool => {
                if let Some(tid) = &m.tool_call_id {
                    tool_error_by_call
                        .entry(tid.clone())
                        .or_insert(m.is_tool_error());
                    if let Some(meta) = &m.metadata {
                        let entry = meta_by_call.entry(tid.clone()).or_default();
                        for (k, v) in meta {
                            entry.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            Role::Internal => {
                if let (Some(tid), Some(meta)) = (&m.tool_call_id, &m.metadata) {
                    let entry = meta_by_call.entry(tid.clone()).or_default();
                    for (k, v) in meta {
                        entry.insert(k.clone(), v.clone());
                    }
                }
            }
            Role::Assistant => {
                assistant_tool_calls.push(m.tool_calls.clone().unwrap_or_default());
            }
            Role::User | Role::System => {}
        }
    }

    let converted = SessionMessage::from_storage(raw_msgs);
    let mut items = Vec::with_capacity(converted.len());
    let mut a_idx = 0usize;
    for sm in converted {
        let seq = items.len() + 1;
        match sm {
            SessionMessage::User(m) => items.push(text_item(
                seq,
                MsgKind::User,
                m.created_at,
                &m.content,
                data_dir,
            )),
            SessionMessage::Steer(m) => items.push(text_item(
                seq,
                MsgKind::Steer,
                m.created_at,
                &m.content,
                data_dir,
            )),
            SessionMessage::Interrupted(m) => items.push(text_item(
                seq,
                MsgKind::Interrupted,
                m.created_at,
                &m.content,
                data_dir,
            )),
            SessionMessage::Assistant(am) => {
                let text = render_blocks_text(&am.content, data_dir);
                let thinking = am.thinking_content().unwrap_or_default();
                let ts = am.created_at;
                let calls = assistant_tool_calls.get(a_idx).cloned().unwrap_or_default();
                a_idx += 1;
                let pending = calls
                    .into_iter()
                    .filter(|c| !answered_ids.contains(&c.id))
                    .map(|c| PendingCall {
                        args: serde_json::to_string(&c.arguments).unwrap_or_default(),
                        meta: meta_by_call.get(&c.id).cloned().unwrap_or_default(),
                        call_id: c.id,
                        name: c.name,
                    })
                    .collect();
                items.push(Item {
                    seq,
                    kind: MsgKind::Assistant,
                    ts,
                    text,
                    thinking,
                    tool_name: String::new(),
                    tool_args: String::new(),
                    tool_result: String::new(),
                    tool_call_id: String::new(),
                    is_error: false,
                    pending,
                });
            }
            SessionMessage::Tool(tm) => {
                let is_error = tool_error_by_call
                    .get(&tm.tool_call_id)
                    .copied()
                    .unwrap_or(false);
                items.push(Item {
                    seq,
                    kind: MsgKind::Tool,
                    ts: tm.created_at,
                    text: String::new(),
                    thinking: String::new(),
                    tool_name: tm.name,
                    tool_args: tm.args,
                    tool_result: render_blocks_text(&tm.result, data_dir),
                    tool_call_id: tm.tool_call_id,
                    is_error,
                    pending: Vec::new(),
                });
            }
        }
    }
    let total = items.len();
    Transcript {
        items,
        total,
        unparsed_count,
        jsonl_bytes,
    }
}

fn text_item(
    seq: usize,
    kind: MsgKind,
    ts: DateTime<Utc>,
    content: &[ContentBlock],
    data_dir: &Path,
) -> Item {
    Item {
        seq,
        kind,
        ts,
        text: render_blocks_text(content, data_dir),
        thinking: String::new(),
        tool_name: String::new(),
        tool_args: String::new(),
        tool_result: String::new(),
        tool_call_id: String::new(),
        is_error: false,
        pending: Vec::new(),
    }
}

fn render_blocks_text(blocks: &[ContentBlock], data_dir: &Path) -> String {
    let mut out = String::new();
    for b in blocks {
        let piece = match b {
            ContentBlock::Text { text } => text.clone(),
            ContentBlock::ImageUrl { image_url } => {
                format!("[image: {}]", image_display(&image_url.url, data_dir))
            }
            _ => String::new(),
        };
        if piece.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&piece);
    }
    out
}

fn image_display(url: &str, data_dir: &Path) -> String {
    if let Some(path) = kernel::utils::asset::asset_path(url, data_dir) {
        return path.display().to_string();
    }
    if url.starts_with("data:") {
        return "(inline base64 image)".to_string();
    }
    url.to_string()
}

fn floor_boundary(s: &str, target: usize) -> usize {
    kernel::utils::strs::floor_char_boundary(s, target.min(s.len()))
}

fn ceil_boundary(s: &str, target: usize) -> usize {
    let mut idx = target.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

pub(crate) fn find_ci_span(s: &str, needle_lower: &str) -> Option<(usize, usize)> {
    if needle_lower.is_empty() {
        return None;
    }
    let prefix = &s[..floor_boundary(s, MATCH_FIELD_LIMIT)];
    if prefix.is_ascii() && needle_lower.is_ascii() {
        let nb = needle_lower.as_bytes();
        if nb.len() > prefix.len() {
            return None;
        }
        return prefix
            .as_bytes()
            .windows(nb.len())
            .position(|w| w.eq_ignore_ascii_case(nb))
            .map(|p| (p, p + nb.len()));
    }
    let mut lower = String::with_capacity(prefix.len());
    let mut lower_starts: Vec<usize> = Vec::with_capacity(prefix.len() / 2 + 2);
    let mut src_pos: Vec<usize> = Vec::with_capacity(prefix.len() / 2 + 2);
    for (byte_i, ch) in prefix.char_indices() {
        lower_starts.push(lower.len());
        src_pos.push(byte_i);
        lower.extend(ch.to_lowercase());
    }
    lower_starts.push(lower.len());
    src_pos.push(prefix.len());

    let mut search_from = 0usize;
    while search_from < lower.len() {
        let rel = lower[search_from..].find(needle_lower)?;
        let bpos = search_from + rel;
        let bend = bpos + needle_lower.len();
        let ci = lower_starts
            .partition_point(|&p| p <= bpos)
            .saturating_sub(1);
        let ce = lower_starts.partition_point(|&p| p < bend);
        if lower_starts.get(ci) == Some(&bpos) && lower_starts.get(ce) == Some(&bend) && ci < ce {
            return Some((src_pos[ci], src_pos[ce]));
        }
        search_from = ceil_boundary(&lower, bpos + 1);
    }
    None
}

/// Context-free per-character lowercase (matches how `find_ci_span` folds source text).
pub(crate) fn fold_lower(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).collect()
}

pub(crate) fn snippet_around(s: &str, span: (usize, usize), ctx_chars: usize) -> String {
    let mut pos: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
    pos.push(s.len());
    let last = pos.len().saturating_sub(1);
    let si = pos.partition_point(|&p| p < span.0).min(last);
    let ei = pos.partition_point(|&p| p < span.1).min(last).max(si);
    let lo = si.saturating_sub(ctx_chars);
    let hi = ei.saturating_add(ctx_chars).min(last).max(lo);
    let mut out = String::new();
    if lo > 0 {
        out.push('…');
    }
    out.push_str(&s[pos[lo]..pos[hi]]);
    if hi < last {
        out.push('…');
    }
    out
}

pub(crate) fn snippet_for_field(
    field: &str,
    needle_lower: &str,
    ctx_chars: usize,
) -> Option<String> {
    let flat = field.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(span) = find_ci_span(&flat, needle_lower) {
        return Some(snippet_around(&flat, span, ctx_chars));
    }
    // Needle with runs of whitespace matches raw text but not flattened text.
    let raw_span = find_ci_span(field, needle_lower)?;
    Some(snippet_around(field, raw_span, ctx_chars))
}

fn window_around(s: &str, ms: usize, me: usize, cb: usize) -> (usize, usize) {
    let mlen = me - ms;
    let kb = floor_boundary(&s[ms..], cb.min(mlen));
    let kept_end = ms + kb;
    let room = cb - kb;
    let bw = room * 30 / 100;
    let aw = room - bw;
    let ws = ceil_boundary(s, ms.saturating_sub(bw)).min(ms);
    let we = floor_boundary(s, (kept_end + aw).min(s.len())).max(kept_end);
    (ws, we)
}

pub(crate) fn truncate_field(s: &str, cap: usize, needle_lower: Option<&str>) -> (String, bool) {
    if s.len() <= cap {
        return (s.to_string(), false);
    }
    if cap == 0 {
        return (String::new(), true);
    }
    let max_marker = format!("...[+{}B]...", s.len()).len();

    if let Some(nl) = needle_lower.filter(|n| !n.is_empty()) {
        if let Some((ms, me)) = find_ci_span(s, nl) {
            let mlen = me - ms;
            if cap < mlen {
                let keep = floor_boundary(&s[ms..], cap);
                return (s[ms..ms + keep].to_string(), true);
            }
            if cap > 2 * max_marker && cap - 2 * max_marker >= mlen {
                let (ws, we) = window_around(s, ms, me, cap - 2 * max_marker);
                let pre = if ws > 0 {
                    format!("...[+{ws}B]...")
                } else {
                    String::new()
                };
                let post = if we < s.len() {
                    format!("...[+{}B]...", s.len() - we)
                } else {
                    String::new()
                };
                let out = format!("{pre}{}{post}", &s[ws..we]);
                debug_assert!(out.len() <= cap);
                return (out, true);
            }
            let (ws, we) = window_around(s, ms, me, cap);
            return (s[ws..we].to_string(), true);
        }
    }

    if cap <= max_marker {
        return (s[..floor_boundary(s, cap)].to_string(), true);
    }
    let cb = cap - max_marker;
    let hb = cb * 60 / 100;
    let tb = cb - hb;
    let head_end = floor_boundary(s, hb);
    let mut tail_start = s.len();
    for (i, _) in s.char_indices().rev() {
        if s.len() - i <= tb {
            tail_start = i;
        } else {
            break;
        }
    }
    if tail_start <= head_end {
        return (s[..floor_boundary(s, cap)].to_string(), true);
    }
    let omitted = tail_start - head_end;
    let marker = format!("...[+{omitted}B]...");
    let out = format!("{}{}{}", &s[..head_end], marker, &s[tail_start..]);
    debug_assert!(out.len() <= cap);
    (out, true)
}

pub fn window_bounds(spec: WindowSpec, total: usize) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    match spec {
        WindowSpec::Tail(n) => {
            let lo = total.saturating_sub(n).saturating_add(1).max(1);
            Some((lo, total))
        }
        WindowSpec::Range { from, to } => {
            let hi = to.unwrap_or(total).min(total);
            if from > hi || from > total {
                None
            } else {
                Some((from, hi))
            }
        }
        WindowSpec::Around { seq, context } => {
            if seq > total {
                return None;
            }
            let lo = seq.saturating_sub(context).max(1);
            let hi = seq.saturating_add(context).min(total);
            Some((lo, hi))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FieldCaps {
    text: usize,
    args: usize,
    thinking: usize,
    pending_max: usize,
}

impl FieldCaps {
    fn for_item(item: &Item, item_bytes: usize) -> Self {
        if item_bytes > 0 {
            Self {
                text: item_bytes,
                args: item_bytes.min(500),
                thinking: (item_bytes / 2).min(800),
                pending_max: item.pending.len(),
            }
        } else {
            let max_p_args = item.pending.iter().map(|p| p.args.len()).max().unwrap_or(0);
            Self {
                text: item.text.len().max(item.tool_result.len()).max(1),
                args: item.tool_args.len().max(max_p_args).max(1),
                thinking: item.thinking.len().max(1),
                pending_max: item.pending.len(),
            }
        }
    }

    fn scale(&self, num: usize) -> Self {
        let s = |v: usize| (v as u128 * num as u128 / 1024) as usize;
        Self {
            text: s(self.text),
            args: s(self.args),
            thinking: s(self.thinking),
            pending_max: s(self.pending_max),
        }
    }
}

#[derive(Clone)]
struct PreparedOut {
    text_block: String,
    json_str: String,
    jsonl_line: String,
    content_len: usize,
}

fn pending_matches(p: &PendingCall, nl: &str) -> bool {
    (!p.name.is_empty() && find_ci_span(&p.name, nl).is_some())
        || (!p.args.is_empty() && find_ci_span(&p.args, nl).is_some())
        || p.meta
            .get("subagent_session_id")
            .is_some_and(|v| find_ci_span(v, nl).is_some())
}

fn prepare_out(
    item: &Item,
    caps: FieldCaps,
    opts: &CatOptions,
    grep_lower: Option<&str>,
) -> PreparedOut {
    let mut truncated: Vec<&str> = Vec::new();

    let (text_out, tr_text) = if item.kind == MsgKind::Tool {
        (String::new(), false)
    } else {
        truncate_field(&item.text, caps.text, grep_lower)
    };
    if tr_text {
        truncated.push("text");
    }

    let has_thinking = opts.verbose && !item.thinking.is_empty();
    let (thinking_out, tr_thinking) = if has_thinking {
        truncate_field(&item.thinking, caps.thinking, grep_lower)
    } else {
        (String::new(), false)
    };
    if tr_thinking {
        truncated.push("thinking");
    }

    let is_tool = item.kind == MsgKind::Tool;
    let (tool_name_out, tool_args_out, tool_result_out) = if is_tool {
        let (tn, tr_n) = truncate_field(&item.tool_name, caps.text.min(200), grep_lower);
        if tr_n {
            truncated.push("tool_name");
        }
        let (ta, tr_a) = truncate_field(&item.tool_args, caps.args, grep_lower);
        let (tr, tr_r) = truncate_field(&item.tool_result, caps.text, grep_lower);
        if tr_a {
            truncated.push("args");
        }
        if tr_r {
            truncated.push("result");
        }
        (tn, ta, tr)
    } else {
        (String::new(), String::new(), String::new())
    };
    let call_id_out = if is_tool {
        let (cid, tr_cid) = truncate_field(&item.tool_call_id, caps.text.min(200), grep_lower);
        if tr_cid {
            truncated.push("call_id");
        }
        cid
    } else {
        String::new()
    };

    let mut pending_out: Vec<(String, String, String, HashMap<String, String>)> = Vec::new();
    let mut tr_pending = false;
    if opts.include_tools_fields() && !item.pending.is_empty() {
        if item.pending.len() > caps.pending_max {
            tr_pending = true;
        }
        let mut p_refs: Vec<&PendingCall> = item.pending.iter().collect();
        if let Some(nl) = grep_lower {
            p_refs.sort_by_key(|p| !pending_matches(p, nl));
        }
        for p in p_refs.into_iter().take(caps.pending_max) {
            let (pname, pn_cut) = truncate_field(&p.name, caps.text.min(200), grep_lower);
            if pn_cut {
                tr_pending = true;
            }
            let (pa, pa_cut) = truncate_field(&p.args, caps.args, grep_lower);
            if pa_cut {
                tr_pending = true;
            }
            let mut meta_out = HashMap::new();
            if let Some(v) = p.meta.get("subagent_session_id") {
                let (mv, cut) = truncate_field(v, META_VALUE_CAP, grep_lower);
                if cut {
                    tr_pending = true;
                }
                meta_out.insert("subagent_session_id".to_string(), mv);
            }
            let mut kv: Vec<(&String, &String)> = p.meta.iter().collect();
            kv.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in kv {
                if meta_out.len() >= 8 {
                    break;
                }
                if k.as_str() == "subagent_session_id" {
                    continue;
                }
                let (mv, cut) = truncate_field(v, META_VALUE_CAP, None);
                if cut {
                    tr_pending = true;
                }
                meta_out.insert(truncate_field(k, 100, None).0, mv);
            }
            pending_out.push((p.call_id.clone(), pname, pa, meta_out));
        }
    }
    if tr_pending {
        truncated.push("pending_calls");
    }

    let content_len =
        text_out.len() + thinking_out.len() + tool_args_out.len() + tool_result_out.len();

    // Text block (ends with blank line)
    let mut tb = String::new();
    let ts_local = item
        .ts
        .with_timezone(&chrono::Local)
        .format("%m-%d %H:%M:%S");
    if is_tool {
        let _ = writeln!(
            tb,
            "## tool {} #{} · {} · err={}",
            tool_name_out, item.seq, ts_local, item.is_error
        );
        let _ = writeln!(tb, "args: {tool_args_out}\nresult:\n{tool_result_out}");
    } else {
        let _ = writeln!(tb, "## {} #{} · {}", item.kind.as_str(), item.seq, ts_local);
        if has_thinking && !thinking_out.is_empty() {
            let _ = writeln!(tb, "[thinking]\n{thinking_out}");
        }
        if !text_out.is_empty() {
            tb.push_str(&text_out);
            tb.push('\n');
        }
        for (_cid, name, args, meta) in &pending_out {
            let sub = meta
                .get("subagent_session_id")
                .map(|v| format!(", subagent={v}"))
                .unwrap_or_default();
            let _ = writeln!(tb, "pending tool {name} (no result{sub}): {args}");
        }
    }
    tb.push('\n');

    // JSON object
    let mut m = serde_json::Map::new();
    m.insert("seq".into(), Value::from(item.seq));
    m.insert("kind".into(), Value::from(item.kind.as_str()));
    m.insert("ts".into(), Value::from(item.ts.to_rfc3339()));
    m.insert("text".into(), Value::from(text_out));
    if !thinking_out.is_empty() {
        m.insert("thinking".into(), Value::from(thinking_out));
    }
    if is_tool {
        m.insert(
            "tool".into(),
            json!({
                "name": tool_name_out,
                "call_id": call_id_out,
                "args": tool_args_out,
                "result": tool_result_out,
                "is_error": item.is_error,
            }),
        );
    }
    if !pending_out.is_empty() {
        let arr: Vec<Value> = pending_out
            .into_iter()
            .map(|(call_id, name, args, meta)| {
                let mut pm = serde_json::Map::new();
                pm.insert("call_id".into(), Value::from(call_id));
                pm.insert("name".into(), Value::from(name));
                pm.insert("args".into(), Value::from(args));
                if !meta.is_empty() {
                    pm.insert("meta".into(), json!(meta));
                }
                Value::Object(pm)
            })
            .collect();
        m.insert("pending_calls".into(), Value::Array(arr));
    }
    if !truncated.is_empty() {
        m.insert(
            "truncated".into(),
            Value::Array(truncated.into_iter().map(Value::from).collect()),
        );
    }
    let json_str = serde_json::to_string(&Value::Object(m)).unwrap_or_else(|_| "{}".into());
    let inner = &json_str[1..json_str.len().saturating_sub(1).max(1)];
    let jsonl_line = if inner.is_empty() {
        "{\"type\":\"message\"}\n".to_string()
    } else {
        format!("{{\"type\":\"message\",{inner}}}\n")
    };

    PreparedOut {
        text_block: tb,
        json_str,
        jsonl_line,
        content_len,
    }
}

struct WindowMeta {
    kind: &'static str,
    label: String,
    start: usize,
    end: usize,
    anchor: Option<usize>,
    context: Option<usize>,
}

fn compute_omitted_runs(slots: &[Option<usize>], cands_seq: &[usize]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0usize;
    while i < slots.len() {
        if slots[i].is_some() {
            i += 1;
            continue;
        }
        let start = i;
        while i < slots.len() && slots[i].is_none() {
            i += 1;
        }
        runs.push((cands_seq[start], cands_seq[i - 1]));
    }
    runs
}

#[allow(clippy::too_many_arguments)]
fn build_output(
    opts: &CatOptions,
    session_id: &str,
    title: Option<&str>,
    total: usize,
    unparsed_count: usize,
    jsonl_bytes: u64,
    wmeta: &WindowMeta,
    cands_seq: &[usize],
    slots: &[Option<usize>],
    store: &[PreparedOut],
    empty_note: Option<&str>,
    include_next: bool,
) -> String {
    let matched = cands_seq.len();
    let omitted_ranges = compute_omitted_runs(slots, cands_seq);
    let chosen_idx: Vec<usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.map(|_| i))
        .collect();
    let shown = chosen_idx.len();
    let content_bytes: usize = chosen_idx
        .iter()
        .map(|&i| store[slots[i].unwrap()].content_len)
        .sum();
    let trunc_by_budget = !omitted_ranges.is_empty();

    match opts.format {
        OutFormat::Text => {
            let mut out = String::new();
            let range_str = if wmeta.start == 0 || total == 0 {
                "empty".to_string()
            } else {
                format!("{}..{}", wmeta.start, wmeta.end)
            };
            let mut filter_str = String::new();
            if opts.tools {
                filter_str.push_str(" tools");
            }
            if opts.verbose {
                filter_str.push_str(" verbose");
            }
            if !opts.roles.is_empty() {
                let rs: Vec<&str> = opts.roles.iter().map(|r| r.as_str()).collect();
                let _ = write!(filter_str, " roles:{}", rs.join(","));
            }
            if let Some(g) = &opts.grep {
                let preview: String = g.chars().filter(|c| !c.is_control()).take(40).collect();
                let _ = write!(filter_str, " grep:{preview}");
            }
            let filter_suffix = if filter_str.is_empty() {
                String::new()
            } else {
                format!(" filter={}", filter_str.trim_start())
            };
            let _ = writeln!(out, "session {} total={total} window={} range={range_str} matched={matched} shown={shown} content_bytes={content_bytes}{filter_suffix}",
                safe_id(session_id),
                wmeta.label);

            if shown == 0 {
                let note = empty_note.unwrap_or("no messages match filter");
                let _ = writeln!(out, "(no messages: {note})");
                let _ = writeln!(out, "end shown=0 matched={matched}");
                return out;
            }

            // Merge chosen blocks and omitted markers in seq order
            let mut i = 0usize;
            while i < slots.len() {
                if let Some(slot) = slots[i] {
                    out.push_str(&store[slot].text_block);
                    i += 1;
                } else {
                    let start = i;
                    while i < slots.len() && slots[i].is_none() {
                        i += 1;
                    }
                    let _ = writeln!(
                        out,
                        "[omitted seq {}..{} by max-bytes]\n",
                        cands_seq[start],
                        cands_seq[i - 1]
                    );
                }
            }
            if omitted_ranges.is_empty() {
                let _ = writeln!(out, "end shown={shown} matched={matched}");
            } else {
                let omitted_str = omitted_ranges
                    .iter()
                    .map(|(a, b)| format!("{a}..{b}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let _ = writeln!(
                    out,
                    "end shown={shown} matched={matched} omitted={omitted_str}"
                );
            }
            if include_next {
                let full_flags = omitted_ranges.len() == 1;
                for &(lo, hi) in &omitted_ranges {
                    out.push_str(&build_next_cmd(session_id, lo, hi, opts, full_flags));
                    out.push('\n');
                }
            }
            out
        }
        OutFormat::Json => {
            let window_json = json!({
                "kind": wmeta.kind,
                "start": if wmeta.start == 0 || total == 0 { 0 } else { wmeta.start },
                "end": if wmeta.start == 0 || total == 0 { 0 } else { wmeta.end },
                "anchor": wmeta.anchor,
                "context": wmeta.context,
            });
            let title_json = match title {
                Some(t) => serde_json::to_string(&truncate_field(t, 100, None).0).unwrap(),
                None => "null".to_string(),
            };
            let msgs: Vec<&str> = chosen_idx
                .iter()
                .map(|&i| store[slots[i].unwrap()].json_str.as_str())
                .collect();
            format!(
                "{{\"session_id\":{},\"title\":{title_json},\"total\":{total},\"window\":{window_json},\"matched\":{matched},\"shown\":{shown},\"omitted_ranges\":{},\"unparsed_lines\":{unparsed_count},\"truncated_by_budget\":{trunc_by_budget},\"content_bytes\":{content_bytes},\"jsonl_bytes\":{jsonl_bytes},\"max_bytes\":{},\"messages\":[{}]}}\n",
                serde_json::to_string(session_id).unwrap(),
                serde_json::to_string(&omitted_ranges).unwrap(),
                opts.max_bytes,
                msgs.join(",")
            )
        }
        OutFormat::Jsonl => {
            let mut out = String::new();
            let omitted_json = serde_json::to_string(&omitted_ranges).unwrap();
            let header = json!({
                "type": "header",
                "session_id": session_id,
                "title": title.map(|t| truncate_field(t, 100, None).0),
                "total": total,
                "window": {
                    "kind": wmeta.kind,
                    "start": if wmeta.start == 0 || total == 0 { 0 } else { wmeta.start },
                    "end": if wmeta.start == 0 || total == 0 { 0 } else { wmeta.end },
                    "anchor": wmeta.anchor,
                    "context": wmeta.context,
                },
                "matched": matched,
                "shown": shown,
                "omitted_ranges": omitted_ranges,
                "unparsed_lines": unparsed_count,
                "truncated_by_budget": trunc_by_budget,
                "content_bytes": content_bytes,
                "jsonl_bytes": jsonl_bytes,
                "max_bytes": opts.max_bytes,
            });
            out.push_str(&serde_json::to_string(&header).unwrap());
            out.push('\n');
            for &i in &chosen_idx {
                out.push_str(&store[slots[i].unwrap()].jsonl_line);
            }
            let _ = writeln!(out, "{{\"type\":\"summary\",\"shown\":{shown},\"omitted_ranges\":{omitted_json},\"truncated_by_budget\":{trunc_by_budget},\"content_bytes\":{content_bytes}}}");
            out
        }
    }
}

fn safe_token(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-'))
}

/// Format `--grep <arg>` as a shell-safe token that preserves the query (or a
/// non-control prefix of it when too long / containing control characters).
pub(crate) fn grep_flag_arg(query: &str) -> Option<String> {
    if query.is_empty() {
        return None;
    }
    if query.len() <= 200 && !query.chars().any(char::is_control) {
        return Some(shell_arg(query));
    }
    let ctrl_idx = query
        .char_indices()
        .find(|(_, c)| c.is_control())
        .map_or(query.len(), |(i, _)| i);
    let end = floor_boundary(query, ctrl_idx.min(80));
    let prefix = &query[..end];
    if prefix.trim().is_empty() {
        return None;
    }
    Some(shell_arg(prefix))
}

pub(crate) fn shell_arg(s: &str) -> String {
    if safe_token(s) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn safe_id(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(64).collect()
}

pub(crate) fn build_search_next_cmd(
    session_id: &str,
    seq: usize,
    verbose: bool,
    query: &str,
) -> String {
    let mut cmd = format!(
        "yomi session cat {} --around {seq} --context 3 --tools",
        shell_arg(session_id)
    );
    if verbose {
        cmd.push_str(" --verbose");
    }
    if let Some(g) = grep_flag_arg(query) {
        let _ = write!(cmd, " --grep {g}");
    }
    cmd
}

fn build_next_cmd(
    session_id: &str,
    lo: usize,
    hi: usize,
    opts: &CatOptions,
    full_flags: bool,
) -> String {
    let mut cmd = format!(
        "yomi session cat {} --from {lo} --to {hi}",
        shell_arg(session_id)
    );
    if opts.include_tools_fields() {
        cmd.push_str(" --tools");
    }
    if full_flags {
        if opts.verbose {
            cmd.push_str(" --verbose");
        }
        for r in &opts.roles {
            let _ = write!(cmd, " --role {}", r.as_str());
        }
        if let Some(g) = &opts.grep {
            if let Some(g_arg) = grep_flag_arg(g) {
                let _ = write!(cmd, " --grep {g_arg}");
            }
        }
        if opts.max_bytes != DEFAULT_MAX_BYTES {
            let _ = write!(cmd, " --max-bytes {}", opts.max_bytes);
        }
        if opts.item_bytes != DEFAULT_ITEM_BYTES {
            let _ = write!(cmd, " --item-bytes {}", opts.item_bytes);
        }
    }
    cmd
}

pub fn render_cat(
    session_id: &str,
    title: Option<&str>,
    transcript: &Transcript,
    raw_opts: &CatOptions,
) -> String {
    let mut opts_owned = raw_opts.clone();
    let mut seen_roles = HashSet::new();
    opts_owned.roles.retain(|r| seen_roles.insert(*r));
    let opts = &opts_owned;

    let bounds = window_bounds(opts.window, transcript.total);
    let (wmeta, win_seq_range) = match (opts.window, bounds) {
        (WindowSpec::Tail(count), win) => {
            let (start, end) = win.unwrap_or((0, 0));
            (
                WindowMeta {
                    kind: "tail",
                    label: format!("tail:{count}"),
                    start,
                    end,
                    anchor: None,
                    context: None,
                },
                win,
            )
        }
        (WindowSpec::Range { .. }, win) => {
            let (start, end) = win.unwrap_or((0, 0));
            (
                WindowMeta {
                    kind: "range",
                    label: "range".into(),
                    start,
                    end,
                    anchor: None,
                    context: None,
                },
                win,
            )
        }
        (WindowSpec::Around { seq, context }, win) => {
            let (start, end) = win.unwrap_or((0, 0));
            (
                WindowMeta {
                    kind: "around",
                    label: format!("around:{seq}±{context}"),
                    start,
                    end,
                    anchor: Some(seq),
                    context: Some(context),
                },
                win,
            )
        }
    };

    let grep_lower = opts.grep.as_deref().map(fold_lower);
    let mut cands: Vec<&Item> = Vec::new();
    if let Some((lo, hi)) = win_seq_range {
        for item in &transcript.items {
            if item.seq < lo || item.seq > hi {
                continue;
            }
            if !opts.includes_kind(item.kind) {
                continue;
            }
            if let Some(nl) = &grep_lower {
                if item
                    .first_match_field(nl, opts.verbose, opts.include_tools_fields())
                    .is_none()
                {
                    continue;
                }
            }
            cands.push(item);
        }
    }
    let cands_seq: Vec<usize> = cands.iter().map(|i| i.seq).collect();
    let matched = cands.len();

    if matched == 0 {
        let note = match win_seq_range {
            None => format!("window outside total={}", transcript.total),
            Some((lo, hi)) => format!("filter matched 0 in window seq {lo}..{hi}"),
        };
        let empty_build = |sid: &str, t: Option<&str>, next: bool| {
            build_output(
                opts,
                sid,
                t,
                transcript.total,
                transcript.unparsed_count,
                transcript.jsonl_bytes,
                &wmeta,
                &cands_seq,
                &[],
                &[],
                Some(&note),
                next,
            )
        };
        if opts.max_bytes == 0 {
            return empty_build(session_id, title, true);
        }
        let normal = empty_build(session_id, title, true);
        if normal.len() <= opts.max_bytes {
            return normal;
        }
        let compact_sid = &session_id[..floor_boundary(session_id, 40)];
        let compact = empty_build(compact_sid, None, false);
        if compact.len() <= opts.max_bytes {
            return compact;
        }
        return String::new();
    }

    let mut base_arena: Vec<PreparedOut> = Vec::with_capacity(matched);
    let mut base_slots: Vec<usize> = Vec::with_capacity(matched);
    let mut cap_table: Vec<FieldCaps> = Vec::with_capacity(matched);
    for item in &cands {
        let caps = FieldCaps::for_item(item, opts.item_bytes);
        cap_table.push(caps);
        base_arena.push(prepare_out(item, caps, opts, grep_lower.as_deref()));
        base_slots.push(base_arena.len() - 1);
    }

    let assemble = |sid: &str, t: Option<&str>, include_next: bool| -> Option<String> {
        let mut arena = base_arena.clone();
        let mut slots: Vec<Option<usize>> = vec![None; matched];

        let build_with = |slots: &[Option<usize>], arena: &[PreparedOut]| {
            build_output(
                opts,
                sid,
                t,
                transcript.total,
                transcript.unparsed_count,
                transcript.jsonl_bytes,
                &wmeta,
                &cands_seq,
                slots,
                arena,
                None,
                include_next,
            )
        };

        if opts.max_bytes == 0 {
            for i in 0..matched {
                slots[i] = Some(base_slots[i]);
            }
            return Some(build_with(&slots, &arena));
        }

        let mut attempts: Vec<(usize, usize)> = Vec::with_capacity(matched);
        match opts.window {
            WindowSpec::Tail(_) => {
                for i in (0..matched).rev() {
                    attempts.push((i, 0));
                }
            }
            WindowSpec::Range { .. } => {
                for i in 0..matched {
                    attempts.push((i, 0));
                }
            }
            WindowSpec::Around {
                seq: anchor_seq, ..
            } => {
                let a_pos = cands
                    .iter()
                    .position(|it| it.seq >= anchor_seq)
                    .unwrap_or(matched - 1);
                attempts.push((a_pos, 0));
                let mut l = a_pos as isize - 1;
                let mut r = a_pos as isize + 1;
                while l >= 0 || r < matched as isize {
                    if l >= 0 {
                        attempts.push((l as usize, 0));
                        l -= 1;
                    }
                    if r < matched as isize {
                        attempts.push((r as usize, 1));
                        r += 1;
                    }
                }
            }
        }

        let is_around = matches!(opts.window, WindowSpec::Around { .. });
        let mut blocked = [false, false];

        for &(idx, side) in &attempts {
            if blocked[side] {
                continue;
            }
            slots[idx] = Some(base_slots[idx]);
            if build_with(&slots, &arena).len() <= opts.max_bytes {
                continue;
            }
            slots[idx] = None;
            let any_chosen = slots.iter().any(Option::is_some);

            // Try scaling this candidate down so it fits alongside already-chosen items.
            let base = cap_table[idx];
            let (mut lo, mut hi) = (0usize, 1024usize);
            let mut best_slot: Option<usize> = None;
            while lo <= hi {
                let mid = lo.midpoint(hi);
                let sc = base.scale(mid);
                arena.push(prepare_out(cands[idx], sc, opts, grep_lower.as_deref()));
                let cand_slot = arena.len() - 1;
                slots[idx] = Some(cand_slot);
                let fits = build_with(&slots, &arena).len() <= opts.max_bytes;
                if fits {
                    best_slot = Some(cand_slot);
                    lo = mid + 1;
                } else {
                    if mid == 0 {
                        break;
                    }
                    hi = mid - 1;
                }
            }

            match best_slot {
                Some(bs) => slots[idx] = Some(bs),
                None => {
                    slots[idx] = None;
                    if !any_chosen {
                        break;
                    }
                    blocked[side] = true;
                    if !is_around {
                        break;
                    }
                }
            }
        }

        let final_out = build_with(&slots, &arena);
        if final_out.len() <= opts.max_bytes {
            Some(final_out)
        } else {
            None
        }
    };

    if let Some(out) = assemble(session_id, title, true) {
        return out;
    }
    let compact_sid = &session_id[..floor_boundary(session_id, 40)];
    if let Some(out) = assemble(compact_sid, None, false) {
        return out;
    }
    build_output(
        opts,
        compact_sid,
        None,
        transcript.total,
        transcript.unparsed_count,
        transcript.jsonl_bytes,
        &wmeta,
        &cands_seq,
        &vec![None; matched],
        &base_arena,
        None,
        false,
    )
}

#[cfg(test)]
#[path = "transcript_test.rs"]
mod tests;
