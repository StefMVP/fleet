#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use fleet_adapters::transport::{Transport, shell_quote};
use fleet_core::config::BackendConfig;
use fleet_core::gate::{GateConfig, GateEnvConfig};
use serde::Serialize;

use crate::commands;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct HostEnvReport {
    pub host: String,
    pub ok: bool,
    pub missing_tools: Vec<String>,
    pub missing_assets: Vec<String>,
    pub untrusted_mise: Vec<String>,
    pub missing_env: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EnvCheckReport {
    pub ok: bool,
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub hosts: Vec<HostEnvReport>,
}

#[derive(Debug, Clone)]
struct TargetHost {
    name: String,
    ssh: Option<String>,
}

fn resolve_repo_dir(repo: Option<&str>) -> Result<PathBuf> {
    let raw = match repo {
        Some(r) if !r.trim().is_empty() => PathBuf::from(r.trim()),
        _ => std::env::current_dir().context("resolve current directory")?,
    };
    Ok(std::fs::canonicalize(&raw).unwrap_or(raw))
}

fn load_env_config(repo_dir: &Path) -> Result<GateEnvConfig> {
    let checks_path = repo_dir.join("checks.toml");
    let raw = std::fs::read_to_string(&checks_path)
        .with_context(|| format!("read {}", checks_path.display()))?;
    let cfg =
        GateConfig::from_toml(&raw).with_context(|| format!("parse {}", checks_path.display()))?;
    Ok(cfg.env)
}

fn resolve_target_hosts(
    hosts_arg: Option<&str>,
    backends_cfg: &BTreeMap<String, BackendConfig>,
    default_remote_only: bool,
) -> Vec<TargetHost> {
    if let Some(raw) = hosts_arg
        && !raw.trim().is_empty()
    {
        return raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|name| {
                if let Some(b) = backends_cfg.get(name) {
                    TargetHost {
                        name: name.to_owned(),
                        ssh: b.ssh.clone(),
                    }
                } else if name == "local" || name == "localhost" {
                    TargetHost {
                        name: name.to_owned(),
                        ssh: None,
                    }
                } else {
                    TargetHost {
                        name: name.to_owned(),
                        ssh: Some(name.to_owned()),
                    }
                }
            })
            .collect();
    }

    if default_remote_only {
        let remotes: Vec<TargetHost> = backends_cfg
            .iter()
            .filter(|(_, b)| b.enabled && b.ssh.is_some())
            .map(|(name, b)| TargetHost {
                name: name.clone(),
                ssh: b.ssh.clone(),
            })
            .collect();
        if !remotes.is_empty() {
            return remotes;
        }
    }

    if let Some((name, _)) = backends_cfg
        .iter()
        .find(|(_, b)| b.enabled && b.ssh.is_none())
    {
        return vec![TargetHost {
            name: name.clone(),
            ssh: None,
        }];
    }
    vec![TargetHost {
        name: "local".to_owned(),
        ssh: None,
    }]
}

fn shell_remote_repo_candidate(root: &str, name_q: &str) -> Option<String> {
    let trimmed = root.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let rest_q = shell_quote(rest);
        Some(format!("\"$HOME/\"{rest_q}\"/{name_q}\""))
    } else if trimmed == "~" {
        Some(format!("\"$HOME/\"{name_q}"))
    } else {
        let root_q = shell_quote(trimmed);
        Some(format!("{root_q}\"/{name_q}\""))
    }
}

