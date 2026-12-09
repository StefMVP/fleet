use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fleet_core::config::{AccountConfig, BillingMode, ClientKind};
use fleet_core::entitlement::{
    ClientEntitlementSnapshot, CredentialState, ModelSupport, QuotaObservation, SubscriptionPlan,
};
use fleet_core::paths::expand_tilde;
use fleet_core::quota::AccountAvailability;

/// Port for inspecting local client credentials, plan tier, model catalogs, and cached quota.
///
/// Implementations must be fast, read-only, and never log secrets or tokens.
pub trait EntitlementProbe: Send + Sync + std::fmt::Debug {
    fn probe_account(
        &self,
        client_id: &str,
        account_name: &str,
        account: &AccountConfig,
        now_ms: i64,
    ) -> ClientEntitlementSnapshot;

    fn probe_default_client(
        &self,
        client_id: &str,
        client: ClientKind,
        now_ms: i64,
    ) -> ClientEntitlementSnapshot;
}

/// Local filesystem adapter that reads each client's native auth, config, model cache,
/// and optional usage-limit cache files without hardcoding personal account names or paths.
#[derive(Debug, Clone)]
pub struct SystemEntitlementProbe {
    pub home: PathBuf,
    pub xdg_config_home: Option<PathBuf>,
    pub usage_cache_dir: Option<PathBuf>,
    pub env_overrides: BTreeMap<String, String>,
}

struct ProbeTarget<'a> {
    client_id: &'a str,
    account_name: Option<&'a str>,
    dir: &'a Path,
    availability: AccountAvailability,
    configured_billing: Option<BillingMode>,
    env_var_override: Option<&'a str>,
}

impl SystemEntitlementProbe {
    pub fn from_env() -> Self {
        let home = std::env::var("HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        let xdg_config_home = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);
        let usage_cache_dir = std::env::var("FLEET_USAGE_CACHE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let candidate = home.join(".cache/omarchy/agent-usage");
                candidate.is_dir().then_some(candidate)
            });
        let mut env_overrides = BTreeMap::new();
        for key in [
            "CODEX_HOME",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
        ] {
            if let Ok(val) = std::env::var(key)
                && !val.trim().is_empty()
            {
                env_overrides.insert(key.to_owned(), val);
            }
        }
        Self {
            home,
            xdg_config_home,
            usage_cache_dir,
            env_overrides,
        }
    }

    pub fn for_home(home: PathBuf) -> Self {
        Self {
            home,
            xdg_config_home: None,
            usage_cache_dir: None,
            env_overrides: BTreeMap::new(),
        }
    }

    fn expand_home(&self, raw: &str) -> PathBuf {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("~/") {
            self.home.join(rest)
        } else if trimmed == "~" {
            self.home.clone()
        } else {
            expand_tilde(trimmed)
        }
    }

