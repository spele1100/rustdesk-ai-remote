//! Self-update command (`rd-mcp --self-update`): checks GitHub Releases (or a custom URL) for
//! a newer release, verifies SHA-256 checksums, and atomically replaces the installed binaries.
//!
//! The default repository and optional base URL are baked in at compile time via `build.rs`:
//! - `RDMCP_UPDATE_REPO` (default: `hongkongkiwi-ai-lab/rustdesk-ai-remote`)
//! - `RDMCP_UPDATE_BASE_URL` (optional custom release mirror)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Compile-time default GitHub `owner/repo` baked in by `build.rs`.
pub const DEFAULT_UPDATE_REPO: &str = env!("RDMCP_UPDATE_REPO");
/// Optional compile-time custom release base URL baked in by `build.rs` (empty = GitHub API).
pub const DEFAULT_UPDATE_BASE_URL: &str = env!("RDMCP_UPDATE_BASE_URL");

#[derive(Clone, Debug)]
pub struct SelfUpdateOptions {
    /// GitHub `owner/repo` override (default: compile-time `RDMCP_UPDATE_REPO`).
    pub repo: String,
    /// Optional custom base URL (serves `latest.json` or GitHub-compatible `/releases/latest`).
    pub base_url: Option<String>,
    /// Target release tag (e.g. `v0.2.0`); `None` = latest release.
    pub target_version: Option<String>,
    /// Check only without downloading/installing.
    pub check_only: bool,
    /// Force update even when already up-to-date or installed under Homebrew Cellar.
    pub force: bool,
    /// Install directly from a local `.tar.gz` archive (offline / CI verification).
    pub from_archive: Option<PathBuf>,
    /// Override the destination installation directory (defaults to the running binary's dir).
    pub install_to: Option<PathBuf>,
}

impl Default for SelfUpdateOptions {
    fn default() -> Self {
        let base_url = (!DEFAULT_UPDATE_BASE_URL.trim().is_empty())
            .then(|| DEFAULT_UPDATE_BASE_URL.trim().to_string());
        Self {
            repo: DEFAULT_UPDATE_REPO.to_string(),
            base_url,
            target_version: None,
            check_only: false,
            force: false,
            from_archive: None,
            install_to: None,
        }
    }
}

/// Maximum accepted release archive size (256 MiB).
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;
/// Maximum accepted metadata / SHA256SUMS response size (1 MiB).
const MAX_META_BYTES: usize = 1024 * 1024;

/// Strict SemVer representation (`major.minor.patch[-prerelease]`) where prerelease < release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Option<String>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Validate a GitHub `owner/repo` string before interpolating into URLs.
pub fn validate_repo(repo: &str) -> Result<(), String> {
    let mut parts = repo.split('/');
    let Some(owner) = parts.next() else {
        return Err("update repo must be in owner/repo format".into());
    };
    let Some(name) = parts.next() else {
        return Err("update repo must be in owner/repo format".into());
    };
    if parts.next().is_some() || owner.is_empty() || name.is_empty() {
        return Err("update repo must be in owner/repo format".into());
    }
    let valid_part = |p: &str| {
        !p.starts_with('.')
            && !p.ends_with('.')
            && !p.contains("..")
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(name) {
        return Err(format!("invalid GitHub owner/repo '{repo}'"));
    }
    Ok(())
}

/// True when `url` is an allowlisted GitHub HTTPS download host (used for default GitHub mode).
pub fn is_allowed_github_url(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    h == "github.com"
        || h == "api.github.com"
        || h.ends_with(".github.com")
        || h == "githubusercontent.com"
        || h.ends_with(".githubusercontent.com")
}

/// Target triple string matching our release tarball naming convention.
pub fn current_target_triple() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    { "x86_64-unknown-linux-gnu" }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    { "aarch64-unknown-linux-gnu" }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    { "aarch64-apple-darwin" }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    { "x86_64-apple-darwin" }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
    )))]
    { "unknown" }
}

/// True if the running executable appears to be managed by Homebrew.
pub fn is_homebrew_managed(exe: &Path) -> bool {
    let s = exe.to_string_lossy();
    s.contains("/Cellar/") || s.contains("/homebrew/")
}

