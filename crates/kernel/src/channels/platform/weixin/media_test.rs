//! 媒体链路测试：加解密（含一条 AES-128-ECB 标准向量）、`aes_key` 形态、
//! 以及上传/下载在假 CDN 上的往返。
//!
//! 标准向量那条是重点：加密方式（ECB、PKCS#7、密钥长度）一旦写错，服务端
//! 只会回「解密失败」，从错误信息里看不出是哪一步错。

use base64::Engine as _;
use serde_json::json;
use std::path::Path;

use super::super::test_server::{CdnStub, StubIlink};
use super::*;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

fn api(base_url: &str) -> WeixinApi {
    WeixinApi::new(Some(base_url), Some("token".to_string())).expect("api builds")
}

// ── 加解密 ────────────────────────────────────────────────────────

#[test]
fn encryption_matches_the_aes_128_ecb_test_vector() {
    // FIPS-197 / NIST SP 800-38A 的 ECB-AES128 第一个块。
    let key: [u8; 16] = from_hex("2b7e151628aed2a6abf7158809cf4f3c")
        .try_into()
        .unwrap();
    let plaintext = from_hex("6bc1bee22e409f96e93d7e117393172a");
    let ciphertext = encrypt(&key, &plaintext);
    // 16 字节明文补齐到两个块：首块必须等于标准向量。
    assert_eq!(ciphertext.len(), 32);
    assert_eq!(hex(&ciphertext[..16]), "3ad77bb40d7a3660a89ecaf32466ef97");
    assert_eq!(decrypt(&key, &ciphertext).unwrap(), plaintext);
}

#[test]
fn padding_adds_a_whole_block_when_the_input_fills_one() {
    // PKCS#7 总是补：整 16 字节也补一整块，服务端按这个规则算 filesize。
    assert_eq!(padded_size(0), 16);
    assert_eq!(padded_size(15), 16);
    assert_eq!(padded_size(16), 32);
    assert_eq!(padded_size(17), 32);
    for len in [1usize, 15, 16, 17, 1000] {
        let ciphertext = encrypt(&[0u8; 16], &vec![7u8; len]);
        assert_eq!(ciphertext.len() as u64, padded_size(len as u64));
    }
}

#[test]
fn decryption_rejects_ciphertext_without_valid_padding() {
    let bad = vec![0u8; 16];
    assert!(decrypt(&[1u8; 16], &bad).is_err());
}

// ── aes_key 形态 ──────────────────────────────────────────────────

#[test]
fn both_aes_key_encodings_are_understood() {
    let key: [u8; 16] = from_hex("00112233445566778899aabbccddeeff")
        .try_into()
        .unwrap();
    let key_hex = hex(&key);

    // 1) base64(32 位十六进制字符串)——上传侧自己产的这种。
    let b64_hex = base64::engine::general_purpose::STANDARD.encode(key_hex.as_bytes());
    assert_eq!(parse_aes_key(&b64_hex).unwrap(), key);
    // 2) base64(16 字节原始密钥)。
    let b64_raw = base64::engine::general_purpose::STANDARD.encode(key);
    assert_eq!(parse_aes_key(&b64_raw).unwrap(), key);
    // 3) 裸十六进制串。
    assert_eq!(parse_aes_key(&key_hex).unwrap(), key);
    // 空白容忍。
    assert_eq!(parse_aes_key(&format!(" {b64_hex} ")).unwrap(), key);
}

#[test]
fn a_broken_aes_key_is_an_error_not_a_panic() {
    for raw in ["", "   ", "短", "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"] {
        assert!(parse_aes_key(raw).is_err(), "{raw:?} 该被拒");
    }
}

// ── 媒体引用的编解码 ──────────────────────────────────────────────

#[test]
fn a_media_key_round_trips_through_the_opaque_form() {
    let key = MediaKey {
        encrypt_query_param: "qp-1".to_string(),
        aes_key: "k-1".to_string(),
        full_url: Some("https://example.invalid/dl".to_string()),
    };
    let raw = key.encode();
    let back = MediaKey::decode(&raw).expect("round-trips");
    assert_eq!(back.encrypt_query_param, "qp-1");
    assert_eq!(back.aes_key, "k-1");
    assert_eq!(back.full_url.as_deref(), Some("https://example.invalid/dl"));
}

