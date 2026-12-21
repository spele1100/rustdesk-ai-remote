//! The two convenience flags: `--mcp-config` (the MCP host config snippet as JSON) and `--doctor`
//! (a non-interactive health check). Neither starts a session nor contacts any server.

use std::path::{Path, PathBuf};

use crate::config::{self, Config};

/// Key of the server entry in the `--mcp-config` snippet.
pub const MCP_SERVER_KEY: &str = "rd-mcp";

/// The JSON for `--mcp-config`: an `mcpServers` object with one entry that runs `exe --mcp`,
/// plus `--config <path>` when a config file is given. One line, nothing else.
pub fn mcp_config_json(exe: &Path, config: Option<&Path>) -> String {
    let mut args = vec!["--mcp".to_string()];
    if let Some(c) = config {
        args.push("--config".to_string());
        args.push(c.to_string_lossy().into_owned());
    }
    let entry = serde_json::json!({
        "command": exe.to_string_lossy(),
        "args": args,
    });
    format!("{}\n", serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": { MCP_SERVER_KEY: entry } })).expect("json"))
}

/// The JSON for `--mcp-config --mcp-http`: a Streamable HTTP MCP client config entry.
pub fn mcp_http_config_json(listen: std::net::SocketAddr, mcp_path: &str) -> String {
    mcp_http_config_json_with_tls(listen, mcp_path, false)
}

/// Same as [`mcp_http_config_json`] with explicit `https` toggle when TLS is configured.
pub fn mcp_http_config_json_with_tls(listen: std::net::SocketAddr, mcp_path: &str, tls: bool) -> String {
    let scheme = if tls { "https" } else { "http" };
    let url = format!("{scheme}://{listen}{mcp_path}");
    let entry = serde_json::json!({
        "url": url,
        "headers": {
            "Authorization": "Bearer ${RDAI_TOKEN}"
        }
    });
    format!(
        "{}\n",
        serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": { MCP_SERVER_KEY: entry } })).expect("json")
    )
}
/// Emit a client-specific MCP configuration snippet for `--mcp-config --mcp-config-client <name>`.
/// Supported clients: `generic`, `claude`, `codex`, `gemini`, `opencode`.
pub fn mcp_config_for_client(
    client: &str,
    exe: &Path,
    config: Option<&Path>,
    http: Option<(std::net::SocketAddr, &str, bool)>,
) -> Result<String, String> {
    let args = mcp_config_args(config);
    let exe_str = exe.to_string_lossy();
    let http_url = |listen: std::net::SocketAddr, path: &str, tls: bool| {
        let scheme = if tls { "https" } else { "http" };
        format!("{scheme}://{listen}{path}")
    };
    match client.trim().to_ascii_lowercase().as_str() {
        "generic" | "" => Ok(match http {
            Some((listen, path, tls)) => mcp_http_config_json_with_tls(listen, path, tls),
            None => mcp_config_json(exe, config),
        }),
        "claude" => {
            let entry = match http {
                Some((listen, path, tls)) => serde_json::json!({
                    "type": "http",
                    "url": http_url(listen, path, tls),
                    "headers": { "Authorization": "Bearer ${RDAI_TOKEN}" }
                }),
                None => serde_json::json!({
                    "type": "stdio",
                    "command": exe_str,
                    "args": args,
                }),
            };
            Ok(format!(
                "{}\n",
                serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": { MCP_SERVER_KEY: entry }
                }))
                .expect("json")
            ))
        }
        "gemini" => {
            let entry = match http {
                Some((listen, path, tls)) => serde_json::json!({
                    "httpUrl": http_url(listen, path, tls),
                    "headers": { "Authorization": "Bearer ${RDAI_TOKEN}" }
                }),
                None => serde_json::json!({
                    "command": exe_str,
                    "args": args
                }),
            };
            Ok(format!(
                "{}\n",
                serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": { MCP_SERVER_KEY: entry }
                }))
                .expect("json")
            ))
        }
        "opencode" => {
            let entry = match http {
                Some((listen, path, tls)) => serde_json::json!({
                    "type": "remote",
                    "url": http_url(listen, path, tls),
                    "headers": { "Authorization": "Bearer {env:RDAI_TOKEN}" },
                    "enabled": true
                }),
                None => {
                    let mut cmd = vec![exe_str.into_owned()];
                    cmd.extend(args);
                    serde_json::json!({
                        "type": "local",
                        "command": cmd,
                        "enabled": true
                    })
                }
            };
            Ok(format!(
                "{}\n",
                serde_json::to_string_pretty(&serde_json::json!({
                    "mcp": { MCP_SERVER_KEY: entry }
                }))
                .expect("json")
            ))
        }
        "codex" => {
            if let Some((listen, path, tls)) = http {
                let url = toml::Value::String(http_url(listen, path, tls)).to_string();
                Ok(format!(
                    "[mcp_servers.{MCP_SERVER_KEY}]\nurl = {url}\nbearer_token_env_var = \"RDAI_TOKEN\"\n"
                ))
            } else {
                let cmd_toml = toml::Value::String(exe_str.into_owned()).to_string();
                let args_toml = args
                    .iter()
                    .map(|a| toml::Value::String(a.clone()).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                Ok(format!(
                    "[mcp_servers.{MCP_SERVER_KEY}]\ncommand = {cmd_toml}\nargs = [{args_toml}]\n"
                ))
            }
        }
        other => Err(format!(
            "unsupported --mcp-config-client \"{other}\"; allowed: generic, claude, codex, gemini, opencode"
        )),
    }
}

