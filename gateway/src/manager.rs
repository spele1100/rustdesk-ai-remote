//! Session manager: one client process per session, a supervisor task per session, the lease reaper,
//! automatic reconnection with state verification, per-agent ACL enforcement, and QA recording.
//!
//! A session's client process is either spawned by this gateway or adopted at startup: a client
//! that outlived the previous gateway process is still answering on a port of `--ws-port-range`.

/// Signal number of SIGKILL on Unix.
const SIGKILL: i32 = 9;

// Terminating a client process that this gateway did not spawn, so it holds no `Child` for it.
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

use std::collections::{HashMap, VecDeque};
use std::net::TcpListener;
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::{info, warn};
use zeroize::Zeroizing;

use crate::agent_helpers::{self, EnhancedInputRequest, LoopDetector};

use crate::client::{self, ClientError, Ws};
use crate::config::{
    expand_command, is_direct_ip, normalize_server, validate_server, validate_target_id, Config,
    LaunchSpec, PASSWORD_STDIN_FLAG,
};
use crate::decision::{DecisionClient, SafetyVerdict};
use crate::devices::{self, DeviceError};
use crate::error::ApiError;
use crate::image_util::{self, ScreenshotOptions};
use crate::lease::{Expiry, Lease};
use crate::metrics::Telemetry;
use crate::ocr::{self, OcrMark};
use crate::policy::{check_approval_webhook, AgentIdentity, InputRateLimiter, PolicyRegistry};
use crate::recording::{RecordingMeta, SessionRecorder};
use crate::rustdesk_api::RustDeskApiClient;
use crate::step_trace::{ActionHistoryEntry, SettleOutcome, StepTraceEntry, StepTracer};
use crate::session::{ConnState, SessionInfo};
use crate::state_store::{PersistedSession, SessionStateStore};
use crate::wol;

/// Flag that makes headless-client read a structured JSON auth line from stdin.
const AUTH_JSON_STDIN_FLAG: &str = "--auth-json-stdin";
/// Time for terminal operations.
pub(crate) const TERMINAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Time the client gets to answer `release_all` before it is terminated anyway.
const RELEASE_TIMEOUT: Duration = Duration::from_millis(1000);
/// Time to establish the loopback WebSocket to the client.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Time for one `status` poll.
const STATUS_TIMEOUT: Duration = Duration::from_millis(2000);
/// Time for clipboard operations.
pub(crate) const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);
/// Time for file transfer operations.
pub(crate) const FILE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
/// Connect + `status` request budget while probing a port of `--ws-port-range` at startup.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// How often an adopted client's process is checked for having exited.
const EXIT_CHECK: Duration = Duration::from_millis(200);
/// Upper bound for terminating a client process after the supervisor acknowledged.
const TERMINATE_WAIT: Duration = Duration::from_secs(8);
/// Upper bound waiting for a reconnected client to reach `connected` and verify state.
const RECONNECT_VERIFY_TIMEOUT: Duration = Duration::from_secs(30);

/// Loopback port allocator shared between `Manager` and session supervisors (for reconnects).
struct PortAllocator {
    ws_ports: (u16, u16),
    next_offset: AtomicU32,
}

impl PortAllocator {
    fn new(ws_ports: (u16, u16)) -> Self {
        Self {
            ws_ports,
            next_offset: AtomicU32::new(0),
        }
    }

    /// Pick a free loopback port for a client's WebSocket API (lock-free, race-free wrap-around).
    fn alloc(&self) -> Option<u16> {
        let (lo, hi) = self.ws_ports;
        let span = (hi - lo) as u32 + 1;
        for _ in 0..span {
            let offset = self.next_offset.fetch_add(1, Ordering::Relaxed) % span;
            let p = lo + offset as u16;
            if TcpListener::bind(("127.0.0.1", p)).is_ok() {
                return Some(p);
            }
        }
        None
    }
}

/// How to re-resolve credentials when reconnecting a session.
/// Device-store sessions re-read & decrypt on demand (no plaintext kept in RAM).
/// Ad-hoc sessions keep a `Zeroizing<String>` only when reconnect is possible.
enum ReconnectSecret {
    DeviceStore(String),
    AdHoc(Option<Zeroizing<String>>),
}

/// Extra optional RustDesk target auth credentials (never logged, zeroized on drop).
#[derive(Clone, Default)]
struct ExtraAuth {
    os_username: Option<String>,
    os_password: Option<Zeroizing<String>>,
    totp: Option<Zeroizing<String>>,
    access_token: Option<Zeroizing<String>>,
}

impl ExtraAuth {
    fn has_any(&self) -> bool {
        self.os_username.as_deref().is_some_and(|s| !s.is_empty())
            || self.os_password.as_deref().is_some_and(|s| !s.is_empty())
            || self.totp.as_deref().is_some_and(|s| !s.is_empty())
            || self.access_token.as_deref().is_some_and(|s| !s.is_empty())
    }
}

struct ReconnectSpec {
    cfg: Config,
    ports: Arc<PortAllocator>,
    target_id: String,
    server: Option<String>,
    key: Option<String>,
    secret: ReconnectSecret,
    extra_auth: ExtraAuth,
    auto_reconnect: bool,
    max_attempts: u32,
    backoff_ms: u64,
    max_backoff_ms: u64,
    telemetry: Arc<Telemetry>,
    state_store: Arc<SessionStateStore>,
}

impl ReconnectSpec {
    /// Resolve password and spawn a fresh `headless-client` on a newly allocated loopback port.
    async fn spawn_fresh(&self, session_id: &str) -> Result<(Child, u16), String> {
        let password: Option<Zeroizing<String>> = match &self.secret {
            ReconnectSecret::DeviceStore(name) => {
                let store = open_store(&self.cfg).map_err(|e| format!("device store: {e}"))?;
                let d = store.get(name).map_err(|e| format!("device '{name}': {e}"))?;
                let pw = store.password(&d).map_err(|e| format!("device '{name}' password: {e}"))?;
                Some(Zeroizing::new(pw.as_str().to_string()))
            }
            ReconnectSecret::AdHoc(pw) => pw.clone(),
        };
        let ws_port = self
            .ports
            .alloc()
            .ok_or_else(|| "no free client port in --ws-port-range".to_string())?;
        let ws_bind = "127.0.0.1";
        let spec = LaunchSpec {
            target_id: &self.target_id,
            server: self.server.as_deref(),
            key: self.key.as_deref(),
            ws_port,
            ws_bind,
            gateway_pid: std::process::id(),
        };
        let mut argv = expand_command(self.cfg.client_command(), &spec)
            .map_err(|e| format!("bad --client-command: {e}"))?;
        let use_json_auth = self.extra_auth.has_any();
        let use_stdin = use_json_auth || password.is_some();
        if use_json_auth {
            if !argv.iter().any(|a| a == AUTH_JSON_STDIN_FLAG) {
                argv.push(AUTH_JSON_STDIN_FLAG.to_string());
            }
        } else if password.is_some() && !argv.iter().any(|a| a == PASSWORD_STDIN_FLAG) {
            argv.push(PASSWORD_STDIN_FLAG.to_string());
        }
        let mut child = spawn_client(&argv, use_stdin)
            .await
            .map_err(|e| format!("failed to launch client: {e}"))?;
        if use_json_auth {
            let line = Zeroizing::new(
                json!({
                    "password": password.as_deref().map(String::as_str).unwrap_or(""),
                    "os_username": self.extra_auth.os_username.as_deref().unwrap_or(""),
                    "os_password": self.extra_auth.os_password.as_deref().map(String::as_str).unwrap_or(""),
                    "totp": self.extra_auth.totp.as_deref().map(String::as_str).unwrap_or(""),
                    "access_token": self.extra_auth.access_token.as_deref().map(String::as_str).unwrap_or(""),
                })
                .to_string(),
            );
            send_password_on_stdin(&mut child, &line);
        } else if let Some(pw) = password.as_deref() {
            send_password_on_stdin(&mut child, pw);
        }
        if let Some(stderr) = child.stderr.take() {
            relay_stderr(stderr, session_id);
        }
        Ok((child, ws_port))
    }
}

/// Commands sent to a session's supervisor task. The task is the only owner of the child process
/// and of the WebSocket, so nothing is ever sent twice.
enum Cmd {
    Request {
        value: Value,
        timeout: Duration,
        reply: oneshot::Sender<Result<Value, ClientError>>,
    },
    Reconnect {
        reply: oneshot::Sender<Result<(), String>>,
    },
    Terminate {
        release_first: bool,
        reason: String,
        reply: oneshot::Sender<()>,
    },
}

/// Maximum number of compact recent action entries kept per session for `session_status`.
const MAX_ACTION_HISTORY: usize = 20;

/// Per-session fast-path state (dims, 32x18 signature, ETag screenshot cache, loop detector,
/// OCR marks, grid metadata, and compact action history).
#[derive(Default)]
struct SessionFastState {
    native_dims: Option<(u32, u32)>,
    last_shot_dims: Option<(u32, u32)>,
    last_shot_sig: Option<Vec<u8>>,
    last_frame_gen: u64,
    shot_cache: Option<(image_util::ScreenshotCacheKey, Value)>,
    loop_detector: LoopDetector,
    last_marks: Vec<OcrMark>,
    last_marks_frame_gen: u64,
    last_grid_dims: Option<(u32, u32)>,
    last_grid_crop: Option<image_util::CropRect>,
    consecutive_wait_ms: u64,
    held_modifiers: Vec<String>,
    action_seq: u64,
    action_history: VecDeque<ActionHistoryEntry>,
    full_history: VecDeque<(u64, ActionHistoryEntry)>,
}

impl SessionFastState {
    fn reset_for_display_or_reconnect(&mut self) {
        self.native_dims = None;
        self.last_shot_dims = None;
        self.last_shot_sig = None;
        self.last_frame_gen = 0;
        self.shot_cache = None;
        self.last_marks.clear();
        self.last_marks_frame_gen = 0;
        self.last_grid_crop = None;
        self.held_modifiers.clear();
    }

    fn clear_caches(&mut self) {
        self.shot_cache = None;
        self.last_shot_sig = None;
        self.last_marks.clear();
        self.last_grid_crop = None;
        self.held_modifiers.clear();
        self.full_history.clear();
    }
}

const MAX_FULL_HISTORY: usize = 500;

/// One live session: its record, QA recorder, fast-path state, plus the channel to its supervisor.
pub struct Session {
    info: Arc<Mutex<SessionInfo>>,
    recorder: Arc<std::sync::Mutex<Option<SessionRecorder>>>,
    fast: Arc<std::sync::Mutex<SessionFastState>>,
    ws_port: Arc<AtomicU16>,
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
    /// Optional OS account username for targets configured with OS-account login.
    #[serde(default)]
    pub os_username: Option<String>,
    /// Optional OS account password (passed via `--auth-json-stdin`, never logged).
    #[serde(default)]
    pub os_password: Option<String>,
    /// Optional 2FA TOTP code (passed via `--auth-json-stdin`, never logged).
    #[serde(default)]
    pub totp: Option<String>,
    /// Override gateway default for automatic reconnection on unexpected disconnect.
    #[serde(default)]
    pub auto_reconnect: Option<bool>,
    /// Override gateway default max reconnect attempts.
    #[serde(default)]
    pub max_reconnect_attempts: Option<u32>,
    /// Override gateway default for QA session recording.
    #[serde(default)]
    pub record: Option<bool>,
    /// Optional periodic timelapse screenshot interval in ms during recording.
    #[serde(default)]
    pub record_interval_ms: Option<u64>,
}

