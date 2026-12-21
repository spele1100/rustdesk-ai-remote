//! Agent speed & reliability helpers:
//! - Coordinate-space mapping (`native`, `screenshot`, `normalized`) so agents can click in
//!   downscaled screenshot coordinates or `0.0..=1.0` normalized space without math errors.
//! - Escalating `LoopDetector` that spots 1-, 2-, or 3-step repeating action cycles when the
//!   32x18 screen signature is unchanged.

use serde_json::Value;

use crate::error::ApiError;
use crate::image_util::{self, ScreenshotOptions};

/// Coordinate space for pointer input commands (`click`, `mousemove`, `drag`, `scroll`, etc.).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CoordSpace {
    /// Raw remote display pixels (default).
    #[default]
    Native,
    /// Pixel coordinates in the most recent (possibly downscaled) screenshot returned by the gateway.
    Screenshot,
    /// Normalized coordinates in `0.0..=1.0` mapped onto native display pixels.
    Normalized,
    /// Thousandths coordinates in `0.0..=1000.0` (standard vision-model coordinate grid).
    Thousandths,
}

impl CoordSpace {
    pub fn parse(s: &str) -> Result<Self, ApiError> {
        match s {
            "native" => Ok(Self::Native),
            "screenshot" => Ok(Self::Screenshot),
            "normalized" => Ok(Self::Normalized),
            "thousandths" | "1000" => Ok(Self::Thousandths),
            other => Err(ApiError::bad_request(format!(
                "invalid coord_space \"{other}\"; allowed: native, screenshot, normalized, thousandths"
            ))),
        }
    }
}

/// Map pointer coordinates in an input command JSON object from `space` into native display pixels.
pub fn map_command_coords(
    cmd: &Value,
    space: CoordSpace,
    native_dims: Option<(u32, u32)>,
    shot_dims: Option<(u32, u32)>,
) -> Result<Value, ApiError> {
    if space == CoordSpace::Native {
        return Ok(cmd.clone());
    }
    let Some(obj) = cmd.as_object() else {
        return Ok(cmd.clone());
    };
    let has_coords = obj.contains_key("x")
        || obj.contains_key("y")
        || obj.contains_key("x1")
        || obj.contains_key("x2")
        || obj.contains_key("waypoints");
    if !has_coords {
        return Ok(cmd.clone());
    }
    let (nw, nh) = native_dims.ok_or_else(|| {
        ApiError::bad_request("coord_space mapping requires known remote screen dimensions (take a screenshot or wait for status first)")
    })?;
    if nw == 0 || nh == 0 {
        return Err(ApiError::bad_request("remote screen dimensions are 0"));
    }

    let mut out = obj.clone();
    let map_axis = |v: &Value, native_max: u32, shot_max: Option<u32>, axis: &str| -> Result<i64, ApiError> {
        let raw = v
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| ApiError::bad_request(format!("{axis} must be a finite number")))?;
        let mapped = match space {
            CoordSpace::Native => raw,
            CoordSpace::Normalized => {
                if !(0.0..=1.0).contains(&raw) {
                    return Err(ApiError::bad_request(format!(
                        "normalized {axis}={raw} must be between 0.0 and 1.0"
                    )));
                }
                raw * (native_max as f64)
            }
            CoordSpace::Thousandths => {
                if !(0.0..=1000.0).contains(&raw) {
                    return Err(ApiError::bad_request(format!(
                        "thousandths {axis}={raw} must be between 0 and 1000"
                    )));
                }
                (raw / 1000.0) * (native_max as f64)
            }
            CoordSpace::Screenshot => {
                let sm = shot_max.unwrap_or(native_max).max(1) as f64;
                (raw / sm) * (native_max as f64)
            }
        };
        Ok(mapped.round().clamp(0.0, (native_max.saturating_sub(1)) as f64) as i64)
    };

    let (sw, sh) = match shot_dims {
        Some((w, h)) if w > 0 && h > 0 => (Some(w), Some(h)),
        _ => (None, None),
    };

    for (xk, yk) in [("x", "y"), ("x1", "y1"), ("x2", "y2")] {
        if let Some(xv) = obj.get(xk) {
            out.insert(xk.into(), Value::from(map_axis(xv, nw, sw, xk)?));
        }
        if let Some(yv) = obj.get(yk) {
            out.insert(yk.into(), Value::from(map_axis(yv, nh, sh, yk)?));
        }
    }
    if let Some(wps) = obj.get("waypoints") {
        let arr = wps
            .as_array()
            .ok_or_else(|| ApiError::bad_request("waypoints must be an array of [x, y] pairs"))?;
        let mut mapped_wps = Vec::with_capacity(arr.len());
        for pt in arr {
            let pair = pt
                .as_array()
                .filter(|p| p.len() == 2)
                .ok_or_else(|| ApiError::bad_request("each waypoint must be a [x, y] pair"))?;
            let mx = map_axis(&pair[0], nw, sw, "waypoint.x")?;
            let my = map_axis(&pair[1], nh, sh, "waypoint.y")?;
            mapped_wps.push(serde_json::json!([mx, my]));
        }
        out.insert("waypoints".into(), Value::Array(mapped_wps));
    }
    Ok(Value::Object(out))
}

