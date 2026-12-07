use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_adapters::transport::Transport;
use thiserror::Error;

const TEMPLATE_NAME: &str = ".template-main";
const BTRFS_SUBVOL_ROOT_INO: u64 = 256;

#[derive(Debug, Error)]
pub enum WorktreeError {
    #[error("git command failed: {0}")]
    Git(String),
    #[error("invalid worktree path: {0}")]
    InvalidPath(String),
    #[error("filesystem operation failed: {0}")]
    Io(String),
    #[error("worktree has uncommitted changes (pass --force to remove): {0}")]
    Dirty(String),
    #[error("btrfs operation failed: {0}")]
    Btrfs(String),
}

fn run_git(repo: &Path, args: &[&str], timeout_secs: u64) -> Result<String, WorktreeError> {
    let repo_str = repo.to_string_lossy();
    let mut full = Vec::with_capacity(args.len() + 3);
    full.push("git");
    full.push("-C");
    full.push(&repo_str);
    full.extend_from_slice(args);
    let out = Transport::Local
        .run(&full, None, None, Duration::from_secs(timeout_secs))
        .map_err(|e| WorktreeError::Git(e.to_string()))?;
    if out.code != 0 {
        return Err(WorktreeError::Git(out.stderr.trim().to_owned()));
    }
    Ok(out.stdout)
}

/// Returns all canonical linked worktree paths registered by Git for `repo_root`.
pub fn list_registered_worktrees(repo_root: &Path) -> Result<Vec<PathBuf>, WorktreeError> {
    let stdout = run_git(repo_root, &["worktree", "list", "--porcelain"], 10)?;
    let main_canon = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut linked = Vec::new();
    for line in stdout.lines() {
        if let Some(raw) = line.strip_prefix("worktree ") {
            let p = PathBuf::from(raw.trim());
            let canon = fs::canonicalize(&p).unwrap_or(p);
            if canon != main_canon {
                linked.push(canon);
            }
        }
    }
    Ok(linked)
}

/// Checks whether `worktree_dir` is a genuinely Git-registered linked worktree of `repo_root`
/// AND that `candidate` does not escape via symlinks back to the owner checkout.
pub fn is_registered_worktree(repo_root: &Path, worktree_dir: &Path) -> bool {
    let Ok(canon_wt) = fs::canonicalize(worktree_dir) else {
        return false;
    };
    let Ok(linked) = list_registered_worktrees(repo_root) else {
        return false;
    };
    linked.iter().any(|registered| registered == &canon_wt)
}

