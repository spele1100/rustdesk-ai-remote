mod common;

use std::io::BufRead;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ocr_grid_marks_rich_input_step_trace_history_and_sliced_wait() {
    let tmp = std::env::temp_dir().join(format!("rd-mcp-agent-features-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let state_file = tmp.join("mock.state");
    let mock_log = tmp.join("mock.log");
    let color_file = tmp.join("screen.color");
    let trace_file = tmp.join("steps.jsonl");
    let ocr_script = tmp.join("mock_ocr.sh");

    std::fs::write(&state_file, "connected").unwrap();
    std::fs::write(&mock_log, "").unwrap();
    std::fs::write(&color_file, "black").unwrap();

    // Deterministic mock OCR command emitting Tesseract TSV on stdout.
    std::fs::write(
        &ocr_script,
        "#!/bin/sh\ncat >/dev/null\nprintf 'level\\tpage_num\\tblock_num\\tpar_num\\tline_num\\tword_num\\tleft\\ttop\\twidth\\theight\\tconf\\ttext\\n'\n\
         printf '5\\t1\\t1\\t1\\t1\\t1\\t100\\t200\\t40\\t20\\t97.0\\tSign\\n'\n\
         printf '5\\t1\\t1\\t1\\t1\\t2\\t144\\t200\\t20\\t20\\t96.0\\tIn\\n'\n\
         printf '5\\t1\\t2\\t1\\t1\\t1\\t300\\t400\\t60\\t20\\t95.0\\tCancel\\n'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ocr_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let client_cmd = format!(
        "{} --id {{target_id}} [-s {{server}}] [-k {{key}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}} --parent-pid {{gateway_pid}}",
        common::MOCK
    );
    let mut gateway = ChildGuard(Command::new(common::GATEWAY)
        .args([
            "--listen", "127.0.0.1:0",
            "--client-command", &client_cmd,
            "--ws-port-range", "29120-29129",
            "--poll-connecting-ms", "100",
            "--poll-connected-ms", "100",
            "--default-server", common::SERVER,
            "--step-trace", trace_file.to_str().unwrap(),
        ])
        .env("RDAI_TOKEN", common::TOKEN)
        .env("MOCK_STATE_FILE", &state_file)
        .env("MOCK_LOG_FILE", &mock_log)
        .env("MOCK_SCREEN_COLOR_FILE", &color_file)
        .env("RDMCP_OCR_CMD", ocr_script.to_str().unwrap())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap());

    let mut first = String::new();
    std::io::BufReader::new(gateway.0.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let addr = first.trim().strip_prefix("LISTENING ").expect("LISTENING line").to_string();
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let post = |path: String, body: Value| {
        let http = http.clone();
        let url = format!("{base}{path}");
        async move {
            let res = http
                .post(url)
                .bearer_auth(common::TOKEN)
                .json(&body)
                .send()
                .await
                .unwrap();
            let st = res.status().as_u16();
            let v: Value = res.json().await.unwrap();
            (st, v)
        }
    };

    let (st, created) = post(
        "/sessions".into(),
        json!({"target_id": "555000222", "server": "127.0.0.1:21116", "password": "secret"}),
    )
    .await;
    assert_eq!(st, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let res: Value = http
            .get(format!("{base}/sessions/{id}"))
            .bearer_auth(common::TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if res["state"] == "connected" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never connected: {res}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 1. OCR find_text + fuzzy click_text (dry_run and live).
    let (st, found) = post(format!("/sessions/{id}/find_text"), json!({"query": "Sign In"})).await;
    assert_eq!(st, 200, "{found}");
    assert_eq!(found["matches"][0]["text"], "Sign In", "{found}");
    assert_eq!(found["matches"][0]["score"], 100, "{found}");
    assert_eq!(found["matches"][0]["center_x"], 132, "{found}");
    assert_eq!(found["matches"][0]["center_y"], 210, "{found}");

    let (st, dry) = post(
        format!("/sessions/{id}/click_text"),
        json!({"query": "Sgn In", "dry_run": true}),
    )
    .await;
    assert_eq!(st, 200, "{dry}");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["clicked"], false);
    assert_eq!(dry["x"], 132);

    let (st, clicked) = post(
        format!("/sessions/{id}/click_text"),
        json!({"query": "Cancel", "button": "left"}),
    )
    .await;
    assert_eq!(st, 200, "{clicked}");
    assert_eq!(clicked["clicked"], true);
    assert_eq!(clicked["x"], 330);
    assert_eq!(clicked["y"], 410);

    // 2. Coordinate grid + OCR Set-of-Marks overlays + click_mark (by mark ID and by grid cell).
    let (st, shot) = post(
        format!("/sessions/{id}/screenshot"),
        json!({"format": "png", "grid": true, "grid_cols": 8, "grid_rows": 6, "ocr_marks": true}),
    )
    .await;
    assert_eq!(st, 200, "{shot}");
    assert_eq!(shot["grid"]["cols"], 8, "{shot}");
    assert_eq!(shot["grid"]["rows"], 6, "{shot}");
    assert_eq!(shot["marks"].as_array().map(Vec::len), Some(2), "{shot}");

    let (st, mclick) = post(format!("/sessions/{id}/click_mark"), json!({"mark": 1})).await;
    assert_eq!(st, 200, "{mclick}");
    assert_eq!(mclick["x"], 132);
    assert_eq!(mclick["y"], 210);

    let (st, gclick) = post(format!("/sessions/{id}/click_mark"), json!({"cell": "C4"})).await;
    assert_eq!(st, 200, "{gclick}");
    assert!(gclick["x"].as_i64().is_some());
    assert!(gclick["y"].as_i64().is_some());

    // 3. Richer input primitives: tripleclick, middleclick, drag_path, type(submit=true).
    let (st, rich) = post(
        format!("/sessions/{id}/input/batch"),
        json!({
            "commands": [
                {"type": "tripleclick", "x": 100, "y": 100},
                {"type": "middleclick", "x": 150, "y": 150},
                {"type": "drag_path", "waypoints": [[10, 10], [50, 20], [90, 40]], "steps": 2, "step_delay_ms": 0},
                {"type": "type", "text": "super-secret-password-123", "submit": true}
            ]
        }),
    )
    .await;
    assert_eq!(st, 200, "{rich}");
    assert_eq!(rich["executed"], 4, "{rich}");

    // 4. Content-free step trace exists, has 0600 perms, logs text_len, and NEVER leaks typed text.
    let trace_text = std::fs::read_to_string(&trace_file).expect("step trace written");
    assert!(trace_text.contains("\"text_len\":25"), "{trace_text}");
    assert!(!trace_text.contains("super-secret-password-123"), "typed text leaked into step trace!");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&trace_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 5. session_status exposes recent_actions and loop_detector.
    let status: Value = http
        .get(format!("{base}/sessions/{id}"))
        .bearer_auth(common::TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        status["recent_actions"].as_array().is_some_and(|a| a.len() >= 4),
        "expected recent_actions in status: {status}"
    );
    assert!(status["loop_detector"]["verdict"].is_string(), "{status}");

    // 6. Cancellable sliced wait aborts promptly when session disconnects mid-wait.
    let state_clone = state_file.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = std::fs::write(&state_clone, "disconnected");
    });
    let t0 = Instant::now();
    let (st, wait_res) = post(
        format!("/sessions/{id}/wait_screen_change"),
        json!({"timeout_s": 10, "poll_ms": 1500}),
    )
    .await;
    let elapsed = t0.elapsed();
    assert_eq!(st, 409, "expected conflict on disconnect during wait: {wait_res}");
    assert!(elapsed < Duration::from_secs(3), "wait did not cancel promptly: {elapsed:?}");

    drop(gateway);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_domain_socket_mcp_transport_serves_initialize_and_tools() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let tmp = std::env::temp_dir().join(format!("rd-mcp-sock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let sock_path = tmp.join("rd-mcp.sock");

    let gateway = ChildGuard(
        Command::new(common::GATEWAY)
            .args(["--mcp-socket", sock_path.to_str().unwrap()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    // Wait for socket file to appear.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock_path.exists() {
        assert!(Instant::now() < deadline, "MCP Unix socket was not created");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "MCP Unix socket must have 0600 permissions");

    let stream = UnixStream::connect(&sock_path).await.unwrap();
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);

    // Send MCP initialize
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "sock-test", "version": "0.1"}
        }
    });
    wr.write_all(format!("{init_req}\n").as_bytes()).await.unwrap();
    wr.flush().await.unwrap();

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let init_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(init_resp["id"], 1, "{init_resp}");
    assert!(init_resp["result"]["serverInfo"]["name"].is_string(), "{init_resp}");

    // Send initialized notification + tools/list
    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    wr.write_all(format!("{notif}\n").as_bytes()).await.unwrap();
    let list_req = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
    wr.write_all(format!("{list_req}\n").as_bytes()).await.unwrap();
    wr.flush().await.unwrap();

    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let list_resp: Value = serde_json::from_str(&line).unwrap();
    let names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"find_text"), "missing find_text: {names:?}");
    assert!(names.contains(&"click_text"), "missing click_text: {names:?}");
    assert!(names.contains(&"click_mark"), "missing click_mark: {names:?}");

    drop(gateway);
    let _ = std::fs::remove_dir_all(&tmp);
}
