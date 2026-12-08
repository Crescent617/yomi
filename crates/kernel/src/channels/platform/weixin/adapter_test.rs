//! 微信适配器测试：在最小 `iLink` 假服务端 + 假 CDN 上跑出站/入站往返。
//!
//! 纯函数（item 解析、文本切分、item 形状）各有自己的测试文件；这里只钉
//! 协议往返与错误分流。

use serde_json::json;
use std::sync::Arc;

use super::super::test_server::{CdnStub, StubIlink};
use super::*;

fn adapter(base_url: &str) -> WeixinAdapter {
    WeixinAdapter::new("test-token".to_string(), Some(base_url)).expect("adapter builds")
}

fn temp_file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).expect("write temp file");
    (dir, path)
}

// ── 出站文本 ──────────────────────────────────────────────────────

#[tokio::test]
async fn send_message_posts_text_with_token_and_base_info() {
    let stub = StubIlink::start(|path, _| match path {
        p if p.starts_with("/ilink/bot/sendmessage") => json!({"ret": 0, "message_id": 42}),
        _ => json!({"ret": 0}),
    })
    .await;
    let adapter = adapter(&stub.base_url);

    let id = adapter
        .send_message(
            "abc@im.wechat",
            vec![ContentBlock::Text {
                text: "回复内容".into(),
            }],
            None,
        )
        .await
        .expect("send succeeds");

    assert_eq!(id.as_deref(), Some("42"));
    let req = stub.find("/ilink/bot/sendmessage");
    let lower = req.headers.to_lowercase();
    assert!(
        lower.contains("authorization: bearer test-token"),
        "{lower}"
    );
    assert!(lower.contains("ilink-app-id: bot"), "{lower}");
    // 服务端靠这两个头认客户端；少一个就被判「不支持」。
    assert!(lower.contains("ilink-app-clientversion: 196608"), "{lower}");

    let body = req.json();
    assert_eq!(req.method, "POST");
    assert_eq!(body["msg"]["to_user_id"], "abc@im.wechat");
    assert_eq!(body["msg"]["message_type"], 2);
    assert_eq!(body["msg"]["item_list"][0]["type"], 1);
    assert_eq!(body["msg"]["item_list"][0]["text_item"]["text"], "回复内容");
    assert!(
        body["base_info"]["channel_version"]
            .as_str()
            .unwrap()
            .starts_with("3.0.0/"),
        "{}",
        body["base_info"]
    );
}

#[tokio::test]
async fn long_replies_go_out_as_several_messages() {
    let stub = StubIlink::start(|_, _| json!({"ret": 0, "message_id": 7})).await;
    let adapter = adapter(&stub.base_url);

    let text = (0..3)
        .map(|i| format!("第{i}段{}", "话".repeat(1000)))
        .collect::<Vec<_>>()
        .join("\n");
    adapter
        .send_message("abc@im.wechat", vec![ContentBlock::Text { text }], None)
        .await
        .expect("send succeeds");

    // 一条消息只能放一段：超过上限就分条发（服务端对超长/混类型回 -2）。
    assert_eq!(stub.count("/ilink/bot/sendmessage"), 3);
}

#[tokio::test]
async fn the_24h_window_rejection_names_the_cause() {
    let stub = StubIlink::start(|_, _| json!({"ret": -2, "errmsg": "user not active"})).await;
    let adapter = adapter(&stub.base_url);

    let err = adapter
        .send_message(
            "abc@im.wechat",
            vec![ContentBlock::Text { text: "喂".into() }],
            None,
        )
        .await
        .expect_err("must fail");

    let text = err.to_string();
    assert!(text.contains("24 小时"), "{text}");
    assert!(text.contains("user not active"), "{text}");
}

#[tokio::test]
async fn a_stale_token_says_to_scan_again() {
    let stub = StubIlink::start(|_, _| json!({"errcode": -14, "errmsg": "session timeout"})).await;
    let adapter = adapter(&stub.base_url);

    let err = adapter
        .send_message(
            "abc@im.wechat",
            vec![ContentBlock::Text { text: "喂".into() }],
            None,
        )
        .await
        .expect_err("must fail");
    assert!(err.to_string().contains("channel connect"), "{err}");
}

// ── 出站媒体 ──────────────────────────────────────────────────────

/// 假 CDN 回一个下载参数（上传成功的标志），假 iLink 把上传地址指向它。
async fn media_fixture() -> (StubIlink, CdnStub) {
    let cdn = CdnStub::start(
        Vec::new(),
        vec![("x-encrypted-param".to_string(), "dl-param".to_string())],
    )
    .await;
    let cdn_url = format!("{}/upload?encrypted_query_param=p&filekey=k", cdn.base_url);
    let stub = StubIlink::start(move |path, _| match path {
        p if p.starts_with("/ilink/bot/getuploadurl") => {
            json!({"ret": 0, "upload_full_url": cdn_url.clone()})
        }
        p if p.starts_with("/ilink/bot/sendmessage") => json!({"ret": 0, "message_id": 5}),
        _ => json!({"ret": 0}),
    })
    .await;
    (stub, cdn)
}

