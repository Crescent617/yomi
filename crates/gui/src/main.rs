#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]
mod commands;
mod daemon;
mod error;
mod pet;
mod pet_pack;
#[cfg(test)]
mod pet_pack_test;
mod pet_runtime;
#[cfg(test)]
mod pet_test;
mod state;
mod update;
mod window;

use state::AppState;
use tauri::Emitter;
use tauri::Manager;

/// Custom macOS menu bar: identical to Tauri's default menu, except the
/// Edit submenu drops the predefined Undo/Redo items. Their key equivalents
/// (Cmd+Z / Cmd+Shift+Z) are consumed by the OS menu system before reaching
/// the webview, which silently breaks `CodeMirror`'s own undo history while
/// native `WebKit` undo does not apply to `CodeMirror`'s contenteditable. With
/// no matching menu item, the key events fall through to the page; native
/// textareas still get `WebKit`'s built-in undo via the same path.
#[cfg(target_os = "macos")]
fn app_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{AboutMetadata, Menu, PredefinedMenuItem, Submenu, WINDOW_SUBMENU_ID};

    let pkg_info = app.package_info();
    let config = app.config();
    // Mirror the metadata Tauri's `Menu::default` builds so the About
    // panel keeps name/version/copyright.
    let about_metadata = AboutMetadata {
        name: Some(pkg_info.name.clone()),
        version: Some(pkg_info.version.to_string()),
        copyright: config.bundle.copyright.clone(),
        authors: config.bundle.publisher.clone().map(|p| vec![p]),
        ..Default::default()
    };

    let app_menu = Submenu::with_items(
        app,
        pkg_info.name.clone(),
        true,
        &[
            &PredefinedMenuItem::about(app, None, Some(about_metadata))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::services(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, None)?,
            &PredefinedMenuItem::hide_others(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::quit(app, None)?,
        ],
    )?;
    let file_menu = Submenu::with_items(
        app,
        "File",
        true,
        &[&PredefinedMenuItem::close_window(app, None)?],
    )?;
    let edit_menu = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;
    let view_menu = Submenu::with_items(
        app,
        "View",
        true,
        &[&PredefinedMenuItem::fullscreen(app, None)?],
    )?;
    let window_menu = Submenu::with_id_and_items(
        app,
        WINDOW_SUBMENU_ID,
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(app, None)?,
            &PredefinedMenuItem::maximize(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::close_window(app, None)?,
        ],
    )?;
    Menu::with_items(
        app,
        &[&app_menu, &file_menu, &edit_menu, &view_menu, &window_menu],
    )
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Install rustls crypto provider before any TLS operations.
    // Required by rustls 0.23+ when multiple crypto providers (ring and
    // aws-lc-rs via reqwest) are available in the dependency tree. Must
    // happen before the setup hook, which may connect over WSS when
    // YOMI_SOCKET points to a wss:// endpoint.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            commands::companion::toggle(&app).await;
                        });
                    }
                })
                .build(),
        );

    #[cfg(target_os = "macos")]
    let builder = builder.menu(app_menu);

    let builder = builder
        .setup(|app| {
            let (kernel, data_dir) = tauri::async_runtime::block_on(daemon::get_kernel())
                .map_err(|e| format!("failed to get kernel: {e}"))?;
            let mut restart_rx = daemon::take_restart_receiver()
                .ok_or_else(|| "daemon restart receiver was already taken".to_string())?;
            let gui_log_dir = commands::debug::configured_log_dir();
            let state = AppState::new(kernel.clone(), data_dir, gui_log_dir);
            app.manage(state.clone());

            // Snapshot the current kernel for each subscription attempt so
            // retries follow local/remote swaps.
            let notif_kernel = state.clone();

            let pet_app_handle = app.handle().clone();
            let pet_state = state.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) =
                    pet_runtime::start_pet_runtime(&pet_state, &pet_app_handle).await
                {
                    tracing::warn!("Failed to start desktop pet runtime: {error}");
                }
            });

            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // Resubscribe loop: when the kernel is swapped (remote mode
                // switch), the old notification channel closes and we
                // re-subscribe onto the new kernel.
                loop {
                    let mut rx = match notif_kernel
                        .kernel_snapshot()
                        .subscribe_notifications()
                        .await
                    {
                        Ok(rx) => rx,
                        Err(e) => {
                            tracing::warn!("Failed to subscribe to notifications: {e}");
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            continue;
                        }
                    };
                    while let Some(noti) = rx.recv().await {
                        let payload = serde_json::to_value(&noti).unwrap_or_default();
                        let _ = app_handle.emit("kernel:noti", payload);
                    }
                    tracing::debug!("Kernel notification channel closed; resubscribing");
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            });

            let restart_app_handle = app.handle().clone();
            let restart_state = state.clone();
            tauri::async_runtime::spawn(async move {
                while restart_rx.recv().await.is_some() {
                    match daemon::restart_daemon().await {
                        Ok(config) => {
                            if let Ok(mut data_dir) = restart_state.data_dir.write() {
                                *data_dir = config.data_dir;
                            }
                            let _ = restart_app_handle.emit("kernel:restarted", ());
                        }
                        Err(error) => {
                            tracing::error!(%error, "failed to restart GUI-managed daemon");
                        }
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::project::list_projects,
            commands::project::create_project,
            commands::project::get_project,
            commands::project::update_project,
            commands::project::delete_project,
            commands::fs::fs_list_dir,
            commands::fs::fs_stat,
            commands::fs::fs_read_file,
            commands::fs::fs_write_file,
            commands::fs::fs_create_dir,
            commands::session::list_sessions,
            commands::session::list_running_sessions,
            commands::session::list_subagents,
            commands::session::create_session,
            commands::session::restore_session,
            commands::session::fork_session,
            commands::session::delete_session,
            commands::session::shutdown_session,
            commands::session::clear_session,
            commands::session::pin_session,
            commands::session::unpin_session,
            commands::session::set_pinned_session_emoji,
            commands::session::list_pinned_sessions,
            commands::chat::send_message,
            commands::chat::send_message_blocks,
            commands::chat::mailbox_snapshot,
            commands::chat::remove_mailbox_item,
            commands::chat::steer_mailbox_item,
            commands::chat::subscribe,
            commands::chat::unsubscribe,
            commands::chat::get_messages,
            commands::chat::get_session,
            commands::chat::get_session_rules,
            commands::chat::cancel_session,
            commands::chat::respond_permission,
            commands::chat::respond_ask_user,
            commands::chat::compact_session,
            commands::chat::get_todos,
            commands::chat::set_permission_level,
            commands::chat::rename_session,
            commands::chat::continue_session,
            commands::chat::send_steer,
            commands::chat::btw,
            commands::chat::channel_connect_begin,
            commands::chat::channel_connect_poll,
            commands::chat::channel_connect_cancel,
            commands::pet::get_pet_state,
            commands::pet::set_pet_enabled,
            commands::keep_awake::get_keep_awake,
            commands::keep_awake::set_keep_awake,
            commands::pet::list_pet_packs,
            commands::pet::select_pet_pack,
            commands::pet::get_selected_pet_pack,
            commands::pet::read_selected_pet_spritesheet,
            commands::pet::get_pet_scale,
            commands::pet::set_pet_scale,
            commands::companion::get_companion_state,
            commands::companion::set_companion_enabled,
            commands::companion::set_companion_pinned_session,
            commands::companion::set_companion_open,
            commands::companion::set_companion_hotkey,
            commands::companion::set_companion_panel_height,
            commands::companion::open_session_in_main,
            commands::automation::list_cron_jobs,
            commands::automation::create_cron_job,
            commands::automation::update_cron_job,
            commands::automation::delete_cron_job,
            commands::automation::trigger_cron_job,
            commands::checkpoint::get_checkpoints,
            commands::checkpoint::rewind,
            commands::favorite::add_favorite,
            commands::favorite::remove_favorite,
            commands::favorite::remove_favorite_by_message,
            commands::favorite::list_favorites,
            commands::favorite::update_favorite_note,
            commands::skill::list_session_skills,
            commands::system::reload_config,
            commands::system::config_status,
            commands::task::list_tasks,
            commands::task::task_counts,
            commands::task::task_detail,
            commands::task::create_task,
            commands::task::update_task,
            commands::task::comment_task,
            commands::task::set_task_status,
            commands::task::set_task_owner,
            commands::extension::list_extensions,
            commands::extension::install_extension,
            commands::extension::remove_extension,
            commands::agent_template::list_agent_templates,
            commands::agent_template::save_agent_template,
            commands::agent_template::delete_agent_template,
            commands::debug::list_gui_logs,
            commands::debug::read_session_jsonl,
            commands::debug::read_gui_log,
            commands::system::read_asset,
            commands::system::ping,
            commands::system::get_daemon_status,
            commands::system::get_connection_info,
            commands::system::connect_remote,
            commands::system::disconnect_remote,
            commands::system::restart_daemon,
            commands::system::get_cwd,
            commands::system::get_login_item,
            commands::system::set_login_item,
            commands::system::get_config_toml,
            commands::system::save_config_toml,
            commands::system::get_config,
            commands::system::get_usage_summary,
            commands::system::get_daily_usage,
            commands::system::get_model_usage,
            commands::system::get_today_model_usage,
            commands::system::get_usage_records,
            commands::system::get_models,
            commands::system::get_session_model,
            commands::system::set_session_model,
            commands::system::get_session_context_window,
            commands::system::set_session_context_window,
            commands::system::open_default,
            commands::system::open_attachment,
            commands::system::read_attachment_image,
            commands::system::read_attachment_text,
            commands::system::open_in_vscode,
            commands::system::open_in_zed,
            commands::system::get_git_info,
            commands::system::get_git_diff_summary,
            commands::system::get_git_file_diff_raw,
            commands::system::get_clipboard_file_paths,
            commands::update::get_update_capability,
            commands::update::take_update_outcome,
            commands::update::install_gui_update,
        ]);

    #[cfg(debug_assertions)]
    let builder = builder.plugin(tauri_plugin_pilot::init());

    let app = builder
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    let app_handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        let process_shutdown = tokio_util::sync::CancellationToken::new();
        let _signal_handle = kernel::utils::signal::spawn_signal_listener(process_shutdown.clone());
        process_shutdown.cancelled().await;
        app_handle.exit(0);
    });

    app.run(|app_handle, event| match event {
        tauri::RunEvent::WindowEvent { label, event, .. }
            if label == "main" && matches!(event, tauri::WindowEvent::Destroyed) =>
        {
            if let Some(window) = app_handle.get_webview_window("pet") {
                let _ = window.destroy();
            }
        }
        // macOS：点 Dock 图标时得自己把主窗口拉回来。系统在
        // `applicationShouldHandleReopen` 里不会还原被最小化的窗口（
        // tao 把 `has_visible_windows` 原样返回，桌宠窗口在屏上时它还是
        // true），所以没有这段处理就会表现为「最小化后点图标没反应」。
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => {
            if let Err(error) = window::reveal_main(app_handle) {
                tracing::warn!("failed to reveal main window on reopen: {error}");
            }
        }
        tauri::RunEvent::Exit => {
            tauri::async_runtime::block_on(async {
                if let Err(e) = daemon::stop_daemon().await {
                    tracing::warn!("Failed to stop daemon: {e}");
                }
            });
        }
        _ => {}
    });
}

