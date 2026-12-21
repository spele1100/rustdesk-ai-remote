//! Configuration: command-line flags, an optional TOML file, the environment token, and the client
//! command template. Precedence: CLI flag > config file > built-in default.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use serde::Deserialize;

/// Name of the client binary that sits next to `rd-mcp` in a release install.
pub const DEFAULT_CLIENT_NAME: &str = "headless-client";

/// Arguments of the default client command (the program comes first, see [`default_client_command_in`]).
pub const DEFAULT_CLIENT_ARGS: &str =
    "--id {target_id} [-s {server}] [-k {key}] --ws-port {ws_port} --ws-bind {ws_bind}";

/// RustDesk's rendezvous port: what a server given as a bare `host` means.
pub const DEFAULT_SERVER_PORT: u16 = 21116;

/// Flag that makes the client read its password from stdin (one line). The gateway adds it to
/// the child's argv itself when a session has a password; a template never mentions the password.
pub const PASSWORD_STDIN_FLAG: &str = "--password-stdin";

/// A client command template must not mention `{password}`: rd-mcp hands the password to the
/// child on its stdin (`--password-stdin`), never on its command line.
pub fn check_client_command(template: &str) -> Result<(), String> {
    if template.contains("{password}") {
        return Err(format!(
            "client command template must not contain {{password}}: rd-mcp passes the password to the client on its stdin and adds {PASSWORD_STDIN_FLAG} itself; remove [-P {{password}}] from the --client-command template (and from `client_command` in the --config file)"
        ));
    }
    Ok(())
}

/// The client command used when neither `--client-command` nor the config file gives one: the
/// client binary in the same directory as the running `rd-mcp`.
pub fn default_client_command() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find the path of the running executable: {e}"))?;
    Ok(default_client_command_in(exe.parent().ok_or("the running executable has no parent directory")?))
}

/// The product name as the CLI and the MCP server report it.
pub const PRODUCT_NAME: &str = "rd-mcp";

/// Path of the default client binary (next to the running executable).
pub fn default_client_command_path() -> PathBuf {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(DEFAULT_CLIENT_NAME))).unwrap_or_else(|| PathBuf::from(DEFAULT_CLIENT_NAME))
}

/// `default_client_command()` for a given directory (pure, unit-tested).
pub fn default_client_command_in(dir: &std::path::Path) -> String {
    let path = dir.join(DEFAULT_CLIENT_NAME);
    path.to_str().map_or_else(|| DEFAULT_CLIENT_NAME.to_string(), |p| format!("{p} {DEFAULT_CLIENT_ARGS}"))
}

/// Whether `path` is a regular file with an execute bit for its owner.
pub fn is_executable_file(path: &std::path::Path) -> Result<bool, String> {
    use std::os::unix::fs::PermissionsExt;
    let md = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(md.is_file() && md.permissions().mode() & 0o111 != 0)
}

/// Everything the gateway needs to run.
#[derive(Clone, Debug, Parser)]
#[command(
    name = PRODUCT_NAME,
    version,
    about = "MCP server for RustDesk remote desktop"
)]
pub struct Config {
    /// TOML file with the defaults for the flags below. A flag given on the command line wins.
    /// Missing or unparsable: the gateway refuses to start.
    #[arg(long)]
    pub config: Option<std::path::PathBuf>,

    /// Serve the control API over HTTP (the default).
    #[arg(long, conflicts_with = "mcp")]
    pub http: bool,

    /// Print the MCP host config snippet for this installation (JSON, stdout) and exit.
    /// Combine with `--mcp-http` to emit a Streamable HTTP MCP client config instead of stdio.
    #[arg(long, conflicts_with_all = ["mcp", "http", "doctor"])]
    pub mcp_config: bool,

    /// Target CLI format for `--mcp-config`: `generic` (default), `claude`, `codex`, `gemini`, `opencode`.
    #[arg(long, value_name = "CLIENT")]
    pub mcp_config_client: Option<String>,

    /// Relay MCP JSON-RPC on stdin/stdout to a running `--mcp-socket <PATH>` daemon and exit on EOF.
    #[arg(long, value_name = "SOCKET", conflicts_with_all = ["mcp", "http", "mcp_http", "mcp_config", "doctor"])]
    pub mcp_stdio: Option<PathBuf>,

    /// Check this installation (version, client binary) and exit. Non-zero when something is wrong.
    #[arg(long, conflicts_with_all = ["mcp", "http", "mcp_http", "mcp_config"])]
    pub doctor: bool,

    /// Serve the tools over MCP on stdio instead of HTTP. No token is needed; `--listen` is unused.
    #[arg(long, conflicts_with = "mcp_http")]
    pub mcp: bool,

    /// Serve MCP over Streamable HTTP at `--mcp-path` (default `/mcp`) on `--listen`.
    /// May be combined with `--http` to expose both the REST API and Streamable HTTP MCP.
    #[arg(long)]
    pub mcp_http: bool,

    /// URL path for the Streamable HTTP MCP endpoint.
    #[arg(long, default_value = "/mcp")]
    pub mcp_path: String,

    /// Optional Unix domain socket path (mode 0600) serving MCP JSON-RPC for local multi-client access
    /// without binding a TCP port (Unix only).
    #[arg(long)]
    pub mcp_socket: Option<PathBuf>,

    /// Optional path for content-free rotating step trace JSONL (`steps.jsonl`, mode 0600, 2 MiB rotation).
    /// Logs action kind, coords, duration, and settle outcome — never typed text, secrets, or screenshots.
    #[arg(long)]
    pub step_trace: Option<PathBuf>,

