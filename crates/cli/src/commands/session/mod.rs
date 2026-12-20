//! Session subcommands: local read-only readers and daemon control commands.

use crate::args::GlobalArgs;
use anyhow::{Context, Result};
use kernel::storage::SessionInfo;
use kernel::types::SessionId;
use std::path::{Path, PathBuf};

pub mod btw;
pub mod cancel;
pub mod cat;
pub mod ctx;
pub mod list;
pub mod mailbox;
pub mod search;
pub mod send;
pub mod transcript;
pub mod wait;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TextJsonFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OriginArg {
    User,
    Channel,
    Cron,
    Ext,
    Subagent,
}

impl From<OriginArg> for kernel::storage::SessionOrigin {
    fn from(o: OriginArg) -> Self {
        match o {
            OriginArg::User => Self::User,
            OriginArg::Channel => Self::Channel,
            OriginArg::Cron => Self::Cron,
            OriginArg::Ext => Self::Ext,
            OriginArg::Subagent => Self::Subagent,
        }
    }
}

pub(crate) fn non_blank(s: &str) -> std::result::Result<String, String> {
    if s.trim().is_empty() {
        Err("must not be empty or whitespace".to_string())
    } else {
        Ok(s.to_string())
    }
}

pub(crate) fn parse_max_bytes(s: &str) -> std::result::Result<usize, String> {
    let n: usize = s.parse().map_err(|_| "expected integer".to_string())?;
    if n == 0 || n >= 2000 {
        Ok(n)
    } else {
        Err("must be 0 (unlimited) or >= 2000".to_string())
    }
}

pub(crate) fn parse_item_bytes(s: &str) -> std::result::Result<usize, String> {
    let n: usize = s.parse().map_err(|_| "expected integer".to_string())?;
    if n == 0 || n >= 100 {
        Ok(n)
    } else {
        Err("must be 0 (unlimited) or >= 100".to_string())
    }
}

pub(crate) fn pos_usize(s: &str) -> std::result::Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| "expected positive integer".to_string())?;
    if n >= 1 {
        Ok(n)
    } else {
        Err("must be >= 1".to_string())
    }
}

fn ranged_usize(s: &str, min: usize, max: usize) -> std::result::Result<usize, String> {
    let n: usize = s.parse().map_err(|_| "expected integer".to_string())?;
    if (min..=max).contains(&n) {
        Ok(n)
    } else {
        Err(format!("must be in {min}..={max}"))
    }
}

pub(crate) fn limit_1000(s: &str) -> std::result::Result<usize, String> {
    ranged_usize(s, 1, 1000)
}

pub(crate) fn limit_100(s: &str) -> std::result::Result<usize, String> {
    ranged_usize(s, 1, 100)
}

pub(crate) fn limit_50(s: &str) -> std::result::Result<usize, String> {
    ranged_usize(s, 1, 50)
}

pub(crate) fn usage_err(msg: impl Into<String>) -> clap::Error {
    clap::Error::raw(clap::error::ErrorKind::InvalidValue, msg.into())
}

/// Resolve the working directory used to look up the last-session pointer.
pub(crate) fn resolve_lookup_dir(global: &GlobalArgs) -> Result<PathBuf> {
    let raw = match &global.dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    Ok(raw.canonicalize().unwrap_or(raw))
}

/// Resolve session ID from explicit arg or directory's last-session pointer (read-only).
pub async fn resolve_session_id(global: &GlobalArgs, session: Option<String>) -> Result<String> {
    if let Some(id) = session {
        return Ok(id);
    }
    let data_dir = crate::utils::data_dir(global)?;
    let dir = resolve_lookup_dir(global)?;
    resolve_session_id_in(&data_dir, &dir, None).await
}

pub(crate) async fn resolve_session_id_in(
    data_dir: &Path,
    dir: &Path,
    session: Option<String>,
) -> Result<String> {
    match session {
        Some(id) => Ok(id),
        None => {
            let app_storage = crate::storage::AppStorage::new_read_only(data_dir);
            let entry = app_storage.load_session(dir).await?.with_context(|| {
                format!(
                    "No recent session pointer for directory {}. Pass a session id (positional for `cat`, -s/--session for others) or run `yomi session list -d {}`",
                    dir.display(),
                    dir.display()
                )
            })?;
            Ok(entry.session_id)
        }
    }
}

/// Check session existence per contract; returns metadata if present in db.
///
/// When a read-only store handle is supplied, database query errors are surfaced (not
/// misreported as "session not found") unless the JSONL transcript itself exists.
pub(crate) async fn ensure_session_exists(
    data_dir: &Path,
    session_id: &str,
    jsonl_exists: bool,
    ro_store: Option<&dyn kernel::storage::SessionStore>,
) -> Result<Option<SessionInfo>> {
    let not_found = || {
        anyhow::anyhow!(
            "session not found: {session_id} (use `yomi session list` or `yomi session search` to find a session id)"
        )
    };
    match ro_store {
        Some(store) => match store.get(&SessionId::from(session_id)).await {
            Ok(info) => {
                if !jsonl_exists && info.is_none() {
                    return Err(not_found());
                }
                Ok(info)
            }
            Err(e) => {
                if jsonl_exists {
                    Ok(None)
                } else {
                    Err(e).with_context(|| {
                        format!("failed to query session database for {session_id}")
                    })
                }
            }
        },
        None => {
            if !jsonl_exists {
                let db_path = data_dir.join("yomi.db");
                if db_path.is_file() {
                    anyhow::bail!(
                        "session database {} exists but cannot be opened read-only",
                        db_path.display()
                    );
                }
                return Err(not_found());
            }
            Ok(None)
        }
    }
}

/// Equivalent string forms of a directory filter: lexical component-normalized and
/// canonicalized (when it exists on disk). Does not fail if the directory was deleted.
pub(crate) fn dir_match_variants(dir: &Path) -> Vec<String> {
    fn push(out: &mut Vec<String>, p: &Path) {
        let s = p.to_string_lossy().to_string();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    let mut out: Vec<String> = Vec::new();
    let lexical: PathBuf = dir.components().collect();
    push(&mut out, &lexical);
    if let Ok(canon) = dir.canonicalize() {
        push(&mut out, &canon);
    }
    if out.is_empty() {
        push(&mut out, dir);
    }
    out
}
