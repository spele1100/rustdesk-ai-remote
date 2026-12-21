//! Per-agent device permissions (ACL) and token authentication.
//!
//! When no `[[agents]]` are configured, the gateway works with the single master `RDAI_TOKEN`
//! (or unrestricted stdio `--mcp`) exactly as upstream. When `[[agents]]` are configured in
//! `rd-mcp.toml`, each agent gets its own bearer token (from `token_env` or `token_sha256`),
//! device allowlist globs, capability flags, session ownership isolation, and concurrency cap.
//! Stdio `--mcp` can also bind to a named agent via `--agent <name>`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::devices::Device;
use crate::error::ApiError;

/// One `[[agents]]` entry in the TOML config file.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    /// Unique name of the agent (e.g. "qa-bot", "grokbot").
    pub name: String,
    /// Name of an environment variable holding this agent's bearer token.
    /// Never put raw tokens in the TOML file.
    #[serde(default)]
    pub token_env: Option<String>,
    /// Hex-encoded SHA-256 digest of this agent's bearer token (64 hex chars).
    #[serde(default)]
    pub token_sha256: Option<String>,
    /// Allowed device names (supports `*` and `?` globs). Empty = no store devices allowed.
    #[serde(default)]
    pub devices: Vec<String>,
    /// Whether this agent may connect to arbitrary `target_id`s outside the device store.
    #[serde(default)]
    pub allow_ad_hoc: bool,
    /// Whether this agent may send input commands (false = read-only observer).
    #[serde(default = "default_true")]
    pub allow_input: bool,
    /// Whether this agent may read/write the remote clipboard.
    #[serde(default = "default_true")]
    pub allow_clipboard: bool,
    /// Whether this agent may list/download/upload/delete remote files.
    #[serde(default)]
    pub allow_file_transfer: bool,
    /// Whether this agent may use native remote terminal/PTY (`ConnType::TERMINAL`).
    #[serde(default)]
    pub allow_terminal: bool,
    /// Whether this agent may invoke system/power actions (`lock_screen`, `ctrl_alt_del`, `restart`, `wol`).
    #[serde(default)]
    pub allow_system_actions: bool,
    /// Whether `kill_all` closes sessions owned by other agents (false = own sessions only).
    #[serde(default)]
    pub allow_kill_all: bool,
    /// Maximum concurrent non-disconnected sessions owned by this agent.
    #[serde(default)]
    pub max_sessions: Option<usize>,
    /// Maximum input commands per 60-second sliding window (rate limit).
    #[serde(default)]
    pub max_inputs_per_minute: Option<u32>,
    /// Hotkey combinations blocked for this agent, e.g. `["ctrl+alt+delete", "alt+f4"]`.
    #[serde(default)]
    pub blocked_hotkeys: Vec<String>,
    /// Optional HTTP webhook URL polled before executing sensitive actions (terminal, system_action, file_transfer).
    #[serde(default)]
    pub approval_webhook: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Active policy for one non-admin agent.
#[derive(Clone, Debug)]
pub struct AgentPolicy {
    pub name: String,
    pub devices: Vec<String>,
    pub allow_ad_hoc: bool,
    pub allow_input: bool,
    pub allow_clipboard: bool,
    pub allow_file_transfer: bool,
    pub allow_terminal: bool,
    pub allow_system_actions: bool,
    pub allow_kill_all: bool,
    pub max_sessions: Option<usize>,
    pub max_inputs_per_minute: Option<u32>,
    pub blocked_hotkeys: Vec<String>,
    pub approval_webhook: Option<String>,
}

impl AgentPolicy {
    pub fn matches_device(&self, device_name: &str) -> bool {
        self.devices.iter().any(|pat| glob_match(pat, device_name))
    }
}