/// The arguments `mcp_config_json` puts in the snippet (unit-tested separately from the JSON).
pub fn mcp_config_args(config: Option<&Path>) -> Vec<String> {
    let mut args = vec!["--mcp".to_string()];
    if let Some(c) = config {
        args.extend(["--config".to_string(), c.to_string_lossy().into_owned()]);
    }
    args
}

/// `rd-mcp --doctor`. Prints human-readable lines and returns whether everything is OK.
pub fn doctor(cfg: &Config, out: &mut dyn std::io::Write) -> bool {
    let _ = writeln!(out, "{} {}", config::PRODUCT_NAME, crate::VERSION);
    let mut ok = true;
    match client_binary(cfg) {
        ClientBinary::Default { path } => {
            let _ = writeln!(out, "client command: not configured, using the default (client binary next to rd-mcp)");
            let _ = writeln!(out, "client binary: {}", path.display());
            ok &= check_binary(&path, out);
        }
        ClientBinary::Path { path, template } => {
            let _ = writeln!(out, "client command: {template}");
            let _ = writeln!(out, "client binary: {}", path.display());
            ok &= check_binary(&path, out);
        }
        ClientBinary::NotFound { program, template } => {
            let _ = writeln!(out, "client command: {template}");
            let _ = writeln!(out, "client binary: {program}: not found in PATH");
            ok = false;
        }
    }
    // The password must not be part of the client command: it goes to the child on its stdin.
    if let Err(e) = config::check_client_command(cfg.client_command()) {
        let _ = writeln!(out, "client command: FAIL: {e}");
        ok = false;
    }
    // The device store is only looked at, never created, and nothing encrypted is shown.
    ok &= device_store_report(cfg, out);
    ok &= decision_model_report(cfg, out);
    let _ = writeln!(out, "result: {}", if ok { "OK" } else { "FAILED" });
    ok
}

/// Print the built-in catalog of supported System-1 decision models.
pub fn list_decision_models(out: &mut dyn std::io::Write) {
    let _ = writeln!(out, "{:<14} {:<18} {:<36} NOTES", "PRESET", "SIZE", "HF REPO");
    for m in crate::decision::MODEL_CATALOG {
        let repo = if m.hf_repo.is_empty() { "(cloud API)" } else { m.hf_repo };
        let _ = writeln!(out, "{:<14} {:<18} {:<36} {}", m.id, m.size_hint, repo, m.zero_shot_note);
    }
}

