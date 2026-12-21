mod common;

use std::collections::BTreeMap;
use std::io::BufRead;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use axum::{routing::get, routing::post, Json, Router};
use rd_mcp::decision::{download_model, is_model_present, DecisionClient, DecisionModelConfig, DecisionProvider};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_model_fetches_and_caches_from_mock_hub() {
    let app = Router::new()
        .route(
            "/api/models/jaredpalmer/kev-0.8b/tree/main",
            get(|| async {
                Json(json!([
                    {"type": "file", "path": "config.json"},
                    {"type": "file", "path": "model.safetensors"},
                    {"type": "file", "path": "README.md"}
                ]))
            }),
        )
        .route(
            "/jaredpalmer/kev-0.8b/resolve/main/config.json",
            get(|| async { r#"{"model_type":"kev"}"# }),
        )
        .route(
            "/jaredpalmer/kev-0.8b/resolve/main/model.safetensors",
            get(|| async { "MOCK_WEIGHTS_BYTES" }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let base_url = format!("http://{addr}");
    let first = download_model("kev-0.8b", None, tmp.path(), Some(&base_url), false)
        .await
        .expect("download should succeed");
    assert!(!first.already_present);
    assert_eq!(first.files_downloaded, 2);
    assert!(first.bytes_downloaded > 0);
    assert!(is_model_present(&first.dir));
    assert!(first.dir.join("config.json").is_file());
    assert!(first.dir.join("model.safetensors").is_file());
    assert!(!first.dir.join("README.md").exists());

    // Second call is a fast cache hit.
    let second = download_model("kev-0.8b", None, tmp.path(), Some(&base_url), false)
        .await
        .expect("cached lookup should succeed");
    assert!(second.already_present);
    assert_eq!(second.files_downloaded, 0);

    srv.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_compatible_protocol_choice_and_bool() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let prompt = body["messages"][1]["content"].as_str().unwrap_or("");
            let content = if prompt.contains("\"choice\"") {
                r#"{"choice":"pay","confidence":0.91}"#
            } else {
                r#"{"value":true,"confidence":0.87}"#
            };
            Json(json!({
                "choices": [{
                    "message": { "content": content }
                }]
            }))
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg = DecisionModelConfig {
        enabled: true,
        provider: DecisionProvider::OpenAi,
        model: Some("kev-0.8b".into()),
        base_url: Some(format!("http://{addr}/v1/chat/completions")),
        ..Default::default()
    };
    let client = DecisionClient::from_config(&cfg).unwrap().unwrap();
    let mut criteria = BTreeMap::new();
    criteria.insert("cancel".into(), "Cancel".into());
    criteria.insert("pay".into(), "Pay $19".into());

    let choice = client
        .decide_choice("confirm purchase", "ocr", "pick target", &criteria)
        .await
        .unwrap();
    assert_eq!(choice.value, "pay");
    assert!(choice.confidence > 0.9);

    let cond = client
        .check_screen_condition("checkout visible", "Total: $19 Pay $19")
        .await
        .unwrap();
    assert!(cond.value);
    assert!(cond.confidence > 0.85);

    srv.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_ocr_semantic_fallback_wait_condition_and_safety_gate() {
    // Mock Jev /v1/systemone server.
    let jev_app = Router::new().route(
        "/v1/systemone",
        post(|Json(body): Json<Value>| async move {
            let questions = body["questions"].as_object().cloned().unwrap_or_default();
            let state = body["state"].as_str().unwrap_or("");
            if questions.contains_key("ocr_target") {
                // Pick whichever box key contains "Pay"
                let criteria = questions["ocr_target"]["criteria"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                let picked = criteria
                    .iter()
                    .find(|(_, v)| v.as_str().unwrap_or("").contains("Pay"))
                    .map(|(k, _)| k.clone())
                    .unwrap_or_else(|| "none".into());
                return Json(json!({
                    "model": "kev-0.8b",
                    "answers": {
                        "ocr_target": { "value": picked, "confidence": 0.92 }
                    }
                }));
            }
            if questions.contains_key("safety_verdict") {
                let verdict = if state.contains("rm -rf") { "deny" } else { "allow" };
                return Json(json!({
                    "model": "kev-0.8b",
                    "answers": {
                        "safety_verdict": { "value": verdict, "confidence": 0.96 }
                    }
                }));
            }
            if questions.contains_key("screen_condition") {
                let matched = state.contains("Pay $19");
                return Json(json!({
                    "model": "kev-0.8b",
                    "answers": {
                        "screen_condition": { "value": matched, "probability": 0.94 }
                    }
                }));
            }
            Json(json!({ "answers": {} }))
        }),
    );

    let jev_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jev_addr = jev_listener.local_addr().unwrap();
    let jev_srv = tokio::spawn(async move {
        let _ = axum::serve(jev_listener, jev_app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let state_file = tmp.path().join("mock.state");
    let ocr_script = tmp.path().join("mock_ocr.sh");
    let config_file = tmp.path().join("rd-mcp.toml");
    std::fs::write(&state_file, "connected").unwrap();
    std::fs::write(
        &ocr_script,
        "#!/bin/sh\ncat >/dev/null\nprintf 'level\\tpage_num\\tblock_num\\tpar_num\\tline_num\\tword_num\\tleft\\ttop\\twidth\\theight\\tconf\\ttext\\n'\nprintf '5\\t1\\t1\\t1\\t1\\t1\\t10\\t20\\t60\\t20\\t95\\tCancel\\n'\nprintf '5\\t1\\t1\\t1\\t2\\t1\\t100\\t20\\t40\\t20\\t96\\tPay\\n'\nprintf '5\\t1\\t1\\t1\\t2\\t2\\t145\\t20\\t35\\t20\\t96\\t$19\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&ocr_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(
        &config_file,
        format!(
            r#"
[decision_model]
enabled = true
provider = "local"
model = "kev-0.8b"
base_url = "http://{jev_addr}/v1/systemone"
ocr_semantic_fallback = true
ocr_fallback_threshold = 70
safety_gate = true
safety_fail_closed = true
min_confidence = 0.55
"#
        ),
    )
    .unwrap();

    let client_cmd = format!(
        "{} --id {{target_id}} [-s {{server}}] [-k {{key}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}} --parent-pid {{gateway_pid}}",
        common::MOCK
    );
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut gateway = ChildGuard(Command::new(common::GATEWAY)
        .args([
            "--config",
            config_file.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
            "--client-command",
            &client_cmd,
            "--ws-port-range",
            "29140-29149",
            "--poll-connecting-ms",
            "100",
            "--poll-connected-ms",
            "100",
            "--default-server",
            common::SERVER,
        ])
        .env("RDAI_TOKEN", common::TOKEN)
        .env("MOCK_STATE_FILE", &state_file)
        .env("RDMCP_OCR_CMD", &ocr_script)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap());

    let mut first = String::new();
    std::io::BufReader::new(gateway.0.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let addr = first.trim().strip_prefix("LISTENING ").expect("LISTENING").to_string();
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let created: Value = http
        .post(format!("{base}/sessions"))
        .bearer_auth(common::TOKEN)
        .json(&json!({"target_id": "555000222", "server": "127.0.0.1:21116", "password": "secret"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    // Wait for connected state.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let st: Value = http
            .get(format!("{base}/sessions/{id}"))
            .bearer_auth(common::TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if st["state"] == "connected" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "session did not connect: {st}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 1. Semantic OCR fallback: "confirm purchase" has no lexical match, so kev-0.8b picks "Pay $19".
    let found: Value = http
        .post(format!("{base}/sessions/{id}/find_text"))
        .bearer_auth(common::TOKEN)
        .json(&json!({"query": "confirm purchase"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(found["semantic_match"]["used"], json!(true), "{found}");
    assert!(
        found["matches"][0]["text"].as_str().unwrap_or("").starts_with("Pay"),
        "{found}"
    );

    // 2. wait_for_condition: evaluates OCR text via decision model.
    let cond: Value = http
        .post(format!("{base}/sessions/{id}/wait_condition"))
        .bearer_auth(common::TOKEN)
        .json(&json!({"condition": "is a payment button visible?", "timeout_s": 3, "poll_ms": 200}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cond["matched"], json!(true), "{cond}");
    assert_eq!(cond["model"], json!("kev-0.8b"), "{cond}");

    // 3. Semantic safety gate: blocks `rm -rf /` (403) and allows `ls -la` (200).
    let denied = http
        .post(format!("{base}/sessions/{id}/terminal"))
        .bearer_auth(common::TOKEN)
        .json(&json!({"action": "exec", "command": "rm -rf /"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status().as_u16(), 403);

    let allowed = http
        .post(format!("{base}/sessions/{id}/terminal"))
        .bearer_auth(common::TOKEN)
        .json(&json!({"action": "exec", "command": "ls -la"}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status().as_u16(), 200);

    drop(gateway);
    jev_srv.abort();
}
