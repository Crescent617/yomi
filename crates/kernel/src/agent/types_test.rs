use super::*;

use crate::storage::migrations::run_migrations;
use crate::storage::session::{sqlite::SqliteSessionStore, NewSession, SessionStore};
use crate::types::SessionId;
use std::collections::BTreeMap;
use std::sync::Arc;

async fn test_session_store() -> Arc<dyn SessionStore> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    Arc::new(SqliteSessionStore::new(pool))
}

fn shared_with(
    models: BTreeMap<String, ModelConfig>,
    default_model: &str,
    session_store: Option<Arc<dyn SessionStore>>,
) -> AgentShared {
    AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), default_model),
        None,
        None,
        None,
        session_store,
        None,
        None,
        None,
        Vec::new(),
        None,
        std::path::PathBuf::from("."),
    )
}

fn model(name: &str) -> ModelConfig {
    ModelConfig {
        name: name.to_string(),
        model_id: format!("{name}-id"),
        ..ModelConfig::default()
    }
}

#[tokio::test]
async fn test_resolve_model_uses_session_model_key() {
    let store = test_session_store().await;
    let sid = SessionId::new();
    store
        .create(NewSession {
            model_key: Some("alt".into()),
            ..NewSession::new(sid.clone())
        })
        .await
        .unwrap();

    let mut models = BTreeMap::new();
    models.insert("default".to_string(), model("default"));
    models.insert("alt".to_string(), model("alt"));
    let shared = shared_with(models, "default", Some(store));

    let (_, cfg) = shared.resolve_model(&sid).await.unwrap();
    assert_eq!(cfg.name, "alt");
}

#[tokio::test]
async fn test_resolve_model_applies_context_window_override() {
    let store = test_session_store().await;
    let sid = SessionId::new();
    store
        .create(NewSession {
            settings: Some(crate::storage::SessionOverrides {
                context_window: Some(400_000),
            }),
            ..NewSession::new(sid.clone())
        })
        .await
        .unwrap();

    let mut models = BTreeMap::new();
    models.insert("default".to_string(), model("default"));
    let shared = shared_with(models, "default", Some(store.clone()));

    let (_, cfg) = shared.resolve_model(&sid).await.unwrap();
    assert_eq!(
        cfg.context_window, 400_000,
        "session override wins over the model's configured window"
    );

    // 清除后回落模型配置。
    store.remove_setting(&sid, "context_window").await.unwrap();
    let (_, cfg) = shared.resolve_model(&sid).await.unwrap();
    assert_eq!(cfg.context_window, ModelConfig::default().context_window);
}

#[tokio::test]
async fn test_resolve_model_falls_back_on_stale_key() {
    let store = test_session_store().await;
    let sid = SessionId::new();
    // model_key points to a model that no longer exists in the registry
    store
        .create(NewSession {
            model_key: Some("removed-model".into()),
            ..NewSession::new(sid.clone())
        })
        .await
        .unwrap();

    let mut models = BTreeMap::new();
    models.insert("default".to_string(), model("default"));
    let shared = shared_with(models, "default", Some(store));

    let (_, cfg) = shared
        .resolve_model(&sid)
        .await
        .expect("stale model_key must fall back to default_model");
    assert_eq!(cfg.name, "default");
}

#[tokio::test]
async fn test_resolve_model_errors_when_default_missing() {
    let shared = shared_with(BTreeMap::new(), "default", None);
    let sid = SessionId::new();
    assert!(shared.resolve_model(&sid).await.is_err());
}

#[tokio::test]
async fn test_resolve_model_without_session_store_uses_default() {
    let mut models = BTreeMap::new();
    models.insert("default".to_string(), model("default"));
    let shared = shared_with(models, "default", None);
    let sid = SessionId::new();
    let (_, cfg) = shared.resolve_model(&sid).await.unwrap();
    assert_eq!(cfg.name, "default");
}

#[test]
fn rendered_system_prompt_substitutes_default_name() {
    let cfg = AgentConfig::default();
    let sp = cfg.rendered_system_prompt();
    assert!(sp.starts_with("You are Yomi,"));
    assert!(!sp.contains(NAME_PLACEHOLDER));
}

#[test]
fn rendered_system_prompt_uses_configured_name() {
    let cfg = AgentConfig {
        name: "Claw".to_string(),
        ..AgentConfig::default()
    };
    assert!(cfg.rendered_system_prompt().starts_with("You are Claw,"));
}

#[test]
fn rendered_system_prompt_leaves_prompt_without_placeholder_untouched() {
    let cfg = AgentConfig {
        name: "Claw".to_string(),
        system_prompt: "You are a bespoke assistant.".to_string(),
        ..AgentConfig::default()
    };
    assert_eq!(cfg.rendered_system_prompt(), "You are a bespoke assistant.");
}

