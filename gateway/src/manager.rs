//! Session manager: one client process per session, a supervisor task per session, the lease reaper.
//!
//! A session's client process is either spawned by this gateway or adopted at startup: a client
//! that outlived the previous gateway process is still answering on a port of `--ws-port-range`.

/// Signal number of SIGKILL on Linux.
const SIGKILL: i32 = 9;

// The only libc call the gateway makes, declared here instead of adding a dependency on the
// `libc` crate: terminating a client process that this gateway did not spawn, so it holds no
// `Child` for it.
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

use std::collections::HashMap;
use std::net::TcpListener;
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::{info, warn};

use crate::client::{self, ClientError, Ws};
use crate::config::{expand_command, normalize_server, validate_server, validate_target_id, Config, LaunchSpec, PASSWORD_STDIN_FLAG};
use crate::devices::{self, DeviceError};
use crate::error::ApiError;
use crate::lease::{Expiry, Lease};
use crate::session::{ConnState, SessionInfo};

/// Time the client gets to answer `release_all` before it is terminated anyway.
const RELEASE_TIMEOUT: Duration = Duration::from_millis(1000);
/// Time to establish the loopback WebSocket to the client.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Time for one `status` poll.
const STATUS_TIMEOUT: Duration = Duration::from_millis(2000);
/// Connect + `status` request budget while probing a port of `--ws-port-range` at startup.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// How often an adopted client's process is checked for having exited.
const EXIT_CHECK: Duration = Duration::from_millis(200);
/// Upper bound for terminating a client process after the supervisor acknowledged.
const TERMINATE_WAIT: Duration = Duration::from_secs(8);

/// Commands sent to a session's supervisor task. The task is the only owner of the child process
/// and of the WebSocket, so nothing is ever sent twice.
enum Cmd {
    Request {
        value: Value,
        timeout: Duration,
        reply: oneshot::Sender<Result<Value, ClientError>>,
    },
    Terminate {
        release_first: bool,
        reason: String,
        reply: oneshot::Sender<()>,
    },
}

/// One live session: its record plus the channel to its supervisor.
pub struct Session {
    info: std::sync::Arc<Mutex<SessionInfo>>,
    tx: mpsc::Sender<Cmd>,
}

/// `POST /sessions` body. No `Debug` on purpose: it carries secrets.
#[derive(Deserialize)]
pub struct CreateBody {
    /// Required, unless `device` names one in the device store.
    #[serde(default)]
    pub target_id: Option<String>,
    /// Name of a device in the device store: its target_id, server, key and encrypted password
    /// are used, and the request must not carry `target_id` or `password`. A device whose stored
    /// server is empty is started without one: the client uses RustDesk's public server.
    #[serde(default)]
    pub device: Option<String>,
    pub password: Option<String>,
    pub key: Option<String>,
    /// `host` (= `host:21116`) or `host:port`. Overrides the device's server. Empty = not given.
    pub server: Option<String>,
}

pub struct Manager {
    cfg: Config,
    ws_ports: (u16, u16),
    next_ws_port: AtomicU16,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<String, std::sync::Arc<Session>>>,
}