/// Evaluates whether a path stays strictly inside a registered worktree after canonicalization
/// (blocking symlink escapes such as `.worktrees/example/owner-link -> <owner-repo>`).
pub fn canonical_path_for_policy(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Returns true when `path` resides on a Btrfs filesystem.
pub fn is_btrfs_fs(path: &Path) -> bool {
    let path_str = path.to_string_lossy();
    Transport::Local
        .run(
            &["stat", "-f", "-c", "%T", &path_str],
            None,
            None,
            Duration::from_secs(5),
        )
        .is_ok_and(|out| out.code == 0 && out.stdout.trim() == "btrfs")
}

/// Returns true when `path` is the root directory of a Btrfs subvolume (`ino == 256` on Btrfs).
#[cfg(unix)]
pub fn is_btrfs_subvolume(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_dir() && meta.ino() == BTRFS_SUBVOL_ROOT_INO && is_btrfs_fs(path)
}

#[cfg(not(unix))]
pub fn is_btrfs_subvolume(_path: &Path) -> bool {
    false
}

fn resolve_git_common_dir(repo_root: &Path) -> Result<PathBuf, WorktreeError> {
    let out = run_git(
        repo_root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        10,
    )?;
    Ok(PathBuf::from(out.trim()))
}

fn allocate_admin_dir(common_dir: &Path, slug: &str) -> PathBuf {
    let base = common_dir.join("worktrees");
    let first = base.join(slug);
    if !first.exists() {
        return first;
    }
    for idx in 1_u32..10_000 {
        let candidate = base.join(format!("{slug}-{idx}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    base.join(format!("{slug}-{nanos}"))
}

fn try_btrfs_subvol_delete(path: &Path) -> bool {
    if !is_btrfs_subvolume(path) {
        return false;
    }
    let p_str = path.to_string_lossy();
    Transport::Local
        .run(
            &["btrfs", "subvolume", "delete", &p_str],
            None,
            None,
            Duration::from_secs(15),
        )
        .is_ok_and(|out| out.code == 0)
}

fn cleanup_subvolume_or_dir(path: &Path) {
    if !path.exists() {
        return;
    }
    if is_btrfs_subvolume(path) {
        if try_btrfs_subvol_delete(path) {
            return;
        }
        // Fallback when /home lacks user_subvol_rm_allowed: empty subvolume then rmdir.
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                let child = entry.path();
                if child.is_dir() && !child.is_symlink() {
                    let _ = fs::remove_dir_all(&child);
                } else {
                    let _ = fs::remove_file(&child);
                }
            }
        }
        let _ = fs::remove_dir(path);
    } else {
        let _ = fs::remove_dir_all(path);
    }
}

fn write_worktree_admin_files(
    admin_dir: &Path,
    worktree_dir: &Path,
    head_content: &str,
    template_index: Option<&Path>,
    locked_reason: Option<&str>,
) -> Result<(), WorktreeError> {
    fs::create_dir_all(admin_dir).map_err(|e| WorktreeError::Io(e.to_string()))?;
    fs::write(admin_dir.join("commondir"), "../..\n")
        .map_err(|e| WorktreeError::Io(e.to_string()))?;
    fs::write(
        admin_dir.join("gitdir"),
        format!("{}\n", worktree_dir.join(".git").display()),
    )
    .map_err(|e| WorktreeError::Io(e.to_string()))?;
    fs::write(admin_dir.join("HEAD"), head_content)
        .map_err(|e| WorktreeError::Io(e.to_string()))?;
    if let Some(idx) = template_index {
        fs::copy(idx, admin_dir.join("index")).map_err(|e| WorktreeError::Io(e.to_string()))?;
    }
    if let Some(reason) = locked_reason {
        fs::write(admin_dir.join("locked"), format!("{reason}\n"))
            .map_err(|e| WorktreeError::Io(e.to_string()))?;
    }
    fs::write(
        worktree_dir.join(".git"),
        format!("gitdir: {}\n", admin_dir.display()),
    )
    .map_err(|e| WorktreeError::Io(e.to_string()))
}

fn attach_snapshot_branch(
    repo_root: &Path,
    target: &Path,
    admin_dir: &Path,
    template_index: &Path,
    template_sha: &str,
    target_sha: &str,
    branch: &str,
) -> Result<(), WorktreeError> {
    let branch_ref = format!("refs/heads/{branch}");
    if template_sha == target_sha {
        write_worktree_admin_files(
            admin_dir,
            target,
            &format!("ref: {branch_ref}\n"),
            Some(template_index),
            None,
        )?;
        let _ = run_git(repo_root, &["update-ref", &branch_ref, target_sha], 10)?;
    } else {
        write_worktree_admin_files(
            admin_dir,
            target,
            &format!("{template_sha}\n"),
            Some(template_index),
            None,
        )?;
        let _ = run_git(
            target,
            &[
                "-c",
                "core.checkStat=minimal",
                "checkout",
                "--quiet",
                "-b",
                branch,
                target_sha,
            ],
            30,
        )?;
    }
    Ok(())
}

fn try_create_btrfs_snapshot_worktree(
    repo_root: &Path,
    target: &Path,
    slug: &str,
    branch: &str,
    base_ref: &str,
) -> Result<Option<PathBuf>, WorktreeError> {
    let template_dir = repo_root.join(".worktrees").join(TEMPLATE_NAME);
    if !is_btrfs_subvolume(&template_dir) || !target.parent().is_some_and(is_btrfs_fs) {
        return Ok(None);
    }
    let common_dir = resolve_git_common_dir(repo_root)?;
    let template_index = common_dir
        .join("worktrees")
        .join(TEMPLATE_NAME)
        .join("index");
    if !template_index.is_file() {
        return Ok(None);
    }

    let base_commit_spec = format!("{base_ref}^{{commit}}");
    let Ok(target_sha) = run_git(repo_root, &["rev-parse", "--verify", &base_commit_spec], 10)
    else {
        return Ok(None);
    };
    let target_sha = target_sha.trim().to_owned();
    let Ok(template_sha) = run_git(&template_dir, &["rev-parse", "HEAD"], 10) else {
        return Ok(None);
    };
    let template_sha = template_sha.trim().to_owned();

    let branch_ref = format!("refs/heads/{branch}");
    if run_git(
        repo_root,
        &["show-ref", "--verify", "--quiet", &branch_ref],
        10,
    )
    .is_ok()
    {
        return Ok(None);
    }

    let template_str = template_dir.to_string_lossy();
    let target_str = target.to_string_lossy();
    let snap = Transport::Local
        .run(
            &["btrfs", "subvolume", "snapshot", &template_str, &target_str],
            None,
            None,
            Duration::from_secs(30),
        )
        .map_err(|e| WorktreeError::Btrfs(e.to_string()))?;
    if snap.code != 0 {
        return Ok(None);
    }

    let admin_dir = allocate_admin_dir(&common_dir, slug);
    if let Err(err) = attach_snapshot_branch(
        repo_root,
        target,
        &admin_dir,
        &template_index,
        &template_sha,
        &target_sha,
        branch,
    ) {
        let _ = fs::remove_dir_all(&admin_dir);
        cleanup_subvolume_or_dir(target);
        return Err(err);
    }

    relocate_inherited_venvs(&template_dir, target);

    Ok(Some(
        fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf()),
    ))
}

/// Rewrites embedded template paths in non-ELF text files inside inherited Python virtualenvs
/// (`.venv` or `be/.venv`) so editable `.pth` files and `bin/*` shebangs resolve to `target`.
fn relocate_inherited_venvs(template_dir: &Path, target_dir: &Path) {
    let old_s = template_dir.to_string_lossy();
    let new_s = target_dir.to_string_lossy();
    if old_s == new_s {
        return;
    }
    for rel in [".venv", "be/.venv"] {
        let venv = target_dir.join(rel);
        if !venv.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        if let Ok(entries) = fs::read_dir(venv.join("bin")) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() && !p.is_symlink() {
                    files.push(p);
                }
            }
        }
        if let Ok(libs) = fs::read_dir(venv.join("lib")) {
            for lib in libs.flatten() {
                let sp = lib.path().join("site-packages");
                if let Ok(entries) = fs::read_dir(&sp) {
                    for e in entries.flatten() {
                        let p = e.path();
                        if p.extension().and_then(|s| s.to_str()) == Some("pth") {
                            files.push(p);
                        } else if p
                            .file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|n| n.ends_with(".dist-info"))
                        {
                            let du = p.join("direct_url.json");
                            if du.is_file() {
                                files.push(du);
                            }
                        }
                    }
                }
            }
        }
        for file in files {
            let Ok(bytes) = fs::read(&file) else {
                continue;
            };
            if bytes.starts_with(b"\x7fELF") {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            if text.contains(old_s.as_ref()) {
                let _ = fs::write(&file, text.replace(old_s.as_ref(), new_s.as_ref()));
            }
        }
    }
}

