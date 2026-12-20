//! `/cron` — cron 面板卡：定时任务管理（默认只看发往**当前会话**的 job，
//! `/cron --all` 看全部；都不含已完成
//! ——hrli 2026-08-22 决策：completed 纯属历史残留，列表只该看
//! "还活着的"；failed 保留显示以呈现 `last_error`），每行 ⏸暂停 /
//! ▶️恢复 / 🗑删除（无状态两段确认），底部 🔄 Refresh。`cron_*` 回
//! 调执行后原地刷新（settings 同款："执行 → 重读状态 →
//! `update_card`"）。命令与全部按钮回调限 admin（与 `/settings`
//! 同档）；路由层 user 门限对所有按钮生效。
//!
//! 不提供触发按钮（行太挤——hrli 决策；触发走 cron tool）。

use std::sync::Arc;

use serde_json::json;
use tracing::warn;

use crate::cron::{CronJob, CronJobStatus, CronStore, UpdateCronJobInput};
use crate::kernel::Kernel;
use crate::types::{ContentBlock, Result as KernelResult};

use crate::channels::hub_deliver::info_card_envelope;
use crate::channels::{CardAction, ChannelConfig, ChannelMessage, PlatformAdapter};

/// 卡片的作用域：`session_id: Some(_)` 只看发往这个会话的 job；`None` 是全部。
/// 按钮回调把它带回去，刷新与「确认删除」的取消都还在这张卡的范围内。
#[derive(Clone, Debug, PartialEq, Eq)]
struct CardScope {
    chat_id: String,
    session_id: Option<String>,
}

impl CardScope {
    fn from_value(value: &serde_json::Value) -> Self {
        Self {
            chat_id: value["scope"].as_str().unwrap_or_default().to_string(),
            // 老卡片没有这个字段、显式 null、空串：都按「全部」处理，
            // 与发版前的行为一致（这卡片只列不写，放宽不会多改东西）。
            session_id: value["session"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }
    }
}

/// 只发往某一个会话的 job 才算「这个会话的」：per-run 新建会话的 job
/// （`session_id: None`）与 shell job 不属于任何会话，只在 `--all` 里出现。
fn job_in_scope(job: &CronJob, session_id: Option<&str>) -> bool {
    let Some(target) = session_id else {
        return true;
    };
    matches!(
        &job.action,
        crate::cron::CronAction::SendMessage {
            session_id: Some(owner),
            ..
        } if owner == target
    )
}

async fn read_jobs(
    cron_store: &Arc<dyn CronStore>,
    session_id: Option<&str>,
) -> KernelResult<Vec<CronJob>> {
    let mut jobs = cron_store
        // 上限是"全库最近 1000 条"的软箍（list 按创建时间倒序截
        // 断）：超出部分静默缺席面板——个人部署远在量级之下，真要
        // 支持需加分页。
        .list(None, 1000, 0)
        .await
        .map_err(|e| crate::types::KernelError::storage(format!("list cron jobs: {e}")))?
        .into_iter()
        // completed 不显示（纯属历史残留——hrli 2026-08-22）；failed
        // 保留（last_error 需要可见）。
        .filter(|j| !matches!(j.status, CronJobStatus::Completed))
        .filter(|j| job_in_scope(j, session_id))
        .collect::<Vec<_>>();
    // 活跃在前，其余按下次运行时间升序（None 排尾）。
    jobs.sort_by_key(|j| {
        (
            u8::from(!matches!(j.status, CronJobStatus::Active)),
            j.next_run_at.map_or(i64::MAX, |t| t.timestamp()),
        )
    });
    Ok(jobs)
}

fn status_icon(status: CronJobStatus) -> &'static str {
    match status {
        CronJobStatus::Active => "🟢",
        CronJobStatus::Paused => "⏸",
        CronJobStatus::Completed => "✅",
        CronJobStatus::Failed => "🙀",
    }
}

fn fmt_next(job: &CronJob) -> String {
    match job.next_run_at {
        Some(t) => t
            .with_timezone(&chrono::Local)
            .format("%m-%d %H:%M")
            .to_string(),
        None => "—".to_string(),
    }
}

