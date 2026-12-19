//! 单连接建立、owner 任务、进程树收尾与 RPC 收发。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CancelledNotification, CancelledNotificationParam,
    ClientCapabilities, ClientConfig, ClientNotification, ClientRequest, ErrorData, Implementation,
    ListToolsRequest, PaginatedRequestParams, ProtocolVersion, RequestId, ServerResult,
    Tool as RmcpTool,
};
#[allow(deprecated)]
use rmcp::model::{ListRootsRequestMethod, ListRootsResult};
use rmcp::service::{
    serve_client_with_lifecycle_and_ct, ClientLifecycleMode, NotificationContext, Peer,
    PeerRequestOptions, RequestContext, RoleClient, RunningService, ServiceError,
};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport};
use rmcp::ClientHandler;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::config::{redact_secrets, McpServerConfig};
use super::tool::{map_call_tool_result, redact_tool_output};
use crate::types::ToolOutput;
use crate::utils::process::{terminate_tree, ProcessTree, CANCEL_GRACE, TERMINATE_GRACE};

const STDERR_BUF_CAP: usize = 4096;
const STDERR_TAIL_BYTES: usize = 2048;
const MAX_LIST_PAGES: usize = 64;

#[derive(Clone, Default)]
pub(crate) struct StderrTail {
    inner: Arc<StdMutex<VecDeque<u8>>>,
}

impl StderrTail {
    fn push(&self, chunk: &[u8]) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.extend(chunk.iter().copied());
        while guard.len() > STDERR_BUF_CAP {
            guard.pop_front();
        }
    }

    pub(crate) fn text(&self, secrets: &[String]) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return None;
        }
        let bytes: Vec<u8> = guard
            .iter()
            .rev()
            .take(STDERR_TAIL_BYTES)
            .rev()
            .copied()
            .collect();
        drop(guard);
        let raw = String::from_utf8_lossy(&bytes);
        let cleaned = redact_secrets(raw.trim(), secrets);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    }
}

struct McpClientHandler {
    server_name: String,
    protocol_version: ProtocolVersion,
    events_tx: mpsc::UnboundedSender<String>,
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
        let _ = self.events_tx.send(self.server_name.clone());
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

pub(crate) fn lifecycle_for(cfg: &McpServerConfig) -> (ClientLifecycleMode, ProtocolVersion) {
    match cfg.protocol.as_str() {
        "2026-07-28" => (
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
            ProtocolVersion::V_2026_07_28,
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

struct StdioOwnerParts {
    child: Child,
    tree: ProcessTree,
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
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                terminate_tree(&mut parts.child, &parts.tree, CANCEL_GRACE).await;
            });
        } else {
            let _ = parts.child.start_kill();
        }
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
        terminate_tree(&mut parts.child, &parts.tree, grace).await;
        if let Some(h) = parts.stderr_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
}

async fn run_handshake<T, E, A>(
    handler: McpClientHandler,
    transport: T,
    lifecycle: ClientLifecycleMode,
    close_ct: CancellationToken,
    startup_timeout: Duration,
    manager_shutdown: CancellationToken,
) -> Result<RunningService<RoleClient, McpClientHandler>, String>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let serve = serve_client_with_lifecycle_and_ct(handler, transport, lifecycle, close_ct);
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
    pub server_name: String,
    pub peer: Peer<RoleClient>,
    pub info: ConnectionInfo,
    pub secrets: Vec<String>,
    pub cwd: PathBuf,
    alive: Arc<AtomicBool>,
    close_ct: CancellationToken,
    closed_rx: watch::Receiver<bool>,
    activity: StdMutex<ConnActivity>,
}

