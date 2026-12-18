//! `SQLite` implementation of [`TaskStore`].

use super::{
    BlockedOn, LogAuthor, LogKind, Task, TaskActivity, TaskCounts, TaskFilter, TaskLog, TaskStatus,
    TaskStore, TaskTemplate,
};
use crate::storage::storage_err;
use crate::types::{ProjectId, Result, SessionId, TaskId};
use async_trait::async_trait;
use sqlx::sqlite::SqlitePool;
use std::collections::HashMap;

/// 时间列一律 RFC3339 文本（与 `cron_jobs` 一致）。
mod ts {
    use crate::storage::storage_err;
    use crate::types::Result;
    use chrono::{DateTime, Utc};

    pub fn fmt(t: DateTime<Utc>) -> String {
        t.to_rfc3339()
    }

    pub fn parse(s: &str) -> Result<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(s)
            .map(|d| d.with_timezone(&Utc))
            .map_err(|e| storage_err(format!("bad timestamp {s}: {e}")))
    }

    pub fn parse_opt(s: Option<&str>) -> Result<Option<DateTime<Utc>>> {
        s.map(parse).transpose()
    }
}

pub struct SqliteTaskStore {
    pool: SqlitePool,
}

impl SqliteTaskStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// 一次「改几列 + 追加日志」的事务：返回 (有没有改到行, 日志 seq)。
    async fn write(
        &self,
        query: sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
        task_id: TaskId,
        logs: &[TaskLog],
    ) -> Result<(bool, Vec<i64>)> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| storage_err(format!("failed to begin task write: {e}")))?;
        let done = query
            .execute(&mut *tx)
            .await
            .map_err(|e| storage_err(format!("failed to save task: {e}")))?;
        if done.rows_affected() == 0 {
            return Ok((false, Vec::new()));
        }
        let seqs = append_logs(&mut tx, task_id, logs).await?;
        tx.commit()
            .await
            .map_err(|e| storage_err(format!("failed to commit task write: {e}")))?;
        Ok((true, seqs))
    }
}

/// 同一个事务里追加日志，返回各自的 `seq`。串了任务编号的日志整批拒掉：
/// 那是调用方的代码错，落库只会把两个任务的时间线搅在一起。
async fn append_logs(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    task_id: TaskId,
    logs: &[TaskLog],
) -> Result<Vec<i64>> {
    let mut seqs = Vec::with_capacity(logs.len());
    for entry in logs {
        if entry.task_id != task_id {
            return Err(storage_err(format!(
                "log entry for task {} cannot be written with task {task_id}",
                entry.task_id
            )));
        }
        let seq = append_log_query(entry)
            .fetch_one(&mut **tx)
            .await
            .map_err(|e| storage_err(format!("failed to append task log: {e}")))?;
        seqs.push(seq);
    }
    Ok(seqs)
}

fn append_log_query(
    entry: &TaskLog,
) -> sqlx::query::QueryScalar<'_, sqlx::Sqlite, i64, sqlx::sqlite::SqliteArguments> {
    sqlx::query_scalar(SQL_APPEND_LOG)
        .bind(entry.task_id.0)
        .bind(entry.kind.as_str())
        .bind(entry.author.as_str())
        .bind(entry.body.as_str())
        .bind(entry.session_id.as_ref().map(|id| id.as_str()))
        .bind(entry.reason.as_deref())
        .bind(entry.ref_seq)
        .bind(ts::fmt(entry.created_at))
}

/// 模板存 JSON；序列化失败是代码问题，不能写成空串（那样的行之后永远读不出来）。
fn template_json(task: &Task) -> Result<Option<String>> {
    task.template
        .as_ref()
        .map(|t| {
            serde_json::to_string(t).map_err(|e| storage_err(format!("bad task template: {e}")))
        })
        .transpose()
}

#[derive(sqlx::FromRow)]
struct TaskRow {
    id: i64,
    title: String,
    body: String,
    status: String,
    blocked_on: Option<String>,
    blocked_reason: Option<String>,
    blocked_at: Option<String>,
    parent_id: Option<i64>,
    depth: i64,
    session_id: Option<String>,
    creator_session_id: Option<String>,
    owner_session_id: Option<String>,
    template: Option<String>,
    project_id: Option<String>,
    working_dir: Option<String>,
    source: String,
    created_at: String,
    updated_at: String,
    closed_at: Option<String>,
}

