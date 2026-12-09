use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::transport::Transport;

/// Explicit severity for an out-of-band Fleet operator alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AlertSeverity {
    Warning,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetAlert {
    pub session_id: String,
    pub workspace: Option<String>,
    pub label: String,
    pub kind: String,
    pub summary: String,
    pub detail: String,
    pub severity: AlertSeverity,
}

/// Out-of-band notification port so daemon health checks can page the operator
/// without coupling `fleet-dispatch` to any desktop or chat binary.
pub trait AlertSink: Send + Sync + std::fmt::Debug {
    fn emit(&self, alert: &FleetAlert) -> Result<(), String>;
}

/// Public built-in sink: best-effort desktop notification via `notify-send` when installed,
/// and tracing log otherwise (graceful no-op on headless Linux/macOS servers).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemAlertSink;

impl AlertSink for SystemAlertSink {
    fn emit(&self, alert: &FleetAlert) -> Result<(), String> {
        let urgency = match alert.severity {
            AlertSeverity::Warning => "normal",
            AlertSeverity::Critical => "critical",
        };
        let title = format!("Fleet: {} ({})", alert.summary, alert.session_id);
        let body = if alert.detail.is_empty() {
            format!("{} [{}]", alert.label, alert.kind)
        } else {
            format!("{} [{}]: {}", alert.label, alert.kind, alert.detail)
        };
        let _ = Transport::Local.run(
            &[
                "notify-send",
                "-a",
                "Fleet",
                "-u",
                urgency,
                title.as_str(),
                body.as_str(),
            ],
            None,
            None,
            Duration::from_secs(3),
        );
        Ok(())
    }
}

/// Deterministic in-memory alert sink for simulations and pure boundary tests.
#[derive(Debug, Default)]
pub struct SimAlertSink {
    alerts: Mutex<Vec<FleetAlert>>,
}

impl SimAlertSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn alerts(&self) -> Vec<FleetAlert> {
        self.alerts
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.clone())
    }
}

impl AlertSink for SimAlertSink {
    fn emit(&self, alert: &FleetAlert) -> Result<(), String> {
        let mut guard = self
            .alerts
            .lock()
            .map_err(|_| "alert sink lock poisoned".to_owned())?;
        guard.push(alert.clone());
        Ok(())
    }
}
