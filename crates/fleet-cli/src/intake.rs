#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use fleet_core::config::FleetConfig;
use fleet_core::resident_llm::detect_resident_llm;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commands::load_config_or_default;

const CONFIDENCE_THRESHOLD: f64 = 0.70;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutionMode {
    PlanOnly,
    Execute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LlmPolicy {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Human,
    Json,
}

#[derive(Debug, Clone)]
pub(crate) struct IntakeOpts {
    pub(crate) text: String,
    pub(crate) execution: ExecutionMode,
    pub(crate) confirm_space: Option<String>,
    pub(crate) folder: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) llm: LlmPolicy,
    pub(crate) output: OutputMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntakeStatus {
    Routed,
    Created,
    Planned,
    #[allow(dead_code)]
    NeedsConfirm,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntakeAction {
    AppendExisting,
    CreateSpace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RouterSource {
    ResidentLlm,
    CloudFast,
    HeuristicFallback,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct IntakeAlternative {
    pub(crate) action: IntakeAction,
    pub(crate) space_id: Option<String>,
    pub(crate) space_name: String,
    pub(crate) folder: String,
    pub(crate) confidence: f64,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct IntakeDecision {
    pub(crate) status: IntakeStatus,
    pub(crate) action: IntakeAction,
    pub(crate) space_id: Option<String>,
    pub(crate) space_name: String,
    pub(crate) folder: String,
    pub(crate) lead_terminal: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) confidence: f64,
    pub(crate) reason: String,
    pub(crate) router_source: RouterSource,
    pub(crate) alternatives: Vec<IntakeAlternative>,
    pub(crate) undo_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OpenSpace {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) folder: String,
    pub(crate) lead_terminal: Option<String>,
    pub(crate) terminal_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoCatalogEntry {
    pub(crate) name: String,
    pub(crate) path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BotExclusions {
    pub(crate) space_ids: BTreeSet<String>,
    pub(crate) names: BTreeSet<String>,
}

impl BotExclusions {
    pub(crate) fn is_bot_space(&self, id: &str, name: &str) -> bool {
        let id = id.trim();
        if !id.is_empty() && self.space_ids.contains(id) {
            return true;
        }
        let lower = name.trim().to_ascii_lowercase();
        !lower.is_empty() && self.names.contains(&lower)
    }

    pub(crate) fn is_bot_ref(&self, token: &str) -> bool {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.space_ids.contains(trimmed) || self.names.contains(&trimmed.to_ascii_lowercase())
    }

    fn merge(&mut self, other: Self) {
        self.space_ids.extend(other.space_ids);
        self.names.extend(other.names);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IntakeContext {
    pub(crate) spaces: Vec<OpenSpace>,
    pub(crate) repos: Vec<RepoCatalogEntry>,
    pub(crate) bot_exclusions: BotExclusions,
    pub(crate) default_folder: String,
    pub(crate) enforce_fs_exists: bool,
}

impl IntakeContext {
    fn eligible_spaces(&self) -> Vec<&OpenSpace> {
        self.spaces
            .iter()
            .filter(|sp| !self.bot_exclusions.is_bot_space(&sp.id, &sp.name))
            .collect()
    }

    fn allowed_folders(&self) -> BTreeSet<&str> {
        let mut set = BTreeSet::new();
        set.insert(self.default_folder.as_str());
        for repo in &self.repos {
            set.insert(repo.path.as_str());
        }
        for sp in self.eligible_spaces() {
            if !sp.folder.is_empty() {
                set.insert(sp.folder.as_str());
            }
        }
        set
    }

    fn is_valid_catalog_folder(&self, candidate: &str) -> bool {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return false;
        }
        let in_catalog = self.allowed_folders().contains(trimmed);
        if !in_catalog {
            return false;
        }
        if self.enforce_fs_exists {
            Path::new(trimmed).is_dir()
        } else {
            true
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RawRouterProposal {
    action: IntakeAction,
    #[serde(default)]
    space_id: Option<String>,
    #[serde(default)]
    space_name: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default)]
    reason: Option<String>,
}

trait IntakeRouterBackend {
    fn route(&self, text: &str, ctx: &IntakeContext) -> Option<(RawRouterProposal, RouterSource)>;
}

trait IntakeExecutor {
    fn send_to_lead(&self, terminal: &str, text: &str) -> Result<()>;
    fn create_space(&self, folder: &str, name: &str) -> Result<String>;
    fn spawn_lead(
        &self,
        space_id: &str,
        folder: &str,
        client: Option<&str>,
        prompt: &str,
    ) -> Result<Option<String>>;
}

struct LiveRouterBackend<'a> {
    cfg: &'a FleetConfig,
}

impl IntakeRouterBackend for LiveRouterBackend<'_> {
    fn route(&self, text: &str, ctx: &IntakeContext) -> Option<(RawRouterProposal, RouterSource)> {
        // 1. Zero-delay local resident LLM plugin (<1ms disk check, zero SSH).
        if let Some(local) = detect_resident_llm(&self.cfg.resident_llm)
            && let Some(proposal) =
                query_openai_compatible(&local.endpoint, local.model.as_deref(), None, text, ctx)
        {
            return Some((proposal, RouterSource::ResidentLlm));
        }

        // 2. Fastest configured cheap non-thinking cloud model.
        if let Some(proposal) = query_fast_cloud_model(text, ctx) {
            return Some((proposal, RouterSource::CloudFast));
        }

        None
    }
}

struct NoopRouterBackend;

impl IntakeRouterBackend for NoopRouterBackend {
    fn route(
        &self,
        _text: &str,
        _ctx: &IntakeContext,
    ) -> Option<(RawRouterProposal, RouterSource)> {
        None
    }
}

struct LiveExecutor;

impl IntakeExecutor for LiveExecutor {
    fn send_to_lead(&self, terminal: &str, text: &str) -> Result<()> {
        let out = Command::new("hc")
            .args(["send", terminal, text])
            .output()
            .with_context(|| format!("failed to invoke hc send {terminal}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("hc send {terminal} failed: {}", stderr.trim());
        }
        Ok(())
    }

    fn create_space(&self, folder: &str, name: &str) -> Result<String> {
        let payload = serde_json::json!({
            "folder": folder,
            "focus": false,
            "name": name,
        });
        let out = Command::new("herdr-app")
            .args(["do", "space.new", &payload.to_string()])
            .output()
            .context("failed to invoke herdr-app do space.new")?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            bail!(
                "herdr-app do space.new failed (exit {}): {}",
                out.status.code().unwrap_or(-1),
                if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                }
            );
        }
        let parsed: Value = serde_json::from_str(&stdout).with_context(|| {
            format!(
                "herdr-app do space.new returned invalid JSON: {}",
                stdout.trim()
            )
        })?;
        if let Some(err) = parsed.get("error").and_then(Value::as_str) {
            bail!("herdr-app space.new error: {err}");
        }
        if let Some(id) = extract_space_new_id(&parsed) {
            return Ok(id);
        }

        // Re-read `herdr-app ls` to resolve the newly created space ID by name/folder.
        let spaces = list_all_open_spaces();
        if let Some(found) = spaces
            .iter()
            .rev()
            .find(|s| s.name == name && s.folder == folder)
            .or_else(|| spaces.iter().rev().find(|s| s.name == name))
        {
            return Ok(found.id.clone());
        }
        bail!("herdr-app space.new succeeded but returned no space id")
    }

    fn spawn_lead(
        &self,
        space_id: &str,
        folder: &str,
        client: Option<&str>,
        prompt: &str,
    ) -> Result<Option<String>> {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fleet"));
        let mut cmd = Command::new(exe);
        cmd.args([
            "spawn",
            "--name",
            "lead",
            "--lead",
            "--space",
            space_id,
            "--cwd",
            folder,
            "--no-parent",
            "--allow-owner",
            "--task",
            prompt,
            "--json",
        ]);
        if let Some(c) = client.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.args(["--client", c]);
        }
        let out = cmd
            .output()
            .context("failed to invoke fleet spawn for lead")?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            bail!(
                "fleet spawn lead failed: {}",
                if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                }
            );
        }
        let parsed: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
        let term = parsed
            .get("session")
            .and_then(|s| s.get("id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        Ok(term)
    }
}

pub(crate) fn cmd_intake(opts: &IntakeOpts) -> Result<()> {
    let cfg = load_config_or_default();
    let ctx = gather_live_context();
    let executor = LiveExecutor;

    let decision = match opts.llm {
        LlmPolicy::Enabled => {
            let router = LiveRouterBackend { cfg: &cfg };
            run_intake(opts, &ctx, &router, &executor)
        }
        LlmPolicy::Disabled => {
            let router = NoopRouterBackend;
            run_intake(opts, &ctx, &router, &executor)
        }
    };

    match opts.output {
        OutputMode::Json => {
            println!("{}", serde_json::to_string_pretty(&decision)?);
        }
        OutputMode::Human => {
            println!(
                "status={:?} action={:?} space={} folder={} confidence={:.2} source={:?}",
                decision.status,
                decision.action,
                decision.space_name,
                decision.folder,
                decision.confidence,
                decision.router_source
            );
            println!("reason: {}", decision.reason);
            if let Some(lead) = &decision.lead_terminal {
                println!("lead_terminal: {lead}");
            }
            if let Some(undo) = &decision.undo_hint {
                println!("undo_hint: {undo}");
            }
            if !decision.alternatives.is_empty() {
                println!("alternatives:");
                for alt in &decision.alternatives {
                    println!(
                        "  - {:?} space={} folder={} ({:.2}): {}",
                        alt.action, alt.space_name, alt.folder, alt.confidence, alt.reason
                    );
                }
            }
        }
    }

    if decision.status == IntakeStatus::Error {
        bail!("{}", decision.reason);
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn run_intake(
    opts: &IntakeOpts,
    ctx: &IntakeContext,
    router: &dyn IntakeRouterBackend,
    executor: &dyn IntakeExecutor,
) -> IntakeDecision {
    let text = opts.text.trim();
    if text.is_empty() {
        return error_decision(
            ctx,
            opts.client.clone(),
            "intake --text must not be empty",
            RouterSource::HeuristicFallback,
        );
    }

    // Explicit --folder validation: must exist on disk (or in catalog when fs checks disabled).
    let explicit_folder = if let Some(raw) = opts.folder.as_deref().map(str::trim)
        && !raw.is_empty()
    {
        let expanded = expand_tilde_str(raw);
        let valid = if ctx.enforce_fs_exists {
            Path::new(&expanded).is_dir()
        } else {
            ctx.is_valid_catalog_folder(&expanded)
        };
        if !valid {
            return error_decision(
                ctx,
                opts.client.clone(),
                &format!(
                    "explicit --folder does not exist or is not a valid directory: {expanded}"
                ),
                RouterSource::HeuristicFallback,
            );
        }
        Some(expanded)
    } else {
        None
    };

    // Always compute heuristic ranking so we have deterministic top-2 alternatives and fallback.
    let (heuristic_primary, alternatives) = heuristic_route(text, ctx, explicit_folder.as_deref());

    // Handle explicit --confirm-space override first.
    let mut plan = if let Some(confirm) = opts.confirm_space.as_deref().map(str::trim)
        && !confirm.is_empty()
    {
        if confirm.eq_ignore_ascii_case("new") {
            let folder = explicit_folder
                .clone()
                .unwrap_or_else(|| ctx.default_folder.clone());
            let space_name = derive_space_name(text, &folder);
            IntakeDecision {
                status: IntakeStatus::Planned,
                action: IntakeAction::CreateSpace,
                space_id: None,
                space_name,
                folder,
                lead_terminal: None,
                client: opts.client.clone(),
                confidence: 1.0,
                reason: "explicit --confirm-space new override".to_owned(),
                router_source: RouterSource::HeuristicFallback,
                alternatives: alternatives.clone(),
                undo_hint: None,
            }
        } else if ctx.bot_exclusions.is_bot_ref(confirm) {
            return error_decision(
                ctx,
                opts.client.clone(),
                &format!(
                    "--confirm-space '{confirm}' targets a bot space; voice dispatch does not route to bots"
                ),
                RouterSource::HeuristicFallback,
            );
        } else if let Some(sp) = ctx
            .eligible_spaces()
            .into_iter()
            .find(|s| s.id == confirm || s.name.eq_ignore_ascii_case(confirm))
        {
            IntakeDecision {
                status: IntakeStatus::Planned,
                action: IntakeAction::AppendExisting,
                space_id: Some(sp.id.clone()),
                space_name: sp.name.clone(),
                folder: validate_folder(&sp.folder, ctx),
                lead_terminal: sp.lead_terminal.clone(),
                client: opts.client.clone(),
                confidence: 1.0,
                reason: format!("explicit --confirm-space matched open space '{}'", sp.name),
                router_source: RouterSource::HeuristicFallback,
                alternatives: alternatives.clone(),
                undo_hint: None,
            }
        } else {
            return error_decision(
                ctx,
                opts.client.clone(),
                &format!("--confirm-space '{confirm}' does not match any live open Herdr space"),
                RouterSource::HeuristicFallback,
            );
        }
    } else if opts.llm == LlmPolicy::Enabled
        && let Some((proposal, source)) = router.route(text, ctx)
    {
        apply_guardrails_to_proposal(
            proposal,
            source,
            text,
            ctx,
            explicit_folder.as_deref(),
            opts.client.clone(),
            alternatives.clone(),
        )
    } else {
        IntakeDecision {
            client: opts.client.clone(),
            alternatives: alternatives.clone(),
            ..heuristic_primary
        }
    };

    // Unconfirmed weak open-space matches fall back to creating a new space in
    // default_folder (or explicit --folder) rather than stopping for confirmation.
    let confirmed = opts
        .confirm_space
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if !confirmed
        && plan.action == IntakeAction::AppendExisting
        && plan.confidence < CONFIDENCE_THRESHOLD
    {
        let fallback_folder = explicit_folder
            .clone()
            .unwrap_or_else(|| ctx.default_folder.clone());
        let weak_alt = IntakeAlternative {
            action: IntakeAction::AppendExisting,
            space_id: plan.space_id.clone(),
            space_name: plan.space_name.clone(),
            folder: plan.folder.clone(),
            confidence: plan.confidence,
            reason: plan.reason.clone(),
        };
        let mut fallback_alts = vec![weak_alt];
        for alt in &plan.alternatives {
            if fallback_alts.len() >= 2 {
                break;
            }
            if alt.space_id != plan.space_id {
                fallback_alts.push(alt.clone());
            }
        }
        plan.action = IntakeAction::CreateSpace;
        plan.space_id = None;
        plan.space_name = derive_space_name(text, &fallback_folder);
        plan.folder = fallback_folder;
        plan.lead_terminal = None;
        plan.reason = format!(
            "{} (open-space confidence {:.2} < {:.2}; defaulting to new space in default folder)",
            plan.reason, plan.confidence, CONFIDENCE_THRESHOLD
        );
        plan.alternatives = fallback_alts;
    }

    if let Some(ref forced_folder) = explicit_folder {
        plan.folder.clone_from(forced_folder);
    }

    if opts.execution == ExecutionMode::PlanOnly {
        plan.status = IntakeStatus::Planned;
        plan.undo_hint = None;
        return plan;
    }

    execute_plan(plan, text, ctx, executor)
}

fn execute_plan(
    mut plan: IntakeDecision,
    text: &str,
    ctx: &IntakeContext,
    executor: &dyn IntakeExecutor,
) -> IntakeDecision {
    match plan.action {
        IntakeAction::AppendExisting => {
            let Some(space_id) = plan.space_id.clone() else {
                plan.status = IntakeStatus::Error;
                "append_existing requires a validated live space_id".clone_into(&mut plan.reason);
                return plan;
            };
            if ctx.bot_exclusions.is_bot_ref(&space_id)
                || !ctx.eligible_spaces().iter().any(|s| s.id == space_id)
            {
                plan.status = IntakeStatus::Error;
                plan.reason = format!("space_id '{space_id}' is not an eligible open Herdr space");
                return plan;
            }
            if let Some(ref lead) = plan.lead_terminal {
                match executor.send_to_lead(lead, text) {
                    Ok(()) => {
                        plan.status = IntakeStatus::Routed;
                        plan.undo_hint = Some(format!("hc inspect {lead}"));
                        plan
                    }
                    Err(err) => {
                        plan.status = IntakeStatus::Error;
                        plan.reason = format!("failed to send to lead {lead}: {err}");
                        plan
                    }
                }
            } else {
                let prompt = build_lead_prompt(text);
                match executor.spawn_lead(&space_id, &plan.folder, plan.client.as_deref(), &prompt)
                {
                    Ok(term) => {
                        plan.status = IntakeStatus::Routed;
                        plan.lead_terminal.clone_from(&term);
                        plan.undo_hint = term.map(|t| format!("fleet close {t}"));
                        plan
                    }
                    Err(err) => {
                        plan.status = IntakeStatus::Error;
                        plan.reason = format!("failed to spawn lead in space {space_id}: {err}");
                        plan
                    }
                }
            }
        }
        IntakeAction::CreateSpace => {
            let new_space_id = match executor.create_space(&plan.folder, &plan.space_name) {
                Ok(id) => id,
                Err(err) => {
                    plan.status = IntakeStatus::Error;
                    plan.reason = format!("failed to create Herdr space: {err}");
                    return plan;
                }
            };
            let prompt = build_lead_prompt(text);
            match executor.spawn_lead(&new_space_id, &plan.folder, plan.client.as_deref(), &prompt)
            {
                Ok(term) => {
                    plan.status = IntakeStatus::Created;
                    plan.space_id = Some(new_space_id.clone());
                    plan.lead_terminal = term;
                    plan.undo_hint = Some(format!(
                        "herdr-app do space.close '{{\"id\":\"{new_space_id}\",\"confirmed\":true}}'"
                    ));
                    plan
                }
                Err(err) => {
                    plan.status = IntakeStatus::Error;
                    plan.space_id = Some(new_space_id);
                    plan.reason = format!("space created, but failed to spawn lead: {err}");
                    plan
                }
            }
        }
    }
}

fn build_lead_prompt(user_text: &str) -> String {
    format!(
        "Load the herdr-lead skill and act as the lead for this space. Handle the user's request:\n\n{user_text}"
    )
}

fn apply_guardrails_to_proposal(
    proposal: RawRouterProposal,
    source: RouterSource,
    text: &str,
    ctx: &IntakeContext,
    explicit_folder: Option<&str>,
    client: Option<String>,
    alternatives: Vec<IntakeAlternative>,
) -> IntakeDecision {
    let raw_conf = proposal.confidence.unwrap_or(0.5).clamp(0.0, 1.0);
    let reason = proposal
        .reason
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "routed by System-1 model".to_owned());

    match proposal.action {
        IntakeAction::AppendExisting => {
            let matched = proposal.space_id.as_deref().and_then(|sid| {
                ctx.eligible_spaces()
                    .into_iter()
                    .find(|s| s.id == sid || s.name.eq_ignore_ascii_case(sid))
            });
            if let Some(sp) = matched {
                let folder = explicit_folder
                    .map_or_else(|| validate_folder(&sp.folder, ctx), ToOwned::to_owned);
                IntakeDecision {
                    status: IntakeStatus::Planned,
                    action: IntakeAction::AppendExisting,
                    space_id: Some(sp.id.clone()),
                    space_name: sp.name.clone(),
                    folder,
                    lead_terminal: sp.lead_terminal.clone(),
                    client,
                    confidence: raw_conf,
                    reason,
                    router_source: source,
                    alternatives,
                    undo_hint: None,
                }
            } else {
                // Router invented an invalid or bot space_id: downgrade safely to
                // create_space in default_folder (or explicit --folder).
                let folder =
                    explicit_folder.map_or_else(|| ctx.default_folder.clone(), ToOwned::to_owned);
                let space_name = proposal
                    .space_name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| derive_space_name(text, &folder));
                IntakeDecision {
                    status: IntakeStatus::Planned,
                    action: IntakeAction::CreateSpace,
                    space_id: None,
                    space_name,
                    folder,
                    lead_terminal: None,
                    client,
                    confidence: raw_conf.min(0.55),
                    reason: format!(
                        "{reason} (router space_id was not in live open spaces; downgraded to create_space)"
                    ),
                    router_source: source,
                    alternatives,
                    undo_hint: None,
                }
            }
        }
        IntakeAction::CreateSpace => {
            // Always create new spaces in default_folder (~/Work) unless --folder was
            // explicitly passed; never trust LLM-guessed repo subfolders.
            let folder =
                explicit_folder.map_or_else(|| ctx.default_folder.clone(), ToOwned::to_owned);
            let space_name = proposal
                .space_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| derive_space_name(text, &folder));
            IntakeDecision {
                status: IntakeStatus::Planned,
                action: IntakeAction::CreateSpace,
                space_id: None,
                space_name,
                folder,
                lead_terminal: None,
                client,
                confidence: raw_conf,
                reason,
                router_source: source,
                alternatives,
                undo_hint: None,
            }
        }
    }
}

fn validate_folder(candidate: &str, ctx: &IntakeContext) -> String {
    let trimmed = candidate.trim();
    if ctx.is_valid_catalog_folder(trimmed) {
        return trimmed.to_owned();
    }
    ctx.default_folder.clone()
}

fn error_decision(
    ctx: &IntakeContext,
    client: Option<String>,
    reason: &str,
    source: RouterSource,
) -> IntakeDecision {
    IntakeDecision {
        status: IntakeStatus::Error,
        action: IntakeAction::CreateSpace,
        space_id: None,
        space_name: String::new(),
        folder: ctx.default_folder.clone(),
        lead_terminal: None,
        client,
        confidence: 0.0,
        reason: reason.to_owned(),
        router_source: source,
        alternatives: Vec::new(),
        undo_hint: None,
    }
}

fn heuristic_route(
    text: &str,
    ctx: &IntakeContext,
    explicit_folder: Option<&str>,
) -> (IntakeDecision, Vec<IntakeAlternative>) {
    let tokens = tokenize(text);
    let lower_text = text.to_ascii_lowercase();

    let mut candidates: Vec<IntakeAlternative> = Vec::new();

    for sp in ctx.eligible_spaces() {
        let score = score_space(&lower_text, &tokens, sp, &ctx.default_folder);
        if score > 0.0 {
            candidates.push(IntakeAlternative {
                action: IntakeAction::AppendExisting,
                space_id: Some(sp.id.clone()),
                space_name: sp.name.clone(),
                folder: validate_folder(&sp.folder, ctx),
                confidence: score,
                reason: format!("matched open space '{}'", sp.name),
            });
        }
    }

    candidates.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.space_name.cmp(&b.space_name))
    });

    if let Some(best) = candidates
        .first()
        .filter(|c| c.confidence >= CONFIDENCE_THRESHOLD)
        .cloned()
    {
        let lead_terminal = best.space_id.as_deref().and_then(|sid| {
            ctx.spaces
                .iter()
                .find(|s| s.id == sid)
                .and_then(|s| s.lead_terminal.clone())
        });
        let alts: Vec<IntakeAlternative> = candidates.into_iter().skip(1).take(2).collect();
        let primary = IntakeDecision {
            status: IntakeStatus::Planned,
            action: best.action,
            space_id: best.space_id,
            space_name: best.space_name,
            folder: explicit_folder
                .map(ToOwned::to_owned)
                .unwrap_or(best.folder),
            lead_terminal,
            client: None,
            confidence: best.confidence,
            reason: best.reason,
            router_source: RouterSource::HeuristicFallback,
            alternatives: alts.clone(),
            undo_hint: None,
        };
        return (primary, alts);
    }

    let alts: Vec<IntakeAlternative> = candidates.into_iter().take(2).collect();
    let folder = explicit_folder.map_or_else(|| ctx.default_folder.clone(), ToOwned::to_owned);
    let primary = IntakeDecision {
        status: IntakeStatus::Planned,
        action: IntakeAction::CreateSpace,
        space_id: None,
        space_name: derive_space_name(text, &folder),
        folder,
        lead_terminal: None,
        client: None,
        confidence: 0.40,
        reason: "no strong open space match; defaulting to new space in default folder".to_owned(),
        router_source: RouterSource::HeuristicFallback,
        alternatives: alts.clone(),
        undo_hint: None,
    };
    (primary, alts)
}

