use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use fleet_core::entitlement::SessionFatalErrorKind;
use fleet_core::signals::FleetSignal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::transport::{Transport, shell_quote};

#[derive(Debug, Error)]
pub enum SessionHostError {
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("session host unavailable: {0}")]
    Unavailable(String),
    #[error("session host protocol error: {0}")]
    Protocol(String),
    #[error("session {session_id} blocked on startup prompt ({kind:?}): {detail}")]
    StartupBlocked {
        session_id: String,
        kind: StartupBlockerKind,
        detail: String,
    },
    #[error("session {session_id} exited during startup: {detail}")]
    ExitedEarly {
        session_id: String,
        exit_code: Option<i32>,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartupBlockerKind {
    WorkspaceTrustPrompt,
    ModelNotSupported,
    AuthExpiredOrMissing,
    QuotaExhausted,
    ProviderBillingBlocked,
    InvalidLaunchFlags,
}

impl StartupBlockerKind {
    /// Whether this startup blocker indicates the selected client/account cannot run
    /// and a subscription fallback candidate should be tried.
    pub const fn warrants_subscription_fallback(self) -> bool {
        match self {
            Self::ModelNotSupported
            | Self::AuthExpiredOrMissing
            | Self::QuotaExhausted
            | Self::ProviderBillingBlocked => true,
            Self::WorkspaceTrustPrompt | Self::InvalidLaunchFlags => false,
        }
    }
}

impl From<SessionFatalErrorKind> for StartupBlockerKind {
    fn from(kind: SessionFatalErrorKind) -> Self {
        match kind {
            SessionFatalErrorKind::ModelNotSupported => Self::ModelNotSupported,
            SessionFatalErrorKind::AuthExpiredOrMissing => Self::AuthExpiredOrMissing,
            SessionFatalErrorKind::QuotaExhausted => Self::QuotaExhausted,
            SessionFatalErrorKind::ProviderBillingBlocked => Self::ProviderBillingBlocked,
            SessionFatalErrorKind::InvalidLaunchFlags => Self::InvalidLaunchFlags,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentStatus {
    Working,
    Blocked,
    Idle,
    Done,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum SessionLiveness {
    #[default]
    Live,
    Finished {
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        reason: Option<String>,
    },
}

impl SessionLiveness {
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Live)
    }

    pub const fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Live => None,
            Self::Finished { exit_code, .. } => *exit_code,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum SessionAttachment {
    /// No workspace label and not mounted in any visible tab/pane.
    Detached,
    /// Labeled with a workspace (`herdr.space=<id>`), but NOT confirmed mounted in a visible tab.
    LabeledUnmounted { workspace_id: String },
    /// Confirmed mounted in a visible workspace tab/pane.
    Mounted {
        workspace_id: String,
        tab_id: String,
    },
}

impl SessionAttachment {
    pub fn from_parts(workspace_id: impl Into<String>, tab_id: Option<String>) -> Self {
        let ws = workspace_id.into();
        if ws.trim().is_empty() {
            return Self::Detached;
        }
        match tab_id.filter(|t| !t.trim().is_empty()) {
            Some(tab_id) => Self::Mounted {
                workspace_id: ws,
                tab_id,
            },
            None => Self::LabeledUnmounted { workspace_id: ws },
        }
    }

    pub const fn is_mounted(&self) -> bool {
        matches!(self, Self::Mounted { .. })
    }

    /// Only a confirmed mounted tab/pane counts as attached.
    /// `LabeledUnmounted` explicitly requires mount verification/repair.
    pub const fn is_attached(&self) -> bool {
        self.is_mounted()
    }

    pub const fn state_label(&self) -> &'static str {
        match self {
            Self::Detached => "detached",
            Self::LabeledUnmounted { .. } => "labeled-unmounted",
            Self::Mounted { .. } => "mounted",
        }
    }

    pub fn workspace_id(&self) -> Option<&str> {
        match self {
            Self::Mounted { workspace_id, .. } | Self::LabeledUnmounted { workspace_id } => {
                Some(workspace_id.as_str())
            }
            Self::Detached => None,
        }
    }

    pub fn tab_id(&self) -> Option<&str> {
        match self {
            Self::Mounted { tab_id, .. } => Some(tab_id.as_str()),
            Self::Detached | Self::LabeledUnmounted { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub label: String,
    pub cwd: PathBuf,
    pub foreground_cwd: Option<PathBuf>,
    pub agent: Option<String>,
    pub status: AgentStatus,
    #[serde(default)]
    pub liveness: SessionLiveness,
    pub attachment: SessionAttachment,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub turn: Option<u64>,
}

impl SessionInfo {
    pub const fn is_live(&self) -> bool {
        self.liveness.is_live()
    }

    pub const fn is_mounted(&self) -> bool {
        self.attachment.is_mounted()
    }

    pub const fn is_attached(&self) -> bool {
        self.attachment.is_attached()
    }

    pub fn workspace_id(&self) -> Option<&str> {
        self.attachment.workspace_id()
    }

    pub fn tab_id(&self) -> Option<&str> {
        self.attachment.tab_id()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CreateSessionRequest {
    pub label: String,
    pub cwd: PathBuf,
    pub workspace_hint: Option<String>,
    pub parent_session: Option<String>,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub metadata: BTreeMap<String, String>,
}

/// Core session-host boundary.
/// Any terminal host (`tmux`, `herdr-core`, future T3 Code, headless PTY, or JSON plugin)
/// implements this trait and passes the shared compliance suite.
pub trait SessionHost: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;
    fn list_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError>;
    /// List both live and finished/exited sessions when the host retains finished records.
    fn list_all_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError> {
        self.list_sessions()
    }
    fn create_session(&self, req: &CreateSessionRequest) -> Result<SessionInfo, SessionHostError>;
    fn send_prompt(&self, session_id: &str, text: &str) -> Result<(), SessionHostError>;
    fn send_signal(&self, session_id: &str, signal: &FleetSignal) -> Result<(), SessionHostError>;
    fn close_session(&self, session_id: &str) -> Result<(), SessionHostError>;

    /// Attach an existing session into `workspace_id` (and optionally name its tab/window).
    /// Idempotent when the session is already attached to `workspace_id`.
    fn attach_session(
        &self,
        session_id: &str,
        workspace_id: &str,
        _title: Option<&str>,
    ) -> Result<SessionInfo, SessionHostError> {
        let mut sessions = self.list_sessions()?;
        let found = sessions
            .iter_mut()
            .find(|s| s.id == session_id)
            .ok_or_else(|| SessionHostError::NotFound(session_id.to_owned()))?;
        let tab = found
            .tab_id()
            .map_or_else(|| Some(session_id.to_owned()), |t| Some(t.to_owned()));
        found.attachment = SessionAttachment::from_parts(workspace_id, tab);
        Ok(found.clone())
    }

    /// Resolve a workspace ID from an explicit hint (ID or name), caller session, or working dir.
    fn resolve_workspace(
        &self,
        hint: Option<&str>,
        _cwd: &std::path::Path,
        _caller_session: Option<&str>,
    ) -> Result<Option<String>, SessionHostError> {
        Ok(hint.map(str::to_owned))
    }

    /// Detect the agent client running inside `caller_session`, if observable.
    fn current_client(&self, _caller_session: &str) -> Option<String> {
        None
    }

    /// Set or clear a key/value label on a session (`value = None` or `Some("")` clears it).
    /// Best-effort no-op for session hosts without label metadata.
    fn set_label(
        &self,
        _session_id: &str,
        _key: &str,
        _value: Option<&str>,
    ) -> Result<(), SessionHostError> {
        Ok(())
    }

    /// Read a single key/value label on a session, if the host exposes session labels.
    fn get_label(&self, _session_id: &str, _key: &str) -> Result<Option<String>, SessionHostError> {
        Ok(None)
    }

    /// Read recent terminal screen output if the host supports screen inspection.
    fn read_screen(&self, _session_id: &str, _lines: usize) -> Result<String, SessionHostError> {
        Ok(String::new())
    }

    /// Reconcile and attach any live unattached child sessions whose ancestor belongs to a
    /// workspace. Default is a no-op for hosts without detached child tabs.
    fn attach_orphans(
        &self,
        _workspace_filter: Option<&str>,
    ) -> Result<Vec<SessionInfo>, SessionHostError> {
        Ok(Vec::new())
    }
}

/// Built-in public default session host backed by `tmux` (Linux & macOS).
/// Uses a dedicated `-L <socket>` server namespace so Fleet sessions stay clean and isolated.
#[derive(Debug, Clone)]
pub struct TmuxSessionHost {
    socket: String,
}

impl Default for TmuxSessionHost {
    fn default() -> Self {
        Self {
            socket: "fleet".to_owned(),
        }
    }
}

impl TmuxSessionHost {
    pub fn new(socket: impl Into<String>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    fn run_tmux(&self, subcmd: &[&str]) -> Result<String, SessionHostError> {
        let mut full = vec!["tmux", "-L", self.socket.as_str()];
        full.extend_from_slice(subcmd);
        let out = Transport::Local
            .run(&full, None, None, Duration::from_secs(10))
            .map_err(|e| SessionHostError::Unavailable(e.to_string()))?;
        if out.code != 0 {
            let msg = out.stderr.trim();
            if msg.contains("no server running") || msg.contains("can't find session") {
                return Err(SessionHostError::NotFound(msg.to_owned()));
            }
            return Err(SessionHostError::Protocol(msg.to_owned()));
        }
        Ok(out.stdout)
    }

    pub fn kill_server(&self) {
        let _ = self.run_tmux(&["kill-server"]);
    }
}

impl SessionHost for TmuxSessionHost {
    fn name(&self) -> &'static str {
        "tmux"
    }

    fn list_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError> {
        let raw = match self.run_tmux(&[
            "list-panes",
            "-a",
            "-F",
            "#{session_name}:#{pane_id}|#{session_name}|#{pane_current_command}|#{pane_current_path}",
        ]) {
            Ok(out) => out,
            Err(SessionHostError::NotFound(_)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut out = Vec::new();
        for line in raw.lines() {
            let parts: Vec<&str> = line.splitn(4, '|').collect();
            if parts.len() < 4 {
                continue;
            }
            out.push(SessionInfo {
                id: parts[0].to_owned(),
                label: parts[1].to_owned(),
                cwd: PathBuf::from(parts[3]),
                foreground_cwd: Some(PathBuf::from(parts[3])),
                agent: Some(parts[2].to_owned()),
                status: AgentStatus::Idle,
                liveness: SessionLiveness::Live,
                attachment: SessionAttachment::from_parts(parts[1], Some(parts[0].to_owned())),
                parent_id: None,
                turn: None,
            });
        }
        Ok(out)
    }

    fn create_session(&self, req: &CreateSessionRequest) -> Result<SessionInfo, SessionHostError> {
        let session_name = sanitize_tmux_name(&req.label);
        let cwd = req.cwd.to_string_lossy().into_owned();
        let mut args = vec![
            "new-session",
            "-d",
            "-s",
            session_name.as_str(),
            "-c",
            cwd.as_str(),
            "-P",
            "-F",
            "#{session_name}:#{pane_id}",
        ];
        let joined_cmd;
        if !req.command.is_empty() {
            let mut parts: Vec<String> = Vec::new();
            if !req.env.is_empty() {
                parts.push("env".to_owned());
                for (k, v) in &req.env {
                    parts.push(shell_quote(&format!("{k}={v}")));
                }
            }
            parts.extend(req.command.iter().map(|c| shell_quote(c)));
            joined_cmd = parts.join(" ");
            args.push(joined_cmd.as_str());
        }
        let id = self.run_tmux(&args)?.trim().to_owned();
        Ok(SessionInfo {
            id: id.clone(),
            label: session_name.clone(),
            cwd: req.cwd.clone(),
            foreground_cwd: Some(req.cwd.clone()),
            agent: req.command.first().cloned(),
            status: AgentStatus::Idle,
            liveness: SessionLiveness::Live,
            attachment: SessionAttachment::from_parts(session_name, Some(id)),
            parent_id: req.parent_session.clone(),
            turn: None,
        })
    }

    fn send_prompt(&self, session_id: &str, text: &str) -> Result<(), SessionHostError> {
        let target = session_id
            .split_once(':')
            .map_or(session_id, |(_, pane)| pane);
        let _ = self.run_tmux(&["send-keys", "-t", target, "-l", text])?;
        let _ = self.run_tmux(&["send-keys", "-t", target, "Enter"])?;
        Ok(())
    }

    fn send_signal(&self, session_id: &str, signal: &FleetSignal) -> Result<(), SessionHostError> {
        let payload = serde_json::to_string(signal)
            .map_err(|e| SessionHostError::Protocol(format!("serialize signal: {e}")))?;
        self.send_prompt(session_id, &format!("[fleet-signal] {payload}"))
    }

    fn close_session(&self, session_id: &str) -> Result<(), SessionHostError> {
        let session = session_id
            .split_once(':')
            .map_or(session_id, |(sess, _)| sess);
        let _ = self.run_tmux(&["kill-session", "-t", session])?;
        Ok(())
    }

    fn read_screen(&self, session_id: &str, lines: usize) -> Result<String, SessionHostError> {
        let target = session_id
            .split_once(':')
            .map_or(session_id, |(_, pane)| pane);
        let start = format!("-{}", lines.max(1));
        self.run_tmux(&["capture-pane", "-p", "-t", target, "-S", &start])
    }
}

fn sanitize_tmux_name(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if clean.is_empty() {
        "fleet-job".to_owned()
    } else {
        clean
    }
}

/// External JSON stdin/stdout plugin host adapter.
/// Lets any third-party terminal or IDE host (e.g. T3 Code, Zellij, custom host) integrate
/// with Fleet via a single executable speaking JSON lines.
#[derive(Debug, Clone)]
pub struct JsonSessionHost {
    command: String,
}

impl JsonSessionHost {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
        }
    }

    fn call(
        &self,
        operation: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, SessionHostError> {
        let payload = serde_json::json!({
            "operation": operation,
            "params": params,
        });
        let raw_in =
            serde_json::to_vec(&payload).map_err(|e| SessionHostError::Protocol(e.to_string()))?;
        let out = Transport::Local
            .run(
                &[self.command.as_str()],
                None,
                Some(&raw_in),
                Duration::from_secs(15),
            )
            .map_err(|e| SessionHostError::Unavailable(e.to_string()))?;
        if out.code != 0 {
            let msg = out.stderr.trim();
            if msg.contains("not found") {
                return Err(SessionHostError::NotFound(msg.to_owned()));
            }
            return Err(SessionHostError::Protocol(msg.to_owned()));
        }
        serde_json::from_str(&out.stdout)
            .map_err(|e| SessionHostError::Protocol(format!("invalid JSON reply: {e}")))
    }
}

impl SessionHost for JsonSessionHost {
    fn name(&self) -> &'static str {
        "json"
    }

    fn list_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError> {
        let reply = self.call("sessions.list", &serde_json::json!({}))?;
        let rows = reply
            .get("sessions")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| SessionHostError::Protocol("missing 'sessions' array".to_owned()))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row
                .get("id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| SessionHostError::Protocol("session missing 'id'".to_owned()))?;
            let ws = row
                .get("workspace")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let cwd = row
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(".");
            let label = row
                .get("label")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(id);
            let tab_id = row
                .get("tab")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| (!ws.trim().is_empty()).then(|| id.to_owned()));
            out.push(SessionInfo {
                id: id.to_owned(),
                label: label.to_owned(),
                cwd: PathBuf::from(cwd),
                foreground_cwd: None,
                agent: row
                    .get("agent")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                status: AgentStatus::Idle,
                liveness: SessionLiveness::Live,
                attachment: SessionAttachment::from_parts(ws, tab_id),
                parent_id: None,
                turn: None,
            });
        }
        Ok(out)
    }

    fn create_session(&self, req: &CreateSessionRequest) -> Result<SessionInfo, SessionHostError> {
        let reply = self.call(
            "workspaces.create",
            &serde_json::json!({
                "label": req.label,
                "cwd": req.cwd,
                "workspace": req.workspace_hint,
                "argv": req.command,
            }),
        )?;
        let sess = reply
            .get("session")
            .ok_or_else(|| SessionHostError::Protocol("missing 'session' object".to_owned()))?;
        let id = sess
            .get("id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| SessionHostError::Protocol("created session missing 'id'".to_owned()))?;
        let ws = sess
            .get("workspace")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let tab_id = sess
            .get("tab")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| (!ws.trim().is_empty()).then(|| id.to_owned()));
        Ok(SessionInfo {
            id: id.to_owned(),
            label: req.label.clone(),
            cwd: req.cwd.clone(),
            foreground_cwd: Some(req.cwd.clone()),
            agent: req.command.first().cloned(),
            status: AgentStatus::Idle,
            liveness: SessionLiveness::Live,
            attachment: SessionAttachment::from_parts(ws, tab_id),
            parent_id: req.parent_session.clone(),
            turn: None,
        })
    }

    fn send_prompt(&self, session_id: &str, text: &str) -> Result<(), SessionHostError> {
        let _ = self.call(
            "sessions.prompt",
            &serde_json::json!({"session_id": session_id, "text": text}),
        )?;
        Ok(())
    }

    fn send_signal(&self, session_id: &str, signal: &FleetSignal) -> Result<(), SessionHostError> {
        let payload = serde_json::to_string(signal)
            .map_err(|e| SessionHostError::Protocol(format!("serialize signal: {e}")))?;
        self.send_prompt(session_id, &format!("[fleet-signal] {payload}"))
    }

    fn close_session(&self, session_id: &str) -> Result<(), SessionHostError> {
        let _ = self.call(
            "sessions.close",
            &serde_json::json!({"session_id": session_id}),
        )?;
        Ok(())
    }
}

/// Deterministic in-memory session host for tests and `sim-check` worlds.
#[derive(Debug, Default)]
pub struct SimSessionHost {
    state: Mutex<SimHostState>,
}

#[derive(Debug, Default)]
struct SimHostState {
    next_id: u64,
    sessions: BTreeMap<String, SessionInfo>,
    prompts: Vec<(String, String)>,
    signals: Vec<(String, FleetSignal)>,
    labels: BTreeMap<(String, String), String>,
    screens: BTreeMap<String, String>,
    session_envs: BTreeMap<String, BTreeMap<String, String>>,
    next_spawn_blocker: Option<(StartupBlockerKind, String)>,
}

impl SimSessionHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn delivered_signals(&self) -> Result<Vec<(String, FleetSignal)>, SessionHostError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        Ok(guard.signals.clone())
    }

    pub fn session_label(
        &self,
        session_id: &str,
        key: &str,
    ) -> Result<Option<String>, SessionHostError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        Ok(guard
            .labels
            .get(&(session_id.to_owned(), key.to_owned()))
            .cloned())
    }

    pub fn set_session_state(
        &self,
        session_id: &str,
        status: AgentStatus,
        turn: Option<u64>,
    ) -> Result<(), SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        let session = guard
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| SessionHostError::NotFound(session_id.to_owned()))?;
        session.status = status;
        session.turn = turn;
        Ok(())
    }

    pub fn set_session_finished(
        &self,
        session_id: &str,
        exit_code: Option<i32>,
        reason: Option<&str>,
    ) -> Result<(), SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        let session = guard
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| SessionHostError::NotFound(session_id.to_owned()))?;
        session.liveness = SessionLiveness::Finished {
            exit_code,
            reason: reason.map(str::to_owned),
        };
        Ok(())
    }

    pub fn set_session_screen(
        &self,
        session_id: &str,
        screen: impl Into<String>,
    ) -> Result<(), SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        if !guard.sessions.contains_key(session_id) {
            return Err(SessionHostError::NotFound(session_id.to_owned()));
        }
        guard.screens.insert(session_id.to_owned(), screen.into());
        Ok(())
    }

    pub fn set_next_spawn_blocker(&self, kind: StartupBlockerKind, detail: impl Into<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.next_spawn_blocker = Some((kind, detail.into()));
        }
    }

    pub fn session_env(
        &self,
        session_id: &str,
    ) -> Result<Option<BTreeMap<String, String>>, SessionHostError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        Ok(guard.session_envs.get(session_id).cloned())
    }
}

