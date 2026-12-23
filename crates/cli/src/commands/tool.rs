//! `yomi tool call` — 代表 session 在 Agent 循环外执行单次工具调用，
//! code mode 的编排面（见 `docs/design/code-mode.md` 最小集）。
//!
//! Session 绑定 fail-closed：`--session` 或 `$YOMI_SESSION_ID` 必须
//! 其一存在（后者由 shell 工具注入，嵌套调用零配置）。`$YOMI_PARENT_
//! TOOL_CALL_ID`（shell 工具注入）原样带回，daemon 据此把嵌套调用
//! 挂到外层调用的事件下。
//!
//! 输出两种格式（`--format`）：
//! - `text`（默认）：stdout 原样吐工具输出，exit code 表成败
//!   （0 ok / 1 工具错误 / 2 权限拒绝 / 3 输出截断 / 4 调用不成立），
//!   失败原因走 stderr——Unix CLI 惯例，管道友好；
//! - `json`：完整信封（`ok/output_text/output_json/output_image/
//!   truncated/full_output_path/error_kind/error/input_schema`），
//!   脚本编排用；stdout 恰为 JSON 时 `output_json` 是解析结果，
//!   截断时为 null（半截 JSON 是静默数据损坏）。
//!
//! 内层截断预算 1 MiB（程序可见，超出保留首尾 + 全文落盘），比模型
//! 直调工具的预算宽——对程序截断是数据损坏，对模型只是省 context。

use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use kernel::kernel::tool_call::ToolCallEnvelope;
use kernel::wire::ReqMethod;

#[derive(Subcommand)]
pub enum ToolArgs {
    /// 代表 session 执行单次工具调用
    Call(CallArgs),
}

#[derive(Args)]
pub struct CallArgs {
    /// 工具名（registry 里的名字，如 `read`、`memory.recall`、
    /// `mcp.<server>.<tool>`）
    name: String,
    /// JSON 参数（缺省 `{}`）
    #[arg(default_value = "{}")]
    args: String,
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
    /// Session id（缺省 `$YOMI_SESSION_ID`；两者皆无则报错——
    /// 不绑定 session 的工具调用不存在）
    #[arg(long, short)]
    session: Option<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

/// 与 text 模式 stderr 提示共用的退出码语义（文档与实现同一份真值）。
mod exit_code {
    pub const OK: i32 = 0;
    pub const TOOL_ERROR: i32 = 1;
    pub const DENIED: i32 = 2;
    pub const TRUNCATED: i32 = 3;
    pub const USAGE: i32 = 4;
}

pub async fn run(args: ToolArgs) -> Result<()> {
    match args {
        ToolArgs::Call(call) => run_call(call).await,
    }
}

async fn run_call(args: CallArgs) -> Result<()> {
    let session = match args
        .session
        .or_else(|| std::env::var("YOMI_SESSION_ID").ok())
    {
        Some(s) if !s.is_empty() => s,
        _ => {
            eprintln!(
                "yomi tool call: no session (--session or $YOMI_SESSION_ID); \
                 nested calls only work inside a yomi shell tool run"
            );
            std::process::exit(exit_code::USAGE);
        }
    };
    let arguments: serde_json::Value = match serde_json::from_str(&args.args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("yomi tool call: ARGS is not valid JSON: {e}");
            std::process::exit(exit_code::USAGE);
        }
    };
    let parent_tool_call_id = std::env::var("YOMI_PARENT_TOOL_CALL_ID").ok();

    let kernel = match crate::daemon::connect_strict().await {
        Ok(k) => k,
        Err(e) => {
            eprintln!("yomi tool call: cannot reach daemon: {e:#}");
            std::process::exit(exit_code::USAGE);
        }
    };
    // RPC 层失败（session 不存在、工具名未知、daemon 不可达）是「调用
    // 不成立」——exit 4，与信封里的执行失败（exit 1/2）区分开。
    let value = match kernel
        .call(ReqMethod::ToolCall {
            session_id: session,
            name: args.name,
            arguments,
            parent_tool_call_id,
        })
        .await
    {
        Ok(v) => v,
        Err(e) => {
            eprintln!("yomi tool call: RPC failed: {e:#}");
            std::process::exit(exit_code::USAGE);
        }
    };
    let envelope: ToolCallEnvelope = match serde_json::from_value(value) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("yomi tool call: unexpected envelope shape: {e}");
            std::process::exit(exit_code::USAGE);
        }
    };

    let code = finish(&envelope, args.format);
    std::process::exit(code);
}

/// 按格式投影信封并给出退出码。JSON 模式也遵守退出码——程序先看
/// exit code 再看 envelope，两者不冲突。
fn finish(envelope: &ToolCallEnvelope, format: OutputFormat) -> i32 {
    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(envelope).expect("envelope serializes")
            );
        }
        OutputFormat::Text => {
            if !envelope.output_text.is_empty() {
                // 管道契约是「stdout 原样输出」：print 直写，仅在缺尾
                // 换行时补一个——println 会给无尾换行的输出静默添字符、
                // 给有尾换行的加成双换行，checksum/重定向类场景是数据失真。
                print!("{}", envelope.output_text);
                if !envelope.output_text.ends_with('\n') {
                    println!();
                }
            }
            if let Some(image) = &envelope.output_image {
                eprintln!("[image: {}]", image.path);
            }
        }
    }
    if envelope.ok {
        if envelope.truncated {
            // 截断是成功但部分：exit 3 让 `$? -eq 0` 的管道把「不完整
            // 输出」当失败处理；stderr 给全文指针。
            if let Some(path) = &envelope.full_output_path {
                eprintln!("[output truncated, full output at {path}]");
            }
            return exit_code::TRUNCATED;
        }
        return exit_code::OK;
    }
    let code = match envelope.error_kind.as_deref() {
        Some("denied") => exit_code::DENIED,
        _ => exit_code::TOOL_ERROR,
    };
    let detail = envelope
        .error
        .as_deref()
        .unwrap_or("tool call failed without detail");
    if matches!(format, OutputFormat::Text) {
        eprintln!("{detail}");
    }
    code
}
