//! Final-reply buffering for external channels.
//!
//! A run (see `obs.rs` for the lifecycle definition) may produce several
//! assistant texts. The **last text** is the reply body — joined from above
//! by the **longest earlier text** when that one beats it in length (two
//! render with a divider, so a final bookkeeping step cannot hide the
//! run's substantive answer); the rest of the run renders as a **process
//! panel** below it (Feishu card JSON 2.0 `collapsible_panel`, requires
//! Feishu client V7.9+): collapsed by default like every panel on the
//! final card — one click reveals the remaining chronological narrative,
//! each earlier text as a markdown element, each run of consecutive tool
//! calls folded into a nested collapsed panel. Runs without intermediate
//! texts keep the classic single collapsed tool-trace panel. On platforms without card support the trace
//! appends as plain-text lines. With observability enabled the run's status
//! card **morphs** into this final reply on settlement — one message per
//! run; otherwise the reply is sent as a new message bubble.

use serde_json::json;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::channels::obs::{fmt_elapsed, fmt_tokens};
use crate::utils::strs::{tail_by_chars, truncate_by_chars};

/// Reply text budget in bytes. Feishu card payloads cap around 30KB; the
/// process panel's narrations are deliberately uncapped (product call),
/// so an oversized card send degrades to the plain-text fallback
/// (`flush_reply`, obs settle) instead of losing content. Bytes, not
/// chars — a char budget would let ~3x that size through for CJK text.
/// This is the default; the `[cards]` config section overrides it
/// (`final_text_max_bytes`).
const FINAL_TEXT_MAX_BYTES: usize = 28_000;
/// Trace entries kept in the buffer (oldest dropped beyond this). Bounds
/// memory for long runs; dropped entries are counted and shown
/// as a marker line at render time.
const BUFFER_MAX_ENTRIES: usize = 100;
/// Intermediate-text snippet truncation in single-line trace lines —
/// exercised by the live card's trace preview (reply/receipt panels
/// render narrations in full).
const NARRATION_MAX_CHARS: usize = 120;
/// Full-narration cap (terminal process panel and the live card's text
/// blocks/streaming tail, all 2400): one knob, and the live-to-settled
/// morph never grows a text. The whisper buffer matches it. This is the
/// default; the `[cards]` config section overrides it
/// (`panel_text_max_chars`).
pub(crate) const PANEL_TEXT_MAX_CHARS: usize = 2400;
/// Tool argument summary truncation (single-line displays: inline trace
/// entries). Long enough for typical shell commands and paths to stay
/// recognizable; the card payload budget has ample headroom for it.
const ARG_SUMMARY_MAX_CHARS: usize = 120;

/// Default whole-card serialized byte budget for the live status card —
/// the `[cards]` config section overrides it (`live_card_max_bytes`).
pub(crate) const DEFAULT_LIVE_CARD_MAX_BYTES: usize = 24_000;

/// Effective card render limits: the built-in defaults above, with the
/// `[cards]` config section layered on top. Callers resolve limits at
/// render time from the live config snapshot, so a config hot reload
/// applies on the next card without restarting the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CardLimits {
    /// Per-segment text cap in chars on the live card (and the final
    /// card's process-panel narrations).
    pub(crate) panel_text_max_chars: usize,
    /// Whole-card serialized byte budget for the live card's body.
    pub(crate) live_card_max_bytes: usize,
    /// Total body-text byte budget for the final reply card.
    pub(crate) final_text_max_bytes: usize,
}

impl Default for CardLimits {
    fn default() -> Self {
        Self {
            panel_text_max_chars: PANEL_TEXT_MAX_CHARS,
            live_card_max_bytes: DEFAULT_LIVE_CARD_MAX_BYTES,
            final_text_max_bytes: FINAL_TEXT_MAX_BYTES,
        }
    }
}

impl CardLimits {
    pub(crate) fn from_config(channel_card: &crate::config::ChannelCardConfig) -> Self {
        Self {
            panel_text_max_chars: channel_card
                .panel_text_max_chars
                .unwrap_or(PANEL_TEXT_MAX_CHARS),
            live_card_max_bytes: channel_card
                .live_card_max_bytes
                .unwrap_or(DEFAULT_LIVE_CARD_MAX_BYTES),
            final_text_max_bytes: channel_card
                .final_text_max_bytes
                .unwrap_or(FINAL_TEXT_MAX_BYTES),
        }
    }

    /// Resolve from an optional config store handle: the `[channel_card]`
    /// overrides on top of the built-in defaults, read fresh from the
    /// live snapshot; the plain defaults when no store is wired (unit
    /// tests).
    pub(crate) fn resolve(config_store: Option<&crate::config::ConfigStore>) -> Self {
        match config_store {
            Some(s) => Self::from_config(&s.get().file.channel_card),
            None => Self::default(),
        }
    }
}

/// Preferred argument key per tool for the one-line summary.
fn primary_arg_key(tool_name: &str) -> Option<&'static str> {
    Some(match tool_name {
        "shell" => "command",
        "read" | "edit" => "path",
        "write" => "file_path",
        "glob" | "grep" => "pattern",
        "web_search" => "query",
        "agent" => "description",
        _ => return None,
    })
}

/// Fallback keys tried in order for tools without a dedicated mapping.
const FALLBACK_ARG_KEYS: &[&str] = &[
    "command",
    "path",
    "file_path",
    "pattern",
    "url",
    "query",
    "description",
    "prompt",
    "title",
    "message",
    "content",
    "text",
];

/// One chronological trace entry: an intermediate assistant text or a tool call.
#[derive(Debug)]
pub(crate) enum TraceEntry {
    /// One assistant text. Texts recorded during the run stay Narrations
    /// in the buffer (live preview, terminal receipt); at flush time
    /// [`RunReplyBuffer::into_reply`] promotes the last text — plus the
    /// longest earlier one when it beats the last in length — to the
    /// reply body, and the rest stay in the chronological trace — on the
    /// reply card they render full-size in the expanded process panel,
    /// with tool calls folded into nested panels between them.
    Narration(String),
    Tool(ToolTrace),
}

