//! Tests for socket auth (hash/verify) and the ws handshake gate.

use super::super::{
    auth_verifier, bind, connect_with_token, hash_password, recv_frame, send_frame, SocketAddr,
};
use super::*;
use crate::wire::WireMsg;

// ── hash / verifier ─────────────────────────────────────────────────────

#[test]
fn hash_password_format() {
    let hash = hash_password("secret");
    let hex = hash.strip_prefix("blake3:").unwrap();
    assert_eq!(hex.len(), 64);
    assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    // Stable: same input, same hash.
    assert_eq!(hash, hash_password("secret"));
    assert_ne!(hash, hash_password("other"));
}

#[test]
fn verifier_accepts_correct_password() {
    let verify = auth_verifier(&hash_password("correct horse"));
    assert!(verify("correct horse"));
    assert!(!verify("wrong"));
    assert!(!verify(""));
}

#[test]
fn verifier_tolerates_bare_hex_and_case() {
    let bare = blake3::hash(b"pw").to_hex().to_string();
    assert!(auth_verifier(&bare)("pw"));
    // Optional prefix and case-insensitive hex.
    let prefixed_upper = format!("blake3:{}", bare.to_uppercase());
    assert!(auth_verifier(&prefixed_upper)("pw"));
    // Surrounding whitespace.
    assert!(auth_verifier(&format!("  {bare} \n"))("pw"));
}

#[test]
fn verifier_fails_closed_on_malformed_hash() {
    let verify = auth_verifier("not-a-hash");
    assert!(!verify("not-a-hash"));
    assert!(!verify("anything"));
}

#[test]
fn hash_format_validation() {
    let hex = blake3::hash(b"pw").to_hex().to_string();
    // Canonical, bare hex, uppercase, surrounding whitespace.
    assert!(is_valid_hash_format(&format!("blake3:{hex}")));
    assert!(is_valid_hash_format(&hex));
    assert!(is_valid_hash_format(&hex.to_uppercase()));
    assert!(is_valid_hash_format(&format!("  blake3:{hex} \n")));
    // Malformed: non-hex, wrong length, garbage, empty.
    assert!(!is_valid_hash_format("not-a-hash"));
    assert!(!is_valid_hash_format(&format!("blake3:g{}", &hex[1..])));
    assert!(!is_valid_hash_format(&hex[..63]));
    assert!(!is_valid_hash_format(&format!("{hex}00")));
    assert!(!is_valid_hash_format(""));
    assert!(!is_valid_hash_format("blake3:"));
}

#[test]
fn bearer_token_extraction() {
    assert_eq!(bearer_token("Bearer abc"), Some("abc"));
    // RFC 6750: scheme is case-insensitive.
    assert_eq!(bearer_token("bearer abc"), Some("abc"));
    assert_eq!(bearer_token("BEARER abc"), Some("abc"));
    assert_eq!(bearer_token("Bearer  abc"), Some("abc"));
    assert_eq!(bearer_token("Basic abc"), None);
    assert_eq!(bearer_token("Bearer"), None);
    assert_eq!(bearer_token(""), None);
}

#[test]
fn generate_token_is_random_and_ulid_sized() {
    let a = generate_token();
    let b = generate_token();
    assert_eq!(a.len(), 26);
    assert_ne!(a, b);
    assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
}

// ── ws handshake gate ───────────────────────────────────────────────────

/// Bind a ws listener on an ephemeral port; return its `host:port`.
async fn bind_ws(auth: Option<AuthVerifier>) -> (String, super::super::Listener) {
    let listener = bind(&SocketAddr::Ws("127.0.0.1:0".into()), auth)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (addr, listener)
}

/// Accept one connection, expect a Ping, answer with a Pong.
async fn ping_pong_once(listener: super::super::Listener) {
    let (stream, _) = listener.accept().await.unwrap();
    let (mut r, mut w) = stream.into_split();
    let msg = recv_frame(&mut r).await.unwrap();
    assert_eq!(msg, WireMsg::Ping);
    send_frame(&mut w, &WireMsg::Pong).await.unwrap();
}

async fn client_ping(addr: &str, token: Option<&str>) -> std::io::Result<()> {
    let stream = connect_with_token(&SocketAddr::Ws(addr.into()), token).await?;
    let (mut r, mut w) = stream.into_split();
    send_frame(&mut w, &WireMsg::Ping).await?;
    let msg = recv_frame(&mut r).await?;
    assert_eq!(msg, WireMsg::Pong);
    Ok(())
}