impl Manager {
    pub fn new(cfg: Config) -> Result<Self, String> {
        let ws_ports = cfg.ws_ports()?;
        Ok(Manager {
            cfg,
            ws_ports,
            next_ws_port: AtomicU16::new(ws_ports.0),
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Pick a free loopback port for a client's WebSocket API. The client binds it right after;
    /// the check only avoids ports we already know are taken.
    fn alloc_ws_port(&self) -> Option<u16> {
        let (lo, hi) = self.ws_ports;
        let span = (hi - lo) as u32 + 1;
        for _ in 0..span {
            let mut p = self.next_ws_port.fetch_add(1, Ordering::Relaxed);
            if p < lo || p > hi {
                self.next_ws_port.store(lo, Ordering::Relaxed);
                p = lo;
            }
            if TcpListener::bind(("127.0.0.1", p)).is_ok() {
                return Some(p);
            }
        }
        None
    }

    /// Launch a client process and start supervising it.
    pub async fn create(&self, body: CreateBody, now: Instant) -> Result<Value, ApiError> {
        // With `device`, the target and the password come from the device store (opened here, on
        // first use). `server` and `key` in the request override the device's; `target_id` and
        // `password` in the request are refused rather than silently ignored.
        let mut device = None;
        let mut password = body.password.clone();
        if let Some(name) = body.device.as_deref() {
            if body.password.is_some() || body.target_id.is_some() {
                return Err(ApiError::bad_request(
                    "device cannot be combined with password or target_id: both come from the device store (server and key may be given to override)",
                ));
            }
            let store = open_store(&self.cfg).map_err(device_error)?;
            let d = store.get(name).map_err(device_error)?;
            password = Some(store.password(&d).map_err(device_error)?.as_str().to_string());
            device = Some(d);
        }
        let target_id = match device.as_ref() {
            Some(d) => d.target_id.clone(),
            None => body
                .target_id
                .clone()
                .ok_or_else(|| ApiError::bad_request("target_id is required (or device, to use the device store)"))?,
        };
        validate_target_id(&target_id).map_err(ApiError::bad_request)?;
        let server = self.resolve_server(body.server.as_deref(), device.as_ref())?;
        // A per-session value overrides the device's and the configured default; none means no key.
        let own_key = body.key.or_else(|| device.as_ref().and_then(|d| (!d.key.is_empty()).then(|| d.key.clone())));
        // `--default-key` belongs with `--default-server`. For a session on RustDesk's public
        // server it is left out, so the client uses the stock public key, as a stock client does.
        let key = own_key.or_else(|| self.cfg.default_key.clone().filter(|_| server.is_some()));
        if let Some(k) = key.as_ref() {
            if k.contains('\0') {
                return Err(ApiError::bad_request("key contains a NUL byte"));
            }
        }
        if let Some(p) = password.as_ref() {
            if p.contains('\0') {
                return Err(ApiError::bad_request("password contains a NUL byte"));
            }
        }
        let ws_port = self
            .alloc_ws_port()
            .ok_or_else(|| ApiError::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, "no free client port in --ws-port-range"))?;
        let ws_bind = "127.0.0.1".to_string();
        let spec = LaunchSpec {
            target_id: &target_id,
            // `None`: no server argument reaches the client, which then uses RustDesk's public one.
            server: server.as_deref(),
            key: key.as_deref(),
            ws_port,
            ws_bind: &ws_bind,
            gateway_pid: std::process::id(),
        };
        // `argv` is never logged or stored. It never carries the password: with one, the child is
        // started with `--password-stdin` and receives `<password>\n` on its stdin.
        let mut argv = expand_command(self.cfg.client_command(), &spec)
            .map_err(|e| ApiError::internal(format!("bad --client-command: {e}")))?;
        let use_stdin = password.is_some();
        if use_stdin && !argv.iter().any(|a| a == PASSWORD_STDIN_FLAG) {
            argv.push(PASSWORD_STDIN_FLAG.to_string());
        }
        let mut child = spawn_client(&argv, use_stdin)
            .await
            .map_err(|e| ApiError::internal(format!("failed to launch client: {e}")))?;
        if let Some(pw) = password.as_deref() {
            send_password_on_stdin(&mut child, pw);
        }
        let id = format!("s{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        if let Some(stderr) = child.stderr.take() {
            relay_stderr(stderr, &id);
        }

        // A disabled bound is set to ten years: far beyond any real session, safe to add to an Instant.
        let ten_years = Duration::from_secs(10 * 365 * 86_400);
        let lease = Lease::new(
            self.cfg.idle_lease().unwrap_or(ten_years),
            self.cfg.hard_cap().unwrap_or(ten_years),
            now,
        );
        let info = std::sync::Arc::new(Mutex::new(SessionInfo {
            id: id.clone(),
            target_id: target_id.clone(),
            // Empty: the client runs on RustDesk's public server (no server argument).
            server: server.clone().unwrap_or_default(),
            key,
            device: device.map(|d| d.name),
            pid: child.id(),
            created_ms: crate::timeutil::now_ms(),
            state: ConnState::Connecting,
            last_status: None,
            status_error: None,
            disconnect_reason: None,
            disconnected_ms: None,
            last_action: None,
            last_action_ms: None,
            expired: None,
            lease,
        }));
        let (tx, rx) = mpsc::channel(32);
        let poll_connecting = Duration::from_millis(self.cfg.poll_connecting_ms.max(50));
        let poll_connected = Duration::from_millis(self.cfg.poll_connected_ms.max(poll_connecting.as_millis() as u64));
        tokio::spawn(supervise(Owned::Child(child), info.clone(), ws_port, poll_connecting, poll_connected, rx));
        let session = std::sync::Arc::new(Session { info: info.clone(), tx });
        self.sessions.lock().await.insert(id.clone(), session);
        let pid = info.lock().await.pid;
        info!(session = %id, target = %target_id, ?pid, ws_port, "session created");
        let view = info.lock().await.view(now);
        Ok(view)
    }

    /// The server a session is started with: `None` = the client gets no `-s` and uses RustDesk's
    /// public server. In order: the request's `server`, the device's stored server (empty = the
    /// public server; `--default-server` is not consulted for a device), then, for a session
    /// without a device, `--default-server`. A value without a port means `host:21116`.
    fn resolve_server(&self, request: Option<&str>, device: Option<&devices::Device>) -> Result<Option<String>, ApiError> {
        let given = request.filter(|s| !s.trim().is_empty());
        let server = match (given, device) {
            (Some(s), _) => Some(normalize_server(s.trim())),
            (None, Some(d)) if d.server.is_empty() => None,
            (None, Some(d)) => Some(normalize_server(&d.server)),
            (None, None) => match self.cfg.default_server.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(s) => Some(normalize_server(s.trim())),
                None => {
                    return Err(ApiError::bad_request(
                        "server is required (body, device, --default-server or the --config [server] host)",
                    ))
                }
            },
        };
        if let Some(s) = server.as_deref() {
            validate_server(s).map_err(ApiError::bad_request)?;
        }
        Ok(server)
    }

    pub async fn list(&self, now: Instant) -> Value {
        let sessions = self.sessions.lock().await;
        let mut views: Vec<Value> = Vec::with_capacity(sessions.len());
        for s in sessions.values() {
            views.push(s.info.lock().await.view(now));
        }
        json!({ "sessions": views })
    }

    async fn get(&self, id: &str) -> Result<std::sync::Arc<Session>, ApiError> {
        self.sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("session {id} not found")))
    }

    /// `GET /sessions/{id}`. Reading does not renew the lease: only `input` and `screenshot` do.
    /// A session nobody acts on expires, and the caller opens a new one.
    pub async fn status(&self, id: &str, now: Instant) -> Result<Value, ApiError> {
        let s = self.get(id).await?;
        let view = s.info.lock().await.view(now);
        Ok(view)
    }

    /// Adopt a client process that was started before this gateway and is still answering on
    /// `ws_port`. `reply` is its answer to one `status` request. The session gets a new gateway id
    /// and is supervised like a spawned one from here on, with these differences: no password is
    /// known for it (so it is never reconnected or re-launched), and its lease starts at attach
    /// time because the original creation time is unknown.
    async fn adopt(&self, ws_port: u16, reply: &Value, now: Instant) -> Value {
        let target_id = reply.get("target_id").and_then(Value::as_str).unwrap_or_default().to_string();
        let server = reply.get("server").and_then(Value::as_str).unwrap_or_default().to_string();
        let pid = listener_pid(ws_port);
        let id = format!("s{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        // Same bounds as `create`: a disabled bound is set to ten years.
        let ten_years = Duration::from_secs(10 * 365 * 86_400);
        let lease = Lease::new(self.cfg.idle_lease().unwrap_or(ten_years), self.cfg.hard_cap().unwrap_or(ten_years), now);
        let info = std::sync::Arc::new(Mutex::new(SessionInfo {
            id: id.clone(),
            target_id,
            // As reported by the client; empty is shown as the public server, like a device's.
            server,
            key: None,
            device: None,
            pid,
            created_ms: crate::timeutil::now_ms(),
            state: ConnState::Connecting,
            last_status: None,
            status_error: None,
            disconnect_reason: None,
            disconnected_ms: None,
            last_action: None,
            last_action_ms: None,
            expired: None,
            lease,
        }));
        apply_status(&mut *info.lock().await, reply.clone());
        let state = info.lock().await.state;
        let (tx, rx) = mpsc::channel(32);
        let poll_connecting = Duration::from_millis(self.cfg.poll_connecting_ms.max(50));
        let poll_connected = Duration::from_millis(self.cfg.poll_connected_ms.max(poll_connecting.as_millis() as u64));
        tokio::spawn(supervise(
            Owned::Adopted(pid.and_then(AdoptedPid::new)),
            info.clone(),
            ws_port,
            poll_connecting,
            poll_connected,
            rx,
        ));
        let view = info.lock().await.view(now);
        info!(
            session = %id,
            target = %view["target_id"].as_str().unwrap_or(""),
            ?pid,
            ws_port,
            state = %state.as_str(),
            "adopted a client process left running by an earlier gateway"
        );
        self.sessions.lock().await.insert(id, std::sync::Arc::new(Session { info, tx }));
        view
    }

    /// Probe every port of `--ws-port-range` for a client that is still running from an earlier
    /// gateway. Empty or closed ports are skipped silently; so is anything that does not answer a
    /// `status` request with a `status` frame carrying a `target_id`.
    pub async fn adopt_running_clients(&self) -> usize {
        let (lo, hi) = self.ws_ports;
        let mut n = 0;
        for port in lo..=hi {
            let found = match client::connect(port, PROBE_TIMEOUT).await {
                Ok(mut ws) => match client::request(&mut ws, &json!({"type": "status"}), PROBE_TIMEOUT).await {
                    Ok(v) if v.get("type").and_then(Value::as_str) == Some("status")
                        && v.get("target_id").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) =>
                    {
                        Some(v)
                    }
                    Ok(v) => {
                        tracing::debug!(port, reply = ?v.get("type"), "port in range is not a headless client");
                        None
                    }
                    Err(e) => {
                        tracing::debug!(port, error = %e, "port in range does not speak the client protocol");
                        None
                    }
                },
                Err(e) => {
                    tracing::debug!(port, error = %e, "no client on port");
                    None
                }
            };
            if let Some(reply) = found {
                self.adopt(port, &reply, Instant::now()).await;
                n += 1;
            }
        }
        n
    }

    /// Forward one command to the client. `action` is the command type to record for input.
    pub async fn forward(
        &self,
        id: &str,
        value: Value,
        timeout: Duration,
        action: Option<&str>,
        now: Instant,
    ) -> Result<Value, ApiError> {
        let s = self.get(id).await?;
        {
            let info = s.info.lock().await;
            if info.state != ConnState::Connected || info.expired.is_some() {
                return Err(conflict(&info, "session is not connected"));
            }
        }
        let (tx, rx) = oneshot::channel();
        s.tx
            .send(Cmd::Request {
                value,
                timeout,
                reply: tx,
            })
            .await
            .map_err(|_| ApiError::conflict(json!({"error": "client process is not running", "state": "disconnected"})))?;
        let reply = match tokio::time::timeout(timeout + TERMINATE_WAIT, rx).await {
            Ok(Ok(r)) => r,
            _ => Err(ClientError::NotRunning),
        };
        let mut info = s.info.lock().await;
        match reply {
            Ok(v) => {
                info.lease.renew(now);
                if let Some(a) = action {
                    info.last_action = Some(a.to_string());
                    info.last_action_ms = Some(crate::timeutil::now_ms());
                }
                Ok(v)
            }
            Err(e) => Err(conflict(&info, &e.to_string())),
        }
    }

    /// `DELETE /sessions/{id}`: graceful close.
    pub async fn delete(&self, id: &str, now: Instant) -> Result<Value, ApiError> {
        self.close(id, now, "closed by DELETE").await
    }

    /// Close one session; `reason` becomes its `disconnect_reason`.
    pub async fn close(&self, id: &str, now: Instant, reason: &str) -> Result<Value, ApiError> {
        let session = self
            .sessions
            .lock()
            .await
            .remove(id)
            .ok_or_else(|| ApiError::not_found(format!("session {id} not found")))?;
        self.terminate(&session, reason, None).await;
        let view = session.info.lock().await.view(now);
        Ok(view)
    }

    /// `POST /kill`: close every session immediately.
    pub async fn kill_all(&self) -> usize {
        self.close_all("closed by POST /kill").await
    }

    /// Close every session with `reason` as its `disconnect_reason`.
    pub async fn close_all(&self, reason: &str) -> usize {
        let all: Vec<_> = std::mem::take(&mut *self.sessions.lock().await).into_values().collect();
        let n = all.len();
        let jobs: Vec<_> = all.iter().map(|s| self.terminate(s, reason, None)).collect();
        futures_util::future::join_all(jobs).await;
        n
    }

    /// Ask the supervisor to end the session. Returns once the child is gone (or the wait ran out).
    async fn terminate(&self, session: &std::sync::Arc<Session>, reason: &str, expiry: Option<Expiry>) {
        let release_first = {
            let mut info = session.info.lock().await;
            if let Some(e) = expiry {
                info.expired = Some(e);
            }
            info.state == ConnState::Connected
        };
        let (tx, rx) = oneshot::channel();
        let sent = session
            .tx
            .send(Cmd::Terminate {
                release_first,
                reason: reason.to_string(),
                reply: tx,
            })
            .await
            .is_ok();
        if sent {
            let _ = tokio::time::timeout(TERMINATE_WAIT, rx).await;
        }
        let mut info = session.info.lock().await;
        if info.state != ConnState::Disconnected {
            record_disconnect(&mut info, reason.to_string());
        }
    }

    /// End every session whose lease has run out. Called by the reaper task.
    pub async fn reap_expired(&self, now: Instant) {
        let due: Vec<(std::sync::Arc<Session>, Expiry)> = {
            let sessions = self.sessions.lock().await;
            let mut due = Vec::new();
            for s in sessions.values() {
                let mut info = s.info.lock().await;
                if info.expired.is_none() {
                    if let Some(e) = info.lease.expired(now) {
                        info.expired = Some(e);
                        due.push((s.clone(), e));
                    }
                }
            }
            due
        };
        for (s, e) in due {
            let id = s.info.lock().await.id.clone();
            warn!(session = %id, kind = e.as_str(), "lease expired, ending session");
            self.terminate(&s, &e.reason(), None).await;
        }
    }

    /// Periodically end expired sessions.
    pub async fn reaper(self: std::sync::Arc<Self>) {
        let interval = match self.cfg.idle_lease() {
            Some(idle) => (idle / 4).clamp(Duration::from_millis(50), Duration::from_millis(500)),
            None => Duration::from_secs(1),
        };
        if self.cfg.idle_lease().is_none() && self.cfg.hard_cap().is_none() {
            return;
        }
        let mut tick = tokio::time::interval(interval);
        loop {
            tick.tick().await;
            self.reap_expired(Instant::now()).await;
        }
    }
}

