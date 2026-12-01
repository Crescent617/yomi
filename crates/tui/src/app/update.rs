//! Update method for handling messages

use tuirealm::{
    props::{AttrValue, Attribute},
    state::{State, StateValue},
    terminal::TerminalAdapter,
};

use std::sync::Arc;

use crate::{
    attr,
    components::{default_help_sections, info_bar::Notification, PickerItem},
    id::Id,
    msg::Msg,
};
use kernel::client::KernelApi;
use kernel::event::Command;
use kernel::permission::Level;

use super::types::{AppMode, Model};

/// `400000` → `"400k"`（非整千保留一位小数）——/ctx 展示用。
fn fmt_k(t: u32) -> String {
    if t % 1000 == 0 {
        format!("{}k", t / 1000)
    } else {
        format!("{:.1}k", f64::from(t) / 1000.0)
    }
}

impl Model {
    pub async fn update(&mut self, msg: Option<Msg>) -> Option<Msg> {
        if let Some(msg) = msg {
            self.state.should_redraw = true;

            match msg {
                // Every user submission wraps its raw text here for history.
                // We save the text and then forward to the actual message.
                Msg::InputEntry(raw, inner) => {
                    if !raw.trim().is_empty() {
                        self.input_history.retain(|h| h != &raw);
                        self.input_history.push(raw.clone());
                        self.new_history_entries.retain(|h| h != &raw);
                        self.new_history_entries.push(raw);

                        let limit = crate::INPUT_HISTORY_LIMIT;
                        if self.input_history.len() > limit {
                            self.input_history = self
                                .input_history
                                .split_off(self.input_history.len() - limit / 2);
                        }
                        if self.new_history_entries.len() > limit {
                            self.new_history_entries = self
                                .new_history_entries
                                .split_off(self.new_history_entries.len() - limit / 2);
                        }

                        let _ = self.init_input_history();
                    }
                    Box::pin(self.update(Some(*inner))).await
                }
                Msg::Quit => {
                    self.state.quit = true;
                    None
                }
                // Ignore input-related messages in Browse mode
                Msg::InputSubmit(blocks) => {
                    if self.mode == AppMode::Browse {
                        return None;
                    }

                    // Check if we're currently streaming
                    if self.state.is_streaming {
                        // Queue into the kernel mailbox (single-slot
                        // overwrite semantics preserved).
                        self.queue_for_idle(blocks);
                    } else if let Err(e) = self.input_tx.try_send(blocks) {
                        tracing::warn!("Failed to send input: {}", e);
                        self.show_notification(&Notification::error(
                            "Failed to send message. Session may be disconnected.",
                            5000,
                        ));
                    }
                    None
                }
                Msg::InputEnterEmpty => {
                    // "Enter again" gesture: empty input steers the queued message
                    if !self.mailbox.queue.is_empty() {
                        self.steer_queued_message();
                    }
                    None
                }
                // Scrolling - works in both modes
                Msg::ScrollUp => {
                    let amount = if self.mode == AppMode::Browse { 1 } else { 3 };
                    let _ = self.app.attr(
                        &Id::ChatView,
                        Attribute::Custom(attr::SCROLL_UP),
                        AttrValue::Number(amount as isize),
                    );
                    None
                }
                Msg::ScrollDown => {
                    let amount = if self.mode == AppMode::Browse { 1 } else { 3 };
                    let _ = self.app.attr(
                        &Id::ChatView,
                        Attribute::Custom(attr::SCROLL_DOWN),
                        AttrValue::Number(amount as isize),
                    );
                    None
                }
                Msg::InputChanged(_) => {
                    // Ignore input changes in Browse mode
                    if self.mode == AppMode::Browse {
                        return None;
                    }
                    // Note: InputChanged is sent by InputComponent but doesn't need special handling here
                    // It's mainly used for tracking input state if needed
                    None
                }
                Msg::CancelRequest => {
                    let _ = self.ctrl_tx.try_send(Command::Cancel);
                    None
                }
                Msg::RecallQueuedMessage => {
                    self.recall_queued_message();
                    None
                }
                Msg::SteerQueuedMessage => {
                    self.steer_queued_message();
                    None
                }
                Msg::MailboxUpdated(snapshot) => {
                    self.apply_mailbox(snapshot);
                    None
                }
                Msg::Redraw => {
                    self.state.should_redraw = true;
                    None
                }
                Msg::Notification(msg) => {
                    self.show_notification(&msg);
                    None
                }
                // Mode switching
                Msg::ToggleBrowseMode => {
                    match self.mode {
                        AppMode::Normal => {
                            // Enter browse mode
                            self.mode = AppMode::Browse;
                            // Update status bar to show BROWSE mode
                            let _ = self.app.attr(
                                &Id::StatusBar,
                                Attribute::Custom(attr::SET_MODE),
                                AttrValue::Number(1),
                            );
                            // Update input box mode so it knows to use browse shortcuts
                            let _ = self.app.attr(
                                &Id::InputBox,
                                Attribute::Custom(attr::MODE),
                                AttrValue::Number(1),
                            );
                            // Show browse mode shortcuts in info bar
                            self.show_notification(&Notification::info(
                                "Browse: j/k scroll · u/d page · g/G top/bottom · C-e expand · q/C-o exit",
                                0,
                            ));
                            // Scroll progress will be updated in view() on next redraw
                        }
                        AppMode::Browse => {
                            // Exit browse mode
                            self.mode = AppMode::Normal;
                            // Collapse all blocks
                            let _ = self.app.attr(
                                &Id::ChatView,
                                Attribute::Custom(attr::COLLAPSE_ALL),
                                AttrValue::Flag(true),
                            );
                            // Update status bar to show NORMAL mode
                            let _ = self.app.attr(
                                &Id::StatusBar,
                                Attribute::Custom(attr::SET_MODE),
                                AttrValue::Number(0),
                            );
                            // Update input box mode so it uses normal text input
                            let _ = self.app.attr(
                                &Id::InputBox,
                                Attribute::Custom(attr::MODE),
                                AttrValue::Number(0),
                            );
                            // Clear scroll progress (restore context usage display)
                            let _ = self.app.attr(
                                &Id::StatusBar,
                                Attribute::Custom(attr::CLEAR_SCROLL_PROGRESS),
                                AttrValue::Flag(true),
                            );
                            // Clear browse mode notification
                            let _ = self.app.attr(
                                &Id::InfoBar,
                                Attribute::Custom(attr::CLEAR_NOTIFICATION),
                                AttrValue::Flag(true),
                            );
                        }
                    }
                    None
                }
                Msg::PageHalfUp => {
                    let height = self
                        .terminal
                        .raw()
                        .size()
                        .map_or(20, |s| (s.height / 2) as usize);
                    let _ = self.app.attr(
                        &Id::ChatView,
                        Attribute::Custom(attr::PAGE_UP),
                        AttrValue::Number(height as isize),
                    );
                    None
                }
                Msg::PageHalfDown => {
                    let height = self
                        .terminal
                        .raw()
                        .size()
                        .map_or(20, |s| (s.height / 2) as usize);
                    let _ = self.app.attr(
                        &Id::ChatView,
                        Attribute::Custom(attr::PAGE_DOWN),
                        AttrValue::Number(height as isize),
                    );
                    None
                }
                Msg::GoToTop => {
                    let _ = self.app.attr(
                        &Id::ChatView,
                        Attribute::Custom(attr::SCROLL_TO_TOP),
                        AttrValue::Flag(true),
                    );
                    None
                }
                Msg::GoToBottom => {
                    let _ = self.app.attr(
                        &Id::ChatView,
                        Attribute::Custom(attr::SCROLL_TO_BOTTOM),
                        AttrValue::Flag(true),
                    );
                    None
                }
                Msg::ToggleExpandAll => {
                    let _ = self.app.attr(
                        &Id::ChatView,
                        Attribute::Custom(attr::TOGGLE_EXPAND_ALL),
                        AttrValue::Flag(true),
                    );
                    None
                }
                Msg::DialogSelected(idx) => {
                    // Priority: ask_user > permission request
                    if self.pending_ask_user.is_some() {
                        let answer =
                            self.pending_ask_user
                                .as_ref()
                                .and_then(|(_, _, questions, _)| {
                                    questions.front().and_then(|q| {
                                        q.options.get(idx).map(|opt| opt.label.clone())
                                    })
                                });
                        self.advance_ask_user(answer);
                    } else if let Some((req_id, session_id)) = self.pending_permission.take() {
                        let (approved, remember) = match idx {
                            0 => (true, false), // Approve once
                            1 => (true, true),  // Always approve this tool
                            3 => {
                                // YOLO mode - enable Dangerous level
                                self.permission_level = Level::Dangerous;
                                // Update status bar to show YOLO
                                let _ = self.app.attr(
                                    &Id::StatusBar,
                                    Attribute::Custom(attr::SET_PERMISSION_LEVEL),
                                    AttrValue::Number(2),
                                );
                                // Show notification
                                self.show_notification(&Notification::info(
                                    "YOLO mode enabled - all tools will be auto-approved",
                                    5000,
                                ));
                                // Send command to kernel to update permission level
                                let _ = self.ctrl_tx.try_send(Command::SetLevel(Level::Dangerous));
                                (true, false)
                            }
                            _ => (false, false), // Deny
                        };
                        let coord = Arc::clone(&self.kernel);
                        let sid = kernel::types::SessionId::from(session_id);
                        tokio::spawn(async move {
                            if let Err(e) = coord
                                .send_permission_response(&sid, &req_id, approved, remember)
                                .await
                            {
                                tracing::error!("Failed to send permission response: {}", e);
                            }
                        });
                        // Return focus to input box
                        self.set_focus(&Id::InputBox);
                    } else {
                        // Dialog was closed but no pending request exists (e.g. ack arrived
                        // before the user responded). Restore focus so input doesn't get stuck.
                        self.set_focus(&Id::InputBox);
                    }
                    None
                }
                Msg::DialogCustomInput(text) => {
                    if self.pending_ask_user.is_some() {
                        self.advance_ask_user(Some(text));
                    } else {
                        // Same as DialogSelected: if the request was already acked, we still
                        // need to restore focus so the input box doesn't get stuck.
                        self.set_focus(&Id::InputBox);
                    }
                    None
                }
                Msg::DialogCancelled => {
                    // Priority: ask_user > permission request
                    if self.pending_ask_user.is_some() {
                        self.cancel_ask_user();
                    } else if let Some((req_id, session_id)) = self.pending_permission.take() {
                        let coord = Arc::clone(&self.kernel);
                        let sid = kernel::types::SessionId::from(session_id);
                        tokio::spawn(async move {
                            if let Err(e) = coord
                                .send_permission_response(&sid, &req_id, false, false)
                                .await
                            {
                                tracing::error!("Failed to send permission deny response: {}", e);
                            }
                        });
                        // Return focus to input box
                        self.set_focus(&Id::InputBox);
                    }
                    None
                }
                // Slash commands
                Msg::CommandNew => {
                    // Signal that a new session should be created
                    self.state.should_create_new_session = true;
                    self.state.quit = true;
                    None
                }
                Msg::CommandFork => {
                    // Fork current session and switch to the new one
                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    let sid = kernel::types::SessionId::from(self.session_id.clone());
                    let level = self.permission_level;
                    tokio::spawn(async move {
                        let msg = match coord.fork_session(&sid, level).await {
                            Ok(new_id) => Msg::SessionSelected(new_id.0.to_string()),
                            Err(e) => Msg::Notification(Notification::error(
                                format!("Fork failed: {e}"),
                                5000,
                            )),
                        };
                        if let Err(e) = tx.send(msg) {
                            tracing::debug!("cmd channel closed, dropping async result: {e}");
                        }
                    });
                    None
                }
                Msg::CommandContinue => {
                    let _ = self.ctrl_tx.try_send(Command::Continue);
                    self.show_notification(&Notification::info("Agent continuing...", 3000));
                    None
                }
                Msg::CommandTodos => {
                    // Toggle todo list visibility
                    let _ = self.app.attr(
                        &Id::TodoList,
                        Attribute::Custom(attr::TOGGLE_TODOS),
                        AttrValue::Flag(true),
                    );
                    None
                }
                Msg::CommandYolo => {
                    // Toggle YOLO mode via command
                    Box::pin(self.update(Some(Msg::ToggleYoloMode))).await
                }
                Msg::ToggleYoloMode => {
                    // Toggle between Safe and Dangerous permission levels
                    let new_level = if self.permission_level == Level::Dangerous {
                        Level::Safe
                    } else {
                        Level::Dangerous
                    };
                    self.permission_level = new_level;

                    // Update status bar
                    let level_num = match new_level {
                        Level::Safe => 0,
                        Level::Caution => 1,
                        Level::Dangerous => 2,
                    };
                    let _ = self.app.attr(
                        &Id::StatusBar,
                        Attribute::Custom(attr::SET_PERMISSION_LEVEL),
                        AttrValue::Number(level_num),
                    );

                    // Show status message
                    let msg = if new_level == Level::Dangerous {
                        "YOLO mode enabled - all tools will be auto-approved"
                    } else {
                        "YOLO mode disabled"
                    };
                    self.show_notification(&Notification::info(msg, 5000));

                    // Send command to kernel
                    let _ = self.ctrl_tx.try_send(Command::SetLevel(new_level));

                    None
                }
                Msg::CommandBrowse => {
                    // Toggle browse mode
                    Box::pin(self.update(Some(Msg::ToggleBrowseMode))).await
                }
                Msg::CommandCompact => {
                    // Send compact request
                    let _ = self.ctrl_tx.try_send(Command::Compact);
                    self.show_notification(&Notification::info("Compacting messages...", 3000));
                    None
                }
                Msg::CommandSteer(blocks) => {
                    let _ = self.ctrl_tx.try_send(Command::Steer { content: blocks });
                    self.show_notification(&Notification::info(
                        "Steer message queued for next step",
                        3000,
                    ));
                    None
                }
                Msg::Suspend => {
                    // Suspend process to background (Ctrl-Z)
                    self.suspend_process();
                    None
                }
                Msg::ReadClipboard => {
                    #[cfg(not(target_os = "macos"))]
                    {
                        let handle = tokio::task::spawn_blocking(|| {
                            use arboard::Clipboard;
                            Clipboard::new().ok().and_then(|mut c| c.get_text().ok())
                        });
                        self.clipboard_handle = Some(handle);
                    }
                    None
                }
                Msg::ClipboardText(text) => {
                    let _ = self.app.attr(
                        &Id::InputBox,
                        Attribute::Custom(attr::CLIPBOARD_PASTE),
                        AttrValue::String(text),
                    );
                    // Trigger InputChanged so completion updates
                    let content = match self.app.state(&Id::InputBox) {
                        Ok(State::Single(StateValue::String(c))) => c,
                        _ => String::new(),
                    };
                    Some(Msg::InputChanged(content))
                }
                Msg::CopyText(text) => {
                    // 写剪贴板是快操作（macOS/Windows 即时，Wayland
                    // data-control 非阻塞），直接同步调用
                    let result = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
                    match result {
                        Ok(()) => self
                            .show_notification(&Notification::success("copied to clipboard", 2000)),
                        Err(e) => self.show_notification(&Notification::error(
                            format!("copy failed: {e}"),
                            3000,
                        )),
                    }
                    None
                }
                // History picker messages
                Msg::ShowHistoryPicker => {
                    // Convert history to picker items (most recent first)
                    let items = self.history_items();
                    // Show the picker with history items
                    let _ = self.app.attr(
                        &Id::HistoryPicker,
                        Attribute::Custom(attr::PICKER_ITEMS),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(items))),
                    );
                    let _ = self.app.attr(
                        &Id::HistoryPicker,
                        Attribute::Custom(attr::DIALOG_SHOW),
                        AttrValue::Flag(true),
                    );
                    // Give focus to history picker
                    self.set_focus(&Id::HistoryPicker);
                    None
                }
                Msg::HistorySelected(idx_str) => {
                    // Extract the actual index from "history_{idx}"
                    if let Some(idx_part) = idx_str.strip_prefix("history_") {
                        if let Ok(idx) = idx_part.parse::<usize>() {
                            if idx < self.input_history.len() {
                                let selected_text = self.input_history[idx].clone();
                                // Set the input box content using custom attribute
                                let _ = self.app.attr(
                                    &Id::InputBox,
                                    Attribute::Custom(attr::INPUT_CONTENT),
                                    AttrValue::String(selected_text),
                                );
                            }
                        }
                    }
                    // Return focus to input box and trigger redraw
                    self.set_focus(&Id::InputBox);
                    self.state.should_redraw = true;
                    None
                }
                Msg::CloseHistoryPicker => {
                    // Return focus to input box and trigger redraw
                    self.set_focus(&Id::InputBox);
                    self.state.should_redraw = true;
                    None
                }
                // Help dialog messages
                Msg::CommandHelp => {
                    // Show help dialog with default help sections
                    let sections = default_help_sections();
                    if let Err(e) = self.app.attr(
                        &Id::HelpDialog,
                        Attribute::Custom(attr::DIALOG_SHOW),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(sections))),
                    ) {
                        tracing::warn!("Failed to show help dialog: {}", e);
                    }
                    // Give focus to help dialog so it receives keyboard events
                    self.set_focus(&Id::HelpDialog);
                    self.state.should_redraw = true;
                    None
                }
                Msg::CommandSessions => {
                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    let working_dir = self.working_dir.to_string_lossy().to_string();
                    tokio::spawn(async move {
                        let result = coord
                            .list_sessions(
                                None,
                                kernel::storage::session::SessionListScope::All,
                                None,
                                None,
                                200,
                            )
                            .await;
                        let sessions: Vec<_> = match result {
                            Ok(paginated) => paginated
                                .sessions
                                .into_iter()
                                .filter(|s| {
                                    s.working_dir.as_ref().is_some_and(|wd| wd == &working_dir)
                                })
                                .take(50)
                                .collect(),
                            Err(e) => {
                                tracing::warn!("Failed to list sessions: {e}");
                                Vec::new()
                            }
                        };

                        let items: Vec<PickerItem> = sessions
                            .into_iter()
                            .map(|s| {
                                let age_str = s.format_age();
                                let preview = s
                                    .title
                                    .unwrap_or_else(|| "(no user message)".to_string())
                                    .replace('\n', " ");
                                let id_str = s.id.0;
                                let short_id = super::types::format_short_id(&id_str);
                                let label = format!("{short_id} - {age_str}");
                                PickerItem::new(id_str, label).with_meta(preview)
                            })
                            .collect();
                        if let Err(e) = tx.send(Msg::SessionList(items)) {
                            tracing::debug!("cmd channel closed, dropping session list: {e}");
                        }
                    });
                    None
                }
                Msg::SessionList(items) => {
                    if let Err(e) = self.app.attr(
                        &Id::SessionPicker,
                        Attribute::Custom(attr::PICKER_ITEMS),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(items))),
                    ) {
                        tracing::warn!("Failed to set session picker items: {}", e);
                    }
                    if let Err(e) = self.app.attr(
                        &Id::SessionPicker,
                        Attribute::Custom(attr::DIALOG_SHOW),
                        AttrValue::Flag(true),
                    ) {
                        tracing::warn!("Failed to show session picker: {}", e);
                    }
                    self.set_focus(&Id::SessionPicker);
                    self.state.should_redraw = true;
                    None
                }
                Msg::SessionSelected(session_id) => {
                    // Hide picker and set switch target
                    let _ = self.app.attr(
                        &Id::SessionPicker,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    );
                    self.state.switch_to_session = Some(session_id);
                    self.state.quit = true;
                    None
                }
                Msg::CloseSessionPicker => {
                    // Hide session picker and return focus to input box
                    let _ = self.app.attr(
                        &Id::SessionPicker,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    );
                    self.set_focus(&Id::InputBox);
                    self.state.should_redraw = true;
                    None
                }
                Msg::CommandBind { name, force } => {
                    // 面板隐藏进入授权流程——迟到的面板加载响应不得再弹出
                    self.channel_manager_open = false;
                    self.start_bind_flow("feishu".to_string(), name, force);
                    None
                }
                Msg::CommandChannelManager => {
                    self.cancel_bind_flow();
                    self.channel_manager_open = true;
                    spawn_load_channel_manager(Arc::clone(&self.kernel), self.cmd_tx.clone());
                    None
                }
                Msg::ChannelManagerRefresh => {
                    // 面板打开期间的定时刷新：不取消在途绑定，原地更新列表
                    spawn_load_channel_manager(Arc::clone(&self.kernel), self.cmd_tx.clone());
                    None
                }
                Msg::ChannelManagerLoaded(view) => {
                    // 面板已关闭/已进入绑定流程——丢弃迟到的加载响应，
                    // 不得重新弹出并抢走焦点
                    if !self.channel_manager_open {
                        return None;
                    }
                    if let Err(e) = self.app.attr(
                        &Id::ChannelManager,
                        Attribute::Custom(attr::DIALOG_SHOW),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(view))),
                    ) {
                        tracing::warn!("Failed to show channel manager: {e}");
                    }
                    self.set_focus(&Id::ChannelManager);
                    self.state.should_redraw = true;
                    None
                }
                Msg::ChannelManagerLoadFailed(err) => {
                    if !self.channel_manager_open {
                        return None;
                    }
                    if let Err(e) = self.app.attr(
                        &Id::ChannelManager,
                        Attribute::Custom(attr::CHANNEL_MANAGER_LOAD_FAILED),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(err))),
                    ) {
                        tracing::warn!("Failed to report channel load error: {e}");
                    }
                    self.set_focus(&Id::ChannelManager);
                    self.state.should_redraw = true;
                    None
                }
                Msg::ChannelManagerRemove(name) => {
                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        match coord.channel_remove(name.clone()).await {
                            Ok(()) => {
                                // daemon 随即重启断连；面板直接关闭
                                let _ = tx.send(Msg::CloseChannelManager);
                                let _ = tx.send(Msg::Notification(Notification::info(
                                    format!("channel {name} removed — daemon restarting"),
                                    5000,
                                )));
                            }
                            Err(e) => {
                                let _ = tx.send(Msg::ChannelManagerRemoveFailed(e.to_string()));
                            }
                        }
                    });
                    None
                }
                Msg::ChannelManagerRemoveFailed(err) => {
                    // Busy 期间面板可能已被 Esc 关掉——错误行之外再补一条
                    // 通知，失败不至于无声无息。
                    if !self.channel_manager_open {
                        let _ = self.cmd_tx.send(Msg::Notification(Notification::error(
                            format!("remove channel failed: {err}"),
                            5000,
                        )));
                        return None;
                    }
                    if let Err(e) = self.app.attr(
                        &Id::ChannelManager,
                        Attribute::Custom(attr::CHANNEL_MANAGER_ERROR),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(err))),
                    ) {
                        tracing::warn!("Failed to report channel remove error: {e}");
                    }
                    self.state.should_redraw = true;
                    None
                }
                Msg::CloseChannelManager => {
                    self.channel_manager_open = false;
                    if let Err(e) = self.app.attr(
                        &Id::ChannelManager,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    ) {
                        tracing::warn!("Failed to hide channel manager: {e}");
                    }
                    self.set_focus(&Id::InputBox);
                    self.state.should_redraw = true;
                    None
                }
                Msg::BindUpdate(view) => {
                    // 无进行中的流程（弹窗已关/已取消）——丢弃迟到的轮询更新，
                    // 否则已关闭的弹窗会被重新弹出。
                    let flow = self.bind_flow.as_mut()?;
                    // 代际过滤：begin 视图会无条件覆盖 bind_id，重入前旧流程
                    // 迟到的视图不得落到新流程上。旧会话可能从未收到取消通知
                    // （重入时旧流程 bind_id 尚未回填），丢弃视图时顺手回收——
                    // cancel 幂等，已取消的会话是 no-op。
                    if view.generation != flow.generation {
                        if !view.bind_id.is_empty() {
                            let coord = Arc::clone(&self.kernel);
                            let bind_id = view.bind_id.clone();
                            tokio::spawn(async move {
                                if let Err(e) = coord.channel_bind_cancel(bind_id).await {
                                    tracing::debug!("stale bind view cancel failed: {e}");
                                }
                            });
                        }
                        return None;
                    }
                    if view.bind_id.is_empty() || !view.url.is_empty() {
                        // begin 结果视图（失败带错误 / 成功带链接）：弹出弹窗
                        if !view.bind_id.is_empty() {
                            flow.bind_id = Some(view.bind_id.clone());
                        }
                        flow.dialog_open = true;
                        if let Err(e) = self.app.attr(
                            &Id::BindDialog,
                            Attribute::Custom(attr::DIALOG_SHOW),
                            AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(view))),
                        ) {
                            tracing::warn!("Failed to show bind dialog: {e}");
                        }
                        self.set_focus(&Id::BindDialog);
                    } else {
                        // 轮询状态更新：仅当属于当前会话且弹窗可见时原地刷新；
                        // 不动焦点——绑定期间可能有权限审批等其他弹窗在工作。
                        if flow.bind_id.as_deref() != Some(view.bind_id.as_str())
                            || !flow.dialog_open
                        {
                            return None;
                        }
                        if let Err(e) = self.app.attr(
                            &Id::BindDialog,
                            Attribute::Custom(attr::DIALOG_SHOW),
                            AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(view))),
                        ) {
                            tracing::warn!("Failed to update bind dialog: {e}");
                        }
                    }
                    self.state.should_redraw = true;
                    None
                }
                Msg::CommandModels(key) => {
                    if let Some(key) = key {
                        // Direct switch: /models <key>
                        return Some(Msg::ModelSelected(key));
                    }
                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    let session_id = self.session_id.clone();
                    tokio::spawn(async move {
                        let sid = kernel::types::SessionId::from(session_id);
                        let models = match coord.list_models().await {
                            Ok(models) => models,
                            Err(e) => {
                                tracing::warn!("Failed to list models: {e}");
                                Vec::new()
                            }
                        };
                        let current = coord.get_session_model(&sid).await.unwrap_or_default();
                        let items = super::types::model_picker_items(&models, &current);
                        if let Err(e) = tx.send(Msg::ModelList(items)) {
                            tracing::debug!("cmd channel closed, dropping model list: {e}");
                        }
                    });
                    None
                }
                Msg::ModelList(items) => {
                    if items.is_empty() {
                        self.show_notification(&Notification::warn(
                            "No models configured (check [[models]] in config.toml)",
                            3000,
                        ));
                        return None;
                    }
                    if let Err(e) = self.app.attr(
                        &Id::ModelPicker,
                        Attribute::Custom(attr::PICKER_ITEMS),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(items))),
                    ) {
                        tracing::warn!("Failed to set model picker items: {}", e);
                    }
                    if let Err(e) = self.app.attr(
                        &Id::ModelPicker,
                        Attribute::Custom(attr::DIALOG_SHOW),
                        AttrValue::Flag(true),
                    ) {
                        tracing::warn!("Failed to show model picker: {}", e);
                    }
                    self.set_focus(&Id::ModelPicker);
                    self.state.should_redraw = true;
                    None
                }
                Msg::ModelSelected(key) => {
                    // Hide picker and return focus to input box
                    let _ = self.app.attr(
                        &Id::ModelPicker,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    );
                    self.set_focus(&Id::InputBox);

                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    let session_id = self.session_id.clone();
                    tokio::spawn(async move {
                        let sid = kernel::types::SessionId::from(session_id);
                        match coord.set_session_model(&sid, &key).await {
                            Ok(_pin) => {
                                // Resolve display info from local config; fall back
                                // gracefully if the key is unknown locally (e.g.
                                // remote daemon with a different config).
                                let config = crate::config();
                                let model_id = config
                                    .models
                                    .iter()
                                    .find(|m| m.name == key)
                                    .map_or_else(|| key.clone(), |m| m.model_id.clone());
                                // The status bar's window must be the session's
                                // EFFECTIVE one — a per-session override survives
                                // the switch (设计：换模型不清覆盖)。
                                let context_window =
                                    match coord.get_session_context_window(&sid).await {
                                        Ok(info) => info.effective,
                                        Err(e) => {
                                            tracing::warn!(
                                                "ctx requery after model switch failed: {e}"
                                            );
                                            config
                                                .models
                                                .iter()
                                                .find(|m| m.name == key)
                                                .map_or(0, |m| m.context_window)
                                        }
                                    };
                                let _ = tx.send(Msg::ModelSwitched {
                                    session_id: sid.0.to_string(),
                                    key,
                                    model_id,
                                    context_window,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(Msg::Notification(Notification::error(
                                    format!("Failed to switch model: {e}"),
                                    4000,
                                )));
                            }
                        }
                    });
                    None
                }
                Msg::ModelSwitched {
                    session_id,
                    key,
                    model_id,
                    context_window,
                } => {
                    // RPC 飞行中切换了 session：丢弃过期结果。
                    if session_id != self.session_id {
                        return None;
                    }
                    self.model_name.clone_from(&model_id);
                    if context_window > 0 {
                        self.context_window = context_window;
                        // 状态栏 ctx 用量同步换窗口（换模型/覆盖都即时反映，
                        // 不等下一 turn 的 TokenUsage）。
                        let usage_str = format!("{}\x00{}", self.total_tokens, context_window);
                        let _ = self.app.attr(
                            &Id::StatusBar,
                            Attribute::Custom(attr::SET_CTX_USAGE),
                            AttrValue::String(usage_str),
                        );
                    }
                    let _ = self.app.attr(
                        &Id::StatusBar,
                        Attribute::Custom(attr::SET_MODEL_NAME),
                        AttrValue::String(model_id.clone()),
                    );
                    let _ = self.app.attr(
                        &Id::Banner,
                        Attribute::Custom(attr::MODEL_NAME),
                        AttrValue::String(model_id),
                    );
                    self.show_notification(&Notification::success(
                        format!("Switched to '{key}' (takes effect next turn)"),
                        3000,
                    ));
                    self.state.should_redraw = true;
                    None
                }
                Msg::CloseModelPicker => {
                    let _ = self.app.attr(
                        &Id::ModelPicker,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    );
                    self.set_focus(&Id::InputBox);
                    self.state.should_redraw = true;
                    None
                }
                Msg::CommandCtx(arg) => {
                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    let session_id = self.session_id.clone();
                    tokio::spawn(async move {
                        let sid = kernel::types::SessionId::from(session_id);
                        let notify = |info: kernel::kernel::ContextWindowInfo| Msg::CtxUpdated {
                            session_id: sid.0.to_string(),
                            info,
                        };
                        match arg.as_deref() {
                            // 查询：生效值 + 来源 + 模型默认。
                            None => match coord.get_session_context_window(&sid).await {
                                Ok(info) => {
                                    let source = if info.override_.is_some() {
                                        "override"
                                    } else {
                                        "model default"
                                    };
                                    let _ = tx.send(Msg::Notification(Notification::info(
                                        format!(
                                            "ctx: {} ({source}; model `{}` default {})",
                                            fmt_k(info.effective),
                                            info.model_key,
                                            fmt_k(info.model_default)
                                        ),
                                        5000,
                                    )));
                                }
                                Err(e) => {
                                    let _ = tx.send(Msg::Notification(Notification::error(
                                        format!("ctx query failed: {e}"),
                                        4000,
                                    )));
                                }
                            },
                            Some(v) if v.eq_ignore_ascii_case("reset") => {
                                match coord.set_session_context_window(&sid, None).await {
                                    Ok(()) => match coord.get_session_context_window(&sid).await {
                                        Ok(info) => {
                                            let _ = tx.send(notify(info));
                                        }
                                        Err(e) => {
                                            let _ =
                                                tx.send(Msg::Notification(Notification::error(
                                                    format!("ctx requery failed: {e}"),
                                                    4000,
                                                )));
                                        }
                                    },
                                    Err(e) => {
                                        let _ = tx.send(Msg::Notification(Notification::error(
                                            format!("ctx reset failed: {e}"),
                                            4000,
                                        )));
                                    }
                                }
                            }
                            Some(v) => match kernel::utils::env::parse_number_with_unit(v) {
                                Some(tokens) if tokens > 0 => {
                                    match coord.set_session_context_window(&sid, Some(tokens)).await
                                    {
                                        Ok(()) => {
                                            match coord.get_session_context_window(&sid).await {
                                                Ok(info) => {
                                                    let _ = tx.send(notify(info));
                                                }
                                                Err(e) => {
                                                    let _ = tx.send(Msg::Notification(
                                                        Notification::error(
                                                            format!("ctx requery failed: {e}"),
                                                            4000,
                                                        ),
                                                    ));
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            let _ =
                                                tx.send(Msg::Notification(Notification::error(
                                                    format!("ctx set failed: {e}"),
                                                    4000,
                                                )));
                                        }
                                    }
                                }
                                _ => {
                                    let _ = tx.send(Msg::Notification(Notification::error(
                                        format!("invalid context window `{v}` (try 512k, 1m, or `reset`)"),
                                        4000,
                                    )));
                                }
                            },
                        }
                    });
                    None
                }
                Msg::CtxUpdated { session_id, info } => {
                    // RPC 飞行中切换了 session：丢弃过期结果。
                    if session_id != self.session_id {
                        return None;
                    }
                    self.context_window = info.effective;
                    let usage_str = format!("{}\x00{}", self.total_tokens, info.effective);
                    let _ = self.app.attr(
                        &Id::StatusBar,
                        Attribute::Custom(attr::SET_CTX_USAGE),
                        AttrValue::String(usage_str),
                    );
                    let text = match info.override_ {
                        Some(t) => {
                            format!("ctx override set: {} (takes effect next turn)", fmt_k(t))
                        }
                        None => format!(
                            "ctx override cleared: following model default ({})",
                            fmt_k(info.model_default)
                        ),
                    };
                    self.show_notification(&Notification::success(text, 3000));
                    self.state.should_redraw = true;
                    None
                }
                Msg::CommandRewind => {
                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    let session_id = self.session_id.clone();
                    tokio::spawn(async move {
                        let checkpoints = coord
                            .get_checkpoints(&kernel::types::SessionId::from(session_id))
                            .await
                            .unwrap_or_default();
                        if let Err(e) = tx.send(Msg::CheckpointList(checkpoints)) {
                            tracing::debug!("cmd channel closed, dropping checkpoint list: {e}");
                        }
                    });
                    None
                }
                Msg::CheckpointList(checkpoints) => {
                    if checkpoints.is_empty() {
                        self.show_notification(&Notification::info(
                            "No checkpoints found for this session",
                            3000,
                        ));
                        return None;
                    }

                    let items: Vec<PickerItem> = checkpoints
                        .into_iter()
                        .map(|cp| {
                            let time_str =
                                chrono::DateTime::from_timestamp(cp.created_at as i64, 0)
                                    .map_or_else(
                                        || "?".to_string(),
                                        |dt| dt.format("%H:%M:%S").to_string(),
                                    );
                            let label = format!(
                                "[{}] {} - {} files",
                                time_str, cp.summary, cp.files_changed
                            );
                            PickerItem::new(cp.message_id, label)
                        })
                        .collect();

                    let _ = self.app.attr(
                        &Id::CheckpointPicker,
                        Attribute::Custom(attr::PICKER_ITEMS),
                        AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(items))),
                    );
                    let _ = self.app.attr(
                        &Id::CheckpointPicker,
                        Attribute::Custom(attr::DIALOG_SHOW),
                        AttrValue::Flag(true),
                    );
                    self.set_focus(&Id::CheckpointPicker);
                    self.state.should_redraw = true;
                    None
                }
                Msg::CommandUndo => {
                    let coord = Arc::clone(&self.kernel);
                    let tx = self.cmd_tx.clone();
                    let ctrl_tx = self.ctrl_tx.clone();
                    let session_id = self.session_id.clone();
                    tokio::spawn(async move {
                        let checkpoints = coord
                            .get_checkpoints(&kernel::types::SessionId::from(session_id))
                            .await
                            .unwrap_or_default();

                        if checkpoints.is_empty() {
                            if let Err(e) = tx.send(Msg::Notification(Notification::error(
                                "No checkpoints to undo",
                                3000,
                            ))) {
                                tracing::debug!("cmd channel closed, dropping notification: {e}");
                            }
                            return;
                        }

                        let latest = checkpoints.into_iter().max_by_key(|cp| cp.sequence);
                        if let Some(cp) = latest {
                            let _ = ctrl_tx.try_send(Command::Rewind {
                                message_id: kernel::types::MessageId::from(cp.message_id.clone()),
                                target: kernel::checkpoint::RewindTarget::Both,
                            });
                            if let Err(e) = tx.send(Msg::Notification(Notification::info(
                                format!("Undoing: {}", cp.summary),
                                3000,
                            ))) {
                                tracing::debug!("cmd channel closed, dropping notification: {e}");
                            }
                        }
                    });
                    None
                }
                Msg::CheckpointSelected(message_id, target) => {
                    // Hide picker
                    let _ = self.app.attr(
                        &Id::CheckpointPicker,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    );
                    self.set_focus(&Id::InputBox);

                    // Convert msg::RewindTarget to kernel::checkpoint::RewindTarget
                    let kernel_target = match target {
                        crate::msg::RewindTarget::Conversation => {
                            kernel::checkpoint::RewindTarget::Conversation
                        }
                        crate::msg::RewindTarget::Files => kernel::checkpoint::RewindTarget::Files,
                        crate::msg::RewindTarget::Both => kernel::checkpoint::RewindTarget::Both,
                    };

                    // Send rewind command to kernel
                    let _ = self.ctrl_tx.try_send(Command::Rewind {
                        message_id: kernel::types::MessageId::from(message_id),
                        target: kernel_target,
                    });

                    self.show_notification(&Notification::info(
                        format!("Rewinding to checkpoint (target: {target:?})..."),
                        3000,
                    ));
                    self.state.should_redraw = true;
                    None
                }
                Msg::CloseCheckpointPicker => {
                    // Hide checkpoint picker and return focus to input box
                    let _ = self.app.attr(
                        &Id::CheckpointPicker,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    );
                    self.set_focus(&Id::InputBox);
                    self.state.should_redraw = true;
                    None
                }
                Msg::CloseHelpDialog => {
                    // Hide help dialog and return focus to input box
                    if let Err(e) = self.app.attr(
                        &Id::HelpDialog,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    ) {
                        tracing::warn!("Failed to hide help dialog: {}", e);
                    }
                    self.set_focus(&Id::InputBox);
                    self.state.should_redraw = true;
                    None
                }
                Msg::CloseBindDialog => {
                    // 停掉后台轮询任务、通知 daemon 丢弃会话，
                    // 之后迟到的 BindUpdate 因流程回收被丢弃
                    let return_to_channels = self
                        .bind_flow
                        .as_ref()
                        .is_some_and(|f| f.return_to_channels);
                    self.cancel_bind_flow();
                    if let Err(e) = self.app.attr(
                        &Id::BindDialog,
                        Attribute::Custom(attr::DIALOG_HIDE),
                        AttrValue::Flag(true),
                    ) {
                        tracing::warn!("Failed to hide bind dialog: {}", e);
                    }
                    self.state.should_redraw = true;
                    if return_to_channels {
                        // 从 /channels 进入的授权流程：退回面板并刷新列表
                        return Some(Msg::CommandChannelManager);
                    }
                    self.set_focus(&Id::InputBox);
                    None
                }
                _ => None,
            }
        } else {
            None
        }
    }

    /// 取消在途绑定流程：停掉轮询任务并通知 kernel 丢弃会话。
    fn cancel_bind_flow(&mut self) {
        if let Some(old) = self.bind_flow.take() {
            old.cancel.cancel();
            if let Some(old_id) = old.bind_id {
                let coord = Arc::clone(&self.kernel);
                tokio::spawn(async move {
                    if let Err(e) = coord.channel_bind_cancel(old_id).await {
                        tracing::debug!("bind cancel notify failed: {e}");
                    }
                });
            }
        }
    }

    /// 启动（或重入替换）一轮授权绑定流程：取消上一轮轮询并通知
    /// daemon 丢弃旧会话，随后 begin + 弹窗 + 后台轮询。
    fn start_bind_flow(&mut self, platform: String, name: Option<String>, force: bool) {
        self.cancel_bind_flow();
        let cancel = tokio_util::sync::CancellationToken::new();
        self.bind_generation += 1;
        let generation = self.bind_generation;
        self.bind_flow = Some(super::types::BindFlow {
            generation,
            cancel: cancel.clone(),
            bind_id: None,
            dialog_open: false,
            return_to_channels: true,
        });
        spawn_bind_flow(
            Arc::clone(&self.kernel),
            self.cmd_tx.clone(),
            cancel,
            platform,
            name,
            force,
            generation,
        );
    }
}

