//! HTTP server: bearer-token / per-agent / RustDesk-API auth, REST control API,
//! `/healthz`, `/metrics` (Prometheus), `/events` (SSE), and optional Streamable HTTP MCP.

use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Extension, Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt as _;
use zeroize::Zeroizing;

use crate::error::ApiError;
use crate::image_util::ScreenshotOptions;
use crate::manager::{CreateBody, FileTransferRequest, Manager, SystemActionRequest, TerminalRequest};
use crate::policy::AgentIdentity;

/// Command types accepted by `POST /sessions/{id}/input`.
pub const INPUT_TYPES: &[&str] = &[
    "mousemove",
    "mousedown",
    "mouseup",
    "click",
    "rightclick",
    "doubleclick",
    "tripleclick",
    "middleclick",
    "drag",
    "drag_path",
    "scroll",
    "keydown",
    "keyup",
    "keypress",
    "type",
    "hotkey",
    "key",
    "touchmove",
    "release_all",
    "nav",
];

/// Time the client gets to apply one input command.
pub(crate) const INPUT_TIMEOUT: Duration = Duration::from_secs(3);
/// Time the client gets to capture and send a screenshot.
pub(crate) const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn router(manager: Arc<Manager>) -> Router {
    let cfg = manager.config().clone();
    let mut protected = Router::new();

    if cfg.serve_rest_api() {
        let upload_limit = cfg.max_file_transfer_bytes.saturating_mul(4) / 3 + 1024 * 1024;
        protected = protected
            .route("/sessions", post(create).get(list))
            .route("/sessions/{id}", get(status).delete(delete_session))
            .route("/sessions/{id}/history", get(session_history))
            .route("/sessions/{id}/screenshot", post(screenshot))
            .route("/sessions/{id}/find_text", post(find_text))
            .route("/sessions/{id}/click_text", post(click_text))
            .route("/sessions/{id}/click_mark", post(click_mark))
            .route("/sessions/{id}/input", post(input))
            .route("/sessions/{id}/input/batch", post(input))
            .route("/sessions/{id}/reconnect", post(reconnect))
            .route("/sessions/{id}/display", post(switch_display))
            .route(
                "/sessions/{id}/clipboard",
                get(clipboard_get)
                    .post(clipboard_set)
                    .layer(axum::extract::DefaultBodyLimit::max(upload_limit)),
            )
            .route(
                "/sessions/{id}/files",
                post(file_transfer).layer(axum::extract::DefaultBodyLimit::max(upload_limit)),
            )
            .route("/sessions/{id}/terminal", post(terminal))
            .route("/sessions/{id}/system", post(system_action))
            .route("/sessions/{id}/wait_screen_change", post(wait_screen_change))
            .route("/sessions/{id}/wait_condition", post(wait_condition))
            .route("/sessions/{id}/recording", get(recording_status))
            .route("/sessions/{id}/recording/start", post(recording_start))
            .route("/sessions/{id}/recording/stop", post(recording_stop))
            .route("/devices", get(list_devices))
            .route("/wol", post(wol_endpoint))
            .route("/events", get(events_sse))
            .route("/kill", post(kill));
        if !cfg.metrics_public {
            protected = protected.route("/metrics", get(metrics_endpoint));
        }
    }

    if cfg.serve_mcp_http() {
        let mut mcp_cfg = StreamableHttpServerConfig::default();
        let min_body = cfg.max_file_transfer_bytes.saturating_mul(4) / 3 + 1024 * 1024;
        if min_body > mcp_cfg.max_request_body_bytes {
            mcp_cfg.max_request_body_bytes = min_body;
        }
        if cfg.allowed_hosts.iter().any(|h| h == "*") {
            mcp_cfg = mcp_cfg.disable_allowed_hosts();
        } else if !cfg.allowed_hosts.is_empty() {
            mcp_cfg = mcp_cfg.with_allowed_hosts(cfg.allowed_hosts.clone());
        } else if !cfg.listen.ip().is_loopback() {
            mcp_cfg = mcp_cfg.disable_allowed_hosts();
        }
        let mcp_manager = manager.clone();
        let service = StreamableHttpService::new(
            move || Ok(crate::mcp::Gateway::new(mcp_manager.clone())),
            Arc::new(LocalSessionManager::default()),
            mcp_cfg,
        );
        protected = protected.nest_service(&cfg.mcp_path, service);
    }

    let protected = protected
        .layer(middleware::from_fn_with_state(manager.clone(), auth))
        .with_state(manager.clone());

    let mut public = Router::new().route("/healthz", get(healthz));
    if cfg.metrics_public {
        public = public.route("/metrics", get(metrics_endpoint));
    }
    public
        .with_state(manager.clone())
        .merge(protected)
        .layer(middleware::from_fn_with_state(manager, security_headers_and_origin))
}

