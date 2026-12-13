#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Duration;

use fleet_adapters::clock::{Clock, SimClock};
use fleet_adapters::sandbox::{
    SandboxError, SandboxProvider, SandboxSpec, SandboxState,
    SimSandboxProvider as InMemorySandboxProvider,
};
use fleet_adapters::transport::CommandOutput;
use fleet_core::config::ThroughputConfig;
use fleet_core::scheduler::{BackendTelemetry, SizingVerdict, recommend_sizing};
use fleet_job::{JobEngine, SubmitSandboxRequest};
use fleet_scheduler::SchedulerEngine;
use fleet_store::{FleetStore, SandboxTaskRecord, SandboxTaskState};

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
}

#[derive(Debug, Clone, Copy)]
enum FaultMode {
    Normal,
    CreateError,
    RunError,
    UnmeasuredNonZeroExit,
    V8OomCrash,
}

#[derive(Debug)]
struct SimSandboxProvider {
    inner: InMemorySandboxProvider,
    mode: Mutex<FaultMode>,
}

impl SimSandboxProvider {
    fn new() -> Self {
        Self {
            inner: InMemorySandboxProvider::new(),
            mode: Mutex::new(FaultMode::Normal),
        }
    }

    fn set_mode(&self, next: FaultMode) {
        if let Ok(mut guard) = self.mode.lock() {
            *guard = next;
        }
    }

    fn current_mode(&self) -> FaultMode {
        self.mode.lock().map_or(FaultMode::Normal, |guard| *guard)
    }
}

impl SandboxProvider for SimSandboxProvider {
    fn name(&self) -> &'static str {
        "sim-fault"
    }

    fn create(&self, spec: &SandboxSpec) -> Result<Option<u16>, SandboxError> {
        if matches!(self.current_mode(), FaultMode::CreateError) {
            return Err(SandboxError::Runtime("injected create failure".to_owned()));
        }
        self.inner.create(spec)
    }

    fn state(&self, name: &str) -> Result<SandboxState, SandboxError> {
        self.inner.state(name)
    }

    fn run(
        &self,
        name: &str,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SandboxError> {
        match self.current_mode() {
            FaultMode::Normal => self.inner.run(name, argv, timeout),
            FaultMode::CreateError => Err(SandboxError::NotFound(name.to_owned())),
            FaultMode::RunError => Err(SandboxError::Runtime("injected spawn/timeout failure".to_owned())),
            FaultMode::UnmeasuredNonZeroExit => Ok(CommandOutput {
                code: 2,
                stdout: String::new(),
                stderr: "sh: line 1: cd: missing workdir".to_owned(),
                peak_memory_mb: None,
                peak_cpus: None,
                duration_ms: 12,
            }),
            FaultMode::V8OomCrash => Ok(CommandOutput {
                code: 1,
                stdout: String::new(),
                stderr: "FATAL ERROR: Ineffective mark-compacts near heap limit Allocation failed - JavaScript heap out of memory".to_owned(),
                peak_memory_mb: None,
                peak_cpus: None,
                duration_ms: 35_000,
            }),
        }
    }

    fn stop(&self, name: &str) -> Result<(), SandboxError> {
        self.inner.stop(name)
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        self.inner.remove(name)
    }
}

fn emit(event: &serde_json::Value) {
    if let Ok(line) = serde_json::to_string(event) {
        println!("{line}");
    }
}

fn backend() -> BackendTelemetry {
    BackendTelemetry {
        name: "sim-node".to_owned(),
        availability: fleet_core::scheduler::BackendAvailability::Online,
        role: fleet_core::scheduler::BackendRole::Primary,
        budget_cpus: 8,
        used_cpus: 0,
        budget_memory_mb: 16_384,
        used_memory_mb: 0,
        used_jobs: 0,
        max_jobs: Some(4),
        host_reserve_mb: 0,
        total_memory_mb: 16_384,
        available_memory_mb: 16_384,
        starting_unresident_mb: 0,
        cpu_pct: 5.0,
        load1: 0.4,
        load5: 0.3,
        load15: 0.2,
        cpu_pressure: 0.0,
        memory_pressure: 0.0,
        io_pressure: 0.0,
        disk_total_mb: 500_000,
        disk_free_mb: 100_000,
        temp_c: None,
        temp_crit_c: None,
        temp_warn_c: None,
        temp_crit_override_c: None,
        throttle_count: None,
        ssh_rtt_ms: Some(0),
        capabilities: BTreeSet::new(),
        warm_bases: BTreeSet::new(),
    }
}