/// Parse a strict semver string (`"v0.2.1"` or `"0.2.1-rc.1"`) into [`SemVer`].
pub fn parse_semver(tag: &str) -> Option<SemVer> {
    let clean = tag.trim().trim_start_matches('v');
    let without_build = clean.split('+').next()?;
    let (main, pre) = match without_build.split_once('-') {
        Some((m, p)) if !p.is_empty() => (m, Some(p.to_string())),
        Some(_) => return None,
        None => (without_build, None),
    };
    let mut parts = main.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        prerelease: pre,
    })
}

/// True when `latest` is strictly newer than `current` under SemVer.
/// Returns `false` if either version cannot be parsed (preventing accidental downgrades).
pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// Parse a `SHA256SUMS` file and find the expected lowercase hex digest for `filename`.
pub fn find_checksum(sums: &str, filename: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let name = name.trim_start_matches('*').trim_start_matches("./");
        if name == filename && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Validate a release tag / target version string (no path traversal or URL injection).
pub fn validate_target_version(tag: &str) -> Result<(), String> {
    if tag.is_empty() || tag.len() > 64 {
        return Err("target version must be 1..=64 characters".into());
    }
    if tag.contains("..") || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')) {
        return Err(format!("invalid target version '{tag}'"));
    }
    Ok(())
}

/// Validate that a release asset filename is a single safe path component.
fn validate_asset_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("unsafe release asset filename '{name}'"));
    }
    Ok(())
}

/// Build the release metadata URL from options.
pub fn release_metadata_url(opts: &SelfUpdateOptions) -> String {
    if let Some(base) = opts.base_url.as_deref() {
        let base = base.trim_end_matches('/');
        match opts.target_version.as_deref() {
            Some(tag) => format!("{base}/releases/tags/{tag}"),
            None => format!("{base}/releases/latest"),
        }
    } else {
        match opts.target_version.as_deref() {
            Some(tag) => format!("https://api.github.com/repos/{}/releases/tags/{tag}", opts.repo),
            None => format!("https://api.github.com/repos/{}/releases/latest", opts.repo),
        }
    }
}

