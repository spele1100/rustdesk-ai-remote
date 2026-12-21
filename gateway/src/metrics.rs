//! Prometheus metrics and real-time SSE event broadcast bus.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

/// Real-time gateway event broadcast to `GET /events` SSE subscribers.
#[derive(Clone, Debug, Serialize)]
pub struct GatewayEvent {
    pub ts: String,
    pub kind: String,
    pub session_id: Option<String>,
    pub owner_agent: Option<String>,
    pub detail: Value,
}

/// Lock-free Prometheus counters & gauges + SSE broadcast channel.
pub struct Telemetry {
    pub sessions_created: AtomicU64,
    pub sessions_closed: AtomicU64,
    pub inputs_total: AtomicU64,
    pub screenshots_total: AtomicU64,
    pub reconnects_total: AtomicU64,
    pub file_transfers_total: AtomicU64,
    pub terminal_ops_total: AtomicU64,
    pub system_actions_total: AtomicU64,
    pub auth_failures_total: AtomicU64,
    pub policy_denials_total: AtomicU64,
    events_tx: broadcast::Sender<GatewayEvent>,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl Telemetry {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            sessions_created: AtomicU64::new(0),
            sessions_closed: AtomicU64::new(0),
            inputs_total: AtomicU64::new(0),
            screenshots_total: AtomicU64::new(0),
            reconnects_total: AtomicU64::new(0),
            file_transfers_total: AtomicU64::new(0),
            terminal_ops_total: AtomicU64::new(0),
            system_actions_total: AtomicU64::new(0),
            auth_failures_total: AtomicU64::new(0),
            policy_denials_total: AtomicU64::new(0),
            events_tx,
        }
    }

    pub fn emit(&self, kind: &str, session_id: Option<&str>, owner_agent: Option<&str>, detail: Value) {
        let _ = self.events_tx.send(GatewayEvent {
            ts: crate::timeutil::rfc3339_ms(crate::timeutil::now_ms()),
            kind: kind.to_string(),
            session_id: session_id.map(str::to_string),
            owner_agent: owner_agent.map(str::to_string),
            detail,
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.events_tx.subscribe()
    }

    /// Render counters and active session gauge in Prometheus text exposition format 0.0.4.
    pub fn render_prometheus(&self, active_sessions: usize) -> String {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "# HELP rd_mcp_sessions_active Currently tracked sessions\n\
             # TYPE rd_mcp_sessions_active gauge\n\
             rd_mcp_sessions_active {active_sessions}\n\
             # HELP rd_mcp_sessions_created_total Total sessions created\n\
             # TYPE rd_mcp_sessions_created_total counter\n\
             rd_mcp_sessions_created_total {}\n\
             # HELP rd_mcp_sessions_closed_total Total sessions closed\n\
             # TYPE rd_mcp_sessions_closed_total counter\n\
             rd_mcp_sessions_closed_total {}\n\
             # HELP rd_mcp_inputs_total Total input commands forwarded\n\
             # TYPE rd_mcp_inputs_total counter\n\
             rd_mcp_inputs_total {}\n\
             # HELP rd_mcp_screenshots_total Total screenshots captured\n\
             # TYPE rd_mcp_screenshots_total counter\n\
             rd_mcp_screenshots_total {}\n\
             # HELP rd_mcp_reconnects_total Total successful session reconnects\n\
             # TYPE rd_mcp_reconnects_total counter\n\
             rd_mcp_reconnects_total {}\n\
             # HELP rd_mcp_file_transfers_total Total file transfer operations\n\
             # TYPE rd_mcp_file_transfers_total counter\n\
             rd_mcp_file_transfers_total {}\n\
             # HELP rd_mcp_terminal_ops_total Total terminal operations\n\
             # TYPE rd_mcp_terminal_ops_total counter\n\
             rd_mcp_terminal_ops_total {}\n\
             # HELP rd_mcp_system_actions_total Total remote system/power actions\n\
             # TYPE rd_mcp_system_actions_total counter\n\
             rd_mcp_system_actions_total {}\n\
             # HELP rd_mcp_auth_failures_total Total rejected HTTP bearer auth attempts\n\
             # TYPE rd_mcp_auth_failures_total counter\n\
             rd_mcp_auth_failures_total {}\n\
             # HELP rd_mcp_policy_denials_total Total per-agent ACL/guardrail denials\n\
             # TYPE rd_mcp_policy_denials_total counter\n\
             rd_mcp_policy_denials_total {}\n",
            g(&self.sessions_created),
            g(&self.sessions_closed),
            g(&self.inputs_total),
            g(&self.screenshots_total),
            g(&self.reconnects_total),
            g(&self.file_transfers_total),
            g(&self.terminal_ops_total),
            g(&self.system_actions_total),
            g(&self.auth_failures_total),
            g(&self.policy_denials_total),
        )
    }
}
