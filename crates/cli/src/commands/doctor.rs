//! `yomi doctor` — harness 健康自检：daemon 握手、渠道连通、cron 积压、
//! 存储与配置。任何一项 ❌ 时退出码为 1（可接进重启自检 cron 做门禁）。

use crate::args::GlobalArgs;
use anyhow::Result;
use kernel::client::KernelApi;
use kernel::wire::ReqMethod;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    fn icon(&self) -> &'static str {
        match self {
            Level::Ok => "✅",
            Level::Warn => "⚠️",
            Level::Fail => "❌",
        }
    }
}

/// 单次 cron 状态查询上限（无分页；超出时 active/failed 计数为下限）。
const CRON_CHECK_LIMIT: usize = 1000;

struct Check {
    level: Level,
    label: String,
    detail: String,
}

fn check(level: Level, label: &str, detail: impl Into<String>) -> Check {
    Check {
        level,
        label: label.to_string(),
        detail: detail.into(),
    }
}

/// 未 finalize 的原始配置：finalize 会静默补默认 model、重置无效
/// `default_model`——健康检查必须在归一化之前看配置。
fn load_config_unfinalized(global: &GlobalArgs) -> Result<kernel::config::Config> {
    let mut config = if let Some(path) = global.config.as_ref() {
        kernel::config::Config::from_file(path)?
    } else {
        kernel::config::Config::discover_file()
            .map(|path| kernel::config::Config::from_file(&path))
            .transpose()?
            .unwrap_or_default()
    };
    config.inject_env()?;
    config.apply_env_overrides();
    Ok(config)
}