#[tokio::test]
async fn ws_without_auth_accepts_any_client() {
    let (addr, listener) = bind_ws(None).await;
    let server = tokio::spawn(ping_pong_once(listener));
    client_ping(&addr, None).await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn ws_with_auth_rejects_missing_token() {
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(async move {
        // The handshake is rejected, so accept() errors instead of
        // producing a stream.
        assert!(listener.accept().await.is_err());
    });
    let start = std::time::Instant::now();
    let err = client_ping(&addr, None).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    server.await.unwrap();
    // Failed handshakes are held back to throttle online brute force.
    assert!(start.elapsed() >= super::super::WS_HANDSHAKE_FAILURE_DELAY);
}

#[tokio::test]
async fn ws_with_auth_rejects_wrong_token() {
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(async move {
        assert!(listener.accept().await.is_err());
    });
    let err = client_ping(&addr, Some("nope")).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    server.await.unwrap();
}

#[tokio::test]
async fn ws_with_auth_accepts_correct_token() {
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(ping_pong_once(listener));
    client_ping(&addr, Some("s3cret")).await.unwrap();
    server.await.unwrap();
}

// ── 子协议凭据（浏览器路径） ─────────────────────────────────────────────

use futures::{SinkExt, StreamExt};

#[test]
fn subprotocol_token_reads_the_offered_list() {
    assert_eq!(
        subprotocol_token("yomi.v1, yomi.auth.pw-123"),
        Some("pw-123")
    );
    assert_eq!(subprotocol_token("yomi.auth.pw-123"), Some("pw-123"));
    // 前后空白与大小写无关的部分都不该被误读。
    assert_eq!(
        subprotocol_token("  yomi.v1 ,  yomi.auth. tok "),
        Some("tok")
    );
    assert_eq!(subprotocol_token("yomi.v1"), None);
    assert_eq!(subprotocol_token("yomi.auth."), None);
    assert_eq!(subprotocol_token(""), None);
}

#[test]
fn subprotocol_offer_detects_the_supported_one() {
    assert!(offers_subprotocol("yomi.v1"));
    assert!(offers_subprotocol("yomi.auth.tok, yomi.v1"));
    assert!(!offers_subprotocol("yomi.auth.tok"));
    assert!(!offers_subprotocol("yomi.v2"));
}

/// 浏览器风格的客户端：子协议带 token，可选再带一个 Authorization 头。
/// 返回 (连接, 服务端回显的子协议)。
async fn connect_via_subprotocol(
    addr: &str,
    offered: &str,
    bearer: Option<&str>,
) -> std::io::Result<(
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Option<String>,
)> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::{header, HeaderValue};
    let mut request = format!("ws://{addr}").into_client_request().unwrap();
    request.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_str(offered).unwrap(),
    );
    if let Some(token) = bearer {
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
    }
    let (ws, response) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;
    let echoed = response
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok((ws, echoed))
}

async fn client_via_subprotocol(addr: &str, offered: &str) -> std::io::Result<Option<String>> {
    connect_via_subprotocol(addr, offered, None)
        .await
        .map(|(ws, echoed)| {
            drop(ws);
            echoed
        })
}

#[tokio::test]
async fn ws_accepts_token_from_subprotocol_and_echoes_protocol() {
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

    let echoed = client_via_subprotocol(&addr, "yomi.v1, yomi.auth.s3cret")
        .await
        .unwrap();
    assert_eq!(echoed.as_deref(), Some("yomi.v1"));
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn ws_rejects_wrong_token_from_subprotocol() {
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(async move {
        assert!(
            listener.accept().await.is_err(),
            "handshake must be rejected"
        );
    });

    assert!(client_via_subprotocol(&addr, "yomi.v1, yomi.auth.nope")
        .await
        .is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn ws_subprotocol_session_carries_wire_frames() {
    // 握手只是开始：子协议鉴权通过后，连接上跑的是正常 wire 帧。
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut r, mut w) = stream.into_split();
        assert_eq!(recv_frame(&mut r).await.unwrap(), WireMsg::Ping);
        send_frame(&mut w, &WireMsg::Pong).await.unwrap();
    });

    let (mut ws, echoed) = connect_via_subprotocol(&addr, "yomi.v1, yomi.auth.s3cret", None)
        .await
        .unwrap();
    assert_eq!(echoed.as_deref(), Some("yomi.v1"));

    let payload = serde_json::to_vec(&WireMsg::Ping).unwrap();
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    ws.send(tokio_tungstenite::tungstenite::Message::Binary(
        frame.into(),
    ))
    .await
    .unwrap();

    let reply = ws.next().await.unwrap().unwrap();
    let tokio_tungstenite::tungstenite::Message::Binary(reply) = reply else {
        panic!("expected binary frame, got {reply:?}");
    };
    let (len_bytes, body) = reply.split_at(4);
    let len = u32::from_be_bytes(len_bytes.try_into().unwrap()) as usize;
    assert_eq!(
        serde_json::from_slice::<WireMsg>(&body[..len]).unwrap(),
        WireMsg::Pong
    );
    server.await.unwrap();
}

#[tokio::test]
async fn ws_without_supported_subprotocol_offered_echoes_nothing() {
    // 只带凭据不 offer `yomi.v1`：服务端授通过、但不回显，客户端按规范
    // 判连接失败（浏览器同样如此）——服务端侧留一行 debug 供排障。
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

    let err = client_via_subprotocol(&addr, "yomi.auth.s3cret")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no subprotocol"), "{err}");
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn ws_subprotocol_token_wins_over_a_bad_bearer_header() {
    // 坏头不该压掉有效子协议：两个来源都试，任一通过即放行。
    let verify = auth_verifier(&hash_password("s3cret"));
    let (addr, listener) = bind_ws(Some(verify)).await;
    let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

    let (ws, echoed) =
        connect_via_subprotocol(&addr, "yomi.v1, yomi.auth.s3cret", Some("stale-token"))
            .await
            .unwrap();
    drop(ws);
    assert_eq!(echoed.as_deref(), Some("yomi.v1"));
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn ws_subprotocol_client_accepted_when_auth_is_off() {
    let (addr, listener) = bind_ws(None).await;
    let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

    let echoed = client_via_subprotocol(&addr, "yomi.v1, yomi.auth.whatever")
        .await
        .unwrap();
    assert_eq!(echoed.as_deref(), Some("yomi.v1"));
    server.await.unwrap().unwrap();
}