/// Maximum number of waypoints accepted in a single `drag` / `drag_path` command.
pub const MAX_WAYPOINTS: usize = 20;

/// Extract and validate `[[x, y], ...]` waypoints from a `drag` / `drag_path` command.
pub fn parse_waypoints(cmd: &Value) -> Result<Vec<(i64, i64)>, ApiError> {
    let arr = cmd
        .get("waypoints")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("drag_path requires a `waypoints` array of [x, y] points"))?;
    if arr.len() < 2 {
        return Err(ApiError::bad_request("waypoints must contain at least 2 [x, y] points"));
    }
    if arr.len() > MAX_WAYPOINTS {
        return Err(ApiError::bad_request(format!(
            "waypoints exceeds maximum of {MAX_WAYPOINTS} points"
        )));
    }
    let mut pts = Vec::with_capacity(arr.len());
    for pt in arr {
        let pair = pt
            .as_array()
            .filter(|p| p.len() == 2)
            .ok_or_else(|| ApiError::bad_request("each waypoint must be a [x, y] pair"))?;
        let x = pair[0]
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| ApiError::bad_request("waypoint x must be a finite number"))?
            .round() as i64;
        let y = pair[1]
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| ApiError::bad_request("waypoint y must be a finite number"))?
            .round() as i64;
        pts.push((x, y));
    }
    Ok(pts)
}

/// Budget steps per leg across a multi-waypoint drag path (`max(2, ceil(15 / legs))` by default).
pub fn steps_per_leg(legs: usize, requested: Option<usize>) -> usize {
    match requested {
        Some(n) => n.clamp(1, 50),
        None => 15usize.div_ceil(legs.max(1)).max(2),
    }
}

/// Normalize line endings (`\r\n` / `\r` -> `\n`) and strip unsafe control chars & Apple PUA
/// (`0xF700..=0xF8FF`) from text destined for remote typing.
pub fn sanitize_type_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .chars()
        .filter(|&ch| {
            if ch == '\n' || ch == '\t' {
                return true;
            }
            let code = ch as u32;
            if code < 0x20 || code == 0x7f || (0xF700..=0xF8FF).contains(&code) {
                return false;
            }
            true
        })
        .collect()
}

/// Fold compatibility fullwidth ASCII (`U+FF01..=U+FF5E`) and compatibility spaces/dashes into
/// standard ASCII so PII/secret scanners cannot be bypassed with homoglyph widths.
pub fn fold_compatibility_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let code = ch as u32;
        if (0xFF01..=0xFF5E).contains(&code) {
            if let Some(ascii) = char::from_u32(code - 0xFEE0) {
                out.push(ascii);
                continue;
            }
        }
        match ch {
            '\u{3000}' | '\u{00A0}' | '\u{2007}' | '\u{202F}' => out.push(' '),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
            _ => out.push(ch),
        }
    }
    out
}

