use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use fleet_adapters::agent_client::{
    AgentClientError, ClientProfile, ClientRegistry, ProfileLaunchRequest,
    build_profile_launch_argv_typed,
};
use fleet_adapters::alert::{AlertSeverity, AlertSink, FleetAlert};
use fleet_adapters::entitlement::EntitlementProbe;
use fleet_adapters::session_host::{
    CreateSessionRequest, SessionHost, SessionHostError, SessionInfo, StartupBlockerKind,
};
use fleet_adapters::workspace_trust::{
    TrustEnv, TrustPreparation, WorkspaceTrustError, prepare_workspace_trust,
};
use fleet_core::config::{BillingMode, ClientKind, FleetConfig};
use fleet_core::entitlement::{
    ApiOptIn, CandidateRejection, ClientEntitlementSnapshot, EligibilityBlockReason, FallbackMode,
    FallbackPolicy, FallbackResolution, LaunchCandidate, ResolvedLaunch, resolve_launch_target,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LaunchCoordinatorError {
    #[error("unknown client '{client}': {source}")]
    UnknownClient {
        client: String,
        source: AgentClientError,
    },
    #[error("launch arguments invalid for client '{client}': {source}")]
    InvalidLaunchArgs {
        client: String,
        source: AgentClientError,
    },
    #[error("workspace trust preparation failed for '{client}': {source}")]
    TrustPrep {
        client: String,
        source: WorkspaceTrustError,
    },
    #[error("no eligible subscription candidate for '{requested_client}':\n{summary}")]
    AllCandidatesBlocked {
        requested_client: String,
        rejections: Vec<CandidateRejection>,
        summary: String,
    },
    #[error("session host error: {0}")]
    Host(#[from] SessionHostError),
}

/// Callback seam for client-specific model/effort lookup (e.g. `child-defaults.json`).
pub type ModelDefaultsFn<'a> = &'a dyn Fn(&str) -> (Option<String>, Option<String>);

pub struct CoordinatedSpawnRequest<'a> {
    pub label: String,
    pub cwd: PathBuf,
    pub workspace_hint: Option<String>,
    pub parent_session: Option<String>,
    pub requested_client_id: String,
    pub explicit_account: Option<String>,
    pub explicit_model: Option<String>,
    pub explicit_effort: Option<String>,
    pub job_class: Option<String>,
    pub fast: bool,
    pub reason: String,
    pub prompt: Option<String>,
    pub extra_args: Vec<String>,
    pub base_metadata: BTreeMap<String, String>,
    pub fallback_mode: FallbackMode,
    pub allow_fallback_clients: Vec<String>,
    pub trust_base_env: TrustEnv,
    pub prepare_trust: bool,
    pub load_child_defaults: ModelDefaultsFn<'a>,
    pub is_client_installed: &'a dyn Fn(&str) -> bool,
}

impl std::fmt::Debug for CoordinatedSpawnRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordinatedSpawnRequest")
            .field("label", &self.label)
            .field("cwd", &self.cwd)
            .field("workspace_hint", &self.workspace_hint)
            .field("parent_session", &self.parent_session)
            .field("requested_client_id", &self.requested_client_id)
            .field("explicit_account", &self.explicit_account)
            .field("explicit_model", &self.explicit_model)
            .field("explicit_effort", &self.explicit_effort)
            .field("job_class", &self.job_class)
            .field("fallback_mode", &self.fallback_mode)
            .field("allow_fallback_clients", &self.allow_fallback_clients)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct CoordinatedSpawnOutcome {
    pub session: SessionInfo,
    pub resolution: FallbackResolution,
    pub selected: ResolvedLaunch,
    pub argv: Vec<String>,
    pub trust: TrustPreparation,
    pub runtime_rejections: Vec<CandidateRejection>,
}

fn resolve_job_class_pick(
    cfg: &FleetConfig,
    explicit_class: Option<&str>,
    name: &str,
    client_id: &str,
) -> (Option<String>, Option<String>) {
    let class_name = explicit_class.map(str::to_owned).or_else(|| {
        let lower = name.to_ascii_lowercase();
        cfg.workers.classes.iter().find_map(|(cname, rule)| {
            rule.match_words
                .iter()
                .any(|w| lower.contains(&w.to_ascii_lowercase()))
                .then(|| cname.clone())
        })
    });
    let Some(cname) = class_name else {
        return (None, None);
    };
    let Some(rule) = cfg.workers.classes.get(&cname) else {
        return (None, None);
    };
    let Some(pin) = rule.picks.get(client_id) else {
        return (None, None);
    };
    let model = (!pin.model.trim().is_empty()).then(|| pin.model.clone());
    let effort = (!pin.effort.trim().is_empty()).then(|| pin.effort.clone());
    (model, effort)
}

fn resolve_model_and_effort_for_client(
    cfg: &FleetConfig,
    profile: &ClientProfile,
    req: &CoordinatedSpawnRequest<'_>,
    is_primary_client: bool,
) -> (Option<String>, Option<String>) {
    let (class_model, class_effort) =
        resolve_job_class_pick(cfg, req.job_class.as_deref(), &req.label, &profile.id);
    let (default_model, default_effort) = (req.load_child_defaults)(&profile.id);

    // Explicit `--model` only applies to the requested client family; cross-client fallback
    // picks the fallback client's own job-class/default model so we never pass e.g. a Codex
    // model slug to Claude Code.
    let model = if is_primary_client {
        req.explicit_model
            .clone()
            .or(class_model)
            .or_else(|| profile.default_model.clone())
            .or(default_model)
    } else {
        class_model
            .or_else(|| profile.default_model.clone())
            .or(default_model)
    };

    let effort = if is_primary_client {
        req.explicit_effort
            .clone()
            .or(class_effort)
            .or_else(|| profile.default_effort.clone())
            .or_else(|| {
                profile
                    .supports_effort()
                    .then_some(default_effort)
                    .flatten()
            })
    } else {
        class_effort
            .or_else(|| profile.default_effort.clone())
            .or_else(|| {
                profile
                    .supports_effort()
                    .then_some(default_effort)
                    .flatten()
            })
    };
    (model, effort)
}

fn blocker_to_reason(
    kind: StartupBlockerKind,
    model: Option<&str>,
    detail: &str,
) -> EligibilityBlockReason {
    match kind {
        StartupBlockerKind::ModelNotSupported => EligibilityBlockReason::ModelNotSupported {
            model: model.unwrap_or("default").to_owned(),
            available_count: 0,
        },
        StartupBlockerKind::AuthExpiredOrMissing => EligibilityBlockReason::CredentialsExpired,
        StartupBlockerKind::QuotaExhausted => {
            EligibilityBlockReason::QuotaExhausted { resets_at: None }
        }
        StartupBlockerKind::ProviderBillingBlocked => EligibilityBlockReason::ProbeUnavailable {
            detail: detail.to_owned(),
        },
        StartupBlockerKind::InvalidLaunchFlags => EligibilityBlockReason::ConflictingLaunchFlags {
            detail: detail.to_owned(),
        },
        StartupBlockerKind::WorkspaceTrustPrompt => EligibilityBlockReason::ProbeUnavailable {
            detail: format!("workspace trust prompt blocked startup: {detail}"),
        },
    }
}

fn format_rejections(rejections: &[CandidateRejection]) -> String {
    rejections
        .iter()
        .map(|r| {
            let who = match &r.account {
                Some(acct) => format!("{}:{acct}", r.client_id),
                None => r.client_id.clone(),
            };
            let model = r.model.as_deref().unwrap_or("default");
            format!(
                "  - {who} (billing={:?}, model={model}): {}",
                r.billing, r.reason
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Builds the ordered entitlement candidates for the primary client plus configured fallback clients.
pub fn build_launch_candidates(
    cfg: &FleetConfig,
    registry: &ClientRegistry,
    probe: &dyn EntitlementProbe,
    req: &CoordinatedSpawnRequest<'_>,
    now_ms: i64,
) -> Result<Vec<LaunchCandidate>, LaunchCoordinatorError> {
    let mut client_order: Vec<String> = vec![req.requested_client_id.clone()];
    let mut seen_clients: BTreeSet<String> =
        BTreeSet::from([req.requested_client_id.to_ascii_lowercase()]);

    if req.fallback_mode == FallbackMode::AllowSubscriptionFallback {
        for fb in &req.allow_fallback_clients {
            let key = fb.trim().to_ascii_lowercase();
            if !key.is_empty() && seen_clients.insert(key.clone()) {
                client_order.push(fb.trim().to_owned());
            }
        }
    }

    let mut candidates = Vec::new();
    for (idx, client_name) in client_order.iter().enumerate() {
        let profile = registry.resolve(client_name).map_err(|source| {
            LaunchCoordinatorError::UnknownClient {
                client: client_name.clone(),
                source,
            }
        })?;
        let is_primary = idx == 0;
        let (resolved_model, resolved_effort) =
            resolve_model_and_effort_for_client(cfg, &profile, req, is_primary);

        let installed = (req.is_client_installed)(&profile.executable);
        let configured_accounts: Vec<(&String, &fleet_core::config::AccountConfig)> = cfg
            .workers
            .accounts
            .iter()
            .filter(|(_, acct)| acct.client == profile.kind)
            .collect();

        if !installed {
            let mut snap = probe.probe_default_client(&profile.id, profile.kind, now_ms);
            snap.probe_error = Some(format!(
                "client executable '{}' not found on PATH",
                profile.executable
            ));
            candidates.push(LaunchCandidate {
                snapshot: snap,
                resolved_model,
                resolved_effort,
            });
            continue;
        }

        if configured_accounts.is_empty() {
            let snap = probe.probe_default_client(&profile.id, profile.kind, now_ms);
            candidates.push(LaunchCandidate {
                snapshot: snap,
                resolved_model,
                resolved_effort,
            });
        } else {
            // Put configured default_account first if it matches this client, then the rest in stable order.
            let mut ordered = configured_accounts;
            if let Some(ref def_acct) = cfg.workers.default_account
                && let Some(pos) = ordered.iter().position(|(name, _)| *name == def_acct)
            {
                let item = ordered.remove(pos);
                ordered.insert(0, item);
            }
            for (acct_name, acct_cfg) in ordered {
                let snap = probe.probe_account(&profile.id, acct_name, acct_cfg, now_ms);
                candidates.push(LaunchCandidate {
                    snapshot: snap,
                    resolved_model: resolved_model.clone(),
                    resolved_effort: resolved_effort.clone(),
                });
            }
        }
    }
    Ok(candidates)
}

fn trust_env_for_launch(base: &TrustEnv, selected: &ResolvedLaunch) -> TrustEnv {
    let mut env = base.clone();
    if let Some(codex_home) = selected.env.get("CODEX_HOME") {
        env.codex_home = Some(PathBuf::from(codex_home));
    }
    if let Some(claude_dir) = selected.env.get("CLAUDE_CONFIG_DIR") {
        env.claude_config_dir = Some(PathBuf::from(claude_dir));
    }
    env
}

/// Pure + boundary coordinator used by both `fleet spawn` and `sim_entitlement_fallback`:
///
/// 1. Evaluates pre-flight entitlements and selects an eligible candidate (strictly forbidding
///    automatic `BillingMode::ApiKey` fallback).
/// 2. Prepares workspace trust in the **selected** account home (`CODEX_HOME` / `CLAUDE_CONFIG_DIR`).
/// 3. Spawns the session via `SessionHost`. If startup readiness detects a fatal model/auth/quota
///    error (for example from a stale local cache), closes the broken tab, records the candidate
///    and its provider identity as blocked, and falls back to the next eligible **subscription**.
/// 4. If all candidates fail, emits one alert via `AlertSink` and returns `AllCandidatesBlocked`.
#[allow(clippy::too_many_lines)]
pub fn execute_spawn_with_fallback(
    cfg: &FleetConfig,
    registry: &ClientRegistry,
    probe: &dyn EntitlementProbe,
    host: &dyn SessionHost,
    alerts: &dyn AlertSink,
    req: &CoordinatedSpawnRequest<'_>,
    now_ms: i64,
) -> Result<CoordinatedSpawnOutcome, LaunchCoordinatorError> {
    let mut candidates = build_launch_candidates(cfg, registry, probe, req, now_ms)?;
    let api_opt_in = match req
        .explicit_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(acct) => ApiOptIn::ExplicitAccount {
            account: acct.to_owned(),
        },
        None => ApiOptIn::Disallowed,
    };
    let policy = FallbackPolicy {
        mode: req.fallback_mode,
        fallback_clients: req.allow_fallback_clients.clone(),
    };

    let mut runtime_rejections: Vec<CandidateRejection> = Vec::new();
    let mut failed_identities: BTreeSet<String> = BTreeSet::new();
    let max_attempts = candidates.len().max(1);

    for _ in 0..max_attempts {
        let resolution =
            resolve_launch_target(&req.requested_client_id, &api_opt_in, &candidates, &policy);
        let Some(selected) = resolution.selected().cloned() else {
            let mut all_rejections = runtime_rejections;
            if let FallbackResolution::Blocked { rejections, .. } = resolution {
                all_rejections.extend(rejections);
            }
            let summary = format_rejections(&all_rejections);
            let _ = alerts.emit(&FleetAlert {
                session_id: req.label.clone(),
                workspace: req.workspace_hint.clone(),
                label: req.label.clone(),
                kind: "spawn-blocked".to_owned(),
                summary: format!("spawn '{}' blocked: no eligible subscription", req.label),
                detail: summary.clone(),
                severity: AlertSeverity::Critical,
            });
            return Err(LaunchCoordinatorError::AllCandidatesBlocked {
                requested_client: req.requested_client_id.clone(),
                rejections: all_rejections,
                summary,
            });
        };

        // Defense in depth: automatic mode must NEVER launch an ApiKey candidate.
        if matches!(api_opt_in, ApiOptIn::Disallowed) && selected.billing == BillingMode::ApiKey {
            let rej = CandidateRejection {
                client_id: selected.client_id.clone(),
                account: selected.account.clone(),
                billing: selected.billing,
                model: selected.model.clone(),
                reason: EligibilityBlockReason::ApiKeyRequiresExplicitOptIn,
            };
            runtime_rejections.push(rej);
            candidates.retain(|c| {
                !(c.snapshot.client_id == selected.client_id
                    && c.snapshot.account == selected.account)
            });
            continue;
        }

        let profile = registry.resolve(&selected.client_id).map_err(|source| {
            LaunchCoordinatorError::UnknownClient {
                client: selected.client_id.clone(),
                source,
            }
        })?;
        let mut argv = build_profile_launch_argv_typed(
            &profile,
            &ProfileLaunchRequest {
                model: selected.model.clone(),
                effort: selected.effort.clone(),
                fast: req.fast,
                reason: req.reason.clone(),
                prompt: req.prompt.clone(),
                cwd: Some(req.cwd.clone()),
            },
        )
        .and_then(|typed| typed.materialize(Some(&req.cwd)))
        .map_err(|source| LaunchCoordinatorError::InvalidLaunchArgs {
            client: profile.id.clone(),
            source,
        })?;
        if !req.extra_args.is_empty() {
            argv.extend(req.extra_args.iter().cloned());
        }

        let trust = if req.prepare_trust {
            let trust_env = trust_env_for_launch(&req.trust_base_env, &selected);
            prepare_workspace_trust(profile.trust_strategy, &req.cwd, &trust_env).map_err(
                |source| LaunchCoordinatorError::TrustPrep {
                    client: profile.id.clone(),
                    source,
                },
            )?
        } else {
            TrustPreparation::NotRequired
        };

        let mut metadata = req.base_metadata.clone();
        if !metadata.contains_key("herdr.role") {
            metadata.insert("fleet.client".to_owned(), profile.id.clone());
        }
        if let Some(ref acct) = selected.account {
            metadata.insert("fleet.account".to_owned(), acct.clone());
        }

        match host.create_session(&CreateSessionRequest {
            label: req.label.clone(),
            cwd: req.cwd.clone(),
            workspace_hint: req.workspace_hint.clone(),
            parent_session: req.parent_session.clone(),
            command: argv.clone(),
            env: selected.env.clone(),
            metadata,
        }) {
            Ok(session) => {
                return Ok(CoordinatedSpawnOutcome {
                    session,
                    resolution,
                    selected,
                    argv,
                    trust,
                    runtime_rejections,
                });
            }
            Err(SessionHostError::StartupBlocked {
                session_id,
                kind,
                detail,
            }) if kind.warrants_subscription_fallback()
                && req.fallback_mode == FallbackMode::AllowSubscriptionFallback
                && matches!(api_opt_in, ApiOptIn::Disallowed) =>
            {
                // Close the broken tab immediately so it never lingers as a zombie `idle` tab.
                let _ = host.close_session(&session_id);

                let reason = blocker_to_reason(kind, selected.model.as_deref(), &detail);
                if let Some(failed) = candidates.iter().find(|c| {
                    c.snapshot.client_id == selected.client_id
                        && c.snapshot.account == selected.account
                }) && let Some(ref ident) = failed.snapshot.account_identity
                {
                    failed_identities.insert(ident.clone());
                }
                runtime_rejections.push(CandidateRejection {
                    client_id: selected.client_id.clone(),
                    account: selected.account.clone(),
                    billing: selected.billing,
                    model: selected.model.clone(),
                    reason,
                });
                candidates.retain(|c| {
                    let same_target = c.snapshot.client_id == selected.client_id
                        && c.snapshot.account == selected.account;
                    let same_failed_ident = c
                        .snapshot
                        .account_identity
                        .as_ref()
                        .is_some_and(|id| failed_identities.contains(id));
                    !same_target && !same_failed_ident
                });
            }
            Err(err) => {
                if let SessionHostError::StartupBlocked { ref session_id, .. } = err {
                    let _ = host.close_session(session_id);
                }
                return Err(LaunchCoordinatorError::Host(err));
            }
        }
    }

    let summary = format_rejections(&runtime_rejections);
    Err(LaunchCoordinatorError::AllCandidatesBlocked {
        requested_client: req.requested_client_id.clone(),
        rejections: runtime_rejections,
        summary,
    })
}

/// Dry-run entitlement preview (performs no trust writes and spawns no terminal).
pub fn preview_launch_resolution(
    cfg: &FleetConfig,
    registry: &ClientRegistry,
    probe: &dyn EntitlementProbe,
    req: &CoordinatedSpawnRequest<'_>,
    now_ms: i64,
) -> Result<(FallbackResolution, Vec<ClientEntitlementSnapshot>), LaunchCoordinatorError> {
    let candidates = build_launch_candidates(cfg, registry, probe, req, now_ms)?;
    let snapshots = candidates.iter().map(|c| c.snapshot.clone()).collect();
    let api_opt_in = match req
        .explicit_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(acct) => ApiOptIn::ExplicitAccount {
            account: acct.to_owned(),
        },
        None => ApiOptIn::Disallowed,
    };
    let policy = FallbackPolicy {
        mode: req.fallback_mode,
        fallback_clients: req.allow_fallback_clients.clone(),
    };
    let resolution =
        resolve_launch_target(&req.requested_client_id, &api_opt_in, &candidates, &policy);
    Ok((resolution, snapshots))
}

/// Checks whether a candidate model exists in a known model catalog (used by `fleet doctor`).
pub fn model_allowed_by_snapshot(snap: &ClientEntitlementSnapshot, model: &str) -> bool {
    let is_ok =
        fleet_core::entitlement::evaluate_entitlement(snap, Some(model), &ApiOptIn::Disallowed);
    matches!(
        is_ok,
        fleet_core::entitlement::AccountEligibility::Eligible { .. }
    )
}

/// Resolves the canonical client kind for a profile ID in `fleet doctor`.
pub fn doctor_client_kinds() -> [(&'static str, ClientKind); 4] {
    [
        ("codex", ClientKind::Codex),
        ("claude", ClientKind::Claude),
        ("agy", ClientKind::Antigravity),
        ("opencode", ClientKind::Opencode),
    ]
}

/// Helper used by tests/callers to inspect whether a path exists as a directory.
pub fn dir_exists(path: &Path) -> bool {
    path.is_dir()
}
