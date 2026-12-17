use std::collections::BTreeMap;

use fleet_adapters::session_host::{AgentStatus, SessionHost};
use fleet_core::state::JobState;
use fleet_store::FleetStore;

use crate::DispatchError;

/// Default grace period before reaping an open job whose terminal session is no longer live (5 min).
pub const DEFAULT_JOB_REAP_GRACE_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReapedJob {
    pub job_id: String,
    pub session_id: String,
    pub previous_state: JobState,
}

/// Inspects open ledger jobs and transitions any `Running` or `Blocked` job whose `session_id`
/// is no longer present among live sessions — and whose `updated_at_ms` is older than `grace_ms` —
/// into the explicit closed `JobState::Orphaned` state.
///
/// If `host.list_sessions()` fails, returns `Err` without reaping any job so transient
/// session-host outages never cause false orphans.
pub fn reap_dead_session_jobs(
    store: &mut FleetStore,
    host: &dyn SessionHost,
    now_ms: i64,
    grace_ms: i64,
) -> Result<Vec<ReapedJob>, DispatchError> {
    let sessions = host.list_sessions()?;
    let sessions_by_id: BTreeMap<String, (bool, AgentStatus)> = sessions
        .into_iter()
        .map(|s| (s.id, (s.liveness.is_live(), s.status)))
        .collect();

    let open_jobs = store.list_open_jobs()?;
    let mut reaped = Vec::new();
    for job in open_jobs {
        match job.state {
            JobState::Running | JobState::Blocked => {
                if now_ms.saturating_sub(job.updated_at_ms) < grace_ms {
                    continue;
                }
                let (sid_label, reason) = match job.session_id.as_deref() {
                    None => (
                        "<none>".to_owned(),
                        format!(
                            "reaped sessionless job (no session_id after {}s grace)",
                            grace_ms.max(0) / 1000
                        ),
                    ),
                    Some(sid) => match sessions_by_id.get(sid) {
                        Some((true, status)) if *status != AgentStatus::Done => continue,
                        Some((true, AgentStatus::Done)) => (
                            sid.to_owned(),
                            format!(
                                "reaped done session {sid} (session done after {}s grace)",
                                grace_ms.max(0) / 1000
                            ),
                        ),
                        _ => (
                            sid.to_owned(),
                            format!(
                                "reaped dead session {sid} (not live after {}s grace)",
                                grace_ms.max(0) / 1000
                            ),
                        ),
                    },
                };
                store.transition_job(
                    &job.id,
                    JobState::Orphaned,
                    job.attempt,
                    job.lease_epoch,
                    Some(&reason),
                    now_ms,
                )?;
                reaped.push(ReapedJob {
                    job_id: job.id,
                    session_id: sid_label,
                    previous_state: job.state,
                });
            }
            JobState::Finished | JobState::Delivered | JobState::Dropped | JobState::Orphaned => {}
        }
    }
    Ok(reaped)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use fleet_adapters::session_host::{CreateSessionRequest, SimSessionHost};
    use fleet_core::state::JobRecord;

    use super::*;

    #[test]
    fn reaps_dead_session_jobs_after_grace_and_preserves_live_and_finished_jobs()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let live_session = host.create_session(&CreateSessionRequest {
            label: "live-worker".to_owned(),
            cwd: PathBuf::from("/tmp/wt"),
            workspace_hint: None,
            parent_session: None,
            command: vec!["codex".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;

        let mut live_job = JobRecord::new("job-live", "live", "fleet", "main", 1_000);
        live_job.session_id = Some(live_session.id);
        store.insert_job(&live_job)?;

        let mut dead_recent = JobRecord::new("job-dead-recent", "recent", "fleet", "main", 90_000);
        dead_recent.session_id = Some("t-dead-1".to_owned());
        store.insert_job(&dead_recent)?;

        let mut dead_old = JobRecord::new("job-dead-old", "old", "fleet", "main", 1_000);
        dead_old.session_id = Some("t-dead-2".to_owned());
        store.insert_job(&dead_old)?;

        let mut finished_dead = JobRecord::new("job-finished", "fin", "fleet", "main", 1_000);
        finished_dead.session_id = Some("t-dead-3".to_owned());
        store.insert_job(&finished_dead)?;
        store.transition_job(
            "job-finished",
            JobState::Finished,
            finished_dead.attempt,
            finished_dead.lease_epoch,
            None,
            2_000,
        )?;

        let reaped = reap_dead_session_jobs(&mut store, &host, 100_000, 60_000)?;
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].job_id, "job-dead-old");

        assert_eq!(
            store.get_job("job-dead-old")?.map(|j| j.state),
            Some(JobState::Orphaned)
        );
        assert_eq!(
            store.get_job("job-dead-recent")?.map(|j| j.state),
            Some(JobState::Running)
        );
        assert_eq!(
            store.get_job("job-live")?.map(|j| j.state),
            Some(JobState::Running)
        );
        assert_eq!(
            store.get_job("job-finished")?.map(|j| j.state),
            Some(JobState::Finished)
        );
        Ok(())
    }

    #[test]
    fn reaps_done_session_and_sessionless_stale_jobs() -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let done_session = host.create_session(&CreateSessionRequest {
            label: "done-worker".to_owned(),
            cwd: PathBuf::from("/tmp/wt"),
            workspace_hint: None,
            parent_session: None,
            command: vec!["codex".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        host.set_session_state(&done_session.id, AgentStatus::Done, None)?;

        let mut done_job = JobRecord::new("job-done-session", "done", "fleet", "main", 1_000);
        done_job.session_id = Some(done_session.id);
        store.insert_job(&done_job)?;

        let sessionless_job = JobRecord::new("job-no-session", "orphan", "fleet", "main", 1_000);
        store.insert_job(&sessionless_job)?;

        let reaped = reap_dead_session_jobs(&mut store, &host, 100_000, 60_000)?;
        let reaped_ids: Vec<&str> = reaped.iter().map(|r| r.job_id.as_str()).collect();
        assert!(reaped_ids.contains(&"job-done-session"));
        assert!(reaped_ids.contains(&"job-no-session"));
        assert_eq!(
            store.get_job("job-done-session")?.map(|j| j.state),
            Some(JobState::Orphaned)
        );
        assert_eq!(
            store.get_job("job-no-session")?.map(|j| j.state),
            Some(JobState::Orphaned)
        );
        Ok(())
    }
}