    /// Allowed `Host` headers for Streamable HTTP MCP (comma-separated, e.g. `rd-mcp:8090,localhost`).
    /// When omitted and bound to loopback, defaults to loopback hosts; use `*` behind a trusted proxy.
    #[arg(long, value_delimiter = ',')]
    pub allowed_hosts: Vec<String>,

    /// Bind stdio `--mcp` mode to a named `[[agents]]` policy from `--config`.
    #[arg(long)]
    pub agent: Option<String>,

    /// HTTP control API bind address. Port 0 picks a free port and prints `LISTENING <addr>` on stdout.
    #[arg(long, default_value = "127.0.0.1:8090")]
    pub listen: SocketAddr,

    /// Bearer token for the control API. Read from the environment variable RDAI_TOKEN.
    #[arg(long, env = "RDAI_TOKEN", default_value = "", hide_env_values = true)]
    pub token: String,

    /// RustDesk rendezvous server (`host` or `host:port`) used when a session is created without
    /// one and without a device. Not used for a device whose stored server is empty.
    #[arg(long)]
    pub default_server: Option<String>,

    /// RustDesk server key used when a session is created without one. A device-level setting, not a secret.
    #[arg(long)]
    pub default_key: Option<String>,

    /// Command template used to launch one client process per session.
    /// Placeholders: {target_id} {server} {key} {ws_port} {ws_bind} {gateway_pid}.
    /// {server} and {key} are optional values: a group in [brackets] is included only when
    /// every optional value it mentions is present (with no server, `[-s {server}]` is dropped
    /// and the client uses RustDesk's public server); outside a group they must have a value.
    /// `{password}` is not a placeholder any more: a template that mentions it is rejected, the
    /// password goes to the child on its stdin (`--password-stdin`).
    /// Unset: `headless-client` in the same directory as the running rd-mcp.
    #[arg(long)]
    pub client_command: Option<String>,

    /// First and last TCP port of the range used for the clients' loopback WebSocket APIs.
    #[arg(long, default_value = "18080-18179")]
    pub ws_port_range: String,

    /// Idle lease: a session ends after this long without a successful call. 0 disables.
    #[arg(long, default_value_t = 600_000)]
    pub idle_lease_ms: u64,

    /// Hard cap: a session ends this long after it was created, whatever happens. 0 disables.
    #[arg(long, default_value_t = 3_600_000)]
    pub hard_cap_ms: u64,

    /// Status polling interval while the client is connecting (milliseconds).
    #[arg(long, default_value_t = 500)]
    pub poll_connecting_ms: u64,

    /// Status polling interval while the client is connected (milliseconds).
    #[arg(long, default_value_t = 2000)]
    pub poll_connected_ms: u64,

    /// SQLite file of the device store (remote devices by name, passwords encrypted).
    /// Created on first use; default `~/.config/rd-mcp/devices.db`.
    #[arg(long)]
    pub devices_db: Option<std::path::PathBuf>,

    /// Master key file of the device store (32 bytes, mode 0600). Created on first use, when the
    /// store is still empty; default `~/.config/rd-mcp/devices.key`.
    #[arg(long)]
    pub devices_key: Option<std::path::PathBuf>,

    /// Automatically reconnect sessions that drop unexpectedly (with state verification).
    #[arg(long)]
    pub auto_reconnect: bool,

    /// Maximum automatic reconnection attempts per disconnect event.
    #[arg(long, default_value_t = 5)]
    pub max_reconnect_attempts: u32,

    /// Initial backoff delay before the first automatic reconnect attempt (milliseconds).
    #[arg(long, default_value_t = 1000)]
    pub reconnect_backoff_ms: u64,

    /// Maximum exponential backoff delay between reconnect attempts (milliseconds).
    #[arg(long, default_value_t = 30_000)]
    pub reconnect_max_backoff_ms: u64,

    /// Directory where QA session recordings are stored (default `~/.local/share/rd-mcp/recordings`).
    #[arg(long)]
    pub recordings_dir: Option<std::path::PathBuf>,

    /// Automatically record every new session for QA evidence.
    #[arg(long)]
    pub record_all: bool,

    /// Best-effort MP4 export via `ffmpeg` when a session recording stops.
    #[arg(long)]
    pub record_video: bool,

    /// Periodic background screenshot interval during QA recording in ms (0 disables timelapse).
    #[arg(long, default_value_t = 0)]
    pub record_interval_ms: u64,

    /// Maximum file size in bytes allowed for upload/download file transfers (default 10 MiB).
    #[arg(long, default_value_t = 10 * 1024 * 1024)]
    pub max_file_transfer_bytes: usize,

    /// Default screenshot `max_width` applied when the caller does not specify one.
    #[arg(long)]
    pub screenshot_max_width: Option<u32>,

    /// Default screenshot JPEG `quality` (1..=100) applied when the caller does not specify one.
    #[arg(long)]
    pub screenshot_quality: Option<u8>,

    /// Optional RustDesk Server Pro / `rustdesk-api` base URL (e.g. `https://rustdesk.example.com`)
    /// for bearer-token auth and address-book device discovery.
    #[arg(long)]
    pub rustdesk_api_url: Option<String>,

    /// Optional TLS certificate PEM path to serve HTTPS natively on `--listen`.
    #[arg(long)]
    pub tls_cert: Option<PathBuf>,

    /// Optional TLS private key PEM path (required when `--tls-cert` is set).
    #[arg(long)]
    pub tls_key: Option<PathBuf>,