pub async fn run(global: &GlobalArgs) -> Result<()> {
    let mut checks = Vec::new();

    // ── Config ────────────────────────────────────────────────────────
    let config = match load_config_unfinalized(global) {
        Ok(raw) => {
            if raw.models.is_empty() {
                checks.push(check(Level::Fail, "config", "no [[models]] configured"));
            } else if !raw.models.iter().any(|m| m.name == raw.agent.default_model) {
                checks.push(check(
                    Level::Fail,
                    "config",
                    format!(
                        "default_model '{}' not found in [[models]]",
                        raw.agent.default_model
                    ),
                ));
            } else {
                let mut detail = format!("{} model(s) configured", raw.models.len());
                if raw.channels.is_empty() {
                    detail.push_str(", no channels");
                }
                checks.push(check(Level::Ok, "config", detail));
            }
            // 后续检查用完整归一化配置（data_dir 等由 finalize 定型）。
            crate::utils::load_config(global.config.as_ref()).ok()
        }
        Err(e) => {
            checks.push(check(Level::Fail, "config", format!("failed to load: {e}")));
            None
        }
    };

    // ── Daemon（握手含 wire 协议版本校验）──────────────────────────
    // 不用 connect_strict：它的 context 会把"协议不匹配"和"daemon 没起"
    // 抹成同一句，而这两者处置完全不同。
    let client = match kernel::client::RemoteKernel::connect(&crate::daemon::socket_addr()).await {
        Ok(c) => {
            // daemon 自报的 yomi 版本（旧 daemon 无此字段时省略）。
            let version = match c.server_version().await {
                Ok(Some(v)) => format!("v{v} · "),
                _ => String::new(),
            };
            checks.push(check(
                Level::Ok,
                "daemon",
                format!(
                    "running ({version}wire protocol v{})",
                    kernel::wire::WIRE_PROTOCOL_VERSION
                ),
            ));
            Some(c)
        }
        Err(e) => {
            checks.push(check(
                Level::Fail,
                "daemon",
                format!("{e} — fix: `yomi daemon restart`"),
            ));
            None
        }
    };

    // ── Channels / cron / sessions（依赖 daemon）──────────────────
    if let Some(client) = &client {
        match client.call(ReqMethod::ListChannels).await {
            Ok(v) => {
                let infos: Vec<kernel::channels::ChannelInfo> =
                    serde_json::from_value(v).unwrap_or_default();
                if infos.is_empty() {
                    checks.push(check(Level::Ok, "channels", "none configured"));
                }
                for info in &infos {
                    // 连接健康只以 daemon Hello 为准（见上）；渠道行纯信息
                    // 展示（STATUS_CONNECTING=receiver 在收 / Idle=已退出），
                    // 不参与门禁判定。
                    let note = match info.status {
                        kernel::channels::ChannelStatus::Error => "error",
                        kernel::channels::ChannelStatus::Connecting => "receiving",
                        kernel::channels::ChannelStatus::Idle => "not receiving",
                    };
                    checks.push(check(Level::Ok, &format!("channel:{}", info.name), note));
                }
            }
            Err(e) => checks.push(check(Level::Warn, "channels", format!("query failed: {e}"))),
        }

        // 无分页，只取最新前 CRON_CHECK_LIMIT 条：超出时计数是下限
        let active_q = client
            .list_cron_jobs(Some(kernel::cron::CronJobStatus::Active), CRON_CHECK_LIMIT)
            .await;
        let failed_q = client
            .list_cron_jobs(Some(kernel::cron::CronJobStatus::Failed), CRON_CHECK_LIMIT)
            .await;
        match (active_q, failed_q) {
            (Ok(active_jobs), Ok(failed_jobs)) => {
                checks.push(cron_check(
                    &active_jobs,
                    &failed_jobs,
                    chrono::Utc::now(),
                    CRON_CHECK_LIMIT,
                ));
            }
            (Err(e), _) | (_, Err(e)) => {
                checks.push(check(Level::Warn, "cron", format!("query failed: {e}")));
            }
        }

        // 扩展健康：modified/foreign/unreadable 只在 list 里可见，而装的
        // 恰是"装一次不再看"的包——doctor 替用户盯。
        match client.extension_list().await {
            Ok(exts) => {
                let unhealthy: Vec<String> = exts
                    .iter()
                    .filter(|e| e.health != kernel::extension::ExtensionHealth::Ok)
                    .map(|e| format!("{} ({})", e.name, e.health.as_str()))
                    .collect();
                if unhealthy.is_empty() {
                    checks.push(check(
                        Level::Ok,
                        "extensions",
                        format!("{} installed", exts.len()),
                    ));
                } else {
                    checks.push(check(
                        Level::Warn,
                        "extensions",
                        format!(
                            "unhealthy: {} (see `yomi doc ext-pkg 排障`)",
                            unhealthy.join(", ")
                        ),
                    ));
                }
            }
            Err(e) => checks.push(check(
                Level::Warn,
                "extensions",
                format!("query failed: {e}"),
            )),
        }

        match client.list_running_sessions().await {
            Ok(running) => {
                checks.push(check(
                    Level::Ok,
                    "sessions",
                    format!("{} running", running.len()),
                ));
            }
            Err(e) => checks.push(check(Level::Warn, "sessions", format!("query failed: {e}"))),
        }
    }

    // ── Storage（本地）─────────────────────────────────────────────
    if let Some(config) = &config {
        match kernel::StorageSet::open_with_config(&config.data_dir, config).await {
            Ok(storage) => {
                match storage
                    .session_store()
                    .list(
                        None,
                        kernel::storage::session::SessionListScope::All,
                        None,
                        None,
                        500,
                    )
                    .await
                {
                    Ok((v, _)) => {
                        let db = config.data_dir.join("yomi.db");
                        // db 字节数仅用于 MiB 展示与 GiB 阈值判断，本地
                        // sqlite 远小于 2^52 字节，u64→f64 精度损失可忽略。
                        #[allow(clippy::cast_precision_loss)]
                        let db_mb =
                            std::fs::metadata(&db).map_or(0.0, |m| m.len() as f64 / 1_048_576.0);
                        let level = if db_mb > 1024.0 {
                            Level::Warn
                        } else {
                            Level::Ok
                        };
                        checks.push(check(
                            level,
                            "storage",
                            format!("{} session(s), db {db_mb:.1} MiB", v.len()),
                        ));
                    }
                    // 查询失败不能报成"0 会话"的假健康。
                    Err(e) => checks.push(check(
                        Level::Warn,
                        "storage",
                        format!("session list failed: {e}"),
                    )),
                }
            }
            Err(e) => checks.push(check(Level::Fail, "storage", format!("open failed: {e}"))),
        }
    }

    // ── Report ───────────────────────────────────────────────────────
    let worst = checks
        .iter()
        .map(|c| &c.level)
        .max()
        .cloned()
        .unwrap_or(Level::Ok);
    // TTY 彩色面板；管道/重定向回落纯文本（cron 自检与日志场景）。
    if crate::output::for_humans() {
        fancy_report(&checks, &worst);
    } else {
        for c in &checks {
            println!("{} {:<16} {}", c.level.icon(), c.label, c.detail);
        }
        match worst {
            Level::Ok => println!("\nAll checks passed."),
            Level::Warn => println!("\nHealthy with warnings."),
            Level::Fail => println!("\nUnhealthy — see ❌ above."),
        }
    }
    if worst == Level::Fail {
        std::process::exit(1);
    }
    Ok(())
}

