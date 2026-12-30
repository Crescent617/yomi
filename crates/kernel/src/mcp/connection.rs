//! 单连接建立、owner 任务、进程树收尾与 RPC 收发。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CancelledNotification, CancelledNotificationParam,
    ClientCapabilities, ClientConfig, ClientJsonRpcMessage, ClientNotification, ClientRequest,
    ErrorCode, ErrorData, Implementation, ListToolsRequest, PaginatedRequestParams,
    ProtocolVersion, RequestId, ServerResult, Tool as RmcpTool,
};
#[allow(deprecated)]
use rmcp::model::{ListRootsRequestMethod, ListRootsResult};
use rmcp::service::{
    serve_client_with_lifecycle_and_ct, ClientLifecycleMode, NotificationContext, Peer,
    PeerRequestOptions, RequestContext, RoleClient, RunningService, Service, ServiceError,
    ServiceRole,
};
use rmcp::transport::common::client_side_sse::BoxedSseResponse;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport};
use rmcp::ClientHandler;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::config::{redact_secrets, McpServerConfig};
use super::tool::{map_call_tool_result, redact_tool_output};
use crate::types::ToolOutput;
use crate::utils::process::{
    kill_process_tree_sync, terminate_tree, ProcessTree, CANCEL_GRACE, TERMINATE_GRACE,
};

const STDERR_TAIL_BYTES: usize = 2048;
const MAX_LIST_PAGES: usize = 64;
const SESSION_EXPIRED_MESSAGE: &str = "Session expired (HTTP 404)";
const MAX_REDIRECTS: usize = 10;
/// `close_and_wait` 在 `close_timeout` 之外的 owner 收尾宽限。
pub(crate) const CLOSE_DRAIN_GRACE_SECS: u64 = 8;
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_millis(800);
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_millis(700);
const DROP_CANCEL_TIMEOUT: Duration = Duration::from_millis(1500);

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// `list_changed` 通知中枢：按键去重的脏集合 + `Notify` 唤醒，同步非阻塞且不丢变更触发。
pub(crate) struct CatalogChangeBus {
    pub dirty: StdMutex<HashSet<(String, u64)>>,
    pub wake: tokio::sync::Notify,
}

impl CatalogChangeBus {
    pub(crate) fn new() -> Self {
        Self {
            dirty: StdMutex::new(HashSet::new()),
            wake: tokio::sync::Notify::new(),
        }
    }

    pub(crate) fn notify(&self, server: &str, conn_id: u64) {
        self.dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((server.to_string(), conn_id));
        self.wake.notify_one();
    }
}

/// 部分被逐出/截断边界的密钥片段（缓冲左右沿与 secret 前后缀按原始字节重叠 ≥4 字节）抹掉。
/// 必须在 `from_utf8_lossy` 之前对原始字节调用：多字节字符截断产生的残缺字节转成 U+FFFD 后
/// 锚定字符串两端的匹配会失配；字节切片无 UTF-8 字符边界约束，先算左右匹配区间再一次拼接，
/// 避免前一个 secret 的 `***` 替换改变后一个 secret 的边缘锚点。
fn redact_partial_edge_secrets(raw: &[u8], secrets: &[String]) -> Vec<u8> {
    let mut sorted: Vec<&[u8]> = secrets
        .iter()
        .map(String::as_bytes)
        .filter(|s| s.len() >= 4)
        .collect();
    sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    sorted.dedup();

    let mut left_len = 0usize;
    for sb in &sorted {
        for start in 0..=sb.len() - 4 {
            let suffix_len = sb.len() - start;
            if suffix_len <= raw.len() && raw.starts_with(&sb[start..]) {
                left_len = left_len.max(suffix_len);
                break;
            }
        }
    }
    let mut right_len = 0usize;
    for sb in &sorted {
        for k in (4..=sb.len()).rev() {
            if k <= raw.len() && raw.ends_with(&sb[..k]) {
                right_len = right_len.max(k);
                break;
            }
        }
    }

    if left_len == 0 && right_len == 0 {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(raw.len().saturating_add(6));
    if right_len == 0 {
        out.extend_from_slice(b"***");
        out.extend_from_slice(&raw[left_len..]);
    } else if left_len == 0 {
        out.extend_from_slice(&raw[..raw.len() - right_len]);
        out.extend_from_slice(b"***");
    } else if left_len + right_len <= raw.len() {
        out.extend_from_slice(b"***");
        out.extend_from_slice(&raw[left_len..raw.len() - right_len]);
        out.extend_from_slice(b"***");
    } else {
        out.extend_from_slice(b"***");
    }
    out
}

#[derive(Clone)]
pub(crate) struct StderrTail {
    inner: Arc<StdMutex<VecDeque<u8>>>,
    cap: usize,
    secrets: Vec<String>,
}

impl Default for StderrTail {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl StderrTail {
    pub(crate) fn new(secrets: Vec<String>) -> Self {
        let max_secret = secrets.iter().map(String::len).max().unwrap_or(0);
        Self {
            inner: Arc::new(StdMutex::new(VecDeque::new())),
            // 4 字节/字符上界 + 最长密钥，保证最终 2048 字符窗口起点之前的完整密钥不被截断。
            cap: STDERR_TAIL_BYTES * 4 + max_secret.max(1),
            secrets,
        }
    }

    pub(crate) fn push(&self, chunk: &[u8]) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.extend(chunk.iter().copied());
        while guard.len() > self.cap {
            guard.pop_front();
        }
    }

    pub(crate) fn text(&self) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return None;
        }
        let bytes: Vec<u8> = guard.iter().copied().collect();
        drop(guard);
        // 先对原始字节做边缘片段脱敏，再经 UTF-8 有损转换与全量脱敏，最后截末 2048 个字符。
        let edge_redacted = redact_partial_edge_secrets(&bytes, &self.secrets);
        let raw = String::from_utf8_lossy(&edge_redacted);
        let cleaned = redact_secrets(&raw, &self.secrets);
        let mut rev: Vec<char> = cleaned.chars().rev().take(STDERR_TAIL_BYTES).collect();
        rev.reverse();
        let tail: String = rev.into_iter().collect();
        let trimmed = tail.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

pub(crate) struct McpClientHandler {
    server_name: String,
    protocol_version: ProtocolVersion,
    changes: Arc<CatalogChangeBus>,
    conn_id: u64,
}

impl ClientHandler for McpClientHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("yomi", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(self.protocol_version.clone())
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + '_ {
        // 同步写脏集合后唤醒事件任务，绝不阻塞 rmcp 读循环。
        self.changes.notify(&self.server_name, self.conn_id);
        std::future::ready(())
    }

    #[allow(deprecated)]
    fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<ListRootsResult, ErrorData>> + '_ {
        std::future::ready(Err(ErrorData::method_not_found::<ListRootsRequestMethod>()))
    }
}

