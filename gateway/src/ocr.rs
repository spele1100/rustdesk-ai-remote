//! OCR text extraction and fuzzy UI label ranking.
//!
//! Uses system `tesseract` (`tesseract - stdout --psm 6 tsv`) or a custom command specified via
//! `RDMCP_OCR_CMD` (which receives PNG bytes on stdin and writes Tesseract TSV on stdout).
//! Keeps `rd-mcp` free of heavy C++ OCR build dependencies while enabling `find_text`,
//! `click_text`, and numbered Set-of-Marks (`ocr_marks`) overlays.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::error::ApiError;

/// Single-flight OCR concurrency gate so overlapping local OCR calls fail fast with HTTP 503
/// instead of queueing unboundedly and saturating CPU.
static OCR_CONCURRENCY: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));

/// A single detected text box in native image coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrBox {
    pub text: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub confidence: f32,
}

impl OcrBox {
    pub fn center(&self) -> (u32, u32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }
}

/// A numbered Set-of-Marks target stored per-session for `click_mark`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrMark {
    pub id: u32,
    pub text: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub center_x: u32,
    pub center_y: u32,
}

/// A ranked OCR match returned by `find_text` / `click_text`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RankedTextMatch {
    pub text: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub center_x: u32,
    pub center_y: u32,
    pub score: u32,
    pub confidence: f32,
}

/// Normalize text for fuzzy UI label matching (lowercase, expand `&` to ` and `, collapse
/// whitespace, trim outer punctuation).
pub fn normalize_label(s: &str) -> String {
    let trimmed = s
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace() && c != '&');
    let mut out = String::with_capacity(trimmed.len() + 4);
    let mut prev_space = false;
    for ch in trimmed.chars() {
        if ch == '&' {
            if !out.is_empty() && !prev_space {
                out.push(' ');
            }
            out.push_str("and ");
            prev_space = true;
        } else if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// True when more than one visible OCR box normalizes identically to `query`.
pub fn has_duplicate_normalized_label(query: &str, boxes: &[OcrBox]) -> bool {
    let q = normalize_label(query);
    if q.is_empty() {
        return false;
    }
    boxes.iter().filter(|b| normalize_label(&b.text) == q).count() > 1
}

/// True when `a` and `b` are within Levenshtein edit distance 1 (insert, delete, or substitute).
pub fn one_edit(a: &str, b: &str) -> bool {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    let (la, lb) = (ca.len(), cb.len());
    if la.abs_diff(lb) > 1 {
        return false;
    }
    if la == lb {
        return ca.iter().zip(&cb).filter(|(x, y)| x != y).count() <= 1;
    }
    let (short, long) = if la < lb { (&ca, &cb) } else { (&cb, &ca) };
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else {
            edits += 1;
            if edits > 1 {
                return false;
            }
            j += 1;
        }
    }
    true
}

/// Fuzzy UI label match score (0..=100).
pub fn score_label(query: &str, candidate: &str, case_sensitive: bool) -> u32 {
    if case_sensitive {
        let q = query.trim();
        let c = candidate.trim();
        if q.is_empty() || c.is_empty() {
            return 0;
        }
        if c == q {
            return 100;
        }
        if c.starts_with(q) {
            return 85;
        }
        if c.contains(q) {
            return 72;
        }
        return 0;
    }

    let q = normalize_label(query);
    let c = normalize_label(candidate);
    if q.is_empty() || c.is_empty() {
        return 0;
    }
    if c == q {
        return 100;
    }
    if c.starts_with(&q) {
        return 88;
    }
    if c.contains(&q) {
        // Favor tighter matches where the candidate isn't a whole paragraph.
        let len_ratio = (q.len() as f32 / c.len().max(1) as f32).clamp(0.1, 1.0);
        return (68.0 + len_ratio * 16.0).round() as u32;
    }
    if q.len() >= 3 && c.len() >= 3 && one_edit(&q, &c) {
        return 76;
    }

    let q_tokens: Vec<&str> = q.split_whitespace().collect();
    let c_tokens: Vec<&str> = c.split_whitespace().collect();
    if q_tokens.is_empty() || c_tokens.is_empty() {
        return 0;
    }

    let mut matched_exact = 0usize;
    let mut matched_fuzzy = 0usize;
    for qt in &q_tokens {
        if c_tokens.iter().any(|ct| ct == qt) {
            matched_exact += 1;
        } else if qt.len() >= 3
            && c_tokens
                .iter()
                .any(|ct| ct.starts_with(qt) || (ct.len() >= 3 && one_edit(qt, ct)))
        {
            matched_fuzzy += 1;
        }
    }
    let total = matched_exact + matched_fuzzy;
    if total == 0 {
        return 0;
    }
    let coverage = total as f32 / q_tokens.len() as f32;
    let exact_bonus = (matched_exact as f32 / q_tokens.len() as f32) * 14.0;
    let base = coverage * 58.0 + exact_bonus;
    // Slight penalty if candidate has many extra unrelated tokens.
    let extra = c_tokens.len().saturating_sub(q_tokens.len()) as f32;
    (base - extra.min(6.0) * 2.0).clamp(0.0, 82.0).round() as u32
}