impl SessionHost for SimSessionHost {
    fn name(&self) -> &'static str {
        "sim"
    }

    fn list_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        Ok(guard
            .sessions
            .values()
            .filter(|s| s.is_live())
            .cloned()
            .collect())
    }

    fn list_all_sessions(&self) -> Result<Vec<SessionInfo>, SessionHostError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        Ok(guard.sessions.values().cloned().collect())
    }

    fn create_session(&self, req: &CreateSessionRequest) -> Result<SessionInfo, SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        guard.next_id += 1;
        let id = format!("sim:{}", guard.next_id);
        let workspace_id = req.workspace_hint.clone().unwrap_or_default();
        let tab_id = (!workspace_id.trim().is_empty()).then(|| format!("tab-{id}"));
        let info = SessionInfo {
            id: id.clone(),
            label: req.label.clone(),
            cwd: req.cwd.clone(),
            foreground_cwd: Some(req.cwd.clone()),
            agent: req.command.first().cloned(),
            status: AgentStatus::Idle,
            liveness: SessionLiveness::Live,
            attachment: SessionAttachment::from_parts(workspace_id, tab_id),
            parent_id: req.parent_session.clone(),
            turn: Some(0),
        };
        guard.sessions.insert(id.clone(), info.clone());
        guard.session_envs.insert(id.clone(), req.env.clone());
        if let Some((kind, detail)) = guard.next_spawn_blocker.take() {
            return Err(SessionHostError::StartupBlocked {
                session_id: id,
                kind,
                detail,
            });
        }
        Ok(info)
    }

    fn attach_session(
        &self,
        session_id: &str,
        workspace_id: &str,
        title: Option<&str>,
    ) -> Result<SessionInfo, SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("sim host lock poisoned".to_owned()))?;
        let session = guard
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| SessionHostError::NotFound(session_id.to_owned()))?;
        if let Some(name) = title
            && !name.trim().is_empty()
        {
            name.clone_into(&mut session.label);
        }
        let tab_id = session
            .tab_id()
            .map_or_else(|| Some(format!("tab-{session_id}")), |t| Some(t.to_owned()));
        session.attachment = SessionAttachment::from_parts(workspace_id, tab_id);
        Ok(session.clone())
    }

    fn send_prompt(&self, session_id: &str, text: &str) -> Result<(), SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("fake host lock poisoned".to_owned()))?;
        let session = guard
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| SessionHostError::NotFound(session_id.to_owned()))?;
        session.status = AgentStatus::Working;
        guard.prompts.push((session_id.to_owned(), text.to_owned()));
        Ok(())
    }

    fn send_signal(&self, session_id: &str, signal: &FleetSignal) -> Result<(), SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("fake host lock poisoned".to_owned()))?;
        if !guard.sessions.contains_key(session_id) {
            return Err(SessionHostError::NotFound(session_id.to_owned()));
        }
        guard.signals.push((session_id.to_owned(), signal.clone()));
        Ok(())
    }

    fn close_session(&self, session_id: &str) -> Result<(), SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("fake host lock poisoned".to_owned()))?;
        guard
            .sessions
            .remove(session_id)
            .ok_or_else(|| SessionHostError::NotFound(session_id.to_owned()))?;
        guard.labels.retain(|(sid, _), _| sid != session_id);
        guard.screens.remove(session_id);
        guard.session_envs.remove(session_id);
        Ok(())
    }

    fn set_label(
        &self,
        session_id: &str,
        key: &str,
        value: Option<&str>,
    ) -> Result<(), SessionHostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("fake host lock poisoned".to_owned()))?;
        if !guard.sessions.contains_key(session_id) {
            return Err(SessionHostError::NotFound(session_id.to_owned()));
        }
        let map_key = (session_id.to_owned(), key.to_owned());
        match value.map(str::trim).filter(|s| !s.is_empty()) {
            Some(v) => {
                guard.labels.insert(map_key, v.to_owned());
            }
            None => {
                guard.labels.remove(&map_key);
            }
        }
        Ok(())
    }

    fn get_label(&self, session_id: &str, key: &str) -> Result<Option<String>, SessionHostError> {
        self.session_label(session_id, key)
    }

    fn read_screen(&self, session_id: &str, _lines: usize) -> Result<String, SessionHostError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| SessionHostError::Unavailable("fake host lock poisoned".to_owned()))?;
        if !guard.sessions.contains_key(session_id) {
            return Err(SessionHostError::NotFound(session_id.to_owned()));
        }
        Ok(guard.screens.get(session_id).cloned().unwrap_or_default())
    }
}

