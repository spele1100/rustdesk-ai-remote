//! MCP server (`rd-mcp --mcp` on stdio, and `rd-mcp --mcp-http` over Streamable HTTP):
//! exposes the session manager as MCP tools with per-agent ACL enforcement.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{CallToolResult, ContentBlock, ImageContent};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::{serve_server, RequestContext, RoleServer};
use rmcp::transport::stdio;
use rmcp::{tool, tool_handler, tool_router};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::http::{INPUT_TIMEOUT, SCREENSHOT_TIMEOUT};
use crate::image_util::{CropRect, ImageFormatKind, ScreenshotOptions};
use crate::manager::{CreateBody, FileTransferRequest, Manager, SystemActionRequest, TerminalRequest};
use crate::policy::AgentIdentity;

const NO_FRAME: &str = "No frame yet";
const NO_FRAME_RETRIES: u32 = 2;
const NO_FRAME_PAUSE: Duration = Duration::from_secs(1);
const WAIT_POLL: Duration = Duration::from_millis(100);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Gateway {
    manager: Arc<Manager>,
    default_actor: AgentIdentity,
    tool_router: ToolRouter<Self>,
}

/// `connect` arguments. No `Debug` on purpose: it carries secrets.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConnectArgs {
    /// Name of a device in the gateway's device store or RustDesk Pro address book. Mutually exclusive with `target_id` and `password`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    /// RustDesk ID without spaces, OR direct IP[:port] (omit when `device` is given)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_id: Option<String>,
    /// Remote password. Omit for consent mode
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    /// Server key; omit to use the gateway's default
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    /// Rendezvous server `host` (= `host:21116`) or `host:port`; omit for device server / direct IP / default
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    /// Optional OS account username for targets requiring OS-account login
    #[serde(default, skip_serializing_if = "Option::is_none")]
    os_username: Option<String>,
    /// Optional OS account password
    #[serde(default, skip_serializing_if = "Option::is_none")]
    os_password: Option<String>,
    /// Optional 2FA TOTP code
    #[serde(default, skip_serializing_if = "Option::is_none")]
    totp: Option<String>,
    /// Wait up to this many seconds for the session to be `connected` (default: return at once)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait_s: Option<u64>,
    /// Enable automatic reconnection with state verification on unexpected disconnect
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_reconnect: Option<bool>,
    /// Override maximum automatic reconnection attempts
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_reconnect_attempts: Option<u32>,
    /// Automatically start QA evidence recording for this session
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record: Option<bool>,
    /// Periodic QA timelapse screenshot interval in ms while recording
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record_interval_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionArgs {
    /// Session id returned by `connect`
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionHistoryArgs {
    /// Session id returned by `connect`
    id: String,
    /// Optional substring filter matching action kind, key, or settle outcome
    #[serde(default, skip_serializing_if = "Option::is_none")]
    query: Option<String>,
    /// Pagination cursor: return entries with `seq < before`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<u64>,
    /// Maximum entries to return (default 20, max 100)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CropArgs {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScreenshotArgs {
    /// Session id returned by `connect`
    id: String,
    /// Downscale to fit this max width; omit for the original size
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_width: Option<u64>,
    /// Downscale to fit this max height; omit for the original size
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_height: Option<u64>,
    /// `jpeg` (default), `png`, or `webp`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    /// JPEG compression quality 1..=100 (default 80 when re-encoding JPEG)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality: Option<u8>,
    /// Optional region crop in remote screen coordinates before resizing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crop: Option<CropArgs>,
    /// Convert screenshot to grayscale to save tokens on text-heavy screens
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grayscale: Option<bool>,
    /// Optional ETag frame generation: skip re-encoding and return `unchanged: true` if unchanged
    #[serde(default, skip_serializing_if = "Option::is_none")]
    if_changed_since: Option<u64>,
    /// Draw a labeled coordinate grid (`A1`..`H6`) over the screenshot to aid click accuracy
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grid: Option<bool>,
    /// Optional grid column count (default 8, range 2..=26)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grid_cols: Option<u32>,
    /// Optional grid row count (default 6, range 2..=26)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grid_rows: Option<u32>,
    /// Run OCR and draw numbered Set-of-Marks boxes (`[1]`, `[2]`, ...) clickable via `click_mark`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ocr_marks: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FindTextArgs {
    /// Session id returned by `connect`
    id: String,
    /// UI text/label to search for on screen (fuzzy matched)
    query: String,
    /// Maximum matches to return (default 10)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_results: Option<usize>,
    /// Minimum fuzzy match score 0..=100 (default 40)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_score: Option<u32>,
    /// Match case sensitively (default false)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    case_sensitive: Option<bool>,
    /// Optional region crop in remote screen coordinates
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crop: Option<CropArgs>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClickTextArgs {
    /// Session id returned by `connect`
    id: String,
    /// UI text/label to find via OCR and click
    query: String,
    /// 0-based match index when multiple matches exist (default 0 = best match)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    occurrence: Option<usize>,
    /// Click type: `left` (default), `right`, `double`, `triple`, or `middle`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    button: Option<String>,
    /// Minimum fuzzy match score 0..=100 (default 40)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_score: Option<u32>,
    /// Match case sensitively (default false)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    case_sensitive: Option<bool>,
    /// If true, return the matched coordinates without sending a click
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dry_run: Option<bool>,
    /// Optimistic concurrency guard: abort with 409 if remote frame_gen changed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    if_frame_gen: Option<u64>,
    /// Wait up to this many ms for the screen to settle after clicking
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait_settle_ms: Option<u64>,
    /// Return a post-action screenshot in the same call
    #[serde(default, skip_serializing_if = "Option::is_none")]
    return_screenshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClickMarkArgs {
    /// Session id returned by `connect`
    id: String,
    /// Numbered Set-of-Marks ID from the most recent `screenshot(ocr_marks: true)`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<u32>,
    /// Grid cell label (e.g. `C4`) from the most recent `screenshot(grid: true)`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cell: Option<String>,
    /// Click type: `left` (default), `right`, `double`, `triple`, or `middle`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    button: Option<String>,
    /// Allow clicking a mark even if the remote screen changed since it was captured (default false)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_stale: Option<bool>,
    /// Optimistic concurrency guard: abort with 409 if remote frame_gen changed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    if_frame_gen: Option<u64>,
    /// Wait up to this many ms for the screen to settle after clicking
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait_settle_ms: Option<u64>,
    /// Return a post-action screenshot in the same call
    #[serde(default, skip_serializing_if = "Option::is_none")]
    return_screenshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InputArgs {
    /// Session id returned by `connect`
    id: String,
    /// One client command object, e.g. {"type":"click","x":10,"y":20} (optional when `commands` is set)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<Value>,
    /// Batch of client commands to execute sequentially in one call (stops on first error)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commands: Option<Vec<Value>>,
    /// Optional delay in ms between commands in a `commands` batch (default 0, max 5000)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delay_ms: Option<u64>,
    /// Coordinate space for pointer commands: `native` (default), `screenshot`, `normalized` (`0.0..=1.0`), or `thousandths` (`0..1000`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coord_space: Option<String>,
    /// Wait up to this many ms for the screen to settle (32x18 max-cell diff + blank hold) after input
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait_settle_ms: Option<u64>,
    /// Settle timing preset: `default`, `fast`, or `page`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settle_preset: Option<String>,
    /// Run quick settle detection between commands in a batch (default false)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settle_between_batch: Option<bool>,
    /// Return a post-action screenshot in the same tool call (defaults to true when `wait_settle_ms` or `screenshot_after_ms` is set)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    return_screenshot: Option<bool>,
    /// If set, `type` commands with char length >= threshold use clipboard+paste instead of key-by-key typing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    paste_threshold: Option<usize>,
    /// Optimistic concurrency guard: abort with 409 if remote frame_gen changed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    if_frame_gen: Option<u64>,
    /// Send `\n` inside `type` text as `Shift+Return` instead of plain `Enter`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shift_enter_newlines: Option<bool>,
    /// Reject repeated actions with 409 when LoopDetector reaches 3rd-strike Stop
    #[serde(default, skip_serializing_if = "Option::is_none")]
    block_on_loop_stop: Option<bool>,
    /// If set, sleep this many milliseconds after input and attach a fresh screenshot (compound click-and-screenshot)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screenshot_after_ms: Option<u64>,
    /// Optional max_width for the post-input screenshot
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screenshot_max_width: Option<u64>,
    /// Optional format (`jpeg`, `png`, `webp`) for the post-input screenshot
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screenshot_format: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClipboardArgs {
    /// Session id returned by `connect`
    id: String,
    /// `get` to read the remote clipboard, or `set` to write text/image to it
    action: String,
    /// Text to place on the remote clipboard (for `set`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// Base64 PNG image to place on the remote clipboard (for `set`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_base64: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileTransferArgs {
    /// Session id returned by `connect`
    id: String,
    /// One of `list`, `download`, `upload`, `mkdir`, `remove`
    action: String,
    /// Path on the remote machine
    remote_path: String,
    /// Base64-encoded file bytes (required when `action` is `upload`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_base64: Option<String>,
    /// Include hidden entries when `action` is `list`
    #[serde(default)]
    include_hidden: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitConditionArgs {
    /// Session id returned by `connect`
    id: String,
    /// Natural-language yes/no condition evaluated against visible OCR text (e.g. "is a login prompt visible?")
    condition: String,
    /// Maximum seconds to wait before returning `matched: false` (default 15, max 120)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_s: Option<u64>,
    /// Polling interval in milliseconds (default 500, min 200)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    poll_ms: Option<u64>,
    /// Optional crop region in native display pixels
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crop: Option<CropArgs>,
    /// Attach a final screenshot when done (default false to save vision tokens)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    return_screenshot: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RecordingArgs {
    /// Session id returned by `connect`
    id: String,
    /// One of `start`, `stop`, `status`
    action: String,
    /// Optional periodic timelapse screenshot interval in ms (for `start`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interval_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SwitchDisplayArgs {
    /// Session id returned by `connect`
    id: String,
    /// 0-based display index from `session_status.status.displays`
    display: i32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TerminalArgs {
    /// Session id returned by `connect`
    id: String,
    /// One of `exec`, `open`, `write`, `read`, `close`
    action: String,
    /// Shell command to execute (for `exec`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    /// Raw text/keystrokes to write to PTY (for `write`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    /// PTY rows (for `open`, default 24)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rows: Option<i32>,
    /// PTY columns (for `open`, default 80)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cols: Option<i32>,
    /// Timeout in ms (for `exec` or `read`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SystemActionArgs {
    /// Session id (required for `lock_screen`, `ctrl_alt_del`, `restart`; omit for `wol`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    /// One of `lock_screen`, `ctrl_alt_del`, `restart`, `wol`
    action: String,
    /// MAC address for Wake-on-LAN (`AA:BB:CC:DD:EE:FF`, required when `action` is `wol`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
    /// Optional UDP broadcast address for WOL (default `255.255.255.255:9`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    broadcast: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitScreenChangeArgs {
    /// Session id returned by `connect`
    id: String,
    /// Maximum seconds to wait for a visual change (default 10, max 120)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_s: Option<u64>,
    /// Polling interval in ms (default 300)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    poll_ms: Option<u64>,
    /// Minimum mean pixel difference percentage to count as changed (default 0.5)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_diff_percent: Option<f64>,
    /// Wait mode: `change` (default) or `settle` (wait until 32x18 screen signature stops changing)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    /// Optional 32x18 max per-cell luminance delta threshold (0..=255) for small-popup change/settle detection
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_cell_threshold: Option<u8>,
    /// Optional max_width for returned screenshot
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_width: Option<u64>,
    /// Optional format (`jpeg`, `png`, `webp`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    /// Optional JPEG quality 1..=100
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality: Option<u8>,
}

impl Gateway {
    pub fn new(manager: Arc<Manager>) -> Self {
        Self::with_actor(manager, AgentIdentity::Admin)
    }

    pub fn with_actor(manager: Arc<Manager>, default_actor: AgentIdentity) -> Self {
        Gateway {
            manager,
            default_actor,
            tool_router: Self::tool_router(),
        }
    }

    fn actor(&self, ctx: &RequestContext<RoleServer>) -> AgentIdentity {
        ctx.extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<AgentIdentity>())
            .cloned()
            .unwrap_or_else(|| self.default_actor.clone())
    }

    pub async fn run(self) -> Result<(), String> {
        let manager = self.manager.clone();
        let service = serve_server(self, stdio()).await.map_err(|e| format!("MCP server: {e}"))?;
        let reason = service.waiting().await.map_err(|e| format!("MCP server task: {e}"))?;
        tracing::info!(?reason, "MCP client went away: ending all sessions");
        if tokio::time::timeout(SHUTDOWN_TIMEOUT, manager.close_all("MCP client disconnected"))
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        Ok(())
    }

    /// Serve MCP JSON-RPC over a `0600` local Unix domain socket, allowing multiple local agents
    /// to share one gateway without binding any TCP port.
    #[cfg(unix)]
    pub async fn serve_unix_socket(
        manager: Arc<Manager>,
        default_actor: AgentIdentity,
        path: &std::path::Path,
    ) -> Result<(), String> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder
                    .create(parent)
                    .map_err(|e| format!("cannot create parent dir for {}: {e}", path.display()))?;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_socket() {
                let _ = std::fs::remove_file(path);
            } else {
                return Err(format!(
                    "--mcp-socket path {} already exists and is not a Unix socket",
                    path.display()
                ));
            }
        }
        // Bind inside a private 0700 staging dir next to `path`, chmod 0600, then rename into place
        // so there is no TOCTOU window where the socket exists with default umask permissions.
        let parent_dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
        let stage_dir = parent_dir.join(format!(".rd-mcp-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&stage_dir);
        let listener = {
            use std::os::unix::fs::DirBuilderExt;
            let mut db = std::fs::DirBuilder::new();
            db.mode(0o700);
            if db.create(&stage_dir).is_ok() {
                let staged_path = stage_dir.join("s.sock");
                let l = tokio::net::UnixListener::bind(&staged_path)
                    .map_err(|e| {
                        let _ = std::fs::remove_dir_all(&stage_dir);
                        format!("cannot bind Unix socket {}: {e}", path.display())
                    })?;
                std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| {
                        let _ = std::fs::remove_dir_all(&stage_dir);
                        format!("cannot chmod 0600 {}: {e}", path.display())
                    })?;
                if let Err(e) = std::fs::rename(&staged_path, path) {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return Err(format!("cannot move Unix socket into {}: {e}", path.display()));
                }
                let _ = std::fs::remove_dir_all(&stage_dir);
                l
            } else {
                let l = tokio::net::UnixListener::bind(path)
                    .map_err(|e| format!("cannot bind Unix socket {}: {e}", path.display()))?;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| format!("cannot chmod 0600 {}: {e}", path.display()))?;
                l
            }
        };
        tracing::info!(socket = %path.display(), "MCP Unix domain socket listening");

        // Cap concurrent Unix socket peers so a runaway client cannot exhaust file descriptors.
        let peer_limit = Arc::new(tokio::sync::Semaphore::new(32));

        loop {
            let (stream, _) = listener
                .accept()
                .await
                .map_err(|e| format!("Unix socket accept failed: {e}"))?;
            let Ok(permit) = peer_limit.clone().try_acquire_owned() else {
                tracing::warn!("MCP Unix socket peer cap (32) reached; dropping connection");
                drop(stream);
                continue;
            };
            let mgr = manager.clone();
            let default_actor = default_actor.clone();
            tokio::spawn(async move {
                let _permit = permit;
                match authenticate_unix_peer(stream, &mgr, default_actor).await {
                    Ok((stream, actor)) => {
                        let gw = Gateway::with_actor(mgr, actor);
                        match serve_server(gw, stream).await {
                            Ok(service) => {
                                let _ = service.waiting().await;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "MCP Unix socket client error");
                            }
                        }
                    }
                    Err(reason) => {
                        tracing::warn!(reason = %reason, "MCP Unix socket peer rejected");
                    }
                }
            });
        }
    }
}

/// Optional first-line `AUTH <token>\n` handshake over Unix domain sockets (10s timeout, 1024-byte cap).
/// If the peer starts directly with JSON-RPC (`{`), falls back to `default_actor` cleanly.
#[cfg(unix)]
async fn authenticate_unix_peer(
    stream: tokio::net::UnixStream,
    manager: &Manager,
    default_actor: AgentIdentity,
) -> Result<(tokio::io::Join<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>, tokio::net::unix::OwnedWriteHalf>, AgentIdentity), String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let peeked = tokio::time::timeout(Duration::from_secs(10), reader.fill_buf())
        .await
        .map_err(|_| "socket handshake timeout".to_string())?
        .map_err(|e| format!("socket read error: {e}"))?;

    if peeked.starts_with(b"AUTH ") {
        let mut line = Vec::with_capacity(128);
        let mut total = 0usize;
        loop {
            let buf = tokio::time::timeout(Duration::from_secs(10), reader.fill_buf())
                .await
                .map_err(|_| "AUTH line timeout".to_string())?
                .map_err(|e| format!("AUTH read error: {e}"))?;
            if buf.is_empty() {
                return Err("EOF during AUTH handshake".into());
            }
            if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                total += nl + 1;
                if total > 1024 {
                    return Err("AUTH line exceeds 1024 bytes".into());
                }
                line.extend_from_slice(&buf[..nl]);
                reader.consume(nl + 1);
                break;
            }
            total += buf.len();
            if total > 1024 {
                return Err("AUTH line exceeds 1024 bytes".into());
            }
            line.extend_from_slice(buf);
            let n = buf.len();
            reader.consume(n);
        }
        let text = String::from_utf8(line).map_err(|_| "AUTH line is not UTF-8".to_string())?;
        let token = text.trim_end_matches('\r').strip_prefix("AUTH ").unwrap_or("").trim();
        let identity = if let Some(id) = manager.policy().authenticate(token) {
            Some(id)
        } else if let Some(api) = manager.rustdesk_api() {
            api.authenticate(token).await.map(|u| AgentIdentity::RustDeskUser {
                username: u.username,
                is_admin: u.is_admin,
                access_token: std::sync::Arc::new(zeroize::Zeroizing::new(token.to_string())),
            })
        } else {
            None
        };
        let Some(identity) = identity else {
            let _ = write_half.write_all(b"ERR unauthorized\n").await;
            let _ = write_half.shutdown().await;
            return Err("invalid Unix socket AUTH token".into());
        };
        write_half
            .write_all(b"OK\n")
            .await
            .map_err(|e| format!("AUTH reply error: {e}"))?;
        return Ok((tokio::io::join(reader, write_half), identity));
    }

    if manager.policy().has_any_http_token() || manager.rustdesk_api().is_some() {
        let _ = write_half.write_all(b"ERR AUTH required\n").await;
        let _ = write_half.shutdown().await;
        return Err("Unix socket AUTH <token> required when gateway authentication is configured".into());
    }

    Ok((tokio::io::join(reader, write_half), default_actor))
}

/// Lightweight stdio-to-Unix-socket MCP relay (`rd-mcp --mcp-stdio <socket>`).
/// Half-closes (`SHUT_WR`) the socket on stdin EOF so pending JSON-RPC replies drain cleanly.
#[cfg(unix)]
pub async fn relay_stdio_to_unix_socket(path: &std::path::Path) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let stream = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|e| format!("cannot connect to MCP Unix socket {}: {e}", path.display()))?;
    let (read_half, mut write_half) = stream.into_split();
    let mut sock_reader = BufReader::new(read_half);

    if let Ok(tok) = std::env::var("RDAI_TOKEN") {
        let tok = tok.trim();
        if !tok.is_empty() && crate::policy::valid_bearer_token(tok) {
            write_half
                .write_all(format!("AUTH {tok}\n").as_bytes())
                .await
                .map_err(|e| format!("socket AUTH write failed: {e}"))?;
            let mut reply = String::new();
            sock_reader
                .read_line(&mut reply)
                .await
                .map_err(|e| format!("socket AUTH read failed: {e}"))?;
            if !reply.starts_with("OK") {
                return Err(format!("socket AUTH rejected: {}", reply.trim()));
            }
        }
    }

    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let to_sock = async move {
        let _ = tokio::io::copy(&mut stdin, &mut write_half).await;
        let _ = write_half.shutdown().await;
    };
    let from_sock = async move {
        let _ = tokio::io::copy(&mut sock_reader, &mut stdout).await;
        let _ = stdout.flush().await;
    };
    tokio::join!(to_sock, from_sock);
    Ok(())
}

