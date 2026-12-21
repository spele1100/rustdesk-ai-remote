//! Test double for the headless client: a loopback WebSocket server speaking the client contract.
//!
//! Not a product component. The tests launch it through `--client-command`. It is driven through
//! environment variables that the gateway passes down to its children:
//!
//! - `MOCK_STATE_FILE`: read every 50 ms. Contents: a state name (`connecting`, `awaiting_accept`,
//!   `connected`, `disconnected`), optionally followed by `+drop` (close all WebSocket connections
//!   once, then report that state), or `exit` (terminate the process with code 3).
//! - `MOCK_LOG_FILE`: one line per command type received (e.g. `release_all`).
//! - `MOCK_STDERR_LINES`: number of `[headless] ... probe i` lines written to stderr at start.
//! - `MOCK_DISCONNECT_REASON`: `disconnect_reason` reported in state `disconnected`.
//! - `MOCK_NO_FRAME_FIRST`: number of `screenshot` requests that are answered with the real
//!   client's `No frame yet` error before screenshots work (default 0).
//!
//! Flags accepted like the real client: `--id`, `-s`, `-P`, `-k`, `--password-stdin`, `--ws-port`,
//! `--ws-bind`. Nothing is ever connected to. `-s` and `-k` are echoed in `status` (the real client echoes only
//! `server`; the mock adds `"key"` so tests can see what reached the client). `-P` is ignored and
//! never repeated anywhere.
//!
//! `--password-stdin`: stdin is read to EOF before the WebSocket port is bound, like the real
//! client reads its password there. The bytes are discarded, never stored or logged. `status`
//! reports `"stdin_bytes"` (how many were read) and, when `MOCK_EXPECTED_STDIN_FILE` names a file,
//! `"stdin_ok"`: whether stdin was exactly that file's content (dummy test data only).

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

/// Ordering used for the `MOCK_NO_FRAME_FIRST` counter.
const ORDER: std::sync::atomic::Ordering = std::sync::atomic::Ordering::SeqCst;

/// A 1x1 opaque black PNG.
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
/// A 1x1 opaque white PNG (used when `MOCK_SCREEN_COLOR_FILE` contains "white" for screen-diff tests).
const PNG_1X1_WHITE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg==";

#[derive(Default)]
struct Shared {
    target_id: String,
    server: String,
    /// The `-k` value, echoed in `status` (empty when none was given).
    key: String,
    /// Bytes read from stdin after `--password-stdin` / `--auth-json-stdin` (the content is discarded).
    stdin_bytes: usize,
    /// Whether stdin equalled the content of `MOCK_EXPECTED_STDIN_FILE`; `None` when unset.
    stdin_ok: Option<bool>,
    /// Current reported state; changed by `MOCK_STATE_FILE`.
    state: std::sync::Mutex<String>,
    reason: String,
    log_path: String,
    screen_color_file: String,
    /// `screenshot` requests still to be answered with "No frame yet".
    no_frame_left: std::sync::atomic::AtomicUsize,
    /// Bumped to make every open WebSocket close itself.
    generation: watch::Sender<u64>,
    /// In-memory clipboard text & optional base64 PNG image.
    clipboard: std::sync::Mutex<String>,
    clipboard_image: std::sync::Mutex<Option<String>>,
    /// Active display index (0-based).
    active_display: std::sync::atomic::AtomicI32,
    /// In-memory mock terminal output buffer.
    terminal_buf: std::sync::Mutex<String>,
    /// In-memory virtual files (path -> base64 data) for mock file transfer tests.
    files: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    /// In-memory virtual directories.
    dirs: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

fn arg<'a>(args: &'a [String], i: usize, long: &str) -> Option<&'a str> {
    let a = args.get(i)?;
    if a == long || (long.len() == 2 && a.len() == 2 && a.starts_with('-') && a.as_str()[1..] == long[1..]) {
        Some(args.get(i + 1)?.as_str())
    } else {
        None
    }
}

