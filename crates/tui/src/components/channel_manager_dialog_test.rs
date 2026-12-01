//! `ChannelManagerDialog` 的按键/状态机单测。
//!
//! 核心回归点：TUI 主循环只在组件返回 Msg 时才置 `should_redraw`
//! （run.rs `Ok(messages) if !messages.is_empty()`），所以任何改变
//! 内部状态的按键都必须返回 `Some(Msg::Redraw)`——返回 None 会让
//! 画面等不到重绘，表现为「按键反应很慢」。

use super::*;
use crate::msg::{ChannelEntry, ChannelManagerView, Msg};
use tuirealm::event::{Key, KeyEvent, KeyModifiers};

fn entry(name: &str) -> ChannelEntry {
    ChannelEntry {
        name: name.into(),
        platform_type: "feishu".into(),
        app_id: "cli_test".into(),
        enabled: true,
        admin_users: vec!["ou_admin".into()],
        status: "online".into(),
        last_error: None,
    }
}

fn dialog() -> ChannelManagerDialog {
    let mut d = ChannelManagerDialog::new();
    d.show(ChannelManagerView {
        entries: vec![entry("feishu-bot"), entry("feishu-bot-2")],
        suggested_name: "feishu-bot-3".into(),
    });
    d
}

fn key(code: Key) -> Event<crate::msg::UserEvent> {
    Event::Keyboard(KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
    })
}

#[test]
fn state_changing_keys_request_redraw() {
    let mut d = dialog();
    // j/k 移动选择
    assert!(matches!(d.on(&key(Key::Char('j'))), Some(Msg::Redraw)));
    assert_eq!(d.selected, 1);
    assert!(matches!(d.on(&key(Key::Char('k'))), Some(Msg::Redraw)));
    assert_eq!(d.selected, 0);
    // a → 命名态（预填建议名）
    assert!(matches!(d.on(&key(Key::Char('a'))), Some(Msg::Redraw)));
    assert!(matches!(&d.mode, Mode::Naming(s) if s == "feishu-bot-3"));
    // 命名输入：退格与字符都要重绘
    assert!(matches!(d.on(&key(Key::Backspace)), Some(Msg::Redraw)));
    assert!(matches!(d.on(&key(Key::Char('x'))), Some(Msg::Redraw)));
    // Esc 回列表
    assert!(matches!(d.on(&key(Key::Esc)), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::List));
    // d → 删除确认；取消键也要重绘
    assert!(matches!(d.on(&key(Key::Char('d'))), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::ConfirmDelete));
    assert!(matches!(d.on(&key(Key::Char('n'))), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::List));
}

#[test]
fn action_keys_emit_flow_messages() {
    // 命名回车 → CommandBind（预填名原样上送，force=false），面板隐藏
    let mut d = dialog();
    d.on(&key(Key::Char('a')));
    match d.on(&key(Key::Enter)) {
        Some(Msg::CommandBind {
            name: Some(name),
            force: false,
        }) => assert_eq!(name, "feishu-bot-3"),
        other => panic!("expected CommandBind, got {other:?}"),
    }
    assert!(!d.is_active());

    // 删除确认 y → Remove，进入 Busy
    let mut d = dialog();
    d.on(&key(Key::Char('d')));
    match d.on(&key(Key::Char('y'))) {
        Some(Msg::ChannelManagerRemove(name)) => assert_eq!(name, "feishu-bot"),
        other => panic!("expected ChannelManagerRemove, got {other:?}"),
    }
    assert!(matches!(d.mode, Mode::Busy));

    // 换绑确认 y → CommandBind（同名，force=true）
    let mut d = dialog();
    d.on(&key(Key::Char('r')));
    match d.on(&key(Key::Char('y'))) {
        Some(Msg::CommandBind {
            name: Some(name),
            force: true,
        }) => assert_eq!(name, "feishu-bot"),
        other => panic!("expected re-bind CommandBind, got {other:?}"),
    }

    // Esc 关闭面板
    let mut d = dialog();
    assert!(matches!(
        d.on(&key(Key::Esc)),
        Some(Msg::CloseChannelManager)
    ));
    assert!(!d.is_active());
}

#[test]
fn detail_view_opens_and_returns() {
    let mut d = dialog();
    assert!(matches!(d.on(&key(Key::Char('e'))), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::Detail));
    // 明细视图渲染不 panic，且包含完整报错文本
    d.entries[0].last_error = Some("ws endpoint error (code 99_991_663): bad secret".into());
    let backend = tuirealm::ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = tuirealm::ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|f| d.view(f, f.area()))
        .expect("detail render");
    let text = format!("{:?}", terminal.backend().buffer());
    assert!(text.contains("bad secret"), "{text}");

    // 明细内可直接 r 换绑 / d 删除
    assert!(matches!(d.on(&key(Key::Char('r'))), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::ConfirmRebind));
    d.mode = Mode::Detail;
    assert!(matches!(d.on(&key(Key::Char('d'))), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::ConfirmDelete));
    d.mode = Mode::Detail;
    // e / Esc / Enter 返回列表
    assert!(matches!(d.on(&key(Key::Esc)), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::List));
}

#[test]
fn refresh_preserves_selection_and_mode_and_clamps() {
    let mut d = dialog();
    d.on(&key(Key::Char('j')));
    d.on(&key(Key::Char('e')));
    assert_eq!(d.selected, 1);
    assert!(matches!(d.mode, Mode::Detail));

    // 原地刷新：保留选中行与 Detail 模式
    let mut updated = entry("feishu-bot-2");
    updated.status = "error".into();
    updated.last_error = Some("bad secret".into());
    d.refresh(ChannelManagerView {
        entries: vec![entry("feishu-bot"), updated],
        suggested_name: "feishu-bot-3".into(),
    });
    assert_eq!(d.selected, 1);
    assert!(matches!(d.mode, Mode::Detail));
    assert_eq!(
        d.selected_entry().and_then(|e| e.last_error.as_deref()),
        Some("bad secret")
    );

    // 选中渠道被移除：下标收敛到 0
    d.refresh(ChannelManagerView {
        entries: vec![entry("feishu-bot")],
        suggested_name: "feishu-bot-2".into(),
    });
    assert_eq!(d.selected, 0);
}