    /// Optional JSON file persisting non-secret session metadata across gateway restarts.
    #[arg(long)]
    pub sessions_state_file: Option<PathBuf>,

    /// Allow scraping `GET /metrics` without a bearer token (default false: bearer auth required).
    #[arg(long)]
    pub metrics_public: bool,

    /// Global approval webhook URL called before sensitive actions for non-admin callers.
    #[arg(long)]
    pub approval_webhook: Option<String>,

    /// Print the built-in catalog of supported System-1 decision models (cloud & local) and exit.
    #[arg(long, conflicts_with_all = ["mcp", "http", "mcp_http", "mcp_config", "doctor"])]
    pub list_decision_models: bool,

    /// Download a local decision model preset (e.g. `kev-0.8b`, `bonsai-4b`) or HuggingFace `owner/repo`
    /// into `--decision-models-dir` and exit.
    #[arg(long, conflicts_with_all = ["mcp", "http", "mcp_http", "mcp_config", "doctor", "list_decision_models"])]
    pub download_decision_model: Option<String>,

    /// Enable the optional System-1 decision model backend (`typesafe`, `local`, or `openai`).
    #[arg(long)]
    pub decision_model_provider: Option<String>,

    /// Model preset or ID for the optional decision model (e.g. `jev-latest`, `kev-0.8b`, `kev-4b`, `bonsai-4b`).
    #[arg(long)]
    pub decision_model_name: Option<String>,

    /// Override HTTP endpoint URL for the optional decision model.
    #[arg(long)]
    pub decision_model_url: Option<String>,

    /// Automatically download missing local decision model weights into `--decision-models-dir` on startup.
    #[arg(long)]
    pub decision_model_auto_download: bool,

    /// Directory where downloaded local decision models are stored (default `~/.local/share/rd-mcp/models`).
    #[arg(long)]
    pub decision_models_dir: Option<PathBuf>,

    /// Enable semantic safety gating via the decision model for sensitive actions (`terminal`, `file_transfer`, `system_action`).
    #[arg(long)]
    pub decision_model_safety_gate: bool,

    /// Per-agent ACL policies loaded from `[[agents]]` in the `--config` TOML file.
    #[arg(skip)]
    pub agents: Vec<crate::policy::AgentConfig>,

    /// Resolved optional `[decision_model]` configuration (TOML + CLI overrides).
    #[arg(skip)]
    pub decision_model: crate::decision::DecisionModelConfig,
}

impl Config {
    /// The device store's database file: the flag, the config file, or the default.
    pub fn devices_db_path(&self) -> PathBuf {
        self.devices_db.clone().unwrap_or_else(default_devices_db)
    }

    /// The device store's master key file: the flag, the config file, or the default.
    pub fn devices_key_path(&self) -> PathBuf {
        self.devices_key.clone().unwrap_or_else(default_devices_key)
    }

    /// Directory for QA session recordings.
    pub fn recordings_dir_path(&self) -> PathBuf {
        self.recordings_dir.clone().unwrap_or_else(default_recordings_dir)
    }

    /// Whether the HTTP REST API routes (`/sessions`, `/devices`, `/kill`, etc.) should be served.
    /// Always true in HTTP / Streamable-HTTP MCP mode (`!self.mcp`).
    pub fn serve_rest_api(&self) -> bool {
        !self.mcp
    }

    /// Whether Streamable HTTP MCP should be mounted at `mcp_path`.
    pub fn serve_mcp_http(&self) -> bool {
        !self.mcp && self.mcp_http
    }
}

/// `~/.local/share/rd-mcp/recordings`.
pub fn default_recordings_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".local")
                .join("share")
        })
        .join(PRODUCT_NAME)
        .join("recordings")
}

/// `~/.config/rd-mcp/devices.db`.
pub fn default_devices_db() -> PathBuf {
    default_config_dir().join("devices.db")
}

/// `~/.config/rd-mcp/devices.key`.
pub fn default_devices_key() -> PathBuf {
    default_config_dir().join("devices.key")
}

fn default_config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join(PRODUCT_NAME)
}

/// The `--config` file. Every key is optional. The bearer token is deliberately absent: it comes
/// from the environment (`RDAI_TOKEN`) only. Unknown keys are an error.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    idle_lease_s: Option<u64>,
    hard_cap_s: Option<u64>,
    ws_port_range: Option<String>,
    client_command: Option<String>,
    bind: Option<SocketAddr>,
    server: Option<ServerSection>,
    devices_db: Option<PathBuf>,
    devices_key: Option<PathBuf>,
    mcp_http: Option<bool>,
    mcp_path: Option<String>,
    mcp_socket: Option<PathBuf>,
    step_trace: Option<PathBuf>,
    allowed_hosts: Option<Vec<String>>,
    auto_reconnect: Option<bool>,
    max_reconnect_attempts: Option<u32>,
    reconnect_backoff_ms: Option<u64>,
    reconnect_max_backoff_ms: Option<u64>,
    recordings_dir: Option<PathBuf>,
    record_all: Option<bool>,
    record_video: Option<bool>,
    record_interval_ms: Option<u64>,
    max_file_transfer_bytes: Option<usize>,
    screenshot_max_width: Option<u32>,
    screenshot_quality: Option<u8>,
    rustdesk_api_url: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    sessions_state_file: Option<PathBuf>,
    metrics_public: Option<bool>,
    approval_webhook: Option<String>,
    #[serde(default)]
    agents: Vec<crate::policy::AgentConfig>,
    decision_model: Option<crate::decision::DecisionModelConfig>,
}