/// 钉住 `supported_protocol_versions`，阻止服务端静默切到其他已知版本。
pub(crate) struct PinnedMcpService {
    inner: McpClientHandler,
}

impl Service<RoleClient> for PinnedMcpService {
    async fn handle_request(
        &self,
        request: <RoleClient as ServiceRole>::PeerReq,
        context: RequestContext<RoleClient>,
    ) -> Result<<RoleClient as ServiceRole>::Resp, ErrorData> {
        <McpClientHandler as Service<RoleClient>>::handle_request(&self.inner, request, context)
            .await
    }

    async fn handle_notification(
        &self,
        notification: <RoleClient as ServiceRole>::PeerNot,
        context: NotificationContext<RoleClient>,
    ) -> Result<(), ErrorData> {
        <McpClientHandler as Service<RoleClient>>::handle_notification(
            &self.inner,
            notification,
            context,
        )
        .await
    }

    fn get_info(&self) -> <RoleClient as ServiceRole>::Info {
        <McpClientHandler as ClientHandler>::get_info(&self.inner)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![self.inner.protocol_version.clone()])
    }
}

pub(crate) fn lifecycle_for(cfg: &McpServerConfig) -> (ClientLifecycleMode, ProtocolVersion) {
    match cfg.protocol.as_str() {
        "2026-07-28" => (
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
            ProtocolVersion::V_2026_07_28,
        ),
        "2025-11-25" => (
            ClientLifecycleMode::Initialize,
            ProtocolVersion::V_2025_11_25,
        ),
        "2025-06-18" => (
            ClientLifecycleMode::Initialize,
            ProtocolVersion::V_2025_06_18,
        ),
        "2025-03-26" => (
            ClientLifecycleMode::Initialize,
            ProtocolVersion::V_2025_03_26,
        ),
        "2024-11-05" => (
            ClientLifecycleMode::Initialize,
            ProtocolVersion::V_2024_11_05,
        ),
        _ => (
            ClientLifecycleMode::Initialize,
            ProtocolVersion::LATEST_WITH_INITIALIZE,
        ),
    }
}

fn clean_reqwest_error_in_place(err: &mut reqwest::Error) {
    if let Some(url) = err.url_mut() {
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_password(None);
    }
}

fn sanitize_http_error(
    err: StreamableHttpError<reqwest::Error>,
) -> StreamableHttpError<reqwest::Error> {
    match err {
        StreamableHttpError::Client(mut e) => {
            clean_reqwest_error_in_place(&mut e);
            StreamableHttpError::Client(e)
        }
        other => other,
    }
}

/// 包装 reqwest `StreamableHttpClient`：在错误进入 rmcp worker 日志/错误链前剥掉 URL。
#[derive(Clone)]
pub(crate) struct RedactingHttpClient(pub reqwest::Client);

