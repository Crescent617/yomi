//! One-click GUI self-update: for Homebrew, upgrade casks while this GUI
//! stays open and exit to relaunch only after the install succeeds. For DMG
//! and MSI, download and stage the asset first, then hand off to a detached
//! helper that swaps binaries after this process exits.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::Emitter;
use tokio::io::AsyncWriteExt;

use crate::error::GuiError;

const MAX_ASSET_BYTES: u64 = 300 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateAsset {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UpdateCapability {
    pub supported: bool,
    /// "brew" | "dmg" | "msi"
    pub method: Option<&'static str>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateProgress {
    /// "downloading" | "verifying" | "installing" | "staging" | "restarting"
    pub stage: &'static str,
    pub downloaded: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateOutcome {
    pub ok: bool,
    /// True when the detached installer is still running in the background.
    pub in_progress: bool,
    pub from_version: String,
    pub to_version: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PendingUpdate {
    from_version: String,
    to_version: String,
    method: String,
    #[serde(default)]
    helper_pid: u32,
}

fn supported(method: &'static str) -> UpdateCapability {
    UpdateCapability {
        supported: true,
        method: Some(method),
        reason: None,
    }
}

fn unsupported(reason: impl Into<String>) -> UpdateCapability {
    UpdateCapability {
        supported: false,
        method: None,
        reason: Some(reason.into()),
    }
}

/// Locate the enclosing `.app` bundle of a macOS executable.
pub fn app_bundle_root(exe: &Path) -> Option<PathBuf> {
    exe.ancestors().find_map(|dir| {
        let is_app = dir
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        (is_app && dir.join("Contents/MacOS").is_dir()).then(|| dir.to_path_buf())
    })
}

pub async fn capability() -> UpdateCapability {
    imp::capability().await
}

/// Whether `exe` lives directly inside the per-user MSI install dir.
/// Strips the `\\?\` verbatim prefix that `std::fs::canonicalize` adds on
/// Windows and compares case-insensitively on path boundaries.
pub fn is_msi_install_exe(exe: &Path, local_appdata: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase()
    };
    let dir = norm(&local_appdata.join("Programs/Yomi"));
    let exe = norm(exe);
    exe.strip_prefix(&dir)
        .is_some_and(|rest| rest.starts_with('\\'))
}

fn pending_path(data_dir: &Path) -> PathBuf {
    data_dir.join("state/gui-update-pending.json")
}

fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("state/gui-update.log")
}

fn exit_path(data_dir: &Path) -> PathBuf {
    data_dir.join("state/gui-update.exitcode")
}

/// Large release assets can take minutes on slow links: use connect/read
/// idle timeouts instead of `kernel::utils::http::client()`'s 60s total cap.
fn download_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .expect("failed to build update HTTP client")
    })
}

/// Download `asset` into `dest_dir` (reusing a previously verified file),
/// verifying its SHA-256 before returning the final path.
pub async fn download_verified(
    asset: &UpdateAsset,
    dest_dir: &Path,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf, GuiError> {
    if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GuiError::unknown("invalid sha256 in release metadata"));
    }
    if asset.size == 0 || asset.size > MAX_ASSET_BYTES {
        return Err(GuiError::unknown("unexpected update asset size"));
    }
    let file_name = asset
        .url
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty() && !name.contains(['?', '#']))
        .ok_or_else(|| GuiError::unknown("invalid update asset url"))?;
    tokio::fs::create_dir_all(dest_dir).await?;
    let dest = dest_dir.join(file_name);
    if dest.is_file() {
        on_progress(0, asset.size);
        let existing = sha256_file(&dest).await?;
        if existing.eq_ignore_ascii_case(&asset.sha256) {
            on_progress(asset.size, asset.size);
            return Ok(dest);
        }
        let _ = tokio::fs::remove_file(&dest).await;
    }

    let tmp = dest.with_extension("part");
    let response = download_client()
        .get(&asset.url)
        .send()
        .await
        .map_err(|e| GuiError::unknown(format!("download failed: {e}")))?;
    if !response.status().is_success() {
        return Err(GuiError::unknown(format!(
            "download failed: HTTP {}",
            response.status()
        )));
    }

    let mut file = tokio::fs::File::create(&tmp).await?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut stream = response.bytes_stream();
    use futures::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| GuiError::unknown(format!("download interrupted: {e}")))?;
        downloaded += chunk.len() as u64;
        if downloaded > MAX_ASSET_BYTES {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(GuiError::unknown("update asset exceeds size limit"));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        on_progress(downloaded, asset.size);
    }
    file.flush().await?;
    drop(file);

    let digest = format!("{:x}", hasher.finalize());
    if !digest.eq_ignore_ascii_case(&asset.sha256) {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(GuiError::unknown("update checksum mismatch"));
    }
    tokio::fs::rename(&tmp, &dest).await?;
    Ok(dest)
}

