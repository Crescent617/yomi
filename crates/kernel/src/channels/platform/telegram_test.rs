use super::TelegramAdapter;

#[test]
fn command_messages_are_isolated_from_regular_batches() {
    let batches = TelegramAdapter::split_command_batches(
        vec!["before", "/stop@yomi_bot", "after", "more"],
        |text| text.starts_with('/'),
        |_| 1,
    );

    assert_eq!(
        batches,
        vec![
            vec!["before"],
            vec!["/stop@yomi_bot"],
            vec!["after", "more"],
        ]
    );
}

#[test]
fn regular_messages_stay_in_one_batch() {
    let batches = TelegramAdapter::split_command_batches(vec!["one", "two"], |_| false, |_| 1);

    assert_eq!(batches, vec![vec!["one", "two"]]);
}

#[test]
fn batches_split_at_sender_change() {
    // Access control and reactions target the merged message's sender, so
    // a batch must never mix senders.
    let batches = TelegramAdapter::split_command_batches(
        vec![("a", 1u64), ("b", 1), ("c", 2), ("d", 1)],
        |_| false,
        |&(_, sender)| sender,
    );

    assert_eq!(
        batches,
        vec![vec![("a", 1), ("b", 1)], vec![("c", 2)], vec![("d", 1)]]
    );
}

#[test]
fn command_isolation_resets_sender_grouping() {
    // Same sender around a command must not merge across it.
    let batches = TelegramAdapter::split_command_batches(
        vec![("a", 1u64), ("/stop", 1), ("b", 1)],
        |&(text, _)| text.starts_with('/'),
        |&(_, sender)| sender,
    );

    assert_eq!(
        batches,
        vec![vec![("a", 1)], vec![("/stop", 1)], vec![("b", 1)]]
    );
}

#[test]
fn cap_message_length_keeps_short_text() {
    assert_eq!(super::cap_message_length("hello"), "hello");
}

#[test]
fn cap_message_length_truncates_utf16_safely() {
    // 汉 costs 1 UTF-16 unit per char.
    let long = "汉".repeat(5000);
    let capped = super::cap_message_length(&long);
    assert!(capped.ends_with("...(内容已截断)"));
    assert!(capped.encode_utf16().count() <= super::MAX_MESSAGE_UTF16_UNITS);

    // Non-BMP chars cost 2 UTF-16 units each: a char-count cap would let
    // 3000 emoji (6000 units) through and fail the whole send.
    let emoji = "🎉".repeat(3000);
    let capped = super::cap_message_length(&emoji);
    assert!(capped.ends_with("...(内容已截断)"));
    assert!(capped.encode_utf16().count() <= super::MAX_MESSAGE_UTF16_UNITS);
}

#[test]
fn strip_bot_mention_removes_the_handle() {
    use super::strip_bot_mention as strip;
    assert_eq!(strip("@yomi_bot /help", "yomi_bot"), "/help");
    // Telegram usernames are case-insensitive; the handle may arrive in
    // any case.
    assert_eq!(strip("@Yomi_Bot /help", "yomi_bot"), "/help");
    assert_eq!(strip("hey @yomi_bot look", "yomi_bot"), "hey  look");
    // A longer handle sharing the prefix is someone/something else.
    assert_eq!(strip("@yomi_bot2 hi", "yomi_bot"), "@yomi_bot2 hi");
    // Unknown bot identity: leave the text alone.
    assert_eq!(strip("@yomi_bot /help", ""), "@yomi_bot /help");
    // CJK around the handle must not trip byte slicing.
    assert_eq!(strip("你好 @yomi_bot 在吗", "yomi_bot"), "你好  在吗");
    assert_eq!(strip("@yomi_bot", "yomi_bot"), "");
}

#[test]
fn directed_at_bot_recognizes_native_command_form() {
    use super::directed_at_bot as directed;
    assert!(directed("/help@yomi_bot", "yomi_bot"));
    assert!(directed("/watch@Yomi_Bot off", "yomi_bot"));
    // Mid-text directed commands still address the bot (same stance as a
    // mid-text @mention).
    assert!(directed("看这个 /help@yomi_bot", "yomi_bot"));
    // Directed at ANOTHER bot, bare commands, and prose do not count.
    assert!(!directed("/help@other_bot", "yomi_bot"));
    assert!(!directed("/help", "yomi_bot"));
    assert!(!directed("@yomi_bot /help", "yomi_bot"));
    assert!(!directed("/help@yomi_bot", ""));
}

#[test]
fn telegram_mention_renders_numeric_id_as_link() {
    assert_eq!(
        super::telegram_mention("123456"),
        "[123456](tg://user?id=123456)"
    );
}

#[test]
fn telegram_mention_leaves_foreign_id_as_is() {
    // feishu open_id 之类非数字 id 不重写（MarkdownV2 特殊字符会搞挂整条发送）
    assert_eq!(super::telegram_mention("ou_abc123"), "<@ou_abc123>");
}

