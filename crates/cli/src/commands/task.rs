//! `yomi task` — 任务账本的 CLI 面。
//!
//! 所有操作经 `KernelApi`（daemon 的 RPC），不直接碰库：任务的唯一写入口
//! 在 daemon 里的 `TaskService`。子命令覆盖建卡（`create`）、查询（`list` /
//! `show`）、评论（`comment`）、改文档（`update`）、状态（`status`）与改派
//! （`assign` 改执行方、`set-owner` 改验收/跟进 owner）。
//!
//! 轮内身份：agent 在任务轮次里跑命令时，`YOMI_SESSION_ID` 已经由内核
//! 注入；`comment` / `status` 缺 task id 时就靠它回查「这个会话在跑哪件
//! 事」，命令上不必带 id。
//!
//! 设计：`docs/design/task-system.md`。

use crate::args::GlobalArgs;
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Local, Utc};
use comfy_table::Table;
use kernel::client::{KernelApi, RemoteKernel, SessionTasks};
use kernel::storage::{LogAuthor, LogKind, TaskFilter, TaskStatus};
use kernel::tasks::{
    AssignTarget, Caller, CommentInput, NewTask, StatusChange, TaskDetail, TaskEdit, TaskSummary,
};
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

/// 只读命令（`list --session`）里裸 `--session` 认定的「当前会话」：agent 的 shell
/// 带着内核注入的 `YOMI_SESSION_ID`；人直接在终端敲命令时没有这个变量，退到这个
/// 目录最后用过的会话。写操作一律走 `own_session_for_write`，不做目录回退。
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
                "this shell has no session of its own; pass `--session <sess_…>` with the \
                 one you mean"
            )
        })?;
    Ok(SessionId::from(id.as_str()))
}

/// 写操作（`assign` / `set-owner`）裸 `--session` 只认 `$YOMI_SESSION_ID`：
/// 人在终端漏写会话 id 时不能把执行方或 owner 静默改到目录最近用过的无关会话上。
fn own_session_for_write() -> Result<SessionId> {
    caller_session_id().ok_or_else(|| {
        anyhow::anyhow!(
            "no $YOMI_SESSION_ID for bare --session; pass --session <sess_…> explicitly"
        )
    })
}

/// 内核给 agent 的 shell 注入的 `$YOMI_SESSION_ID`（原样透传给 daemon 校验）。
fn caller_session_id() -> Option<SessionId> {
    let raw = std::env::var(kernel::utils::env::YOMI_SESSION_ID).ok()?;
    let raw = raw.trim();
    (!raw.is_empty()).then(|| SessionId::from(raw))
}

fn caller() -> Caller {
    Caller::from_session(caller_session_id())
}

/// 省略 task id 时回查本会话在跑或唯一绑定的任务（给了 id 就直接用，
/// 身份由 daemon 校验 `caller_session_id`）。
async fn resolve_task_id(kernel: &RemoteKernel, given: Option<&str>) -> Result<TaskId> {
    if let Some(raw) = given {
        return parse_id(raw);
    }
    let Some(session) = caller_session_id() else {
        anyhow::bail!(
            "no task id given and this shell is not an agent session; pass one (see `yomi task list`)"
        );
    };
    let tasks = kernel
        .tasks_of_session(&session)
        .await
        .context("Failed to resolve the current task from $YOMI_SESSION_ID")?;
    pick_task(tasks.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "session {session} is not known to this daemon; pass a task id explicitly (subagents: pass the parent session's task id)"
        )
    })?)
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
            "no task id given and no task is bound to this session; pass a task id explicitly (subagents: pass the parent session's task id; see `yomi task list`)"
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
    pub assignee: Option<String>,
    pub owner: Option<String>,
    pub source: Option<String>,
    pub start: bool,
    pub json: bool,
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
            session_id: args
                .assignee
                .map(|id| SessionId::from(id.trim()))
                .filter(|id| !id.as_str().is_empty()),
            owner_session_id: args
                .owner
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .map(SessionId::from),
            caller: caller(),
            template: None,
            start: args.start,
        })
        .await
        .context("Failed to create the task")?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&task)?);
        return Ok(());
    }
    // 一行说完：脚本与 agent 常拿第一列当编号，assignee 放末尾。
    // `--start` 保持原格式（脚本按子串匹配）；未 `--start` 明说尚未投递，避免以为已在跑。
    let note = if args.start {
        match &task.session_id {
            Some(session) => format!("  (assignee: {session})"),
            None => "  (open — no assignee yet)".to_string(),
        }
    } else {
        match &task.session_id {
            Some(session) => format!(
                "  (assignee: {session}; not delivered — starts on a comment from a human or non-assignee owner/creator)"
            ),
            None => "  (open — no assignee yet; not delivered — a comment starts delivery and creates a session)".to_string(),
        }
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
            anyhow::anyhow!("unknown status: {raw} (open/blocked/review/done/cancelled)")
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
    print_rows(&rows);
    if truncated {
        println!("(showing the {limit} most recent — raise --limit for more)");
    }
    Ok(())
}