/// Attach defensive HTTP headers to every response and reject cross-origin browser requests
/// targeting loopback REST listeners unless explicitly permitted via `allowed_hosts`.
async fn security_headers_and_origin(
    State(manager): State<Arc<Manager>>,
    req: Request,
    next: Next,
) -> Response {
    let cfg = manager.config();
    let enforce_hosts = (cfg.listen.ip().is_loopback() || !cfg.allowed_hosts.is_empty())
        && !cfg.allowed_hosts.iter().any(|h| h == "*");
    if enforce_hosts {
        let allow_loopback = cfg.listen.ip().is_loopback();
        if let Some(host_hdr) = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()) {
            if !is_allowed_host(host_hdr, &cfg.allowed_hosts, allow_loopback) {
                return ApiError::forbidden("disallowed Host header")
                    .into_response();
            }
        }
        if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            if !is_allowed_origin(origin, &cfg.allowed_hosts, allow_loopback) {
                return ApiError::forbidden("cross-origin browser request rejected")
                    .into_response();
            }
        }
    }
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    resp
}

fn is_allowed_host(host_header: &str, allowed_hosts: &[String], allow_loopback: bool) -> bool {
    let trimmed = host_header.trim();
    if trimmed.is_empty() || trimmed.contains('@') || trimmed.contains('/') || trimmed.contains('\\') {
        return false;
    }
    let url = match reqwest::Url::parse(&format!("http://{trimmed}")) {
        Ok(u) => u,
        Err(_) => return false,
    };
    if !url.username().is_empty() || url.password().is_some() || url.path() != "/" || url.query().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    (allow_loopback && matches!(host_unbracketed, "localhost" | "127.0.0.1" | "::1"))
        || allowed_hosts
            .iter()
            .any(|a| a.eq_ignore_ascii_case(host) || a.eq_ignore_ascii_case(host_unbracketed) || a.eq_ignore_ascii_case(trimmed))
}

fn is_allowed_origin(origin: &str, allowed_hosts: &[String], allow_loopback: bool) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    let host_port = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    (allow_loopback && matches!(host_unbracketed, "localhost" | "127.0.0.1" | "::1"))
        || allowed_hosts.iter().any(|a| {
            a.eq_ignore_ascii_case(host)
                || a.eq_ignore_ascii_case(host_unbracketed)
                || a.eq_ignore_ascii_case(&host_port)
        })
}

async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok", "version": crate::VERSION }))
}

async fn metrics_endpoint(State(m): State<Arc<Manager>>) -> impl IntoResponse {
    let active = m.active_session_count().await;
    let body = m.telemetry().render_prometheus(active);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        body,
    )
}

