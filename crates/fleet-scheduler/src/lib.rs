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

/// Canonical JSON contract for `fleet route --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RouteOutput {
    pub decision: PlacementDecision,
    pub nodes: Vec<NodeSnapshot>,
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
    #[serde(default)]
    pub bots: Vec<fleet_core::bot::BotSnapshotEntry>,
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
            bots: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use fleet_core::scheduler::{BackendAvailability, Priority};
    use schemars::schema_for;

    use super::*;

    #[test]
    fn route_output_json_schema_locks_fields_and_enums() -> Result<(), Box<dyn std::error::Error>> {
        let schema_val = serde_json::to_value(schema_for!(RouteOutput))?;
        let props = schema_val["properties"]
            .as_object()
            .ok_or("RouteOutput schema missing properties")?;
        assert!(props.contains_key("decision"));
        assert!(props.contains_key("nodes"));

        let defs = schema_val["$defs"]
            .as_object()
            .ok_or("RouteOutput schema missing $defs")?;
        let decision_props = defs["PlacementDecision"]["properties"]
            .as_object()
            .ok_or("missing PlacementDecision properties")?;
        for field in ["selected", "score", "warm_base_hit", "rejections"] {
            assert!(
                decision_props.contains_key(field),
                "PlacementDecision missing {field}"
            );
        }

        let node_props = defs["NodeSnapshot"]["properties"]
            .as_object()
            .ok_or("missing NodeSnapshot properties")?;
        for field in ["telemetry", "health", "queued_jobs"] {
            assert!(
                node_props.contains_key(field),
                "NodeSnapshot missing {field}"
            );
        }

        let tel_props = defs["BackendTelemetry"]["properties"]
            .as_object()
            .ok_or("missing BackendTelemetry properties")?;
        for field in [
            "name",
            "availability",
            "budget_cpus",
            "used_cpus",
            "budget_memory_mb",
            "used_memory_mb",
            "cpu_pct",
            "cpu_pressure",
            "memory_pressure",
            "io_pressure",
            "disk_free_mb",
            "temp_c",
            "temp_crit_c",
            "capabilities",
            "warm_bases",
        ] {
            assert!(
                tel_props.contains_key(field),
                "BackendTelemetry missing {field}"
            );
        }
        // Guard against regressing to legacy boolean flags that broke scripts.
        for retired in ["online", "enabled", "draining"] {
            assert!(
                !tel_props.contains_key(retired),
                "BackendTelemetry must use `availability` enum, not legacy `{retired}`"
            );
        }

        let avail_variants: BTreeSet<&str> = defs["BackendAvailability"]["enum"]
            .as_array()
            .ok_or("missing BackendAvailability enum")?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(
            avail_variants,
            BTreeSet::from(["disabled", "draining", "offline", "online"])
        );

        let health_variants: BTreeSet<&str> = defs["NodeHealth"]["enum"]
            .as_array()
            .ok_or("missing NodeHealth enum")?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(
            health_variants,
            BTreeSet::from(["busy", "critical", "normal", "warning"])
        );
        Ok(())
    }

    #[test]
    fn route_output_wire_payload_roundtrips() -> Result<(), Box<dyn std::error::Error>> {
        let telemetry = BackendTelemetry {
            name: "worker-1".to_owned(),
            availability: BackendAvailability::Online,
            role: fleet_core::scheduler::BackendRole::Primary,
            budget_cpus: 16,
            used_cpus: 0,
            budget_memory_mb: 32_768,
            used_memory_mb: 0,
            used_jobs: 0,
            max_jobs: Some(4),
            host_reserve_mb: 2_048,
            total_memory_mb: 65_536,
            available_memory_mb: 40_000,
            starting_unresident_mb: 0,
            cpu_pct: 5.0,
            load1: 0.4,
            load5: 0.3,
            load15: 0.2,
            cpu_pressure: 0.0,
            memory_pressure: 0.0,
            io_pressure: 0.0,
            disk_total_mb: 500_000,
            disk_free_mb: 400_000,
            temp_c: Some(55.0),
            temp_crit_c: Some(105.0),
            temp_warn_c: None,
            temp_crit_override_c: None,
            throttle_count: Some(0),
            ssh_rtt_ms: Some(12),
            capabilities: BTreeSet::from(["docker".to_owned()]),
            warm_bases: BTreeSet::new(),
        };
        let engine = SchedulerEngine::new(ThroughputConfig::default());
        let req = PlacementRequest {
            cpus: 4,
            memory_mb: 4_096,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let decision = engine.place(std::slice::from_ref(&telemetry), &req);
        let snap = engine.snapshot(1_000, &[telemetry], &[], &[], 0);
        let out = RouteOutput {
            decision,
            nodes: snap.nodes,
        };
        let wire: serde_json::Value = serde_json::to_value(&out)?;
        assert_eq!(wire["decision"]["selected"], "worker-1");
        assert_eq!(wire["nodes"][0]["telemetry"]["availability"], "online");
        assert_eq!(wire["nodes"][0]["health"], "normal");
        let decoded: RouteOutput = serde_json::from_value(wire)?;
        assert_eq!(decoded, out);
        Ok(())
    }
}