fn conflict(info: &SessionInfo, message: &str) -> ApiError {
    let status = info.last_status.as_ref().and_then(Value::as_object);
    let pick = |k: &str| status.and_then(|o| o.get(k)).cloned();
    ApiError::conflict(json!({
        "error": message,
        "state": info.state.as_str(),
        "status_error": info.status_error,
        "disconnect_reason": info.disconnect_reason,
        "expired": info.expired.map(Expiry::as_str),
        "client_login_error": pick("login_error"),
        "client_disconnect_reason": pick("disconnect_reason"),
    }))
}

fn record_disconnect(info: &mut SessionInfo, reason: String) {
    info.state = ConnState::Disconnected;
    info.disconnect_reason = Some(reason);
    if info.disconnected_ms.is_none() {
        info.disconnected_ms = Some(crate::timeutil::now_ms());
    }
}

/// Open the device store for one request (the files are created on this first use only).
fn open_store(cfg: &Config) -> Result<devices::Store, DeviceError> {
    devices::Store::open(&cfg.devices_db_path(), &cfg.devices_key_path())
}

/// An unknown device is a 404; anything else about the store is a 500 (a bad value given for a
/// device, a 400). The messages come from the store and never contain a password or key material.
fn device_error(e: DeviceError) -> ApiError {
    match e {
        DeviceError::NotFound => ApiError::not_found("no such device"),
        DeviceError::Store(m) => ApiError::internal(format!("device store: {m}")),
        DeviceError::Invalid(m) => ApiError::bad_request(format!("device store: {m}")),
    }
}