fn score_space(
    lower_text: &str,
    tokens: &BTreeSet<String>,
    sp: &OpenSpace,
    default_folder: &str,
) -> f64 {
    let mut score = 0.0_f64;
    let name_lower = sp.name.to_ascii_lowercase();
    let default_base = Path::new(default_folder)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_generic_container = sp.folder == default_folder && name_lower == default_base;

    if !is_generic_container {
        if name_lower.len() >= 2 && contains_word(lower_text, &name_lower) {
            score += 0.65;
        } else {
            let name_tokens = tokenize(&sp.name);
            let overlap = overlap_ratio(&name_tokens, tokens);
            if name_tokens.len() >= 2 && (overlap - 1.0).abs() < f64::EPSILON {
                score += 0.65;
            } else if overlap > 0.0 {
                score += 0.45 * overlap;
            }
        }
    }

    if sp.folder != default_folder {
        let folder_base = Path::new(&sp.folder)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let folder_tokens = tokenize(&folder_base);
        let folder_full_match = (folder_base.len() >= 3 && contains_word(lower_text, &folder_base))
            || (folder_tokens.len() >= 2
                && (overlap_ratio(&folder_tokens, tokens) - 1.0).abs() < f64::EPSILON);
        if folder_full_match {
            score = score.max(0.55) + 0.15;
        }
    }

    if score > 0.0 && sp.lead_terminal.is_some() {
        score += 0.10;
    }
    score.min(0.95)
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let nbytes = needle.as_bytes();
    if nbytes.len() > bytes.len() {
        return false;
    }
    for idx in 0..=bytes.len() - nbytes.len() {
        if &bytes[idx..idx + nbytes.len()] == nbytes {
            let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            let right_idx = idx + nbytes.len();
            let right_ok = right_idx == bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

fn overlap_ratio(target: &BTreeSet<String>, query: &BTreeSet<String>) -> f64 {
    if target.is_empty() || query.is_empty() {
        return 0.0;
    }
    let hits = target.intersection(query).count();
    #[allow(clippy::cast_precision_loss)]
    {
        (hits as f64) / (target.len() as f64)
    }
}

fn tokenize(raw: &str) -> BTreeSet<String> {
    const STOPWORDS: &[&str] = &[
        "the", "and", "for", "with", "from", "that", "this", "into", "onto", "fix", "check",
        "update", "run", "make", "add", "new", "our", "all",
    ];
    raw.split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 2 && !STOPWORDS.contains(&w.as_str()))
        .collect()
}

fn derive_space_name(text: &str, folder: &str) -> String {
    let base = Path::new(folder)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("work");
    let words: Vec<String> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 2)
        .take(3)
        .collect();
    if words.is_empty() {
        base.to_ascii_lowercase()
    } else {
        let joined = words.join("-");
        if joined.len() > 32 {
            joined[..32].trim_end_matches('-').to_owned()
        } else {
            joined
        }
    }
}

fn parse_bot_state_json(raw: &str) -> BotExclusions {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return BotExclusions::default();
    };
    let mut exclusions = BotExclusions::default();
    if let Some(arr) = val.get("bot_space_ids").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                exclusions.space_ids.insert(id.to_owned());
            }
        }
    }
    if let Some(arr) = val.get("bot_names").and_then(Value::as_array) {
        for item in arr {
            if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                exclusions.names.insert(name.to_ascii_lowercase());
            }
        }
    }
    if let Some(bots) = val.get("bots").and_then(Value::as_object) {
        for (name, entry) in bots {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                exclusions.names.insert(trimmed.to_ascii_lowercase());
            }
            if let Some(id) = entry
                .get("space_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                exclusions.space_ids.insert(id.to_owned());
            }
        }
    }
    exclusions
}

