use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fleet_core::gate::{
    GateCacheMode, GateCheckSpec, GateConfig, GateExecutionContext, GateExecutionTarget,
    GateOffloadCommandSpec, GateOffloadResources, GateOutputMode, GateTier,
    WORKSTATION_DEFAULT_MAX_WORKERS, build_globset, build_remote_offload_args,
    compute_remote_offload_resources, enabled_remote_backends, resolve_gate_execution_target,
    resolve_gate_workers, scaffold_gate_files, select_gate_checks, validate_gate_inputs,
};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GateCheckStatus {
    Pass,
    Fail,
    Skipped,
    Aborted,
}

impl GateCheckStatus {
    const fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Skipped => "SKIPPED",
            Self::Aborted => "ABORTED",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct GateCheckResult {
    pub name: String,
    pub tier: GateTier,
    pub status: GateCheckStatus,
    pub exit_code: Option<i32>,
    pub cached: bool,
    pub elapsed_ms: u64,
    pub output: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct GateRunReport {
    pub ok: bool,
    pub tier: GateTier,
    pub config: String,
    pub changed_files: usize,
    pub checks_run: usize,
    pub cache_hits: usize,
    pub failed: usize,
    pub elapsed_ms: u64,
    pub results: Vec<GateCheckResult>,
}

fn format_secs(ms: u64) -> String {
    format!("{}.{}", ms / 1000, (ms % 1000) / 100)
}

fn load_gate_config(repo: &Path, config_rel: &str) -> Result<(PathBuf, GateConfig)> {
    let cfg_path = if Path::new(config_rel).is_absolute() {
        PathBuf::from(config_rel)
    } else {
        repo.join(config_rel)
    };
    let raw = std::fs::read_to_string(&cfg_path)
        .with_context(|| format!("read gate config {}", cfg_path.display()))?;
    let cfg = GateConfig::from_toml(&raw)
        .with_context(|| format!("parse gate config {}", cfg_path.display()))?;
    Ok((cfg_path, cfg))
}

fn git_lines(repo: &Path, args: &[&str]) -> Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

fn resolve_merge_base(repo: &Path, base: &str) -> String {
    if let Ok(lines) = git_lines(repo, &["merge-base", base, "HEAD"])
        && let Some(sha) = lines.into_iter().next()
    {
        return sha;
    }
    base.to_owned()
}

fn collect_changed_files(repo: &Path, merge_base: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    if let Ok(diff) = git_lines(repo, &["diff", "--name-only", "--no-renames", merge_base]) {
        set.extend(diff);
    }
    if let Ok(untracked) = git_lines(repo, &["ls-files", "--others", "--exclude-standard"]) {
        set.extend(untracked);
    }
    set.into_iter().collect()
}

fn collect_dirty_files(repo: &Path) -> Vec<String> {
    let mut dirty = BTreeSet::new();
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["status", "--porcelain", "-uall"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        let path_part = line[3..].trim();
        if let Some((old, new)) = path_part.split_once(" -> ") {
            dirty.insert(old.trim().to_owned());
            dirty.insert(new.trim().to_owned());
        } else if !path_part.is_empty() {
            dirty.insert(path_part.to_owned());
        }
    }
    dirty.into_iter().collect()
}

fn compute_tree_cache_key(
    repo: &Path,
    spec: &GateCheckSpec,
    base: &str,
    tracked_files: &[String],
    dirty_files: &[String],
) -> Option<String> {
    if spec.cache != GateCacheMode::TreeHash || spec.inputs.is_empty() {
        return None;
    }
    let gs = build_globset(&spec.inputs).ok()?;
    if dirty_files.iter().any(|f| gs.is_match(f.as_str())) {
        return None;
    }
    let matched: Vec<&str> = tracked_files
        .iter()
        .filter(|f| gs.is_match(f.as_str()))
        .map(String::as_str)
        .collect();
    if matched.is_empty() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(["ls-tree", "HEAD", "--"]);
    for m in &matched {
        cmd.arg(m);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x0100_0000_01b3);
            h2 = h2.wrapping_mul(0x0100_0000_01b3) ^ u64::from(b);
        }
        h1 ^= 0xff;
        h2 ^= 0xee;
    };
    mix(spec.name.as_bytes());
    mix(spec.cwd.as_bytes());
    let effective_run = spec.run.replace("{base}", base);
    mix(effective_run.as_bytes());
    for (k, v) in &spec.env {
        mix(k.as_bytes());
        mix(v.as_bytes());
    }
    mix(&out.stdout);
    Some(format!("{h1:016x}{h2:016x}"))
}