/// `[server]` in the config file: device-level RustDesk settings.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerSection {
    /// `host` or `host:port`
    host: Option<String>,
    key: Option<String>,
}

impl Config {
    /// `--mcp` selects the MCP stdio mode; without it (or with `--http`) the HTTP API is served.
    pub fn is_mcp(&self) -> bool {
        self.mcp
    }

    /// Parse the command line, then layer the `--config` file under it.
    pub fn load() -> Result<Self, String> {
        use clap::{CommandFactory, FromArgMatches};
        let cmd = Config::command();
        let matches = cmd.get_matches();
        let mut cfg = Config::from_arg_matches(&matches).map_err(|e| e.to_string())?;
        let from_cli = |name: &str| matches.value_source(name) == Some(clap::parser::ValueSource::CommandLine);
        let Some(path) = cfg.config.clone() else {
            cfg.apply_decision_cli_overrides(&from_cli)?;
            cfg.apply_default_client_command()?;
            cfg.check_client_command()?;
            cfg.validate_extra()?;
            return Ok(cfg);
        };
        let text = std::fs::read_to_string(&path).map_err(|e| format!("--config {}: cannot read: {e}", path.display()))?;
        let file: FileConfig = toml::from_str(&text).map_err(|e| format!("--config {}: cannot parse TOML: {e}", path.display()))?;
        if let Some(h) = file.server.as_ref().and_then(|s| s.host.as_deref()) {
            validate_server(h).map_err(|e| format!("--config {}: [server] host: {e}", path.display()))?;
        }
        if file.server.as_ref().and_then(|s| s.key.as_deref()).is_some_and(|k| k.contains('\0')) {
            return Err(format!("--config {}: [server] key contains a NUL byte", path.display()));
        }
        cfg.apply_file(file, &from_cli);
        cfg.apply_decision_cli_overrides(&from_cli)?;
        cfg.ws_ports().map_err(|e| format!("--config {}: {e}", path.display()))?;
        cfg.apply_default_client_command()?;
        cfg.check_client_command()?;
        cfg.validate_extra()?;
        Ok(cfg)
    }

