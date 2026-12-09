use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{BillingMode, ClientKind};
use crate::quota::{AccountAvailability, QuotaStatus};

/// Explicit subscription / plan state inferred from a client's credentials or config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "tier_kind", rename_all = "kebab-case")]
pub enum SubscriptionPlan {
    Paid { tier: String },
    Free,
    ApiKey,
    Local,
    Unknown,
}

/// Explicit credential health state for a client account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialState {
    Valid,
    Missing,
    Expired,
    NotApplicable,
}

/// Explicit model-catalog visibility for an account.
/// Distinguishes "known supported list" from "client does not publish a local catalog".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "catalog", rename_all = "kebab-case")]
pub enum ModelSupport {
    Known { models: Vec<String> },
    NotChecked,
}

/// Explicit observed quota state for a client account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum QuotaObservation {
    Ok,
    Low,
    Exhausted { resets_at: Option<String> },
    Unknown,
}

impl QuotaObservation {
    pub const fn as_quota_status(&self) -> QuotaStatus {
        match self {
            Self::Ok => QuotaStatus::Ok,
            Self::Low => QuotaStatus::Low,
            Self::Exhausted { .. } => QuotaStatus::Exhausted,
            Self::Unknown => QuotaStatus::Unknown,
        }
    }
}

/// Closed reason why a candidate account/client cannot serve a launch request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "code", rename_all = "kebab-case")]
pub enum EligibilityBlockReason {
    Disabled,
    ReadOnly,
    ApiKeyRequiresExplicitOptIn,
    MissingCredentials,
    CredentialsExpired,
    PlanDowngradedToFree {
        model: String,
    },
    ModelNotSupported {
        model: String,
        available_count: usize,
    },
    ModelDisabled {
        model: String,
    },
    OfflineModelConfigured {
        model: String,
    },
    ConflictingLaunchFlags {
        detail: String,
    },
    QuotaExhausted {
        resets_at: Option<String>,
    },
    PaidApiEnvOverride {
        env_var: String,
    },
    ClientNotInstalled {
        executable: String,
    },
    DuplicateFailedIdentity {
        identity: String,
        failed_account: String,
    },
    ProbeUnavailable {
        detail: String,
    },
}

impl EligibilityBlockReason {
    /// Whether this failure applies to the underlying provider identity as a whole
    /// (so another local config directory logged into the exact same account will fail identically).
    pub const fn is_identity_wide(&self) -> bool {
        match self {
            Self::PlanDowngradedToFree { .. }
            | Self::ModelNotSupported { .. }
            | Self::QuotaExhausted { .. }
            | Self::CredentialsExpired => true,
            Self::Disabled
            | Self::ReadOnly
            | Self::ApiKeyRequiresExplicitOptIn
            | Self::MissingCredentials
            | Self::ModelDisabled { .. }
            | Self::OfflineModelConfigured { .. }
            | Self::ConflictingLaunchFlags { .. }
            | Self::PaidApiEnvOverride { .. }
            | Self::ClientNotInstalled { .. }
            | Self::DuplicateFailedIdentity { .. }
            | Self::ProbeUnavailable { .. } => false,
        }
    }
}

impl fmt::Display for EligibilityBlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("account is disabled"),
            Self::ReadOnly => f.write_str("account is read-only (dispatch=false)"),
            Self::ApiKeyRequiresExplicitOptIn => f.write_str(
                "API-key billing requires explicit --account opt-in (never auto-fallback)",
            ),
            Self::MissingCredentials => f.write_str("credentials missing; sign in required"),
            Self::CredentialsExpired => {
                f.write_str("credentials expired; re-authentication required")
            }
            Self::PlanDowngradedToFree { model } => {
                write!(
                    f,
                    "account plan is free and does not include model '{model}'"
                )
            }
            Self::ModelNotSupported {
                model,
                available_count,
            } => write!(
                f,
                "model '{model}' is not in account's {available_count} supported model(s)"
            ),
            Self::ModelDisabled { model } => {
                write!(f, "model '{model}' is disabled in client config")
            }
            Self::OfflineModelConfigured { model } => {
                write!(
                    f,
                    "model '{model}' points to an offline placeholder endpoint"
                )
            }
            Self::ConflictingLaunchFlags { detail } => {
                write!(f, "conflicting launch flags: {detail}")
            }
            Self::QuotaExhausted { resets_at } => match resets_at {
                Some(ts) => write!(f, "subscription quota exhausted (resets at {ts})"),
                None => f.write_str("subscription quota exhausted"),
            },
            Self::PaidApiEnvOverride { env_var } => {
                write!(
                    f,
                    "{env_var} is set in environment; refusing implicit paid API billing"
                )
            }
            Self::ClientNotInstalled { executable } => {
                write!(f, "client executable '{executable}' not found on PATH")
            }
            Self::DuplicateFailedIdentity {
                identity,
                failed_account,
            } => write!(
                f,
                "shares provider identity '{identity}' with already-blocked account '{failed_account}'"
            ),
            Self::ProbeUnavailable { detail } => write!(f, "entitlement probe failed: {detail}"),
        }
    }
}

