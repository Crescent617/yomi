//! 平台适配层：feishu（全能力：卡片/话题/订阅/文档评论）与 telegram
//! （纯文本）。各自由 kernel 同名 cargo feature 控制编译（默认
//! `all-channels` 全开）；编译外的平台仍保留 config 类型，仅适配器
//! 构造报错（见 `hub::build_adapter`）。

#[cfg(feature = "feishu")]
pub(crate) mod feishu;
#[cfg(feature = "feishu")]
pub(crate) mod feishu_events;
#[cfg(feature = "feishu")]
pub(crate) mod feishu_text;
#[cfg(feature = "telegram")]
pub(crate) mod telegram;
// 微信（腾讯官方 iLink / ClawBot）：目录模块，内部按职责拆文件。适配器本体
// 受 `weixin` feature 门控（它决定运行期是否真有这条通道）；HTTP 层与扫码
// 登录只依赖 reqwest，常编译——`yomi channel connect weixin` 在没有该
// feature 的构建里也要走正常路径（begin 会明确报「没编译进来」）。
pub mod weixin;
