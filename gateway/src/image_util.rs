//! Gateway-side screenshot resizing, cropping, grayscale, and compression.
//!
//! Works transparently with any headless-client version: when the caller only asks for `jpeg` or
//! `png` with optional `max_width` and the client already satisfied it, the gateway passes the
//! bytes through untouched. When `max_height`, `quality`, `webp`, `crop`, or `grayscale` is
//! requested (or the client image still exceeds `max_width`), the gateway processes and re-encodes
//! the frame in pure Rust.

use std::io::Cursor;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::ApiError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormatKind {
    Jpeg,
    Png,
    Webp,
}

impl ImageFormatKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Webp => "image/webp",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }
}

/// Optional region crop in remote screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Cache key for encoded screenshots keyed by monotonic remote frame generation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScreenshotCacheKey {
    pub frame_gen: u64,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub format: Option<ImageFormatKind>,
    pub quality: Option<u8>,
    pub crop: Option<CropRect>,
    pub grayscale: bool,
    pub grid: bool,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub ocr_marks: bool,
}

/// Parsed screenshot request options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenshotOptions {
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub format: Option<ImageFormatKind>,
    /// JPEG quality 1..=100 (default 80 when re-encoding JPEG).
    pub quality: Option<u8>,
    pub crop: Option<CropRect>,
    pub grayscale: bool,
    /// Optional ETag frame generation: if the remote frame has not advanced past this value,
    /// return `{"type":"screenshot","unchanged":true,"frame_gen":<gen>}` without re-encoding.
    pub if_changed_since: Option<u64>,
    /// Draw a labeled coordinate grid (`A1`..`H6`) over the screenshot to aid click accuracy.
    pub grid: bool,
    /// Optional grid columns (default 8, range 2..=26).
    pub grid_cols: Option<u32>,
    /// Optional grid rows (default 6, range 2..=26).
    pub grid_rows: Option<u32>,
    /// Run OCR and draw numbered Set-of-Marks bounding boxes (`[1]`, `[2]`, ...) clickable via `click_mark`.
    pub ocr_marks: bool,
}

impl ScreenshotOptions {
    /// Parse and validate from a JSON object (used by both HTTP and MCP).
    pub fn from_json(body: &Value) -> Result<Self, ApiError> {
        let obj = body
            .as_object()
            .ok_or_else(|| ApiError::bad_request("body must be a JSON object"))?;
        let mut opts = ScreenshotOptions::default();

        if let Some(w) = obj.get("max_width").filter(|v| !v.is_null()) {
            let w = w
                .as_u64()
                .ok_or_else(|| ApiError::bad_request("max_width must be a non-negative integer"))?;
            opts.max_width = Some(w.min(u32::MAX as u64) as u32);
        }
        if let Some(h) = obj.get("max_height").filter(|v| !v.is_null()) {
            let h = h
                .as_u64()
                .ok_or_else(|| ApiError::bad_request("max_height must be a non-negative integer"))?;
            opts.max_height = Some(h.min(u32::MAX as u64) as u32);
        }
        if let Some(f) = obj.get("format").filter(|v| !v.is_null()) {
            let f = f
                .as_str()
                .and_then(ImageFormatKind::parse)
                .ok_or_else(|| ApiError::bad_request("format must be jpeg, png, or webp"))?;
            opts.format = Some(f);
        }
        if let Some(q) = obj.get("quality").filter(|v| !v.is_null()) {
            let q = q
                .as_u64()
                .filter(|&v| (1..=100).contains(&v))
                .ok_or_else(|| ApiError::bad_request("quality must be an integer between 1 and 100"))?;
            opts.quality = Some(q as u8);
        }
        if let Some(c) = obj.get("crop").filter(|v| !v.is_null()) {
            let crop: CropRect = serde_json::from_value(c.clone())
                .map_err(|e| ApiError::bad_request(format!("invalid crop object: {e}")))?;
            if crop.width == 0 || crop.height == 0 {
                return Err(ApiError::bad_request("crop width and height must be > 0"));
            }
            opts.crop = Some(crop);
        }
        if let Some(g) = obj.get("grayscale").filter(|v| !v.is_null()) {
            opts.grayscale = g
                .as_bool()
                .ok_or_else(|| ApiError::bad_request("grayscale must be a boolean"))?;
        }
        if let Some(since) = obj.get("if_changed_since").filter(|v| !v.is_null()) {
            opts.if_changed_since = Some(
                since
                    .as_u64()
                    .ok_or_else(|| ApiError::bad_request("if_changed_since must be a non-negative integer"))?,
            );
        }
        if let Some(g) = obj.get("grid").filter(|v| !v.is_null()) {
            opts.grid = g
                .as_bool()
                .ok_or_else(|| ApiError::bad_request("grid must be a boolean"))?;
        }
        if let Some(c) = obj.get("grid_cols").filter(|v| !v.is_null()) {
            let c = c
                .as_u64()
                .filter(|&v| (2..=26).contains(&v))
                .ok_or_else(|| ApiError::bad_request("grid_cols must be an integer between 2 and 26"))?;
            opts.grid_cols = Some(c as u32);
        }
        if let Some(r) = obj.get("grid_rows").filter(|v| !v.is_null()) {
            let r = r
                .as_u64()
                .filter(|&v| (2..=26).contains(&v))
                .ok_or_else(|| ApiError::bad_request("grid_rows must be an integer between 2 and 26"))?;
            opts.grid_rows = Some(r as u32);
        }
        if let Some(m) = obj.get("ocr_marks").filter(|v| !v.is_null()) {
            opts.ocr_marks = m
                .as_bool()
                .ok_or_else(|| ApiError::bad_request("ocr_marks must be a boolean"))?;
        }
        Ok(opts)
    }