    fn validate_extra(&self) -> Result<(), String> {
        if let Some(q) = self.screenshot_quality {
            if !(1..=100).contains(&q) {
                return Err("screenshot_quality must be between 1 and 100".into());
            }
        }
        if !self.mcp_path.starts_with('/') {
            return Err("mcp_path must start with '/'".into());
        }
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            return Err("both --tls-cert and --tls-key must be set together".into());
        }
        if let Some(url) = self.rustdesk_api_url.as_deref() {
            crate::rustdesk_api::RustDeskApiClient::new(url)?;
        }
        if let Some(url) = self.approval_webhook.as_deref() {
            crate::policy::validate_webhook_url(url)?;
        }
        // Validate agent configs early so startup fails cleanly on bad TOML policies.
        crate::policy::PolicyRegistry::build(&self.token, &self.agents)?;
        if !self.list_decision_models && self.download_decision_model.is_none() {
            self.decision_model.validate()?;
        }
        Ok(())
    }

    fn apply_decision_cli_overrides(&mut self, from_cli: &impl Fn(&str) -> bool) -> Result<(), String> {
        if let Some(p) = self.decision_model_provider.as_deref() {
            self.decision_model.provider = crate::decision::DecisionProvider::parse(p)?;
            self.decision_model.enabled = true;
        }
        if let Some(m) = self.decision_model_name.clone() {
            self.decision_model.model = Some(m);
            self.decision_model.enabled = true;
        }
        if let Some(u) = self.decision_model_url.clone() {
            self.decision_model.base_url = Some(u);
            self.decision_model.enabled = true;
        }
        if from_cli("decision_model_auto_download") {
            self.decision_model.auto_download = self.decision_model_auto_download;
        }
        if let Some(d) = self.decision_models_dir.clone() {
            self.decision_model.models_dir = Some(d);
        }
        if from_cli("decision_model_safety_gate") {
            self.decision_model.safety_gate = self.decision_model_safety_gate;
        }
        Ok(())
    }

    /// Refuse a client command template that names `{password}`. `--doctor` is exempt here: it
    /// reports the problem itself (and its exit code is non-zero).
    fn check_client_command(&self) -> Result<(), String> {
        if self.doctor {
            return Ok(());
        }
        check_client_command(self.client_command())
    }

    /// Use the default client command (the client binary next to the executable) when neither
    /// `--client-command` nor the config file gave one. An empty string means "not given".
    pub fn apply_default_client_command(&mut self) -> Result<(), String> {
        if self.client_command.as_deref().unwrap_or("").trim().is_empty() {
            self.client_command = Some(default_client_command()?);
        }
        Ok(())
    }

    /// The client command in force. Before `load()` / `apply_default_client_command()` `None`
    /// means "not configured".
    pub fn client_command(&self) -> &str {
        self.client_command.as_deref().unwrap_or("")
    }

    /// True when the client command is the built-in default (the client binary next to `rd-mcp`).
    pub fn uses_default_client_command(&self) -> bool {
        default_client_command().is_ok_and(|d| Some(d) == self.client_command)
    }

    /// Overwrite every value that was not given on the command line and is present in the file.
    fn apply_file(&mut self, file: FileConfig, from_cli: &impl Fn(&str) -> bool) {
        let (host, key) = file.server.map_or((None, None), |s| (s.host, s.key));
        if !from_cli("default_server") {
            self.default_server = host;
        }
        if !from_cli("default_key") {
            self.default_key = key;
        }
        if let (Some(v), false) = (file.bind, from_cli("listen")) {
            self.listen = v;
        }
        if let (Some(v), false) = (file.client_command, from_cli("client_command")) {
            self.client_command = Some(v);
        }
        if let (Some(v), false) = (file.ws_port_range, from_cli("ws_port_range")) {
            self.ws_port_range = v;
        }
        if let (Some(v), false) = (file.idle_lease_s, from_cli("idle_lease_ms")) {
            self.idle_lease_ms = v.saturating_mul(1000);
        }
        if let (Some(v), false) = (file.hard_cap_s, from_cli("hard_cap_ms")) {
            self.hard_cap_ms = v.saturating_mul(1000);
        }
        if let (Some(v), false) = (file.devices_db, from_cli("devices_db")) {
            self.devices_db = Some(v);
        }
        if let (Some(v), false) = (file.devices_key, from_cli("devices_key")) {
            self.devices_key = Some(v);
        }
        if let (Some(v), false) = (file.mcp_http, from_cli("mcp_http")) {
            self.mcp_http = v;
        }
        if let (Some(v), false) = (file.mcp_path, from_cli("mcp_path")) {
            self.mcp_path = v;
        }
        if let (Some(v), false) = (file.mcp_socket, from_cli("mcp_socket")) {
            self.mcp_socket = Some(v);
        }
        if let (Some(v), false) = (file.step_trace, from_cli("step_trace")) {
            self.step_trace = Some(v);
        }
        if let (Some(v), false) = (file.allowed_hosts, from_cli("allowed_hosts")) {
            self.allowed_hosts = v;
        }
        if let (Some(v), false) = (file.auto_reconnect, from_cli("auto_reconnect")) {
            self.auto_reconnect = v;
        }
        if let (Some(v), false) = (file.max_reconnect_attempts, from_cli("max_reconnect_attempts")) {
            self.max_reconnect_attempts = v;
        }
        if let (Some(v), false) = (file.reconnect_backoff_ms, from_cli("reconnect_backoff_ms")) {
            self.reconnect_backoff_ms = v;
        }
        if let (Some(v), false) = (file.reconnect_max_backoff_ms, from_cli("reconnect_max_backoff_ms")) {
            self.reconnect_max_backoff_ms = v;
        }
        if let (Some(v), false) = (file.recordings_dir, from_cli("recordings_dir")) {
            self.recordings_dir = Some(v);
        }
        if let (Some(v), false) = (file.record_all, from_cli("record_all")) {
            self.record_all = v;
        }
        if let (Some(v), false) = (file.record_video, from_cli("record_video")) {
            self.record_video = v;
        }
        if let (Some(v), false) = (file.record_interval_ms, from_cli("record_interval_ms")) {
            self.record_interval_ms = v;
        }
        if let (Some(v), false) = (file.max_file_transfer_bytes, from_cli("max_file_transfer_bytes")) {
            self.max_file_transfer_bytes = v;
        }
        if let (Some(v), false) = (file.screenshot_max_width, from_cli("screenshot_max_width")) {
            self.screenshot_max_width = Some(v);
        }
        if let (Some(v), false) = (file.screenshot_quality, from_cli("screenshot_quality")) {
            self.screenshot_quality = Some(v);
        }
        if let (Some(v), false) = (file.rustdesk_api_url, from_cli("rustdesk_api_url")) {
            self.rustdesk_api_url = Some(v);
        }
        if let (Some(v), false) = (file.tls_cert, from_cli("tls_cert")) {
            self.tls_cert = Some(v);
        }
        if let (Some(v), false) = (file.tls_key, from_cli("tls_key")) {
            self.tls_key = Some(v);
        }
        if let (Some(v), false) = (file.sessions_state_file, from_cli("sessions_state_file")) {
            self.sessions_state_file = Some(v);
        }
        if let (Some(v), false) = (file.metrics_public, from_cli("metrics_public")) {
            self.metrics_public = v;
        }
        if let (Some(v), false) = (file.approval_webhook, from_cli("approval_webhook")) {
            self.approval_webhook = Some(v);
        }
        if !file.agents.is_empty() {
            self.agents = file.agents;
        }
        if let Some(dm) = file.decision_model {
            self.decision_model = dm;
        }
    }

    /// Parsed WebSocket port range (inclusive).
    pub fn ws_ports(&self) -> Result<(u16, u16), String> {
        let (a, b) = self
            .ws_port_range
            .split_once('-')
            .ok_or_else(|| format!("invalid --ws-port-range '{}', expected START-END", self.ws_port_range))?;
        let a: u16 = a.parse().map_err(|_| "invalid --ws-port-range start".to_string())?;
        let b: u16 = b.parse().map_err(|_| "invalid --ws-port-range end".to_string())?;
        if a == 0 || b < a {
            return Err("invalid --ws-port-range: need 1 <= START <= END".into());
        }
        Ok((a, b))
    }

    pub fn idle_lease(&self) -> Option<Duration> {
        (self.idle_lease_ms > 0).then(|| Duration::from_millis(self.idle_lease_ms))
    }

    pub fn hard_cap(&self) -> Option<Duration> {
        (self.hard_cap_ms > 0).then(|| Duration::from_millis(self.hard_cap_ms))
    }
}

/// True when `id` is a direct-IP target (`1.2.3.4`, `1.2.3.4:21118`, `[::1]`, `[::1]:21118`).
pub fn is_direct_ip(id: &str) -> bool {
    if id.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    if id.parse::<std::net::SocketAddr>().is_ok() {
        return true;
    }
    if id.starts_with('[') && id.ends_with(']') && id.len() > 2 {
        return id[1..id.len() - 1].parse::<std::net::Ipv6Addr>().is_ok();
    }
    false
}

