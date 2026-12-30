//! 微信 CDN 的媒体链路：AES-128-ECB 加解密、上传、下载。
//!
//! 约定照腾讯 `openclaw-weixin` 的实现：
//!
//! - 上传前用 AES-128-ECB + PKCS#7 加密，`filesize` 报的是**密文**长度；
//! - `getuploadurl` 回 `upload_full_url` 或 `upload_param`（后者拼
//!   `<cdn>/upload?encrypted_query_param=…&filekey=…`）；
//! - 上传成功的标志是 200 且响应头带 `x-encrypted-param`——它就是下载参数；
//! - 下载先看 `media.full_url`，没有就拼
//!   `<cdn>/download?encrypted_query_param=…`；
//! - `aes_key` 两种编码都见过：base64(16 字节原始) 与 base64(32 位十六进制
//!   字符串)。解析两种都收。
//!
//! **下载地址只认微信域名、且不跟随重定向**：媒体 key 会以占位符形式回到
//! 用户可写的文本里（`[file: 名 (key: …)]`），hub 会在消息原文上扫这些占位
//! 并调下载。若不校验，任何人给 bot 发一句手写的占位符就能让 daemon 去访问
//! 内网地址、把内容落盘再读回给发送者。

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use serde_json::json;

use super::api::{ApiError, WeixinApi};

pub(crate) const CDN_BASE: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
/// 单媒体上限：服务端限制，超了直接拒，别浪费一次上传。
pub(crate) const MAX_MEDIA_BYTES: u64 = 25 * 1024 * 1024;
const UPLOAD_TIMEOUT: Duration = Duration::from_mins(2);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(2);
const UPLOAD_RETRIES: usize = 3;

/// 媒体类型（`media_type` 的取值）。语音（4）只读不写：入站有微信自带转写
/// 就用转写，出站不发语音（上游也没有）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaKind {
    Image,
    Video,
    File,
}

impl MediaKind {
    fn code(self) -> i64 {
        match self {
            Self::Image => 1,
            Self::Video => 2,
            Self::File => 3,
        }
    }

    /// 按文件名猜类型：图片走图片气泡，视频走视频气泡，其余当文件。
    pub(crate) fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "heic") => Self::Image,
            Some("mp4" | "mov" | "m4v" | "webm") => Self::Video,
            _ => Self::File,
        }
    }
}

/// 一条 CDN 媒体引用：下载参数 + 密钥（`aes_key` 原样保留编码，解不开时再报错）。
#[derive(Debug, Clone)]
pub(crate) struct MediaKey {
    pub encrypt_query_param: String,
    pub aes_key: String,
    pub full_url: Option<String>,
}

impl MediaKey {
    /// 变成可以放在消息文本里的不透明 key（hub 只存不解释，下载时原样回传）。
    pub(crate) fn encode(&self) -> String {
        let json = json!({
            "q": self.encrypt_query_param,
            "k": self.aes_key,
            "u": self.full_url.clone().unwrap_or_default(),
        });
        base64::engine::general_purpose::STANDARD.encode(json.to_string())
    }

    pub(crate) fn decode(raw: &str) -> Option<Self> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let param = value.get("q")?.as_str()?.to_string();
        if param.is_empty() {
            return None;
        }
        Some(Self {
            encrypt_query_param: param,
            aes_key: value
                .get("k")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            full_url: value
                .get("u")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
    }
}

/// 上传完成后的引用信息。
#[derive(Debug, Clone)]
pub(crate) struct Uploaded {
    /// 写进 item 的 `media.aes_key`（base64 of the hex key，与服务端约定一致）。
    pub aes_key_b64: String,
    /// 写进 item 的 `media.encrypt_query_param`。
    pub download_param: String,
    /// 密文长度（图片的 `mid_size` / 视频的 `video_size`）。
    pub cipher_size: u64,
}

/// 媒体请求用的客户端：与 API 共用一个连接池没有意义（不同域名、不带宽
/// 超时继承），但**必须不跟随重定向**——下载地址来自不可信输入，跟着 302
/// 走等于绕过域名白名单。
fn media_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::utils::http::http_client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    })
}

/// 只认微信自家的 https 地址。返回 None 表示不可信（调用方改用 CDN 拼接）。
fn trusted_download_url(raw: &str) -> Option<String> {
    let rest = raw.trim().strip_prefix("https://")?;
    let author_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    // 去掉 `user@` 与 `:port`：只看真正的主机名。
    let host = rest[..author_end]
        .rsplit('@')
        .next()?
        .split(':')
        .next()?
        .to_ascii_lowercase();
    let trusted = host == "weixin.qq.com" || host.ends_with(".weixin.qq.com");
    trusted.then(|| raw.trim().to_string())
}