fn inject_and_recover_crash(
    engine: &JobEngine<'_>,
    provider: &SimSandboxProvider,
    store: &mut FleetStore,
    clock: &SimClock,
    id: &str,
) -> Result<(), &'static str> {
    provider.set_mode(FaultMode::Normal);
    let orphan_name = format!("job-{id}-a1");
    let _ = provider.create(&SandboxSpec {
        name: orphan_name.clone(),
        source: "ubuntu:24.04".to_owned(),
        cpus: 2,
        memory_mb: 2048,
        from_snapshot: false,
        preview_port: None,
        workdir: None,
    });
    let _ = store.submit_sandbox_task(&SandboxTaskRecord {
        id: id.to_owned(),
        repo: "org/app".to_owned(),
        check_name: "unit".to_owned(),
        command: vec!["echo".to_owned(), "ok".to_owned()],
        cpus: 2,
        memory_mb: 2048,
        state: SandboxTaskState::Starting,
        backend: Some("sim-node".to_owned()),
        sandbox_name: Some(orphan_name.clone()),
        attempt: 1,
        exit_code: None,
        stdout: None,
        stderr: None,
        created_at_ms: clock.now_ms(),
        updated_at_ms: clock.now_ms(),
        trace_id: None,
        rev: None,
        owner_pid: None,
    });
    if engine.recover_interrupted(store).is_err() {
        return Err("recovery_error");
    }
    if provider.state(&orphan_name).ok() != Some(SandboxState::Missing) {
        return Err("leaked_sandbox_after_crash_recovery");
    }
    Ok(())
}

fn verify_provider_error_cleanup(
    engine: &JobEngine<'_>,
    provider: &SimSandboxProvider,
    store: &mut FleetStore,
    backends: &[BackendTelemetry],
    id: &str,
    mode: FaultMode,
) -> Result<(), &'static str> {
    provider.set_mode(mode);
    engine
        .submit(
            store,
            SubmitSandboxRequest {
                id: id.to_owned(),
                repo: "org/app".to_owned(),
                check_name: "err-check".to_owned(),
                command: vec!["sh".to_owned(), "-c".to_owned(), "true".to_owned()],
                cpus: 2,
                memory_mb: 4096,
            },
        )
        .map_err(|_| "submit_error")?;
    let res = engine.run_task(
        store,
        id,
        backends,
        "ubuntu:24.04",
        None,
        Duration::from_secs(10),
    );
    if res.is_ok() {
        return Err("expected_provider_error");
    }
    let Some(saved) = store.get_sandbox_task(id).ok().flatten() else {
        return Err("missing_failed_task");
    };
    if saved.state != SandboxTaskState::Failed {
        return Err("zombie_nonterminal_task_after_provider_error");
    }
    if let Some(sbx) = &saved.sandbox_name
        && provider.state(sbx).ok() != Some(SandboxState::Missing)
    {
        return Err("leaked_sandbox_after_provider_error");
    }
    if !store
        .recent_resource_samples("org/app", "err-check", 20)
        .unwrap_or_default()
        .is_empty()
    {
        return Err("poisoned_sample_on_provider_error");
    }
    Ok(())
}

