//! Component IDs for tuirealm

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Id {
    ChatView,
    InfoBar, // Token/stream info above input
    InputBox,
    StatusBar,        // Mode indicator at bottom (vim-style)
    Mascot,           // Cat mascot
    Banner,           // Banner with mascot and system info (empty state)
    Dialog,           // Select dialog for permission confirmation
    HistoryPicker,    // Fuzzy finder for input history (C-r)
    SessionPicker,    // Fuzzy finder for session switching (/sessions)
    ModelPicker,      // Fuzzy finder for model switching (/models)
    CheckpointPicker, // Fuzzy finder for checkpoint rewind (/rewind)
    HelpDialog,       // Help dialog for keyboard shortcuts
    ConnectDialog,    // 连接通道弹窗 (/channel connect)
    TodoList,         // Floating todo list panel
}
