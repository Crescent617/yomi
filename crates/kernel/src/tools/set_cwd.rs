//! `set_cwd` 工具：切换会话工作目录。状态存会话设置袋（唯一真源，
//! 无内存缓存，执行器每批现查）；按 `session_id` 分桶，subagent 天然
//! 隔离。

use crate::cwd::SessionCwds;
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{Result, ToolOutput};
use async_trait::async_trait;
use serde_json::{json, Value};

pub const SET_CWD_TOOL_NAME: &str = "set_cwd";

pub struct SetCwdTool {
    cwds: SessionCwds,
}

impl SetCwdTool {
    pub fn new(cwds: SessionCwds) -> Self {
        Self { cwds }
    }
}

#[async_trait]
impl Tool for SetCwdTool {
    fn name(&self) -> &'static str {
        SET_CWD_TOOL_NAME
    }

    fn desc(&self) -> &'static str {
        "Set the session working directory; shell commands and relative paths in file tools resolve against it. A relative `path` resolves against the current working directory."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Target directory: absolute, or relative to the current working directory."
                }
            },
            "required": ["path"]
        })
    }

    fn level(&self) -> Option<crate::permission::Level> {
        Some(crate::permission::Level::Safe)
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let raw = args["path"].as_str().unwrap_or_default().trim();
        if raw.is_empty() {
            return Ok(ToolOutput::error("path must be a non-empty directory path"));
        }
        let target = std::path::Path::new(raw);
        // 执行器保证 ctx.working_dir 是本会话当前工作目录（批内快照），
        // 相对 path 直接对它解析。
        let target = if target.is_absolute() {
            target.to_path_buf()
        } else {
            ctx.working_dir.join(target)
        };
        if !target.is_dir() {
            return Ok(ToolOutput::error(format!(
                "Not a directory: {}",
                target.display()
            )));
        }
        // 存物理路径（canonicalize）：`..`/`.` 与符号链接都收敛，模型看到的
        // pwd 与库内值一致（canonicalize 在 is_dir 成功后不会失败）。
        let target = target.canonicalize().unwrap_or(target);
        self.cwds.store(&ctx.session_id, target.clone()).await?;
        Ok(ToolOutput::text(format!(
            "Working directory set to {}.",
            target.display()
        )))
    }
}

#[cfg(test)]
#[path = "set_cwd_test.rs"]
mod tests;