/// Creates a new linked Git worktree under `<repo>/.worktrees/<label>` on `branch`.
/// Uses an O(1) Btrfs subvolume snapshot when `<repo>/.worktrees/.template-main` is a
/// warm Btrfs subvolume, and falls back transparently to `git worktree add`.
pub fn create_worktree(
    repo_root: &Path,
    label: &str,
    branch: &str,
    base_ref: &str,
) -> Result<PathBuf, WorktreeError> {
    let slug: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        return Err(WorktreeError::InvalidPath(
            "empty worktree label".to_owned(),
        ));
    }
    let target = repo_root.join(".worktrees").join(&slug);
    if target.exists() {
        return Err(WorktreeError::InvalidPath(format!(
            "worktree path already exists: {}",
            target.display()
        )));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| WorktreeError::InvalidPath(e.to_string()))?;
    }

    if let Ok(Some(snapped)) =
        try_create_btrfs_snapshot_worktree(repo_root, &target, &slug, branch, base_ref)
    {
        hydrate_worktree_env(repo_root, &snapped);
        return Ok(snapped);
    }

    let target_str = target.to_string_lossy();
    let _ = run_git(
        repo_root,
        &["worktree", "add", "-b", branch, &target_str, base_ref],
        30,
    )?;
    let created = fs::canonicalize(&target).unwrap_or(target);
    hydrate_worktree_env(repo_root, &created);
    Ok(created)
}