#[test]
fn an_empty_full_url_decodes_as_none() {
    let raw = base64::engine::general_purpose::STANDARD
        .encode(json!({"q": "qp", "k": "k", "u": ""}).to_string());
    let key = MediaKey::decode(&raw).unwrap();
    assert!(key.full_url.is_none(), "空串要还原成 None，别拼出坏 URL");
}

#[test]
fn junk_is_not_a_media_key() {
    for raw in ["", "not base64!!", "aGVsbG8="] {
        assert!(MediaKey::decode(raw).is_none(), "{raw:?} 该被拒");
    }
}

// ── 类型判定 ──────────────────────────────────────────────────────

#[test]
fn the_file_kind_follows_the_extension() {
    for (name, kind) in [
        ("a.png", MediaKind::Image),
        ("A.JPG", MediaKind::Image),
        ("图.webp", MediaKind::Image),
        ("a.mp4", MediaKind::Video),
        ("a.MOV", MediaKind::Video),
        ("报告.pdf", MediaKind::File),
        ("a.csv", MediaKind::File),
        // 没扩展名当文件——猜错成图片的话客户端会打不开。
        ("README", MediaKind::File),
    ] {
        assert_eq!(MediaKind::from_path(Path::new(name)), kind, "{name}");
    }
}

// ── 上传 ──────────────────────────────────────────────────────────