/// A RustDesk ID as the gateway accepts it: 1–32 ASCII letters/digits (no spaces), OR a direct-IP
/// address (`ip` / `ip:port` / `[ipv6]:port`).
pub fn validate_target_id(id: &str) -> Result<(), String> {
    if is_direct_ip(id) {
        return Ok(());
    }
    if id.is_empty() || id.len() > 32 {
        return Err("target_id must be 1..=32 characters".into());
    }
    if !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("target_id must be a RustDesk ID without spaces (letters and digits only) or a direct IP[:port]".into());
    }
    Ok(())
}

/// A server given without a port, as the client's `-s` flag expects it: `host` becomes
/// `host:21116` (RustDesk's rendezvous port, what RustDesk itself uses for a bare host name) and
/// `[::1]` becomes `[::1]:21116`; anything with a port (`host:port`, `[::1]:21116`, also an
/// invalid `host:`) is returned as it is, for [`validate_server`] to judge.
pub fn normalize_server(server: &str) -> String {
    // A port is a `:` after the last `]`, so the colons of a bracketed IPv6 literal do not count.
    let after_host = server.rfind(']').map_or(0, |i| i + 1);
    if server[after_host..].contains(':') {
        server.to_string()
    } else {
        format!("{server}:{DEFAULT_SERVER_PORT}")
    }
}

/// A non-empty server after [`normalize_server`]: `host` (= `host:21116`) or `host:port`. An
/// empty server is not a value here: where one is allowed it means "RustDesk's public server"
/// and the caller checks for it.
pub fn validate_server(given: &str) -> Result<(), String> {
    if given.is_empty() {
        return Err("server must not be empty".into());
    }
    let server = normalize_server(given);
    let server = server.as_str();
    let (host, port) = server
        .rsplit_once(':')
        .ok_or_else(|| "server must look like host or host:port".to_string())?;
    if host.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err("server must look like host or host:port".into());
    }
    // `[::1]`: a bracketed IPv6 literal (hex digits and colons inside the brackets).
    if host.starts_with('[') && host.ends_with(']') && host.len() > 2 {
        if host[1..host.len() - 1].bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return Ok(());
        }
        return Err("server host has unsupported characters".into());
    }
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_') {
        return Err("server host has unsupported characters".into());
    }
    Ok(())
}

/// Values substituted into the client command template. No password here on purpose: it never
/// becomes part of argv.
#[derive(Clone, Debug, Default)]
pub struct LaunchSpec<'a> {
    pub target_id: &'a str,
    /// `None`: the client gets no server argument and uses RustDesk's public server.
    pub server: Option<&'a str>,
    pub key: Option<&'a str>,
    pub ws_port: u16,
    pub ws_bind: &'a str,
    /// The gateway's own pid, so a child can notice when the gateway goes away.
    pub gateway_pid: u32,
}

/// Expand the client command template into argv.
///
/// Tokens are split on whitespace. A token that is exactly a placeholder is replaced by the whole
/// value even when the value contains spaces. A `[...]` group is dropped unless every
/// optional placeholder (`{key}`, `{server}`) inside it has a value. An optional placeholder
/// without a value outside a group is an error.
pub fn expand_command(template: &str, spec: &LaunchSpec<'_>) -> Result<Vec<String>, String> {
    let mut argv = Vec::new();
    let mut group: Option<Vec<String>> = None;
    let mut group_ok = true;
    for raw in template.split_whitespace() {
        let in_group = group.is_some() || raw.starts_with('[');
        let token = raw.trim_start_matches('[').trim_end_matches(']');
        let mut parts = Vec::new();
        if token.is_empty() {
            // `[-k` / `{key}]` style tokens never produce this, but guard anyway.
        } else {
            if let Some(part) = substitute(token, spec, in_group, &mut group_ok)? {
                parts.push(part);
            }
        }
        if in_group {
            let g = group.get_or_insert_with(Vec::new);
            g.extend(parts);
            if raw.ends_with(']') {
                if group_ok {
                    argv.append(group.as_mut().unwrap());
                }
                group = None;
                group_ok = true;
            }
        } else {
            argv.extend(parts);
        }
    }
    if group.is_some() {
        return Err("client command template has an unclosed [ group ]".into());
    }
    if argv.is_empty() {
        return Err("client command template is empty".into());
    }
    Ok(argv)
}