/// Explicit eligibility outcome for one account/client snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum AccountEligibility {
    Eligible {
        plan: SubscriptionPlan,
        quota: QuotaStatus,
    },
    Blocked {
        reason: EligibilityBlockReason,
    },
}

/// Pure, adapter-populated snapshot of a client/account's local entitlement state.
/// Zero booleans: every lifecycle axis is a closed enum or option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClientEntitlementSnapshot {
    pub client: ClientKind,
    pub client_id: String,
    pub account: Option<String>,
    pub home: Option<String>,
    pub env: BTreeMap<String, String>,
    pub account_identity: Option<String>,
    /// Epoch milliseconds when this snapshot's auth/model state was last refreshed from the provider.
    /// Used to propagate fresher provider-wide plan/model truth across multiple homes sharing `account_identity`.
    #[serde(default)]
    pub refreshed_at_ms: Option<i64>,
    pub availability: AccountAvailability,
    pub billing: BillingMode,
    pub plan: SubscriptionPlan,
    pub credential_state: CredentialState,
    pub paid_api_env_override: Option<String>,
    pub default_model: Option<String>,
    pub model_support: ModelSupport,
    pub disabled_models: Vec<String>,
    pub offline_models: Vec<String>,
    pub paid_api_models: Vec<String>,
    pub quota: QuotaObservation,
    pub probe_error: Option<String>,
}

impl ClientEntitlementSnapshot {
    pub fn display_target(&self) -> String {
        match &self.account {
            Some(acct) => format!("{}:{acct}", self.client_id),
            None => self.client_id.clone(),
        }
    }
}

/// Explicit policy for whether `fleet spawn` may switch to another subscription client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FallbackMode {
    AllowSubscriptionFallback,
    FailFastNoFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FallbackPolicy {
    pub mode: FallbackMode,
    pub fallback_clients: Vec<String>,
}