#[derive(Debug)]
pub(crate) struct ToolTrace {
    tool_id: String,
    pub(crate) tool_name: String,
    /// One-line arg summary (whitespace flattened, capped), rendered
    /// inline after the tool name; empty when there is nothing to show.
    arg_summary: String,
    /// `None` while the tool is still running (e.g. at cancel time).
    pub(crate) elapsed_ms: Option<u64>,
    pub(crate) is_error: bool,
}

/// Per-session run buffer: chronological trace including the reply candidate.
#[derive(Debug)]
pub(crate) struct RunReplyBuffer {
    entries: Vec<TraceEntry>,
    /// Completed model responses (`ModelEvent::End` count) — the run's
    /// steps, including tool-call-only turns that produced no text.
    steps: usize,
    /// Failed tool calls so far, counted incrementally so the title total
    /// stays true even after old entries hit the buffer cap (entry-derived
    /// counts would silently shrink). Tool totals themselves were dropped
    /// from the title in the traffic redesign (`↓`/`↑` segments).
    failed: usize,
    /// Session model / latest real token usage, mirrored into the trace
    /// title so every surface (live card, terminal receipt, reply card)
    /// renders the same summary segments.
    model: Option<String>,
    ctx_footer: Option<String>,
    /// Run-cumulative real token usage (Σ per-response prompt/completion
    /// at each `TokenUsage`): the title's `↓`/`↑` traffic segments.
    usage_in: u64,
    usage_out: u64,
    /// Last `TokenUsage` seen (message id + values): providers may emit
    /// usage multiple times per response (partial then final, same
    /// message id) — only the delta folds into the run totals.
    last_usage: Option<(crate::types::MessageId, u64, u64)>,
    /// Attachment paths declared via `<yomi_attachments>` blocks in
    /// assistant texts. Blocks are stripped at record time so the XML
    /// never renders on the platform (trace snippets, live card preview,
    /// reply body).
    attachments: Vec<String>,
    /// Entries dropped at the buffer cap (oldest first) — surfaced as a
    /// "··· and N earlier entries" marker at render time.
    dropped: usize,
    started_at: Instant,
}