    fn env_val(&self, key: &str) -> Option<&str> {
        self.env_overrides
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.trim().is_empty())
    }

    fn availability_for(account: &AccountConfig) -> AccountAvailability {
        if !account.enabled {
            AccountAvailability::Disabled
        } else if !account.dispatch {
            AccountAvailability::ReadOnly
        } else {
            AccountAvailability::Dispatchable
        }
    }

    fn default_env_var(client: ClientKind) -> Option<&'static str> {
        match client {
            ClientKind::Codex => Some("CODEX_HOME"),
            ClientKind::Claude => Some("CLAUDE_CONFIG_DIR"),
            ClientKind::Antigravity
            | ClientKind::Cursor
            | ClientKind::Opencode
            | ClientKind::Pi
            | ClientKind::Custom => None,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn probe_codex(&self, target: &ProbeTarget<'_>, now_ms: i64) -> ClientEntitlementSnapshot {
        let client_id = target.client_id;
        let account_name = target.account_name;
        let home_dir = target.dir;
        let availability = target.availability;
        let configured_billing = target.configured_billing;
        let env_var_override = target.env_var_override;
        let mut env = BTreeMap::new();
        let env_key = env_var_override.unwrap_or("CODEX_HOME");
        env.insert(env_key.to_owned(), home_dir.to_string_lossy().into_owned());

        let mut billing = configured_billing.unwrap_or(BillingMode::Subscription);
        let mut plan = SubscriptionPlan::Unknown;
        let mut credential_state = CredentialState::Missing;
        let mut account_identity = None;
        let mut refreshed_at_ms: Option<i64> = None;

        let auth_path = home_dir.join("auth.json");
        if let Ok(raw) = fs::read_to_string(&auth_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            if let Some(ts) = val
                .get("last_refresh")
                .and_then(serde_json::Value::as_str)
                .and_then(parse_rfc3339_ms)
            {
                refreshed_at_ms = Some(ts);
            }
            let auth_mode = val
                .get("auth_mode")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if auth_mode == "apikey" {
                billing = configured_billing.unwrap_or(BillingMode::ApiKey);
                plan = SubscriptionPlan::ApiKey;
                let has_key = val
                    .get("OPENAI_API_KEY")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                credential_state = if has_key {
                    CredentialState::Valid
                } else {
                    CredentialState::Missing
                };
            } else if let Some(tokens) = val.get("tokens").and_then(serde_json::Value::as_object) {
                let id_claims = tokens
                    .get("id_token")
                    .and_then(serde_json::Value::as_str)
                    .and_then(decode_jwt_payload);
                let access_claims = tokens
                    .get("access_token")
                    .and_then(serde_json::Value::as_str)
                    .and_then(decode_jwt_payload);
                let has_refresh = tokens
                    .get("refresh_token")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());

                let auth_obj = id_claims
                    .as_ref()
                    .and_then(|c| c.get("https://api.openai.com/auth"))
                    .or_else(|| {
                        access_claims
                            .as_ref()
                            .and_then(|c| c.get("https://api.openai.com/auth"))
                    })
                    .and_then(serde_json::Value::as_object);

                if let Some(auth_obj) = auth_obj {
                    if let Some(plan_raw) = auth_obj
                        .get("chatgpt_plan_type")
                        .and_then(serde_json::Value::as_str)
                    {
                        let trimmed = plan_raw.trim();
                        if trimmed.eq_ignore_ascii_case("free") {
                            plan = SubscriptionPlan::Free;
                        } else if !trimmed.is_empty() {
                            plan = SubscriptionPlan::Paid {
                                tier: trimmed.to_owned(),
                            };
                        }
                    }
                    account_identity = auth_obj
                        .get("chatgpt_account_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                }

                let access_exp_secs = access_claims
                    .as_ref()
                    .and_then(|c| c.get("exp"))
                    .and_then(serde_json::Value::as_i64);
                let now_secs = now_ms / 1000;
                if let Some(exp) = access_exp_secs
                    && exp < now_secs
                    && !has_refresh
                {
                    credential_state = CredentialState::Expired;
                } else {
                    credential_state = CredentialState::Valid;
                }
            }
        }

        let default_model = fs::read_to_string(home_dir.join("config.toml"))
            .ok()
            .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok())
            .and_then(|val| {
                val.get("model")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
            });

        let model_support = fs::read_to_string(home_dir.join("models_cache.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|val| {
                if let Some(fetched) = val
                    .get("fetched_at")
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_rfc3339_ms)
                    && refreshed_at_ms.is_none_or(|cur| fetched > cur)
                {
                    refreshed_at_ms = Some(fetched);
                }
                let arr = val.get("models")?.as_array()?;
                let slugs: Vec<String> = arr
                    .iter()
                    .filter_map(|m| m.get("slug").and_then(serde_json::Value::as_str))
                    .map(str::to_owned)
                    .collect();
                Some(ModelSupport::Known { models: slugs })
            })
            .unwrap_or(ModelSupport::NotChecked);

        let quota = match billing {
            BillingMode::ApiKey | BillingMode::Local => QuotaObservation::Ok,
            BillingMode::Subscription | BillingMode::FreeTier => {
                let prefix = account_name.unwrap_or("codex");
                self.probe_cached_usage_limits(prefix, now_ms)
            }
        };

        ClientEntitlementSnapshot {
            client: ClientKind::Codex,
            client_id: client_id.to_owned(),
            account: account_name.map(str::to_owned),
            home: Some(home_dir.to_string_lossy().into_owned()),
            env,
            account_identity,
            refreshed_at_ms,
            availability,
            billing,
            plan,
            credential_state,
            paid_api_env_override: None,
            default_model,
            model_support,
            disabled_models: Vec::new(),
            offline_models: Vec::new(),
            paid_api_models: Vec::new(),
            quota,
            probe_error: None,
        }
    }

    fn probe_claude(&self, target: &ProbeTarget<'_>, now_ms: i64) -> ClientEntitlementSnapshot {
        let client_id = target.client_id;
        let account_name = target.account_name;
        let config_dir = target.dir;
        let availability = target.availability;
        let configured_billing = target.configured_billing;
        let env_var_override = target.env_var_override;
        let mut env = BTreeMap::new();
        if account_name.is_some() {
            let env_key = env_var_override.unwrap_or("CLAUDE_CONFIG_DIR");
            env.insert(
                env_key.to_owned(),
                config_dir.to_string_lossy().into_owned(),
            );
        }

        let billing = configured_billing.unwrap_or(BillingMode::Subscription);
        let paid_api_env_override = if billing == BillingMode::ApiKey {
            None
        } else {
            self.env_val("ANTHROPIC_API_KEY")
                .map(|_| "ANTHROPIC_API_KEY".to_owned())
        };

        let mut plan = SubscriptionPlan::Unknown;
        let mut credential_state = CredentialState::Missing;

        let cred_path = config_dir.join(".credentials.json");
        if let Ok(raw) = fs::read_to_string(&cred_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(oauth) = val
                .get("claudeAiOauth")
                .and_then(serde_json::Value::as_object)
        {
            if let Some(sub) = oauth
                .get("subscriptionType")
                .and_then(serde_json::Value::as_str)
            {
                let trimmed = sub.trim();
                if trimmed.eq_ignore_ascii_case("free") {
                    plan = SubscriptionPlan::Free;
                } else if !trimmed.is_empty() {
                    plan = SubscriptionPlan::Paid {
                        tier: trimmed.to_owned(),
                    };
                }
            }
            let expires_at = oauth.get("expiresAt").and_then(serde_json::Value::as_i64);
            let has_refresh = oauth
                .get("refreshToken")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if let Some(exp) = expires_at
                && exp < now_ms
                && !has_refresh
            {
                credential_state = CredentialState::Expired;
            } else {
                credential_state = CredentialState::Valid;
            }
        }

        let default_model = fs::read_to_string(config_dir.join("settings.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|val| {
                val.get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            });

        let quota = match billing {
            BillingMode::ApiKey | BillingMode::Local => QuotaObservation::Ok,
            BillingMode::Subscription | BillingMode::FreeTier => {
                self.probe_cached_usage_limits("claude", now_ms)
            }
        };

        ClientEntitlementSnapshot {
            client: ClientKind::Claude,
            client_id: client_id.to_owned(),
            account: account_name.map(str::to_owned),
            home: Some(config_dir.to_string_lossy().into_owned()),
            env,
            account_identity: None,
            refreshed_at_ms: None,
            availability,
            billing,
            plan,
            credential_state,
            paid_api_env_override,
            default_model,
            model_support: ModelSupport::NotChecked,
            disabled_models: Vec::new(),
            offline_models: Vec::new(),
            paid_api_models: Vec::new(),
            quota,
            probe_error: None,
        }
    }

    fn probe_antigravity(
        &self,
        target: &ProbeTarget<'_>,
        now_ms: i64,
    ) -> ClientEntitlementSnapshot {
        let client_id = target.client_id;
        let account_name = target.account_name;
        let agy_dir = target.dir;
        let availability = target.availability;
        let configured_billing = target.configured_billing;
        let billing = configured_billing.unwrap_or(BillingMode::Subscription);
        let settings_path = agy_dir.join("settings.json");
        let onboarding_path = agy_dir.join("cache/onboarding.json");

        let default_model = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|val| {
                val.get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            });

        let credential_state = if let Ok(raw) = fs::read_to_string(&onboarding_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            if val
                .get("onboardingComplete")
                .and_then(serde_json::Value::as_bool)
                == Some(false)
            {
                CredentialState::Missing
            } else {
                CredentialState::Valid
            }
        } else if settings_path.is_file() {
            CredentialState::Valid
        } else {
            CredentialState::Missing
        };

        let (quota, tier_label) = self.probe_cached_usage_limits_with_tier("agy", now_ms);
        let plan = match tier_label {
            Some(tier) if tier.eq_ignore_ascii_case("free") => SubscriptionPlan::Free,
            Some(tier) if !tier.is_empty() => SubscriptionPlan::Paid { tier },
            _ => SubscriptionPlan::Unknown,
        };

        ClientEntitlementSnapshot {
            client: ClientKind::Antigravity,
            client_id: client_id.to_owned(),
            account: account_name.map(str::to_owned),
            home: Some(agy_dir.to_string_lossy().into_owned()),
            env: BTreeMap::new(),
            account_identity: None,
            refreshed_at_ms: None,
            availability,
            billing,
            plan,
            credential_state,
            paid_api_env_override: None,
            default_model,
            model_support: ModelSupport::NotChecked,
            disabled_models: Vec::new(),
            offline_models: Vec::new(),
            paid_api_models: Vec::new(),
            quota,
            probe_error: None,
        }
    }

    fn probe_opencode(target: &ProbeTarget<'_>) -> ClientEntitlementSnapshot {
        let client_id = target.client_id;
        let account_name = target.account_name;
        let config_dir = target.dir;
        let availability = target.availability;
        let configured_billing = target.configured_billing;
        let cfg_path = if config_dir.is_file() {
            config_dir.to_path_buf()
        } else {
            config_dir.join("opencode.json")
        };

        let mut default_model = None;
        let mut disabled_models = Vec::new();
        let mut offline_models = Vec::new();
        let mut paid_api_models = Vec::new();

        if let Ok(raw) = fs::read_to_string(&cfg_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            default_model = val
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);

            let providers = val
                .get("providers")
                .or_else(|| val.get("provider"))
                .and_then(serde_json::Value::as_object);
            if let Some(providers) = providers {
                for (prov_id, prov_cfg) in providers {
                    let prov_lower = prov_id.to_ascii_lowercase();
                    let prov_name_lower = prov_cfg
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let prov_is_offline =
                        prov_lower.contains("offline") || prov_name_lower.contains("offline");

                    if let Some(models) = prov_cfg
                        .get("models")
                        .and_then(serde_json::Value::as_object)
                    {
                        for (model_id, mcfg) in models {
                            let full_id = format!("{prov_id}/{model_id}");
                            if mcfg.get("disabled").and_then(serde_json::Value::as_bool)
                                == Some(true)
                            {
                                disabled_models.push(full_id.clone());
                            }
                            if prov_is_offline || model_id.eq_ignore_ascii_case("offline") {
                                offline_models.push(full_id.clone());
                            }
                            if let Some(cost) =
                                mcfg.get("cost").and_then(serde_json::Value::as_object)
                            {
                                let input = cost
                                    .get("input")
                                    .and_then(serde_json::Value::as_f64)
                                    .unwrap_or(0.0);
                                let output = cost
                                    .get("output")
                                    .and_then(serde_json::Value::as_f64)
                                    .unwrap_or(0.0);
                                if input > 0.0 || output > 0.0 {
                                    paid_api_models.push(full_id);
                                }
                            }
                        }
                    }
                }
            }
        }

        let billing = configured_billing.unwrap_or(BillingMode::FreeTier);
        let plan = match billing {
            BillingMode::Subscription => SubscriptionPlan::Unknown,
            BillingMode::ApiKey => SubscriptionPlan::ApiKey,
            BillingMode::FreeTier => SubscriptionPlan::Free,
            BillingMode::Local => SubscriptionPlan::Local,
        };

        ClientEntitlementSnapshot {
            client: ClientKind::Opencode,
            client_id: client_id.to_owned(),
            account: account_name.map(str::to_owned),
            home: Some(config_dir.to_string_lossy().into_owned()),
            env: BTreeMap::new(),
            account_identity: None,
            refreshed_at_ms: None,
            availability,
            billing,
            plan,
            credential_state: CredentialState::NotApplicable,
            paid_api_env_override: None,
            default_model,
            model_support: ModelSupport::NotChecked,
            disabled_models,
            offline_models,
            paid_api_models,
            quota: QuotaObservation::Unknown,
            probe_error: None,
        }
    }

    fn probe_cached_usage_limits(&self, prefix: &str, now_ms: i64) -> QuotaObservation {
        self.probe_cached_usage_limits_with_tier(prefix, now_ms).0
    }

    /// Reads the newest matching `<prefix>-limits-*.json` cache file if present.
    /// A 100%-used window counts as `Exhausted` ONLY while its `resetsAt` timestamp is still in the future.
    fn probe_cached_usage_limits_with_tier(
        &self,
        prefix: &str,
        now_ms: i64,
    ) -> (QuotaObservation, Option<String>) {
        let Some(ref dir) = self.usage_cache_dir else {
            return (QuotaObservation::Unknown, None);
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return (QuotaObservation::Unknown, None);
        };
        let needle = format!("{prefix}-limits-");
        let mut newest: Option<(i64, serde_json::Value)> = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with(&needle)
                || !Path::new(name_str)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            let Ok(raw) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let fetched = val
                .get("fetchedAtMs")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            if newest.as_ref().is_none_or(|(best, _)| fetched > *best) {
                newest = Some((fetched, val));
            }
        }
        let Some((_, val)) = newest else {
            return (QuotaObservation::Unknown, None);
        };
        let tier = val
            .get("tierLabel")
            .or_else(|| val.get("planLabel"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let Some(limits) = val.get("limits").and_then(serde_json::Value::as_array) else {
            return (QuotaObservation::Unknown, tier);
        };
        let mut worst = QuotaObservation::Ok;
        for window in limits {
            let pct = window
                .get("percent")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let resets_at = window
                .get("resetsAt")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let reset_in_future = resets_at
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .is_none_or(|ts| ts > now_ms);
            if !reset_in_future {
                continue;
            }
            if pct >= 1.0 {
                return (QuotaObservation::Exhausted { resets_at }, tier);
            }
            if pct >= 0.9 {
                worst = QuotaObservation::Low;
            }
        }
        (worst, tier)
    }
}

