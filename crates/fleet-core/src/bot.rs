//! Pure domain types, closed state machines, and deterministic helpers for managed Herdr bots.
//!
//! Zero I/O, zero subprocess calls, zero personal paths or prompts. All side effects live behind
//! port traits in `fleet-adapters::bot` and orchestration in `fleet-dispatch::bot`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const DEFAULT_RESET_IDLE_AT: &str = "04:00 America/Chicago";
pub const MAX_RECENT_LINES: usize = 10;

/// Default agent command when a bot TOML omits `agent`.
pub fn default_bot_agent() -> Vec<String> {
    vec![
        "antigravity".to_owned(),
        "--model".to_owned(),
        "gemini-4-neon-medium".to_owned(),
    ]
}

/// Notification policy configured in a bot TOML file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotifyPolicy {
    #[default]
    OnlyIfActionable,
    OnOutcome,
    Always,
}

impl NotifyPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnlyIfActionable => "only_if_actionable",
            Self::OnOutcome => "on_outcome",
            Self::Always => "always",
        }
    }
}

/// Closed outcome recorded for a bot run in `state.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotOutcome {
    Quiet,
    Notify,
    #[serde(alias = "failed")]
    Error,
}

impl BotOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Notify => "notify",
            Self::Error => "error",
        }
    }
}

/// Observed terminal agent status inside a bot's workspace tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotTerminalStatus {
    Working,
    Blocked,
    Idle,
    Done,
    #[default]
    None,
}

impl BotTerminalStatus {
    pub fn parse_opt(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("working") => Self::Working,
            Some("blocked" | "error") => Self::Blocked,
            Some("idle") => Self::Idle,
            Some("done") => Self::Done,
            _ => Self::None,
        }
    }

    pub const fn is_busy(self) -> bool {
        match self {
            Self::Working | Self::Blocked => true,
            Self::Idle | Self::Done | Self::None => false,
        }
    }

    pub const fn is_present(self) -> bool {
        match self {
            Self::Working | Self::Blocked | Self::Idle | Self::Done => true,
            Self::None => false,
        }
    }
}

/// Explicit closed lifecycle state of a bot's workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BotSessionState {
    Absent,
    Empty,
    LeadDead,
    LeadIdle,
    Working,
    Blocked,
}

impl BotSessionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "ABSENT",
            Self::Empty => "EMPTY",
            Self::LeadDead => "LEAD_DEAD",
            Self::LeadIdle => "LEAD_IDLE",
            Self::Working => "WORKING",
            Self::Blocked => "BLOCKED",
        }
    }
}

/// Explicit action chosen when opening or ensuring a bot workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OpenAction {
    CreateSpaceWithLead,
    CreateSpaceEmpty,
    StartLeadTab,
    ReplaceDeadLeadTab,
    FocusSpace,
    ReuseSpace,
}

impl OpenAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CreateSpaceWithLead => "CREATE_SPACE_WITH_LEAD",
            Self::CreateSpaceEmpty => "CREATE_SPACE_EMPTY",
            Self::StartLeadTab => "START_LEAD_TAB",
            Self::ReplaceDeadLeadTab => "REPLACE_DEAD_LEAD_TAB",
            Self::FocusSpace => "FOCUS_SPACE",
            Self::ReuseSpace => "REUSE_SPACE",
        }
    }
}

/// Explicit action chosen when resetting/rotating a bot Lead tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ResetAction {
    NoopBusy,
    NoopAbsent,
    RotateLeadTab,
    CloseIdleLead,
}

impl ResetAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoopBusy => "NOOP_BUSY",
            Self::NoopAbsent => "NOOP_ABSENT",
            Self::RotateLeadTab => "ROTATE_LEAD_TAB",
            Self::CloseIdleLead => "CLOSE_IDLE_LEAD",
        }
    }
}

/// Pre-gate trigger eligibility verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerPrecheck {
    Proceed,
    SkippedPaused,
    SkippedCooldown,
    SkippedAlreadyRunning,
}

/// Closed verdict from executing a trigger's optional gate command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    NoGate,
    Proceed { output: String, fingerprint: String },
    SilentExit3,
    Failed { exit_code: i32, summary: String },
}

/// Explicit decision for a trigger invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerDecision {
    SkippedPaused,
    SkippedCooldown,
    SkippedAlreadyRunning,
    GateSilent,
    GateFailed {
        exit_code: i32,
        summary: String,
    },
    GateUnchanged {
        fingerprint: String,
    },
    DryRun {
        prompt: String,
    },
    QueueIntoBusy {
        terminal: String,
        prompt: String,
        fingerprint: String,
    },
    LaunchTab {
        space_id: Option<String>,
        prompt: String,
        replace_tabs: Vec<String>,
        fingerprint: String,
    },
}

/// Pure observation of one terminal inside a bot space tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BotTerminalView {
    pub terminal: Option<String>,
    pub app: Option<String>,
    pub status: BotTerminalStatus,
}

impl BotTerminalView {
    pub fn is_live_agent(&self) -> bool {
        self.app.as_deref().is_some_and(|a| !a.trim().is_empty()) || self.status.is_present()
    }
}

/// Pure observation of one tab inside a bot space.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BotTabView {
    pub id: String,
    pub name: String,
    pub terminals: Vec<BotTerminalView>,
}

/// Pure observation of a bot's workspace.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BotSpaceView {
    pub id: String,
    pub name: String,
    pub tabs: Vec<BotTabView>,
}

/// Trigger definition inside a bot TOML file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BotTriggerConfig {
    pub id: String,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub gate: Option<String>,
    #[serde(default)]
    pub cooldown_min: u32,
    #[serde(default)]
    pub max_per_day: u32,
    #[serde(default)]
    pub dedup_gate_hours: f64,
    #[serde(default)]
    pub prompt: String,
}

/// Trigger summary exposed in `status --json` and `fleet snapshot --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotTriggerSummary {
    pub id: String,
    pub schedule: String,
    pub gate: String,
    pub prompt: String,
}

