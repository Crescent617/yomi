//! Socket auth for network transports (ws/wss).
//!
//! Model: the daemon is configured with a password *hash* — the
//! `socket_auth_hash` field in config.toml (`YOMI_SOCKET_AUTH_HASH` env
//! overrides); clients present the plaintext password as
//! `Authorization: Bearer <password>` during the WebSocket upgrade
//! handshake. Unix sockets never use this — they rely on filesystem
//! permissions instead.
//!
//! blake3 is appropriate here because the password is expected to be a
//! high-entropy machine token, not a human passphrase. Generate one with
//! `yomi daemon auth-hash`.

use std::sync::Arc;

/// Transport-layer credential check, injected into the ws listener.
/// Returns `true` if the presented password may proceed.
pub type AuthVerifier = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// `blake3:<hex>` of a password — the value for `socket_auth_hash` in
/// config.toml (or `YOMI_SOCKET_AUTH_HASH`).
pub fn hash_password(password: &str) -> String {
    format!("blake3:{}", blake3::hash(password.as_bytes()).to_hex())
}

/// Whether a configured hash string has the expected format: an optional
/// `blake3:` prefix followed by a 64-char hex digest (either case;
/// surrounding whitespace tolerated). Daemon startup should reject
/// anything else up front — [`auth_verifier`] fails closed on malformed
/// input, which would silently lock every client out.
pub fn is_valid_hash_format(configured_hash: &str) -> bool {
    let hex = parse_configured_hash(configured_hash);
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse a configured hash string: trim, drop the optional `blake3:`
/// prefix, lowercase. Shared by the verifier and the startup format
/// check so the two can never drift apart.
fn parse_configured_hash(configured_hash: &str) -> String {
    let trimmed = configured_hash.trim();
    trimmed
        .strip_prefix("blake3:")
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_lowercase()
}

/// Generate a random socket auth token (128-bit, CSPRNG via ulid).
/// Pair it with [`hash_password`] — see `yomi daemon auth-hash --generate`.
pub fn generate_token() -> String {
    ulid::Ulid::new().to_string()
}

/// Extract the token from an `Authorization: Bearer <token>` header
/// value. The scheme is case-insensitive per RFC 6750.
pub(crate) fn bearer_token(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim_start())
}

/// 子协议里携带凭据的前缀。浏览器无法给 ws 升级请求设自定义头，子协议
/// 是它们唯一能放 token 的通道（不进 URL、不进访问日志）。
pub(crate) const AUTH_SUBPROTOCOL_PREFIX: &str = "yomi.auth.";

/// 服务端会回显的普通子协议。浏览器发起时若列了子协议，服务端必须回显
/// 其中一个，否则浏览器直接判连接失败——客户端应与凭据一起 offer 它。
pub(crate) const SUPPORTED_SUBPROTOCOL: &str = "yomi.v1";

/// `Sec-WebSocket-Protocol` 列表里的凭据（`yomi.auth.<token>`）。
pub(crate) fn subprotocol_token(value: &str) -> Option<&str> {
    value.split(',').map(str::trim).find_map(|offered| {
        offered
            .strip_prefix(AUTH_SUBPROTOCOL_PREFIX)
            .map(str::trim)
            .filter(|token| !token.is_empty())
    })
}

/// 客户端是否列出了服务端支持的普通子协议（决定要不要回显）。
pub(crate) fn offers_subprotocol(value: &str) -> bool {
    value
        .split(',')
        .map(str::trim)
        .any(|offered| offered == SUPPORTED_SUBPROTOCOL)
}

/// Build a verifier from the configured hash string.
///
/// Accepts `blake3:<hex>` or a bare hex digest; surrounding whitespace and
/// hex case are tolerated. An unrecognized (non-hex, wrong-length) value
/// yields a verifier that rejects everything — fail closed.
pub fn auth_verifier(configured_hash: &str) -> AuthVerifier {
    let expected = parse_configured_hash(configured_hash);
    Arc::new(move |presented: &str| {
        let actual = blake3::hash(presented.as_bytes()).to_hex();
        constant_time_eq(expected.as_bytes(), actual.as_str().as_bytes())
    })
}

/// Length leaks nothing here: both sides are fixed-length hex digests.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
#[path = "auth_test.rs"]
mod tests;