/// Rank OCR boxes against `query`, returning matches with `score >= min_score` sorted best-first.
pub fn rank_boxes(
    query: &str,
    boxes: &[OcrBox],
    min_score: u32,
    case_sensitive: bool,
    max_results: usize,
) -> Vec<RankedTextMatch> {
    let mut scored: Vec<RankedTextMatch> = boxes
        .iter()
        .filter_map(|b| {
            let s = score_label(query, &b.text, case_sensitive);
            if s < min_score {
                return None;
            }
            let (cx, cy) = b.center();
            Some(RankedTextMatch {
                text: b.text.clone(),
                x: b.x,
                y: b.y,
                width: b.width,
                height: b.height,
                center_x: cx,
                center_y: cy,
                score: s,
                confidence: b.confidence,
            })
        })
        .collect();

    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.text.len().cmp(&b.text.len()))
            .then_with(|| a.y.cmp(&b.y))
            .then_with(|| a.x.cmp(&b.x))
    });
    if max_results > 0 && scored.len() > max_results {
        scored.truncate(max_results);
    }
    scored
}

/// Parse Tesseract TSV output into word boxes plus merged line/phrase boxes so both single words
/// ("Allow") and multi-word UI buttons ("Sign In") can be matched cleanly.
pub fn parse_tesseract_tsv(tsv: &str) -> Vec<OcrBox> {
    let mut words = Vec::new();
    let mut lines: BTreeMap<(i32, i32, i32, i32), Vec<OcrBox>> = BTreeMap::new();

    for (idx, line) in tsv.lines().enumerate() {
        if idx == 0 && line.starts_with("level\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let page: i32 = cols[1].parse().unwrap_or(0);
        let block: i32 = cols[2].parse().unwrap_or(0);
        let par: i32 = cols[3].parse().unwrap_or(0);
        let line_num: i32 = cols[4].parse().unwrap_or(0);
        let x: u32 = cols[6].parse().unwrap_or(0);
        let y: u32 = cols[7].parse().unwrap_or(0);
        let width: u32 = cols[8].parse().unwrap_or(0);
        let height: u32 = cols[9].parse().unwrap_or(0);
        let conf: f32 = cols[10].parse().unwrap_or(-1.0);
        if width == 0 || height == 0 || conf < 0.0 {
            continue;
        }
        let b = OcrBox {
            text: text.to_string(),
            x,
            y,
            width,
            height,
            confidence: conf,
        };
        lines.entry((page, block, par, line_num)).or_default().push(b.clone());
        words.push(b);
    }

    // Add merged line boxes for multi-word lines so queries like "Sign In" match as one box.
    let mut out = words;
    for (_, grp) in lines {
        if grp.len() < 2 {
            continue;
        }
        let min_x = grp.iter().map(|b| b.x).min().unwrap_or(0);
        let min_y = grp.iter().map(|b| b.y).min().unwrap_or(0);
        let max_x = grp.iter().map(|b| b.x.saturating_add(b.width)).max().unwrap_or(0);
        let max_y = grp.iter().map(|b| b.y.saturating_add(b.height)).max().unwrap_or(0);
        let avg_conf = grp.iter().map(|b| b.confidence).sum::<f32>() / grp.len() as f32;
        let joined = grp.iter().map(|b| b.text.as_str()).collect::<Vec<_>>().join(" ");
        out.push(OcrBox {
            text: joined,
            x: min_x,
            y: min_y,
            width: max_x.saturating_sub(min_x),
            height: max_y.saturating_sub(min_y),
            confidence: avg_conf,
        });
    }
    out
}

/// Build deduplicated numbered Set-of-Marks targets from OCR boxes (prefers merged lines when
/// available, capped at `max_marks` to keep visual overlays legible).
pub fn boxes_to_marks(boxes: &[OcrBox], max_marks: usize) -> Vec<OcrMark> {
    let mut sorted = boxes.to_vec();
    // Reading order: top-to-bottom, left-to-right.
    sorted.sort_by(|a, b| (a.y / 12).cmp(&(b.y / 12)).then_with(|| a.x.cmp(&b.x)));

    // Skip single words that are completely contained inside a wider multi-word box.
    let multi: Vec<&OcrBox> = sorted.iter().filter(|b| b.text.contains(' ')).collect();
    let mut marks = Vec::new();
    for b in &sorted {
        if !b.text.contains(' ') {
            let covered = multi.iter().any(|m| {
                b.x >= m.x
                    && b.y >= m.y
                    && b.x + b.width <= m.x + m.width
                    && b.y + b.height <= m.y + m.height
            });
            if covered {
                continue;
            }
        }
        let (cx, cy) = b.center();
        let id = (marks.len() + 1) as u32;
        marks.push(OcrMark {
            id,
            text: b.text.clone(),
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
            center_x: cx,
            center_y: cy,
        });
        if marks.len() >= max_marks {
            break;
        }
    }
    marks
}

/// Run OCR on PNG bytes using `RDMCP_OCR_CMD` (if set) or system `tesseract`.
/// Enforces bounded concurrency and returns HTTP 503 immediately when overloaded.
pub async fn run_ocr(png_bytes: &[u8]) -> Result<Vec<OcrBox>, ApiError> {
    let _permit = OCR_CONCURRENCY.try_acquire().map_err(|_| {
        ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "OCR backend busy; retry shortly",
        )
    })?;
    let mut cmd = if let Ok(custom) = std::env::var("RDMCP_OCR_CMD") {
        let trimmed = custom.trim();
        if trimmed.is_empty() {
            let mut c = Command::new("tesseract");
            c.args(["-", "stdout", "--psm", "6", "tsv"]);
            c
        } else {
            let mut parts = trimmed.split_whitespace();
            let bin = parts.next().unwrap();
            let mut c = Command::new(bin);
            c.args(parts);
            c
        }
    } else {
        let mut c = Command::new("tesseract");
        c.args(["-", "stdout", "--psm", "6", "tsv"]);
        c
    };

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError::upstream(
                "OCR backend unavailable: `tesseract` not found in PATH (install tesseract-ocr or set RDMCP_OCR_CMD)",
            )
        } else {
            ApiError::internal(format!("failed to start OCR backend: {e}"))
        }
    })?;

    let stdin_opt = child.stdin.take();
    let run_io = async move {
        let write_fut = async move {
            if let Some(mut stdin) = stdin_opt {
                let _ = stdin.write_all(png_bytes).await;
                let _ = stdin.shutdown().await;
            }
        };
        let ((), out_res) = tokio::join!(write_fut, child.wait_with_output());
        out_res
    };

    let output = tokio::time::timeout(std::time::Duration::from_secs(15), run_io)
        .await
        .map_err(|_| ApiError::upstream("OCR timed out after 15s"))?
        .map_err(|e| ApiError::internal(format!("OCR process failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ApiError::upstream(format!(
            "OCR exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    let tsv = String::from_utf8_lossy(&output.stdout);
    Ok(parse_tesseract_tsv(&tsv))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_one_edit_work() {
        assert_eq!(normalize_label("  Sign   In!  "), "sign in");
        assert_eq!(normalize_label("Save & Exit"), "save and exit");
        assert!(one_edit("submit", "submt"));
        assert!(one_edit("allow", "alow"));
        assert!(one_edit("cancel", "cancal"));
        assert!(!one_edit("cancel", "delete"));
    }

    #[test]
    fn score_label_prefers_exact_then_prefix_then_fuzzy() {
        let exact = score_label("Sign In", "Sign In", false);
        let prefix = score_label("Sign", "Sign In", false);
        let fuzzy = score_label("Sign In", "Sgn In", false);
        let unrelated = score_label("Sign In", "Delete Account", false);
        assert_eq!(exact, 100);
        assert!(prefix > fuzzy);
        assert!(fuzzy >= 40);
        assert_eq!(unrelated, 0);
    }

    #[test]
    fn parse_tsv_and_rank_finds_multiword_button() {
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                   5\t1\t1\t1\t1\t1\t100\t200\t40\t20\t96.0\tSign\n\
                   5\t1\t1\t1\t1\t2\t145\t200\t20\t20\t95.0\tIn\n\
                   5\t1\t2\t1\t1\t1\t300\t400\t60\t20\t92.0\tCancel\n";
        let boxes = parse_tesseract_tsv(tsv);
        let ranked = rank_boxes("sign in", &boxes, 40, false, 5);
        assert!(!ranked.is_empty());
        assert_eq!(ranked[0].text, "Sign In");
        assert_eq!(ranked[0].score, 100);
        assert_eq!((ranked[0].center_x, ranked[0].center_y), (132, 210));

        let marks = boxes_to_marks(&boxes, 50);
        // "Sign" and "In" are covered by "Sign In", so only 2 marks: "Sign In" and "Cancel".
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].text, "Sign In");
        assert_eq!(marks[1].text, "Cancel");
    }
}
