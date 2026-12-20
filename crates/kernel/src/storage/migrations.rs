//! Database migration system for `SQLite` storage
//!
//! Tracks schema version in `_schema_migrations` table and applies
//! pending migrations in order.

use crate::types::{KernelError, Result};
use sqlx::sqlite::SqlitePool;
use tracing::{info, warn};

/// Current schema version - bump this when adding new migrations
pub const CURRENT_SCHEMA_VERSION: i64 = 34;

/// A single database migration (can contain multiple SQL statements)
struct Migration {
    version: i64,
    name: &'static str,
    sqls: &'static [&'static str],
}

/// List of all migrations in order
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 0,
        name: "initial_schema",
        sqls: &[
            r"CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                parent_id TEXT,
                title TEXT,
                message_count INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (parent_id) REFERENCES sessions(id) ON DELETE SET NULL
            );",
            r"CREATE INDEX IF NOT EXISTS idx_sessions_updated_at
               ON sessions(updated_at DESC);",
        ],
    },
    Migration {
        version: 1,
        name: "add_working_dir",
        sqls: &[r"ALTER TABLE sessions ADD COLUMN working_dir TEXT;"],
    },
    Migration {
        version: 3,
        name: "add_token_usage",
        sqls: &[
            r"CREATE TABLE token_usage (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                agent_id TEXT NOT NULL,
                prompt_tokens INTEGER NOT NULL,
                completion_tokens INTEGER NOT NULL,
                total_tokens INTEGER NOT NULL,
                cached_tokens INTEGER,
                model TEXT,
                provider TEXT,
                usage_type TEXT NOT NULL CHECK(usage_type IN ('normal', 'subagent', 'compactor')),
                created_at TEXT NOT NULL
            );",
            r"CREATE INDEX idx_token_session ON token_usage(session_id);",
            r"CREATE INDEX idx_token_type ON token_usage(session_id, usage_type);",
        ],
    },
    Migration {
        version: 4,
        name: "add_projects",
        sqls: &[
            r"CREATE TABLE projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                dir TEXT NOT NULL UNIQUE,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            );",
            r"CREATE UNIQUE INDEX idx_projects_dir ON projects(dir);",
            r"ALTER TABLE sessions ADD COLUMN project_id TEXT;",
            r"CREATE INDEX idx_sessions_project_id ON sessions(project_id);",
        ],
    },
    Migration {
        version: 5,
        name: "add_auto_approve_level",
        sqls: &[r"ALTER TABLE sessions ADD COLUMN auto_approve_level TEXT;"],
    },
    Migration {
        version: 6,
        name: "add_cron_jobs",
        sqls: &[
            r"CREATE TABLE cron_jobs (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                schedule TEXT NOT NULL,
                action TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('active', 'paused', 'completed', 'failed')),
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                next_run_at TEXT,
                last_run_at TEXT,
                run_count INTEGER NOT NULL DEFAULT 0,
                max_runs INTEGER,
                expires_at TEXT,
                last_error TEXT
            );",
            r"CREATE INDEX idx_cron_jobs_status_next_run ON cron_jobs(status, next_run_at);",
            r"CREATE INDEX idx_cron_jobs_next_run_active ON cron_jobs(next_run_at) WHERE status = 'active';",
        ],
    },
    Migration {
        version: 7,
        name: "add_session_pinned_emoji",
        sqls: &[
            r"ALTER TABLE sessions ADD COLUMN is_pinned INTEGER NOT NULL DEFAULT 0;",
            r"ALTER TABLE sessions ADD COLUMN icon_emoji TEXT;",
        ],
    },
    Migration {
        version: 8,
        name: "pinned_sessions_table",
        sqls: &[
            r"CREATE TABLE pinned_sessions (
                session_id TEXT PRIMARY KEY,
                icon_emoji TEXT,
                pinned_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );",
            r"CREATE INDEX idx_pinned_sessions_pinned_at ON pinned_sessions(pinned_at DESC);",
            r"ALTER TABLE sessions DROP COLUMN is_pinned;",
            r"ALTER TABLE sessions DROP COLUMN icon_emoji;",
        ],
    },
    Migration {
        version: 9,
        name: "add_channel_session_mappings",
        sqls: &[
            r"CREATE TABLE channel_session_mappings (
                channel_name TEXT NOT NULL,
                external_chat_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (channel_name, external_chat_id)
            );",
            r"CREATE INDEX idx_channel_mapping_session ON channel_session_mappings(session_id);",
        ],
    },
    Migration {
        version: 10,
        name: "add_channel_routing_columns",
        sqls: &[
            r"ALTER TABLE channel_session_mappings ADD COLUMN actual_chat_id TEXT;",
            r"ALTER TABLE channel_session_mappings ADD COLUMN reply_msg_id TEXT;",
            r"UPDATE channel_session_mappings SET actual_chat_id = external_chat_id WHERE actual_chat_id IS NULL;",
        ],
    },
    Migration {
        version: 11,
        name: "remove_agent_id_from_token_usage",
        sqls: &[r"ALTER TABLE token_usage DROP COLUMN agent_id;"],
    },
    Migration {
        version: 12,
        name: "add_agent_id_to_token_usage",
        sqls: &[r"ALTER TABLE token_usage ADD COLUMN agent_id TEXT;"],
    },
    Migration {
        version: 13,
        name: "add_session_model_key",
        sqls: &[r"ALTER TABLE sessions ADD COLUMN model_key TEXT;"],
    },
    Migration {
        version: 14,
        name: "add_favorite_answers",
        sqls: &[
            r"CREATE TABLE favorite_answers (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                message_id TEXT NOT NULL,
                session_title TEXT,
                content TEXT NOT NULL,
                note TEXT,
                favorited_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                message_created_at DATETIME
            );",
            r"CREATE UNIQUE INDEX idx_favorite_answers_message
               ON favorite_answers(session_id, message_id);",
            r"CREATE INDEX idx_favorite_answers_time
               ON favorite_answers(favorited_at DESC);",
        ],
    },
    Migration {
        version: 15,
        name: "add_channel_history_cursors",
        sqls: &[r"CREATE TABLE channel_history_cursors (
                channel_name TEXT NOT NULL,
                container_id TEXT NOT NULL,
                cursor_ts INTEGER NOT NULL,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (channel_name, container_id)
            );"],
    },
    Migration {
        version: 16,
        name: "add_channel_doc_permission_requests",
        sqls: &[
            r"CREATE TABLE channel_doc_permission_requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel_name TEXT NOT NULL,
                file_token TEXT NOT NULL,
                file_type TEXT NOT NULL,
                permission TEXT NOT NULL,
                remark TEXT,
                applicant_users TEXT NOT NULL DEFAULT '[]',
                applicant_chats TEXT NOT NULL DEFAULT '[]',
                applicant_departments TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT 'pending',
                notify_msg_ids TEXT NOT NULL DEFAULT '[]',
                resolved_by TEXT,
                resolved_perm TEXT,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                resolved_at DATETIME
            );",
            r"CREATE INDEX idx_channel_perm_requests_status
               ON channel_doc_permission_requests(channel_name, status);",
        ],
    },
    Migration {
        version: 17,
        name: "add_channel_run_subscriptions",
        sqls: &[
            r"CREATE TABLE channel_run_subscriptions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel_name TEXT NOT NULL,
                scope_key TEXT NOT NULL,
                chat_id TEXT NOT NULL,
                recursive INTEGER NOT NULL DEFAULT 0,
                subscriber_open_id TEXT NOT NULL,
                target_chat_id TEXT,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(channel_name, scope_key, subscriber_open_id)
            );",
            r"CREATE INDEX idx_channel_run_subs_match
               ON channel_run_subscriptions(channel_name, chat_id);",
        ],
    },
    Migration {
        version: 18,
        name: "add_channel_mention_overrides",
        sqls: &[r"CREATE TABLE channel_mention_overrides (
                channel_name TEXT NOT NULL,
                container_id TEXT NOT NULL,
                require_mention INTEGER NOT NULL,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (channel_name, container_id)
            );"],
    },
    Migration {
        version: 19,
        name: "cron_jobs_unique_name",
        sqls: &[
            // 存量重名：每组只保留最新（updated_at 大者，rowid 决胜）的一条，
            // 其余改名加 #dup- 后缀——不删行，留人工清理的余地。
            r"UPDATE cron_jobs
               SET name = name || '#dup-' || substr(id, 1, 8)
               WHERE EXISTS (
                   SELECT 1 FROM cron_jobs newer
                   WHERE newer.name = cron_jobs.name
                     AND (newer.updated_at > cron_jobs.updated_at
                          OR (newer.updated_at = cron_jobs.updated_at
                              AND newer.rowid > cron_jobs.rowid))
               );",
            r"CREATE UNIQUE INDEX IF NOT EXISTS idx_cron_jobs_name ON cron_jobs(name);",
        ],
    },
    Migration {
        version: 20,
        name: "add_session_template",
        sqls: &[r"ALTER TABLE sessions ADD COLUMN template TEXT;"],
    },
    Migration {
        version: 21,
        // 列已应用但当前无代码使用（tools_block 机制简化拆除后刻意休眠，
        // 见 docs/archive/agent-harness.md P1；重新启用时 git 历史可溯）
        name: "add_session_tools_block",
        sqls: &[r"ALTER TABLE sessions ADD COLUMN tools_block TEXT;"],
    },
    Migration {
        version: 22,
        name: "add_channel_rit_overrides",
        sqls: &[r"CREATE TABLE channel_rit_overrides (
                channel_name TEXT NOT NULL,
                chat_id TEXT NOT NULL,
                reply_in_thread INTEGER NOT NULL,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (channel_name, chat_id)
            );"],
    },
    Migration {
        version: 23,
        name: "add_cron_precheck",
        sqls: &[r"ALTER TABLE cron_jobs ADD COLUMN precheck TEXT;"],
    },
    Migration {
        version: 24,
        // channel watch（/watch）：mappings 增 kind 列
        // （'normal'|'watch'）——watch-on 时该 chat 会话的投递抑制
        // 判据，同时承载开关状态（on=watch，off=normal；一行制，无需
        // 独立开关表）。
        name: "add_channel_watch",
        sqls: &[
            r"ALTER TABLE channel_session_mappings ADD COLUMN kind TEXT NOT NULL DEFAULT 'normal';",
        ],
    },
    Migration {
        version: 25,
        // session 级覆盖的通用袋（JSON object，NULL=无覆盖）：此后
        // session 级旋钮（首个：context_window，见
        // docs/design/session-context-window.md）都进这个袋，不再一个
        // 旋钮一列。更新走 json_set/json_remove 原子按键写。
        name: "add_session_settings",
        sqls: &[r"ALTER TABLE sessions ADD COLUMN settings TEXT;"],
    },
    Migration {
        // 版本号跳过 26：开发库历史上被一个从未发布的迁移
        // `add_ext_installs` 盖过 26 的戳（该迁移在发布前被撤，见
        // bf74c423），生产库的 `_schema_migrations` 停在 26。版本化迁移
        // 只在 version > 现存最大版本时执行，故必须取 27 才能在那些库上
        // 真正跑到。
        version: 27,
        // 文档评论会话粒度从「每评论组一个 session」改为「每文档一个」：
        // mapping key 旧为 `doc:{file_type}:{file_token}:{comment_id}`，
        // 新为 `doc:{file_type}:{file_token}`。存量行重写为文档键，并把
        // 原 comment_id 段落到 reply_msg_id —— 它现在是该会话的投递目标
        //（局部评论＝评论组 id，全文评论＝'whole' 哨兵）。同一文档的多行
        // 折叠为一行（同键 OR REPLACE 后留一），旧行的历史对话不再可达。
        // 仅动 `doc:` 前缀且恰好四段的行；聊天/话题键不受影响。
        name: "doc_comment_session_per_document",
        sqls: &[
            r"WITH legacy AS (
                SELECT channel_name, external_chat_id AS old_key, session_id,
                       actual_chat_id, kind, created_at,
                       instr(external_chat_id, ':') AS p1
                FROM channel_session_mappings
                WHERE external_chat_id LIKE 'doc:%:%:%'
              ),
              seg1 AS (
                SELECT *, substr(old_key, p1 + 1) AS rest1 FROM legacy
              ),
              seg2 AS (
                SELECT *, instr(rest1, ':') AS p2,
                       substr(rest1, instr(rest1, ':') + 1) AS rest2
                FROM seg1
              ),
              seg3 AS (
                SELECT *, instr(rest2, ':') AS p3,
                       substr(rest2, instr(rest2, ':') + 1) AS comment_id
                FROM seg2
              )
              INSERT OR REPLACE INTO channel_session_mappings
                (channel_name, external_chat_id, session_id, actual_chat_id, reply_msg_id, kind, created_at)
              SELECT channel_name,
                     substr(old_key, 1, p1 + p2 + p3 - 1),
                     session_id, actual_chat_id, comment_id, kind, created_at
              FROM seg3;",
            r"DELETE FROM channel_session_mappings WHERE external_chat_id LIKE 'doc:%:%:%';",
        ],
    },
    Migration {
        version: 28,
        // 出生来源（user / channel / cron / ext / subagent）。建列即带
        // 默认值：存量行一律 'user'，不做历史回填——旧的 cron 会话仍留在
        // 主列表里，可手动删。
        name: "add_session_origin",
        sqls: &[
            r"ALTER TABLE sessions ADD COLUMN origin TEXT NOT NULL DEFAULT 'user';",
            r"CREATE INDEX IF NOT EXISTS idx_sessions_origin ON sessions(origin);",
        ],
    },
    Migration {
        // 任务账本：task = 一件事，task_log = 它的日志（评论与轮次记账，
        // 只追加）。一次执行就是 turn_started → turn_ended 的一段，收尾那条
        // 用 ref_seq 指回它关的那一轮——按引用配对，不靠「最后一条轮次事件」
        // 推断。详见 docs/design/task-system.md。
        //
        // 账本没发过版，所以这一版直接建最终形态；早先开发库里的 `runs`
        // 表（砍掉的 design）与旧形状的账本表一并清掉，不做 ALTER 补丁。
        version: 30,
        name: "task_ledger",
        sqls: &[
            r"DROP TABLE IF EXISTS runs;",
            r"DROP TABLE IF EXISTS task_log;",
            r"DROP TABLE IF EXISTS tasks;",
            r"CREATE TABLE tasks (
                id INTEGER PRIMARY KEY,
                title TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL,
                blocked_on TEXT,
                blocked_reason TEXT,
                blocked_at TEXT,
                parent_id INTEGER,
                depth INTEGER NOT NULL DEFAULT 0,
                session_id TEXT,
                template TEXT,
                project_id TEXT,
                working_dir TEXT,
                source TEXT NOT NULL DEFAULT 'cli',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                closed_at TEXT
            );",
            r"CREATE INDEX idx_tasks_status ON tasks(status);",
            r"CREATE INDEX idx_tasks_parent ON tasks(parent_id);",
            r"CREATE INDEX idx_tasks_session ON tasks(session_id);",
            r"CREATE TABLE task_log (
                task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                seq INTEGER NOT NULL,
                kind TEXT NOT NULL,
                author TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '',
                session_id TEXT,
                reason TEXT,
                ref_seq INTEGER,
                created_at TEXT NOT NULL,
                PRIMARY KEY (task_id, seq)
            );",
            // 列表排序按「最近动静」，走 `(task_id, created_at)`；收口的
            // `NOT EXISTS` 按 `(task_id, kind, ref_seq)` 找，同一棵索引够用。
            r"CREATE INDEX idx_task_log_task_time ON task_log(task_id, created_at);",
            r"CREATE INDEX idx_task_log_turn ON task_log(task_id, kind, ref_seq);",
            // 「还没收口的轮次」= 有开始、没有指回它的结束。读侧四处要用，
            // 建成视图，只有一份定义。
            // 开发库上跑过早期版本的工作树时这个视图可能已经存在，重建。
            r"DROP VIEW IF EXISTS task_open_turn;",
            r"CREATE VIEW task_open_turn AS
                SELECT l.task_id, l.seq, l.session_id, l.created_at
                FROM task_log l
                WHERE l.kind = 'turn_started'
                  AND NOT EXISTS (
                      SELECT 1 FROM task_log e
                      WHERE e.task_id = l.task_id
                        AND e.kind = 'turn_ended'
                        AND e.ref_seq = l.seq
                  );",
        ],
    },
    Migration {
        version: 31,
        name: "task_creator_session",
        sqls: &["ALTER TABLE tasks ADD COLUMN creator_session_id TEXT;"],
    },
    Migration {
        version: 32,
        name: "add_project_instruction",
        sqls: &["ALTER TABLE projects ADD COLUMN instruction TEXT NOT NULL DEFAULT '';"],
    },
    Migration {
        version: 33,
        name: "task_owner_session",
        sqls: &["ALTER TABLE tasks ADD COLUMN owner_session_id TEXT;"],
    },
    Migration {
        version: 34,
        name: "cron_precheck_skip_tracking",
        sqls: &[
            "ALTER TABLE cron_jobs ADD COLUMN last_skipped_at TEXT;",
            "ALTER TABLE cron_jobs ADD COLUMN last_skip_reason TEXT;",
        ],
    },
];

