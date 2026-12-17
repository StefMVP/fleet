#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use fleet_adapters::alert::SystemAlertSink;
use fleet_adapters::clock::{Clock, SystemClock};
use fleet_adapters::entitlement::{EntitlementProbe, SystemEntitlementProbe};
use fleet_adapters::sandbox::{LocalDirSandboxProvider, SandboxProvider, SshDirSandboxProvider};
use fleet_adapters::session_host::{
    JsonSessionHost, SessionHost, SessionHostError, TmuxSessionHost,
};
use fleet_adapters::transport::{Transport, shell_quote};
use fleet_core::config::{BackendConfig, FleetConfig, SandboxProviderKind, SessionHostAdapter};
use fleet_core::entitlement::{AccountEligibility, ApiOptIn, evaluate_entitlement};
use fleet_core::scheduler::{
    JobActivityObservation, PlacementRequest, Priority, SizingVerdict, classify_job_health,
    rank_eligible_backends, recommend_sizing,
};
use fleet_core::signals::FleetSignal;
use fleet_core::state::{AttemptId, JobState, LeaseEpoch};
use fleet_dispatch::child_wake::ChildWakeWatcher;
use fleet_dispatch::launch::doctor_client_kinds;
use fleet_dispatch::session_health::SessionHealthWatcher;
use fleet_dispatch::watch::{SystemWatchProbe, WatchEngine};
use fleet_job::JobEngine;
use fleet_job::source::{
    EphemeralWorktree, GitMirrorSpec, OutputsCopy, build_local_git_wrapper_command,
    build_remote_git_wrapper_command, count_files, derive_git_cache_key, fetch_remote_outputs,
    load_job_output_patterns, prepare_local_outputs_parent, remote_outputs_stage_rel,
    resolve_local_outputs_dir, resolve_optional_git_mirror, sync_remote_git_mirror,
};
use fleet_scheduler::rebalance::RunningWorkload;
use fleet_scheduler::telemetry::{merge_warm_bases, probe_all_backends};
use fleet_scheduler::{ProfileSizingReport, RouteOutput, SchedulerEngine, build_sizing_report};
use fleet_store::{
    FleetStore, SandboxTaskRecord, SandboxTaskState, SignalClaimOutcome, SignalDeliveryState,
};

pub(crate) fn probe_tool(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) fn default_config_path() -> PathBuf {
    if let Ok(path) = std::env::var("FLEET_CONFIG") {
        return PathBuf::from(path);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home).join(".config/fleet/fleet.toml")
}

pub(crate) fn default_state_dir() -> PathBuf {
    if let Ok(path) = std::env::var("FLEET_STATE_DIR") {
        return PathBuf::from(path);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home).join(".local/state/fleet")
}

pub(crate) fn default_db_path() -> PathBuf {
    if let Ok(path) = std::env::var("FLEET_DB") {
        return PathBuf::from(path);
    }
    default_state_dir().join("fleet.db")
}

pub(crate) fn ssh_control_dir() -> PathBuf {
    std::env::var("XDG_RUNTIME_DIR").map_or_else(
        |_| default_state_dir().join("ssh"),
        |d| PathBuf::from(d).join("fleet-ssh"),
    )
}

pub(crate) fn load_config_or_default() -> FleetConfig {
    let path = default_config_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return FleetConfig::default();
    };
    match FleetConfig::from_toml(&raw) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("fleet: warning: failed to parse {}: {err}", path.display());
            FleetConfig::default()
        }
    }
}

pub(crate) fn configured_backends_or_local(cfg: &FleetConfig) -> BTreeMap<String, BackendConfig> {
    if !cfg.backends.is_empty() {
        return cfg.backends.clone();
    }
    let cpus =
        u32::try_from(std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get))
            .unwrap_or(4);
    let mut map = BTreeMap::new();
    map.insert(
        "local".to_owned(),
        BackendConfig {
            provider: SandboxProviderKind::Local,
            role: None,
            cpus,
            memory_mb: 16_384,
            max_jobs: None,
            host_reserve_mb: 2_048,
            ssh: None,
            capabilities: Vec::new(),
            enabled: true,
            temp_warn_c: None,
            temp_crit_c: None,
        },
    );
    map
}

fn collect_sizing_reports(
    store: &FleetStore,
    repo_filter: Option<&str>,
) -> Vec<ProfileSizingReport> {
    let Ok(keys) = store.list_sample_keys() else {
        return Vec::new();
    };
    let mut reports = Vec::new();
    for (repo, check_name) in keys {
        if repo_filter.is_some_and(|want| want != repo) {
            continue;
        }
        let Ok(samples) = store.recent_resource_samples(&repo, &check_name, 50) else {
            continue;
        };
        if samples.is_empty() {
            continue;
        }
        let (cfg_cpus, cfg_mem) = store
            .latest_task_config(&repo, &check_name)
            .ok()
            .flatten()
            .unwrap_or((2, 2048));
        reports.push(build_sizing_report(
            &repo,
            &check_name,
            cfg_cpus,
            cfg_mem,
            &samples,
        ));
    }
    reports
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedTelemetryFile {
    ts_ms: i64,
    telemetry: Vec<fleet_core::scheduler::BackendTelemetry>,
}

fn telemetry_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join("telemetry-cache.json")
}

fn write_telemetry_cache(
    state_dir: &Path,
    cache_path: &Path,
    ts_ms: i64,
    telemetry: &[fleet_core::scheduler::BackendTelemetry],
) {
    if let Ok(encoded) = serde_json::to_string(&CachedTelemetryFile {
        ts_ms,
        telemetry: telemetry.to_vec(),
    }) {
        let _ = std::fs::create_dir_all(state_dir);
        let tmp = state_dir.join(format!("telemetry-cache.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, encoded).is_ok() {
            let _ = std::fs::rename(&tmp, cache_path);
        }
    }
}

fn probe_or_cached_telemetry(
    backends_cfg: &BTreeMap<String, BackendConfig>,
    state_dir: &Path,
    control_dir: &Path,
    draining: &BTreeSet<String>,
    warm_bases: &BTreeMap<String, BTreeSet<String>>,
    now_ms: i64,
    max_age_ms: i64,
) -> Vec<fleet_core::scheduler::BackendTelemetry> {
    let cache_path = telemetry_cache_path(state_dir);
    if max_age_ms > 0
        && let Ok(raw) = std::fs::read_to_string(&cache_path)
        && let Ok(cached) = serde_json::from_str::<CachedTelemetryFile>(&raw)
        && now_ms.saturating_sub(cached.ts_ms) <= max_age_ms
        && cached.telemetry.len() == backends_cfg.len()
        && cached
            .telemetry
            .iter()
            .all(|t| backends_cfg.contains_key(&t.name))
    {
        let mut list = cached.telemetry;
        let has_remote_peers = backends_cfg.values().any(|b| b.enabled && b.ssh.is_some());
        let mut warm_changed = false;
        for t in &mut list {
            let cfg_opt = backends_cfg.get(&t.name);
            let is_enabled = cfg_opt.map_or_else(|| t.is_enabled(), |b| b.enabled);
            t.availability = fleet_core::scheduler::BackendAvailability::from_flags(
                is_enabled,
                t.is_online(),
                draining.contains(&t.name),
            );
            if let Some(bcfg) = cfg_opt {
                t.role = bcfg.effective_role(has_remote_peers);
                t.temp_warn_c = bcfg.temp_warn_c;
                t.temp_crit_override_c = bcfg.temp_crit_c;
            }
            t.used_jobs = 0;
            t.used_cpus = 0;
            t.used_memory_mb = 0;
            t.starting_unresident_mb = 0;
            let expected = warm_bases.get(&t.name);
            let matches_expected = match expected {
                Some(set) => &t.warm_bases == set,
                None => t.warm_bases.is_empty(),
            };
            if !matches_expected {
                warm_changed = true;
            }
        }
        merge_warm_bases(&mut list, warm_bases);
        if warm_changed {
            write_telemetry_cache(state_dir, &cache_path, cached.ts_ms, &list);
        }
        return list;
    }

    let mut fresh = probe_all_backends(backends_cfg, state_dir, control_dir, draining);
    merge_warm_bases(&mut fresh, warm_bases);
    write_telemetry_cache(state_dir, &cache_path, now_ms, &fresh);
    fresh
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotScope {
    /// Live host telemetry, active/queued task budgets, and rebalance plan (skips historical sizing scan).
    Live,
    /// Full snapshot including historical p95 profile sizing reports.
    WithSizing,
}

pub(crate) fn build_live_snapshot(cfg: &FleetConfig) -> fleet_scheduler::FleetSnapshot {
    build_live_snapshot_with_max_age_and_scope(cfg, 0, SnapshotScope::Live)
}

pub(crate) fn build_live_snapshot_with_max_age(
    cfg: &FleetConfig,
    max_age_ms: i64,
) -> fleet_scheduler::FleetSnapshot {
    build_live_snapshot_with_max_age_and_scope(cfg, max_age_ms, SnapshotScope::Live)
}

pub(crate) fn build_live_snapshot_with_sizing(cfg: &FleetConfig) -> fleet_scheduler::FleetSnapshot {
    build_live_snapshot_with_max_age_and_scope(cfg, 0, SnapshotScope::WithSizing)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn build_live_snapshot_with_max_age_and_scope(
    cfg: &FleetConfig,
    max_age_ms: i64,
    scope: SnapshotScope,
) -> fleet_scheduler::FleetSnapshot {
    let state_dir = default_state_dir();
    let control_dir = ssh_control_dir();
    let backends_cfg = configured_backends_or_local(cfg);
    let now_ms = SystemClock.now_ms();
    let db_path = default_db_path();
    let store = if db_path.is_file() {
        FleetStore::open(&db_path).ok()
    } else {
        None
    };
    let draining = store
        .as_ref()
        .and_then(|s| s.draining_backends().ok())
        .unwrap_or_default();
    let warm_bases = store
        .as_ref()
        .and_then(|s| s.warm_bases_by_backend().ok())
        .unwrap_or_default();
    let tasks: Vec<SandboxTaskRecord> = store
        .as_ref()
        .and_then(|s| s.list_active_sandbox_tasks().ok())
        .unwrap_or_default();
    let sizing = match scope {
        SnapshotScope::Live => Vec::new(),
        SnapshotScope::WithSizing => store
            .as_ref()
            .map_or_else(Vec::new, |s| collect_sizing_reports(s, None)),
    };

    let mut telemetry = probe_or_cached_telemetry(
        &backends_cfg,
        &state_dir,
        &control_dir,
        &draining,
        &warm_bases,
        now_ms,
        max_age_ms,
    );
    let mut workloads = Vec::new();
    let mut job_classes = Vec::new();
    let mut queued_jobs = 0_u32;

    for task in &tasks {
        match task.state {
            SandboxTaskState::Queued => {
                queued_jobs = queued_jobs.saturating_add(1);
            }
            SandboxTaskState::Starting | SandboxTaskState::Running => {
                if let Some(backend_name) = &task.backend {
                    if let Some(node) = telemetry.iter_mut().find(|b| &b.name == backend_name) {
                        node.used_jobs = node.used_jobs.saturating_add(1);
                        node.used_cpus = node.used_cpus.saturating_add(task.cpus);
                        node.used_memory_mb = node.used_memory_mb.saturating_add(task.memory_mb);
                        if task.state == SandboxTaskState::Starting {
                            node.starting_unresident_mb =
                                node.starting_unresident_mb.saturating_add(task.memory_mb);
                        }
                    }
                    workloads.push(RunningWorkload {
                        job_id: task.id.clone(),
                        backend: backend_name.clone(),
                        cpus: task.cpus,
                        memory_mb: task.memory_mb,
                        base_key: None,
                        capabilities: BTreeSet::new(),
                        portable: true,
                    });
                }
                let idle_secs =
                    u64::try_from(now_ms.saturating_sub(task.updated_at_ms).max(0) / 1000)
                        .unwrap_or(0);
                let host_online = task
                    .backend
                    .as_deref()
                    .and_then(|name| telemetry.iter().find(|b| b.name == name))
                    .is_none_or(fleet_core::scheduler::BackendTelemetry::is_online);
                job_classes.push(classify_job_health(
                    &JobActivityObservation {
                        process_alive: true,
                        host_online,
                        waiting_on_external: false,
                        queued_secs: 0,
                        secs_since_progress: idle_secs,
                        repeated_failed_cmd_count: 0,
                    },
                    &cfg.throughput,
                ));
            }
            SandboxTaskState::Stopping
            | SandboxTaskState::Succeeded
            | SandboxTaskState::Failed
            | SandboxTaskState::Cancelled => {}
        }
    }

    let active_leases = store
        .as_ref()
        .and_then(|s| {
            s.list_active_leases(now_ms, fleet_store::is_local_pid_alive)
                .ok()
        })
        .unwrap_or_default();
    for lease in &active_leases {
        if let Some(node) = telemetry.iter_mut().find(|b| b.name == lease.backend) {
            node.used_jobs = node.used_jobs.saturating_add(1);
            node.used_cpus = node.used_cpus.saturating_add(lease.cpus);
            node.used_memory_mb = node.used_memory_mb.saturating_add(lease.memory_mb);
        }
        workloads.push(RunningWorkload {
            job_id: format!("lease:{}", lease.id),
            backend: lease.backend.clone(),
            cpus: lease.cpus,
            memory_mb: lease.memory_mb,
            base_key: None,
            capabilities: BTreeSet::new(),
            portable: false,
        });
    }

    let engine = SchedulerEngine::new(cfg.throughput.clone());
    let mut snap = engine.snapshot_with_sizing(
        now_ms,
        &telemetry,
        &workloads,
        &job_classes,
        queued_jobs,
        sizing,
    );
    snap.bots = fleet_adapters::bot::FsBotStore::from_env().load_snapshot_bots();
    snap
}

pub(crate) fn cmd_init(write: bool) -> Result<()> {
    let mut cfg = FleetConfig::default();
    if (probe_tool("hc") || probe_tool("herdr-core")) && cfg!(feature = "herdr") {
        cfg.session_host.adapter = SessionHostAdapter::Herdr;
        "hc".clone_into(&mut cfg.session_host.command);
    } else {
        cfg.session_host.adapter = SessionHostAdapter::Tmux;
    }
    let provider = if probe_tool("msb") {
        SandboxProviderKind::Microsandbox
    } else if probe_tool("docker") {
        SandboxProviderKind::Docker
    } else {
        SandboxProviderKind::Local
    };
    let cpus =
        u32::try_from(std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get))
            .unwrap_or(4);
    cfg.backends.insert(
        "local".to_owned(),
        BackendConfig {
            provider,
            role: None,
            cpus,
            memory_mb: 16_384,
            max_jobs: Some(4),
            host_reserve_mb: 2_048,
            ssh: None,
            capabilities: if probe_tool("docker") {
                vec!["docker".to_owned()]
            } else {
                Vec::new()
            },
            enabled: true,
            temp_warn_c: None,
            temp_crit_c: None,
        },
    );
    let rendered = toml::to_string_pretty(&cfg)?;
    if write {
        let dest = default_config_path();
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, &rendered)?;
        println!("Wrote {}", dest.display());
    } else {
        println!("{rendered}");
    }
    Ok(())
}

const DEFAULT_STATUS_RECENT_TASKS: usize = 20;

pub(crate) fn cmd_status(json: bool, all: bool) -> Result<()> {
    let store = FleetStore::open(&default_db_path())?;
    let jobs = store.list_open_jobs()?;
    let (tasks, total_tasks) = if all {
        let all_tasks = store.list_sandbox_tasks_metadata()?;
        let len = all_tasks.len();
        (all_tasks, len)
    } else {
        store.list_recent_sandbox_tasks_metadata(DEFAULT_STATUS_RECENT_TASKS)?
    };
    let draining = store.draining_backends()?;
    let truncated = !all && total_tasks > tasks.len();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "trace_id": fleet_core::state::resolve_trace_id(),
                "jobs": jobs,
                "sandbox_tasks": tasks,
                "sandbox_tasks_total": total_tasks,
                "truncated": truncated,
                "draining_backends": draining,
            }))?
        );
    } else {
        println!("Open agent jobs: {}", jobs.len());
        for j in &jobs {
            println!(
                "  {} [{:?}] attempt={} epoch={} branch={} note={}",
                j.id,
                j.state,
                j.attempt.0,
                j.lease_epoch.0,
                j.branch,
                j.note.as_deref().unwrap_or("-"),
            );
        }
        if truncated {
            println!(
                "Sandbox tasks: showing {} of {} (pass --all for full history)",
                tasks.len(),
                total_tasks
            );
        } else {
            println!("Sandbox tasks: {}", tasks.len());
        }
        for t in &tasks {
            println!(
                "  {} [{:?}] attempt={} check={} backend={} exit={}",
                t.id,
                t.state,
                t.attempt,
                t.check_name,
                t.backend.as_deref().unwrap_or("-"),
                t.exit_code
                    .map_or_else(|| "-".to_owned(), |c| c.to_string()),
            );
        }
        if !draining.is_empty() {
            println!(
                "Draining backends: {}",
                draining.into_iter().collect::<Vec<_>>().join(", ")
            );
        }
    }
    Ok(())
}