#[tokio::test]
async fn an_image_goes_out_as_an_encrypted_image_item() {
    let plain = b"\x89PNG\r\n\x1a\n pretend png bytes".to_vec();
    let (_dir, path) = temp_file("图.png", &plain);
    let (stub, cdn) = media_fixture().await;
    let adapter = adapter(&stub.base_url);

    adapter
        .send_files("abc@im.wechat", &[(&path, None)], None)
        .await
        .expect("image goes out");

    // 上传申请：报的是密文长度与明文 md5，类型 1（图片）。
    let req = stub.find("/ilink/bot/getuploadurl").json();
    assert_eq!(req["media_type"], 1);
    assert_eq!(req["rawsize"], plain.len() as u64);
    assert_eq!(req["filesize"], (plain.len() / 16 + 1) as u64 * 16);
    assert_eq!(req["to_user_id"], "abc@im.wechat");
    assert_eq!(req["no_need_thumb"], true);

    // item 形状：type 2 + media 引用 + 密文长度。
    let sent = stub.find("/ilink/bot/sendmessage").json();
    let item = &sent["msg"]["item_list"][0];
    assert_eq!(item["type"], 2);
    assert_eq!(
        item["image_item"]["media"]["encrypt_query_param"],
        "dl-param"
    );
    assert_eq!(item["image_item"]["media"]["encrypt_type"], 1);
    assert_eq!(
        item["image_item"]["mid_size"],
        (plain.len() / 16 + 1) as u64 * 16
    );

    // CDN 收到的确实是这段明文的密文：用 item 里的 aes_key 解回来。
    let posted = cdn.only_request();
    assert_eq!(posted.method, "POST");
    let key = media::parse_aes_key(item["image_item"]["media"]["aes_key"].as_str().unwrap())
        .expect("aes_key parses");
    assert_eq!(media::decrypt(&key, &posted.body).unwrap(), plain);
}

#[tokio::test]
async fn a_non_image_goes_out_as_a_file_item_with_the_plain_size() {
    let plain = b"name,age\nli,30\n".to_vec();
    let (_dir, path) = temp_file("报告.csv", &plain);
    let (stub, _cdn) = media_fixture().await;
    let adapter = adapter(&stub.base_url);

    adapter
        .send_files("abc@im.wechat", &[(&path, Some("这是说明"))], None)
        .await
        .expect("file goes out");

    // 说明文字先单独发一条（一条消息只能放一个 item）。
    let sends: Vec<_> = stub
        .requests()
        .into_iter()
        .filter(|r| r.path.starts_with("/ilink/bot/sendmessage"))
        .collect();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].json()["msg"]["item_list"][0]["type"], 1);
    assert_eq!(
        sends[0].json()["msg"]["item_list"][0]["text_item"]["text"],
        "这是说明"
    );

    let item = sends[1].json();
    let item = &item["msg"]["item_list"][0];
    assert_eq!(item["type"], 4);
    assert_eq!(item["file_item"]["file_name"], "报告.csv");
    // 文件报明文长度（字符串，服务端按它显示大小）。
    assert_eq!(item["file_item"]["len"], plain.len().to_string());
}

#[tokio::test]
async fn a_failed_file_does_not_block_the_next_one() {
    let (_dir, path) = temp_file("a.txt", b"hello");
    let stub = StubIlink::start(|path, _| match path {
        // 上传地址申请失败：这一条就发不出去。
        p if p.starts_with("/ilink/bot/getuploadurl") => json!({"ret": -2, "errmsg": "nope"}),
        _ => json!({"ret": 0, "message_id": 1}),
    })
    .await;
    let adapter = adapter(&stub.base_url);

    let err = adapter
        .send_files("abc@im.wechat", &[(&path, None), (&path, None)], None)
        .await
        .expect_err("both fail");
    // 两个都试过（不是第一个失败就中止），错误里各点一次名。
    let text = err.to_string();
    assert_eq!(text.matches("a.txt").count(), 2, "{text}");
    assert_eq!(stub.count("/ilink/bot/getuploadurl"), 2);
}

// ── 入站 ──────────────────────────────────────────────────────────

