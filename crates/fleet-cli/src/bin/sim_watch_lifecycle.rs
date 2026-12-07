#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;

use fleet_adapters::clock::{Clock, SimClock};
use fleet_adapters::session_host::{CreateSessionRequest, SessionHost, SimSessionHost};
use fleet_core::signals::FleetSignal;
use fleet_core::watch::{WatchKind, WatchRecord, WatchState};
use fleet_dispatch::watch::{WAIT_LABEL_KEY, WatchEngine, WatchProbe, WatchProbeResult};
use fleet_store::FleetStore;

struct Lcg(u64);

impl Lcg {
    const fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn next_u32(&mut self, bound: u32) -> u32 {
        u32::try_from((self.next_u64() >> 32) % u64::from(bound.max(1))).unwrap_or(0)
    }
}

fn emit(event: &serde_json::Value) {
    if let Ok(line) = serde_json::to_string(event) {
        println!("{line}");
    }
}

#[derive(Debug)]
struct SimProbeState {
    outcomes: BTreeMap<String, WatchProbeResult>,
    probe_times_by_epoch: BTreeMap<(u32, String), Vec<i64>>,
    daemon_epoch: u32,
}

#[derive(Debug)]
struct SimWatchProbe<'a> {
    clock: &'a SimClock,
    state: Mutex<SimProbeState>,
}

impl<'a> SimWatchProbe<'a> {
    fn new(clock: &'a SimClock) -> Self {
        Self {
            clock,
            state: Mutex::new(SimProbeState {
                outcomes: BTreeMap::new(),
                probe_times_by_epoch: BTreeMap::new(),
                daemon_epoch: 0,
            }),
        }
    }

    fn set_outcome(&self, id: &str, outcome: WatchProbeResult) {
        if let Ok(mut guard) = self.state.lock() {
            guard.outcomes.insert(id.to_owned(), outcome);
        }
    }

    fn bump_epoch(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.daemon_epoch = guard.daemon_epoch.saturating_add(1);
        }
    }

    fn gh_cadence_violation(&self, store: &FleetStore) -> Option<(String, i64)> {
        let guard = self.state.lock().ok()?;
        for ((_, watch_id), times) in &guard.probe_times_by_epoch {
            if let Ok(Some(w)) = store.get_watch(watch_id)
                && w.kind == WatchKind::GhRun
            {
                for pair in times.windows(2) {
                    let delta = pair[1].saturating_sub(pair[0]);
                    if delta < WatchKind::GhRun.poll_interval_ms() {
                        return Some((watch_id.clone(), delta));
                    }
                }
            }
        }
        None
    }
}

impl WatchProbe for SimWatchProbe<'_> {
    fn probe(&self, watch: &WatchRecord, _store: &FleetStore) -> WatchProbeResult {
        let now = self.clock.now_ms();
        let Ok(mut guard) = self.state.lock() else {
            return WatchProbeResult::ProbeError("lock".to_owned());
        };
        let epoch = guard.daemon_epoch;
        guard
            .probe_times_by_epoch
            .entry((epoch, watch.id.clone()))
            .or_default()
            .push(now);
        guard
            .outcomes
            .get(&watch.id)
            .cloned()
            .unwrap_or(WatchProbeResult::Pending {
                detail: Some("in-progress".to_owned()),
                progress_changed: false,
            })
    }
}