#[tool_router]
impl Gateway {
    #[tool(description = "Start a session to a remote target (by named device, RustDesk ID, or direct IP[:port])")]
    async fn connect(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ConnectArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_connect(a, &actor).await.map(ok))
    }

    #[tool(description = "List every session with its state, lease, reconnect and recording status")]
    async fn list_sessions(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        let actor = self.actor(&ctx);
        let mut v = self.manager.list_for(&actor, Instant::now()).await;
        public(&mut v);
        ok(v)
    }

    #[tool(description = "One session's view: state, screen, displays, last action, reconnect verification and reasons")]
    async fn session_status(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SessionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_status(&a.id, &actor).await.map(ok))
    }

    #[tool(description = "Search or paginate a session's content-free action history (`query`, `before` seq cursor, `limit`)")]
    async fn session_history(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SessionHistoryArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(
            self.manager
                .session_history_for(&a.id, a.query.as_deref(), a.before, a.limit.unwrap_or(20), &actor)
                .await
                .map(ok),
        )
    }

    #[tool(description = "Capture the current screen as an image with optional resizing, cropping, grayscale, and format/quality compression")]
    async fn screenshot(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ScreenshotArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_screenshot(a, &actor).await)
    }

    #[tool(description = "Send one input command to a session (optionally capturing a follow-up screenshot via screenshot_after_ms)")]
    async fn input(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<InputArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_input(a, &actor).await)
    }

    #[tool(description = "Close one session: release all keys and buttons, finalize any recording, then end it")]
    async fn close_session(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SessionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_close(&a.id, &actor).await.map(ok))
    }

    #[tool(description = "Close every session at once")]
    async fn kill_all(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        let actor = self.actor(&ctx);
        let killed = self.manager.close_all_for(&actor, "closed by kill_all").await;
        tracing::info!(killed, agent = ?actor.agent_name(), "kill_all: sessions closed");
        ok(json!({ "killed": killed }))
    }

    #[tool(description = "Reconnect a session with a fresh client process and verify target identity and screen state")]
    async fn reconnect(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SessionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_reconnect(&a.id, &actor).await.map(ok))
    }

    #[tool(description = "Read (`get`) or write (`set`) text or PNG images on the remote machine's clipboard")]
    async fn clipboard(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ClipboardArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_clipboard(a, &actor).await.map(ok))
    }

    #[tool(description = "Transfer or manage files on the remote machine (`list`, `download`, `upload`, `mkdir`, `remove`)")]
    async fn file_transfer(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<FileTransferArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_file_transfer(a, &actor).await.map(ok))
    }

    #[tool(description = "Start, stop, or inspect QA evidence recording (audit log, screenshots, optional timelapse, HTML report)")]
    async fn recording(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<RecordingArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_recording(a, &actor).await.map(ok))
    }

    #[tool(description = "List named devices from the device store and RustDesk Pro address book permitted for this caller")]
    async fn list_devices(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.manager.list_devices_for(&actor).await.map(ok))
    }

    #[tool(description = "Switch the active remote monitor (0-based display index) on multi-monitor peers")]
    async fn switch_display(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SwitchDisplayArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(
            self.manager
                .switch_display_for(&a.id, a.display, &actor, Instant::now())
                .await
                .map(ok),
        )
    }

    #[tool(description = "Run shell commands or control an interactive PTY over RustDesk native terminal (`exec`, `open`, `write`, `read`, `close`)")]
    async fn terminal(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<TerminalArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        let req = TerminalRequest {
            action: a.action,
            command: a.command,
            data: a.data,
            rows: a.rows,
            cols: a.cols,
            timeout_ms: a.timeout_ms,
        };
        outcome(self.manager.terminal_for(&a.id, req, &actor, Instant::now()).await.map(ok))
    }

    #[tool(description = "Execute a remote system/power action (`lock_screen`, `ctrl_alt_del`, `restart`, or Wake-on-LAN `wol`)")]
    async fn system_action(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SystemActionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        let req = SystemActionRequest {
            action: a.action,
            mac: a.mac,
            broadcast: a.broadcast,
        };
        outcome(
            self.manager
                .system_action_for(a.id.as_deref(), req, &actor, Instant::now())
                .await
                .map(ok),
        )
    }

    #[tool(description = "Wait until the remote screen visually changes past min_diff_percent or timeout_s elapses, returning the new screenshot")]
    async fn wait_for_screen_change(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<WaitScreenChangeArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_wait_screen_change(a, &actor).await)
    }

    #[tool(description = "Poll OCR text until the optional [decision_model] judges a natural-language yes/no condition to be true (requires decision_model enabled)")]
    async fn wait_for_condition(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<WaitConditionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_wait_condition(a, &actor).await)
    }

    #[tool(description = "Search the remote screen for UI text via OCR + fuzzy ranking, returning native pixel coordinates")]
    async fn find_text(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<FindTextArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        let crop = match a.crop {
            Some(c) => {
                if c.width == 0 || c.height == 0 {
                    return outcome(Err(ApiError::bad_request("crop width and height must be > 0")));
                }
                Some(CropRect { x: c.x, y: c.y, width: c.width, height: c.height })
            }
            None => None,
        };
        outcome(
            self.manager
                .find_text_for(
                    &a.id,
                    &a.query,
                    a.max_results.unwrap_or(10),
                    a.min_score.unwrap_or(40),
                    a.case_sensitive.unwrap_or(false),
                    crop,
                    &actor,
                    Instant::now(),
                )
                .await
                .map(ok),
        )
    }

    #[tool(description = "Find UI text on the remote screen via OCR + fuzzy ranking and click it directly")]
    async fn click_text(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ClickTextArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_click_text(a, &actor).await)
    }

    #[tool(description = "Click a numbered OCR mark (from screenshot ocr_marks=true) or grid cell like 'C4' (from screenshot grid=true)")]
    async fn click_mark(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ClickMarkArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_click_mark(a, &actor).await)
    }
}

