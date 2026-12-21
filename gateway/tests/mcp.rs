//! MCP stdio mode: the real `rd-mcp --mcp` binary driven over its stdin/stdout with the
//! mock headless client. No real client binary, no remote target, no loopback HTTP.

mod common;

use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// The 1x1 PNG the mock answers every screenshot with.
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const TOOLS: [&str; 21] = [
    "click_mark",
    "click_text",
    "clipboard",
    "close_session",
    "connect",
    "file_transfer",
    "find_text",
    "input",
    "kill_all",
    "list_devices",
    "list_sessions",
    "reconnect",
    "recording",
    "screenshot",
    "session_history",
    "session_status",
    "switch_display",
    "system_action",
    "terminal",
    "wait_for_condition",
    "wait_for_screen_change",
];
const PASSWORD: &str = "pw-mcp-secret";
const KEY: &str = "mcp-server-key";

struct Mcp {
    gateway: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    dir: std::path::PathBuf,
    state_file: std::path::PathBuf,
    mock_log: std::path::PathBuf,
    next_id: u64,
}

impl Mcp {
    /// Start `rd-mcp --mcp` with the mock client, no token, and finish `initialize`.
    /// `n` picks a private WebSocket port range so tests can run in parallel.
    async fn start(n: u16, extra: &[&str], env: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("rd-mcp-mcp-test-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut args = vec![
            "--ws-port-range".to_string(),
            format!("{}-{}", 26000 + n * 100, 26009 + n * 100),
            "--poll-connecting-ms".to_string(),
            "100".to_string(),
            "--default-server".to_string(),
            common::SERVER.to_string(),
        ];
        args.extend(extra.iter().map(|a| a.to_string()));
        Self::spawn(&dir, &args, env).await
    }

    /// The mock's `--client-command` every test uses.
    fn command() -> String {
        format!(
            "{} --id {{target_id}} [-s {{server}}] [-k {{key}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}} --parent-pid {{gateway_pid}}",
            common::MOCK
        )
    }

