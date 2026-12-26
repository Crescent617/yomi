use super::{duration_until_next_midnight, mark_user_steer};
use crate::storage::NewSession;
use crate::types::{ContentBlock, ImageUrl};

#[test]
fn duration_until_next_midnight_is_within_a_day() {
    let d = duration_until_next_midnight();
    assert!(d > std::time::Duration::ZERO);
    assert!(d <= std::time::Duration::from_hours(24));
}

#[test]
fn user_steer_prefixes_the_first_text_block() {
    assert_eq!(
        mark_user_steer(vec![ContentBlock::Text {
            text: "change direction".to_string(),
        }]),
        vec![ContentBlock::Text {
            text: "[From User] change direction".to_string(),
        }]
    );
}

#[test]
fn user_steer_inserts_prefix_before_non_text_content() {
    let image = ContentBlock::ImageUrl {
        image_url: ImageUrl {
            url: "data:image/png;base64,abc".to_string(),
            detail: None,
        },
    };

    assert_eq!(
        mark_user_steer(vec![image.clone()]),
        vec![
            ContentBlock::Text {
                text: "[From User] ".to_string(),
            },
            image,
        ]
    );
}

/// `gc.auto = true` + `Kernel::start` runs a gc pass at startup that purges
/// expired sessions (`dry_run` is never set for the daemon's auto gc).
#[tokio::test]
async fn auto_gc_collects_expired_sessions_on_start() {
    use crate::storage::StorageSet;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.gc.auto = true;
    // Keep the pass minimal: this test exercises scheduling, not the sweep.
    config.gc.sweep_orphans = false;
    config.finalize();

    // Create and age a session before the kernel starts so the immediate
    // first gc pass collects it.
    let storage = StorageSet::open(tmp.path().to_path_buf()).await.unwrap();
    let id = crate::types::SessionId::new();
    storage
        .session_store()
        .create(NewSession {
            working_dir: Some("/test".into()),
            ..NewSession::new(id.clone())
        })
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-100 days') WHERE id = ?")
        .bind(&*id.0)
        .execute(storage.pool())
        .await
        .unwrap();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if storage.session_store().get(&id).await.unwrap().is_none() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "auto gc did not collect the expired session in time"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    kernel.stop().await;
}

/// With `gc.auto = false` (the default) the gc loop is idle: it is always
/// spawned (so `[gc]` stays a value-class field — turning `auto` on applies
/// to the next round), but a round with `auto = false` must collect nothing.
#[tokio::test]
async fn auto_gc_disabled_by_default() {
    use crate::storage::StorageSet;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();

    let storage = StorageSet::open(tmp.path().to_path_buf()).await.unwrap();
    let id = crate::types::SessionId::new();
    storage
        .session_store()
        .create(NewSession {
            working_dir: Some("/test".into()),
            ..NewSession::new(id.clone())
        })
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-100 days') WHERE id = ?")
        .bind(&*id.0)
        .execute(storage.pool())
        .await
        .unwrap();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    // Give any (unexpected) gc pass a chance to run; the session must survive.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(storage.session_store().get(&id).await.unwrap().is_some());

    kernel.stop().await;
}

/// `create_session` without an explicit `working_dir` inherits the project
/// dir at creation time (instead of falling back to `<data_dir>/workspace`
/// at runtime); with neither project nor dir it stays unset.
#[tokio::test]
async fn create_session_inherits_project_dir_when_working_dir_absent() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    let proj_dir = tmp.path().join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let project = kernel
        .create_project(proj_dir.clone(), None, None)
        .await
        .unwrap();

    let new_session = |project_id, working_dir| crate::kernel::CreateSessionInput {
        origin: crate::storage::SessionOrigin::User,
        project_id,
        working_dir,
        auto_approve_level: None,
        tool_blocklist: vec![],
        model_key: None,
        context_window: None,
    };
    let stored_dir = async |sid: &crate::types::SessionId| {
        kernel
            .session_store()
            .await
            .get(sid)
            .await
            .unwrap()
            .unwrap()
            .working_dir
    };

    // Project-only creation inherits the (canonicalized) project dir.
    let sid = kernel
        .create_session(new_session(Some(project.id.clone()), None))
        .await
        .unwrap();
    assert_eq!(
        stored_dir(&sid).await.map(std::path::PathBuf::from),
        Some(std::fs::canonicalize(&proj_dir).unwrap())
    );

    // An explicit working_dir wins over the project dir.
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let sid = kernel
        .create_session(new_session(Some(project.id.clone()), Some(other.clone())))
        .await
        .unwrap();
    assert_eq!(
        stored_dir(&sid).await.map(std::path::PathBuf::from),
        Some(std::fs::canonicalize(&other).unwrap())
    );

    // Neither project nor dir → stays unset (runtime falls back to the
    // default workspace).
    let sid = kernel
        .create_session(new_session(None, None))
        .await
        .unwrap();
    assert_eq!(stored_dir(&sid).await, None);

    kernel.stop().await;
}

/// 无 `project_id` 的会话（如 CLI）按 `working_dir` 回退命中项目指令：
/// 走真实 `create_project` / `create_session` 的路径归一化与 `wake_agent`
/// → `Agent::new` 注入链路，模型请求体含项目指令但不含面板回显注释。
#[tokio::test]
async fn cwd_fallback_injects_project_instruction_end_to_end() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SSE: &str = "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    tokio::spawn({
        let bodies = std::sync::Arc::clone(&bodies);
        async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let bodies = std::sync::Arc::clone(&bodies);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]);
                    let len: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < len {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{SSE}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        }
    });

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "stub".into(),
            model_id: "stub".into(),
            endpoint: format!("http://{addr}"),
            api_key: "stub".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    config.agent.default_model = "stub".into();
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    let proj_dir = tmp.path().join("cli-proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let instruction = "E2E_PROJECT_RULE\n\n## Associated Paths\n- `/tmp/shared` — 共享库\n\n<!-- yomi:project-paths\n[{\"path\":\"/tmp/shared\",\"note\":\"共享库\"}]\n-->";
    kernel
        .create_project(
            proj_dir.clone(),
            Some("cli-proj".into()),
            Some(instruction.into()),
        )
        .await
        .unwrap();

    kernel.start();
    let sid = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(proj_dir),
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    kernel
        .send_message(
            &sid,
            vec![ContentBlock::Text {
                text: "hi".to_string(),
            }],
        )
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if !bodies.lock().unwrap().is_empty() && !kernel.is_session_running(&sid) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "model turn never completed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let bodies = bodies.lock().unwrap();
    assert!(bodies[0].contains("E2E_PROJECT_RULE"), "{}", bodies[0]);
    assert!(bodies[0].contains("/tmp/shared"), "{}", bodies[0]);
    assert!(!bodies[0].contains("yomi:project-paths"), "{}", bodies[0]);

    kernel.stop().await;
}

/// Mailbox 管理面端到端：入队可见、撤回、按范围清空、`MailboxChanged`
/// 事件计数跟随。本地黑洞 listener（accept 后永不响应）让 agent 挂在
/// 首个模型请求上，保证 pending 条目不被抢先消费——环境无关的确定性。
#[tokio::test]
async fn mailbox_management_snapshot_remove_clear() {
    // Accept connections and hold them open without ever responding.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        models: vec![crate::provider::ModelConfig {
            name: "blackhole".into(),
            endpoint: format!("http://{addr}"),
            ..Default::default()
        }],
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let sid = crate::types::SessionId::new();
    kernel
        .session_store()
        .await
        .create(crate::storage::NewSession::new(sid.clone()))
        .await
        .unwrap();
    let text = |t: &str| {
        vec![ContentBlock::Text {
            text: t.to_string(),
        }]
    };

    // 占住 agent：第一条消息被消费后，模型请求挂起，后续消息全部排队。
    kernel.send_message(&sid, text("blocker")).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let phase = kernel.get_session(&sid).await.map(|s| s.phase).ok();
        let empty = kernel.mailbox_snapshot(&sid).await.queue.is_empty();
        if phase.as_deref() == Some("streaming") && empty {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent not blocked yet"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // 入队可见：queue 一条、steer 一条。
    kernel.send_message(&sid, text("first task")).await.unwrap();
    kernel.send_steer(&sid, text("mid-run note")).await;
    let snap = loop {
        let snap = kernel.mailbox_snapshot(&sid).await;
        if snap.queue.len() == 1 && snap.steer.len() == 1 {
            break snap;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "items never landed: {snap:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(snap.steer[0].kind, crate::comms::MailboxItemKind::Steer);
    assert!(snap.steer[0].preview.contains("mid-run note"));
    assert!(snap.queue[0].preview.contains("first task"));

    // 撤回 queue 条目；steer 存活；重复撤回安全失败。
    assert!(
        kernel
            .remove_mailbox_item(&sid, snap.queue[0].id.as_str())
            .await
    );
    assert!(
        !kernel
            .remove_mailbox_item(&sid, snap.queue[0].id.as_str())
            .await
    );

    // 按范围清空 steer；然后 All 清空残余。
    assert_eq!(
        kernel
            .clear_mailbox(&sid, crate::comms::MailboxScope::Steer)
            .await,
        1
    );
    let snap = kernel.mailbox_snapshot(&sid).await;
    assert!(snap.steer.is_empty() && snap.queue.is_empty());
    kernel.stop().await;
}

/// fire 主路径（scheduler→worker→`Kernel::execute_cron_action`）：未绑定的
/// `send_message` job 每次执行新建独立会话（权限在建会话落点被钳到
/// caution、cwd 按模板继承）；绑定的 job 不新建任何会话。
#[tokio::test]
async fn cron_fire_per_run_spawns_fresh_session_and_clamps_level() {
    use crate::cron::{CronAction, CronExecutor, CronJob, CronJobStatus, CronSessionTemplate};
    use crate::storage::session::SessionListScope;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    let make_job = |action| CronJob {
        last_skipped_at: None,
        last_skip_reason: None,
        id: crate::types::CronJobId::new(),
        name: "fire-test".to_string(),
        schedule: "0 9 * * *".to_string(),
        action,
        status: CronJobStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        next_run_at: None,
        last_run_at: None,
        run_count: 0,
        max_runs: 0,
        expires_at: crate::cron::NEVER_EXPIRES,
        last_error: None,
        precheck: None,
    };

    // 模板故意带 safe 级 + cwd：fire 时必须被钳到 caution，cwd 继承
    let per_run = make_job(CronAction::SendMessage {
        session_id: None,
        content: "wake {{date}}".to_string(),
        session_template: Some(CronSessionTemplate {
            working_dir: Some("/repo/demo".into()),
            project_id: None,
            auto_approve_level: Some("safe".into()),
        }),
    });
    kernel.execute_cron_action(&per_run).await.unwrap();
    kernel.execute_cron_action(&per_run).await.unwrap();

    let store = kernel.session_store().await;
    let (sessions, _) = store
        .list(None, SessionListScope::All, None, None, 10)
        .await
        .unwrap();
    assert_eq!(sessions.len(), 2, "each fire spawns one fresh session");
    for s in &sessions {
        assert!(s.title.as_deref().unwrap().starts_with("fire-test · "));
        assert_eq!(s.auto_approve_level.as_deref(), Some("caution"));
        assert_eq!(s.working_dir.as_deref(), Some("/repo/demo"));
    }

    // 绑定的 job：消息直接投递，不新建任何会话
    let bound = make_job(CronAction::SendMessage {
        session_id: Some("sess-fixed".to_string()),
        content: "hi".to_string(),
        session_template: None,
    });
    kernel.execute_cron_action(&bound).await.unwrap();
    let (sessions, _) = store
        .list(None, SessionListScope::All, None, None, 10)
        .await
        .unwrap();
    assert_eq!(sessions.len(), 2, "bound fire spawns nothing");

    kernel.stop().await;
}

/// fork 连同 per-session rules 一起复制：rules 是 spawn 时注入的
/// prompt 组成部分，fork 丢失它等于静默改变新会话的行为。无 rules 的
/// parent 则不落文件、不报错。
#[tokio::test]
async fn fork_session_copies_rules_file() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    let rules_dir = tmp.path().join("sessions").join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();

    let new_bare_session = || async {
        let id = crate::types::SessionId::new();
        kernel
            .session_store()
            .await
            .create(crate::storage::NewSession::new(id.clone()))
            .await
            .unwrap();
        id
    };

    // 有 rules：fork 后 child 拿到同内容副本。
    let parent = new_bare_session().await;
    std::fs::write(rules_dir.join(format!("{parent}.md")), "用中文回答。").unwrap();
    let child = kernel
        .fork_session(&parent, crate::permission::Level::Caution)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(rules_dir.join(format!("{child}.md"))).unwrap(),
        "用中文回答。"
    );

    // 无 rules：fork 正常完成，不落 rules 文件。
    let bare = new_bare_session().await;
    let child = kernel
        .fork_session(&bare, crate::permission::Level::Caution)
        .await
        .unwrap();
    assert!(!rules_dir.join(format!("{child}.md")).exists());

    kernel.stop().await;
}