fn shell_preamble_lines(
    repo_dir: &Path,
    repo_name: &str,
    is_remote: bool,
    remote_repo_roots: &[String],
) -> Vec<String> {
    let mut path = String::from("PATH=\"");
    for dir in fleet_core::paths::HOME_TOOL_DIRS {
        path.push_str("$HOME/");
        path.push_str(dir);
        path.push(':');
    }
    path.push_str("$PATH\"");
    let mut lines = vec![path];
    let repo_q = shell_quote(&repo_dir.to_string_lossy());
    let name_q = shell_quote(repo_name);
    if is_remote {
        let candidates: Vec<String> = remote_repo_roots
            .iter()
            .filter_map(|root| shell_remote_repo_candidate(root, &name_q))
            .collect();
        if candidates.is_empty() {
            lines.push(format!("REPO_ROOT=\"${{REPO_ROOT:-{repo_q}}}\""));
        } else {
            let mut branch = String::new();
            for (idx, cand) in candidates.iter().enumerate() {
                if idx == 0 {
                    let _ = write!(branch, "if [ -d {cand} ]; then REPO_ROOT={cand}; ");
                } else {
                    let _ = write!(branch, "elif [ -d {cand} ]; then REPO_ROOT={cand}; ");
                }
            }
            let fallback = &candidates[0];
            let _ = write!(
                branch,
                "elif [ -d {repo_q} ]; then REPO_ROOT={repo_q}; else REPO_ROOT={fallback}; fi"
            );
            lines.push(branch);
        }
    } else {
        lines.push(format!("REPO_ROOT={repo_q}"));
    }
    lines
}

fn shell_resolve_path_expr(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/") {
        format!("\"$HOME/\"{}", shell_quote(rest))
    } else if Path::new(raw).is_absolute() {
        shell_quote(raw)
    } else {
        format!("\"$REPO_ROOT/\"{}", shell_quote(raw))
    }
}

fn has_declared_env_checks(env_cfg: &GateEnvConfig) -> bool {
    !env_cfg.tools.is_empty()
        || !env_cfg.assets.is_empty()
        || !env_cfg.mise_trust.is_empty()
        || !env_cfg.required_env.is_empty()
}

fn build_env_check_script(
    repo_dir: &Path,
    repo_name: &str,
    is_remote: bool,
    env_cfg: &GateEnvConfig,
    remote_repo_roots: &[String],
) -> String {
    let mut lines = shell_preamble_lines(repo_dir, repo_name, is_remote, remote_repo_roots);

    for tool in &env_cfg.tools {
        let t = tool.trim();
        if t.is_empty() {
            continue;
        }
        let t_q = shell_quote(t);
        lines.push(format!(
            "command -v {t_q} >/dev/null 2>&1 || printf 'MISSING_TOOL\\t%s\\n' {t_q}"
        ));
    }

    for asset in &env_cfg.assets {
        let raw = asset.path.trim();
        if raw.is_empty() {
            continue;
        }
        let raw_q = shell_quote(raw);
        let resolve_expr = shell_resolve_path_expr(raw);
        let mut checks = format!(
            "p={resolve_expr}; if [ ! -f \"$p\" ]; then printf 'MISSING_ASSET\\t%s (missing)\\n' {raw_q};"
        );
        if let Some(min_b) = asset.min_bytes {
            let _ = write!(
                checks,
                " elif [ \"$(wc -c < \"$p\" | tr -d ' ')\" -lt {min_b} ]; then \
                 printf 'MISSING_ASSET\\t%s (size %s < min_bytes {min_b})\\n' {raw_q} \"$(wc -c < \"$p\" | tr -d ' ')\";"
            );
        }
        if let Some(ref sha) = asset.sha256 {
            let sha_q = shell_quote(sha.trim());
            let _ = write!(
                checks,
                " elif [ \"$(sha256sum \"$p\" | awk '{{print $1}}')\" != {sha_q} ]; then \
                 printf 'MISSING_ASSET\\t%s (sha256 mismatch)\\n' {raw_q};"
            );
        }
        checks.push_str(" fi");
        lines.push(checks);
    }

    for mt in &env_cfg.mise_trust {
        let raw = mt.trim();
        if raw.is_empty() {
            continue;
        }
        let raw_q = shell_quote(raw);
        let resolve_expr = shell_resolve_path_expr(raw);
        lines.push(format!(
            "p={resolve_expr}; if [ -f \"$p\" ] && command -v mise >/dev/null 2>&1; then \
             if mise -C \"$(dirname \"$p\")\" trust --show 2>/dev/null | grep -F \"$(basename \"$p\")\" | grep -qi untrusted; then \
             printf 'UNTRUSTED_MISE\\t%s\\n' {raw_q}; fi; fi"
        ));
    }

    for var in &env_cfg.required_env {
        let v = var.trim();
        if v.is_empty() || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let v_q = shell_quote(v);
        lines.push(format!(
            "[ -n \"${{{v}:-}}\" ] || printf 'MISSING_ENV\\t%s\\n' {v_q}"
        ));
    }

    lines.join("; ")
}