fn job_info_line(job: &CronJob) -> String {
    let runs = if job.has_max_runs() {
        format!(" · {}/{}次", job.run_count, job.max_runs)
    } else if job.run_count > 0 {
        format!(" · {}次", job.run_count)
    } else {
        String::new()
    };
    let mut line = format!(
        "**{}**\n{} `{}` · next {}{}",
        crate::channels::reply::md_safe(&crate::channels::reply::flatten_ws(&job.name)),
        status_icon(job.status),
        job.schedule,
        fmt_next(job),
        runs
    );
    if let Some(err) = &job.last_error {
        use std::fmt::Write as _;
        let _ = write!(
            line,
            "\n<font color='red'>last error: {}</font>",
            crate::channels::reply::md_safe(&crate::channels::reply::flatten_ws(&tail(err, 60)))
        );
    }
    line
}

fn tail(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s.to_string()
    }
}

fn small_button(text: &str, value: &serde_json::Value) -> serde_json::Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": text },
        "type": "default",
        "size": "small",
        "behaviors": [{ "type": "callback", "value": value }],
    })
}

fn job_row(scope: &CardScope, job: &CronJob) -> serde_json::Value {
    let id = &job.id.0;
    let mut action_cols = Vec::new();
    match job.status {
        CronJobStatus::Active => action_cols.push(json!({
            "tag": "column", "width": "auto", "vertical_align": "center",
            "elements": [small_button("⏸", &json!({ "action": "cron_pause", "scope": &scope.chat_id, "session": &scope.session_id, "id": id }))],
        })),
        CronJobStatus::Paused => action_cols.push(json!({
            "tag": "column", "width": "auto", "vertical_align": "center",
            "elements": [small_button("▶️", &json!({ "action": "cron_resume", "scope": &scope.chat_id, "session": &scope.session_id, "id": id }))],
        })),
        _ => {}
    }
    action_cols.push(json!({
        "tag": "column", "width": "auto", "vertical_align": "center",
        "elements": [small_button("🗑", &json!({ "action": "cron_del_ask", "scope": &scope.chat_id, "session": &scope.session_id, "id": id, "name": job.name }))],
    }));
    let mut columns = vec![json!({
        "tag": "column", "width": "weighted", "weight": 1, "vertical_align": "center",
        "elements": [{ "tag": "markdown", "text_size": "notation", "content": job_info_line(job) }],
    })];
    columns.extend(action_cols);
    json!({ "tag": "column_set", "columns": columns })
}

/// 面板卡片：`confirming` 携带待确认的删除（无状态两段确认）。
fn cron_card(scope: &CardScope, jobs: &[CronJob], confirming: Option<(&str, &str)>) -> String {
    let mut elements = Vec::new();
    if let Some((id, name)) = confirming {
        elements.push(json!({
            "tag": "column_set",
            "columns": [
                {
                    "tag": "column", "width": "weighted", "weight": 1, "vertical_align": "center",
                    "elements": [{ "tag": "markdown", "text_size": "notation",
                        "content": format!("确认删除「{}」？此操作不可撤销。", crate::channels::reply::md_safe(&crate::channels::reply::flatten_ws(name))) }],
                },
                {
                    "tag": "column", "width": "auto", "vertical_align": "center",
                    "elements": [small_button("确认删除", &json!({ "action": "cron_del_do", "scope": &scope.chat_id, "session": &scope.session_id, "id": id }))],
                },
                {
                    "tag": "column", "width": "auto", "vertical_align": "center",
                    "elements": [small_button("取消", &json!({ "action": "cron_refresh", "scope": &scope.chat_id, "session": &scope.session_id }))],
                },
            ],
        }));
    }
    if jobs.is_empty() {
        let content = if scope.session_id.is_some() {
            "本会话暂无定时任务。用 `/cron --all` 看全部（admin）。"
        } else {
            "暂无定时任务。让我帮你建：「每天早上 8 点给我发 AI 日报」即可。"
        };
        elements.push(json!({
            "tag": "markdown", "text_size": "notation",
            "content": content,
        }));
    } else {
        elements.extend(jobs.iter().map(|j| job_row(scope, j)));
    }
    elements.push(json!({
        "tag": "column_set",
        "columns": [{
            "tag": "column", "width": "weighted", "weight": 1,
            "elements": [small_button("🔄 Refresh", &json!({ "action": "cron_refresh", "scope": &scope.chat_id, "session": &scope.session_id }))],
        }],
    }));
    // 标题标真实作用域：不写清楚，人分不出这是本会话的还是全库的。
    let title = if scope.session_id.is_some() {
        "⏰ Cron jobs · this session"
    } else {
        "⏰ Cron jobs · all chats"
    };
    info_card_envelope(title, elements)
}

