use super::*;
use crate::channels::store::SqliteChannelStore;
use crate::channels::{ChannelEvent, ChannelStore, ChannelWireEvent};
use crate::storage::migrations::run_migrations;
use sqlx::sqlite::SqlitePoolOptions;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

async fn test_hub() -> Arc<ChannelHub> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    let store: Arc<dyn ChannelStore> = Arc::new(SqliteChannelStore::new(pool));
    Arc::new(ChannelHub::new(store))
}

fn wire_ev(channel: &str, event: ChannelEvent) -> ChannelWireEvent {
    ChannelWireEvent {
        channel: channel.to_string(),
        platform: "feishu".to_string(),
        event,
    }
}

fn raw_ev() -> ChannelEvent {
    ChannelEvent::Raw {
        event_type: "im.message.reaction.deleted_v1".to_string(),
        payload: serde_json::json!({"event": {"message_id": "om_1"}}),
    }
}

#[test]
fn filter_channels_and_raw_fallback() {
    let parsed = wire_ev(
        "ch_a",
        ChannelEvent::BotAddedToChat {
            chat_id: "oc_1".to_string(),
        },
    );
    let raw = wire_ev("ch_a", raw_ev());
    assert!(raw.matches(None, true));
    assert!(!raw.matches(None, false));
    assert!(parsed.matches(Some("ch_a"), false));
    assert!(!parsed.matches(Some("ch_b"), true));
}

#[tokio::test]
async fn spawn_filters_and_releases_raw_count_on_abort() {
    let hub = test_hub().await;
    let raw_count = hub.raw_event_subscribers();
    let (tx, mut rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();

    let handle = spawn(&hub, tx, cancel, Some("ch_a".to_string()), true);
    assert_eq!(raw_count.load(Ordering::Relaxed), 1);

    // Publish a raw event (must reach raw subscriber), a parsed event on
    // another channel (filtered out), then a parsed one on ch_a.
    let _ = hub.event_tx.send(wire_ev("ch_a", raw_ev()));
    let _ = hub.event_tx.send(wire_ev("ch_b", raw_ev()));
    let _ = hub.event_tx.send(wire_ev(
        "ch_a",
        ChannelEvent::BotAddedToChat {
            chat_id: "oc_1".to_string(),
        },
    ));

    let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .expect("raw event");
    assert!(matches!(
        first,
        WireMsg::ChannelEvent(ChannelWireEvent {
            event: ChannelEvent::Raw { .. },
            ..
        })
    ));
    let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .expect("parsed event");
    assert!(matches!(
        second,
        WireMsg::ChannelEvent(ChannelWireEvent {
            event: ChannelEvent::BotAddedToChat { .. },
            ..
        })
    ));

    handle.abort();
    let _ = handle.await;
    assert_eq!(raw_count.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn oversized_frame_is_dropped_without_killing_subscription() {
    let (tx, mut rx) = mpsc::channel(4);
    let huge = WireMsg::ChannelEvent(wire_ev(
        "ch_a",
        ChannelEvent::Raw {
            event_type: "huge".to_string(),
            payload: serde_json::json!({"blob": "x".repeat(MAX_EVENT_BYTES + 1)}),
        },
    ));
    assert!(try_send(&tx, huge));
    assert!(rx.try_recv().is_err(), "oversized frame must be dropped");

    let small = WireMsg::ChannelEvent(wire_ev(
        "ch_a",
        ChannelEvent::BotAddedToChat {
            chat_id: "oc_1".to_string(),
        },
    ));
    assert!(try_send(&tx, small));
    assert!(rx.try_recv().is_ok(), "subscription survives oversize drop");

    drop(rx);
    assert!(!try_send(
        &tx,
        WireMsg::ChannelEvent(wire_ev(
            "ch_a",
            ChannelEvent::BotAddedToChat {
                chat_id: "oc_1".to_string(),
            },
        )),
    ));
}

#[tokio::test]
async fn immediate_abort_before_first_poll_releases_raw_count() {
    let hub = test_hub().await;
    let raw_count = hub.raw_event_subscribers();
    let (tx, _rx) = mpsc::channel(4);
    let handle = spawn(&hub, tx, CancellationToken::new(), None, true);
    assert_eq!(raw_count.load(Ordering::Relaxed), 1);
    handle.abort();
    let _ = handle.await;
    assert_eq!(raw_count.load(Ordering::Relaxed), 0);
}