pub(crate) fn cmd_compact(force: bool, json: bool) -> Result<()> {
    let mut store = FleetStore::open(&default_db_path())?;
    let now_ms = SystemClock.now_ms();
    let migration = store.migrate_inline_blobs(now_ms, fleet_store::DEFAULT_BLOB_TTL_MS, force)?;
    let prune = store.prune_expired_storage(now_ms, fleet_store::DEFAULT_BLOB_TTL_MS)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "migration": migration,
                "prune": prune,
            }))?
        );
    } else {
        println!(
            "Compact complete: already_migrated={} pruned_adhoc_cache={} pruned_expired_cache={} externalized_cache={} externalized_tasks={} cleared_task_blobs={} swept_files={} reclaimed_bytes={}",
            migration.already_migrated,
            migration.pruned_adhoc_cache_rows,
            migration.pruned_expired_cache_rows + prune.pruned_cache_rows,
            migration.externalized_cache_rows,
            migration.externalized_task_rows,
            prune.cleared_task_blobs,
            migration.swept_blobs.removed_files + prune.swept_blobs.removed_files,
            migration.swept_blobs.reclaimed_bytes + prune.swept_blobs.reclaimed_bytes,
        );
    }
    Ok(())
}

pub(crate) fn resolve_job_fence(
    store: &FleetStore,
    id: &str,
    attempt: Option<u64>,
    epoch: Option<u64>,
) -> Result<(AttemptId, LeaseEpoch)> {
    match (attempt, epoch) {
        (Some(a), Some(e)) => Ok((AttemptId(a), LeaseEpoch(e))),
        (opt_a, opt_e) => {
            let job = store
                .get_job(id)?
                .ok_or_else(|| anyhow::anyhow!("job not found: {id}"))?;
            if job.state.is_closed() {
                anyhow::bail!(
                    "job {id} is already closed ({:?}); pass explicit --attempt and --epoch if fencing",
                    job.state
                );
            }
            Ok((
                opt_a.map_or(job.attempt, AttemptId),
                opt_e.map_or(job.lease_epoch, LeaseEpoch),
            ))
        }
    }
}

pub(crate) fn cmd_progress(
    id: &str,
    attempt: Option<u64>,
    epoch: Option<u64>,
    note: &str,
) -> Result<()> {
    let mut store = FleetStore::open(&default_db_path())?;
    let (attempt_id, lease_epoch) = resolve_job_fence(&store, id, attempt, epoch)?;
    let updated = store
        .record_progress(id, attempt_id, lease_epoch, note, SystemClock.now_ms())
        .context("attempt-fenced progress update rejected")?;
    println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
            "id": updated.id,
            "attempt": updated.attempt.0,
            "lease_epoch": updated.lease_epoch.0,
            "note": updated.note,
        }))?
    );
    Ok(())
}

pub(crate) fn cmd_deliver(
    id: &str,
    attempt: Option<u64>,
    epoch: Option<u64>,
    proof: &str,
    keep_open: bool,
) -> Result<()> {
    let mut store = FleetStore::open(&default_db_path())?;
    let (attempt_id, lease_epoch) = resolve_job_fence(&store, id, attempt, epoch)?;
    let updated = store
        .transition_job(
            id,
            JobState::Delivered,
            attempt_id,
            lease_epoch,
            Some(proof),
            SystemClock.now_ms(),
        )
        .context("attempt-fenced delivery rejected")?;

    let target_session = updated.session_id.clone().or_else(|| {
        std::env::var("HC_TERMINAL_ID")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });
    let close_now = !keep_open && target_session.is_some();

    println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
            "id": updated.id,
            "state": updated.state,
            "proof": updated.proof,
            "session_id": target_session,
            "keep_open": keep_open,
            "auto_close_requested": close_now,
        }))?
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());

    if let Some(ref sid) = target_session
        && !keep_open
    {
        let cfg = load_config_or_default();
        if let Ok(host) = build_session_host(&cfg) {
            let _ = crate::session::close_delivered_session(host.as_ref(), sid, keep_open);
        }
    }
    Ok(())
}

pub(crate) fn cmd_lease_acquire(
    backend: &str,
    cpus: u32,
    memory_mb: u64,
    owner: &str,
    ttl_secs: u64,
    pid: Option<u32>,
    json: bool,
) -> Result<()> {
    static LEASE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let store = FleetStore::open(&default_db_path())?;
    let now_ms = SystemClock.now_ms();
    let ttl_ms = i64::try_from(ttl_secs.max(1).saturating_mul(1000)).unwrap_or(900_000);
    let seq = LEASE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lease_id = format!("lease-{now_ms}-{}-{seq}", std::process::id());
    let record = fleet_store::LeaseRecord {
        id: lease_id.clone(),
        backend: backend.to_owned(),
        cpus,
        memory_mb,
        owner: owner.to_owned(),
        pid,
        created_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add(ttl_ms),
    };
    store.acquire_lease(&record)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "lease_id": record.id,
                "backend": record.backend,
                "cpus": record.cpus,
                "memory_mb": record.memory_mb,
                "owner": record.owner,
                "pid": record.pid,
                "created_at_ms": record.created_at_ms,
                "expires_at_ms": record.expires_at_ms,
            }))?
        );
    } else {
        println!("{lease_id}");
    }
    Ok(())
}

pub(crate) fn cmd_lease_release(lease_id: &str, json: bool) -> Result<()> {
    let store = FleetStore::open(&default_db_path())?;
    let released = store.release_lease(lease_id)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "lease_id": lease_id,
                "released": released,
            }))?
        );
    } else if released {
        println!("Released lease {lease_id}");
    } else {
        println!("Lease {lease_id} not found (already released or expired)");
    }
    Ok(())
}

pub(crate) fn cmd_lease_ls(json: bool) -> Result<()> {
    let store = FleetStore::open(&default_db_path())?;
    let now_ms = SystemClock.now_ms();
    let leases = store.list_active_leases(now_ms, fleet_store::is_local_pid_alive)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&leases)?);
        return Ok(());
    }
    if leases.is_empty() {
        println!("No active leases.");
        return Ok(());
    }
    println!(
        "{:<44} {:<10} {:>4} {:>8} {:<18} {:>8} {:>8}",
        "LEASE_ID", "BACKEND", "CPUS", "MEM_MB", "OWNER", "PID", "TTL_S"
    );
    for l in &leases {
        let rem_s = l.expires_at_ms.saturating_sub(now_ms).max(0) / 1000;
        let pid_str = l.pid.map_or_else(|| "-".to_owned(), |p| p.to_string());
        println!(
            "{:<44} {:<10} {:>4} {:>8} {:<18} {:>8} {:>8}",
            l.id, l.backend, l.cpus, l.memory_mb, l.owner, pid_str, rem_s
        );
    }
    Ok(())
}

pub(crate) fn cmd_drain(backend: &str, draining: bool) -> Result<()> {
    let store = FleetStore::open(&default_db_path())?;
    store.set_backend_draining(backend, draining, SystemClock.now_ms())?;
    let cfg = load_config_or_default();
    let snap = build_live_snapshot(&cfg);
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "backend": backend,
            "draining": draining,
            "rebalance_actions": snap.rebalance_actions,
        }))?
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_route(
    cpus: u32,
    memory_mb: u64,
    base_key: Option<String>,
    capabilities: Vec<String>,
    exclude: Vec<String>,
    hosts_only: bool,
    fresh: bool,
    json: bool,
) -> Result<()> {
    let cfg = load_config_or_default();
    let max_age_ms = if fresh { 0 } else { 3_000 };
    let snap = build_live_snapshot_with_max_age(&cfg, max_age_ms);
    let backends: Vec<_> = snap.nodes.iter().map(|n| n.telemetry.clone()).collect();
    let exclude_set: BTreeSet<String> = exclude
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let req = PlacementRequest {
        cpus,
        memory_mb,
        base_key,
        required_capabilities: capabilities.into_iter().collect::<BTreeSet<_>>(),
        priority: Priority::Interactive,
        queued_secs: 0,
        pinned_backend: None,
    };
    if hosts_only {
        let ranked = rank_eligible_backends(
            &backends,
            &req,
            &cfg.throughput,
            &exclude_set,
            snap.summary.queued_jobs,
        );
        for item in ranked {
            println!("{}", item.name);
        }
        return Ok(());
    }
    let engine = SchedulerEngine::new(cfg.throughput);
    let filtered: Vec<_> = backends
        .iter()
        .filter(|b| !exclude_set.contains(&b.name))
        .cloned()
        .collect();
    let mut decision = engine.place(&filtered, &req);
    for b in &backends {
        if exclude_set.contains(&b.name) {
            decision
                .rejections
                .push((b.name.clone(), "excluded by --exclude".to_owned()));
        }
    }
    if json {
        let out = RouteOutput {
            decision,
            nodes: snap.nodes,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        match &decision.selected {
            Some(name) => println!(
                "SELECTED {name} (score={:.2}, warm_base={})",
                decision.score.unwrap_or(0.0),
                decision.warm_base_hit
            ),
            None => println!("NO BACKEND AVAILABLE"),
        }
        for (name, reason) in &decision.rejections {
            println!("  rejected {name}: {reason}");
        }
    }
    Ok(())
}

/// POSIX `EX_TEMPFAIL`: returned by `fleet signal --event-id` when another live process still
/// holds an active `InFlight` claim so callers (`landd`) retry instead of treating it as delivered.
pub(crate) const SIGNAL_IN_FLIGHT_EXIT_CODE: i32 = 75;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SignalDispatchOutcome {
    Sent {
        host_name: String,
    },
    DuplicateSuppressed {
        event_id: String,
        existing_state: SignalDeliveryState,
    },
}

impl SignalDispatchOutcome {
    pub(crate) const fn exit_code(&self) -> i32 {
        match self {
            Self::Sent { .. }
            | Self::DuplicateSuppressed {
                existing_state: SignalDeliveryState::Delivered,
                ..
            } => 0,
            Self::DuplicateSuppressed {
                existing_state: SignalDeliveryState::InFlight | SignalDeliveryState::Failed,
                ..
            } => SIGNAL_IN_FLIGHT_EXIT_CODE,
        }
    }
}

const fn is_deterministic_pre_delivery_error(err: &SessionHostError) -> bool {
    matches!(
        err,
        SessionHostError::NotFound(_) | SessionHostError::Unavailable(_)
    )
}

fn build_signal(
    kind: &str,
    detail: &str,
    event_id: Option<&str>,
    clock: &dyn Clock,
) -> Result<FleetSignal> {
    match kind {
        "timebox" => Ok(FleetSignal::TimeboxWarning {
            pct_elapsed: 75,
            remaining_secs: 300,
        }),
        "quota" => Ok(FleetSignal::QuotaHandoff {
            account: "current".to_owned(),
            reason: detail.to_owned(),
        }),
        "wake" => Ok(FleetSignal::EventWake {
            event_id: event_id.map_or_else(|| format!("ev-{}", clock.now_ms()), ToOwned::to_owned),
            summary: detail.to_owned(),
        }),
        "stall" => Ok(FleetSignal::StallNudge {
            reason: detail.to_owned(),
            repeated_count: 3,
        }),
        "drain" => Ok(FleetSignal::HostDraining {
            backend: detail.to_owned(),
            grace_secs: 60,
        }),
        other => {
            anyhow::bail!("unknown signal kind '{other}'; choose timebox|quota|wake|stall|drain")
        }
    }
}

pub(crate) fn dispatch_signal_with(
    mut store: Option<&mut FleetStore>,
    host: &dyn SessionHost,
    clock: &dyn Clock,
    session_id: &str,
    kind: &str,
    detail: &str,
    event_id: Option<&str>,
) -> Result<SignalDispatchOutcome> {
    let normalized_event_id = match event_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                anyhow::bail!("--event-id must not be empty");
            }
            Some(trimmed)
        }
        None => None,
    };

    let signal = build_signal(kind, detail, normalized_event_id, clock)?;

    if let (Some(id), Some(db)) = (normalized_event_id, store.as_deref_mut()) {
        match db.claim_signal_delivery(session_id, id, clock.now_ms())? {
            SignalClaimOutcome::DuplicateSuppressed { existing_state, .. } => {
                return Ok(SignalDispatchOutcome::DuplicateSuppressed {
                    event_id: id.to_owned(),
                    existing_state,
                });
            }
            SignalClaimOutcome::Claimed => {}
        }
    }

    match host.send_signal(session_id, &signal) {
        Ok(()) => {
            if let (Some(id), Some(db)) = (normalized_event_id, store)
                && let Err(err) = db.mark_signal_delivered(session_id, id, clock.now_ms())
            {
                eprintln!(
                    "fleet: warning: signal delivered to {session_id} (event_id={id}) but failed to record delivery state: {err}"
                );
            }
            Ok(SignalDispatchOutcome::Sent {
                host_name: host.name().to_owned(),
            })
        }
        Err(err) => {
            if let (Some(id), Some(db)) = (normalized_event_id, store)
                && is_deterministic_pre_delivery_error(&err)
                && let Err(mark_err) =
                    db.mark_signal_failed(session_id, id, &err.to_string(), clock.now_ms())
            {
                eprintln!(
                    "fleet: warning: failed to record signal failure state for {session_id} (event_id={id}): {mark_err}"
                );
            }
            Err(err.into())
        }
    }
}

pub(crate) fn cmd_signal(
    session_id: &str,
    kind: &str,
    detail: &str,
    event_id: Option<&str>,
) -> Result<()> {
    let cfg = load_config_or_default();
    let host: Box<dyn SessionHost> = build_session_host(&cfg)?;
    let mut store = if event_id.is_some() {
        Some(FleetStore::open(&default_db_path())?)
    } else {
        None
    };
    let outcome = dispatch_signal_with(
        store.as_mut(),
        host.as_ref(),
        &SystemClock,
        session_id,
        kind,
        detail,
        event_id,
    )?;
    match &outcome {
        SignalDispatchOutcome::Sent { host_name } => {
            println!("Sent signal {kind:?} to {session_id} via {host_name}");
        }
        SignalDispatchOutcome::DuplicateSuppressed {
            event_id,
            existing_state: SignalDeliveryState::Delivered,
        } => {
            println!(
                "Signal {kind:?} for {session_id} (event_id={event_id}, state=delivered) duplicate suppressed"
            );
        }
        SignalDispatchOutcome::DuplicateSuppressed {
            event_id,
            existing_state,
        } => {
            eprintln!(
                "Signal {kind:?} for {session_id} (event_id={event_id}, state={existing_state}) is still in flight; retry later"
            );
            std::process::exit(outcome.exit_code());
        }
    }
    Ok(())
}

