//! `--mcp-config`, `--doctor` and the default client lookup: the real binary in a temp directory,
//! with the mock client copied next to it under the default name `headless-client`. No real
//! client binary, no remote target.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::Harness;
use serde_json::Value;

/// A scratch directory holding a copy of the `rd-mcp` binary (`rd-mcp`) and, with `client`, a
/// copy of the mock named `headless-client` next to it.
fn install_dir(n: u8, client: bool) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rd-mcp-cli-test-{n}-{seq}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::copy(common::GATEWAY, dir.join("rd-mcp")).expect("copy rd-mcp");
    if client {
        std::fs::copy(common::MOCK, dir.join("headless-client")).expect("copy mock as headless-client");
    }
    dir
}

/// `Command::output()`, retried while the kernel answers `ETXTBSY` (a binary can be refused for
/// a moment right after it was written).
fn output_retry(cmd: &mut Command) -> std::process::Output {
    loop {
        match cmd.output() {
            Ok(out) => return out,
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(e) => panic!("run rd-mcp: {e}"),
        }
    }
}

fn run(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let out = output_retry(
        Command::new(dir.join("rd-mcp"))
            .args(args)
            .env_remove("RDAI_TOKEN")
            .stdin(Stdio::null())
            .stderr(Stdio::piped()),
    );
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn version_names_the_product() {
    let out = Command::new(common::GATEWAY).arg("--version").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(stdout.trim(), format!("rd-mcp {}", env!("CARGO_PKG_VERSION")));
    let out = Command::new(common::GATEWAY).arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("rd-mcp"), "usage text names rd-mcp");
}

