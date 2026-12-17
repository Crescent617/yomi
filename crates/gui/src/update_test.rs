use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn app_bundle_root_finds_enclosing_app() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = tmp.path().join("Yomi.app/Contents/MacOS/yomi-gui");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"").unwrap();
    assert_eq!(app_bundle_root(&exe), Some(tmp.path().join("Yomi.app")));
}

#[test]
fn app_bundle_root_rejects_bare_binary() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = tmp.path().join("target/debug/yomi-gui");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"").unwrap();
    assert_eq!(app_bundle_root(&exe), None);
}

#[test]
fn sh_quote_handles_spaces_and_quotes() {
    assert_eq!(
        sh_quote("/Applications/Yomi.app"),
        "'/Applications/Yomi.app'"
    );
    assert_eq!(sh_quote("a'b"), r"'a'\''b'");
}

#[tokio::test]
async fn capability_is_consistent() {
    let cap = capability().await;
    assert_eq!(cap.supported, cap.method.is_some());
    assert_eq!(cap.supported, cap.reason.is_none());
}

#[test]
fn msi_install_exe_handles_verbatim_prefix_case_and_boundaries() {
    let local = Path::new(r"C:\Users\Huaru\AppData\Local");
    assert!(is_msi_install_exe(
        Path::new(r"\\?\C:\Users\Huaru\AppData\Local\Programs\Yomi\yomi-gui.exe"),
        local,
    ));
    assert!(is_msi_install_exe(
        Path::new(r"c:\users\huaru\appdata\local\programs\yomi\yomi-gui.exe"),
        local,
    ));
    assert!(!is_msi_install_exe(
        Path::new(r"\\?\C:\Users\Huaru\AppData\Local\Programs\Yomi-portable\yomi-gui.exe"),
        local,
    ));
    assert!(!is_msi_install_exe(
        Path::new(r"C:\Tools\yomi-gui.exe"),
        local,
    ));
}

#[tokio::test]
async fn download_verified_reuses_matching_cache_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let payload = b"cached dmg bytes";
    let file = tmp.path().join("Yomi_9.9.9_aarch64.dmg");
    std::fs::write(&file, payload).unwrap();
    let asset = UpdateAsset {
        url: "http://127.0.0.1:1/Yomi_9.9.9_aarch64.dmg".to_string(),
        sha256: format!("{:x}", Sha256::digest(payload)),
        size: payload.len() as u64,
    };
    let mut progress = Vec::new();
    let got = download_verified(&asset, tmp.path(), |done, total| {
        progress.push((done, total))
    })
    .await
    .unwrap();
    assert_eq!(got, file);
    assert_eq!(
        progress.last(),
        Some(&(payload.len() as u64, payload.len() as u64))
    );
}

#[tokio::test]
async fn download_verified_streams_and_rejects_bad_checksum() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = b"hello update".to_vec();
    let server_body = body.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_body.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(&server_body).await.unwrap();
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let url = format!("http://{addr}/Yomi_9.9.9_x64_en-US.msi");
    let good = UpdateAsset {
        url: url.clone(),
        sha256: format!("{:x}", Sha256::digest(&body)),
        size: body.len() as u64,
    };
    let mut last = (0, 0);
    let path = download_verified(&good, tmp.path(), |done, total| last = (done, total))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), body);
    assert_eq!(last, (body.len() as u64, body.len() as u64));

    std::fs::remove_file(&path).unwrap();
    let bad = UpdateAsset {
        url,
        sha256: "0".repeat(64),
        size: body.len() as u64,
    };
    let err = download_verified(&bad, tmp.path(), |_, _| {})
        .await
        .unwrap_err();
    assert!(err.message.contains("checksum mismatch"));
    assert!(!tmp.path().join("Yomi_9.9.9_x64_en-US.msi.part").exists());
    server.abort();
}

#[tokio::test]
async fn download_verified_rejects_invalid_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let bad_digest = UpdateAsset {
        url: "https://example.com/a.dmg".to_string(),
        sha256: "not-hex".to_string(),
        size: 10,
    };
    assert!(download_verified(&bad_digest, tmp.path(), |_, _| {})
        .await
        .is_err());
    let huge = UpdateAsset {
        url: "https://example.com/a.dmg".to_string(),
        sha256: "0".repeat(64),
        size: MAX_ASSET_BYTES + 1,
    };
    assert!(download_verified(&huge, tmp.path(), |_, _| {})
        .await
        .is_err());
}