    pub fn effective_grid_dims(&self) -> (u32, u32) {
        (
            self.grid_cols.unwrap_or(8).clamp(2, 26),
            self.grid_rows.unwrap_or(6).clamp(2, 26),
        )
    }

    /// Build a cache key for a given monotonic frame generation.
    pub fn cache_key(&self, frame_gen: u64) -> ScreenshotCacheKey {
        let (gc, gr) = if self.grid {
            self.effective_grid_dims()
        } else {
            (0, 0)
        };
        ScreenshotCacheKey {
            frame_gen,
            max_width: self.max_width,
            max_height: self.max_height,
            format: self.format,
            quality: self.quality,
            crop: self.crop,
            grayscale: self.grayscale,
            grid: self.grid,
            grid_cols: gc,
            grid_rows: gr,
            ocr_marks: self.ocr_marks,
        }
    }

    /// Build the WebSocket command sent to `headless-client`.
    /// When `crop` or `ocr_marks` is set, request the unscaled PNG so crop and OCR coordinates
    /// match the full remote screen cleanly before any resize/compression.
    pub fn to_client_command(&self) -> Value {
        let mut cmd = json!({"type": "screenshot"});
        if self.crop.is_some() || self.ocr_marks {
            cmd["format"] = json!("png");
            return cmd;
        }
        if let Some(w) = self.max_width {
            cmd["max_width"] = json!(w);
        }
        if let Some(h) = self.max_height {
            cmd["max_height"] = json!(h);
        }
        if let Some(q) = self.quality {
            cmd["quality"] = json!(q);
        }
        match self.format {
            Some(ImageFormatKind::Png) => {
                cmd["format"] = json!("png");
            }
            Some(ImageFormatKind::Jpeg) => {
                cmd["format"] = json!("jpeg");
            }
            Some(ImageFormatKind::Webp) => {
                // Ask client for lossless PNG, then encode WebP in the gateway.
                cmd["format"] = json!("png");
            }
            None => {}
        }
        cmd
    }