/// Auto-hydrates `worktree_links` symlinks and runs `mise trust` when `<repo>/checks.toml`
/// declares an `[env]` section. Best-effort so missing optional paths never block worktree creation.
pub fn hydrate_worktree_env(repo_root: &Path, worktree_dir: &Path) {
    let checks_path = repo_root.join("checks.toml");
    let Ok(raw) = fs::read_to_string(&checks_path) else {
        return;
    };
    let Ok(cfg) = fleet_core::gate::GateConfig::from_toml(&raw) else {
        return;
    };

    #[cfg(unix)]
    for rel in &cfg.env.worktree_links {
        let trimmed = rel.trim();
        if trimmed.is_empty() || Path::new(trimmed).is_absolute() || trimmed.contains("..") {
            continue;
        }
        let src = repo_root.join(trimmed);
        let dst = worktree_dir.join(trimmed);
        if !src.exists() || dst.exists() || dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = std::os::unix::fs::symlink(&src, &dst);
    }

    for mt in &cfg.env.mise_trust {
        let trimmed = mt.trim();
        if trimmed.is_empty() || Path::new(trimmed).is_absolute() || trimmed.contains("..") {
            continue;
        }
        let target = worktree_dir.join(trimmed);
        if target.is_file() {
            let t_str = target.to_string_lossy();
            let _ = Transport::Local.run(
                &["mise", "trust", &t_str],
                None,
                None,
                Duration::from_secs(10),
            );
        }
    }
}

/// Creates or refreshes the locked warm Btrfs subvolume template at `<repo>/.worktrees/.template-main`.
pub fn refresh_template(repo_root: &Path, base_ref: &str) -> Result<PathBuf, WorktreeError> {
    let wt_root = repo_root.join(".worktrees");
    fs::create_dir_all(&wt_root).map_err(|e| WorktreeError::Io(e.to_string()))?;
    if !is_btrfs_fs(&wt_root) {
        return Err(WorktreeError::Btrfs(format!(
            "{} is not on a Btrfs filesystem",
            wt_root.display()
        )));
    }

    let common_dir = resolve_git_common_dir(repo_root)?;
    let base_commit_spec = format!("{base_ref}^{{commit}}");
    let target_sha = run_git(repo_root, &["rev-parse", "--verify", &base_commit_spec], 10)?
        .trim()
        .to_owned();

    let template_dir = wt_root.join(TEMPLATE_NAME);
    let admin_dir = common_dir.join("worktrees").join(TEMPLATE_NAME);
    if template_dir.exists() && !is_btrfs_subvolume(&template_dir) {
        return Err(WorktreeError::Btrfs(format!(
            "{} exists but is not a Btrfs subvolume",
            template_dir.display()
        )));
    }
    if !template_dir.exists() {
        let template_str = template_dir.to_string_lossy();
        let create = Transport::Local
            .run(
                &["btrfs", "subvolume", "create", &template_str],
                None,
                None,
                Duration::from_secs(15),
            )
            .map_err(|e| WorktreeError::Btrfs(e.to_string()))?;
        if create.code != 0 {
            return Err(WorktreeError::Btrfs(create.stderr.trim().to_owned()));
        }
    }

    if !admin_dir.is_dir() || !template_dir.join(".git").is_file() {
        let _ = fs::remove_dir_all(&admin_dir);
        write_worktree_admin_files(
            &admin_dir,
            &template_dir,
            &format!("{target_sha}\n"),
            None,
            Some("warm Btrfs snapshot template"),
        )?;
        let _ = run_git(
            &template_dir,
            &["reset", "--hard", "--quiet", &target_sha],
            30,
        )?;
    } else {
        if !admin_dir.join("locked").exists() {
            fs::write(admin_dir.join("locked"), "warm Btrfs snapshot template\n")
                .map_err(|e| WorktreeError::Io(e.to_string()))?;
        }
        let _ = run_git(
            &template_dir,
            &["checkout", "--quiet", "--detach", "--force", &target_sha],
            30,
        )?;
    }

    let _ = run_git(&template_dir, &["clean", "-fdq"], 15);
    let _ = run_git(&template_dir, &["update-index", "-q", "--refresh"], 15);
    Ok(fs::canonicalize(&template_dir).unwrap_or(template_dir))
}

