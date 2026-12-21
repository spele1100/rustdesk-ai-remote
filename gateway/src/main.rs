use std::sync::Arc;

use rd_mcp::{cli, config::Config, http, manager::Manager, mcp, policy::AgentIdentity};

fn main() {
    let cfg = Config::load().unwrap_or_else(|e| {
        eprintln!("rd-mcp: {e}");
        std::process::exit(2);
    });
    if cfg.mcp_config {
        if cfg.mcp_http {
            print!("{}", cli::mcp_http_config_json(cfg.listen, &cfg.mcp_path));
        } else {
            match std::env::current_exe() {
                Ok(exe) => print!("{}", cli::mcp_config_json(&exe, cfg.config.as_deref())),
                Err(e) => {
                    eprintln!("rd-mcp: cannot find the path of the running executable: {e}");
                    std::process::exit(2);
                }
            }
        }
        std::process::exit(0);
    }
    if cfg.doctor {
        use std::io::Write;
        let ok = cli::doctor(&cfg, &mut std::io::stdout().lock());
        let _ = std::io::stdout().flush();
        std::process::exit(if ok { 0 } else { 1 });
    }
    // Check auth configuration before spinning up the HTTP listener.
    if !cfg.mcp {
        let policy = rd_mcp::policy::PolicyRegistry::build(&cfg.token, &cfg.agents).unwrap_or_else(|e| {
            eprintln!("rd-mcp: {e}");
            std::process::exit(2);
        });
        if !policy.has_any_http_token() {
            eprintln!("rd-mcp: RDAI_TOKEN is not set (and no [[agents]] tokens are configured); refusing to start");
            std::process::exit(2);
        }
    } else if let Some(agent_name) = cfg.agent.as_deref() {
        let policy = rd_mcp::policy::PolicyRegistry::build(&cfg.token, &cfg.agents).unwrap_or_else(|e| {
            eprintln!("rd-mcp: {e}");
            std::process::exit(2);
        });
        if policy.by_name(agent_name).is_none() {
            eprintln!("rd-mcp: --agent '{agent_name}' not found in [[agents]] of --config");
            std::process::exit(2);
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio runtime");
    if let Err(e) = runtime.block_on(run(cfg)) {
        eprintln!("rd-mcp: {e}");
        std::process::exit(1);
    }
}

async fn run(cfg: Config) -> Result<(), String> {
    let mcp_mode = cfg.is_mcp();
    let stdio_agent = cfg.agent.clone();
    let manager = Arc::new(Manager::new(cfg)?);
    // Clients left running by an earlier gateway are attached before the API is served.
    manager.adopt_running_clients().await;
    tokio::spawn(manager.clone().reaper());
    if mcp_mode {
        let actor = match stdio_agent.as_deref() {
            Some(name) => manager
                .policy()
                .by_name(name)
                .ok_or_else(|| format!("--agent '{name}' not found in [[agents]]"))?,
            None => AgentIdentity::Admin,
        };
        if let Err(e) = mcp::Gateway::with_actor(manager, actor).run().await {
            eprintln!("rd-mcp: {e}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    let listener = tokio::net::TcpListener::bind(manager.config().listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", manager.config().listen))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    println!("LISTENING {local}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    axum::serve(listener, http::router(manager)).await.map_err(|e| e.to_string())
}
