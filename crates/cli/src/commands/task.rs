//! `yomi task` — 任务账本的 CLI 面。
//!
//! 所有操作经 `KernelApi`（daemon 的 RPC），不直接碰库：任务的唯一写入口
//! 在 daemon 里的 `TaskService`。五个子命令对应五个动作：建、看列表、
//! 看详情、说一句、改状态。
//!
//! 轮内身份：agent 在任务轮次里跑命令时，`YOMI_SESSION_ID` 已经由内核
//! 注入；`comment` / `status` 缺 task id 时就靠它回查「这个会话在跑哪件
//! 事」，命令上不必带 id。
//!
//! 设计：`docs/design/task-system.md`。

use crate::args::GlobalArgs;
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Local, Utc};
use comfy_table::{ContentArrangement, Table};
use kernel::client::{KernelApi, RemoteKernel, SessionTasks};
use kernel::storage::{BlockedOn, LogAuthor, LogKind, TaskFilter, TaskStatus};
use kernel::tasks::{AssignTarget, NewTask, StatusChange, TaskDetail, TaskEdit, TaskSummary};
use kernel::types::{ProjectId, SessionId, TaskId};

async fn connect() -> Result<RemoteKernel> {
    crate::daemon::connect_strict().await
}

/// 本地时间：今年的只写月日，往年的补上年份（跨年的账本里 `12-05` 分不清）。
fn fmt_local(dt: &DateTime<Utc>) -> String {
    let local = dt.with_timezone(&Local);
    let format = if local.year() == Local::now().year() {
        "%m-%d %H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    local.format(format).to_string()
}

/// 评论正文的字数上限，与内核一致。
const NOTE_MAX_CHARS: usize = kernel::tasks::COMMENT_MAX_CHARS;
/// 长文按 UTF-8 每字最多 4 字节，读之前先按大小挡一道。
const NOTE_MAX_BYTES: u64 = 64 * 1024;

/// 读 `--file` 给的文本；失败时说清是哪个文件。
fn read_note(path: &str) -> Result<String> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("cannot read --file {path}"))?
        .len();
    if size > NOTE_MAX_BYTES {
        anyhow::bail!(
            "--file {path} is {} KB; a comment holds {NOTE_MAX_CHARS} characters at most — trim it or split it",
            size / 1024
        );
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read --file {path}"))?;
    let chars = text.trim().chars().count();
    if chars > NOTE_MAX_CHARS {
        anyhow::bail!(
            "--file {path} is {chars} characters; a comment holds {NOTE_MAX_CHARS} at most — trim it or split it"
        );
    }
    Ok(text)
}

/// 命令里写的任务编号：`12` 或 `#12`。
fn parse_id(raw: &str) -> Result<TaskId> {
    TaskId::parse(raw).ok_or_else(|| {
        anyhow::anyhow!("task id must be a positive number, got {raw:?} (see `yomi task list`)")
    })
}

/// 这条命令是不是某个 agent 的 shell 发出来的：它带着内核注入的
/// `YOMI_SESSION_ID`，而且这个 daemon 认得那个会话。
///
/// 两个条件都要：别的 daemon 的 shell（例如拿隔离环境跑脚本）也带这个变量，
/// 但它不是这个账本里的 agent。
async fn agent_session(kernel: &RemoteKernel) -> Result<Option<SessionTasks>> {
    let Ok(raw) = std::env::var(kernel::utils::env::YOMI_SESSION_ID) else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let session = SessionId::from(raw.as_str());
    kernel
        .tasks_of_session(&session)
        .await
        .context("Failed to resolve the current task from $YOMI_SESSION_ID")
}