/// `LIMIT` 的取值：0 表示调用方没给，按默认页算；过大的值别溢出成负数
/// ——SQLite 把 `LIMIT -1` 读成「不设上限」。
fn to_sql_limit(limit: usize) -> i64 {
    match limit {
        0 => 100,
        n => i64::try_from(n).unwrap_or(i64::MAX),
    }
}

// 这些 SELECT 的列清单是编译期常量（`TASK_COLS` / `LOG_COLS` 的同一份），
// sqlx 0.9 要求 SQL 为 `&'static str`，故逐条写成字面量而不是 `format!`。
const SQL_GET_TASK: &str = "SELECT id, title, body, status, blocked_on, blocked_reason, blocked_at, parent_id, depth, session_id, creator_session_id, owner_session_id, template, project_id, working_dir, source, created_at, updated_at, closed_at FROM tasks WHERE id = ?";
const SQL_LIST_LOG: &str = "SELECT task_id, seq, kind, author, body, session_id, reason, ref_seq, created_at FROM task_log WHERE task_id = ? ORDER BY seq DESC LIMIT ?";
const SQL_LIST_COMMENTS: &str = "SELECT task_id, seq, kind, author, body, session_id, reason, ref_seq, created_at FROM task_log WHERE task_id = ? AND kind = 'comment' AND author != 'system' AND TRIM(body) != '' ORDER BY seq DESC LIMIT ?";
const SQL_LAST_STATUS_NOTE: &str = "SELECT task_id, seq, kind, author, body, session_id, reason, ref_seq, created_at FROM task_log WHERE task_id = ?1 AND kind = 'status' AND TRIM(body) != '' AND (?2 IS NULL OR seq != ?2) ORDER BY seq DESC LIMIT 1";
const SQL_MAX_ACTIVITY_SEQ: &str = "SELECT COALESCE(MAX(seq), 0) FROM task_log WHERE task_id = ? AND kind NOT IN ('turn_started', 'turn_ended') AND NOT (kind = 'comment' AND author = 'system')";
const SQL_LAST_TURN_END: &str = "SELECT reason FROM task_log WHERE task_id = ? AND kind = 'turn_ended' ORDER BY seq DESC LIMIT 1";
const SQL_TURN_COUNT: &str =
    "SELECT COUNT(*) FROM task_log WHERE task_id = ? AND kind = 'turn_started'";
const SQL_COUNT_BY_STATUS: &str = "SELECT status, COUNT(*) FROM tasks GROUP BY status";
const SQL_BOUND_TASKS: &str =
    "SELECT id FROM tasks WHERE session_id = ? AND status NOT IN ('done', 'cancelled') ORDER BY created_at";
/// 启动对账取悬空轮次：一个任务可能同时挂着多条未收口轮次（`Stopped` 丢了
/// 又起了新轮），这里一行一轮全部带回，由服务层逐一补 `turn_ended`。
const SQL_DANGLING: &str = "SELECT l.task_id, l.seq, l.kind, l.author, l.body, l.session_id, l.reason, l.ref_seq, l.created_at FROM task_log l JOIN task_open_turn o ON o.task_id = l.task_id AND o.seq = l.seq WHERE l.created_at < ? ORDER BY l.created_at ASC";

/// 关一轮：只有那一轮真的开着（`turn_started` 在、且没人扫过尾）才写，
/// 条件写在语句里——重放与并发都不会写出第二条。
/// 「这一轮还开着吗」只问视图：开与关的判据定义在 `task_open_turn` 一处。
const SQL_CLOSE_TURN: &str = "INSERT INTO task_log (task_id, seq, kind, author, body, session_id, reason, ref_seq, created_at) SELECT ?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM task_log WHERE task_id = ?1), 'turn_ended', 'system', '', NULL, ?3, ?2, ?4 WHERE EXISTS (SELECT 1 FROM task_open_turn o WHERE o.task_id = ?1 AND o.seq = ?2) RETURNING seq";

/// 追加日志：`seq` 在任务内自增，`RETURNING` 带回分配到的值。
const SQL_APPEND_LOG: &str = "INSERT INTO task_log (task_id, seq, kind, author, body, session_id, reason, ref_seq, created_at) SELECT ?1, COALESCE(MAX(seq), 0) + 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 FROM task_log WHERE task_id = ?1 RETURNING seq";

/// 只写文档那几列：别的列留给各自的写入方，谁也不拿旧快照盖别人。
const SQL_SAVE_DOC: &str = "UPDATE tasks SET title = ?, body = ?, updated_at = ? WHERE id = ?";