/// `get_session_rules`：channel 层经 routing 行解析 chat id 再读文件
/// （thread 行的 `actual_chat_id` 已 denormalize 父群 id，无需 thread→chat
/// 反查），session 层按会话 id 读；sub-agent 永不返回 session 层——与
/// spawn 时不注入对齐，视图不能展示下次 spawn 不会注入的规则。
#[tokio::test]
async fn get_session_rules_layers_and_sub_agent_exclusion() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        channels: vec![crate::channels::ChannelConfig {
            name: "mock".to_string(),
            enabled: true,
            platform: crate::channels::PlatformConfig::Feishu {
                app_id: "app".to_string(),
                app_secret: "secret".to_string(),
            },
            ..Default::default()
        }],
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    // Thread-scoped routing row: mapping key is the thread, actual chat
    // id the parent chat — rules resolve against the chat.
    let sid = crate::types::SessionId::new();
    kernel
        .channel_manager()
        .expect("channel hub")
        .store()
        .save_mapping(
            "mock",
            "omt_1",
            &sid,
            "oc_1",
            None,
            crate::channels::MappingKind::Normal,
        )
        .await
        .unwrap();

    let channel_dir = tmp.path().join("channels").join("rules");
    std::fs::create_dir_all(&channel_dir).unwrap();
    std::fs::write(channel_dir.join("oc_1.md"), "用中文回答。").unwrap();
    let session_dir = tmp.path().join("sessions").join("rules");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join(format!("{sid}.md")), "只答本话题。").unwrap();

    let rules = kernel.get_session_rules(&sid).await.unwrap();
    assert_eq!(rules.chat_id.as_deref(), Some("oc_1"));
    assert_eq!(rules.channel_rules.as_deref(), Some("用中文回答。"));
    assert_eq!(rules.session_rules.as_deref(), Some("只答本话题。"));

    // Sub-agent：即使存在同名 rules 文件、甚至存在 routing 行，两层都不
    // 返回（conductor 的 !is_sub_agent 哨兵在此同构）。
    let sub = crate::types::SessionId::from(format!("{}xyz", crate::types::SUB_PREFIX));
    std::fs::write(session_dir.join(format!("{sub}.md")), "不该显示").unwrap();
    kernel
        .channel_manager()
        .expect("channel hub")
        .store()
        .save_mapping(
            "mock",
            "omt_sub",
            &sub,
            "oc_1",
            None,
            crate::channels::MappingKind::Normal,
        )
        .await
        .unwrap();
    let rules = kernel.get_session_rules(&sub).await.unwrap();
    assert_eq!(rules.session_rules, None);
    assert_eq!(rules.chat_id, None);
    assert_eq!(rules.channel_rules, None);

    kernel.stop().await;
}

/// `get/set_session_context_window`：覆盖 → 生效值与来源正确；清除 →
/// 回落模型默认；`Some(0)` 拒绝；未知 session 报 NotFound；换模型
/// **不清**覆盖（`model_default` 跟随新模型）；create 传 Some(0) 过滤为
/// 无覆盖。
#[tokio::test]
async fn session_context_window_override_roundtrip() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models = vec![
        crate::provider::ModelConfig {
            name: "m1".to_string(),
            context_window: 128_000,
            ..Default::default()
        },
        crate::provider::ModelConfig {
            name: "m2".to_string(),
            context_window: 800_000,
            ..Default::default()
        },
    ];
    config.agent.default_model = "m1".to_string();
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    let new_session = |context_window| crate::kernel::CreateSessionInput {
        origin: crate::storage::SessionOrigin::User,
        project_id: None,
        working_dir: None,
        auto_approve_level: None,
        tool_blocklist: vec![],
        model_key: None,
        context_window,
    };
    let sid = kernel.create_session(new_session(None)).await.unwrap();

    // 无覆盖：生效值 == 模型默认，override 为 None。
    let info = kernel.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, None);
    assert_eq!(info.effective, info.model_default);
    assert_eq!(info.model_default, 128_000);

    // 设置覆盖：生效值 == 覆盖。
    kernel
        .set_session_context_window(&sid, Some(400_000))
        .await
        .unwrap();
    let info = kernel.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, Some(400_000));
    assert_eq!(info.effective, 400_000);

    // 换模型不清覆盖：override 保留，model_default 跟随新模型。
    kernel.set_session_model(&sid, "m2").await.unwrap();
    let info = kernel.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, Some(400_000), "override survives /model");
    assert_eq!(info.effective, 400_000);
    assert_eq!(info.model_default, 800_000);
    assert_eq!(info.model_key, "m2");

    // `Some(0)` 拒绝且不写。
    assert!(kernel
        .set_session_context_window(&sid, Some(0))
        .await
        .is_err());
    let info = kernel.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, Some(400_000));

    // 清除：回落模型默认。
    kernel.set_session_context_window(&sid, None).await.unwrap();
    let info = kernel.get_session_context_window(&sid).await.unwrap();
    assert_eq!(info.override_, None);
    assert_eq!(info.effective, info.model_default);

    // create 传 Some(0)：过滤为无覆盖。
    let zero_sid = kernel.create_session(new_session(Some(0))).await.unwrap();
    let info = kernel.get_session_context_window(&zero_sid).await.unwrap();
    assert_eq!(info.override_, None, "Some(0) filtered at create");

    // 未知 session：NotFound。
    let missing = crate::types::SessionId::new();
    assert!(kernel
        .set_session_context_window(&missing, Some(1))
        .await
        .is_err());
    assert!(kernel.get_session_context_window(&missing).await.is_err());

    kernel.stop().await;
}

/// `set_session_model`：设非默认 → 钉选持久化；设回配置默认 → 清钉选
///（跟随默认，含以后换默认）；未知 key / 未知 session 报错。
#[tokio::test]
async fn set_session_model_default_clears_pin() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models = vec![
        crate::provider::ModelConfig {
            name: "m1".to_string(),
            ..Default::default()
        },
        crate::provider::ModelConfig {
            name: "m2".to_string(),
            ..Default::default()
        },
    ];
    config.agent.default_model = "m1".to_string();
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();

    let sid = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: None,
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    assert_eq!(kernel.get_session_model(&sid).await, "m1");

    // 非默认：钉选。
    kernel.set_session_model(&sid, "m2").await.unwrap();
    assert_eq!(kernel.get_session_model(&sid).await, "m2");

    // 设回默认：清钉选（存储层 model_key 回到 NULL，不再跟随钉住的名字）。
    kernel.set_session_model(&sid, "m1").await.unwrap();
    assert_eq!(kernel.get_session_model(&sid).await, "m1");
    let info = kernel
        .session_store()
        .await
        .get(&sid)
        .await
        .unwrap()
        .expect("session exists");
    assert_eq!(info.model_key, None, "pin cleared when set to default");

    // 未知 key / 未知 session。
    assert!(kernel.set_session_model(&sid, "nope").await.is_err());
    let missing = crate::types::SessionId::new();
    assert!(kernel.set_session_model(&missing, "m2").await.is_err());

    // 创建时传配置默认视同未指定（存储 NULL，不钉）。
    let created = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: None,
            auto_approve_level: None,
            tool_blocklist: vec![],
            model_key: Some("m1".to_string()),
            context_window: None,
        })
        .await
        .unwrap();
    let info = kernel
        .session_store()
        .await
        .get(&created)
        .await
        .unwrap()
        .expect("session exists");
    assert_eq!(info.model_key, None, "create with default = no pin");

    kernel.stop().await;
}