/// daemon 子树（agent 的 shell 工具、hook、cron shell job）的 PATH
/// 由 kernel 统一准备（`kernel::utils::path::prepend_exe_dir_to_path`，
/// CLI daemon 入口同样调用）——GUI 在 logging 之后、run()（拉起
/// in-process daemon、spawn 子进程）之前调用，同进程 env 共享，
/// 时序安全。
fn main() {
    // Load ~/.env before anything else so env vars are available to the app.
    if let Some(home) = std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
    {
        let env_path = std::path::Path::new(&home).join(".env");
        if env_path.exists() {
            if let Err(e) = dotenvy::from_path(&env_path) {
                eprintln!("Failed to load {}: {e}", env_path.display());
            }
        }
    }

    if let Err(e) = fix_path_env::fix() {
        tracing::warn!("Failed to fix PATH environment: {e}");
    }

    let mut config = kernel::config::Config::discover_file()
        .and_then(|p| kernel::config::Config::from_file(&p).ok())
        .unwrap_or_default();
    if let Err(e) = config.inject_env() {
        eprintln!("Failed to inject config environment: {e}");
    }
    config.apply_env_overrides();
    config.finalize();

    let _guard = kernel::utils::logging::init_logging(&config, "gui", true).unwrap_or_else(|e| {
        eprintln!("Failed to initialize file logging: {e}. Logging to stderr only.");
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
            .try_init();
        None
    });
    // 注入须在 run()（拉起 daemon task、spawn 子进程）之前；放在日
    // 志初始化之后是为了让 "prepended exe dir" 这行落进日志文件——
    // config 加载与日志初始化都不 spawn 子进程，时序安全。
    kernel::utils::path::prepend_exe_dir_to_path();
    run();
}