    /// Whether gateway-side post-processing is required on top of the client's reply.
    pub fn needs_postprocess(&self, client_reply: &Value) -> bool {
        if self.crop.is_some() || self.grayscale || self.quality.is_some() || self.grid || self.ocr_marks {
            return true;
        }
        if self.format == Some(ImageFormatKind::Webp) {
            return true;
        }
        let w = client_reply.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
        let h = client_reply.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
        if let Some(mw) = self.max_width.filter(|&v| v > 0) {
            if w > mw {
                return true;
            }
        }
        if let Some(mh) = self.max_height.filter(|&v| v > 0) {
            if h > mh {
                return true;
            }
        }
        if let Some(want_fmt) = self.format {
            let got_fmt = client_reply.get("format").and_then(Value::as_str);
            if got_fmt != Some(want_fmt.as_str()) {
                return true;
            }
        }
        false
    }
}

/// Maximum pixel count permitted before decoding an untrusted image (20 megapixels).
pub const MAX_DECODE_PIXELS: u64 = 20_000_000;

/// Decode an image after verifying its header dimensions do not exceed [`MAX_DECODE_PIXELS`].
pub fn decode_image_bounded(raw: &[u8]) -> Result<image::DynamicImage, ApiError> {
    let reader = image::ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .map_err(|e| ApiError::internal(format!("failed to inspect image header: {e}")))?;
    if let Ok((w, h)) = reader.into_dimensions() {
        let pixels = (w as u64).saturating_mul(h as u64);
        if pixels > MAX_DECODE_PIXELS {
            return Err(ApiError::bad_request(format!(
                "image dimensions {w}x{h} ({pixels} px) exceed maximum allowed {MAX_DECODE_PIXELS} px"
            )));
        }
    }
    image::load_from_memory(raw)
        .map_err(|e| ApiError::internal(format!("failed to decode image: {e}")))
}
/// Apply gateway-side crop / grayscale / resize / overlays / compression to a client screenshot reply.
/// If no post-processing is needed, returns the client reply untouched (zero overhead).
pub fn postprocess_reply(reply: Value, opts: &ScreenshotOptions) -> Result<Value, ApiError> {
    postprocess_reply_with_marks(reply, opts, None)
}

/// Same as [`postprocess_reply`], optionally drawing numbered Set-of-Marks boxes from `marks`
/// (whose coordinates are in the pre-resize cropped image space).
pub fn postprocess_reply_with_marks(
    mut reply: Value,
    opts: &ScreenshotOptions,
    marks: Option<&[crate::ocr::OcrMark]>,
) -> Result<Value, ApiError> {
    if reply.get("type").and_then(Value::as_str) != Some("screenshot") {
        return Ok(reply);
    }
    if !opts.needs_postprocess(&reply) && marks.is_none() {
        return Ok(reply);
    }
    let data_b64 = reply
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::internal("screenshot reply missing data"))?;
    let raw = STANDARD
        .decode(data_b64)
        .map_err(|e| ApiError::internal(format!("invalid base64 from client: {e}")))?;
    let mut img = decode_image_bounded(&raw)?;

    if let Some(c) = opts.crop {
        let iw = img.width();
        let ih = img.height();
        if c.x >= iw || c.y >= ih {
            return Err(ApiError::bad_request(format!(
                "crop origin ({}, {}) is outside image bounds ({iw}x{ih})",
                c.x, c.y
            )));
        }
        let cw = c.width.min(iw - c.x);
        let ch = c.height.min(ih - c.y);
        img = img.crop_imm(c.x, c.y, cw, ch);
    }

    let pre_resize_w = img.width().max(1);
    let pre_resize_h = img.height().max(1);

    if opts.grayscale {
        img = img.grayscale();
    }

    let (w, h) = (img.width(), img.height());
    let (target_w, target_h) = fit_dimensions(
        w,
        h,
        opts.max_width.filter(|&v| v > 0),
        opts.max_height.filter(|&v| v > 0),
    );
    if (target_w, target_h) != (w, h) {
        img = img.resize_exact(target_w, target_h, FilterType::Triangle);
    }

    if opts.grid || marks.is_some_and(|m| !m.is_empty()) {
        let mut rgba = img.to_rgba8();
        if opts.grid {
            let (cols, rows) = opts.effective_grid_dims();
            draw_coordinate_grid(&mut rgba, cols, rows);
            reply["grid"] = json!({
                "cols": cols,
                "rows": rows,
                "cell_width": pre_resize_w as f64 / cols as f64,
                "cell_height": pre_resize_h as f64 / rows as f64,
            });
        }
        if let Some(m) = marks {
            if !m.is_empty() {
                let sx = rgba.width() as f64 / pre_resize_w as f64;
                let sy = rgba.height() as f64 / pre_resize_h as f64;
                draw_ocr_marks(&mut rgba, m, sx, sy);
            }
        }
        img = image::DynamicImage::ImageRgba8(rgba);
    }

    let out_fmt = opts
        .format
        .or_else(|| reply.get("format").and_then(Value::as_str).and_then(ImageFormatKind::parse))
        .unwrap_or(ImageFormatKind::Jpeg);

    let mut out_bytes = Vec::new();
    match out_fmt {
        ImageFormatKind::Jpeg => {
            let rgb = img.to_rgb8();
            let quality = opts.quality.unwrap_or(65);
            let mut enc = JpegEncoder::new_with_quality(&mut out_bytes, quality);
            enc.encode_image(&rgb)
                .map_err(|e| ApiError::internal(format!("JPEG encode failed: {e}")))?;
        }
        ImageFormatKind::Png => {
            let rgba = img.to_rgba8();
            let enc = PngEncoder::new(&mut out_bytes);
            enc.write_image(&rgba, rgba.width(), rgba.height(), ColorType::Rgba8.into())
                .map_err(|e| ApiError::internal(format!("PNG encode failed: {e}")))?;
        }
        ImageFormatKind::Webp => {
            let rgba = img.to_rgba8();
            let enc = WebPEncoder::new_lossless(Cursor::new(&mut out_bytes));
            enc.write_image(&rgba, rgba.width(), rgba.height(), ColorType::Rgba8.into())
                .map_err(|e| ApiError::internal(format!("WebP encode failed: {e}")))?;
        }
    }

    reply["format"] = json!(out_fmt.as_str());
    reply["width"] = json!(img.width());
    reply["height"] = json!(img.height());
    reply["bytes"] = json!(out_bytes.len());
    reply["data"] = json!(STANDARD.encode(&out_bytes));
    Ok(reply)
}