/// Explicit mode controlling whether an API-key account may be selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "opt_in", rename_all = "kebab-case")]
pub enum ApiOptIn {
    /// Default: paid API-key accounts are strictly forbidden.
    Disallowed,
    /// Caller explicitly named an account (`--account <name>`).
    ExplicitAccount { account: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCandidate {
    pub snapshot: ClientEntitlementSnapshot,
    pub resolved_model: Option<String>,
    pub resolved_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CandidateRejection {
    pub client_id: String,
    pub account: Option<String>,
    pub billing: BillingMode,
    pub model: Option<String>,
    pub reason: EligibilityBlockReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedLaunch {
    pub client_id: String,
    pub account: Option<String>,
    pub billing: BillingMode,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub env: BTreeMap<String, String>,
}

/// Explicit outcome of pre-flight entitlement & subscription-only fallback resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
pub enum FallbackResolution {
    Primary {
        selected: ResolvedLaunch,
    },
    ExplicitApiSelected {
        selected: ResolvedLaunch,
    },
    FallbackSameClient {
        from_account: Option<String>,
        reason: EligibilityBlockReason,
        selected: ResolvedLaunch,
        rejections: Vec<CandidateRejection>,
    },
    FallbackOtherClient {
        from_client: String,
        reason: EligibilityBlockReason,
        selected: ResolvedLaunch,
        rejections: Vec<CandidateRejection>,
    },
    Blocked {
        requested_client: String,
        rejections: Vec<CandidateRejection>,
    },
}

impl FallbackResolution {
    pub fn selected(&self) -> Option<&ResolvedLaunch> {
        match self {
            Self::Primary { selected }
            | Self::ExplicitApiSelected { selected }
            | Self::FallbackSameClient { selected, .. }
            | Self::FallbackOtherClient { selected, .. } => Some(selected),
            Self::Blocked { .. } => None,
        }
    }
}

/// Evaluates whether a single client/account snapshot can serve `requested_model`.
#[allow(clippy::too_many_lines)]
pub fn evaluate_entitlement(
    snap: &ClientEntitlementSnapshot,
    requested_model: Option<&str>,
    api_opt_in: &ApiOptIn,
) -> AccountEligibility {
    let allow_explicit_api = match api_opt_in {
        ApiOptIn::Disallowed => false,
        ApiOptIn::ExplicitAccount { account } => snap.account.as_deref() == Some(account.as_str()),
    };

    match snap.availability {
        AccountAvailability::Disabled => {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::Disabled,
            };
        }
        AccountAvailability::ReadOnly => {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ReadOnly,
            };
        }
        AccountAvailability::Dispatchable => {}
    }

    if let Some(ref detail) = snap.probe_error {
        return AccountEligibility::Blocked {
            reason: EligibilityBlockReason::ProbeUnavailable {
                detail: detail.clone(),
            },
        };
    }

    if let Some(ref env_var) = snap.paid_api_env_override
        && !allow_explicit_api
    {
        return AccountEligibility::Blocked {
            reason: EligibilityBlockReason::PaidApiEnvOverride {
                env_var: env_var.clone(),
            },
        };
    }

    match snap.billing {
        BillingMode::ApiKey if !allow_explicit_api => {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ApiKeyRequiresExplicitOptIn,
            };
        }
        BillingMode::ApiKey
        | BillingMode::Subscription
        | BillingMode::FreeTier
        | BillingMode::Local => {}
    }

    let effective_model = requested_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            snap.default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

    if let Some(model) = effective_model {
        if !allow_explicit_api
            && snap
                .paid_api_models
                .iter()
                .any(|m| m.eq_ignore_ascii_case(model))
        {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ApiKeyRequiresExplicitOptIn,
            };
        }
        if snap
            .offline_models
            .iter()
            .any(|m| m.eq_ignore_ascii_case(model))
        {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::OfflineModelConfigured {
                    model: model.to_owned(),
                },
            };
        }
        if snap
            .disabled_models
            .iter()
            .any(|m| m.eq_ignore_ascii_case(model))
        {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ModelDisabled {
                    model: model.to_owned(),
                },
            };
        }
    }

    match snap.credential_state {
        CredentialState::Missing => {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::MissingCredentials,
            };
        }
        CredentialState::Expired => {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::CredentialsExpired,
            };
        }
        CredentialState::Valid | CredentialState::NotApplicable => {}
    }

    match &snap.quota {
        QuotaObservation::Exhausted { resets_at } => {
            return AccountEligibility::Blocked {
                reason: EligibilityBlockReason::QuotaExhausted {
                    resets_at: resets_at.clone(),
                },
            };
        }
        QuotaObservation::Ok | QuotaObservation::Low | QuotaObservation::Unknown => {}
    }

    match &snap.model_support {
        ModelSupport::Known { models } => {
            if let Some(model) = effective_model
                && !models.iter().any(|avail| avail.eq_ignore_ascii_case(model))
            {
                let reason = match snap.plan {
                    SubscriptionPlan::Free => EligibilityBlockReason::PlanDowngradedToFree {
                        model: model.to_owned(),
                    },
                    SubscriptionPlan::Paid { .. }
                    | SubscriptionPlan::ApiKey
                    | SubscriptionPlan::Local
                    | SubscriptionPlan::Unknown => EligibilityBlockReason::ModelNotSupported {
                        model: model.to_owned(),
                        available_count: models.len(),
                    },
                };
                return AccountEligibility::Blocked { reason };
            }
        }
        ModelSupport::NotChecked => {}
    }

    AccountEligibility::Eligible {
        plan: snap.plan.clone(),
        quota: snap.quota.as_quota_status(),
    }
}

fn to_resolved(candidate: &LaunchCandidate) -> ResolvedLaunch {
    ResolvedLaunch {
        client_id: candidate.snapshot.client_id.clone(),
        account: candidate.snapshot.account.clone(),
        billing: candidate.snapshot.billing,
        model: candidate.resolved_model.clone(),
        effort: candidate.resolved_effort.clone(),
        env: candidate.snapshot.env.clone(),
    }
}

/// Propagates fresher provider-wide plan and model-catalog observations across snapshots that
/// share the same `account_identity` (for example, two local Codex homes signed into the same
/// `ChatGPT` account where one refreshed after a plan downgrade and the other holds a stale JWT).
pub fn reconcile_shared_identities(candidates: &[LaunchCandidate]) -> Vec<LaunchCandidate> {
    let mut freshest: BTreeMap<&str, (i64, &ClientEntitlementSnapshot)> = BTreeMap::new();
    for cand in candidates {
        if let (Some(ident), Some(ts)) = (
            cand.snapshot.account_identity.as_deref(),
            cand.snapshot.refreshed_at_ms,
        ) && freshest.get(ident).is_none_or(|(best_ts, _)| ts > *best_ts)
        {
            freshest.insert(ident, (ts, &cand.snapshot));
        }
    }

    candidates
        .iter()
        .map(|cand| {
            let mut next = cand.clone();
            if let Some(ident) = cand.snapshot.account_identity.as_deref()
                && let Some((fresh_ts, fresh_snap)) = freshest.get(ident)
                && cand
                    .snapshot
                    .refreshed_at_ms
                    .is_none_or(|cur_ts| *fresh_ts > cur_ts)
            {
                if fresh_snap.plan != SubscriptionPlan::Unknown {
                    next.snapshot.plan = fresh_snap.plan.clone();
                }
                if matches!(fresh_snap.model_support, ModelSupport::Known { .. }) {
                    next.snapshot.model_support = fresh_snap.model_support.clone();
                }
                next.snapshot.refreshed_at_ms = Some(*fresh_ts);
            }
            next
        })
        .collect()
}

