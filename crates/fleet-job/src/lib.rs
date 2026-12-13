pub mod cache;
pub mod preview;
pub mod source;

use std::collections::BTreeSet;
use std::time::Duration;

use fleet_adapters::clock::Clock;
use fleet_adapters::sandbox::{SandboxError, SandboxProvider, SandboxSpec, SandboxState};
use fleet_core::scheduler::{BackendTelemetry, PlacementRequest, Priority, ResourceSample};
use fleet_scheduler::SchedulerEngine;
use fleet_store::{CheckCacheEntry, FleetStore, SandboxTaskRecord, SandboxTaskState, StoreError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopLossCode {
    StopLossTriggered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopLossDiagnostic {
    pub code: StopLossCode,
    pub repo: String,
    pub check_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    pub consecutive_failures: usize,
    pub prior_task_ids: Vec<String>,
    pub attempt: u32,
    pub hint: String,
}

#[derive(Debug, Error)]
pub enum JobEngineError {
    #[error("sandbox error: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("stop_loss_triggered: {} consecutive failures for {}/{} (rev={}, attempt={}, prior_tasks=[{}]). {}", .0.consecutive_failures, .0.repo, .0.check_name, .0.rev.as_deref().unwrap_or("-"), .0.attempt, .0.prior_task_ids.join(", "), .0.hint)]
    StopLossTriggered(Box<StopLossDiagnostic>),
}

/// 2-round failure stop-loss guard.
///
/// Blocks a blind 3rd retry when `>= 2` consecutive identical `(repo, check_name, rev)`
/// runs have already failed, or when `upcoming_attempt > 2`, unless `force` is true.
pub fn check_stop_loss(
    store: &FleetStore,
    repo: &str,
    check_name: &str,
    rev: Option<&str>,
    upcoming_attempt: u32,
    force: bool,
) -> Result<(), JobEngineError> {
    if force {
        return Ok(());
    }
    let prior_task_ids = store.consecutive_failed_sandbox_tasks(repo, check_name, rev)?;
    if prior_task_ids.len() >= 2 || upcoming_attempt > 2 {
        return Err(JobEngineError::StopLossTriggered(Box::new(
            StopLossDiagnostic {
                code: StopLossCode::StopLossTriggered,
                repo: repo.to_owned(),
                check_name: check_name.to_owned(),
                rev: rev.map(ToOwned::to_owned),
                consecutive_failures: prior_task_ids.len(),
                prior_task_ids,
                attempt: upcoming_attempt,
                hint: "Re-run with --force after diagnosing the root cause.".to_owned(),
            },
        )));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SubmitSandboxRequest {
    pub id: String,
    pub repo: String,
    pub check_name: String,
    pub command: Vec<String>,
    pub cpus: u32,
    pub memory_mb: u64,
}

#[derive(Debug)]
pub struct JobEngine<'a> {
    provider: &'a dyn SandboxProvider,
    scheduler: &'a SchedulerEngine,
    clock: &'a dyn Clock,
}

impl<'a> JobEngine<'a> {
    pub const fn new(
        provider: &'a dyn SandboxProvider,
        scheduler: &'a SchedulerEngine,
        clock: &'a dyn Clock,
    ) -> Self {
        Self {
            provider,
            scheduler,
            clock,
        }
    }

    pub fn submit(
        &self,
        store: &mut FleetStore,
        req: SubmitSandboxRequest,
    ) -> Result<SandboxTaskRecord, JobEngineError> {
        let now_ms = self.clock.now_ms();
        let record = SandboxTaskRecord {
            id: req.id,
            repo: req.repo,
            check_name: req.check_name,
            command: req.command,
            cpus: req.cpus,
            memory_mb: req.memory_mb,
            state: SandboxTaskState::Queued,
            backend: None,
            sandbox_name: None,
            attempt: 0,
            exit_code: None,
            stdout: None,
            stderr: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            trace_id: fleet_core::state::resolve_trace_id(),
            rev: None,
            owner_pid: Some(std::process::id()),
        };
        store.submit_sandbox_task(&record)?;
        Ok(record)
    }

    /// Submits a sandbox task with 2-round failure stop-loss enforcement and explicit
    /// `trace_id` / `rev` metadata. Pass `force = true` to override the stop-loss guard.
    pub fn submit_checked(
        &self,
        store: &mut FleetStore,
        req: SubmitSandboxRequest,
        trace_id: Option<String>,
        rev: Option<String>,
        upcoming_attempt: u32,
        force: bool,
    ) -> Result<SandboxTaskRecord, JobEngineError> {
        check_stop_loss(
            store,
            &req.repo,
            &req.check_name,
            rev.as_deref(),
            upcoming_attempt,
            force,
        )?;
        let now_ms = self.clock.now_ms();
        let record = SandboxTaskRecord {
            id: req.id,
            repo: req.repo,
            check_name: req.check_name,
            command: req.command,
            cpus: req.cpus,
            memory_mb: req.memory_mb,
            state: SandboxTaskState::Queued,
            backend: None,
            sandbox_name: None,
            attempt: 0,
            exit_code: None,
            stdout: None,
            stderr: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            trace_id,
            rev,
            owner_pid: Some(std::process::id()),
        };
        store.submit_sandbox_task(&record)?;
        Ok(record)
    }

    /// Recovers any tasks left in `Starting`, `Running`, or `Stopping` across a daemon crash.
    /// Guarantees zero leaked sandboxes and idempotent convergence on restart.
    pub fn recover_interrupted(
        &self,
        store: &mut FleetStore,
    ) -> Result<Vec<String>, JobEngineError> {
        let tasks = store.list_active_sandbox_tasks()?;
        let mut recovered = Vec::new();
        for mut task in tasks {
            if !matches!(
                task.state,
                SandboxTaskState::Starting | SandboxTaskState::Running | SandboxTaskState::Stopping
            ) {
                continue;
            }
            if let Some(sbx) = &task.sandbox_name {
                let sbx_state = self.provider.state(sbx)?;
                if sbx_state == SandboxState::Running {
                    self.provider.stop(sbx)?;
                }
                if sbx_state != SandboxState::Missing {
                    self.provider.remove(sbx)?;
                }
            }
            // Requeue interrupted pre-completion attempts cleanly; Stopping completes teardown.
            task.state = if task.state == SandboxTaskState::Stopping {
                SandboxTaskState::Cancelled
            } else {
                SandboxTaskState::Queued
            };
            task.backend = None;
            task.sandbox_name = None;
            task.updated_at_ms = self.clock.now_ms();
            store.update_sandbox_task(&task)?;
            recovered.push(task.id);
        }
        Ok(recovered)
    }

    /// Executes one queued task through the full durable intent-before-action lifecycle:
    /// `Queued` -> persist `Starting` + deterministic sandbox name -> `provider.create` ->
    /// `Running` -> `provider.run` -> `Stopping` -> `provider.stop` + `remove` ->
    /// `Succeeded`/`Failed` + record telemetry sample for right-sizing.
    pub fn run_next_queued(
        &self,
        store: &mut FleetStore,
        backends: &[BackendTelemetry],
        image: &str,
        timeout: Duration,
    ) -> Result<Option<SandboxTaskRecord>, JobEngineError> {
        let queued: Vec<SandboxTaskRecord> = store
            .list_active_sandbox_tasks()?
            .into_iter()
            .filter(|t| t.state == SandboxTaskState::Queued)
            .collect();

        for task in queued {
            if let Some(done) = self.execute_task(
                store,
                task,
                backends,
                image,
                None,
                None,
                None,
                &BTreeSet::new(),
                None,
                timeout,
            )? {
                return Ok(Some(done));
            }
        }

        Ok(None)
    }

    /// Executes a specific queued task by ID (safe under concurrent CLI invocations).
    /// When `cache_key` is provided, a previously cached passing receipt short-circuits execution
    /// in milliseconds, and a newly passing run populates the cache (failures are never cached).
    pub fn run_task(
        &self,
        store: &mut FleetStore,
        task_id: &str,
        backends: &[BackendTelemetry],
        image: &str,
        workdir: Option<String>,
        timeout: Duration,
    ) -> Result<Option<SandboxTaskRecord>, JobEngineError> {
        self.run_task_cached(
            store, task_id, backends, image, workdir, None, None, timeout,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_task_cached(
        &self,
        store: &mut FleetStore,
        task_id: &str,
        backends: &[BackendTelemetry],
        image: &str,
        workdir: Option<String>,
        cache_key: Option<&str>,
        base_key: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<SandboxTaskRecord>, JobEngineError> {
        self.run_task_with_placement(
            store,
            task_id,
            backends,
            image,
            workdir,
            cache_key,
            base_key,
            &BTreeSet::new(),
            None,
            timeout,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_task_with_placement(
        &self,
        store: &mut FleetStore,
        task_id: &str,
        backends: &[BackendTelemetry],
        image: &str,
        workdir: Option<String>,
        cache_key: Option<&str>,
        base_key: Option<&str>,
        required_capabilities: &BTreeSet<String>,
        pinned_backend: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<SandboxTaskRecord>, JobEngineError> {
        let Some(mut task) = store.get_sandbox_task(task_id)? else {
            return Ok(None);
        };
        if task.state != SandboxTaskState::Queued {
            return Ok(None);
        }
        if let Some(digest) = cache_key
            && let Some(hit) = store.get_check_cache(&task.repo, &task.check_name, digest)?
        {
            task.state = SandboxTaskState::Succeeded;
            task.backend = Some(format!("cache:{}", hit.backend));
            task.exit_code = Some(0);
            task.stdout = Some(hit.stdout);
            task.stderr = Some(String::new());
            task.updated_at_ms = self.clock.now_ms();
            store.update_sandbox_task(&task)?;
            return Ok(Some(task));
        }
        self.execute_task(
            store,
            task,
            backends,
            image,
            workdir,
            cache_key,
            base_key,
            required_capabilities,
            pinned_backend,
            timeout,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_task(
        &self,
        store: &mut FleetStore,
        mut task: SandboxTaskRecord,
        backends: &[BackendTelemetry],
        image: &str,
        workdir: Option<String>,
        cache_key: Option<&str>,
        base_key: Option<&str>,
        required_capabilities: &BTreeSet<String>,
        pinned_backend: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<SandboxTaskRecord>, JobEngineError> {
        let now_ms = self.clock.now_ms();
        let waited_secs =
            u64::try_from(now_ms.saturating_sub(task.created_at_ms).max(0) / 1000).unwrap_or(0);
        let req = PlacementRequest {
            cpus: task.cpus,
            memory_mb: task.memory_mb,
            base_key: base_key.map(ToOwned::to_owned),
            required_capabilities: required_capabilities.clone(),
            priority: Priority::Normal,
            queued_secs: waited_secs,
            pinned_backend: pinned_backend.map(ToOwned::to_owned),
        };
        let decision = self.scheduler.place(backends, &req);
        let Some(backend_name) = decision.selected else {
            return Ok(None);
        };

        // Durable intent-before-action: persist deterministic sandbox name BEFORE create().
        task.attempt = task.attempt.saturating_add(1);
        let sbx_name = format!("job-{}-a{}", task.id, task.attempt);
        task.state = SandboxTaskState::Starting;
        task.backend = Some(backend_name);
        task.sandbox_name = Some(sbx_name.clone());
        task.updated_at_ms = self.clock.now_ms();
        store.update_sandbox_task(&task)?;

        self.run_reserved_task(store, task, image, workdir, cache_key, base_key, timeout)
            .map(Some)
    }

    /// Executes a task that was already atomically reserved in `Starting` state via
    /// `FleetStore::reserve_sandbox_task`.
    #[allow(clippy::too_many_arguments)]
    pub fn run_reserved_task(
        &self,
        store: &mut FleetStore,
        mut task: SandboxTaskRecord,
        image: &str,
        workdir: Option<String>,
        cache_key: Option<&str>,
        base_key: Option<&str>,
        timeout: Duration,
    ) -> Result<SandboxTaskRecord, JobEngineError> {
        let sbx_name = task
            .sandbox_name
            .clone()
            .unwrap_or_else(|| format!("job-{}-a{}", task.id, task.attempt.max(1)));
        let spec = SandboxSpec {
            name: sbx_name.clone(),
            source: image.to_owned(),
            cpus: task.cpus,
            memory_mb: task.memory_mb,
            from_snapshot: false,
            preview_port: None,
            workdir,
        };
        if let Err(err) = self.provider.create(&spec) {
            task.state = SandboxTaskState::Failed;
            task.stderr = Some(err.to_string());
            task.updated_at_ms = self.clock.now_ms();
            let _ = store.update_sandbox_task(&task);
            return Err(err.into());
        }

        task.state = SandboxTaskState::Running;
        task.updated_at_ms = self.clock.now_ms();
        store.update_sandbox_task(&task)?;

        let started_ms = self.clock.now_ms();
        let argv_refs: Vec<&str> = task.command.iter().map(String::as_str).collect();
        let output = match self.provider.run(&sbx_name, &argv_refs, timeout) {
            Ok(out) => out,
            Err(err) => {
                task.state = SandboxTaskState::Stopping;
                task.updated_at_ms = self.clock.now_ms();
                let _ = store.update_sandbox_task(&task);
                if self.provider.state(&sbx_name).ok() == Some(SandboxState::Running) {
                    let _ = self.provider.stop(&sbx_name);
                }
                let _ = self.provider.remove(&sbx_name);
                task.state = SandboxTaskState::Failed;
                task.stderr = Some(err.to_string());
                task.updated_at_ms = self.clock.now_ms();
                let _ = store.update_sandbox_task(&task);
                return Err(err.into());
            }
        };
        let elapsed_secs =
            u64::try_from(self.clock.now_ms().saturating_sub(started_ms).max(0) / 1000)
                .unwrap_or(0)
                .max(output.duration_ms.div_ceil(1000));

        task.state = SandboxTaskState::Stopping;
        task.updated_at_ms = self.clock.now_ms();
        store.update_sandbox_task(&task)?;

        if self.provider.state(&sbx_name)? == SandboxState::Running {
            self.provider.stop(&sbx_name)?;
        }
        self.provider.remove(&sbx_name)?;

        let oom_killed = detect_oom(output.code, &output.stderr);

        task.exit_code = Some(output.code);
        task.stdout = Some(output.stdout.clone());
        task.stderr = Some(output.stderr);
        task.state = if output.code == 0 {
            SandboxTaskState::Succeeded
        } else {
            SandboxTaskState::Failed
        };
        task.updated_at_ms = self.clock.now_ms();
        store.update_sandbox_task(&task)?;

        self.record_post_run_cache_and_base(
            store,
            &task,
            output.code,
            output.stdout,
            output.duration_ms,
            cache_key,
            base_key,
        );

        // Only record a resource sample when peak memory was actually measured (or OOM occurred),
        // so unmeasured setup failures never poison right-sizing with fake 100%-RAM samples.
        if let Some(measured_mem) = output
            .peak_memory_mb
            .or_else(|| oom_killed.then_some(task.memory_mb))
        {
            let measured_cpus = output.peak_cpus.unwrap_or_else(|| f64::from(task.cpus));
            let _ = store.record_resource_sample(
                &task.repo,
                &task.check_name,
                &ResourceSample {
                    peak_memory_mb: measured_mem,
                    peak_cpus: measured_cpus,
                    duration_secs: elapsed_secs,
                    oom_killed,
                },
                self.clock.now_ms(),
            );
        }
        Ok(task)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_post_run_cache_and_base(
        &self,
        store: &FleetStore,
        task: &SandboxTaskRecord,
        exit_code: i32,
        stdout: String,
        duration_ms: u64,
        cache_key: Option<&str>,
        base_key: Option<&str>,
    ) {
        if let Some(digest) = cache_key {
            let _ = store.put_check_cache(
                &CheckCacheEntry {
                    repo: task.repo.clone(),
                    check_name: task.check_name.clone(),
                    input_digest: digest.to_owned(),
                    stdout,
                    duration_ms,
                    backend: task.backend.clone().unwrap_or_else(|| "local".to_owned()),
                    cached_at_ms: self.clock.now_ms(),
                    hits: 0,
                },
                exit_code,
            );
        }
        if exit_code == 0
            && let (Some(base), Some(backend)) = (base_key, task.backend.as_deref())
        {
            let _ = store.record_warm_base(backend, base, self.clock.now_ms());
        }
    }
}

fn detect_oom(exit_code: i32, stderr: &str) -> bool {
    if exit_code == 137 {
        return true;
    }
    let lower = stderr.to_ascii_lowercase();
    lower.contains("heap out of memory")
        || lower.contains("allocation failed")
        || lower.contains("memoryerror")
        || lower.contains("out of memory")
}

#[cfg(test)]
mod tests {
    use fleet_adapters::clock::SimClock;
    use fleet_adapters::sandbox::LocalDirSandboxProvider;
    use fleet_core::config::ThroughputConfig;

    use super::*;

    fn healthy_backend() -> BackendTelemetry {
        BackendTelemetry {
            name: "local".to_owned(),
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

    #[test]
    fn real_local_sandbox_journey_runs_and_recovers_crashed_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("fleet.db");
        let mut store = FleetStore::open(&db)?;
        let provider = LocalDirSandboxProvider::new(dir.path().join("sandboxes"));
        let scheduler = SchedulerEngine::new(ThroughputConfig::default());
        let clock = SimClock::new(10_000);
        let engine = JobEngine::new(&provider, &scheduler, &clock);

        // Simulate a crashed daemon that left a sandbox running in `Starting` state.
        let orphan_spec = SandboxSpec {
            name: "job-crash-1-a1".to_owned(),
            source: "local".to_owned(),
            cpus: 2,
            memory_mb: 2048,
            from_snapshot: false,
            preview_port: None,
            workdir: None,
        };
        let _ = provider.create(&orphan_spec)?;
        store.submit_sandbox_task(&SandboxTaskRecord {
            id: "crash-1".to_owned(),
            repo: "org/app".to_owned(),
            check_name: "unit".to_owned(),
            command: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "echo recovered-ok".to_owned(),
            ],
            cpus: 2,
            memory_mb: 2048,
            state: SandboxTaskState::Starting,
            backend: Some("local".to_owned()),
            sandbox_name: Some("job-crash-1-a1".to_owned()),
            attempt: 1,
            exit_code: None,
            stdout: None,
            stderr: None,
            created_at_ms: 9_000,
            updated_at_ms: 9_500,
            trace_id: None,
            rev: None,
            owner_pid: None,
        })?;

        // Recovery cleans up the leaked sandbox and requeues the task cleanly.
        let recovered = engine.recover_interrupted(&mut store)?;
        assert_eq!(recovered, vec!["crash-1".to_owned()]);
        assert_eq!(provider.state("job-crash-1-a1")?, SandboxState::Missing);

        // Next tick runs attempt 2 to completion and tears down its sandbox.
        let done = engine
            .run_next_queued(
                &mut store,
                &[healthy_backend()],
                "local",
                Duration::from_secs(10),
            )?
            .ok_or("expected task to run")?;
        assert_eq!(done.state, SandboxTaskState::Succeeded);
        assert_eq!(done.attempt, 2);
        assert!(
            done.stdout
                .as_deref()
                .unwrap_or_default()
                .contains("recovered-ok")
        );
        assert_eq!(provider.state("job-crash-1-a2")?, SandboxState::Missing);
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn stop_loss_blocks_third_identical_failure_and_allows_force_override()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut store = FleetStore::open(&dir.path().join("fleet.db"))?;
        let provider = LocalDirSandboxProvider::new(dir.path().join("sandboxes"));
        let scheduler = SchedulerEngine::new(ThroughputConfig::default());
        let clock = SimClock::new(20_000);
        let engine = JobEngine::new(&provider, &scheduler, &clock);
        let backends = [healthy_backend()];

        for idx in 1..=2_u32 {
            let id = format!("fail-{idx}");
            engine.submit_checked(
                &mut store,
                SubmitSandboxRequest {
                    id: id.clone(),
                    repo: "org/app".to_owned(),
                    check_name: "unit".to_owned(),
                    command: vec!["sh".to_owned(), "-c".to_owned(), "exit 1".to_owned()],
                    cpus: 1,
                    memory_mb: 512,
                },
                Some("tr-stop-loss".to_owned()),
                Some("abc1234".to_owned()),
                1,
                false,
            )?;
            let done = engine
                .run_task(
                    &mut store,
                    &id,
                    &backends,
                    "local",
                    None,
                    Duration::from_secs(10),
                )?
                .ok_or("expected task to execute")?;
            assert_eq!(done.state, SandboxTaskState::Failed);
            assert_eq!(done.trace_id.as_deref(), Some("tr-stop-loss"));
            clock.advance_ms(100);
        }

        // 3rd identical retry without --force MUST be blocked with structured stop_loss_triggered.
        let blocked = engine.submit_checked(
            &mut store,
            SubmitSandboxRequest {
                id: "fail-3".to_owned(),
                repo: "org/app".to_owned(),
                check_name: "unit".to_owned(),
                command: vec!["sh".to_owned(), "-c".to_owned(), "exit 1".to_owned()],
                cpus: 1,
                memory_mb: 512,
            },
            Some("tr-stop-loss".to_owned()),
            Some("abc1234".to_owned()),
            1,
            false,
        );
        match blocked {
            Err(JobEngineError::StopLossTriggered(diag)) => {
                assert_eq!(diag.code, StopLossCode::StopLossTriggered);
                assert_eq!(diag.consecutive_failures, 2);
                assert_eq!(diag.prior_task_ids, vec!["fail-2", "fail-1"]);
            }
            other => return Err(format!("expected StopLossTriggered, got {other:?}").into()),
        }

        // Different revision is NOT blocked.
        engine.submit_checked(
            &mut store,
            SubmitSandboxRequest {
                id: "other-rev".to_owned(),
                repo: "org/app".to_owned(),
                check_name: "unit".to_owned(),
                command: vec!["sh".to_owned(), "-c".to_owned(), "true".to_owned()],
                cpus: 1,
                memory_mb: 512,
            },
            None,
            Some("def5678".to_owned()),
            1,
            false,
        )?;

        // Same revision WITH force=true IS allowed and resets streak on success.
        engine.submit_checked(
            &mut store,
            SubmitSandboxRequest {
                id: "forced-3".to_owned(),
                repo: "org/app".to_owned(),
                check_name: "unit".to_owned(),
                command: vec!["sh".to_owned(), "-c".to_owned(), "true".to_owned()],
                cpus: 1,
                memory_mb: 512,
            },
            Some("tr-stop-loss".to_owned()),
            Some("abc1234".to_owned()),
            1,
            true,
        )?;
        let passed = engine
            .run_task(
                &mut store,
                "forced-3",
                &backends,
                "local",
                None,
                Duration::from_secs(10),
            )?
            .ok_or("expected forced task to execute")?;
        assert_eq!(passed.state, SandboxTaskState::Succeeded);

        // Streak is now reset to 0.
        check_stop_loss(&store, "org/app", "unit", Some("abc1234"), 1, false)?;
        // Attempt > 2 still triggers stop-loss without force.
        assert!(matches!(
            check_stop_loss(&store, "org/app", "unit", Some("abc1234"), 3, false),
            Err(JobEngineError::StopLossTriggered(_))
        ));
        Ok(())
    }
}