/// Compute aspect-ratio-preserving dimensions fitting inside optional `(max_w, max_h)` without upscaling.
pub fn fit_dimensions(w: u32, h: u32, max_w: Option<u32>, max_h: Option<u32>) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w, h);
    }
    let mut scale = 1.0_f64;
    if let Some(mw) = max_w {
        if w > mw {
            scale = scale.min(mw as f64 / w as f64);
        }
    }
    if let Some(mh) = max_h {
        if h > mh {
            scale = scale.min(mh as f64 / h as f64);
        }
    }
    if scale >= 1.0 {
        return (w, h);
    }
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    (nw, nh)
}

/// Compute percentage of mean absolute luminance difference (0.0..=100.0) between two base64
/// images by comparing fast 160x90 grayscale thumbnails. Used by `wait_for_screen_change`.
pub fn frame_diff_percent(a_b64: &str, b_b64: &str) -> Result<f64, ApiError> {
    if a_b64 == b_b64 {
        return Ok(0.0);
    }
    let a_raw = STANDARD
        .decode(a_b64)
        .map_err(|e| ApiError::internal(format!("diff base64 a: {e}")))?;
    let b_raw = STANDARD
        .decode(b_b64)
        .map_err(|e| ApiError::internal(format!("diff base64 b: {e}")))?;
    let a_img = decode_image_bounded(&a_raw)?
        .resize_exact(160, 90, FilterType::Nearest)
        .to_luma8();
    let b_img = decode_image_bounded(&b_raw)?
        .resize_exact(160, 90, FilterType::Nearest)
        .to_luma8();
    let sum: u64 = a_img
        .as_raw()
        .iter()
        .zip(b_img.as_raw().iter())
        .map(|(&x, &y)| x.abs_diff(y) as u64)
        .sum();
    let pixels = (160 * 90) as f64;
    Ok((sum as f64 / (pixels * 255.0)) * 100.0)
}

/// Thumbnail dimensions for cheap 32x18 grayscale change/settle detection.
pub const SIG_WIDTH: u32 = 32;
pub const SIG_HEIGHT: u32 = 18;

