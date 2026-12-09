use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::signals::FleetSignal;

/// Upper bound on how long any watch stays open before it expires.
pub const DEFAULT_EXPIRE_SECS: u64 = 86_400;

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

    /// Default time without observed progress before a watch sends a stall wake.
    /// GitHub runs get 420s because single steps (Docker builds) often run 4-6 minutes.
    pub const fn default_stall_secs(self) -> u64 {
        match self {
            Self::GhRun => 420,
            Self::Land | Self::Job => 180,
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
///
/// `Active` and `Stalled` are open: the daemon keeps polling the target. `Stalled` only means
/// "no progress for `stall_after_secs`"; it never ends the watch. `Completed`, `Failed`,
/// `Expired`, and `Cancelled` are terminal and absorbing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum WatchState {
    Active,
    Stalled,
    Completed,
    Failed,
    Expired,
    Cancelled,
}

impl WatchState {
    pub const ALL: [Self; 6] = [
        Self::Active,
        Self::Stalled,
        Self::Completed,
        Self::Failed,
        Self::Expired,
        Self::Cancelled,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Stalled => "stalled",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    /// Open watches are still polled and keep the session's `waiting=` label.
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Active | Self::Stalled)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_open()
    }

    /// Entering this state owes the waiting session one wake.
    pub const fn owes_wake(self) -> bool {
        match self {
            Self::Stalled | Self::Completed | Self::Failed | Self::Expired => true,
            Self::Active | Self::Cancelled => false,
        }
    }

    /// Closed transition table. Terminal states are absorbing; `Stalled -> Active` is the
    /// re-arm edge taken when progress resumes.
    pub const fn can_transition_to(self, next: Self) -> bool {
        match (self, next) {
            (
                Self::Active,
                Self::Stalled | Self::Completed | Self::Failed | Self::Expired | Self::Cancelled,
            )
            | (
                Self::Stalled,
                Self::Active | Self::Completed | Self::Failed | Self::Expired | Self::Cancelled,
            ) => true,
            (Self::Active, Self::Active)
            | (Self::Stalled, Self::Stalled)
            | (Self::Completed | Self::Failed | Self::Expired | Self::Cancelled, _) => false,
        }
    }

    /// SQL `IN (...)` list of open state names, derived from `is_open`.
    pub fn open_sql_list() -> String {
        Self::ALL
            .iter()
            .filter(|s| s.is_open())
            .map(|s| format!("'{}'", s.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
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
            "stalled" => Ok(Self::Stalled),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "expired" => Ok(Self::Expired),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(WatchError::InvalidState(other.to_owned())),
        }
    }
}

/// Delivery status of the wake owed for the watch's current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum WatchNotice {
    /// The current state owes no wake (`Active`, `Cancelled`).
    NotDue,
    /// A wake is owed and not yet delivered; the daemon retries every tick.
    Pending,
    /// The wake reached the session.
    Delivered { at_ms: i64 },
    /// The session no longer exists; the wake was dropped.
    SessionGone { at_ms: i64 },
}

impl WatchNotice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotDue => "not-due",
            Self::Pending => "pending",
            Self::Delivered { .. } => "delivered",
            Self::SessionGone { .. } => "session-gone",
        }
    }

    pub const fn settled_at_ms(self) -> Option<i64> {
        match self {
            Self::Delivered { at_ms } | Self::SessionGone { at_ms } => Some(at_ms),
            Self::NotDue | Self::Pending => None,
        }
    }

    /// Rebuilds a notice from its stored name and settle timestamp.
    pub fn from_parts(name: &str, settled_at_ms: Option<i64>) -> Result<Self, WatchError> {
        match (name.trim(), settled_at_ms) {
            ("not-due", None) => Ok(Self::NotDue),
            ("pending", None) => Ok(Self::Pending),
            ("delivered", Some(at_ms)) => Ok(Self::Delivered { at_ms }),
            ("session-gone", Some(at_ms)) => Ok(Self::SessionGone { at_ms }),
            (other, at) => Err(WatchError::InvalidNotice(format!("{other} at={at:?}"))),
        }
    }
}