#[allow(clippy::missing_fields_in_debug)] // 省略内部句柄
impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("server_name", &self.server_name)
            .field("cwd", &self.cwd)
            .field("alive", &self.is_alive())
            .finish()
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
        if !self.is_alive() {
            return None;
        }
        let mut act = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        if act.closing {
            return None;
        }
        act.active_calls += 1;
        Some(ConnectionUseGuard { conn: self })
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
        self.wait_closed(close_timeout + Duration::from_secs(8))
            .await
    }

    pub async fn fetch_tools_raw(&self, page_timeout: Duration) -> Result<Vec<RmcpTool>, String> {
        if !self.info.has_tools_cap {
            return Ok(Vec::new());
        }
        let mut cursor: Option<String> = None;
        let mut all = Vec::new();
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor
                .clone()
                .map(|c| PaginatedRequestParams::default().with_cursor(Some(c)));
            let req = ListToolsRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            };
            let opts =
                PeerRequestOptions::with_timeout(page_timeout).with_max_total_timeout(page_timeout);
            let page = self.send_request(ClientRequest::from(req), opts).await?;
            let ServerResult::ListToolsResult(list) = page else {
                return Err(format!(
                    "unexpected tools/list result from server '{}'",
                    self.server_name
                ));
            };
            all.extend(list.tools);
            match list.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => return Ok(all),
            }
        }
        Err(format!(
            "tools/list pagination exceeded {} pages for '{}'",
            MAX_LIST_PAGES, self.server_name
        ))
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
            res = &mut send => res,
            () = self.close_ct.cancelled() => return Err(format!(
                "MCP connection to '{}' is closed",
                self.server_name
            )),
        }
        .map_err(|e| redact_secrets(&e.to_string(), &self.secrets))?;

        let fut = handle.await_response();
        tokio::pin!(fut);
        tokio::select! {
            res = &mut fut => res.map_err(|e| redact_secrets(&e.to_string(), &self.secrets)),
            () = self.close_ct.cancelled() => Err(format!(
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
    ) -> Result<ToolOutput, String> {
        let _use_guard = self
            .acquire()
            .ok_or_else(|| format!("MCP server '{}' connection is closed", self.server_name))?;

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

        let handle = {
            let send = self.peer.send_request_with_option(request, options);
            tokio::pin!(send);
            tokio::select! {
                biased;
                res = &mut send => res,
                () = cancel_wait() => return Err("Tool execution cancelled".to_string()),
                () = self.close_ct.cancelled() => {
                    return Err(format!(
                        "MCP server '{}' connection is closed",
                        self.server_name
                    ));
                }
            }
        };
        let handle = match handle {
            Ok(h) => h,
            Err(e) => {
                if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                    return Err("Tool execution cancelled".to_string());
                }
                let msg = redact_secrets(&e.to_string(), &self.secrets);
                return Err(format!(
                    "failed to send tools/call '{tool_name}' to '{}': {msg}",
                    self.server_name
                ));
            }
        };

        let request_id = handle.id.clone();
        let peer = self.peer.clone();
        let fut = handle.await_response();
        tokio::pin!(fut);
        let outcome = tokio::select! {
            biased;
            res = &mut fut => CallOutcome::Response(Box::new(res)),
            () = cancel_wait() => {
                send_cancel_notification(&peer, request_id, "cancelled by client").await;
                CallOutcome::Cancelled
            }
            () = self.close_ct.cancelled() => CallOutcome::Closed,
        };

        match outcome {
            CallOutcome::Response(res) => match *res {
                Ok(server_result) => {
                    let mut output = map_call_tool_result(server_result);
                    redact_tool_output(&mut output, &self.secrets);
                    Ok(output)
                }
                Err(ServiceError::Timeout { timeout }) => Err(format!(
                    "MCP tool '{tool_name}' on server '{}' timed out after {}s",
                    self.server_name,
                    timeout.as_secs()
                )),
                Err(e) => {
                    if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                        return Err("Tool execution cancelled".to_string());
                    }
                    let msg = redact_secrets(&e.to_string(), &self.secrets);
                    Err(format!(
                        "MCP tool '{tool_name}' on server '{}' failed: {msg}",
                        self.server_name
                    ))
                }
            },
            CallOutcome::Cancelled => {
                // rmcp 超时已自发 cancelled；用户取消在此补发并短等确认。
                let _ = tokio::time::timeout(Duration::from_millis(1500), &mut fut).await;
                Err("Tool execution cancelled".to_string())
            }
            CallOutcome::Closed => {
                if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                    Err("Tool execution cancelled".to_string())
                } else {
                    Err(format!(
                        "MCP connection to server '{}' closed during tool call",
                        self.server_name
                    ))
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
    pub events_tx: mpsc::UnboundedSender<String>,
    pub stderr_tail: StderrTail,
}

pub(crate) async fn open_connection(args: OpenConnectionArgs) -> Result<Arc<Connection>, String> {
    let close_ct = args.manager_shutdown.child_token();
    let (lifecycle, protocol_version) = lifecycle_for(&args.cfg);
    let handler = McpClientHandler {
        server_name: args.cfg.name.clone(),
        protocol_version,
        events_tx: args.events_tx.clone(),
    };
    let secrets = args.cfg.secrets();

    match args.cfg.transport {
        super::config::McpTransportKind::Stdio => {
            open_stdio(args, handler, lifecycle, close_ct, secrets).await
        }
        super::config::McpTransportKind::Http => {
            open_http(args, handler, lifecycle, close_ct, secrets).await
        }
    }
}

async fn open_stdio(
    args: OpenConnectionArgs,
    handler: McpClientHandler,
    lifecycle: ClientLifecycleMode,
    close_ct: CancellationToken,
    secrets: Vec<String>,
) -> Result<Arc<Connection>, String> {
    let command = args
        .cfg
        .command
        .as_deref()
        .ok_or_else(|| format!("server '{}' has no command", args.cfg.name))?;
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(&args.cfg.args)
        .current_dir(&args.cwd)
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
            tree,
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
        handler,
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
            if let Some(tail) = stderr_tail.text(&secrets) {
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
        args.cwd,
        &close_ct,
        args.close_timeout,
    ))
}

async fn open_http(
    args: OpenConnectionArgs,
    handler: McpClientHandler,
    lifecycle: ClientLifecycleMode,
    close_ct: CancellationToken,
    secrets: Vec<String>,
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
        let value = HeaderValue::from_str(value)
            .map_err(|_| format!("invalid HTTP header value for '{key}'"))?;
        custom_headers.insert(name, value);
    }
    let http_cfg = StreamableHttpClientTransportConfig::with_uri(url)
        .custom_headers(custom_headers)
        // 禁止 404 会话恢复自动重发 tools/call。
        .reinit_on_expired_session(false)
        .control_request_timeout(Duration::from_secs(5))
        .session_recovery_timeout(Duration::from_secs(5));
    let transport = StreamableHttpClientTransport::from_config(http_cfg);

    let running = match run_handshake(
        handler,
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
        args.cwd,
        &close_ct,
        args.close_timeout,
    ))
}

