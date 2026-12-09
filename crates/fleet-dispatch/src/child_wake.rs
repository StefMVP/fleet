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
struct PendingDone {
    child_turn: u64,
    first_seen_ms: i64,
    parent_id: String,
    parent_turn_at_done: Option<u64>,
}

/// Daemon-side safety net: wakes a parent lead if a child worker reaches `AgentStatus::Done`
/// and the parent does not advance to a new turn within `grace_ms`.
///
/// Idempotent across daemon restarts via the `fleet.done_notified=<turn>` label on the child,
/// and automatically re-arms if the lead sends the child another turn.
#[derive(Debug)]
pub struct ChildWakeWatcher {
    grace_ms: i64,
    pending: BTreeMap<String, PendingDone>,
    notified: BTreeMap<String, u64>,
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
            pending: BTreeMap::new(),
            notified: BTreeMap::new(),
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
        self.pending
            .retain(|cid, _| live_done_ids.contains(cid.as_str()));
        self.notified
            .retain(|cid, _| by_id.contains_key(cid.as_str()));

        let mut events = Vec::new();
        for child in &sessions {
            if let Some(ev) = self.evaluate_child(host, child, &by_id, now_ms) {
                events.push(ev);
            }
        }
        Ok(events)
    }

    fn evaluate_child(
        &mut self,
        host: &dyn SessionHost,
        child: &SessionInfo,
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
        let Some(parent) = by_id.get(parent_id).copied() else {
            self.pending.remove(&child.id);
            return None;
        };

        let child_turn = child.turn.unwrap_or(0);
        if self.notified.get(&child.id) == Some(&child_turn) {
            self.pending.remove(&child.id);
            return None;
        }

        let token = child_turn.to_string();
        let same_pending = self
            .pending
            .get(&child.id)
            .is_some_and(|p| p.child_turn == child_turn && p.parent_id.as_str() == parent_id);

        if !same_pending {
            if is_label_notified(host, &child.id, &token) {
                self.notified.insert(child.id.clone(), child_turn);
                self.pending.remove(&child.id);
                return None;
            }
            self.pending.insert(
                child.id.clone(),
                PendingDone {
                    child_turn,
                    first_seen_ms: now_ms,
                    parent_id: parent_id.to_owned(),
                    parent_turn_at_done: parent.turn,
                },
            );
            return None;
        }

        let entry = self.pending.get(&child.id)?.clone();
        if let (Some(before), Some(now_turn)) = (entry.parent_turn_at_done, parent.turn)
            && now_turn > before
        {
            let _ = host.set_label(&child.id, DONE_NOTIFIED_LABEL_KEY, Some(&token));
            self.notified.insert(child.id.clone(), child_turn);
            self.pending.remove(&child.id);
            return None;
        }

        if now_ms.saturating_sub(entry.first_seen_ms) < self.grace_ms
            || parent.status == AgentStatus::Working
        {
            return None;
        }

        if is_label_notified(host, &child.id, &token) {
            self.notified.insert(child.id.clone(), child_turn);
            self.pending.remove(&child.id);
            return None;
        }

        let display = if child.label.trim().is_empty() {
            child.id.as_str()
        } else {
            child.label.as_str()
        };
        if crate::session_health::is_session_unhealthy(host, parent_id) {
            return None;
        }
        let signal = FleetSignal::EventWake {
            event_id: format!("child-done:{}:{child_turn}", child.id),
            summary: format!(
                "child {} ({display}) finished (done) without reporting; inspect with `hc read {}` or close with `fleet close {}`",
                child.id, child.id, child.id
            ),
        };
        match host.send_signal(parent_id, &signal) {
            Ok(()) => {
                let _ = host.set_label(&child.id, DONE_NOTIFIED_LABEL_KEY, Some(&token));
                self.notified.insert(child.id.clone(), child_turn);
                self.pending.remove(&child.id);
                Some(ChildWakeEvent {
                    child_id: child.id.clone(),
                    child_label: display.to_owned(),
                    parent_id: parent_id.to_owned(),
                    child_turn,
                })
            }
            Err(SessionHostError::NotFound(_)) => {
                self.pending.remove(&child.id);
                None
            }
            Err(_) => None,
        }
    }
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
}