/// Terminal operation requested through REST or MCP.
#[derive(Clone, Debug, Deserialize)]
pub struct TerminalRequest {
    /// One of `exec`, `open`, `write`, `read`, `close`.
    pub action: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub rows: Option<i32>,
    #[serde(default)]
    pub cols: Option<i32>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// System/power action requested through REST or MCP.
#[derive(Clone, Debug, Deserialize)]
pub struct SystemActionRequest {
    /// One of `lock_screen`, `ctrl_alt_del`, `restart`, `wol`.
    pub action: String,
    /// Target MAC address for Wake-on-LAN (`action = "wol"`).
    #[serde(default)]
    pub mac: Option<String>,
    /// Optional UDP broadcast address for WOL (default `255.255.255.255:9`).
    #[serde(default)]
    pub broadcast: Option<String>,
}

/// File transfer operation requested through REST or MCP.
#[derive(Clone, Debug, Deserialize)]
pub struct FileTransferRequest {
    /// One of `list`, `download`, `upload`, `mkdir`, `remove`.
    pub action: String,
    /// Path on the remote machine.
    pub remote_path: String,
    /// Base64 file content (required for `upload`).
    #[serde(default)]
    pub content_base64: Option<String>,
    /// Include hidden files when listing (`list`).
    #[serde(default)]
    pub include_hidden: bool,
}

pub struct Manager {
    cfg: Config,
    policy: PolicyRegistry,
    rate_limiter: InputRateLimiter,
    telemetry: Arc<Telemetry>,
    state_store: Arc<SessionStateStore>,
    step_tracer: Option<Arc<StepTracer>>,
    rustdesk_api: Option<RustDeskApiClient>,
    decision: Option<DecisionClient>,
    ports: Arc<PortAllocator>,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Manager {
    pub fn new(cfg: Config) -> Result<Self, String> {
        let ws_ports = cfg.ws_ports()?;
        let policy = PolicyRegistry::build(&cfg.token, &cfg.agents)?;
        let rustdesk_api = match cfg.rustdesk_api_url.as_deref() {
            Some(url) => Some(RustDeskApiClient::new(url)?),
            None => None,
        };
        let decision = DecisionClient::from_config(&cfg.decision_model)?;
        let state_store = Arc::new(SessionStateStore::load(cfg.sessions_state_file.clone()));
        let step_tracer = cfg.step_trace.clone().map(|p| Arc::new(StepTracer::new(p)));
        Ok(Manager {
            cfg,
            policy,
            rate_limiter: InputRateLimiter::default(),
            telemetry: Arc::new(Telemetry::new()),
            state_store,
            step_tracer,
            rustdesk_api,
            decision,
            ports: Arc::new(PortAllocator::new(ws_ports)),
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn policy(&self) -> &PolicyRegistry {
        &self.policy
    }

    pub fn telemetry(&self) -> &Arc<Telemetry> {
        &self.telemetry
    }

    pub fn rustdesk_api(&self) -> Option<&RustDeskApiClient> {
        self.rustdesk_api.as_ref()
    }

    pub fn decision_client(&self) -> Option<&DecisionClient> {
        self.decision.as_ref()
    }

    /// Optional semantic safety gate powered by `[decision_model]` (`safety_gate = true`).
    /// Returns `Ok(true)` if the model already escalated and approved via webhook, `Ok(false)` to
    /// proceed with normal flow, or `Err(ApiError::forbidden)` when denied.
    async fn check_decision_safety_gate(
        &self,
        actor: &AgentIdentity,
        action: &str,
        detail: &Value,
    ) -> Result<bool, ApiError> {
        let Some(dc) = self.decision.as_ref().filter(|d| d.config().safety_gate) else {
            return Ok(false);
        };
        match dc.evaluate_safety(action, detail).await {
            Ok((SafetyVerdict::Allow, _)) => Ok(false),
            Ok((SafetyVerdict::Deny, conf)) => {
                self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
                Err(ApiError::forbidden(format!(
                    "action '{action}' denied by decision_model safety gate (model={}, confidence={conf:.2})",
                    dc.model()
                )))
            }
            Ok((SafetyVerdict::Escalate, conf)) => {
                if let Some(webhook) = actor.approval_webhook(self.cfg.approval_webhook.as_deref()) {
                    check_approval_webhook(
                        webhook,
                        actor,
                        action,
                        json!({
                            "escalated_by": "decision_model",
                            "confidence": conf,
                            "detail": detail,
                        }),
                    )
                    .await?;
                    Ok(true)
                } else {
                    self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
                    Err(ApiError::forbidden(format!(
                        "action '{action}' escalated by decision_model safety gate (confidence={conf:.2}) but no approval_webhook is configured"
                    )))
                }
            }
            Err(e) => {
                if dc.config().safety_fail_closed {
                    self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
                    Err(ApiError::forbidden(format!(
                        "action '{action}' denied: decision_model safety gate error (fail-closed): {e}"
                    )))
                } else {
                    tracing::warn!(action, error = %e, "decision_model safety gate error (fail-open)");
                    Ok(false)
                }
            }
        }
    }

    pub async fn active_session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    /// Launch a client process and start supervising it (admin identity).
    pub async fn create(&self, body: CreateBody, now: Instant) -> Result<Value, ApiError> {
        self.create_for(body, &AgentIdentity::Admin, now).await
    }

    /// Launch a client process on behalf of `actor`, enforcing per-agent ACLs and quotas.
    pub async fn create_for(&self, body: CreateBody, actor: &AgentIdentity, now: Instant) -> Result<Value, ApiError> {
        // Check concurrency quota for restricted agents.
        if let Some(agent_name) = actor.agent_name() {
            let sessions = self.sessions.lock().await;
            let mut active = 0usize;
            for s in sessions.values() {
                let info = s.info.lock().await;
                if info.owner_agent.as_deref() == Some(agent_name) && info.state != ConnState::Disconnected {
                    active += 1;
                }
            }
            drop(sessions);
            actor.check_session_limit(active)?;
        }

        // Enforce device ACL or ad-hoc permission before touching the device store.
        let mut device = None;
        let mut password = body.password.clone();
        let mut api_target_id: Option<String> = None;
        if let Some(name) = body.device.as_deref() {
            if body.password.is_some() || body.target_id.is_some() {
                return Err(ApiError::bad_request(
                    "device cannot be combined with password or target_id: both come from the device store (server and key may be given to override)",
                ));
            }
            // Non-admin RustDesk users cannot access local gateway devices; resolve directly
            // against their own RustDesk Pro / rustdesk-api address book instead.
            if matches!(actor, AgentIdentity::RustDeskUser { is_admin: false, .. }) {
                if let (Some(api), Some(tok)) = (self.rustdesk_api.as_ref(), actor.rustdesk_access_token()) {
                    let peers = api.list_address_book(tok).await.map_err(ApiError::upstream)?;
                    if let Some(peer) = peers.into_iter().find(|p| p.name == name || p.target_id == name) {
                        api_target_id = Some(peer.target_id);
                    } else {
                        return Err(device_error(DeviceError::NotFound));
                    }
                } else {
                    return Err(device_error(DeviceError::NotFound));
                }
            } else {
                if let Err(e) = actor.can_access_device(name) {
                    self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
                let local_res = open_store(&self.cfg).and_then(|store| {
                    let d = store.get(name)?;
                    let pw = store.password(&d)?;
                    Ok((d, pw.as_str().to_string()))
                });
                match local_res {
                    Ok((d, pw)) => {
                        password = Some(pw);
                        device = Some(d);
                    }
                    Err(DeviceError::NotFound) => {
                        // Fall back to RustDesk Server Pro / rustdesk-api address book if caller is a RustDeskUser.
                        if let (Some(api), Some(tok)) = (self.rustdesk_api.as_ref(), actor.rustdesk_access_token()) {
                            let peers = api.list_address_book(tok).await.map_err(ApiError::upstream)?;
                            if let Some(peer) = peers.into_iter().find(|p| p.name == name || p.target_id == name) {
                                api_target_id = Some(peer.target_id);
                            } else {
                                return Err(device_error(DeviceError::NotFound));
                            }
                        } else {
                            return Err(device_error(DeviceError::NotFound));
                        }
                    }
                    Err(e) => return Err(device_error(e)),
                }
            }
        } else if let Err(e) = actor.can_ad_hoc() {
            self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }

        let target_id = match (device.as_ref(), api_target_id) {
            (Some(d), _) => d.target_id.clone(),
            (None, Some(tid)) => tid,
            (None, None) => body
                .target_id
                .clone()
                .ok_or_else(|| ApiError::bad_request("target_id is required (or device, to use the device store)"))?,
        };
        validate_target_id(&target_id).map_err(ApiError::bad_request)?;
        let server = self.resolve_server(&target_id, body.server.as_deref(), device.as_ref())?;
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
        let extra_auth = ExtraAuth {
            os_username: body.os_username.clone(),
            os_password: body.os_password.clone().map(Zeroizing::new),
            totp: body.totp.clone().map(Zeroizing::new),
            access_token: actor.rustdesk_access_token().map(|s| Zeroizing::new(s.to_string())),
        };
        let ws_port = self
            .ports
            .alloc()
            .ok_or_else(|| ApiError::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, "no free client port in --ws-port-range"))?;
        let ws_bind = "127.0.0.1".to_string();
        let spec = LaunchSpec {
            target_id: &target_id,
            server: server.as_deref(),
            key: key.as_deref(),
            ws_port,
            ws_bind: &ws_bind,
            gateway_pid: std::process::id(),
        };
        let mut argv = expand_command(self.cfg.client_command(), &spec)
            .map_err(|e| ApiError::internal(format!("bad --client-command: {e}")))?;
        let use_json_auth = extra_auth.has_any();
        let use_stdin = use_json_auth || password.is_some();
        if use_json_auth {
            if !argv.iter().any(|a| a == AUTH_JSON_STDIN_FLAG) {
                argv.push(AUTH_JSON_STDIN_FLAG.to_string());
            }
        } else if password.is_some() && !argv.iter().any(|a| a == PASSWORD_STDIN_FLAG) {
            argv.push(PASSWORD_STDIN_FLAG.to_string());
        }
        let mut child = spawn_client(&argv, use_stdin)
            .await
            .map_err(|e| ApiError::internal(format!("failed to launch client: {e}")))?;
        if use_json_auth {
            let line = Zeroizing::new(
                json!({
                    "password": password.as_deref().unwrap_or(""),
                    "os_username": extra_auth.os_username.as_deref().unwrap_or(""),
                    "os_password": extra_auth.os_password.as_deref().map(String::as_str).unwrap_or(""),
                    "totp": extra_auth.totp.as_deref().map(String::as_str).unwrap_or(""),
                    "access_token": extra_auth.access_token.as_deref().map(String::as_str).unwrap_or(""),
                })
                .to_string(),
            );
            send_password_on_stdin(&mut child, &line);
        } else if let Some(pw) = password.as_deref() {
            send_password_on_stdin(&mut child, pw);
        }
        let id = format!("s{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        if let Some(stderr) = child.stderr.take() {
            relay_stderr(stderr, &id);
        }

        let auto_reconnect = body.auto_reconnect.unwrap_or(self.cfg.auto_reconnect);
        let max_reconnect_attempts = body.max_reconnect_attempts.unwrap_or(self.cfg.max_reconnect_attempts);
        let record_now = body.record.unwrap_or(self.cfg.record_all);
        let record_interval_ms = body.record_interval_ms.unwrap_or(self.cfg.record_interval_ms);

        let device_name = device.map(|d| d.name).or_else(|| body.device.clone());
        let reconnect_secret = match &device_name {
            Some(name) if body.password.is_none() => ReconnectSecret::DeviceStore(name.clone()),
            _ => ReconnectSecret::AdHoc(password.map(Zeroizing::new)),
        };
        let reconnect_spec = ReconnectSpec {
            cfg: self.cfg.clone(),
            ports: self.ports.clone(),
            target_id: target_id.clone(),
            server: server.clone(),
            key: key.clone(),
            secret: reconnect_secret,
            extra_auth,
            auto_reconnect,
            max_attempts: max_reconnect_attempts,
            backoff_ms: self.cfg.reconnect_backoff_ms.max(50),
            max_backoff_ms: self.cfg.reconnect_max_backoff_ms.max(self.cfg.reconnect_backoff_ms.max(50)),
            telemetry: self.telemetry.clone(),
            state_store: self.state_store.clone(),
        };

        let created_ms = crate::timeutil::now_ms();
        let owner_agent = actor.agent_name().map(str::to_string);
        let recorder_opt = if record_now {
            let meta = RecordingMeta {
                session_id: id.clone(),
                target_id: target_id.clone(),
                device: device_name.clone(),
                server: server.clone().unwrap_or_default(),
                agent: owner_agent.clone(),
            };
            Some(
                SessionRecorder::start(&self.cfg.recordings_dir_path(), meta, self.cfg.record_video)
                    .map_err(ApiError::internal)?,
            )
        } else {
            None
        };
        let recording_view = recorder_opt.as_ref().map(SessionRecorder::view);
        let recorder = Arc::new(std::sync::Mutex::new(recorder_opt));

        let ten_years = Duration::from_secs(10 * 365 * 86_400);
        let lease = Lease::new(
            self.cfg.idle_lease().unwrap_or(ten_years),
            self.cfg.hard_cap().unwrap_or(ten_years),
            now,
        );
        let info = Arc::new(Mutex::new(SessionInfo {
            id: id.clone(),
            target_id: target_id.clone(),
            server: server.clone().unwrap_or_default(),
            key,
            device: device_name.clone(),
            owner_agent: owner_agent.clone(),
            pid: child.id(),
            created_ms,
            state: ConnState::Connecting,
            last_status: None,
            status_error: None,
            disconnect_reason: None,
            disconnected_ms: None,
            last_action: None,
            last_action_ms: None,
            expired: None,
            lease,
            auto_reconnect,
            max_reconnect_attempts,
            reconnect_count: 0,
            reconnect_attempts: 0,
            reconnected_ms: None,
            verified_ms: None,
            state_changed_on_reconnect: None,
            recording: recording_view,
        }));
        let ws_port_cell = Arc::new(AtomicU16::new(ws_port));
        let (tx, rx) = mpsc::channel(32);
        let poll_connecting = Duration::from_millis(self.cfg.poll_connecting_ms.max(50));
        let poll_connected = Duration::from_millis(self.cfg.poll_connected_ms.max(poll_connecting.as_millis() as u64));
        let fast = Arc::new(std::sync::Mutex::new(SessionFastState::default()));
        tokio::spawn(supervise(
            Owned::Child(child),
            info.clone(),
            recorder.clone(),
            fast.clone(),
            Some(reconnect_spec),
            ws_port_cell.clone(),
            self.telemetry.clone(),
            poll_connecting,
            poll_connected,
            rx,
        ));
        let session = Arc::new(Session {
            info: info.clone(),
            recorder: recorder.clone(),
            fast,
            ws_port: ws_port_cell,
            tx: tx.clone(),
        });
        self.sessions.lock().await.insert(id.clone(), session.clone());
        self.state_store.upsert(PersistedSession {
            ws_port,
            target_id: target_id.clone(),
            server: server.clone().unwrap_or_default(),
            device: device_name,
            owner_agent: owner_agent.clone(),
            created_ms,
            auto_reconnect,
            max_reconnect_attempts,
        });
        if record_now && record_interval_ms > 0 {
            spawn_timelapse_task(session, Duration::from_millis(record_interval_ms));
        }
        self.telemetry.sessions_created.fetch_add(1, Ordering::Relaxed);
        self.telemetry.emit(
            "session_created",
            Some(&id),
            owner_agent.as_deref(),
            json!({"target_id": target_id, "auto_reconnect": auto_reconnect}),
        );
        let pid = info.lock().await.pid;
        info!(session = %id, target = %target_id, ?pid, ws_port, auto_reconnect, "session created");
        let view = info.lock().await.view(now);
        Ok(view)
    }

    fn resolve_server(
        &self,
        target_id: &str,
        request: Option<&str>,
        device: Option<&devices::Device>,
    ) -> Result<Option<String>, ApiError> {
        let given = request.filter(|s| !s.trim().is_empty());
        let server = match (given, device) {
            (Some(s), _) => Some(normalize_server(s.trim())),
            (None, Some(d)) if d.server.is_empty() => None,
            (None, Some(d)) => Some(normalize_server(&d.server)),
            (None, None) if is_direct_ip(target_id) => None,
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
        self.list_for(&AgentIdentity::Admin, now).await
    }

    pub async fn list_for(&self, actor: &AgentIdentity, now: Instant) -> Value {
        let sessions = self.sessions.lock().await;
        let mut views: Vec<Value> = Vec::with_capacity(sessions.len());
        for s in sessions.values() {
            let info = s.info.lock().await;
            if actor.can_access_session(info.owner_agent.as_deref()).is_ok() {
                views.push(info.view(now));
            }
        }
        json!({ "sessions": views })
    }

    async fn get(&self, id: &str) -> Result<Arc<Session>, ApiError> {
        self.sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("session {id} not found")))
    }

    async fn get_for(&self, id: &str, actor: &AgentIdentity) -> Result<Arc<Session>, ApiError> {
        let s = self.get(id).await?;
        let owner = s.info.lock().await.owner_agent.clone();
        actor.can_access_session(owner.as_deref())?;
        Ok(s)
    }

    pub async fn status(&self, id: &str, now: Instant) -> Result<Value, ApiError> {
        self.status_for(id, &AgentIdentity::Admin, now).await
    }

    pub async fn status_for(&self, id: &str, actor: &AgentIdentity, now: Instant) -> Result<Value, ApiError> {
        let s = self.get_for(id, actor).await?;
        let mut view = s.info.lock().await.view(now);
        if let Ok(fast) = s.fast.lock() {
            if let Some(obj) = view.as_object_mut() {
                obj.insert("recent_actions".into(), json!(fast.action_history));
                obj.insert("loop_detector".into(), fast.loop_detector.summary());
            }
        }
        Ok(view)
    }

    /// Sleep up to `dur` in short slices (<= 250ms), returning an error immediately if the
    /// session disconnects or closes before the sleep finishes.
    async fn sleep_while_connected(&self, session: &Session, dur: Duration) -> Result<(), ApiError> {
        if dur.is_zero() {
            return Ok(());
        }
        let deadline = Instant::now() + dur;
        loop {
            let state = session.info.lock().await.state;
            if state != ConnState::Connected {
                return Err(ApiError::conflict(json!({
                    "error": "session disconnected during wait",
                    "state": state.as_str(),
                })));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let step = (deadline - now).min(Duration::from_millis(250));
            tokio::time::sleep(step).await;
        }
    }

    /// List named devices from the local device store (and RustDesk Pro/API address book if
    /// authenticated as a `RustDeskUser`). Never creates store files and never returns secrets.
    pub async fn list_devices_for(&self, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let mut items: Vec<Value> = Vec::new();
        let db = self.cfg.devices_db_path();
        if db.exists() {
            let store = open_store(&self.cfg).map_err(device_error)?;
            let all = store.list().map_err(device_error)?;
            for d in actor.filter_devices(&all) {
                items.push(json!({
                    "name": d.name,
                    "target_id": d.target_id,
                    "server": d.server,
                    "source": "device_store",
                    "created_at": d.created_at,
                    "updated_at": d.updated_at,
                }));
            }
        }
        if let (Some(api), Some(tok)) = (self.rustdesk_api.as_ref(), actor.rustdesk_access_token()) {
            if let Ok(peers) = api.list_address_book(tok).await {
                for p in peers {
                    items.push(json!({
                        "name": p.name,
                        "target_id": p.target_id,
                        "hostname": p.hostname,
                        "platform": p.platform,
                        "tags": p.tags,
                        "source": "rustdesk_api",
                    }));
                }
            }
        }
        Ok(json!({ "devices": items }))
    }

    async fn adopt(&self, ws_port: u16, reply: &Value, now: Instant) -> Value {
        let persisted = self.state_store.get_port(ws_port);
        let target_id = reply.get("target_id").and_then(Value::as_str).unwrap_or_default().to_string();
        let server = reply.get("server").and_then(Value::as_str).unwrap_or_default().to_string();
        let pid = listener_pid(ws_port);
        let id = format!("s{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let ten_years = Duration::from_secs(10 * 365 * 86_400);
        let lease = Lease::new(self.cfg.idle_lease().unwrap_or(ten_years), self.cfg.hard_cap().unwrap_or(ten_years), now);
        let (device, owner_agent, created_ms, auto_reconnect, max_reconnect_attempts) = match persisted {
            Some(p) if p.target_id == target_id => (
                p.device,
                p.owner_agent,
                p.created_ms,
                p.auto_reconnect,
                p.max_reconnect_attempts,
            ),
            _ => (None, None, crate::timeutil::now_ms(), false, 0),
        };
        // Device-store sessions restored from state_store can safely auto-reconnect because
        // credentials are re-decrypted on demand from `devices.db`.
        let reconnect_spec = device.as_ref().map(|dev_name| ReconnectSpec {
            cfg: self.cfg.clone(),
            ports: self.ports.clone(),
            target_id: target_id.clone(),
            server: (!server.is_empty()).then(|| server.clone()),
            key: None,
            secret: ReconnectSecret::DeviceStore(dev_name.clone()),
            extra_auth: ExtraAuth::default(),
            auto_reconnect,
            max_attempts: max_reconnect_attempts,
            backoff_ms: self.cfg.reconnect_backoff_ms.max(50),
            max_backoff_ms: self.cfg.reconnect_max_backoff_ms.max(self.cfg.reconnect_backoff_ms.max(50)),
            telemetry: self.telemetry.clone(),
            state_store: self.state_store.clone(),
        });
        let info = Arc::new(Mutex::new(SessionInfo {
            id: id.clone(),
            target_id,
            server,
            key: None,
            device,
            owner_agent,
            pid,
            created_ms,
            state: ConnState::Connecting,
            last_status: None,
            status_error: None,
            disconnect_reason: None,
            disconnected_ms: None,
            last_action: None,
            last_action_ms: None,
            expired: None,
            lease,
            auto_reconnect: reconnect_spec.as_ref().is_some_and(|s| s.auto_reconnect),
            max_reconnect_attempts,
            reconnect_count: 0,
            reconnect_attempts: 0,
            reconnected_ms: None,
            verified_ms: None,
            state_changed_on_reconnect: None,
            recording: None,
        }));
        let recorder = Arc::new(std::sync::Mutex::new(None));
        apply_status(&mut *info.lock().await, &recorder, &self.telemetry, reply.clone());
        let state = info.lock().await.state;
        let ws_port_cell = Arc::new(AtomicU16::new(ws_port));
        let (tx, rx) = mpsc::channel(32);
        let poll_connecting = Duration::from_millis(self.cfg.poll_connecting_ms.max(50));
        let poll_connected = Duration::from_millis(self.cfg.poll_connected_ms.max(poll_connecting.as_millis() as u64));
        let fast = Arc::new(std::sync::Mutex::new(SessionFastState::default()));
        tokio::spawn(supervise(
            Owned::Adopted(pid.and_then(AdoptedPid::new)),
            info.clone(),
            recorder.clone(),
            fast.clone(),
            reconnect_spec,
            ws_port_cell.clone(),
            self.telemetry.clone(),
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
        self.sessions.lock().await.insert(
            id,
            Arc::new(Session {
                info,
                recorder,
                fast,
                ws_port: ws_port_cell,
                tx,
            }),
        );
        view
    }

    pub async fn adopt_running_clients(&self) -> usize {
        let (lo, hi) = self.ports.ws_ports;
        let mut adopted_ports = Vec::new();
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
                adopted_ports.push(port);
            }
        }
        self.state_store.retain_ports(&adopted_ports);
        adopted_ports.len()
    }

    /// Forward one command to the client (admin identity).
    pub async fn forward(
        &self,
        id: &str,
        value: Value,
        timeout: Duration,
        action: Option<&str>,
        now: Instant,
    ) -> Result<Value, ApiError> {
        self.forward_for(id, value, timeout, action, &AgentIdentity::Admin, now).await
    }

    /// Forward one command to the client on behalf of `actor`.
    pub async fn forward_for(
        &self,
        id: &str,
        value: Value,
        timeout: Duration,
        action: Option<&str>,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        let s = self.get_for(id, actor).await?;
        if action.is_some() {
            let held = s
                .fast
                .lock()
                .ok()
                .map(|f| f.held_modifiers.clone())
                .unwrap_or_default();
            if let Err(e) = actor.check_input_guardrails_with_held(&value, &held) {
                self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
            if let Err(e) = self.rate_limiter.check(actor, now) {
                self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        }
        {
            let info = s.info.lock().await;
            if info.state != ConnState::Connected || info.expired.is_some() {
                return Err(conflict(&info, "session is not connected"));
            }
        }
        let (tx, rx) = oneshot::channel();
        s.tx
            .send(Cmd::Request {
                value: value.clone(),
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
                    // Track held modifier keys only after the input command actually succeeded.
                    if let Ok(mut fast) = s.fast.lock() {
                        match value.get("type").and_then(Value::as_str) {
                            Some("keydown") => {
                                if let Some(k) = value.get("key").and_then(Value::as_str) {
                                    let norm = crate::policy::normalize_key_token(k);
                                    if matches!(norm.as_str(), "ctrl" | "alt" | "shift" | "meta")
                                        && !fast.held_modifiers.contains(&norm)
                                    {
                                        fast.held_modifiers.push(norm);
                                    }
                                }
                            }
                            Some("keyup") => {
                                if let Some(k) = value.get("key").and_then(Value::as_str) {
                                    let norm = crate::policy::normalize_key_token(k);
                                    fast.held_modifiers.retain(|m| m != &norm);
                                }
                            }
                            Some("release_all") => {
                                fast.held_modifiers.clear();
                            }
                            _ => {}
                        }
                    }
                    self.telemetry.inputs_total.fetch_add(1, Ordering::Relaxed);
                    info.last_action = Some(a.to_string());
                    info.last_action_ms = Some(crate::timeutil::now_ms());
                    if let Ok(mut guard) = s.recorder.lock() {
                        if let Some(rec) = guard.as_mut() {
                            rec.record_input(a, &value);
                            info.recording = Some(rec.view());
                        }
                    }
                }
                Ok(v)
            }
            Err(e) => Err(conflict(&info, &e.to_string())),
        }
    }

    /// Capture a screenshot with optional gateway-side resizing, cropping, grayscale, compression,
    /// and frame-generation ETag caching.
    pub async fn screenshot_for(
        &self,
        id: &str,
        opts: ScreenshotOptions,
        timeout: Duration,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        self.screenshot_for_inner(id, opts, timeout, actor, now, true).await
    }

    async fn screenshot_for_inner(
        &self,
        id: &str,
        mut opts: ScreenshotOptions,
        timeout: Duration,
        actor: &AgentIdentity,
        now: Instant,
        apply_defaults: bool,
    ) -> Result<Value, ApiError> {
        if apply_defaults {
            if opts.max_width.is_none() {
                opts.max_width = self.cfg.screenshot_max_width;
            }
            if opts.quality.is_none() {
                opts.quality = self.cfg.screenshot_quality;
            }
        }
        let session = self.get_for(id, actor).await?;

        // Always query headless-client (which caches decoded frames in memory) so we never
        // serve a stale screenshot cached against an outdated poll_status frame_gen.
        let cmd = opts.to_client_command();
        let raw_reply = self.forward_for(id, cmd, timeout, None, actor, now).await?;
        let raw_gen = raw_reply.get("frame_gen").and_then(Value::as_u64).unwrap_or(0);
        if let Some(since) = opts.if_changed_since {
            if raw_gen > 0 && raw_gen <= since {
                return Ok(json!({
                    "type": "screenshot",
                    "unchanged": true,
                    "frame_gen": raw_gen,
                }));
            }
        }
        if raw_gen > 0 {
            let key = opts.cache_key(raw_gen);
            if let Ok(fast) = session.fast.lock() {
                if let Some((cached_key, cached_val)) = &fast.shot_cache {
                    if *cached_key == key {
                        return Ok(cached_val.clone());
                    }
                }
            }
        }

        let raw_w = raw_reply.get("width").and_then(Value::as_u64).map(|v| v as u32);
        let raw_h = raw_reply.get("height").and_then(Value::as_u64).map(|v| v as u32);

        // Optional OCR Set-of-Marks extraction before resize/overlay.
        let mut marks_for_draw: Option<Vec<OcrMark>> = None;
        let mut marks_native: Option<Vec<OcrMark>> = None;
        if opts.ocr_marks && raw_reply.get("type").and_then(Value::as_str) == Some("screenshot") {
            let data_b64 = raw_reply
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::internal("screenshot reply missing data"))?;
            let raw_bytes = STANDARD
                .decode(data_b64)
                .map_err(|e| ApiError::internal(format!("invalid base64 from client: {e}")))?;
            let ocr_png = if let Some(c) = opts.crop {
                let img = image::load_from_memory(&raw_bytes)
                    .map_err(|e| ApiError::internal(format!("failed to decode screenshot for OCR: {e}")))?;
                let (iw, ih) = (img.width(), img.height());
                if c.x >= iw || c.y >= ih {
                    return Err(ApiError::bad_request(format!(
                        "crop origin ({}, {}) is outside image bounds ({iw}x{ih})",
                        c.x, c.y
                    )));
                }
                let cropped = img.crop_imm(c.x, c.y, c.width.min(iw - c.x), c.height.min(ih - c.y));
                let mut buf = Vec::new();
                cropped
                    .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                    .map_err(|e| ApiError::internal(format!("PNG encode for OCR failed: {e}")))?;
                buf
            } else {
                raw_bytes
            };
            let boxes = ocr::run_ocr(&ocr_png).await?;
            let local_marks = ocr::boxes_to_marks(&boxes, 60);
            let (ox, oy) = opts.crop.map(|c| (c.x, c.y)).unwrap_or((0, 0));
            let native: Vec<OcrMark> = local_marks
                .iter()
                .map(|m| OcrMark {
                    id: m.id,
                    text: m.text.clone(),
                    x: m.x.saturating_add(ox),
                    y: m.y.saturating_add(oy),
                    width: m.width,
                    height: m.height,
                    center_x: m.center_x.saturating_add(ox),
                    center_y: m.center_y.saturating_add(oy),
                })
                .collect();
            marks_for_draw = Some(local_marks);
            marks_native = Some(native);
        }

        let mut reply = image_util::postprocess_reply_with_marks(raw_reply, &opts, marks_for_draw.as_deref())?;
        if let Some(ref native) = marks_native {
            reply["marks"] = json!(native);
        }
        if raw_gen > 0 && reply.get("frame_gen").is_none() {
            reply["frame_gen"] = json!(raw_gen);
        }
        if reply.get("type").and_then(Value::as_str) == Some("screenshot") {
            self.telemetry.screenshots_total.fetch_add(1, Ordering::Relaxed);
            // Update native/screenshot dimensions, 32x18 signature, OCR marks, grid dims, and ETag cache.
            let status_dims = {
                let info = session.info.lock().await;
                info.last_status.as_ref().and_then(|s| s.get("screen")).and_then(parse_screen_dims)
            };
            let out_dims = reply
                .get("width")
                .and_then(Value::as_u64)
                .zip(reply.get("height").and_then(Value::as_u64))
                .map(|(w, h)| (w as u32, h as u32));
            let sig = reply
                .get("data")
                .and_then(Value::as_str)
                .and_then(|b64| image_util::signature_32x18(b64).ok());
            if let Ok(mut fast) = session.fast.lock() {
                if let Some(d) = status_dims {
                    fast.native_dims = Some(d);
                } else if fast.native_dims.is_none() {
                    if let (Some(w), Some(h)) = (raw_w, raw_h) {
                        if w > 0 && h > 0 {
                            fast.native_dims = Some((w, h));
                        }
                    }
                }
                // Only update full-frame screenshot dims/signature when not cropped so
                // CoordSpace::Screenshot scaling is never corrupted by crop regions.
                if opts.crop.is_none() {
                    if let Some(d) = out_dims {
                        fast.last_shot_dims = Some(d);
                    }
                    if let Some(s) = sig {
                        fast.last_shot_sig = Some(s);
                    }
                }
                if let Some(native) = marks_native {
                    fast.last_marks = native;
                    fast.last_marks_frame_gen = raw_gen;
                }
                if opts.grid {
                    fast.last_grid_dims = Some(opts.effective_grid_dims());
                    fast.last_grid_crop = opts.crop;
                }
                if raw_gen > 0 {
                    fast.last_frame_gen = raw_gen;
                    fast.shot_cache = Some((opts.cache_key(raw_gen), reply.clone()));
                }
            }
            let rec_view = session
                .recorder
                .lock()
                .ok()
                .and_then(|mut g| g.as_mut().map(|rec| { rec.record_screenshot(&reply); rec.view() }));
            if let Some(view) = rec_view {
                session.info.lock().await.recording = Some(view);
            }
        }
        Ok(reply)
    }

    /// Execute one or a batch of input commands with optional coordinate-space mapping,
    /// clipboard-paste fast-path for long text, visual settle wait, post-action
    /// screenshot, and loop-detection warnings.
    pub async fn input_enhanced_for(
        &self,
        id: &str,
        req: EnhancedInputRequest,
        timeout: Duration,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if req.commands.is_empty() {
            return Err(ApiError::bad_request("commands must not be empty"));
        }
        if req.commands.len() > 100 {
            return Err(ApiError::bad_request("commands batch exceeds maximum of 100 commands"));
        }
        let session = self.get_for(id, actor).await?;
        // Optimistic concurrency guard (`if_frame_gen`) and optional 3rd-strike loop circuit-breaker.
        if let Ok(mut fast) = session.fast.lock() {
            if let Some(expected_gen) = req.if_frame_gen {
                if fast.last_frame_gen > 0 && fast.last_frame_gen != expected_gen {
                    return Err(ApiError::conflict(json!({
                        "error": format!(
                            "stale screen: expected frame_gen {expected_gen}, current frame_gen is {}; take a fresh screenshot before acting",
                            fast.last_frame_gen
                        ),
                        "expected_frame_gen": expected_gen,
                        "current_frame_gen": fast.last_frame_gen,
                    })));
                }
            }
            if req.block_on_loop_stop && fast.loop_detector.verdict() == agent_helpers::LoopVerdict::Stop {
                return Err(ApiError::conflict(json!({
                    "error": "loop circuit-breaker triggered (3+ repeated non-effective actions with no screen change); take a fresh screenshot and try a different approach",
                    "loop_verdict": "stop",
                })));
            }
            fast.consecutive_wait_ms = 0;
        }
        let (native_dims, shot_dims, peer_platform) = {
            let info = session.info.lock().await;
            let status_dims = info.last_status.as_ref().and_then(|s| s.get("screen")).and_then(parse_screen_dims);
            let platform = info
                .last_status
                .as_ref()
                .and_then(|s| s.get("peer_platform"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let (fast_native, fast_shot) = session
                .fast
                .lock()
                .ok()
                .map(|f| (f.native_dims, f.last_shot_dims))
                .unwrap_or((None, None));
            (status_dims.or(fast_native), fast_shot, platform)
        };

        let action_start = Instant::now();
        let delay = Duration::from_millis(req.delay_ms.min(5_000));
        let mut results = Vec::with_capacity(req.commands.len());
        let mut last_cmd = Value::Null;
        let mut last_kind = String::new();

        for (idx, raw_cmd) in req.commands.iter().enumerate() {
            let (validated, kind) = crate::http::input_command(raw_cmd)?;
            let mapped = agent_helpers::map_command_coords(&validated, req.coord_space, native_dims, shot_dims)?;
            last_cmd = mapped.clone();
            last_kind = kind.clone();

            let reply = if kind == "type" {
                let raw_text = mapped.get("text").and_then(Value::as_str).unwrap_or("");
                let clean_text = agent_helpers::sanitize_type_text(raw_text);
                let submit = mapped.get("submit").and_then(Value::as_bool).unwrap_or(false);
                let shift_enter = req.shift_enter_newlines
                    || mapped
                        .get("shift_enter_newlines")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let use_paste = req
                    .paste_threshold
                    .is_some_and(|th| th > 0 && clean_text.chars().count() >= th);
                let mut res = if use_paste {
                    self.clipboard_set_for(id, Some(&clean_text), None, actor, Instant::now()).await?;
                    let modifier = if peer_platform.contains("mac") { "meta" } else { "ctrl" };
                    let paste_cmd = json!({"type": "hotkey", "key": "v", "modifiers": [modifier]});
                    self.forward_for(id, paste_cmd, timeout, Some("type"), actor, Instant::now()).await?
                } else if shift_enter && clean_text.contains('\n') {
                    let lines: Vec<&str> = clean_text.split('\n').collect();
                    let mut last_res = json!({"type": "ok"});
                    for (li, line) in lines.iter().enumerate() {
                        if !line.is_empty() {
                            last_res = self
                                .forward_for(
                                    id,
                                    json!({"type": "type", "text": line}),
                                    timeout,
                                    Some("type"),
                                    actor,
                                    Instant::now(),
                                )
                                .await?;
                        }
                        if li + 1 < lines.len() {
                            last_res = self
                                .forward_for(
                                    id,
                                    json!({"type": "hotkey", "key": "Return", "modifiers": ["shift"]}),
                                    timeout,
                                    Some("hotkey"),
                                    actor,
                                    Instant::now(),
                                )
                                .await?;
                        }
                    }
                    last_res
                } else {
                    // Strip gateway-only fields before forwarding to headless-client.
                    let mut fwd = mapped.clone();
                    if let Some(o) = fwd.as_object_mut() {
                        o.insert("text".into(), json!(clean_text));
                        o.remove("submit");
                        o.remove("shift_enter_newlines");
                    }
                    self.forward_for(id, fwd, timeout, Some(&kind), actor, now).await?
                };
                if submit {
                    res = self
                        .forward_for(
                            id,
                            json!({"type": "key", "key": "Return"}),
                            timeout,
                            Some("key"),
                            actor,
                            Instant::now(),
                        )
                        .await?;
                }
                res
            } else if kind == "tripleclick" {
                let x = mapped
                    .get("x")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| ApiError::bad_request("tripleclick requires integer x and y"))?;
                let y = mapped
                    .get("y")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| ApiError::bad_request("tripleclick requires integer x and y"))?;
                let held_mods = extract_pointer_modifiers(&mapped);
                self.hold_modifiers_for(id, &held_mods, timeout, actor).await?;
                let mut res = Ok(json!({"type": "ok"}));
                for click_i in 0..3 {
                    match self
                        .forward_for(
                            id,
                            json!({"type": "click", "x": x, "y": y}),
                            timeout,
                            Some("tripleclick"),
                            actor,
                            Instant::now(),
                        )
                        .await
                    {
                        Ok(r) => res = Ok(r),
                        Err(e) => {
                            res = Err(e);
                            break;
                        }
                    }
                    if click_i < 2 {
                        if let Err(e) = self.sleep_while_connected(&session, Duration::from_millis(40)).await {
                            res = Err(e);
                            break;
                        }
                    }
                }
                self.release_modifiers_for(id, &held_mods, timeout, actor).await;
                res?
            } else if kind == "middleclick" {
                let x = mapped
                    .get("x")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| ApiError::bad_request("middleclick requires integer x and y"))?;
                let y = mapped
                    .get("y")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| ApiError::bad_request("middleclick requires integer x and y"))?;
                let held_mods = extract_pointer_modifiers(&mapped);
                self.hold_modifiers_for(id, &held_mods, timeout, actor).await?;
                let down = self
                    .forward_for(
                        id,
                        json!({"type": "mousedown", "x": x, "y": y, "button": "middle"}),
                        timeout,
                        Some("middleclick"),
                        actor,
                        Instant::now(),
                    )
                    .await;
                let res = match down {
                    Ok(_) => {
                        self.forward_for(
                            id,
                            json!({"type": "mouseup", "x": x, "y": y, "button": "middle"}),
                            timeout,
                            Some("middleclick"),
                            actor,
                            Instant::now(),
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                self.release_modifiers_for(id, &held_mods, timeout, actor).await;
                res?
            } else if kind == "drag_path" || (kind == "drag" && mapped.get("waypoints").is_some()) {
                let wps = agent_helpers::parse_waypoints(&mapped)?;
                let legs = wps.len().saturating_sub(1);
                let steps = agent_helpers::steps_per_leg(
                    legs,
                    mapped.get("steps").and_then(Value::as_u64).map(|v| v as usize),
                );
                let step_delay_ms = mapped
                    .get("step_delay_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(12)
                    .min(200);
                let button = mapped.get("button").and_then(Value::as_str).unwrap_or("left");
                let held_mods = extract_pointer_modifiers(&mapped);
                let pts = agent_helpers::interpolate_waypoints(&wps, steps);
                let (x0, y0) = pts[0];
                self.hold_modifiers_for(id, &held_mods, timeout, actor).await?;
                if let Err(e) = self
                    .forward_for(
                        id,
                        json!({"type": "mousedown", "x": x0, "y": y0, "button": button}),
                        timeout,
                        Some("drag_path"),
                        actor,
                        Instant::now(),
                    )
                    .await
                {
                    self.release_modifiers_for(id, &held_mods, timeout, actor).await;
                    return Err(e);
                }
                let (mut last_x, mut last_y) = (x0, y0);
                let mut move_err: Option<ApiError> = None;
                for &(px, py) in pts.iter().skip(1) {
                    if step_delay_ms > 0 {
                        if let Err(e) = self
                            .sleep_while_connected(&session, Duration::from_millis(step_delay_ms))
                            .await
                        {
                            move_err = Some(e);
                            break;
                        }
                    }
                    match self
                        .forward_for(
                            id,
                            json!({"type": "mousemove", "x": px, "y": py, "button": button}),
                            timeout,
                            Some("drag_path"),
                            actor,
                            Instant::now(),
                        )
                        .await
                    {
                        Ok(_) => {
                            last_x = px;
                            last_y = py;
                        }
                        Err(e) => {
                            move_err = Some(e);
                            break;
                        }
                    }
                }
                // Always release mouse button at last reached waypoint and release held modifiers.
                let up_res = self
                    .forward_for(
                        id,
                        json!({"type": "mouseup", "x": last_x, "y": last_y, "button": button}),
                        timeout,
                        Some("drag_path"),
                        actor,
                        Instant::now(),
                    )
                    .await;
                self.release_modifiers_for(id, &held_mods, timeout, actor).await;
                if let Some(e) = move_err {
                    return Err(e);
                }
                up_res?
            } else if matches!(kind.as_str(), "click" | "doubleclick" | "rightclick" | "drag")
                && mapped.get("modifiers").is_some()
            {
                let held_mods = extract_pointer_modifiers(&mapped);
                let mut fwd = mapped.clone();
                if let Some(o) = fwd.as_object_mut() {
                    o.remove("modifiers");
                }
                self.hold_modifiers_for(id, &held_mods, timeout, actor).await?;
                let res = self
                    .forward_for(id, fwd, timeout, Some(&kind), actor, Instant::now())
                    .await;
                self.release_modifiers_for(id, &held_mods, timeout, actor).await;
                res?
            } else {
                self.forward_for(id, mapped, timeout, Some(&kind), actor, Instant::now()).await?
            };
            results.push(reply);
            if idx + 1 < req.commands.len() {
                if req.settle_between_batch {
                    let sub_max = Duration::from_millis(req.wait_settle_ms.unwrap_or(500).min(2_000));
                    let sub_start = Instant::now();
                    let mut sub_det = image_util::SettleDetector::with_preset(sub_max, image_util::SettlePreset::Fast);
                    loop {
                        let shot = self
                            .screenshot_for(id, req.screenshot_opts.clone(), Duration::from_secs(10), actor, Instant::now())
                            .await?;
                        let sig = shot
                            .get("data")
                            .and_then(Value::as_str)
                            .and_then(|b64| image_util::signature_32x18(b64).ok())
                            .unwrap_or_default();
                        if sub_det.observe(sub_start.elapsed(), &sig) {
                            break;
                        }
                        self.sleep_while_connected(&session, Duration::from_millis(60)).await?;
                    }
                } else if !delay.is_zero() {
                    self.sleep_while_connected(&session, delay).await?;
                }
            }
        }

        // Optional visual settle wait (`SettleDetector`) or legacy fixed sleep + post-action screenshot.
        let mut post_shot: Option<Value> = None;
        let mut settled_ms: Option<u64> = None;
        let mut settle_outcome = SettleOutcome::None;
        if let Some(max_ms) = req.wait_settle_ms {
            let capped_ms = max_ms.min(30_000);
            let start = Instant::now();
            let mut detector = image_util::SettleDetector::with_preset(Duration::from_millis(capped_ms), req.settle_preset);
            let poll = Duration::from_millis(80);
            loop {
                let shot = self
                    .screenshot_for(id, req.screenshot_opts.clone(), Duration::from_secs(10), actor, Instant::now())
                    .await?;
                let sig = shot
                    .get("data")
                    .and_then(Value::as_str)
                    .and_then(|b64| image_util::signature_32x18(b64).ok())
                    .unwrap_or_default();
                let elapsed = start.elapsed();
                post_shot = Some(shot);
                if detector.observe(elapsed, &sig) {
                    settled_ms = Some(elapsed.as_millis() as u64);
                    settle_outcome = detector.outcome(elapsed);
                    break;
                }
                self.sleep_while_connected(&session, poll).await?;
            }
        } else if let Some(ms) = req.screenshot_after_ms {
            if ms > 0 {
                self.sleep_while_connected(&session, Duration::from_millis(ms.min(10_000)))
                    .await?;
            }
            if req.return_screenshot {
                post_shot = Some(
                    self.screenshot_for(id, req.screenshot_opts.clone(), Duration::from_secs(10), actor, Instant::now())
                        .await?,
                );
            }
        } else if req.return_screenshot {
            post_shot = Some(
                self.screenshot_for(id, req.screenshot_opts.clone(), Duration::from_secs(10), actor, Instant::now())
                    .await?,
            );
        }

        // Loop detection check against the latest 32x18 screen signature.
        let post_sig = post_shot
            .as_ref()
            .and_then(|s| s.get("data"))
            .and_then(Value::as_str)
            .and_then(|b64| image_util::signature_32x18(b64).ok());
        let loop_verdict = session
            .fast
            .lock()
            .ok()
            .map(|mut fast| {
                let sig_ref = post_sig.as_deref().or(fast.last_shot_sig.as_deref()).map(|s| s.to_vec());
                fast.loop_detector.record(&last_cmd, native_dims, sig_ref.as_deref())
            })
            .unwrap_or(agent_helpers::LoopVerdict::Ok);

        // Record content-free step trace & per-session compact action history.
        let coords = last_cmd
            .get("x")
            .or_else(|| last_cmd.get("x1"))
            .and_then(Value::as_i64)
            .zip(
                last_cmd
                    .get("y")
                    .or_else(|| last_cmd.get("y1"))
                    .and_then(Value::as_i64),
            );
        let text_len = last_cmd
            .get("text")
            .and_then(Value::as_str)
            .map(|s| s.chars().count());
        let key = last_cmd
            .get("key")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let trace_entry = StepTraceEntry {
            ts_ms: crate::timeutil::now_ms(),
            session_id: id.to_string(),
            agent: actor.agent_name().map(ToString::to_string),
            kind: if req.commands.len() > 1 {
                format!("batch:{last_kind}")
            } else {
                last_kind
            },
            coords,
            text_len,
            key,
            duration_ms: action_start.elapsed().as_millis() as u64,
            settle: settle_outcome,
            settled_ms,
            ok: true,
            loop_verdict: if loop_verdict == agent_helpers::LoopVerdict::Ok {
                None
            } else {
                Some(loop_verdict.as_str())
            },
        };
        if let Some(tracer) = &self.step_tracer {
            tracer.record(&trace_entry);
        }
        if let Ok(mut fast) = session.fast.lock() {
            let hist_entry = ActionHistoryEntry::from(&trace_entry);
            fast.action_seq = fast.action_seq.saturating_add(1);
            let seq = fast.action_seq;
            fast.action_history.push_back(hist_entry.clone());
            while fast.action_history.len() > MAX_ACTION_HISTORY {
                fast.action_history.pop_front();
            }
            fast.full_history.push_back((seq, hist_entry));
            while fast.full_history.len() > MAX_FULL_HISTORY {
                fast.full_history.pop_front();
            }
        }

        let mut out = if results.len() == 1 {
            results.pop().unwrap_or_else(|| json!({"type": "ok"}))
        } else {
            json!({
                "type": "ok",
                "executed": results.len(),
                "results": results,
            })
        };
        if let Some(ms) = settled_ms {
            out["settled_ms"] = json!(ms);
            out["settle_outcome"] = json!(settle_outcome);
        }
        if let Some(msg) = loop_verdict.message() {
            out["loop_warning"] = json!(msg);
        }
        if req.return_screenshot {
            if let Some(shot) = post_shot {
                out["screenshot"] = shot;
            }
        }
        Ok(out)
    }

    /// Queryable, paginated content-free action history for one session.
    pub async fn session_history_for(
        &self,
        id: &str,
        query: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
        actor: &AgentIdentity,
    ) -> Result<Value, ApiError> {
        let session = self.get_for(id, actor).await?;
        let cap = limit.clamp(1, 100);
        let q = query.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let (entries, total, loop_state) = session
            .fast
            .lock()
            .map(|fast| {
                let total = fast.full_history.len();
                let items: Vec<Value> = fast
                    .full_history
                    .iter()
                    .rev()
                    .filter(|(seq, _)| before_seq.map(|b| *seq < b).unwrap_or(true))
                    .filter(|(_, entry)| {
                        let Some(q) = q.as_deref() else { return true };
                        entry.kind.to_ascii_lowercase().contains(q)
                            || entry
                                .key
                                .as_deref()
                                .map(|k| k.to_ascii_lowercase().contains(q))
                                .unwrap_or(false)
                            || format!("{:?}", entry.settle).to_ascii_lowercase().contains(q)
                    })
                    .take(cap)
                    .map(|(seq, entry)| {
                        let mut v = serde_json::to_value(entry).unwrap_or_else(|_| json!({}));
                        if let Some(o) = v.as_object_mut() {
                            o.insert("seq".into(), json!(seq));
                        }
                        v
                    })
                    .collect();
                (items, total, fast.loop_detector.summary())
            })
            .unwrap_or_else(|_| (Vec::new(), 0, json!({})));
        let next_before = entries.last().and_then(|e| e.get("seq")).and_then(Value::as_u64);
        Ok(json!({
            "session_id": id,
            "total": total,
            "count": entries.len(),
            "next_before": next_before,
            "loop_detector": loop_state,
            "entries": entries,
        }))
    }

    async fn hold_modifiers_for(
        &self,
        id: &str,
        mods: &[String],
        timeout: Duration,
        actor: &AgentIdentity,
    ) -> Result<(), ApiError> {
        for (i, m) in mods.iter().enumerate() {
            if let Err(e) = self
                .forward_for(
                    id,
                    json!({"type": "keydown", "key": m}),
                    timeout,
                    Some("keydown"),
                    actor,
                    Instant::now(),
                )
                .await
            {
                self.release_modifiers_for(id, &mods[..i], timeout, actor).await;
                return Err(e);
            }
        }
        Ok(())
    }

    async fn release_modifiers_for(
        &self,
        id: &str,
        mods: &[String],
        timeout: Duration,
        actor: &AgentIdentity,
    ) {
        for m in mods.iter().rev() {
            let _ = self
                .forward_for(
                    id,
                    json!({"type": "keyup", "key": m}),
                    timeout,
                    Some("keyup"),
                    actor,
                    Instant::now(),
                )
                .await;
        }
    }

    async fn enrich_approval_detail(&self, id: Option<&str>, mut base: Value) -> Value {
        let Some(sid) = id else {
            return base;
        };
        if let Ok(session) = self.get(sid).await {
            let (target_id, device) = {
                let info = session.info.lock().await;
                (info.target_id.clone(), info.device.clone())
            };
            let recent: Vec<ActionHistoryEntry> = session
                .fast
                .lock()
                .ok()
                .map(|f| f.action_history.iter().rev().take(5).cloned().collect())
                .unwrap_or_default();
            if let Some(o) = base.as_object_mut() {
                o.insert("target_id".into(), json!(target_id));
                if let Some(dev) = device {
                    o.insert("device".into(), json!(dev));
                }
                if !recent.is_empty() {
                    o.insert("recent_actions".into(), json!(recent));
                }
            }
        }
        base
    }

    /// Run OCR on a fresh PNG screenshot and return fuzzy-ranked matches for `query`.
    #[allow(clippy::too_many_arguments)]
    pub async fn find_text_for(
        &self,
        id: &str,
        query: &str,
        max_results: usize,
        min_score: u32,
        case_sensitive: bool,
        crop: Option<image_util::CropRect>,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if query.trim().is_empty() {
            return Err(ApiError::bad_request("query must not be empty"));
        }
        let opts = ScreenshotOptions {
            format: Some(image_util::ImageFormatKind::Png),
            crop,
            ..Default::default()
        };
        // Always capture at native resolution for OCR so returned coordinates are never shifted by
        // gateway `screenshot_max_width` downscaling.
        let shot = self
            .screenshot_for_inner(id, opts, Duration::from_secs(10), actor, now, false)
            .await?;
        let b64 = shot
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::upstream("screenshot missing image data"))?;
        let png_bytes = STANDARD
            .decode(b64)
            .map_err(|e| ApiError::internal(format!("OCR screenshot decode: {e}")))?;
        let boxes = ocr::run_ocr(&png_bytes).await?;
        let (ox, oy) = crop.map(|c| (c.x, c.y)).unwrap_or((0, 0));
        let mut matches = ocr::rank_boxes(query, &boxes, min_score, case_sensitive, max_results);
        let mut semantic_meta: Option<Value> = None;
        if let Some(dc) = self.decision.as_ref().filter(|d| d.config().ocr_semantic_fallback) {
            let threshold = dc.config().ocr_fallback_threshold;
            let ambiguous_tie = matches.len() >= 2
                && matches[0].score == matches[1].score
                && matches[0].score < 100;
            let needs_fallback = matches.is_empty()
                || matches[0].score < threshold
                || ambiguous_tie;
            if needs_fallback && !boxes.is_empty() {
                match dc.pick_ocr_match(query, &boxes).await {
                    Ok(Some((idx, conf))) => {
                        if let Some(b) = boxes.get(idx) {
                            let (cx, cy) = b.center();
                            let semantic_match = ocr::RankedTextMatch {
                                text: b.text.clone(),
                                x: b.x,
                                y: b.y,
                                width: b.width,
                                height: b.height,
                                center_x: cx,
                                center_y: cy,
                                score: (conf * 100.0).round().clamp(1.0, 100.0) as u32,
                                confidence: b.confidence,
                            };
                            matches.retain(|m| !(m.x == semantic_match.x && m.y == semantic_match.y && m.text == semantic_match.text));
                            matches.insert(0, semantic_match);
                            matches.truncate(max_results.max(1));
                            semantic_meta = Some(json!({
                                "used": true,
                                "model": dc.model(),
                                "confidence": (conf * 1000.0).round() / 1000.0,
                            }));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::debug!(query, error = %e, "decision_model OCR semantic fallback failed");
                    }
                }
            }
        }
        if ox > 0 || oy > 0 {
            for m in &mut matches {
                m.x = m.x.saturating_add(ox);
                m.y = m.y.saturating_add(oy);
                m.center_x = m.center_x.saturating_add(ox);
                m.center_y = m.center_y.saturating_add(oy);
            }
        }
        let mut resp = json!({
            "query": query,
            "count": matches.len(),
            "frame_gen": shot.get("frame_gen").cloned().unwrap_or(Value::Null),
            "matches": matches,
        });
        if let (Some(obj), Some(meta)) = (resp.as_object_mut(), semantic_meta) {
            obj.insert("semantic_match".into(), meta);
        }
        Ok(resp)
    }

    /// Find UI text via OCR + fuzzy ranker and click the `occurrence`-th best match.
    #[allow(clippy::too_many_arguments)]
    pub async fn click_text_for(
        &self,
        id: &str,
        query: &str,
        occurrence: usize,
        button: &str,
        min_score: u32,
        case_sensitive: bool,
        dry_run: bool,
        if_frame_gen: Option<u64>,
        wait_settle_ms: Option<u64>,
        return_screenshot: bool,
        screenshot_opts: ScreenshotOptions,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        let found = self
            .find_text_for(id, query, occurrence.saturating_add(10), min_score, case_sensitive, None, actor, now)
            .await?;
        let matches = found["matches"].as_array().cloned().unwrap_or_default();
        let chosen = matches.get(occurrence).ok_or_else(|| {
            ApiError::not_found(format!(
                "no OCR match #{occurrence} found for \"{query}\" (total matches: {})",
                matches.len()
            ))
        })?;
        let cx = chosen["center_x"].as_i64().unwrap_or(0);
        let cy = chosen["center_y"].as_i64().unwrap_or(0);
        if dry_run {
            return Ok(json!({
                "type": "ok",
                "dry_run": true,
                "clicked": false,
                "match": chosen,
                "x": cx,
                "y": cy,
            }));
        }
        let click_cmd = click_command_for_button(button, cx, cy)?;
        let req = EnhancedInputRequest {
            commands: vec![click_cmd],
            wait_settle_ms,
            return_screenshot,
            screenshot_opts,
            if_frame_gen,
            ..Default::default()
        };
        let mut res = self
            .input_enhanced_for(id, req, Duration::from_secs(3), actor, Instant::now())
            .await?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("clicked".into(), json!(true));
            obj.insert("match".into(), chosen.clone());
            obj.insert("x".into(), json!(cx));
            obj.insert("y".into(), json!(cy));
        }
        Ok(res)
    }

    /// Click either a numbered OCR Set-of-Marks target (`mark: 3`) or a grid cell (`cell: "C4"`)
    /// from the session's most recent annotated screenshot.
    #[allow(clippy::too_many_arguments)]
    pub async fn click_mark_for(
        &self,
        id: &str,
        mark: Option<u32>,
        cell: Option<&str>,
        button: &str,
        allow_stale: bool,
        if_frame_gen: Option<u64>,
        wait_settle_ms: Option<u64>,
        return_screenshot: bool,
        screenshot_opts: ScreenshotOptions,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        let session = self.get_for(id, actor).await?;
        let (x, y, target_meta) = match (mark, cell) {
            (Some(mark_id), None) => {
                let found = {
                    let fast = session
                        .fast
                        .lock()
                        .map_err(|_| ApiError::internal("session fast state poisoned"))?;
                    if !allow_stale
                        && fast.last_marks_frame_gen > 0
                        && fast.last_frame_gen > fast.last_marks_frame_gen
                    {
                        return Err(ApiError::conflict(json!({
                            "error": format!(
                                "mark #{mark_id} is stale (captured at frame_gen {}, current frame_gen is {}); take a fresh screenshot with ocr_marks=true or pass allow_stale=true",
                                fast.last_marks_frame_gen, fast.last_frame_gen
                            ),
                            "marks_frame_gen": fast.last_marks_frame_gen,
                            "current_frame_gen": fast.last_frame_gen,
                        })));
                    }
                    fast.last_marks.iter().find(|m| m.id == mark_id).cloned().ok_or_else(|| {
                        ApiError::not_found(format!(
                            "mark #{mark_id} not found (take a screenshot with ocr_marks=true first)"
                        ))
                    })?
                };
                (found.center_x as i64, found.center_y as i64, json!({"mark": found}))
            }
            (None, Some(cell_str)) => {
                let (native_dims, grid_dims, grid_crop) = {
                    let info = session.info.lock().await;
                    let status_dims = info
                        .last_status
                        .as_ref()
                        .and_then(|s| s.get("screen"))
                        .and_then(parse_screen_dims);
                    let (fnat, fgrid, fcrop) = session
                        .fast
                        .lock()
                        .ok()
                        .map(|f| (f.native_dims, f.last_grid_dims, f.last_grid_crop))
                        .unwrap_or((None, None, None));
                    (status_dims.or(fnat), fgrid.unwrap_or((8, 6)), fcrop)
                };
                let (nw, nh) = native_dims.ok_or_else(|| {
                    ApiError::bad_request("grid click requires known screen dimensions (take a screenshot first)")
                })?;
                let (cx, cy) = if let Some(c) = grid_crop {
                    let cw = c.width.min(nw.saturating_sub(c.x)).max(1);
                    let ch = c.height.min(nh.saturating_sub(c.y)).max(1);
                    let (lx, ly) = image_util::parse_grid_cell(cell_str, cw, ch, grid_dims.0, grid_dims.1)?;
                    (lx.saturating_add(c.x as i64), ly.saturating_add(c.y as i64))
                } else {
                    image_util::parse_grid_cell(cell_str, nw, nh, grid_dims.0, grid_dims.1)?
                };
                (cx, cy, json!({"cell": cell_str.to_ascii_uppercase(), "grid": [grid_dims.0, grid_dims.1]}))
            }
            (Some(_), Some(_)) => {
                return Err(ApiError::bad_request("specify either `mark` or `cell`, not both"));
            }
            (None, None) => {
                return Err(ApiError::bad_request("either `mark` or `cell` is required"));
            }
        };
        let click_cmd = click_command_for_button(button, x, y)?;
        let req = EnhancedInputRequest {
            commands: vec![click_cmd],
            wait_settle_ms,
            return_screenshot,
            screenshot_opts,
            if_frame_gen,
            ..Default::default()
        };
        let mut res = self
            .input_enhanced_for(id, req, Duration::from_secs(3), actor, now)
            .await?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("x".into(), json!(x));
            obj.insert("y".into(), json!(y));
            obj.insert("target".into(), target_meta);
        }
        Ok(res)
    }

    /// Read the remote clipboard (returns `{"type":"clipboard","text":"..."}`).
    pub async fn clipboard_get_for(&self, id: &str, actor: &AgentIdentity, now: Instant) -> Result<Value, ApiError> {
        actor.can_clipboard()?;
        let reply = self
            .forward_for(id, json!({"type": "clipboard_get"}), CLIPBOARD_TIMEOUT, None, actor, now)
            .await?;
        if let Ok(s) = self.get(id).await {
            let byte_len = reply.get("text").and_then(Value::as_str).map_or(0, str::len);
            let rec_view = s
                .recorder
                .lock()
                .ok()
                .and_then(|mut g| g.as_mut().map(|rec| { rec.record_clipboard("get", byte_len); rec.view() }));
            if let Some(view) = rec_view {
                s.info.lock().await.recording = Some(view);
            }
        }
        Ok(reply)
    }

    /// Write text and/or a base64 PNG image to the remote clipboard.
    pub async fn clipboard_set_for(
        &self,
        id: &str,
        text: Option<&str>,
        image_base64: Option<&str>,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if let Err(e) = actor.can_clipboard() {
            self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        if text.is_none() && image_base64.is_none() {
            return Err(ApiError::bad_request("clipboard set requires text or image_base64"));
        }
        let mut cmd = json!({"type": "clipboard_set"});
        let mut byte_len = 0usize;
        if let Some(t) = text {
            cmd["text"] = json!(t);
            byte_len += t.len();
        }
        if let Some(img) = image_base64 {
            let decoded = STANDARD
                .decode(img)
                .map_err(|e| ApiError::bad_request(format!("invalid image_base64: {e}")))?;
            if decoded.len() > self.cfg.max_file_transfer_bytes {
                return Err(ApiError::bad_request("clipboard image exceeds max_file_transfer_bytes"));
            }
            cmd["image_base64"] = json!(img);
            byte_len += decoded.len();
        }
        let reply = self
            .forward_for(id, cmd, CLIPBOARD_TIMEOUT, None, actor, now)
            .await?;
        if let Ok(s) = self.get(id).await {
            let rec_view = s
                .recorder
                .lock()
                .ok()
                .and_then(|mut g| g.as_mut().map(|rec| { rec.record_clipboard("set", byte_len); rec.view() }));
            if let Some(view) = rec_view {
                s.info.lock().await.recording = Some(view);
            }
        }
        Ok(reply)
    }

    /// Switch active remote monitor (`0`-based display index).
    pub async fn switch_display_for(
        &self,
        id: &str,
        display: i32,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if display < 0 {
            return Err(ApiError::bad_request("display index must be >= 0"));
        }
        let reply = self
            .forward_for(
                id,
                json!({"type": "switch_display", "display": display}),
                Duration::from_secs(5),
                None,
                actor,
                now,
            )
            .await?;
        if let Ok(s) = self.get(id).await {
            if let Ok(mut fast) = s.fast.lock() {
                fast.reset_for_display_or_reconnect();
            }
        }
        Ok(reply)
    }

    /// Execute or interact with a native remote terminal (`ConnType::TERMINAL`).
    pub async fn terminal_for(
        &self,
        id: &str,
        req: TerminalRequest,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if let Err(e) = actor.can_terminal() {
            self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        // Verify session existence & ownership BEFORE invoking safety gate or approval webhook.
        let _ = self.get_for(id, actor).await?;
        let gate_detail = json!({
            "session_id": id,
            "action": req.action,
            "command": req.command,
        });
        let escalated = self
            .check_decision_safety_gate(actor, "terminal", &gate_detail)
            .await?;
        if !escalated {
            if let Some(webhook) = actor.approval_webhook(self.cfg.approval_webhook.as_deref()) {
                let enriched = self
                    .enrich_approval_detail(Some(id), json!({"session_id": id, "action": req.action}))
                    .await;
                check_approval_webhook(webhook, actor, "terminal", enriched).await?;
            }
        }
        let cmd = match req.action.as_str() {
            "exec" => {
                let command = req
                    .command
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| ApiError::bad_request("command is required when terminal action is 'exec'"))?;
                json!({"type": "terminal_exec", "command": command, "timeout_ms": req.timeout_ms.unwrap_or(15_000)})
            }
            "open" => json!({"type": "terminal_open", "rows": req.rows.unwrap_or(24), "cols": req.cols.unwrap_or(80)}),
            "write" => {
                let data = req
                    .data
                    .as_deref()
                    .ok_or_else(|| ApiError::bad_request("data is required when terminal action is 'write'"))?;
                json!({"type": "terminal_write", "data": data})
            }
            "read" => json!({"type": "terminal_read", "timeout_ms": req.timeout_ms.unwrap_or(1_500)}),
            "close" => json!({"type": "terminal_close"}),
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown terminal action \"{other}\"; allowed: exec, open, write, read, close"
                )));
            }
        };
        let reply = self.forward_for(id, cmd, TERMINAL_TIMEOUT, None, actor, now).await?;
        self.telemetry.terminal_ops_total.fetch_add(1, Ordering::Relaxed);
        Ok(reply)
    }

    /// Invoke a remote system/power action (`lock_screen`, `ctrl_alt_del`, `restart`, `wol`).
    pub async fn system_action_for(
        &self,
        id: Option<&str>,
        req: SystemActionRequest,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if let Err(e) = actor.can_system_actions() {
            self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        if let Some(sid) = id {
            let _ = self.get_for(sid, actor).await?;
        }
        let gate_detail = json!({"session_id": id, "action": req.action});
        let escalated = self
            .check_decision_safety_gate(actor, "system_action", &gate_detail)
            .await?;
        if !escalated {
            if let Some(webhook) = actor.approval_webhook(self.cfg.approval_webhook.as_deref()) {
                let enriched = self.enrich_approval_detail(id, gate_detail).await;
                check_approval_webhook(webhook, actor, "system_action", enriched).await?;
            }
        }
        match req.action.as_str() {
            "wol" => {
                let mac = req
                    .mac
                    .as_deref()
                    .ok_or_else(|| ApiError::bad_request("mac is required for action 'wol'"))?;
                wol::send_wol(mac, req.broadcast.as_deref()).map_err(ApiError::bad_request)?;
                self.telemetry.system_actions_total.fetch_add(1, Ordering::Relaxed);
                Ok(json!({"type": "ok", "action": "wol", "mac": mac}))
            }
            "lock_screen" | "ctrl_alt_del" | "restart" => {
                let sid = id.ok_or_else(|| {
                    ApiError::bad_request(format!("session id is required for system action '{}'", req.action))
                })?;
                let reply = self
                    .forward_for(
                        sid,
                        json!({"type": "system_action", "action": req.action}),
                        Duration::from_secs(5),
                        None,
                        actor,
                        now,
                    )
                    .await?;
                self.telemetry.system_actions_total.fetch_add(1, Ordering::Relaxed);
                Ok(reply)
            }
            other => Err(ApiError::bad_request(format!(
                "unknown system action \"{other}\"; allowed: lock_screen, ctrl_alt_del, restart, wol"
            ))),
        }
    }

    /// Wait until the remote screen changes by at least `min_diff_percent` (default 0.5%)
    /// or until `timeout_s` elapses, returning the latest screenshot and diff telemetry.
    #[allow(clippy::too_many_arguments)]
    pub async fn wait_for_screen_change_for(
        &self,
        id: &str,
        timeout_s: u64,
        poll_ms: u64,
        min_diff_percent: f64,
        mode: Option<&str>,
        max_cell_threshold: Option<u8>,
        opts: ScreenshotOptions,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        let session = self.get_for(id, actor).await?;
        if let Ok(fast) = session.fast.lock() {
            if fast.consecutive_wait_ms >= agent_helpers::MAX_CONSECUTIVE_WAIT_MS {
                return Err(ApiError::conflict(json!({
                    "error": format!(
                        "consecutive wait cap ({}s) reached with no intervening input action; inspect the screen or act before waiting again",
                        agent_helpers::MAX_CONSECUTIVE_WAIT_MS / 1000
                    ),
                    "consecutive_wait_cap_s": agent_helpers::MAX_CONSECUTIVE_WAIT_MS / 1000,
                })));
            }
        }
        let mode = mode.unwrap_or("change");
        let start = Instant::now();
        let max_dur = Duration::from_secs(timeout_s.min(120));
        let poll = Duration::from_millis(poll_ms.clamp(50, 5_000));

        if mode == "settle" {
            let mut detector = image_util::SettleDetector::new(max_dur);
            if let Some(th) = max_cell_threshold {
                detector.change_threshold = th;
            }
            loop {
                let shot = self
                    .screenshot_for(id, opts.clone(), Duration::from_secs(10), actor, Instant::now())
                    .await?;
                let sig = shot
                    .get("data")
                    .and_then(Value::as_str)
                    .and_then(|b64| image_util::signature_32x18(b64).ok())
                    .unwrap_or_default();
                let elapsed = start.elapsed();
                if detector.observe(elapsed, &sig) {
                    let outcome = detector.outcome(elapsed);
                    let elapsed_ms = elapsed.as_millis() as u64;
                    if let Ok(mut fast) = session.fast.lock() {
                        fast.consecutive_wait_ms = fast.consecutive_wait_ms.saturating_add(elapsed_ms);
                    }
                    return Ok(json!({
                        "changed": outcome == SettleOutcome::Changed,
                        "settled": outcome != SettleOutcome::Timeout,
                        "settle_outcome": outcome,
                        "elapsed_ms": elapsed_ms,
                        "screenshot": shot,
                    }));
                }
                self.sleep_while_connected(&session, poll).await?;
            }
        }

        let baseline = self
            .screenshot_for(id, opts.clone(), Duration::from_secs(10), actor, now)
            .await?;
        let base_data = baseline
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::upstream("baseline screenshot missing image data"))?
            .to_string();
        let base_sig = image_util::signature_32x18(&base_data)?;
        let deadline = start + max_dur;
        let mut latest = baseline;
        let mut last_diff = 0.0_f64;
        let mut last_max_cell = 0u8;

        while Instant::now() < deadline {
            self.sleep_while_connected(&session, poll).await?;
            let shot = self
                .screenshot_for(id, opts.clone(), Duration::from_secs(10), actor, Instant::now())
                .await?;
            if let Some(cur_data) = shot.get("data").and_then(Value::as_str) {
                let cur_sig = image_util::signature_32x18(cur_data)?;
                let cell_delta = image_util::max_cell_diff(&base_sig, &cur_sig);
                let diff = image_util::frame_diff_percent(&base_data, cur_data)?;
                last_diff = diff;
                last_max_cell = cell_delta;
                latest = shot;
                let triggered = match max_cell_threshold {
                    Some(th) => cell_delta >= th,
                    None => diff >= min_diff_percent || cell_delta >= 24,
                };
                if triggered {
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    if let Ok(mut fast) = session.fast.lock() {
                        fast.consecutive_wait_ms = fast.consecutive_wait_ms.saturating_add(elapsed_ms);
                    }
                    return Ok(json!({
                        "changed": true,
                        "elapsed_ms": elapsed_ms,
                        "diff_percent": (diff * 100.0).round() / 100.0,
                        "max_cell_diff": cell_delta,
                        "screenshot": latest,
                    }));
                }
            }
        }
        let elapsed_ms = start.elapsed().as_millis() as u64;
        if let Ok(mut fast) = session.fast.lock() {
            fast.consecutive_wait_ms = fast.consecutive_wait_ms.saturating_add(elapsed_ms);
        }
        Ok(json!({
            "changed": false,
            "elapsed_ms": elapsed_ms,
            "diff_percent": (last_diff * 100.0).round() / 100.0,
            "max_cell_diff": last_max_cell,
            "screenshot": latest,
        }))
    }

    /// Poll OCR text on the remote screen until the configured `[decision_model]` judges
    /// `condition` to be true (above `min_confidence`), or until `timeout_s` elapses.
    #[allow(clippy::too_many_arguments)]
    pub async fn wait_for_condition_for(
        &self,
        id: &str,
        condition: &str,
        timeout_s: u64,
        poll_ms: u64,
        crop: Option<image_util::CropRect>,
        return_screenshot: bool,
        screenshot_opts: ScreenshotOptions,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if condition.trim().is_empty() {
            return Err(ApiError::bad_request("condition must not be empty"));
        }
        let dc = self.decision.as_ref().ok_or_else(|| {
            ApiError::bad_request(
                "wait_for_condition requires [decision_model] enabled = true (TypeSafe AI API or local decision model)",
            )
        })?;
        let session = self.get_for(id, actor).await?;
        if let Ok(fast) = session.fast.lock() {
            if fast.consecutive_wait_ms >= agent_helpers::MAX_CONSECUTIVE_WAIT_MS {
                return Err(ApiError::conflict(json!({
                    "error": format!(
                        "consecutive wait cap ({}s) reached with no intervening input action; inspect the screen or act before waiting again",
                        agent_helpers::MAX_CONSECUTIVE_WAIT_MS / 1000
                    ),
                    "consecutive_wait_cap_s": agent_helpers::MAX_CONSECUTIVE_WAIT_MS / 1000,
                })));
            }
        }
        let start = Instant::now();
        let deadline = start + Duration::from_secs(timeout_s.min(120));
        let poll = Duration::from_millis(poll_ms.clamp(200, 5_000));
        let ocr_opts = ScreenshotOptions {
            format: Some(image_util::ImageFormatKind::Png),
            crop,
            ..Default::default()
        };

        let mut polls = 0u32;
        let last_confidence;
        let last_excerpt;
        let mut matched = false;

        loop {
            polls = polls.saturating_add(1);
            let shot = self
                .screenshot_for(
                    id,
                    ocr_opts.clone(),
                    Duration::from_secs(10),
                    actor,
                    if polls == 1 { now } else { Instant::now() },
                )
                .await?;
            let b64 = shot
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::upstream("screenshot missing image data"))?;
            let png_bytes = STANDARD
                .decode(b64)
                .map_err(|e| ApiError::internal(format!("OCR screenshot decode: {e}")))?;
            let boxes = ocr::run_ocr(&png_bytes).await?;
            let ocr_text = boxes
                .iter()
                .map(|b| b.text.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let excerpt: String = ocr_text.chars().take(400).collect();

            let decision = dc
                .check_screen_condition(condition, &ocr_text)
                .await
                .map_err(|e| ApiError::upstream(format!("decision_model error: {e}")))?;
            if decision.value && decision.confidence >= dc.config().min_confidence {
                last_confidence = decision.confidence;
                last_excerpt = excerpt;
                matched = true;
                break;
            }
            if Instant::now() >= deadline {
                last_confidence = decision.confidence;
                last_excerpt = excerpt;
                break;
            }
            self.sleep_while_connected(&session, poll).await?;
        }

        let elapsed_ms = start.elapsed().as_millis() as u64;
        if let Ok(mut fast) = session.fast.lock() {
            fast.consecutive_wait_ms = fast.consecutive_wait_ms.saturating_add(elapsed_ms);
        }
        let mut out = json!({
            "matched": matched,
            "condition": condition,
            "model": dc.model(),
            "confidence": (last_confidence * 1000.0).round() / 1000.0,
            "polls": polls,
            "elapsed_ms": elapsed_ms,
            "ocr_excerpt": last_excerpt,
        });
        if return_screenshot {
            let final_shot = self
                .screenshot_for(id, screenshot_opts, Duration::from_secs(10), actor, Instant::now())
                .await?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("screenshot".into(), final_shot);
            }
        }
        Ok(out)
    }

    /// Execute a file transfer operation (`list`, `download`, `upload`, `mkdir`, `remove`).
    pub async fn file_transfer_for(
        &self,
        id: &str,
        req: FileTransferRequest,
        actor: &AgentIdentity,
        now: Instant,
    ) -> Result<Value, ApiError> {
        if let Err(e) = actor.can_file_transfer() {
            self.telemetry.policy_denials_total.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        // Verify session existence & ownership BEFORE invoking safety gate or approval webhook.
        let _ = self.get_for(id, actor).await?;
        let gate_detail = json!({
            "session_id": id,
            "action": req.action,
            "remote_path": req.remote_path,
        });
        let escalated = self
            .check_decision_safety_gate(actor, "file_transfer", &gate_detail)
            .await?;
        if !escalated {
            if let Some(webhook) = actor.approval_webhook(self.cfg.approval_webhook.as_deref()) {
                let enriched = self.enrich_approval_detail(Some(id), gate_detail).await;
                check_approval_webhook(webhook, actor, "file_transfer", enriched).await?;
            }
        }
        let path = req.remote_path.trim();
        if path.contains('\0') {
            return Err(ApiError::bad_request("remote_path contains a NUL byte"));
        }
        let max_bytes = self.cfg.max_file_transfer_bytes;
        let (cmd, upload_bytes) = match req.action.as_str() {
            "list" => (
                json!({"type": "file_list", "path": path, "include_hidden": req.include_hidden}),
                None,
            ),
            "download" => {
                if path.is_empty() {
                    return Err(ApiError::bad_request("remote_path is required for download"));
                }
                (json!({"type": "file_download", "path": path, "max_bytes": max_bytes}), None)
            }
            "upload" => {
                if path.is_empty() {
                    return Err(ApiError::bad_request("remote_path is required for upload"));
                }
                let b64 = req
                    .content_base64
                    .as_deref()
                    .ok_or_else(|| ApiError::bad_request("content_base64 is required for upload"))?;
                let decoded = STANDARD
                    .decode(b64)
                    .map_err(|e| ApiError::bad_request(format!("invalid content_base64: {e}")))?;
                if decoded.len() > max_bytes {
                    return Err(ApiError::bad_request(format!(
                        "upload size {} bytes exceeds max_file_transfer_bytes ({max_bytes})",
                        decoded.len()
                    )));
                }
                (
                    json!({"type": "file_upload", "path": path, "data_base64": b64}),
                    Some(decoded.len()),
                )
            }
            "mkdir" => {
                if path.is_empty() {
                    return Err(ApiError::bad_request("remote_path is required for mkdir"));
                }
                (json!({"type": "file_mkdir", "path": path}), None)
            }
            "remove" => {
                if path.is_empty() {
                    return Err(ApiError::bad_request("remote_path is required for remove"));
                }
                (json!({"type": "file_remove", "path": path}), None)
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown file_transfer action \"{other}\"; allowed: list, download, upload, mkdir, remove"
                )));
            }
        };

