use std::collections::{BTreeMap, BTreeSet};

use fleet_adapters::session_host::{AgentStatus, SessionHost, SessionHostError, SessionInfo};
use fleet_core::signals::FleetSignal;

/// Session label stamped on a child terminal after its `done` state has been accounted for
/// (either via a fallback wake or observed parent turn progress). Value is the child's `turn`.
pub const DONE_NOTIFIED_LABEL_KEY: &str = "fleet.done_notified";

/// Default grace period before sending a fallback wake so a worker's own `hc send` arrives first.
pub const DEFAULT_CHILD_WAKE_GRACE_MS: i64 = 45_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildWakeEvent {
    pub child_id: String,
    pub child_label: String,
    pub parent_id: String,
    pub child_turn: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChildWakeState {
    GracePeriod {
        child_turn: u64,
        first_seen_ms: i64,
        target_id: String,
        target_turn_at_done: Option<u64>,
    },
    Notified {
        child_turn: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeTarget<'a> {
    DirectParent(&'a SessionInfo),
    SpaceLeadFallback(&'a SessionInfo),
}

impl<'a> WakeTarget<'a> {
    const fn session(self) -> &'a SessionInfo {
        match self {
            Self::DirectParent(s) | Self::SpaceLeadFallback(s) => s,
        }
    }
}

/// Daemon-side safety net: wakes a parent lead (or the live space lead after a lead transfer)
/// if a child worker reaches `AgentStatus::Done` and the target does not advance to a new turn
/// within `grace_ms`.
///
/// Idempotent across daemon restarts via the `fleet.done_notified=<turn>` label on the child,
/// and automatically re-arms if the lead sends the child another turn.
#[derive(Debug)]
pub struct ChildWakeWatcher {
    grace_ms: i64,
    states: BTreeMap<String, ChildWakeState>,
}

impl Default for ChildWakeWatcher {
    fn default() -> Self {
        Self::new(DEFAULT_CHILD_WAKE_GRACE_MS)
    }
}

impl ChildWakeWatcher {
    pub const fn new(grace_ms: i64) -> Self {
        Self {
            grace_ms,
            states: BTreeMap::new(),
        }
    }

    pub fn poll_once(
        &mut self,
        host: &dyn SessionHost,
        now_ms: i64,
    ) -> Result<Vec<ChildWakeEvent>, SessionHostError> {
        let sessions = host.list_sessions()?;
        let by_id: BTreeMap<&str, &SessionInfo> =
            sessions.iter().map(|s| (s.id.as_str(), s)).collect();

        let live_done_ids: BTreeSet<&str> = sessions
            .iter()
            .filter(|s| s.status == AgentStatus::Done && s.parent_id.is_some())
            .map(|s| s.id.as_str())
            .collect();
        self.states.retain(|cid, state| match state {
            ChildWakeState::GracePeriod { .. } => live_done_ids.contains(cid.as_str()),
            ChildWakeState::Notified { .. } => by_id.contains_key(cid.as_str()),
        });

        let mut events = Vec::new();
        for child in &sessions {
            if let Some(ev) = self.evaluate_child(host, child, &sessions, &by_id, now_ms) {
                events.push(ev);
            }
        }
        Ok(events)
    }

    fn evaluate_child(
        &mut self,
        host: &dyn SessionHost,
        child: &SessionInfo,
        sessions: &[SessionInfo],
        by_id: &BTreeMap<&str, &SessionInfo>,
        now_ms: i64,
    ) -> Option<ChildWakeEvent> {
        if child.status != AgentStatus::Done {
            return None;
        }
        let parent_id = child
            .parent_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())?;
        let Some(target) = resolve_wake_target(host, child, parent_id, sessions, by_id) else {
            if matches!(
                self.states.get(&child.id),
                Some(ChildWakeState::GracePeriod { .. })
            ) {
                self.states.remove(&child.id);
            }
            return None;
        };
        let target_session = target.session();
        let target_id = target_session.id.as_str();

        let child_turn = child.turn.unwrap_or(0);
        let token = child_turn.to_string();

        let (first_seen_ms, target_turn_at_done) = match self.states.get(&child.id) {
            Some(ChildWakeState::Notified { child_turn: done }) if *done == child_turn => {
                return None;
            }
            Some(ChildWakeState::GracePeriod {
                child_turn: armed_turn,
                first_seen_ms,
                target_id: armed_target,
                target_turn_at_done,
            }) if *armed_turn == child_turn && armed_target.as_str() == target_id => {
                (*first_seen_ms, *target_turn_at_done)
            }
            None | Some(ChildWakeState::GracePeriod { .. } | ChildWakeState::Notified { .. }) => {
                if is_label_notified(host, &child.id, &token) {
                    self.states
                        .insert(child.id.clone(), ChildWakeState::Notified { child_turn });
                    return None;
                }
                self.states.insert(
                    child.id.clone(),
                    ChildWakeState::GracePeriod {
                        child_turn,
                        first_seen_ms: now_ms,
                        target_id: target_id.to_owned(),
                        target_turn_at_done: target_session.turn,
                    },
                );
                return None;
            }
        };

        if let (Some(before), Some(now_turn)) = (target_turn_at_done, target_session.turn)
            && now_turn > before
        {
            let _ = host.set_label(&child.id, DONE_NOTIFIED_LABEL_KEY, Some(&token));
            self.states
                .insert(child.id.clone(), ChildWakeState::Notified { child_turn });
            return None;
        }

        if now_ms.saturating_sub(first_seen_ms) < self.grace_ms
            || target_session.status == AgentStatus::Working
        {
            return None;
        }

        if is_label_notified(host, &child.id, &token) {
            self.states
                .insert(child.id.clone(), ChildWakeState::Notified { child_turn });
            return None;
        }

        self.send_fallback_wake(host, child, target_id, child_turn, &token)
    }

    fn send_fallback_wake(
        &mut self,
        host: &dyn SessionHost,
        child: &SessionInfo,
        target_id: &str,
        child_turn: u64,
        token: &str,
    ) -> Option<ChildWakeEvent> {
        let display = if child.label.trim().is_empty() {
            child.id.as_str()
        } else {
            child.label.as_str()
        };
        if crate::session_health::is_session_unhealthy(host, target_id) {
            return None;
        }
        let signal = FleetSignal::EventWake {
            event_id: format!("child-done:{}:{child_turn}", child.id),
            summary: format!(
                "child {} ({display}) finished (done) without reporting; inspect with `hc read {}` or close with `fleet close {}`",
                child.id, child.id, child.id
            ),
        };
        match host.send_signal(target_id, &signal) {
            Ok(()) => {
                let _ = host.set_label(&child.id, DONE_NOTIFIED_LABEL_KEY, Some(token));
                self.states
                    .insert(child.id.clone(), ChildWakeState::Notified { child_turn });
                Some(ChildWakeEvent {
                    child_id: child.id.clone(),
                    child_label: display.to_owned(),
                    parent_id: target_id.to_owned(),
                    child_turn,
                })
            }
            Err(SessionHostError::NotFound(_)) => {
                self.states.remove(&child.id);
                None
            }
            Err(_) => None,
        }
    }
}

fn is_live_space_lead(host: &dyn SessionHost, session: &SessionInfo, space_id: &str) -> bool {
    if !session.is_live() {
        return false;
    }
    let in_space = session.workspace_id() == Some(space_id)
        || matches!(
            host.get_label(&session.id, "herdr.space"),
            Ok(Some(sp)) if sp.trim() == space_id
        )
        || matches!(
            host.get_label(&session.id, "herdr.lead.space"),
            Ok(Some(sp)) if sp.trim() == space_id
        );
    if !in_space {
        return false;
    }
    matches!(
        host.get_label(&session.id, "herdr.role"),
        Ok(Some(role)) if matches!(role.trim(), "lead" | "coordinator")
    ) || matches!(
        host.get_label(&session.id, "herdr.lead.space"),
        Ok(Some(sp)) if sp.trim() == space_id
    )
}

fn resolve_wake_target<'a>(
    host: &dyn SessionHost,
    child: &SessionInfo,
    parent_id: &str,
    sessions: &'a [SessionInfo],
    by_id: &BTreeMap<&str, &'a SessionInfo>,
) -> Option<WakeTarget<'a>> {
    if let Some(parent) = by_id.get(parent_id).copied().filter(|p| p.is_live()) {
        return Some(WakeTarget::DirectParent(parent));
    }
    let child_space = child
        .workspace_id()
        .map(str::to_owned)
        .or_else(|| {
            host.get_label(&child.id, "herdr.space")
                .ok()
                .flatten()
                .map(|s| s.trim().to_owned())
        })
        .filter(|s| !s.is_empty())?;
    sessions
        .iter()
        .find(|s| s.id != child.id && is_live_space_lead(host, s, &child_space))
        .map(WakeTarget::SpaceLeadFallback)
}

