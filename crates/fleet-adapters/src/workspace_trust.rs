use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use fleet_core::config::WorkspaceTrustStrategy;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkspaceTrustError {
    #[error("working directory does not exist: {0}")]
    MissingDirectory(PathBuf),
    #[error("invalid workspace trust config at {path}: {reason}")]
    InvalidConfig { path: PathBuf, reason: String },
    #[error("failed to persist workspace trust in {path}: {reason}")]
    Io { path: PathBuf, reason: String },
    #[error("workspace trust verification failed after writing {path} for {target}")]
    VerifyFailed { path: PathBuf, target: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustEnv {
    pub home: PathBuf,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
}

impl TrustEnv {
    pub fn from_env() -> Self {
        let home = std::env::var("HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        let claude_config_dir = std::env::var("CLAUDE_CONFIG_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);
        let codex_home = std::env::var("CODEX_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);
        Self {
            home,
            claude_config_dir,
            codex_home,
        }
    }

    pub fn claude_config_path(&self) -> PathBuf {
        self.claude_config_dir.as_ref().map_or_else(
            || self.home.join(".claude.json"),
            |d| d.join(".claude.json"),
        )
    }

    pub fn codex_config_path(&self) -> PathBuf {
        self.codex_home
            .as_ref()
            .map_or_else(|| self.home.join(".codex"), Clone::clone)
            .join("config.toml")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum TrustPreparation {
    NotRequired,
    LaunchFlag,
    AlreadyTrusted {
        config_path: PathBuf,
        paths: Vec<PathBuf>,
    },
    Recorded {
        config_path: PathBuf,
        paths: Vec<PathBuf>,
    },
}

/// Resolves every directory path a client may check for workspace trust:
/// always the canonical `cwd`, plus the canonical main repository root when `cwd`
/// is a linked Git worktree (since Claude Code 2.1.x resolves trust at the git common root too).
pub fn resolve_trust_targets(cwd: &Path) -> Result<Vec<PathBuf>, WorkspaceTrustError> {
    if !cwd.is_dir() {
        return Err(WorkspaceTrustError::MissingDirectory(cwd.to_path_buf()));
    }
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut targets = vec![canon_cwd.clone()];

    if let Some(main_root) = git_common_repo_root(&canon_cwd)
        && main_root != canon_cwd
    {
        targets.push(main_root);
    }
    Ok(targets)
}

fn git_common_repo_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args([
            "-C",
            &cwd.to_string_lossy(),
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if raw.is_empty() {
        return None;
    }
    let common_dir = PathBuf::from(raw);
    let root = if common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        common_dir.parent()?.to_path_buf()
    } else {
        return None;
    };
    Some(fs::canonicalize(&root).unwrap_or(root))
}

/// Records and read-back verifies workspace trust for `strategy` before launching an agent
/// so unattended spawns never stall on an interactive folder-trust dialog (where the default
/// option is `No, exit`).
pub fn prepare_workspace_trust(
    strategy: WorkspaceTrustStrategy,
    cwd: &Path,
    env: &TrustEnv,
) -> Result<TrustPreparation, WorkspaceTrustError> {
    match strategy {
        WorkspaceTrustStrategy::None => Ok(TrustPreparation::NotRequired),
        WorkspaceTrustStrategy::LaunchFlag => Ok(TrustPreparation::LaunchFlag),
        WorkspaceTrustStrategy::ClaudeJson => {
            let targets = resolve_trust_targets(cwd)?;
            prepare_claude_json_trust(&env.claude_config_path(), &targets)
        }
        WorkspaceTrustStrategy::CodexToml => {
            let targets = resolve_trust_targets(cwd)?;
            prepare_codex_toml_trust(&env.codex_config_path(), &targets)
        }
    }
}

fn lock_config_file(config_path: &Path) -> Result<File, WorkspaceTrustError> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).map_err(|e| WorkspaceTrustError::Io {
            path: parent.to_path_buf(),
            reason: e.to_string(),
        })?;
    }
    let lock_name = format!(
        "{}.trust-lock",
        config_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config")
    );
    let lock_path = config_path.with_file_name(lock_name);
    let lock_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .map_err(|e| WorkspaceTrustError::Io {
            path: lock_path.clone(),
            reason: e.to_string(),
        })?;
    lock_file.lock().map_err(|e| WorkspaceTrustError::Io {
        path: lock_path,
        reason: e.to_string(),
    })?;
    Ok(lock_file)
}

fn write_atomic_private(config_path: &Path, contents: &[u8]) -> Result<(), WorkspaceTrustError> {
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| WorkspaceTrustError::Io {
        path: parent.to_path_buf(),
        reason: e.to_string(),
    })?;
    let base_name = config_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let pid = std::process::id();
    let mut staged_path = None;
    for attempt in 0_u32..32 {
        let candidate = parent.join(format!(".{base_name}.trust-tmp-{pid}-{attempt}"));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode =
                        fs::metadata(config_path).map_or(0o600, |m| m.permissions().mode() & 0o777);
                    let _ = f.set_permissions(fs::Permissions::from_mode(mode));
                }
                let write_res = f.write_all(contents).and_then(|()| f.sync_all());
                if let Err(err) = write_res {
                    let _ = fs::remove_file(&candidate);
                    return Err(WorkspaceTrustError::Io {
                        path: candidate,
                        reason: err.to_string(),
                    });
                }
                staged_path = Some(candidate);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(WorkspaceTrustError::Io {
                    path: candidate,
                    reason: err.to_string(),
                });
            }
        }
    }
    let Some(staged) = staged_path else {
        return Err(WorkspaceTrustError::Io {
            path: config_path.to_path_buf(),
            reason: "could not allocate unique temp file for atomic trust write".to_owned(),
        });
    };
    if let Err(err) = fs::rename(&staged, config_path) {
        let _ = fs::remove_file(&staged);
        return Err(WorkspaceTrustError::Io {
            path: config_path.to_path_buf(),
            reason: err.to_string(),
        });
    }
    Ok(())
}

