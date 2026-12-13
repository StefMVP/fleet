//! Isolated Herdr adapter crate.
//!
//! No crate in `fleet-core`, `fleet-store`, `fleet-scheduler`, `fleet-job`, or `fleet-dispatch`
//! may depend on `fleet-host-herdr`. Replacing Herdr with `tmux`, T3 Code, or another terminal
//! host requires only selecting a different `SessionHost` implementation at the CLI boundary.

pub mod bot;
pub mod connect;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fleet_adapters::session_host::{
    AgentStatus, CreateSessionRequest, SessionAttachment, SessionHost, SessionHostError,
    SessionInfo, SessionLiveness, StartupBlockerKind,
};
use fleet_core::entitlement::detect_session_fatal_error;
use fleet_core::signals::FleetSignal;
use serde::Deserialize;

/// Command execution seam for `HerdrSessionHost` so both live CLI invocations and
/// deterministic simulations run the exact same state machine and attachment checks.
pub trait HerdrRunner: Send + Sync + std::fmt::Debug {
    fn run_core(&self, args: &[String]) -> Result<String, SessionHostError>;
    fn run_app(&self, args: &[String]) -> Result<String, SessionHostError>;
    fn sleep(&self, dur: Duration);
}

impl<R: HerdrRunner> HerdrRunner for std::sync::Arc<R> {
    fn run_core(&self, args: &[String]) -> Result<String, SessionHostError> {
        self.as_ref().run_core(args)
    }

    fn run_app(&self, args: &[String]) -> Result<String, SessionHostError> {
        self.as_ref().run_app(args)
    }

    fn sleep(&self, dur: Duration) {
        self.as_ref().sleep(dur);
    }
}

#[derive(Debug, Clone)]
pub struct ProcessHerdrRunner {
    core_bin: String,
    app_bin: String,
}

impl Default for ProcessHerdrRunner {
    fn default() -> Self {
        Self {
            core_bin: "hc".to_owned(),
            app_bin: "herdr-app".to_owned(),
        }
    }
}

impl ProcessHerdrRunner {
    pub fn new(core_bin: impl Into<String>, app_bin: impl Into<String>) -> Self {
        Self {
            core_bin: core_bin.into(),
            app_bin: app_bin.into(),
        }
    }