impl StreamableHttpClient for RedactingHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        <reqwest::Client as StreamableHttpClient>::post_message(
            &self.0,
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
        )
        .await
        .map_err(sanitize_http_error)
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        <reqwest::Client as StreamableHttpClient>::post_message_with_max_sse_event_size(
            &self.0,
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            max_sse_event_size,
        )
        .await
        .map_err(sanitize_http_error)
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        <reqwest::Client as StreamableHttpClient>::post_message_with_response_limits(
            &self.0,
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            limits,
        )
        .await
        .map_err(sanitize_http_error)
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        <reqwest::Client as StreamableHttpClient>::delete_session(
            &self.0,
            uri,
            session_id,
            auth_header,
            custom_headers,
        )
        .await
        .map_err(sanitize_http_error)
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, StreamableHttpError<Self::Error>> {
        <reqwest::Client as StreamableHttpClient>::get_stream(
            &self.0,
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
        )
        .await
        .map_err(sanitize_http_error)
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxedSseResponse, StreamableHttpError<Self::Error>> {
        <reqwest::Client as StreamableHttpClient>::get_stream_with_max_sse_event_size(
            &self.0,
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
            max_sse_event_size,
        )
        .await
        .map_err(sanitize_http_error)
    }
}

fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let preserves_body = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|original| original.origin() == attempt.url().origin());
        if !preserves_body || !same_origin {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("exceeded {MAX_REDIRECTS} redirects"))
        } else {
            attempt.follow()
        }
    })
}

fn chain_is_session_expired(err: &(dyn StdError + 'static)) -> bool {
    if let Some(http_err) = err.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
        if matches!(http_err, StreamableHttpError::SessionExpired) {
            return true;
        }
    }
    // ServiceError::McpError 未标 #[source]，需手动取出 ErrorData；其余经 source() 链遍历。
    let mcp_data =
        err.downcast_ref::<ErrorData>()
            .or_else(|| match err.downcast_ref::<ServiceError>() {
                Some(ServiceError::McpError(data)) => Some(data),
                _ => None,
            });
    if let Some(data) = mcp_data {
        if data.code == ErrorCode::INTERNAL_ERROR
            && data.message.as_ref() == SESSION_EXPIRED_MESSAGE
        {
            return true;
        }
    }
    err.source().is_some_and(chain_is_session_expired)
}

pub(crate) fn is_session_expired_service_error(err: &ServiceError) -> bool {
    chain_is_session_expired(err)
}

struct ProcessTreeDropGuard {
    tree: ProcessTree,
    armed: bool,
}

impl ProcessTreeDropGuard {
    fn new(tree: ProcessTree) -> Self {
        Self { tree, armed: true }
    }

    fn tree(&self) -> &ProcessTree {
        &self.tree
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessTreeDropGuard {
    fn drop(&mut self) {
        if self.armed {
            kill_process_tree_sync(&self.tree);
        }
    }
}

struct StdioOwnerParts {
    child: Child,
    tree_guard: ProcessTreeDropGuard,
    stderr_handle: Option<JoinHandle<()>>,
}

struct StdioChildGuard {
    inner: Option<StdioOwnerParts>,
}

impl StdioChildGuard {
    fn take_parts(&mut self) -> Option<StdioOwnerParts> {
        self.inner.take()
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.inner.as_mut().map(|p| &mut p.child)
    }
}

impl Drop for StdioChildGuard {
    fn drop(&mut self) {
        let Some(mut parts) = self.inner.take() else {
            return;
        };
        let _ = parts.child.start_kill();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                terminate_tree(&mut parts.child, parts.tree_guard.tree(), CANCEL_GRACE).await;
                parts.tree_guard.disarm();
            });
        }
        // 无 runtime 或任务被 drop 时，parts 内 tree_guard Drop 同步补组 SIGKILL。
    }
}

fn spawn_stderr_reader(stderr: ChildStderr, tail: &StderrTail) -> JoinHandle<()> {
    let tail = tail.clone();
    tokio::spawn(async move {
        let mut reader = stderr;
        let mut buf = [0u8; 2048];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => tail.push(&buf[..n]),
            }
        }
    })
}

async fn cleanup_failed_start(
    mut guard: StdioChildGuard,
    close_ct: &CancellationToken,
    grace: Duration,
) {
    close_ct.cancel();
    if let Some(mut parts) = guard.take_parts() {
        terminate_tree(&mut parts.child, parts.tree_guard.tree(), grace).await;
        parts.tree_guard.disarm();
        if let Some(h) = parts.stderr_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
}

async fn run_handshake<S, T, E, A>(
    service: S,
    transport: T,
    lifecycle: ClientLifecycleMode,
    close_ct: CancellationToken,
    startup_timeout: Duration,
    manager_shutdown: CancellationToken,
) -> Result<RunningService<RoleClient, S>, String>
where
    S: Service<RoleClient>,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let serve = serve_client_with_lifecycle_and_ct(service, transport, lifecycle, close_ct);
    tokio::pin!(serve);
    let timer = tokio::time::sleep(startup_timeout);
    tokio::pin!(timer);
    tokio::select! {
        biased;
        res = &mut serve => res.map_err(|e| format!("MCP initialize failed: {e}")),
        () = manager_shutdown.cancelled() => Err("MCP manager is shutting down".to_string()),
        () = &mut timer => Err(format!(
            "MCP initialize timed out after {}s",
            startup_timeout.as_secs()
        )),
    }
}

