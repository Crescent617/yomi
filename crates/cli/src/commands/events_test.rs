use super::*;

#[test]
fn channel_event_ndjson_redacts_card_action_token() {
    let ev = ChannelWireEvent {
        channel: "bot".to_string(),
        platform: "feishu".to_string(),
        event: kernel::channels::ChannelEvent::CardAction(kernel::channels::CardAction {
            event_id: None,
            operator_open_id: "ou_1".to_string(),
            operator_union_id: None,
            chat_id: Some("oc_1".to_string()),
            message_id: Some("om_1".to_string()),
            token: Some("secret-card-token".to_string()),
            value: serde_json::json!({"action": "approve", "id": 1}),
            inputs: None,
        }),
    };
    let line = format_channel_event(&ev).unwrap();
    assert!(!line.contains("secret-card-token"), "{line}");
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["channel"], "bot");
    assert_eq!(value["platform"], "feishu");
    assert_eq!(value["event"]["type"], "card_action");
    assert_eq!(value["event"]["token"], "<redacted>");
}

#[test]
fn channel_event_ndjson_keeps_raw_payload() {
    let ev = ChannelWireEvent {
        channel: "bot".to_string(),
        platform: "feishu".to_string(),
        event: kernel::channels::ChannelEvent::Raw {
            event_type: "im.message.reaction.deleted_v1".to_string(),
            payload: serde_json::json!({"event": {"message_id": "om_1"}}),
        },
    };
    let line = format_channel_event(&ev).unwrap();
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["event"]["type"], "raw");
    assert_eq!(
        value["event"]["event_type"],
        "im.message.reaction.deleted_v1"
    );
    assert_eq!(value["event"]["payload"]["event"]["message_id"], "om_1");
}
