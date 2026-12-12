pub mod bot;
pub mod child_wake;
pub mod job_reaper;
pub mod launch;
pub mod session_health;
pub mod watch;
pub mod worktree;

use std::path::{Path, PathBuf};

use fleet_adapters::clock::Clock;
use fleet_adapters::session_host::{CreateSessionRequest, SessionHost, SessionHostError};
use fleet_core::owner::{OwnerPolicy, PaneContext};
use fleet_core::signals::FleetSignal;
use fleet_core::state::{AttemptId, JobRecord, LeaseEpoch};
use fleet_store::{FleetStore, StoreError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DispatchError {
    #[error("refused: target workspace or path belongs to owner")]
    OwnerProtected,
    #[error("session host error: {0}")]
    Host(#[from] SessionHostError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone)]
pub struct DispatchRequest {
    pub id: String,
    pub title: String,
    pub repo: String,
    pub branch: String,
    pub cwd: PathBuf,
    pub workspace_hint: Option<String>,
    pub command: Vec<String>,
    pub prompt: String,
}

#[derive(Debug)]
pub struct Dispatcher<'a> {
    store: &'a mut FleetStore,
    host: &'a dyn SessionHost,
    clock: &'a dyn Clock,
    owner_policy: &'a OwnerPolicy,
}

impl<'a> Dispatcher<'a> {
    pub const fn new(
        store: &'a mut FleetStore,
        host: &'a dyn SessionHost,
        clock: &'a dyn Clock,
        owner_policy: &'a OwnerPolicy,
    ) -> Self {
        Self {
            store,
            host,
            clock,
            owner_policy,
        }
    }

    pub fn dispatch<F>(
        &mut self,
        req: &DispatchRequest,
        is_registered_worktree: F,
    ) -> Result<JobRecord, DispatchError>
    where
        F: Fn(&Path, &Path) -> bool,
    {
        let canon = worktree::canonical_path_for_policy(&req.cwd);
        let pane = PaneContext {
            workspace_id: req.workspace_hint.as_deref(),
            cwd: Some(canon.as_path()),
            foreground_cwd: Some(canon.as_path()),
        };
        if self
            .owner_policy
            .is_owner_pane(&pane, is_registered_worktree)
        {
            return Err(DispatchError::OwnerProtected);
        }

        let session = self.host.create_session(&CreateSessionRequest {
            label: req.id.clone(),
            cwd: req.cwd.clone(),
            workspace_hint: req.workspace_hint.clone(),
            parent_session: None,
            command: req.command.clone(),
            env: std::collections::BTreeMap::new(),
            metadata: std::collections::BTreeMap::new(),
        })?;
        let now_ms = self.clock.now_ms();
        let mut record = JobRecord::new(&req.id, &req.title, &req.repo, &req.branch, now_ms);
        record.session_id = Some(session.id.clone());
        self.store.insert_job(&record)?;
        self.host.send_prompt(&session.id, &req.prompt)?;
        Ok(record)
    }

    /// Starts a new fenced attempt on a fresh session (checkpoint handoff or host migration).
    /// Bumps `(attempt, lease_epoch)` so any surviving worker from the prior attempt is fenced.
    pub fn handoff_checkpoint(
        &mut self,
        job_id: &str,
        cwd: &Path,
        command: Vec<String>,
        handoff_prompt: &str,
        backend: Option<String>,
    ) -> Result<JobRecord, DispatchError> {
        let session = self.host.create_session(&CreateSessionRequest {
            label: format!("{job_id}-handoff"),
            cwd: cwd.to_path_buf(),
            workspace_hint: None,
            parent_session: None,
            command,
            env: std::collections::BTreeMap::new(),
            metadata: std::collections::BTreeMap::new(),
        })?;
        let now_ms = self.clock.now_ms();
        let updated =
            self.store
                .start_next_attempt(job_id, Some(session.id.clone()), backend, now_ms)?;
        self.host.send_prompt(&session.id, handoff_prompt)?;
        Ok(updated)
    }

    pub fn record_progress(
        &mut self,
        job_id: &str,
        attempt: AttemptId,
        epoch: LeaseEpoch,
        note: &str,
    ) -> Result<JobRecord, DispatchError> {
        let now_ms = self.clock.now_ms();
        Ok(self
            .store
            .record_progress(job_id, attempt, epoch, note, now_ms)?)
    }

    pub fn push_signal(&self, session_id: &str, signal: &FleetSignal) -> Result<(), DispatchError> {
        self.host.send_signal(session_id, signal)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use fleet_adapters::clock::SimClock;
    use fleet_adapters::session_host::SimSessionHost;

    use super::*;

    #[test]
    fn dispatch_blocks_owner_checkout_and_allows_registered_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let clock = SimClock::new(10_000);
        let policy = OwnerPolicy::new(["w1".to_owned()], ["/src/app".to_owned()])?;
        let mut dispatcher = Dispatcher::new(&mut store, &host, &clock, &policy);

        // Owner checkout must be refused before creating any session or ledger row.
        let owner_req = DispatchRequest {
            id: "bad-1".to_owned(),
            title: "Should fail".to_owned(),
            repo: "org/app".to_owned(),
            branch: "fix/a".to_owned(),
            cwd: PathBuf::from("/src/app"),
            workspace_hint: Some("work".to_owned()),
            command: vec!["codex".to_owned()],
            prompt: "hello".to_owned(),
        };
        assert!(matches!(
            dispatcher.dispatch(&owner_req, |_, _| false),
            Err(DispatchError::OwnerProtected)
        ));
        assert_eq!(host.list_sessions()?, vec![]);

        // Registered linked worktree succeeds and delivers signals cleanly.
        let wt_req = DispatchRequest {
            id: "good-1".to_owned(),
            cwd: PathBuf::from("/src/app/.worktrees/fix-a"),
            ..owner_req
        };
        let record = dispatcher.dispatch(&wt_req, |repo, wt| {
            repo == Path::new("/src/app") && wt == Path::new("/src/app/.worktrees/fix-a")
        })?;
        let sid = record.session_id.as_deref().ok_or("missing session_id")?;
        dispatcher.push_signal(
            sid,
            &FleetSignal::TimeboxWarning {
                pct_elapsed: 75,
                remaining_secs: 600,
            },
        )?;
        assert_eq!(host.delivered_signals()?.len(), 1);
        Ok(())
    }
}
