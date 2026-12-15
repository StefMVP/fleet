use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleet_core::config::{ClientKind, ClientProfileConfig, EffortFlagMode, WorkspaceTrustStrategy};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentClientError {
    #[error("initial prompt must not be empty")]
    EmptyPrompt,
    #[error("invalid session id '{session}' for client {client:?}")]
    InvalidSessionId { client: ClientKind, session: String },
    #[error("effort '{effort}' is not supported by {client:?}")]
    InvalidEffort { client: ClientKind, effort: String },
    #[error("effort '{effort}' conflicts with effort-encoded model '{model}' for {client:?}")]
    ConflictingEffort {
        client: ClientKind,
        model: String,
        effort: String,
    },
    #[error("high effort or fast mode requires a non-empty task-specific reason")]
    MissingReason,
    #[error("client executable must not be empty")]
    EmptyExecutable,
    #[error("launch argv still contains unexpanded '{{cwd}}' placeholder")]
    UnexpandedCwdPlaceholder,
}

/// Explicit readiness state of a client launch argv so templates containing `{cwd}`
/// cannot be confused with executable argv.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "argv", rename_all = "kebab-case")]
pub enum LaunchArgv {
    Ready(Vec<String>),
    Template(Vec<String>),
}

impl LaunchArgv {
    pub fn classify(argv: Vec<String>) -> Self {
        if argv.iter().any(|arg| arg.contains("{cwd}")) {
            Self::Template(argv)
        } else {
            Self::Ready(argv)
        }
    }

    pub const fn state_str(&self) -> &'static str {
        match self {
            Self::Ready(_) => "ready",
            Self::Template(_) => "template",
        }
    }

    pub fn as_slice(&self) -> &[String] {
        match self {
            Self::Ready(argv) | Self::Template(argv) => argv,
        }
    }

    pub fn into_vec(self) -> Vec<String> {
        match self {
            Self::Ready(argv) | Self::Template(argv) => argv,
        }
    }

    /// Expand any `{cwd}` template placeholders safely (JSON-escaped inside JSON arguments)
    /// and fail loudly if a template is materialized without a working directory.
    pub fn materialize(&self, cwd: Option<&Path>) -> Result<Vec<String>, AgentClientError> {
        match self {
            Self::Ready(argv) => Ok(argv.clone()),
            Self::Template(argv) => {
                let dir = cwd
                    .map(|p| p.to_string_lossy())
                    .filter(|s| !s.is_empty())
                    .ok_or(AgentClientError::UnexpandedCwdPlaceholder)?;
                let expanded: Vec<String> = argv
                    .iter()
                    .map(|arg| expand_cwd_in_arg(arg, dir.as_ref()))
                    .collect();
                if expanded.iter().any(|arg| arg.contains("{cwd}")) {
                    return Err(AgentClientError::UnexpandedCwdPlaceholder);
                }
                Ok(expanded)
            }
        }
    }
}