/// Resolves which client/account should serve a launch request.
///
/// Hard invariants:
/// 1. `BillingMode::ApiKey` is ONLY chosen when `api_opt_in` is `ExplicitAccount` matching that
///    exact account. Automatic selection and fallback NEVER choose `BillingMode::ApiKey`.
/// 2. Cross-client fallback ONLY selects an eligible `BillingMode::Subscription` candidate.
/// 3. Multiple accounts sharing the same `account_identity` skip duplicate retries once that
///    identity fails with an identity-wide block reason (e.g. plan downgrade or quota exhaustion).
#[allow(clippy::too_many_lines)]
pub fn resolve_launch_target(
    requested_client_id: &str,
    api_opt_in: &ApiOptIn,
    candidates: &[LaunchCandidate],
    policy: &FallbackPolicy,
) -> FallbackResolution {
    let reconciled = reconcile_shared_identities(candidates);
    let candidates = reconciled.as_slice();
    let mut rejections = Vec::new();

    if let ApiOptIn::ExplicitAccount { account } = api_opt_in {
        let matched = candidates
            .iter()
            .find(|c| c.snapshot.account.as_deref() == Some(account.as_str()));
        let Some(cand) = matched else {
            rejections.push(CandidateRejection {
                client_id: requested_client_id.to_owned(),
                account: Some(account.clone()),
                billing: BillingMode::Subscription,
                model: None,
                reason: EligibilityBlockReason::ProbeUnavailable {
                    detail: format!("account '{account}' not found"),
                },
            });
            return FallbackResolution::Blocked {
                requested_client: requested_client_id.to_owned(),
                rejections,
            };
        };
        return match evaluate_entitlement(
            &cand.snapshot,
            cand.resolved_model.as_deref(),
            api_opt_in,
        ) {
            AccountEligibility::Eligible { .. } => {
                let selected = to_resolved(cand);
                if cand.snapshot.billing == BillingMode::ApiKey {
                    FallbackResolution::ExplicitApiSelected { selected }
                } else {
                    FallbackResolution::Primary { selected }
                }
            }
            AccountEligibility::Blocked { reason } => {
                rejections.push(CandidateRejection {
                    client_id: cand.snapshot.client_id.clone(),
                    account: cand.snapshot.account.clone(),
                    billing: cand.snapshot.billing,
                    model: cand.resolved_model.clone(),
                    reason,
                });
                FallbackResolution::Blocked {
                    requested_client: requested_client_id.to_owned(),
                    rejections,
                }
            }
        };
    }

    let mut failed_identities: BTreeMap<String, String> = BTreeMap::new();
    let mut first_primary_rejection: Option<(Option<String>, EligibilityBlockReason)> = None;

    // Phase 1: evaluate candidates for the requested client (primary + same-client subscriptions).
    let primary_candidates: Vec<&LaunchCandidate> = candidates
        .iter()
        .filter(|c| {
            c.snapshot
                .client_id
                .eq_ignore_ascii_case(requested_client_id)
        })
        .collect();

    for (idx, cand) in primary_candidates.iter().enumerate() {
        if let Some(ref ident) = cand.snapshot.account_identity
            && let Some(prev_acct) = failed_identities.get(ident)
        {
            rejections.push(CandidateRejection {
                client_id: cand.snapshot.client_id.clone(),
                account: cand.snapshot.account.clone(),
                billing: cand.snapshot.billing,
                model: cand.resolved_model.clone(),
                reason: EligibilityBlockReason::DuplicateFailedIdentity {
                    identity: ident.clone(),
                    failed_account: prev_acct.clone(),
                },
            });
            continue;
        }

        match evaluate_entitlement(
            &cand.snapshot,
            cand.resolved_model.as_deref(),
            &ApiOptIn::Disallowed,
        ) {
            AccountEligibility::Eligible { .. } => {
                let selected = to_resolved(cand);
                let had_subscription_failure =
                    first_primary_rejection.as_ref().is_some_and(|(_, r)| {
                        !matches!(
                            r,
                            EligibilityBlockReason::Disabled
                                | EligibilityBlockReason::ReadOnly
                                | EligibilityBlockReason::ApiKeyRequiresExplicitOptIn
                        )
                    });
                if idx == 0 || !had_subscription_failure {
                    return FallbackResolution::Primary { selected };
                }
                let (from_account, reason) =
                    first_primary_rejection.unwrap_or((None, EligibilityBlockReason::Disabled));
                return FallbackResolution::FallbackSameClient {
                    from_account,
                    reason,
                    selected,
                    rejections,
                };
            }
            AccountEligibility::Blocked { reason } => {
                if reason.is_identity_wide()
                    && let Some(ref ident) = cand.snapshot.account_identity
                {
                    failed_identities
                        .entry(ident.clone())
                        .or_insert_with(|| cand.snapshot.display_target());
                }
                let is_more_informative = match &first_primary_rejection {
                    None => true,
                    Some((_, prev)) => {
                        matches!(
                            prev,
                            EligibilityBlockReason::Disabled
                                | EligibilityBlockReason::ReadOnly
                                | EligibilityBlockReason::ApiKeyRequiresExplicitOptIn
                        ) && !matches!(
                            reason,
                            EligibilityBlockReason::Disabled
                                | EligibilityBlockReason::ReadOnly
                                | EligibilityBlockReason::ApiKeyRequiresExplicitOptIn
                        )
                    }
                };
                if is_more_informative {
                    first_primary_rejection = Some((cand.snapshot.account.clone(), reason.clone()));
                }
                rejections.push(CandidateRejection {
                    client_id: cand.snapshot.client_id.clone(),
                    account: cand.snapshot.account.clone(),
                    billing: cand.snapshot.billing,
                    model: cand.resolved_model.clone(),
                    reason,
                });
            }
        }
    }

    match policy.mode {
        FallbackMode::FailFastNoFallback => {
            return FallbackResolution::Blocked {
                requested_client: requested_client_id.to_owned(),
                rejections,
            };
        }
        FallbackMode::AllowSubscriptionFallback => {}
    }

    // Phase 2: cross-client fallback — strictly subscription-backed clients only (NEVER ApiKey).
    let mut visited_clients = BTreeSet::new();
    visited_clients.insert(requested_client_id.to_ascii_lowercase());

    for fb_client in &policy.fallback_clients {
        let key = fb_client.trim().to_ascii_lowercase();
        if key.is_empty() || !visited_clients.insert(key.clone()) {
            continue;
        }
        for cand in candidates
            .iter()
            .filter(|c| c.snapshot.client_id.eq_ignore_ascii_case(&key))
        {
            // Hard guard: automatic cross-client fallback ONLY accepts Subscription billing.
            match cand.snapshot.billing {
                BillingMode::Subscription => {}
                BillingMode::ApiKey => {
                    rejections.push(CandidateRejection {
                        client_id: cand.snapshot.client_id.clone(),
                        account: cand.snapshot.account.clone(),
                        billing: cand.snapshot.billing,
                        model: cand.resolved_model.clone(),
                        reason: EligibilityBlockReason::ApiKeyRequiresExplicitOptIn,
                    });
                    continue;
                }
                BillingMode::FreeTier | BillingMode::Local => {
                    rejections.push(CandidateRejection {
                        client_id: cand.snapshot.client_id.clone(),
                        account: cand.snapshot.account.clone(),
                        billing: cand.snapshot.billing,
                        model: cand.resolved_model.clone(),
                        reason: EligibilityBlockReason::ProbeUnavailable {
                            detail: "cross-client fallback requires an active subscription client"
                                .to_owned(),
                        },
                    });
                    continue;
                }
            }

            if let Some(ref ident) = cand.snapshot.account_identity
                && let Some(prev_acct) = failed_identities.get(ident)
            {
                rejections.push(CandidateRejection {
                    client_id: cand.snapshot.client_id.clone(),
                    account: cand.snapshot.account.clone(),
                    billing: cand.snapshot.billing,
                    model: cand.resolved_model.clone(),
                    reason: EligibilityBlockReason::DuplicateFailedIdentity {
                        identity: ident.clone(),
                        failed_account: prev_acct.clone(),
                    },
                });
                continue;
            }

            match evaluate_entitlement(
                &cand.snapshot,
                cand.resolved_model.as_deref(),
                &ApiOptIn::Disallowed,
            ) {
                AccountEligibility::Eligible { .. } => {
                    let reason = first_primary_rejection.map_or_else(
                        || EligibilityBlockReason::ProbeUnavailable {
                            detail: format!("primary client '{requested_client_id}' unavailable"),
                        },
                        |(_, r)| r,
                    );
                    return FallbackResolution::FallbackOtherClient {
                        from_client: requested_client_id.to_owned(),
                        reason,
                        selected: to_resolved(cand),
                        rejections,
                    };
                }
                AccountEligibility::Blocked { reason } => {
                    if reason.is_identity_wide()
                        && let Some(ref ident) = cand.snapshot.account_identity
                    {
                        failed_identities
                            .entry(ident.clone())
                            .or_insert_with(|| cand.snapshot.display_target());
                    }
                    rejections.push(CandidateRejection {
                        client_id: cand.snapshot.client_id.clone(),
                        account: cand.snapshot.account.clone(),
                        billing: cand.snapshot.billing,
                        model: cand.resolved_model.clone(),
                        reason,
                    });
                }
            }
        }
    }

    FallbackResolution::Blocked {
        requested_client: requested_client_id.to_owned(),
        rejections,
    }
}

