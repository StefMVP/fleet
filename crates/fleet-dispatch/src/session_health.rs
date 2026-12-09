use std::collections::BTreeMap;

use fleet_adapters::alert::{AlertSeverity, AlertSink, FleetAlert};
use fleet_adapters::session_host::{AgentStatus, SessionHost, SessionHostError, SessionInfo};
use fleet_core::entitlement::{SessionFatalErrorKind, SessionHealthState, evaluate_session_health};

/// Session label recording an active fatal provider/model/auth/quota error on a live terminal.
pub const SESSION_ERROR_LABEL_KEY: &str = "fleet.error";

/// Session label deduplicating out-of-band operator alerts per `(kind, turn)`.
pub const SESSION_ERROR_ALERTED_LABEL_KEY: &str = "fleet.error_alerted";

const HEALTH_SCREEN_LINES: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHealthEvent {
    pub session_id: String,
    pub label: String,
    pub workspace: Option<String>,
    pub kind: SessionFatalErrorKind,
    pub excerpt: String,
    pub alert_emitted: bool,
}

/// Returns `true` when `session_id` has an active fatal error recorded via `fleet.error`
/// or visible in its trailing terminal screen. When detected from screen before the watchdog
/// tick runs, stamps `fleet.error` so subsequent checks see it immediately.
pub fn is_session_unhealthy(host: &dyn SessionHost, session_id: &str) -> bool {
    if matches!(
        host.get_label(session_id, SESSION_ERROR_LABEL_KEY),
        Ok(Some(existing)) if !existing.trim().is_empty()
    ) {
        return true;
    }
    if let Ok(screen) = host.read_screen(session_id, HEALTH_SCREEN_LINES)
        && let SessionHealthState::FatalError { kind, .. } = evaluate_session_health(&screen)
    {
        let _ = host.set_label(session_id, SESSION_ERROR_LABEL_KEY, Some(kind.as_str()));
        return true;
    }
    false
}

/// Deterministic, restart-safe daemon watchdog that detects live sessions stuck on fatal
/// model, auth, quota, or billing errors across Codex, Claude Code, `OpenCode`, and Antigravity.
///
/// Invariants:
/// - Actively working sessions are skipped so streaming source/test output never triggers alerts.
/// - `fleet.error=<kind>` stays stamped while the error persists so watches/child-wakes defer.
/// - Exactly one out-of-band alert is emitted per `(session_id, kind, turn)`, persisted via
///   `fleet.error_alerted=<kind>:<turn>` across daemon restarts.
/// - When the screen recovers (`SessionHealthState::Healthy`), `fleet.error` is cleared so
///   deferred wakes can resume automatically.
#[derive(Debug, Default)]
pub struct SessionHealthWatcher {
    alerted: BTreeMap<String, String>,
}

