//! `yomi events` — stream session or channel events from the daemon as NDJSON.
//!
//! One JSON envelope per line, so the output pipes straight into `jq`.
//! Single-session mode replays the daemon's event buffer first (optionally
//! resuming after `--after-event-id`), then follows live; `--all` is
//! real-time only across every session; `--channels` streams inbound
//! channel events (`--channel <name>` filters one channel, `--raw` also
//! includes unparsed platform events).

use anyhow::{Context, Result};
use kernel::channels::ChannelWireEvent;
use kernel::client::KernelApi;
use kernel::types::{EventId, SessionId};
use std::io::Write as _;

pub async fn run(args: crate::EventsArgs) -> Result<()> {
    let kernel = crate::daemon::connect_strict().await?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    // A lost daemon also kills the server-side subscription, and the bridge
    // receiver may just go quiet — poll liveness so we don't hang forever.
    let mut watchdog = tokio::time::interval(std::time::Duration::from_secs(5));

    if args.channels {
        if args.after_event_id.is_some() {
            anyhow::bail!("--after-event-id only works with a single session, not --channels");
        }
        let mut rx = kernel
            .subscribe_channel_events(args.channel, args.raw)
            .await
            .context("Failed to subscribe to channel events")?;
        loop {
            tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => break,
                item = rx.recv() => {
                    let Some(ev) = item else { break };
                    writeln!(out, "{}", format_channel_event(&ev)?)?;
                }
                _ = watchdog.tick() => {
                    if !kernel.is_connected().await {
                        out.flush()?;
                        anyhow::bail!("Lost connection to daemon");
                    }
                }
            }
        }
        out.flush()?;
        return Ok(());
    }

    let mut subscriber = if args.all {
        if args.after_event_id.is_some() {
            anyhow::bail!("--after-event-id only works with a single session, not --all");
        }
        kernel
            .subscribe_all_events()
            .await
            .context("Failed to subscribe to all sessions")?
    } else {
        let session_id = super::session::resolve_session_id(&args.global, args.session).await?;
        kernel
            .subscribe_session_events(
                &SessionId::from(session_id),
                args.after_event_id.map(EventId::from),
            )
            .await
            .context("Failed to subscribe to session events")?
    };

    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => break,
            item = subscriber.recv() => {
                let Some((_sid, envelope)) = item else { break };
                writeln!(out, "{}", serde_json::to_string(&envelope)?)?;
            }
            _ = watchdog.tick() => {
                if !kernel.is_connected().await {
                    out.flush()?;
                    anyhow::bail!("Lost connection to daemon");
                }
            }
        }
    }
    out.flush()?;
    Ok(())
}

/// Serialize a channel event for terminal output. `card_action.token` is a
/// 30-minute card-update credential: the authenticated wire carries it, but
/// CLI output must not print it.
fn format_channel_event(ev: &ChannelWireEvent) -> Result<String> {
    let mut value = serde_json::to_value(ev)?;
    if let Some(token) = value.pointer_mut("/event/token") {
        if token.is_string() {
            *token = serde_json::Value::String("<redacted>".to_string());
        }
    }
    Ok(serde_json::to_string(&value)?)
}

#[cfg(test)]
#[path = "events_test.rs"]
mod tests;