impl RunReplyBuffer {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            steps: 0,
            failed: 0,
            model: None,
            ctx_footer: None,
            usage_in: 0,
            usage_out: 0,
            last_usage: None,
            attachments: Vec::new(),
            dropped: 0,
            started_at: Instant::now(),
        }
    }

    /// The session's model key, shown in the trace title.
    pub(crate) fn set_model(&mut self, model: String) {
        self.model = Some(model);
    }

    /// Real token usage at response end (title's ctx segment).
    pub(crate) fn set_ctx_footer(&mut self, total_tokens: u32, context_window: u32) {
        self.ctx_footer = Some(ctx_footer(total_tokens, context_window));
    }

    /// Fold one response's real usage into the run totals. `TokenUsage`
    /// may fire multiple times per response (same message id, partial
    /// then final values) — a repeat folds only the delta.
    pub(crate) fn add_usage(
        &mut self,
        message_id: &crate::types::MessageId,
        prompt_tokens: u32,
        completion_tokens: u32,
    ) {
        let (p, c) = (u64::from(prompt_tokens), u64::from(completion_tokens));
        if let Some((id, last_p, last_c)) = &self.last_usage {
            if id == message_id {
                self.usage_in += p.saturating_sub(*last_p);
                self.usage_out += c.saturating_sub(*last_c);
                self.last_usage = Some((message_id.clone(), p, c));
                return;
            }
        }
        self.usage_in += p;
        self.usage_out += c;
        self.last_usage = Some((message_id.clone(), p, c));
    }

    /// Run-cumulative real usage (title's `↓`/`↑` segments).
    pub(crate) fn usage(&self) -> (u64, u64) {
        (self.usage_in, self.usage_out)
    }

    /// Failed tool calls so far (title's 🙀 segment).
    pub(crate) fn failed_count(&self) -> usize {
        self.failed
    }

    /// Record a completed model response (`ModelEvent::End`) — one step of
    /// the run, whether or not it produced text (tool-call-only turns
    /// count too). A non-empty text joins the trace: the last one — plus
    /// the longest earlier text when it beats the last in length —
    /// becomes the reply body at flush time, all earlier ones stay as
    /// narrations. Each `<yomi_attachments>` block outside a fenced code
    /// block is stripped from the text and its paths collected for file
    /// delivery; each **image** path additionally leaves an inline
    /// placeholder token at the block's spot (the card renderer splits
    /// the body there). A text that held only blocks leaves a token-only
    /// narration (image-only — renders as a lone-img card) or, when it
    /// declared no image paths, no narration at all.
    pub(crate) fn record_model_end(&mut self, text: &str) {
        self.steps += 1;
        let (text, paths) = crate::utils::attachments::parse_attachments_anchored(text);
        // 旧转录里可能还留着已下线的回合终止标记：状态机早已不读，
        // 这里仅在展示路径剥掉，避免控制文本泄漏到卡片/CLI。
        let text = crate::prompt::strip_end_turn_marker(&text);
        self.attachments.extend(paths);
        if !text.is_empty() {
            self.push_entry(TraceEntry::Narration(text.to_string()));
        }
    }

    pub(crate) fn record_tool_start(
        &mut self,
        tool_id: &str,
        tool_name: &str,
        arguments: Option<&str>,
    ) {
        self.push_entry(TraceEntry::Tool(ToolTrace {
            tool_id: tool_id.to_string(),
            tool_name: tool_name.to_string(),
            arg_summary: truncate_by_chars(
                &flatten_ws(&extract_arg_text(tool_name, arguments)),
                ARG_SUMMARY_MAX_CHARS,
                "…",
            ),
            elapsed_ms: None,
            is_error: false,
        }));
    }

    /// Non-empty arg summary of the latest matching tool entry when still
    /// running (used for the live card's header subtitle without re-parsing
    /// tool arguments). Never falls back to an older same-`tool_id` entry
    /// when the latest one ended or has an empty summary.
    pub(crate) fn tool_arg_summary(&self, tool_id: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| matches!(e, TraceEntry::Tool(t) if t.tool_id == tool_id))
            .and_then(|e| match e {
                TraceEntry::Tool(t) if !t.arg_summary.is_empty() && t.elapsed_ms.is_none() => {
                    Some(t.arg_summary.as_str())
                }
                _ => None,
            })
    }

    pub(crate) fn record_tool_end(&mut self, tool_id: &str, elapsed_ms: u64, is_error: bool) {
        if is_error {
            self.failed += 1;
        }
        if let Some(TraceEntry::Tool(tool)) = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| matches!(e, TraceEntry::Tool(t) if t.tool_id == tool_id))
        {
            tool.elapsed_ms = Some(elapsed_ms);
            tool.is_error = is_error;
        }
    }

    fn push_entry(&mut self, entry: TraceEntry) {
        if self.entries.len() >= BUFFER_MAX_ENTRIES {
            let overflow = self.entries.len() + 1 - BUFFER_MAX_ENTRIES;
            self.entries.drain(..overflow);
            self.dropped += overflow;
        }
        self.entries.push(entry);
    }

    /// Split into the reply body and the remaining trace — kept
    /// chronological (intermediate texts interleaved with tool calls) so
    /// the reply card can render the run's process narrative in order.
    /// Body selection: the last text is always the tail; when an earlier
    /// text is longer than it (byte length, matching the budget's
    /// accounting), the longest one is promoted above it (same
    /// divider join) — a short final bookkeeping step must not hide the
    /// run's substantive answer, even when that answer is not the
    /// next-to-last text. A last text that ties for longest stays alone.
    /// Carries the attachment paths collected from `<yomi_attachments>`
    /// blocks at record time.
    pub(crate) fn into_reply(self) -> FinalReply {
        let mut entries = self.entries;
        let mut texts = Vec::new();
        if let Some(idx) = entries
            .iter()
            .rposition(|e| matches!(e, TraceEntry::Narration(_)))
        {
            let TraceEntry::Narration(last) = entries.remove(idx) else {
                unreachable!("rposition matched a Narration");
            };
            // The longest earlier text outranking the last joins the body
            // above it. On equal length the last text already counts as
            // the longest — nothing to add. Among equal-length candidates
            // the most recent wins (max_by_key keeps the last maximum).
            let longest = entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| match e {
                    TraceEntry::Narration(t) => Some((i, t.len())),
                    TraceEntry::Tool(_) => None,
                })
                .max_by_key(|(_, len)| *len);
            if let Some((longest_idx, longest_len)) = longest {
                if longest_len > last.len() {
                    let TraceEntry::Narration(text) = entries.remove(longest_idx) else {
                        unreachable!("filter_map matched a Narration");
                    };
                    texts.push(text);
                }
            }
            texts.push(last);
        }
        FinalReply {
            texts,
            steps: self.steps,
            failed: self.failed,
            model: self.model,
            ctx_footer: self.ctx_footer,
            usage_in: self.usage_in,
            usage_out: self.usage_out,
            attachments: self.attachments,
            inline_images: Vec::new(),
            entries,
            dropped_entries: self.dropped,
            elapsed: self.started_at.elapsed(),
        }
    }

    /// The full trace (title + entries) as a terminal-receipt panel with
    /// the built-in default limits — test convenience; the production
    /// freeze path resolves limits from the config store and uses
    /// [`RunReplyBuffer::terminal_trace_panel_with`].
    #[cfg(test)]
    pub(crate) fn terminal_trace_panel(&self) -> Option<serde_json::Value> {
        self.terminal_trace_panel_with(PANEL_TEXT_MAX_CHARS)
    }

    /// The full trace (title + entries) as a terminal-receipt panel —
    /// used when the run's card freezes without a reply to morph into:
    /// with no reply message to carry it, this panel is the only place
    /// the trace survives settlement. Collapsed (the receipt is a
    /// tombstone); narrations render in the process-panel layout, like
    /// the reply card. `None` when nothing was recorded.
    pub(crate) fn terminal_trace_panel_with(
        &self,
        panel_text_max_chars: usize,
    ) -> Option<serde_json::Value> {
        if self.entries.is_empty() {
            return None;
        }
        // This panel is the whole card on the freeze path, so its own
        // counter starts at zero.
        let mut details_index = 0usize;
        Some(entries_panel(
            &self.entries,
            self.dropped,
            &render_trace_title(&TraceTitle {
                steps: self.steps,
                failed: self.failed,
                elapsed: self.started_at.elapsed(),
                model: self.model.as_deref(),
                ctx_footer: self.ctx_footer.as_deref(),
                usage_in: self.usage_in,
                usage_out: self.usage_out,
                ..Default::default()
            }),
            &mut details_index,
            panel_text_max_chars,
        ))
    }

    /// Completed model responses so far this run (the run's steps; the
    /// in-progress response doesn't count until its `ModelEvent::End`).
    pub(crate) fn step_count(&self) -> usize {
        self.steps
    }

    /// Chronological trace entries (the verbose live card rebuilds its
    /// text/activity-group layout from these on every render).
    pub(crate) fn entries(&self) -> &[TraceEntry] {
        &self.entries
    }

    /// Entries dropped at the buffer cap (rendered as a leading marker).
    pub(crate) fn dropped_count(&self) -> usize {
        self.dropped
    }
}

impl Default for RunReplyBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// An image pre-uploaded to the platform, riding the reply card as an
/// inline `img` element instead of a separate follow-up message. The
/// hub fills these in after resolving the declared attachments; the
/// source path is kept so the plain-text fallback can still deliver the
/// image as a regular file message.
#[derive(Debug, Clone)]
pub(crate) struct InlineImage {
    /// Platform-opaque image handle (Feishu `image_key`).
    pub key: String,
    /// Alt text (the attachment's file name).
    pub alt: String,
    /// Local source path — fallback delivery when the card path is
    /// unavailable (plain-text flush).
    pub path: std::path::PathBuf,
    /// The path as declared in the attachments block — the anchor
    /// token in the body text carries this string; the card renderer
    /// places the image at the token's spot (or appends it after the
    /// body when no token names it).
    pub declared: String,
}