#[derive(Clone)]
pub(crate) struct ConnectionInfo {
    pub protocol_version: String,
    pub server_info: Option<String>,
    pub instructions: Option<String>,
    pub has_tools_cap: bool,
}

struct ConnActivity {
    active_calls: usize,
    last_used: Instant,
    closing: bool,
}

pub(crate) struct Connection {
    pub id: u64,
    pub server_name: String,
    pub peer: Peer<RoleClient>,
    pub info: ConnectionInfo,
    pub secrets: Vec<String>,
    pub cfg_snapshot: McpServerConfig,
    alive: Arc<AtomicBool>,
    close_ct: CancellationToken,
    closed_rx: watch::Receiver<bool>,
    activity: Arc<StdMutex<ConnActivity>>,
    listed_raw_tools: StdMutex<Option<Vec<RmcpTool>>>,
    list_lock: tokio::sync::Mutex<()>,
}

#[allow(clippy::missing_fields_in_debug)] // 省略内部句柄
impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("id", &self.id)
            .field("server_name", &self.server_name)
            .field("alive", &self.is_alive())
            .finish()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.initiate_close();
    }
}

pub(crate) struct ConnectionUseGuard<'a> {
    conn: &'a Connection,
}

impl Drop for ConnectionUseGuard<'_> {
    fn drop(&mut self) {
        let mut act = self.conn.activity.lock().unwrap_or_else(|e| e.into_inner());
        act.active_calls = act.active_calls.saturating_sub(1);
        act.last_used = Instant::now();
    }
}

#[derive(Debug)]
pub(crate) enum McpCallError {
    Cancelled,
    BeforeSend(String),
    AfterSend(String),
}

impl McpCallError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Cancelled => "Tool execution cancelled",
            Self::BeforeSend(msg) | Self::AfterSend(msg) => msg,
        }
    }

    pub(crate) fn is_before_send(&self) -> bool {
        matches!(self, Self::BeforeSend(_))
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl std::fmt::Display for McpCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl StdError for McpCallError {}

struct InFlightRequestGuard {
    peer: Peer<RoleClient>,
    request_id: Option<RequestId>,
}

impl InFlightRequestGuard {
    fn new(peer: Peer<RoleClient>, request_id: RequestId) -> Self {
        Self {
            peer,
            request_id: Some(request_id),
        }
    }

    fn disarm(&mut self) {
        self.request_id = None;
    }
}

impl Drop for InFlightRequestGuard {
    fn drop(&mut self) {
        let Some(id) = self.request_id.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let peer = self.peer.clone();
            handle.spawn(async move {
                let _ = tokio::time::timeout(
                    DROP_CANCEL_TIMEOUT,
                    send_cancel_notification(&peer, id, "request future dropped"),
                )
                .await;
            });
        }
    }
}