/// Closed taxonomy of fatal provider/model/auth/quota errors observable on a terminal screen
/// across Codex, Claude Code, `OpenCode`, and Antigravity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SessionFatalErrorKind {
    ModelNotSupported,
    AuthExpiredOrMissing,
    QuotaExhausted,
    ProviderBillingBlocked,
    InvalidLaunchFlags,
}

impl SessionFatalErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModelNotSupported => "model-not-supported",
            Self::AuthExpiredOrMissing => "auth-expired-or-missing",
            Self::QuotaExhausted => "quota-exhausted",
            Self::ProviderBillingBlocked => "provider-billing-blocked",
            Self::InvalidLaunchFlags => "invalid-launch-flags",
        }
    }
}

impl fmt::Display for SessionFatalErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Explicit runtime health state of a live terminal session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "health", rename_all = "kebab-case")]
pub enum SessionHealthState {
    Healthy,
    FatalError {
        kind: SessionFatalErrorKind,
        excerpt: String,
    },
}

fn looks_like_source_code_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("//")
        || lower.starts_with('#')
        || lower.starts_with("fn ")
        || lower.starts_with("pub ")
        || lower.starts_with("let ")
        || lower.starts_with("assert")
        || lower.starts_with("def ")
        || lower.starts_with("const ")
        || lower.contains("contains(\"")
        || lower.contains("assert_eq!")
        || lower.contains("=> some(")
}