/// `Ok(None)` means: the token mentioned an absent optional value inside a group and is dropped.
fn substitute(token: &str, spec: &LaunchSpec<'_>, in_group: bool, group_ok: &mut bool) -> Result<Option<String>, String> {
    let mut out = token.to_string();
    if token.contains("{password}") {
        return Err(format!("client command template must not contain {{password}}: rd-mcp passes the password to the client on its stdin ({PASSWORD_STDIN_FLAG})"));
    }
    for (ph, val) in [("{key}", spec.key), ("{server}", spec.server)] {
        match val {
            Some(v) => out = out.replace(ph, v),
            None if out.contains(ph) => {
                if !in_group {
                    return Err(format!("client command template uses {ph} outside an optional [ group ]"));
                }
                // The whole group is dropped; this token contributes nothing.
                *group_ok = false;
                return Ok(None);
            }
            None => {}
        }
    }
    let pid = spec.gateway_pid.to_string();
    for (ph, val) in [
        ("{target_id}", spec.target_id),
        ("{ws_bind}", spec.ws_bind),
        ("{gateway_pid}", pid.as_str()),
    ] {
        out = out.replace(ph, val);
    }
    out = out.replace("{ws_port}", &spec.ws_port.to_string());
    if out.contains('{') && out.contains('}') {
        return Err(format!("client command template has an unknown placeholder in '{out}'"));
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};
    use std::path::Path;

    #[test]
    fn default_template_with_all_values() {
        let spec = LaunchSpec {
            target_id: "123456789",
            server: Some("hbbs.example.com:21116"),
            key: Some("k1"),
            ws_port: 18080,
            ws_bind: "127.0.0.1",
            gateway_pid: 4242,
        };
        let argv = expand_command(&default_client_command_in(std::path::Path::new("/opt/rd-mcp")), &spec).unwrap();
        assert_eq!(
            argv,
            vec![
                "/opt/rd-mcp/headless-client", "--id", "123456789", "-s", "hbbs.example.com:21116",
                "-k", "k1", "--ws-port", "18080", "--ws-bind", "127.0.0.1"
            ]
        );
    }

    #[test]
    fn optional_groups_are_dropped_when_absent() {
        let t = "client --id {target_id} [-s {server}] [-k {key}] --ws-port {ws_port} --ws-bind {ws_bind}";
        fn spec() -> LaunchSpec<'static> {
            LaunchSpec { target_id: "1", server: Some("h:1"), key: None, ws_port: 2, ws_bind: "127.0.0.1", gateway_pid: 0 }
        }
        let spec = spec();
        assert_eq!(
            expand_command(t, &spec).unwrap(),
            vec!["client", "--id", "1", "-s", "h:1", "--ws-port", "2", "--ws-bind", "127.0.0.1"]
        );
        let spec = LaunchSpec { key: Some(""), ..spec };
        assert_eq!(expand_command(t, &spec).unwrap()[5..8], ["-k", "", "--ws-port"]);
    }

    #[test]
    fn password_placeholder_is_rejected() {
        let spec = LaunchSpec { target_id: "1", server: Some("h:1"), key: Some("k"), ws_port: 2, ws_bind: "127.0.0.1", gateway_pid: 0 };
        for t in ["c -P {password}", "c [-P {password}]", "c {password}"] {
            let e = expand_command(t, &spec).unwrap_err();
            assert!(e.contains("{password}") && e.contains(PASSWORD_STDIN_FLAG), "{t}: {e}");
            let e = check_client_command(t).unwrap_err();
            assert!(e.contains("{password}") && e.contains(PASSWORD_STDIN_FLAG), "{t}: {e}");
        }
        assert!(check_client_command("c --id {target_id} [-s {server}] [-k {key}]").is_ok());
        assert!(check_client_command(DEFAULT_CLIENT_ARGS).is_ok());
    }

    #[test]
    fn absent_secret_outside_group_is_an_error() {
        let spec = LaunchSpec { target_id: "1", server: Some("h:1"), key: None, ws_port: 2, ws_bind: "127.0.0.1", gateway_pid: 7 };
        assert_eq!(expand_command("c --pp {gateway_pid}", &spec).unwrap(), vec!["c", "--pp", "7"]);
        assert!(expand_command("c {bogus}", &spec).is_err());
        assert!(expand_command("c [-P {password}", &spec).is_err());
        assert!(expand_command("   ", &spec).is_err());
    }

    #[test]
    fn id_and_server_validation() {
        assert!(validate_target_id("123456789").is_ok());
        assert!(validate_target_id("MYPC01").is_ok());
        assert!(validate_target_id("123 456 789").is_err());
        assert!(validate_target_id("").is_err());
        assert!(validate_target_id("1;rm -rf").is_err());
        assert!(validate_server("1.2.3.4:21116").is_ok());
        assert!(validate_server("hbbs.example.com:21116").is_ok());
        assert!(validate_server("1.2.3.4").is_ok(), "no port: the default port applies");
        assert!(validate_server("[::1]").is_ok());
        assert!(validate_server("").is_err());
        assert!(validate_server("a b:1").is_err());
        assert!(validate_server("host:port").is_err());
        assert!(validate_server("host:").is_err());
        assert!(validate_server("[fe80::1%eth0]").is_err(), "a zone id is not a host character");
        assert!(validate_server("[::1]x").is_err());
        assert!(validate_server("[]").is_err());
        assert!(validate_server(":21116").is_err());
    }

    #[test]
    fn server_without_a_port_gets_the_rendezvous_port() {
        for (given, want) in [
            ("host", "host:21116"),
            ("host:21115", "host:21115"),
            ("host:", "host:"),
            ("host:port", "host:port"),
            ("[::1]", "[::1]:21116"),
            ("[::1]:21116", "[::1]:21116"),
            ("[fe80::1]", "[fe80::1]:21116"),
            ("host:0", "host:0"),
        ] {
            assert_eq!(normalize_server(given), want, "{given}");
        }
        assert_eq!(validate_server(&normalize_server("host")).map_err(|_| ()), Ok(()));
        assert!(validate_server(&normalize_server("host:")).is_err());
        assert!(validate_server(&normalize_server("host:port")).is_err());
        assert!(validate_server(&normalize_server("[::1]")).is_ok());
        assert!(validate_server("[fe80::1%eth0]:21116").is_err(), "a zone id is not a host character");
        assert!(validate_server("[::1]x:21116").is_err());
        assert!(validate_server("[]:21116").is_err());
        assert!(validate_server(&normalize_server(":21116")).is_err());
    }

    #[test]
    fn no_server_drops_the_group_or_is_an_error_outside_one() {
        let none = LaunchSpec { target_id: "1", server: None, key: Some("k"), ws_port: 2, ws_bind: "127.0.0.1", gateway_pid: 0 };
        assert_eq!(
            expand_command(&default_client_command_in(std::path::Path::new("/opt/rd-mcp")), &none).unwrap(),
            vec!["/opt/rd-mcp/headless-client", "--id", "1", "-k", "k", "--ws-port", "2", "--ws-bind", "127.0.0.1"],
            "no -s at all: the client uses RustDesk's public server"
        );
        let e = expand_command("c --id {target_id} -s {server}", &none).unwrap_err();
        assert!(e.contains("{server}") && e.contains("[ group ]"), "{e}");
        // A custom template that does not mention the server needs no value.
        assert_eq!(expand_command("c --id {target_id}", &none).unwrap(), vec!["c", "--id", "1"]);
    }

    const FILE: &str = "idle_lease_s = 120\nws_port_range = \"19000-19010\"\n[server]\nhost = \"hbbs.example.com:21116\"\nkey = \"k1\"\n";

    #[test]
    fn config_file_is_parsed_and_layers_under_the_cli() {
        let file: FileConfig = toml::from_str(FILE).unwrap();
        assert_eq!(file.idle_lease_s, Some(120));
        assert_eq!(file.server.as_ref().unwrap().host.as_deref(), Some("hbbs.example.com:21116"));

        let mut cfg = Config::try_parse_from(["rd-mcp"]).unwrap();
        cfg.apply_file(file, &|_| false);
        assert_eq!(cfg.idle_lease_ms, 120_000);
        assert_eq!(cfg.hard_cap_ms, 3_600_000);
        assert_eq!(cfg.ws_port_range, "19000-19010");
        assert_eq!(cfg.default_server.as_deref(), Some("hbbs.example.com:21116"));
        assert_eq!(cfg.default_key.as_deref(), Some("k1"));
        assert!(cfg.client_command.is_none(), "no client command given: unset until the default is applied");
        cfg.apply_default_client_command().unwrap();
        assert!(cfg.uses_default_client_command());
        assert!(cfg.client_command().ends_with(DEFAULT_CLIENT_ARGS));

        // A flag given on the command line wins over the file.
        let cmd = Config::command();
        let matches = cmd.try_get_matches_from([
            "rd-mcp", "--idle-lease-ms", "5000", "--default-server", "other:1", "--default-key", "k2", "--config", "/x",
        ]).unwrap();
        let mut cfg = Config::from_arg_matches(&matches).unwrap();
        let from_cli = |n: &str| matches.value_source(n) == Some(clap::parser::ValueSource::CommandLine);
        cfg.apply_file(toml::from_str(FILE).unwrap(), &from_cli);
        assert_eq!(cfg.idle_lease_ms, 5000);
        assert_eq!(cfg.default_server.as_deref(), Some("other:1"));
        assert_eq!(cfg.default_key.as_deref(), Some("k2"));
        assert_eq!(cfg.hard_cap_ms, 3_600_000);
        assert_eq!(cfg.ws_port_range, "19000-19010", "not on the command line: file wins");
    }

    #[test]
    fn device_store_paths_default_file_and_flag() {
        let mut cfg = Config::try_parse_from(["rd-mcp"]).unwrap();
        assert_eq!(cfg.devices_db_path(), default_devices_db());
        assert_eq!(cfg.devices_key_path(), default_devices_key());
        assert!(default_devices_db().ends_with("rd-mcp/devices.db") && default_devices_key().ends_with("rd-mcp/devices.key"));
        // Top-level keys in the file (relative paths are taken as given).
        let file: FileConfig = toml::from_str("devices_db = \"/etc/rd-mcp/devices.db\"\n[server]\nhost = \"h:1\"\n").unwrap();
        assert_eq!(file.devices_db.as_deref(), Some(Path::new("/etc/rd-mcp/devices.db")));
        assert!(file.devices_key.is_none());
        cfg.apply_file(file, &|_| false);
        assert_eq!(cfg.devices_db_path(), PathBuf::from("/etc/rd-mcp/devices.db"));
        assert_eq!(cfg.devices_key_path(), default_devices_key());
        // A flag given on the command line wins over the file.
        let cmd = Config::command();
        let matches = cmd.try_get_matches_from(["rd-mcp", "--devices-key", "/k/master.key", "--config", "/x"]).unwrap();
        let mut cfg = Config::from_arg_matches(&matches).unwrap();
        let from_cli = |n: &str| matches.value_source(n) == Some(clap::parser::ValueSource::CommandLine);
        cfg.apply_file(toml::from_str("devices_db = \"/f.db\"\ndevices_key = \"/f.key\"\n").unwrap(), &from_cli);
        assert_eq!(cfg.devices_db_path(), PathBuf::from("/f.db"), "not on the command line: file wins");
        assert_eq!(cfg.devices_key_path(), PathBuf::from("/k/master.key"));
    }

    #[test]
    fn config_file_rejects_unknown_keys_and_bad_values() {
        assert!(toml::from_str::<FileConfig>("idle_lease = 1").is_err());
        assert!(toml::from_str::<FileConfig>("[server]\npassword = \"x\"").is_err());
        assert!(toml::from_str::<FileConfig>("[server]\nhost = 1").is_err());
        assert!(toml::from_str::<FileConfig>("idle_lease_s = -1").is_err());
        assert!(toml::from_str::<FileConfig>("bind = \"nope\"").is_err());
        assert!(toml::from_str::<FileConfig>("").unwrap().server.is_none());
    }
}