/// Resolved caller identity attached to every HTTP / Streamable-HTTP MCP / stdio MCP call.
#[derive(Clone)]
pub enum AgentIdentity {
    /// Master token or unrestricted stdio mode: full access.
    Admin,
    /// Restricted agent bound to an [`AgentPolicy`].
    Agent(Arc<AgentPolicy>),
    /// Authenticated via RustDesk Server Pro / `rustdesk-api` `/api/currentUser`.
    RustDeskUser {
        username: String,
        access_token: Arc<Zeroizing<String>>,
        is_admin: bool,
    },
}

impl std::fmt::Debug for AgentIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Admin => write!(f, "Admin"),
            Self::Agent(p) => write!(f, "Agent({})", p.name),
            Self::RustDeskUser { username, is_admin, .. } => {
                write!(f, "RustDeskUser({username}, admin={is_admin})")
            }
        }
    }
}

impl AgentIdentity {
    pub fn agent_name(&self) -> Option<&str> {
        match self {
            AgentIdentity::Admin => None,
            AgentIdentity::Agent(p) => Some(&p.name),
            AgentIdentity::RustDeskUser { username, .. } => Some(username.as_str()),
        }
    }

    pub fn rustdesk_access_token(&self) -> Option<&str> {
        match self {
            AgentIdentity::RustDeskUser { access_token, .. } => Some(access_token.as_str()),
            _ => None,
        }
    }

    pub fn is_admin(&self) -> bool {
        match self {
            AgentIdentity::Admin => true,
            AgentIdentity::RustDeskUser { is_admin, .. } => *is_admin,
            AgentIdentity::Agent(_) => false,
        }
    }