pub(crate) fn build_session_host(cfg: &FleetConfig) -> Result<Box<dyn SessionHost>> {
    match cfg.session_host.adapter {
        SessionHostAdapter::Tmux => Ok(Box::new(TmuxSessionHost::default())),
        SessionHostAdapter::Headless => Ok(Box::new(TmuxSessionHost::new("fleet-headless"))),
        SessionHostAdapter::Json => {
            if cfg.session_host.command.trim().is_empty() {
                anyhow::bail!(
                    "session_host.adapter = 'json' requires a non-empty session_host.command in fleet.toml"
                );
            }
            Ok(Box::new(JsonSessionHost::new(
                cfg.session_host.command.clone(),
            )))
        }
        SessionHostAdapter::Herdr => {
            #[cfg(feature = "herdr")]
            {
                Ok(Box::new(fleet_host_herdr::HerdrSessionHost::from_config(
                    cfg.session_host.extra_path.clone(),
                    cfg.session_host.bot_state_path.as_deref(),
                )))
            }
            #[cfg(not(feature = "herdr"))]
            {
                anyhow::bail!(
                    "fleet.toml configures session_host.adapter = 'herdr-core', but this fleet binary was built without `--features herdr`; rebuild with `cargo build --release --features herdr` or `scripts/install.sh`"
                );
            }
        }
    }
}

/// Builds a persistent session host for long-lived daemons (`fleet serve`).
/// Uses `ConnectedHerdrRunner` (`hc connect` + `events.subscribe`) when `herdr` is enabled.
pub(crate) fn build_persistent_session_host(cfg: &FleetConfig) -> Result<Box<dyn SessionHost>> {
    match cfg.session_host.adapter {
        SessionHostAdapter::Herdr => {
            #[cfg(feature = "herdr")]
            {
                Ok(Box::new(
                    fleet_host_herdr::HerdrSessionHost::from_config_persistent(
                        cfg.session_host.extra_path.clone(),
                        cfg.session_host.bot_state_path.as_deref(),
                    ),
                ))
            }
            #[cfg(not(feature = "herdr"))]
            {
                build_session_host(cfg)
            }
        }
        SessionHostAdapter::Tmux | SessionHostAdapter::Headless | SessionHostAdapter::Json => {
            build_session_host(cfg)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum StopLossPolicy {
    #[default]
    Enforce,
    ForceOverride,
}

impl StopLossPolicy {
    pub(crate) const fn is_forced(self) -> bool {
        matches!(self, Self::ForceOverride)
    }
}

pub(crate) fn prepend_job_env(
    command: &[String],
    task_id: Option<&str>,
    trace_id: Option<&str>,
) -> Vec<String> {
    if command.is_empty() {
        return Vec::new();
    }
    let mut vars = Vec::new();
    if let Some(id) = task_id.map(str::trim).filter(|s| !s.is_empty())
        && !command.iter().any(|arg| arg.starts_with("JOB_TASK="))
    {
        vars.push(format!("JOB_TASK={id}"));
    }
    if let Some(tid) = trace_id.map(str::trim).filter(|s| !s.is_empty())
        && !command.iter().any(|arg| arg.starts_with("FLEET_TRACE_ID="))
    {
        vars.push(format!("FLEET_TRACE_ID={tid}"));
    }
    if vars.is_empty() {
        return command.to_vec();
    }
    let mut out = Vec::with_capacity(command.len() + vars.len() + 1);
    out.push("env".to_owned());
    out.extend(vars);
    out.extend(command.iter().cloned());
    out
}

pub(crate) fn prepend_trace_env(command: &[String], trace_id: Option<&str>) -> Vec<String> {
    prepend_job_env(command, None, trace_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryBudget {
    Default(u64),
    Explicit(u64),
}

impl MemoryBudget {
    pub(crate) const fn mb(self) -> u64 {
        match self {
            Self::Default(v) | Self::Explicit(v) => v,
        }
    }

    pub(crate) const fn is_explicit(self) -> bool {
        matches!(self, Self::Explicit(_))
    }
}

pub(crate) struct JobRunOpts {
    pub(crate) id: Option<String>,
    pub(crate) repo: Option<String>,
    pub(crate) check: Option<String>,
    pub(crate) backend_override: Option<String>,
    pub(crate) workdir: Option<String>,
    pub(crate) git_mirror: Option<String>,
    pub(crate) rev: Option<String>,
    pub(crate) git_base: Option<String>,
    pub(crate) base_key: Option<String>,
    pub(crate) cache_key: Option<String>,
    pub(crate) capabilities: BTreeSet<String>,
    pub(crate) cpus: u32,
    pub(crate) memory_mb: MemoryBudget,
    pub(crate) timeout_secs: u64,
    pub(crate) auto_size: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
    pub(crate) stop_loss: StopLossPolicy,
    pub(crate) command: Vec<String>,
}

pub(crate) fn max_enabled_backend_cpus(
    backends: &BTreeMap<String, fleet_core::config::BackendConfig>,
) -> Option<u32> {
    backends
        .values()
        .filter(|b| b.enabled && b.cpus > 0)
        .map(|b| b.cpus)
        .max()
}

pub(crate) fn resolve_auto_size(
    store: &FleetStore,
    repo: &str,
    check_name: &str,
    cpus: u32,
    memory_mb: u64,
    explicit_memory_mb: bool,
    max_cpus_cap: Option<u32>,
) -> (u32, u64, bool) {
    let clamp_cpus = |rec: u32| max_cpus_cap.map_or(rec, |cap| rec.min(cap.max(cpus)));
    let Ok(samples) = store.recent_resource_samples(repo, check_name, 50) else {
        return (cpus, memory_mb, false);
    };
    let safe_floor = fleet_core::scheduler::observed_safe_memory_floor_mb(memory_mb, &samples);
    match recommend_sizing(cpus, memory_mb, &samples) {
        SizingVerdict::Oversized {
            recommended_memory_mb,
            recommended_cpus,
            ..
        } => {
            if explicit_memory_mb {
                let eff_mem = safe_floor.map_or(memory_mb, |f| memory_mb.max(f));
                (cpus, eff_mem, eff_mem != memory_mb)
            } else {
                let eff_mem =
                    safe_floor.map_or(recommended_memory_mb, |f| recommended_memory_mb.max(f));
                (clamp_cpus(recommended_cpus), eff_mem, true)
            }
        }
        SizingVerdict::Undersized {
            recommended_memory_mb,
            recommended_cpus,
            ..
        } => {
            let eff_mem =
                safe_floor.map_or(recommended_memory_mb, |f| recommended_memory_mb.max(f));
            let eff_cpus = clamp_cpus(recommended_cpus);
            (eff_cpus, eff_mem, eff_cpus != cpus || eff_mem != memory_mb)
        }
        SizingVerdict::WellSized | SizingVerdict::InsufficientData => {
            if let Some(floor) = safe_floor
                && floor > memory_mb
            {
                return (cpus, floor, true);
            }
            (cpus, memory_mb, false)
        }
    }
}

struct JobRunReport<'a> {
    done: &'a SandboxTaskRecord,
    backend: &'a str,
    auto_sized: bool,
    cached: bool,
    wall_ms: u64,
    sample: Option<&'a fleet_core::scheduler::ResourceSample>,
    json: bool,
}

fn emit_job_run_result(rep: &JobRunReport<'_>) -> Result<()> {
    if rep.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "id": rep.done.id,
                "repo": rep.done.repo,
                "check": rep.done.check_name,
                "backend": rep.backend,
                "cpus": rep.done.cpus,
                "memory_mb": rep.done.memory_mb,
                "auto_sized": rep.auto_sized,
                "cached": rep.cached,
                "exit_code": rep.done.exit_code,
                "wall_ms": rep.wall_ms,
                "sample": rep.sample,
            }))?
        );
    } else {
        if let Some(stdout) = &rep.done.stdout
            && !stdout.is_empty()
        {
            print!("{stdout}");
        }
        if let Some(stderr) = &rep.done.stderr
            && !stderr.is_empty()
        {
            eprint!("{stderr}");
        }
    }
    let code = rep.done.exit_code.unwrap_or(1);
    if code != 0 {
        anyhow::bail!(
            "sandbox command on '{}' exited with code {code}",
            rep.backend
        );
    }
    Ok(())
}

fn format_rejections(rejections: &[(String, String)]) -> String {
    if rejections.is_empty() {
        "no eligible backend telemetry".to_owned()
    } else {
        rejections
            .iter()
            .map(|(b, r)| format!("{b}: {r}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn select_job_backend(
    backend_override: Option<&str>,
    backends_cfg: &BTreeMap<String, BackendConfig>,
    telemetry: &[fleet_core::scheduler::BackendTelemetry],
    scheduler: &SchedulerEngine,
    req: &PlacementRequest,
) -> Result<fleet_core::scheduler::PlacementDecision> {
    if let Some(explicit) = backend_override
        && !backends_cfg.contains_key(explicit)
    {
        anyhow::bail!("unknown backend '{explicit}'");
    }
    let decision = scheduler.place(telemetry, req);
    if decision.selected.is_none() {
        anyhow::bail!(
            "no backend admitted job ({})",
            format_rejections(&decision.rejections)
        );
    }
    Ok(decision)
}

#[allow(clippy::too_many_arguments)]
fn try_fast_cache_hit(
    store: &FleetStore,
    opts: &JobRunOpts,
    repo_name: &str,
    check_name: &str,
    effective_cache_key: Option<&str>,
    eff_cpus: u32,
    eff_mem_mb: u64,
    auto_sized: bool,
    started: std::time::Instant,
) -> Result<bool> {
    let Some(digest) = effective_cache_key else {
        return Ok(false);
    };
    let Some(hit) = store.get_check_cache(repo_name, check_name, digest)? else {
        return Ok(false);
    };
    let backend_label = format!("cache:{}", hit.backend);
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let synthetic = SandboxTaskRecord {
        id: opts
            .id
            .clone()
            .unwrap_or_else(|| format!("cache-{}", SystemClock.now_ms())),
        repo: repo_name.to_owned(),
        check_name: check_name.to_owned(),
        command: opts.command.clone(),
        cpus: eff_cpus,
        memory_mb: eff_mem_mb,
        state: SandboxTaskState::Succeeded,
        backend: Some(backend_label.clone()),
        sandbox_name: None,
        attempt: 0,
        exit_code: Some(0),
        stdout: Some(hit.stdout),
        stderr: Some(String::new()),
        created_at_ms: SystemClock.now_ms(),
        updated_at_ms: SystemClock.now_ms(),
        trace_id: fleet_core::state::resolve_trace_id(),
        rev: opts.rev.clone(),
        owner_pid: None,
    };
    emit_job_run_result(&JobRunReport {
        done: &synthetic,
        backend: &backend_label,
        auto_sized,
        cached: true,
        wall_ms,
        sample: None,
        json: opts.json,
    })?;
    Ok(true)
}

fn resolve_repo_name(opts: &JobRunOpts) -> String {
    if let Some(explicit) = opts
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return fleet_core::paths::canonical_repo_slug(explicit);
    }
    if let Some(wd) = opts
        .workdir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let expanded = fleet_core::paths::expand_tilde(wd);
        return fleet_job::source::resolve_canonical_repo_slug(&expanded, None);
    }
    if let Ok(cwd) = std::env::current_dir() {
        return fleet_job::source::resolve_canonical_repo_slug(&cwd, None);
    }
    "repo".to_owned()
}

pub(crate) fn build_sandbox_provider(chosen_cfg: &BackendConfig) -> Box<dyn SandboxProvider> {
    match &chosen_cfg.ssh {
        Some(ssh_host) => Box::new(SshDirSandboxProvider::new(
            ssh_host.clone(),
            ssh_control_dir(),
        )),
        None => Box::new(LocalDirSandboxProvider::new(
            default_state_dir().join("sandboxes"),
        )),
    }
}

fn interactive_placement_request(
    cpus: u32,
    memory_mb: u64,
    base_key: Option<String>,
    required_capabilities: BTreeSet<String>,
    pinned_backend: Option<String>,
) -> PlacementRequest {
    PlacementRequest {
        cpus,
        memory_mb,
        base_key,
        required_capabilities,
        priority: Priority::Interactive,
        queued_secs: 0,
        pinned_backend,
    }
}

pub(crate) fn is_local_only_workdir(
    workdir: &str,
    home_dir: Option<&Path>,
    cwd: Option<&Path>,
    local_only_paths: &[String],
) -> bool {
    let trimmed = workdir.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("~/.cache/") || trimmed == "~/.cache" {
        return false;
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        home_dir.map_or_else(|| PathBuf::from(trimmed), |h| h.join(rest))
    } else if trimmed == "~" {
        home_dir.map_or_else(|| PathBuf::from(trimmed), Path::to_path_buf)
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_relative() {
            cwd.map_or(p, |c| c.join(trimmed))
        } else {
            p
        }
    };
    let resolved = std::fs::canonicalize(&expanded).unwrap_or(expanded);
    let as_str = resolved.to_string_lossy();
    if as_str.contains("/.cache/") || as_str.ends_with("/.cache") {
        return false;
    }
    if as_str.contains("/.worktrees/") || as_str.ends_with("/.worktrees") {
        return true;
    }
    for raw_prefix in local_only_paths {
        let p = raw_prefix.trim();
        if p.is_empty() {
            continue;
        }
        let expanded_prefix = if let Some(rest) = p.strip_prefix("~/") {
            match home_dir {
                Some(h) => h.join(rest),
                None => continue,
            }
        } else if p == "~" {
            match home_dir {
                Some(h) => h.to_path_buf(),
                None => continue,
            }
        } else {
            PathBuf::from(p)
        };
        let resolved_prefix = std::fs::canonicalize(&expanded_prefix).unwrap_or(expanded_prefix);
        if resolved.starts_with(&resolved_prefix) && resolved.exists() {
            return true;
        }
    }
    false
}

fn find_local_backend_name(backends_cfg: &BTreeMap<String, BackendConfig>) -> Option<String> {
    backends_cfg
        .iter()
        .find(|(_, b)| b.ssh.is_none() && b.enabled)
        .map(|(name, _)| name.clone())
}

pub(crate) fn resolve_job_backend_override(
    explicit_backend: Option<&str>,
    workdir: Option<&str>,
    backends_cfg: &BTreeMap<String, BackendConfig>,
    home_dir: Option<&Path>,
    cwd: Option<&Path>,
    local_only_paths: &[String],
) -> (Option<String>, Option<String>) {
    if let Some(explicit) = explicit_backend {
        return (Some(explicit.to_owned()), None);
    }
    let Some(wd) = workdir else {
        return (None, None);
    };
    if !is_local_only_workdir(wd, home_dir, cwd, local_only_paths) {
        return (None, None);
    }
    if let Some(name) = find_local_backend_name(backends_cfg) {
        let notice = format!(
            "local-only workdir detected; routing to {name} (use ~/.cache/... for remote hosts)"
        );
        return (Some(name), Some(notice));
    }
    (None, None)
}

fn validate_dry_run_workdir(
    workdir: Option<&str>,
    chosen_name: &str,
    chosen_cfg: &BackendConfig,
    backends_cfg: &BTreeMap<String, BackendConfig>,
    local_only_paths: &[String],
) -> Result<()> {
    let Some(wd) = workdir else {
        return Ok(());
    };
    let trimmed = wd.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--workdir must not be empty");
    }
    let home_dir = std::env::var("HOME").ok().map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    if chosen_cfg.ssh.is_none() {
        let expanded = fleet_core::paths::expand_tilde(trimmed);
        if !expanded.is_dir() {
            anyhow::bail!("local workdir does not exist: {}", expanded.display());
        }
    } else if is_local_only_workdir(
        trimmed,
        home_dir.as_deref(),
        cwd.as_deref(),
        local_only_paths,
    ) {
        let local_hint = find_local_backend_name(backends_cfg).map_or_else(
            || "--backend <local-backend>".to_owned(),
            |n| format!("--backend {n}"),
        );
        anyhow::bail!(
            "remote backend '{chosen_name}' cannot access local-only workdir '{trimmed}' (use a path present on remote nodes, e.g. ~/.cache/..., or pass {local_hint})"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_job_dry_run(
    opts: &JobRunOpts,
    repo_name: &str,
    check_name: &str,
    chosen_name: &str,
    decision: &fleet_core::scheduler::PlacementDecision,
    git_spec: Option<&GitMirrorSpec>,
    effective_cache_key: Option<&str>,
    eff_cpus: u32,
    eff_mem_mb: u64,
    auto_sized: bool,
) -> Result<()> {
    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dry_run": true,
                "repo": repo_name,
                "check": check_name,
                "selected_backend": chosen_name,
                "score": decision.score,
                "warm_base_hit": decision.warm_base_hit,
                "cpus": eff_cpus,
                "memory_mb": eff_mem_mb,
                "auto_sized": auto_sized,
                "required_capabilities": opts.capabilities,
                "workdir": opts.workdir,
                "git_mirror": git_spec.map(|g| g.mirror_path.display().to_string()),
                "rev": git_spec.map(|g| g.head_sha.as_str()),
                "tree_sha": git_spec.map(|g| g.tree_sha.as_str()),
                "git_base": git_spec.and_then(|g| g.base_sha.as_deref()),
                "cache_key": effective_cache_key,
                "command": opts.command,
                "rejections": decision.rejections,
            }))?
        );
    } else {
        let caps_list: Vec<&str> = opts.capabilities.iter().map(String::as_str).collect();
        let source_desc = git_spec.map_or_else(
            || opts.workdir.as_deref().unwrap_or(".").to_owned(),
            |g| format!("git:{}@{}", g.repo_slug, &g.head_sha[..12]),
        );
        println!(
            "DRY-RUN selected={chosen_name} score={:.2} cpus={eff_cpus} memory_mb={eff_mem_mb} caps=[{}] workdir={source_desc} cmd={}",
            decision.score.unwrap_or(0.0),
            caps_list.join(","),
            opts.command.join(" "),
        );
    }
    Ok(())
}

