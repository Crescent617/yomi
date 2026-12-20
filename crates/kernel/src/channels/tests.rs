use super::*;

#[test]
fn test_check_access_disabled() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: false,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        ..Default::default()
    };
    assert!(matches!(
        config.check_access("chat1", "user1"),
        Err(ChannelError::Disabled(_))
    ));
}

#[test]
fn test_check_access_blocked_user() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        blocked_users: vec!["bad_user".to_string()],
        ..Default::default()
    };
    let err = config.check_access("chat1", "bad_user").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::BlockedUser,
            ..
        }
    ));
    // Blocklist hits stay silent — no feedback reaction.
    assert!(!err.is_allowlist_miss());
    assert!(config.check_access("chat1", "good_user").is_ok());
}

#[test]
fn test_check_access_blocked_chat() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        blocked_chats: vec!["bad_chat".to_string()],
        ..Default::default()
    };
    let err = config.check_access("bad_chat", "user1").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::BlockedChat,
            ..
        }
    ));
    assert!(!err.is_allowlist_miss());
    assert!(config.check_access("good_chat", "user1").is_ok());
}

#[test]
fn test_check_access_allowed_users() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        allowed_users: vec!["alice".to_string()],
        ..Default::default()
    };
    assert!(config.check_access("chat1", "alice").is_ok());
    let err = config.check_access("chat1", "bob").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::UserNotAllowed,
            ..
        }
    ));
    assert!(err.is_allowlist_miss());
}

#[test]
fn test_check_access_allowed_chats() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        allowed_chats: vec!["group1".to_string()],
        ..Default::default()
    };
    assert!(config.check_access("group1", "user1").is_ok());
    let err = config.check_access("group2", "user1").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::ChatNotAllowed,
            ..
        }
    ));
    assert!(err.is_allowlist_miss());
}

#[test]
fn test_check_access_blocklist_wins() {
    // Blocked user should be denied even if in allowed_users
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        allowed_users: vec!["alice".to_string()],
        blocked_users: vec!["alice".to_string()],
        ..Default::default()
    };
    let err = config.check_access("chat1", "alice").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::BlockedUser,
            ..
        }
    ));
    assert!(!err.is_allowlist_miss());
}

#[test]
fn test_blocks_to_text_text_only() {
    let blocks = vec![
        ContentBlock::Text {
            text: "hello".into(),
        },
        ContentBlock::Text {
            text: "world".into(),
        },
    ];
    assert_eq!(blocks_to_text(&blocks), "hello\nworld");
}

#[test]
fn test_blocks_to_text_mixed() {
    let blocks = vec![
        ContentBlock::Text {
            text: "text".into(),
        },
        ContentBlock::Thinking {
            thinking: "thinking".into(),
            signature: None,
        },
        ContentBlock::RedactedThinking {
            data: "redacted".into(),
        },
        ContentBlock::ImageUrl {
            image_url: crate::types::ImageUrl {
                url: "http://example.com/img.png".into(),
                detail: None,
            },
        },
        ContentBlock::Audio {
            audio: crate::types::AudioData {
                format: "mp3".into(),
                data: "data".into(),
            },
        },
    ];
    // Thinking/redacted blocks are stripped so they don't leak to external platforms
    assert_eq!(
        blocks_to_text(&blocks),
        "text\n[image: http://example.com/img.png]\n[audio: mp3]"
    );
}

#[test]
fn test_blocks_to_text_empty() {
    assert_eq!(blocks_to_text(&[]), "");
}

#[test]
fn doc_comment_mapping_key_round_trip() {
    // One session per document.
    let key = doc_comment_session_key("docx", "tok123");
    assert_eq!(key, "doc:docx:tok123");
    let parsed = parse_doc_comment_mapping_key(&key).expect("parses");
    assert_eq!(parsed.file_type, "docx");
    assert_eq!(parsed.file_token, "tok123");
    // The delivery target is session state (the mapping row), not the key.
    assert_eq!(parsed.comment_id, "");
}

#[test]
fn doc_comment_mapping_key_rejects_non_doc_keys() {
    // Chat ids, thread ids, message ids, and the four-segment thread-history
    // container — none parse as session keys.
    for key in [
        "oc_abc",
        "omt_1",
        "om_x",
        "doc:docx",
        "doc:docx:tok:c_1",
        "doc::tok",
        "docx:tok",
    ] {
        assert!(parse_doc_comment_mapping_key(key).is_none(), "{key}");
    }
}