impl From<&BotTriggerConfig> for BotTriggerSummary {
    fn from(t: &BotTriggerConfig) -> Self {
        Self {
            id: t.id.clone(),
            schedule: t.schedule.clone().unwrap_or_default(),
            gate: t.gate.clone().unwrap_or_default(),
            prompt: t.prompt.clone(),
        }
    }
}

/// Raw on-disk TOML representation of `<config_root>/<name>.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawBotToml {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub warm: bool,
    #[serde(default)]
    pub agent: Option<Vec<String>>,
    #[serde(default)]
    pub reset_idle_at: Option<String>,
    #[serde(default)]
    pub notify_policy: Option<NotifyPolicy>,
    #[serde(default)]
    pub role_file: Option<String>,
    #[serde(default)]
    pub triggers: Vec<BotTriggerConfig>,
}

/// Resolved bot configuration loaded from `<config_root>/<name>.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BotConfig {
    pub name: String,
    pub path: String,
    pub cwd: String,
    pub warm: bool,
    pub agent: Vec<String>,
    pub reset_idle_at: String,
    pub notify_policy: NotifyPolicy,
    pub role_file: String,
    pub triggers: Vec<BotTriggerConfig>,
}

/// Recorded gate fingerprint for deduplicating repeated identical alerts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateFingerprintEntry {
    pub hash: String,
    pub at: String,
}

/// Persisted runtime state for one bot in `~/.local/share/herdr-bots/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct BotStateEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    #[serde(default)]
    pub unread: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub last_run_at: Option<String>,
    #[serde(default)]
    pub last_outcome: Option<BotOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_at: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_trigger_at: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_gate_fp: BTreeMap<String, GateFingerprintEntry>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Top-level `~/.local/share/herdr-bots/state.json` schema.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BotStateFile {
    #[serde(default)]
    pub bots: BTreeMap<String, BotStateEntry>,
    #[serde(default)]
    pub bot_space_ids: Vec<String>,
    #[serde(default)]
    pub bot_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
}

impl BotStateFile {
    /// Recomputes `order`, `bot_names`, `bot_space_ids`, and `updated_at` before saving.
    pub fn normalize(&mut self, configs: Option<&[BotConfig]>, now_iso: &str) {
        if let Some(cfgs) = configs {
            let names: Vec<String> = cfgs.iter().map(|c| c.name.clone()).collect();
            let name_set: BTreeSet<&str> = names.iter().map(String::as_str).collect();
            let mut order: Vec<String> = self
                .order
                .iter()
                .filter(|n| name_set.contains(n.as_str()))
                .cloned()
                .collect();
            for n in &names {
                if !order.contains(n) {
                    order.push(n.clone());
                }
            }
            self.order.clone_from(&order);
            self.bot_names = order;
        }
        let mut space_ids = Vec::new();
        for entry in self.bots.values() {
            if let Some(sid) = entry.space_id.as_deref()
                && !sid.is_empty()
                && !space_ids.iter().any(|s| s == sid)
            {
                space_ids.push(sid.to_owned());
            }
        }
        self.bot_space_ids = space_ids;
        self.updated_at = Some(now_iso.to_owned());
    }
}

/// Bot snapshot entry emitted in `fleet snapshot --json` (compatible with both
/// `herdr-mobile`'s `FleetSnapshotBotAdapter` and `dotfiles` `bots/main.js` `parseBotState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotSnapshotEntry {
    pub name: String,
    pub space_id: Option<String>,
    pub unread: bool,
    pub paused: bool,
    pub summary: String,
    pub last_run_at: Option<String>,
    pub last_outcome: Option<BotOutcome>,
    pub last_report: Option<String>,
    pub triggers: Vec<BotTriggerSummary>,
}

/// Config summary flattened into `BotStatusItem` for `fleet bot status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotStatusConfigSummary {
    pub cwd: String,
    pub warm: bool,
    pub agent: Vec<String>,
    pub notify_policy: NotifyPolicy,
}

/// Full per-bot status record returned by `fleet bot status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotStatusItem {
    #[serde(flatten)]
    pub snapshot: BotSnapshotEntry,
    #[serde(flatten)]
    pub config: BotStatusConfigSummary,
}

/// Top-level JSON output of `fleet bot status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotStatusOutput {
    pub bots: Vec<BotStatusItem>,
    pub bot_space_ids: Vec<String>,
    pub bot_names: Vec<String>,
}

/// One generated `systemd --user` service + timer pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdTimerUnit {
    pub unit_name: String,
    pub service_body: String,
    pub timer_body: String,
}

/// Classify a bot's workspace into an explicit closed lifecycle state.
pub fn observe_space_state(space: Option<&BotSpaceView>) -> BotSessionState {
    let Some(sp) = space else {
        return BotSessionState::Absent;
    };
    if sp.tabs.is_empty() {
        return BotSessionState::Empty;
    }
    let mut has_live_agent = false;
    let mut has_working = false;
    let mut has_blocked = false;
    for tab in &sp.tabs {
        for term in &tab.terminals {
            if term.is_live_agent() {
                has_live_agent = true;
                match term.status {
                    BotTerminalStatus::Working => has_working = true,
                    BotTerminalStatus::Blocked => has_blocked = true,
                    BotTerminalStatus::Idle | BotTerminalStatus::Done | BotTerminalStatus::None => {
                    }
                }
            }
        }
    }
    if has_working {
        BotSessionState::Working
    } else if has_blocked {
        BotSessionState::Blocked
    } else if has_live_agent {
        BotSessionState::LeadIdle
    } else {
        BotSessionState::LeadDead
    }
}

