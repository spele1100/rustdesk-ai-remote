//! End-to-end integration tests for fork enhancements:
//! - Streamable HTTP MCP transport (`--mcp-http`, `/mcp`, `/healthz`, `--mcp-config --mcp-http`)
//! - Per-agent device permissions (RBAC, glob device matching, session isolation, read-only, quotas)
//! - Automatic reconnection with state verification & manual reconnect
//! - Screenshot resizing, cropping, grayscale, JPEG quality & WebP compression
//! - Clipboard get/set & file transfer (`list`, `upload`, `download`, `mkdir`, `remove`, size caps)
//! - Session recording for QA evidence (`events.jsonl`, `frames/`, `report.html`, secret redaction)

mod common;

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::Harness;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Send an HTTP/1.1 request with custom headers (for Streamable HTTP MCP JSON-RPC + Accept).
async fn http_mcp_post(
    addr: std::net::SocketAddr,
    path: &str,
    token: Option<&str>,
    session_id: Option<&str>,
    body: &Value,
) -> (u16, String, String) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let payload = body.to_string();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        payload.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(sid) = session_id {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf).await;
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, raw_body) = text.split_once("\r\n\r\n").expect("http response");
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status: {head}"));
    let mcp_sid = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_string())
        })
        .unwrap_or_default();
    (status, mcp_sid, raw_body.to_string())
}

