use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use crate::config::BackendRole;
use crate::config::ThroughputConfig;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Priority {
    Background,
    Normal,
    Interactive,
    Critical,
}

impl Priority {
    const fn base_weight(self) -> f64 {
        match self {
            Self::Background => 1.0,
            Self::Normal => 2.0,
            Self::Interactive => 4.0,
            Self::Critical => 8.0,
        }
    }
}

/// Fallback CPU critical temperature (Celsius) when hwmon does not expose `temp*_crit`/`temp*_max`.
pub const DEFAULT_TEMP_CRIT_C: f64 = 105.0;
/// Thermal headroom (`crit - temp`) at or below which a host is classified `NodeHealth::Critical`.
pub const THERMAL_CRITICAL_HEADROOM_C: f64 = 8.0;
/// Thermal headroom (`crit - temp`) at or below which a host is classified `NodeHealth::Warning`.
pub const THERMAL_WARNING_HEADROOM_C: f64 = 16.0;
/// Thermal headroom (`crit - temp`) at or below which unpinned admission is rejected outright.
pub const THERMAL_REJECT_HEADROOM_C: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BackendAvailability {
    Disabled,
    Offline,
    Draining,
    #[default]
    Online,
}

impl BackendAvailability {
    pub const fn from_flags(enabled: bool, online: bool, draining: bool) -> Self {
        if !enabled {
            Self::Disabled
        } else if !online {
            Self::Offline
        } else if draining {
            Self::Draining
        } else {
            Self::Online
        }
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online | Self::Draining)
    }

    pub const fn is_draining(self) -> bool {
        matches!(self, Self::Draining)
    }

    pub const fn is_admittable(self) -> bool {
        matches!(self, Self::Online)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BackendTelemetry {
    pub name: String,
    pub availability: BackendAvailability,
    #[serde(default)]
    pub role: BackendRole,
    pub budget_cpus: u32,
    pub used_cpus: u32,
    pub budget_memory_mb: u64,
    pub used_memory_mb: u64,
    pub used_jobs: u32,
    pub max_jobs: Option<u32>,
    pub host_reserve_mb: u64,
    #[serde(default)]
    pub total_memory_mb: u64,
    pub available_memory_mb: u64,
    pub starting_unresident_mb: u64,
    pub cpu_pct: f64,
    #[serde(default)]
    pub load1: f64,
    #[serde(default)]
    pub load5: f64,
    #[serde(default)]
    pub load15: f64,
    pub cpu_pressure: f64,
    pub memory_pressure: f64,
    pub io_pressure: f64,
    #[serde(default)]
    pub disk_total_mb: u64,
    pub disk_free_mb: u64,
    pub temp_c: Option<f64>,
    #[serde(default)]
    pub temp_crit_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_warn_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_crit_override_c: Option<f64>,
    #[serde(default)]
    pub throttle_count: Option<u64>,
    pub ssh_rtt_ms: Option<u32>,
    pub capabilities: BTreeSet<String>,
    pub warm_bases: BTreeSet<String>,
}

impl BackendTelemetry {
    pub const fn is_enabled(&self) -> bool {
        self.availability.is_enabled()
    }

    pub const fn is_online(&self) -> bool {
        self.availability.is_online()
    }

    pub const fn is_draining(&self) -> bool {
        self.availability.is_draining()
    }
}

/// Returns the effective critical temperature (Celsius) for a backend, falling back to
/// `DEFAULT_TEMP_CRIT_C` (105.0C) when hwmon did not report a plausible `temp*_crit`/`temp*_max`.
pub fn effective_temp_crit_c(backend: &BackendTelemetry) -> f64 {
    backend
        .temp_crit_c
        .filter(|c| c.is_finite() && (60.0..=140.0).contains(c))
        .unwrap_or(DEFAULT_TEMP_CRIT_C)
}

/// Returns remaining thermal headroom (`crit_c - temp_c`) in Celsius, if a live temperature exists.
pub fn thermal_headroom_c(backend: &BackendTelemetry) -> Option<f64> {
    let temp = backend.temp_c.filter(|t| t.is_finite())?;
    Some(effective_temp_crit_c(backend) - temp)
}

/// Returns the effective temperature (Celsius) at which a backend is classified `NodeHealth::Warning`.
pub fn effective_temp_warn_threshold_c(backend: &BackendTelemetry) -> f64 {
    backend
        .temp_warn_c
        .filter(|c| c.is_finite() && (30.0..=140.0).contains(c))
        .unwrap_or_else(|| effective_temp_crit_c(backend) - THERMAL_WARNING_HEADROOM_C)
}

/// Returns the effective temperature (Celsius) at which a backend is classified `NodeHealth::Critical`.
pub fn effective_temp_crit_threshold_c(backend: &BackendTelemetry) -> f64 {
    backend
        .temp_crit_override_c
        .filter(|c| c.is_finite() && (30.0..=140.0).contains(c))
        .unwrap_or_else(|| effective_temp_crit_c(backend) - THERMAL_CRITICAL_HEADROOM_C)
}

/// Returns the effective temperature (Celsius) at which unpinned admission is rejected.
pub fn effective_temp_reject_threshold_c(backend: &BackendTelemetry) -> f64 {
    backend
        .temp_crit_override_c
        .filter(|c| c.is_finite() && (30.0..=140.0).contains(c))
        .unwrap_or_else(|| effective_temp_crit_c(backend) - THERMAL_REJECT_HEADROOM_C)
}

/// Monotonic thermal proximity penalty: rises smoothly as temperature approaches the warning
/// threshold, and applies a steep critical penalty (40+) at or above the critical threshold so
/// healthy nodes win even over warm-base locality.
pub fn thermal_proximity_penalty(backend: &BackendTelemetry) -> f64 {
    let Some(temp) = backend.temp_c.filter(|t| t.is_finite()) else {
        return 0.0;
    };
    let crit_thresh = effective_temp_crit_threshold_c(backend);
    let warn_thresh = effective_temp_warn_threshold_c(backend).min(crit_thresh);
    let ramp_span = 30.0 - THERMAL_WARNING_HEADROOM_C;
    let ramp_start = warn_thresh - ramp_span;
    if temp >= crit_thresh {
        40.0 + (temp - crit_thresh).max(0.0) * 5.0
    } else if temp >= warn_thresh {
        let span = (crit_thresh - warn_thresh).max(1.0);
        let frac = ((temp - warn_thresh) / span).clamp(0.0, 1.0);
        4.0 + frac * 16.0
    } else if temp > ramp_start {
        ((temp - ramp_start) / ramp_span) * 4.0
    } else {
        0.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlacementRequest {
    pub cpus: u32,
    pub memory_mb: u64,
    pub base_key: Option<String>,
    pub required_capabilities: BTreeSet<String>,
    pub priority: Priority,
    pub queued_secs: u64,
    #[serde(default)]
    pub pinned_backend: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum AdmissionVerdict {
    Admitted { score: f64, warm_base_hit: bool },
    Rejected { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlacementDecision {
    pub selected: Option<String>,
    pub score: Option<f64>,
    pub warm_base_hit: bool,
    pub rejections: Vec<(String, String)>,
}

fn check_admission_guards(
    backend: &BackendTelemetry,
    req: &PlacementRequest,
    limits: &ThroughputConfig,
) -> Result<(u32, u64), String> {
    match backend.availability {
        BackendAvailability::Disabled => return Err("backend disabled".to_owned()),
        BackendAvailability::Draining => return Err("backend draining".to_owned()),
        BackendAvailability::Offline => return Err("backend offline".to_owned()),
        BackendAvailability::Online => {}
    }
    let is_pinned = req.pinned_backend.as_deref() == Some(backend.name.as_str());
    if let Some(ref pinned) = req.pinned_backend
        && !is_pinned
    {
        return Err(format!("pinned to backend '{pinned}'"));
    }
    for cap in &req.required_capabilities {
        if !backend.capabilities.contains(cap) {
            return Err(format!("missing capability '{cap}'"));
        }
    }
    if limits.thermal_guard
        && !is_pinned
        && let Some(temp) = backend.temp_c.filter(|t| t.is_finite())
    {
        let reject_thresh = effective_temp_reject_threshold_c(backend);
        if temp >= reject_thresh {
            let crit = effective_temp_crit_c(backend);
            let headroom = crit - temp;
            return Err(format!(
                "thermal limit exceeded ({temp:.1}C >= {reject_thresh:.1}C; headroom {headroom:.1}C / crit {crit:.1}C)"
            ));
        }
    }
    if let Some(max_jobs) = backend.max_jobs
        && backend.used_jobs >= max_jobs
    {
        return Err(format!(
            "max_jobs reached ({}/{max_jobs})",
            backend.used_jobs
        ));
    }
    let free_cpus = backend.budget_cpus.saturating_sub(backend.used_cpus);
    if req.cpus > free_cpus {
        return Err(format!(
            "insufficient budget CPUs (need {}, free {free_cpus})",
            req.cpus
        ));
    }
    let free_budget_mb = backend
        .budget_memory_mb
        .saturating_sub(backend.used_memory_mb);
    if req.memory_mb > free_budget_mb {
        return Err(format!(
            "insufficient budget memory (need {} MB, free {free_budget_mb} MB)",
            req.memory_mb
        ));
    }
    if backend.host_reserve_mb > 0 {
        let usable_host_mb = backend
            .available_memory_mb
            .saturating_sub(backend.host_reserve_mb)
            .saturating_sub(backend.starting_unresident_mb);
        if req.memory_mb > usable_host_mb {
            return Err(format!(
                "insufficient host memory after reserve (need {} MB, free {usable_host_mb} MB)",
                req.memory_mb
            ));
        }
        if backend.memory_pressure >= limits.memory_pressure_limit {
            return Err(format!(
                "memory pressure {:.2}% >= {:.2}%",
                backend.memory_pressure, limits.memory_pressure_limit
            ));
        }
        if backend.cpu_pressure >= limits.cpu_pressure_limit {
            return Err(format!(
                "CPU pressure {:.2}% >= {:.2}%",
                backend.cpu_pressure, limits.cpu_pressure_limit
            ));
        }
        if backend.io_pressure >= limits.io_pressure_limit {
            return Err(format!(
                "I/O pressure {:.2}% >= {:.2}%",
                backend.io_pressure, limits.io_pressure_limit
            ));
        }
        if backend.disk_free_mb < limits.disk_reserve_mb {
            return Err(format!(
                "disk free {} MB < reserve {} MB",
                backend.disk_free_mb, limits.disk_reserve_mb
            ));
        }
    }
    Ok((free_cpus, free_budget_mb))
}

/// Evaluates whether `backend` can admit `req` under `limits` and computes its placement score.
/// Higher score wins: prioritizes warm-base locality, lower host pressure, balanced headroom,
/// and low transport latency.
pub fn evaluate_backend(
    backend: &BackendTelemetry,
    req: &PlacementRequest,
    limits: &ThroughputConfig,
) -> AdmissionVerdict {
    let (free_cpus, free_budget_mb) = match check_admission_guards(backend, req, limits) {
        Ok(headroom) => headroom,
        Err(reason) => return AdmissionVerdict::Rejected { reason },
    };
    let _ = free_cpus;

    let warm_base_hit = req
        .base_key
        .as_deref()
        .is_some_and(|key| backend.warm_bases.contains(key));

    let budget_cpus_f = f64::from(backend.budget_cpus.max(1));
    let live_cpu_pct = if backend.cpu_pct.is_finite() {
        backend.cpu_pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let live_busy_cpus = budget_cpus_f * (live_cpu_pct / 100.0);
    let effective_used_cpus = f64::from(backend.used_cpus).max(live_busy_cpus);
    // Score current free utilization with a 50% post-placement projection so 16c peers
    // are not starved by static req/budget skew while heavy waves scale proportionally to 32c hosts.
    let projected_used_cpus = effective_used_cpus + (f64::from(req.cpus) * 0.5);
    let cpu_ratio = (1.0 - (projected_used_cpus / budget_cpus_f)).clamp(0.0, 1.0);

    #[allow(clippy::cast_precision_loss)]
    let mem_ratio =
        (free_budget_mb as f64 / (backend.budget_memory_mb.max(1)) as f64).clamp(0.0, 1.0);

    // Tiny scale tie-breaker (<= 0.32 pts) so larger idle nodes win pure ties without starving
    // smaller peers (previously +0.15/core and req.cpus/budget_cpus gave 32c a +4pt static lead).
    let scale_tiebreak = f64::from(backend.budget_cpus.min(64)) * 0.005;
    let headroom_score = (cpu_ratio * 40.0) + (mem_ratio * 10.0) + scale_tiebreak;
    let warm_bonus = if warm_base_hit { 35.0 } else { 0.0 };
    let live_cpu_penalty = (live_cpu_pct / 100.0) * 15.0;
    let thermal_penalty = if limits.thermal_guard {
        thermal_proximity_penalty(backend)
    } else {
        0.0
    };
    let pressure_penalty = (backend.cpu_pressure * 0.5)
        + (backend.memory_pressure * 5.0)
        + (backend.io_pressure * 1.5);
    // Keep LAN/Tailscale RTT differences gentle (45ms vs 75ms = 0.15 pts) while still penalizing WAN latency.
    let rtt_penalty = f64::from(backend.ssh_rtt_ms.unwrap_or(0)).min(200.0) * 0.005;

    let score = (warm_bonus + headroom_score
        - live_cpu_penalty
        - thermal_penalty
        - pressure_penalty
        - rtt_penalty)
        .max(0.0);
    AdmissionVerdict::Admitted {
        score,
        warm_base_hit,
    }
}

const fn role_precedence(role: BackendRole) -> u8 {
    match role {
        BackendRole::Primary => 0,
        BackendRole::Overflow => 1,
    }
}

/// Deterministically selects the best backend for `req`.
///
/// Unpinned requests strictly prefer `BackendRole::Primary` over `BackendRole::Overflow`
/// and only fall back to `Overflow` when no `Primary` backend can admit the request.
/// Within the winning tier, higher score wins and ties break lexicographically by name.
pub fn select_backend(
    backends: &[BackendTelemetry],
    req: &PlacementRequest,
    limits: &ThroughputConfig,
) -> PlacementDecision {
    let mut best: Option<(&str, BackendRole, f64, bool)> = None;
    let mut rejections = Vec::new();

    for backend in backends {
        match evaluate_backend(backend, req, limits) {
            AdmissionVerdict::Admitted {
                score,
                warm_base_hit,
            } => {
                let replace = match best {
                    None => true,
                    Some((best_name, best_role, best_score, _)) => {
                        let cur_rank = role_precedence(backend.role);
                        let best_rank = role_precedence(best_role);
                        cur_rank < best_rank
                            || (cur_rank == best_rank
                                && (score > best_score
                                    || ((score - best_score).abs() < f64::EPSILON
                                        && backend.name.as_str() < best_name)))
                    }
                };
                if replace {
                    best = Some((backend.name.as_str(), backend.role, score, warm_base_hit));
                }
            }
            AdmissionVerdict::Rejected { reason } => {
                rejections.push((backend.name.clone(), reason));
            }
        }
    }

    match best {
        Some((name, _, score, warm_base_hit)) => PlacementDecision {
            selected: Some(name.to_owned()),
            score: Some(score),
            warm_base_hit,
            rejections,
        },
        None => PlacementDecision {
            selected: None,
            score: None,
            warm_base_hit: false,
            rejections,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RankedBackend {
    pub name: String,
    #[serde(default)]
    pub role: BackendRole,
    pub score: f64,
    pub warm_base_hit: bool,
}

/// Returns all eligible online, non-critical backends not in `exclude`, ranked with
/// `BackendRole::Primary` ahead of `BackendRole::Overflow`, then by descending placement
/// score (ties break lexicographically by name).
pub fn rank_eligible_backends(
    backends: &[BackendTelemetry],
    req: &PlacementRequest,
    limits: &ThroughputConfig,
    exclude: &BTreeSet<String>,
    queued_jobs: u32,
) -> Vec<RankedBackend> {
    let mut ranked = Vec::new();
    for backend in backends {
        if exclude.contains(&backend.name) {
            continue;
        }
        if !backend.availability.is_admittable() {
            continue;
        }
        if classify_node_health_with_thermal(backend, queued_jobs, limits.thermal_guard)
            == NodeHealth::Critical
        {
            continue;
        }
        if let AdmissionVerdict::Admitted {
            score,
            warm_base_hit,
        } = evaluate_backend(backend, req, limits)
        {
            ranked.push(RankedBackend {
                name: backend.name.clone(),
                role: backend.role,
                score,
                warm_base_hit,
            });
        }
    }
    ranked.sort_by(|a, b| {
        role_precedence(a.role)
            .cmp(&role_precedence(b.role))
            .then_with(|| {
                if (a.score - b.score).abs() < f64::EPSILON {
                    a.name.cmp(&b.name)
                } else {
                    b.score.total_cmp(&a.score)
                }
            })
    });
    ranked
}

/// Priority + linear aging score so background jobs never starve under bursts.
pub fn queue_priority_score(priority: Priority, queued_secs: u64) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let aging = (queued_secs as f64) / 300.0; // +1.0 weight every 5 minutes waited
    priority.base_weight() + aging
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResourceSample {
    pub peak_memory_mb: u64,
    pub peak_cpus: f64,
    pub duration_secs: u64,
    pub oom_killed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SizingVerdict {
    WellSized,
    Oversized {
        recommended_memory_mb: u64,
        recommended_cpus: u32,
        reclaimable_memory_mb: u64,
    },
    Undersized {
        recommended_memory_mb: u64,
        recommended_cpus: u32,
        oom_events: u32,
    },
    InsufficientData,
}

/// Computes the minimum safe memory floor (MiB) from `samples` when OOM or near-OOM
/// (`>= 85%` of `configured_memory_mb`) history exists.
///
/// Works even with fewer than 5 samples so a single observed OOM immediately protects
/// subsequent runs unless `--no-auto-size` is explicitly requested.
#[must_use]
pub fn observed_safe_memory_floor_mb(
    configured_memory_mb: u64,
    samples: &[ResourceSample],
) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let has_oom = samples.iter().any(|s| s.oom_killed);
    let max_peak = samples.iter().map(|s| s.peak_memory_mb).max().unwrap_or(0);
    let near_oom = max_peak.saturating_mul(100) >= configured_memory_mb.saturating_mul(85);
    if !has_oom && !near_oom {
        return None;
    }
    let padded_peak = max_peak
        .saturating_mul(5)
        .div_ceil(4)
        .div_ceil(256)
        .saturating_mul(256)
        .max(512);
    let oom_bump = samples
        .iter()
        .filter(|s| s.oom_killed)
        .map(|s| s.peak_memory_mb)
        .max()
        .map_or(0, |m| {
            m.saturating_mul(3)
                .div_ceil(2)
                .div_ceil(256)
                .saturating_mul(256)
                .max(512)
        });
    Some(padded_peak.max(oom_bump))
}

/// Learns profile right-sizing from historical job telemetry (requires >= 5 samples).
pub fn recommend_sizing(
    configured_cpus: u32,
    configured_memory_mb: u64,
    samples: &[ResourceSample],
) -> SizingVerdict {
    if samples.len() < 5 {
        return SizingVerdict::InsufficientData;
    }

    let oom_events =
        u32::try_from(samples.iter().filter(|s| s.oom_killed).count()).unwrap_or(u32::MAX);
    let mut mems: Vec<u64> = samples.iter().map(|s| s.peak_memory_mb).collect();
    mems.sort_unstable();
    let p95_idx = ((mems.len() * 95).div_ceil(100))
        .saturating_sub(1)
        .min(mems.len() - 1);
    let p95_mem = mems[p95_idx];

    let mut cpus: Vec<f64> = samples
        .iter()
        .map(|s| {
            if s.peak_cpus.is_finite() {
                s.peak_cpus.max(0.1)
            } else {
                1.0
            }
        })
        .collect();
    cpus.sort_by(f64::total_cmp);
    let p95_cpu = cpus[p95_idx];

    // Add 25% safety headroom, rounded up to 256 MB increments (min 512 MB).
    let padded_mem = p95_mem.saturating_mul(5).div_ceil(4);
    let rec_mem = padded_mem.div_ceil(256).saturating_mul(256).max(512);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rec_cpus = (p95_cpu * 1.25).ceil().clamp(1.0, 128.0) as u32;

    if oom_events > 0 || p95_mem.saturating_mul(100) >= configured_memory_mb.saturating_mul(90) {
        let bumped_mem = rec_mem.max(configured_memory_mb.saturating_mul(3).div_ceil(2));
        return SizingVerdict::Undersized {
            recommended_memory_mb: bumped_mem,
            recommended_cpus: rec_cpus.max(configured_cpus),
            oom_events,
        };
    }

    if configured_memory_mb >= 1024
        && rec_mem.saturating_mul(100) <= configured_memory_mb.saturating_mul(60)
    {
        let reclaimable = configured_memory_mb.saturating_sub(rec_mem);
        return SizingVerdict::Oversized {
            recommended_memory_mb: rec_mem,
            recommended_cpus: rec_cpus.min(configured_cpus).max(1),
            reclaimable_memory_mb: reclaimable,
        };
    }

    SizingVerdict::WellSized
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum NodeHealth {
    Normal,
    Busy,
    Warning,
    Critical,
}

pub fn classify_node_health(backend: &BackendTelemetry, queued_jobs: u32) -> NodeHealth {
    classify_node_health_with_thermal(backend, queued_jobs, false)
}

pub fn classify_node_health_with_thermal(
    backend: &BackendTelemetry,
    queued_jobs: u32,
    thermal_guard: bool,
) -> NodeHealth {
    let thermal_critical = thermal_guard
        && backend
            .temp_c
            .filter(|t| t.is_finite())
            .is_some_and(|t| t >= effective_temp_crit_threshold_c(backend));
    let thermal_warning = thermal_guard
        && backend
            .temp_c
            .filter(|t| t.is_finite())
            .is_some_and(|t| t >= effective_temp_warn_threshold_c(backend));
    if !backend.is_online()
        || (backend.cpu_pct >= 98.0 && backend.cpu_pressure >= 30.0)
        || backend.cpu_pressure >= 50.0
        || backend.memory_pressure >= 10.0
        || backend.io_pressure >= 50.0
        || backend.disk_free_mb <= 100 * 1024
        || thermal_critical
    {
        return NodeHealth::Critical;
    }
    if backend.is_draining()
        || queued_jobs > 0
        || backend.cpu_pct >= 88.0
        || backend.cpu_pressure >= 25.0
        || backend.memory_pressure >= 5.0
        || backend.io_pressure >= 25.0
        || backend.disk_free_mb <= 150 * 1024
        || thermal_warning
    {
        return NodeHealth::Warning;
    }
    if backend.cpu_pct >= 60.0 {
        return NodeHealth::Busy;
    }
    NodeHealth::Normal
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum JobHealthClass {
    Active,
    WaitingExternal,
    SlowProgress,
    Looping,
    Starved,
    UnhealthyHost,
    Zombie,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobActivityObservation {
    pub process_alive: bool,
    pub host_online: bool,
    pub waiting_on_external: bool,
    pub queued_secs: u64,
    pub secs_since_progress: u64,
    pub repeated_failed_cmd_count: u32,
}

pub fn classify_job_health(
    obs: &JobActivityObservation,
    limits: &ThroughputConfig,
) -> JobHealthClass {
    if !obs.host_online {
        return JobHealthClass::UnhealthyHost;
    }
    if !obs.process_alive {
        return JobHealthClass::Zombie;
    }
    if obs.queued_secs >= limits.stall_timeout_secs {
        return JobHealthClass::Starved;
    }
    if obs.waiting_on_external {
        return JobHealthClass::WaitingExternal;
    }
    if obs.repeated_failed_cmd_count >= limits.loop_repeat_threshold {
        return JobHealthClass::Looping;
    }
    if obs.secs_since_progress >= limits.stall_timeout_secs {
        return JobHealthClass::SlowProgress;
    }
    JobHealthClass::Active
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Bottleneck {
    Healthy,
    OfflineBackends,
    HostPressure,
    MemoryBound,
    CpuBound,
    StuckAgents,
    QueueStarvation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ThroughputSummary {
    pub flow_score: u8,
    pub bottleneck: Bottleneck,
    pub online_backends: u32,
    pub total_backends: u32,
    pub queued_jobs: u32,
    pub stuck_jobs: u32,
}

pub fn analyze_throughput(
    backends: &[BackendTelemetry],
    job_classes: &[JobHealthClass],
    queued_jobs: u32,
    limits: &ThroughputConfig,
) -> ThroughputSummary {
    let total_backends = u32::try_from(backends.len()).unwrap_or(u32::MAX);
    let online_backends = u32::try_from(
        backends
            .iter()
            .filter(|b| b.is_online() && b.is_enabled())
            .count(),
    )
    .unwrap_or(0);
    let stuck_jobs = u32::try_from(
        job_classes
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    JobHealthClass::Looping
                        | JobHealthClass::SlowProgress
                        | JobHealthClass::Zombie
                        | JobHealthClass::UnhealthyHost
                )
            })
            .count(),
    )
    .unwrap_or(0);

    let critical_hosts = u32::try_from(
        backends
            .iter()
            .filter(|b| {
                b.is_online()
                    && classify_node_health_with_thermal(b, queued_jobs, limits.thermal_guard)
                        == NodeHealth::Critical
            })
            .count(),
    )
    .unwrap_or(0);
    let pressure_blocked = backends.iter().any(|b| {
        b.is_online()
            && (b.cpu_pressure >= limits.cpu_pressure_limit
                || b.memory_pressure >= limits.memory_pressure_limit
                || b.io_pressure >= limits.io_pressure_limit)
    });
    let mem_saturated = !backends.is_empty()
        && backends
            .iter()
            .all(|b| !b.is_online() || b.budget_memory_mb.saturating_sub(b.used_memory_mb) < 1024);
    let cpu_saturated = !backends.is_empty()
        && backends
            .iter()
            .all(|b| !b.is_online() || b.budget_cpus.saturating_sub(b.used_cpus) == 0);

    let bottleneck = if total_backends > 0 && online_backends == 0 {
        Bottleneck::OfflineBackends
    } else if stuck_jobs > 0 {
        Bottleneck::StuckAgents
    } else if pressure_blocked || critical_hosts > 0 {
        Bottleneck::HostPressure
    } else if queued_jobs > 0 && mem_saturated {
        Bottleneck::MemoryBound
    } else if queued_jobs > 0 && cpu_saturated {
        Bottleneck::CpuBound
    } else if queued_jobs > 0 {
        Bottleneck::QueueStarvation
    } else {
        Bottleneck::Healthy
    };

    let mut score: u8 = 100;
    if total_backends > 0 && online_backends < total_backends {
        score = score.saturating_sub(30);
    }
    if online_backends == 0 && total_backends > 0 {
        score = score.saturating_sub(50);
    }
    score = score.saturating_sub(
        u8::try_from(stuck_jobs.saturating_mul(15))
            .unwrap_or(60)
            .min(60),
    );
    if pressure_blocked || critical_hosts > 0 {
        score = score.saturating_sub(20);
    }
    score = score.saturating_sub(
        u8::try_from(queued_jobs.saturating_mul(5))
            .unwrap_or(25)
            .min(25),
    );

    ThroughputSummary {
        flow_score: score,
        bottleneck,
        online_backends,
        total_backends,
        queued_jobs,
        stuck_jobs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hot_lab_backend() -> BackendTelemetry {
        BackendTelemetry {
            name: "local".to_owned(),
            availability: BackendAvailability::Online,
            role: BackendRole::Primary,
            budget_cpus: 8,
            used_cpus: 0,
            budget_memory_mb: 24_576,
            used_memory_mb: 0,
            used_jobs: 0,
            max_jobs: Some(2),
            host_reserve_mb: 6_144,
            total_memory_mb: 64_198,
            available_memory_mb: 30_000,
            starting_unresident_mb: 0,
            cpu_pct: 25.0,
            load1: 2.0,
            load5: 2.0,
            load15: 2.0,
            cpu_pressure: 0.5,
            memory_pressure: 0.0,
            io_pressure: 1.0,
            disk_total_mb: 1_900_000,
            disk_free_mb: 1_000_000,
            temp_c: Some(115.0),
            temp_crit_c: Some(115.0),
            temp_warn_c: None,
            temp_crit_override_c: None,
            throttle_count: Some(100),
            ssh_rtt_ms: Some(0),
            capabilities: BTreeSet::new(),
            warm_bases: BTreeSet::new(),
        }
    }

    #[test]
    fn thermal_guard_disabled_by_default_admits_hot_lab_without_demotion() {
        let lab = hot_lab_backend();
        let req = PlacementRequest {
            cpus: 2,
            memory_mb: 2048,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Normal,
            queued_secs: 0,
            pinned_backend: None,
        };
        let default_limits = ThroughputConfig::default();
        assert!(!default_limits.thermal_guard);
        assert_eq!(classify_node_health(&lab, 0), NodeHealth::Normal);
        let decision = select_backend(std::slice::from_ref(&lab), &req, &default_limits);
        assert_eq!(decision.selected.as_deref(), Some("local"));

        let strict_limits = ThroughputConfig {
            thermal_guard: true,
            ..default_limits
        };
        assert_eq!(
            classify_node_health_with_thermal(&lab, 0, true),
            NodeHealth::Critical
        );
        let strict_decision = select_backend(std::slice::from_ref(&lab), &req, &strict_limits);
        assert!(strict_decision.selected.is_none());
    }

    fn mini_node(name: &str, cpus: u32, cpu_pct: f64, rtt_ms: u32) -> BackendTelemetry {
        BackendTelemetry {
            name: name.to_owned(),
            availability: BackendAvailability::Online,
            role: BackendRole::Primary,
            budget_cpus: cpus,
            used_cpus: 0,
            budget_memory_mb: 98_304,
            used_memory_mb: 0,
            used_jobs: 0,
            max_jobs: Some(8),
            host_reserve_mb: 4_096,
            total_memory_mb: 128_000,
            available_memory_mb: 98_304,
            starting_unresident_mb: 0,
            cpu_pct,
            load1: 0.5,
            load5: 0.5,
            load15: 0.5,
            cpu_pressure: 0.0,
            memory_pressure: 0.0,
            io_pressure: 0.0,
            disk_total_mb: 1_000_000,
            disk_free_mb: 500_000,
            temp_c: Some(55.0),
            temp_crit_c: Some(105.0),
            temp_warn_c: None,
            temp_crit_override_c: None,
            throttle_count: Some(0),
            ssh_rtt_ms: Some(rtt_ms),
            capabilities: BTreeSet::new(),
            warm_bases: BTreeSet::new(),
        }
    }

    #[test]
    fn nearly_idle_worker_a_beats_busier_worker_b_on_4c_4gb_job() {
        let worker_a = mini_node("worker-a", 16, 4.0, 75);
        let worker_b = mini_node("worker-b", 32, 12.0, 45);
        let req = PlacementRequest {
            cpus: 4,
            memory_mb: 4_096,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let decision = select_backend(&[worker_a, worker_b], &req, &ThroughputConfig::default());
        assert_eq!(decision.selected.as_deref(), Some("worker-a"));
    }

    #[test]
    fn eight_job_concurrent_burst_splits_fairly_across_worker_b_and_worker_a() {
        let mut nodes = vec![
            mini_node("worker-a", 16, 4.0, 75),
            mini_node("worker-b", 32, 4.0, 45),
        ];
        let req = PlacementRequest {
            cpus: 4,
            memory_mb: 4_096,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let limits = ThroughputConfig::default();
        let mut small_jobs = 0_u32;
        let mut large_jobs = 0_u32;
        for _ in 0..8 {
            let decision = select_backend(&nodes, &req, &limits);
            let chosen = decision.selected.as_deref().unwrap_or("");
            match chosen {
                "worker-a" => {
                    small_jobs += 1;
                    nodes[0].used_jobs += 1;
                    nodes[0].used_cpus += req.cpus;
                    nodes[0].used_memory_mb += req.memory_mb;
                }
                "worker-b" => {
                    large_jobs += 1;
                    nodes[1].used_jobs += 1;
                    nodes[1].used_cpus += req.cpus;
                    nodes[1].used_memory_mb += req.memory_mb;
                }
                other => unreachable!("unexpected backend {other}"),
            }
        }
        assert!(
            (3..=5).contains(&small_jobs),
            "expected worker-a to get 3..=5 of 8 burst jobs, got worker-a={small_jobs} worker-b={large_jobs}"
        );
        assert_eq!(small_jobs + large_jobs, 8);
    }

    #[test]
    fn rank_eligible_backends_orders_by_score_and_filters_unhealthy_or_excluded() {
        let mut offline = mini_node("offline-box", 32, 0.0, 10);
        offline.availability = BackendAvailability::Offline;
        let mut draining = mini_node("draining-box", 32, 0.0, 10);
        draining.availability = BackendAvailability::Draining;
        let mut disabled = mini_node("disabled-box", 32, 0.0, 10);
        disabled.availability = BackendAvailability::Disabled;
        let mut critical_cpu = mini_node("critical-box", 32, 96.0, 10);
        critical_cpu.cpu_pressure = 55.0;
        let busy = mini_node("worker-busy", 16, 40.0, 20);
        let idle = mini_node("worker-idle", 16, 5.0, 20);
        let excluded_idle = mini_node("local", 16, 1.0, 0);

        let req = PlacementRequest {
            cpus: 4,
            memory_mb: 4_096,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let exclude = BTreeSet::from(["local".to_owned()]);
        let ranked = rank_eligible_backends(
            &[
                offline,
                draining,
                disabled,
                critical_cpu,
                busy,
                idle,
                excluded_idle,
            ],
            &req,
            &ThroughputConfig::default(),
            &exclude,
            0,
        );
        let names: Vec<&str> = ranked.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["worker-idle", "worker-busy"]);
        assert!(ranked[0].score > ranked[1].score);
    }

    #[test]
    fn rank_eligible_backends_filters_thermally_critical_when_thermal_guard_enabled() {
        let hot = hot_lab_backend();
        let cool = mini_node("worker-cool", 16, 10.0, 30);
        let req = PlacementRequest {
            cpus: 2,
            memory_mb: 2_048,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let strict = ThroughputConfig {
            thermal_guard: true,
            ..ThroughputConfig::default()
        };
        let ranked = rank_eligible_backends(&[hot, cool], &req, &strict, &BTreeSet::new(), 0);
        let names: Vec<&str> = ranked.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["worker-cool"]);
    }

    #[test]
    fn per_backend_thermal_overrides_control_health_and_admission() {
        let mut lab = hot_lab_backend();
        lab.temp_crit_c = Some(115.0);
        lab.temp_warn_c = Some(110.0);
        lab.temp_crit_override_c = Some(114.0);

        let req = PlacementRequest {
            cpus: 2,
            memory_mb: 2_048,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Normal,
            queued_secs: 0,
            pinned_backend: None,
        };
        let strict = ThroughputConfig {
            thermal_guard: true,
            ..ThroughputConfig::default()
        };

        // 108C is below lab's 110C warn override -> Normal and admitted.
        lab.temp_c = Some(108.0);
        assert_eq!(
            classify_node_health_with_thermal(&lab, 0, true),
            NodeHealth::Normal
        );
        assert_eq!(
            select_backend(std::slice::from_ref(&lab), &req, &strict)
                .selected
                .as_deref(),
            Some("local")
        );

        // 110.5C hits warn override (110C) but stays below crit (114C) -> Warning and still admitted.
        lab.temp_c = Some(110.5);
        assert_eq!(
            classify_node_health_with_thermal(&lab, 0, true),
            NodeHealth::Warning
        );
        assert_eq!(
            select_backend(std::slice::from_ref(&lab), &req, &strict)
                .selected
                .as_deref(),
            Some("local")
        );

        // 114.0C hits crit override -> Critical and rejected for unpinned placement.
        lab.temp_c = Some(114.0);
        assert_eq!(
            classify_node_health_with_thermal(&lab, 0, true),
            NodeHealth::Critical
        );
        assert!(
            select_backend(std::slice::from_ref(&lab), &req, &strict)
                .selected
                .is_none()
        );
        assert!(thermal_proximity_penalty(&lab) >= 40.0);
    }

    #[test]
    fn cpu_critical_requires_sustained_pressure_not_brief_burst() {
        let mut node = mini_node("lab", 16, 99.0, 0);
        node.cpu_pressure = 22.5;
        assert_eq!(
            classify_node_health_with_thermal(&node, 0, true),
            NodeHealth::Warning
        );

        node.cpu_pct = 98.0;
        node.cpu_pressure = 30.0;
        assert_eq!(
            classify_node_health_with_thermal(&node, 0, true),
            NodeHealth::Critical
        );

        node.cpu_pct = 45.0;
        node.cpu_pressure = 50.0;
        assert_eq!(
            classify_node_health_with_thermal(&node, 0, true),
            NodeHealth::Critical
        );

        node.cpu_pct = 88.0;
        node.cpu_pressure = 0.0;
        assert_eq!(
            classify_node_health_with_thermal(&node, 0, true),
            NodeHealth::Warning
        );

        node.cpu_pct = 65.0;
        node.cpu_pressure = 0.0;
        assert_eq!(
            classify_node_health_with_thermal(&node, 0, true),
            NodeHealth::Busy
        );
    }

    #[test]
    fn unpinned_request_prefers_primary_over_higher_scoring_overflow() {
        let mut lab = mini_node("lab", 4, 2.0, 0);
        lab.role = BackendRole::Overflow;
        lab.warm_bases.insert("app-v1".to_owned());
        lab.capabilities.insert("gpu".to_owned());

        let mut mini1 = mini_node("mini1", 16, 75.0, 100);
        mini1.used_cpus = 12;
        mini1.used_jobs = 3;

        let req = PlacementRequest {
            cpus: 2,
            memory_mb: 2_048,
            base_key: Some("app-v1".to_owned()),
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let limits = ThroughputConfig {
            thermal_guard: true,
            ..ThroughputConfig::default()
        };

        // Even with warm base (+35) and 0ms RTT on overflow lab, primary mini1 must win.
        let decision = select_backend(&[lab.clone(), mini1.clone()], &req, &limits);
        assert_eq!(decision.selected.as_deref(), Some("mini1"));

        // rank_eligible_backends must list primary before overflow regardless of score.
        let ranked = rank_eligible_backends(
            &[lab.clone(), mini1.clone()],
            &req,
            &limits,
            &BTreeSet::new(),
            0,
        );
        let names: Vec<&str> = ranked.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["mini1", "lab"]);
        assert_eq!(ranked[0].role, BackendRole::Primary);
        assert_eq!(ranked[1].role, BackendRole::Overflow);

        // Capability only present on overflow routes to overflow.
        let gpu_req = PlacementRequest {
            required_capabilities: BTreeSet::from(["gpu".to_owned()]),
            ..req.clone()
        };
        assert_eq!(
            select_backend(&[lab.clone(), mini1.clone()], &gpu_req, &limits)
                .selected
                .as_deref(),
            Some("lab")
        );

        // Explicit pin to overflow routes to overflow.
        let pinned_req = PlacementRequest {
            pinned_backend: Some("lab".to_owned()),
            ..req.clone()
        };
        assert_eq!(
            select_backend(&[lab.clone(), mini1.clone()], &pinned_req, &limits)
                .selected
                .as_deref(),
            Some("lab")
        );

        // When primary cannot admit (full CPUs), request overflows to lab.
        mini1.used_cpus = 15;
        assert_eq!(
            select_backend(&[lab, mini1], &req, &limits)
                .selected
                .as_deref(),
            Some("lab")
        );
    }

    #[test]
    fn io_pressure_guard_rejects_at_limit_and_penalizes_stalled_32c_below_healthy_16c()
    -> Result<(), &'static str> {
        let mut mini1 = mini_node("mini1", 16, 4.0, 45);
        mini1.io_pressure = 0.05;
        let mut mini2 = mini_node("mini2", 32, 4.0, 45);
        mini2.io_pressure = 67.0;

        let req = PlacementRequest {
            cpus: 4,
            memory_mb: 4_096,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let limits = ThroughputConfig::default();

        // At 67% io_pressure (>= 25% default limit), mini2 must be rejected outright.
        let decision = select_backend(&[mini1.clone(), mini2.clone()], &req, &limits);
        assert_eq!(decision.selected.as_deref(), Some("mini1"));
        assert!(
            decision
                .rejections
                .iter()
                .any(|(name, reason)| name == "mini2" && reason.contains("I/O pressure")),
            "expected mini2 rejection for I/O pressure, got {:?}",
            decision.rejections
        );

        // At 15% io_pressure (below 25% limit), mini2 is still admitted but penalized below healthy 16c mini1.
        mini2.io_pressure = 15.0;
        let decision_penalized = select_backend(&[mini1.clone(), mini2.clone()], &req, &limits);
        assert_eq!(decision_penalized.selected.as_deref(), Some("mini1"));
        let AdmissionVerdict::Admitted { score: s_mini1, .. } =
            evaluate_backend(&mini1, &req, &limits)
        else {
            return Err("mini1 should be admitted");
        };
        let AdmissionVerdict::Admitted { score: s_mini2, .. } =
            evaluate_backend(&mini2, &req, &limits)
        else {
            return Err("mini2 at 15% io_pressure should still be admitted");
        };
        assert!(
            s_mini1 > s_mini2,
            "healthy 16c ({s_mini1}) must outscore I/O-stalled 32c ({s_mini2})"
        );

        // Throughput summary flags HostPressure when io_pressure >= limit.
        mini2.io_pressure = limits.io_pressure_limit;
        let summary = analyze_throughput(&[mini1, mini2], &[], 0, &limits);
        assert_eq!(summary.bottleneck, Bottleneck::HostPressure);
        Ok(())
    }

    #[test]
    fn observed_safe_memory_floor_enforces_headroom_on_oom_and_near_oom_history() {
        // Healthy low-memory samples return None.
        let low = vec![ResourceSample {
            peak_memory_mb: 512,
            peak_cpus: 1.0,
            duration_secs: 5,
            oom_killed: false,
        }];
        assert_eq!(observed_safe_memory_floor_mb(2048, &low), None);

        // Single OOM at 4096 MB enforces >= 6144 MB floor (1.5x).
        let oom = vec![ResourceSample {
            peak_memory_mb: 4096,
            peak_cpus: 2.0,
            duration_secs: 30,
            oom_killed: true,
        }];
        assert_eq!(observed_safe_memory_floor_mb(4096, &oom), Some(6144));

        // Near-OOM peak (3800 MB against 4096 MB = 92.8%) enforces 25% headroom rounded to 256 MB (4864 MB).
        let near = vec![ResourceSample {
            peak_memory_mb: 3800,
            peak_cpus: 2.0,
            duration_secs: 20,
            oom_killed: false,
        }];
        assert_eq!(observed_safe_memory_floor_mb(4096, &near), Some(4864));
    }
}
