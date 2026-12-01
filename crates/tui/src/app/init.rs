//! Initialization methods for Model

use anyhow::Result;
use std::time::Duration;
use tuirealm::{
    application::Application,
    listener::EventListenerCfg,
    props::{AttrValue, Attribute},
    subscription::{EventClause, Sub, SubClause},
};

use crate::{
    attr,
    components::{
        tips::get_random_tip, BannerComponent, ChatViewComponent, FuzzyPickerComponent, HelpDialog,
        InfoBarComponent, InputComponent, PickerConfig, SelectDialogComponent, StatusBarComponent,
        TodoListComponent,
    },
    id::Id,
    msg::{Msg, UserEvent},
};

use super::types::Model;

impl Model {
    /// Initialize input history in the `InputBox` component
    pub fn init_input_history(&mut self) -> Result<()> {
        // Serialize history to JSON string
        let history_json = serde_json::to_string(&self.input_history)?;
        self.app.attr(
            &Id::InputBox,
            Attribute::Custom(attr::HISTORY),
            AttrValue::String(history_json),
        )?;
        // Set working directory for file completion
        let working_dir_str = self.working_dir.to_string_lossy().to_string();
        let _ = self.app.attr(
            &Id::InputBox,
            Attribute::Custom(attr::WORKING_DIR),
            AttrValue::String(working_dir_str),
        );
        Ok(())
    }

    /// Load available skills for the current session and pass them to the input box
    /// so that `/skill:` completion can suggest session-relevant skills.
    pub async fn init_skills(&mut self) -> Result<()> {
        use kernel::types::SessionId;
        let session_id = SessionId::from(self.session_id.clone());

        let skills: Vec<(String, String)> = match self.kernel.list_session_skills(&session_id).await
        {
            Ok(skills) => skills
                .into_iter()
                .map(|s| (s.name.clone(), s.description.clone()))
                .collect(),
            Err(e) => {
                tracing::warn!("Failed to load session skills: {}", e);
                Vec::new()
            }
        };

        if let Ok(skills_json) = serde_json::to_string(&skills) {
            let _ = self.app.attr(
                &Id::InputBox,
                Attribute::Custom(attr::SKILLS),
                AttrValue::String(skills_json),
            );
        }
        Ok(())
    }

    /// Display session messages in `ChatView` and calculate initial token usage for `StatusBar`.
    /// Also syncs runtime status (streaming/compacting) into `InfoBar` so that switching
    /// back to a session that is currently compacting shows the correct indicator.
    pub async fn init_session_messages(&mut self) -> Result<()> {
        use kernel::types::SessionId;
        let context_window = self.context_window;

        let session_id = SessionId::from(self.session_id.clone());

        let messages = match self.kernel.list_messages(&session_id).await {
            Ok(msgs) => msgs,
            Err(e) => {
                tracing::warn!("Failed to load session messages: {}", e);
                Vec::new()
            }
        };

        if messages.is_empty() {
            // Still initialize StatusBar with 0 tokens
            self.init_ctx_usage(0, context_window)?;
        } else {
            // Calculate initial token usage from messages
            let initial_tokens = crate::app::calc_token_usage(&messages);

            // Initialize StatusBar with calculated tokens
            self.init_ctx_usage(initial_tokens, context_window)?;

            // Pass messages via Payload to avoid serialization
            self.app.attr(
                &Id::ChatView,
                Attribute::Custom(attr::INIT_HISTORY),
                AttrValue::Payload(tuirealm::props::PropPayload::Any(Box::new(messages))),
            )?;
        }

        // Sync runtime status (streaming / compacting) so the InfoBar is accurate
        // even when we switch to a session that is already in the middle of work.
        match self.kernel.get_session(&session_id).await {
            Ok(status) => match status.phase.as_str() {
                "streaming" | "executing_tool" | "winding_down" => {
                    self.state.is_streaming = true;
                    self.app.attr(
                        &Id::InfoBar,
                        Attribute::Custom(attr::START_STREAMING),
                        AttrValue::Flag(true),
                    )?;
                }
                "compacting" => {
                    self.app.attr(
                        &Id::InfoBar,
                        Attribute::Custom(attr::START_COMPACTING),
                        AttrValue::Flag(true),
                    )?;
                }
                _ => {}
            },
            Err(e) => {
                tracing::warn!("Failed to get session status: {}", e);
            }
        }

        Ok(())
    }

