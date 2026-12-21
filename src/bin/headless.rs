//! Headless RustDesk client for AI-controlled remote desktop.
//!
//! Usage: headless-client --id <PEER_ID> [--password <PASS> | --password-stdin] [--ws-port 8080]
//!
//! `--password-stdin` reads the password from stdin (one line) so that it never shows up in
//! `ps`/`/proc/<pid>/cmdline`; `-P` keeps working for manual use.

use std::sync::Arc;
use librustdesk::*;
use librustdesk::client::{self, Client, Interface};
use librustdesk::headless::HeadlessSession;
use librustdesk::ws_bridge;
use base::message_proto::KeyboardMode;
use base::message_proto::{PointerDeviceEvent, TouchEvent};
use hbb_common::{
    allow_err,
    config::{self, LocalConfig, Config},
    log,
    protobuf::{Message as _, EnumOrUnknown},
    rendezvous_proto::ConnType,
    timeout,
    tokio,
    ResultType, Stream,
};
// hbb_common no longer re-exports the protobuf modules; they live in the base crate now.
use base::message_proto::*;

/// Supported incoming video codecs for headless frame capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoCodec {
    Vp9,
    Vp8,
    Av1,
    H264,
    H265,
}

/// Write VP8/VP9/AV1 frames to an IVF file for ffmpeg decoding.
fn write_ivf(path: &str, fourcc: &[u8; 4], frames: &[(Vec<u8>, i64)], width: i32, height: i32) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    f.write_all(b"DKIF")?;
    f.write_all(&0u16.to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(fourcc)?;
    f.write_all(&(width as u16).to_le_bytes())?;
    f.write_all(&(height as u16).to_le_bytes())?;
    f.write_all(&30u32.to_le_bytes())?;
    f.write_all(&1u32.to_le_bytes())?;
    f.write_all(&(frames.len() as u32).to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;

    for (data, pts) in frames {
        f.write_all(&((data.len()) as u32).to_le_bytes())?;
        f.write_all(&(*pts as u64).to_le_bytes())?;
        f.write_all(data)?;
    }
    Ok(())
}

/// Write raw Annex-B frames (H.264 / H.265) to an elementary stream file for ffmpeg decoding.
fn write_annexb(path: &str, frames: &[(Vec<u8>, i64)]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    for (data, _) in frames {
        f.write_all(data)?;
    }
    Ok(())
}

/// Structured auth payload accepted via `--auth-json-stdin` (zeroed after reading).
#[derive(Default, serde::Deserialize)]
struct StdinAuthPayload {
    #[serde(default)]
    password: String,
    #[serde(default)]
    os_username: String,
    #[serde(default)]
    os_password: String,
    #[serde(default)]
    totp: String,
    #[serde(default)]
    access_token: String,
}

fn main() {
    use clap::Command;

    if !common::global_init() {
        eprintln!("Global initialization failed.");
        return;
    }

    let matches = Command::new("headless-client")
        .version("0.2.0")
        .about("Headless RustDesk client for AI remote control")
        .arg(clap::Arg::new("id").long("id").required(true).help("Remote peer ID"))
        .arg(clap::Arg::new("password").long("password").short('P').help("Remote password"))
        .arg(clap::Arg::new("password-stdin").long("password-stdin").action(clap::ArgAction::SetTrue).conflicts_with_all(["password", "auth-json-stdin"]).help("Read the password from stdin (one line) instead of the command line"))
        .arg(clap::Arg::new("auth-json-stdin").long("auth-json-stdin").action(clap::ArgAction::SetTrue).conflicts_with_all(["password", "password-stdin"]).help("Read JSON auth object {password,os_username,os_password,totp,access_token} from stdin (one line)"))
        .arg(clap::Arg::new("key").long("key").short('k').default_value(""))
        .arg(clap::Arg::new("ws-port").long("ws-port").default_value("8080"))
        .arg(clap::Arg::new("ws-bind").long("ws-bind").default_value("127.0.0.1").help("WebSocket API bind address (default 127.0.0.1; 0.0.0.0 = all interfaces, no auth)"))
        .arg(clap::Arg::new("server").long("server").short('s').help("RustDesk rendezvous server (host:port)"))
        .get_matches();

    use hbb_common::env_logger::*;
    init_from_env(Env::default().filter_or(DEFAULT_FILTER_ENV, "info"));

    let id = matches.get_one::<String>("id").unwrap();
    let password_from_stdin = matches.get_flag("password-stdin");
    let auth_json_from_stdin = matches.get_flag("auth-json-stdin");
    let mut password = matches.get_one::<String>("password").cloned().unwrap_or_default();
    let ws_port: u16 = matches.get_one::<String>("ws-port").unwrap().parse().unwrap_or(8080);
    let key = matches.get_one::<String>("key").cloned().unwrap_or_default();
    let ws_bind = matches.get_one::<String>("ws-bind").cloned().unwrap_or_else(|| "127.0.0.1".to_owned());
    let server = matches.get_one::<String>("server").cloned().unwrap_or_default();
    let mut token = LocalConfig::get_option("access_token");

    if !server.is_empty() {
        Config::set_option("custom-rendezvous-server".to_owned(), server.clone());
        log::info!("[headless] Using rendezvous server: {}", server);
    }

    common::test_rendezvous_server();
    common::test_nat_type();

    log::info!("[headless] Connecting to {} (ws-port: {})", id, ws_port);

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let bridge = Arc::new(ws_bridge::WsBridge::new());
        bridge.set_target(id);
        bridge.set_server(&server);
        let (command_tx, mut command_rx) = tokio::sync::mpsc::unbounded_channel::<ws_bridge::WsCommand>();
        bridge.set_command_sender(command_tx);

        let bridge_for_ws = (*bridge).clone();
        tokio::spawn(async move {
            ws_bridge::start_ws_server(bridge_for_ws, &ws_bind, ws_port).await;
        });

        let mut os_username = String::new();
        let mut os_password = String::new();
        let mut totp_code = String::new();
        if auth_json_from_stdin {
            let line = tokio::task::spawn_blocking(read_password_from_stdin).await.unwrap_or_default();
            if let Ok(payload) = serde_json::from_str::<StdinAuthPayload>(&line) {
                password = payload.password;
                os_username = payload.os_username;
                os_password = payload.os_password;
                totp_code = payload.totp;
                if !payload.access_token.is_empty() {
                    token = payload.access_token;
                }
            }
        } else if password_from_stdin {
            password = tokio::task::spawn_blocking(read_password_from_stdin).await.unwrap_or_default();
        }
        log::info!(
            "[headless] Password source: {}",
            if auth_json_from_stdin { "auth-json-stdin" } else if password_from_stdin { "stdin" } else if password.is_empty() { "none" } else { "command line" }
        );

        // Spawn dedicated file-transfer worker (opens on-demand ConnType::FILE_TRANSFER streams
        // using the same peer credentials when file_list/download/upload/mkdir/remove is requested).
        let file_rx = bridge.take_file_op_requests();
        {
            let ft_id = id.clone();
            let ft_key = key.clone();
            let ft_token = token.clone();
            let ft_password = password.clone();
            let ft_os_user = os_username.clone();
            let ft_os_pass = os_password.clone();
            let ft_totp = totp_code.clone();
            let ft_bridge = bridge.clone();
            tokio::spawn(async move {
                run_file_transfer_worker(
                    file_rx,
                    ft_id,
                    ft_key,
                    ft_token,
                    ft_password,
                    ft_os_user,
                    ft_os_pass,
                    ft_totp,
                    ft_bridge,
                )
                .await;
            });
        }

        // Spawn dedicated terminal worker (opens ConnType::TERMINAL PTY streams on demand).
        let term_rx = bridge.take_terminal_op_requests();
        {
            let t_id = id.clone();
            let t_key = key.clone();
            let t_token = token.clone();
            let t_password = password.clone();
            let t_os_user = os_username.clone();
            let t_os_pass = os_password.clone();
            let t_totp = totp_code.clone();
            let t_bridge = bridge.clone();
            tokio::spawn(async move {
                run_terminal_worker(
                    term_rx,
                    t_id,
                    t_key,
                    t_token,
                    t_password,
                    t_os_user,
                    t_os_pass,
                    t_totp,
                    t_bridge,
                )
                .await;
            });
        }

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<client::Data>();
        let handler = HeadlessSession::with_os_credentials(
            id,
            &password,
            &os_username,
            &os_password,
            sender,
            bridge.clone(),
        );

        match Client::start(id, &key, &token, ConnType::DEFAULT_CONN, handler.clone()).await {
            Err(err) => {
                log::error!("[headless] Connection failed: {}", err);
                // Keep serving the WebSocket API so the failure can be read with `status`.
                bridge.set_disconnected(&format!("Connection failed: {}", err));
                std::future::pending::<()>().await;
            }
            Ok(((mut stream, direct, _pk, _kcp, _stream_type), (_feedback, _rendezvous_server))) => {
                log::info!("[headless] TCP connected, direct={}, authenticating...", direct);
                handler.update_direct(Some(direct));

                let mut authenticated = false;
                let mut waiting_for_accept = false;
                let mut totp_sent = false;
                let mut screen_w: i32 = 0;
                let mut screen_h: i32 = 0;
                // Frames since the newest keyframe (that keyframe first): a whole GOP is
                // needed to decode its last frame.
                let mut frame_buffer: Vec<(Vec<u8>, i64)> = Vec::new();
                let mut frame_codec = VideoCodec::Vp9;
                // When the newest frame in `frame_buffer` was received.
                let mut last_frame_at: Option<std::time::Instant> = None;
                // Set while waiting for the keyframe asked for with a refresh.
                let mut keyframe_requested = false;
                let mut decode_rx = bridge.take_frame_decode_requests();
                let bridge_for_decode = bridge.clone();
                let mut disconnect_reason = String::new();
                // Serialized command worker so timed input sequences (`DoubleClick`, `Drag`,
                // `KeyPress`, `Hotkey`, `NamedKey`, `ctrl_alt_del`) never stall the main
                // `select!` loop's outbound writes, video frame reads, or heartbeat handling.
                let (cmd_worker_tx, mut cmd_worker_rx) =
                    tokio::sync::mpsc::unbounded_channel::<ws_bridge::WsCommand>();
                {
                    let worker_handler = handler.clone();
                    let worker_bridge = bridge.clone();
                    tokio::spawn(async move {
                        while let Some(cmd) = cmd_worker_rx.recv().await {
                            handle_command_async(cmd, &worker_handler, &worker_bridge).await;
                        }
                    });
                }

                loop {
                    let read_timeout_ms: u64 = if waiting_for_accept && !authenticated { 120_000 } else { config::READ_TIMEOUT };
                    tokio::select! {
                        res = timeout(read_timeout_ms, stream.next()) => {
                            match res {
                                Err(_) => {
                                    if waiting_for_accept && !authenticated {
                                        log::error!("[headless] Timeout waiting for the remote user to accept");
                                        disconnect_reason = "Timeout waiting for the remote user to accept".to_string();
                                    } else {
                                        log::error!("[headless] Read timeout");
                                        disconnect_reason = "Read timeout".to_string();
                                    }
                                    break;
                                }
                                Ok(Some(Ok(bytes))) => {
                                    if authenticated { log::info!("[headless] Got {} bytes", bytes.len()); }
                                    if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                                        match msg_in.union {
                                            Some(message::Union::Hash(hash)) => {
                                                log::info!("[headless] Got hash challenge, authenticating...");
                                                handler.handle_hash(&password, hash, &mut Default::default(), &mut stream).await;
                                            }
                                            Some(message::Union::Auth2fa(_)) => {
                                                if !totp_code.is_empty() {
                                                    log::info!("[headless] Sending 2FA TOTP code...");
                                                    let mut msg = Message::new();
                                                    msg.set_auth_2fa(Auth2FA {
                                                        code: totp_code.clone(),
                                                        ..Default::default()
                                                    });
                                                    allow_err!(stream.send(&msg).await);
                                                } else {
                                                    log::error!("[headless] Peer requested 2FA code, but none was provided");
                                                }
                                            }
                                            Some(message::Union::LoginResponse(lr)) => {
                                                match lr.union {
                                                    Some(login_response::Union::Error(err)) => {
                                                        if err == client::REQUIRE_2FA && !totp_code.is_empty() && !totp_sent {
                                                            totp_sent = true;
                                                            log::info!("[headless] Peer requested 2FA; sending TOTP code...");
                                                            let mut msg = Message::new();
                                                            msg.set_auth_2fa(Auth2FA {
                                                                code: totp_code.clone(),
                                                                ..Default::default()
                                                            });
                                                            allow_err!(stream.send(&msg).await);
                                                            continue;
                                                        }
                                                        log::error!("[headless] Login error: {}", err);
                                                        let keep_going = handler.handle_login_error(&err);
                                                        if !keep_going {
                                                            disconnect_reason = format!("Login error: {}", err);
                                                            break;
                                                        }
                                                        // The session loop is still running here, so the state
                                                        // follows from the error text and the password mode.
                                                        if ws_bridge::login_attempt_state(!password.is_empty(), &err, true)
                                                            == ws_bridge::ConnState::AwaitingAccept
                                                        {
                                                            log::info!("[headless] Waiting for remote user to accept connection...");
                                                            waiting_for_accept = true;
                                                            bridge.set_state(ws_bridge::ConnState::AwaitingAccept);
                                                        }
                                                    }
                                                    Some(login_response::Union::PeerInfo(pi)) => {
                                                        let w = pi.displays.first().map(|d| d.width).unwrap_or(0);
                                                        let h = pi.displays.first().map(|d| d.height).unwrap_or(0);
                                                        screen_w = w;
                                                        screen_h = h;
                                                        handler.handle_peer_info(pi);
                                                        log::info!("[headless] Authenticated! {}x{}", w, h);
                                                        authenticated = true;
                                                        // Frames received before login completed are not kept.
                                                        frame_buffer.clear();
                                                        keyframe_requested = false;
                                                        // Request video refresh to start receiving frames
                                                        let refresh_msg = client::LoginConfigHandler::refresh();
                                                        allow_err!(stream.send(&refresh_msg).await);
                                                        // Also send quality option to request video
                                                        let mut opt = OptionMessage::new();
                                                        opt.image_quality = EnumOrUnknown::new(ImageQuality::Balanced);
                                                        let mut misc_quality = Misc::new();
                                                        misc_quality.set_option(opt);
                                                        let mut quality_msg = Message::new();
                                                        quality_msg.set_misc(misc_quality);
                                                        allow_err!(stream.send(&quality_msg).await);
                                                        log::info!("[headless] Sent video refresh + quality request");
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            Some(message::Union::TestDelay(t)) => {
                                                handler.handle_test_delay(t, &mut stream).await;
                                            }
                                            Some(message::Union::Clipboard(cb)) => {
                                                if authenticated {
                                                    apply_incoming_clipboard(&cb, &bridge);
                                                }
                                            }
                                            Some(message::Union::MultiClipboards(mcb)) => {
                                                if authenticated {
                                                    for cb in &mcb.clipboards {
                                                        apply_incoming_clipboard(cb, &bridge);
                                                    }
                                                }
                                            }
                                            Some(message::Union::Misc(misc)) => {
                                                if authenticated {
                                                    if let Some(misc::Union::SwitchDisplay(sd)) = misc.union {
                                                        screen_w = sd.width;
                                                        screen_h = sd.height;
                                                        bridge.set_active_display(sd.display);
                                                        if sd.display >= 0 {
                                                            bridge.update_screen_size(sd.display as usize, sd.width, sd.height);
                                                        }
                                                        frame_buffer.clear();
                                                        keyframe_requested = false;
                                                        bridge.invalidate_decoded_frame();
                                                        log::info!("[headless] Display switched to {} ({}x{})", sd.display, sd.width, sd.height);
                                                    }
                                                }
                                            }
                                            Some(message::Union::VideoFrame(vf)) => {
                                                if authenticated {
                                                    let incoming: Option<(VideoCodec, &[EncodedVideoFrame])> = if !vf.vp9s().frames.is_empty() {
                                                        Some((VideoCodec::Vp9, &vf.vp9s().frames))
                                                    } else if !vf.vp8s().frames.is_empty() {
                                                        Some((VideoCodec::Vp8, &vf.vp8s().frames))
                                                    } else if !vf.h264s().frames.is_empty() {
                                                        Some((VideoCodec::H264, &vf.h264s().frames))
                                                    } else if !vf.h265s().frames.is_empty() {
                                                        Some((VideoCodec::H265, &vf.h265s().frames))
                                                    } else if !vf.av1s().frames.is_empty() {
                                                        Some((VideoCodec::Av1, &vf.av1s().frames))
                                                    } else {
                                                        None
                                                    };
                                                    if let Some((codec, frames)) = incoming {
                                                        if codec != frame_codec {
                                                            frame_buffer.clear();
                                                            frame_codec = codec;
                                                        }
                                                        bridge.note_frame_batch(screen_w, screen_h);
                                                        for frame in frames.iter() {
                                                            if frame.key {
                                                                frame_buffer.clear();
                                                                keyframe_requested = false;
                                                            }
                                                            frame_buffer.push((frame.data.to_vec(), frame.pts));
                                                        }
                                                        last_frame_at = Some(std::time::Instant::now());
                                                        if frame_buffer.len() > MAX_GOP_FRAMES && !keyframe_requested {
                                                            log::info!("[headless] {} frames since the last keyframe: requesting a new one", frame_buffer.len());
                                                            keyframe_requested = true;
                                                            allow_err!(stream.send(&client::LoginConfigHandler::refresh()).await);
                                                        }
                                                    }
                                                }
                                            }
                                            Some(_msg) => {
                                                if authenticated {
                                                    // Log which message type field number
                                                    log::info!("[headless] unhandled message, union is some");
                                                }
                                            }
                                            None => {}
                                        }
                                    } else {
                                        if authenticated { log::warn!("[headless] Failed to parse {} bytes as message", bytes.len()); }
                                    }
                                }
                                Ok(Some(Err(err))) => {
                                    log::error!("[headless] Stream error: {}", err);
                                    disconnect_reason = if waiting_for_accept && !authenticated {
                                        format!("Remote peer closed the connection before accepting: {}", err)
                                    } else {
                                        format!("Stream error: {}", err)
                                    };
                                    break;
                                }
                                Ok(None) => {
                                    log::info!("[headless] Stream closed");
                                    disconnect_reason = if waiting_for_accept && !authenticated {
                                        "Remote peer closed the connection before accepting".to_string()
                                    } else {
                                        "Stream closed".to_string()
                                    };
                                    break;
                                }
                            }
                        }
                        req = decode_rx.recv() => {
                            // `screenshot`: reuse cached decoded PNG when no new frame batch arrived.
                            if let Some(reply) = req {
                                if bridge_for_decode.is_decoded_current() {
                                    let _ = reply.send(Ok(()));
                                } else {
                                    let frames = frame_buffer.clone();
                                    let codec = frame_codec;
                                    let out_path = ws_bridge::frame_png_path();
                                    let at = last_frame_at;
                                    let gen = bridge_for_decode.frame_generation();
                                    let bridge = bridge_for_decode.clone();
                                    tokio::task::spawn_blocking(move || {
                                        let res = match at {
                                            None => Err("No frame yet".to_owned()),
                                            Some(frame_at) => decode_latest_frame(codec, &frames, screen_w, screen_h, &out_path)
                                                .map_err(|e| e.to_string())
                                                .and_then(|maybe_bytes| match maybe_bytes {
                                                    Some(bytes) => Ok((frame_at, bytes)),
                                                    None => Err("No frame yet".to_owned()),
                                                }),
                                        };
                                        match res {
                                            Ok((frame_at, bytes)) => {
                                                bridge.note_frame_decoded_bytes(frame_at, gen, bytes);
                                                let _ = reply.send(Ok(()));
                                            }
                                            Err(e) => {
                                                let _ = reply.send(Err(e));
                                            }
                                        }
                                    });
                                }
                            }
                        }
                        cmd = command_rx.recv() => {
                            match cmd {
                                Some(ws_bridge::WsCommand::ScreenSize) => {
                                    // Already handled by ws_bridge
                                }
                                Some(cmd) => {
                                    if authenticated {
                                        let _ = cmd_worker_tx.send(cmd);
                                    }
                                }
                                None => {
                                    break;
                                }
                            }
                        }
                        data = receiver.recv() => {
                            match data {
                                Some(client::Data::Message(msg)) => {
                                    log::info!("[headless] Forwarding message to peer: {:?}",
                                        msg.union.as_ref().map(describe_message));
                                    allow_err!(stream.send(&msg).await);
                                }
                                Some(client::Data::Close) | None => {
                                    log::info!("[headless] Session closed");
                                    disconnect_reason = "Session closed".to_string();
                                    break;
                                }
                                Some(client::Data::Login((os_user, os_pass, pass, remember))) => {
                                    handler.handle_login_from_ui(
                                        os_user, os_pass, pass, remember, &mut Default::default(), &mut stream
                                    ).await;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                // The session loop ended: report why, drop receivers so ws_bridge
                // rejects new commands/decodes immediately, and keep serving
                // `status` until the process is killed.
                bridge.set_disconnected(&disconnect_reason);
                drop(cmd_worker_tx);
                drop(command_rx);
                drop(decode_rx);
                std::future::pending::<()>().await;
            }
        }
    });

    common::global_clean();
}

/// Apply incoming `Clipboard` protobuf (supports both UTF-8 text and PNG image clipboard).
fn apply_incoming_clipboard(cb: &Clipboard, bridge: &ws_bridge::WsBridge) {
    use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
    let bytes: Vec<u8> = if cb.compress {
        hbb_common::compress::decompress(&cb.content)
    } else {
        cb.content.to_vec()
    };
    match cb.format.enum_value() {
        Ok(ClipboardFormat::Text) => {
            if let Ok(text) = String::from_utf8(bytes) {
                bridge.set_clipboard_text(text);
            }
        }
        Ok(ClipboardFormat::ImagePng) => {
            bridge.set_clipboard_image_b64(Some(STANDARD.encode(&bytes)));
        }
        _ => {}
    }
}

/// Terminal worker: handles `TerminalOp`s over an on-demand `ConnType::TERMINAL` PTY connection.
async fn run_terminal_worker(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<ws_bridge::TerminalOpRequest>,
    id: String,
    key: String,
    token: String,
    password: String,
    os_username: String,
    os_password: String,
    totp_code: String,
    bridge: Arc<ws_bridge::WsBridge>,
) {
    let mut active_stream: Option<Stream> = None;
    let mut terminal_open = false;

    while let Some(req) = rx.recv().await {
        let resp = match req.op {
            ws_bridge::TerminalOp::Close => {
                if let Some(mut s) = active_stream.take() {
                    let mut action = TerminalAction::new();
                    action.set_close(CloseTerminal { terminal_id: 1, ..Default::default() });
                    let mut msg = Message::new();
                    msg.set_terminal_action(action);
                    let _ = s.send(&msg).await;
                }
                terminal_open = false;
                serde_json::json!({"type": "ok"})
            }
            ws_bridge::TerminalOp::Open { rows, cols } => {
                match ensure_terminal_stream(
                    &mut active_stream,
                    &mut terminal_open,
                    rows,
                    cols,
                    &id,
                    &key,
                    &token,
                    &password,
                    &os_username,
                    &os_password,
                    &totp_code,
                    bridge.clone(),
                )
                .await
                {
                    Ok(()) => serde_json::json!({"type": "ok", "terminal_id": 1, "rows": rows, "cols": cols}),
                    Err(e) => serde_json::json!({"type": "error", "message": e}),
                }
            }
            ws_bridge::TerminalOp::Write { data } => {
                if let Err(e) = ensure_terminal_stream(
                    &mut active_stream,
                    &mut terminal_open,
                    24,
                    80,
                    &id,
                    &key,
                    &token,
                    &password,
                    &os_username,
                    &os_password,
                    &totp_code,
                    bridge.clone(),
                )
                .await
                {
                    serde_json::json!({"type": "error", "message": e})
                } else if let Some(s) = active_stream.as_mut() {
                    let mut td = TerminalData::new();
                    td.terminal_id = 1;
                    td.data = data.into_bytes().into();
                    let mut action = TerminalAction::new();
                    action.set_data(td);
                    let mut msg = Message::new();
                    msg.set_terminal_action(action);
                    match s.send(&msg).await {
                        Ok(()) => serde_json::json!({"type": "ok"}),
                        Err(e) => {
                            active_stream = None;
                            terminal_open = false;
                            serde_json::json!({"type": "error", "message": format!("terminal write failed: {e}")})
                        }
                    }
                } else {
                    serde_json::json!({"type": "error", "message": "terminal not open"})
                }
            }
            ws_bridge::TerminalOp::Read { timeout_ms } => {
                if let Some(s) = active_stream.as_mut() {
                    let (out, closed) = read_terminal_output(s, timeout_ms, None).await;
                    if closed {
                        active_stream = None;
                        terminal_open = false;
                    }
                    serde_json::json!({"type": "terminal_output", "output": out, "closed": closed})
                } else {
                    serde_json::json!({"type": "error", "message": "terminal not open"})
                }
            }
            ws_bridge::TerminalOp::Exec { command, timeout_ms } => {
                if let Err(e) = ensure_terminal_stream(
                    &mut active_stream,
                    &mut terminal_open,
                    24,
                    120,
                    &id,
                    &key,
                    &token,
                    &password,
                    &os_username,
                    &os_password,
                    &totp_code,
                    bridge.clone(),
                )
                .await
                {
                    serde_json::json!({"type": "error", "message": e})
                } else if let Some(s) = active_stream.as_mut() {
                    let nonce = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let marker = format!("__RDMCP_DONE_{nonce}__");
                    // Split the marker literal across quotes so PTY echo never matches `{marker}:<digits>`.
                    let wrapped = format!(
                        "{command}; printf '\\n%s%s:%d\\n' '__RDMCP_DONE_' '{nonce}__' \"$?\"\n"
                    );
                    let mut td = TerminalData::new();
                    td.terminal_id = 1;
                    td.data = wrapped.into_bytes().into();
                    let mut action = TerminalAction::new();
                    action.set_data(td);
                    let mut msg = Message::new();
                    msg.set_terminal_action(action);
                    if let Err(e) = s.send(&msg).await {
                        active_stream = None;
                        terminal_open = false;
                        serde_json::json!({"type": "error", "message": format!("terminal exec send failed: {e}")})
                    } else {
                        let (out, closed) = read_terminal_output(s, timeout_ms, Some(&marker)).await;
                        if closed {
                            active_stream = None;
                            terminal_open = false;
                        }
                        let mut exit_code: Option<i32> = None;
                        let mut cleaned = String::new();
                        for line in out.lines() {
                            if let Some(code) = parse_terminal_marker_line(line, &marker) {
                                exit_code = Some(code);
                                continue;
                            }
                            if line.contains(&marker) || line.contains("'__RDMCP_DONE_'") {
                                continue;
                            }
                            cleaned.push_str(line);
                            cleaned.push('\n');
                        }
                        serde_json::json!({
                            "type": "terminal_exec",
                            "output": cleaned,
                            "exit_code": exit_code,
                        })
                    }
                } else {
                    serde_json::json!({"type": "error", "message": "terminal not open"})
                }
            }
        };
        let _ = req.reply.send(resp);
    }
}

async fn ensure_terminal_stream(
    slot: &mut Option<Stream>,
    is_open: &mut bool,
    rows: i32,
    cols: i32,
    id: &str,
    key: &str,
    token: &str,
    password: &str,
    os_username: &str,
    os_password: &str,
    totp_code: &str,
    bridge: Arc<ws_bridge::WsBridge>,
) -> Result<(), String> {
    if slot.is_some() && *is_open {
        return Ok(());
    }
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<client::Data>();
    let handler = HeadlessSession::with_os_credentials(id, password, os_username, os_password, sender, bridge);
    handler.get_lch().write().unwrap().initialize(
        id.to_owned(),
        ConnType::TERMINAL,
        None,
        false,
        None,
        None,
        None,
        "",
    );
    let mut stream = Client::start(id, key, token, ConnType::TERMINAL, handler.clone())
        .await
        .map_err(|e| format!("terminal connect failed: {e}"))?
        .0
        .0;

    let mut authed = false;
    let mut totp_sent = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !authed && tokio::time::Instant::now() < deadline {
        tokio::select! {
            res = timeout(5_000, stream.next()) => match res {
                Ok(Some(Ok(bytes))) => {
                    if let Ok(m) = Message::parse_from_bytes(&bytes) {
                        match m.union {
                            Some(message::Union::Hash(hash)) => {
                                handler.handle_hash(password, hash, &mut Default::default(), &mut stream).await;
                            }
                            Some(message::Union::Auth2fa(_)) => {
                                if !totp_code.is_empty() {
                                    let mut msg = Message::new();
                                    msg.set_auth_2fa(Auth2FA {
                                        code: totp_code.to_string(),
                                        ..Default::default()
                                    });
                                    allow_err!(stream.send(&msg).await);
                                }
                            }
                            Some(message::Union::LoginResponse(lr)) => match lr.union {
                                Some(login_response::Union::PeerInfo(_)) => authed = true,
                                Some(login_response::Union::Error(e)) => {
                                    if e == client::REQUIRE_2FA && !totp_code.is_empty() && !totp_sent {
                                        totp_sent = true;
                                        let mut msg = Message::new();
                                        msg.set_auth_2fa(Auth2FA {
                                            code: totp_code.to_string(),
                                            ..Default::default()
                                        });
                                        allow_err!(stream.send(&msg).await);
                                    } else {
                                        return Err(format!("terminal login failed: {e}"));
                                    }
                                }
                                _ => {}
                            },
                            Some(message::Union::TestDelay(t)) => {
                                handler.handle_test_delay(t, &mut stream).await;
                            }
                            _ => {}
                        }
                    }
                }
                _ => return Err("terminal auth stream closed".into()),
            },
            data = receiver.recv() => {
                if let Some(client::Data::Login((u, p, pass, rem))) = data {
                    handler.handle_login_from_ui(u, p, pass, rem, &mut Default::default(), &mut stream).await;
                }
            }
        }
    }
    if !authed {
        return Err("terminal auth timed out".into());
    }

    let mut action = TerminalAction::new();
    action.set_open(OpenTerminal {
        terminal_id: 1,
        rows: rows.max(1) as u32,
        cols: cols.max(1) as u32,
        ..Default::default()
    });
    let mut msg = Message::new();
    msg.set_terminal_action(action);
    stream.send(&msg).await.map_err(|e| format!("terminal open failed: {e}"))?;
    *slot = Some(stream);
    *is_open = true;
    Ok(())
}

fn parse_terminal_marker_line(line: &str, marker: &str) -> Option<i32> {
    let prefix = format!("{marker}:");
    let pos = line.find(&prefix)?;
    let rest = line[pos + prefix.len()..].trim();
    if rest.is_empty() {
        return None;
    }
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse::<i32>().ok()
}

async fn read_terminal_output(stream: &mut Stream, timeout_ms: u64, stop_marker: Option<&str>) -> (String, bool) {
    let mut out = String::new();
    let mut closed = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.max(100));
    while tokio::time::Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let wait_ms = rem.as_millis().min(500) as u64;
        if wait_ms == 0 {
            break;
        }
        match timeout(wait_ms, stream.next()).await {
            Ok(Some(Ok(bytes))) => {
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::TerminalResponse(tr)) = m.union {
                        match tr.union {
                            Some(terminal_response::Union::Data(td)) => {
                                let raw: Vec<u8> = if td.compressed {
                                    hbb_common::compress::decompress(&td.data)
                                } else {
                                    td.data.to_vec()
                                };
                                out.push_str(&String::from_utf8_lossy(&raw));
                                if let Some(marker) = stop_marker {
                                    if out.lines().any(|l| parse_terminal_marker_line(l, marker).is_some()) {
                                        break;
                                    }
                                }
                            }
                            Some(terminal_response::Union::Error(e)) => {
                                out.push_str(&format!("\n[terminal error] {}\n", e.message));
                                break;
                            }
                            Some(terminal_response::Union::Closed(_)) => {
                                closed = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(None) | Ok(Some(Err(_))) => {
                closed = true;
                break;
            }
            Err(_) => {
                if stop_marker.is_none() && !out.is_empty() {
                    break;
                }
            }
        }
    }
    (out, closed)
}

/// File-transfer worker: handles `FileOpRequest`s over an on-demand `ConnType::FILE_TRANSFER`
/// RustDesk session (RustDesk peers only process `FileAction` on `FILE_TRANSFER` connections).
async fn run_file_transfer_worker(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<ws_bridge::FileOpRequest>,
    id: String,
    key: String,
    token: String,
    password: String,
    os_username: String,
    os_password: String,
    totp_code: String,
    bridge: Arc<ws_bridge::WsBridge>,
) {
    let mut job_seq: i32 = 1;
    while let Some(req) = rx.recv().await {
        job_seq = job_seq.wrapping_add(1).max(1);
        let resp = execute_file_op(
            req.op,
            job_seq,
            &id,
            &key,
            &token,
            &password,
            &os_username,
            &os_password,
            &totp_code,
            bridge.clone(),
        )
        .await;
        let _ = req.reply.send(resp);
    }
}

async fn execute_file_op(
    op: ws_bridge::FileOp,
    job_id: i32,
    id: &str,
    key: &str,
    token: &str,
    password: &str,
    os_username: &str,
    os_password: &str,
    totp_code: &str,
    bridge: Arc<ws_bridge::WsBridge>,
) -> serde_json::Value {
    use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<client::Data>();
    let handler = HeadlessSession::with_os_credentials(id, password, os_username, os_password, sender, bridge);
    handler.get_lch().write().unwrap().initialize(
        id.to_owned(),
        ConnType::FILE_TRANSFER,
        None,
        false,
        None,
        None,
        None,
        "",
    );

    let mut stream = match Client::start(id, key, token, ConnType::FILE_TRANSFER, handler.clone()).await {
        Ok(((stream, _, _, _, _), _)) => stream,
        Err(e) => return serde_json::json!({"type": "error", "message": format!("File transfer connect failed: {e}")}),
    };

    // Authenticate the FILE_TRANSFER stream.
    let mut authed = false;
    let mut totp_sent = false;
    let auth_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !authed && tokio::time::Instant::now() < auth_deadline {
        tokio::select! {
            res = timeout(5_000, stream.next()) => {
                match res {
                    Ok(Some(Ok(bytes))) => {
                        if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                            match msg_in.union {
                                Some(message::Union::Hash(hash)) => {
                                    handler.handle_hash(password, hash, &mut Default::default(), &mut stream).await;
                                }
                                Some(message::Union::Auth2fa(_)) => {
                                    if !totp_code.is_empty() {
                                        let mut msg = Message::new();
                                        msg.set_auth_2fa(Auth2FA {
                                            code: totp_code.to_string(),
                                            ..Default::default()
                                        });
                                        allow_err!(stream.send(&msg).await);
                                    }
                                }
                                Some(message::Union::LoginResponse(lr)) => match lr.union {
                                    Some(login_response::Union::PeerInfo(_)) => authed = true,
                                    Some(login_response::Union::Error(e)) => {
                                        if e == client::REQUIRE_2FA && !totp_code.is_empty() && !totp_sent {
                                            totp_sent = true;
                                            let mut msg = Message::new();
                                            msg.set_auth_2fa(Auth2FA {
                                                code: totp_code.to_string(),
                                                ..Default::default()
                                            });
                                            allow_err!(stream.send(&msg).await);
                                        } else {
                                            return serde_json::json!({"type": "error", "message": format!("File transfer login failed: {e}")});
                                        }
                                    }
                                    _ => {}
                                },
                                Some(message::Union::TestDelay(t)) => {
                                    handler.handle_test_delay(t, &mut stream).await;
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => return serde_json::json!({"type": "error", "message": "File transfer auth stream closed"}),
                }
            }
            data = receiver.recv() => {
                if let Some(client::Data::Login((os_user, os_pass, pass, remember))) = data {
                    handler.handle_login_from_ui(os_user, os_pass, pass, remember, &mut Default::default(), &mut stream).await;
                }
            }
        }
    }
    if !authed {
        return serde_json::json!({"type": "error", "message": "File transfer auth timed out"});
    }

    // Send the requested FileAction and collect FileResponse.
    match op {
        ws_bridge::FileOp::List { path, include_hidden } => {
            let mut msg = Message::new();
            let mut fa = FileAction::new();
            fa.set_read_dir(ReadDir { path: path.clone(), include_hidden, ..Default::default() });
            msg.set_file_action(fa);
            if let Err(e) = stream.send(&msg).await {
                return serde_json::json!({"type": "error", "message": format!("send failed: {e}")});
            }
            while let Ok(Some(Ok(bytes))) = timeout(15_000, stream.next()).await {
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::FileResponse(fr)) = m.union {
                        match fr.union {
                            Some(file_response::Union::Dir(fd)) => {
                                let entries: Vec<serde_json::Value> = fd.entries.iter().map(|e| {
                                    serde_json::json!({
                                        "name": e.name,
                                        "is_dir": e.entry_type.enum_value() == Ok(FileType::Dir),
                                        "size": e.size,
                                        "modified_time": e.modified_time,
                                    })
                                }).collect();
                                return serde_json::json!({"type": "file_list", "path": fd.path, "entries": entries});
                            }
                            Some(file_response::Union::Error(e)) => {
                                return serde_json::json!({"type": "error", "message": e.error});
                            }
                            _ => {}
                        }
                    }
                }
            }
            serde_json::json!({"type": "error", "message": "Timed out waiting for directory listing"})
        }
        ws_bridge::FileOp::Download { path, max_bytes } => {
            // RustDesk protocol: `FileAction::Send` asks the remote peer to send the file to us.
            let msg = base::fs::new_send(job_id, base::fs::JobType::Generic, path.clone(), 0, true);
            if let Err(e) = stream.send(&msg).await {
                return serde_json::json!({"type": "error", "message": format!("send failed: {e}")});
            }
            let mut data: Vec<u8> = Vec::new();
            while let Ok(Some(Ok(bytes))) = timeout(20_000, stream.next()).await {
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::FileResponse(fr)) = m.union {
                        match fr.union {
                            Some(file_response::Union::Block(b)) if b.id == job_id => {
                                let chunk: Vec<u8> = if b.compressed {
                                    hbb_common::compress::decompress(&b.data)
                                } else {
                                    b.data.to_vec()
                                };
                                if data.len() + chunk.len() > max_bytes {
                                    return serde_json::json!({"type": "error", "message": format!("File exceeds max_bytes ({max_bytes})")});
                                }
                                data.extend_from_slice(&chunk);
                            }
                            Some(file_response::Union::Done(d)) if d.id == job_id => {
                                return serde_json::json!({
                                    "type": "file_download",
                                    "path": path,
                                    "bytes": data.len(),
                                    "data_base64": STANDARD.encode(&data),
                                });
                            }
                            Some(file_response::Union::Error(e)) if e.id == job_id || e.id == 0 => {
                                return serde_json::json!({"type": "error", "message": e.error});
                            }
                            _ => {}
                        }
                    }
                }
            }
            serde_json::json!({"type": "error", "message": "Timed out downloading file"})
        }
        ws_bridge::FileOp::Upload { path, data_base64 } => {
            let raw = match STANDARD.decode(&data_base64) {
                Ok(b) => b,
                Err(e) => return serde_json::json!({"type": "error", "message": format!("Invalid base64: {e}")}),
            };
            // RustDesk protocol: `FileAction::Receive` announces destination directory + FileEntry,
            // followed by `FileResponse::Block` chunks and `FileResponse::Done`.
            let (dest_dir, file_name) = match path.rsplit_once(['/', '\\']) {
                Some((dir, name)) if !name.is_empty() => (dir.to_string(), name.to_string()),
                _ => (String::new(), path.clone()),
            };
            let entry = FileEntry {
                entry_type: FileType::File.into(),
                name: file_name,
                size: raw.len() as u64,
                ..Default::default()
            };
            let msg = base::fs::new_receive(job_id, dest_dir, 0, vec![entry], raw.len() as u64);
            if let Err(e) = stream.send(&msg).await {
                return serde_json::json!({"type": "error", "message": format!("send failed: {e}")});
            }
            // Send data in 128 KiB blocks followed by Done.
            for chunk in raw.chunks(128 * 1024) {
                let block = FileTransferBlock {
                    id: job_id,
                    file_num: 0,
                    data: chunk.to_vec().into(),
                    compressed: false,
                    ..Default::default()
                };
                if let Err(e) = stream.send(&base::fs::new_block(block)).await {
                    return serde_json::json!({"type": "error", "message": format!("upload block failed: {e}")});
                }
            }
            if let Err(e) = stream.send(&base::fs::new_done(job_id, 0)).await {
                return serde_json::json!({"type": "error", "message": format!("upload finalize failed: {e}")});
            }
            // Wait for peer confirmation (`FileResponse::Done` or `FileResponse::Error`) before
            // dropping the FILE_TRANSFER stream so remote write errors are surfaced and the stream
            // isn't closed mid-flush.
            while let Ok(Some(Ok(bytes))) = timeout(15_000, stream.next()).await {
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::FileResponse(fr)) = m.union {
                        match fr.union {
                            Some(file_response::Union::Done(d)) if d.id == job_id => {
                                return serde_json::json!({"type": "ok", "path": path, "bytes": raw.len()});
                            }
                            Some(file_response::Union::Error(e)) if e.id == job_id || e.id == 0 => {
                                return serde_json::json!({"type": "error", "message": e.error});
                            }
                            _ => {}
                        }
                    }
                }
            }
            serde_json::json!({"type": "error", "message": format!("upload timed out waiting for peer confirmation for {path}")})
        }
        ws_bridge::FileOp::Mkdir { path } => {
            let mut fa = FileAction::new();
            fa.set_create(FileDirCreate { id: job_id, path: path.clone(), ..Default::default() });
            let mut msg = Message::new();
            msg.set_file_action(fa);
            if let Err(e) = stream.send(&msg).await {
                return serde_json::json!({"type": "error", "message": format!("mkdir failed: {e}")});
            }
            while let Ok(Some(Ok(bytes))) = timeout(10_000, stream.next()).await {
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::FileResponse(fr)) = m.union {
                        match fr.union {
                            Some(file_response::Union::Done(d)) if d.id == job_id => {
                                return serde_json::json!({"type": "ok", "path": path});
                            }
                            Some(file_response::Union::Error(e)) => {
                                return serde_json::json!({"type": "error", "message": e.error});
                            }
                            _ => {}
                        }
                    }
                }
            }
            serde_json::json!({"type": "error", "message": format!("mkdir timed out or stream closed for {path}")})
        }
        ws_bridge::FileOp::Remove { path } => {
            let mut fa = FileAction::new();
            fa.set_remove_file(FileRemoveFile { id: job_id, path: path.clone(), file_num: 0, ..Default::default() });
            let mut msg = Message::new();
            msg.set_file_action(fa);
            if let Err(e) = stream.send(&msg).await {
                return serde_json::json!({"type": "error", "message": format!("remove failed: {e}")});
            }
            while let Ok(Some(Ok(bytes))) = timeout(10_000, stream.next()).await {
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::FileResponse(fr)) = m.union {
                        match fr.union {
                            Some(file_response::Union::Done(d)) if d.id == job_id => {
                                return serde_json::json!({"type": "ok", "path": path});
                            }
                            Some(file_response::Union::Error(e)) => {
                                return serde_json::json!({"type": "error", "message": e.error});
                            }
                            _ => {}
                        }
                    }
                }
            }
            serde_json::json!({"type": "error", "message": format!("remove timed out or stream closed for {path}")})
        }
    }
}