/// Explicit state-machine transition table for opening a bot workspace.
pub const fn decide_open_action(observed: BotSessionState, start_lead: bool) -> OpenAction {
    if !start_lead {
        return match observed {
            BotSessionState::Absent => OpenAction::CreateSpaceEmpty,
            BotSessionState::Empty
            | BotSessionState::LeadDead
            | BotSessionState::LeadIdle
            | BotSessionState::Working
            | BotSessionState::Blocked => OpenAction::ReuseSpace,
        };
    }
    match observed {
        BotSessionState::Absent => OpenAction::CreateSpaceWithLead,
        BotSessionState::Empty => OpenAction::StartLeadTab,
        BotSessionState::LeadDead => OpenAction::ReplaceDeadLeadTab,
        BotSessionState::LeadIdle | BotSessionState::Working | BotSessionState::Blocked => {
            OpenAction::FocusSpace
        }
    }
}

/// Explicit state-machine transition table for nightly idle Lead rotation.
pub const fn decide_reset_action(
    observed: BotSessionState,
    warm: bool,
    if_idle: bool,
) -> ResetAction {
    if !if_idle {
        return ResetAction::RotateLeadTab;
    }
    match observed {
        BotSessionState::Working | BotSessionState::Blocked => ResetAction::NoopBusy,
        BotSessionState::Absent | BotSessionState::Empty => ResetAction::NoopAbsent,
        BotSessionState::LeadDead | BotSessionState::LeadIdle => {
            if warm {
                ResetAction::RotateLeadTab
            } else {
                ResetAction::CloseIdleLead
            }
        }
    }
}

/// True when a tab for `trigger_id` already has a live working or blocked agent.
pub fn has_active_trigger_tab(space: Option<&BotSpaceView>, trigger_id: &str) -> bool {
    let Some(sp) = space else {
        return false;
    };
    sp.tabs
        .iter()
        .any(|tab| tab.name == trigger_id && tab.terminals.iter().any(|term| term.status.is_busy()))
}

/// Returns `(tab_name, terminal_id)` for the first working or blocked agent in `space`.
pub fn find_busy_terminal(space: Option<&BotSpaceView>) -> Option<(Option<String>, String)> {
    let sp = space?;
    for tab in &sp.tabs {
        for term in &tab.terminals {
            if term.status.is_busy()
                && let Some(tid) = term.terminal.as_deref()
                && !tid.is_empty()
            {
                let name = if tab.name.is_empty() {
                    None
                } else {
                    Some(tab.name.clone())
                };
                return Some((name, tid.to_owned()));
            }
        }
    }
    None
}

/// True when the trigger ran within its configured `cooldown_min`.
pub fn cooldown_active(
    entry: &BotStateEntry,
    trigger: &BotTriggerConfig,
    now_epoch_secs: i64,
) -> bool {
    if trigger.cooldown_min == 0 {
        return false;
    }
    let Some(last_iso) = entry.last_trigger_at.get(&trigger.id) else {
        return false;
    };
    let Some(last_secs) = parse_rfc3339_to_epoch_secs(last_iso) else {
        return false;
    };
    let cooldown_secs = i64::from(trigger.cooldown_min) * 60;
    now_epoch_secs.saturating_sub(last_secs) < cooldown_secs
}

/// True when the trigger's gate output matches the last launched fingerprint within `dedup_gate_hours`.
pub fn gate_unchanged(
    entry: &BotStateEntry,
    trigger: &BotTriggerConfig,
    fingerprint: &str,
    now_epoch_secs: i64,
) -> bool {
    if trigger.dedup_gate_hours <= 0.0 || fingerprint.is_empty() {
        return false;
    }
    let Some(prev) = entry.last_gate_fp.get(&trigger.id) else {
        return false;
    };
    if prev.hash != fingerprint {
        return false;
    }
    let Some(prev_secs) = parse_rfc3339_to_epoch_secs(&prev.at) else {
        return false;
    };
    #[allow(clippy::cast_possible_truncation)]
    let window_secs = (trigger.dedup_gate_hours * 3600.0) as i64;
    now_epoch_secs.saturating_sub(prev_secs) < window_secs
}

/// Evaluate pre-gate eligibility for a scheduled trigger.
pub fn evaluate_trigger_precheck(
    entry: &BotStateEntry,
    trigger: &BotTriggerConfig,
    space: Option<&BotSpaceView>,
    now_epoch_secs: i64,
    force: bool,
    dry_run: bool,
) -> TriggerPrecheck {
    if entry.paused && !force {
        return TriggerPrecheck::SkippedPaused;
    }
    if !force && !dry_run {
        if cooldown_active(entry, trigger, now_epoch_secs) {
            return TriggerPrecheck::SkippedCooldown;
        }
        if has_active_trigger_tab(space, &trigger.id) {
            return TriggerPrecheck::SkippedAlreadyRunning;
        }
    }
    TriggerPrecheck::Proceed
}

/// Classify a gate subprocess exit status and output into a closed `GateVerdict`.
pub fn evaluate_gate_outcome(exit_code: i32, stdout: &str, stderr: &str) -> GateVerdict {
    if exit_code == 3 {
        return GateVerdict::SilentExit3;
    }
    if exit_code != 0 {
        let raw = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let tail = last_n_chars(raw, 160);
        return GateVerdict::Failed {
            exit_code,
            summary: format!("Gate failed (exit {exit_code}): {tail}"),
        };
    }
    let trimmed = stdout.trim().to_owned();
    let fingerprint = if trimmed.is_empty() {
        String::new()
    } else {
        gate_fingerprint(&trimmed)
    };
    GateVerdict::Proceed {
        output: trimmed,
        fingerprint,
    }
}