fn verify_unmeasured_and_oom_sampling(
    engine: &JobEngine<'_>,
    provider: &SimSandboxProvider,
    store: &mut FleetStore,
    backends: &[BackendTelemetry],
    seed: u64,
) -> Result<(), &'static str> {
    // 1. Unmeasured setup/cd failure must NEVER poison resource_samples with task.memory_mb.
    provider.set_mode(FaultMode::UnmeasuredNonZeroExit);
    let bad_id = format!("unmeasured-{seed}");
    engine
        .submit(
            store,
            SubmitSandboxRequest {
                id: bad_id.clone(),
                repo: "org/app".to_owned(),
                check_name: "setup-fail".to_owned(),
                command: vec!["false".to_owned()],
                cpus: 4,
                memory_mb: 8192,
            },
        )
        .map_err(|_| "submit_error")?;
    let _ = engine
        .run_task(
            store,
            &bad_id,
            backends,
            "ubuntu:24.04",
            None,
            Duration::from_secs(10),
        )
        .map_err(|_| "run_error")?;
    let poisoned = store
        .recent_resource_samples("org/app", "setup-fail", 20)
        .unwrap_or_default();
    if !poisoned.is_empty() {
        return Err("unmeasured_failure_poisoned_sizing_samples");
    }

    // 2. V8 OOM crash with peak_memory_mb=None MUST still record oom_killed=true and trigger promotion.
    provider.set_mode(FaultMode::V8OomCrash);
    for idx in 0..5_u32 {
        let oom_id = format!("oom-{seed}-{idx}");
        engine
            .submit(
                store,
                SubmitSandboxRequest {
                    id: oom_id.clone(),
                    repo: "org/app".to_owned(),
                    check_name: "v8-oom".to_owned(),
                    command: vec!["node".to_owned()],
                    cpus: 2,
                    memory_mb: 3072,
                },
            )
            .map_err(|_| "submit_error")?;
        let _ = engine
            .run_task(
                store,
                &oom_id,
                backends,
                "ubuntu:24.04",
                None,
                Duration::from_secs(10),
            )
            .map_err(|_| "run_error")?;
    }
    let oom_samples = store
        .recent_resource_samples("org/app", "v8-oom", 20)
        .unwrap_or_default();
    let verdict = recommend_sizing(2, 3072, &oom_samples);
    if !matches!(verdict, SizingVerdict::Undersized { oom_events, .. } if oom_events >= 5) {
        return Err("v8_oom_failed_to_trigger_undersized_promotion");
    }
    Ok(())
}

fn submit_and_run_cached(
    engine: &JobEngine<'_>,
    store: &mut FleetStore,
    backends: &[BackendTelemetry],
    id: &str,
    cache_key: Option<&str>,
    base_key: Option<&str>,
) -> Result<Option<SandboxTaskRecord>, &'static str> {
    engine
        .submit(
            store,
            SubmitSandboxRequest {
                id: id.to_owned(),
                repo: "org/app".to_owned(),
                check_name: "cached-lint".to_owned(),
                command: vec!["echo".to_owned(), "clean".to_owned()],
                cpus: 2,
                memory_mb: 2048,
            },
        )
        .map_err(|_| "submit_error")?;
    engine
        .run_task_cached(
            store,
            id,
            backends,
            "ubuntu:24.04",
            None,
            cache_key,
            base_key,
            Duration::from_secs(10),
        )
        .map_err(|_| "run_error")
}

fn verify_check_cache_and_warm_base(
    engine: &JobEngine<'_>,
    provider: &SimSandboxProvider,
    store: &mut FleetStore,
    backends: &[BackendTelemetry],
    seed: u64,
) -> Result<(), &'static str> {
    // 1. Failing check MUST NEVER be cached.
    provider.set_mode(FaultMode::UnmeasuredNonZeroExit);
    let _ = submit_and_run_cached(
        engine,
        store,
        backends,
        &format!("cache-fail-{seed}"),
        Some("sha-bad"),
        Some("rust-hot"),
    )?;
    if store
        .get_check_cache("org/app", "cached-lint", "sha-bad")
        .ok()
        .flatten()
        .is_some()
    {
        return Err("failed_check_was_cached");
    }

    // 2. Passing check populates cache + warm base; exact key hits cache without running provider.
    provider.set_mode(FaultMode::Normal);
    let _ = submit_and_run_cached(
        engine,
        store,
        backends,
        &format!("cache-pass-{seed}"),
        Some("sha-good"),
        Some("rust-hot"),
    )?;
    let warm = store.warm_bases_by_backend().unwrap_or_default();
    if !warm
        .get("sim-node")
        .is_some_and(|bases| bases.contains("rust-hot"))
    {
        return Err("warm_base_not_persisted");
    }

    // Even if provider would fail now, exact cache key must hit cache cleanly.
    provider.set_mode(FaultMode::RunError);
    let Some(hit_done) = submit_and_run_cached(
        engine,
        store,
        backends,
        &format!("cache-hit-{seed}"),
        Some("sha-good"),
        None,
    )?
    else {
        return Err("expected_check_cache_hit");
    };
    if !hit_done
        .backend
        .as_deref()
        .is_some_and(|b| b.starts_with("cache:"))
    {
        return Err("cache_hit_did_not_short_circuit");
    }
    Ok(())
}