fn check_invariants(
    store: &FleetStore,
    host: &SimSessionHost,
    probe: &SimWatchProbe<'_>,
    sessions: &[String],
    tick: u32,
) -> Result<(), serde_json::Value> {
    if let Some((wid, delta)) = probe.gh_cadence_violation(store) {
        return Err(serde_json::json!({
            "event": "invariant",
            "name": "gh_run_poll_cadence_violated",
            "tick": tick,
            "watch_id": wid,
            "delta_ms": delta,
        }));
    }

    let Ok(signals) = host.delivered_signals() else {
        return Err(serde_json::json!({"event": "invariant", "name": "host_signals_unavailable"}));
    };
    let mut wake_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (_, sig) in &signals {
        if let FleetSignal::EventWake { event_id, .. } = sig
            && let Some(wid) = event_id.strip_prefix("watch:")
        {
            *wake_counts.entry(wid.to_owned()).or_insert(0) += 1;
        }
    }

    let Ok(all_watches) = store.list_watches(false) else {
        return Err(serde_json::json!({"event": "invariant", "name": "store_list_failed"}));
    };
    for w in &all_watches {
        let wakes = wake_counts.get(&w.id).copied().unwrap_or(0);
        if wakes > 1 {
            return Err(serde_json::json!({
                "event": "invariant",
                "name": "duplicate_wake_sent",
                "tick": tick,
                "watch_id": w.id,
                "wakes": wakes,
            }));
        }
        if w.state.requires_wake() && (w.notified_at_ms.is_none() || wakes != 1) {
            return Err(serde_json::json!({
                "event": "invariant",
                "name": "missing_wake_on_terminal",
                "tick": tick,
                "watch_id": w.id,
                "state": w.state,
                "wakes": wakes,
                "notified": w.notified_at_ms.is_some(),
            }));
        }
        if w.state == WatchState::Cancelled && wakes != 0 {
            return Err(serde_json::json!({
                "event": "invariant",
                "name": "cancelled_watch_sent_wake",
                "tick": tick,
                "watch_id": w.id,
            }));
        }
    }

    for sid in sessions {
        let active_count = all_watches
            .iter()
            .filter(|w| &w.session_id == sid && w.state.is_active())
            .count();
        let label = host.session_label(sid, WAIT_LABEL_KEY).unwrap_or(None);
        if active_count == 0 && label.is_some() {
            return Err(serde_json::json!({
                "event": "invariant",
                "name": "stale_wait_label_after_terminal",
                "tick": tick,
                "session_id": sid,
                "label": label,
            }));
        }
    }
    Ok(())
}

fn create_sim_sessions(host: &SimSessionHost) -> Result<Vec<String>, ExitCode> {
    let mut sessions = Vec::new();
    for idx in 1..=2 {
        let Ok(info) = host.create_session(&CreateSessionRequest {
            label: format!("worker-{idx}"),
            cwd: PathBuf::from("/tmp"),
            workspace_hint: Some("work".to_owned()),
            parent_session: None,
            command: vec!["sh".to_owned()],
            metadata: BTreeMap::new(),
        }) else {
            emit(&serde_json::json!({"event": "invariant", "name": "session_create_failed"}));
            return Err(ExitCode::from(1));
        };
        sessions.push(info.id);
    }
    Ok(sessions)
}

struct SimWorld<'a> {
    rng: Lcg,
    store: FleetStore,
    host: &'a SimSessionHost,
    clock: &'a SimClock,
    probe: &'a SimWatchProbe<'a>,
    engine: WatchEngine<'a>,
    sessions: Vec<String>,
    next_watch_seq: u32,
}