/// The deliverable reply: the last text (joined from above by the longest
/// earlier text when that beats it in length) + the run trace (may be
/// empty). The trace stays chronological: intermediate texts interleaved
/// with tool calls.
pub(crate) struct FinalReply {
    /// Up to two body texts, chronological (older first, latest last).
    texts: Vec<String>,
    /// Completed model responses this run (`ModelEvent::End` count) — the
    /// step count shown in the trace title.
    steps: usize,
    /// Failed tool calls this run (title 🙀 counter, survives the buffer
    /// cap). Tool totals were dropped in the traffic redesign.
    failed: usize,
    /// Title tail segments mirrored from the run state (absent when the
    /// forwarder never learned them — e.g. plain platforms).
    model: Option<String>,
    ctx_footer: Option<String>,
    /// Run-cumulative real usage (title's `↓`/`↑` traffic segments).
    usage_in: u64,
    usage_out: u64,
    /// Attachment paths collected from `<yomi_attachments>` blocks in the
    /// run's assistant texts (blocks already stripped from the recorded
    /// texts).
    attachments: Vec<String>,
    /// Image attachments pre-uploaded by the hub for inline rendering on
    /// the reply card; empty when the run declared none or the platform
    /// has no upload-only image API (those stay on the post-reply file
    /// delivery path).
    inline_images: Vec<InlineImage>,
    entries: Vec<TraceEntry>,
    /// Trace entries dropped at the buffer cap (shown as a marker line).
    dropped_entries: usize,
    elapsed: Duration,
}

impl FinalReply {
    /// Whether a run trace accompanies the text (drives card vs. plain send).
    pub(crate) fn has_trace(&self) -> bool {
        !self.entries.is_empty()
    }

    /// The latest body text, when the run produced any.
    pub(crate) fn text(&self) -> Option<&str> {
        self.texts.last().map(String::as_str)
    }

    /// Body texts in display order (older first, latest last), at most two.
    pub(crate) fn body_texts(&self) -> &[String] {
        &self.texts
    }

    /// Every assistant text of the run — body texts plus trace narrations.
    /// Notification-driving checks (mention pings) must scan the whole
    /// run, not just the body: a text left in the collapsed process panel
    /// renders its `<at>` tag, but a card PATCH never notifies.
    pub(crate) fn all_texts(&self) -> impl Iterator<Item = &str> {
        self.texts
            .iter()
            .map(String::as_str)
            .chain(self.entries.iter().filter_map(|e| match e {
                TraceEntry::Narration(t) => Some(t.as_str()),
                TraceEntry::Tool(_) => None,
            }))
    }

    /// Body texts joined for plain/comment surfaces (divider line between
    /// steps), attachment anchor tokens stripped. `None` when the run
    /// produced no text — including a token-only body (an image-only
    /// declaration flattens to nothing on plain surfaces). Token-emptied
    /// texts are dropped before the join, so no orphan `---` dividers.
    pub(crate) fn body_text(&self) -> Option<String> {
        let joined = self
            .texts
            .iter()
            .map(|t| crate::utils::attachments::strip_attachment_tokens(t))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n---\n\n");
        (!joined.is_empty()).then_some(joined)
    }

    /// The bare body text (used when the trace is disabled by config).
    pub(crate) fn into_text(self) -> Option<String> {
        self.body_text()
    }

    /// Attachment paths declared in the final text.
    pub(crate) fn attachments(&self) -> &[String] {
        &self.attachments
    }

    /// Take the declared attachment paths out of the reply (consumed by
    /// the hub's file-delivery step).
    pub(crate) fn take_attachments(&mut self) -> Vec<String> {
        std::mem::take(&mut self.attachments)
    }

    /// Inline images pre-uploaded for the reply card (empty when none —
    /// e.g. non-image attachments or a platform without an upload API).
    pub(crate) fn inline_images(&self) -> &[InlineImage] {
        &self.inline_images
    }

    /// Attach pre-uploaded inline images (the hub's attachment step,
    /// after the platform upload returned their handles).
    pub(crate) fn set_inline_images(&mut self, images: Vec<InlineImage>) {
        self.inline_images = images;
    }

    /// Take the inline images out — the plain-text fallback delivers
    /// them as regular file messages instead.
    pub(crate) fn take_inline_images(&mut self) -> Vec<InlineImage> {
        std::mem::take(&mut self.inline_images)
    }

    /// Append a delivery note (e.g. an attachment failure) to the latest
    /// reply text, so it surfaces on the platform instead of vanishing.
    pub(crate) fn push_note(&mut self, note: &str) {
        match self.texts.last_mut() {
            Some(text) => {
                text.push_str("\n\n");
                text.push_str(note);
            }
            None => self.texts.push(note.to_string()),
        }
    }

    /// Test-only constructor helper: set the attachments list directly.
    #[cfg(test)]
    pub(crate) fn set_attachments(&mut self, attachments: Vec<String>) {
        self.attachments = attachments;
    }
}

/// One inline image as a card `img` element.
fn img_element(img: &InlineImage) -> serde_json::Value {
    json!({
        "tag": "img",
        "img_key": img.key,
        "alt": { "tag": "plain_text", "content": img.alt },
    })
}

/// Push one body text as elements: details blocks become collapsed panels
/// (Feishu markdown has no raw HTML) and every plain run splits at
/// attachment tokens — a token naming a pre-uploaded image becomes an `img`
/// element in place (consumed from `anchored`), inside the panel when the
/// block held it; unmatched tokens drop silently (that image went the
/// post-reply file route). Whitespace-only runs are skipped. `details_index`
/// is the card-wide panel counter (ids must be unique per card).
fn push_anchored_segments(
    elements: &mut Vec<serde_json::Value>,
    text: &str,
    anchored: &mut Vec<&InlineImage>,
    details_index: &mut usize,
) {
    super::details::push_blocks(elements, text, details_index, &mut |elements, text| {
        for seg in crate::utils::attachments::token_segments(text) {
            match seg {
                crate::utils::attachments::TokenSegment::Text(t) => {
                    let t = t.trim();
                    if !t.is_empty() {
                        elements.push(json!({ "tag": "markdown", "content": t }));
                    }
                }
                crate::utils::attachments::TokenSegment::Anchor(declared) => {
                    if let Some(pos) = anchored.iter().position(|img| img.declared == declared) {
                        let img = anchored.remove(pos);
                        elements.push(img_element(img));
                    }
                }
            }
        }
    });
}