impl EntitlementProbe for SystemEntitlementProbe {
    fn probe_account(
        &self,
        client_id: &str,
        account_name: &str,
        account: &AccountConfig,
        now_ms: i64,
    ) -> ClientEntitlementSnapshot {
        let availability = Self::availability_for(account);
        let home_dir = self.expand_home(&account.home);
        let env_var = account
            .env_var
            .as_deref()
            .or_else(|| Self::default_env_var(account.client));

        let target = ProbeTarget {
            client_id,
            account_name: Some(account_name),
            dir: &home_dir,
            availability,
            configured_billing: account.billing,
            env_var_override: env_var,
        };

        match account.client {
            ClientKind::Codex => self.probe_codex(&target, now_ms),
            ClientKind::Claude => self.probe_claude(&target, now_ms),
            ClientKind::Antigravity => self.probe_antigravity(&target, now_ms),
            ClientKind::Opencode => Self::probe_opencode(&target),
            ClientKind::Cursor | ClientKind::Pi | ClientKind::Custom => {
                let mut env = BTreeMap::new();
                if let Some(k) = env_var {
                    env.insert(k.to_owned(), home_dir.to_string_lossy().into_owned());
                }
                ClientEntitlementSnapshot {
                    client: account.client,
                    client_id: client_id.to_owned(),
                    account: Some(account_name.to_owned()),
                    home: Some(home_dir.to_string_lossy().into_owned()),
                    env,
                    account_identity: None,
                    refreshed_at_ms: None,
                    availability,
                    billing: account.billing.unwrap_or(BillingMode::Subscription),
                    plan: SubscriptionPlan::Unknown,
                    credential_state: CredentialState::NotApplicable,
                    paid_api_env_override: None,
                    default_model: None,
                    model_support: ModelSupport::NotChecked,
                    disabled_models: Vec::new(),
                    offline_models: Vec::new(),
                    paid_api_models: Vec::new(),
                    quota: QuotaObservation::Unknown,
                    probe_error: None,
                }
            }
        }
    }

