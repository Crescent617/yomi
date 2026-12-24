use super::*;

use crate::agent::AgentInput;
use crate::cron::SqliteCronStore;
use crate::storage::migrations::run_migrations;
use crate::storage::{NewSession, SqliteSessionStore};
use serde_json::json;
use sqlx::sqlite::SqlitePoolOptions;

struct TestFixture {
    tool: CronTool,
    cron_store: Arc<dyn CronStore>,
    session_store: Arc<dyn SessionStore>,
    input_bus: Option<Arc<InputBus>>,
}

async fn fixture(with_session_store: bool, with_input_bus: bool) -> TestFixture {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();

    let cron_store: Arc<dyn CronStore> = Arc::new(SqliteCronStore::new(pool.clone()));
    let session_store: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(pool));
    let input_bus = with_input_bus.then(InputBus::new);

    let tool = CronTool::new(
        Arc::clone(&cron_store),
        Arc::new(std::sync::Mutex::new(None)),
        with_session_store.then(|| Arc::clone(&session_store)),
        input_bus.clone(),
        // Fixture plays the "global config = safe" scenario: per-run
        // session templates must be floored to caution.
        crate::permission::Level::Safe,
        std::path::PathBuf::from("/tmp/yomi-cron-test"),
    );

    TestFixture {
        tool,
        cron_store,
        session_store,
        input_bus,
    }
}

fn ctx() -> ToolExecCtx<'static> {
    ToolExecCtx::new("tc-1", "/tmp", "sess-1")
}

async fn exec(tool: &CronTool, args: Value) -> Result<ToolOutput> {
    tool.exec(args, ctx()).await
}

fn output_text(out: &ToolOutput) -> String {
    out.contents.iter().filter_map(|b| b.as_text()).collect()
}

#[tokio::test]
async fn create_send_message_without_session_is_per_run() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "daily standup",
            "schedule": "0 9 * * *",
            "type": "send_message",
            "content": "Good morning {{date}}",
        }),
    )
    .await
    .unwrap();

    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap();
    // 不绑定固定会话：输出 session_id 为 null，创建时不新建任何 session
    assert!(v["session_id"].is_null());
    assert!(v["next_run_at"].as_str().is_some());
    let (sessions, _) = f
        .session_store
        .list(
            None,
            crate::storage::session::SessionListScope::All,
            None,
            None,
            10,
        )
        .await
        .unwrap();
    assert!(sessions.is_empty());

    // 持久化的 job 保持未绑定，并捕获了 per-run 模板（config=safe → 下限 caution）
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id))
        .await
        .unwrap()
        .unwrap();
    let CronAction::SendMessage {
        session_id: None,
        session_template: Some(tpl),
        ..
    } = job.action
    else {
        panic!("expected per-run send_message with template");
    };
    assert_eq!(tpl.auto_approve_level.as_deref(), Some("caution"));
    assert_eq!(job.status, CronJobStatus::Active);
    assert!(job.next_run_at.is_some());
}

#[tokio::test]
async fn create_send_message_per_run_template_follows_context() {
    let f = fixture(true, false).await;
    // Current session carries a working dir, a project and a custom model.
    f.session_store
        .create(NewSession {
            project_id: Some(crate::types::ProjectId::from("proj_1")),
            working_dir: Some("/repo/demo".into()),
            auto_approve_level: Some("caution".into()),
            model_key: Some("custom-model".into()),
            ..NewSession::new(SessionId::from("sess-1"))
        })
        .await
        .unwrap();

    let out = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "daily standup",
            "schedule": "0 9 * * *",
            "type": "send_message",
            "content": "Good morning",
        }),
    )
    .await
    .unwrap();

    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job = f
        .cron_store
        .get(&CronJobId::from(v["job_id"].as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    let CronAction::SendMessage {
        session_template: Some(tpl),
        ..
    } = job.action
    else {
        panic!("expected template on per-run job");
    };

    // working_dir / project 跟随当前 session…（model 不在模板里，天然不继承）
    assert_eq!(tpl.working_dir.as_deref(), Some("/repo/demo"));
    assert_eq!(
        tpl.project_id.as_ref().map(|p| p.0.to_string()).as_deref(),
        Some("proj_1")
    );
}

#[tokio::test]
async fn create_send_message_with_explicit_session_keeps_it() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "ping me",
            "schedule": "*/5 * * * *",
            "type": "send_message",
            "content": "ping",
            "session_id": "sess-1",
        }),
    )
    .await
    .unwrap();

    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(v["session_id"].as_str().unwrap(), "sess-1");

    // No extra session was created.
    assert!(f
        .session_store
        .get(&SessionId::from("sess-1"))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn create_shell_job() {
    let f = fixture(false, false).await;
    let out = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "backup",
            "schedule": "0 3 * * *",
            "type": "shell",
            "command": "echo ok",
            "max_runs": 3,
        }),
    )
    .await
    .unwrap();

    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = CronJobId::from(v["job_id"].as_str().unwrap());
    let job = f.cron_store.get(&job_id).await.unwrap().unwrap();
    assert!(matches!(job.action, CronAction::Shell { .. }));
    assert_eq!(job.max_runs, 3);
}

