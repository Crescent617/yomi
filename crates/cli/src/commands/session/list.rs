//! `yomi session list` — local read-only session metadata listing.

use super::transcript::{transcript_path, truncate_field, LIST_SEARCH_BUDGET};
use super::{limit_1000, non_blank, OriginArg};
use crate::args::GlobalArgs;
use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use clap::ValueEnum;
use comfy_table::{presets, ContentArrangement, Table};
use kernel::storage::{open_read_only_session_store, SessionInfo, SessionOrigin, SessionQuery};
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SortBy {
    Active,
    Created,
    Updated,
}

impl SortBy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Created => "created",
            Self::Updated => "updated",
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct ListArgs {
    /// Title substring filter (ASCII case-insensitive)
    #[arg(value_parser = non_blank)]
    pub query: Option<String>,

    /// Origins to include (repeatable; default excludes subagents)
    #[arg(long, value_enum)]
    pub origin: Vec<OriginArg>,

    /// Only sessions with this parent session id
    #[arg(long, value_parser = non_blank)]
    pub parent: Option<String>,

    /// Sort order: active (JSONL mtime), created, or updated (db `updated_at`)
    #[arg(long, value_enum, default_value = "active")]
    pub sort: SortBy,

    /// Maximum sessions to return
    #[arg(long, default_value = "30", value_parser = limit_1000)]
    pub limit: usize,

    /// Number of matching sessions to skip
    #[arg(long, default_value = "0", value_parser = clap::value_parser!(usize))]
    pub offset: usize,

    /// Output format
    #[arg(long, value_enum, default_value = "text", conflicts_with = "json")]
    pub format: super::TextJsonFormat,

    /// Shortcut for --format json
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
}

struct ListEntry {
    text_cells: Vec<String>,
    json_str: String,
}

pub async fn run(global: &GlobalArgs, args: ListArgs) -> Result<()> {
    let data_dir = crate::utils::data_dir(global)?;
    let for_humans = crate::output::for_humans();
    let out = run_with(&data_dir, global.dir.as_deref(), &args, for_humans).await?;
    print!("{out}");
    std::io::stdout().flush()?;
    Ok(())
}

