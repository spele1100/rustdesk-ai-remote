//! Compile-time defaults for `rd-mcp --self-update`.
//! Override when building a fork or mirror:
//!   RDMCP_UPDATE_REPO=owner/repo cargo build --release
//!   RDMCP_UPDATE_BASE_URL=https://releases.example.com cargo build --release

fn main() {
    println!("cargo:rerun-if-env-changed=RDMCP_UPDATE_REPO");
    println!("cargo:rerun-if-env-changed=RDMCP_UPDATE_BASE_URL");

    let repo = std::env::var("RDMCP_UPDATE_REPO")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "spele1100/rustdesk-ai-remote".to_string());
    println!("cargo:rustc-env=RDMCP_UPDATE_REPO={repo}");

    let base_url = std::env::var("RDMCP_UPDATE_BASE_URL").unwrap_or_default();
    println!("cargo:rustc-env=RDMCP_UPDATE_BASE_URL={base_url}");
}
