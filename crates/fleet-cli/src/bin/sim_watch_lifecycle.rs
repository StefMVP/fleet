#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;

use fleet_adapters::clock::{Clock, SimClock};
use fleet_adapters::session_host::{CreateSessionRequest, SessionHost, SimSessionHost};
use fleet_core::signals::FleetSignal;
use fleet_core::watch::{WatchKind, WatchLimits, WatchNotice, WatchRecord, WatchState};
use fleet_dispatch::watch::{WAIT_LABEL_KEY, WatchEngine, WatchProbe, WatchProbeResult};
use fleet_store::FleetStore;

/// Largest clock step between two sim ticks.
const MAX_TICK_MS: i64 = 35_000;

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

/// Ground truth of one external target. `Succeeded` and `Failed` are sticky, like real runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetTruth {
    Running { progress: u32 },
    Unreachable { progress: u32 },
    Succeeded { at_ms: i64 },
    Failed { at_ms: i64 },
    PermanentFailure { at_ms: i64 },
}

impl TargetTruth {
    const fn finished_at(self) -> Option<i64> {
        match self {
            Self::Succeeded { at_ms }
            | Self::Failed { at_ms }
            | Self::PermanentFailure { at_ms } => Some(at_ms),
            Self::Running { .. } | Self::Unreachable { .. } => None,
        }
    }

    const fn progress(self) -> u32 {
        match self {
            Self::Running { progress } | Self::Unreachable { progress } => progress,
            Self::Succeeded { .. } | Self::Failed { .. } | Self::PermanentFailure { .. } => 0,
        }
    }
}

#[derive(Debug)]
struct SimProbeState {
    truth: BTreeMap<String, TargetTruth>,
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
                truth: BTreeMap::new(),
                probe_times_by_epoch: BTreeMap::new(),
                daemon_epoch: 0,
            }),
        }
    }

    fn truth(&self, id: &str) -> TargetTruth {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.truth.get(id).copied())
            .unwrap_or(TargetTruth::Running { progress: 0 })
    }

    /// Applies a target change; finished targets never change again.
    fn set_truth(&self, id: &str, next: TargetTruth) {
        if let Ok(mut guard) = self.state.lock() {
            let cur = guard
                .truth
                .get(id)
                .copied()
                .unwrap_or(TargetTruth::Running { progress: 0 });
            if cur.finished_at().is_none() {
                guard.truth.insert(id.to_owned(), next);
            }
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
        match guard
            .truth
            .get(&watch.id)
            .copied()
            .unwrap_or(TargetTruth::Running { progress: 0 })
        {
            TargetTruth::Running { progress } => WatchProbeResult::Pending {
                mark: format!("p{progress}"),
                detail: Some(format!("running p{progress}")),
            },
            TargetTruth::Unreachable { .. } => WatchProbeResult::ProbeError("transient".to_owned()),
            TargetTruth::Succeeded { .. } => WatchProbeResult::Completed {
                detail: Some("ok".to_owned()),
            },
            TargetTruth::Failed { .. } => WatchProbeResult::Failed {
                detail: Some("exit=1".to_owned()),
            },
            TargetTruth::PermanentFailure { .. } => {
                WatchProbeResult::PermanentError("invalid watch repo config".to_owned())
            }
        }
    }
}

/// Counts wakes per watch: (terminal wakes, stall wakes, duplicate event ids).
fn count_wakes(
    signals: &[(String, FleetSignal)],
) -> (
    BTreeMap<String, usize>,
    BTreeMap<String, usize>,
    Vec<String>,
) {
    let mut terminal: BTreeMap<String, usize> = BTreeMap::new();
    let mut stalls: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (_, sig) in signals {
        if let FleetSignal::EventWake { event_id, .. } = sig
            && let Some(rest) = event_id.strip_prefix("watch:")
        {
            *seen.entry(event_id.clone()).or_insert(0) += 1;
            if let Some((wid, _)) = rest.split_once(":stalled:") {
                *stalls.entry(wid.to_owned()).or_insert(0) += 1;
            } else if let Some((wid, _)) = rest.rsplit_once(':') {
                *terminal.entry(wid.to_owned()).or_insert(0) += 1;
            }
        }
    }
    let dups = seen
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(id, _)| id)
        .collect();
    (terminal, stalls, dups)
}