#[tokio::test]
async fn receiver_emits_one_event_per_user_message() {
    let stub = StubIlink::start(|path, call| match path {
        p if p.starts_with("/ilink/bot/getupdates") => {
            if call == 0 {
                json!({
                    "ret": 0,
                    "get_updates_buf": "cursor-1",
                    "msgs": [
                        {
                            "message_id": 11,
                            "from_user_id": "abc@im.wechat",
                            "message_type": 1,
                            "create_time_ms": 1_767_000_000_000i64,
                            "context_token": "ctx-9",
                            "item_list": [{"type": 1, "text_item": {"text": "你好呀"}}],
                        },
                        // bot 自己的回显：不能进来，否则自激。
                        {
                            "message_id": 12,
                            "from_user_id": "bot@im.bot",
                            "message_type": 2,
                            "item_list": [{"type": 1, "text_item": {"text": "我是 bot"}}],
                        }
                    ]
                })
            } else {
                json!({"ret": 0, "msgs": []})
            }
        }
        _ => json!({"ret": 0}),
    })
    .await;
    let adapter = Arc::new(adapter(&stub.base_url));

    let (tx, mut rx) = mpsc::channel(8);
    let cancel = CancellationToken::new();
    let runner = {
        let adapter = Arc::clone(&adapter);
        let cancel = cancel.clone();
        tokio::spawn(async move { adapter.run_receiver(tx, cancel).await })
    };

    let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("an event arrives")
        .expect("channel open");
    let ChannelEvent::Message(msg) = event else {
        panic!("expected a message event");
    };
    assert_eq!(msg.external_chat_id, "abc@im.wechat");
    assert_eq!(msg.external_message_id.as_deref(), Some("11"));

    // 第二轮轮询会带上服务端给的游标（`get_updates_buf` 原样回传）。
    let mut waited = 0;
    while stub.count("/ilink/bot/getupdates") < 2 && waited < 200 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 1;
    }
    let second = stub
        .requests()
        .into_iter()
        .filter(|r| r.path.starts_with("/ilink/bot/getupdates"))
        .nth(1)
        .expect("second poll captured");
    assert_eq!(second.json()["get_updates_buf"], "cursor-1");

    cancel.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), runner)
        .await
        .expect("receiver exits on cancel")
        .expect("receiver task ok")
        .expect("receiver returns ok");

    // 启动时通知了一次服务端（失败也不算错）。
    assert_eq!(stub.count("/ilink/bot/msg/notifystart"), 1);
}

#[tokio::test]
async fn inbound_context_token_is_reused_on_reply() {
    let stub = StubIlink::start(|path, call| match path {
        p if p.starts_with("/ilink/bot/getupdates") => {
            if call == 0 {
                json!({
                    "ret": 0,
                    "get_updates_buf": "c",
                    "msgs": [{
                        "message_id": 1,
                        "from_user_id": "abc@im.wechat",
                        "message_type": 1,
                        "context_token": "ctx-abc",
                        "item_list": [{"type": 1, "text_item": {"text": "hi"}}],
                    }]
                })
            } else {
                json!({"ret": 0, "msgs": []})
            }
        }
        _ => json!({"ret": 0, "message_id": 5}),
    })
    .await;
    let adapter = Arc::new(adapter(&stub.base_url));

    let (tx, mut rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let runner = {
        let adapter = Arc::clone(&adapter);
        let cancel = cancel.clone();
        tokio::spawn(async move { adapter.run_receiver(tx, cancel).await })
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await;

    adapter
        .send_message(
            "abc@im.wechat",
            vec![ContentBlock::Text {
                text: "收到".into(),
            }],
            None,
        )
        .await
        .expect("reply goes out");
    let sent = stub.find("/ilink/bot/sendmessage");
    assert_eq!(sent.json()["msg"]["context_token"], "ctx-abc");

    cancel.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), runner).await;
}

// ── 探活 ──────────────────────────────────────────────────────────

#[tokio::test]
async fn readiness_probe_does_not_consume_the_message_cursor() {
    let stub = StubIlink::start(|_, _| json!({"ret": 0})).await;
    let adapter = adapter(&stub.base_url);

    assert!(adapter.await_ready(std::time::Duration::from_secs(2)).await);
    // 拿 getupdates 探活会推进游标、把消息吃掉——所以只许用 notifystart。
    assert_eq!(stub.count("/ilink/bot/getupdates"), 0);
    assert_eq!(stub.count("/ilink/bot/msg/notifystart"), 1);
}

#[tokio::test]
async fn readiness_probe_fails_on_a_stale_token() {
    let stub = StubIlink::start(|_, _| json!({"errcode": -14})).await;
    let adapter = adapter(&stub.base_url);

    assert!(!adapter.await_ready(std::time::Duration::from_secs(2)).await);
}

// ── 入站媒体下载 ──────────────────────────────────────────────────

/// 把明文加密后放到假 CDN 上，返回这个媒体引用的不透明 key。
async fn hosted_media(plain: &[u8], key: [u8; 16]) -> CdnStub {
    let ciphertext = media::encrypt(&key, plain);
    CdnStub::start(ciphertext, Vec::new()).await
}