fn canonical_gate_repo_slug(repo: &Path) -> String {
    fleet_job::source::resolve_canonical_repo_slug(repo, None)
}

fn default_gate_cache_dir(repo: &Path, configured: Option<&str>) -> PathBuf {
    if let Some(raw) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let p = fleet_core::paths::expand_tilde(raw);
        return if p.is_absolute() { p } else { repo.join(p) };
    }
    if let Ok(env_dir) = std::env::var("FLEET_GATE_CACHE_DIR")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir);
    }
    let repo_name = canonical_gate_repo_slug(repo);
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("fleet-gate").join(repo_name)
}

fn wait_abortable(child: &mut Child, abort_slow: &AtomicBool) -> bool {
    loop {
        match child.try_wait() {
            Ok(None) => {
                if abort_slow.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(Some(_)) | Err(_) => return false,
        }
    }
}

fn spawn_check_command(repo: &Path, spec: &GateCheckSpec, base: &str) -> std::io::Result<Child> {
    let cmd_str = spec.run.replace("{base}", base);
    let cwd = repo.join(&spec.cwd);
    let mut cmd = Command::new("bash");
    cmd.arg("-lc")
        .arg(&cmd_str)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd.spawn()
}

fn run_one_check(
    repo: &Path,
    spec: &GateCheckSpec,
    base: &str,
    cache_dir: Option<&Path>,
    tracked_files: &[String],
    dirty_files: &[String],
    abort_slow: &AtomicBool,
) -> GateCheckResult {
    let started = Instant::now();
    if spec.abort_on_fast_fail && abort_slow.load(Ordering::Relaxed) {
        return GateCheckResult {
            name: spec.name.clone(),
            tier: spec.tier,
            status: GateCheckStatus::Skipped,
            exit_code: None,
            cached: false,
            elapsed_ms: 0,
            output: "skipped after earlier failure".to_owned(),
        };
    }

    let key_file = cache_dir.and_then(|dir| {
        compute_tree_cache_key(repo, spec, base, tracked_files, dirty_files)
            .map(|k| dir.join(format!("{k}.ok")))
    });
    if let Some(ref kf) = key_file
        && kf.is_file()
    {
        return GateCheckResult {
            name: spec.name.clone(),
            tier: spec.tier,
            status: GateCheckStatus::Pass,
            exit_code: Some(0),
            cached: true,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
            output: String::new(),
        };
    }

    let Ok(mut child) = spawn_check_command(repo, spec, base) else {
        return GateCheckResult {
            name: spec.name.clone(),
            tier: spec.tier,
            status: GateCheckStatus::Fail,
            exit_code: Some(127),
            cached: false,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
            output: format!("failed to spawn command: {}", spec.run),
        };
    };

    if spec.abort_on_fast_fail && wait_abortable(&mut child, abort_slow) {
        return GateCheckResult {
            name: spec.name.clone(),
            tier: spec.tier,
            status: GateCheckStatus::Aborted,
            exit_code: None,
            cached: false,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
            output: "aborted after earlier fast-check failure".to_owned(),
        };
    }

    let Ok(out) = child.wait_with_output() else {
        return GateCheckResult {
            name: spec.name.clone(),
            tier: spec.tier,
            status: GateCheckStatus::Fail,
            exit_code: Some(1),
            cached: false,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
            output: "wait error".to_owned(),
        };
    };
    let code = out.status.code().unwrap_or(1);
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    if code == 0
        && let Some(ref kf) = key_file
        && let Some(parent) = kf.parent()
    {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::write(kf, "ok\n");
    }

    GateCheckResult {
        name: spec.name.clone(),
        tier: spec.tier,
        status: if code == 0 {
            GateCheckStatus::Pass
        } else {
            GateCheckStatus::Fail
        },
        exit_code: Some(code),
        cached: false,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
        output: combined,
    }
}

fn print_check_line(res: &GateCheckResult, json: bool, quiet_pass: bool) {
    if json || (quiet_pass && res.status == GateCheckStatus::Pass) {
        return;
    }
    let tag = if res.cached { " (cached)" } else { "" };
    println!(
        "{} {} ({}s){tag}",
        res.status.label(),
        res.name,
        format_secs(res.elapsed_ms)
    );
}

#[allow(clippy::too_many_arguments)]
fn run_parallel_checks(
    parallel: Vec<GateCheckSpec>,
    workers: usize,
    repo: &Path,
    merge_base: &str,
    cache_dir: Option<PathBuf>,
    tracked: Vec<String>,
    dirty: Vec<String>,
    abort_slow: &Arc<AtomicBool>,
    json: bool,
    quiet_pass: bool,
) -> Vec<GateCheckResult> {
    if parallel.is_empty() {
        return Vec::new();
    }
    let queue = Arc::new(Mutex::new(parallel.into_iter()));
    let collected = Arc::new(Mutex::new(Vec::<GateCheckResult>::new()));
    let tracked_arc = Arc::new(tracked);
    let dirty_arc = Arc::new(dirty);
    let cache_arc = Arc::new(cache_dir);
    let repo_arc = Arc::new(repo.to_path_buf());
    let base_arc = Arc::new(merge_base.to_owned());

    let mut handles = Vec::new();
    for _ in 0..workers {
        let q_handle = Arc::clone(&queue);
        let out_handle = Arc::clone(&collected);
        let tracked_handle = Arc::clone(&tracked_arc);
        let dirty_handle = Arc::clone(&dirty_arc);
        let cache_handle = Arc::clone(&cache_arc);
        let repo_handle = Arc::clone(&repo_arc);
        let base_handle = Arc::clone(&base_arc);
        let abort_handle = Arc::clone(abort_slow);
        handles.push(std::thread::spawn(move || {
            loop {
                let next = q_handle.lock().ok().and_then(|mut guard| guard.next());
                let Some(spec) = next else {
                    break;
                };
                let res = run_one_check(
                    &repo_handle,
                    &spec,
                    &base_handle,
                    cache_handle.as_deref(),
                    &tracked_handle,
                    &dirty_handle,
                    &abort_handle,
                );
                if res.status == GateCheckStatus::Fail {
                    abort_handle.store(true, Ordering::Relaxed);
                }
                print_check_line(&res, json, quiet_pass);
                if let Ok(mut guard) = out_handle.lock() {
                    guard.push(res);
                }
            }
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
    collected
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default()
}

pub(crate) fn cmd_gate_validate(repo: &Path, config_rel: &str, json: bool) -> Result<()> {
    let (cfg_path, cfg) = load_gate_config(repo, config_rel)?;
    let specs = cfg.resolve_checks()?;
    let tracked = git_lines(repo, &["ls-files"])?;
    let errors = validate_gate_inputs(&specs, &tracked);
    let ok = errors.is_empty();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": ok,
                "config": cfg_path.display().to_string(),
                "checks": specs.len(),
                "errors": errors,
            }))?
        );
    } else if ok {
        println!(
            "fleet gate validate: PASS ({} checks, {} tracked files in {})",
            specs.len(),
            tracked.len(),
            cfg_path.display()
        );
    } else {
        for err in &errors {
            eprintln!("FAIL {err}");
        }
    }
    if !ok {
        anyhow::bail!("checks.toml validation failed ({} error(s))", errors.len());
    }
    Ok(())
}