/// Detect likely secrets or PII (API keys, SSNs, Luhn-valid payment cards) after compatibility folding.
pub fn contains_sensitive_data(s: &str) -> bool {
    let folded = fold_compatibility_ascii(s);
    for tok in folded.split_whitespace() {
        let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
        if (clean.starts_with("sk-") && clean.len() >= 20)
            || (clean.starts_with("ghp_") && clean.len() >= 20)
            || (clean.starts_with("gho_") && clean.len() >= 20)
            || (clean.starts_with("ghu_") && clean.len() >= 20)
            || (clean.starts_with("ghs_") && clean.len() >= 20)
            || (clean.starts_with("ghr_") && clean.len() >= 20)
            || (clean.starts_with("github_pat_") && clean.len() >= 25)
            || (clean.starts_with("AKIA") && clean.len() == 20 && clean[4..].bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
        {
            return true;
        }
        if is_ssn_token(clean) {
            return true;
        }
    }
    // Check 13..=19 digit Luhn-valid card number runs (ignoring spaces/dashes).
    let mut digits = Vec::new();
    for ch in folded.chars() {
        if ch.is_ascii_digit() {
            digits.push((ch as u8) - b'0');
        } else if ch == '-' || ch == ' ' {
            continue;
        } else {
            if (13..=19).contains(&digits.len()) && luhn_valid(&digits) {
                return true;
            }
            digits.clear();
        }
    }
    (13..=19).contains(&digits.len()) && luhn_valid(&digits)
}

/// Redact likely secrets/PII tokens (including space/dash-separated payment card numbers)
/// from untrusted OCR/screen text before sending to an LLM.
pub fn redact_sensitive_text(s: &str) -> String {
    if !contains_sensitive_data(s) {
        return s.to_string();
    }
    let folded = fold_compatibility_ascii(s);
    // First pass: redact any 13..=19 digit Luhn-valid runs spanning spaces/dashes.
    let chars: Vec<char> = folded.chars().collect();
    let mut masked = String::with_capacity(folded.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let mut j = i;
            let mut digits = Vec::new();
            let mut last_digit_end = i;
            while j < chars.len() {
                if chars[j].is_ascii_digit() {
                    digits.push((chars[j] as u8) - b'0');
                    j += 1;
                    last_digit_end = j;
                } else if chars[j] == ' ' || chars[j] == '-' {
                    j += 1;
                } else {
                    break;
                }
            }
            if (13..=19).contains(&digits.len()) && luhn_valid(&digits) {
                masked.push_str("[REDACTED]");
                i = last_digit_end;
                continue;
            }
            for ch in &chars[i..last_digit_end] {
                masked.push(*ch);
            }
            i = last_digit_end;
        } else {
            masked.push(chars[i]);
            i += 1;
        }
    }
    // Second pass: redact token-level API keys and SSNs.
    masked
        .split_whitespace()
        .map(|tok| {
            if tok != "[REDACTED]" && contains_sensitive_data(tok) {
                "[REDACTED]"
            } else {
                tok
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_ssn_token(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 11
        && b[3] == b'-'
        && b[6] == b'-'
        && b[0..3].iter().all(|c| c.is_ascii_digit())
        && b[4..6].iter().all(|c| c.is_ascii_digit())
        && b[7..11].iter().all(|c| c.is_ascii_digit())
}

fn luhn_valid(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut v = d as u32;
        if double {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
        double = !double;
    }
    sum > 0 && sum.is_multiple_of(10)
}

/// Interpolate intermediate points between consecutive waypoints for smooth pointer dragging.
pub fn interpolate_waypoints(waypoints: &[(i64, i64)], steps_per_segment: usize) -> Vec<(i64, i64)> {
    if waypoints.len() < 2 {
        return waypoints.to_vec();
    }
    let steps = steps_per_segment.clamp(1, 50);
    let mut out = Vec::with_capacity(waypoints.len() * steps);
    out.push(waypoints[0]);
    for seg in waypoints.windows(2) {
        let (x0, y0) = seg[0];
        let (x1, y1) = seg[1];
        for s in 1..=steps {
            let t = s as f64 / steps as f64;
            let x = (x0 as f64 + (x1 - x0) as f64 * t).round() as i64;
            let y = (y0 as f64 + (y1 - y0) as f64 * t).round() as i64;
            if out.last().copied() != Some((x, y)) {
                out.push((x, y));
            }
        }
    }
    out
}

/// Request options for enhanced single or batched input execution.
#[derive(Clone, Debug, Default)]
pub struct EnhancedInputRequest {
    /// Commands to execute sequentially (1 for single input, N for batch).
    pub commands: Vec<Value>,
    /// Optional delay between commands in a batch (ms, capped at 5000).
    pub delay_ms: u64,
    /// Coordinate space for pointer commands (`native`, `screenshot`, `normalized`).
    pub coord_space: CoordSpace,
    /// If set, wait up to this many ms for the screen to settle using 32x18 max-cell diff.
    pub wait_settle_ms: Option<u64>,
    /// Optional settle timing preset (`default`, `fast`, `page`).
    pub settle_preset: image_util::SettlePreset,
    /// When true, run settle detection between commands in a batch as well as after the batch.
    pub settle_between_batch: bool,
    /// Fixed post-action sleep before capturing screenshot (legacy `screenshot_after_ms`).
    pub screenshot_after_ms: Option<u64>,
    /// Whether to return a post-action screenshot in the response.
    pub return_screenshot: bool,
    /// Screenshot options when `return_screenshot` is true.
    pub screenshot_opts: ScreenshotOptions,
    /// If set, `type` commands with char length >= threshold use clipboard+paste instead of key-by-key typing.
    pub paste_threshold: Option<usize>,
    /// Optimistic concurrency guard: abort with 409 Conflict if remote `frame_gen` has advanced past this value.
    pub if_frame_gen: Option<u64>,
    /// When true, `\n` inside `type` text is sent as `Shift+Return` instead of plain `Enter`
    /// so chat/composer inputs insert a newline without submitting.
    pub shift_enter_newlines: bool,
    /// When true, a 3rd-strike `LoopVerdict::Stop` rejects the repeated command with 409 Conflict.
    pub block_on_loop_stop: bool,
}

/// Maximum cumulative consecutive wait time (ms) permitted across back-to-back wait calls (300s).
pub const MAX_CONSECUTIVE_WAIT_MS: u64 = 300_000;

/// Escalation level returned by [`LoopDetector`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopVerdict {
    Ok,
    Note,
    Warn,
    Stop,
}

impl LoopVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Note => "note",
            Self::Warn => "warn",
            Self::Stop => "stop",
        }
    }

    pub fn message(self) -> Option<&'static str> {
        match self {
            Self::Ok => None,
            Self::Note => Some(
                "Note: you are repeating the same input action(s) and the screen is not changing. \
                 Verify the target state or try a different approach.",
            ),
            Self::Warn => Some(
                "Warning: you have repeated the same non-effective input cycle several times with \
                 no visual screen change. Stop repeating this action and try an alternative approach.",
            ),
            Self::Stop => Some(
                "Circuit-breaker triggered: the same non-effective input cycle repeated 3+ times with \
                 no screen change. Take a fresh screenshot and choose a different strategy.",
            ),
        }
    }
}

