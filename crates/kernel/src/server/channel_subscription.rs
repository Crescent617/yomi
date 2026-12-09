//! Opt-in WS subscription to inbound channel events (`SubscribeChannelEvents`).
//!
//! Lives outside `dispatcher.rs` so request routing stays a thin match:
//! this module owns the subscription key, the raw-subscriber refcount,
//! per-connection filtering, and the frame-size guard.

use crate::channels::hub::ChannelHub;
use crate::channels::RawEventGuard;
use crate::wire::WireMsg;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Key in a connection's subscription map (NUL never collides with ULIDs
/// or the all-sessions `"*"` key).
pub(super) const KEY: &str = "\0channel_events";

/// Below `transport::MAX_FRAME_SIZE` (8 MiB): an oversized frame makes
/// `send_frame` fail with `InvalidData` and kills the whole connection,
/// so one giant raw payload must be dropped here instead.
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// Forward matching hub events to one connection until cancelled.
pub(super) fn spawn(
    hub: &ChannelHub,
    send_tx: mpsc::Sender<WireMsg>,
    cancel: CancellationToken,
    channel: Option<String>,
    raw: bool,
) -> tokio::task::JoinHandle<()> {
    let mut rx = hub.subscribe_events();
    let raw_guard = RawEventGuard::new(hub.raw_event_subscribers(), raw);

    tokio::spawn(async move {
        let _raw_guard = raw_guard;
        loop {
            let ev = tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                result = rx.recv() => match result {
                    Ok(e) => e,
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!(dropped = n, "channel-event subscriber lagged");
                        continue;
                    }
                    Err(RecvError::Closed) => break,
                },
            };
            if !ev.matches(channel.as_deref(), raw) {
                continue;
            }
            if !try_send(&send_tx, WireMsg::ChannelEvent(ev)) {
                break;
            }
        }
    })
}

/// Returns `false` when the connection is closed; drops oversized frames
/// and (like `SubscribeAll`) drops on a full outbound queue rather than
/// blocking the hub.
fn try_send(send_tx: &mpsc::Sender<WireMsg>, msg: WireMsg) -> bool {
    match serde_json::to_vec(&msg) {
        Ok(bytes) if bytes.len() <= MAX_EVENT_BYTES => {}
        Ok(bytes) => {
            tracing::warn!(
                bytes = bytes.len(),
                "channel event exceeds 4 MiB cap, dropped"
            );
            return true;
        }
        Err(e) => {
            tracing::warn!(error = %e, "channel event serialize failed, dropped");
            return true;
        }
    }
    match send_tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!("outbound channel full, dropping channel event");
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

#[cfg(test)]
#[path = "channel_subscription_test.rs"]
mod tests;