pub(crate) fn cmd_gate_list(
    repo: &Path,
    config_rel: &str,
    tier_raw: &str,
    base: &str,
    run_all: bool,
    json: bool,
) -> Result<()> {
    let (_, cfg) = load_gate_config(repo, config_rel)?;
    let specs = cfg.resolve_checks()?;
    let tier = GateTier::parse(tier_raw)?;
    let merge_base = resolve_merge_base(repo, base);
    let changed = collect_changed_files(repo, &merge_base);
    let selected = select_gate_checks(&specs, tier, &changed, run_all)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&selected)?);
    } else {
        println!(
            "fleet gate list: tier={} selected={} changed_files={}",
            tier.as_str(),
            selected.len(),
            changed.len()
        );
        for s in &selected {
            println!(
                "  [{:10}] {:28} cache={:?} cost={}s cwd={} :: {}",
                s.tier.as_str(),
                s.name,
                s.cache,
                s.cost_hint_s,
                s.cwd,
                s.run
            );
        }
    }
    Ok(())
}

fn resolve_hostname() -> String {
    if let Ok(raw) = std::env::var("FLEET_HOSTNAME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(raw) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn is_full_git_sha(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Debug, Clone)]
pub(crate) struct GateRunOpts<'a> {
    pub repo: &'a Path,
    pub config_rel: &'a str,
    pub tier_raw: &'a str,
    pub base: &'a str,
    pub run_all: bool,
    pub local: bool,
    pub output: GateOutputMode,
    pub workers_opt: Option<usize>,
    pub cache_dir_opt: Option<&'a str>,
}

fn resolve_offload_resources(
    opts: &GateRunOpts<'_>,
    tier: GateTier,
    merge_base: &str,
) -> GateOffloadResources {
    let Ok((_, cfg)) = load_gate_config(opts.repo, opts.config_rel) else {
        return GateOffloadResources {
            cpus: 4,
            memory_mb: 4096,
        };
    };
    let Ok(specs) = cfg.resolve_checks() else {
        return GateOffloadResources {
            cpus: 4,
            memory_mb: 4096,
        };
    };
    let changed = collect_changed_files(opts.repo, merge_base);
    let Ok(selected) = select_gate_checks(&specs, tier, &changed, opts.run_all) else {
        return GateOffloadResources {
            cpus: 4,
            memory_mb: 4096,
        };
    };
    compute_remote_offload_resources(&selected)
}

fn run_remote_offload(opts: &GateRunOpts<'_>, tier: GateTier, backends: &[String]) -> Result<()> {
    let host_list = backends.join(", ");
    let resolved_merge_base = git_lines(opts.repo, &["merge-base", opts.base, "HEAD"])
        .ok()
        .and_then(|lines| lines.into_iter().next())
        .filter(|sha| is_full_git_sha(sha));
    let merge_base = resolved_merge_base.as_deref().unwrap_or(opts.base);
    let resources = resolve_offload_resources(opts, tier, merge_base);
    eprintln!(
        "fleet gate: offloading clean HEAD on lab to remote backend ({host_list}) [{}c/{}MB] via `fleet job run`",
        resources.cpus, resources.memory_mb
    );
    let repo_str = opts.repo.to_string_lossy();
    let offload_args = build_remote_offload_args(&GateOffloadCommandSpec {
        repo: &repo_str,
        config_rel: opts.config_rel,
        tier_raw: opts.tier_raw,
        base: opts.base,
        git_base_sha: resolved_merge_base.as_deref(),
        run_all: opts.run_all,
        output: opts.output,
        workers_opt: opts.workers_opt,
        cache_dir_opt: opts.cache_dir_opt,
        cpus: resources.cpus,
        memory_mb: resources.memory_mb,
    });
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fleet"));
    let status = Command::new(&exe)
        .args(&offload_args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("spawn offloaded `{} job run`", exe.display()))?;
    if status.success() {
        return Ok(());
    }
    if let Some(code) = status.code() {
        std::process::exit(code);
    }
    anyhow::bail!("offloaded `fleet job run` terminated by signal");
}

fn resolve_execution_target_for_run(
    opts: &GateRunOpts<'_>,
    dirty: &[String],
) -> GateExecutionTarget {
    let fleet_cfg = crate::commands::load_config_or_default();
    let remote_backends = enabled_remote_backends(&fleet_cfg.backends);
    let hostname = resolve_hostname();
    let job_task_env = std::env::var("JOB_TASK").ok();
    let local_env = std::env::var("FLEET_GATE_LOCAL").ok();
    resolve_gate_execution_target(&GateExecutionContext {
        hostname: &hostname,
        job_task_env: job_task_env.as_deref(),
        local_flag: opts.local,
        local_env: local_env.as_deref(),
        remote_backends: &remote_backends,
        dirty_files: dirty,
    })
}

fn emit_gate_run_report(report: &GateRunReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    for failed_item in report
        .results
        .iter()
        .filter(|r| r.status == GateCheckStatus::Fail)
    {
        println!("\n===== FAIL {} =====", failed_item.name);
        let lines: Vec<&str> = failed_item.output.trim_end().lines().collect();
        for line in &lines[lines.len().saturating_sub(40)..] {
            println!("{line}");
        }
    }
    let elapsed_str = format_secs(report.elapsed_ms);
    if report.ok {
        println!(
            "fleet gate ({}): PASS ({} checks, {} cached, {elapsed_str}s)",
            report.tier.as_str(),
            report.checks_run,
            report.cache_hits
        );
    } else {
        println!(
            "\nfleet gate ({}): FAILED ({} failed / {} checks, {elapsed_str}s)",
            report.tier.as_str(),
            report.failed,
            report.checks_run
        );
    }
    Ok(())
}

fn sort_checks_by_cost_asc(checks: &mut [GateCheckSpec]) {
    checks.sort_by(|a, b| {
        a.cost_hint_s
            .cmp(&b.cost_hint_s)
            .then_with(|| a.name.cmp(&b.name))
    });
}

#[allow(clippy::too_many_arguments)]
fn execute_selected_checks(
    selected: Vec<GateCheckSpec>,
    workers: usize,
    repo: &Path,
    merge_base: &str,
    cache_dir: Option<&Path>,
    tracked: &[String],
    dirty: &[String],
    json: bool,
    effective_quiet: bool,
) -> Vec<GateCheckResult> {
    let abort_slow = Arc::new(AtomicBool::new(false));
    let mut results = Vec::with_capacity(selected.len());
    let (mut exclusive, mut parallel): (Vec<_>, Vec<_>) =
        selected.into_iter().partition(|s| s.exclusive);
    sort_checks_by_cost_asc(&mut parallel);
    sort_checks_by_cost_asc(&mut exclusive);

    results.extend(run_parallel_checks(
        parallel,
        workers,
        repo,
        merge_base,
        cache_dir.map(Path::to_path_buf),
        tracked.to_vec(),
        dirty.to_vec(),
        &abort_slow,
        json,
        effective_quiet,
    ));

    for spec in &exclusive {
        let res = if abort_slow.load(Ordering::Relaxed) {
            GateCheckResult {
                name: spec.name.clone(),
                tier: spec.tier,
                status: GateCheckStatus::Skipped,
                exit_code: None,
                cached: false,
                elapsed_ms: 0,
                output: "skipped after earlier failure".to_owned(),
            }
        } else {
            run_one_check(
                repo,
                spec,
                merge_base,
                cache_dir,
                tracked,
                dirty,
                &abort_slow,
            )
        };
        if res.status == GateCheckStatus::Fail {
            abort_slow.store(true, Ordering::Relaxed);
        }
        print_check_line(&res, json, effective_quiet);
        results.push(res);
    }

    results
}

pub(crate) fn cmd_gate_run(opts: &GateRunOpts<'_>) -> Result<()> {
    let started = Instant::now();
    let tier = GateTier::parse(opts.tier_raw)?;
    let dirty = collect_dirty_files(opts.repo);
    let target = resolve_execution_target_for_run(opts, &dirty);

    match &target {
        GateExecutionTarget::RefuseDirtyOnWorkstation {
            dirty_count,
            backends,
        } => {
            let hosts = backends.join("/");
            anyhow::bail!(
                "refusing to run `fleet gate run` locally on lab with {dirty_count} dirty file(s) (heavy checks saturate lab CPU).\n\
                 Commit your changes so `fleet gate run` auto-offloads to {hosts}, OR pass `--local` (capped to {WORKSTATION_DEFAULT_MAX_WORKERS} workers) only for fast changed-file checks."
            );
        }
        GateExecutionTarget::RemoteOffload { backends } => {
            return run_remote_offload(opts, tier, backends);
        }
        GateExecutionTarget::InsideFleetSandbox
        | GateExecutionTarget::LocalWorkstationCapped { .. } => {}
    }

    let (json, quiet_pass) = match opts.output {
        GateOutputMode::Json => (true, false),
        GateOutputMode::Human { quiet_pass } => (false, quiet_pass),
    };
    let (cfg_path, cfg) = load_gate_config(opts.repo, opts.config_rel)?;
    let specs = cfg.resolve_checks()?;
    let merge_base = resolve_merge_base(opts.repo, opts.base);
    let changed = collect_changed_files(opts.repo, &merge_base);
    let selected = select_gate_checks(&specs, tier, &changed, opts.run_all)?;
    let tracked = git_lines(opts.repo, &["ls-files"]).unwrap_or_default();
    let effective_quiet = quiet_pass || cfg.defaults.quiet_pass;
    let cache_dir = Some(default_gate_cache_dir(
        opts.repo,
        opts.cache_dir_opt.or(cfg.defaults.cache_dir.as_deref()),
    ));
    let avail = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    let workers = resolve_gate_workers(&target, opts.workers_opt, cfg.defaults.workers, avail);

    let results = execute_selected_checks(
        selected,
        workers,
        opts.repo,
        &merge_base,
        cache_dir.as_deref(),
        &tracked,
        &dirty,
        json,
        effective_quiet,
    );

    let failed = results
        .iter()
        .filter(|r| r.status == GateCheckStatus::Fail)
        .count();
    let cache_hits = results.iter().filter(|r| r.cached).count();
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
    let report = GateRunReport {
        ok: failed == 0,
        tier,
        config: cfg_path.display().to_string(),
        changed_files: changed.len(),
        checks_run: results.len(),
        cache_hits,
        failed,
        elapsed_ms,
        results,
    };

    emit_gate_run_report(&report, json)?;
    if !report.ok {
        anyhow::bail!("fleet gate failed ({failed} check(s))");
    }
    Ok(())
}

pub(crate) fn cmd_gate_fix(
    repo: &Path,
    config_rel: &str,
    tier_raw: &str,
    base: &str,
    run_all: bool,
    json: bool,
) -> Result<()> {
    let started = Instant::now();
    let (cfg_path, cfg) = load_gate_config(repo, config_rel)?;
    let specs = cfg.resolve_checks()?;
    let tier = GateTier::parse(tier_raw)?;
    let merge_base = resolve_merge_base(repo, base);
    let changed = collect_changed_files(repo, &merge_base);
    let selected: Vec<_> = select_gate_checks(&specs, tier, &changed, run_all)?
        .into_iter()
        .filter(|s| s.autofix.is_some())
        .collect();

    let mut results = Vec::with_capacity(selected.len());
    for spec in &selected {
        let Some(cmd_raw) = spec.autofix.as_deref() else {
            continue;
        };
        let cmd_str = cmd_raw.replace("{base}", &merge_base);
        let work_dir = repo.join(&spec.cwd);
        let t0 = Instant::now();
        let mut command = Command::new("bash");
        command.arg("-lc").arg(&cmd_str).current_dir(&work_dir);
        for (k, v) in &spec.env {
            command.env(k, v);
        }
        let out = command.output();
        let duration_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(0);
        let (ok, output) = match out {
            Ok(o) => {
                let mut combined = String::from_utf8_lossy(&o.stdout).into_owned();
                combined.push_str(&String::from_utf8_lossy(&o.stderr));
                (o.status.success(), combined)
            }
            Err(e) => (false, format!("spawn failed: {e}")),
        };
        if !json {
            let status = if ok { "FIXED" } else { "FAIL" };
            println!("[{status}] {} ({}s)", spec.name, format_secs(duration_ms));
            if !ok {
                println!("{}", output.trim_end());
            }
        }
        results.push(serde_json::json!({
            "name": spec.name,
            "ok": ok,
            "duration_ms": duration_ms,
            "autofix": cmd_str,
            "output": output,
        }));
    }

    let failed = results.iter().filter(|r| r["ok"] != true).count();
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": failed == 0,
                "tier": tier,
                "config": cfg_path.display().to_string(),
                "fixed": results.len().saturating_sub(failed),
                "failed": failed,
                "elapsed_ms": elapsed_ms,
                "results": results,
            }))?
        );
    } else {
        println!(
            "fleet gate fix ({}): {} ({} autofix check(s), {}s)",
            tier.as_str(),
            if failed == 0 { "OK" } else { "FAILED" },
            results.len(),
            format_secs(elapsed_ms)
        );
    }
    if failed > 0 {
        anyhow::bail!("fleet gate fix failed ({failed} check(s))");
    }
    Ok(())
}