const SANDBOX_HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// RAII background heartbeat that refreshes `sandbox_tasks.updated_at_ms` while a foreground
/// `fleet job run` supervises its sandbox execution, preventing false `stalled` watch wakes on
/// healthy long-running builds. Stops immediately on drop.
struct SandboxHeartbeatGuard {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SandboxHeartbeatGuard {
    fn start(db_path: PathBuf, task_id: String) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = std::sync::Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name(format!("fleet-hb-{task_id}"))
            .spawn(move || {
                let mut elapsed_secs = 0_u64;
                while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(1));
                    if stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    elapsed_secs = elapsed_secs.saturating_add(1);
                    if elapsed_secs >= SANDBOX_HEARTBEAT_INTERVAL_SECS {
                        elapsed_secs = 0;
                        if let Ok(mut hb_store) = FleetStore::open(&db_path) {
                            let _ = hb_store.heartbeat_sandbox_task(&task_id, SystemClock.now_ms());
                        }
                    }
                }
            })
            .ok();
        Self { stop, handle }
    }
}

impl Drop for SandboxHeartbeatGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Copy-back plan for `job.toml` `[outputs].paths`: remote jobs stage into
/// `~/.cache/fleet-git/<repo>/outputs/<job id>` and rsync back; local jobs copy straight into
/// the caller folder (`<repo>/.fleet-outputs/<job id>`).
struct JobOutputsPlan {
    job_id: String,
    dest: PathBuf,
    local: OutputsCopy,
    remote: OutputsCopy,
}

impl JobOutputsPlan {
    fn new(spec: &GitMirrorSpec, job_id: &str) -> Option<Self> {
        let patterns = load_job_output_patterns(spec)
            .inspect_err(|err| eprintln!("fleet: job outputs ignored: {err}"))
            .unwrap_or_default();
        if patterns.is_empty() {
            return None;
        }
        let dest = resolve_local_outputs_dir(spec, &default_state_dir().join("outputs"), job_id);
        if let Err(err) = prepare_local_outputs_parent(&dest) {
            eprintln!("fleet: job outputs disabled: {}: {err}", dest.display());
            return None;
        }
        let remote_dest = format!(
            "\"$HOME\"/{}",
            shell_quote(&remote_outputs_stage_rel(&spec.repo_slug, job_id))
        );
        Some(Self {
            job_id: job_id.to_owned(),
            local: OutputsCopy {
                patterns: patterns.clone(),
                dest_expr: shell_quote(&dest.to_string_lossy()),
            },
            remote: OutputsCopy {
                patterns,
                dest_expr: remote_dest,
            },
            dest,
        })
    }

    /// Brings outputs to `self.dest` and prints one stderr line naming the folder.
    fn deliver(&self, ssh_host: Option<&str>, spec: &GitMirrorSpec, timeout: Duration) {
        if let Some(host) = ssh_host
            && let Err(err) = fetch_remote_outputs(
                host,
                &ssh_control_dir(),
                &spec.repo_slug,
                &self.job_id,
                &self.dest,
                timeout,
            )
        {
            eprintln!("fleet: job outputs not copied from {host}: {err}");
            return;
        }
        let files = count_files(&self.dest);
        if files == 0 {
            let _ = std::fs::remove_dir(&self.dest);
            eprintln!(
                "fleet: job outputs: none of [{}] exist",
                self.local.patterns.join(", ")
            );
        } else {
            eprintln!(
                "fleet: job outputs ({files} files) -> {}",
                self.dest.display()
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_reserved_job(
    store: &mut FleetStore,
    opts: JobRunOpts,
    repo_name: &str,
    check_name: &str,
    chosen_name: &str,
    chosen_cfg: &BackendConfig,
    mut reserved_task: SandboxTaskRecord,
    git_spec: Option<&GitMirrorSpec>,
    effective_cache_key: Option<&str>,
    scheduler: &SchedulerEngine,
    auto_sized: bool,
    started: std::time::Instant,
) -> Result<()> {
    let timeout = Duration::from_secs(opts.timeout_secs.max(1));
    let mut ephemeral_wt: Option<EphemeralWorktree> = None;
    let outputs = git_spec.and_then(|spec| JobOutputsPlan::new(spec, &reserved_task.id));
    let effective_workdir = if let Some(spec) = git_spec {
        let prep: Result<String> = if let Some(ssh_host) = chosen_cfg.ssh.as_deref() {
            let remote_state = sync_remote_git_mirror(spec, ssh_host, &ssh_control_dir(), timeout)?;
            reserved_task.command = build_remote_git_wrapper_command(
                spec,
                &reserved_task.command,
                opts.timeout_secs.clamp(30, 300),
                outputs.as_ref().map(|o| &o.remote),
            );
            Ok(remote_state)
        } else {
            let wt = EphemeralWorktree::create(
                spec,
                &default_state_dir().join("git-worktrees"),
                &reserved_task.id,
            )?;
            let wt_str = wt.path().to_string_lossy().into_owned();
            reserved_task.command = build_local_git_wrapper_command(
                spec,
                &reserved_task.command,
                outputs.as_ref().map(|o| &o.local),
            );
            ephemeral_wt = Some(wt);
            Ok(wt_str)
        };
        match prep {
            Ok(wd) => Some(wd),
            Err(err) => {
                reserved_task.state = SandboxTaskState::Failed;
                reserved_task.stderr = Some(err.to_string());
                reserved_task.updated_at_ms = SystemClock.now_ms();
                let _ = store.update_sandbox_task(&reserved_task);
                return Err(err);
            }
        }
    } else {
        opts.workdir
    };

    let provider = build_sandbox_provider(chosen_cfg);
    let engine = JobEngine::new(provider.as_ref(), scheduler, &SystemClock);
    let heartbeat = SandboxHeartbeatGuard::start(default_db_path(), reserved_task.id.clone());
    let done = engine.run_reserved_task(
        store,
        reserved_task,
        "local",
        effective_workdir,
        effective_cache_key,
        opts.base_key.as_deref(),
        timeout,
    )?;
    drop(heartbeat);
    drop(ephemeral_wt);
    if let (Some(plan), Some(spec)) = (outputs.as_ref(), git_spec) {
        plan.deliver(chosen_cfg.ssh.as_deref(), spec, timeout);
    }
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let latest_sample = store
        .recent_resource_samples(repo_name, check_name, 1)
        .ok()
        .and_then(|mut v| v.pop());
    let cached = done
        .backend
        .as_deref()
        .is_some_and(|b| b.starts_with("cache:"));

    emit_job_run_result(&JobRunReport {
        done: &done,
        backend: chosen_name,
        auto_sized,
        cached,
        wall_ms,
        sample: latest_sample.as_ref(),
        json: opts.json,
    })
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_job_run(opts: JobRunOpts) -> Result<()> {
    let started = std::time::Instant::now();
    let git_spec = resolve_optional_git_mirror(
        opts.git_mirror.as_deref(),
        opts.rev.as_deref(),
        opts.git_base.as_deref(),
        opts.workdir.as_deref(),
        opts.repo.as_deref(),
    )?;

    let cfg = load_config_or_default();
    let backends_cfg = configured_backends_or_local(&cfg);
    let repo_name = opts
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                git_spec
                    .as_ref()
                    .map_or_else(|| resolve_repo_name(&opts), |g| g.repo_slug.clone())
            },
            fleet_core::paths::canonical_repo_slug,
        );
    let check_name = opts.check.clone().unwrap_or_else(|| "adhoc".to_owned());
    let effective_cache_key = match (&git_spec, opts.check.is_some() || opts.cache_key.is_some()) {
        (Some(spec), true) => Some(derive_git_cache_key(
            opts.cache_key.as_deref(),
            spec,
            &opts.command,
        )),
        (Some(_), false) => None,
        (None, _) => opts.cache_key.clone(),
    };

    let requested_mem_mb = opts.memory_mb.mb();
    let max_backend_cpus = max_enabled_backend_cpus(&backends_cfg);
    let (eff_cpus, eff_mem_mb, auto_sized) =
        if opts.auto_size && (!opts.dry_run || default_db_path().exists()) {
            FleetStore::open(&default_db_path()).map_or((opts.cpus, requested_mem_mb, false), |s| {
                resolve_auto_size(
                    &s,
                    &repo_name,
                    &check_name,
                    opts.cpus,
                    requested_mem_mb,
                    opts.memory_mb.is_explicit(),
                    max_backend_cpus,
                )
            })
        } else {
            (opts.cpus, requested_mem_mb, false)
        };

    let snap = build_live_snapshot_with_max_age(&cfg, 3_000);
    let telemetry: Vec<_> = snap.nodes.into_iter().map(|n| n.telemetry).collect();
    let scheduler = SchedulerEngine::new(cfg.throughput.clone());
    let home_dir = std::env::var("HOME").ok().map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    let (effective_backend_override, guard_notice) = if git_spec.is_some() {
        (opts.backend_override.clone(), None)
    } else {
        resolve_job_backend_override(
            opts.backend_override.as_deref(),
            opts.workdir.as_deref(),
            &backends_cfg,
            home_dir.as_deref(),
            cwd.as_deref(),
            &cfg.throughput.local_only_paths,
        )
    };
    if let Some(notice) = guard_notice {
        eprintln!("{notice}");
    }
    let req = interactive_placement_request(
        eff_cpus,
        eff_mem_mb,
        opts.base_key.clone(),
        opts.capabilities.clone(),
        effective_backend_override.clone(),
    );

    if opts.dry_run {
        let decision = select_job_backend(
            effective_backend_override.as_deref(),
            &backends_cfg,
            &telemetry,
            &scheduler,
            &req,
        )?;
        let chosen_name = decision
            .selected
            .clone()
            .context("no backend admitted job")?;
        let chosen_cfg = backends_cfg
            .get(&chosen_name)
            .context("selected backend missing from config")?;
        if git_spec.is_none() {
            validate_dry_run_workdir(
                opts.workdir.as_deref(),
                &chosen_name,
                chosen_cfg,
                &backends_cfg,
                &cfg.throughput.local_only_paths,
            )?;
        }
        return emit_job_dry_run(
            &opts,
            &repo_name,
            &check_name,
            &chosen_name,
            &decision,
            git_spec.as_ref(),
            effective_cache_key.as_deref(),
            eff_cpus,
            eff_mem_mb,
            auto_sized,
        );
    }

    let mut store = FleetStore::open(&default_db_path())?;
    let effective_rev = git_spec
        .as_ref()
        .map(|g| g.head_sha.clone())
        .or_else(|| opts.rev.clone());
    if let Err(err) = fleet_job::check_stop_loss(
        &store,
        &repo_name,
        &check_name,
        effective_rev.as_deref(),
        1,
        opts.stop_loss.is_forced(),
    ) {
        if let fleet_job::JobEngineError::StopLossTriggered(diag) = &err
            && opts.json
        {
            println!("{}", serde_json::to_string_pretty(diag)?);
        }
        return Err(anyhow::Error::new(err));
    }
    if try_fast_cache_hit(
        &store,
        &opts,
        &repo_name,
        &check_name,
        effective_cache_key.as_deref(),
        eff_cpus,
        eff_mem_mb,
        auto_sized,
        started,
    )? {
        return Ok(());
    }

    // Atomically place and reserve a Starting slot inside a BEGIN IMMEDIATE transaction
    // so concurrent processes stripe cleanly across hosts and never oversubscribe max_jobs.
    let now_ms = SystemClock.now_ms();
    let trace_id = fleet_core::state::resolve_trace_id();
    let task_id = opts
        .id
        .clone()
        .unwrap_or_else(|| format!("run-{now_ms}-{}", std::process::id()));
    let propagated_command =
        prepend_job_env(&opts.command, Some(task_id.as_str()), trace_id.as_deref());
    let mut task = SandboxTaskRecord {
        id: task_id,
        repo: repo_name.clone(),
        check_name: check_name.clone(),
        command: propagated_command,
        cpus: eff_cpus,
        memory_mb: eff_mem_mb,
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
        rev: effective_rev,
        owner_pid: Some(std::process::id()),
    };
    let decision = store.reserve_sandbox_task(&mut task, &telemetry, |live_backends| {
        if let Some(pinned) = effective_backend_override.as_deref()
            && !backends_cfg.contains_key(pinned)
        {
            return fleet_core::scheduler::PlacementDecision {
                selected: None,
                score: None,
                warm_base_hit: false,
                rejections: vec![(pinned.to_owned(), "unknown backend".to_owned())],
            };
        }
        scheduler.place(live_backends, &req)
    })?;
    let Some(chosen_name) = decision.selected.clone() else {
        let reasons = decision
            .rejections
            .iter()
            .map(|(n, r)| format!("{n}: {r}"))
            .collect::<Vec<_>>()
            .join("; ");
        anyhow::bail!("no backend admitted job ({reasons})");
    };
    let chosen_cfg = backends_cfg
        .get(&chosen_name)
        .context("selected backend missing from config")?;
    if git_spec.is_none()
        && let Err(err) = validate_dry_run_workdir(
            opts.workdir.as_deref(),
            &chosen_name,
            chosen_cfg,
            &backends_cfg,
            &cfg.throughput.local_only_paths,
        )
    {
        task.state = SandboxTaskState::Failed;
        task.stderr = Some(err.to_string());
        task.updated_at_ms = SystemClock.now_ms();
        let _ = store.update_sandbox_task(&task);
        return Err(err);
    }

    execute_reserved_job(
        &mut store,
        opts,
        &repo_name,
        &check_name,
        &chosen_name,
        chosen_cfg,
        task,
        git_spec.as_ref(),
        effective_cache_key.as_deref(),
        &scheduler,
        auto_sized,
        started,
    )
}

pub(crate) fn cmd_sizing(repo_filter: Option<&str>, json: bool) -> Result<()> {
    let store = FleetStore::open(&default_db_path())?;
    let reports = collect_sizing_reports(&store, repo_filter);
    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
        return Ok(());
    }
    if reports.is_empty() {
        println!("No resource samples recorded yet.");
        return Ok(());
    }
    for r in &reports {
        let verdict_str = match &r.verdict {
            SizingVerdict::WellSized => "well-sized".to_owned(),
            SizingVerdict::InsufficientData => {
                format!("insufficient-data ({}/5 samples)", r.sample_count)
            }
            SizingVerdict::Oversized {
                recommended_memory_mb,
                recommended_cpus,
                reclaimable_memory_mb,
            } => format!(
                "OVERSIZED -> recommend {recommended_cpus}c/{recommended_memory_mb}MB (reclaim {reclaimable_memory_mb}MB)"
            ),
            SizingVerdict::Undersized {
                recommended_memory_mb,
                recommended_cpus,
                oom_events,
            } => format!(
                "UNDERSIZED (ooms={oom_events}) -> promote to {recommended_cpus}c/{recommended_memory_mb}MB"
            ),
        };
        println!(
            "{}/{} n={} cfg={}c/{}MB p50={}MB p95={}MB max={}MB p95_cpu={:.2} p50_dur={}s => {}",
            r.repo,
            r.check_name,
            r.sample_count,
            r.configured_cpus,
            r.configured_memory_mb,
            r.p50_memory_mb,
            r.p95_memory_mb,
            r.max_memory_mb,
            r.p95_cpus,
            r.p50_duration_secs,
            verdict_str,
        );
    }
    Ok(())
}

struct TaskHistorySummary {
    total: u64,
    succeeded: u64,
    failed: u64,
    waste_secs: u64,
    p50_dur: u64,
    p90_dur: u64,
    host_counts: BTreeMap<String, u64>,
}

fn summarize_task_history(tasks: &[SandboxTaskRecord]) -> TaskHistorySummary {
    let mut total = 0_u64;
    let mut succeeded = 0_u64;
    let mut failed = 0_u64;
    let mut waste_secs = 0_u64;
    let mut host_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut durations: Vec<u64> = Vec::new();
    for t in tasks {
        total += 1;
        if let Some(b) = &t.backend {
            *host_counts.entry(b.clone()).or_insert(0) += 1;
        }
        let dur_s = u64::try_from(t.updated_at_ms.saturating_sub(t.created_at_ms).max(0) / 1000)
            .unwrap_or(0);
        match t.state {
            SandboxTaskState::Succeeded => {
                succeeded += 1;
                durations.push(dur_s);
            }
            SandboxTaskState::Failed => {
                failed += 1;
                waste_secs = waste_secs.saturating_add(dur_s);
                durations.push(dur_s);
            }
            SandboxTaskState::Queued
            | SandboxTaskState::Starting
            | SandboxTaskState::Running
            | SandboxTaskState::Stopping
            | SandboxTaskState::Cancelled => {}
        }
    }
    durations.sort_unstable();
    let p50_dur = durations.get(durations.len() / 2).copied().unwrap_or(0);
    let p90_dur = durations
        .get(
            ((durations.len() * 90).div_ceil(100))
                .saturating_sub(1)
                .min(durations.len().saturating_sub(1)),
        )
        .copied()
        .unwrap_or(0);
    TaskHistorySummary {
        total,
        succeeded,
        failed,
        waste_secs,
        p50_dur,
        p90_dur,
        host_counts,
    }
}

pub(crate) fn cmd_throughput(json: bool) -> Result<()> {
    let cfg = load_config_or_default();
    let snap = build_live_snapshot_with_sizing(&cfg);
    let store = FleetStore::open(&default_db_path())?;
    let tasks = store.list_sandbox_tasks_metadata()?;
    let hist = summarize_task_history(&tasks);
    let reclaimable_mb: u64 = snap
        .sizing
        .iter()
        .map(|s| match s.verdict {
            SizingVerdict::Oversized {
                reclaimable_memory_mb,
                ..
            } => reclaimable_memory_mb,
            _ => 0,
        })
        .sum();
    let (cache_entries, cache_hits, cache_saved_ms) =
        store.check_cache_stats().unwrap_or((0, 0, 0));
    let near_oom_profiles: Vec<String> = snap
        .sizing
        .iter()
        .filter(|s| {
            s.configured_memory_mb > 0
                && (s.sample_count >= 5 || s.oom_events > 0)
                && s.p95_memory_mb.saturating_mul(100) >= s.configured_memory_mb.saturating_mul(85)
        })
        .map(|s| {
            format!(
                "{}/{} (p95={}MB / cfg={}MB)",
                s.repo, s.check_name, s.p95_memory_mb, s.configured_memory_mb
            )
        })
        .collect();

    if json {
        let trace_ids: Vec<String> = tasks
            .iter()
            .rev()
            .filter_map(|t| t.trace_id.clone())
            .take(20)
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "trace_id": fleet_core::state::resolve_trace_id(),
                "summary": snap.summary,
                "tasks": {
                    "total": hist.total,
                    "succeeded": hist.succeeded,
                    "failed": hist.failed,
                    "waste_secs": hist.waste_secs,
                    "p50_duration_secs": hist.p50_dur,
                    "p90_duration_secs": hist.p90_dur,
                    "by_backend": hist.host_counts,
                    "recent_trace_ids": trace_ids,
                },
                "check_cache": {
                    "entries": cache_entries,
                    "hits": cache_hits,
                    "saved_ms": cache_saved_ms,
                },
                "near_oom_profiles": near_oom_profiles,
                "reclaimable_memory_mb": reclaimable_mb,
                "sizing": snap.sizing,
                "rebalance_actions": snap.rebalance_actions,
                "nodes": snap.nodes,
            }))?
        );
        return Ok(());
    }

    print_snapshot(&snap, false)?;
    println!(
        "Tasks: total={} succeeded={} failed={} waste={}s p50={}s p90={}s",
        hist.total, hist.succeeded, hist.failed, hist.waste_secs, hist.p50_dur, hist.p90_dur
    );
    if cache_entries > 0 || cache_hits > 0 {
        println!("Check cache: entries={cache_entries} hits={cache_hits} saved={cache_saved_ms}ms");
    }
    if !near_oom_profiles.is_empty() {
        println!(
            "Near-OOM risk (>=85% RAM): {}",
            near_oom_profiles.join(", ")
        );
    }
    if !hist.host_counts.is_empty() {
        let shares: Vec<String> = hist
            .host_counts
            .iter()
            .map(|(h, c)| format!("{h}={c}"))
            .collect();
        println!("Placement distribution: {}", shares.join(" "));
    }
    if reclaimable_mb > 0 {
        println!("Auto-sizing reclaimable RAM across profiles: {reclaimable_mb} MB");
    }
    for action in &snap.rebalance_actions {
        println!("  rebalance: {action:?}");
    }
    Ok(())
}

