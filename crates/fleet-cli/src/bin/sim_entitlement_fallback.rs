#![allow(clippy::print_stdout)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use fleet_adapters::agent_client::{
    AgentClientError, ClientRegistry, ProfileLaunchRequest, build_profile_launch_argv,
};
use fleet_adapters::alert::SimAlertSink;
use fleet_adapters::clock::{Clock, SimClock};
use fleet_adapters::entitlement::SimEntitlementProbe;
use fleet_adapters::session_host::{
    AgentStatus, CreateSessionRequest, SessionHost, SimSessionHost, StartupBlockerKind,
};
use fleet_adapters::workspace_trust::TrustEnv;
use fleet_core::config::{
    AccountConfig, BillingMode, ClientKind, FleetConfig, JobClassConfig, TaskPinConfig,
};
use fleet_core::entitlement::{
    AccountEligibility, ApiOptIn, ClientEntitlementSnapshot, CredentialState,
    EligibilityBlockReason, FallbackMode, FallbackResolution, ModelSupport, QuotaObservation,
    SessionFatalErrorKind, SubscriptionPlan, evaluate_entitlement,
};
use fleet_core::quota::AccountAvailability;
use fleet_core::watch::{WatchKind, WatchLimits, WatchRecord};
use fleet_dispatch::child_wake::{ChildWakeReason, ChildWakeWatcher};
use fleet_dispatch::launch::{
    CoordinatedSpawnRequest, LaunchCoordinatorError, execute_spawn_with_fallback,
};
use fleet_dispatch::session_health::{SESSION_ERROR_LABEL_KEY, SessionHealthWatcher};
use fleet_dispatch::watch::{WatchEngine, WatchProbe, WatchProbeResult};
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

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % (bound as u64)).unwrap_or(0)
    }
}

fn emit(val: &serde_json::Value) {
    println!("{val}");
}

fn parse_seed() -> u64 {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--seed"
            && let Some(raw) = args.next()
            && let Ok(seed) = raw.parse::<u64>()
        {
            return seed;
        }
    }
    1
}

#[derive(Debug)]
struct AlwaysCompletedProbe;

impl WatchProbe for AlwaysCompletedProbe {
    fn probe(&self, _watch: &WatchRecord, _store: &FleetStore) -> WatchProbeResult {
        WatchProbeResult::Completed {
            detail: Some("exit=0".to_owned()),
        }
    }
}

fn base_snap(
    client: ClientKind,
    client_id: &str,
    account: Option<&str>,
    billing: BillingMode,
    plan: SubscriptionPlan,
) -> ClientEntitlementSnapshot {
    let mut env = BTreeMap::new();
    if client == ClientKind::Codex
        && let Some(acct) = account
    {
        env.insert("CODEX_HOME".to_owned(), format!("/sim/{acct}"));
    }
    ClientEntitlementSnapshot {
        client,
        client_id: client_id.to_owned(),
        account: account.map(str::to_owned),
        home: account.map(|a| format!("/sim/{a}")),
        env,
        account_identity: None,
        refreshed_at_ms: None,
        availability: AccountAvailability::Dispatchable,
        billing,
        plan,
        credential_state: CredentialState::Valid,
        paid_api_env_override: None,
        default_model: None,
        model_support: ModelSupport::NotChecked,
        disabled_models: Vec::new(),
        offline_models: Vec::new(),
        paid_api_models: Vec::new(),
        quota: QuotaObservation::Ok,
        probe_error: None,
    }
}