    /// Initialize status bar with permission level and model name
    pub fn init_status_bar(&mut self) -> Result<()> {
        use kernel::permission::Level;

        let level_val = match self.permission_level {
            Level::Safe => 0,
            Level::Caution => 1,
            Level::Dangerous => 2,
        };
        self.app.attr(
            &Id::StatusBar,
            Attribute::Custom(attr::SET_PERMISSION_LEVEL),
            AttrValue::Number(level_val),
        )?;

        // Set model name (resolved from the session's model_key, not global config default)
        let model_name = if self.model_name.is_empty() {
            "-"
        } else {
            &self.model_name
        };
        self.app.attr(
            &Id::StatusBar,
            Attribute::Custom(attr::SET_MODEL_NAME),
            AttrValue::String(model_name.to_string()),
        )?;

        // Sync banner model name as well
        let _ = self.app.attr(
            &Id::Banner,
            Attribute::Custom(attr::MODEL_NAME),
            AttrValue::String(model_name.to_string()),
        );

        Ok(())
    }

    /// Initialize running subagent and background shell counts.
    pub async fn init_activity_status(&mut self) -> Result<()> {
        let session_id = kernel::types::SessionId::from(self.session_id.clone());
        self.active_subagents = self
            .kernel
            .list_subagents(&session_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|subagent| subagent.is_running)
            .map(|subagent| subagent.id.to_string())
            .collect();
        self.background_shell_count = 0;
        self.update_activity_status();
        Ok(())
    }

    pub(crate) fn update_activity_status(&mut self) {
        let value = format!(
            "{}\x00{}",
            self.active_subagents.len(),
            self.background_shell_count
        );
        let _ = self.app.attr(
            &Id::StatusBar,
            Attribute::Custom(attr::SET_ACTIVITY_COUNTS),
            AttrValue::String(value),
        );
        self.state.should_redraw = true;
    }

    /// Initialize context window display in status bar
    pub fn init_ctx_usage(&mut self, tokens: u32, context_window: u32) -> Result<()> {
        // 同步缓存：/ctx、ModelSwitched 的 SET_CTX_USAGE 重推吃这两个字段。
        self.total_tokens = tokens;
        if context_window > 0 {
            self.context_window = context_window;
        }
        let usage_str = format!("{tokens}\x00{context_window}");
        self.app.attr(
            &Id::StatusBar,
            Attribute::Custom(attr::SET_CTX_USAGE),
            AttrValue::String(usage_str),
        )?;
        Ok(())
    }

    /// Initialize todo list from kernel
    pub async fn init_todo_list(&mut self) -> Result<()> {
        use kernel::types::SessionId;
        match self
            .kernel
            .get_todos(&SessionId::from(self.session_id.clone()))
            .await
        {
            Ok(Some(todo_json)) => {
                self.app.attr(
                    &Id::TodoList,
                    Attribute::Custom(attr::SET_TODOS),
                    AttrValue::String(todo_json),
                )?;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("Failed to load todos: {}", e);
            }
        }
        Ok(())
    }