#[test]
fn take_outcome_reports_success_and_clears_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let current = env!("CARGO_PKG_VERSION");
    let pending = PendingUpdate {
        from_version: "0.0.1".to_string(),
        to_version: current.to_string(),
        method: "dmg".to_string(),
        helper_pid: 0,
    };
    std::fs::create_dir_all(tmp.path().join("state")).unwrap();
    std::fs::write(
        pending_path(tmp.path()),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();

    let outcome = take_outcome(tmp.path()).unwrap();
    assert!(outcome.ok);
    assert!(!outcome.in_progress);
    assert_eq!(outcome.to_version, current);
    assert!(!pending_path(tmp.path()).exists());
    assert!(take_outcome(tmp.path()).is_none());
}

#[test]
fn take_outcome_reports_failure_with_exit_code_and_log_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let pending = PendingUpdate {
        from_version: "0.0.1".to_string(),
        to_version: "99.0.0".to_string(),
        method: "brew".to_string(),
        helper_pid: 0,
    };
    std::fs::create_dir_all(tmp.path().join("state")).unwrap();
    std::fs::write(
        pending_path(tmp.path()),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();
    std::fs::write(exit_path(tmp.path()), "1\n").unwrap();
    std::fs::write(log_path(tmp.path()), "line1\nbrew: download failed\n").unwrap();

    let outcome = take_outcome(tmp.path()).unwrap();
    assert!(!outcome.ok);
    assert!(outcome.message.contains("code 1"));
    assert!(outcome.message.contains("brew: download failed"));
}

#[test]
fn take_outcome_keeps_pending_while_helper_is_alive() {
    let tmp = tempfile::tempdir().unwrap();
    let pending = PendingUpdate {
        from_version: "0.0.1".to_string(),
        to_version: "99.0.0".to_string(),
        method: "brew".to_string(),
        // Our own test process stands in for a still-running installer.
        helper_pid: std::process::id(),
    };
    std::fs::create_dir_all(tmp.path().join("state")).unwrap();
    std::fs::write(
        pending_path(tmp.path()),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();

    let outcome = take_outcome(tmp.path()).unwrap();
    assert!(outcome.in_progress);
    assert!(pending_path(tmp.path()).exists());

    std::fs::write(exit_path(tmp.path()), "1\n").unwrap();
    let failed = take_outcome(tmp.path()).unwrap();
    assert!(!failed.ok);
    assert!(!failed.in_progress);
    assert!(!pending_path(tmp.path()).exists());
}

#[test]
fn read_log_tail_decodes_msiexec_utf16le() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("gui-update.log");
    let text = "first line\r\nfatal: disk full\r\n";
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&log, bytes).unwrap();
    assert_eq!(read_log_tail(&log).as_deref(), Some("fatal: disk full"));
}

#[cfg(target_os = "macos")]
fn write_fake_app(app_bundle: &Path, version: &str) {
    let contents = app_bundle.join("Contents");
    std::fs::create_dir_all(&contents).unwrap();
    std::fs::write(
        contents.join("Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.yomi.gui</string><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>\n"
        ),
    )
    .unwrap();
}