fn verify_stop_loss_guard(
    engine: &JobEngine<'_>,
    provider: &SimSandboxProvider,
    store: &mut FleetStore,
    backends: &[BackendTelemetry],
    clock: &SimClock,
    seed: u64,
) -> Result<(), &'static str> {
    provider.set_mode(FaultMode::UnmeasuredNonZeroExit);
    let rev = format!("rev-{seed}");
    let id1 = format!("sl-fail-1-{seed}");
    let id2 = format!("sl-fail-2-{seed}");
    let id3 = format!("sl-fail-3-{seed}");

    for id in [&id1, &id2] {
        engine
            .submit_checked(
                store,
                SubmitSandboxRequest {
                    id: id.clone(),
                    repo: "org/stop-loss".to_owned(),
                    check_name: "unit".to_owned(),
                    command: vec!["false".to_owned()],
                    cpus: 1,
                    memory_mb: 512,
                },
                Some(format!("tr-{seed}")),
                Some(rev.clone()),
                1,
                false,
            )
            .map_err(|_| "stop_loss_blocked_early")?;
        let _ = engine
            .run_task(
                store,
                id,
                backends,
                "ubuntu:24.04",
                None,
                Duration::from_secs(10),
            )
            .map_err(|_| "stop_loss_run_error")?;
        clock.advance_ms(50);
    }

    // 3rd identical failure MUST be refused with StopLossTriggered naming both prior tasks.
    match engine.submit_checked(
        store,
        SubmitSandboxRequest {
            id: id3.clone(),
            repo: "org/stop-loss".to_owned(),
            check_name: "unit".to_owned(),
            command: vec!["false".to_owned()],
            cpus: 1,
            memory_mb: 512,
        },
        Some(format!("tr-{seed}")),
        Some(rev.clone()),
        1,
        false,
    ) {
        Err(fleet_job::JobEngineError::StopLossTriggered(diag)) => {
            if diag.prior_task_ids.len() < 2
                || !diag.prior_task_ids.contains(&id1)
                || !diag.prior_task_ids.contains(&id2)
            {
                return Err("stop_loss_missing_prior_ids");
            }
        }
        _ => return Err("stop_loss_failed_to_block_third_retry"),
    }

    // Passing force=true must allow override and reset streak upon success.
    provider.set_mode(FaultMode::Normal);
    engine
        .submit_checked(
            store,
            SubmitSandboxRequest {
                id: id3.clone(),
                repo: "org/stop-loss".to_owned(),
                check_name: "unit".to_owned(),
                command: vec!["echo".to_owned(), "ok".to_owned()],
                cpus: 1,
                memory_mb: 512,
            },
            Some(format!("tr-{seed}")),
            Some(rev.clone()),
            1,
            true,
        )
        .map_err(|_| "stop_loss_force_override_failed")?;
    let _ = engine
        .run_task(
            store,
            &id3,
            backends,
            "ubuntu:24.04",
            None,
            Duration::from_secs(10),
        )
        .map_err(|_| "stop_loss_force_run_error")?;

    // Streak must be reset now.
    fleet_job::check_stop_loss(store, "org/stop-loss", "unit", Some(&rev), 1, false)
        .map_err(|_| "stop_loss_did_not_reset_after_pass")?;
    Ok(())
}

