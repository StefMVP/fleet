use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use fleet_adapters::clock::Clock;
use fleet_adapters::session_host::{SessionHost, SessionHostError};
use fleet_adapters::transport::Transport;
use fleet_core::state::JobState;
use fleet_core::watch::{WatchError, WatchKind, WatchRecord, WatchState};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchProbeResult {
    Pending {
        detail: Option<String>,
        progress_changed: bool,
    },
    Completed {
        detail: Option<String>,
    },
    Failed {
        detail: Option<String>,
    },
    ProbeError(String),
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
                detail: Some(format!(
                    "{:?}@{}",
                    task.state,
                    task.backend.as_deref().unwrap_or("-")
                )),
                progress_changed: task.updated_at_ms > watch.updated_at_ms,
            },
        };
    }

    if let Ok(Some(job)) = store.get_job(&watch.target) {
        return match job.state {
            JobState::Finished | JobState::Delivered => WatchProbeResult::Completed {
                detail: job.proof.or(job.note),
            },
            JobState::Dropped => WatchProbeResult::Failed { detail: job.note },
            JobState::Running | JobState::Blocked => WatchProbeResult::Pending {
                detail: job.note,
                progress_changed: job.updated_at_ms > watch.updated_at_ms,
            },
        };
    }

    WatchProbeResult::Pending {
        detail: Some("target not found yet".to_owned()),
        progress_changed: false,
    }
}

fn probe_gh_run(watch: &WatchRecord) -> WatchProbeResult {
    let mut args = vec![
        "gh",
        "run",
        "view",
        watch.target.as_str(),
        "--json",
        "status,conclusion,displayTitle",
    ];
    if let Some(ref repo) = watch.repo {
        args.push("--repo");
        args.push(repo.as_str());
    }
    let out = match Transport::Local.run(&args, None, None, Duration::from_secs(10)) {
        Ok(out) => out,
        Err(err) => return WatchProbeResult::ProbeError(err.to_string()),
    };
    if out.code != 0 {
        return WatchProbeResult::ProbeError(out.stderr.trim().to_owned());
    }
    parse_gh_run_json(&out.stdout, watch.detail.as_deref())
}

pub fn parse_gh_run_json(raw: &str, prev_detail: Option<&str>) -> WatchProbeResult {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return WatchProbeResult::ProbeError("invalid JSON from gh run view".to_owned());
    };
    let status = val
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let conclusion = val
        .get("conclusion")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if status == "completed" {
        let detail = Some(format!(
            "conclusion={}",
            if conclusion.is_empty() {
                "unknown"
            } else {
                conclusion.as_str()
            }
        ));
        if matches!(conclusion.as_str(), "success" | "neutral" | "skipped") {
            WatchProbeResult::Completed { detail }
        } else {
            WatchProbeResult::Failed { detail }
        }
    } else {
        let detail_str = format!("status={status}");
        let progress_changed = prev_detail != Some(detail_str.as_str());
        WatchProbeResult::Pending {
            detail: Some(detail_str),
            progress_changed,
        }
    }
}

fn probe_land(watch: &WatchRecord) -> WatchProbeResult {
    let cwd = watch.repo.as_deref().map(Path::new).filter(|p| p.is_dir());
    let args = ["land", "status", watch.target.as_str(), "--json"];
    let out = match Transport::Local.run(&args, cwd, None, Duration::from_secs(10)) {
        Ok(out) => out,
        Err(err) => return WatchProbeResult::ProbeError(err.to_string()),
    };
    if out.code != 0 {
        return WatchProbeResult::ProbeError(out.stderr.trim().to_owned());
    }
    parse_land_status_json(&out.stdout, watch.detail.as_deref())
}