pub(crate) async fn run_with(
    data_dir: &Path,
    dir: Option<&Path>,
    args: &ListArgs,
    for_humans: bool,
) -> Result<String> {
    let working_dir = dir.map(super::dir_match_variants);
    let origins = if args.origin.is_empty() {
        if args.parent.is_some() {
            None
        } else {
            Some(vec![
                SessionOrigin::User,
                SessionOrigin::Channel,
                SessionOrigin::Cron,
                SessionOrigin::Ext,
            ])
        }
    } else {
        Some(args.origin.iter().copied().map(Into::into).collect())
    };
    let q = SessionQuery {
        title_like: args.query.clone(),
        working_dir: working_dir.clone(),
        origins,
        parent_id: args.parent.clone(),
    };
    let store = open_read_only_session_store(data_dir)
        .await
        .context("Cannot open read-only session database for `session list`")?;
    let mut infos = store
        .query(&q)
        .await
        .context("Failed to query session metadata")?;

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut prepped: Vec<(SessionInfo, DateTime<Utc>, &'static str, Option<u64>)> = infos
        .drain(..)
        .map(|info| {
            let path = transcript_path(data_dir, info.id.as_str());
            let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file());
            let bytes = meta.as_ref().map(|m| m.len());
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .map(DateTime::<Utc>::from);
            let active_source = if mtime.is_some() {
                "mtime"
            } else {
                "updated_at"
            };
            let active_at = mtime.unwrap_or(info.updated_at);
            (info, active_at, active_source, bytes)
        })
        .collect();

    prepped.sort_by(|a, b| {
        let ord = match args.sort {
            SortBy::Active => a.1.cmp(&b.1),
            SortBy::Created => a.0.created_at.cmp(&b.0.created_at),
            SortBy::Updated => a.0.updated_at.cmp(&b.0.updated_at),
        };
        ord.reverse().then_with(|| b.0.id.cmp(&a.0.id))
    });

    let total_matched = prepped.len();
    let page: Vec<ListEntry> = prepped
        .into_iter()
        .skip(args.offset)
        .take(args.limit)
        .map(|(info, active_at, active_source, bytes)| {
            ListEntry::new(&info, active_at, active_source, bytes, home.as_deref())
        })
        .collect();

    let dir_desc = working_dir
        .as_deref()
        .and_then(|v| v.first())
        .map(String::as_str);
    let filter_desc = describe_filters(args, dir_desc);
    let format = if args.json {
        super::TextJsonFormat::Json
    } else {
        args.format
    };
    let build = |k: usize| -> String {
        build_list_output(
            &page[..k],
            total_matched,
            args.offset,
            args.limit,
            args.sort,
            &filter_desc,
            k < page.len(),
            format,
            for_humans,
        )
    };

    // Longest prefix fitting the budget (output length is non-decreasing in k).
    let (mut lo, mut hi) = (0usize, page.len());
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

impl ListEntry {
    fn new(
        info: &SessionInfo,
        active_at: DateTime<Utc>,
        active_source: &'static str,
        jsonl_bytes: Option<u64>,
        home: Option<&Path>,
    ) -> Self {
        let title_raw = info.title.as_deref().unwrap_or("(no title)");
        let title_flat = flatten_ws(title_raw);
        let title_short = head_chars(&title_flat, 40);
        let dir_raw = info.working_dir.as_deref().unwrap_or("");
        let dir_disp = if dir_raw.is_empty() {
            "-".to_string()
        } else {
            short_dir(&abbreviate_home(dir_raw, home), 40)
        };
        let active_local = active_at
            .with_timezone(&Local)
            .format("%m-%d %H:%M")
            .to_string();
        let text_cells = vec![
            info.id
                .as_str()
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect(),
            active_local,
            info.origin.as_str().to_string(),
            human_size(jsonl_bytes),
            title_short,
            dir_disp,
        ];

        let title_json = info
            .title
            .as_deref()
            .map(|t| truncate_field(t, 2000, None).0);
        let dir_json = info
            .working_dir
            .as_deref()
            .map(|d| truncate_field(d, 2000, None).0);
        let val = serde_json::json!({
            "session_id": info.id.as_str(),
            "title": title_json,
            "origin": info.origin.as_str(),
            "parent_id": info.parent_id.as_ref().map(|p| p.as_str()),
            "working_dir": dir_json,
            "model_key": info.model_key,
            "created_at": info.created_at.to_rfc3339(),
            "updated_at": info.updated_at.to_rfc3339(),
            "active_at": active_at.to_rfc3339(),
            "active_source": active_source,
            "jsonl_bytes": jsonl_bytes,
        });
        let json_str = serde_json::to_string(&val).unwrap_or_else(|_| "{}".into());
        Self {
            text_cells,
            json_str,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_list_output(
    selected: &[ListEntry],
    total_matched: usize,
    offset: usize,
    limit: usize,
    sort: SortBy,
    filter_desc: &str,
    truncated_by_budget: bool,
    format: super::TextJsonFormat,
    for_humans: bool,
) -> String {
    let returned = selected.len();
    let showing = if returned == 0 {
        "0..0".to_string()
    } else {
        format!("{}..{}", offset + 1, offset + returned)
    };
    match format {
        super::TextJsonFormat::Json => {
            let elems: Vec<&str> = selected.iter().map(|e| e.json_str.as_str()).collect();
            format!(
                "{{\"total_matched\":{total_matched},\"offset\":{offset},\"limit\":{limit},\"returned\":{returned},\"truncated_by_budget\":{truncated_by_budget},\"sessions\":[{}]}}\n",
                elems.join(",")
            )
        }
        super::TextJsonFormat::Text => {
            let summary = format!(
                "summary showing={showing} total_matched={total_matched} returned={returned} sort={} truncated_by_budget={truncated_by_budget}\n",
                sort.as_str()
            );
            if selected.is_empty() {
                let msg = if total_matched == 0 {
                    format!("No sessions matched ({filter_desc}).\n")
                } else {
                    format!("No sessions shown (offset={offset}, total_matched={total_matched}).\n")
                };
                return format!("{msg}{summary}");
            }
            let mut table = Table::new();
            table.set_header(vec![
                "SESSION ID",
                "ACTIVE",
                "ORIGIN",
                "SIZE",
                "TITLE",
                "DIR",
            ]);
            table.set_content_arrangement(ContentArrangement::Disabled);
            for e in selected {
                table.add_row(&e.text_cells);
            }
            let mut out = String::new();
            if for_humans {
                out.push_str(&table.to_string());
                out.push('\n');
            } else {
                table.load_preset(presets::NOTHING);
                for line in table.to_string().lines() {
                    out.push_str(line.trim_end());
                    out.push('\n');
                }
            }
            out.push_str(&summary);
            out
        }
    }
}

fn describe_filters(args: &ListArgs, dir: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(d) = dir {
        parts.push(format!("dir={}", head_chars(&flatten_ws(d), 120)));
    }
    if let Some(q) = &args.query {
        parts.push(format!("query={:?}", head_chars(&flatten_ws(q), 60)));
    }
    if !args.origin.is_empty() {
        let os: Vec<&str> = args
            .origin
            .iter()
            .map(|o| match o {
                OriginArg::User => "user",
                OriginArg::Channel => "channel",
                OriginArg::Cron => "cron",
                OriginArg::Ext => "ext",
                OriginArg::Subagent => "subagent",
            })
            .collect();
        parts.push(format!("origin={}", os.join(",")));
    }
    if let Some(p) = &args.parent {
        parts.push(format!("parent={}", head_chars(&flatten_ws(p), 120)));
    }
    if parts.is_empty() {
        parts.push("default non-subagent scope; -d filters working_dir".to_string());
    }
    parts.join(" ")
}

pub(crate) fn flatten_ws(s: &str) -> String {
    let clean: String = s
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect();
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn head_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn abbreviate_home(s: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return s.to_string();
    };
    let h = home.to_string_lossy();
    if !h.is_empty() && s == h.as_ref() {
        return "~".to_string();
    }
    if let Some(rest) = s.strip_prefix(h.as_ref()).filter(|r| r.starts_with('/')) {
        return format!("~{rest}");
    }
    s.to_string()
}

pub(crate) fn short_dir(s: &str, max_chars: usize) -> String {
    let flat = flatten_ws(s);
    if max_chars == 0 {
        return String::new();
    }
    let count = flat.chars().count();
    if count <= max_chars {
        return flat;
    }
    let skip = count - (max_chars - 1);
    let tail: String = flat.chars().skip(skip).collect();
    format!("…{tail}")
}

fn size_unit(b: u64, unit: u64, suffix: &str) -> String {
    let whole = b / unit;
    let tenths = (b % unit) * 10 / unit;
    if tenths == 0 {
        format!("{whole}{suffix}")
    } else {
        format!("{whole}.{tenths}{suffix}")
    }
}

pub(crate) fn human_size(bytes: Option<u64>) -> String {
    let Some(b) = bytes else {
        return "-".to_string();
    };
    if b < 1024 {
        format!("{b}B")
    } else if b < 1024 * 1024 {
        size_unit(b, 1024, "K")
    } else if b < 1024 * 1024 * 1024 {
        size_unit(b, 1024 * 1024, "M")
    } else {
        size_unit(b, 1024 * 1024 * 1024, "G")
    }
}

#[cfg(test)]
#[path = "list_test.rs"]
mod tests;
