//! WebSocket bridge for AI-controlled headless remote desktop.
//!
//! Accepts JSON input commands from connected WebSocket clients
//! and forwards them to the headless session.

use std::sync::{Arc, Mutex, RwLock};
use std::collections::HashMap;

use futures_util::{SinkExt, StreamExt};
use hbb_common::log;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// Detected remote platform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Platform {
    Unknown,
    Windows,
    Linux,
    macOS,
    Android,
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => write!(f, "unknown"),
            Self::Windows => write!(f, "windows"),
            Self::Linux => write!(f, "linux"),
            Self::macOS => write!(f, "macos"),
            Self::Android => write!(f, "android"),
        }
    }
}

impl Platform {
    pub fn from_proto(s: &str) -> Self {
        let lower = s.to_lowercase();
        if lower.contains("windows") {
            Self::Windows
        } else if lower.contains("linux") {
            Self::Linux
        } else if lower.contains("mac") {
            Self::macOS
        } else if lower.contains("android") {
            Self::Android
        } else {
            Self::Unknown
        }
    }
}

/// Commands received from WebSocket clients.
#[derive(Debug, PartialEq, serde::Deserialize)]
#[serde(tag = "type")]
pub enum WsCommand {
    /// Move mouse to (x, y), optionally carrying a held mouse button mask (e.g. during drag_path).
    #[serde(rename = "mousemove")]
    MouseMove {
        x: i32,
        y: i32,
        #[serde(default)]
        button: Option<String>,
    },
    /// Left click at (x, y).
    ///
    /// The four modifiers are optional and default to `false` (live 2026-12-12: `{"type":"click",
    /// "x":10,"y":20}` failed with `Invalid: missing field \`alt\`` while `bool` was mandatory).
    #[serde(rename = "click")]
    Click {
        x: i32,
        y: i32,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        command: bool,
    },
    /// Right click at (x, y).
    ///
    /// The four modifiers are optional and default to `false` (live 2026-12-12: `{"type":"rightclick",
    /// "x":10,"y":20}` failed with `Invalid: missing field \`alt\`` while `bool` was mandatory).
    #[serde(rename = "rightclick")]
    RightClick {
        x: i32,
        y: i32,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        command: bool,
    },
    /// Double click at (x, y).
    ///
    /// The four modifiers are optional and default to `false` (live 2026-12-12: `{"type":"doubleclick",
    /// "x":10,"y":20}` failed with `Invalid: missing field \`alt\`` while `bool` was mandatory).
    #[serde(rename = "doubleclick")]
    DoubleClick {
        x: i32,
        y: i32,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        command: bool,
    },
    /// Mouse down.
    #[serde(rename = "mousedown")]
    MouseDown { x: i32, y: i32, button: Option<String> },
    /// Mouse up.
    #[serde(rename = "mouseup")]
    MouseUp { x: i32, y: i32, button: Option<String> },
    /// Drag from (x1,y1) to (x2,y2).
    #[serde(rename = "drag")]
    Drag { x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: Option<u64> },
    /// Scroll.
    #[serde(rename = "scroll")]
    Scroll { x: i32, y: i32, dx: i32, dy: i32 },
    /// Key down.
    ///
    /// `key`: a named key as `hotkey` takes it (`enter`, `tab`, `escape`, `f1`-`f12`, `up`, ...,
    /// a single character) or a numeric key code (the earlier, and still accepted, form).
    #[serde(rename = "keydown")]
    KeyDown { key: String },
    /// Key up.
    ///
    /// `key`: a named key as `hotkey` takes it (`enter`, `tab`, `escape`, `f1`-`f12`, `up`, ...,
    /// a single character) or a numeric key code (the earlier, and still accepted, form).
    #[serde(rename = "keyup")]
    KeyUp { key: String },
    /// Key press.
    ///
    /// `key`: a named key as `hotkey` takes it (`enter`, `tab`, `escape`, `f1`-`f12`, `up`, ...,
    /// a single character) or a numeric key code (the earlier, and still accepted, form).
    #[serde(rename = "keypress")]
    KeyPress { key: String },
    /// Type text. Set `shift_enter_newlines` to send `Shift+Return` for `\n` instead of raw newlines.
    #[serde(rename = "type")]
    Type {
        text: String,
        #[serde(default)]
        shift_enter_newlines: bool,
    },
    /// Hotkey combination (platform-independent ControlKey).
    /// modifiers: ["ctrl", "alt", "shift", "meta", "rctrl", "ralt", "rshift", "rwin"]
    /// key: "enter", "tab", "escape", "f1"-"f12", "up", "down", "left", "right",
    ///       "home", "end", "pageup", "pagedown", "delete", "backspace",
    ///       "space", "insert", "print", "snapshot", "scroll", "pause",
    ///       "numpad0"-"numpad9", "capslock", "numlock"
    /// Or any ControlKey name from the RustDesk protobuf enum.
    #[serde(rename = "hotkey")]
    Hotkey { key: String, modifiers: Vec<String>, press: Option<bool> },
    /// Named key press (enter, tab, escape, etc.) — shortcut for hotkey with no modifiers.
    #[serde(rename = "key")]
    NamedKey { key: String },
    /// Touch start (for Android)
    #[serde(rename = "touchstart")]
    TouchStart { x: i32, y: i32 },
    /// Touch move (for Android)
    #[serde(rename = "touchmove")]
    TouchMove { x: i32, y: i32 },
    /// Touch end (for Android)
    #[serde(rename = "touchend")]
    TouchEnd { x: i32, y: i32 },
    /// Get peer info (platform, display, etc.)
    #[serde(rename = "peerinfo")]
    PeerInfo,
    /// Get screen size.
    #[serde(rename = "screensize")]
    ScreenSize,
    /// Get the session status (state, peer, screen, freshness).
    #[serde(rename = "status")]
    Status,
    /// Android navigation: `action` is `back`, `home` or `recent` (the three buttons of the
    /// stock mobile client's toolbar: `onMobileBack` / `onMobileHome` / `onMobileApps` in
    /// `flutter/lib/models/input_model.dart`).
    ///
    /// Sent as the mouse events the Android peer's `InputService.kt` reads as global actions:
    /// - `back`: one right-button-up (mask 18) -> BACK. Peers older than 1.3.8 expect mask 66
    ///   instead; the app version is not known here, so 18 is sent.
    /// - `home`: wheel-button-down then up (masks 33, 34) within 200 ms -> HOME.
    /// - `recent`: move, wheel-button-down, 1500 ms, move, wheel-button-up (masks
    ///   0, 33, 0, 34) -> RECENTS. The moves are required: on a real Android tablet
    ///   `33, 34` without them acted as Home even with a 1 s hold.
///   The up is sent from a separate task, not from the command handler: a
    ///   handler that `await`s keeps the session loop from writing to the peer, so
    ///   the whole `0, 33, 0, 34` reached the peer back to back and acted as Home
    ///   on a real tablet (while the same four events in separate commands opened
    ///   Recents). The wheel button is recorded as held (`mouse:middle`) until the
    ///   up is sent; `release_all` in between sends that up and the task sends none.
    ///   0, 33, 0, 34) -> RECENTS. The moves are required: on a real Android tablet
    ///   `33, 34` without them acted as Home even with a 1 s hold.
    ///
    /// On any other platform these events mean what they say (a right-up, a middle click /
    /// a long middle press); nothing is filtered on this side, same as the stock client.
    #[serde(rename = "nav")]
    Nav { action: NavAction },
    #[serde(rename = "release_all")]
    ReleaseAll,
    /// Take screenshot.
    /// Optional fields: `max_width`, `max_height` (downscale keeping aspect ratio, 0/absent =
    /// original size), `format` ("jpeg", default, or "png"), `quality` (JPEG quality 1..=100).
    #[serde(rename = "screenshot")]
    Screenshot {
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        max_height: Option<u32>,
        #[serde(default)]
        format: Option<String>,
        #[serde(default)]
        quality: Option<u8>,
    },
    /// Read the latest remote clipboard (text and optional base64 PNG image).
    #[serde(rename = "clipboard_get")]
    ClipboardGet,
    /// Write text and/or a base64 PNG image to the remote clipboard.
    #[serde(rename = "clipboard_set")]
    ClipboardSet {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        image_base64: Option<String>,
    },
    /// Switch active remote display index (0-based).
    #[serde(rename = "switch_display")]
    SwitchDisplay { display: i32 },
    /// Remote system action (`lock_screen`, `ctrl_alt_del`, `restart`).
    #[serde(rename = "system_action")]
    SystemAction { action: String },
    /// Execute a command on the remote terminal (`ConnType::TERMINAL`).
    #[serde(rename = "terminal_exec")]
    TerminalExec {
        command: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Open or ensure an interactive PTY session on `ConnType::TERMINAL`.
    #[serde(rename = "terminal_open")]
    TerminalOpen {
        #[serde(default)]
        rows: Option<i32>,
        #[serde(default)]
        cols: Option<i32>,
    },
    /// Write raw text/input to the open interactive PTY session.
    #[serde(rename = "terminal_write")]
    TerminalWrite { data: String },
    /// Read buffered output from the open interactive PTY session.
    #[serde(rename = "terminal_read")]
    TerminalRead {
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Close the interactive PTY session.
    #[serde(rename = "terminal_close")]
    TerminalClose,
    /// List entries in a remote directory.
    #[serde(rename = "file_list")]
    FileList {
        #[serde(default)]
        path: String,
        #[serde(default)]
        include_hidden: bool,
    },
    /// Download a remote file (returns base64 data).
    #[serde(rename = "file_download")]
    FileDownload {
        path: String,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    /// Upload a base64-encoded file to a remote path.
    #[serde(rename = "file_upload")]
    FileUpload {
        path: String,
        data_base64: String,
    },
    /// Create a directory on the remote machine.
    #[serde(rename = "file_mkdir")]
    FileMkdir { path: String },
    /// Remove a file on the remote machine.
    #[serde(rename = "file_remove")]
    FileRemove { path: String },
}

/// Request sent from the WS bridge to the headless client's terminal worker.
pub enum TerminalOp {
    Exec { command: String, timeout_ms: u64 },
    Open { rows: i32, cols: i32 },
    Write { data: String },
    Read { timeout_ms: u64 },
    Close,
}

pub struct TerminalOpRequest {
    pub op: TerminalOp,
    pub reply: tokio::sync::oneshot::Sender<serde_json::Value>,
}

/// Request sent from the WS bridge to the headless client's file-transfer worker.
pub enum FileOp {
    List { path: String, include_hidden: bool },
    Download { path: String, max_bytes: usize },
    Upload { path: String, data_base64: String },
    Mkdir { path: String },
    Remove { path: String },
}

pub struct FileOpRequest {
    pub op: FileOp,
    pub reply: tokio::sync::oneshot::Sender<serde_json::Value>,
}

/// What a `nav` command does on the Android peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NavAction {
    Back,
    Home,
    Recent,
}

/// Layout of the per-process frame files. The pid is part of the name so that
/// two headless-client processes on one host cannot overwrite each other's
/// files.
fn frame_paths() -> (String, String) {
    let pid = std::process::id();
    (
        format!("/tmp/headless-{}.ivf", pid),
        format!("/tmp/headless-{}.png", pid),
    )
}

/// Path of the IVF file holding the most recent VP9 frames (write side).
pub fn frame_ivf_path() -> String {
    frame_paths().0
}

/// Path of the PNG decoded from the most recent frame batch.
pub fn frame_png_path() -> String {
    frame_paths().1
}

/// State of the latest decoded video frame.
#[derive(Default)]
struct FrameState {
    /// When the most recent video frame batch was received.
    batch_at: Option<std::time::Instant>,
    /// Monotonic counter incremented on every incoming video frame batch.
    generation: u64,
    /// Set once a frame has been decoded successfully at least once.
    decoded: bool,
    /// Generation of the currently decoded frame.
    decoded_generation: u64,
    /// When the newest frame contained in the decoded image was received.
    decoded_frame_at: Option<std::time::Instant>,
    /// Cached decoded PNG bytes for `decoded_generation` (avoids re-reading disk).
    png_bytes: Option<Vec<u8>>,
    /// Cached re-encoded image bytes keyed by `(generation, out_w, out_h, format, quality)`.
    encoded_cache: Option<((u64, i32, i32, String, Option<u8>), Vec<u8>)>,
    w: i32,
    h: i32,
}


/// Connection state of the headless session, as reported by the `status` command.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConnState {
    /// No TCP connection to the peer yet (rendezvous, hole punching, relay, handshake).
    Connecting,
    /// Login was attempted and we are waiting for the remote user to accept.
    AwaitingAccept,
    /// Authenticated: peer info received, input is forwarded.
    Connected,
    /// The session ended (or could not be set up); `disconnect_reason` says why if known.
    Disconnected,
}

impl std::fmt::Display for ConnState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connecting => write!(f, "connecting"),
            Self::AwaitingAccept => write!(f, "awaiting_accept"),
            Self::Connected => write!(f, "connected"),
            Self::Disconnected => write!(f, "disconnected"),
        }
    }
}