impl Gateway {
    async fn do_connect(&self, a: ConnectArgs, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let body = CreateBody {
            target_id: a.target_id,
            password: a.password,
            key: a.key,
            server: a.server,
            device: a.device,
            os_username: a.os_username,
            os_password: a.os_password,
            totp: a.totp,
            auto_reconnect: a.auto_reconnect,
            max_reconnect_attempts: a.max_reconnect_attempts,
            record: a.record,
            record_interval_ms: a.record_interval_ms,
        };
        let mut view = self.manager.create_for(body, actor, Instant::now()).await?;
        let id = view["id"].as_str().unwrap_or_default().to_string();
        if let Some(s) = a.wait_s {
            let capped = s.min(120);
            let deadline = Instant::now() + Duration::from_secs(capped);
            while matches!(view["state"].as_str(), Some("connecting" | "awaiting_accept")) {
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(WAIT_POLL).await;
                view = self.manager.status_for(&id, actor, Instant::now()).await?;
            }
        }
        Ok(json!({ "id": id, "state": view["state"] }))
    }

    async fn do_status(&self, id: &str, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let mut view = self.manager.status_for(id, actor, Instant::now()).await?;
        public(&mut view);
        Ok(view)
    }

    async fn do_close(&self, id: &str, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let mut view = self
            .manager
            .close_for(id, actor, Instant::now(), "closed by close_session")
            .await?;
        public(&mut view);
        Ok(view)
    }