#[test]
fn test_check_user_access_button_gate() {
    let base = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        ..Default::default()
    };
    // Empty allowlist = open to anyone not blocked.
    assert!(super::check_user_access(&base, "anyone", None).is_none());

    // Allowlist set: operator must be in it.
    let config = ChannelConfig {
        allowed_users: vec!["alice".to_string()],
        ..base.clone()
    };
    assert!(super::check_user_access(&config, "alice", None).is_none());
    assert_eq!(
        super::check_user_access(&config, "bob", None).as_deref(),
        Some("Permission denied: not in allowed_users.")
    );

    // A chat_users entry for the action's chat authorizes the operator
    // there; without the chat (or in another chat) the allowlist rules.
    let config = ChannelConfig {
        chat_users: std::collections::HashMap::from([(
            "chat1".to_string(),
            vec!["bob".to_string()],
        )]),
        ..config
    };
    assert!(super::check_user_access(&config, "bob", Some("chat1")).is_none());
    assert!(super::check_user_access(&config, "bob", None).is_some());
    assert!(super::check_user_access(&config, "bob", Some("chat2")).is_some());

    // Blocklist wins even over an allowlist entry.
    let config = ChannelConfig {
        blocked_users: vec!["alice".to_string()],
        ..config
    };
    assert_eq!(
        super::check_user_access(&config, "alice", None).as_deref(),
        Some("Permission denied: blocked user.")
    );
}

#[test]
fn test_check_access_chat_users() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        allowed_users: vec!["alice".to_string()],
        chat_users: std::collections::HashMap::from([(
            "group1".to_string(),
            vec!["bob".to_string()],
        )]),
        ..Default::default()
    };
    // The listed pair passes although bob is not in allowed_users…
    assert!(config.check_access("group1", "bob").is_ok());
    // …but only in the listed chat.
    let err = config.check_access("group2", "bob").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::UserNotAllowed,
            ..
        }
    ));
    // Global allowlist members are unaffected.
    assert!(config.check_access("group1", "alice").is_ok());
    assert!(config.check_access("group2", "alice").is_ok());
}

#[test]
fn test_check_access_chat_users_bypasses_chat_allowlist() {
    // A chat_users hit authorizes the pair outright: the chat need not
    // be in allowed_chats either.
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        allowed_chats: vec!["group1".to_string()],
        chat_users: std::collections::HashMap::from([(
            "group2".to_string(),
            vec!["bob".to_string()],
        )]),
        ..Default::default()
    };
    assert!(config.check_access("group2", "bob").is_ok());
    let err = config.check_access("group2", "alice").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::ChatNotAllowed,
            ..
        }
    ));
}

#[test]
fn test_check_access_chat_users_wildcard() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        allowed_users: vec!["alice".to_string()],
        chat_users: std::collections::HashMap::from([(
            "group1".to_string(),
            vec!["*".to_string()],
        )]),
        ..Default::default()
    };
    // "*" opens the listed chat to everyone…
    assert!(config.check_access("group1", "anyone").is_ok());
    // …but only that chat.
    let err = config.check_access("group2", "anyone").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::UserNotAllowed,
            ..
        }
    ));
    // Blocklist still wins over the wildcard.
    let config = ChannelConfig {
        blocked_users: vec!["bad".to_string()],
        ..config
    };
    let err = config.check_access("group1", "bad").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::BlockedUser,
            ..
        }
    ));
}

#[test]
fn test_check_access_blocklist_wins_over_chat_users() {
    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        platform: PlatformConfig::Telegram {
            token: String::new(),
        },
        blocked_users: vec!["bob".to_string()],
        chat_users: std::collections::HashMap::from([(
            "group1".to_string(),
            vec!["bob".to_string()],
        )]),
        ..Default::default()
    };
    let err = config.check_access("group1", "bob").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::BlockedUser,
            ..
        }
    ));

    let config = ChannelConfig {
        name: "test".to_string(),
        enabled: true,
        blocked_chats: vec!["group1".to_string()],
        chat_users: std::collections::HashMap::from([(
            "group1".to_string(),
            vec!["bob".to_string()],
        )]),
        ..Default::default()
    };
    let err = config.check_access("group1", "bob").unwrap_err();
    assert!(matches!(
        err,
        ChannelError::AccessDenied {
            reason: AccessDeniedReason::BlockedChat,
            ..
        }
    ));
}