/// 上传地址：服务端可能直接给完整地址，也可能只给参数（要自己拼）。
fn upload_url(full_url: Option<&str>, param: Option<&str>, filekey: &str) -> Option<String> {
    match (full_url, param) {
        (Some(url), _) if !url.trim().is_empty() => Some(url.trim().to_string()),
        (_, Some(p)) if !p.trim().is_empty() => Some(format!(
            "{CDN_BASE}/upload?encrypted_query_param={}&filekey={}",
            super::api::encode_query(p),
            super::api::encode_query(filekey)
        )),
        _ => None,
    }
}

fn cipher(key: &[u8; 16]) -> ecb::Encryptor<aes::Aes128> {
    use aes::cipher::KeyInit as _;
    ecb::Encryptor::<aes::Aes128>::new(&(*key).into())
}

fn decipher(key: &[u8; 16]) -> ecb::Decryptor<aes::Aes128> {
    use aes::cipher::KeyInit as _;
    ecb::Decryptor::<aes::Aes128>::new(&(*key).into())
}

pub(crate) fn random_key() -> [u8; 16] {
    rand::random::<[u8; 16]>()
}

/// 小写十六进制串（服务端要这个形态的密钥与 `filekey`）。
fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// AES-128-ECB + PKCS#7。
pub(crate) fn encrypt(key: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    use aes::cipher::BlockModeEncrypt as _;
    cipher(key).encrypt_padded_vec::<aes::cipher::block_padding::Pkcs7>(plaintext)
}

pub(crate) fn decrypt(key: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, ApiError> {
    use aes::cipher::BlockModeDecrypt as _;
    decipher(key)
        .decrypt_padded_vec::<aes::cipher::block_padding::Pkcs7>(ciphertext)
        .map_err(|e| ApiError::Transport(format!("解密失败：{e}")))
}

/// PKCS#7 补齐后的密文长度（服务端要知道这个数）。
fn padded_size(plaintext_len: u64) -> u64 {
    (plaintext_len / 16 + 1) * 16
}

/// 解析 `aes_key`：先按 base64 解，得到 16 字节就是原始密钥；得到 32 个
/// 十六进制字符再解一层；也可能是裸的十六进制串。
pub(crate) fn parse_aes_key(raw: &str) -> Result<[u8; 16], ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::Transport("媒体缺少 aes_key".into()));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .unwrap_or_default();
    let mut out = [0u8; 16];
    if decoded.len() == 16 {
        out.copy_from_slice(&decoded);
        return Ok(out);
    }
    let hex_candidate = if decoded.len() == 32 {
        String::from_utf8_lossy(&decoded).to_string()
    } else {
        trimmed.to_string()
    };
    if hex_candidate.len() == 32 {
        for i in 0..16 {
            out[i] = u8::from_str_radix(&hex_candidate[i * 2..i * 2 + 2], 16)
                .map_err(|e| ApiError::Transport(format!("aes_key 不是合法十六进制：{e}")))?;
        }
        return Ok(out);
    }
    Err(ApiError::Transport(format!(
        "aes_key 形态不认识（长度 {}）",
        trimmed.len()
    )))
}

