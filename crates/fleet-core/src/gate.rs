use std::collections::{BTreeMap, BTreeSet};

use globset::{Glob, GlobSet, GlobSetBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GateConfigError {
    #[error("failed to parse checks.toml: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid checks.toml: {0}")]
    Validation(String),
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum GateTier {
    PreSubmit,
    #[default]
    Land,
    Ci,
}

impl GateTier {
    pub fn parse(raw: &str) -> Result<Self, GateConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pre-submit" | "presubmit" => Ok(Self::PreSubmit),
            "land" => Ok(Self::Land),
            "ci" => Ok(Self::Ci),
            other => Err(GateConfigError::Validation(format!(
                "unknown gate tier '{other}' (expected pre-submit, land, or ci)"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreSubmit => "pre-submit",
            Self::Land => "land",
            Self::Ci => "ci",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum GateCacheMode {
    #[default]
    None,
    TreeHash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateDefaults {
    #[serde(default)]
    pub quiet_pass: bool,
    #[serde(default)]
    pub cache_dir: Option<String>,
    #[serde(default)]
    pub workers: Option<usize>,
}

impl Default for GateDefaults {
    fn default() -> Self {
        Self {
            quiet_pass: true,
            cache_dir: None,
            workers: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateCheckOverride {
    #[serde(default)]
    pub tier: Option<GateTier>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub inputs: Option<Vec<String>>,
    #[serde(default)]
    pub run: Option<String>,
    #[serde(default)]
    pub autofix: Option<String>,
    #[serde(default)]
    pub cache: Option<GateCacheMode>,
    #[serde(default)]
    pub exclusive: Option<bool>,
    #[serde(default)]
    pub abort_on_fast_fail: Option<bool>,
    #[serde(default)]
    pub cost_hint_s: Option<u32>,
    #[serde(default)]
    pub cpus: Option<u32>,
    #[serde(default)]
    pub memory_mb: Option<u64>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnvAssetSpec {
    pub path: String,
    #[serde(default)]
    pub min_bytes: Option<u64>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub sync_from: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateEnvConfig {
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub assets: Vec<EnvAssetSpec>,
    #[serde(default)]
    pub mise_trust: Vec<String>,
    #[serde(default)]
    pub worktree_links: Vec<String>,
    #[serde(default)]
    pub required_env: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateConfig {
    #[serde(default)]
    pub defaults: GateDefaults,
    #[serde(default)]
    pub presets: Vec<String>,
    #[serde(default)]
    pub env: GateEnvConfig,
    #[serde(default)]
    pub check: BTreeMap<String, GateCheckOverride>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateCheckSpec {
    pub name: String,
    pub tier: GateTier,
    pub cwd: String,
    pub inputs: Vec<String>,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofix: Option<String>,
    pub cache: GateCacheMode,
    pub exclusive: bool,
    pub abort_on_fast_fail: bool,
    pub cost_hint_s: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    pub env: BTreeMap<String, String>,
}

pub const KNOWN_PRESETS: &[&str] = &[
    "self-hosted-actions",
    "testing-playbook",
    "rust-workspace",
    "python-ruff",
    "nextjs-biome",
    "sim-check",
    "design-lint",
];

/// Ruff version the python-ruff preset runs through `uvx` when `ruff` is not on PATH.
pub const PYTHON_RUFF_VERSION: &str = "0.17.6";

/// Bash prefix that sets array `r` to the ruff command, or exits 1 with the fix.
/// A missing ruff must fail the check, never fall back to a weaker one.
fn python_ruff_resolve() -> String {
    format!(
        "if command -v ruff >/dev/null 2>&1; then r=(ruff); \
         elif command -v uvx >/dev/null 2>&1; then r=(uvx -q ruff@{PYTHON_RUFF_VERSION}); \
         else echo 'python-ruff: neither ruff nor uvx is on PATH. Install uv (mise use -g uv); the check then runs the pinned uvx ruff@{PYTHON_RUFF_VERSION}.' >&2; exit 1; fi;"
    )
}

#[allow(clippy::too_many_lines)]
fn preset_checks(preset: &str) -> Result<Vec<GateCheckSpec>, GateConfigError> {
    let spec = |name: &str,
                tier: GateTier,
                cwd: &str,
                inputs: &[&str],
                run: &str,
                cache: GateCacheMode,
                exclusive: bool,
                abort_on_fast_fail: bool,
                cost_hint_s: u32| GateCheckSpec {
        name: name.to_owned(),
        tier,
        cwd: cwd.to_owned(),
        inputs: inputs.iter().map(|s| (*s).to_owned()).collect(),
        run: run.to_owned(),
        autofix: None,
        cache,
        exclusive,
        abort_on_fast_fail,
        cost_hint_s,
        cpus: None,
        memory_mb: None,
        env: BTreeMap::new(),
    };

    match preset {
        "self-hosted-actions" => Ok(vec![spec(
            "actions-policy",
            GateTier::PreSubmit,
            ".",
            &[".github/workflows/**"],
            "if command -v actions-policy >/dev/null 2>&1; then actions-policy check; fi",
            GateCacheMode::TreeHash,
            false,
            false,
            1,
        )]),
        "testing-playbook" => Ok(vec![spec(
            "test-guard",
            GateTier::PreSubmit,
            ".",
            &["**"],
            "if command -v test-guard >/dev/null 2>&1; then test-guard check --base {base}; fi",
            GateCacheMode::None,
            false,
            false,
            2,
        )]),
        "rust-workspace" => {
            let mut fmt = spec(
                "rust-fmt",
                GateTier::PreSubmit,
                ".",
                &["Cargo.toml", "Cargo.lock", "**/*.rs"],
                "cargo fmt --all -- --check",
                GateCacheMode::None,
                false,
                false,
                1,
            );
            fmt.autofix = Some("cargo fmt --all".to_owned());
            Ok(vec![
                fmt,
                spec(
                    "rust-machete",
                    GateTier::PreSubmit,
                    ".",
                    &["Cargo.toml", "**/Cargo.toml"],
                    "if command -v cargo-machete >/dev/null 2>&1; then cargo machete; fi",
                    GateCacheMode::TreeHash,
                    false,
                    false,
                    1,
                ),
                spec(
                    "rust-clippy",
                    GateTier::Land,
                    ".",
                    &["Cargo.toml", "Cargo.lock", "**/*.rs"],
                    "cargo clippy --workspace --all-targets -- -D warnings",
                    GateCacheMode::None,
                    false,
                    true,
                    25,
                ),
                spec(
                    "rust-test",
                    GateTier::Land,
                    ".",
                    &["Cargo.toml", "Cargo.lock", "**/*.rs"],
                    "if cargo nextest --version >/dev/null 2>&1; then cargo nextest run --workspace; else cargo test --workspace; fi",
                    GateCacheMode::None,
                    false,
                    true,
                    30,
                ),
                spec(
                    "rust-deny",
                    GateTier::Land,
                    ".",
                    &["Cargo.toml", "Cargo.lock"],
                    "if [ -f deny.toml ] && command -v cargo-deny >/dev/null 2>&1; then cargo deny check; fi",
                    GateCacheMode::TreeHash,
                    false,
                    false,
                    2,
                ),
            ])
        }
        "python-ruff" => {
            let mut ruff = spec(
                "python-ruff",
                GateTier::PreSubmit,
                ".",
                &["**/{*.py,pyproject.toml,ruff.toml,.ruff.toml}"],
                &format!(
                    "{} \"${{r[@]}}\" check . && \"${{r[@]}}\" format --check .",
                    python_ruff_resolve()
                ),
                GateCacheMode::TreeHash,
                false,
                false,
                2,
            );
            ruff.autofix = Some(format!(
                "{} \"${{r[@]}}\" check --fix . && \"${{r[@]}}\" format .",
                python_ruff_resolve()
            ));
            Ok(vec![
                ruff,
                spec(
                    "python-test",
                    GateTier::Land,
                    ".",
                    &["**/*.py"],
                    "if command -v pytest >/dev/null 2>&1; then pytest -q; else python3 -m unittest discover -s tests -q; fi",
                    GateCacheMode::None,
                    false,
                    true,
                    15,
                ),
            ])
        }
        "nextjs-biome" => {
            let mut biome = spec(
                "ui-biome",
                GateTier::PreSubmit,
                "ui",
                &["ui/**"],
                "bunx biome check .",
                GateCacheMode::None,
                true,
                false,
                3,
            );
            biome.autofix = Some("bunx biome check --write .".to_owned());
            Ok(vec![
                biome,
                spec(
                    "ui-tsc",
                    GateTier::Land,
                    "ui",
                    &["ui/**"],
                    "bunx tsc --noEmit",
                    GateCacheMode::None,
                    false,
                    true,
                    10,
                ),
            ])
        }
        "sim-check" => Ok(vec![spec(
            "sim-check",
            GateTier::Land,
            ".",
            &["sim.toml", "**"],
            "if command -v agent-tool >/dev/null 2>&1; then agent-tool sim-check --changed {base}; fi",
            GateCacheMode::None,
            false,
            true,
            45,
        )]),
        "design-lint" => Ok(vec![spec(
            "design-lint",
            GateTier::PreSubmit,
            ".",
            &["README.md", "docs/readme/**"],
            "if command -v design >/dev/null 2>&1; then design lint readme README.md; fi",
            GateCacheMode::TreeHash,
            false,
            false,
            2,
        )]),
        unknown => Err(GateConfigError::Validation(format!(
            "unknown preset '{unknown}' (known presets: {})",
            KNOWN_PRESETS.join(", ")
        ))),
    }
}

impl GateConfig {
    pub fn from_toml(raw: &str) -> Result<Self, GateConfigError> {
        let parsed: Self = toml::from_str(raw)?;
        let _ = parsed.resolve_checks()?;
        Ok(parsed)
    }

    #[allow(clippy::too_many_lines)]
    pub fn resolve_checks(&self) -> Result<Vec<GateCheckSpec>, GateConfigError> {
        let mut by_name: BTreeMap<String, GateCheckSpec> = BTreeMap::new();
        for preset in &self.presets {
            for item in preset_checks(preset)? {
                by_name.insert(item.name.clone(), item);
            }
        }

        for (name, ov) in &self.check {
            if name.trim().is_empty() {
                return Err(GateConfigError::Validation(
                    "check name must not be empty".to_owned(),
                ));
            }
            if ov.enabled == Some(false) {
                by_name.remove(name);
                continue;
            }
            if let Some(existing) = by_name.get_mut(name) {
                if let Some(t) = ov.tier {
                    existing.tier = t;
                }
                if let Some(ref c) = ov.cwd {
                    existing.cwd.clone_from(c);
                }
                if let Some(ref ins) = ov.inputs {
                    existing.inputs.clone_from(ins);
                }
                if let Some(ref r) = ov.run {
                    existing.run.clone_from(r);
                }
                if let Some(ref fx) = ov.autofix {
                    let trimmed = fx.trim();
                    existing.autofix = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                }
                if let Some(c) = ov.cache {
                    existing.cache = c;
                }
                if let Some(ex) = ov.exclusive {
                    existing.exclusive = ex;
                }
                if let Some(ab) = ov.abort_on_fast_fail {
                    existing.abort_on_fast_fail = ab;
                }
                if let Some(cost) = ov.cost_hint_s {
                    existing.cost_hint_s = cost;
                }
                if let Some(cpus) = ov.cpus {
                    existing.cpus = Some(cpus);
                }
                if let Some(mem) = ov.memory_mb {
                    existing.memory_mb = Some(mem);
                }
                for (k, v) in &ov.env {
                    existing.env.insert(k.clone(), v.clone());
                }
            } else {
                let run = ov
                    .run
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        GateConfigError::Validation(format!(
                            "check.{name}.run is required for non-preset check"
                        ))
                    })?
                    .to_owned();
                by_name.insert(
                    name.clone(),
                    GateCheckSpec {
                        name: name.clone(),
                        tier: ov.tier.unwrap_or(GateTier::Land),
                        cwd: ov.cwd.clone().unwrap_or_else(|| ".".to_owned()),
                        inputs: ov.inputs.clone().unwrap_or_default(),
                        run,
                        autofix: ov
                            .autofix
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        cache: ov.cache.unwrap_or(GateCacheMode::None),
                        exclusive: ov.exclusive.unwrap_or(false),
                        abort_on_fast_fail: ov.abort_on_fast_fail.unwrap_or(false),
                        cost_hint_s: ov.cost_hint_s.unwrap_or(2),
                        cpus: ov.cpus,
                        memory_mb: ov.memory_mb,
                        env: ov.env.clone(),
                    },
                );
            }
        }

        let mut list: Vec<GateCheckSpec> = by_name.into_values().collect();
        // Validate every glob compiles cleanly.
        for item in &list {
            let _ = build_globset(&item.inputs).map_err(|e| {
                GateConfigError::Validation(format!("check.{}.inputs invalid glob: {e}", item.name))
            })?;
        }
        list.sort_by(|a, b| {
            b.cost_hint_s
                .cmp(&a.cost_hint_s)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(list)
    }
}

pub fn build_globset(patterns: &[String]) -> Result<GlobSet, globset::Error> {
    let mut builder = GlobSetBuilder::new();
    for raw in patterns {
        let pat = raw.trim().trim_start_matches("./");
        if pat.is_empty() {
            continue;
        }
        if let Some(dir) = pat.strip_suffix('/') {
            builder.add(Glob::new(&format!("{dir}/**"))?);
        } else {
            builder.add(Glob::new(pat)?);
            if !pat.contains('*') && !pat.contains('?') && !pat.contains('[') {
                // Plain directory prefix also matches files beneath it.
                builder.add(Glob::new(&format!("{pat}/**"))?);
            }
        }
    }
    builder.build()
}

/// Selects checks eligible for `tier` whose declared `inputs` intersect `changed_files`
/// (or all checks in tier when `run_all` is true or `inputs` is empty).
pub fn select_gate_checks(
    specs: &[GateCheckSpec],
    tier: GateTier,
    changed_files: &[String],
    run_all: bool,
) -> Result<Vec<GateCheckSpec>, GateConfigError> {
    let mut selected = Vec::new();
    for item in specs {
        if item.tier > tier {
            continue;
        }
        if run_all || item.inputs.is_empty() {
            selected.push(item.clone());
            continue;
        }
        let set = build_globset(&item.inputs)
            .map_err(|e| GateConfigError::Validation(format!("{}: {e}", item.name)))?;
        if changed_files.iter().any(|f| set.is_match(f)) {
            selected.push(item.clone());
        }
    }
    selected.sort_by(|a, b| {
        b.cost_hint_s
            .cmp(&a.cost_hint_s)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(selected)
}

/// Validates that every declared input pattern matches at least one tracked file in the repo
/// so stale paths can never silently disable caching or triggers.
pub fn validate_gate_inputs(specs: &[GateCheckSpec], tracked_files: &[String]) -> Vec<String> {
    let tracked_set: BTreeSet<&str> = tracked_files.iter().map(String::as_str).collect();
    let mut errors = Vec::new();
    for item in specs {
        for raw in &item.inputs {
            let pat = raw.trim().trim_start_matches("./");
            if pat.is_empty() || pat == "**" {
                continue;
            }
            let Ok(gs) = build_globset(&[pat.to_owned()]) else {
                errors.push(format!("check.{}: invalid glob '{pat}'", item.name));
                continue;
            };
            let matched = tracked_set.contains(pat) || tracked_files.iter().any(|f| gs.is_match(f));
            if !matched {
                errors.push(format!(
                    "check.{}: input '{pat}' matches 0 tracked files in HEAD (stale path breaks cache/triggers)",
                    item.name
                ));
            }
        }
    }
    errors
}

/// Generate starter `checks.toml` and `.test-guard.toml` contents for a detected repo stack.
///
/// Supported stack tokens: `"rust"`, `"python"`, `"nextjs"`, `"docker"`.
pub fn scaffold_gate_files(
    stacks: &[&str],
    has_workflows: bool,
    has_sim_toml: bool,
) -> (String, String) {
    let stack_set: BTreeSet<&str> = stacks.iter().copied().collect();
    let mut presets: Vec<&str> = Vec::new();
    if has_workflows {
        presets.push("self-hosted-actions");
    }
    presets.push("testing-playbook");
    if stack_set.contains("rust") {
        presets.push("rust-workspace");
    }
    if stack_set.contains("python") {
        presets.push("python-ruff");
    }
    if stack_set.contains("nextjs") {
        presets.push("nextjs-biome");
    }
    if has_sim_toml {
        presets.push("sim-check");
    }
    let presets_list = presets
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let checks_toml = format!(
        "# Declarative check graph (`fleet gate validate`, `fleet gate run --tier pre-submit|land|ci`).\npresets = [{presets_list}]\n\n[defaults]\nquiet_pass = true\n"
    );

    let mut packs: Vec<&str> = Vec::new();
    if stack_set.contains("python") {
        packs.push("python-backend");
    }
    if stack_set.contains("nextjs") {
        packs.push("nextjs-ui");
    }
    if stack_set.contains("docker") || stack_set.contains("rust") {
        packs.push("ops-docker");
    }
    let packs_list = packs
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let test_guard_toml = format!(
        "# .test-guard.toml — multi-language testing & runtime hygiene packs\n[test-guard]\npacks = [{packs_list}]\nmin_bool_fields = 3\ncheck_stringly_status = true\nstrict_unit_dir = true\n"
    );
    (checks_toml, test_guard_toml)
}

/// Default upper bound on local parallel gate workers inside a fleet sandbox or non-workstation host.
pub const SANDBOX_DEFAULT_MAX_WORKERS: usize = 12;

/// Default upper bound on local parallel gate workers when `--local` is explicitly used on `lab`.
pub const WORKSTATION_DEFAULT_MAX_WORKERS: usize = 2;

/// Maximum default vCPU allocation when auto-offloading heavy `fleet gate run` suites.
pub const REMOTE_OFFLOAD_MAX_CPUS: u32 = 8;

/// Maximum default RAM allocation (MiB) when auto-offloading heavy `fleet gate run` suites.
pub const REMOTE_OFFLOAD_MAX_MEMORY_MB: u64 = 8192;

/// Explicit CPU and memory sizing computed for a `fleet gate run` remote offload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateOffloadResources {
    pub cpus: u32,
    pub memory_mb: u64,
}

/// Computes explicit remote offload CPU/memory sizing from the selected checks:
/// - Fast lint/Python/quick checks (`total_cost <= 15s`, `max_cost <= 10s`, non-exclusive, <= 3 checks): 2 CPUs / 2048 MB
/// - Standard checks: 4 CPUs / 4096 MB
/// - Heavy or exclusive build/test suites: 6 CPUs / 6144 MB, scaling to 8 CPUs / 8192 MB for large suites
///
/// Explicit per-check `cpus` / `memory_mb` declarations act as floors.
#[must_use]
pub fn compute_remote_offload_resources(selected: &[GateCheckSpec]) -> GateOffloadResources {
    let total_cost: u32 = selected.iter().map(|s| s.cost_hint_s).sum();
    let max_cost: u32 = selected.iter().map(|s| s.cost_hint_s).max().unwrap_or(0);
    let has_exclusive = selected.iter().any(|s| s.exclusive);
    let count = selected.len();

    let (derived_cpus, derived_mem) = if selected.is_empty()
        || (total_cost <= 15 && max_cost <= 10 && !has_exclusive && count <= 3)
    {
        (2_u32, 2048_u64)
    } else if max_cost >= 25 || total_cost >= 60 || (has_exclusive && total_cost >= 25) {
        if total_cost >= 80 || count >= 6 {
            (REMOTE_OFFLOAD_MAX_CPUS, REMOTE_OFFLOAD_MAX_MEMORY_MB)
        } else {
            (6_u32, 6144_u64)
        }
    } else {
        (4_u32, 4096_u64)
    };

    let explicit_cpus = selected.iter().filter_map(|s| s.cpus).max().unwrap_or(0);
    let explicit_mem = selected
        .iter()
        .filter_map(|s| s.memory_mb)
        .max()
        .unwrap_or(0);

    GateOffloadResources {
        cpus: derived_cpus.max(explicit_cpus).max(1),
        memory_mb: derived_mem.max(explicit_mem).max(512),
    }
}

/// Explicit closed state machine describing where and how `fleet gate run` should execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateExecutionTarget {
    /// Already inside a fleet sandbox (`JOB_TASK` set) or running on a non-`lab` host:
    /// run locally at full parallelism.
    InsideFleetSandbox,
    /// Running on workstation `lab` with a clean git tree and enabled remote backends:
    /// transparently offload to remote backends via `fleet job run --git-mirror`.
    RemoteOffload { backends: Vec<String> },
    /// Running on workstation `lab` with uncommitted/untracked changes and without `--local`:
    /// refuse to saturate `lab` and print explicit offload vs `--local` instructions.
    RefuseDirtyOnWorkstation {
        dirty_count: usize,
        backends: Vec<String>,
    },
    /// Running locally on workstation `lab` (`--local`, `FLEET_GATE_LOCAL=1`, or no remote
    /// backends configured): cap default worker threads to prevent thermal saturation.
    LocalWorkstationCapped { default_max_workers: usize },
}

/// Pure inputs required to resolve [`GateExecutionTarget`] without hidden I/O.
#[derive(Debug, Clone)]
pub struct GateExecutionContext<'a> {
    pub hostname: &'a str,
    pub job_task_env: Option<&'a str>,
    pub local_flag: bool,
    pub local_env: Option<&'a str>,
    pub remote_backends: &'a [String],
    pub dirty_files: &'a [String],
}

/// Output mode forwarded when offloading `fleet gate run` to a remote backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateOutputMode {
    Human { quiet_pass: bool },
    Json,
}

/// Pure specification of the `fleet job run` argv constructed for [`GateExecutionTarget::RemoteOffload`].
#[derive(Debug, Clone)]
pub struct GateOffloadCommandSpec<'a> {
    pub repo: &'a str,
    pub config_rel: &'a str,
    pub tier_raw: &'a str,
    pub base: &'a str,
    pub git_base_sha: Option<&'a str>,
    pub run_all: bool,
    pub output: GateOutputMode,
    pub workers_opt: Option<usize>,
    pub cache_dir_opt: Option<&'a str>,
    pub cpus: u32,
    pub memory_mb: u64,
}

/// Returns true when `hostname` identifies the `lab` workstation host (case-insensitive,
/// ignoring any FQDN domain suffix).
pub fn is_workstation_host(hostname: &str) -> bool {
    let short = hostname.trim().split('.').next().unwrap_or("");
    short.eq_ignore_ascii_case("lab")
}

fn is_truthy_env(val: Option<&str>) -> bool {
    matches!(
        val.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Returns sorted names of enabled remote (`ssh = Some(...)`) backends from `fleet.toml`.
pub fn enabled_remote_backends(
    backends: &BTreeMap<String, crate::config::BackendConfig>,
) -> Vec<String> {
    backends
        .iter()
        .filter(|(_, cfg)| cfg.enabled && cfg.ssh.as_deref().is_some_and(|s| !s.trim().is_empty()))
        .map(|(name, _)| name.clone())
        .collect()
}

/// Resolves the closed [`GateExecutionTarget`] for `fleet gate run`.
pub fn resolve_gate_execution_target(ctx: &GateExecutionContext<'_>) -> GateExecutionTarget {
    let inside_sandbox = ctx.job_task_env.is_some_and(|v| !v.trim().is_empty());
    if inside_sandbox || !is_workstation_host(ctx.hostname) {
        return GateExecutionTarget::InsideFleetSandbox;
    }

    let local_requested = ctx.local_flag || is_truthy_env(ctx.local_env);
    if local_requested || ctx.remote_backends.is_empty() {
        return GateExecutionTarget::LocalWorkstationCapped {
            default_max_workers: WORKSTATION_DEFAULT_MAX_WORKERS,
        };
    }

    if !ctx.dirty_files.is_empty() {
        return GateExecutionTarget::RefuseDirtyOnWorkstation {
            dirty_count: ctx.dirty_files.len(),
            backends: ctx.remote_backends.to_vec(),
        };
    }

    GateExecutionTarget::RemoteOffload {
        backends: ctx.remote_backends.to_vec(),
    }
}

/// Resolves the local worker thread count for the chosen [`GateExecutionTarget`].
///
/// On `LocalWorkstationCapped`, defaults are capped at `default_max_workers` (2 on `lab`)
/// unless `--workers` explicitly overrides.
pub fn resolve_gate_workers(
    target: &GateExecutionTarget,
    explicit_workers: Option<usize>,
    config_workers: Option<usize>,
    available_parallelism: usize,
) -> usize {
    let avail = available_parallelism.max(1);
    match target {
        GateExecutionTarget::LocalWorkstationCapped {
            default_max_workers,
        } => explicit_workers
            .unwrap_or_else(|| config_workers.unwrap_or(avail).min(*default_max_workers))
            .max(1),
        GateExecutionTarget::InsideFleetSandbox
        | GateExecutionTarget::RemoteOffload { .. }
        | GateExecutionTarget::RefuseDirtyOnWorkstation { .. } => explicit_workers
            .or(config_workers)
            .unwrap_or_else(|| avail.min(SANDBOX_DEFAULT_MAX_WORKERS))
            .max(1),
    }
}

/// Builds the `fleet job run ... -- fleet gate run --local ...` argument vector for auto-offload.
pub fn build_remote_offload_args(spec: &GateOffloadCommandSpec<'_>) -> Vec<String> {
    let mut args = vec![
        "job".to_owned(),
        "run".to_owned(),
        "--git-mirror".to_owned(),
        spec.repo.to_owned(),
        "--rev".to_owned(),
        "HEAD".to_owned(),
    ];
    if let Some(base_sha) = spec.git_base_sha.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--git-base".to_owned());
        args.push(base_sha.to_owned());
    }
    args.extend([
        "--cpus".to_owned(),
        spec.cpus.max(1).to_string(),
        "--memory-mb".to_owned(),
        spec.memory_mb.max(512).to_string(),
        "--".to_owned(),
        "fleet".to_owned(),
        "gate".to_owned(),
        "run".to_owned(),
        "--local".to_owned(),
        "--repo".to_owned(),
        ".".to_owned(),
        "--config".to_owned(),
        spec.config_rel.to_owned(),
        "--tier".to_owned(),
        spec.tier_raw.to_owned(),
        "--base".to_owned(),
        spec.git_base_sha.unwrap_or(spec.base).to_owned(),
    ]);
    if spec.run_all {
        args.push("--all".to_owned());
    }
    match spec.output {
        GateOutputMode::Json => args.push("--json".to_owned()),
        GateOutputMode::Human { quiet_pass: true } => args.push("--quiet-pass".to_owned()),
        GateOutputMode::Human { quiet_pass: false } => {}
    }
    if let Some(workers) = spec.workers_opt {
        args.push("--workers".to_owned());
        args.push(workers.to_string());
    }
    if let Some(cache_dir) = spec.cache_dir_opt {
        args.push("--cache-dir".to_owned());
        args.push(cache_dir.to_owned());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_expansion_and_override_disable_work_cleanly() -> Result<(), GateConfigError> {
        let raw = r#"
presets = ["self-hosted-actions", "rust-workspace"]

[check.rust-test]
enabled = false

[check.rust-clippy]
cost_hint_s = 40

[check.custom-lint]
tier = "pre-submit"
inputs = ["scripts/lint.py", "be/app/**"]
run = "python3 -B scripts/lint.py"
cache = "tree-hash"
"#;
        let cfg = GateConfig::from_toml(raw)?;
        let specs = cfg.resolve_checks()?;
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"actions-policy"));
        assert!(names.contains(&"rust-fmt"));
        assert!(names.contains(&"rust-clippy"));
        assert!(names.contains(&"custom-lint"));
        assert!(!names.contains(&"rust-test"));

        let pre = select_gate_checks(
            &specs,
            GateTier::PreSubmit,
            &["be/app/main.py".to_owned()],
            false,
        )?;
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0].name, "custom-lint");

        let land = select_gate_checks(
            &specs,
            GateTier::Land,
            &["crates/core/src/lib.rs".to_owned()],
            false,
        )?;
        assert_eq!(land[0].name, "rust-clippy");
        assert_eq!(land[1].name, "rust-fmt");
        Ok(())
    }

    #[test]
    fn validate_gate_inputs_catches_stale_paths() -> Result<(), GateConfigError> {
        let cfg = GateConfig::from_toml(
            r#"
[check.api]
tier = "land"
inputs = ["be/app/**", "openapi.json"]
run = "true"
cache = "tree-hash"
"#,
        )?;
        let specs = cfg.resolve_checks()?;
        let tracked = vec!["be/app/main.py".to_owned(), "scripts/check.py".to_owned()];
        let errs = validate_gate_inputs(&specs, &tracked);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("openapi.json"));
        Ok(())
    }

    #[test]
    fn scaffold_gate_files_emits_valid_toml_for_multi_stack() -> Result<(), GateConfigError> {
        let (checks_toml, tg_toml) =
            scaffold_gate_files(&["rust", "python", "nextjs", "docker"], true, true);
        let parsed = GateConfig::from_toml(&checks_toml)?;
        let specs = parsed.resolve_checks()?;
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"actions-policy"));
        assert!(names.contains(&"test-guard"));
        assert!(names.contains(&"rust-machete"));
        assert!(names.contains(&"rust-deny"));
        assert!(names.contains(&"python-ruff"));
        assert!(names.contains(&"ui-biome"));
        assert!(names.contains(&"sim-check"));
        assert!(tg_toml.contains("python-backend"));
        assert!(tg_toml.contains("nextjs-ui"));
        assert!(tg_toml.contains("ops-docker"));
        Ok(())
    }

    #[test]
    fn env_section_is_optional_and_parses_full_schema() -> Result<(), GateConfigError> {
        let minimal = GateConfig::from_toml(
            r#"
presets = ["rust-workspace"]
"#,
        )?;
        assert_eq!(minimal.env.tools.len(), 0);
        assert_eq!(minimal.env.assets.len(), 0);
        assert_eq!(minimal.env.worktree_links.len(), 0);

        let full = GateConfig::from_toml(
            r#"
presets = ["rust-workspace"]

[env]
tools = ["bun", "uv"]
mise_trust = ["mise.toml"]
worktree_links = ["be/.venv", "ui/node_modules"]
required_env = ["CARGO_TARGET_DIR"]

[[env.assets]]
path = "models/weights.bin"
min_bytes = 1024
sha256 = "abcd1234"
sync_from = "lab"
"#,
        )?;
        assert_eq!(full.env.tools, vec!["bun", "uv"]);
        assert_eq!(full.env.mise_trust, vec!["mise.toml"]);
        assert_eq!(full.env.worktree_links, vec!["be/.venv", "ui/node_modules"]);
        assert_eq!(full.env.required_env, vec!["CARGO_TARGET_DIR"]);
        assert_eq!(full.env.assets.len(), 1);
        assert_eq!(full.env.assets[0].path, "models/weights.bin");
        assert_eq!(full.env.assets[0].min_bytes, Some(1024));
        assert_eq!(full.env.assets[0].sha256.as_deref(), Some("abcd1234"));
        assert_eq!(full.env.assets[0].sync_from.as_deref(), Some("lab"));
        Ok(())
    }

    #[test]
    fn design_lint_preset_resolves_and_matches_readme_inputs() -> Result<(), GateConfigError> {
        let cfg = GateConfig::from_toml(
            r#"
presets = ["design-lint"]
"#,
        )?;
        let specs = cfg.resolve_checks()?;
        assert_eq!(specs.len(), 1);
        let check = &specs[0];
        assert_eq!(check.name, "design-lint");
        assert_eq!(check.tier, GateTier::PreSubmit);
        assert_eq!(check.cache, GateCacheMode::TreeHash);
        assert_eq!(check.cost_hint_s, 2);
        assert_eq!(check.inputs, vec!["README.md", "docs/readme/**"]);
        assert!(check.run.contains("design lint readme README.md"));

        let matched = select_gate_checks(
            &specs,
            GateTier::PreSubmit,
            &["docs/readme/hero.png".to_owned()],
            false,
        )?;
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "design-lint");

        let unmatched = select_gate_checks(
            &specs,
            GateTier::PreSubmit,
            &["crates/fleet-core/src/lib.rs".to_owned()],
            false,
        )?;
        assert_eq!(unmatched.len(), 0);
        Ok(())
    }

    #[test]
    fn autofix_inherits_from_presets_and_allows_override() -> Result<(), GateConfigError> {
        let cfg = GateConfig::from_toml(
            r#"
presets = ["rust-workspace", "python-ruff"]

[check.python-ruff]
autofix = "ruff check --fix --unsafe-fixes ."

[check.custom-gen]
tier = "pre-submit"
run = "python3 scripts/check.py"
autofix = "python3 scripts/check.py --fix"
"#,
        )?;
        let specs = cfg.resolve_checks()?;
        let by_name: BTreeMap<&str, &GateCheckSpec> =
            specs.iter().map(|s| (s.name.as_str(), s)).collect();
        assert_eq!(
            by_name["rust-fmt"].autofix.as_deref(),
            Some("cargo fmt --all")
        );
        assert_eq!(
            by_name["python-ruff"].autofix.as_deref(),
            Some("ruff check --fix --unsafe-fixes .")
        );
        assert_eq!(
            by_name["custom-gen"].autofix.as_deref(),
            Some("python3 scripts/check.py --fix")
        );
        Ok(())
    }

    fn run_python_ruff_preset(
        dir: &std::path::Path,
    ) -> Result<std::process::Output, Box<dyn std::error::Error>> {
        let cfg = GateConfig::from_toml("presets = [\"python-ruff\"]\n")?;
        let specs = cfg.resolve_checks()?;
        let ruff = specs
            .iter()
            .find(|s| s.name == "python-ruff")
            .ok_or("python-ruff preset missing")?;
        Ok(std::process::Command::new("/bin/bash")
            .args(["--noprofile", "--norc", "-c", &ruff.run])
            .env_clear()
            .env("PATH", dir)
            .current_dir(dir)
            .output()?)
    }

    fn fake_tool(dir: &std::path::Path, name: &str) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let log = dir.join("calls.log");
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n", log.display()),
        )?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
    }

    #[test]
    fn python_ruff_preset_never_passes_without_ruff() -> Result<(), Box<dyn std::error::Error>> {
        // Neither ruff nor uvx: fail with a message that names the fix.
        let empty = tempfile::tempdir()?;
        let out = run_python_ruff_preset(empty.path())?;
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("mise use -g uv"), "stderr: {stderr}");

        // Only uvx: run the pinned ruff for check and format.
        let uvx_only = tempfile::tempdir()?;
        fake_tool(uvx_only.path(), "uvx")?;
        let out = run_python_ruff_preset(uvx_only.path())?;
        assert!(out.status.success(), "{out:?}");
        let calls = std::fs::read_to_string(uvx_only.path().join("calls.log"))?;
        assert_eq!(
            calls,
            format!(
                "uvx -q ruff@{PYTHON_RUFF_VERSION} check .\nuvx -q ruff@{PYTHON_RUFF_VERSION} format --check .\n"
            )
        );

        // ruff on PATH wins over uvx.
        let both = tempfile::tempdir()?;
        fake_tool(both.path(), "uvx")?;
        fake_tool(both.path(), "ruff")?;
        let out = run_python_ruff_preset(both.path())?;
        assert!(out.status.success(), "{out:?}");
        let calls = std::fs::read_to_string(both.path().join("calls.log"))?;
        assert_eq!(calls, "ruff check .\nruff format --check .\n");
        Ok(())
    }

    #[test]
    fn python_ruff_preset_reruns_on_ruff_config_change() -> Result<(), GateConfigError> {
        let specs = GateConfig::from_toml("presets = [\"python-ruff\"]\n")?.resolve_checks()?;
        for changed in ["ruff.toml", "pyproject.toml", "pkg/mod.py", "a/b/ruff.toml"] {
            let pre =
                select_gate_checks(&specs, GateTier::PreSubmit, &[changed.to_owned()], false)?;
            assert_eq!(pre.len(), 1, "{changed}");
            assert_eq!(pre[0].name, "python-ruff");
        }
        let pre = select_gate_checks(
            &specs,
            GateTier::PreSubmit,
            &["README.md".to_owned()],
            false,
        )?;
        assert_eq!(pre.len(), 0);
        Ok(())
    }

    #[test]
    fn gate_execution_target_covers_all_four_states() {
        let remotes = vec!["mini1".to_owned(), "mini2".to_owned()];
        let clean: Vec<String> = Vec::new();
        let dirty = vec!["src/lib.rs".to_owned(), "README.md".to_owned()];

        // 1. InsideFleetSandbox when JOB_TASK is set (even on lab with dirty tree).
        assert_eq!(
            resolve_gate_execution_target(&GateExecutionContext {
                hostname: "lab",
                job_task_env: Some("run-123"),
                local_flag: false,
                local_env: None,
                remote_backends: &remotes,
                dirty_files: &dirty,
            }),
            GateExecutionTarget::InsideFleetSandbox
        );

        // 1b. InsideFleetSandbox on non-lab host (mini1/mini2).
        assert_eq!(
            resolve_gate_execution_target(&GateExecutionContext {
                hostname: "mini2",
                job_task_env: None,
                local_flag: false,
                local_env: None,
                remote_backends: &remotes,
                dirty_files: &dirty,
            }),
            GateExecutionTarget::InsideFleetSandbox
        );

        // 2. RemoteOffload on lab (including FQDN) with clean tree and enabled remote backends.
        assert_eq!(
            resolve_gate_execution_target(&GateExecutionContext {
                hostname: "lab.local",
                job_task_env: None,
                local_flag: false,
                local_env: None,
                remote_backends: &remotes,
                dirty_files: &clean,
            }),
            GateExecutionTarget::RemoteOffload {
                backends: remotes.clone(),
            }
        );

        // 3. RefuseDirtyOnWorkstation on lab with dirty tree and no --local.
        assert_eq!(
            resolve_gate_execution_target(&GateExecutionContext {
                hostname: "lab",
                job_task_env: None,
                local_flag: false,
                local_env: None,
                remote_backends: &remotes,
                dirty_files: &dirty,
            }),
            GateExecutionTarget::RefuseDirtyOnWorkstation {
                dirty_count: 2,
                backends: remotes.clone(),
            }
        );

        // 4a. LocalWorkstationCapped via explicit --local flag.
        assert_eq!(
            resolve_gate_execution_target(&GateExecutionContext {
                hostname: "lab",
                job_task_env: None,
                local_flag: true,
                local_env: None,
                remote_backends: &remotes,
                dirty_files: &dirty,
            }),
            GateExecutionTarget::LocalWorkstationCapped {
                default_max_workers: WORKSTATION_DEFAULT_MAX_WORKERS,
            }
        );

        // 4b. LocalWorkstationCapped via FLEET_GATE_LOCAL=1.
        assert_eq!(
            resolve_gate_execution_target(&GateExecutionContext {
                hostname: "lab",
                job_task_env: None,
                local_flag: false,
                local_env: Some("1"),
                remote_backends: &remotes,
                dirty_files: &dirty,
            }),
            GateExecutionTarget::LocalWorkstationCapped {
                default_max_workers: WORKSTATION_DEFAULT_MAX_WORKERS,
            }
        );

        // 4c. LocalWorkstationCapped on lab when no remote backends are configured.
        assert_eq!(
            resolve_gate_execution_target(&GateExecutionContext {
                hostname: "lab",
                job_task_env: None,
                local_flag: false,
                local_env: None,
                remote_backends: &[],
                dirty_files: &clean,
            }),
            GateExecutionTarget::LocalWorkstationCapped {
                default_max_workers: WORKSTATION_DEFAULT_MAX_WORKERS,
            }
        );
    }

    #[test]
    fn resolve_gate_workers_caps_workstation_unless_explicitly_overridden() {
        let sandbox = GateExecutionTarget::InsideFleetSandbox;
        assert_eq!(resolve_gate_workers(&sandbox, None, None, 16), 12);
        assert_eq!(resolve_gate_workers(&sandbox, None, Some(6), 16), 6);
        assert_eq!(resolve_gate_workers(&sandbox, Some(4), Some(6), 16), 4);

        let capped = GateExecutionTarget::LocalWorkstationCapped {
            default_max_workers: WORKSTATION_DEFAULT_MAX_WORKERS,
        };
        assert_eq!(resolve_gate_workers(&capped, None, None, 16), 2);
        assert_eq!(resolve_gate_workers(&capped, None, Some(8), 16), 2);
        assert_eq!(resolve_gate_workers(&capped, Some(5), Some(8), 16), 5);
    }

    #[test]
    fn enabled_remote_backends_filters_local_and_disabled() {
        use crate::config::{BackendConfig, SandboxProviderKind};

        let make_backend = |ssh: Option<&str>, enabled: bool| BackendConfig {
            provider: SandboxProviderKind::Microsandbox,
            role: None,
            cpus: 8,
            memory_mb: 16_384,
            max_jobs: None,
            host_reserve_mb: 2_048,
            ssh: ssh.map(str::to_owned),
            capabilities: Vec::new(),
            enabled,
            temp_warn_c: None,
            temp_crit_c: None,
        };

        let mut map = BTreeMap::new();
        map.insert("lab".to_owned(), make_backend(None, true));
        map.insert("mini1".to_owned(), make_backend(Some("mini1"), true));
        map.insert("mini2".to_owned(), make_backend(Some("mini2"), false));
        map.insert("spark".to_owned(), make_backend(Some("  "), true));

        assert_eq!(enabled_remote_backends(&map), vec!["mini1".to_owned()]);
    }

    #[test]
    fn compute_remote_offload_resources_scales_by_selected_checks() -> Result<(), GateConfigError> {
        let fast_py = GateConfig::from_toml(
            r#"
[check.py-unit]
tier = "land"
run = "python3 -m unittest"
cost_hint_s = 5
"#,
        )?
        .resolve_checks()?;
        assert_eq!(
            compute_remote_offload_resources(&fast_py),
            GateOffloadResources {
                cpus: 2,
                memory_mb: 2048,
            }
        );

        let standard = GateConfig::from_toml(
            r#"
presets = ["python-ruff"]
"#,
        )?
        .resolve_checks()?;
        assert_eq!(
            compute_remote_offload_resources(&standard),
            GateOffloadResources {
                cpus: 4,
                memory_mb: 4096,
            }
        );

        let heavy_rust = GateConfig::from_toml(
            r#"
presets = ["rust-workspace"]
"#,
        )?
        .resolve_checks()?;
        assert_eq!(
            compute_remote_offload_resources(&heavy_rust),
            GateOffloadResources {
                cpus: 6,
                memory_mb: 6144,
            }
        );

        let large_suite = GateConfig::from_toml(
            r#"
presets = ["rust-workspace", "python-ruff", "sim-check"]
"#,
        )?
        .resolve_checks()?;
        assert_eq!(
            compute_remote_offload_resources(&large_suite),
            GateOffloadResources {
                cpus: 8,
                memory_mb: 8192,
            }
        );

        let explicit_override = GateConfig::from_toml(
            r#"
[check.custom-big]
tier = "land"
run = "true"
cost_hint_s = 3
cpus = 6
memory_mb = 12288
"#,
        )?
        .resolve_checks()?;
        assert_eq!(
            compute_remote_offload_resources(&explicit_override),
            GateOffloadResources {
                cpus: 6,
                memory_mb: 12288,
            }
        );
        Ok(())
    }

    #[test]
    fn build_remote_offload_args_forwards_flags_and_preserves_json() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let args = build_remote_offload_args(&GateOffloadCommandSpec {
            repo: "/repo/path",
            config_rel: "checks.toml",
            tier_raw: "pre-submit",
            base: "origin/main",
            git_base_sha: Some(sha),
            run_all: true,
            output: GateOutputMode::Json,
            workers_opt: Some(4),
            cache_dir_opt: Some("/tmp/gate-cache"),
            cpus: 2,
            memory_mb: 2048,
        });
        assert_eq!(
            args,
            vec![
                "job",
                "run",
                "--git-mirror",
                "/repo/path",
                "--rev",
                "HEAD",
                "--git-base",
                sha,
                "--cpus",
                "2",
                "--memory-mb",
                "2048",
                "--",
                "fleet",
                "gate",
                "run",
                "--local",
                "--repo",
                ".",
                "--config",
                "checks.toml",
                "--tier",
                "pre-submit",
                "--base",
                sha,
                "--all",
                "--json",
                "--workers",
                "4",
                "--cache-dir",
                "/tmp/gate-cache",
            ]
        );
    }
}