impl fmt::Display for WatchNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of one wake delivery attempt that settles a pending notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeOutcome {
    Delivered,
    SessionGone,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WatchError {
    #[error("invalid watch kind '{0}'; expected gh-run, land, or job")]
    InvalidKind(String),
    #[error("invalid watch state '{0}'")]
    InvalidState(String),
    #[error("invalid watch notice '{0}'")]
    InvalidNotice(String),
    #[error("watch field '{field}' must not be empty")]
    EmptyField { field: &'static str },
    #[error("invalid watch target '{target}': {reason}")]
    InvalidTarget { target: String, reason: String },
    #[error("invalid watch transition from {from} to {to}")]
    InvalidTransition { from: WatchState, to: WatchState },
    #[error("watch '{id}' has notice {notice} in state {state}")]
    InconsistentNotice {
        id: String,
        state: WatchState,
        notice: WatchNotice,
    },
    #[error("watch '{id}' has no pending notice to settle")]
    NoPendingNotice { id: String },
}

/// Splits a `gh-run` target into `(run_id, repo)`. Accepts `ID`, `OWNER/REPO:ID`, and
/// `https://github.com/OWNER/REPO/actions/runs/ID[/...]`. A repo in the target must match `repo`.
pub fn normalize_gh_run_target(
    target: &str,
    repo: Option<&str>,
) -> Result<(String, Option<String>), WatchError> {
    let raw = target.trim();
    let invalid = |reason: &str| WatchError::InvalidTarget {
        target: raw.to_owned(),
        reason: reason.to_owned(),
    };
    let (embedded_repo, run_id) = if let Some(rest) = raw
        .strip_prefix("https://github.com/")
        .or_else(|| raw.strip_prefix("http://github.com/"))
    {
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            [owner, name, "actions", "runs", id, ..] => (Some(format!("{owner}/{name}")), *id),
            _ => {
                return Err(invalid(
                    "expected https://github.com/OWNER/REPO/actions/runs/ID",
                ));
            }
        }
    } else if let Some((repo_part, id)) = raw.rsplit_once(':') {
        (Some(repo_part.trim().to_owned()), id.trim())
    } else {
        (None, raw)
    };
    if run_id.is_empty() || !run_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid("run id must be numeric"));
    }
    let flag_repo = repo.map(str::trim).filter(|r| !r.is_empty());
    let resolved = match (embedded_repo, flag_repo) {
        (Some(embedded), Some(flag)) if embedded != flag => {
            return Err(invalid(&format!("target repo {embedded} != --repo {flag}")));
        }
        (Some(embedded), _) => Some(embedded),
        (None, flag) => flag.map(str::to_owned),
    };
    if let Some(ref r) = resolved
        && (r.split('/').count() != 2 || r.split('/').any(str::is_empty))
    {
        return Err(invalid("repo must be OWNER/REPO"));
    }
    Ok((run_id.to_owned(), resolved))
}

/// Timing limits for one watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchLimits {
    pub stall_after_secs: u64,
    pub expire_after_secs: u64,
}

