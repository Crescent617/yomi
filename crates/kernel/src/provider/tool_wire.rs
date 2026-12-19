//! Tool projection wire helpers.

use super::tool_mode::ToolProjectionPlan;
use crate::types::ToolDefinition;
use std::collections::HashMap;
use std::sync::Arc;

/// Map `flush_after_index` to delta bucket.
pub fn deltas_by_index(plan: &ToolProjectionPlan) -> HashMap<usize, &[Arc<ToolDefinition>]> {
    plan.deltas
        .iter()
        .map(|(idx, tools)| (*idx, tools.as_slice()))
        .collect()
}

/// Sorted tool names.
pub fn sorted_tool_names(tools: &[Arc<ToolDefinition>]) -> Vec<String> {
    let mut names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

/// Deterministic `tool_search_call` id.
pub fn tool_search_call_id(flush_after_index: usize, names: &[String]) -> String {
    let seed = format!("yomi_tool_load:{flush_after_index}:{}", names.join(","));
    let hash = blake3::hash(seed.as_bytes()).to_hex();
    format!("yomi_tool_load_{}", &hash.as_str()[..16])
}

#[cfg(test)]
pub(crate) mod test_support {
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Clone)]
    pub(crate) struct CapturedRequest {
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Value,
    }

    impl CapturedRequest {
        pub(crate) fn header_values(&self, name: &str) -> Vec<&str> {
            self.headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect()
        }
    }

    pub(crate) struct MockServer {
        pub(crate) endpoint: String,
        pub(crate) requests: Arc<Mutex<Vec<CapturedRequest>>>,
        pub(crate) calls: Arc<AtomicUsize>,
    }

    impl MockServer {
        pub(crate) fn captured(&self) -> Vec<CapturedRequest> {
            self.requests.lock().unwrap().clone()
        }

        pub(crate) fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    /// Minimal HTTP/1.1 mock; responder picks status, content type, body.
    pub(crate) async fn spawn_mock_server<F>(responder: F) -> MockServer
    where
        F: Fn(usize, &Value) -> (&'static str, &'static str, String) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let responder = Arc::new(responder);
        let srv_requests = Arc::clone(&requests);
        let srv_calls = Arc::clone(&calls);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let requests = Arc::clone(&srv_requests);
                let calls = Arc::clone(&srv_calls);
                let responder = Arc::clone(&responder);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) =
                            buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                        {
                            break pos;
                        }
                    };
                    let raw_headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut headers = Vec::new();
                    for line in raw_headers.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.push((k.trim().to_string(), v.trim().to_string()));
                        }
                    }
                    let content_length: usize = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.parse().ok())
                        .unwrap_or(0);
                    while buf.len() - header_end < content_length {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let Ok(body) = serde_json::from_slice::<Value>(
                        &buf[header_end..header_end + content_length],
                    ) else {
                        return;
                    };
                    let captured = CapturedRequest { headers, body };
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    requests.lock().unwrap().push(captured.clone());
                    let (status, content_type, resp_body) = responder(n, &captured.body);
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        MockServer {
            endpoint: format!("http://{addr}"),
            requests,
            calls,
        }
    }

    pub(crate) fn sse_response(body: &str) -> (&'static str, &'static str, String) {
        ("200 OK", "text/event-stream", body.to_string())
    }

    pub(crate) fn error_400(message: &str) -> (&'static str, &'static str, String) {
        (
            "400 Bad Request",
            "application/json",
            serde_json::json!({"error": {"message": message}}).to_string(),
        )
    }

    pub(crate) async fn drain_stream(
        stream: crate::provider::ModelStream,
    ) -> Result<Vec<crate::provider::ModelStreamItem>, crate::provider::ProviderError> {
        use futures::StreamExt as _;
        let mut stream = stream;
        let mut items = Vec::new();
        while let Some(item) = stream.next().await {
            items.push(item?);
        }
        Ok(items)
    }

    pub(crate) fn streamed_text(items: &[crate::provider::ModelStreamItem]) -> String {
        items
            .iter()
            .filter_map(|item| match item {
                crate::provider::ModelStreamItem::Chunk(crate::event::ContentChunk::Text(t)) => {
                    Some(t.as_str())
                }
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "tool_wire_test.rs"]
mod tests;
