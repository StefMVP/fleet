#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

use fleet_adapters::bot::{
    BotError, BotGatePort, BotSpacePort, BotStorePort, CreateBotSpaceRequest, CreateBotTabRequest,
    GateExecResult,
};
use fleet_adapters::clock::{Clock, SimClock};
use fleet_core::bot::{
    BotConfig, BotOutcome, BotSessionState, BotSpaceView, BotStateFile, BotTabView,
    BotTerminalStatus, BotTerminalView, BotTriggerConfig, DEFAULT_RESET_IDLE_AT, NotifyPolicy,
    OpenAction, ResetAction, build_bot_launch_argv, observe_space_state,
};
use fleet_dispatch::bot::{BotEngine, TriggerRunResult};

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

    fn next_usize(&mut self, bound: usize) -> usize {
        usize::try_from((self.next_u64() >> 32) % u64::try_from(bound.max(1)).unwrap_or(1))
            .unwrap_or(0)
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() >> 33) & 1 == 1
    }
}

fn emit(event: &serde_json::Value) {
    if let Ok(line) = serde_json::to_string(event) {
        println!("{line}");
    }
}

#[allow(clippy::needless_pass_by_value)]
fn fail_invariant(name: &str, detail: serde_json::Value) -> ExitCode {
    emit(&serde_json::json!({
        "event": "invariant",
        "name": name,
        "detail": detail,
    }));
    ExitCode::FAILURE
}

#[derive(Debug, Default)]
struct SimStoreInner {
    configs: Vec<BotConfig>,
    state: BotStateFile,
    recent: BTreeMap<String, Vec<String>>,
    payloads: BTreeMap<(String, String), String>,
}

#[derive(Debug)]
struct SimBotStore {
    inner: Mutex<SimStoreInner>,
}

impl SimBotStore {
    fn new(configs: Vec<BotConfig>) -> Self {
        Self {
            inner: Mutex::new(SimStoreInner {
                configs,
                state: BotStateFile::default(),
                recent: BTreeMap::new(),
                payloads: BTreeMap::new(),
            }),
        }
    }

    fn set_config(&self, cfg: BotConfig) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(existing) = guard.configs.iter_mut().find(|c| c.name == cfg.name) {
                *existing = cfg;
            } else {
                guard.configs.push(cfg);
            }
        }
    }

    fn snapshot_state(&self) -> BotStateFile {
        self.inner
            .lock()
            .map(|g| g.state.clone())
            .unwrap_or_default()
    }
}

impl BotStorePort for SimBotStore {
    fn config_root_display(&self) -> String {
        "/sim/config".to_owned()
    }

    fn load_configs(&self) -> Result<Vec<BotConfig>, BotError> {
        let guard = self.inner.lock().map_err(|e| BotError::Io {
            path: "/sim/config".to_owned(),
            detail: e.to_string(),
        })?;
        Ok(guard.configs.clone())
    }

    fn load_state(&self) -> Result<BotStateFile, BotError> {
        let guard = self.inner.lock().map_err(|e| BotError::Io {
            path: "/sim/state.json".to_owned(),
            detail: e.to_string(),
        })?;
        Ok(guard.state.clone())
    }

    fn save_state(&self, state: &BotStateFile) -> Result<(), BotError> {
        let mut guard = self.inner.lock().map_err(|e| BotError::Io {
            path: "/sim/state.json".to_owned(),
            detail: e.to_string(),
        })?;
        guard.state = state.clone();
        Ok(())
    }

    fn write_config(
        &self,
        name: &str,
        _toml_text: &str,
        _role_text: Option<&str>,
    ) -> Result<PathBuf, BotError> {
        Ok(PathBuf::from(format!("/sim/config/{name}.toml")))
    }

    fn read_role(&self, _role_file: &Path) -> Option<String> {
        Some("# Sim Bot\n".to_owned())
    }

    fn role_exists(&self, _role_file: &Path) -> bool {
        true
    }

