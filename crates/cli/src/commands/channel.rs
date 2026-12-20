//! `yomi channel` — 通道的运维入口：连接新通道、在群里开新 thread。

use crate::args::GlobalArgs;
use anyhow::Result;
use clap::{Parser, Subcommand};
use kernel::client::KernelApi;

#[derive(Parser)]
pub struct ChannelArgs {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    command: ChannelCommands,
}

#[derive(Subcommand)]
enum ChannelCommands {
    /// Connect a channel: scan a QR code, write the credentials into the config
    /// (feishu: a bot is created for you; weixin: your personal `WeChat` via the
    /// official iLink bot channel)
    Connect(ConnectArgs),
    /// Open a new thread in a chat and run a task in a fresh session there
    /// (a `/thread` trigger without a human message; threads are Feishu-only)
    NewThread(NewThreadArgs),
}

#[derive(Parser)]
struct ConnectArgs {
    /// Platform to connect: feishu | weixin
    #[arg(value_name = "PLATFORM")]
    platform: String,
    /// Channel name written into the config (default: `<platform>-bot`); an
    /// existing block with the same name is merged in place (ACL lists reset
    /// if platform type or Feishu `app_id` changes)
    #[arg(long)]
    name: Option<String>,
    /// Feishu only: which accounts domain to use (feishu | lark)
    #[arg(long)]
    domain: Option<String>,
    /// Also write the QR code as a PNG here — handy when the terminal is not
    /// the screen you scan from
    #[arg(long, value_name = "PATH")]
    qr_png: Option<std::path::PathBuf>,
    /// Digits the phone asks for when the platform wants a verification code
    #[arg(long)]
    verify_code: Option<String>,
    /// Give up after this many seconds
    #[arg(long, default_value_t = 300)]
    timeout: u64,
}

#[derive(Parser)]
struct NewThreadArgs {
    /// Chat to open the thread in (e.g. oc_...)
    #[arg(long)]
    chat: String,
    /// Task text to run in the new session
    #[arg(long)]
    text: String,
    /// Short title for the thread root (default: the task text); the task
    /// text is then posted as the thread's first reply
    #[arg(long)]
    title: Option<String>,
    /// Channel name from the config (default: the sole channel of --platform)
    #[arg(long)]
    channel: Option<String>,
    /// Platform used to resolve the channel when --channel is absent
    #[arg(long, default_value = kernel::channels::DEFAULT_PLATFORM)]
    platform: String,
}