async fn events_sse(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let rx = m.telemetry().subscribe();
    let stream = BroadcastStream::new(rx).filter_map(move |item| {
        let ev = item.ok()?;
        if actor.can_access_session(ev.owner_agent.as_deref()).is_err() {
            return None;
        }
        let data = serde_json::to_string(&ev).ok()?;
        Some(Ok(Event::default().event(ev.kind).data(data)))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Every protected request must carry `Authorization: Bearer <token>` matching either static
/// `RDAI_TOKEN` / `[[agents]]` or (when configured) `--rustdesk-api-url` `/api/currentUser`.
async fn auth(State(manager): State<Arc<Manager>>, mut req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let mut identity = given.and_then(|g| manager.policy().authenticate(g));
    if identity.is_none() {
        if let (Some(tok), Some(api)) = (given.filter(|s| !s.is_empty()), manager.rustdesk_api()) {
            if let Some(user) = api.authenticate(tok).await {
                identity = Some(AgentIdentity::RustDeskUser {
                    username: user.username,
                    access_token: Arc::new(Zeroizing::new(tok.to_string())),
                    is_admin: user.is_admin,
                });
            }
        }
    }
    let Some(identity) = identity else {
        manager
            .telemetry()
            .auth_failures_total
            .fetch_add(1, Ordering::Relaxed);
        return ApiError::new(StatusCode::UNAUTHORIZED, "missing or invalid bearer token").into_response();
    };
    req.extensions_mut().insert(identity);
    next.run(req).await
}

async fn create(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    body: Result<Json<CreateBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    let v = m.create_for(body, &actor, Instant::now()).await?;
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

async fn list(State(m): State<Arc<Manager>>, Extension(actor): Extension<AgentIdentity>) -> Json<Value> {
    Json(m.list_for(&actor, Instant::now()).await)
}

async fn list_devices(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.list_devices_for(&actor).await?))
}

async fn status(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.status_for(&id, &actor, Instant::now()).await?))
}

#[derive(Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    before: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn session_history(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<HistoryQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        m.session_history_for(&id, q.query.as_deref(), q.before, q.limit.unwrap_or(20), &actor)
            .await?,
    ))
}

async fn delete_session(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.delete_for(&id, &actor, Instant::now()).await?))
}

async fn reconnect(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.reconnect_for(&id, &actor, Instant::now()).await?))
}

#[derive(Deserialize)]
struct DisplayBody {
    display: i32,
}

async fn switch_display(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: Result<Json<DisplayBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    Ok(Json(
        m.switch_display_for(&id, body.display, &actor, Instant::now()).await?,
    ))
}

#[cfg(test)]
pub(crate) fn screenshot_command(body: &Value) -> Result<Value, ApiError> {
    let opts = ScreenshotOptions::from_json(body)?;
    Ok(opts.to_client_command())
}

async fn screenshot(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let opts = if body.is_empty() {
        ScreenshotOptions::default()
    } else {
        let v: Value =
            serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?;
        ScreenshotOptions::from_json(&v)?
    };
    Ok(Json(
        m.screenshot_for(&id, opts, SCREENSHOT_TIMEOUT, &actor, Instant::now()).await?,
    ))
}

#[derive(Deserialize)]
struct FindTextBody {
    query: String,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    min_score: Option<u32>,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    crop: Option<crate::image_util::CropRect>,
}

async fn find_text(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    Json(body): Json<FindTextBody>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        m.find_text_for(
            &id,
            &body.query,
            body.max_results.unwrap_or(10),
            body.min_score.unwrap_or(40),
            body.case_sensitive.unwrap_or(false),
            body.crop,
            &actor,
            Instant::now(),
        )
        .await?,
    ))
}

#[derive(Deserialize)]
struct ClickTextBody {
    query: String,
    #[serde(default)]
    occurrence: Option<usize>,
    #[serde(default)]
    button: Option<String>,
    #[serde(default)]
    min_score: Option<u32>,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    dry_run: Option<bool>,
    #[serde(default)]
    if_frame_gen: Option<u64>,
    #[serde(default)]
    wait_settle_ms: Option<u64>,
    #[serde(default)]
    return_screenshot: Option<bool>,
}

async fn click_text(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    Json(body): Json<ClickTextBody>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        m.click_text_for(
            &id,
            &body.query,
            body.occurrence.unwrap_or(0),
            body.button.as_deref().unwrap_or("left"),
            body.min_score.unwrap_or(40),
            body.case_sensitive.unwrap_or(false),
            body.dry_run.unwrap_or(false),
            body.if_frame_gen,
            body.wait_settle_ms,
            body.return_screenshot.unwrap_or(false),
            ScreenshotOptions::default(),
            &actor,
            Instant::now(),
        )
        .await?,
    ))
}