#[derive(Clone, Debug)]
struct ActionFingerprint {
    kind: String,
    nx: Option<f64>,
    ny: Option<f64>,
    nx2: Option<f64>,
    ny2: Option<f64>,
    waypoints: Vec<(f64, f64)>,
    dx: Option<i64>,
    dy: Option<i64>,
    button: Option<String>,
    modifiers: Vec<String>,
    submit: bool,
    text: Option<String>,
}

impl ActionFingerprint {
    fn from_command(cmd: &Value, native_dims: Option<(u32, u32)>) -> Self {
        let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let (nw, nh) = native_dims.unwrap_or((1920, 1080));
        let nw_f = nw.max(1) as f64;
        let nh_f = nh.max(1) as f64;
        let nx = cmd
            .get("x")
            .or_else(|| cmd.get("x1"))
            .and_then(Value::as_f64)
            .map(|x| x / nw_f);
        let ny = cmd
            .get("y")
            .or_else(|| cmd.get("y1"))
            .and_then(Value::as_f64)
            .map(|y| y / nh_f);
        let nx2 = cmd.get("x2").and_then(Value::as_f64).map(|x| x / nw_f);
        let ny2 = cmd.get("y2").and_then(Value::as_f64).map(|y| y / nh_f);
        let waypoints = cmd
            .get("waypoints")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        let pair = p.as_array()?;
                        Some((pair.first()?.as_f64()? / nw_f, pair.get(1)?.as_f64()? / nh_f))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let dx = cmd.get("dx").and_then(Value::as_i64);
        let dy = cmd.get("dy").and_then(Value::as_i64);
        let button = cmd
            .get("button")
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_lowercase());
        let mut modifiers: Vec<String> = cmd
            .get("modifiers")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        modifiers.sort();
        modifiers.dedup();
        let submit = cmd.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let text = cmd
            .get("text")
            .or_else(|| cmd.get("key"))
            .or_else(|| cmd.get("action"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_lowercase());
        Self {
            kind,
            nx,
            ny,
            nx2,
            ny2,
            waypoints,
            dx,
            dy,
            button,
            modifiers,
            submit,
            text,
        }
    }