        let reply = self
            .forward_for(id, cmd, FILE_TRANSFER_TIMEOUT, None, actor, now)
            .await?;
        self.telemetry.file_transfers_total.fetch_add(1, Ordering::Relaxed);

        // Enforce download size limit on the gateway side as well.
        let mut recorded_bytes = upload_bytes;
        if req.action == "download" {
            if let Some(b64) = reply.get("data_base64").and_then(Value::as_str) {
                let decoded_len = STANDARD.decode(b64).map(|b| b.len()).unwrap_or(0);
                if decoded_len > max_bytes {
                    return Err(ApiError::bad_request(format!(
                        "downloaded file ({decoded_len} bytes) exceeds max_file_transfer_bytes ({max_bytes})"
                    )));
                }
                recorded_bytes = Some(decoded_len);
            }
        }

        if let Ok(s) = self.get(id).await {
            let rec_view = s
                .recorder
                .lock()
                .ok()
                .and_then(|mut g| {
                    g.as_mut().map(|rec| {
                        rec.record_file_transfer(&req.action, path, recorded_bytes);
                        rec.view()
                    })
                });
            if let Some(view) = rec_view {
                s.info.lock().await.recording = Some(view);
            }
        }
        Ok(reply)
    }

    /// Manually reconnect a session (terminates existing child, launches a fresh one, verifies state).
    pub async fn reconnect_for(&self, id: &str, actor: &AgentIdentity, now: Instant) -> Result<Value, ApiError> {
        let s = self.get_for(id, actor).await?;
        {
            let info = s.info.lock().await;
            if info.expired.is_some() {
                return Err(conflict(&info, "cannot reconnect an expired session"));
            }
        }
        let (tx, rx) = oneshot::channel();
        s.tx
            .send(Cmd::Reconnect { reply: tx })
            .await
            .map_err(|_| ApiError::conflict(json!({"error": "session supervisor is not running", "state": "disconnected"})))?;
        match tokio::time::timeout(RECONNECT_VERIFY_TIMEOUT + TERMINATE_WAIT, rx).await {
            Ok(Ok(Ok(()))) => {
                let mut info = s.info.lock().await;
                info.lease.renew(now);
                Ok(info.view(now))
            }
            Ok(Ok(Err(reason))) => {
                let info = s.info.lock().await;
                Err(conflict(&info, &reason))
            }
            _ => {
                let info = s.info.lock().await;
                Err(conflict(&info, "reconnect timed out"))
            }
        }
    }