    async fn do_reconnect(&self, id: &str, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let mut view = self.manager.reconnect_for(id, actor, Instant::now()).await?;
        public(&mut view);
        Ok(view)
    }

    async fn do_screenshot(&self, a: ScreenshotArgs, actor: &AgentIdentity) -> Result<CallToolResult, ApiError> {
        let format = match a.format.as_deref() {
            Some(f) => Some(
                ImageFormatKind::parse(f)
                    .ok_or_else(|| ApiError::bad_request("format must be jpeg, png, or webp"))?,
            ),
            None => None,
        };
        if let Some(q) = a.quality {
            if !(1..=100).contains(&q) {
                return Err(ApiError::bad_request("quality must be an integer between 1 and 100"));
            }
        }
        let crop = match a.crop {
            Some(c) => {
                if c.width == 0 || c.height == 0 {
                    return Err(ApiError::bad_request("crop width and height must be > 0"));
                }
                Some(CropRect { x: c.x, y: c.y, width: c.width, height: c.height })
            }
            None => None,
        };
        let opts = ScreenshotOptions {
            max_width: a.max_width.map(|w| w.min(u32::MAX as u64) as u32),
            max_height: a.max_height.map(|h| h.min(u32::MAX as u64) as u32),
            format,
            quality: a.quality,
            crop,
            grayscale: a.grayscale.unwrap_or(false),
            if_changed_since: a.if_changed_since,
            grid: a.grid.unwrap_or(false),
            grid_cols: a.grid_cols,
            grid_rows: a.grid_rows,
            ocr_marks: a.ocr_marks.unwrap_or(false),
        };
        let mut reply = None;
        for attempt in 0..=NO_FRAME_RETRIES {
            let r = self
                .manager
                .screenshot_for(&a.id, opts.clone(), SCREENSHOT_TIMEOUT, actor, Instant::now())
                .await?;
            if r.get("type").and_then(Value::as_str) != Some("error") {
                reply = Some(r);
                break;
            }
            let message = r["message"].as_str().unwrap_or("client error").to_string();
            if !message.contains(NO_FRAME) || attempt == NO_FRAME_RETRIES {
                return Err(ApiError::upstream(format!("screenshot failed: {message}")));
            }
            tokio::time::sleep(NO_FRAME_PAUSE).await;
        }
        let r = reply.ok_or_else(|| ApiError::internal("screenshot failed: no reply"))?;
        screenshot_reply_to_tool_result(&r)
    }

