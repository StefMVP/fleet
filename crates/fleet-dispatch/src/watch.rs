use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use fleet_adapters::clock::Clock;
use fleet_adapters::session_host::{SessionHost, SessionHostError};
use fleet_adapters::transport::Transport;
use fleet_core::state::JobState;
use fleet_core::watch::{
    NoticeOutcome, WatchError, WatchKind, WatchNotice, WatchRecord, WatchState,
};
use fleet_store::{FleetStore, SandboxTaskState, StoreError};
use thiserror::Error;

pub const WAIT_LABEL_KEY: &str = "waiting";

#[derive(Debug, Error)]
pub enum WatchEngineError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("watch error: {0}")]
    Watch(#[from] WatchError),
    #[error("session host error: {0}")]
    Host(#[from] SessionHostError),
}

/// One observation of an external target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchProbeResult {
    /// Target still runs. `mark` fingerprints its progress; a new mark resets the stall clock.
    Pending {
        mark: String,
        detail: Option<String>,
    },
    Completed {
        detail: Option<String>,
    },
    Failed {
        detail: Option<String>,
    },
    /// Transient probe failure (network blip, locked DB); watch retries on next poll.
    ProbeError(String),
    /// Permanent misconfiguration or missing target (e.g. missing `.land/config.json`);
    /// fails the watch immediately instead of polling every 5s until expiry.
    PermanentError(String),
}

pub trait WatchProbe: Send + Sync + std::fmt::Debug {
    fn probe(&self, watch: &WatchRecord, store: &FleetStore) -> WatchProbeResult;
}

/// Live probe adapter used by `fleet serve` for `gh-run`, `land`, and `job` watches.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWatchProbe;

impl WatchProbe for SystemWatchProbe {
    fn probe(&self, watch: &WatchRecord, store: &FleetStore) -> WatchProbeResult {
        match watch.kind {
            WatchKind::Job => probe_job(watch, store),
            WatchKind::GhRun => probe_gh_run(watch),
            WatchKind::Land => probe_land(watch),
        }
    }
}

fn probe_job(watch: &WatchRecord, store: &FleetStore) -> WatchProbeResult {
    if let Ok(Some(task)) = store.get_sandbox_task(&watch.target) {
        return match task.state {
            SandboxTaskState::Succeeded => WatchProbeResult::Completed {
                detail: Some(format!("exit={}", task.exit_code.unwrap_or(0))),
            },
            SandboxTaskState::Failed | SandboxTaskState::Cancelled => WatchProbeResult::Failed {
                detail: task
                    .stderr
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| Some(format!("state={:?} exit={:?}", task.state, task.exit_code))),
            },
            SandboxTaskState::Queued
            | SandboxTaskState::Starting
            | SandboxTaskState::Running
            | SandboxTaskState::Stopping => WatchProbeResult::Pending {
                mark: format!("task:{:?}@{}", task.state, task.updated_at_ms),
                detail: Some(format!(
                    "{:?}@{}",
                    task.state,
                    task.backend.as_deref().unwrap_or("-")
                )),
            },
        };
    }

    if let Ok(Some(job)) = store.get_job(&watch.target) {
        return match job.state {
            JobState::Finished | JobState::Delivered => WatchProbeResult::Completed {
                detail: job.proof.or(job.note),
            },
            JobState::Dropped | JobState::Orphaned => WatchProbeResult::Failed { detail: job.note },
            JobState::Running | JobState::Blocked => WatchProbeResult::Pending {
                mark: format!("job:{:?}@{}", job.state, job.updated_at_ms),
                detail: job.note,
            },
        };
    }

    WatchProbeResult::Pending {
        mark: "missing".to_owned(),
        detail: Some("target not found yet".to_owned()),
    }
}

fn probe_gh_run(watch: &WatchRecord) -> WatchProbeResult {
    let mut args = vec![
        "gh",
        "run",
        "view",
        watch.target.as_str(),
        "--json",
        "status,conclusion,jobs",
    ];
    if let Some(ref repo) = watch.repo {
        args.push("--repo");
        args.push(repo.as_str());
    }
    let out = match Transport::Local.run(&args, None, None, Duration::from_secs(20)) {
        Ok(out) => out,
        Err(err) => return WatchProbeResult::ProbeError(err.to_string()),
    };
    if out.code != 0 {
        return WatchProbeResult::ProbeError(out.stderr.trim().to_owned());
    }
    parse_gh_run_json(&out.stdout)
}

