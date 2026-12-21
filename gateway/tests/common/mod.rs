//! Shared harness for the integration tests: launches the gateway binary with the mock client.
#![allow(dead_code)]

use std::io::BufRead;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

pub const GATEWAY: &str = env!("CARGO_BIN_EXE_rd-mcp");
pub const MOCK: &str = env!("CARGO_BIN_EXE_mock_headless_client");

pub const TOKEN: &str = "test-token-5f1c9e";
/// Never a real server: the mock only echoes it.
pub const SERVER: &str = "127.0.0.1:21116";

pub struct Harness {
    pub gateway: Child,
    pub dir: PathBuf,
    pub addr: SocketAddr,
    pub state_file: PathBuf,
    pub mock_log: PathBuf,
}

impl Harness {
    /// Start a gateway with the mock client as `--client-command`.
    /// `n` picks a private WebSocket port range so tests can run in parallel.
    pub async fn start(n: u16, extra: &[&str]) -> Self {
        Self::start_with(n, extra, true, Some(TOKEN)).await
    }

    pub async fn start_with(n: u16, extra: &[&str], default_server: bool, token: Option<&str>) -> Self {
        Self::launch_with_env(Path::new(GATEWAY), true, n, extra, default_server, token, &[]).await
    }

    pub async fn start_with_env(n: u16, extra: &[&str], env_vars: &[(&str, &str)]) -> Self {
        Self::launch_with_env(Path::new(GATEWAY), true, n, extra, true, Some(TOKEN), env_vars).await
    }

    /// `launch` with the usual gateway binary; `mock_command = false` leaves `--client-command`
    /// to the gateway's own default.
    pub async fn launch(exe: &Path, mock_command: bool, n: u16, extra: &[&str], default_server: bool, token: Option<&str>) -> Self {
        Self::launch_with_env(exe, mock_command, n, extra, default_server, token, &[]).await
    }

    pub async fn launch_with_env(
        exe: &Path,
        mock_command: bool,
        n: u16,
        extra: &[&str],
        default_server: bool,
        token: Option<&str>,
        env_vars: &[(&str, &str)],
    ) -> Self {
        let dir = std::env::temp_dir().join(format!("rd-mcp-test-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let state_file = dir.join("mock.state");
        let mock_log = dir.join("mock.log");
        std::fs::write(&state_file, "connecting").unwrap();
        std::fs::write(&mock_log, "").unwrap();
        let log_path = dir.join("gateway.log");
        let log = std::fs::File::create(&log_path).unwrap();

        // `{password}` is deliberately absent: a template naming it is refused at start.
        let command = format!(
            "{MOCK} --id {{target_id}} [-s {{server}}] [-k {{key}}] --ws-port {{ws_port}} --ws-bind {{ws_bind}} --parent-pid {{gateway_pid}}"
        );
        let mut cmd = Command::new(exe);
        let mut base = vec![
            "--listen".to_string(), "127.0.0.1:0".to_string(),
        ];
        if mock_command && !extra.contains(&"--client-command") {
            base.extend(["--client-command".to_string(), command.clone()]);
        }
        let base_refs: Vec<&str> = base.iter().map(String::as_str).collect();
        cmd.args(base_refs).args([
            "--ws-port-range", &format!("{}-{}", 21000 + n * 100, 21009 + n * 100),
            "--poll-connecting-ms", "100",
            "--poll-connected-ms", "100",
        ]);
        if default_server {
            cmd.args(["--default-server", SERVER]);
        }
        cmd.args(extra);
        cmd.env("RUST_LOG", "debug").env("MOCK_STATE_FILE", &state_file).env("MOCK_LOG_FILE", &mock_log);
        for (k, v) in env_vars {
            cmd.env(k, v);
        }
        // The mock compares its stdin with this file (dummy data a test writes) and reports the result.
        cmd.env("MOCK_EXPECTED_STDIN_FILE", dir.join("stdin.expected"));
        if let Some(t) = token {
            cmd.env("RDAI_TOKEN", t);
        } else {
            cmd.env_remove("RDAI_TOKEN");
        }
        cmd.stdin(Stdio::null()).stderr(Stdio::from(log)).stdout(Stdio::piped());
        // `ETXTBSY` for a moment after the binary was written (a test copies it): retry briefly.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut gateway = loop {
            match cmd.spawn() {
                Ok(c) => break c,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("spawn gateway: {e}"),
            }
        };
        let stdout = gateway.stdout.take().unwrap();
        let mut first = String::new();
        {
            let mut reader = std::io::BufReader::new(stdout);
            reader.read_line(&mut first).expect("gateway stdout");
        }
        let addr: SocketAddr = first
            .trim()
            .strip_prefix("LISTENING ")
            .and_then(|a| a.parse().ok())
            .unwrap_or_else(|| panic!("unexpected gateway output: {first:?}; log: {}", read_log(&log_path)));
        Harness {
            gateway,
            dir,
            addr,
            state_file,
            mock_log,
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.join("gateway.log")
    }

    /// Replace the mock's state atomically (write a sibling, rename over).
    pub fn set_state(&self, state: &str) {
        let tmp = self.state_file.with_extension("tmp");
        std::fs::write(&tmp, state).unwrap();
        std::fs::rename(&tmp, &self.state_file).unwrap();
    }

    /// The dummy data the next mock children expect on their stdin (`<password>\n`).
    pub fn set_expected_stdin(&self, password: &str) {
        std::fs::write(self.dir.join("stdin.expected"), format!("{password}\n")).unwrap();
    }

    /// argv of a live process (`/proc` on Linux, `ps` on macOS).
    pub fn argv_of(pid: u32) -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
                .unwrap()
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let out = Command::new("ps")
                .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .map(str::to_string)
                .collect()
        }
    }