impl WatchLimits {
    pub const fn for_kind(kind: WatchKind) -> Self {
        Self {
            stall_after_secs: kind.default_stall_secs(),
            expire_after_secs: DEFAULT_EXPIRE_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WatchRecord {
    pub id: String,
    pub kind: WatchKind,
    pub target: String,
    pub repo: Option<String>,
    pub session_id: String,
    pub state: WatchState,
    pub notice: WatchNotice,
    /// Human-readable last observation (probe detail or outcome).
    pub detail: Option<String>,
    /// Probe fingerprint of the last observed progress; a new value means progress.
    pub progress_mark: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Time of the last observed progress; the stall clock runs from here.
    pub progress_at_ms: i64,
    pub stall_after_secs: u64,
    pub expire_after_secs: u64,
}

impl WatchRecord {
    pub fn new(
        id: impl Into<String>,
        kind: WatchKind,
        target: impl Into<String>,
        repo: Option<String>,
        session_id: impl Into<String>,
        limits: WatchLimits,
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
        let repo = repo.and_then(|r| {
            let t = r.trim().to_owned();
            (!t.is_empty()).then_some(t)
        });
        let (target, repo) = match kind {
            WatchKind::GhRun => normalize_gh_run_target(&target, repo.as_deref())?,
            WatchKind::Land | WatchKind::Job => (target, repo),
        };
        let stall_after_secs = limits.stall_after_secs.max(1);
        Ok(Self {
            id,
            kind,
            target,
            repo,
            session_id,
            state: WatchState::Active,
            notice: WatchNotice::NotDue,
            detail: None,
            progress_mark: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            progress_at_ms: now_ms,
            stall_after_secs,
            expire_after_secs: limits.expire_after_secs.max(stall_after_secs),
        })
    }

    /// Checks that the notice matches the state: only states that owe a wake carry one.
    pub fn validate(&self) -> Result<(), WatchError> {
        let consistent = match self.notice {
            WatchNotice::NotDue => !self.state.owes_wake(),
            WatchNotice::Pending
            | WatchNotice::Delivered { .. }
            | WatchNotice::SessionGone { .. } => self.state.owes_wake(),
        };
        if consistent {
            Ok(())
        } else {
            Err(WatchError::InconsistentNotice {
                id: self.id.clone(),
                state: self.state,
                notice: self.notice,
            })
        }
    }

    /// Value stored in the Herdr `waiting=<kind>:<target>` label.
    pub fn wait_label_value(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.target)
    }

    pub fn is_poll_due(&self, last_polled_ms: Option<i64>, now_ms: i64) -> bool {
        if !self.state.is_open() {
            return false;
        }
        match last_polled_ms {
            None => true,
            Some(prev) => now_ms.saturating_sub(prev) >= self.kind.poll_interval_ms(),
        }
    }

    fn secs_to_ms(secs: u64) -> i64 {
        i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)
    }

    pub fn stall_due(&self, now_ms: i64) -> bool {
        self.state == WatchState::Active
            && now_ms.saturating_sub(self.progress_at_ms) >= Self::secs_to_ms(self.stall_after_secs)
    }

    pub fn expiry_due(&self, now_ms: i64) -> bool {
        self.state.is_open()
            && now_ms.saturating_sub(self.created_at_ms) >= Self::secs_to_ms(self.expire_after_secs)
    }

    /// Moves the watch along one edge of the transition table and resets the owed notice.
    pub fn transition(
        &mut self,
        next: WatchState,
        detail: Option<String>,
        now_ms: i64,
    ) -> Result<(), WatchError> {
        if !self.state.can_transition_to(next) {
            return Err(WatchError::InvalidTransition {
                from: self.state,
                to: next,
            });
        }
        self.state = next;
        self.notice = if next.owes_wake() {
            WatchNotice::Pending
        } else {
            WatchNotice::NotDue
        };
        if detail.is_some() {
            self.detail = detail;
        }
        self.updated_at_ms = now_ms;
        Ok(())
    }

    /// Records a new progress mark. A `Stalled` watch re-arms to `Active`.
    pub fn observe_progress(
        &mut self,
        mark: String,
        detail: Option<String>,
        now_ms: i64,
    ) -> Result<(), WatchError> {
        match self.state {
            WatchState::Active => {
                if detail.is_some() {
                    self.detail = detail;
                }
                self.updated_at_ms = now_ms;
            }
            WatchState::Stalled => self.transition(WatchState::Active, detail, now_ms)?,
            WatchState::Completed
            | WatchState::Failed
            | WatchState::Expired
            | WatchState::Cancelled => {
                return Err(WatchError::InvalidTransition {
                    from: self.state,
                    to: WatchState::Active,
                });
            }
        }
        self.progress_mark = Some(mark);
        self.progress_at_ms = now_ms;
        Ok(())
    }

    /// Applies the expiry and stall deadlines. Expiry wins over stall.
    pub fn apply_deadlines(&mut self, now_ms: i64) -> Result<(), WatchError> {
        if self.expiry_due(now_ms) {
            let detail = format!(
                "no final state after {}s; last: {}",
                self.expire_after_secs,
                self.detail.as_deref().unwrap_or("-")
            );
            self.transition(WatchState::Expired, Some(detail), now_ms)
        } else if self.stall_due(now_ms) {
            self.transition(WatchState::Stalled, None, now_ms)
        } else {
            Ok(())
        }
    }

    /// Settles the pending notice for the current state.
    pub fn settle_notice(&mut self, outcome: NoticeOutcome, now_ms: i64) -> Result<(), WatchError> {
        if self.notice != WatchNotice::Pending {
            return Err(WatchError::NoPendingNotice {
                id: self.id.clone(),
            });
        }
        self.notice = match outcome {
            NoticeOutcome::Delivered => WatchNotice::Delivered { at_ms: now_ms },
            NoticeOutcome::SessionGone => WatchNotice::SessionGone { at_ms: now_ms },
        };
        self.updated_at_ms = now_ms;
        Ok(())
    }

    /// Event id unique per owed wake: one per stall episode, one for the terminal state.
    pub fn wake_event_id(&self) -> String {
        match self.state {
            WatchState::Stalled => format!("watch:{}:stalled:{}", self.id, self.progress_at_ms),
            WatchState::Active
            | WatchState::Completed
            | WatchState::Failed
            | WatchState::Expired
            | WatchState::Cancelled => format!("watch:{}:{}", self.id, self.state.as_str()),
        }
    }

    pub fn wake_signal(&self) -> FleetSignal {
        let detail = self
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tail = match self.state {
            WatchState::Stalled => format!(
                ": no progress for {}s (last: {}); still watching, a final wake follows",
                self.stall_after_secs,
                detail.unwrap_or("-"),
            ),
            WatchState::Active
            | WatchState::Completed
            | WatchState::Failed
            | WatchState::Expired
            | WatchState::Cancelled => detail.map_or_else(String::new, |d| format!(": {d}")),
        };
        FleetSignal::EventWake {
            event_id: self.wake_event_id(),
            summary: format!(
                "watch {} ({}:{}) -> {}{tail}",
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

    fn gh_watch(now_ms: i64) -> Result<WatchRecord, WatchError> {
        WatchRecord::new(
            "w-1",
            WatchKind::GhRun,
            "12345",
            Some("StefMVP/fleet".to_owned()),
            "t1",
            WatchLimits {
                stall_after_secs: 420,
                expire_after_secs: 3_600,
            },
            now_ms,
        )
    }

    #[test]
    fn transition_table_is_closed_and_terminal_states_absorb() {
        for from in WatchState::ALL {
            for to in WatchState::ALL {
                let allowed = from.can_transition_to(to);
                if from.is_terminal() {
                    assert!(!allowed, "{from} -> {to} must be refused");
                }
                if from == to {
                    assert!(!allowed, "{from} self-loop must be refused");
                }
            }
            assert_eq!(from.as_str().parse::<WatchState>(), Ok(from));
        }
        assert!(WatchState::Stalled.is_open());
        assert!(WatchState::Stalled.can_transition_to(WatchState::Completed));
        assert!(WatchState::Stalled.can_transition_to(WatchState::Active));
        assert_eq!(WatchState::open_sql_list(), "'active', 'stalled'");
    }

    #[test]
    fn stall_is_open_and_completion_after_stall_owes_a_second_wake() -> Result<(), WatchError> {
        let mut w = gh_watch(0)?;
        assert_eq!(w.wait_label_value(), "gh-run:12345");
        assert!(w.is_poll_due(None, 0));
        assert!(!w.is_poll_due(Some(0), 59_999));
        assert!(w.is_poll_due(Some(0), 60_000));

        w.apply_deadlines(419_999)?;
        assert_eq!(w.state, WatchState::Active);
        w.apply_deadlines(420_000)?;
        assert_eq!(
            (w.state, w.notice),
            (WatchState::Stalled, WatchNotice::Pending)
        );
        let stall_id = w.wake_event_id();
        w.settle_notice(NoticeOutcome::Delivered, 420_100)?;
        assert!(
            w.is_poll_due(Some(420_000), 480_000),
            "stalled watch keeps polling"
        );

        w.transition(
            WatchState::Completed,
            Some("conclusion=success".to_owned()),
            500_000,
        )?;
        assert_eq!(w.notice, WatchNotice::Pending);
        assert_ne!(w.wake_event_id(), stall_id);
        w.validate()?;
        w.settle_notice(NoticeOutcome::Delivered, 500_100)?;
        assert!(matches!(
            w.settle_notice(NoticeOutcome::Delivered, 500_200),
            Err(WatchError::NoPendingNotice { .. })
        ));
        assert!(matches!(
            w.transition(WatchState::Failed, None, 600_000),
            Err(WatchError::InvalidTransition { .. })
        ));
        Ok(())
    }

    #[test]
    fn progress_rearms_stalled_watch_and_expiry_bounds_it() -> Result<(), WatchError> {
        let mut w = gh_watch(0)?;
        w.apply_deadlines(420_000)?;
        assert_eq!(w.state, WatchState::Stalled);
        w.observe_progress("steps=3/9".to_owned(), None, 430_000)?;
        assert_eq!(
            (w.state, w.notice),
            (WatchState::Active, WatchNotice::NotDue)
        );
        w.apply_deadlines(849_999)?;
        assert_eq!(
            w.state,
            WatchState::Active,
            "stall clock restarts at progress"
        );
        w.apply_deadlines(3_600_000)?;
        assert_eq!(
            (w.state, w.notice),
            (WatchState::Expired, WatchNotice::Pending)
        );
        assert!(!w.is_poll_due(None, 3_700_000));
        Ok(())
    }

    #[test]
    fn notice_must_match_state() -> Result<(), WatchError> {
        assert_eq!(
            WatchNotice::from_parts("pending", None),
            Ok(WatchNotice::Pending)
        );
        assert!(WatchNotice::from_parts("delivered", None).is_err());
        assert!(WatchNotice::from_parts("not-due", Some(1)).is_err());
        let mut w = gh_watch(0)?;
        w.notice = WatchNotice::Pending;
        assert!(w.validate().is_err(), "active watch cannot owe a wake");
        Ok(())
    }

    #[test]
    fn gh_run_target_forms_normalize_to_numeric_id() {
        let ok = |t: &str, r: Option<&str>| normalize_gh_run_target(t, r);
        assert_eq!(
            ok("48216549977", None),
            Ok(("48216549977".to_owned(), None))
        );
        assert_eq!(
            ok("acme-org/platform:47968820426", None),
            Ok((
                "47968820426".to_owned(),
                Some("acme-org/platform".to_owned())
            ))
        );
        assert_eq!(
            ok(
                "https://github.com/acme-org/platform/actions/runs/48216549977/job/1",
                Some("acme-org/platform"),
            ),
            Ok((
                "48216549977".to_owned(),
                Some("acme-org/platform".to_owned())
            ))
        );
        assert!(ok("run-abc", None).is_err());
        assert!(ok("a/b:1", Some("c/d")).is_err());
        assert!(ok("nope:1", None).is_err());
    }
}
