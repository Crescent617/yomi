//! Serde regression tests for wire-visible `SessionError` shapes.

use super::SessionError;

#[test]
fn wire_protocol_mismatch_deserializes_legacy_unit_shape() {
    // Builds before the `reason` field serialized the variant as a bare
    // unit; the defaulted field must keep that readable.
    let err: SessionError = serde_json::from_str(r#"{"kind":"wire_protocol_mismatch"}"#).unwrap();
    assert_eq!(
        err,
        SessionError::WireProtocolMismatch {
            reason: String::new()
        }
    );
}

#[test]
fn wire_protocol_mismatch_round_trips_with_reason() {
    let err = SessionError::WireProtocolMismatch {
        reason: "daemon speaks wire protocol v34 but this client needs v35 or newer — upgrade the daemon".to_string(),
    };
    let json = serde_json::to_string(&err).unwrap();
    assert!(
        json.contains("\"kind\":\"wire_protocol_mismatch\""),
        "{json}"
    );
    let back: SessionError = serde_json::from_str(&json).unwrap();
    assert_eq!(back, err);
}