    /// Initialize the tuirealm Application with all components
    pub(crate) fn init_app(
        working_dir: &std::path::Path,
    ) -> Result<Application<Id, Msg, UserEvent>> {
        let mut app = Application::init(
            EventListenerCfg::default()
                .crossterm_input_listener(Duration::from_millis(10), 10)
                .tick_interval(Duration::from_millis(100)),
        );

        // Mount unified chat view component
        app.mount(
            Id::ChatView,
            Box::new(ChatViewComponent::new()),
            vec![
                Sub::new(EventClause::Tick, SubClause::Always),
                Sub::new(EventClause::Any, SubClause::Always),
            ],
        )?;

        // Mount banner component (shown when chat is empty)
        let mut banner = BannerComponent::new();
        banner.set_working_dir(working_dir.to_string_lossy().into_owned());
        banner.set_tip(format!("💡 {}", get_random_tip()));
        app.mount(
            Id::Banner,
            Box::new(banner),
            vec![Sub::new(EventClause::Tick, SubClause::Always)],
        )?;

        // Mount info bar component (token/streaming status)
        app.mount(
            Id::InfoBar,
            Box::new(InfoBarComponent::new()),
            vec![
                Sub::new(EventClause::Tick, SubClause::Always),
                Sub::new(EventClause::Any, SubClause::Always),
            ],
        )?;

        // Mount input component
        app.mount(Id::InputBox, Box::new(InputComponent::new()), vec![])?;

        // Mount status bar component (vim-style mode indicator at bottom)
        app.mount(
            Id::StatusBar,
            Box::new(StatusBarComponent::new()),
            vec![
                Sub::new(EventClause::Tick, SubClause::Always),
                Sub::new(EventClause::Any, SubClause::Always),
            ],
        )?;

        // Mount select dialog component (hidden by default, for permission confirmation)
        app.mount(
            Id::Dialog,
            Box::new(SelectDialogComponent::new("Dialog")),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount history picker component (hidden by default, for C-r history search)
        let history_picker = FuzzyPickerComponent::new(
            PickerConfig::new("History").with_placeholder("Search history..."),
        )
        .with_callbacks(crate::msg::Msg::HistorySelected, || {
            crate::msg::Msg::CloseHistoryPicker
        });
        app.mount(
            Id::HistoryPicker,
            Box::new(history_picker),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount session picker component (hidden by default, for /sessions command)
        let session_picker = FuzzyPickerComponent::new(
            PickerConfig::new("Switch Session").with_placeholder("Search sessions..."),
        )
        .with_callbacks(crate::msg::Msg::SessionSelected, || {
            crate::msg::Msg::CloseSessionPicker
        });
        app.mount(
            Id::SessionPicker,
            Box::new(session_picker),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount model picker component (hidden by default, for /models command)
        let model_picker = FuzzyPickerComponent::new(
            PickerConfig::new("Switch Model").with_placeholder("Search models..."),
        )
        .with_callbacks(crate::msg::Msg::ModelSelected, || {
            crate::msg::Msg::CloseModelPicker
        });
        app.mount(
            Id::ModelPicker,
            Box::new(model_picker),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount checkpoint picker component (hidden by default, for /rewind command)
        let checkpoint_picker =
            FuzzyPickerComponent::new(PickerConfig::new("Rewind to Checkpoint").with_placeholder(
                "Search checkpoints... (Enter=Both, C-c=Conversation only, C-f=Files only)",
            ))
            .with_callbacks(
                |id| crate::msg::Msg::CheckpointSelected(id, crate::msg::RewindTarget::Both),
                || crate::msg::Msg::CloseCheckpointPicker,
            );
        app.mount(
            Id::CheckpointPicker,
            Box::new(checkpoint_picker),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount help dialog component (hidden by default)
        app.mount(
            Id::HelpDialog,
            Box::new(HelpDialog::new("Keyboard Shortcuts")),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount bind dialog component (hidden by default)
        app.mount(
            Id::BindDialog,
            Box::new(crate::components::BindDialog::new()),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount channel manager dialog (hidden by default; Tick drives
        // throttled status refresh while the panel is open). Any 已包含
        // Tick——tuirealm 按 sub 逐条派发不按 target 合并，再叠一条 Tick
        // 订阅会让组件每 tick 收两次，3s 节流实际缩成 1.5s。
        app.mount(
            Id::ChannelManager,
            Box::new(crate::components::ChannelManagerDialog::new()),
            vec![Sub::new(EventClause::Any, SubClause::Always)],
        )?;

        // Mount todo list component (floating panel)
        app.mount(
            Id::TodoList,
            Box::new(TodoListComponent::new()),
            vec![Sub::new(EventClause::Tick, SubClause::Always)],
        )?;

        // Set focus to input box
        app.active(&Id::InputBox)?;

        // Debug-only: verify all overlay components are properly mounted
        // This catches the common mistake of adding to OVERLAY_COMPONENTS but forgetting to mount
        #[cfg(debug_assertions)]
        Self::verify_overlays_mounted(&app);

        Ok(app)
    }

    /// Verify that all overlay components declared in `OVERLAY_COMPONENTS` are mounted.
    /// Panics in debug mode if there's a mismatch, helping catch setup errors early.
    #[cfg(debug_assertions)]
    fn verify_overlays_mounted(app: &Application<Id, Msg, UserEvent>) {
        use crate::app::view::OVERLAY_COMPONENTS;

        for id in OVERLAY_COMPONENTS {
            // Query any attribute to verify component exists
            assert!(
                app.query(id, Attribute::Focus).is_ok(),
                "Overlay component {id:?} is in OVERLAY_COMPONENTS but not mounted! \
                 Did you forget to call app.mount() in init_app()?",
            );
        }
    }
}
