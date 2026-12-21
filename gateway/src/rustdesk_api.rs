//! Optional RustDesk Server Pro / `rustdesk-api` authentication & address book integration.
//!
//! When `--rustdesk-api-url` (or `rustdesk_api_url` in `rd-mcp.toml`) is configured:
//! - Incoming `Authorization: Bearer <rustdesk_access_token>` headers that do not match static
//!   `RDAI_TOKEN` / `[[agents]]` are validated against `<api_url>/api/currentUser` (cached 60 s).
//! - Address book devices are fetched from `<api_url>/api/ab` and merged into `list_devices` and
//!   `connect` by device name/alias, forwarding the user's `access_token` to `headless-client`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::policy::sha256_bytes;

const CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct RustDeskApiUser {
    pub username: String,
    pub is_admin: bool,
}

#[derive(Clone, Debug)]
pub struct AddressBookPeer {
    pub name: String,
    pub target_id: String,
    pub hostname: String,
    pub platform: String,
    pub tags: Vec<String>,
}

struct CacheEntry {
    user: Option<RustDeskApiUser>,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct RustDeskApiClient {
    base_url: String,
    http: reqwest::Client,
    cache: std::sync::Arc<Mutex<HashMap<[u8; 32], CacheEntry>>>,
}

impl RustDeskApiClient {
    pub fn new(base_url: &str) -> Result<Self, String> {
        let trimmed = base_url.trim().trim_end_matches('/').to_string();
        if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
            return Err("rustdesk_api_url must start with http:// or https://".into());
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("cannot initialize HTTP client: {e}"))?;
        Ok(Self {
            base_url: trimmed,
            http,
            cache: std::sync::Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Validate a RustDesk Pro / `rustdesk-api` bearer token via `/api/currentUser`.
    pub async fn authenticate(&self, access_token: &str) -> Option<RustDeskApiUser> {
        let key = sha256_bytes(access_token.as_bytes());
        let now = Instant::now();
        if let Ok(cache) = self.cache.lock() {
            if let Some(entry) = cache.get(&key) {
                if entry.expires_at > now {
                    return entry.user.clone();
                }
            }
        }

        let url = format!("{}/api/currentUser", self.base_url);
        let res = self
            .http
            .post(&url)
            .bearer_auth(access_token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .ok();

        let user = match res {
            Some(resp) if resp.status().is_success() => {
                let body: Value = resp.json().await.ok()?;
                let name = body
                    .get("name")
                    .or_else(|| body.get("username"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)?;
                let is_admin = body.get("is_admin").and_then(Value::as_bool).unwrap_or(false);
                Some(RustDeskApiUser { username: name, is_admin })
            }
            _ => None,
        };

        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(
                key,
                CacheEntry {
                    user: user.clone(),
                    expires_at: Instant::now() + CACHE_TTL,
                },
            );
        }
        user
    }

    /// Fetch the caller's address book peers from `/api/ab`.
    pub async fn list_address_book(&self, access_token: &str) -> Result<Vec<AddressBookPeer>, String> {
        let url = format!("{}/api/ab", self.base_url);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|e| format!("rustdesk-api /api/ab failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("rustdesk-api /api/ab returned HTTP {}", resp.status()));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("rustdesk-api /api/ab invalid JSON: {e}"))?;
        // RustDesk Pro returns `{"data": "{\"peers\":[...]}"}` (stringified JSON) or `{"peers":[...]}`.
        let parsed = match body.get("data").and_then(Value::as_str) {
            Some(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| body.clone()),
            None => body,
        };
        let peers = parsed
            .get("peers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for p in peers {
            let target_id = p.get("id").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if target_id.is_empty() {
                continue;
            }
            let alias = p.get("alias").and_then(Value::as_str).unwrap_or("").trim();
            let hostname = p.get("hostname").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let name = if !alias.is_empty() {
                alias.to_string()
            } else if !hostname.is_empty() {
                hostname.clone()
            } else {
                target_id.clone()
            };
            let platform = p.get("platform").and_then(Value::as_str).unwrap_or("").to_string();
            let tags = p
                .get("tags")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            out.push(AddressBookPeer {
                name,
                target_id,
                hostname,
                platform,
                tags,
            });
        }
        Ok(out)
    }
}
