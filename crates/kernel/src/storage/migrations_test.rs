use super::*;

async fn get_current_version(pool: &SqlitePool) -> Result<i64> {
    // Check if table exists first (for SQLite memory mode where each query might use different connection)
    let table_exists: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='_schema_migrations'",
    )
    .fetch_one(pool)
    .await
    .unwrap_or(false);

    if !table_exists {
        return Ok(-1);
    }

    // Check if _schema_migrations has any entries
    let version: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM _schema_migrations")
        .fetch_optional(pool)
        .await
        .map_err(|e| KernelError::storage(format!("Failed to query schema version: {e}")))?;

    Ok(version.unwrap_or(-1))
}

async fn create_test_pool() -> SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap()
}

// 合成库迁移记录直接置于 v18/v26/v27/v29，仅补建后续迁移涉及的表；
// v32 访问 projects，而起点版本 > 4 不会重跑 v4，故需补建该表。
async fn create_legacy_cron_jobs_table(pool: &SqlitePool) {
    sqlx::query("CREATE TABLE IF NOT EXISTS cron_jobs (id TEXT PRIMARY KEY);")
        .execute(pool)
        .await
        .unwrap();
}

async fn create_legacy_projects_table(pool: &SqlitePool) {
    sqlx::query(
        r"CREATE TABLE projects (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            dir TEXT NOT NULL UNIQUE,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn test_migrations_run_in_order() {
    let pool = create_test_pool().await;

    // Check initial version
    let initial_version = get_current_version(&pool).await.unwrap();
    assert_eq!(initial_version, -1, "Initial version should be -1");

    // Run migrations
    run_migrations(&pool).await.unwrap();

    // Check version
    let version = get_current_version(&pool).await.unwrap();
    assert_eq!(
        version, CURRENT_SCHEMA_VERSION,
        "Schema version should match current"
    );

    // Verify sessions table was created
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sessions'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1, "sessions table should exist");

    // Verify working_dir column exists (from migration 1)
    let has_working_dir: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('sessions') WHERE name = 'working_dir'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        has_working_dir,
        "working_dir column should exist after migration 1"
    );
}

#[tokio::test]
async fn test_migrations_are_idempotent() {
    let pool = create_test_pool().await;

    // Run migrations twice
    run_migrations(&pool).await.unwrap();
    run_migrations(&pool).await.unwrap();

    // Should still be at correct version
    let version = get_current_version(&pool).await.unwrap();
    assert!(version >= 0);
}

#[tokio::test]
async fn test_migrations_table_tracks_versions() {
    let pool = create_test_pool().await;

    run_migrations(&pool).await.unwrap();

    // Check that all migrations are recorded
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();

    assert_eq!(
        count,
        MIGRATIONS.len() as i64,
        "All migrations should be recorded"
    );

    // Check migration names are stored
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM _schema_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();

    for (i, migration) in MIGRATIONS.iter().enumerate() {
        assert_eq!(names[i], migration.name, "Migration name should match");
    }
}

