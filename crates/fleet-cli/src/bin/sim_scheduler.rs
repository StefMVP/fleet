#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::process::ExitCode;

use fleet_core::config::ThroughputConfig;
use fleet_core::scheduler::{
    AdmissionVerdict, BackendRole, BackendTelemetry, PlacementRequest, Priority,
    THERMAL_REJECT_HEADROOM_C, evaluate_backend, select_backend, thermal_headroom_c,
};
use fleet_core::state::{AttemptId, JobRecord, LeaseEpoch, StateError};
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

    fn next_u32(&mut self, bound: u32) -> u32 {
        u32::try_from((self.next_u64() >> 32) % u64::from(bound.max(1))).unwrap_or(0)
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

fn make_backend(
    name: &str,
    role: BackendRole,
    warm: bool,
    rtt_ms: u32,
    temp_crit_c: f64,
    caps: &[&str],
) -> BackendTelemetry {
    BackendTelemetry {
        name: name.to_owned(),
        availability: fleet_core::scheduler::BackendAvailability::Online,
        role,
        budget_cpus: 8,
        used_cpus: 0,
        budget_memory_mb: 16_384,
        used_memory_mb: 0,
        used_jobs: 0,
        max_jobs: Some(4),
        host_reserve_mb: 2_048,
        total_memory_mb: 16_384,
        available_memory_mb: 16_384,
        starting_unresident_mb: 0,
        cpu_pct: 10.0,
        load1: 0.5,
        load5: 0.4,
        load15: 0.3,
        cpu_pressure: 0.0,
        memory_pressure: 0.0,
        io_pressure: 0.0,
        disk_total_mb: 500_000,
        disk_free_mb: 200_000,
        temp_c: Some(50.0),
        temp_crit_c: Some(temp_crit_c),
        temp_warn_c: None,
        temp_crit_override_c: None,
        throttle_count: Some(0),
        ssh_rtt_ms: Some(rtt_ms),
        capabilities: caps.iter().map(|s| (*s).to_owned()).collect(),
        warm_bases: if warm {
            BTreeSet::from(["app-v1".to_owned()])
        } else {
            BTreeSet::new()
        },
    }
}

fn verify_migration_fence(
    store: &mut FleetStore,
    tick: u32,
    selected: Option<&str>,
) -> Result<(), &'static str> {
    let Ok(Some(prev)) = store.get_job("job-1") else {
        return Err("missing_job");
    };
    let Ok(migrated) = store.start_next_attempt(
        "job-1",
        Some(format!("sess-{tick}")),
        selected.map(str::to_owned),
        2_000 + i64::from(tick) * 100,
    ) else {
        return Err("migration_failed");
    };
    let stale_write = store.record_progress(
        "job-1",
        AttemptId(prev.attempt.0),
        LeaseEpoch(prev.lease_epoch.0),
        "stale-worker-write",
        2_050 + i64::from(tick) * 100,
    );
    if !matches!(
        stale_write,
        Err(fleet_store::StoreError::State(
            StateError::StaleAttempt { .. }
        ))
    ) {
        return Err("stale_attempt_not_fenced");
    }
    emit(&serde_json::json!({
        "event": "tick",
        "tick": tick,
        "selected": selected,
        "attempt": migrated.attempt.0,
    }));
    Ok(())
}