#[derive(Deserialize)]
struct ClickMarkBody {
    #[serde(default)]
    mark: Option<u32>,
    #[serde(default)]
    cell: Option<String>,
    #[serde(default)]
    button: Option<String>,
    #[serde(default)]
    allow_stale: Option<bool>,
    #[serde(default)]
    if_frame_gen: Option<u64>,
    #[serde(default)]
    wait_settle_ms: Option<u64>,
    #[serde(default)]
    return_screenshot: Option<bool>,
}

async fn click_mark(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    Json(body): Json<ClickMarkBody>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        m.click_mark_for(
            &id,
            body.mark,
            body.cell.as_deref(),
            body.button.as_deref().unwrap_or("left"),
            body.allow_stale.unwrap_or(false),
            body.if_frame_gen,
            body.wait_settle_ms,
            body.return_screenshot.unwrap_or(false),
            ScreenshotOptions::default(),
            &actor,
            Instant::now(),
        )
        .await?,
    ))
}

/// Body = one client command object; `status`, `screenshot` and unknown types are rejected.
pub(crate) fn input_command(body: &Value) -> Result<(Value, String), ApiError> {
    let obj = body.as_object().ok_or_else(|| ApiError::bad_request("body must be a JSON object"))?;
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("body must have a string \"type\""))?;
    if !INPUT_TYPES.contains(&kind) {
        return Err(ApiError::bad_request(format!(
            "\"{kind}\" is not an input command; allowed: {}",
            INPUT_TYPES.join(", ")
        )));
    }
    Ok((body.clone(), kind.to_string()))
}

async fn input(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let obj = body
        .as_object()
        .ok_or_else(|| ApiError::bad_request("body must be a JSON object"))?;
    let is_enhanced = obj.contains_key("commands")
        || obj.contains_key("coord_space")
        || obj.contains_key("wait_settle_ms")
        || obj.contains_key("settle_preset")
        || obj.contains_key("settle_between_batch")
        || obj.contains_key("return_screenshot")
        || obj.contains_key("screenshot_after_ms")
        || obj.contains_key("paste_threshold")
        || obj.contains_key("if_frame_gen")
        || obj.contains_key("shift_enter_newlines")
        || obj.contains_key("block_on_loop_stop")
        || obj.contains_key("delay_ms");
    if !is_enhanced {
        let (cmd, kind) = input_command(&body)?;
        let value = m
            .input_enhanced_for(
                &id,
                crate::agent_helpers::EnhancedInputRequest {
                    commands: vec![cmd],
                    ..Default::default()
                },
                INPUT_TIMEOUT,
                &actor,
                Instant::now(),
            )
            .await?;
        tracing::debug!(session = %id, action = %kind, "input forwarded");
        return Ok(Json(value));
    }

    let commands: Vec<Value> = if let Some(arr) = obj.get("commands") {
        arr.as_array()
            .ok_or_else(|| ApiError::bad_request("commands must be a JSON array"))?
            .clone()
    } else if let Some(cmd) = obj.get("command") {
        vec![cmd.clone()]
    } else {
        vec![body.clone()]
    };
    let coord_space = match obj.get("coord_space").and_then(Value::as_str) {
        Some(s) => crate::agent_helpers::CoordSpace::parse(s)?,
        None => crate::agent_helpers::CoordSpace::Native,
    };
    let delay_ms = obj.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
    let wait_settle_ms = obj.get("wait_settle_ms").and_then(Value::as_u64);
    let screenshot_after_ms = obj.get("screenshot_after_ms").and_then(Value::as_u64);
    let return_screenshot = obj
        .get("return_screenshot")
        .and_then(Value::as_bool)
        .unwrap_or(wait_settle_ms.is_some() || screenshot_after_ms.is_some());
    let paste_threshold = obj
        .get("paste_threshold")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let screenshot_opts = match obj.get("screenshot_options") {
        Some(so) if !so.is_null() => ScreenshotOptions::from_json(so)?,
        _ => ScreenshotOptions::default(),
    };
    let settle_preset = match obj.get("settle_preset").and_then(Value::as_str) {
        Some(s) => crate::image_util::SettlePreset::parse(s)?,
        None => crate::image_util::SettlePreset::Default,
    };
    let settle_between_batch = obj
        .get("settle_between_batch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let if_frame_gen = obj.get("if_frame_gen").and_then(Value::as_u64);
    let shift_enter_newlines = obj
        .get("shift_enter_newlines")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let block_on_loop_stop = obj
        .get("block_on_loop_stop")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let req = crate::agent_helpers::EnhancedInputRequest {
        commands,
        delay_ms,
        coord_space,
        wait_settle_ms,
        settle_preset,
        settle_between_batch,
        screenshot_after_ms,
        return_screenshot,
        screenshot_opts,
        paste_threshold,
        if_frame_gen,
        shift_enter_newlines,
        block_on_loop_stop,
    };
    let value = m
        .input_enhanced_for(&id, req, INPUT_TIMEOUT, &actor, Instant::now())
        .await?;
    Ok(Json(value))
}

async fn clipboard_get(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.clipboard_get_for(&id, &actor, Instant::now()).await?))
}

