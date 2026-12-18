//! Todo list persistence - simple file-based storage for todo data

use crate::types::{KernelError, Result};
use async_trait::async_trait;
use serde::Deserialize;

/// Storage for todo lists
#[async_trait]
pub trait TodoStore: Send + Sync {
    /// Save todo JSON for a session
    async fn save(&self, session_id: &str, json: &str) -> Result<()>;

    /// Load todo JSON for a session, returns None if not exists
    async fn load(&self, session_id: &str) -> Result<Option<String>>;

    /// Clear todos for a session
    async fn clear(&self, session_id: &str) -> Result<()>;
}

/// Helper for storage errors
fn storage_err(msg: impl Into<String>) -> KernelError {
    KernelError::Storage(msg.into())
}

// ------------------------------------------------------------------
// Shared todo types (used by both kernel and tui)
// ------------------------------------------------------------------

/// Todo item status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

/// A todo item
#[derive(Debug, Clone, Deserialize)]
pub struct TodoItem {
    pub id: u64,
    pub content: String,
    pub status: TodoStatus,
}

/// Todo list data structure for JSON parsing
#[derive(Debug, Clone, Deserialize)]
pub struct TodoListData {
    pub todos: Vec<TodoItem>,
}

pub mod json;
pub use json::JsonTodoStore;
