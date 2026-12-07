pub mod rebalance;
pub mod telemetry;

use fleet_core::config::ThroughputConfig;
use fleet_core::scheduler::{
    BackendTelemetry, JobHealthClass, NodeHealth, PlacementDecision, PlacementRequest,
    ResourceSample, SizingVerdict, ThroughputSummary, analyze_throughput,
    classify_node_health_with_thermal, recommend_sizing, select_backend,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::rebalance::{RebalanceAction, RunningWorkload, plan_rebalance};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProfileSizingReport {
    pub repo: String,
    pub check_name: String,
    pub sample_count: usize,
    pub configured_cpus: u32,
    pub configured_memory_mb: u64,
    pub p50_memory_mb: u64,
    pub p95_memory_mb: u64,
    pub max_memory_mb: u64,
    pub p95_cpus: f64,
    pub p50_duration_secs: u64,
    pub oom_events: u32,
    pub verdict: SizingVerdict,
}

pub fn build_sizing_report(
    repo: &str,
    check_name: &str,
    configured_cpus: u32,
    configured_memory_mb: u64,
    samples: &[ResourceSample],
) -> ProfileSizingReport {
    let mut mems: Vec<u64> = samples.iter().map(|s| s.peak_memory_mb).collect();
    mems.sort_unstable();
    let mut cpus: Vec<f64> = samples
        .iter()
        .map(|s| {
            if s.peak_cpus.is_finite() {
                s.peak_cpus
            } else {
                0.0
            }
        })
        .collect();
    cpus.sort_by(f64::total_cmp);
    let mut durs: Vec<u64> = samples.iter().map(|s| s.duration_secs).collect();
    durs.sort_unstable();

    let pct_idx = |len: usize, p: usize| -> usize {
        if len == 0 {
            0
        } else {
            ((len * p).div_ceil(100)).saturating_sub(1).min(len - 1)
        }
    };
    let p50_memory_mb = mems.get(pct_idx(mems.len(), 50)).copied().unwrap_or(0);
    let p95_memory_mb = mems.get(pct_idx(mems.len(), 95)).copied().unwrap_or(0);
    let max_memory_mb = mems.last().copied().unwrap_or(0);
    let p95_cpus = cpus.get(pct_idx(cpus.len(), 95)).copied().unwrap_or(0.0);
    let p50_duration_secs = durs.get(pct_idx(durs.len(), 50)).copied().unwrap_or(0);
    let oom_events =
        u32::try_from(samples.iter().filter(|s| s.oom_killed).count()).unwrap_or(u32::MAX);
    let verdict = recommend_sizing(configured_cpus, configured_memory_mb, samples);

    ProfileSizingReport {
        repo: repo.to_owned(),
        check_name: check_name.to_owned(),
        sample_count: samples.len(),
        configured_cpus,
        configured_memory_mb,
        p50_memory_mb,
        p95_memory_mb,
        max_memory_mb,
        p95_cpus,
        p50_duration_secs,
        oom_events,
        verdict,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NodeSnapshot {
    pub telemetry: BackendTelemetry,
    pub health: NodeHealth,
    pub queued_jobs: u32,
}

/// Canonical live fleet snapshot consumed by `fleet top`, `fleet health`, and desktop bar
/// plugins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FleetSnapshot {
    pub schema: u32,
    pub ts_ms: i64,
    pub summary: ThroughputSummary,
    pub nodes: Vec<NodeSnapshot>,
    pub rebalance_actions: Vec<RebalanceAction>,
    #[serde(default)]
    pub sizing: Vec<ProfileSizingReport>,
}

#[derive(Debug, Clone)]
pub struct SchedulerEngine {
    limits: ThroughputConfig,
}

impl SchedulerEngine {
    pub const fn new(limits: ThroughputConfig) -> Self {
        Self { limits }
    }

    pub fn place(
        &self,
        backends: &[BackendTelemetry],
        req: &PlacementRequest,
    ) -> PlacementDecision {
        select_backend(backends, req, &self.limits)
    }

    pub fn snapshot(
        &self,
        ts_ms: i64,
        backends: &[BackendTelemetry],
        workloads: &[RunningWorkload],
        job_classes: &[JobHealthClass],
        queued_jobs: u32,
    ) -> FleetSnapshot {
        self.snapshot_with_sizing(
            ts_ms,
            backends,
            workloads,
            job_classes,
            queued_jobs,
            Vec::new(),
        )
    }

    pub fn snapshot_with_sizing(
        &self,
        ts_ms: i64,
        backends: &[BackendTelemetry],
        workloads: &[RunningWorkload],
        job_classes: &[JobHealthClass],
        queued_jobs: u32,
        sizing: Vec<ProfileSizingReport>,
    ) -> FleetSnapshot {
        let summary = analyze_throughput(backends, job_classes, queued_jobs, &self.limits);
        let nodes = backends
            .iter()
            .cloned()
            .map(|telemetry| {
                let health = classify_node_health_with_thermal(
                    &telemetry,
                    queued_jobs,
                    self.limits.thermal_guard,
                );
                NodeSnapshot {
                    telemetry,
                    health,
                    queued_jobs,
                }
            })
            .collect();
        let mut rebalance_actions = plan_rebalance(backends, workloads, &self.limits);
        for report in &sizing {
            if matches!(
                report.verdict,
                SizingVerdict::Oversized { .. } | SizingVerdict::Undersized { .. }
            ) {
                rebalance_actions.push(RebalanceAction::RightSizeProfile {
                    repo: report.repo.clone(),
                    check_name: report.check_name.clone(),
                    verdict: report.verdict.clone(),
                });
            }
        }
        FleetSnapshot {
            schema: 1,
            ts_ms,
            summary,
            nodes,
            rebalance_actions,
            sizing,
        }
    }
}
