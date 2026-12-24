//! `yomi tool call` / `yomi tool serve` — 代表 session 在 Agent 循环外
//! 执行工具调用，code mode 的编排面（见 `docs/design/code-mode.md`
//! 最小集）。
//!
//! Session 绑定 fail-closed：`--session` 或 `$YOMI_SESSION_ID` 必须
//! 其一存在（后者由 shell 工具注入，嵌套调用零配置）。嵌套调用完全
//! 静默：不发事件、不落 transcript，结果只回调用方（2026-12-23 hrli
//! 拍板撤掉 parent 事件链，见 design 文档）。
//!
//! `call`：单次调用，输出两种格式（`--format`）：
//! - `text`（默认）：stdout 原样吐工具输出，exit code 表成败
//!   （0 ok / 1 工具错误 / 2 权限拒绝 / 3 输出截断 / 4 调用不成立），
//!   失败原因走 stderr——Unix CLI 惯例，管道友好；
//! - `json`：完整信封（`ok/output_text/output_json/output_image/
//!   truncated/full_output_path/error_kind/error/input_schema`），
//!   脚本编排用；stdout 恰为 JSON 时 `output_json` 是解析结果，
//!   截断时为 null（半截 JSON 是静默数据损坏）。
//!
//! `serve`：常驻模式，给编排 sdk 的透明加速通道用——stdin 逐行
//! JSON 请求（`{"name","arguments"}`）、stdout 逐行 JSON 信封，整条
//! 脚本复用一次进程与 wire 连接（顺序执行，逐请求握手由连接复用
//! 省掉）。EOF 即退出。协议即行 JSON：任何语言拿 subprocess + 管道
//! 都能用，不只 python sdk。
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
    /// 查询工具的输入 schema 与描述（编排脚本写主逻辑前查返回
    /// 形状；sdk 对应 tools.help(name)）
    Describe(DescribeArgs),
    /// 常驻模式：stdin 逐行 {"name","arguments"} 请求，stdout 逐行
    /// JSON 信封（编排 sdk 的连接复用通道，见模块头注释）
    Serve(ServeArgs),
}

#[derive(Args)]
pub struct DescribeArgs {
    /// 工具名（registry 里的名字）
    name: String,
    /// Session id（缺省 `$YOMI_SESSION_ID`；两者皆无则报错——
    /// registry 按 session 现场组装）
    #[arg(long, short)]
    session: Option<String>,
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

#[derive(Args)]
pub struct ServeArgs {
    /// Session id（缺省 `$YOMI_SESSION_ID`；两者皆无则报错——
    /// 不绑定 session 的工具调用不存在）
    #[arg(long, short)]
    session: Option<String>,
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
        ToolArgs::Describe(describe) => run_describe(describe).await,
        ToolArgs::Serve(serve) => run_serve(serve).await,
    }
}

async fn run_describe(args: DescribeArgs) -> Result<()> {
    let session = match args
        .session
        .or_else(|| std::env::var("YOMI_SESSION_ID").ok())
    {
        Some(s) if !s.is_empty() => s,
        _ => {
            eprintln!(
                "yomi tool describe: no session (--session or $YOMI_SESSION_ID); \
                 the registry is assembled per session"
            );
            std::process::exit(exit_code::USAGE);
        }
    };
    let kernel = crate::daemon::connect_strict().await?;
    let value = kernel
        .call(ReqMethod::ToolDescribe {
            session_id: session,
            name: args.name,
        })
        .await?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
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

/// 常驻模式主体：顺序读 stdin 行 → 执行 → 写 stdout 行（逐行 flush，
/// 请求/响应按行配对，客户端无需 request id）。EOF 正常退出 0。
async fn run_serve(args: ServeArgs) -> Result<()> {
    let session = match args
        .session
        .or_else(|| std::env::var("YOMI_SESSION_ID").ok())
    {
        Some(s) if !s.is_empty() => s,
        _ => {
            eprintln!(
                "yomi tool serve: no session (--session or $YOMI_SESSION_ID); \
                 serve only works inside a yomi shell tool run"
            );
            std::process::exit(exit_code::USAGE);
        }
    };
    let kernel = match crate::daemon::connect_strict().await {
        Ok(k) => k,
        Err(e) => {
            eprintln!("yomi tool serve: cannot reach daemon: {e:#}");
            std::process::exit(exit_code::USAGE);
        }
    };

    let stdin = tokio::io::stdin();
    let mut reader = tokio::io::BufReader::new(stdin);
    let mut stdout = tokio::io::stdout();
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            break; // EOF：编排脚本结束
        }
        let envelope = match parse_serve_request(line.trim()) {
            Ok((name, arguments)) => {
                match kernel
                    .call(ReqMethod::ToolCall {
                        session_id: session.clone(),
                        name,
                        arguments,
                    })
                    .await
                {
                    Ok(v) => serde_json::from_value::<ToolCallEnvelope>(v).unwrap_or_else(|e| {
                        serve_error_envelope(format!("unexpected envelope shape: {e}"), None)
                    }),
                    // 连接层失败（daemon 重启/断连）回独立 kind 的信封：
                    // sdk 据此丢弃通道走 subprocess 重连重试——瞬态传输
                    // 错误不得伪装成工具失败让脚本误终止。RemoteKernel
                    // 内部 ensure_connected 会对下次调用尝试重连。
                    Err(e) => serve_error_envelope(
                        format!("RPC failed: {e:#}"),
                        Some("rpc_unavailable".to_string()),
                    ),
                }
            }
            Err(e) => serve_error_envelope(e, None),
        };
        let out = serde_json::to_string(&envelope).expect("envelope serializes");
        stdout.write_all(out.as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
    }
    Ok(())
}

/// 解析一行 serve 请求为 (name, arguments)；行内 JSON 非法或缺 name
/// 返回错误文本（由调用方包进错误信封——每行必有一行响应，客户端
/// 按行配对才不会错位）。
fn parse_serve_request(line: &str) -> std::result::Result<(String, serde_json::Value), String> {
    if line.is_empty() {
        return Err("empty request line".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|e| format!("request is not valid JSON: {e}"))?;
    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "request missing \"name\"".to_string())?
        .to_string();
    let arguments = value
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    Ok((name, arguments))
}

fn serve_error_envelope(error: String, error_kind: Option<String>) -> ToolCallEnvelope {
    ToolCallEnvelope {
        ok: false,
        output_text: String::new(),
        output_json: None,
        output_image: None,
        truncated: false,
        full_output_path: None,
        // 协议错误（非 JSON / 缺 name）与连接层失败（daemon 重启）是
        // "error"；工具执行失败不会从这个入口出——daemon 侧的信封才
        // 代表真工具结果。
        error_kind: Some(error_kind.unwrap_or_else(|| "error".to_string())),
        error: Some(error),
        input_schema: None,
    }
}

#[cfg(test)]
#[path = "tool_test.rs"]
mod tests;
