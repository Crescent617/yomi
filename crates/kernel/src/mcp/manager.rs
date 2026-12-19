//! `McpManager`：连接池、工具目录、生命周期与热加载。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock, Weak};
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::config::{
    namespace_name, read_config_file, redact_secrets, summary_text, ConfigSnapshot,
    McpServerConfig, McpTransportKind,
};
use super::connection::{
    open_connection, resolve_pool_cwd, Connection, OpenConnectionArgs, StderrTail,
};
use super::tool::{mcp_tool_name, McpTool};
use crate::tools::{Tool, ToolCatalog, ToolExposure, ToolNamespace};
use crate::types::ToolOutput;
use crate::wire::mcp::{
    McpListResult, McpServerState, McpServerSummary, McpServerTestReport, McpToolInfo,
};

#[derive(Debug, Clone)]
pub struct McpManagerConfig {
    pub config_path: PathBuf,
    pub idle_scan_interval: Duration,
    pub auto_retry_delays: Vec<Duration>,
    pub connect_concurrency: usize,
    pub close_timeout: Duration,
    pub list_changed_debounce: Duration,
}

impl Default for McpManagerConfig {
    fn default() -> Self {
        Self {
            config_path: PathBuf::from("mcp.json"),
            idle_scan_interval: Duration::from_secs(30),
            auto_retry_delays: vec![Duration::from_secs(5), Duration::from_secs(30)],
            connect_concurrency: 4,
            close_timeout: Duration::from_secs(5),
            list_changed_debounce: Duration::from_millis(300),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum PoolKey {
    Stdio { server: String, cwd: PathBuf },
    Http { server: String },
}

impl PoolKey {
    fn server(&self) -> &str {
        match self {
            Self::Stdio { server, .. } | Self::Http { server } => server,
        }
    }

    fn is_stdio(&self) -> bool {
        matches!(self, Self::Stdio { .. })
    }
}

struct ServerRuntimeState {
    tools: BTreeMap<String, Arc<McpTool>>,
    listed_raw_tools: BTreeSet<String>,
    catalog_initialized: bool,
    namespace_desc: String,
    skipped_tools: usize,
    last_error: Option<String>,
    connecting: bool,
}

struct ServerRuntime {
    catalog_lock: tokio::sync::Mutex<()>,
    state: StdMutex<ServerRuntimeState>,
}

impl ServerRuntime {
    fn new(namespace_desc: String) -> Self {
        Self {
            catalog_lock: tokio::sync::Mutex::new(()),
            state: StdMutex::new(ServerRuntimeState {
                tools: BTreeMap::new(),
                listed_raw_tools: BTreeSet::new(),
                catalog_initialized: false,
                namespace_desc,
                skipped_tools: 0,
                last_error: None,
                connecting: false,
            }),
        }
    }

    fn reset(&self, namespace_desc: String) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tools.clear();
        st.listed_raw_tools.clear();
        st.catalog_initialized = false;
        st.namespace_desc = namespace_desc;
        st.skipped_tools = 0;
        st.last_error = None;
        st.connecting = false;
    }
}

struct PendingPoolConn(Option<Arc<Connection>>);

impl Drop for PendingPoolConn {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            conn.initiate_close();
        }
    }
}

pub struct McpManager {
    default_cwd: PathBuf,
    manager_config: McpManagerConfig,
    self_weak: Weak<McpManager>,
    shutdown_token: CancellationToken,
    started: AtomicBool,
    shutdown_started: AtomicBool,
    shutdown_done: watch::Sender<bool>,
    config: RwLock<ConfigSnapshot>,
    pool: StdMutex<BTreeMap<PoolKey, Arc<Connection>>>,
    connect_locks: StdMutex<HashMap<PoolKey, Arc<tokio::sync::Mutex<()>>>>,
    runtimes: StdMutex<HashMap<String, Arc<ServerRuntime>>>,
    reload_lock: tokio::sync::Mutex<()>,
    initial_catalog_tx: watch::Sender<bool>,
    initial_catalog_rx: watch::Receiver<bool>,
    events_tx: mpsc::UnboundedSender<String>,
    events_rx: tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<String>>>,
    background_handles: Arc<StdMutex<Vec<JoinHandle<()>>>>,
}

#[allow(clippy::missing_fields_in_debug)] // 内部状态省略
impl std::fmt::Debug for McpManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpManager")
            .field("config_path", &self.manager_config.config_path)
            .field("started", &self.started.load(Ordering::Acquire))
            .finish()
    }
}

impl McpManager {
    #[allow(clippy::needless_pass_by_value)] // 构造器按值收路径
    pub fn new(data_dir: PathBuf, default_cwd: PathBuf) -> Arc<Self> {
        let config_path = data_dir.join("mcp.json");
        Self::with_config(
            McpManagerConfig {
                config_path,
                ..McpManagerConfig::default()
            },
            default_cwd,
        )
    }