impl Connection {
    pub fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::Acquire)
            || self.close_ct.is_cancelled()
            || self.peer.is_transport_closed()
        {
            return false;
        }
        !self
            .activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closing
    }

    pub fn acquire(&self) -> Option<ConnectionUseGuard<'_>> {
        // 单次加锁内原子复查 closing / alive / close_ct，不调用会重入锁的 is_alive()。
        if !self.alive.load(Ordering::Acquire)
            || self.close_ct.is_cancelled()
            || self.peer.is_transport_closed()
        {
            return None;
        }
        let mut act = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        if act.closing || !self.alive.load(Ordering::Acquire) || self.close_ct.is_cancelled() {
            return None;
        }
        act.active_calls += 1;
        Some(ConnectionUseGuard { conn: self })
    }

    pub(crate) fn matches_config(&self, cfg: &McpServerConfig) -> bool {
        &self.cfg_snapshot == cfg
    }

    pub(crate) fn listed_raw_tools(&self) -> Option<Vec<RmcpTool>> {
        self.listed_raw_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn listed_tool_names(&self) -> Option<HashSet<String>> {
        self.listed_raw_tools().map(|tools| {
            tools
                .into_iter()
                .map(|t| t.name.to_string())
                .collect::<HashSet<_>>()
        })
    }

    pub fn try_mark_idle_closing(&self, idle_timeout: Duration) -> bool {
        if idle_timeout.is_zero() {
            return false;
        }
        let mut act = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        if act.closing || act.active_calls > 0 || act.last_used.elapsed() < idle_timeout {
            return false;
        }
        act.closing = true;
        drop(act);
        self.close_ct.cancel();
        true
    }

    pub fn initiate_close(&self) {
        self.activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closing = true;
        self.close_ct.cancel();
    }

    pub async fn wait_closed(&self, timeout: Duration) -> bool {
        if *self.closed_rx.borrow() {
            return true;
        }
        let mut rx = self.closed_rx.clone();
        tokio::time::timeout(timeout, async move {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    return true;
                }
            }
            true
        })
        .await
        .unwrap_or(false)
    }

    pub async fn close_and_wait(&self, close_timeout: Duration) -> bool {
        self.initiate_close();
        self.wait_closed(close_timeout + Duration::from_secs(CLOSE_DRAIN_GRACE_SECS))
            .await
    }

    pub async fn fetch_tools_raw(
        &self,
        page_timeout: Duration,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<RmcpTool>, String> {
        let _use_guard = self
            .acquire()
            .ok_or_else(|| format!("MCP server '{}' connection is closed", self.server_name))?;
        // 同一连接的初始拉取与 list_changed 刷新拉取串行，避免交错分页覆盖目录。
        let _list_guard = self.list_lock.lock().await;
        if !self.info.has_tools_cap {
            *self
                .listed_raw_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
            return Ok(Vec::new());
        }
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut all = Vec::new();
        for _ in 0..MAX_LIST_PAGES {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(format!(
                    "tools/list timed out (overall deadline) for '{}'",
                    self.server_name
                ));
            }
            let params = cursor
                .clone()
                .map(|c| PaginatedRequestParams::default().with_cursor(Some(c)));
            let req = ListToolsRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            };
            let page_deadline = deadline.min(now + page_timeout);
            let opts =
                PeerRequestOptions::with_timeout(page_timeout).with_max_total_timeout(page_timeout);
            let page = tokio::time::timeout_at(
                page_deadline,
                self.send_request(ClientRequest::from(req), opts),
            )
            .await
            .map_err(|_| {
                format!(
                    "tools/list timed out after {}s on server '{}'",
                    page_timeout.as_secs(),
                    self.server_name
                )
            })??;
            let ServerResult::ListToolsResult(list) = page else {
                return Err(format!(
                    "unexpected tools/list result from server '{}'",
                    self.server_name
                ));
            };
            all.extend(list.tools);
            match list.next_cursor {
                Some(next) if !next.is_empty() => {
                    if !seen_cursors.insert(next.clone())
                        || cursor.as_deref() == Some(next.as_str())
                    {
                        return Err(format!(
                            "tools/list cursor cycle detected for '{}'",
                            self.server_name
                        ));
                    }
                    cursor = Some(next);
                }
                _ => {
                    *self
                        .listed_raw_tools
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(all.clone());
                    return Ok(all);
                }
            }
        }
        tracing::warn!(
            server = %self.server_name,
            pages = MAX_LIST_PAGES,
            "MCP tools/list truncated at page limit"
        );
        *self
            .listed_raw_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(all.clone());
        Ok(all)
    }

    async fn send_request(
        &self,
        request: ClientRequest,
        options: PeerRequestOptions,
    ) -> Result<ServerResult, String> {
        let send = self.peer.send_request_with_option(request, options);
        tokio::pin!(send);
        let handle = tokio::select! {
            biased;
            () = self.close_ct.cancelled() => return Err(format!(
                "MCP connection to '{}' is closed",
                self.server_name
            )),
            res = &mut send => res,
        }
        .map_err(|e| {
            if is_session_expired_service_error(&e) {
                self.initiate_close();
            }
            redact_secrets(&e.to_string(), &self.secrets)
        })?;

        let request_id = handle.id.clone();
        let mut inflight = InFlightRequestGuard::new(self.peer.clone(), request_id);
        let fut = handle.await_response();
        tokio::pin!(fut);
        let res = tokio::select! {
            biased;
            res = &mut fut => Some(res),
            () = self.close_ct.cancelled() => None,
        };
        match res {
            Some(Ok(result)) => {
                inflight.disarm();
                Ok(result)
            }
            Some(Err(e)) => {
                inflight.disarm();
                if is_session_expired_service_error(&e) {
                    self.initiate_close();
                }
                Err(redact_secrets(&e.to_string(), &self.secrets))
            }
            None => Err(format!(
                "MCP connection to '{}' closed while waiting for response",
                self.server_name
            )),
        }
    }

    pub async fn call_tool(
        &self,
        tool_name: &str,
        args: serde_json::Value,
        call_timeout: Duration,
        total_timeout: Duration,
        cancel_token: Option<CancellationToken>,
    ) -> Result<ToolOutput, McpCallError> {
        let closed_before = |server: &str| {
            McpCallError::BeforeSend(redact_secrets(
                &format!("MCP server '{server}' connection is closed"),
                &self.secrets,
            ))
        };
        let Some(_use_guard) = self.acquire() else {
            return Err(closed_before(&self.server_name));
        };
        if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(McpCallError::Cancelled);
        }

        let params = CallToolRequestParams::new(tool_name.to_string())
            .with_arguments(args.as_object().cloned().unwrap_or_default());
        let options = PeerRequestOptions::with_timeout(call_timeout)
            .reset_timeout_on_progress()
            .with_max_total_timeout(total_timeout);
        let request = ClientRequest::from(CallToolRequest::new(params));

        let cancel_wait = || {
            let token = cancel_token.clone();
            async move {
                match token {
                    Some(t) => t.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            }
        };

        // biased 顺序保证已取消 token / 已关闭连接在 send 被 poll 前短路，绝不入队 tools/call。
        if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(McpCallError::Cancelled);
        }
        if self.close_ct.is_cancelled() {
            return Err(closed_before(&self.server_name));
        }
        let handle = {
            let send = self.peer.send_request_with_option(request, options);
            tokio::pin!(send);
            tokio::select! {
                biased;
                () = cancel_wait() => return Err(McpCallError::Cancelled),
                () = self.close_ct.cancelled() => return Err(closed_before(&self.server_name)),
                res = &mut send => res,
            }
        };
        let handle = match handle {
            Ok(h) => h,
            Err(e) => {
                if is_session_expired_service_error(&e) {
                    self.initiate_close();
                }
                if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                    return Err(McpCallError::Cancelled);
                }
                let msg = redact_secrets(&e.to_string(), &self.secrets);
                return Err(McpCallError::AfterSend(format!(
                    "failed to send tools/call '{tool_name}' to '{}': {msg}",
                    self.server_name
                )));
            }
        };

        let request_id = handle.id.clone();
        let mut inflight = InFlightRequestGuard::new(self.peer.clone(), request_id.clone());
        let peer = self.peer.clone();
        let fut = handle.await_response();
        tokio::pin!(fut);
        let outcome = tokio::select! {
            biased;
            res = &mut fut => CallOutcome::Response(Box::new(res)),
            () = cancel_wait() => CallOutcome::Cancelled,
            () = self.close_ct.cancelled() => CallOutcome::Closed,
        };

        match outcome {
            CallOutcome::Response(res) => {
                inflight.disarm();
                match *res {
                    Ok(server_result) => {
                        let mut output = map_call_tool_result(server_result).await;
                        redact_tool_output(&mut output, &self.secrets);
                        Ok(output)
                    }
                    Err(ServiceError::Timeout { timeout }) => {
                        Err(McpCallError::AfterSend(format!(
                            "MCP tool '{tool_name}' on server '{}' timed out after {}s",
                            self.server_name,
                            timeout.as_secs()
                        )))
                    }
                    Err(e) => {
                        if is_session_expired_service_error(&e) {
                            self.initiate_close();
                        }
                        if cancel_token.as_ref().is_some_and(|t| t.is_cancelled())
                            && matches!(e, ServiceError::Cancelled { .. })
                        {
                            return Err(McpCallError::Cancelled);
                        }
                        let msg = redact_secrets(&e.to_string(), &self.secrets);
                        Err(McpCallError::AfterSend(format!(
                            "MCP tool '{tool_name}' on server '{}' failed: {msg}",
                            self.server_name
                        )))
                    }
                }
            }
            CallOutcome::Cancelled => {
                inflight.disarm();
                let _ = tokio::time::timeout(
                    CANCEL_NOTIFY_TIMEOUT,
                    send_cancel_notification(&peer, request_id, "cancelled by client"),
                )
                .await;
                let _ = tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, &mut fut).await;
                Err(McpCallError::Cancelled)
            }
            CallOutcome::Closed => {
                inflight.disarm();
                if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                    Err(McpCallError::Cancelled)
                } else {
                    Err(McpCallError::AfterSend(format!(
                        "MCP connection to server '{}' closed during tool call",
                        self.server_name
                    )))
                }
            }
        }
    }
}