#[tokio::test]
async fn upload_encrypts_then_writes_the_download_param_back() {
    let cdn = CdnStub::start(
        Vec::new(),
        vec![("x-encrypted-param".to_string(), "dl-param".to_string())],
    )
    .await;
    let upload_url = format!("{}/upload?encrypted_query_param=p&filekey=k", cdn.base_url);
    let stub = StubIlink::start(move |path, _| match path {
        p if p.starts_with("/ilink/bot/getuploadurl") => {
            json!({"ret": 0, "upload_full_url": upload_url.clone()})
        }
        _ => json!({"ret": 0}),
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("图.png");
    let plain = b"some image bytes".to_vec();
    std::fs::write(&path, &plain).unwrap();

    let uploaded = upload(&api(&stub.base_url), "u@im.wechat", &path, MediaKind::Image)
        .await
        .expect("upload succeeds");

    // 上传申请：类型、明文大小与 md5、密文大小、no_need_thumb。
    let req = stub.find("/ilink/bot/getuploadurl").json();
    assert_eq!(req["media_type"], 1);
    assert_eq!(req["rawsize"], plain.len() as u64);
    assert_eq!(req["rawfilemd5"], format!("{:x}", md5::compute(&plain)));
    assert_eq!(req["filesize"], padded_size(plain.len() as u64));
    let aeskey_hex = req["aeskey"].as_str().unwrap();
    assert_eq!(aeskey_hex.len(), 32, "请求里给的是 32 位十六进制密钥");

    // 响应：下载参数来自响应头，不是响应体。
    assert_eq!(uploaded.download_param, "dl-param");
    assert_eq!(uploaded.cipher_size, padded_size(plain.len() as u64));

    // CDN 收到的密文用返回的 aes_key 能解回原文（两侧对上）。
    let posted = cdn.only_request();
    assert_eq!(
        posted.header("content-type").as_deref(),
        Some("application/octet-stream")
    );
    let key = parse_aes_key(&uploaded.aes_key_b64).expect("returned key parses");
    assert_eq!(decrypt(&key, &posted.body).unwrap(), plain);
    assert_eq!(hex(&key), aeskey_hex);
}

#[test]
fn the_upload_url_comes_from_full_url_or_the_upload_param() {
    // 服务端两种回法：完整地址，或只有参数（要自己拼 CDN）。
    assert_eq!(
        upload_url(Some("https://cdn.example/upload?x=1"), Some("p"), "k").as_deref(),
        Some("https://cdn.example/upload?x=1")
    );
    assert_eq!(
        upload_url(None, Some("a b"), "k/1").as_deref(),
        Some(format!("{CDN_BASE}/upload?encrypted_query_param=a%20b&filekey=k%2F1").as_str())
    );
    // 两个都缺就是真错误（调用方据此报「没给上传地址」）。
    assert_eq!(upload_url(None, None, "k"), None);
    // 空串按缺失处理。
    assert_eq!(upload_url(Some("  "), None, "k"), None);
}

#[test]
fn only_weixin_hosts_are_trusted_for_downloads() {
    // 媒体 key 会回到用户可写的文本里，地址不校验就是一条 SSRF 口子。
    for ok in [
        "https://novac2c.cdn.weixin.qq.com/c2c/download?encrypted_query_param=x",
        "https://weixin.qq.com/a",
        "https://SZACDN.WEIXIN.QQ.COM/a",   // 大写主机名
        "https://u:p@cdn.weixin.qq.com/a",  // 带 userinfo
        "https://cdn.weixin.qq.com:8443/a", // 带端口
    ] {
        assert!(trusted_download_url(ok).is_some(), "{ok} 该被接受");
    }
    for bad in [
        "http://cdn.weixin.qq.com/a",              // 明文
        "https://127.0.0.1:8080/latest/meta-data", // 内网
        "https://evil.example/weixin.qq.com/a",    // 伪装在路径里
        "https://weixin.qq.com.evil.example/a",    // 伪装成子域
        "file:///etc/passwd",
        "https:///a", // 没有主机名
    ] {
        assert!(trusted_download_url(bad).is_none(), "{bad} 该被拒");
    }
}

#[tokio::test]
async fn an_oversize_file_is_rejected_before_any_request() {
    let stub = StubIlink::start(|_, _| json!({"ret": 0})).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge.bin");
    // 稀疏文件：写 25 MiB + 1 字节，不占真实磁盘。
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(MAX_MEDIA_BYTES + 1).unwrap();
    drop(file);

    let err = upload(&api(&stub.base_url), "u", &path, MediaKind::File)
        .await
        .expect_err("oversize rejected");
    assert!(err.to_string().contains("上限"), "{err}");
    assert_eq!(stub.count("/ilink/bot/getuploadurl"), 0);
}

// ── 下载 ──────────────────────────────────────────────────────────

#[tokio::test]
async fn download_follows_full_url_when_present() {
    let plain = b"downloaded payload";
    let key = [5u8; 16];
    let cdn = CdnStub::start(encrypt(&key, plain), Vec::new()).await;
    let media_key = MediaKey {
        encrypt_query_param: "ignored".to_string(),
        aes_key: base64::engine::general_purpose::STANDARD.encode(key),
        full_url: Some(format!("{}/download?encrypted_query_param=p", cdn.base_url)),
    };

    let bytes = download(&cdn.base_url, &media_key, 1024)
        .await
        .expect("download succeeds");
    assert_eq!(bytes, plain);
    assert_eq!(cdn.only_request().method, "GET");
}

#[tokio::test]
async fn download_refuses_a_body_far_beyond_the_cap() {
    let key = [6u8; 16];
    let cdn = CdnStub::start(encrypt(&key, &[0u8; 4096]), Vec::new()).await;
    let media_key = MediaKey {
        encrypt_query_param: "p".to_string(),
        aes_key: base64::engine::general_purpose::STANDARD.encode(key),
        full_url: Some(format!("{}/download", cdn.base_url)),
    };

    // 密文长度已经超过上限：连解密都不做，直接回 TooLarge（调用方据此
    // 给 `FileFetch::Oversize`，不当失败记日志）。
    let err = download(&cdn.base_url, &media_key, 64)
        .await
        .expect_err("cap enforced");
    assert!(matches!(err, ApiError::TooLarge { cap: 64, .. }), "{err}");
    assert!(err.to_string().contains("超过上限"), "{err}");
}