    /// Raw environment bytes of a live process (`/proc` on Linux, `ps eww` on macOS).
    pub fn environ_of(pid: u32) -> Vec<u8> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read(format!("/proc/{pid}/environ")).unwrap()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let out = Command::new("ps")
                .args(["eww", "-o", "command=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            out.stdout
        }
    }

    /// Whether a live (non-zombie) process with `pid` exists.
    pub fn pid_exists(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            Path::new(&format!("/proc/{pid}")).exists()
        }
        #[cfg(not(target_os = "linux"))]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            unsafe { kill(pid as i32, 0) == 0 }
        }
    }

    pub fn mock_log(&self) -> Vec<String> {
        std::fs::read_to_string(&self.mock_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// One HTTP/1.1 request with `Connection: close`. `token == None` sends no Authorization header.
    pub async fn http(&self, method: &str, path: &str, body: Option<&Value>, token: Option<&str>) -> (u16, Value) {
        self.http_raw(method, path, body.map(|b| b.to_string()).as_deref(), token.map(|t| format!("Bearer {t}")).as_deref()).await
    }

    pub async fn http_raw(&self, method: &str, path: &str, body: Option<&str>, auth: Option<&str>) -> (u16, Value) {
        let mut stream = tokio::net::TcpStream::connect(self.addr).await.expect("connect gateway");
        let body = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(a) = auth {
            req.push_str(&format!("Authorization: {a}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(body);
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _ = stream.read_to_end(&mut buf).await;
        let text = String::from_utf8_lossy(&buf).to_string();
        let (head, payload) = text.split_once("\r\n\r\n").expect("http response");
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("bad status line: {head}"));
        let value = serde_json::from_str(payload)
            .unwrap_or_else(|_| json!({"_raw": payload.to_string()}));
        (status, value)
    }

    /// A request that must succeed (2xx); returns the body.
    pub async fn ok(&self, method: &str, path: &str, body: Option<&Value>) -> Value {
        let (status, v) = self.http(method, path, body, Some(TOKEN)).await;
        assert!(status < 300, "{method} {path} -> {status}: {v}");
        v
    }

    pub async fn create(&self, target: &str) -> Value {
        self.ok("POST", "/sessions", Some(&json!({"target_id": target, "password": "pw", "key": "k"}))).await
    }

    pub async fn create_full(&self, body: &Value) -> Value {
        self.ok("POST", "/sessions", Some(body)).await
    }

    /// Drive the mock to `connected` (through `awaiting_accept`) and wait for the gateway to see it.
    pub async fn connect(&self, id: &str) -> Value {
        self.set_state("awaiting_accept");
        self.wait_get(id, "awaiting_accept", Duration::from_secs(5)).await;
        self.set_state("connected");
        self.wait_get(id, "connected", Duration::from_secs(5)).await
    }

    /// Poll `GET /sessions/{id}` (which does not renew the lease) until `state` matches.
    pub async fn wait_get(&self, id: &str, state: &str, timeout: Duration) -> Value {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let v = self.ok("GET", &format!("/sessions/{id}"), None).await;
            if v["state"] == state {
                return v;
            }
            assert!(tokio::time::Instant::now() < deadline, "session {id} never reached {state}: {v}");
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    /// Poll `GET /sessions` (which does not renew anything) until the entry matches.
    pub async fn wait_list(&self, id: &str, pred: impl Fn(&Value) -> bool, what: &str, timeout: Duration) -> Value {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let v = self.ok("GET", "/sessions", None).await;
            if let Some(s) = v["sessions"].as_array().and_then(|a| a.iter().find(|s| s["id"] == id)) {
                if pred(s) {
                    return s.clone();
                }
            }
            assert!(tokio::time::Instant::now() < deadline, "session {id} never {what}: {v}");
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    /// Wait until the process no longer exists (the gateway reaped it).
    pub async fn wait_pid_gone(&self, pid: u32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while Self::pid_exists(pid) {
            assert!(tokio::time::Instant::now() < deadline, "pid {pid} still running");
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    pub fn stop(&mut self) {
        let _ = self.gateway.kill();
        let _ = self.gateway.wait();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Dummy test data of a device-store device (never a real password).
pub const DEVICE: &str = "test-device";
pub const DEVICE_PASSWORD: &str = "dummy-device-pw-7c2e";
pub const DEVICE_TARGET: &str = "400000001";
pub const DEVICE_KEY: &str = "device-server-key";

/// Paths for a device store private to this test (`n` keeps tests apart), not yet created.
pub fn device_paths(n: u16) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("rd-mcp-devices-{n}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    (dir.join("devices.db"), dir.join("devices.key"))
}

/// The `--devices-db` / `--devices-key` flags for these paths.
pub fn device_flags(db: &Path, key: &Path) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(p) = db.to_str() {
        v.push("--devices-db".to_string());
        v.push(p.to_string());
    }
    if let Some(p) = key.to_str() {
        v.push("--devices-key".to_string());
        v.push(p.to_string());
    }
    v
}

/// Put one device into the store (the gateway's own library code, in-process): the target above,
/// `SERVER` as its server, `DEVICE_KEY` as its key and the dummy password.
pub fn add_device(db: &Path, key: &Path) {
    let store = rd_mcp::devices::Store::open(db, key).expect("open the device store");
    store
        .insert(
            DEVICE,
            &rd_mcp::devices::DeviceInput { target_id: DEVICE_TARGET.into(), server: SERVER.into(), key: DEVICE_KEY.into() },
            DEVICE_PASSWORD,
        )
        .expect("insert the device");
}

/// The log without its ANSI colour codes (the gateway colours its output when stderr is a file).
pub fn plain(log: &str) -> String {
    let mut out = String::with_capacity(log.len());
    let mut chars = log.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}