/// Compute a compact 32x18 grayscale signature (576 bytes) from a base64-encoded image.
pub fn signature_32x18(b64_img: &str) -> Result<Vec<u8>, ApiError> {
    let raw = STANDARD
        .decode(b64_img)
        .map_err(|e| ApiError::internal(format!("sig base64: {e}")))?;
    let img = decode_image_bounded(&raw)?
        .resize_exact(SIG_WIDTH, SIG_HEIGHT, FilterType::Nearest)
        .to_luma8();
    Ok(img.into_raw())
}

/// Largest per-cell absolute luminance delta (0..=255) between two 32x18 signatures.
/// Catches small popups, menus, or cursor carets that whole-frame averages dilute.
pub fn max_cell_diff(a: &[u8], b: &[u8]) -> u8 {
    if a.len() != b.len() {
        return 255;
    }
    a.iter().zip(b.iter()).map(|(&x, &y)| x.abs_diff(y)).max().unwrap_or(0)
}

/// True when a 32x18 signature is predominantly uniform (mid-paint white/dark viewport):
/// uses a histogram sliding window of width 13 (`±6` luma around any center) and returns true
/// when at least 60% of cells fall inside that band. This catches unpainted browser viewports
/// even when OS taskbars or window titlebars are visible.
pub fn is_blank_signature(sig: &[u8]) -> bool {
    if sig.is_empty() {
        return true;
    }
    let mut hist = [0usize; 256];
    for &v in sig {
        hist[v as usize] += 1;
    }
    let threshold = (sig.len() * 60).div_ceil(100);
    let mut window: usize = hist[..=12].iter().sum();
    if window >= threshold {
        return true;
    }
    for hi in 13..256 {
        window = window + hist[hi] - hist[hi - 13];
        if window >= threshold {
            return true;
        }
    }
    false
}

/// Timing preset for [`SettleDetector`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettlePreset {
    #[default]
    Default,
    Fast,
    Page,
}

impl SettlePreset {
    pub fn parse(s: &str) -> Result<Self, ApiError> {
        match s {
            "default" => Ok(Self::Default),
            "fast" => Ok(Self::Fast),
            "page" => Ok(Self::Page),
            other => Err(ApiError::bad_request(format!(
                "invalid settle_preset \"{other}\"; allowed: default, fast, page"
            ))),
        }
    }
}

/// Decides when the remote screen has visually settled after an action:
/// waits at least `min_wait`, holds until consecutive frames differ by `< change_threshold`
/// for `quiet_window` (or `blank_window` if the frame is blank/uniform), and caps at `max_wait`.
#[derive(Clone, Debug)]
pub struct SettleDetector {
    pub min_wait: Duration,
    pub max_wait: Duration,
    pub quiet_window: Duration,
    pub blank_window: Duration,
    pub change_threshold: u8,
    last_sig: Option<Vec<u8>>,
    stable_since: Option<Duration>,
    saw_change: bool,
    observations: u32,
}

impl SettleDetector {
    pub fn new(max_wait: Duration) -> Self {
        Self::with_preset(max_wait, SettlePreset::Default)
    }

    pub fn with_preset(max_wait: Duration, preset: SettlePreset) -> Self {
        let max_wait = max_wait.clamp(Duration::from_millis(100), Duration::from_secs(30));
        let (min_ms, quiet_ms, blank_ms) = match preset {
            SettlePreset::Default => (80, 200, 800),
            SettlePreset::Fast => (50, 60, 400),
            SettlePreset::Page => (150, 300, 1500),
        };
        Self {
            min_wait: Duration::from_millis(min_ms).min(max_wait),
            max_wait,
            quiet_window: Duration::from_millis(quiet_ms).min(max_wait),
            blank_window: Duration::from_millis(blank_ms).min(max_wait),
            change_threshold: 12,
            last_sig: None,
            stable_since: None,
            saw_change: false,
            observations: 0,
        }
    }

