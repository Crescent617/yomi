//! `McpManager`：连接池、工具目录、生命周期与热加载。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock, Weak};
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::config::{
    is_active_cfg, namespace_name, read_extensions_config, redact_secrets, summary_text,
    ConfigSnapshot, McpServerConfig, McpTransportKind,
};
use super::connection::{
    open_connection, resolve_pool_cwd, CatalogChangeBus, Connection, OpenConnectionArgs,
    StderrTail, CLOSE_DRAIN_GRACE_SECS,
};
use super::tool::{mcp_tool_name, McpTool};
use crate::permission::Level;
use crate::tools::{Tool, ToolCatalog, ToolExposure, ToolNamespace};
use crate::types::ToolOutput;
use crate::wire::mcp::{
    McpListResult, McpServerState, McpServerSummary, McpServerTestReport, McpToolInfo,
};

const MCP_RELOAD_LOCK_WAIT: Duration = Duration::from_secs(30);
/// install/remove 落盘后内部热更的等锁预算：覆盖最长持锁方（如 mcp reconnect 批 180s）。
const EXT_CHANGE_MCP_RELOAD_LOCK_WAIT: Duration = Duration::from_secs(240);
const MCP_PRECONNECT_BATCH_TIMEOUT: Duration = Duration::from_secs(90);
const RECONNECT_BATCH_TIMEOUT: Duration = Duration::from_mins(3);
const MIN_CLOSE_TIMEOUT_SECS: u64 = 1;
const MAX_CLOSE_TIMEOUT_SECS: u64 = 15;
const TEST_STARTUP_MAX_SECS: u64 = 45;
const TEST_OPEN_MARGIN_SECS: u64 = 10;
const LIST_FETCH_DEADLINE_SECS: u64 = 30;

pub(crate) const MCP_CLOSE_WORST_SECS: u64 = MAX_CLOSE_TIMEOUT_SECS + CLOSE_DRAIN_GRACE_SECS;
pub(crate) const MCP_RECONNECT_SERVER_WORST_SECS: u64 =
    MCP_RELOAD_LOCK_WAIT.as_secs() + RECONNECT_BATCH_TIMEOUT.as_secs();
pub(crate) const MCP_RELOAD_SERVER_WORST_SECS: u64 =
    MCP_RELOAD_LOCK_WAIT.as_secs() + MCP_CLOSE_WORST_SECS + MCP_PRECONNECT_BATCH_TIMEOUT.as_secs();
pub(crate) const MCP_EXT_CHANGE_SERVER_WORST_SECS: u64 = EXT_CHANGE_MCP_RELOAD_LOCK_WAIT.as_secs()
    + MCP_CLOSE_WORST_SECS
    + MCP_PRECONNECT_BATCH_TIMEOUT.as_secs();
const _: () = assert!(
    EXT_CHANGE_MCP_RELOAD_LOCK_WAIT.as_secs() >= RECONNECT_BATCH_TIMEOUT.as_secs(),
    "extension hot-reload lock wait must cover the longest lock holder (mcp reconnect batch)"
);
pub(crate) const MCP_TEST_SERVER_WORST_SECS: u64 = (TEST_STARTUP_MAX_SECS + TEST_OPEN_MARGIN_SECS)
    + LIST_FETCH_DEADLINE_SECS
    + MCP_CLOSE_WORST_SECS;

const KEY_LOCK_STRIPES: usize = 64;

#[derive(Debug, Clone)]
pub struct McpManagerConfig {
    pub extensions_dir: PathBuf,
    pub idle_scan_interval: Duration,
    pub auto_retry_delays: Vec<Duration>,
    pub connect_concurrency: usize,
    pub close_timeout: Duration,
    pub list_changed_debounce: Duration,
}

impl Default for McpManagerConfig {
    fn default() -> Self {
        Self {
            extensions_dir: PathBuf::from(crate::extension::DIR_NAME),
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

fn stripe_for(key: &PoolKey) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() % KEY_LOCK_STRIPES as u64) as usize
}

struct ServerRuntimeState {
    tools: BTreeMap<String, Arc<McpTool>>,
    namespace_desc: String,
    skipped_tools: usize,
    last_error: Option<String>,
    connecting_count: usize,
}

struct ServerRuntime {
    catalog_lock: StdMutex<()>,
    state: StdMutex<ServerRuntimeState>,
}

impl ServerRuntime {
    fn new(namespace_desc: String) -> Self {
        Self {
            catalog_lock: StdMutex::new(()),
            state: StdMutex::new(ServerRuntimeState {
                tools: BTreeMap::new(),
                namespace_desc,
                skipped_tools: 0,
                last_error: None,
                connecting_count: 0,
            }),
        }
    }