/// `/cron` 命令主体（admin 门槛在命令臂，此处只管执行）。
pub(crate) async fn handle_cron_command(
    kernel: &Arc<Kernel>,
    adapter: &Arc<dyn PlatformAdapter>,
    msg: &ChannelMessage,
    reply_msg_id: Option<String>,
    session_id: Option<&str>,
) -> KernelResult<Option<String>> {
    let chat_id = &msg.external_chat_id;
    let Some(cron_store) = kernel.cron_store() else {
        adapter
            .send_message(
                chat_id,
                vec![ContentBlock::Text {
                    text: "cron 未启用（config 中未配置 cron store）。".to_string(),
                }],
                reply_msg_id.as_deref(),
            )
            .await?;
        return Ok(None);
    };
    let jobs = read_jobs(&cron_store, session_id).await?;
    let scope = CardScope {
        chat_id: chat_id.clone(),
        session_id: session_id.map(str::to_string),
    };
    adapter
        .send_card(
            chat_id,
            &cron_card(&scope, &jobs, None),
            reply_msg_id.as_deref(),
        )
        .await?;
    Ok(None)
}

fn notify_scheduler(kernel: &Arc<Kernel>) {
    let slot = kernel.cron_scheduler_slot();
    let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref scheduler) = *guard {
        scheduler.reload();
    }
}

/// `cron_*` 按钮回调：执行变更后原地刷新这张卡片（settings 同款约定
/// ——不自动跟踪变更，别处改了任务点 🔄 Refresh）。
pub(crate) async fn handle_card_action(
    channel_name: &str,
    config: &ChannelConfig,
    kernel: &Arc<Kernel>,
    adapter: &Arc<dyn PlatformAdapter>,
    action: CardAction,
) {
    if let Err(e) = handle_card_action_inner(channel_name, config, kernel, adapter, &action).await {
        warn!(channel = %channel_name, error = %e, "cron card action failed");
    }
}

/// 变更动作的执行结果（handler 据此通知 scheduler 与刷新卡片）。
struct ActionOutcome {
    /// 删除两段确认的待确认项（(id, name)）。
    confirming: Option<(String, String)>,
    /// 任务集已变更，需要通知 scheduler reload。
    scheduler_dirty: bool,
}