    fn probe_default_client(
        &self,
        client_id: &str,
        client: ClientKind,
        now_ms: i64,
    ) -> ClientEntitlementSnapshot {
        match client {
            ClientKind::Codex => {
                let home_dir = self
                    .env_val("CODEX_HOME")
                    .map_or_else(|| self.home.join(".codex"), |v| self.expand_home(v));
                self.probe_codex(
                    &ProbeTarget {
                        client_id,
                        account_name: None,
                        dir: &home_dir,
                        availability: AccountAvailability::Dispatchable,
                        configured_billing: None,
                        env_var_override: None,
                    },
                    now_ms,
                )
            }
            ClientKind::Claude => {
                let cfg_dir = self
                    .env_val("CLAUDE_CONFIG_DIR")
                    .map_or_else(|| self.home.join(".claude"), |v| self.expand_home(v));
                self.probe_claude(
                    &ProbeTarget {
                        client_id,
                        account_name: None,
                        dir: &cfg_dir,
                        availability: AccountAvailability::Dispatchable,
                        configured_billing: None,
                        env_var_override: None,
                    },
                    now_ms,
                )
            }
            ClientKind::Antigravity => {
                let agy_dir = self.home.join(".gemini/antigravity-cli");
                self.probe_antigravity(
                    &ProbeTarget {
                        client_id,
                        account_name: None,
                        dir: &agy_dir,
                        availability: AccountAvailability::Dispatchable,
                        configured_billing: None,
                        env_var_override: None,
                    },
                    now_ms,
                )
            }
            ClientKind::Opencode => {
                let cfg_dir = self.xdg_config_home.as_ref().map_or_else(
                    || self.home.join(".config/opencode"),
                    |d| d.join("opencode"),
                );
                Self::probe_opencode(&ProbeTarget {
                    client_id,
                    account_name: None,
                    dir: &cfg_dir,
                    availability: AccountAvailability::Dispatchable,
                    configured_billing: None,
                    env_var_override: None,
                })
            }
            ClientKind::Cursor | ClientKind::Pi | ClientKind::Custom => ClientEntitlementSnapshot {
                client,
                client_id: client_id.to_owned(),
                account: None,
                home: None,
                env: BTreeMap::new(),
                account_identity: None,
                refreshed_at_ms: None,
                availability: AccountAvailability::Dispatchable,
                billing: BillingMode::Subscription,
                plan: SubscriptionPlan::Unknown,
                credential_state: CredentialState::NotApplicable,
                paid_api_env_override: None,
                default_model: None,
                model_support: ModelSupport::NotChecked,
                disabled_models: Vec::new(),
                offline_models: Vec::new(),
                paid_api_models: Vec::new(),
                quota: QuotaObservation::Unknown,
                probe_error: None,
            },
        }
    }
}