/// Render the Feishu reply card with the built-in default limits —
/// test convenience; production call sites resolve limits from the
/// config store and use [`render_card_with`].
#[cfg(test)]
pub(crate) fn render_card(reply: &FinalReply, notice: Option<&str>) -> Option<String> {
    render_card_with(reply, notice, &CardLimits::default())
}

/// Render the Feishu reply card (schema 2.0, no header) with explicit
/// render limits: an optional notice
/// line (e.g. error summary for abnormal endings), the body texts (two are
/// split by an `hr` divider), any inline images (pre-uploaded attachments),
/// and the run trace — every panel
/// collapsed by default on the final card. When the run produced earlier
/// intermediate texts the trace renders as a **process panel**: the
/// remaining chronological narrative one click away — each intermediate
/// text as a markdown element, each run of consecutive tool calls folded
/// into a nested collapsed panel. Without intermediate texts it stays the classic
/// collapsed tool-trace panel. Returns `None` when there is nothing to show.
pub(crate) fn render_card_with(
    reply: &FinalReply,
    notice: Option<&str>,
    limits: &CardLimits,
) -> Option<String> {
    let mut elements = Vec::new();
    if let Some(notice) = notice {
        elements.push(json!({ "tag": "markdown", "content": notice }));
    }

    let body_texts = reply.body_texts();
    // Body segments share the old single-body budget so the card stays
    // under the platform payload cap. A segment under its fair share
    // donates the surplus to over-budget segments (longest first): a
    // promoted long text must keep as much of its tail as possible — it
    // left the deliberately-uncapped process panel to join the body.
    let total = limits.final_text_max_bytes;
    let share = total / body_texts.len().max(1);
    let mut budgets: Vec<usize> = body_texts.iter().map(|t| share.min(t.len())).collect();
    let mut leftover = total - budgets.iter().sum::<usize>();
    while leftover > 0 {
        let Some((idx, _)) = body_texts
            .iter()
            .enumerate()
            .filter(|(i, t)| t.len() > budgets[*i])
            .max_by_key(|(_, t)| t.len())
        else {
            break;
        };
        let give = (body_texts[idx].len() - budgets[idx]).min(leftover);
        budgets[idx] += give;
        leftover -= give;
    }
    // Anchored inline images: a token naming a pre-uploaded image
    // splits the body markdown at its spot; anything else (upload
    // failed, token truncated off, declared mid-run) leaves the image
    // appended after the body — the classic position.
    let mut anchored: Vec<&InlineImage> = reply.inline_images().iter().collect();
    // One element run per body text, `hr` dividers between non-empty
    // runs only: a text that emits nothing (token-only, image not
    // uploaded) earns no divider — leading or trailing.
    let mut parts: Vec<Vec<serde_json::Value>> = Vec::new();
    // Card-wide details-panel counter: body texts and the process panel
    // share one card, so panel ids must not restart per text.
    let mut details_index = 0usize;
    for (idx, text) in body_texts.iter().enumerate() {
        // Truncate before mention rewrite: `<@id>` → `<at id=..></at>`
        // expands, and rewriting first would let the cut land mid-tag
        // (an unclosed tag degrades the whole element to plain text on
        // the platform side).
        let text =
            crate::utils::strs::truncate_with_suffix(text, budgets[idx], "\n\n...(truncated)");
        // Truncation can cut a fence pair — balance after capping.
        let mut text = balance_fences(&text).into_owned();
        // …and it can cut mid-token: drop the partial head (its image
        // falls back to the after-body append), re-appending the suffix.
        crate::utils::attachments::strip_dangling_token(&mut text, "\n\n...(truncated)");
        // Platform-neutral `<@USER_ID>` contract → feishu <at> syntax.
        let text =
            crate::channels::utils::rewrite_mentions(&text, &|id| format!("<at id={id}></at>"));
        let mut part = Vec::new();
        push_anchored_segments(&mut part, &text, &mut anchored, &mut details_index);
        if !part.is_empty() {
            parts.push(part);
        }
    }
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 {
            elements.push(json!({ "tag": "hr" }));
        }
        elements.extend(part);
    }

    // Images no surviving token named (declared in a mid-run narration,
    // or their token truncated off) append after the body.
    for img in anchored {
        elements.push(img_element(img));
    }

    if !reply.entries.is_empty() {
        elements.push(entries_panel(
            &reply.entries,
            reply.dropped_entries,
            &reply_trace_title(reply),
            &mut details_index,
            limits.panel_text_max_chars,
        ));
    }

    if elements.is_empty() {
        return None;
    }
    Some(
        json!({
            "schema": "2.0",
            "body": { "elements": elements },
        })
        .to_string(),
    )
}

/// Render the plain-text fallback (platforms without card support): the
/// body texts (joined by a divider line), then the trace
/// title and the chronological transcript — earlier intermediate texts in
/// full, tool calls as plain lines.
pub(crate) fn render_plain(reply: &FinalReply) -> String {
    let mut out = String::new();
    if let Some(text) = reply.body_text() {
        out.push_str(&text);
    }
    if !reply.entries.is_empty() {
        let title = reply_trace_title(reply);
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let _ = writeln!(out, "{title}");
        if reply.dropped_entries > 0 {
            let _ = writeln!(out, "{}", dropped_marker(reply.dropped_entries));
        }
        let mut i = 0;
        while i < reply.entries.len() {
            match &reply.entries[i] {
                TraceEntry::Narration(text) => {
                    let text = crate::utils::attachments::strip_attachment_tokens(text);
                    // Token-only narrations leave no blank line.
                    if text.is_empty() {
                        i += 1;
                        continue;
                    }
                    out.push_str(&text);
                    out.push('\n');
                    i += 1;
                }
                TraceEntry::Tool(_) => {
                    let start = i;
                    while i < reply.entries.len() && matches!(reply.entries[i], TraceEntry::Tool(_))
                    {
                        i += 1;
                    }
                    out.push_str(&trace_lines(&reply.entries[start..i], false).join("\n"));
                    out.push('\n');
                }
            }
        }
        out.truncate(out.trim_end().len());
    }
    out
}