fn step_sim_tick(world: &mut SimWorld<'_>, tick: u32) -> Result<(), serde_json::Value> {
    world
        .clock
        .advance_ms(i64::from(10_000 + world.rng.next_u32(25_000)));

    if tick < 28 && world.rng.next_u32(3) == 0 {
        world.next_watch_seq += 1;
        let kind = match world.rng.next_u32(3) {
            0 => WatchKind::GhRun,
            1 => WatchKind::Land,
            _ => WatchKind::Job,
        };
        let sid = &world.sessions[usize::try_from(world.rng.next_u32(2)).unwrap_or(0)];
        let wid = format!("w-{}", world.next_watch_seq);
        let target = format!("t-{}", 1000 + world.next_watch_seq);
        let stall_secs = if kind == WatchKind::GhRun { 180 } else { 45 };
        let Ok(rec) = WatchRecord::new(
            &wid,
            kind,
            &target,
            Some("StefMVP/fleet".to_owned()),
            sid,
            stall_secs,
            world.clock.now_ms(),
        ) else {
            return Err(serde_json::json!({"event": "invariant", "name": "watch_new_failed"}));
        };
        let expected_label = rec.wait_label_value();
        let Ok(reg) = world.engine.register(&mut world.store, rec) else {
            return Err(serde_json::json!({"event": "invariant", "name": "watch_register_failed"}));
        };
        if !reg.label_applied
            || world
                .host
                .session_label(sid, WAIT_LABEL_KEY)
                .unwrap_or(None)
                != Some(expected_label)
        {
            return Err(serde_json::json!({
                "event": "invariant",
                "name": "missing_wait_label_on_active",
                "tick": tick,
                "watch_id": wid,
            }));
        }
    }

    let active = world.store.list_watches(true).unwrap_or_default();
    for w in &active {
        match world.rng.next_u32(6) {
            0 => world.probe.set_outcome(
                &w.id,
                WatchProbeResult::Completed {
                    detail: Some("ok".to_owned()),
                },
            ),
            1 => world.probe.set_outcome(
                &w.id,
                WatchProbeResult::Failed {
                    detail: Some("exit=1".to_owned()),
                },
            ),
            2 => world
                .probe
                .set_outcome(&w.id, WatchProbeResult::ProbeError("transient".to_owned())),
            3 => {
                let _ = world.engine.cancel(&mut world.store, &w.id);
            }
            _ => world.probe.set_outcome(
                &w.id,
                WatchProbeResult::Pending {
                    detail: Some("running".to_owned()),
                    progress_changed: false,
                },
            ),
        }
    }

    if world.engine.poll_once(&mut world.store).is_err() {
        return Err(serde_json::json!({"event": "invariant", "name": "poll_once_failed"}));
    }
    check_invariants(&world.store, world.host, world.probe, &world.sessions, tick)?;
    emit(&serde_json::json!({
        "event": "tick",
        "tick": tick,
        "now_ms": world.clock.now_ms(),
    }));
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let seed = args
        .windows(2)
        .find(|w| w[0] == "--seed")
        .and_then(|w| w[1].parse::<u64>().ok())
        .unwrap_or(1);

    let clock = SimClock::new(10_000);
    let host = SimSessionHost::new();
    let Ok(store) = FleetStore::open_in_memory() else {
        emit(&serde_json::json!({"event": "invariant", "name": "store_open_failed"}));
        return ExitCode::from(1);
    };
    let sessions = match create_sim_sessions(&host) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let probe = SimWatchProbe::new(&clock);
    let mut world = SimWorld {
        rng: Lcg::new(seed),
        store,
        host: &host,
        clock: &clock,
        probe: &probe,
        engine: WatchEngine::new(&probe, &host, &clock),
        sessions,
        next_watch_seq: 0,
    };

    for tick in 0..45_u32 {
        if tick == 20 || tick == 35 {
            world.probe.bump_epoch();
            world.engine = WatchEngine::new(&probe, &host, &clock);
        }
        if let Err(inv) = step_sim_tick(&mut world, tick) {
            emit(&inv);
            return ExitCode::from(1);
        }
    }

    // Drain any remaining active watches to completion and verify full final convergence.
    for w in world.store.list_watches(true).unwrap_or_default() {
        world.probe.set_outcome(
            &w.id,
            WatchProbeResult::Completed {
                detail: Some("final-drain".to_owned()),
            },
        );
    }
    world.clock.advance_ms(65_000);
    if world.engine.poll_once(&mut world.store).is_err() {
        emit(&serde_json::json!({"event": "invariant", "name": "final_poll_failed"}));
        return ExitCode::from(1);
    }
    if let Err(inv) = check_invariants(&world.store, world.host, world.probe, &world.sessions, 999)
    {
        emit(&inv);
        return ExitCode::from(1);
    }

    emit(&serde_json::json!({
        "event": "complete",
        "seed": seed,
        "watches_created": world.next_watch_seq,
        "ok": true
    }));
    ExitCode::SUCCESS
}