    /// Observe a frame signature at `elapsed` since the action. Returns `true` when settled.
    pub fn observe(&mut self, elapsed: Duration, sig: &[u8]) -> bool {
        self.observations = self.observations.saturating_add(1);
        if elapsed >= self.max_wait {
            return true;
        }
        let changed = match &self.last_sig {
            None => true,
            Some(prev) => {
                let c = max_cell_diff(prev, sig) >= self.change_threshold;
                if c {
                    self.saw_change = true;
                }
                c
            }
        };
        if changed {
            self.last_sig = Some(sig.to_vec());
            self.stable_since = Some(elapsed);
            return false;
        }
        if elapsed < self.min_wait {
            return false;
        }
        let needed = if is_blank_signature(sig) {
            self.blank_window
        } else {
            self.quiet_window
        };
        self.stable_since
            .map(|since| elapsed.saturating_sub(since) >= needed)
            .unwrap_or(false)
    }

    /// Classify how the settle loop finished for content-free step tracing.
    pub fn outcome(&self, elapsed: Duration) -> crate::step_trace::SettleOutcome {
        if elapsed >= self.max_wait {
            crate::step_trace::SettleOutcome::Timeout
        } else if self.saw_change {
            crate::step_trace::SettleOutcome::Changed
        } else {
            crate::step_trace::SettleOutcome::Stillness
        }
    }
}

/// Resolve a grid cell label like `"C4"` (1-based row, A-based column) to native center pixels.
pub fn parse_grid_cell(
    cell: &str,
    native_w: u32,
    native_h: u32,
    cols: u32,
    rows: u32,
) -> Result<(i64, i64), ApiError> {
    let s = cell.trim().to_ascii_uppercase();
    let mut chars = s.chars();
    let col_ch = chars
        .next()
        .filter(|c| c.is_ascii_uppercase())
        .ok_or_else(|| ApiError::bad_request(format!("invalid grid cell \"{cell}\"; expected e.g. A1")))?;
    let col = (col_ch as u8 - b'A') as u32;
    let row_str: String = chars.collect();
    let row_1: u32 = row_str
        .parse()
        .map_err(|_| ApiError::bad_request(format!("invalid grid cell \"{cell}\"; expected e.g. A1")))?;
    if col >= cols || row_1 == 0 || row_1 > rows {
        return Err(ApiError::bad_request(format!(
            "grid cell \"{cell}\" is outside {cols}x{rows} grid"
        )));
    }
    let row = row_1 - 1;
    let cx = (((col as f64 + 0.5) / cols as f64) * native_w as f64).round() as i64;
    let cy = (((row as f64 + 0.5) / rows as f64) * native_h as f64).round() as i64;
    Ok((
        cx.clamp(0, native_w.saturating_sub(1) as i64),
        cy.clamp(0, native_h.saturating_sub(1) as i64),
    ))
}

/// Draw a semi-transparent labeled coordinate grid (`A1`, `B1`, ...) onto `img`.
pub fn draw_coordinate_grid(img: &mut image::RgbaImage, cols: u32, rows: u32) {
    let (w, h) = (img.width(), img.height());
    if w < 16 || h < 16 || cols < 2 || rows < 2 {
        return;
    }
    let line_color = [0u8, 220, 255, 140];
    for c in 1..cols {
        let x = ((c as f64 / cols as f64) * w as f64).round() as u32;
        if x < w {
            for y in 0..h {
                blend_pixel(img, x, y, line_color);
            }
        }
    }
    for r in 1..rows {
        let y = ((r as f64 / rows as f64) * h as f64).round() as u32;
        if y < h {
            for x in 0..w {
                blend_pixel(img, x, y, line_color);
            }
        }
    }
    for r in 0..rows {
        let y0 = ((r as f64 / rows as f64) * h as f64).round() as u32;
        for c in 0..cols {
            let x0 = ((c as f64 / cols as f64) * w as f64).round() as u32;
            let col_ch = (b'A' + (c as u8 % 26)) as char;
            let label = format!("{col_ch}{}", r + 1);
            draw_badge(img, x0.saturating_add(3), y0.saturating_add(3), &label, [15, 23, 42, 195], [255, 255, 255, 255]);
        }
    }
}