    async fn do_input(&self, a: InputArgs, actor: &AgentIdentity) -> Result<CallToolResult, ApiError> {
        let commands = match (a.commands, a.command) {
            (Some(cmds), _) => cmds,
            (None, Some(cmd)) => vec![cmd],
            (None, None) => return Err(ApiError::bad_request("either command or commands is required")),
        };
        let coord_space = match a.coord_space.as_deref() {
            Some(s) => crate::agent_helpers::CoordSpace::parse(s)?,
            None => crate::agent_helpers::CoordSpace::Native,
        };
        let format = match a.screenshot_format.as_deref() {
            Some(f) => Some(
                ImageFormatKind::parse(f)
                    .ok_or_else(|| ApiError::bad_request("screenshot_format must be jpeg, png, or webp"))?,
            ),
            None => None,
        };
        let return_screenshot = a
            .return_screenshot
            .unwrap_or(a.wait_settle_ms.is_some() || a.screenshot_after_ms.is_some());
        let settle_preset = match a.settle_preset.as_deref() {
            Some(s) => crate::image_util::SettlePreset::parse(s)?,
            None => crate::image_util::SettlePreset::Default,
        };
        let req = crate::agent_helpers::EnhancedInputRequest {
            commands,
            delay_ms: a.delay_ms.unwrap_or(0),
            coord_space,
            wait_settle_ms: a.wait_settle_ms,
            settle_preset,
            settle_between_batch: a.settle_between_batch.unwrap_or(false),
            screenshot_after_ms: a.screenshot_after_ms,
            return_screenshot,
            screenshot_opts: ScreenshotOptions {
                max_width: a.screenshot_max_width.map(|w| w.min(u32::MAX as u64) as u32),
                format,
                ..Default::default()
            },
            paste_threshold: a.paste_threshold,
            if_frame_gen: a.if_frame_gen,
            shift_enter_newlines: a.shift_enter_newlines.unwrap_or(false),
            block_on_loop_stop: a.block_on_loop_stop.unwrap_or(false),
        };
        let mut value = self
            .manager
            .input_enhanced_for(&a.id, req, INPUT_TIMEOUT, actor, Instant::now())
            .await?;
        if let Some(shot) = value.as_object_mut().and_then(|o| o.remove("screenshot")) {
            let (img_block, meta_text) = screenshot_blocks(&shot)?;
            let mut res = CallToolResult::success(vec![
                ContentBlock::text(format!("{} {meta_text}", value)),
                img_block,
            ]);
            res.structured_content = Some(value);
            return Ok(res);
        }
        Ok(ok(value))
    }