/// Run the self-update workflow and print human-readable status to `out`.
pub async fn run(opts: SelfUpdateOptions, out: &mut dyn std::io::Write) -> Result<(), String> {
    let install_dir = if let Some(dir) = opts.install_to.clone() {
        dir
    } else {
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate running executable: {e}"))?;
        if !opts.check_only && !opts.force && is_homebrew_managed(&exe) {
            return Err(format!(
                "rd-mcp appears to be managed by Homebrew ({}). Run `brew upgrade rd-mcp` instead, or pass `--self-update-force` to override.",
                exe.display()
            ));
        }
        exe.parent()
            .ok_or_else(|| "running executable has no parent directory".to_string())?
            .to_path_buf()
    };

    // Offline / CI install directly from a local tarball.
    if let Some(archive_path) = opts.from_archive.as_deref() {
        check_dir_writable(&install_dir)?;
        let bytes = fs::read(archive_path)
            .map_err(|e| format!("cannot read archive {}: {e}", archive_path.display()))?;
        if bytes.len() > MAX_ARCHIVE_BYTES {
            return Err(format!("archive exceeds {} byte limit", MAX_ARCHIVE_BYTES));
        }
        let installed = extract_and_install(
            &install_dir,
            archive_path.file_name().and_then(|n| n.to_str()).unwrap_or("archive.tar.gz"),
            &bytes,
            None,
            opts.force,
        )?;
        let _ = writeln!(
            out,
            "Installed {} from {} into {}",
            installed.join(", "),
            archive_path.display(),
            install_dir.display()
        );
        return Ok(());
    }

    if let Some(tag) = opts.target_version.as_deref() {
        validate_target_version(tag)?;
    }
    if let Some(base) = opts.base_url.as_deref() {
        let parsed = reqwest::Url::parse(base)
            .map_err(|e| format!("invalid --update-url: {e}"))?;
        let is_local = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]" | "::1"));
        if parsed.scheme() != "https" && !(parsed.scheme() == "http" && is_local) {
            return Err("refusing non-HTTPS --update-url (http:// is only allowed for loopback)".into());
        }
    }
    if opts.base_url.is_none() {
        validate_repo(&opts.repo)?;
    }

    let target = current_target_triple();
    if target == "unknown" {
        return Err("self-update is not supported on this OS/architecture".into());
    }

    let enforce_github_hosts = opts.base_url.is_none();
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        if enforce_github_hosts && !is_allowed_github_url(attempt.url()) {
            let bad = attempt.url().to_string();
            return attempt.error(format!("redirect to untrusted host/scheme rejected: {bad}"));
        }
        attempt.follow()
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(redirect_policy)
        .user_agent(format!("rd-mcp/{}", crate::VERSION))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let meta_url = release_metadata_url(&opts);
    let _ = writeln!(out, "Checking for updates from {meta_url}...");
    let resp = client
        .get(&meta_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("failed to fetch release metadata: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("release lookup failed with HTTP {} ({meta_url})", resp.status()));
    }
    let meta_bytes = read_capped_bytes(resp, MAX_META_BYTES)
        .await
        .map_err(|e| format!("release metadata rejected: {e}"))?;
    let release: Value = serde_json::from_slice(&meta_bytes)
        .map_err(|e| format!("invalid release JSON: {e}"))?;

    if !opts.force && opts.target_version.is_none() {
        if release.get("draft").and_then(Value::as_bool) == Some(true) {
            return Err("latest release is a draft; refusing to install (use --self-update-force to override)".into());
        }
        if release.get("prerelease").and_then(Value::as_bool) == Some(true) {
            return Err("latest release is a prerelease; pass --self-update-version or --self-update-force to install".into());
        }
    }

    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "release metadata missing tag_name".to_string())?;
    let latest_ver = tag.trim_start_matches('v');
    let current_ver = crate::VERSION;

    if !opts.force && !is_newer(current_ver, latest_ver) {
        let _ = writeln!(out, "rd-mcp {current_ver} is already up to date (latest: {latest_ver}).");
        return Ok(());
    }

    let expected_asset = format!("rd-mcp-{latest_ver}-{target}.tar.gz");
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "release metadata missing assets array".to_string())?;

    let asset = assets
        .iter()
        .find(|a| {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("");
            name == expected_asset || (name.starts_with("rd-mcp-") && name.ends_with(&format!("-{target}.tar.gz")))
        })
        .ok_or_else(|| format!("no release asset found for target {target} (expected {expected_asset})"))?;

    let asset_name = asset["name"].as_str().unwrap_or(&expected_asset).to_string();
    validate_asset_name(&asset_name)?;
    let download_url = asset["browser_download_url"]
        .as_str()
        .ok_or_else(|| "release asset missing browser_download_url".to_string())?;
    if enforce_github_hosts {
        let parsed = reqwest::Url::parse(download_url)
            .map_err(|e| format!("invalid download URL: {e}"))?;
        if !is_allowed_github_url(&parsed) {
            return Err(format!("refusing untrusted download URL: {download_url}"));
        }
    }
    if let Some(sz) = asset.get("size").and_then(Value::as_u64) {
        if sz > MAX_ARCHIVE_BYTES as u64 {
            return Err(format!("release asset size ({sz} bytes) exceeds {MAX_ARCHIVE_BYTES} byte cap"));
        }
    }

    if opts.check_only {
        let _ = writeln!(out, "Update available: {current_ver} -> {latest_ver} ({asset_name})");
        let _ = writeln!(out, "Download URL: {download_url}");
        return Ok(());
    }

    // Verify install directory is writable before downloading the archive.
    check_dir_writable(&install_dir)?;

    let _ = writeln!(out, "Downloading {asset_name} ({current_ver} -> {latest_ver})...");
    let dl_resp = client
        .get(download_url)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("download returned error: {e}"))?;
    let archive_bytes = read_capped_bytes(dl_resp, MAX_ARCHIVE_BYTES)
        .await
        .map_err(|e| format!("failed to read archive body: {e}"))?;

    // Verify SHA-256 against SHA256SUMS asset when present in the release (required unless absent).
    if let Some(sums_asset) = assets.iter().find(|a| a.get("name").and_then(Value::as_str) == Some("SHA256SUMS")) {
        let sums_url = sums_asset["browser_download_url"]
            .as_str()
            .ok_or_else(|| "SHA256SUMS asset missing browser_download_url".to_string())?;
        if enforce_github_hosts {
            let parsed = reqwest::Url::parse(sums_url)
                .map_err(|e| format!("invalid SHA256SUMS URL: {e}"))?;
            if !is_allowed_github_url(&parsed) {
                return Err(format!("refusing untrusted SHA256SUMS URL: {sums_url}"));
            }
        }
        let sums_resp = client
            .get(sums_url)
            .send()
            .await
            .map_err(|e| format!("failed to download SHA256SUMS: {e}"))?
            .error_for_status()
            .map_err(|e| format!("SHA256SUMS download error: {e}"))?;
        let sums_bytes = read_capped_bytes(sums_resp, MAX_META_BYTES)
            .await
            .map_err(|e| format!("failed to read SHA256SUMS: {e}"))?;
        let sums_text = String::from_utf8(sums_bytes)
            .map_err(|_| "SHA256SUMS is not valid UTF-8".to_string())?;
        let expected_hash = find_checksum(&sums_text, &asset_name)
            .ok_or_else(|| format!("SHA256SUMS does not contain an entry for {asset_name}"))?;
        let actual_hash = sha256_hex(&archive_bytes);
        if actual_hash != expected_hash {
            return Err(format!(
                "SHA-256 checksum mismatch for {asset_name}: expected {expected_hash}, got {actual_hash}"
            ));
        }
        let _ = writeln!(out, "Verified SHA-256: {actual_hash}");
    } else {
        return Err("release does not provide SHA256SUMS; refusing unverified binary update".into());
    }

    let installed = extract_and_install(&install_dir, &asset_name, &archive_bytes, Some(latest_ver), opts.force)?;
    let _ = writeln!(
        out,
        "Updated {} to {latest_ver} in {}",
        installed.join(", "),
        install_dir.display()
    );
    Ok(())
}