/// Extract the first JSON-RPC object from either a plain JSON response or an SSE `data: ...` payload.
fn parse_mcp_http_json(raw: &str) -> Value {
    if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
        return v;
    }
    for line in raw.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            let d = data.trim();
            if d.starts_with('{') {
                if let Ok(v) = serde_json::from_str::<Value>(d) {
                    return v;
                }
            }
        }
    }
    panic!("no JSON-RPC object found in Streamable HTTP response:\n{raw}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_mcp_and_healthz() {
    let mut h = Harness::start(70, &["--http", "--mcp-http"]).await;

    // /healthz works without auth
    let (st, v) = h.http("GET", "/healthz", None, None).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["status"], "ok");

    // /mcp without token is 401
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "streamable-test", "version": "1.0"}
        }
    });
    let (st, _, _) = http_mcp_post(h.addr, "/mcp", None, None, &init_req).await;
    assert_eq!(st, 401);

    // /mcp initialize with bearer token succeeds and returns session ID
    let (st, sid, raw) = http_mcp_post(h.addr, "/mcp", Some(common::TOKEN), None, &init_req).await;
    assert_eq!(st, 200, "raw={raw}");
    assert!(!sid.is_empty(), "expected Mcp-Session-Id header");
    let init_resp = parse_mcp_http_json(&raw);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "rd-mcp", "{init_resp}");

    // Send notifications/initialized
    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let (st, _, _) = http_mcp_post(h.addr, "/mcp", Some(common::TOKEN), Some(&sid), &notif).await;
    assert!(st == 200 || st == 202, "unexpected status {st}");

    // List tools over Streamable HTTP MCP
    let list_req = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
    let (st, _, raw) = http_mcp_post(h.addr, "/mcp", Some(common::TOKEN), Some(&sid), &list_req).await;
    assert_eq!(st, 200, "{raw}");
    let list_resp = parse_mcp_http_json(&raw);
    let tool_names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"connect") && tool_names.contains(&"clipboard") && tool_names.contains(&"file_transfer") && tool_names.contains(&"recording") && tool_names.contains(&"reconnect"));

    // Call `connect` via Streamable HTTP MCP and verify via REST API
    h.set_state("connected");
    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "connect",
            "arguments": {"target_id": "700000001", "password": "pw", "wait_s": 5}
        }
    });
    let (st, _, raw) = http_mcp_post(h.addr, "/mcp", Some(common::TOKEN), Some(&sid), &call_req).await;
    assert_eq!(st, 200, "{raw}");
    let call_resp = parse_mcp_http_json(&raw);
    assert_eq!(call_resp["result"]["structuredContent"]["state"], "connected", "{call_resp}");
    let id = call_resp["result"]["structuredContent"]["id"].as_str().unwrap().to_string();

    // REST API sees the same session
    let rest_status = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(rest_status["state"], "connected");

    h.ok("POST", "/kill", None).await;
    h.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_agent_acl_isolation_and_quotas() {
    let (db, key) = common::device_paths(71);
    let store = rd_mcp::devices::Store::open(&db, &key).unwrap();
    store
        .insert(
            "win-qa-01",
            &rd_mcp::devices::DeviceInput { target_id: "710000001".into(), server: common::SERVER.into(), key: String::new() },
            "qa-pw-1",
        )
        .unwrap();
    store
        .insert(
            "prod-db-01",
            &rd_mcp::devices::DeviceInput { target_id: "710000002".into(), server: common::SERVER.into(), key: String::new() },
            "prod-pw-2",
        )
        .unwrap();
    drop(store);

    let sha = |s: &str| -> String {
        rd_mcp::policy::sha256_bytes(s.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let qa_token = "qa-agent-secret-token";
    let obs_token = "obs-agent-secret-token";

    let cfg_path = db.parent().unwrap().join("acl.toml");
    let cfg_toml = format!(
        r#"
mcp_http = true
devices_db = "{}"
devices_key = "{}"

[[agents]]
name = "qa-bot"
token_sha256 = "{}"
devices = ["win-qa-*"]
allow_ad_hoc = false
allow_input = true
allow_clipboard = true
allow_file_transfer = false
allow_kill_all = false
max_sessions = 1

[[agents]]
name = "observer"
token_sha256 = "{}"
devices = ["*"]
allow_ad_hoc = false
allow_input = false
allow_clipboard = false
allow_file_transfer = false
allow_kill_all = false
max_sessions = 2
"#,
        db.display(),
        key.display(),
        sha(qa_token),
        sha(obs_token),
    );
    std::fs::write(&cfg_path, cfg_toml).unwrap();

    let mut h = Harness::start(71, &["--config", cfg_path.to_str().unwrap()]).await;
    h.set_state("connected");

    // 1. `GET /devices` filters by agent ACL
    let (st, v) = h.http("GET", "/devices", None, Some(qa_token)).await;
    assert_eq!(st, 200, "{v}");
    let names: Vec<&str> = v["devices"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["win-qa-01"]);

    let (st, v) = h.http("GET", "/devices", None, Some(obs_token)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["devices"].as_array().unwrap().len(), 2);

    // 2. qa-bot denied prod-db-01 and ad-hoc target_id
    let (st, _) = h.http("POST", "/sessions", Some(&json!({"device": "prod-db-01"})), Some(qa_token)).await;
    assert_eq!(st, 403);
    let (st, _) = h.http("POST", "/sessions", Some(&json!({"target_id": "710000099", "password": "pw"})), Some(qa_token)).await;
    assert_eq!(st, 403);

    // 3. qa-bot allowed win-qa-01; second session hits max_sessions=1 (429)
    let (st, s_qa) = h.http("POST", "/sessions", Some(&json!({"device": "win-qa-01"})), Some(qa_token)).await;
    assert_eq!(st, 201, "{s_qa}");
    let qa_id = s_qa["id"].as_str().unwrap().to_string();
    assert_eq!(s_qa["owner_agent"], "qa-bot");
    let (st, _) = h.http("POST", "/sessions", Some(&json!({"device": "win-qa-01"})), Some(qa_token)).await;
    assert_eq!(st, 429);

    // 4. observer can open prod-db-01, cannot see or touch qa-bot's session, cannot send input
    let (st, s_obs) = h.http("POST", "/sessions", Some(&json!({"device": "prod-db-01"})), Some(obs_token)).await;
    assert_eq!(st, 201, "{s_obs}");
    let obs_id = s_obs["id"].as_str().unwrap().to_string();
    h.wait_get(&qa_id, "connected", Duration::from_secs(5)).await;
    h.wait_get(&obs_id, "connected", Duration::from_secs(5)).await;

    let (st, _) = h.http("GET", &format!("/sessions/{qa_id}"), None, Some(obs_token)).await;
    assert_eq!(st, 403);
    let (st, list_obs) = h.http("GET", "/sessions", None, Some(obs_token)).await;
    assert_eq!(st, 200);
    assert_eq!(list_obs["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list_obs["sessions"][0]["id"], obs_id);

    // observer is read-only: screenshot allowed, input/clipboard/files forbidden
    let (st, _) = h.http("POST", &format!("/sessions/{obs_id}/screenshot"), Some(&json!({})), Some(obs_token)).await;
    assert_eq!(st, 200);
    let (st, _) = h.http("POST", &format!("/sessions/{obs_id}/input"), Some(&json!({"type": "click", "x": 1, "y": 1})), Some(obs_token)).await;
    assert_eq!(st, 403);
    let (st, _) = h.http("GET", &format!("/sessions/{obs_id}/clipboard"), None, Some(obs_token)).await;
    assert_eq!(st, 403);

    // qa-bot can send input & clipboard, but file transfer is forbidden
    let (st, _) = h.http("POST", &format!("/sessions/{qa_id}/input"), Some(&json!({"type": "click", "x": 5, "y": 5})), Some(qa_token)).await;
    assert_eq!(st, 200);
    let (st, _) = h.http("POST", &format!("/sessions/{qa_id}/files"), Some(&json!({"action": "list", "remote_path": "/"})), Some(qa_token)).await;
    assert_eq!(st, 403);

    // qa-bot `POST /kill` only kills its own session, leaving observer's alive!
    let (st, k) = h.http("POST", "/kill", None, Some(qa_token)).await;
    assert_eq!(st, 200);
    assert_eq!(k["killed"], 1);
    let (st, _) = h.http("GET", &format!("/sessions/{obs_id}"), None, Some(obs_token)).await;
    assert_eq!(st, 200);

    // Admin sees and cleans up everything
    let killed = h.ok("POST", "/kill", None).await;
    assert_eq!(killed["killed"], 1);
    h.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_reconnect_with_state_verification_and_manual_reconnect() {
    let mut h = Harness::start(
        72,
        &[
            "--auto-reconnect",
            "--max-reconnect-attempts",
            "3",
            "--reconnect-backoff-ms",
            "100",
        ],
    )
    .await;
    h.set_state("connected");
    let created = h
        .create_full(&json!({"target_id": "720000001", "password": "pw", "auto_reconnect": true}))
        .await;
    let id = created["id"].as_str().unwrap().to_string();
    let v = h.wait_get(&id, "connected", Duration::from_secs(5)).await;
    let first_pid = v["pid"].as_u64().unwrap();
    assert_eq!(v["reconnect_count"], 0);

    // Simulate client reporting disconnected -> auto-reconnect launches a fresh child and verifies state.
    h.set_state("disconnected");
    // Give the gateway a moment to observe disconnect, then let the newly spawned mock reach `connected`.
    tokio::time::sleep(Duration::from_millis(250)).await;
    h.set_state("connected");

    let recovered = h
        .wait_list(
            &id,
            |s| s["state"] == "connected" && s["reconnect_count"].as_u64().unwrap_or(0) >= 1,
            "to auto-reconnect and verify state",
            Duration::from_secs(8),
        )
        .await;
    let second_pid = recovered["pid"].as_u64().unwrap();
    assert_ne!(first_pid, second_pid, "expected a fresh client process");
    assert!(recovered["reconnected_at"].is_string(), "{recovered}");
    assert!(recovered["verified_at"].is_string(), "{recovered}");
    assert_eq!(recovered["state_changed_on_reconnect"], false, "{recovered}");

    // Input works after reconnect
    let r = h
        .ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 10, "y": 20})))
        .await;
    assert_eq!(r["type"], "ok");

    // Manual reconnect endpoint also works on demand
    let manual = h.ok("POST", &format!("/sessions/{id}/reconnect"), None).await;
    assert_eq!(manual["state"], "connected", "{manual}");
    assert_eq!(manual["reconnect_count"], 2, "{manual}");
    assert_ne!(manual["pid"].as_u64().unwrap(), second_pid);

    h.ok("POST", "/kill", None).await;
    h.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_file_transfer_screenshot_compression_and_qa_recording() {
    let rec_dir = std::env::temp_dir().join(format!("rd-mcp-qa-rec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&rec_dir);
    let mut h = Harness::start(
        73,
        &[
            "--recordings-dir",
            rec_dir.to_str().unwrap(),
            "--max-file-transfer-bytes",
            "1024",
        ],
    )
    .await;
    h.set_state("connected");
    let created = h
        .create_full(&json!({"target_id": "730000001", "password": "pw", "record": true}))
        .await;
    let id = created["id"].as_str().unwrap().to_string();
    h.wait_get(&id, "connected", Duration::from_secs(5)).await;

    // 1. Screenshot compression: WebP + grayscale + quality JPEG
    let webp = h
        .ok("POST", &format!("/sessions/{id}/screenshot"), Some(&json!({"format": "webp"})))
        .await;
    assert_eq!(webp["format"], "webp");
    let raw_webp = STANDARD.decode(webp["data"].as_str().unwrap()).unwrap();
    assert_eq!(&raw_webp[0..4], b"RIFF");

    let jpg = h
        .ok(
            "POST",
            &format!("/sessions/{id}/screenshot"),
            Some(&json!({"format": "jpeg", "quality": 65, "grayscale": true})),
        )
        .await;
    assert_eq!(jpg["format"], "jpeg");
    assert!(jpg["bytes"].as_u64().unwrap() > 0);

    // 2. Clipboard set & get
    let set_r = h
        .ok("POST", &format!("/sessions/{id}/clipboard"), Some(&json!({"text": "hello-clip-secret"})))
        .await;
    assert_eq!(set_r["type"], "ok");
    let get_r = h.ok("GET", &format!("/sessions/{id}/clipboard"), None).await;
    assert_eq!(get_r["text"], "hello-clip-secret");

    // 3. File transfer: mkdir, upload, list, download, remove + size limit check
    let mk = h
        .ok("POST", &format!("/sessions/{id}/files"), Some(&json!({"action": "mkdir", "remote_path": "/tmp/qa"})))
        .await;
    assert_eq!(mk["type"], "ok");

    let content = b"qa evidence payload";
    let b64 = STANDARD.encode(content);
    let up = h
        .ok(
            "POST",
            &format!("/sessions/{id}/files"),
            Some(&json!({"action": "upload", "remote_path": "/tmp/qa/test.txt", "content_base64": b64})),
        )
        .await;
    assert_eq!(up["type"], "ok");

    let ls = h
        .ok("POST", &format!("/sessions/{id}/files"), Some(&json!({"action": "list", "remote_path": "/tmp/qa"})))
        .await;
    assert!(ls["entries"].as_array().unwrap().len() >= 2, "{ls}");

    let dl = h
        .ok("POST", &format!("/sessions/{id}/files"), Some(&json!({"action": "download", "remote_path": "/tmp/qa/test.txt"})))
        .await;
    assert_eq!(STANDARD.decode(dl["data_base64"].as_str().unwrap()).unwrap(), content);

    // Exceeding max_file_transfer_bytes (1024) is rejected with 400
    let big = STANDARD.encode(vec![b'A'; 2048]);
    let (st, _) = h
        .http(
            "POST",
            &format!("/sessions/{id}/files"),
            Some(&json!({"action": "upload", "remote_path": "/tmp/qa/big.bin", "content_base64": big})),
            Some(common::TOKEN),
        )
        .await;
    assert_eq!(st, 400);

    let rm = h
        .ok("POST", &format!("/sessions/{id}/files"), Some(&json!({"action": "remove", "remote_path": "/tmp/qa/test.txt"})))
        .await;
    assert_eq!(rm["type"], "ok");

    // 4. Input with typed text (must be redacted in QA recording!)
    h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "type", "text": "top-secret-password-999"})))
        .await;

    // 5. Stop recording and verify QA artifacts on disk
    let stopped = h.ok("POST", &format!("/sessions/{id}/recording/stop"), None).await;
    assert_eq!(stopped["active"], false, "{stopped}");
    assert_eq!(stopped["frame_count"], 2, "{stopped}");
    let report_path = std::path::PathBuf::from(stopped["report_html"].as_str().unwrap());
    let events_path = std::path::PathBuf::from(stopped["events_jsonl"].as_str().unwrap());
    assert!(report_path.exists());
    assert!(events_path.exists());
    let events = std::fs::read_to_string(&events_path).unwrap();
    let report = std::fs::read_to_string(&report_path).unwrap();
    assert!(!events.contains("top-secret-password-999"), "typed text leaked into events");
    assert!(!report.contains("top-secret-password-999"), "typed text leaked into HTML report");
    assert!(!events.contains("hello-clip-secret"), "clipboard payload leaked into events");
    assert!(events.contains("file_transfer") && events.contains("clipboard") && events.contains("screenshot"));

    h.ok("POST", "/kill", None).await;
    h.stop();
    let _ = std::fs::remove_dir_all(&rec_dir);
}

