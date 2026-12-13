use std::collections::{BTreeMap, BTreeSet};

use fleet_adapters::session_host::{
    AgentStatus, SessionHost, SessionHostError, SessionInfo, SessionLiveness,
};
use fleet_core::signals::FleetSignal;

/// Session label stamped on a child terminal after its `done` state has been accounted for
/// (either via a fallback wake or observed parent turn progress). Value is the child's `turn`.
pub const DONE_NOTIFIED_LABEL_KEY: &str = "fleet.done_notified";

/// Session label stamped on a child terminal after a sustained `blocked` state has been
/// accounted for. Value is the child's `turn`.
pub const BLOCKED_NOTIFIED_LABEL_KEY: &str = "fleet.blocked_notified";

/// Session label stamped on a child terminal after an unreported process exit has been
/// accounted for. Value is the child's `turn`.
pub const EXIT_NOTIFIED_LABEL_KEY: &str = "fleet.exit_notified";

/// Default grace period before sending a fallback `done` wake so a worker's own `hc send` arrives first.
pub const DEFAULT_CHILD_WAKE_GRACE_MS: i64 = 45_000;

/// Default debounce before waking a parent on `AgentStatus::Blocked`.
/// Filters transient startup flashes (e.g. brief auth check before settling to idle/working).
pub const DEFAULT_BLOCKED_DEBOUNCE_MS: i64 = 15_000;

/// Default grace period before waking a parent after a previously-live child exits.
pub const DEFAULT_EXIT_GRACE_MS: i64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildWakeReason {
    DoneWithoutReport,
    SustainedBlocked,
    ExitedWithoutReport,
}