    /// Start QA recording on a session (with optional periodic timelapse interval in ms).
    pub async fn start_recording_for(
        &self,
        id: &str,
        interval_ms: Option<u64>,
        actor: &AgentIdentity,
    ) -> Result<Value, ApiError> {
        let s = self.get_for(id, actor).await?;
        let meta = {
            let info = s.info.lock().await;
            RecordingMeta {
                session_id: info.id.clone(),
                target_id: info.target_id.clone(),
                device: info.device.clone(),
                server: info.server.clone(),
                agent: info.owner_agent.clone(),
            }
        };
        let view = {
            let mut guard = s.recorder.lock().unwrap();
            if let Some(rec) = guard.as_ref() {
                if rec.is_active() {
                    return Ok(rec.view());
                }
            }
            let rec = SessionRecorder::start(&self.cfg.recordings_dir_path(), meta, self.cfg.record_video)
                .map_err(ApiError::internal)?;
            let v = rec.view();
            *guard = Some(rec);
            v
        };
        s.info.lock().await.recording = Some(view.clone());
        let interval = interval_ms.unwrap_or(self.cfg.record_interval_ms);
        if interval > 0 {
            spawn_timelapse_task(s, Duration::from_millis(interval));
        }
        Ok(view)
    }

    /// Stop QA recording on a session and finalize `report.html` + `manifest.json`.
    pub async fn stop_recording_for(&self, id: &str, actor: &AgentIdentity, reason: &str) -> Result<Value, ApiError> {
        let s = self.get_for(id, actor).await?;
        let (mut view, export_paths) = {
            let mut guard = s.recorder.lock().unwrap();
            let Some(rec) = guard.as_mut() else {
                return Err(ApiError::bad_request("no recording exists for this session"));
            };
            let paths = rec.stop_metadata(reason);
            (rec.view(), paths)
        };
        if let Some((dir, frames_dir)) = export_paths {
            let exported = tokio::time::timeout(
                Duration::from_secs(60),
                tokio::task::spawn_blocking(move || crate::recording::export_video_blocking(&dir, &frames_dir)),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
            if let Some(mp4) = exported {
                let mut guard = s.recorder.lock().unwrap();
                if let Some(rec) = guard.as_mut() {
                    rec.set_video_path(mp4);
                    view = rec.view();
                }
            }
        }
        s.info.lock().await.recording = Some(view.clone());
        Ok(view)
    }

    /// Return current QA recording status for a session.
    pub async fn recording_status_for(&self, id: &str, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let s = self.get_for(id, actor).await?;
        let guard = s.recorder.lock().unwrap();
        Ok(guard
            .as_ref()
            .map(SessionRecorder::view)
            .unwrap_or_else(|| json!({ "active": false })))
    }

    pub async fn delete(&self, id: &str, now: Instant) -> Result<Value, ApiError> {
        self.close_for(id, &AgentIdentity::Admin, now, "closed by DELETE").await
    }

    pub async fn delete_for(&self, id: &str, actor: &AgentIdentity, now: Instant) -> Result<Value, ApiError> {
        self.close_for(id, actor, now, "closed by DELETE").await
    }

    pub async fn close(&self, id: &str, now: Instant, reason: &str) -> Result<Value, ApiError> {
        self.close_for(id, &AgentIdentity::Admin, now, reason).await
    }

    pub async fn close_for(&self, id: &str, actor: &AgentIdentity, now: Instant, reason: &str) -> Result<Value, ApiError> {
        // Verify ownership before removing.
        let _ = self.get_for(id, actor).await?;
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

    pub async fn kill_all(&self) -> usize {
        self.close_all_for(&AgentIdentity::Admin, "closed by POST /kill").await
    }

    pub async fn close_all(&self, reason: &str) -> usize {
        self.close_all_for(&AgentIdentity::Admin, reason).await
    }

    /// Close all sessions permitted for `actor` (all sessions for Admin/`allow_kill_all`,
    /// otherwise only sessions owned by `actor`).
    pub async fn close_all_for(&self, actor: &AgentIdentity, reason: &str) -> usize {
        let to_close: Vec<Arc<Session>> = if actor.can_kill_all_global() {
            std::mem::take(&mut *self.sessions.lock().await).into_values().collect()
        } else {
            let mut map = self.sessions.lock().await;
            let mut keep_ids = Vec::new();
            let mut drop_sessions = Vec::new();
            for (k, s) in map.iter() {
                let owner = s.info.lock().await.owner_agent.clone();
                if actor.can_access_session(owner.as_deref()).is_ok() {
                    drop_sessions.push((k.clone(), s.clone()));
                } else {
                    keep_ids.push(k.clone());
                }
            }
            for (k, _) in &drop_sessions {
                map.remove(k);
            }
            drop_sessions.into_iter().map(|(_, s)| s).collect()
        };
        let n = to_close.len();
        let jobs: Vec<_> = to_close.iter().map(|s| self.terminate(s, reason, None)).collect();
        futures_util::future::join_all(jobs).await;
        n
    }

    async fn terminate(&self, session: &Arc<Session>, reason: &str, expiry: Option<Expiry>) {
        let release_first = {
            if let Ok(mut fast) = session.fast.lock() {
            fast.clear_caches();
        }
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
        // Finalize any active QA recording so `report.html` is always written cleanly,
        // running optional `ffmpeg` MP4 export off the async worker thread and without holding the mutex.
        let (mut rec_view, export_paths) = {
            let mut guard = session.recorder.lock().unwrap();
            if let Some(rec) = guard.as_mut() {
                let paths = if rec.is_active() {
                    rec.stop_metadata(reason)
                } else {
                    None
                };
                (Some(rec.view()), paths)
            } else {
                (None, None)
            }
        };
        if let Some((dir, frames_dir)) = export_paths {
            let exported = tokio::time::timeout(
                Duration::from_secs(60),
                tokio::task::spawn_blocking(move || crate::recording::export_video_blocking(&dir, &frames_dir)),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
            if let Some(mp4) = exported {
                let mut guard = session.recorder.lock().unwrap();
                if let Some(rec) = guard.as_mut() {
                    rec.set_video_path(mp4);
                    rec_view = Some(rec.view());
                }
            }
        }
        self.state_store.remove_port(session.ws_port.load(Ordering::Relaxed));
        self.telemetry.sessions_closed.fetch_add(1, Ordering::Relaxed);
        let (sid, owner) = {
            let info = session.info.lock().await;
            (info.id.clone(), info.owner_agent.clone())
        };
        self.telemetry.emit(
            "session_closed",
            Some(&sid),
            owner.as_deref(),
            json!({"reason": reason}),
        );
        if let Ok(mut fast) = session.fast.lock() {
            fast.clear_caches();
        }
        let mut info = session.info.lock().await;
        if let Some(rv) = rec_view {
            info.recording = Some(rv);
        }
        if info.state != ConnState::Disconnected {
            record_disconnect(&mut info, reason.to_string());
        }
    }

    pub async fn reap_expired(&self, now: Instant) {
        let due: Vec<(Arc<Session>, Expiry)> = {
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

    pub async fn reaper(self: Arc<Self>) {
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

fn open_store(cfg: &Config) -> Result<devices::Store, DeviceError> {
    devices::Store::open(&cfg.devices_db_path(), &cfg.devices_key_path())
}

fn device_error(e: DeviceError) -> ApiError {
    match e {
        DeviceError::NotFound => ApiError::not_found("no such device"),
        DeviceError::Store(m) => ApiError::internal(format!("device store: {m}")),
        DeviceError::Invalid(m) => ApiError::bad_request(format!("device store: {m}")),
    }
}

async fn spawn_client(argv: &[String], stdin_pipe: bool) -> std::io::Result<Child> {
    let (program, args) = argv.split_first().expect("non-empty argv");
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if stdin_pipe { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // Put each client (and any wrapper-script children) in its own process group so `kill(-pid)`
        // reaps the entire tree without leaving orphan grandchildren.
        cmd.process_group(0);
    }
    cmd.spawn()
}

const STDERR_LINE_CAP: usize = 8 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClientOutput {
    Line(String),
    Closed { lines: usize },
}

pub(crate) fn relay_stderr(stderr: tokio::process::ChildStderr, session: &str) -> tokio::task::JoinHandle<()> {
    let session = session.to_string();
    read_client_stderr(stderr, move |out| match out {
        ClientOutput::Line(line) => tracing::debug!(session = %session, line = %line, "client stderr"),
        ClientOutput::Closed { lines } => tracing::debug!(session = %session, lines, "client stderr: closed"),
    })
}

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
                break;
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
        if !line.is_empty() {
            lines += 1;
            emit_line(&mut line, &mut cut, &mut emit);
        }
        emit(ClientOutput::Closed { lines });
    })
}

fn emit_line(line: &mut Vec<u8>, cut: &mut bool, emit: &mut impl FnMut(ClientOutput)) {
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

fn append_capped(line: &mut Vec<u8>, bytes: &[u8], cut: &mut bool) {
    let kept = bytes.len().min(STDERR_LINE_CAP.saturating_sub(line.len()));
    line.extend_from_slice(&bytes[..kept]);
    *cut |= kept < bytes.len();
}

fn send_password_on_stdin(child: &mut Child, password: &str) {
    let Some(mut stdin) = child.stdin.take() else { return };
    let mut buf = password.as_bytes().to_vec();
    buf.push(b'\n');
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        if let Err(e) = stdin.write_all(&buf).await {
            warn!("could not hand the password to the client on stdin: {e}");
        }
        drop(stdin);
        buf.fill(0);
    });
}

enum Owned {
    Child(Child),
    Adopted(Option<AdoptedPid>),
    None,
}

impl Owned {
    async fn wait(&mut self) -> String {
        match self {
            Owned::Child(c) => match c.wait().await {
                Ok(s) => format!("client process exited ({s})"),
                Err(e) => format!("client process could not be reaped: {e}"),
            },
            Owned::Adopted(None) | Owned::None => std::future::pending().await,
            Owned::Adopted(Some(p)) => loop {
                tokio::time::sleep_until(p.next_check).await;
                p.next_check = tokio::time::Instant::now() + EXIT_CHECK;
                if !p.running() {
                    return "client process exited".to_string();
                }
            },
        }
    }

    fn kill(&mut self) {
        match self {
            Owned::Child(c) => {
                #[cfg(unix)]
                if let Some(pid) = c.id() {
                    if pid > 0 {
                        // Signal the entire process group first so wrapper-script grandchildren exit too.
                        unsafe {
                            kill(-(pid as i32), SIGKILL);
                        }
                    }
                }
                let _ = c.start_kill();
            }
            Owned::Adopted(p) => {
                if let Some(p) = p.as_ref().filter(|p| p.running()) {
                    unsafe {
                        kill(p.pid as i32, SIGKILL);
                    }
                }
            }
            Owned::None => {}
        }
    }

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
                Owned::None => {}
            }
        };
        let _ = tokio::time::timeout(limit, wait).await;
    }
}

struct AdoptedPid {
    pid: u32,
    start_time: u64,
    next_check: tokio::time::Instant,
}

impl AdoptedPid {
    fn new(pid: u32) -> Option<Self> {
        Some(AdoptedPid {
            pid,
            start_time: proc_start_time(pid)?,
            next_check: tokio::time::Instant::now() + EXIT_CHECK,
        })
    }