async fn sha256_file(path: &Path) -> Result<String, GuiError> {
    let bytes = tokio::fs::read(path).await?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

/// Stage platform artifacts, record the pending update, spawn the
/// detached installer, and exit the GUI so the helper can swap binaries.
pub async fn stage_and_restart(
    app: &tauri::AppHandle,
    data_dir: &Path,
    method: &str,
    asset: &UpdateAsset,
    to_version: &str,
) -> Result<(), GuiError> {
    let from_version = env!("CARGO_PKG_VERSION").to_string();
    if to_version == from_version {
        return Err(GuiError::unknown("already running this version"));
    }
    let state_dir = data_dir.join("state");
    tokio::fs::create_dir_all(&state_dir).await?;
    let _ = tokio::fs::remove_file(exit_path(data_dir)).await;
    let _ = tokio::fs::remove_file(log_path(data_dir)).await;

    if method == "brew" {
        return imp::upgrade_brew(app, data_dir, from_version, to_version).await;
    }

    let asset_path = download_verified(asset, &data_dir.join("cache/updates"), |done, total| {
        let _ = app.emit(
            "gui:update-progress",
            UpdateProgress {
                stage: "downloading",
                downloaded: done,
                total,
            },
        );
    })
    .await?;
    imp::stage_and_spawn(
        app,
        method,
        Some(&asset_path),
        data_dir,
        from_version,
        to_version,
    )
    .await
}

fn write_pending(data_dir: &Path, pending: &PendingUpdate) -> Result<(), GuiError> {
    let file = pending_path(data_dir);
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(pending)?)?;
    std::fs::rename(&tmp, &file)?;
    Ok(())
}

fn process_alive(pid: u32) -> bool {
    imp::process_alive(pid)
}

/// `msiexec /L*V+` writes UTF-16LE with a BOM; brew/shell logs are UTF-8.
fn read_log_tail(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
}

/// Read the outcome of an update attempt. While the detached installer is
/// still running, keep `pending` intact so the result is reported once done.
pub fn take_outcome(data_dir: &Path) -> Option<UpdateOutcome> {
    let raw = std::fs::read_to_string(pending_path(data_dir)).ok()?;
    let pending: PendingUpdate = serde_json::from_str(&raw).ok()?;
    let current = env!("CARGO_PKG_VERSION");
    if current == pending.to_version {
        let _ = std::fs::remove_file(pending_path(data_dir));
        let _ = std::fs::remove_file(exit_path(data_dir));
        return Some(UpdateOutcome {
            ok: true,
            in_progress: false,
            message: format!("Updated from v{} to v{current}", pending.from_version),
            from_version: pending.from_version,
            to_version: pending.to_version,
        });
    }
    let code = std::fs::read_to_string(exit_path(data_dir)).ok();
    if code.is_none() && process_alive(pending.helper_pid) {
        return Some(UpdateOutcome {
            ok: true,
            in_progress: true,
            message: format!(
                "Update to v{} is still installing; Yomi will relaunch when it finishes",
                pending.to_version
            ),
            from_version: pending.from_version,
            to_version: pending.to_version,
        });
    }
    let _ = std::fs::remove_file(pending_path(data_dir));
    let detail = code.map_or_else(
        || "installer stopped before completing".to_string(),
        |c| format!("installer exited with code {}", c.trim()),
    );
    let message = match read_log_tail(&log_path(data_dir)) {
        Some(tail) => format!(
            "Update to v{} failed ({detail}): {tail}",
            pending.to_version
        ),
        None => format!("Update to v{} failed ({detail})", pending.to_version),
    };
    Some(UpdateOutcome {
        ok: false,
        in_progress: false,
        from_version: pending.from_version,
        to_version: pending.to_version,
        message,
    })
}

