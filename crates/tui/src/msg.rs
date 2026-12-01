//! Messages for TUI application

use crate::components::fuzzy_picker::PickerItem;
use crate::components::info_bar::Notification;
use kernel::checkpoint::Checkpoint;
use kernel::event::Event as AppEvent;
use kernel::types::ContentBlock;

/// 绑定弹窗的视图状态（/channels 面板发起）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindView {
    /// 所属绑定会话 id；begin 失败的视图为空串。
    /// 轮询更新凭它过滤跨会话的迟到消息（关闭后立刻重绑的场景）。
    pub bind_id: String,
    /// 产生该视图的绑定流程代际——重入后，旧流程迟到的 begin 视图
    /// 不得落到新流程上（begin 视图会无条件覆盖 `bind_id`）。
    pub generation: u64,
    pub url: String,
    /// 解析后的落盘通道名（begin 视图携带；轮询更新为空串，由弹窗保留）。
    pub channel_name: String,
    /// waiting / success / expired / failed / restarting
    pub status: String,
    pub detail: Option<String>,
}

/// 渠道管理面板的一行（/channels）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelEntry {
    pub name: String,
    pub platform_type: String,
    pub app_id: String,
    pub enabled: bool,
    pub admin_users: Vec<String>,
    /// 合并后的展示状态：online / connecting / error / offline / stopped / disabled
    pub status: String,
    /// 最近一次平台/连接错误（明细视图展示）
    pub last_error: Option<String>,
}

/// 管理面板打开载荷：config 级列表 + 命名输入框的预填建议名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelManagerView {
    pub entries: Vec<ChannelEntry>,
    pub suggested_name: String,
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
    /// 写剪贴板（如绑定弹窗按 c 复制链接），结果以 notification 反馈
    CopyText(String),

    // History: raw submitted text + the actual message to process.
    // Emitted whenever the user presses Enter; the raw text goes into input history.
    InputEntry(String, Box<Msg>),

    // History picker (C-r)
    ShowHistoryPicker,       // Show fuzzy history search
    HistorySelected(String), // User selected a history item
    CloseHistoryPicker,      // Close history picker without selection

    // Help dialog
    CloseHelpDialog, // Close the help dialog
    CloseBindDialog, // Close the bind dialog（恢复焦点到输入框）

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

    // 渠道授权绑定（由管理面板触发）
    /// 面板内新增（`name=None` 自动编号）或换绑（`force=true` 覆盖同名）
    CommandBind {
        name: Option<String>,
        force: bool,
    },
    BindUpdate(BindView), // 绑定状态更新（链接/轮询状态）

    // 渠道管理面板 (/channels)
    CommandChannelManager,                    // 打开面板（先异步加载列表）
    ChannelManagerRefresh,                    // 面板打开期间定时刷新状态
    ChannelManagerLoaded(ChannelManagerView), // 列表加载完成/原地刷新
    ChannelManagerLoadFailed(String),         // 列表加载失败 → 面板内错误行（首开带出面板）
    ChannelManagerRemove(String),             // 面板确认删除 → 执行
    ChannelManagerRemoveFailed(String),       // 删除失败 → 面板错误行并解锁
    CloseChannelManager,                      // 关闭面板（恢复焦点到输入框）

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