/// 媒体引用的不透明 key。`full_url` 为空时下载会走「CDN 基址 + 参数」拼接。
fn media_ref(key: [u8; 16], full_url: Option<&str>) -> String {
    use base64::Engine as _;
    media::MediaKey {
        encrypt_query_param: "p".to_string(),
        // 服务端两种编码都见过，这里用「base64(十六进制密钥字符串)」那一种。
        aes_key: base64::engine::general_purpose::STANDARD
            .encode(key.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        full_url: full_url.map(str::to_string),
    }
    .encode()
}

#[tokio::test]
async fn download_message_file_decrypts_and_sanitizes_the_name() {
    let plain = b"col1,col2\n1,2\n";
    let cdn = hosted_media(plain, [7u8; 16]).await;
    let stub = StubIlink::start(|_, _| json!({"ret": 0})).await;
    let adapter = adapter(&stub.base_url).with_cdn_base(&cdn.base_url);
    let dir = tempfile::tempdir().unwrap();

    let fetched = adapter
        .download_message_file(
            "m-1",
            &media_ref([7u8; 16], None),
            "../../报告.csv",
            dir.path(),
            1024,
        )
        .await
        .expect("download succeeds");
    let crate::channels::FileFetch::Saved(path) = fetched else {
        panic!("expected a saved file");
    };
    // 名字只留文件名部分：路径穿越不生效。
    assert_eq!(path.file_name().unwrap(), "报告.csv");
    assert_eq!(path.parent().unwrap(), dir.path());
    assert_eq!(std::fs::read(&path).unwrap(), plain);
}

#[tokio::test]
async fn an_oversize_attachment_writes_nothing() {
    let cdn = hosted_media(&[0u8; 4096], [9u8; 16]).await;
    let stub = StubIlink::start(|_, _| json!({"ret": 0})).await;
    let adapter = adapter(&stub.base_url).with_cdn_base(&cdn.base_url);
    let dir = tempfile::tempdir().unwrap();

    let fetched = adapter
        .download_message_file(
            "m-2",
            &media_ref([9u8; 16], None),
            "big.bin",
            dir.path(),
            64,
        )
        .await
        .expect("cap is enforced, not an error");
    assert!(matches!(fetched, crate::channels::FileFetch::Oversize));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn a_key_pointing_at_an_internal_address_is_ignored() {
    // 占位符能出现在用户自己打的文本里，key 里的地址必须不可信：
    // 指向内网就退回 CDN 拼接，绝不按它去请求。
    let cdn = hosted_media(b"ok", [4u8; 16]).await;
    let stub = StubIlink::start(|_, _| json!({"ret": 0})).await;
    let adapter = adapter(&stub.base_url).with_cdn_base(&cdn.base_url);
    let dir = tempfile::tempdir().unwrap();

    let fetched = adapter
        .download_message_file(
            "m-5",
            &media_ref([4u8; 16], Some("https://127.0.0.1:1/secret")),
            "a.txt",
            dir.path(),
            1024,
        )
        .await
        .expect("falls back to the CDN base");
    let crate::channels::FileFetch::Saved(path) = fetched else {
        panic!("expected a saved file");
    };
    assert_eq!(std::fs::read(&path).unwrap(), b"ok");
}

#[tokio::test]
async fn a_foreign_media_key_is_rejected() {
    let stub = StubIlink::start(|_, _| json!({"ret": 0})).await;
    let adapter = adapter(&stub.base_url);
    let dir = tempfile::tempdir().unwrap();

    let err = adapter
        .download_message_file("m-3", "not-a-media-key", "x.txt", dir.path(), 1024)
        .await
        .expect_err("foreign key must fail");
    assert!(err.to_string().contains("媒体引用"), "{err}");
}

#[tokio::test]
async fn download_message_image_returns_an_image_block() {
    let png = {
        use image::ImageEncoder as _;
        let mut buf = Vec::new();
        image::codecs::png::PngEncoder::new(&mut buf)
            .write_image(
                &[255, 0, 0, 255, 0, 255, 0, 255],
                2,
                1,
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        buf
    };
    let cdn = hosted_media(&png, [3u8; 16]).await;
    let stub = StubIlink::start(|_, _| json!({"ret": 0})).await;
    let adapter = adapter(&stub.base_url).with_cdn_base(&cdn.base_url);

    let block = adapter
        .download_message_image("m-4", &media_ref([3u8; 16], None))
        .await
        .expect("image downloads");
    let ContentBlock::ImageUrl { image_url } = block else {
        panic!("expected an image block");
    };
    assert!(
        image_url.url.starts_with("data:image/png;base64,"),
        "{image_url:?}"
    );
}
