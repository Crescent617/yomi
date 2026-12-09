//! Client-side fan-out for `WireMsg::ChannelEvent` push frames.
//!
//! The server keeps one channel subscription per connection, so multiple
//! local subscribers with different `(channel, raw)` filters share a union
//! subscription on the wire and are filtered individually here.

use crate::channels::ChannelWireEvent;
use crate::wire::ReqMethod;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

#[cfg(test)]
#[path = "channel_events_test.rs"]
mod tests;

struct Subscriber {
    id: u64,
    channel: Option<String>,
    raw: bool,
    tx: broadcast::Sender<ChannelWireEvent>,
}

#[derive(Default)]
pub(super) struct ChannelEventRouter {
    next_id: AtomicU64,
    subscribers: Mutex<Vec<Subscriber>>,
}

impl ChannelEventRouter {
    /// Register a local subscriber and return its id, the wire subscription
    /// covering all active subscribers, and the event stream.
    pub fn subscribe(
        self: &Arc<Self>,
        channel: Option<String>,
        raw: bool,
    ) -> (u64, ReqMethod, mpsc::Receiver<ChannelWireEvent>) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|s| s.tx.receiver_count() > 0);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, mut broadcast_rx) = broadcast::channel(256);
        subs.push(Subscriber {
            id,
            channel,
            raw,
            tx,
        });
        let method = union_method(&subs);

        let (mpsc_tx, mpsc_rx) = mpsc::channel(256);
        let router = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = mpsc_tx.closed() => break,
                    ev = broadcast_rx.recv() => match ev {
                        Ok(ev) => {
                            if mpsc_tx.send(ev).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(dropped = n, "channel-event subscriber lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
            router.remove(id);
        });
        (id, method, mpsc_rx)
    }

    /// Roll back a local subscriber whose server subscribe RPC failed.
    pub fn remove(&self, id: u64) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|s| s.id != id);
    }

    /// Union subscription of subscribers that still have live receivers,
    /// for replay after a reconnect. `None` when nothing is subscribed.
    pub fn active_method(&self) -> Option<ReqMethod> {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|s| s.tx.receiver_count() > 0);
        (!subs.is_empty()).then(|| union_method(&subs))
    }

    pub fn dispatch(&self, ev: &ChannelWireEvent) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|s| {
            if s.tx.receiver_count() == 0 {
                return false;
            }
            if ev.matches(s.channel.as_deref(), s.raw) {
                let _ = s.tx.send(ev.clone());
            }
            true
        });
    }
}

fn union_method(subs: &[Subscriber]) -> ReqMethod {
    let channel = if subs.iter().all(|s| s.channel.is_some()) {
        let first = subs[0].channel.clone();
        if subs.iter().all(|s| s.channel == first) {
            first
        } else {
            None
        }
    } else {
        None
    };
    ReqMethod::SubscribeChannelEvents {
        channel,
        raw: subs.iter().any(|s| s.raw),
    }
}
