//! Message history storage - persistent chat message storage

use crate::types::{KernelError, Message, Result, SessionMessage};
use async_trait::async_trait;

/// Storage for session message history
#[async_trait]
pub trait MessageStore: Send + Sync {
    /// Append messages to a session's history
    async fn append(&self, session_id: &str, messages: &[Message]) -> Result<()>;

    /// Get all messages for a session. `asset://` image references are kept
    /// as-is; frontends resolve them lazily via `read_asset`.
    async fn get(&self, session_id: &str) -> Result<Vec<Message>>;

    /// Get all messages with `asset://` images inlined as base64 data URLs,
    /// for building model context. Missing or oversized assets degrade to
    /// text placeholders rather than failing the whole load.
    async fn get_inlined(&self, session_id: &str) -> Result<Vec<Message>>;

    /// Replace all messages for a session (used by compactor)
    async fn replace(&self, session_id: &str, messages: &[Message]) -> Result<()>;

    /// Message count for a session. Default counts via `get`; line-based file
    /// stores override with a cheaper line count.
    async fn count(&self, session_id: &str) -> Result<usize> {
        Ok(self.get(session_id).await?.len())
    }

    /// 分页读取一页已转换的会话消息（按时间正序），不含 System/Internal 本身。
    /// `before` 为上次返回的不透明游标（None 取最新一页）；`limit` 为目标可见
    /// 消息条数（不含 System/Internal，单页输出条数不超过 limit；`limit` 最小按 1 处理）。
    /// 游标只对产生它的 store 有效。返回的每条消息都属于本页窗口本身。
    /// 默认实现用于非文件存储，走 `get` 拿全量原始消息整体 `from_storage` 后按可见项切尾段。
    async fn get_window(
        &self,
        session_id: &str,
        before: Option<String>,
        limit: usize,
    ) -> Result<(Vec<SessionMessage>, Option<String>)> {
        let raw = self.get(session_id).await?;
        let converted = SessionMessage::from_storage(raw);
        let end = match before {
            Some(raw_cursor) => raw_cursor
                .trim()
                .parse::<usize>()
                .map_err(|_| KernelError::Storage(format!("invalid message cursor: {raw_cursor}")))?
                .min(converted.len()),
            None => converted.len(),
        };
        let limit = limit.max(1);
        let start = end.saturating_sub(limit);
        let page = converted[start..end].to_vec();
        let next_cursor = (start > 0).then(|| start.to_string());
        Ok((page, next_cursor))
    }
}

/// Helper for storage errors
fn storage_err(msg: impl Into<String>) -> KernelError {
    KernelError::Storage(msg.into())
}

pub mod jsonl;
mod window;
pub use jsonl::JsonlMessageStore;