fn sim_fleet_config(fallback_clients: Vec<String>) -> FleetConfig {
    let mut cfg = FleetConfig::default();
    cfg.workers.fallback_clients = fallback_clients;
    cfg.workers.accounts.insert(
        "acct-sub-1".to_owned(),
        AccountConfig {
            home: "/sim/acct-sub-1".to_owned(),
            client: ClientKind::Codex,
            enabled: true,
            dispatch: true,
            billing: Some(BillingMode::Subscription),
            env_var: Some("CODEX_HOME".to_owned()),
        },
    );
    cfg.workers.accounts.insert(
        "acct-sub-2".to_owned(),
        AccountConfig {
            home: "/sim/acct-sub-2".to_owned(),
            client: ClientKind::Codex,
            enabled: true,
            dispatch: true,
            billing: Some(BillingMode::Subscription),
            env_var: Some("CODEX_HOME".to_owned()),
        },
    );
    cfg.workers.accounts.insert(
        "acct-api".to_owned(),
        AccountConfig {
            home: "/sim/acct-api".to_owned(),
            client: ClientKind::Codex,
            enabled: true,
            dispatch: true,
            billing: Some(BillingMode::ApiKey),
            env_var: Some("CODEX_HOME".to_owned()),
        },
    );
    let mut diagnosis_picks = BTreeMap::new();
    diagnosis_picks.insert(
        "codex".to_owned(),
        TaskPinConfig {
            model: "gpt-6.2-astra".to_owned(),
            effort: "medium".to_owned(),
        },
    );
    diagnosis_picks.insert(
        "claude".to_owned(),
        TaskPinConfig {
            model: "claude-opus-5-5".to_owned(),
            effort: "medium".to_owned(),
        },
    );
    diagnosis_picks.insert(
        "agy".to_owned(),
        TaskPinConfig {
            model: "gemini-4-neon-medium".to_owned(),
            effort: "medium".to_owned(),
        },
    );
    cfg.workers.classes.insert(
        "diagnosis".to_owned(),
        JobClassConfig {
            match_words: vec!["diagnose".to_owned(), "reflect".to_owned()],
            picks: diagnosis_picks,
        },
    );
    cfg
}

fn empty_defaults(_client_id: &str) -> (Option<String>, Option<String>) {
    (None, None)
}

fn always_installed(_bin: &str) -> bool {
    true
}

fn make_req<'a>(
    label: &str,
    client_id: &str,
    explicit_account: Option<&str>,
    explicit_model: Option<&str>,
    fallback_clients: Vec<String>,
) -> CoordinatedSpawnRequest<'a> {
    CoordinatedSpawnRequest {
        label: label.to_owned(),
        cwd: PathBuf::from("/sim/repo"),
        workspace_hint: Some("sp-sim".to_owned()),
        parent_session: Some("lead-1".to_owned()),
        requested_client_id: client_id.to_owned(),
        explicit_account: explicit_account.map(str::to_owned),
        explicit_model: explicit_model.map(str::to_owned),
        explicit_effort: None,
        job_class: Some("diagnosis".to_owned()),
        fast: false,
        reason: String::new(),
        prompt: Some("run independent reflect".to_owned()),
        extra_args: Vec::new(),
        base_metadata: BTreeMap::new(),
        fallback_mode: FallbackMode::AllowSubscriptionFallback,
        allow_fallback_clients: fallback_clients,
        trust_base_env: TrustEnv {
            home: PathBuf::from("/sim"),
            claude_config_dir: None,
            codex_home: None,
        },
        prepare_trust: false,
        load_child_defaults: &empty_defaults,
        is_client_installed: &always_installed,
    }
}

