mod common;

use axum::{routing::get, Json, Router};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_update_verifies_sha256_and_atomically_replaces_binaries() {
    let tmp = std::env::temp_dir().join(format!("rd-mcp-selfupdate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let install_dir = tmp.join("install");
    let src_dir = tmp.join("pkg");
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::create_dir_all(&src_dir).unwrap();

    // Copy current binary to temp install_dir so self-update replaces the copy safely.
    let bin_copy = install_dir.join("rd-mcp");
    std::fs::copy(common::GATEWAY, &bin_copy).unwrap();

    // Build a fake newer release tarball containing marker scripts for rd-mcp & rd-mcp-devices.
    let target = rd_mcp::self_update::current_target_triple();
    let asset_name = format!("rd-mcp-9.9.9-{target}.tar.gz");
    std::fs::write(src_dir.join("rd-mcp"), "#!/bin/sh\necho 'rd-mcp 9.9.9'\n").unwrap();
    std::fs::write(src_dir.join("rd-mcp-devices"), "#!/bin/sh\necho 'devices 9.9.9'\n").unwrap();
    let archive_path = tmp.join(&asset_name);
    let tar_status = std::process::Command::new("tar")
        .args(["-C", src_dir.to_str().unwrap(), "-czf", archive_path.to_str().unwrap(), "rd-mcp", "rd-mcp-devices"])
        .status()
        .unwrap();
    assert!(tar_status.success());

    let archive_bytes = std::fs::read(&archive_path).unwrap();
    let sha = rd_mcp::self_update::sha256_hex(&archive_bytes);
    let sums = format!("{sha}  {asset_name}\n");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let asset_name_clone = asset_name.clone();
    let bytes_clone = archive_bytes.clone();
    let sums_clone = sums.clone();
    let app = Router::new()
        .route("/releases/latest", get(move || {
            let name = asset_name_clone.clone();
            async move {
                Json(json!({
                    "tag_name": "v9.9.9",
                    "assets": [
                        {"name": name, "browser_download_url": format!("http://{addr}/download/archive")},
                        {"name": "SHA256SUMS", "browser_download_url": format!("http://{addr}/download/SHA256SUMS")}
                    ]
                }))
            }
        }))
        .route("/download/archive", get(move || {
            let b = bytes_clone.clone();
            async move { b }
        }))
        .route("/download/SHA256SUMS", get(move || {
            let s = sums_clone.clone();
            async move { s }
        }));
    let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

    let run_with_retry = |args: &[&str]| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::process::Command::new(&bin_copy).args(args).output() {
                Ok(out) => return out,
                Err(e)
                    if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("run copied binary: {e}"),
            }
        }
    };

    // 1. --self-update-check reports available update without modifying the binary.
    let out = run_with_retry(&["--self-update", "--self-update-check", "--update-url", &format!("http://{addr}")]);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Update available:") && stdout.contains("9.9.9"), "{stdout}");

    // 2. Full --self-update downloads, verifies SHA-256, and atomically replaces binaries.
    let out = run_with_retry(&["--self-update", "--update-url", &format!("http://{addr}")]);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("Verified SHA-256: {sha}")), "{stdout}");
    assert!(stdout.contains("Updated rd-mcp, rd-mcp-devices to 9.9.9"), "{stdout}");

    // Verify replaced binaries on disk.
    let updated = std::fs::read_to_string(&bin_copy).unwrap();
    assert!(updated.contains("rd-mcp 9.9.9"));
    assert!(install_dir.join("rd-mcp-devices").exists());

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}