/// Upper bound for a password read from stdin, far above any real one.
const MAX_STDIN_PASSWORD_LEN: usize = 4096;

/// Read the password from stdin: the bytes up to the first `\n` (or EOF), without that `\n`
/// and without one trailing `\r` before it. May be empty. An unreadable stdin gives an empty
/// password. Nothing is read past the line: stdin stays open and is never used again.
fn read_password_from_stdin() -> String {
    let mut buf = Vec::new();
    let password = password_line_from(&mut std::io::stdin().lock(), &mut buf);
    buf.fill(0);
    password
}

/// The part of [`read_password_from_stdin`] that reads from any byte source, so it can be tested.
fn password_line_from(input: &mut impl std::io::Read, buf: &mut Vec<u8>) -> String {
    let stdin = input;
    let mut byte = [0u8; 1];
    loop {
        match stdin.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_STDIN_PASSWORD_LEN {
                    log::error!("[headless] Password on stdin is longer than {} bytes: ignored", MAX_STDIN_PASSWORD_LEN);
                    buf.clear();
                    // Drain the rest of the line without keeping it.
                    let mut scratch = [0u8; 4096];
                    while let Ok(n) = stdin.read(&mut scratch) {
                        if n == 0 || scratch[..n].contains(&b'\n') {
                            break;
                        }
                    }
                    break;
                }
                buf.push(byte[0]);
            }
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8_lossy(buf).into_owned()
}

