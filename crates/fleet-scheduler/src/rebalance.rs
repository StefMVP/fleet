use std::collections::BTreeSet;

use fleet_core::config::ThroughputConfig;
use fleet_core::scheduler::{
    BackendRole, BackendTelemetry, NodeHealth, PlacementRequest, Priority, SizingVerdict,
    classify_node_health, select_backend,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum RebalanceAction {
    DrainMigrate {
        job_id: String,
        from_backend: String,
        to_backend: String,
        reason: String,
    },
    ReplicateWarmBase {
        base_key: String,
        from_backend: String,
        to_backend: String,
    },
    RightSizeProfile {
        repo: String,
        check_name: String,
        verdict: SizingVerdict,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningWorkload {
    pub job_id: String,
    pub backend: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub base_key: Option<String>,
    pub capabilities: BTreeSet<String>,
    pub portable: bool,
}

/// Computes non-disruptive rebalancing actions to maximize cluster throughput:
/// 1. Migrate portable jobs off draining/critical/offline hosts onto healthy capacity.
/// 2. Replicate warm bases from busy hosts onto idle healthy hosts ahead of bursts.
pub fn plan_rebalance(
    backends: &[BackendTelemetry],
    workloads: &[RunningWorkload],
    limits: &ThroughputConfig,
) -> Vec<RebalanceAction> {
    let mut actions = Vec::new();
    let mut projected: Vec<BackendTelemetry> = backends.to_vec();

    // 1. Migrate portable workloads off draining or critical hosts.
    for work in workloads {
        if !work.portable {
            continue;
        }
        let Some(host) = projected.iter().find(|b| b.name == work.backend) else {
            continue;
        };
        let health = classify_node_health(host, 0);
        if !host.is_draining() && health != NodeHealth::Critical {
            continue;
        }
        let reason = if host.is_draining() {
            "source backend draining".to_owned()
        } else {
            "source backend critical".to_owned()
        };
        let req = PlacementRequest {
            cpus: work.cpus,
            memory_mb: work.memory_mb,
            base_key: work.base_key.clone(),
            required_capabilities: work.capabilities.clone(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let candidates: Vec<BackendTelemetry> = projected
            .iter()
            .filter(|b| b.name != work.backend)
            .cloned()
            .collect();
        let decision = select_backend(&candidates, &req, limits);
        if let Some(dest) = decision.selected {
            if let Some(target_host) = projected.iter_mut().find(|b| b.name == dest) {
                target_host.used_cpus = target_host.used_cpus.saturating_add(work.cpus);
                target_host.used_memory_mb =
                    target_host.used_memory_mb.saturating_add(work.memory_mb);
                target_host.used_jobs = target_host.used_jobs.saturating_add(1);
            }
            actions.push(RebalanceAction::DrainMigrate {
                job_id: work.job_id.clone(),
                from_backend: work.backend.clone(),
                to_backend: dest,
                reason,
            });
        }
    }

    // 2. Proactively replicate warm bases to healthy online idle peers missing those bases.
    let all_warm: Vec<(String, String)> = backends
        .iter()
        .filter(|b| b.is_online() && b.is_enabled())
        .flat_map(|b| {
            b.warm_bases
                .iter()
                .map(move |base| (base.clone(), b.name.clone()))
        })
        .collect();
    let mut seen_target: BTreeSet<(String, String)> = BTreeSet::new();
    for (base_key, source_name) in all_warm {
        for peer in backends {
            if peer.name == source_name
                || peer.role != BackendRole::Primary
                || !peer.availability.is_admittable()
                || peer.warm_bases.contains(&base_key)
                || classify_node_health(peer, 0) != NodeHealth::Normal
            {
                continue;
            }
            if seen_target.insert((base_key.clone(), peer.name.clone())) {
                actions.push(RebalanceAction::ReplicateWarmBase {
                    base_key: base_key.clone(),
                    from_backend: source_name.clone(),
                    to_backend: peer.name.clone(),
                });
            }
        }
    }

    actions
}
