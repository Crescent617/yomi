//! 渠道管理面板（/channels）：列出 `[[channels]]` 配置级条目，
//! 支持新增（a → 命名 → 授权链接）、删除（d → 行内确认）、换绑（r → 同名
//! force 重绑）、查看明细与报错（Enter/e）。授权流程本身仍由 `BindDialog`
//! 承担——面板确认名字后关闭自己并发出 `CommandBind`。
//!
//! 面板打开期间每 3s（30 个 Tick）发出一次 `ChannelManagerRefresh`，
//! 新数据经 `DIALOG_SHOW` 原地合并，保留当前选中行与面板模式。

use tuirealm::{
    command::{Cmd, CmdResult},
    component::{AppComponent, Component},
    event::Event,
    props::{AttrValue, Attribute, Props, QueryResult},
    ratatui::{
        layout::Rect,
        style::{Modifier, Style},
        text::{Line, Span},
        widgets::{Clear, Paragraph, Wrap},
        Frame,
    },
    state::{State, StateValue},
};

use crate::{
    attr,
    msg::{ChannelEntry, ChannelManagerView, Msg},
    theme::colors,
};

use super::dialog::{dialog_block, dialog_inner_area};

#[cfg(test)]
#[path = "channel_manager_dialog_test.rs"]
mod tests;

/// 状态自动刷新间隔（Tick = 100ms，30 tick ≈ 3s）。
const REFRESH_TICKS: u8 = 30;

/// 面板内状态机。Busy 锁定列表（删除已提交、等待 daemon 重启断连）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    List,
    /// 命名输入（预填建议名）；内容为当前输入串。
    Naming(String),
    /// 行内删除确认（目标为选中行）。
    ConfirmDelete,
    /// 行内换绑确认（目标为选中行）。
    ConfirmRebind,
    /// 选中渠道的明细与最近报错。
    Detail,
    /// 删除执行中（锁定按键）。
    Busy,
}

#[derive(Debug)]
pub struct ChannelManagerDialog {
    props: Props,
    entries: Vec<ChannelEntry>,
    suggested_name: String,
    selected: usize,
    mode: Mode,
    /// 删除失败等错误行（`accent_error`）；下次操作前清除。
    error: Option<String>,
    tick_count: u8,
    active: bool,
}

impl ChannelManagerDialog {
    pub fn new() -> Self {
        Self {
            props: Props::default(),
            entries: Vec::new(),
            suggested_name: String::new(),
            selected: 0,
            mode: Mode::List,
            error: None,
            tick_count: 0,
            active: false,
        }
    }

    fn show(&mut self, view: ChannelManagerView) {
        self.entries = view.entries;
        self.suggested_name = view.suggested_name;
        self.selected = 0;
        self.mode = Mode::List;
        self.error = None;
        self.tick_count = 0;
        self.active = true;
    }

    /// 定时刷新原地合并：按名字保留选中行（外部增删导致列表位移时选中
    /// 不漂到别的渠道上）与模式；若选中渠道已被外部移除，收敛选中下标
    /// 并退回列表态，避免明细/确认指向不存在的渠道。
    fn refresh(&mut self, view: ChannelManagerView) {
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.entries = view.entries;
        self.suggested_name = view.suggested_name;
        if self.entries.is_empty() {
            self.selected = 0;
            if !matches!(self.mode, Mode::Naming(_) | Mode::Busy) {
                self.mode = Mode::List;
            }
            return;
        }
        self.selected = selected_name
            .and_then(|name| self.entries.iter().position(|e| e.name == name))
            .unwrap_or_else(|| self.selected.min(self.entries.len() - 1));
    }

    fn hide(&mut self) {
        self.active = false;
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }

    fn selected_entry(&self) -> Option<&ChannelEntry> {
        self.entries.get(self.selected)
    }

    fn status_style(status: &str) -> Style {
        match status {
            "online" => Style::default().fg(colors::accent_success()),
            "connecting" => Style::default().fg(colors::accent_warning()),
            "error" => Style::default().fg(colors::accent_error()),
            _ => Style::default().fg(colors::text_muted()),
        }
    }

