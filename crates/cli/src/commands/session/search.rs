//! `yomi session search <QUERY>` — local full-text search over logical session items.

use super::transcript::{
    build_search_next_cmd, fold_lower, is_case_invariant, parse_bytes, snippet_for_field,
    transcript_path, truncate_field, MsgKind, LIST_SEARCH_BUDGET,
};
use super::{
    flatten_ws, head_chars, limit_100, limit_50, non_blank, session_id_arg, usage_err, OriginArg,
    TextJsonFormat,
};
use crate::args::GlobalArgs;
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use kernel::storage::{open_read_only_session_store, SessionInfo, SessionQuery};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const SNIPPET_CTX_CHARS: usize = 60;
const PER_SESSION_BLOCK_CAP: usize = 12_000;

#[derive(Debug, clap::Args)]
pub struct SearchArgs {
    /// Substring to search (case-insensitive)
    #[arg(value_parser = non_blank)]
    pub query: String,

    /// Only search this session id (cannot combine with --origin/--parent)
    #[arg(short, long, value_parser = session_id_arg, conflicts_with_all = ["origin", "parent"])]
    pub session: Option<String>,

    /// Only sessions of these origins (repeatable; 'all' for no origin filter)
    #[arg(long, value_enum)]
    pub origin: Vec<OriginArg>,

    /// Also include the current session (`$YOMI_SESSION_ID`); excluded by default in agent shells
    #[arg(long)]
    pub include_self: bool,

    /// Only sessions with this parent session id
    #[arg(long, value_parser = non_blank)]
    pub parent: Option<String>,

    /// Max matching sessions to return (1..=100)
    #[arg(long, default_value = "10", value_parser = limit_100)]
    pub limit: usize,

    /// Max snippets per session (1..=50)
    #[arg(long, default_value = "3", value_parser = limit_50)]
    pub snippets: usize,

    /// Include thinking blocks in search
    #[arg(long)]
    pub verbose: bool,

    /// Output format
    #[arg(long, value_enum, default_value = "text", conflicts_with = "json")]
    pub format: TextJsonFormat,

    /// Shortcut for --format json
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
}

#[derive(Debug)]
pub(crate) enum SearchFail {
    Usage(clap::Error),
    Runtime(anyhow::Error),
}

impl From<anyhow::Error> for SearchFail {
    fn from(e: anyhow::Error) -> Self {
        Self::Runtime(e)
    }
}

impl From<clap::Error> for SearchFail {
    fn from(e: clap::Error) -> Self {
        Self::Usage(e)
    }
}

struct PreparedHit {
    session_id: String,
    first_seq: usize,
    snips_truncated: bool,
    text_block: String,
    json_elem: String,
}

pub async fn run(global: &GlobalArgs, args: SearchArgs) -> Result<()> {
    let data_dir = crate::utils::data_dir(global)?;
    let self_id = std::env::var(kernel::utils::env::YOMI_SESSION_ID)
        .ok()
        .filter(|s| !s.trim().is_empty());
    match run_with_env(&data_dir, global.dir.as_deref(), &args, self_id.as_deref()).await {
        Ok(out) => {
            print!("{out}");
            std::io::stdout().flush()?;
            Ok(())
        }
        Err(SearchFail::Usage(e)) => e.exit(),
        Err(SearchFail::Runtime(e)) => Err(e),
    }
}

#[cfg(test)]
pub(crate) async fn run_with(
    data_dir: &Path,
    dir: Option<&Path>,
    args: &SearchArgs,
) -> std::result::Result<String, SearchFail> {
    run_with_env(data_dir, dir, args, None).await
}