    fn recent_path_if_exists(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn append_recent(&self, name: &str, line: &str) -> Result<(), BotError> {
        let mut guard = self.inner.lock().map_err(|e| BotError::Io {
            path: "/sim/recent.md".to_owned(),
            detail: e.to_string(),
        })?;
        guard
            .recent
            .entry(name.to_owned())
            .or_default()
            .push(line.to_owned());
        Ok(())
    }

    fn write_gate_payload(
        &self,
        name: &str,
        trigger_id: &str,
        content: &str,
    ) -> Result<PathBuf, BotError> {
        let mut guard = self.inner.lock().map_err(|e| BotError::Io {
            path: "/sim/payload".to_owned(),
            detail: e.to_string(),
        })?;
        guard
            .payloads
            .insert((name.to_owned(), trigger_id.to_owned()), content.to_owned());
        Ok(PathBuf::from(format!(
            "/sim/state/{name}/last-{trigger_id}.txt"
        )))
    }
}

#[derive(Debug, Default)]
struct SimSpaceInner {
    spaces: Vec<BotSpaceView>,
    tab_seq: u32,
    space_seq: u32,
    term_seq: u32,
    sent_messages: Vec<(String, String)>,
    launched_argvs: Vec<Vec<String>>,
    focus_count: u32,
}

#[derive(Debug, Default)]
struct SimBotSpaces {
    inner: Mutex<SimSpaceInner>,
}

impl SimBotSpaces {
    fn space_for(&self, id: &str) -> Option<BotSpaceView> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.spaces.iter().find(|s| s.id == id).cloned())
    }

    fn tab_count(&self, id: &str) -> usize {
        self.space_for(id).map_or(0, |s| s.tabs.len())
    }

    fn focus_count(&self) -> u32 {
        self.inner.lock().map_or(0, |g| g.focus_count)
    }

    fn sent_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.sent_messages.len())
    }

    fn crash_all_leads(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            for sp in &mut guard.spaces {
                for tab in &mut sp.tabs {
                    for term in &mut tab.terminals {
                        term.app = None;
                        term.status = BotTerminalStatus::None;
                    }
                }
            }
        }
    }

    fn set_first_terminal_status(&self, status: BotTerminalStatus) {
        if let Ok(mut guard) = self.inner.lock() {
            for sp in &mut guard.spaces {
                if let Some(tab) = sp.tabs.first_mut()
                    && let Some(term) = tab.terminals.first_mut()
                {
                    if term.app.is_none() {
                        term.app = Some("antigravity".to_owned());
                    }
                    term.status = status;
                }
            }
        }
    }
}

impl BotSpacePort for SimBotSpaces {
    fn list_spaces(&self) -> Result<Vec<BotSpaceView>, BotError> {
        let guard = self
            .inner
            .lock()
            .map_err(|e| BotError::SpaceHost(e.to_string()))?;
        Ok(guard.spaces.clone())
    }

