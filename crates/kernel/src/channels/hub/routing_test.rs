use crate::channels::hub::tests::MockAdapter;
use crate::channels::hub::{ChannelHub, ChannelInstance};
use crate::channels::store::SqliteChannelStore;
use crate::channels::{
    ChannelConfig, ChannelStore, PlatformAdapter, PlatformConfig, ResolveChannelSessionRequest,
};
use crate::storage::migrations::run_migrations;
use sqlx::sqlite::SqlitePoolOptions;
use std::sync::Arc;

async fn setup(
    reply_in_thread: bool,
) -> (
    tempfile::TempDir,
    Arc<ChannelHub>,
    Arc<crate::kernel::Kernel>,
    Arc<MockAdapter>,
) {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let store: Arc<dyn ChannelStore> = Arc::new(SqliteChannelStore::new(pool));
    let hub = Arc::new(ChannelHub::new(store));
    let config = ChannelConfig {
        name: "mock".to_string(),
        enabled: true,
        platform: PlatformConfig::Feishu {
            app_id: "app".to_string(),
            app_secret: "secret".to_string(),
        },
        reply_in_thread,
        ..Default::default()
    };
    let mock = Arc::new(MockAdapter::new("mock"));
    let adapter: Arc<dyn PlatformAdapter> = mock.clone();
    hub.instances.insert(
        "mock".to_string(),
        ChannelInstance::test_instance(config, adapter),
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let mut kconfig = crate::config::Config {
        data_dir: tmp.path().to_path_buf(),
        ..crate::config::Config::default()
    };
    kconfig.finalize();
    let kernel = crate::build_kernel(&kconfig, false, None).await.unwrap();
    (tmp, hub, kernel, mock)
}

fn req(create: bool) -> ResolveChannelSessionRequest {
    ResolveChannelSessionRequest {
        channel: "mock".to_string(),
        chat_id: Some("oc_group".to_string()),
        thread_id: None,
        root_id: None,
        message_id: Some("om_1".to_string()),
        is_group: true,
        mapping_key: None,
        create,
    }
}

#[tokio::test]
async fn lookup_miss_has_no_side_effects() {
    let (_tmp, hub, kernel, _mock) = setup(true).await;
    let out = hub
        .resolve_channel_session(&kernel, req(false))
        .await
        .unwrap();
    assert_eq!(out.session_id, None);
    assert_eq!(out.mapping_key, "om_1");
    assert!(!out.created);
    assert_eq!(
        hub.store().find_mapping("mock", "om_1").await.unwrap(),
        None
    );
    kernel.stop().await;
}

#[tokio::test]
async fn group_rit_keys_top_level_by_message_and_thread_by_root() {
    let (_tmp, hub, kernel, mock) = setup(true).await;

    let created = hub
        .resolve_channel_session(&kernel, req(true))
        .await
        .unwrap();
    assert!(created.created);
    let sid = created.session_id.clone().expect("session created");

    // Same top-level message reuses the session (`created = !reused`).
    let again = hub
        .resolve_channel_session(&kernel, req(true))
        .await
        .unwrap();
    assert!(!again.created);
    assert_eq!(again.session_id, Some(sid.clone()));

    // A reply inside the thread keys by `root_id`, resolving to the same session.
    let in_thread = ResolveChannelSessionRequest {
        thread_id: Some("omt_1".to_string()),
        root_id: Some("om_1".to_string()),
        message_id: Some("om_2".to_string()),
        create: false,
        ..req(false)
    };
    let resolved = hub
        .resolve_channel_session(&kernel, in_thread)
        .await
        .unwrap();
    assert_eq!(resolved.mapping_key, "om_1");
    assert_eq!(resolved.session_id, Some(sid.clone()));

    // Without `root_id`, the adapter's `thread_root_id` lookup normalizes
    // to the same root mapping.
    mock.thread_roots
        .lock()
        .await
        .insert("omt_1".to_string(), "om_1".to_string());
    let no_root = ResolveChannelSessionRequest {
        thread_id: Some("omt_1".to_string()),
        message_id: Some("om_3".to_string()),
        create: false,
        ..req(false)
    };
    let resolved = hub.resolve_channel_session(&kernel, no_root).await.unwrap();
    assert_eq!(resolved.mapping_key, "om_1");
    assert_eq!(resolved.session_id, Some(sid));
    kernel.stop().await;
}

#[tokio::test]
async fn private_chat_does_not_thread_unless_overridden() {
    let (_tmp, hub, kernel, _mock) = setup(true).await;
    let dm = ResolveChannelSessionRequest {
        chat_id: Some("oc_dm".to_string()),
        is_group: false,
        create: true,
        ..req(true)
    };
    let out = hub
        .resolve_channel_session(&kernel, dm.clone())
        .await
        .unwrap();
    assert_eq!(
        out.mapping_key, "oc_dm",
        "DMs default reply_in_thread off even when channel rit is on"
    );

    // Per-chat `/threads on` override opts the DM into message-keyed sessions.
    hub.store()
        .set_rit_override("mock", "oc_dm_2", true)
        .await
        .unwrap();
    let dm2 = ResolveChannelSessionRequest {
        chat_id: Some("oc_dm_2".to_string()),
        is_group: false,
        create: true,
        ..req(true)
    };
    let out2 = hub.resolve_channel_session(&kernel, dm2).await.unwrap();
    assert_eq!(out2.mapping_key, "om_1");
    kernel.stop().await;
}

#[tokio::test]
async fn create_requires_chat_id_and_mapping_key_override_wins() {
    let (_tmp, hub, kernel, _mock) = setup(false).await;

    let no_chat = ResolveChannelSessionRequest {
        chat_id: None,
        create: true,
        ..req(true)
    };
    let err = hub
        .resolve_channel_session(&kernel, no_chat)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("chat_id"), "{err}");

    let explicit = ResolveChannelSessionRequest {
        chat_id: None,
        mapping_key: Some("om_explicit".to_string()),
        create: false,
        ..req(false)
    };
    let out = hub
        .resolve_channel_session(&kernel, explicit)
        .await
        .unwrap();
    assert_eq!(out.mapping_key, "om_explicit");
    assert_eq!(out.session_id, None);
    kernel.stop().await;
}

#[tokio::test]
async fn create_uses_inbound_reply_anchor_rules() {
    // 1. Plain chat (rit off): no reply anchor even when message_id is given.
    let (_tmp, hub, kernel, _mock) = setup(false).await;
    let out = hub
        .resolve_channel_session(&kernel, req(true))
        .await
        .unwrap();
    let routing = hub
        .store()
        .find_routing_by_session(out.session_id.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(routing.reply_msg_id, None);
    kernel.stop().await;

    // 2. Rit channel: top-level group message anchors on its message_id,
    //    while a DM (is_group = false) stays unanchored.
    let (_tmp, hub, kernel, _mock) = setup(true).await;
    let group = hub
        .resolve_channel_session(&kernel, req(true))
        .await
        .unwrap();
    let routing = hub
        .store()
        .find_routing_by_session(group.session_id.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(routing.reply_msg_id.as_deref(), Some("om_1"));

    let dm = hub
        .resolve_channel_session(
            &kernel,
            ResolveChannelSessionRequest {
                chat_id: Some("oc_dm".to_string()),
                is_group: false,
                message_id: Some("om_dm".to_string()),
                ..req(true)
            },
        )
        .await
        .unwrap();
    let routing = hub
        .store()
        .find_routing_by_session(dm.session_id.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(routing.reply_msg_id, None);
    kernel.stop().await;
}