    fn exec(bin: &str, args: &[String]) -> Result<String, SessionHostError> {
        let out = Command::new(bin)
            .args(args)
            .output()
            .map_err(|e| SessionHostError::Unavailable(format!("{bin}: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let msg = if stderr.is_empty() { stdout } else { stderr };
            if msg.contains("not found") || out.status.code() == Some(3) {
                return Err(SessionHostError::NotFound(msg));
            }
            return Err(SessionHostError::Protocol(msg));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl HerdrRunner for ProcessHerdrRunner {
    fn run_core(&self, args: &[String]) -> Result<String, SessionHostError> {
        Self::exec(&self.core_bin, args)
    }

    fn run_app(&self, args: &[String]) -> Result<String, SessionHostError> {
        Self::exec(&self.app_bin, args)
    }

    fn sleep(&self, dur: Duration) {
        std::thread::sleep(dur);
    }
}

#[derive(Debug, Clone)]
pub struct HerdrSessionHost<R: HerdrRunner = ProcessHerdrRunner> {
    runner: R,
    app_bin_name: String,
    bot_space_ids: BTreeSet<String>,
    extra_path: Vec<String>,
    attach_poll_attempts: u32,
    attach_poll_interval: Duration,
    startup_probe_attempts: u32,
    startup_probe_interval: Duration,
}

impl Default for HerdrSessionHost<ProcessHerdrRunner> {
    fn default() -> Self {
        Self::from_config(Vec::new(), None)
    }
}

impl HerdrSessionHost<ProcessHerdrRunner> {
    pub fn from_config(extra_path: Vec<String>, bot_state_path: Option<&str>) -> Self {
        let bots = load_bot_space_ids(bot_state_path);
        Self {
            runner: ProcessHerdrRunner::default(),
            app_bin_name: "herdr-app".to_owned(),
            bot_space_ids: bots,
            extra_path,
            attach_poll_attempts: 25,
            attach_poll_interval: Duration::from_millis(120),
            startup_probe_attempts: 8,
            startup_probe_interval: Duration::from_millis(200),
        }
    }

    pub fn new(core_bin: impl Into<String>, app_bin: impl Into<String>) -> Self {
        let app_str = app_bin.into();
        let bots = load_bot_space_ids(None);
        Self {
            runner: ProcessHerdrRunner::new(core_bin, app_str.clone()),
            app_bin_name: app_str,
            bot_space_ids: bots,
            extra_path: Vec::new(),
            attach_poll_attempts: 25,
            attach_poll_interval: Duration::from_millis(120),
            startup_probe_attempts: 8,
            startup_probe_interval: Duration::from_millis(200),
        }
    }
}

impl HerdrSessionHost<connect::ConnectedHerdrRunner> {
    /// Builds a persistent `HerdrSessionHost` backed by a framed `hc connect` + `events.subscribe`
    /// connection (used by `fleet serve` to avoid per-poll `hc` subprocess forks).
    pub fn from_config_persistent(extra_path: Vec<String>, bot_state_path: Option<&str>) -> Self {
        let bots = load_bot_space_ids(bot_state_path);
        Self {
            runner: connect::ConnectedHerdrRunner::new("hc", "herdr-app"),
            app_bin_name: "herdr-app".to_owned(),
            bot_space_ids: bots,
            extra_path,
            attach_poll_attempts: 25,
            attach_poll_interval: Duration::from_millis(120),
            startup_probe_attempts: 8,
            startup_probe_interval: Duration::from_millis(200),
        }
    }
}

impl<R: HerdrRunner> HerdrSessionHost<R> {
    pub fn with_runner(runner: R, bot_space_ids: BTreeSet<String>) -> Self {
        Self {
            runner,
            app_bin_name: "herdr-app".to_owned(),
            bot_space_ids,
            extra_path: Vec::new(),
            attach_poll_attempts: 6,
            attach_poll_interval: Duration::from_millis(1),
            startup_probe_attempts: 2,
            startup_probe_interval: Duration::from_millis(1),
        }
    }

    pub fn app_bin(&self) -> &str {
        &self.app_bin_name
    }

    fn run_core(&self, args: &[&str]) -> Result<String, SessionHostError> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.runner.run_core(&owned)
    }

    fn run_app(&self, args: &[&str]) -> Result<String, SessionHostError> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.runner.run_app(&owned)
    }

    fn probe_app_spaces(&self) -> AppLayoutProbe {
        match self.run_app(&["ls"]) {
            Ok(raw) => match serde_json::from_str::<AppLsResponse>(&raw) {
                Ok(parsed) => AppLayoutProbe::Reachable(parsed.spaces),
                Err(err) => {
                    AppLayoutProbe::ProtocolError(format!("invalid herdr-app ls JSON: {err}"))
                }
            },
            Err(SessionHostError::Unavailable(msg)) => AppLayoutProbe::Unavailable(msg),
            Err(err) => AppLayoutProbe::ProtocolError(err.to_string()),
        }
    }

    fn load_app_spaces(&self) -> Option<Vec<AppSpace>> {
        match self.probe_app_spaces() {
            AppLayoutProbe::Reachable(spaces) => Some(spaces),
            AppLayoutProbe::Unavailable(_) | AppLayoutProbe::ProtocolError(_) => None,
        }
    }

    fn get_terminal(&self, terminal_id: &str) -> Result<HcTerminalDetail, SessionHostError> {
        let raw = self.run_core(&["get", terminal_id, "--json"])?;
        serde_json::from_str(&raw)
            .map_err(|e| SessionHostError::Protocol(format!("invalid hc get JSON: {e}")))
    }

    fn read_terminal_screen(&self, terminal_id: &str) -> Option<String> {
        self.run_core(&["read", terminal_id, "--lines", "30"]).ok()
    }

    fn find_tab_for_terminal(
        &self,
        space_id: &str,
        terminal_id: &str,
    ) -> Result<Option<(String, String)>, SessionHostError> {
        let spaces = match self.probe_app_spaces() {
            AppLayoutProbe::Reachable(spaces) => spaces,
            AppLayoutProbe::Unavailable(msg) => {
                return Err(SessionHostError::Unavailable(format!(
                    "herdr-app unavailable while checking tab mount for {terminal_id}: {msg}"
                )));
            }
            AppLayoutProbe::ProtocolError(msg) => {
                return Err(SessionHostError::Protocol(format!(
                    "herdr-app layout probe failed for {terminal_id}: {msg}"
                )));
            }
        };
        let Some(space) = spaces.into_iter().find(|s| s.id == space_id) else {
            return Ok(None);
        };
        for tab in space.tabs {
            if tab.terminals.iter().any(|t| t.terminal == terminal_id) {
                return Ok(Some((tab.id, tab.name)));
            }
        }
        Ok(None)
    }

    fn exited_early_error(&self, terminal_id: &str, detail: &HcTerminalDetail) -> SessionHostError {
        let excerpt = self
            .read_terminal_screen(terminal_id)
            .map(|s| screen_excerpt(&s, 8))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "no screen output captured".to_owned());
        let reason = detail.reason.as_deref().unwrap_or(detail.state.as_str());
        let code_str = detail
            .exit_code
            .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
        SessionHostError::ExitedEarly {
            session_id: terminal_id.to_owned(),
            exit_code: detail.exit_code,
            detail: format!(
                "state={} reason={reason} exit_code={code_str}; last output: {excerpt}",
                detail.state
            ),
        }
    }

    /// Ensure `terminal_id` carries `herdr.space=<space_id>`, is confirmed mounted in a visible
    /// tab in `herdr-app`, and has its tab renamed to a human-readable title.
    fn verify_and_name_attachment(
        &self,
        terminal_id: &str,
        space_id: &str,
        title: Option<&str>,
        remount_if_labeled: bool,
    ) -> Result<String, SessionHostError> {
        let mut detail = self.get_terminal(terminal_id)?;
        if !detail.is_live() {
            return Err(self.exited_early_error(terminal_id, &detail));
        }

        // Fail loudly if herdr-app is unreachable or broken — never conflate a label with a mounted tab.
        let initial_tab = self.find_tab_for_terminal(space_id, terminal_id)?;

        let current_space = detail
            .labels
            .get("herdr.space")
            .map(String::as_str)
            .unwrap_or_default();
        if current_space != space_id {
            let label_arg = format!("herdr.space={space_id}");
            let _ = self.run_core(&["label", terminal_id, &label_arg])?;
            detail = self.get_terminal(terminal_id)?;
            if detail.labels.get("herdr.space").map(String::as_str) != Some(space_id) {
                return Err(SessionHostError::Protocol(format!(
                    "terminal {terminal_id} failed herdr.space={space_id} attachment verification"
                )));
            }
        } else if remount_if_labeled && initial_tab.is_none() {
            // Terminal was already labeled (`LabeledUnmounted`), e.g. app missed initial label or
            // restarted: clear and re-apply `herdr.space` so herdr-app mounts it in `space_id`.
            let _ = self.run_core(&["label", terminal_id, "herdr.space="]);
            let label_arg = format!("herdr.space={space_id}");
            let _ = self.run_core(&["label", terminal_id, &label_arg])?;
        }

        let mut tab_found = initial_tab;
        if tab_found.is_none() {
            for attempt in 0..self.attach_poll_attempts {
                if let Some(found) = self.find_tab_for_terminal(space_id, terminal_id)? {
                    tab_found = Some(found);
                    break;
                }
                if attempt > 0 {
                    let latest = self.get_terminal(terminal_id)?;
                    if !latest.is_live() {
                        return Err(self.exited_early_error(terminal_id, &latest));
                    }
                }
                if attempt + 1 < self.attach_poll_attempts {
                    self.runner.sleep(self.attach_poll_interval);
                }
            }
        }

        let Some((tab_id, tab_name)) = tab_found else {
            return Err(SessionHostError::Protocol(format!(
                "terminal {terminal_id} labeled herdr.space={space_id} did not mount as a tab in herdr-app"
            )));
        };

        if let Some(want) = title.map(str::trim).filter(|s| !s.is_empty()) {
            let clean_title: String = want.chars().take(48).collect();
            let numeric_or_empty =
                tab_name.trim().is_empty() || tab_name.trim().chars().all(|c| c.is_ascii_digit());
            if numeric_or_empty || tab_name != clean_title {
                let _ = self
                    .run_app(&["do", "tab.rename", "--id", &tab_id, "--name", &clean_title])
                    .map_err(|err| {
                        SessionHostError::Protocol(format!(
                            "failed to rename tab {tab_id} for terminal {terminal_id} to '{clean_title}': {err}"
                        ))
                    })?;
            }
        }
        Ok(tab_id)
    }

    /// Observe real post-spawn readiness: verify the terminal stays live, is not blocked on an
    /// interactive workspace trust prompt, and (for visible spawns) remains mounted in its tab.
    fn verify_startup_readiness(
        &self,
        terminal_id: &str,
        expected_space: Option<&str>,
    ) -> Result<AgentStatus, SessionHostError> {
        let mut last_status = AgentStatus::Unknown;
        let attempts = self.startup_probe_attempts.max(1);
        for attempt in 0..attempts {
            let detail = self.get_terminal(terminal_id)?;
            if !detail.is_live() {
                return Err(self.exited_early_error(terminal_id, &detail));
            }
            if let Some(screen) = self.read_terminal_screen(terminal_id)
                && let Some(kind) = detect_startup_blocker(&screen)
            {
                return Err(SessionHostError::StartupBlocked {
                    session_id: terminal_id.to_owned(),
                    kind,
                    detail: screen_excerpt(&screen, 8),
                });
            }
            last_status = parse_agent_status(detail.status.as_ref());
            if matches!(last_status, AgentStatus::Working | AgentStatus::Done) {
                break;
            }
            if last_status == AgentStatus::Idle {
                // Allow one settle tick for immediate turn-1 model/auth/quota errors to render.
                if attempt + 1 < attempts {
                    self.runner.sleep(self.startup_probe_interval);
                }
                break;
            }
            if attempt + 1 < attempts {
                self.runner.sleep(self.startup_probe_interval);
            }
        }
        // Final check: process stayed live and visible tab did not vanish during startup settle.
        let final_detail = self.get_terminal(terminal_id)?;
        if !final_detail.is_live() {
            return Err(self.exited_early_error(terminal_id, &final_detail));
        }
        if let Some(screen) = self.read_terminal_screen(terminal_id)
            && let Some(kind) = detect_startup_blocker(&screen)
        {
            return Err(SessionHostError::StartupBlocked {
                session_id: terminal_id.to_owned(),
                kind,
                detail: screen_excerpt(&screen, 8),
            });
        }
        if let Some(sp) = expected_space
            && self.find_tab_for_terminal(sp, terminal_id)?.is_none()
        {
            return Err(SessionHostError::Protocol(format!(
                "terminal {terminal_id} tab disappeared from space {sp} during startup"
            )));
        }
        Ok(parse_agent_status(final_detail.status.as_ref()).or_fallback(last_status))
    }

    /// Find and attach every live unmounted child or labeled-unmounted terminal whose own label
    /// or ancestor belongs to a Herdr space (or matching `space_filter` when given).
    pub fn attach_orphans(
        &self,
        space_filter: Option<&str>,
    ) -> Result<Vec<SessionInfo>, SessionHostError> {
        let explicit_space = match space_filter {
            Some(hint) => self.resolve_workspace(Some(hint), Path::new("."), None)?,
            None => None,
        };
        let sessions = self.list_sessions()?;
        let by_id: BTreeMap<String, SessionInfo> =
            sessions.iter().map(|s| (s.id.clone(), s.clone())).collect();

        let mut attached = Vec::new();
        for s in &sessions {
            if s.is_mounted() {
                continue;
            }
            let own_labeled_space = s.workspace_id().map(str::to_owned);
            let ancestor_space = resolve_ancestor_space(&s.id, &by_id);
            let candidate_space = own_labeled_space.or(ancestor_space);
            let target_space = if let Some(ref forced) = explicit_space {
                if candidate_space.as_deref() == Some(forced.as_str()) {
                    Some(forced.clone())
                } else {
                    None
                }
            } else {
                candidate_space
            };
            let Some(space_id) = target_space else {
                continue;
            };
            let title = if s.label.trim().is_empty() {
                s.agent.as_deref()
            } else {
                Some(s.label.as_str())
            };
            let updated = match self.attach_session(&s.id, &space_id, title) {
                Ok(info) => info,
                Err(SessionHostError::NotFound(_) | SessionHostError::ExitedEarly { .. }) => {
                    continue;
                }
                Err(err) => return Err(err),
            };
            attached.push(updated);
        }
        Ok(attached)
    }

    fn list_sessions_filtered(
        &self,
        include_finished: bool,
    ) -> Result<Vec<SessionInfo>, SessionHostError> {
        let raw = if include_finished {
            self.run_core(&["ls", "--all", "--json"])?
        } else {
            self.run_core(&["ls", "--json"])?
        };
        let rows: Vec<HcLsRow> = if let Ok(env) = serde_json::from_str::<HcLsEnvelope>(&raw) {
            env.terminals
        } else {
            serde_json::from_str(&raw)
                .map_err(|e| SessionHostError::Protocol(format!("invalid hc ls JSON: {e}")))?
        };

        // Join with herdr-app layout to distinguish confirmed `Mounted` tabs from `LabeledUnmounted`.
        let mut layout_place: BTreeMap<String, (String, String)> = BTreeMap::new();
        if let Some(spaces) = self.load_app_spaces() {
            for sp in spaces {
                for tab in sp.tabs {
                    for term in tab.terminals {
                        layout_place.insert(term.terminal, (sp.id.clone(), tab.id.clone()));
                    }
                }
            }
        }

        let mut out = Vec::new();
        for r in rows {
            let liveness = r.liveness();
            if !include_finished && !liveness.is_live() {
                continue;
            }
            let mounted = layout_place.get(&r.address);
            let needs_detail = (liveness.is_live() && mounted.is_none())
                || r.agent
                    .as_deref()
                    .is_none_or(|a| a.is_empty() || a == "env");
            let detail = if needs_detail {
                self.get_terminal(&r.address).ok()
            } else {
                None
            };

            let attachment = if let Some((sp, tb)) = mounted {
                SessionAttachment::Mounted {
                    workspace_id: sp.clone(),
                    tab_id: tb.clone(),
                }
            } else if liveness.is_live()
                && let Some(label_space) = detail
                    .as_ref()
                    .and_then(|d| d.labels.get("herdr.space"))
                    .or_else(|| r.labels.get("herdr.space"))
                    .map(String::as_str)
                    .filter(|s| !s.trim().is_empty())
            {
                SessionAttachment::LabeledUnmounted {
                    workspace_id: label_space.to_owned(),
                }
            } else {
                SessionAttachment::Detached
            };
            let agent = resolve_row_agent(&r, detail.as_ref());
            out.push(SessionInfo {
                id: r.address.clone(),
                label: r.name.unwrap_or_default(),
                cwd: PathBuf::from(r.cwd),
                foreground_cwd: None,
                agent,
                status: parse_agent_status(r.status.as_ref()),
                liveness,
                attachment,
                parent_id: r.parent,
                turn: r.turn,
            });
        }
        Ok(out)
    }
}

fn resolve_ancestor_space(start_id: &str, by_id: &BTreeMap<String, SessionInfo>) -> Option<String> {
    let mut seen = BTreeSet::new();
    let mut cur = by_id.get(start_id)?.parent_id.as_deref();
    while let Some(pid) = cur {
        if !seen.insert(pid) {
            break;
        }
        let parent = by_id.get(pid)?;
        if let Some(ws) = parent.workspace_id() {
            return Some(ws.to_owned());
        }
        cur = parent.parent_id.as_deref();
    }
    None
}

/// Sanitize any worker/job label to a valid `hc --name` identifier (`1..=32` of `[a-z0-9_-]`).
pub fn sanitize_hc_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' || lower == '-' {
            out.push(lower);
            prev_dash = lower == '-';
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 32 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "worker".to_owned()
    } else {
        trimmed
    }
}