/// `--session` 不给值时认定的「当前会话」：agent 的 shell 带着内核注入的
/// `YOMI_SESSION_ID`；人直接在终端敲命令时没有这个变量，退到这个目录最后用过
/// 的会话（与 `sessions cat` 等命令同一套认定）。
async fn current_session(global: &GlobalArgs) -> Result<SessionId> {
    if let Ok(raw) = std::env::var(kernel::utils::env::YOMI_SESSION_ID) {
        let raw = raw.trim();
        if !raw.is_empty() {
            return Ok(SessionId::from(raw));
        }
    }
    let id = super::session::resolve_session_id(global, None)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "this shell has no session of its own; pass `yomi task list --session <id>`, \
                 or drop `--session` to list every task"
            )
        })?;
    Ok(SessionId::from(id.as_str()))
}

/// 谁在写、写的是哪件事。
///
/// 身份看**调用方是谁**：内核给 agent 的 shell 注入 `YOMI_SESSION_ID`，人
/// 直接在终端敲命令时没有这个变量。既不看「命令里给没给 id」（信封里印着
/// 任务编号，agent 顺手带上时会被记成人，它自己的 `status done` 于是把这一
/// 轮取消掉），也不看任务绑在哪个会话上（agent 把任务 `assign` 到别处之后，
/// 它自己仍然算 agent）。
async fn caller(kernel: &RemoteKernel, given: Option<&str>) -> Result<(TaskId, LogAuthor)> {
    let tasks = agent_session(kernel).await?;
    let author = if tasks.is_some() {
        LogAuthor::Agent
    } else {
        LogAuthor::Human
    };
    let id = match given {
        Some(raw) => parse_id(raw)?,
        None => pick_task(tasks.as_ref().ok_or_else(|| {
            anyhow::anyhow!("no task id given and this shell is not an agent session; pass one (see `yomi task list`)")
        })?)?,
    };
    Ok((id, author))
}