    fn create_space(&self, req: &CreateBotSpaceRequest) -> Result<String, BotError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| BotError::SpaceHost(e.to_string()))?;
        guard.space_seq += 1;
        let sid = format!("sp-{}", guard.space_seq);
        if req.focus {
            guard.focus_count += 1;
        }
        let mut tabs = Vec::new();
        if let Some(tab_name) = &req.tab {
            guard.tab_seq += 1;
            guard.term_seq += 1;
            let app = req
                .argv
                .as_ref()
                .and_then(|a| a.first().cloned())
                .unwrap_or_else(|| "antigravity".to_owned());
            if let Some(argv) = &req.argv {
                guard.launched_argvs.push(argv.clone());
            }
            tabs.push(BotTabView {
                id: format!("tb-{}", guard.tab_seq),
                name: tab_name.clone(),
                terminals: vec![BotTerminalView {
                    terminal: Some(format!("t-{}", guard.term_seq)),
                    app: Some(app),
                    status: BotTerminalStatus::Idle,
                }],
            });
        }
        guard.spaces.push(BotSpaceView {
            id: sid.clone(),
            name: req.name.clone(),
            tabs,
        });
        Ok(sid)
    }

    fn create_tab(&self, req: &CreateBotTabRequest) -> Result<(), BotError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| BotError::SpaceHost(e.to_string()))?;
        if req.focus {
            guard.focus_count += 1;
        }
        guard.tab_seq += 1;
        guard.term_seq += 1;
        let tab_id = format!("tb-{}", guard.tab_seq);
        let term_id = format!("t-{}", guard.term_seq);
        let app = req
            .argv
            .first()
            .cloned()
            .unwrap_or_else(|| "antigravity".to_owned());
        guard.launched_argvs.push(req.argv.clone());
        let status = if req.name == "lead" {
            BotTerminalStatus::Idle
        } else {
            BotTerminalStatus::Working
        };
        let Some(sp) = guard.spaces.iter_mut().find(|s| s.id == req.space_id) else {
            return Err(BotError::SpaceHost(format!(
                "missing space {}",
                req.space_id
            )));
        };
        sp.tabs.push(BotTabView {
            id: tab_id,
            name: req.name.clone(),
            terminals: vec![BotTerminalView {
                terminal: Some(term_id),
                app: Some(app),
                status,
            }],
        });
        Ok(())
    }

    fn close_tab(&self, tab_id: &str) -> Result<(), BotError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| BotError::SpaceHost(e.to_string()))?;
        for sp in &mut guard.spaces {
            sp.tabs.retain(|t| t.id != tab_id);
        }
        Ok(())
    }

    fn select_space(&self, _space_id: &str) -> Result<(), BotError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| BotError::SpaceHost(e.to_string()))?;
        guard.focus_count += 1;
        Ok(())
    }

    fn send_to_terminal(&self, terminal_id: &str, text: &str) -> Result<(), BotError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| BotError::SpaceHost(e.to_string()))?;
        guard
            .sent_messages
            .push((terminal_id.to_owned(), text.to_owned()));
        Ok(())
    }
}

#[derive(Debug)]
struct SimGatePort {
    next_result: Mutex<GateExecResult>,
}

impl SimGatePort {
    fn new() -> Self {
        Self {
            next_result: Mutex::new(GateExecResult {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }),
        }
    }

    fn set_next(&self, exit_code: i32, stdout: &str, stderr: &str) {
        if let Ok(mut guard) = self.next_result.lock() {
            *guard = GateExecResult {
                exit_code,
                stdout: stdout.to_owned(),
                stderr: stderr.to_owned(),
            };
        }
    }
}

impl BotGatePort for SimGatePort {
    fn run_gate(&self, _cmd: &str, _cwd: &Path) -> Result<GateExecResult, BotError> {
        let guard = self
            .next_result
            .lock()
            .map_err(|e| BotError::GateExec(e.to_string()))?;
        Ok(guard.clone())
    }
}

fn make_bot_config(agent: Vec<String>, warm: bool) -> BotConfig {
    BotConfig {
        name: "alpha".to_owned(),
        path: "/sim/config/alpha.toml".to_owned(),
        cwd: "/tmp/sim-bot-ws".to_owned(),
        warm,
        agent,
        reset_idle_at: DEFAULT_RESET_IDLE_AT.to_owned(),
        notify_policy: NotifyPolicy::OnlyIfActionable,
        role_file: "/sim/config/alpha/ROLE.md".to_owned(),
        triggers: vec![BotTriggerConfig {
            id: "poll".to_owned(),
            schedule: Some("*:00".to_owned()),
            gate: Some("sim-gate".to_owned()),
            cooldown_min: 10,
            max_per_day: 20,
            dedup_gate_hours: 6.0,
            prompt: "Process gate payload.".to_owned(),
        }],
    }
}