/// Strips ANSI CSI/OSC escape sequences so fatal-error detection works cleanly on raw PTY text.
pub fn strip_ansi_escapes(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if bytes[i] == b']' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Pure, cross-client detector for fatal turn/startup errors in terminal screen text.
///
/// Strips ANSI escape sequences and inspects only the trailing 24 non-empty lines so
/// historical errors from earlier resolved turns do not trigger false alarms, and skips
/// obvious source-code lines when an agent is editing tests or docs that quote error text.
pub fn detect_session_fatal_error(raw_screen: &str) -> Option<(SessionFatalErrorKind, String)> {
    let clean_screen = strip_ansi_escapes(raw_screen);
    let non_empty: Vec<&str> = clean_screen
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(24);
    // Scan from newest line backward so the most recent terminal condition wins.
    for line in non_empty[start..].iter().rev() {
        if looks_like_source_code_line(line) {
            continue;
        }
        // Ignore forwarded child notifications (`<hc>t6ky ... hit an error...`) when checking
        // whether THIS terminal itself failed; the parent's own turn error appears on its own line.
        if line.starts_with("<hc>") || line.starts_with("› <hc>") {
            continue;
        }
        let lower = line.to_ascii_lowercase();

        // 1. Model not supported / missing / disabled / offline (Codex, Claude, OpenCode, Agy).
        let model_unsupported = lower.contains("model is not supported when using codex")
            || lower.contains("your chatgpt model list doesn't include")
            || lower.contains("there's an issue with the selected model")
            || (lower.contains("does not have access to") && lower.contains("model"))
            || (lower.contains("selected model") && lower.contains("not available"))
            || (lower.contains("provider") && lower.contains("offline"))
            || (lower.contains("model") && lower.contains("is disabled"));
        if model_unsupported {
            return Some((SessionFatalErrorKind::ModelNotSupported, (*line).to_owned()));
        }

        // 2. Invalid launch flags (e.g. Agy `--effort is not supported for model "..."`).
        let invalid_flags = lower.contains("--effort is not supported for model")
            || lower.contains("conflicts with --effort")
            || lower.contains("failed to apply model override");
        if invalid_flags {
            return Some((
                SessionFatalErrorKind::InvalidLaunchFlags,
                (*line).to_owned(),
            ));
        }

        // 3. Subscription / free-tier quota exhausted (Agy, Claude, Codex, OpenCode).
        let quota_exhausted = lower.contains("individual quota reached")
            || lower.contains("free usage limit reached")
            || lower.contains("you've hit your limit")
            || lower.contains("you have hit your usage limit")
            || lower.contains("weekly usage limit reached")
            || lower.contains("provider.free-limit")
            || (lower.contains("resourceexhausted") && lower.contains("quota"));
        if quota_exhausted {
            return Some((SessionFatalErrorKind::QuotaExhausted, (*line).to_owned()));
        }

        // 4. Billing / credit block (Claude, API accounts).
        let billing_blocked = lower.contains("credit balance is too low")
            || lower.contains("insufficient_quota")
            || lower.contains("billing hard limit");
        if billing_blocked {
            return Some((
                SessionFatalErrorKind::ProviderBillingBlocked,
                (*line).to_owned(),
            ));
        }

        // 5. Missing or expired authentication (Agy, Claude, Codex, OpenCode).
        let auth_error = lower.contains("you are not logged into antigravity")
            || lower.contains("oauth token has expired")
            || lower.contains("invalid authentication credentials")
            || lower.contains("please run /login")
            || lower.contains("authentication failed: token_expired")
            || lower.contains("invalid api key · please run /login");
        if auth_error {
            return Some((
                SessionFatalErrorKind::AuthExpiredOrMissing,
                (*line).to_owned(),
            ));
        }
    }
    None
}

/// Evaluates explicit `SessionHealthState` from an ANSI-stripped screen capture.
pub fn evaluate_session_health(clean_screen: &str) -> SessionHealthState {
    match detect_session_fatal_error(clean_screen) {
        Some((kind, excerpt)) => SessionHealthState::FatalError { kind, excerpt },
        None => SessionHealthState::Healthy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(
        client: ClientKind,
        client_id: &str,
        account: Option<&str>,
        billing: BillingMode,
        plan: SubscriptionPlan,
    ) -> ClientEntitlementSnapshot {
        ClientEntitlementSnapshot {
            client,
            client_id: client_id.to_owned(),
            account: account.map(str::to_owned),
            home: None,
            env: BTreeMap::new(),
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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn codex_free_downgrade_falls_back_to_subscription_client_and_never_api_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut codex_sub1 = snap(
            ClientKind::Codex,
            "codex",
            Some("acct-a"),
            BillingMode::Subscription,
            SubscriptionPlan::Free,
        );
        codex_sub1.account_identity = Some("acct-id-1".to_owned());
        codex_sub1.model_support = ModelSupport::Known {
            models: vec!["gpt-6-luna".to_owned()],
        };

        // Second home shares the exact same downgraded ChatGPT identity.
        let mut codex_sub2 = snap(
            ClientKind::Codex,
            "codex",
            Some("acct-b"),
            BillingMode::Subscription,
            SubscriptionPlan::Paid {
                tier: "pro".to_owned(),
            },
        );
        codex_sub2.account_identity = Some("acct-id-1".to_owned());
        codex_sub2.model_support = ModelSupport::Known {
            models: vec!["gpt-6.2-astra".to_owned()],
        };

        // API key supports the model, but MUST NEVER be selected automatically.
        let mut codex_api = snap(
            ClientKind::Codex,
            "codex",
            Some("promo-api"),
            BillingMode::ApiKey,
            SubscriptionPlan::ApiKey,
        );
        codex_api.model_support = ModelSupport::Known {
            models: vec!["gpt-6.2-astra".to_owned()],
        };

        let claude_sub = snap(
            ClientKind::Claude,
            "claude",
            None,
            BillingMode::Subscription,
            SubscriptionPlan::Paid {
                tier: "max".to_owned(),
            },
        );

        let candidates = vec![
            LaunchCandidate {
                snapshot: codex_sub1,
                resolved_model: Some("gpt-6.2-astra".to_owned()),
                resolved_effort: Some("high".to_owned()),
            },
            LaunchCandidate {
                snapshot: codex_sub2,
                resolved_model: Some("gpt-6.2-astra".to_owned()),
                resolved_effort: Some("high".to_owned()),
            },
            LaunchCandidate {
                snapshot: codex_api,
                resolved_model: Some("gpt-6.2-astra".to_owned()),
                resolved_effort: Some("high".to_owned()),
            },
            LaunchCandidate {
                snapshot: claude_sub,
                resolved_model: Some("claude-opus-5-5".to_owned()),
                resolved_effort: Some("medium".to_owned()),
            },
        ];

        let res = resolve_launch_target(
            "codex",
            &ApiOptIn::Disallowed,
            &candidates,
            &FallbackPolicy {
                mode: FallbackMode::AllowSubscriptionFallback,
                fallback_clients: vec!["claude".to_owned(), "agy".to_owned()],
            },
        );

        match res {
            FallbackResolution::FallbackOtherClient {
                from_client,
                reason,
                selected,
                rejections,
            } => {
                assert_eq!(from_client, "codex");
                assert_eq!(
                    reason,
                    EligibilityBlockReason::PlanDowngradedToFree {
                        model: "gpt-6.2-astra".to_owned()
                    }
                );
                assert_eq!(selected.client_id, "claude");
                assert_eq!(selected.billing, BillingMode::Subscription);
                assert!(rejections.iter().any(|r| matches!(
                    r.reason,
                    EligibilityBlockReason::DuplicateFailedIdentity { .. }
                )));
                assert!(rejections.iter().any(|r| matches!(
                    r.reason,
                    EligibilityBlockReason::ApiKeyRequiresExplicitOptIn
                )));
                Ok(())
            }
            other => Err(format!("expected FallbackOtherClient to claude, got {other:?}").into()),
        }
    }

    #[test]
    fn explicit_account_opt_in_selects_api_key_toggle() {
        let mut codex_api = snap(
            ClientKind::Codex,
            "codex",
            Some("promo-api"),
            BillingMode::ApiKey,
            SubscriptionPlan::ApiKey,
        );
        codex_api.model_support = ModelSupport::Known {
            models: vec!["gpt-6.2-astra".to_owned()],
        };
        let candidates = vec![LaunchCandidate {
            snapshot: codex_api,
            resolved_model: Some("gpt-6.2-astra".to_owned()),
            resolved_effort: Some("medium".to_owned()),
        }];

        let res = resolve_launch_target(
            "codex",
            &ApiOptIn::ExplicitAccount {
                account: "promo-api".to_owned(),
            },
            &candidates,
            &FallbackPolicy {
                mode: FallbackMode::AllowSubscriptionFallback,
                fallback_clients: vec!["claude".to_owned()],
            },
        );
        assert!(matches!(
            res,
            FallbackResolution::ExplicitApiSelected { .. }
        ));
    }

    #[test]
    fn opencode_offline_and_paid_models_are_blocked_in_auto_mode() {
        let mut oc = snap(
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

        assert_eq!(
            evaluate_entitlement(&oc, None, &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::OfflineModelConfigured {
                    model: "local-offline/offline".to_owned()
                }
            }
        );
        assert_eq!(
            evaluate_entitlement(&oc, Some("opencode/legacy-model"), &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ModelDisabled {
                    model: "opencode/legacy-model".to_owned()
                }
            }
        );
        assert_eq!(
            evaluate_entitlement(&oc, Some("paid-provider/fast-v1"), &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ApiKeyRequiresExplicitOptIn
            }
        );
        assert!(matches!(
            evaluate_entitlement(&oc, Some("opencode/default-free"), &ApiOptIn::Disallowed),
            AccountEligibility::Eligible { .. }
        ));
    }

    #[test]
    fn screen_fatal_error_detector_covers_all_four_clients_and_ignores_code_lines() {
        assert_eq!(
            detect_session_fatal_error(
                "■ The 'gpt-6.2-astra' model is not supported when using Codex with a ChatGPT account."
            )
            .map(|(k, _)| k),
            Some(SessionFatalErrorKind::ModelNotSupported)
        );
        assert_eq!(
            detect_session_fatal_error(
                "Individual quota reached. Please upgrade your subscription to increase your limits."
            )
            .map(|(k, _)| k),
            Some(SessionFatalErrorKind::QuotaExhausted)
        );
        assert_eq!(
            detect_session_fatal_error(
                "Free usage limit reached. Connect a provider or subscribe to OpenCode Go."
            )
            .map(|(k, _)| k),
            Some(SessionFatalErrorKind::QuotaExhausted)
        );
        assert_eq!(
            detect_session_fatal_error("You've hit your limit · resets 5pm").map(|(k, _)| k),
            Some(SessionFatalErrorKind::QuotaExhausted)
        );
        assert_eq!(
            detect_session_fatal_error("Credit balance is too low").map(|(k, _)| k),
            Some(SessionFatalErrorKind::ProviderBillingBlocked)
        );
        assert_eq!(
            detect_session_fatal_error("You are not logged into Antigravity.").map(|(k, _)| k),
            Some(SessionFatalErrorKind::AuthExpiredOrMissing)
        );
        assert_eq!(
            detect_session_fatal_error(
                "failed to apply model override: --effort is not supported for model \"gemini-4-neon-medium\""
            )
            .map(|(k, _)| k),
            Some(SessionFatalErrorKind::InvalidLaunchFlags)
        );
        // Forwarded child alert alone must not mark a healthy parent terminal as broken.
        assert_eq!(
            detect_session_fatal_error(
                "› <hc>worker-2 review-task hit an error: Individual quota reached.</hc>"
            ),
            None
        );
        // Source code lines quoting error strings must not false-positive.
        assert_eq!(
            detect_session_fatal_error(
                "    let msg = \"model is not supported when using codex\";\n    assert_eq!(detect(msg), Some(ModelNotSupported));"
            ),
            None
        );
    }
}