#[derive(Deserialize)]
struct ClipboardSetBody {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    image_base64: Option<String>,
}

async fn clipboard_set(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: Result<Json<ClipboardSetBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    Ok(Json(
        m.clipboard_set_for(&id, body.text.as_deref(), body.image_base64.as_deref(), &actor, Instant::now())
            .await?,
    ))
}

async fn file_transfer(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: Result<Json<FileTransferRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    Ok(Json(m.file_transfer_for(&id, body, &actor, Instant::now()).await?))
}

async fn terminal(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: Result<Json<TerminalRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    Ok(Json(m.terminal_for(&id, body, &actor, Instant::now()).await?))
}

async fn system_action(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: Result<Json<SystemActionRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    Ok(Json(
        m.system_action_for(Some(&id), body, &actor, Instant::now()).await?,
    ))
}

#[derive(Deserialize)]
struct WolBody {
    mac: String,
    #[serde(default)]
    broadcast: Option<String>,
}

async fn wol_endpoint(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    body: Result<Json<WolBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    let req = SystemActionRequest {
        action: "wol".into(),
        mac: Some(body.mac),
        broadcast: body.broadcast,
    };
    Ok(Json(m.system_action_for(None, req, &actor, Instant::now()).await?))
}

async fn wait_screen_change(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let v: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?
    };
    let timeout_s = v.get("timeout_s").and_then(Value::as_u64).unwrap_or(10);
    let poll_ms = v.get("poll_ms").and_then(Value::as_u64).unwrap_or(300);
    let min_diff = v.get("min_diff_percent").and_then(Value::as_f64).unwrap_or(0.5);
    let mode = v.get("mode").and_then(Value::as_str);
    let max_cell_threshold = v.get("max_cell_threshold").and_then(Value::as_u64).map(|x| x.min(255) as u8);
    let opts = ScreenshotOptions::from_json(&v)?;
    Ok(Json(
        m.wait_for_screen_change_for(
            &id,
            timeout_s,
            poll_ms,
            min_diff,
            mode,
            max_cell_threshold,
            opts,
            &actor,
            Instant::now(),
        )
        .await?,
    ))
}

async fn wait_condition(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let v: Value =
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?;
    let condition = v
        .get("condition")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("condition is required"))?;
    let timeout_s = v.get("timeout_s").and_then(Value::as_u64).unwrap_or(15);
    let poll_ms = v.get("poll_ms").and_then(Value::as_u64).unwrap_or(500);
    let return_screenshot = v
        .get("return_screenshot")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let opts = ScreenshotOptions::from_json(&v)?;
    Ok(Json(
        m.wait_for_condition_for(
            &id,
            condition,
            timeout_s,
            poll_ms,
            opts.crop,
            return_screenshot,
            opts,
            &actor,
            Instant::now(),
        )
        .await?,
    ))
}

async fn recording_status(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.recording_status_for(&id, &actor).await?))
}