/// 一行一件的格子：两种排版共用这一份取数。
struct ListRow {
    id: String,
    status: String,
    age: String,
    title: String,
    last: String,
}

impl ListRow {
    fn of(summary: &TaskSummary) -> Self {
        let task = &summary.task;
        Self {
            id: format!("#{}", task.id),
            status: match (task.status, task.blocked_on) {
                (TaskStatus::Blocked, Some(on)) => format!("blocked:{}", on.as_str()),
                (status, _) => status.as_str().to_string(),
            },
            age: when_cell(summary),
            title: task.title.clone(),
            last: last_cell(summary),
        }
    }
}

/// 最近一条非轮次日志的短摘要（多候选消歧时不用只看标题猜）。
pub(super) fn last_cell(summary: &TaskSummary) -> String {
    let Some(entry) = &summary.last else {
        return String::new();
    };
    let raw = match entry.kind {
        LogKind::Status if entry.body.trim().is_empty() => {
            entry.reason.as_deref().unwrap_or("status")
        }
        LogKind::Comment | LogKind::Status | LogKind::Assign => entry.body.trim(),
        LogKind::Edit => entry.reason.as_deref().unwrap_or("edited"),
        LogKind::TurnEnded => entry.reason.as_deref().unwrap_or("turn ended"),
        LogKind::TurnStarted => "turn started",
    };
    let one_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = one_line.chars();
    let head: String = chars.by_ref().take(40).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn print_rows(rows: &[TaskSummary]) {
    let mut table = Table::new();
    table.set_header(["ID", "STATUS", "AGE", "TITLE", "LAST"]);
    for summary in rows {
        let row = ListRow::of(summary);
        table.add_row([row.id, row.status, row.age, row.title, row.last]);
    }
    crate::output::print_table(&mut table);
}

/// 最近动静：在跑就写跑了多久，否则写离现在多久。排序与这一列同一个口径。
fn when_cell(summary: &TaskSummary) -> String {
    if let Some(since) = &summary.running_since {
        return format!("running {}", ago(since));
    }
    let at = summary
        .last
        .as_ref()
        .map_or(&summary.task.updated_at, |entry| &entry.created_at);
    ago(at)
}

/// 相对时间：比 `12-05 18:44` 短，也比它一眼看出来新不新。要精确时刻用 `show`。
fn ago(at: &DateTime<Utc>) -> String {
    let seconds = (Utc::now() - *at).num_seconds().max(0);
    match seconds {
        s if s < 60 => "now".to_string(),
        s if s < 3_600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3_600),
        s if s < 86_400 * 30 => format!("{}d ago", s / 86_400),
        _ => at.with_timezone(&Local).format("%m-%d").to_string(),
    }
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
    if let Some(creator) = &task.creator_session_id {
        println!("creator  : {creator}");
    }
    // owner 行格式 `owner    : <id> (...)`：冒号后首 token 恒为显式 owner 会话 id
    //（脚本取 id：`awk -F': *' '$1=="owner"{print $2}' | awk '{print $1}'`），
    // 失效回退与「跟随 creator」说明放括号后缀里。
    if let Some(explicit) = &task.owner_session_id {
        if detail.owner_session_missing {
            match &detail.resolved_owner_session_id {
                Some(resolved) if Some(resolved) == task.creator_session_id.as_ref() => {
                    println!("owner    : {explicit} (missing — falling back to creator {resolved})")
                }
                Some(resolved) => {
                    println!("owner    : {explicit} (missing — falls back to {resolved})")
                }
                None => println!("owner    : {explicit} (missing — not notified)"),
            }
        } else {
            println!("owner    : {explicit}");
        }
    } else if let Some(creator) = &task.creator_session_id {
        println!("owner    : {creator} (follows creator)");
    } else {
        println!(
            "owner    : (none — panel review only; review/blocked are not pushed to any session)"
        );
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
    let mut line = match entry.kind {
        LogKind::Comment => format!("{head}  {}", indent_after_first_line(entry.body.trim())),
        LogKind::TurnStarted => format!("{head}  turn started"),
        LogKind::TurnEnded => format!(
            "{head}  turn ended ({})",
            entry.reason.as_deref().unwrap_or("unknown")
        ),
        LogKind::Status => {
            let reason = entry.reason.as_deref().unwrap_or("");
            let note = entry.body.trim();
            match note {
                "" => format!("{head}  status → {reason}"),
                // 多行 note 另起一块缩进排：接在状态后面会把后面每条日志的
                // 起始位置顶掉，日志就不好扫了。
                note if note.contains('\n') => {
                    format!(
                        "{head}  status → {reason}\n             {}",
                        indent_after_first_line(note)
                    )
                }
                note => format!("{head}  status → {reason}  {note}"),
            }
        }
        LogKind::Assign => {
            let session = entry
                .session_id
                .as_ref()
                .map_or("-".to_string(), ToString::to_string);
            format!(
                "{head}  assigned → {session}  {}",
                indent_after_first_line(entry.body.trim())
            )
        }
        LogKind::Edit => {
            let what = entry.reason.as_deref().unwrap_or("fields");
            format!("{head}  edited {what}")
        }
    };
    // 行尾补会话短 id（取末 6 位，避开同批 ULID 相同的时间戳前缀）：改派或多会话并存时
    // 看得出每个轮次/状态/评论属于哪个会话；assign 行上面已单独打印目标会话，不重复加。
    // 后缀只在行尾，保持 `status → {reason}  {note}` 等既有行内格式不变。
    if entry.kind != LogKind::Assign {
        if let Some(sid) = entry.session_id.as_ref() {
            let s = sid.to_string();
            let tail = &s[s.len().saturating_sub(6)..];
            line.push_str(&format!("  (…{tail})"));
        }
    }
    line
}

/// 多行正文的续行缩进：不缩的话，后面每条日志的起始位置都被顶掉，扫不动。
fn indent_after_first_line(text: &str) -> String {
    text.replace('\n', "\n             ")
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
    let task_id = resolve_task_id(&kernel, id).await?;
    let input = CommentInput {
        body: text.trim().to_string(),
        caller: caller(),
    };
    let task = kernel
        .task_comment(&task_id, input)
        .await
        .context("Failed to write the comment")?;
    println!("#{}  comment recorded ({})", task.id, task.status.as_str());
    if task.is_terminal() {
        println!("(task is closed — no notification sent)");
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
    let task_id = parse_id(&id)?;
    let task = kernel
        .task_update(&task_id, TaskEdit { title, body }, caller())
        .await
        .context("Failed to update the task")?;
    println!("#{}  {}", task.id, task.title);
    Ok(())
}

/// 改绑会话：改绑定并给新会话投递信封、撤回旧会话排队信封（指派给自己当前会话时不重复投递）。
pub async fn assign(
    _global: &GlobalArgs,
    id: String,
    session: Option<String>,
    new: bool,
) -> Result<()> {
    let kernel = connect().await?;
    let task_id = parse_id(&id)?;
    let target = match (session, new) {
        (None, true) => AssignTarget::New,
        (Some(raw), false) => {
            let raw = raw.trim().to_string();
            let session = if raw.is_empty() {
                own_session_for_write()?
            } else {
                SessionId::from(raw.as_str())
            };
            AssignTarget::Session(session)
        }
        _ => anyhow::bail!("pass exactly one of --session [<sess_…>] / --new"),
    };
    let own_session = caller_session_id();
    let before_session = kernel
        .task_show(&task_id)
        .await
        .context("Failed to read task before assign")?
        .task
        .session_id;
    let task = kernel
        .task_assign(&task_id, target, caller())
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
    if before_session.is_some() && before_session == task.session_id {
        println!(
            "(already bound to the target session — no change and no duplicate envelope sent. If you are the assignee, submit with `yomi task status review {} --note \"交付内容与验证结果\"`)",
            task.id
        );
    } else if task.status != TaskStatus::Open {
        println!(
            "(binding updated only: task is {}; not delivered while in review/blocked — reopen with `yomi task status open {}` to deliver; any queued envelopes on a previous session are retracted on a best-effort basis)",
            task.status.as_str(),
            task.id
        );
    } else if own_session.is_some() && own_session == task.session_id {
        println!(
            "(bound to your current session — no duplicate envelope sent; start working now and submit with `yomi task status review {} --note \"交付内容与验证结果\"`)",
            task.id
        );
    } else {
        println!(
            "(task envelope delivered to the new session via Steer; any queued envelopes on a previous session are retracted on a best-effort basis, its running turns are not stopped. Owner is not sent a separate assign notice)"
        );
    }
    if let Ok(detail) = kernel.task_show(&task_id).await {
        let others: Vec<String> = detail
            .running_sessions
            .iter()
            .filter(|sid| Some(*sid) != task.session_id.as_ref())
            .map(ToString::to_string)
            .collect();
        if !others.is_empty() {
            println!(
                "(note: {} still running this task — not cancelled; their open turns can still submit review)",
                others.join(", ")
            );
        }
    }
    Ok(())
}

pub async fn set_owner(
    _global: &GlobalArgs,
    id: String,
    session: Option<String>,
    clear: bool,
) -> Result<()> {
    let kernel = connect().await?;
    let task_id = parse_id(&id)?;
    let owner = match (session, clear) {
        (None, true) => None,
        (Some(raw), false) => {
            let raw = raw.trim().to_string();
            Some(if raw.is_empty() {
                own_session_for_write()?
            } else {
                SessionId::from(raw.as_str())
            })
        }
        _ => anyhow::bail!("pass exactly one of --session [<sess_…>] / --clear"),
    };
    let task = kernel
        .task_set_owner(&task_id, owner, caller())
        .await
        .context("Failed to set the task owner")?;
    let owner = task
        .effective_owner()
        .map_or("none".to_string(), ToString::to_string);
    println!("#{}  {}  (owner: {owner})", task.id, task.title);
    if task.effective_owner().is_none() {
        println!("(no owner or creator session: updates are not pushed to any session; review on the Tasks panel)");
    }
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
    // 两条只有 CLI 才说得出的提示；其余校验与 RPC、GUI 共用 `StatusChange::parse`。
    if status == "failed" {
        anyhow::bail!(
            "a task has no 'failed' status — use `yomi task status blocked <id> --on human --reason \"what blocks you\"` \
             when you cannot continue (or need an answer), or `yomi task status review <id> --note \"deliverables so far\"` \
             to submit results for review (omit <id> only inside an assignee's own task turn)"
        );
    }
    if TaskId::parse(&status).is_some() {
        anyhow::bail!(
            "the status comes first: `yomi task status <status> {status}` (status: open / blocked / review / done / cancelled)"
        );
    }
    let change =
        StatusChange::parse(&status, note, on, reason).map_err(|e| anyhow::anyhow!("{e}"))?;
    let task_id = resolve_task_id(&kernel, id.as_deref()).await?;
    let task = kernel
        .task_status(&task_id, change, caller())
        .await
        .context("Failed to change the task status")?;
    println!("#{}  {}", task.id, task.status.as_str());
    // agent shell 里贴近决策点提醒停轮（首行 `#id  status` 保持不变，不破坏脚本解析）。
    if caller_session_id().is_some() {
        match task.status {
            TaskStatus::Review => println!(
                "(submitted for review — end this turn now and wait for feedback; do not keep working on this task)"
            ),
            TaskStatus::Blocked => println!(
                "(blocked — end this turn now; do not sleep or poll for unblock. New instructions arrive as new input)"
            ),
            TaskStatus::Done | TaskStatus::Cancelled => println!(
                "(task closed — end this turn now; further comments are only logged and notify no one)"
            ),
            TaskStatus::Open => {}
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "task_test.rs"]
mod tests;