fn build_connection(
    running: RunningService<RoleClient, McpClientHandler>,
    parts: Option<StdioOwnerParts>,
    cfg: &McpServerConfig,
    cwd: PathBuf,
    close_ct: &CancellationToken,
    close_timeout: Duration,
) -> Arc<Connection> {
    let peer = running.peer().clone();
    let info = peer_info_summary(&peer, &cfg.protocol);
    let alive = Arc::new(AtomicBool::new(true));
    let (closed_tx, closed_rx) = watch::channel(false);
    let conn = Arc::new(Connection {
        server_name: cfg.name.clone(),
        peer,
        info,
        secrets: cfg.secrets(),
        cwd,
        alive: Arc::clone(&alive),
        close_ct: close_ct.clone(),
        closed_rx,
        activity: StdMutex::new(ConnActivity {
            active_calls: 0,
            last_used: Instant::now(),
            closing: false,
        }),
    });

    let owner_ct = close_ct.clone();
    tokio::spawn(run_owner(
        running,
        parts,
        owner_ct,
        alive,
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
    mut running: RunningService<RoleClient, McpClientHandler>,
    mut parts: Option<StdioOwnerParts>,
    close_ct: CancellationToken,
    alive: Arc<AtomicBool>,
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
    close_ct.cancel();
    let _ = tokio::time::timeout(close_timeout + Duration::from_secs(1), async {
        let _ = running.close_with_timeout(close_timeout).await;
    })
    .await;
    drop(running);

    if let Some(mut p) = parts.take() {
        terminate_tree(&mut p.child, &p.tree, TERMINATE_GRACE).await;
        if let Some(h) = p.stderr_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
    let _ = closed_tx.send(true);
}

pub(crate) fn resolve_pool_cwd(cwd: &Path) -> PathBuf {
    super::tool::resolve_working_dir(cwd)
}

#[cfg(test)]
#[path = "http_test.rs"]
mod tests;