fn gather_bot_exclusions(home: &str) -> BotExclusions {
    let mut exclusions = BotExclusions::default();

    let state_path = std::env::var("HERDR_BOTS_STATE")
        .or_else(|_| std::env::var("HM_BOTS_STATE"))
        .map_or_else(
            |_| PathBuf::from(home).join(".local/share/herdr-bots/state.json"),
            PathBuf::from,
        );
    if let Ok(raw) = std::fs::read_to_string(&state_path) {
        exclusions.merge(parse_bot_state_json(&raw));
    }

    let cfg_dir = std::env::var("HERDR_BOTS_CONFIG_DIR").map_or_else(
        |_| PathBuf::from(home).join(".config/herdr-bots"),
        PathBuf::from,
    );
    if let Ok(entries) = std::fs::read_dir(&cfg_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(parsed) = toml::from_str::<toml::Value>(&raw)
                && let Some(name) = parsed
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                exclusions.names.insert(name.to_ascii_lowercase());
                continue;
            }
            if let Some(stem) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                exclusions.names.insert(stem.to_ascii_lowercase());
            }
        }
    }

    exclusions
}

fn gather_live_context() -> IntakeContext {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    let work_dir = PathBuf::from(&home).join("Work");
    let default_folder = if work_dir.is_dir() {
        work_dir.to_string_lossy().into_owned()
    } else {
        home.clone()
    };

    let bot_exclusions = gather_bot_exclusions(&home);
    let spaces = gather_open_spaces(&bot_exclusions);
    let repos = gather_repo_catalog(&home);

    IntakeContext {
        spaces,
        repos,
        bot_exclusions,
        default_folder,
        enforce_fs_exists: true,
    }
}

