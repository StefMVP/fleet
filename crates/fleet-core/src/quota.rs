use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use crate::config::BillingMode;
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
pub enum AccountAvailability {
    Dispatchable,
    ReadOnly,
    Disabled,
}

/// Explicit policy controlling whether paid API-key accounts may be chosen.
///
/// `SubscriptionOnly` is the default for all automatic selection and fallback paths:
/// paid API-key accounts are explicit toggles and must NEVER be selected automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum AccountSelectionPolicy {
    SubscriptionOnly,
    ExplicitAccount { account: String },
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
/// - `ApiKey` and `Local` accounts have no weekly subscription cap (`Ok` when enabled and error-free).
pub fn evaluate_quota(snap: &AccountQuotaSnapshot, now_ms: i64, ttl_ms: i64) -> QuotaStatus {
    if snap.availability != AccountAvailability::Dispatchable || snap.error.is_some() {
        return QuotaStatus::Unknown;
    }
    match snap.billing {
        BillingMode::ApiKey | BillingMode::Local => return QuotaStatus::Ok,
        BillingMode::Subscription | BillingMode::FreeTier => {}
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

/// Selects a subscription account for `client` without hardcoding personal names.
///
/// Invariant: paid `ApiKey` accounts NEVER participate in automatic selection or fallback.
/// Use `select_account_with_policy` with `AccountSelectionPolicy::ExplicitAccount` to
/// toggle onto a named API-key account explicitly.
pub fn select_account(
    accounts: &[AccountQuotaSnapshot],
    client: ClientKind,
    now_ms: i64,
    ttl_ms: i64,
) -> AccountSelection {
    select_account_with_policy(
        accounts,
        client,
        &AccountSelectionPolicy::SubscriptionOnly,
        now_ms,
        ttl_ms,
    )
}

/// Selects an account under an explicit `AccountSelectionPolicy`.
/// Rules:
/// 1. `SubscriptionOnly`: only `Subscription` accounts with `Ok` or `Low` status may be chosen
///    (preferring `Ok` and lower `used_pct`). `ApiKey` accounts are strictly ignored.
/// 2. `ExplicitAccount`: selects only the named dispatchable account, including `ApiKey` when
///    explicitly toggled on by the caller.
#[allow(clippy::too_many_lines)]
pub fn select_account_with_policy(
    accounts: &[AccountQuotaSnapshot],
    client: ClientKind,
    policy: &AccountSelectionPolicy,
    now_ms: i64,
    ttl_ms: i64,
) -> AccountSelection {
    match policy {
        AccountSelectionPolicy::ExplicitAccount { account } => {
            let Some(found) = accounts
                .iter()
                .find(|a| a.client == client && a.account == *account)
            else {
                return AccountSelection::Blocked {
                    reason: format!("explicit account '{account}' not configured for {client:?}"),
                };
            };
            if found.availability != AccountAvailability::Dispatchable {
                return AccountSelection::Blocked {
                    reason: format!(
                        "explicit account '{account}' is not dispatchable ({:?})",
                        found.availability
                    ),
                };
            }
            let status = evaluate_quota(found, now_ms, ttl_ms);
            match status {
                QuotaStatus::Ok | QuotaStatus::Low => AccountSelection::Selected {
                    account: found.account.clone(),
                    billing: found.billing,
                    status,
                },
                QuotaStatus::Exhausted => AccountSelection::Blocked {
                    reason: format!("explicit account '{account}' quota exhausted"),
                },
                QuotaStatus::Unknown => AccountSelection::Blocked {
                    reason: format!("explicit account '{account}' quota unknown or errored"),
                },
            }
        }
        AccountSelectionPolicy::SubscriptionOnly => {
            let eligible: Vec<&AccountQuotaSnapshot> = accounts
                .iter()
                .filter(|a| {
                    a.client == client && a.availability == AccountAvailability::Dispatchable
                })
                .collect();

            if eligible.is_empty() {
                return AccountSelection::Blocked {
                    reason: format!("no enabled dispatchable accounts configured for {client:?}"),
                };
            }

            let mut subs_best: Option<(&AccountQuotaSnapshot, QuotaStatus, f64)> = None;
            let mut any_sub_unknown = false;
            let mut sub_count = 0_usize;
            let mut api_only_count = 0_usize;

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
                                        (status == QuotaStatus::Ok
                                            && best_status == QuotaStatus::Low)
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
                        // Explicit-toggle only: never eligible for automatic selection or fallback.
                        api_only_count += 1;
                    }
                    BillingMode::FreeTier | BillingMode::Local => {}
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
                    reason: "subscription quota unknown; refusing automatic API fallback"
                        .to_owned(),
                };
            }

            if sub_count > 0 {
                AccountSelection::Blocked {
                    reason: "all subscription accounts exhausted (API-key accounts require explicit toggle)"
                        .to_owned(),
                }
            } else if api_only_count > 0 {
                AccountSelection::Blocked {
                    reason: "only API-key accounts configured; explicit --account toggle required"
                        .to_owned(),
                }
            } else {
                AccountSelection::Blocked {
                    reason: "no usable subscription account available".to_owned(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub_snap(name: &str, used_pct: f64, exhausted: bool) -> AccountQuotaSnapshot {
        AccountQuotaSnapshot {
            account: name.to_owned(),
            client: ClientKind::Codex,
            availability: AccountAvailability::Dispatchable,
            billing: BillingMode::Subscription,
            fetched_at_ms: 100_000,
            used_pct: Some(used_pct),
            rate_limit_reached: exhausted,
            ordinary_usage_allowed: Some(!exhausted),
            has_paid_credits: false,
            error: None,
        }
    }

    fn api_snap(name: &str) -> AccountQuotaSnapshot {
        AccountQuotaSnapshot {
            account: name.to_owned(),
            client: ClientKind::Codex,
            availability: AccountAvailability::Dispatchable,
            billing: BillingMode::ApiKey,
            fetched_at_ms: 100_000,
            used_pct: None,
            rate_limit_reached: false,
            ordinary_usage_allowed: Some(true),
            has_paid_credits: true,
            error: None,
        }
    }

    #[test]
    fn automatic_selection_never_falls_back_to_api_key_even_when_subscriptions_exhausted() {
        let accounts = vec![sub_snap("sub-a", 100.0, true), api_snap("promo-api")];
        let got = select_account(&accounts, ClientKind::Codex, 105_000, 60_000);
        assert!(
            matches!(got, AccountSelection::Blocked { .. }),
            "automatic selection must never fall back to ApiKey: got {got:?}"
        );
    }

    #[test]
    fn explicit_account_toggle_allows_named_api_key_account() {
        let accounts = vec![sub_snap("sub-a", 100.0, true), api_snap("promo-api")];
        let got = select_account_with_policy(
            &accounts,
            ClientKind::Codex,
            &AccountSelectionPolicy::ExplicitAccount {
                account: "promo-api".to_owned(),
            },
            105_000,
            60_000,
        );
        assert_eq!(
            got,
            AccountSelection::Selected {
                account: "promo-api".to_owned(),
                billing: BillingMode::ApiKey,
                status: QuotaStatus::Ok,
            }
        );
    }
}
