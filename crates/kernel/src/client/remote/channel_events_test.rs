use super::*;
use crate::channels::ChannelEvent;

fn ev(channel: &str, event: ChannelEvent) -> ChannelWireEvent {
    ChannelWireEvent {
        channel: channel.to_string(),
        platform: "feishu".to_string(),
        event,
    }
}

fn parsed() -> ChannelEvent {
    ChannelEvent::BotAddedToChat {
        chat_id: "oc_1".to_string(),
    }
}

fn raw() -> ChannelEvent {
    ChannelEvent::Raw {
        event_type: "unknown".to_string(),
        payload: serde_json::json!({}),
    }
}

#[tokio::test]
async fn union_filter_widens_channel_and_raw_and_dispatches_per_subscriber() {
    let router = Arc::new(ChannelEventRouter::default());
    let (id_a, method_a, mut rx_a) = router.subscribe(Some("ch_a".to_string()), false);
    assert_eq!(
        method_a,
        ReqMethod::SubscribeChannelEvents {
            channel: Some("ch_a".to_string()),
            raw: false,
        }
    );

    let (_id_b, method_b, mut rx_b) = router.subscribe(Some("ch_b".to_string()), true);
    assert_eq!(
        method_b,
        ReqMethod::SubscribeChannelEvents {
            channel: None,
            raw: true,
        }
    );
    assert!(router.active_method().is_some());

    router.dispatch(&ev("ch_a", raw()));
    router.dispatch(&ev("ch_a", parsed()));

    let got_a = tokio::time::timeout(std::time::Duration::from_secs(1), rx_a.recv())
        .await
        .expect("A receives parsed event")
        .expect("A stream open");
    assert!(matches!(got_a.event, ChannelEvent::BotAddedToChat { .. }));
    assert!(
        rx_a.try_recv().is_err(),
        "raw event must not reach non-raw A"
    );
    assert!(rx_b.try_recv().is_err(), "ch_a event must not reach B");

    router.dispatch(&ev("ch_b", parsed()));
    let got_b = tokio::time::timeout(std::time::Duration::from_secs(1), rx_b.recv())
        .await
        .expect("B receives parsed event")
        .expect("B stream open");
    assert!(matches!(got_b.event, ChannelEvent::BotAddedToChat { .. }));

    router.remove(id_a);
    let _ = rx_a;
    assert_eq!(
        router.active_method(),
        Some(ReqMethod::SubscribeChannelEvents {
            channel: Some("ch_b".to_string()),
            raw: true,
        })
    );
}

#[tokio::test]
async fn active_method_prunes_dropped_receivers() {
    let router = Arc::new(ChannelEventRouter::default());
    let (_id, _method, rx) = router.subscribe(None, true);
    assert!(router.active_method().is_some());
    drop(rx);
    // The forwarder holds a broadcast receiver until it observes the closed
    // mpsc on the next event.
    for _ in 0..50 {
        router.dispatch(&ev("ch_a", parsed()));
        if router.active_method().is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("dropped receiver was not pruned");
}

#[tokio::test]
async fn lock_serializes_union_writes_even_when_first_writer_is_slow() {
    let router = Arc::new(ChannelEventRouter::default());
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let server_filter = Arc::new(std::sync::Mutex::new(None));

    let slow = {
        let router = Arc::clone(&router);
        let lock = Arc::clone(&lock);
        let server = Arc::clone(&server_filter);
        tokio::spawn(async move {
            let _guard = lock.lock().await;
            let (_id, method, rx) = router.subscribe(Some("ch_a".into()), false);
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            *server.lock().unwrap() = Some(method);
            rx
        })
    };
    let fast = {
        let router = Arc::clone(&router);
        let lock = Arc::clone(&lock);
        let server = Arc::clone(&server_filter);
        tokio::spawn(async move {
            let _guard = lock.lock().await;
            let (_id, method, rx) = router.subscribe(Some("ch_b".into()), true);
            *server.lock().unwrap() = Some(method);
            rx
        })
    };
    let (rx_a, rx_b) = tokio::join!(slow, fast);
    let (_rx_a, _rx_b) = (rx_a.unwrap(), rx_b.unwrap());

    assert_eq!(
        *server_filter.lock().unwrap(),
        Some(ReqMethod::SubscribeChannelEvents {
            channel: None,
            raw: true,
        })
    );
}
