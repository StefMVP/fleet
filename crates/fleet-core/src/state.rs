use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Monotonic attempt identifier for a single job. Prevents stale workers from writing
/// progress or closing a job after a handoff or relaunch.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct AttemptId(pub u64);

/// Monotonic lease epoch bumped on every ownership transfer, drain, or relaunch.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct LeaseEpoch(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum JobState {
    Running,
    Blocked,
    Finished,
    Delivered,
    Dropped,
    Orphaned,
}

impl JobState {
    pub const fn is_open(self) -> bool {
        match self {
            Self::Running | Self::Blocked | Self::Finished => true,
            Self::Delivered | Self::Dropped | Self::Orphaned => false,
        }
    }

    pub const fn is_closed(self) -> bool {
        !self.is_open()
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StateError {
    #[error("stale attempt token: expected attempt {expected}, got {actual}")]
    StaleAttempt { expected: u64, actual: u64 },
    #[error("stale lease epoch: expected epoch {expected}, got {actual}")]
    StaleLeaseEpoch { expected: u64, actual: u64 },
    #[error("invalid transition from {from:?} to {to:?}")]
    InvalidTransition { from: JobState, to: JobState },
    #[error("delivery requires proof text")]
    MissingProof,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobRecord {
    pub id: String,
    pub title: String,
    pub repo: String,
    pub branch: String,
    pub state: JobState,
    pub attempt: AttemptId,
    pub lease_epoch: LeaseEpoch,
    pub session_id: Option<String>,
    pub backend: Option<String>,
    pub note: Option<String>,
    pub proof: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub delivered_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
}

/// Resolves the unified trace ID from `FLEET_TRACE_ID`, falling back to `HC_TERMINAL_ID`.
pub fn resolve_trace_id_from<F>(get_env: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    for key in ["FLEET_TRACE_ID", "HC_TERMINAL_ID"] {
        if let Some(val) = get_env(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Resolves the unified trace ID from the current process environment.
pub fn resolve_trace_id() -> Option<String> {
    resolve_trace_id_from(|k| std::env::var(k).ok())
}

impl JobRecord {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        repo: impl Into<String>,
        branch: impl Into<String>,
        now_ms: i64,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            repo: repo.into(),
            branch: branch.into(),
            state: JobState::Running,
            attempt: AttemptId(1),
            lease_epoch: LeaseEpoch(1),
            session_id: None,
            backend: None,
            note: None,
            proof: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            finished_at_ms: None,
            delivered_at_ms: None,
            trace_id: None,
        }
    }

    pub fn verify_fence(&self, attempt: AttemptId, epoch: LeaseEpoch) -> Result<(), StateError> {
        if attempt != self.attempt {
            return Err(StateError::StaleAttempt {
                expected: self.attempt.0,
                actual: attempt.0,
            });
        }
        if epoch != self.lease_epoch {
            return Err(StateError::StaleLeaseEpoch {
                expected: self.lease_epoch.0,
                actual: epoch.0,
            });
        }
        Ok(())
    }

    pub fn record_progress(
        &mut self,
        attempt: AttemptId,
        epoch: LeaseEpoch,
        note: impl Into<String>,
        now_ms: i64,
    ) -> Result<(), StateError> {
        self.verify_fence(attempt, epoch)?;
        if self.state.is_closed() {
            return Err(StateError::InvalidTransition {
                from: self.state,
                to: self.state,
            });
        }
        self.note = Some(note.into());
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub fn transition(
        &mut self,
        target: JobState,
        attempt: AttemptId,
        epoch: LeaseEpoch,
        proof: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StateError> {
        self.verify_fence(attempt, epoch)?;
        if self.state == target {
            return Ok(());
        }
        let allowed = match (self.state, target) {
            (
                JobState::Running,
                JobState::Blocked
                | JobState::Finished
                | JobState::Delivered
                | JobState::Dropped
                | JobState::Orphaned,
            )
            | (
                JobState::Blocked,
                JobState::Running | JobState::Finished | JobState::Dropped | JobState::Orphaned,
            )
            | (
                JobState::Finished,
                JobState::Running | JobState::Blocked | JobState::Delivered | JobState::Dropped,
            ) => true,
            (
                JobState::Running
                | JobState::Blocked
                | JobState::Finished
                | JobState::Delivered
                | JobState::Dropped
                | JobState::Orphaned,
                JobState::Running
                | JobState::Blocked
                | JobState::Finished
                | JobState::Delivered
                | JobState::Dropped
                | JobState::Orphaned,
            ) => false,
        };
        if !allowed {
            return Err(StateError::InvalidTransition {
                from: self.state,
                to: target,
            });
        }
        match target {
            JobState::Delivered => {
                let trimmed = proof.map(str::trim).unwrap_or_default();
                if trimmed.is_empty() {
                    return Err(StateError::MissingProof);
                }
                self.proof = Some(trimmed.to_owned());
                self.delivered_at_ms = Some(now_ms);
            }
            JobState::Finished => {
                self.finished_at_ms = Some(now_ms);
            }
            JobState::Orphaned => {
                self.finished_at_ms = Some(now_ms);
                if let Some(reason) = proof.map(str::trim).filter(|s| !s.is_empty()) {
                    self.note = Some(reason.to_owned());
                }
            }
            JobState::Running | JobState::Blocked | JobState::Dropped => {}
        }
        self.state = target;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    /// Starts a new attempt (checkpoint handoff, host migration, or explicit reopen).
    /// Always advances both `attempt` and `lease_epoch`, fencing any previous worker.
    pub fn start_next_attempt(
        &mut self,
        session_id: Option<String>,
        backend: Option<String>,
        now_ms: i64,
    ) -> (AttemptId, LeaseEpoch) {
        self.attempt = AttemptId(self.attempt.0.saturating_add(1));
        self.lease_epoch = LeaseEpoch(self.lease_epoch.0.saturating_add(1));
        self.state = JobState::Running;
        self.session_id = session_id;
        self.backend = backend;
        self.updated_at_ms = now_ms;
        (self.attempt, self.lease_epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_trace_id_prefers_fleet_trace_id_then_hc_terminal_id() {
        let both = resolve_trace_id_from(|k| match k {
            "FLEET_TRACE_ID" => Some("tr-explicit".to_owned()),
            "HC_TERMINAL_ID" => Some("t6fh".to_owned()),
            _ => None,
        });
        assert_eq!(both.as_deref(), Some("tr-explicit"));

        let fallback = resolve_trace_id_from(|k| match k {
            "FLEET_TRACE_ID" => Some("   ".to_owned()),
            "HC_TERMINAL_ID" => Some("t6fh".to_owned()),
            _ => None,
        });
        assert_eq!(fallback.as_deref(), Some("t6fh"));

        let empty = resolve_trace_id_from(|_| None);
        assert!(empty.is_none());
    }
}