/// Panel builder shared by the reply card and the terminal receipt —
/// always collapsed (only the live card renders expanded panels):
/// entries holding intermediate texts render as a process panel (full
/// texts + folded tool runs); tool-only entries render as the classic
/// collapsed tool-trace panel.
fn entries_panel(
    entries: &[TraceEntry],
    dropped_entries: usize,
    title: &str,
    details_index: &mut usize,
    panel_text_max_chars: usize,
) -> serde_json::Value {
    if entries
        .iter()
        .any(|e| matches!(e, TraceEntry::Narration(_)))
    {
        process_panel(
            entries,
            dropped_entries,
            title,
            details_index,
            panel_text_max_chars,
        )
    } else {
        trace_panel(
            &trace_lines_with_marker(entries, dropped_entries, true),
            title,
            false,
        )
    }
}

/// The trace lines plus the marker line for entries dropped at the
/// buffer cap.
fn trace_lines_with_marker(
    entries: &[TraceEntry],
    dropped_entries: usize,
    markdown: bool,
) -> Vec<String> {
    let mut lines = trace_lines(entries, markdown);
    if dropped_entries > 0 {
        lines.insert(0, dropped_marker(dropped_entries));
    }
    lines
}

/// Whole-panel byte budget: per-narration caps still let a 100-entry run
/// outgrow the platform card limit — which fails the send and, on the
/// live card, freezes it (every PATCH keeps failing). Oldest elements
/// drop first; the newest narrative always survives.
pub(crate) const PANEL_MAX_BYTES: usize = 24_000;

/// Process panel (collapsed, like every panel on terminal cards — only
/// the live card expands): the full chronological narrative one click
/// away — each intermediate text as a full-size markdown element
/// (mention rewrite applied, tail-capped at the panel text cap
/// then fence-balanced, on the 24KB [`PANEL_MAX_BYTES`] body budget),
/// each maximal run of consecutive tool calls folded into a nested
/// collapsed panel. Panels are stripped on bot read paths regardless of
/// `expanded` — the narrative is human-only, like the live card's
/// whisper.
fn process_panel(
    entries: &[TraceEntry],
    dropped_entries: usize,
    title: &str,
    details_index: &mut usize,
    panel_text_max_chars: usize,
) -> serde_json::Value {
    let mut body: Vec<serde_json::Value> = Vec::new();
    if dropped_entries > 0 {
        body.push(json!({
            "tag": "markdown",
            "text_size": "notation",
            "content": dropped_marker(dropped_entries),
        }));
    }
    let mut i = 0;
    while i < entries.len() {
        match &entries[i] {
            TraceEntry::Narration(text) => {
                // Token-only narrations (image-only mid-run texts) leave
                // no element.
                let Some(text) = narration_body(text) else {
                    i += 1;
                    continue;
                };
                // A chatty run's full narrations must not blow the card
                // payload: tail-keep at the panel cap. Truncate BEFORE
                // fence balancing — balancing first can strand a closing
                // fence at the cut.
                let text = if text.chars().count() > panel_text_max_chars {
                    format!(
                        "……（已截断）\n{}",
                        tail_by_chars(&text, panel_text_max_chars)
                    )
                } else {
                    text
                };
                let text = balance_fences(&text).into_owned();
                super::details::push_markdown(&mut body, &text, details_index);
                i += 1;
            }
            TraceEntry::Tool(_) => {
                let start = i;
                while i < entries.len() && matches!(entries[i], TraceEntry::Tool(_)) {
                    i += 1;
                }
                let tools = &entries[start..i];
                let lines = trace_lines(tools, true);
                body.push(trace_panel(&lines, &tool_run_title(tools), false));
            }
        }
    }
    // Global payload budget: drop oldest elements until the serialized
    // panel body fits under the platform card limit.
    let mut bytes: usize = body.iter().map(|e| e.to_string().len()).sum();
    let mut trimmed = false;
    while bytes > PANEL_MAX_BYTES && !body.is_empty() {
        let removed = body.remove(0);
        bytes = bytes.saturating_sub(removed.to_string().len());
        trimmed = true;
    }
    if trimmed {
        body.insert(
            0,
            json!({
                "tag": "markdown",
                "text_size": "notation",
                "content": "··· earlier entries trimmed (payload budget)",
            }),
        );
    }
    json!({
        "tag": "collapsible_panel",
        "expanded": false,
        "header": {
            "title": {
                "tag": "markdown",
                "text_size": "notation",
                "content": title,
            },
            "vertical_align": "center",
            "padding": "4px 0px 4px 8px",
        },
        "vertical_spacing": "4px",
        "padding": "0px 0px 0px 8px",
        "elements": body,
    })
}

/// Char cap for the tool-name summary in a folded tool-run panel's
/// title — the header is one line; beyond this the names truncate with
/// an ellipsis and the detail is one click away anyway.
const TOOL_RUN_NAMES_MAX_CHARS: usize = 48;