/// 拉取 config 级渠道列表并合并运行时状态，供 `/channels` 管理面板展示。
/// config 启用但当前进程尚未运行的条目显示为 `offline`（daemon 未启动
/// 或待重启加载）。
fn spawn_load_channel_manager(
    coord: Arc<dyn KernelApi>,
    tx: tokio::sync::mpsc::UnboundedSender<Msg>,
) {
    tokio::spawn(async move {
        let configs = coord.channel_list_config().await;
        // 运行时状态查询失败不阻塞面板（状态列退化为 offline）
        let runtime = coord.list_channels().await.unwrap_or_default();
        match configs {
            Ok(configs) => {
                let entries: Vec<crate::msg::ChannelEntry> = configs
                    .into_iter()
                    .map(|c| {
                        let found = runtime.iter().find(|r| r.name == c.name);
                        let runtime_status = found.map(|r| {
                            if r.online {
                                "online"
                            } else {
                                match r.status {
                                    kernel::channels::ChannelStatus::Connecting => "connecting",
                                    kernel::channels::ChannelStatus::Idle => "stopped",
                                    kernel::channels::ChannelStatus::Error => "error",
                                }
                            }
                        });
                        let status = match (c.enabled, runtime_status) {
                            (false, _) => "disabled",
                            (true, Some(s)) => s,
                            (true, None) => "offline",
                        }
                        .to_string();
                        crate::msg::ChannelEntry {
                            name: c.name,
                            platform_type: c.platform_type,
                            app_id: c.app_id,
                            enabled: c.enabled,
                            admin_users: c.admin_users,
                            status,
                            last_error: found.and_then(|r| r.last_error.clone()),
                        }
                    })
                    .collect();
                let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
                let suggested_name = kernel::channels::bind::suggest_channel_name(&names, "feishu");
                if tx
                    .send(Msg::ChannelManagerLoaded(crate::msg::ChannelManagerView {
                        entries,
                        suggested_name,
                    }))
                    .is_err()
                {
                    tracing::debug!("cmd channel closed, dropping manager view");
                }
            }
            Err(e) => {
                // 面板内错误行（首开失败会把面板带出来）；面板已关则由
                // 意图标记丢弃，不再 toast 骚扰。
                let _ = tx.send(Msg::ChannelManagerLoadFailed(format!(
                    "list channels failed: {e}"
                )));
            }
        }
    });
}