/// Decide the post-gate execution step for a trigger.
#[allow(clippy::too_many_arguments)]
pub fn decide_post_gate(
    entry: &BotStateEntry,
    trigger: &BotTriggerConfig,
    verdict: &GateVerdict,
    space: Option<&BotSpaceView>,
    full_prompt: String,
    now_epoch_secs: i64,
    force: bool,
    dry_run: bool,
) -> TriggerDecision {
    let fingerprint = match verdict {
        GateVerdict::SilentExit3 => return TriggerDecision::GateSilent,
        GateVerdict::Failed { exit_code, summary } => {
            return TriggerDecision::GateFailed {
                exit_code: *exit_code,
                summary: summary.clone(),
            };
        }
        GateVerdict::NoGate => String::new(),
        GateVerdict::Proceed { fingerprint, .. } => fingerprint.clone(),
    };

    if !force && !dry_run && gate_unchanged(entry, trigger, &fingerprint, now_epoch_secs) {
        return TriggerDecision::GateUnchanged { fingerprint };
    }

    if dry_run {
        return TriggerDecision::DryRun {
            prompt: full_prompt,
        };
    }

    if let Some((_, busy_term)) = find_busy_terminal(space) {
        return TriggerDecision::QueueIntoBusy {
            terminal: busy_term,
            prompt: full_prompt,
            fingerprint,
        };
    }

    let (space_id, replace_tabs) = match space {
        Some(sp) => (
            Some(sp.id.clone()),
            sp.tabs
                .iter()
                .filter(|t| !t.id.is_empty())
                .map(|t| t.id.clone())
                .collect(),
        ),
        None => (None, Vec::new()),
    };

    TriggerDecision::LaunchTab {
        space_id,
        prompt: full_prompt,
        replace_tabs,
        fingerprint,
    }
}

/// Apply `finish --quiet` or `finish --notify SUMMARY` to a bot's persisted state entry.
pub fn apply_finish(
    entry: &mut BotStateEntry,
    outcome: BotOutcome,
    summary: &str,
    report: Option<&str>,
    now_iso: &str,
) {
    let trimmed = summary.trim();
    entry.last_run_at = Some(now_iso.to_owned());
    entry.last_outcome = Some(outcome);
    match outcome {
        BotOutcome::Notify => {
            entry.unread = true;
            entry.summary = if trimmed.is_empty() {
                "Ready for review".to_owned()
            } else {
                trimmed.to_owned()
            };
            if let Some(rep) = report.filter(|s| !s.trim().is_empty()) {
                entry.last_report = Some(rep.to_owned());
            }
        }
        BotOutcome::Quiet => {
            entry.summary = if trimmed.is_empty() {
                "No action needed".to_owned()
            } else {
                trimmed.to_owned()
            };
        }
        BotOutcome::Error => {
            entry.unread = true;
            entry.summary = if trimmed.is_empty() {
                "Routine error".to_owned()
            } else {
                trimmed.to_owned()
            };
        }
    }
}

/// Build the initial prompt for a bot's Lead tab.
pub fn build_lead_task(cfg: &BotConfig, role_exists: bool, recent_path: Option<&str>) -> String {
    let mut parts = vec![format!("You are the `{}` bot Lead in Herdr.", cfg.name)];
    if role_exists {
        parts.push(format!("Read {} first.", cfg.role_file));
    }
    if let Some(recent) = recent_path {
        parts.push(format!("Read {recent} for recent routine receipts."));
    }
    parts.push("Wait for the user's request and reply concisely.".to_owned());
    parts.join(" ")
}

/// Build the full prompt for a scheduled trigger run.
pub fn build_trigger_prompt(
    cfg: &BotConfig,
    trigger: &BotTriggerConfig,
    role_exists: bool,
    payload_path: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if role_exists {
        parts.push(format!("Read {} first.", cfg.role_file));
    }
    let body = trigger.prompt.trim();
    if !body.is_empty() {
        parts.push(body.to_owned());
    }
    if let Some(path) = payload_path {
        parts.push(format!("Gate output is saved at {path}."));
    }
    parts.push(format!("Trigger id: {}.", trigger.id));
    parts.join("\n\n")
}

/// Explicit state of an incoming Antigravity `--settings` flag before materializing `cwd` trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgySettingsState {
    Absent,
    TemplatePlaceholder,
    ConcreteJson,
    OpaqueExternal,
}

fn find_agy_settings_value(args: &[String]) -> Option<&str> {
    let mut idx = 0;
    while idx < args.len() {
        let tok = &args[idx];
        if tok == "--settings" {
            return args.get(idx + 1).map(String::as_str);
        }
        if let Some(val) = tok.strip_prefix("--settings=") {
            return Some(val);
        }
        idx += 1;
    }
    None
}

/// Classify the incoming Antigravity `--settings` directive into a closed state enum.
pub fn classify_agy_settings(args: &[String]) -> AgySettingsState {
    let Some(raw) = find_agy_settings_value(args) else {
        return AgySettingsState::Absent;
    };
    if raw.contains("{cwd}") {
        return AgySettingsState::TemplatePlaceholder;
    }
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::Object(_)) => AgySettingsState::ConcreteJson,
        _ => AgySettingsState::OpaqueExternal,
    }
}

