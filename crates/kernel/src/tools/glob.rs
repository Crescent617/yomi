use crate::tools::helper::get_mtimes_concurrent;
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{KernelError, Result, ToolOutput};
use crate::utils::path::expand_tilde;
use async_trait::async_trait;
use serde_json::Value;
use std::path::PathBuf;

pub const GLOB_TOOL_NAME: &str = "glob";
/// Default/display cap on returned matches.
pub const MAX_RESULTS: usize = 100;
/// Script-path hard cap on returned matches. The walk collects matches
/// before this cap applies, so this bounds the returned list (and its
/// sort), not walk memory — "unlimited" stays finite, not free.
pub const MAX_RESULTS_SCRIPT: usize = 100_000;

pub struct GlobTool;

impl Default for GlobTool {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobTool {
    pub fn new() -> Self {
        Self
    }

    /// Build glob matcher for pattern
    fn build_matcher(pattern: &str) -> Result<globset::GlobMatcher> {
        let glob = globset::Glob::new(pattern)
            .map_err(|e| KernelError::tool(format!("Invalid glob pattern '{pattern}': {e}")))?;

        Ok(glob.compile_matcher())
    }

    /// Search files using ignore crate with proper glob matching
    async fn search_files(
        &self,
        search_dir: PathBuf,
        pattern: String,
        include_ignored: bool,
        include_hidden: bool,
        limit: usize,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<PathBuf>> {
        let matcher = Self::build_matcher(&pattern)?;
        let walk_cancel = cancel.clone();

        let files = tokio::task::spawn_blocking(move || {
            let mut files = Vec::new();

            let walker = ignore::WalkBuilder::new(&search_dir)
                .standard_filters(!include_ignored)
                .hidden(!include_hidden)
                .follow_links(false)
                .filter_entry(move |e| {
                    if include_ignored {
                        true
                    } else {
                        !e.path().components().any(|c| {
                            let name = c.as_os_str();
                            name == ".git" || name == ".jj"
                        })
                    }
                })
                .build();

            for entry in walker {
                if walk_cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
                    break;
                }
                let Ok(entry) = entry else {
                    continue;
                };

                if let Some(file_type) = entry.file_type() {
                    if file_type.is_file() {
                        let path = entry.path();

                        // Apply glob pattern matching
                        // Get relative path from search_dir for matching
                        let relative_path = path
                            .strip_prefix(&search_dir)
                            .unwrap_or(path)
                            .to_string_lossy();

                        if !matcher.is_match(&*relative_path) {
                            continue;
                        }

                        files.push(path.to_path_buf());
                    }
                }
            }

            files
        })
        .await
        .map_err(|e| KernelError::tool(format!("search thread join error: {e}")))?;

        if cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Ok(Vec::new());
        }

        // Get modification times concurrently with limited concurrency
        // to avoid file descriptor exhaustion on large directories
        let mut files_with_mtime: Vec<(PathBuf, u64)> = get_mtimes_concurrent(files, None).await;

        // Sort by mtime descending (newest first), then by path for deterministic order
        files_with_mtime.sort_by(|a, b| {
            b.1.cmp(&a.1) // Descending by mtime
                .then_with(|| a.0.cmp(&b.0)) // Ascending by path as tiebreaker
        });

        // Limit results
        let result: Vec<PathBuf> = files_with_mtime
            .into_iter()
            .take(limit)
            .map(|(path, _)| path)
            .collect();