/// `preview_system_prompt` 与真实 spawn 同一装配路径的回归锁：mock LLM
/// 记录请求体里的 system 段，spawn 一轮后必须与 RPC 预览逐字一致
/// （同 cwd / 同 session，含 workspace skill 段）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_system_prompt_matches_spawn() {
    use crate::provider::ModelConfig;
    use std::sync::{Arc, Mutex};

    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let bodies = Arc::clone(&bodies);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) =
                            buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                        {
                            break pos;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < content_length {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
                    let body = "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{body}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
    }

    let tmp = tempfile::TempDir::new().unwrap();
    // workspace skill：锁 skills 表段同样被装配。
    let skill_dir = tmp.path().join(".agents/skills/parity-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: parity-skill\ndescription: parity lock fixture\n---\nfixture body\n",
    )
    .unwrap();

    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    kernel
        .send_message_inner(
            &sid,
            vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
            false,
        )
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while bodies.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "mock LLM never received a request"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // 等 run 停完（finish 已回），再取 prompt 对比。
    while kernel.conductor.is_running(&sid) {
        assert!(std::time::Instant::now() < deadline, "run never finished");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let body: serde_json::Value =
        serde_json::from_str(&bodies.lock().unwrap()[0]).expect("request body is JSON");
    let spawn_system = {
        let sys = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "system")
            .expect("request carries a system message");
        match sys["content"].as_str() {
            Some(s) => s.to_string(),
            // OpenAIContent::Blocks：文本块数组，拼接还原。
            None => sys["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join(""),
        }
    };

    let preview = kernel
        .preview_system_prompt(
            Some(tmp.path().to_string_lossy().to_string()),
            Some(sid.0.to_string()),
            None,
        )
        .await
        .expect("preview ok");
    let (preview_system, preview_tail) = preview
        .split_once("\n\n--- env (user message) ---\n\n")
        .expect("preview separates the static SP from the user messages");
    assert_eq!(
        spawn_system, preview_system,
        "preview_system_prompt 的 SP 部分必须与真实 spawn 的 system message 逐字一致"
    );
    assert!(
        preview_tail.contains("parity-skill"),
        "skills 表在 preview 的 user message 部分：\n{preview}"
    );
    assert!(
        !spawn_system.contains("parity-skill"),
        "static SP carries no skills table (cache-shared across sessions)"
    );
    // 真实请求里 skills 表由固定 user 消息携带（紧跟 system 之后）。
    let skills_user = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .any(|m| {
            let text: String = m["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            text.contains(crate::prompt::SESSION_SKILLS_MARKER) && text.contains("parity-skill")
        });
    assert!(
        skills_user,
        "request carries the skills table in a marked user message"
    );

    kernel.stop().await;
}

/// deferred MCP 配置下 preview 与 spawn 同样携带静态命名空间段（逐字一致回归锁）。
#[cfg(feature = "mcp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_system_prompt_with_deferred_namespaces_matches_spawn() {
    use crate::provider::ModelConfig;
    use std::sync::{Arc, Mutex};

    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let bodies = Arc::clone(&bodies);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) =
                            buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                        {
                            break pos;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < content_length {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
                    let body = "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{body}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
    }

    let tmp = tempfile::TempDir::new().unwrap();
    // deferred server 指向不存在的二进制：静态 namespace/has_deferred_tools 只看配置，
    // 预连接快速失败且不产生子进程，不干扰 prompt 对比。
    std::fs::create_dir_all(tmp.path().join("extensions/nsdemo")).unwrap();
    std::fs::write(
        tmp.path().join("extensions/nsdemo/mcp.toml"),
        "enabled = true\n\n[servers.nsdemo]\ncommand = \"/nonexistent/yomi-preview-ns-bin\"\nexposure = \"deferred\"\ndescription = \"Deferred namespace demo server\"\n",
    )
    .unwrap();

    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    kernel
        .send_message_inner(
            &sid,
            vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
            false,
        )
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while bodies.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "mock LLM never received a request"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    while kernel.conductor.is_running(&sid) {
        assert!(std::time::Instant::now() < deadline, "run never finished");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let body: serde_json::Value =
        serde_json::from_str(&bodies.lock().unwrap()[0]).expect("request body is JSON");
    let spawn_system = {
        let sys = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "system")
            .expect("request carries a system message");
        match sys["content"].as_str() {
            Some(s) => s.to_string(),
            None => sys["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join(""),
        }
    };

    let preview = kernel
        .preview_system_prompt(
            Some(tmp.path().to_string_lossy().to_string()),
            Some(sid.0.to_string()),
            None,
        )
        .await
        .expect("preview ok");
    assert!(preview.contains("# Deferred tool namespaces"), "{preview}");
    assert!(preview.contains("- mcp__nsdemo:"), "{preview}");
    let preview_system = preview
        .split_once("\n\n--- env (user message) ---\n\n")
        .map(|(sp, _)| sp)
        .expect("preview separates the static SP from the user messages");
    assert_eq!(
        spawn_system, preview_system,
        "preview_system_prompt 与 spawn 在 deferred 命名空间段上必须逐字一致"
    );

    kernel.stop().await;
}

// ── 关停前置：stop_active_runs ─────────────────────────────────────

const SSE_READ_TOOL_CALL: &str = concat!(
    "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"/nonexistent-yomi-test\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: [DONE]\n\n"
);
const SSE_OK: &str = "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const SSE_HANG_CHUNK: &str = "data: {\"id\":\"hang\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"...\"},\"finish_reason\":null}]}\n\n";

/// 脚本化 mock LLM：读完请求后调 `respond(第几次请求, 请求体)`；返回
/// `Some(sse)` 写回并关闭，`None` 写首个 chunk 后挂起直到客户端断开。
/// 返回监听地址、请求计数与请求体列表（供断言 steer 是否进入本轮）。
/// 拦住首个模型请求的响应，让测试能在「首轮已在跑、下一步尚未发出」时注入 steer。
#[derive(Default)]
struct FirstRequestGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

async fn scripted_llm_server(
    respond: impl FnMut(usize, &str) -> Option<&'static str> + Send + 'static,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    scripted_llm_server_gated(respond, None).await
}

async fn scripted_llm_server_gated(
    respond: impl FnMut(usize, &str) -> Option<&'static str> + Send + 'static,
    gate: Option<std::sync::Arc<FirstRequestGate>>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let respond = Arc::new(Mutex::new(respond));
    tokio::spawn({
        let calls = Arc::clone(&calls);
        let bodies = Arc::clone(&bodies);
        async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let calls = Arc::clone(&calls);
                let bodies = Arc::clone(&bodies);
                let respond = Arc::clone(&respond);
                let gate = gate.clone();
                tokio::spawn(async move {
                    // 读完整请求（headers + body），避免客户端早夭。
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) =
                            buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                        {
                            break pos;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < content_length {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let request_body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    bodies.lock().unwrap().push(request_body.clone());
                    if n == 1 {
                        if let Some(g) = &gate {
                            g.entered.notify_one();
                            g.release.notified().await;
                        }
                    }
                    let next = (respond.lock().unwrap())(n, &request_body);
                    let Some(sse) = next else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{SSE_HANG_CHUNK}"
                        );
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                        // 挂起：等客户端断开（cancel 后 agent drop 流），永不写 finish。
                        let mut sink = [0u8; 64];
                        let _ = sock.read(&mut sink).await;
                        return;
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{sse}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        }
    });
    (addr, calls, bodies)
}

/// 挂起 mock LLM：SSE 回首个 chunk 后保持连接不再写——agent 停在
/// Streaming，直到 cancel 把流断开。返回监听地址。
async fn hanging_llm_server() -> std::net::SocketAddr {
    scripted_llm_server(|_, _| None).await.0
}

/// 关停前置：在跑的 run 按 /stop 同路径停完、终态事件投递后 `stop()`
/// 才返回——通道状态卡得以 morph 进终态，而不是冻结在"运行中"。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_winds_down_active_run_before_shutdown() {
    use crate::event::{AgentEvent, AgentStatus, Event, StopReason};
    use crate::provider::ModelConfig;

    let addr = hanging_llm_server().await;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    // bus 关停后 subscriber 仍能收完存量——收集 task 全程跑，stop() 后汇合。
    let mut events = kernel.event_bus().unwrap().subscribe_all();
    let collect = tokio::spawn(async move {
        let mut saw_shutdown = false;
        while let Some((_, envelope)) = events.recv().await {
            if matches!(
                envelope.event,
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Stopped {
                        reason: StopReason::Shutdown,
                        ..
                    }
                })
            ) {
                saw_shutdown = true;
            }
        }
        saw_shutdown
    });

    kernel
        .send_message_inner(
            &sid,
            vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
            false,
        )
        .await
        .unwrap();

    // mock LLM 挂起 → run 停在 Streaming。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !kernel.conductor.is_running(&sid) {
        assert!(
            std::time::Instant::now() < deadline,
            "run never reached a running state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let started = std::time::Instant::now();
    kernel.stop().await;
    let elapsed = started.elapsed();

    // stop() 返回时 run 已停完——且远快于 60s 等待上界（cancel 即断流）。
    assert!(!kernel.conductor.is_running(&sid));
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "wind-down should finish far below the 60s cap, took {elapsed:?}"
    );
    // 终态事件（Stopped{Shutdown}）已在 bus 关停前投递。
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), collect)
            .await
            .expect("event collector hung")
            .expect("event collector panicked"),
        "no Stopped{{Shutdown}} event was delivered before shutdown"
    );
    // 上下文落盘带 shutdown 打断标记（模型下次醒来知道输出被截断）。
    let transcript =
        std::fs::read_to_string(tmp.path().join("sessions").join(format!("{}.jsonl", sid.0)))
            .expect("transcript should exist");
    assert!(
        transcript.contains("[interrupted: daemon shutdown]"),
        "transcript missing the shutdown interruption marker"
    );
}

/// 无在跑 run 时 `stop()` 零开销（不停 run、不留投递 grace）。
#[tokio::test]
async fn stop_without_active_run_returns_immediately() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.gc.auto = false;
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let started = std::time::Instant::now();
    kernel.stop().await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "idle shutdown should be near-instant"
    );
}

/// intake 闸（关停第①步）：关闭后 `send_message` 不再 spawn run——
/// conductor 消费 input 但 `wake_agent` 被闸挡住，连 `Running` 事件都没有。
#[tokio::test]
async fn intake_closed_blocks_new_spawns() {
    use crate::event::{AgentEvent, AgentStatus, Event};

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.gc.auto = false;
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    let mut events = kernel.event_bus().unwrap().subscribe_all();
    kernel.intake_token().cancel();
    assert!(!kernel.intake_open());

    kernel
        .send_message_inner(
            &sid,
            vec![crate::types::ContentBlock::Text {
                text: "hi".to_string(),
            }],
            false,
        )
        .await
        .unwrap();

    // 给 conductor 一个处理窗口：闸着则永不 spawn。
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!kernel.conductor.is_running(&sid));
    while let Ok(Some((_, envelope))) =
        tokio::time::timeout(std::time::Duration::ZERO, events.recv()).await
    {
        assert!(
            !matches!(
                envelope.event,
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Running
                })
            ),
            "gated intake must not emit Lifecycle(Running)"
        );
    }

    kernel.stop().await;
}

/// 风停冒烟：mailbox 有排队消息的挂起 run 能被 stop 停掉，且 Running
/// 事件恰好一次。注意本测试**不是**复活根修的区分性覆盖——Shutdown
/// 臂先清 mailbox 再判 respawn，排队消息在 stop 前已入 mailbox 时新
/// 旧代码都不会复活；闸的区分性覆盖在
/// `intake_closed_blocks_new_spawns`（S3 评审结论）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_does_not_respawn_queued_run() {
    use crate::event::{AgentEvent, AgentStatus, Event, StopReason};
    use crate::provider::ModelConfig;

    let addr = hanging_llm_server().await;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    let mut events = kernel.event_bus().unwrap().subscribe_all();
    let collect = tokio::spawn(async move {
        let (mut running, mut saw_shutdown) = (0usize, false);
        while let Some((_, envelope)) = events.recv().await {
            match envelope.event {
                Event::Agent(AgentEvent::Lifecycle {
                    state: AgentStatus::Running,
                }) => running += 1,
                Event::Agent(AgentEvent::Lifecycle {
                    state:
                        AgentStatus::Stopped {
                            reason: StopReason::Shutdown,
                            ..
                        },
                }) => saw_shutdown = true,
                _ => {}
            }
        }
        (running, saw_shutdown)
    });

    // run 起到 Streaming（mock LLM 挂起）。
    kernel
        .send_message_inner(
            &sid,
            vec![crate::types::ContentBlock::Text {
                text: "first".to_string(),
            }],
            false,
        )
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !kernel.conductor.is_running(&sid) {
        assert!(
            std::time::Instant::now() < deadline,
            "run never reached a running state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // 在跑期间再发一条——进 mailbox 排队（触发 Cancel 臂 respawn 的条件）。
    kernel
        .send_message_inner(
            &sid,
            vec![crate::types::ContentBlock::Text {
                text: "queued".to_string(),
            }],
            false,
        )
        .await
        .unwrap();

    kernel.stop().await;

    assert!(!kernel.conductor.is_running(&sid));
    let (running, saw_shutdown) = tokio::time::timeout(std::time::Duration::from_secs(5), collect)
        .await
        .expect("event collector hung")
        .expect("event collector panicked");
    assert!(saw_shutdown, "no Stopped{{Shutdown}} event delivered");
    assert_eq!(
        running, 1,
        "queued mailbox must not respawn a run during shutdown"
    );
}

// ── ext_route（内存回退路径）──────────────────────────────────────────

#[tokio::test]
async fn ext_route_concurrent_same_key_single_winner() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();

    let (r1, r2, r3) = tokio::join!(
        kernel.ext_route("gitlab-ci", "proj1"),
        kernel.ext_route("gitlab-ci", "proj1"),
        kernel.ext_route("gitlab-ci", "proj1"),
    );
    let (s1, c1) = r1.unwrap();
    let (s2, c2) = r2.unwrap();
    let (s3, c3) = r3.unwrap();
    assert_eq!(s1, s2);
    assert_eq!(s2, s3);
    let created = [c1, c2, c3].iter().filter(|c| **c).count();
    assert_eq!(created, 1, "exactly one caller must see created=true");

    // 后续单发调用：复用，不再创建。
    let (s4, c4) = kernel.ext_route("gitlab-ci", "proj1").await.unwrap();
    assert_eq!(s4, s1);
    assert!(!c4);
}

