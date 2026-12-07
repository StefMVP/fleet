use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::ClientKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum QuotaStatus {
    Ok,
    Low,
    Exhausted,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum BillingMode {
    Subscription,
    ApiKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AccountAvailability {
    Dispatchable,
    ReadOnly,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AccountQuotaSnapshot {
    pub account: String,
    pub client: ClientKind,
    pub availability: AccountAvailability,
    pub billing: BillingMode,
    pub fetched_at_ms: i64,
    pub used_pct: Option<f64>,
    pub rate_limit_reached: bool,
    pub ordinary_usage_allowed: Option<bool>,
    pub has_paid_credits: bool,
    pub error: Option<String>,
}

/// Evaluates quota status for a single account at `now_ms` with `ttl_ms`.
/// Invariants:
/// - Paid credits NEVER count as subscription headroom.
/// - Stale or errored snapshots fail CLOSED (`Unknown`).
/// - `ApiKey` accounts have no weekly subscription cap (`Ok` when enabled and error-free).
pub fn evaluate_quota(snap: &AccountQuotaSnapshot, now_ms: i64, ttl_ms: i64) -> QuotaStatus {
    if snap.availability != AccountAvailability::Dispatchable || snap.error.is_some() {
        return QuotaStatus::Unknown;
    }
    if snap.billing == BillingMode::ApiKey {
        return QuotaStatus::Ok;
    }
    let age_ms = now_ms.saturating_sub(snap.fetched_at_ms);
    if age_ms < 0 || age_ms > ttl_ms {
        return QuotaStatus::Unknown;
    }
    if snap.rate_limit_reached || snap.ordinary_usage_allowed == Some(false) {
        return QuotaStatus::Exhausted;
    }
    let Some(used_pct) = snap.used_pct else {
        return QuotaStatus::Unknown;
    };
    if !used_pct.is_finite() || used_pct < 0.0 {
        return QuotaStatus::Unknown;
    }
    if used_pct >= 100.0 {
        return QuotaStatus::Exhausted;
    }
    if used_pct >= 90.0 {
        return QuotaStatus::Low;
    }
    QuotaStatus::Ok
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AccountSelection {
    Selected {
        account: String,
        billing: BillingMode,
        status: QuotaStatus,
    },
    Blocked {
        reason: String,
    },
}

/// Selects an account for `client` without hardcoding personal names (`codex1`/`codex2`).
/// Rules:
/// 1. Subscription accounts with `Ok` or `Low` status always win first (preferring `Ok` and lower `used_pct`).
/// 2. Automatic `ApiKey` fallback is permitted ONLY when every enabled subscription account for `client`
///    is CONFIRMED `Exhausted` (never when any subscription account is merely `Unknown`).
pub fn select_account(
    accounts: &[AccountQuotaSnapshot],
    client: ClientKind,
    now_ms: i64,
    ttl_ms: i64,
) -> AccountSelection {
    let eligible: Vec<&AccountQuotaSnapshot> = accounts
        .iter()
        .filter(|a| a.client == client && a.availability == AccountAvailability::Dispatchable)
        .collect();

    if eligible.is_empty() {
        return AccountSelection::Blocked {
            reason: format!("no enabled dispatchable accounts configured for {client:?}"),
        };
    }

    let mut subs_best: Option<(&AccountQuotaSnapshot, QuotaStatus, f64)> = None;
    let mut any_sub_unknown = false;
    let mut sub_count = 0_usize;
    let mut api_candidates: Vec<&AccountQuotaSnapshot> = Vec::new();

    for acct in eligible {
        let status = evaluate_quota(acct, now_ms, ttl_ms);
        match acct.billing {
            BillingMode::Subscription => {
                sub_count += 1;
                match status {
                    QuotaStatus::Ok | QuotaStatus::Low => {
                        let used = acct.used_pct.unwrap_or(100.0);
                        let better = match subs_best {
                            None => true,
                            Some((best_acct, best_status, best_used)) => {
                                (status == QuotaStatus::Ok && best_status == QuotaStatus::Low)
                                    || (status == best_status
                                        && (used < best_used
                                            || ((used - best_used).abs() < f64::EPSILON
                                                && acct.account < best_acct.account)))
                            }
                        };
                        if better {
                            subs_best = Some((acct, status, used));
                        }
                    }
                    QuotaStatus::Unknown => {
                        any_sub_unknown = true;
                    }
                    QuotaStatus::Exhausted => {}
                }
            }
            BillingMode::ApiKey => {
                if status == QuotaStatus::Ok {
                    api_candidates.push(acct);
                }
            }
        }
    }

    if let Some((acct, status, _)) = subs_best {
        return AccountSelection::Selected {
            account: acct.account.clone(),
            billing: BillingMode::Subscription,
            status,
        };
    }

    if any_sub_unknown {
        return AccountSelection::Blocked {
            reason:
                "subscription quota unknown; refusing paid API fallback until confirmed exhausted"
                    .to_owned(),
        };
    }

    api_candidates.sort_by(|a, b| a.account.cmp(&b.account));
    if let Some(api) = api_candidates.first() {
        return AccountSelection::Selected {
            account: api.account.clone(),
            billing: BillingMode::ApiKey,
            status: QuotaStatus::Ok,
        };
    }

    if sub_count > 0 {
        AccountSelection::Blocked {
            reason: "all subscription accounts exhausted and no API fallback configured".to_owned(),
        }
    } else {
        AccountSelection::Blocked {
            reason: "no usable account available".to_owned(),
        }
    }
}