enum CallOutcome {
    Response(Box<Result<ServerResult, ServiceError>>),
    Cancelled,
    Closed,
}

async fn send_cancel_notification(peer: &Peer<RoleClient>, id: RequestId, reason: &str) {
    let params = CancelledNotificationParam::new(Some(id), Some(reason.to_string()));
    let notification: ClientNotification = CancelledNotification::new(params).into();
    let _ = peer.send_notification(notification).await;
}

pub(crate) struct OpenConnectionArgs {
    pub cfg: McpServerConfig,
    pub cwd: PathBuf,
    pub startup_timeout: Duration,
    pub close_timeout: Duration,
    pub manager_shutdown: CancellationToken,
    pub changes: Arc<CatalogChangeBus>,
    pub stderr_tail: StderrTail,
}

pub(crate) async fn open_connection(args: OpenConnectionArgs) -> Result<Arc<Connection>, String> {
    let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    // close_ct 挂 manager shutdown_token 子 token，manager/Kernel 停机即取消全部连接。
    let close_ct = args.manager_shutdown.child_token();
    let (lifecycle, protocol_version) = lifecycle_for(&args.cfg);
    let handler = McpClientHandler {
        server_name: args.cfg.name.clone(),
        protocol_version,
        changes: args.changes.clone(),
        conn_id,
    };
    let service = PinnedMcpService { inner: handler };
    let secrets = args.cfg.secrets();

    match args.cfg.transport {
        super::config::McpTransportKind::Stdio => {
            open_stdio(args, service, lifecycle, close_ct, secrets, conn_id).await
        }
        super::config::McpTransportKind::Http => {
            open_http(args, service, lifecycle, close_ct, secrets, conn_id).await
        }
    }
}