async fn recording_start(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let interval_ms = if body.is_empty() {
        None
    } else {
        let v: Value =
            serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?;
        v.get("interval_ms").and_then(Value::as_u64)
    };
    Ok(Json(m.start_recording_for(&id, interval_ms, &actor).await?))
}

async fn recording_stop(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        m.stop_recording_for(&id, &actor, "stopped by POST /recording/stop").await?,
    ))
}

async fn kill(State(m): State<Arc<Manager>>, Extension(actor): Extension<AgentIdentity>) -> Json<Value> {
    let killed = m.close_all_for(&actor, "closed by POST /kill").await;
    tracing::info!(killed, agent = ?actor.agent_name(), "kill: sessions closed");
    Json(json!({ "killed": killed }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::constant_time_eq;
    use crate::session::ConnState;

    #[test]
    fn input_whitelist() {
        for body in [
            json!({"type":"click","x":10,"y":20}),
            json!({"type":"rightclick","x":10,"y":20,"ctrl":true}),
            json!({"type":"doubleclick","x":10,"y":20,"alt":false,"ctrl":false,"shift":false,"command":true}),
            json!({"type":"keydown","key":"enter"}),
            json!({"type":"keyup","key":"13"}),
        ] {
            let (cmd, kind) = input_command(&body).unwrap();
            assert_eq!(cmd, body, "the body is not rewritten");
            assert_eq!(kind, body["type"].as_str().unwrap());
        }
        assert!(input_command(&json!({"type":"click","x":1,"y":2})).is_ok());
        assert!(input_command(&json!({"type":"release_all"})).is_ok());
        for bad in [
            json!({"type":"status"}),
            json!({"type":"screenshot"}),
            json!({"type":"reboot"}),
            json!({}),
            json!({"type":1}),
            json!([]),
        ] {
            assert!(input_command(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn screenshot_body() {
        assert_eq!(screenshot_command(&json!({})).unwrap(), json!({"type":"screenshot"}));
        assert_eq!(
            screenshot_command(&json!({"max_width":1280,"format":"png","junk":1})).unwrap(),
            json!({"type":"screenshot","max_width":1280,"format":"png"})
        );
        assert!(screenshot_command(&json!({"format":"gif"})).is_err());
        assert!(screenshot_command(&json!({"max_width":-1})).is_err());
    }

    #[test]
    fn token_comparison() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn state_vocabulary() {
        assert_eq!(ConnState::from_client("awaiting_accept").unwrap().as_str(), "awaiting_accept");
        assert_eq!(ConnState::from_client("reconnecting").unwrap().as_str(), "reconnecting");
        assert!(ConnState::from_client("paused").is_none());
    }

    #[test]
    fn loopback_origin_and_host_reject_spoofing() {
        assert!(is_allowed_origin("http://localhost:3000", &[], true));
        assert!(is_allowed_origin("http://127.0.0.1:8090", &[], true));
        assert!(is_allowed_origin("http://[::1]:8090", &[], true));
        assert!(!is_allowed_origin("http://localhost:80@evil.com", &[], true));
        assert!(!is_allowed_origin("http://[::1]evil.com", &[], true));
        assert!(!is_allowed_origin("https://evil.com", &[], true));
        assert!(!is_allowed_origin("http://localhost/path", &[], true));
        assert!(is_allowed_host("127.0.0.1:8090", &[], true));
        assert!(is_allowed_host("localhost:8090", &[], true));
        assert!(!is_allowed_host("evil.com:8090", &[], true));
        assert!(!is_allowed_host("localhost@evil.com", &[], true));
        // Non-loopback listener with explicit allowed_hosts enforces the allowlist.
        let allowed = vec!["gw.example.com".to_string()];
        assert!(is_allowed_host("gw.example.com:8090", &allowed, false));
        assert!(!is_allowed_host("127.0.0.1:8090", &allowed, false));
        assert!(is_allowed_origin("https://gw.example.com", &allowed, false));
        assert!(!is_allowed_origin("https://evil.com", &allowed, false));
    }
}