    pub fn can_access_device(&self, device_name: &str) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { is_admin: true, .. } => Ok(()),
            AgentIdentity::RustDeskUser { username, .. } => Err(ApiError::forbidden(format!(
                "non-admin RustDesk user '{username}' is not permitted to access local gateway device '{device_name}'"
            ))),
            AgentIdentity::Agent(p) if p.matches_device(device_name) => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' is not permitted to access device '{device_name}'",
                p.name
            ))),
        }
    }

    pub fn can_ad_hoc(&self) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { .. } => Ok(()),
            AgentIdentity::Agent(p) if p.allow_ad_hoc => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' is not permitted to open ad-hoc target_id sessions (use a permitted device name)",
                p.name
            ))),
        }
    }

    pub fn can_input(&self) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { .. } => Ok(()),
            AgentIdentity::Agent(p) if p.allow_input => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' is read-only (input commands are not permitted)",
                p.name
            ))),
        }
    }

    pub fn can_clipboard(&self) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { .. } => Ok(()),
            AgentIdentity::Agent(p) if p.allow_clipboard => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' is not permitted to access clipboard",
                p.name
            ))),
        }
    }

    pub fn can_file_transfer(&self) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { is_admin: true, .. } => Ok(()),
            AgentIdentity::RustDeskUser { username, .. } => Err(ApiError::forbidden(format!(
                "non-admin RustDesk user '{username}' is not permitted to transfer files"
            ))),
            AgentIdentity::Agent(p) if p.allow_file_transfer => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' is not permitted to transfer files",
                p.name
            ))),
        }
    }

    pub fn can_terminal(&self) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { is_admin: true, .. } => Ok(()),
            AgentIdentity::RustDeskUser { username, .. } => Err(ApiError::forbidden(format!(
                "non-admin RustDesk user '{username}' is not permitted to use remote terminal"
            ))),
            AgentIdentity::Agent(p) if p.allow_terminal => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' is not permitted to use remote terminal",
                p.name
            ))),
        }
    }

    pub fn can_system_actions(&self) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { is_admin: true, .. } => Ok(()),
            AgentIdentity::RustDeskUser { username, .. } => Err(ApiError::forbidden(format!(
                "non-admin RustDesk user '{username}' is not permitted to invoke system actions"
            ))),
            AgentIdentity::Agent(p) if p.allow_system_actions => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' is not permitted to invoke system actions",
                p.name
            ))),
        }
    }

    pub fn check_input_guardrails(&self, command: &Value) -> Result<(), ApiError> {
        self.check_input_guardrails_with_held(command, &[])
    }

    pub fn check_input_guardrails_with_held(
        &self,
        command: &Value,
        held_modifiers: &[String],
    ) -> Result<(), ApiError> {
        self.can_input()?;
        let AgentIdentity::Agent(p) = self else {
            return Ok(());
        };
        if p.blocked_hotkeys.is_empty() {
            return Ok(());
        }
        if let Some(mut combo_parts) = extract_hotkey_parts(command) {
            for m in held_modifiers {
                let norm = normalize_key_token(m);
                if !norm.is_empty() && !combo_parts.contains(&norm) {
                    combo_parts.push(norm);
                }
            }
            combo_parts.sort();
            combo_parts.dedup();
            for blocked in &p.blocked_hotkeys {
                let blocked_parts = normalize_combo_parts(blocked);
                if !blocked_parts.is_empty() && blocked_parts.iter().all(|b| combo_parts.contains(b)) {
                    return Err(ApiError::forbidden(format!(
                        "hotkey '{blocked}' is blocked by agent '{}' policy",
                        p.name
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn max_inputs_per_minute(&self) -> Option<u32> {
        match self {
            AgentIdentity::Agent(p) => p.max_inputs_per_minute,
            _ => None,
        }
    }

    pub fn approval_webhook<'a>(&'a self, global_webhook: Option<&'a str>) -> Option<&'a str> {
        match self {
            AgentIdentity::Agent(p) => p.approval_webhook.as_deref().or(global_webhook),
            AgentIdentity::RustDeskUser { .. } => global_webhook,
            AgentIdentity::Admin => None,
        }
    }

    pub fn can_access_session(&self, owner: Option<&str>) -> Result<(), ApiError> {
        match self {
            AgentIdentity::Admin => Ok(()),
            AgentIdentity::RustDeskUser { is_admin: true, .. } => Ok(()),
            AgentIdentity::RustDeskUser { username, .. } if owner == Some(username.as_str()) => Ok(()),
            AgentIdentity::RustDeskUser { username, .. } => Err(ApiError::forbidden(format!(
                "user '{username}' does not own this session"
            ))),
            AgentIdentity::Agent(p) if owner == Some(p.name.as_str()) => Ok(()),
            AgentIdentity::Agent(p) => Err(ApiError::forbidden(format!(
                "agent '{}' does not own this session",
                p.name
            ))),
        }
    }

    pub fn can_kill_all_global(&self) -> bool {
        match self {
            AgentIdentity::Admin => true,
            AgentIdentity::RustDeskUser { is_admin, .. } => *is_admin,
            AgentIdentity::Agent(p) => p.allow_kill_all,
        }
    }

    pub fn check_session_limit(&self, active_owned: usize) -> Result<(), ApiError> {
        if let AgentIdentity::Agent(p) = self {
            if let Some(limit) = p.max_sessions {
                if active_owned >= limit {
                    return Err(ApiError::too_many_requests(format!(
                        "agent '{}' reached max_sessions limit ({limit})",
                        p.name
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn filter_devices<'a>(&self, devices: &'a [Device]) -> Vec<&'a Device> {
        match self {
            AgentIdentity::Admin | AgentIdentity::RustDeskUser { is_admin: true, .. } => devices.iter().collect(),
            AgentIdentity::RustDeskUser { is_admin: false, .. } => Vec::new(),
            AgentIdentity::Agent(p) => devices.iter().filter(|d| p.matches_device(&d.name)).collect(),
        }
    }
}

/// Sliding 60-second per-agent input rate limiter.
#[derive(Default)]
pub struct InputRateLimiter {
    windows: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl InputRateLimiter {
    pub fn check(&self, actor: &AgentIdentity, now: Instant) -> Result<(), ApiError> {
        let Some(limit) = actor.max_inputs_per_minute() else {
            return Ok(());
        };
        let key = actor.agent_name().unwrap_or("admin");
        let cutoff = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
        let mut map = self.windows.lock().unwrap();
        let q = map.entry(key.to_string()).or_default();
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        if q.len() >= limit as usize {
            return Err(ApiError::too_many_requests(format!(
                "agent '{key}' exceeded max_inputs_per_minute ({limit})"
            )));
        }
        q.push_back(now);
        Ok(())
    }
}

/// Maximum response bytes accepted from an approval webhook (64 KiB).
const APPROVAL_WEBHOOK_MAX_BYTES: usize = 64 * 1024;

/// Validate that a bearer token contains only printable ASCII (`33..=126`, no CR/LF/whitespace).
pub fn valid_bearer_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| (33..=126).contains(&b))
}

/// Validate an outbound webhook URL (strict `http://` or `https://`, no control chars/whitespace/backslashes/userinfo).
pub fn validate_webhook_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| "approval_webhook must start with http:// or https://".to_string())?;
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'\\') {
        return Err("approval_webhook must not contain whitespace, control characters, or backslashes".into());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("approval_webhook must have a valid host without embedded credentials".into());
    }
    let host = if let Some(h) = authority.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err("approval_webhook host must not be empty".into());
    }
    Ok(())
}

/// Read an HTTP response body up to `max_bytes`, failing if exceeded.
pub(crate) async fn read_capped_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!("response size {len} exceeds cap of {max_bytes} bytes"));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("response read error: {e}"))? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response body exceeds cap of {max_bytes} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Call an approval webhook before allowing a sensitive action (`{"approved": true}` required).
/// Redirects and environment proxies are disabled and the response body is capped at 64 KiB.
pub async fn check_approval_webhook(
    webhook_url: &str,
    actor: &AgentIdentity,
    action: &str,
    detail: Value,
) -> Result<(), ApiError> {
    validate_webhook_url(webhook_url)
        .map_err(|e| ApiError::forbidden(format!("invalid approval webhook URL: {e}")))?;
    static WEBHOOK_CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> = std::sync::OnceLock::new();
    let client = WEBHOOK_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| ApiError::internal(format!("approval client error: {e}")))?;
    let payload = json!({
        "agent": actor.agent_name().unwrap_or("admin"),
        "action": action,
        "detail": detail,
    });
    let resp = client
        .post(webhook_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| ApiError::forbidden(format!("approval webhook unreachable: {e}")))?;
    if !resp.status().is_success() {
        return Err(ApiError::forbidden(format!(
            "action '{action}' denied by approval webhook (HTTP {})",
            resp.status()
        )));
    }
    let bytes = read_capped_bytes(resp, APPROVAL_WEBHOOK_MAX_BYTES)
        .await
        .map_err(|e| ApiError::forbidden(format!("approval webhook response rejected: {e}")))?;
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::forbidden("approval webhook returned invalid JSON"))?;
    if body.get("approved").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        let reason = body
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("not approved");
        Err(ApiError::forbidden(format!("action '{action}' denied: {reason}")))
    }
}

pub(crate) fn normalize_key_token(s: &str) -> String {
    match s.trim().to_ascii_lowercase().as_str() {
        "control" | "lctrl" | "lcontrol" | "rctrl" | "rcontrol" => "ctrl".into(),
        "menu" | "lalt" | "ralt" | "opt" | "option" | "loption" | "roption" => "alt".into(),
        "lshift" | "rshift" => "shift".into(),
        "super" | "cmd" | "command" | "win" | "lwin" | "lmeta" | "lcommand" | "rwin" | "rmeta" | "rcommand" => "meta".into(),
        "del" => "delete".into(),
        "esc" => "escape".into(),
        "return" => "enter".into(),
        other => other.to_string(),
    }
}

fn normalize_combo_parts(combo: &str) -> Vec<String> {
    let mut parts: Vec<String> = combo
        .split('+')
        .map(normalize_key_token)
        .filter(|s| !s.is_empty())
        .collect();
    parts.sort();
    parts.dedup();
    parts
}

fn extract_hotkey_parts(command: &Value) -> Option<Vec<String>> {
    let obj = command.as_object()?;
    let kind = obj.get("type")?.as_str()?;
    match kind {
        "hotkey" | "key" | "keydown" | "keypress" => {
            let key = obj.get("key")?.as_str()?;
            let mut parts: Vec<String> = obj
                .get("modifiers")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(normalize_key_token).collect())
                .unwrap_or_default();
            for (flag, tok) in [("ctrl", "ctrl"), ("alt", "alt"), ("shift", "shift"), ("meta", "meta")] {
                if obj.get(flag).and_then(Value::as_bool) == Some(true) {
                    parts.push(tok.to_string());
                }
            }
            parts.push(normalize_key_token(key));
            parts.sort();
            parts.dedup();
            Some(parts)
        }
        _ => None,
    }
}