/// 外部增删导致列表位移时，刷新按名字保留选中行，不漂到别的渠道上。
#[test]
fn refresh_keeps_selection_by_name_when_list_shifts() {
    let mut d = dialog();
    d.on(&key(Key::Char('j')));
    assert_eq!(
        d.selected_entry().map(|e| e.name.as_str()),
        Some("feishu-bot-2")
    );

    // 外部在前面插了一个渠道：feishu-bot-2 位移到下标 2
    d.refresh(ChannelManagerView {
        entries: vec![entry("aaa-new"), entry("feishu-bot"), entry("feishu-bot-2")],
        suggested_name: "feishu-bot-3".into(),
    });
    assert_eq!(d.selected, 2);
    assert_eq!(
        d.selected_entry().map(|e| e.name.as_str()),
        Some("feishu-bot-2")
    );
}

/// Busy（删除在途）不再锁死全部键：Esc 关面板，操作结果随后续通知到达。
#[test]
fn busy_allows_esc_to_close() {
    let mut d = dialog();
    d.on(&key(Key::Char('d')));
    d.on(&key(Key::Char('y')));
    assert!(matches!(d.mode, Mode::Busy));
    assert!(matches!(
        d.on(&key(Key::Esc)),
        Some(Msg::CloseChannelManager)
    ));
    assert!(!d.is_active());
}

/// 首次加载失败：面板带错误行开出来（只发 toast 用户会对着输入框发愣）；
/// 刷新失败：保留现有列表叠加错误行。
#[test]
fn load_failure_opens_panel_with_error_line() {
    let mut d = ChannelManagerDialog::new();
    assert!(!d.is_active());
    d.attr(
        Attribute::Custom(attr::CHANNEL_MANAGER_LOAD_FAILED),
        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(
            "daemon unreachable".to_string(),
        ))),
    );
    assert!(d.is_active());
    assert_eq!(d.error.as_deref(), Some("daemon unreachable"));
    assert!(d.entries.is_empty());

    // 刷新失败：列表保留
    let mut d = dialog();
    d.attr(
        Attribute::Custom(attr::CHANNEL_MANAGER_LOAD_FAILED),
        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(
            "timeout".to_string(),
        ))),
    );
    assert_eq!(d.entries.len(), 2);
    assert_eq!(d.error.as_deref(), Some("timeout"));
}

#[test]
fn tick_triggers_throttled_refresh_except_when_naming_or_busy() {
    let mut d = dialog();
    for _ in 0..REFRESH_TICKS - 1 {
        assert!(d.on(&Event::Tick).is_none());
    }
    assert!(matches!(
        d.on(&Event::Tick),
        Some(Msg::ChannelManagerRefresh)
    ));

    // 命名输入期间 Tick 不触发刷新
    d.on(&key(Key::Char('a')));
    for _ in 0..=REFRESH_TICKS {
        assert!(d.on(&Event::Tick).is_none());
    }

    // Busy（删除在途）期间 Tick 同样不触发刷新
    let mut d = dialog();
    d.on(&key(Key::Char('d')));
    d.on(&key(Key::Char('y')));
    assert!(matches!(d.mode, Mode::Busy));
    for _ in 0..=REFRESH_TICKS {
        assert!(d.on(&Event::Tick).is_none());
    }
}

#[test]
fn naming_filters_invalid_chars() {
    let mut d = dialog();
    d.on(&key(Key::Char('a')));
    // 大写/下划线/非 ASCII 被轻量过滤（权威校验在 kernel begin）
    assert!(d.on(&key(Key::Char('A'))).is_none());
    assert!(d.on(&key(Key::Char('_'))).is_none());
    assert!(d.on(&key(Key::Char('名'))).is_none());
    assert!(matches!(&d.mode, Mode::Naming(s) if s == "feishu-bot-3"));
}

#[test]
fn remove_failure_unlocks_with_error() {
    let mut d = dialog();
    d.on(&key(Key::Char('d')));
    d.on(&key(Key::Char('y')));
    assert!(matches!(d.mode, Mode::Busy));
    // daemon 报错 → attr 回错误行并解锁列表
    d.attr(
        Attribute::Custom(attr::CHANNEL_MANAGER_ERROR),
        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(
            "boom".to_string(),
        ))),
    );
    assert!(matches!(d.mode, Mode::List));
    assert_eq!(d.error.as_deref(), Some("boom"));
}

#[test]
fn empty_entries_ignore_delete_rebind_and_detail() {
    let mut d = ChannelManagerDialog::new();
    d.show(ChannelManagerView {
        entries: Vec::new(),
        suggested_name: "feishu-bot".into(),
    });
    assert!(d.on(&key(Key::Char('d'))).is_none());
    assert!(d.on(&key(Key::Char('r'))).is_none());
    assert!(d.on(&key(Key::Char('e'))).is_none());
    assert!(d.on(&key(Key::Enter)).is_none());
    assert!(matches!(d.mode, Mode::List));
    // 空列表仍可直接 a 新增
    assert!(matches!(d.on(&key(Key::Char('a'))), Some(Msg::Redraw)));
    assert!(matches!(d.mode, Mode::Naming(_)));
}