#[tokio::test]
async fn create_validates_input() {
    let f = fixture(true, false).await;

    // Invalid schedule
    assert!(exec(
        &f.tool,
        json!({"action": "create", "name": "x", "schedule": "nope", "type": "shell", "command": "true"}),
    )
    .await
    .is_err());

    // Missing content for send_message
    assert!(exec(
        &f.tool,
        json!({"action": "create", "name": "x", "schedule": "0 9 * * *", "type": "send_message"}),
    )
    .await
    .is_err());

    // Missing command for shell
    assert!(exec(
        &f.tool,
        json!({"action": "create", "name": "x", "schedule": "0 9 * * *", "type": "shell"}),
    )
    .await
    .is_err());

    // Unknown type
    assert!(exec(
        &f.tool,
        json!({"action": "create", "name": "x", "schedule": "0 9 * * *", "type": "http"}),
    )
    .await
    .is_err());

    // Invalid expires_at
    assert!(exec(
        &f.tool,
        json!({"action": "create", "name": "x", "schedule": "0 9 * * *", "type": "shell", "command": "true", "expires_at": "not-a-date"}),
    )
    .await
    .is_err());
}

#[tokio::test]
async fn create_send_message_without_session_store_still_works() {
    // per-run 模板捕获不需要 session store（没有就放弃 follow），
    // 会话到触发时才真正创建。
    let f = fixture(false, false).await;
    let out = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "x",
            "schedule": "0 9 * * *",
            "type": "send_message",
            "content": "hi",
        }),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert!(v["session_id"].is_null());

    let job = f
        .cron_store
        .get(&CronJobId::from(v["job_id"].as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        job.action,
        CronAction::SendMessage {
            session_id: None,
            session_template: Some(_),
            ..
        }
    ));
}

#[tokio::test]
async fn list_jobs_with_status_filter() {
    let f = fixture(true, false).await;
    exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "shell", "command": "true"}),
    )
    .await
    .unwrap();
    exec(
        &f.tool,
        json!({"action": "create", "name": "b", "schedule": "0 10 * * *", "type": "shell", "command": "true"}),
    )
    .await
    .unwrap();

    let out = exec(&f.tool, json!({"action": "list"})).await.unwrap();
    let jobs: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(jobs.as_array().unwrap().len(), 2);

    let out = exec(&f.tool, json!({"action": "list", "status": "paused"}))
        .await
        .unwrap();
    let jobs: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(jobs.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn list_returns_summaries_with_truncated_action() {
    let f = fixture(true, false).await;
    let long_content = format!("line one. {}", "x".repeat(300));
    exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "send_message", "content": long_content, "session_id": "sess-1"}),
    )
    .await
    .unwrap();

    let out = exec(&f.tool, json!({"action": "list"})).await.unwrap();
    let jobs: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job = &jobs.as_array().unwrap()[0];

    // 摘要字段齐全
    for key in [
        "id",
        "name",
        "schedule",
        "type",
        "status",
        "next_run_at",
        "run_count",
    ] {
        assert!(job.get(key).is_some(), "summary missing {key}");
    }
    assert_eq!(job["type"], json!("send_message"));
    assert_eq!(job["session_id"], json!("sess-1"));

    // content 被截断：不含完整原文，预览 ≤ 100 字节 + 省略号
    let preview = job["action_preview"].as_str().unwrap();
    assert!(preview.len() <= 103, "preview too long: {}", preview.len());
    assert!(preview.ends_with("..."));
    assert!(!output_text(&out).contains(&long_content));
}

