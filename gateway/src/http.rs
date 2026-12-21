//! HTTP server: bearer-token / per-agent auth, REST control API, `/healthz`,
//! and optional Streamable HTTP MCP transport mounted at `--mcp-path` (default `/mcp`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Extension, Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::image_util::ScreenshotOptions;
use crate::manager::{CreateBody, FileTransferRequest, Manager};
use crate::policy::{AgentIdentity, PolicyRegistry};

/// Command types accepted by `POST /sessions/{id}/input`.
pub const INPUT_TYPES: &[&str] = &[
    "mousemove",
    "mousedown",
    "mouseup",
    "click",
    "rightclick",
    "doubleclick",
    "drag",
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
    let policy = manager.policy().clone();

    let mut protected = Router::new();

    if cfg.serve_rest_api() {
        protected = protected
            .route("/sessions", post(create).get(list))
            .route("/sessions/{id}", get(status).delete(delete_session))
            .route("/sessions/{id}/screenshot", post(screenshot))
            .route("/sessions/{id}/input", post(input))
            .route("/sessions/{id}/reconnect", post(reconnect))
            .route("/sessions/{id}/clipboard", get(clipboard_get).post(clipboard_set))
            .route("/sessions/{id}/files", post(file_transfer))
            .route("/sessions/{id}/recording", get(recording_status))
            .route("/sessions/{id}/recording/start", post(recording_start))
            .route("/sessions/{id}/recording/stop", post(recording_stop))
            .route("/devices", get(list_devices))
            .route("/kill", post(kill));
    }

    if cfg.serve_mcp_http() {
        let mut mcp_cfg = StreamableHttpServerConfig::default();
        // Ensure body limit covers max_file_transfer_bytes (base64 expands by 4/3).
        let min_body = cfg.max_file_transfer_bytes.saturating_mul(4) / 3 + 1024 * 1024;
        if min_body > mcp_cfg.max_request_body_bytes {
            mcp_cfg.max_request_body_bytes = min_body;
        }
        if cfg.allowed_hosts.iter().any(|h| h == "*") {
            mcp_cfg = mcp_cfg.disable_allowed_hosts();
        } else if !cfg.allowed_hosts.is_empty() {
            mcp_cfg = mcp_cfg.with_allowed_hosts(cfg.allowed_hosts.clone());
        } else if !cfg.listen.ip().is_loopback() {
            // Non-loopback bindings (Docker / Apple Containers / VPS) rely on bearer-token auth
            // and frequently arrive with container or reverse-proxy Host headers.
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
        .layer(middleware::from_fn_with_state(policy, auth))
        .with_state(manager);

    Router::new()
        .route("/healthz", get(healthz))
        .merge(protected)
}

async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok", "version": crate::VERSION }))
}

/// Every protected request must carry `Authorization: Bearer <token>` matching either the master
/// `RDAI_TOKEN` (Admin) or a configured `[[agents]]` token.
async fn auth(State(policy): State<PolicyRegistry>, mut req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let Some(identity) = given.and_then(|g| policy.authenticate(g)) else {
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
    Ok(Json(m.list_devices_for(&actor)?))
}

async fn status(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.status_for(&id, &actor, Instant::now()).await?))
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

/// Legacy helper kept for unit tests and compatibility.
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
    let (cmd, kind) = input_command(&body)?;
    let value = m
        .forward_for(&id, cmd, INPUT_TIMEOUT, Some(&kind), &actor, Instant::now())
        .await?;
    tracing::debug!(session = %id, action = %kind, "input forwarded");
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
    text: String,
}

async fn clipboard_set(
    State(m): State<Arc<Manager>>,
    Extension(actor): Extension<AgentIdentity>,
    Path(id): Path<String>,
    body: Result<Json<ClipboardSetBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|e| ApiError::bad_request(format!("invalid JSON body: {}", e.body_text())))?;
    Ok(Json(m.clipboard_set_for(&id, &body.text, &actor, Instant::now()).await?))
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
) -> Result<Json<Value>, ApiError> {
    Ok(Json(m.start_recording_for(&id, &actor).await?))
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
}
