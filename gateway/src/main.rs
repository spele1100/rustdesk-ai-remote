use std::sync::Arc;

use rd_mcp::{cli, config::Config, http, manager::Manager, mcp};

fn main() {
    let cfg = Config::load().unwrap_or_else(|e| {
        eprintln!("rd-mcp: {e}");
        std::process::exit(2);
    });
    if cfg.mcp_config {
        // The only thing on stdout; --config, when given, goes into the snippet.
        match std::env::current_exe() {
            Ok(exe) => print!("{}", cli::mcp_config_json(&exe, cfg.config.as_deref())),
            Err(e) => {
                eprintln!("rd-mcp: cannot find the path of the running executable: {e}");
                std::process::exit(2);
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
    if cfg.self_update {
        let mut opts = rd_mcp::self_update::SelfUpdateOptions::default();
        if let Some(r) = cfg.update_repo.clone() {
            opts.repo = r;
        }
        if let Some(u) = cfg.update_url.clone() {
            opts.base_url = Some(u);
        }
        opts.target_version = cfg.self_update_version.clone();
        opts.check_only = cfg.self_update_check;
        opts.force = cfg.self_update_force;
        opts.from_archive = cfg.self_update_from.clone();
        opts.install_to = cfg.install_to.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let mut stdout = std::io::stdout().lock();
        let res = rt.block_on(rd_mcp::self_update::run(opts, &mut stdout));
        use std::io::Write;
        let _ = stdout.flush();
        if let Err(e) = res {
            eprintln!("rd-mcp: self-update failed: {e}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    // The MCP stdio mode has no listener: whoever owns the pipe owns the server. No token needed.
    if !cfg.mcp && cfg.token.trim().is_empty() {
        eprintln!("rd-mcp: RDAI_TOKEN is not set; refusing to start");
        std::process::exit(2);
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
    let manager = Arc::new(Manager::new(cfg)?);
    // Clients left running by an earlier gateway are attached before the API is served.
    manager.adopt_running_clients().await;
    tokio::spawn(manager.clone().reaper());
    if mcp_mode {
        // Exit from here, not by dropping the runtime: a stdin read that is still pending would hold the shutdown.
        if let Err(e) = mcp::Gateway::new(manager).run().await {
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
