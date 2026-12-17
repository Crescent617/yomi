use super::{
    check_wire_compat, decode_inbound, parse_hello_compat, unsupported_method_error, CompatWindow,
    InboundFrame, ReqMethod, WireMsg,
};

#[test]
fn list_running_sessions_request_round_trips() {
    let json = serde_json::to_string(&ReqMethod::ListRunningSessions).unwrap();
    assert_eq!(json, "\"list_running_sessions\"");
    assert_eq!(
        serde_json::from_str::<ReqMethod>(&json).unwrap(),
        ReqMethod::ListRunningSessions
    );
}

#[test]
fn btw_request_round_trips() {
    let method = ReqMethod::Btw {
        session_id: "sess_1".to_string(),
        question: "刚才那个变量叫什么？".to_string(),
        request_id: None,
    };
    let json = serde_json::to_string(&method).unwrap();
    assert_eq!(serde_json::from_str::<ReqMethod>(&json).unwrap(), method);

    // request_id 缺省可省（客户端不带 id 的常见调用形状）。
    let parsed: ReqMethod =
        serde_json::from_str(r#"{"btw":{"session_id":"sess_1","question":"q"}}"#).unwrap();
    assert_eq!(
        parsed,
        ReqMethod::Btw {
            session_id: "sess_1".to_string(),
            question: "q".to_string(),
            request_id: None,
        }
    );
}

#[test]
fn parse_hello_compat_reads_min_proto_with_fallback() {
    let full = serde_json::json!({"proto": 35, "min_proto": 33});
    assert_eq!(
        parse_hello_compat(&full),
        CompatWindow {
            proto: 35,
            min_proto: 33
        }
    );

    // Daemons predating the field enforced exact match — the fallback
    // reproduces exactly that.
    let legacy = serde_json::json!({"proto": 35});
    assert_eq!(
        parse_hello_compat(&legacy),
        CompatWindow {
            proto: 35,
            min_proto: 35
        }
    );

    let pre_hello = serde_json::json!({});
    assert_eq!(
        parse_hello_compat(&pre_hello),
        CompatWindow {
            proto: 0,
            min_proto: 0
        }
    );
}

#[test]
fn check_wire_compat_window_matrix() {
    let window = |proto, min_proto| CompatWindow { proto, min_proto };

    // Exact match — today's behaviour, unchanged.
    assert!(check_wire_compat(window(35, 35), window(35, 35)).is_ok());
    // Server older than the client but inside its window: additive
    // drift, must connect.
    assert!(check_wire_compat(window(35, 35), window(37, 35)).is_ok());
    // Server newer than the client but inside its window: additive
    // drift, must connect.
    assert!(check_wire_compat(window(37, 35), window(35, 35)).is_ok());

    // Daemon too old for the client (client raised its floor past it).
    let err = check_wire_compat(window(34, 34), window(35, 35)).unwrap_err();
    assert!(err.contains("upgrade the daemon"), "{err}");
    // Client too old for the daemon (daemon raised its floor past it).
    let err = check_wire_compat(window(36, 36), window(35, 35)).unwrap_err();
    assert!(err.contains("upgrade the client"), "{err}");
    // Pre-Hello daemon (no proto at all) is always too old.
    assert!(check_wire_compat(window(0, 0), window(35, 35)).is_err());
}

#[test]
fn decode_inbound_salvages_unknown_method_request() {
    let payload = br#"{"type":"request","id":7,"method":{"fs_teleport":{"path":"/tmp"}}}"#;
    match decode_inbound(payload) {
        InboundFrame::Undecodable {
            request_id,
            method_hint,
            ..
        } => {
            assert_eq!(request_id, Some(7));
            assert_eq!(method_hint.as_deref(), Some("fs_teleport"));
        }
        other @ InboundFrame::Msg(_) => panic!("expected undecodable, got {other:?}"),
    }
}

#[test]
fn decode_inbound_salvages_unit_variant_method_name() {
    let payload = br#"{"type":"request","id":3,"method":"teleport"}"#;
    match decode_inbound(payload) {
        InboundFrame::Undecodable {
            request_id,
            method_hint,
            ..
        } => {
            assert_eq!(request_id, Some(3));
            assert_eq!(method_hint.as_deref(), Some("teleport"));
        }
        other @ InboundFrame::Msg(_) => panic!("expected undecodable, got {other:?}"),
    }
}

#[test]
fn decode_inbound_skips_unknown_event_without_request_id() {
    // `btw` is a real variant today; `future_thing` stands in for the
    // next one. An event frame carries no request id to salvage.
    let payload =
        br#"{"type":"event","session_id":"sess_1","event_id":"e1","event":{"future_thing":{}}}"#;
    match decode_inbound(payload) {
        InboundFrame::Undecodable {
            request_id,
            method_hint,
            ..
        } => {
            assert_eq!(request_id, None);
            assert_eq!(method_hint, None);
        }
        other @ InboundFrame::Msg(_) => panic!("expected undecodable, got {other:?}"),
    }
}

#[test]
fn decode_inbound_passes_valid_messages() {
    let payload = serde_json::to_vec(&WireMsg::Ping).unwrap();
    assert!(matches!(
        decode_inbound(&payload),
        InboundFrame::Msg(m) if *m == WireMsg::Ping
    ));
}

#[test]
fn decode_inbound_garbage_has_nothing_to_salvage() {
    match decode_inbound(b"not json at all") {
        InboundFrame::Undecodable {
            request_id,
            method_hint,
            ..
        } => {
            assert_eq!(request_id, None);
            assert_eq!(method_hint, None);
        }
        other @ InboundFrame::Msg(_) => panic!("expected undecodable, got {other:?}"),
    }
}

#[test]
fn unsupported_method_error_names_the_method() {
    let err = unsupported_method_error(Some("fs_teleport"), "unknown variant");
    assert_eq!(err.code, "unsupported_method");
    assert!(err.message.contains("fs_teleport"), "{}", err.message);

    let err = unsupported_method_error(None, "bad frame");
    assert_eq!(err.code, "unsupported_method");
}

#[test]
fn subscribe_channel_events_defaults_and_round_trips() {
    let parsed: ReqMethod = serde_json::from_str(r#"{"subscribe_channel_events":{}}"#).unwrap();
    assert_eq!(
        parsed,
        ReqMethod::SubscribeChannelEvents {
            channel: None,
            raw: false,
        }
    );
    let method = ReqMethod::SubscribeChannelEvents {
        channel: Some("bot".to_string()),
        raw: true,
    };
    let json = serde_json::to_string(&method).unwrap();
    assert_eq!(serde_json::from_str::<ReqMethod>(&json).unwrap(), method);
    assert_eq!(
        serde_json::to_string(&ReqMethod::UnsubscribeChannelEvents).unwrap(),
        "\"unsubscribe_channel_events\""
    );
}

#[test]
fn resolve_channel_session_defaults_is_group_true() {
    let parsed: ReqMethod =
        serde_json::from_str(r#"{"resolve_channel_session":{"channel":"bot","chat_id":"oc_1"}}"#)
            .unwrap();
    assert_eq!(
        parsed,
        ReqMethod::ResolveChannelSession {
            channel: "bot".to_string(),
            chat_id: Some("oc_1".to_string()),
            thread_id: None,
            root_id: None,
            message_id: None,
            is_group: true,
            mapping_key: None,
            create: false,
        }
    );
}

#[test]
fn list_messages_without_pagination_matches_legacy_wire_bytes() {
    let method = ReqMethod::ListMessages {
        session_id: "sess_1".to_string(),
        before: None,
        limit: None,
    };
    assert_eq!(
        serde_json::to_string(&method).unwrap(),
        r#"{"list_messages":{"session_id":"sess_1"}}"#
    );
    assert_eq!(
        serde_json::from_str::<ReqMethod>(r#"{"list_messages":{"session_id":"sess_1"}}"#).unwrap(),
        method
    );
}

#[test]
fn list_messages_pagination_fields_round_trip() {
    let method = ReqMethod::ListMessages {
        session_id: "sess_1".to_string(),
        before: Some("12345".to_string()),
        limit: Some(60),
    };
    let json = serde_json::to_string(&method).unwrap();
    assert_eq!(
        json,
        r#"{"list_messages":{"session_id":"sess_1","before":"12345","limit":60}}"#
    );
    assert_eq!(serde_json::from_str::<ReqMethod>(&json).unwrap(), method);
    // 只带 limit 不带 before（首屏尾页）同样合法。
    let tail: ReqMethod =
        serde_json::from_str(r#"{"list_messages":{"session_id":"sess_1","limit":60}}"#).unwrap();
    assert_eq!(
        tail,
        ReqMethod::ListMessages {
            session_id: "sess_1".to_string(),
            before: None,
            limit: Some(60),
        }
    );
}

#[test]
fn channel_event_frame_round_trips_with_type_tag() {
    let msg = WireMsg::ChannelEvent(crate::channels::ChannelWireEvent {
        channel: "bot".to_string(),
        platform: "feishu".to_string(),
        event: crate::channels::ChannelEvent::BotAddedToChat {
            chat_id: "oc_1".to_string(),
        },
    });
    let json = serde_json::to_string(&msg).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["type"], "channel_event");
    assert_eq!(value["channel"], "bot");
    assert_eq!(value["platform"], "feishu");
    assert_eq!(value["event"]["type"], "bot_added_to_chat");
    assert_eq!(serde_json::from_str::<WireMsg>(&json).unwrap(), msg);
}