/// Initialize migrations table and run pending migrations
pub async fn run_migrations(pool: &SqlitePool) -> Result<()> {
    // For SQLite memory mode, we need to ensure all operations use the same connection.
    // We use pool.begin() to get a transaction which manages its own connection.
    // Begin transaction for all migration operations
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| KernelError::storage(format!("Failed to begin migration transaction: {e}")))?;

    // Ensure migrations table exists (this is idempotent, safe inside transaction)
    sqlx::query(
        r"CREATE TABLE IF NOT EXISTS _schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| KernelError::storage(format!("Failed to create _schema_migrations table: {e}")))?;

    // Get current version
    let current_version: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(version), -1) FROM _schema_migrations")
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| KernelError::storage(format!("Failed to query schema version: {e}")))?;

    info!("Current database schema version: {}", current_version);

    // Find and apply pending migrations
    for migration in MIGRATIONS {
        if migration.version > current_version {
            info!(
                "Applying migration {}: {}...",
                migration.version, migration.name
            );

            // Execute each SQL statement in the migration
            for sql in migration.sqls {
                sqlx::query(*sql).execute(&mut *tx).await.map_err(|e| {
                    KernelError::storage(format!(
                        "Failed to apply migration {} ({}): SQL: {}: {e}",
                        migration.version,
                        migration.name,
                        sql.trim()
                    ))
                })?;
            }

            // Update schema version
            sqlx::query(
                "INSERT OR REPLACE INTO _schema_migrations (version, name, applied_at) VALUES (?, ?, CURRENT_TIMESTAMP)",
            )
            .bind(migration.version)
            .bind(migration.name)
            .execute(&mut *tx)
            .await
            .map_err(|e| KernelError::storage(format!("Failed to update schema version: {e}")))?;

            info!("Migration {} applied successfully", migration.version);
        }
    }

    // Verify final version matches expected
    let final_version: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(version), -1) FROM _schema_migrations")
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| {
                KernelError::storage(format!("Failed to query final schema version: {e}"))
            })?;

    if final_version == CURRENT_SCHEMA_VERSION {
        info!("Database schema is up to date (version {})", final_version);
    } else {
        warn!(
            "Database schema version ({}) does not match expected version ({}). \
             Some migrations may have been skipped.",
            final_version, CURRENT_SCHEMA_VERSION
        );
    }

    // Commit all migration operations
    tx.commit().await.map_err(|e| {
        KernelError::storage(format!("Failed to commit migration transaction: {e}"))
    })?;

    Ok(())
}

#[cfg(test)]
#[path = "migrations_test.rs"]
mod tests;
