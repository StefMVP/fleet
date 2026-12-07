use std::collections::{BTreeMap, BTreeSet};

use globset::Glob;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PlacementError {
    #[error("invalid glob pattern '{pattern}': {message}")]
    InvalidGlob { pattern: String, message: String },
    #[error("task '{task}' references unknown resource '{resource}'")]
    UnknownResource { task: String, resource: String },
    #[error("worker resource '{resource}' requires at least one capability")]
    EmptyWorkerCapabilities { resource: String },
    #[error("task '{task}' has invalid environment variable name '{var}'")]
    InvalidEnvVar { task: String, var: String },
    #[error("matching tasks specify conflicting launchers")]
    ConflictingLaunchers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ResourceScope {
    Caller,
    Worker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResourceRule {
    pub scope: ResourceScope,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskRule {
    pub patterns: Vec<Vec<String>>,
    #[serde(default)]
    pub needs: Vec<String>,
    #[serde(default)]
    pub environment: BTreeSet<String>,
    #[serde(default)]
    pub inputs: BTreeSet<String>,
    #[serde(default = "default_cwd_glob")]
    pub cwd_glob: String,
    #[serde(default)]
    pub launcher: Option<String>,
}

fn default_cwd_glob() -> String {
    "*".to_owned()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlacementPolicy {
    #[serde(default)]
    pub resources: BTreeMap<String, ResourceRule>,
    #[serde(default)]
    pub tasks: BTreeMap<String, TaskRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetBackend {
    pub is_local: bool,
    pub capabilities: BTreeSet<String>,
    pub supplied_env: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementPlan {
    pub matched_tasks: Vec<String>,
    pub required_needs: BTreeMap<String, ResourceRule>,
    pub required_env: BTreeSet<String>,
    pub required_inputs: BTreeSet<String>,
    pub has_loopback_arg: bool,
    pub launcher: Option<String>,
}

impl PlacementPolicy {
    pub fn validate(&self) -> Result<(), PlacementError> {
        for (name, res) in &self.resources {
            if res.scope == ResourceScope::Worker && res.capabilities.is_empty() {
                return Err(PlacementError::EmptyWorkerCapabilities {
                    resource: name.clone(),
                });
            }
        }
        for (task_name, task) in &self.tasks {
            Glob::new(&task.cwd_glob).map_err(|e| PlacementError::InvalidGlob {
                pattern: task.cwd_glob.clone(),
                message: e.to_string(),
            })?;
            for pat in &task.patterns {
                for tok in pat {
                    Glob::new(tok).map_err(|e| PlacementError::InvalidGlob {
                        pattern: tok.clone(),
                        message: e.to_string(),
                    })?;
                }
            }
            for need in &task.needs {
                if !self.resources.contains_key(need) {
                    return Err(PlacementError::UnknownResource {
                        task: task_name.clone(),
                        resource: need.clone(),
                    });
                }
            }
            for var in &task.environment {
                if !is_valid_env_name(var) {
                    return Err(PlacementError::InvalidEnvVar {
                        task: task_name.clone(),
                        var: var.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Computes the union of requirements from every matching task rule.
    /// Monotonicity invariant: matching an additional rule can only ADD requirements
    /// and exclusions; a narrower rule can never weaken a broader local requirement.
    pub fn plan(&self, rel_cwd: &str, argv: &[String]) -> Result<PlacementPlan, PlacementError> {
        self.validate()?;
        let stripped = strip_command_envelope(argv);
        let has_loopback_arg = argv.iter().any(|arg| references_loopback(arg));

        let mut matched_tasks = Vec::new();
        let mut required_needs = BTreeMap::new();
        let mut required_env = BTreeSet::new();
        let mut required_inputs = BTreeSet::new();
        let mut launchers = BTreeSet::new();

        for (task_name, task) in &self.tasks {
            let cwd_matcher = Glob::new(&task.cwd_glob)
                .map_err(|e| PlacementError::InvalidGlob {
                    pattern: task.cwd_glob.clone(),
                    message: e.to_string(),
                })?
                .compile_matcher();
            if !cwd_matcher.is_match(rel_cwd) {
                continue;
            }
            let matched = task.patterns.iter().any(|pat| {
                !pat.is_empty()
                    && stripped.len() >= pat.len()
                    && pat.iter().zip(stripped.iter()).all(|(p, actual)| {
                        Glob::new(p).is_ok_and(|g| g.compile_matcher().is_match(actual))
                    })
            });
            if matched {
                matched_tasks.push(task_name.clone());
                for need in &task.needs {
                    if let Some(rule) = self.resources.get(need) {
                        required_needs.insert(need.clone(), rule.clone());
                    }
                }
                required_env.extend(task.environment.iter().cloned());
                required_inputs.extend(task.inputs.iter().cloned());
                if let Some(launcher) = &task.launcher {
                    launchers.insert(launcher.clone());
                }
            }
        }

        if launchers.len() > 1 {
            return Err(PlacementError::ConflictingLaunchers);
        }

        Ok(PlacementPlan {
            matched_tasks,
            required_needs,
            required_env,
            required_inputs,
            has_loopback_arg,
            launcher: launchers.into_iter().next(),
        })
    }
}

impl PlacementPlan {
    pub fn exclusions(
        &self,
        backend: &TargetBackend,
        missing_inputs: &[String],
        private_inputs: &[String],
    ) -> Vec<String> {
        let mut reasons: Vec<String> = missing_inputs
            .iter()
            .map(|item| format!("missing input: {item}"))
            .collect();

        if !backend.is_local && self.has_loopback_arg {
            reasons.push("command references loopback address; must stay local".to_owned());
        }
        if !backend.is_local && self.matched_tasks.is_empty() {
            reasons.push("no task contract matches this command".to_owned());
        }
        for (name, need) in &self.required_needs {
            match need.scope {
                ResourceScope::Caller => {
                    if !backend.is_local {
                        let why = if need.reason.is_empty() {
                            name.as_str()
                        } else {
                            need.reason.as_str()
                        };
                        reasons.push(format!("{name} belongs to caller: {why}"));
                    }
                }
                ResourceScope::Worker => {
                    let missing: Vec<&str> = need
                        .capabilities
                        .iter()
                        .filter(|cap| !backend.capabilities.contains(*cap))
                        .map(String::as_str)
                        .collect();
                    if !missing.is_empty() {
                        reasons.push(format!(
                            "{name} needs worker capabilities: {}",
                            missing.join(", ")
                        ));
                    }
                }
            }
        }
        if !backend.is_local {
            for item in private_inputs {
                reasons.push(format!("input is excluded from code transport: {item}"));
            }
        }
        for var in &self.required_env {
            if !backend.supplied_env.contains(var) {
                reasons.push(format!("environment variable must be supplied: {var}"));
            }
        }
        reasons
    }
}

/// Removes known wrapper envelopes (`env KEY=VAL ...`, `timeout N ...`) for task matching
/// without mutating the actual executed command.
pub fn strip_command_envelope(argv: &[String]) -> &[String] {
    let mut idx = 0;
    while idx < argv.len() {
        let tok = argv[idx].as_str();
        if tok == "env" {
            idx += 1;
            while idx < argv.len() && (argv[idx].starts_with('-') || argv[idx].contains('=')) {
                idx += 1;
            }
            continue;
        }
        if tok == "timeout" {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                idx += 1;
            }
            if idx < argv.len() {
                idx += 1; // duration
            }
            continue;
        }
        break;
    }
    &argv[idx..]
}

pub fn references_loopback(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    lower.contains("127.0.0.1")
        || lower.contains("localhost")
        || lower.contains("[::1]")
        || lower.contains("://0.0.0.0")
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