/// What a login error received from the peer means for the session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoginErrorClass {
    /// The peer is showing its accept prompt; the remote user has not answered yet.
    AcceptWait,
    /// The login was refused (wrong password, or an unrelated error). The session loop
    /// keeps running exactly as before, but this is not an accept wait.
    Rejected,
}

/// Peer error text that always means "waiting for the remote user", whatever the password.
const ACCEPT_WAIT_ERROR_MARKERS: [&str; 3] = ["NO_PASSWORD_ACCESS", "No Password Access", "wait-remote-accept"];

/// Classify a login error from the peer.
///
/// `password_supplied` is whether a non-empty password was configured for this session.
/// Live finding 2026-12-10 (peer 1.5.5-class, accept prompt): with no password the empty-password
/// login attempt is answered with `Wrong Password` while the remote accept prompt is showing,
/// and `PeerInfo` follows once the user clicks accept. The same text with a non-empty password
/// is a real rejection.
pub fn classify_login_error(password_supplied: bool, login_error: &str) -> LoginErrorClass {
    let err = login_error.trim();
    if ACCEPT_WAIT_ERROR_MARKERS.iter().any(|m| err.contains(m)) {
        return LoginErrorClass::AcceptWait;
    }
    if !password_supplied && err == "Wrong Password" {
        return LoginErrorClass::AcceptWait;
    }
    LoginErrorClass::Rejected
}

