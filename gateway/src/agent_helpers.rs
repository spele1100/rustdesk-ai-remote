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
}

impl CoordSpace {
    pub fn parse(s: &str) -> Result<Self, ApiError> {
        match s {
            "native" => Ok(Self::Native),
            "screenshot" => Ok(Self::Screenshot),
            "normalized" => Ok(Self::Normalized),
            other => Err(ApiError::bad_request(format!(
                "invalid coord_space \"{other}\"; allowed: native, screenshot, normalized"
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
            .ok_or_else(|| ApiError::bad_request(format!("{axis} must be a number")))?;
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

/// Extract and validate `[[x, y], ...]` waypoints from a `drag` / `drag_path` command.
pub fn parse_waypoints(cmd: &Value) -> Result<Vec<(i64, i64)>, ApiError> {
    let arr = cmd
        .get("waypoints")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("drag_path requires a `waypoints` array of [x, y] points"))?;
    if arr.len() < 2 {
        return Err(ApiError::bad_request("waypoints must contain at least 2 [x, y] points"));
    }
    let mut pts = Vec::with_capacity(arr.len());
    for pt in arr {
        let pair = pt
            .as_array()
            .filter(|p| p.len() == 2)
            .ok_or_else(|| ApiError::bad_request("each waypoint must be a [x, y] pair"))?;
        let x = pair[0]
            .as_f64()
            .ok_or_else(|| ApiError::bad_request("waypoint x must be a number"))?
            .round() as i64;
        let y = pair[1]
            .as_f64()
            .ok_or_else(|| ApiError::bad_request("waypoint y must be a number"))?
            .round() as i64;
        pts.push((x, y));
    }
    Ok(pts)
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
    /// Fixed post-action sleep before capturing screenshot (legacy `screenshot_after_ms`).
    pub screenshot_after_ms: Option<u64>,
    /// Whether to return a post-action screenshot in the response.
    pub return_screenshot: bool,
    /// Screenshot options when `return_screenshot` is true.
    pub screenshot_opts: ScreenshotOptions,
    /// If set, `type` commands with char length >= threshold use clipboard+paste instead of key-by-key typing.
    pub paste_threshold: Option<usize>,
}

/// Escalation level returned by [`LoopDetector`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopVerdict {
    Ok,
    Note,
    Warn,
}

impl LoopVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Note => "note",
            Self::Warn => "warn",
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
        }
    }
}

#[derive(Clone, Debug)]
struct ActionFingerprint {
    kind: String,
    nx: Option<f64>,
    ny: Option<f64>,
    text: Option<String>,
}

impl ActionFingerprint {
    fn from_command(cmd: &Value, native_dims: Option<(u32, u32)>) -> Self {
        let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let (nw, nh) = native_dims.unwrap_or((1920, 1080));
        let nx = cmd
            .get("x")
            .or_else(|| cmd.get("x1"))
            .and_then(Value::as_f64)
            .map(|x| x / (nw.max(1) as f64));
        let ny = cmd
            .get("y")
            .or_else(|| cmd.get("y1"))
            .and_then(Value::as_f64)
            .map(|y| y / (nh.max(1) as f64));
        let text = cmd
            .get("text")
            .or_else(|| cmd.get("key"))
            .or_else(|| cmd.get("action"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_lowercase());
        Self { kind, nx, ny, text }
    }

    fn same(&self, other: &Self) -> bool {
        if self.kind != other.kind || self.text != other.text {
            return false;
        }
        let near = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (None, None) => true,
            (Some(x), Some(y)) => (x - y).abs() <= 0.02,
            _ => false,
        };
        near(self.nx, other.nx) && near(self.ny, other.ny)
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
            _ => LoopVerdict::Warn,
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

        match self.strikes {
            0 => LoopVerdict::Ok,
            1 => LoopVerdict::Note,
            _ => LoopVerdict::Warn,
        }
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

        // Out-of-range normalized rejected
        assert!(map_command_coords(&json!({"type": "click", "x": 1.5, "y": 0.5}), CoordSpace::Normalized, Some((1000, 1000)), None).is_err());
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
        // Screen changes -> resets immediately to Ok
        assert_eq!(det.record(&click, Some((1000, 1000)), Some(&sig_b)), LoopVerdict::Ok);
    }
}
