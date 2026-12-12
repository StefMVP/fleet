use std::collections::BTreeSet;

use fleet_adapters::session_host::SessionHost;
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
    let live_ids: BTreeSet<String> = sessions
        .into_iter()
        .filter(|s| s.liveness.is_live())
        .map(|s| s.id)
        .collect();

    let open_jobs = store.list_open_jobs()?;
    let mut reaped = Vec::new();
    for job in open_jobs {
        match job.state {
            JobState::Running | JobState::Blocked => {
                let Some(ref sid) = job.session_id else {
                    continue;
                };
                if live_ids.contains(sid) {
                    continue;
                }
                if now_ms.saturating_sub(job.updated_at_ms) < grace_ms {
                    continue;
                }
                let reason = format!(
                    "reaped dead session {sid} (not live after {}s grace)",
                    grace_ms.max(0) / 1000
                );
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
                    session_id: sid.clone(),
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
}
