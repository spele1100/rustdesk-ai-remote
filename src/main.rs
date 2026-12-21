#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
fn main() {
    if !librustdesk::common::global_init() {
        eprintln!("Global initialization failed.");
        return;
    }
    librustdesk::common::test_rendezvous_server();
    librustdesk::common::test_nat_type();
    librustdesk::common::global_clean();
}

#[cfg(not(any(target_os = "android", target_os = "ios", feature = "flutter")))]
fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    if let Some(exit_code) = platform::handle_service_control() {
        return exit_code;
    }
    #[cfg(all(windows, not(feature = "inline")))]
    unsafe {
        winapi::um::shellscalingapi::SetProcessDpiAwareness(2);
    }
    // Preserve command failures, notably verified macOS offline update failures,
    // as a non-zero process exit status for CLI callers.
    let exit_code = match crate::core_main::core_main() {
        Some(crate::core_main::CoreMainAction::StartUi(mut args)) => {
            ui::start(&mut args);
            std::process::ExitCode::SUCCESS
        }
        Some(crate::core_main::CoreMainAction::ExitFailure(err)) => {
            eprintln!("Command failed: {err}");
            hbb_common::log::error!("Command failed: {err}");
            std::process::ExitCode::FAILURE
        }
        None => std::process::ExitCode::SUCCESS,
    };
    common::global_clean();
    exit_code
    if let Some(args) = librustdesk::core_main::core_main().as_mut() {
        librustdesk::ui::start(args);
    }
    librustdesk::common::global_clean();
}

// CLI mode - only compiled with --features cli
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios", feature = "flutter"))))]
fn main() {
    use std::sync::Arc;
    use librustdesk::*;
    use hbb_common::log;
    use clap::Command;

    if !common::global_init() {
        return;
    }

    let matches = Command::new("rustdesk")
        .version(VERSION)
        .about("RustDesk AI Remote - Headless Client")
        .arg(clap::Arg::new("headless").long("headless")
            .help("Run in headless mode with WebSocket API")
            .num_args(0))
        .arg(clap::Arg::new("id").long("id").help("Remote peer ID"))
        .arg(clap::Arg::new("password").long("password").short('P').help("Remote password"))
        .arg(clap::Arg::new("key").long("key").short('k').default_value(""))
        .arg(clap::Arg::new("ws-port").long("ws-port").default_value("8080"))
        .arg(clap::Arg::new("server").long("server").short('s'))
        .get_matches();

    use hbb_common::env_logger::*;
    init_from_env(Env::default().filter_or(DEFAULT_FILTER_ENV, "info"));

    if matches.get_flag("headless") {
        let id = matches.value_of("id").unwrap_or("");
        let password = matches.value_of("password").unwrap_or("");
        let ws_port: u16 = matches.value_of("ws-port").unwrap_or("8080").parse().unwrap_or(8080);
        let key = matches.value_of("key").unwrap_or("").to_owned();
        use hbb_common::config::LocalConfig;
        let token = LocalConfig::get_option("access_token");

        common::test_rendezvous_server();
        common::test_nat_type();

        log::info!("[headless] Starting headless mode connecting to {}", id);
        log::info!("[headless] WebSocket API on port {}", ws_port);

        headless_main(id, password, key, token, ws_port);
    } else if matches.is_present("server") {
        log::info!("id={}", hbb_common::config::Config::get_id());
        crate::start_server(true, false);
    } else {
        log::error!("Use --headless --id <PEER_ID> [--password <PASS>] [--ws-port 8080]");
    }
    common::global_clean();
}