/// `stdin_pipe`: the child gets a stdin pipe that `send_password_on_stdin` writes to.
async fn spawn_client(argv: &[String], stdin_pipe: bool) -> std::io::Result<Child> {
    let (program, args) = argv.split_first().expect("non-empty argv");
    Command::new(program)
        .args(args)
        .stdin(if stdin_pipe { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        // Piped: `relay_stderr` forwards it to the log. Nothing here reads or logs the child's
        // argv or environment (the password is in neither: see `create`).
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

/// Longest client stderr line kept, in bytes; the rest of a longer line is cut.
const STDERR_LINE_CAP: usize = 8 * 1024;

/// What the stderr reader of one session's client process has got.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClientOutput {
    /// One complete line of the client's stderr, without its newline.
    Line(String),
    /// End of pipe: the child (and anything that inherited its stderr) has exited. `lines` is
    /// how many were read.
    Closed { lines: usize },
}

/// Forward the client's stderr to the gateway's log, one `debug` line per line, tagged with the
/// session id (`RUST_LOG=rd_mcp=debug` shows it). The client puts its wire log there
/// ("[headless] Forwarding message to peer: ...").
///
/// The reader runs in its own task on a dedicated pipe reader, so nothing it does can stall the
/// session manager or input forwarding: it never awaits the manager and, if the child is faster
/// than the reader, the OS pipe applies back-pressure to the child alone. A line is logged as
/// soon as its newline arrives. The task ends at end of pipe, i.e. when the child exits.
///
/// Only what the child writes is logged: never its argv or environment. The password is in
/// neither: it reaches the child on stdin, and the client reports the source, not the value.
pub(crate) fn relay_stderr(stderr: tokio::process::ChildStderr, session: &str) -> tokio::task::JoinHandle<()> {
    let session = session.to_string();
    read_client_stderr(stderr, move |out| match out {
        ClientOutput::Line(line) => tracing::debug!(session = %session, line = %line, "client stderr"),
        ClientOutput::Closed { lines } => tracing::debug!(session = %session, lines, "client stderr: closed"),
    })
}

/// [`relay_stderr`] with the log sink as a parameter (the tests collect into a list).
pub(crate) fn read_client_stderr(
    stderr: tokio::process::ChildStderr,
    mut emit: impl FnMut(ClientOutput) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stderr = stderr;
        let mut buf = [0u8; 4096];
        let mut line: Vec<u8> = Vec::new();
        let mut cut = false;
        let mut lines = 0usize;
        loop {
            let n = match stderr.read(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    tracing::debug!(error = %e, "client stderr: read stopped");
                    break;
                }
            };
            if n == 0 {
                break; // end of pipe: the child is gone
            }
            let mut start = 0;
            while let Some(end) = buf[start..n].iter().position(|&b| b == b'\n').map(|i| start + i) {
                append_capped(&mut line, &buf[start..end], &mut cut);
                lines += 1;
                emit_line(&mut line, &mut cut, &mut emit);
                start = end + 1;
            }
            append_capped(&mut line, &buf[start..n], &mut cut);
        }
        // A last line without a newline.
        if !line.is_empty() {
            lines += 1;
            emit_line(&mut line, &mut cut, &mut emit);
        }
        emit(ClientOutput::Closed { lines });
    })
}

