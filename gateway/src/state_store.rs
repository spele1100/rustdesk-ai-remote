//! Cross-restart session metadata persistence (never stores passwords or keys).
//!
//! Saves active session metadata keyed by `ws_port` so that when a restarted gateway runs
//! `adopt_running_clients()`, it restores `device`, `owner_agent`, `auto_reconnect`,
//! `max_reconnect_attempts`, and `created_ms` for every adopted client.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Non-secret metadata persisted for one running session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedSession {
    pub ws_port: u16,
    pub target_id: String,
    pub server: String,
    pub device: Option<String>,
    pub owner_agent: Option<String>,
    pub created_ms: u64,
    pub auto_reconnect: bool,
    pub max_reconnect_attempts: u32,
}

pub struct SessionStateStore {
    path: Option<PathBuf>,
    entries: Mutex<HashMap<u16, PersistedSession>>,
}

impl SessionStateStore {
    /// Load any previously persisted session metadata from `path`.
    /// When `path` is `None`, operates as a no-op in-memory store.
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut map = HashMap::new();
        if let Some(p) = path.as_ref() {
            if let Ok(text) = fs::read_to_string(p) {
                if let Ok(list) = serde_json::from_str::<Vec<PersistedSession>>(&text) {
                    for item in list {
                        map.insert(item.ws_port, item);
                    }
                } else {
                    // Line-tolerant JSONL recovery fallback.
                    for line in text.lines() {
                        if let Ok(item) = serde_json::from_str::<PersistedSession>(line.trim()) {
                            map.insert(item.ws_port, item);
                        }
                    }
                }
            }
        }
        Self {
            path,
            entries: Mutex::new(map),
        }
    }

    pub fn upsert(&self, entry: PersistedSession) {
        let mut guard = self.entries.lock().unwrap();
        guard.insert(entry.ws_port, entry);
        self.flush(&guard);
    }

    pub fn remove_port(&self, ws_port: u16) {
        let mut guard = self.entries.lock().unwrap();
        if guard.remove(&ws_port).is_some() {
            self.flush(&guard);
        }
    }

    pub fn get_port(&self, ws_port: u16) -> Option<PersistedSession> {
        self.entries.lock().unwrap().get(&ws_port).cloned()
    }

    /// Prune stale entries for ports that were not re-adopted at startup.
    pub fn retain_ports(&self, active_ports: &[u16]) {
        let mut guard = self.entries.lock().unwrap();
        let before = guard.len();
        guard.retain(|p, _| active_ports.contains(p));
        if guard.len() != before {
            self.flush(&guard);
        }
    }

    fn flush(&self, map: &HashMap<u16, PersistedSession>) {
        use std::io::Write;
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                let _ = fs::create_dir_all(parent);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            }
        }
        let items: Vec<&PersistedSession> = map.values().collect();
        if let Ok(text) = serde_json::to_string_pretty(&items) {
            let tmp = tmp_path(path);
            let data = format!("{text}\n");
            let write_ok = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&tmp)
                        .and_then(|mut f| {
                            f.write_all(data.as_bytes())?;
                            f.sync_all()
                        })
                        .is_ok()
                }
                #[cfg(not(unix))]
                {
                    fs::write(&tmp, data).is_ok()
                }
            };
            if write_ok {
                let _ = fs::rename(&tmp, path);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    use rand::RngCore;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("sessions.json");
    path.with_file_name(format!(".{name}.tmp.{:016x}", rand::rngs::OsRng.next_u64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_persists_without_secrets() {
        let path = std::env::temp_dir().join(format!("rd-mcp-state-test-{}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        let store = SessionStateStore::load(Some(path.clone()));
        store.upsert(PersistedSession {
            ws_port: 18085,
            target_id: "123456789".into(),
            server: "hbbs.example.com:21116".into(),
            device: Some("win-qa-1".into()),
            owner_agent: Some("qa-bot".into()),
            created_ms: 1_700_000_000_000,
            auto_reconnect: true,
            max_reconnect_attempts: 5,
        });
        let reloaded = SessionStateStore::load(Some(path.clone()));
        let got = reloaded.get_port(18085).unwrap();
        assert_eq!(got.device.as_deref(), Some("win-qa-1"));
        assert_eq!(got.owner_agent.as_deref(), Some("qa-bot"));
        assert!(got.auto_reconnect);
        reloaded.remove_port(18085);
        assert!(SessionStateStore::load(Some(path.clone())).get_port(18085).is_none());
        let _ = fs::remove_file(&path);
    }
}