#[test]
fn mcp_config_http_snippet() {
    let out = std::process::Command::new(common::GATEWAY)
        .args(["--mcp-config", "--mcp-http", "--listen", "127.0.0.1:9090", "--mcp-path", "/mcp"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["mcpServers"]["rd-mcp"]["url"], "http://127.0.0.1:9090/mcp");
    assert_eq!(v["mcpServers"]["rd-mcp"]["headers"]["Authorization"], "Bearer ${RDAI_TOKEN}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn display_terminal_system_actions_image_clipboard_metrics_and_direct_ip() {
    let mut h = Harness::start_with(74, &["--metrics-public"], false, Some(common::TOKEN)).await;
    h.set_state("connected");

    // 1. Direct IP target needs no rendezvous server
    let created = h
        .create_full(&json!({"target_id": "192.168.1.50:21118", "password": "pw"}))
        .await;
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["server"], "");
    h.wait_get(&id, "connected", Duration::from_secs(5)).await;

    // 2. Multi-monitor switch_display
    let sd = h
        .ok("POST", &format!("/sessions/{id}/display"), Some(&json!({"display": 1})))
        .await;
    assert_eq!(sd["display"], 1);

    // 3. Native terminal exec + interactive PTY open/write/read/close
    let ex = h
        .ok("POST", &format!("/sessions/{id}/terminal"), Some(&json!({"action": "exec", "command": "uname -a"})))
        .await;
    assert_eq!(ex["exit_code"], 0, "{ex}");
    assert!(ex["output"].as_str().unwrap().contains("uname -a"), "{ex}");

    h.ok("POST", &format!("/sessions/{id}/terminal"), Some(&json!({"action": "open", "rows": 30, "cols": 100}))).await;
    h.ok("POST", &format!("/sessions/{id}/terminal"), Some(&json!({"action": "write", "data": "hello-pty"}))).await;
    let rd = h.ok("POST", &format!("/sessions/{id}/terminal"), Some(&json!({"action": "read"}))).await;
    assert_eq!(rd["output"], "hello-pty");
    h.ok("POST", &format!("/sessions/{id}/terminal"), Some(&json!({"action": "close"}))).await;

    // 4. System actions (lock_screen) + Wake-on-LAN validation
    let sys = h
        .ok("POST", &format!("/sessions/{id}/system"), Some(&json!({"action": "lock_screen"})))
        .await;
    assert_eq!(sys["action"], "lock_screen");
    let (st, _) = h
        .http("POST", "/wol", Some(&json!({"mac": "not-a-mac"})), Some(common::TOKEN))
        .await;
    assert_eq!(st, 400);

    // 5. Image clipboard (PNG base64)
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    h.ok("POST", &format!("/sessions/{id}/clipboard"), Some(&json!({"image_base64": png_b64}))).await;
    let clip = h.ok("GET", &format!("/sessions/{id}/clipboard"), None).await;
    assert_eq!(clip["image_base64"], png_b64);

    // 6. Prometheus /metrics (public when --metrics-public is set)
    let (st, m) = h.http("GET", "/metrics", None, None).await;
    assert_eq!(st, 200);
    let raw = m["_raw"].as_str().unwrap_or("");
    assert!(raw.contains("rd_mcp_sessions_created_total 1"), "{raw}");
    assert!(raw.contains("rd_mcp_terminal_ops_total 5"), "{raw}");
    assert!(raw.contains("rd_mcp_system_actions_total 1"), "{raw}");

    h.ok("POST", "/kill", None).await;
    h.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_screen_change_detects_visual_delta() {
    let color_file = std::env::temp_dir().join(format!("rd-mcp-color-{}.txt", std::process::id()));
    std::fs::write(&color_file, "black").unwrap();

    let dir = std::env::temp_dir().join(format!("rd-mcp-test-75-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state_file = dir.join("mock.state");
    let mock_log = dir.join("mock.log");
    std::fs::write(&state_file, "connected").unwrap();
    std::fs::write(&mock_log, "").unwrap();
    let command = format!(
        "{} --id {{target_id}} [-s {{server}}] [-k {{key}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}} --parent-pid {{gateway_pid}}",
        common::MOCK
    );
    let mut gateway = std::process::Command::new(common::GATEWAY)
        .args([
            "--listen", "127.0.0.1:0",
            "--client-command", &command,
            "--ws-port-range", "28500-28509",
            "--poll-connecting-ms", "100",
            "--poll-connected-ms", "100",
            "--default-server", common::SERVER,
        ])
        .env("RDAI_TOKEN", common::TOKEN)
        .env("MOCK_STATE_FILE", &state_file)
        .env("MOCK_LOG_FILE", &mock_log)
        .env("MOCK_SCREEN_COLOR_FILE", &color_file)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    use std::io::BufRead;
    std::io::BufReader::new(gateway.stdout.take().unwrap()).read_line(&mut first).unwrap();
    let addr: std::net::SocketAddr = first.trim().strip_prefix("LISTENING ").unwrap().parse().unwrap();
    let h = Harness { gateway, dir, addr, state_file, mock_log };

    let created = h.create("750000001").await;
    let id = created["id"].as_str().unwrap().to_string();
    h.wait_get(&id, "connected", Duration::from_secs(5)).await;

    // Flip the mock screen from black -> white after 150ms while wait_screen_change is polling.
    let cf = color_file.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = std::fs::write(&cf, "white");
    });

    let res = h
        .ok(
            "POST",
            &format!("/sessions/{id}/wait_screen_change"),
            Some(&json!({"timeout_s": 5, "poll_ms": 80, "min_diff_percent": 50.0})),
        )
        .await;
    assert_eq!(res["changed"], true, "{res}");
    assert!(res["diff_percent"].as_f64().unwrap() > 50.0, "{res}");
    let _ = std::fs::remove_file(&color_file);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardrails_rate_limit_blocked_hotkeys_approval_webhook_and_rustdesk_api() {
    // Spin up a tiny mock HTTP server acting as BOTH a RustDesk Pro API AND an approval webhook!
    use axum::{Router, routing::{get, post}, Json};
    let mock_app = Router::new()
        .route("/api/currentUser", post(|| async {
            Json(json!({"name": "alice", "is_admin": false}))
        }))
        .route("/api/ab", get(|| async {
            Json(json!({"peers": [{"id": "760000099", "alias": "alice-workstation", "hostname": "alice-pc", "platform": "Linux", "tags": ["dev"]}]}))
        }))
        .route("/approve-deny", post(|| async {
            Json(json!({"approved": false, "reason": "human rejected"}))
        }))
        .route("/approve-ok", post(|| async {
            Json(json!({"approved": true}))
        }));
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let sha = |s: &str| -> String {
        rd_mcp::policy::sha256_bytes(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    };
    let bot_token = "guard-bot-token";
    let cfg_dir = std::env::temp_dir().join(format!("rd-mcp-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cfg_dir);
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("guard.toml");
    let state_file = cfg_dir.join("sessions.json");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
rustdesk_api_url = "http://{mock_addr}"
sessions_state_file = "{}"

[[agents]]
name = "guarded-bot"
token_sha256 = "{}"
devices = ["*"]
allow_ad_hoc = true
allow_input = true
allow_terminal = true
allow_system_actions = true
max_inputs_per_minute = 2
blocked_hotkeys = ["ctrl+alt+delete", "alt+f4"]
approval_webhook = "http://{mock_addr}/approve-deny"
"#,
            state_file.display(),
            sha(bot_token),
        ),
    )
    .unwrap();

    let mut h = Harness::start(76, &["--config", cfg_path.to_str().unwrap()]).await;
    h.set_state("connected");

    // 1. RustDesk Pro API token authenticates as `alice` and lists her address book!
    let (st, devs) = h.http("GET", "/devices", None, Some("rustdesk-pro-user-token")).await;
    assert_eq!(st, 200, "{devs}");
    assert_eq!(devs["devices"][0]["name"], "alice-workstation", "{devs}");
    assert_eq!(devs["devices"][0]["source"], "rustdesk_api", "{devs}");

    // 2. Guarded bot: blocked hotkey -> 403, rate limit (2/min) -> 3rd input 429, approval webhook -> 403
    let (st, s) = h
        .http("POST", "/sessions", Some(&json!({"target_id": "760000001", "password": "pw"})), Some(bot_token))
        .await;
    assert_eq!(st, 201, "{s}");
    let id = s["id"].as_str().unwrap().to_string();
    h.wait_get(&id, "connected", Duration::from_secs(5)).await;

    // Session state was persisted to sessions.json without secrets
    let persisted = std::fs::read_to_string(&state_file).unwrap();
    assert!(persisted.contains("760000001") && persisted.contains("guarded-bot") && !persisted.contains("\"pw\""));

    let (st, _) = h
        .http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "hotkey", "key": "del", "modifiers": ["ctrl", "alt"]})), Some(bot_token))
        .await;
    assert_eq!(st, 403);

    let (st1, _) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 1, "y": 1})), Some(bot_token)).await;
    let (st2, _) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 2, "y": 2})), Some(bot_token)).await;
    let (st3, _) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 3, "y": 3})), Some(bot_token)).await;
    assert_eq!((st1, st2, st3), (200, 200, 429));

    // Sensitive action (`terminal`) denied by approval_webhook
    let (st, deny) = h
        .http("POST", &format!("/sessions/{id}/terminal"), Some(&json!({"action": "exec", "command": "id"})), Some(bot_token))
        .await;
    assert_eq!(st, 403, "{deny}");
    assert!(deny["error"].as_str().unwrap().contains("human rejected"), "{deny}");

    h.ok("POST", "/kill", None).await;
    h.stop();
    mock_handle.abort();
    let _ = std::fs::remove_dir_all(&cfg_dir);
}