#[derive(Clone)]
struct ResolvedAgent {
    policy: Arc<AgentPolicy>,
    /// Pre-hashed SHA-256 of the expected bearer token (never stores plaintext in logs or Debug).
    token_hash: Option<[u8; 32]>,
}

/// Registry of master token + configured per-agent policies.
#[derive(Clone, Default)]
pub struct PolicyRegistry {
    master_token_hash: Option<[u8; 32]>,
    agents: Vec<ResolvedAgent>,
}

impl PolicyRegistry {
    pub fn build(master_token: &str, configs: &[AgentConfig]) -> Result<Self, String> {
        let master_token_hash = (!master_token.trim().is_empty()).then(|| sha256_bytes(master_token.trim().as_bytes()));
        let mut seen = std::collections::HashSet::new();
        let mut agents = Vec::with_capacity(configs.len());
        for c in configs {
            let name = c.name.trim();
            if name.is_empty() {
                return Err("[[agents]] entry has an empty name".into());
            }
            if !seen.insert(name.to_string()) {
                return Err(format!("duplicate [[agents]] name '{name}'"));
            }
            if c.token_env.is_some() && c.token_sha256.is_some() {
                return Err(format!("agent '{name}': set either token_env or token_sha256, not both"));
            }
            let token_hash = if let Some(env_name) = c.token_env.as_deref() {
                let env_name = env_name.trim();
                if env_name.is_empty() {
                    return Err(format!("agent '{name}': token_env must not be empty"));
                }
                match std::env::var(env_name) {
                    Ok(val) if !val.trim().is_empty() => Some(sha256_bytes(val.trim().as_bytes())),
                    _ => None, // env var unset: agent cannot auth over HTTP, but still usable via `--mcp --agent`
                }
            } else if let Some(hex_str) = c.token_sha256.as_deref() {
                Some(parse_sha256_hex(hex_str.trim()).map_err(|e| format!("agent '{name}': token_sha256: {e}"))?)
            } else {
                None
            };
            if let Some(url) = c.approval_webhook.as_deref() {
                validate_webhook_url(url).map_err(|e| format!("agent '{name}': {e}"))?;
            }
            agents.push(ResolvedAgent {
                policy: Arc::new(AgentPolicy {
                    name: name.to_string(),
                    devices: c.devices.clone(),
                    allow_ad_hoc: c.allow_ad_hoc,
                    allow_input: c.allow_input,
                    allow_clipboard: c.allow_clipboard,
                    allow_file_transfer: c.allow_file_transfer,
                    allow_terminal: c.allow_terminal,
                    allow_system_actions: c.allow_system_actions,
                    allow_kill_all: c.allow_kill_all,
                    max_sessions: c.max_sessions,
                    max_inputs_per_minute: c.max_inputs_per_minute,
                    blocked_hotkeys: c.blocked_hotkeys.clone(),
                    approval_webhook: c.approval_webhook.clone(),
                }),
                token_hash,
            });
        }
        Ok(PolicyRegistry { master_token_hash, agents })
    }