    fn same(&self, other: &Self) -> bool {
        if self.kind != other.kind
            || self.text != other.text
            || self.dx != other.dx
            || self.dy != other.dy
            || self.button != other.button
            || self.modifiers != other.modifiers
            || self.submit != other.submit
            || self.waypoints.len() != other.waypoints.len()
        {
            return false;
        }
        let near = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (None, None) => true,
            (Some(x), Some(y)) => (x - y).abs() <= 0.02,
            _ => false,
        };
        if !near(self.nx, other.nx)
            || !near(self.ny, other.ny)
            || !near(self.nx2, other.nx2)
            || !near(self.ny2, other.ny2)
        {
            return false;
        }
        self.waypoints
            .iter()
            .zip(&other.waypoints)
            .all(|((ax, ay), (bx, by))| (ax - bx).abs() <= 0.02 && (ay - by).abs() <= 0.02)
    }
}

/// Detects repeating 1-, 2-, or 3-step action cycles when the screen signature is not changing.
#[derive(Clone, Debug, Default)]
pub struct LoopDetector {
    recent: Vec<ActionFingerprint>,
    last_sig: Option<Vec<u8>>,
    strikes: u32,
}

impl LoopDetector {
    /// Current verdict without recording a new action.
    pub fn verdict(&self) -> LoopVerdict {
        match self.strikes {
            0 => LoopVerdict::Ok,
            1 => LoopVerdict::Note,
            2 => LoopVerdict::Warn,
            _ => LoopVerdict::Stop,
        }
    }

    /// Compact summary exposed in `session_status`.
    pub fn summary(&self) -> Value {
        serde_json::json!({
            "strikes": self.strikes,
            "verdict": self.verdict().as_str(),
        })
    }

