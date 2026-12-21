//! Integration tests: the real gateway binary talking to the mock headless client over loopback.
//! No real client binary, no remote target.

mod common;

use std::path::{Path, PathBuf};

use std::process::{Command, Stdio};
use std::time::Duration;

use common::Harness;
use serde_json::{json, Value};

fn pid_exists(pid: u32) -> bool {
    Harness::pid_exists(pid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_progresses_to_connected() {
    let h = Harness::start(1, &[]).await;
    let created = h.ok("POST", "/sessions", Some(&json!({"target_id": "123456789"}))).await;
    assert_eq!(created["state"], "connecting");
    assert_eq!(created["target_id"], "123456789");
    assert_eq!(created["server"], common::SERVER);
    let id = created["id"].as_str().unwrap().to_string();
    assert!(id.starts_with('s'));
    assert!(created["pid"].as_u64().unwrap() > 0);

    h.set_state("awaiting_accept");
    let v = h.wait_get(&id, "awaiting_accept", Duration::from_secs(5)).await;
    assert_eq!(v["status"]["state"], "awaiting_accept");
    assert_eq!(v["status"]["target_id"], "123456789");

    h.set_state("connected");
    let v = h.wait_get(&id, "connected", Duration::from_secs(5)).await;
    assert_eq!(v["state"], "connected");
    assert_eq!(v["status"]["state"], "connected");
    for k in ["id", "target_id", "state", "created_at", "idle_expires_in_s", "hard_expires_in_s"] {
        assert!(v.get(k).is_some(), "missing {k} in {v}");
    }
    assert!((590.0..=600.0).contains(&v["idle_expires_in_s"].as_f64().unwrap()), "{}", v["idle_expires_in_s"]);
    assert!((3590.0..=3600.0).contains(&v["hard_expires_in_s"].as_f64().unwrap()));
    assert!(v["last_action"].is_null());
    assert!(v["disconnect_reason"].is_null());

    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], id);
    assert_eq!(list["sessions"][0]["state"], "connected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screenshot_passthrough_and_renews_lease() {
    // Idle lease 4 s, never renewed since creation (GET does not renew): at ~1.6 s ~2.4 s are
    // left; the screenshot at ~2.9 s brings the lease back to the full 4 s.
    let h = Harness::start(2, &["--idle-lease-ms", "4000"]).await;
    let id = h.create("100000002").await["id"].as_str().unwrap().to_string();
    h.connect(&id).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // Observed through the list, because a GET on the session renews the lease itself.
    let before = h.ok("GET", "/sessions", None).await["sessions"][0].clone();
    let left = before["idle_expires_in_s"].as_f64().unwrap();
    assert!(left > 1.0 && left < 3.5, "{}", left);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let shot = h
        .ok("POST", &format!("/sessions/{id}/screenshot"), Some(&json!({"max_width": 320, "format": "png"})))
        .await;
    assert_eq!(shot["type"], "screenshot");
    assert_eq!(shot["format"], "png");
    assert_eq!(shot["data"], "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==");
    assert!(shot.get("width").is_some());
    let after = h.ok("GET", "/sessions", None).await["sessions"][0].clone();
    assert!(after["idle_expires_in_s"].as_f64().unwrap() > 3.5, "{}", after["idle_expires_in_s"]);
    // No body: defaults.
    let shot = h.ok("POST", &format!("/sessions/{id}/screenshot"), None).await;
    assert_eq!(shot["format"], "jpeg");
    let (status, _) = h.http("POST", &format!("/sessions/{id}/screenshot"), Some(&json!({"format": "gif"})), Some(common::TOKEN)).await;
    assert_eq!(status, 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_passthrough_records_last_action() {
    let h = Harness::start(3, &[]).await;
    let id = h.create("100000003").await["id"].as_str().unwrap().to_string();
    h.connect(&id).await;
    let before = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert!(before["last_action"].is_null() && before["last_action_at"].is_null());

    let reply = h
        .ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 10, "y": 20})))
        .await;
    assert_eq!(reply, json!({"type": "ok"}));
    let after = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(after["last_action"], "click");
    assert!(after["last_action_at"].as_str().unwrap().ends_with('Z'));

    // Only the type is recorded, never the typed text.
    let reply = h
        .ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "type", "text": "hunter2"})))
        .await;
    assert_eq!(reply, json!({"type": "ok"}));
    let after = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(after["last_action"], "type");
    assert!(!after.to_string().contains("hunter2"));
    let release = h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "release_all"}))).await;
    assert_eq!(release, json!({"type": "ok"}));

    for bad in [json!({"type": "status"}), json!({"type": "screenshot"}), json!({"type": "reboot"}), json!({"x": 1}), json!("[1]")] {
        let (status, _) = h.http("POST", &format!("/sessions/{id}/input"), Some(&bad), Some(common::TOKEN)).await;
        assert_eq!(status, 400, "{bad}");
    }
    let log = h.mock_log().join(",");
    assert!(log.contains(",click,"));
    assert!(!log.contains("status,&") && !log.contains("reboot") && !log.contains("screenshot"), "{log}");
    assert_eq!(log.matches(",click,").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nav_is_forwarded_and_its_reply_returned_as_is() {
    let h = Harness::start(4, &[]).await;
    let id = h.create("100000014").await["id"].as_str().unwrap().to_string();
    h.connect(&id).await;
    for action in ["back", "home", "recent"] {
        let reply = h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "nav", "action": action}))).await;
        assert_eq!(reply, json!({"type": "ok"}), "{action}");
    }
    let log = h.mock_log();
    assert_eq!(log.iter().filter(|l| *l == "nav").count(), 3, "{log:?}");
    // The allow-list in the error text names `nav`; other types are still refused.
    let (status, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "reboot"})), Some(common::TOKEN)).await;
    assert_eq!(status, 400, "{v}");
    assert!(v["error"].as_str().unwrap().contains("is not an input command; allowed: "), "{v}");
    assert!(v["error"].as_str().unwrap().split("allowed: ").nth(1).unwrap().split(", ").any(|t| t == "nav"), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_and_screenshot_rejected_when_not_connected() {
    let h = Harness::start(4, &[]).await;
    let id = h.create("100000004").await["id"].as_str().unwrap().to_string();
    let (status, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 1, "y": 1})), Some(common::TOKEN)).await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(v["state"], "connecting");
    assert!(v["error"].as_str().unwrap().contains("not connected"));
    let (status, v) = h.http("POST", &format!("/sessions/{id}/screenshot"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(v["state"], "connecting");
    // `awaiting_accept` is not connected either.
    h.set_state("awaiting_accept");
    h.wait_get(&id, "awaiting_accept", Duration::from_secs(5)).await;
    let (status, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "keypress", "key": "a"})), Some(common::TOKEN)).await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(v["state"], "awaiting_accept");
    assert!(!h.mock_log().join(",").contains("click"), "nothing must reach the client");
    // Unknown session.
    let (status, _) = h.http("POST", "/sessions/s999/input", Some(&json!({"type": "click"})), Some(common::TOKEN)).await;
    assert_eq!(status, 404);
    let (status, _) = h.http("GET", "/sessions/s999", None, Some(common::TOKEN)).await;
    assert_eq!(status, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_lease_expiry_releases_then_terminates() {
    let h = Harness::start(5, &["--idle-lease-ms", "900", "--hard-cap-ms", "60000"]).await;
    let id = h.create("100000005").await["id"].as_str().unwrap().to_string();
    let v = h.connect(&id).await;
    let pid = v["pid"].as_u64().unwrap() as u32;
    // No calls: list (which does not renew) until the reaper ends it.
    let s = h
        .wait_list(
            &id,
            |s| s["expired"] == "idle" && s["state"] == "disconnected",
            "expire on idle lease",
            Duration::from_secs(6),
        )
        .await;
    assert_eq!(s["state"], "disconnected");
    assert_eq!(s["disconnect_reason"], "lease expired: idle");
    assert!(s["disconnected_at"].is_string());
    assert_eq!(s["idle_expires_in_s"], 0.0);
    h.wait_pid_gone(pid).await;
    let log = h.mock_log();
    assert_eq!(log.last().unwrap(), "release_all", "{log:?}");
    assert_eq!(log.iter().filter(|l| *l == "release_all").count(), 1);
    // Ended sessions stay queryable and cannot take calls.
    let s = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(s["expired"], "idle");
    let (status, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click"})), Some(common::TOKEN)).await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(v["expired"], "idle");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_keep_idle_lease_alive() {
    let h = Harness::start(6, &["--idle-lease-ms", "1500", "--hard-cap-ms", "60000"]).await;
    let id = h.create("100000006").await["id"].as_str().unwrap().to_string();
    h.connect(&id).await;
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "scroll", "x": 0, "y": 1}))).await;
    }
    // 3.2 s of activity on a 1.5 s idle lease: still alive (GET no longer renews).
    let v = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(v["state"], "connected", "{v}");
    assert!(v["expired"].is_null());
    assert!(!h.mock_log().contains(&"release_all".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_cap_expiry_ends_busy_session() {
    let h = Harness::start(7, &["--idle-lease-ms", "10000", "--hard-cap-ms", "1500"]).await;
    let id = h.create("100000007").await["id"].as_str().unwrap().to_string();
    let v = h.connect(&id).await;
    let pid = v["pid"].as_u64().unwrap() as u32;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let v = loop {
        let (status, v) = h.http("POST", &format!("/sessions/{id}/screenshot"), None, Some(common::TOKEN)).await;
        if status == 409 {
            break v;
        }
        assert_eq!(status, 200, "{v}");
        assert!(tokio::time::Instant::now() < deadline, "hard cap never hit");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(v["expired"], "hard", "{v}");
    // `expired` is set the moment the lease ends; the state follows once the child is gone.
    let s = h
        .wait_list(&id, |s| s["expired"] == "hard" && s["state"] == "disconnected", "finish terminating", Duration::from_secs(5))
        .await;
    assert_eq!(s["disconnect_reason"], "lease expired: hard cap");
    assert_eq!(s["hard_expires_in_s"], 0.0);
    h.wait_pid_gone(pid).await;
    assert_eq!(h.mock_log().last().unwrap(), "release_all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_crash_reports_disconnected_and_never_replays() {
    let h = Harness::start(8, &[]).await;
    let id = h.create("100000008").await["id"].as_str().unwrap().to_string();
    let v = h.connect(&id).await;
    let pid = v["pid"].as_u64().unwrap() as u32;
    h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 3, "y": 4}))).await;
    let n_before = h.mock_log().len();
    h.set_state("exit");
    h.wait_pid_gone(pid).await;
    let s = h.wait_list(&id, |s| s["state"] == "disconnected", "report disconnected", Duration::from_secs(5)).await;
    assert_eq!(s["disconnect_reason"], "client process exited (exit status: 3)");
    assert!(s["disconnected_at"].is_string());
    // Facts recorded before the crash are kept.
    assert_eq!(s["last_action"], "click");
    assert!(s["last_action_at"].is_string());
    // Later calls are refused and nothing is replayed to a (re)started client.
    let (status, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 3, "y": 4})), Some(common::TOKEN)).await;
    assert_eq!(status, 409, "{v}");
    let (status, _) = h.http("POST", &format!("/sessions/{id}/screenshot"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 409);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = h.mock_log();
    let after_exit = &log[log.iter().position(|l| l == "EXIT").unwrap()..];
    assert!(after_exit.iter().all(|l| l == "EXIT" || l == "status"), "{after_exit:?}");
    assert!(!log[n_before..].iter().any(|l| l == "click"));
    assert_eq!(log.iter().filter(|l| *l == "click").count(), 1);
    assert!(!pid_exists(pid), "gateway must not restart the client");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_dropped_mid_call_is_not_replayed() {
    let h = Harness::start(9, &[]).await;
    let id = h.create("100000009").await["id"].as_str().unwrap().to_string();
    h.connect(&id).await;
    // The mock closes every WebSocket, and the call is made at once: it either still gets
    // through or fails, but it is never sent twice.
    h.set_state("connected+drop");
    let (status, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "keypress", "key": "x"})), Some(common::TOKEN)).await;
    assert!([200, 409, 502].contains(&status), "{status} {v}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let log = h.mock_log();
    assert!(log.iter().filter(|l| *l == "keypress").count() <= 1, "{log:?}");
    // The gateway reconnects its socket and carries on; the session itself stays connected.
    h.set_state("connected");
    let v = h.wait_get(&id, "connected", Duration::from_secs(5)).await;
    assert_eq!(v["state"], "connected", "{v}");
    assert_eq!(h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click"}))).await, json!({"type": "ok"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_reported_disconnect_is_recorded() {
    let h = Harness::start(10, &[]).await;
    h.set_state("disconnected");
    let id = h.create("100000010").await["id"].as_str().unwrap().to_string();
    let s = h.wait_get(&id, "disconnected", Duration::from_secs(5)).await;
    assert_eq!(s["disconnect_reason"], "mock disconnected");
    assert_eq!(s["status"]["disconnect_reason"], "mock disconnected");
    let (status, _) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click"})), Some(common::TOKEN)).await;
    assert_eq!(status, 409);
    let v = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    assert_eq!(v["state"], "disconnected");
    assert!(!h.mock_log().contains(&"release_all".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_releases_then_terminates() {
    let h = Harness::start(11, &[]).await;
    let id = h.create("100000011").await["id"].as_str().unwrap().to_string();
    let v = h.connect(&id).await;
    let pid = v["pid"].as_u64().unwrap() as u32;
    h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "keydown", "key": "Shift"}))).await;
    let v = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    assert_eq!(v["id"], id);
    assert_eq!(v["state"], "disconnected");
    assert_eq!(v["disconnect_reason"], "closed by DELETE");
    assert!(v["expired"].is_null());
    assert_eq!(v["last_action"], "keydown");
    h.wait_pid_gone(pid).await;
    let log = h.mock_log();
    assert_eq!(log.last().unwrap(), "release_all", "{log:?}");
    let (status, _) = h.http("GET", &format!("/sessions/{id}"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 404);
    let (status, _) = h.http("DELETE", &format!("/sessions/{id}"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 404);
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);
    // Deleting a session that is still connecting simply terminates it. The mock state file
    // is shared, so put it back to `connecting` first.
    h.set_state("connecting");
    let id2 = h.create("100000012").await["id"].as_str().unwrap().to_string();
    let (status, v) = h.http("DELETE", &format!("/sessions/{id2}"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["state"], "disconnected");
    // Only the connected session got a release_all.
    assert_eq!(h.mock_log().iter().filter(|l| *l == "release_all").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kill_closes_every_session() {
    let h = Harness::start(12, &[]).await;
    let a = h.create("100000013").await;
    let b = h.create("100000014").await;
    let c = h.create("100000015").await;
    // The three mocks share one state file, so they all report the same state.
    h.set_state("connected");
    for s in [&a, &b, &c] {
        let id = s["id"].as_str().unwrap();
        h.wait_list(id, |s| s["state"] == "connected", "connect", Duration::from_secs(5)).await;
    }
    let v = h.ok("POST", "/kill", None).await;
    assert_eq!(v, json!({"killed": 3}));
    for s in [&a, &b, &c] {
        h.wait_pid_gone(s["pid"].as_u64().unwrap() as u32).await;
    }
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(h.ok("POST", "/kill", None).await, json!({"killed": 0}));
    for s in [&a, &b] {
        let (status, _) = h.http("GET", &format!("/sessions/{}", s["id"].as_str().unwrap()), None, Some(common::TOKEN)).await;
        assert_eq!(status, 404);
    }
    // All three mocks share one state file, so all were "connected": one release_all each.
    let log = h.mock_log();
    assert_eq!(log.join("\n").matches("release_all").count(), 3, "{log:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bearer_token_required_everywhere() {
    let h = Harness::start(14, &[]).await;
    let cases: [(&str, &str, Option<Value>); 6] = [
        ("GET", "/sessions", None),
        ("POST", "/sessions", Some(json!({"target_id": "100000018"}))),
        ("GET", "/sessions/s1", None),
        ("POST", "/sessions/s1/input", Some(json!({"type": "click"}))),
        ("DELETE", "/sessions/s1", None),
        ("POST", "/kill", None),
    ];
    for (m, p, b) in &cases {
        let (status, v) = h.http(m, p, b.as_ref(), None).await;
        assert_eq!(status, 401, "{m} {p} without token: {v}");
        let (status, _) = h.http(m, p, b.as_ref(), Some("nope")).await;
        assert_eq!(status, 401, "{m} {p} with wrong token");
        let (status, _) = h.http_raw(m, p, b.as_ref().map(|b| b.to_string()).as_deref(), Some(&format!("Basic {}", common::TOKEN))).await;
        assert_eq!(status, 401, "{m} {p} with wrong scheme");
    }
    // Nothing was created by the refused calls.
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);
    // An empty token refuses to start, and so does no token.
    let out = Command::new(common::GATEWAY)
        .args(["--listen", "127.0.0.1:0", "--token", ""])
        .env_remove("RDAI_TOKEN")
        .stdin(Stdio::null())
        .output()
        .expect("run gateway");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("RDAI_TOKEN"));
    let out = Command::new(common::GATEWAY)
        .args(["--listen", "127.0.0.1:0"])
        .env_remove("RDAI_TOKEN")
        .stdin(Stdio::null())
        .output()
        .expect("run gateway");
    assert_eq!(out.status.code(), Some(2), "no token at all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_requests_are_rejected() {
    let h = Harness::start_with(16, &[], false, Some(common::TOKEN)).await;
    let id = h
        .create_full(&json!({"target_id": "100000020", "server": "127.0.0.1:21116"}))
        .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(id, "s1");
    for body in [
        json!({"target_id": "123 456 789"}),
        json!({"target_id": ""}),
        json!({"target_id": "1;rm -rf /"}),
        json!({"target_id": "100000021", "server": "host:"}),
        json!({"target_id": "100000021", "server": "host:port"}),
        json!({"target_id": "100000021", "server": "a b:21116"}),
        json!({}),
        json!([]),
    ] {
        let (status, v) = h.http("POST", "/sessions", Some(&body), Some(common::TOKEN)).await;
        assert_eq!(status, 400, "{body} -> {v}");
    }
    let (status, v) = h.http("POST", "/sessions", Some(&json!({"target_id": "100000021"})), Some(common::TOKEN)).await;
    assert_eq!(status, 400, "{v}");
    let v = h.ok("POST", "/sessions", Some(&json!({"target_id": "100000021", "server": "10.9.8.7:21116"}))).await;
    assert_eq!(v["server"], "10.9.8.7:21116");
    h.ok("POST", "/kill", None).await;
    // A server without a port: the rendezvous port is added (the view and the client's argv agree).
    let v = h.ok("POST", "/sessions", Some(&json!({"target_id": "100000023", "server": "rd.example.com"}))).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["server"], "rd.example.com:21116", "{v}");
    let argv = Harness::argv_of(v["pid"].as_u64().unwrap() as u32);
    assert!(argv.windows(2).any(|w| w == ["-s", "rd.example.com:21116"]), "{argv:?}");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    // Space in a password: it goes to the child on stdin, never into argv.
    let v = h.ok("POST", "/sessions", Some(&json!({"target_id": "100000022", "server": "127.0.0.1:21116", "password": "two words"}))).await;
    assert!(v["pid"].as_u64().unwrap() > 0);
    h.ok("POST", "/kill", None).await;
}

/// The client's stderr is not thrown away: each line reaches the gateway log (RUST_LOG=debug)
/// tagged with the session id, while the session works, and the password does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_stderr_lines_reach_the_gateway_log() {
    const PASSWORD: &str = "pw-SECRET-stderr-9931";
    // Inherited by the gateway and so by every mock it starts; only this test looks at it.
    std::env::set_var("MOCK_STDERR_LINES", "5");
    let h = Harness::start(41, &[]).await;
    let id = h
        .create_full(&json!({"target_id": "100000041", "password": PASSWORD}))
        .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    h.connect(&id).await;
    // Input works while the lines are being forwarded.
    h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 10, "y": 20}))).await;
    // One gateway log line per client line, carrying the session id and the client's text.
    // (Only the pieces are matched: the exact layout around `=` is the formatter's.)
    let tagged = |log: &str, text: &str| {
        let log = &common::plain(log);
        log.lines().any(|l| l.contains(&format!("session={id}")) && l.contains(text) && l.contains("client stderr"))
    };
    let probe = |i: usize| format!(r#"Forwarding message to peer: Some("probe {i}")"#);
    let mut log = String::new();
    for _ in 0..50 {
        log = common::read_log(&h.log_path());
        if tagged(&log, &probe(5)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = std::env::remove_var("MOCK_STDERR_LINES");
    for i in 1..=5 {
        assert!(tagged(&log, &probe(i)), "missing probe {i} in\n{log}");
    }
    // Exactly the five lines the mock wrote, no more.
    assert_eq!(common::plain(&log).lines().filter(|l| l.contains("probe ") && l.contains("client stderr")).count(), 5, "{log}");
    h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = common::read_log(&h.log_path());
    assert!(
        common::plain(&log).lines().any(|l| l.contains(&format!("session={id}")) && l.contains("lines=5") && l.contains("closed")),
        "the reader reports the end:\n{log}"
    );
    assert!(!log.contains(PASSWORD), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_never_in_logs_or_output() {
    let password = "pw-SECRET-81723";
    let key = "srv-key-not-a-secret-41412";
    let mut h = Harness::start(17, &[]).await;
    let id = h
        .create_full(&json!({"target_id": "100000023", "password": password, "key": key}))
        .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    h.connect(&id).await;
    h.ok("POST", &format!("/sessions/{id}/screenshot"), None).await;
    h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "type", "text": "x"}))).await;
    // Everything the API ever returned, including error bodies.
    let mut seen = String::new();
    seen.push_str(&h.ok("GET", &format!("/sessions/{id}"), None).await.to_string());
    seen.push_str(&h.ok("GET", "/sessions", None).await.to_string());
    let (_, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "status"})), Some(common::TOKEN)).await;
    seen.push_str(&v.to_string());
    h.set_state("exit");
    h.wait_list(&id, |s| s["state"] == "disconnected", "crash", Duration::from_secs(5)).await;
    let (_, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click"})), Some(common::TOKEN)).await;
    seen.push_str(&v.to_string());
    let (_, v) = h.http("POST", &format!("/sessions/{id}/screenshot"), None, Some(common::TOKEN)).await;
    seen.push_str(&v.to_string());
    // Deleting the crashed session (the mock still has `exit` as its state) must not leak either.
    let id2 = h.create_full(&json!({"target_id": "100000024", "password": password, "key": key})).await;
    h.ok("DELETE", &format!("/sessions/{}", id2["id"].as_str().unwrap()), None).await;
    assert!(!seen.contains(password), "{seen}");
    assert!(!seen.contains("SECRET"), "{seen}");
    // The server key is a device-level setting, not a secret: it is part of the session view.
    assert!(seen.contains(key), "{seen}");
    let v = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(v["key"], key);

    h.stop();
    let log = common::read_log(&h.log_path());
    assert!(log.contains("session created"), "log capture works: {log}");
    assert!(!log.contains(password), "{log}");
    // The mock's log records command types only.
    assert!(!h.mock_log().join(",").contains(password));
    // That the child got the password on stdin and not in argv is checked in
    // `password_goes_to_the_child_on_stdin_not_argv` below through /proc and the mock's report.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_failure_is_reported_without_secrets() {
    let mut h = Harness::start_with(18, &["--client-command", "/nonexistent/headless-client --id {target_id} -s {server} [-k {key}] --ws-port {ws_port} --ws-bind {ws_bind}"], true, Some(common::TOKEN)).await;
    let (status, v) = h.http("POST", "/sessions", Some(&json!({"target_id": "100000025", "password": "topsecret"})), Some(common::TOKEN)).await;
    assert_eq!(status, 500, "{v}");
    assert!(!v.to_string().contains("topsecret"));
    assert!(v["error"].as_str().unwrap().contains("failed to launch client"));
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);
    h.stop();
    let log = common::read_log(&h.log_path());
    assert!(!log.contains("topsecret"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_death_ends_mock_children() {
    let mut h = Harness::start(19, &[]).await;
    let v = h.create("100000026").await;
    let pid = v["pid"].as_u64().unwrap() as u32;
    assert!(pid_exists(pid));
    h.stop(); // SIGKILL: no destructors run in the gateway
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while pid_exists(pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!pid_exists(pid), "mock outlived the gateway");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_spec_is_passed_in_argv() {
    let h = Harness::start(20, &[]).await;
    let v = h.create_full(&json!({"target_id": "100000027", "password": "two words", "key": "srvkey"})).await;
    let pid = v["pid"].as_u64().unwrap() as u32;
    let argv = Harness::argv_of(pid);
    assert!(!argv.iter().any(|a| a == "-P"), "no -P with a password: {argv:?}");
    assert!(argv.contains(&"--password-stdin".to_string()), "{argv:?}");
    assert!(argv.iter().any(|a| a == "srvkey"), "the key is not a secret: {argv:?}");
    assert_eq!(argv[argv.iter().position(|a| a == "-k").unwrap() + 1], "srvkey");
    assert_eq!(argv[argv.iter().position(|a| a == "--id").unwrap() + 1], "100000027");
    assert_eq!(argv[argv.iter().position(|a| a == "--ws-bind").unwrap() + 1], "127.0.0.1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_does_not_renew_the_lease() {
    // Idle lease 1 s, hard cap far away.
    let h = Harness::start(21, &["--idle-lease-ms", "1000", "--hard-cap-ms", "60000"]).await;
    let id = h.create("100000030").await["id"].as_str().unwrap().to_string();
    let v = h.connect(&id).await;
    let pid = v["pid"].as_u64().unwrap() as u32;
    // Poll `GET /sessions/{id}` for far longer than the idle lease.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2200);
    let mut gets = 0;
    let mut last = Value::Null;
    while tokio::time::Instant::now() < deadline {
        last = h.ok("GET", &format!("/sessions/{id}"), None).await;
        gets += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(gets > 10, "{gets}");
    assert!(last["expired"] == "idle", "reading must not renew: {last}");
    assert_eq!(last["state"], "disconnected");
    assert_eq!(last["disconnect_reason"], "lease expired: idle");
    h.wait_pid_gone(pid).await;
}

/// One mock client started directly (not through a gateway), the way a real client is left behind
/// by a crashed gateway: it keeps running whatever happens to its parent.
struct StandaloneMock(std::process::Child);

impl StandaloneMock {
    fn start(port: u16, envs: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(common::MOCK);
        cmd.args([
            "--id", "555000001", "-s", "127.0.0.1:21119", "--ws-port", &port.to_string(), "--ws-bind", "127.0.0.1",
        ]);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // No --parent-pid: this mock must outlive whatever starts it, like the real client does.
        let child = cmd.spawn().expect("spawn mock");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(std::time::Instant::now() < deadline, "mock never listened on {port}");
            std::thread::sleep(Duration::from_millis(20));
        }
        StandaloneMock(child)
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Wait until the process is gone **and reaped**: it is a child of this test process, so
    /// after a SIGKILL it stays a zombie (visible in /proc) until we call `wait`.
    fn wait_reaped(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self.0.try_wait().expect("wait mock").is_some() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "adopted mock was not terminated");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for StandaloneMock {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_state(path: &std::path::Path, state: &str) {
    std::fs::write(path, state).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_adopts_a_client_left_running() {
    // Range of harness 22 is 23200-23209; the mock listens on 23203 before the gateway starts.
    let dir = std::env::temp_dir().join(format!("rd-mcp-test-22-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state_file = dir.join("mock.state");
    write_state(&state_file, "connecting");
    let mut mock = StandaloneMock::start(23203, &[("MOCK_STATE_FILE", state_file.to_str().unwrap())]);
    let mock_pid = mock.pid();
    let mut h = Harness::start(22, &["--idle-lease-ms", "0", "--hard-cap-ms", "0"]).await;
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1, "exactly the running client is adopted: {list}");
    let v = list["sessions"][0].clone();
    assert_eq!(v["target_id"], "555000001");
    assert_eq!(v["server"], "127.0.0.1:21119");
    assert_eq!(v["pid"].as_u64(), Some(mock_pid as u64), "{v}");
    assert!(v["key"].is_null(), "no key is known for an adopted session: {v}");
    assert_eq!(v["state"], "connecting");
    assert_eq!(v["status"]["target_id"], "555000001");
    assert_eq!(v["id"], "s1", "a new gateway id");
    let id = "s1".to_string();
    // Both bounds are disabled in this gateway; when enabled they start counting at attach time.
    assert!(v["hard_expires_in_s"].as_f64().unwrap() > 1e8, "{v}");
    // Supervised from now on: state changes are seen and input reaches the client.
    write_state(&state_file, "connected");
    let v = h.wait_get(&id, "connected", Duration::from_secs(5)).await;
    assert_eq!(v["pid"].as_u64(), Some(mock_pid as u64));
    let reply = h.ok("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click", "x": 1, "y": 2}))).await;
    assert_eq!(reply, json!({"type": "ok"}));
    // Not connected any more: 409, like for any session.
    // The mock closes its sockets once; the screenshot goes through or fails, never twice.
    write_state(&state_file, "connected+drop");
    let (status, _) = h.http("POST", &format!("/sessions/{id}/screenshot"), None, Some(common::TOKEN)).await;
    assert!([200, 409].contains(&status), "{status}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    // A new session gets the next id and a port that is not the adopted one.
    write_state(&state_file, "connecting");
    let id2 = h.create("100000032").await["id"].as_str().unwrap().to_string();
    assert_eq!(id2, "s2");
    assert_ne!(h.ok("GET", "/sessions/s2", None).await["pid"].as_u64(), Some(mock_pid as u64));
    // The adopted one is driven back to `connected` for the DELETE check.
    write_state(&state_file, "connected");
    h.wait_get(&id, "connected", Duration::from_secs(5)).await;
    let v = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    assert_eq!(v["state"], "disconnected");
    assert_eq!(v["disconnect_reason"], "closed by DELETE");
    assert_eq!(v["target_id"], "555000001");
    mock.wait_reaped();
    let (status, _) = h.http("GET", &format!("/sessions/{id}"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 404);
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1, "the spawned session is untouched: {list}");
    h.stop();
    let log = common::read_log(&h.log_path());
    assert!(log.contains("adopted a client process"), "{log}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// SIGKILL by pid: what happens to a client whose machine or process goes away.
fn kill_pid(pid: u32) {
    let out = Command::new("kill").arg("-9").arg(pid.to_string()).status().expect("kill");
    assert!(out.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopted_client_in_disconnected_state_is_kept_queryable_and_deletable() {
    // Harness 23: 23300-23309.
    let mock = StandaloneMock::start(23305, &[("MOCK_INITIAL_STATE", "disconnected"), ("MOCK_DISCONNECT_REASON", "target went away")]);
    let mock_pid = mock.pid();
    let h = Harness::start(23, &[]).await;
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1, "{list}");
    let v = list["sessions"][0].clone();
    assert_eq!(v["state"], "disconnected");
    assert_eq!(v["disconnect_reason"], "target went away");
    assert_eq!(v["status"]["disconnect_reason"], "target went away");
    let id = v["id"].as_str().unwrap().to_string();
    let (status, v) = h.http("POST", &format!("/sessions/{id}/input"), Some(&json!({"type": "click"})), Some(common::TOKEN)).await;
    assert_eq!(status, 409, "{v}");
    let (status, _) = h.http("POST", &format!("/sessions/{id}/screenshot"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 409);
    // The gateway notices when the adopted process goes away, and keeps the client's own reason.
    kill_pid(mock_pid);
    let s = h
        .wait_list(&id, |s| s["status_error"] == "client process exited", "see the process exit", Duration::from_secs(5))
        .await;
    assert_eq!(s["state"], "disconnected");
    assert_eq!(s["disconnect_reason"], "target went away");
    // Still deletable (the process is already gone: nothing to signal, no error).
    let (status, v) = h.http("DELETE", &format!("/sessions/{id}"), None, Some(common::TOKEN)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["disconnect_reason"], "target went away");
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopted_client_lease_expires_and_kills_it() {
    // Harness 27: 23700-23709. Idle lease 800 ms, no calls at all.
    let mut mock = StandaloneMock::start(23704, &[("MOCK_INITIAL_STATE", "connected")]);
    let h = Harness::start(27, &["--idle-lease-ms", "800", "--hard-cap-ms", "60000"]).await;
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["sessions"][0]["state"], "connected", "{list}");
    let id = list["sessions"][0]["id"].as_str().unwrap().to_string();
    let s = h
        .wait_list(&id, |s| s["expired"] == "idle" && s["state"] == "disconnected", "expire on idle lease", Duration::from_secs(6))
        .await;
    assert_eq!(s["disconnect_reason"], "lease expired: idle");
    assert_eq!(s["target_id"], "555000001");
    mock.wait_reaped();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_ignores_ports_that_are_not_clients() {
    // Harness 24: 23400-23409. 23401: a TCP listener that never speaks. 23402: one that answers
    // with plain HTTP bytes.
    let mute = tokio::net::TcpListener::bind("127.0.0.1:23401").await.unwrap();
    let jabber = tokio::net::TcpListener::bind("127.0.0.1:23402").await.unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = mute.accept().await.unwrap();
            tokio::spawn(async move {
                let _ = s;
                std::future::pending::<()>().await;
            });
        }
    });
    tokio::spawn(async move {
        loop {
            let (mut s, _) = jabber.accept().await.unwrap();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
                let _ = s.shutdown().await;
            });
        }
    });
    let start = std::time::Instant::now();
    let mut h = Harness::start(24, &[]).await;
    // The probes are bounded: the gateway is up quickly (two probes of at most 500 ms each).
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    let list = h.ok("GET", "/sessions", None).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 0, "{list}");
    let id = h.create("100000040").await["id"].as_str().unwrap().to_string();
    h.connect(&id).await;
    let v = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(v["state"], "connected");
    h.stop();
    let log = common::read_log(&h.log_path());
    assert!(!log.contains("adopted a client process"), "{log}");
}

const CONFIG_FILE: &str = r#"
# Every key is optional. Top-level keys first, then the [server] table.
idle_lease_s = 120
hard_cap_s = 1800
ws_port_range = "21500-21509"

[server]
host = "127.0.0.1:21118"
key = "file-key-1"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_file_supplies_defaults_and_cli_wins() {
    let dir = std::env::temp_dir().join(format!("rd-mcp-test-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rd-mcp.toml");
    std::fs::write(&path, CONFIG_FILE).unwrap();
    let config = path.to_str().unwrap();

    // The harness passes its own port range and poll flags on the command line: those win.
    let mut h = Harness::start_with(25, &["--config", config], false, Some(common::TOKEN)).await;
    // Omitting both server and key in the body: the config defaults are used.
    let v = h.create_full(&json!({"target_id": "100000050"})).await;
    assert_eq!(v["server"], "127.0.0.1:21118");
    assert_eq!(v["key"], "file-key-1");
    assert!((119.0..=120.0).contains(&v["idle_expires_in_s"].as_f64().unwrap()), "{}", v["idle_expires_in_s"]);
    assert!((1799.0..=1800.0).contains(&v["hard_expires_in_s"].as_f64().unwrap()), "{}", v["hard_expires_in_s"]);
    let first = v["id"].as_str().unwrap().to_string();
    // Per-session values override the config defaults.
    let v = h.create_full(&json!({"target_id": "100000051", "server": "127.0.0.1:21117", "key": "session-key-2"})).await;
    assert_eq!(v["server"], "127.0.0.1:21117");
    assert_eq!(v["key"], "session-key-2");
    let second = v["id"].as_str().unwrap().to_string();
    // What actually reached the clients, once the gateway has polled them.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut a;
    let mut b;
    loop {
        let list = h.ok("GET", "/sessions", None).await;
        let find = |list: &Value, id: &str| list["sessions"].as_array().unwrap().iter().find(|s| s["id"] == id).unwrap().clone();
        a = find(&list, &first);
        b = find(&list, &second);
        if a["status"]["key"] == "file-key-1" && b["status"]["key"] == "session-key-2" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{a} {b}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(a["status"]["server"], "127.0.0.1:21118");
    assert_eq!(b["status"]["server"], "127.0.0.1:21117");
    h.stop();

    // CLI flags beat the file.
    let h = Harness::start_with(
        26,
        &[
            "--config", config, "--default-server", "127.0.0.1:21116", "--default-key", "cli-key", "--idle-lease-ms", "5000",
        ],
        false,
        Some(common::TOKEN),
    )
    .await;
    let v = h.create_full(&json!({"target_id": "100000052"})).await;
    assert_eq!(v["server"], "127.0.0.1:21116");
    assert_eq!(v["key"], "cli-key");
    assert!((4.0..=5.0).contains(&v["idle_expires_in_s"].as_f64().unwrap()), "{}", v["idle_expires_in_s"]);
    assert!((1799.0..=1800.0).contains(&v["hard_expires_in_s"].as_f64().unwrap()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_goes_to_the_child_on_stdin_not_argv() {
    let password = "stdin-SECRET-dummy-55123 two words";
    let mut h = Harness::start(32, &[]).await;
    h.set_expected_stdin(password);

    // 1. With a password: `--password-stdin` in argv, the password itself nowhere near the process.
    let v = h.create_full(&json!({"target_id": "100000032", "password": password, "key": "k"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let pid = v["pid"].as_u64().unwrap() as u32;
    let argv = Harness::argv_of(pid);
    assert!(argv.contains(&"--password-stdin".to_string()), "{argv:?}");
    assert_eq!(argv.iter().filter(|a| *a == "--password-stdin").count(), 1, "{argv:?}");
    assert!(!argv.iter().any(|a| a == "-P"), "{argv:?}");
    let environ = Harness::environ_of(pid);
    assert!(!environ.windows(password.len()).any(|w| w == password.as_bytes()), "password in the child's environment");
    // The child read exactly `<password>\n` on stdin and then EOF (reported by the mock).
    let s = h.wait_list(&id, |s| s["status"]["stdin_ok"].is_boolean(), "never reported its stdin", Duration::from_secs(5)).await;
    assert_eq!(s["status"]["stdin_bytes"], (password.len() + 1) as u64, "{s}");
    assert_eq!(s["status"]["stdin_ok"], true, "stdin was not exactly <password>\\n: {s}");

    // 2. Consent mode (no password): no flag, stdin is /dev/null (nothing to read).
    let v = h.create_full(&json!({"target_id": "100000033", "key": "k"})).await;
    let id2 = v["id"].as_str().unwrap().to_string();
    let argv = Harness::argv_of(v["pid"].as_u64().unwrap() as u32);
    assert!(!argv.iter().any(|a| a == "--password-stdin" || a == "-P"), "{argv:?}");
    let s = h.wait_list(&id2, |s| s["status"]["stdin_bytes"].is_number(), "no status", Duration::from_secs(5)).await;
    assert_eq!(s["status"]["stdin_bytes"], 0, "{s}");
    h.ok("POST", "/kill", None).await;
    h.stop();

    // 3. A template that names `--password-stdin` itself: the gateway does not add a second one.
    let template = format!(
        "{} --id {{target_id}} [-s {{server}}] --password-stdin [-k {{key}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}} --parent-pid {{gateway_pid}}",
        common::MOCK
    );
    let mut h = Harness::start(33, &["--client-command", &template]).await;
    // The dummy expectation lives in the harness directory, so it is set again for this one.
    h.set_expected_stdin(password);
    let v = h.create_full(&json!({"target_id": "100000034", "password": password})).await;
    let id3 = v["id"].as_str().unwrap().to_string();
    let argv = Harness::argv_of(v["pid"].as_u64().unwrap() as u32);
    assert_eq!(argv.iter().filter(|a| *a == "--password-stdin").count(), 1, "{argv:?}");
    let s = h.wait_list(&id3, |s| s["status"]["stdin_ok"].is_boolean(), "never reported its stdin", Duration::from_secs(5)).await;
    assert_eq!(s["status"]["stdin_ok"], true, "{s}");
    h.stop();
    std::fs::remove_dir_all(&h.dir).unwrap();

    // 4. No password although the template says `--password-stdin`: an empty stdin, no flag added.
    let mut h = Harness::start(34, &["--client-command", &template]).await;
    let v = h.create_full(&json!({"target_id": "100000035"})).await;
    let id4 = v["id"].as_str().unwrap().to_string();
    let s = h.wait_list(&id4, |s| s["status"]["stdin_bytes"].is_number(), "no status", Duration::from_secs(5)).await;
    assert_eq!(s["status"]["stdin_bytes"], 0, "{s}");
    h.stop();
    std::fs::remove_dir_all(&h.dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn template_naming_the_password_is_refused_at_start() {
    // On the command line ...
    let template = format!("{} --id {{target_id}} -s {{server}} [-P {{password}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}}", common::MOCK);
    let out = Command::new(common::GATEWAY)
        .args(["--listen", "127.0.0.1:0", "--client-command", &template])
        .env("RDAI_TOKEN", common::TOKEN)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .expect("run gateway");
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("{password}") && err.contains("--password-stdin") && err.contains("--client-command"), "{err}");
    assert!(!out.stdout.starts_with(b"LISTENING"), "the gateway must not start");

    // ... and from the --config file (HTTP mode and MCP mode alike: both go through Config::load).
    let dir = std::env::temp_dir().join(format!("rd-mcp-test-pwcfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rd-mcp.toml");
    std::fs::write(&path, format!("client_command = '{}'\n", template)).unwrap();
    for mode in ["--http", "--mcp"] {
        let out = Command::new(common::GATEWAY)
            .args([mode, "--listen", "127.0.0.1:0", "--config"])
            .arg(&path)
            .env("RDAI_TOKEN", common::TOKEN)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .output()
            .expect("run gateway");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{mode}: {err}");
        assert!(err.contains("{password}") && err.contains("--password-stdin"), "{mode}: {err}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_config_file_refuses_to_start() {
    let dir = std::env::temp_dir().join(format!("rd-mcp-test-badcfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let run = |file: &std::path::Path| {
        let out = Command::new(common::GATEWAY)
            .args(["--listen", "127.0.0.1:0", "--config"])
            .arg(file)
            .env("RDAI_TOKEN", common::TOKEN)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .output()
            .expect("run gateway");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        (out.status.code(), err)
    };
    let missing = dir.join("missing.toml");
    let (code, err) = run(&missing);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--config") && err.contains("missing.toml") && err.contains("cannot read"), "{err}");
    let bad = [
        ("not toml at all [", "cannot parse TOML"),
        ("idle_lease_s = \"five\"", "cannot parse TOML"),
        ("idle_lease = 5", "unknown field"),
        ("[server]\nhost = \"host:\"\n", "[server] host"),
        ("[server]\nkey = 5\n", "cannot parse TOML"),
        ("[server]\npassword = \"x\"\n", "unknown field"),
        ("token = \"x\"\n", "unknown field"),
        ("ws_port_range = \"9-5\"\n", "ws-port-range"),
        ("bind = \"127.0.0.1:99999\"\n", "cannot parse TOML"),
    ];
    for (i, (text, expect)) in bad.iter().enumerate() {
        let path = dir.join(format!("bad{i}.toml"));
        std::fs::write(&path, text).unwrap();
        let (code, err) = run(&path);
        assert_eq!(code, Some(2), "{text:?}: {err}");
        assert!(err.contains(expect) && err.contains("--config"), "{text:?}: {err}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A session opened by device name: the client gets the stored target, server and key, and the
/// stored password on its stdin; the views never contain the password.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_by_device_name() {
    let (db, key) = common::device_paths(61);
    common::add_device(&db, &key);
    // Lazy: the files exist only because this test put a device there, and a gateway that is
    // never asked for a device creates nothing (see device_store_files_are_created_on_first_use).
    let flags = common::device_flags(&db, &key);
    let refs: Vec<&str> = flags.iter().map(String::as_str).collect();
    let mut h = Harness::start(61, &refs).await;
    // Dummy test data: the mock compares its stdin with it.
    h.set_expected_stdin(common::DEVICE_PASSWORD);

    // device + password, device + target_id: 400 and no session.
    for body in [
        json!({"device": common::DEVICE, "password": "x"}),
        json!({"device": common::DEVICE, "target_id": common::DEVICE_TARGET}),
        json!({"password": "x"}),
    ] {
        let (status, v) = h.http("POST", "/sessions", Some(&body), Some(common::TOKEN)).await;
        assert_eq!(status, 400, "{body}: {v}");
        assert!(v["error"].as_str().unwrap().contains("device"), "{v}");
    }
    assert_eq!(h.ok("GET", "/sessions", None).await["sessions"].as_array().unwrap().len(), 0);

    let v = h.create_full(&json!({"device": common::DEVICE})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["device"], common::DEVICE, "{v}");
    assert_eq!(v["target_id"], common::DEVICE_TARGET);
    assert_eq!(v["server"], common::SERVER);
    assert_eq!(v["key"], common::DEVICE_KEY, "the device's key is used");
    let pid = v["pid"].as_u64().unwrap();
    // The password is in nothing the client exposes: not argv, only its stdin.
    let argv = Harness::argv_of(pid as u32);
    assert!(argv.contains(&"--password-stdin".to_string()), "{argv:?}");
    assert!(!argv.iter().any(|a| a.contains(common::DEVICE_PASSWORD)), "{argv:?}");
    let v = h.connect(&id).await;
    assert_eq!(v["status"]["stdin_ok"], true, "{v}");
    assert_eq!(v["status"]["stdin_bytes"], common::DEVICE_PASSWORD.len() + 1, "{v}");
    assert_eq!(v["status"]["target_id"], common::DEVICE_TARGET);
    assert_eq!(v["status"]["key"], common::DEVICE_KEY);
    assert_eq!(v["device"], common::DEVICE);
    // The serialised views have no password field and no password value, and the log neither.
    for view in [v, h.ok("GET", "/sessions", None).await] {
        let text = view.to_string();
        assert!(!text.contains(common::DEVICE_PASSWORD), "{text}");
        assert!(!text.contains("\"password\""), "{text}");
    }
    let single = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert!(single.as_object().unwrap().keys().all(|k| !k.contains("password")), "{single}");
    assert!(!single["status"].as_object().is_some_and(|o| o.contains_key("password")), "{single}");
    let log = common::read_log(&h.log_path());
    assert!(!log.contains(common::DEVICE_PASSWORD), "password in the gateway log");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    h.stop();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_name_rules_unknown_device_server_override_and_store_errors() {
    let (db, key) = common::device_paths(62);
    common::add_device(&db, &key);
    let flags = common::device_flags(&db, &key);
    let refs: Vec<&str> = flags.iter().map(String::as_str).collect();
    // No --default-server: the device's own server is what is used.
    let mut h = Harness::start_with(62, &refs, false, Some(common::TOKEN)).await;
    h.set_expected_stdin(common::DEVICE_PASSWORD);

    // Unknown device: 404.
    let (status, v) = h.http("POST", "/sessions", Some(&json!({"device": "no-such-device"})), Some(common::TOKEN)).await;
    assert_eq!(status, 404, "{v}");
    assert!(v["error"].as_str().unwrap().contains("no such device"), "{v}");

    // The request may override server and key.
    let v = h.create_full(&json!({"device": common::DEVICE, "server": "127.0.0.1:21117", "key": "session-key-9"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["server"], "127.0.0.1:21117");
    assert_eq!(v["key"], "session-key-9");
    let v = h.connect(&id).await;
    assert_eq!(v["status"]["server"], "127.0.0.1:21117", "{v}");
    assert_eq!(v["status"]["key"], "session-key-9");
    assert_eq!(v["status"]["stdin_ok"], true, "the stored password, whatever the server");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    h.stop();

    // The master key is gone while devices remain: 500, the message names the file and holds no
    // secret, and no new key is written.
    std::fs::remove_file(&key).unwrap();
    let mut h = Harness::start_with(62, &refs, false, Some(common::TOKEN)).await;
    let (status, v) = h.http("POST", "/sessions", Some(&json!({"device": common::DEVICE})), Some(common::TOKEN)).await;
    assert_eq!(status, 500, "{v}");
    let err = v["error"].as_str().unwrap();
    assert!(err.contains("master key file") && err.contains("missing"), "{err}");
    assert!(!err.contains(common::DEVICE_PASSWORD), "{err}");
    assert!(!key.exists(), "no key was generated over existing ciphertext");
    // Without `device` nothing changed: the usual request works and never touches the store.
    let v = h.create_full(&json!({"target_id": "100000062", "server": "127.0.0.1:21116"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert!(v["device"].is_null(), "{v}");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    h.stop();

    // A wrong key: also a store error.
    std::fs::write(&key, [9u8; 32]).unwrap();
    let mut h = Harness::start_with(62, &refs, false, Some(common::TOKEN)).await;
    let (status, v) = h.http("POST", "/sessions", Some(&json!({"device": common::DEVICE})), Some(common::TOKEN)).await;
    assert_eq!(status, 500, "{v}");
    assert!(v["error"].as_str().unwrap().contains("decrypt"), "{v}");
    h.stop();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// A device whose stored server is empty is started the way a stock RustDesk client is: the
/// client's argv carries no server argument at all, so the public rendezvous server (and its
/// key) apply. `--default-server` is not used for it. A device stored as a bare `host` reaches
/// the client as `host:21116`, and the request's `server` still overrides both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_with_an_empty_server_gets_no_server_argument() {
    let (db, key) = common::device_paths(65);
    let store = rd_mcp::devices::Store::open(&db, &key).unwrap();
    let public = rd_mcp::devices::DeviceInput { target_id: "100000065".into(), server: String::new(), key: String::new() };
    store.insert("public-pc", &public, common::DEVICE_PASSWORD).unwrap();
    store.insert("portless-pc", &rd_mcp::devices::DeviceInput { target_id: "100000066".into(), server: "rd.example.com".into(), key: String::new() }, common::DEVICE_PASSWORD).unwrap();
    assert_eq!(store.get("portless-pc").unwrap().server, "rd.example.com:21116", "stored with the port");
    drop(store);
    let flags = common::device_flags(&db, &key);
    // With a --default-server on the gateway: it must not be used for the device.
    let mut extra = vec!["--default-server".to_string(), "198.51.100.7:21116".to_string(), "--default-key".to_string(), "default-key".to_string()];
    extra.extend(flags);
    let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
    let mut h = Harness::start_with(65, &refs, false, Some(common::TOKEN)).await;
    h.set_expected_stdin(common::DEVICE_PASSWORD);

    let v = h.create_full(&json!({"device": "public-pc"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["server"], "", "the view reports the empty server: the public one: {v}");
    let pid = v["pid"].as_u64().unwrap() as u32;
    let argv = Harness::argv_of(pid);
    assert!(!argv.iter().any(|a| a == "-s" || a == "--server"), "{argv:?}");
    assert!(!argv.iter().any(|a| a.contains("198.51.100.7") || a == "default-key"), "{argv:?}");
    assert_eq!(argv.iter().position(|a| a == "--id").and_then(|i| argv.get(i + 1)).map(String::as_str), Some("100000065"), "{argv:?}");
    // No empty value was left behind where the server was, and the password is nowhere in argv.
    assert!(!argv.iter().any(|a| a.is_empty()), "{argv:?}");
    assert!(argv.iter().any(|a| a == "--password-stdin"), "{argv:?}");
    assert!(!argv.iter().any(|a| a.contains(common::DEVICE_PASSWORD)), "{argv:?}");
    let listed = h.ok("GET", &format!("/sessions/{id}"), None).await;
    assert_eq!(listed["server"], "", "{listed}");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;

    // A device stored as a bare host: the client gets it with the port.
    let v = h.create_full(&json!({"device": "portless-pc"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["server"], "rd.example.com:21116", "{v}");
    let argv = Harness::argv_of(v["pid"].as_u64().unwrap() as u32);
    assert!(argv.windows(2).any(|w| w == ["-s", "rd.example.com:21116"]), "{argv:?}");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;

    // The request's server overrides the device's, for an empty device server too.
    for (device, server) in [("public-pc", "127.0.0.1:21118"), ("public-pc", "rd.example.org"), ("portless-pc", "127.0.0.1:21118")] {
        let v = h.create_full(&json!({"device": device, "server": server})).await;
        let id = v["id"].as_str().unwrap().to_string();
        let want = if server.contains(':') { server } else { "rd.example.org:21116" };
        assert_eq!(v["server"], want, "{v}");
        let argv = Harness::argv_of(v["pid"].as_u64().unwrap() as u32);
        assert!(argv.windows(2).any(|w| w[0] == "-s" && w[1] == want), "{argv:?}");
        let v = h.connect(&id).await;
        assert_eq!(v["status"]["server"], want, "{v}");
        assert_eq!(v["status"]["stdin_ok"], true, "{v}");
        let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    }
    // A bad override is still refused, and so is an empty one (empty = not given: the device's).
    let (status, v) = h.http("POST", "/sessions", Some(&json!({"device": "public-pc", "server": "host:"})), Some(common::TOKEN)).await;
    assert_eq!(status, 400, "{v}");
    let v = h.create_full(&json!({"device": "public-pc", "server": ""})).await;
    assert_eq!(v["server"], "", "{v}");
    assert!(!Harness::argv_of(v["pid"].as_u64().unwrap() as u32).iter().any(|a| a == "-s"));
    h.ok("POST", "/kill", None).await;
    h.stop();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// A custom template with an ungrouped `-s {server}` cannot leave the server out: such a
/// session is refused with a message that says what to change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ungrouped_server_placeholder_is_an_error_for_a_session_without_a_server() {
    let (db, key) = common::device_paths(66);
    let store = rd_mcp::devices::Store::open(&db, &key).unwrap();
    store.insert("public-pc", &rd_mcp::devices::DeviceInput { target_id: "100000067".into(), server: String::new(), key: String::new() }, common::DEVICE_PASSWORD).unwrap();
    drop(store);
    let flags = common::device_flags(&db, &key);
    let template = format!("{} --id {{target_id}} -s {{server}} --ws-port {{ws_port}}", common::MOCK);
    let mut all = vec!["--client-command".to_string(), template];
    all.extend(flags);
    let refs: Vec<&str> = all.iter().map(String::as_str).collect();
    let mut h = Harness::start_with(66, &refs, false, Some(common::TOKEN)).await;
    let (status, v) = h.http("POST", "/sessions", Some(&json!({"device": "public-pc"})), Some(common::TOKEN)).await;
    assert_eq!(status, 500, "{v}");
    let err = v["error"].as_str().unwrap();
    assert!(err.contains("{server}") && err.contains("[ group ]"), "{err}");
    assert_eq!(h.ok("GET", "/sessions", None).await["sessions"].as_array().unwrap().len(), 0);
    h.stop();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_store_files_are_created_on_first_use_only() {
    let (db, key) = common::device_paths(63);
    // The device is added after the gateway has served a request: until then no file exists.
    let flags = common::device_flags(&db, &key);
    let refs: Vec<&str> = flags.iter().map(String::as_str).collect();
    let mut h = Harness::start(63, &refs).await;
    let v = h.create("100000063").await;
    let id = v["id"].as_str().unwrap().to_string();
    assert!(v["device"].is_null(), "{v}");
    assert!(!db.exists() && !key.exists(), "a request without a device must not create the store");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    h.stop();
    // First use: an empty store and its key (0600) appear together, and the unknown device is a 404.
    let mut h = Harness::start(63, &refs).await;
    let (status, _) = h.http("POST", "/sessions", Some(&json!({"device": "nothing-yet"})), Some(common::TOKEN)).await;
    assert_eq!(status, 404);
    assert!(db.exists() && key.exists());
    let mode = { use std::os::unix::fs::PermissionsExt; std::fs::metadata(&key).unwrap().permissions().mode() & 0o777 };
    assert_eq!(mode, 0o600);
    h.stop();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_paths_come_from_the_config_file_and_flags() {
    let (db, key) = common::device_paths(64);
    common::add_device(&db, &key);
    // Config file keys `devices_db` / `devices_key` (top level, before [server]).
    let cfg = db.parent().unwrap().join("rd-mcp.toml");
    let text = format!(
        "devices_db = \"{}\"\ndevices_key = \"{}\"\n[server]\nhost = \"{}\"\n",
        db.display(),
        key.display(),
        common::SERVER
    );
    std::fs::write(&cfg, &text).unwrap();
    let mut h = Harness::start(64, &["--config", cfg.to_str().unwrap()]).await;
    h.set_expected_stdin(common::DEVICE_PASSWORD);
    let v = h.create_full(&json!({"device": common::DEVICE})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["device"], common::DEVICE, "{v}");
    let v = h.connect(&id).await;
    assert_eq!(v["status"]["stdin_ok"], true, "{v}");
    let _ = h.ok("DELETE", &format!("/sessions/{id}"), None).await;
    h.stop();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// The repository ignores the store's files, and only those names.
#[test]
fn gitignore_covers_the_device_store_files() {
    // The repository root is the parent of `gateway/`. A build copy that is not inside the
    // repository (no `.gitignore` there) names it through `RD_MCP_REPO_ROOT`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let root = match std::env::var_os("RD_MCP_REPO_ROOT") {
        Some(r) => PathBuf::from(r),
        None if root.join(".gitignore").exists() => root,
        None => panic!("the repository's .gitignore is not at {}: set RD_MCP_REPO_ROOT", root.display()),
    };
    let text = std::fs::read_to_string(root.join(".gitignore")).expect("the repository's .gitignore");
    for entry in ["devices.db", "devices.db-*", "devices.key"] {
        assert!(text.lines().any(|l| l.trim() == entry), "{entry} missing from .gitignore");
    }
    assert!(!text.lines().any(|l| l.trim() == "*.key"), "*.key is too broad");
}