/// Draw numbered Set-of-Marks bounding boxes and pill badges (`1`, `2`, ...) onto `img`.
pub fn draw_ocr_marks(
    img: &mut image::RgbaImage,
    marks: &[crate::ocr::OcrMark],
    scale_x: f64,
    scale_y: f64,
) {
    let (w, h) = (img.width(), img.height());
    if w < 8 || h < 8 {
        return;
    }
    let border = [255u8, 64, 64, 225];
    for m in marks {
        let x0 = ((m.x as f64 * scale_x).round() as u32).min(w.saturating_sub(1));
        let y0 = ((m.y as f64 * scale_y).round() as u32).min(h.saturating_sub(1));
        let x1 = (((m.x + m.width) as f64 * scale_x).round() as u32).min(w.saturating_sub(1));
        let y1 = (((m.y + m.height) as f64 * scale_y).round() as u32).min(h.saturating_sub(1));
        draw_rect_outline(img, x0, y0, x1, y1, border);
        let label = m.id.to_string();
        let bx = x0;
        let by = y0.saturating_sub(11);
        draw_badge(img, bx, by, &label, [220, 38, 38, 235], [255, 255, 255, 255]);
    }
}

fn blend_pixel(img: &mut image::RgbaImage, x: u32, y: u32, src: [u8; 4]) {
    if x >= img.width() || y >= img.height() {
        return;
    }
    let dst = img.get_pixel_mut(x, y);
    let a = src[3] as f32 / 255.0;
    let inv = 1.0 - a;
    dst[0] = (src[0] as f32 * a + dst[0] as f32 * inv).round() as u8;
    dst[1] = (src[1] as f32 * a + dst[1] as f32 * inv).round() as u8;
    dst[2] = (src[2] as f32 * a + dst[2] as f32 * inv).round() as u8;
    dst[3] = 255;
}

fn draw_rect_outline(img: &mut image::RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32, color: [u8; 4]) {
    for x in x0..=x1 {
        blend_pixel(img, x, y0, color);
        blend_pixel(img, x, y1, color);
    }
    for y in y0..=y1 {
        blend_pixel(img, x0, y, color);
        blend_pixel(img, x1, y, color);
    }
}

fn draw_badge(
    img: &mut image::RgbaImage,
    x: u32,
    y: u32,
    text: &str,
    bg: [u8; 4],
    fg: [u8; 4],
) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return;
    }
    let bw = (chars.len() as u32) * 6 + 3;
    let bh = 11u32;
    for dy in 0..bh {
        for dx in 0..bw {
            blend_pixel(img, x.saturating_add(dx), y.saturating_add(dy), bg);
        }
    }
    for (idx, ch) in chars.iter().enumerate() {
        let glyph = glyph_5x7(*ch);
        let gx = x.saturating_add(2 + (idx as u32) * 6);
        let gy = y.saturating_add(2);
        for (row_i, bits) in glyph.iter().enumerate() {
            for col_i in 0..5u32 {
                if (bits & (1 << (4 - col_i))) != 0 {
                    blend_pixel(img, gx + col_i, gy + row_i as u32, fg);
                }
            }
        }
    }
}

