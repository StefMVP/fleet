#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fleet_adapters::clock::SimClock;
use fleet_adapters::session_host::{SessionHost, SimSessionHost};
use fleet_core::config::ThroughputConfig;
use fleet_core::owner::OwnerPolicy;
use fleet_core::scheduler::{BackendAvailability, BackendTelemetry};
use fleet_core::signals::FleetSignal;
use fleet_dispatch::{DispatchError, DispatchRequest, Dispatcher};
use fleet_scheduler::rebalance::{RebalanceAction, RunningWorkload, plan_rebalance};
use fleet_store::FleetStore;

struct Lcg(u64);
impl Lcg {
    const fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    fn next_bool(&mut self) -> bool {
        (self.next_u64() >> 63) == 1
    }
}

fn emit(event: &serde_json::Value) {
    if let Ok(line) = serde_json::to_string(event) {
        println!("{line}");
    }
}

fn node(name: &str, draining: bool) -> BackendTelemetry {
    BackendTelemetry {
        name: name.to_owned(),
        availability: BackendAvailability::from_flags(true, true, draining),
        role: fleet_core::scheduler::BackendRole::Primary,
        budget_cpus: 16,
        used_cpus: 2,
        budget_memory_mb: 32_768,
        used_memory_mb: 4_096,
        used_jobs: 1,
        max_jobs: Some(6),
        host_reserve_mb: 2_048,
        total_memory_mb: 32_768,
        available_memory_mb: 28_000,
        starting_unresident_mb: 0,
        cpu_pct: 12.0,
        load1: 0.8,
        load5: 0.6,
        load15: 0.5,
        cpu_pressure: 0.5,
        memory_pressure: 0.0,
        io_pressure: 0.1,
        disk_total_mb: 500_000,
        disk_free_mb: 250_000,
        temp_c: Some(55.0),
        temp_crit_c: Some(105.0),
        temp_warn_c: None,
        temp_crit_override_c: None,
        throttle_count: None,
        ssh_rtt_ms: Some(4),
        capabilities: BTreeSet::new(),
        warm_bases: BTreeSet::new(),
    }
}

fn verify_rebalance_portability() -> Result<usize, &'static str> {
    let backends = [node("worker-a", true), node("worker-b", false)];
    let workloads = [
        RunningWorkload {
            job_id: "portable-1".to_owned(),
            backend: "worker-a".to_owned(),
            cpus: 2,
            memory_mb: 2048,
            base_key: None,
            capabilities: BTreeSet::new(),
            portable: true,
        },
        RunningWorkload {
            job_id: "pinned-local".to_owned(),
            backend: "worker-a".to_owned(),
            cpus: 2,
            memory_mb: 2048,
            base_key: None,
            capabilities: BTreeSet::new(),
            portable: false,
        },
    ];
    let actions = plan_rebalance(&backends, &workloads, &ThroughputConfig::default());
    for action in &actions {
        if let RebalanceAction::DrainMigrate { job_id, .. } = action
            && job_id == "pinned-local"
        {
            return Err("nonportable_job_migrated");
        }
    }
    Ok(actions.len())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let seed = args
        .windows(2)
        .find(|w| w[0] == "--seed")
        .and_then(|w| w[1].parse::<u64>().ok())
        .unwrap_or(1);
    let mut rng = Lcg::new(seed);

    let Ok(mut store) = FleetStore::open_in_memory() else {
        emit(&serde_json::json!({"event": "invariant", "name": "store_open_failed"}));
        return ExitCode::from(1);
    };
    let host = SimSessionHost::new();
    let clock = SimClock::new(10_000);
    let Ok(policy) = OwnerPolicy::new(["owner-ws".to_owned()], ["/src/app".to_owned()]) else {
        emit(&serde_json::json!({"event": "invariant", "name": "policy_error"}));
        return ExitCode::from(1);
    };

    let mut dispatcher = Dispatcher::new(&mut store, &host, &clock, &policy);
    for idx in 0..10_u32 {
        let target_owner = rng.next_bool();
        let req = DispatchRequest {
            id: format!("job-{idx}"),
            title: "Sim task".to_owned(),
            repo: "org/app".to_owned(),
            branch: format!("fix/sim-{idx}"),
            cwd: if target_owner {
                PathBuf::from("/src/app")
            } else {
                PathBuf::from(format!("/src/app/.worktrees/sim-{idx}"))
            },
            workspace_hint: Some("worker-ws".to_owned()),
            command: vec!["codex".to_owned()],
            prompt: "solve".to_owned(),
        };
        let res = dispatcher.dispatch(&req, |repo, wt| {
            repo == Path::new("/src/app") && wt == req.cwd.as_path()
        });
        if target_owner {
            if !matches!(res, Err(DispatchError::OwnerProtected)) {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "owner_checkout_dispatched", "idx": idx}),
                );
                return ExitCode::from(1);
            }
            continue;
        }
        let Ok(rec) = res else {
            emit(
                &serde_json::json!({"event": "invariant", "name": "valid_worktree_dispatch_failed", "idx": idx}),
            );
            return ExitCode::from(1);
        };
        if let Some(sid) = &rec.session_id
            && dispatcher
                .push_signal(
                    sid,
                    &FleetSignal::TimeboxWarning {
                        pct_elapsed: 75,
                        remaining_secs: 300,
                    },
                )
                .is_err()
        {
            emit(&serde_json::json!({"event": "invariant", "name": "signal_delivery_failed"}));
            return ExitCode::from(1);
        }
    }

    let actions_count = match verify_rebalance_portability() {
        Ok(n) => n,
        Err(inv) => {
            emit(&serde_json::json!({"event": "invariant", "name": inv}));
            return ExitCode::from(1);
        }
    };
    if host.list_sessions().is_err() {
        emit(&serde_json::json!({"event": "invariant", "name": "host_error"}));
        return ExitCode::from(1);
    }
    emit(&serde_json::json!({"event": "complete", "seed": seed, "actions": actions_count}));
    ExitCode::SUCCESS
}
