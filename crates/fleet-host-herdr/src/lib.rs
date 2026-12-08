//! Isolated Herdr adapter crate.
//!
//! No crate in `fleet-core`, `fleet-store`, `fleet-scheduler`, `fleet-job`, or `fleet-dispatch`
//! may depend on `fleet-host-herdr`. Replacing Herdr with `tmux`, T3 Code, or another terminal
//! host requires only selecting a different `SessionHost` implementation at the CLI boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fleet_adapters::session_host::{
    AgentStatus, CreateSessionRequest, SessionAttachment, SessionHost, SessionHostError,
    SessionInfo,
};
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

    fn load_app_spaces(&self) -> Option<Vec<AppSpace>> {
        let raw = self.run_app(&["ls"]).ok()?;
        let parsed: AppLsResponse = serde_json::from_str(&raw).ok()?;
        Some(parsed.spaces)
    }

    fn get_terminal(&self, terminal_id: &str) -> Result<HcTerminalDetail, SessionHostError> {
        let raw = self.run_core(&["get", terminal_id, "--json"])?;
        serde_json::from_str(&raw)
            .map_err(|e| SessionHostError::Protocol(format!("invalid hc get JSON: {e}")))
    }

    fn find_tab_for_terminal(&self, space_id: &str, terminal_id: &str) -> Option<(String, String)> {
        let spaces = self.load_app_spaces()?;
        let space = spaces.into_iter().find(|s| s.id == space_id)?;
        for tab in space.tabs {
            if tab.terminals.iter().any(|t| t.terminal == terminal_id) {
                return Some((tab.id, tab.name));
            }
        }
        None
    }

    /// Ensure `terminal_id` carries `herdr.space=<space_id>`, is mounted in a tab in `herdr-app`
    /// (when the window is running), and has a human-readable tab title instead of a bare number.
    fn verify_and_name_attachment(
        &self,
        terminal_id: &str,
        space_id: &str,
        title: Option<&str>,
    ) -> Result<Option<String>, SessionHostError> {
        let mut detail = self.get_terminal(terminal_id)?;
        if detail.state != "live" {
            return Err(SessionHostError::Protocol(format!(
                "terminal {terminal_id} is not live (state={})",
                detail.state
            )));
        }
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
        }

        // If herdr-app is reachable, confirm the terminal is mounted in a tab of `space_id`
        // and rename numeric default tab names ("2", "3") to the worker's label.
        if self.load_app_spaces().is_none() {
            return Ok(detail.labels.get("herdr.tab").cloned());
        }

        let mut tab_found: Option<(String, String)> = None;
        for attempt in 0..self.attach_poll_attempts {
            if let Some(found) = self.find_tab_for_terminal(space_id, terminal_id) {
                tab_found = Some(found);
                break;
            }
            if attempt + 1 < self.attach_poll_attempts {
                self.runner.sleep(self.attach_poll_interval);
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
                let _ =
                    self.run_app(&["do", "tab.rename", "--id", &tab_id, "--name", &clean_title]);
            }
        }
        Ok(Some(tab_id))
    }

    /// Find and attach every live unattached child terminal whose parent belongs to a Herdr space
    /// (or all unattached live terminals if `space_filter` is explicitly given).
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
            if s.is_attached() {
                continue;
            }
            let target_space = if let Some(ref forced) = explicit_space {
                // Only attach children belonging to this space's tree or with matching cwd.
                let parent_space = resolve_ancestor_space(&s.id, &by_id);
                if parent_space.as_deref() == Some(forced.as_str()) {
                    Some(forced.clone())
                } else {
                    None
                }
            } else {
                resolve_ancestor_space(&s.id, &by_id)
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
                Err(SessionHostError::NotFound(_)) => continue,
                Err(err) => return Err(err),
            };
            attached.push(updated);
        }
        Ok(attached)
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
    status: Option<serde_json::Value>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    turn: Option<u64>,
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
    status: Option<serde_json::Value>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    foreground: Option<HcForeground>,
    #[serde(default)]
    turn: Option<u64>,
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
        let raw = self.run_core(&["ls", "--json"])?;
        let rows: Vec<HcLsRow> = if let Ok(env) = serde_json::from_str::<HcLsEnvelope>(&raw) {
            env.terminals
        } else {
            serde_json::from_str(&raw)
                .map_err(|e| SessionHostError::Protocol(format!("invalid hc ls JSON: {e}")))?
        };

        // Join with herdr-app layout to learn space + tab membership in a single call.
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
            if !r.state.is_empty() && r.state != "live" {
                continue;
            }
            let (layout_space, layout_tab) = layout_place
                .get(&r.address)
                .map_or((None, None), |(sp, tb)| {
                    (Some(sp.clone()), Some(tb.clone()))
                });
            let label_space = r.labels.get("herdr.space").cloned();
            let workspace_id = layout_space.or(label_space).unwrap_or_default();
            let tab_id = layout_tab.or_else(|| r.labels.get("herdr.tab").cloned());
            out.push(SessionInfo {
                id: r.address.clone(),
                label: r.name.unwrap_or_default(),
                cwd: PathBuf::from(r.cwd),
                foreground_cwd: None,
                agent: r.agent,
                status: parse_agent_status(r.status.as_ref()),
                attachment: SessionAttachment::from_parts(workspace_id, tab_id),
                parent_id: r.parent,
                turn: r.turn,
            });
        }
        Ok(out)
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

        let attachment = if let Some(sp) = target_space {
            let tab = self.verify_and_name_attachment(&address, &sp, Some(&req.label))?;
            SessionAttachment::from_parts(sp, tab)
        } else {
            SessionAttachment::Detached
        };

        Ok(SessionInfo {
            id: address,
            label: req.label.clone(),
            cwd: req.cwd.clone(),
            foreground_cwd: Some(req.cwd.clone()),
            agent: req.command.first().cloned(),
            status: AgentStatus::Working,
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
            self.verify_and_name_attachment(&detail.address, &resolved, effective_title)?;
        Ok(SessionInfo {
            id: detail.address,
            label: effective_title.unwrap_or_default().to_owned(),
            cwd: PathBuf::from(&detail.cwd),
            foreground_cwd: detail
                .foreground
                .as_ref()
                .and_then(|f| f.cwd.as_deref())
                .map(PathBuf::from),
            agent: detail.agent,
            status: parse_agent_status(detail.status.as_ref()),
            attachment: SessionAttachment::from_parts(resolved, tab_id),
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
        let _ = self.run_core(&["kill", session_id])?;
        for attempt in 0..8 {
            match self.run_core(&["rm", session_id]) {
                Ok(_) | Err(SessionHostError::NotFound(_)) => break,
                Err(_) if attempt + 1 < 8 => self.runner.sleep(Duration::from_millis(100)),
                Err(_) => break,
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

    #[derive(Debug, Default)]
    struct SimHostState {
        next_tid: u32,
        next_tab: u32,
        spaces: BTreeMap<String, (String, String, bool)>, // id -> (name, folder, active)
        terminals: BTreeMap<String, SimTerm>,
        tabs: BTreeMap<String, (String, String, String)>, // tab_id -> (space_id, name, terminal_id)
        rm_fail_remaining: u32,
        rm_calls: Vec<String>,
        last_run_cmd: Vec<String>,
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
                    let terms: Vec<serde_json::Value> = st
                        .terminals
                        .values()
                        .map(|t| {
                            serde_json::json!({
                                "address": t.address,
                                "name": t.name,
                                "cwd": t.cwd,
                                "agent": t.agent,
                                "parent": t.parent,
                                "state": t.state,
                                "status": "working",
                                "labels": t.labels,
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
                        "status": "working",
                        "labels": t.labels,
                    })
                    .to_string())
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
                    st.last_run_cmd = cmd;
                    let maybe_sp = labels.get("herdr.space").cloned();
                    st.terminals.insert(
                        addr.clone(),
                        SimTerm {
                            address: addr.clone(),
                            name,
                            cwd,
                            agent,
                            parent,
                            labels,
                            state: "live".to_owned(),
                        },
                    );
                    if let Some(sp) = maybe_sp {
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
                    t.labels.insert(k.to_owned(), v.to_owned());
                    if k == "herdr.space" {
                        Self::ensure_tab_for_space(&mut st, &id, v);
                    }
                    Ok("{}".to_owned())
                }
                Some("kill") => {
                    let id = args.get(1).map(String::as_str).unwrap_or_default();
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
                Some("send") => Ok("{}".to_owned()),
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
}