/// `/bind` 流程的后台任务：向 daemon 申请绑定链接并弹出初始视图，
/// 随后转入后台轮询。begin 在途期间流程被取代/关闭时回收 daemon 会话，
/// 不得让旧会话的初始视图覆盖新弹窗。
fn spawn_bind_flow(
    coord: Arc<dyn KernelApi>,
    tx: tokio::sync::mpsc::UnboundedSender<Msg>,
    cancel: tokio_util::sync::CancellationToken,
    platform: String,
    name: Option<String>,
    force: bool,
    generation: u64,
) {
    tokio::spawn(async move {
        let view = match coord.channel_bind_begin(platform, None, name, force).await {
            Ok(begun) => {
                if cancel.is_cancelled() {
                    let _ = coord.channel_bind_cancel(begun.bind_id).await;
                    return;
                }
                let interval = std::time::Duration::from_millis(begun.poll_interval_ms.max(1000));
                tokio::spawn(bind_poll_loop(
                    Arc::clone(&coord),
                    tx.clone(),
                    cancel.clone(),
                    begun.bind_id.clone(),
                    interval,
                    generation,
                ));
                crate::msg::BindView {
                    bind_id: begun.bind_id,
                    generation,
                    url: begun.url,
                    channel_name: begun.channel_name,
                    status: "waiting".into(),
                    detail: None,
                }
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    return;
                }
                crate::msg::BindView {
                    bind_id: String::new(),
                    generation,
                    url: String::new(),
                    channel_name: String::new(),
                    status: "failed".into(),
                    detail: Some(e.to_string()),
                }
            }
        };
        if let Err(e) = tx.send(Msg::BindUpdate(view)) {
            tracing::debug!("cmd channel closed, dropping bind view: {e}");
        }
    });
}