    /// Spawn `rd-mcp --mcp` with the given extra flags in a fresh `dir` and finish `initialize`.
    async fn spawn(dir: &std::path::Path, args: &[String], env: &[(&str, &str)]) -> Self {
        let state_file = dir.join("mock.state");
        let mock_log = dir.join("mock.log");
        std::fs::write(&state_file, "connecting").unwrap();
        std::fs::write(&mock_log, "").unwrap();
        let log = std::fs::File::create(dir.join("gateway.log")).unwrap();
        let command = Self::command();
        let mut cmd = Command::new(common::GATEWAY);
        cmd.arg("--mcp")
            .args(["--client-command", &command])
            .args(args)
            .env("RUST_LOG", "debug")
            .env("MOCK_STATE_FILE", &state_file)
            .env("MOCK_LOG_FILE", &mock_log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log))
            .kill_on_drop(true);
        cmd.env_remove("RDAI_TOKEN");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut gateway = cmd.spawn().expect("spawn gateway --mcp");
        let stdin = gateway.stdin.take();
        let stdout = BufReader::new(gateway.stdout.take().unwrap());
        let mut m = Mcp { gateway, stdin, stdout, dir: dir.to_path_buf(), state_file, mock_log, next_id: 0 };
        let init = m
            .request(
                "initialize",
                json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
            )
            .await;
        assert_eq!(init["serverInfo"]["name"], "rd-mcp", "{init}");
        assert_eq!(init["capabilities"]["tools"], json!({}), "{init}");
        m.notify("notifications/initialized").await;
        m
    }

    async fn send(&mut self, v: &Value) {
        self.stdin.as_mut().unwrap().write_all(v.to_string().as_bytes()).await.unwrap();
        self.stdin.as_mut().unwrap().write_all(b"\n").await.unwrap();
        self.stdin.as_mut().unwrap().flush().await.unwrap();
    }

    /// One line of stdout. It must be a JSON-RPC frame: nothing else may ever reach stdout.
    async fn line(&mut self) -> Value {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(15), self.stdout.read_line(&mut line))
            .await
            .expect("gateway --mcp did not answer in time")
            .expect("gateway stdout");
        assert!(n > 0, "gateway --mcp closed stdout early; log: {}", self.log());
        let v: Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("non-protocol output on stdout: {line:?} ({e}); log: {}", self.log()));
        assert_eq!(v["jsonrpc"], "2.0", "{v}");
        v
    }

    async fn notify(&mut self, method: &str) {
        self.send(&json!({"jsonrpc": "2.0", "method": method})).await;
    }

    /// A request; returns the `result`. Tool failures are results with `isError`, not protocol errors.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await;
        let v = self.line().await;
        assert_eq!(v["id"], id, "{v}");
        assert!(v.get("result").is_some(), "{method}: {v}; log: {}", self.log());
        v["result"].clone()
    }

    /// A tool call: the `CallToolResult` (`content`, `isError`).
    async fn call(&mut self, name: &str, arguments: Option<Value>) -> Value {
        let mut params = json!({"name": name});
        if let Some(a) = arguments {
            params["arguments"] = a;
        }
        self.request("tools/call", params).await
    }

    /// `connect` with `wait_s`, with the mock already in state `connected`.
    async fn connect(&mut self, target: &str) -> String {
        self.set_state("connected");
        let r = self
            .call(
                "connect",
                Some(json!({"target_id": target, "password": PASSWORD, "key": KEY, "wait_s": 5})),
            )
            .await;
        assert_eq!(r["isError"], false, "{r}");
        assert_eq!(r["structuredContent"]["state"], "connected", "{r}");
        r["structuredContent"]["id"].as_str().unwrap().to_string()
    }

    fn set_state(&self, state: &str) {
        let tmp = self.state_file.with_extension("tmp");
        std::fs::write(&tmp, state).unwrap();
        std::fs::rename(&tmp, &self.state_file).unwrap();
    }

    fn mock_log(&self) -> String {
        std::fs::read_to_string(&self.mock_log).unwrap_or_default()
    }

    fn log(&self) -> String {
        common::read_log(&self.dir.join("gateway.log"))
    }

    /// Neither the stderr log nor the mock's command log may contain a secret.
    fn assert_no_secrets(&self) {
        let log = self.log();
        assert!(!log.contains(PASSWORD) && !log.contains(KEY), "secret in gateway log: {log}");
        assert!(!self.mock_log().contains(PASSWORD), "password in mock log");
    }

    /// Close stdin (the MCP client goes away) and wait for the gateway to exit.
    async fn close_stdin(&mut self) -> Option<std::process::ExitStatus> {
        self.stdin.take().unwrap().shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(15), self.gateway.wait()).await.expect("gateway --mcp did not exit on stdin EOF").ok()
    }

    fn stop(&mut self) {
        let _ = self.gateway.start_kill();
        let _ = self.gateway.try_wait();
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        if self.gateway.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

fn pid_exists(pid: u64) -> bool {
    common::Harness::pid_exists(pid as u32)
}

async fn wait_pid_gone(pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_exists(pid) {
        assert!(Instant::now() < deadline, "pid {pid} still running");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// Concatenated text of the text blocks.
fn text(r: &Value) -> String {
    r["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "text")
        .map(|c| c["text"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_and_tool_list() {
    let mut m = Mcp::start(1, &[], &[]).await;
    let list = m.request("tools/list", json!({})).await;
    let mut names: Vec<&str> = list["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, TOOLS, "{list}");
    for t in list["tools"].as_array().unwrap() {
        assert!(!t["description"].as_str().unwrap_or("").is_empty(), "{t}");
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
    }
    let schema = |name: &str| {
        list["tools"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap()["inputSchema"].clone()
    };
    let connect_schema = schema("connect");
    let mut required: Vec<&str> = connect_schema["required"].as_array().map(|a| a.iter().map(|v| v.as_str().unwrap()).collect()).unwrap_or_default();
    required.sort();
    assert_eq!(required, Vec::<&str>::new(), "either target_id or device");
    for k in ["target_id", "device", "password", "key", "server", "wait_s"] {
        assert!(schema("connect")["properties"].get(k).is_some(), "{k}");
    }
    for k in ["id", "max_width", "format"] {
        assert!(schema("screenshot")["properties"].get(k).is_some(), "{k}");
    }
    assert_eq!(schema("input")["required"], json!(["id"]));
    assert!(schema("input")["properties"].get("command").is_some());
    assert!(schema("input")["properties"].get("commands").is_some());
    assert_eq!(schema("kill_all")["properties"], json!({}));
    assert_eq!(schema("list_sessions")["properties"], json!({}));
    assert_eq!(schema("close_session")["required"], json!(["id"]));
    assert_eq!(schema("session_status")["required"], json!(["id"]));
    // `tools/list` output is the only thing on stdout, and the gateway logged to stderr only.
    assert!(m.log().contains("MCP") || m.log().contains("serve"), "no stderr log: {}", m.log());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_list_status_screenshot_input() {
    let mut m = Mcp::start(2, &[], &[]).await;
    let id = m.connect("200000001").await;
    assert!(id.starts_with('s'), "{id}");

    let listed = m.call("list_sessions", None).await;
    let sc = &listed["structuredContent"];
    let sessions = sc["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{listed}");
    let s = &sessions[0];
    assert_eq!(s["id"], id);
    assert_eq!(s["target_id"], "200000001");
    assert_eq!(s["state"], "connected");
    for k in ["idle_expires_in_s", "hard_expires_in_s", "expired", "disconnect_reason"] {
        assert!(s.get(k).is_some(), "missing {k} in {s}");
    }
    assert!(s["disconnect_reason"].is_null());
    assert!((590.0..=600.0).contains(&s["idle_expires_in_s"].as_f64().unwrap()), "{s}");

    let status = m.call("session_status", Some(json!({"id": id}))).await;
    let sc = &status["structuredContent"];
    assert_eq!(sc["state"], "connected");
    assert_eq!(sc["status"]["screen"], json!([640, 480]));
    assert!(sc["last_action"].is_null() && sc["last_action_at"].is_null());
    assert!(sc["disconnect_reason"].is_null());

    let shot = m.call("screenshot", Some(json!({"id": id, "max_width": 320, "format": "png"}))).await;
    assert_eq!(shot["isError"], false, "{shot}");
    let content = shot["content"].as_array().unwrap();
    let image = content.iter().find(|c| c["type"] == "image").expect("image content");
    assert_eq!(image["data"], PNG_1X1);
    assert_eq!(image["mimeType"], "image/png");
    assert_eq!(text(&shot), "width=1 height=1 age_ms=0");
    // What reached the client was the gateway's own screenshot command.
    assert!(m.mock_log().lines().any(|l| l == "screenshot"));

    // Default format: the mock answers `jpeg` (with its fixed PNG bytes); the MIME type follows the client's `format`.
    let shot = m.call("screenshot", Some(json!({"id": id}))).await;
    assert_eq!(shot["content"][0]["mimeType"], "image/jpeg", "{shot}");
    let r = m.call("screenshot", Some(json!({"id": id, "format": "gif"}))).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("format must be jpeg, png, or webp"), "{r}");

    let r = m.call("input", Some(json!({"id": id, "command": {"type": "click", "x": 10, "y": 20}}))).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"type": "ok"}));
    // Only the command type is recorded, never the typed text.
    let r = m.call("input", Some(json!({"id": id, "command": {"type": "type", "text": "hunter2"}}))).await;
    assert_eq!(r["structuredContent"], json!({"type": "ok"}));
    let status = m.call("session_status", Some(json!({"id": id}))).await;
    assert_eq!(status["structuredContent"]["last_action"], "type", "{status}");
    assert!(!status.to_string().contains("hunter2"));
    let release = m.call("input", Some(json!({"id": id, "command": {"type": "release_all"}}))).await;
    assert_eq!(release["structuredContent"], json!({"type": "ok"}));

    // Same allow-list as the HTTP `input` endpoint; nothing forbidden reaches the client.
    for bad in [json!({"type": "status"}), json!({"type": "screenshot"}), json!({"type": "reboot"}), json!({"x": 1}), json!("[1]")] {
        let r = m.call("input", Some(json!({"id": id, "command": bad}))).await;
        assert_eq!(r["isError"], true, "{bad}: {r}");
    }
    let log = m.mock_log();
    assert_eq!(log.matches("click").count(), 1, "{log}");
    assert!(!log.contains("reboot") && log.matches("screenshot").count() == 2, "{log}");

    // No password, no key: not in any result (the mock echoes the key in its `status`), not in the logs.
    for r in [listed, status] {
        let s = r.to_string();
        assert!(!s.contains(PASSWORD) && !s.contains(KEY), "{s}");
        assert!(r["structuredContent"].get("key").is_none());
    }
    m.assert_no_secrets();

    // Unknown session.
    let r = m.call("session_status", Some(json!({"id": "s999"}))).await;
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("session s999 not found"), "{r}");
    // Bad target id: refused before anything is launched.
    let r = m.call("connect", Some(json!({"target_id": "12 34", "password": PASSWORD}))).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(!r.to_string().contains(PASSWORD), "{r}");
    let listed = m.call("list_sessions", None).await;
    assert_eq!(listed["structuredContent"]["sessions"].as_array().unwrap().len(), 1);
    m.assert_no_secrets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_returns_at_once_without_wait() {
    let mut m = Mcp::start(3, &[], &[]).await;
    let t0 = Instant::now();
    let r = m.call("connect", Some(json!({"target_id": "200000003", "password": PASSWORD, "key": KEY}))).await;
    assert!(t0.elapsed() < Duration::from_secs(3), "connect without wait_s blocked");
    assert_eq!(r["structuredContent"], json!({"id": "s1", "state": "connecting"}), "{r}");
    // `wait_s` runs out while the target is still connecting.
    let t0 = Instant::now();
    let r = m.call("connect", Some(json!({"target_id": "200000003", "key": KEY, "wait_s": 1}))).await;
    assert!(t0.elapsed() >= Duration::from_millis(900), "{:?}", t0.elapsed());
    assert_eq!(r["structuredContent"]["state"], "connecting", "{r}");
    // Consent mode (no password) still carries the key.
    m.set_state("awaiting_accept");
    let r = m.call("connect", Some(json!({"target_id": "200000003", "key": KEY, "wait_s": 5}))).await;
    assert_eq!(r["structuredContent"]["state"], "awaiting_accept", "{r}");
    // The key reaches the mock, but it is not echoed to the MCP client (the mock's `status` carries it).
    assert!(!m.call("session_status", Some(json!({"id": "s3"}))).await.to_string().contains(KEY));
    m.assert_no_secrets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nav_is_forwarded_and_its_reply_returned_as_is() {
    let mut m = Mcp::start(4, &[], &[]).await;
    let id = m.connect("200000014").await;
    for action in ["back", "home", "recent"] {
        let r = m.call("input", Some(json!({"id": &id, "command": {"type": "nav", "action": action}}))).await;
        assert_eq!(r["isError"], false, "{action}: {r}");
        assert_eq!(r["structuredContent"], json!({"type": "ok"}), "{action}: {r}");
    }
    assert_eq!(m.mock_log().lines().filter(|l| *l == "nav").count(), 3, "{}", m.mock_log());
    // Same allow-list as the HTTP endpoint: the error names `nav` among the allowed types.
    let r = m.call("input", Some(json!({"id": &id, "command": {"type": "reboot"}}))).await;
    assert_eq!(r["isError"], true, "{r}");
    let t = text(&r);
    assert!(t.contains("is not an input command; allowed: ") && t.split("allowed: ").nth(1).unwrap().split(", ").any(|x| x.trim() == "nav"), "{t}");
    assert!(!m.mock_log().lines().any(|l| l == "reboot"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_rejected_when_not_connected() {
    let mut m = Mcp::start(14, &[], &[]).await;
    // Still connecting.
    let id = m.connect_no_wait("200000004").await;
    let r = m.call("input", Some(json!({"id": &id, "command": {"type": "click", "x": 1, "y": 1}}))).await;
    assert_eq!(r["isError"], true, "{r}");
    let t = text(&r);
    assert!(t.contains("not connected") && t.contains("state=connecting"), "{t}");
    let shot = m.call("screenshot", Some(json!({"id": &id}))).await;
    assert_eq!(shot["isError"], true, "{shot}");
    assert!(text(&shot).contains("state=connecting"), "{shot}");
    assert!(!shot["content"].as_array().unwrap().iter().any(|c| c["type"] == "image"));
    assert!(!m.mock_log().contains("click"), "input reached the client while not connected");

    // Disconnected by the client: the reason is in the error text.
    m.set_state("disconnected");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = m.call("input", Some(json!({"id": &id, "command": {"type": "click"}}))).await;
        let t = text(&r);
        if t.contains("state=disconnected") {
            assert!(t.contains("disconnect_reason=mock disconnected"), "{t}");
            assert!(t.contains("client_disconnect_reason=mock disconnected"), "{t}");
            break;
        }
        assert!(Instant::now() < deadline, "never disconnected: {t}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!m.mock_log().contains("click"));
    let status = m.call("session_status", Some(json!({"id": &id}))).await;
    assert_eq!(status["structuredContent"]["disconnect_reason"], "mock disconnected");
}

impl Mcp {
    async fn connect_no_wait(&mut self, target: &str) -> String {
        let r = self.call("connect", Some(json!({"target_id": target, "password": PASSWORD}))).await;
        assert_eq!(r["isError"], false, "{r}");
        r["structuredContent"]["id"].as_str().unwrap().to_string()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screenshot_retries_no_frame_then_reports_it() {
    // Two "No frame yet" answers: the third attempt succeeds, at least 2 s later.
    let mut m = Mcp::start(5, &[], &[("MOCK_NO_FRAME_FIRST", "2")]).await;
    let id = m.connect("200000005").await;
    let t0 = Instant::now();
    let shot = m.call("screenshot", Some(json!({"id": &id, "format": "png"}))).await;
    assert!(t0.elapsed() >= Duration::from_millis(1900), "{:?}", t0.elapsed());
    assert_eq!(shot["isError"], false, "{shot}");
    assert_eq!(shot["content"][0]["data"], PNG_1X1);
    assert_eq!(m.mock_log().matches("screenshot").count(), 3, "{}", m.mock_log());
    // One more after that is a plain screenshot.
    let shot = m.call("screenshot", Some(json!({"id": &id}))).await;
    assert_eq!(shot["isError"], false, "{shot}");

    // It never clears: three attempts, then the client's error text as a tool error.
    let mut m = Mcp::start(6, &[], &[("MOCK_NO_FRAME_FIRST", "1000")]).await;
    let id = m.connect("200000006").await;
    let t0 = Instant::now();
    let r = m.call("screenshot", Some(json!({"id": &id}))).await;
    assert!(t0.elapsed() >= Duration::from_millis(1900), "{:?}", t0.elapsed());
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("No frame yet"), "{r}");
    assert_eq!(m.mock_log().matches("screenshot").count(), 3, "{}", m.mock_log());
    assert!(r["content"].as_array().unwrap().iter().all(|c| c["type"] == "text"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_session_terminates_the_client() {
    let mut m = Mcp::start(7, &[], &[]).await;
    let id = m.connect("200000007").await;
    let status = m.call("session_status", Some(json!({"id": &id}))).await;
    let pid = status["structuredContent"]["pid"].as_u64().unwrap();
    assert!(pid_exists(pid));
    let r = m.call("close_session", Some(json!({"id": &id}))).await;
    assert_eq!(r["isError"], false, "{r}");
    let sc = &r["structuredContent"];
    assert_eq!(sc["state"], "disconnected");
    assert_eq!(sc["disconnect_reason"], "closed by close_session");
    wait_pid_gone(pid).await;
    assert!(m.mock_log().lines().any(|l| l == "release_all"), "{}", m.mock_log());
    // The entry is gone.
    let listed = m.call("list_sessions", None).await;
    assert_eq!(listed["structuredContent"]["sessions"], json!([]), "{listed}");
    let r = m.call("session_status", Some(json!({"id": &id}))).await;
    assert_eq!(r["isError"], true);
    // A second close is an error, nothing crashes.
    let r = m.call("close_session", Some(json!({"id": &id}))).await;
    assert_eq!(r["isError"], true);
    // The server is still usable.
    let _id = m.connect("200000017").await;
    let killed = m.call("kill_all", None).await;
    assert_eq!(killed["structuredContent"], json!({"killed": 1}), "{killed}");
    let listed = m.call("list_sessions", None).await;
    assert_eq!(listed["structuredContent"]["sessions"], json!([]), "{listed}");
    assert_eq!(m.call("kill_all", None).await["structuredContent"]["killed"], 0);
    m.assert_no_secrets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_stdin_ends_all_children() {
    let mut m = Mcp::start(8, &[], &[]).await;
    let a = m.connect("200000008").await;
    let b = m.connect_no_wait("200000018").await;
    let mut pids = Vec::new();
    for id in [&a, &b] {
        let status = m.call("session_status", Some(json!({"id": id}))).await;
        pids.push(status["structuredContent"]["pid"].as_u64().unwrap());
    }
    assert!(pids.iter().all(|p| pid_exists(*p)));
    // The MCP client goes away.
    let status = m.close_stdin().await.expect("gateway exited");
    assert!(status.success(), "gateway exit status {status}; log: {}", m.log());
    for pid in pids {
        wait_pid_gone(pid).await;
    }
    m.assert_no_secrets();
    // Nothing else was written to stdout after the last reply.
    let mut rest = String::new();
    use tokio::io::AsyncReadExt;
    m.stdout.read_to_string(&mut rest).await.unwrap();
    assert!(rest.trim().is_empty(), "{rest}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_and_http_are_mutually_exclusive() {
    for args in [vec!["--mcp", "--http"], vec!["--mcp", "--http", "--listen", "127.0.0.1:0"]] {
        let out = Command::new(common::GATEWAY)
            .args(&args)
            .env("RDAI_TOKEN", common::TOKEN)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"), "{:?}", out.stderr);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_file_applies_in_mcp_mode() {
    // No `--default-server` / `--default-key` on the command line: both come from the file.
    let dir = std::env::temp_dir().join(format!("rd-mcp-mcp-test-9-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("gateway.toml");
    std::fs::write(&file, format!("[server]\nhost = \"{}\"\nkey = \"{KEY}\"\n", common::SERVER)).unwrap();
    let args = ["--config".to_string(), file.to_str().unwrap().to_string(), "--ws-port-range".to_string(), "26900-26909".to_string()];
    let mut m = Mcp::spawn(&dir, &args, &[]).await;
    let id = m.connect("200000009").await;
    let status = m.call("session_status", Some(json!({"id": &id}))).await;
    assert_eq!(status["structuredContent"]["server"], common::SERVER, "{status}");
    assert!(status["structuredContent"].get("key").is_none() && status["structuredContent"]["status"].get("key").is_none(), "{status}");
    m.assert_no_secrets();
}

/// Over MCP: a device whose stored server is empty gets no server argument (RustDesk's public
/// server), the view reports an empty `server`, and a bare `host` reaches the client as
/// `host:21116`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_by_device_with_an_empty_server() {
    let (db, key) = common::device_paths(52);
    let store = rd_mcp::devices::Store::open(&db, &key).unwrap();
    store.insert("public-pc", &rd_mcp::devices::DeviceInput { target_id: "200000052".into(), server: String::new(), key: String::new() }, common::DEVICE_PASSWORD).unwrap();
    store.insert("portless-pc", &rd_mcp::devices::DeviceInput { target_id: "200000053".into(), server: "rd.example.com".into(), key: String::new() }, common::DEVICE_PASSWORD).unwrap();
    drop(store);
    std::fs::write(db.parent().unwrap().join("stdin.expected"), format!("{}\n", common::DEVICE_PASSWORD)).unwrap();
    let flags = common::device_flags(&db, &key);
    let refs: Vec<&str> = flags.iter().map(String::as_str).collect();
    // `start` passes a --default-server: it must not be used for the device.
    let mut m = Mcp::start(52, &refs, &[("MOCK_EXPECTED_STDIN_FILE", db.parent().unwrap().join("stdin.expected").to_str().unwrap())]).await;
    let argv_of = |pid: u64| -> Vec<String> {
        common::Harness::argv_of(pid as u32)
    };
    let r = m.call("connect", Some(json!({"device": "public-pc", "wait_s": 1}))).await;
    let sc = &r["structuredContent"];
    let id = sc["id"].as_str().unwrap().to_string();
    // `connect` returns the id and the state; the full view comes from `session_status`.
    let status = m.call("session_status", Some(json!({"id": &id}))).await;
    let sc = &status["structuredContent"];
    assert_eq!(sc["server"], "", "the view reports the empty server: {status}");
    let argv = argv_of(sc["pid"].as_u64().unwrap());
    assert!(!argv.iter().any(|a| a == "-s" || a == "--server" || a == common::SERVER), "{argv:?}");
    assert_eq!(status["structuredContent"]["status"]["stdin_ok"], true, "{status}");
    assert!(!status.to_string().contains(common::DEVICE_PASSWORD));
    let _ = m.call("close_session", Some(json!({"id": &id}))).await;

    let r = m.call("connect", Some(json!({"device": "portless-pc"}))).await;
    let id = r["structuredContent"]["id"].as_str().unwrap().to_string();
    let status = m.call("session_status", Some(json!({"id": &id}))).await;
    let sc = &status["structuredContent"];
    assert_eq!(sc["server"], "rd.example.com:21116", "{status}");
    let argv = argv_of(sc["pid"].as_u64().unwrap());
    assert!(argv.windows(2).any(|w| w[0] == "-s" && w[1] == "rd.example.com:21116"), "{argv:?}");
    let _ = m.call("close_session", Some(json!({"id": &id}))).await;
    // The request's server still overrides (and gets its port).
    let r = m.call("connect", Some(json!({"device": "public-pc", "server": "rd.example.net"}))).await;
    let id = r["structuredContent"]["id"].as_str().unwrap().to_string();
    let status = m.call("session_status", Some(json!({"id": &id}))).await;
    let sc = &status["structuredContent"];
    assert_eq!(sc["server"], "rd.example.net:21116", "{status}");
    let argv = argv_of(sc["pid"].as_u64().unwrap());
    assert!(argv.windows(2).any(|w| w[0] == "-s" && w[1] == "rd.example.net:21116"), "{argv:?}");
    let _ = m.call("close_session", Some(json!({"id": &id}))).await;
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// The device store over MCP: `connect` by device name, the rules, and no password in a view.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_by_device_name() {
    let (db, key) = common::device_paths(51);
    // The mock compares its stdin with this file (dummy test data written by the test).
    std::fs::write(db.parent().unwrap().join("stdin.expected"), format!("{}\n", common::DEVICE_PASSWORD)).unwrap();
    common::add_device(&db, &key);
    let flags = common::device_flags(&db, &key);
    let refs: Vec<&str> = flags.iter().map(String::as_str).collect();
    let mut m = Mcp::start(51, &refs, &[("MOCK_EXPECTED_STDIN_FILE", db.parent().unwrap().join("stdin.expected").to_str().unwrap())]).await;

    // device + password, device + target_id: refused, no session.
    for a in [
        json!({"device": common::DEVICE, "password": "x"}),
        json!({"device": common::DEVICE, "target_id": common::DEVICE_TARGET}),
        json!({}),
    ] {
        let r = m.call("connect", Some(a.clone())).await;
        assert_eq!(r["isError"], true, "{a}: {r}");
        assert!(!r.to_string().contains(common::DEVICE_PASSWORD), "{r}");
    }
    // Unknown device.
    let r = m.call("connect", Some(json!({"device": "no-such-device"}))).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("no such device"), "{r}");

    let id = m.call("connect", Some(json!({"device": common::DEVICE, "wait_s": 1}))).await["structuredContent"]["id"].as_str().unwrap().to_string();
    let status = m.call("session_status", Some(json!({"id": id}))).await;
    let sc = &status["structuredContent"];
    assert_eq!(sc["device"], common::DEVICE, "{status}");
    assert_eq!(sc["target_id"], common::DEVICE_TARGET);
    assert_eq!(sc["server"], common::SERVER);
    // The key is dropped from MCP views, as before; the device name stays.
    assert!(sc.get("key").is_none(), "{status}");
    // What the mock received on its stdin.
    let listed = m.call("list_sessions", None).await;
    let s = &listed["structuredContent"]["sessions"][0];
    assert_eq!(s["status"]["stdin_ok"], true, "{listed}");
    assert_eq!(s["status"]["stdin_bytes"], common::DEVICE_PASSWORD.len() + 1);
    // (MCP views drop every `key`, the session's and the one the client echoes; that the
    // device's key reaches the client is asserted over HTTP in the integration tests.)
    assert!(s.get("key").is_none(), "{listed}");
    assert_eq!(s["device"], common::DEVICE);
    // No view carries the password.
    for text in [status.to_string(), listed.to_string()] {
        assert!(!text.contains(common::DEVICE_PASSWORD), "password in a view");
        assert!(!text.contains("\"password\""), "a password field in a view: {text}");
    }
    let _ = m.call("close_session", Some(json!({"id": id}))).await;
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