pub(crate) async fn run_with_env(
    data_dir: &Path,
    dir: Option<&Path>,
    args: &SearchArgs,
    self_id: Option<&str>,
) -> std::result::Result<String, SearchFail> {
    let needle_lower = fold_lower(&args.query);
    let dir_variants = dir.map(super::dir_match_variants);
    let has_origin_filter = !args.origin.is_empty() && !args.origin.contains(&OriginArg::All);
    let need_meta = dir_variants.is_some() || has_origin_filter || args.parent.is_some();
    let (ro_store, open_err) = match open_read_only_session_store(data_dir).await {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };

    if need_meta && ro_store.is_none() {
        let cause = open_err
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| format!(": {s}"))
            .unwrap_or_default();
        return Err(SearchFail::Runtime(anyhow::anyhow!(
            "session database unavailable; cannot apply -d/--origin/--parent filters{cause}"
        )));
    }

    let mut meta_map: HashMap<String, SessionInfo> = HashMap::new();
    let mut filtered_ids: Option<Vec<String>> = None;

    if need_meta && args.session.is_none() {
        if let Some(store) = ro_store.as_deref() {
            let q = SessionQuery {
                title_like: None,
                working_dir: dir_variants.clone(),
                origins: super::origins_query(&args.origin),
                parent_id: args.parent.clone(),
            };
            let rows = store.query(&q).await.map_err(|e| {
                SearchFail::Runtime(anyhow::anyhow!("session metadata query failed: {e}"))
            })?;
            let ids = rows.iter().map(|r| r.id.0.to_string()).collect();
            for r in rows {
                meta_map.insert(r.id.0.to_string(), r);
            }
            filtered_ids = Some(ids);
        }
    } else if args.session.is_none() {
        if let Some(store) = &ro_store {
            if let Ok(all) = store.query(&SessionQuery::default()).await {
                for r in all {
                    meta_map.insert(r.id.0.to_string(), r);
                }
            }
        }
    }

    let sessions_dir = data_dir.join("sessions");
    let mut candidate_paths: Vec<PathBuf> = Vec::new();
    if let Some(sid) = &args.session {
        let p = transcript_path(data_dir, sid);
        let jsonl_exists = p.is_file();
        let info = super::ensure_session_exists(
            data_dir,
            sid,
            jsonl_exists,
            ro_store.as_deref(),
            open_err.as_deref(),
        )
        .await
        .map_err(SearchFail::Runtime)?;
        if let Some(variants) = &dir_variants {
            if let Some(meta_wd) = info
                .as_ref()
                .and_then(|i| i.working_dir.as_deref())
                .filter(|wd| !wd.is_empty())
            {
                if !variants.iter().any(|v| v == meta_wd) {
                    return Err(SearchFail::Usage(usage_err(format!(
                        "session {sid} working_dir ({meta_wd}) does not match -d ({})",
                        variants.join(" or ")
                    ))));
                }
            }
        }
        if let Some(i) = info {
            meta_map.insert(sid.clone(), i);
        }
        if jsonl_exists {
            candidate_paths.push(p);
        }
    } else if let Some(ids) = filtered_ids {
        candidate_paths = ids
            .iter()
            .map(|id| transcript_path(data_dir, id))
            .filter(|p| p.is_file())
            .collect();
        candidate_paths.sort();
    } else if let Ok(rd) = std::fs::read_dir(&sessions_dir) {
        candidate_paths = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        candidate_paths.sort();
    }

    if args.session.is_none() && !args.include_self {
        if let Some(self_sid) = self_id.filter(|s| !s.trim().is_empty()) {
            candidate_paths.retain(|p| p.file_stem().and_then(|s| s.to_str()) != Some(self_sid));
        }
    }

    let candidate_logs = candidate_paths.len();
    let prefiltered = rg_prefilter(
        &sessions_dir,
        &args.query,
        candidate_logs,
        args.session.is_some(),
    );

    let mut hits: Vec<PreparedHit> = Vec::new();
    let mut scanned_hits: Vec<RawHit> = Vec::new();

    for path in &candidate_paths {
        let keep_by_name = path.file_name().and_then(|n| n.to_str());
        if let Some(set) = &prefiltered {
            if let Some(name) = keep_by_name {
                if !set.contains(name) {
                    continue;
                }
            }
        }
        let raw = match std::fs::read(path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(SearchFail::Runtime(
                    anyhow::Error::new(e).context(format!("failed to read {}", path.display())),
                ));
            }
        };
        if !raw_may_contain(&raw, &args.query, &needle_lower) {
            continue;
        }
        let sid = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let t = parse_bytes(&raw, data_dir);
        let mut matches_count = 0usize;
        let mut snippets = Vec::new();
        for item in &t.items {
            if let Some(field) = item.first_match_field(&needle_lower, args.verbose, true) {
                matches_count += 1;
                if snippets.len() < args.snippets {
                    let raw_snip = snippet_for_field(field, &needle_lower, SNIPPET_CTX_CHARS)
                        .unwrap_or_else(|| field.chars().take(80).collect());
                    let snippet = flatten_ws(&raw_snip);
                    let tool_name = if item.kind == MsgKind::Tool {
                        Some(item.tool_name.clone())
                    } else {
                        None
                    };
                    let tag = match (&item.kind, &tool_name) {
                        (MsgKind::Tool, Some(n)) if !n.is_empty() => {
                            format!(
                                "tool {}",
                                flatten_ws(n).chars().take(40).collect::<String>()
                            )
                        }
                        (MsgKind::Tool, _) => "tool".to_string(),
                        (k, _) => k.as_str().to_string(),
                    };
                    snippets.push(RawSnippet {
                        seq: item.seq,
                        kind: item.kind.as_str(),
                        tool_name,
                        tag,
                        snippet,
                    });
                }
            }
        }
        if matches_count == 0 {
            continue;
        }
        let info = meta_map.get(&sid);
        let (title, origin, fallback_ts) = match info {
            Some(i) => (
                i.title.clone(),
                i.origin.as_str().to_string(),
                Some(i.updated_at),
            ),
            None => (None, "unknown".to_string(), None),
        };
        let active_at = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .map(DateTime::<Utc>::from)
            .or(fallback_ts)
            .unwrap_or(DateTime::<Utc>::from(std::time::UNIX_EPOCH));
        scanned_hits.push(RawHit {
            session_id: sid,
            title,
            origin,
            active_at,
            matches: matches_count,
            snippets,
        });
    }

    scanned_hits.sort_by(|a, b| {
        b.active_at
            .cmp(&a.active_at)
            .then_with(|| b.session_id.cmp(&a.session_id))
    });
    let matched_sessions = scanned_hits.len();

    for h in scanned_hits.into_iter().take(args.limit) {
        hits.push(prepare_hit(&h));
    }

    let format = if args.json {
        TextJsonFormat::Json
    } else {
        args.format
    };
    let q_preview = head_chars(&flatten_ws(&args.query), 80);
    let build = |k: usize| -> String {
        build_search_output(
            &hits[..k],
            &args.query,
            &q_preview,
            args.verbose,
            candidate_logs,
            matched_sessions,
            k < hits.len() || hits[..k].iter().any(|h| h.snips_truncated),
            format,
        )
    };

    let (mut lo, mut hi) = (0usize, hits.len());
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo.midpoint(hi);
        if build(mid).len() <= LIST_SEARCH_BUDGET {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    let mut out = build(best);
    if out.len() > LIST_SEARCH_BUDGET {
        out = build(0);
    }
    debug_assert!(out.len() <= LIST_SEARCH_BUDGET);
    Ok(out)
}

