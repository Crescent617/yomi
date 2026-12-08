//! 微信（个人号，走腾讯官方 `iLink` / `ClawBot` 机器人通道）。
//!
//! 目录按职责拆开：
//!
//! - [`api`]：HTTP 层（基址、请求头、长轮询超时、返回码分流）
//! - [`login`]：扫码换凭据（`yomi channel connect weixin` 与 daemon 共用）
//! - [`inbound`]：iLink 消息 → 内核 `ChannelMessage`
//! - [`outbound`]：内核回复 → 文本/媒体消息
//! - [`media`]：CDN 上传下载与 AES-128-ECB 加解密
//! - [`adapter`]：`PlatformAdapter` 实现，把上面几块拼起来
//!
//! 能力边界是这条 API 自带的，不是实现省事：只单聊；只能在用户最后一条
//! 消息后 24 小时内回；没有卡片与表情回应；出站一条消息只能放一个 item
//! （说明文字与媒体必须分两条发）。

pub(crate) mod api;
pub mod login;

#[cfg(feature = "weixin")]
pub(crate) mod adapter;
#[cfg(feature = "weixin")]
pub(crate) mod inbound;
#[cfg(feature = "weixin")]
pub(crate) mod media;
#[cfg(feature = "weixin")]
pub(crate) mod outbound;
#[cfg(feature = "weixin")]
pub(crate) use adapter::WeixinAdapter;

#[cfg(all(test, feature = "weixin"))]
#[path = "test_server.rs"]
mod test_server;