// ── 会话标题：只在没有标题时生成一次 ─────────────────────────────

/// 标题一次性生成：已有标题（自动生成或用户改名）时，后续消息既不调
/// 模型也不覆盖；标题为空时生成一次，之后同样不再重复。
#[tokio::test]
async fn session_title_is_generated_only_while_missing() {
    use crate::provider::ModelConfig;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 记录请求体的 mock LLM（回一个 "ok" 标题）。
    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let bodies = Arc::clone(&bodies);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) =
                            buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                        {
                            break pos;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < content_length {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
                    let body = "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{body}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    // 生成路径由这个开关决定；显式打开，避免默认值把测试落到兜底分支。
    config.features.update_session_title = Some(true);
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            ..super::CreateSessionInput::default()
        })
        .await
        .unwrap();

    let title = || {
        let kernel = &kernel;
        let sid = sid.clone();
        async move {
            kernel
                .session_store()
                .await
                .get(&sid)
                .await
                .unwrap()
                .unwrap()
                .title
        }
    };

    // ① 空标题 → 生成一次
    kernel.update_session_title_after_message(sid.clone(), "第一个问题".to_string());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while title().await.is_none() {
        assert!(std::time::Instant::now() < deadline, "标题生成没有落库");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(title().await.as_deref(), Some("ok"));
    let calls_after_first = bodies.lock().unwrap().len();
    assert_eq!(calls_after_first, 1, "第一次应当只调一次模型");

    // ② 已有标题 → 再发消息不调模型、不改标题
    kernel.update_session_title_after_message(sid.clone(), "第二个问题".to_string());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        bodies.lock().unwrap().len(),
        calls_after_first,
        "已有标题时不应再调用标题模型"
    );
    assert_eq!(title().await.as_deref(), Some("ok"));

    // ③ 用户改名后同样不被覆盖
    kernel
        .rename_session(&sid, "用户改名".to_string())
        .await
        .unwrap();
    kernel.update_session_title_after_message(sid.clone(), "第三个问题".to_string());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(title().await.as_deref(), Some("用户改名"));
    assert_eq!(bodies.lock().unwrap().len(), calls_after_first);

    kernel.stop().await;
}