/// Title for one folded tool-run panel: consecutive same-name tools
/// merged as `name×N` (`shell×2 · read`), plus the run's total elapsed.
/// The names tell what happened without expanding the panel.
pub(crate) fn tool_run_title(tools: &[TraceEntry]) -> String {
    let mut runs: Vec<(&str, usize)> = Vec::new();
    let mut elapsed = 0u64;
    for entry in tools {
        let TraceEntry::Tool(tool) = entry else {
            unreachable!("tool-run slice holds only tools")
        };
        elapsed += tool.elapsed_ms.unwrap_or(0);
        match runs.last_mut() {
            Some((name, count)) if *name == tool.tool_name => *count += 1,
            _ => runs.push((&tool.tool_name, 1)),
        }
    }
    let names = runs
        .iter()
        .map(|(name, count)| {
            if *count > 1 {
                format!("{name}×{count}")
            } else {
                (*name).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let names = truncate_by_chars(&names, TOOL_RUN_NAMES_MAX_CHARS, "…");
    let mut title = names;
    if elapsed > 0 {
        let _ = write!(title, " · {}", fmt_tool_elapsed(elapsed));
    }
    title
}

/// Collapsible panel with an explicit initial state — the live mid-run
/// cards' trace panel starts expanded (reading bots strip the panel
/// regardless of `expanded`); the verbose card's activity groups use the
/// same element with per-group state.
pub(crate) fn trace_panel_element(
    lines: &[String],
    title: &str,
    expanded: bool,
) -> serde_json::Value {
    trace_panel(lines, title, expanded)
}

fn trace_panel(lines: &[String], title: &str, expanded: bool) -> serde_json::Value {
    json!({
        "tag": "collapsible_panel",
        "expanded": expanded,
        "header": {
            // notation 小字标题：统计行是辅助信息，视觉上退到 trace
            // 内容行同一档（panel header title 支持 text_size，已实物
            // 验证安卓/桌面均生效）；小字已够弱化，不再叠灰色。
            "title": { "tag": "markdown", "text_size": "notation", "content": title },
            "vertical_align": "center",
            "padding": "4px 0px 4px 8px",
        },
        "vertical_spacing": "4px",
        "padding": "0px 0px 0px 8px",
        "elements": [
            { "tag": "markdown", "text_size": "notation", "content": lines.join("\n") },
        ],
    })
}

/// The run-summary title for this reply, shared by the trace panel, the
/// process panel, and the plain fallback.
fn reply_trace_title(reply: &FinalReply) -> String {
    render_trace_title(&TraceTitle {
        steps: reply.steps,
        failed: reply.failed,
        elapsed: reply.elapsed,
        model: reply.model.as_deref(),
        ctx_footer: reply.ctx_footer.as_deref(),
        usage_in: reply.usage_in,
        usage_out: reply.usage_out,
        ..Default::default()
    })
}

/// Fields for the trace/stats summary line, shared by the terminal receipt
/// card, the live mid-run card, and the run stats line so all render the
/// same summary segments. Every part is optional and omitted when
/// zero/absent.
#[derive(Default)]
pub(crate) struct TraceTitle<'a> {
    pub steps: usize,
    pub failed: usize,
    pub elapsed: std::time::Duration,
    pub model: Option<&'a str>,
    pub ctx_footer: Option<&'a str>,
    /// Run-cumulative real usage (`↓`/`↑` segments; 0 = not yet reported).
    pub usage_in: u64,
    pub usage_out: u64,
    pub out_estimate: u32,
}

/// Build the ordered summary segments, split into the always-dark head
/// (💬 steps, traffic totals, 🙀 failed) and the technical tail
/// (model, ctx) that callers may grey out. Zero/absent parts omitted;
/// the elapsed prefix is left to the caller (its icon differs per
/// surface). Tool totals are deliberately not shown — the traffic
/// segments (`12.3k↑` prompt sent / `636↓` completion received, `~`
/// marking a live estimate until the first response's real usage lands)
/// carry the run's cost shape. Arrows are user-centric, speedtest-style:
/// ↑ = up to the model, ↓ = back down from it.
pub(crate) fn summary_segments(t: &TraceTitle<'_>) -> (Vec<String>, Vec<String>) {
    let mut head = Vec::new();
    if t.steps > 0 {
        head.push(format!("💬 {}", t.steps));
    }
    if t.usage_in > 0 {
        head.push(format!("{}↑", fmt_tokens(t.usage_in)));
    }
    // ↓ shows real totals plus the in-flight estimate (the estimate's
    // folded run part is zeroed when real usage lands, so no double
    // counting); `~` marks "all estimate, no real usage yet".
    let out = t.usage_out + u64::from(t.out_estimate);
    if out > 0 {
        if t.usage_out == 0 {
            head.push(format!("~{}↓", fmt_tokens(out)));
        } else {
            head.push(format!("{}↓", fmt_tokens(out)));
        }
    }
    if t.failed > 0 {
        head.push(format!("🙀 {}", t.failed));
    }
    let mut tail = Vec::new();
    if let Some(m) = t.model {
        tail.push(m.to_string());
    }
    if let Some(c) = t.ctx_footer {
        tail.push(c.to_string());
    }
    (head, tail)
}

/// Render the shared trace panel title: `🐾 Xs` plus the summary segments.
/// No `<font>` markup — the panel wraps its own title in grey, so callers
/// must not pre-wrap (nesting breaks it).
pub(crate) fn render_trace_title(t: &TraceTitle<'_>) -> String {
    let (head, tail) = summary_segments(t);
    let mut parts = vec![format!("🐾 {}", fmt_elapsed(t.elapsed))];
    parts.extend(head);
    parts.extend(tail);
    parts.join(" · ")
}

/// The marker line noting trace entries dropped at the buffer/display cap.
fn dropped_marker(dropped: usize) -> String {
    format!("··· and {dropped} earlier entries")
}

/// Real token usage as the title's ctx segment (`35%`), shared by the
/// live stats line and the trace title on every surface.
pub(crate) fn ctx_footer(total_tokens: u32, context_window: u32) -> String {
    format!("{}%", ctx_percent(total_tokens, context_window))
}

/// Whole-percent context usage shared by the footer text and header tag.
/// Percentage only: the window size varies across models.
pub(crate) fn ctx_percent(total_tokens: u32, context_window: u32) -> u32 {
    (f64::from(total_tokens) * 100.0 / f64::from(context_window.max(1))).round() as u32
}

pub(crate) fn trace_lines(entries: &[TraceEntry], markdown: bool) -> Vec<String> {
    let mut lines = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            TraceEntry::Narration(text) => {
                let snippet = truncate_by_chars(
                    &flatten_ws(&crate::utils::attachments::strip_attachment_tokens(text)),
                    NARRATION_MAX_CHARS,
                    "…",
                );
                // Token-only narrations (image-only mid-run texts) leave
                // no line.
                if snippet.is_empty() {
                    continue;
                }
                if markdown {
                    lines.push(format!(
                        "<font color='grey'>💬 {}</font>",
                        md_safe(&snippet)
                    ));
                } else {
                    lines.push(format!("💬 {snippet}"));
                }
            }
            TraceEntry::Tool(tool) => {
                // Status dot: ⏳ running, 🟢 done, 🙀 failed (GUI parity).
                let icon = if tool.elapsed_ms.is_none() {
                    "⏳"
                } else if tool.is_error {
                    "🙀"
                } else {
                    "🟢"
                };
                let mut line = if markdown {
                    format!("{icon} **{}**", tool.tool_name)
                } else {
                    format!("{icon} {}", tool.tool_name)
                };
                if !tool.arg_summary.is_empty() {
                    let summary = &tool.arg_summary;
                    if markdown {
                        let _ = write!(line, " · `{}`", md_safe(summary));
                    } else {
                        let _ = write!(line, " · {summary}");
                    }
                }
                if let Some(ms) = tool.elapsed_ms {
                    let _ = write!(line, " · {}", fmt_tool_elapsed(ms));
                }
                lines.push(line);
            }
        }
    }
    lines
}

