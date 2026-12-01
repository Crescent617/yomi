//! 授权绑定弹窗（/channels）：展示绑定链接与轮询状态，Esc 返回渠道面板。

use tuirealm::{
    command::{Cmd, CmdResult},
    component::{AppComponent, Component},
    event::Event,
    props::{AttrValue, Attribute, Props, QueryResult},
    ratatui::{
        layout::Rect,
        style::Style,
        text::Line,
        widgets::{Clear, Paragraph},
        Frame,
    },
    state::{State, StateValue},
};

use crate::{
    attr,
    msg::{BindView, Msg},
    theme::colors,
};

use super::dialog::{dialog_block, dialog_inner_area};

#[derive(Debug)]
pub struct BindDialog {
    props: Props,
    view: Option<BindView>,
    active: bool,
}

impl BindDialog {
    pub fn new() -> Self {
        Self {
            props: Props::default(),
            view: None,
            active: false,
        }
    }

    pub fn show(&mut self, view: BindView) {
        self.view = Some(view);
        self.active = true;
    }

    /// 状态更新：url 为空时保留已有链接与通道名，只刷新 status/detail
    pub fn update(&mut self, view: BindView) {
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
        let max_height = area.height.saturating_sub(2);
        // dialog_inner_area 水平各留 1：内容预算宽度
        let inner_width = (dialog_width.saturating_sub(2) as usize).max(20);

        let status_line = match view.status.as_str() {
            "waiting" => match &view.detail {
                Some(d) => format!("Waiting for authorization… ({d})"),
                None => "Waiting for authorization…".to_string(),
            },
            "success" => "✅ Bound. daemon restarting to apply config…".to_string(),
            "restarting" => {
                "🔄 daemon restarting (bind likely succeeded) — reconnect to verify".to_string()
            }
            "expired" => "❌ Link expired — run /channels again".to_string(),
            "pending_apply" => format!(
                "⏳ Authorized; writing credentials failed (retrying): {}",
                view.detail.as_deref().unwrap_or("")
            ),
            "failed" => format!("❌ Bind failed: {}", view.detail.as_deref().unwrap_or("")),
            _ => view.status.clone(),
        };

        // 按内宽折行（Paragraph 无 wrap，长行会被裁剪）
        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(
            "Open this link in your browser to authorize (bot auto-created):",
        ));
        if !view.channel_name.is_empty() {
            lines.push(
                Line::from(format!("will be saved as: {}", view.channel_name))
                    .style(Style::default().fg(colors::text_muted())),
            );
        }
        lines.push(Line::from(""));
        // 行首缩进 2 列，chunk 预算要相应减 2，否则每行末 2 列被裁。
        for chunk in chunk_str(&view.url, inner_width.saturating_sub(2)) {
            lines.push(Line::from(format!("  {chunk}")));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(status_line));
        lines.push(Line::from(""));
        lines.push(
            Line::from("[c] copy link   Esc back").style(Style::default().fg(colors::text_muted())),
        );

        let dialog_height = (lines.len() as u16 + 2).min(max_height);
        let dialog_area = Rect {
            x: area.x + (area.width.saturating_sub(dialog_width)) / 2,
            y: area.y + (area.height.saturating_sub(dialog_height)) / 2,
            width: dialog_width,
            height: dialog_height,
        };
        frame.render_widget(Clear, dialog_area);
        let block = dialog_block("Bind Feishu Channel");
        let inner = dialog_inner_area(dialog_area);
        let para = Paragraph::new(lines).style(Style::default().fg(colors::text_primary()));
        frame.render_widget(para, inner);
        frame.render_widget(block, dialog_area);
    }
}

impl Default for BindDialog {
    fn default() -> Self {
        Self::new()
    }
}

/// 按字符数硬折行。URL 通常全是 ASCII，但按 char 边界切才能保证
/// 多字节字符不被 `from_utf8_lossy` 切成替换字符。
fn chunk_str(s: &str, width: usize) -> Vec<String> {
    if s.is_empty() {
        return vec![String::new()];
    }
    let width = width.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in s.chars() {
        if count == width {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
#[path = "bind_dialog_test.rs"]
mod tests;

impl Component for BindDialog {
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
                        if let Some(view) = any_ref.downcast_ref::<BindView>() {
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

impl AppComponent<Msg, crate::msg::UserEvent> for BindDialog {
    fn on(&mut self, ev: &Event<crate::msg::UserEvent>) -> Option<Msg> {
        use tuirealm::event::{Key, KeyEvent, KeyModifiers};
        if !self.active {
            return None;
        }
        match *ev {
            // c：复制绑定链接到剪贴板（结果由 app 弹 notification）
            Event::Keyboard(KeyEvent {
                code: Key::Char('c'),
                modifiers: KeyModifiers::NONE,
            }) => {
                if let Some(view) = &self.view {
                    if !view.url.is_empty() {
                        return Some(Msg::CopyText(view.url.clone()));
                    }
                }
                None
            }
            Event::Keyboard(
                KeyEvent {
                    code: Key::Esc,
                    modifiers: KeyModifiers::NONE,
                }
                | KeyEvent {
                    code: Key::Char('c'),
                    modifiers: KeyModifiers::CONTROL,
                },
            ) => {
                self.hide();
                Some(Msg::CloseBindDialog)
            }
            _ => None,
        }
    }
}
