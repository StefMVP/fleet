use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::signals::FleetSignal;

/// Explicit kind of external wait tracked by the Fleet watch registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum WatchKind {
    GhRun,
    Land,
    Job,
}

impl WatchKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GhRun => "gh-run",
            Self::Land => "land",
            Self::Job => "job",
        }
    }

    /// Minimum polling cadence in milliseconds for each watch kind.
    /// GitHub Actions runs are polled at most once every 60 seconds to preserve API budget.
    pub const fn poll_interval_ms(self) -> i64 {
        match self {
            Self::GhRun => 60_000,
            Self::Land | Self::Job => 5_000,
        }
    }
}

impl fmt::Display for WatchKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WatchKind {
    type Err = WatchError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "gh-run" => Ok(Self::GhRun),
            "land" => Ok(Self::Land),
            "job" => Ok(Self::Job),
            other => Err(WatchError::InvalidKind(other.to_owned())),
        }
    }
}

/// Explicit lifecycle state for an external wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum WatchState {
    Active,
    Completed,
    Failed,
    Stalled,
    Cancelled,
}

impl WatchState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stalled => "stalled",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }

    /// Terminal outcomes that require waking the waiting session.
    pub const fn requires_wake(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Stalled)
    }
}

impl fmt::Display for WatchState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WatchState {
    type Err = WatchError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "active" => Ok(Self::Active),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "stalled" => Ok(Self::Stalled),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(WatchError::InvalidState(other.to_owned())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WatchError {
    #[error("invalid watch kind '{0}'; expected gh-run, land, or job")]
    InvalidKind(String),
    #[error("invalid watch state '{0}'")]
    InvalidState(String),
    #[error("watch field '{field}' must not be empty")]
    EmptyField { field: &'static str },
    #[error("invalid watch transition from {from} to {to}")]
    InvalidTransition { from: WatchState, to: WatchState },
    #[error("cannot mark active watch '{id}' as notified")]
    NotTerminal { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WatchRecord {
    pub id: String,
    pub kind: WatchKind,
    pub target: String,
    pub repo: Option<String>,
    pub session_id: String,
    pub state: WatchState,
    pub detail: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub notified_at_ms: Option<i64>,
    pub stall_after_secs: u64,
}

impl WatchRecord {
    pub fn new(
        id: impl Into<String>,
        kind: WatchKind,
        target: impl Into<String>,
        repo: Option<String>,
        session_id: impl Into<String>,
        stall_after_secs: u64,
        now_ms: i64,
    ) -> Result<Self, WatchError> {
        let id = id.into().trim().to_owned();
        let target = target.into().trim().to_owned();
        let session_id = session_id.into().trim().to_owned();
        if id.is_empty() {
            return Err(WatchError::EmptyField { field: "id" });
        }
        if target.is_empty() {
            return Err(WatchError::EmptyField { field: "target" });
        }
        if session_id.is_empty() {
            return Err(WatchError::EmptyField {
                field: "session_id",
            });
        }
        Ok(Self {
            id,
            kind,
            target,
            repo: repo.and_then(|r| {
                let t = r.trim().to_owned();
                (!t.is_empty()).then_some(t)
            }),
            session_id,
            state: WatchState::Active,
            detail: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            notified_at_ms: None,
            stall_after_secs: stall_after_secs.max(1),
        })
    }

    /// Value stored in the Herdr `waiting=<kind>:<target>` label.
    pub fn wait_label_value(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.target)
    }

    pub fn is_poll_due(&self, last_polled_ms: Option<i64>, now_ms: i64) -> bool {
        if !self.state.is_active() {
            return false;
        }
        match last_polled_ms {
            None => true,
            Some(prev) => now_ms.saturating_sub(prev) >= self.kind.poll_interval_ms(),
        }
    }

    pub fn is_stalled(&self, now_ms: i64) -> bool {
        if !self.state.is_active() {
            return false;
        }
        let limit_ms =
            i64::try_from(self.stall_after_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        now_ms.saturating_sub(self.updated_at_ms) >= limit_ms
    }

    pub fn touch_progress(
        &mut self,
        detail: Option<String>,
        now_ms: i64,
    ) -> Result<(), WatchError> {
        if !self.state.is_active() {
            return Err(WatchError::InvalidTransition {
                from: self.state,
                to: WatchState::Active,
            });
        }
        if detail.is_some() {
            self.detail = detail;
        }
        self.updated_at_ms = now_ms;
        Ok(())
    }

    /// Transitions an `Active` watch into a terminal state (`Completed`, `Failed`, `Stalled`, or `Cancelled`).
    /// Terminal states are strictly absorbing.
    pub fn transition(
        &mut self,
        next: WatchState,
        detail: Option<String>,
        now_ms: i64,
    ) -> Result<(), WatchError> {
        if !self.state.is_active() || !next.is_terminal() {
            return Err(WatchError::InvalidTransition {
                from: self.state,
                to: next,
            });
        }
        self.state = next;
        if detail.is_some() {
            self.detail = detail;
        }
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub const fn should_notify(&self) -> bool {
        self.state.requires_wake() && self.notified_at_ms.is_none()
    }

    /// Idempotently stamps `notified_at_ms` on a terminal watch.
    /// Returns `Ok(true)` the first time, `Ok(false)` if already notified.
    pub fn mark_notified(&mut self, now_ms: i64) -> Result<bool, WatchError> {
        if !self.state.is_terminal() {
            return Err(WatchError::NotTerminal {
                id: self.id.clone(),
            });
        }
        if self.notified_at_ms.is_some() {
            return Ok(false);
        }
        self.notified_at_ms = Some(now_ms);
        self.updated_at_ms = now_ms;
        Ok(true)
    }

    pub fn wake_signal(&self) -> FleetSignal {
        let suffix = self
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(String::new, |d| format!(": {d}"));
        FleetSignal::EventWake {
            event_id: format!("watch:{}", self.id),
            summary: format!(
                "watch {} ({}:{}) -> {}{suffix}",
                self.id,
                self.kind.as_str(),
                self.target,
                self.state.as_str(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_lifecycle_enforces_terminal_absorption_and_single_notification()
    -> Result<(), WatchError> {
        let mut w = WatchRecord::new(
            "w-1",
            WatchKind::GhRun,
            "12345",
            Some("StefMVP/fleet".to_owned()),
            "t1",
            180,
            1_000,
        )?;
        assert_eq!(w.wait_label_value(), "gh-run:12345");
        assert!(w.is_poll_due(None, 1_000));
        assert!(!w.is_poll_due(Some(1_000), 60_999));
        assert!(w.is_poll_due(Some(1_000), 61_000));
        assert!(matches!(
            w.mark_notified(2_000),
            Err(WatchError::NotTerminal { .. })
        ));

        w.transition(WatchState::Completed, Some("success".to_owned()), 61_000)?;
        assert!(w.should_notify());
        assert!(matches!(
            w.transition(WatchState::Failed, None, 62_000),
            Err(WatchError::InvalidTransition { .. })
        ));
        assert!(w.mark_notified(61_100)?);
        assert!(!w.should_notify());
        assert!(!w.mark_notified(61_200)?);
        Ok(())
    }
}