        Ok(result)
    }
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &'static str {
        GLOB_TOOL_NAME
    }

    fn desc(&self) -> &'static str {
        "Find files matching a glob pattern (e.g. '**/*.rs', 'src/**/*.ts'). Respects .gitignore by default. Default output: newline-separated paths relative to cwd under a 'Found N files' header, with a truncation note when applicable. limit caps results (0 = unlimited, hard cap 100000). Nested `yomi tool call` instead returns JSON {\"files\": [absolute paths], \"total\": N, \"truncated\": bool}, unlimited by default."
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "The glob pattern to match files against (e.g., '**/*.rs', 'src/**/*.ts')"
                },
                "path": {
                    "type": "string",
                    "description": "The directory to search in. If not specified, the current working directory will be used."
                },
                "include_ignored": {
                    "type": "boolean",
                    "description": "Whether to include files ignored by .gitignore. Default: false"
                },
                "include_hidden": {
                    "type": "boolean",
                    "description": "Whether to include hidden files (starting with .). Default: true"
                },
                "limit": {
                    "type": "integer",
                    "description": "Max results to return (default 100). 0 = unlimited"
                }
            },
            "required": ["pattern"]
        })
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| KernelError::tool("Missing 'pattern' argument"))?;
        let path = args["path"].as_str();
        let include_ignored = args["include_ignored"].as_bool().unwrap_or(false);
        let include_hidden = args["include_hidden"].as_bool().unwrap_or(true);

        // Determine search directory
        let search_dir = match path {
            Some(p) => {
                let p = expand_tilde(p);
                if p.is_absolute() {
                    p
                } else {
                    ctx.working_dir.join(p)
                }
            }
            None => ctx.working_dir.clone(),
        };

        // Validate directory exists
        if !tokio::fs::try_exists(&search_dir).await? {
            return Ok(ToolOutput::error(format!(
                "Directory does not exist: {}",
                path.unwrap_or(".")
            )));
        }

        if !tokio::fs::metadata(&search_dir).await?.is_dir() {
            return Ok(ToolOutput::error(format!(
                "Path is not a directory: {}",
                path.unwrap_or(".")
            )));
        }

        tracing::debug!(
            "Glob: searching for '{}' in {}",
            pattern,
            search_dir.display()
        );

        let limit_arg = args["limit"].as_u64().map(|n| n as usize);

        // Fetch one extra so `truncated` means "more exist", not "hit the cap
        // exactly" — a false positive when matches == cap is a silent lie to
        // the caller either way.
        let (cap, extra) = match (ctx.for_script, limit_arg) {
            // Script path: limit=0/absent → unlimited (hard cap), absolute paths.
            (true, Some(0)) | (true, None) => (MAX_RESULTS_SCRIPT, 1),
            (true, Some(n)) => (n.min(MAX_RESULTS_SCRIPT), 1),
            // Display path: preserve the historical 100 default.
            (false, None) => (MAX_RESULTS, 1),
            (false, Some(0)) => (MAX_RESULTS_SCRIPT, 1),
            (false, Some(n)) => (n.max(1), 1),
        };
        let fetch = cap.saturating_add(extra);

        // Search files using ignore crate
        let mut files = tokio::select! {
            biased;
            () = ctx.cancelled() => return Err(KernelError::cancelled("glob cancelled")),
            res = self.search_files(
                search_dir,
                pattern.to_string(),
                include_ignored,
                include_hidden,
                fetch,
                ctx.cancel_token.clone(),
            ) => res?,
        };

        let truncated = files.len() > cap;
        if truncated {
            files.truncate(cap);
        }
        let total_files = files.len();

        if ctx.for_script {
            let files: Vec<String> = files
                .into_iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            return Ok(ToolOutput::text(
                serde_json::json!({
                    "files": files,
                    "total": total_files,
                    "truncated": truncated,
                })
                .to_string(),
            ));
        }

        // Convert to relative paths
        let filenames: Vec<String> = files
            .into_iter()
            .map(|path| {
                path.strip_prefix(&ctx.working_dir).map_or_else(
                    |_| path.to_string_lossy().to_string(),
                    |p| p.to_string_lossy().to_string(),
                )
            })
            .collect();

        // Build response
        let mut response = if filenames.is_empty() {
            "No files found".to_string()
        } else {
            filenames.join("\n")
        };

        if truncated {
            response.push_str(
                "\n\n(Results are truncated. Consider using a more specific path or pattern.)",
            );
        }

        let summary = if filenames.is_empty() {
            String::new()
        } else {
            format!(
                "Found {} file{}",
                total_files,
                if total_files == 1 { "" } else { "s" }
            )
        };

        Ok(ToolOutput::text_with_summary(response, &summary))
    }
}

#[cfg(test)]
#[path = "glob_test.rs"]
mod tests;