    fn render_dialog(&self, frame: &mut Frame, area: Rect) {
        let dialog_width = area.width.min(76);
        let inner_width = (dialog_width.saturating_sub(2) as usize).max(1);
        let (title, lines) = if self.mode == Mode::Detail {
            if let Some(e) = self.selected_entry() {
                (format!("Channel: {}", e.name), Self::detail_lines(e))
            } else {
                ("Manage Channels".to_string(), self.list_lines())
            }
        } else {
            ("Manage Channels".to_string(), self.list_lines())
        };

        // 高度按折行后的实际行数估算（Wrap 会把超宽行折多行）：定高会把
        // 长 last_error 的尾巴和键位提示裁掉。
        let max_height = area.height.saturating_sub(2);
        let dialog_height = if self.mode == Mode::Detail && self.selected_entry().is_some() {
            let rows: usize = lines
                .iter()
                .map(|l| l.width().max(1).div_ceil(inner_width))
                .sum();
            (rows as u16 + 2).min(max_height)
        } else {
            // 上下边框 2 + 列表（至少 1 行空态）+ 空行 1 + 底行 1 + 余量 1
            let rows = self.entries.len().max(1) as u16;
            (rows + 5).min(max_height)
        };
        let dialog_area = Rect {
            x: area.x + (area.width.saturating_sub(dialog_width)) / 2,
            y: area.y + (area.height.saturating_sub(dialog_height)) / 2,
            width: dialog_width,
            height: dialog_height,
        };
        frame.render_widget(Clear, dialog_area);
        let inner = dialog_inner_area(dialog_area);

        let para = Paragraph::new(lines).wrap(Wrap { trim: false });
        frame.render_widget(para, inner);
        frame.render_widget(dialog_block(&title), dialog_area);
    }

    fn detail_lines(e: &ChannelEntry) -> Vec<Line<'static>> {
        let label = |k: &str, v: String| {
            Line::from(vec![
                Span::styled(
                    format!("{k:<11}"),
                    Style::default().fg(colors::text_muted()),
                ),
                Span::styled(v, Style::default().fg(colors::text_primary())),
            ])
        };
        let mut lines = vec![
            Line::from(vec![
                Span::styled(
                    format!("{:<11}", "status:"),
                    Style::default().fg(colors::text_muted()),
                ),
                Span::styled(e.status.clone(), Self::status_style(&e.status)),
            ]),
            label("platform:", e.platform_type.clone()),
            label(
                "app_id:",
                if e.app_id.is_empty() {
                    "-".into()
                } else {
                    e.app_id.clone()
                },
            ),
            label("enabled:", e.enabled.to_string()),
            label(
                "admins:",
                if e.admin_users.is_empty() {
                    "(none)".into()
                } else {
                    e.admin_users.join(", ")
                },
            ),
            Line::from(""),
        ];
        match &e.last_error {
            Some(err) => {
                lines.push(Line::from(Span::styled(
                    "Last error:",
                    Style::default().fg(colors::accent_error()),
                )));
                lines.push(Line::from(Span::styled(
                    err.clone(),
                    Style::default().fg(colors::accent_error()),
                )));
            }
            None if e.status == "offline" => {
                lines.push(Line::from(Span::styled(
                    "Not running in this kernel — start/restart the daemon to connect.",
                    Style::default().fg(colors::text_muted()),
                )));
            }
            None if e.status == "connecting" => {
                lines.push(Line::from(Span::styled(
                    "Connecting to platform…",
                    Style::default().fg(colors::text_muted()),
                )));
            }
            None => {}
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "[Esc] back   [r]e-bind   [d]elete",
            Style::default().fg(colors::text_muted()),
        )));
        lines
    }

    fn list_lines(&self) -> Vec<Line<'static>> {
        let mut lines: Vec<Line<'static>> = Vec::new();
        if self.entries.is_empty() {
            lines.push(Line::from(Span::styled(
                "No channels configured.",
                Style::default().fg(colors::text_muted()),
            )));
            lines.push(Line::from(Span::styled(
                "Press [a] to bind one.",
                Style::default().fg(colors::text_muted()),
            )));
        } else {
            for (i, e) in self.entries.iter().enumerate() {
                let selected = i == self.selected;
                let marker = if selected { "❯ " } else { "  " };
                let name_style = if selected {
                    Style::default()
                        .fg(colors::text_primary())
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(colors::text_primary())
                };
                let status = if e.enabled {
                    e.status.as_str()
                } else {
                    "disabled"
                };
                let row = Line::from(vec![
                    Span::styled(marker.to_string(), name_style),
                    Span::styled(format!("{:<20}", e.name), name_style),
                    Span::styled(
                        format!("{:<10}", e.platform_type),
                        Style::default().fg(colors::text_muted()),
                    ),
                    Span::styled(status.to_string(), Self::status_style(status)),
                ]);
                let row = if selected {
                    row.style(Style::default().bg(colors::selected_bg()))
                } else {
                    row
                };
                lines.push(row);
            }
        }
        lines.push(Line::from(""));

        // 底行：随状态机切换（命名输入 / 确认 / Busy / 错误 / 键位提示）
        match &self.mode {
            Mode::Naming(input) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        "Channel name: ",
                        Style::default().fg(colors::text_primary()),
                    ),
                    Span::styled(
                        format!("{input}█"),
                        Style::default().fg(colors::accent_info()),
                    ),
                ]));
                lines.push(Line::from(Span::styled(
                    "edit, or Enter to accept · Esc back",
                    Style::default().fg(colors::text_muted()),
                )));
            }
            Mode::ConfirmDelete | Mode::ConfirmRebind => {
                let name = self.selected_entry().map_or("", |e| e.name.as_str());
                let (verb, hint) = if self.mode == Mode::ConfirmDelete {
                    (
                        "Delete",
                        "removes its [[channels]] block and restarts the daemon",
                    )
                } else {
                    ("Re-bind", "a new authorization overwrites its credentials")
                };
                lines.push(Line::from(Span::styled(
                    format!("{verb} {name}? [y/n]"),
                    Style::default().fg(colors::accent_warning()),
                )));
                lines.push(Line::from(Span::styled(
                    hint,
                    Style::default().fg(colors::text_muted()),
                )));
            }
            Mode::Busy => {
                let name = self.selected_entry().map_or("", |e| e.name.as_str());
                lines.push(Line::from(Span::styled(
                    format!("Removing {name}… daemon restarting"),
                    Style::default().fg(colors::accent_info()),
                )));
            }
            Mode::List | Mode::Detail => {
                if let Some(err) = &self.error {
                    lines.push(Line::from(Span::styled(
                        err.clone(),
                        Style::default().fg(colors::accent_error()),
                    )));
                }
                lines.push(Line::from(Span::styled(
                    "[a]dd  [d]elete  [r]e-bind  [e] details  [Esc] close",
                    Style::default().fg(colors::text_muted()),
                )));
            }
        }
        lines
    }

    fn move_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let len = self.entries.len() as isize;
        let cur = self.selected as isize;
        self.selected = (cur + delta).rem_euclid(len) as usize;
    }
}

