use crate::tools::helper::get_mtimes_concurrent;
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{KernelError, Result, ToolOutput};
use crate::utils::grep_engine::{search, SearchMode, SearchOutcome, SearchParams};
use crate::utils::grep_output::GrepResult;
use crate::utils::path::expand_tilde;
use async_trait::async_trait;
use serde_json::Value;

use std::fmt::Write;
use std::path::PathBuf;
use std::time::Duration;

pub const GREP_TOOL_NAME: &str = "grep";
pub const DEFAULT_GREP_MAX_FILES: usize = 50_000;
pub const DEFAULT_GREP_MAX_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_HEAD_LIMIT: usize = 250;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const TRUNCATED_MSG: &str =
    "\n\n(Results are truncated. Consider using a more specific pattern or increase limit.)";

pub struct GrepTool {
    max_files: usize,
    max_bytes: u64,
}

impl Default for GrepTool {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_GREP_MAX_FILES,
            max_bytes: DEFAULT_GREP_MAX_BYTES,
        }
    }
}

impl GrepTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure candidate file count / total byte limits (0 disables that limit).
    pub const fn with_limits(max_files: usize, max_bytes: u64) -> Self {
        Self {
            max_files,
            max_bytes,
        }
    }
}

impl GrepTool {
    /// Parse glob patterns - split on spaces but preserve patterns with braces
    fn parse_glob_patterns(glob: &str) -> Vec<String> {
        let mut patterns = Vec::new();
        let raw_patterns: Vec<&str> = glob.split_whitespace().collect();

        for raw_pattern in raw_patterns {
            // If pattern contains braces, don't split further
            if raw_pattern.contains('{') && raw_pattern.contains('}') {
                patterns.push(raw_pattern.to_string());
            } else {
                // Split on commas for patterns without braces
                patterns.extend(
                    raw_pattern
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string()),
                );
            }
        }