/// Emit the finished `line` (with `...[cut]` when it was cut) and reset both.
fn emit_line(
    line: &mut Vec<u8>,
    cut: &mut bool,
    emit: &mut impl FnMut(ClientOutput),
) {
    if line.is_empty() {
        return;
    }
    if *cut {
        line.extend_from_slice(b"...[cut]");
    }
    emit(ClientOutput::Line(String::from_utf8_lossy(line).into_owned()));
    line.clear();
    *cut = false;
}

/// Add `bytes` to `line`, up to `STDERR_LINE_CAP`; `cut` is set when something was left out.
fn append_capped(line: &mut Vec<u8>, bytes: &[u8], cut: &mut bool) {
    let kept = bytes.len().min(STDERR_LINE_CAP.saturating_sub(line.len()));
    line.extend_from_slice(&bytes[..kept]);
    *cut |= kept < bytes.len();
}

/// Write `<password>\n` to the child's stdin, then close the pipe. The buffer is zeroed after the
/// write. A failed write (the client exited first) is reported without the content.
fn send_password_on_stdin(child: &mut Child, password: &str) {
    let Some(mut stdin) = child.stdin.take() else { return };
    let mut buf = password.as_bytes().to_vec();
    buf.push(b'\n');
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        if let Err(e) = stdin.write_all(&buf).await {
            warn!("could not hand the password to the client on stdin: {e}");
        }
        // Dropping the handle closes the pipe: the client reads EOF after the line.
        drop(stdin);
        buf.fill(0);
    });
}