impl Default for ChannelManagerDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for ChannelManagerDialog {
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
                        if let Some(view) = any_ref.downcast_ref::<ChannelManagerView>() {
                            if self.active {
                                self.refresh(view.clone());
                            } else {
                                self.show(view.clone());
                            }
                        }
                    }
                }
            }
            Attribute::Custom(attr::DIALOG_HIDE) => self.hide(),
            Attribute::Custom(attr::CHANNEL_MANAGER_ERROR) => {
                if let AttrValue::Payload(payload) = value {
                    if let Some(any_ref) = payload.as_any() {
                        if let Some(err) = any_ref.downcast_ref::<String>() {
                            // 删除失败：解锁列表并亮错误行
                            self.mode = Mode::List;
                            self.error = Some(err.clone());
                        }
                    }
                }
            }
            Attribute::Custom(attr::CHANNEL_MANAGER_LOAD_FAILED) => {
                if let AttrValue::Payload(payload) = value {
                    if let Some(any_ref) = payload.as_any() {
                        if let Some(err) = any_ref.downcast_ref::<String>() {
                            // 首次加载失败：面板还没开过，带错误行开出来
                            // （只发 toast 的话用户对着输入框无所适从）；
                            // 刷新失败：保留现有列表，叠加错误行。
                            if !self.active {
                                self.entries.clear();
                                self.mode = Mode::List;
                                self.active = true;
                            }
                            self.error = Some(err.clone());
                        }
                    }
                }
            }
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