/// Frames kept since the last keyframe before a new keyframe is requested
/// from the server (3 s at 30 fps). The whole group is decoded for a
/// screenshot, so this bounds the decode time too.
const MAX_GOP_FRAMES: usize = 90;

/// Decode the NEWEST frame of `frames` (a whole GOP, keyframe first) to PNG
/// using ffmpeg. Supports VP9, VP8, AV1 (via IVF) and H.264 / H.265 (via Annex-B).
/// Returns the decoded PNG bytes so callers never race on the shared `out_path`.
fn decode_latest_frame(codec: VideoCodec, frames: &[(Vec<u8>, i64)], w: i32, h: i32, out_path: &str) -> ResultType<Option<Vec<u8>>> {
    if frames.is_empty() || w == 0 || h == 0 {
        return Ok(None);
    }
    let pid = std::process::id();
    static DECODE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let decode_id = DECODE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let in_path = match codec {
        VideoCodec::Vp9 => {
            let p = format!("/tmp/headless-{pid}-{decode_id}.ivf");
            write_ivf(&p, b"VP90", frames, w, h)?;
            p
        }
        VideoCodec::Vp8 => {
            let p = format!("/tmp/headless-{pid}-{decode_id}.ivf");
            write_ivf(&p, b"VP80", frames, w, h)?;
            p
        }
        VideoCodec::Av1 => {
            let p = format!("/tmp/headless-{pid}-{decode_id}.ivf");
            write_ivf(&p, b"AV01", frames, w, h)?;
            p
        }
        VideoCodec::H264 => {
            let p = format!("/tmp/headless-{pid}-{decode_id}.h264");
            write_annexb(&p, frames)?;
            p
        }
        VideoCodec::H265 => {
            let p = format!("/tmp/headless-{pid}-{decode_id}.hevc");
            write_annexb(&p, frames)?;
            p
        }
    };
    let tmp_path = format!("{}.tmp{}-{}.png", out_path, pid, decode_id);
    let select = format!("select=eq(n\\,{})", frames.len() - 1);
    let output = std::process::Command::new("ffmpeg")
        .args(["-y", "-i", &in_path, "-vf", &select, "-vsync", "0", "-update", "1", &tmp_path])
        .output();
    let _ = std::fs::remove_file(&in_path);
    let output = output?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Only log real errors, not "no frame to decode" (normal between keyframes)
        if !stderr.contains("nothing to write") {
            log::warn!("[headless] ffmpeg: {}", stderr.lines().last().unwrap_or(""));
        }
        let _ = std::fs::remove_file(&tmp_path);
        return Ok(None);
    }
    let bytes = std::fs::read(&tmp_path)?;
    let _ = std::fs::remove_file(&tmp_path);
    let _ = out_path;
    Ok(Some(bytes))
}