    fn reset(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // 保留旧目录（tools/namespace_desc/skipped_tools）供重连或预连失败期间懒连；
        // 目录三元组只在成功拉到 tools/list 后由 rebuild_catalog_for_server 原子替换。
        st.last_error = None;
        // connecting_count 由 ConnectingGuard 的创建/Drop 独占维护。
    }
}

struct ConnectingGuard {
    runtime: Arc<ServerRuntime>,
}

impl ConnectingGuard {
    fn new(runtime: Arc<ServerRuntime>) -> Self {
        runtime
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connecting_count += 1;
        Self { runtime }
    }
}

impl Drop for ConnectingGuard {
    fn drop(&mut self) {
        let mut st = self.runtime.state.lock().unwrap_or_else(|e| e.into_inner());
        st.connecting_count = st.connecting_count.saturating_sub(1);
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
    key_locks: [tokio::sync::Mutex<()>; KEY_LOCK_STRIPES],
    epochs: StdMutex<HashMap<String, u64>>,
    all_conns: StdMutex<HashMap<u64, Weak<Connection>>>,
    runtimes: StdMutex<HashMap<String, Arc<ServerRuntime>>>,
    reload_lock: tokio::sync::Mutex<()>,
    ext_change_lock_wait_ms: AtomicU64,
    #[cfg(test)]
    pub(in crate::mcp) initial_batch_done: AtomicBool,
    changes: Arc<CatalogChangeBus>,
    background_handles: Arc<StdMutex<Vec<JoinHandle<()>>>>,
}

/// 不透明持锁凭据：只有经 `begin_reload` 拿到它才能在持锁状态下读盘、比对与 apply。
pub(crate) struct McpReloadGuard<'a> {
    mgr: &'a McpManager,
    guard: tokio::sync::MutexGuard<'a, ()>,
}

impl McpReloadGuard<'_> {
    pub(crate) fn read_disk(&self) -> ConfigSnapshot {
        self.mgr.read_disk_config()
    }

    pub(crate) fn matches_current(&self, snap: &ConfigSnapshot) -> bool {
        *self.mgr.config.read().unwrap_or_else(|e| e.into_inner()) == *snap
    }

    pub(crate) async fn apply(self, snap: ConfigSnapshot) {
        let Self { mgr, guard } = self;
        mgr.apply_config_inner(snap).await;
        drop(guard);
    }
}

#[allow(clippy::missing_fields_in_debug)] // 内部状态省略
impl std::fmt::Debug for McpManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpManager")
            .field("extensions_dir", &self.manager_config.extensions_dir)
            .field("started", &self.started.load(Ordering::Acquire))
            .finish()
    }
}