/// The client process of a session: a `Child` this gateway spawned, or the pid of a process that
/// was already running when the gateway started.
enum Owned {
    Child(Child),
    /// `None` when the listening process could not be identified: the session is then only a record.
    Adopted(Option<AdoptedPid>),
}

impl Owned {
    fn pid(&self) -> Option<u32> {
        match self {
            Owned::Child(c) => c.id(),
            Owned::Adopted(p) => p.as_ref().map(|p| p.pid),
        }
    }

    /// Resolves with the exit description once the process is gone.
    async fn wait(&mut self) -> String {
        match self {
            Owned::Child(c) => match c.wait().await {
                Ok(s) => format!("client process exited ({s})"),
                Err(e) => format!("client process could not be reaped: {e}"),
            },
            // Without a pid the process cannot be watched: never resolves, the session ends through
            // DELETE, /kill or its lease.
            Owned::Adopted(None) => std::future::pending().await,
            Owned::Adopted(Some(p)) => {
                // The sleep is tied to a deadline, so being cancelled by the `select!` is harmless.
                loop {
                    tokio::time::sleep_until(p.next_check).await;
                    p.next_check = tokio::time::Instant::now() + EXIT_CHECK;
                    if !p.running() {
                        return "client process exited".to_string();
                    }
                }
            }
        }
    }

    fn kill(&mut self) {
        match self {
            Owned::Child(c) => {
                let _ = c.start_kill();
            }
            Owned::Adopted(p) => {
                if let Some(p) = p.as_ref().filter(|p| p.running()) {
                    // SAFETY: `kill(2)` with SIGKILL on the pid of the adopted client, just checked
                    // against its start time, so a reused pid is never signalled.
                    unsafe {
                        kill(p.pid as i32, SIGKILL);
                    }
                }
            }
        }
    }

    /// Reap / wait for the process to be gone, at most `limit`.
    async fn wait_gone(&mut self, limit: Duration) {
        let wait = async {
            match self {
                Owned::Child(c) => {
                    let _ = c.wait().await;
                }
                Owned::Adopted(p) => {
                    let Some(p) = p.as_ref() else { return };
                    while p.running() {
                        tokio::time::sleep(EXIT_CHECK).await;
                    }
                }
            }
        };
        let _ = tokio::time::timeout(limit, wait).await;
    }
}

/// A client process this gateway did not spawn, identified by pid plus its start time (field 22 of
/// `/proc/<pid>/stat`): the start time tells a reused pid apart from the adopted process.
struct AdoptedPid {
    pid: u32,
    start_time: u64,
    next_check: tokio::time::Instant,
}

impl AdoptedPid {
    fn new(pid: u32) -> Option<Self> {
        Some(AdoptedPid { pid, start_time: proc_start_time(pid)?, next_check: tokio::time::Instant::now() + EXIT_CHECK })
    }

    /// The adopted process is still the same, live process.
    fn running(&self) -> bool {
        proc_start_time(self.pid) == Some(self.start_time)
    }
}

/// Start time of a process from `/proc`, or `None` when it is gone (a zombie counts as gone).
#[cfg(target_os = "linux")]
fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
    // Fields 4 … 21 come between the state (3) and the start time (22).
    for _ in 4..22 {
        fields.next()?;
    }
    let start = fields.next()?.parse().ok()?;
    (state != "Z").then_some(start)
}