async fn open_stdio(
    args: OpenConnectionArgs,
    service: PinnedMcpService,
    lifecycle: ClientLifecycleMode,
    close_ct: CancellationToken,
    secrets: Vec<String>,
    conn_id: u64,
) -> Result<Arc<Connection>, String> {
    let command = args
        .cfg
        .command
        .as_deref()
        .ok_or_else(|| format!("server '{}' has no command", args.cfg.name))?;
    if !args.cwd.is_dir() {
        return Err(format!(
            "MCP working directory '{}' does not exist or is not a directory",
            args.cwd.display()
        ));
    }
    let spawn_cwd = args.cwd.clone();
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(&args.cfg.args)
        .current_dir(&spawn_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.env_clear();
    cmd.envs(args.cfg.child_env_map());

    let (child, tree) = crate::utils::process::spawn_in_new_tree(&mut cmd)
        .map_err(|e| format!("failed to spawn MCP server '{}': {e}", args.cfg.name))?;
    let stderr_tail = args.stderr_tail.clone();
    let mut guard = StdioChildGuard {
        inner: Some(StdioOwnerParts {
            child,
            tree_guard: ProcessTreeDropGuard::new(tree),
            stderr_handle: None,
        }),
    };

    let (stdin, stdout, stderr) = {
        let Some(c) = guard.child_mut() else {
            return Err("stdio child handle missing".to_string());
        };
        match (c.stdin.take(), c.stdout.take(), c.stderr.take()) {
            (Some(stdin), Some(stdout), Some(stderr)) => (stdin, stdout, stderr),
            _ => {
                cleanup_failed_start(guard, &close_ct, TERMINATE_GRACE).await;
                return Err(format!(
                    "failed to capture stdio pipes for '{}'",
                    args.cfg.name
                ));
            }
        }
    };
    let stderr_handle = spawn_stderr_reader(stderr, &stderr_tail);
    if let Some(parts) = guard.inner.as_mut() {
        parts.stderr_handle = Some(stderr_handle);
    }

    let running = match run_handshake(
        service,
        (stdout, stdin),
        lifecycle,
        close_ct.clone(),
        args.startup_timeout,
        args.manager_shutdown.clone(),
    )
    .await
    {
        Ok(r) => r,
        Err(err) => {
            let mut msg = redact_secrets(&err, &secrets);
            if let Some(tail) = args.stderr_tail.text() {
                let short: String = tail.chars().take(400).collect();
                if !short.is_empty() {
                    use std::fmt::Write as _;
                    let _ = write!(msg, "; stderr: {short}");
                }
            }
            let grace = if args.manager_shutdown.is_cancelled() {
                CANCEL_GRACE
            } else {
                TERMINATE_GRACE
            };
            cleanup_failed_start(guard, &close_ct, grace).await;
            return Err(msg);
        }
    };

    let Some(parts) = guard.take_parts() else {
        close_ct.cancel();
        return Err("stdio owner parts missing after handshake".to_string());
    };
    Ok(build_connection(
        running,
        Some(parts),
        &args.cfg,
        &close_ct,
        args.close_timeout,
        conn_id,
    ))
}

async fn open_http(
    args: OpenConnectionArgs,
    service: PinnedMcpService,
    lifecycle: ClientLifecycleMode,
    close_ct: CancellationToken,
    secrets: Vec<String>,
    conn_id: u64,
) -> Result<Arc<Connection>, String> {
    let url = args
        .cfg
        .url
        .clone()
        .ok_or_else(|| format!("server '{}' has no url", args.cfg.name))?;
    let mut custom_headers = HashMap::new();
    for (key, value) in &args.cfg.headers {
        let name = HeaderName::from_bytes(key.as_bytes())
            .map_err(|_| format!("invalid HTTP header name '{key}'"))?;
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| format!("invalid HTTP header value for '{key}'"))?;
        value.set_sensitive(true);
        custom_headers.insert(name, value);
    }
    let client = crate::utils::http::http_client_builder()
        .pool_max_idle_per_host(0)
        .redirect(same_origin_redirect_policy())
        .build()
        .map_err(|e| {
            let mut e = e;
            clean_reqwest_error_in_place(&mut e);
            format!("failed to build MCP HTTP client: {e}")
        })?;
    let http_cfg = StreamableHttpClientTransportConfig::with_uri(url)
        .custom_headers(custom_headers)
        // 禁止 404 会话恢复自动重发 tools/call。
        .reinit_on_expired_session(false)
        .control_request_timeout(Duration::from_secs(5))
        .session_recovery_timeout(Duration::from_secs(5));
    let transport =
        StreamableHttpClientTransport::with_client(RedactingHttpClient(client), http_cfg);

    let running = match run_handshake(
        service,
        transport,
        lifecycle,
        close_ct.clone(),
        args.startup_timeout,
        args.manager_shutdown.clone(),
    )
    .await
    {
        Ok(r) => r,
        Err(err) => {
            close_ct.cancel();
            return Err(redact_secrets(&err, &secrets));
        }
    };

    Ok(build_connection(
        running,
        None,
        &args.cfg,
        &close_ct,
        args.close_timeout,
        conn_id,
    ))
}