/// The state to report after a login error was received.
///
/// `session_alive` is whether the session loop is still running (the stream has not
/// timed out, errored or closed). Once it is not, the state is `disconnected` and the
/// caller supplies the `disconnect_reason`.
pub fn login_attempt_state(password_supplied: bool, login_error: &str, session_alive: bool) -> ConnState {
    if !session_alive {
        return ConnState::Disconnected;
    }
    match classify_login_error(password_supplied, login_error) {
        LoginErrorClass::AcceptWait => ConnState::AwaitingAccept,
        LoginErrorClass::Rejected => ConnState::Connecting,
    }
}

/// Status of the session as tracked by the bridge.
#[derive(Default)]
struct SessionStatus {
    state: Option<ConnState>,
    direct: Option<bool>,
    login_error: Option<String>,
    disconnect_reason: Option<String>,
}

/// Shared state for the WS bridge.
#[derive(Clone)]
pub struct WsBridge {
    command_tx: Arc<Mutex<Option<mpsc::UnboundedSender<WsCommand>>>>,
    screen_sizes: Arc<RwLock<HashMap<usize, (i32, i32)>>>,
    peer_platform: Arc<RwLock<Platform>>,
    peer_info: Arc<RwLock<serde_json::Value>>,
    frame: Arc<Mutex<FrameState>>,
    target_id: Arc<RwLock<Option<String>>>,
    server: Arc<RwLock<Option<String>>>,
    status: Arc<RwLock<SessionStatus>>,
    pointer: Arc<RwLock<(i32, i32)>>,
    held: Arc<Mutex<Vec<String>>>,
    clipboard_text: Arc<RwLock<String>>,
    clipboard_image_b64: Arc<RwLock<Option<String>>>,
    active_display: Arc<RwLock<i32>>,
    frame_decode_tx: Arc<Mutex<Option<mpsc::UnboundedSender<tokio::sync::oneshot::Sender<Result<(), String>>>>>>,
    frame_decode_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<Result<(), String>>>>>>,
    file_op_tx: Arc<Mutex<Option<mpsc::UnboundedSender<FileOpRequest>>>>,
    file_op_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<FileOpRequest>>>>,
    terminal_op_tx: Arc<Mutex<Option<mpsc::UnboundedSender<TerminalOpRequest>>>>,
    terminal_op_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<TerminalOpRequest>>>>,
}

