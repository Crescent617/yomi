//! Input component module

mod completion;
mod component;
mod editor;
mod handlers;
mod history;
mod paste;

pub use component::InputComponent;
pub use editor::{InputEditor, InputSelection, MouseEventResult};

use std::time::{SystemTime, UNIX_EPOCH};

/// Available slash commands with descriptions
pub const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/new", "Create new session"),
    ("/continue", "Continue agent when idle"),
    ("/todos", "Toggle todo list visibility"),
    ("/yolo", "Toggle YOLO mode (auto-approve all tools)"),
    ("/browse", "Toggle browse mode"),
    ("/sessions", "Switch to another session"),
    ("/models", "[key] Switch model for this session"),
    (
        "/ctx",
        "[value|reset] Session context window (e.g. 512k, 1m)",
    ),
    ("/rewind", "Restore conversation/file checkpoint"),
    ("/undo", "Undo last turn"),
    ("/compact", "Force message compaction"),
    ("/bind", "[platform] Bind channel via QR link (feishu)"),
    (
        "/channels",
        "Manage channels (add / delete / re-bind / details)",
    ),
    (
        "/steer",
        "[content] Inject before next turn (bare: steer queued message)",
    ),
    ("/help", "Show keyboard shortcuts help"),
];

/// Random tips to show in the input placeholder
const INPUT_TIPS: &[&str] = &[
    "Shift+Enter newline · Enter send",
    "Ctrl+O browse mode · /new session",
    "Ctrl+C clear · double-click select",
    "Ctrl+V paste image · @ mention file",
    "Ctrl+P/N history · Ctrl+R search",
    "Ctrl+W delete word · Ctrl+U kill line",
    "Alt+B/F word jump · mouse drag select",
    "Ctrl+Z suspend · fg to resume",
];

/// Get a random tip based on current time
fn random_tip() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let idx = (now as usize) % INPUT_TIPS.len();
    INPUT_TIPS[idx].to_string()
}
