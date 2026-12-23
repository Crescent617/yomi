//! run_code 工具：Python 编排的专属入口。
//!
//! 2026-12 拆分背景：python 编排能力原以 `interpreter=python` 参数寄居
//! shell 工具，评审结论是「编排段常驻最高频工具 desc」不划算——shell
//! desc 因此常年背着 ~700 字符的编排文案，而多数调用根本用不到。拆出
//! 独立工具后：shell desc 回到纯命令执行，编排判据与 sdk 说明由本工具
//! 自带 desc 承载（一次性，用到才看）。执行层零分叉：本工具组合
//! [`ShellTool`] 的 `exec_python` 管线（snippet + sdk 注入 +
//! sync/background/截断），权限定级与 shell 一致（resolver 同一条
//! dangerous-pattern 扫描，只是文本取自 `source`）。

use super::shell::{ShellTool, SYNC_DEFAULT_LIFETIME};
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{KernelError, Result, ToolOutput};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::LazyLock;

pub const RUN_CODE_TOOL_NAME: &str = "run_code";

pub struct RunCodeTool {
    shell: ShellTool,
}

impl RunCodeTool {
    /// 复用已有 ShellTool 实例（共享其 ctx：data_dir / input_bus /
    /// background_tasks），执行层零重复建设。
    pub fn new(shell: ShellTool) -> Self {
        Self { shell }
    }
}

static DESC: LazyLock<String> = LazyLock::new(|| {
    format!(
        concat!(
            "Run Python source with the session's registry tools pre-injected as tools.<name>(**kwargs) — no import needed (`from yomi import tools` also works). ",
            "Use for batch orchestration that would need many tool calls: loops over files, multi-hop data flows, filtering large outputs. For one or two quick calls, call the tools directly instead — wrapping tiny tasks in a script costs more than it saves.\n\n",
            "Each call returns the tool's parsed JSON output, or its raw text when the output is not JSON; invalid args raise with the tool's input_schema. Wide independent fan-out: tools.map(tools.<name>, [kwargs, ...], concurrency=4). The agent tool is blocked. ",
            "Runs on the system python (python3 on unix, python on Windows; source goes to a temp snippet file with the yomi sdk injected via PYTHONPATH). sync/background/timeout semantics are identical to the shell tool and the trust level is the same as shell — no sandbox. Full reference: `yomi doc code-mode`.",
            "{}",
        ),
        crate::tools::ASYNC_LAUNCH_GUIDE,
    )
});

#[async_trait]
impl Tool for RunCodeTool {
    fn name(&self) -> &'static str {
        RUN_CODE_TOOL_NAME
    }

    fn self_manages_truncation(&self) -> bool {
        // 与 shell 一致：输出走 run log + 预算截断，不经通用截断器。
        true
    }

    fn desc(&self) -> &str {
        DESC.as_str()
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "Python source to execute. Registry tools are pre-injected as tools.<name>(**kwargs); results come back as parsed JSON (or raw text for non-JSON output)."
                },
                "timeout": {
                    "type": "integer",
                    "description": format!(
                        "Maximum seconds the script may run before it is killed. Synchronous default {}s; background default: no limit.",
                        SYNC_DEFAULT_LIFETIME.as_secs(),
                    ),
                    "minimum": 1
                },
                "background": {
                    "type": "boolean",
                    "description": "Run in background. When true, returns immediately with a shell id, pid, and output file path. Output will be sent via notification when complete.",
                    "default": false
                }
            },
            "required": ["source"]
        })
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let source = args["source"]
            .as_str()
            .ok_or_else(|| KernelError::tool("Missing 'source' argument"))?;
        let timeout_secs = args["timeout"]
            .as_u64()
            .and_then(|s| if s > 0 { Some(s) } else { None });
        let background = args["background"].as_bool().unwrap_or(false);

        tracing::debug!(bytes = source.len(), "Executing run_code");
        self.shell
            .exec_python(source, timeout_secs, background, &ctx)
            .await
    }
}

#[cfg(test)]
#[path = "run_code_test.rs"]
mod tests;