fn expand_home_prefix(raw: &str, home: &str) -> String {
    let trimmed_home = home.trim_end_matches('/');
    if let Some(rest) = raw.strip_prefix("~/") {
        if trimmed_home.is_empty() {
            raw.to_owned()
        } else {
            format!("{trimmed_home}/{rest}")
        }
    } else if raw == "~" {
        if trimmed_home.is_empty() {
            raw.to_owned()
        } else {
            trimmed_home.to_owned()
        }
    } else {
        raw.to_owned()
    }
}

fn load_bot_space_ids(bot_state_path: Option<&str>) -> BTreeSet<String> {
    let state_path = if let Ok(env_path) = std::env::var("HERDR_BOTS_STATE")
        && !env_path.trim().is_empty()
    {
        PathBuf::from(env_path)
    } else if let Some(cfg_path) = bot_state_path.map(str::trim).filter(|s| !s.is_empty()) {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(expand_home_prefix(cfg_path, &home))
    } else {
        return BTreeSet::new();
    };
    let Ok(raw) = std::fs::read_to_string(state_path) else {
        return BTreeSet::new();
    };
    parse_bot_space_ids(&raw)
}

pub fn parse_bot_space_ids(raw: &str) -> BTreeSet<String> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return BTreeSet::new();
    };
    let mut ids = BTreeSet::new();
    if let Some(arr) = val.get("bot_space_ids").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str()
                && !s.is_empty()
            {
                ids.insert(s.to_owned());
            }
        }
    }
    if let Some(bots) = val.get("bots").and_then(|v| v.as_object()) {
        for entry in bots.values() {
            if let Some(s) = entry.get("space_id").and_then(|v| v.as_str())
                && !s.is_empty()
            {
                ids.insert(s.to_owned());
            }
        }
    }
    ids
}

#[derive(Debug)]
enum AppLayoutProbe {
    Reachable(Vec<AppSpace>),
    Unavailable(String),
    ProtocolError(String),
}

#[derive(Debug, Deserialize)]
struct HcLsEnvelope {
    #[serde(default)]
    terminals: Vec<HcLsRow>,
}

#[derive(Debug, Deserialize)]
struct HcLsRow {
    address: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    status: Option<serde_json::Value>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    turn: Option<u64>,
}

