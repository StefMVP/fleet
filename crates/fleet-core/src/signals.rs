use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::state::{AttemptId, LeaseEpoch};

/// Explicit delivery lifecycle for a deduplicated `(session_id, event_id)` signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SignalDeliveryState {
    /// Claimed before invoking `SessionHost::send_signal`. Remains in this state
    /// if the sender is killed mid-flight, suppressing duplicate sends within the
    /// stale window.
    InFlight,
    /// `SessionHost::send_signal` succeeded. Permanently suppresses duplicates for
    /// this `(session_id, event_id)` until pruned after the retention window.
    Delivered,
    /// `SessionHost::send_signal` returned a deterministic pre-delivery error so
    /// a later retry is allowed to reclaim the key.
    Failed,
}

impl SignalDeliveryState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InFlight => "in-flight",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for SignalDeliveryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SignalDeliveryState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "in-flight" => Ok(Self::InFlight),
            "delivered" => Ok(Self::Delivered),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown signal delivery state '{other}'")),
        }
    }
}

/// Structured signals pushed from Fleet to an active agent to increase throughput
/// and prevent silent stalls, timeouts, or wasted quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FleetSignal {
    TimeboxWarning {
        pct_elapsed: u8,
        remaining_secs: u64,
    },
    QuotaHandoff {
        account: String,
        reason: String,
    },
    EventWake {
        event_id: String,
        summary: String,
    },
    MainConflict {
        branch: String,
        touched_paths: Vec<String>,
    },
    StallNudge {
        reason: String,
        repeated_count: u32,
    },
    HostDraining {
        backend: String,
        grace_secs: u64,
    },
}

/// Structured signals reported from an agent back to Fleet, fenced by attempt + lease epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AgentSignal {
    Heartbeat {
        attempt: AttemptId,
        lease_epoch: LeaseEpoch,
        phase: String,
        metric_value: Option<f64>,
        note: Option<String>,
    },
    WaitingOn {
        attempt: AttemptId,
        lease_epoch: LeaseEpoch,
        event_id: String,
        description: String,
    },
    CheckpointReady {
        attempt: AttemptId,
        lease_epoch: LeaseEpoch,
        next_step: String,
    },
    ResourceHint {
        attempt: AttemptId,
        lease_epoch: LeaseEpoch,
        cpus: u32,
        memory_mb: u64,
    },
}