#[test]
fn mcp_config_is_one_json_document_pointing_at_the_running_executable() {
    let dir = install_dir(1, false);
    let expected_exe = dir.join("rd-mcp").canonicalize().unwrap_or_else(|_| dir.join("rd-mcp"));
    let (ok, stdout, stderr) = run(&dir, &["--mcp-config"]);
    assert!(ok, "{stderr}");
    let v: Value = serde_json::from_str(&stdout).expect("stdout is exactly one JSON document");
    let got_cmd = Path::new(v["mcpServers"]["rd-mcp"]["command"].as_str().unwrap());
    let got_cmd = got_cmd.canonicalize().unwrap_or_else(|_| got_cmd.to_path_buf());
    assert_eq!(got_cmd, expected_exe);
    assert_eq!(v["mcpServers"]["rd-mcp"]["args"], serde_json::json!(["--mcp"]));
    assert!(stdout.lines().count() > 1 && !stdout.contains("LISTENING"), "{stdout}");

    // A relative invocation still yields the absolute path; `--config` is passed through.
    let cfg = dir.join("rd-mcp.toml");
    std::fs::write(&cfg, "").unwrap();
    let out = output_retry(
        Command::new("./rd-mcp")
            .current_dir(&dir)
            .args(["--mcp-config", "--config"])
            .arg(&cfg)
            .env_remove("RDAI_TOKEN")
            .stdin(Stdio::null()),
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let got_cmd = Path::new(v["mcpServers"]["rd-mcp"]["command"].as_str().unwrap());
    let got_cmd = got_cmd.canonicalize().unwrap_or_else(|_| got_cmd.to_path_buf());
    assert_eq!(got_cmd, expected_exe);
    assert_eq!(v["mcpServers"]["rd-mcp"]["args"], serde_json::json!(["--mcp", "--config", cfg.to_str().unwrap()]));

    // `--mcp-config` together with a mode flag is a usage error (exit 2), nothing on stdout.
    let (ok, stdout, stderr) = run(&dir, &["--mcp-config", "--mcp"]);
    assert!(!ok && stdout.is_empty() && stderr.contains("cannot be used with"), "{stdout}{stderr}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn doctor_without_and_with_the_client_binary() {
    let dir = install_dir(2, false);
    let (ok, stdout, stderr) = run(&dir, &["--doctor"]);
    assert!(!ok, "no client next to the binary: non-zero");
    assert!(stderr.is_empty(), "doctor prints to stdout: {stderr}");
    assert!(stdout.contains(&format!("rd-mcp {}", env!("CARGO_PKG_VERSION"))), "{stdout}");
    assert!(stdout.contains(&dir.join("headless-client").to_str().unwrap()) && stdout.contains("MISSING") && stdout.ends_with("result: FAILED\n"), "{stdout}");

    std::fs::copy(common::MOCK, dir.join("headless-client")).unwrap();
    let (ok, stdout, _) = run(&dir, &["--doctor"]);
    assert!(ok, "{stdout}");
    assert!(stdout.contains("using the default") && stdout.ends_with("result: OK\n"), "{stdout}");

    // A configured `--client-command` wins over the binary next to rd-mcp.
    let (ok, stdout, _) = run(&dir, &["--doctor", "--client-command", "/nonexistent/other-client --id {target_id}"]);
    assert!(!ok && stdout.contains("/nonexistent/other-client") && stdout.contains("MISSING"), "{stdout}");

    // A template that names the password is flagged: non-zero, and the report says why (stdout).
    let (ok, stdout, stderr) = run(&dir, &["--doctor", "--client-command", "/nonexistent/other-client --id {target_id} [-P {password}]"]);
    assert!(!ok, "a template with {{password}} must not pass --doctor");
    assert!(stderr.is_empty(), "{stderr}");
    assert!(stdout.contains("client command: FAIL") && stdout.contains("{password}") && stdout.contains("--password-stdin") && stdout.ends_with("result: FAILED\n"), "{stdout}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_client_command_launches_the_binary_next_to_rd_mcp() {
    // No `--client-command`, no config file: the client is `headless-client` next to `rd-mcp`.
    let dir = install_dir(3, true);
    let mut h = Harness::launch(&dir.join("rd-mcp"), false, 31, &[], true, Some(common::TOKEN)).await;
    let s = h.create("300000001").await;
    let id = s["id"].as_str().unwrap().to_string();
    h.set_state("awaiting_accept");
    h.wait_get(&id, "awaiting_accept", std::time::Duration::from_secs(5)).await;
    h.set_state("connected");
    h.wait_get(&id, "connected", std::time::Duration::from_secs(5)).await;
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    h.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `--doctor` reports the device store: paths, whether the files exist, the number of devices.
/// It never creates them and never shows anything encrypted.
#[test]
fn doctor_reports_the_device_store() {
    use std::os::unix::fs::PermissionsExt;
    let dir = install_dir(4, true);
    let flags = ["--doctor", "--devices-db", "/nope/none/devices.db", "--devices-key", "/nope/none/devices.key"];
    let (ok, stdout, _) = run(&dir, &flags);
    assert!(ok, "{stdout}");
    assert!(stdout.contains("device store: /nope/none/devices.db") && stdout.contains("does not exist yet"), "{stdout}");
    assert!(stdout.contains("/nope/none/devices.key"), "{stdout}");
    assert!(!std::path::Path::new("/nope/none").exists(), "doctor created the store");

    // A store with one device (dummy test data).
    let store = dir.join("store");
    std::fs::create_dir_all(&store).unwrap();
    let (db, key) = (store.join("devices.db"), store.join("devices.key"));
    common::add_device(&db, &key);
    let (ok, stdout, _) = run(&dir, &["--doctor", "--devices-db", db.to_str().unwrap(), "--devices-key", key.to_str().unwrap()]);
    assert!(ok, "{stdout}");
    assert!(stdout.contains("file exists") && stdout.contains("devices: 1") && stdout.contains("0600") && !stdout.contains("WARNING"), "{stdout}");
    assert!(!stdout.contains(common::DEVICE_PASSWORD), "{stdout}");
    assert!(stdout.ends_with("result: OK\n"), "{stdout}");

    // The key file readable by others: warned about, not fatal.
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (ok, stdout, _) = run(&dir, &["--doctor", "--devices-db", db.to_str().unwrap(), "--devices-key", key.to_str().unwrap()]);
    assert!(ok && stdout.contains("WARNING"), "{stdout}");

    // The key is missing while devices exist: reported and non-zero, and not recreated.
    std::fs::remove_file(&key).unwrap();
    let (ok, stdout, _) = run(&dir, &["--doctor", "--devices-db", db.to_str().unwrap(), "--devices-key", key.to_str().unwrap()]);
    assert!(!ok, "{stdout}");
    assert!(stdout.contains("MISSING") && stdout.ends_with("result: FAILED\n"), "{stdout}");
    assert!(!key.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
