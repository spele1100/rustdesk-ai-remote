//! Headless session handler for AI-controlled remote desktop.
//!
//! Implements the Interface trait to provide a headless client that
//! connects to a remote RustDesk instance and exposes video/input
//! via the WebSocket bridge.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use hbb_common::{
    config::PeerConfig,
    log,
    rendezvous_proto::ConnType,
    tokio::sync::mpsc,
    Stream,
};
// hbb_common no longer re-exports the protobuf modules; they live in the base crate now.
use base::message_proto::*;

use crate::client::*;
use crate::ws_bridge::WsBridge;

/// Headless session that implements Interface for headless control.
#[derive(Clone)]
pub struct HeadlessSession {
    id: String,
    lc: Arc<RwLock<LoginConfigHandler>>,
    sender: mpsc::UnboundedSender<Data>,
    password: String,
    os_username: String,
    os_password: String,
    bridge: Arc<WsBridge>,
}

impl HeadlessSession {
    pub fn new(id: &str, password: &str, sender: mpsc::UnboundedSender<Data>, bridge: Arc<WsBridge>) -> Self {
        Self::with_os_credentials(id, password, "", "", sender, bridge)
    }

    pub fn with_os_credentials(
        id: &str,
        password: &str,
        os_username: &str,
        os_password: &str,
        sender: mpsc::UnboundedSender<Data>,
        bridge: Arc<WsBridge>,
    ) -> Self {
        let session = Self {
            id: id.to_owned(),
            sender,
            password: password.to_owned(),
            os_username: os_username.to_owned(),
            os_password: os_password.to_owned(),
            lc: Default::default(),
            bridge,
        };
        session.lc.write().unwrap().initialize(
            id.to_owned(),
            ConnType::DEFAULT_CONN,
            None,
            false,
            None,
            None,
            None,
            "",
        );
        session
    }
}

#[async_trait]
impl Interface for HeadlessSession {
    fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
        self.lc.clone()
    }

    fn send(&self, data: Data) {
        self.sender.send(data).ok();
    }

    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str) {
        match msgtype {
            "input-password" => {
                self.sender
                    .send(Data::Login((
                        self.os_username.clone(),
                        self.os_password.clone(),
                        self.password.clone(),
                        true,
                    )))
                    .ok();
            }
            msg if msg.contains("error") => {
                log::error!("[headless] {} {}: {}", msgtype, title, text);
            }
            _ => {
                log::info!("[headless] {} {}: {}", msgtype, title, text);
            }
        }
    }

    fn update_direct(&self, direct: Option<bool>) {
        self.lc.write().unwrap().direct = direct;
        self.bridge.set_direct(direct);
    }

    fn handle_login_error(&self, err: &str) -> bool {
        self.bridge.set_login_error(Some(err.to_owned()));
        handle_login_error(self.lc.clone(), err, self)
    }

    fn handle_peer_info(&self, pi: PeerInfo) {
        self.lc.write().unwrap().handle_peer_info(&pi);
        // Get display info from peer info
        let w = pi.displays.first().map(|d| d.width).unwrap_or(0);
        let h = pi.displays.first().map(|d| d.height).unwrap_or(0);
        let platform = crate::ws_bridge::Platform::from_proto(&pi.platform);
        log::info!("[headless] Connected to peer: {}x{} platform={}", w, h, platform);
        // Peer info is only sent after successful login
        self.bridge.set_login_error(None);
        self.bridge.set_state(crate::ws_bridge::ConnState::Connected);
        for (idx, d) in pi.displays.iter().enumerate() {
            self.bridge.update_screen_size(idx, d.width, d.height);
        }
        self.bridge.set_peer_platform(platform);
        // Store full peer info as JSON
        let displays: Vec<serde_json::Value> = pi.displays.iter().map(|d| {
            serde_json::json!({"x": d.x, "y": d.y, "width": d.width, "height": d.height, "name": d.name, "online": d.online})
        }).collect();
        self.bridge.set_peer_info(serde_json::json!({
            "username": pi.username,
            "hostname": pi.hostname,
            "platform": pi.platform,
            "version": pi.version,
            "displays": displays,
        }));
    }

    async fn handle_hash(
        &self,
        pass: &str,
        hash: Hash,
        trust: &mut crate::trusted_devices::client::Session,
        peer: &mut Stream,
    ) -> bool {
        handle_hash(self.lc.clone(), pass, hash, self, trust, peer).await
    }

    async fn handle_login_from_ui(
        &self,
        os_username: String,
        os_password: String,
        password: String,
        remember: bool,
        trust: &mut crate::trusted_devices::client::Session,
        peer: &mut Stream,
    ) {
        handle_login_from_ui(
            self.lc.clone(),
            os_username,
            os_password,
            password,
            remember,
            trust,
            peer,
        )
        .await
        .ok();
    }

    async fn handle_test_delay(&self, t: TestDelay, peer: &mut Stream) {
        handle_test_delay(t, peer).await;
    }

    fn set_multiple_windows_session(&self, _sessions: Vec<WindowsSession>) {}
}
