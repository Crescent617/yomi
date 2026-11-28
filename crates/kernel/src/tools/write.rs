use crate::tools::{Tool, ToolExecCtx};
use crate::types::{KernelError, Result, ToolOutput};
use crate::utils::g_lock::{g_lock_timeout, DEFAULT_LOCK_TIMEOUT};
use crate::utils::path::expand_tilde;
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::AsyncWriteExt;

pub const WRITE_TOOL_NAME: &str = "write";

/// 只建新文件或追加：已存在的文件一律拒绝（要改内容走 edit，真要从头
/// 重写就先把旧文件删掉）——「盲覆盖」从根上不存在，也就不需要
/// 先读后写、修改时间对比这类防护。
#[derive(Default)]
pub struct WriteTool;

impl WriteTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        WRITE_TOOL_NAME
    }

    fn desc(&self) -> &'static str {
        "Write a file to the local filesystem. Creates a new file, or appends to an existing one with mode \"append\". Never overwrites: if the file already exists (and mode is not \"append\") the call fails — use edit to modify its content, or delete the file first if you really mean to replace it."
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "Relative to the working directory or absolute path"
                },
                "content": {
                    "type": "string",
                    "description": "The content to write to the file"
                },
                "mode": {
                    "type": "string",
                    "description": "Write mode: 'create' (default; fails if the file already exists) or 'append'",
                    "enum": ["create", "append"],
                    "default": "create"
                }
            },
            "required": ["file_path", "content"]
        })
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let file_path_str = args["file_path"]
            .as_str()
            .ok_or_else(|| KernelError::tool("Missing 'file_path' argument"))?;
        let content = args["content"]
            .as_str()
            .ok_or_else(|| KernelError::tool("Missing 'content' argument"))?;
        let mode = args["mode"].as_str().unwrap_or("create");
        let is_append = match mode {
            "create" => false,
            "append" => true,
            other => {
                return Ok(ToolOutput::error(format!(
                    "Invalid mode: {other}. Use \"create\" (default) or \"append\"."
                )))
            }
        };

        // Note: file_path is expected to be absolute from the agent
        // But we also support relative paths for convenience
        let path = expand_tilde(file_path_str);
        let path = if path.is_absolute() {
            path
        } else {
            ctx.working_dir.join(path)
        };

        tracing::debug!("Write: {} (mode: {})", path.display(), mode);

        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !tokio::fs::try_exists(parent).await? {
                tokio::fs::create_dir_all(parent).await?;
            }
        }

        // Write file: acquire lock to serialize concurrent tool calls
        let _guard = g_lock_timeout(path.to_string_lossy(), DEFAULT_LOCK_TIMEOUT).await?;

        // Existence check under the lock (no TOCTOU with a concurrent writer).
        let file_exists = tokio::fs::try_exists(&path).await?;

        // Create-only: refuse to replace an existing file. Explicit intent to
        // replace must go through edit (content-addressed) or a deliberate rm
        // first — a blind whole-file overwrite is never one tool call away.
        if file_exists && !is_append {
            return Ok(ToolOutput::error(format!(
                "File already exists: {file_path_str}. Use edit to modify it, or mode \"append\" to append; delete the file first if you really mean to replace it."
            )));
        }

        // Track file for checkpoint before modification (under lock to avoid stale backup)
        ctx.track_edit(&path).await;

        if is_append {
            let mut file = tokio::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)
                .await?;
            file.write_all(content.as_bytes()).await?;
            file.flush().await?;
        } else {
            // create_new：把 create-only 做成文件系统级原子操作——
            // g_lock 只挡得住本进程，挡不住外部同时写同一文件。
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        KernelError::tool(format!(
                            "File already exists: {file_path_str}. Use edit to modify it, or mode \"append\" to append; delete the file first if you really mean to replace it."
                        ))
                    } else {
                        KernelError::from(e)
                    }
                })?;
            file.write_all(content.as_bytes()).await?;
            file.flush().await?;
        }

        let op = if is_append && file_exists {
            "appended"
        } else {
            "created"
        };
        Ok(ToolOutput::text_with_summary(
            format!("File {op}: {file_path_str}"),
            "",
        ))
    }
}

#[cfg(test)]
#[path = "write_test.rs"]
mod tests;