    /// True if either the master token or at least one agent has an active HTTP token.
    pub fn has_any_http_token(&self) -> bool {
        self.master_token_hash.is_some() || self.agents.iter().any(|a| a.token_hash.is_some())
    }

    pub fn agent_count(&self) -> usize {
        self.agents.len()
    }

    /// Authenticate a raw bearer token (constant-time SHA-256 comparison).
    pub fn authenticate(&self, bearer: &str) -> Option<AgentIdentity> {
        let trimmed = bearer.trim();
        if trimmed.is_empty() {
            return None;
        }
        let given = sha256_bytes(trimmed.as_bytes());
        if let Some(master) = &self.master_token_hash {
            if constant_time_eq(&given, master) {
                return Some(AgentIdentity::Admin);
            }
        }
        for agent in &self.agents {
            if let Some(expected) = &agent.token_hash {
                if constant_time_eq(&given, expected) {
                    return Some(AgentIdentity::Agent(agent.policy.clone()));
                }
            }
        }
        None
    }

    /// Look up a named agent for `--mcp --agent <name>` stdio mode.
    pub fn by_name(&self, name: &str) -> Option<AgentIdentity> {
        self.agents
            .iter()
            .find(|a| a.policy.name == name)
            .map(|a| AgentIdentity::Agent(a.policy.clone()))
    }
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn parse_sha256_hex(s: &str) -> Result<[u8; 32], String> {
    if s.len() != 64 {
        return Err(format!("expected 64 hex characters, got {}", s.len()));
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks_exact(2).enumerate() {
        let hi = hex_val(chunk[0]).ok_or_else(|| "invalid hex character".to_string())?;
        let lo = hex_val(chunk[1]).ok_or_else(|| "invalid hex character".to_string())?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Simple glob matcher supporting `*` (0+ chars) and `?` (1 char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_sha256(s: &str) -> String {
        sha256_bytes(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("*", "anything"));
        assert!(glob_match("win-qa-*", "win-qa-01"));
        assert!(!glob_match("win-qa-*", "linux-qa-01"));
        assert!(glob_match("android-?", "android-1"));
        assert!(!glob_match("android-?", "android-12"));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "exact2"));
        assert!(glob_match("a*b*c", "axxxbyyyc"));
    }

    #[test]
    fn registry_auth_and_acl_enforcement() {
        let cfg = vec![
            AgentConfig {
                name: "qa-bot".into(),
                token_env: None,
                token_sha256: Some(hex_sha256("qa-secret-token")),
                devices: vec!["win-qa-*".into(), "android-1".into()],
                allow_ad_hoc: false,
                allow_input: true,
                allow_clipboard: true,
                allow_file_transfer: false,
                allow_terminal: false,
                allow_system_actions: false,
                allow_kill_all: false,
                max_sessions: Some(2),
                max_inputs_per_minute: Some(2),
                blocked_hotkeys: vec!["ctrl+alt+delete".into(), "alt+f4".into()],
                approval_webhook: None,
            },
            AgentConfig {
                name: "observer".into(),
                token_env: None,
                token_sha256: Some(hex_sha256("obs-secret-token")),
                devices: vec!["*".into()],
                allow_ad_hoc: false,
                allow_input: false,
                allow_clipboard: false,
                allow_file_transfer: false,
                allow_terminal: false,
                allow_system_actions: false,
                allow_kill_all: false,
                max_sessions: Some(1),
                max_inputs_per_minute: None,
                blocked_hotkeys: vec![],
                approval_webhook: None,
            },
        ];
        let reg = PolicyRegistry::build("master-token", &cfg).unwrap();
        assert!(reg.authenticate("master-token").unwrap().is_admin());
        assert!(reg.authenticate("wrong").is_none());

        let qa = reg.authenticate("qa-secret-token").unwrap();
        assert_eq!(qa.agent_name(), Some("qa-bot"));
        assert!(qa.can_access_device("win-qa-01").is_ok());
        assert!(qa.can_access_device("android-1").is_ok());
        assert!(qa.can_access_device("prod-db").is_err());
        assert!(qa.can_ad_hoc().is_err());
        assert!(qa.can_input().is_ok());
        assert!(qa.can_clipboard().is_ok());
        assert!(qa.can_file_transfer().is_err());
        assert!(qa.can_access_session(Some("qa-bot")).is_ok());
        assert!(qa.can_access_session(Some("observer")).is_err());
        assert!(qa.can_access_session(None).is_err());
        assert!(qa.check_session_limit(1).is_ok());
        assert!(qa.check_session_limit(2).is_err());
        assert!(qa.can_terminal().is_err());
        assert!(qa.can_system_actions().is_err());
        assert!(qa.check_input_guardrails(&json!({"type": "hotkey", "key": "del", "modifiers": ["ctrl", "alt"]})).is_err());
        // Superset modifiers, lctrl/lalt aliases, boolean flags, and held-modifier keydown bypasses must all be blocked.
        assert!(qa.check_input_guardrails(&json!({"type": "hotkey", "key": "del", "modifiers": ["ctrl", "alt", "shift"]})).is_err());
        assert!(qa.check_input_guardrails(&json!({"type": "hotkey", "key": "del", "modifiers": ["lctrl", "lalt"]})).is_err());
        assert!(qa.check_input_guardrails(&json!({"type": "keydown", "key": "del", "ctrl": true, "alt": true})).is_err());
        assert!(qa.check_input_guardrails_with_held(
            &json!({"type": "keydown", "key": "delete"}),
            &["ctrl".to_string(), "alt".to_string()],
        ).is_err());
        // Non-admin RustDeskUser must not access local devices.db or privileged capabilities.
        let rd_user = AgentIdentity::RustDeskUser {
            username: "bob".into(),
            is_admin: false,
            access_token: Arc::new(zeroize::Zeroizing::new("tok".into())),
        };
        assert!(rd_user.can_access_device("win-qa-01").is_err());
        assert!(rd_user.can_terminal().is_err());
        assert!(rd_user.can_file_transfer().is_err());
        assert!(rd_user.can_system_actions().is_err());
        assert!(rd_user.can_input().is_ok());
        assert!(qa.check_input_guardrails(&json!({"type": "hotkey", "key": "f4", "modifiers": ["alt"]})).is_err());
        assert!(qa.check_input_guardrails(&json!({"type": "hotkey", "key": "c", "modifiers": ["ctrl"]})).is_ok());
        assert!(valid_bearer_token("abc-123_XYZ.token"));
        assert!(!valid_bearer_token("bad\r\ntoken"));
        assert!(!valid_bearer_token("bad token"));
        assert!(validate_webhook_url("https://hooks.example.com/approve").is_ok());
        assert!(validate_webhook_url("ftp://hooks.example.com/approve").is_err());
        assert!(validate_webhook_url("https://user:pass@hooks.example.com/approve").is_err());
        let rl = InputRateLimiter::default();
        let now = Instant::now();
        assert!(rl.check(&qa, now).is_ok());
        assert!(rl.check(&qa, now).is_ok());
        assert!(rl.check(&qa, now).is_err());

        let obs = reg.by_name("observer").unwrap();
        assert!(obs.can_access_device("prod-db").is_ok());
        assert!(obs.can_input().is_err());
        assert!(obs.can_clipboard().is_err());
    }

    #[test]
    fn duplicate_and_invalid_agent_configs_rejected() {
        let base = |name: &str, sha: Option<&str>| AgentConfig {
            name: name.into(), token_env: None, token_sha256: sha.map(str::to_string), devices: vec![],
            allow_ad_hoc: false, allow_input: true, allow_clipboard: true,
            allow_file_transfer: false, allow_terminal: false, allow_system_actions: false,
            allow_kill_all: false, max_sessions: None, max_inputs_per_minute: None,
            blocked_hotkeys: vec![], approval_webhook: None,
        };
        assert!(PolicyRegistry::build("m", &[base("a", None), base("a", None)]).is_err());
        assert!(PolicyRegistry::build("m", &[base("a", Some("short"))]).is_err());
    }
}