fn lower_str(val: &serde_json::Value, key: &str) -> String {
    val.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Maps `gh run view --json status,conclusion,jobs` to a probe result. While the run is open,
/// the progress mark counts completed jobs and steps, so a long single step is not progress
/// but every finished step is.
pub fn parse_gh_run_json(raw: &str) -> WatchProbeResult {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return WatchProbeResult::ProbeError("invalid JSON from gh run view".to_owned());
    };
    let status = lower_str(&val, "status");
    let conclusion = lower_str(&val, "conclusion");
    if status == "completed" {
        let detail = Some(format!(
            "conclusion={}",
            if conclusion.is_empty() {
                "unknown"
            } else {
                conclusion.as_str()
            }
        ));
        return if matches!(conclusion.as_str(), "success" | "neutral" | "skipped") {
            WatchProbeResult::Completed { detail }
        } else {
            WatchProbeResult::Failed { detail }
        };
    }
    let jobs = val
        .get("jobs")
        .and_then(serde_json::Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let is_done = |v: &serde_json::Value| lower_str(v, "status") == "completed";
    let jobs_done = jobs.iter().filter(|j| is_done(j)).count();
    let steps: Vec<&serde_json::Value> = jobs
        .iter()
        .filter_map(|j| j.get("steps").and_then(serde_json::Value::as_array))
        .flatten()
        .collect();
    let steps_done = steps.iter().filter(|s| is_done(s)).count();
    let detail = format!(
        "status={status} jobs={jobs_done}/{} steps={steps_done}/{}",
        jobs.len(),
        steps.len()
    );
    WatchProbeResult::Pending {
        mark: detail.clone(),
        detail: Some(detail),
    }
}

fn is_permanent_land_probe_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("cannot read")
        || lower.contains(".land/config.json")
        || lower.contains("no such submission")
        || lower.contains("submission not found")
        || lower.contains("not found:")
}

fn probe_land(watch: &WatchRecord) -> WatchProbeResult {
    let cwd = watch.repo.as_deref().map(Path::new).filter(|p| p.is_dir());
    if let Some(repo) = watch.repo.as_deref() {
        let repo_path = Path::new(repo);
        if !repo_path.is_absolute() || !repo_path.is_dir() {
            return WatchProbeResult::PermanentError(format!(
                "invalid land watch repo path '{repo}' (must be an existing absolute directory)"
            ));
        }
    }
    let args = ["land", "status", watch.target.as_str(), "--json"];
    let out = match Transport::Local.run(&args, cwd, None, Duration::from_secs(10)) {
        Ok(out) => out,
        Err(err) => return WatchProbeResult::ProbeError(err.to_string()),
    };
    if out.code != 0 {
        let msg = out.stderr.trim().to_owned();
        return if is_permanent_land_probe_error(&msg) {
            WatchProbeResult::PermanentError(msg)
        } else {
            WatchProbeResult::ProbeError(msg)
        };
    }
    parse_land_status_json(&out.stdout)
}