fn is_label_notified(host: &dyn SessionHost, child_id: &str, token: &str) -> bool {
    matches!(
        host.get_label(child_id, DONE_NOTIFIED_LABEL_KEY),
        Ok(Some(existing)) if existing.trim() == token
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use fleet_adapters::session_host::{CreateSessionRequest, SimSessionHost};

    use super::*;

    fn spawn_sim(
        host: &SimSessionHost,
        label: &str,
        parent: Option<&str>,
    ) -> Result<String, SessionHostError> {
        let info = host.create_session(&CreateSessionRequest {
            label: label.to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp1".to_owned()),
            parent_session: parent.map(str::to_owned),
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        Ok(info.id)
    }

    #[test]
    fn wakes_idle_parent_once_after_grace_when_child_finishes_silently()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = spawn_sim(&host, "lead", None)?;
        let worker = spawn_sim(&host, "w1-sweep", Some(&lead))?;

        host.set_session_state(&lead, AgentStatus::Idle, Some(1))?;
        host.set_session_state(&worker, AgentStatus::Done, Some(1))?;

        let mut watcher = ChildWakeWatcher::new(45_000);

        // First observation arms the grace timer without waking yet.
        assert_eq!(watcher.poll_once(&host, 1_000)?, Vec::new());
        assert_eq!(watcher.poll_once(&host, 45_999)?, Vec::new());

        // Grace elapsed, parent never advanced turn -> sends exactly one wake and stamps label.
        let woke = watcher.poll_once(&host, 46_000)?;
        assert_eq!(woke.len(), 1);
        assert_eq!(woke[0].child_id, worker);
        assert_eq!(woke[0].parent_id, lead);
        assert_eq!(woke[0].child_turn, 1);
        assert_eq!(host.delivered_signals()?.len(), 1);
        assert_eq!(
            host.get_label(&worker, DONE_NOTIFIED_LABEL_KEY)?.as_deref(),
            Some("1")
        );

        // Subsequent polls and a fresh watcher after daemon restart never double-wake.
        assert_eq!(watcher.poll_once(&host, 120_000)?, Vec::new());
        let mut restarted = ChildWakeWatcher::new(45_000);
        assert_eq!(restarted.poll_once(&host, 130_000)?, Vec::new());
        assert_eq!(restarted.poll_once(&host, 200_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?.len(), 1);

        // If the lead sends the worker a follow-up turn and it goes done at turn 2, re-arms cleanly.
        host.set_session_state(&worker, AgentStatus::Working, Some(2))?;
        assert_eq!(restarted.poll_once(&host, 210_000)?, Vec::new());
        host.set_session_state(&worker, AgentStatus::Done, Some(2))?;
        assert_eq!(restarted.poll_once(&host, 220_000)?, Vec::new());
        let woke2 = restarted.poll_once(&host, 265_000)?;
        assert_eq!(woke2.len(), 1);
        assert_eq!(woke2[0].child_turn, 2);
        assert_eq!(host.delivered_signals()?.len(), 2);
        Ok(())
    }

    #[test]
    fn suppresses_fallback_wake_when_parent_turn_advances_from_worker_report()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = spawn_sim(&host, "lead", None)?;
        let worker = spawn_sim(&host, "w1-good", Some(&lead))?;

        host.set_session_state(&lead, AgentStatus::Idle, Some(1))?;
        host.set_session_state(&worker, AgentStatus::Done, Some(1))?;

        let mut watcher = ChildWakeWatcher::new(45_000);
        assert_eq!(watcher.poll_once(&host, 1_000)?, Vec::new());

        // Worker's `hc send` wakes the lead into turn 2.
        host.set_session_state(&lead, AgentStatus::Working, Some(2))?;
        assert_eq!(watcher.poll_once(&host, 5_000)?, Vec::new());
        assert_eq!(
            host.get_label(&worker, DONE_NOTIFIED_LABEL_KEY)?.as_deref(),
            Some("1")
        );

        // Even after lead returns to idle and grace elapses, zero fallback wakes fire.
        host.set_session_state(&lead, AgentStatus::Idle, Some(2))?;
        assert_eq!(watcher.poll_once(&host, 60_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?, Vec::new());
        Ok(())
    }

    #[test]
    fn waits_for_busy_parent_on_same_turn_then_wakes_when_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = spawn_sim(&host, "lead", None)?;
        let worker = spawn_sim(&host, "w1-wave1", Some(&lead))?;

        // Lead is still working on turn 1 when w1 finishes silently.
        host.set_session_state(&lead, AgentStatus::Working, Some(1))?;
        host.set_session_state(&worker, AgentStatus::Done, Some(1))?;

        let mut watcher = ChildWakeWatcher::new(45_000);
        assert_eq!(watcher.poll_once(&host, 1_000)?, Vec::new());
        // Still working on turn 1 at 50s -> hold wake so we don't interrupt mid-turn.
        assert_eq!(watcher.poll_once(&host, 50_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?, Vec::new());

        // Lead finishes turn 1 and goes idle without ever seeing w1 -> wake fires immediately.
        host.set_session_state(&lead, AgentStatus::Idle, Some(1))?;
        let woke = watcher.poll_once(&host, 55_000)?;
        assert_eq!(woke.len(), 1);
        assert_eq!(host.delivered_signals()?.len(), 1);
        Ok(())
    }

    #[test]
    fn falls_back_to_live_space_lead_when_original_parent_is_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let old_lead = spawn_sim(&host, "old-lead", None)?;
        let worker = spawn_sim(&host, "w1-transfer", Some(&old_lead))?;
        let new_lead = spawn_sim(&host, "new-lead", None)?;
        host.set_label(&new_lead, "herdr.role", Some("lead"))?;
        host.set_label(&new_lead, "herdr.lead.space", Some("sp1"))?;

        // Original parent is closed after lead transfer; new lead is idle in the same space.
        host.close_session(&old_lead)?;
        host.set_session_state(&new_lead, AgentStatus::Idle, Some(1))?;
        host.set_session_state(&worker, AgentStatus::Done, Some(1))?;

        let mut watcher = ChildWakeWatcher::new(45_000);
        assert_eq!(watcher.poll_once(&host, 1_000)?, Vec::new());
        assert_eq!(watcher.poll_once(&host, 45_999)?, Vec::new());

        let woke = watcher.poll_once(&host, 46_000)?;
        assert_eq!(woke.len(), 1);
        assert_eq!(woke[0].child_id, worker);
        assert_eq!(woke[0].parent_id, new_lead);
        assert_eq!(woke[0].child_turn, 1);
        assert_eq!(host.delivered_signals()?.len(), 1);
        assert_eq!(host.delivered_signals()?[0].0, new_lead);
        Ok(())
    }
}