async fn read_capped_bytes(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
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

fn random_u64() -> u64 {
    use rand::RngCore;
    rand::rngs::OsRng.next_u64()
}

fn check_dir_writable(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot access install dir {}: {e}", dir.display()))?;
    let probe = dir.join(format!(".rd-mcp-write-test-{:016x}", random_u64()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc_o_nofollow())
            .open(&probe)
            .map_err(|e| format!("install directory {} is not writable: {e}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .map_err(|e| format!("install directory {} is not writable: {e}", dir.display()))?;
    }
    let _ = fs::remove_file(&probe);
    Ok(())
}

#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    { 0x0100 }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    { 0o100000 }
    #[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
    { 0o400000 }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "linux")))]
    { 0 }
}

fn extract_and_install(
    install_dir: &Path,
    asset_name: &str,
    archive_bytes: &[u8],
    expected_version: Option<&str>,
    force: bool,
) -> Result<Vec<&'static str>, String> {
    let stage = install_dir.join(format!(".rd-mcp-update-{:016x}", random_u64()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&stage)
            .map_err(|e| format!("cannot create staging dir {}: {e}", stage.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(&stage).map_err(|e| format!("cannot create staging dir {}: {e}", stage.display()))?;
    }
    let archive_path = stage.join(asset_name);
    if let Err(e) = fs::write(&archive_path, archive_bytes) {
        let _ = fs::remove_dir_all(&stage);
        return Err(format!("cannot write archive {}: {e}", archive_path.display()));
    }

    let mut tar_cmd = Command::new("tar");
    tar_cmd
        .arg("-xzf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&stage)
        .arg("--no-same-owner")
        .arg("--no-same-permissions");
    let status = tar_cmd
        .status()
        .map_err(|e| {
            let _ = fs::remove_dir_all(&stage);
            format!("failed to run tar: {e}")
        })?;
    if !status.success() {
        let _ = fs::remove_dir_all(&stage);
        return Err("tar extraction failed".into());
    }

    // Verify extracted rd-mcp binary runs and reports the expected version before swapping.
    if let Some(rd_mcp_src) = find_extracted_bin(&stage, "rd-mcp") {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&rd_mcp_src, fs::Permissions::from_mode(0o755));
        }
        let ver_out = Command::new(&rd_mcp_src).arg("--version").output();
        match ver_out {
            Ok(o) if o.status.success() => {
                if let Some(exp) = expected_version {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    if !force && !stdout.contains(exp) {
                        let _ = fs::remove_dir_all(&stage);
                        return Err(format!(
                            "extracted rd-mcp --version output {:?} does not match expected version {exp}",
                            stdout.trim()
                        ));
                    }
                }
            }
            Ok(o) => {
                let _ = fs::remove_dir_all(&stage);
                return Err(format!("extracted rd-mcp --version failed with status {}", o.status));
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&stage);
                return Err(format!("failed to execute extracted rd-mcp --version: {e}"));
            }
        }
    }

    let mut installed = Vec::new();
    for bin_name in ["rd-mcp", "rd-mcp-devices", "headless-client"] {
        if let Some(src_path) = find_extracted_bin(&stage, bin_name) {
            let dst = install_dir.join(bin_name);
            if let Err(e) = atomic_replace(&src_path, &dst) {
                let _ = fs::remove_dir_all(&stage);
                return Err(e);
            }
            installed.push(bin_name);
        }
    }
    let _ = fs::remove_dir_all(&stage);

    if installed.is_empty() {
        return Err("archive did not contain rd-mcp binaries".into());
    }
    Ok(installed)
}

