//! 测试用的两个假服务端：iLink JSON 接口（`StubIlink`）与 CDN（`CdnStub`）。
//!
//! `StubIlink` 只回 JSON，响应由 `router(path, 该 path 第几次被调)` 决定；
//! `CdnStub` 回原始字节并可直接配响应头——上传成功的标志是 200 加
//! `x-encrypted-param` 头，下载要拿密文比明文，都不适合走 JSON 路由。

use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 一次收到的 HTTP 请求（裸字节体，JSON 与二进制共用一份读取）。
#[derive(Clone, Debug)]
pub(super) struct RawRequest {
    pub method: String,
    pub path: String,
    pub headers: String,
    pub body: Vec<u8>,
}

impl RawRequest {
    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }

    /// 头里某个字段的值（小写名字，大小写不敏感）。
    pub(super) fn header(&self, name: &str) -> Option<String> {
        let needle = format!("{}:", name.to_ascii_lowercase());
        self.headers.lines().find_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower.strip_prefix(&needle).map(|v| v.trim().to_string())
        })
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<RawRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            // 连接池里被提前关掉的连接：没有请求内容。
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4) {
            break pos;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut parts = headers.lines().next().unwrap().split_whitespace();
    let method = parts.next().unwrap().to_string();
    let path = parts.next().unwrap().to_string();
    let content_length: usize = headers
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(RawRequest {
        method,
        path,
        headers,
        body,
    })
}

// ── iLink JSON 接口 ────────────────────────────────────────────────

/// 假 iLink：请求都记下来，响应交给 `router(path, 该 path 第几次被调)`。
pub(super) struct StubIlink {
    pub base_url: String,
    requests: Arc<Mutex<Vec<RawRequest>>>,
}

impl StubIlink {
    pub(super) async fn start(
        router: impl Fn(&str, usize) -> Value + Send + Sync + 'static,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs = Arc::clone(&requests);
        let router = Arc::new(router);
        let hits: Arc<Mutex<std::collections::HashMap<String, usize>>> =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let reqs = Arc::clone(&reqs);
                let router = Arc::clone(&router);
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    let Some(captured) = read_request(&mut sock).await else {
                        // 连接池里被提前关掉的空连接：不是请求，跳过。
                        return;
                    };
                    let count = {
                        let mut map = hits.lock().unwrap();
                        let entry = map.entry(captured.path.clone()).or_insert(0);
                        *entry += 1;
                        *entry - 1
                    };
                    let body = router(&captured.path, count);
                    reqs.lock().unwrap().push(captured);
                    let payload = body.to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(payload.as_bytes()).await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            requests,
        }
    }

    pub(super) fn requests(&self) -> Vec<RawRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub(super) fn find(&self, path_prefix: &str) -> RawRequest {
        self.requests()
            .into_iter()
            .find(|r| r.path.starts_with(path_prefix))
            .unwrap_or_else(|| panic!("no request to {path_prefix}* captured"))
    }

    pub(super) fn count(&self, path_prefix: &str) -> usize {
        self.requests()
            .iter()
            .filter(|r| r.path.starts_with(path_prefix))
            .count()
    }
}

// ── CDN（上传下载走原始字节） ──────────────────────────────────────

/// 假 CDN：所有请求都回同一份字节与响应头。
pub(super) struct CdnStub {
    pub base_url: String,
    requests: Arc<Mutex<Vec<RawRequest>>>,
}

impl CdnStub {
    pub(super) async fn start(body: Vec<u8>, headers: Vec<(String, String)>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs = Arc::clone(&requests);
        let body = Arc::new(body);
        let headers = Arc::new(headers);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let reqs = Arc::clone(&reqs);
                let body = Arc::clone(&body);
                let headers = Arc::clone(&headers);
                tokio::spawn(async move {
                    let Some(captured) = read_request(&mut sock).await else {
                        return;
                    };
                    reqs.lock().unwrap().push(captured);
                    let mut head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n",
                        body.len()
                    );
                    for (name, value) in headers.iter() {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            requests,
        }
    }

    pub(super) fn requests(&self) -> Vec<RawRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub(super) fn only_request(&self) -> RawRequest {
        let requests = self.requests();
        assert_eq!(requests.len(), 1, "expected exactly one CDN request");
        requests.into_iter().next().unwrap()
    }
}
