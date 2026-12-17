use std::collections::BTreeMap;

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to parse TOML config: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid configuration: {0}")]
    Validation(String),
}

/// Parses human-friendly memory specs (`"8G"`, `"512M"`, `"4096"`) into megabytes.
pub fn parse_memory_mb(raw: &str) -> Result<u64, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(
            "memory value must not be empty".to_owned(),
        ));
    }
    let last = trimmed.as_bytes()[trimmed.len() - 1];
    let (digits, mult) = match last {
        b'G' | b'g' => (&trimmed[..trimmed.len() - 1], 1024_u64),
        b'M' | b'm' => (&trimmed[..trimmed.len() - 1], 1_u64),
        _ => (trimmed, 1_u64),
    };
    let n: u64 = digits
        .trim()
        .parse()
        .map_err(|_| ConfigError::Validation(format!("invalid memory value '{raw}'")))?;
    if n == 0 {
        return Err(ConfigError::Validation(
            "memory value must be > 0".to_owned(),
        ));
    }
    n.checked_mul(mult)
        .ok_or_else(|| ConfigError::Validation(format!("memory value overflow: '{raw}'")))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub checkout: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepoNestedConfig {
    #[serde(default)]
    pub default_branch: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepoRuleConfig {
    #[serde(default)]
    pub checkout: Option<String>,
    #[serde(default)]
    pub ci_workflow: Option<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub repository: Option<RepoNestedConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskPinConfig {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobClassConfig {
    #[serde(default, rename = "match", alias = "match_words")]
    pub match_words: Vec<String>,
    #[serde(default)]
    pub picks: BTreeMap<String, TaskPinConfig>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceTrustStrategy {
    /// Client has no interactive workspace-trust gate before prompt execution.
    #[default]
    None,
    /// Client receives workspace trust through its CLI launch flags (e.g. `agy --settings`, `cursor --trust`).
    LaunchFlag,
    /// Claude Code: record `projects[<path>].hasTrustDialogAccepted = true` in `$CLAUDE_CONFIG_DIR/.claude.json` or `$HOME/.claude.json`.
    ClaudeJson,
    /// Codex: record `[projects."<path>"] trust_level = "trusted"` in `$CODEX_HOME/config.toml` or `$HOME/.codex/config.toml`.
    CodexToml,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum EffortFlagMode {
    /// Always pass the client's effort flag when an effort is selected.
    #[default]
    SeparateFlag,
    /// Omit the separate effort flag when the model slug already carries an effort suffix
    /// (`-low`, `-medium`, `-high`, `-xhigh`, `-max`), and reject conflicting model/effort pairs.
    OmitWhenModelHasEffortSuffix,
    /// Client does not accept an effort flag.
    Unsupported,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClientProfileConfig {
    pub executable: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub launch_flags: Vec<String>,
    #[serde(default)]
    pub prompt_flag: Option<String>,
    #[serde(default)]
    pub model_flag: Option<String>,
    #[serde(default)]
    pub effort_flag: Option<String>,
    #[serde(default)]
    pub effort_template: Option<String>,
    #[serde(default)]
    pub effort_mode: Option<EffortFlagMode>,
    #[serde(default)]
    pub resume_subcommand: bool,
    #[serde(default)]
    pub resume_flag: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub trust_strategy: Option<WorkspaceTrustStrategy>,
}

/// Default client, model, and effort for new Herdr space leads (`fleet spawn --lead`,
/// `fleet lead transfer`, and Herdr space creation via `fleet clients --json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeadConfig {
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FleetConfig {
    #[serde(default)]
    pub owner: OwnerConfig,
    #[serde(default)]
    pub orchestrator: OrchestratorConfig,
    #[serde(default)]
    pub lead: LeadConfig,
    #[serde(default)]
    pub session_host: SessionHostConfig,
    #[serde(default)]
    pub github: GithubConfig,
    #[serde(default)]
    pub spaces: BTreeMap<String, String>,
    #[serde(default)]
    pub repos: BTreeMap<String, RepoRuleConfig>,
    #[serde(default)]
    pub clients: BTreeMap<String, ClientProfileConfig>,
    #[serde(default)]
    pub workers: WorkersConfig,
    #[serde(default)]
    pub backends: BTreeMap<String, BackendConfig>,
    #[serde(default)]
    pub throughput: ThroughputConfig,
    #[serde(default)]
    pub resident_llm: ResidentLlmConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobProfileConfig {
    pub cpus: u32,
    pub memory: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobCheckConfig {
    pub run: String,
    #[serde(default = "default_profile_name")]
    pub profile: String,
}

fn default_profile_name() -> String {
    "small".to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobAppSection {
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobBaseSection {
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub setup: Option<String>,
    #[serde(default)]
    pub key: Vec<String>,
    #[serde(default)]
    pub disk: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobSourceSection {
    #[serde(default)]
    pub history: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobOutputsSection {
    #[serde(default)]
    pub paths: Vec<String>,
}

impl JobOutputsSection {
    /// Reads only the `[outputs]` table of a `job.toml`. Other tables are ignored, so a
    /// repo-specific `job.toml` that the strict [`JobAppConfig`] rejects still yields its outputs.
    pub fn from_job_toml(input: &str) -> Result<Self, ConfigError> {
        #[derive(Deserialize)]
        struct OutputsOnly {
            #[serde(default)]
            outputs: JobOutputsSection,
        }
        let parsed: OutputsOnly = toml::from_str(input)?;
        Ok(parsed.outputs)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobAppConfig {
    pub schema: u32,
    pub app: JobAppSection,
    #[serde(default)]
    pub base: JobBaseSection,
    #[serde(default)]
    pub source: JobSourceSection,
    #[serde(default)]
    pub profiles: BTreeMap<String, JobProfileConfig>,
    #[serde(default)]
    pub checks: BTreeMap<String, JobCheckConfig>,
    #[serde(default)]
    pub outputs: JobOutputsSection,
}

impl JobAppConfig {
    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(input)?;
        if cfg.schema != 1 {
            return Err(ConfigError::Validation(format!(
                "unsupported job.toml schema {}; expected 1",
                cfg.schema
            )));
        }
        if cfg.app.name.trim().is_empty() {
            return Err(ConfigError::Validation(
                "app.name must not be empty".to_owned(),
            ));
        }
        for (name, prof) in &cfg.profiles {
            if prof.cpus == 0 {
                return Err(ConfigError::Validation(format!(
                    "profiles.{name}.cpus must be > 0"
                )));
            }
            let _ = parse_memory_mb(&prof.memory)?;
        }
        for (check_name, check) in &cfg.checks {
            if check.run.trim().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "checks.{check_name}.run must not be empty"
                )));
            }
            if !cfg.profiles.contains_key(&check.profile) {
                return Err(ConfigError::Validation(format!(
                    "checks.{check_name} references unknown profile '{}'",
                    check.profile
                )));
            }
        }
        Ok(cfg)
    }
}

impl FleetConfig {
    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(input)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.owner.name.trim().is_empty() {
            return Err(ConfigError::Validation(
                "owner.name must not be empty".to_owned(),
            ));
        }
        if matches!(self.session_host.adapter, SessionHostAdapter::Json)
            && self.session_host.command.trim().is_empty()
        {
            return Err(ConfigError::Validation(
                "session_host.command is required when session_host.adapter = \"json\"".to_owned(),
            ));
        }
        for (name, client) in &self.clients {
            if name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "clients keys must not be empty".to_owned(),
                ));
            }
            if client.executable.trim().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "clients.{name}.executable must not be empty"
                )));
            }
        }
        for (name, account) in &self.workers.accounts {
            if name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "workers.accounts keys must not be empty".to_owned(),
                ));
            }
            if account.home.trim().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "workers.accounts.{name}.home must not be empty"
                )));
            }
        }
        for (name, backend) in &self.backends {
            if backend.cpus == 0 {
                return Err(ConfigError::Validation(format!(
                    "backends.{name}.cpus must be > 0"
                )));
            }
            if backend.memory_mb < 256 {
                return Err(ConfigError::Validation(format!(
                    "backends.{name}.memory_mb must be >= 256"
                )));
            }
            if let Some(warn) = backend.temp_warn_c
                && (!warn.is_finite() || !(30.0..=140.0).contains(&warn))
            {
                return Err(ConfigError::Validation(format!(
                    "backends.{name}.temp_warn_c must be in 30..=140"
                )));
            }
            if let Some(crit) = backend.temp_crit_c
                && (!crit.is_finite() || !(30.0..=140.0).contains(&crit))
            {
                return Err(ConfigError::Validation(format!(
                    "backends.{name}.temp_crit_c must be in 30..=140"
                )));
            }
            if let (Some(warn), Some(crit)) = (backend.temp_warn_c, backend.temp_crit_c)
                && warn >= crit
            {
                return Err(ConfigError::Validation(format!(
                    "backends.{name}.temp_warn_c ({warn}) must be < temp_crit_c ({crit})"
                )));
            }
        }
        if !(0.0..=100.0).contains(&self.throughput.cpu_pressure_limit)
            || !self.throughput.cpu_pressure_limit.is_finite()
        {
            return Err(ConfigError::Validation(
                "throughput.cpu_pressure_limit must be in 0..=100".to_owned(),
            ));
        }
        if !(0.0..=100.0).contains(&self.throughput.memory_pressure_limit)
            || !self.throughput.memory_pressure_limit.is_finite()
        {
            return Err(ConfigError::Validation(
                "throughput.memory_pressure_limit must be in 0..=100".to_owned(),
            ));
        }
        if !(0.0..=100.0).contains(&self.throughput.io_pressure_limit)
            || !self.throughput.io_pressure_limit.is_finite()
        {
            return Err(ConfigError::Validation(
                "throughput.io_pressure_limit must be in 0..=100".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn json_schema() -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(&schema_for!(Self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_enabled_follows_subscription_accounts_only() -> Result<(), Box<dyn std::error::Error>>
    {
        let raw = r#"
[workers.accounts.codex1]
enabled = false
client = "codex"
billing = "subscription"
home = "~/.codex"

[workers.accounts.codex2]
enabled = false
client = "codex"
home = "~/.codex-second"

[workers.accounts.codex-api]
client = "codex"
billing = "api-key"
home = "~/.codex-api"

[workers.accounts.claude1]
client = "claude"
home = "~/.claude"
"#;
        let cfg = FleetConfig::from_toml(raw)?;
        // Only disabled subscription accounts plus an enabled api-key account: off.
        assert!(!cfg.workers.client_enabled("codex"));
        // One enabled subscription account (billing unset means subscription): on.
        assert!(cfg.workers.client_enabled("claude"));
        // No accounts at all: on.
        assert!(cfg.workers.client_enabled("agy"));
        assert!(cfg.workers.client_enabled("opencode"));

        let mut on = cfg.clone();
        if let Some(acct) = on.workers.accounts.get_mut("codex2") {
            acct.enabled = true;
        }
        assert!(on.workers.client_enabled("codex"));
        Ok(())
    }

    #[test]
    fn examples_fleet_toml_parses_and_schema_matches() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .ok_or("missing workspace root")?;
        let example_raw = std::fs::read_to_string(root.join("examples/fleet.toml"))?;
        let parsed = FleetConfig::from_toml(&example_raw)?;
        assert_eq!(parsed.session_host.adapter, SessionHostAdapter::Tmux);
        assert!(!parsed.backends.is_empty());

        let schema_raw = std::fs::read_to_string(root.join("site.schema.json"))?;
        let expected_schema = FleetConfig::json_schema()?;
        assert_eq!(
            schema_raw.trim(),
            expected_schema.trim(),
            "site.schema.json drifted from FleetConfig; regenerate with `fleet schema > site.schema.json`"
        );
        Ok(())
    }

    #[test]
    fn backend_thermal_threshold_overrides_parse_and_validate()
    -> Result<(), Box<dyn std::error::Error>> {
        let ok_toml = "
[backends.lab]
cpus = 8
memory_mb = 24576
temp_warn_c = 110.0
temp_crit_c = 114.0
";
        let cfg = FleetConfig::from_toml(ok_toml)?;
        let lab = cfg.backends.get("lab").ok_or("missing lab backend")?;
        assert_eq!(lab.temp_warn_c, Some(110.0));
        assert_eq!(lab.temp_crit_c, Some(114.0));

        let bad_order = "
[backends.lab]
cpus = 8
memory_mb = 24576
temp_warn_c = 114.0
temp_crit_c = 110.0
";
        assert!(FleetConfig::from_toml(bad_order).is_err());
        Ok(())
    }

    #[test]
    fn backend_role_defaults_local_to_overflow_with_remote_peers_and_honors_override()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw = r#"
[backends.lab]
cpus = 4
memory_mb = 16384

[backends.mini1]
cpus = 16
memory_mb = 57344
ssh = "mini1"

[backends.local-primary]
role = "primary"
cpus = 4
memory_mb = 8192

[backends.remote-overflow]
role = "overflow"
cpus = 8
memory_mb = 16384
ssh = "backup"
"#;
        let cfg = FleetConfig::from_toml(raw)?;
        let lab = cfg.backends.get("lab").ok_or("missing lab")?;
        let mini1 = cfg.backends.get("mini1").ok_or("missing mini1")?;
        let local_primary = cfg
            .backends
            .get("local-primary")
            .ok_or("missing local-primary")?;
        let remote_overflow = cfg
            .backends
            .get("remote-overflow")
            .ok_or("missing remote-overflow")?;

        assert_eq!(lab.effective_role(true), BackendRole::Overflow);
        assert_eq!(lab.effective_role(false), BackendRole::Primary);
        assert_eq!(mini1.effective_role(true), BackendRole::Primary);
        assert_eq!(local_primary.effective_role(true), BackendRole::Primary);
        assert_eq!(remote_overflow.effective_role(true), BackendRole::Overflow);
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OwnerConfig {
    #[serde(default = "default_owner_name")]
    pub name: String,
    #[serde(default)]
    pub workspaces: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
}

fn default_owner_name() -> String {
    "owner".to_owned()
}

impl Default for OwnerConfig {
    fn default() -> Self {
        Self {
            name: default_owner_name(),
            workspaces: Vec::new(),
            paths: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OrchestratorConfig {
    #[serde(default = "default_orchestrator_name")]
    pub name: String,
}

fn default_orchestrator_name() -> String {
    "orchestrator".to_owned()
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            name: default_orchestrator_name(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SessionHostAdapter {
    #[default]
    Tmux,
    Headless,
    #[serde(alias = "herdr-core")]
    Herdr,
    Json,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionHostConfig {
    #[serde(default)]
    pub adapter: SessionHostAdapter,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub pane_env: String,
    #[serde(default)]
    pub socket_env: String,
    #[serde(default)]
    pub worktrees: String,
    #[serde(default)]
    pub extra_path: Vec<String>,
    #[serde(default)]
    pub bot_state_path: Option<String>,
}

impl Default for SessionHostConfig {
    fn default() -> Self {
        Self {
            adapter: SessionHostAdapter::Tmux,
            command: String::new(),
            pane_env: String::new(),
            socket_env: String::new(),
            worktrees: String::new(),
            extra_path: Vec::new(),
            bot_state_path: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ClientKind {
    #[default]
    Codex,
    Claude,
    #[serde(alias = "agy", alias = "ag")]
    Antigravity,
    Cursor,
    Opencode,
    Pi,
    Custom,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BillingMode {
    Subscription,
    ApiKey,
    FreeTier,
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub home: String,
    #[serde(default)]
    pub client: ClientKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub dispatch: bool,
    /// Optional explicit billing mode. When omitted, the entitlement adapter infers it
    /// from the account's credentials. `api-key` accounts are explicit-toggle only and never
    /// participate in automatic fallback.
    #[serde(default)]
    pub billing: Option<BillingMode>,
    /// Optional environment variable used to point the client CLI at `home`
    /// (for example `CODEX_HOME` or `CLAUDE_CONFIG_DIR`).
    #[serde(default)]
    pub env_var: Option<String>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkersConfig {
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountConfig>,
    #[serde(default)]
    pub default_account: Option<String>,
    #[serde(default)]
    pub child_defaults_path: Option<String>,
    /// Ordered subscription-backed client IDs to try automatically if the requested client
    /// loses model access, credentials, or subscription quota (e.g. `["claude", "agy", "codex"]`).
    /// Paid API-key accounts are never selected automatically.
    #[serde(default)]
    pub fallback_clients: Vec<String>,
    #[serde(default)]
    pub tasks: BTreeMap<String, BTreeMap<String, TaskPinConfig>>,
    #[serde(default)]
    pub classes: BTreeMap<String, JobClassConfig>,
}

impl ClientKind {
    /// Registry client id for this account kind.
    #[must_use]
    pub const fn client_id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "agy",
            Self::Opencode => "opencode",
            Self::Cursor => "cursor",
            Self::Pi => "pi",
            Self::Custom => "custom",
        }
    }
}

impl AccountConfig {
    /// Configured billing mode; unset means subscription.
    #[must_use]
    pub fn billing_or_default(&self) -> BillingMode {
        self.billing.unwrap_or(BillingMode::Subscription)
    }
}

impl WorkersConfig {
    /// Whether a client is enabled, from `[workers.accounts]` only.
    ///
    /// A client with no accounts is enabled. A client with accounts is enabled only when
    /// at least one of its accounts is enabled and uses subscription billing. API-key
    /// accounts are explicit-only and never enable a client.
    #[must_use]
    pub fn client_enabled(&self, client_id: &str) -> bool {
        let mut accounts = self
            .accounts
            .values()
            .filter(|a| a.client.client_id() == client_id)
            .peekable();
        if accounts.peek().is_none() {
            return true;
        }
        accounts.any(|a| a.enabled && a.billing_or_default() == BillingMode::Subscription)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxProviderKind {
    #[default]
    Microsandbox,
    Docker,
    Local,
    Fake,
}

/// Scheduling tier for a compute backend.
///
/// Unpinned placements always prefer `Primary` backends and only admit `Overflow`
/// backends when no `Primary` backend can accept the workload.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum BackendRole {
    #[default]
    Primary,
    Overflow,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    #[serde(default)]
    pub provider: SandboxProviderKind,
    #[serde(default)]
    pub role: Option<BackendRole>,
    pub cpus: u32,
    pub memory_mb: u64,
    #[serde(default)]
    pub max_jobs: Option<u32>,
    #[serde(default)]
    pub host_reserve_mb: u64,
    #[serde(default)]
    pub ssh: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub temp_warn_c: Option<f64>,
    #[serde(default)]
    pub temp_crit_c: Option<f64>,
}

impl BackendConfig {
    /// Resolves the effective scheduling role for this backend.
    ///
    /// Explicit `role` in `fleet.toml` always wins. When omitted, a local backend
    /// (`ssh = None`) defaults to `Overflow` whenever at least one enabled remote peer
    /// exists, and `Primary` on single-host setups.
    pub const fn effective_role(&self, has_remote_peers: bool) -> BackendRole {
        match self.role {
            Some(role) => role,
            None if self.ssh.is_none() && has_remote_peers => BackendRole::Overflow,
            None => BackendRole::Primary,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResidentLlmConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub state_path: Option<String>,
    #[serde(default)]
    pub profiles_dir: Option<String>,
}

impl Default for ResidentLlmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            state_path: None,
            profiles_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ThroughputConfig {
    #[serde(default = "default_cpu_pressure_limit")]
    pub cpu_pressure_limit: f64,
    #[serde(default = "default_memory_pressure_limit")]
    pub memory_pressure_limit: f64,
    #[serde(default = "default_io_pressure_limit")]
    pub io_pressure_limit: f64,
    #[serde(default = "default_disk_reserve_mb")]
    pub disk_reserve_mb: u64,
    #[serde(default = "default_stall_timeout_secs")]
    pub stall_timeout_secs: u64,
    #[serde(default = "default_loop_repeat_threshold")]
    pub loop_repeat_threshold: u32,
    #[serde(default = "default_timebox_warn_pct")]
    pub timebox_warn_pct: u8,
    /// When true, reject admissions and apply scoring/health penalties near CPU thermal limits.
    /// Defaults to false so workstation hosts are not artificially throttled.
    #[serde(default)]
    pub thermal_guard: bool,
    /// Path prefixes (supports `~/`) treated as local-only workdirs in addition to `/.worktrees/`.
    #[serde(default)]
    pub local_only_paths: Vec<String>,
    /// Ordered remote repo root directories (supports `~/`) checked by `fleet env check/sync`.
    #[serde(default)]
    pub remote_repo_roots: Vec<String>,
}

const fn default_cpu_pressure_limit() -> f64 {
    25.0
}
const fn default_memory_pressure_limit() -> f64 {
    5.0
}
const fn default_io_pressure_limit() -> f64 {
    25.0
}
const fn default_disk_reserve_mb() -> u64 {
    10 * 1024
}
const fn default_stall_timeout_secs() -> u64 {
    900
}
const fn default_loop_repeat_threshold() -> u32 {
    3
}
const fn default_timebox_warn_pct() -> u8 {
    75
}

impl Default for ThroughputConfig {
    fn default() -> Self {
        Self {
            cpu_pressure_limit: default_cpu_pressure_limit(),
            memory_pressure_limit: default_memory_pressure_limit(),
            io_pressure_limit: default_io_pressure_limit(),
            disk_reserve_mb: default_disk_reserve_mb(),
            stall_timeout_secs: default_stall_timeout_secs(),
            loop_repeat_threshold: default_loop_repeat_threshold(),
            timebox_warn_pct: default_timebox_warn_pct(),
            thermal_guard: false,
            local_only_paths: Vec::new(),
            remote_repo_roots: Vec::new(),
        }
    }
}