#[tokio::test]
async fn list_paginates_via_limit_and_offset() {
    let f = fixture(false, false).await;
    for i in 0..5 {
        exec(
            &f.tool,
            json!({"action": "create", "name": format!("job-{i}"), "schedule": "0 9 * * *", "type": "shell", "command": "true"}),
        )
        .await
        .unwrap();
    }

    // created_at DESC：最后一页是 page1[4]
    let page1: Value = serde_json::from_str(&output_text(
        &exec(&f.tool, json!({"action": "list", "limit": 2, "offset": 0}))
            .await
            .unwrap(),
    ))
    .unwrap();
    let page2: Value = serde_json::from_str(&output_text(
        &exec(&f.tool, json!({"action": "list", "limit": 2, "offset": 2}))
            .await
            .unwrap(),
    ))
    .unwrap();
    let page3: Value = serde_json::from_str(&output_text(
        &exec(&f.tool, json!({"action": "list", "limit": 2, "offset": 4}))
            .await
            .unwrap(),
    ))
    .unwrap();

    assert_eq!(page1.as_array().unwrap().len(), 2);
    assert_eq!(page2.as_array().unwrap().len(), 2);
    assert_eq!(page3.as_array().unwrap().len(), 1);
    let pages = [page1, page2, page3];
    let names: Vec<&str> = pages
        .iter()
        .flat_map(|p| p.as_array().unwrap().iter())
        .map(|j| j["name"].as_str().unwrap())
        .collect();
    // offset 越界：空页
    let beyond: Value = serde_json::from_str(&output_text(
        &exec(&f.tool, json!({"action": "list", "limit": 2, "offset": 10}))
            .await
            .unwrap(),
    ))
    .unwrap();
    assert!(beyond.as_array().unwrap().is_empty());
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec!["job-0", "job-1", "job-2", "job-3", "job-4"]);
    // 无重复：翻页不重不漏
    let mut dedup = names.clone();
    dedup.sort_unstable();
    dedup.dedup();
    assert_eq!(dedup.len(), names.len());
}

#[tokio::test]
async fn get_returns_full_job_by_id_and_name() {
    let f = fixture(true, false).await;
    let long_content = "y".repeat(300);
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "daily", "schedule": "0 9 * * *", "type": "send_message", "content": long_content}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    // by id：完整 content 不截断
    let out = exec(&f.tool, json!({"action": "get", "id": job_id}))
        .await
        .unwrap();
    let job: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(job["name"], json!("daily"));
    assert_eq!(job["action"]["content"].as_str().unwrap(), long_content);

    // by name：同一条
    let out = exec(&f.tool, json!({"action": "get", "name": "daily"}))
        .await
        .unwrap();
    let job2: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(job2["id"], json!(job_id));

    // 查不到：报错
    assert!(exec(&f.tool, json!({"action": "get", "id": "missing"}))
        .await
        .is_err());
    assert!(exec(&f.tool, json!({"action": "get"})).await.is_err());
}

#[tokio::test]
async fn update_pause_resume_and_schedule() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "send_message", "content": "hi"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();
    assert!(v["session_id"].is_null());

    // Pause
    exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "status": "paused"}),
    )
    .await
    .unwrap();
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.status, CronJobStatus::Paused);

    // Resume + change schedule and content; per-run 形态（未绑定 + 模板）保持。
    exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "status": "active", "schedule": "30 8 * * *", "content": "new hi"}),
    )
    .await
    .unwrap();
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.status, CronJobStatus::Active);
    assert_eq!(job.schedule, "30 8 * * *");
    assert!(job.next_run_at.is_some());
    assert!(matches!(
        job.action,
        CronAction::SendMessage {
            session_id: None,
            ref content,
            session_template: Some(_),
        } if content == "new hi"
    ));

    // Invalid status
    assert!(exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "status": "completed"}),
    )
    .await
    .is_err());

    // Unknown job
    assert!(exec(
        &f.tool,
        json!({"action": "update", "id": "missing", "status": "paused"}),
    )
    .await
    .is_err());
}

#[tokio::test]
async fn delete_job() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "shell", "command": "true"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    let out = exec(&f.tool, json!({"action": "delete", "id": job_id}))
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(v["deleted"], json!(true));

    let out = exec(&f.tool, json!({"action": "delete", "id": job_id}))
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(v["deleted"], json!(false));
}