/// 只写状态那几列。终态不可改写：晚到的写入碰到已结案的任务就当没发生，
/// 而不是把 `done` 覆盖成 `blocked`；非轮次日志 `MAX(seq)` 做乐观并发守卫（CAS），
/// 读快照之后落地的评论/状态/改绑同样挡住晚到的状态覆盖（子查询在 `UPDATE`
/// 拿到写锁后求值，与并发写事务串行）。轮次开关账不算冲突。
const SQL_SAVE_STATUS: &str = "UPDATE tasks SET status = ?, blocked_on = ?, blocked_reason = ?, blocked_at = ?, closed_at = ?, updated_at = ? WHERE id = ? AND status NOT IN ('done', 'cancelled') AND (SELECT COALESCE(MAX(seq), 0) FROM task_log WHERE task_id = tasks.id AND kind NOT IN ('turn_started', 'turn_ended') AND NOT (kind = 'comment' AND author = 'system')) = ?";

/// 人重开已 `done` 任务的专用窄写：只允许 `done` → `open`，不碰 `cancelled`。
const SQL_REOPEN_DONE: &str = "UPDATE tasks SET status = 'open', blocked_on = ?, blocked_reason = ?, blocked_at = ?, closed_at = ?, updated_at = ? WHERE id = ? AND status = 'done'";

/// 只写绑定那一列：换会话不该把状态或文档顺手带走。
const SQL_SAVE_SESSION: &str = "UPDATE tasks SET session_id = ?, updated_at = ? WHERE id = ? AND status NOT IN ('done', 'cancelled')";

/// 只写 owner 那一列：转让跟进方不该把执行绑定或文档顺手带走。
const SQL_SAVE_OWNER: &str = "UPDATE tasks SET owner_session_id = ?, updated_at = ? WHERE id = ? AND status NOT IN ('done', 'cancelled')";

impl TryFrom<TaskRow> for Task {
    type Error = crate::types::KernelError;