    fn running(&self) -> bool {
        proc_start_time(self.pid) == Some(self.start_time)
    }
}

#[cfg(target_os = "linux")]
fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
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
    // Hash only the `lstart` portion (ignore `state`, which changes between R/S/I/U).
    let lstart = line.split_once(char::is_whitespace).map(|(_, rest)| rest.trim()).unwrap_or(line);
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    lstart.hash(&mut hasher);
    Some(hasher.finish())
}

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

/// Build a click/doubleclick/tripleclick/rightclick/middleclick command JSON for `(x, y)`.
fn extract_pointer_modifiers(cmd: &Value) -> Vec<String> {
    cmd.get("modifiers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|m| match m.trim().to_ascii_lowercase().as_str() {
                    "cmd" | "command" | "super" | "win" | "meta" => "Meta".to_string(),
                    "ctrl" | "control" => "Control".to_string(),
                    "alt" | "opt" | "option" => "Alt".to_string(),
                    "shift" => "Shift".to_string(),
                    other => other.to_string(),
                })
                .filter(|m| !m.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn click_command_for_button(button: &str, x: i64, y: i64) -> Result<Value, ApiError> {
    let kind = match button {
        "left" | "" => "click",
        "right" => "rightclick",
        "double" => "doubleclick",
        "triple" => "tripleclick",
        "middle" => "middleclick",
        other => {
            return Err(ApiError::bad_request(format!(
                "invalid button \"{other}\"; allowed: left, right, double, triple, middle"
            )));
        }
    };
    Ok(json!({"type": kind, "x": x, "y": y}))
}

/// Parse `status.screen` in either `[width, height]` or `{"width": w, "height": h}` form.
fn parse_screen_dims(sc: &Value) -> Option<(u32, u32)> {
    if let Some(arr) = sc.as_array() {
        let w = arr.first()?.as_u64()? as u32;
        let h = arr.get(1)?.as_u64()? as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }
    let w = sc.get("width").and_then(Value::as_u64)? as u32;
    let h = sc.get("height").and_then(Value::as_u64)? as u32;
    (w > 0 && h > 0).then_some((w, h))
}

/// Snapshot of pre-disconnect peer state used to detect changes across reconnection.
#[derive(Clone, Debug, PartialEq)]
struct PeerSnapshot {
    platform: Option<String>,
    screen: Option<Value>,
}

impl PeerSnapshot {
    fn from_status(status: Option<&Value>) -> Option<Self> {
        let s = status?;
        Some(PeerSnapshot {
            platform: s.get("peer_platform").and_then(Value::as_str).map(str::to_string),
            screen: s.get("screen").cloned().filter(|v| !v.is_null()),
        })
    }
}

/// Whether a disconnect reason represents a fatal authentication rejection that should not
/// trigger automatic reconnection loops.
fn is_fatal_auth_disconnect(reason: &str) -> bool {
    reason.contains("Wrong Password") || reason.contains("Wrong 2FA")
}

/// Background QA timelapse task: captures periodic screenshots while the session is connected
/// and its QA recorder remains active. Exits cleanly when recording stops or the session closes.
fn spawn_timelapse_task(session: Arc<Session>, interval: Duration) {
    let interval = interval.max(Duration::from_millis(200));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.tick().await; // skip immediate first tick
        loop {
            tick.tick().await;
            let active = session
                .recorder
                .lock()
                .ok()
                .is_some_and(|g| g.as_ref().is_some_and(SessionRecorder::is_active));
            if !active {
                break;
            }
            let state = session.info.lock().await.state;
            if state == ConnState::Disconnected {
                break;
            }
            if state != ConnState::Connected {
                continue;
            }
            let (tx, rx) = oneshot::channel();
            if session
                .tx
                .send(Cmd::Request {
                    value: json!({"type": "screenshot", "format": "jpeg"}),
                    timeout: Duration::from_secs(5),
                    reply: tx,
                })
                .await
                .is_err()
            {
                break;
            }
            if let Ok(Ok(reply)) = rx.await {
                if reply.get("type").and_then(Value::as_str) == Some("screenshot") {
                    let rec_view = session
                        .recorder
                        .lock()
                        .ok()
                        .and_then(|mut g| g.as_mut().map(|rec| { rec.record_screenshot(&reply); rec.view() }));
                    if let Some(v) = rec_view {
                        session.info.lock().await.recording = Some(v);
                    }
                }
            }
        }
    });
}