fn substitute_json_cwd(value: &mut serde_json::Value, dir: &str) {
    match value {
        serde_json::Value::String(s) => {
            if s.contains("{cwd}") {
                *s = s.replace("{cwd}", dir);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                substitute_json_cwd(item, dir);
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values_mut() {
                substitute_json_cwd(val, dir);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

fn strip_agy_settings_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for tok in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if tok == "--settings" {
            skip_next = true;
            continue;
        }
        if tok.starts_with("--settings=") {
            continue;
        }
        out.push(tok.clone());
    }
    out
}

fn materialize_agy_settings_json(raw: &str, cwd: Option<&str>) -> Option<String> {
    let mut parsed: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = parsed.as_object_mut()?;
    if let Some(dir) = cwd.filter(|d| !d.is_empty()) {
        for val in obj.values_mut() {
            substitute_json_cwd(val, dir);
        }
        let mut trusted: Vec<String> = obj
            .get("trustedWorkspaces")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty() && !s.contains("{cwd}"))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if !trusted.iter().any(|p| p == dir) {
            trusted.push(dir.to_owned());
        }
        obj.insert("trustedWorkspaces".to_owned(), serde_json::json!(trusted));
    } else if let Some(arr) = obj
        .get_mut("trustedWorkspaces")
        .and_then(serde_json::Value::as_array_mut)
    {
        arr.retain(|v| v.as_str().is_none_or(|s| !s.contains("{cwd}")));
    }
    serde_json::to_string(&parsed).ok()
}

/// Build exact CLI argv for each supported agent without misusing positional prompts.
pub fn build_bot_launch_argv(
    agent_argv: &[String],
    prompt: Option<&str>,
    cwd: Option<&str>,
) -> Vec<String> {
    let base: Vec<String> = if agent_argv.is_empty() {
        default_bot_agent()
    } else {
        agent_argv.to_vec()
    };
    let exe = Path::new(&base[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&base[0])
        .to_ascii_lowercase();

    if matches!(exe.as_str(), "antigravity" | "antigravity-cli" | "agy") {
        let mut prefix = vec![base[0].clone()];
        let rest_slice = &base[1..];
        if !rest_slice
            .iter()
            .any(|a| a == "--dangerously-skip-permissions")
        {
            prefix.push("--dangerously-skip-permissions".to_owned());
        }
        let non_empty_cwd = cwd.filter(|d| !d.is_empty());
        let cleaned = match classify_agy_settings(rest_slice) {
            AgySettingsState::Absent => {
                if let Some(dir) = non_empty_cwd {
                    prefix.push("--settings".to_owned());
                    prefix.push(serde_json::json!({ "trustedWorkspaces": [dir] }).to_string());
                }
                strip_redundant_agy_effort(rest_slice)
            }
            AgySettingsState::TemplatePlaceholder | AgySettingsState::ConcreteJson => {
                let raw = find_agy_settings_value(rest_slice).unwrap_or("{}");
                let materialized =
                    materialize_agy_settings_json(raw, non_empty_cwd).or_else(|| {
                        non_empty_cwd.map(|dir| {
                            serde_json::json!({ "trustedWorkspaces": [dir] }).to_string()
                        })
                    });
                if let Some(json_str) = materialized {
                    prefix.push("--settings".to_owned());
                    prefix.push(json_str);
                }
                let without_settings = strip_agy_settings_args(rest_slice);
                strip_redundant_agy_effort(&without_settings)
            }
            AgySettingsState::OpaqueExternal => {
                let expanded: Vec<String> = rest_slice
                    .iter()
                    .map(|tok| {
                        non_empty_cwd.map_or_else(|| tok.clone(), |dir| tok.replace("{cwd}", dir))
                    })
                    .collect();
                strip_redundant_agy_effort(&expanded)
            }
        };
        prefix.extend(cleaned);
        if let Some(p) = prompt.filter(|s| !s.is_empty()) {
            prefix.push("--prompt-interactive".to_owned());
            prefix.push(p.to_owned());
        }
        return prefix;
    }

    let Some(p) = prompt.filter(|s| !s.is_empty()) else {
        return base;
    };

    let mut out = base;
    if matches!(exe.as_str(), "opencode" | "opencode.exe") {
        out.push("--prompt".to_owned());
        out.push(p.to_owned());
    } else {
        out.push(p.to_owned());
    }
    out
}

fn strip_redundant_agy_effort(args: &[String]) -> Vec<String> {
    let mut model: Option<&str> = None;
    let mut idx = 0;
    while idx < args.len() {
        let tok = &args[idx];
        if tok == "--model" && idx + 1 < args.len() {
            model = Some(args[idx + 1].as_str());
            idx += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--model=") {
            model = Some(rest);
        }
        idx += 1;
    }
    let has_effort_suffix = model.is_some_and(|m| {
        let lower = m.to_ascii_lowercase();
        ["-low", "-medium", "-high", "-xhigh", "-max"]
            .iter()
            .any(|s| lower.ends_with(s))
    });
    if !has_effort_suffix {
        return args.to_vec();
    }

    let mut cleaned = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for tok in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if tok == "--effort" {
            skip_next = true;
            continue;
        }
        if tok.starts_with("--effort=") {
            continue;
        }
        cleaned.push(tok.clone());
    }
    cleaned
}

/// Order bot configs according to `state.order`, appending any new configs in input order.
pub fn ordered_configs(configs: &[BotConfig], state: &BotStateFile) -> Vec<BotConfig> {
    let by_name: BTreeMap<&str, &BotConfig> =
        configs.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut order: Vec<&str> = Vec::with_capacity(configs.len());
    for name in &state.order {
        if by_name.contains_key(name.as_str()) && !order.contains(&name.as_str()) {
            order.push(name.as_str());
        }
    }
    for cfg in configs {
        if !order.contains(&cfg.name.as_str()) {
            order.push(cfg.name.as_str());
        }
    }
    order
        .into_iter()
        .filter_map(|name| by_name.get(name).copied().cloned())
        .collect()
}

/// Build snapshot entries ordered according to `state.order`.
pub fn build_snapshot_entries(
    configs: &[BotConfig],
    state: &BotStateFile,
) -> Vec<BotSnapshotEntry> {
    if !configs.is_empty() {
        return ordered_configs(configs, state)
            .into_iter()
            .map(|cfg| {
                let entry = state.bots.get(&cfg.name).cloned().unwrap_or_default();
                BotSnapshotEntry {
                    name: cfg.name,
                    space_id: entry.space_id,
                    unread: entry.unread,
                    paused: entry.paused,
                    summary: entry.summary,
                    last_run_at: entry.last_run_at,
                    last_outcome: entry.last_outcome,
                    last_report: entry.last_report,
                    triggers: cfg.triggers.iter().map(BotTriggerSummary::from).collect(),
                }
            })
            .collect();
    }

    // Fallback when config files are absent (e.g., reading only state.json): emit state entries.
    let mut seen = BTreeSet::new();
    let mut names = Vec::new();
    for n in state
        .order
        .iter()
        .chain(state.bot_names.iter())
        .chain(state.bots.keys())
    {
        if state.bots.contains_key(n) && seen.insert(n.as_str()) {
            names.push(n.clone());
        }
    }
    names
        .into_iter()
        .filter_map(|name| {
            let entry = state.bots.get(&name)?;
            Some(BotSnapshotEntry {
                name,
                space_id: entry.space_id.clone(),
                unread: entry.unread,
                paused: entry.paused,
                summary: entry.summary.clone(),
                last_run_at: entry.last_run_at.clone(),
                last_outcome: entry.last_outcome,
                last_report: entry.last_report.clone(),
                triggers: Vec::new(),
            })
        })
        .collect()
}

/// Build the full `fleet bot status --json` payload.
pub fn build_status_output(configs: &[BotConfig], state: &BotStateFile) -> BotStatusOutput {
    let ordered = ordered_configs(configs, state);
    let bots: Vec<BotStatusItem> = ordered
        .iter()
        .map(|cfg| {
            let entry = state.bots.get(&cfg.name).cloned().unwrap_or_default();
            BotStatusItem {
                snapshot: BotSnapshotEntry {
                    name: cfg.name.clone(),
                    space_id: entry.space_id,
                    unread: entry.unread,
                    paused: entry.paused,
                    summary: entry.summary,
                    last_run_at: entry.last_run_at,
                    last_outcome: entry.last_outcome,
                    last_report: entry.last_report,
                    triggers: cfg.triggers.iter().map(BotTriggerSummary::from).collect(),
                },
                config: BotStatusConfigSummary {
                    cwd: cfg.cwd.clone(),
                    warm: cfg.warm,
                    agent: cfg.agent.clone(),
                    notify_policy: cfg.notify_policy,
                },
            }
        })
        .collect();
    let bot_names = ordered.into_iter().map(|c| c.name).collect();
    BotStatusOutput {
        bots,
        bot_space_ids: state.bot_space_ids.clone(),
        bot_names,
    }
}

/// Render clean `systemd --user` service and timer units invoking `fleet bot trigger` directly.
pub fn render_systemd_units(configs: &[BotConfig], fleet_bin: &str) -> Vec<SystemdTimerUnit> {
    let mut units = Vec::new();
    for cfg in configs {
        for trig in &cfg.triggers {
            let Some(sched) = trig
                .schedule
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let unit_name = format!("herdr-bot-{}-{}", cfg.name, trig.id);
            let service_body = format!(
                "[Unit]\nDescription=Herdr bot {} ({})\n\n[Service]\nType=oneshot\nExecStart={} bot trigger {} {}\n",
                cfg.name, trig.id, fleet_bin, cfg.name, trig.id
            );
            let timer_body = format!(
                "[Unit]\nDescription=Schedule for Herdr bot {} ({})\n\n[Timer]\nOnCalendar={}\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n",
                cfg.name, trig.id, sched
            );
            units.push(SystemdTimerUnit {
                unit_name,
                service_body,
                timer_body,
            });
        }
    }
    units
}

/// Render a `BotConfig` to clean TOML matching the `~/.config/herdr-bots/*.toml` format.
pub fn render_bot_toml(cfg: &BotConfig) -> String {
    let mut lines = vec![
        format!("name = {}", json_str(&cfg.name)),
        format!("cwd = {}", json_str(&cfg.cwd)),
        format!("warm = {}", if cfg.warm { "true" } else { "false" }),
        format!(
            "agent = {}",
            serde_json::to_string(&cfg.agent).unwrap_or_else(|_| "[]".to_owned())
        ),
        format!("notify_policy = {}", json_str(cfg.notify_policy.as_str())),
    ];
    if !cfg.reset_idle_at.is_empty() && cfg.reset_idle_at != DEFAULT_RESET_IDLE_AT {
        lines.push(format!("reset_idle_at = {}", json_str(&cfg.reset_idle_at)));
    }
    lines.push(String::new());
    for trig in &cfg.triggers {
        let tid = trig.id.trim();
        if tid.is_empty() {
            continue;
        }
        lines.push("[[triggers]]".to_owned());
        lines.push(format!("id = {}", json_str(tid)));
        if let Some(sched) = trig
            .schedule
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lines.push(format!("schedule = {}", json_str(sched)));
        }
        if let Some(gate) = trig
            .gate
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lines.push(format!("gate = {}", json_str(gate)));
        }
        if trig.cooldown_min > 0 {
            lines.push(format!("cooldown_min = {}", trig.cooldown_min));
        }
        if trig.max_per_day > 0 {
            lines.push(format!("max_per_day = {}", trig.max_per_day));
        }
        if trig.dedup_gate_hours > 0.0 {
            lines.push(format!("dedup_gate_hours = {}", trig.dedup_gate_hours));
        }
        let prompt = trig.prompt.trim();
        if !prompt.is_empty() {
            lines.push(format!("prompt = {}", json_str(prompt)));
        }
        lines.push(String::new());
    }
    let mut out = lines.join("\n").trim_end().to_owned();
    out.push('\n');
    out
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

/// Validate a bot name for safe path usage.
pub fn is_valid_bot_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && !trimmed.contains('/')
        && !trimmed.contains("..")
        && !trimmed.contains('\\')
}