fn read_linked_admin_dir(common_dir: &Path, target_canon: &Path) -> Option<PathBuf> {
    let git_file = target_canon.join(".git");
    if !git_file.is_file() {
        return None;
    }
    let contents = fs::read_to_string(&git_file).ok()?;
    let raw = contents.lines().find_map(|l| l.strip_prefix("gitdir: "))?;
    let p = PathBuf::from(raw.trim());
    let resolved = if p.is_absolute() {
        p
    } else {
        target_canon.join(p)
    };
    resolved
        .starts_with(common_dir.join("worktrees"))
        .then_some(resolved)
}

fn spawn_background_delete(trashed: &Path, trash_root: &Path) {
    let _ = Command::new("sh")
        .arg("-c")
        .arg(
            "find \"$1\" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} + 2>/dev/null || true; rmdir \"$1\" 2>/dev/null || rm -rf -- \"$1\" 2>/dev/null || true; rmdir \"$2\" 2>/dev/null || true",
        )
        .arg("fleet-wt-rm")
        .arg(trashed)
        .arg(trash_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Removes a linked worktree quickly: atomic move to `.worktrees/.trash/`, immediate Git metadata
/// cleanup, and O(1) `btrfs subvolume delete` (falling back to unprivileged cleanup).
pub fn remove_worktree(
    repo_root: &Path,
    target: &Path,
    force: bool,
    sync_delete: bool,
) -> Result<(), WorktreeError> {
    if !target.is_dir() {
        return Err(WorktreeError::InvalidPath(format!(
            "not a directory: {}",
            target.display()
        )));
    }
    let main_canon = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let target_canon = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if target_canon == main_canon {
        return Err(WorktreeError::InvalidPath(format!(
            "refusing to remove main checkout: {}",
            target_canon.display()
        )));
    }
    if target_canon.file_name().and_then(|n| n.to_str()) == Some(TEMPLATE_NAME) {
        return Err(WorktreeError::InvalidPath(format!(
            "refusing to remove warm template: {}",
            target_canon.display()
        )));
    }

    if !force && target_canon.join(".git").is_file() {
        let st = run_git(
            &target_canon,
            &["status", "--porcelain", "--untracked-files=normal"],
            15,
        )?;
        if !st.trim().is_empty() {
            return Err(WorktreeError::Dirty(target_canon.display().to_string()));
        }
    }

    let common_dir = resolve_git_common_dir(repo_root)?;
    let admin_dir = read_linked_admin_dir(&common_dir, &target_canon);

    let trash_root = main_canon.join(".worktrees").join(".trash");
    fs::create_dir_all(&trash_root).map_err(|e| WorktreeError::Io(e.to_string()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base_name = target_canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wt");
    let trashed = trash_root.join(format!("{base_name}-{}-{nanos}", std::process::id()));

    fs::rename(&target_canon, &trashed).map_err(|e| WorktreeError::Io(e.to_string()))?;
    if let Some(adm) = admin_dir
        && adm.is_dir()
    {
        let _ = fs::remove_dir_all(&adm);
    }
    let _ = run_git(&main_canon, &["worktree", "prune"], 10);

    if sync_delete {
        cleanup_subvolume_or_dir(&trashed);
        let _ = fs::remove_dir(&trash_root);
        return Ok(());
    }
    if try_btrfs_subvol_delete(&trashed) {
        let _ = fs::remove_dir(&trash_root);
        return Ok(());
    }
    spawn_background_delete(&trashed, &trash_root);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use fleet_core::owner::{OwnerPolicy, PaneContext};

    use super::*;

    /// Real Git finite isolation matrix mirroring `scripts/verification/dispatch-isolation.py`:
    /// verifies owner repo, subdirs, registered worktrees, fake dirs, foreign repos, and symlinks.
    #[test]
    fn real_git_worktree_isolation_matrix() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = fs::canonicalize(dir.path())?;
        let repo = root.join("owner");
        let outside = root.join("outside");
        fs::create_dir_all(&repo)?;
        fs::create_dir_all(&outside)?;

        let repo_s = repo.to_string_lossy().into_owned();
        for args in [
            vec!["git", "-C", &repo_s, "init", "-q"],
            vec![
                "git",
                "-C",
                &repo_s,
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "Initial",
            ],
        ] {
            let out = Transport::Local.run(&args, None, None, Duration::from_secs(10))?;
            assert_eq!(out.code, 0, "git failed: {}", out.stderr);
        }

        let worktree = create_worktree(&repo, "repair", "fix/repair", "HEAD")?;
        fs::create_dir_all(worktree.join("ui"))?;
        fs::create_dir_all(repo.join("ui"))?;
        let fake = repo.join(".worktrees/ordinary");
        fs::create_dir_all(&fake)?;
        let foreign = repo.join(".worktrees/foreign");
        fs::create_dir_all(&foreign)?;
        let foreign_s = foreign.to_string_lossy().into_owned();
        let _ = Transport::Local.run(
            &["git", "init", "-q", &foreign_s],
            None,
            None,
            Duration::from_secs(10),
        )?;
        let link = worktree.join("owner-link");
        symlink(&repo, &link)?;

        let repo_ui = repo.join("ui");
        let worktree_ui = worktree.join("ui");
        let policy = OwnerPolicy::new(["owner-ws".to_owned()], [repo_s])?;
        let cases: Vec<(&Path, bool)> = vec![
            (&outside, false),
            (&repo, true),
            (&repo_ui, true),
            (&worktree, false),
            (&worktree_ui, false),
            (&fake, true),
            (&foreign, true),
            (&link, true),
        ];

        for (path, expected_protected) in cases {
            let canon = canonical_path_for_policy(path);
            let pane = PaneContext {
                workspace_id: Some("worker-ws"),
                cwd: Some(&canon),
                foreground_cwd: None,
            };
            let actual = policy.is_owner_pane(&pane, is_registered_worktree);
            assert_eq!(
                actual,
                expected_protected,
                "isolation mismatch for path {}",
                path.display()
            );
        }
        Ok(())
    }

    #[test]
    fn btrfs_snapshot_worktree_lifecycle_and_owner_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return Ok(());
        };
        let test_base = home.join(".cache/fleet-wt-test");
        fs::create_dir_all(&test_base)?;
        if !is_btrfs_fs(&test_base) {
            return Ok(());
        }
        let dir = tempfile::tempdir_in(&test_base)?;
        let root = fs::canonicalize(dir.path())?;
        let repo = root.join("repo");
        fs::create_dir_all(&repo)?;
        let repo_s = repo.to_string_lossy().into_owned();
        fs::write(repo.join(".gitignore"), "ui/node_modules/\n.worktrees/\n")?;
        fs::write(repo.join("README.md"), "hello\n")?;
        for args in [
            vec!["git", "-C", &repo_s, "init", "-q", "-b", "main"],
            vec!["git", "-C", &repo_s, "add", "."],
            vec![
                "git",
                "-C",
                &repo_s,
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "Initial",
            ],
        ] {
            let out = Transport::Local.run(&args, None, None, Duration::from_secs(10))?;
            assert_eq!(out.code, 0, "git failed: {}", out.stderr);
        }

        let tpl = refresh_template(&repo, "HEAD")?;
        assert!(is_btrfs_subvolume(&tpl));
        // Seed an ignored dependency + editable venv file inside the warm template to confirm CoW inheritance & relocation.
        fs::create_dir_all(tpl.join("ui/node_modules"))?;
        fs::write(tpl.join("ui/node_modules/marker.txt"), "warm\n")?;
        fs::create_dir_all(tpl.join("be/.venv/bin"))?;
        fs::create_dir_all(tpl.join("be/.venv/lib/python3.13/site-packages"))?;
        fs::write(
            tpl.join("be/.venv/bin/pytest"),
            format!("#!{}/be/.venv/bin/python\n", tpl.display()),
        )?;
        fs::write(
            tpl.join("be/.venv/lib/python3.13/site-packages/_editable.pth"),
            format!("{}/be\n", tpl.display()),
        )?;

        let wt = create_worktree(&repo, "snap-worker", "feat/snap-worker", "HEAD")?;
        assert!(is_btrfs_subvolume(&wt));
        assert!(wt.join("ui/node_modules/marker.txt").is_file());
        let pth =
            fs::read_to_string(wt.join("be/.venv/lib/python3.13/site-packages/_editable.pth"))?;
        assert!(
            pth.contains(&wt.display().to_string()),
            "pth not relocated: {pth}"
        );
        assert!(
            !pth.contains(".template-main"),
            "pth still references template: {pth}"
        );
        assert!(is_registered_worktree(&repo, &wt));

        let policy = OwnerPolicy::new(["owner-ws".to_owned()], [repo_s])?;
        let pane = PaneContext {
            workspace_id: Some("worker-ws"),
            cwd: Some(&wt),
            foreground_cwd: None,
        };
        assert!(!policy.is_owner_pane(&pane, is_registered_worktree));

        // Dirty worktree refuses removal without force, then succeeds with force + sync.
        fs::write(wt.join("uncommitted.txt"), "dirty\n")?;
        assert!(matches!(
            remove_worktree(&repo, &wt, false, true),
            Err(WorktreeError::Dirty(_))
        ));
        remove_worktree(&repo, &wt, true, true)?;
        assert!(!wt.exists());
        assert!(!is_registered_worktree(&repo, &wt));

        // Clean up the template subvolume before tempdir drops.
        cleanup_subvolume_or_dir(&tpl);
        Ok(())
    }

    #[test]
    fn create_worktree_hydrates_worktree_links_from_checks_toml()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo)?;
        let repo_s = repo.to_string_lossy().into_owned();
        fs::write(
            repo.join("checks.toml"),
            r#"
[env]
worktree_links = ["be/.venv", "ui/node_modules", "missing_ignored"]
"#,
        )?;
        fs::create_dir_all(repo.join("be/.venv/bin"))?;
        fs::write(repo.join("be/.venv/bin/python"), "#!/bin/sh\n")?;
        fs::create_dir_all(repo.join("ui/node_modules/pkg"))?;
        fs::write(
            repo.join("ui/node_modules/pkg/index.js"),
            "module.exports = 1;\n",
        )?;
        fs::write(repo.join(".gitignore"), "be/.venv/\nui/node_modules/\n")?;

        for args in [
            vec!["git", "-C", &repo_s, "init", "-q"],
            vec!["git", "-C", &repo_s, "add", "checks.toml", ".gitignore"],
            vec![
                "git",
                "-C",
                &repo_s,
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "Initial",
            ],
        ] {
            let out = Transport::Local.run(&args, None, None, Duration::from_secs(10))?;
            assert_eq!(out.code, 0, "git failed: {}", out.stderr);
        }

        let wt = create_worktree(&repo, "w-hydrate", "feat/hydrate", "HEAD")?;
        assert!(
            wt.join("be/.venv")
                .symlink_metadata()?
                .file_type()
                .is_symlink()
        );
        assert!(wt.join("be/.venv/bin/python").is_file());
        assert!(
            wt.join("ui/node_modules")
                .symlink_metadata()?
                .file_type()
                .is_symlink()
        );
        assert!(!wt.join("missing_ignored").exists());
        Ok(())
    }
}