/// Owns the client process and the client WebSocket for one session, including optional
/// automatic reconnection with state verification and on-demand manual reconnect.
#[allow(clippy::too_many_arguments)]
async fn supervise(
    mut owned: Owned,
    info: Arc<Mutex<SessionInfo>>,
    recorder: Arc<std::sync::Mutex<Option<SessionRecorder>>>,
    fast: Arc<std::sync::Mutex<SessionFastState>>,
    reconnect_spec: Option<ReconnectSpec>,
    ws_port_cell: Arc<AtomicU16>,
    telemetry: Arc<Telemetry>,
    poll_connecting: Duration,
    poll_connected: Duration,
    mut rx: mpsc::Receiver<Cmd>,
) {
    let mut ws_port = ws_port_cell.load(Ordering::Relaxed);
    let mut ws: Option<Ws> = None;
    let mut next_poll = tokio::time::Instant::now();
    let mut ever_connected = info.lock().await.state == ConnState::Connected;
    let mut last_snapshot = PeerSnapshot::from_status(info.lock().await.last_status.as_ref());

    loop {
        let state = info.lock().await.state;
        let polling = !matches!(state, ConnState::Disconnected | ConnState::Reconnecting);
        tokio::select! {
            biased;
            reason = owned.wait() => {
                let mut i = info.lock().await;
                let id = i.id.clone();
                let expired = i.expired.is_some();
                let can_auto = reconnect_spec.as_ref().is_some_and(|s| s.auto_reconnect && s.max_attempts > 0)
                    && ever_connected
                    && !expired
                    && !is_fatal_auth_disconnect(&reason);
                ws.take();
                owned = Owned::None;
                if can_auto {
                    info!(session = %id, reason = %reason, "client exited unexpectedly; starting auto-reconnect");
                    i.status_error = Some(reason.clone());
                    drop(i);
                    if !run_auto_reconnect(
                        &mut owned,
                        &mut ws,
                        &mut ws_port,
                        &ws_port_cell,
                        &info,
                        &recorder,
                        &fast,
                        reconnect_spec.as_ref().unwrap(),
                        &mut last_snapshot,
                        poll_connecting,
                        &mut rx,
                    )
                    .await
                    {
                        break;
                    }
                    next_poll = tokio::time::Instant::now() + poll_connected;
                    continue;
                }
                if i.state != ConnState::Disconnected {
                    record_disconnect(&mut i, reason);
                } else if i.disconnected_ms.is_none() {
                    i.disconnected_ms = Some(crate::timeutil::now_ms());
                }
                i.status_error = Some("client process exited".into());
                info!(session = %id, pid = ?i.pid, "client exited");
                if reconnect_spec.is_none() {
                    break;
                }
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
                    Some(Cmd::Reconnect { reply }) => {
                        let Some(spec) = reconnect_spec.as_ref() else {
                            let _ = reply.send(Err("adopted sessions cannot be reconnected (no credentials retained)".into()));
                            continue;
                        };
                        let res = perform_single_reconnect(
                            &mut owned,
                            &mut ws,
                            &mut ws_port,
                            &ws_port_cell,
                            &info,
                            &recorder,
                            &fast,
                            spec,
                            &mut last_snapshot,
                            poll_connecting,
                            1,
                            &mut rx,
                        )
                        .await;
                        match res {
                            Ok(()) => {
                                ever_connected = true;
                                next_poll = tokio::time::Instant::now() + poll_connected;
                                let _ = reply.send(Ok(()));
                            }
                            Err(ref e) if e == "__terminated__" => {
                                let _ = reply.send(Err("session terminated during reconnect".into()));
                                break;
                            }
                            Err(e) => {
                                record_disconnect(&mut *info.lock().await, e.clone());
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    Some(Cmd::Request { value, timeout, reply }) => {
                        let result = do_request(&mut ws, &info, ws_port, &value, timeout).await;
                        let _ = reply.send(result);
                    }
                }
            }
            _ = tokio::time::sleep_until(next_poll), if polling => {
                poll_status(&mut ws, &info, &recorder, &fast, &telemetry, ws_port).await;
                let (new_state, reason_opt, expired, snap) = {
                    let i = info.lock().await;
                    (
                        i.state,
                        i.disconnect_reason.clone(),
                        i.expired.is_some(),
                        PeerSnapshot::from_status(i.last_status.as_ref()),
                    )
                };
                if new_state == ConnState::Connected {
                    ever_connected = true;
                    if snap.is_some() {
                        last_snapshot = snap;
                    }
                }
                if new_state == ConnState::Disconnected {
                    let reason = reason_opt.unwrap_or_default();
                    let can_auto = reconnect_spec.as_ref().is_some_and(|s| s.auto_reconnect && s.max_attempts > 0)
                        && ever_connected
                        && !expired
                        && !is_fatal_auth_disconnect(&reason);
                    if can_auto {
                        info!(reason = %reason, "client reported disconnected; starting auto-reconnect");
                        if !run_auto_reconnect(
                            &mut owned,
                            &mut ws,
                            &mut ws_port,
                            &ws_port_cell,
                            &info,
                            &recorder,
                            &fast,
                            reconnect_spec.as_ref().unwrap(),
                            &mut last_snapshot,
                            poll_connecting,
                            &mut rx,
                        )
                        .await
                        {
                            break;
                        }
                        next_poll = tokio::time::Instant::now() + poll_connected;
                        continue;
                    }
                }
                next_poll = tokio::time::Instant::now()
                    + if new_state == ConnState::Connected { poll_connected } else { poll_connecting };
            }
        }
    }
    drop(ws);
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Request { reply, .. } => {
                let _ = reply.send(Err(ClientError::NotRunning));
            }
            Cmd::Reconnect { reply } => {
                let _ = reply.send(Err("session is closed".into()));
            }
            Cmd::Terminate { reply, .. } => {
                let _ = reply.send(());
            }
        }
    }
}