fn substitute_json_value_cwd(value: &mut serde_json::Value, cwd: &str) {
    match value {
        serde_json::Value::String(s) => {
            if s.contains("{cwd}") {
                *s = s.replace("{cwd}", cwd);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                substitute_json_value_cwd(item, cwd);
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values_mut() {
                substitute_json_value_cwd(val, cwd);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

fn expand_cwd_in_arg(arg: &str, cwd: &str) -> String {
    if !arg.contains("{cwd}") {
        return arg.to_owned();
    }
    if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(arg) {
        substitute_json_value_cwd(&mut parsed, cwd);
        if let Ok(serialized) = serde_json::to_string(&parsed) {
            return serialized;
        }
    }
    arg.replace("{cwd}", cwd)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientSpec {
    pub kind: ClientKind,
    pub executable: String,
    pub launch_flags: Vec<String>,
    pub prompt_flag: Option<String>,
    pub resume_subcommand: bool,
    pub resume_flag: String,
    pub supports_effort: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRequest {
    pub client: ClientKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub reason: String,
    pub prompt: String,
}

/// Data-driven client profile that supports any coding agent CLI without hardcoding.
/// Built-in profiles cover common CLIs (`agy`, `claude`, `codex`, `opencode`, `cursor`, `pi`,
/// `copilot`, `grok`), `[clients.<name>]` in `fleet.toml` can add or override any profile,
/// and unknown CLI names fall back to a generic interactive profile (`<bin> [--model M] [prompt]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientProfile {
    pub id: String,
    pub kind: ClientKind,
    pub executable: String,
    pub aliases: Vec<String>,
    pub launch_flags: Vec<String>,
    pub prompt_flag: Option<String>,
    pub model_flag: Option<String>,
    pub effort_flag: Option<String>,
    pub effort_template: Option<String>,
    pub effort_mode: EffortFlagMode,
    pub resume_subcommand: bool,
    pub resume_flag: String,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub trust_strategy: WorkspaceTrustStrategy,
}

impl ClientProfile {
    pub fn supports_effort(&self) -> bool {
        self.effort_flag.is_some() && self.effort_mode != EffortFlagMode::Unsupported
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileLaunchRequest {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub reason: String,
    pub prompt: Option<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ClientRegistry {
    profiles: BTreeMap<String, ClientProfile>,
}

impl Default for ClientRegistry {
    fn default() -> Self {
        Self::with_overrides(&BTreeMap::new())
    }
}

impl ClientRegistry {
    pub fn with_overrides(overrides: &BTreeMap<String, ClientProfileConfig>) -> Self {
        let mut profiles = BTreeMap::new();
        for profile in builtin_profiles() {
            profiles.insert(profile.id.clone(), profile);
        }
        for (raw_id, cfg) in overrides {
            let id = normalize_key(raw_id);
            if id.is_empty() {
                continue;
            }
            let base = profiles.get(&id).cloned();
            let merged = ClientProfile {
                id: id.clone(),
                kind: base.as_ref().map_or(ClientKind::Custom, |b| b.kind),
                executable: cfg.executable.clone(),
                aliases: if cfg.aliases.is_empty() {
                    base.as_ref().map_or_else(Vec::new, |b| b.aliases.clone())
                } else {
                    cfg.aliases.clone()
                },
                launch_flags: if cfg.launch_flags.is_empty() {
                    base.as_ref()
                        .map_or_else(Vec::new, |b| b.launch_flags.clone())
                } else {
                    cfg.launch_flags.clone()
                },
                prompt_flag: cfg
                    .prompt_flag
                    .clone()
                    .or_else(|| base.as_ref().and_then(|b| b.prompt_flag.clone())),
                model_flag: cfg.model_flag.clone().or_else(|| {
                    base.as_ref()
                        .map_or_else(|| Some("--model".to_owned()), |b| b.model_flag.clone())
                }),
                effort_flag: cfg
                    .effort_flag
                    .clone()
                    .or_else(|| base.as_ref().and_then(|b| b.effort_flag.clone())),
                effort_template: cfg
                    .effort_template
                    .clone()
                    .or_else(|| base.as_ref().and_then(|b| b.effort_template.clone())),
                effort_mode: cfg
                    .effort_mode
                    .or_else(|| base.as_ref().map(|b| b.effort_mode))
                    .unwrap_or_else(|| {
                        if cfg
                            .effort_flag
                            .as_ref()
                            .or_else(|| base.as_ref().and_then(|b| b.effort_flag.as_ref()))
                            .is_some()
                        {
                            EffortFlagMode::SeparateFlag
                        } else {
                            EffortFlagMode::Unsupported
                        }
                    }),
                resume_subcommand: cfg.resume_subcommand
                    || base.as_ref().is_some_and(|b| b.resume_subcommand),
                resume_flag: cfg.resume_flag.clone().unwrap_or_else(|| {
                    base.as_ref()
                        .map_or_else(|| "--resume".to_owned(), |b| b.resume_flag.clone())
                }),
                default_model: cfg
                    .default_model
                    .clone()
                    .or_else(|| base.as_ref().and_then(|b| b.default_model.clone())),
                default_effort: cfg
                    .default_effort
                    .clone()
                    .or_else(|| base.as_ref().and_then(|b| b.default_effort.clone())),
                trust_strategy: cfg
                    .trust_strategy
                    .or_else(|| base.as_ref().map(|b| b.trust_strategy))
                    .unwrap_or_default(),
            };
            profiles.insert(id, merged);
        }
        Self { profiles }
    }

    /// Resolve a client ID, executable path, or alias.
    /// Unknown names return a generic interactive profile so any CLI works without hardcoding.
    pub fn resolve(&self, name: &str) -> Result<ClientProfile, AgentClientError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(AgentClientError::EmptyExecutable);
        }
        let base_name = Path::new(trimmed)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(trimmed);
        let key = normalize_key(base_name);
        if let Some(found) = self.profiles.get(&key) {
            return Ok(found.clone());
        }
        for profile in self.profiles.values() {
            if normalize_key(&profile.executable) == key
                || profile.aliases.iter().any(|a| normalize_key(a) == key)
            {
                return Ok(profile.clone());
            }
        }
        Ok(ClientProfile {
            id: key,
            kind: ClientKind::Custom,
            executable: trimmed.to_owned(),
            aliases: Vec::new(),
            launch_flags: Vec::new(),
            prompt_flag: None,
            model_flag: Some("--model".to_owned()),
            effort_flag: None,
            effort_template: None,
            effort_mode: EffortFlagMode::Unsupported,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            default_model: None,
            default_effort: None,
            trust_strategy: WorkspaceTrustStrategy::None,
        })
    }

    /// Resolve only if the name matches a registered (built-in or configured) client.
    pub fn lookup(&self, name: &str) -> Option<ClientProfile> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let base_name = Path::new(trimmed)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(trimmed);
        let key = normalize_key(base_name);
        if let Some(found) = self.profiles.get(&key) {
            return Some(found.clone());
        }
        self.profiles
            .values()
            .find(|p| {
                normalize_key(&p.executable) == key
                    || p.aliases.iter().any(|a| normalize_key(a) == key)
            })
            .cloned()
    }

    pub fn list(&self) -> Vec<&ClientProfile> {
        self.profiles.values().collect()
    }
}

fn normalize_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

#[allow(clippy::too_many_lines)]
pub fn builtin_profiles() -> Vec<ClientProfile> {
    vec![
        ClientProfile {
            id: "agy".to_owned(),
            kind: ClientKind::Antigravity,
            executable: "agy".to_owned(),
            aliases: vec![
                "ag".to_owned(),
                "antigravity".to_owned(),
                "antigravity-cli".to_owned(),
            ],
            launch_flags: Vec::new(),
            prompt_flag: Some("--prompt-interactive".to_owned()),
            model_flag: Some("--model".to_owned()),
            effort_flag: Some("--effort".to_owned()),
            effort_template: None,
            effort_mode: EffortFlagMode::OmitWhenModelHasEffortSuffix,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            default_model: None,
            default_effort: None,
            trust_strategy: WorkspaceTrustStrategy::LaunchFlag,
        },
        ClientProfile {
            id: "claude".to_owned(),
            kind: ClientKind::Claude,
            executable: "claude".to_owned(),
            aliases: vec!["claude-code".to_owned(), "claude.js".to_owned()],
            launch_flags: Vec::new(),
            prompt_flag: None,
            model_flag: Some("--model".to_owned()),
            effort_flag: Some("--effort".to_owned()),
            effort_template: None,
            effort_mode: EffortFlagMode::SeparateFlag,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            default_model: None,
            default_effort: None,
            trust_strategy: WorkspaceTrustStrategy::ClaudeJson,
        },
        ClientProfile {
            id: "codex".to_owned(),
            kind: ClientKind::Codex,
            executable: "codex".to_owned(),
            aliases: vec![
                "codex1".to_owned(),
                "codex2".to_owned(),
                "codex-api".to_owned(),
                "codex.js".to_owned(),
            ],
            launch_flags: vec!["--no-daemon".to_owned()],
            prompt_flag: None,
            model_flag: Some("--model".to_owned()),
            effort_flag: Some("-c".to_owned()),
            effort_template: Some("model_reasoning_effort=\"{effort}\"".to_owned()),
            effort_mode: EffortFlagMode::SeparateFlag,
            resume_subcommand: true,
            resume_flag: "resume".to_owned(),
            default_model: None,
            default_effort: None,
            trust_strategy: WorkspaceTrustStrategy::CodexToml,
        },
        ClientProfile {
            id: "cursor".to_owned(),
            kind: ClientKind::Cursor,
            executable: "cursor-agent".to_owned(),
            aliases: vec!["cursor-agent".to_owned(), "agent".to_owned()],
            launch_flags: vec!["--trust".to_owned()],
            prompt_flag: None,
            model_flag: Some("--model".to_owned()),
            effort_flag: None,
            effort_template: None,
            effort_mode: EffortFlagMode::Unsupported,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            default_model: None,
            default_effort: None,
            trust_strategy: WorkspaceTrustStrategy::LaunchFlag,
        },
        ClientProfile {
            id: "opencode".to_owned(),
            kind: ClientKind::Opencode,
            executable: "opencode".to_owned(),
            aliases: vec!["opencode.exe".to_owned()],
            launch_flags: Vec::new(),
            prompt_flag: Some("--prompt".to_owned()),
            // OpenCode v2 interactive accepts no --model; the model comes from opencode.json.
            model_flag: None,
            effort_flag: None,
            effort_template: None,
            effort_mode: EffortFlagMode::Unsupported,
            resume_subcommand: false,
            resume_flag: "--session".to_owned(),
            default_model: None,
            default_effort: None,
            trust_strategy: WorkspaceTrustStrategy::None,
        },
        ClientProfile {
            id: "pi".to_owned(),
            kind: ClientKind::Pi,
            executable: "pi".to_owned(),
            aliases: Vec::new(),
            launch_flags: Vec::new(),
            prompt_flag: None,
            model_flag: Some("--model".to_owned()),
            effort_flag: Some("--thinking".to_owned()),
            effort_template: None,
            effort_mode: EffortFlagMode::SeparateFlag,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            default_model: None,
            default_effort: None,
            trust_strategy: WorkspaceTrustStrategy::None,
        },
    ]
}

fn model_effort_suffix(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    for suffix in ["xhigh", "medium", "high", "low", "max"] {
        if lower.ends_with(&format!("-{suffix}")) {
            return Some(suffix);
        }
    }
    None
}

pub fn build_profile_launch_argv_typed(
    profile: &ClientProfile,
    req: &ProfileLaunchRequest,
) -> Result<LaunchArgv, AgentClientError> {
    if profile.executable.trim().is_empty() {
        return Err(AgentClientError::EmptyExecutable);
    }
    let effective_model = req.model.as_deref().or(profile.default_model.as_deref());
    let mut expensive = req.fast;
    let effective_effort = req.effort.as_deref().or(profile.default_effort.as_deref());
    let mut emit_effort = effective_effort;
    if let Some(effort) = effective_effort {
        if !profile.supports_effort() {
            return Err(AgentClientError::InvalidEffort {
                client: profile.kind,
                effort: effort.to_owned(),
            });
        }
        if !matches!(effort, "low" | "medium" | "high" | "xhigh" | "max") {
            return Err(AgentClientError::InvalidEffort {
                client: profile.kind,
                effort: effort.to_owned(),
            });
        }
        match profile.effort_mode {
            EffortFlagMode::SeparateFlag => {}
            EffortFlagMode::OmitWhenModelHasEffortSuffix => {
                if let Some(model) = effective_model
                    && let Some(encoded) = model_effort_suffix(model)
                {
                    if !encoded.eq_ignore_ascii_case(effort) {
                        return Err(AgentClientError::ConflictingEffort {
                            client: profile.kind,
                            model: model.to_owned(),
                            effort: effort.to_owned(),
                        });
                    }
                    emit_effort = None;
                }
            }
            EffortFlagMode::Unsupported => {
                return Err(AgentClientError::InvalidEffort {
                    client: profile.kind,
                    effort: effort.to_owned(),
                });
            }
        }
        if matches!(effort, "high" | "xhigh" | "max") && req.effort.is_some() {
            expensive = true;
        }
    }
    if expensive && req.reason.trim().is_empty() {
        return Err(AgentClientError::MissingReason);
    }

    let mut argv = vec![profile.executable.clone()];
    let cwd_str = req.cwd.as_deref().map(|p| p.to_string_lossy());
    argv.extend(profile.launch_flags.iter().map(|flag| {
        if let Some(ref cwd) = cwd_str {
            expand_cwd_in_arg(flag, cwd.as_ref())
        } else {
            flag.clone()
        }
    }));
    if let Some(model) = effective_model
        && !model.trim().is_empty()
        && !(profile.kind == ClientKind::Cursor && model == "auto")
        && let Some(flag) = &profile.model_flag
    {
        argv.push(flag.clone());
        argv.push(model.to_owned());
    }
    if let Some(effort) = emit_effort
        && let Some(flag) = &profile.effort_flag
    {
        argv.push(flag.clone());
        let value = profile
            .effort_template
            .as_deref()
            .map_or_else(|| effort.to_owned(), |tpl| tpl.replace("{effort}", effort));
        argv.push(value);
    }
    if let Some(prompt) = &req.prompt {
        let trimmed = prompt.trim();
        if !trimmed.is_empty() {
            if let Some(flag) = &profile.prompt_flag {
                argv.push(flag.clone());
            }
            argv.push(prompt.clone());
        }
    }
    Ok(LaunchArgv::classify(argv))
}

pub fn build_profile_launch_argv(
    profile: &ClientProfile,
    req: &ProfileLaunchRequest,
) -> Result<Vec<String>, AgentClientError> {
    let typed = build_profile_launch_argv_typed(profile, req)?;
    if req.cwd.is_some() {
        typed.materialize(req.cwd.as_deref())
    } else {
        Ok(typed.into_vec())
    }
}

pub fn builtin_spec(kind: ClientKind) -> ClientSpec {
    match kind {
        ClientKind::Codex => ClientSpec {
            kind,
            executable: "codex".to_owned(),
            launch_flags: vec!["--no-daemon".to_owned()],
            prompt_flag: None,
            resume_subcommand: true,
            resume_flag: "resume".to_owned(),
            supports_effort: true,
        },
        ClientKind::Claude => ClientSpec {
            kind,
            executable: "claude".to_owned(),
            launch_flags: Vec::new(),
            prompt_flag: None,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            supports_effort: true,
        },
        ClientKind::Antigravity => ClientSpec {
            kind,
            executable: "agy".to_owned(),
            launch_flags: Vec::new(),
            prompt_flag: Some("--prompt-interactive".to_owned()),
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            supports_effort: true,
        },
        ClientKind::Cursor => ClientSpec {
            kind,
            executable: "cursor-agent".to_owned(),
            launch_flags: vec!["--trust".to_owned()],
            prompt_flag: None,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            supports_effort: false,
        },
        ClientKind::Opencode => ClientSpec {
            kind,
            executable: "opencode".to_owned(),
            launch_flags: Vec::new(),
            prompt_flag: Some("--prompt".to_owned()),
            resume_subcommand: false,
            resume_flag: "--session".to_owned(),
            supports_effort: false,
        },
        ClientKind::Pi => ClientSpec {
            kind,
            executable: "pi".to_owned(),
            launch_flags: Vec::new(),
            prompt_flag: None,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            supports_effort: true,
        },
        ClientKind::Custom => ClientSpec {
            kind,
            executable: "sh".to_owned(),
            launch_flags: Vec::new(),
            prompt_flag: None,
            resume_subcommand: false,
            resume_flag: "--resume".to_owned(),
            supports_effort: false,
        },
    }
}

pub fn validate_session_id(kind: ClientKind, session: &str) -> Result<(), AgentClientError> {
    let trimmed = session.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(AgentClientError::InvalidSessionId {
            client: kind,
            session: session.to_owned(),
        });
    }
    let valid = match kind {
        ClientKind::Opencode => {
            trimmed.starts_with("ses_")
                && trimmed.len() > 4
                && trimmed[4..].bytes().all(|b| b.is_ascii_alphanumeric())
        }
        _ => trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
    };
    if !valid {
        return Err(AgentClientError::InvalidSessionId {
            client: kind,
            session: session.to_owned(),
        });
    }
    Ok(())
}

pub fn build_launch_argv(
    spec: &ClientSpec,
    req: &LaunchRequest,
) -> Result<Vec<String>, AgentClientError> {
    if req.prompt.trim().is_empty() {
        return Err(AgentClientError::EmptyPrompt);
    }
    let mut expensive = req.fast;
    if let Some(effort) = &req.effort {
        if !spec.supports_effort {
            return Err(AgentClientError::InvalidEffort {
                client: spec.kind,
                effort: effort.clone(),
            });
        }
        if !matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
            return Err(AgentClientError::InvalidEffort {
                client: spec.kind,
                effort: effort.clone(),
            });
        }
        if matches!(effort.as_str(), "high" | "xhigh" | "max") {
            expensive = true;
        }
    }
    if expensive && req.reason.trim().is_empty() {
        return Err(AgentClientError::MissingReason);
    }

    let mut argv = vec![spec.executable.clone()];
    argv.extend(spec.launch_flags.iter().cloned());
    if let Some(model) = &req.model
        && !model.trim().is_empty()
        && !(spec.kind == ClientKind::Cursor && model == "auto")
    {
        argv.push("--model".to_owned());
        argv.push(model.clone());
    }
    if let Some(effort) = &req.effort {
        match spec.kind {
            ClientKind::Codex => {
                argv.push("-c".to_owned());
                argv.push(format!("model_reasoning_effort=\"{effort}\""));
            }
            ClientKind::Claude | ClientKind::Antigravity => {
                argv.push("--effort".to_owned());
                argv.push(effort.clone());
            }
            ClientKind::Pi => {
                argv.push("--thinking".to_owned());
                argv.push(effort.clone());
            }
            _ => {}
        }
    }
    if let Some(flag) = &spec.prompt_flag {
        argv.push(flag.clone());
    }
    argv.push(req.prompt.clone());
    Ok(argv)
}

pub fn build_resume_argv(
    spec: &ClientSpec,
    session_id: &str,
) -> Result<Vec<String>, AgentClientError> {
    validate_session_id(spec.kind, session_id)?;
    let mut argv = vec![spec.executable.clone()];
    if spec.resume_subcommand {
        argv.push(spec.resume_flag.clone());
        argv.extend(spec.launch_flags.iter().cloned());
        argv.push(session_id.to_owned());
    } else {
        argv.extend(spec.launch_flags.iter().cloned());
        argv.push(spec.resume_flag.clone());
        argv.push(session_id.to_owned());
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn registry_resolves_all_clients_and_custom_toml_overrides()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "my-agent".to_owned(),
            ClientProfileConfig {
                executable: "my-agent-cli".to_owned(),
                aliases: vec!["mya".to_owned()],
                launch_flags: vec!["--interactive".to_owned()],
                prompt_flag: Some("--task".to_owned()),
                model_flag: Some("--model".to_owned()),
                effort_flag: Some("--level".to_owned()),
                effort_template: None,
                effort_mode: None,
                resume_subcommand: false,
                resume_flag: Some("--session".to_owned()),
                default_model: Some("fast-1".to_owned()),
                default_effort: Some("low".to_owned()),
                trust_strategy: None,
            },
        );
        let reg = ClientRegistry::with_overrides(&overrides);

        // Built-ins resolve via canonical names and aliases.
        assert_eq!(reg.resolve("antigravity")?.id, "agy");
        assert_eq!(reg.resolve("ag")?.id, "agy");
        assert_eq!(reg.resolve("claude-code")?.id, "claude");
        assert_eq!(reg.resolve("codex2")?.id, "codex");
        assert_eq!(reg.resolve("opencode")?.id, "opencode");
        assert_eq!(reg.resolve("cursor-agent")?.id, "cursor");
        assert_eq!(reg.resolve("pi")?.id, "pi");

        // OpenCode v2 interactive rejects --model; keep the configured model out of argv.
        let opencode_argv = build_profile_launch_argv(
            &reg.resolve("opencode")?,
            &ProfileLaunchRequest {
                model: Some("opencode/deepseek-v4.1-flash-free".to_owned()),
                effort: None,
                fast: false,
                reason: String::new(),
                prompt: Some("check repo".to_owned()),
                cwd: None,
            },
        )?;
        assert_eq!(opencode_argv, vec!["opencode", "--prompt", "check repo"]);
        let opencode_override = build_profile_launch_argv(
            &reg.resolve("opencode")?,
            &ProfileLaunchRequest {
                model: Some("opencode/deepseek-v4.1-flash-free".to_owned()),
                effort: None,
                fast: false,
                reason: String::new(),
                prompt: None,
                cwd: None,
            },
        )?;
        assert_eq!(opencode_override, vec!["opencode"]);

        // Antigravity omits redundant --effort when model already encodes the effort suffix,
        // and rejects conflicting effort/model combinations loudly.
        let agy_argv = build_profile_launch_argv(
            &reg.resolve("antigravity")?,
            &ProfileLaunchRequest {
                model: Some("gemini-4-neon-medium".to_owned()),
                effort: Some("medium".to_owned()),
                fast: false,
                reason: String::new(),
                prompt: Some("verify branch".to_owned()),
                cwd: None,
            },
        )?;
        assert_eq!(
            agy_argv,
            vec![
                "agy",
                "--model",
                "gemini-4-neon-medium",
                "--prompt-interactive",
                "verify branch"
            ]
        );
        assert_eq!(
            build_profile_launch_argv(
                &reg.resolve("antigravity")?,
                &ProfileLaunchRequest {
                    model: Some("gemini-4-neon-medium".to_owned()),
                    effort: Some("xhigh".to_owned()),
                    fast: false,
                    reason: "testing conflict".to_owned(),
                    prompt: Some("verify branch".to_owned()),
                    cwd: None,
                },
            ),
            Err(AgentClientError::ConflictingEffort {
                client: ClientKind::Antigravity,
                model: "gemini-4-neon-medium".to_owned(),
                effort: "xhigh".to_owned(),
            })
        );

        // Custom configured client works without hardcoding.
        let custom_argv = build_profile_launch_argv(
            &reg.resolve("mya")?,
            &ProfileLaunchRequest {
                model: None,
                effort: None,
                fast: false,
                reason: String::new(),
                prompt: Some("hello".to_owned()),
                cwd: None,
            },
        )?;
        assert_eq!(
            custom_argv,
            vec![
                "my-agent-cli",
                "--interactive",
                "--model",
                "fast-1",
                "--level",
                "low",
                "--task",
                "hello"
            ]
        );

        // Unregistered arbitrary binary also works without hardcoding.
        let generic_argv = build_profile_launch_argv(
            &reg.resolve("goose")?,
            &ProfileLaunchRequest {
                model: None,
                effort: None,
                fast: false,
                reason: String::new(),
                prompt: Some("check repo".to_owned()),
                cwd: None,
            },
        )?;
        assert_eq!(generic_argv, vec!["goose", "check repo"]);
        Ok(())
    }

    #[test]
    fn launch_flags_expand_cwd_placeholder_and_preserve_plain_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "agy".to_owned(),
            ClientProfileConfig {
                executable: "agy".to_owned(),
                aliases: Vec::new(),
                launch_flags: vec![
                    "--settings".to_owned(),
                    "{\"trustedWorkspaces\":[\"{cwd}\"]}".to_owned(),
                    "--no-color".to_owned(),
                ],
                prompt_flag: None,
                model_flag: None,
                effort_flag: None,
                effort_template: None,
                effort_mode: None,
                resume_subcommand: false,
                resume_flag: None,
                default_model: None,
                default_effort: None,
                trust_strategy: None,
            },
        );
        let reg = ClientRegistry::with_overrides(&overrides);
        let profile = reg.resolve("agy")?;

        let with_cwd = build_profile_launch_argv(
            &profile,
            &ProfileLaunchRequest {
                model: None,
                effort: None,
                fast: false,
                reason: String::new(),
                prompt: Some("ship it".to_owned()),
                cwd: Some(PathBuf::from("/tmp/example/repo")),
            },
        )?;
        assert_eq!(
            with_cwd,
            vec![
                "agy",
                "--settings",
                "{\"trustedWorkspaces\":[\"/tmp/example/repo\"]}",
                "--no-color",
                "--prompt-interactive",
                "ship it",
            ]
        );

        let without_cwd = build_profile_launch_argv_typed(
            &profile,
            &ProfileLaunchRequest {
                model: None,
                effort: None,
                fast: false,
                reason: String::new(),
                prompt: None,
                cwd: None,
            },
        )?;
        assert_eq!(without_cwd.state_str(), "template");
        assert_eq!(
            without_cwd.as_slice(),
            &[
                "agy",
                "--settings",
                "{\"trustedWorkspaces\":[\"{cwd}\"]}",
                "--no-color",
            ]
        );
        assert_eq!(
            without_cwd.materialize(None),
            Err(AgentClientError::UnexpandedCwdPlaceholder)
        );
        let escaped = without_cwd.materialize(Some(Path::new("/tmp/my \"repo\"/wt")))?;
        assert_eq!(
            escaped,
            vec![
                "agy",
                "--settings",
                r#"{"trustedWorkspaces":["/tmp/my \"repo\"/wt"]}"#,
                "--no-color",
            ]
        );
        Ok(())
    }
}
