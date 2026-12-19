use crate::args::GlobalArgs;
use anyhow::Result;
use clap::Subcommand;
use std::sync::Arc;
use std::time::Duration;

/// `yomi daemon reload`：重读 config.toml（及 `<data_dir>/mcp.toml`）并应用到运行中的 daemon（不整机重启）。
///
/// 值类字段（`agent` / `models` / `tasks` / `gc` / `channels` / `features` /
/// `auto_approve` …）reload 即生效；资源类字段（`data_dir` / `log_dir` /
/// `socket_auth_hash` / `[env]` / `skill_folders` / `skill_scan_depth` /
/// `max_checkpoints`）只能重启，命中就被拒并列名。`config.toml` 与 `mcp.toml`
/// 配置快照要么一起应用要么都不动；MCP 单台 server 连接失败记在该 server 的
/// 运行状态与 `error` 字段（`yomi mcp list` 可查），不影响配置快照生效。
pub async fn reload(_global: &GlobalArgs) -> Result<()> {
    let kernel = crate::daemon::connect_strict().await?;
    let result = kernel::client::KernelApi::reload(&kernel)
        .await
        .map_err(|e| older_daemon_hint("daemon reload", e))?;
    let names = |key: &str| -> Vec<String> {
        result
            .get(key)
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    if result.get("changed") == Some(&serde_json::Value::Bool(false)) {
        println!("Config unchanged; nothing to reload");
        return Ok(());
    }
    let applied = names("applied");
    let config_applied: Vec<&str> = applied
        .iter()
        .map(String::as_str)
        .filter(|s| *s != "mcp")
        .collect();
    if !config_applied.is_empty() {
        println!("Config reloaded");
        println!("applied: {}", config_applied.join(", "));
    }
    if applied.iter().any(|s| s == "mcp") {
        println!("MCP config reloaded (mcp.toml)");
    }
    if applied.is_empty() {
        println!("Config unchanged");
    }
    Ok(())
}

/// 比 CLI 老的 daemon 不认识 `Reload` / `ConfigStatus`：wire 回
/// `unsupported_method` 并把整个方法枚举打出来。这里翻译成一句话——
/// 枚举里那些方法名对用户没有信息量。
fn older_daemon_hint(action: &str, error: impl std::fmt::Display) -> anyhow::Error {
    let text = error.to_string();
    if text.contains("unsupported_method") {
        anyhow::anyhow!(
            "this daemon is older than the CLI and does not support `{action}`; \
             restart it (`yomi daemon restart`) to run the current build"
        )
    } else {
        anyhow::anyhow!(text)
    }
}

/// `yomi daemon config`：盘上与运行中的差异——哪些能热更、哪些要重启、
/// 盘上那份是否根本解析不了、上次 reload 为什么失败。
pub async fn config_diff(_global: &GlobalArgs) -> Result<()> {
    let kernel = crate::daemon::connect_strict().await?;
    let status = kernel::client::KernelApi::config_status(&kernel)
        .await
        .map_err(|e| older_daemon_hint("daemon config", e))?;
    println!("config file: {}", status.path);
    if status.drift {
        if !status.hot.is_empty() {
            println!("applies on `yomi daemon reload`: {}", status.hot.join(", "));
        }
        if !status.restart_only.is_empty() {
            println!(
                "requires `yomi daemon restart`: {}",
                status.restart_only.join(", ")
            );
        }
        if let Some(invalid) = &status.invalid {
            println!("unparsable: {invalid}");
        }
    } else {
        println!("in sync with the running config");
    }
    if let Some(error) = &status.last_error {
        println!("last reload failed: {error}");
    }
    Ok(())
}

#[derive(Subcommand)]
pub enum DaemonCommands {
    /// Start daemon server (internal)
    Start {
        #[arg(long)]
        auto_exit: bool,
    },
    /// Stop daemon gracefully
    Stop,
    /// Restart daemon
    Restart,
    /// Check daemon status
    Status,
    /// Re-read config.toml and apply it to the running daemon (no restart)
    Reload,
    /// Show how config.toml differs from what the daemon is running
    Config,
    /// Print the daemon singleton lock file path for the configured data dir
    LockPath,
    /// Compute the blake3 hash of a socket auth password
    AuthHash {
        /// Generate a random high-entropy token and hash it (recommended:
        /// brute-force resistance rests entirely on token entropy)
        #[arg(long, conflicts_with = "password")]
        generate: bool,
        /// Password to hash; omit to read from stdin (keeps it out of
        /// shell history)
        password: Option<String>,
    },
}

pub async fn run(cmd: DaemonCommands, global: &GlobalArgs) -> Result<()> {
    const IDLE_CHECK_INTERVAL: Duration = Duration::from_mins(1);
    const DAEMON_IDLE_TIMEOUT_SECS: u64 = 300;
    const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
    const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(50);

    match cmd {
        DaemonCommands::Start { auto_exit } => {
            // Guard: "已运行"只信 wire hello——socket 可连但答不出 hello
            // 的（残骸/卡死/别的进程）不挡启动；真被占用会在单例锁或
            // bind 处得到明确错误。
            //
            // 故意不看 pid 文件："pid 活着"在容器里不可靠（pod 重建后
            // 新 pid namespace 里同号进程一大把，PVC 上残留的 pid 文件
            // 会让我们把无关进程当成 daemon 拒启动）。unix 上 pid 文件
            // 已彻底移除（停机走锁探针）；Windows 上它只剩停机信号靶标
            // 一个职责，同样不再是活性判据。
            if crate::daemon::try_connect_hello().await.is_some() {
                tracing::info!("Daemon already running, refusing to start");
                println!("Daemon is already running");
                return Ok(());
            }

            if let Some(config_path) = &global.config {
                // Honor -c/--config; also persist it to the env so a
                // self-respawn after a restart request (which inherits env
                // but not CLI args) loads the same config file.
                std::env::set_var(kernel::config::env_names::CONFIG, config_path);
            }
            let (kernel, config, config_file) =
                kernel::init_kernel(global.config.as_ref(), true).await?;
            let config_file = config_file.or_else(|| Some(kernel::config::Config::write_path()));
            let _log_guard = kernel::utils::logging::init_logging(&config, "daemon", true)?;
            // daemon 子树（agent shell/hook/cron job）的 PATH 准备：
            // 与 GUI 同一逻辑，须在 logging 之后（取证行落盘）、
            // server 拉起之前。external daemon 场景下这是 agent
            // shell 能找到同目录同版 CLI 的唯一注入点。
            kernel::utils::path::prepend_exe_dir_to_path();
            if let Some(path) = &config_file {
                tracing::info!("Loaded config from {}", path.display());
            }

            let addr = crate::daemon::socket_addr();
            let extra_addr = kernel::transport::extra_socket_addr();

            // Socket auth applies to ws/wss listeners — primary OR extra;
            // unix listeners ignore it (filesystem permissions). A
            // malformed hash would start fine yet reject every client
            // (fail-closed verifier) with no diagnosable signal —
            // validate the format up front and fail fast instead.
            let is_ws = |a: &kernel::transport::SocketAddr| {
                matches!(
                    a,
                    kernel::transport::SocketAddr::Ws(_) | kernel::transport::SocketAddr::Wss(_)
                )
            };
            let any_ws = is_ws(&addr) || extra_addr.as_ref().is_some_and(is_ws);
            let auth = match (any_ws, config.socket_auth_hash.as_deref()) {
                (true, Some(hash)) => {
                    anyhow::ensure!(
                        kernel::transport::is_valid_hash_format(hash),
                        "invalid socket_auth_hash format (config field or YOMI_SOCKET_AUTH_HASH): \
                         expected `blake3:<64 hex chars>` (generate one with `yomi daemon auth-hash`)"
                    );
                    tracing::info!("Socket auth enabled for ws/wss transports");
                    Some(kernel::transport::auth_verifier(hash))
                }
                (true, None) => {
                    tracing::warn!("{}", kernel::transport::NO_SOCKET_AUTH_WARNING);
                    None
                }
                _ => None,
            };

            // Bind listeners FIRST so clients can connect while we initialize.
            let mut listeners = vec![kernel::transport::bind(&addr, auth.clone()).await?];
            tracing::info!("Daemon listening on {addr}");
            if let Some(extra) = &extra_addr {
                match kernel::transport::bind(extra, auth).await {
                    Ok(listener) => {
                        listeners.push(listener);
                        tracing::info!("Daemon listening on {extra} (extra)");
                    }
                    Err(error) => {
                        // extra 绑定失败即退出：清掉主 socket 文件，
                        // 不留半成品（下次启动虽能自愈，但 status 探测
                        // 会把它当成活 socket）。
                        if let kernel::transport::SocketAddr::Unix(path) = &addr {
                            let _ = tokio::fs::remove_file(path).await;
                        }
                        return Err(error.into());
                    }
                }
            }

            // Windows 停机路径仍靠 pid 文件定位进程（锁是 no-op）；
            // unix 一律走锁探针（见 cli::daemon），不再写 pid 文件。
            #[cfg(not(unix))]
            {
                let pid_file = crate::daemon::pid_file_path();
                if let Some(parent) = pid_file.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::write(&pid_file, std::process::id().to_string()).await?;
            }

            let (restart_tx, mut restart_rx) = tokio::sync::mpsc::channel(1);
            let restart_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server =
                kernel::server::KernelServer::with_lifecycle(Arc::clone(&kernel), Some(restart_tx));
            server.start(&config).await;
            let shutdown = tokio_util::sync::CancellationToken::new();
            let restart_shutdown = shutdown.clone();
            let restart_requested_task = Arc::clone(&restart_requested);
            tokio::spawn(async move {
                if restart_rx.recv().await.is_some() {
                    restart_requested_task.store(true, std::sync::atomic::Ordering::Release);
                    restart_shutdown.cancel();
                }
            });

            let _signal_handle = kernel::utils::signal::spawn_signal_listener(shutdown.clone());

            if auto_exit {
                let server_for_exit = server.clone();
                let coord_for_exit = Arc::clone(&kernel);
                let shutdown_clone = shutdown.clone();
                tokio::spawn(async move {
                    tracing::info!(
                        "Daemon starting with {} active agent(s), idle check {}s",
                        coord_for_exit.live_session_count(),
                        DAEMON_IDLE_TIMEOUT_SECS
                    );
                    let mut interval = tokio::time::interval(IDLE_CHECK_INTERVAL);
                    interval.tick().await;
                    loop {
                        tokio::select! {
                            biased;
                            () = shutdown_clone.cancelled() => {
                                tracing::info!("Idle checker shutting down");
                                break;
                            }
                            _ = interval.tick() => {
                                let clients = server_for_exit.connection_count();
                                if clients == 0
                                    && coord_for_exit.live_session_count() == 0
                                {
                                    tracing::info!(
                                        "Auto-exiting daemon with no clients or sessions"
                                    );
                                    shutdown_clone.cancel();
                                    break;
                                }
                            }
                        }
                    }
                });
            }

            let serve_result = server.serve(listeners, shutdown).await;
            let start = tokio::time::Instant::now();
            while server.connection_count() > 0 && start.elapsed() < SHUTDOWN_WAIT_TIMEOUT {
                tokio::time::sleep(SHUTDOWN_POLL_INTERVAL).await;
            }

            // Windows 停机路径仍靠 pid 文件定位进程，退出时必须清掉，
            // 否则下次 stop 会对回收后的无关 pid 发 taskkill（正是本
            // 改动在 unix 上消灭的误杀，别在 Windows 重新引入）。
            #[cfg(not(unix))]
            let _ = tokio::fs::remove_file(crate::daemon::pid_file_path()).await;
            // Remove socket files so external lifecycle tools
            // (graceful_shutdown, spawn_daemon, etc.) know we've exited.
            for a in std::iter::once(&addr).chain(extra_addr.iter()) {
                if let kernel::transport::SocketAddr::Unix(path) = a {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }

            tracing::info!(pid = std::process::id(), "Daemon shutting down gracefully");
            serve_result?;

            if restart_requested.load(std::sync::atomic::Ordering::Acquire) {
                tracing::info!("Restart requested through KernelApi; spawning replacement daemon");
                crate::daemon::spawn_daemon_with_auto_exit(auto_exit).await?;
            }
        }
        DaemonCommands::Stop => {
            tracing::info!("Stop command received");
            crate::daemon::graceful_shutdown().await?;
            println!("Daemon stopped");
        }
        DaemonCommands::Restart => {
            tracing::info!("Restart command received");
            crate::daemon::restart_daemon().await?;
            println!("Daemon restarted");
        }
        DaemonCommands::Reload => return reload(global).await,
        DaemonCommands::Config => return config_diff(global).await,
        DaemonCommands::Status => {
            let status = crate::daemon::daemon_status().await?;
            println!("{status}");
        }
        DaemonCommands::LockPath => {
            let config = crate::utils::load_config(global.config.as_ref())?;
            println!(
                "{}",
                kernel::daemon_lock::lock_file_path(&config.data_dir).display()
            );
        }
        DaemonCommands::AuthHash { generate, password } => {
            if generate {
                let token = kernel::transport::generate_token();
                let hash = kernel::transport::hash_password(&token);
                println!("Token:   {token}");
                println!("Hash:    {hash}");
                println!();
                println!("# config.toml (recommended):");
                println!("socket_auth_hash = \"{hash}\"");
                println!("# or env override: export YOMI_SOCKET_AUTH_HASH=\"{hash}\"");
                println!("Clients:         export YOMI_SOCKET_AUTH='{token}'");
                return Ok(());
            }
            let password = match password {
                Some(p) => p,
                None => {
                    use std::io::Read;
                    let mut buf = String::new();
                    std::io::stdin().read_to_string(&mut buf)?;
                    buf.trim_end_matches(['\r', '\n']).to_string()
                }
            };
            anyhow::ensure!(!password.is_empty(), "password must not be empty");
            if password.len() < 16 {
                eprintln!(
                    "warning: password is short ({} chars); brute-force resistance rests \
                     entirely on entropy — consider --generate for a random token",
                    password.len()
                );
            }
            let hash = kernel::transport::hash_password(&password);
            println!("{hash}");
            println!();
            println!("# config.toml (recommended):");
            println!("socket_auth_hash = \"{hash}\"");
            println!("# or env override: export YOMI_SOCKET_AUTH_HASH=\"{hash}\"");
            println!("Clients:         export YOMI_SOCKET_AUTH=<password>");
        }
    }
    Ok(())
}