fn verify_signal_reclaim(
    store: &mut FleetStore,
    clock: &SimClock,
    seed: u64,
) -> Result<(), &'static str> {
    let event_id = format!("land:sim:{seed}:landed");
    let t0 = clock.now_ms();
    let owner_a = 90_000_u32.saturating_add(u32::try_from(seed % 1000).unwrap_or(0));

    let c1 = store
        .claim_signal_delivery_with_owner(
            "t-sim",
            &event_id,
            t0,
            Some(owner_a),
            600_000,
            86_400_000,
            |_| true,
        )
        .map_err(|_| "signal_claim_error")?;
    if c1 != fleet_store::SignalClaimOutcome::Claimed {
        return Err("initial_signal_claim_failed");
    }

    let c2 = store
        .claim_signal_delivery_with_owner(
            "t-sim",
            &event_id,
            t0 + 1_000,
            Some(owner_a + 1),
            600_000,
            86_400_000,
            |pid| pid == owner_a,
        )
        .map_err(|_| "signal_claim_error")?;
    if !matches!(
        c2,
        fleet_store::SignalClaimOutcome::DuplicateSuppressed {
            existing_state: fleet_store::SignalDeliveryState::InFlight,
            ..
        }
    ) {
        return Err("live_owner_signal_not_suppressed");
    }

    let c3 = store
        .claim_signal_delivery_with_owner(
            "t-sim",
            &event_id,
            t0 + 2_000,
            Some(owner_a + 2),
            600_000,
            86_400_000,
            |_| false,
        )
        .map_err(|_| "signal_claim_error")?;
    if c3 != fleet_store::SignalClaimOutcome::Claimed {
        return Err("dead_owner_signal_not_reclaimed");
    }
    Ok(())
}

fn verify_sandbox_heartbeat(
    store: &mut FleetStore,
    clock: &SimClock,
    seed: u64,
) -> Result<(), &'static str> {
    let t0 = clock.now_ms();
    let owner_a = 90_000_u32.saturating_add(u32::try_from(seed % 1000).unwrap_or(0));
    let hb_id = format!("hb-{seed}");
    let rec = SandboxTaskRecord {
        id: hb_id.clone(),
        repo: "org/app".to_owned(),
        rev: Some("abc123".to_owned()),
        check_name: "hb".to_owned(),
        command: vec!["true".to_owned()],
        cpus: 2,
        memory_mb: 1024,
        state: SandboxTaskState::Running,
        backend: Some("sim-node".to_owned()),
        sandbox_name: Some(format!("job-{hb_id}-a1")),
        attempt: 1,
        exit_code: None,
        stdout: None,
        stderr: None,
        trace_id: None,
        owner_pid: Some(owner_a),
        created_at_ms: t0,
        updated_at_ms: t0,
    };
    store
        .submit_sandbox_task(&rec)
        .map_err(|_| "hb_submit_error")?;
    if !store
        .heartbeat_sandbox_task(&hb_id, t0 + 30_000)
        .map_err(|_| "hb_error")?
    {
        return Err("active_sandbox_heartbeat_missed");
    }
    let mut done = store
        .get_sandbox_task(&hb_id)
        .map_err(|_| "hb_get_error")?
        .ok_or("hb_missing")?;
    if done.updated_at_ms != t0 + 30_000 {
        return Err("active_sandbox_heartbeat_timestamp_mismatch");
    }
    done.state = SandboxTaskState::Succeeded;
    done.updated_at_ms = t0 + 40_000;
    store
        .update_sandbox_task(&done)
        .map_err(|_| "hb_update_error")?;
    if store
        .heartbeat_sandbox_task(&hb_id, t0 + 70_000)
        .map_err(|_| "hb_terminal_error")?
    {
        return Err("heartbeat_mutated_terminal_task");
    }
    let after = store
        .get_sandbox_task(&hb_id)
        .map_err(|_| "hb_get_after_error")?
        .ok_or("hb_missing_after")?;
    if after.updated_at_ms != t0 + 40_000 {
        return Err("heartbeat_overwrote_terminal_timestamp");
    }
    Ok(())
}

fn verify_signal_reclaim_and_sandbox_heartbeat(
    store: &mut FleetStore,
    clock: &SimClock,
    seed: u64,
) -> Result<(), &'static str> {
    verify_signal_reclaim(store, clock, seed)?;
    verify_sandbox_heartbeat(store, clock, seed)
}