#[cfg(target_os = "macos")]
fn fake_app_version(app_bundle: &Path) -> String {
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(app_bundle.join("Contents/Info.plist"))
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[cfg(target_os = "macos")]
fn write_fake_brew(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-brew.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn brew_upgrade_updates_tap_then_upgrades_formula_and_cask() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("Applications/Yomi.app");
    let data_dir = tmp.path().join("data");
    write_fake_app(&app, "0.13.17");
    let args_log = tmp.path().join("args.log");
    let brew = write_fake_brew(
        tmp.path(),
        &format!(
            "printf '%s\\n' \"$*\" >> {}\n\
             if [ \"$1\" = \"update\" ]; then echo 'tap updated'; exit 0; fi\n\
             if [ \"$1\" = \"list\" ]; then exit 0; fi\n\
             case \" $* \" in *\" --formula \"*) echo 'formula upgraded'; exit 0 ;; esac\n\
             echo 'Downloading Yomi 0.13.99...'\n\
             /usr/bin/plutil -replace CFBundleShortVersionString -string '0.13.99' {}\n\
             exit 0",
            sh_quote(&args_log.to_string_lossy()),
            sh_quote(&app.join("Contents/Info.plist").to_string_lossy()),
        ),
    );

    run_brew_upgrade(&brew, &app, &data_dir, "0.13.99")
        .await
        .unwrap();

    let calls = std::fs::read_to_string(&args_log).unwrap();
    assert!(calls.starts_with("update\n"), "{calls}");
    let formula_pos = calls.find("upgrade --formula yomi").unwrap();
    let cask_pos = calls.find("upgrade --no-quit --cask yomi-app").unwrap();
    assert!(formula_pos < cask_pos);
    assert_eq!(fake_app_version(&app), "0.13.99");
    let log = std::fs::read_to_string(log_path(&data_dir)).unwrap();
    assert!(log.contains("tap updated"));
    assert!(log.contains("formula upgraded"));
    assert!(log.contains("Downloading Yomi 0.13.99..."));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn brew_update_failure_skips_upgrade_and_reports_error() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("Applications/Yomi.app");
    let data_dir = tmp.path().join("data");
    write_fake_app(&app, "0.13.17");
    let args_log = tmp.path().join("args.log");
    let brew = write_fake_brew(
        tmp.path(),
        &format!(
            "printf '%s\\n' \"$*\" >> {}\n\
             if [ \"$1\" = \"update\" ]; then echo 'tap fetch failed' >&2; exit 3; fi\n\
             exit 0",
            sh_quote(&args_log.to_string_lossy()),
        ),
    );

    let err = run_brew_upgrade(&brew, &app, &data_dir, "0.13.99")
        .await
        .unwrap_err();

    assert!(err.message.contains("tap fetch failed"), "{}", err.message);
    let calls = std::fs::read_to_string(&args_log).unwrap();
    assert_eq!(calls, "update\n", "{calls}");
    assert!(!pending_path(&data_dir).exists());
    assert!(!exit_path(&data_dir).exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn brew_upgrade_skips_formula_when_not_installed() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("Applications/Yomi.app");
    let data_dir = tmp.path().join("data");
    write_fake_app(&app, "0.13.17");
    let args_log = tmp.path().join("args.log");
    let brew = write_fake_brew(
        tmp.path(),
        &format!(
            "printf '%s\\n' \"$*\" >> {}\n\
             if [ \"$1\" = \"update\" ]; then exit 0; fi\n\
             if [ \"$1\" = \"list\" ]; then exit 1; fi\n\
             /usr/bin/plutil -replace CFBundleShortVersionString -string '0.13.99' {}\n\
             exit 0",
            sh_quote(&args_log.to_string_lossy()),
            sh_quote(&app.join("Contents/Info.plist").to_string_lossy()),
        ),
    );

    run_brew_upgrade(&brew, &app, &data_dir, "0.13.99")
        .await
        .unwrap();

    let calls = std::fs::read_to_string(&args_log).unwrap();
    assert!(calls.contains("list --formula yomi"), "{calls}");
    assert!(!calls.contains("upgrade --formula yomi"), "{calls}");
    assert!(calls.contains("upgrade --no-quit --cask yomi-app"));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn brew_upgrade_failure_reports_log_tail_and_leaves_no_pending_or_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("Applications/Yomi.app");
    let data_dir = tmp.path().join("data");
    write_fake_app(&app, "0.13.17");
    let brew = write_fake_brew(
        tmp.path(),
        "if [ \"$1\" = \"update\" ]; then exit 0; fi\n\
         if [ \"$1\" = \"list\" ]; then exit 1; fi\n\
         echo 'App Management permission denied: cannot update /Applications/Yomi.app' >&2\n\
         echo 'Then run this command again.' >&2\n\
         exit 1",
    );

    let err = run_brew_upgrade(&brew, &app, &data_dir, "0.13.99")
        .await
        .unwrap_err();

    assert!(
        err.message.contains("App Management permission denied"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("Then run this command again."),
        "{}",
        err.message
    );
    assert_eq!(fake_app_version(&app), "0.13.17");
    assert!(!pending_path(&data_dir).exists());
    assert!(!exit_path(&data_dir).exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn brew_upgrade_rejects_when_disk_version_did_not_reach_target() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("Applications/Yomi.app");
    let data_dir = tmp.path().join("data");
    write_fake_app(&app, "0.13.17");
    let brew = write_fake_brew(
        tmp.path(),
        "if [ \"$1\" = \"update\" ]; then exit 0; fi\n\
         if [ \"$1\" = \"list\" ]; then exit 1; fi\n\
         echo 'Warning: yomi-app 0.13.17 is already installed and up-to-date.'\n\
         exit 0",
    );

    let err = run_brew_upgrade(&brew, &app, &data_dir, "0.13.99")
        .await
        .unwrap_err();

    assert!(err.message.contains("0.13.17"), "{}", err.message);
    assert!(err.message.contains("0.13.99"), "{}", err.message);
    assert!(!pending_path(&data_dir).exists());
    assert!(!exit_path(&data_dir).exists());
}