fn parse_env_check_output(host: &str, stdout: &str) -> HostEnvReport {
    let mut missing_tools = Vec::new();
    let mut missing_assets = Vec::new();
    let mut untrusted_mise = Vec::new();
    let mut missing_env = Vec::new();

    for line in stdout.lines() {
        let Some((tag, value)) = line.split_once('\t') else {
            continue;
        };
        let val = value.trim().to_owned();
        if val.is_empty() {
            continue;
        }
        match tag {
            "MISSING_TOOL" => missing_tools.push(val),
            "MISSING_ASSET" => missing_assets.push(val),
            "UNTRUSTED_MISE" => untrusted_mise.push(val),
            "MISSING_ENV" => missing_env.push(val),
            _ => {}
        }
    }
    let ok = missing_tools.is_empty()
        && missing_assets.is_empty()
        && untrusted_mise.is_empty()
        && missing_env.is_empty();
    HostEnvReport {
        host: host.to_owned(),
        ok,
        missing_tools,
        missing_assets,
        untrusted_mise,
        missing_env,
        error: None,
    }
}

fn check_single_host(
    target: &TargetHost,
    repo_dir: &Path,
    repo_name: &str,
    env_cfg: &GateEnvConfig,
    remote_repo_roots: &[String],
    control_dir: &Path,
) -> HostEnvReport {
    let script = build_env_check_script(
        repo_dir,
        repo_name,
        target.ssh.is_some(),
        env_cfg,
        remote_repo_roots,
    );
    let transport = match &target.ssh {
        Some(ssh_host) => Transport::Ssh {
            host: ssh_host.clone(),
            control_dir: control_dir.to_path_buf(),
            extra_opts: Vec::new(),
        },
        None => Transport::Local,
    };
    match transport.run(&["sh", "-c", &script], None, None, Duration::from_secs(10)) {
        Ok(out) if out.code == 0 => parse_env_check_output(&target.name, &out.stdout),
        Ok(out) => HostEnvReport {
            host: target.name.clone(),
            ok: false,
            missing_tools: Vec::new(),
            missing_assets: Vec::new(),
            untrusted_mise: Vec::new(),
            missing_env: Vec::new(),
            error: Some(format!("probe exited {}: {}", out.code, out.stderr.trim())),
        },
        Err(err) => HostEnvReport {
            host: target.name.clone(),
            ok: false,
            missing_tools: Vec::new(),
            missing_assets: Vec::new(),
            untrusted_mise: Vec::new(),
            missing_env: Vec::new(),
            error: Some(err.to_string()),
        },
    }
}