impl WsBridge {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (ftx, frx) = mpsc::unbounded_channel();
        let (ttx, trx) = mpsc::unbounded_channel();
        Self {
            frame_decode_tx: Arc::new(Mutex::new(Some(tx))),
            frame_decode_rx: Arc::new(Mutex::new(Some(rx))),
            file_op_tx: Arc::new(Mutex::new(Some(ftx))),
            file_op_rx: Arc::new(Mutex::new(Some(frx))),
            terminal_op_tx: Arc::new(Mutex::new(Some(ttx))),
            terminal_op_rx: Arc::new(Mutex::new(Some(trx))),
            command_tx: Arc::new(Mutex::new(None)),
            screen_sizes: Arc::new(RwLock::new(HashMap::new())),
            peer_platform: Arc::new(RwLock::new(Platform::Unknown)),
            peer_info: Arc::new(RwLock::new(serde_json::json!({}))),
            frame: Arc::new(Mutex::new(FrameState::default())),
            target_id: Arc::new(RwLock::new(None)),
            server: Arc::new(RwLock::new(None)),
            status: Arc::new(RwLock::new(SessionStatus::default())),
            pointer: Arc::new(RwLock::new((0, 0))),
            held: Arc::new(Mutex::new(Vec::new())),
            clipboard_text: Arc::new(RwLock::new(String::new())),
            clipboard_image_b64: Arc::new(RwLock::new(None)),
            active_display: Arc::new(RwLock::new(0)),
        }
    }

    pub fn set_active_display(&self, idx: i32) {
        *self.active_display.write().unwrap() = idx;
    }

    pub fn get_active_display(&self) -> i32 {
        *self.active_display.read().unwrap()
    }

    pub fn set_clipboard_text(&self, text: String) {
        *self.clipboard_text.write().unwrap() = text;
    }

    pub fn get_clipboard_text(&self) -> String {
        self.clipboard_text.read().unwrap().clone()
    }

    pub fn set_clipboard_image_b64(&self, b64: Option<String>) {
        *self.clipboard_image_b64.write().unwrap() = b64;
    }

    pub fn get_clipboard_image_b64(&self) -> Option<String> {
        self.clipboard_image_b64.read().unwrap().clone()
    }

    pub fn take_terminal_op_requests(&self) -> mpsc::UnboundedReceiver<TerminalOpRequest> {
        self.terminal_op_rx.lock().unwrap().take().expect("terminal op requests are taken once")
    }

    pub fn request_terminal_op(&self, op: TerminalOp) -> Option<tokio::sync::oneshot::Receiver<serde_json::Value>> {
        if self.terminal_op_rx.lock().unwrap().is_some() {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.terminal_op_tx
            .lock()
            .unwrap()
            .as_ref()
            .filter(|t| t.send(TerminalOpRequest { op, reply: tx }).is_ok())
            .map(|_| rx)
    }

    pub fn take_file_op_requests(&self) -> mpsc::UnboundedReceiver<FileOpRequest> {
        self.file_op_rx.lock().unwrap().take().expect("file op requests are taken once")
    }

    pub fn request_file_op(&self, op: FileOp) -> Option<tokio::sync::oneshot::Receiver<serde_json::Value>> {
        if self.file_op_rx.lock().unwrap().is_some() {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.file_op_tx
            .lock()
            .unwrap()
            .as_ref()
            .filter(|t| t.send(FileOpRequest { op, reply: tx }).is_ok())
            .map(|_| rx)
    }

    pub fn set_command_sender(&self, tx: mpsc::UnboundedSender<WsCommand>) {
        *self.command_tx.lock().unwrap() = Some(tx);
    }

    pub fn send_command(&self, cmd: WsCommand) -> bool {
        if let Some(tx) = self.command_tx.lock().unwrap().as_ref() {
            tx.send(cmd).is_ok()
        } else {
            false
        }
    }

    pub fn update_screen_size(&self, display: usize, w: i32, h: i32) {
        self.screen_sizes.write().unwrap().insert(display, (w, h));
    }

    pub fn get_screen_size(&self, display: usize) -> Option<(i32, i32)> {
        self.screen_sizes.read().unwrap().get(&display).copied()
    }

    pub fn set_peer_platform(&self, platform: Platform) {
        *self.peer_platform.write().unwrap() = platform;
    }

    pub fn get_peer_platform(&self) -> Platform {
        *self.peer_platform.read().unwrap()
    }

    pub fn set_peer_info(&self, info: serde_json::Value) {
        *self.peer_info.write().unwrap() = info;
    }

    pub fn get_peer_info(&self) -> serde_json::Value {
        self.peer_info.read().unwrap().clone()
    }

    /// Record the target peer ID we are connecting to.
    pub fn set_target(&self, id: &str) {
        *self.target_id.write().unwrap() = Some(id.to_owned());
    }

    /// Record the rendezvous server that was configured for this session.
    pub fn set_server(&self, server: &str) {
        *self.server.write().unwrap() = if server.is_empty() { None } else { Some(server.to_owned()) };
    }

    pub fn set_state(&self, state: ConnState) {
        self.status.write().unwrap().state = Some(state);
    }

    pub fn get_state(&self) -> ConnState {
        self.status.read().unwrap().state.unwrap_or(ConnState::Connecting)
    }

    /// True once the session is authenticated and input is forwarded.
    pub fn is_connected(&self) -> bool {
        self.get_state() == ConnState::Connected
    }

    /// Record whether the connection is direct (true), relayed (false) or not yet known (None).
    pub fn set_direct(&self, direct: Option<bool>) {
        self.status.write().unwrap().direct = direct;
    }

    /// Record the latest login error text from the peer (None clears it).
    pub fn set_login_error(&self, err: Option<String>) {
        self.status.write().unwrap().login_error = err;
    }

    /// Mark the session as disconnected, with the reason if known.
    pub fn set_disconnected(&self, reason: &str) {
        let mut status = self.status.write().unwrap();
        if status.state != Some(ConnState::Disconnected) {
            status.state = Some(ConnState::Disconnected);
            status.disconnect_reason = if reason.is_empty() { None } else { Some(reason.to_owned()) };
        }
    }

    /// Record the last position a mouse command was sent to.
    pub fn set_pointer(&self, x: i32, y: i32) {
        *self.pointer.write().unwrap() = (x, y);
    }

    /// The last position a mouse command was sent to, (0, 0) if none was sent.
    pub fn get_pointer(&self) -> (i32, i32) {
        *self.pointer.read().unwrap()
    }

    /// Record something `release_all` has to let go of (`mouse:<button>` / `key:<key>`).
    pub fn press_held(&self, what: &str) {
        let mut held = self.held.lock().unwrap();
        if !held.iter().any(|h| h == what) {
            held.push(what.to_owned());
        }
    }

    /// Drop something from the `release_all` record (its up was sent normally).
    pub fn press_released(&self, what: &str) {
        self.held.lock().unwrap().retain(|h| h != what);
    }

    /// Drop one thing from the `release_all` record, saying whether it was there.
    /// `take_held` and this are the only ways an entry leaves the record, so the
    /// caller that gets `true` is the one to send its up.
    pub fn release_held(&self, what: &str) -> bool {
        let mut held = self.held.lock().unwrap();
        let before = held.len();
        held.retain(|h| h != what);
        held.len() != before
    }

    /// Everything still held, oldest press first, clearing the record.
    pub fn take_held(&self) -> Vec<String> {
        std::mem::take(&mut *self.held.lock().unwrap())
    }

    /// Build the reply to a `status` request.
    pub fn status_reply(&self) -> serde_json::Value {
        let status = self.status.read().unwrap();
        let platform = self.get_peer_platform();
        let platform = if platform == Platform::Unknown {
            serde_json::Value::Null
        } else {
            serde_json::Value::String(platform.to_string())
        };
        let active = self.get_active_display().max(0) as usize;
        let screen = self
            .get_screen_size(active)
            .or_else(|| self.get_screen_size(0))
            .map(|(w, h)| serde_json::json!([w, h]))
            .unwrap_or(serde_json::Value::Null);
        let displays = self.get_peer_info().get("displays").cloned().unwrap_or(serde_json::Value::Null);
        let target_id = self.target_id.read().unwrap().clone();
        let server = self.server.read().unwrap().clone();
        let mut resp = serde_json::json!({
            "type": "status",
            "state": status.state.unwrap_or(ConnState::Connecting).to_string(),
            "target_id": target_id,
            "server": server,
            "direct": status.direct,
            "peer_platform": platform,
            "screen": screen,
            "active_display": self.get_active_display(),
            "displays": displays,
            "frame_gen": self.frame_generation(),
            "last_frame_age_ms": self.last_frame_age_ms(),
            "login_error": status.login_error.clone(),
        });
        if let Some(reason) = &status.disconnect_reason {
            resp["disconnect_reason"] = serde_json::Value::String(reason.clone());
        }
        resp
    }

    /// Current monotonic frame batch generation (0 before any frame arrives).
    pub fn frame_generation(&self) -> u64 {
        self.frame.lock().unwrap().generation
    }

    /// True when the latest received frame batch has already been decoded.
    pub fn is_decoded_current(&self) -> bool {
        let frame = self.frame.lock().unwrap();
        frame.decoded && frame.generation > 0 && frame.decoded_generation == frame.generation
    }

    /// Record that a video frame batch (w x h) was just received.
    pub fn note_frame_batch(&self, w: i32, h: i32) {
        let mut frame = self.frame.lock().unwrap();
        frame.batch_at = Some(std::time::Instant::now());
        frame.generation = frame.generation.saturating_add(1);
        if w > 0 && h > 0 {
            frame.w = w;
            frame.h = h;
        }
    }

    /// Record that the frame received at `frame_at` (the newest one of the
    /// decoded batch) was decoded to `frame_png_path()`.
    pub fn note_frame_decoded(&self, frame_at: std::time::Instant) {
        let mut frame = self.frame.lock().unwrap();
        // A slow decode of an older batch must not move the image back in time.
        if frame.decoded_frame_at.map_or(true, |t| frame_at > t) {
            frame.decoded = true;
            frame.decoded_frame_at = Some(frame_at);
            frame.decoded_generation = frame.generation;
        }
    }

    /// Record a decoded frame along with its generation and in-memory PNG bytes.
    pub fn note_frame_decoded_bytes(&self, frame_at: std::time::Instant, gen: u64, png_bytes: Vec<u8>) {
        let mut frame = self.frame.lock().unwrap();
        if gen >= frame.decoded_generation && frame.decoded_frame_at.map_or(true, |t| frame_at >= t) {
            frame.decoded = true;
            frame.decoded_frame_at = Some(frame_at);
            frame.decoded_generation = gen;
            frame.png_bytes = Some(png_bytes);
            frame.encoded_cache = None;
        }
    }

    /// Invalidate cached decoded frame bytes (e.g. after switching displays).
    pub fn invalidate_decoded_frame(&self) {
        let mut frame = self.frame.lock().unwrap();
        frame.generation = frame.generation.wrapping_add(1);
        frame.decoded = false;
        frame.decoded_frame_at = None;
        frame.png_bytes = None;
        frame.encoded_cache = None;
    }

    /// Milliseconds since the newest frame contained in the decoded image, or
    /// None if no frame was ever decoded.
    pub fn last_frame_age_ms(&self) -> Option<u64> {
        self.frame
            .lock()
            .unwrap()
            .decoded_frame_at
            .map(|t| t.elapsed().as_millis() as u64)
    }

    /// Ask the session loop to decode the frames received so far into
    /// `frame_png_path()`. The reply is sent once the image is in place
    /// (Ok), or could not be written (Err with the reason). None when no session
    /// loop can take the request.
    pub fn request_frame_decode(&self) -> Option<tokio::sync::oneshot::Receiver<Result<(), String>>> {
        // Without a loop holding the other end the request would only sit in the channel.
        if self.frame_decode_rx.lock().unwrap().is_some() {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.frame_decode_tx.lock().unwrap().as_ref().filter(|t| t.send(tx).is_ok()).map(|_| rx)
    }

    /// Take the end that receives [`Self::request_frame_decode`] requests. The
    /// session loop calls it once; while nothing holds this end, requests get
    /// no reply.
    pub fn take_frame_decode_requests(&self) -> mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<Result<(), String>>> {
        self.frame_decode_rx.lock().unwrap().take().expect("frame decode requests are taken once")
    }

    /// Build the reply to a `screenshot` request by encoding the latest
    /// decoded frame with ffmpeg. Blocking (runs ffmpeg); call from a blocking
    /// task.
    pub fn screenshot_reply(
        &self,
        max_width: u32,
        max_height: u32,
        format: &str,
        quality: Option<u8>,
    ) -> Result<serde_json::Value, String> {
        use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
        let format = if format.eq_ignore_ascii_case("png") { "png" } else { "jpeg" };
        let (w, h, decoded_gen, cached_png) = {
            let frame = self.frame.lock().unwrap();
            if !frame.decoded {
                return Err("No frame yet".to_owned());
            }
            (frame.w, frame.h, frame.decoded_generation, frame.png_bytes.clone())
        };
        let mut scale = 1.0_f64;
        if max_width > 0 && w > max_width as i32 {
            scale = scale.min(max_width as f64 / w as f64);
        }
        if max_height > 0 && h > max_height as i32 {
            scale = scale.min(max_height as f64 / h as f64);
        }
        let (out_w, out_h) = if scale < 1.0 {
            (
                ((w as f64) * scale).round().max(1.0) as i32,
                ((h as f64) * scale).round().max(1.0) as i32,
            )
        } else {
            (w, h)
        };
        let cache_key = (decoded_gen, out_w, out_h, format.to_string(), quality);
        let cached_encoded = {
            let frame = self.frame.lock().unwrap();
            frame
                .encoded_cache
                .as_ref()
                .filter(|(k, _)| *k == cache_key)
                .map(|(_, v)| v.clone())
        };
        let src = frame_png_path();
        let data: Vec<u8> = if let Some(hit) = cached_encoded {
            hit
        } else if format == "png" && (out_w, out_h) == (w, h) {
            match cached_png {
                Some(bytes) => bytes,
                None => std::fs::read(&src).map_err(|e| format!("Reading frame failed: {}", e))?,
            }
        } else {
            static REQ_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let req_id = REQ_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = format!("/tmp/headless-{}-req-{}.{}", std::process::id(), req_id, format);
            let req_in = if let Some(ref png) = cached_png {
                let p = format!("/tmp/headless-{}-in-{}.png", std::process::id(), req_id);
                std::fs::write(&p, png)
                    .map_err(|e| format!("Writing temp input frame failed: {}", e))?;
                Some(p)
            } else {
                None
            };
            let input_path = req_in.clone().unwrap_or(src);
            let mut args: Vec<String> = vec!["-y".into(), "-i".into(), input_path];
            if (out_w, out_h) != (w, h) {
                args.push("-vf".into());
                args.push(format!("scale={}:{}", out_w, out_h));
            }
            // Map JPEG quality (1..=100) to ffmpeg -q:v (31 worst .. 2 best); default 3 (~85%).
            let qv = match quality {
                Some(q) => {
                    let q = q.clamp(1, 100) as u32;
                    (31 - ((q - 1) * 29 / 99)).clamp(2, 31)
                }
                None => 3,
            };
            args.push("-q:v".into());
            args.push(qv.to_string());
            args.push("-f".into());
            args.push("image2".into());
            args.push("-update".into());
            args.push("1".into());
            args.push(tmp.clone());
            let output = std::process::Command::new("ffmpeg").args(args).output();
            let result = match output {
                Ok(o) if o.status.success() => std::fs::read(&tmp)
                    .map_err(|e| format!("Reading encoded frame failed: {}", e)),
                Ok(o) => Err(format!(
                    "Frame encode failed: {}",
                    String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("")
                )),
                Err(e) => Err(format!("Frame encode failed to start: {}", e)),
            };
            let _ = std::fs::remove_file(&tmp);
            if let Some(p) = req_in {
                let _ = std::fs::remove_file(&p);
            }
            let encoded = result?;
            let mut frame = self.frame.lock().unwrap();
            if frame.decoded_generation == decoded_gen {
                frame.encoded_cache = Some((cache_key, encoded.clone()));
            }
            encoded
        };
        let age_ms = self.last_frame_age_ms().unwrap_or(0);
        let bytes = data.len();
        Ok(serde_json::json!({
            "type": "screenshot",
            "format": format,
            "width": out_w,
            "height": out_h,
            "frame_gen": decoded_gen,
            "age_ms": age_ms,
            "bytes": bytes,
            "data": STANDARD.encode(data),
        }))
    }

    /// Parse a modifier name to ControlKey enum value.
    /// Returns the ControlKey enum variant.
    pub fn parse_modifier(name: &str) -> Option<base::message_proto::ControlKey> {
        use base::message_proto::ControlKey;
        match name.to_lowercase().as_str() {
            "ctrl" | "control" | "lctrl" | "lcontrol" => Some(ControlKey::Control),
            "alt" | "menu" | "lalt" | "option" | "opt" => Some(ControlKey::Alt),
            "shift" | "lshift" => Some(ControlKey::Shift),
            "meta" | "super" | "cmd" | "command" | "win" | "lwin" | "lmeta" | "lcommand" => {
                Some(ControlKey::Meta)
            }
            "rctrl" | "rcontrol" => Some(ControlKey::RControl),
            "ralt" | "roption" => Some(ControlKey::RAlt),
            "rshift" => Some(ControlKey::RShift),
            "rwin" | "rcommand" | "rmeta" => Some(ControlKey::RWin),
            _ => None,
        }
    }

    /// Parse a key name to ControlKey enum value.
    /// Returns the ControlKey enum variant.
    pub fn parse_control_key(name: &str) -> Option<base::message_proto::ControlKey> {
        use base::message_proto::ControlKey;
        match name.to_lowercase().as_str() {
            "enter" | "return" => Some(ControlKey::Return),
            "tab" => Some(ControlKey::Tab),
            "escape" | "esc" => Some(ControlKey::Escape),
            "backspace" | "back" => Some(ControlKey::Backspace),
            "delete" | "del" => Some(ControlKey::Delete),
            "insert" => Some(ControlKey::Insert),
            "home" => Some(ControlKey::Home),
            "end" => Some(ControlKey::End),
            "pageup" | "prior" => Some(ControlKey::PageUp),
            "pagedown" | "next" => Some(ControlKey::PageDown),
            "space" => Some(ControlKey::Space),
            "up" | "arrowup" => Some(ControlKey::UpArrow),
            "down" | "arrowdown" => Some(ControlKey::DownArrow),
            "left" | "arrowleft" => Some(ControlKey::LeftArrow),
            "right" | "arrowright" => Some(ControlKey::RightArrow),
            "f1" => Some(ControlKey::F1),
            "f2" => Some(ControlKey::F2),
            "f3" => Some(ControlKey::F3),
            "f4" => Some(ControlKey::F4),
            "f5" => Some(ControlKey::F5),
            "f6" => Some(ControlKey::F6),
            "f7" => Some(ControlKey::F7),
            "f8" => Some(ControlKey::F8),
            "f9" => Some(ControlKey::F9),
            "f10" => Some(ControlKey::F10),
            "f11" => Some(ControlKey::F11),
            "f12" => Some(ControlKey::F12),
            "capslock" => Some(ControlKey::CapsLock),
            "numlock" => Some(ControlKey::NumLock),
            "scroll" => Some(ControlKey::Scroll),
            "print" => Some(ControlKey::Print),
            "snapshot" | "printscreen" | "prtsc" => Some(ControlKey::Snapshot),
            "pause" | "break" => Some(ControlKey::Pause),
            "numpad0" => Some(ControlKey::Numpad0),
            "numpad1" => Some(ControlKey::Numpad1),
            "numpad2" => Some(ControlKey::Numpad2),
            "numpad3" => Some(ControlKey::Numpad3),
            "numpad4" => Some(ControlKey::Numpad4),
            "numpad5" => Some(ControlKey::Numpad5),
            "numpad6" => Some(ControlKey::Numpad6),
            "numpad7" => Some(ControlKey::Numpad7),
            "numpad8" => Some(ControlKey::Numpad8),
            "numpad9" => Some(ControlKey::Numpad9),
            "apps" => Some(ControlKey::Apps),
            "help" => Some(ControlKey::Help),
            "sleep" => Some(ControlKey::Sleep),
            "power" => Some(ControlKey::Power),
            "ralt" => Some(ControlKey::RAlt),
            "rwin" | "rcommand" => Some(ControlKey::RWin),
            "rctrl" => Some(ControlKey::RControl),
            "rshift" => Some(ControlKey::RShift),
            "lockscreen" => Some(ControlKey::LockScreen),
            other => Self::parse_modifier(other),
        }
    }
}

/// How long a `screenshot` request waits for the frame decode.
pub const FRAME_DECODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Start the WebSocket server on the given bind address and port.
///
/// `bind_addr` is normally `127.0.0.1`; pass `0.0.0.0` to listen on all
/// interfaces (the API has no authentication, so only do that behind a
/// trusted proxy).
pub async fn start_ws_server(bridge: WsBridge, bind_addr: &str, port: u16) {
    let addr = format!("{}:{}", bind_addr, port);
    log::info!("[ws_bridge] Starting WebSocket server on {}", addr);

    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            log::error!("[ws_bridge] Failed to bind: {}", e);
            return;
        }
    };

    while let Ok((stream, _addr)) = listener.accept().await {
        let bridge = bridge.clone();
        tokio::spawn(async move {
            handle_ws_client(bridge, stream).await;
        });
    }
}

