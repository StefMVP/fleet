#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use fleet_adapters::bot::{BotStorePort, FsBotStore, ProcessGateRunner};
use fleet_adapters::clock::SystemClock;
use fleet_core::bot::{BotOutcome, render_systemd_units};
use fleet_dispatch::bot::{BotEngine, TriggerGatePrep, TriggerRunResult};

#[derive(Debug, Subcommand)]
pub(crate) enum BotCommands {
    /// Show bot status, space IDs, and unread state.
    Status {
        #[arg(long)]
        json: bool,
        #[arg(long, hide = true)]
        no_herdr: bool,
    },
    /// Print one bot config and ROLE.md as JSON.
    Get { name: String },
    /// Create or update a bot TOML and ROLE.md from JSON.
    Save { payload: String },
    /// Ensure bot space exists and optionally focus it.
    Open {
        name: String,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        no_lead: bool,
    },
    /// Run one scheduled trigger for a bot.
    Trigger {
        name: String,
        trigger_id: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        force: bool,
    },
    /// Record routine completion (`--quiet` or `--notify SUMMARY`).
    Finish(FinishArgs),
    /// Clear unread flag for a bot.
    MarkRead { name: String },
    /// Set unread flag for a bot.
    MarkUnread {
        name: String,
        #[arg(long, default_value = "")]
        summary: String,
    },
    /// Pause scheduled triggers for a bot.
    Pause { name: String },
    /// Resume scheduled triggers for a bot.
    Resume { name: String },
    /// Rotate Lead tab to a fresh session.
    Reset {
        name: String,
        #[arg(long)]
        if_idle: bool,
    },
    /// Persist sidebar order of bots.
    Reorder {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Generate systemd --user timers from bot TOMLs.
    SyncTimers {
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct FinishArgs {
    name: String,
    #[arg(long, conflicts_with = "notify", required_unless_present = "notify")]
    quiet: bool,
    #[arg(
        long,
        value_name = "SUMMARY",
        conflicts_with = "quiet",
        required_unless_present = "quiet"
    )]
    notify: Option<String>,
    #[arg(long)]
    trigger: Option<String>,
    #[arg(long)]
    report: Option<String>,
}

#[cfg(feature = "herdr")]
fn build_space_adapter() -> fleet_host_herdr::bot::HerdrBotSpaceAdapter {
    fleet_host_herdr::bot::HerdrBotSpaceAdapter::default()
}

#[cfg(not(feature = "herdr"))]
fn build_space_adapter() -> fleet_adapters::bot::UnavailableBotSpaceAdapter {
    fleet_adapters::bot::UnavailableBotSpaceAdapter
}

fn resolve_fleet_bin_for_systemd() -> String {
    if let Ok(explicit) = std::env::var("FLEET_BIN")
        && !explicit.trim().is_empty()
    {
        return explicit;
    }
    if let Ok(home) = std::env::var("HOME") {
        let local_bin = PathBuf::from(home.trim_end_matches('/')).join(".local/bin/fleet");
        return local_bin.display().to_string();
    }
    std::env::current_exe().map_or_else(|_| "fleet".to_owned(), |p| p.display().to_string())
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_bot(command: BotCommands) -> Result<()> {
    let store = FsBotStore::from_env();
    let spaces = build_space_adapter();
    let gates = ProcessGateRunner;
    let clock = SystemClock;
    let engine = BotEngine::new(&store, &spaces, &gates, &clock, 0);

    match command {
        BotCommands::Status { json, no_herdr: _ } => {
            let out = engine.status()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                for b in &out.bots {
                    let flag = if b.snapshot.unread { '*' } else { ' ' };
                    let space = b.snapshot.space_id.as_deref().unwrap_or("-");
                    let outcome = b.snapshot.last_outcome.map_or("-", BotOutcome::as_str);
                    println!(
                        "{flag} {:14} space={space:36} outcome={outcome:6} {}",
                        b.snapshot.name, b.snapshot.summary
                    );
                }
            }
            Ok(())
        }
        BotCommands::Get { name } => {
            let out = engine.get(&name)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        BotCommands::Save { payload } => {
            let _lock = store.lock_state()?;
            let out = engine.save(&payload)?;
            println!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        BotCommands::Open {
            name,
            focus,
            no_lead,
        } => {
            let _lock = store.lock_state()?;
            let out = engine.open(&name, focus, !no_lead)?;
            println!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        BotCommands::Trigger {
            name,
            trigger_id,
            dry_run,
            force,
        } => {
            let result = match engine.prepare_trigger(&name, &trigger_id, dry_run, force)? {
                TriggerGatePrep::ShortCircuit(res) => res,
                TriggerGatePrep::Ready {
                    cfg,
                    trigger,
                    verdict,
                } => {
                    let _lock = store.lock_state()?;
                    engine.apply_trigger(&cfg, &trigger, &verdict, dry_run, force)?
                }
            };
            match result {
                TriggerRunResult::SkippedPaused { bot } => {
                    println!("fleet bot trigger {bot}: paused");
                }
                TriggerRunResult::SkippedCooldown { bot, trigger_id } => {
                    println!("fleet bot trigger {bot}/{trigger_id}: held (cooldown)");
                }
                TriggerRunResult::SkippedAlreadyRunning { bot, trigger_id } => {
                    println!("fleet bot trigger {bot}/{trigger_id}: skipped (already running)");
                }
                TriggerRunResult::GateSilent { bot, trigger_id } => {
                    println!("fleet bot trigger {bot}/{trigger_id}: gate silent (exit 3)");
                }
                TriggerRunResult::GateFailed { summary, .. } => {
                    eprintln!("{summary}");
                    std::process::exit(1);
                }
                TriggerRunResult::GateUnchanged {
                    bot,
                    trigger_id,
                    fingerprint,
                } => {
                    println!(
                        "fleet bot trigger {bot}/{trigger_id}: gate unchanged (dedup {fingerprint})"
                    );
                }
                TriggerRunResult::DryRun {
                    bot,
                    trigger_id,
                    cwd,
                    prompt,
                } => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "bot": bot,
                            "trigger": trigger_id,
                            "cwd": cwd,
                            "prompt": prompt,
                        }))?
                    );
                }
                TriggerRunResult::QueuedIntoBusy {
                    bot,
                    trigger_id,
                    terminal,
                } => {
                    println!(
                        "fleet bot trigger {bot}/{trigger_id}: queued into ongoing thread {terminal}"
                    );
                }
                TriggerRunResult::Launched {
                    bot,
                    trigger_id,
                    space_id,
                    replaced_tabs,
                } => {
                    if replaced_tabs > 0 {
                        println!(
                            "fleet bot trigger {bot}/{trigger_id}: launched in space {space_id} (replaced {replaced_tabs} idle tab(s))"
                        );
                    } else {
                        println!(
                            "fleet bot trigger {bot}/{trigger_id}: launched in space {space_id}"
                        );
                    }
                }
            }
            Ok(())
        }
        BotCommands::Finish(args) => {
            let _lock = store.lock_state()?;
            let (outcome, summary) = match args.notify {
                Some(ref msg) => (BotOutcome::Notify, msg.as_str()),
                None => (BotOutcome::Quiet, ""),
            };
            let out = engine.finish(
                &args.name,
                outcome,
                summary,
                args.trigger.as_deref(),
                args.report.as_deref(),
            )?;
            if out.summary.is_empty() {
                println!("fleet bot finish {}: {}", out.name, out.outcome.as_str());
            } else {
                println!(
                    "fleet bot finish {}: {} ({})",
                    out.name,
                    out.outcome.as_str(),
                    out.summary
                );
            }
            Ok(())
        }
        BotCommands::MarkRead { name } => {
            let _lock = store.lock_state()?;
            engine.mark_unread(&name, false, None)?;
            println!("{name}: unread=false");
            Ok(())
        }
        BotCommands::MarkUnread { name, summary } => {
            let _lock = store.lock_state()?;
            engine.mark_unread(&name, true, Some(&summary))?;
            println!("{name}: unread=true");
            Ok(())
        }
        BotCommands::Pause { name } => {
            let _lock = store.lock_state()?;
            engine.set_paused(&name, true)?;
            println!("{name}: paused=true");
            Ok(())
        }
        BotCommands::Resume { name } => {
            let _lock = store.lock_state()?;
            engine.set_paused(&name, false)?;
            println!("{name}: paused=false");
            Ok(())
        }
        BotCommands::Reset { name, if_idle } => {
            let _lock = store.lock_state()?;
            let out = engine.reset(&name, if_idle)?;
            println!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        BotCommands::Reorder { names } => {
            let _lock = store.lock_state()?;
            let order = engine.reorder(&names)?;
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({ "order": order }))?
            );
            Ok(())
        }
        BotCommands::SyncTimers { apply } => {
            let configs = store.load_configs()?;
            let fleet_bin = resolve_fleet_bin_for_systemd();
            let units = render_systemd_units(&configs, &fleet_bin);
            if !apply {
                println!(
                    "Preview: {} timer units for {} bots:",
                    units.len(),
                    configs.len()
                );
                for u in &units {
                    println!("  - {}.timer", u.unit_name);
                }
                println!("Add --apply to write and enable systemd --user timers.");
                return Ok(());
            }
            let systemd_dir = store.systemd_root();
            for u in &units {
                FsBotStore::atomic_write(
                    &systemd_dir.join(format!("{}.service", u.unit_name)),
                    &u.service_body,
                )?;
                FsBotStore::atomic_write(
                    &systemd_dir.join(format!("{}.timer", u.unit_name)),
                    &u.timer_body,
                )?;
            }
            let reload = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status()
                .context("failed to invoke systemctl --user daemon-reload")?;
            if !reload.success() {
                bail!("systemctl --user daemon-reload exited with {reload}");
            }
            for u in &units {
                let timer_unit = format!("{}.timer", u.unit_name);
                let enable = Command::new("systemctl")
                    .args(["--user", "enable", "--now", &timer_unit])
                    .status()
                    .with_context(|| format!("failed to enable {timer_unit}"))?;
                if !enable.success() {
                    bail!("systemctl --user enable --now {timer_unit} exited with {enable}");
                }
            }
            println!("Installed and enabled {} timers.", units.len());
            Ok(())
        }
    }
}
