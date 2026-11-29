//! Tests for length-prefixed framing: the raw-payload receive path and
//! the stream-sync guarantee that makes frame-level version tolerance
//! safe.

use super::*;
use crate::wire::{decode_inbound, InboundFrame};
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn stream_stays_in_sync_after_undecodable_frame() {
    let (mut a, mut b) = tokio::io::duplex(4096);

    // Frame 1: valid JSON but not a WireMsg — a newer peer's method.
    let bogus = br#"{"type":"request","id":7,"method":{"teleport":{}}}"#;
    a.write_all(&(bogus.len() as u32).to_be_bytes())
        .await
        .unwrap();
    a.write_all(bogus).await.unwrap();
    // Frame 2: an ordinary message.
    send_frame(&mut a, &WireMsg::Ping).await.unwrap();

    let p1 = recv_frame_payload(&mut b).await.unwrap();
    match decode_inbound(&p1) {
        InboundFrame::Undecodable {
            request_id,
            method_hint,
            ..
        } => {
            assert_eq!(request_id, Some(7));
            assert_eq!(method_hint.as_deref(), Some("teleport"));
        }
        other @ InboundFrame::Msg(_) => panic!("expected undecodable, got {other:?}"),
    }

    // The whole point of recv_frame_payload: the undecodable frame was
    // fully consumed, so the next frame still decodes.
    let p2 = recv_frame_payload(&mut b).await.unwrap();
    assert!(matches!(
        decode_inbound(&p2),
        InboundFrame::Msg(m) if *m == WireMsg::Ping
    ));
}

#[tokio::test]
async fn oversized_frame_is_invalid_data() {
    let (mut a, mut b) = tokio::io::duplex(64);
    // Frame length beyond MAX_FRAME_SIZE — payload is never read, so the
    // stream is desynchronized and the caller must drop the connection.
    a.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
    let err = recv_frame_payload(&mut b).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn recv_frame_still_decodes_typed_messages() {
    let (mut a, mut b) = tokio::io::duplex(4096);
    send_frame(&mut a, &WireMsg::Pong).await.unwrap();
    assert_eq!(recv_frame(&mut b).await.unwrap(), WireMsg::Pong);
}