    fn try_from(r: TaskRow) -> Result<Self> {
        let status = TaskStatus::parse(&r.status)
            .ok_or_else(|| storage_err(format!("unknown task status: {}", r.status)))?;
        let template = match r.template {
            Some(json) => Some(
                serde_json::from_str::<TaskTemplate>(&json)
                    .map_err(|e| storage_err(format!("bad task template json: {e}")))?,
            ),
            None => None,
        };
        Ok(Self {
            id: TaskId(r.id),
            title: r.title,
            body: r.body,
            status,
            blocked_on: match r.blocked_on.as_deref() {
                Some(raw) => Some(
                    BlockedOn::parse(raw)
                        .ok_or_else(|| storage_err(format!("unknown blocked_on value: {raw}")))?,
                ),
                None => None,
            },
            blocked_reason: r.blocked_reason,
            blocked_at: ts::parse_opt(r.blocked_at.as_deref())?,
            parent_id: r.parent_id.map(TaskId),
            depth: usize::try_from(r.depth)
                .map_err(|_| storage_err(format!("bad task depth: {}", r.depth)))?,
            session_id: r.session_id.map(|s| SessionId::from(s.as_str())),
            creator_session_id: r.creator_session_id.map(|s| SessionId::from(s.as_str())),
            owner_session_id: r.owner_session_id.map(|s| SessionId::from(s.as_str())),
            template,
            project_id: r.project_id.map(|s| ProjectId::from(s.as_str())),
            working_dir: r.working_dir,
            source: r.source,
            created_at: ts::parse(&r.created_at)?,
            updated_at: ts::parse(&r.updated_at)?,
            closed_at: ts::parse_opt(r.closed_at.as_deref())?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct LogRow {
    task_id: i64,
    seq: i64,
    kind: String,
    author: String,
    body: String,
    session_id: Option<String>,
    reason: Option<String>,
    ref_seq: Option<i64>,
    created_at: String,
}

impl TryFrom<LogRow> for TaskLog {
    type Error = crate::types::KernelError;

    fn try_from(r: LogRow) -> Result<Self> {
        let kind = LogKind::parse(&r.kind)
            .ok_or_else(|| storage_err(format!("unknown log kind: {}", r.kind)))?;
        let author = LogAuthor::parse(&r.author)
            .ok_or_else(|| storage_err(format!("unknown log author: {}", r.author)))?;
        Ok(Self {
            task_id: TaskId(r.task_id),
            seq: r.seq,
            kind,
            author,
            body: r.body,
            session_id: r.session_id.map(|s| SessionId::from(s.as_str())),
            reason: r.reason,
            ref_seq: r.ref_seq,
            created_at: ts::parse(&r.created_at)?,
        })
    }
}

/// 列表用的行：最近一条非轮次日志 + 未收口轮次与最近一次收尾的时间（推导 `last_turn`）。
#[derive(sqlx::FromRow)]
struct ActivityRow {
    #[sqlx(flatten)]
    log: LogRow,
    /// 未收口那轮的开始时间（`None` = 账本里没有开着的轮次）。
    open_at: Option<String>,
    /// 最近一次收尾的时间（判断「跑过但轮次已收口」要看它）。
    last_end_at: Option<String>,
}

#[async_trait]
impl TaskStore for SqliteTaskStore {
    async fn insert_task(&self, task: &Task) -> Result<TaskId> {
        let template = template_json(task)?;
        // 编号由库分配（自增主键），`RETURNING id` 带回。
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO tasks (title, body, status, blocked_on, blocked_reason, blocked_at, \
             parent_id, depth, session_id, creator_session_id, owner_session_id, template, project_id, working_dir, source, \
             created_at, updated_at, closed_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             RETURNING id",
        )
        .bind(&task.title)
        .bind(&task.body)
        .bind(task.status.as_str())
        .bind(task.blocked_on.map(BlockedOn::as_str))
        .bind(&task.blocked_reason)
        .bind(task.blocked_at.map(ts::fmt))
        .bind(task.parent_id.map(|id| id.0))
        .bind(task.depth as i64)
        .bind(task.session_id.as_ref().map(|id| id.as_str()))
        .bind(task.creator_session_id.as_ref().map(|id| id.as_str()))
        .bind(task.owner_session_id.as_ref().map(|id| id.as_str()))
        .bind(template)
        .bind(task.project_id.as_ref().map(|id| id.as_str()))
        .bind(&task.working_dir)
        .bind(&task.source)
        .bind(ts::fmt(task.created_at))
        .bind(ts::fmt(task.updated_at))
        .bind(task.closed_at.map(ts::fmt))
        .fetch_one(&self.pool)
        .await
        .map_err(|e| storage_err(format!("failed to insert task: {e}")))?;
        Ok(TaskId(id))
    }

    async fn get_task(&self, id: &TaskId) -> Result<Option<Task>> {
        let row = sqlx::query_as::<_, TaskRow>(SQL_GET_TASK)
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to load task: {e}")))?;
        row.map(Task::try_from).transpose()
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>> {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT id, title, body, status, blocked_on, blocked_reason, blocked_at, parent_id, \
             depth, session_id, creator_session_id, owner_session_id, template, project_id, working_dir, source, created_at, \
             updated_at, closed_at FROM tasks WHERE 1 = 1",
        );
        if let Some(status) = filter.status {
            qb.push(" AND status = ").push_bind(status.as_str());
        }
        if let Some(parent) = &filter.parent_id {
            qb.push(" AND parent_id = ").push_bind(parent.0);
        }
        if let Some(session) = &filter.bound_to {
            qb.push(" AND session_id = ").push_bind(session.as_str());
        }
        if filter.active_only {
            qb.push(" AND status NOT IN ('done', 'cancelled')");
        }
        // 按「最近动静」新→旧：看最近一条非轮次日志（纯 `turn_started`/`turn_ended`
        // 开关账不该把卡片预览刷成 `turn ended · completed`，也不该靠轮次收尾顶榜）；
        // 时刻相同的按编号倒序，顺序稳定。
        qb.push(
            " ORDER BY COALESCE((SELECT created_at FROM task_log WHERE task_id = tasks.id \
             AND kind NOT IN ('turn_started', 'turn_ended') \
             AND NOT (kind = 'comment' AND author = 'system') ORDER BY seq DESC LIMIT 1), \
             updated_at) DESC, id DESC",
        );
        // 调用方传 0 或天文数字时给一个能编进 SQL 的值：`LIMIT -1` 在
        // SQLite 里是「不设上限」，别让溢出把分页悄悄变成全量。
        let limit = to_sql_limit(filter.limit);
        qb.push(" LIMIT ").push_bind(limit);

        let rows = qb
            .build_query_as::<TaskRow>()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to list tasks: {e}")))?;
        rows.into_iter().map(Task::try_from).collect()
    }

    async fn last_turn_end(&self, task_id: &TaskId) -> Result<Option<Option<String>>> {
        let reason: Option<Option<String>> = sqlx::query_scalar(SQL_LAST_TURN_END)
            .bind(task_id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to read the last turn end: {e}")))?;
        Ok(reason)
    }

    async fn counts(&self) -> Result<TaskCounts> {
        let rows: Vec<(String, i64)> = sqlx::query_as(SQL_COUNT_BY_STATUS)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to count tasks: {e}")))?;
        let mut counts = TaskCounts::default();
        for (status, n) in rows {
            let n = n.max(0) as usize;
            match status.as_str() {
                "open" => counts.open = n,
                "blocked" => counts.blocked = n,
                "review" => counts.review = n,
                "done" => counts.done = n,
                "cancelled" => counts.cancelled = n,
                other => tracing::warn!(status = other, "unknown task status in the ledger"),
            }
        }
        Ok(counts)
    }

    async fn save_doc(&self, task: &Task, logs: &[TaskLog]) -> Result<Vec<i64>> {
        let query = sqlx::query(SQL_SAVE_DOC)
            .bind(&task.title)
            .bind(&task.body)
            .bind(ts::fmt(task.updated_at))
            .bind(task.id.0);
        let (written, seqs) = self.write(query, task.id, logs).await?;
        // 行不存在就是调用方拿了个没插库的任务（`Task::new` 的编号是 0）：
        // 静默成功会让「改好了」变成一句空话。
        if !written {
            return Err(storage_err(format!("task {} does not exist", task.id)));
        }
        Ok(seqs)
    }

    async fn save_status(
        &self,
        task: &Task,
        logs: &[TaskLog],
        expected_seq: i64,
    ) -> Result<Option<Vec<i64>>> {
        let query = sqlx::query(SQL_SAVE_STATUS)
            .bind(task.status.as_str())
            .bind(task.blocked_on.map(BlockedOn::as_str))
            .bind(&task.blocked_reason)
            .bind(task.blocked_at.map(ts::fmt))
            .bind(task.closed_at.map(ts::fmt))
            .bind(ts::fmt(task.updated_at))
            .bind(task.id.0)
            .bind(expected_seq);
        let (written, seqs) = self.write(query, task.id, logs).await?;
        Ok(written.then_some(seqs))
    }

    async fn reopen_done(&self, task: &Task, logs: &[TaskLog]) -> Result<Option<Vec<i64>>> {
        let query = sqlx::query(SQL_REOPEN_DONE)
            .bind(task.blocked_on.map(BlockedOn::as_str))
            .bind(&task.blocked_reason)
            .bind(task.blocked_at.map(ts::fmt))
            .bind(task.closed_at.map(ts::fmt))
            .bind(ts::fmt(task.updated_at))
            .bind(task.id.0);
        let (written, seqs) = self.write(query, task.id, logs).await?;
        Ok(written.then_some(seqs))
    }

    async fn save_session(&self, task: &Task, logs: &[TaskLog]) -> Result<Option<Vec<i64>>> {
        let query = sqlx::query(SQL_SAVE_SESSION)
            .bind(task.session_id.as_ref().map(|id| id.as_str()))
            .bind(ts::fmt(task.updated_at))
            .bind(task.id.0);
        let (written, seqs) = self.write(query, task.id, logs).await?;
        Ok(written.then_some(seqs))
    }

    async fn save_owner(&self, task: &Task, logs: &[TaskLog]) -> Result<Option<Vec<i64>>> {
        let query = sqlx::query(SQL_SAVE_OWNER)
            .bind(task.owner_session_id.as_ref().map(|id| id.as_str()))
            .bind(ts::fmt(task.updated_at))
            .bind(task.id.0);
        let (written, seqs) = self.write(query, task.id, logs).await?;
        Ok(written.then_some(seqs))
    }

    async fn append_log(&self, entry: &TaskLog) -> Result<i64> {
        append_log_query(entry)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to append task log: {e}")))
    }

    async fn list_log(&self, task_id: &TaskId, limit: usize) -> Result<Vec<TaskLog>> {
        let limit = to_sql_limit(limit);
        let rows = sqlx::query_as::<_, LogRow>(SQL_LIST_LOG)
            .bind(task_id.0)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to list task log: {e}")))?;
        rows.into_iter().map(TaskLog::try_from).collect()
    }

    async fn list_comments(&self, task_id: &TaskId, limit: usize) -> Result<Vec<TaskLog>> {
        let limit = to_sql_limit(limit);
        let rows = sqlx::query_as::<_, LogRow>(SQL_LIST_COMMENTS)
            .bind(task_id.0)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to list task comments: {e}")))?;
        rows.into_iter().map(TaskLog::try_from).collect()
    }

    async fn last_status_note(
        &self,
        task_id: &TaskId,
        exclude_seq: Option<i64>,
    ) -> Result<Option<TaskLog>> {
        let row = sqlx::query_as::<_, LogRow>(SQL_LAST_STATUS_NOTE)
            .bind(task_id.0)
            .bind(exclude_seq)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to read last status note: {e}")))?;
        row.map(TaskLog::try_from).transpose()
    }

    async fn max_activity_seq(&self, task_id: &TaskId) -> Result<i64> {
        let seq: i64 = sqlx::query_scalar(SQL_MAX_ACTIVITY_SEQ)
            .bind(task_id.0)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to read max activity seq: {e}")))?;
        Ok(seq)
    }

    async fn has_open_turn_for_session(
        &self,
        task_id: &TaskId,
        session_ids: &[SessionId],
    ) -> Result<bool> {
        if session_ids.is_empty() {
            return Ok(false);
        }
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT EXISTS(SELECT 1 FROM task_open_turn WHERE task_id = ",
        );
        qb.push_bind(task_id.0).push(" AND session_id IN (");
        let mut ids = qb.separated(", ");
        for sid in session_ids {
            ids.push_bind(sid.as_str());
        }
        qb.push("))");
        let exists: i64 = qb
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to check open turn session: {e}")))?;
        Ok(exists != 0)
    }

    async fn turn_count(&self, task_id: &TaskId) -> Result<usize> {
        let count: i64 = sqlx::query_scalar(SQL_TURN_COUNT)
            .bind(task_id.0)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to count task turns: {e}")))?;
        Ok(count as usize)
    }

    async fn close_turn(&self, task_id: &TaskId, turn_seq: i64, reason: &str) -> Result<bool> {
        let seq: Option<i64> = sqlx::query_scalar(SQL_CLOSE_TURN)
            .bind(task_id.0)
            .bind(turn_seq)
            .bind(reason)
            .bind(ts::fmt(chrono::Utc::now()))
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to close task turn: {e}")))?;
        Ok(seq.is_some())
    }

    async fn activity(&self, task_ids: &[TaskId]) -> Result<HashMap<TaskId, TaskActivity>> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT l.task_id, l.seq, l.kind, l.author, l.body, l.session_id, l.reason, \
             l.ref_seq, l.created_at, \
             (SELECT o.created_at FROM task_open_turn o WHERE o.task_id = l.task_id \
              ORDER BY o.seq DESC LIMIT 1) AS open_at, \
             (SELECT e.created_at FROM task_log e WHERE e.task_id = l.task_id \
              AND e.kind = 'turn_ended' ORDER BY e.seq DESC LIMIT 1) AS last_end_at \
             FROM task_log l \
             WHERE l.seq = COALESCE( \
               (SELECT MAX(seq) FROM task_log t WHERE t.task_id = l.task_id \
                AND t.kind NOT IN ('turn_started', 'turn_ended') \
                AND NOT (t.kind = 'comment' AND t.author = 'system')), \
               (SELECT MAX(seq) FROM task_log t2 WHERE t2.task_id = l.task_id)) \
               AND l.task_id IN (",
        );
        let mut ids = qb.separated(", ");
        for id in task_ids {
            ids.push_bind(id.0);
        }
        qb.push(")");
        let rows = qb
            .build_query_as::<ActivityRow>()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to load task activity: {e}")))?;
        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            let last_turn = if row.open_at.is_some() {
                Some(LogKind::TurnStarted)
            } else if row.last_end_at.is_some() {
                Some(LogKind::TurnEnded)
            } else {
                None
            };
            let entry = TaskLog::try_from(row.log)?;
            out.insert(
                entry.task_id,
                TaskActivity {
                    last: entry,
                    last_turn,
                },
            );
        }
        Ok(out)
    }

    async fn tasks_bound_to_session(&self, session_id: &SessionId) -> Result<Vec<TaskId>> {
        let ids: Vec<i64> = sqlx::query_scalar(SQL_BOUND_TASKS)
            .bind(session_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to list session tasks: {e}")))?;
        Ok(ids.into_iter().map(TaskId).collect())
    }

    async fn dangling_turns(&self, before: chrono::DateTime<chrono::Utc>) -> Result<Vec<TaskLog>> {
        let rows = sqlx::query_as::<_, LogRow>(SQL_DANGLING)
            .bind(ts::fmt(before))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| storage_err(format!("failed to scan dangling turns: {e}")))?;
        rows.into_iter().map(TaskLog::try_from).collect()
    }
}
