//! 连接通道弹窗（`/channel connect`）：展示二维码链接与轮询状态，q/Esc 关闭。

use tuirealm::{
    command::{Cmd, CmdResult},
    component::{AppComponent, Component},
    event::Event,
    props::{AttrValue, Attribute, Props, QueryResult},
    ratatui::{
        layout::Rect,
        style::Style,
        widgets::{Clear, Paragraph, Wrap},
        Frame,
    },
    state::{State, StateValue},
};

use crate::{attr, msg::ConnectView, msg::Msg, theme::colors};

use super::dialog::{dialog_block, dialog_inner_area};

#[derive(Debug)]
pub struct ConnectDialog {
    props: Props,
    view: Option<ConnectView>,
    active: bool,
}

impl ConnectDialog {
    pub fn new() -> Self {
        Self {
            props: Props::default(),
            view: None,
            active: false,
        }
    }

    pub fn show(&mut self, view: ConnectView) {
        self.view = Some(view);
        self.active = true;
    }

    /// 状态更新：url 为空时保留已有链接，只刷新 status/detail
    pub fn update(&mut self, view: ConnectView) {
        if view.url.is_empty() {
            if let Some(v) = &mut self.view {
                v.status = view.status;
                v.detail = view.detail;
            }
        } else {
            self.view = Some(view);
        }
    }

    pub const fn hide(&mut self) {
        self.active = false;
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }

    fn render_dialog(&self, frame: &mut Frame, area: Rect) {
        let Some(view) = &self.view else { return };
        let dialog_width = area.width.min(72);
        let platform = match view.platform.as_str() {
            "weixin" => "WeChat",
            _ => "Feishu",
        };
        let title = format!("Connect {platform} Channel");
        let status_line = match view.status.as_str() {
            "waiting" => match &view.detail {
                Some(d) => format!("Waiting for QR scan authorization… ({d})"),
                None => "Waiting for QR scan authorization…".to_string(),
            },
            "success" => "✅ Connected. daemon restarting to apply config…".to_string(),
            "restarting" => {
                "🔄 daemon restarting (connect likely succeeded) — reconnect to verify".to_string()
            }
            "need_verify_code" => format!(
                "🔐 {}",
                view.detail
                    .as_deref()
                    .unwrap_or("verification code required")
            ),
            "expired" => "❌ QR expired — run /channel connect again".to_string(),
            "pending_apply" => format!(
                "⏳ Authorized; writing credentials failed (retrying): {}",
                view.detail.as_deref().unwrap_or("")
            ),
            "failed" => format!(
                "❌ Connect failed: {}",
                view.detail.as_deref().unwrap_or("")
            ),
            _ => view.status.clone(),
        };
        let hint = match view.platform.as_str() {
            "weixin" => {
                "Scan this link as a QR code with WeChat (TUI can't draw it — \
                 `yomi channel connect weixin --qr-png /tmp/qr.png` gives you a PNG):"
            }
            _ => "Open this link in the Feishu mobile app to connect (bot auto-created):",
        };
        let content = format!(
            "{hint}\n\n  {}\n\n{}\n\nPress q to close",
            view.url, status_line
        );
        // 高度按内容折行算：微信的提示与 liteapp 链接都长，固定 11 行会把
        // 「该怎么做」那几行截掉。
        let inner_width = usize::from(dialog_width.saturating_sub(2)).max(1);
        let lines: usize = content
            .lines()
            .map(|line| {
                let width = line.chars().count();
                if width == 0 {
                    1
                } else {
                    width.div_ceil(inner_width)
                }
            })
            .sum();
        let wanted = u16::try_from(lines).unwrap_or(u16::MAX).saturating_add(2);
        let dialog_height = wanted.max(11).min(area.height.saturating_sub(2));
        let dialog_area = Rect {
            x: area.x + (area.width.saturating_sub(dialog_width)) / 2,
            y: area.y + (area.height.saturating_sub(dialog_height)) / 2,
            width: dialog_width,
            height: dialog_height,
        };
        frame.render_widget(Clear, dialog_area);
        let block = dialog_block(&title);
        let inner = dialog_inner_area(dialog_area);
        let para = Paragraph::new(content)
            .style(Style::default().fg(colors::text_primary()))
            .wrap(Wrap { trim: false });
        frame.render_widget(para, inner);
        frame.render_widget(block, dialog_area);
    }
}

impl Default for ConnectDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for ConnectDialog {
    fn view(&mut self, frame: &mut Frame, area: Rect) {
        if self.active {
            self.render_dialog(frame, area);
        }
    }

    fn query(&self, attr: Attribute) -> Option<QueryResult<'_>> {
        self.props.get(attr).map(|v| v.into())
    }

    fn attr(&mut self, attr: Attribute, value: AttrValue) {
        match attr {
            Attribute::Custom(attr::DIALOG_SHOW) => {
                if let AttrValue::Payload(payload) = value {
                    if let Some(any_ref) = payload.as_any() {
                        if let Some(view) = any_ref.downcast_ref::<ConnectView>() {
                            if self.active {
                                self.update(view.clone());
                            } else {
                                self.show(view.clone());
                            }
                        }
                    }
                }
            }
            Attribute::Custom(attr::DIALOG_HIDE) => self.hide(),
            _ => self.props.set(attr, value),
        }
    }

    fn state(&self) -> State {
        if self.active {
            State::Single(StateValue::String("active".to_string()))
        } else {
            State::None
        }
    }

    fn perform(&mut self, cmd: Cmd) -> CmdResult {
        if !self.active {
            return CmdResult::NoChange;
        }
        match cmd {
            Cmd::Cancel => {
                self.hide();
                CmdResult::Submit(State::None)
            }
            _ => CmdResult::NoChange,
        }
    }
}

impl AppComponent<Msg, crate::msg::UserEvent> for ConnectDialog {
    fn on(&mut self, ev: &Event<crate::msg::UserEvent>) -> Option<Msg> {
        use tuirealm::event::{Key, KeyEvent, KeyModifiers};
        if !self.active {
            return None;
        }
        match *ev {
            Event::Keyboard(
                KeyEvent {
                    code: Key::Char('q') | Key::Esc,
                    modifiers: KeyModifiers::NONE,
                }
                | KeyEvent {
                    code: Key::Char('c'),
                    modifiers: KeyModifiers::CONTROL,
                },
            ) => {
                self.hide();
                Some(Msg::CloseConnectDialog)
            }
            _ => None,
        }
    }
}