/// Shell single-quote a path/argument.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(target_os = "macos")]
async fn run_brew_cmd(
    brew: &Path,
    args: &[&str],
    log: &std::fs::File,
) -> Result<std::process::ExitStatus, GuiError> {
    tokio::process::Command::new(brew)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log.try_clone()?))
        .stderr(std::process::Stdio::from(log.try_clone()?))
        .status()
        .await
        .map_err(|e| GuiError::unknown(format!("failed to run brew: {e}")))
}

#[cfg(target_os = "macos")]
fn brew_failure(data_dir: &Path, label: &str, code: Option<i32>) -> GuiError {
    let detail = code.map_or_else(
        || "terminated by signal".to_string(),
        |c| format!("exit code {c}"),
    );
    let tail = std::fs::read(log_path(data_dir))
        .ok()
        .and_then(|bytes| {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let lines: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if lines.is_empty() {
                return None;
            }
            let start = lines.len().saturating_sub(5);
            Some(
                lines[start..]
                    .join(" | ")
                    .chars()
                    .take(800)
                    .collect::<String>(),
            )
        })
        .map(|t| format!(": {t}"))
        .unwrap_or_default();
    GuiError::unknown(format!("{label} failed ({detail}){tail}"))
}

#[cfg(target_os = "macos")]
async fn bundle_short_version(app_bundle: &Path) -> Result<String, GuiError> {
    let plist = app_bundle.join("Contents/Info.plist");
    let plist_arg = plist.to_string_lossy().into_owned();
    let output = run_checked(
        "/usr/bin/plutil",
        &[
            "-extract",
            "CFBundleShortVersionString",
            "raw",
            "-o",
            "-",
            &plist_arg,
        ],
    )
    .await?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Upgrade Homebrew taps, formula and cask while the current GUI keeps running.
/// Only succeeds once `app_bundle` on disk reports `to_version`.
#[cfg(target_os = "macos")]
async fn run_brew_upgrade(
    brew: &Path,
    app_bundle: &Path,
    data_dir: &Path,
    to_version: &str,
) -> Result<(), GuiError> {
    let state_dir = data_dir.join("state");
    tokio::fs::create_dir_all(&state_dir).await?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(data_dir))?;

    // Plain `brew upgrade` skips auto-update if brew ran in the last 24h;
    // update explicitly so tapping Retry fetches a freshly published cask.
    let update_status = run_brew_cmd(brew, &["update"], &log).await?;
    if !update_status.success() {
        return Err(brew_failure(
            data_dir,
            "Homebrew update",
            update_status.code(),
        ));
    }

    let formula_installed = tokio::process::Command::new(brew)
        .args(["list", "--formula", "yomi"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success());
    if formula_installed {
        let status = run_brew_cmd(brew, &["upgrade", "--formula", "yomi"], &log).await?;
        if !status.success() {
            return Err(brew_failure(
                data_dir,
                "Homebrew CLI upgrade",
                status.code(),
            ));
        }
    }

    // --no-quit keeps Homebrew from quitting this still-running app mid-install.
    // stdin/stdout are non-TTY, so brew's confirm prompt is skipped as well.
    let status = run_brew_cmd(brew, &["upgrade", "--no-quit", "--cask", "yomi-app"], &log).await?;
    if !status.success() {
        return Err(brew_failure(
            data_dir,
            "Homebrew app upgrade",
            status.code(),
        ));
    }

    // Even after `brew update`, a tap can briefly lag behind the GitHub release
    // (CI pushes them separately). Never restart back into the old build.
    let installed = bundle_short_version(app_bundle).await?;
    if installed != to_version {
        return Err(GuiError::unknown(format!(
            "Homebrew still has Yomi v{installed} instead of v{to_version}; the Homebrew tap may not have updated yet. Yomi was left running — please try again shortly."
        )));
    }
    Ok(())
}

#[cfg(unix)]
async fn run_checked(program: &str, args: &[&str]) -> Result<std::process::Output, GuiError> {
    let output = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .map_err(|e| GuiError::unknown(format!("failed to run {program}: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GuiError::unknown(format!(
            "{program} failed: {}",
            stderr.trim()
        )));
    }
    Ok(output)
}