#[cfg(not(target_os = "linux"))]
fn proc_start_time(pid: u32) -> Option<u64> {
    let out = std::process::Command::new("ps")
        .args(["-o", "state=,lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.trim();
    if line.is_empty() || line.starts_with('Z') {
        return None;
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    line.hash(&mut hasher);
    Some(hasher.finish())
}

/// Pid of the process listening on `127.0.0.1:port` (IPv4 loopback), found through the socket
/// inode in `/proc/net/tcp` and the processes' open file descriptors. `None` when it cannot be
/// determined (no listener, processes of other users, no `/proc`).
#[cfg(target_os = "linux")]
fn listener_pid(port: u16) -> Option<u32> {
    let local = format!("0100007F:{port:04X}");
    let tcp = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let inode = tcp.lines().find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        match f.get(..10) {
            Some(f) if f[1] == local && f[3] == "0A" => Some(f[9].to_string()),
            _ => None,
        }
    })?;
    let link = format!("socket:[{inode}]");
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else { continue };
        for fd in fds.flatten() {
            if std::fs::read_link(fd.path()).is_ok_and(|t| t.to_string_lossy() == link) {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn listener_pid(port: u16) -> Option<u32> {
    let out = std::process::Command::new("lsof")
        .args(["-nP", &format!("-iTCP@127.0.0.1:{port}"), "-sTCP:LISTEN", "-t"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().parse::<u32>().ok())
}

/// Owns the client process and the client WebSocket for one session, until it is terminated or
/// the process exits. Afterwards it only answers that the client is gone.
async fn supervise(
    mut owned: Owned,
    info: std::sync::Arc<Mutex<SessionInfo>>,
    ws_port: u16,
    poll_connecting: Duration,
    poll_connected: Duration,
    mut rx: mpsc::Receiver<Cmd>,
) {
    let pid = owned.pid();
    let mut ws: Option<Ws> = None;
    let mut next_poll = tokio::time::Instant::now();
    loop {
        // Once the client reports `disconnected` there is nothing left to poll; we wait for the process.
        let polling = info.lock().await.state != ConnState::Disconnected;
        tokio::select! {
            biased;
            reason = owned.wait() => {
                let mut i = info.lock().await;
                let id = i.id.clone();
                if i.state != ConnState::Disconnected {
                    record_disconnect(&mut i, reason);
                } else if i.disconnected_ms.is_none() {
                    i.disconnected_ms = Some(crate::timeutil::now_ms());
                }
                i.status_error = Some("client process exited".into());
                info!(session = %id, ?pid, "client exited");
                break;
            }
            cmd = rx.recv() => {
                match cmd {
                    None => {
                        owned.kill();
                        owned.wait_gone(TERMINATE_WAIT).await;
                        break;
                    }
                    Some(Cmd::Terminate { release_first, reason, reply }) => {
                        if release_first {
                            if let Some(sock) = ws.as_mut() {
                                if let Err(e) = client::request(sock, &json!({"type": "release_all"}), RELEASE_TIMEOUT).await {
                                    warn!("release_all before terminate failed: {e}");
                                }
                            }
                        }
                        owned.kill();
                        owned.wait_gone(TERMINATE_WAIT).await;
                        record_disconnect(&mut *info.lock().await, reason);
                        let _ = reply.send(());
                        break;
                    }
                    Some(Cmd::Request { value, timeout, reply }) => {
                        let result = do_request(&mut ws, &info, ws_port, &value, timeout).await;
                        let _ = reply.send(result);
                    }
                }
            }
            _ = tokio::time::sleep_until(next_poll), if polling => {
                poll_status(&mut ws, &info, ws_port).await;
                let state = info.lock().await.state;
                next_poll = tokio::time::Instant::now()
                    + if state == ConnState::Connected { poll_connected } else { poll_connecting };
            }
        }
    }
    drop(ws);
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Request { reply, .. } => {
                let _ = reply.send(Err(ClientError::NotRunning));
            }
            Cmd::Terminate { reply, .. } => {
                let _ = reply.send(());
            }
        }
    }
    // `owned` is dropped here; `kill_on_drop` covers a spawned child on every path that did not
    // wait for it. An adopted client is not killed by the drop: it is only ended through DELETE,
    // /kill or an expired lease, like every other session.
}

/// Send one request over the session's socket (connecting it first if needed). On any error the
/// socket is dropped: a late reply is discarded and the request is not repeated.
async fn do_request(
    ws: &mut Option<Ws>,
    info: &Mutex<SessionInfo>,
    ws_port: u16,
    value: &Value,
    timeout: Duration,
) -> Result<Value, ClientError> {
    if ws.is_none() {
        *ws = client::connect(ws_port, CONNECT_TIMEOUT).await.ok();
    }
    let result = match ws.as_mut() {
        Some(sock) => client::request(sock, value, timeout).await,
        None => Err(ClientError::Transport("client WebSocket is not reachable".into())),
    };
    if let Err(e) = &result {
        ws.take();
        info.lock().await.status_error = Some(e.to_string());
    }
    result
}

async fn poll_status(ws: &mut Option<Ws>, info: &Mutex<SessionInfo>, ws_port: u16) {
    match do_request(ws, info, ws_port, &json!({"type": "status"}), STATUS_TIMEOUT).await {
        Ok(v) => {
            let mut i = info.lock().await;
            i.status_error = None;
            apply_status(&mut i, v);
        }
        Err(e) => {
            info.lock().await.status_error = Some(e.to_string());
        }
    }
}

/// Fold the client's `status` reply `v` into the record: it becomes `status` and, when it names a
/// known state, `state` (a `disconnected` client ends the session's connection).
fn apply_status(i: &mut SessionInfo, v: Value) {
    let reported = v.get("state").and_then(Value::as_str).and_then(ConnState::from_client);
    let was = i.state;
    i.last_status = Some(v.clone());
    if let Some(next) = reported {
        if next == ConnState::Disconnected {
            let reason = v
                .get("disconnect_reason")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| "client reported disconnected".to_string());
            let login = v.get("login_error").and_then(Value::as_str).filter(|r| !r.is_empty());
            let reason = match login {
                Some(l) if !reason.contains(l) => format!("{reason}; login_error: {l}"),
                _ => reason,
            };
            record_disconnect(i, reason);
        } else {
            i.state = next;
        }
    }
    if was != i.state {
        tracing::info!(session = %i.id, pid = ?i.pid, from = was.as_str(), to = i.state.as_str(), "state");
    }
}

#[cfg(test)]
mod stderr_relay_tests {
    use super::{read_client_stderr, ClientOutput};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

    /// Collects what the reader reports, as the gateway's log sink gets it.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<ClientOutput>>>);

    impl Sink {
        fn read(&self, stderr: tokio::process::ChildStderr) -> tokio::task::JoinHandle<()> {
            let sink = self.clone();
            read_client_stderr(stderr, move |out| sink.0.lock().unwrap().push(out))
        }
        fn take(&self) -> Vec<ClientOutput> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
        fn lines(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().filter_map(|o| match o {
                ClientOutput::Line(l) => Some(l.clone()),
                ClientOutput::Closed { .. } => None,
            }).collect()
        }
    }

    fn child(script: &str) -> tokio::process::Child {
        tokio::process::Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    async fn finish(c: &mut tokio::process::Child, relay: tokio::task::JoinHandle<()>) {
        tokio::time::timeout(std::time::Duration::from_secs(20), relay).await.expect("the reader ends when the child exits").unwrap();
        let _ = c.wait().await;
    }

    #[tokio::test]
    async fn client_stderr_lines_are_reported_one_per_line_and_promptly() {
        let sink = Sink::default();
        let mut c = child("echo '[headless] Forwarding message to peer: Some(\"mouse mask=9 x=1 y=2\")' >&2; echo '[headless] key mode=0' >&2; echo 'on stdout'; echo 'no newline at end' >&2; sleep 0.5");
        let relay = sink.read(c.stderr.take().unwrap());
        // Reported while the child is still alive: nothing is held back until it exits.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let early = sink.lines();
        finish(&mut c, relay).await;
        assert_eq!(early.len(), 3, "every line is out before the child exits: {early:?}");
        assert_eq!(sink.take(), vec![
            ClientOutput::Line("[headless] Forwarding message to peer: Some(\"mouse mask=9 x=1 y=2\")".into()),
            ClientOutput::Line("[headless] key mode=0".into()),
            // The last line has no newline; stdout is not the reader's.
            ClientOutput::Line("no newline at end".into()),
            ClientOutput::Closed { lines: 3 },
        ]);
    }

    /// The reader is its own task on its own pipe: a child that floods stderr (800 lines here, four
    /// times the 200-line burst of the brief) delays neither the work around it nor its own end.
    #[tokio::test]
    async fn a_verbose_child_does_not_delay_other_work() {
        let sink = Sink::default();
        let mut c = child("for i in $(seq 1 400); do echo \"[headless] Got $i bytes\" >&2; echo \"[headless] Forwarding message to peer: $i\" >&2; done");
        let relay = sink.read(c.stderr.take().unwrap());
        // Stand-in for the session manager: 40 steps that each only need the runtime to be
        // scheduled, i.e. what an input forward is for the reader.
        let start = std::time::Instant::now();
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let took = start.elapsed();
        finish(&mut c, relay).await;
        assert!(took < std::time::Duration::from_millis(500), "other work was delayed by {took:?}");
        let out = sink.take();
        assert_eq!(out.last(), Some(&ClientOutput::Closed { lines: 800 }), "none dropped, in order");
        let lines = sink_of(&out);
        assert!(lines[0].ends_with("Got 1 bytes") && lines[799].ends_with("to peer: 400"), "{} / {}", lines[0], lines[799]);
    }

    /// The password is in nothing the reader reports: the child's stderr never carries it (it
    /// arrives on stdin) and the reader reads stderr alone, not argv or the environment.
    #[tokio::test]
    async fn the_password_never_reaches_the_log() {
        const PW: &str = "pw-SECRET-dummy-4451";
        let sink = Sink::default();
        // As the real client: the password on stdin, reported by source only. The same secret is
        // also put in argv and in the environment, which the reader must not look at either.
        let mut c = tokio::process::Command::new("sh")
            .args(["-c", "read -r pw; echo \"[headless] Password source: stdin\" >&2; echo \"[headless] secret_env_set=${DUMMY_SECRET:+yes}\" >&2; echo \"[headless] secret_argv_set=${0:+yes}\" >&2", PW])
            .env("DUMMY_SECRET", PW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        use tokio::io::AsyncWriteExt;
        c.stdin.take().unwrap().write_all(format!("{PW}\n").as_bytes()).await.unwrap();
        let relay = sink.read(c.stderr.take().unwrap());
        finish(&mut c, relay).await;
        assert_eq!(sink_of(&sink.take()), vec![
            "[headless] Password source: stdin".to_owned(),
            "[headless] secret_env_set=yes".to_owned(),
            "[headless] secret_argv_set=yes".to_owned(),
        ]);
    }

    /// A line longer than the cap is cut and reading resumes with the next one.
    #[tokio::test]
    async fn a_very_long_line_is_cut() {
        let sink = Sink::default();
        let mut c = child("awk 'BEGIN { for (i = 0; i < 40000; i++) printf \"x\" }' >&2; printf '\\ntail\\n' >&2");
        let relay = sink.read(c.stderr.take().unwrap());
        finish(&mut c, relay).await;
        let out = sink.take();
        assert_eq!(out.last(), Some(&ClientOutput::Closed { lines: 2 }));
        let lines = sink_of(&out);
        assert!(lines[0].ends_with("...[cut]") && lines[0].len() < 9_000, "{}", lines[0].len());
        assert_eq!(lines[1], "tail");
    }

    fn sink_of(out: &[ClientOutput]) -> Vec<String> {
        out.iter().filter_map(|o| match o {
            ClientOutput::Line(l) => Some(l.clone()),
            ClientOutput::Closed { .. } => None,
        }).collect()
    }
}