#[test]
fn tg_display_name_prefers_full_name_then_username() {
    use teloxide_core::types::User;
    let from = |v: serde_json::Value| serde_json::from_value::<User>(v).unwrap();

    let named = from(serde_json::json!({
        "id": 42, "is_bot": false, "first_name": "华儒", "last_name": "李",
        "username": "crescent"
    }));
    assert_eq!(
        super::tg_display_name(Some(&named)).as_deref(),
        Some("华儒 李")
    );

    let first_only = from(serde_json::json!({
        "id": 42, "is_bot": false, "first_name": "华儒"
    }));
    assert_eq!(
        super::tg_display_name(Some(&first_only)).as_deref(),
        Some("华儒")
    );

    // TG requires first_name but it can be empty → username fallback.
    let username_only = from(serde_json::json!({
        "id": 42, "is_bot": false, "first_name": "", "username": "crescent"
    }));
    assert_eq!(
        super::tg_display_name(Some(&username_only)).as_deref(),
        Some("crescent")
    );

    assert_eq!(super::tg_display_name(None), None);
}

#[test]
fn format_header_ts_renders_given_timezone() {
    // 钉固定 offset：不依赖宿主时区（UTC 宿主上 Local == Utc，
    // 直接测 format_message_line 测不出 UTC/Local 混淆）。
    let dt = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let cst = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    assert_eq!(super::format_header_ts(dt, &cst), "2023-11-15 06:13:20");
    let utc = chrono::FixedOffset::east_opt(0).unwrap();
    assert_eq!(super::format_header_ts(dt, &utc), "2023-11-14 22:13:20");
}

#[test]
fn format_message_line_renders_local_time() {
    // 信封头时间戳与 feishu 一致渲染本地时区（DateTime<Utc> 直接 format
    // 会出 UTC，混合渠道部署下头慢 8 小时）。
    let msg = serde_json::from_value::<teloxide_core::types::Message>(serde_json::json!({
        "message_id": 7,
        "date": 1_700_000_000,
        "chat": {"id": 123, "type": "group"},
        "from": {"id": 42, "is_bot": false, "first_name": "a"},
        "text": "hi"
    }))
    .unwrap();
    let line = TelegramAdapter::format_message_line(&msg, "chat-1", "42").unwrap();
    let expect = chrono::DateTime::from_timestamp(1_700_000_000, 0)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    assert!(line.contains(&format!("[{expect}]")), "{line}");
}

#[test]
fn format_message_line_sanitizes_display_name() {
    // TG 名字用户可控：`]`/换行可伪造头字段——拼头前消毒（剥为空白
    // 并折叠）。
    let msg = serde_json::from_value::<teloxide_core::types::Message>(serde_json::json!({
        "message_id": 7,
        "date": 1_700_000_000,
        "chat": {"id": 123, "type": "group"},
        "from": {"id": 42, "is_bot": false, "first_name": "恶]意\n[chat_id: x] 名"},
        "text": "hi"
    }))
    .unwrap();
    let line = TelegramAdapter::format_message_line(&msg, "chat-1", "42").unwrap();
    assert!(
        line.contains("[from: 恶 意 chat_id: x 名 (42)]"),
        "sanitized: {line}"
    );
    assert!(!line.contains("[chat_id: x]"), "forged field: {line}");
}

#[test]
fn raw_telegram_update_extracts_kind_and_keeps_payload() {
    let update: teloxide_core::types::Update = serde_json::from_str(
        r#"{"update_id":42,"edited_message":{"message_id":7,"date":1700000000,"chat":{"id":100,"type":"private"},"text":"edited"}}"#,
    )
    .unwrap();
    let ev = super::raw_telegram_update(&update).expect("raw event");
    let crate::channels::ChannelEvent::Raw {
        event_type,
        payload,
    } = ev
    else {
        panic!("expected Raw");
    };
    assert_eq!(event_type, "edited_message");
    assert_eq!(payload["update_id"], 42);
    assert_eq!(payload["edited_message"]["text"], "edited");
}

#[test]
fn raw_telegram_update_preserves_unknown_kind_from_error_variant() {
    let mut update: teloxide_core::types::Update =
        serde_json::from_str(r#"{"update_id":43,"future_update":{"foo":"bar"}}"#).unwrap();
    // Mirror teloxide-core `net/request.rs`: after `Vec<Update>` decodes
    // with `Error({})`, it re-parses the body and stores the whole raw
    // update object into `UpdateKind::Error`.
    if let teloxide_core::types::UpdateKind::Error(ref mut v) = update.kind {
        *v = serde_json::json!({"update_id": 43, "future_update": {"foo": "bar"}});
    }
    let ev = super::raw_telegram_update(&update).expect("raw event");
    let crate::channels::ChannelEvent::Raw {
        event_type,
        payload,
    } = ev
    else {
        panic!("expected Raw");
    };
    assert_eq!(event_type, "future_update");
    assert_eq!(payload["future_update"]["foo"], "bar");
}