/// TTY 彩色面板输出：圆角边框 + 分级着色 + 总结 badge。
/// `NO_COLOR` 时退化为无 ANSI 的同款面板。
fn fancy_report(checks: &[Check], worst: &Level) {
    use comfy_table::{modifiers, presets, Color, ContentArrangement, Table};

    debug_assert!(crate::output::for_humans());
    let color_on = std::env::var_os("NO_COLOR").is_none();
    let color_of = |level: &Level| match level {
        Level::Ok => Color::Green,
        Level::Warn => Color::Yellow,
        Level::Fail => Color::Red,
    };

    let label_w = checks
        .iter()
        .map(|c| c.label.chars().count())
        .max()
        .unwrap_or(0);
    let mut table = Table::new();
    table
        .load_preset(presets::UTF8_BORDERS_ONLY)
        .apply_modifier(modifiers::UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic);
    let version = env!("CARGO_PKG_VERSION");
    table.set_header(vec![comfy_table::Cell::new(format!(
        "🩺 yomi doctor · v{version}"
    ))]);
    for c in checks {
        let line = format!(
            "{} {:<width$}  {}",
            c.level.icon(),
            c.label,
            c.detail,
            width = label_w
        );
        let mut cell = comfy_table::Cell::new(line);
        if color_on {
            cell = cell.fg(color_of(&c.level));
        }
        table.add_row(vec![cell]);
    }
    println!("{table}");

    let (badge, badge_color) = match worst {
        Level::Ok => ("ALL SYSTEMS OPERATIONAL", Color::Green),
        Level::Warn => ("DEGRADED — see warnings", Color::Yellow),
        Level::Fail => ("UNHEALTHY — see failures", Color::Red),
    };
    if color_on {
        let code = match badge_color {
            Color::Green => 32,
            Color::Yellow => 33,
            _ => 31,
        };
        println!("\x1b[1;{code}m{badge}\x1b[0m");
    } else {
        println!("{badge}");
    }
}

/// 汇总 cron 检查项（`active_jobs`/`failed_jobs` 已按状态过滤；达到 `limit` 时计数标为下限）。
fn cron_check(
    active_jobs: &[kernel::cron::CronJob],
    failed_jobs: &[kernel::cron::CronJob],
    now: chrono::DateTime<chrono::Utc>,
    limit: usize,
) -> Check {
    let active = active_jobs.len();
    let failed = failed_jobs.len();
    let active_str = if limit > 0 && active == limit {
        format!("{active}+")
    } else {
        active.to_string()
    };
    let failed_str = if limit > 0 && failed == limit {
        format!("{failed}+")
    } else {
        failed.to_string()
    };
    // "下一次触发"只统计 active job——completed/paused 的 next_run_at 是历史值。
    let next = active_jobs
        .iter()
        .filter_map(|j| j.next_run_at)
        .min()
        .map_or_else(
            || "none scheduled".to_string(),
            |t| {
                if t < now {
                    "overdue".to_string()
                } else {
                    format!("next in {}m", (t - now).num_minutes())
                }
            },
        );
    let level = if failed > 0 { Level::Warn } else { Level::Ok };
    check(
        level,
        "cron",
        format!("{active_str} active, {failed_str} failed, {next}"),
    )
}

#[cfg(test)]
#[path = "doctor_test.rs"]
mod tests;
