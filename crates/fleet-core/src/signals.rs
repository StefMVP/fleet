use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::state::{AttemptId, LeaseEpoch};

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