/// Shared contract compliance suite that every `SessionHost` adapter must satisfy.
pub fn assert_session_host_contract(host: &dyn SessionHost) -> Result<(), SessionHostError> {
    let created = host.create_session(&CreateSessionRequest {
        label: "contract-check".to_owned(),
        cwd: PathBuf::from("/tmp"),
        workspace_hint: Some("work".to_owned()),
        parent_session: None,
        command: vec!["sh".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::new(),
    })?;
    let Some(created_ws) = created.workspace_id() else {
        return Err(SessionHostError::Protocol(
            "created session with workspace_hint must be attached to a workspace".to_owned(),
        ));
    };
    let reattached = host.attach_session(&created.id, created_ws, Some("contract-check"))?;
    if !reattached.is_attached() || reattached.workspace_id() != Some(created_ws) {
        return Err(SessionHostError::Protocol(
            "attach_session did not preserve workspace attachment".to_owned(),
        ));
    }
    let listed = host.list_sessions()?;
    if !listed.iter().any(|s| s.id == created.id) {
        return Err(SessionHostError::Protocol(
            "created session missing from list_sessions".to_owned(),
        ));
    }
    host.send_prompt(&created.id, "echo contract-ok")?;
    host.send_signal(
        &created.id,
        &FleetSignal::TimeboxWarning {
            pct_elapsed: 75,
            remaining_secs: 300,
        },
    )?;
    host.close_session(&created.id)?;
    let after_close = host.list_sessions()?;
    if after_close.iter().any(|s| s.id == created.id) {
        return Err(SessionHostError::Protocol(
            "closed session still present in list_sessions".to_owned(),
        ));
    }
    if host.send_prompt(&created.id, "should fail").is_ok() {
        return Err(SessionHostError::Protocol(
            "send_prompt succeeded on closed session".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn sim_session_host_passes_contract() -> Result<(), SessionHostError> {
        let host = SimSessionHost::new();
        assert_session_host_contract(&host)
    }

    #[test]
    fn real_tmux_session_host_passes_contract() -> Result<(), Box<dyn std::error::Error>> {
        if Transport::Local
            .run(&["tmux", "-V"], None, None, Duration::from_secs(5))
            .is_err()
        {
            return Ok(());
        }
        let socket = format!("fleet-test-{}", std::process::id());
        let host = TmuxSessionHost::new(socket);
        let result = assert_session_host_contract(&host);
        host.kill_server();
        result?;
        Ok(())
    }

    #[test]
    fn real_json_plugin_session_host_passes_contract() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let state_file = dir.path().join("state.json");
        let plugin = dir.path().join("host-plugin.py");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, pathlib, sys
state_path = pathlib.Path({state_file:?})
state = json.loads(state_path.read_text()) if state_path.exists() else {{"sessions": {{}}, "n": 0}}
req = json.loads(sys.stdin.read())
op, params = req["operation"], req["params"]
if op == "sessions.list":
    print(json.dumps({{"sessions": list(state["sessions"].values())}}))
elif op == "workspaces.create":
    state["n"] += 1
    sid = f"plugin/{{state['n']}}"
    row = {{"id": sid, "workspace": params.get("workspace") or "work", "cwd": params["cwd"], "label": params["label"]}}
    state["sessions"][sid] = row
    state_path.write_text(json.dumps(state))
    print(json.dumps({{"session": row}}))
elif op == "sessions.prompt":
    if params["session_id"] not in state["sessions"]:
        sys.stderr.write("not found\n")
        sys.exit(1)
    print(json.dumps({{"ok": True}}))
elif op == "sessions.close":
    if params["session_id"] not in state["sessions"]:
        sys.stderr.write("not found\n")
        sys.exit(1)
    del state["sessions"][params["session_id"]]
    state_path.write_text(json.dumps(state))
    print(json.dumps({{"ok": True}}))
else:
    sys.stderr.write("unsupported\n")
    sys.exit(1)
"#
        );
        let tmp_plugin = dir.path().join("host-plugin.py.tmp");
        std::fs::write(&tmp_plugin, script)?;
        std::fs::set_permissions(&tmp_plugin, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp_plugin, &plugin)?;
        let host = JsonSessionHost::new(plugin.to_string_lossy().into_owned());
        assert_session_host_contract(&host)?;
        Ok(())
    }
}