fn find_extracted_bin(stage: &Path, name: &str) -> Option<PathBuf> {
    let direct = stage.join(name);
    if fs::symlink_metadata(&direct).is_ok_and(|m| m.file_type().is_file()) {
        return Some(direct);
    }
    for entry in fs::read_dir(stage).ok()?.flatten() {
        let candidate = entry.path().join(name);
        if fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_file()) {
            return Some(candidate);
        }
    }
    None
}

fn atomic_replace(src: &Path, dst: &Path) -> Result<(), String> {
    use std::io::Write;
    let tmp_dst = dst.with_file_name(format!(
        ".{}.new.{:016x}",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("bin"),
        random_u64()
    ));
    let data = fs::read(src).map_err(|e| format!("read {} failed: {e}", src.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .custom_flags(libc_o_nofollow())
            .open(&tmp_dst)
            .map_err(|e| format!("create {} failed: {e}", tmp_dst.display()))?;
        f.write_all(&data).map_err(|e| {
            let _ = fs::remove_file(&tmp_dst);
            format!("write {} failed: {e}", tmp_dst.display())
        })?;
        let _ = f.sync_all();
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp_dst, &data).map_err(|e| format!("write {} failed: {e}", tmp_dst.display()))?;
    }
    fs::rename(&tmp_dst, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp_dst);
        format!("cannot replace {}: {e}", dst.display())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_and_url_building() {
        assert!(is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("0.1.0", "v0.1.1"));
        assert!(is_newer("0.2.0-rc.1", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.1.9"));
        assert!(!is_newer("0.2.0", "not-a-version"));
        assert!(validate_repo("hongkongkiwi-ai-lab/rustdesk-ai-remote").is_ok());
        assert!(validate_repo("../evil/repo").is_err());
        assert!(is_allowed_github_url(&reqwest::Url::parse("https://objects.githubusercontent.com/a").unwrap()));
        assert!(!is_allowed_github_url(&reqwest::Url::parse("http://github.com/a").unwrap()));
        assert!(!is_allowed_github_url(&reqwest::Url::parse("https://evil.example.com/a").unwrap()));

        let mut opts = SelfUpdateOptions::default();
        assert_eq!(opts.repo, DEFAULT_UPDATE_REPO);
        assert_eq!(
            release_metadata_url(&opts),
            format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/latest")
        );
        opts.target_version = Some("v0.3.0".into());
        assert_eq!(
            release_metadata_url(&opts),
            format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/tags/v0.3.0")
        );
        opts.base_url = Some("https://mirror.example.com/rd".into());
        assert_eq!(
            release_metadata_url(&opts),
            "https://mirror.example.com/rd/releases/tags/v0.3.0"
        );
    }

    #[test]
    fn checksum_parsing_and_homebrew_detection() {
        let hash = sha256_hex(b"hello");
        let sums = format!("{hash}  rd-mcp-0.2.0-aarch64-apple-darwin.tar.gz\n");
        assert_eq!(
            find_checksum(&sums, "rd-mcp-0.2.0-aarch64-apple-darwin.tar.gz").as_deref(),
            Some(hash.as_str())
        );
        assert!(find_checksum(&sums, "other.tar.gz").is_none());
        assert!(is_homebrew_managed(Path::new("/opt/homebrew/Cellar/rd-mcp/0.2.0/bin/rd-mcp")));
        assert!(!is_homebrew_managed(Path::new("/home/user/.local/opt/rd-mcp/rd-mcp")));
    }
}