pub(crate) fn cmd_measure(command: &[String]) -> Result<()> {
    let argv: Vec<&str> = command.iter().map(String::as_str).collect();
    let timeout_secs = std::env::var("FLEET_MEASURE_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .unwrap_or(3600);
    let out = Transport::Local.run(&argv, None, None, Duration::from_secs(timeout_secs))?;
    if !out.stdout.is_empty() {
        print!("{}", out.stdout);
    }
    if !out.stderr.is_empty() {
        eprint!("{}", out.stderr);
        if !out.stderr.ends_with('\n') {
            eprintln!();
        }
    }
    eprintln!(
        "__FLEET_METRICS__={}",
        serde_json::json!({
            "peak_memory_mb": out.peak_memory_mb,
            "peak_cpus": out.peak_cpus,
            "duration_ms": out.duration_ms,
        })
    );
    std::process::exit(out.code);
}

pub(crate) fn cmd_job_ls(json: bool) -> Result<()> {
    let store = FleetStore::open(&default_db_path())?;
    let tasks = store.list_sandbox_tasks_metadata()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&tasks)?);
    } else {
        for t in &tasks {
            println!(
                "{}\t{:?}\tattempt={}\tbackend={}\texit={}",
                t.id,
                t.state,
                t.attempt,
                t.backend.as_deref().unwrap_or("-"),
                t.exit_code
                    .map_or_else(|| "-".to_owned(), |c| c.to_string()),
            );
        }
    }
    Ok(())
}

pub(crate) fn reconcile_orphan_sessions(host: &dyn SessionHost) -> usize {
    match host.attach_orphans(None) {
        Ok(repaired) => {
            for s in &repaired {
                println!(
                    "Auto-attached orphan session {} (parent={}) -> space={} tab={} name={}",
                    s.id,
                    s.parent_id.as_deref().unwrap_or("-"),
                    s.workspace_id().unwrap_or("-"),
                    s.tab_id().unwrap_or("-"),
                    if s.label.is_empty() { "-" } else { &s.label },
                );
            }
            repaired.len()
        }
        Err(err) => {
            eprintln!("fleet serve: orphan reconciliation warning: {err}");
            0
        }
    }
}

const ZOMBIE_REAP_MIN_AGE_MS: i64 = 60_000;

/// Closed liveness state of an active sandbox task evaluated before any destructive reap.
/// Never relies on `ps` cmdline substring grepping (which breaks on `exec` and local scopes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SandboxLivenessProbe {
    /// The local `fleet job run` owner PID recorded in SQLite is still alive.
    OwnerAlive { pid: u32 },
    /// The local `fleet job run` owner PID exited before marking the task terminal.
    OwnerDead { pid: u32 },
    /// Legacy row without `owner_pid`, whose `.sandbox-pid` file points to a live process.
    LegacyPidAlive { pid: u32 },
    /// Legacy row without `owner_pid`, whose `.sandbox-pid` file points to a dead process.
    LegacyPidDead { pid: u32 },
    /// Liveness could not be confirmed (missing `.sandbox-pid` or unreachable host); fail safe.
    Indeterminate,
}

impl SandboxLivenessProbe {
    fn reap_reason(self, backend_name: &str) -> Option<String> {
        match self {
            Self::OwnerDead { pid } => Some(format!(
                "reaped: sandbox process exited or lost on backend {backend_name} (owner pid {pid} exited)"
            )),
            Self::LegacyPidDead { pid } => Some(format!(
                "reaped: sandbox process exited or lost on backend {backend_name} (sandbox pid {pid} exited)"
            )),
            Self::OwnerAlive { .. } | Self::LegacyPidAlive { .. } | Self::Indeterminate => None,
        }
    }
}

fn probe_legacy_sandbox_pid<F>(
    backend_cfg: &BackendConfig,
    sandbox_name: &str,
    state_dir: &Path,
    control_dir: &Path,
    is_local_alive: &F,
) -> SandboxLivenessProbe
where
    F: Fn(u32) -> bool,
{
    if let Some(ssh_host) = backend_cfg.ssh.as_deref() {
        let transport = Transport::Ssh {
            host: ssh_host.to_owned(),
            control_dir: control_dir.to_path_buf(),
            extra_opts: Vec::new(),
        };
        let cmd = format!(
            "pf=\"$HOME/.local/state/fleet/sandboxes/{sandbox_name}/.sandbox-pid\"; \
             if [ ! -f \"$pf\" ]; then echo UNKNOWN; exit 0; fi; \
             p=$(cat \"$pf\" 2>/dev/null | tr -dc '0-9'); \
             if [ -z \"$p\" ]; then echo UNKNOWN; exit 0; fi; \
             if kill -0 \"$p\" 2>/dev/null; then echo \"ALIVE $p\"; else echo \"DEAD $p\"; fi"
        );
        let Ok(out) = transport.run(&["sh", "-c", &cmd], None, None, Duration::from_secs(6)) else {
            return SandboxLivenessProbe::Indeterminate;
        };
        if out.code != 0 {
            return SandboxLivenessProbe::Indeterminate;
        }
        let mut parts = out.stdout.split_whitespace();
        match (
            parts.next(),
            parts.next().and_then(|p| p.parse::<u32>().ok()),
        ) {
            (Some("ALIVE"), Some(pid)) => SandboxLivenessProbe::LegacyPidAlive { pid },
            (Some("DEAD"), Some(pid)) => SandboxLivenessProbe::LegacyPidDead { pid },
            _ => SandboxLivenessProbe::Indeterminate,
        }
    } else {
        let pid_path = state_dir
            .join("sandboxes")
            .join(sandbox_name)
            .join(".sandbox-pid");
        let Ok(raw) = std::fs::read_to_string(pid_path) else {
            return SandboxLivenessProbe::Indeterminate;
        };
        let Ok(pid) = raw.trim().parse::<u32>() else {
            return SandboxLivenessProbe::Indeterminate;
        };
        if is_local_alive(pid) {
            SandboxLivenessProbe::LegacyPidAlive { pid }
        } else {
            SandboxLivenessProbe::LegacyPidDead { pid }
        }
    }
}

fn evaluate_sandbox_liveness<F>(
    task: &SandboxTaskRecord,
    backend_cfg: &BackendConfig,
    sandbox_name: &str,
    state_dir: &Path,
    control_dir: &Path,
    is_local_alive: &F,
) -> SandboxLivenessProbe
where
    F: Fn(u32) -> bool,
{
    if let Some(pid) = task.owner_pid {
        return if is_local_alive(pid) {
            SandboxLivenessProbe::OwnerAlive { pid }
        } else {
            SandboxLivenessProbe::OwnerDead { pid }
        };
    }
    probe_legacy_sandbox_pid(
        backend_cfg,
        sandbox_name,
        state_dir,
        control_dir,
        is_local_alive,
    )
}

fn cleanup_sandbox_dir(
    backend_cfg: &BackendConfig,
    sandbox_name: &str,
    state_dir: &Path,
    control_dir: &Path,
) {
    if sandbox_name.is_empty()
        || !sandbox_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return;
    }
    if let Some(ssh_host) = backend_cfg.ssh.as_deref() {
        let transport = Transport::Ssh {
            host: ssh_host.to_owned(),
            control_dir: control_dir.to_path_buf(),
            extra_opts: Vec::new(),
        };
        let cmd = format!(
            "dir=\"$HOME/.local/state/fleet/sandboxes/{sandbox_name}\"; \
             if [ -f \"$dir/.sandbox-pid\" ]; then \
               p=$(cat \"$dir/.sandbox-pid\" 2>/dev/null | tr -dc '0-9'); \
               [ -n \"$p\" ] && kill -TERM -- -\"$p\" \"$p\" 2>/dev/null || true; \
             fi; \
             rm -rf \"$dir\""
        );
        let _ = transport.run(&["sh", "-c", &cmd], None, None, Duration::from_secs(6));
    } else {
        let _ = std::fs::remove_dir_all(state_dir.join("sandboxes").join(sandbox_name));
    }
}

pub(crate) fn reap_dead_running_tasks(
    cfg: &FleetConfig,
    store: &mut FleetStore,
    state_dir: &Path,
    control_dir: &Path,
    min_age_ms: i64,
) -> Result<Vec<String>> {
    reap_dead_running_tasks_with_pid_check(
        cfg,
        store,
        state_dir,
        control_dir,
        min_age_ms,
        fleet_store::is_local_pid_alive,
    )
}

pub(crate) fn reap_dead_running_tasks_with_pid_check<F>(
    cfg: &FleetConfig,
    store: &mut FleetStore,
    state_dir: &Path,
    control_dir: &Path,
    min_age_ms: i64,
    is_local_alive: F,
) -> Result<Vec<String>>
where
    F: Fn(u32) -> bool,
{
    let now_ms = SystemClock.now_ms();
    let backends_cfg = configured_backends_or_local(cfg);
    let tasks = store.list_active_sandbox_tasks()?;
    let mut reaped = Vec::new();
    for mut task in tasks {
        if !matches!(
            task.state,
            SandboxTaskState::Starting | SandboxTaskState::Running | SandboxTaskState::Stopping
        ) {
            continue;
        }
        if now_ms.saturating_sub(task.updated_at_ms) < min_age_ms {
            continue;
        }
        let Some(backend_name) = task.backend.clone() else {
            continue;
        };
        let Some(target_cfg) = backends_cfg.get(&backend_name) else {
            continue;
        };
        let sandbox_name = task
            .sandbox_name
            .clone()
            .unwrap_or_else(|| format!("job-{}-a{}", task.id, task.attempt.max(1)));
        let liveness = evaluate_sandbox_liveness(
            &task,
            target_cfg,
            &sandbox_name,
            state_dir,
            control_dir,
            &is_local_alive,
        );
        if let Some(reason) = liveness.reap_reason(&backend_name) {
            cleanup_sandbox_dir(target_cfg, &sandbox_name, state_dir, control_dir);
            task.state = SandboxTaskState::Failed;
            task.stderr = Some(reason);
            task.updated_at_ms = now_ms;
            store.update_sandbox_task(&task)?;
            reaped.push(task.id);
        }
    }
    Ok(reaped)
}