fn claude_projects_all_trusted(data: &serde_json::Value, targets: &[PathBuf]) -> bool {
    let Some(projects) = data.get("projects").and_then(serde_json::Value::as_object) else {
        return false;
    };
    targets.iter().all(|target| {
        let key = target.to_string_lossy();
        projects
            .get(key.as_ref())
            .and_then(|entry| entry.get("hasTrustDialogAccepted"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    })
}

fn prepare_claude_json_trust(
    config_path: &Path,
    targets: &[PathBuf],
) -> Result<TrustPreparation, WorkspaceTrustError> {
    let resolved_path = if config_path.is_symlink() {
        fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf())
    } else {
        config_path.to_path_buf()
    };
    let _lock = lock_config_file(&resolved_path)?;

    let mut data: serde_json::Value = if resolved_path.exists() {
        let raw = fs::read_to_string(&resolved_path).map_err(|e| WorkspaceTrustError::Io {
            path: resolved_path.clone(),
            reason: e.to_string(),
        })?;
        if raw.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&raw).map_err(|e| WorkspaceTrustError::InvalidConfig {
                path: resolved_path.clone(),
                reason: e.to_string(),
            })?
        }
    } else {
        serde_json::json!({})
    };

    if !data.is_object() {
        return Err(WorkspaceTrustError::InvalidConfig {
            path: resolved_path,
            reason: "root JSON value must be an object".to_owned(),
        });
    }

    if claude_projects_all_trusted(&data, targets) {
        return Ok(TrustPreparation::AlreadyTrusted {
            config_path: resolved_path,
            paths: targets.to_vec(),
        });
    }

    let Some(root_obj) = data.as_object_mut() else {
        return Err(WorkspaceTrustError::InvalidConfig {
            path: resolved_path,
            reason: "root JSON value must be an object".to_owned(),
        });
    };
    let projects_val = root_obj
        .entry("projects".to_owned())
        .or_insert_with(|| serde_json::json!({}));
    let Some(projects_obj) = projects_val.as_object_mut() else {
        return Err(WorkspaceTrustError::InvalidConfig {
            path: resolved_path,
            reason: "'projects' field must be a JSON object".to_owned(),
        });
    };

    for target in targets {
        let key = target.to_string_lossy().into_owned();
        let entry_val = projects_obj
            .entry(key)
            .or_insert_with(|| serde_json::json!({}));
        if !entry_val.is_object() {
            *entry_val = serde_json::json!({});
        }
        if let Some(entry_obj) = entry_val.as_object_mut() {
            entry_obj.insert(
                "hasTrustDialogAccepted".to_owned(),
                serde_json::Value::Bool(true),
            );
        }
    }

    let serialized = serde_json::to_string_pretty(&data).map_err(|e| WorkspaceTrustError::Io {
        path: resolved_path.clone(),
        reason: e.to_string(),
    })?;
    write_atomic_private(&resolved_path, format!("{serialized}\n").as_bytes())?;

    // Mandatory read-back verification so a failed or partial write can never launch an untrusted worker.
    let reread = fs::read_to_string(&resolved_path).map_err(|e| WorkspaceTrustError::Io {
        path: resolved_path.clone(),
        reason: e.to_string(),
    })?;
    let verified: serde_json::Value =
        serde_json::from_str(&reread).map_err(|e| WorkspaceTrustError::InvalidConfig {
            path: resolved_path.clone(),
            reason: e.to_string(),
        })?;
    for target in targets {
        let key = target.to_string_lossy();
        let ok = verified
            .get("projects")
            .and_then(|p| p.get(key.as_ref()))
            .and_then(|e| e.get("hasTrustDialogAccepted"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if !ok {
            return Err(WorkspaceTrustError::VerifyFailed {
                path: resolved_path,
                target: target.clone(),
            });
        }
    }

    Ok(TrustPreparation::Recorded {
        config_path: resolved_path,
        paths: targets.to_vec(),
    })
}

fn codex_projects_all_trusted(parsed: &toml::Table, targets: &[PathBuf]) -> bool {
    let Some(projects) = parsed.get("projects").and_then(toml::Value::as_table) else {
        return false;
    };
    targets.iter().all(|target| {
        let key = target.to_string_lossy();
        projects
            .get(key.as_ref())
            .and_then(toml::Value::as_table)
            .and_then(|entry| entry.get("trust_level"))
            .and_then(toml::Value::as_str)
            == Some("trusted")
    })
}

fn upsert_codex_project_trust(text: &str, path_key: &str) -> String {
    let quoted = serde_json::to_string(path_key).unwrap_or_else(|_| format!("\"{path_key}\""));
    let header = format!("[projects.{quoted}]");
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if let Some(header_idx) = lines.iter().position(|line| line.trim() == header) {
        let mut end = header_idx + 1;
        while end < lines.len() && !lines[end].trim_start().starts_with('[') {
            end += 1;
        }
        let mut replaced = false;
        for line in &mut lines[header_idx + 1..end] {
            if line.trim_start().starts_with("trust_level") && line.contains('=') {
                "trust_level = \"trusted\"".clone_into(line);
                replaced = true;
                break;
            }
        }
        if !replaced {
            lines.insert(header_idx + 1, "trust_level = \"trusted\"".to_owned());
        }
        let mut out = lines.join("\n");
        out.push('\n');
        out
    } else {
        let trimmed = text.trim_end();
        if trimmed.is_empty() {
            format!("{header}\ntrust_level = \"trusted\"\n")
        } else {
            format!("{trimmed}\n\n{header}\ntrust_level = \"trusted\"\n")
        }
    }
}

fn prepare_codex_toml_trust(
    config_path: &Path,
    targets: &[PathBuf],
) -> Result<TrustPreparation, WorkspaceTrustError> {
    let resolved_path = if config_path.is_symlink() {
        fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf())
    } else {
        config_path.to_path_buf()
    };
    let _lock = lock_config_file(&resolved_path)?;

    let current = if resolved_path.exists() {
        fs::read_to_string(&resolved_path).map_err(|e| WorkspaceTrustError::Io {
            path: resolved_path.clone(),
            reason: e.to_string(),
        })?
    } else {
        String::new()
    };

    let parsed: toml::Table = if current.trim().is_empty() {
        toml::Table::new()
    } else {
        toml::from_str(&current).map_err(|e| WorkspaceTrustError::InvalidConfig {
            path: resolved_path.clone(),
            reason: e.to_string(),
        })?
    };

    if codex_projects_all_trusted(&parsed, targets) {
        return Ok(TrustPreparation::AlreadyTrusted {
            config_path: resolved_path,
            paths: targets.to_vec(),
        });
    }

    let mut updated = current;
    for target in targets {
        let key = target.to_string_lossy();
        let already = parsed
            .get("projects")
            .and_then(toml::Value::as_table)
            .and_then(|p| p.get(key.as_ref()))
            .and_then(toml::Value::as_table)
            .and_then(|e| e.get("trust_level"))
            .and_then(toml::Value::as_str)
            == Some("trusted");
        if !already {
            updated = upsert_codex_project_trust(&updated, key.as_ref());
        }
    }

    let _: toml::Table =
        toml::from_str(&updated).map_err(|e| WorkspaceTrustError::InvalidConfig {
            path: resolved_path.clone(),
            reason: e.to_string(),
        })?;
    write_atomic_private(&resolved_path, updated.as_bytes())?;

    let reread = fs::read_to_string(&resolved_path).map_err(|e| WorkspaceTrustError::Io {
        path: resolved_path.clone(),
        reason: e.to_string(),
    })?;
    let verified: toml::Table =
        toml::from_str(&reread).map_err(|e| WorkspaceTrustError::InvalidConfig {
            path: resolved_path.clone(),
            reason: e.to_string(),
        })?;
    for target in targets {
        let key = target.to_string_lossy();
        let ok = verified
            .get("projects")
            .and_then(toml::Value::as_table)
            .and_then(|p| p.get(key.as_ref()))
            .and_then(toml::Value::as_table)
            .and_then(|e| e.get("trust_level"))
            .and_then(toml::Value::as_str)
            == Some("trusted");
        if !ok {
            return Err(WorkspaceTrustError::VerifyFailed {
                path: resolved_path,
                target: target.clone(),
            });
        }
    }

    Ok(TrustPreparation::Recorded {
        config_path: resolved_path,
        paths: targets.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo_with_worktree(
        root: &Path,
    ) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let main_repo = root.join("main-repo");
        fs::create_dir_all(&main_repo)?;
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "test@example.com"][..],
            &["config", "user.name", "Test"][..],
        ] {
            let out = Command::new("git")
                .current_dir(&main_repo)
                .args(args)
                .output()?;
            assert!(out.status.success(), "git {args:?} failed");
        }
        fs::write(main_repo.join("README.md"), "hi\n")?;
        for args in [&["add", "README.md"][..], &["commit", "-m", "init"][..]] {
            let out = Command::new("git")
                .current_dir(&main_repo)
                .args(args)
                .output()?;
            assert!(out.status.success(), "git {args:?} failed");
        }
        let wt = main_repo.join(".worktrees/w58-test");
        let out = Command::new("git")
            .current_dir(&main_repo)
            .args(["worktree", "add", "-b", "w58-test", &wt.to_string_lossy()])
            .output()?;
        assert!(out.status.success(), "git worktree add failed");
        Ok((fs::canonicalize(main_repo)?, fs::canonicalize(wt)?))
    }

    #[test]
    fn claude_json_trust_records_worktree_and_main_root_preserves_existing_keys_and_is_idempotent()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (main_repo, wt) = init_repo_with_worktree(dir.path())?;
        let claude_dir = dir.path().join("claude-cfg");
        fs::create_dir_all(&claude_dir)?;
        let cfg_path = claude_dir.join(".claude.json");
        fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "hasCompletedOnboarding": true,
                "projects": {
                    main_repo.to_string_lossy().as_ref(): {
                        "hasTrustDialogAccepted": false,
                        "allowedTools": ["Read"]
                    }
                }
            }))?,
        )?;

        let env = TrustEnv {
            home: dir.path().to_path_buf(),
            claude_config_dir: Some(claude_dir),
            codex_home: None,
        };

        let first = prepare_workspace_trust(WorkspaceTrustStrategy::ClaudeJson, &wt, &env)?;
        assert!(matches!(first, TrustPreparation::Recorded { .. }));

        let parsed: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cfg_path)?)?;
        assert_eq!(parsed["hasCompletedOnboarding"], true);
        assert_eq!(
            parsed["projects"][wt.to_string_lossy().as_ref()]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(
            parsed["projects"][main_repo.to_string_lossy().as_ref()]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(
            parsed["projects"][main_repo.to_string_lossy().as_ref()]["allowedTools"][0],
            "Read"
        );

        let second = prepare_workspace_trust(WorkspaceTrustStrategy::ClaudeJson, &wt, &env)?;
        assert!(matches!(second, TrustPreparation::AlreadyTrusted { .. }));
        Ok(())
    }

    #[test]
    fn claude_json_trust_refuses_corrupt_config_without_overwriting()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir_all(&work)?;
        let cfg_path = dir.path().join(".claude.json");
        fs::write(&cfg_path, "{corrupt json")?;
        let env = TrustEnv {
            home: dir.path().to_path_buf(),
            claude_config_dir: None,
            codex_home: None,
        };
        let err = prepare_workspace_trust(WorkspaceTrustStrategy::ClaudeJson, &work, &env);
        assert!(matches!(
            err,
            Err(WorkspaceTrustError::InvalidConfig { .. })
        ));
        assert_eq!(fs::read_to_string(&cfg_path)?, "{corrupt json");
        Ok(())
    }

    #[test]
    fn codex_toml_trust_records_updates_untrusted_entry_and_is_idempotent()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (main_repo, wt) = init_repo_with_worktree(dir.path())?;
        let codex_home = dir.path().join("codex-home");
        fs::create_dir_all(&codex_home)?;
        let cfg_path = codex_home.join("config.toml");
        fs::write(
            &cfg_path,
            format!(
                "model = \"gpt-6.2-sol\"\n\n[projects.\"{}\"]\ntrust_level = \"untrusted\"\n",
                main_repo.to_string_lossy()
            ),
        )?;
        let env = TrustEnv {
            home: dir.path().to_path_buf(),
            claude_config_dir: None,
            codex_home: Some(codex_home),
        };

        let first = prepare_workspace_trust(WorkspaceTrustStrategy::CodexToml, &wt, &env)?;
        assert!(matches!(first, TrustPreparation::Recorded { .. }));

        let parsed: toml::Table = toml::from_str(&fs::read_to_string(&cfg_path)?)?;
        assert_eq!(parsed["model"].as_str(), Some("gpt-6.2-sol"));
        assert_eq!(
            parsed["projects"][wt.to_string_lossy().as_ref()]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            parsed["projects"][main_repo.to_string_lossy().as_ref()]["trust_level"].as_str(),
            Some("trusted")
        );

        let second = prepare_workspace_trust(WorkspaceTrustStrategy::CodexToml, &wt, &env)?;
        assert!(matches!(second, TrustPreparation::AlreadyTrusted { .. }));
        Ok(())
    }
}