#[cfg(test)]
mod password_stdin_tests {
    use super::password_line_from;
    use std::io::Cursor;

    fn line(input: &'static [u8]) -> String {
        let mut buf = Vec::new();
        password_line_from(&mut Cursor::new(input), &mut buf)
    }

    #[test]
    fn reads_up_to_the_first_newline() {
        assert_eq!(line(b"dummy-pw\n"), "dummy-pw");
        assert_eq!(line(b"dummy-pw"), "dummy-pw", "EOF without a newline");
        assert_eq!(line(b"dummy-pw\r\n"), "dummy-pw", "one trailing CR is dropped");
        assert_eq!(line(b"dummy-pw\nmore"), "dummy-pw", "nothing past the first line");
        assert_eq!(line(b"a\rb\n"), "a\rb", "a CR inside the password stays");
    }

    #[test]
    fn empty_and_unreadable_input_give_an_empty_password() {
        assert_eq!(line(b""), "");
        assert_eq!(line(b"\n"), "");
        assert_eq!(line(b"\r\n"), "");
        // A failing read (a closed stdin, for instance) must not panic.
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("stdin is closed"))
            }
        }
        let mut buf = Vec::new();
        assert_eq!(password_line_from(&mut Broken, &mut buf), "");
    }
}

/// Mouse button bit for the middle button in the MouseEvent mask.
/// `crate::common::input` defines no constant for it; the value is the one
/// documented on `client::send_mouse` ("buttons, 1: left, 2: right, 4: middle")
/// and decoded on the peer in `server::input_service::handle_mouse`
/// (`MOUSE_BUTTON_WHEEL => MouseButton::Middle`).
const MOUSE_BUTTON_MIDDLE: i32 = 0x04;

/// MouseEvent masks the Android peer's `InputService.kt` reads as its navigation
/// buttons (type bits, `crate::common::input`, with the button bit shifted by 3).
/// These are raw peer-side values: only meaningful on Android.
/// Right-button-up with no down before it -> `performGlobalAction(BACK)`
/// (what `onMobileBack` sends for peers >= 1.3.8).
const NAV_BACK: i32 = crate::common::input::MOUSE_TYPE_UP | crate::common::input::MOUSE_BUTTON_RIGHT << 3; // 18
/// Wheel-button-down: starts a 200 ms (`LONG_TAP_DELAY`) timer that fires RECENTS
/// unless a wheel-button-up arrives first, which then does HOME.
const NAV_RECENT_DOWN: i32 = crate::common::input::MOUSE_TYPE_DOWN | MOUSE_BUTTON_MIDDLE << 3; // 33
const NAV_RECENT_UP: i32 = crate::common::input::MOUSE_TYPE_UP | MOUSE_BUTTON_MIDDLE << 3; // 34
/// The held-press record of the wheel button while `nav recent` holds it (same name as a
/// `mousedown middle`: the same button to the peer, and to `release_all`).
const NAV_RECENT_HELD: &str = "mouse:middle";

/// How long `nav recent` holds the wheel button. Android (`InputService.kt`,
/// `onMouseInput`) fires RECENTS 200 ms (`LONG_TAP_DELAY`) after the wheel-down; a
/// wheel-up that arrives while that task is still pending cancels it and does HOME.
/// Observed on a real Android tablet: 400 ms acted as Home (twice); 1000 ms acted as
/// Home (three times, with the same wire sequence `0, 33, <hold>, 0, 34` as the manual
/// route); a shell-timed hold of >= ~1.05 s opened Recents (four times) and 1.5 s
/// opened Recents (twice).
/// Theory (not proven): the peer arms RECENTS with a 200 ms `Timer` task that, under the
/// game's power-saving mode, only seems to run on roughly 1 s ticks, so a `34` arriving
/// at exactly 1000 ms still finds the task pending and is taken as a tap = Home.
/// `recent` also sends a move (mask 0) to the same position before the down and before
/// the up: on a real tablet `33, 34` without the moves acted as Home even with a 1 s hold,
/// while `0, 33, 0, 34` opened Recents (verified at 1.0 s and 1.5 s). They are what the
/// stock client's button sends.
const NAV_RECENT_HOLD: std::time::Duration = std::time::Duration::from_millis(1500);
/// The up is not sent by the command handler: an `await`ed sleep there keeps the session
/// loop (`command_rx.recv()` branch of its `select!`) from running, so nothing queued in
/// that turn is written to the peer until the turn ends. The wire was `0, 33, 0, 34` back
/// to back, which a real Android tablet took as Home (5 of 5), while the same four events
/// sent as separate commands with a shell-timed gap opened Recents (6 of 6). The handler
/// now returns after the down and a spawned task (`nav_recent`) waits this long, then
/// sends the up: the session loop runs meanwhile and writes each event as it comes.

/// Units of `scroll` `dx`/`dy` per wheel notch: the Windows `WHEEL_DELTA`, i.e.
/// the delta one notch carries in a browser wheel event on Windows.
const SCROLL_UNITS_PER_NOTCH: i32 = 120;

/// Most notches one `scroll` sends per axis (the GUI never sends more than 3).
const SCROLL_MAX_NOTCHES: i32 = 10;

