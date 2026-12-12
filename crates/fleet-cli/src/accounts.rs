//! `fleet accounts`: list worker accounts and turn one on or off.
//!
//! `[workers.accounts.<name>] enabled` in `fleet.toml` is the one switch for an account.
//! Dispatch, `fleet clients`, Herdr menus and usage panels read it. This command edits only
//! that line, keeps every comment, and writes through a symlinked config to its real file.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fleet_core::config::FleetConfig;

use crate::commands;

pub(crate) fn cmd_list(json: bool) -> Result<()> {
    let path = commands::default_config_path();
    let cfg = read_config(&path)?;
    if json {
        let rows: Vec<serde_json::Value> = cfg
            .workers
            .accounts
            .iter()
            .map(|(name, acct)| {
                serde_json::json!({
                    "name": name,
                    "client": acct.client.client_id(),
                    "enabled": acct.enabled,
                    "billing": acct.billing_or_default(),
                    "home": acct.home,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if cfg.workers.accounts.is_empty() {
        println!("No accounts in {}", path.display());
        return Ok(());
    }
    for (name, acct) in &cfg.workers.accounts {
        let state = if acct.enabled { "on" } else { "off" };
        let billing = serde_json::to_value(acct.billing_or_default())?;
        let billing = billing.as_str().unwrap_or("-").to_owned();
        println!(
            "{name:<12} {state:<4} {client:<9} {billing:<13} {home}",
            client = acct.client.client_id(),
            home = acct.home,
        );
    }
    println!("Change: fleet accounts enable|disable NAME");
    Ok(())
}

pub(crate) fn cmd_set(name: &str, enabled: bool) -> Result<()> {
    let path = commands::default_config_path();
    let real =
        std::fs::canonicalize(&path).with_context(|| format!("cannot find {}", path.display()))?;
    let raw = std::fs::read_to_string(&real)
        .with_context(|| format!("cannot read {}", real.display()))?;
    let state = if enabled { "on" } else { "off" };
    match set_account_enabled(&raw, name, enabled)? {
        None => println!("{name} is already {state} ({})", real.display()),
        Some(updated) => {
            write_in_place(&real, &updated)?;
            println!("{name} is now {state} ({})", real.display());
        }
    }
    let cfg = FleetConfig::from_toml(&std::fs::read_to_string(&real)?)?;
    if let Some(acct) = cfg.workers.accounts.get(name) {
        let client = acct.client.client_id();
        let client_state = if cfg.workers.client_enabled(client) {
            "on"
        } else {
            "off"
        };
        println!("{client} client is {client_state}");
    }
    Ok(())
}

fn read_config(path: &Path) -> Result<FleetConfig> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    FleetConfig::from_toml(&raw).with_context(|| format!("cannot parse {}", path.display()))
}

/// Return `raw` with account `name` turned on or off, or `None` when it already is.
///
/// On: remove the `enabled` line (the default is on). Off: put `enabled = false` under the
/// table header. The result must parse to the same config with only that flag changed.
fn set_account_enabled(raw: &str, name: &str, enabled: bool) -> Result<Option<String>> {
    let before = FleetConfig::from_toml(raw)?;
    let Some(acct) = before.workers.accounts.get(name) else {
        let known: Vec<&str> = before.workers.accounts.keys().map(String::as_str).collect();
        bail!("no account {name:?}; accounts: {}", known.join(", "));
    };
    if acct.enabled == enabled {
        return Ok(None);
    }

    let lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let headers = [
        format!("[workers.accounts.{name}]"),
        format!("[workers.accounts.\"{name}\"]"),
    ];
    let Some(start) = lines
        .iter()
        .position(|line| headers.iter().any(|h| h == strip_comment(line)))
    else {
        bail!("no [workers.accounts.{name}] table header; edit the file by hand");
    };
    let end = lines[start + 1..]
        .iter()
        .position(|line| strip_comment(line).starts_with('['))
        .map_or(lines.len(), |offset| start + 1 + offset);

    let mut out = String::with_capacity(raw.len() + 16);
    for (index, line) in lines.iter().enumerate() {
        if index > start && index < end && is_enabled_key(line) {
            continue;
        }
        out.push_str(line);
        if index == start && !enabled {
            if !line.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("enabled = false\n");
        }
    }

    let mut expected = before;
    if let Some(acct) = expected.workers.accounts.get_mut(name) {
        acct.enabled = enabled;
    }
    if FleetConfig::from_toml(&out)? != expected {
        bail!(
            "edit of [workers.accounts.{name}] changed more than `enabled`; edit the file by hand"
        );
    }
    Ok(Some(out))
}

fn strip_comment(line: &str) -> &str {
    line.split('#').next().unwrap_or("").trim()
}

fn is_enabled_key(line: &str) -> bool {
    strip_comment(line)
        .split_once('=')
        .is_some_and(|(key, _)| key.trim() == "enabled")
}

fn write_in_place(real: &Path, contents: &str) -> Result<()> {
    let mut tmp = PathBuf::from(real);
    tmp.set_file_name(format!(
        ".{}.fleet-accounts.{}",
        real.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("fleet.toml"),
        std::process::id()
    ));
    std::fs::write(&tmp, contents).with_context(|| format!("cannot write {}", tmp.display()))?;
    let result = std::fs::metadata(real)
        .and_then(|meta| std::fs::set_permissions(&tmp, meta.permissions()))
        .and_then(|()| std::fs::rename(&tmp, real));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("cannot replace {}", real.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: &str = r#"# site config
[workers]
fallback_clients = ["claude", "codex"]

[workers.accounts.codex1]
enabled = false   # subscription cancelled
client = "codex"
billing = "subscription"
home = "~/.codex"

[workers.accounts.codex2]
client = "codex"
billing = "subscription"
home = "~/.codex-second"

[workers.accounts.codex-api]
# explicit only
client = "codex"
billing = "api-key"
home = "~/.codex-api"
"#;

    fn account(raw: &str, name: &str) -> Result<bool> {
        let cfg = FleetConfig::from_toml(raw)?;
        Ok(cfg.workers.accounts.get(name).is_some_and(|a| a.enabled))
    }

    #[test]
    fn enable_removes_only_the_enabled_line() -> Result<()> {
        let out = set_account_enabled(RAW, "codex1", true)?.context("expected a change")?;
        assert!(account(&out, "codex1")?);
        assert_eq!(
            out,
            RAW.replace("enabled = false   # subscription cancelled\n", "")
        );
        Ok(())
    }

    #[test]
    fn disable_adds_the_line_under_the_header_and_keeps_comments() -> Result<()> {
        let out = set_account_enabled(RAW, "codex2", false)?.context("expected a change")?;
        assert!(!account(&out, "codex2")?);
        assert!(account(&out, "codex-api")?);
        assert!(out.contains("[workers.accounts.codex2]\nenabled = false\nclient = \"codex\""));
        assert!(out.contains("# explicit only") && out.contains("# site config"));
        Ok(())
    }

    #[test]
    fn round_trip_restores_the_file() -> Result<()> {
        let off = set_account_enabled(RAW, "codex2", false)?.context("expected a change")?;
        let on = set_account_enabled(&off, "codex2", true)?.context("expected a change")?;
        assert_eq!(on, RAW);
        Ok(())
    }

    #[test]
    fn no_change_when_already_in_that_state() -> Result<()> {
        assert!(set_account_enabled(RAW, "codex2", true)?.is_none());
        assert!(set_account_enabled(RAW, "codex1", false)?.is_none());
        Ok(())
    }

    #[test]
    fn unknown_account_names_the_known_ones() {
        let err = set_account_enabled(RAW, "codex3", true)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("accounts: codex-api, codex1, codex2"), "{err}");
    }

    #[test]
    fn last_table_without_trailing_newline() -> Result<()> {
        let raw = "[workers.accounts.solo]\nhome = \"~/.codex\"";
        let out = set_account_enabled(raw, "solo", false)?.context("expected a change")?;
        assert!(!account(&out, "solo")?);
        Ok(())
    }

    #[test]
    fn writes_through_a_symlink_to_the_real_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let real = dir.path().join("real.toml");
        let link = dir.path().join("fleet.toml");
        std::fs::write(&real, RAW)?;
        std::os::unix::fs::symlink(&real, &link)?;
        let target = std::fs::canonicalize(&link)?;
        let out = set_account_enabled(RAW, "codex2", false)?.context("expected a change")?;
        write_in_place(&target, &out)?;
        assert!(std::fs::symlink_metadata(&link)?.file_type().is_symlink());
        assert!(!account(&std::fs::read_to_string(&link)?, "codex2")?);
        Ok(())
    }
}