/// 同会话连派三件任务：取消排队的 #2 不停在跑的 #1；再取消在跑的 #1，
/// 只停 #1 那一轮并接着跑 #3，#2 的排队信封已被撤回、不会复活。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_task_preserves_other_queued_tasks_and_running_turn() {
    use crate::provider::ModelConfig;
    use crate::tasks::{NewTask, StatusChange};

    let addr = hanging_llm_server().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    let create_started = |title: &str| {
        let kernel = &kernel;
        let sid = sid.clone();
        let title = title.to_string();
        async move {
            kernel
                .task_create(NewTask {
                    title,
                    session_id: Some(sid),
                    start: true,
                    ..Default::default()
                })
                .await
                .unwrap()
        }
    };
    let queue_len = |kernel: &crate::Kernel, sid: &crate::types::SessionId| {
        let mb = kernel.conductor.mailbox(sid).expect("mailbox exists");
        async move { mb.snapshot().await.queue.len() }
    };

    let t1 = create_started("任务一").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !kernel.tasks().show(&t1.id).await.unwrap().running {
        assert!(std::time::Instant::now() < deadline, "t1 never started");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let t2 = create_started("任务二").await;
    let t3 = create_started("任务三").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while queue_len(&kernel, &sid).await != 2 {
        assert!(std::time::Instant::now() < deadline, "t2/t3 not queued");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // 取消尚未开轮的 #2：只撤回它的排队信封，#1 照跑、#3 保留。
    kernel
        .task_status(
            &t2.id,
            StatusChange::Cancelled { note: None },
            crate::tasks::Caller::default(),
        )
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while queue_len(&kernel, &sid).await != 1 {
        assert!(std::time::Instant::now() < deadline, "t2 not retracted");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(kernel.tasks().show(&t1.id).await.unwrap().running);
    assert!(kernel.conductor.is_running(&sid));
    // 给错误的会话级取消留出传播窗口：#1 不得被 #2 的取消连带停掉。
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let d1 = kernel.tasks().show(&t1.id).await.unwrap();
    assert!(d1.running, "取消排队的 #2 不得误停在跑的 #1");
    assert!(
        !d1.log
            .iter()
            .any(|e| e.kind == crate::storage::LogKind::TurnEnded),
        "#1 在取消 #2 后不应出现 turn_ended"
    );

    // 取消在跑的 #1：停掉 #1 的挂起轮次，respawn 后接着跑 #3。
    kernel
        .task_status(
            &t1.id,
            StatusChange::Cancelled { note: None },
            crate::tasks::Caller::default(),
        )
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !kernel.tasks().show(&t3.id).await.unwrap().running {
        assert!(
            std::time::Instant::now() < deadline,
            "t3 never started after t1 cancel"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let d1 = kernel.tasks().show(&t1.id).await.unwrap();
    assert!(!d1.running);
    assert!(d1.log.iter().any(|e| {
        e.kind == crate::storage::LogKind::TurnEnded && e.reason.as_deref() == Some("cancelled")
    }));
    let d2 = kernel.tasks().show(&t2.id).await.unwrap();
    assert_eq!(d2.turns, 0, "撤回的 #2 不该再开轮");
    assert!(kernel.tasks().show(&t3.id).await.unwrap().running);

    kernel.stop().await;
}

/// 任务在 S1 排队未开轮时被 `assign` 换绑到 S2：`assign` 立即撤回 S1 mailbox
/// 里残留的旧信封（不停 S1 正在跑的其他任务轮）并把任务交给 S2 起轮；随后结案
/// 停掉的是 S2 上的在跑轮，S1 的其他任务仍不受影响。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assign_hands_off_queued_envelope_and_close_stops_new_session_turn() {
    use crate::provider::ModelConfig;
    use crate::tasks::{AssignTarget, NewTask, StatusChange};

    let addr = hanging_llm_server().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let s1 = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let s2 = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    let busy = kernel
        .task_create(NewTask {
            title: "S1 在跑".into(),
            session_id: Some(s1.clone()),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !kernel.tasks().show(&busy.id).await.unwrap().running {
        assert!(
            std::time::Instant::now() < deadline,
            "busy task never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let moved = kernel
        .task_create(NewTask {
            title: "待换绑".into(),
            session_id: Some(s1.clone()),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let mb1 = kernel.conductor.mailbox(&s1).expect("S1 mailbox");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while mb1.snapshot().await.queue.len() != 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "moved task not queued"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(mb1.has_task(moved.id).await);

    kernel
        .task_assign(
            &moved.id,
            AssignTarget::Session(s2.clone()),
            crate::tasks::Caller::default(),
        )
        .await
        .unwrap();
    // assign 即撤回 S1 里 moved 的未消费排队信封，并让 S2 认领开跑 moved。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while mb1.has_task(moved.id).await {
        assert!(
            std::time::Instant::now() < deadline,
            "assign 后旧会话排队信封应立即撤回"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        kernel.tasks().show(&busy.id).await.unwrap().running,
        "S1 其他任务轮不被停"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let detail = kernel.tasks().show(&moved.id).await.unwrap();
        if detail.running && detail.running_sessions.contains(&s2) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "moved 未在 S2 上起轮: {detail:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    kernel
        .task_status(
            &moved.id,
            StatusChange::Cancelled { note: None },
            crate::tasks::Caller::default(),
        )
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let detail = kernel.tasks().show(&moved.id).await.unwrap();
        let ended_cancelled = detail.log.iter().any(|e| {
            e.kind == crate::storage::LogKind::TurnEnded && e.reason.as_deref() == Some("cancelled")
        });
        if !detail.running && ended_cancelled {
            assert_eq!(detail.task.session_id.as_ref(), Some(&s2));
            assert_eq!(detail.turns, 1, "moved 只在 S2 跑了一轮");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "结案后 S2 上的 moved 轮未收口"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        kernel.tasks().show(&busy.id).await.unwrap().running,
        "S1 其他任务仍正常在跑"
    );

    kernel.stop().await;
}

/// 立即回 "ok" 并结束 SSE 的 mock LLM。
async fn completing_llm_server() -> std::net::SocketAddr {
    scripted_llm_server(|_, _| Some(SSE_OK)).await.0
}

/// 会话空闲时收到带任务来源的 `Steer`（人 / creator 评论兜底）：
/// 拉起一轮普通回合，照常记 `turn_started` / `turn_ended(completed)`。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_task_steer_records_a_full_turn() {
    use crate::agent::AgentInput;
    use crate::provider::ModelConfig;
    use crate::tasks::NewTask;
    use crate::types::InputOrigin;

    let addr = completing_llm_server().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let task = kernel
        .task_create(NewTask {
            title: "闲时纠偏".into(),
            session_id: Some(sid.clone()),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();

    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::Steer {
                user_initiated: false,
                content: vec![ContentBlock::Text {
                    text: "空闲兜底开轮".into(),
                }],
                origin: Some(InputOrigin::Task {
                    task_id: task.id,
                    turn_seq: None,
                }),
            },
        )
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let detail = kernel.tasks().show(&task.id).await.unwrap();
        if detail.turns == 1 && !detail.running {
            assert!(detail.log.iter().any(|e| {
                e.kind == crate::storage::LogKind::TurnEnded
                    && e.reason.as_deref() == Some("completed")
            }));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "steer turn not settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    kernel.stop().await;
}

/// 库里有未收口的 `turn_started` 但内存没有活跃 agent（如 daemon 重启后）：
/// `running` 只认 `Conductor` 的活跃轮次，不把历史账当成「在跑」。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dangling_db_turn_does_not_mark_task_running() {
    use crate::provider::ModelConfig;
    use crate::storage::TaskFilter;
    use crate::tasks::NewTask;

    let addr = completing_llm_server().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let task = kernel
        .task_create(NewTask {
            title: "悬空轮次".into(),
            session_id: Some(sid.clone()),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    kernel
        .tasks()
        .record_turn_started(&task.id, &sid)
        .await
        .unwrap();

    let detail = kernel.tasks().show(&task.id).await.unwrap();
    assert_eq!(detail.turns, 1, "历史账已记一轮");
    assert!(
        !detail.running,
        "无活跃 agent 时未收口的 turn_started 不算在跑"
    );
    let list = kernel.tasks().list(&TaskFilter::default()).await.unwrap();
    assert!(!list.iter().find(|r| r.task.id == task.id).unwrap().running);
    assert!(kernel
        .tasks()
        .current(&sid)
        .await
        .unwrap()
        .unwrap()
        .running
        .is_empty());

    kernel.stop().await;
}

/// 任务 #1 在跑时收到同任务的 `Steer`（运行中评论纠偏当前轮）：
/// 并入 #1 的下一次模型调用，不另起轮，收尾仍关 #1 且 `turns == 1`。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_turn_same_task_steer_injects_into_running_turn() {
    use crate::agent::AgentInput;
    use crate::event::{AgentEvent, AgentStatus, Event};
    use crate::provider::ModelConfig;
    use crate::storage::LogKind;
    use crate::tasks::NewTask;
    use crate::types::InputOrigin;
    use std::sync::atomic::Ordering;

    let gate = std::sync::Arc::new(FirstRequestGate::default());
    let (addr, calls, bodies) = scripted_llm_server_gated(
        |n, _| match n {
            1 => Some(SSE_READ_TOOL_CALL),
            _ => Some(SSE_OK),
        },
        Some(std::sync::Arc::clone(&gate)),
    )
    .await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let mut events = kernel.event_bus().unwrap().subscribe_all();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let t1 = kernel
        .task_create(NewTask {
            title: "在跑".into(),
            session_id: Some(sid.clone()),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();

    // 首个请求在飞 = #1 已在跑且下一轮 steer 检查尚未发生。
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("first request in flight");
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::Steer {
                user_initiated: false,
                content: vec![ContentBlock::Text {
                    text: "同任务纠偏标记".into(),
                }],
                origin: Some(InputOrigin::Task {
                    task_id: t1.id,
                    turn_seq: None,
                }),
            },
        )
        .unwrap();
    let mb = kernel.conductor.mailbox(&sid).expect("mailbox exists");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while mb.lens().await.0 == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("steer enqueued");
    gate.release.notify_one();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "t1 Stopped not observed");
        if let Ok(Some((_, envelope))) = tokio::time::timeout(remaining, events.recv()).await {
            if let Event::Agent(AgentEvent::Lifecycle {
                state:
                    AgentStatus::Stopped {
                        origin: Some(InputOrigin::Task { task_id, turn_seq }),
                        ..
                    },
            }) = envelope.event
            {
                assert_eq!(task_id, t1.id);
                assert!(turn_seq.is_some(), "在跑轮次的 turn_seq 不应被 steer 清掉");
                break;
            }
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        bodies.lock().unwrap()[1].contains("同任务纠偏标记"),
        "同任务评论应进入当前轮的第二次模型调用"
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let d1 = kernel.tasks().show(&t1.id).await.unwrap();
        if d1.log.iter().any(|e| e.kind == LogKind::TurnEnded) {
            assert_eq!(d1.turns, 1);
            assert!(d1.log.iter().any(|e| {
                e.kind == LogKind::TurnEnded && e.reason.as_deref() == Some("completed")
            }));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "t1 turn_ended not recorded"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    kernel.stop().await;
}

/// 任务 #1 在跑时收到同会话任务 #2 的 `Steer`（异任务评论）：
/// 不并入 #1 的当前轮；等 #1 收口后空闲起 #2 自己的一轮，各记各的轮次账。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_turn_cross_task_steer_waits_for_own_turn() {
    use crate::agent::AgentInput;
    use crate::event::{AgentEvent, AgentStatus, Event};
    use crate::provider::ModelConfig;
    use crate::storage::LogKind;
    use crate::tasks::NewTask;
    use crate::types::InputOrigin;
    use std::sync::atomic::Ordering;

    let gate = std::sync::Arc::new(FirstRequestGate::default());
    let (addr, calls, bodies) = scripted_llm_server_gated(
        |n, _| match n {
            1 => Some(SSE_READ_TOOL_CALL),
            _ => Some(SSE_OK),
        },
        Some(std::sync::Arc::clone(&gate)),
    )
    .await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let mut events = kernel.event_bus().unwrap().subscribe_all();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let t1 = kernel
        .task_create(NewTask {
            title: "在跑".into(),
            session_id: Some(sid.clone()),
            start: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let t2 = kernel
        .task_create(NewTask {
            title: "待办".into(),
            session_id: Some(sid.clone()),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("first request in flight");
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::Steer {
                user_initiated: false,
                content: vec![ContentBlock::Text {
                    text: "异任务评论标记".into(),
                }],
                origin: Some(InputOrigin::Task {
                    task_id: t2.id,
                    turn_seq: None,
                }),
            },
        )
        .unwrap();
    let mb = kernel.conductor.mailbox(&sid).expect("mailbox exists");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while mb.lens().await.0 == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("steer enqueued");
    gate.release.notify_one();

    let mut stopped_tasks = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while stopped_tasks.len() < 2 {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "both tasks should stop, got {stopped_tasks:?}"
        );
        if let Ok(Some((_, envelope))) = tokio::time::timeout(remaining, events.recv()).await {
            if let Event::Agent(AgentEvent::Lifecycle {
                state:
                    AgentStatus::Stopped {
                        origin: Some(InputOrigin::Task { task_id, .. }),
                        ..
                    },
            }) = envelope.event
            {
                stopped_tasks.push(task_id);
            }
        }
    }
    assert_eq!(stopped_tasks, vec![t1.id, t2.id]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    {
        let bodies = bodies.lock().unwrap();
        assert!(
            !bodies[1].contains("异任务评论标记"),
            "#2 的评论不得被吞进 #1 的当前轮"
        );
        assert!(
            bodies[2].contains("异任务评论标记"),
            "#1 收口后应为 #2 独立起轮并携带其评论"
        );
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let d1 = kernel.tasks().show(&t1.id).await.unwrap();
        let d2 = kernel.tasks().show(&t2.id).await.unwrap();
        let ended = |d: &crate::tasks::TaskDetail| {
            d.log
                .iter()
                .any(|e| e.kind == LogKind::TurnEnded && e.reason.as_deref() == Some("completed"))
        };
        if ended(&d1) && ended(&d2) {
            assert_eq!(d1.turns, 1);
            assert_eq!(d2.turns, 1, "异任务评论必须给 #2 记下自己的一轮");
            assert!(!d1.running && !d2.running);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "both turns should settle"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    kernel.stop().await;
}

/// M1 回归：带旧水位 `cutoff` 的 `CancelTask` 不能撤掉水位后新投的信封，也不能停掉
/// 水位后新认领的本任务轮；对照组（当前水位 `cutoff`）能正常停轮，且被保留的新信封
/// 随后被真正执行。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_task_cutoff_spares_post_cutoff_turn_and_envelope() {
    use crate::agent::AgentInput;
    use crate::event::{AgentEvent, AgentStatus, Event, StopReason};
    use crate::provider::ModelConfig;
    use crate::tasks::NewTask;
    use crate::types::InputOrigin;
    use std::sync::atomic::Ordering;

    // 第 1 次模型请求挂起（直到客户端断开）；后续请求立即成功返回。
    let (addr, calls, _bodies) =
        scripted_llm_server(|n, _| if n == 1 { None } else { Some(SSE_OK) }).await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let mut events = kernel.event_bus().unwrap().subscribe_all();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    // cutoff_turn 早于任务轮的 claimed_at：模拟一个签发得很早、调度很晚才到的取消。
    let cutoff_turn = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let task = kernel
        .task_create(NewTask {
            title: "水位取消测试".into(),
            session_id: Some(sid.clone()),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::Steer {
                user_initiated: false,
                content: vec![ContentBlock::Text {
                    text: "挂起的任务轮".into(),
                }],
                origin: Some(InputOrigin::Task {
                    task_id: task.id,
                    turn_seq: None,
                }),
            },
        )
        .unwrap();

    // 轮已认领 origin 且 LLM 请求在飞（挂起）。
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if calls.load(Ordering::SeqCst) == 1
                && kernel.tasks().show(&task.id).await.unwrap().running
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("task turn running and hanging on first LLM call");

    // normal 队列在 Streaming 期间不被消费：依次放入水位前旧信封与水位后新信封。
    let task_user = |body: &str| AgentInput::User {
        content: vec![ContentBlock::Text {
            text: body.to_string(),
        }],
        origin: Some(InputOrigin::Task {
            task_id: task.id,
            turn_seq: None,
        }),
    };
    kernel
        .input_bus
        .publish(sid.clone(), task_user("水位前旧信封OLD"))
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while kernel.mailbox_snapshot(&sid).await.queue.len() != 1 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("old envelope queued");

    let cutoff_env = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    kernel
        .input_bus
        .publish(sid.clone(), task_user("水位后新信封NEW"))
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while kernel.mailbox_snapshot(&sid).await.queue.len() != 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("new envelope queued");

    // 1) retract cutoff：撤掉 OLD 留下 NEW（队列 2→1 即处理完成屏障）。
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::CancelTask {
                task_id: task.id,
                stop_running: false,
                cutoff: cutoff_env,
            },
        )
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while kernel.mailbox_snapshot(&sid).await.queue.len() != 1 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("old envelope retracted");
    let snap = kernel.mailbox_snapshot(&sid).await;
    assert_eq!(snap.queue.len(), 1);
    assert!(
        snap.queue[0]
            .text
            .as_deref()
            .unwrap_or("")
            .contains("水位后新信封NEW"),
        "水位后新信封不被旧取消撤回"
    );

    // 2) running_this cutoff：cutoff_turn 早于本轮 claimed_at，旧取消不能停当前在跑轮。
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::CancelTask {
                task_id: task.id,
                stop_running: true,
                cutoff: cutoff_turn,
            },
        )
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert!(
        kernel.tasks().show(&task.id).await.unwrap().running,
        "水位后新认领的本任务轮不被旧取消停掉"
    );

    // 3) 对照：当前水位的取消正常停掉挂起轮并撤掉它之前的 NEW 信封（证明取消链路本身有效）。
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::CancelTask {
                task_id: task.id,
                stop_running: true,
                cutoff: chrono::Utc::now(),
            },
        )
        .unwrap();

    let mut saw_cancelled = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let Ok(Some((_, env))) =
            tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await
        else {
            break;
        };
        if let Event::Agent(AgentEvent::Lifecycle {
            state: AgentStatus::Stopped { reason, .. },
        }) = &env.event
        {
            if matches!(reason, StopReason::Cancelled { .. }) {
                saw_cancelled = true;
                break;
            }
        }
    }
    assert!(saw_cancelled, "当前水位取消应停掉旧挂起轮");
    assert!(
        kernel.mailbox_snapshot(&sid).await.queue.is_empty(),
        "当前水位取消把水位前的 NEW 信封一并撤掉"
    );
    kernel.stop().await;
}

/// M1 端到端回归：人 `done` 落库发出 `CancelTask` 后紧接着人 `reopen_done` 投复工信封，
/// 即便 Conductor 对两条输入并发 spawn 导致旧 `CancelTask` 后执行，复工信封也必须送达模型。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn done_then_immediate_reopen_delivers_every_reopen_envelope() {
    use crate::provider::ModelConfig;
    use crate::tasks::{Caller, NewTask, StatusChange};

    let (addr, _calls, bodies) = scripted_llm_server(|_, _| Some(SSE_OK)).await;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let task = kernel
        .task_create(NewTask {
            title: "结案即重开循环".into(),
            session_id: Some(sid.clone()),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();

    for round in 1..=8 {
        kernel
            .tasks()
            .status(
                &task.id,
                StatusChange::Done {
                    note: Some("先结案".into()),
                },
                Caller::default(),
            )
            .await
            .unwrap();
        let marker = format!("重开标记第{round}轮XYZ");
        kernel
            .tasks()
            .status(
                &task.id,
                StatusChange::Open {
                    note: Some(marker.clone()),
                },
                Caller::default(),
            )
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !bodies.lock().unwrap().iter().any(|b| b.contains(&marker)) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("第 {round} 轮重开信封未到达模型（被迟到的 CancelTask 撤回/取消）")
        });
    }

    kernel.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_notice_turn_skips_task_ledger_and_ignores_cancel_task() {
    use crate::agent::AgentInput;
    use crate::event::{AgentEvent, Event, StopReason};
    use crate::provider::ModelConfig;
    use crate::tasks::NewTask;
    use crate::types::InputOrigin;

    let gate = std::sync::Arc::new(FirstRequestGate::default());
    let addr = scripted_llm_server_gated(|_, _| Some(SSE_OK), Some(std::sync::Arc::clone(&gate)))
        .await
        .0;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.models.clear();
    config.models.push(ModelConfig {
        name: "stub".to_string(),
        model_id: "stub".to_string(),
        endpoint: format!("http://{addr}"),
        api_key: "stub".to_string(),
        context_window: 128_000,
        ..ModelConfig::default()
    });
    config.agent.default_model = "stub".to_string();
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();

    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    let task = kernel
        .task_create(NewTask {
            title: "通知隔离任务".into(),
            owner_session_id: Some(sid.clone()),
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();

    let mut events = kernel.subscribe_session_events(&sid);
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::Steer {
                user_initiated: false,
                content: vec![ContentBlock::Text {
                    text: "[task notice] 请验收".into(),
                }],
                origin: Some(InputOrigin::TaskNotice { task_id: task.id }),
            },
        )
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("notice turn reached LLM request");

    // 通知轮在跑期间：不占任务 running、不记 turn_started、不进 running_sessions。
    let detail = kernel.tasks().show(&task.id).await.unwrap();
    assert_eq!(detail.turns, 0, "TaskNotice 不写 turn_started 账");
    assert!(
        !detail.running && detail.running_sessions.is_empty(),
        "{detail:?}"
    );
    assert!(detail
        .log
        .iter()
        .all(|l| l.kind != crate::storage::LogKind::TurnStarted));

    // 即使直接往该会话发 stop_running=true 的 CancelTask，也不停通知轮。
    // 先放一个异来源 Task 占位 steer 进 steer 队列（DuringTurn 不会并入 TaskNotice 轮），
    // 等它出现在快照后再发 CancelTask；占位 steer 被 retract_task 撤掉即证明 CancelTask
    // 处理已走过撤回阶段（随后 running_this 对 TaskNotice 恒为 false），无需靠 sleep 猜时序。
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::Steer {
                user_initiated: false,
                content: vec![ContentBlock::Text {
                    text: "取消水位占位信封MARK".into(),
                }],
                origin: Some(InputOrigin::Task {
                    task_id: task.id,
                    turn_seq: None,
                }),
            },
        )
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !kernel.mailbox_snapshot(&sid).await.steer.iter().any(|i| {
            i.text
                .as_deref()
                .unwrap_or("")
                .contains("取消水位占位信封MARK")
        }) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("marker steer enqueued before CancelTask");

    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::CancelTask {
                task_id: task.id,
                stop_running: true,
                cutoff: chrono::Utc::now(),
            },
        )
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while kernel.mailbox_snapshot(&sid).await.steer.iter().any(|i| {
            i.text
                .as_deref()
                .unwrap_or("")
                .contains("取消水位占位信封MARK")
        }) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("CancelTask retracted marker steer");
    tokio::task::yield_now().await;
    gate.release.notify_one();

    let mut saw_stopped = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        let Ok(Some((_sid, env))) =
            tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await
        else {
            break;
        };
        if let Event::Agent(AgentEvent::Lifecycle {
            state: crate::event::AgentStatus::Stopped { reason, origin },
        }) = &env.event
        {
            assert!(
                matches!(reason, StopReason::Completed { .. }),
                "通知轮未被 CancelTask 打断，正常完成：{reason:?}"
            );
            assert_eq!(origin, &Some(InputOrigin::TaskNotice { task_id: task.id }));
            saw_stopped = true;
            break;
        }
    }
    assert!(saw_stopped, "通知轮正常发出 Stopped 事件");
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let after = kernel.tasks().show(&task.id).await.unwrap();
    assert_eq!(after.turns, 0, "通知轮收尾也不写 turn_started/turn_ended");
    assert!(after
        .log
        .iter()
        .all(|l| l.kind != crate::storage::LogKind::TurnEnded));
    assert!(!after.running);
    kernel.stop().await;
}

struct ShellNoteMemStore(std::sync::Mutex<Vec<(String, crate::types::Message)>>);

#[async_trait::async_trait]
impl crate::storage::MessageStore for ShellNoteMemStore {
    async fn append(&self, sid: &str, msgs: &[crate::types::Message]) -> crate::types::Result<()> {
        let mut v = self.0.lock().unwrap();
        for m in msgs {
            v.push((sid.to_string(), m.clone()));
        }
        Ok(())
    }
    async fn get(&self, sid: &str) -> crate::types::Result<Vec<crate::types::Message>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _)| s == sid)
            .map(|(_, m)| m.clone())
            .collect())
    }
    async fn get_inlined(&self, sid: &str) -> crate::types::Result<Vec<crate::types::Message>> {
        self.get(sid).await
    }
    async fn replace(&self, _: &str, _: &[crate::types::Message]) -> crate::types::Result<()> {
        Ok(())
    }
}

fn interrupted_texts(view: &[crate::types::SessionMessage]) -> Vec<String> {
    view.iter()
        .filter_map(|m| match m {
            crate::types::SessionMessage::Interrupted(u) => Some(
                u.content
                    .iter()
                    .filter_map(|b| b.as_text())
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect()
}

fn prior_shutdown_marker() -> crate::types::Message {
    let mut msg = crate::types::Message::user("[interrupted: daemon shutdown]");
    msg.metadata = Some(std::collections::HashMap::from([(
        crate::types::INTERRUPTED_META_KEY.to_string(),
        "true".to_string(),
    )]));
    msg
}

#[tokio::test]
async fn stopped_shell_notes_persist_per_session_as_interrupted_markers() {
    use crate::storage::MessageStore;

    let dir = tempfile::TempDir::new().unwrap();
    let log_path = |task_id: &str| dir.path().join(format!("{task_id}.log"));
    for id in ["sh_1", "sh_2", "sh_3"] {
        std::fs::write(log_path(id), "log body\n").unwrap();
    }
    let mk = |sid: &str, task_id: &str, cmd: &str| crate::agent::BackgroundShellTask {
        task_id: task_id.to_string(),
        session_id: crate::types::SessionId::from(sid.to_string()),
        pid: 4321,
        command: cmd.to_string(),
        output_path: log_path(task_id).to_string_lossy().to_string(),
        started_at: chrono::Utc::now(),
    };

    let store = ShellNoteMemStore(std::sync::Mutex::new(Vec::new()));
    // 停机现场：sess_a 文件里已有 agent 自己落盘的 [interrupted: daemon shutdown] 标记
    store
        .append("sess_a", &[prior_shutdown_marker()])
        .await
        .unwrap();
    let tasks = vec![
        mk("sess_a", "sh_3", "python3 long.py"),
        mk("sess_b", "sh_2", "sleep 30 && echo done"),
        mk("sess_a", "sh_1", "echo line1\necho line2"),
    ];
    super::persist_stopped_shell_notes(&store, tasks.clone(), Vec::new()).await;
    super::persist_stopped_shell_notes(&store, Vec::new(), Vec::new()).await;

    {
        let rows = store.0.lock().unwrap();
        assert_eq!(
            rows.len(),
            3,
            "prior marker kept + one note per affected session, empty input no-op"
        );
    }

    let sa_msgs = store.get("sess_a").await.unwrap();
    assert_eq!(
        sa_msgs.len(),
        2,
        "prior shutdown marker preserved alongside note"
    );
    assert_eq!(sa_msgs[0].text_content(), "[interrupted: daemon shutdown]");
    let text = sa_msgs[1].text_content();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "first-line label + one line per task: {text}"
    );
    assert_eq!(
        lines[0],
        "[interrupted: daemon shutdown (2 background shell(s))]"
    );
    assert_eq!(
        lines[1],
        format!(
            "task sh_1 (pid 4321, cmd \"echo line1 echo line2\") log={}",
            log_path("sh_1").display()
        )
    );
    assert_eq!(
        lines[2],
        format!(
            "task sh_3 (pid 4321, cmd \"python3 long.py\") log={}",
            log_path("sh_3").display()
        )
    );
    assert!(!text.contains("that were running at shutdown"), "{text}");
    assert!(!text.contains("check log for final output"), "{text}");

    // 完整消息列表（不切片）连续中断标记都映射为 Interrupted，顺序与文案对应
    let view = crate::types::SessionMessage::from_storage(sa_msgs.clone());
    assert_eq!(view.len(), 2, "got {view:?}");
    assert_eq!(
        interrupted_texts(&view),
        vec!["[interrupted: daemon shutdown]".to_string(), text.clone(),]
    );

    let sb_msgs = store.get("sess_b").await.unwrap();
    assert_eq!(sb_msgs.len(), 1);
    let sb_text = sb_msgs[0].text_content();
    assert!(
        sb_text.starts_with("[interrupted: daemon shutdown (1 background shell(s))]\n"),
        "{sb_text}"
    );
    assert!(
        sb_text.contains(&format!("log={}", log_path("sh_2").display())),
        "{sb_text}"
    );

    // 日志文件删除后重写说明：不再附带已不存在的 log= 路径
    for id in ["sh_1", "sh_2", "sh_3"] {
        std::fs::remove_file(log_path(id)).unwrap();
    }
    let store_no_logs = ShellNoteMemStore(std::sync::Mutex::new(Vec::new()));
    super::persist_stopped_shell_notes(&store_no_logs, tasks, Vec::new()).await;
    let rewritten = store_no_logs.get("sess_a").await.unwrap()[0].text_content();
    assert_eq!(
        rewritten,
        "[interrupted: daemon shutdown (2 background shell(s))]\n\
         task sh_1 (pid 4321, cmd \"echo line1 echo line2\")\n\
         task sh_3 (pid 4321, cmd \"python3 long.py\")"
    );
    assert!(!rewritten.contains("log="), "{rewritten}");
}

#[tokio::test]
async fn stopped_shell_notes_union_dedups_and_covers_live_only() {
    use crate::storage::MessageStore;

    let dir = tempfile::TempDir::new().unwrap();
    let mk = |sid: &str, task_id: &str, cmd: &str| {
        let path = dir.path().join(format!("{task_id}.log"));
        std::fs::write(&path, "x").unwrap();
        crate::agent::BackgroundShellTask {
            task_id: task_id.to_string(),
            session_id: crate::types::SessionId::from(sid.to_string()),
            pid: 100,
            command: cmd.to_string(),
            output_path: path.to_string_lossy().to_string(),
            started_at: chrono::Utc::now(),
        }
    };

    let snapshot = vec![
        mk("sess_a", "sh_2", "snapshot version of dup"),
        mk("sess_a", "sh_1", "early snapshot only"),
    ];
    let live = vec![
        mk("sess_a", "sh_2", "live list version of dup"),
        mk("sess_a", "sh_3", "killed in step 3 only"),
        mk("sess_c", "sh_4", "other session live only"),
    ];

    let store = ShellNoteMemStore(std::sync::Mutex::new(Vec::new()));
    super::persist_stopped_shell_notes(&store, snapshot, live).await;

    let sa = store.get("sess_a").await.unwrap();
    assert_eq!(sa.len(), 1);
    let sa_text = sa[0].text_content();
    let sa_lines: Vec<&str> = sa_text.lines().collect();
    assert_eq!(sa_lines.len(), 4, "{sa_text}");
    assert_eq!(
        sa_lines[0],
        "[interrupted: daemon shutdown (3 background shell(s))]"
    );
    assert_eq!(
        sa_text.matches("task sh_2 (").count(),
        1,
        "duplicate task_id across two lists must appear once: {sa_text}"
    );
    assert!(sa_lines[1].contains("task sh_1") && sa_lines[1].contains("early snapshot only"));
    assert!(sa_lines[2].contains("task sh_2") && sa_lines[2].contains("snapshot version of dup"));
    assert!(sa_lines[3].contains("task sh_3") && sa_lines[3].contains("killed in step 3 only"));
    for line in &sa_lines[1..] {
        assert!(
            line.contains(" log="),
            "log file exists so log= included: {line}"
        );
    }

    let sc = store.get("sess_c").await.unwrap();
    assert_eq!(sc.len(), 1);
    assert!(sc[0]
        .text_content()
        .starts_with("[interrupted: daemon shutdown (1 background shell(s))]\ntask sh_4"));
}

#[tokio::test]
async fn kernel_stop_keeps_shell_log_and_persists_note_to_jsonl() {
    use crate::storage::{JsonlMessageStore, MessageStore};

    struct LogCleanup(Vec<std::path::PathBuf>);
    impl Drop for LogCleanup {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    let addr = hanging_llm_server().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let (kernel, sid_a) =
        ho_kernel_and_session(&format!("http://{addr}"), tmp.path(), tmp.path()).await;
    let sid_b = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(tmp.path().to_path_buf()),
            auto_approve_level: Some(crate::permission::Level::Caution),
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    // 预置一条 agent 侧中断标记，验证与停机 shell note 连续共存且各自映射为 Interrupted。
    let store = kernel.message_store().await;
    store
        .append(&sid_a.0, &[prior_shutdown_marker()])
        .await
        .unwrap();

    let tracker = kernel.agent_shared.background_tasks.clone();
    assert!(!tracker.is_shutting_down());
    let tool = crate::tools::ShellTool::new().with_ctx(crate::tools::ShellToolCtx::new(
        Some(kernel.input_bus.clone()),
        tracker.clone(),
        tmp.path().to_path_buf(),
        None,
    ));

    for (sid, marker) in [(&sid_a, "alpha-marker"), (&sid_b, "beta-marker")] {
        let mut ctx = crate::tools::ToolExecCtx::new("call_bg_stop", tmp.path(), sid.0.clone());
        ctx.max_tool_output_length = 16_000;
        let out = crate::tools::Tool::exec(
            &tool,
            serde_json::json!({
                "command": format!("echo {marker}; sleep 30"),
                "background": true,
            }),
            ctx,
        )
        .await
        .unwrap();
        assert!(!out.is_error, "background shell launch failed: {out:?}");
    }

    let tasks_a = tracker.shell_tasks_for(&sid_a);
    let tasks_b = tracker.shell_tasks_for(&sid_b);
    assert_eq!(tasks_a.len(), 1);
    assert_eq!(tasks_b.len(), 1);
    let (task_a, log_a) = (
        tasks_a[0].task_id.clone(),
        std::path::PathBuf::from(&tasks_a[0].output_path),
    );
    let (task_b, log_b) = (
        tasks_b[0].task_id.clone(),
        std::path::PathBuf::from(&tasks_b[0].output_path),
    );
    let _cleanup = LogCleanup(vec![log_a.clone(), log_b.clone()]);

    // 条件轮询确认两个命令的输出已落日志，而非裸 sleep 固定等待
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    for (log, marker) in [(&log_a, "alpha-marker"), (&log_b, "beta-marker")] {
        loop {
            let content = tokio::fs::read_to_string(log).await.unwrap_or_default();
            if content.contains(marker) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "shell log {log:?} did not receive {marker} before deadline"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    kernel.stop().await;
    assert!(tracker.is_shutting_down());

    // 日志文件仍在且非空、含命令输出
    for (log, marker) in [(&log_a, "alpha-marker"), (&log_b, "beta-marker")] {
        assert!(log.exists(), "shutdown must not delete shell log {log:?}");
        let content = tokio::fs::read_to_string(log).await.unwrap();
        assert!(
            !content.is_empty() && content.contains(marker),
            "{log:?}: {content}"
        );
    }

    // 用全新 JsonlMessageStore 从磁盘读回，并逐行严格解析原始 jsonl 防粘行
    let disk_store = JsonlMessageStore::new(tmp.path().join("sessions"), tmp.path());
    for sid in [&sid_a, &sid_b] {
        let jsonl_path = disk_store.file_path(&sid.0);
        let raw = tokio::fs::read_to_string(&jsonl_path).await.unwrap();
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            serde_json::from_str::<crate::types::Message>(line)
                .unwrap_or_else(|e| panic!("invalid jsonl line in {jsonl_path:?}: {e}: {line}"));
        }
    }

    let a_view =
        crate::types::SessionMessage::from_storage(disk_store.get(&sid_a.0).await.unwrap());
    let a_interrupted = interrupted_texts(&a_view);
    assert_eq!(a_interrupted.len(), 2, "{a_view:?}");
    assert_eq!(a_interrupted[0], "[interrupted: daemon shutdown]");
    let note_a = &a_interrupted[1];
    assert!(
        note_a.starts_with(&format!(
            "[interrupted: daemon shutdown (1 background shell(s))]\ntask {task_a} (pid "
        )),
        "{note_a}"
    );
    assert!(
        !note_a.contains(&task_b),
        "sessions must not mix tasks: {note_a}"
    );
    assert!(
        !note_a.contains("that were running at shutdown"),
        "{note_a}"
    );
    assert!(!note_a.contains("check log for final output"), "{note_a}");
    let note_log_a = note_a
        .lines()
        .nth(1)
        .and_then(|l| l.split_once(" log=").map(|(_, p)| p))
        .expect("note line must carry log= path");
    assert_eq!(std::path::Path::new(note_log_a), log_a);
    assert!(std::path::Path::new(note_log_a).exists());

    let b_view =
        crate::types::SessionMessage::from_storage(disk_store.get(&sid_b.0).await.unwrap());
    let b_interrupted = interrupted_texts(&b_view);
    assert_eq!(b_interrupted.len(), 1, "{b_view:?}");
    let note_b = &b_interrupted[0];
    assert!(
        note_b.contains(&format!("task {task_b} (pid ")) && !note_b.contains(&task_a),
        "{note_b}"
    );
    let note_log_b = note_b
        .lines()
        .nth(1)
        .and_then(|l| l.split_once(" log=").map(|(_, p)| p))
        .expect("note line must carry log= path");
    assert_eq!(std::path::Path::new(note_log_b), log_b);
    assert!(std::path::Path::new(note_log_b).exists());
}

// ── sync subagent user-steer handoff: public entry flags + kernel E2E ─────

async fn ho_kernel_and_session(
    endpoint: &str,
    data_dir: &std::path::Path,
    working_dir: &std::path::Path,
) -> (
    std::sync::Arc<crate::kernel::Kernel>,
    crate::types::SessionId,
) {
    use crate::permission::Level;
    use crate::provider::ModelConfig;

    let mut config = crate::config::Config {
        data_dir: data_dir.to_path_buf(),
        models: vec![ModelConfig {
            name: "stub".into(),
            model_id: "stub".into(),
            endpoint: endpoint.to_string(),
            api_key: "stub".into(),
            context_window: 128_000,
            ..ModelConfig::default()
        }],
        ..Default::default()
    };
    config.agent.default_model = "stub".into();
    config.agent.max_iterations = 20;
    config.finalize();

    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    kernel.start();
    let sid = kernel
        .create_session(crate::kernel::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: Some(working_dir.to_path_buf()),
            auto_approve_level: Some(Level::Caution),
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();
    (kernel, sid)
}

#[tokio::test]
async fn steer_mailbox_item_promote_sets_user_initiated() {
    // 挂起模型占住会话，使 queue 稳定留在 mailbox（send_steer 入口标记由 E2E 覆盖）。
    let addr = hanging_llm_server().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let (kernel, sid) =
        ho_kernel_and_session(&format!("http://{addr}"), tmp.path(), tmp.path()).await;

    kernel
        .send_message(
            &sid,
            vec![ContentBlock::Text {
                text: "blocker".into(),
            }],
        )
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while kernel
        .get_session(&sid)
        .await
        .map(|s| s.phase)
        .ok()
        .as_deref()
        != Some("streaming")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "agent did not enter streaming"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    kernel
        .send_message(
            &sid,
            vec![ContentBlock::Text {
                text: "queued".into(),
            }],
        )
        .await
        .unwrap();
    let item_id = loop {
        let snap = kernel.mailbox_snapshot(&sid).await;
        if let Some(item) = snap.queue.first() {
            break item.id.clone();
        }
        assert!(std::time::Instant::now() < deadline, "queued item missing");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    assert!(kernel.steer_mailbox_item(&sid, item_id.as_str()).await);
    let mb = kernel.conductor.mailbox(&sid).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !mb.has_user_steer(None).await {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("promoted item visible as user steer in mailbox");

    kernel.cancel(&sid);
    kernel.stop().await;
}

struct HoMockState {
    bodies: std::sync::Mutex<Vec<String>>,
    child_entered: std::sync::atomic::AtomicUsize,
    child_finished: std::sync::atomic::AtomicUsize,
    parent_steer_calls: std::sync::atomic::AtomicUsize,
    parent_tool_only_calls: std::sync::atomic::AtomicUsize,
    parent_followup_calls: std::sync::atomic::AtomicUsize,
    child_release: tokio::sync::Notify,
}

fn ho_json_msg_text(v: &serde_json::Value) -> String {
    match &v["content"] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn ho_sse_text(text: &str) -> String {
    let c1 = serde_json::json!({
        "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "stub",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let c2 = serde_json::json!({
        "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "stub",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn ho_sse_sync_agent_call() -> String {
    let args = serde_json::json!({
        "description": "handoff-child",
        "prompt": "CHILD_TASK_PROMPT",
        "wait_for_completion": true,
    })
    .to_string();
    let c1 = serde_json::json!({
        "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "stub",
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
            "index": 0, "id": "call_agent_sync_1", "type": "function",
            "function": {"name": "agent", "arguments": args}
        }]}, "finish_reason": null}]
    });
    let c2 = serde_json::json!({
        "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "stub",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

async fn ho_llm_server() -> (std::net::SocketAddr, std::sync::Arc<HoMockState>) {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let state = std::sync::Arc::new(HoMockState {
        bodies: std::sync::Mutex::new(Vec::new()),
        child_entered: std::sync::atomic::AtomicUsize::new(0),
        child_finished: std::sync::atomic::AtomicUsize::new(0),
        parent_steer_calls: std::sync::atomic::AtomicUsize::new(0),
        parent_tool_only_calls: std::sync::atomic::AtomicUsize::new(0),
        parent_followup_calls: std::sync::atomic::AtomicUsize::new(0),
        child_release: tokio::sync::Notify::new(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn({
        let state = std::sync::Arc::clone(&state);
        async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let state = std::sync::Arc::clone(&state);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) =
                            buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                        {
                            break pos;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() - header_end < content_length {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let request_body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                    state.bodies.lock().unwrap().push(request_body.clone());
                    let body: serde_json::Value =
                        serde_json::from_str(&request_body).unwrap_or_default();
                    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                    let last = msgs.last().cloned().unwrap_or_default();
                    let role = last["role"].as_str().unwrap_or("");
                    let last_text = ho_json_msg_text(&last);
                    let is_child_initial = role == "user"
                        && last_text.contains("CHILD_TASK_PROMPT")
                        && !msgs.iter().any(|m| m["role"] == "assistant");

                    let sse = if role == "user"
                        && last_text.contains("CHILD_FINAL_ANSWER")
                        && last_text.contains("[From Agent:")
                    {
                        state.parent_followup_calls.fetch_add(1, Ordering::SeqCst);
                        ho_sse_text("PARENT_FOLLOWUP_DONE")
                    } else if role == "user" && last_text.contains("URGENT_USER_STEER") {
                        state.parent_steer_calls.fetch_add(1, Ordering::SeqCst);
                        ho_sse_text("PARENT_URGENT_REPLY")
                    } else if role == "tool" {
                        state.parent_tool_only_calls.fetch_add(1, Ordering::SeqCst);
                        ho_sse_text("PARENT_TOOL_ONLY_REPLY")
                    } else if is_child_initial {
                        state.child_entered.fetch_add(1, Ordering::SeqCst);
                        state.child_release.notified().await;
                        state.child_finished.fetch_add(1, Ordering::SeqCst);
                        ho_sse_text("CHILD_FINAL_ANSWER")
                    } else {
                        ho_sse_sync_agent_call()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{sse}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        }
    });
    (addr, state)
}

/// 全链路：真实 conductor + 真实子代理会话 + 桩模型。sync 子代理等待时用户
/// `send_steer` 到达 → 子代理转后台、父轮直接带 steer 调模型回复用户（子代理
/// 仍在跑）→ 子代理放行完成后结果恰好一次以 steer 回父会话触发跟进轮。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_subagent_user_steer_handoff_end_to_end() {
    use crate::agent::AgentInput;
    use std::sync::atomic::Ordering;

    let (addr, state) = ho_llm_server().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let (kernel, sid) =
        ho_kernel_and_session(&format!("http://{addr}"), tmp.path(), tmp.path()).await;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    kernel
        .send_message(
            &sid,
            vec![ContentBlock::Text {
                text: "PARENT_START_PROMPT".into(),
            }],
        )
        .await
        .unwrap();

    // 子代理模型请求已进入并挂起，父 agent 阻塞在 sync 工具上。
    while state.child_entered.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "child request not in flight"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        state.bodies.lock().unwrap().len(),
        2,
        "parent + child requests"
    );

    // 非用户触发的内部 steer 不触发转后台（父模型仍停在首次工具调用，未发第 2 轮请求）。
    kernel
        .input_bus
        .publish(
            sid.clone(),
            AgentInput::steer(vec![ContentBlock::Text {
                text: "INTERNAL_NOTE".into(),
            }]),
        )
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(state.parent_steer_calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.parent_tool_only_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        state.bodies.lock().unwrap().len(),
        2,
        "internal steer alone must not release sync wait"
    );

    // 用户 `send_steer` 到达：不等子代理完成，父会话直接把 steer 带进下一轮模型调用。
    kernel
        .send_steer(
            &sid,
            vec![ContentBlock::Text {
                text: "URGENT_USER_STEER".into(),
            }],
        )
        .await;
    while state.parent_steer_calls.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "parent did not call model after user steer handoff"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        state.child_finished.load(Ordering::SeqCst),
        0,
        "child still running in background"
    );
    assert_eq!(
        state.parent_tool_only_calls.load(Ordering::SeqCst),
        0,
        "steer must join the immediate next model call"
    );

    let handoff_body = state
        .bodies
        .lock()
        .unwrap()
        .iter()
        .find(|b| b.contains("URGENT_USER_STEER"))
        .cloned()
        .expect("recorded request body with user steer");
    assert!(
        handoff_body.contains("moved to background on a user steer"),
        "{handoff_body}"
    );
    assert!(
        kernel
            .agent_shared
            .background_tasks
            .count(&sid, crate::agent::BackgroundTaskKind::Subagent)
            >= 1,
        "handed-off subagent counted as background task"
    );

    // 放行子代理：子代理完成后结果以 steer 唤醒父会话跟进，且恰好投递一次。
    state.child_release.notify_waiters();
    state.child_release.notify_one();
    while state.parent_followup_calls.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "child completion did not trigger parent follow-up"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // 等父跟进轮文本落盘并给潜在重复投递留出窗口。
    let has_text = |m: &crate::types::Message, needle: &str| {
        m.content
            .iter()
            .filter_map(|b| b.as_text())
            .any(|t| t.contains(needle))
    };
    let storage = crate::storage::StorageSet::open(tmp.path().to_path_buf())
        .await
        .unwrap();
    let store = storage.message_store();
    loop {
        let msgs = store.get(sid.as_str()).await.unwrap();
        let has_followup = msgs.iter().any(|m| {
            m.role == crate::types::Role::Assistant && has_text(m, "PARENT_FOLLOWUP_DONE")
        });
        if has_followup {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "parent follow-up reply not persisted"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let msgs = store.get(sid.as_str()).await.unwrap();
    let user_answers = msgs
        .iter()
        .filter(|m| m.role == crate::types::Role::User && has_text(m, "CHILD_FINAL_ANSWER"))
        .count();
    assert_eq!(
        user_answers, 1,
        "child answer delivered exactly once as steer"
    );
    assert_eq!(state.parent_tool_only_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        kernel
            .agent_shared
            .background_tasks
            .count(&sid, crate::agent::BackgroundTaskKind::Subagent),
        0,
        "background tracker cleaned up after delivery"
    );

    kernel.stop().await;
}

/// 转后台后用户对父会话 `/stop`（`Kernel::cancel`）：continuation 退出但保留
/// claim；子代理已在 turn_end hook（WindingDown）中，放行后发 Stopped(Completed)，
/// conductor 消费 claim 并跳过无主转运，不回信 steer、不重唤醒父会话跑模型轮。
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_subagent_handoff_parent_stop_no_rewake() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::Ordering;

    let tmp = tempfile::TempDir::new().unwrap();
    // hook 脚本放 data_dir/hooks，工作目录独立子目录避免互相污染。
    let work_dir = tmp.path().join("work");
    let hooks_dir = tmp.path().join("hooks").join("turn_end");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();
    let started_file = tmp.path().join("child_hook_started");
    let release_file = tmp.path().join("child_hook_release");
    let script = format!(
        "#!/bin/sh\ncase \"$YOMI_SESSION_ID\" in\n  sub_*)\n    touch '{}'\n    while [ ! -f '{}' ]; do sleep 0.02; done\n    ;;\nesac\nexit 0\n",
        started_file.display(),
        release_file.display()
    );
    let script_path = hooks_dir.join("10-block-child");
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (addr, state) = ho_llm_server().await;
    let (kernel, sid) =
        ho_kernel_and_session(&format!("http://{addr}"), tmp.path(), &work_dir).await;

    kernel
        .send_message(
            &sid,
            vec![ContentBlock::Text {
                text: "PARENT_START_PROMPT".into(),
            }],
        )
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while state.child_entered.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "child request in flight"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    kernel
        .send_steer(
            &sid,
            vec![ContentBlock::Text {
                text: "URGENT_USER_STEER".into(),
            }],
        )
        .await;
    while state.parent_steer_calls.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "parent called model after handoff"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let child_sid = {
        let mut iter = kernel.agent_shared.subagent_claims.iter();
        let child = iter.next().expect("one claimed child").key().clone();
        assert!(iter.next().is_none());
        child
    };

    // 放行子代理模型响应：子代理记 Completed 进 WindingDown，卡在 turn_end hook（未发 Stopped）。
    state.child_release.notify_waiters();
    state.child_release.notify_one();
    while !started_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "child reached turn_end hook before Stopped"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let bodies_before_stop = state.bodies.lock().unwrap().len();

    // `/stop`：取消父轮令牌并清空父 mailbox；continuation 退出后必须仍保留 claim。
    kernel.cancel(&sid);
    while kernel
        .agent_shared
        .background_tasks
        .count(&sid, crate::agent::BackgroundTaskKind::Subagent)
        != 0
    {
        assert!(
            std::time::Instant::now() < deadline,
            "continuation exited on parent cancel"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        kernel.agent_shared.subagent_claims.contains(&child_sid),
        "parent stop must leave claim for conductor"
    );

    // 放行子代理 turn_end hook：子代理发 Stopped(Completed)，conductor 消费 claim 即跳过转运。
    std::fs::write(&release_file, b"go").unwrap();
    while kernel.agent_shared.subagent_claims.contains(&child_sid) {
        assert!(
            std::time::Instant::now() < deadline,
            "conductor consumed claim on child Stopped"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    assert_eq!(state.parent_followup_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        state.bodies.lock().unwrap().len(),
        bodies_before_stop,
        "no model call from parent or child after /stop"
    );
    let snap = kernel.mailbox_snapshot(&sid).await;
    assert!(
        snap.steer.is_empty() && snap.queue.is_empty(),
        "no reply steer left in parent mailbox"
    );

    kernel.stop().await;
}

/// `set_permission_level` 级联下推：子代理会话持有自己的级别记录（spawn 时
/// 按自己的 session 记录新建 PermissionState，不与父会话共享），父级改动
/// 必须同步到所有 `sub_*` 子会话；`sub_` 前缀不符的子记录不受影响。
#[tokio::test]
async fn set_permission_level_cascades_to_subagent_sessions() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    config.finalize();
    let kernel = crate::build_kernel(&config, false, None).await.unwrap();
    let sid = kernel
        .create_session(super::CreateSessionInput {
            origin: crate::storage::SessionOrigin::User,
            project_id: None,
            working_dir: None,
            auto_approve_level: None,
            tool_blocklist: Vec::new(),
            model_key: None,
            context_window: None,
        })
        .await
        .unwrap();

    let store = kernel.session_store().await;
    let sub = crate::types::SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(sid.clone()),
            auto_approve_level: Some("caution".into()),
            ..NewSession::new(sub.clone())
        })
        .await
        .unwrap();
    // 同 parent 但非 sub_ 前缀（如未来的派生形态）：不在级联范围。
    let non_sub = crate::types::SessionId::new();
    store
        .create(NewSession {
            parent_id: Some(sid.clone()),
            ..NewSession::new(non_sub.clone())
        })
        .await
        .unwrap();

    kernel
        .set_permission_level(&sid, crate::permission::Level::Dangerous)
        .await
        .unwrap();

    assert_eq!(
        store
            .get(&sub)
            .await
            .unwrap()
            .unwrap()
            .auto_approve_level
            .as_deref(),
        Some("dangerous")
    );
    assert_eq!(
        store
            .get(&non_sub)
            .await
            .unwrap()
            .unwrap()
            .auto_approve_level,
        None,
        "非 sub_ 前缀的子记录不应被级联"
    );
    assert_eq!(
        store
            .get(&sid)
            .await
            .unwrap()
            .unwrap()
            .auto_approve_level
            .as_deref(),
        Some("dangerous")
    );

    kernel.stop().await;
}