/// Last position targeted by a mouse command, used when a command has no
/// coordinates of its own.
fn command_pos(cmd: &ws_bridge::WsCommand) -> Option<(i32, i32)> {
    use ws_bridge::WsCommand as C;
    Some(match cmd {
        C::MouseMove { x, y, .. }
        | C::Click { x, y, .. }
        | C::RightClick { x, y, .. }
        | C::DoubleClick { x, y, .. }
        | C::MouseDown { x, y, .. }
        | C::MouseUp { x, y, .. }
        | C::Scroll { x, y, .. } => (*x, *y),
        C::Drag { x2, y2, .. } => (*x2, *y2),
        _ => return None,
    })
}

/// Button bit of a `mousedown`/`mouseup` `button` field (None or unknown = left).
fn button_mask(button: Option<&str>) -> i32 {
    match button {
        Some("right") => crate::common::input::MOUSE_BUTTON_RIGHT,
        Some("middle") => MOUSE_BUTTON_MIDDLE,
        _ => crate::common::input::MOUSE_BUTTON_LEFT,
    }
}

/// Canonical name of a `mousedown`/`mouseup` button, for the held-press record.
fn button_name(button: Option<&str>) -> &'static str {
    match button {
        Some("right") => "right",
        Some("middle") => "middle",
        _ => "left",
    }
}

/// `(mask, x, y)` of a mouse press at (x, y): a bare move first, then the press.
///
/// The peer reads x/y only for the move type (`server::input_service::handle_mouse`:
/// `en.mouse_move_to` sits in the `MOUSE_TYPE_MOVE` arm alone), so a down/up at a new
/// position has to be preceded by a move or it lands wherever the cursor is.
/// Mirrors `input_model.dart:2173-2176`:
/// `if (type == kMouseEventTypeDown && !_pointerMovedAfterEnter) { refreshMousePos(); }`
/// followed by sending the down event itself.
fn press_masks(mask: i32, x: i32, y: i32) -> [(i32, i32, i32); 2] {
    [
        (crate::common::input::MOUSE_TYPE_MOVE, x, y),
        (mask, x, y),
    ]
}

/// The `KeyEvent` of one half of a `hotkey` (`down` = key-down or key-up).
///
/// Upstream GUI for Ctrl+L (`ui_session_interface.rs:893` `input_key` ->
/// `_input_key`, Legacy mode): a letter is `Key::_Raw('l')`, so the event is
/// `chr = 'l'`, `down = true|false`, `modifiers = [Control]` — on BOTH halves
/// (`legacy_modifiers(&mut key_event, alt, ctrl, shift, command)` runs before
/// every send). A named key (`KEY_MAP`, e.g. "VK_RETURN") becomes `control_key`.
fn hotkey_event(key: &str, modifiers: &[String], down: bool) -> Option<KeyEvent> {
    let mut ke = KeyEvent::new();
    if let Some(ck) = ws_bridge::WsBridge::parse_control_key(key) {
        ke.set_control_key(ck);
    } else {
        // A single character: exactly what upstream sends for a letter or digit.
        let c = key.chars().collect::<Vec<_>>();
        if c.len() != 1 {
            return None;
        }
        ke.mode = KeyboardMode::Legacy.into();
        ke.set_chr(c[0] as u32);
    }
    ke.down = down;
    for m in modifiers.iter().filter_map(|m| ws_bridge::WsBridge::parse_modifier(m)) {
        ke.modifiers.push(m.into());
    }
    Some(ke)
}

/// One half of a `keydown`/`keyup`/`keypress`, which takes the key in either form:
///
/// - a numeric key code (the original form): `KeyboardMode::Map`, `chr = code`;
/// - a named key or a single character, exactly as `hotkey` sends it (`hotkey_event`, i.e.
///   `parse_control_key`: `enter`, `tab`, `escape`, `f1`-`f12`, arrows, ..., or one character).
///
/// `None` for anything else (a name that is not a key). Up and down for one key string always
/// take the same path, so `release_all` releases what `keydown` pressed.
fn key_event(key: &str, down: bool) -> Option<KeyEvent> {
    if let Ok(code) = key.parse::<u32>() {
        let mut ke = KeyEvent::new();
        ke.mode = KeyboardMode::Map.into();
        ke.down = down;
        ke.set_chr(code);
        return Some(ke);
    }
    hotkey_event(key, &[], down)
}

/// Key-up for something recorded as held by `keydown` (its raw `key` string).
fn key_up_event(key: &str) -> Option<KeyEvent> {
    key_event(key, false)
}

/// (x, y) the wire message carries for a `scroll` of `dx`/`dy` units.
///
/// A wheel message is `type = wheel` with NOTCH counts in x/y and no button
/// bits (`input_model.dart:2000-2020`: `dy > 0 ? -accel : accel`, the lesser
/// axis zeroed; the peer scales them by `WHEEL_DELTA` on Windows:
/// `server::input_service.rs` `MOUSE_TYPE_WHEEL` arm). The signs are the
/// GUI's: positive `dy` (content down) is sent as negative y; the peer negates.
fn wheel_xy(dx: i32, dy: i32) -> (i32, i32) {
    let notches = |units: i32| (units.unsigned_abs() as i32 + SCROLL_UNITS_PER_NOTCH - 1)
        / SCROLL_UNITS_PER_NOTCH;
    let signed = |units: i32| {
        if units == 0 {
            0
        } else {
            -units.signum() * notches(units).clamp(1, SCROLL_MAX_NOTCHES)
        }
    };
    // Dominant-axis lock, as upstream: `rawDx.abs() > rawDy.abs ? dy = 0 : dx = 0`.
    if dx.unsigned_abs() > dy.unsigned_abs() {
        (signed(dx), 0)
    } else {
        (0, signed(dy))
    }
}

/// One-line description of an outgoing message for the wire log.
/// Typed text (`Seq`) is never logged, only its length.
fn describe_message(u: &message::Union) -> String {
    match u {
        message::Union::MouseEvent(me) => format!("mouse mask={} x={} y={}", me.mask, me.x, me.y),
        message::Union::KeyEvent(ke) => format!(
            "key mode={} chr={} control_key={:?} seq_len={} modifiers={:?} press={} down={}",
            ke.mode.enum_value().map(|m| m as i32).unwrap_or(-1),
            ke.chr(),
            ke.control_key(),
            match ke.union {
                Some(key_event::Union::Seq(ref s)) => s.len().to_string(),
                _ => "none".to_owned(),
            },
            ke.modifiers.iter().map(|m| m.value()).collect::<Vec<_>>(),
            ke.press, ke.down),
        other => format!("{:?}", std::mem::discriminant(other)),
    }
}

async fn handle_command(
    cmd: ws_bridge::WsCommand,
    handler: &HeadlessSession,
    bridge: &ws_bridge::WsBridge,
    stream: &mut Stream,
) {
    let _ = stream;
    handle_command_async(cmd, handler, bridge).await;
}

