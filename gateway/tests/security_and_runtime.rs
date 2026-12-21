//! Integration tests for `rustdesk_api`, `recording`, and `tls` modules.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use rd_mcp::recording::{RecordingMeta, SessionRecorder};
use rd_mcp::rustdesk_api::RustDeskApiClient;
use rd_mcp::tls::{build_tls_acceptor, serve_tls};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rustdesk_api_auth_caching_transient_5xx_and_address_book() {
    let transient_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_route = transient_calls.clone();

    let app = Router::new()
        .route(
            "/api/currentUser",
            post(
                move |headers: HeaderMap, State(calls): State<Arc<AtomicUsize>>| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    match auth {
                        "Bearer admin-tok" => (
                            StatusCode::OK,
                            Json(json!({ "name": "alice", "is_admin": true })),
                        ),
                        "Bearer user-tok" => (
                            StatusCode::OK,
                            Json(json!({ "name": "bob", "is_admin": false })),
                        ),
                        "Bearer flaky-tok" => {
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({ "error": "transient" })),
                                )
                            } else {
                                (
                                    StatusCode::OK,
                                    Json(json!({ "name": "flaky", "is_admin": false })),
                                )
                            }
                        }
                        _ => (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "unauthorized" })),
                        ),
                    }
                },
            ),
        )
        .route(
            "/api/ab",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer user-tok" {
                    let data = json!({
                        "peers": [
                            {
                                "id": "123456789",
                                "alias": "office-mac",
                                "hostname": "mbp-local",
                                "platform": "macOS",
                                "tags": ["work"]
                            }
                        ]
                    });
                    (StatusCode::OK, Json(json!({ "data": data.to_string() })))
                } else {
                    (StatusCode::UNAUTHORIZED, Json(json!({ "error": "nope" })))
                }
            }),
        )
        .with_state(calls_for_route);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = RustDeskApiClient::new(&format!("http://{addr}")).unwrap();

    // 1. Admin & non-admin authentication
    let admin = client.authenticate("admin-tok").await.expect("admin auth");
    assert_eq!(admin.username, "alice");
    assert!(admin.is_admin);

    let user = client.authenticate("user-tok").await.expect("user auth");
    assert_eq!(user.username, "bob");
    assert!(!user.is_admin);

    // 2. Explicit 401 returns None
    assert!(client.authenticate("bad-tok").await.is_none());

    // 3. Invalid token with CR/LF is rejected before hitting the server
    assert!(client.authenticate("bad\r\nX-Injected: 1").await.is_none());

    // 4. Transient 500 is NOT cached: first call returns None, second call succeeds
    assert!(client.authenticate("flaky-tok").await.is_none());
    let recovered = client
        .authenticate("flaky-tok")
        .await
        .expect("transient 500 must not be cached");
    assert_eq!(recovered.username, "flaky");
    assert_eq!(transient_calls.load(Ordering::SeqCst), 2);

    // 5. Address book fetch
    let peers = client.list_address_book("user-tok").await.unwrap();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].name, "office-mac");
    assert_eq!(peers[0].target_id, "123456789");
    assert_eq!(peers[0].tags, vec!["work"]);

    srv.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_admin_rustdesk_user_cannot_see_local_devices_db() {
    // Mock RustDesk API returning a non-admin user + 1 address book peer
    let api_app = Router::new()
        .route(
            "/api/currentUser",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer rd-user-tok" {
                    (
                        StatusCode::OK,
                        Json(json!({ "name": "bob", "is_admin": false })),
                    )
                } else {
                    (StatusCode::UNAUTHORIZED, Json(json!({})))
                }
            }),
        )
        .route(
            "/api/ab",
            get(|| async move {
                let data = json!({
                    "peers": [{ "id": "999888777", "alias": "bobs-laptop" }]
                });
                (StatusCode::OK, Json(json!({ "data": data.to_string() })))
            }),
        );
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_srv = tokio::spawn(async move {
        let _ = axum::serve(api_listener, api_app).await;
    });

    // Launch gateway with --rustdesk-api-url and a local device stored in devices.db
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("devices.db");
    let key_path = tmp.path().join("devices.key");
    {
        let store = rd_mcp::devices::Store::open(&db_path, &key_path).unwrap();
        let input = rd_mcp::devices::DeviceInput {
            target_id: "111222333".into(),
            server: "rd.internal".into(),
            key: String::new(),
        };
        store
            .insert("admin-secret-box", &input, "pw-secret")
            .unwrap();
    }

    let h = common::Harness::start_with(
        4,
        &[
            "--rustdesk-api-url",
            &format!("http://{api_addr}"),
            "--devices-db",
            db_path.to_str().unwrap(),
            "--devices-key",
            key_path.to_str().unwrap(),
        ],
        true,
        Some(common::TOKEN),
    )
    .await;

    let http = reqwest::Client::new();
    let base = format!("http://{}", h.addr);

    // Admin sees local devices.db entry
    let admin_devs: Value = http
        .get(format!("{base}/devices"))
        .bearer_auth(common::TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let admin_names: Vec<&str> = admin_devs["devices"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(admin_names.contains(&"admin-secret-box"));

    // Non-admin RustDeskUser sees ONLY their address book peer, never admin-secret-box
    let user_devs: Value = http
        .get(format!("{base}/devices"))
        .bearer_auth("rd-user-tok")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_names: Vec<&str> = user_devs["devices"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(user_names.contains(&"bobs-laptop"));
    assert!(
        !user_names.contains(&"admin-secret-box"),
        "non-admin RustDeskUser leaked local devices.db: {user_names:?}"
    );

    api_srv.abort();
}

#[test]
fn recording_bundle_redacts_secrets_escapes_html_and_sets_private_perms() {
    let tmp = tempfile::tempdir().unwrap();
    let meta = RecordingMeta {
        session_id: "s-qa-1".into(),
        target_id: "123456789".into(),
        device: Some("<script>alert(1)</script>".into()),
        server: "rd.example.com".into(),
        agent: Some("qa-bot".into()),
    };

    let mut rec = SessionRecorder::start(tmp.path(), meta, false).unwrap();
    rec.record_state_change("connecting", "connected", None);
    rec.record_input(
        "type",
        &json!({ "type": "type", "text": "SUPER_SECRET_PASSWORD_999" }),
    );
    rec.record_clipboard("set", 42);

    // 1x1 PNG frame
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
    rec.record_screenshot(&json!({
        "format": "png",
        "width": 2,
        "height": 2,
        "age_ms": 5,
        "data": base64::engine::general_purpose::STANDARD.encode(&png_bytes),
    }));

    let export = rec.stop_metadata("test_complete");
    assert!(export.is_none());
    assert!(!rec.is_active());

    let dir = rec.dir();
    let manifest_raw = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
    let events_raw = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let report_raw = std::fs::read_to_string(dir.join("report.html")).unwrap();
    let frame_path = dir.join("frames/0001.png");

    assert!(frame_path.is_file());
    assert!(!events_raw.contains("SUPER_SECRET_PASSWORD_999"));
    assert!(events_raw.contains("\"text_len\":25"));
    assert!(!report_raw.contains("<script>alert(1)</script>"));
    assert!(report_raw.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["frame_count"], 1);
    assert_eq!(manifest["stop_reason"], "test_complete");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        let events_mode = std::fs::metadata(dir.join("events.jsonl"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(events_mode, 0o600);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_acceptor_errors_and_https_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();

    // Error cases
    assert!(build_tls_acceptor(&tmp.path().join("missing.crt"), &tmp.path().join("missing.key")).is_err());

    let empty_cert = tmp.path().join("empty.crt");
    let empty_key = tmp.path().join("empty.key");
    std::fs::write(&empty_cert, b"").unwrap();
    std::fs::write(&empty_key, b"").unwrap();
    assert!(build_tls_acceptor(&empty_cert, &empty_key).is_err());

    // End-to-end HTTPS test if `openssl` is installed (standard on Linux CI and macOS)
    let cert_path = tmp.path().join("server.crt");
    let key_path = tmp.path().join("server.key");
    let gen = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            key_path.to_str().unwrap(),
            "-out",
            cert_path.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=127.0.0.1",
        ])
        .output();
    let Ok(out) = gen else {
        return; // openssl not installed
    };
    if !out.status.success() {
        return;
    }

    let acceptor = build_tls_acceptor(&cert_path, &key_path).expect("build_tls_acceptor");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/healthz", get(|| async { "ok-tls" }));

    let srv = tokio::spawn(async move {
        let _ = serve_tls(listener, app, acceptor).await;
    });

    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let resp = client
        .get(format!("https://{addr}/healthz"))
        .send()
        .await
        .expect("HTTPS request");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.text().await.unwrap(), "ok-tls");

    srv.abort();
}