/// Decodes the JSON payload segment (index 1) of a JWT using RFC 4648 base64url without verification.
/// Used strictly read-only to inspect non-secret `chatgpt_plan_type` / `exp` / `chatgpt_account_id`.
pub fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let bytes = decode_base64url(payload_b64)?;
    serde_json::from_slice(&bytes).ok()
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let mut vals: Vec<u8> = Vec::with_capacity(input.len());
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => continue,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut idx = 0;
    while idx < vals.len() {
        let rem = vals.len() - idx;
        if rem < 2 {
            return None;
        }
        let b0 = vals[idx];
        let b1 = vals[idx + 1];
        out.push((b0 << 2) | (b1 >> 4));
        if rem >= 3 {
            let b2 = vals[idx + 2];
            out.push((b1 << 4) | (b2 >> 2));
            if rem >= 4 {
                let b3 = vals[idx + 3];
                out.push((b2 << 6) | b3);
            }
        }
        idx += 4;
    }
    Some(out)
}

/// Parses an RFC 3339 UTC or offset timestamp into Unix epoch milliseconds.
fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let trimmed = input.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = trimmed.get(0..4)?.parse().ok()?;
    let month: u32 = trimmed.get(5..7)?.parse().ok()?;
    let day: u32 = trimmed.get(8..10)?.parse().ok()?;
    let hour: u32 = trimmed.get(11..13)?.parse().ok()?;
    let minute: u32 = trimmed.get(14..16)?.parse().ok()?;
    let second: u32 = trimmed.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = trimmed.get(19..)?;
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        let frac = after_dot.get(..digits_len)?;
        let mut scale = 100_i64;
        for digit in frac.bytes().take(3) {
            millis += i64::from(digit - b'0') * scale;
            scale /= 10;
        }
        rest = after_dot.get(digits_len..)?;
    }

    let offset_secs: i64 = if rest.eq_ignore_ascii_case("Z") {
        0
    } else if rest.len() == 6 && rest.as_bytes()[3] == b':' {
        let sign: i64 = match rest.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let off_h: i64 = rest.get(1..3)?.parse().ok()?;
        let off_m: i64 = rest.get(4..6)?.parse().ok()?;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (off_h * 3600 + off_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
        - offset_secs;
    Some(secs * 1000 + millis)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let adjusted_month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Deterministic in-memory `EntitlementProbe` for `sim-check` simulations.
#[derive(Debug, Default)]
pub struct SimEntitlementProbe {
    accounts: Mutex<BTreeMap<String, ClientEntitlementSnapshot>>,
    defaults: Mutex<BTreeMap<String, ClientEntitlementSnapshot>>,
}

impl SimEntitlementProbe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_account(&self, account_name: impl Into<String>, snap: ClientEntitlementSnapshot) {
        if let Ok(mut guard) = self.accounts.lock() {
            guard.insert(account_name.into(), snap);
        }
    }

    pub fn set_default(&self, client_id: impl Into<String>, snap: ClientEntitlementSnapshot) {
        if let Ok(mut guard) = self.defaults.lock() {
            guard.insert(client_id.into().to_ascii_lowercase(), snap);
        }
    }
}

impl EntitlementProbe for SimEntitlementProbe {
    fn probe_account(
        &self,
        client_id: &str,
        account_name: &str,
        account: &AccountConfig,
        _now_ms: i64,
    ) -> ClientEntitlementSnapshot {
        if let Ok(guard) = self.accounts.lock()
            && let Some(found) = guard.get(account_name)
        {
            return found.clone();
        }
        ClientEntitlementSnapshot {
            client: account.client,
            client_id: client_id.to_owned(),
            account: Some(account_name.to_owned()),
            home: Some(account.home.clone()),
            env: BTreeMap::new(),
            account_identity: None,
            refreshed_at_ms: None,
            availability: if !account.enabled {
                AccountAvailability::Disabled
            } else if !account.dispatch {
                AccountAvailability::ReadOnly
            } else {
                AccountAvailability::Dispatchable
            },
            billing: account.billing.unwrap_or(BillingMode::Subscription),
            plan: SubscriptionPlan::Unknown,
            credential_state: CredentialState::Missing,
            paid_api_env_override: None,
            default_model: None,
            model_support: ModelSupport::NotChecked,
            disabled_models: Vec::new(),
            offline_models: Vec::new(),
            paid_api_models: Vec::new(),
            quota: QuotaObservation::Unknown,
            probe_error: None,
        }
    }

    fn probe_default_client(
        &self,
        client_id: &str,
        client: ClientKind,
        _now_ms: i64,
    ) -> ClientEntitlementSnapshot {
        if let Ok(guard) = self.defaults.lock()
            && let Some(found) = guard.get(&client_id.to_ascii_lowercase())
        {
            return found.clone();
        }
        ClientEntitlementSnapshot {
            client,
            client_id: client_id.to_owned(),
            account: None,
            home: None,
            env: BTreeMap::new(),
            account_identity: None,
            refreshed_at_ms: None,
            availability: AccountAvailability::Dispatchable,
            billing: BillingMode::Subscription,
            plan: SubscriptionPlan::Unknown,
            credential_state: CredentialState::Missing,
            paid_api_env_override: None,
            default_model: None,
            model_support: ModelSupport::NotChecked,
            disabled_models: Vec::new(),
            offline_models: Vec::new(),
            paid_api_models: Vec::new(),
            quota: QuotaObservation::Unknown,
            probe_error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use fleet_core::entitlement::{
        AccountEligibility, ApiOptIn, EligibilityBlockReason, evaluate_entitlement,
    };

    use super::*;

    fn encode_base64url(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        let mut i = 0;
        while i < bytes.len() {
            let b0 = bytes[i];
            let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
            let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if i + 1 < bytes.len() {
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            }
            if i + 2 < bytes.len() {
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            }
            i += 3;
        }
        out
    }

    fn fake_jwt(payload: &serde_json::Value) -> String {
        let h = encode_base64url(br#"{"alg":"none"}"#);
        let p = encode_base64url(payload.to_string().as_bytes());
        format!("{h}.{p}.sig")
    }

    #[test]
    fn system_probe_reads_codex_free_plan_and_models_cache_from_real_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let codex_home = dir.path().join(".codex");
        fs::create_dir_all(&codex_home)?;

        let jwt = fake_jwt(&serde_json::json!({
            "exp": 1_800_000_000,
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "free",
                "chatgpt_account_id": "acct-uuid-123"
            }
        }));
        fs::write(
            codex_home.join("auth.json"),
            serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": { "id_token": jwt, "access_token": jwt, "refresh_token": "r" }
            })
            .to_string(),
        )?;
        fs::write(
            codex_home.join("models_cache.json"),
            serde_json::json!({
                "models": [
                    { "slug": "gpt-6-luna" },
                    { "slug": "gpt-5.6-luna" }
                ]
            })
            .to_string(),
        )?;
        fs::write(
            codex_home.join("config.toml"),
            "model = \"gpt-6.2-astra\"\n",
        )?;

        let probe = SystemEntitlementProbe::for_home(dir.path().to_path_buf());
        let snap = probe.probe_default_client("codex", ClientKind::Codex, 1_796_800_000_000);
        assert_eq!(snap.plan, SubscriptionPlan::Free);
        assert_eq!(snap.account_identity.as_deref(), Some("acct-uuid-123"));
        assert_eq!(snap.default_model.as_deref(), Some("gpt-6.2-astra"));
        assert_eq!(
            evaluate_entitlement(&snap, None, &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::PlanDowngradedToFree {
                    model: "gpt-6.2-astra".to_owned()
                }
            }
        );
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn system_probe_reads_claude_opencode_and_agy_real_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;

        // 1. Claude with ANTHROPIC_API_KEY env override is blocked from accidental paid API billing.
        let claude_dir = dir.path().join(".claude");
        fs::create_dir_all(&claude_dir)?;
        fs::write(
            claude_dir.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "subscriptionType": "max",
                    "expiresAt": 1_800_000_000_000_i64,
                    "refreshToken": "tok"
                }
            })
            .to_string(),
        )?;
        let mut probe = SystemEntitlementProbe::for_home(dir.path().to_path_buf());
        probe
            .env_overrides
            .insert("ANTHROPIC_API_KEY".to_owned(), "sk-ant-test".to_owned());
        let claude_snap =
            probe.probe_default_client("claude", ClientKind::Claude, 1_796_800_000_000);
        assert_eq!(
            evaluate_entitlement(&claude_snap, Some("claude-opus-5-5"), &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::PaidApiEnvOverride {
                    env_var: "ANTHROPIC_API_KEY".to_owned()
                }
            }
        );

        // 2. OpenCode offline default & paid API provider are both caught.
        let oc_dir = dir.path().join(".config/opencode");
        fs::create_dir_all(&oc_dir)?;
        fs::write(
            oc_dir.join("opencode.json"),
            serde_json::json!({
                "model": "local-offline/offline",
                "providers": {
                    "opencode": {
                        "models": { "m-old": { "disabled": true } }
                    },
                    "paid-prov": {
                        "models": { "fast": { "cost": { "input": 0.3, "output": 1.2 } } }
                    },
                    "local-offline": {
                        "name": "Local offline",
                        "models": { "offline": {} }
                    }
                }
            })
            .to_string(),
        )?;
        let oc_snap =
            probe.probe_default_client("opencode", ClientKind::Opencode, 1_796_800_000_000);
        assert_eq!(
            evaluate_entitlement(&oc_snap, None, &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::OfflineModelConfigured {
                    model: "local-offline/offline".to_owned()
                }
            }
        );
        assert_eq!(
            evaluate_entitlement(&oc_snap, Some("paid-prov/fast"), &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ApiKeyRequiresExplicitOptIn
            }
        );
        assert_eq!(
            evaluate_entitlement(&oc_snap, Some("opencode/m-old"), &ApiOptIn::Disallowed),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::ModelDisabled {
                    model: "opencode/m-old".to_owned()
                }
            }
        );

        // 3. Antigravity with exhausted cached quota (future resetsAt) is blocked.
        let agy_dir = dir.path().join(".gemini/antigravity-cli/cache");
        fs::create_dir_all(&agy_dir)?;
        fs::write(
            agy_dir.join("onboarding.json"),
            r#"{"onboardingComplete":true}"#,
        )?;
        let usage_dir = dir.path().join("usage-cache");
        fs::create_dir_all(&usage_dir)?;
        fs::write(
            usage_dir.join("agy-limits-test.json"),
            serde_json::json!({
                "fetchedAtMs": 1_796_800_000_000_i64,
                "tierLabel": "Ultra",
                "limits": [
                    { "label": "Weekly", "percent": 1.0, "resetsAt": "2026-12-16T05:19:00+00:00" }
                ]
            })
            .to_string(),
        )?;
        probe.usage_cache_dir = Some(usage_dir);
        let agy_snap =
            probe.probe_default_client("agy", ClientKind::Antigravity, 1_796_800_000_000);
        assert!(matches!(
            evaluate_entitlement(
                &agy_snap,
                Some("gemini-4-neon-medium"),
                &ApiOptIn::Disallowed
            ),
            AccountEligibility::Blocked {
                reason: EligibilityBlockReason::QuotaExhausted { .. }
            }
        ));
        Ok(())
    }
}