#[cfg(unix)]
#[tokio::test]
async fn trigger_shell_executes_without_recording() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "shell", "command": "echo hello-cron"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    let out = exec(&f.tool, json!({"action": "trigger", "id": job_id}))
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(v["triggered"], json!(true));
    assert_eq!(v["stdout"], json!("hello-cron"));

    // Manual triggers are not recorded: run_count / last_run_at stay unset
    // so triggers never consume a job's max_runs budget.
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.run_count, 0);
    assert!(job.last_run_at.is_none());
    assert!(job.last_error.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn trigger_shell_failure_is_not_recorded() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "shell", "command": "echo oops >&2; exit 1"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    assert!(exec(&f.tool, json!({"action": "trigger", "id": job_id}))
        .await
        .is_err());

    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.run_count, 0);
    assert!(job.last_error.is_none());
}

#[tokio::test]
async fn trigger_send_message_publishes_to_bus() {
    let f = fixture(true, true).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "send_message", "content": "wake up", "session_id": "sess-target"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    let mut rx = f.input_bus.as_ref().unwrap().subscribe_all();
    exec(&f.tool, json!({"action": "trigger", "id": job_id}))
        .await
        .unwrap();

    let (sid, input) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sid, SessionId::from("sess-target"));
    assert!(matches!(input, AgentInput::User { .. }));
}

/// agent 手动 trigger 的消息必须带来源标记（job 身份）：turn 终态
/// 事件原样带回，watcher 按身份对账写回 `last_error`。
#[tokio::test]
async fn trigger_send_message_tags_origin() {
    let f = fixture(true, true).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "send_message", "content": "hi", "session_id": "sess-target"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    let mut rx = f.input_bus.as_ref().unwrap().subscribe_all();
    exec(&f.tool, json!({"action": "trigger", "id": job_id}))
        .await
        .unwrap();

    // 消息必须带来源标记：turn 终态事件原样带回，watcher 按 job 对账。
    let (_sid, input) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    match input {
        AgentInput::User { origin, .. } => {
            assert_eq!(
                origin,
                Some(crate::types::InputOrigin::Cron {
                    job_id: crate::types::CronJobId::from(job_id.as_str()),
                })
            );
        }
        other => panic!(
            "expected user input, got {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[tokio::test]
async fn trigger_send_message_without_input_bus_errors() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "send_message", "content": "hi", "session_id": "sess-1"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    assert!(exec(&f.tool, json!({"action": "trigger", "id": job_id}))
        .await
        .is_err());
}

#[tokio::test]
async fn unknown_action_errors() {
    let f = fixture(true, false).await;
    assert!(exec(&f.tool, json!({"action": "bogus"})).await.is_err());
    assert!(exec(&f.tool, json!({})).await.is_err());
}

#[tokio::test]
async fn update_rejects_never_firing_schedule() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "shell", "command": "true"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();
    let before = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();

    // 2 月 31 日不存在：update 必须报错，且 next_run_at 保持原值
    let err = exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "schedule": "0 0 0 31 2 *"}),
    )
    .await;
    assert!(err.is_err());

    let after = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.schedule, before.schedule);
    assert_eq!(after.next_run_at, before.next_run_at);
}

#[tokio::test]
async fn update_clears_max_runs_and_expires_at_with_null() {
    let f = fixture(true, false).await;
    let future = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
    let out = exec(
        &f.tool,
        json!({
            "action": "create", "name": "a", "schedule": "0 9 * * *",
            "type": "shell", "command": "true",
            "max_runs": 5, "expires_at": future,
        }),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.max_runs, 5);
    assert!(job.has_expiry());

    exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "max_runs": null, "expires_at": null}),
    )
    .await
    .unwrap();

    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.max_runs, crate::cron::UNLIMITED_MAX_RUNS);
    assert_eq!(job.expires_at, crate::cron::NEVER_EXPIRES);
}

#[tokio::test]
async fn update_rejects_action_fields_of_wrong_type() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "shell", "command": "true"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    // shell job 不接受 content/session_id
    assert!(exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "content": "hi"})
    )
    .await
    .is_err());

    // send_message job 不接受 command
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "b", "schedule": "0 9 * * *", "type": "send_message", "content": "hi"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let msg_job_id = v["job_id"].as_str().unwrap().to_string();
    assert!(exec(
        &f.tool,
        json!({"action": "update", "id": msg_job_id, "command": "true"})
    )
    .await
    .is_err());
}