fn decision_model_report(cfg: &Config, out: &mut dyn std::io::Write) -> bool {
    let dm = &cfg.decision_model;
    if !dm.enabled {
        return true;
    }
    let mut ok = true;
    let _ = writeln!(
        out,
        "decision model: enabled (provider={}, model={}, endpoint={})",
        dm.provider.as_str(),
        dm.effective_model(),
        dm.effective_base_url()
    );
    if let Err(e) = dm.validate() {
        let _ = writeln!(out, "decision model: FAIL: {e}");
        ok = false;
    }
    if dm.provider != crate::decision::DecisionProvider::TypeSafe {
        if let Ok(dir) = crate::decision::model_local_dir(&dm.models_dir_path(), dm.effective_model()) {
            let present = crate::decision::is_model_present(&dir);
            let _ = writeln!(
                out,
                "decision model files: {} ({})",
                dir.display(),
                if present {
                    "present"
                } else if dm.auto_download {
                    "missing; will auto-download on startup"
                } else {
                    "missing; run --download-decision-model or set auto_download = true"
                }
            );
        }
    }
    ok
}

/// `--doctor`'s lines on the device store: the two paths, whether they exist, the key file's
/// mode and the number of devices. Never a password.
fn device_store_report(cfg: &Config, out: &mut dyn std::io::Write) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let db = cfg.devices_db_path();
    let key = cfg.devices_key_path();
    let mut ok = true;
    let _ = writeln!(out, "device store: {}", db.display());
    if db.exists() {
        let _ = writeln!(out, "device store: file exists");
        match crate::devices::row_count(&db) {
            Ok(n) => {
                let _ = writeln!(out, "device store: devices: {n}");
            }
            Err(e) => {
                let _ = writeln!(out, "device store: FAIL: cannot read it: {e}");
                ok = false;
            }
        }
        if key.exists() {
            let mode = std::fs::metadata(&key).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
            let private = crate::devices::is_private(&key).unwrap_or(false);
            let _ = writeln!(out, "device store master key: {} (mode {:04o}{})", key.display(), mode, if private { "" } else { ", WARNING: should be 0600" });
        } else {
            let _ = writeln!(out, "device store master key: {} MISSING: the stored passwords cannot be decrypted without it", key.display());
            ok = false;
        }
    } else {
        let _ = writeln!(out, "device store: file does not exist yet (created when a request first names a device)");
        let _ = writeln!(out, "device store master key: {}{}", key.display(), if key.exists() { "" } else { " (does not exist yet)" });
    }
    ok
}

enum ClientBinary {
    Default { path: PathBuf },
    Path { path: PathBuf, template: String },
    NotFound { program: String, template: String },
}

/// The first word of the client command in force, as an absolute path.
fn client_binary(cfg: &Config) -> ClientBinary {
    if cfg.uses_default_client_command() {
        return ClientBinary::Default { path: config::default_client_command_path() };
    }
    let template = cfg.client_command().to_string();
    let program = template.split_whitespace().next().unwrap_or("").to_string();
    let path = PathBuf::from(&program);
    let absolute = if path.is_absolute() {
        Some(path)
    } else if program.contains('/') {
        std::env::current_dir().ok().map(|d| d.join(path))
    } else {
        let found = std::env::var_os("PATH").and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join(&program))
                .find(|c| config::is_executable_file(c).unwrap_or(false))
        });
        found
    };
    match absolute {
        Some(path) => ClientBinary::Path { path, template },
        None => ClientBinary::NotFound { program, template },
    }
}