pub fn parse_land_status_json(raw: &str, prev_detail: Option<&str>) -> WatchProbeResult {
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
        _ => WatchProbeResult::Pending {
            progress_changed: prev_detail != Some(detail_str.as_str()),
            detail: Some(detail_str),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchRegisterOutcome {
    pub watch: WatchRecord,
    pub label_applied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchTickEvent {
    pub watch_id: String,
    pub session_id: String,
    pub state: WatchState,
    pub woke: bool,
    pub label_cleared: bool,
}

/// Deterministic, crash-safe watch registry engine.
/// Polls active external waits on cadence, transitions to terminal states, sends idempotent
/// single `EventWake` signals, clears session `waiting=` labels, and stamps `notified_at_ms`.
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

    /// Cancels an active watch and clears (or updates) the session's `waiting=` label.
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

    /// Executes one daemon polling + notification pass.
    /// Safe to repeat arbitrarily and crash-recoverable: pending terminal notifications with
    /// `notified_at_ms IS NULL` are always converged on subsequent ticks without duplicate wakes.
    pub fn poll_once(
        &mut self,
        store: &mut FleetStore,
    ) -> Result<Vec<WatchTickEvent>, WatchEngineError> {
        let now_ms = self.clock.now_ms();
        let active = store.list_watches(true)?;

        for mut watch in active {
            let last_polled = self.last_polled_ms.get(&watch.id).copied();
            if watch.is_poll_due(last_polled, now_ms) {
                self.last_polled_ms.insert(watch.id.clone(), now_ms);
                match self.probe.probe(&watch, store) {
                    WatchProbeResult::Completed { detail } => {
                        let _ = store.transition_watch(
                            &watch.id,
                            WatchState::Completed,
                            detail,
                            now_ms,
                        )?;
                    }
                    WatchProbeResult::Failed { detail } => {
                        let _ = store.transition_watch(
                            &watch.id,
                            WatchState::Failed,
                            detail,
                            now_ms,
                        )?;
                    }
                    WatchProbeResult::Pending {
                        detail,
                        progress_changed,
                    } => {
                        if progress_changed {
                            watch.touch_progress(detail, now_ms)?;
                            store.update_watch(&watch)?;
                        } else if watch.is_stalled(now_ms) {
                            let _ = store.transition_watch(
                                &watch.id,
                                WatchState::Stalled,
                                Some(format!("no progress for {}s", watch.stall_after_secs)),
                                now_ms,
                            )?;
                        }
                    }
                    WatchProbeResult::ProbeError(err) => {
                        if watch.is_stalled(now_ms) {
                            let _ = store.transition_watch(
                                &watch.id,
                                WatchState::Stalled,
                                Some(format!("stalled (probe error: {err})")),
                                now_ms,
                            )?;
                        }
                    }
                }
            } else if watch.is_stalled(now_ms) {
                let _ = store.transition_watch(
                    &watch.id,
                    WatchState::Stalled,
                    Some(format!("no progress for {}s", watch.stall_after_secs)),
                    now_ms,
                )?;
            }
        }

        // Phase 2: Deliver idempotent EventWake and clear waiting= label for every terminal
        // unnotified watch (also recovers watches that transitioned just before a daemon crash).
        let pending = store.list_pending_notification_watches()?;
        let mut events = Vec::new();
        for watch in pending {
            if !watch.should_notify() {
                continue;
            }
            let wake_res = self
                .host
                .send_signal(&watch.session_id, &watch.wake_signal());
            let (woke, should_stamp) = match wake_res {
                Ok(()) => (true, true),
                Err(SessionHostError::NotFound(_)) => (false, true),
                Err(_) => (false, false),
            };
            if should_stamp {
                let stamped = store.stamp_watch_notified(&watch.id, now_ms)?;
                let label_cleared = sync_session_wait_label(store, self.host, &watch.session_id);
                self.last_polled_ms.remove(&watch.id);
                if stamped {
                    events.push(WatchTickEvent {
                        watch_id: watch.id,
                        session_id: watch.session_id,
                        state: watch.state,
                        woke,
                        label_cleared,
                    });
                }
            }
        }
        Ok(events)
    }
}

fn sync_session_wait_label(store: &FleetStore, host: &dyn SessionHost, session_id: &str) -> bool {
    let remaining = store
        .list_active_watches_for_session(session_id)
        .unwrap_or_default();
    if let Some(next_active) = remaining.first() {
        let val = next_active.wait_label_value();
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

    use super::*;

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

    #[test]
    fn watch_engine_enforces_gh_cadence_single_wake_and_label_clear()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let host = SimSessionHost::new();
        let sess = host.create_session(&CreateSessionRequest {
            label: "worker-1".to_owned(),
            cwd: PathBuf::from("/tmp"),
            workspace_hint: Some("work".to_owned()),
            parent_session: None,
            command: vec!["sh".to_owned()],
            metadata: BTreeMap::new(),
        })?;
        let clock = SimClock::new(10_000);
        let probe = ScriptedProbe::new(WatchProbeResult::Pending {
            detail: Some("status=in_progress".to_owned()),
            progress_changed: false,
        });
        let mut engine = WatchEngine::new(&probe, &host, &clock);

        let watch = WatchRecord::new(
            "w-gh-1",
            WatchKind::GhRun,
            "987654",
            Some("StefMVP/fleet".to_owned()),
            &sess.id,
            180,
            clock.now_ms(),
        )?;
        let reg = engine.register(&mut store, watch)?;
        assert!(reg.label_applied);
        assert_eq!(
            host.session_label(&sess.id, WAIT_LABEL_KEY)?.as_deref(),
            Some("gh-run:987654")
        );

        // First poll at t=10s runs immediately.
        assert_eq!(engine.poll_once(&mut store)?, Vec::new());
        assert_eq!(probe.call_count(), 1);

        // Polling again 30s later must NOT hit GitHub (60s cadence).
        clock.advance_ms(30_000);
        assert_eq!(engine.poll_once(&mut store)?, Vec::new());
        assert_eq!(probe.call_count(), 1);

        // At t+60s, completion triggers EventWake, stamps notified_at_ms, and clears waiting=.
        clock.advance_ms(30_000);
        probe.set(WatchProbeResult::Completed {
            detail: Some("conclusion=success".to_owned()),
        });
        let events = engine.poll_once(&mut store)?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, WatchState::Completed);
        assert!(events[0].woke);
        assert!(events[0].label_cleared);
        assert_eq!(host.session_label(&sess.id, WAIT_LABEL_KEY)?, None);

        let signals = host.delivered_signals()?;
        assert_eq!(signals.len(), 1);
        assert!(matches!(
            signals[0].1,
            FleetSignal::EventWake { ref event_id, .. } if event_id == "watch:w-gh-1"
        ));

        // Subsequent polls (including after a fresh WatchEngine restart) must NEVER double-wake.
        let mut restarted = WatchEngine::new(&probe, &host, &clock);
        clock.advance_ms(60_000);
        assert_eq!(restarted.poll_once(&mut store)?, Vec::new());
        assert_eq!(host.delivered_signals()?.len(), 1);
        let stored = store.get_watch("w-gh-1")?.ok_or("missing watch")?;
        assert!(stored.notified_at_ms.is_some());
        Ok(())
    }
}