#[tokio::test]
async fn update_session_id_bind_and_unbind() {
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "send_message", "content": "hi"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    // 绑定到固定会话：session_id 落库，模板清掉
    exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "session_id": "sess-x"}),
    )
    .await
    .unwrap();
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        job.action,
        CronAction::SendMessage {
            session_id: Some(ref sid),
            session_template: None,
            ..
        } if sid == "sess-x"
    ));

    // 显式 null 解绑：回到 per-run，现场补抓模板
    exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "session_id": null}),
    )
    .await
    .unwrap();
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        job.action,
        CronAction::SendMessage {
            session_id: None,
            session_template: Some(_),
            ..
        }
    ));

    // 省略 session_id 的 action 编辑不动绑定状态（仍 per-run）
    exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "content": "new"}),
    )
    .await
    .unwrap();
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        job.action,
        CronAction::SendMessage {
            session_id: None,
            ref content,
            session_template: Some(_),
        } if content == "new"
    ));

    // 非字符串非 null 的 session_id 直接报错
    assert!(exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "session_id": 123}),
    )
    .await
    .is_err());
}

#[tokio::test]
async fn update_sessionless_legacy_job_captures_template_without_store() {
    let f = fixture(false, false).await;
    // 未绑定且缺模板的 job 只会来自旧版本或外部写入。
    let job = crate::cron::CronJob {
        last_skipped_at: None,
        last_skip_reason: None,
        id: CronJobId::new(),
        name: "legacy".to_string(),
        schedule: "0 9 * * *".to_string(),
        action: CronAction::SendMessage {
            session_id: None,
            content: "hi".to_string(),
            session_template: None,
        },
        status: CronJobStatus::Active,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        next_run_at: None,
        last_run_at: None,
        run_count: 0,
        max_runs: 0,
        expires_at: crate::cron::NEVER_EXPIRES,
        last_error: None,
        precheck: None,
    };
    f.cron_store.create(&job).await.unwrap();

    // action 编辑保持 per-run，并现场补抓模板（没有 session store 也能
    // 兜底出 caution 级默认模板，不再报错）
    exec(
        &f.tool,
        json!({"action": "update", "id": job.id.0.to_string(), "content": "new"}),
    )
    .await
    .unwrap();
    let job = f.cron_store.get(&job.id).await.unwrap().unwrap();
    assert!(matches!(
        job.action,
        CronAction::SendMessage {
            session_id: None,
            session_template: Some(ref tpl),
            ..
        } if tpl.auto_approve_level.as_deref() == Some("caution")
    ));
}

#[tokio::test]
async fn trigger_per_run_send_message_spawns_fresh_session_each_time() {
    let f = fixture(true, true).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "a", "schedule": "0 9 * * *", "type": "send_message", "content": "wake up"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap().to_string();

    let mut rx = f.input_bus.as_ref().unwrap().subscribe_all();
    exec(&f.tool, json!({"action": "trigger", "id": job_id}))
        .await
        .unwrap();
    exec(&f.tool, json!({"action": "trigger", "id": job_id}))
        .await
        .unwrap();

    let (sid1, _) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (sid2, _) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    // 两次触发 → 两个不同的新 session，都已落库并以 job 名开头命名
    assert_ne!(sid1.0, sid2.0);
    for sid in [&sid1, &sid2] {
        let info = f.session_store.get(sid).await.unwrap().unwrap();
        assert!(info.title.as_deref().unwrap().starts_with("a · "));
        assert_eq!(info.auto_approve_level.as_deref(), Some("caution"));
    }
}

#[tokio::test]
async fn create_with_existing_name_returns_existing_job_unchanged() {
    let f = fixture(false, false).await;

    let first = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "janitor",
            "schedule": "0 9 * * *",
            "type": "shell",
            "command": "true",
        }),
    )
    .await
    .unwrap();
    let v1: Value = serde_json::from_str(&output_text(&first)).unwrap();
    assert_eq!(v1["created"], json!(true));

    // 同名再 create：返回同一个 job id，schedule/命令均不被改写
    let second = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "janitor",
            "schedule": "0 10 * * *",
            "type": "shell",
            "command": "false",
        }),
    )
    .await
    .unwrap();
    let v2: Value = serde_json::from_str(&output_text(&second)).unwrap();
    assert_eq!(v2["created"], json!(false));
    assert_eq!(v2["job_id"], v1["job_id"]);

    let jobs = f.cron_store.list(None, 10, 0).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].schedule, "0 9 * * *");
}