async fn handle_ws_client(bridge: WsBridge, stream: tokio::net::TcpStream) {
    let ws_stream = match tokio_tungstenite::accept_async(stream).await {
        Ok(s) => s,
        Err(e) => {
            log::error!("[ws_bridge] Handshake failed: {}", e);
            return;
        }
    };
    log::info!("[ws_bridge] Client connected");
    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    loop {
        tokio::select! {
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<WsCommand>(&text) {
                            Ok(cmd) => {
                                match &cmd {
                                    WsCommand::Screenshot { max_width, max_height, format, quality } => {
                                        if !bridge.is_connected() {
                                            let err = serde_json::json!({"type": "error", "message": "No active session"});
                                            if ws_tx.send(Message::Text(err.to_string())).await.is_err() {
                                                return;
                                            }
                                            continue;
                                        }
                                        let max_width = max_width.unwrap_or(0);
                                        let max_height = max_height.unwrap_or(0);
                                        let format = format.clone().unwrap_or_default();
                                        let quality = *quality;
                                        // Frames are decoded only on request: decoding a whole GOP
                                        // is far too slow to do for every batch. With no loop
                                        // holding the other end the reply is an error at once.
                                        if let Some(done) = bridge.request_frame_decode() {
                                            let res = tokio::time::timeout(FRAME_DECODE_TIMEOUT, done).await;
                                            let err = match res {
                                                Ok(Ok(Ok(()))) => None,
                                                Ok(Ok(Err(e))) => Some(format!("Frame decode failed: {}", e)),
                                                Ok(Err(_)) | Err(_) => Some("Frame decode timed out or no session".to_owned()),
                                            };
                                            if let Some(message) = err {
                                                let err = serde_json::json!({"type": "error", "message": message});
                                                if ws_tx.send(Message::Text(err.to_string())).await.is_err() {
                                                    return;
                                                }
                                                continue;
                                            }
                                        }
                                        let b = bridge.clone();
                                        // ffmpeg runs outside the async event loop
                                        let res = tokio::task::spawn_blocking(move || {
                                            b.screenshot_reply(max_width, max_height, &format, quality)
                                        })
                                        .await;
                                        let resp = match res {
                                            Ok(Ok(v)) => v,
                                            Ok(Err(msg)) => serde_json::json!({"type": "error", "message": msg}),
                                            Err(e) => serde_json::json!({"type": "error", "message": format!("Screenshot task failed: {}", e)}),
                                        };
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::ClipboardGet => {
                                        let resp = if bridge.is_connected() {
                                            let mut v = serde_json::json!({
                                                "type": "clipboard",
                                                "text": bridge.get_clipboard_text(),
                                            });
                                            if let Some(img) = bridge.get_clipboard_image_b64() {
                                                v["image_base64"] = serde_json::Value::String(img);
                                            }
                                            v
                                        } else {
                                            serde_json::json!({"type": "error", "message": "No active session"})
                                        };
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::TerminalExec { command, timeout_ms } => {
                                        let resp = dispatch_terminal_op(
                                            &bridge,
                                            TerminalOp::Exec {
                                                command: command.clone(),
                                                timeout_ms: timeout_ms.unwrap_or(15_000),
                                            },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::TerminalOpen { rows, cols } => {
                                        let resp = dispatch_terminal_op(
                                            &bridge,
                                            TerminalOp::Open {
                                                rows: rows.unwrap_or(24),
                                                cols: cols.unwrap_or(80),
                                            },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::TerminalWrite { data } => {
                                        let resp = dispatch_terminal_op(
                                            &bridge,
                                            TerminalOp::Write { data: data.clone() },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::TerminalRead { timeout_ms } => {
                                        let resp = dispatch_terminal_op(
                                            &bridge,
                                            TerminalOp::Read {
                                                timeout_ms: timeout_ms.unwrap_or(1_500),
                                            },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::TerminalClose => {
                                        let resp = dispatch_terminal_op(&bridge, TerminalOp::Close).await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::FileList { path, include_hidden } => {
                                        let resp = dispatch_file_op(
                                            &bridge,
                                            FileOp::List { path: path.clone(), include_hidden: *include_hidden },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::FileDownload { path, max_bytes } => {
                                        let resp = dispatch_file_op(
                                            &bridge,
                                            FileOp::Download {
                                                path: path.clone(),
                                                max_bytes: max_bytes.unwrap_or(10 * 1024 * 1024),
                                            },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::FileUpload { path, data_base64 } => {
                                        let resp = dispatch_file_op(
                                            &bridge,
                                            FileOp::Upload {
                                                path: path.clone(),
                                                data_base64: data_base64.clone(),
                                            },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::FileMkdir { path } => {
                                        let resp = dispatch_file_op(
                                            &bridge,
                                            FileOp::Mkdir { path: path.clone() },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::FileRemove { path } => {
                                        let resp = dispatch_file_op(
                                            &bridge,
                                            FileOp::Remove { path: path.clone() },
                                        )
                                        .await;
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::Status => {
                                        let resp = bridge.status_reply();
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::PeerInfo => {
                                        let info = bridge.get_peer_info();
                                        let platform = bridge.get_peer_platform();
                                        let resp = serde_json::json!({
                                            "type": "peerinfo",
                                            "platform": platform.to_string(),
                                            "info": info,
                                        });
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::ScreenSize => {
                                        let sizes = bridge.screen_sizes.read().unwrap().clone();
                                        let resp = serde_json::json!({
                                            "type": "screensize",
                                            "sizes": sizes.into_iter().map(|(d, (w, h))| (d, w, h)).collect::<Vec<_>>(),
                                        });
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    WsCommand::ReleaseAll => {
                                        let resp = if bridge.is_connected() && bridge.send_command(cmd) {
                                            serde_json::json!({"type": "ok"})
                                        } else {
                                            serde_json::json!({"type": "error", "message": "No active session"})
                                        };
                                        if ws_tx.send(Message::Text(resp.to_string())).await.is_err() {
                                            return;
                                        }
                                    }
                                    _ => {
                                        if !bridge.is_connected() || !bridge.send_command(cmd) {
                                            let err = serde_json::json!({"type": "error", "message": "No active session"});
                                            if ws_tx.send(Message::Text(err.to_string())).await.is_err() {
                                                return;
                                            }
                                        } else {
                                            let ok = serde_json::json!({"type": "ok"});
                                            if ws_tx.send(Message::Text(ok.to_string())).await.is_err() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let err = serde_json::json!({"type": "error", "message": format!("Invalid: {}", e)});
                                if ws_tx.send(Message::Text(err.to_string())).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if ws_tx.send(Message::Pong(data)).await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        log::info!("[ws_bridge] Client disconnected");
                        return;
                    }
                    _ => {}
                }
            }
        }
    }
}

const FILE_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(28);

async fn dispatch_file_op(bridge: &WsBridge, op: FileOp) -> serde_json::Value {
    if !bridge.is_connected() {
        return serde_json::json!({"type": "error", "message": "No active session"});
    }
    let Some(rx) = bridge.request_file_op(op) else {
        return serde_json::json!({"type": "error", "message": "File transfer worker not available"});
    };
    match tokio::time::timeout(FILE_OP_TIMEOUT, rx).await {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => serde_json::json!({"type": "error", "message": "File transfer worker stopped"}),
        Err(_) => serde_json::json!({"type": "error", "message": "File transfer timed out"}),
    }
}

const TERMINAL_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

async fn dispatch_terminal_op(bridge: &WsBridge, op: TerminalOp) -> serde_json::Value {
    if !bridge.is_connected() {
        return serde_json::json!({"type": "error", "message": "No active session"});
    }
    let Some(rx) = bridge.request_terminal_op(op) else {
        return serde_json::json!({"type": "error", "message": "Terminal worker not available"});
    };
    match tokio::time::timeout(TERMINAL_OP_TIMEOUT, rx).await {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => serde_json::json!({"type": "error", "message": "Terminal worker stopped"}),
        Err(_) => serde_json::json!({"type": "error", "message": "Terminal operation timed out"}),
    }
}

#[cfg(test)]
mod login_state_tests {
    use super::*;

    #[test]
    fn click_modifiers_are_optional_and_default_to_false() {
        for t in ["click", "rightclick", "doubleclick"] {
            let short: WsCommand = serde_json::from_str(&format!(r#"{{"type":"{t}","x":10,"y":20}}"#)).unwrap();
            let all_false: WsCommand = serde_json::from_str(&format!(
                r#"{{"type":"{t}","x":10,"y":20,"alt":false,"ctrl":false,"shift":false,"command":false}}"#
            )).unwrap();
            assert_eq!(short, all_false, "{t}: the short form is the all-false form");
            // Each modifier on its own, the others default.
            for m in ["alt", "ctrl", "shift", "command"] {
                let on: WsCommand = serde_json::from_str(&format!(r#"{{"type":"{t}","x":10,"y":20,"{m}":true}}"#)).unwrap();
                assert_ne!(on, short, "{t} {m}");
                let off: WsCommand = serde_json::from_str(&format!(r#"{{"type":"{t}","x":10,"y":20,"{m}":false}}"#)).unwrap();
                assert_eq!(off, short, "{t} {m}=false");
            }
            let mixed: WsCommand = serde_json::from_str(&format!(
                r#"{{"type":"{t}","x":10,"y":20,"alt":true,"ctrl":true,"shift":false,"command":true}}"#
            )).unwrap();
            assert_ne!(mixed, short, "{t} mixed");
            // Still checked: a non-boolean modifier and a missing coordinate are errors.
            assert!(serde_json::from_str::<WsCommand>(&format!(r#"{{"type":"{t}","x":10,"y":20,"ctrl":"no"}}"#)).is_err());
            assert!(serde_json::from_str::<WsCommand>(&format!(r#"{{"type":"{t}","y":20}}"#)).is_err());
        }
        // `keydown`/`keyup`/`keypress` take the key as a string, as before.
        for t in ["keydown", "keyup", "keypress"] {
            let c: WsCommand = serde_json::from_str(&format!(r#"{{"type":"{t}","key":"enter"}}"#)).unwrap();
            assert_ne!(c, serde_json::from_str::<WsCommand>(&format!(r#"{{"type":"{t}","key":"13"}}"#)).unwrap());
        }
    }

    /// `nav` takes exactly `back` / `home` / `recent`; anything else does not parse, which
    /// `handle_ws_client` answers with `Invalid: ...` and nothing is forwarded.
    #[test]
    fn nav_parses_its_three_actions_and_rejects_anything_else() {
        for (text, action) in [
            (r#"{"type":"nav","action":"back"}"#, NavAction::Back),
            (r#"{"type":"nav","action":"home"}"#, NavAction::Home),
            (r#"{"type":"nav","action":"recent"}"#, NavAction::Recent),
        ] {
            let c: WsCommand = serde_json::from_str(text).unwrap();
            assert_eq!(c, WsCommand::Nav { action }, "{text}");
        }
        for text in [
            r#"{"type":"nav","action":"apps"}"#,
            r#"{"type":"nav","action":"BACK"}"#,
            r#"{"type":"nav"}"#,
        ] {
            let err = serde_json::from_str::<WsCommand>(text).unwrap_err();
            assert!(format!("Invalid: {err}").contains("Invalid: "), "{text}");
        }
        let err = serde_json::from_str::<WsCommand>(r#"{"type":"nav","action":"apps"}"#).unwrap_err();
        assert!(err.to_string().contains("unknown variant"), "{err}");
        assert!(err.to_string().contains("back") && err.to_string().contains("recent"), "{err}");
    }

    const WRONG_PASSWORD: &str = "Wrong Password";

    /// Consent mode: no password, the empty-password attempt is answered with
    /// "Wrong Password" while the remote accept prompt is showing (live 2026-12-10).
    #[test]
    fn frame_age_measures_the_decoded_frame_not_the_last_received_batch() {
        let b = WsBridge::new();
        assert_eq!(b.last_frame_age_ms(), None, "nothing decoded yet");
        b.note_frame_batch(1920, 1080);
        assert_eq!(b.last_frame_age_ms(), None, "a received batch is not a decoded image");

        let old = std::time::Instant::now() - std::time::Duration::from_millis(5000);
        b.note_frame_decoded(old);
        assert!(b.last_frame_age_ms().unwrap() >= 5000, "age of the frame in the image");

        b.note_frame_batch(1920, 1080);
        assert!(b.last_frame_age_ms().unwrap() >= 5000, "new batches do not rejuvenate an old image");

        // A slow decode of an older batch finishing late must not move the image back.
        let older = old - std::time::Duration::from_secs(1);
        b.note_frame_decoded(older);
        assert!(b.last_frame_age_ms().unwrap() < 6000);
        b.note_frame_decoded(std::time::Instant::now());
        assert!(b.last_frame_age_ms().unwrap() < 5000);
    }

    #[test]
    fn frame_decode_requests_reach_the_session_loop_once() {
        let b = WsBridge::new();
        assert!(b.request_frame_decode().is_none(), "no loop has taken the requests yet");
        let mut rx = b.take_frame_decode_requests();
        let done = b.request_frame_decode().unwrap();
        let req = rx.try_recv().expect("request arrives at the loop");
        let _ = req.send(Ok(()));
        let mut done = done;
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
            .block_on(async { tokio::time::timeout(std::time::Duration::from_secs(1), &mut done).await.unwrap().unwrap().unwrap() });
        // (the reply above is `Ok(())`: reaching the unwrap proves it)
        // The loop's end is gone: no request is queued, so nothing can hang.
        drop(rx);
        assert!(b.request_frame_decode().is_none());
    }

    #[test]
    fn consent_wait_reports_awaiting_accept() {
        assert_eq!(classify_login_error(false, WRONG_PASSWORD), LoginErrorClass::AcceptWait);
        assert_eq!(classify_login_error(false, "No Password Access"), LoginErrorClass::AcceptWait);
        assert_eq!(classify_login_error(false, "NO_PASSWORD_ACCESS"), LoginErrorClass::AcceptWait);
        assert_eq!(classify_login_error(false, "wait-remote-accept"), LoginErrorClass::AcceptWait);
        assert_eq!(
            login_attempt_state(false, WRONG_PASSWORD, true),
            ConnState::AwaitingAccept
        );
        // ...and it stays so whatever password was configured for the marker texts
        assert_eq!(
            login_attempt_state(true, "No Password Access", true),
            ConnState::AwaitingAccept
        );
    }

    /// Password mode: a non-empty password that is rejected is a real rejection.
    #[test]
    fn wrong_password_is_not_awaiting_accept() {
        assert_eq!(classify_login_error(true, WRONG_PASSWORD), LoginErrorClass::Rejected);
        assert_eq!(classify_login_error(true, "Wrong 2FA Code"), LoginErrorClass::Rejected);
        assert_eq!(classify_login_error(false, "Offline"), LoginErrorClass::Rejected);
        let state = login_attempt_state(true, WRONG_PASSWORD, true);
        assert_ne!(state, ConnState::AwaitingAccept);
        assert_eq!(state, ConnState::Connecting);
    }

    /// Authenticated: the session reports `connected` and the login error is cleared.
    #[test]
    fn connected_reports_connected() {
        let bridge = WsBridge::new();
        bridge.set_login_error(Some(WRONG_PASSWORD.to_owned()));
        bridge.set_state(ConnState::AwaitingAccept);
        // what `HeadlessSession::handle_peer_info` does
        bridge.set_login_error(None);
        bridge.set_state(ConnState::Connected);
        assert_eq!(bridge.get_state(), ConnState::Connected);
        let reply = bridge.status_reply();
        assert_eq!(reply["state"], "connected");
        assert!(reply["login_error"].is_null());
        assert!(reply.get("disconnect_reason").is_none());
    }

    /// Accept wait that ends (timeout or peer went away): `disconnected` with a reason.
    #[test]
    fn ended_session_reports_disconnected_with_reason() {
        assert_eq!(login_attempt_state(false, WRONG_PASSWORD, false), ConnState::Disconnected);
        assert_eq!(login_attempt_state(true, WRONG_PASSWORD, false), ConnState::Disconnected);
        let bridge = WsBridge::new();
        bridge.set_login_error(Some(WRONG_PASSWORD.to_owned()));
        bridge.set_state(ConnState::AwaitingAccept);
        bridge.set_disconnected("Timeout waiting for the remote user to accept");
        let reply = bridge.status_reply();
        assert_eq!(reply["state"], "disconnected");
        assert_eq!(reply["disconnect_reason"], "Timeout waiting for the remote user to accept");
        assert_eq!(reply["login_error"], WRONG_PASSWORD);
        // a later disconnect does not overwrite the first reason
        bridge.set_disconnected("later");
        assert_eq!(bridge.status_reply()["disconnect_reason"], "Timeout waiting for the remote user to accept");
    }

    #[test]
    fn fresh_session_reports_connecting() {
        let bridge = WsBridge::new();
        assert_eq!(bridge.status_reply()["state"], "connecting");
        assert_eq!(bridge.status_reply()["login_error"], serde_json::Value::Null);
    }
}