    async fn do_wait_screen_change(
        &self,
        a: WaitScreenChangeArgs,
        actor: &AgentIdentity,
    ) -> Result<CallToolResult, ApiError> {
        let format = match a.format.as_deref() {
            Some(f) => Some(
                ImageFormatKind::parse(f)
                    .ok_or_else(|| ApiError::bad_request("format must be jpeg, png, or webp"))?,
            ),
            None => None,
        };
        let opts = ScreenshotOptions {
            max_width: a.max_width.map(|w| w.min(u32::MAX as u64) as u32),
            format,
            quality: a.quality,
            ..Default::default()
        };
        let res = self
            .manager
            .wait_for_screen_change_for(
                &a.id,
                a.timeout_s.unwrap_or(10),
                a.poll_ms.unwrap_or(300),
                a.min_diff_percent.unwrap_or(0.5),
                a.mode.as_deref(),
                a.max_cell_threshold,
                opts,
                actor,
                Instant::now(),
            )
            .await?;
        let shot = &res["screenshot"];
        let (img_block, _) = screenshot_blocks(shot)?;
        let summary = json!({
            "changed": res["changed"],
            "settled": res.get("settled").cloned().unwrap_or(Value::Null),
            "elapsed_ms": res["elapsed_ms"],
            "diff_percent": res.get("diff_percent").cloned().unwrap_or(Value::Null),
            "max_cell_diff": res.get("max_cell_diff").cloned().unwrap_or(Value::Null),
            "width": shot["width"],
            "height": shot["height"],
        });
        let mut tool_res = CallToolResult::success(vec![img_block, ContentBlock::text(summary.to_string())]);
        tool_res.structured_content = Some(summary);
        Ok(tool_res)
    }