fn check_selected_invariants(
    backends: &[BackendTelemetry],
    winner_name: &str,
    req: &PlacementRequest,
    limits: &ThroughputConfig,
    tick: u32,
) -> Result<(), serde_json::Value> {
    let Some(winner) = backends.iter().find(|b| b.name == winner_name) else {
        return Err(serde_json::json!({"event": "invariant", "name": "unknown_backend_selected"}));
    };
    if winner.is_draining() || !winner.is_online() {
        return Err(serde_json::json!({
            "event": "invariant",
            "name": "admitted_to_draining_or_offline_backend",
            "tick": tick,
            "backend": winner_name,
        }));
    }
    if !req
        .required_capabilities
        .iter()
        .all(|cap| winner.capabilities.contains(cap))
    {
        return Err(serde_json::json!({
            "event": "invariant",
            "name": "admitted_missing_capability",
            "tick": tick,
            "backend": winner_name,
        }));
    }
    if thermal_headroom_c(winner).is_some_and(|h| h <= THERMAL_REJECT_HEADROOM_C) {
        return Err(serde_json::json!({
            "event": "invariant",
            "name": "admitted_overheated_backend",
            "tick": tick,
            "backend": winner_name,
        }));
    }
    if winner.cpu_pressure >= limits.cpu_pressure_limit
        || winner.memory_pressure >= limits.memory_pressure_limit
        || winner.io_pressure >= limits.io_pressure_limit
    {
        return Err(serde_json::json!({
            "event": "invariant",
            "name": "admitted_under_host_pressure",
            "tick": tick,
            "backend": winner_name,
        }));
    }
    if req.pinned_backend.is_none()
        && winner.role == BackendRole::Overflow
        && backends.iter().any(|b| {
            b.role == BackendRole::Primary
                && matches!(
                    evaluate_backend(b, req, limits),
                    AdmissionVerdict::Admitted { .. }
                )
        })
    {
        return Err(serde_json::json!({
            "event": "invariant",
            "name": "admitted_overflow_while_primary_eligible",
            "tick": tick,
            "backend": winner_name,
        }));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let seed = args
        .windows(2)
        .find(|w| w[0] == "--seed")
        .and_then(|w| w[1].parse::<u64>().ok())
        .unwrap_or(1);

    let mut rng = Lcg::new(seed);
    let limits = ThroughputConfig {
        thermal_guard: true,
        ..ThroughputConfig::default()
    };
    let Ok(mut store) = FleetStore::open_in_memory() else {
        emit(&serde_json::json!({"event": "invariant", "name": "store_open_failed"}));
        return ExitCode::from(1);
    };

    let mut backends = vec![
        make_backend(
            "lab",
            BackendRole::Overflow,
            true,
            0,
            115.0,
            &["docker", "kvm", "gpu"],
        ),
        make_backend(
            "node-a",
            BackendRole::Primary,
            true,
            20,
            115.0,
            &["docker", "kvm"],
        ),
        make_backend(
            "node-b",
            BackendRole::Primary,
            false,
            45,
            105.0,
            &["docker"],
        ),
    ];
    let job = JobRecord::new("job-1", "Rebalance test", "org/app", "fix/rebalance", 1_000);
    if store.insert_job(&job).is_err() {
        emit(&serde_json::json!({"event": "invariant", "name": "insert_job_failed"}));
        return ExitCode::from(1);
    }

    for tick in 0..40_u32 {
        let target = usize::try_from(rng.next_u32(3)).unwrap_or(0);
        let is_draining = rng.next_u32(4) == 0;
        let is_online = rng.next_u32(5) != 0;
        backends[target].availability =
            fleet_core::scheduler::BackendAvailability::from_flags(true, is_online, is_draining);
        backends[target].cpu_pressure = if rng.next_u32(4) == 0 { 40.0 } else { 2.0 };
        backends[target].memory_pressure = if rng.next_u32(6) == 0 { 3.5 } else { 0.1 };
        let crit = backends[target].temp_crit_c.unwrap_or(105.0);
        backends[target].temp_c = if rng.next_u32(4) == 0 {
            Some(crit - 3.0)
        } else if rng.next_u32(3) == 0 {
            Some(crit - 12.0)
        } else {
            Some(55.0)
        };
        backends[target].cpu_pct = f64::from(rng.next_u32(90));

        let req_caps = match rng.next_u32(4) {
            0 => BTreeSet::from(["docker".to_owned(), "kvm".to_owned()]),
            1 => BTreeSet::from(["gpu".to_owned()]),
            _ => BTreeSet::from(["docker".to_owned()]),
        };

        let req = PlacementRequest {
            cpus: 1 + rng.next_u32(4),
            memory_mb: u64::from(1 + rng.next_u32(4)) * 1024,
            base_key: if rng.next_bool() {
                Some("app-v1".to_owned())
            } else {
                None
            },
            required_capabilities: req_caps,
            priority: Priority::Normal,
            queued_secs: u64::from(tick) * 15,
            pinned_backend: None,
        };

        let decision = select_backend(&backends, &req, &limits);
        if let Some(winner_name) = &decision.selected
            && let Err(inv) = check_selected_invariants(&backends, winner_name, &req, &limits, tick)
        {
            emit(&inv);
            return ExitCode::from(1);
        }

        if tick % 5 == 0
            && let Err(invariant) =
                verify_migration_fence(&mut store, tick, decision.selected.as_deref())
        {
            emit(&serde_json::json!({"event": "invariant", "name": invariant, "tick": tick}));
            return ExitCode::from(1);
        }
    }

    emit(&serde_json::json!({"event": "complete", "seed": seed, "ok": true}));
    ExitCode::SUCCESS
}