fn detect_repo_stacks(repo: &Path, explicit: Option<&str>) -> (Vec<String>, bool, bool) {
    let has_workflows = repo.join(".github/workflows").is_dir();
    let has_sim_toml = repo.join("sim.toml").is_file();
    if let Some(raw) = explicit {
        let stacks = raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        return (stacks, has_workflows, has_sim_toml);
    }
    let mut stacks = Vec::new();
    if repo.join("Cargo.toml").is_file() {
        stacks.push("rust".to_owned());
    }
    if repo.join("pyproject.toml").is_file()
        || repo.join("requirements.txt").is_file()
        || repo.join("be/pyproject.toml").is_file()
    {
        stacks.push("python".to_owned());
    }
    if repo.join("ui/package.json").is_file() {
        stacks.push("nextjs".to_owned());
    }
    if repo.join("Dockerfile").is_file() || repo.join("docker-compose.yml").is_file() {
        stacks.push("docker".to_owned());
    }
    (stacks, has_workflows, has_sim_toml)
}

pub(crate) fn cmd_gate_init(
    repo: &Path,
    stack_opt: Option<&str>,
    write: bool,
    force: bool,
) -> Result<()> {
    let (stacks_owned, has_workflows, has_sim_toml) = detect_repo_stacks(repo, stack_opt);
    let stack_refs: Vec<&str> = stacks_owned.iter().map(String::as_str).collect();
    let (checks_toml, tg_toml) = scaffold_gate_files(&stack_refs, has_workflows, has_sim_toml);

    if !write {
        println!("# --- checks.toml ---\n{checks_toml}");
        println!("# --- .test-guard.toml ---\n{tg_toml}");
        println!("# Pass --write to save both files into {}", repo.display());
        return Ok(());
    }

    for (rel, body) in [("checks.toml", checks_toml), (".test-guard.toml", tg_toml)] {
        let path = repo.join(rel);
        if path.exists() && !force {
            println!(
                "exists (kept, pass --force to overwrite): {}",
                path.display()
            );
        } else {
            std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
            println!("wrote {}", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) -> Result<()> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    #[test]
    fn canonical_gate_repo_slug_resolves_worktrees_and_fleet_git_mirrors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("acme-app");
        std::fs::create_dir_all(&repo)?;
        std::fs::write(repo.join("README.md"), "hi\n")?;
        git_ok(&repo, &["init", "-q"])?;
        git_ok(&repo, &["add", "README.md"])?;
        git_ok(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "init",
            ],
        )?;

        // Linked worktree under .worktrees/<branch> must map back to canonical repo name.
        let linked_wt = repo.join(".worktrees/feature-abc");
        let linked_wt_s = linked_wt.to_string_lossy().into_owned();
        git_ok(
            &repo,
            &["worktree", "add", "--detach", &linked_wt_s, "HEAD"],
        )?;
        assert_eq!(canonical_gate_repo_slug(&linked_wt), "acme-app");

        // Ephemeral worktree from `~/.cache/fleet-git/<slug>/mirror.git` must map back to `<slug>`.
        let mirror_parent = dir.path().join("fleet-git/my-service");
        let mirror = mirror_parent.join("mirror.git");
        std::fs::create_dir_all(&mirror)?;
        git_ok(&mirror, &["init", "--bare", "-q"])?;
        let mirror_s = mirror.to_string_lossy().into_owned();
        git_ok(&repo, &["push", "-q", &mirror_s, "HEAD:refs/heads/main"])?;
        let run_wt = mirror_parent.join("runs/wt.abc123");
        let run_wt_s = run_wt.to_string_lossy().into_owned();
        git_ok(&mirror, &["worktree", "add", "--detach", &run_wt_s, "main"])?;
        assert_eq!(canonical_gate_repo_slug(&run_wt), "my-service");
        Ok(())
    }

    #[test]
    fn tree_cache_key_incorporates_env_and_expanded_base() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("demo");
        std::fs::create_dir_all(&repo)?;
        std::fs::write(repo.join("a.py"), "x = 1\n")?;
        git_ok(&repo, &["init", "-q"])?;
        git_ok(&repo, &["add", "a.py"])?;
        git_ok(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "init",
            ],
        )?;
        let tracked = vec!["a.py".to_owned()];
        let mut spec = GateCheckSpec {
            name: "lint".to_owned(),
            tier: GateTier::Land,
            cwd: ".".to_owned(),
            inputs: vec!["a.py".to_owned()],
            run: "check --base {base}".to_owned(),
            autofix: None,
            cache: GateCacheMode::TreeHash,
            exclusive: false,
            abort_on_fast_fail: false,
            cost_hint_s: 1,
            cpus: None,
            memory_mb: None,
            env: BTreeMap::new(),
        };

        let k1 = compute_tree_cache_key(&repo, &spec, "base-aaa", &tracked, &[]);
        let k2 = compute_tree_cache_key(&repo, &spec, "base-bbb", &tracked, &[]);
        assert!(k1.is_some());
        assert_ne!(
            k1, k2,
            "different {{base}} values must not collide in cache"
        );

        spec.env.insert("STRICT".to_owned(), "1".to_owned());
        let k3 = compute_tree_cache_key(&repo, &spec, "base-aaa", &tracked, &[]);
        assert_ne!(
            k1, k3,
            "different spec.env values must not collide in cache"
        );
        Ok(())
    }

    fn make_check(name: &str, run: &str, exclusive: bool, cost_hint_s: u32) -> GateCheckSpec {
        GateCheckSpec {
            name: name.to_owned(),
            tier: GateTier::Land,
            cwd: ".".to_owned(),
            inputs: Vec::new(),
            run: run.to_owned(),
            autofix: None,
            cache: GateCacheMode::None,
            exclusive,
            abort_on_fast_fail: exclusive,
            cost_hint_s,
            cpus: None,
            memory_mb: None,
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn fast_parallel_failure_skips_exclusive_checks_before_execution() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("exclusive-ran.marker");
        let slow_cmd = format!("touch '{}' && sleep 5", marker.display());
        // Pass exclusive check first (higher cost) to ensure ordering is enforced regardless of input order.
        let selected = vec![
            make_check("slow-exclusive", &slow_cmd, true, 60),
            make_check("fast-parallel-fail", "echo lint-err >&2; exit 1", false, 1),
        ];

        let t0 = Instant::now();
        let results =
            execute_selected_checks(selected, 2, dir.path(), "HEAD", None, &[], &[], true, true);
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "fail-fast must abort before slow exclusive runs (took {elapsed:?})"
        );
        assert!(
            !marker.exists(),
            "exclusive check must never execute after a parallel check fails"
        );

        let fast = results
            .iter()
            .find(|r| r.name == "fast-parallel-fail")
            .context("missing fast-parallel-fail result")?;
        let excl = results
            .iter()
            .find(|r| r.name == "slow-exclusive")
            .context("missing slow-exclusive result")?;
        assert_eq!(fast.status, GateCheckStatus::Fail);
        assert_eq!(excl.status, GateCheckStatus::Skipped);
        assert_eq!(serde_json::to_value(excl.status)?, "skipped");
        Ok(())
    }

    #[test]
    fn parallel_runs_before_exclusive_in_ascending_cost_order_and_exclusive_fails_fast()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let order_log = dir.path().join("order.log");
        let skipped_marker = dir.path().join("excl-slow-ran.marker");
        let selected = vec![
            make_check(
                "excl-slow",
                &format!("touch '{}'", skipped_marker.display()),
                true,
                50,
            ),
            make_check(
                "excl-fast-fail",
                &format!("echo excl-fast >> '{}' && exit 1", order_log.display()),
                true,
                10,
            ),
            make_check(
                "par-fast",
                &format!("echo par-fast >> '{}'", order_log.display()),
                false,
                1,
            ),
        ];

        let results =
            execute_selected_checks(selected, 1, dir.path(), "HEAD", None, &[], &[], true, true);

        let lines: Vec<String> = std::fs::read_to_string(&order_log)?
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            lines,
            vec!["par-fast".to_owned(), "excl-fast".to_owned()],
            "parallel must run before exclusive, and exclusive must sort ascending by cost_hint_s"
        );
        assert!(
            !skipped_marker.exists(),
            "later exclusive check must be skipped after earlier exclusive failure"
        );

        let excl_slow = results
            .iter()
            .find(|r| r.name == "excl-slow")
            .context("missing excl-slow result")?;
        assert_eq!(excl_slow.status, GateCheckStatus::Skipped);
        Ok(())
    }
}