/// Maps `land status ID --json` to a probe result. The mark changes on every status change and
/// on every `updated_at` bump the land daemon records.
pub fn parse_land_status_json(raw: &str) -> WatchProbeResult {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return WatchProbeResult::ProbeError("invalid JSON from land status".to_owned());
    };
    let state = val
        .get("state")
        .or_else(|| val.get("status"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let detail_str = format!("state={state}");
    match state.as_str() {
        "landed" | "merged" | "completed" | "succeeded" | "done" => WatchProbeResult::Completed {
            detail: Some(detail_str),
        },
        "failed" | "rejected" | "aborted" | "conflict" | "cancelled" => WatchProbeResult::Failed {
            detail: Some(detail_str),
        },
        _ => {
            let updated = val
                .get("updated_at")
                .map_or_else(String::new, serde_json::Value::to_string);
            WatchProbeResult::Pending {
                mark: format!("{detail_str}@{updated}"),
                detail: Some(detail_str),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchRegisterOutcome {
    pub watch: WatchRecord,
    pub label_applied: bool,
}

/// One settled wake: the watch's state when the wake was owed and how delivery ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchTickEvent {
    pub watch_id: String,
    pub session_id: String,
    pub state: WatchState,
    pub notice: WatchNotice,
    pub label_cleared: bool,
}

/// Deterministic, crash-safe watch registry engine.
///
/// Phase 1 polls open watches on cadence and applies probe results and deadlines. Phase 2
/// delivers every pending notice once: one wake per stall episode and one for the terminal
/// state. A stall wake never ends the watch; polling continues until a terminal state.
#[derive(Debug)]
pub struct WatchEngine<'a> {
    probe: &'a dyn WatchProbe,
    host: &'a dyn SessionHost,
    clock: &'a dyn Clock,
    last_polled_ms: BTreeMap<String, i64>,
}

impl<'a> WatchEngine<'a> {
    pub fn new(probe: &'a dyn WatchProbe, host: &'a dyn SessionHost, clock: &'a dyn Clock) -> Self {
        Self {
            probe,
            host,
            clock,
            last_polled_ms: BTreeMap::new(),
        }
    }

    /// Registers a new active watch in SQLite and best-effort applies `waiting=<kind>:<target>`
    /// to the session via `SessionHost::set_label`.
    pub fn register(
        &self,
        store: &mut FleetStore,
        watch: WatchRecord,
    ) -> Result<WatchRegisterOutcome, WatchEngineError> {
        store.insert_watch(&watch)?;
        let label_value = watch.wait_label_value();
        let label_applied = self
            .host
            .set_label(&watch.session_id, WAIT_LABEL_KEY, Some(&label_value))
            .is_ok();
        Ok(WatchRegisterOutcome {
            watch,
            label_applied,
        })
    }

    /// Cancels an open watch and clears (or updates) the session's `waiting=` label.
    pub fn cancel(
        &mut self,
        store: &mut FleetStore,
        id: &str,
    ) -> Result<WatchRecord, WatchEngineError> {
        let now_ms = self.clock.now_ms();
        let updated = store.transition_watch(
            id,
            WatchState::Cancelled,
            Some("cancelled".to_owned()),
            now_ms,
        )?;
        self.last_polled_ms.remove(id);
        let _ = sync_session_wait_label(store, self.host, &updated.session_id);
        Ok(updated)
    }

    fn apply_probe(
        &self,
        watch: &mut WatchRecord,
        store: &FleetStore,
        now_ms: i64,
    ) -> Result<(), WatchError> {
        match self.probe.probe(watch, store) {
            WatchProbeResult::Completed { detail } => {
                watch.transition(WatchState::Completed, detail, now_ms)
            }
            WatchProbeResult::Failed { detail } => {
                watch.transition(WatchState::Failed, detail, now_ms)
            }
            WatchProbeResult::Pending { mark, detail } => {
                if watch.progress_mark.as_deref() == Some(mark.as_str()) {
                    Ok(())
                } else {
                    watch.observe_progress(mark, detail, now_ms)
                }
            }
            WatchProbeResult::ProbeError(err) => {
                watch.detail = Some(format!("probe error: {err}"));
                Ok(())
            }
            WatchProbeResult::PermanentError(err) => watch.transition(
                WatchState::Failed,
                Some(format!("probe error: {err}")),
                now_ms,
            ),
        }
    }

    /// Executes one daemon polling + notification pass.
    /// Safe to repeat and crash-recoverable: pending notices persist in SQLite and converge on
    /// later ticks; compare-and-set writes stop a wake from settling a newer notice.
    pub fn poll_once(
        &mut self,
        store: &mut FleetStore,
    ) -> Result<Vec<WatchTickEvent>, WatchEngineError> {
        let now_ms = self.clock.now_ms();

        for before in store.list_watches(true)? {
            let mut next = before.clone();
            let last_polled = self.last_polled_ms.get(&next.id).copied();
            if next.is_poll_due(last_polled, now_ms) {
                self.last_polled_ms.insert(next.id.clone(), now_ms);
                self.apply_probe(&mut next, store, now_ms)?;
            }
            if next.state.is_open() {
                next.apply_deadlines(now_ms)?;
            }
            if next != before {
                store.save_watch_if_unchanged(&next, &before)?;
            }
            if next.state.is_terminal() {
                self.last_polled_ms.remove(&next.id);
            }
        }

        let mut events = Vec::new();
        for owed in store.list_pending_notice_watches()? {
            if crate::session_health::is_session_unhealthy(self.host, &owed.session_id) {
                // Defer wake while the waiting session is blocked on a fatal provider/model/auth error.
                // Once the session recovers and `fleet.error` clears, the pending notice delivers automatically.
                continue;
            }
            // `landd` already sends a deduplicated wake via `fleet signal --event-id land:...`.
            // If that wake already succeeded, settle this terminal `land` watch without a duplicate wake.
            let already_notified_by_land = owed.kind == WatchKind::Land
                && owed.state.is_terminal()
                && store
                    .has_delivered_land_signal(&owed.session_id, &owed.target)
                    .unwrap_or(false);
            let outcome = if already_notified_by_land {
                NoticeOutcome::Delivered
            } else {
                match self.host.send_signal(&owed.session_id, &owed.wake_signal()) {
                    Ok(()) => NoticeOutcome::Delivered,
                    Err(SessionHostError::NotFound(_)) => NoticeOutcome::SessionGone,
                    // Host unreachable: the notice stays pending and retries next tick.
                    Err(_) => continue,
                }
            };
            let mut settled = owed.clone();
            settled.settle_notice(outcome, now_ms)?;
            if store.save_watch_if_unchanged(&settled, &owed)? {
                let label_cleared = sync_session_wait_label(store, self.host, &owed.session_id);
                events.push(WatchTickEvent {
                    watch_id: settled.id,
                    session_id: settled.session_id,
                    state: settled.state,
                    notice: settled.notice,
                    label_cleared,
                });
            }
        }
        Ok(events)
    }
}

/// Points `waiting=` at the session's oldest open watch, or clears it when none is open.
/// Returns true only when the label was cleared.
fn sync_session_wait_label(store: &FleetStore, host: &dyn SessionHost, session_id: &str) -> bool {
    let remaining = store
        .list_open_watches_for_session(session_id)
        .unwrap_or_default();
    if let Some(next_open) = remaining.first() {
        let val = next_open.wait_label_value();
        let _ = host.set_label(session_id, WAIT_LABEL_KEY, Some(&val));
        false
    } else {
        host.set_label(session_id, WAIT_LABEL_KEY, None).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use fleet_adapters::clock::SimClock;
    use fleet_adapters::session_host::{CreateSessionRequest, SimSessionHost};
    use fleet_core::signals::FleetSignal;
    use fleet_core::watch::WatchLimits;

    use super::*;

    const REAL_RUN: &str = include_str!("../tests/fixtures/gh-run-long-docker-step.json");

    #[derive(Debug)]
    struct ScriptedProbe {
        calls: Mutex<Vec<String>>,
        next: Mutex<WatchProbeResult>,
    }

    impl ScriptedProbe {
        fn new(initial: WatchProbeResult) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                next: Mutex::new(initial),
            }
        }

        fn set(&self, res: WatchProbeResult) {
            if let Ok(mut guard) = self.next.lock() {
                *guard = res;
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().map_or(0, |g| g.len())
        }
    }

    impl WatchProbe for ScriptedProbe {
        fn probe(&self, watch: &WatchRecord, _store: &FleetStore) -> WatchProbeResult {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push(watch.id.clone());
            }
            self.next
                .lock()
                .map_or(WatchProbeResult::ProbeError("lock".to_owned()), |g| {
                    g.clone()
                })
        }
    }

    fn sim_session(host: &SimSessionHost) -> Result<String, SessionHostError> {
        Ok(host
            .create_session(&CreateSessionRequest {
                label: "worker-1".to_owned(),
                cwd: PathBuf::from("/tmp"),
                workspace_hint: Some("work".to_owned()),
                parent_session: None,
                command: vec!["sh".to_owned()],
                env: BTreeMap::new(),
                metadata: BTreeMap::new(),
            })?
            .id)
    }

    fn wake_summaries(host: &SimSessionHost) -> Result<Vec<String>, SessionHostError> {
        Ok(host
            .delivered_signals()?
            .into_iter()
            .filter_map(|(_, sig)| match sig {
                FleetSignal::EventWake { summary, .. } => Some(summary),
                _ => None,
            })
            .collect())
    }

    fn set_clock(clock: &SimClock, at_ms: i64) {
        clock.advance_ms(at_ms - clock.now_ms());
    }

    fn pending(mark: &str) -> WatchProbeResult {
        WatchProbeResult::Pending {
            mark: mark.to_owned(),
            detail: Some(mark.to_owned()),
        }
    }

    #[test]
    fn watch_engine_enforces_gh_cadence_single_wake_and_label_clear()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let sess = sim_session(&host)?;
        let clock = SimClock::new(10_000);
        let probe = ScriptedProbe::new(pending("status=in_progress"));
        let mut engine = WatchEngine::new(&probe, &host, &clock);

        let watch = WatchRecord::new(
            "w-gh-1",
            WatchKind::GhRun,
            "987654",
            Some("StefMVP/fleet".to_owned()),
            &sess,
            WatchLimits::for_kind(WatchKind::GhRun),
            clock.now_ms(),
        )?;
        let reg = engine.register(&mut store, watch)?;
        assert!(reg.label_applied);
        assert_eq!(
            host.session_label(&sess, WAIT_LABEL_KEY)?.as_deref(),
            Some("gh-run:987654")
        );

        // First poll at t=10s runs immediately.
        assert_eq!(engine.poll_once(&mut store)?, Vec::new());
        assert_eq!(probe.call_count(), 1);

        // Polling again 30s later must NOT hit GitHub (60s cadence).
        clock.advance_ms(30_000);
        assert_eq!(engine.poll_once(&mut store)?, Vec::new());
        assert_eq!(probe.call_count(), 1);

        // At t+60s, completion delivers one EventWake and clears waiting=.
        clock.advance_ms(30_000);
        probe.set(WatchProbeResult::Completed {
            detail: Some("conclusion=success".to_owned()),
        });
        let events = engine.poll_once(&mut store)?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, WatchState::Completed);
        assert!(matches!(events[0].notice, WatchNotice::Delivered { .. }));
        assert!(events[0].label_cleared);
        assert_eq!(host.session_label(&sess, WAIT_LABEL_KEY)?, None);

        let signals = host.delivered_signals()?;
        assert_eq!(signals.len(), 1);
        assert!(matches!(
            signals[0].1,
            FleetSignal::EventWake { ref event_id, .. } if event_id == "watch:w-gh-1:completed"
        ));

        // Subsequent polls (including after a fresh WatchEngine restart) must NEVER double-wake.
        let mut restarted = WatchEngine::new(&probe, &host, &clock);
        clock.advance_ms(60_000);
        assert_eq!(restarted.poll_once(&mut store)?, Vec::new());
        assert_eq!(host.delivered_signals()?.len(), 1);
        let stored = store.get_watch("w-gh-1")?.ok_or("missing watch")?;
        assert!(matches!(stored.notice, WatchNotice::Delivered { .. }));
        Ok(())
    }

    /// Regression: run 48216549977 sat in one `in_progress` step (Docker build, 238s) past the
    /// stall limit. The stall wake fired and the watch stopped polling, so no completion wake came.
    #[test]
    fn stall_wake_keeps_gh_watch_armed_until_completion_wake()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let sess = sim_session(&host)?;
        let clock = SimClock::new(10_000);
        let probe = ScriptedProbe::new(pending("status=in_progress"));
        let mut engine = WatchEngine::new(&probe, &host, &clock);
        let watch = WatchRecord::new(
            "w-gh-stall",
            WatchKind::GhRun,
            "48216549977",
            Some("acme-org/platform".to_owned()),
            &sess,
            WatchLimits {
                stall_after_secs: 180,
                expire_after_secs: 86_400,
            },
            clock.now_ms(),
        )?;
        engine.register(&mut store, watch)?;

        let mut stall_events = Vec::new();
        for _ in 0..4 {
            stall_events.extend(engine.poll_once(&mut store)?);
            clock.advance_ms(60_000);
        }
        assert_eq!(stall_events.len(), 1, "one stall wake after 180s");
        assert_eq!(
            host.session_label(&sess, WAIT_LABEL_KEY)?.as_deref(),
            Some("gh-run:48216549977"),
            "session still waits while the run is stalled",
        );

        probe.set(WatchProbeResult::Completed {
            detail: Some("conclusion=success".to_owned()),
        });
        let done = engine.poll_once(&mut store)?;
        assert_eq!(done.len(), 1, "completion wake after a stall wake");
        assert_eq!(done[0].state, WatchState::Completed);
        assert!(matches!(done[0].notice, WatchNotice::Delivered { .. }));
        assert_eq!(host.session_label(&sess, WAIT_LABEL_KEY)?, None);

        let summaries = wake_summaries(&host)?;
        assert_eq!(summaries.len(), 2);
        assert!(summaries[0].contains("stalled"));
        assert!(summaries[1].contains("completed"));
        Ok(())
    }

    #[test]
    fn progress_rearms_stall_and_expiry_ends_a_silent_watch()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let sess = sim_session(&host)?;
        let clock = SimClock::new(0);
        let probe = ScriptedProbe::new(pending("a"));
        let mut engine = WatchEngine::new(&probe, &host, &clock);
        engine.register(
            &mut store,
            WatchRecord::new(
                "w-land",
                WatchKind::Land,
                "771",
                None,
                &sess,
                WatchLimits {
                    stall_after_secs: 20,
                    expire_after_secs: 60,
                },
                0,
            )?,
        )?;
        let mut states = Vec::new();
        for (t, mark) in [
            (0, "a"),
            (20_000, "a"),
            (25_000, "b"),
            (45_000, "b"),
            (60_000, "b"),
        ] {
            set_clock(&clock, t);
            probe.set(pending(mark));
            for ev in engine.poll_once(&mut store)? {
                states.push(ev.state);
            }
        }
        assert_eq!(
            states,
            vec![
                WatchState::Stalled,
                WatchState::Stalled,
                WatchState::Expired
            ],
            "stall, re-arm on new mark, second stall episode, then expiry",
        );
        let summaries = wake_summaries(&host)?;
        assert!(summaries[2].contains("expired"));
        assert_eq!(host.session_label(&sess, WAIT_LABEL_KEY)?, None);
        Ok(())
    }

    /// Seconds since the Unix epoch for GitHub's `YYYY-MM-DDTHH:MM:SSZ` timestamps.
    fn gh_epoch_secs(raw: &str) -> Option<i64> {
        let b = raw.as_bytes();
        if b.len() != 20 || b[19] != b'Z' {
            return None;
        }
        let num = |r: std::ops::Range<usize>| raw.get(r)?.parse::<i64>().ok();
        let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
        let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
        // Days from civil date (proleptic Gregorian), Howard Hinnant's algorithm.
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
    }

    #[test]
    fn gh_epoch_secs_matches_known_instants() {
        assert_eq!(gh_epoch_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(gh_epoch_secs("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(gh_epoch_secs("2026-12-09T02:52:45Z"), Some(1_796_784_765));
        assert_eq!(gh_epoch_secs("2026-12-09T02:52:45"), None);
    }

    fn as_of(run: &serde_json::Value, t: i64, end: i64) -> serde_json::Value {
        let ts = |v: &serde_json::Value, k: &str| {
            v.get(k)
                .and_then(serde_json::Value::as_str)
                .and_then(gh_epoch_secs)
        };
        let mut out = run.clone();
        let mark = |v: &mut serde_json::Value, done: bool| {
            v["status"] = serde_json::json!(if done { "completed" } else { "in_progress" });
        };
        if let Some(jobs) = out["jobs"].as_array_mut() {
            for job in jobs {
                let done = ts(job, "completedAt").is_some_and(|c| c <= t);
                mark(job, done);
                if let Some(steps) = job["steps"].as_array_mut() {
                    for step in steps {
                        let done = ts(step, "completedAt").is_some_and(|c| c <= t);
                        mark(step, done);
                    }
                }
            }
        }
        mark(&mut out, t >= end);
        out
    }

    /// Replays the real step timeline of run 48216549977 through the real parser at the 60s
    /// gh cadence: with step-level progress and the 420s default, no stall wake fires and the
    /// single wake is the completion.
    #[test]
    fn real_run_timeline_completes_without_stall_wake() -> Result<(), Box<dyn std::error::Error>> {
        let run: serde_json::Value = serde_json::from_str(REAL_RUN)?;
        let start = run["createdAt"]
            .as_str()
            .and_then(gh_epoch_secs)
            .ok_or("createdAt")?;
        let end = run["updatedAt"]
            .as_str()
            .and_then(gh_epoch_secs)
            .ok_or("updatedAt")?;
        assert!(end - start > 420, "real run outlasts the stall limit");

        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let sess = sim_session(&host)?;
        let clock = SimClock::new(start * 1000);
        let probe = ScriptedProbe::new(pending("-"));
        let mut engine = WatchEngine::new(&probe, &host, &clock);
        engine.register(
            &mut store,
            WatchRecord::new(
                "w-real",
                WatchKind::GhRun,
                "acme-org/platform:48216549977",
                None,
                &sess,
                WatchLimits::for_kind(WatchKind::GhRun),
                clock.now_ms(),
            )?,
        )?;
        let mut events = Vec::new();
        let mut t = start;
        while t <= end + 60 {
            set_clock(&clock, t * 1000);
            probe.set(parse_gh_run_json(&as_of(&run, t, end).to_string()));
            events.extend(engine.poll_once(&mut store)?);
            t += 60;
        }
        let states: Vec<WatchState> = events.iter().map(|e| e.state).collect();
        assert_eq!(states, vec![WatchState::Completed]);
        Ok(())
    }

    #[test]
    fn gh_parser_counts_real_jobs_and_steps() -> Result<(), serde_json::Error> {
        let mut open: serde_json::Value = serde_json::from_str(REAL_RUN)?;
        assert_eq!(
            parse_gh_run_json(REAL_RUN),
            WatchProbeResult::Completed {
                detail: Some("conclusion=success".to_owned())
            }
        );
        open["status"] = serde_json::json!("in_progress");
        let detail = "status=in_progress jobs=10/10 steps=53/53".to_owned();
        assert_eq!(
            parse_gh_run_json(&open.to_string()),
            WatchProbeResult::Pending {
                mark: detail.clone(),
                detail: Some(detail),
            }
        );
        Ok(())
    }

    #[test]
    fn permanent_probe_error_fails_watch_immediately_without_stalling()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let sess = sim_session(&host)?;
        let clock = SimClock::new(1_000);
        let probe = ScriptedProbe::new(WatchProbeResult::PermanentError(
            "land watch missing valid absolute repo path".to_owned(),
        ));
        let mut engine = WatchEngine::new(&probe, &host, &clock);
        engine.register(
            &mut store,
            WatchRecord::new(
                "w-perm",
                WatchKind::Land,
                "42",
                Some(".".to_owned()),
                &sess,
                WatchLimits::for_kind(WatchKind::Land),
                clock.now_ms(),
            )?,
        )?;

        clock.advance_ms(6_000);
        let events = engine.poll_once(&mut store)?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, WatchState::Failed);
        assert!(matches!(events[0].notice, WatchNotice::Delivered { .. }));
        assert!(events[0].label_cleared);
        let stored = store.get_watch("w-perm")?.ok_or("missing w-perm")?;
        assert_eq!(stored.state, WatchState::Failed);
        assert_eq!(host.delivered_signals()?.len(), 1);
        Ok(())
    }

    #[test]
    fn land_watch_skips_duplicate_wake_when_land_signal_already_delivered()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let sess = sim_session(&host)?;
        let clock = SimClock::new(1_000);
        let probe = ScriptedProbe::new(WatchProbeResult::Completed {
            detail: Some("landed".to_owned()),
        });
        let mut engine = WatchEngine::new(&probe, &host, &clock);
        engine.register(
            &mut store,
            WatchRecord::new(
                "w-land-dedup",
                WatchKind::Land,
                "77",
                Some("/repo".to_owned()),
                &sess,
                WatchLimits::for_kind(WatchKind::Land),
                clock.now_ms(),
            )?,
        )?;

        // Simulate land notifier already delivering `land:demo:77:merged`.
        let claim = store.claim_signal_delivery(&sess, "land:demo:77:merged", 2_000)?;
        assert_eq!(claim, fleet_store::SignalClaimOutcome::Claimed);
        store.mark_signal_delivered(&sess, "land:demo:77:merged", 2_100)?;

        clock.advance_ms(6_000);
        let events = engine.poll_once(&mut store)?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, WatchState::Completed);
        assert!(matches!(events[0].notice, WatchNotice::Delivered { .. }));
        assert!(events[0].label_cleared);
        // Zero duplicate wake signals sent by WatchEngine.
        assert_eq!(host.delivered_signals()?.len(), 0);
        assert_eq!(host.session_label(&sess, WAIT_LABEL_KEY)?, None);
        Ok(())
    }
}