    /// Record an executed command and optional post-action 32x18 screen signature.
    pub fn record(&mut self, cmd: &Value, native_dims: Option<(u32, u32)>, post_sig: Option<&[u8]>) -> LoopVerdict {
        if cmd.get("type").and_then(Value::as_str) == Some("wait") {
            return self.verdict();
        }
        // If we have both previous and current screen signatures and the screen changed meaningfully,
        // reset loop strikes immediately.
        if let Some(sig) = post_sig {
            let changed = self
                .last_sig
                .as_deref()
                .map(|prev| image_util::max_cell_diff(prev, sig) >= 12)
                .unwrap_or(true);
            self.last_sig = Some(sig.to_vec());
            if changed {
                self.recent.clear();
                self.strikes = 0;
                self.recent.push(ActionFingerprint::from_command(cmd, native_dims));
                return LoopVerdict::Ok;
            }
        }

        self.recent.push(ActionFingerprint::from_command(cmd, native_dims));
        if self.recent.len() > 6 {
            let excess = self.recent.len() - 6;
            self.recent.drain(0..excess);
        }

        let looping = (1..=3).any(|period| {
            let window = if period == 1 { 3 } else { period * 2 };
            if self.recent.len() < window {
                return false;
            }
            let tail = &self.recent[self.recent.len() - window..];
            (period..window).all(|i| tail[i].same(&tail[i - period]))
        });

        if looping {
            self.strikes = self.strikes.saturating_add(1);
        } else {
            self.strikes = 0;
        }

        self.verdict()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coord_space_maps_normalized_and_screenshot_to_native() {
        let click = json!({"type": "click", "x": 0.5, "y": 0.25});
        let mapped = map_command_coords(&click, CoordSpace::Normalized, Some((1920, 1080)), None).unwrap();
        assert_eq!(mapped["x"], 960);
        assert_eq!(mapped["y"], 270);

        let shot_click = json!({"type": "click", "x": 640, "y": 360});
        let mapped2 = map_command_coords(&shot_click, CoordSpace::Screenshot, Some((3840, 2160)), Some((1280, 720))).unwrap();
        assert_eq!(mapped2["x"], 1920);
        assert_eq!(mapped2["y"], 1080);

        let drag = json!({"type": "drag", "x1": 0.1, "y1": 0.2, "x2": 0.9, "y2": 0.8});
        let mapped3 = map_command_coords(&drag, CoordSpace::Normalized, Some((1000, 1000)), None).unwrap();
        assert_eq!((mapped3["x1"].as_i64(), mapped3["y1"].as_i64(), mapped3["x2"].as_i64(), mapped3["y2"].as_i64()), (Some(100), Some(200), Some(900), Some(800)));

        // Thousandths (0..=1000) coordinate space
        let th_click = json!({"type": "click", "x": 500, "y": 250});
        let mapped_th = map_command_coords(&th_click, CoordSpace::Thousandths, Some((1920, 1080)), None).unwrap();
        assert_eq!(mapped_th["x"], 960);
        assert_eq!(mapped_th["y"], 270);
        assert!(map_command_coords(&json!({"type": "click", "x": 1001, "y": 500}), CoordSpace::Thousandths, Some((1920, 1080)), None).is_err());

        // Out-of-range normalized rejected
        assert!(map_command_coords(&json!({"type": "click", "x": 1.5, "y": 0.5}), CoordSpace::Normalized, Some((1000, 1000)), None).is_err());
    }

    #[test]
    fn sanitize_type_and_sensitive_redaction() {
        assert_eq!(sanitize_type_text("hi\r\nthere\x00\u{F700}\t!"), "hi\nthere\t!");
        assert!(contains_sensitive_data("token sk-1234567890abcdefghij12345"));
        // Fullwidth ASCII homoglyph fold
        assert!(contains_sensitive_data("ｓｋ－１２３４５６７８９０ａｂｃｄｅｆｇｈｉｊ"));
        assert!(contains_sensitive_data("ssn 123-45-6789"));
        assert!(!contains_sensitive_data("Click Submit button"));
        let red = redact_sensitive_text("key sk-1234567890abcdefghij12345 ok");
        assert!(red.contains("[REDACTED]"));
        assert!(!red.contains("sk-1234567890"));
        // Space-separated Luhn-valid payment card must be redacted across whitespace.
        let red_card = redact_sensitive_text("card 4111 1111 1111 1111 end");
        assert_eq!(red_card, "card [REDACTED] end");
    }

    #[test]
    fn loop_detector_flags_repeats_and_resets_on_screen_change() {
        let mut det = LoopDetector::default();
        let sig_a = vec![10u8; (image_util::SIG_WIDTH * image_util::SIG_HEIGHT) as usize];
        let mut sig_b = sig_a.clone();
        sig_b[0] = 220;

        let click = json!({"type": "click", "x": 100, "y": 200});
        let near_click = json!({"type": "click", "x": 105, "y": 202});

        // 1st click establishes baseline sig_a
        assert_eq!(det.record(&click, Some((1000, 1000)), Some(&sig_a)), LoopVerdict::Ok);
        // 2nd click with unchanged screen
        assert_eq!(det.record(&near_click, Some((1000, 1000)), Some(&sig_a)), LoopVerdict::Ok);
        // 3rd identical click -> Note
        assert_eq!(det.record(&click, Some((1000, 1000)), Some(&sig_a)), LoopVerdict::Note);
        // 4th identical click -> Warn
        assert_eq!(det.record(&click, Some((1000, 1000)), Some(&sig_a)), LoopVerdict::Warn);
        // 5th identical click -> Stop (3rd strike)
        assert_eq!(det.record(&click, Some((1000, 1000)), Some(&sig_a)), LoopVerdict::Stop);
        // Opposite scroll direction does NOT collide with previous scroll
        let scroll_up = json!({"type": "scroll", "x": 500, "y": 500, "dx": 0, "dy": 120});
        let scroll_down = json!({"type": "scroll", "x": 500, "y": 500, "dx": 0, "dy": -120});
        assert_eq!(det.record(&scroll_up, Some((1000, 1000)), Some(&sig_a)), LoopVerdict::Ok);
        assert_eq!(det.record(&scroll_down, Some((1000, 1000)), Some(&sig_a)), LoopVerdict::Ok);
        // Screen changes -> resets immediately to Ok
        assert_eq!(det.record(&click, Some((1000, 1000)), Some(&sig_b)), LoopVerdict::Ok);
    }
}