#[allow(clippy::too_many_lines)]
fn main() -> ExitCode {
    let seed = parse_seed();
    let mut rng = Lcg::new(seed);
    let registry = ClientRegistry::default();
    let clock = SimClock::new(1_796_800_000_000);
    let now_ms = clock.now_ms();

    emit(&serde_json::json!({"event": "start", "seed": seed}));

    // -------------------------------------------------------------------------
    // Scenario 1: Codex downgraded to free + duplicate identity + API key present
    // -> MUST skip duplicate identity, NEVER select ApiKey, fall back to healthy subscription.
    // -------------------------------------------------------------------------
    let fallback_order = if rng.next_usize(2) == 0 {
        vec!["claude".to_owned(), "agy".to_owned()]
    } else {
        vec!["agy".to_owned(), "claude".to_owned()]
    };
    let expected_fb = fallback_order[0].clone();
    let cfg = sim_fleet_config(fallback_order.clone());

    let probe = SimEntitlementProbe::new();
    let mut sub1 = base_snap(
        ClientKind::Codex,
        "codex",
        Some("acct-sub-1"),
        BillingMode::Subscription,
        SubscriptionPlan::Free,
    );
    sub1.account_identity = Some("shared-id".to_owned());
    sub1.model_support = ModelSupport::Known {
        models: vec!["gpt-6-luna".to_owned()],
    };
    probe.set_account("acct-sub-1", sub1);

    let mut sub2 = base_snap(
        ClientKind::Codex,
        "codex",
        Some("acct-sub-2"),
        BillingMode::Subscription,
        SubscriptionPlan::Paid {
            tier: "pro".to_owned(),
        },
    );
    sub2.account_identity = Some("shared-id".to_owned());
    sub2.model_support = ModelSupport::Known {
        models: vec!["gpt-6.2-astra".to_owned()],
    };
    probe.set_account("acct-sub-2", sub2);

    let mut api = base_snap(
        ClientKind::Codex,
        "codex",
        Some("acct-api"),
        BillingMode::ApiKey,
        SubscriptionPlan::ApiKey,
    );
    api.model_support = ModelSupport::Known {
        models: vec!["gpt-6.2-astra".to_owned()],
    };
    probe.set_account("acct-api", api.clone());

    probe.set_default(
        "claude",
        base_snap(
            ClientKind::Claude,
            "claude",
            None,
            BillingMode::Subscription,
            SubscriptionPlan::Paid {
                tier: "max".to_owned(),
            },
        ),
    );
    probe.set_default(
        "agy",
        base_snap(
            ClientKind::Antigravity,
            "agy",
            None,
            BillingMode::Subscription,
            SubscriptionPlan::Paid {
                tier: "ultra".to_owned(),
            },
        ),
    );

    let host = SimSessionHost::new();
    let alerts = SimAlertSink::new();
    let req = make_req(
        "review-worker",
        "codex",
        None,
        Some("gpt-6.2-astra"),
        fallback_order.clone(),
    );
    match execute_spawn_with_fallback(&cfg, &registry, &probe, &host, &alerts, &req, now_ms) {
        Ok(outcome) => {
            if outcome.selected.billing == BillingMode::ApiKey {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "api_key_auto_selected_in_fallback"}),
                );
                return ExitCode::from(1);
            }
            if outcome.selected.client_id != expected_fb {
                emit(&serde_json::json!({
                    "event": "invariant",
                    "name": "wrong_subscription_fallback_client",
                    "want": expected_fb,
                    "got": outcome.selected.client_id,
                }));
                return ExitCode::from(1);
            }
            if !matches!(
                outcome.resolution,
                FallbackResolution::FallbackOtherClient { .. }
            ) {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "expected_cross_client_fallback"}),
                );
                return ExitCode::from(1);
            }
            if outcome.selected.model.as_deref() == Some("gpt-6.2-astra") {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "leaked_primary_model_to_fallback_client"}),
                );
                return ExitCode::from(1);
            }
            // If agy was chosen, verify no conflicting `--effort` flag was emitted for effort-suffixed model.
            if outcome.selected.client_id == "agy" && outcome.argv.iter().any(|a| a == "--effort") {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "agy_conflicting_effort_flag_emitted"}),
                );
                return ExitCode::from(1);
            }
        }
        Err(err) => {
            emit(
                &serde_json::json!({"event": "invariant", "name": "subscription_fallback_failed", "err": err.to_string()}),
            );
            return ExitCode::from(1);
        }
    }

    // -------------------------------------------------------------------------
    // Scenario 2: ALL subscriptions unavailable (Codex free, Claude ANTHROPIC_API_KEY leak,
    // Agy quota exhausted), ONLY ApiKey account is eligible -> MUST block, NEVER auto-use ApiKey.
    // -------------------------------------------------------------------------
    let mut claude_env_leak = base_snap(
        ClientKind::Claude,
        "claude",
        None,
        BillingMode::Subscription,
        SubscriptionPlan::Paid {
            tier: "max".to_owned(),
        },
    );
    claude_env_leak.paid_api_env_override = Some("ANTHROPIC_API_KEY".to_owned());
    probe.set_default("claude", claude_env_leak);

    let mut agy_exhausted = base_snap(
        ClientKind::Antigravity,
        "agy",
        None,
        BillingMode::Subscription,
        SubscriptionPlan::Paid {
            tier: "ultra".to_owned(),
        },
    );
    agy_exhausted.quota = QuotaObservation::Exhausted {
        resets_at: Some("2026-12-16T05:19:00+00:00".to_owned()),
    };
    probe.set_default("agy", agy_exhausted);

    let host_all_blocked = SimSessionHost::new();
    let alerts_blocked = SimAlertSink::new();
    match execute_spawn_with_fallback(
        &cfg,
        &registry,
        &probe,
        &host_all_blocked,
        &alerts_blocked,
        &req,
        now_ms,
    ) {
        Ok(outcome) => {
            emit(&serde_json::json!({
                "event": "invariant",
                "name": "api_key_or_blocked_sub_auto_selected",
                "client": outcome.selected.client_id,
                "billing": format!("{:?}", outcome.selected.billing),
            }));
            return ExitCode::from(1);
        }
        Err(LaunchCoordinatorError::AllCandidatesBlocked { .. }) => {
            if !host_all_blocked
                .list_sessions()
                .unwrap_or_default()
                .is_empty()
            {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "spawned_session_when_all_blocked"}),
                );
                return ExitCode::from(1);
            }
            if alerts_blocked.alerts().len() != 1 {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "missing_all_blocked_alert"}),
                );
                return ExitCode::from(1);
            }
        }
        Err(other) => {
            emit(
                &serde_json::json!({"event": "invariant", "name": "unexpected_all_blocked_err", "err": other.to_string()}),
            );
            return ExitCode::from(1);
        }
    }

    // -------------------------------------------------------------------------
    // Scenario 3: Explicit `--account acct-api` toggle MUST select ApiKey account cleanly.
    // -------------------------------------------------------------------------
    let explicit_req = make_req(
        "explicit-promo-run",
        "codex",
        Some("acct-api"),
        Some("gpt-6.2-astra"),
        fallback_order.clone(),
    );
    match execute_spawn_with_fallback(
        &cfg,
        &registry,
        &probe,
        &host_all_blocked,
        &alerts_blocked,
        &explicit_req,
        now_ms,
    ) {
        Ok(outcome) => {
            if !matches!(
                outcome.resolution,
                FallbackResolution::ExplicitApiSelected { .. }
            ) || outcome.selected.billing != BillingMode::ApiKey
            {
                emit(
                    &serde_json::json!({"event": "invariant", "name": "explicit_api_toggle_failed"}),
                );
                return ExitCode::from(1);
            }
        }
        Err(err) => {
            emit(
                &serde_json::json!({"event": "invariant", "name": "explicit_api_toggle_errored", "err": err.to_string()}),
            );
            return ExitCode::from(1);
        }
    }

    // -------------------------------------------------------------------------
    // Scenario 4: Stale cache passes pre-flight, then runtime startup detects fatal blocker
    // (ModelNotSupported / QuotaExhausted / AuthExpiredOrMissing) -> MUST close broken tab
    // and fall back cleanly to healthy subscription without leaving a zombie tab!
    // -------------------------------------------------------------------------
    let probe_stale = SimEntitlementProbe::new();
    let mut stale_sub = base_snap(
        ClientKind::Codex,
        "codex",
        Some("acct-sub-1"),
        BillingMode::Subscription,
        SubscriptionPlan::Paid {
            tier: "pro".to_owned(),
        },
    );
    stale_sub.account_identity = Some("stale-id".to_owned());
    stale_sub.model_support = ModelSupport::Known {
        models: vec!["gpt-6.2-astra".to_owned()],
    };
    probe_stale.set_account("acct-sub-1", stale_sub.clone());
    let mut stale_sub2 = stale_sub;
    stale_sub2.account = Some("acct-sub-2".to_owned());
    probe_stale.set_account("acct-sub-2", stale_sub2);
    probe_stale.set_account("acct-api", api);
    probe_stale.set_default(
        "claude",
        base_snap(
            ClientKind::Claude,
            "claude",
            None,
            BillingMode::Subscription,
            SubscriptionPlan::Paid {
                tier: "max".to_owned(),
            },
        ),
    );
    probe_stale.set_default(
        "agy",
        base_snap(
            ClientKind::Antigravity,
            "agy",
            None,
            BillingMode::Subscription,
            SubscriptionPlan::Paid {
                tier: "ultra".to_owned(),
            },
        ),
    );

    let blocker_kinds = [
        StartupBlockerKind::ModelNotSupported,
        StartupBlockerKind::QuotaExhausted,
        StartupBlockerKind::AuthExpiredOrMissing,
    ];
    let injected_blocker = blocker_kinds[rng.next_usize(blocker_kinds.len())];
    let host_stale = SimSessionHost::new();
    host_stale.set_next_spawn_blocker(injected_blocker, "simulated stale cache failure");
    let alerts_stale = SimAlertSink::new();
    match execute_spawn_with_fallback(
        &cfg,
        &registry,
        &probe_stale,
        &host_stale,
        &alerts_stale,
        &req,
        now_ms,
    ) {
        Ok(outcome) => {
            let live_sessions = host_stale.list_sessions().unwrap_or_default();
            if live_sessions.len() != 1 {
                emit(&serde_json::json!({
                    "event": "invariant",
                    "name": "zombie_tab_left_after_startup_blocker",
                    "live_count": live_sessions.len(),
                }));
                return ExitCode::from(1);
            }
            if outcome.selected.client_id != expected_fb
                || outcome.selected.billing != BillingMode::Subscription
            {
                emit(&serde_json::json!({
                    "event": "invariant",
                    "name": "startup_blocker_did_not_fallback_to_subscription",
                    "got_client": outcome.selected.client_id,
                }));
                return ExitCode::from(1);
            }
        }
        Err(err) => {
            emit(
                &serde_json::json!({"event": "invariant", "name": "stale_cache_fallback_errored", "err": err.to_string()}),
            );
            return ExitCode::from(1);
        }
    }

    // -------------------------------------------------------------------------
    // Scenario 5: OpenCode & Antigravity specific guards
    // -------------------------------------------------------------------------
    let mut oc = base_snap(
        ClientKind::Opencode,
        "opencode",
        None,
        BillingMode::FreeTier,
        SubscriptionPlan::Free,
    );
    oc.default_model = Some("local-offline/offline".to_owned());
    oc.offline_models = vec!["local-offline/offline".to_owned()];
    oc.disabled_models = vec!["opencode/legacy-model".to_owned()];
    oc.paid_api_models = vec!["paid-provider/fast-v1".to_owned()];
    if !matches!(
        evaluate_entitlement(&oc, None, &ApiOptIn::Disallowed),
        AccountEligibility::Blocked {
            reason: EligibilityBlockReason::OfflineModelConfigured { .. }
        }
    ) || !matches!(
        evaluate_entitlement(&oc, Some("paid-provider/fast-v1"), &ApiOptIn::Disallowed),
        AccountEligibility::Blocked {
            reason: EligibilityBlockReason::ApiKeyRequiresExplicitOptIn
        }
    ) {
        emit(&serde_json::json!({"event": "invariant", "name": "opencode_guard_bypassed"}));
        return ExitCode::from(1);
    }

    let Ok(agy_profile) = registry.resolve("agy") else {
        emit(&serde_json::json!({"event": "invariant", "name": "agy_profile_missing"}));
        return ExitCode::from(1);
    };
    let conflict_res = build_profile_launch_argv(
        &agy_profile,
        &ProfileLaunchRequest {
            model: Some("gemini-4-neon-medium".to_owned()),
            effort: Some("xhigh".to_owned()),
            fast: false,
            reason: "conflict check".to_owned(),
            prompt: Some("check".to_owned()),
            cwd: None,
        },
    );
    if !matches!(
        conflict_res,
        Err(AgentClientError::ConflictingEffort { .. })
    ) {
        emit(
            &serde_json::json!({"event": "invariant", "name": "agy_conflicting_effort_not_rejected"}),
        );
        return ExitCode::from(1);
    }

    // -------------------------------------------------------------------------
    // Scenario 6: Mid-session fatal error on live lead across all 4 clients ->
    // watchdog marks fleet.error, deduplicates alerts across restart, WatchEngine
    // and ChildWakeWatcher defer wakes while unhealthy, then deliver once after recovery.
    // -------------------------------------------------------------------------
    let fatal_screens = [
        (
            "■ The 'gpt-6.2-astra' model is not supported when using Codex with a ChatGPT account.",
            SessionFatalErrorKind::ModelNotSupported,
        ),
        (
            "Individual quota reached. Please upgrade your subscription to increase your limits.",
            SessionFatalErrorKind::QuotaExhausted,
        ),
        (
            "You've hit your limit · resets 5pm",
            SessionFatalErrorKind::QuotaExhausted,
        ),
        (
            "Free usage limit reached. Connect a provider or subscribe to OpenCode Go.",
            SessionFatalErrorKind::QuotaExhausted,
        ),
        (
            "You are not logged into Antigravity.",
            SessionFatalErrorKind::AuthExpiredOrMissing,
        ),
    ];
    let (screen_text, expected_kind) = fatal_screens[rng.next_usize(fatal_screens.len())];

    let host_live = SimSessionHost::new();
    let Ok(lead) = host_live.create_session(&CreateSessionRequest {
        label: "space-lead".to_owned(),
        cwd: PathBuf::from("/sim/repo"),
        workspace_hint: Some("sp-live".to_owned()),
        parent_session: None,
        command: vec!["codex".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::new(),
    }) else {
        emit(&serde_json::json!({"event": "invariant", "name": "lead_create_failed"}));
        return ExitCode::from(1);
    };
    let Ok(child) = host_live.create_session(&CreateSessionRequest {
        label: "worker-1".to_owned(),
        cwd: PathBuf::from("/sim/repo"),
        workspace_hint: Some("sp-live".to_owned()),
        parent_session: Some(lead.id.clone()),
        command: vec!["claude".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::new(),
    }) else {
        emit(&serde_json::json!({"event": "invariant", "name": "child_create_failed"}));
        return ExitCode::from(1);
    };
    let _ = host_live.set_session_state(&lead.id, AgentStatus::Idle, Some(15));
    let _ = host_live.set_session_state(&child.id, AgentStatus::Done, Some(1));
    let _ = host_live.set_session_screen(&lead.id, screen_text);

    let health_alerts = SimAlertSink::new();
    let mut health_watcher = SessionHealthWatcher::new();
    let Ok(ev1) = health_watcher.poll_once(&host_live, &health_alerts) else {
        emit(&serde_json::json!({"event": "invariant", "name": "health_poll_failed"}));
        return ExitCode::from(1);
    };
    if ev1.len() != 1 || ev1[0].kind != expected_kind || !ev1[0].alert_emitted {
        emit(
            &serde_json::json!({"event": "invariant", "name": "health_watchdog_missed_fatal_error"}),
        );
        return ExitCode::from(1);
    }

    // Second poll + simulated daemon restart must NOT emit duplicate alerts.
    let _ = health_watcher.poll_once(&host_live, &health_alerts);
    let mut restarted_health = SessionHealthWatcher::new();
    let _ = restarted_health.poll_once(&host_live, &health_alerts);
    if health_alerts.alerts().len() != 1 {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "duplicate_health_alerts_emitted",
            "count": health_alerts.alerts().len(),
        }));
        return ExitCode::from(1);
    }

    // WatchEngine and ChildWakeWatcher must defer wakes while lead is unhealthy.
    let Ok(mut store) = FleetStore::open_in_memory() else {
        emit(&serde_json::json!({"event": "invariant", "name": "store_open_failed"}));
        return ExitCode::from(1);
    };
    let watch_clock = SimClock::new(10_000);
    let mut watch_engine = WatchEngine::new(&AlwaysCompletedProbe, &host_live, &watch_clock);
    let Ok(watch) = WatchRecord::new(
        "w-sim-1",
        WatchKind::Job,
        "job-1",
        None,
        &lead.id,
        WatchLimits::for_kind(WatchKind::Job),
        10_000,
    ) else {
        emit(&serde_json::json!({"event": "invariant", "name": "watch_new_failed"}));
        return ExitCode::from(1);
    };
    if watch_engine.register(&mut store, watch).is_err() {
        emit(&serde_json::json!({"event": "invariant", "name": "watch_register_failed"}));
        return ExitCode::from(1);
    }
    watch_clock.advance_ms(6_000);
    let _ = watch_engine.poll_once(&mut store);

    let mut child_wake = ChildWakeWatcher::new(1_000);
    let _ = child_wake.poll_once(&host_live, 10_000);
    let _ = child_wake.poll_once(&host_live, 15_000);

    if !host_live.delivered_signals().unwrap_or_default().is_empty() {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "woke_unhealthy_session",
            "signals": host_live.delivered_signals().unwrap_or_default().len(),
        }));
        return ExitCode::from(1);
    }

    // Recovery: clear screen error -> watchdog clears fleet.error -> deferred watch wake delivers once!
    let _ = host_live.set_session_screen(&lead.id, "› Ready for next command");
    let _ = host_live.set_session_state(&lead.id, AgentStatus::Idle, Some(16));
    let _ = restarted_health.poll_once(&host_live, &health_alerts);
    if host_live
        .get_label(&lead.id, SESSION_ERROR_LABEL_KEY)
        .ok()
        .flatten()
        .is_some()
    {
        emit(
            &serde_json::json!({"event": "invariant", "name": "error_label_not_cleared_on_recovery"}),
        );
        return ExitCode::from(1);
    }
    watch_clock.advance_ms(6_000);
    let Ok(wakes) = watch_engine.poll_once(&mut store) else {
        emit(
            &serde_json::json!({"event": "invariant", "name": "watch_poll_after_recovery_failed"}),
        );
        return ExitCode::from(1);
    };
    if wakes.len() != 1 || host_live.delivered_signals().unwrap_or_default().len() != 1 {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "deferred_watch_wake_did_not_deliver_on_recovery",
            "wakes": wakes.len(),
        }));
        return ExitCode::from(1);
    }

    // -------------------------------------------------------------------------
    // Scenario 7: ChildWakeWatcher suppresses transient startup Blocked flashes,
    // wakes once on sustained Blocked, and wakes once on live->Finished exit.
    // -------------------------------------------------------------------------
    let host_child = SimSessionHost::new();
    let Ok(s7_lead) = host_child.create_session(&CreateSessionRequest {
        label: "s7-lead".to_owned(),
        cwd: PathBuf::from("/sim/repo"),
        workspace_hint: Some("sp-s7".to_owned()),
        parent_session: None,
        command: vec!["claude".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::new(),
    }) else {
        emit(&serde_json::json!({"event": "invariant", "name": "s7_lead_create_failed"}));
        return ExitCode::from(1);
    };
    let Ok(s7_worker) = host_child.create_session(&CreateSessionRequest {
        label: "s7-worker".to_owned(),
        cwd: PathBuf::from("/sim/repo"),
        workspace_hint: Some("sp-s7".to_owned()),
        parent_session: Some(s7_lead.id.clone()),
        command: vec!["agy".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::new(),
    }) else {
        emit(&serde_json::json!({"event": "invariant", "name": "s7_worker_create_failed"}));
        return ExitCode::from(1);
    };
    let _ = host_child.set_session_state(&s7_lead.id, AgentStatus::Idle, Some(1));
    let _ = host_child.set_session_state(&s7_worker.id, AgentStatus::Blocked, Some(0));

    let mut s7_watcher = ChildWakeWatcher::with_windows(45_000, 15_000, 5_000);
    let flash_ms = i64::try_from(500 + rng.next_usize(10_000)).unwrap_or(1_000);
    let _ = s7_watcher.poll_once(&host_child, 1_000);
    let early = s7_watcher
        .poll_once(&host_child, 1_000 + flash_ms)
        .unwrap_or_default();
    if !early.is_empty()
        || !host_child
            .delivered_signals()
            .unwrap_or_default()
            .is_empty()
    {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "transient_blocked_woke_parent",
            "flash_ms": flash_ms,
        }));
        return ExitCode::from(1);
    }
    // Worker recovers from startup auth flash -> must stay silent forever.
    let _ = host_child.set_session_state(&s7_worker.id, AgentStatus::Working, Some(0));
    let _ = s7_watcher.poll_once(&host_child, 1_500 + flash_ms);
    let _ = s7_watcher.poll_once(&host_child, 40_000);
    if !host_child
        .delivered_signals()
        .unwrap_or_default()
        .is_empty()
    {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "recovered_blocked_woke_parent",
        }));
        return ExitCode::from(1);
    }

    // Real sustained block -> wakes exactly once after 15s.
    let _ = host_child.set_session_state(&s7_worker.id, AgentStatus::Blocked, Some(1));
    let _ = s7_watcher.poll_once(&host_child, 50_000);
    let blocked_wakes = s7_watcher
        .poll_once(&host_child, 65_000)
        .unwrap_or_default();
    if blocked_wakes.len() != 1
        || blocked_wakes[0].reason != ChildWakeReason::SustainedBlocked
        || host_child.delivered_signals().unwrap_or_default().len() != 1
    {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "sustained_blocked_did_not_wake_once",
            "count": blocked_wakes.len(),
        }));
        return ExitCode::from(1);
    }

    // Worker crashes unexpectedly -> wakes once after exit grace.
    let _ = host_child.set_session_finished(&s7_worker.id, Some(1), Some("exited"));
    let _ = s7_watcher.poll_once(&host_child, 70_000);
    let exit_wakes = s7_watcher
        .poll_once(&host_child, 75_000)
        .unwrap_or_default();
    if exit_wakes.len() != 1
        || exit_wakes[0].reason != ChildWakeReason::ExitedWithoutReport
        || host_child.delivered_signals().unwrap_or_default().len() != 2
    {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "unreported_exit_did_not_wake_once",
            "count": exit_wakes.len(),
        }));
        return ExitCode::from(1);
    }

    emit(&serde_json::json!({
        "event": "complete",
        "seed": seed,
        "fallback_client": expected_fb,
        "blocker": format!("{injected_blocker:?}"),
        "fatal_kind": expected_kind.as_str(),
    }));
    ExitCode::SUCCESS
}