fn check_binary(path: &Path, out: &mut dyn std::io::Write) -> bool {
    match config::is_executable_file(path) {
        Ok(true) => {
            let _ = writeln!(out, "client binary: executable");
            true
        }
        Ok(false) => {
            let _ = writeln!(out, "client binary: NOT EXECUTABLE (no execute bit or not a regular file)");
            false
        }
        Err(e) => {
            let _ = writeln!(out, "client binary: MISSING ({e})");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use config::default_client_command_in;
    use std::path::Path;

    #[test]
    fn mcp_config_snippet_shape() {
        let text = mcp_config_json(Path::new("/opt/rd-mcp/rd-mcp"), None);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "mcpServers": { "rd-mcp": { "command": "/opt/rd-mcp/rd-mcp", "args": ["--mcp"] } } })
        );
        assert!(text.ends_with('\n') && text.trim_end().lines().count() > 1, "one pretty-printed JSON document");
        assert_eq!(mcp_config_args(None), ["--mcp"]);
        assert_eq!(
            mcp_config_args(Some(Path::new("/etc/rd-mcp/rd-mcp.toml"))),
            ["--mcp", "--config", "/etc/rd-mcp/rd-mcp.toml"]
        );
        let v: serde_json::Value =
            serde_json::from_str(&mcp_config_json(Path::new("/x/rd-mcp"), Some(Path::new("/etc/rd-mcp/rd-mcp.toml")))).unwrap();
        assert_eq!(v["mcpServers"]["rd-mcp"]["args"], serde_json::json!(["--mcp", "--config", "/etc/rd-mcp/rd-mcp.toml"]));
        assert_eq!(v["mcpServers"]["rd-mcp"]["command"], "/x/rd-mcp");
    }

    #[test]
    fn default_client_is_next_to_the_executable() {
        assert_eq!(
            default_client_command_in(Path::new("/home/u/.local/opt/rd-mcp")),
            format!("/home/u/.local/opt/rd-mcp/headless-client {}", config::DEFAULT_CLIENT_ARGS)
        );
        let mut cfg = Config::try_parse_from(["rd-mcp"]).unwrap();
        assert!(!cfg.uses_default_client_command(), "the default is not applied before load()");
        cfg.apply_default_client_command().unwrap();
        assert!(cfg.uses_default_client_command(), "after load()");
        let resolved = config::default_client_command_path();
        assert!(cfg.client_command().starts_with(&format!("{} ", resolved.display())), "{}", cfg.client_command());
        cfg.client_command = Some(format!("/elsewhere/{}", config::DEFAULT_CLIENT_ARGS));
        assert!(!cfg.uses_default_client_command());
    }

    #[test]
    fn doctor_output_for_missing_present_and_non_executable_client() {
        // 1. default, binary missing (the directory of this test binary has no headless-client)
        let mut cfg = Config::try_parse_from(["rd-mcp"]).unwrap();
        cfg.apply_default_client_command().unwrap();
        assert!(cfg.uses_default_client_command());
        let mut out = Vec::new();
        assert!(!doctor(&cfg, &mut out));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("using the default") && text.contains("MISSING") && text.ends_with("result: FAILED\n"), "{text}");

        // 2. configured, present and executable (this test binary itself)
        let exe = std::env::current_exe().unwrap();
        let cfg = Config::try_parse_from(["rd-mcp", "--client-command", &format!("{} --id {{target_id}}", exe.display())]).unwrap();
        let mut out = Vec::new();
        assert!(doctor(&cfg, &mut out));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(&exe.display().to_string()) && text.contains("executable") && text.ends_with("result: OK\n"), "{text}");

        // 3. a template that names the password: flagged, whatever the binary
        let cfg = Config::try_parse_from(["rd-mcp", "--client-command", &format!("{} --id {{target_id}} -P {{password}}", exe.display())]).unwrap();
        let mut out = Vec::new();
        assert!(!doctor(&cfg, &mut out));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("{password}") && text.contains(config::PASSWORD_STDIN_FLAG) && text.ends_with("result: FAILED\n"), "{text}");

        // 4. configured, exists but not executable
        let dir = std::env::temp_dir().join(format!("rd-mcp-unit-doctor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("client");
        std::fs::write(&f, "not a program").unwrap();
        let cfg = Config::try_parse_from(["rd-mcp", "--client-command", &format!("{} --id {{target_id}}", f.display())]).unwrap();
        let mut out = Vec::new();
        assert!(!doctor(&cfg, &mut out));
        assert!(String::from_utf8(out).unwrap().contains("NOT EXECUTABLE"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