fn check_hosts_parallel(
    targets: &[TargetHost],
    repo_dir: &Path,
    repo_name: &str,
    env_cfg: &GateEnvConfig,
    remote_repo_roots: &[String],
    control_dir: &Path,
) -> EnvCheckReport {
    let reports: Vec<HostEnvReport> = std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|target| {
                scope.spawn(move || {
                    check_single_host(
                        target,
                        repo_dir,
                        repo_name,
                        env_cfg,
                        remote_repo_roots,
                        control_dir,
                    )
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let ok = reports.iter().all(|r| r.ok);
    let warning = if has_declared_env_checks(env_cfg) {
        None
    } else {
        Some(format!(
            "no [env] checks declared in {}/checks.toml",
            repo_dir.display()
        ))
    };
    EnvCheckReport {
        ok,
        repo: repo_dir.display().to_string(),
        warning,
        hosts: reports,
    }
}

fn print_env_report(report: &EnvCheckReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    if let Some(ref warn) = report.warning {
        eprintln!("WARN: {warn}");
    }
    for h in &report.hosts {
        if h.ok {
            println!("PASS {}", h.host);
            continue;
        }
        println!("FAIL {}", h.host);
        if let Some(ref err) = h.error {
            println!("  error: {err}");
        }
        for t in &h.missing_tools {
            println!("  missing tool: {t}");
        }
        for a in &h.missing_assets {
            println!("  missing asset: {a}");
        }
        for m in &h.untrusted_mise {
            println!("  untrusted mise: {m}");
        }
        for e in &h.missing_env {
            println!("  missing env: {e}");
        }
    }
    if !report.ok {
        eprintln!("run: fleet env sync");
    }
    Ok(())
}

pub(crate) fn cmd_env_check(repo: Option<&str>, hosts: Option<&str>, json: bool) -> Result<()> {
    let repo_dir = resolve_repo_dir(repo)?;
    let repo_name = repo_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let env_cfg = load_env_config(&repo_dir)?;
    let cfg = commands::load_config_or_default();
    let backends_cfg = commands::configured_backends_or_local(&cfg);
    let targets = resolve_target_hosts(hosts, &backends_cfg, false);
    let control_dir = commands::ssh_control_dir();

    let report = check_hosts_parallel(
        &targets,
        &repo_dir,
        repo_name,
        &env_cfg,
        &cfg.throughput.remote_repo_roots,
        &control_dir,
    );
    print_env_report(&report, json)?;
    if !report.ok {
        bail!("environment check failed");
    }
    Ok(())
}

fn expand_local_asset_path(repo_dir: &Path, raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { repo_dir.join(p) }
}

fn sync_host_assets_and_mise(
    target: &TargetHost,
    repo_dir: &Path,
    repo_name: &str,
    env_cfg: &GateEnvConfig,
    remote_repo_roots: &[String],
    control_dir: &Path,
) -> Result<()> {
    if let Some(ref ssh_host) = target.ssh {
        let _ = std::fs::create_dir_all(control_dir);
        let control_path = control_dir.join("%C");
        let ssh_cmd = format!(
            "ssh -o BatchMode=yes -o ConnectTimeout=5 -o ControlMaster=auto -o ControlPersist=300 -o ControlPath={}",
            control_path.display()
        );
        for asset in &env_cfg.assets {
            let raw = asset.path.trim();
            if raw.is_empty() {
                continue;
            }
            let src = expand_local_asset_path(repo_dir, raw);
            if !src.is_file() {
                bail!(
                    "cannot sync missing local asset {} (from {})",
                    raw,
                    src.display()
                );
            }
            let remote_rel = if let Some(rest) = raw.strip_prefix("~/") {
                rest.to_owned()
            } else if Path::new(raw).is_absolute() {
                raw.to_owned()
            } else if let Some(first_root) = remote_repo_roots
                .iter()
                .map(|r| r.trim().trim_end_matches('/'))
                .find(|r| !r.is_empty())
            {
                let base = first_root.strip_prefix("~/").unwrap_or(first_root);
                format!("{base}/{repo_name}/{raw}")
            } else {
                repo_dir.join(raw).to_string_lossy().into_owned()
            };
            let dest = format!("{ssh_host}:{remote_rel}");
            let out = Command::new("rsync")
                .args(["-az", "--mkpath", "-e", &ssh_cmd])
                .arg(&src)
                .arg(&dest)
                .output()
                .with_context(|| format!("rsync {} -> {dest}", src.display()))?;
            if !out.status.success() {
                bail!(
                    "rsync {} -> {dest} failed: {}",
                    src.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }
    }

    if !env_cfg.mise_trust.is_empty() {
        let transport = match &target.ssh {
            Some(ssh_host) => Transport::Ssh {
                host: ssh_host.clone(),
                control_dir: control_dir.to_path_buf(),
                extra_opts: Vec::new(),
            },
            None => Transport::Local,
        };
        let mut trust_cmds =
            shell_preamble_lines(repo_dir, repo_name, target.ssh.is_some(), remote_repo_roots);
        for mt in &env_cfg.mise_trust {
            let raw = mt.trim();
            if raw.is_empty() {
                continue;
            }
            let resolve_expr = shell_resolve_path_expr(raw);
            trust_cmds.push(format!(
                "p={resolve_expr}; if [ -f \"$p\" ] && command -v mise >/dev/null 2>&1; then mise trust \"$p\" >/dev/null 2>&1 || true; fi"
            ));
        }
        let script = trust_cmds.join("; ");
        let _ = transport.run(&["sh", "-c", &script], None, None, Duration::from_secs(15));
    }
    Ok(())
}

pub(crate) fn cmd_env_sync(repo: Option<&str>, hosts: Option<&str>, json: bool) -> Result<()> {
    let repo_dir = resolve_repo_dir(repo)?;
    let repo_name = repo_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let env_cfg = load_env_config(&repo_dir)?;
    let cfg = commands::load_config_or_default();
    let backends_cfg = commands::configured_backends_or_local(&cfg);
    let targets = resolve_target_hosts(hosts, &backends_cfg, true);
    let control_dir = commands::ssh_control_dir();

    for target in &targets {
        sync_host_assets_and_mise(
            target,
            &repo_dir,
            repo_name,
            &env_cfg,
            &cfg.throughput.remote_repo_roots,
            &control_dir,
        )?;
    }

    let report = check_hosts_parallel(
        &targets,
        &repo_dir,
        repo_name,
        &env_cfg,
        &cfg.throughput.remote_repo_roots,
        &control_dir,
    );
    print_env_report(&report, json)?;
    if !report.ok {
        bail!("environment sync completed but check still reports missing items");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleet_core::gate::EnvAssetSpec;

    #[test]
    fn local_env_check_catches_missing_tool_and_asset_and_passes_when_present() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo_dir = dir.path();
        let asset_rel = "data/sample.bin";
        let env_cfg = GateEnvConfig {
            tools: vec![
                "sh".to_owned(),
                "definitely_nonexistent_tool_xyz_999".to_owned(),
            ],
            assets: vec![EnvAssetSpec {
                path: asset_rel.to_owned(),
                min_bytes: Some(16),
                sha256: None,
                sync_from: Some("lab".to_owned()),
            }],
            mise_trust: Vec::new(),
            worktree_links: Vec::new(),
            required_env: vec!["FLEET_NONEXISTENT_TEST_ENV_999".to_owned()],
        };
        let target = TargetHost {
            name: "local".to_owned(),
            ssh: None,
        };
        let before = check_single_host(&target, repo_dir, "demo", &env_cfg, &[], repo_dir);
        assert!(!before.ok);
        assert_eq!(
            before.missing_tools,
            vec!["definitely_nonexistent_tool_xyz_999"]
        );
        assert_eq!(before.missing_assets.len(), 1);
        assert!(before.missing_assets[0].contains("missing"));
        assert_eq!(before.missing_env, vec!["FLEET_NONEXISTENT_TEST_ENV_999"]);

        // Now create the asset and verify clean config passes.
        std::fs::create_dir_all(repo_dir.join("data"))?;
        std::fs::write(repo_dir.join(asset_rel), b"0123456789abcdef0123456789")?;
        let clean_cfg = GateEnvConfig {
            tools: vec!["sh".to_owned()],
            assets: vec![EnvAssetSpec {
                path: asset_rel.to_owned(),
                min_bytes: Some(16),
                sha256: None,
                sync_from: Some("local".to_owned()),
            }],
            mise_trust: Vec::new(),
            worktree_links: Vec::new(),
            required_env: vec!["PATH".to_owned()],
        };
        let after = check_single_host(&target, repo_dir, "demo", &clean_cfg, &[], repo_dir);
        assert!(after.ok, "expected clean check to pass, got {after:?}");
        Ok(())
    }
}
