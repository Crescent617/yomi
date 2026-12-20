//! `yomi session cat` — read a window of a session's logical message log by `seq`.

use super::transcript::{
    load, render_cat, transcript_path, CatOptions, MsgKind, OutFormat, Transcript, WindowSpec,
};
use super::{non_blank, parse_item_bytes, parse_max_bytes, pos_usize, usage_err};
use crate::args::GlobalArgs;
use anyhow::Result;
use std::io::Write as _;
use std::path::Path;

#[derive(Debug, Clone, clap::Args)]
#[command(group = clap::ArgGroup::new("range").args(["tail", "from", "around"]).multiple(false))]
pub struct CatArgs {
    /// Session ID (defaults to directory's last-session pointer)
    #[arg(value_name = "SESSION_ID")]
    pub session_id: Option<String>,

    /// Last N messages (default 30)
    #[arg(long, value_parser = pos_usize)]
    pub tail: Option<usize>,

    /// First seq of range (>= 1)
    #[arg(long, value_parser = pos_usize)]
    pub from: Option<usize>,

    /// Last seq of range (requires --from)
    #[arg(long, requires = "from", value_parser = pos_usize)]
    pub to: Option<usize>,

    /// Anchor seq to center on
    #[arg(long, value_parser = pos_usize)]
    pub around: Option<usize>,

    /// Messages before/after --around (default 3)
    #[arg(long, requires = "around", value_parser = clap::value_parser!(usize))]
    pub context: Option<usize>,

    /// Roles to include (repeatable; default user/steer/interrupted/assistant plus tool with --tools)
    #[arg(long = "role", value_enum)]
    pub roles: Vec<MsgKind>,

    /// Include tool messages and tool fields
    #[arg(long)]
    pub tools: bool,

    /// Include thinking blocks and search them
    #[arg(long)]
    pub verbose: bool,

    /// Keep only messages matching this substring (case-insensitive)
    #[arg(long, value_parser = non_blank)]
    pub grep: Option<String>,

    /// Total output byte budget (0 = unlimited, otherwise >= 2000)
    #[arg(long, default_value = "12000", value_parser = parse_max_bytes)]
    pub max_bytes: usize,

    /// Per-item text/result byte cap (0 = unlimited, otherwise >= 100)
    #[arg(long, default_value = "2000", value_parser = parse_item_bytes)]
    pub item_bytes: usize,

    /// Output format
    #[arg(long, value_enum, default_value = "text", conflicts_with = "json")]
    pub format: OutFormat,

    /// Shortcut for --format json
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
}

pub(crate) fn resolve_window(args: &CatArgs) -> std::result::Result<WindowSpec, clap::Error> {
    if let (Some(f), Some(t)) = (args.from, args.to) {
        if f > t {
            return Err(usage_err(format!("--from ({f}) must be <= --to ({t})")));
        }
    }
    Ok(if let Some(n) = args.tail {
        WindowSpec::Tail(n)
    } else if let Some(f) = args.from {
        WindowSpec::Range {
            from: f,
            to: args.to,
        }
    } else if let Some(s) = args.around {
        WindowSpec::Around {
            seq: s,
            context: args.context.unwrap_or(3),
        }
    } else {
        WindowSpec::Tail(30)
    })
}

pub async fn run(global: &GlobalArgs, args: CatArgs) -> Result<()> {
    let window = resolve_window(&args).unwrap_or_else(|e| e.exit());
    let data_dir = crate::utils::data_dir(global)?;
    let session_id = super::resolve_session_id(global, args.session_id.clone()).await?;
    let out = run_with(&data_dir, &session_id, window, &args).await?;
    print!("{out}");
    std::io::stdout().flush()?;
    Ok(())
}

pub(crate) async fn run_with(
    data_dir: &Path,
    session_id: &str,
    window: WindowSpec,
    args: &CatArgs,
) -> Result<String> {
    let path = transcript_path(data_dir, session_id);
    let jsonl_exists = path.is_file();
    let ro_store = kernel::storage::open_read_only_session_store(data_dir)
        .await
        .ok();
    let info =
        super::ensure_session_exists(data_dir, session_id, jsonl_exists, ro_store.as_deref())
            .await?;
    let t = if jsonl_exists {
        load(data_dir, session_id)?
    } else {
        Transcript {
            items: Vec::new(),
            total: 0,
            unparsed_count: 0,
            jsonl_bytes: 0,
        }
    };
    let opts = CatOptions {
        window,
        roles: args.roles.clone(),
        tools: args.tools,
        verbose: args.verbose,
        grep: args.grep.clone(),
        max_bytes: args.max_bytes,
        item_bytes: args.item_bytes,
        format: if args.json {
            OutFormat::Json
        } else {
            args.format
        },
    };
    let title = info.and_then(|i| i.title);
    Ok(render_cat(session_id, title.as_deref(), &t, &opts))
}

#[cfg(test)]
#[path = "cat_test.rs"]
mod tests;
