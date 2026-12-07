#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fleet_adapters::clock::{Clock, SystemClock};
use fleet_adapters::sandbox::LocalDirSandboxProvider;
use fleet_core::config::FleetConfig;
use fleet_core::scheduler::{PlacementRequest, Priority, ResourceSample};
use fleet_job::{JobEngine, SubmitSandboxRequest};
use fleet_scheduler::SchedulerEngine;
use fleet_store::FleetStore;
use serde::Serialize;

use crate::commands::{
    build_live_snapshot_with_max_age, build_sandbox_provider, configured_backends_or_local,
    default_db_path, default_state_dir, load_config_or_default, resolve_auto_size,
};

#[derive(Debug, Clone)]
pub(crate) struct BatchSpec {
    pub(crate) name: String,
    pub(crate) cpus: u32,
    pub(crate) memory_mb: u64,
    pub(crate) command: String,
}

#[derive(Debug, Clone)]
pub(crate) struct BatchOpts {
    pub(crate) repo: String,
    pub(crate) workdir: Option<String>,
    pub(crate) cache_key: Option<String>,
    pub(crate) base_key: Option<String>,
    pub(crate) capabilities: BTreeSet<String>,
    pub(crate) fail_fast: bool,
    pub(crate) auto_size: bool,
    pub(crate) timeout_secs: u64,
    pub(crate) json: bool,
    pub(crate) specs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum BatchExecutionOutcome {
    Executed,
    Cached,
    Skipped,
}

#[derive(Debug, Serialize)]
struct BatchItemResult {
    check: String,
    backend: String,
    cpus: u32,
    memory_mb: u64,
    auto_sized: bool,
    outcome: BatchExecutionOutcome,
    exit_code: i32,
    wall_ms: u64,
    sample: Option<ResourceSample>,
}

pub(crate) fn parse_spec(raw: &str) -> Result<BatchSpec> {
    let mut parts = raw.splitn(4, '|');
    let name = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("spec must be 'name|cpus|memory_mb|shell_cmd'")?;
    let cpus: u32 = parts
        .next()
        .context("spec missing cpus")?
        .trim()
        .parse()
        .context("spec cpus must be u32")?;
    let memory_mb: u64 = parts
        .next()
        .context("spec missing memory_mb")?
        .trim()
        .parse()
        .context("spec memory_mb must be u64")?;
    let command = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("spec missing command")?;
    Ok(BatchSpec {
        name: name.to_owned(),
        cpus,
        memory_mb,
        command: command.to_owned(),
    })
}

struct ReservedSlot {
    backend: String,
    telemetry: Vec<fleet_core::scheduler::BackendTelemetry>,
    task_id: String,
    cpus: u32,
    memory_mb: u64,
    auto_sized: bool,
}

fn reserve_batch_slot(
    cfg: &FleetConfig,
    opts: &BatchOpts,
    spec: &BatchSpec,
    place_lock: &Mutex<()>,
    scheduler: &SchedulerEngine,
) -> Result<ReservedSlot> {
    let db_path = default_db_path();
    let _guard = place_lock
        .lock()
        .map_err(|_| anyhow::anyhow!("placement lock poisoned"))?;
    let mut store = FleetStore::open(&db_path)?;
    let (eff_cpus, eff_mem_mb, auto_sized) = if opts.auto_size {
        resolve_auto_size(&store, &opts.repo, &spec.name, spec.cpus, spec.memory_mb)
    } else {
        (spec.cpus, spec.memory_mb, false)
    };
    let snap = build_live_snapshot_with_max_age(cfg, 3_000);
    let telemetry: Vec<_> = snap.nodes.into_iter().map(|n| n.telemetry).collect();
    let req = PlacementRequest {
        cpus: eff_cpus,
        memory_mb: eff_mem_mb,
        base_key: opts.base_key.clone(),
        required_capabilities: opts.capabilities.clone(),
        priority: Priority::Interactive,
        queued_secs: 0,
        pinned_backend: None,
    };
    let decision = scheduler.place(&telemetry, &req);
    let chosen_name = decision.selected.ok_or_else(|| {
        let reasons = decision
            .rejections
            .iter()
            .map(|(b, r)| format!("{b}: {r}"))
            .collect::<Vec<_>>()
            .join("; ");
        anyhow::anyhow!("no backend admitted batch item '{}' ({reasons})", spec.name)
    })?;
    let chosen_tel: Vec<_> = telemetry
        .into_iter()
        .filter(|t| t.name == chosen_name)
        .collect();
    let task_id = format!(
        "batch-{}-{}-{}",
        spec.name,
        SystemClock.now_ms(),
        std::process::id()
    );
    let provider_dummy = LocalDirSandboxProvider::new(default_state_dir().join("sandboxes"));
    let engine = JobEngine::new(&provider_dummy, scheduler, &SystemClock);
    let mut rec = engine.submit(
        &mut store,
        SubmitSandboxRequest {
            id: task_id.clone(),
            repo: opts.repo.clone(),
            check_name: spec.name.clone(),
            command: vec!["bash".to_owned(), "-c".to_owned(), spec.command.clone()],
            cpus: eff_cpus,
            memory_mb: eff_mem_mb,
        },
    )?;
    rec.backend = Some(chosen_name.clone());
    rec.state = fleet_store::SandboxTaskState::Starting;
    store.update_sandbox_task(&rec)?;
    Ok(ReservedSlot {
        backend: chosen_name,
        telemetry: chosen_tel,
        task_id,
        cpus: eff_cpus,
        memory_mb: eff_mem_mb,
        auto_sized,
    })
}

fn run_one_spec(
    cfg: &FleetConfig,
    opts: &BatchOpts,
    spec: &BatchSpec,
    place_lock: &Mutex<()>,
    aborted: &AtomicBool,
) -> Result<BatchItemResult> {
    if opts.fail_fast && aborted.load(Ordering::Relaxed) {
        return Ok(BatchItemResult {
            check: spec.name.clone(),
            backend: "skipped".to_owned(),
            cpus: spec.cpus,
            memory_mb: spec.memory_mb,
            auto_sized: false,
            outcome: BatchExecutionOutcome::Skipped,
            exit_code: 0,
            wall_ms: 0,
            sample: None,
        });
    }

    let started = Instant::now();
    let db_path = default_db_path();
    let backends_cfg = configured_backends_or_local(cfg);
    let scheduler = SchedulerEngine::new(cfg.throughput.clone());

    if let Some(digest) = opts.cache_key.as_deref()
        && let Ok(store) = FleetStore::open(&db_path)
        && let Ok(Some(hit)) = store.get_check_cache(&opts.repo, &spec.name, digest)
    {
        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        return Ok(BatchItemResult {
            check: spec.name.clone(),
            backend: format!("cache:{}", hit.backend),
            cpus: spec.cpus,
            memory_mb: spec.memory_mb,
            auto_sized: false,
            outcome: BatchExecutionOutcome::Cached,
            exit_code: 0,
            wall_ms,
            sample: None,
        });
    }

    let slot = reserve_batch_slot(cfg, opts, spec, place_lock, &scheduler)?;
    let chosen_cfg = backends_cfg
        .get(&slot.backend)
        .context("selected backend missing from config")?;
    let provider = build_sandbox_provider(chosen_cfg);
    let mut store = FleetStore::open(&db_path)?;
    if let Some(mut rec) = store.get_sandbox_task(&slot.task_id)? {
        rec.state = fleet_store::SandboxTaskState::Queued;
        store.update_sandbox_task(&rec)?;
    }
    let engine = JobEngine::new(provider.as_ref(), &scheduler, &SystemClock);
    let done = engine
        .run_task_with_placement(
            &mut store,
            &slot.task_id,
            &slot.telemetry,
            "local",
            opts.workdir.clone(),
            opts.cache_key.as_deref(),
            opts.base_key.as_deref(),
            &opts.capabilities,
            None,
            Duration::from_secs(opts.timeout_secs.max(1)),
        )?
        .context("selected backend refused batch item")?;
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let exit_code = done.exit_code.unwrap_or(1);
    if exit_code != 0 && opts.fail_fast {
        aborted.store(true, Ordering::Relaxed);
    }
    let sample = store
        .recent_resource_samples(&opts.repo, &spec.name, 1)
        .ok()
        .and_then(|mut v| v.pop());
    let outcome = if done
        .backend
        .as_deref()
        .is_some_and(|b| b.starts_with("cache:"))
    {
        BatchExecutionOutcome::Cached
    } else {
        BatchExecutionOutcome::Executed
    };

    Ok(BatchItemResult {
        check: spec.name.clone(),
        backend: done.backend.unwrap_or(slot.backend),
        cpus: slot.cpus,
        memory_mb: slot.memory_mb,
        auto_sized: slot.auto_sized,
        outcome,
        exit_code,
        wall_ms,
        sample,
    })
}

pub(crate) fn cmd_batch(opts: BatchOpts) -> Result<()> {
    let specs: Vec<BatchSpec> = opts
        .specs
        .iter()
        .map(|s| parse_spec(s))
        .collect::<Result<Vec<_>>>()?;
    if specs.is_empty() {
        anyhow::bail!("at least one --spec 'name|cpus|memory_mb|cmd' is required");
    }

    let cfg = Arc::new(load_config_or_default());
    // Prime telemetry cache once before fanning out so all threads route in <2ms.
    let _ = build_live_snapshot_with_max_age(&cfg, 0);

    let place_lock = Arc::new(Mutex::new(()));
    let aborted = Arc::new(AtomicBool::new(false));
    let opts_arc = Arc::new(opts);

    let wave_start = Instant::now();
    let handles: Vec<_> = specs
        .into_iter()
        .map(|spec| {
            let cfg_c = Arc::clone(&cfg);
            let opts_c = Arc::clone(&opts_arc);
            let lock_c = Arc::clone(&place_lock);
            let abort_c = Arc::clone(&aborted);
            std::thread::spawn(move || run_one_spec(&cfg_c, &opts_c, &spec, &lock_c, &abort_c))
        })
        .collect();

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        let item = h
            .join()
            .map_err(|_| anyhow::anyhow!("batch worker thread panicked"))??;
        results.push(item);
    }
    let parallel_wall_ms = u64::try_from(wave_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let serial_sum_ms: u64 = results.iter().map(|r| r.wall_ms).sum();
    #[allow(clippy::cast_precision_loss)]
    let speedup_x = if parallel_wall_ms > 0 {
        ((serial_sum_ms as f64 / parallel_wall_ms as f64) * 100.0).round() / 100.0
    } else {
        1.0
    };
    let cache_hits = results
        .iter()
        .filter(|r| r.outcome == BatchExecutionOutcome::Cached)
        .count();
    let failed = results
        .iter()
        .filter(|r| r.outcome != BatchExecutionOutcome::Skipped && r.exit_code != 0)
        .count();

    if opts_arc.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repo": opts_arc.repo,
                "parallel_wall_ms": parallel_wall_ms,
                "serial_sum_ms": serial_sum_ms,
                "speedup_x": speedup_x,
                "cache_hits": cache_hits,
                "failed": failed,
                "results": results,
            }))?
        );
    } else {
        println!(
            "Batch {}: wall={}ms serial_sum={}ms speedup={:.2}x cache_hits={} failed={}",
            opts_arc.repo, parallel_wall_ms, serial_sum_ms, speedup_x, cache_hits, failed
        );
        for r in &results {
            let mem = r
                .sample
                .as_ref()
                .map_or_else(|| "-".to_owned(), |s| format!("{}MB", s.peak_memory_mb));
            let status = match r.outcome {
                BatchExecutionOutcome::Skipped => "SKIP",
                BatchExecutionOutcome::Cached | BatchExecutionOutcome::Executed
                    if r.exit_code == 0 =>
                {
                    "PASS"
                }
                BatchExecutionOutcome::Cached | BatchExecutionOutcome::Executed => "FAIL",
            };
            println!(
                "  {} [{}] backend={} cfg={}c/{}MB auto={} cached={} wall={}ms peak={}",
                r.check,
                status,
                r.backend,
                r.cpus,
                r.memory_mb,
                r.auto_sized,
                r.outcome == BatchExecutionOutcome::Cached,
                r.wall_ms,
                mem,
            );
        }
    }

    if failed > 0 {
        anyhow::bail!("{failed} batch check(s) failed");
    }
    Ok(())
}
