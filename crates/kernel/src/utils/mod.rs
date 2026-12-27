//! Utility functions for the kernel crate

pub mod asset;
pub mod attachments;
pub mod env;
pub mod file_chunk;
pub mod file_read;
pub mod fs_ops;
pub mod g_lock;
pub mod grep_engine;
pub mod grep_output;
#[cfg(feature = "websearch")]
pub mod html;
pub mod http;
pub mod id;
pub mod image;
pub mod image_marker;
pub mod json_key_scanner;
pub(crate) mod keyed_pool;
pub mod line_numbers;
pub mod logging;
pub mod markdown;
pub mod path;
pub mod process;
#[cfg(feature = "weixin")]
pub mod qrcode;
#[cfg(feature = "websearch")]
pub mod search;
pub mod shell;
pub mod signal;
pub mod spawn;
pub mod strs;
pub mod tokens;

/// Get current unix timestamp in seconds
#[must_use]
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