impl SessionHealthWatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn poll_once(
        &mut self,
        host: &dyn SessionHost,
        alerts: &dyn AlertSink,
    ) -> Result<Vec<SessionHealthEvent>, SessionHostError> {
        let sessions = host.list_sessions()?;
        let live_ids: std::collections::BTreeSet<&str> =
            sessions.iter().map(|s| s.id.as_str()).collect();
        self.alerted
            .retain(|sid, _| live_ids.contains(sid.as_str()));

        let mut events = Vec::new();
        for session in &sessions {
            if let Some(ev) = self.evaluate_session(host, alerts, session) {
                events.push(ev);
            }
        }
        Ok(events)
    }

    fn evaluate_session(
        &mut self,
        host: &dyn SessionHost,
        alerts: &dyn AlertSink,
        session: &SessionInfo,
    ) -> Option<SessionHealthEvent> {
        // Never classify an actively working agent while it may be streaming code or test fixtures.
        if session.status == AgentStatus::Working {
            return None;
        }
        let Ok(screen) = host.read_screen(&session.id, HEALTH_SCREEN_LINES) else {
            return None;
        };
        match evaluate_session_health(&screen) {
            SessionHealthState::Healthy => {
                if matches!(
                    host.get_label(&session.id, SESSION_ERROR_LABEL_KEY),
                    Ok(Some(existing)) if !existing.trim().is_empty()
                ) {
                    let _ = host.set_label(&session.id, SESSION_ERROR_LABEL_KEY, None);
                    let _ = host.set_label(&session.id, SESSION_ERROR_ALERTED_LABEL_KEY, None);
                    self.alerted.remove(&session.id);
                }
                None
            }
            SessionHealthState::FatalError { kind, excerpt } => {
                let kind_str = kind.as_str();
                if host
                    .get_label(&session.id, SESSION_ERROR_LABEL_KEY)
                    .ok()
                    .flatten()
                    .as_deref()
                    != Some(kind_str)
                {
                    let _ = host.set_label(&session.id, SESSION_ERROR_LABEL_KEY, Some(kind_str));
                }

                let token = format!("{kind_str}:{}", session.turn.unwrap_or(0));
                let already_alerted = self.alerted.get(&session.id).map(String::as_str)
                    == Some(token.as_str())
                    || host
                        .get_label(&session.id, SESSION_ERROR_ALERTED_LABEL_KEY)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(token.as_str());

                let display_label = if session.label.trim().is_empty() {
                    session.id.clone()
                } else {
                    session.label.clone()
                };

                let mut alert_emitted = false;
                if !already_alerted {
                    let alert = FleetAlert {
                        session_id: session.id.clone(),
                        workspace: session.workspace_id().map(str::to_owned),
                        label: display_label.clone(),
                        kind: kind_str.to_owned(),
                        summary: format!("{display_label} hit {kind_str}"),
                        detail: excerpt.clone(),
                        severity: AlertSeverity::Critical,
                    };
                    if alerts.emit(&alert).is_ok() {
                        alert_emitted = true;
                        self.alerted.insert(session.id.clone(), token.clone());
                        let _ = host.set_label(
                            &session.id,
                            SESSION_ERROR_ALERTED_LABEL_KEY,
                            Some(&token),
                        );
                    }
                }

                Some(SessionHealthEvent {
                    session_id: session.id.clone(),
                    label: display_label,
                    workspace: session.workspace_id().map(str::to_owned),
                    kind,
                    excerpt,
                    alert_emitted,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use fleet_adapters::alert::SimAlertSink;
    use fleet_adapters::session_host::{CreateSessionRequest, SimSessionHost};

    use super::*;

    #[test]
    fn watchdog_marks_fatal_error_dedups_alerts_across_restart_and_clears_on_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let alerts = SimAlertSink::new();
        let lead = host.create_session(&CreateSessionRequest {
            label: "workspace-lead".to_owned(),
            cwd: PathBuf::from("/tmp/ws"),
            workspace_hint: Some("demo-space".to_owned()),
            parent_session: None,
            command: vec!["codex".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        host.set_session_state(&lead.id, AgentStatus::Idle, Some(15))?;
        host.set_session_screen(
            &lead.id,
            "■ The 'gpt-6.2-astra' model is not supported when using Codex with a ChatGPT account.",
        )?;

        let mut watcher = SessionHealthWatcher::new();
        let ev1 = watcher.poll_once(&host, &alerts)?;
        assert_eq!(ev1.len(), 1);
        assert_eq!(ev1[0].kind, SessionFatalErrorKind::ModelNotSupported);
        assert!(ev1[0].alert_emitted);
        assert_eq!(alerts.alerts().len(), 1);
        assert_eq!(
            host.get_label(&lead.id, SESSION_ERROR_LABEL_KEY)?
                .as_deref(),
            Some("model-not-supported")
        );

        // Repeat polls and a fresh watcher after daemon restart must NOT emit duplicate alerts.
        let ev2 = watcher.poll_once(&host, &alerts)?;
        assert_eq!(ev2.len(), 1);
        assert!(!ev2[0].alert_emitted);
        let mut restarted = SessionHealthWatcher::new();
        let ev3 = restarted.poll_once(&host, &alerts)?;
        assert_eq!(ev3.len(), 1);
        assert!(!ev3[0].alert_emitted);
        assert_eq!(alerts.alerts().len(), 1);

        // Recovery clears the label cleanly.
        host.set_session_screen(&lead.id, "› Ready for next command")?;
        host.set_session_state(&lead.id, AgentStatus::Idle, Some(16))?;
        let ev4 = restarted.poll_once(&host, &alerts)?;
        assert_eq!(ev4, Vec::new());
        assert_eq!(host.get_label(&lead.id, SESSION_ERROR_LABEL_KEY)?, None);
        Ok(())
    }

    #[test]
    fn watchdog_skips_actively_working_sessions() -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let alerts = SimAlertSink::new();
        let worker = host.create_session(&CreateSessionRequest {
            label: "fleet-dev".to_owned(),
            cwd: PathBuf::from("/tmp/ws"),
            workspace_hint: Some("fleet".to_owned()),
            parent_session: None,
            command: vec!["claude".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        host.set_session_state(&worker.id, AgentStatus::Working, Some(3))?;
        host.set_session_screen(
            &worker.id,
            "■ The 'gpt-6.2-astra' model is not supported when using Codex with a ChatGPT account.",
        )?;

        let mut watcher = SessionHealthWatcher::new();
        assert_eq!(watcher.poll_once(&host, &alerts)?, Vec::new());
        assert_eq!(alerts.alerts(), Vec::new());
        assert_eq!(host.get_label(&worker.id, SESSION_ERROR_LABEL_KEY)?, None);
        Ok(())
    }
}
