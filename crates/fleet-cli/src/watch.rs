#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fleet_adapters::clock::{Clock, SystemClock};
use fleet_core::watch::{WatchKind, WatchLimits, WatchRecord};
use fleet_dispatch::watch::{SystemWatchProbe, WAIT_LABEL_KEY, WatchEngine};
use fleet_store::FleetStore;

use crate::commands;

/// Resolves `--repo` for `land` watches to an absolute directory containing `.land/config.json`
/// so `fleet serve` (running from `$HOME`) never fails on relative `"."` or omitted repo paths.
pub(crate) fn resolve_land_watch_repo(raw_repo: Option<&str>, cwd: &Path) -> Result<String> {
    let candidate = match raw_repo.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let expanded = fleet_core::paths::expand_tilde(raw);
            if expanded.is_relative() {
                cwd.join(expanded)
            } else {
                expanded
            }
        }
        None => cwd.to_path_buf(),
    };
    let canonical = std::fs::canonicalize(&candidate).with_context(|| {
        format!(
            "land watch repo path does not exist: {}",
            candidate.display()
        )
    })?;
    let mut cur: Option<&Path> = Some(canonical.as_path());
    while let Some(dir) = cur {
        if dir.join(".land").join("config.json").is_file() {
            return Ok(dir.to_string_lossy().into_owned());
        }
        cur = dir.parent();
    }
    anyhow::bail!(
        "no .land/config.json found at or above {}; pass --repo <ABS_REPO_PATH>",
        canonical.display()
    );
}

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

    let resolved_repo = match kind {
        WatchKind::Land => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            Some(resolve_land_watch_repo(opts.repo.as_deref(), &cwd)?)
        }
        WatchKind::GhRun | WatchKind::Job => opts.repo,
    };

    let watch = WatchRecord::new(
        id,
        kind,
        opts.target,
        resolved_repo,
        session_id,
        limits,
        now_ms,
    )?;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_land_watch_repo_resolves_relative_and_nested_paths_and_rejects_unconfigured()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo_root = dir.path().join("repo");
        let nested = repo_root.join("crates/sub");
        std::fs::create_dir_all(repo_root.join(".land"))?;
        std::fs::write(repo_root.join(".land/config.json"), "{}")?;
        std::fs::create_dir_all(&nested)?;

        let expected = std::fs::canonicalize(&repo_root)?
            .to_string_lossy()
            .into_owned();
        assert_eq!(resolve_land_watch_repo(Some("."), &repo_root)?, expected);
        assert_eq!(resolve_land_watch_repo(None, &nested)?, expected);
        assert_eq!(
            resolve_land_watch_repo(Some("crates/sub"), &repo_root)?,
            expected
        );

        let no_land = dir.path().join("plain");
        std::fs::create_dir_all(&no_land)?;
        assert!(resolve_land_watch_repo(Some("."), &no_land).is_err());
        Ok(())
    }
}