/// Full markdown body for a narration text: attachment tokens stripped,
/// mentions rewritten. `None` for token-only texts. Callers truncate
/// FIRST and apply [`balance_fences`] on the final string — balancing
/// before a tail-cut can strand a closing fence and demote the whole
/// element to plain text.
pub(crate) fn narration_body(text: &str) -> Option<String> {
    let text = crate::utils::attachments::strip_attachment_tokens(text);
    if text.is_empty() {
        return None;
    }
    Some(crate::channels::utils::rewrite_mentions(&text, &|id| {
        format!("<at id={id}></at>")
    }))
}

/// Extract the display text for a tool call's args: the tool's primary
/// argument (command / path / pattern / …), a well-known fallback key, or
/// the raw payload. May contain newlines; no length cap is applied here —
/// callers pick a one-line or multi-line presentation budget.
fn extract_arg_text(tool_name: &str, arguments: Option<&str>) -> String {
    let Some(raw) = arguments.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    let pick = |key: &str| {
        map.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    // cron 的参数是"动词 + 目标"结构（action/name/id/schedule），单一 key
    // 摘要不出信息：组合 action · 目标(name 优先，id 兜底) · schedule。
    if tool_name == "cron" {
        let action = pick("action").unwrap_or_default();
        let target = ["name", "id"]
            .iter()
            .find_map(|k| pick(k))
            .unwrap_or_default();
        let schedule = pick("schedule").unwrap_or_default();
        return [action, target, schedule]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
    }
    primary_arg_key(tool_name)
        .and_then(pick)
        .or_else(|| FALLBACK_ARG_KEYS.iter().find_map(|key| pick(key)))
        // 键表全落空的不认识工具：原始 JSON 直接上卡（调用方统一扁平化
        // 并按 ARG_SUMMARY_MAX_CHARS 截断），好过整行空白。
        .unwrap_or(raw)
        .to_string()
}

/// Collapse all whitespace runs (including newlines) into single spaces.
pub(crate) fn flatten_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 把动态文本里的 markdown 结构字符换成全角：narration / 工具摘要 /
/// whisper 的内容原文可能带 `` ` ``、`**`、`<`，截断也可能把成对标记
/// 切成未闭合——任一情况都会让飞书把整个元素按纯文本回退（所有标签
/// 漏成字面量）。仅在 markdown 渲染时调用；结构性标记（font、加粗、
/// 行内码）由渲染方自己加，不受影响。
///
/// 行首 `#` 串同样全角化：飞书卡片 markdown 会把行首 `#` 解析成块级
/// 标题——即便在跨行 `<font>` 包裹内也会撞破标题样式（灰字变白底大字、
/// `text_size` 压不住），并把被切断的 font 标签漏成字面文本（2026-12-26
/// 真机截图实证）。动态文本本就不该带标题；行中 `#`（C#、`#tag`）不动。
pub(crate) fn md_safe(text: &str) -> String {
    let text = text
        .replace('<', "＜")
        .replace('>', "＞")
        .replace('`', "｀")
        .replace('*', "＊");
    let mut out = String::with_capacity(text.len());
    let mut line_start = true;
    for c in text.chars() {
        match c {
            '#' if line_start => out.push('＃'),
            '\n' => {
                out.push(c);
                line_start = true;
            }
            // `\r` 透明：`\r\n` 下的 `#` 仍算行首。
            '\r' => out.push(c),
            _ => {
                out.push(c);
                line_start = false;
            }
        }
    }
    out
}

/// Close an unclosed code fence: full assistant texts render as card
/// markdown, and a truncated stream (cancel, byte cap) can end inside a
/// ``` block — Feishu then degrades the whole element to plain text
/// with raw tags leaking (see [`md_safe`]). Appends the matching fence
/// when the text ends inside one. The fence rules live in
/// [`FenceTracker`](crate::utils::markdown::FenceTracker); unlike
/// `utils/markdown.rs`'s ```-only region mapping it recognizes `~~~` too —
/// the cost of a missed close is a degraded card element.
pub(crate) fn balance_fences(text: &str) -> std::borrow::Cow<'_, str> {
    let mut fence = crate::utils::markdown::FenceTracker::new();
    for line in text.lines() {
        fence.feed(line);
    }
    match fence.open_fence() {
        Some((marker, len)) => format!("{text}\n{}", marker.to_string().repeat(len)).into(),
        None => text.into(),
    }
}

fn fmt_tool_elapsed(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        fmt_elapsed(Duration::from_millis(ms))
    }
}

#[cfg(test)]
#[path = "reply_test.rs"]
mod tests;
