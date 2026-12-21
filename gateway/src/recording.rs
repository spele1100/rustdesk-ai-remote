//! Session recording for QA evidence.
//!
//! Captures a per-session audit bundle inside `<recordings_dir>/<session>-<timestamp>/`:
//! - `manifest.json`: session metadata, counts, and artifact paths (never secrets)
//! - `events.jsonl`: newline-delimited JSON timeline of state changes, inputs, screenshots,
//!   clipboard ops, and file transfers (typed text and clipboard payloads are redacted to lengths)
//! - `frames/0001.<ext>`: captured screenshots
//! - `report.html`: self-contained static HTML timeline viewer generated on stop/close
//! - `session.mp4`: optional H.264 video assembled via `ffmpeg` when requested and `ffmpeg` exists

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::timeutil;

/// Metadata snapshot written into `manifest.json` and `report.html`.
#[derive(Clone, Debug)]
pub struct RecordingMeta {
    pub session_id: String,
    pub target_id: String,
    pub device: Option<String>,
    pub server: String,
    pub agent: Option<String>,
}

/// Active or completed QA recording for one session.
pub struct SessionRecorder {
    meta: RecordingMeta,
    dir: PathBuf,
    frames_dir: PathBuf,
    started_ms: u64,
    ended_ms: Option<u64>,
    stop_reason: Option<String>,
    frame_count: u32,
    event_count: u64,
    export_video: bool,
    video_path: Option<PathBuf>,
    report_path: Option<PathBuf>,
    events_log: Vec<Value>,
}

impl SessionRecorder {
    /// Start a new recording under `base_dir`.
    pub fn start(base_dir: &Path, meta: RecordingMeta, export_video: bool) -> Result<Self, String> {
        let started_ms = timeutil::now_ms();
        let stamp = timeutil::rfc3339_ms(started_ms).replace([':', '.'], "-");
        let dir = base_dir.join(format!("{}-{stamp}", meta.session_id));
        let frames_dir = dir.join("frames");
        fs::create_dir_all(&frames_dir)
            .map_err(|e| format!("cannot create recording directory {}: {e}", dir.display()))?;
        set_private_dir_perms(&dir);
        set_private_dir_perms(&frames_dir);

        let mut rec = SessionRecorder {
            meta,
            dir,
            frames_dir,
            started_ms,
            ended_ms: None,
            stop_reason: None,
            frame_count: 0,
            event_count: 0,
            export_video,
            video_path: None,
            report_path: None,
            events_log: Vec::new(),
        };
        rec.append_event("recording_started", json!({}));
        rec.write_manifest();
        Ok(rec)
    }

    pub fn is_active(&self) -> bool {
        self.ended_ms.is_none()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn record_state_change(&mut self, from: &str, to: &str, reason: Option<&str>) {
        if !self.is_active() {
            return;
        }
        self.append_event("state_change", json!({ "from": from, "to": to, "reason": reason }));
    }

    pub fn record_reconnect(&mut self, attempt: u32, outcome: &str, detail: Option<&str>) {
        if !self.is_active() {
            return;
        }
        self.append_event("reconnect", json!({ "attempt": attempt, "outcome": outcome, "detail": detail }));
    }

    /// Record an input command with secrets redacted (`type.text` becomes `text_len`).
    pub fn record_input(&mut self, action: &str, command: &Value) {
        if !self.is_active() {
            return;
        }
        let mut safe = json!({ "action": action });
        if let Some(obj) = command.as_object() {
            for k in ["x", "y", "x1", "y1", "x2", "y2", "dx", "dy", "button", "key", "modifiers", "duration_ms", "alt", "ctrl", "shift", "command"] {
                if let Some(v) = obj.get(k) {
                    safe[k] = v.clone();
                }
            }
            if action == "nav" {
                if let Some(a) = obj.get("action") {
                    safe["nav_action"] = a.clone();
                }
            }
            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                safe["text_len"] = json!(text.len());
            }
        }
        self.append_event("input", safe);
    }

    /// Save a captured screenshot frame and log its metadata.
    pub fn record_screenshot(&mut self, reply: &Value) {
        if !self.is_active() {
            return;
        }
        let Some(data_b64) = reply.get("data").and_then(Value::as_str) else {
            return;
        };
        let Ok(bytes) = STANDARD.decode(data_b64) else {
            return;
        };
        let format = reply.get("format").and_then(Value::as_str).unwrap_or("jpeg");
        let ext = match format {
            "png" => "png",
            "webp" => "webp",
            _ => "jpg",
        };
        self.frame_count += 1;
        let rel = format!("frames/{:04}.{ext}", self.frame_count);
        let path = self.dir.join(&rel);
        if let Err(e) = write_private_file(&path, &bytes) {
            tracing::warn!(path = %path.display(), error = %e, "recording: failed to save frame");
            return;
        }
        self.append_event(
            "screenshot",
            json!({
                "frame": rel,
                "format": format,
                "width": reply.get("width"),
                "height": reply.get("height"),
                "age_ms": reply.get("age_ms"),
                "bytes": bytes.len(),
            }),
        );
    }

