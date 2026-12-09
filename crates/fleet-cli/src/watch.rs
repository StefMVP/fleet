#![allow(clippy::print_stdout, clippy::print_stderr)]

use anyhow::{Context, Result};
use fleet_adapters::clock::{Clock, SystemClock};
use fleet_core::watch::{WatchKind, WatchLimits, WatchRecord};
use fleet_dispatch::watch::{SystemWatchProbe, WAIT_LABEL_KEY, WatchEngine};
use fleet_store::FleetStore;

use crate::commands;

pub(crate) struct WatchAddOpts {
    pub(crate) id: Option<String>,
    pub(crate) kind: String,
    pub(crate) target: String,
    pub(crate) repo: Option<String>,
    pub(crate) session: Option<String>,
    pub(crate) stall_secs: Option<u64>,
    pub(crate) expire_secs: Option<u64>,
    pub(crate) json: bool,
}

pub(crate) fn cmd_watch_add(opts: WatchAddOpts) -> Result<()> {
    let kind: WatchKind = opts.kind.parse()?;
    let session_id = opts
        .session
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("HC_TERMINAL_ID")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .context("missing --session (and $HC_TERMINAL_ID is not set)")?;

    let defaults = WatchLimits::for_kind(kind);
    let limits = WatchLimits {
        stall_after_secs: opts.stall_secs.unwrap_or(defaults.stall_after_secs),
        expire_after_secs: opts.expire_secs.unwrap_or(defaults.expire_after_secs),
    };
    let now_ms = SystemClock.now_ms();
    let id = opts
        .id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("w-{}-{}-{}", kind.as_str(), now_ms, std::process::id()));

    let watch = WatchRecord::new(id, kind, opts.target, opts.repo, session_id, limits, now_ms)?;

    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let mut store = FleetStore::open(&commands::default_db_path())?;
    let engine = WatchEngine::new(&SystemWatchProbe, host.as_ref(), &SystemClock);
    let outcome = engine.register(&mut store, watch)?;

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "watch": outcome.watch,
                "label": format!("{WAIT_LABEL_KEY}={}", outcome.watch.wait_label_value()),
                "label_applied": outcome.label_applied,
                "host": host.name(),
            }))?
        );
    } else {
        println!(
            "WATCH {} kind={} target={} repo={} session={} stall={}s expire={}s label={}={} applied={}",
            outcome.watch.id,
            outcome.watch.kind,
            outcome.watch.target,
            outcome.watch.repo.as_deref().unwrap_or("-"),
            outcome.watch.session_id,
            outcome.watch.stall_after_secs,
            outcome.watch.expire_after_secs,
            WAIT_LABEL_KEY,
            outcome.watch.wait_label_value(),
            outcome.label_applied,
        );
    }
    Ok(())
}

pub(crate) fn cmd_watch_ls(all: bool, json: bool) -> Result<()> {
    let store = FleetStore::open(&commands::default_db_path())?;
    let watches = store.list_watches(!all)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&watches)?);
    } else if watches.is_empty() {
        println!(
            "{}",
            if all {
                "No watches recorded."
            } else {
                "No open watches."
            }
        );
    } else {
        for w in &watches {
            println!(
                "{}\t{}\t{}:{}\tsession={}\trepo={}\tnotice={}\tdetail={}",
                w.id,
                w.state,
                w.kind,
                w.target,
                w.session_id,
                w.repo.as_deref().unwrap_or("-"),
                w.notice,
                w.detail.as_deref().unwrap_or("-"),
            );
        }
    }
    Ok(())
}

pub(crate) fn cmd_watch_cancel(id: &str, json: bool) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let mut store = FleetStore::open(&commands::default_db_path())?;
    let mut engine = WatchEngine::new(&SystemWatchProbe, host.as_ref(), &SystemClock);
    let updated = engine.cancel(&mut store, id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&updated)?);
    } else {
        println!(
            "CANCELLED {} ({}:{}) session={}",
            updated.id, updated.kind, updated.target, updated.session_id
        );
    }
    Ok(())
}