fn build_connection(
    running: RunningService<RoleClient, PinnedMcpService>,
    parts: Option<StdioOwnerParts>,
    cfg: &McpServerConfig,
    close_ct: &CancellationToken,
    close_timeout: Duration,
    conn_id: u64,
) -> Arc<Connection> {
    let peer = running.peer().clone();
    let info = peer_info_summary(&peer, &cfg.protocol);
    let alive = Arc::new(AtomicBool::new(true));
    let activity = Arc::new(StdMutex::new(ConnActivity {
        active_calls: 0,
        last_used: Instant::now(),
        closing: false,
    }));
    let (closed_tx, closed_rx) = watch::channel(false);
    let conn = Arc::new(Connection {
        id: conn_id,
        server_name: cfg.name.clone(),
        peer,
        info,
        secrets: cfg.secrets(),
        cfg_snapshot: cfg.clone(),
        alive: Arc::clone(&alive),
        close_ct: close_ct.clone(),
        closed_rx,
        activity: Arc::clone(&activity),
        listed_raw_tools: StdMutex::new(None),
        list_lock: tokio::sync::Mutex::new(()),
    });

    let owner_ct = close_ct.clone();
    tokio::spawn(run_owner(
        running,
        parts,
        owner_ct,
        alive,
        activity,
        closed_tx,
        close_timeout,
    ));
    conn
}

fn peer_info_summary(peer: &Peer<RoleClient>, fallback_protocol: &str) -> ConnectionInfo {
    let Some(info) = peer.peer_info() else {
        return ConnectionInfo {
            protocol_version: fallback_protocol.to_string(),
            server_info: None,
            instructions: None,
            has_tools_cap: false,
        };
    };
    ConnectionInfo {
        protocol_version: info.protocol_version.as_str().to_string(),
        server_info: info
            .server_info
            .as_ref()
            .map(|s| format!("{} {}", s.name, s.version).trim().to_string())
            .filter(|s| !s.is_empty()),
        instructions: info.instructions.clone(),
        has_tools_cap: info.capabilities.tools.is_some(),
    }
}

async fn run_owner(
    mut running: RunningService<RoleClient, PinnedMcpService>,
    mut parts: Option<StdioOwnerParts>,
    close_ct: CancellationToken,
    alive: Arc<AtomicBool>,
    activity: Arc<StdMutex<ConnActivity>>,
    closed_tx: watch::Sender<bool>,
    close_timeout: Duration,
) {
    let peer = running.peer().clone();
    let mut probe = tokio::time::interval(Duration::from_millis(500));
    probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let _reason = {
        let child_exit = async {
            match parts.as_mut() {
                Some(p) => {
                    let _ = p.child.wait().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(child_exit);
        let transport_closed = async {
            loop {
                probe.tick().await;
                if peer.is_transport_closed() {
                    break;
                }
            }
        };
        tokio::pin!(transport_closed);
        tokio::select! {
            biased;
            () = close_ct.cancelled() => "closed",
            () = &mut child_exit => "process_exited",
            () = &mut transport_closed => "transport_closed",
        }
    };

    alive.store(false, Ordering::Release);
    activity.lock().unwrap_or_else(|e| e.into_inner()).closing = true;
    close_ct.cancel();
    let _ = tokio::time::timeout(close_timeout + Duration::from_secs(1), async {
        let _ = running.close_with_timeout(close_timeout).await;
    })
    .await;
    drop(running);

    if let Some(mut p) = parts.take() {
        terminate_tree(&mut p.child, p.tree_guard.tree(), TERMINATE_GRACE).await;
        p.tree_guard.disarm();
        if let Some(h) = p.stderr_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
    closed_tx.send_replace(true);
}

pub(crate) fn resolve_pool_cwd(cwd: &Path) -> PathBuf {
    super::tool::resolve_working_dir(cwd)
}

#[cfg(test)]
#[path = "http_test.rs"]
mod tests;