impl McpManager {
    #[cfg(test)]
    #[allow(clippy::needless_pass_by_value)]
    pub(crate) fn new(data_dir: PathBuf, default_cwd: PathBuf) -> Arc<Self> {
        Self::with_config_and_parent(
            McpManagerConfig {
                extensions_dir: data_dir.join(crate::extension::DIR_NAME),
                ..McpManagerConfig::default()
            },
            &default_cwd,
            None,
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    pub(crate) fn new_with_parent(
        data_dir: PathBuf,
        default_cwd: PathBuf,
        parent: CancellationToken,
    ) -> Arc<Self> {
        Self::with_config_and_parent(
            McpManagerConfig {
                extensions_dir: data_dir.join(crate::extension::DIR_NAME),
                ..McpManagerConfig::default()
            },
            &default_cwd,
            Some(parent),
        )
    }

    #[cfg(test)]
    #[allow(clippy::needless_pass_by_value)]
    pub(crate) fn with_config(manager_config: McpManagerConfig, default_cwd: PathBuf) -> Arc<Self> {
        Self::with_config_and_parent(manager_config, &default_cwd, None)
    }

    fn with_config_and_parent(
        manager_config: McpManagerConfig,
        default_cwd: &std::path::Path,
        parent: Option<CancellationToken>,
    ) -> Arc<Self> {
        let default_cwd = resolve_pool_cwd(default_cwd);
        let shutdown_token = parent.map_or_else(CancellationToken::new, |p| p.child_token());
        let initial = read_extensions_config(&manager_config.extensions_dir);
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
                shutdown_token,
                started: AtomicBool::new(false),
                shutdown_started: AtomicBool::new(false),
                shutdown_done,
                config: RwLock::new(initial),
                pool: StdMutex::new(BTreeMap::new()),
                key_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
                epochs: StdMutex::new(HashMap::new()),
                all_conns: StdMutex::new(HashMap::new()),
                runtimes: StdMutex::new(runtimes),
                reload_lock: tokio::sync::Mutex::new(()),
                ext_change_lock_wait_ms: AtomicU64::new(
                    EXT_CHANGE_MCP_RELOAD_LOCK_WAIT.as_millis() as u64,
                ),
                #[cfg(test)]
                initial_batch_done: AtomicBool::new(false),
                changes: Arc::new(CatalogChangeBus::new()),
                background_handles: Arc::new(StdMutex::new(Vec::new())),
            }
        })
    }

    fn shutdown_ct(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// 非阻塞触发停机取消（供 `Kernel::close_tokens` 同步路径调用）。
    pub fn initiate_shutdown(&self) {
        self.shutdown_ct().cancel();
    }

    pub fn start(self: &Arc<Self>) {
        if self.shutdown_ct().is_cancelled() {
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

    fn has_deferred_exposure(&self) -> bool {
        let snapshot = self.config.read().unwrap_or_else(|e| e.into_inner());
        snapshot.enabled
            && snapshot.servers.values().any(|cfg| {
                is_active_cfg(snapshot.enabled, cfg) && cfg.exposure == ToolExposure::Deferred
            })
    }

    /// 命名空间简介只取插件静态配置（不取连接状态或 initialize instructions），
    /// 保证 system prompt 不随连接先后漂移。
    fn static_namespaces_impl(&self) -> Vec<ToolNamespace> {
        let snapshot = self.config.read().unwrap_or_else(|e| e.into_inner());
        if !snapshot.enabled {
            return Vec::new();
        }
        let mut by_name = BTreeMap::new();
        for cfg in snapshot.servers.values() {
            if !is_active_cfg(snapshot.enabled, cfg) || cfg.exposure != ToolExposure::Deferred {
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

    pub(crate) fn level_for_server(&self, server: &str) -> Option<Level> {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .servers
            .get(server)
            .map(|cfg| cfg.level)
    }

    pub(crate) fn has_catalog_tool(&self, server: &str, yomi_name: &str) -> bool {
        // 先从 runtimes 取出 Arc 并释放 runtimes 锁，再锁 rt.state，不嵌套持锁。
        self.existing_runtime(server).is_some_and(|rt| {
            rt.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tools
                .contains_key(yomi_name)
        })
    }

    pub(crate) fn exposure_for_server(&self, server: &str) -> Option<ToolExposure> {
        let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
        let cfg = snap.servers.get(server)?;
        if !is_active_cfg(snap.enabled, cfg) {
            return Some(ToolExposure::Hidden);
        }
        Some(cfg.exposure)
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
                let secrets = cfg.secrets();
                let active = is_active_cfg(global_enabled, cfg);
                let runtime_snapshot = runtimes.get(&cfg.name).map(|rt| {
                    let st = rt.state.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        st.tools.len(),
                        st.skipped_tools,
                        st.last_error.clone(),
                        st.connecting_count > 0,
                        st.namespace_desc.clone(),
                    )
                });
                let (tool_count, skipped_count, last_error, connecting, ns_desc) = runtime_snapshot
                    .unwrap_or_else(|| (0, 0, None, false, namespace_desc_for(cfg, None)));
                let has_live = active
                    && pool_snapshot
                        .iter()
                        .any(|(k, c)| k.server() == cfg.name && c.is_alive());

                let cfg_error = cfg
                    .config_error
                    .as_ref()
                    .map(|e| redact_secrets(e, &secrets));
                let last_error = last_error.map(|e| redact_secrets(&e, &secrets));

                let (state, error) = if !global_enabled || cfg.disabled {
                    (McpServerState::Disabled, cfg_error.or(last_error))
                } else if let Some(err) = cfg_error {
                    (McpServerState::Error, Some(err))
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
            path: self.manager_config.extensions_dir.display().to_string(),
            servers: self.server_summaries(),
            config_error,
        }
    }

    pub async fn ensure_server_ready(
        &self,
        server: &str,
        cwd: Option<&Path>,
    ) -> Result<(), String> {
        let cfg = self.active_connectable_config(server)?;
        let dir = cwd.unwrap_or(&self.default_cwd);
        self.get_connection(&cfg, dir, None).await.map(|_| ())
    }

    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        args: serde_json::Value,
        working_dir: &Path,
        cancel_token: Option<CancellationToken>,
    ) -> Result<ToolOutput, String> {
        if self.shutdown_ct().is_cancelled() {
            return Err("MCP manager is shut down".to_string());
        }
        if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Ok(ToolOutput::error("Tool execution cancelled"));
        }

        let cancel_wait = || {
            let token = cancel_token.clone();
            async move {
                match token {
                    Some(t) => t.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            }
        };

        // 仅 BeforeSend（未交给 transport）允许重连一次；AfterSend / Cancelled 绝不重试。
        for attempt in 0..2 {
            if self.shutdown_ct().is_cancelled() {
                return Err("MCP manager is shut down".to_string());
            }
            if cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                return Ok(ToolOutput::error("Tool execution cancelled"));
            }
            let cfg = match self.active_connectable_config(server_name) {
                Ok(c) => c,
                Err(err) => return Err(self.redact_for_server(server_name, &err)),
            };
            if cfg.exposure == ToolExposure::Hidden {
                let msg = format!(
                    "MCP server '{server_name}' tool '{tool_name}' is hidden and cannot be executed"
                );
                return Err(self.redact_for_server(server_name, &msg));
            }

            let connect_fut = self.get_connection(&cfg, working_dir, None);
            tokio::pin!(connect_fut);
            let shutdown_ct = self.shutdown_ct();
            let conn = tokio::select! {
                biased;
                () = cancel_wait() => return Ok(ToolOutput::error("Tool execution cancelled")),
                () = shutdown_ct.cancelled() => {
                    return Err("MCP manager is shut down".to_string());
                }
                res = &mut connect_fut => match res {
                    Ok(c) => c,
                    Err(err) => return Err(self.redact_for_server(server_name, &err)),
                },
            };

            if tool_known_withdrawn(&conn, tool_name) {
                return Err(format!(
                    "MCP tool '{tool_name}' on server '{server_name}' is no longer available"
                ));
            }
            if !conn.is_alive() && attempt == 0 {
                continue;
            }

            let call_timeout = Duration::from_secs(conn.cfg_snapshot.call_timeout_secs.max(1));
            let total_timeout = Duration::from_secs(conn.cfg_snapshot.total_timeout_secs.max(1));
            match conn
                .call_tool(
                    tool_name,
                    args.clone(),
                    call_timeout,
                    total_timeout,
                    cancel_token.clone(),
                )
                .await
            {
                Ok(out) => return Ok(out),
                Err(e) => {
                    if e.is_cancelled() || cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                        return Ok(ToolOutput::error("Tool execution cancelled"));
                    }
                    if e.is_before_send() && attempt == 0 {
                        conn.initiate_close();
                        continue;
                    }
                    return Err(self.redact_for_server(server_name, e.message()));
                }
            }
        }
        Err(format!(
            "MCP tool '{tool_name}' on server '{server_name}' is unavailable"
        ))
    }

    pub async fn test_server(&self, name: &str) -> Result<McpServerTestReport, String> {
        let cfg = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            snap.servers.get(name).cloned()
        }
        .ok_or_else(|| format!("MCP server '{name}' is not configured"))?;

        let secrets = cfg.secrets();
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
            report.error = Some(redact_secrets(err, &secrets));
            return Ok(report);
        }

        // 显式诊断允许探测 disabled（含包级 enabled=false 折叠）的 server，但仍拒绝 config_error。
        let stderr_tail = StderrTail::new(secrets.clone());
        let startup_timeout =
            Duration::from_secs(cfg.startup_timeout_secs.clamp(1, TEST_STARTUP_MAX_SECS));
        let close_timeout = self.close_timeout();
        let open_budget = startup_timeout + Duration::from_secs(TEST_OPEN_MARGIN_SECS);
        let start = Instant::now();
        let open_fut = open_connection(OpenConnectionArgs {
            cfg: cfg.clone(),
            cwd: cfg.startup_cwd(&self.default_cwd),
            startup_timeout,
            close_timeout,
            manager_shutdown: self.shutdown_ct(),
            changes: self.changes.clone(),
            stderr_tail: stderr_tail.clone(),
        });
        let opened = tokio::time::timeout(open_budget, open_fut)
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "MCP test connection timed out after {}s",
                    open_budget.as_secs()
                ))
            });

        let conn = match opened {
            Ok(c) => {
                self.register_conn(&c);
                c
            }
            Err(err) => {
                report.error = Some(redact_secrets(&err, &secrets));
                report.stderr_tail = stderr_tail.text();
                report.latency_ms = start.elapsed().as_millis() as u64;
                return Ok(report);
            }
        };

        report.server_info = conn.info.server_info.clone();
        report.protocol_version = Some(conn.info.protocol_version.clone());
        let page_timeout = Duration::from_secs(cfg.call_timeout_secs.clamp(1, 30));
        let list_deadline =
            tokio::time::Instant::now() + Duration::from_secs(LIST_FETCH_DEADLINE_SECS);
        let listed = conn.fetch_tools_raw(page_timeout, list_deadline).await;

        let ns_desc = namespace_desc_for(&cfg, conn.info.instructions.as_deref());
        match listed {
            Ok(mut raw_tools) => {
                raw_tools.sort_by(|a, b| a.name.cmp(&b.name));
                let mut tools = Vec::new();
                let mut seen_names = BTreeSet::new();
                for raw in &raw_tools {
                    let raw_name = raw.name.to_string();
                    let tool = McpTool::from_rmcp(self.self_weak.clone(), &cfg, raw, &ns_desc);
                    if !tool.is_declarable_schema() {
                        report.skipped_tools.push(raw_name);
                        continue;
                    }
                    let yomi_name = tool.name().to_string();
                    if !seen_names.insert(yomi_name.clone()) {
                        continue;
                    }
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
        let _ = conn.close_and_wait(close_timeout).await;
        report.latency_ms = start.elapsed().as_millis() as u64;
        report.stderr_tail = stderr_tail.text();
        Ok(report)
    }

    async fn lock_reload_inner(
        &self,
        wait: Duration,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        tokio::time::timeout(wait, self.reload_lock.lock())
            .await
            .map_err(|_| "MCP reload lock wait timed out".to_string())
    }

    pub(crate) async fn begin_reload(&self) -> Result<McpReloadGuard<'_>, String> {
        let guard = self.lock_reload_inner(MCP_RELOAD_LOCK_WAIT).await?;
        Ok(McpReloadGuard { mgr: self, guard })
    }

    fn read_disk_config(&self) -> ConfigSnapshot {
        read_extensions_config(&self.manager_config.extensions_dir)
    }

    fn current_config_snapshot(&self) -> ConfigSnapshot {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(in crate::mcp) async fn apply_loaded_config(
        &self,
        new_snap: ConfigSnapshot,
    ) -> Result<(), String> {
        let guard = self.begin_reload().await?;
        guard.apply(new_snap).await;
        Ok(())
    }

    /// 调用方须已通过 `begin_reload` 持有 `reload_lock`（或由 `reload_with_lock_wait` 持锁调用）；
    /// 本函数内部绝不再获取 `reload_lock`。
    async fn apply_config_inner(&self, new_snap: ConfigSnapshot) {
        let old_snap = self.current_config_snapshot();

        // 先算纯 diff，再一次性换配置快照并释放写锁。
        let mut to_close_only = BTreeSet::new();
        let mut to_restart = BTreeSet::new();
        let mut to_connect = Vec::new();
        let mut unchanged_active = Vec::new();
        let mut removed_names = BTreeSet::new();

        let mut all_names: BTreeSet<&String> = old_snap.servers.keys().collect();
        all_names.extend(new_snap.servers.keys());
        for name in all_names {
            let old_cfg = old_snap.servers.get(name);
            let new_cfg = new_snap.servers.get(name);
            if new_cfg.is_none() {
                removed_names.insert(name.clone());
                to_close_only.insert(name.clone());
                continue;
            }
            let Some(nc) = new_cfg else { continue };
            let new_active = is_active_cfg(new_snap.enabled, nc);
            if !new_active {
                to_close_only.insert(name.clone());
                continue;
            }
            let old_active = old_cfg.is_some_and(|oc| is_active_cfg(old_snap.enabled, oc));
            let unchanged = old_active && old_cfg == new_cfg;
            if unchanged {
                unchanged_active.push(nc.clone());
            } else {
                to_restart.insert(name.clone());
                to_connect.push(nc.clone());
            }
        }

        {
            let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            *guard = new_snap;
        }

        for name in removed_names
            .iter()
            .chain(to_close_only.iter())
            .chain(to_restart.iter())
        {
            self.bump_server_epoch(name);
        }
        {
            let mut runtimes = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
            for name in &to_close_only {
                runtimes.remove(name);
            }
        }
        for cfg in &unchanged_active {
            self.runtime_for_config(cfg);
        }
        for cfg in &to_connect {
            self.runtime_for_config(cfg).reset();
        }

        let close_names: BTreeSet<String> = to_close_only.into_iter().chain(to_restart).collect();
        if !close_names.is_empty() {
            self.close_matching_conns(|k| close_names.contains(k.server()))
                .await;
        }

        if !to_connect.is_empty() {
            let concurrency = self.manager_config.connect_concurrency.max(1);
            let batch = futures::stream::iter(to_connect.into_iter().map(|cfg| async move {
                if let Err(err) = self.get_connection(&cfg, &self.default_cwd, None).await {
                    let clean = self.redact_for_server(&cfg.name, &err);
                    tracing::warn!(server = %cfg.name, error = %clean, "MCP reload connect failed");
                }
            }))
            .buffer_unordered(concurrency)
            .collect::<Vec<()>>();
            if tokio::time::timeout(MCP_PRECONNECT_BATCH_TIMEOUT, batch)
                .await
                .is_err()
            {
                tracing::warn!(
                    "MCP reload preconnect batch exceeded {}s budget; unready servers will connect lazily on demand",
                    MCP_PRECONNECT_BATCH_TIMEOUT.as_secs()
                );
            }
        }
    }

    pub async fn reload(&self) -> Result<McpListResult, String> {
        self.reload_with_lock_wait(MCP_RELOAD_LOCK_WAIT).await
    }

    /// install/remove 后的内部热更：比手动 `mcp reload` 更长的等锁预算，避开长预连/重连持锁窗口。
    pub async fn reload_after_extension_change(&self) -> Result<McpListResult, String> {
        let wait_ms = self
            .ext_change_lock_wait_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        self.reload_with_lock_wait(Duration::from_millis(wait_ms))
            .await
    }

    #[cfg(test)]
    pub(crate) fn ext_change_lock_wait(&self) -> Duration {
        Duration::from_millis(
            self.ext_change_lock_wait_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(crate) fn set_ext_change_lock_wait(&self, wait: Duration) {
        self.ext_change_lock_wait_ms.store(
            u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    async fn reload_with_lock_wait(&self, wait: Duration) -> Result<McpListResult, String> {
        // 先拿 reload_lock 再读盘与写 config_error：锁超时返回 Err，绝不改动内存快照。
        let guard = self.lock_reload_inner(wait).await?;
        let new_snap = self.read_disk_config();
        self.apply_config_inner(new_snap).await;
        drop(guard);
        Ok(self.list_result())
    }

    async fn reconnect_one(&self, name: &str) -> Result<(), String> {
        let (global_enabled, cfg) = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            (snap.enabled, snap.servers.get(name).cloned())
        };
        let Some(cfg) = cfg else {
            return Err(format!("MCP server '{name}' is not configured"));
        };

        self.bump_server_epoch(name);
        self.close_matching_conns(|k| k.server() == name).await;

        if !global_enabled || cfg.disabled {
            return Err(format!("MCP server '{name}' is disabled"));
        }
        if let Some(err) = &cfg.config_error {
            return Err(redact_secrets(err, &cfg.secrets()));
        }

        let runtime = self.runtime_for_config(&cfg);
        runtime.reset();
        self.get_connection(&cfg, &self.default_cwd, None)
            .await
            .map(|_| ())
            .map_err(|err| self.redact_for_server(name, &err))
    }

    pub async fn reconnect_server(&self, name: &str) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err("MCP server name must not be empty".to_string());
        }
        let _guard = self.lock_reload_inner(MCP_RELOAD_LOCK_WAIT).await?;
        tokio::time::timeout(RECONNECT_BATCH_TIMEOUT, self.reconnect_one(name))
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "MCP reconnect for '{name}' timed out after {}s",
                    RECONNECT_BATCH_TIMEOUT.as_secs()
                ))
            })
    }

    pub async fn reconnect_all(&self) -> Result<(), String> {
        let _guard = self.lock_reload_inner(MCP_RELOAD_LOCK_WAIT).await?;
        let names: Vec<String> = self
            .active_server_configs()
            .into_iter()
            .map(|c| c.name)
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        let concurrency = self.manager_config.connect_concurrency.max(1);
        let batch = futures::stream::iter(names.into_iter().map(|name| async move {
            if let Err(err) = self.reconnect_one(&name).await {
                tracing::warn!(server = %name, error = %err, "MCP reconnect failed");
            }
        }))
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>();
        if tokio::time::timeout(RECONNECT_BATCH_TIMEOUT, batch)
            .await
            .is_err()
        {
            tracing::warn!(
                "MCP reconnect --all batch exceeded {}s budget; remaining servers will connect lazily",
                RECONNECT_BATCH_TIMEOUT.as_secs()
            );
        }
        Ok(())
    }

    fn close_timeout(&self) -> Duration {
        self.manager_config.close_timeout.clamp(
            Duration::from_secs(MIN_CLOSE_TIMEOUT_SECS),
            Duration::from_secs(MAX_CLOSE_TIMEOUT_SECS),
        )
    }

    pub async fn shutdown(&self) {
        let close_timeout = self.close_timeout();
        let budget = close_timeout + Duration::from_secs(25);
        let deadline = tokio::time::Instant::now() + budget;

        if self.shutdown_started.swap(true, Ordering::AcqRel) {
            let mut rx = self.shutdown_done.subscribe();
            if !*rx.borrow() {
                let _ = tokio::time::timeout_at(deadline, async {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await;
            }
            return;
        }

        self.initiate_shutdown();

        // 收集全部已知连接（pool + test 临时连接 + pre-insert 连接），按 id 去重。
        let mut live_map: HashMap<u64, Arc<Connection>> = HashMap::new();
        {
            let mut all = self.all_conns.lock().unwrap_or_else(|e| e.into_inner());
            all.retain(|_, w| w.strong_count() > 0);
            for (id, w) in all.iter() {
                if let Some(c) = w.upgrade() {
                    live_map.insert(*id, c);
                }
            }
        }
        for conn in self.pool.lock().unwrap_or_else(|e| e.into_inner()).values() {
            live_map.insert(conn.id, Arc::clone(conn));
        }
        for conn in live_map.values() {
            conn.initiate_close();
        }

        let conns: Vec<Arc<Connection>> = live_map.into_values().collect();
        let close_pass =
            futures::future::join_all(conns.iter().map(|c| c.close_and_wait(close_timeout)));
        let _ = tokio::time::timeout_at(deadline, close_pass).await;

        // 先取 AbortHandle 再 join_all：超时 drop JoinHandle 不会 detach 遗漏，随后统一 abort 兜底。
        let handles: Vec<JoinHandle<()>> = self
            .background_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let abort_handles: Vec<tokio::task::AbortHandle> =
            handles.iter().map(JoinHandle::abort_handle).collect();
        let _ = tokio::time::timeout_at(deadline, futures::future::join_all(handles)).await;
        for ah in &abort_handles {
            ah.abort();
        }
        // 关停期间事件循环可能又推入了新任务，二次清扫并立即 abort。
        let late_handles: Vec<JoinHandle<()>> = self
            .background_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for h in late_handles {
            h.abort();
        }

        self.pool.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.all_conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        #[cfg(test)]
        self.initial_batch_done.store(true, Ordering::Release);
        self.shutdown_done.send_replace(true);
    }

    fn spawn_bg(&self, handle: JoinHandle<()>) {
        let mut handles = self
            .background_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 只清理已结束任务的 JoinHandle，运行中的句柄保留给 shutdown join/abort。
        handles.retain(|h| !h.is_finished());
        handles.push(handle);
    }

    fn spawn_initial_task(&self) {
        let weak = self.self_weak.clone();
        let token = self.shutdown_ct();
        let delays = self.manager_config.auto_retry_delays.clone();
        let concurrency = self.manager_config.connect_concurrency.max(1);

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
            #[cfg(test)]
            if let Some(mgr) = weak.upgrade() {
                mgr.initial_batch_done.store(true, Ordering::Release);
            }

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
                        let ready = mgr.ensure_server_ready(&name, None);
                        tokio::pin!(ready);
                        let res = tokio::select! {
                            biased;
                            () = token.cancelled() => break,
                            r = &mut ready => r,
                        };
                        if let Err(err) = res {
                            tracing::warn!(server = %name, error = %err, "MCP startup retry failed");
                        } else {
                            break;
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
        let token = self.shutdown_ct();
        let debounce = self.manager_config.list_changed_debounce;
        let changes = Arc::clone(&self.changes);
        let concurrency = self.manager_config.connect_concurrency.max(1);

        let handle = tokio::spawn(async move {
            loop {
                // dirty 按键去重累积；notify_one 在锁外发 permit，未消费时保存在 Notify 里不丢唤醒。
                tokio::select! {
                    biased;
                    () = token.cancelled() => break,
                    () = changes.wake.notified() => {}
                }
                tokio::select! {
                    biased;
                    () = token.cancelled() => break,
                    () = tokio::time::sleep(debounce) => {}
                }
                let batch: Vec<(String, u64)> = changes
                    .dirty
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain()
                    .collect();
                if batch.is_empty() {
                    continue;
                }
                // 整批在事件任务内 await 完成后再回循环顶：每 key 最多一个在途刷新加 dirty 中一项，零任务堆积。
                let refresh = futures::stream::iter(batch.into_iter().map(|(server, conn_id)| {
                    let weak = weak.clone();
                    async move {
                        if let Some(mgr) = weak.upgrade() {
                            mgr.refresh_one_connection_tools(&server, conn_id).await;
                        }
                    }
                }))
                .buffer_unordered(concurrency)
                .collect::<Vec<()>>();
                tokio::select! {
                    biased;
                    () = token.cancelled() => break,
                    _ = refresh => {}
                }
            }
        });
        self.spawn_bg(handle);
    }

    fn spawn_reaper_task(&self) {
        let weak = self.self_weak.clone();
        let token = self.shutdown_ct();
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
            let keys: Vec<PoolKey> = pool.keys().cloned().collect();
            for key in keys {
                let active = configs
                    .get(key.server())
                    .is_some_and(|cfg| is_active_cfg(global_enabled, cfg));
                let Some(conn) = pool.get(&key) else { continue };
                let should_close = if !key.is_stdio() {
                    // HTTP 不按 idle_timeout 回收，仅兜底清理已停用/删除 server 的连接。
                    !active
                } else if !active {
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
        for c in &removed {
            c.initiate_close();
        }
        let close_timeout = self.close_timeout();
        futures::future::join_all(removed.iter().map(|c| c.close_and_wait(close_timeout))).await;
    }

    async fn refresh_one_connection_tools(&self, server: &str, conn_id: u64) {
        let Ok(cfg) = self.active_connectable_config(server) else {
            return;
        };
        let target = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, c)| {
                k.server() == server && c.id == conn_id && c.is_alive() && c.matches_config(&cfg)
            })
            .map(|(_, c)| Arc::clone(c));
        let Some(conn) = target else {
            return;
        };

        let page_timeout = Duration::from_secs(cfg.call_timeout_secs.clamp(1, 30));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(LIST_FETCH_DEADLINE_SECS);
        match conn.fetch_tools_raw(page_timeout, deadline).await {
            Ok(_) => {
                self.rebuild_catalog_for_server(&cfg, Some(&conn));
            }
            Err(err) => {
                let clean = redact_secrets(&err, &cfg.secrets());
                tracing::warn!(server = %server, error = %clean, "MCP list_changed refresh failed");
                if let Ok(current) = self.active_connectable_config(server) {
                    if current == cfg {
                        if let Some(rt) = self.existing_runtime(server) {
                            rt.state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .last_error = Some(clean);
                        }
                    }
                }
            }
        }
    }

    async fn get_connection(
        &self,
        cfg: &McpServerConfig,
        working_dir: &Path,
        startup_timeout: Option<Duration>,
    ) -> Result<Arc<Connection>, String> {
        let name = cfg.name.clone();
        // 最多重试 3 次，覆盖排锁期间 cwd / 配置变更导致的 PoolKey 或 epoch 变化。
        for _attempt in 0..3 {
            if self.shutdown_ct().is_cancelled() {
                return Err("MCP manager is shut down".to_string());
            }
            let pre_cfg = self.active_connectable_config(&name)?;
            let initial_key = Self::pool_key_for(&pre_cfg, working_dir);
            let key_lock = self.key_locks[stripe_for(&initial_key)].lock().await;

            if self.shutdown_ct().is_cancelled() {
                return Err("MCP manager is shut down".to_string());
            }
            // 锁内重读最新配置与 epoch，使排在锁后的旧调用直接收敛到新配置。
            let cur_cfg = self.active_connectable_config(&name)?;
            let cur_epoch = self.server_epoch(&name);
            let key = Self::pool_key_for(&cur_cfg, working_dir);
            if key != initial_key {
                drop(key_lock);
                continue;
            }

            let existing = self
                .pool
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned();
            if let Some(existing) = existing {
                if existing.is_alive() && existing.matches_config(&cur_cfg) {
                    return Ok(existing);
                }
                {
                    let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                    if pool.get(&key).is_some_and(|c| Arc::ptr_eq(c, &existing)) {
                        pool.remove(&key);
                    }
                }
                let close_timeout = self.close_timeout();
                existing.close_and_wait(close_timeout).await;
            }

            let runtime = self.runtime_for_config(&cur_cfg);
            let connecting_guard = ConnectingGuard::new(Arc::clone(&runtime));

            let connect_cwd = match &key {
                PoolKey::Stdio { cwd, .. } => cwd.clone(),
                PoolKey::Http { .. } => self.default_cwd.clone(),
            };
            let startup_timeout = startup_timeout
                .unwrap_or_else(|| Duration::from_secs(cur_cfg.startup_timeout_secs.clamp(1, 120)));
            let deadline = tokio::time::Instant::now() + startup_timeout;
            let opened = open_connection(OpenConnectionArgs {
                cfg: cur_cfg.clone(),
                cwd: connect_cwd,
                startup_timeout,
                close_timeout: self.close_timeout(),
                manager_shutdown: self.shutdown_ct(),
                changes: self.changes.clone(),
                stderr_tail: StderrTail::new(cur_cfg.secrets()),
            })
            .await;
            let conn = match opened {
                Ok(c) => c,
                Err(err) => {
                    let err = redact_secrets(&err, &cur_cfg.secrets());
                    runtime
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_error = Some(err.clone());
                    return Err(err);
                }
            };
            self.register_conn(&conn);
            let mut pending = PendingPoolConn(Some(Arc::clone(&conn)));

            let page_timeout = Duration::from_secs(cur_cfg.call_timeout_secs.clamp(1, 30));
            let listed = conn.fetch_tools_raw(page_timeout, deadline).await;

            // 插入 pool / 写目录前复查 epoch 与当前配置指纹，旧配置连接绝不入池。
            let still_current = self.server_epoch(&name) == cur_epoch
                && self
                    .active_connectable_config(&name)
                    .is_ok_and(|now_cfg| now_cfg == cur_cfg);
            if !still_current {
                pending.0 = None;
                conn.close_and_wait(self.close_timeout()).await;
                drop(connecting_guard);
                drop(key_lock);
                continue;
            }

            match listed {
                Ok(_) if conn.is_alive() => {
                    self.pool
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(key, Arc::clone(&conn));
                    pending.0 = None;
                    self.rebuild_catalog_for_server(&cur_cfg, Some(&conn));
                    runtime
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_error = None;
                    drop(connecting_guard);
                    return Ok(conn);
                }
                Ok(_) => {
                    let msg = format!("MCP server '{name}' connection closed during startup");
                    runtime
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_error = Some(msg.clone());
                    pending.0 = None;
                    conn.close_and_wait(self.close_timeout()).await;
                    return Err(msg);
                }
                Err(err) => {
                    let err = redact_secrets(&err, &cur_cfg.secrets());
                    runtime
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_error = Some(err.clone());
                    pending.0 = None;
                    conn.close_and_wait(self.close_timeout()).await;
                    return Err(err);
                }
            }
        }
        Err(format!(
            "MCP server '{name}' configuration changed during connect"
        ))
    }

    /// 汇总该 server 所有活跃池连接的 `listed_raw_tools`（含刚建连的 `extra_conn`），
    /// 生成跨 cwd 并集目录；无活跃连接时保留现有目录供懒重连。
    fn rebuild_catalog_for_server(
        &self,
        cfg: &McpServerConfig,
        extra_conn: Option<&Arc<Connection>>,
    ) {
        let Some(runtime) = self.existing_runtime(&cfg.name) else {
            return;
        };
        let _catalog_guard = runtime
            .catalog_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let mut conns: Vec<Arc<Connection>> = {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.iter()
                .filter(|(k, c)| k.server() == cfg.name && c.is_alive() && c.matches_config(cfg))
                .map(|(_, c)| Arc::clone(c))
                .collect()
        };
        if let Some(extra) = extra_conn {
            if extra.is_alive()
                && extra.matches_config(cfg)
                && !conns.iter().any(|c| c.id == extra.id)
            {
                conns.push(Arc::clone(extra));
            }
        }
        conns.sort_by_key(|c| c.id);
        if conns.is_empty() {
            return;
        }

        let fallback_ns = namespace_desc_for(cfg, None);
        let mut ns_desc = fallback_ns.clone();
        let mut raw_by_name: BTreeMap<String, rmcp::model::Tool> = BTreeMap::new();
        for conn in &conns {
            if let Some(listed) = conn.listed_raw_tools() {
                for raw in listed {
                    raw_by_name.entry(raw.name.to_string()).or_insert(raw);
                }
            }
            if ns_desc == fallback_ns {
                if let Some(instructions) = conn.info.instructions.as_deref() {
                    let candidate = namespace_desc_for(cfg, Some(instructions));
                    if candidate != fallback_ns {
                        ns_desc = candidate;
                    }
                }
            }
        }

        let mut tools: BTreeMap<String, Arc<McpTool>> = BTreeMap::new();
        let mut skipped = 0usize;
        for raw in raw_by_name.values() {
            let raw_name = raw.name.to_string();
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
            st.namespace_desc = ns_desc;
            st.skipped_tools = skipped;
        }
    }

    fn catalog_tools_impl(&self) -> Vec<Arc<dyn Tool>> {
        let active_names: Vec<String> = {
            let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
            if !snap.enabled {
                return Vec::new();
            }
            snap.servers
                .iter()
                .filter(|(_, cfg)| is_active_cfg(snap.enabled, cfg))
                .map(|(name, _)| name.clone())
                .collect()
        };
        let runtimes: Vec<(String, Arc<ServerRuntime>)> = {
            let map = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
            active_names
                .into_iter()
                .filter_map(|name| map.get(&name).map(|rt| (name, Arc::clone(rt))))
                .collect()
        };

        let mut candidates: Vec<(String, String, Arc<McpTool>)> = Vec::new();
        for (name, rt) in &runtimes {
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

    fn active_connectable_config(&self, server: &str) -> Result<McpServerConfig, String> {
        if self.shutdown_ct().is_cancelled() {
            return Err("MCP manager is shut down".to_string());
        }
        let snap = self.config.read().unwrap_or_else(|e| e.into_inner());
        let cfg = snap
            .servers
            .get(server)
            .ok_or_else(|| format!("MCP server '{server}' is not configured"))?;
        if !snap.enabled {
            return Err("MCP is disabled".to_string());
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
            .filter(|c| is_active_cfg(snap.enabled, c))
            .cloned()
            .collect()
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

    fn runtime_for_config(&self, cfg: &McpServerConfig) -> Arc<ServerRuntime> {
        let mut map = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(cfg.name.clone())
            .or_insert_with(|| Arc::new(ServerRuntime::new(namespace_desc_for(cfg, None))))
            .clone()
    }

    fn existing_runtime(&self, server: &str) -> Option<Arc<ServerRuntime>> {
        self.runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(server)
            .cloned()
    }

    fn server_epoch(&self, name: &str) -> u64 {
        self.epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .copied()
            .unwrap_or(0)
    }

    fn bump_server_epoch(&self, name: &str) {
        let mut map = self.epochs.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(name.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    fn register_conn(&self, conn: &Arc<Connection>) {
        let mut map = self.all_conns.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, w| w.strong_count() > 0);
        map.insert(conn.id, Arc::downgrade(conn));
    }

    fn redact_for_server(&self, server: &str, text: &str) -> String {
        let secrets: Vec<String> = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .servers
            .get(server)
            .map(McpServerConfig::secrets)
            .unwrap_or_default();
        redact_secrets(text, &secrets)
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
        if removed.is_empty() {
            return;
        }
        let close_timeout = self.close_timeout();
        // 并发关闭，整批上界约为单个 close_and_wait 预算而非 N 倍串行。
        futures::future::join_all(removed.iter().map(|c| c.close_and_wait(close_timeout))).await;
    }
}

fn tool_known_withdrawn(conn: &Connection, raw_tool_name: &str) -> bool {
    conn.listed_tool_names()
        .is_some_and(|names| !names.contains(raw_tool_name))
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

    fn has_deferred_tools(&self) -> bool {
        self.has_deferred_exposure()
    }

    fn static_namespaces(&self) -> Vec<ToolNamespace> {
        self.static_namespaces_impl()
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.shutdown_ct().cancel();
        let handles = self
            .background_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for h in handles.iter() {
            h.abort();
        }
        let pool = self.pool.get_mut().unwrap_or_else(|e| e.into_inner());
        for conn in pool.values() {
            conn.initiate_close();
        }
        let all = self.all_conns.get_mut().unwrap_or_else(|e| e.into_inner());
        for weak in all.values() {
            if let Some(conn) = weak.upgrade() {
                conn.initiate_close();
            }
        }
    }
}

#[cfg(test)]
#[path = "manager_test.rs"]
mod tests;