#[cfg(unix)]
fn spawn_detached_unix(script: &Path) -> Result<tokio::process::Child, GuiError> {
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg(script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // setsid detaches the helper from the GUI's process group; dropping
    // ProcessTree does not signal it.
    let (child, _tree) = kernel::utils::process::spawn_in_new_tree(&mut cmd)
        .map_err(|e| GuiError::unknown(format!("failed to spawn updater: {e}")))?;
    Ok(child)
}

#[cfg(unix)]
fn unix_process_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None).is_ok()
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use tauri::Emitter;

    pub(super) fn process_alive(pid: u32) -> bool {
        pid != 0 && unix_process_alive(pid)
    }

    pub(super) async fn capability() -> UpdateCapability {
        if !cfg!(target_arch = "aarch64") {
            return unsupported("Intel Mac builds are not published yet");
        }
        let Ok(exe) = std::env::current_exe() else {
            return unsupported("Cannot locate the app executable");
        };
        let Some(app) = app_bundle_root(&exe) else {
            return unsupported("Development build — install the DMG manually");
        };
        if app.to_string_lossy().contains("/AppTranslocation/") {
            return unsupported("Move Yomi.app to Applications first");
        }
        if let Some(brew) = find_brew() {
            if brew_owns_app(&brew, &app).await {
                return supported("brew");
            }
        }
        let Some(parent) = app.parent() else {
            return unsupported("App is at the filesystem root");
        };
        match tempfile::Builder::new()
            .prefix(".yomi-probe-")
            .tempfile_in(parent)
        {
            Ok(_) => supported("dmg"),
            Err(_) => unsupported("No write permission for the app folder"),
        }
    }

    fn find_brew() -> Option<PathBuf> {
        ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    }

    async fn brew_owns_app(brew: &Path, app: &Path) -> bool {
        let in_apps = app
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "Applications");
        if !in_apps {
            return false;
        }
        tokio::process::Command::new(brew)
            .args(["list", "--cask", "yomi-app"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    }

    fn relaunch_script(app_bundle: &Path, log: &Path) -> String {
        let app_q = sh_quote(&app_bundle.to_string_lossy());
        // Quit any stale instance the user opened meanwhile so LaunchServices
        // starts the updated bundle instead of focusing the old one.
        let app_re = sh_quote(&format!(
            "^{}/Contents/MacOS/",
            app_bundle.to_string_lossy()
        ));
        format!(
            "if pgrep -f {app_re} >/dev/null 2>&1; then\n  osascript -e 'quit app \"Yomi\"' >/dev/null 2>&1\n  for _ in $(seq 1 25); do pgrep -f {app_re} >/dev/null 2>&1 || break; sleep 0.2; done\nfi\nopen {app_q} >> {log} 2>&1\n",
            log = sh_quote(&log.to_string_lossy()),
        )
    }

    async fn spawn_helper_and_exit(
        app_handle: &tauri::AppHandle,
        full: String,
        staged_dir: Option<PathBuf>,
        data_dir: &Path,
        from_version: String,
        to_version: String,
        method: &str,
    ) -> Result<(), GuiError> {
        let script_path =
            std::env::temp_dir().join(format!("yomi-update-{}.sh", std::process::id()));
        let spawn_result = async {
            tokio::fs::write(&script_path, full).await?;
            spawn_detached_unix(&script_path)
        }
        .await;
        let mut child = match spawn_result {
            Ok(child) => child,
            Err(e) => {
                if let Some(dir) = staged_dir {
                    let _ = tokio::fs::remove_dir_all(dir).await;
                }
                return Err(e);
            }
        };
        let pending = PendingUpdate {
            from_version,
            to_version,
            method: method.to_string(),
            helper_pid: child.id().unwrap_or(0),
        };
        if let Err(e) = write_pending(data_dir, &pending) {
            let _ = child.start_kill();
            if let Some(dir) = staged_dir {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
            return Err(e);
        }
        let handle = app_handle.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            handle.exit(0);
        });
        Ok(())
    }

    pub(super) async fn upgrade_brew(
        app_handle: &tauri::AppHandle,
        data_dir: &Path,
        from_version: String,
        to_version: &str,
    ) -> Result<(), GuiError> {
        let exe = std::env::current_exe()?;
        let app_bundle = app_bundle_root(&exe)
            .ok_or_else(|| GuiError::unknown("not running from an .app bundle"))?;
        let brew = find_brew().ok_or_else(|| GuiError::unknown("Homebrew not found"))?;
        let _ = app_handle.emit(
            "gui:update-progress",
            UpdateProgress {
                stage: "installing",
                downloaded: 0,
                total: 0,
            },
        );

        // Run brew while this GUI (and its daemon) is still alive; on error
        // return to the UI without exiting or touching `pending`.
        run_brew_upgrade(&brew, &app_bundle, data_dir, to_version).await?;

        let log = log_path(data_dir);
        let exit = exit_path(data_dir);
        let relaunch = relaunch_script(&app_bundle, &log);
        let pid = std::process::id();
        let full = format!(
            "#!/bin/sh\npid={pid}\nfor _ in $(seq 1 150); do kill -0 $pid 2>/dev/null || break; sleep 0.2; done\nif kill -0 $pid 2>/dev/null; then echo 'timed out waiting for Yomi to quit' >> {log}; echo 1 > {exit}; {relaunch}exit 1; fi\n{relaunch}",
            log = sh_quote(&log.to_string_lossy()),
            exit = sh_quote(&exit.to_string_lossy()),
        );
        spawn_helper_and_exit(
            app_handle,
            full,
            None,
            data_dir,
            from_version,
            to_version.to_string(),
            "brew",
        )
        .await
    }

    pub(super) async fn stage_and_spawn(
        app_handle: &tauri::AppHandle,
        method: &str,
        asset_path: Option<&Path>,
        data_dir: &Path,
        from_version: String,
        to_version: &str,
    ) -> Result<(), GuiError> {
        if method != "dmg" {
            return Err(GuiError::unknown("unsupported update method"));
        }
        let exe = std::env::current_exe()?;
        let app_bundle = app_bundle_root(&exe)
            .ok_or_else(|| GuiError::unknown("not running from an .app bundle"))?;
        let pid = std::process::id();
        let log = log_path(data_dir);
        let exit = exit_path(data_dir);
        let app_q = sh_quote(&app_bundle.to_string_lossy());
        let relaunch = relaunch_script(&app_bundle, &log);
        let dmg = asset_path.ok_or_else(|| GuiError::unknown("missing DMG asset"))?;
        let _ = app_handle.emit(
            "gui:update-progress",
            UpdateProgress {
                stage: "staging",
                downloaded: 0,
                total: 0,
            },
        );
        let parent = app_bundle
            .parent()
            .ok_or_else(|| GuiError::unknown("invalid app path"))?;
        let staged = parent.join(format!(".Yomi.app.new-{pid}"));
        let backup = parent.join(format!(".Yomi.app.old-{pid}"));
        let _ = tokio::fs::remove_dir_all(&staged).await;
        if let Err(e) = stage_dmg(dmg, &app_bundle, &staged).await {
            let _ = tokio::fs::remove_dir_all(&staged).await;
            return Err(e);
        }
        let script = format!(
            "rm -rf {backup}\nif ! mv {app_q} {backup} >> {log} 2>&1; then echo 1 > {exit}; {relaunch}exit 1; fi\nif mv {staged} {app_q} >> {log} 2>&1; then\n  rm -rf {backup} {dmg}\n  {relaunch}else\n  mv {backup} {app_q} >> {log} 2>&1\n  echo 1 > {exit}\n  {relaunch}exit 1\nfi\n",
            backup = sh_quote(&backup.to_string_lossy()),
            staged = sh_quote(&staged.to_string_lossy()),
            dmg = sh_quote(&dmg.to_string_lossy()),
            log = sh_quote(&log.to_string_lossy()),
            exit = sh_quote(&exit.to_string_lossy()),
        );
        let full = format!(
            "#!/bin/sh\npid={pid}\nfor _ in $(seq 1 150); do kill -0 $pid 2>/dev/null || break; sleep 0.2; done\nif kill -0 $pid 2>/dev/null; then echo 'timed out waiting for Yomi to quit' >> {log}; echo 1 > {exit}; {relaunch}exit 1; fi\n{script}",
            log = sh_quote(&log.to_string_lossy()),
            exit = sh_quote(&exit.to_string_lossy()),
        );
        spawn_helper_and_exit(
            app_handle,
            full,
            Some(staged),
            data_dir,
            from_version,
            to_version.to_string(),
            method,
        )
        .await
    }

    async fn stage_dmg(dmg: &Path, current_app: &Path, staged: &Path) -> Result<(), GuiError> {
        let mount = tempfile::tempdir()?;
        let mount_str = mount.path().to_string_lossy().to_string();
        run_checked(
            "/usr/bin/hdiutil",
            &[
                "attach",
                "-nobrowse",
                "-readonly",
                "-mountpoint",
                &mount_str,
                &dmg.to_string_lossy(),
            ],
        )
        .await?;
        let copy_result = run_checked(
            "/usr/bin/ditto",
            &[
                &mount.path().join("Yomi.app").to_string_lossy(),
                &staged.to_string_lossy(),
            ],
        )
        .await;
        if run_checked("/usr/bin/hdiutil", &["detach", &mount_str])
            .await
            .is_err()
            && run_checked("/usr/bin/hdiutil", &["detach", "-force", &mount_str])
                .await
                .is_err()
        {
            // Never delete a directory that still backs a mounted volume.
            std::mem::forget(mount);
        }
        copy_result?;

        let cert_dir = tempfile::tempdir()?;
        let cert_prefix = cert_dir.path().join("cert");
        run_checked(
            "/usr/bin/codesign",
            &[
                "-d",
                &format!("--extract-certificates={}", cert_prefix.to_string_lossy()),
                &current_app.to_string_lossy(),
            ],
        )
        .await?;
        // codesign appends 0, 1, … directly to the prefix (cert0, not cert.0).
        let fingerprint = run_checked(
            "/usr/bin/shasum",
            &[&cert_dir.path().join("cert0").to_string_lossy()],
        )
        .await?;
        let sha1 = String::from_utf8_lossy(&fingerprint.stdout)
            .split_whitespace()
            .next()
            .ok_or_else(|| GuiError::unknown("missing certificate fingerprint"))?
            .to_string();
        let requirement = format!("identifier \"com.yomi.gui\" and certificate leaf = H\"{sha1}\"");
        // `-R` as a separate argv is read as a file path; use `-R=<req>`.
        run_checked(
            "/usr/bin/codesign",
            &[
                "--verify",
                "--deep",
                "--strict",
                &format!("-R={requirement}"),
                &staged.to_string_lossy(),
            ],
        )
        .await?;
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::os::windows::process::CommandExt;
    use tauri::Emitter;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub(super) fn process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .to_ascii_lowercase()
                    .contains("cmd.exe")
            })
    }

    pub(super) async fn capability() -> UpdateCapability {
        if msi_install_dir().is_some() {
            supported("msi")
        } else {
            unsupported("Portable build — download the MSI manually")
        }
    }

    fn msi_install_dir() -> Option<PathBuf> {
        // Do not canonicalize: on Windows it adds `\\?\`, breaking prefix checks.
        let exe = std::env::current_exe().ok()?;
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
        if !is_msi_install_exe(&exe, &local) {
            return None;
        }
        let dir = local.join("Programs/Yomi");
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let uninstall = hkcu
            .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Uninstall")
            .ok()?;
        for key in uninstall.enum_keys().flatten() {
            if let Ok(sub) = uninstall.open_subkey(&key) {
                if sub.get_value::<String, _>("DisplayName").ok().as_deref() == Some("Yomi") {
                    return Some(dir);
                }
            }
        }
        None
    }

    pub(super) async fn upgrade_brew(
        _app_handle: &tauri::AppHandle,
        _data_dir: &Path,
        _from_version: String,
        _to_version: &str,
    ) -> Result<(), GuiError> {
        Err(GuiError::unknown(
            "Homebrew update is only available on macOS",
        ))
    }

    pub(super) async fn stage_and_spawn(
        app_handle: &tauri::AppHandle,
        method: &str,
        asset_path: Option<&Path>,
        data_dir: &Path,
        from_version: String,
        to_version: &str,
    ) -> Result<(), GuiError> {
        if method != "msi" {
            return Err(GuiError::unknown("unsupported update method"));
        }
        let msi_path = asset_path.ok_or_else(|| GuiError::unknown("missing MSI asset"))?;
        let install_dir =
            msi_install_dir().ok_or_else(|| GuiError::unknown("MSI install not found"))?;
        let _ = app_handle.emit(
            "gui:update-progress",
            UpdateProgress {
                stage: "staging",
                downloaded: 0,
                total: 0,
            },
        );
        let pid = std::process::id();
        let log = log_path(data_dir);
        let exit = exit_path(data_dir);
        let msi = msi_path.to_string_lossy().replace('"', "");
        let gui = install_dir
            .join("yomi-gui.exe")
            .to_string_lossy()
            .to_string();
        // 3010 = success, reboot required; 1..=3009 and >=3011 are failures.
        // Redirection goes before `echo` so exit code 2 is not parsed as `2>`.
        // taskkill closes any instance the user reopened while msiexec ran.
        let script = format!(
            "@echo off\r\npowershell -NoProfile -Command \"Wait-Process -Id {pid} -Timeout 30 -ErrorAction SilentlyContinue; if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 1 }}\"\r\nif not errorlevel 1 goto install\r\n>\"{exit}\" echo 1\r\ntaskkill /IM yomi-gui.exe /F >nul 2>&1\r\nstart \"\" \"{gui}\"\r\nexit /b 1\r\n:install\r\nmsiexec /i \"{msi}\" /quiet /norestart /L*V+ \"{log}\"\r\nif errorlevel 3011 >\"{exit}\" echo %ERRORLEVEL%\r\nif errorlevel 1 if not errorlevel 3010 >\"{exit}\" echo %ERRORLEVEL%\r\ntaskkill /IM yomi-gui.exe /F >nul 2>&1\r\nstart \"\" \"{gui}\"\r\n",
            log = log.to_string_lossy(),
            exit = exit.to_string_lossy(),
        );
        let script_path = std::env::temp_dir().join(format!("yomi-update-{pid}.cmd"));
        tokio::fs::write(&script_path, script).await?;
        // spawn_in_new_tree uses KILL_ON_JOB_CLOSE on Windows, which would
        // kill the installer when dropped; DETACHED_PROCESS outlives us.
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", &script_path.to_string_lossy()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| GuiError::unknown(format!("failed to spawn updater: {e}")))?;
        let pending = PendingUpdate {
            from_version,
            to_version: to_version.to_string(),
            method: method.to_string(),
            helper_pid: child.id(),
        };
        if let Err(e) = write_pending(data_dir, &pending) {
            let _ = child.kill();
            return Err(e);
        }
        let handle = app_handle.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            handle.exit(0);
        });
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    use super::*;

    pub(super) fn process_alive(_pid: u32) -> bool {
        false
    }

    pub(super) async fn capability() -> UpdateCapability {
        unsupported("Automatic GUI update is not available on this platform")
    }

    pub(super) async fn upgrade_brew(
        _app_handle: &tauri::AppHandle,
        _data_dir: &Path,
        _from_version: String,
        _to_version: &str,
    ) -> Result<(), GuiError> {
        Err(GuiError::unknown("automatic update is not supported"))
    }

    pub(super) async fn stage_and_spawn(
        _app_handle: &tauri::AppHandle,
        _method: &str,
        _asset_path: Option<&Path>,
        _data_dir: &Path,
        _from_version: String,
        _to_version: &str,
    ) -> Result<(), GuiError> {
        Err(GuiError::unknown("automatic update is not supported"))
    }
}

#[cfg(test)]
#[path = "update_test.rs"]
mod tests;
