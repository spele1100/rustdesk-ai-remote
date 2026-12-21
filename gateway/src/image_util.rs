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
        Ok(opts)
    }

    /// Build a cache key for a given monotonic frame generation.
    pub fn cache_key(&self, frame_gen: u64) -> ScreenshotCacheKey {
        ScreenshotCacheKey {
            frame_gen,
            max_width: self.max_width,
            max_height: self.max_height,
            format: self.format,
            quality: self.quality,
            crop: self.crop,
            grayscale: self.grayscale,
        }
    }

    /// Build the WebSocket command sent to `headless-client`.
    /// When `crop` is set, request the unscaled PNG so crop coordinates match the full remote
    /// screen cleanly before any resize/compression.
    pub fn to_client_command(&self) -> Value {
        let mut cmd = json!({"type": "screenshot"});
        if self.crop.is_some() {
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
        if self.crop.is_some() || self.grayscale || self.quality.is_some() {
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

/// Apply gateway-side crop / grayscale / resize / compression to a client screenshot reply.
/// If no post-processing is needed, returns the client reply untouched (zero overhead).
pub fn postprocess_reply(mut reply: Value, opts: &ScreenshotOptions) -> Result<Value, ApiError> {
    if reply.get("type").and_then(Value::as_str) != Some("screenshot") {
        return Ok(reply);
    }
    if !opts.needs_postprocess(&reply) {
        return Ok(reply);
    }
    let data_b64 = reply
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::internal("screenshot reply missing data"))?;
    let raw = STANDARD
        .decode(data_b64)
        .map_err(|e| ApiError::internal(format!("invalid base64 from client: {e}")))?;
    let mut img = image::load_from_memory(&raw)
        .map_err(|e| ApiError::internal(format!("failed to decode client screenshot: {e}")))?;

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

    let out_fmt = opts
        .format
        .or_else(|| reply.get("format").and_then(Value::as_str).and_then(ImageFormatKind::parse))
        .unwrap_or(ImageFormatKind::Jpeg);

    let mut out_bytes = Vec::new();
    match out_fmt {
        ImageFormatKind::Jpeg => {
            let rgb = img.to_rgb8();
            let quality = opts.quality.unwrap_or(80);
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
    let a_img = image::load_from_memory(&a_raw)
        .map_err(|e| ApiError::internal(format!("diff decode a: {e}")))?
        .resize_exact(160, 90, FilterType::Nearest)
        .to_luma8();
    let b_img = image::load_from_memory(&b_raw)
        .map_err(|e| ApiError::internal(format!("diff decode b: {e}")))?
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
    let img = image::load_from_memory(&raw)
        .map_err(|e| ApiError::internal(format!("sig decode: {e}")))?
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

/// True when a 32x18 signature is essentially uniform (solid white/black mid-paint frame).
pub fn is_blank_signature(sig: &[u8]) -> bool {
    if sig.is_empty() {
        return true;
    }
    let min = *sig.iter().min().unwrap_or(&0);
    let max = *sig.iter().max().unwrap_or(&0);
    max.saturating_sub(min) <= 6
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
}

impl SettleDetector {
    pub fn new(max_wait: Duration) -> Self {
        let max_wait = max_wait.clamp(Duration::from_millis(100), Duration::from_secs(30));
        Self {
            min_wait: Duration::from_millis(80).min(max_wait),
            max_wait,
            quiet_window: Duration::from_millis(200).min(max_wait),
            blank_window: Duration::from_millis(800).min(max_wait),
            change_threshold: 12,
            last_sig: None,
            stable_since: None,
        }
    }

    /// Observe a frame signature at `elapsed` since the action. Returns `true` when settled.
    pub fn observe(&mut self, elapsed: Duration, sig: &[u8]) -> bool {
        if elapsed >= self.max_wait {
            return true;
        }
        let changed = match &self.last_sig {
            None => true,
            Some(prev) => max_cell_diff(prev, sig) >= self.change_threshold,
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
        let mut popup = black.clone();
        popup[42] = 200; // tiny 1-cell popup
        assert!(!is_blank_signature(&popup));
        assert_eq!(max_cell_diff(&black, &popup), 200);

        let mut det = SettleDetector::new(Duration::from_millis(2000));
        det.min_wait = Duration::from_millis(100);
        det.quiet_window = Duration::from_millis(200);
        det.blank_window = Duration::from_millis(600);

        // Blank frame holds for blank_window (600ms), not quiet_window (200ms).
        assert!(!det.observe(Duration::from_millis(0), &black));
        assert!(!det.observe(Duration::from_millis(300), &black));
        assert!(det.observe(Duration::from_millis(650), &black));

        // Non-blank frame settles after quiet_window (200ms).
        let mut det2 = SettleDetector::new(Duration::from_millis(2000));
        det2.min_wait = Duration::from_millis(100);
        det2.quiet_window = Duration::from_millis(200);
        assert!(!det2.observe(Duration::from_millis(0), &popup));
        assert!(!det2.observe(Duration::from_millis(150), &popup));
        assert!(det2.observe(Duration::from_millis(220), &popup));
    }
}