impl AppComponent<Msg, crate::msg::UserEvent> for ChannelManagerDialog {
    fn on(&mut self, ev: &Event<crate::msg::UserEvent>) -> Option<Msg> {
        use tuirealm::event::{Key, KeyEvent, KeyModifiers};
        if !self.active {
            return None;
        }
        if matches!(ev, Event::Tick) {
            // 命名输入与删除在途期间不刷新，避免打断输入或 Busy 状态
            if matches!(self.mode, Mode::Naming(_) | Mode::Busy) {
                return None;
            }
            self.tick_count = self.tick_count.saturating_add(1);
            if self.tick_count >= REFRESH_TICKS {
                self.tick_count = 0;
                return Some(Msg::ChannelManagerRefresh);
            }
            return None;
        }
        let Event::Keyboard(key) = ev else {
            return None;
        };

        // 命名模式需要可变编辑输入串，单独提前处理
        if let Mode::Naming(input) = &mut self.mode {
            match key {
                KeyEvent {
                    code: Key::Esc,
                    modifiers: KeyModifiers::NONE,
                } => {
                    self.mode = Mode::List;
                    return Some(Msg::Redraw);
                }
                KeyEvent {
                    code: Key::Enter,
                    modifiers: KeyModifiers::NONE,
                } => {
                    let name = input.trim().to_string();
                    self.hide();
                    // 空串回退自动编号（与 kernel 缺省解析一致）
                    return Some(Msg::CommandBind {
                        name: if name.is_empty() { None } else { Some(name) },
                        force: false,
                    });
                }
                KeyEvent {
                    code: Key::Backspace,
                    modifiers: KeyModifiers::NONE,
                } => {
                    input.pop();
                    return Some(Msg::Redraw);
                }
                KeyEvent {
                    code: Key::Char(c),
                    modifiers: KeyModifiers::NONE | KeyModifiers::SHIFT,
                } => {
                    // 轻量过滤：与 kernel valid_channel_name 同字符集，
                    // 权威校验仍在 begin（重名/非法会在授权弹窗报错）。
                    if (c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
                        && input.len() < 32
                    {
                        input.push(*c);
                        return Some(Msg::Redraw);
                    }
                    return None;
                }
                _ => return None,
            }
        }

        match &self.mode {
            Mode::List => match key {
                KeyEvent {
                    code: Key::Esc,
                    modifiers: KeyModifiers::NONE,
                }
                | KeyEvent {
                    code: Key::Char('c'),
                    modifiers: KeyModifiers::CONTROL,
                } => {
                    self.hide();
                    Some(Msg::CloseChannelManager)
                }
                KeyEvent {
                    code: Key::Char('j') | Key::Down,
                    ..
                } => {
                    self.move_selection(1);
                    Some(Msg::Redraw)
                }
                KeyEvent {
                    code: Key::Char('k') | Key::Up,
                    ..
                } => {
                    self.move_selection(-1);
                    Some(Msg::Redraw)
                }
                KeyEvent {
                    code: Key::Char('a'),
                    modifiers: KeyModifiers::NONE,
                } => {
                    self.error = None;
                    self.mode = Mode::Naming(self.suggested_name.clone());
                    Some(Msg::Redraw)
                }
                KeyEvent {
                    code: Key::Char(c @ ('d' | 'r')),
                    modifiers: KeyModifiers::NONE,
                } => {
                    if self.selected_entry().is_some() {
                        self.error = None;
                        self.mode = if *c == 'd' {
                            Mode::ConfirmDelete
                        } else {
                            Mode::ConfirmRebind
                        };
                        Some(Msg::Redraw)
                    } else {
                        None
                    }
                }
                KeyEvent {
                    code: Key::Char('e') | Key::Enter,
                    modifiers: KeyModifiers::NONE,
                } => {
                    if self.selected_entry().is_some() {
                        self.mode = Mode::Detail;
                        Some(Msg::Redraw)
                    } else {
                        None
                    }
                }
                _ => None,
            },
            Mode::Detail => match key {
                KeyEvent {
                    code: Key::Char('e') | Key::Esc | Key::Enter,
                    modifiers: KeyModifiers::NONE,
                } => {
                    self.mode = Mode::List;
                    Some(Msg::Redraw)
                }
                KeyEvent {
                    code: Key::Char('c'),
                    modifiers: KeyModifiers::CONTROL,
                } => {
                    self.hide();
                    Some(Msg::CloseChannelManager)
                }
                KeyEvent {
                    code: Key::Char(c @ ('d' | 'r')),
                    modifiers: KeyModifiers::NONE,
                } => {
                    self.mode = if *c == 'd' {
                        Mode::ConfirmDelete
                    } else {
                        Mode::ConfirmRebind
                    };
                    Some(Msg::Redraw)
                }
                _ => None,
            },
            // Naming 已在上方提前处理。Busy 只锁操作键——删除在途（daemon
            // 重启断连可能拖到超时）时允许 Esc/Ctrl-C 关面板，结果随后续
            // 通知到达。
            Mode::Naming(_) => None,
            Mode::Busy => match key {
                KeyEvent {
                    code: Key::Esc,
                    modifiers: KeyModifiers::NONE,
                }
                | KeyEvent {
                    code: Key::Char('c'),
                    modifiers: KeyModifiers::CONTROL,
                } => {
                    self.hide();
                    Some(Msg::CloseChannelManager)
                }
                _ => None,
            },
            Mode::ConfirmDelete | Mode::ConfirmRebind => {
                let is_delete = self.mode == Mode::ConfirmDelete;
                if let KeyEvent {
                    code: Key::Char('y'),
                    modifiers: KeyModifiers::NONE,
                } = key
                {
                    if let Some(e) = self.selected_entry() {
                        let name = e.name.clone();
                        if is_delete {
                            self.mode = Mode::Busy;
                            return Some(Msg::ChannelManagerRemove(name));
                        }
                        self.hide();
                        return Some(Msg::CommandBind {
                            name: Some(name),
                            force: true,
                        });
                    }
                }
                self.mode = Mode::List;
                Some(Msg::Redraw)
            }
        }
    }
}
