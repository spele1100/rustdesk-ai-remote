//! Privacy-safe, content-free rotating step trace (`steps.jsonl`).
//!
//! Records action kind, coordinates, duration, settle outcome, and loop verdict with `0600` file
//! permissions and automatic rotation at `max_bytes` (default 2 MiB -> `steps.1.jsonl`).
//! Never records typed text (length only), passwords, tokens, clipboard content, or screenshots.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;

/// Default rotation threshold: 2 MiB.
pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// How a post-action settle/wait completed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleOutcome {
    /// No settle wait was requested.
    #[default]
    None,
    /// Visual content changed and then stabilized.
    Changed,
    /// Visual content remained still across the settle window.
    Stillness,
    /// Settle deadline elapsed before stabilization.
    Timeout,
}

/// One content-free step record written to `steps.jsonl` and mirrored in per-session action history.
#[derive(Clone, Debug, Serialize)]
pub struct StepTraceEntry {
    pub ts_ms: u64,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coords: Option<(i64, i64)>,
    /// Character count for `type` commands — raw typed text is NEVER logged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_len: Option<usize>,
    /// Key name for `key` / `hotkey` / `keydown` / `keyup` / `keypress`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub duration_ms: u64,
    pub settle: SettleOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_ms: Option<u64>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loop_verdict: Option<&'static str>,
}

/// Compact per-session action history entry exposed in `session_status`.
#[derive(Clone, Debug, Serialize)]
pub struct ActionHistoryEntry {
    pub ts_ms: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coords: Option<(i64, i64)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_len: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub duration_ms: u64,
    pub settle: SettleOutcome,
    pub ok: bool,
}

impl From<&StepTraceEntry> for ActionHistoryEntry {
    fn from(e: &StepTraceEntry) -> Self {
        Self {
            ts_ms: e.ts_ms,
            kind: e.kind.clone(),
            coords: e.coords,
            text_len: e.text_len,
            key: e.key.clone(),
            duration_ms: e.duration_ms,
            settle: e.settle,
            ok: e.ok,
        }
    }
}

/// Thread-safe rotating JSONL writer for content-free step traces.
pub struct StepTracer {
    path: PathBuf,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl StepTracer {
    pub fn new(path: PathBuf) -> Self {
        Self::with_max_bytes(path, DEFAULT_MAX_BYTES)
    }

    pub fn with_max_bytes(path: PathBuf, max_bytes: u64) -> Self {
        Self {
            path,
            max_bytes: max_bytes.max(1024),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn backup_path(&self) -> PathBuf {
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("steps");
        let ext = self
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("jsonl");
        self.path.with_file_name(format!("{stem}.1.{ext}"))
    }

    /// Append one content-free entry, rotating to `*.1.jsonl` when `max_bytes` is reached.
    pub fn record(&self, entry: &StepTraceEntry) {
        let Ok(_guard) = self.lock.lock() else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() >= self.max_bytes {
                let backup = self.backup_path();
                let _ = fs::rename(&self.path, &backup);
            }
        }
        let Ok(line) = serde_json::to_string(entry) else {
            return;
        };
        match open_private_append(&self.path) {
            Ok(mut f) => {
                if let Err(e) = writeln!(f, "{line}") {
                    tracing::warn!(error = %e, path = %self.path.display(), "step trace write failed");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, path = %self.path.display(), "step trace open failed");
            }
        }
    }
}

fn open_private_append(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
        opts.custom_flags(0x0100);
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        opts.custom_flags(0o100000);
        #[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
        opts.custom_flags(0o400000);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_tracer_writes_0600_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("steps.jsonl");
        let tracer = StepTracer::with_max_bytes(path.clone(), 1024);

        for i in 0..20 {
            tracer.record(&StepTraceEntry {
                ts_ms: 1_700_000_000_000 + i,
                session_id: "s1".into(),
                agent: Some("bot".into()),
                kind: "type".into(),
                coords: None,
                text_len: Some(42),
                key: None,
                duration_ms: 15,
                settle: SettleOutcome::Changed,
                settled_ms: Some(120),
                ok: true,
                loop_verdict: None,
            });
        }

        assert!(path.exists());
        assert!(tracer.backup_path().exists(), "expected rotation to steps.1.jsonl");
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"text_len\":42"));
        assert!(content.contains("\"settle\":\"changed\""));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