        patterns.into_iter().filter(|s| !s.is_empty()).collect()
    }

    /// Apply offset and limit to a collection of items
    fn apply_pagination<T>(items: &[T], limit: usize, offset: usize) -> (Vec<T>, bool)
    where
        T: Clone,
    {
        let skip = offset.min(items.len());
        let take = if limit == 0 {
            items.len() - skip
        } else {
            (items.len() - skip).min(limit)
        };

        let was_truncated = items.len() - skip > limit && limit > 0;
        let limited: Vec<T> = items.iter().skip(skip).take(take).cloned().collect();

        (limited, was_truncated)
    }

    /// Get file modification time in milliseconds since epoch
    /// Format `filename` output with sorting by mtime
    async fn format_files_output(
        &self,
        files: Vec<PathBuf>,
        limit: usize,
        offset: usize,
        working_dir: &std::path::Path,
    ) -> String {
        if files.is_empty() {
            return "No files found".to_string();
        }

        // Parse file paths and get modification times concurrently with limited concurrency
        // to avoid file descriptor exhaustion when there are many matches
        let mut files_with_mtime: Vec<(PathBuf, u64)> = get_mtimes_concurrent(files, None).await;

        // Sort by mtime descending (newest first), then by path ascending as tiebreaker
        files_with_mtime.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        // Convert to relative paths
        let sorted_paths: Vec<String> = files_with_mtime
            .into_iter()
            .map(|(path, _)| {
                path.strip_prefix(working_dir).map_or_else(
                    |_| path.to_string_lossy().to_string(),
                    |p| p.to_string_lossy().to_string(),
                )
            })
            .collect();

        // Apply offset and limit
        let (limited, was_truncated) = Self::apply_pagination(&sorted_paths, limit, offset);

        let mut result = if limited.is_empty() {
            "No files found".to_string()
        } else {
            limited.join("\n")
        };

        if was_truncated {
            result.push_str(TRUNCATED_MSG);
        }

        result
    }

    /// Format count output with pagination
    fn format_count_output(counts: &[(PathBuf, usize)], limit: usize, offset: usize) -> String {
        if counts.is_empty() {
            return "No matches found".to_string();
        }

        let total_matches: usize = counts.iter().map(|(_, n)| n).sum();
        let file_count = counts.len();

        let lines: Vec<String> = counts
            .iter()
            .map(|(path, n)| format!("{}:{n}", path.display()))
            .collect();

        // Apply offset and limit
        let (limited, was_truncated) = Self::apply_pagination(&lines, limit, offset);

        let mut result = limited.join("\n");

        write!(
            result,
            "\n\nFound {total_matches} total {} across {file_count} {}",
            if total_matches == 1 {
                "occurrence"
            } else {
                "occurrences"
            },
            if file_count == 1 { "file" } else { "files" }
        )
        .unwrap();

        if was_truncated {
            result.push_str(TRUNCATED_MSG);
        }

        result
    }

    /// Process content mode output
    /// Returns formatted output and the list of files that were displayed
    fn process_content_output(
        parsed: &GrepResult,
        limit: usize,
        offset: usize,
        show_line_numbers: bool,
    ) -> (String, Vec<PathBuf>) {
        if parsed.is_empty() {
            return ("No matches found".to_string(), Vec::new());
        }

        let was_truncated = parsed.paginate(limit, offset).1;
        let mut result = parsed.format_paginated(limit, offset, show_line_numbers);

        if was_truncated {
            result.push_str(TRUNCATED_MSG);
        }

        (result, parsed.unique_files_paginated(limit, offset))
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &'static str {
        GREP_TOOL_NAME
    }

    fn desc(&self) -> &'static str {
        "Search file contents using regex patterns. Supports various output modes, context lines, and file filtering. Respects .gitignore by default. Always searches hidden files. Use this tool for searching file contents; do not use grep in shell commands. Returns a newline-separated string: matching lines ('content' mode), file paths ('filename' default), or per-file counts as `path:N` lines plus a 'Found N total occurrences' footer ('count' mode)."
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "The regular expression pattern to search for in file contents"
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search in. Defaults to current working directory."
                },
                "glob": {
                    "type": "string",
                    "description": "Glob pattern to filter files (e.g., '*.js', '*.{ts,tsx}') - maps to rg --glob"
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "filename", "count"],
                    "description": "Output mode: 'content' shows matching lines, 'filename' shows file paths, 'count' shows match counts. Defaults to 'filename'."
                },
                "-B": {
                    "type": "integer",
                    "description": "Number of lines to show before each match (rg -B). Requires output_mode: 'content', ignored otherwise."
                },
                "-A": {
                    "type": "integer",
                    "description": "Number of lines to show after each match (rg -A). Requires output_mode: 'content', ignored otherwise."
                },
                "-C": {
                    "type": "integer",
                    "description": "Alias for context."
                },
                "context": {
                    "type": "integer",
                    "description": "Number of lines to show before and after each match (rg -C). Requires output_mode: 'content', ignored otherwise."
                },
                "-n": {
                    "type": "boolean",
                    "description": "Show line numbers in output (rg -n). Requires output_mode: 'content', ignored otherwise. Defaults to true."
                },
                "-i": {
                    "type": "boolean",
                    "description": "Case insensitive search (rg -i)"
                },
                "type": {
                    "type": "string",
                    "description": "File type to search (rg --type). Common types: js, py, rust, go, java, etc."
                },
                "limit": {
                    "type": "integer",
                    "description": "Limit output to first N lines/entries. Defaults to 250 when unspecified. Pass 0 for unlimited."
                },
                "offset": {
                    "type": "integer",
                    "description": "Skip first N lines/entries before applying limit. Defaults to 0."
                },
                "multiline": {
                    "type": "boolean",
                    "description": "Enable multiline mode where . matches newlines and patterns can span lines (rg -U --multiline-dotall). Default: false."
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
        let glob_pattern = args["glob"].as_str();
        let file_type = args["type"].as_str();
        let output_mode = args["output_mode"].as_str().unwrap_or("filename");
        let context_before = args["-B"].as_u64().map_or(0, |n| n as usize);
        let context_after = args["-A"].as_u64().map_or(0, |n| n as usize);
        let context = args["-C"]
            .as_u64()
            .or_else(|| args["context"].as_u64())
            .map(|n| n as usize);
        let show_line_numbers = args["-n"].as_bool().unwrap_or(true);
        let case_insensitive = args["-i"].as_bool().unwrap_or(false);
        let limit = args["limit"].as_u64().map(|n| n as usize);
        let offset = args["offset"].as_u64().map_or(0, |n| n as usize);
        let multiline = args["multiline"].as_bool().unwrap_or(false);

        // Use context if specified (overrides -B/-A)
        let (ctx_before, ctx_after) = if let Some(c) = context {
            (c, c)
        } else {
            (context_before, context_after)
        };

        // Determine search path
        let search_path = match path {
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

        // Validate path exists
        if !tokio::fs::try_exists(&search_path).await? {
            return Ok(ToolOutput::error(format!(
                "Path does not exist: {}",
                path.unwrap_or(".")
            )));
        }

        let mode = match output_mode {
            "filename" => SearchMode::Files,
            "count" => SearchMode::Count,
            _ => SearchMode::Content,
        };
        let glob_patterns = Self::parse_glob_patterns(glob_pattern.unwrap_or(""));
        let pattern = pattern.to_string();
        let file_type = file_type.map(str::to_string);
        let deadline = std::time::Instant::now() + SEARCH_TIMEOUT;
        let max_files = self.max_files;
        let max_bytes = self.max_bytes;

        // 引擎是同步库：整体放进阻塞线程池，内部按截止时刻与取消令牌退出。
        let cancel = ctx.cancel_token.clone();
        let report = tokio::select! {
            biased;
            () = ctx.cancelled() => return Err(KernelError::cancelled("grep cancelled")),
            res = tokio::task::spawn_blocking(move || {
                let params = SearchParams {
                    pattern: &pattern,
                    case_insensitive,
                    multiline,
                    context_before: ctx_before,
                    context_after: ctx_after,
                    glob_patterns: &glob_patterns,
                    file_type: file_type.as_deref(),
                    max_files,
                    max_bytes,
                    deadline: Some(deadline),
                    cancel,
                };
                search(&search_path, mode, &params)
            }) => res
                .map_err(|e| KernelError::tool(format!("search thread failed: {e}")))?
                .map_err(|e| KernelError::tool(e.to_string()))?,
        };

        let limit = limit.unwrap_or(DEFAULT_HEAD_LIMIT);
        let mut response = match report.outcome {
            SearchOutcome::Files(files) => {
                self.format_files_output(files, limit, offset, &ctx.working_dir)
                    .await
            }
            SearchOutcome::Counts(counts) => Self::format_count_output(&counts, limit, offset),
            SearchOutcome::Content(parsed) => {
                let (response, _displayed_files) =
                    Self::process_content_output(&parsed, limit, offset, show_line_numbers);

                response
            }
        };
        if report.limit_reached {
            if !response.is_empty() {
                response.push_str("\n\n");
            }
            response.push_str(
                "Note: search stopped early after exceeding the configured scope limit \
                 (grep_max_files / grep_max_bytes); the results above are partial and the \
                 remaining files were NOT searched. Narrow \"path\" or add \"glob\" / \"type\" \
                 filters to search a smaller scope for complete results.",
            );
        }

        let stderr = report.file_errors.join("\n");
        Ok(ToolOutput::text_with_summary(response, &stderr))
    }
}

#[cfg(test)]
#[path = "grep_test.rs"]
mod tests;