fn gather_open_spaces(exclusions: &BotExclusions) -> Vec<OpenSpace> {
    list_all_open_spaces()
        .into_iter()
        .filter(|sp| !exclusions.is_bot_space(&sp.id, &sp.name))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TerminalLeadRank {
    Child = 0,
    RootNoParent = 1,
    ExplicitLead = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveTerminalMeta {
    parent: Option<String>,
    role: Option<String>,
    lead_space: Option<String>,
    has_inline_labels: bool,
}

fn extract_space_new_id(parsed: &Value) -> Option<String> {
    parsed
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("space").and_then(Value::as_str))
        .or_else(|| {
            parsed
                .get("space")
                .and_then(|s| s.get("id"))
                .and_then(Value::as_str)
        })
        .or_else(|| parsed.get("space_id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn classify_terminal_lead_rank(meta: &LiveTerminalMeta, space_id: &str) -> TerminalLeadRank {
    let explicit_role = meta
        .role
        .as_deref()
        .map(str::trim)
        .is_some_and(|r| matches!(r, "lead" | "coordinator"));
    let explicit_space_lead = meta
        .lead_space
        .as_deref()
        .map(str::trim)
        .is_some_and(|sp| !sp.is_empty() && sp == space_id);
    if explicit_role || explicit_space_lead {
        return TerminalLeadRank::ExplicitLead;
    }
    let has_parent = meta
        .parent
        .as_deref()
        .map(str::trim)
        .is_some_and(|p| !p.is_empty());
    if has_parent {
        TerminalLeadRank::Child
    } else {
        TerminalLeadRank::RootNoParent
    }
}

fn select_space_lead_terminal(
    space_id: &str,
    space_terms: &[String],
    live_terminals: &BTreeMap<String, LiveTerminalMeta>,
) -> Option<String> {
    let mut best: Option<(TerminalLeadRank, &str)> = None;
    for addr in space_terms {
        let Some(meta) = live_terminals.get(addr.as_str()) else {
            continue;
        };
        let rank = classify_terminal_lead_rank(meta, space_id);
        let replace = match best {
            None => true,
            Some((best_rank, _)) => rank > best_rank,
        };
        if replace {
            best = Some((rank, addr.as_str()));
        }
    }
    best.map(|(_, addr)| addr.to_owned())
}

fn fetch_terminal_lead_labels(addr: &str) -> (Option<String>, Option<String>) {
    let Ok(out) = Command::new("hc").args(["get", addr, "--json"]).output() else {
        return (None, None);
    };
    if !out.status.success() {
        return (None, None);
    }
    let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) else {
        return (None, None);
    };
    let labels = val.get("labels");
    let role = labels
        .and_then(|l| l.get("herdr.role"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let lead_space = labels
        .and_then(|l| l.get("herdr.lead.space"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    (role, lead_space)
}

fn collect_live_terminals() -> BTreeMap<String, LiveTerminalMeta> {
    let mut live_terminals: BTreeMap<String, LiveTerminalMeta> = BTreeMap::new();
    let Ok(hc_out) = Command::new("hc").args(["ls", "--json"]).output() else {
        return live_terminals;
    };
    if !hc_out.status.success() {
        return live_terminals;
    }
    let Ok(hc_json) = serde_json::from_slice::<Value>(&hc_out.stdout) else {
        return live_terminals;
    };
    let Some(terms) = hc_json.get("terminals").and_then(Value::as_array) else {
        return live_terminals;
    };
    for t in terms {
        let state = t.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "live" {
            continue;
        }
        if let Some(addr) = t.get("address").and_then(Value::as_str) {
            let parent = t
                .get("parent")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let labels = t.get("labels");
            let role = labels
                .and_then(|l| l.get("herdr.role"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let lead_space = labels
                .and_then(|l| l.get("herdr.lead.space"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            live_terminals.insert(
                addr.to_owned(),
                LiveTerminalMeta {
                    parent,
                    role,
                    lead_space,
                    has_inline_labels: labels.is_some(),
                },
            );
        }
    }
    live_terminals
}

fn list_all_open_spaces() -> Vec<OpenSpace> {
    let app_ls = Command::new("herdr-app").arg("ls").output().ok();
    let Some(app_out) = app_ls.filter(|o| o.status.success()) else {
        return Vec::new();
    };
    let Ok(app_json) = serde_json::from_slice::<Value>(&app_out.stdout) else {
        return Vec::new();
    };
    let Some(spaces_arr) = app_json.get("spaces").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut live_terminals = collect_live_terminals();

    let mut out = Vec::new();
    for sp in spaces_arr {
        let Some(id) = sp.get("id").and_then(Value::as_str) else {
            continue;
        };
        let name = sp
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned();
        let folder = sp
            .get("folder")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let mut space_terms = Vec::new();
        if let Some(tabs) = sp.get("tabs").and_then(Value::as_array) {
            for tab in tabs {
                if let Some(terms) = tab.get("terminals").and_then(Value::as_array) {
                    for term in terms {
                        if let Some(addr) = term.get("terminal").and_then(Value::as_str) {
                            space_terms.push(addr.to_owned());
                        }
                    }
                }
            }
        }

        let live_in_space: Vec<&str> = space_terms
            .iter()
            .filter(|addr| live_terminals.contains_key(addr.as_str()))
            .map(String::as_str)
            .collect();
        if live_in_space.len() > 1 {
            for addr in live_in_space {
                if let Some(meta) = live_terminals.get_mut(addr)
                    && !meta.has_inline_labels
                {
                    let (role, lead_space) = fetch_terminal_lead_labels(addr);
                    meta.role = role;
                    meta.lead_space = lead_space;
                    meta.has_inline_labels = true;
                }
            }
        }

        let lead_terminal = select_space_lead_terminal(id, &space_terms, &live_terminals);

        out.push(OpenSpace {
            id: id.to_owned(),
            name,
            folder,
            lead_terminal,
            terminal_count: space_terms.len(),
        });
    }
    out
}

fn gather_repo_catalog(home: &str) -> Vec<RepoCatalogEntry> {
    let mut by_path: BTreeMap<String, String> = BTreeMap::new();

    // 1. Scan ~/Work and ~/Work/z directories.
    for rel in ["Work", "Work/z"] {
        let root = PathBuf::from(home).join(rel);
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                by_path.insert(path.to_string_lossy().into_owned(), name.to_owned());
            }
        }
    }

    // 2. Parse ~/.config/land/repos.toml.
    let land_repos = PathBuf::from(home).join(".config/land/repos.toml");
    if let Ok(raw) = std::fs::read_to_string(&land_repos)
        && let Ok(parsed) = toml::from_str::<toml::Value>(&raw)
        && let Some(arr) = parsed.get("repos").and_then(toml::Value::as_array)
    {
        for item in arr {
            let Some(repo_path) = item.get("repo_path").and_then(toml::Value::as_str) else {
                continue;
            };
            let expanded = expand_tilde_str(repo_path);
            if !Path::new(&expanded).is_dir() {
                continue;
            }
            let name = item
                .get("name")
                .and_then(toml::Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| {
                    Path::new(&expanded)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| expanded.clone());
            by_path.insert(expanded, name);
        }
    }

    by_path
        .into_iter()
        .map(|(path, name)| RepoCatalogEntry { name, path })
        .collect()
}

fn build_routing_prompt(text: &str, ctx: &IntakeContext) -> String {
    let eligible = ctx.eligible_spaces();
    let spaces_json = serde_json::to_string(&eligible).unwrap_or_else(|_| "[]".to_owned());
    format!(
        "You are a fast System-1 router. Return ONLY valid JSON with keys: \
         action (\"append_existing\" or \"create_space\"), space_id (string or null), \
         space_name (string), folder (string: matched open space folder or default_folder), \
         confidence (0.0 to 1.0), reason (short string). \
         Never invent a folder path or space_id not in the provided lists. \
         Never route to bots; use \"append_existing\" only when an open space clearly matches \
         the request's topic or project, otherwise choose \"create_space\" in default_folder.\n\
         default_folder: {}\n\
         open_spaces: {}\n\
         user_request: {}",
        ctx.default_folder, spaces_json, text
    )
}

fn query_openai_compatible(
    base_url: &str,
    model: Option<&str>,
    api_key: Option<&str>,
    text: &str,
    ctx: &IntakeContext,
) -> Option<RawRouterProposal> {
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let prompt = build_routing_prompt(text, ctx);
    let body = serde_json::json!({
        "model": model.unwrap_or("default"),
        "temperature": 0.0,
        "max_tokens": 300,
        "messages": [
            {"role": "system", "content": "Output strict JSON only. No markdown fences."},
            {"role": "user", "content": prompt}
        ]
    });

    let mut cmd = Command::new("curl");
    cmd.args([
        "--silent",
        "--show-error",
        "--max-time",
        "8",
        "-H",
        "Content-Type: application/json",
    ]);
    if let Some(key) = api_key {
        cmd.args(["-H", &format!("Authorization: Bearer {key}")]);
    }
    cmd.args(["-d", &body.to_string(), &url]);

    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let resp: Value = serde_json::from_slice(&out.stdout).ok()?;
    let content = resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)?;
    parse_proposal_json(content)
}

fn query_fast_cloud_model(text: &str, ctx: &IntakeContext) -> Option<RawRouterProposal> {
    if let Ok(key) = std::env::var("GEMINI_API_KEY")
        && !key.trim().is_empty()
    {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent?key={}",
            key.trim()
        );
        let prompt = build_routing_prompt(text, ctx);
        let body = serde_json::json!({
            "contents": [{"parts": [{"text": prompt}]}],
            "generationConfig": {
                "temperature": 0.0,
                "maxOutputTokens": 300,
                "responseMimeType": "application/json",
                "thinkingConfig": {"thinkingBudget": 0}
            }
        });
        let out = Command::new("curl")
            .args([
                "--silent",
                "--show-error",
                "--max-time",
                "8",
                "-H",
                "Content-Type: application/json",
                "-d",
                &body.to_string(),
                &url,
            ])
            .output()
            .ok()?;
        if out.status.success()
            && let Ok(resp) = serde_json::from_slice::<Value>(&out.stdout)
            && let Some(content) = resp
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("content"))
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
                .and_then(|parts| parts.first())
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
            && let Some(parsed) = parse_proposal_json(content)
        {
            return Some(parsed);
        }
    }

    if let Ok(key) = std::env::var("OPENAI_API_KEY")
        && !key.trim().is_empty()
    {
        return query_openai_compatible(
            "https://api.openai.com/v1",
            Some("gpt-4o-mini"),
            Some(key.trim()),
            text,
            ctx,
        );
    }

    None
}

fn parse_proposal_json(raw: &str) -> Option<RawRouterProposal> {
    let trimmed = raw.trim();
    let cleaned = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map_or(trimmed, |s| {
            s.trim().strip_suffix("```").unwrap_or(s).trim()
        });
    if let Ok(p) = serde_json::from_str::<RawRouterProposal>(cleaned) {
        return Some(p);
    }
    let start = cleaned.find('{')?;
    let end = cleaned.rfind('}')?;
    serde_json::from_str::<RawRouterProposal>(&cleaned[start..=end]).ok()
}

fn expand_tilde_str(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
        return PathBuf::from(home)
            .join(rest)
            .to_string_lossy()
            .into_owned();
    }
    if raw == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    }
    raw.to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct StaticRouter {
        response: Option<(RawRouterProposal, RouterSource)>,
    }

    impl IntakeRouterBackend for StaticRouter {
        fn route(
            &self,
            _text: &str,
            _ctx: &IntakeContext,
        ) -> Option<(RawRouterProposal, RouterSource)> {
            self.response.clone()
        }
    }

    #[derive(Default)]
    struct RecordingExecutor {
        sent: Mutex<Vec<(String, String)>>,
        created: Mutex<Vec<(String, String)>>,
        spawned: Mutex<Vec<(String, String, String)>>,
    }

    impl IntakeExecutor for RecordingExecutor {
        fn send_to_lead(&self, terminal: &str, text: &str) -> Result<()> {
            if let Ok(mut g) = self.sent.lock() {
                g.push((terminal.to_owned(), text.to_owned()));
            }
            Ok(())
        }

        fn create_space(&self, folder: &str, name: &str) -> Result<String> {
            if let Ok(mut g) = self.created.lock() {
                g.push((folder.to_owned(), name.to_owned()));
            }
            Ok("sp-created-1".to_owned())
        }

        fn spawn_lead(
            &self,
            space_id: &str,
            folder: &str,
            _client: Option<&str>,
            prompt: &str,
        ) -> Result<Option<String>> {
            if let Ok(mut g) = self.spawned.lock() {
                g.push((space_id.to_owned(), folder.to_owned(), prompt.to_owned()));
            }
            Ok(Some("t9lead".to_owned()))
        }
    }

    fn fixture_context() -> IntakeContext {
        IntakeContext {
            spaces: vec![
                OpenSpace {
                    id: "sp-platform".to_owned(),
                    name: "ops-sre".to_owned(),
                    folder: "/home/example/Work/z/platform".to_owned(),
                    lead_terminal: Some("t6bm".to_owned()),
                    terminal_count: 1,
                },
                OpenSpace {
                    id: "sp-fleet".to_owned(),
                    name: "fleet".to_owned(),
                    folder: "/home/example/Work/fleet".to_owned(),
                    lead_terminal: Some("t6d0".to_owned()),
                    terminal_count: 4,
                },
            ],
            repos: vec![
                RepoCatalogEntry {
                    name: "platform".to_owned(),
                    path: "/home/example/Work/z/platform".to_owned(),
                },
                RepoCatalogEntry {
                    name: "fleet".to_owned(),
                    path: "/home/example/Work/fleet".to_owned(),
                },
                RepoCatalogEntry {
                    name: "design".to_owned(),
                    path: "/home/example/Work/design".to_owned(),
                },
            ],
            bot_exclusions: BotExclusions::default(),
            default_folder: "/home/example/Work".to_owned(),
            enforce_fs_exists: false,
        }
    }

    #[test]
    fn append_existing_routes_to_live_lead_when_executed() {
        let ctx = fixture_context();
        let exec = RecordingExecutor::default();
        let router = NoopRouterBackend;
        let opts = IntakeOpts {
            text: "check fleet scheduler health".to_owned(),
            execution: ExecutionMode::Execute,
            confirm_space: None,
            folder: None,
            client: None,
            llm: LlmPolicy::Disabled,
            output: OutputMode::Json,
        };
        let dec = run_intake(&opts, &ctx, &router, &exec);
        assert_eq!(dec.status, IntakeStatus::Routed);
        assert_eq!(dec.action, IntakeAction::AppendExisting);
        assert_eq!(dec.space_id.as_deref(), Some("sp-fleet"));
        assert_eq!(dec.lead_terminal.as_deref(), Some("t6d0"));
        assert_eq!(dec.router_source, RouterSource::HeuristicFallback);
        let sent = exec.sent.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            sent,
            vec![("t6d0".to_owned(), "check fleet scheduler health".to_owned())]
        );
    }

    #[test]
    fn create_space_creates_and_spawns_lead_preserving_exact_request() {
        let ctx = fixture_context();
        let exec = RecordingExecutor::default();
        let router = StaticRouter {
            response: Some((
                RawRouterProposal {
                    action: IntakeAction::CreateSpace,
                    space_id: None,
                    space_name: Some("design-audit".to_owned()),
                    folder: Some("/home/example/Work/design".to_owned()),
                    confidence: Some(0.92),
                    reason: Some("matches design repo".to_owned()),
                },
                RouterSource::ResidentLlm,
            )),
        };
        let opts = IntakeOpts {
            text: "audit design landing page layout".to_owned(),
            execution: ExecutionMode::Execute,
            confirm_space: None,
            folder: None,
            client: Some("agy".to_owned()),
            llm: LlmPolicy::Enabled,
            output: OutputMode::Json,
        };
        let dec = run_intake(&opts, &ctx, &router, &exec);
        assert_eq!(dec.status, IntakeStatus::Created);
        assert_eq!(dec.action, IntakeAction::CreateSpace);
        assert_eq!(dec.folder, "/home/example/Work");
        assert_eq!(dec.space_id.as_deref(), Some("sp-created-1"));
        assert_eq!(dec.lead_terminal.as_deref(), Some("t9lead"));
        assert_eq!(dec.router_source, RouterSource::ResidentLlm);
        let created = exec.created.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            created,
            vec![("/home/example/Work".to_owned(), "design-audit".to_owned())]
        );
        let spawned = exec.spawned.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].1, "/home/example/Work");
        assert!(spawned[0].2.contains("herdr-lead"));
        assert!(spawned[0].2.contains("audit design landing page layout"));
    }

    #[test]
    fn low_confidence_llm_proposals_create_in_default_folder_without_confirm() {
        let ctx = fixture_context();

        // 1. Low-confidence CreateSpace with guessed repo folder still creates in default_folder.
        let exec = RecordingExecutor::default();
        let create_router = StaticRouter {
            response: Some((
                RawRouterProposal {
                    action: IntakeAction::CreateSpace,
                    space_id: None,
                    space_name: Some("misc".to_owned()),
                    folder: Some("/home/example/Work/design".to_owned()),
                    confidence: Some(0.45),
                    reason: Some("ambiguous request".to_owned()),
                },
                RouterSource::CloudFast,
            )),
        };
        let opts = IntakeOpts {
            text: "investigate fleet and platform latency".to_owned(),
            execution: ExecutionMode::Execute,
            confirm_space: None,
            folder: None,
            client: None,
            llm: LlmPolicy::Enabled,
            output: OutputMode::Json,
        };
        let dec = run_intake(&opts, &ctx, &create_router, &exec);
        assert_eq!(dec.status, IntakeStatus::Created);
        assert_eq!(dec.action, IntakeAction::CreateSpace);
        assert_eq!(dec.folder, "/home/example/Work");
        assert!(exec.sent.lock().is_ok_and(|g| g.is_empty()));
        assert_eq!(exec.created.lock().map_or(0, |g| g.len()), 1);

        // 2. Low-confidence AppendExisting (< 0.70) falls back to CreateSpace in default_folder.
        let exec2 = RecordingExecutor::default();
        let append_router = StaticRouter {
            response: Some((
                RawRouterProposal {
                    action: IntakeAction::AppendExisting,
                    space_id: Some("sp-fleet".to_owned()),
                    space_name: Some("fleet".to_owned()),
                    folder: Some("/home/example/Work/fleet".to_owned()),
                    confidence: Some(0.55),
                    reason: Some("weak overlap with fleet".to_owned()),
                },
                RouterSource::CloudFast,
            )),
        };
        let dec2 = run_intake(&opts, &ctx, &append_router, &exec2);
        assert_eq!(dec2.status, IntakeStatus::Created);
        assert_eq!(dec2.action, IntakeAction::CreateSpace);
        assert_eq!(dec2.folder, "/home/example/Work");
        assert_eq!(dec2.space_id.as_deref(), Some("sp-created-1"));
        assert!(exec2.sent.lock().is_ok_and(|g| g.is_empty()));
    }

    #[test]
    fn llm_folder_is_ignored_for_create_space_and_explicit_folder_is_validated() {
        let ctx = fixture_context();
        let exec = RecordingExecutor::default();
        let router = StaticRouter {
            response: Some((
                RawRouterProposal {
                    action: IntakeAction::CreateSpace,
                    space_id: None,
                    space_name: Some("hallucinated".to_owned()),
                    folder: Some("/nonexistent/invented/path".to_owned()),
                    confidence: Some(0.95),
                    reason: Some("guessed path".to_owned()),
                },
                RouterSource::CloudFast,
            )),
        };

        // Plan mode: guessed/invented folder always uses default_folder.
        let plan = run_intake(
            &IntakeOpts {
                text: "do something new".to_owned(),
                execution: ExecutionMode::PlanOnly,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Enabled,
                output: OutputMode::Json,
            },
            &ctx,
            &router,
            &exec,
        );
        assert_eq!(plan.status, IntakeStatus::Planned);
        assert_eq!(plan.action, IntakeAction::CreateSpace);
        assert_eq!(plan.folder, "/home/example/Work");

        // Execute mode: creates immediately in default_folder, never NeedsConfirm.
        let created = run_intake(
            &IntakeOpts {
                text: "do something new".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Enabled,
                output: OutputMode::Json,
            },
            &ctx,
            &router,
            &exec,
        );
        assert_eq!(created.status, IntakeStatus::Created);
        assert_eq!(created.folder, "/home/example/Work");

        // Explicit valid --folder overrides default_folder.
        let explicit_exec = RecordingExecutor::default();
        let forced = run_intake(
            &IntakeOpts {
                text: "do something in design".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: None,
                folder: Some("/home/example/Work/design".to_owned()),
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &explicit_exec,
        );
        assert_eq!(forced.status, IntakeStatus::Created);
        assert_eq!(forced.folder, "/home/example/Work/design");

        // Explicit --folder that doesn't exist MUST error.
        let err = run_intake(
            &IntakeOpts {
                text: "do something".to_owned(),
                execution: ExecutionMode::PlanOnly,
                confirm_space: None,
                folder: Some("/does/not/exist".to_owned()),
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &exec,
        );
        assert_eq!(err.status, IntakeStatus::Error);
    }

    fn bot_fixture_context() -> IntakeContext {
        let bot_state = r#"{
            "bots": {
                "triage-bot": {"space_id": "sp-bot-triage"},
                "ops-bot": {"space_id": "sp-bot-ops"}
            },
            "bot_space_ids": ["sp-bot-triage", "sp-bot-ops"],
            "bot_names": ["triage-bot", "ops-bot", "librarian"]
        }"#;
        let exclusions = parse_bot_state_json(bot_state);
        assert!(exclusions.is_bot_space("sp-bot-triage", "triage-bot"));
        assert!(exclusions.is_bot_space("sp-unknown", "LIBRARIAN"));
        assert!(!exclusions.is_bot_space("sp-user", "storefront-work"));

        IntakeContext {
            spaces: vec![
                OpenSpace {
                    id: "sp-bot-triage".to_owned(),
                    name: "triage-bot".to_owned(),
                    folder: "/home/example/Work/z/storefront".to_owned(),
                    lead_terminal: Some("t6qp".to_owned()),
                    terminal_count: 1,
                },
                OpenSpace {
                    id: "sp-bot-ops".to_owned(),
                    name: "ops-bot".to_owned(),
                    folder: "/home/example/Work/z/storefront".to_owned(),
                    lead_terminal: Some("t6s0".to_owned()),
                    terminal_count: 1,
                },
                OpenSpace {
                    id: "sp-work".to_owned(),
                    name: "Work".to_owned(),
                    folder: "/home/example/Work".to_owned(),
                    lead_terminal: Some("t6s1".to_owned()),
                    terminal_count: 1,
                },
            ],
            repos: vec![
                RepoCatalogEntry {
                    name: "storefront".to_owned(),
                    path: "/home/example/Work/z/storefront".to_owned(),
                },
                RepoCatalogEntry {
                    name: "herdr-mobile".to_owned(),
                    path: "/home/example/Work/herdr-mobile".to_owned(),
                },
            ],
            bot_exclusions: exclusions,
            default_folder: "/home/example/Work".to_owned(),
            enforce_fs_exists: false,
        }
    }

    #[test]
    fn bot_spaces_are_never_routed_even_when_sharing_repo_folder() {
        let ctx = bot_fixture_context();

        // 1. Heuristic routing creates a new space in default_folder instead of appending to bot spaces.
        let exec = RecordingExecutor::default();
        let dec = run_intake(
            &IntakeOpts {
                text: "check storefront checkout issue".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &exec,
        );
        assert_eq!(dec.status, IntakeStatus::Created);
        assert_eq!(dec.action, IntakeAction::CreateSpace);
        assert_eq!(dec.folder, "/home/example/Work");
        assert!(exec.sent.lock().is_ok_and(|g| g.is_empty()));
        assert!(
            dec.alternatives.iter().all(|a| {
                !matches!(a.space_id.as_deref(), Some("sp-bot-triage" | "sp-bot-ops"))
            })
        );

        // 2. Even if an LLM proposes a bot space_id, guardrails downgrade to CreateSpace in default_folder and never send to a bot.
        let llm_exec = RecordingExecutor::default();
        let bot_router = StaticRouter {
            response: Some((
                RawRouterProposal {
                    action: IntakeAction::AppendExisting,
                    space_id: Some("sp-bot-ops".to_owned()),
                    space_name: Some("ops-bot".to_owned()),
                    folder: Some("/home/example/Work/z/storefront".to_owned()),
                    confidence: Some(0.95),
                    reason: Some("matched storefront".to_owned()),
                },
                RouterSource::ResidentLlm,
            )),
        };
        let llm_dec = run_intake(
            &IntakeOpts {
                text: "check storefront alerts".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Enabled,
                output: OutputMode::Json,
            },
            &ctx,
            &bot_router,
            &llm_exec,
        );
        assert_eq!(llm_dec.status, IntakeStatus::Created);
        assert_eq!(llm_dec.action, IntakeAction::CreateSpace);
        assert_eq!(llm_dec.folder, "/home/example/Work");
        assert_eq!(llm_dec.space_id.as_deref(), Some("sp-created-1"));
        assert!(llm_exec.sent.lock().is_ok_and(|g| g.is_empty()));

        // 3. Explicit --confirm-space against a bot space errors cleanly.
        let err = run_intake(
            &IntakeOpts {
                text: "check storefront alerts".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: Some("sp-bot-ops".to_owned()),
                folder: None,
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &llm_exec,
        );
        assert_eq!(err.status, IntakeStatus::Error);
        assert!(err.reason.contains("bot"));

        // 4. Routing prompt never leaks bot spaces or repo subfolder catalog to the LLM.
        let prompt = build_routing_prompt("check storefront", &ctx);
        assert!(!prompt.contains("sp-bot-triage"));
        assert!(!prompt.contains("sp-bot-ops"));
        assert!(!prompt.contains("repos:"));
    }

    #[test]
    fn new_requests_always_default_to_work_folder_instead_of_repo_guessing() {
        let mut ctx = bot_fixture_context();
        ctx.repos.push(RepoCatalogEntry {
            name: "agent_config".to_owned(),
            path: "/home/example/Work/agent_config".to_owned(),
        });

        // Exact regression: "kick off a review agent" must NOT match `agent_config` or ask for confirmation.
        let review_exec = RecordingExecutor::default();
        let review = run_intake(
            &IntakeOpts {
                text: "G2 score update: kick off a review agent".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &review_exec,
        );
        assert_eq!(review.status, IntakeStatus::Created);
        assert_eq!(review.action, IntakeAction::CreateSpace);
        assert_eq!(review.folder, "/home/example/Work");
        assert!(review_exec.sent.lock().is_ok_and(|g| g.is_empty()));

        // Mentioning a repo name without an open space still starts in default_folder.
        let mobile_exec = RecordingExecutor::default();
        let mobile = run_intake(
            &IntakeOpts {
                text: "fix reconnect in herdr mobile".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &mobile_exec,
        );
        assert_eq!(mobile.status, IntakeStatus::Created);
        assert_eq!(mobile.action, IntakeAction::CreateSpace);
        assert_eq!(mobile.folder, "/home/example/Work");

        // Generic "Work" space is not matched; plans CreateSpace in default_folder.
        let work_exec = RecordingExecutor::default();
        let work_dec = run_intake(
            &IntakeOpts {
                text: "work on storefront metrics".to_owned(),
                execution: ExecutionMode::PlanOnly,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &work_exec,
        );
        assert_eq!(work_dec.status, IntakeStatus::Planned);
        assert_eq!(work_dec.action, IntakeAction::CreateSpace);
        assert_eq!(work_dec.folder, "/home/example/Work");
    }

    #[test]
    fn weak_open_space_overlap_creates_in_default_folder_instead_of_confirm_or_misroute() {
        let ctx = fixture_context();
        let exec = RecordingExecutor::default();
        // Partial overlap with open space "ops-sre" (only "ops" matches -> score < 0.70).
        let dec = run_intake(
            &IntakeOpts {
                text: "review ops dashboard copy".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: None,
                folder: None,
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &exec,
        );
        assert_eq!(dec.status, IntakeStatus::Created);
        assert_eq!(dec.action, IntakeAction::CreateSpace);
        assert_eq!(dec.folder, "/home/example/Work");
        assert!(exec.sent.lock().is_ok_and(|g| g.is_empty()));
        assert_eq!(exec.created.lock().map_or(0, |g| g.len()), 1);

        // Explicit --confirm-space new also uses default_folder even when an open space matches.
        let confirm_exec = RecordingExecutor::default();
        let confirmed_new = run_intake(
            &IntakeOpts {
                text: "check fleet scheduler health".to_owned(),
                execution: ExecutionMode::Execute,
                confirm_space: Some("new".to_owned()),
                folder: None,
                client: None,
                llm: LlmPolicy::Disabled,
                output: OutputMode::Json,
            },
            &ctx,
            &NoopRouterBackend,
            &confirm_exec,
        );
        assert_eq!(confirmed_new.status, IntakeStatus::Created);
        assert_eq!(confirmed_new.action, IntakeAction::CreateSpace);
        assert_eq!(confirmed_new.folder, "/home/example/Work");
    }

    #[test]
    fn select_space_lead_terminal_prefers_explicit_lead_over_root_shell_and_child() {
        let mut live = BTreeMap::new();
        live.insert(
            "t-shell".to_owned(),
            LiveTerminalMeta {
                parent: None,
                role: None,
                lead_space: None,
                has_inline_labels: true,
            },
        );
        live.insert(
            "t-worker".to_owned(),
            LiveTerminalMeta {
                parent: Some("t-lead".to_owned()),
                role: None,
                lead_space: None,
                has_inline_labels: true,
            },
        );
        live.insert(
            "t-lead".to_owned(),
            LiveTerminalMeta {
                parent: None,
                role: Some("lead".to_owned()),
                lead_space: Some("sp-1".to_owned()),
                has_inline_labels: true,
            },
        );

        let order = vec![
            "t-dead".to_owned(),
            "t-shell".to_owned(),
            "t-worker".to_owned(),
            "t-lead".to_owned(),
        ];
        assert_eq!(
            select_space_lead_terminal("sp-1", &order, &live).as_deref(),
            Some("t-lead")
        );

        // `herdr.lead.space == space_id` also classifies as ExplicitLead even without `herdr.role`.
        let mut by_space_label = BTreeMap::new();
        by_space_label.insert(
            "t-shell".to_owned(),
            LiveTerminalMeta {
                parent: None,
                role: None,
                lead_space: None,
                has_inline_labels: true,
            },
        );
        by_space_label.insert(
            "t-space-lead".to_owned(),
            LiveTerminalMeta {
                parent: Some("t-old".to_owned()),
                role: None,
                lead_space: Some("sp-1".to_owned()),
                has_inline_labels: true,
            },
        );
        assert_eq!(
            select_space_lead_terminal(
                "sp-1",
                &["t-shell".to_owned(), "t-space-lead".to_owned()],
                &by_space_label
            )
            .as_deref(),
            Some("t-space-lead")
        );

        // Without an explicit lead, RootNoParent beats Child; Child is chosen if no root exists.
        live.remove("t-lead");
        assert_eq!(
            select_space_lead_terminal("sp-1", &order, &live).as_deref(),
            Some("t-shell")
        );
        live.remove("t-shell");
        assert_eq!(
            select_space_lead_terminal("sp-1", &order, &live).as_deref(),
            Some("t-worker")
        );
    }

    #[test]
    fn extract_space_new_id_accepts_flat_space_string_and_nested_variants() {
        assert_eq!(
            extract_space_new_id(&serde_json::json!({"space": "sp-abc"})).as_deref(),
            Some("sp-abc")
        );
        assert_eq!(
            extract_space_new_id(&serde_json::json!({"space": {"id": "sp-nested"}})).as_deref(),
            Some("sp-nested")
        );
        assert_eq!(
            extract_space_new_id(&serde_json::json!({"id": "sp-id"})).as_deref(),
            Some("sp-id")
        );
        assert_eq!(
            extract_space_new_id(&serde_json::json!({"space_id": "sp-legacy"})).as_deref(),
            Some("sp-legacy")
        );
        assert_eq!(extract_space_new_id(&serde_json::json!({"ok": true})), None);
    }
}