/// Execute automatic reconnection loop with exponential backoff and state verification.
/// Returns `false` if a `Terminate` command (or channel close) ended the session while reconnecting.
#[allow(clippy::too_many_arguments)]
async fn run_auto_reconnect(
    owned: &mut Owned,
    ws: &mut Option<Ws>,
    ws_port: &mut u16,
    ws_port_cell: &Arc<AtomicU16>,
    info: &Arc<Mutex<SessionInfo>>,
    recorder: &Arc<std::sync::Mutex<Option<SessionRecorder>>>,
    fast: &Arc<std::sync::Mutex<SessionFastState>>,
    spec: &ReconnectSpec,
    last_snapshot: &mut Option<PeerSnapshot>,
    poll_connecting: Duration,
    rx: &mut mpsc::Receiver<Cmd>,
) -> bool {
    let mut last_err = String::new();
    for attempt in 1..=spec.max_attempts {
        {
            let mut i = info.lock().await;
            if i.expired.is_some() {
                return true;
            }
            i.state = ConnState::Reconnecting;
            i.reconnect_attempts = attempt;
            i.disconnected_ms = None;
        }
        if let Ok(mut guard) = recorder.lock() {
            if let Some(rec) = guard.as_mut() {
                rec.record_reconnect(attempt, "attempting", None);
            }
        }

        let shift = (attempt - 1).min(10);
        let delay_ms = spec.backoff_ms.saturating_mul(1u64 << shift).min(spec.max_backoff_ms);
        let sleep = tokio::time::sleep(Duration::from_millis(delay_ms));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                cmd = rx.recv() => {
                    match cmd {
                        None => {
                            owned.kill();
                            owned.wait_gone(TERMINATE_WAIT).await;
                            return false;
                        }
                        Some(Cmd::Terminate { reason, reply, .. }) => {
                            owned.kill();
                            owned.wait_gone(TERMINATE_WAIT).await;
                            record_disconnect(&mut *info.lock().await, reason);
                            let _ = reply.send(());
                            return false;
                        }
                        Some(Cmd::Request { reply, .. }) => {
                            let _ = reply.send(Err(ClientError::Transport("session is reconnecting".into())));
                        }
                        Some(Cmd::Reconnect { reply }) => {
                            let _ = reply.send(Err("reconnect already in progress".into()));
                        }
                    }
                }
            }
        }

        match perform_single_reconnect(
            owned,
            ws,
            ws_port,
            ws_port_cell,
            info,
            recorder,
            fast,
            spec,
            last_snapshot,
            poll_connecting,
            attempt,
            rx,
        )
        .await
        {
            Ok(()) => return true,
            Err(e) if e == "__terminated__" => return false,
            Err(e) => {
                warn!(attempt, max = spec.max_attempts, error = %e, "reconnect attempt failed");
                last_err = e;
            }
        }
    }
    let mut i = info.lock().await;
    record_disconnect(
        &mut i,
        format!("auto-reconnect failed after {} attempts: {last_err}", spec.max_attempts),
    );
    true
}