const STORAGE_GC_INTERVAL_MS: i64 = 60 * 60 * 1000;

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_serve(interval_secs: u64, max_ticks: Option<u64>) -> Result<()> {
    let cfg = load_config_or_default();
    let state_dir = default_state_dir();
    let control_dir = ssh_control_dir();
    let host = build_persistent_session_host(&cfg)?;
    let mut watch_engine = WatchEngine::new(&SystemWatchProbe, host.as_ref(), &SystemClock);
    let mut child_wake = ChildWakeWatcher::default();
    let mut session_health = SessionHealthWatcher::new();
    let alert_sink = SystemAlertSink;
    let mut store = FleetStore::open(&default_db_path())?;
    let mut last_gc_ms = 0_i64;
    if store.needs_blob_migration().unwrap_or(false) {
        let now_ms = SystemClock.now_ms();
        match store.migrate_inline_blobs(now_ms, fleet_store::DEFAULT_BLOB_TTL_MS, false) {
            Ok(rep) => {
                println!(
                    "Migrated fleet.db blobs: pruned_adhoc_cache={} externalized_cache={} externalized_tasks={}",
                    rep.pruned_adhoc_cache_rows,
                    rep.externalized_cache_rows,
                    rep.externalized_task_rows
                );
                last_gc_ms = now_ms;
            }
            Err(err) => {
                eprintln!("fleet serve: blob migration warning: {err}");
            }
        }
    }
    let mut ticks = 0_u64;
    loop {
        let now_ms = SystemClock.now_ms();
        let _ = reconcile_orphan_sessions(host.as_ref());
        match fleet_dispatch::job_reaper::reap_dead_session_jobs(
            &mut store,
            host.as_ref(),
            now_ms,
            fleet_dispatch::job_reaper::DEFAULT_JOB_REAP_GRACE_MS,
        ) {
            Ok(reaped) if !reaped.is_empty() => {
                let ids: Vec<&str> = reaped.iter().map(|r| r.job_id.as_str()).collect();
                println!("Reaped dead-session jobs: {}", ids.join(", "));
            }
            Err(err) => {
                eprintln!("fleet serve: job reaper warning: {err}");
            }
            Ok(_) => {}
        }
        if now_ms.saturating_sub(last_gc_ms) >= STORAGE_GC_INTERVAL_MS {
            match store.prune_expired_storage(now_ms, fleet_store::DEFAULT_BLOB_TTL_MS) {
                Ok(rep)
                    if rep.pruned_cache_rows > 0
                        || rep.cleared_task_blobs > 0
                        || rep.swept_blobs.removed_files > 0 =>
                {
                    println!(
                        "Pruned expired storage: cache_rows={} task_blobs={} swept_files={}",
                        rep.pruned_cache_rows,
                        rep.cleared_task_blobs,
                        rep.swept_blobs.removed_files
                    );
                }
                Err(err) => {
                    eprintln!("fleet serve: storage gc warning: {err}");
                }
                Ok(_) => {}
            }
            last_gc_ms = now_ms;
        }
        match session_health.poll_once(host.as_ref(), &alert_sink) {
            Ok(events) => {
                for ev in events {
                    if ev.alert_emitted {
                        eprintln!(
                            "SessionHealth {} ({}) fatal error: {} -> {}",
                            ev.session_id, ev.label, ev.kind, ev.excerpt
                        );
                    }
                }
            }
            Err(err) => {
                eprintln!("fleet serve: session-health warning: {err}");
            }
        }
        match reap_dead_running_tasks(
            &cfg,
            &mut store,
            &state_dir,
            &control_dir,
            ZOMBIE_REAP_MIN_AGE_MS,
        ) {
            Ok(reaped) if !reaped.is_empty() => {
                println!("Reaped dead sandbox tasks: {}", reaped.join(", "));
            }
            Err(err) => {
                eprintln!("fleet serve: zombie reaper warning: {err}");
            }
            Ok(_) => {}
        }
        match store.reap_stale_leases(SystemClock.now_ms(), fleet_store::is_local_pid_alive) {
            Ok(reaped) if !reaped.is_empty() => {
                println!("Reaped stale leases: {}", reaped.join(", "));
            }
            Err(err) => {
                eprintln!("fleet serve: lease reaper warning: {err}");
            }
            Ok(_) => {}
        }
        for ev in watch_engine.poll_once(&mut store)? {
            println!(
                "Watch {} -> {} (session={} notice={} label_cleared={})",
                ev.watch_id, ev.state, ev.session_id, ev.notice, ev.label_cleared
            );
        }
        match child_wake.poll_once(host.as_ref(), SystemClock.now_ms()) {
            Ok(wakes) => {
                for ev in wakes {
                    println!(
                        "ChildWake {} ({}) [{}] -> parent={} turn={}",
                        ev.child_id,
                        ev.child_label,
                        ev.reason.as_str(),
                        ev.parent_id,
                        ev.child_turn
                    );
                }
            }
            Err(err) => {
                eprintln!("fleet serve: child-wake warning: {err}");
            }
        }
        // Keep telemetry cache warm for CLI routing/top calls without hijacking CLI-owned jobs.
        let _ = build_live_snapshot(&cfg);
        ticks += 1;
        if max_ticks.is_some_and(|limit| ticks >= limit) {
            break;
        }
        std::thread::sleep(Duration::from_secs(interval_secs.max(1)));
    }
    Ok(())
}

pub(crate) fn print_snapshot(snap: &fleet_scheduler::FleetSnapshot, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(snap)?);
    } else {
        println!(
            "flow={} bottleneck={:?} backends={}/{} queued={} stuck={}",
            snap.summary.flow_score,
            snap.summary.bottleneck,
            snap.summary.online_backends,
            snap.summary.total_backends,
            snap.summary.queued_jobs,
            snap.summary.stuck_jobs,
        );
        for node in &snap.nodes {
            println!(
                "  {} [{:?}{}] cpu={:.1}% avail={}MB disk={}GB psi(c={:.1}% m={:.1}% io={:.1}%) rtt={}ms temp={}",
                node.telemetry.name,
                node.health,
                if node.telemetry.is_draining() {
                    ",DRAINING"
                } else {
                    ""
                },
                node.telemetry.cpu_pct,
                node.telemetry.available_memory_mb,
                node.telemetry.disk_free_mb / 1024,
                node.telemetry.cpu_pressure,
                node.telemetry.memory_pressure,
                node.telemetry.io_pressure,
                node.telemetry.ssh_rtt_ms.unwrap_or(0),
                node.telemetry.temp_c.map_or_else(
                    || "-".to_owned(),
                    |t| {
                        node.telemetry
                            .temp_crit_c
                            .map_or_else(|| format!("{t:.0}C"), |crit| format!("{t:.0}/{crit:.0}C"))
                    }
                ),
            );
        }
        if !snap.rebalance_actions.is_empty() {
            println!("Rebalance actions: {}", snap.rebalance_actions.len());
        }
    }
    Ok(())
}

const RUNNER_UNITS: [&str; 3] = [
    "github-runners-light.service",
    "github-runners-med.service",
    "github-runners.service",
];

const LEGACY_RUNNER_UNITS: [&str; 3] = [
    "job-github-runners-light.service",
    "job-github-runners-med.service",
    "job-github-runners.service",
];

fn probe_systemd_user_unit(unit: &str) -> String {
    match Command::new("systemctl")
        .args(["--user", "is-active", unit])
        .output()
    {
        Ok(out) => {
            let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if state.is_empty() {
                "unknown".to_owned()
            } else {
                state
            }
        }
        Err(_) => "unavailable".to_owned(),
    }
}

pub(crate) fn evaluate_github_runners(
    gh_actions_exists: bool,
    unit_files_present: bool,
    unit_states: &BTreeMap<String, String>,
) -> serde_json::Value {
    let runner_host = gh_actions_exists || unit_files_present;
    let healthy = !runner_host
        || RUNNER_UNITS
            .iter()
            .all(|unit| unit_states.get(*unit).map(String::as_str) == Some("active"));
    serde_json::json!({
        "runner_host": runner_host,
        "healthy": healthy,
        "units": unit_states,
    })
}

pub(crate) fn probe_github_runners() -> serde_json::Value {
    let home = std::env::var("HOME").map_or_else(|_| PathBuf::from("."), PathBuf::from);
    let gh_actions_exists = home.join(".config/gh-actions").is_dir();
    let user_units_dir = home.join(".config/systemd/user");
    let unit_files_present = RUNNER_UNITS
        .iter()
        .chain(LEGACY_RUNNER_UNITS.iter())
        .any(|unit| user_units_dir.join(unit).exists());
    let mut unit_states = BTreeMap::new();
    for unit in RUNNER_UNITS {
        unit_states.insert((*unit).to_owned(), probe_systemd_user_unit(unit));
    }
    evaluate_github_runners(gh_actions_exists, unit_files_present, &unit_states)
}

pub(crate) fn evaluate_daemon_topology(
    fleet_service_state: &str,
    db_exists: bool,
    active_watches: usize,
    queued_tasks: usize,
    db_path: &Path,
) -> serde_json::Value {
    let daemon_active = fleet_service_state == "active";
    let (healthy, status, warning) = if daemon_active {
        (true, "ok", None)
    } else if active_watches > 0 || queued_tasks > 0 {
        (
            false,
            "unwatched_work",
            Some(format!(
                "local {} has {active_watches} active watch(es) and {queued_tasks} queued task(s), but fleet.service is '{fleet_service_state}'; start fleet.service or run `fleet serve`",
                db_path.display()
            )),
        )
    } else if db_exists {
        (
            false,
            "no_local_daemon",
            Some(format!(
                "local {} exists while fleet.service is '{fleet_service_state}'; local watches and queued tasks will not be processed automatically without an active daemon",
                db_path.display()
            )),
        )
    } else {
        (true, "idle_client", None)
    };
    serde_json::json!({
        "fleet_service_state": fleet_service_state,
        "daemon_active": daemon_active,
        "db_path": db_path,
        "db_exists": db_exists,
        "active_watches": active_watches,
        "queued_tasks": queued_tasks,
        "status": status,
        "healthy": healthy,
        "warning": warning,
    })
}

pub(crate) fn probe_daemon_topology() -> serde_json::Value {
    let service_state = probe_systemd_user_unit("fleet.service");
    let db_path = default_db_path();
    let db_exists = db_path.is_file();
    let (active_watches, queued_tasks) = if db_exists {
        match FleetStore::open(&db_path) {
            Ok(store) => {
                let watches = store.list_watches(true).map_or(0, |v| v.len());
                let queued = store.count_queued_sandbox_tasks().unwrap_or(0);
                (watches, queued)
            }
            Err(_) => (0, 0),
        }
    } else {
        (0, 0)
    };
    evaluate_daemon_topology(
        &service_state,
        db_exists,
        active_watches,
        queued_tasks,
        &db_path,
    )
}

fn probe_orphaned_msb_vms(github_runners: &serde_json::Value) -> serde_json::Value {
    let runner_host = github_runners["runner_host"].as_bool().unwrap_or(false);
    let mut vms = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(bytes) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let cmd = String::from_utf8_lossy(&bytes).replace('\0', " ");
            if cmd.contains("msb machine") {
                vms.push(cmd.trim().to_owned());
            }
        }
    }
    let orphaned = if runner_host { Vec::new() } else { vms };
    serde_json::json!({
        "healthy": orphaned.is_empty(),
        "orphaned_count": orphaned.len(),
        "orphaned_vms": orphaned,
    })
}

#[allow(clippy::too_many_lines)]
fn probe_entitlements_report(cfg: &FleetConfig) -> serde_json::Value {
    let probe = SystemEntitlementProbe::from_env();
    let now_ms = SystemClock.now_ms();
    let mut accounts_json = Vec::new();
    let mut warnings = Vec::new();
    let mut identity_owners: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let mut probed_accounts: Vec<(
        String,
        String,
        bool,
        fleet_core::entitlement::ClientEntitlementSnapshot,
    )> = Vec::new();
    for (acct_name, acct_cfg) in &cfg.workers.accounts {
        let client_id = acct_cfg.client.client_id();
        let snap = probe.probe_account(client_id, acct_name, acct_cfg, now_ms);
        if let Some(ref ident) = snap.account_identity {
            identity_owners
                .entry(ident.clone())
                .or_default()
                .push(acct_name.clone());
        }
        probed_accounts.push((
            acct_name.clone(),
            client_id.to_owned(),
            acct_cfg.enabled,
            snap,
        ));
    }

    let candidates: Vec<_> = probed_accounts
        .iter()
        .map(|(_, _, _, snap)| fleet_core::entitlement::LaunchCandidate {
            snapshot: snap.clone(),
            resolved_model: None,
            resolved_effort: None,
        })
        .collect();
    let reconciled = fleet_core::entitlement::reconcile_shared_identities(&candidates);

    for ((acct_name, client_id, enabled, _), cand) in probed_accounts.into_iter().zip(reconciled) {
        let snap = cand.snapshot;
        let eligibility = evaluate_entitlement(&snap, None, &ApiOptIn::Disallowed);
        if enabled
            && snap.billing != fleet_core::config::BillingMode::ApiKey
            && let AccountEligibility::Blocked { ref reason } = eligibility
        {
            warnings.push(format!("account '{acct_name}' ({client_id}): {reason}"));
        }
        accounts_json.push(serde_json::json!({
            "account": acct_name,
            "client": client_id,
            "home": snap.home,
            "billing": snap.billing,
            "plan": snap.plan,
            "credentials": snap.credential_state,
            "quota": snap.quota,
            "default_model": snap.default_model,
            "eligibility": eligibility,
        }));
    }

    for (ident, owners) in &identity_owners {
        if owners.len() > 1 {
            warnings.push(format!(
                "duplicate provider identity '{ident}' shared by accounts: {}",
                owners.join(", ")
            ));
        }
    }

    let mut clients_json = Vec::new();
    for (client_id, client_kind) in doctor_client_kinds() {
        let snap = probe.probe_default_client(client_id, client_kind, now_ms);
        let (child_model, _) = crate::session::load_child_default(
            client_id,
            cfg.workers.child_defaults_path.as_deref(),
        );
        let default_elig = evaluate_entitlement(&snap, None, &ApiOptIn::Disallowed);
        let child_elig = child_model
            .as_deref()
            .map(|m| evaluate_entitlement(&snap, Some(m), &ApiOptIn::Disallowed));

        let mut class_issues = Vec::new();
        for (class_name, rule) in &cfg.workers.classes {
            if let Some(pin) = rule.picks.get(client_id)
                && !pin.model.trim().is_empty()
                && let AccountEligibility::Blocked { reason } =
                    evaluate_entitlement(&snap, Some(&pin.model), &ApiOptIn::Disallowed)
            {
                class_issues.push(format!(
                    "class '{class_name}' model '{}': {reason}",
                    pin.model
                ));
            }
        }
        if !class_issues.is_empty() {
            warnings.push(format!(
                "default client '{client_id}': {}",
                class_issues.join("; ")
            ));
        }

        clients_json.push(serde_json::json!({
            "client": client_id,
            "billing": snap.billing,
            "plan": snap.plan,
            "credentials": snap.credential_state,
            "quota": snap.quota,
            "default_model": snap.default_model,
            "default_eligibility": default_elig,
            "child_default_model": child_model,
            "child_default_eligibility": child_elig,
            "class_issues": class_issues,
        }));
    }

    if cfg.workers.fallback_clients.is_empty() {
        warnings.push(
            "workers.fallback_clients is empty; configure ordered subscription clients (e.g. [\"claude\", \"agy\", \"codex\"]) for automatic subscription-only fallback".to_owned(),
        );
    }

    serde_json::json!({
        "healthy": warnings.is_empty(),
        "fallback_clients": cfg.workers.fallback_clients,
        "accounts": accounts_json,
        "clients": clients_json,
        "warnings": warnings,
    })
}