#[allow(clippy::too_many_lines)]
fn run_sim(seed: u64) -> ExitCode {
    let mut rng = Lcg::new(seed);
    let clock = SimClock::new(1_765_000_000_000);

    let agents_pool: Vec<Vec<String>> = vec![
        vec![
            "antigravity".to_owned(),
            "--model".to_owned(),
            "gemini-4-neon-medium".to_owned(),
            "--effort".to_owned(),
            "medium".to_owned(),
        ],
        vec![
            "agy".to_owned(),
            "--dangerously-skip-permissions".to_owned(),
            "--settings".to_owned(),
            r#"{"trustedWorkspaces":["{cwd}"]}"#.to_owned(),
            "--model".to_owned(),
            "gemini-4-neon-xhigh".to_owned(),
        ],
        vec![
            "agy".to_owned(),
            "--settings".to_owned(),
            r#"{"agentMode":"auto","trustedWorkspaces":["/stale/old-dir"]}"#.to_owned(),
            "--model".to_owned(),
            "gemini-4-neon-medium".to_owned(),
        ],
        vec!["opencode".to_owned()],
        vec!["codex".to_owned()],
        vec!["claude".to_owned()],
    ];

    let store = SimBotStore::new(vec![make_bot_config(agents_pool[0].clone(), true)]);
    let spaces = SimBotSpaces::default();
    let gates = SimGatePort::new();
    let engine = BotEngine::new(&store, &spaces, &gates, &clock, 0);

    let mut next_payload_token: u32 = 1;
    let mut last_launched_token: Option<(u32, i64)> = None;

    for step in 0..64_u32 {
        let agent = agents_pool[rng.next_usize(agents_pool.len())].clone();
        let warm = rng.next_bool();
        store.set_config(make_bot_config(agent.clone(), warm));

        // Invariant 1: launch argv prompt flag, trusted workspace, and no conflicting --effort
        let launch = build_bot_launch_argv(&agent, Some("Test prompt"), Some("/tmp/sim-bot-ws"));
        let exe = agent[0].to_ascii_lowercase();
        if matches!(exe.as_str(), "antigravity" | "antigravity-cli" | "agy") {
            let tail = launch.get(launch.len().saturating_sub(2)..);
            if tail != Some(&["--prompt-interactive".to_owned(), "Test prompt".to_owned()]) {
                return fail_invariant(
                    "agent_uses_prompt_flag",
                    serde_json::json!({"step": step, "launch": launch}),
                );
            }
            if launch.iter().any(|t| t.contains("{cwd}")) {
                return fail_invariant(
                    "antigravity_no_unexpanded_cwd",
                    serde_json::json!({"step": step, "launch": launch}),
                );
            }
            let settings_val = launch
                .iter()
                .position(|t| t == "--settings")
                .and_then(|idx| launch.get(idx + 1))
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
            let trusts_exact_cwd = settings_val
                .as_ref()
                .and_then(|v| v.get("trustedWorkspaces"))
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|entry| entry.as_str() == Some("/tmp/sim-bot-ws"))
                });
            if !trusts_exact_cwd {
                return fail_invariant(
                    "antigravity_trusts_cwd",
                    serde_json::json!({"step": step, "launch": launch, "settings": settings_val}),
                );
            }
            if launch
                .iter()
                .any(|t| t == "--effort" || t.starts_with("--effort="))
            {
                return fail_invariant(
                    "antigravity_no_conflicting_effort",
                    serde_json::json!({"step": step, "launch": launch}),
                );
            }
        } else if exe == "opencode" {
            let tail = launch.get(launch.len().saturating_sub(2)..);
            if tail != Some(&["--prompt".to_owned(), "Test prompt".to_owned()]) {
                return fail_invariant(
                    "agent_uses_prompt_flag",
                    serde_json::json!({"step": step, "launch": launch}),
                );
            }
        }

        let state_before = store.snapshot_state();
        let entry_before = state_before.bots.get("alpha").cloned().unwrap_or_default();
        let sp_before = entry_before
            .space_id
            .as_deref()
            .and_then(|sid| spaces.space_for(sid));
        let observed = observe_space_state(sp_before.as_ref());

        let ev_idx = rng.next_usize(11);
        emit(&serde_json::json!({
            "event": "step",
            "step": step,
            "observed": observed.as_str(),
            "ev": ev_idx,
            "paused": entry_before.paused,
        }));

        match ev_idx {
            // 0: OPEN with focus
            0 => {
                let res = match engine.open("alpha", true, true) {
                    Ok(r) => r,
                    Err(e) => {
                        return fail_invariant(
                            "open_failed",
                            serde_json::json!({"step": step, "err": e.to_string()}),
                        );
                    }
                };
                if observed == BotSessionState::LeadDead
                    && res.action != OpenAction::ReplaceDeadLeadTab
                {
                    return fail_invariant(
                        "dead_lead_self_heals",
                        serde_json::json!({"step": step, "observed": observed, "action": res.action}),
                    );
                }
                if matches!(
                    observed,
                    BotSessionState::LeadIdle | BotSessionState::Working | BotSessionState::Blocked
                ) && res.action != OpenAction::FocusSpace
                {
                    return fail_invariant(
                        "no_duplicate_leads",
                        serde_json::json!({"step": step, "observed": observed, "action": res.action}),
                    );
                }
                let sp_after = spaces.space_for(&res.space_id);
                let after = observe_space_state(sp_after.as_ref());
                if matches!(
                    after,
                    BotSessionState::Absent | BotSessionState::Empty | BotSessionState::LeadDead
                ) {
                    return fail_invariant(
                        "open_yields_live_lead",
                        serde_json::json!({"step": step, "before": observed, "after": after, "action": res.action}),
                    );
                }
            }
            // 1: TRIGGER with gate exit 3 (must stay completely silent)
            1 => {
                clock.advance_ms(900_000); // 15 min past cooldown
                gates.set_next(3, "", "");
                let focus_before = spaces.focus_count();
                let tabs_before = entry_before
                    .space_id
                    .as_deref()
                    .map_or(0, |sid| spaces.tab_count(sid));
                let unread_before = entry_before.unread;
                let res = match engine.trigger("alpha", "poll", false, false) {
                    Ok(r) => r,
                    Err(e) => {
                        return fail_invariant(
                            "trigger_exit3_err",
                            serde_json::json!({"step": step, "err": e.to_string()}),
                        );
                    }
                };
                let state_after = store.snapshot_state();
                let entry_after = state_after.bots.get("alpha").cloned().unwrap_or_default();
                let tabs_after = entry_after
                    .space_id
                    .as_deref()
                    .map_or(0, |sid| spaces.tab_count(sid));
                if !entry_before.paused
                    && matches!(
                        res,
                        TriggerRunResult::Launched { .. }
                            | TriggerRunResult::QueuedIntoBusy { .. }
                            | TriggerRunResult::GateFailed { .. }
                    )
                {
                    return fail_invariant(
                        "gate_exit3_stays_silent",
                        serde_json::json!({"step": step, "result": format!("{res:?}")}),
                    );
                }
                if entry_after.unread != unread_before
                    || tabs_after != tabs_before
                    || spaces.focus_count() != focus_before
                {
                    return fail_invariant(
                        "gate_exit3_stays_silent",
                        serde_json::json!({"step": step, "unread_before": unread_before, "unread_after": entry_after.unread}),
                    );
                }
            }
            // 2: TRIGGER with gate exit 0 (new payload)
            2 => {
                clock.advance_ms(900_000); // 15 min past cooldown
                next_payload_token = next_payload_token.wrapping_add(1);
                let tok = next_payload_token;
                let payload = format!("item {tok} ready at 2026-12-12T10:{:02}:00Z", step % 60);
                gates.set_next(0, &payload, "");
                let focus_before = spaces.focus_count();
                let sent_before = spaces.sent_count();
                let res = match engine.trigger("alpha", "poll", false, false) {
                    Ok(r) => r,
                    Err(e) => {
                        return fail_invariant(
                            "trigger_fire_err",
                            serde_json::json!({"step": step, "err": e.to_string()}),
                        );
                    }
                };
                if matches!(
                    res,
                    TriggerRunResult::Launched { .. } | TriggerRunResult::QueuedIntoBusy { .. }
                ) {
                    last_launched_token = Some((tok, clock.now_ms()));
                }
                if entry_before.paused {
                    if !matches!(res, TriggerRunResult::SkippedPaused { .. }) {
                        return fail_invariant(
                            "paused_bot_never_triggers",
                            serde_json::json!({"step": step, "result": format!("{res:?}")}),
                        );
                    }
                    if spaces.sent_count() != sent_before {
                        return fail_invariant(
                            "paused_bot_never_triggers",
                            serde_json::json!({"step": step, "sent_changed": true}),
                        );
                    }
                }
                if spaces.focus_count() != focus_before {
                    return fail_invariant(
                        "trigger_never_steals_focus",
                        serde_json::json!({"step": step}),
                    );
                }
            }
            // 3: TRIGGER with unchanged payload (only volatile timestamp differs -> must dedup)
            3 => {
                clock.advance_ms(900_000); // 15 min past cooldown
                let (tok, within_window) = match last_launched_token {
                    Some((t, at_ms)) => (t, clock.now_ms().saturating_sub(at_ms) < 6 * 3_600_000),
                    None => (next_payload_token, false),
                };
                let payload = format!("item {tok} ready at 2026-12-12T11:{:02}:00Z", step % 60);
                gates.set_next(0, &payload, "");
                let res = match engine.trigger("alpha", "poll", false, false) {
                    Ok(r) => r,
                    Err(e) => {
                        return fail_invariant(
                            "trigger_dedup_err",
                            serde_json::json!({"step": step, "err": e.to_string()}),
                        );
                    }
                };
                if within_window
                    && !entry_before.paused
                    && !matches!(
                        res,
                        TriggerRunResult::GateUnchanged { .. }
                            | TriggerRunResult::SkippedAlreadyRunning { .. }
                            | TriggerRunResult::SkippedCooldown { .. }
                    )
                {
                    return fail_invariant(
                        "gate_dedup_skips_unchanged",
                        serde_json::json!({"step": step, "result": format!("{res:?}")}),
                    );
                }
            }
            // 4: CRASH_LEAD (drops agent to bare shell)
            4 => {
                spaces.crash_all_leads();
            }
            // 5: WORK_START
            5 => {
                spaces.set_first_terminal_status(BotTerminalStatus::Working);
            }
            // 6: WORK_DONE
            6 => {
                spaces.set_first_terminal_status(BotTerminalStatus::Idle);
            }
            // 7: FINISH_QUIET
            7 => {
                let unread_before = entry_before.unread;
                if let Err(e) = engine.finish("alpha", BotOutcome::Quiet, "", Some("poll"), None) {
                    return fail_invariant(
                        "finish_quiet_err",
                        serde_json::json!({"step": step, "err": e.to_string()}),
                    );
                }
                let unread_after = store
                    .snapshot_state()
                    .bots
                    .get("alpha")
                    .is_some_and(|e| e.unread);
                if !unread_before && unread_after {
                    return fail_invariant("quiet_never_alerts", serde_json::json!({"step": step}));
                }
            }
            // 8: FINISH_NOTIFY
            8 => {
                if let Err(e) = engine.finish(
                    "alpha",
                    BotOutcome::Notify,
                    "Summary ready",
                    Some("poll"),
                    None,
                ) {
                    return fail_invariant(
                        "finish_notify_err",
                        serde_json::json!({"step": step, "err": e.to_string()}),
                    );
                }
            }
            // 9: RESET_IDLE
            9 => {
                let res = match engine.reset("alpha", true) {
                    Ok(r) => r,
                    Err(e) => {
                        return fail_invariant(
                            "reset_idle_err",
                            serde_json::json!({"step": step, "err": e.to_string()}),
                        );
                    }
                };
                if matches!(
                    observed,
                    BotSessionState::Working | BotSessionState::Blocked
                ) && res.action != ResetAction::NoopBusy
                {
                    return fail_invariant(
                        "reset_never_interrupts_working",
                        serde_json::json!({"step": step, "observed": observed, "action": res.action}),
                    );
                }
            }
            // 10: TOGGLE_PAUSE
            _ => {
                if let Err(e) = engine.set_paused("alpha", !entry_before.paused) {
                    return fail_invariant(
                        "toggle_pause_err",
                        serde_json::json!({"step": step, "err": e.to_string()}),
                    );
                }
            }
        }
    }

    emit(&serde_json::json!({
        "event": "pass",
        "seed": seed,
        "steps": 64,
    }));
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut seed: Option<u64> = None;
    let mut idx = 1;
    while idx < args.len() {
        if args[idx] == "--seed" && idx + 1 < args.len() {
            seed = args[idx + 1].parse().ok();
            idx += 2;
        } else {
            idx += 1;
        }
    }
    let Some(seed_val) = seed else {
        eprintln!("usage: sim_bot_lifecycle --seed <u64>");
        return ExitCode::FAILURE;
    };
    run_sim(seed_val)
}