/// Stable 16-hex-char SHA-256 fingerprint of gate output with volatile timestamps stripped.
pub fn gate_fingerprint(text: &str) -> String {
    let stripped = strip_volatile_timestamps(text);
    let normalized = stripped
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let digest = sha256(normalized.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Strip volatile ISO-8601 timestamps and clock times (`HH:MM TZ`) before fingerprinting.
pub fn strip_volatile_timestamps(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        let word_boundary_before = i == 0 || !is_word_byte(bytes[i - 1]);
        if word_boundary_before {
            if let Some(end) = match_iso_timestamp(bytes, i)
                && (end == len || !is_word_byte(bytes[end]))
            {
                out.push_str("<ts>");
                i = end;
                continue;
            }
            if let Some(end) = match_tz_clock(bytes, i)
                && (end == len || !is_word_byte(bytes[end]))
            {
                out.push_str("<ts>");
                i = end;
                continue;
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn match_iso_timestamp(b: &[u8], start: usize) -> Option<usize> {
    // YYYY-MM-DD[T ]HH:MM(:SS)?(.frac)?(Z|[+-]HH:?MM)?
    if start + 16 > b.len() {
        return None;
    }
    if !(b[start..start + 4].iter().all(u8::is_ascii_digit)
        && b[start + 4] == b'-'
        && b[start + 5..start + 7].iter().all(u8::is_ascii_digit)
        && b[start + 7] == b'-'
        && b[start + 8..start + 10].iter().all(u8::is_ascii_digit)
        && (b[start + 10] == b'T' || b[start + 10] == b' ')
        && b[start + 11..start + 13].iter().all(u8::is_ascii_digit)
        && b[start + 13] == b':'
        && b[start + 14..start + 16].iter().all(u8::is_ascii_digit))
    {
        return None;
    }
    let mut pos = start + 16;
    if pos + 3 <= b.len()
        && b[pos] == b':'
        && b[pos + 1].is_ascii_digit()
        && b[pos + 2].is_ascii_digit()
    {
        pos += 3;
    }
    if pos + 2 <= b.len() && b[pos] == b'.' && b[pos + 1].is_ascii_digit() {
        pos += 1;
        while pos < b.len() && b[pos].is_ascii_digit() {
            pos += 1;
        }
    }
    if pos < b.len() {
        if b[pos] == b'Z' {
            pos += 1;
        } else if (b[pos] == b'+' || b[pos] == b'-')
            && pos + 3 <= b.len()
            && b[pos + 1].is_ascii_digit()
            && b[pos + 2].is_ascii_digit()
        {
            let mut tz = pos + 3;
            if tz < b.len() && b[tz] == b':' {
                tz += 1;
            }
            if tz + 2 <= b.len() && b[tz].is_ascii_digit() && b[tz + 1].is_ascii_digit() {
                pos = tz + 2;
            }
        }
    }
    Some(pos)
}

fn match_tz_clock(b: &[u8], start: usize) -> Option<usize> {
    // H(H):MM(:SS)?\s*(UTC|CT|CST|CDT|EST|EDT)
    let mut pos = start;
    if pos >= b.len() || !b[pos].is_ascii_digit() {
        return None;
    }
    pos += 1;
    if pos < b.len() && b[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos + 3 > b.len()
        || b[pos] != b':'
        || !b[pos + 1].is_ascii_digit()
        || !b[pos + 2].is_ascii_digit()
    {
        return None;
    }
    pos += 3;
    if pos + 3 <= b.len()
        && b[pos] == b':'
        && b[pos + 1].is_ascii_digit()
        && b[pos + 2].is_ascii_digit()
    {
        pos += 3;
    }
    while pos < b.len() && b[pos].is_ascii_whitespace() {
        pos += 1;
    }
    for tz in [b"UTC".as_slice(), b"CST", b"CDT", b"EST", b"EDT", b"CT"] {
        if b.len() >= pos + tz.len() && &b[pos..pos + tz.len()] == tz {
            return Some(pos + tz.len());
        }
    }
    None
}

/// Parse an RFC 3339 / ISO-8601 timestamp (e.g. `2026-12-11T14:42:37-06:00` or `...Z`) to Unix epoch seconds.
pub fn parse_rfc3339_to_epoch_secs(iso: &str) -> Option<i64> {
    let s = iso.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let sep = s.as_bytes().get(10).copied()?;
    if sep != b'T' && sep != b' ' {
        return None;
    }
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        rest = after_dot.get(digits..)?;
    }

    let tz_offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let sign: i64 = match rest.as_bytes().first().copied()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let tz = rest.get(1..)?;
        let (th, tm) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (
                tz.get(0..2)?.parse::<i64>().ok()?,
                tz.get(2..4)?.parse::<i64>().ok()?,
            )
        } else {
            return None;
        };
        sign * (th * 3600 + tm * 60)
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some(local_secs - tz_offset_secs)
}

/// Format Unix epoch seconds into RFC 3339 with a fixed UTC offset in seconds (e.g. `0` -> `Z`, `-21600` -> `-06:00`).
pub fn format_epoch_secs_rfc3339(epoch_secs: i64, tz_offset_secs: i32) -> String {
    let adjusted = epoch_secs + i64::from(tz_offset_secs);
    let days = adjusted.div_euclid(86_400);
    let secs_of_day = adjusted.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    if tz_offset_secs == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        let sign = if tz_offset_secs >= 0 { '+' } else { '-' };
        let abs = tz_offset_secs.unsigned_abs();
        let tz_h = abs / 3600;
        let tz_m = (abs % 3600) / 60;
        format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{sign}{tz_h:02}:{tz_m:02}"
        )
    }
}

/// Howard Hinnant's civil-from-days / days-from-civil algorithm (exact across Gregorian calendar).
const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn last_n_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }
    s.chars().skip(count - max_chars).collect()
}