pub(crate) fn cmd_doctor(json: bool) -> Result<()> {
    let cfg_path = default_config_path();
    let cfg = load_config_or_default();
    let daemon_topology = probe_daemon_topology();
    let github_runners = probe_github_runners();
    let orphaned_msb_vms = probe_orphaned_msb_vms(&github_runners);
    let entitlements = probe_entitlements_report(&cfg);
    let report = serde_json::json!({
        "config_path": cfg_path,
        "config_exists": check_path_exists(&cfg_path),
        "herdr_feature_enabled": cfg!(feature = "herdr"),
        "github_runners": github_runners,
        "orphaned_msb_vms": orphaned_msb_vms,
        "daemon_topology": daemon_topology,
        "entitlements": entitlements,
        "tools": {
            "git": probe_tool("git"),
            "tmux": probe_tool("tmux"),
            "herdr_core": probe_tool("herdr-core"),
            "docker": probe_tool("docker"),
            "microsandbox": probe_tool("msb"),
            "claude": probe_tool("claude"),
            "codex": probe_tool("codex"),
            "cursor_agent": probe_tool("cursor-agent"),
            "opencode": probe_tool("opencode"),
        }
    });
    let pretty = serde_json::to_string_pretty(&report)?;
    if json {
        println!("{pretty}");
    } else {
        println!("Fleet doctor:\n{pretty}");
        if let Some(warn) = report["daemon_topology"]["warning"].as_str() {
            eprintln!("WARNING: {warn}");
        }
        if let Some(warns) = report["entitlements"]["warnings"].as_array() {
            for w in warns.iter().filter_map(serde_json::Value::as_str) {
                eprintln!("WARNING (entitlement): {w}");
            }
        }
    }
    Ok(())
}

pub(crate) fn cmd_stream(interval_secs: u64, count: Option<u64>) -> Result<()> {
    let cfg = load_config_or_default();
    let mut emitted = 0_u64;
    loop {
        let snap = build_live_snapshot(&cfg);
        println!("{}", serde_json::to_string(&snap)?);
        emitted += 1;
        if count.is_some_and(|limit| emitted >= limit) {
            break;
        }
        std::thread::sleep(Duration::from_secs(interval_secs.max(1)));
    }
    Ok(())
}

