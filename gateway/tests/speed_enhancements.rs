mod common;

use std::io::BufRead;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_input_coord_space_settle_loop_detector_paste_and_etag_cache() {
    let tmp = std::env::temp_dir().join(format!("rd-mcp-speed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let state_file = tmp.join("mock.state");
    let mock_log = tmp.join("mock.log");
    let color_file = tmp.join("screen.color");
    std::fs::write(&state_file, "connected").unwrap();
    std::fs::write(&mock_log, "").unwrap();
    std::fs::write(&color_file, "black").unwrap();

    let client_cmd = format!(
        "{} --id {{target_id}} [-s {{server}}] [-k {{key}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}} --parent-pid {{gateway_pid}}",
        common::MOCK
    );
    let mut gateway = Command::new(common::GATEWAY)
        .args([
            "--listen", "127.0.0.1:0",
            "--client-command", &client_cmd,
            "--ws-port-range", "29100-29109",
            "--poll-connecting-ms", "100",
            "--poll-connected-ms", "100",
            "--default-server", common::SERVER,
        ])
        .env("RDAI_TOKEN", common::TOKEN)
        .env("MOCK_STATE_FILE", &state_file)
        .env("MOCK_LOG_FILE", &mock_log)
        .env("MOCK_SCREEN_COLOR_FILE", &color_file)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    let mut first = String::new();
    std::io::BufReader::new(gateway.stdout.take().unwrap())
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
        json!({"target_id": "555000111", "server": "127.0.0.1:21116", "password": "secret"}),
    )
    .await;
    assert_eq!(st, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    // Wait for connected state.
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

    // 1. Initial screenshot populates frame_gen=1 & ETag cache.
    let (st, shot1) = post(format!("/sessions/{id}/screenshot"), json!({"format": "png"})).await;
    assert_eq!(st, 200, "{shot1}");
    assert_eq!(shot1["frame_gen"], 1, "{shot1}");
    assert!(shot1["data"].as_str().is_some_and(|s| !s.is_empty()));

    // 2. if_changed_since=1 returns unchanged=true with zero re-encoding.
    let (st, unchanged) = post(
        format!("/sessions/{id}/screenshot"),
        json!({"format": "png", "if_changed_since": 1}),
    )
    .await;
    assert_eq!(st, 200, "{unchanged}");
    assert_eq!(unchanged["unchanged"], true, "{unchanged}");
    assert_eq!(unchanged["frame_gen"], 1, "{unchanged}");

    // 3. Batched input + normalized coord_space + settle wait + return_screenshot in 1 call.
    let (st, batch) = post(
        format!("/sessions/{id}/input/batch"),
        json!({
            "coord_space": "normalized",
            "wait_settle_ms": 500,
            "return_screenshot": true,
            "commands": [
                {"type": "click", "x": 0.5, "y": 0.25},
                {"type": "type", "text": "hello\nworld", "shift_enter_newlines": true},
                {"type": "key", "key": "enter"}
            ]
        }),
    )
    .await;
    assert_eq!(st, 200, "{batch}");
    assert_eq!(batch["executed"], 3, "{batch}");
    assert!(batch["settled_ms"].as_u64().is_some(), "{batch}");
    assert_eq!(batch["screenshot"]["type"], "screenshot", "{batch}");

    // 4. Clipboard-paste fast-path when text length >= paste_threshold.
    let long_text = "a".repeat(120);
    let (st, pasted) = post(
        format!("/sessions/{id}/input"),
        json!({
            "command": {"type": "type", "text": long_text},
            "paste_threshold": 50
        }),
    )
    .await;
    assert_eq!(st, 200, "{pasted}");
    let clip: Value = http
        .get(format!("{base}/sessions/{id}/clipboard"))
        .bearer_auth(common::TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clip["text"].as_str().map(str::len), Some(120), "{clip}");

    // 5. LoopDetector flags 3rd and 4th identical click with unchanged screen, then resets on screen change.
    let click_body = json!({"type": "click", "x": 100, "y": 100});
    let (_, r1) = post(format!("/sessions/{id}/input"), click_body.clone()).await;
    assert!(r1.get("loop_warning").is_none(), "{r1}");
    let (_, r2) = post(format!("/sessions/{id}/input"), click_body.clone()).await;
    assert!(r2.get("loop_warning").is_none(), "{r2}");
    let (_, r3) = post(format!("/sessions/{id}/input"), click_body.clone()).await;
    assert!(
        r3.get("loop_warning")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("Note:")),
        "expected Note loop_warning on 3rd repeat: {r3}"
    );
    let (_, r4) = post(format!("/sessions/{id}/input"), click_body.clone()).await;
    assert!(
        r4.get("loop_warning")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("Warning:")),
        "expected Warning loop_warning on 4th repeat: {r4}"
    );

    // Flip screen color -> frame_gen advances to 2, if_changed_since=1 returns fresh frame, loop resets.
    std::fs::write(&color_file, "white").unwrap();
    tokio::time::sleep(Duration::from_millis(180)).await;
    let (st, shot2) = post(
        format!("/sessions/{id}/screenshot"),
        json!({"format": "png", "if_changed_since": 1}),
    )
    .await;
    assert_eq!(st, 200, "{shot2}");
    assert_eq!(shot2["frame_gen"], 2, "{shot2}");
    assert!(shot2.get("unchanged").is_none(), "{shot2}");

    let (_, r5) = post(
        format!("/sessions/{id}/input"),
        json!({"command": click_body, "return_screenshot": true}),
    )
    .await;
    assert!(r5.get("loop_warning").is_none(), "expected loop reset after screen change: {r5}");

    // 6. wait_screen_change mode="settle" completes cleanly.
    let (st, settled) = post(
        format!("/sessions/{id}/wait_screen_change"),
        json!({"mode": "settle", "timeout_s": 2, "poll_ms": 60}),
    )
    .await;
    assert_eq!(st, 200, "{settled}");
    assert_eq!(settled["settled"], true, "{settled}");

    let _ = gateway.kill();
    let _ = gateway.wait();
    let _ = std::fs::remove_dir_all(&tmp);
}