async fn handle_command_async(
    cmd: ws_bridge::WsCommand,
    handler: &HeadlessSession,
    bridge: &ws_bridge::WsBridge,
) {
    use librustdesk::client::Interface;
    const MOVE: i32 = crate::common::input::MOUSE_TYPE_MOVE;
    const DOWN: i32 = crate::common::input::MOUSE_TYPE_DOWN;
    const UP: i32 = crate::common::input::MOUSE_TYPE_UP;
    const LEFT: i32 = crate::common::input::MOUSE_BUTTON_LEFT;
    const RIGHT: i32 = crate::common::input::MOUSE_BUTTON_RIGHT;
    let mouse = |mask: i32, x: i32, y: i32| {
        client::send_mouse(mask, x, y, false, false, false, false, handler)
    };
    let send_key = |ke: KeyEvent| {
        let mut msg = Message::new();
        msg.set_key_event(ke);
        handler.send(client::Data::Message(msg));
    };
    // A press at (x, y), preceded by the move the peer needs to get there.
    let press = |mask: i32, x: i32, y: i32| {
        for (m, mx, my) in press_masks(mask, x, y) {
            mouse(m, mx, my);
        }
    };
    log::info!("[headless] Handling command: {:?}", std::mem::discriminant(&cmd));
    if let Some((x, y)) = command_pos(&cmd) {
        bridge.set_pointer(x, y);
    }
    match cmd {
        ws_bridge::WsCommand::MouseMove { x, y, button } => {
            let mask = match button.as_deref() {
                Some(b) => MOVE | button_mask(Some(b)) << 3,
                None => MOVE,
            };
            mouse(mask, x, y);
        }
        ws_bridge::WsCommand::Click { x, y, alt, ctrl, shift, command } => {
            client::send_mouse(MOVE, x, y, alt, ctrl, shift, command, handler);
            client::send_mouse(DOWN | LEFT << 3, x, y, alt, ctrl, shift, command, handler);
            client::send_mouse(UP | LEFT << 3, x, y, alt, ctrl, shift, command, handler);
        }
        ws_bridge::WsCommand::RightClick { x, y, alt, ctrl, shift, command } => {
            client::send_mouse(MOVE, x, y, alt, ctrl, shift, command, handler);
            client::send_mouse(DOWN | RIGHT << 3, x, y, alt, ctrl, shift, command, handler);
            client::send_mouse(UP | RIGHT << 3, x, y, alt, ctrl, shift, command, handler);
        }
        ws_bridge::WsCommand::DoubleClick { x, y, alt, ctrl, shift, command } => {
            client::send_mouse(MOVE, x, y, alt, ctrl, shift, command, handler);
            for i in 0..2 {
                if i > 0 {
                    tokio::time::sleep(tokio::time::Duration::from_millis(80)).await;
                }
                client::send_mouse(DOWN | LEFT << 3, x, y, alt, ctrl, shift, command, handler);
                client::send_mouse(UP | LEFT << 3, x, y, alt, ctrl, shift, command, handler);
            }
        }
        ws_bridge::WsCommand::MouseDown { x, y, button } => {
            let btn = button_mask(button.as_deref());
            bridge.press_held(&format!("mouse:{}", button_name(button.as_deref())));
            press(DOWN | btn << 3, x, y);
        }
        ws_bridge::WsCommand::MouseUp { x, y, button } => {
            let btn = button_mask(button.as_deref());
            bridge.press_released(&format!("mouse:{}", button_name(button.as_deref())));
            press(UP | btn << 3, x, y);
        }
        ws_bridge::WsCommand::Drag { x1, y1, x2, y2, duration_ms } => {
            press(DOWN | LEFT << 3, x1, y1);
            let steps = 30;
            let dur = duration_ms.unwrap_or(300).clamp(1, 10_000);
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let mx = (x1 as f64 + (x2 - x1) as f64 * t).round() as i32;
                let my = (y1 as f64 + (y2 - y1) as f64 * t).round() as i32;
                // While a button is down the moves keep carrying its bit:
                // `input_model.dart:1363-1383` takes `buttons` from the held
                // state for a move, so the peer sees the drag as left-drag.
                mouse(MOVE | LEFT << 3, mx, my);
                tokio::time::sleep(tokio::time::Duration::from_millis(dur / steps as u64)).await;
            }
            mouse(UP | LEFT << 3, x2, y2);
        }
        ws_bridge::WsCommand::KeyDown { key: k } => {
            let Some(ke) = key_event(&k, true) else {
                log::error!("[headless] Unknown key: {}", k);
                return;
            };
            bridge.press_held(&format!("key:{}", k));
            send_key(ke);
        }
        ws_bridge::WsCommand::KeyUp { key: k } => match key_up_event(&k) {
            Some(ke) => {
                bridge.press_released(&format!("key:{}", k));
                send_key(ke);
            }
            None => log::error!("[headless] Unknown key: {}", k),
        },
        ws_bridge::WsCommand::KeyPress { key: k } => {
            let Some(ke1) = key_event(&k, true) else {
                log::error!("[headless] Unknown key: {}", k);
                return;
            };
            let mut msg1 = Message::new(); msg1.set_key_event(ke1);
            handler.send(client::Data::Message(msg1));
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            let ke2 = key_event(&k, false).unwrap_or_default();
            let mut msg2 = Message::new(); msg2.set_key_event(ke2);
            handler.send(client::Data::Message(msg2));
        }
        ws_bridge::WsCommand::Type { text, shift_enter_newlines } => {
            if !shift_enter_newlines || (!text.contains('\n') && !text.contains('\r')) {
                let mut ke = KeyEvent::new();
                ke.mode = KeyboardMode::Legacy.into();
                ke.press = true;
                ke.set_seq(text);
                let mut msg = Message::new(); msg.set_key_event(ke);
                handler.send(client::Data::Message(msg));
            } else {
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                let lines: Vec<&str> = normalized.split('\n').collect();
                for (idx, line) in lines.iter().enumerate() {
                    if !line.is_empty() {
                        let mut ke = KeyEvent::new();
                        ke.mode = KeyboardMode::Legacy.into();
                        ke.press = true;
                        ke.set_seq((*line).to_string());
                        let mut msg = Message::new(); msg.set_key_event(ke);
                        handler.send(client::Data::Message(msg));
                    }
                    if idx + 1 < lines.len() {
                        let mods = vec!["shift".to_string()];
                        if let Some(ke_down) = hotkey_event("enter", &mods, true) {
                            let mut m1 = Message::new(); m1.set_key_event(ke_down);
                            handler.send(client::Data::Message(m1));
                        }
                        if let Some(ke_up) = hotkey_event("enter", &mods, false) {
                            let mut m2 = Message::new(); m2.set_key_event(ke_up);
                            handler.send(client::Data::Message(m2));
                        }
                    }
                }
            }
        }
        ws_bridge::WsCommand::Hotkey { key, modifiers, press: _ } => {
            let ke_down = match hotkey_event(&key, &modifiers, true) {
                Some(v) => v,
                None => {
                    log::error!("[headless] Unknown key: {}", key);
                    return;
                }
            };
            // Both halves carry the modifiers, as every upstream key event does.
            send_key(ke_down);
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            send_key(hotkey_event(&key, &modifiers, false).unwrap_or_default());
        }
        ws_bridge::WsCommand::NamedKey { key } => {
            let ck = match ws_bridge::WsBridge::parse_control_key(&key) {
                Some(v) => v,
                None => {
                    log::error!("[headless] Unknown ControlKey: {}", key);
                    return;
                }
            };
            let mut ke_down = KeyEvent::new();
            ke_down.set_control_key(ck);
            ke_down.down = true;
            let mut msg_down = Message::new();
            msg_down.set_key_event(ke_down);
            handler.send(client::Data::Message(msg_down));
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            let mut ke_up = KeyEvent::new();
            ke_up.set_control_key(ck);
            ke_up.down = false;
            let mut msg_up = Message::new();
            msg_up.set_key_event(ke_up);
            handler.send(client::Data::Message(msg_up));
        }
        ws_bridge::WsCommand::TouchStart { x, y } => {
            let mut ps = TouchPanStart::new();
            ps.x = x;
            ps.y = y;
            let mut touch = TouchEvent::new();
            touch.set_pan_start(ps);
            let mut pde = PointerDeviceEvent::new();
            pde.set_touch_event(touch);
            let mut msg = Message::new();
            msg.set_pointer_device_event(pde);
            handler.send(client::Data::Message(msg));
        }
        ws_bridge::WsCommand::TouchMove { x, y } => {
            let mut pu = TouchPanUpdate::new();
            pu.x = x;
            pu.y = y;
            let mut touch = TouchEvent::new();
            touch.set_pan_update(pu);
            let mut pde = PointerDeviceEvent::new();
            pde.set_touch_event(touch);
            let mut msg = Message::new();
            msg.set_pointer_device_event(pde);
            handler.send(client::Data::Message(msg));
        }
        ws_bridge::WsCommand::TouchEnd { x, y } => {
            let mut pe = TouchPanEnd::new();
            pe.x = x;
            pe.y = y;
            let mut touch = TouchEvent::new();
            touch.set_pan_end(pe);
            let mut pde = PointerDeviceEvent::new();
            pde.set_touch_event(touch);
            let mut msg = Message::new();
            msg.set_pointer_device_event(pde);
            handler.send(client::Data::Message(msg));
        }
        ws_bridge::WsCommand::Scroll { x, y, dx, dy } => {
            // The wheel arm of `handle_mouse` never moves the cursor: go there first.
            mouse(MOVE, x, y);
            let (wx, wy) = wheel_xy(dx, dy);
            if wx == 0 && wy == 0 {
                log::error!("[headless] scroll of zero: dx={} dy={}", dx, dy);
                return;
            }
            mouse(crate::common::input::MOUSE_TYPE_WHEEL, wx, wy);
        }
        ws_bridge::WsCommand::ReleaseAll => {
            // Only what this session still holds (recorded by `mousedown`/`keydown`,
            // cleared by `mouseup`/`keyup`): an "up" for something never pressed
            // would let go of a button or key the person at the peer is holding.
            let (x, y) = bridge.get_pointer();
            for held in bridge.take_held() {
                match held.split_once(':') {
                    Some(("mouse", b)) => mouse(UP | button_mask(Some(b)) << 3, x, y),
                    Some(("key", k)) => {
                        if let Some(ke) = key_up_event(k) {
                            send_key(ke);
                        }
                    }
                    _ => {}
                }
            }
        }
        ws_bridge::WsCommand::Nav { action } => {
            // Same wire events as the stock mobile toolbar (`onMobileBack`, `onMobileHome`,
            // `onMobileApps`), at the last pointer position. Nothing ends up recorded as
            // held: `recent` records its wheel button only until its up goes out.
            let (x, y) = bridge.get_pointer();
            match action {
                ws_bridge::NavAction::Back => mouse(NAV_BACK, x, y),
                ws_bridge::NavAction::Home => {
                    // Back to back: the peer must see the up inside its 200 ms timer.
                    mouse(NAV_RECENT_DOWN, x, y);
                    mouse(NAV_RECENT_UP, x, y);
                }
                ws_bridge::NavAction::Recent => {
                    let _ = nav_recent(handler, bridge);
                }
            }
        }
        ws_bridge::WsCommand::ClipboardSet { text, image_base64 } => {
            use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
            if let Some(t) = text {
                bridge.set_clipboard_text(t.clone());
                let mut msg = Message::new();
                msg.set_clipboard(Clipboard {
                    content: t.into_bytes().into(),
                    format: ClipboardFormat::Text.into(),
                    compress: false,
                    ..Default::default()
                });
                handler.send(client::Data::Message(msg));
            }
            if let Some(b64) = image_base64 {
                if let Ok(bytes) = STANDARD.decode(&b64) {
                    bridge.set_clipboard_image_b64(Some(b64));
                    let mut msg = Message::new();
                    msg.set_clipboard(Clipboard {
                        content: bytes.into(),
                        format: ClipboardFormat::ImagePng.into(),
                        compress: false,
                        ..Default::default()
                    });
                    handler.send(client::Data::Message(msg));
                }
            }
        }
        ws_bridge::WsCommand::SwitchDisplay { display } => {
            let (w, h) = bridge.get_screen_size(display.max(0) as usize).unwrap_or((0, 0));
            bridge.set_active_display(display);
            let mut misc = Misc::new();
            misc.set_switch_display(SwitchDisplay {
                display,
                width: w,
                height: h,
                ..Default::default()
            });
            let mut msg = Message::new();
            msg.set_misc(misc);
            handler.send(client::Data::Message(msg));
            // Also request fresh video for that display.
            let mut r_misc = Misc::new();
            r_misc.set_refresh_video_display(display);
            let mut r_msg = Message::new();
            r_msg.set_misc(r_misc);
            handler.send(client::Data::Message(r_msg));
        }
        ws_bridge::WsCommand::SystemAction { action } => match action.as_str() {
            "lock_screen" => {
                let mut ke = KeyEvent::new();
                ke.set_control_key(ControlKey::LockScreen);
                ke.down = true;
                send_key(ke);
            }
            "ctrl_alt_del" => {
                if let Some(ke_down) = hotkey_event("delete", &["ctrl".into(), "alt".into()], true) {
                    send_key(ke_down);
                    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
                }
                if let Some(ke_up) = hotkey_event("delete", &["ctrl".into(), "alt".into()], false) {
                    send_key(ke_up);
                }
            }
            "restart" => {
                let mut misc = Misc::new();
                misc.set_restart_remote_device(true);
                let mut msg = Message::new();
                msg.set_misc(misc);
                handler.send(client::Data::Message(msg));
            }
            other => log::warn!("[headless] Unknown system_action: {other}"),
        },
        // ScreenSize, PeerInfo, Status, Screenshot, ClipboardGet, Terminal*, and File* are handled by ws_bridge
        _ => {}
    }
}

/// `nav recent` down to up: sends `MOVE, 33` at the last pointer position and returns at
/// once; the returned task waits [`NAV_RECENT_HOLD`] and then sends `MOVE, 34`, both at
/// that same position (which is also what the pointer record says afterwards). It must
/// run on the session's runtime (the session loop writes what it queues). The wheel
/// button is recorded as held from the down: if `release_all` (or a `mouseup middle`)
/// lets it go inside the hold, that sends the up and the task sends nothing. The task
/// also sends nothing once the session has ended (`ConnState::Disconnected`).
fn nav_recent(
    handler: &HeadlessSession,
    bridge: &ws_bridge::WsBridge,
) -> tokio::task::JoinHandle<()> {
    const MOVE: i32 = crate::common::input::MOUSE_TYPE_MOVE;
    let mouse = |mask: i32, x: i32, y: i32, handler: &HeadlessSession| {
        client::send_mouse(mask, x, y, false, false, false, false, handler)
    };
    let (x, y) = bridge.get_pointer();
    // Moves included: see `NAV_RECENT_HOLD`. `home` stays without them.
    mouse(MOVE, x, y, handler);
    mouse(NAV_RECENT_DOWN, x, y, handler);
    bridge.press_held(NAV_RECENT_HELD);
    let handler = handler.clone();
    let bridge = bridge.clone();
    tokio::spawn(async move {
        tokio::time::sleep(NAV_RECENT_HOLD).await;
        if bridge.get_state() == ws_bridge::ConnState::Disconnected {
            // Nothing reaches the peer any more; only drop the record.
            bridge.press_released(NAV_RECENT_HELD);
            return;
        }
        // Someone else (`release_all`, `mouseup middle`) already sent the up.
        if !bridge.release_held(NAV_RECENT_HELD) {
            return;
        }
        // The up goes where the down went, as one press.
        bridge.set_pointer(x, y);
        mouse(MOVE, x, y, &handler);
        mouse(NAV_RECENT_UP, x, y, &handler);
    })
}

#[cfg(test)]
mod frame_freshness_tests {
    use super::{decode_latest_frame, write_ivf, VideoCodec};

    /// A fresh directory for one test (left in place: no temp-file dependency).
    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("headless-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Frames of an IVF 2.0 file: `(payload, pts)`.
    fn read_ivf(path: &str) -> Vec<(Vec<u8>, i64)> {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[..4], b"DKIF");
        let mut frames = Vec::new();
        let mut pos = 32;
        while pos + 12 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let pts = i64::from_le_bytes(bytes[pos + 4..pos + 12].try_into().unwrap());
            frames.push((bytes[pos + 12..pos + 12 + len].to_vec(), pts));
            pos += 12 + len;
        }
        frames
    }

    /// A VP9 stream of three solid frames: red (keyframe), lime, blue, all
    /// inside one GOP, as the RustDesk server sends between two keyframes.
    fn red_lime_blue(dir: &std::path::Path) -> Vec<(Vec<u8>, i64)> {
        let ivf = dir.join("src.ivf");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "color=red:s=64x64:d=1:r=1"])
            .args(["-f", "lavfi", "-i", "color=lime:s=64x64:d=1:r=1"])
            .args(["-f", "lavfi", "-i", "color=blue:s=64x64:d=1:r=1"])
            .args(["-filter_complex", "[0][1][2]concat=n=3:v=1:a=0"])
            .args(["-c:v", "libvpx-vp9", "-g", "30", "-pix_fmt", "yuv420p"])
            .arg(&ivf)
            .status()
            .expect("ffmpeg (with libvpx-vp9) is needed for this test");
        assert!(ok.success());
        let frames = read_ivf(ivf.to_str().unwrap());
        assert_eq!(frames.len(), 3);
        frames
    }

    /// The first pixel of a PNG, as RGB.
    fn first_pixel(png: &std::path::Path) -> [u8; 3] {
        let out = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(png)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .expect("ffmpeg is needed for this test");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let rgb = &out.stdout[..3];
        [rgb[0], rgb[1], rgb[2]]
    }

    fn near(a: [u8; 3], b: [u8; 3]) -> bool {
        a.iter().zip(b.iter()).all(|(x, y)| x.abs_diff(*y) <= 20)
    }

    #[test]
    fn decode_writes_the_newest_frame_of_the_gop() {
        let dir = scratch_dir("decode");
        let frames = red_lime_blue(&dir);
        let png = dir.join("frame.png");
        let png = png.to_str().unwrap();

        // Buffer holding all three frames, as the session loop does between two keyframes.
        let bytes1 = decode_latest_frame(VideoCodec::Vp9, &frames, 64, 64, png)
            .unwrap()
            .expect("decoded frame bytes");
        std::fs::write(png, &bytes1).unwrap();
        assert!(near(first_pixel(std::path::Path::new(png)), [0, 0, 254]), "got the first frame, not the newest");

        // The same after the buffer was rewritten with a new batch.
        let bytes2 = decode_latest_frame(VideoCodec::Vp9, &frames[..2], 64, 64, png)
            .unwrap()
            .expect("decoded frame bytes");
        std::fs::write(png, &bytes2).unwrap();
        assert!(near(first_pixel(std::path::Path::new(png)), [0, 254, 0]), "got the first frame, not the newest");
    }

    #[test]
    fn write_ivf_round_trips_frames() {
        let dir = scratch_dir("ivf");
        let ivf = dir.join("w.ivf");
        write_ivf(ivf.to_str().unwrap(), b"VP90", &[(vec![1, 2, 3], 7), (vec![4], 9)], 8, 6).unwrap();
        assert_eq!(read_ivf(ivf.to_str().unwrap()), vec![(vec![1, 2, 3], 7), (vec![4], 9)]);
    }
}

#[cfg(test)]
mod input_tests {
    //! Wire-level checks: the exact `MouseEvent` / `KeyEvent` each command sends.
    use super::*;
    use hbb_common::tokio::net::{TcpListener, TcpStream};
    use hbb_common::protobuf::Enum;
    use hbb_common::tokio::sync::mpsc;

    type Wire = Vec<Message>;