#[tokio::test]
async fn schema_marks_three_state_params_nullable() {
    // update 的三态参数（session_id/max_runs/expires_at）在 handler 里
    // 都支持 null，但 schema 若只声明 string/integer，模型无从得知可以
    // 传 null——只会传字符串 "null"（真实踩过：被当成字面会话 id 绑定）。
    let f = fixture(false, false).await;
    let schema = f.tool.schema();
    for key in ["session_id", "max_runs", "expires_at"] {
        let ty = &schema["properties"][key]["type"];
        let nullable = ty
            .as_array()
            .is_some_and(|arr| arr.iter().any(|t| t == "null"));
        assert!(nullable, "schema must mark {key} nullable, got {ty}");
    }
}

#[tokio::test]
async fn update_rejects_empty_session_id_string() {
    // 空串不是合法会话 id，也不是"解绑"——绑定它会得到一个永远投递
    // 失败的任务。必须报错并指出正解（null = per-run）。
    let f = fixture(true, false).await;
    let out = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "j",
            "schedule": "0 9 * * *",
            "type": "send_message",
            "content": "hi",
            "session_id": "sess-real",
        }),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let job_id = v["job_id"].as_str().unwrap();

    let err = exec(
        &f.tool,
        json!({"action": "update", "id": job_id, "session_id": ""}),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("non-empty"),
        "error should explain the null option, got: {err}"
    );

    // 原绑定不被这次失败改写
    let job = f
        .cron_store
        .get(&CronJobId::from(job_id))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        job.action,
        CronAction::SendMessage { session_id: Some(ref sid), .. } if sid == "sess-real"
    ));
}

#[tokio::test]
async fn create_update_clear_precheck_gate() {
    let f = fixture(true, false).await;
    exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "sensor-job",
            "schedule": "0 9 * * *",
            "type": "send_message",
            "content": "check inbox",
            "precheck": "test -f /tmp/new",
        }),
    )
    .await
    .unwrap();
    let job = f
        .cron_store
        .get_by_name("sensor-job")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.precheck.as_deref(), Some("test -f /tmp/new"));

    // 省略 = 不变
    exec(
        &f.tool,
        json!({"action": "update", "id": job.id.0.to_string(), "content": "x"}),
    )
    .await
    .unwrap();
    assert_eq!(
        f.cron_store
            .get(&job.id)
            .await
            .unwrap()
            .unwrap()
            .precheck
            .as_deref(),
        Some("test -f /tmp/new")
    );

    // 字符串 = 设置
    exec(
        &f.tool,
        json!({"action": "update", "id": job.id.0.to_string(), "precheck": "exit 0"}),
    )
    .await
    .unwrap();
    assert_eq!(
        f.cron_store
            .get(&job.id)
            .await
            .unwrap()
            .unwrap()
            .precheck
            .as_deref(),
        Some("exit 0")
    );

    // null = 清除
    exec(
        &f.tool,
        json!({"action": "update", "id": job.id.0.to_string(), "precheck": null}),
    )
    .await
    .unwrap();
    assert_eq!(
        f.cron_store.get(&job.id).await.unwrap().unwrap().precheck,
        None
    );

    // 重新设置后用 "" 清除（与 null 等价，desc 承诺的契约）
    exec(
        &f.tool,
        json!({"action": "update", "id": job.id.0.to_string(), "precheck": "exit 0"}),
    )
    .await
    .unwrap();
    exec(
        &f.tool,
        json!({"action": "update", "id": job.id.0.to_string(), "precheck": ""}),
    )
    .await
    .unwrap();
    assert_eq!(
        f.cron_store.get(&job.id).await.unwrap().unwrap().precheck,
        None
    );
}