/// 变更动作的纯逻辑面（测试缝）：按 action 值执行 store 变更并返回
/// 结果。scheduler 通知与卡片刷新由调用方（handler）负责。
async fn apply_action(
    cron_store: &Arc<dyn CronStore>,
    value: &serde_json::Value,
) -> KernelResult<ActionOutcome> {
    let id = value["id"].as_str().unwrap_or_default();
    let clean = ActionOutcome {
        confirming: None,
        scheduler_dirty: false,
    };
    match value["action"].as_str() {
        Some("cron_pause") => {
            cron_store
                .update(
                    &crate::types::CronJobId::from(id.to_string()),
                    &UpdateCronJobInput {
                        status: Some(CronJobStatus::Paused),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| crate::types::KernelError::storage(format!("pause cron job: {e}")))?;
            Ok(ActionOutcome {
                scheduler_dirty: true,
                ..clean
            })
        }
        Some("cron_resume") => {
            cron_store
                .update(
                    &crate::types::CronJobId::from(id.to_string()),
                    &UpdateCronJobInput {
                        status: Some(CronJobStatus::Active),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| crate::types::KernelError::storage(format!("resume cron job: {e}")))?;
            Ok(ActionOutcome {
                scheduler_dirty: true,
                ..clean
            })
        }
        Some("cron_del_ask") => {
            let name = value["name"].as_str().unwrap_or_default();
            Ok(ActionOutcome {
                confirming: Some((id.to_string(), name.to_string())),
                ..clean
            })
        }
        Some("cron_del_do") => {
            cron_store
                .delete(&crate::types::CronJobId::from(id.to_string()))
                .await
                .map_err(|e| crate::types::KernelError::storage(format!("delete cron job: {e}")))?;
            Ok(ActionOutcome {
                scheduler_dirty: true,
                ..clean
            })
        }
        Some("cron_refresh") => Ok(clean),
        other => {
            warn!(value = %value, "unrecognized cron card action {other:?}");
            Ok(clean)
        }
    }
}

fn refresh_failure_notice(changed_db: bool, err: &str) -> String {
    if changed_db {
        format!("操作已生效，但卡片刷新失败：{err}，请点 Refresh 查看最新状态")
    } else {
        format!("卡片刷新失败：{err}，请点 Refresh 查看最新状态")
    }
}

/// 向已通过作用域校验的非空 `chat_id` 发送操作反馈（不依赖事件自带的 `action.chat_id`）。
async fn send_cron_action_notice(adapter: &Arc<dyn PlatformAdapter>, chat_id: &str, text: String) {
    if let Err(e) = adapter
        .send_message(
            chat_id,
            vec![crate::types::ContentBlock::Text { text }],
            None,
        )
        .await
    {
        warn!(error = %e, "cron card action notice send failed");
    }
}

async fn handle_card_action_inner(
    _channel_name: &str,
    config: &ChannelConfig,
    kernel: &Arc<Kernel>,
    adapter: &Arc<dyn PlatformAdapter>,
    action: &CardAction,
) -> KernelResult<()> {
    let value = &action.value;
    let scope = CardScope::from_value(value);
    let chat_id = scope.chat_id.as_str();
    if chat_id.is_empty() {
        warn!(value = %value, "cron card action missing scope");
        return Ok(());
    }
    // 事件自带的 chat 是平台断言，卡面值可以编造：两边不一致就是伪造或转发
    // 卡，拒绝（`/settings` 同一套判据）。
    if let Some(event_chat) = action.chat_id.as_deref().filter(|s| !s.is_empty()) {
        if event_chat != chat_id {
            warn!(
                card = %chat_id,
                event = %event_chat,
                "cron card scope does not match the callback chat"
            );
            return Ok(());
        }
    }
    if let Some(deny) = crate::channels::approval::check_admin(config, &action.operator_open_id) {
        send_cron_action_notice(adapter, chat_id, deny).await;
        return Ok(());
    }
    let Some(cron_store) = kernel.cron_store() else {
        return Ok(());
    };
    // 只有 apply_action 失败才是「操作未生效」；提交后的读库/刷新失败单独提示，
    // 避免 DB 已改却误报未生效、外层重复发提示。文案仅在确实改库时说「已生效」。
    let outcome = match apply_action(&cron_store, value).await {
        Ok(o) => o,
        Err(e) => {
            send_cron_action_notice(adapter, chat_id, format!("操作未生效：{e}")).await;
            return Err(e);
        }
    };
    if outcome.scheduler_dirty {
        notify_scheduler(kernel);
    }
    if let Some(message_id) = &action.message_id {
        let jobs = match read_jobs(&cron_store, scope.session_id.as_deref()).await {
            Ok(jobs) => jobs,
            Err(e) => {
                warn!(error = %e, "cron card post-commit reload failed");
                let msg = refresh_failure_notice(outcome.scheduler_dirty, &e.to_string());
                send_cron_action_notice(adapter, chat_id, msg).await;
                return Ok(());
            }
        };
        let confirming = outcome
            .confirming
            .as_ref()
            .map(|(id, name)| (id.as_str(), name.as_str()));
        if let Err(e) = adapter
            .update_card(message_id, &cron_card(&scope, &jobs, confirming))
            .await
        {
            warn!(error = %e, "cron card update_card failed");
            let msg = refresh_failure_notice(outcome.scheduler_dirty, &e.to_string());
            send_cron_action_notice(adapter, chat_id, msg).await;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "cron_card_test.rs"]
mod tests;