    /// Run some commands against a fresh session and return what they put on the wire.
    async fn run(cmds: Vec<ws_bridge::WsCommand>) -> (Wire, ws_bridge::WsBridge) {
        run_with(|(session, bridge, mut stream, mut rx, seen)| async move {
            for cmd in cmds {
                handle_command(cmd, &session, &bridge, &mut stream).await;
            }
            let _ = &mut rx;
            take(&mut rx, &seen);
        }).await
    }

    /// Everything read so far from the session's outbound channel, shared with the
    /// test body so that both `take` and the end of the run collect into it.
    type Seen = Arc<std::sync::Mutex<Wire>>;

    /// Run anything against a fresh session and return everything it put on the wire.
    /// `body` gets the session (`HeadlessSession`, bridge, stream, outbound channel) and
    /// the collected wire so far, shared: `take` adds to it and the run returns what was
    /// collected (so `take` before the body ends).
    async fn run_with<F, Fut>(body: F) -> (Wire, ws_bridge::WsBridge)
    where
        F: FnOnce((HeadlessSession, Arc<ws_bridge::WsBridge>, Stream, mpsc::UnboundedReceiver<client::Data>, Seen)) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let bridge = Arc::new(ws_bridge::WsBridge::new());
        let (tx, rx) = mpsc::unbounded_channel();
        let session = HeadlessSession::new("0", "", tx, bridge.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (_server_side, _) = listener.accept().await.unwrap();
        let stream = Stream::from(client, "127.0.0.1:0".parse().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Wire::new()));
        body((session, bridge.clone(), stream, rx, seen.clone())).await;
        let wire = seen.lock().unwrap().clone();
        (wire, (*bridge).clone())
    }

    /// Move the messages queued so far into `seen` (other `Data` stays in the channel)
    /// and return everything collected so far.
    fn take(rx: &mut mpsc::UnboundedReceiver<client::Data>, seen: &Seen) -> Wire {
        {
            let mut seen = seen.lock().unwrap();
            while let Ok(client::Data::Message(msg)) = rx.try_recv() {
                seen.push(msg);
            }
        }
        seen.lock().unwrap().clone()
    }

    /// Read until the `nav recent` wheel-button-up (mask 34) has been queued (collected
    /// into `seen` like `take` does), then return how long after `started` that was.
    async fn wait_recent_up(
        rx: &mut mpsc::UnboundedReceiver<client::Data>,
        seen: &Seen,
        started: std::time::Instant,
    ) -> std::time::Duration {
        loop {
            let data = rx.recv().await.expect("the sender is alive");
            let is_up = matches!(&data, client::Data::Message(msg)
                if matches!(msg.union, Some(message::Union::MouseEvent(ref me)) if me.mask == NAV_RECENT_UP));
            if let client::Data::Message(msg) = data {
                seen.lock().unwrap().push(msg);
            }
            if is_up {
                return started.elapsed();
            }
        }
    }

    fn mods(m: &[EnumOrUnknown<ControlKey>]) -> Vec<i32> {
        m.iter().map(|m| m.value()).collect()
    }

    type Mouse = (i32, i32, i32, Vec<i32>);

    fn mice(wire: &[Message]) -> Vec<Mouse> {
        wire.iter().filter_map(|msg| match msg.union {
            Some(message::Union::MouseEvent(ref me)) => Some((me.mask, me.x, me.y, mods(&me.modifiers))),
            _ => None,
        }).collect()
    }

    fn key(ke: &KeyEvent) -> String {
        let ck = match ke.union {
            Some(key_event::Union::ControlKey(ref c)) => format!("ck={}", c.value()),
            Some(key_event::Union::Chr(c)) => format!("chr={}", c),
            Some(key_event::Union::Seq(ref s)) => format!("seq_len={}", s.len()),
            _ => "none".to_owned(),
        };
        format!(
            "mode={} {} mods={:?} press={} down={}",
            ke.mode.enum_value().map(|m| m as i32).unwrap_or(-1),
            ck, mods(&ke.modifiers), ke.press, ke.down)
    }

    fn keys(wire: &[Message]) -> Vec<String> {
        wire.iter().filter_map(|msg| match msg.union {
            Some(message::Union::KeyEvent(ref ke)) => Some(key(ke)),
            _ => None,
        }).collect()
    }

    /// Item 3: the peer reads x/y only on a move (`input_service.rs`
    /// `handle_mouse`, `MOUSE_TYPE_MOVE` arm), so each press is `move, down`
    /// as in `input_model.dart:2173-2176`.
    #[tokio::test]
    async fn clicks_move_to_the_target_before_pressing() {
        let (w, _) = run(vec![ws_bridge::WsCommand::Click {
            x: 120, y: 950, alt: false, ctrl: false, shift: false, command: false }]).await;
        assert_eq!(mice(&w), vec![(0, 120, 950, vec![]), (9, 120, 950, vec![]), (10, 120, 950, vec![])]);

        let (w, _) = run(vec![ws_bridge::WsCommand::RightClick {
            x: 10, y: 20, alt: false, ctrl: false, shift: false, command: false }]).await;
        assert_eq!(mice(&w), vec![(0, 10, 20, vec![]), (17, 10, 20, vec![]), (18, 10, 20, vec![])]);

        let (w, _) = run(vec![ws_bridge::WsCommand::DoubleClick {
            x: 10, y: 20, alt: false, ctrl: false, shift: false, command: false }]).await;
        assert_eq!(mice(&w), vec![
            (0, 10, 20, vec![]), (9, 10, 20, vec![]), (10, 10, 20, vec![]),
            (9, 10, 20, vec![]), (10, 10, 20, vec![])]);
    }

    #[tokio::test]
    async fn mousedown_moves_to_the_target_before_pressing() {
        let (w, _) = run(vec![ws_bridge::WsCommand::MouseDown { x: 120, y: 950, button: None }]).await;
        assert_eq!(mice(&w), vec![(0, 120, 950, vec![]), (9, 120, 950, vec![])]);
    }

    /// Items 3 and 5: press after a move at the start point, and every move
    /// while the button is down carries its bit (`input_model.dart:1366-1383`).
    #[tokio::test]
    async fn drag_presses_at_its_start_and_moves_with_the_left_bit() {
        let (w, _) = run(vec![ws_bridge::WsCommand::Drag {
            x1: 120, y1: 950, x2: 150, y2: 950, duration_ms: Some(30) }]).await;
        let m = mice(&w);
        assert_eq!(m.len(), 33);
        assert_eq!(m[0], (0, 120, 950, vec![]));
        assert_eq!(m[1], (9, 120, 950, vec![]));
        for (i, (mask, x, y, md)) in m[2..32].iter().enumerate() {
            assert_eq!(*mask, 0 | crate::common::input::MOUSE_BUTTON_LEFT << 3, "step {}", i);
            assert!((121..=150).contains(x) && *y == 950 && md.is_empty(), "step {} = {:?}", i, m[i + 2]);
        }
        assert_eq!(m[32], (10, 150, 950, vec![]));
    }

    /// Item 6: `middle` is button 4 on the wire (`send_mouse` doc; the peer's
    /// `MOUSE_BUTTON_WHEEL => MouseButton::Middle`), no button = left.
    #[tokio::test]
    async fn middle_button_is_the_middle_button() {
        let (w, _) = run(vec![
            ws_bridge::WsCommand::MouseDown { x: 1, y: 2, button: Some("middle".into()) },
            ws_bridge::WsCommand::MouseUp { x: 1, y: 2, button: Some("middle".into()) },
            ws_bridge::WsCommand::MouseDown { x: 1, y: 2, button: None },
            ws_bridge::WsCommand::MouseUp { x: 1, y: 2, button: Some("right".into()) },
        ]).await;
        assert_eq!(mice(&w), vec![
            (0, 1, 2, vec![]), (1 | 0x04 << 3, 1, 2, vec![]),
            (0, 1, 2, vec![]), (2 | 0x04 << 3, 1, 2, vec![]),
            (0, 1, 2, vec![]), (9, 1, 2, vec![]),
            (0, 1, 2, vec![]), (2 | 0x02 << 3, 1, 2, vec![]),
        ]);
    }

    /// Item 4: a wheel is `type = 3` with notch counts (not coordinates) in
    /// x/y, signs as `input_model.dart:2000-2020`, and the cursor is moved
    /// first because the peer's wheel arm never moves it.
    #[tokio::test]
    async fn scroll_sends_notches_after_moving_to_the_position() {
        let scroll = |dx, dy| ws_bridge::WsCommand::Scroll { x: 212, y: 800, dx, dy };
        // One notch up, the request seen live.
        let (w, _) = run(vec![scroll(0, -120)]).await;
        assert_eq!(mice(&w), vec![(0, 212, 800, vec![]), (3, 0, 1, vec![])]);
        // Three notches down.
        let (w, _) = run(vec![scroll(0, 360)]).await;
        assert_eq!(mice(&w), vec![(0, 212, 800, vec![]), (3, 0, -3, vec![])]);
        // Two notches right (dominant axis wins).
        let (w, _) = run(vec![scroll(240, 30)]).await;
        assert_eq!(mice(&w), vec![(0, 212, 800, vec![]), (3, -2, 0, vec![])]);
    }

    /// Item 2: upstream Ctrl+L is `chr = 'l'` with `modifiers = [Control]` on
    /// the key-down AND the key-up (`ui_session_interface.rs:1127` `_input_key`).
    #[tokio::test]
    async fn hotkey_letter_is_a_chr_key_with_modifiers_on_both_halves() {
        let (w, _) = run(vec![ws_bridge::WsCommand::Hotkey {
            key: "l".into(), modifiers: vec!["ctrl".into()], press: None }]).await;
        let ctrl = ControlKey::Control.value();
        assert_eq!(keys(&w), vec![
            format!("mode=0 chr=108 mods=[{}] press=false down=true", ctrl),
            format!("mode=0 chr=108 mods=[{}] press=false down=false", ctrl),
        ]);
    }

    #[tokio::test]
    async fn hotkey_named_key_carries_modifiers_on_both_halves() {
        let (w, _) = run(vec![ws_bridge::WsCommand::Hotkey {
            key: "tab".into(), modifiers: vec!["alt".into()], press: None }]).await;
        let alt = ControlKey::Alt.value();
        assert_eq!(keys(&w), vec![
            format!("mode=0 ck={} mods=[{}] press=false down=true", ControlKey::Tab.value(), alt),
            format!("mode=0 ck={} mods=[{}] press=false down=false", ControlKey::Tab.value(), alt),
        ]);
    }

    /// Item 7: only what this session pressed and not released is let go.
    #[tokio::test]
    async fn release_all_releases_only_what_is_still_held() {
        // Nothing held: nothing on the wire.
        let (w, _) = run(vec![ws_bridge::WsCommand::ReleaseAll]).await;
        assert!(w.is_empty(), "{:?}", w);

        // A held middle button and a held key; the released left button is gone.
        let (w, _) = run(vec![
            ws_bridge::WsCommand::MouseDown { x: 1, y: 2, button: Some("middle".into()) },
            ws_bridge::WsCommand::MouseDown { x: 1, y: 2, button: None },
            ws_bridge::WsCommand::KeyDown { key: "65".into() },
            ws_bridge::WsCommand::KeyUp { key: "65".into() },
            ws_bridge::WsCommand::KeyDown { key: "9".into() },
            ws_bridge::WsCommand::MouseUp { x: 1, y: 2, button: None },
            ws_bridge::WsCommand::MouseMove { x: 7, y: 8, button: None },
            ws_bridge::WsCommand::ReleaseAll,
            ws_bridge::WsCommand::ReleaseAll,
        ]).await;
        // Everything before the release_all is accounted for: 5 x (move + mouse), then
        // the release_all is one middle-up at the last pointer position (7, 8), and
        // the second release_all adds nothing.
        assert_eq!(w.len(), 12);
        assert_eq!(mice(&w[10..]), vec![(2 | 0x04 << 3, 7, 8, vec![])]);
        // The key still held (65 was released, 9 was not) gets its up.
        assert_eq!(keys(&w), vec![
            "mode=1 chr=65 mods=[] press=false down=true".to_owned(),
            "mode=1 chr=65 mods=[] press=false down=false".to_owned(),
            "mode=1 chr=9 mods=[] press=false down=true".to_owned(),
            "mode=1 chr=9 mods=[] press=false down=false".to_owned(),
        ]);
    }

    const NAV_DOWN_UP: [(i32, i32, i32, Vec<i32>); 2] = [(33, 0, 0, Vec::new()), (34, 0, 0, Vec::new())];

    /// `nav` sends one bare right-up for Back, wheel-down + wheel-up for Home, and for
    /// Recent the same pair each preceded by a move (required on a real tablet), at the
    /// last pointer position.
    #[tokio::test]
    async fn nav_sends_the_android_navigation_mouse_events() {
        use ws_bridge::NavAction;
        let nav = |action| ws_bridge::WsCommand::Nav { action };
        // No pointer position known: (0, 0).
        let (w, _) = run(vec![nav(NavAction::Back)]).await;
        assert_eq!(w.len(), 1, "{:?}", w);
        assert_eq!(mice(&w), vec![(18, 0, 0, vec![])]);

        let (w, _) = run(vec![nav(NavAction::Home)]).await;
        assert_eq!(w.len(), 2, "{:?}", w);
        assert_eq!(mice(&w), NAV_DOWN_UP.to_vec());

        // The handler returns after the down, well inside the hold: the up is not awaited.
        let started = std::time::Instant::now();
        let (_, bridge) = run_with(|(session, bridge, mut stream, mut rx, seen)| async move {
            handle_command(nav(NavAction::Recent), &session, &bridge, &mut stream).await;
            assert!(started.elapsed() < NAV_RECENT_HOLD / 2, "{:?}", started.elapsed());
            assert_eq!(mice(&take(&mut rx, &seen)), vec![(0, 0, 0, vec![]), (33, 0, 0, vec![])], "only the down so far");
            tokio::time::sleep(NAV_RECENT_HOLD / 4).await;
            // Still inside the hold: nothing more queued.
            assert!(started.elapsed() < NAV_RECENT_HOLD, "{:?}", started.elapsed());
            assert_eq!(mice(&take(&mut rx, &seen)).len(), 2, "the up came early");
            assert!(wait_recent_up(&mut rx, &seen, started).await >= NAV_RECENT_HOLD);
        }).await;
        let elapsed = started.elapsed();
        // Past the peer's 200 ms LONG_TAP_DELAY by a wide margin, so its timer fires
        // RECENTS before the up arrives (400 ms was seen to act as HOME on a tablet).
        assert!(elapsed >= NAV_RECENT_HOLD, "{elapsed:?}");
        assert!(elapsed <= NAV_RECENT_HOLD + std::time::Duration::from_millis(750), "{elapsed:?}");
        assert!(bridge.take_held().is_empty(), "the up released the wheel button");

        // The last pointer position, not (0, 0) — `nav` sends no position change.
        let (w, bridge) = run(vec![
            ws_bridge::WsCommand::MouseMove { x: 300, y: 400, button: None },
            nav(NavAction::Back),
            nav(NavAction::Home),
        ]).await;
        assert_eq!(mice(&w), vec![
            (0, 300, 400, vec![]),
            (18, 300, 400, vec![]),
            (33, 300, 400, vec![]),
            (34, 300, 400, vec![]),
        ]);
        assert_eq!(bridge.get_pointer(), (300, 400));
    }

    /// `release_all` inside the `nav recent` hold: it lets the recorded wheel button go
    /// (one up, at the pointer position), the spawned task then sends no second up and
    /// nothing stays recorded. And once the session has ended, the task sends nothing.
    #[tokio::test]
    async fn release_all_inside_the_nav_recent_hold_sends_the_only_up() {
        use ws_bridge::{ConnState, NavAction, WsCommand};
        let nav_recent = || WsCommand::Nav { action: NavAction::Recent };
        let (w, bridge) = run_with(|(session, bridge, mut stream, mut rx, seen)| async move {
            handle_command(nav_recent(), &session, &bridge, &mut stream).await;
            assert_eq!(mice(&take(&mut rx, &seen)), vec![(0, 0, 0, vec![]), (33, 0, 0, vec![])]);
            // Still inside the hold.
            handle_command(WsCommand::ReleaseAll, &session, &bridge, &mut stream).await;
            assert_eq!(mice(&take(&mut rx, &seen)), vec![
                (0, 0, 0, vec![]), (33, 0, 0, vec![]), (34, 0, 0, vec![]),
            ], "release_all sent the wheel-button-up, at the pointer position");
            assert!(bridge.take_held().is_empty(), "release_all took the wheel button");
            // Past the hold: no second up from the spawned task.
            tokio::time::sleep(NAV_RECENT_HOLD + std::time::Duration::from_millis(250)).await;
            assert_eq!(mice(&take(&mut rx, &seen)).len(), 3, "exactly one up");

            // The session ends inside the hold: the task sends no up and drops the record.
            bridge.set_state(ConnState::Connected);
            handle_command(nav_recent(), &session, &bridge, &mut stream).await;
            assert_eq!(mice(&take(&mut rx, &seen)).len(), 5);
            bridge.set_disconnected("Session closed");
            tokio::time::sleep(NAV_RECENT_HOLD + std::time::Duration::from_millis(250)).await;
            assert_eq!(mice(&take(&mut rx, &seen)).len(), 5, "no up after the session ended");
            assert!(bridge.take_held().is_empty(), "the record was dropped");
        }).await;
        assert_eq!(mice(&w), vec![
            (0, 0, 0, vec![]), (33, 0, 0, vec![]), (34, 0, 0, vec![]),
            (0, 0, 0, vec![]), (33, 0, 0, vec![]),
        ]);
        assert!(bridge.take_held().is_empty());
        // No lone up of a button this session never pressed.
        assert!(mice(&w).iter().all(|(m, ..)| *m != crate::common::input::MOUSE_TYPE_UP));
    }

    /// The two halves of `home` must reach the peer inside its 200 ms long-tap timer.
    #[tokio::test]
    async fn nav_home_down_and_up_are_back_to_back() {
        let (w, _) = run(vec![ws_bridge::WsCommand::Nav { action: ws_bridge::NavAction::Home }]).await;
        assert_eq!(mice(&w), NAV_DOWN_UP.to_vec());
        // Both were queued by the time `handle_command` returned, without a sleep in between:
        // re-running the pair takes well under the timer.
        let started = std::time::Instant::now();
        let (w, _) = run(vec![ws_bridge::WsCommand::Nav { action: ws_bridge::NavAction::Home }]).await;
        assert_eq!(mice(&w), NAV_DOWN_UP.to_vec());
        assert!(started.elapsed() < std::time::Duration::from_millis(200), "{:?}", started.elapsed());
    }

    /// `nav` leaves nothing recorded as pressed, so a following `release_all` has no up
    /// to send (`recent`: once its up has gone out).
    #[tokio::test]
    async fn nav_leaves_nothing_held_for_release_all() {
        use ws_bridge::NavAction;
        let nav = |action| ws_bridge::WsCommand::Nav { action };
        for action in [NavAction::Back, NavAction::Home, NavAction::Recent] {
            let expected = match action {
                NavAction::Back => 1,
                NavAction::Home => 2,
                NavAction::Recent => 4,
            };
            let (w, bridge) = run_with(|(session, bridge, mut stream, mut rx, seen)| async move {
                let started = std::time::Instant::now();
                handle_command(nav(action), &session, &bridge, &mut stream).await;
                if action == NavAction::Recent {
                    assert_eq!(mice(&take(&mut rx, &seen)), vec![(0, 0, 0, vec![]), (33, 0, 0, vec![])]);
                    assert!(wait_recent_up(&mut rx, &seen, started).await >= NAV_RECENT_HOLD);
                    assert_eq!(bridge.take_held(), Vec::<String>::new(), "the up released the wheel button");
                }
                // Nothing held any more: the release_all sends no up.
                handle_command(ws_bridge::WsCommand::ReleaseAll, &session, &bridge, &mut stream).await;
                assert_eq!(mice(&take(&mut rx, &seen)).len(), expected, "release_all sent nothing");
                handle_command(nav(action), &session, &bridge, &mut stream).await;
                if action == NavAction::Recent {
                    assert_eq!(mice(&take(&mut rx, &seen)).len(), expected + 2);
                    assert!(wait_recent_up(&mut rx, &seen, started).await >= NAV_RECENT_HOLD);
                }
                take(&mut rx, &seen);
            }).await;
            assert!(bridge.take_held().is_empty(), "{action:?}");
            assert_eq!(w.len(), expected * 2, "{action:?}: {:?}", w);
            if action == NavAction::Recent {
                assert_eq!(mice(&w), vec![
                    (0, 0, 0, vec![]), (33, 0, 0, vec![]), (0, 0, 0, vec![]), (34, 0, 0, vec![]),
                    (0, 0, 0, vec![]), (33, 0, 0, vec![]), (0, 0, 0, vec![]), (34, 0, 0, vec![]),
                ]);
            }
            // No message carries a lone up bit of a button this session never pressed.
            assert!(mice(&w).iter().all(|(m, ..)| *m != crate::common::input::MOUSE_TYPE_UP), "{action:?}");
        }
    }

    /// `keydown`/`keyup`/`keypress` take a named key through the same mapping as `hotkey`
    /// (`enter` is ControlKey::Return = 27, `tab` = 31, `a` is a Legacy chr), and still take a
    /// numeric code as before (`KeyboardMode::Map`, `chr = code`).
    #[tokio::test]
    async fn keydown_keyup_keypress_take_named_and_numeric_keys() {
        let (w, _) = run(vec![ws_bridge::WsCommand::KeyDown { key: "enter".into() },
                              ws_bridge::WsCommand::KeyUp { key: "enter".into() }]).await;
        assert_eq!(keys(&w), vec![
            "mode=0 ck=27 mods=[] press=false down=true".to_owned(),
            "mode=0 ck=27 mods=[] press=false down=false".to_owned()]);

        let (w, _) = run(vec![ws_bridge::WsCommand::KeyDown { key: "65".into() },
                              ws_bridge::WsCommand::KeyUp { key: "65".into() }]).await;
        assert_eq!(keys(&w), vec![
            "mode=1 chr=65 mods=[] press=false down=true".to_owned(),
            "mode=1 chr=65 mods=[] press=false down=false".to_owned()]);

        // Every name the `key` command maps is accepted by `keydown`, as the same key event.
        for name in ["escape", "f5", "arrowup", "pageup", "numpad9", "delete", "printscreen", "pause"] {
            let (w, _) = run(vec![ws_bridge::WsCommand::KeyDown { key: name.into() }]).await;
            let (w2, _) = run(vec![ws_bridge::WsCommand::NamedKey { key: name.into() }]).await;
            assert_eq!(keys(&w).len(), 1, "{name}");
            assert_eq!(first_half(&keys(&w)[0]), first_half(&keys(&w2)[0]), "{name}");
            assert!(keys(&w)[0].ends_with("down=true"), "{name}");
        }

        // `keypress` = down, then up, of the same key.
        let (w, _) = run(vec![ws_bridge::WsCommand::KeyPress { key: "tab".into() }]).await;
        assert_eq!(keys(&w), vec![
            "mode=0 ck=31 mods=[] press=false down=true".to_owned(),
            "mode=0 ck=31 mods=[] press=false down=false".to_owned()]);
        let (w, _) = run(vec![ws_bridge::WsCommand::KeyPress { key: "9".into() }]).await;
        assert_eq!(keys(&w), vec![
            "mode=1 chr=9 mods=[] press=false down=true".to_owned(),
            "mode=1 chr=9 mods=[] press=false down=false".to_owned()]);
        // A single character goes as a Legacy chr, as for `hotkey`.
        let (w, _) = run(vec![ws_bridge::WsCommand::KeyDown { key: "a".into() }]).await;
        assert_eq!(keys(&w), vec!["mode=0 chr=97 mods=[] press=false down=true".to_owned()]);

        // Not a key: nothing is sent for keydown/keyup/keypress.
        let (w, _) = run(vec![ws_bridge::WsCommand::KeyDown { key: "not-a-key".into() },
                              ws_bridge::WsCommand::KeyUp { key: "not-a-key".into() },
                              ws_bridge::WsCommand::KeyPress { key: "not-a-key".into() }]).await;
        assert!(w.is_empty(), "{:?}", keys(&w));

        // A held named key is released by release_all, the same way it was pressed.
        let (w, _) = run(vec![ws_bridge::WsCommand::KeyDown { key: "f2".into() },
                              ws_bridge::WsCommand::ReleaseAll,
                              ws_bridge::WsCommand::ReleaseAll]).await;
        assert_eq!(keys(&w), vec![
            "mode=0 ck=13 mods=[] press=false down=true".to_owned(),
            "mode=0 ck=13 mods=[] press=false down=false".to_owned()]);
    }

    fn first_half(k: &str) -> String {
        k.split(' ').take(2).collect::<Vec<_>>().join(" ")
    }

    /// Item 1 (characterisation): `type` sends exactly upstream's `input_string`
    /// event (`ui_session_interface.rs:914`): Legacy mode, `press`, `seq`.
    #[tokio::test]
    async fn type_sends_the_upstream_input_string_event() {
        let (w, _) = run(vec![ws_bridge::WsCommand::Type { text: "rd-mcp test".into(), shift_enter_newlines: false }]).await;
        assert_eq!(keys(&w), vec!["mode=0 seq_len=11 mods=[] press=true down=false".to_owned()]);
    }

    /// The wire log never contains typed text: a `type` of `hunter2` reaches
    /// the peer as a `Seq` event, but its log line shows only `seq_len=7`.
    #[tokio::test]
    async fn type_text_reaches_the_wire_but_not_the_log() {
        let (w, _) = run(vec![ws_bridge::WsCommand::Type { text: "hunter2".into(), shift_enter_newlines: false }]).await;
        assert_eq!(keys(&w), vec!["mode=0 seq_len=7 mods=[] press=true down=false".to_owned()]);
        let ke = w.iter().find_map(|msg| match msg.union {
            Some(message::Union::KeyEvent(ref ke)) => Some(ke),
            _ => None,
        }).expect("key event on the wire");
        assert!(matches!(ke.union, Some(key_event::Union::Seq(ref s)) if s == "hunter2"));
        let line = describe_message(&message::Union::KeyEvent(ke.clone()));
        assert!(line.contains("seq_len=7"), "{}", line);
        assert!(!line.contains("hunter2"), "{}", line);
        assert_eq!(line, "key mode=0 chr=0 control_key=Unknown seq_len=7 modifiers=[] press=true down=false");
    }
}