fn violation(name: &str, tick: u32, extra: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({"event": "invariant", "name": name, "tick": tick, "detail": extra})
}

fn check_watch(
    w: &WatchRecord,
    truth: TargetTruth,
    terminal_wakes: usize,
    now: i64,
    tick: u32,
) -> Result<(), serde_json::Value> {
    let ctx = serde_json::json!({"watch_id": w.id, "state": w.state, "notice": w.notice});
    if terminal_wakes > 1 {
        return Err(violation("duplicate_terminal_wake", tick, &ctx));
    }
    if w.state.is_terminal() && w.state.owes_wake() {
        let delivered = matches!(w.notice, WatchNotice::Delivered { .. });
        if !delivered || terminal_wakes != 1 {
            return Err(violation("missing_wake_on_terminal", tick, &ctx));
        }
    }
    if w.state == WatchState::Cancelled && terminal_wakes != 0 {
        return Err(violation("cancelled_watch_sent_wake", tick, &ctx));
    }
    if w.state == WatchState::Expired {
        let limit_ms = i64::try_from(w.expire_after_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        if w.updated_at_ms.saturating_sub(w.created_at_ms) < limit_ms {
            return Err(violation("expired_before_deadline", tick, &ctx));
        }
    }
    // A finished target must reach a terminal state within one poll interval plus one tick,
    // whatever stall wakes came before.
    if let Some(finished) = truth.finished_at()
        && !matches!(
            w.state,
            WatchState::Completed
                | WatchState::Failed
                | WatchState::Expired
                | WatchState::Cancelled
        )
        && now.saturating_sub(finished) > w.kind.poll_interval_ms() + MAX_TICK_MS
    {
        return Err(violation("outcome_lost_after_stall", tick, &ctx));
    }
    Ok(())
}

fn check_invariants(
    store: &FleetStore,
    host: &SimSessionHost,
    probe: &SimWatchProbe<'_>,
    sessions: &[String],
    now: i64,
    tick: u32,
) -> Result<(), serde_json::Value> {
    if let Some((wid, delta)) = probe.gh_cadence_violation(store) {
        return Err(violation(
            "gh_run_poll_cadence_violated",
            tick,
            &serde_json::json!({"watch_id": wid, "delta_ms": delta}),
        ));
    }
    let Ok(signals) = host.delivered_signals() else {
        return Err(violation(
            "host_signals_unavailable",
            tick,
            &serde_json::Value::Null,
        ));
    };
    let (terminal, _stalls, dups) = count_wakes(&signals);
    if !dups.is_empty() {
        return Err(violation(
            "duplicate_wake_event",
            tick,
            &serde_json::json!(dups),
        ));
    }
    let Ok(all_watches) = store.list_watches(false) else {
        return Err(violation(
            "store_list_failed",
            tick,
            &serde_json::Value::Null,
        ));
    };
    for w in &all_watches {
        let wakes = terminal.get(&w.id).copied().unwrap_or(0);
        check_watch(w, probe.truth(&w.id), wakes, now, tick)?;
    }
    for sid in sessions {
        let open: Vec<String> = all_watches
            .iter()
            .filter(|w| &w.session_id == sid && w.state.is_open())
            .map(WatchRecord::wait_label_value)
            .collect();
        let label = host.session_label(sid, WAIT_LABEL_KEY).unwrap_or(None);
        let pending_terminal = all_watches.iter().any(|w| {
            &w.session_id == sid && w.state.is_terminal() && w.notice == WatchNotice::Pending
        });
        match (&label, open.is_empty()) {
            (Some(_), true) if !pending_terminal => {
                return Err(violation(
                    "stale_wait_label_after_terminal",
                    tick,
                    &serde_json::json!({"session_id": sid, "label": label}),
                ));
            }
            (None, false) => {
                return Err(violation(
                    "missing_wait_label_while_open",
                    tick,
                    &serde_json::json!({"session_id": sid, "open": open}),
                ));
            }
            _ => {}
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
            env: BTreeMap::new(),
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

fn register_watch(world: &mut SimWorld<'_>, tick: u32) -> Result<(), serde_json::Value> {
    world.next_watch_seq += 1;
    let kind = match world.rng.next_u32(3) {
        0 => WatchKind::GhRun,
        1 => WatchKind::Land,
        _ => WatchKind::Job,
    };
    let sid = world.sessions[usize::try_from(world.rng.next_u32(2)).unwrap_or(0)].clone();
    let wid = format!("w-{}", world.next_watch_seq);
    let limits = WatchLimits {
        stall_after_secs: if kind == WatchKind::GhRun { 180 } else { 45 },
        expire_after_secs: if world.rng.next_u32(4) == 0 {
            400
        } else {
            86_400
        },
    };
    let Ok(rec) = WatchRecord::new(
        &wid,
        kind,
        format!("{}", 1000 + world.next_watch_seq),
        Some("StefMVP/fleet".to_owned()),
        &sid,
        limits,
        world.clock.now_ms(),
    ) else {
        return Err(violation("watch_new_failed", tick, &serde_json::json!(wid)));
    };
    if world.engine.register(&mut world.store, rec).is_err() {
        return Err(violation(
            "watch_register_failed",
            tick,
            &serde_json::json!(wid),
        ));
    }
    Ok(())
}

fn step_sim_tick(world: &mut SimWorld<'_>, tick: u32) -> Result<(), serde_json::Value> {
    world
        .clock
        .advance_ms(i64::from(10_000 + world.rng.next_u32(25_000)));
    let now = world.clock.now_ms();

    if tick < 28 && world.rng.next_u32(3) == 0 {
        register_watch(world, tick)?;
    }

    for w in world.store.list_watches(true).unwrap_or_default() {
        let progress = world.probe.truth(&w.id).progress();
        if tick == 10 && w.id == "w-1" {
            world
                .probe
                .set_truth(&w.id, TargetTruth::PermanentFailure { at_ms: now });
            continue;
        }
        match world.rng.next_u32(30) {
            0 => world
                .probe
                .set_truth(&w.id, TargetTruth::Succeeded { at_ms: now }),
            1 => world
                .probe
                .set_truth(&w.id, TargetTruth::Failed { at_ms: now }),
            2 => world
                .probe
                .set_truth(&w.id, TargetTruth::PermanentFailure { at_ms: now }),
            3..=5 => world
                .probe
                .set_truth(&w.id, TargetTruth::Unreachable { progress }),
            6 => {
                let _ = world.engine.cancel(&mut world.store, &w.id);
            }
            7..=11 => world.probe.set_truth(
                &w.id,
                TargetTruth::Running {
                    progress: progress + 1,
                },
            ),
            // Silent ticks: no progress, so stalls happen.
            _ => world
                .probe
                .set_truth(&w.id, TargetTruth::Running { progress }),
        }
    }

    if world.engine.poll_once(&mut world.store).is_err() {
        return Err(violation(
            "poll_once_failed",
            tick,
            &serde_json::Value::Null,
        ));
    }
    check_invariants(
        &world.store,
        world.host,
        world.probe,
        &world.sessions,
        world.clock.now_ms(),
        tick,
    )?;
    emit(&serde_json::json!({"event": "tick", "tick": tick, "now_ms": world.clock.now_ms()}));
    Ok(())
}

fn verify_land_watch_dedups_delivered_signal(
    world: &mut SimWorld<'_>,
) -> Result<(), serde_json::Value> {
    let session_id = world.sessions[0].clone();
    let watch_id = "w-land-dedup-check";
    let target_id = "9901";
    let now_ms = world.clock.now_ms();
    let Ok(rec) = WatchRecord::new(
        watch_id,
        WatchKind::Land,
        target_id,
        Some("/sim/repo".to_owned()),
        &session_id,
        WatchLimits::for_kind(WatchKind::Land),
        now_ms,
    ) else {
        return Err(violation(
            "dedup_watch_new_failed",
            1000,
            &serde_json::Value::Null,
        ));
    };
    if world.engine.register(&mut world.store, rec).is_err() {
        return Err(violation(
            "dedup_watch_register_failed",
            1000,
            &serde_json::Value::Null,
        ));
    }
    let event_id = format!("land:sim:{target_id}:landed");
    if world
        .store
        .claim_signal_delivery(&session_id, &event_id, now_ms)
        .is_err()
        || world
            .store
            .mark_signal_delivered(&session_id, &event_id, now_ms + 10)
            .is_err()
    {
        return Err(violation(
            "dedup_signal_seed_failed",
            1000,
            &serde_json::Value::Null,
        ));
    }
    let before_signals = world.host.delivered_signals().unwrap_or_default().len();
    world.probe.set_truth(
        watch_id,
        TargetTruth::Succeeded {
            at_ms: now_ms + 100,
        },
    );
    world
        .clock
        .advance_ms(WatchKind::Land.poll_interval_ms() + 1_000);
    if world.engine.poll_once(&mut world.store).is_err() {
        return Err(violation(
            "dedup_poll_failed",
            1000,
            &serde_json::Value::Null,
        ));
    }
    let after_signals = world.host.delivered_signals().unwrap_or_default().len();
    if after_signals != before_signals {
        return Err(violation(
            "duplicate_land_watch_wake",
            1000,
            &serde_json::json!({"before": before_signals, "after": after_signals}),
        ));
    }
    let settled = world.store.get_watch(watch_id).ok().flatten();
    if !matches!(
        settled.as_ref().map(|w| (&w.state, &w.notice)),
        Some((WatchState::Completed, WatchNotice::Delivered { .. }))
    ) {
        return Err(violation(
            "dedup_land_watch_not_settled",
            1000,
            &serde_json::json!({"watch": settled.map(|w| w.state.as_str().to_owned())}),
        ));
    }
    Ok(())
}

/// Finishes every still-running target and checks that each open watch converges.
fn final_drain(world: &mut SimWorld<'_>) -> Result<serde_json::Value, serde_json::Value> {
    let ids: Vec<String> = world
        .store
        .list_watches(false)
        .unwrap_or_default()
        .into_iter()
        .map(|w| w.id)
        .collect();
    let now = world.clock.now_ms();
    for id in &ids {
        world
            .probe
            .set_truth(id, TargetTruth::Succeeded { at_ms: now });
    }
    for _ in 0..3 {
        world
            .clock
            .advance_ms(WatchKind::GhRun.poll_interval_ms() + 5_000);
        if world.engine.poll_once(&mut world.store).is_err() {
            return Err(violation(
                "final_poll_failed",
                999,
                &serde_json::Value::Null,
            ));
        }
    }
    check_invariants(
        &world.store,
        world.host,
        world.probe,
        &world.sessions,
        world.clock.now_ms(),
        999,
    )?;
    let watches = world.store.list_watches(false).unwrap_or_default();
    if let Some(open) = watches.iter().find(|w| !w.state.is_terminal()) {
        return Err(violation(
            "watch_open_after_drain",
            999,
            &serde_json::json!({"watch_id": open.id, "state": open.state}),
        ));
    }

    // Verify terminal WatchKind::Land deduplicates when landd already delivered its wake signal.
    verify_land_watch_dedups_delivered_signal(world)?;

    let signals = world.host.delivered_signals().unwrap_or_default();
    let (_, stalls, _) = count_wakes(&signals);
    let mut by_state: BTreeMap<&str, usize> = BTreeMap::new();
    for w in &watches {
        *by_state.entry(w.state.as_str()).or_insert(0) += 1;
    }
    Ok(serde_json::json!({
        "watches": watches.len(),
        "by_state": by_state,
        "stall_wakes": stalls.values().sum::<usize>(),
    }))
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

    match final_drain(&mut world) {
        Ok(summary) => {
            emit(&serde_json::json!({
                "event": "complete",
                "seed": seed,
                "watches_created": world.next_watch_seq,
                "summary": summary,
                "ok": true
            }));
            ExitCode::SUCCESS
        }
        Err(inv) => {
            emit(&inv);
            ExitCode::from(1)
        }
    }
}