#[allow(clippy::too_many_lines)]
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
    let provider = SimSandboxProvider::new();
    let scheduler = SchedulerEngine::new(ThroughputConfig::default());
    let clock = SimClock::new(10_000);
    let engine = JobEngine::new(&provider, &scheduler, &clock);
    let backends = [backend()];

    // Inject provider create/run errors every seed to prove zero zombie tasks and zero leaked sandboxes.
    for (label, mode) in [
        ("create-err", FaultMode::CreateError),
        ("run-err", FaultMode::RunError),
    ] {
        let id = format!("{label}-{seed}");
        if let Err(inv) =
            verify_provider_error_cleanup(&engine, &provider, &mut store, &backends, &id, mode)
        {
            emit(&serde_json::json!({"event": "invariant", "name": inv, "id": id}));
            return ExitCode::from(1);
        }
    }

    // Verify unmeasured setup errors never poison sizing while V8 OOMs trigger promotion.
    if let Err(inv) =
        verify_unmeasured_and_oom_sampling(&engine, &provider, &mut store, &backends, seed)
    {
        emit(&serde_json::json!({"event": "invariant", "name": inv}));
        return ExitCode::from(1);
    }

    // Verify check-cache soundness (never cache failures, hit on exact digest) + warm-base persistence.
    if let Err(inv) =
        verify_check_cache_and_warm_base(&engine, &provider, &mut store, &backends, seed)
    {
        emit(&serde_json::json!({"event": "invariant", "name": inv}));
        return ExitCode::from(1);
    }

    // Verify 2-round failure stop-loss blocks blind 3rd retry and allows --force override.
    if let Err(inv) =
        verify_stop_loss_guard(&engine, &provider, &mut store, &backends, &clock, seed)
    {
        emit(&serde_json::json!({"event": "invariant", "name": inv}));
        return ExitCode::from(1);
    }

    // Verify dead-owner signal claim reclaim + active-only sandbox heartbeat invariants.
    if let Err(inv) = verify_signal_reclaim_and_sandbox_heartbeat(&mut store, &clock, seed) {
        emit(&serde_json::json!({"event": "invariant", "name": inv}));
        return ExitCode::from(1);
    }

    provider.set_mode(FaultMode::Normal);
    for idx in 0..8_u32 {
        let id = format!("task-{idx}");
        if rng.next_u32(2) == 0 {
            if let Err(inv) = inject_and_recover_crash(&engine, &provider, &mut store, &clock, &id)
            {
                emit(&serde_json::json!({"event": "invariant", "name": inv, "id": id}));
                return ExitCode::from(1);
            }
        } else if engine
            .submit(
                &mut store,
                SubmitSandboxRequest {
                    id: id.clone(),
                    repo: "org/app".to_owned(),
                    check_name: "unit".to_owned(),
                    command: vec!["echo".to_owned(), "ok".to_owned()],
                    cpus: 2,
                    memory_mb: 2048,
                },
            )
            .is_err()
        {
            emit(&serde_json::json!({"event": "invariant", "name": "submit_error"}));
            return ExitCode::from(1);
        }

        clock.advance_ms(1_000);
        let Ok(Some(done)) = engine.run_next_queued(
            &mut store,
            &backends,
            "ubuntu:24.04",
            Duration::from_secs(10),
        ) else {
            emit(
                &serde_json::json!({"event": "invariant", "name": "queued_task_not_executed", "id": id}),
            );
            return ExitCode::from(1);
        };
        if done.state != SandboxTaskState::Succeeded {
            emit(
                &serde_json::json!({"event": "invariant", "name": "task_failed_unexpectedly", "id": id}),
            );
            return ExitCode::from(1);
        }
        if let Some(sbx) = &done.sandbox_name
            && provider.state(sbx).ok() != Some(SandboxState::Missing)
        {
            emit(
                &serde_json::json!({"event": "invariant", "name": "leaked_sandbox_after_completion", "sandbox": sbx}),
            );
            return ExitCode::from(1);
        }
        emit(&serde_json::json!({"event": "completed", "id": id, "attempt": done.attempt}));
    }

    emit(&serde_json::json!({"event": "complete", "seed": seed, "ok": true}));
    ExitCode::SUCCESS
}