/// 上传一个文件，返回写进 item 的引用。超过 25 MiB 直接报错。
pub(crate) async fn upload(
    api: &WeixinApi,
    to_user: &str,
    path: &Path,
    kind: MediaKind,
) -> Result<Uploaded, ApiError> {
    let plaintext = tokio::fs::read(path)
        .await
        .map_err(|e| ApiError::Transport(format!("读文件失败 {}: {e}", path.display())))?;
    let raw_size = plaintext.len() as u64;
    if raw_size > MAX_MEDIA_BYTES {
        return Err(ApiError::Transport(format!(
            "文件 {raw_size} 字节，超过微信单媒体上限 {MAX_MEDIA_BYTES}"
        )));
    }

    let key = random_key();
    let key_hex = hex_of(&key);
    let filekey = hex_of(&random_key());
    let raw_md5 = format!("{:x}", md5::compute(&plaintext));
    let filesize = padded_size(raw_size);

    let resp = api
        .post(
            "/ilink/bot/getuploadurl",
            json!({
                "filekey": filekey,
                "media_type": kind.code(),
                "to_user_id": to_user,
                "rawsize": raw_size,
                "rawfilemd5": raw_md5,
                "filesize": filesize,
                "no_need_thumb": true,
                "aeskey": key_hex,
            }),
            UPLOAD_TIMEOUT,
        )
        .await?;

    let upload_url = upload_url(
        resp.get("upload_full_url").and_then(|v| v.as_str()),
        resp.get("upload_param").and_then(|v| v.as_str()),
        &filekey,
    )
    .ok_or_else(|| {
        ApiError::Transport(
            "getuploadurl 没给上传地址（upload_full_url / upload_param 都缺）".into(),
        )
    })?;

    let ciphertext = encrypt(&key, &plaintext);
    let mut last_err = None;
    for attempt in 1..=UPLOAD_RETRIES {
        let result = media_client()
            .post(&upload_url)
            .timeout(UPLOAD_TIMEOUT)
            .header("Content-Type", "application/octet-stream")
            .body(ciphertext.clone())
            .send()
            .await;
        match result {
            Ok(res) if res.status().is_success() => {
                if let Some(download_param) = res
                    .headers()
                    .get("x-encrypted-param")
                    .and_then(|v| v.to_str().ok())
                {
                    return Ok(Uploaded {
                        // 服务端约定：aes_key 是"十六进制密钥字符串"再 base64。
                        aes_key_b64: base64::engine::general_purpose::STANDARD
                            .encode(key_hex.as_bytes()),
                        download_param: download_param.to_string(),
                        cipher_size: ciphertext.len() as u64,
                    });
                }
                last_err = Some("上传响应缺少 x-encrypted-param".to_string());
            }
            Ok(res) if res.status().is_client_error() => {
                // 4xx 重试也没用。
                return Err(ApiError::Transport(format!(
                    "CDN 上传被拒：HTTP {}",
                    res.status()
                )));
            }
            Ok(res) => last_err = Some(format!("CDN 上传失败：HTTP {}", res.status())),
            Err(e) => last_err = Some(format!("CDN 上传请求失败：{e}")),
        }
        if attempt < UPLOAD_RETRIES {
            tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
        }
    }
    Err(ApiError::Transport(
        last_err.unwrap_or_else(|| "CDN 上传失败".into()),
    ))
}

/// 下载并解密一条媒体。`cap` 是允许的最大明文字节数（调用方决定），
/// `cdn_base` 是不带 `full_url` 时拼接用的基址（正式跑固定 [`CDN_BASE`]，
/// 测试指向假 CDN）。不需要 bot token：CDN 地址自带授权参数。
pub(crate) async fn download(
    cdn_base: &str,
    key: &MediaKey,
    cap: u64,
) -> Result<Vec<u8>, ApiError> {
    // 拼出来的地址只有 CDN 基址 + 参数；`full_url` 必须过域名白名单，
    // 不通过就退回拼接（客户端不跟随重定向，见 `media_client`）。
    let url = match key.full_url.as_deref().and_then(trusted_download_url) {
        Some(url) => url,
        None => {
            if key.full_url.is_some() {
                tracing::warn!("WeChat media key 里的下载地址不是微信域名，改用 CDN 拼接");
            }
            format!(
                "{cdn_base}/download?encrypted_query_param={}",
                super::api::encode_query(&key.encrypt_query_param)
            )
        }
    };
    let resp = media_client()
        .get(&url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| ApiError::Transport(format!("CDN 下载失败：{e}")))?;
    if !resp.status().is_success() {
        return Err(ApiError::Transport(format!(
            "CDN 下载失败：HTTP {}",
            resp.status()
        )));
    }
    // 密文必然比明文长（PKCS#7 至少补一个块）：读体之前先用长度挡一下，
    // 别为了一个下不来的附件把内存吃掉。
    if let Some(len) = resp.content_length() {
        if len > cap + 32 {
            return Err(ApiError::TooLarge { size: len, cap });
        }
    }
    let ciphertext = resp
        .bytes()
        .await
        .map_err(|e| ApiError::Transport(format!("CDN 下载读体失败：{e}")))?;
    // 密文必然比明文长（PKCS#7 至少补一个块），先用密文长度挡一下超大件，
    // 别为了一个下不下来的附件把内存吃掉。
    if ciphertext.len() as u64 > cap + 32 {
        return Err(ApiError::TooLarge {
            size: ciphertext.len() as u64,
            cap,
        });
    }
    let aes = parse_aes_key(&key.aes_key)?;
    decrypt(&aes, &ciphertext)
}

#[cfg(test)]
#[path = "media_test.rs"]
mod tests;