    async fn do_wait_condition(
        &self,
        a: WaitConditionArgs,
        actor: &AgentIdentity,
    ) -> Result<CallToolResult, ApiError> {
        let crop = match a.crop {
            Some(c) => {
                if c.width == 0 || c.height == 0 {
                    return Err(ApiError::bad_request("crop width and height must be > 0"));
                }
                Some(CropRect {
                    x: c.x,
                    y: c.y,
                    width: c.width,
                    height: c.height,
                })
            }
            None => None,
        };
        let mut value = self
            .manager
            .wait_for_condition_for(
                &a.id,
                &a.condition,
                a.timeout_s.unwrap_or(15),
                a.poll_ms.unwrap_or(500),
                crop,
                a.return_screenshot.unwrap_or(false),
                ScreenshotOptions::default(),
                actor,
                Instant::now(),
            )
            .await?;
        if let Some(shot) = value.as_object_mut().and_then(|o| o.remove("screenshot")) {
            let (img_block, meta_text) = screenshot_blocks(&shot)?;
            let mut res = CallToolResult::success(vec![
                ContentBlock::text(format!("{value} {meta_text}")),
                img_block,
            ]);
            res.structured_content = Some(value);
            return Ok(res);
        }
        Ok(ok(value))
    }

    async fn do_click_text(&self, a: ClickTextArgs, actor: &AgentIdentity) -> Result<CallToolResult, ApiError> {
        let return_screenshot = a.return_screenshot.unwrap_or(a.wait_settle_ms.is_some());
        let mut value = self
            .manager
            .click_text_for(
                &a.id,
                &a.query,
                a.occurrence.unwrap_or(0),
                a.button.as_deref().unwrap_or("left"),
                a.min_score.unwrap_or(40),
                a.case_sensitive.unwrap_or(false),
                a.dry_run.unwrap_or(false),
                a.if_frame_gen,
                a.wait_settle_ms,
                return_screenshot,
                ScreenshotOptions::default(),
                actor,
                Instant::now(),
            )
            .await?;
        if let Some(shot) = value.as_object_mut().and_then(|o| o.remove("screenshot")) {
            let (img_block, meta_text) = screenshot_blocks(&shot)?;
            let mut res = CallToolResult::success(vec![
                ContentBlock::text(format!("{value} {meta_text}")),
                img_block,
            ]);
            res.structured_content = Some(value);
            return Ok(res);
        }
        Ok(ok(value))
    }

    async fn do_click_mark(&self, a: ClickMarkArgs, actor: &AgentIdentity) -> Result<CallToolResult, ApiError> {
        let return_screenshot = a.return_screenshot.unwrap_or(a.wait_settle_ms.is_some());
        let mut value = self
            .manager
            .click_mark_for(
                &a.id,
                a.mark,
                a.cell.as_deref(),
                a.button.as_deref().unwrap_or("left"),
                a.allow_stale.unwrap_or(false),
                a.if_frame_gen,
                a.wait_settle_ms,
                return_screenshot,
                ScreenshotOptions::default(),
                actor,
                Instant::now(),
            )
            .await?;
        if let Some(shot) = value.as_object_mut().and_then(|o| o.remove("screenshot")) {
            let (img_block, meta_text) = screenshot_blocks(&shot)?;
            let mut res = CallToolResult::success(vec![
                ContentBlock::text(format!("{value} {meta_text}")),
                img_block,
            ]);
            res.structured_content = Some(value);
            return Ok(res);
        }
        Ok(ok(value))
    }

    async fn do_clipboard(&self, a: ClipboardArgs, actor: &AgentIdentity) -> Result<Value, ApiError> {
        match a.action.as_str() {
            "get" => self.manager.clipboard_get_for(&a.id, actor, Instant::now()).await,
            "set" => {
                self.manager
                    .clipboard_set_for(&a.id, a.text.as_deref(), a.image_base64.as_deref(), actor, Instant::now())
                    .await
            }
            other => Err(ApiError::bad_request(format!(
                "unknown clipboard action \"{other}\"; allowed: get, set"
            ))),
        }
    }