#[cfg(feature = "cli")]
fn headless_main(id: &str, password: &str, key: String, token: String, ws_port: u16) {
    use std::sync::Arc;
    use librustdesk::*;
    use librustdesk::client::Client;
    use hbb_common::rendezvous_proto::ConnType;
    use hbb_common::tokio;
    use hbb_common::futures::SinkExt;
    use hbb_common::protobuf::Message as ProtoMsg;

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let bridge = Arc::new(ws_bridge::WsBridge::new());
        let (command_tx, mut command_rx) = tokio::sync::mpsc::unbounded_channel::<ws_bridge::WsCommand>();
        bridge.set_command_sender(command_tx);

        // Start WS server in background
        let bridge_clone = bridge.clone();
        tokio::spawn(async move {
            ws_bridge::start_ws_server(bridge_clone, ws_port).await;
        });

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Data>();
        let handler = headless::HeadlessSession::new(id, password, sender, bridge);

        log::info!("[headless] Connecting to {}...", id);

        match Client::start(id, &key, &token, ConnType::DEFAULT_CONN, handler.clone()).await {
            Err(err) => {
                log::error!("[headless] Failed to connect: {}", err);
            }
            Ok(stream_result) => {
                log::info!("[headless] Connected!");
                // stream_result is a complex tuple; we handle commands via the Data channel
                // and let the client io_loop manage the stream
                drop(stream_result);

                // Process WS commands
                loop {
                    tokio::select! {
                        cmd = command_rx.recv() => {
                            match cmd {
                                Some(ws_bridge::WsCommand::MouseMove { x, y }) => {
                                    client::send_mouse(
                                        crate::common::input::MOUSE_TYPE_MOVE,
                                        x, y, false, false, false, false, &handler);
                                }
                                Some(ws_bridge::WsCommand::Click { x, y, alt, ctrl, shift, command }) => {
                                    let down = crate::common::input::MOUSE_TYPE_DOWN
                                        | crate::common::input::MOUSE_BUTTON_LEFT << 3;
                                    let up = crate::common::input::MOUSE_TYPE_UP
                                        | crate::common::input::MOUSE_BUTTON_LEFT << 3;
                                    client::send_mouse(down, x, y, alt, ctrl, shift, command, &handler);
                                    client::send_mouse(up, x, y, alt, ctrl, shift, command, &handler);
                                }
                                Some(ws_bridge::WsCommand::RightClick { x, y, alt, ctrl, shift, command }) => {
                                    let down = crate::common::input::MOUSE_TYPE_DOWN
                                        | crate::common::input::MOUSE_BUTTON_RIGHT << 3;
                                    let up = crate::common::input::MOUSE_TYPE_UP
                                        | crate::common::input::MOUSE_BUTTON_RIGHT << 3;
                                    client::send_mouse(down, x, y, alt, ctrl, shift, command, &handler);
                                    client::send_mouse(up, x, y, alt, ctrl, shift, command, &handler);
                                }
                                Some(ws_bridge::WsCommand::KeyDown { key: k }) => {
                                    let mut ke = base::message_proto::KeyEvent::new();
                                    ke.set_key(k);
                                    ke.press = true;
                                    let mut msg = base::message_proto::Message::new();
                                    msg.set_key_event(ke);
                                    handler.send(Data::Message(msg));
                                }
                                Some(ws_bridge::WsCommand::KeyUp { key: k }) => {
                                    let mut ke = base::message_proto::KeyEvent::new();
                                    ke.set_key(k);
                                    ke.press = false;
                                    let mut msg = base::message_proto::Message::new();
                                    msg.set_key_event(ke);
                                    handler.send(Data::Message(msg));
                                }
                                Some(ws_bridge::WsCommand::KeyPress { key: k }) => {
                                    // down
                                    let mut ke1 = base::message_proto::KeyEvent::new();
                                    ke1.set_key(k.clone());
                                    ke1.press = true;
                                    let mut msg1 = base::message_proto::Message::new();
                                    msg1.set_key_event(ke1);
                                    handler.send(Data::Message(msg1));
                                    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
                                    // up
                                    let mut ke2 = base::message_proto::KeyEvent::new();
                                    ke2.set_key(k);
                                    ke2.press = false;
                                    let mut msg2 = base::message_proto::Message::new();
                                    msg2.set_key_event(ke2);
                                    handler.send(Data::Message(msg2));
                                }
                                Some(ws_bridge::WsCommand::Type { text, .. }) => {
                                    let mut ke = base::message_proto::KeyEvent::new();
                                    ke.set_seq(text);
                                    let mut msg = base::message_proto::Message::new();
                                    msg.set_key_event(ke);
                                    handler.send(Data::Message(msg));
                                }
                                Some(ws_bridge::WsCommand::Scroll { x, y, dy, .. }) => {
                                    let mask = crate::common::input::MOUSE_TYPE_WHEEL;
                                    client::send_mouse(mask, x, y, false, false, false, false, &handler);
                                }
                                _ => {}
                            }
                        }
                        data = receiver.recv() => {
                            match data {
                                Some(Data::Close) | None => {
                                    log::info!("[headless] Session closed");
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    });
}