/// Pure, zero-dependency SHA-256 (FIPS 180-4) for deterministic gate fingerprinting.
#[allow(clippy::many_single_char_names, clippy::too_many_lines)]
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0_u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let j = i * 4;
            *slot = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0_u8; 32];
    for (idx, word) in h.iter().enumerate() {
        out[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_space_state_covers_all_variants() {
        assert_eq!(observe_space_state(None), BotSessionState::Absent);
        assert_eq!(
            observe_space_state(Some(&BotSpaceView {
                id: "sp1".to_owned(),
                name: "bot".to_owned(),
                tabs: Vec::new(),
            })),
            BotSessionState::Empty
        );
        let dead = BotSpaceView {
            id: "sp1".to_owned(),
            name: "bot".to_owned(),
            tabs: vec![BotTabView {
                id: "tb1".to_owned(),
                name: "lead".to_owned(),
                terminals: vec![BotTerminalView {
                    terminal: Some("t1".to_owned()),
                    app: None,
                    status: BotTerminalStatus::None,
                }],
            }],
        };
        assert_eq!(observe_space_state(Some(&dead)), BotSessionState::LeadDead);
        assert_eq!(
            decide_open_action(BotSessionState::LeadDead, true),
            OpenAction::ReplaceDeadLeadTab
        );
    }

    #[test]
    fn launch_argv_uses_correct_prompt_flags_and_strips_conflicting_effort() {
        let agy = build_bot_launch_argv(
            &[
                "antigravity".to_owned(),
                "--model".to_owned(),
                "gemini-4-neon-medium".to_owned(),
                "--effort".to_owned(),
                "medium".to_owned(),
            ],
            Some("hi"),
            Some("/tmp/ws"),
        );
        assert_eq!(
            agy,
            vec![
                "antigravity",
                "--dangerously-skip-permissions",
                "--settings",
                r#"{"trustedWorkspaces":["/tmp/ws"]}"#,
                "--model",
                "gemini-4-neon-medium",
                "--prompt-interactive",
                "hi",
            ]
        );
        assert_eq!(
            build_bot_launch_argv(&["opencode".to_owned()], Some("hi"), Some("/tmp/ws")),
            vec!["opencode", "--prompt", "hi"]
        );
        assert_eq!(
            build_bot_launch_argv(&["codex".to_owned()], Some("hi"), Some("/tmp/ws")),
            vec!["codex", "hi"]
        );
    }

    #[test]
    fn launch_argv_expands_agy_cwd_template_and_merges_concrete_settings() {
        let from_template = build_bot_launch_argv(
            &[
                "agy".to_owned(),
                "--dangerously-skip-permissions".to_owned(),
                "--settings".to_owned(),
                r#"{"trustedWorkspaces":["{cwd}"]}"#.to_owned(),
                "--model".to_owned(),
                "gemini-4-neon-xhigh".to_owned(),
            ],
            Some("run check"),
            Some("/tmp/space \"quoted\"/repo"),
        );
        assert!(from_template.iter().all(|a| !a.contains("{cwd}")));
        let settings_idx = from_template.iter().position(|a| a == "--settings");
        assert!(settings_idx.is_some());
        let settings_json = from_template
            .get(settings_idx.unwrap_or(0) + 1)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
        assert_eq!(
            settings_json,
            Some(serde_json::json!({ "trustedWorkspaces": ["/tmp/space \"quoted\"/repo"] }))
        );

        let from_concrete = build_bot_launch_argv(
            &[
                "agy".to_owned(),
                "--settings".to_owned(),
                r#"{"agentMode":"auto","trustedWorkspaces":["/old/dir"]}"#.to_owned(),
            ],
            None,
            Some("/new/dir"),
        );
        let merged_idx = from_concrete.iter().position(|a| a == "--settings");
        let merged_json = from_concrete
            .get(merged_idx.unwrap_or(0) + 1)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
        assert_eq!(
            merged_json,
            Some(serde_json::json!({
                "agentMode": "auto",
                "trustedWorkspaces": ["/old/dir", "/new/dir"]
            }))
        );

        let no_cwd = build_bot_launch_argv(
            &[
                "agy".to_owned(),
                "--settings".to_owned(),
                r#"{"trustedWorkspaces":["{cwd}"]}"#.to_owned(),
            ],
            None,
            None,
        );
        assert!(no_cwd.iter().all(|a| !a.contains("{cwd}")));
    }

    #[test]
    fn gate_fingerprint_strips_volatile_timestamps_and_matches_sha256() {
        let fp1 = gate_fingerprint("item 42 blocked at 2026-12-03T09:00:00-06:00\n");
        let fp2 = gate_fingerprint("item 42 blocked at 2026-12-03T11:30:45-06:00\n");
        assert_eq!(fp1, fp2);
        assert_eq!(fp1.len(), 16);
        // Known SHA-256 vector for "abc": ba7816bf8f01cfea...
        assert_eq!(gate_fingerprint("abc"), "ba7816bf8f01cfea");
    }

    #[test]
    fn rfc3339_round_trip_and_offset_parsing() {
        let ts = parse_rfc3339_to_epoch_secs("2026-12-11T14:42:37-06:00");
        assert!(ts.is_some());
        let epoch = ts.unwrap_or(0);
        assert_eq!(
            format_epoch_secs_rfc3339(epoch, -6 * 3600),
            "2026-12-11T14:42:37-06:00"
        );
        assert_eq!(format_epoch_secs_rfc3339(epoch, 0), "2026-12-11T20:42:37Z");
    }

    #[test]
    fn systemd_units_invoke_fleet_bot_trigger_directly() {
        let cfg = BotConfig {
            name: "alpha".to_owned(),
            path: "/tmp/alpha.toml".to_owned(),
            cwd: "/tmp/ws".to_owned(),
            warm: false,
            agent: default_bot_agent(),
            reset_idle_at: DEFAULT_RESET_IDLE_AT.to_owned(),
            notify_policy: NotifyPolicy::OnlyIfActionable,
            role_file: "/tmp/alpha/ROLE.md".to_owned(),
            triggers: vec![BotTriggerConfig {
                id: "hourly".to_owned(),
                schedule: Some("*:00".to_owned()),
                gate: None,
                cooldown_min: 0,
                max_per_day: 0,
                dedup_gate_hours: 0.0,
                prompt: "Check".to_owned(),
            }],
        };
        let units = render_systemd_units(&[cfg], "/usr/local/bin/fleet");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].unit_name, "herdr-bot-alpha-hourly");
        assert!(
            units[0]
                .service_body
                .contains("ExecStart=/usr/local/bin/fleet bot trigger alpha hourly\n")
        );
        assert!(!units[0].service_body.contains("sleep 60"));
    }
}