    async fn do_file_transfer(&self, a: FileTransferArgs, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let req = FileTransferRequest {
            action: a.action,
            remote_path: a.remote_path,
            content_base64: a.content_base64,
            include_hidden: a.include_hidden,
        };
        self.manager.file_transfer_for(&a.id, req, actor, Instant::now()).await
    }

    async fn do_recording(&self, a: RecordingArgs, actor: &AgentIdentity) -> Result<Value, ApiError> {
        match a.action.as_str() {
            "start" => self.manager.start_recording_for(&a.id, a.interval_ms, actor).await,
            "stop" => self.manager.stop_recording_for(&a.id, actor, "stopped by MCP recording tool").await,
            "status" => self.manager.recording_status_for(&a.id, actor).await,
            other => Err(ApiError::bad_request(format!(
                "unknown recording action \"{other}\"; allowed: start, stop, status"
            ))),
        }
    }
}

fn screenshot_blocks(r: &Value) -> Result<(ContentBlock, String), ApiError> {
    let data = r["data"]
        .as_str()
        .filter(|d| !d.is_empty())
        .ok_or_else(|| ApiError::internal("screenshot failed: the client sent no image data"))?;
    let mime = match r["format"].as_str() {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("jpeg") | None => "image/jpeg",
        Some(other) => return Err(ApiError::upstream(format!("screenshot failed: unsupported format {other}"))),
    };
    let mut text = format!("width={} height={} age_ms={}", r["width"], r["height"], r["age_ms"]);
    if let Some(bytes) = r.get("bytes").and_then(Value::as_u64) {
        text.push_str(&format!(" bytes={bytes}"));
    }
    Ok((ContentBlock::Image(ImageContent::new(data, mime)), text))
}

fn screenshot_reply_to_tool_result(r: &Value) -> Result<CallToolResult, ApiError> {
    if r.get("unchanged").and_then(Value::as_bool) == Some(true) {
        return Ok(ok(r.clone()));
    }
    let (img, mut text) = screenshot_blocks(r)?;
    let mut meta = json!({
        "width": r["width"],
        "height": r["height"],
        "age_ms": r["age_ms"],
        "frame_gen": r.get("frame_gen").cloned().unwrap_or(Value::Null),
    });
    if let Some(grid) = r.get("grid") {
        meta["grid"] = grid.clone();
        text.push_str(&format!(" grid={}x{}", grid["cols"], grid["rows"]));
    }
    if let Some(marks) = r.get("marks") {
        meta["marks"] = marks.clone();
        if let Some(arr) = marks.as_array() {
            text.push_str(&format!(" marks={}", arr.len()));
        }
    }
    let mut res = CallToolResult::success(vec![img, ContentBlock::text(text)]);
    if r.get("grid").is_some() || r.get("marks").is_some() {
        res.structured_content = Some(meta);
    }
    Ok(res)
}

fn ok(v: Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(v.to_string())]);
    result.structured_content = Some(v);
    result
}

fn outcome(r: Result<CallToolResult, ApiError>) -> CallToolResult {
    match r {
        Ok(v) => v,
        Err(e) => {
            let mut failed = CallToolResult::success(vec![ContentBlock::text(error_text(e))]);
            failed.is_error = Some(true);
            failed
        }
    }
}

fn error_text(e: ApiError) -> String {
    let mut text = e
        .body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("request failed")
        .to_string();
    if let Some(o) = e.body.as_object() {
        for (k, v) in o {
            if k == "error" || v.is_null() {
                continue;
            }
            match v.as_str() {
                Some(s) => text.push_str(&format!("; {k}={s}")),
                None => text.push_str(&format!("; {k}={v}")),
            }
        }
    }
    text
}

fn public(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("key");
            for v in o.values_mut() {
                public(v);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(public),
        _ => {}
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "rd-mcp",
    instructions = "Each `connect` call starts one remote-desktop session (use `list_devices` to discover permitted named devices). Poll with `session_status` (or pass `wait_s`) until `state` is `connected`, then use `screenshot` (supports `grid`, `ocr_marks`, `if_changed_since`), `find_text`, `click_text`, `click_mark`, `input` (supports batch `commands`, `coord_space`, `wait_settle_ms`, `if_frame_gen`, `return_screenshot`), `wait_for_screen_change`, `wait_for_condition`, `session_history`, `switch_display`, `clipboard`, `file_transfer`, `terminal`, `system_action`, `recording`, and `reconnect`. Close with `close_session`."
)]
impl ServerHandler for Gateway {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_removed() {
        let mut v = json!({"id":"s1","key":"k","state":"connected","status":{"key":"k","screen":[1,2]}});
        public(&mut v);
        assert_eq!(v, json!({"id":"s1","state":"connected","status":{"screen":[1,2]}}));
        let mut v = json!({"sessions":[{"id":"s1","key":"k"},{"id":"s2","key":null}]});
        public(&mut v);
        assert_eq!(v, json!({"sessions":[{"id":"s1"},{"id":"s2"}]}));
    }

    #[test]
    fn error_text_has_state_and_reason() {
        let e = ApiError::conflict(json!({"error":"session is not connected","state":"connecting","disconnect_reason":null}));
        let text = error_text(e);
        assert_eq!(text, "session is not connected; state=connecting");
        let e = ApiError::conflict(json!({"error":"x","expired":"idle","client_login_error":"Wrong Password"}));
        assert_eq!(error_text(e), "x; client_login_error=Wrong Password; expired=idle");
        let e = ApiError::not_found("session s9 not found");
        assert_eq!(error_text(e), "session s9 not found");
    }
}