/// Kill any previous child, spawn a fresh client, wait until `connected`, and verify session state.
/// Honours `Cmd::Terminate` during verification and always kills/reaps the spawned child on error.
#[allow(clippy::too_many_arguments)]
async fn perform_single_reconnect(
    owned: &mut Owned,
    ws: &mut Option<Ws>,
    ws_port: &mut u16,
    ws_port_cell: &Arc<AtomicU16>,
    info: &Arc<Mutex<SessionInfo>>,
    recorder: &Arc<std::sync::Mutex<Option<SessionRecorder>>>,
    fast: &Arc<std::sync::Mutex<SessionFastState>>,
    spec: &ReconnectSpec,
    last_snapshot: &mut Option<PeerSnapshot>,
    poll_connecting: Duration,
    attempt: u32,
    rx: &mut mpsc::Receiver<Cmd>,
) -> Result<(), String> {
    let old_port = *ws_port;
    let session_id = {
        let mut i = info.lock().await;
        i.state = ConnState::Reconnecting;
        i.reconnect_attempts = attempt;
        i.disconnect_reason = None;
        i.disconnected_ms = None;
        i.id.clone()
    };
    ws.take();
    owned.kill();
    owned.wait_gone(TERMINATE_WAIT).await;
    *owned = Owned::None;
    if let Ok(mut f) = fast.lock() {
        f.reset_for_display_or_reconnect();
    }

    let (child, new_port) = spec.spawn_fresh(&session_id).await?;
    let new_pid = child.id();
    *owned = Owned::Child(child);
    *ws_port = new_port;
    ws_port_cell.store(new_port, Ordering::Relaxed);
    info.lock().await.pid = new_pid;
    spec.state_store.remove_port(old_port);
    {
        let i = info.lock().await;
        spec.state_store.upsert(PersistedSession {
            ws_port: new_port,
            target_id: i.target_id.clone(),
            server: i.server.clone(),
            device: i.device.clone(),
            owner_agent: i.owner_agent.clone(),
            created_ms: i.created_ms,
            auto_reconnect: i.auto_reconnect,
            max_reconnect_attempts: i.max_reconnect_attempts,
        });
    }

    let deadline = tokio::time::Instant::now() + RECONNECT_VERIFY_TIMEOUT;
    let err_cleanup = |owned: &mut Owned, ws: &mut Option<Ws>| {
        ws.take();
        owned.kill();
    };
    loop {
        if tokio::time::Instant::now() >= deadline {
            err_cleanup(owned, ws);
            owned.wait_gone(TERMINATE_WAIT).await;
            *owned = Owned::None;
            return Err("timed out waiting for reconnected client to become connected".into());
        }
        if let Owned::Child(c) = owned {
            if let Ok(Some(status)) = c.try_wait() {
                ws.take();
                *owned = Owned::None;
                return Err(format!("reconnected client exited early ({status})"));
            }
        }
        if let Ok(v) = do_request(ws, info, *ws_port, &json!({"type": "status"}), STATUS_TIMEOUT).await {
            let state = v.get("state").and_then(Value::as_str).and_then(ConnState::from_client);
            match state {
                Some(ConnState::Connected) => {
                    let got_target = v.get("target_id").and_then(Value::as_str).unwrap_or_default();
                    if got_target != spec.target_id {
                        err_cleanup(owned, ws);
                        owned.wait_gone(TERMINATE_WAIT).await;
                        *owned = Owned::None;
                        return Err(format!(
                            "state verification failed: target_id mismatch (expected {}, got {got_target})",
                            spec.target_id
                        ));
                    }
                    let new_snap = PeerSnapshot::from_status(Some(&v));
                    let changed = match (&*last_snapshot, &new_snap) {
                        (Some(old), Some(new)) => old != new,
                        _ => false,
                    };
                    if new_snap.is_some() {
                        *last_snapshot = new_snap;
                    }
                    let now_ms = crate::timeutil::now_ms();
                    let mut i = info.lock().await;
                    i.last_status = Some(v);
                    i.status_error = None;
                    i.state = ConnState::Connected;
                    i.disconnect_reason = None;
                    i.disconnected_ms = None;
                    i.reconnect_count += 1;
                    i.reconnect_attempts = 0;
                    i.reconnected_ms = Some(now_ms);
                    i.verified_ms = Some(now_ms);
                    i.state_changed_on_reconnect = Some(changed);
                    spec.telemetry.reconnects_total.fetch_add(1, Ordering::Relaxed);
                    spec.telemetry.emit(
                        "session_reconnected",
                        Some(&i.id),
                        i.owner_agent.as_deref(),
                        json!({"reconnect_count": i.reconnect_count, "state_changed": changed}),
                    );
                    info!(
                        session = %i.id,
                        pid = ?i.pid,
                        reconnect_count = i.reconnect_count,
                        state_changed = changed,
                        "reconnected and verified state"
                    );
                    if let Ok(mut guard) = recorder.lock() {
                        if let Some(rec) = guard.as_mut() {
                            rec.record_reconnect(
                                attempt,
                                "verified",
                                Some(if changed { "screen/platform changed" } else { "state unchanged" }),
                            );
                            i.recording = Some(rec.view());
                        }
                    }
                    return Ok(());
                }
                Some(ConnState::Disconnected) => {
                    let reason = v
                        .get("disconnect_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("client reported disconnected")
                        .to_string();
                    err_cleanup(owned, ws);
                    owned.wait_gone(TERMINATE_WAIT).await;
                    *owned = Owned::None;
                    return Err(reason);
                }
                _ => {
                    info.lock().await.last_status = Some(v);
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(poll_connecting) => {}
            cmd = rx.recv() => {
                match cmd {
                    None => {
                        err_cleanup(owned, ws);
                        owned.wait_gone(TERMINATE_WAIT).await;
                        *owned = Owned::None;
                        return Err("__terminated__".into());
                    }
                    Some(Cmd::Terminate { reason, reply, .. }) => {
                        err_cleanup(owned, ws);
                        owned.wait_gone(TERMINATE_WAIT).await;
                        *owned = Owned::None;
                        record_disconnect(&mut *info.lock().await, reason);
                        let _ = reply.send(());
                        return Err("__terminated__".into());
                    }
                    Some(Cmd::Request { reply, .. }) => {
                        let _ = reply.send(Err(ClientError::Transport("session is reconnecting".into())));
                    }
                    Some(Cmd::Reconnect { reply }) => {
                        let _ = reply.send(Err("reconnect already in progress".into()));
                    }
                }
            }
        }
    }
}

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

async fn poll_status(
    ws: &mut Option<Ws>,
    info: &Mutex<SessionInfo>,
    recorder: &Arc<std::sync::Mutex<Option<SessionRecorder>>>,
    fast: &Arc<std::sync::Mutex<SessionFastState>>,
    telemetry: &Telemetry,
    ws_port: u16,
) {
    match do_request(ws, info, ws_port, &json!({"type": "status"}), STATUS_TIMEOUT).await {
        Ok(v) => {
            if let Some(fg) = v.get("frame_gen").and_then(Value::as_u64) {
                if fg > 0 {
                    if let Ok(mut f) = fast.lock() {
                        if fg > f.last_frame_gen {
                            f.last_frame_gen = fg;
                        }
                    }
                }
            }
            let mut i = info.lock().await;
            i.status_error = None;
            apply_status(&mut i, recorder, telemetry, v);
        }
        Err(e) => {
            info.lock().await.status_error = Some(e.to_string());
        }
    }
}

fn apply_status(
    i: &mut SessionInfo,
    recorder: &Arc<std::sync::Mutex<Option<SessionRecorder>>>,
    telemetry: &Telemetry,
    v: Value,
) {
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
        telemetry.emit(
            "state_change",
            Some(&i.id),
            i.owner_agent.as_deref(),
            json!({"from": was.as_str(), "to": i.state.as_str(), "reason": i.disconnect_reason}),
        );
        if let Ok(mut guard) = recorder.lock() {
            if let Some(rec) = guard.as_mut() {
                rec.record_state_change(was.as_str(), i.state.as_str(), i.disconnect_reason.as_deref());
                i.recording = Some(rec.view());
            }
        }
    }
}

#[cfg(test)]
mod stderr_relay_tests {
    use super::{read_client_stderr, ClientOutput};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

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
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let early = sink.lines();
        finish(&mut c, relay).await;
        assert_eq!(early.len(), 3, "every line is out before the child exits: {early:?}");
        assert_eq!(sink.take(), vec![
            ClientOutput::Line("[headless] Forwarding message to peer: Some(\"mouse mask=9 x=1 y=2\")".into()),
            ClientOutput::Line("[headless] key mode=0".into()),
            ClientOutput::Line("no newline at end".into()),
            ClientOutput::Closed { lines: 3 },
        ]);
    }

    #[tokio::test]
    async fn a_verbose_child_does_not_delay_other_work() {
        let sink = Sink::default();
        let mut c = child("for i in $(seq 1 400); do echo \"[headless] Got $i bytes\" >&2; echo \"[headless] Forwarding message to peer: $i\" >&2; done");
        let relay = sink.read(c.stderr.take().unwrap());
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

    #[tokio::test]
    async fn the_password_never_reaches_the_log() {
        const PW: &str = "pw-SECRET-dummy-4451";
        let sink = Sink::default();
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