fn main() {
    // `MOCK_STDERR_LINES=n`: write n lines to stderr first, as the real client's log does, so a
    // test can see them come out of the gateway's log. Only this literal text, nothing from argv.
    if let Some(n) = std::env::var("MOCK_STDERR_LINES").ok().and_then(|v| v.parse::<usize>().ok()) {
        use std::io::Write;
        let mut err = std::io::stderr().lock();
        for i in 1..=n {
            let _ = writeln!(err, "[headless] Forwarding message to peer: Some(\"probe {i}\")");
        }
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut ws_port: u16 = 8080;
    let mut ws_bind = "127.0.0.1".to_string();
    let mut parent_pid: Option<u32> = None;
    let mut password_stdin = false;
    let mut shared = Shared::default();
    for i in 0..args.len() {
        if let Some(v) = arg(&args, i, "--id") {
            shared.target_id = v.to_string();
        } else if let Some(v) = arg(&args, i, "-s") {
            shared.server = v.to_string();
        } else if let Some(v) = arg(&args, i, "--ws-port") {
            ws_port = v.parse().expect("--ws-port");
        } else if let Some(v) = arg(&args, i, "-k") {
            shared.key = v.to_string();
        } else if let Some(v) = arg(&args, i, "--ws-bind") {
            ws_bind = v.to_string();
        }
        else if let Some(v) = arg(&args, i, "--parent-pid") {
            parent_pid = v.parse().ok();
        } else if args[i] == "--password-stdin" || args[i] == "--auth-json-stdin" {
            password_stdin = true;
        }
        // -P is accepted and ignored on purpose.
    }
    if password_stdin {
        // Read to EOF, counting only. Nothing of the content is kept.
        let mut n = 0usize;
        // Dummy test data written by a test; the real password never touches a file.
        let expected = std::env::var("MOCK_EXPECTED_STDIN_FILE").ok().and_then(|p| std::fs::read(&p).ok());
        let mut equal = expected.as_ref().map(|_| true);
        let mut buf = [0u8; 4096];
        let mut stdin = std::io::stdin().lock();
        loop {
            use std::io::Read;
            buf.fill(0);
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(k) => {
                    if let (Some(e), Some(eq)) = (expected.as_ref(), equal.as_mut()) {
                        *eq &= n + k <= e.len() && &e[n..n + k] == &buf[..k];
                    }
                    n += k;
                }
            }
        }
        drop(stdin);
        buf.fill(0);
        if let (Some(e), Some(eq)) = (expected.as_ref(), equal.as_mut()) {
            *eq &= e.len() == n;
        }
        drop(expected);
        shared.stdin_bytes = n;
        shared.stdin_ok = equal;
    }
    shared.state = std::sync::Mutex::new(std::env::var("MOCK_INITIAL_STATE").unwrap_or_else(|_| "connecting".into()));
    shared.reason = std::env::var("MOCK_DISCONNECT_REASON").unwrap_or_else(|_| "mock disconnected".into());
    shared.log_path = std::env::var("MOCK_LOG_FILE").unwrap_or_default();
    shared.screen_color_file = std::env::var("MOCK_SCREEN_COLOR_FILE").unwrap_or_default();
    shared.no_frame_left = std::sync::atomic::AtomicUsize::new(
        std::env::var("MOCK_NO_FRAME_FIRST").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
    );
    let (tx, _) = watch::channel(0u64);
    shared.generation = tx;

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    runtime.block_on(run(ws_bind, ws_port, Arc::new(shared), parent_pid));
}

