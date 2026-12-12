//! Ports & Adapters orchestration engine for managed Herdr bots.
//!
//! Runs identically in production (`FsBotStore`, `HerdrBotSpaceAdapter`, `ProcessGateRunner`,
//! `SystemClock`) and deterministic simulations (`SimClock` + in-memory ports).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use fleet_adapters::bot::{
    BotError, BotGatePort, BotSpacePort, BotStorePort, CreateBotSpaceRequest, CreateBotTabRequest,
};
use fleet_adapters::clock::Clock;
use fleet_core::bot::{
    BotConfig, BotOutcome, BotSessionState, BotSpaceView, BotStateEntry, BotStateFile,
    BotStatusOutput, BotTriggerConfig, DEFAULT_RESET_IDLE_AT, GateFingerprintEntry, GateVerdict,
    NotifyPolicy, OpenAction, ResetAction, TriggerDecision, TriggerPrecheck, apply_finish,
    build_bot_launch_argv, build_lead_task, build_status_output, build_trigger_prompt,
    decide_open_action, decide_post_gate, decide_reset_action, default_bot_agent,
    evaluate_gate_outcome, evaluate_trigger_precheck, format_epoch_secs_rfc3339, is_valid_bot_name,
    observe_space_state, render_bot_toml,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BotGetOutput {
    #[serde(flatten)]
    pub config: BotConfig,
    pub role_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotSaveOutput {
    pub saved: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotOpenOutput {
    pub name: String,
    pub space_id: String,
    pub action: OpenAction,
    pub focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotResetOutput {
    pub name: String,
    pub observed: BotSessionState,
    pub action: ResetAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotFinishOutput {
    pub name: String,
    pub outcome: BotOutcome,
    pub summary: String,
}

/// Closed outcome of a `fleet bot trigger` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerRunResult {
    SkippedPaused {
        bot: String,
    },
    SkippedCooldown {
        bot: String,
        trigger_id: String,
    },
    SkippedAlreadyRunning {
        bot: String,
        trigger_id: String,
    },
    GateSilent {
        bot: String,
        trigger_id: String,
    },
    GateFailed {
        bot: String,
        trigger_id: String,
        exit_code: i32,
        summary: String,
    },
    GateUnchanged {
        bot: String,
        trigger_id: String,
        fingerprint: String,
    },
    DryRun {
        bot: String,
        trigger_id: String,
        cwd: String,
        prompt: String,
    },
    QueuedIntoBusy {
        bot: String,
        trigger_id: String,
        terminal: String,
    },
    Launched {
        bot: String,
        trigger_id: String,
        space_id: String,
        replaced_tabs: usize,
    },
}

/// Prepared pre-gate result so callers can run the gate command outside the state file lock.
#[derive(Debug, Clone)]
pub enum TriggerGatePrep {
    ShortCircuit(TriggerRunResult),
    Ready {
        cfg: Box<BotConfig>,
        trigger: Box<BotTriggerConfig>,
        verdict: GateVerdict,
    },
}

#[derive(Debug, Deserialize)]
struct SaveTriggerPayload {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    schedule: Option<String>,
    #[serde(default)]
    gate: Option<String>,
    #[serde(default)]
    cooldown_min: u32,
    #[serde(default)]
    max_per_day: u32,
    #[serde(default)]
    dedup_gate_hours: f64,
    #[serde(default)]
    prompt: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SaveBotPayload {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    warm: bool,
    #[serde(default)]
    agent: Option<Vec<String>>,
    #[serde(default)]
    reset_idle_at: Option<String>,
    #[serde(default)]
    notify_policy: Option<NotifyPolicy>,
    #[serde(default)]
    triggers: Vec<SaveTriggerPayload>,
    #[serde(default)]
    role_text: Option<String>,
}

/// Orchestration engine for all `fleet bot` commands.
#[derive(Debug)]
pub struct BotEngine<'a, S, H, G, C> {
    store: &'a S,
    spaces: &'a H,
    gates: &'a G,
    clock: &'a C,
    tz_offset_secs: i32,
}

impl<'a, S, H, G, C> BotEngine<'a, S, H, G, C>
where
    S: BotStorePort,
    H: BotSpacePort,
    G: BotGatePort,
    C: Clock,
{
    pub const fn new(
        store: &'a S,
        spaces: &'a H,
        gates: &'a G,
        clock: &'a C,
        tz_offset_secs: i32,
    ) -> Self {
        Self {
            store,
            spaces,
            gates,
            clock,
            tz_offset_secs,
        }
    }

    fn now_epoch_secs(&self) -> i64 {
        self.clock.now_ms().div_euclid(1000)
    }

    fn now_iso(&self) -> String {
        format_epoch_secs_rfc3339(self.now_epoch_secs(), self.tz_offset_secs)
    }

    fn get_config(&self, name: &str) -> Result<(BotConfig, Vec<BotConfig>), BotError> {
        let configs = self.store.load_configs()?;
        let Some(cfg) = configs.iter().find(|c| c.name == name).cloned() else {
            return Err(BotError::UnknownBot {
                name: name.to_owned(),
                config_dir: self.store.config_root_display(),
            });
        };
        Ok((cfg, configs))
    }

    fn find_bot_space(
        &self,
        cfg: &BotConfig,
        state: &BotStateFile,
    ) -> Result<Option<BotSpaceView>, BotError> {
        let Some(saved_id) = state
            .bots
            .get(&cfg.name)
            .and_then(|e| e.space_id.as_deref())
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let spaces = self.spaces.list_spaces()?;
        Ok(spaces.into_iter().find(|sp| sp.id == saved_id))
    }

    fn lead_task_for(&self, cfg: &BotConfig) -> String {
        let role_exists = self.store.role_exists(Path::new(&cfg.role_file));
        let recent = self
            .store
            .recent_path_if_exists(&cfg.name)
            .map(|p| p.display().to_string());
        build_lead_task(cfg, role_exists, recent.as_deref())
    }

    fn ensure_bot_space(
        &self,
        cfg: &BotConfig,
        state: &mut BotStateFile,
        focus: bool,
        start_lead: bool,
    ) -> Result<(String, OpenAction), BotError> {
        let sp = self.find_bot_space(cfg, state)?;
        let observed = observe_space_state(sp.as_ref());
        let action = decide_open_action(observed, start_lead);

        let Some(existing) = sp else {
            let (tab, argv) = match action {
                OpenAction::CreateSpaceWithLead => {
                    let task = self.lead_task_for(cfg);
                    (
                        Some("lead".to_owned()),
                        Some(build_bot_launch_argv(
                            &cfg.agent,
                            Some(&task),
                            Some(&cfg.cwd),
                        )),
                    )
                }
                OpenAction::CreateSpaceEmpty
                | OpenAction::StartLeadTab
                | OpenAction::ReplaceDeadLeadTab
                | OpenAction::FocusSpace
                | OpenAction::ReuseSpace => (None, None),
            };
            let sid = self.spaces.create_space(&CreateBotSpaceRequest {
                name: cfg.name.clone(),
                folder: cfg.cwd.clone(),
                focus,
                tab,
                argv,
            })?;
            state.bots.entry(cfg.name.clone()).or_default().space_id = Some(sid.clone());
            state.normalize(None, &self.now_iso());
            self.store.save_state(state)?;
            return Ok((sid, action));
        };

        let sid = existing.id.clone();
        match action {
            OpenAction::StartLeadTab | OpenAction::ReplaceDeadLeadTab => {
                let dead_tabs: Vec<String> = match action {
                    OpenAction::ReplaceDeadLeadTab => {
                        existing.tabs.iter().map(|t| t.id.clone()).collect()
                    }
                    OpenAction::StartLeadTab
                    | OpenAction::CreateSpaceWithLead
                    | OpenAction::CreateSpaceEmpty
                    | OpenAction::FocusSpace
                    | OpenAction::ReuseSpace => Vec::new(),
                };
                let task = self.lead_task_for(cfg);
                let argv = build_bot_launch_argv(&cfg.agent, Some(&task), Some(&cfg.cwd));
                self.spaces.create_tab(&CreateBotTabRequest {
                    space_id: sid.clone(),
                    name: "lead".to_owned(),
                    folder: cfg.cwd.clone(),
                    argv,
                    focus,
                })?;
                for dead_id in dead_tabs {
                    let _ = self.spaces.close_tab(&dead_id);
                }
                if focus {
                    self.spaces.select_space(&sid)?;
                }
                Ok((sid, action))
            }
            OpenAction::FocusSpace
            | OpenAction::ReuseSpace
            | OpenAction::CreateSpaceWithLead
            | OpenAction::CreateSpaceEmpty => {
                if focus {
                    self.spaces.select_space(&sid)?;
                }
                Ok((sid, action))
            }
        }
    }

    pub fn status(&self) -> Result<BotStatusOutput, BotError> {
        let configs = self.store.load_configs()?;
        let state = self.store.load_state()?;
        Ok(build_status_output(&configs, &state))
    }

    pub fn get(&self, name: &str) -> Result<BotGetOutput, BotError> {
        let (cfg, _) = self.get_config(name)?;
        let role_text = self
            .store
            .read_role(Path::new(&cfg.role_file))
            .unwrap_or_default();
        Ok(BotGetOutput {
            config: cfg,
            role_text,
        })
    }

    pub fn save(&self, json_payload: &str) -> Result<BotSaveOutput, BotError> {
        let raw: SaveBotPayload = serde_json::from_str(json_payload)
            .map_err(|e| BotError::InvalidPayload(e.to_string()))?;
        let name = raw.name.as_deref().unwrap_or("").trim().to_owned();
        if !is_valid_bot_name(&name) {
            return Err(BotError::InvalidBotName(name));
        }
        let default_cwd = std::env::var("HOME").map_or_else(
            |_| ".".to_owned(),
            |h| format!("{}/Work", h.trim_end_matches('/')),
        );
        let cwd = raw
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or(default_cwd, expand_tilde_local);
        let agent = raw
            .agent
            .filter(|a| !a.is_empty())
            .unwrap_or_else(default_bot_agent);
        let triggers: Vec<BotTriggerConfig> = raw
            .triggers
            .into_iter()
            .filter_map(|t| {
                let tid =
                    t.id.as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("routine")
                        .to_owned();
                if tid.is_empty() {
                    return None;
                }
                Some(BotTriggerConfig {
                    id: tid,
                    schedule: t
                        .schedule
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    gate: t
                        .gate
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    cooldown_min: t.cooldown_min,
                    max_per_day: t.max_per_day,
                    dedup_gate_hours: t.dedup_gate_hours,
                    prompt: t.prompt.unwrap_or_default().trim().to_owned(),
                })
            })
            .collect();

        let cfg = BotConfig {
            name: name.clone(),
            path: String::new(),
            cwd,
            warm: raw.warm,
            agent,
            reset_idle_at: raw
                .reset_idle_at
                .unwrap_or_else(|| DEFAULT_RESET_IDLE_AT.to_owned()),
            notify_policy: raw.notify_policy.unwrap_or(NotifyPolicy::OnlyIfActionable),
            role_file: String::new(),
            triggers,
        };
        let toml_text = render_bot_toml(&cfg);
        let path: PathBuf = self
            .store
            .write_config(&name, &toml_text, raw.role_text.as_deref())?;

        let configs = self.store.load_configs()?;
        let mut state = self.store.load_state()?;
        state.bots.entry(name.clone()).or_default();
        state.normalize(Some(&configs), &self.now_iso());
        self.store.save_state(&state)?;

        Ok(BotSaveOutput {
            saved: name,
            path: path.display().to_string(),
        })
    }

    pub fn open(
        &self,
        name: &str,
        focus: bool,
        start_lead: bool,
    ) -> Result<BotOpenOutput, BotError> {
        let (cfg, configs) = self.get_config(name)?;
        let mut state = self.store.load_state()?;
        let (sid, action) = self.ensure_bot_space(&cfg, &mut state, focus, start_lead)?;
        if focus {
            state.bots.entry(cfg.name.clone()).or_default().unread = false;
        }
        state.normalize(Some(&configs), &self.now_iso());
        self.store.save_state(&state)?;
        Ok(BotOpenOutput {
            name: cfg.name,
            space_id: sid,
            action,
            focused: focus,
        })
    }

    pub fn reset(&self, name: &str, if_idle: bool) -> Result<BotResetOutput, BotError> {
        let (cfg, configs) = self.get_config(name)?;
        let mut state = self.store.load_state()?;
        let sp = self.find_bot_space(&cfg, &state)?;
        let observed = observe_space_state(sp.as_ref());
        let action = decide_reset_action(observed, cfg.warm, if_idle);

        match action {
            ResetAction::NoopBusy | ResetAction::NoopAbsent => {
                return Ok(BotResetOutput {
                    name: cfg.name,
                    observed,
                    action,
                });
            }
            ResetAction::RotateLeadTab | ResetAction::CloseIdleLead => {
                if let Some(existing) = sp {
                    let tab_count = existing.tabs.len();
                    let old_tabs: Vec<String> = existing
                        .tabs
                        .iter()
                        .filter(|t| t.name == "lead" || tab_count == 1)
                        .map(|t| t.id.clone())
                        .collect();
                    if action == ResetAction::RotateLeadTab {
                        let task = self.lead_task_for(&cfg);
                        let argv = build_bot_launch_argv(&cfg.agent, Some(&task), Some(&cfg.cwd));
                        self.spaces.create_tab(&CreateBotTabRequest {
                            space_id: existing.id,
                            name: "lead".to_owned(),
                            folder: cfg.cwd.clone(),
                            argv,
                            focus: false,
                        })?;
                    }
                    for tid in old_tabs {
                        let _ = self.spaces.close_tab(&tid);
                    }
                }
            }
        }

        state.normalize(Some(&configs), &self.now_iso());
        self.store.save_state(&state)?;
        Ok(BotResetOutput {
            name: cfg.name,
            observed,
            action,
        })
    }

    pub fn mark_unread(
        &self,
        name: &str,
        unread: bool,
        summary: Option<&str>,
    ) -> Result<(), BotError> {
        let (cfg, configs) = self.get_config(name)?;
        let mut state = self.store.load_state()?;
        let entry = state.bots.entry(cfg.name).or_default();
        entry.unread = unread;
        if unread && let Some(text) = summary.map(str::trim).filter(|s| !s.is_empty()) {
            text.clone_into(&mut entry.summary);
        }
        state.normalize(Some(&configs), &self.now_iso());
        self.store.save_state(&state)?;
        Ok(())
    }

    pub fn set_paused(&self, name: &str, paused: bool) -> Result<(), BotError> {
        let (cfg, configs) = self.get_config(name)?;
        let mut state = self.store.load_state()?;
        state.bots.entry(cfg.name).or_default().paused = paused;
        state.normalize(Some(&configs), &self.now_iso());
        self.store.save_state(&state)?;
        Ok(())
    }

    pub fn finish(
        &self,
        name: &str,
        outcome: BotOutcome,
        summary: &str,
        trigger_id: Option<&str>,
        report: Option<&str>,
    ) -> Result<BotFinishOutput, BotError> {
        let (cfg, configs) = self.get_config(name)?;
        let mut state = self.store.load_state()?;
        let now_iso = self.now_iso();
        let entry = state.bots.entry(cfg.name.clone()).or_default();
        apply_finish(entry, outcome, summary, report, &now_iso);
        let recorded_summary = entry.summary.clone();

        let tag = trigger_id
            .filter(|s| !s.is_empty())
            .map_or_else(String::new, |t| format!("[{t}] "));
        let extra = report
            .filter(|s| !s.is_empty())
            .map_or_else(String::new, |r| format!(" ({r})"));
        let recent_line = format!(
            "- {now_iso} {tag}{}: {}{extra}",
            outcome.as_str(),
            if recorded_summary.is_empty() {
                "no action needed"
            } else {
                &recorded_summary
            }
        );
        self.store.append_recent(&cfg.name, &recent_line)?;

        state.normalize(Some(&configs), &now_iso);
        self.store.save_state(&state)?;
        Ok(BotFinishOutput {
            name: cfg.name,
            outcome,
            summary: recorded_summary,
        })
    }

    pub fn reorder(&self, names: &[String]) -> Result<Vec<String>, BotError> {
        let configs = self.store.load_configs()?;
        let valid: BTreeSet<&str> = configs.iter().map(|c| c.name.as_str()).collect();
        let mut order: Vec<String> = Vec::with_capacity(configs.len());
        for n in names {
            if valid.contains(n.as_str()) && !order.contains(n) {
                order.push(n.clone());
            }
        }
        for c in &configs {
            if !order.contains(&c.name) {
                order.push(c.name.clone());
            }
        }
        let mut state = self.store.load_state()?;
        state.order.clone_from(&order);
        state.normalize(Some(&configs), &self.now_iso());
        self.store.save_state(&state)?;
        Ok(order)
    }

    /// Phase 1 of trigger execution: precheck (paused/cooldown/running) and gate command execution.
    /// Designed to run without holding `state.lock` so slow gate commands never block other bots.
    pub fn prepare_trigger(
        &self,
        name: &str,
        trigger_id: &str,
        dry_run: bool,
        force: bool,
    ) -> Result<TriggerGatePrep, BotError> {
        let (cfg, _) = self.get_config(name)?;
        let state = self.store.load_state()?;
        let entry: BotStateEntry = state.bots.get(&cfg.name).cloned().unwrap_or_default();

        let Some(trigger) = cfg.triggers.iter().find(|t| t.id == trigger_id).cloned() else {
            return Err(BotError::UnknownTrigger {
                bot: cfg.name,
                trigger_id: trigger_id.to_owned(),
            });
        };

        let sp_live = if !force && !dry_run && !entry.paused {
            self.find_bot_space(&cfg, &state)?
        } else {
            None
        };
        match evaluate_trigger_precheck(
            &entry,
            &trigger,
            sp_live.as_ref(),
            self.now_epoch_secs(),
            force,
            dry_run,
        ) {
            TriggerPrecheck::SkippedPaused => {
                return Ok(TriggerGatePrep::ShortCircuit(
                    TriggerRunResult::SkippedPaused { bot: cfg.name },
                ));
            }
            TriggerPrecheck::SkippedCooldown => {
                return Ok(TriggerGatePrep::ShortCircuit(
                    TriggerRunResult::SkippedCooldown {
                        bot: cfg.name,
                        trigger_id: trigger.id,
                    },
                ));
            }
            TriggerPrecheck::SkippedAlreadyRunning => {
                return Ok(TriggerGatePrep::ShortCircuit(
                    TriggerRunResult::SkippedAlreadyRunning {
                        bot: cfg.name,
                        trigger_id: trigger.id,
                    },
                ));
            }
            TriggerPrecheck::Proceed => {}
        }

        let verdict = match trigger
            .gate
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(cmd) => {
                let res = self.gates.run_gate(cmd, Path::new(&cfg.cwd))?;
                evaluate_gate_outcome(res.exit_code, &res.stdout, &res.stderr)
            }
            None => GateVerdict::NoGate,
        };

        Ok(TriggerGatePrep::Ready {
            cfg: Box::new(cfg),
            trigger: Box::new(trigger),
            verdict,
        })
    }

    /// Phase 2 of trigger execution: apply gate verdict, dedup check, launch or queue tab, save state.
    #[allow(clippy::too_many_lines)]
    pub fn apply_trigger(
        &self,
        cfg: &BotConfig,
        trigger: &BotTriggerConfig,
        verdict: &GateVerdict,
        dry_run: bool,
        force: bool,
    ) -> Result<TriggerRunResult, BotError> {
        let configs = self.store.load_configs()?;
        let mut state = self.store.load_state()?;
        let now_secs = self.now_epoch_secs();
        let now_iso = self.now_iso();

        let gate_output = match verdict {
            GateVerdict::Proceed { output, .. } => output.as_str(),
            GateVerdict::NoGate | GateVerdict::SilentExit3 | GateVerdict::Failed { .. } => "",
        };

        let payload_path = if !gate_output.is_empty()
            && !matches!(
                verdict,
                GateVerdict::SilentExit3 | GateVerdict::Failed { .. }
            ) {
            let entry_ref = state.bots.get(&cfg.name).cloned().unwrap_or_default();
            let fp = match verdict {
                GateVerdict::Proceed { fingerprint, .. } => fingerprint.as_str(),
                GateVerdict::NoGate | GateVerdict::SilentExit3 | GateVerdict::Failed { .. } => "",
            };
            if !force
                && !dry_run
                && fleet_core::bot::gate_unchanged(&entry_ref, trigger, fp, now_secs)
            {
                None
            } else {
                Some(
                    self.store
                        .write_gate_payload(&cfg.name, &trigger.id, gate_output)?
                        .display()
                        .to_string(),
                )
            }
        } else {
            None
        };

        let role_exists = self.store.role_exists(Path::new(&cfg.role_file));
        let full_prompt = build_trigger_prompt(cfg, trigger, role_exists, payload_path.as_deref());

        let sp_before = if dry_run
            || matches!(
                verdict,
                GateVerdict::SilentExit3 | GateVerdict::Failed { .. }
            ) {
            None
        } else {
            self.find_bot_space(cfg, &state)?
        };

        let entry_snapshot = state.bots.get(&cfg.name).cloned().unwrap_or_default();
        let decision = decide_post_gate(
            &entry_snapshot,
            trigger,
            verdict,
            sp_before.as_ref(),
            full_prompt,
            now_secs,
            force,
            dry_run,
        );

        match decision {
            TriggerDecision::SkippedPaused => Ok(TriggerRunResult::SkippedPaused {
                bot: cfg.name.clone(),
            }),
            TriggerDecision::SkippedCooldown => Ok(TriggerRunResult::SkippedCooldown {
                bot: cfg.name.clone(),
                trigger_id: trigger.id.clone(),
            }),
            TriggerDecision::SkippedAlreadyRunning => Ok(TriggerRunResult::SkippedAlreadyRunning {
                bot: cfg.name.clone(),
                trigger_id: trigger.id.clone(),
            }),
            TriggerDecision::GateSilent => {
                state
                    .bots
                    .entry(cfg.name.clone())
                    .or_default()
                    .last_check_at = Some(now_iso.clone());
                state.normalize(Some(&configs), &now_iso);
                self.store.save_state(&state)?;
                Ok(TriggerRunResult::GateSilent {
                    bot: cfg.name.clone(),
                    trigger_id: trigger.id.clone(),
                })
            }
            TriggerDecision::GateFailed { exit_code, summary } => {
                let entry = state.bots.entry(cfg.name.clone()).or_default();
                apply_finish(entry, BotOutcome::Error, &summary, None, &now_iso);
                let line = format!("- {now_iso} [{}] error: {summary}", trigger.id);
                self.store.append_recent(&cfg.name, &line)?;
                state.normalize(Some(&configs), &now_iso);
                self.store.save_state(&state)?;
                Ok(TriggerRunResult::GateFailed {
                    bot: cfg.name.clone(),
                    trigger_id: trigger.id.clone(),
                    exit_code,
                    summary,
                })
            }
            TriggerDecision::GateUnchanged { fingerprint } => {
                state
                    .bots
                    .entry(cfg.name.clone())
                    .or_default()
                    .last_check_at = Some(now_iso.clone());
                state.normalize(Some(&configs), &now_iso);
                self.store.save_state(&state)?;
                Ok(TriggerRunResult::GateUnchanged {
                    bot: cfg.name.clone(),
                    trigger_id: trigger.id.clone(),
                    fingerprint,
                })
            }
            TriggerDecision::DryRun { prompt } => Ok(TriggerRunResult::DryRun {
                bot: cfg.name.clone(),
                trigger_id: trigger.id.clone(),
                cwd: cfg.cwd.clone(),
                prompt,
            }),
            TriggerDecision::QueueIntoBusy {
                terminal,
                prompt,
                fingerprint,
            } => {
                self.spaces.send_to_terminal(&terminal, &prompt)?;
                record_trigger_launch(&mut state, &cfg.name, &trigger.id, &now_iso, &fingerprint);
                state.normalize(Some(&configs), &now_iso);
                self.store.save_state(&state)?;
                Ok(TriggerRunResult::QueuedIntoBusy {
                    bot: cfg.name.clone(),
                    trigger_id: trigger.id.clone(),
                    terminal,
                })
            }
            TriggerDecision::LaunchTab {
                space_id,
                prompt,
                replace_tabs,
                fingerprint,
            } => {
                let sid = match space_id {
                    Some(existing) => existing,
                    None => self.ensure_bot_space(cfg, &mut state, false, false)?.0,
                };
                let argv = build_bot_launch_argv(&cfg.agent, Some(&prompt), Some(&cfg.cwd));
                self.spaces.create_tab(&CreateBotTabRequest {
                    space_id: sid.clone(),
                    name: trigger.id.clone(),
                    folder: cfg.cwd.clone(),
                    argv,
                    focus: false,
                })?;
                let replaced_tabs = replace_tabs.len();
                for old_id in replace_tabs {
                    let _ = self.spaces.close_tab(&old_id);
                }
                record_trigger_launch(&mut state, &cfg.name, &trigger.id, &now_iso, &fingerprint);
                state.normalize(Some(&configs), &now_iso);
                self.store.save_state(&state)?;
                Ok(TriggerRunResult::Launched {
                    bot: cfg.name.clone(),
                    trigger_id: trigger.id.clone(),
                    space_id: sid,
                    replaced_tabs,
                })
            }
        }
    }

    /// Convenience single-call trigger for simulations and tests.
    pub fn trigger(
        &self,
        name: &str,
        trigger_id: &str,
        dry_run: bool,
        force: bool,
    ) -> Result<TriggerRunResult, BotError> {
        match self.prepare_trigger(name, trigger_id, dry_run, force)? {
            TriggerGatePrep::ShortCircuit(res) => Ok(res),
            TriggerGatePrep::Ready {
                cfg,
                trigger,
                verdict,
            } => self.apply_trigger(&cfg, &trigger, &verdict, dry_run, force),
        }
    }
}

fn record_trigger_launch(
    state: &mut BotStateFile,
    bot_name: &str,
    trigger_id: &str,
    now_iso: &str,
    fingerprint: &str,
) {
    let entry = state.bots.entry(bot_name.to_owned()).or_default();
    entry.last_run_at = Some(now_iso.to_owned());
    entry
        .last_trigger_at
        .insert(trigger_id.to_owned(), now_iso.to_owned());
    if !fingerprint.is_empty() {
        entry.last_gate_fp.insert(
            trigger_id.to_owned(),
            GateFingerprintEntry {
                hash: fingerprint.to_owned(),
                at: now_iso.to_owned(),
            },
        );
    }
}

fn expand_tilde_local(raw: &str) -> String {
    if raw == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| "~".to_owned());
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{}/{rest}", home.trim_end_matches('/'));
    }
    raw.to_owned()
}