    /// Record a clipboard operation (payload redacted to byte length).
    pub fn record_clipboard(&mut self, op: &str, byte_len: usize) {
        if !self.is_active() {
            return;
        }
        self.append_event("clipboard", json!({ "op": op, "bytes": byte_len }));
    }

    /// Record a file transfer operation.
    pub fn record_file_transfer(&mut self, op: &str, remote_path: &str, bytes: Option<usize>) {
        if !self.is_active() {
            return;
        }
        self.append_event("file_transfer", json!({ "op": op, "remote_path": remote_path, "bytes": bytes }));
    }

    /// Finalize recording: write HTML QA timeline report, optional MP4, and final manifest.
    pub fn stop(&mut self, reason: &str) {
        if let Some((dir, frames_dir)) = self.stop_metadata(reason) {
            if let Some(mp4) = export_video_blocking(&dir, &frames_dir) {
                self.set_video_path(mp4);
            }
        }
    }

    /// Finalize recording metadata and HTML report without running `ffmpeg` synchronously.
    /// Returns `Some((dir, frames_dir))` if MP4 export should be run asynchronously.
    pub fn stop_metadata(&mut self, reason: &str) -> Option<(PathBuf, PathBuf)> {
        if !self.is_active() {
            return None;
        }
        self.append_event("recording_stopped", json!({ "reason": reason }));
        self.ended_ms = Some(timeutil::now_ms());
        self.stop_reason = Some(reason.to_string());

        if let Ok(report) = self.write_html_report() {
            self.report_path = Some(report);
        }
        self.write_manifest();
        if self.export_video && self.frame_count > 0 {
            Some((self.dir.clone(), self.frames_dir.clone()))
        } else {
            None
        }
    }

    /// Record the exported MP4 path and update `manifest.json`.
    pub fn set_video_path(&mut self, path: PathBuf) {
        self.video_path = Some(path);
        self.write_manifest();
    }

    /// Status summary JSON (safe for API / MCP output).
    pub fn view(&self) -> Value {
        json!({
            "active": self.is_active(),
            "dir": self.dir.to_string_lossy(),
            "started_at": timeutil::rfc3339_ms(self.started_ms),
            "ended_at": self.ended_ms.map(timeutil::rfc3339_ms),
            "stop_reason": self.stop_reason,
            "frame_count": self.frame_count,
            "event_count": self.event_count,
            "events_jsonl": self.dir.join("events.jsonl").to_string_lossy(),
            "manifest_json": self.dir.join("manifest.json").to_string_lossy(),
            "report_html": self.report_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "video_mp4": self.video_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        })
    }

    fn append_event(&mut self, kind: &str, mut details: Value) {
        let now_ms = timeutil::now_ms();
        let elapsed_ms = now_ms.saturating_sub(self.started_ms);
        self.event_count += 1;
        if let Some(obj) = details.as_object_mut() {
            obj.insert("seq".into(), json!(self.event_count));
            obj.insert("ts".into(), json!(timeutil::rfc3339_ms(now_ms)));
            obj.insert("elapsed_ms".into(), json!(elapsed_ms));
            obj.insert("kind".into(), json!(kind));
        }
        let path = self.dir.join("events.jsonl");
        if let Ok(mut f) = open_private_append(&path) {
            let _ = writeln!(f, "{details}");
        }
        if self.events_log.len() < 2000 {
            self.events_log.push(details);
        }
    }

