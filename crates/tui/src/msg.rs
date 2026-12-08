//! Messages for TUI application

use crate::components::fuzzy_picker::PickerItem;
use crate::components::info_bar::Notification;
use kernel::checkpoint::Checkpoint;
use kernel::event::Event as AppEvent;
use kernel::types::ContentBlock;

/// 通道连接弹窗的视图状态（`/channel connect`）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectView {
    /// 所属连接会话 id；begin 失败的视图为空串。
    /// 轮询更新凭它过滤跨会话的迟到消息（关闭后立刻重绑的场景）。
    pub connect_id: String,
    /// 产生该视图的连接流程代际——重入之后，旧流程迟到的
    /// begin 视图不得落到新流程上（begin 视图会无条件覆盖 `connect_id`）。
    pub generation: u64,
    /// `feishu` / `weixin`——弹窗按它选标题与提示。
    pub platform: String,
    pub url: String,
    /// `waiting` / `need_verify_code` / `success` / `expired` / `failed` / `restarting`
    pub status: String,
    pub detail: Option<String>,
}

/// User event type for tuirealm
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserEvent {
    AppEvent(AppEvent),
    Tick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    // App events from kernel
    AppEvent(AppEvent),

    // Stream events
    StreamText(String),
    StreamThinking(String),
    StreamComplete,
    StreamError(String),

    // Tool events
    ToolStarted(String),
    ToolOutput(String),
    ToolError(String),

    // User input (supports multi-modal content blocks)
    InputSubmit(Vec<ContentBlock>),
    InputChanged(String),
    /// Enter pressed with an empty input (used for the "Enter again to steer" gesture)
    InputEnterEmpty,

    // Scrolling
    ScrollUp,
    ScrollDown,
    ToggleThinking,
    ToggleExpandAll,

    // UI
    Tick,
    Quit,
    Redraw,

    // Request control
    CancelRequest,
    RecallQueuedMessage, // Pull queued message back into input for editing (Up / Esc)
    SteerQueuedMessage,  // Promote queued message to steer (Enter again / bare /steer)

    /// Kernel mailbox snapshot arrived (pending steer/queue items).
    MailboxUpdated(kernel::comms::MailboxSnapshot),

    // Notification message with level and duration (shown in InfoBar)
    Notification(Notification),

    // Browse mode (readonly like less)
    ToggleBrowseMode,
    PageHalfUp,
    PageHalfDown,
    GoToTop,    // 'g' - go to first line
    GoToBottom, // 'G' - go to last line

    // Toggle YOLO mode (Dangerous permission level)
    ToggleYoloMode,

    // Dialog results
    DialogSelected(usize),     // Selected option index
    DialogCustomInput(String), // User entered a custom free-text answer
    DialogCancelled,           // Dialog was cancelled

    // Slash commands
    CommandNew,                      // /new - create new session
    CommandFork,                     // /fork - fork current session
    CommandContinue,                 // /continue - trigger agent to continue
    CommandYolo,                     // /yolo - toggle yolo mode
    CommandBrowse,                   // /browse - toggle browse mode
    CommandCompact,                  // /compact - force message compaction
    CommandSteer(Vec<ContentBlock>), // /steer <content> - inject steer message before next streaming
    CommandHelp,                     // /help - show help dialog
    CommandSessions,                 // /sessions - switch session
    CommandTodos,                    // /todos - toggle todo list visibility

    // Session picker
    SessionSelected(String), // User selected a session to switch to
    CloseSessionPicker,      // Close session picker without selection

    // Suspend process to background (Ctrl-Z)
    Suspend,

    // Async clipboard read
    ReadClipboard,
    ClipboardText(String),

    // History: raw submitted text + the actual message to process.
    // Emitted whenever the user presses Enter; the raw text goes into input history.
    InputEntry(String, Box<Msg>),

    // History picker (C-r)
    ShowHistoryPicker,       // Show fuzzy history search
    HistorySelected(String), // User selected a history item
    CloseHistoryPicker,      // Close history picker without selection

    // Help dialog
    CloseHelpDialog,    // Close the help dialog
    CloseConnectDialog, // Close the bind dialog（恢复焦点到输入框）

    // Checkpoint commands
    CommandRewind,                            // /rewind - show checkpoint picker
    CommandUndo, // /undo - undo last turn (rewind to latest checkpoint)
    CheckpointSelected(String, RewindTarget), // message_id, target (Conversation/Files/Both)
    CloseCheckpointPicker, // Close checkpoint picker without selection

    // Async command results
    SessionList(Vec<PickerItem>),
    CheckpointList(Vec<Checkpoint>),

    // Model picker (/models)
    CommandModels(Option<String>), // /models [key] - show picker or switch directly
    ModelList(Vec<PickerItem>),    // Async model list result
    ModelSelected(String),         // User selected a model key
    CloseModelPicker,              // Close model picker without selection
    ModelSwitched {
        // set_session_model succeeded; update UI
        session_id: String,
        key: String,
        model_id: String,
        context_window: u32,
    },

    // 连接通道 (/channel connect)
    CommandConnect(Option<String>), // /channel connect [platform] - 申请二维码并弹窗
    ChannelUsage,                   // /channel 单独出现：给用法提示
    ConnectUpdate(ConnectView),     // 连接状态更新（链接/轮询状态）

    // Context window (/ctx)
    CommandCtx(Option<String>), // /ctx [value|reset] - query or set the session override
    CtxUpdated {
        // set/reset succeeded; update status ctx
        session_id: String,
        info: kernel::kernel::ContextWindowInfo,
    },
}

/// Target for rewinding (mirrors `kernel::checkpoint::RewindTarget`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindTarget {
    Conversation,
    Files,
    Both,
}

impl From<AppEvent> for Msg {
    fn from(event: AppEvent) -> Self {
        Self::AppEvent(event)
    }
}