#[test]
fn rendered_system_prompt_substitutes_every_placeholder_occurrence() {
    let cfg = AgentConfig {
        name: "Claw".to_string(),
        system_prompt: "You are {{name}}. Obey {{name}}'s user.".to_string(),
        ..AgentConfig::default()
    };
    assert_eq!(
        cfg.rendered_system_prompt(),
        "You are Claw. Obey Claw's user."
    );
}

#[test]
fn with_skill_scan_depth_rebuilds_shared_skill_loader() {
    let shared = shared_with(BTreeMap::new(), "default", None);
    assert_eq!(shared.skill_loader.max_depth(), 1);

    let shared = shared.with_skill_scan_depth(2);
    assert_eq!(shared.skill_loader.max_depth(), 2);
}

/// 活状态镜像机制钉（2026-09-21 R2 评审 Major）：watch 接收端与
/// 事件循环解耦——transition 同步可达，不经过任何中间同步者。
#[tokio::test]
async fn state_watch_reflects_transitions_synchronously() {
    let ctx = AgentExecutionContext::new(AgentState::Idle, None);
    let rx = ctx.subscribe();
    ctx.transition_to(AgentState::Streaming);
    assert_eq!(*rx.borrow(), AgentState::Streaming);
    ctx.transition_to(AgentState::WindingDown);
    assert_eq!(*rx.borrow(), AgentState::WindingDown);
    // 克隆出的第二个接收端同样实时（conductor 持一份、事件循环不需
    // 再同步镜像）。
    let rx2 = ctx.subscribe();
    ctx.transition_to(AgentState::Idle);
    assert_eq!(*rx2.borrow(), AgentState::Idle);
}

/// 运行期配置快照接管模型表 / 默认模型 / 审批级别：reload 换快照后，
/// 这些读取立刻反映新值，不必重启。
#[test]
fn shared_reads_models_default_and_approve_level_from_the_store() {
    let mut models = BTreeMap::new();
    models.insert("default".to_string(), model("default"));
    let shared = shared_with(models, "default", None);
    assert_eq!(shared.default_model_name(), "default");
    assert!(!shared.models_map().contains_key("alt"));

    // 模拟一次 reload：同一份 store 换上新快照。
    let mut next_models = BTreeMap::new();
    next_models.insert("default".to_string(), model("default"));
    next_models.insert("alt".to_string(), model("alt"));
    let mut config = crate::config::Config::default();
    config.models = next_models.values().cloned().collect();
    config.agent.default_model = "alt".to_string();
    config.auto_approve = crate::permission::Level::Dangerous;
    let snapshot = futures::executor::block_on(crate::config::derive(&config));

    shared.config.commit(snapshot);
    assert!(shared.models_map().contains_key("alt"));
    assert_eq!(shared.default_model_name(), "alt");
    assert_eq!(
        shared.auto_approve_level(),
        crate::permission::Level::Dangerous
    );
}

/// `agent.compactor` 是值类字段：每次 spawn 由 `with_per_session` 对齐到调用方
/// 手里那份快照（同一次 run 的 prompt 与参数必须来自同一份配置）。
#[test]
fn with_per_session_refreshes_compactor_from_the_snapshot() {
    let mut models = BTreeMap::new();
    models.insert("default".to_string(), model("default"));
    let shared = AgentShared::with_data_dir(
        crate::config::test_store(Arc::new(models), "default"),
        None,
        None,
        Some(crate::compactor::Compactor::default()),
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        std::path::PathBuf::from("."),
    );
    let before = shared
        .with_per_session(&shared.snapshot(), None, None)
        .compactor
        .expect("compactor is installed")
        .threshold_ratio;

    // 模拟一次 reload：阈值调低。
    let mut config = crate::config::Config::default();
    config.models = vec![model("default")];
    config.agent.compactor.threshold_ratio = 0.5;
    shared
        .config
        .commit(futures::executor::block_on(crate::config::derive(&config)));

    let after = shared
        .with_per_session(&shared.snapshot(), None, None)
        .compactor
        .expect("compactor is installed")
        .threshold_ratio;
    assert_eq!(after, 0.5);
    assert_ne!(before, after);
}

/// 不装压缩器的 shared（测试与无压缩器路径）不会被 `with_per_session`
/// 凭空装一个：`None` 的语义要保持。
#[test]
fn with_per_session_keeps_a_missing_compactor_missing() {
    let mut models = BTreeMap::new();
    models.insert("default".to_string(), model("default"));
    let shared = shared_with(models, "default", None);
    assert!(shared.compactor.is_none());
    assert!(shared
        .with_per_session(&shared.snapshot(), None, None)
        .compactor
        .is_none());
}