async fn run(bind: String, port: u16, shared: Arc<Shared>, parent_pid: Option<u32>) {
    tokio::spawn(watch_state_file(shared.clone()));
    // Exit when the parent (gateway) goes away: an orphan is re-parented, so the PPid changes.
    let expected_parent = parent_pid;
    tokio::spawn(async move {
        let first = expected_parent.or_else(ppid);
        loop {
            if ppid() != first {
                std::process::exit(0);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    let listener = match TcpListener::bind((bind.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("mock_headless_client: cannot bind {bind}:{port}: {e}");
            std::process::exit(4);
        }
    };
    while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(serve_connection(stream, shared.clone()));
    }
}

/// Apply `MOCK_STATE_FILE` whenever its content changes.
async fn watch_state_file(shared: Arc<Shared>) {
    let path = match std::env::var("MOCK_STATE_FILE") {
        Ok(p) => p,
        Err(_) => return,
    };
    let mut last: Option<String> = None;
    loop {
        let content = std::fs::read_to_string(&path).map(|c| c.trim().to_string()).ok();
        if content != last {
            last = content.clone();
            if let Some(c) = content.filter(|c| !c.is_empty()) {
                if c == "exit" {
                    log(&shared.log_path, "EXIT");
                    std::process::exit(3);
                }
                let (state, drop) = match c.strip_suffix("+drop") {
                    Some(s) => (s.to_string(), true),
                    None => (c, false),
                };
                if !matches!(state.as_str(), "connecting" | "awaiting_accept" | "connected" | "disconnected") {
                    eprintln!("mock_headless_client: unknown state '{state}'");
                    std::process::exit(5);
                }
                *shared.state.lock().unwrap() = state;
                if drop {
                    log(&shared.log_path, "DROP");
                    shared.generation.send_modify(|g| *g += 1);
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Parent pid (POSIX `getppid`, works on Linux and macOS).
fn ppid() -> Option<u32> {
    unsafe extern "C" {
        fn getppid() -> i32;
    }
    let p = unsafe { getppid() };
    (p > 0).then_some(p as u32)
}

fn log(path: &str, line: &str) {
    if path.is_empty() {
        return;
    }
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        // One write call per line so parallel mock processes do not interleave (O_APPEND).
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

async fn serve_connection(stream: tokio::net::TcpStream, shared: Arc<Shared>) {
    let mut ws = match tokio_tungstenite::accept_async(stream).await {
        Ok(ws) => ws,
        Err(_) => return,
    };
    let mut drop_signal = shared.generation.subscribe();
    loop {
        tokio::select! {
            _ = drop_signal.changed() => {
                let _ = ws.close(None).await;
                return;
            }
            msg = ws.next() => {
                let msg = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(p))) => { let _ = ws.send(Message::Pong(p)).await; continue; }
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) => return,
                };
                let value: Value = match serde_json::from_str(&msg) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ws.send(Message::text(json!({"type":"error","message":format!("Invalid: {e}")}).to_string())).await;
                        continue;
                    }
                };
                let kind = value.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                log(&shared.log_path, &kind);
                let reply = answer(&value, &kind, &shared);
                if ws.send(Message::text(reply.to_string())).await.is_err() {
                    return;
                }
            }
        }
    }
}

fn answer(value: &Value, kind: &str, shared: &Shared) -> Value {
    let state = shared.state.lock().unwrap().clone();
    match kind {
        "status" => json!({
            "type": "status",
            "state": state,
            "target_id": shared.target_id,
            "server": shared.server,
            "key": shared.key,
            "stdin_bytes": shared.stdin_bytes,
            "stdin_ok": shared.stdin_ok,
            "direct": false,
            "peer_platform": "Mock",
            "screen": [640, 480],
            "active_display": shared.active_display.load(ORDER),
            "frame_gen": if !shared.screen_color_file.is_empty()
                && std::fs::read_to_string(&shared.screen_color_file).is_ok_and(|c| c.trim() == "white")
            {
                2
            } else {
                1
            },
            "last_frame_age_ms": 0,
            "login_error": null,
            "disconnect_reason": if state == "disconnected" { json!(shared.reason) } else { Value::Null },
        }),
        "screenshot" if shared.no_frame_left.load(ORDER) > 0 => {
            shared.no_frame_left.fetch_sub(1, ORDER);
            json!({"type":"error","message":"No frame yet"})
        }
        "screenshot" => {
            let format = value.get("format").and_then(Value::as_str).unwrap_or("jpeg");
            let use_white = !shared.screen_color_file.is_empty()
                && std::fs::read_to_string(&shared.screen_color_file)
                    .is_ok_and(|c| c.trim() == "white");
            json!({
                "type": "screenshot",
                "format": format,
                "width": 1,
                "height": 1,
                "frame_gen": if use_white { 2 } else { 1 },
                "age_ms": 0,
                "data": if use_white { PNG_1X1_WHITE } else { PNG_1X1 },
            })
        }
        "screensize" => json!({"type":"screensize","sizes":[[0,640,480],[1,1280,720]]}),
        "peerinfo" => json!({"type":"peerinfo","platform":"Mock","info":{"server":shared.server,"key":shared.key}}),
        "switch_display" => {
            let d = value.get("display").and_then(Value::as_i64).unwrap_or(0) as i32;
            shared.active_display.store(d, ORDER);
            json!({"type":"ok","display":d})
        }
        "system_action" => {
            let act = value.get("action").and_then(Value::as_str).unwrap_or("");
            json!({"type":"ok","action":act})
        }
        "terminal_open" => json!({"type":"ok","terminal_id":1}),
        "terminal_write" => {
            let data = value.get("data").and_then(Value::as_str).unwrap_or("");
            shared.terminal_buf.lock().unwrap().push_str(data);
            json!({"type":"ok"})
        }
        "terminal_read" => {
            let out = std::mem::take(&mut *shared.terminal_buf.lock().unwrap());
            json!({"type":"terminal_output","output":out})
        }
        "terminal_exec" => {
            let cmd = value.get("command").and_then(Value::as_str).unwrap_or("");
            json!({"type":"terminal_exec","output":format!("mock-exec: {cmd}\n"),"exit_code":0})
        }
        "terminal_close" => json!({"type":"ok"}),
        "clipboard_get" => {
            let text = shared.clipboard.lock().unwrap().clone();
            let mut v = json!({"type":"clipboard","text":text});
            if let Some(img) = shared.clipboard_image.lock().unwrap().clone() {
                v["image_base64"] = json!(img);
            }
            v
        }
        "clipboard_set" => {
            if let Some(text) = value.get("text").and_then(Value::as_str) {
                *shared.clipboard.lock().unwrap() = text.to_string();
            }
            if let Some(img) = value.get("image_base64").and_then(Value::as_str) {
                *shared.clipboard_image.lock().unwrap() = Some(img.to_string());
            }
            json!({"type":"ok"})
        }
        "file_list" => {
            let path = value.get("path").and_then(Value::as_str).unwrap_or("");
            let files = shared.files.lock().unwrap();
            let dirs = shared.dirs.lock().unwrap();
            let mut entries: Vec<Value> = dirs
                .iter()
                .filter(|d| path.is_empty() || d.starts_with(path))
                .map(|d| json!({"name": d, "is_dir": true, "size": 0}))
                .collect();
            for (k, v) in files.iter() {
                if path.is_empty() || k.starts_with(path) {
                    entries.push(json!({"name": k, "is_dir": false, "size": v.len()}));
                }
            }
            json!({"type":"file_list","path":path,"entries":entries})
        }
        "file_upload" => {
            let path = value.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            let data = value.get("data_base64").and_then(Value::as_str).unwrap_or("").to_string();
            shared.files.lock().unwrap().insert(path.clone(), data);
            json!({"type":"ok","path":path})
        }
        "file_download" => {
            let path = value.get("path").and_then(Value::as_str).unwrap_or("");
            match shared.files.lock().unwrap().get(path).cloned() {
                Some(data) => json!({"type":"file_download","path":path,"data_base64":data}),
                None => json!({"type":"error","message":format!("file not found: {path}")}),
            }
        }
        "file_mkdir" => {
            let path = value.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            shared.dirs.lock().unwrap().insert(path.clone());
            json!({"type":"ok","path":path})
        }
        "file_remove" => {
            let path = value.get("path").and_then(Value::as_str).unwrap_or("");
            let removed = shared.files.lock().unwrap().remove(path).is_some()
                || shared.dirs.lock().unwrap().remove(path);
            if removed {
                json!({"type":"ok","path":path})
            } else {
                json!({"type":"error","message":format!("not found: {path}")})
            }
        }
        _ if INPUT_TYPES.contains(&kind) => json!({"type": "ok"}),
        _ => json!({"type":"error","message":format!("Invalid: {kind}")}),
    }
}

const INPUT_TYPES: &[&str] = &[
    "mousemove", "mousedown", "mouseup", "click", "rightclick", "doubleclick", "drag", "scroll",
    "keydown", "keyup", "keypress", "type", "hotkey", "key", "touchmove", "release_all", "nav",
];