/// Minimal 5x7 bitmap font for `0-9` and `A-Z` (each byte's low 5 bits = one row).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage};

    fn sample_png_b64(w: u32, h: u32) -> String {
        let mut img = RgbaImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        let mut buf = Vec::new();
        let dyn_img = DynamicImage::ImageRgba8(img);
        dyn_img.write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png).unwrap();
        STANDARD.encode(buf)
    }

    #[test]
    fn fit_dimensions_preserves_aspect_and_never_upscales() {
        assert_eq!(fit_dimensions(1920, 1080, Some(1280), None), (1280, 720));
        assert_eq!(fit_dimensions(1920, 1080, None, Some(540)), (960, 540));
        assert_eq!(fit_dimensions(1920, 1080, Some(1280), Some(540)), (960, 540));
        assert_eq!(fit_dimensions(640, 480, Some(1280), Some(1080)), (640, 480));
    }

    #[test]
    fn crop_resize_and_jpeg_quality_work() {
        let reply = json!({
            "type": "screenshot",
            "format": "png",
            "width": 200,
            "height": 100,
            "age_ms": 12,
            "data": sample_png_b64(200, 100),
        });
        let opts = ScreenshotOptions::from_json(&json!({
            "crop": {"x": 20, "y": 10, "width": 100, "height": 50},
            "max_width": 50,
            "format": "jpeg",
            "quality": 60,
            "grayscale": true
        }))
        .unwrap();
        let out = postprocess_reply(reply, &opts).unwrap();
        assert_eq!(out["format"], "jpeg");
        assert_eq!(out["width"], 50);
        assert_eq!(out["height"], 25);
        assert!(out["bytes"].as_u64().unwrap() > 0);
        let decoded = STANDARD.decode(out["data"].as_str().unwrap()).unwrap();
        let img = image::load_from_memory(&decoded).unwrap();
        assert_eq!((img.width(), img.height()), (50, 25));
    }

    #[test]
    fn webp_encoding_works() {
        let reply = json!({
            "type": "screenshot",
            "format": "png",
            "width": 32,
            "height": 32,
            "age_ms": 0,
            "data": sample_png_b64(32, 32),
        });
        let opts = ScreenshotOptions::from_json(&json!({"format": "webp"})).unwrap();
        let out = postprocess_reply(reply, &opts).unwrap();
        assert_eq!(out["format"], "webp");
        let decoded = STANDARD.decode(out["data"].as_str().unwrap()).unwrap();
        assert_eq!(&decoded[0..4], b"RIFF");
        assert_eq!(&decoded[8..12], b"WEBP");
    }

    #[test]
    fn invalid_options_rejected() {
        assert!(ScreenshotOptions::from_json(&json!({"format": "gif"})).is_err());
        assert!(ScreenshotOptions::from_json(&json!({"quality": 0})).is_err());
        assert!(ScreenshotOptions::from_json(&json!({"quality": 101})).is_err());
        assert!(ScreenshotOptions::from_json(&json!({"crop": {"x": 0, "y": 0, "width": 0, "height": 10}})).is_err());
    }

    #[test]
    fn signature_max_cell_diff_blank_and_settle_detector() {
        let black = vec![0u8; (SIG_WIDTH * SIG_HEIGHT) as usize];
        assert!(is_blank_signature(&black));
        // Unpainted white viewport with a dark bottom taskbar (~11% of cells) is still blank.
        let mut blank_with_taskbar = vec![250u8; (SIG_WIDTH * SIG_HEIGHT) as usize];
        for cell in blank_with_taskbar.iter_mut().take(64) {
            *cell = 20;
        }
        assert!(is_blank_signature(&blank_with_taskbar));

        // A textured screen with spread luminance values is NOT blank.
        let textured: Vec<u8> = (0..(SIG_WIDTH * SIG_HEIGHT) as usize)
            .map(|i| ((i * 37) % 256) as u8)
            .collect();
        assert!(!is_blank_signature(&textured));

        let mut popup = black.clone();
        popup[42] = 200; // tiny 1-cell popup
        assert_eq!(max_cell_diff(&black, &popup), 200);

        let mut det = SettleDetector::new(Duration::from_millis(2000));
        det.min_wait = Duration::from_millis(100);
        det.quiet_window = Duration::from_millis(200);
        det.blank_window = Duration::from_millis(600);

        // Blank frame holds for blank_window (600ms), not quiet_window (200ms).
        assert!(!det.observe(Duration::from_millis(0), &blank_with_taskbar));
        assert!(!det.observe(Duration::from_millis(300), &blank_with_taskbar));
        assert!(det.observe(Duration::from_millis(650), &blank_with_taskbar));

        // Non-blank frame settles after quiet_window (200ms).
        let mut det2 = SettleDetector::new(Duration::from_millis(2000));
        det2.min_wait = Duration::from_millis(100);
        det2.quiet_window = Duration::from_millis(200);
        assert!(!det2.observe(Duration::from_millis(0), &textured));
        assert!(!det2.observe(Duration::from_millis(150), &textured));
        assert!(det2.observe(Duration::from_millis(220), &textured));
    }
}