impl ChildWakeReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DoneWithoutReport => "done",
            Self::SustainedBlocked => "blocked",
            Self::ExitedWithoutReport => "exited",
        }
    }

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::DoneWithoutReport => DONE_NOTIFIED_LABEL_KEY,
            Self::SustainedBlocked => BLOCKED_NOTIFIED_LABEL_KEY,
            Self::ExitedWithoutReport => EXIT_NOTIFIED_LABEL_KEY,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildWakeEvent {
    pub child_id: String,
    pub child_label: String,
    pub parent_id: String,
    pub child_turn: u64,
    pub reason: ChildWakeReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChildSupervisionState {
    DoneGrace {
        child_turn: u64,
        first_seen_ms: i64,
        target_id: String,
        target_turn_at_event: Option<u64>,
    },
    BlockedDebounce {
        child_turn: u64,
        first_seen_ms: i64,
        target_id: String,
        target_turn_at_event: Option<u64>,
    },
    ExitGrace {
        child_turn: u64,
        first_seen_ms: i64,
        target_id: String,
        target_turn_at_event: Option<u64>,
        exit_code: Option<i32>,
        exit_reason: Option<String>,
    },
    Notified {
        child_turn: u64,
        reason: ChildWakeReason,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChildCondition {
    Done,
    Blocked,
    Exited {
        exit_code: Option<i32>,
        exit_reason: Option<String>,
    },
}

impl ChildCondition {
    const fn reason(&self) -> ChildWakeReason {
        match self {
            Self::Done => ChildWakeReason::DoneWithoutReport,
            Self::Blocked => ChildWakeReason::SustainedBlocked,
            Self::Exited { .. } => ChildWakeReason::ExitedWithoutReport,
        }
    }
}

/// Daemon-side supervision watcher for spawned child workers:
/// - Wakes a parent lead (or the live space lead after a lead transfer) if a child reaches
///   `AgentStatus::Done` without advancing the target's turn within `done_grace_ms`.
/// - Wakes a parent if a child stays continuously `AgentStatus::Blocked` for `blocked_debounce_ms`
///   (suppressing transient startup flashes).
/// - Wakes a parent if a previously-live child exits (`SessionLiveness::Finished`) without
///   reporting within `exit_grace_ms`.
///
/// Idempotent across daemon restarts via `fleet.done_notified`, `fleet.blocked_notified`, and
/// `fleet.exit_notified` labels stamped with the child's turn, and re-arms on subsequent turns.
#[derive(Debug)]
pub struct ChildWakeWatcher {
    done_grace_ms: i64,
    blocked_debounce_ms: i64,
    exit_grace_ms: i64,
    seen_live: BTreeSet<String>,
    states: BTreeMap<String, ChildSupervisionState>,
}

impl Default for ChildWakeWatcher {
    fn default() -> Self {
        Self::with_windows(
            DEFAULT_CHILD_WAKE_GRACE_MS,
            DEFAULT_BLOCKED_DEBOUNCE_MS,
            DEFAULT_EXIT_GRACE_MS,
        )
    }
}

impl ChildWakeWatcher {
    pub const fn new(done_grace_ms: i64) -> Self {
        Self::with_windows(
            done_grace_ms,
            DEFAULT_BLOCKED_DEBOUNCE_MS,
            DEFAULT_EXIT_GRACE_MS,
        )
    }

    pub const fn with_windows(
        done_grace_ms: i64,
        blocked_debounce_ms: i64,
        exit_grace_ms: i64,
    ) -> Self {
        Self {
            done_grace_ms,
            blocked_debounce_ms,
            exit_grace_ms,
            seen_live: BTreeSet::new(),
            states: BTreeMap::new(),
        }
    }

    pub fn poll_once(
        &mut self,
        host: &dyn SessionHost,
        now_ms: i64,
    ) -> Result<Vec<ChildWakeEvent>, SessionHostError> {
        let sessions = host.list_all_sessions()?;
        let by_id: BTreeMap<&str, &SessionInfo> =
            sessions.iter().map(|s| (s.id.as_str(), s)).collect();

        for s in &sessions {
            if s.is_live() {
                self.seen_live.insert(s.id.clone());
            }
        }
        self.seen_live.retain(|id| by_id.contains_key(id.as_str()));

        self.states.retain(|cid, state| {
            let Some(sess) = by_id.get(cid.as_str()).copied() else {
                return false;
            };
            let has_parent = sess
                .parent_id
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty());
            match state {
                ChildSupervisionState::DoneGrace { .. } => {
                    has_parent && sess.is_live() && sess.status == AgentStatus::Done
                }
                ChildSupervisionState::BlockedDebounce { .. } => {
                    has_parent && sess.is_live() && sess.status == AgentStatus::Blocked
                }
                ChildSupervisionState::ExitGrace { .. } => has_parent && !sess.is_live(),
                ChildSupervisionState::Notified { .. } => true,
            }
        });

        let mut events = Vec::new();
        for child in &sessions {
            if let Some(ev) = self.evaluate_child(host, child, &sessions, &by_id, now_ms) {
                events.push(ev);
            }
        }
        Ok(events)
    }

    fn classify_condition(
        &self,
        host: &dyn SessionHost,
        child: &SessionInfo,
        token: &str,
    ) -> Option<ChildCondition> {
        match &child.liveness {
            SessionLiveness::Live => match child.status {
                AgentStatus::Done => Some(ChildCondition::Done),
                AgentStatus::Blocked => Some(ChildCondition::Blocked),
                AgentStatus::Working | AgentStatus::Idle | AgentStatus::Unknown => None,
            },
            SessionLiveness::Finished { exit_code, reason } => {
                // Only wake for children observed live in this watcher so historical
                // kept sessions from before daemon start do not replay on restart.
                if !self.seen_live.contains(&child.id) {
                    return None;
                }
                // If the child already got accounted for as Done on this turn and then exited
                // cleanly with code 0, avoid sending a redundant exit wake.
                if *exit_code == Some(0)
                    && is_label_notified(host, &child.id, DONE_NOTIFIED_LABEL_KEY, token)
                {
                    return None;
                }
                Some(ChildCondition::Exited {
                    exit_code: *exit_code,
                    exit_reason: reason.clone(),
                })
            }
        }
    }

    const fn window_ms(&self, reason: ChildWakeReason) -> i64 {
        match reason {
            ChildWakeReason::DoneWithoutReport => self.done_grace_ms,
            ChildWakeReason::SustainedBlocked => self.blocked_debounce_ms,
            ChildWakeReason::ExitedWithoutReport => self.exit_grace_ms,
        }
    }

    fn armed_state(
        &self,
        child_id: &str,
        reason: ChildWakeReason,
        child_turn: u64,
        target_id: &str,
    ) -> Option<(i64, Option<u64>)> {
        match self.states.get(child_id) {
            Some(ChildSupervisionState::DoneGrace {
                child_turn: armed_turn,
                first_seen_ms,
                target_id: armed_target,
                target_turn_at_event,
            }) if reason == ChildWakeReason::DoneWithoutReport
                && *armed_turn == child_turn
                && armed_target.as_str() == target_id =>
            {
                Some((*first_seen_ms, *target_turn_at_event))
            }
            Some(ChildSupervisionState::BlockedDebounce {
                child_turn: armed_turn,
                first_seen_ms,
                target_id: armed_target,
                target_turn_at_event,
            }) if reason == ChildWakeReason::SustainedBlocked
                && *armed_turn == child_turn
                && armed_target.as_str() == target_id =>
            {
                Some((*first_seen_ms, *target_turn_at_event))
            }
            Some(ChildSupervisionState::ExitGrace {
                child_turn: armed_turn,
                first_seen_ms,
                target_id: armed_target,
                target_turn_at_event,
                ..
            }) if reason == ChildWakeReason::ExitedWithoutReport
                && *armed_turn == child_turn
                && armed_target.as_str() == target_id =>
            {
                Some((*first_seen_ms, *target_turn_at_event))
            }
            _ => None,
        }
    }

    fn arm_condition(
        &mut self,
        child_id: &str,
        condition: &ChildCondition,
        child_turn: u64,
        target_id: &str,
        target_turn: Option<u64>,
        now_ms: i64,
    ) {
        let next_state = match condition {
            ChildCondition::Done => ChildSupervisionState::DoneGrace {
                child_turn,
                first_seen_ms: now_ms,
                target_id: target_id.to_owned(),
                target_turn_at_event: target_turn,
            },
            ChildCondition::Blocked => ChildSupervisionState::BlockedDebounce {
                child_turn,
                first_seen_ms: now_ms,
                target_id: target_id.to_owned(),
                target_turn_at_event: target_turn,
            },
            ChildCondition::Exited {
                exit_code,
                exit_reason,
            } => ChildSupervisionState::ExitGrace {
                child_turn,
                first_seen_ms: now_ms,
                target_id: target_id.to_owned(),
                target_turn_at_event: target_turn,
                exit_code: *exit_code,
                exit_reason: exit_reason.clone(),
            },
        };
        self.states.insert(child_id.to_owned(), next_state);
    }

    fn evaluate_child(
        &mut self,
        host: &dyn SessionHost,
        child: &SessionInfo,
        sessions: &[SessionInfo],
        by_id: &BTreeMap<&str, &SessionInfo>,
        now_ms: i64,
    ) -> Option<ChildWakeEvent> {
        let parent_id = child
            .parent_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())?;
        let child_turn = child.turn.unwrap_or(0);
        let token = child_turn.to_string();

        let condition = self.classify_condition(host, child, &token)?;
        let reason = condition.reason();
        let label_key = reason.label_key();

        let Some(target) = resolve_wake_target(host, child, parent_id, sessions, by_id) else {
            if !matches!(
                self.states.get(&child.id),
                Some(ChildSupervisionState::Notified { .. })
            ) {
                self.states.remove(&child.id);
            }
            return None;
        };
        let target_session = target.session();
        let target_id = target_session.id.as_str();

        if matches!(
            self.states.get(&child.id),
            Some(ChildSupervisionState::Notified {
                child_turn: done_turn,
                reason: done_reason,
            }) if *done_turn == child_turn && *done_reason == reason
        ) {
            return None;
        }

        let Some((first_seen_ms, target_turn_at_event)) =
            self.armed_state(&child.id, reason, child_turn, target_id)
        else {
            if is_label_notified(host, &child.id, label_key, &token) {
                self.states.insert(
                    child.id.clone(),
                    ChildSupervisionState::Notified { child_turn, reason },
                );
                return None;
            }
            self.arm_condition(
                &child.id,
                &condition,
                child_turn,
                target_id,
                target_session.turn,
                now_ms,
            );
            return None;
        };

        if let (Some(before), Some(now_turn)) = (target_turn_at_event, target_session.turn)
            && now_turn > before
        {
            let _ = host.set_label(&child.id, label_key, Some(&token));
            self.states.insert(
                child.id.clone(),
                ChildSupervisionState::Notified { child_turn, reason },
            );
            return None;
        }

        let elapsed_ms = now_ms.saturating_sub(first_seen_ms);
        if elapsed_ms < self.window_ms(reason) || target_session.status == AgentStatus::Working {
            return None;
        }

        if is_label_notified(host, &child.id, label_key, &token) {
            self.states.insert(
                child.id.clone(),
                ChildSupervisionState::Notified { child_turn, reason },
            );
            return None;
        }

        self.send_fallback_wake(
            host, child, target_id, child_turn, &token, &condition, elapsed_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn send_fallback_wake(
        &mut self,
        host: &dyn SessionHost,
        child: &SessionInfo,
        target_id: &str,
        child_turn: u64,
        token: &str,
        condition: &ChildCondition,
        elapsed_ms: i64,
    ) -> Option<ChildWakeEvent> {
        let display = if child.label.trim().is_empty() {
            child.id.as_str()
        } else {
            child.label.as_str()
        };
        if crate::session_health::is_session_unhealthy(host, target_id) {
            return None;
        }
        let reason = condition.reason();
        let (event_id, summary) = match condition {
            ChildCondition::Done => (
                format!("child-done:{}:{child_turn}", child.id),
                format!(
                    "child {} ({display}) finished (done) without reporting; inspect with `hc read {}` or close with `fleet close {}`",
                    child.id, child.id, child.id
                ),
            ),
            ChildCondition::Blocked => {
                let secs = elapsed_ms.max(0) / 1_000;
                (
                    format!("child-blocked:{}:{child_turn}", child.id),
                    format!(
                        "child {} ({display}) has been blocked for {secs}s; inspect with `hc read {}` or close with `fleet close {}`",
                        child.id, child.id, child.id
                    ),
                )
            }
            ChildCondition::Exited {
                exit_code,
                exit_reason,
            } => {
                let detail = match (exit_code, exit_reason.as_deref()) {
                    (Some(code), Some(why)) if !why.trim().is_empty() => {
                        format!("exit={code}, reason={why}")
                    }
                    (Some(code), _) => format!("exit={code}"),
                    (None, Some(why)) if !why.trim().is_empty() => format!("reason={why}"),
                    (None, _) => "exited".to_owned(),
                };
                (
                    format!("child-exit:{}:{child_turn}", child.id),
                    format!(
                        "child {} ({display}) exited ({detail}) without reporting; inspect with `hc read {}` or close with `fleet close {}`",
                        child.id, child.id, child.id
                    ),
                )
            }
        };
        let signal = FleetSignal::EventWake { event_id, summary };
        match host.send_signal(target_id, &signal) {
            Ok(()) => {
                let _ = host.set_label(&child.id, reason.label_key(), Some(token));
                self.states.insert(
                    child.id.clone(),
                    ChildSupervisionState::Notified { child_turn, reason },
                );
                Some(ChildWakeEvent {
                    child_id: child.id.clone(),
                    child_label: display.to_owned(),
                    parent_id: target_id.to_owned(),
                    child_turn,
                    reason,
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

fn is_label_notified(host: &dyn SessionHost, child_id: &str, key: &str, token: &str) -> bool {
    matches!(
        host.get_label(child_id, key),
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
        assert_eq!(woke[0].reason, ChildWakeReason::DoneWithoutReport);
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
        assert_eq!(woke2[0].reason, ChildWakeReason::DoneWithoutReport);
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
        assert_eq!(woke[0].reason, ChildWakeReason::DoneWithoutReport);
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
        assert_eq!(woke[0].reason, ChildWakeReason::DoneWithoutReport);
        assert_eq!(host.delivered_signals()?.len(), 1);
        assert_eq!(host.delivered_signals()?[0].0, new_lead);
        Ok(())
    }

    #[test]
    fn suppresses_transient_blocked_flash_and_wakes_only_when_sustained()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = spawn_sim(&host, "lead", None)?;
        let worker = spawn_sim(&host, "w1-auth", Some(&lead))?;

        host.set_session_state(&lead, AgentStatus::Idle, Some(1))?;
        host.set_session_state(&worker, AgentStatus::Blocked, Some(0))?;

        let mut watcher = ChildWakeWatcher::with_windows(45_000, 15_000, 5_000);

        // Transient startup auth flash: blocked at t=1s, clears to working at t=4s -> 0 wakes.
        assert_eq!(watcher.poll_once(&host, 1_000)?, Vec::new());
        host.set_session_state(&worker, AgentStatus::Working, Some(0))?;
        assert_eq!(watcher.poll_once(&host, 4_000)?, Vec::new());
        assert_eq!(watcher.poll_once(&host, 25_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?, Vec::new());

        // Real sustained block starting at t=30s: still silent at t=44.999s, wakes once at t=45s.
        host.set_session_state(&worker, AgentStatus::Blocked, Some(1))?;
        assert_eq!(watcher.poll_once(&host, 30_000)?, Vec::new());
        assert_eq!(watcher.poll_once(&host, 44_999)?, Vec::new());
        let woke = watcher.poll_once(&host, 45_000)?;
        assert_eq!(woke.len(), 1);
        assert_eq!(woke[0].child_id, worker);
        assert_eq!(woke[0].parent_id, lead);
        assert_eq!(woke[0].reason, ChildWakeReason::SustainedBlocked);
        assert_eq!(
            host.get_label(&worker, BLOCKED_NOTIFIED_LABEL_KEY)?
                .as_deref(),
            Some("1")
        );

        // Does not repeat on subsequent polls or after daemon restart.
        assert_eq!(watcher.poll_once(&host, 80_000)?, Vec::new());
        let mut restarted = ChildWakeWatcher::with_windows(45_000, 15_000, 5_000);
        assert_eq!(restarted.poll_once(&host, 90_000)?, Vec::new());
        assert_eq!(restarted.poll_once(&host, 120_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?.len(), 1);

        // If unblocked on the same turn and later finishes Done, Done wake still works!
        host.set_session_state(&worker, AgentStatus::Working, Some(1))?;
        assert_eq!(restarted.poll_once(&host, 125_000)?, Vec::new());
        host.set_session_state(&worker, AgentStatus::Done, Some(1))?;
        assert_eq!(restarted.poll_once(&host, 130_000)?, Vec::new());
        let done_wake = restarted.poll_once(&host, 175_000)?;
        assert_eq!(done_wake.len(), 1);
        assert_eq!(done_wake[0].reason, ChildWakeReason::DoneWithoutReport);
        assert_eq!(host.delivered_signals()?.len(), 2);
        Ok(())
    }

    #[test]
    fn wakes_once_on_live_child_unreported_exit_and_ignores_historical_finished()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = spawn_sim(&host, "lead", None)?;
        let old_dead = spawn_sim(&host, "w-old", Some(&lead))?;
        let live_worker = spawn_sim(&host, "w-crash", Some(&lead))?;

        host.set_session_state(&lead, AgentStatus::Idle, Some(1))?;
        host.set_session_finished(&old_dead, Some(1), Some("exited"))?;
        host.set_session_state(&live_worker, AgentStatus::Working, Some(1))?;

        let mut watcher = ChildWakeWatcher::with_windows(45_000, 15_000, 5_000);

        // Initial poll observes live_worker as live; old_dead was already finished before start.
        assert_eq!(watcher.poll_once(&host, 1_000)?, Vec::new());
        assert_eq!(watcher.poll_once(&host, 10_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?, Vec::new());

        // live_worker crashes with exit code 1 -> arms ExitGrace and wakes after 5s.
        host.set_session_finished(&live_worker, Some(1), Some("exited"))?;
        assert_eq!(watcher.poll_once(&host, 12_000)?, Vec::new());
        assert_eq!(watcher.poll_once(&host, 16_999)?, Vec::new());
        let woke = watcher.poll_once(&host, 17_000)?;
        assert_eq!(woke.len(), 1);
        assert_eq!(woke[0].child_id, live_worker);
        assert_eq!(woke[0].reason, ChildWakeReason::ExitedWithoutReport);
        assert_eq!(
            host.get_label(&live_worker, EXIT_NOTIFIED_LABEL_KEY)?
                .as_deref(),
            Some("1")
        );

        // Subsequent polls never double-wake.
        assert_eq!(watcher.poll_once(&host, 30_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?.len(), 1);
        Ok(())
    }

    #[test]
    fn closed_child_does_not_trigger_exit_wake() -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = spawn_sim(&host, "lead", None)?;
        let worker = spawn_sim(&host, "w-closed", Some(&lead))?;

        host.set_session_state(&lead, AgentStatus::Idle, Some(1))?;
        host.set_session_state(&worker, AgentStatus::Working, Some(1))?;

        let mut watcher = ChildWakeWatcher::with_windows(45_000, 15_000, 5_000);
        assert_eq!(watcher.poll_once(&host, 1_000)?, Vec::new());

        // Explicit `fleet close` removes the session completely -> 0 wakes.
        host.close_session(&worker)?;
        assert_eq!(watcher.poll_once(&host, 2_000)?, Vec::new());
        assert_eq!(watcher.poll_once(&host, 20_000)?, Vec::new());
        assert_eq!(host.delivered_signals()?, Vec::new());
        Ok(())
    }
}