pub async fn run(args: ChannelArgs) -> Result<()> {
    match args.command {
        ChannelCommands::Connect(a) => connect(a, &args.global).await,
        ChannelCommands::NewThread(a) => {
            let client = crate::daemon::connect_strict().await?;
            let result = client
                .channel_new_thread(a.channel, Some(a.platform), a.chat, a.title, a.text)
                .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
    }
}

/// 连接一条通道：扫码 → 拿凭据 → 写配置 → 让 daemon 重新加载。
///
/// 全程在 CLI 进程里跑，不依赖 daemon（daemon 没起也能先把凭据落到配置里）；
/// 写完之后如果 daemon 在跑，顺手 reload 一次，省掉手动重启。
async fn connect(a: ConnectArgs, global: &GlobalArgs) -> Result<()> {
    use kernel::channels::connect::{ConnectDomain, ConnectPlatform};

    let platform = ConnectPlatform::parse(&a.platform)?;
    let channel_name = a
        .name
        .clone()
        .unwrap_or_else(|| platform.default_channel_name());
    let config_path = global
        .config
        .clone()
        .unwrap_or_else(kernel::config::Config::write_path);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(a.timeout);

    println!("连接 {}（通道名 {channel_name}）…", platform.display_name());

    let written = match platform {
        ConnectPlatform::Feishu => {
            let domain = ConnectDomain::parse(a.domain.as_deref().unwrap_or("feishu"))?;
            connect_feishu(&a, domain, &channel_name, &config_path, deadline).await?
        }
        ConnectPlatform::Weixin => {
            connect_weixin(&a, &channel_name, &config_path, deadline).await?
        }
    };

    println!(
        "凭据已{}：{}",
        if written.action == "replaced" {
            "更新"
        } else {
            "追加"
        },
        config_path.display()
    );
    if let Some(account) = written.account.as_deref() {
        println!("账号：{account}");
    }

    match crate::daemon::connect_strict().await {
        Ok(client) => match client.reload().await {
            Ok(_) => println!("daemon 已重新加载配置，这条通道现在应该在线了。"),
            Err(e) => {
                println!("配置已写入；daemon 重新加载失败（{e}），跑 `yomi daemon restart`。");
            }
        },
        Err(e) => println!(
            "配置已写入；没连上 daemon（{e}）。daemon 没在运行时下次启动会自动接上，             在运行就 `yomi daemon restart`。"
        ),
    }
    Ok(())
}

struct Written {
    action: &'static str,
    account: Option<String>,
}

fn print_ticket(url: &str, qr_png: Option<&std::path::Path>) -> Result<()> {
    println!("\n用手机扫下面的二维码：\n");
    println!("{}", kernel::utils::qrcode::render_terminal(url)?);
    println!("链接：{url}\n");
    if let Some(path) = qr_png {
        std::fs::write(path, kernel::utils::qrcode::render_png(url, 8)?)?;
        println!("二维码 PNG：{}\n", path.display());
    }
    Ok(())
}

async fn connect_feishu(
    a: &ConnectArgs,
    domain: kernel::channels::connect::ConnectDomain,
    channel_name: &str,
    config_path: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<Written> {
    use anyhow::bail;
    use kernel::channels::connect::{
        feishu_begin, feishu_channel_block, feishu_poll, FeishuStatus,
    };

    // 二维码过期就重取一张（有限次）——飞书给的链接通常 5 分钟。
    for attempt in 0..MAX_QR_REFRESH {
        let ticket = feishu_begin(domain).await?;
        print_ticket(&ticket.url, a.qr_png.as_deref())?;
        let mut base_url = ticket.domain.accounts_base().to_string();

        loop {
            if std::time::Instant::now() > deadline {
                bail!(
                    "等扫码超时（{} 秒）。重跑 `yomi channel connect feishu` 换一张二维码。",
                    a.timeout
                );
            }
            tokio::time::sleep(ticket.interval).await;
            let (status, next_base) = feishu_poll(&base_url, &ticket.device_code).await?;
            if next_base != base_url {
                println!("切到国际版账户域：{next_base}");
                base_url = next_base;
            }
            match status {
                FeishuStatus::Pending => {}
                FeishuStatus::SlowDown => {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                FeishuStatus::Denied => bail!("授权被拒绝——重跑这条命令再试。"),
                FeishuStatus::Failed(e) => bail!("授权失败：{e}"),
                FeishuStatus::Expired => {
                    if attempt + 1 >= MAX_QR_REFRESH {
                        bail!("二维码连续过期 {MAX_QR_REFRESH} 次，先停一下再重跑");
                    }
                    println!("二维码过期，换一张…");
                    break;
                }
                FeishuStatus::Granted {
                    app_id,
                    app_secret,
                    owner_open_id,
                } => {
                    let block = feishu_channel_block(
                        channel_name,
                        &app_id,
                        &app_secret,
                        owner_open_id.as_deref(),
                    );
                    let action = kernel::channels::connect::apply_platform_block(
                        config_path,
                        channel_name,
                        &block,
                    )?;
                    return Ok(Written {
                        action,
                        account: Some(app_id),
                    });
                }
            }
        }
        if attempt + 1 >= MAX_QR_REFRESH {
            bail!("二维码连续过期 {MAX_QR_REFRESH} 次，先停一下再重跑。");
        }
    }
    unreachable!("loop always returns or bails")
}

async fn connect_weixin(
    a: &ConnectArgs,
    channel_name: &str,
    config_path: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<Written> {
    use anyhow::bail;
    use kernel::channels::weixin::login::{LoginFlow, QrStatus};
    use std::io::IsTerminal as _;

    let mut flow = LoginFlow::start(None, known_weixin_tokens(config_path)).await?;
    let mut verify = a.verify_code.clone();
    let mut refreshes = 0usize;
    let mut show_ticket = true;

    loop {
        if show_ticket {
            print_ticket(flow.url(), a.qr_png.as_deref())?;
            show_ticket = false;
        }
        if std::time::Instant::now() > deadline {
            bail!(
                "等扫码超时（{} 秒）。重跑 `yomi channel connect weixin` 换一张二维码。",
                a.timeout
            );
        }

        match flow.poll(verify.as_deref()).await? {
            QrStatus::Wait => {}
            QrStatus::Scanned => println!("已扫码，等手机确认…"),
            QrStatus::Redirect(host) => println!("换数据中心：{host}"),
            QrStatus::NeedVerifyCode => {
                if !std::io::stdin().is_terminal() {
                    bail!("微信要求输入手机上的四位验证码：带上 `--verify-code <数字>` 重跑这条命令");
                }
                eprint!("手机上的四位验证码：");
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                let code = line.trim();
                if code.is_empty() {
                    bail!("没有输入验证码");
                }
                verify = Some(code.to_string());
            }
            QrStatus::Expired | QrStatus::Blocked => {
                refreshes += 1;
                if refreshes >= MAX_QR_REFRESH {
                    bail!("二维码连续过期 {MAX_QR_REFRESH} 次，先停一下再重跑（可能撞了风控）");
                }
                println!("二维码过期，换一张…");
                flow.refresh().await?;
                show_ticket = true;
            }
            QrStatus::AlreadyBound => bail!(
                "这个微信 bot 已经绑过本机：配置里的 `bot_token` 仍有效，不用重扫（`yomi config show` 可查看通道段）"
            ),
            QrStatus::Confirmed(creds) => {
                let block = kernel::channels::weixin::login::render_channel_block(channel_name, &creds);
                let action = kernel::channels::connect::apply_platform_block(
                    config_path,
                    channel_name,
                    &block,
                )?;
                return Ok(Written {
                    action,
                    account: (!creds.bot_id.is_empty()).then_some(creds.bot_id),
                });
            }
        }
    }
}

/// 一次连接过程中最多换几张二维码。
const MAX_QR_REFRESH: usize = 3;

/// 本机已有的微信 bot token（最多十个）——带上去让服务端认出「已绑过」，
/// 免得白扫一遍。
fn known_weixin_tokens(config_path: &std::path::Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(config_path) else {
        return Vec::new();
    };
    let Ok(config) = toml::from_str::<kernel::config::Config>(&content) else {
        return Vec::new();
    };
    config
        .channels
        .iter()
        .filter_map(|channel| match &channel.platform {
            kernel::channels::PlatformConfig::Weixin { bot_token, .. } if !bot_token.is_empty() => {
                Some(bot_token.clone())
            }
            _ => None,
        })
        .take(10)
        .collect()
}