pub(crate) fn check_path_exists(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_runners_non_runner_host_is_healthy_by_default() {
        let val = evaluate_github_runners(false, false, &BTreeMap::new());
        assert_eq!(val["runner_host"], false);
        assert_eq!(val["healthy"], true);
    }

    #[test]
    fn github_runners_host_requires_all_three_units_active() {
        let states = BTreeMap::from([
            (
                "github-runners-light.service".to_owned(),
                "active".to_owned(),
            ),
            (
                "github-runners-med.service".to_owned(),
                "inactive".to_owned(),
            ),
            ("github-runners.service".to_owned(), "active".to_owned()),
        ]);
        let unhealthy = evaluate_github_runners(true, true, &states);
        assert_eq!(unhealthy["runner_host"], true);
        assert_eq!(unhealthy["healthy"], false);

        let healthy_states = BTreeMap::from([
            (
                "github-runners-light.service".to_owned(),
                "active".to_owned(),
            ),
            ("github-runners-med.service".to_owned(), "active".to_owned()),
            ("github-runners.service".to_owned(), "active".to_owned()),
        ]);
        let healthy = evaluate_github_runners(true, false, &healthy_states);
        assert_eq!(healthy["runner_host"], true);
        assert_eq!(healthy["healthy"], true);
    }

    #[test]
    fn daemon_topology_warns_when_local_db_active_without_daemon() {
        let p = Path::new("/tmp/fleet.db");
        let ok = evaluate_daemon_topology("active", true, 2, 1, p);
        assert_eq!(ok["healthy"], true);
        assert_eq!(ok["status"], "ok");

        let unwatched = evaluate_daemon_topology("inactive", true, 1, 0, p);
        assert_eq!(unwatched["healthy"], false);
        assert_eq!(unwatched["status"], "unwatched_work");
        assert!(unwatched["warning"].as_str().is_some());

        let db_only = evaluate_daemon_topology("inactive", true, 0, 0, p);
        assert_eq!(db_only["healthy"], false);
        assert_eq!(db_only["status"], "no_local_daemon");

        let idle = evaluate_daemon_topology("inactive", false, 0, 0, p);
        assert_eq!(idle["healthy"], true);
        assert_eq!(idle["status"], "idle_client");
    }

    #[test]
    fn telemetry_cache_merges_and_persists_sqlite_warm_bases()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut backends = BTreeMap::new();
        backends.insert(
            "local".to_owned(),
            BackendConfig {
                provider: SandboxProviderKind::Local,
                role: None,
                cpus: 4,
                memory_mb: 8192,
                max_jobs: Some(4),
                host_reserve_mb: 1024,
                ssh: None,
                capabilities: Vec::new(),
                enabled: true,
                temp_warn_c: None,
                temp_crit_c: None,
            },
        );
        let draining = BTreeSet::new();
        let warm1 = BTreeMap::from([("local".to_owned(), BTreeSet::from(["base-1".to_owned()]))]);
        let res1 = probe_or_cached_telemetry(
            &backends,
            dir.path(),
            dir.path(),
            &draining,
            &warm1,
            10_000,
            0,
        );
        assert!(res1[0].warm_bases.contains("base-1"));

        // Confirm telemetry-cache.json on disk persisted base-1.
        let raw1 = std::fs::read_to_string(telemetry_cache_path(dir.path()))?;
        let parsed1: CachedTelemetryFile = serde_json::from_str(&raw1)?;
        assert!(parsed1.telemetry[0].warm_bases.contains("base-1"));

        // Cached hit with updated SQLite warm_bases must merge AND rewrite cache file.
        let warm2 = BTreeMap::from([(
            "local".to_owned(),
            BTreeSet::from(["base-1".to_owned(), "base-2".to_owned()]),
        )]);
        let res2 = probe_or_cached_telemetry(
            &backends,
            dir.path(),
            dir.path(),
            &draining,
            &warm2,
            10_500,
            5_000,
        );
        assert!(res2[0].warm_bases.contains("base-2"));
        let raw2 = std::fs::read_to_string(telemetry_cache_path(dir.path()))?;
        let parsed2: CachedTelemetryFile = serde_json::from_str(&raw2)?;
        assert!(parsed2.telemetry[0].warm_bases.contains("base-2"));
        Ok(())
    }

    #[test]
    fn reap_dead_running_tasks_respects_live_owner_pid_and_reaps_only_confirmed_dead_owners()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state_dir = dir.path().join("state");
        let dead_sbx_dir = state_dir.join("sandboxes").join("job-zombie-test-a1");
        let live_sbx_dir = state_dir.join("sandboxes").join("job-live-owner-a1");
        let unknown_sbx_dir = state_dir.join("sandboxes").join("job-legacy-unknown-a1");
        std::fs::create_dir_all(&dead_sbx_dir)?;
        std::fs::create_dir_all(&live_sbx_dir)?;
        std::fs::create_dir_all(&unknown_sbx_dir)?;

        let mut store = FleetStore::open_in_memory()?;
        let now_ms = SystemClock.now_ms();
        let dead_owner_task = SandboxTaskRecord {
            id: "zombie-test".to_owned(),
            repo: "demo".to_owned(),
            check_name: "check".to_owned(),
            command: vec!["true".to_owned()],
            cpus: 2,
            memory_mb: 2048,
            state: SandboxTaskState::Running,
            backend: Some("local".to_owned()),
            sandbox_name: Some("job-zombie-test-a1".to_owned()),
            attempt: 1,
            exit_code: None,
            stdout: None,
            stderr: None,
            created_at_ms: now_ms - 120_000,
            updated_at_ms: now_ms - 120_000,
            trace_id: None,
            rev: None,
            owner_pid: Some(42_001),
        };
        let live_owner_task = SandboxTaskRecord {
            id: "live-owner".to_owned(),
            sandbox_name: Some("job-live-owner-a1".to_owned()),
            owner_pid: Some(42_002),
            ..dead_owner_task.clone()
        };
        let legacy_unknown_task = SandboxTaskRecord {
            id: "legacy-unknown".to_owned(),
            sandbox_name: Some("job-legacy-unknown-a1".to_owned()),
            owner_pid: None,
            ..dead_owner_task.clone()
        };
        let fresh_task = SandboxTaskRecord {
            id: "fresh-test".to_owned(),
            sandbox_name: Some("job-fresh-test-a1".to_owned()),
            created_at_ms: now_ms - 5_000,
            updated_at_ms: now_ms - 5_000,
            ..dead_owner_task.clone()
        };
        store.submit_sandbox_task(&dead_owner_task)?;
        store.submit_sandbox_task(&live_owner_task)?;
        store.submit_sandbox_task(&legacy_unknown_task)?;
        store.submit_sandbox_task(&fresh_task)?;

        let cfg = FleetConfig::default();
        let reaped = reap_dead_running_tasks_with_pid_check(
            &cfg,
            &mut store,
            &state_dir,
            dir.path(),
            60_000,
            |pid| pid == 42_002,
        )?;
        assert_eq!(reaped, vec!["zombie-test".to_owned()]);
        assert!(!dead_sbx_dir.exists());
        assert!(
            live_sbx_dir.exists(),
            "live owner sandbox dir must never be deleted"
        );
        assert!(
            unknown_sbx_dir.exists(),
            "legacy task without .sandbox-pid must fail safe and never be reaped"
        );

        let all = store.list_sandbox_tasks()?;
        let stale_after = all
            .iter()
            .find(|t| t.id == "zombie-test")
            .context("missing stale task")?;
        assert_eq!(stale_after.state, SandboxTaskState::Failed);
        assert!(
            stale_after
                .stderr
                .as_deref()
                .unwrap_or("")
                .contains("reaped: sandbox process exited or lost")
        );
        let live_after = all
            .iter()
            .find(|t| t.id == "live-owner")
            .context("missing live owner task")?;
        assert_eq!(live_after.state, SandboxTaskState::Running);
        let fresh_after = all
            .iter()
            .find(|t| t.id == "fresh-test")
            .context("missing fresh task")?;
        assert_eq!(fresh_after.state, SandboxTaskState::Running);
        Ok(())
    }

    #[test]
    fn local_workdir_guard_routes_worktrees_to_lab_and_allows_cache_remote() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let work_repo = home.join("Work").join("demo");
        let worktree = work_repo.join(".worktrees").join("w1-test");
        std::fs::create_dir_all(&worktree)?;

        let mut backends = BTreeMap::new();
        backends.insert(
            "local".to_owned(),
            BackendConfig {
                provider: SandboxProviderKind::Local,
                role: None,
                cpus: 12,
                memory_mb: 32_768,
                max_jobs: Some(3),
                host_reserve_mb: 4_096,
                ssh: None,
                capabilities: Vec::new(),
                enabled: true,
                temp_warn_c: None,
                temp_crit_c: None,
            },
        );
        backends.insert(
            "worker-b".to_owned(),
            BackendConfig {
                provider: SandboxProviderKind::Local,
                role: None,
                cpus: 32,
                memory_mb: 98_304,
                max_jobs: Some(8),
                host_reserve_mb: 4_096,
                ssh: Some("worker-b".to_owned()),
                capabilities: Vec::new(),
                enabled: true,
                temp_warn_c: None,
                temp_crit_c: None,
            },
        );
        let local_paths = vec!["~/Work".to_owned()];

        let (backend, notice) = resolve_job_backend_override(
            None,
            Some(&worktree.to_string_lossy()),
            &backends,
            Some(home),
            None,
            &local_paths,
        );
        assert_eq!(backend.as_deref(), Some("local"));
        assert!(
            notice
                .as_deref()
                .unwrap_or("")
                .contains("local-only workdir detected; routing to local")
        );

        let (backend_work, _) = resolve_job_backend_override(
            None,
            Some(&work_repo.to_string_lossy()),
            &backends,
            Some(home),
            None,
            &local_paths,
        );
        assert_eq!(backend_work.as_deref(), Some("local"));

        let (backend_cache, notice_cache) = resolve_job_backend_override(
            None,
            Some("~/.cache/land-verify/demo"),
            &backends,
            Some(home),
            None,
            &local_paths,
        );
        assert!(backend_cache.is_none());
        assert!(notice_cache.is_none());

        let remote_cfg = &backends["worker-b"];
        let Err(err) = validate_dry_run_workdir(
            Some(&worktree.to_string_lossy()),
            "worker-b",
            remote_cfg,
            &backends,
            &local_paths,
        ) else {
            anyhow::bail!("explicit remote backend with .worktrees path must fail fast");
        };
        assert!(err.to_string().contains("local-only workdir"));
        assert!(err.to_string().contains("--backend local"));
        Ok(())
    }

    #[test]
    fn prepend_job_env_injects_job_task_and_trace_id_and_respects_overrides() {
        let cmd: Vec<String> = ["sh", "-c", "echo ok"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            prepend_job_env(&cmd, Some("run-42"), Some("tr-99")),
            vec![
                "env",
                "JOB_TASK=run-42",
                "FLEET_TRACE_ID=tr-99",
                "sh",
                "-c",
                "echo ok"
            ]
        );
        assert_eq!(
            prepend_job_env(&cmd, Some("run-42"), None),
            vec!["env", "JOB_TASK=run-42", "sh", "-c", "echo ok"]
        );
        assert_eq!(
            prepend_trace_env(&cmd, Some("tr-99")),
            vec!["env", "FLEET_TRACE_ID=tr-99", "sh", "-c", "echo ok"]
        );

        // Respect explicit caller JOB_TASK= override while still injecting FLEET_TRACE_ID.
        let explicit_task: Vec<String> = ["env", "JOB_TASK=custom-1", "sh", "-c", "echo ok"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            prepend_job_env(&explicit_task, Some("run-42"), Some("tr-99")),
            vec![
                "env",
                "FLEET_TRACE_ID=tr-99",
                "env",
                "JOB_TASK=custom-1",
                "sh",
                "-c",
                "echo ok"
            ]
        );
        // When both are already present, command is untouched.
        let explicit_both: Vec<String> = [
            "env",
            "JOB_TASK=custom-1",
            "FLEET_TRACE_ID=tr-explicit",
            "sh",
            "-c",
            "echo ok",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(
            prepend_job_env(&explicit_both, Some("run-42"), Some("tr-99")),
            explicit_both
        );
    }

    #[test]
    fn git_wrapper_commands_preserve_prepended_job_env_while_cache_key_ignores_it() {
        let spec = GitMirrorSpec {
            mirror_path: PathBuf::from("/tmp/demo"),
            repo_slug: "demo-repo".to_owned(),
            head_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            tree_sha: "fedcba9876543210fedcba9876543210fedcba98".to_owned(),
            base_sha: None,
        };
        let raw_cmd: Vec<String> = ["sh", "-c", "echo ok"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let propagated_a = prepend_job_env(&raw_cmd, Some("run-1"), Some("tr-1"));
        let propagated_b = prepend_job_env(&raw_cmd, Some("run-2"), Some("tr-2"));

        let remote_wrapped = build_remote_git_wrapper_command(&spec, &propagated_a, 60, None);
        let local_wrapped = build_local_git_wrapper_command(&spec, &propagated_a, None);
        assert!(remote_wrapped[2].contains("JOB_TASK=run-1"));
        assert!(remote_wrapped[2].contains("FLEET_TRACE_ID=tr-1"));
        assert!(local_wrapped[2].contains("JOB_TASK=run-1"));
        assert!(local_wrapped[2].contains("FLEET_TRACE_ID=tr-1"));

        // Cache key strips ephemeral JOB_TASK / FLEET_TRACE_ID so propagated commands hit cache too.
        let key_a = derive_git_cache_key(None, &spec, &raw_cmd);
        let key_b = derive_git_cache_key(None, &spec, &raw_cmd);
        assert_eq!(key_a, key_b);
        assert_eq!(key_a, derive_git_cache_key(None, &spec, &propagated_a));
        assert_eq!(
            derive_git_cache_key(None, &spec, &propagated_a),
            derive_git_cache_key(None, &spec, &propagated_b)
        );
    }

    #[derive(Debug)]
    struct FailingSignalHost<'a> {
        inner: &'a fleet_adapters::session_host::SimSessionHost,
        next_error: std::sync::Mutex<Option<SessionHostError>>,
        deliver_before_error: bool,
    }

    impl SessionHost for FailingSignalHost<'_> {
        fn name(&self) -> &'static str {
            "failing-sim"
        }

        fn list_sessions(
            &self,
        ) -> std::result::Result<Vec<fleet_adapters::session_host::SessionInfo>, SessionHostError>
        {
            self.inner.list_sessions()
        }

        fn create_session(
            &self,
            req: &fleet_adapters::session_host::CreateSessionRequest,
        ) -> std::result::Result<fleet_adapters::session_host::SessionInfo, SessionHostError>
        {
            self.inner.create_session(req)
        }

        fn attach_session(
            &self,
            session_id: &str,
            workspace_id: &str,
            title: Option<&str>,
        ) -> std::result::Result<fleet_adapters::session_host::SessionInfo, SessionHostError>
        {
            self.inner.attach_session(session_id, workspace_id, title)
        }

        fn send_prompt(
            &self,
            session_id: &str,
            text: &str,
        ) -> std::result::Result<(), SessionHostError> {
            self.inner.send_prompt(session_id, text)
        }

        fn send_signal(
            &self,
            session_id: &str,
            signal: &FleetSignal,
        ) -> std::result::Result<(), SessionHostError> {
            let err = self
                .next_error
                .lock()
                .map_err(|_| SessionHostError::Unavailable("lock poisoned".to_owned()))?
                .take();
            if let Some(err) = err {
                if self.deliver_before_error {
                    let _ = self.inner.send_signal(session_id, signal);
                }
                return Err(err);
            }
            self.inner.send_signal(session_id, signal)
        }

        fn close_session(&self, session_id: &str) -> std::result::Result<(), SessionHostError> {
            self.inner.close_session(session_id)
        }

        fn set_label(
            &self,
            session_id: &str,
            key: &str,
            value: Option<&str>,
        ) -> std::result::Result<(), SessionHostError> {
            self.inner.set_label(session_id, key, value)
        }

        fn get_label(
            &self,
            session_id: &str,
            key: &str,
        ) -> std::result::Result<Option<String>, SessionHostError> {
            self.inner.get_label(session_id, key)
        }

        fn read_screen(
            &self,
            session_id: &str,
            lines: usize,
        ) -> std::result::Result<String, SessionHostError> {
            self.inner.read_screen(session_id, lines)
        }
    }

    #[test]
    fn signal_without_event_id_reproduces_duplicate_ev_ms_prompts() -> Result<()> {
        let host = fleet_adapters::session_host::SimSessionHost::default();
        let sess = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "lead".to_owned(),
            cwd: PathBuf::from("/tmp"),
            command: vec!["claude".to_owned()],
            env: BTreeMap::new(),
            workspace_hint: Some("sp-1".to_owned()),
            parent_session: None,
            metadata: BTreeMap::new(),
        })?;
        let clock = fleet_adapters::clock::SimClock::new(1_797_078_407_959);

        let first =
            dispatch_signal_with(None, &host, &clock, &sess.id, "wake", "land #58 done", None)?;
        assert!(matches!(first, SignalDispatchOutcome::Sent { .. }));

        clock.advance_ms(12_000);
        let second =
            dispatch_signal_with(None, &host, &clock, &sess.id, "wake", "land #58 done", None)?;
        assert!(matches!(second, SignalDispatchOutcome::Sent { .. }));

        let sent = host.delivered_signals()?;
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].1,
            FleetSignal::EventWake {
                event_id: "ev-1797078407959".to_owned(),
                summary: "land #58 done".to_owned(),
            }
        );
        assert_eq!(
            sent[1].1,
            FleetSignal::EventWake {
                event_id: "ev-1797078419959".to_owned(),
                summary: "land #58 done".to_owned(),
            }
        );
        Ok(())
    }

    fn sim_session_req(label: &str) -> fleet_adapters::session_host::CreateSessionRequest {
        fleet_adapters::session_host::CreateSessionRequest {
            label: label.to_owned(),
            cwd: PathBuf::from("/tmp"),
            command: vec!["claude".to_owned()],
            env: BTreeMap::new(),
            workspace_hint: Some("sp-1".to_owned()),
            parent_session: None,
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn signal_with_event_id_suppresses_18_retries_after_killed_in_flight_send() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("fleet.db");

        let host = fleet_adapters::session_host::SimSessionHost::default();
        let lead = host.create_session(&sim_session_req("lead"))?;
        let clock = fleet_adapters::clock::SimClock::new(1_797_078_407_959);

        // Attempt 1 claims InFlight, queues text into the terminal, and is killed mid-flight
        // (ambiguous protocol error / SIGKILL before mark_signal_delivered).
        let killed_host = FailingSignalHost {
            inner: &host,
            next_error: std::sync::Mutex::new(Some(SessionHostError::Protocol(
                "killed at 10s while hc send waited on busy draft".to_owned(),
            ))),
            deliver_before_error: true,
        };
        {
            let mut store = FleetStore::open(&db_path)?;
            let err = dispatch_signal_with(
                Some(&mut store),
                &killed_host,
                &clock,
                &lead.id,
                "wake",
                "land #58 done",
                Some("land:58:done"),
            );
            assert!(err.is_err());
            let rec = store
                .get_signal_delivery(&lead.id, "land:58:done")?
                .ok_or_else(|| anyhow::anyhow!("missing in-flight row after killed send"))?;
            assert_eq!(rec.state, SignalDeliveryState::InFlight);
        }

        // 17 subsequent retries every 12s (reopening SQLite each time) MUST all suppress.
        for _ in 0..17 {
            clock.advance_ms(12_000);
            let mut store = FleetStore::open(&db_path)?;
            let outcome = dispatch_signal_with(
                Some(&mut store),
                &host,
                &clock,
                &lead.id,
                "wake",
                "land #58 done",
                Some("land:58:done"),
            )?;
            assert_eq!(
                outcome,
                SignalDispatchOutcome::DuplicateSuppressed {
                    event_id: "land:58:done".to_owned(),
                    existing_state: SignalDeliveryState::InFlight,
                }
            );
        }
        assert_eq!(host.delivered_signals()?.len(), 1);
        assert_eq!(
            host.delivered_signals()?[0].1,
            FleetSignal::EventWake {
                event_id: "land:58:done".to_owned(),
                summary: "land #58 done".to_owned(),
            }
        );
        Ok(())
    }

    #[test]
    fn signal_with_event_id_handles_delivered_permanence_pre_delivery_failures_and_isolation()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("fleet.db");

        let host = fleet_adapters::session_host::SimSessionHost::default();
        let lead = host.create_session(&sim_session_req("lead"))?;
        let other = host.create_session(&sim_session_req("other"))?;
        let clock = fleet_adapters::clock::SimClock::new(1_797_078_407_959);

        // 1. Normal Delivered flow: permanently suppresses retries even 20 minutes later.
        {
            let mut store = FleetStore::open(&db_path)?;
            let sent = dispatch_signal_with(
                Some(&mut store),
                &host,
                &clock,
                &lead.id,
                "wake",
                "land #59 done",
                Some("land:59:done"),
            )?;
            assert!(matches!(sent, SignalDispatchOutcome::Sent { .. }));
        }
        clock.advance_ms(20 * 60 * 1000);
        {
            let mut store = FleetStore::open(&db_path)?;
            let dup = dispatch_signal_with(
                Some(&mut store),
                &host,
                &clock,
                &lead.id,
                "wake",
                "land #59 done",
                Some("land:59:done"),
            )?;
            assert_eq!(
                dup,
                SignalDispatchOutcome::DuplicateSuppressed {
                    event_id: "land:59:done".to_owned(),
                    existing_state: SignalDeliveryState::Delivered,
                }
            );
        }

        // 2. Same event_id to a different session_id delivers independently.
        {
            let mut store = FleetStore::open(&db_path)?;
            let sent = dispatch_signal_with(
                Some(&mut store),
                &host,
                &clock,
                &other.id,
                "wake",
                "land #59 done",
                Some("land:59:done"),
            )?;
            assert!(matches!(sent, SignalDispatchOutcome::Sent { .. }));
        }

        // Delivered: land:59:done on lead, land:59:done on other = 2.
        assert_eq!(host.delivered_signals()?.len(), 2);
        Ok(())
    }

    #[test]
    fn signal_with_event_id_retries_after_pre_delivery_failure_and_rejects_blank_id() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("fleet.db");
        let host = fleet_adapters::session_host::SimSessionHost::default();
        let lead = host.create_session(&sim_session_req("lead"))?;
        let clock = fleet_adapters::clock::SimClock::new(1_797_078_407_959);

        // Deterministic pre-delivery error (Unavailable) marks Failed so retry succeeds.
        let unavail_host = FailingSignalHost {
            inner: &host,
            next_error: std::sync::Mutex::new(Some(SessionHostError::Unavailable(
                "hc binary temporarily unavailable".to_owned(),
            ))),
            deliver_before_error: false,
        };
        let mut store = FleetStore::open(&db_path)?;
        assert!(
            dispatch_signal_with(
                Some(&mut store),
                &unavail_host,
                &clock,
                &lead.id,
                "wake",
                "land #60 done",
                Some("land:60:done"),
            )
            .is_err()
        );
        let rec = store
            .get_signal_delivery(&lead.id, "land:60:done")?
            .ok_or_else(|| anyhow::anyhow!("missing failed row"))?;
        assert_eq!(rec.state, SignalDeliveryState::Failed);

        let retry = dispatch_signal_with(
            Some(&mut store),
            &unavail_host,
            &clock,
            &lead.id,
            "wake",
            "land #60 done",
            Some("land:60:done"),
        )?;
        assert!(matches!(retry, SignalDispatchOutcome::Sent { .. }));

        // Empty/whitespace --event-id is rejected before any send.
        assert!(
            dispatch_signal_with(
                Some(&mut store),
                &host,
                &clock,
                &lead.id,
                "wake",
                "ignored",
                Some("   "),
            )
            .is_err()
        );
        assert_eq!(host.delivered_signals()?.len(), 1);
        assert_eq!(
            SignalDispatchOutcome::Sent {
                host_name: "sim".to_owned(),
            }
            .exit_code(),
            0
        );
        assert_eq!(
            SignalDispatchOutcome::DuplicateSuppressed {
                event_id: "e1".to_owned(),
                existing_state: fleet_store::SignalDeliveryState::Delivered,
            }
            .exit_code(),
            0
        );
        assert_eq!(
            SignalDispatchOutcome::DuplicateSuppressed {
                event_id: "e1".to_owned(),
                existing_state: fleet_store::SignalDeliveryState::InFlight,
            }
            .exit_code(),
            SIGNAL_IN_FLIGHT_EXIT_CODE
        );
        Ok(())
    }

    #[test]
    fn resolve_job_fence_defaults_to_open_lease_and_preserves_explicit_fencing()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let rec = fleet_core::state::JobRecord::new("w-fence", "w-fence", "fleet", "feat/x", 1_000);
        store.insert_job(&rec)?;

        // Omitted attempt/epoch defaults to current open job lease (1, 1).
        let (a, e) = resolve_job_fence(&store, "w-fence", None, None)?;
        assert_eq!((a, e), (AttemptId(1), LeaseEpoch(1)));
        let progressed = store.record_progress("w-fence", a, e, "halfway", 2_000)?;
        assert_eq!(progressed.note.as_deref(), Some("halfway"));

        // Explicit stale fencing is preserved and rejected by the store.
        let (stale_a, stale_e) = resolve_job_fence(&store, "w-fence", Some(1), Some(99))?;
        assert_eq!((stale_a, stale_e), (AttemptId(1), LeaseEpoch(99)));
        assert!(
            store
                .transition_job(
                    "w-fence",
                    JobState::Delivered,
                    stale_a,
                    stale_e,
                    Some("/proof.md"),
                    3_000,
                )
                .is_err()
        );

        // Omitted attempt/epoch delivers cleanly using the open lease.
        let (da, de) = resolve_job_fence(&store, "w-fence", None, None)?;
        let delivered = store.transition_job(
            "w-fence",
            JobState::Delivered,
            da,
            de,
            Some("/proof.md"),
            4_000,
        )?;
        assert_eq!(delivered.state, JobState::Delivered);

        // Once closed, omitted attempt/epoch fails clearly.
        assert!(resolve_job_fence(&store, "w-fence", None, None).is_err());
        Ok(())
    }

    #[test]
    fn resolve_auto_size_enforces_oom_floor_and_respects_explicit_memory_above_floor()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = FleetStore::open_in_memory()?;
        // Single OOM at 4096 MB -> observed safe floor is 6144 MB.
        store.record_resource_sample(
            "AcmeApp",
            "b2-e2e",
            &fleet_core::scheduler::ResourceSample {
                peak_memory_mb: 4096,
                peak_cpus: 2.0,
                duration_secs: 45,
                oom_killed: true,
            },
            1_000,
        )?;

        // Default or explicit memory below safe floor is raised to 6144 MB.
        let (_, mem_default, auto_default) =
            resolve_auto_size(&store, "acmeapp", "b2-e2e", 2, 2048, false, Some(12));
        assert_eq!(mem_default, 6144);
        assert!(auto_default);

        let (_, mem_low_explicit, auto_low_explicit) =
            resolve_auto_size(&store, "acmeapp", "b2-e2e", 2, 4096, true, Some(12));
        assert_eq!(mem_low_explicit, 6144);
        assert!(auto_low_explicit);

        // Explicit memory >= observed safe floor (8192 MB) is respected without shrinking.
        let (_, mem_high_explicit, auto_high_explicit) =
            resolve_auto_size(&store, "acmeapp", "b2-e2e", 2, 8192, true, Some(12));
        assert_eq!(mem_high_explicit, 8192);
        assert!(!auto_high_explicit);
        Ok(())
    }

    #[test]
    fn resolve_auto_size_clamps_promoted_cpus_to_largest_enabled_backend()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = FleetStore::open_in_memory()?;
        for i in 0..8 {
            store.record_resource_sample(
                "land",
                "land-verify",
                &fleet_core::scheduler::ResourceSample {
                    peak_memory_mb: 4096,
                    peak_cpus: 10.98,
                    duration_secs: 40,
                    oom_killed: false,
                },
                1_000 + i,
            )?;
        }
        // Without a cluster cap, 10.98 peak CPUs promotes to >12 CPUs.
        let (uncapped_cpus, _, _) =
            resolve_auto_size(&store, "land", "land-verify", 4, 4096, false, None);
        assert!(
            uncapped_cpus > 12,
            "expected promotion >12, got {uncapped_cpus}"
        );

        // With a 12-CPU largest backend, auto-sizing clamps to 12 so the queue never deadlocks.
        let (capped_cpus, _, auto_sized) =
            resolve_auto_size(&store, "land", "land-verify", 4, 4096, false, Some(12));
        assert_eq!(capped_cpus, 12);
        assert!(auto_sized);
        Ok(())
    }
}