impl HcLsRow {
    fn liveness(&self) -> SessionLiveness {
        if self.state.is_empty() || self.state == "live" {
            SessionLiveness::Live
        } else {
            SessionLiveness::Finished {
                exit_code: self.exit_code,
                reason: self.reason.clone().or_else(|| Some(self.state.clone())),
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct HcForeground {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HcTerminalDetail {
    address: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    status: Option<serde_json::Value>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    foreground: Option<HcForeground>,
    #[serde(default)]
    turn: Option<u64>,
}

impl HcTerminalDetail {
    fn is_live(&self) -> bool {
        self.state.is_empty() || self.state == "live"
    }

    fn liveness(&self) -> SessionLiveness {
        if self.is_live() {
            SessionLiveness::Live
        } else {
            SessionLiveness::Finished {
                exit_code: self.exit_code,
                reason: self.reason.clone().or_else(|| Some(self.state.clone())),
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct AppLsResponse {
    #[serde(default)]
    spaces: Vec<AppSpace>,
}

#[derive(Debug, Deserialize)]
struct AppSpace {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    tabs: Vec<AppTab>,
}

#[derive(Debug, Deserialize)]
struct AppTab {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    terminals: Vec<AppTerminalRef>,
}

#[derive(Debug, Deserialize)]
struct AppTerminalRef {
    terminal: String,
}

trait AgentStatusExt {
    fn or_fallback(self, fallback: AgentStatus) -> AgentStatus;
}

impl AgentStatusExt for AgentStatus {
    fn or_fallback(self, fallback: AgentStatus) -> AgentStatus {
        if self == AgentStatus::Unknown {
            fallback
        } else {
            self
        }
    }
}

/// Strips ANSI CSI/OSC escape sequences so startup blocker detection works cleanly on raw PTY text.
pub fn strip_ansi(raw: &str) -> String {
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

/// Pure detector for interactive startup dialogs and fatal provider/model/auth/quota errors
/// that block unattended agent launches across Codex, Claude Code, `OpenCode`, and Antigravity.
pub fn detect_startup_blocker(screen: &str) -> Option<StartupBlockerKind> {
    let stripped = strip_ansi(screen);
    let clean = stripped.to_ascii_lowercase();
    let claude_trust = (clean.contains("quick safety check")
        && clean.contains("trust this folder"))
        || (clean.contains("yes, i trust this folder") && clean.contains("no, exit"))
        || clean.contains("do you trust the files in this folder");
    let codex_trust = clean.contains("do you trust the contents of this directory")
        || (clean.contains("trust this directory") && clean.contains("don't trust"));
    let agy_trust = clean.contains("do you trust the contents of this project")
        || clean
            .contains("antigravity cli requires permission to read, edit, and execute files here");
    if claude_trust || codex_trust || agy_trust {
        return Some(StartupBlockerKind::WorkspaceTrustPrompt);
    }
    detect_session_fatal_error(&stripped).map(|(kind, _)| StartupBlockerKind::from(kind))
}

fn screen_excerpt(screen: &str, max_lines: usize) -> String {
    let clean = strip_ansi(screen);
    let non_empty: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(max_lines);
    non_empty[start..].join(" | ")
}

fn resolve_row_agent(row: &HcLsRow, detail: Option<&HcTerminalDetail>) -> Option<String> {
    if let Some(client) = detail
        .and_then(|d| d.labels.get("fleet.client"))
        .or_else(|| row.labels.get("fleet.client"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Some(client.to_owned());
    }
    if let Some(extracted) = detail.and_then(extract_client_name) {
        return Some(extracted);
    }
    row.agent
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "env")
        .map(str::to_owned)
        .or_else(|| row.agent.clone())
}

fn parse_agent_status(status: Option<&serde_json::Value>) -> AgentStatus {
    let word = match status {
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(serde_json::Value::Object(map)) => map.get("state").and_then(|v| v.as_str()),
        _ => None,
    };
    match word {
        Some("working") => AgentStatus::Working,
        Some("blocked" | "error") => AgentStatus::Blocked,
        Some("idle") => AgentStatus::Idle,
        Some("done") => AgentStatus::Done,
        _ => AgentStatus::Unknown,
    }
}

/// Builds a canonical `PATH` for spawned workers so they never inherit `herdr-core`'s
/// stripped 54-byte systemd `PATH`. Places existing configured `extra_path` directories
/// ahead of `mise/shims`, `~/.local/bin`, `~/.cargo/bin`, `~/.dotnet`, and preserved caller entries.
pub fn build_canonical_path(
    home: &str,
    current_path: Option<&str>,
    extra_path: &[String],
) -> String {
    let trimmed_home = home.trim_end_matches('/');
    let mut parts: Vec<String> = Vec::new();
    let mut push_unique = |entry: &str| {
        let clean = entry.trim();
        if !clean.is_empty() && !parts.iter().any(|p| p == clean) {
            parts.push(clean.to_owned());
        }
    };

    for raw in extra_path {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dir = expand_home_prefix(trimmed, trimmed_home);
        if Path::new(&dir).is_dir() {
            push_unique(&dir);
        }
    }

    if !trimmed_home.is_empty() {
        for dir in fleet_core::paths::HOME_TOOL_DIRS {
            push_unique(&format!("{trimmed_home}/{dir}"));
        }
    }
    if let Some(cur) = current_path {
        for seg in cur.split(':') {
            push_unique(seg);
        }
    }
    for sys in ["/usr/local/bin", "/usr/bin", "/bin"] {
        push_unique(sys);
    }
    parts.join(":")
}

pub fn current_canonical_path(extra_path: &[String]) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let cur = std::env::var("PATH").ok();
    build_canonical_path(&home, cur.as_deref(), extra_path)
}

fn extract_client_name(detail: &HcTerminalDetail) -> Option<String> {
    if let Some(fg) = detail
        .foreground
        .as_ref()
        .and_then(|f| f.name.as_deref())
        .filter(|s| !s.is_empty() && !matches!(*s, "bash" | "zsh" | "sh" | "fish" | "dash"))
    {
        return Some(fg.to_owned());
    }
    if let Some(agent) = detail
        .agent
        .as_deref()
        .filter(|s| !s.is_empty() && !matches!(*s, "bash" | "zsh" | "sh" | "fish" | "dash" | "env"))
    {
        return Some(agent.to_owned());
    }
    let mut idx = 0;
    if let Some(first) = detail.argv.first() {
        let base = Path::new(first)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(first);
        if base == "env" {
            idx = 1;
            while idx < detail.argv.len() && detail.argv[idx].contains('=') {
                idx += 1;
            }
        }
    }
    if let Some(exe) = detail.argv.get(idx) {
        let base = Path::new(exe)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(exe);
        if !matches!(base, "bash" | "zsh" | "sh" | "fish" | "dash" | "env") {
            return Some(base.to_owned());
        }
    }
    None
}

impl<R: HerdrRunner> SessionHost for HerdrSessionHost<R> {
    fn name(&self) -> &'static str {
        "herdr"
    }

    fn list_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError> {
        self.list_sessions_filtered(false)
    }

    fn list_all_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError> {
        self.list_sessions_filtered(true)
    }

    fn resolve_workspace(
        &self,
        hint: Option<&str>,
        cwd: &Path,
        caller_session: Option<&str>,
    ) -> Result<Option<String>, SessionHostError> {
        let app_spaces = self.load_app_spaces();

        // 1. Explicit hint (space ID or space name).
        if let Some(raw_hint) = hint.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(ref spaces) = app_spaces {
                if let Some(found) = spaces
                    .iter()
                    .find(|s| s.id == raw_hint || s.name.trim() == raw_hint)
                {
                    return Ok(Some(found.id.clone()));
                }
                return Err(SessionHostError::Protocol(format!(
                    "unknown Herdr space '{raw_hint}'"
                )));
            }
            return Ok(Some(raw_hint.to_owned()));
        }

        // 2. Caller's own terminal labels (`herdr.space` -> `herdr.lead.space` -> `herdr.coordinator.space` -> `herdr.task.space`).
        if let Some(caller) = caller_session.map(str::trim).filter(|s| !s.is_empty())
            && let Ok(detail) = self.get_terminal(caller)
        {
            for key in [
                "herdr.space",
                "herdr.lead.space",
                "herdr.coordinator.space",
                "herdr.task.space",
            ] {
                if let Some(sp) = detail.labels.get(key).filter(|v| !v.trim().is_empty()) {
                    return Ok(Some(sp.clone()));
                }
            }
            if let Some(ref spaces) = app_spaces {
                for sp in spaces {
                    if sp
                        .tabs
                        .iter()
                        .any(|t| t.terminals.iter().any(|x| x.terminal == caller))
                    {
                        return Ok(Some(sp.id.clone()));
                    }
                }
            }
        }

        // 3. Longest matching non-bot local space folder prefix for `cwd`, else active user space.
        if let Some(spaces) = app_spaces {
            let user_spaces: Vec<&AppSpace> = spaces
                .iter()
                .filter(|s| {
                    !s.id.is_empty() && !self.bot_space_ids.contains(&s.id) && s.machine.is_none()
                })
                .collect();
            let norm_cwd = cwd.to_string_lossy().trim_end_matches('/').to_owned();
            let mut best: Option<(usize, &AppSpace)> = None;
            for sp in &user_spaces {
                let folder = sp.folder.trim_end_matches('/');
                if !folder.is_empty()
                    && (norm_cwd == folder || norm_cwd.starts_with(&format!("{folder}/")))
                    && best.is_none_or(|(len, _)| folder.len() > len)
                {
                    best = Some((folder.len(), *sp));
                }
            }
            if let Some((_, sp)) = best {
                return Ok(Some(sp.id.clone()));
            }
            if let Some(active) = user_spaces.iter().find(|s| s.active) {
                return Ok(Some(active.id.clone()));
            }
            if let Some(first) = user_spaces.first() {
                return Ok(Some(first.id.clone()));
            }
        }

        Ok(None)
    }

    fn current_client(&self, caller_session: &str) -> Option<String> {
        let detail = self.get_terminal(caller_session).ok()?;
        extract_client_name(&detail)
    }

    #[allow(clippy::too_many_lines)]
    fn create_session(&self, req: &CreateSessionRequest) -> Result<SessionInfo, SessionHostError> {
        let space_id = self.resolve_workspace(
            req.workspace_hint.as_deref(),
            &req.cwd,
            req.parent_session.as_deref(),
        )?;
        let hidden_opt_out = req.metadata.get("fleet.hidden").map(String::as_str) == Some("1");
        let target_space = if hidden_opt_out {
            None
        } else {
            Some(space_id.ok_or_else(|| {
                SessionHostError::Protocol(
                    "cannot spawn visible Herdr terminal: no Herdr space resolved (pass --space <name|id>)".to_owned(),
                )
            })?)
        };

        let cwd = req.cwd.to_string_lossy().into_owned();
        let hc_name = sanitize_hc_name(&req.label);
        let mut args: Vec<String> = vec![
            "run".to_owned(),
            "--bg".to_owned(),
            "--json".to_owned(),
            "--keep".to_owned(),
            "--cwd".to_owned(),
            cwd,
            "--name".to_owned(),
            hc_name,
        ];

        if let Some(ref sp) = target_space {
            args.push("--label".to_owned());
            args.push(format!("herdr.space={sp}"));
        }
        for (k, v) in &req.metadata {
            if k == "fleet.hidden" || k == "herdr.space" {
                continue;
            }
            args.push("--label".to_owned());
            args.push(format!("{k}={v}"));
        }
        if let Some(ref parent) = req.parent_session
            && !parent.trim().is_empty()
        {
            args.push("--parent".to_owned());
            args.push(parent.clone());
            args.push("--outlive-parent".to_owned());
            // Suppress un-debounced unsolicited parent notes; ChildWakeWatcher
            // owns debounced done/blocked/exit wakeups for spawned workers.
            args.push("--no-notify".to_owned());
        } else {
            args.push("--no-parent".to_owned());
        }
        args.push("--".to_owned());
        let already_env = req.command.first().is_some_and(|first| {
            let base = Path::new(first)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(first);
            base == "env"
        });
        if !req.command.is_empty() && !already_env {
            args.push("env".to_owned());
            args.push(format!("PATH={}", current_canonical_path(&self.extra_path)));
            if let Some(trace_id) = req
                .metadata
                .get("fleet.trace_id")
                .map(String::as_str)
                .filter(|v| !v.is_empty())
            {
                args.push(format!("FLEET_TRACE_ID={trace_id}"));
            }
            for (k, v) in &req.env {
                if !k.trim().is_empty() {
                    args.push(format!("{k}={v}"));
                }
            }
        }
        args.extend(req.command.iter().cloned());

        let raw = self.runner.run_core(&args)?;
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| SessionHostError::Protocol(format!("invalid hc run JSON: {e}")))?;
        let address = parsed
            .get("terminal")
            .and_then(|t| t.get("address"))
            .or_else(|| parsed.get("address"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                SessionHostError::Protocol("hc run returned no terminal address".to_owned())
            })?
            .to_owned();

        let attachment = if let Some(ref sp) = target_space {
            let tab_id = self.verify_and_name_attachment(&address, sp, Some(&req.label), false)?;
            SessionAttachment::Mounted {
                workspace_id: sp.clone(),
                tab_id,
            }
        } else {
            SessionAttachment::Detached
        };

        let observed_status = self.verify_startup_readiness(&address, target_space.as_deref())?;
        let agent = req
            .metadata
            .get("fleet.client")
            .cloned()
            .or_else(|| req.command.first().cloned());

        Ok(SessionInfo {
            id: address,
            label: req.label.clone(),
            cwd: req.cwd.clone(),
            foreground_cwd: Some(req.cwd.clone()),
            agent,
            status: observed_status,
            liveness: SessionLiveness::Live,
            attachment,
            parent_id: req.parent_session.clone(),
            turn: Some(0),
        })
    }

    fn attach_session(
        &self,
        session_id: &str,
        workspace_id: &str,
        title: Option<&str>,
    ) -> Result<SessionInfo, SessionHostError> {
        let resolved = self
            .resolve_workspace(Some(workspace_id), Path::new("."), None)?
            .ok_or_else(|| {
                SessionHostError::Protocol(format!("unknown Herdr space '{workspace_id}'"))
            })?;
        let detail = self.get_terminal(session_id)?;
        let effective_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(detail.name.as_deref());
        let tab_id =
            self.verify_and_name_attachment(&detail.address, &resolved, effective_title, true)?;
        let agent = detail
            .labels
            .get("fleet.client")
            .cloned()
            .or_else(|| extract_client_name(&detail))
            .or(detail.agent.clone());
        Ok(SessionInfo {
            id: detail.address.clone(),
            label: effective_title.unwrap_or_default().to_owned(),
            cwd: PathBuf::from(&detail.cwd),
            foreground_cwd: detail
                .foreground
                .as_ref()
                .and_then(|f| f.cwd.as_deref())
                .map(PathBuf::from),
            agent,
            status: parse_agent_status(detail.status.as_ref()),
            liveness: detail.liveness(),
            attachment: SessionAttachment::Mounted {
                workspace_id: resolved,
                tab_id,
            },
            parent_id: detail.parent,
            turn: detail.turn,
        })
    }

    fn send_prompt(&self, session_id: &str, text: &str) -> Result<(), SessionHostError> {
        let _ = self.run_core(&["send", session_id, text])?;
        Ok(())
    }

    fn send_signal(&self, session_id: &str, signal: &FleetSignal) -> Result<(), SessionHostError> {
        let payload = serde_json::to_string(signal)
            .map_err(|e| SessionHostError::Protocol(format!("serialize signal: {e}")))?;
        let message = format!("[fleet-signal] {payload}");
        self.send_prompt(session_id, &message)
    }

    fn close_session(&self, session_id: &str) -> Result<(), SessionHostError> {
        let detail = self.get_terminal(session_id)?;
        if detail.is_live() {
            let _ = self.run_core(&["kill", session_id])?;
        }
        for attempt in 0..8 {
            match self.run_core(&["rm", session_id]) {
                Ok(_) | Err(SessionHostError::NotFound(_)) => break,
                Err(_) if attempt + 1 < 8 => self.runner.sleep(Duration::from_millis(100)),
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn set_label(
        &self,
        session_id: &str,
        key: &str,
        value: Option<&str>,
    ) -> Result<(), SessionHostError> {
        let clean = value.map(str::trim).unwrap_or_default();
        let arg = format!("{key}={clean}");
        let _ = self.run_core(&["label", session_id, &arg])?;
        Ok(())
    }

    fn get_label(&self, session_id: &str, key: &str) -> Result<Option<String>, SessionHostError> {
        let detail = self.get_terminal(session_id)?;
        Ok(detail.labels.get(key).cloned())
    }

    fn read_screen(&self, session_id: &str, lines: usize) -> Result<String, SessionHostError> {
        let count = lines.max(1).to_string();
        self.run_core(&["read", session_id, "--lines", &count])
    }

    fn attach_orphans(
        &self,
        workspace_filter: Option<&str>,
    ) -> Result<Vec<SessionInfo>, SessionHostError> {
        HerdrSessionHost::attach_orphans(self, workspace_filter)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    enum AppMode {
        #[default]
        Reachable,
        Unavailable,
        RenameFails,
    }

    #[derive(Debug, Default)]
    struct SimHostState {
        next_tid: u32,
        next_tab: u32,
        spaces: BTreeMap<String, (String, String, bool)>, // id -> (name, folder, active)
        terminals: BTreeMap<String, SimTerm>,
        tabs: BTreeMap<String, (String, String, String)>, // tab_id -> (space_id, name, terminal_id)
        rm_fail_remaining: u32,
        rm_calls: Vec<String>,
        kill_calls: Vec<String>,
        send_calls: Vec<Vec<String>>,
        last_run_args: Vec<String>,
        last_run_cmd: Vec<String>,
        app_mode: AppMode,
        next_spawn_screen: Option<String>,
        next_spawn_early_exit: Option<i32>,
    }

    #[derive(Debug, Clone)]
    struct SimTerm {
        address: String,
        name: String,
        cwd: String,
        agent: String,
        parent: Option<String>,
        labels: BTreeMap<String, String>,
        state: String,
        exit_code: Option<i32>,
        reason: Option<String>,
        status: Option<String>,
        screen: String,
    }

    #[derive(Debug)]
    struct SimHerdrRunner {
        state: Mutex<SimHostState>,
    }

    impl SimHerdrRunner {
        fn new() -> Self {
            let mut st = SimHostState::default();
            st.spaces.insert(
                "sp-fleet".to_owned(),
                ("fleet".to_owned(), "/work/fleet".to_owned(), true),
            );
            st.spaces.insert(
                "sp-bot".to_owned(),
                ("gd-sre".to_owned(), "/work/fleet".to_owned(), false),
            );
            st.terminals.insert(
                "t1".to_owned(),
                SimTerm {
                    address: "t1".to_owned(),
                    name: "lead".to_owned(),
                    cwd: "/work/fleet".to_owned(),
                    agent: "antigravity".to_owned(),
                    parent: None,
                    labels: BTreeMap::from([("herdr.space".to_owned(), "sp-fleet".to_owned())]),
                    state: "live".to_owned(),
                    exit_code: None,
                    reason: None,
                    status: Some("working".to_owned()),
                    screen: String::new(),
                },
            );
            st.tabs.insert(
                "tb1".to_owned(),
                ("sp-fleet".to_owned(), "1".to_owned(), "t1".to_owned()),
            );
            Self {
                state: Mutex::new(st),
            }
        }

        fn add_unattached_child(&self, addr: &str, name: &str, parent: &str) {
            if let Ok(mut st) = self.state.lock() {
                st.terminals.insert(
                    addr.to_owned(),
                    SimTerm {
                        address: addr.to_owned(),
                        name: name.to_owned(),
                        cwd: "/work/fleet".to_owned(),
                        agent: "codex".to_owned(),
                        parent: Some(parent.to_owned()),
                        labels: BTreeMap::new(),
                        state: "live".to_owned(),
                        exit_code: None,
                        reason: None,
                        status: Some("working".to_owned()),
                        screen: String::new(),
                    },
                );
            }
        }

        fn add_labeled_unmounted_child(&self, addr: &str, name: &str, parent: &str, space: &str) {
            if let Ok(mut st) = self.state.lock() {
                st.terminals.insert(
                    addr.to_owned(),
                    SimTerm {
                        address: addr.to_owned(),
                        name: name.to_owned(),
                        cwd: "/work/fleet".to_owned(),
                        agent: "env".to_owned(),
                        parent: Some(parent.to_owned()),
                        labels: BTreeMap::from([
                            ("herdr.space".to_owned(), space.to_owned()),
                            ("fleet.client".to_owned(), "claude".to_owned()),
                        ]),
                        state: "live".to_owned(),
                        exit_code: None,
                        reason: None,
                        status: None,
                        screen: String::new(),
                    },
                );
            }
        }

        fn add_finished_child(&self, addr: &str, name: &str, parent: &str, exit_code: i32) {
            if let Ok(mut st) = self.state.lock() {
                st.terminals.insert(
                    addr.to_owned(),
                    SimTerm {
                        address: addr.to_owned(),
                        name: name.to_owned(),
                        cwd: "/work/fleet".to_owned(),
                        agent: "env".to_owned(),
                        parent: Some(parent.to_owned()),
                        labels: BTreeMap::from([
                            ("herdr.space".to_owned(), "sp-fleet".to_owned()),
                            ("fleet.client".to_owned(), "claude".to_owned()),
                        ]),
                        state: "finished".to_owned(),
                        exit_code: Some(exit_code),
                        reason: Some("exited".to_owned()),
                        status: None,
                        screen: "Quick safety check\n❯ No, exit".to_owned(),
                    },
                );
            }
        }

        fn ensure_tab_for_space(st: &mut SimHostState, addr: &str, space_id: &str) {
            if st
                .tabs
                .values()
                .any(|(sp, _, t)| sp == space_id && t == addr)
            {
                return;
            }
            st.next_tab += 1;
            let tid = format!("tb{}", st.next_tab + 1);
            let num = (st.next_tab + 1).to_string();
            st.tabs
                .insert(tid, (space_id.to_owned(), num, addr.to_owned()));
        }
    }

    impl HerdrRunner for SimHerdrRunner {
        #[allow(clippy::too_many_lines)]
        fn run_core(&self, args: &[String]) -> Result<String, SessionHostError> {
            let mut st = self
                .state
                .lock()
                .map_err(|_| SessionHostError::Unavailable("lock poisoned".to_owned()))?;
            match args.first().map(String::as_str) {
                Some("ls") => {
                    let include_all = args.iter().any(|a| a == "--all");
                    let terms: Vec<serde_json::Value> = st
                        .terminals
                        .values()
                        .filter(|t| include_all || t.state == "live")
                        .map(|t| {
                            // Matches real `hc ls --json` wire schema: omits `labels` (only `hc get` returns labels).
                            serde_json::json!({
                                "address": t.address,
                                "name": t.name,
                                "cwd": t.cwd,
                                "agent": t.agent,
                                "parent": t.parent,
                                "state": t.state,
                                "exit_code": t.exit_code,
                                "reason": t.reason,
                                "status": t.status,
                            })
                        })
                        .collect();
                    Ok(serde_json::json!({"terminals": terms}).to_string())
                }
                Some("get") => {
                    let id = args.get(1).map(String::as_str).unwrap_or_default();
                    let t = st
                        .terminals
                        .get(id)
                        .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                    Ok(serde_json::json!({
                        "address": t.address,
                        "name": t.name,
                        "cwd": t.cwd,
                        "agent": t.agent,
                        "parent": t.parent,
                        "state": t.state,
                        "exit_code": t.exit_code,
                        "reason": t.reason,
                        "status": t.status,
                        "labels": t.labels,
                    })
                    .to_string())
                }
                Some("read") => {
                    let id = args.get(1).map(String::as_str).unwrap_or_default();
                    let t = st
                        .terminals
                        .get(id)
                        .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                    Ok(t.screen.clone())
                }
                Some("run") => {
                    st.next_tid += 1;
                    let addr = format!("t{}", st.next_tid + 10);
                    let mut name = String::new();
                    let mut cwd = "/tmp".to_owned();
                    let mut parent = None;
                    let mut labels = BTreeMap::new();
                    let mut i = 1;
                    let mut cmd = Vec::new();
                    while i < args.len() {
                        match args[i].as_str() {
                            "--name" => {
                                name = args.get(i + 1).cloned().unwrap_or_default();
                                i += 2;
                            }
                            "--cwd" => {
                                cwd = args.get(i + 1).cloned().unwrap_or_default();
                                i += 2;
                            }
                            "--parent" => {
                                parent = args.get(i + 1).cloned();
                                i += 2;
                            }
                            "--label" => {
                                if let Some(kv) = args.get(i + 1)
                                    && let Some((k, v)) = kv.split_once('=')
                                {
                                    labels.insert(k.to_owned(), v.to_owned());
                                }
                                i += 2;
                            }
                            "--" => {
                                cmd = args[i + 1..].to_vec();
                                break;
                            }
                            _ => i += 1,
                        }
                    }
                    let agent = cmd.first().cloned().unwrap_or_else(|| "sh".to_owned());
                    st.last_run_args = args.to_vec();
                    st.last_run_cmd = cmd;
                    let maybe_sp = labels.get("herdr.space").cloned();
                    let screen = st.next_spawn_screen.take().unwrap_or_default();
                    let early_exit = st.next_spawn_early_exit.take();
                    let (state, exit_code, reason, status) = match early_exit {
                        Some(code) => (
                            "finished".to_owned(),
                            Some(code),
                            Some("exited".to_owned()),
                            None,
                        ),
                        None if !screen.is_empty() => ("live".to_owned(), None, None, None),
                        None => ("live".to_owned(), None, None, Some("working".to_owned())),
                    };
                    st.terminals.insert(
                        addr.clone(),
                        SimTerm {
                            address: addr.clone(),
                            name,
                            cwd,
                            agent,
                            parent,
                            labels,
                            state,
                            exit_code,
                            reason,
                            status,
                            screen,
                        },
                    );
                    if let Some(sp) = maybe_sp
                        && early_exit.is_none()
                    {
                        Self::ensure_tab_for_space(&mut st, &addr, &sp);
                    }
                    Ok(serde_json::json!({"address": addr}).to_string())
                }
                Some("label") => {
                    let id = args
                        .get(1)
                        .map(String::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let kv = args.get(2).map(String::as_str).unwrap_or_default();
                    let (k, v) = kv
                        .split_once('=')
                        .ok_or_else(|| SessionHostError::Protocol("bad label".to_owned()))?;
                    let t = st
                        .terminals
                        .get_mut(&id)
                        .ok_or_else(|| SessionHostError::NotFound(id.clone()))?;
                    if v.is_empty() {
                        t.labels.remove(k);
                    } else {
                        t.labels.insert(k.to_owned(), v.to_owned());
                        if k == "herdr.space" {
                            Self::ensure_tab_for_space(&mut st, &id, v);
                        }
                    }
                    Ok("{}".to_owned())
                }
                Some("kill") => {
                    let id = args.get(1).map(String::as_str).unwrap_or_default();
                    st.kill_calls.push(id.to_owned());
                    let term = st
                        .terminals
                        .get_mut(id)
                        .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                    term.state = "finished".to_owned();
                    st.tabs.retain(|_, (_, _, t)| t != id);
                    Ok("{}".to_owned())
                }
                Some("rm") => {
                    let id = args.get(1).map(String::as_str).unwrap_or_default();
                    st.rm_calls.push(id.to_owned());
                    if st.rm_fail_remaining > 0 {
                        st.rm_fail_remaining -= 1;
                        return Err(SessionHostError::Protocol(
                            "terminal still finishing".to_owned(),
                        ));
                    }
                    st.terminals
                        .remove(id)
                        .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                    Ok("{}".to_owned())
                }
                Some("send") => {
                    st.send_calls.push(args.to_vec());
                    Ok("{}".to_owned())
                }
                _ => Err(SessionHostError::Protocol(format!(
                    "unexpected hc args: {args:?}"
                ))),
            }
        }

        fn run_app(&self, args: &[String]) -> Result<String, SessionHostError> {
            let mut st = self
                .state
                .lock()
                .map_err(|_| SessionHostError::Unavailable("lock poisoned".to_owned()))?;
            if st.app_mode == AppMode::Unavailable {
                return Err(SessionHostError::Unavailable(
                    "herdr-app socket not running".to_owned(),
                ));
            }
            match args.first().map(String::as_str) {
                Some("ls") => {
                    let spaces: Vec<serde_json::Value> = st
                        .spaces
                        .iter()
                        .map(|(id, (name, folder, active))| {
                            let tabs: Vec<serde_json::Value> = st
                                .tabs
                                .iter()
                                .filter(|(_, (sp, _, _))| sp == id)
                                .map(|(tid, (_, tname, term))| {
                                    serde_json::json!({
                                        "id": tid,
                                        "name": tname,
                                        "terminals": [{"terminal": term}],
                                    })
                                })
                                .collect();
                            serde_json::json!({
                                "id": id,
                                "name": name,
                                "folder": folder,
                                "active": active,
                                "tabs": tabs,
                            })
                        })
                        .collect();
                    Ok(serde_json::json!({"spaces": spaces}).to_string())
                }
                Some("do") if args.get(1).map(String::as_str) == Some("tab.rename") => {
                    if st.app_mode == AppMode::RenameFails {
                        return Err(SessionHostError::Protocol("tab.rename rejected".to_owned()));
                    }
                    let tid = args.get(3).map(String::as_str).unwrap_or_default();
                    let name = args.get(5).map(String::as_str).unwrap_or_default();
                    if let Some(entry) = st.tabs.get_mut(tid) {
                        entry.1 = name.to_owned();
                    }
                    Ok(serde_json::json!({"ok": true}).to_string())
                }
                _ => Err(SessionHostError::Protocol(format!(
                    "unexpected herdr-app args: {args:?}"
                ))),
            }
        }

        fn sleep(&self, _dur: Duration) {}
    }

    #[test]
    fn herdr_host_creates_attached_named_tab_and_repairs_orphans()
    -> Result<(), Box<dyn std::error::Error>> {
        let runner = SimHerdrRunner::new();
        runner.add_unattached_child("t99", "verify-bay-history", "t1");
        let host = HerdrSessionHost::with_runner(runner, BTreeSet::from(["sp-bot".to_owned()]));

        // Spawning from caller t1 automatically resolves sp-fleet, attaches, and renames the tab.
        let created = host.create_session(&CreateSessionRequest {
            label: "verify-central-vms".to_owned(),
            cwd: PathBuf::from("/work/fleet"),
            workspace_hint: None,
            parent_session: Some("t1".to_owned()),
            command: vec![
                "agy".to_owned(),
                "--prompt-interactive".to_owned(),
                "check".to_owned(),
            ],
            env: BTreeMap::new(),
            metadata: BTreeMap::from([("fleet.client".to_owned(), "agy".to_owned())]),
        })?;
        assert!(created.is_attached());
        assert_eq!(created.workspace_id(), Some("sp-fleet"));
        assert!(created.tab_id().is_some());

        // Orphan repair finds t99 (unattached child of t1) and attaches it to sp-fleet.
        let repaired = host.attach_orphans(None)?;
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0].id, "t99");
        assert_eq!(repaired[0].workspace_id(), Some("sp-fleet"));
        assert!(repaired[0].is_attached());

        // Re-running orphan repair is a no-op (idempotent).
        assert_eq!(host.attach_orphans(None)?.len(), 0);
        Ok(())
    }

    #[test]
    fn herdr_host_close_session_kills_and_retries_rm() -> Result<(), Box<dyn std::error::Error>> {
        let runner = std::sync::Arc::new(SimHerdrRunner::new());
        runner.add_unattached_child("t55", "done-worker", "t1");
        if let Ok(mut st) = runner.state.lock() {
            st.rm_fail_remaining = 2;
        }
        let host = HerdrSessionHost::with_runner(
            std::sync::Arc::clone(&runner),
            BTreeSet::from(["sp-bot".to_owned()]),
        );

        host.close_session("t55")?;

        let st = runner
            .state
            .lock()
            .map_err(|_| "mock lock poisoned".to_owned())?;
        assert!(!st.terminals.contains_key("t55"));
        assert_eq!(st.rm_calls, vec!["t55", "t55", "t55"]);
        drop(st);

        assert!(matches!(
            host.close_session("t55"),
            Err(SessionHostError::NotFound(_))
        ));
        Ok(())
    }

    #[test]
    fn canonical_path_injected_on_herdr_spawn_and_client_name_preserved()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_home = tempfile::tempdir()?;
        let home_str = temp_home.path().to_string_lossy().into_owned();
        let stripped = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
        let built = build_canonical_path(
            &home_str,
            Some(&format!(
                "{home_str}/.local/share/mise/installs/bun/1.2/bin:{stripped}"
            )),
            &[],
        );
        for required in [
            format!("{home_str}/.local/share/mise/shims"),
            format!("{home_str}/.local/bin"),
            format!("{home_str}/.cargo/bin"),
            format!("{home_str}/.dotnet"),
            format!("{home_str}/.local/share/mise/installs/bun/1.2/bin"),
            "/usr/bin".to_owned(),
        ] {
            assert!(
                built.split(':').any(|s| s == required),
                "missing {required} in {built}"
            );
        }

        let runner = std::sync::Arc::new(SimHerdrRunner::new());
        let host = HerdrSessionHost::with_runner(
            std::sync::Arc::clone(&runner),
            BTreeSet::from(["sp-bot".to_owned()]),
        );
        let created = host.create_session(&CreateSessionRequest {
            label: "path-check".to_owned(),
            cwd: PathBuf::from("/work/fleet"),
            workspace_hint: Some("sp-fleet".to_owned()),
            parent_session: Some("t1".to_owned()),
            command: vec![
                "agy".to_owned(),
                "--prompt-interactive".to_owned(),
                "hi".to_owned(),
            ],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        assert_eq!(created.agent.as_deref(), Some("agy"));

        let st = runner
            .state
            .lock()
            .map_err(|_| "sim lock poisoned".to_owned())?;
        assert_eq!(st.last_run_cmd.first().map(String::as_str), Some("env"));
        let path_arg = st
            .last_run_cmd
            .get(1)
            .map(String::as_str)
            .unwrap_or_default();
        assert!(path_arg.starts_with("PATH="), "got {path_arg}");
        assert!(path_arg.contains("/.local/share/mise/shims"));
        assert!(path_arg.contains("/.local/bin"));
        assert!(path_arg.contains("/.cargo/bin"));
        assert!(path_arg.contains("/.dotnet"));
        assert_eq!(st.last_run_cmd.get(2).map(String::as_str), Some("agy"));

        let detail = HcTerminalDetail {
            address: "t99".to_owned(),
            name: Some("path-check".to_owned()),
            cwd: "/work/fleet".to_owned(),
            agent: Some("env".to_owned()),
            argv: st.last_run_cmd.clone(),
            parent: Some("t1".to_owned()),
            state: "live".to_owned(),
            exit_code: None,
            reason: None,
            status: None,
            labels: BTreeMap::new(),
            foreground: None,
            turn: None,
        };
        assert_eq!(extract_client_name(&detail).as_deref(), Some("agy"));
        Ok(())
    }

    #[test]
    fn canonical_path_places_configured_extra_path_dirs_ahead_of_mise_shims()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_home = tempfile::tempdir()?;
        let home_str = temp_home.path().to_string_lossy().into_owned();
        let extra_one = format!("{home_str}/tools/shims-a");
        let extra_two = format!("{home_str}/tools/shims-b");
        let mise_shims = format!("{home_str}/.local/share/mise/shims");
        let bun_install = format!("{home_str}/.local/share/mise/installs/bun/1.2/bin");
        let extra_cfg = vec!["~/tools/shims-a".to_owned(), "~/tools/shims-b".to_owned()];

        // When configured extra_path directories do not exist yet, they are omitted and mise/shims stays first.
        let without_shims = build_canonical_path(
            &home_str,
            Some(&format!("{bun_install}:/usr/bin")),
            &extra_cfg,
        );
        let segs_without: Vec<&str> = without_shims.split(':').collect();
        assert!(!segs_without.contains(&extra_one.as_str()));
        assert!(!segs_without.contains(&extra_two.as_str()));
        assert_eq!(segs_without.first().copied(), Some(mise_shims.as_str()));

        // When configured extra_path directories exist, they MUST precede mise/shims even if caller PATH put mise first.
        std::fs::create_dir_all(&extra_one)?;
        std::fs::create_dir_all(&extra_two)?;
        let caller_path = format!("{mise_shims}:{bun_install}:{extra_one}:/usr/bin");
        let with_shims = build_canonical_path(&home_str, Some(&caller_path), &extra_cfg);
        let segs: Vec<&str> = with_shims.split(':').collect();

        let first_idx = segs
            .iter()
            .position(|s| *s == extra_one)
            .ok_or("missing extra_one")?;
        let second_idx = segs
            .iter()
            .position(|s| *s == extra_two)
            .ok_or("missing extra_two")?;
        let mise_idx = segs
            .iter()
            .position(|s| *s == mise_shims)
            .ok_or("missing mise/shims")?;
        assert!(
            first_idx < mise_idx,
            "expected extra_one ({first_idx}) < mise/shims ({mise_idx}) in {with_shims}"
        );
        assert!(
            second_idx < mise_idx,
            "expected extra_two ({second_idx}) < mise/shims ({mise_idx}) in {with_shims}"
        );
        assert!(segs.contains(&bun_install.as_str()));
        Ok(())
    }

    #[test]
    fn detect_startup_blocker_identifies_claude_and_codex_trust_prompts_with_ansi() {
        let claude_ansi = "\x1b[1mQuick safety check:\x1b[0m Is this a project you created or one you trust?\n\
            \x1b[32m❯ No, exit\x1b[0m\n  Yes, I trust this folder\nEnter to confirm · Esc to cancel";
        assert_eq!(
            detect_startup_blocker(claude_ansi),
            Some(StartupBlockerKind::WorkspaceTrustPrompt)
        );
        let codex_prompt =
            "Do you trust the contents of this directory?\n1. Trust this directory\n2. Don't trust";
        assert_eq!(
            detect_startup_blocker(codex_prompt),
            Some(StartupBlockerKind::WorkspaceTrustPrompt)
        );
        let agy_prompt = "Accessing workspace:\n/tmp/demo\nDo you trust the contents of this project?\nAntigravity CLI requires permission to read, edit, and execute files here.";
        assert_eq!(
            detect_startup_blocker(agy_prompt),
            Some(StartupBlockerKind::WorkspaceTrustPrompt)
        );
        assert_eq!(
            detect_startup_blocker(
                "Claude Code v2.1.325\n❯ Working on task\nbypass permissions on"
            ),
            None
        );
        assert_eq!(
            detect_startup_blocker(
                "■ The 'gpt-6.2-astra' model is not supported when using Codex with a ChatGPT account."
            ),
            Some(StartupBlockerKind::ModelNotSupported)
        );
        assert_eq!(
            detect_startup_blocker(
                "Individual quota reached. Please upgrade your subscription to increase your limits."
            ),
            Some(StartupBlockerKind::QuotaExhausted)
        );
        assert_eq!(
            detect_startup_blocker(
                "Free usage limit reached. Connect a provider or subscribe to OpenCode Go."
            ),
            Some(StartupBlockerKind::QuotaExhausted)
        );
    }

    #[test]
    fn create_session_rejects_trust_prompt_early_exit_app_unavailable_and_rename_failure() {
        let runner = std::sync::Arc::new(SimHerdrRunner::new());
        let host = HerdrSessionHost::with_runner(
            std::sync::Arc::clone(&runner),
            BTreeSet::from(["sp-bot".to_owned()]),
        );
        let req = CreateSessionRequest {
            label: "w58-claude".to_owned(),
            cwd: PathBuf::from("/work/fleet"),
            workspace_hint: Some("sp-fleet".to_owned()),
            parent_session: Some("t1".to_owned()),
            command: vec!["claude".to_owned(), "build ui".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::from([("fleet.client".to_owned(), "claude".to_owned())]),
        };

        // 1. Blocked on Claude Code trust modal -> fails loudly with StartupBlocked.
        if let Ok(mut st) = runner.state.lock() {
            st.next_spawn_screen = Some(
                "Quick safety check: Is this a project you created or one you trust?\n❯ No, exit\n  Yes, I trust this folder"
                    .to_owned(),
            );
        }
        let blocked = host.create_session(&req);
        assert!(matches!(
            blocked,
            Err(SessionHostError::StartupBlocked {
                kind: StartupBlockerKind::WorkspaceTrustPrompt,
                ..
            })
        ));

        // 2. Exited immediately (exit 1) -> fails loudly with ExitedEarly.
        if let Ok(mut st) = runner.state.lock() {
            st.next_spawn_early_exit = Some(1);
        }
        let exited = host.create_session(&req);
        assert!(matches!(
            exited,
            Err(SessionHostError::ExitedEarly {
                exit_code: Some(1),
                ..
            })
        ));

        // 3. herdr-app unreachable -> fails loudly instead of silently returning Attached(tab=None).
        if let Ok(mut st) = runner.state.lock() {
            st.app_mode = AppMode::Unavailable;
        }
        let unavail = host.create_session(&req);
        assert!(matches!(unavail, Err(SessionHostError::Unavailable(_))));

        // 4. tab.rename failure -> fails loudly instead of ignoring error.
        if let Ok(mut st) = runner.state.lock() {
            st.app_mode = AppMode::RenameFails;
        }
        let rename_err = host.create_session(&req);
        assert!(matches!(rename_err, Err(SessionHostError::Protocol(_))));
    }

    #[test]
    fn labeled_unmounted_is_not_attached_and_orphan_repair_mounts_it_plus_finished_close_works()
    -> Result<(), Box<dyn std::error::Error>> {
        let runner = std::sync::Arc::new(SimHerdrRunner::new());
        runner.add_labeled_unmounted_child("t70", "w58-unmounted", "t1", "sp-fleet");
        runner.add_finished_child("t71", "w58-crashed", "t1", 1);
        let host = HerdrSessionHost::with_runner(
            std::sync::Arc::clone(&runner),
            BTreeSet::from(["sp-bot".to_owned()]),
        );

        // Live listing distinguishes LabeledUnmounted (is_attached == false) and resolves fleet.client -> "claude".
        let live = host.list_sessions()?;
        let t70 = live
            .iter()
            .find(|s| s.id == "t70")
            .ok_or("missing t70 in live list")?;
        assert_eq!(
            t70.attachment,
            SessionAttachment::LabeledUnmounted {
                workspace_id: "sp-fleet".to_owned(),
            }
        );
        assert!(!t70.is_attached());
        assert_eq!(t70.agent.as_deref(), Some("claude"));

        // `list_all_sessions` surfaces finished t71 with explicit Finished(exit_code=1) and Detached.
        let all = host.list_all_sessions()?;
        let t71 = all
            .iter()
            .find(|s| s.id == "t71")
            .ok_or("missing t71 in all list")?;
        assert_eq!(
            t71.liveness,
            SessionLiveness::Finished {
                exit_code: Some(1),
                reason: Some("exited".to_owned()),
            }
        );
        assert_eq!(t71.attachment, SessionAttachment::Detached);

        // `attach_orphans` repairs LabeledUnmounted t70 into Mounted!
        let repaired = host.attach_orphans(None)?;
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0].id, "t70");
        assert!(repaired[0].is_mounted());
        assert_eq!(repaired[0].workspace_id(), Some("sp-fleet"));
        assert!(repaired[0].tab_id().is_some());

        // `close_session` on finished t71 removes it via `rm` without calling `kill`.
        host.close_session("t71")?;
        let st = runner
            .state
            .lock()
            .map_err(|_| "sim lock poisoned".to_owned())?;
        assert!(!st.terminals.contains_key("t71"));
        assert!(!st.kill_calls.iter().any(|id| id == "t71"));
        assert!(st.rm_calls.iter().any(|id| id == "t71"));
        Ok(())
    }

    #[test]
    fn send_signal_uses_plain_hc_send_without_force_or_if() -> Result<(), Box<dyn std::error::Error>>
    {
        let runner = std::sync::Arc::new(SimHerdrRunner::new());
        let host = HerdrSessionHost::with_runner(
            std::sync::Arc::clone(&runner),
            BTreeSet::from(["sp-bot".to_owned()]),
        );
        let sig = FleetSignal::EventWake {
            event_id: "land:58:done".to_owned(),
            summary: "land #58 merged".to_owned(),
        };
        host.send_signal("t73z", &sig)?;
        let st = runner
            .state
            .lock()
            .map_err(|_| "sim lock poisoned".to_owned())?;
        assert_eq!(st.send_calls.len(), 1);
        let args = &st.send_calls[0];
        assert_eq!(
            args.len(),
            3,
            "expected plain `hc send <session> <message>`"
        );
        assert_eq!(args[0], "send");
        assert_eq!(args[1], "t73z");
        assert!(args[2].starts_with("[fleet-signal] "));
        assert!(args[2].contains("\"event_id\":\"land:58:done\""));
        assert!(!args.iter().any(|a| a == "--force" || a == "--if"));
        Ok(())
    }

    #[test]
    fn create_session_passes_no_notify_only_for_parented_spawns()
    -> Result<(), Box<dyn std::error::Error>> {
        let runner = std::sync::Arc::new(SimHerdrRunner::new());
        let host = HerdrSessionHost::with_runner(
            std::sync::Arc::clone(&runner),
            BTreeSet::from(["sp-bot".to_owned()]),
        );

        let _child = host.create_session(&CreateSessionRequest {
            label: "worker-child".to_owned(),
            cwd: PathBuf::from("/work/fleet"),
            workspace_hint: Some("sp-fleet".to_owned()),
            parent_session: Some("t1".to_owned()),
            command: vec!["claude".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        {
            let st = runner
                .state
                .lock()
                .map_err(|_| "sim lock poisoned".to_owned())?;
            let before_sep: Vec<&str> = st
                .last_run_args
                .iter()
                .take_while(|a| a.as_str() != "--")
                .map(String::as_str)
                .collect();
            assert!(
                before_sep.contains(&"--parent") && before_sep.contains(&"t1"),
                "expected --parent t1 in {before_sep:?}"
            );
            assert!(
                before_sep.contains(&"--outlive-parent"),
                "expected --outlive-parent in {before_sep:?}"
            );
            assert!(
                before_sep.contains(&"--no-notify"),
                "expected --no-notify on parented spawn: {before_sep:?}"
            );
            assert!(!before_sep.contains(&"--no-parent"));
        }

        let _standalone = host.create_session(&CreateSessionRequest {
            label: "standalone".to_owned(),
            cwd: PathBuf::from("/work/fleet"),
            workspace_hint: Some("sp-fleet".to_owned()),
            parent_session: None,
            command: vec!["claude".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        {
            let st = runner
                .state
                .lock()
                .map_err(|_| "sim lock poisoned".to_owned())?;
            let before_sep: Vec<&str> = st
                .last_run_args
                .iter()
                .take_while(|a| a.as_str() != "--")
                .map(String::as_str)
                .collect();
            assert!(
                before_sep.contains(&"--no-parent"),
                "expected --no-parent on standalone spawn: {before_sep:?}"
            );
            assert!(
                !before_sep.contains(&"--no-notify"),
                "standalone spawn should not pass --no-notify: {before_sep:?}"
            );
        }
        Ok(())
    }
}
