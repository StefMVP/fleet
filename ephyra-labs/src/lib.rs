#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use ephyra::{Config, Source, check};
    use fleet_core::cli_guard::{
        JOB_RUN_BOOL_FLAGS, JOB_RUN_VALUE_FLAGS, JobRunFlagError, RETIRED_JOB_RUN_FLAGS,
        validate_job_run_args,
    };
    use fleet_core::config::{ClientKind, ThroughputConfig, parse_memory_mb};
    use fleet_core::owner::{OwnerPolicy, PaneContext};
    use fleet_core::placement::{
        PlacementPolicy, ResourceRule, ResourceScope, TargetBackend, TaskRule,
    };
    use fleet_core::quota::{
        AccountAvailability, AccountQuotaSnapshot, AccountSelection, BillingMode, QuotaStatus,
        evaluate_quota, select_account,
    };
    use fleet_core::scheduler::{
        AdmissionVerdict, BackendTelemetry, Bottleneck, DEFAULT_TEMP_CRIT_C, NodeHealth,
        PlacementRequest, Priority, ResourceSample, SizingVerdict, THERMAL_CRITICAL_HEADROOM_C,
        THERMAL_REJECT_HEADROOM_C, THERMAL_WARNING_HEADROOM_C, analyze_throughput,
        classify_node_health, evaluate_backend, recommend_sizing, select_backend,
        thermal_proximity_penalty,
    };
    use fleet_core::state::{AttemptId, JobRecord, LeaseEpoch, StateError};
    use fleet_core::watch::{WatchError, WatchKind, WatchRecord, WatchState};

    fn gen_backend(g: &mut Source, name: String) -> BackendTelemetry {
        let budget_cpus = g.int(1_u32..=32);
        let used_cpus = g.int(0_u32..=budget_cpus.saturating_add(2));
        let budget_memory_mb = u64::from(g.int(1_u32..=64)) * 1024;
        let used_memory_mb = u64::from(g.int(0_u32..=66)) * 1024;
        let mut caps = BTreeSet::new();
        if g.bool() {
            caps.insert("docker".to_owned());
        }
        if g.bool() {
            caps.insert("kvm".to_owned());
        }
        let mut warm_bases = BTreeSet::new();
        if g.bool() {
            warm_bases.insert("base-a".to_owned());
        }
        let availability = fleet_core::scheduler::BackendAvailability::from_flags(
            g.bool(),
            g.bool(),
            g.bool(),
        );
        BackendTelemetry {
            name,
            availability,
            budget_cpus,
            used_cpus,
            budget_memory_mb,
            used_memory_mb,
            used_jobs: g.int(0_u32..=8),
            max_jobs: if g.bool() {
                Some(g.int(1_u32..=8))
            } else {
                None
            },
            host_reserve_mb: if g.bool() { 2048 } else { 0 },
            total_memory_mb: 64 * 1024,
            available_memory_mb: u64::from(g.int(0_u32..=64)) * 1024,
            starting_unresident_mb: u64::from(g.int(0_u32..=8)) * 1024,
            cpu_pct: f64::from(g.int(0_u32..=100)),
            load1: f64::from(g.int(0_u32..=32)),
            load5: f64::from(g.int(0_u32..=32)),
            load15: f64::from(g.int(0_u32..=32)),
            cpu_pressure: f64::from(g.int(0_u32..=60)),
            memory_pressure: f64::from(g.int(0_u32..=20)) / 2.0,
            io_pressure: f64::from(g.int(0_u32..=60)),
            disk_total_mb: 500 * 1024,
            disk_free_mb: u64::from(g.int(0_u32..=200)) * 1024,
            temp_c: Some(f64::from(g.int(35_u32..=118))),
            temp_crit_c: if g.bool() {
                Some(*g.pick(&[105.0, 115.0, 120.0]))
            } else {
                None
            },
            throttle_count: Some(u64::from(g.int(0_u32..=100))),
            ssh_rtt_ms: Some(g.int(0_u32..=250)),
            capabilities: caps,
            warm_bases,
        }
    }

    fn gen_request(g: &mut Source) -> PlacementRequest {
        let priorities = [
            Priority::Background,
            Priority::Normal,
            Priority::Interactive,
            Priority::Critical,
        ];
        let mut req_caps = BTreeSet::new();
        if g.bool() {
            req_caps.insert("docker".to_owned());
        }
        PlacementRequest {
            cpus: g.int(1_u32..=16),
            memory_mb: u64::from(g.int(1_u32..=32)) * 1024,
            base_key: if g.bool() {
                Some("base-a".to_owned())
            } else {
                None
            },
            required_capabilities: req_caps,
            priority: *g.pick(&priorities),
            queued_secs: u64::from(g.int(0_u32..=3600)),
            pinned_backend: None,
        }
    }

    #[test]
    fn prop_placement_respects_all_guards_and_is_order_independent() {
        let strat = |g: &mut Source| {
            (
                gen_backend(g, "host-a".to_owned()),
                gen_backend(g, "host-b".to_owned()),
                gen_backend(g, "host-c".to_owned()),
                gen_request(g),
            )
        };
        check(&Config::default().tests(400), strat, |(b1, b2, b3, req)| {
            let limits = ThroughputConfig::default();
            let fwd = [b1.clone(), b2.clone(), b3.clone()];
            let rev = [b3, b2, b1];
            let d1 = select_backend(&fwd, &req, &limits);
            let d2 = select_backend(&rev, &req, &limits);
            assert_eq!(d1.selected, d2.selected, "placement must be order-independent");

            if let Some(winner) = &d1.selected {
                let backend = fwd.iter().find(|b| &b.name == winner).expect("winner exists");
                assert!(backend.availability.is_admittable());
                assert!(matches!(
                    evaluate_backend(backend, &req, &limits),
                    AdmissionVerdict::Admitted { .. }
                ));
            }
        })
        .assert_passed();
    }

    #[test]
    fn prop_attempt_fencing_always_rejects_prior_attempts() {
        let strat = |g: &mut Source| g.int(1_u32..=12);
        check(&Config::default().tests(200), strat, |bumps| {
            let mut job = JobRecord::new("j1", "title", "org/repo", "fix/1", 1000);
            let mut stale_tokens = vec![(job.attempt, job.lease_epoch)];
            for step in 0..bumps {
                let next = job.start_next_attempt(None, None, 2000 + i64::from(step));
                for &(old_a, old_e) in &stale_tokens {
                    let res = job.record_progress(old_a, old_e, "stale", 3000);
                    assert!(matches!(
                        res,
                        Err(StateError::StaleAttempt { .. } | StateError::StaleLeaseEpoch { .. })
                    ));
                }
                stale_tokens.push(next);
            }
            let (cur_a, cur_e) = (job.attempt, job.lease_epoch);
            assert!(job.record_progress(cur_a, cur_e, "fresh", 9999).is_ok());
            assert!(cur_a >= AttemptId(2) && cur_e >= LeaseEpoch(2));
        })
        .assert_passed();
    }

    #[test]
    fn prop_oom_samples_never_classify_as_oversized_or_well_sized() {
        let strat = |g: &mut Source| {
            let cfg_cpus = g.int(1_u32..=16);
            let cfg_mem = u64::from(g.int(1_u32..=32)) * 1024;
            let count = g.int(5_usize..=20);
            let mut samples = Vec::with_capacity(count);
            for idx in 0..count {
                samples.push(ResourceSample {
                    peak_memory_mb: u64::from(g.int(128_u32..=32768)),
                    peak_cpus: f64::from(g.int(1_u32..=160)) / 10.0,
                    duration_secs: u64::from(g.int(1_u32..=600)),
                    oom_killed: idx == 0,
                });
            }
            (cfg_cpus, cfg_mem, samples)
        };
        check(&Config::default().tests(300), strat, |(cfg_cpus, cfg_mem, samples)| {
            let verdict = recommend_sizing(cfg_cpus, cfg_mem, &samples);
            assert!(
                matches!(verdict, SizingVerdict::Undersized { oom_events, .. } if oom_events >= 1),
                "any OOM sample must trigger Undersized, got {verdict:?}"
            );
        })
        .assert_passed();
    }

    #[test]
    fn prop_owner_checkout_and_unregistered_worktrees_stay_protected() {
        let strat = |g: &mut Source| g.int(0_u32..=100);
        check(&Config::default().tests(200), strat, |suffix| {
            let policy = OwnerPolicy::new(["w1".to_owned()], ["/src/app".to_owned()])
                .expect("valid policy");
            let sub = format!("/src/app/.worktrees/fake-{suffix}");
            let pane = PaneContext {
                workspace_id: Some("work"),
                cwd: Some(Path::new(&sub)),
                foreground_cwd: None,
            };
            assert!(policy.is_owner_pane(&pane, |_, _| false));
            assert!(!policy.is_owner_pane(&pane, |repo, wt| {
                repo == Path::new("/src/app") && wt == Path::new(&sub)
            }));
        })
        .assert_passed();
    }

    #[test]
    fn prop_task_placement_is_monotonic_under_additional_rules() {
        let strat = |g: &mut Source| {
            let need_db = g.bool();
            let need_docker = g.bool();
            let is_local = g.bool();
            let has_docker_cap = g.bool();
            let has_loopback = g.bool();
            (need_db, need_docker, is_local, has_docker_cap, has_loopback)
        };
        check(
            &Config::default().tests(300),
            strat,
            |(need_db, need_docker, is_local, has_docker_cap, has_loopback)| {
                let mut resources = BTreeMap::new();
                resources.insert(
                    "db".to_owned(),
                    ResourceRule {
                        scope: ResourceScope::Caller,
                        reason: "local db".to_owned(),
                        capabilities: BTreeSet::new(),
                    },
                );
                resources.insert(
                    "docker".to_owned(),
                    ResourceRule {
                        scope: ResourceScope::Worker,
                        reason: "needs docker".to_owned(),
                        capabilities: BTreeSet::from(["docker".to_owned()]),
                    },
                );

                let mut base_tasks = BTreeMap::new();
                base_tasks.insert(
                    "broad".to_owned(),
                    TaskRule {
                        patterns: vec![vec!["pytest".to_owned(), "*".to_owned()]],
                        needs: if need_db {
                            vec!["db".to_owned()]
                        } else {
                            vec![]
                        },
                        environment: BTreeSet::new(),
                        inputs: BTreeSet::new(),
                        cwd_glob: "*".to_owned(),
                        launcher: None,
                    },
                );
                let base_policy = PlacementPolicy {
                    resources: resources.clone(),
                    tasks: base_tasks.clone(),
                };

                let mut extended_tasks = base_tasks;
                extended_tasks.insert(
                    "narrow".to_owned(),
                    TaskRule {
                        patterns: vec![vec!["pytest".to_owned(), "tests/unit/*".to_owned()]],
                        needs: if need_docker {
                            vec!["docker".to_owned()]
                        } else {
                            vec![]
                        },
                        environment: BTreeSet::new(),
                        inputs: BTreeSet::new(),
                        cwd_glob: "*".to_owned(),
                        launcher: None,
                    },
                );
                let extended_policy = PlacementPolicy {
                    resources,
                    tasks: extended_tasks,
                };

                let mut argv = vec!["pytest".to_owned(), "tests/unit/test_a.py".to_owned()];
                if has_loopback {
                    argv.push("http://127.0.0.1:8000".to_owned());
                }
                let backend = TargetBackend {
                    is_local,
                    capabilities: if has_docker_cap {
                        BTreeSet::from(["docker".to_owned()])
                    } else {
                        BTreeSet::new()
                    },
                    supplied_env: BTreeSet::new(),
                };

                let base_ex = base_policy
                    .plan(".", &argv)
                    .expect("valid base")
                    .exclusions(&backend, &[], &[]);
                let ext_ex = extended_policy
                    .plan(".", &argv)
                    .expect("valid ext")
                    .exclusions(&backend, &[], &[]);

                // Every exclusion produced by the broad rule must still hold when a narrower rule is added.
                for reason in &base_ex {
                    assert!(
                        ext_ex.contains(reason),
                        "narrower rule dropped exclusion '{reason}': base={base_ex:?}, ext={ext_ex:?}"
                    );
                }
            },
        )
        .assert_passed();
    }

    #[test]
    fn prop_quota_never_counts_paid_credits_or_falls_back_on_unknown() {
        let strat = |g: &mut Source| {
            let sub_used = f64::from(g.int(0_u32..=120));
            let sub_stale = g.bool();
            let sub_credits = g.bool();
            let has_api = g.bool();
            (sub_used, sub_stale, sub_credits, has_api)
        };
        check(
            &Config::default().tests(300),
            strat,
            |(sub_used, sub_stale, sub_credits, has_api)| {
                let now = 1_000_000_i64;
                let ttl = 300_000_i64;
                let sub = AccountQuotaSnapshot {
                    account: "sub-a".to_owned(),
                    client: ClientKind::Codex,
                    availability: AccountAvailability::Dispatchable,
                    billing: BillingMode::Subscription,
                    fetched_at_ms: if sub_stale { now - ttl - 1 } else { now - 1_000 },
                    used_pct: Some(sub_used),
                    rate_limit_reached: false,
                    ordinary_usage_allowed: Some(true),
                    has_paid_credits: sub_credits,
                    error: None,
                };
                let mut accounts = vec![sub.clone()];
                if has_api {
                    accounts.push(AccountQuotaSnapshot {
                        account: "api-a".to_owned(),
                        client: ClientKind::Codex,
                        availability: AccountAvailability::Dispatchable,
                        billing: BillingMode::ApiKey,
                        fetched_at_ms: now,
                        used_pct: Some(0.0),
                        rate_limit_reached: false,
                        ordinary_usage_allowed: Some(true),
                        has_paid_credits: false,
                        error: None,
                    });
                }

                let status = evaluate_quota(&sub, now, ttl);
                if sub_stale {
                    assert_eq!(status, QuotaStatus::Unknown);
                    // Unknown subscription must NEVER fall back to paid API.
                    let sel = select_account(&accounts, ClientKind::Codex, now, ttl);
                    assert!(matches!(sel, AccountSelection::Blocked { .. }));
                } else if sub_used >= 100.0 {
                    // Paid credits never unlock an exhausted subscription.
                    assert_eq!(status, QuotaStatus::Exhausted);
                    let sel = select_account(&accounts, ClientKind::Codex, now, ttl);
                    if has_api {
                        assert!(matches!(
                            sel,
                            AccountSelection::Selected {
                                billing: BillingMode::ApiKey,
                                ..
                            }
                        ));
                    } else {
                        assert!(matches!(sel, AccountSelection::Blocked { .. }));
                    }
                } else {
                    let sel = select_account(&accounts, ClientKind::Codex, now, ttl);
                    assert!(matches!(
                        sel,
                        AccountSelection::Selected {
                            billing: BillingMode::Subscription,
                            ..
                        }
                    ));
                }
            },
        )
        .assert_passed();
    }

    #[test]
    fn prop_memory_parser_roundtrips_gigabytes_and_megabytes() {
        let strat = |g: &mut Source| (g.int(1_u64..=1024), g.bool());
        check(&Config::default().tests(200), strat, |(n, is_gb)| {
            let s = if is_gb { format!("{n}G") } else { format!("{n}M") };
            let parsed = parse_memory_mb(&s).expect("valid memory string");
            let expected = if is_gb { n * 1024 } else { n };
            assert_eq!(parsed, expected);
        })
        .assert_passed();
    }

    #[test]
    fn prop_critical_node_never_reports_perfect_flow_score() {
        let strat = |g: &mut Source| gen_backend(g, "node-crit".to_owned());
        check(&Config::default().tests(300), strat, |mut b| {
            b.availability = if b.is_draining() {
                fleet_core::scheduler::BackendAvailability::Draining
            } else {
                fleet_core::scheduler::BackendAvailability::Online
            };
            let limits = ThroughputConfig::default();
            if classify_node_health(&b, 0) == NodeHealth::Critical {
                let summary = analyze_throughput(&[b], &[], 0, &limits);
                assert!(
                    summary.flow_score < 100,
                    "critical node must lower flow_score below 100"
                );
                assert_ne!(
                    summary.bottleneck,
                    Bottleneck::Healthy,
                    "critical node must not report Healthy bottleneck"
                );
            }
        })
        .assert_passed();
    }

    #[test]
    fn prop_auto_sizing_preserves_headroom_and_converges_without_oscillation() {
        let strat = |g: &mut Source| {
            let cfg_cpus = g.int(1_u32..=16);
            let cfg_mem = u64::from(g.int(1_u32..=32)) * 512;
            let count = g.int(5_usize..=25);
            let mut samples = Vec::with_capacity(count);
            for _ in 0..count {
                samples.push(ResourceSample {
                    peak_memory_mb: u64::from(g.int(64_u32..=16_384)),
                    peak_cpus: f64::from(g.int(1_u32..=160)) / 10.0,
                    duration_secs: u64::from(g.int(1_u32..=300)),
                    oom_killed: false,
                });
            }
            (cfg_cpus, cfg_mem, samples)
        };
        check(&Config::default().tests(400), strat, |(cfg_cpus, cfg_mem, samples)| {
            let mut mems: Vec<u64> = samples.iter().map(|s| s.peak_memory_mb).collect();
            mems.sort_unstable();
            let p95_idx = ((mems.len() * 95).div_ceil(100))
                .saturating_sub(1)
                .min(mems.len() - 1);
            let p95_mem = mems[p95_idx];
            let min_safe_mem = p95_mem.saturating_mul(5).div_ceil(4);

            match recommend_sizing(cfg_cpus, cfg_mem, &samples) {
                SizingVerdict::Oversized {
                    recommended_memory_mb,
                    recommended_cpus,
                    reclaimable_memory_mb,
                } => {
                    assert!(
                        recommended_memory_mb >= min_safe_mem.max(512),
                        "recommended {recommended_memory_mb} < min_safe {min_safe_mem}"
                    );
                    assert_eq!(reclaimable_memory_mb, cfg_mem - recommended_memory_mb);
                    assert!(reclaimable_memory_mb > 0);
                    // Re-evaluating at the recommended size must converge (never oscillate back to Oversized/Undersized).
                    let next = recommend_sizing(recommended_cpus, recommended_memory_mb, &samples);
                    assert_eq!(
                        next,
                        SizingVerdict::WellSized,
                        "auto-sizing oscillated after shrink: {next:?}"
                    );
                }
                SizingVerdict::Undersized {
                    recommended_memory_mb,
                    recommended_cpus,
                    ..
                } => {
                    assert!(recommended_memory_mb > cfg_mem);
                    assert!(recommended_cpus >= cfg_cpus);
                    assert!(recommended_memory_mb >= min_safe_mem);
                }
                SizingVerdict::WellSized => {}
                SizingVerdict::InsufficientData => panic!("had >= 5 samples"),
            }
        })
        .assert_passed();
    }

    #[test]
    fn prop_concurrent_wave_distributes_proportionally_without_overload() {
        let strat = |g: &mut Source| {
            let wave_len = g.int(2_usize..=10);
            let mut reqs = Vec::with_capacity(wave_len);
            for _ in 0..wave_len {
                reqs.push(PlacementRequest {
                    cpus: g.int(1_u32..=4),
                    memory_mb: u64::from(g.int(1_u32..=4)) * 1024,
                    base_key: None,
                    required_capabilities: BTreeSet::new(),
                    priority: Priority::Interactive,
                    queued_secs: 0,
                    pinned_backend: None,
                });
            }
            let drain_small = g.bool();
            (reqs, drain_small)
        };
        check(&Config::default().tests(300), strat, |(reqs, drain_small)| {
            let limits = ThroughputConfig::default();
            let make_node = |name: &str, cpus: u32, mem_mb: u64, draining: bool| BackendTelemetry {
                name: name.to_owned(),
                availability: fleet_core::scheduler::BackendAvailability::from_flags(
                    true, true, draining,
                ),
                budget_cpus: cpus,
                used_cpus: 0,
                budget_memory_mb: mem_mb,
                used_memory_mb: 0,
                used_jobs: 0,
                max_jobs: Some(8),
                host_reserve_mb: 4096,
                total_memory_mb: mem_mb + 8192,
                available_memory_mb: mem_mb + 4096,
                starting_unresident_mb: 0,
                cpu_pct: 5.0,
                load1: 0.5,
                load5: 0.5,
                load15: 0.5,
                cpu_pressure: 0.0,
                memory_pressure: 0.0,
                io_pressure: 0.0,
                disk_total_mb: 500_000,
                disk_free_mb: 200_000,
                temp_c: Some(50.0),
                temp_crit_c: Some(105.0),
                throttle_count: Some(0),
                ssh_rtt_ms: Some(30),
                capabilities: BTreeSet::new(),
                warm_bases: BTreeSet::new(),
            };
            let mut nodes = vec![
                make_node("worker-b", 32, 57_344, false),
                make_node("worker-a", 16, 57_344, drain_small),
            ];
            for req in &reqs {
                let dec = select_backend(&nodes, req, &limits);
                if let Some(winner) = dec.selected {
                    let host = nodes
                        .iter_mut()
                        .find(|n| n.name == winner)
                        .expect("selected host exists");
                    assert!(!host.is_draining(), "must never place on draining host");
                    host.used_cpus += req.cpus;
                    host.used_memory_mb += req.memory_mb;
                    host.used_jobs += 1;
                    assert!(host.used_cpus <= host.budget_cpus);
                    assert!(host.used_memory_mb <= host.budget_memory_mb);
                    assert!(host.used_jobs <= host.max_jobs.unwrap_or(u32::MAX));
                }
            }
            if drain_small {
                assert_eq!(nodes[1].used_jobs, 0);
            } else {
                // On online greedy placement, idle 16c worker-a may take a larger later job (e.g. [1c, 2c, 4c])
                // for parallelism, so worker-b stays within one job quantum of worker-a on small waves and absorbs
                // at least as much CPU work once total demand exceeds 12 CPUs.
                let max_req_cpus = reqs.iter().map(|r| r.cpus).max().unwrap_or(0);
                let total_placed_cpus = nodes[0].used_cpus + nodes[1].used_cpus;
                assert!(
                    nodes[0].used_cpus + max_req_cpus >= nodes[1].used_cpus,
                    "32c worker-b trailed 16c worker-a by more than one job ({} vs {}, max_req={})",
                    nodes[0].used_cpus,
                    nodes[1].used_cpus,
                    max_req_cpus
                );
                if total_placed_cpus >= 12 {
                    assert!(
                        nodes[0].used_cpus >= nodes[1].used_cpus,
                        "32c worker-b absorbed fewer CPUs ({}) than 16c worker-a ({}) on heavy wave ({total_placed_cpus}c)",
                        nodes[0].used_cpus,
                        nodes[1].used_cpus
                    );
                }
            }
        })
        .assert_passed();
    }

    #[test]
    fn prop_warm_base_affinity_prefers_hot_host_unless_draining_or_overloaded() {
        let strat = |g: &mut Source| {
            let hot_draining = g.bool();
            let hot_used_cpus = g.int(0_u32..=12);
            (hot_draining, hot_used_cpus)
        };
        check(&Config::default().tests(300), strat, |(hot_draining, hot_used_cpus)| {
            let limits = ThroughputConfig::default();
            let mut hot = BackendTelemetry {
                name: "hot-host".to_owned(),
                availability: fleet_core::scheduler::BackendAvailability::from_flags(
                    true,
                    true,
                    hot_draining,
                ),
                budget_cpus: 16,
                used_cpus: hot_used_cpus,
                budget_memory_mb: 32_768,
                used_memory_mb: 4_096,
                used_jobs: 1,
                max_jobs: Some(6),
                host_reserve_mb: 2_048,
                total_memory_mb: 40_960,
                available_memory_mb: 28_672,
                starting_unresident_mb: 0,
                cpu_pct: 20.0,
                load1: 2.0,
                load5: 2.0,
                load15: 2.0,
                cpu_pressure: 0.0,
                memory_pressure: 0.0,
                io_pressure: 0.0,
                disk_total_mb: 500_000,
                disk_free_mb: 200_000,
                temp_c: Some(55.0),
                temp_crit_c: Some(105.0),
                throttle_count: Some(0),
                ssh_rtt_ms: Some(40),
                capabilities: BTreeSet::new(),
                warm_bases: BTreeSet::from(["app-rust".to_owned()]),
            };
            let cold = BackendTelemetry {
                name: "cold-host".to_owned(),
                used_cpus: 0,
                used_memory_mb: 0,
                used_jobs: 0,
                warm_bases: BTreeSet::new(),
                availability: fleet_core::scheduler::BackendAvailability::Online,
                ..hot.clone()
            };
            let req = PlacementRequest {
                cpus: 4,
                memory_mb: 4_096,
                base_key: Some("app-rust".to_owned()),
                required_capabilities: BTreeSet::new(),
                priority: Priority::Interactive,
                queued_secs: 0,
                pinned_backend: None,
            };
            let dec = select_backend(&[hot.clone(), cold], &req, &limits);
            if hot_draining {
                assert_eq!(dec.selected.as_deref(), Some("cold-host"));
                assert!(!dec.warm_base_hit);
            } else {
                // Warm-base +35 bonus keeps Rust builds on the hot target cache while headroom exists.
                assert_eq!(dec.selected.as_deref(), Some("hot-host"));
                assert!(dec.warm_base_hit);
            }
            hot.used_cpus = 16;
            let dec_full = select_backend(&[hot, BackendTelemetry {
                name: "cold-host".to_owned(),
                availability: fleet_core::scheduler::BackendAvailability::Online,
                budget_cpus: 16,
                used_cpus: 0,
                budget_memory_mb: 32_768,
                used_memory_mb: 0,
                used_jobs: 0,
                max_jobs: Some(6),
                host_reserve_mb: 2_048,
                total_memory_mb: 40_960,
                available_memory_mb: 28_672,
                starting_unresident_mb: 0,
                cpu_pct: 5.0,
                load1: 0.5,
                load5: 0.5,
                load15: 0.5,
                cpu_pressure: 0.0,
                memory_pressure: 0.0,
                io_pressure: 0.0,
                disk_total_mb: 500_000,
                disk_free_mb: 200_000,
                temp_c: Some(50.0),
                temp_crit_c: Some(105.0),
                throttle_count: Some(0),
                ssh_rtt_ms: Some(40),
                capabilities: BTreeSet::new(),
                warm_bases: BTreeSet::new(),
            }], &req, &limits);
            assert_eq!(dec_full.selected.as_deref(), Some("cold-host"));
        })
        .assert_passed();
    }

    #[test]
    fn pbt_client_registry_data_driven_and_hc_name_sanitizer() {
        use fleet_adapters::agent_client::{
            AgentClientError, ClientRegistry, ProfileLaunchRequest, build_profile_launch_argv,
        };
        use fleet_core::config::ClientProfileConfig;
        use fleet_host_herdr::sanitize_hc_name;
        use std::collections::BTreeMap;

        let strat = |g: &mut Source| {
            let raw_len = g.int(0_usize..=64);
            let mut raw = String::new();
            for _ in 0..raw_len {
                let b = g.int(32_u8..=126_u8);
                raw.push(b as char);
            }
            let client_idx = g.int(0_usize..=13);
            let effort_idx = g.int(0_usize..=4);
            let has_reason = g.bool();
            let has_prompt = g.bool();
            (raw, client_idx, effort_idx, has_reason, has_prompt)
        };

        check(
            &Config::default().tests(400),
            strat,
            |(raw, client_idx, effort_idx, has_reason, has_prompt)| {
                // 1. Arbitrary worker label always sanitizes to a valid hc --name (1..=32 of [a-z0-9_-]).
                let sanitized = sanitize_hc_name(&raw);
                assert!(!sanitized.is_empty() && sanitized.len() <= 32);
                assert!(
                    sanitized.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                    }),
                    "invalid hc name: {sanitized:?}"
                );
                assert!(!sanitized.starts_with('-') && !sanitized.ends_with('-'));

                // 2. Data-driven ClientRegistry resolves built-ins, aliases, custom TOML overrides,
                //    and arbitrary unknown executables without hardcoding or panics.
                let mut overrides = BTreeMap::new();
                overrides.insert(
                    "custom-agent".to_owned(),
                    ClientProfileConfig {
                        executable: "custom-agent-bin".to_owned(),
                        aliases: vec!["ca".to_owned()],
                        launch_flags: vec!["--stay-live".to_owned()],
                        prompt_flag: Some("--prompt".to_owned()),
                        model_flag: Some("--model".to_owned()),
                        effort_flag: Some("--effort".to_owned()),
                        effort_template: None,
                        resume_subcommand: false,
                        resume_flag: Some("--resume".to_owned()),
                        default_model: Some("default-m".to_owned()),
                        default_effort: None,
                    },
                );
                let registry = ClientRegistry::with_overrides(&overrides);
                let pool = [
                    "agy",
                    "ag",
                    "antigravity",
                    "claude",
                    "claude-code",
                    "codex",
                    "codex2",
                    "opencode",
                    "cursor",
                    "cursor-agent",
                    "pi",
                    "ca",
                    "custom-agent",
                    "brand-new-cli",
                ];
                let pick = pool[client_idx % pool.len()];
                let profile = registry.resolve(pick).expect("non-empty client resolves");
                assert!(!profile.executable.is_empty());

                let effort_choices = [None, Some("low"), Some("medium"), Some("high"), Some("invalid")];
                let effort = effort_choices[effort_idx % effort_choices.len()].map(str::to_owned);
                let req = ProfileLaunchRequest {
                    model: Some("m-test".to_owned()),
                    effort: effort.clone(),
                    fast: false,
                    reason: if has_reason {
                        "task requires deep reasoning".to_owned()
                    } else {
                        String::new()
                    },
                    prompt: if has_prompt {
                        Some("run checks".to_owned())
                    } else {
                        None
                    },
                    cwd: None,
                };
                let built = build_profile_launch_argv(&profile, &req);
                match (&effort, profile.supports_effort(), has_reason) {
                    (Some(e), false, _) => assert!(
                        matches!(built, Err(AgentClientError::InvalidEffort { .. })),
                        "effort {e} should fail"
                    ),
                    (Some(e), true, _) if e == "invalid" => {
                        assert!(matches!(built, Err(AgentClientError::InvalidEffort { .. })))
                    }
                    (Some(e), true, false) if e == "high" => {
                        assert!(matches!(built, Err(AgentClientError::MissingReason)))
                    }
                    _ => {
                        let argv = built.expect("valid request builds argv");
                        assert_eq!(argv[0], profile.executable);
                        if has_prompt {
                            assert_eq!(argv.last().map(String::as_str), Some("run checks"));
                            if let Some(flag) = &profile.prompt_flag {
                                assert_eq!(argv[argv.len() - 2], *flag);
                            }
                        }
                    }
                }
            },
        )
        .assert_passed();
    }

    #[test]
    fn pbt_cli_flag_guard_rejects_arbitrary_leading_flags_before_separator() {
        let strat = |g: &mut Source| {
            let use_retired = g.bool();
            let double_dash = g.bool();
            let len = g.int(1_usize..=14);
            let mut body = String::new();
            for _ in 0..len {
                let c = *g.pick(&[
                    'a', 'b', 'c', 'd', 'e', 'f', 'g', 'k', 'm', 'p', 'r', 's', 'x', 'z', '-', '0',
                ]);
                body.push(c);
            }
            let retired_idx = g.int(0_usize..RETIRED_JOB_RUN_FLAGS.len());
            let with_eq = g.bool();
            (use_retired, double_dash, body, retired_idx, with_eq)
        };

        check(
            &Config::default().tests(400),
            strat,
            |(use_retired, double_dash, body, retired_idx, with_eq)| {
                let raw_flag = if use_retired {
                    RETIRED_JOB_RUN_FLAGS[retired_idx].0.to_owned()
                } else if double_dash {
                    format!("--{body}")
                } else {
                    format!("-{body}")
                };

                let base_flag = raw_flag.split_once('=').map_or(raw_flag.as_str(), |(k, _)| k);
                let is_known =
                    JOB_RUN_BOOL_FLAGS.contains(&base_flag) || JOB_RUN_VALUE_FLAGS.contains(&base_flag);
                let is_separator = raw_flag == "--";

                let token = if with_eq && !is_separator {
                    format!("{raw_flag}=val")
                } else {
                    raw_flag.clone()
                };

                let argv_before = vec![
                    "--cpus".to_owned(),
                    "2".to_owned(),
                    token.clone(),
                    "bash".to_owned(),
                    "-c".to_owned(),
                    "echo hi".to_owned(),
                ];

                if !is_known && !is_separator {
                    let res = validate_job_run_args(&argv_before);
                    assert!(
                        res.is_err(),
                        "leading unknown/retired flag {token:?} must be rejected before `--`"
                    );
                    if use_retired {
                        assert!(matches!(res, Err(JobRunFlagError::RetiredFlag { .. })));
                        let msg = res.err().expect("err").to_string();
                        assert!(msg.contains("--cpus") && msg.contains("--cap"));
                    }
                }

                // After an explicit `--` separator, ANY command token (even starting with `-`) is allowed.
                let argv_after = vec![
                    "--cpus".to_owned(),
                    "2".to_owned(),
                    "--".to_owned(),
                    token,
                    "-arg".to_owned(),
                ];
                assert!(
                    validate_job_run_args(&argv_after).is_ok(),
                    "explicit `--` separator must allow arbitrary command tokens"
                );
            },
        )
        .assert_passed();
    }

    #[test]
    fn pbt_thermal_headroom_monotonicity_live_cpu_and_capability_enforcement() {
        let strat = |g: &mut Source| {
            let crit_c = *g.pick(&[100.0_f64, 105.0, 115.0, 120.0]);
            let t_low = f64::from(g.int(35_u32..=90));
            let delta_t = f64::from(g.int(0_u32..=35));
            let t_high = t_low + delta_t;
            let cpu_low = f64::from(g.int(0_u32..=45));
            let cpu_high = cpu_low + f64::from(g.int(1_u32..=50));
            let has_cap = g.bool();
            let pinned = g.bool();
            (crit_c, t_low, t_high, cpu_low, cpu_high, has_cap, pinned)
        };

        check(
            &Config::default().tests(400),
            strat,
            |(crit_c, t_low, t_high, cpu_low, cpu_high, has_cap, pinned)| {
                let limits = ThroughputConfig {
                    thermal_guard: true,
                    ..ThroughputConfig::default()
                };
                let mut base = BackendTelemetry {
                    name: "node-1".to_owned(),
                    availability: fleet_core::scheduler::BackendAvailability::Online,
                    budget_cpus: 16,
                    used_cpus: 0,
                    budget_memory_mb: 32_768,
                    used_memory_mb: 0,
                    used_jobs: 0,
                    max_jobs: Some(6),
                    host_reserve_mb: 2_048,
                    total_memory_mb: 40_960,
                    available_memory_mb: 32_768,
                    starting_unresident_mb: 0,
                    cpu_pct: cpu_low,
                    load1: 0.5,
                    load5: 0.5,
                    load15: 0.5,
                    cpu_pressure: 0.0,
                    memory_pressure: 0.0,
                    io_pressure: 0.0,
                    disk_total_mb: 500_000,
                    disk_free_mb: 200_000,
                    temp_c: Some(t_low),
                    temp_crit_c: Some(crit_c),
                    throttle_count: Some(0),
                    ssh_rtt_ms: Some(10),
                    capabilities: if has_cap {
                        BTreeSet::from(["gpu".to_owned()])
                    } else {
                        BTreeSet::new()
                    },
                    warm_bases: BTreeSet::new(),
                };

                // 1. Health classification respects thermal headroom when thermal_guard is enabled,
                //    and never demotes on temperature when thermal_guard is disabled (default).
                let headroom_low = crit_c - t_low;
                assert_eq!(classify_node_health(&base, 0), NodeHealth::Normal);
                let health_low =
                    fleet_core::scheduler::classify_node_health_with_thermal(&base, 0, true);
                if headroom_low <= THERMAL_CRITICAL_HEADROOM_C {
                    assert_eq!(health_low, NodeHealth::Critical);
                } else if headroom_low <= THERMAL_WARNING_HEADROOM_C {
                    assert_eq!(health_low, NodeHealth::Warning);
                } else {
                    assert_eq!(health_low, NodeHealth::Normal);
                }

                // 2. Thermal proximity penalty is monotonically non-decreasing with temperature.
                let mut hotter = base.clone();
                hotter.temp_c = Some(t_high);
                assert!(
                    thermal_proximity_penalty(&hotter) >= thermal_proximity_penalty(&base),
                    "hotter node ({t_high}C) must have >= penalty than cooler ({t_low}C)"
                );

                // 3. Capability enforcement always rejects missing capability (even if pinned).
                let req = PlacementRequest {
                    cpus: 2,
                    memory_mb: 2_048,
                    base_key: None,
                    required_capabilities: BTreeSet::from(["gpu".to_owned()]),
                    priority: Priority::Interactive,
                    queued_secs: 0,
                    pinned_backend: pinned.then(|| "node-1".to_owned()),
                };
                if !has_cap {
                    assert!(matches!(
                        evaluate_backend(&base, &req, &limits),
                        AdmissionVerdict::Rejected { ref reason } if reason.contains("missing capability")
                    ));
                    return;
                }

                // 4. Thermal cutoff rejects unpinned when thermal_guard is enabled (allows pinned),
                //    and admits unpinned when thermal_guard is disabled (default).
                let mut overheat = base.clone();
                overheat.temp_c = Some(crit_c - THERMAL_REJECT_HEADROOM_C);
                match evaluate_backend(&overheat, &req, &limits) {
                    AdmissionVerdict::Rejected { .. } => assert!(!pinned),
                    AdmissionVerdict::Admitted { .. } => assert!(pinned),
                }
                let default_limits = ThroughputConfig::default();
                assert!(matches!(
                    evaluate_backend(&overheat, &req, &default_limits),
                    AdmissionVerdict::Admitted { .. }
                ));

                // 5. Higher live cpu_pct reduces (never increases) placement score.
                base.temp_c = Some(50.0);
                base.temp_crit_c = Some(DEFAULT_TEMP_CRIT_C);
                let mut busier = base.clone();
                busier.cpu_pct = cpu_high;
                if let (
                    AdmissionVerdict::Admitted { score: s_low, .. },
                    AdmissionVerdict::Admitted { score: s_high, .. },
                ) = (
                    evaluate_backend(&base, &req, &limits),
                    evaluate_backend(&busier, &req, &limits),
                ) {
                    assert!(
                        s_high <= s_low,
                        "higher live cpu_pct ({cpu_high}%) scored {s_high} > lower ({cpu_low}%) {s_low}"
                    );
                }
            },
        )
        .assert_passed();
    }

    #[test]
    fn pbt_balanced_placement_avoids_worker_a_starvation_across_waves() {
        let strat = |g: &mut Source| {
            let wave_len = g.int(6_usize..=12);
            let req_cpus = g.int(1_u32..=2);
            (wave_len, req_cpus)
        };

        check(&Config::default().tests(200), strat, |(wave_len, req_cpus)| {
            let limits = ThroughputConfig::default();
            let mk = |name: &str, cpus: u32| BackendTelemetry {
                name: name.to_owned(),
                availability: fleet_core::scheduler::BackendAvailability::Online,
                budget_cpus: cpus,
                used_cpus: 0,
                budget_memory_mb: 57_344,
                used_memory_mb: 0,
                used_jobs: 0,
                max_jobs: Some(12),
                host_reserve_mb: 4_096,
                total_memory_mb: 65_536,
                available_memory_mb: 60_000,
                starting_unresident_mb: 0,
                cpu_pct: 5.0,
                load1: 0.5,
                load5: 0.5,
                load15: 0.5,
                cpu_pressure: 0.0,
                memory_pressure: 0.0,
                io_pressure: 0.0,
                disk_total_mb: 500_000,
                disk_free_mb: 250_000,
                temp_c: Some(50.0),
                temp_crit_c: Some(105.0),
                throttle_count: Some(0),
                ssh_rtt_ms: Some(15),
                capabilities: BTreeSet::new(),
                warm_bases: BTreeSet::new(),
            };
            let mut nodes = vec![mk("worker-b", 32), mk("worker-a", 16)];
            let req = PlacementRequest {
                cpus: req_cpus,
                memory_mb: 2_048,
                base_key: None,
                required_capabilities: BTreeSet::new(),
                priority: Priority::Interactive,
                queued_secs: 0,
                pinned_backend: None,
            };
            for _ in 0..wave_len {
                let dec = select_backend(&nodes, &req, &limits);
                let winner = dec.selected.expect("capacity available");
                let host = nodes.iter_mut().find(|n| n.name == winner).expect("exists");
                host.used_cpus += req.cpus;
                host.used_memory_mb += req.memory_mb;
                host.used_jobs += 1;
            }
            // worker-a (16c) must never be starved (old abs_cpu_bonus produced 4.6x skew).
            assert!(
                nodes[1].used_jobs >= 1,
                "16c worker-a was starved across {wave_len} jobs: worker-b={} worker-a={}",
                nodes[0].used_jobs,
                nodes[1].used_jobs
            );
            assert!(
                nodes[0].used_jobs <= nodes[1].used_jobs * 3,
                "excessive skew between 32c worker-b ({}) and 16c worker-a ({})",
                nodes[0].used_jobs,
                nodes[1].used_jobs
            );
        })
        .assert_passed();
    }

    #[test]
    fn pbt_watch_state_machine_transitions_and_idempotent_notification() {
        let strat = |g: &mut Source| {
            let kinds = [WatchKind::GhRun, WatchKind::Land, WatchKind::Job];
            let kind = *g.pick(&kinds);
            let steps = g.int(1_usize..=14);
            let mut ops = Vec::with_capacity(steps);
            for _ in 0..steps {
                ops.push((g.int(0_u8..=6), i64::from(g.int(1_u32..=90_000))));
            }
            (kind, ops)
        };

        check(&Config::default().tests(400), strat, |(kind, ops)| {
            let mut now = 10_000_i64;
            let mut w = WatchRecord::new("w-pbt", kind, "42", None, "t1", 120, now)
                .expect("valid watch");
            let mut notified_true_count = 0_u32;
            let mut last_poll: Option<i64> = None;

            for (op, dt) in ops {
                now = now.saturating_add(dt);
                match op {
                    0 => {
                        let due = w.is_poll_due(last_poll, now);
                        if !w.state.is_active() {
                            assert!(!due);
                        } else if let Some(prev) = last_poll
                            && now - prev < kind.poll_interval_ms()
                        {
                            assert!(!due, "poll cadence violated for {kind}");
                        }
                        if due {
                            last_poll = Some(now);
                        }
                    }
                    1 => {
                        let res = w.touch_progress(Some("step".to_owned()), now);
                        if w.state.is_active() {
                            assert!(res.is_ok());
                        } else {
                            assert!(matches!(res, Err(WatchError::InvalidTransition { .. })));
                        }
                    }
                    2..=5 => {
                        let target = match op {
                            2 => WatchState::Completed,
                            3 => WatchState::Failed,
                            4 => WatchState::Stalled,
                            _ => WatchState::Cancelled,
                        };
                        let was_active = w.state.is_active();
                        let prev_state = w.state;
                        let res = w.transition(target, Some("done".to_owned()), now);
                        if was_active {
                            assert!(res.is_ok());
                            assert_eq!(w.state, target);
                        } else {
                            assert!(matches!(res, Err(WatchError::InvalidTransition { .. })));
                            assert_eq!(w.state, prev_state, "terminal state must be absorbing");
                        }
                    }
                    _ => {
                        let res = w.mark_notified(now);
                        if w.state.is_active() {
                            assert!(matches!(res, Err(WatchError::NotTerminal { .. })));
                        } else if let Ok(first) = res {
                            if first {
                                notified_true_count += 1;
                            }
                            assert!(
                                notified_true_count <= 1,
                                "notification stamped more than once!"
                            );
                            assert!(!w.should_notify());
                        }
                    }
                }
            }
        })
        .assert_passed();
    }
}
