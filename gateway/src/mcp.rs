//! MCP server (`rd-mcp --mcp` on stdio, and `rd-mcp --mcp-http` over Streamable HTTP):
//! exposes the session manager as MCP tools with per-agent ACL enforcement.
//!
//! Thin wrappers over `Manager`, called in-process: no loopback HTTP is involved. Everything the
//! tools return is built from the session views, without the server key, so no password or key
//! reaches the MCP client, the logs or an error text.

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
use crate::http::{input_command, INPUT_TIMEOUT, SCREENSHOT_TIMEOUT};
use crate::image_util::{CropRect, ImageFormatKind, ScreenshotOptions};
use crate::manager::{CreateBody, FileTransferRequest, Manager};
use crate::policy::AgentIdentity;

/// The client's reply when it has not decoded a frame yet.
const NO_FRAME: &str = "No frame yet";
/// Retries after the first failed attempt, with a pause before each.
const NO_FRAME_RETRIES: u32 = 2;
const NO_FRAME_PAUSE: Duration = Duration::from_secs(1);
/// How often `connect` with `wait_s` looks at the session.
const WAIT_POLL: Duration = Duration::from_millis(100);
/// Upper bound on ending all sessions when the MCP client goes away.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Gateway {
    manager: Arc<Manager>,
    default_actor: AgentIdentity,
    tool_router: ToolRouter<Self>,
}

/// `connect` arguments. No `Debug` on purpose: it carries secrets.
#[derive(Deserialize, JsonSchema)]
struct ConnectArgs {
    /// Name of a device in the gateway's device store (its target, server, key and encrypted
    /// password are used). Mutually exclusive with `target_id` and `password`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    /// RustDesk ID of the target, without spaces (omit when `device` is given)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_id: Option<String>,
    /// Remote password. Omit for consent mode
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    /// Server key; omit to use the gateway's default
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    /// Rendezvous server `host` (= `host:21116`) or `host:port`; omit to use the device's server (empty there = RustDesk's public server) or the gateway's default
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server: Option<String>,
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
}

#[derive(Deserialize, JsonSchema)]
struct SessionArgs {
    /// Session id returned by `connect`
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct CropArgs {
    /// Left X coordinate in remote screen pixels
    x: u32,
    /// Top Y coordinate in remote screen pixels
    y: u32,
    /// Crop width in pixels (> 0)
    width: u32,
    /// Crop height in pixels (> 0)
    height: u32,
}

#[derive(Deserialize, JsonSchema)]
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
}

#[derive(Deserialize, JsonSchema)]
struct InputArgs {
    /// Session id returned by `connect`
    id: String,
    /// One client command object, e.g. {"type":"click","x":10,"y":20}
    command: Value,
}

#[derive(Deserialize, JsonSchema)]
struct ClipboardArgs {
    /// Session id returned by `connect`
    id: String,
    /// `get` to read the remote clipboard, or `set` to write text to it
    action: String,
    /// Text to place on the remote clipboard (required when `action` is `set`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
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
struct RecordingArgs {
    /// Session id returned by `connect`
    id: String,
    /// One of `start`, `stop`, `status`
    action: String,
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

    /// Resolve the caller identity: in Streamable HTTP MCP mode, the Axum auth middleware
    /// attaches `AgentIdentity` to `http::request::Parts::extensions`; in stdio mode, falls back
    /// to `self.default_actor` (Admin or `--agent <name>`).
    fn actor(&self, ctx: &RequestContext<RoleServer>) -> AgentIdentity {
        ctx.extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<AgentIdentity>())
            .cloned()
            .unwrap_or_else(|| self.default_actor.clone())
    }

    /// Serve MCP on stdin/stdout until the client disconnects, then end every session.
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
}