/// 不带编号时认定「说的是哪件事」：正在跑的那一件；轮次已经收口、agent
/// 还在接着说的时候，退到本会话唯一挂着的那一件。
fn pick_task(tasks: &SessionTasks) -> Result<TaskId> {
    let candidates = if tasks.running.is_empty() {
        &tasks.bound
    } else {
        &tasks.running
    };
    match candidates.as_slice() {
        [] => anyhow::bail!(
            "no task id given and no task is bound to this session; pass one (see `yomi task list`)"
        ),
        [only] => Ok(*only),
        many => anyhow::bail!(
            "this session has {} tasks ({}); pass the one you mean",
            many.len(),
            many.iter()
                .map(TaskId::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub struct CreateArgs {
    pub title: String,
    pub body: Option<String>,
    pub parent: Option<String>,
    pub project: Option<String>,
    pub session: Option<String>,
    pub source: Option<String>,
    pub start: bool,
}

pub async fn create(global: &GlobalArgs, args: CreateArgs) -> Result<()> {
    let kernel = connect().await?;
    // 任务会话在哪个目录跑，就是全局 `-d/--dir`（与 run / tui 同一个含义）：
    // 不再单开一个 `--work-dir`。
    let working_dir = match &global.dir {
        Some(dir) => Some(
            dir.canonicalize()
                .with_context(|| format!("no such directory: {}", dir.display()))?
                .display()
                .to_string(),
        ),
        None => None,
    };
    let task = kernel
        .task_create(NewTask {
            title: args.title,
            body: args.body.unwrap_or_default(),
            source: args.source,
            parent_id: match &args.parent {
                Some(raw) => Some(parse_id(raw)?),
                None => None,
            },
            project_id: args.project.map(|id| ProjectId::from(id.as_str())),
            working_dir,
            session_id: args.session.map(|id| SessionId::from(id.as_str())),
            template: None,
            start: args.start,
        })
        .await
        .context("Failed to create the task")?;
    // 一行说完：脚本与 agent 常拿第一列当编号，多打一行会打乱它们的解析。
    let note = if args.start {
        match &task.session_id {
            Some(session) => format!("  (handed to {session})"),
            None => "  (handed to a new session)".to_string(),
        }
    } else if task.session_id.is_none() {
        "  (open — comment on it to hand it to the agent)".to_string()
    } else {
        String::new()
    };
    println!("#{}  {}{note}", task.id, task.title);
    Ok(())
}

pub async fn list(
    global: &GlobalArgs,
    status: Option<String>,
    active: bool,
    session: Option<String>,
    limit: usize,
) -> Result<()> {
    if limit == 0 {
        anyhow::bail!("--limit must be at least 1");
    }
    let kernel = connect().await?;
    let status = match status {
        Some(raw) => Some(TaskStatus::parse(&raw).ok_or_else(|| {
            anyhow::anyhow!("unknown status: {raw} (open/blocked/done/cancelled)")
        })?),
        None => None,
    };
    let bound_to = match session {
        None => None,
        Some(id) if id.trim().is_empty() => Some(current_session(global).await?),
        Some(id) => Some(SessionId::from(id.trim())),
    };
    let rows = kernel
        .task_list(TaskFilter {
            status,
            parent_id: None,
            bound_to: bound_to.clone(),
            active_only: active,
            // 多取一条：刚好填满一页时不该说「还有更多」。
            limit: limit.saturating_add(1),
        })
        .await
        .context("Failed to list tasks")?;
    if rows.is_empty() {
        match (&bound_to, status) {
            (Some(session), _) => println!("No tasks on {}.", session.as_str()),
            (None, Some(status)) => println!("No {} tasks.", status.as_str()),
            (None, None) => println!("No tasks."),
        }
        return Ok(());
    }
    let truncated = rows.len() > limit;
    let rows: Vec<TaskSummary> = rows.into_iter().take(limit).collect();
    let mut table = Table::new();
    table
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(["ID", "STATUS", "LAST", "TITLE", "LAST ACTIVITY"]);
    for summary in &rows {
        table.add_row(summary_row(summary));
    }
    println!("{table}");
    if truncated {
        println!("(showing the {limit} most recent — raise --limit for more)");
    }
    Ok(())
}

fn summary_row(summary: &TaskSummary) -> Vec<String> {
    let task = &summary.task;
    let status = match (task.status, task.blocked_on) {
        (TaskStatus::Blocked, Some(on)) => format!("blocked:{}", on.as_str()),
        (status, _) => status.as_str().to_string(),
    };
    vec![
        format!("#{}", task.id),
        status,
        last_cell(summary),
        task.title.clone(),
        // 排序按「最近动静」，这一列也照同一个口径，别让人以为顺序乱了。
        fmt_local(
            &summary
                .last
                .as_ref()
                .map_or(task.updated_at, |entry| entry.created_at),
        ),
    ]
}

/// LAST 列：一眼看出「上一条是什么」，评论带一句正文。
fn last_cell(summary: &TaskSummary) -> String {
    if summary.running {
        return "running".to_string();
    }
    let Some(entry) = &summary.last else {
        return "-".to_string();
    };
    let text = match entry.kind {
        LogKind::Comment => {
            let who = match entry.author {
                LogAuthor::Human => "you",
                LogAuthor::Agent => "agent",
                LogAuthor::System => "system",
            };
            format!("{who}: {}", entry.body.trim().replace('\n', " "))
        }
        LogKind::TurnStarted => "turn started".to_string(),
        LogKind::TurnEnded => format!(
            "turn ended ({})",
            entry.reason.as_deref().unwrap_or("unknown")
        ),
        LogKind::Status => format!("status → {}", entry.reason.as_deref().unwrap_or("")),
        LogKind::Assign => format!(
            "assigned → {}",
            entry
                .session_id
                .as_ref()
                .map_or("-".to_string(), ToString::to_string)
        ),
        LogKind::Edit => format!("edited {}", entry.reason.as_deref().unwrap_or("fields")),
    };
    let mut cell: String = text.chars().take(40).collect();
    if cell.chars().count() < text.chars().count() {
        cell.push('…');
    }
    cell
}

pub async fn show(_global: &GlobalArgs, id: String) -> Result<()> {
    let kernel = connect().await?;
    let detail = kernel
        .task_show(&parse_id(&id)?)
        .await
        .context("Failed to load the task")?;
    print_detail(&detail);
    Ok(())
}

fn print_detail(detail: &TaskDetail) {
    let task = &detail.task;
    println!("#{}  {}", task.id, task.title);
    println!("status   : {}", task.status.as_str());
    if let Some(on) = task.blocked_on {
        println!(
            "blocked  : {}{}",
            on.as_str(),
            task.blocked_reason
                .as_deref()
                .map_or(String::new(), |r| format!(" — {r}"))
        );
    }
    if let Some(sid) = &task.session_id {
        println!("session  : {sid}");
    }
    if let Some(parent) = task.parent_id {
        println!("parent   : #{parent}");
    }
    if let Some(dir) = &task.working_dir {
        println!("work dir : {dir}");
    }
    if let Some(project) = &task.project_id {
        println!("project  : {}", project.0);
    }
    println!("source   : {}", task.source);
    println!(
        "turns    : {}{}",
        detail.turns,
        if detail.running { " (running)" } else { "" }
    );
    println!("created  : {}", fmt_local(&task.created_at));
    println!("updated  : {}", fmt_local(&task.updated_at));
    if let Some(closed) = &task.closed_at {
        println!("closed   : {}", fmt_local(closed));
    }
    if !task.body.trim().is_empty() {
        println!("\n{}\n", task.body.trim());
    }
    if detail.log_truncated {
        println!("(showing the most recent {} log entries)", detail.log.len());
    }
    if !detail.children.is_empty() {
        println!("subtasks:");
        for child in &detail.children {
            println!(
                "  #{}  {:<10} {}",
                child.id,
                child.status.as_str(),
                child.title
            );
        }
        println!();
    }
    if detail.log.is_empty() {
        println!("No activity yet.");
        return;
    }
    println!("log (new → old):");
    for entry in &detail.log {
        println!("{}", log_line(entry));
    }
}

fn log_line(entry: &kernel::storage::TaskLog) -> String {
    let who = match entry.author {
        LogAuthor::Human => "you",
        LogAuthor::Agent => "agent",
        LogAuthor::System => "•",
    };
    let head = format!("{}  {who:>5}", fmt_local(&entry.created_at));
    match entry.kind {
        LogKind::Comment => format!("{head}  {}", entry.body.trim()),
        LogKind::TurnStarted => format!("{head}  turn started"),
        LogKind::TurnEnded => format!(
            "{head}  turn ended ({})",
            entry.reason.as_deref().unwrap_or("unknown")
        ),
        LogKind::Status => {
            let reason = entry.reason.as_deref().unwrap_or("");
            let note = entry.body.trim();
            if note.is_empty() {
                format!("{head}  status → {reason}")
            } else {
                format!("{head}  status → {reason}  {note}")
            }
        }
        LogKind::Assign => {
            let session = entry
                .session_id
                .as_ref()
                .map_or("-".to_string(), ToString::to_string);
            format!("{head}  assigned → {session}  {}", entry.body.trim())
        }
        LogKind::Edit => {
            let what = entry.reason.as_deref().unwrap_or("fields");
            format!("{head}  edited {what}")
        }
    }
}

pub async fn comment(_global: &GlobalArgs, rest: Vec<String>, file: Option<String>) -> Result<()> {
    let kernel = connect().await?;
    let (id, text) = match (rest.as_slice(), file) {
        // `comment 12` 看着像「给 12 号补一句」，实际会把 `12` 当正文写进
        // 当前任务。宁可报错。
        ([only], None) if TaskId::parse(only).is_some() => anyhow::bail!(
            "{only} looks like a task id, not a comment; write `yomi task comment {only} \"…\"`"
        ),
        ([text], None) => (None, text.clone()),
        ([id, text], None) => (Some(id.as_str()), text.clone()),
        ([id], Some(path)) => (Some(id.as_str()), read_note(&path)?),
        ([], Some(path)) => (None, read_note(&path)?),
        (_, Some(_)) => anyhow::bail!("--file takes no text argument"),
        _ => anyhow::bail!("usage: yomi task comment [<task-id>] <text> | --file <path>"),
    };
    let (task_id, author) = caller(&kernel, id).await?;
    let task = kernel
        .task_comment(&task_id, author, text.trim().to_string())
        .await
        .context("Failed to write the comment")?;
    println!("#{}  comment recorded ({})", task.id, task.status.as_str());
    if task.is_terminal() {
        println!("(task is closed — the agent was not woken)");
    }
    Ok(())
}

/// 改标题 / 正文：只改这两个字段，不动状态、不投递。
pub async fn update(
    _global: &GlobalArgs,
    id: String,
    title: Option<String>,
    body: Option<String>,
) -> Result<()> {
    if title.is_none() && body.is_none() {
        anyhow::bail!("nothing to update: pass --title and/or --body");
    }
    let kernel = connect().await?;
    // 身份和 comment / status 一样看调用方：agent 在轮内改文档不该记成「人」。
    let (task_id, author) = caller(&kernel, Some(&id)).await?;
    let task = kernel
        .task_update(&task_id, TaskEdit { title, body }, author)
        .await
        .context("Failed to update the task")?;
    println!("#{}  {}", task.id, task.title);
    Ok(())
}

/// 改绑会话：只改绑定，不投递（要跑起来就写评论）。
pub async fn assign(
    _global: &GlobalArgs,
    id: String,
    session: Option<String>,
    new: bool,
) -> Result<()> {
    let kernel = connect().await?;
    let task_id = parse_id(&id)?;
    let target = match (session, new) {
        (Some(raw), false) => AssignTarget::Session(SessionId::from(raw.as_str())),
        (None, true) => AssignTarget::New,
        _ => anyhow::bail!("pass exactly one of --session <sess_…> / --new"),
    };
    let (_id, author) = caller(&kernel, Some(&id)).await?;
    let task = kernel
        .task_assign(&task_id, target, author)
        .await
        .context("Failed to move the task")?;
    println!(
        "#{}  {}  {}",
        task.id,
        task.status.as_str(),
        task.session_id
            .as_ref()
            .map_or("-".to_string(), ToString::to_string)
    );
    println!("(moved — comment on it to hand it to the agent)");
    Ok(())
}

pub async fn status(
    _global: &GlobalArgs,
    status: String,
    id: Option<String>,
    note: Option<String>,
    on: Option<String>,
    reason: Option<String>,
) -> Result<()> {
    let kernel = connect().await?;
    // `--note` 与 `--on/--reason` 各有归属：前者是「说一句」，后者是
    // 「卡在什么上」。给错地方就报错，不静默丢掉人打的字。
    if (on.is_some() || reason.is_some()) && status != "blocked" {
        anyhow::bail!("--on/--reason only apply to `blocked`; put the note in --note");
    }
    let change = match status.as_str() {
        "done" => StatusChange::Done { note },
        "cancelled" => StatusChange::Cancelled { note },
        "open" => StatusChange::Open { note },
        "failed" => anyhow::bail!(
            "a task has no 'failed' status — the turn's outcome is already in the log; \
             use `done`, `blocked`, or leave it open"
        ),
        "blocked" => {
            if note.is_some() {
                anyhow::bail!("`blocked` takes its explanation in --reason, not --note");
            }
            let raw = on.unwrap_or_else(|| BlockedOn::Human.as_str().to_string());
            let Some(on) = BlockedOn::parse(&raw) else {
                anyhow::bail!("unknown --on value: {raw} (human / dependency / environment)");
            };
            StatusChange::Blocked { on, reason }
        }
        other if TaskId::parse(other).is_some() => {
            anyhow::bail!("the status comes first: `yomi task status done {other}`")
        }
        other => anyhow::bail!("unknown status: {other} (open / blocked / done / cancelled)"),
    };
    let (task_id, author) = caller(&kernel, id.as_deref()).await?;
    let task = kernel
        .task_status(&task_id, change, author)
        .await
        .context("Failed to change the task status")?;
    println!("#{}  {}", task.id, task.status.as_str());
    Ok(())
}