    fn write_manifest(&self) {
        let manifest = json!({
            "session_id": self.meta.session_id,
            "target_id": self.meta.target_id,
            "device": self.meta.device,
            "server": self.meta.server,
            "agent": self.meta.agent,
            "started_at": timeutil::rfc3339_ms(self.started_ms),
            "ended_at": self.ended_ms.map(timeutil::rfc3339_ms),
            "duration_ms": self.ended_ms.map(|e| e.saturating_sub(self.started_ms)),
            "stop_reason": self.stop_reason,
            "frame_count": self.frame_count,
            "event_count": self.event_count,
            "report_html": self.report_path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()),
            "video_mp4": self.video_path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()),
        });
        if let Ok(text) = serde_json::to_string_pretty(&manifest) {
            let _ = write_private_file(&self.dir.join("manifest.json"), format!("{text}\n").as_bytes());
        }
    }

    fn write_html_report(&self) -> Result<PathBuf, std::io::Error> {
        let path = self.dir.join("report.html");
        let mut f = create_private_file(&path)?;
        let title = format!("QA Recording — {} ({})", self.meta.session_id, self.meta.device.as_deref().unwrap_or(&self.meta.target_id));
        writeln!(
            f,
            r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>{}</title>
<style>
  body {{ font-family: system-ui, -apple-system, sans-serif; background: #0d1117; color: #e6edf3; margin: 24px; line-height: 1.5; }}
  h1 {{ margin: 0 0 8px; font-size: 20px; }}
  .meta {{ color: #8b949e; font-size: 13px; margin-bottom: 20px; }}
  .event {{ border: 1px solid #30363d; border-radius: 8px; padding: 12px 14px; margin-bottom: 12px; background: #161b22; }}
  .event-head {{ display: flex; gap: 12px; font-size: 12px; color: #8b949e; margin-bottom: 6px; }}
  .kind {{ color: #58a6ff; font-weight: 600; }}
  pre {{ margin: 0; font-size: 12px; white-space: pre-wrap; word-break: break-word; color: #c9d1d9; }}
  img {{ max-width: 100%; max-height: 480px; border-radius: 6px; border: 1px solid #30363d; margin-top: 8px; display: block; }}
</style>
</head>
<body>
<h1>{}</h1>
<div class="meta">Target: {} | Device: {} | Agent: {} | Started: {} | Frames: {} | Events: {}</div>"#,
            html_escape(&title),
            html_escape(&title),
            html_escape(&self.meta.target_id),
            html_escape(self.meta.device.as_deref().unwrap_or("ad-hoc")),
            html_escape(self.meta.agent.as_deref().unwrap_or("admin")),
            html_escape(&timeutil::rfc3339_ms(self.started_ms)),
            self.frame_count,
            self.event_count,
        )?;
        for ev in &self.events_log {
            let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0);
            let ts = ev.get("ts").and_then(Value::as_str).unwrap_or("");
            let elapsed = ev.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0);
            let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("event");
            let body = html_escape(&ev.to_string());
            writeln!(
                f,
                r#"<div class="event"><div class="event-head"><span>#{seq}</span><span class="kind">{}</span><span>+{elapsed}ms</span><span>{}</span></div><pre>{body}</pre>"#,
                html_escape(kind),
                html_escape(ts),
            )?;
            if let Some(frame) = ev.get("frame").and_then(Value::as_str) {
                writeln!(f, r#"<img src="{}" loading="lazy" alt="frame">"#, html_escape(frame))?;
            }
            writeln!(f, "</div>")?;
        }
        writeln!(f, "</body></html>")?;
        Ok(path)
    }
}

/// Best-effort MP4 export via `ffmpeg` concat demuxer. Never fails the recording if unavailable.
pub fn export_video_blocking(dir: &Path, frames_dir: &Path) -> Option<PathBuf> {
    let mut frames: Vec<PathBuf> = fs::read_dir(frames_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    frames.sort();
    if frames.is_empty() {
        return None;
    }
    let concat_path = dir.join("frames.ffconcat");
    let mut list = String::from("ffconcat version 1.0\n");
    for p in &frames {
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            list.push_str(&format!("file 'frames/{name}'\nduration 1\n"));
        }
    }
    if let Some(last) = frames.last().and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
        list.push_str(&format!("file 'frames/{last}'\n"));
    }
    write_private_file(&concat_path, list.as_bytes()).ok()?;
    let out_mp4 = dir.join("session.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f", "concat",
            "-safe", "0",
            "-i", concat_path.to_str()?,
            "-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2",
            "-c:v", "libx264",
            "-pix_fmt", "yuv420p",
            out_mp4.to_str()?,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    let _ = fs::remove_file(&concat_path);
    if status.success() {
        set_private_file_perms(&out_mp4);
        Some(out_mp4)
    } else {
        None
    }
}

fn set_private_dir_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn set_private_file_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn create_private_file(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)
    }
    #[cfg(not(unix))]
    {
        File::create(path)
    }
}

fn open_private_append(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().create(true).append(true).mode(0o600).open(path)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

fn write_private_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = create_private_file(path)?;
    f.write_all(data)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    #[test]
    fn recording_redacts_secrets_and_generates_qa_report() {
        let base = std::env::temp_dir().join(format!("rd-mcp-rec-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let meta = RecordingMeta {
            session_id: "s1".into(),
            target_id: "123456789".into(),
            device: Some("win-qa-1".into()),
            server: "hbbs.example.com:21116".into(),
            agent: Some("qa-bot".into()),
        };
        let mut rec = SessionRecorder::start(&base, meta, false).unwrap();
        rec.record_input("click", &json!({"type": "click", "x": 100, "y": 200}));
        rec.record_input("type", &json!({"type": "type", "text": "super-secret-pw"}));
        rec.record_clipboard("set", 42);
        rec.record_screenshot(&json!({
            "type": "screenshot",
            "format": "png",
            "width": 1,
            "height": 1,
            "age_ms": 5,
            "data": PNG_1X1,
        }));
        rec.record_file_transfer("upload", "/tmp/a.txt", Some(128));
        rec.stop("closed by test");

        let dir = rec.dir().to_path_buf();
        let events = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let report = fs::read_to_string(dir.join("report.html")).unwrap();
        let manifest = fs::read_to_string(dir.join("manifest.json")).unwrap();

        assert!(!events.contains("super-secret-pw"), "typed text leaked into events.jsonl");
        assert!(!report.contains("super-secret-pw"), "typed text leaked into report.html");
        assert!(events.contains("\"text_len\":15"), "{events}");
        assert!(dir.join("frames/0001.png").exists());
        assert!(report.contains("frames/0001.png"), "{report}");
        assert!(manifest.contains("\"frame_count\": 1"), "{manifest}");
        assert_eq!(rec.view()["active"], false);
        let _ = fs::remove_dir_all(&base);
    }
}