#[tokio::test]
async fn trigger_of_gated_job_bypasses_gate_and_says_so() {
    let f = fixture(true, true).await;
    exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "gated",
            "schedule": "0 9 * * *",
            "type": "shell",
            "command": "echo ran",
            "precheck": "exit 1",
        }),
    )
    .await
    .unwrap();
    let job = f.cron_store.get_by_name("gated").await.unwrap().unwrap();

    // 闸门是 exit 1（永远关闭），手动 trigger 仍应执行并注明绕过
    let out = exec(
        &f.tool,
        json!({"action": "trigger", "id": job.id.0.to_string()}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(v["triggered"], json!(true));
    assert_eq!(v["stdout"], json!("ran"));
    assert!(
        v["note"].as_str().unwrap().contains("bypass"),
        "gated trigger must note the bypass, got {v}"
    );
}

#[tokio::test]
async fn one_shot_far_future_date_rejected_on_create_and_update() {
    let f = fixture(true, true).await;
    // 动态取 200 天后的本地月日时分，保证距现在远超 45 天且月日固定
    let target = (chrono::Local::now() + chrono::Duration::days(200))
        .format("%M %H %d %m *")
        .to_string();

    let create_err = exec(
        &f.tool,
        json!({
            "action": "create",
            "name": "far-one-shot",
            "schedule": target,
            "type": "shell",
            "command": "true",
            "max_runs": 1,
        }),
    )
    .await
    .unwrap_err();
    assert!(create_err.to_string().contains("45 days"), "{create_err}");
    assert!(f
        .cron_store
        .get_by_name("far-one-shot")
        .await
        .unwrap()
        .is_none());

    // 先建普通一次性班，再 update 改 schedule 为该远期日期 → 拒绝
    let near = (chrono::Local::now() + chrono::Duration::hours(2))
        .format("%M %H %d %m *")
        .to_string();
    exec(
        &f.tool,
        json!({"action": "create", "name": "near", "schedule": near, "type": "shell", "command": "true", "max_runs": 1}),
    )
    .await
    .unwrap();
    let near_id = f
        .cron_store
        .get_by_name("near")
        .await
        .unwrap()
        .unwrap()
        .id
        .0
        .to_string();
    let upd_err = exec(
        &f.tool,
        json!({"action": "update", "id": near_id, "schedule": target}),
    )
    .await
    .unwrap_err();
    assert!(upd_err.to_string().contains("45 days"), "{upd_err}");

    // 存量已落库的远期一次性任务（裸 create 落库绕过校验）：只改命令不触发排期校验；恢复 active 才触发。
    let mut legacy = f.cron_store.get_by_name("near").await.unwrap().unwrap();
    legacy.id = crate::cron::CronJobId::new();
    legacy.name = "legacy-far".to_string();
    legacy.schedule = target.clone();
    legacy.status = crate::cron::CronJobStatus::Paused;
    f.cron_store.create(&legacy).await.unwrap();
    let legacy_id = legacy.id.0.to_string();
    exec(
        &f.tool,
        json!({"action": "update", "id": legacy_id, "command": "echo hi"}),
    )
    .await
    .expect("changing unrelated fields must not be blocked by legacy schedule");
    let resume_err = exec(
        &f.tool,
        json!({"action": "update", "id": legacy_id, "status": "active"}),
    )
    .await
    .unwrap_err();
    assert!(resume_err.to_string().contains("45 days"), "{resume_err}");

    // 7 字段显式年份的同日期一次性班放行
    let far_t = chrono::Local::now() + chrono::Duration::days(200);
    let target7 = format!("0 {} {}", far_t.format("%M %H %d %m *"), far_t.format("%Y"));
    exec(
        &f.tool,
        json!({"action": "create", "name": "far-explicit-year", "schedule": target7, "type": "shell", "command": "true", "max_runs": 1}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn cron_desc_and_schema_state_rules_split_with_doc() {
    let f = fixture(false, false).await;
    let desc = f.tool.desc();
    // desc 只留边缘语义指针（「有处可去」是契约，措辞不是）。
    assert!(desc.contains("yomi doc cron"), "desc: {desc}");
    // 边缘语义细节不再常驻 desc（瘦身：归 doc 按需 read）——absence
    // 断的是 token 预算防线，措辞重写而行为不变时不会误红。
    for moved in [
        "after daemon downtime at startup load",
        "200-byte budget",
        "apply receipts in arrival order",
    ] {
        assert!(
            !desc.contains(moved),
            "desc still carries edge detail '{moved}'"
        );
    }
    // 边缘语义的唯一事实源：yomi doc cron 的内容（crates/cli/docs/cron.md）。
    let doc = include_str!("../../../cli/docs/cron.md");
    for needed in ["45 天规则", "0 18 9 2 9 * 2027", "15 分钟", "回执"] {
        assert!(doc.contains(needed), "yomi doc cron missing '{needed}'");
    }

    // schema：细节指向 doc，关键语义在 desc+schema 里只计费一次。
    let schema = f.tool.schema();
    let props = &schema["properties"];
    let precheck_desc = props["precheck"]["description"].as_str().unwrap();
    assert!(precheck_desc.contains("yomi doc cron"));
    let id_desc = props["id"]["description"].as_str().unwrap();
    assert_eq!(id_desc, "Job id. Required for update/delete/trigger");
    let schema_text = props
        .as_object()
        .unwrap()
        .values()
        .filter_map(|v| v["description"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let combined = format!("{desc}\n{schema_text}");
    assert_eq!(
        combined.matches("60s").count(),
        1,
        "'60s' must appear exactly once across desc+schema: {combined}"
    );
    assert!(
        !desc.contains("60s"),
        "60s timeout stated once in schema only"
    );
}

#[tokio::test]
async fn skip_fields_serialization_matches_list_and_get_contract() {
    let f = fixture(false, false).await;
    let out = exec(
        &f.tool,
        json!({"action": "create", "name": "sk", "schedule": "0 9 * * *", "type": "shell", "command": "true"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let id = CronJobId::from(v["job_id"].as_str().unwrap());

    // 未跳过：list 摘要恒带两键（值 null）、无 last_error 键；get 省略两键、last_error 为 null
    let list_out = exec(&f.tool, json!({"action": "list"})).await.unwrap();
    let list_v: Value = serde_json::from_str(&output_text(&list_out)).unwrap();
    let row = &list_v[0];
    assert!(row.get("last_skipped_at").is_some_and(Value::is_null));
    assert!(row.get("last_skip_reason").is_some_and(Value::is_null));
    assert!(row.get("last_error").is_none());

    let get_out = exec(&f.tool, json!({"action": "get", "id": id.0}))
        .await
        .unwrap();
    let get_v: Value = serde_json::from_str(&output_text(&get_out)).unwrap();
    let obj = get_v.as_object().unwrap();
    assert!(!obj.contains_key("last_skipped_at"));
    assert!(!obj.contains_key("last_skip_reason"));
    assert!(obj.get("last_error").is_some_and(Value::is_null));

    f.cron_store
        .record_skip(&id, "precheck exited with code 1")
        .await
        .unwrap();

    // 跳过后：两处都带原因键
    let get_out = exec(&f.tool, json!({"action": "get", "id": id.0}))
        .await
        .unwrap();
    let get_v: Value = serde_json::from_str(&output_text(&get_out)).unwrap();
    assert_eq!(
        get_v["last_skip_reason"],
        json!("precheck exited with code 1")
    );
    assert!(get_v["last_skipped_at"].is_string());
}

#[tokio::test]
async fn list_script_path_auto_pages_beyond_single_page() {
    let f = fixture(false, false).await;
    // 直接灌 205 条：超过 store.list 单页 200 的上限，验证脚本路径
    // 自动翻页拉全，不再默认 50 条静默错子集。
    for i in 0..205 {
        let job = crate::cron::CronJob {
            last_skipped_at: None,
            last_skip_reason: None,
            id: CronJobId::new(),
            name: format!("bulk-{i:03}"),
            schedule: "0 9 * * *".to_string(),
            action: CronAction::Shell {
                command: "true".to_string(),
                working_dir: None,
            },
            status: CronJobStatus::Active,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            next_run_at: None,
            last_run_at: None,
            run_count: 0,
            max_runs: 0,
            expires_at: crate::cron::NEVER_EXPIRES,
            last_error: None,
            precheck: None,
        };
        f.cron_store.create(&job).await.unwrap();
    }

    // 展示路径：默认 limit 50 的分页契约不变
    let out = exec(&f.tool, json!({"action": "list"})).await.unwrap();
    let jobs: Value = serde_json::from_str(&output_text(&out)).unwrap();
    assert_eq!(jobs.as_array().unwrap().len(), 50);

    // 脚本路径：一次拉全 205 条
    let mut ctx = ctx();
    ctx.for_script = true;
    let out = f.tool.exec(json!({"action": "list"}), ctx).await.unwrap();
    let jobs: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let arr = jobs.as_array().unwrap();
    assert_eq!(arr.len(), 205);
    let mut names: Vec<&str> = arr.iter().map(|j| j["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), 205, "no duplicates across auto-pages");
}