#[tokio::test]
async fn migration_28_defaults_existing_sessions_to_user() {
    let pool = create_test_pool().await;

    // 模拟「停在 v27、sessions 里已有数据」的库：迁移 v28 加列必须既
    // 建得起来（NOT NULL 需要默认值），又让存量行落到 'user'。
    sqlx::query(
        r"CREATE TABLE _schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO _schema_migrations (version, name) VALUES (27, 'doc_comment_session_per_document')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        r"CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO sessions (id) VALUES ('sess_legacy')")
        .execute(&pool)
        .await
        .unwrap();
    create_legacy_projects_table(&pool).await;
    create_legacy_cron_jobs_table(&pool).await;

    run_migrations(&pool).await.unwrap();

    let origin: String = sqlx::query_scalar("SELECT origin FROM sessions WHERE id = 'sess_legacy'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(origin, "user", "存量会话一律落在 user，不进折叠组");
}

#[tokio::test]
async fn migration_27_collapses_doc_comment_keys_by_document() {
    let pool = create_test_pool().await;

    // 模拟「生产库」状态：_schema_migrations 停在 26（一个从未发布的
    // dev 迁移盖的戳），mappings 里是旧的每评论组 doc 键。验证 v27 迁移
    // 在这种情况下仍会执行（版本号 26 会被跳过，故本迁移取 27）。
    sqlx::query(
        r"CREATE TABLE _schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO _schema_migrations (version, name) VALUES (26, 'add_ext_installs')")
        .execute(&pool)
        .await
        .unwrap();
    // 后续迁移会碰 sessions 表（v28 加 origin 列）；假库里给一张最小表。
    sqlx::query(
        r"CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r"CREATE TABLE channel_session_mappings (
            channel_name TEXT NOT NULL,
            external_chat_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            actual_chat_id TEXT,
            reply_msg_id TEXT,
            kind TEXT NOT NULL DEFAULT 'normal',
            PRIMARY KEY (channel_name, external_chat_id)
        );",
    )
    .execute(&pool)
    .await
    .unwrap();

    // 同一文档的三个评论组（两个局部 + 一个全文）+ 另一文档一个 + 一行聊天。
    for (key, sid, anchor, kind) in [
        ("doc:docx:tokA:1001", "sessA", "", "normal"),
        ("doc:docx:tokA:1002", "sessB", "", "normal"),
        ("doc:docx:tokA:whole", "sessC", "", "normal"),
        ("doc:docx:tokB:2001", "sessD", "", "normal"),
        ("oc_chat1", "sessX", "oc_chat1", "normal"),
    ] {
        sqlx::query(
            "INSERT INTO channel_session_mappings
               (channel_name, external_chat_id, session_id, actual_chat_id, reply_msg_id, kind)
             VALUES ('feishu', ?, ?, ?, NULL, ?)",
        )
        .bind(key)
        .bind(sid)
        .bind(anchor)
        .bind(kind)
        .execute(&pool)
        .await
        .unwrap();
    }
    create_legacy_projects_table(&pool).await;
    create_legacy_cron_jobs_table(&pool).await;

    run_migrations(&pool).await.unwrap();

    // 旧四段 doc 键全部消失。
    let legacy: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM channel_session_mappings WHERE external_chat_id LIKE 'doc:%:%:%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(legacy, 0, "no legacy four-segment doc keys remain");

    // 每个文档恰好一行；投递目标落到 reply_msg_id（保留折叠时所留行的那条）。
    let docs: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT external_chat_id, session_id, reply_msg_id FROM channel_session_mappings
         WHERE external_chat_id LIKE 'doc:%' ORDER BY external_chat_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(docs.len(), 2, "one mapping row per document");
    assert_eq!(docs[0].0, "doc:docx:tokA");
    assert_eq!(docs[1].0, "doc:docx:tokB");
    assert_eq!(docs[1].2.as_deref(), Some("2001"), "single-doc target kept");
    // tokA collapsed three rows into one; the kept target matches its session.
    let expected = match docs[0].1.as_str() {
        "sessA" => "1001",
        "sessB" => "1002",
        "sessC" => "whole",
        other => panic!("unexpected kept session {other}"),
    };
    assert_eq!(docs[0].2.as_deref(), Some(expected));

    // 聊天行不受影响。
    let chat: (String, Option<String>) = sqlx::query_as(
        "SELECT session_id, reply_msg_id FROM channel_session_mappings WHERE external_chat_id = 'oc_chat1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(chat, ("sessX".to_string(), None));

    let version = get_current_version(&pool).await.unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
}

#[tokio::test]
async fn migration_19_dedupes_cron_job_names() {
    let pool = create_test_pool().await;

    // 模拟 v18 状态：迁移记录停在 18，cron_jobs 是旧 schema（name 无唯一约束）
    sqlx::query(
        r"CREATE TABLE _schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO _schema_migrations (version, name) VALUES (18, 'add_channel_mention_overrides')",
    )
    .execute(&pool)
    .await
    .unwrap();
    // v18 存量库里还有 sessions 表（v0 建立，后续 v20 要 ALTER 它）
    sqlx::query(
        r"CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            parent_id TEXT,
            title TEXT,
            message_count INTEGER NOT NULL DEFAULT 0
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    // channel_session_mappings（v9 建立，后续 v24 要 ALTER 它）
    sqlx::query(
        r"CREATE TABLE channel_session_mappings (
            channel_name TEXT NOT NULL,
            external_chat_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            actual_chat_id TEXT,
            reply_msg_id TEXT,
            PRIMARY KEY (channel_name, external_chat_id)
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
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
    )
    .execute(&pool)
    .await
    .unwrap();

    // 两个同名 job（一新一旧）+ 一个不重名的
    let action = r#"{"type":"shell","command":"true","working_dir":null}"#;
    for (id, name, updated_at) in [
        ("cron-old1", "janitor", "2026-01-01T00:00:00+00:00"),
        ("cron-new1", "janitor", "2026-02-01T00:00:00+00:00"),
        ("cron-solo", "other", "2026-01-01T00:00:00+00:00"),
    ] {
        sqlx::query(
            "INSERT INTO cron_jobs (id, name, schedule, action, status, created_at, updated_at)
             VALUES (?, ?, '0 9 * * *', ?, 'active', ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(action)
        .bind(updated_at)
        .bind(updated_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    create_legacy_projects_table(&pool).await;
    create_legacy_cron_jobs_table(&pool).await;

    run_migrations(&pool).await.unwrap();

    // 最新的一条保留原名，旧的被改名加后缀（不删行）
    let kept: String = sqlx::query_scalar("SELECT name FROM cron_jobs WHERE id = 'cron-new1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, "janitor");
    let renamed: String = sqlx::query_scalar("SELECT name FROM cron_jobs WHERE id = 'cron-old1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(renamed, "janitor#dup-cron-old");

    // 唯一索引生效：同名插入被拒绝
    let dup = sqlx::query(
        "INSERT INTO cron_jobs (id, name, schedule, action, status, created_at, updated_at)
         VALUES ('cron-x', 'janitor', '0 9 * * *', ?, 'active',
                 '2026-03-01T00:00:00+00:00', '2026-03-01T00:00:00+00:00')",
    )
    .bind(action)
    .execute(&pool)
    .await;
    assert!(dup.is_err());

    let version = get_current_version(&pool).await.unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
}

#[tokio::test]
async fn migration_30_adds_the_task_ledger_without_touching_other_tables() {
    let pool = create_test_pool().await;

    // 模拟「停在 v29、已经有别的表和数据」的生产库：v30 只加两张表和一个
    // 视图，存量行必须原样还在。
    sqlx::query(
        r"CREATE TABLE _schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO _schema_migrations (version, name) VALUES (29, 'channel_watch')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        r"CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            title TEXT,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO sessions (id, title) VALUES ('sess_before', '迁移前')")
        .execute(&pool)
        .await
        .unwrap();
    create_legacy_projects_table(&pool).await;
    create_legacy_cron_jobs_table(&pool).await;

    run_migrations(&pool).await.unwrap();

    let title: String = sqlx::query_scalar("SELECT title FROM sessions WHERE id = 'sess_before'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(title, "迁移前", "v30 不该动别的表里的行");

    // 两张表 + 视图都在，且视图的定义能真的跑起来（空库上查一遍）。
    let views: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'view' AND name = 'task_open_turn'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(views, 1, "缺 task_open_turn 视图");

    let open_turns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_open_turn")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(open_turns, 0);

    // 重跑一次不炸（视图是 DROP IF EXISTS 后重建的）。
    run_migrations(&pool).await.unwrap();
}

#[tokio::test]
async fn migration_31_adds_creator_session_id_preserving_existing_tasks() {
    let pool = create_test_pool().await;
    run_migrations(&pool).await.unwrap();

    // 回到 v30：去掉 v31 及以后的新增列与迁移记录，插一条存量任务再升级。
    sqlx::query("ALTER TABLE tasks DROP COLUMN creator_session_id")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tasks DROP COLUMN owner_session_id")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE projects DROP COLUMN instruction")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skipped_at")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skip_reason")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _schema_migrations WHERE version >= 31")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO tasks (title, status, source, created_at, updated_at) \
         VALUES ('旧任务', 'open', 'cli', '2026-12-14T00:00:00Z', '2026-12-14T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();

    run_migrations(&pool).await.unwrap();

    assert_eq!(
        get_current_version(&pool).await.unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    let creator: Option<String> =
        sqlx::query_scalar("SELECT creator_session_id FROM tasks WHERE title = '旧任务'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(creator, None, "存量任务的 creator 为空（按人创建处理）");
}

#[tokio::test]
async fn migration_33_adds_owner_session_id_preserving_existing_tasks() {
    use crate::storage::{SqliteTaskStore, TaskStore};

    let pool = create_test_pool().await;
    run_migrations(&pool).await.unwrap();

    // 回到 v32：去掉 v33 的列与迁移记录，插两条存量任务（有/无 creator）再升级。
    sqlx::query("ALTER TABLE tasks DROP COLUMN owner_session_id")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skipped_at")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skip_reason")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _schema_migrations WHERE version >= 33")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO tasks (title, body, status, creator_session_id, source, created_at, updated_at) \
         VALUES ('旧任务-有发起方', '正文一', 'open', 'sess_old_creator', 'cli', '2026-12-18T00:00:00Z', '2026-12-18T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks (title, body, status, creator_session_id, source, created_at, updated_at) \
         VALUES ('旧任务-无发起方', '正文二', 'open', NULL, 'cli', '2026-12-18T00:00:00Z', '2026-12-18T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();

    run_migrations(&pool).await.unwrap();

    assert_eq!(
        get_current_version(&pool).await.unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    let store = SqliteTaskStore::new(pool.clone());
    let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, title, owner_session_id FROM tasks WHERE title LIKE '旧任务-%' ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    for (id, title, owner_col) in &rows {
        assert_eq!(
            owner_col.as_deref(),
            None,
            "{title} 的显式 owner 列为 NULL 不回填"
        );
        let task = store
            .get_task(&crate::types::TaskId(*id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(task.owner_session_id, None);
        if title == "旧任务-有发起方" {
            assert_eq!(
                task.creator_session_id.as_ref().map(|s| s.as_str()),
                Some("sess_old_creator")
            );
            assert_eq!(
                task.effective_owner().map(|s| s.as_str()),
                Some("sess_old_creator"),
                "effective_owner 回退到 creator"
            );
            assert_eq!(task.body, "正文一");
        } else {
            assert_eq!(task.creator_session_id, None);
            assert_eq!(task.effective_owner(), None);
            assert_eq!(task.body, "正文二");
        }
    }
}

#[tokio::test]
async fn migration_32_adds_project_instruction_preserving_existing_projects() {
    let pool = create_test_pool().await;
    run_migrations(&pool).await.unwrap();

    sqlx::query("ALTER TABLE projects DROP COLUMN instruction")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tasks DROP COLUMN owner_session_id")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skipped_at")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skip_reason")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _schema_migrations WHERE version >= 32")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO projects (id, name, dir) VALUES ('p1', '旧项目', '/tmp/p1')")
        .execute(&pool)
        .await
        .unwrap();

    run_migrations(&pool).await.unwrap();

    assert_eq!(
        get_current_version(&pool).await.unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    let instruction: String =
        sqlx::query_scalar("SELECT instruction FROM projects WHERE id = 'p1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(instruction, "", "存量项目指令默认为空串");
}

#[tokio::test]
async fn migration_34_adds_cron_skip_columns_preserving_existing_jobs() {
    let pool = create_test_pool().await;
    run_migrations(&pool).await.unwrap();

    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skipped_at")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE cron_jobs DROP COLUMN last_skip_reason")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _schema_migrations WHERE version >= 34")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO cron_jobs (id, name, schedule, action, status, created_at, updated_at, run_count) \
         VALUES ('cron_old34', '存量班', '0 9 * * *', '{\"type\":\"shell\",\"command\":\"true\"}', 'active', '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z', 3)",
    )
    .execute(&pool)
    .await
    .unwrap();

    run_migrations(&pool).await.unwrap();

    assert_eq!(
        get_current_version(&pool).await.unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    let (run_count, skipped_at, skip_reason): (i64, Option<String>, Option<String>) =
        sqlx::query_as("SELECT run_count, last_skipped_at, last_skip_reason FROM cron_jobs WHERE id = 'cron_old34'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(run_count, 3);
    assert!(skipped_at.is_none());
    assert!(skip_reason.is_none());
}