struct RawSnippet {
    seq: usize,
    kind: &'static str,
    tool_name: Option<String>,
    tag: String,
    snippet: String,
}

struct RawHit {
    session_id: String,
    title: Option<String>,
    origin: String,
    active_at: DateTime<Utc>,
    matches: usize,
    snippets: Vec<RawSnippet>,
}

fn prepare_hit(h: &RawHit) -> PreparedHit {
    let sid_json = serde_json::to_string(&h.session_id).unwrap();
    let title_json =
        serde_json::to_string(&h.title.as_deref().map(|t| truncate_field(t, 1000, None).0))
            .unwrap_or_else(|_| "null".into());
    let origin_json = serde_json::to_string(&h.origin).unwrap();
    let active_rfc = serde_json::to_string(&h.active_at.to_rfc3339()).unwrap();
    let active_local = h.active_at.with_timezone(&Local).format("%m-%d %H:%M");
    let title_disp = h.title.as_deref().map_or_else(
        || "(no title)".to_string(),
        |t| head_chars(&flatten_ws(t), 60),
    );

    let snip_line = |s: &RawSnippet| format!("  #{}  [{}]  {}\n", s.seq, s.tag, s.snippet);
    let snip_json = |s: &RawSnippet| {
        format!(
            "{{\"seq\":{},\"kind\":{},\"tool_name\":{},\"snippet\":{}}}",
            s.seq,
            serde_json::to_string(s.kind).unwrap(),
            s.tool_name
                .as_ref()
                .map_or_else(|| "null".into(), |n| serde_json::to_string(n).unwrap()),
            serde_json::to_string(&s.snippet).unwrap()
        )
    };

    let sid_disp: String = h
        .session_id
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let head_line = |m: usize| {
        format!(
            "{sid_disp}  active {active_local}  origin={}  matches={} (showing {m})  title={title_disp:?}\n",
            h.origin, h.matches
        )
    };

    // Cap snippets within a single session so one session block stays <= PER_SESSION_BLOCK_CAP.
    let fixed_json = sid_json.len()
        + title_json.len()
        + origin_json.len()
        + active_rfc.len()
        + 110
        + h.matches.to_string().len();
    let fit_single = |m: usize| -> bool {
        let head = head_line(m);
        let mut text_len = head.len();
        let mut json_len = fixed_json;
        for s in h.snippets.iter().take(m) {
            text_len += snip_line(s).len();
            json_len += snip_json(s).len() + 1;
        }
        text_len <= PER_SESSION_BLOCK_CAP && json_len <= PER_SESSION_BLOCK_CAP
    };
    let (mut lo, mut hi) = (0usize, h.snippets.len());
    let mut best_m = 0usize;
    while lo <= hi {
        let mid = lo.midpoint(hi);
        if fit_single(mid) {
            best_m = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }

    let mut text_block = head_line(best_m);
    let mut json_elems = Vec::with_capacity(best_m);
    for s in h.snippets.iter().take(best_m) {
        text_block.push_str(&snip_line(s));
        json_elems.push(snip_json(s));
    }
    let json_elem = format!(
        "{{\"session_id\":{sid_json},\"title\":{title_json},\"origin\":{origin_json},\"active_at\":{active_rfc},\"matches\":{},\"snippets\":[{}]}}",
        h.matches,
        json_elems.join(",")
    );

    PreparedHit {
        session_id: h.session_id.clone(),
        first_seq: h.snippets.first().map_or(1, |s| s.seq),
        snips_truncated: best_m < h.snippets.len(),
        text_block,
        json_elem,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_search_output(
    selected: &[PreparedHit],
    query: &str,
    q_preview: &str,
    verbose: bool,
    candidate_logs: usize,
    matched_sessions: usize,
    truncated_by_budget: bool,
    format: TextJsonFormat,
) -> String {
    let returned = selected.len();
    match format {
        TextJsonFormat::Json => {
            let q_json = serde_json::to_string(&truncate_field(query, 1000, None).0)
                .unwrap_or_else(|_| "\"\"".into());
            let elems: Vec<&str> = selected.iter().map(|h| h.json_elem.as_str()).collect();
            format!(
                "{{\"query\":{q_json},\"candidate_logs\":{candidate_logs},\"matched_sessions\":{matched_sessions},\"returned_sessions\":{returned},\"truncated_by_budget\":{truncated_by_budget},\"sessions\":[{}]}}\n",
                elems.join(",")
            )
        }
        TextJsonFormat::Text => {
            let mut out = String::new();
            if returned == 0 {
                if matched_sessions == 0 {
                    let _ = writeln!(
                        out,
                        "No matches for {q_preview:?} (candidate_logs={candidate_logs})."
                    );
                } else {
                    let _ = writeln!(out, "Matched sessions exist but none fit budget (candidate_logs={candidate_logs}, matched_sessions={matched_sessions}).");
                }
            } else {
                for h in selected {
                    out.push_str(&h.text_block);
                }
            }
            let _ = writeln!(out, "summary candidate_logs={candidate_logs} matched_sessions={matched_sessions} returned_sessions={returned} truncated_by_budget={truncated_by_budget}");
            if returned > 0 {
                if let Some(cmd) = build_search_next_cmd(
                    &selected[0].session_id,
                    selected[0].first_seq,
                    verbose,
                    query,
                ) {
                    out.push_str(&cmd);
                    out.push('\n');
                }
            }
            out
        }
    }
}

/// `rg` prefilter returns basenames that may contain a decoded match; `None` means skip prefilter.
///
/// Unions files matching `query` (`rg -F`, with `-i` unless exact caseless) with files
/// containing a literal `\u` sequence. Uses `--max-depth 1 --hidden --no-ignore --follow`
/// to mirror non-recursive `read_dir` + `is_file()` candidates, and `--null` for safe splitting.
fn rg_prefilter(
    sessions_dir: &Path,
    query: &str,
    candidate_count: usize,
    scoped_session: bool,
) -> Option<HashSet<String>> {
    let exact_caseless = query_has_no_json_escape(query) && is_case_invariant(query);
    if candidate_count <= 64
        || scoped_session
        || !query_has_no_json_escape(query)
        || (!query.is_ascii() && !exact_caseless)
    {
        return None;
    }
    let dir_str = sessions_dir.to_str()?;
    let run_rg = |pattern: &str, case_insensitive: bool| -> Option<HashSet<String>> {
        let mut cmd = std::process::Command::new("rg");
        // `-a` prevents NUL bytes (torn/preallocated files) from binary-detection skipping;
        // `--no-config` ignores RIPGREP_CONFIG_PATH so user config cannot drop candidates.
        cmd.args([
            "-l",
            "--null",
            "-a",
            "--no-config",
            "-F",
            "--no-messages",
            "--max-depth",
            "1",
            "--hidden",
            "--no-ignore",
            "--follow",
            "--glob",
            "*.jsonl",
        ]);
        if case_insensitive {
            cmd.arg("-i");
        }
        let out = cmd.arg("--").arg(pattern).arg(dir_str).output().ok()?;
        if !out.status.success() && out.status.code() != Some(1) {
            return None;
        }
        let mut set = HashSet::new();
        for chunk in out.stdout.split(|b| *b == 0) {
            if chunk.is_empty() {
                continue;
            }
            let path_str = String::from_utf8_lossy(chunk);
            if let Some(name) = Path::new(path_str.as_ref())
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
            {
                set.insert(name);
            }
        }
        Some(set)
    };
    let mut set = run_rg(query, !exact_caseless)?;
    let u_files = run_rg(r"\u", false)?;
    set.extend(u_files);
    Some(set)
}

/// True when `query` contains no character that JSON string encoding may escape as
/// something other than `\uXXXX` (`"`, `\`, `/` via `\/`, or control chars `< 0x20`).
/// `\uXXXX` itself is handled by the `rg` `\u` union and `raw_may_contain`'s `\u` rule.
pub(crate) fn query_has_no_json_escape(query: &str) -> bool {
    !query
        .chars()
        .any(|c| c == '"' || c == '\\' || c == '/' || (c as u32) < 0x20)
}

/// Sound necessary-condition precheck on raw JSONL bytes (never drops a real match).
pub(crate) fn raw_may_contain(raw: &[u8], query: &str, needle_lower: &str) -> bool {
    if !query_has_no_json_escape(query) {
        return true;
    }
    let qb = query.as_bytes();
    if !qb.is_empty() && qb.len() <= raw.len() && raw.windows(qb.len()).any(|w| w == qb) {
        return true;
    }
    // External producers may encode characters as \uXXXX; conservatively scan.
    if raw.windows(2).any(|w| w == b"\\u") {
        return true;
    }
    if is_case_invariant(query) {
        return false;
    }
    if raw.is_ascii() {
        let nb = needle_lower.as_bytes();
        if nb.is_empty() || !nb.is_ascii() || nb.len() > raw.len() {
            return false;
        }
        return raw.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb));
    }
    // Non-ASCII raw bytes (Unicode case folding, combining expansions) are decided
    // authoritatively after parsing by first_match_field.
    true
}

#[cfg(test)]
#[path = "search_test.rs"]
mod tests;