    #[allow(clippy::needless_pass_by_value)] // 构造器按值收路径
    pub fn with_config_path(
        _data_dir: PathBuf,
        default_cwd: PathBuf,
        config_path: PathBuf,
    ) -> Arc<Self> {
        Self::with_config(
            McpManagerConfig {
                config_path,
                ..McpManagerConfig::default()
            },
            default_cwd,
        )
    }

    #[allow(clippy::needless_pass_by_value)] // 构造器按值收配置
    pub fn with_config(manager_config: McpManagerConfig, default_cwd: PathBuf) -> Arc<Self> {
        let default_cwd = resolve_pool_cwd(&default_cwd);
        let initial = match read_config_file(&manager_config.config_path, &default_cwd) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                let secrets = Vec::new();
                let msg = redact_secrets(&err, &secrets);
                tracing::warn!(error = %msg, "initial MCP config load failed");
                ConfigSnapshot::error_fallback(msg)
            }
        };
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (initial_catalog_tx, initial_catalog_rx) = watch::channel(false);
        let (shutdown_done, _) = watch::channel(false);
        Arc::new_cyclic(|weak| {
            let mut runtimes = HashMap::new();
            for cfg in initial.servers.values() {
                runtimes.insert(
                    cfg.name.clone(),
                    Arc::new(ServerRuntime::new(namespace_desc_for(cfg, None))),
                );
            }
            Self {
                default_cwd,
                manager_config,
                self_weak: weak.clone(),
                shutdown_token: CancellationToken::new(),
                started: AtomicBool::new(false),
                shutdown_started: AtomicBool::new(false),
                shutdown_done,
                config: RwLock::new(initial),
                pool: StdMutex::new(BTreeMap::new()),
                connect_locks: StdMutex::new(HashMap::new()),
                runtimes: StdMutex::new(runtimes),
                reload_lock: tokio::sync::Mutex::new(()),
                initial_catalog_tx,
                initial_catalog_rx,
                events_tx,
                events_rx: tokio::sync::Mutex::new(Some(events_rx)),
                background_handles: Arc::new(StdMutex::new(Vec::new())),
            }
        })
    }

    pub fn start(self: &Arc<Self>) {
        if self.shutdown_token.is_cancelled() {
            return;
        }
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            self.started.store(false, Ordering::Release);
            tracing::warn!("MCP start deferred: no tokio runtime context");
            return;
        }

        self.spawn_initial_task();
        self.spawn_event_task();
        self.spawn_reaper_task();
    }

    pub fn has_deferred_exposure(&self) -> bool {
        let snapshot = self.config.read().unwrap_or_else(|e| e.into_inner());
        snapshot.enabled
            && snapshot.servers.values().any(|cfg| {
                !cfg.disabled
                    && cfg.config_error.is_none()
                    && cfg.exposure == ToolExposure::Deferred
            })
    }

    pub fn catalog_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.catalog_tools_impl()
    }

    pub fn namespaces(&self) -> Vec<ToolNamespace> {
        self.namespaces_impl()
    }

    /// Namespace summaries from `mcp.json` only (never `initialize` instructions or
    /// connection state), so the system prompt does not depend on which servers
    /// have connected yet.
    pub fn static_namespaces(&self) -> Vec<ToolNamespace> {
        let snapshot = self.config.read().unwrap_or_else(|e| e.into_inner());
        if !snapshot.enabled {
            return Vec::new();
        }
        let mut by_name = BTreeMap::new();
        for cfg in snapshot.servers.values() {
            if cfg.disabled || cfg.config_error.is_some() || cfg.exposure != ToolExposure::Deferred
            {
                continue;
            }
            by_name
                .entry(namespace_name(&cfg.name))
                .or_insert_with(|| ToolNamespace {
                    name: namespace_name(&cfg.name),
                    description: Some(namespace_desc_for(cfg, None)),
                });
        }
        by_name.into_values().collect()
    }

    pub fn server_summaries(&self) -> Vec<McpServerSummary> {
        let (global_enabled, servers) = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            (snap.enabled, snap.servers.clone())
        };
        let pool_snapshot: Vec<(PoolKey, Arc<Connection>)> = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let runtimes: HashMap<String, Arc<ServerRuntime>> = self
            .runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        servers
            .values()
            .map(|cfg| {
                let active = global_enabled && !cfg.disabled;
                let runtime_snapshot = runtimes.get(&cfg.name).map(|rt| {
                    let st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        st.tools.len(),
                        st.skipped_tools,
                        st.last_error.clone(),
                        st.connecting,
                        st.namespace_desc.clone(),
                    )
                });
                let (tool_count, skipped_count, last_error, connecting, ns_desc) = runtime_snapshot
                    .unwrap_or_else(|| (0, 0, None, false, namespace_desc_for(cfg, None)));
                let has_live = pool_snapshot
                    .iter()
                    .any(|(k, c)| k.server() == cfg.name && c.is_alive());

                let (state, error) = if !active {
                    (McpServerState::Disabled, None)
                } else if let Some(cfg_err) = &cfg.config_error {
                    (McpServerState::Error, Some(cfg_err.clone()))
                } else if connecting {
                    (McpServerState::Connecting, last_error)
                } else if has_live {
                    (McpServerState::Ready, None)
                } else if let Some(err) = last_error {
                    (McpServerState::Error, Some(err))
                } else {
                    (McpServerState::Closed, None)
                };

                McpServerSummary {
                    name: cfg.name.clone(),
                    namespace: namespace_name(&cfg.name),
                    description: ns_desc,
                    exposure: cfg.exposure,
                    level: cfg.level,
                    state,
                    tool_count,
                    skipped_tool_count: skipped_count,
                    error,
                    transport: cfg.transport.as_str().to_string(),
                }
            })
            .collect()
    }

    pub fn list_result(&self) -> McpListResult {
        let (enabled, config_error) = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            (snap.enabled, snap.config_error.clone())
        };
        McpListResult {
            enabled,
            path: self.manager_config.config_path.display().to_string(),
            servers: self.server_summaries(),
            config_error,
            has_deferred: self.has_deferred_exposure(),
        }
    }

    pub async fn ensure_server_ready(
        &self,
        server: &str,
        cwd: Option<&Path>,
    ) -> Result<(), String> {
        let cfg = self.active_server_config(server)?;
        let dir = cwd.unwrap_or(&self.default_cwd);
        self.get_connection(&cfg, dir, None).await.map(|_| ())
    }

    pub async fn ensure_all_started(&self, cwd: &Path) {
        let configs = self.active_server_configs();
        let concurrency = self.manager_config.connect_concurrency.max(1);
        futures::stream::iter(configs.into_iter().map(|cfg| async move {
            if let Err(err) = self.ensure_server_ready(&cfg.name, Some(cwd)).await {
                tracing::warn!(server = %cfg.name, error = %err, "MCP prewarm failed");
            }
        }))
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;
        let _ = self.initial_catalog_tx.send(true);
    }

    pub async fn refresh_catalog(&self) {
        let configs = self.active_server_configs();
        let concurrency = self.manager_config.connect_concurrency.max(1);
        futures::stream::iter(configs.into_iter().map(|cfg| async move {
            if let Some(conn) = self.live_conn_for_server(&cfg.name) {
                if let Err(err) = self.fetch_and_apply_tools(&cfg, &conn).await {
                    tracing::warn!(server = %cfg.name, error = %err, "MCP catalog refresh failed");
                }
            } else if let Err(err) = self.get_connection(&cfg, &self.default_cwd, None).await {
                tracing::warn!(server = %cfg.name, error = %err, "MCP refresh connect failed");
            }
        }))
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;
        let _ = self.initial_catalog_tx.send(true);
    }

    pub async fn wait_initial_catalog(&self, timeout: Duration) -> bool {
        if *self.initial_catalog_rx.borrow() {
            return true;
        }
        let mut rx = self.initial_catalog_rx.clone();
        tokio::time::timeout(timeout, rx.wait_for(|v| *v))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        args: serde_json::Value,
        working_dir: &Path,
        cancel_token: Option<CancellationToken>,
    ) -> Result<ToolOutput, String> {
        if self.shutdown_token.is_cancelled() {
            return Err("MCP manager is shut down".to_string());
        }
        if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Ok(ToolOutput::error("Tool execution cancelled"));
        }
        let cfg = self.active_server_config(server_name)?;

        // 当前活连接目录已明确撤回该工具时不盲调。
        if self
            .live_conn_for_key(&Self::pool_key_for(&cfg, working_dir))
            .is_some()
            && self.tool_known_withdrawn(server_name, tool_name)
        {
            return Err(format!(
                "MCP tool '{tool_name}' on server '{server_name}' is no longer available"
            ));
        }

        let connect_fut = self.get_connection(&cfg, working_dir, None);
        let cancel_wait = || {
            let token = cancel_token.clone();
            async move {
                match token {
                    Some(t) => t.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            }
        };
        let mut conn = match tokio::select! {
            biased;
            () = cancel_wait() => return Ok(ToolOutput::error("Tool execution cancelled")),
            res = connect_fut => res,
        } {
            Ok(c) => c,
            Err(err) => return Err(err),
        };

        // 调用前发现断线只重连一次；tools/call 发出后绝不重试。
        if !conn.is_alive() {
            conn = self.get_connection(&cfg, working_dir, None).await?;
        }

        if self.tool_known_withdrawn(server_name, tool_name) {
            return Err(format!(
                "MCP tool '{tool_name}' on server '{server_name}' is no longer available"
            ));
        }

        conn.call_tool(
            tool_name,
            args,
            Duration::from_secs(cfg.call_timeout_secs),
            Duration::from_secs(cfg.total_timeout_secs),
            cancel_token,
        )
        .await
    }

    pub async fn test_server(&self, name: &str) -> Result<McpServerTestReport, String> {
        let cfg = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            snap.servers.get(name).cloned()
        }
        .ok_or_else(|| format!("MCP server '{name}' is not configured"))?;

        let mut report = McpServerTestReport {
            ok: false,
            server_name: name.to_string(),
            server_info: None,
            protocol_version: None,
            latency_ms: 0,
            tool_count: 0,
            tools: Vec::new(),
            skipped_tools: Vec::new(),
            error: None,
            stderr_tail: None,
        };
        if let Some(err) = &cfg.config_error {
            report.error = Some(err.clone());
            return Ok(report);
        }

        let secrets = cfg.secrets();
        let stderr_tail = StderrTail::default();
        let startup_timeout = Duration::from_secs(cfg.startup_timeout_secs.clamp(1, 60));
        let start = Instant::now();
        let open_fut = open_connection(OpenConnectionArgs {
            cfg: cfg.clone(),
            cwd: cfg.startup_cwd(&self.default_cwd),
            startup_timeout,
            close_timeout: Duration::from_secs(3),
            manager_shutdown: self.shutdown_token.clone(),
            events_tx: self.events_tx.clone(),
            stderr_tail: stderr_tail.clone(),
        });
        let opened = tokio::time::timeout(startup_timeout + Duration::from_secs(10), open_fut)
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "MCP test connection timed out after {}s",
                    startup_timeout.as_secs()
                ))
            });

        let conn = match opened {
            Ok(c) => c,
            Err(err) => {
                report.error = Some(redact_secrets(&err, &secrets));
                report.stderr_tail = stderr_tail.text(&secrets);
                report.latency_ms = start.elapsed().as_millis() as u64;
                return Ok(report);
            }
        };

        report.server_info = conn.info.server_info.clone();
        report.protocol_version = Some(conn.info.protocol_version.clone());
        let page_timeout = Duration::from_secs(cfg.call_timeout_secs.clamp(1, 30));
        let listed = tokio::time::timeout(
            page_timeout + Duration::from_secs(2),
            conn.fetch_tools_raw(page_timeout),
        )
        .await
        .unwrap_or_else(|_| Err("tools/list timed out during mcp test".to_string()));

        let ns_desc = namespace_desc_for(&cfg, conn.info.instructions.as_deref());
        match listed {
            Ok(mut raw_tools) => {
                raw_tools.sort_by(|a, b| a.name.cmp(&b.name));
                let mut tools = Vec::new();
                for raw in &raw_tools {
                    let raw_name = raw.name.to_string();
                    let tool = McpTool::from_rmcp(self.self_weak.clone(), &cfg, raw, &ns_desc);
                    if !tool.is_declarable_schema() {
                        report.skipped_tools.push(raw_name);
                        continue;
                    }
                    let yomi_name = tool.name().to_string();
                    let description = tool.desc().to_string();
                    tools.push(McpToolInfo {
                        name: raw_name,
                        tool_name: yomi_name,
                        description,
                    });
                }
                tools.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
                report.tool_count = tools.len();
                report.tools = tools;
                report.ok = true;
            }
            Err(err) => {
                report.error = Some(redact_secrets(&err, &secrets));
            }
        }
        report.latency_ms = start.elapsed().as_millis() as u64;
        let _ = conn.close_and_wait(Duration::from_secs(3)).await;
        report.stderr_tail = stderr_tail.text(&secrets);
        Ok(report)
    }

    pub async fn reconnect_server(&self, name: &str) -> Result<(), String> {
        let cfg = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            snap.servers.get(name).cloned()
        }
        .ok_or_else(|| format!("MCP server '{name}' is not configured"))?;

        let global_enabled = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .enabled;
        self.close_matching_conns(|k| k.server() == name).await;

        if !global_enabled || cfg.disabled {
            return Err(format!("MCP server '{name}' is disabled"));
        }
        if let Some(err) = &cfg.config_error {
            return Err(err.clone());
        }

        let runtime = self.runtime_for_config(&cfg);
        runtime.reset(namespace_desc_for(&cfg, None));
        self.get_connection(&cfg, &self.default_cwd, None)
            .await
            .map(|_| ())
    }

    pub async fn reconnect_all(&self) {
        for cfg in self.active_server_configs() {
            if let Err(err) = self.reconnect_server(&cfg.name).await {
                tracing::warn!(server = %cfg.name, error = %err, "MCP reconnect failed");
            }
        }
    }

    pub async fn reload(&self) -> Result<(), String> {
        let _reload_guard = self.reload_lock.lock().await;
        let new_snap = match read_config_file(&self.manager_config.config_path, &self.default_cwd) {
            Ok(s) => s,
            Err(err) => {
                let msg = {
                    let mut snap = self.config.write().unwrap_or_else(|e| e.into_inner());
                    let secrets: Vec<String> =
                        snap.servers.values().flat_map(|c| c.secrets()).collect();
                    let clean = redact_secrets(&err, &secrets);
                    snap.config_error = Some(clean.clone());
                    clean
                };
                tracing::warn!(error = %msg, "MCP config reload failed; keeping old config");
                return Err(msg);
            }
        };

        let new_enabled = new_snap.enabled;
        let new_servers = new_snap.servers.clone();
        let old_snap = {
            let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *guard, new_snap)
        };

        let mut close_names = BTreeSet::new();
        let mut to_connect = Vec::new();
        let mut all_names: BTreeSet<&String> = old_snap.servers.keys().collect();
        all_names.extend(new_servers.keys());

        for name in all_names {
            let old_cfg = old_snap.servers.get(name);
            let new_cfg = new_servers.get(name);
            let old_active = old_snap.enabled && old_cfg.is_some_and(|c| !c.disabled);
            let new_active = new_enabled && new_cfg.is_some_and(|c| !c.disabled);
            let unchanged = old_active == new_active && (!new_active || old_cfg == new_cfg);
            if unchanged {
                if let Some(nc) = new_cfg {
                    self.ensure_runtime_for_config(nc);
                }
                continue;
            }
            close_names.insert(name.clone());
            if new_active {
                if let Some(nc) = new_cfg {
                    self.runtime_for_config(nc)
                        .reset(namespace_desc_for(nc, None));
                    to_connect.push(nc.clone());
                }
            } else {
                self.runtimes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(name);
            }
        }

        self.close_matching_conns(|k| close_names.contains(k.server()))
            .await;

        let concurrency = self.manager_config.connect_concurrency.max(1);
        futures::stream::iter(to_connect.into_iter().map(|cfg| async move {
            if let Err(err) = self.get_connection(&cfg, &self.default_cwd, None).await {
                tracing::warn!(server = %cfg.name, error = %err, "MCP reload connect failed");
            }
        }))
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;
        Ok(())
    }

    pub async fn shutdown(&self) {
        if self.shutdown_started.swap(true, Ordering::AcqRel) {
            let mut rx = self.shutdown_done.subscribe();
            if !*rx.borrow() {
                let _ = tokio::time::timeout(Duration::from_secs(15), rx.wait_for(|v| *v)).await;
            }
            return;
        }

        self.shutdown_token.cancel();
        let conns = self.drain_pool();
        for c in &conns {
            c.initiate_close();
        }
        let close_timeout = self.manager_config.close_timeout;
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            futures::future::join_all(conns.iter().map(|c| c.close_and_wait(close_timeout))).await;
        })
        .await;

        let handles: Vec<JoinHandle<()>> = self
            .background_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let _ =
            tokio::time::timeout(Duration::from_secs(10), futures::future::join_all(handles)).await;

        self.runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let _ = self.initial_catalog_tx.send(true);
        let _ = self.shutdown_done.send(true);
    }

    fn spawn_bg(&self, handle: JoinHandle<()>) {
        self.background_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle);
    }

    fn spawn_initial_task(&self) {
        let weak = self.self_weak.clone();
        let token = self.shutdown_token.clone();
        let delays = self.manager_config.auto_retry_delays.clone();
        let concurrency = self.manager_config.connect_concurrency.max(1);
        let initial_tx = self.initial_catalog_tx.clone();

        let handle = tokio::spawn(async move {
            let configs = weak
                .upgrade()
                .map(|mgr| mgr.active_server_configs())
                .unwrap_or_default();
            let results = futures::stream::iter(configs.into_iter().map(|cfg| {
                let weak = weak.clone();
                async move {
                    let name = cfg.name.clone();
                    let ok = match weak.upgrade() {
                        Some(mgr) => mgr.ensure_server_ready(&name, None).await.is_ok(),
                        None => false,
                    };
                    (name, ok)
                }
            }))
            .buffer_unordered(concurrency)
            .collect::<Vec<_>>()
            .await;
            let _ = initial_tx.send(true);

            let failed: Vec<String> = results
                .into_iter()
                .filter(|(_, ok)| !ok)
                .map(|(name, _)| name)
                .collect();
            let mut retry_handles = Vec::new();
            for name in failed {
                let weak = weak.clone();
                let token = token.clone();
                let delays = delays.clone();
                let rh = tokio::spawn(async move {
                    for delay in delays {
                        tokio::select! {
                            biased;
                            () = token.cancelled() => break,
                            () = tokio::time::sleep(delay) => {}
                        }
                        if token.is_cancelled() {
                            break;
                        }
                        let Some(mgr) = weak.upgrade() else { break };
                        if mgr.shutdown_token.is_cancelled() {
                            break;
                        }
                        match mgr.ensure_server_ready(&name, None).await {
                            Ok(()) => break,
                            Err(err) => {
                                tracing::warn!(server = %name, error = %err, "MCP startup retry failed");
                            }
                        }
                    }
                });
                retry_handles.push(rh);
            }
            let _ = futures::future::join_all(retry_handles).await;
        });
        self.spawn_bg(handle);
    }

    fn spawn_event_task(&self) {
        let weak = self.self_weak.clone();
        let token = self.shutdown_token.clone();
        let debounce = self.manager_config.list_changed_debounce;

        let handle = tokio::spawn(async move {
            let mut rx = {
                let Some(mgr) = weak.upgrade() else { return };
                let mut slot = mgr.events_rx.lock().await;
                let Some(rx) = slot.take() else { return };
                rx
            };
            let mut pending: HashMap<String, tokio::time::Instant> = HashMap::new();
            loop {
                let next_deadline = pending.values().min().copied();
                let timer = async move {
                    match next_deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::pin!(timer);
                tokio::select! {
                    biased;
                    () = token.cancelled() => break,
                    msg = rx.recv() => match msg {
                        Some(server) => {
                            pending.insert(server, tokio::time::Instant::now() + debounce);
                        }
                        None => break,
                    },
                    () = &mut timer => {
                        let now = tokio::time::Instant::now();
                        let due: Vec<String> = pending
                            .iter()
                            .filter(|(_, at)| **at <= now)
                            .map(|(k, _)| k.clone())
                            .collect();
                        for server in due {
                            pending.remove(&server);
                            if let Some(mgr) = weak.upgrade() {
                                mgr.refresh_live_server_tools(&server).await;
                            }
                        }
                    }
                }
            }
        });
        self.spawn_bg(handle);
    }

    fn spawn_reaper_task(&self) {
        let weak = self.self_weak.clone();
        let token = self.shutdown_token.clone();
        let interval = self
            .manager_config
            .idle_scan_interval
            .max(Duration::from_secs(1));
        let handle = tokio::spawn(async move {
            let start = tokio::time::Instant::now() + interval;
            let mut ticker = tokio::time::interval_at(start, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    () = token.cancelled() => break,
                    _ = ticker.tick() => {
                        if let Some(mgr) = weak.upgrade() {
                            mgr.reap_idle_once().await;
                        }
                    }
                }
            }
        });
        self.spawn_bg(handle);
    }

    async fn reap_idle_once(&self) {
        let (global_enabled, configs) = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            (snap.enabled, snap.servers.clone())
        };
        let mut removed = Vec::new();
        {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            let stdio_keys: Vec<PoolKey> = pool.keys().filter(|k| k.is_stdio()).cloned().collect();
            for key in stdio_keys {
                let inactive = match configs.get(key.server()) {
                    Some(cfg) => !global_enabled || cfg.disabled || cfg.config_error.is_some(),
                    None => true,
                };
                let Some(conn) = pool.get(&key) else { continue };
                let should_close = if inactive {
                    true
                } else {
                    let idle_secs = configs.get(key.server()).map_or(0, |c| c.idle_timeout_secs);
                    conn.try_mark_idle_closing(Duration::from_secs(idle_secs))
                };
                if should_close {
                    if let Some(conn) = pool.remove(&key) {
                        removed.push(conn);
                    }
                }
            }
        }
        if removed.is_empty() {
            return;
        }
        let close_timeout = self.manager_config.close_timeout;
        futures::future::join_all(removed.iter().map(|c| c.close_and_wait(close_timeout))).await;
    }

    async fn refresh_live_server_tools(&self, server: &str) {
        let cfg = match self.active_server_config(server) {
            Ok(c) => c,
            Err(_) => return,
        };
        let Some(conn) = self.live_conn_for_server(server) else {
            return;
        };
        if let Err(err) = self.fetch_and_apply_tools(&cfg, &conn).await {
            tracing::warn!(server = %server, error = %err, "MCP list_changed refresh failed");
        }
    }

    async fn get_connection(
        &self,
        cfg: &McpServerConfig,
        working_dir: &Path,
        startup_timeout: Option<Duration>,
    ) -> Result<Arc<Connection>, String> {
        if self.shutdown_token.is_cancelled() {
            return Err("MCP manager is shut down".to_string());
        }
        let key = Self::pool_key_for(cfg, working_dir);
        if let Some(conn) = self.live_conn_for_key(&key) {
            return Ok(conn);
        }

        let key_lock = {
            let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _key_guard = key_lock.lock().await;

        if self.shutdown_token.is_cancelled() {
            return Err("MCP manager is shut down".to_string());
        }
        let existing = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned();
        if let Some(existing) = existing {
            if existing.is_alive() {
                return Ok(existing);
            }
            {
                let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                if pool.get(&key).is_some_and(|c| Arc::ptr_eq(c, &existing)) {
                    pool.remove(&key);
                }
            }
            existing
                .close_and_wait(self.manager_config.close_timeout)
                .await;
        }

        let runtime = self.runtime_for_config(cfg);
        runtime
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connecting = true;

        let connect_cwd = match &key {
            PoolKey::Stdio { cwd, .. } => cwd.clone(),
            PoolKey::Http { .. } => self.default_cwd.clone(),
        };
        let startup_timeout =
            startup_timeout.unwrap_or_else(|| Duration::from_secs(cfg.startup_timeout_secs));
        let opened = open_connection(OpenConnectionArgs {
            cfg: cfg.clone(),
            cwd: connect_cwd,
            startup_timeout,
            close_timeout: self.manager_config.close_timeout,
            manager_shutdown: self.shutdown_token.clone(),
            events_tx: self.events_tx.clone(),
            stderr_tail: StderrTail::default(),
        })
        .await;
        let conn = match opened {
            Ok(c) => c,
            Err(err) => {
                let err = redact_secrets(&err, &cfg.secrets());
                let mut st = runtime.state.lock().unwrap_or_else(|e| e.into_inner());
                st.connecting = false;
                st.last_error = Some(err.clone());
                return Err(err);
            }
        };
        let mut pending = PendingPoolConn(Some(Arc::clone(&conn)));

        match self.fetch_and_apply_tools(cfg, &conn).await {
            Ok(()) if conn.is_alive() => {
                runtime
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .connecting = false;
                self.pool
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key, Arc::clone(&conn));
                pending.0 = None;
                Ok(conn)
            }
            Ok(()) => {
                let msg = format!("MCP server '{}' connection closed during startup", cfg.name);
                runtime
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_error = Some(msg.clone());
                pending.0 = None;
                conn.close_and_wait(self.manager_config.close_timeout).await;
                runtime
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .connecting = false;
                Err(msg)
            }
            Err(err) => {
                {
                    let mut st = runtime.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.connecting = false;
                    st.last_error = Some(err.clone());
                }
                pending.0 = None;
                conn.close_and_wait(self.manager_config.close_timeout).await;
                Err(err)
            }
        }
    }

    async fn fetch_and_apply_tools(
        &self,
        cfg: &McpServerConfig,
        conn: &Connection,
    ) -> Result<(), String> {
        let runtime = self.runtime_for_config(cfg);
        let _catalog_guard = runtime.catalog_lock.lock().await;
        let page_timeout = Duration::from_secs(cfg.call_timeout_secs.clamp(1, 30));
        let mut raw_tools = conn.fetch_tools_raw(page_timeout).await?;
        raw_tools.sort_by(|a, b| a.name.cmp(&b.name));

        let ns_desc = namespace_desc_for(cfg, conn.info.instructions.as_deref());
        let mut tools: BTreeMap<String, Arc<McpTool>> = BTreeMap::new();
        let mut listed = BTreeSet::new();
        let mut skipped = 0usize;
        for raw in &raw_tools {
            let raw_name = raw.name.to_string();
            listed.insert(raw_name.clone());
            let tool = McpTool::from_rmcp(self.self_weak.clone(), cfg, raw, &ns_desc);
            if !tool.is_declarable_schema() {
                skipped += 1;
                tracing::warn!(
                    server = %cfg.name,
                    tool = %raw_name,
                    "skipping MCP tool with non-declarable input schema"
                );
                continue;
            }
            let yomi_name = mcp_tool_name(&cfg.name, &raw_name);
            if tools.contains_key(&yomi_name) {
                tracing::warn!(
                    server = %cfg.name,
                    tool = %raw_name,
                    yomi_name = %yomi_name,
                    "duplicate MCP tool name from same server; skipping"
                );
                continue;
            }
            tools.insert(yomi_name, tool);
        }

        {
            let mut st = runtime.state.lock().unwrap_or_else(|e| e.into_inner());
            st.tools = tools;
            st.listed_raw_tools = listed;
            st.catalog_initialized = true;
            st.namespace_desc = ns_desc;
            st.skipped_tools = skipped;
            st.last_error = None;
        }
        Ok(())
    }

    fn catalog_tools_impl(&self) -> Vec<Arc<dyn Tool>> {
        let (global_enabled, servers) = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            (snap.enabled, snap.servers.clone())
        };
        let runtimes: HashMap<String, Arc<ServerRuntime>> = self
            .runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut candidates: Vec<(String, String, Arc<McpTool>)> = Vec::new();
        for (name, cfg) in &servers {
            if !global_enabled || cfg.disabled || cfg.config_error.is_some() {
                continue;
            }
            let Some(rt) = runtimes.get(name) else {
                continue;
            };
            let tools: Vec<Arc<McpTool>> = rt
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tools
                .values()
                .filter(|t| t.is_declarable_schema())
                .cloned()
                .collect();
            for tool in tools {
                candidates.push((tool.name().to_string(), name.clone(), tool));
            }
        }
        candidates.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));

        let mut out: Vec<Arc<dyn Tool>> = Vec::new();
        let mut seen = BTreeSet::new();
        for (yomi_name, server, tool) in candidates {
            if seen.insert(yomi_name.clone()) {
                out.push(tool);
            } else {
                tracing::warn!(
                    tool = %yomi_name,
                    server = %server,
                    "skipping MCP tool colliding on yomi tool name"
                );
            }
        }
        out
    }

    fn namespaces_impl(&self) -> Vec<ToolNamespace> {
        let mut by_name = BTreeMap::new();
        for tool in self.catalog_tools_impl() {
            if let Some(ns) = tool.namespace() {
                by_name.entry(ns.name.clone()).or_insert(ns);
            }
        }
        by_name.into_values().collect()
    }

    fn active_server_config(&self, server: &str) -> Result<McpServerConfig, String> {
        let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
        if self.shutdown_token.is_cancelled() {
            return Err("MCP manager is shut down".to_string());
        }
        let cfg = snap
            .servers
            .get(server)
            .ok_or_else(|| format!("MCP server '{server}' is not configured"))?;
        if !snap.enabled {
            return Err("MCP is disabled in mcp.json".to_string());
        }
        if cfg.disabled {
            return Err(format!("MCP server '{server}' is disabled"));
        }
        if let Some(err) = &cfg.config_error {
            return Err(err.clone());
        }
        Ok(cfg.clone())
    }

    fn active_server_configs(&self) -> Vec<McpServerConfig> {
        let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
        if !snap.enabled {
            return Vec::new();
        }
        snap.servers
            .values()
            .filter(|c| !c.disabled && c.config_error.is_none())
            .cloned()
            .collect()
    }

    fn tool_known_withdrawn(&self, server: &str, tool_name: &str) -> bool {
        let rt = self
            .runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(server)
            .cloned();
        rt.is_some_and(|rt| {
            let st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
            st.catalog_initialized && !st.listed_raw_tools.contains(tool_name)
        })
    }

    fn pool_key_for(cfg: &McpServerConfig, working_dir: &Path) -> PoolKey {
        match cfg.transport {
            McpTransportKind::Http => PoolKey::Http {
                server: cfg.name.clone(),
            },
            McpTransportKind::Stdio => {
                let dir = cfg
                    .cwd
                    .clone()
                    .unwrap_or_else(|| resolve_pool_cwd(working_dir));
                PoolKey::Stdio {
                    server: cfg.name.clone(),
                    cwd: resolve_pool_cwd(&dir),
                }
            }
        }
    }

    fn live_conn_for_key(&self, key: &PoolKey) -> Option<Arc<Connection>> {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .filter(|c| c.is_alive())
            .cloned()
    }

    fn live_conn_for_server(&self, server: &str) -> Option<Arc<Connection>> {
        let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.iter()
            .find(|(k, c)| k.server() == server && c.is_alive())
            .map(|(_, c)| Arc::clone(c))
    }

    fn runtime_for_config(&self, cfg: &McpServerConfig) -> Arc<ServerRuntime> {
        let mut map = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(cfg.name.clone())
            .or_insert_with(|| Arc::new(ServerRuntime::new(namespace_desc_for(cfg, None))))
            .clone()
    }

    fn ensure_runtime_for_config(&self, cfg: &McpServerConfig) {
        self.runtime_for_config(cfg);
    }

    async fn close_matching_conns<F>(&self, pred: F)
    where
        F: Fn(&PoolKey) -> bool,
    {
        let removed: Vec<Arc<Connection>> = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<PoolKey> = pool.keys().filter(|k| pred(k)).cloned().collect();
            keys.iter().filter_map(|k| pool.remove(k)).collect()
        };
        for c in &removed {
            c.initiate_close();
        }
        let close_timeout = self.manager_config.close_timeout;
        futures::future::join_all(removed.iter().map(|c| c.close_and_wait(close_timeout))).await;
    }

    fn drain_pool(&self) -> Vec<Arc<Connection>> {
        std::mem::take(&mut *self.pool.lock().unwrap_or_else(|e| e.into_inner()))
            .into_values()
            .collect()
    }
}

fn namespace_desc_for(cfg: &McpServerConfig, instructions: Option<&str>) -> String {
    if let Some(text) = instructions {
        let line = summary_text(text, 250);
        if !line.is_empty() {
            return line;
        }
    }
    if let Some(desc) = &cfg.description {
        let line = summary_text(desc, 250);
        if !line.is_empty() {
            return line;
        }
    }
    format!("MCP tools from server {}", cfg.name)
        .chars()
        .take(250)
        .collect()
}

impl ToolCatalog for McpManager {
    fn catalog_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.catalog_tools_impl()
    }

    fn namespaces(&self) -> Vec<ToolNamespace> {
        self.namespaces_impl()
    }

    fn has_deferred_tools(&self) -> bool {
        self.has_deferred_exposure()
    }

    fn static_namespaces(&self) -> Vec<ToolNamespace> {
        self.static_namespaces()
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        let handles = self
            .background_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for h in handles.iter() {
            h.abort();
        }
        let pool = self.pool.get_mut().unwrap_or_else(|e| e.into_inner());
        for (_, conn) in std::mem::take(pool) {
            conn.initiate_close();
        }
    }
}

#[cfg(test)]
#[path = "manager_test.rs"]
mod tests;