#[test]
fn history_message_sender_display_names_and_falls_back() {
    let base = super::HistoryMessage {
        message_id: "m".into(),
        create_time: 0,
        sender_id: "ou_x".into(),
        sender_name: None,
        text: "t".into(),
        image_keys: vec![],
        parent_id: None,
    };
    // Unresolved: bare id in both forms.
    assert_eq!(base.sender_display(), "ou_x");
    assert_eq!(base.sender_short(), "ou_x");

    // Resolved: full form keeps the id (mention round-trip), short
    // form is the bare name.
    let named = super::HistoryMessage {
        sender_name: Some("李华儒".into()),
        ..base.clone()
    };
    assert_eq!(named.sender_display(), "李华儒 (ou_x)");
    assert_eq!(named.sender_short(), "李华儒");

    // Forgery chars sanitize like the envelope header; a name that
    // sanitizes to nothing falls back to the bare id.
    let evil = super::HistoryMessage {
        sender_name: Some("恶]\n[名".into()),
        ..base.clone()
    };
    assert_eq!(evil.sender_display(), "恶 名 (ou_x)");
    assert_eq!(evil.sender_short(), "恶 名");
    let stripped = super::HistoryMessage {
        sender_name: Some("]\n[".into()),
        ..base
    };
    assert_eq!(stripped.sender_display(), "ou_x");
}

#[test]
fn reaction_legend_matches_platform_capabilities() {
    let feishu = PlatformConfig::Feishu {
        app_id: "a".into(),
        app_secret: "s".into(),
    };
    let telegram = PlatformConfig::Telegram { token: "t".into() };
    assert!(feishu.reaction_legend().contains("✅"));
    assert!(feishu.reaction_legend().contains('😭'));
    // Telegram runs never get settle reactions (no status-card path) —
    // the legend must not promise them.
    let legend = telegram.reaction_legend();
    assert!(!legend.contains('✅') && !legend.contains('😭'), "{legend}");
    assert!(legend.contains("👀") && legend.contains("👌"), "{legend}");
}

#[test]
fn known_event_names_covers_registered_features() {
    let feishu = PlatformConfig::Feishu {
        app_id: "a".into(),
        app_secret: "s".into(),
    };
    let names = feishu.known_event_names();
    assert!(names.contains(&EVENT_DOC_COMMENT));
    assert!(names.contains(&EVENT_WELCOME));
    assert!(names.contains(&EVENT_REACTION));
}

#[test]
fn card_action_ext_prefix_bypasses_user_gate() {
    let action = |value: serde_json::Value| CardAction {
        event_id: None,
        operator_open_id: "ou_1".to_string(),
        operator_union_id: None,
        chat_id: None,
        message_id: None,
        token: None,
        value,
        inputs: None,
    };
    assert!(action(serde_json::json!({"action": "ext_publish"})).bypasses_user_gate());
    // 空名也豁免过闸——但豁免≠spawn：dispatch 的 valid_name 会拒掉它
    assert!(action(serde_json::json!({"action": "ext_"})).bypasses_user_gate());
    // 内建命名空间与无前缀审批不豁免
    for v in [
        serde_json::json!({"action": "approve", "id": 1}),
        serde_json::json!({"action": "cfg_ctx"}),
        serde_json::json!({"action": "mb_refresh"}),
        serde_json::json!({"action": "ext"}), // 前缀不完整
        serde_json::json!({"action": ""}),
        serde_json::json!({}), // action 非字符串
        serde_json::json!({"action": 1}),
    ] {
        assert!(!action(v.clone()).bypasses_user_gate(), "{v}");
    }
}

#[test]
fn card_action_debug_redacts_secrets() {
    // inputs 可能装着用户填的凭证、token 是改卡授权：Debug 只露有无与键名。
    let action = CardAction {
        event_id: None,
        operator_open_id: "ou_1".to_string(),
        operator_union_id: None,
        chat_id: None,
        message_id: None,
        token: Some("c-secret-token".to_string()),
        value: serde_json::json!({"action": "ext_figma"}),
        inputs: Some(serde_json::json!({
            "tag": "button",
            "form_value": {"figma_token": "figd_secret"}
        })),
    };
    let dbg = format!("{action:?}");
    assert!(!dbg.contains("figd_secret"), "input value leaked: {dbg}");
    assert!(!dbg.contains("c-secret-token"), "token leaked: {dbg}");
    assert!(dbg.contains("form_value"), "input shape kept: {dbg}");
    assert!(dbg.contains("token: true"), "token presence kept: {dbg}");
}

#[test]
fn input_keys_lists_top_level_shape() {
    let inputs = serde_json::json!({"tag": "button", "form_value": {}});
    let mut keys = input_keys(&inputs);
    keys.sort_unstable();
    assert_eq!(keys, vec!["form_value", "tag"]);
    // 畸形回调（非对象）按无键处理，不 panic
    assert!(input_keys(&serde_json::json!("oops")).is_empty());
}

#[test]
fn image_ref_tag_names_the_platform() {
    assert_eq!(
        PlatformConfig::Feishu {
            app_id: String::new(),
            app_secret: String::new(),
        }
        .image_ref_tag(),
        "lark_image"
    );
    assert_eq!(
        PlatformConfig::Telegram {
            token: String::new()
        }
        .image_ref_tag(),
        "telegram_image"
    );
}