#[tool_router]
impl Gateway {
    /// Start a session to a remote target.
    #[tool(description = "Start a session to a remote target (by named device or target_id)")]
    async fn connect(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ConnectArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_connect(a, &actor).await.map(ok))
    }

    /// List every session visible to this caller.
    #[tool(description = "List every session with its state, lease, reconnect and recording status")]
    async fn list_sessions(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        let actor = self.actor(&ctx);
        let mut v = self.manager.list_for(&actor, Instant::now()).await;
        public(&mut v);
        ok(v)
    }

    /// One session's view.
    #[tool(description = "One session's view: state, screen, last action, reconnect verification and reasons")]
    async fn session_status(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SessionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_status(&a.id, &actor).await.map(ok))
    }

    /// Capture the current screen of a session.
    #[tool(description = "Capture the current screen as an image with optional resizing, cropping, grayscale, and format/quality compression")]
    async fn screenshot(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ScreenshotArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_screenshot(a, &actor).await)
    }

    /// Send one input command to a session.
    #[tool(description = "Send one input command to a session and return the client's reply. The session must be connected")]
    async fn input(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<InputArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_input(a, &actor).await.map(ok))
    }

    /// Close one session.
    #[tool(description = "Close one session: release all keys and buttons, finalize any recording, then end it")]
    async fn close_session(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SessionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_close(&a.id, &actor).await.map(ok))
    }

    /// Close every session permitted for this caller.
    #[tool(description = "Close every session at once")]
    async fn kill_all(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        let actor = self.actor(&ctx);
        let killed = self.manager.close_all_for(&actor, "closed by kill_all").await;
        tracing::info!(killed, agent = ?actor.agent_name(), "kill_all: sessions closed");
        ok(json!({ "killed": killed }))
    }

    /// Reconnect a session and verify remote peer state.
    #[tool(description = "Reconnect a session with a fresh client process and verify target identity and screen state")]
    async fn reconnect(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<SessionArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_reconnect(&a.id, &actor).await.map(ok))
    }

    /// Read or write the remote clipboard.
    #[tool(description = "Read (`get`) or write (`set`) text on the remote machine's clipboard")]
    async fn clipboard(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<ClipboardArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_clipboard(a, &actor).await.map(ok))
    }

    /// List, download, upload, mkdir, or remove remote files.
    #[tool(description = "Transfer or manage files on the remote machine (`list`, `download`, `upload`, `mkdir`, `remove`)")]
    async fn file_transfer(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<FileTransferArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_file_transfer(a, &actor).await.map(ok))
    }

    /// Start, stop, or inspect QA evidence recording on a session.
    #[tool(description = "Start, stop, or inspect QA evidence recording (audit log, screenshots, HTML timeline report)")]
    async fn recording(&self, ctx: RequestContext<RoleServer>, Parameters(a): Parameters<RecordingArgs>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.do_recording(a, &actor).await.map(ok))
    }

    /// List named devices from the device store permitted for this agent.
    #[tool(description = "List named devices in the device store that this agent is permitted to connect to (no secrets)")]
    async fn list_devices(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        let actor = self.actor(&ctx);
        outcome(self.manager.list_devices_for(&actor).map(ok))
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
            auto_reconnect: a.auto_reconnect,
            max_reconnect_attempts: a.max_reconnect_attempts,
            record: a.record,
        };
        let mut view = self.manager.create_for(body, actor, Instant::now()).await?;
        let id = view["id"].as_str().unwrap_or_default().to_string();
        if let Some(s) = a.wait_s {
            let deadline = Instant::now() + Duration::from_secs(s);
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
                Some(CropRect {
                    x: c.x,
                    y: c.y,
                    width: c.width,
                    height: c.height,
                })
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
        Ok(CallToolResult::success(vec![
            ContentBlock::Image(ImageContent::new(data, mime)),
            ContentBlock::text(text),
        ]))
    }

    async fn do_input(&self, a: InputArgs, actor: &AgentIdentity) -> Result<Value, ApiError> {
        let (cmd, kind) = input_command(&a.command)?;
        let value = self
            .manager
            .forward_for(&a.id, cmd, INPUT_TIMEOUT, Some(&kind), actor, Instant::now())
            .await?;
        tracing::debug!(session = %a.id, action = %kind, "input forwarded");
        Ok(value)
    }

    async fn do_clipboard(&self, a: ClipboardArgs, actor: &AgentIdentity) -> Result<Value, ApiError> {
        match a.action.as_str() {
            "get" => self.manager.clipboard_get_for(&a.id, actor, Instant::now()).await,
            "set" => {
                let text = a
                    .text
                    .as_deref()
                    .ok_or_else(|| ApiError::bad_request("text is required when clipboard action is 'set'"))?;
                self.manager.clipboard_set_for(&a.id, text, actor, Instant::now()).await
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
            "start" => self.manager.start_recording_for(&a.id, actor).await,
            "stop" => self.manager.stop_recording_for(&a.id, actor, "stopped by MCP recording tool").await,
            "status" => self.manager.recording_status_for(&a.id, actor).await,
            other => Err(ApiError::bad_request(format!(
                "unknown recording action \"{other}\"; allowed: start, stop, status"
            ))),
        }
    }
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
    instructions = "Each `connect` call starts one remote-desktop session (use `list_devices` to discover permitted named devices). Poll with `session_status` (or pass `wait_s`) until `state` is `connected`, then use `screenshot`, `input`, `clipboard`, `file_transfer`, `recording`, and `reconnect`. Close with `close_session`."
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