/// 绑定轮询循环：串行 poll 直到终态（success/expired/failed）、daemon
/// 重启（连接中断）或流程取消。瞬时错误（网络抖动等）不终止轮询，
/// 把错误亮给弹窗，不留在假 waiting。
async fn bind_poll_loop(
    coord: Arc<dyn KernelApi>,
    tx: tokio::sync::mpsc::UnboundedSender<Msg>,
    cancel: tokio_util::sync::CancellationToken,
    bind_id: String,
    mut interval: std::time::Duration,
    generation: u64,
) {
    let mut attempt: u32 = 0;
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(interval) => {}
        }
        if cancel.is_cancelled() {
            break;
        }
        attempt += 1;
        match coord.channel_bind_poll(bind_id.clone()).await {
            Ok(p) => {
                tracing::debug!(
                    bind_id = %bind_id,
                    attempt,
                    status = %p.status,
                    hint = ?p.error,
                    "bind poll"
                );
                // slow_down 等响应可动态调高轮询间隔
                interval = std::time::Duration::from_millis(p.poll_interval_ms.max(1000));
                let done = matches!(p.status.as_str(), "success" | "expired" | "failed");
                let detail = p.error.clone().or(p.app_id.clone());
                if tx
                    .send(Msg::BindUpdate(crate::msg::BindView {
                        bind_id: bind_id.clone(),
                        generation,
                        url: String::new(),          // 由弹窗保留
                        channel_name: String::new(), // 由弹窗保留
                        status: p.status,
                        detail,
                    }))
                    .is_err()
                {
                    break;
                }
                if done {
                    break;
                }
            }
            Err(e) => {
                let msg = e.to_string();
                // daemon 重启后旧会话不存在——终态，重试无意义。
                if msg.contains("unknown bind session") {
                    let _ = tx.send(Msg::BindUpdate(crate::msg::BindView {
                        bind_id: bind_id.clone(),
                        generation,
                        url: String::new(),
                        channel_name: String::new(),
                        status: "failed".into(),
                        detail: Some(
                            "bind session lost (daemon restarted) — run /channels again".into(),
                        ),
                    }));
                    break;
                }
                // daemon 重启（绑定成功触发）会掐断连接——这不是失败，
                // 是「正在重启」。
                let restarting = msg.contains("connection_closed")
                    || msg.contains("Connection to kernel daemon");
                if restarting {
                    let _ = tx.send(Msg::BindUpdate(crate::msg::BindView {
                        bind_id: bind_id.clone(),
                        generation,
                        url: String::new(),
                        channel_name: String::new(),
                        status: "restarting".into(),
                        detail: None,
                    }));
                } else {
                    tracing::warn!("bind poll failed: {e}");
                    let _ = tx.send(Msg::BindUpdate(crate::msg::BindView {
                        bind_id: bind_id.clone(),
                        generation,
                        url: String::new(),
                        channel_name: String::new(),
                        status: "waiting".into(),
                        detail: Some(format!("poll error (retrying): {e}")),
                    }));
                    continue;
                }
                break;
            }
        }
    }
}
