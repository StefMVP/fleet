use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fleet_adapters::transport::{Transport, shell_quote};
use fleet_core::paths::{HOME_TOOL_DIRS, expand_tilde};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SourceError {
    #[error("git source error: {0}")]
    Git(String),
}

/// Resolved commit and tree identity for native git-mirror job execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitMirrorSpec {
    pub mirror_path: PathBuf,
    pub repo_slug: String,
    pub head_sha: String,
    pub tree_sha: String,
    pub base_sha: Option<String>,
}

/// Sanitizes a repository name into a safe single path segment under `~/.cache/fleet-git/`.
#[must_use]
pub fn sanitize_repo_slug(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_dash = false;
    for ch in stripped.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.') {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let clean = out.trim_matches(|c| c == '-' || c == '.');
    if clean.is_empty() || clean.contains("..") {
        "repo".to_owned()
    } else {
        clean.to_owned()
    }
}

fn infer_repo_slug(mirror_path: &Path, repo_hint: Option<&str>) -> String {
    if let Some(hint) = repo_hint.map(str::trim).filter(|s| !s.is_empty()) {
        return sanitize_repo_slug(hint);
    }
    let file_name = mirror_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if file_name == "mirror.git"
        && let Some(parent) = mirror_path.parent()
        && parent.file_name().and_then(|s| s.to_str()) == Some(".land")
        && let Some(repo_root) = parent.parent()
        && let Some(name) = repo_root.file_name().and_then(|s| s.to_str())
    {
        return sanitize_repo_slug(name);
    }
    // Resolve linked worktrees (e.g. `<repo>/.worktrees/<branch>`) back to their canonical
    // common git repository name so worktrees share `check_cache` entries on identical trees.
    let mirror_s = mirror_path.to_string_lossy();
    if let Ok(out) = Transport::Local.run(
        &[
            "git",
            "-C",
            &mirror_s,
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ],
        None,
        None,
        Duration::from_secs(5),
    ) && out.code == 0
    {
        let common_dir = PathBuf::from(out.stdout.trim());
        if common_dir.file_name().and_then(|s| s.to_str()) == Some(".git")
            && let Some(repo_root) = common_dir.parent()
            && let Some(name) = repo_root.file_name().and_then(|s| s.to_str())
            && !name.is_empty()
        {
            return sanitize_repo_slug(name);
        }
    }
    sanitize_repo_slug(file_name)
}

fn git_rev_parse(mirror: &Path, expr: &str) -> Result<String, SourceError> {
    let mirror_s = mirror.to_string_lossy();
    let out = Transport::Local
        .run(
            &["git", "-C", &mirror_s, "rev-parse", "--verify", expr],
            None,
            None,
            Duration::from_secs(15),
        )
        .map_err(|e| SourceError::Git(e.to_string()))?;
    if out.code != 0 {
        return Err(SourceError::Git(format!(
            "git rev-parse '{expr}' in {} failed: {}",
            mirror.display(),
            out.stderr.trim()
        )));
    }
    let sha = out.stdout.trim().to_owned();
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SourceError::Git(format!(
            "unexpected git object id '{sha}' for '{expr}'"
        )));
    }
    Ok(sha.to_ascii_lowercase())
}

/// Validates optional CLI git-mirror flags against `--workdir` and resolves the mirror
/// spec when `--git-mirror` is provided.
pub fn resolve_optional_git_mirror(
    git_mirror: Option<&str>,
    rev: Option<&str>,
    git_base: Option<&str>,
    workdir: Option<&str>,
    repo_hint: Option<&str>,
) -> Result<Option<GitMirrorSpec>, SourceError> {
    if git_mirror.is_none() && (rev.is_some() || git_base.is_some()) {
        return Err(SourceError::Git(
            "--rev and --git-base require --git-mirror <PATH>".to_owned(),
        ));
    }
    if git_mirror.is_some() && workdir.is_some() {
        return Err(SourceError::Git(
            "cannot combine --git-mirror with --workdir".to_owned(),
        ));
    }
    git_mirror
        .map(|raw| resolve_git_mirror(raw, rev, git_base, repo_hint))
        .transpose()
}

/// Validates a local git repository or bare mirror and resolves `rev` (default `HEAD`),
/// its tree hash, and optional `git_base` to canonical 40-hex SHAs.
pub fn resolve_git_mirror(
    raw_mirror_path: &str,
    rev: Option<&str>,
    git_base: Option<&str>,
    repo_hint: Option<&str>,
) -> Result<GitMirrorSpec, SourceError> {
    let trimmed = raw_mirror_path.trim();
    if trimmed.is_empty() {
        return Err(SourceError::Git(
            "--git-mirror path must not be empty".to_owned(),
        ));
    }
    let expanded = expand_tilde(trimmed);
    let mirror_path = std::fs::canonicalize(&expanded).unwrap_or(expanded);
    if !mirror_path.exists() {
        return Err(SourceError::Git(format!(
            "git mirror path does not exist: {}",
            mirror_path.display()
        )));
    }
    let mirror_s = mirror_path.to_string_lossy();
    let probe = Transport::Local
        .run(
            &["git", "-C", &mirror_s, "rev-parse", "--git-dir"],
            None,
            None,
            Duration::from_secs(10),
        )
        .map_err(|e| SourceError::Git(e.to_string()))?;
    if probe.code != 0 {
        return Err(SourceError::Git(format!(
            "{} is not a git repository or bare mirror: {}",
            mirror_path.display(),
            probe.stderr.trim()
        )));
    }

    let rev_expr = rev
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("HEAD");
    let head_sha = git_rev_parse(&mirror_path, &format!("{rev_expr}^{{commit}}"))?;
    let tree_sha = git_rev_parse(&mirror_path, &format!("{head_sha}^{{tree}}"))?;
    let base_sha = match git_base.map(str::trim).filter(|s| !s.is_empty()) {
        Some(base_expr) => Some(git_rev_parse(
            &mirror_path,
            &format!("{base_expr}^{{commit}}"),
        )?),
        None => None,
    };
    let repo_slug = infer_repo_slug(&mirror_path, repo_hint);
    Ok(GitMirrorSpec {
        mirror_path,
        repo_slug,
        head_sha,
        tree_sha,
        base_sha,
    })
}

fn command_digest(command: &[String]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for tok in command {
        for &b in tok.as_bytes() {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x0100_0000_01b3);
            h2 = h2.wrapping_mul(0x0100_0000_01b3) ^ u64::from(b);
        }
        h1 ^= 0xff;
        h2 ^= 0xee;
    }
    format!("{h1:016x}{h2:016x}")
}

/// Computes a deterministic check cache digest that binds the git tree hash (and optional
/// diff base SHA) together with the command argv so repeated checks on identical trees hit cache.
#[must_use]
pub fn derive_git_cache_key(
    explicit_cache_key: Option<&str>,
    spec: &GitMirrorSpec,
    command: &[String],
) -> String {
    let base_part = spec
        .base_sha
        .as_deref()
        .map_or_else(String::new, |b| format!(":base:{b}"));
    if let Some(explicit) = explicit_cache_key.map(str::trim).filter(|s| !s.is_empty()) {
        if explicit.contains(&spec.tree_sha) {
            return format!("{explicit}{base_part}");
        }
        return format!("{explicit}:tree:{}{base_part}", spec.tree_sha);
    }
    format!(
        "git-tree:{}{base_part}:cmd:{}",
        spec.tree_sha,
        command_digest(command)
    )
}

/// Builds a shell `export PATH=...` statement prepending `fleet_core::paths::HOME_TOOL_DIRS`.
#[must_use]
pub fn shell_tool_path_export() -> String {
    let mut path = String::from("export PATH=\"");
    for dir in HOME_TOOL_DIRS {
        path.push_str("$HOME/");
        path.push_str(dir);
        path.push(':');
    }
    path.push_str("$PATH\"");
    path
}

/// Returns the tilde-prefixed remote state root `~/.cache/fleet-git/<repo_slug>`.
#[must_use]
pub fn remote_mirror_state_dir(repo_slug: &str) -> String {
    format!("~/.cache/fleet-git/{repo_slug}")
}

/// Ensures `~/.cache/fleet-git/<repo>/mirror.git` exists on `ssh_host` and pushes `head_sha`
/// (and optional `base_sha`) over multiplexed SSH. Returns the remote state directory
/// (`~/.cache/fleet-git/<repo>`).
pub fn sync_remote_git_mirror(
    spec: &GitMirrorSpec,
    ssh_host: &str,
    control_dir: &Path,
    timeout: Duration,
) -> Result<String, SourceError> {
    let _ = std::fs::create_dir_all(control_dir);
    let slug_q = shell_quote(&spec.repo_slug);
    let init_script = format!(
        "set -eu; \
         STATE=\"$HOME/.cache/fleet-git/\"{slug_q}; \
         mkdir -p \"$STATE/cargo-target\" \"$STATE/sccache\"; \
         if [ ! -d \"$STATE/mirror.git/objects\" ]; then \
           git init --bare -q \"$STATE/mirror.git\"; \
         fi; \
         printf '%s\\n' \"$HOME\""
    );
    let transport = Transport::Ssh {
        host: ssh_host.to_owned(),
        control_dir: control_dir.to_path_buf(),
        extra_opts: Vec::new(),
    };
    let init_out = transport
        .run(
            &["sh", "-c", &init_script],
            None,
            None,
            timeout.min(Duration::from_secs(30)),
        )
        .map_err(|e| SourceError::Git(format!("prepare remote mirror on {ssh_host}: {e}")))?;
    if init_out.code != 0 {
        return Err(SourceError::Git(format!(
            "prepare remote mirror on {ssh_host} exited {}: {}",
            init_out.code,
            init_out.stderr.trim()
        )));
    }
    let remote_home = init_out
        .stdout
        .lines()
        .last()
        .map(str::trim)
        .unwrap_or_default();
    if remote_home.is_empty() || !remote_home.starts_with('/') {
        return Err(SourceError::Git(format!(
            "remote host {ssh_host} returned invalid $HOME: '{remote_home}'"
        )));
    }

    let control_path = control_dir.join("%C");
    let ssh_cmd = format!(
        "ssh -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ControlMaster=auto -o ControlPersist=300 -o ControlPath={}",
        shell_quote(&control_path.to_string_lossy())
    );
    let remote_url = format!(
        "ssh://{ssh_host}{remote_home}/.cache/fleet-git/{}/mirror.git",
        spec.repo_slug
    );
    let mut refspecs = vec![format!(
        "{}:refs/fleet/heads/{}",
        spec.head_sha, spec.head_sha
    )];
    if let Some(ref base) = spec.base_sha {
        refspecs.push(format!("{base}:refs/fleet/bases/{base}"));
    }
    // Mirror `origin/main` (or the explicit base commit) into the remote bare mirror so remote
    // checks invoking `git merge-base HEAD origin/main` or `--base origin/main` always resolve.
    if let Some(origin_main) = spec
        .base_sha
        .clone()
        .or_else(|| git_rev_parse(&spec.mirror_path, "refs/remotes/origin/main^{commit}").ok())
        .or_else(|| git_rev_parse(&spec.mirror_path, "refs/heads/main^{commit}").ok())
    {
        refspecs.push(format!("{origin_main}:refs/remotes/origin/main"));
    }

    let mut push_cmd = Command::new("git");
    push_cmd
        .arg("-C")
        .arg(&spec.mirror_path)
        .args(["push", "--no-verify", "--force", "-q", &remote_url])
        .args(&refspecs)
        .env("GIT_SSH_COMMAND", ssh_cmd);
    let push_out = push_cmd
        .output()
        .map_err(|e| SourceError::Git(format!("spawn git push to {ssh_host}: {e}")))?;
    if !push_out.status.success() {
        return Err(SourceError::Git(format!(
            "git push to {remote_url} failed: {}",
            String::from_utf8_lossy(&push_out.stderr).trim()
        )));
    }

    Ok(remote_mirror_state_dir(&spec.repo_slug))
}

fn build_env_exports(spec: &GitMirrorSpec, state_expr: &str) -> String {
    let mut script = String::new();
    let _ = writeln!(script, "{}", shell_tool_path_export());
    let _ = writeln!(
        script,
        "export CARGO_TARGET_DIR=\"${{CARGO_TARGET_DIR:-{state_expr}/cargo-target}}\""
    );
    let _ = writeln!(
        script,
        "export SCCACHE_DIR=\"${{SCCACHE_DIR:-{state_expr}/sccache}}\""
    );
    let _ = writeln!(
        script,
        "export SCCACHE_CACHE_SIZE=\"${{SCCACHE_CACHE_SIZE:-20G}}\""
    );
    let _ = writeln!(
        script,
        "if [ -z \"${{RUSTC_WRAPPER+x}}\" ] && command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=\"sccache\"; fi"
    );
    let _ = writeln!(script, "mkdir -p \"$CARGO_TARGET_DIR\" \"$SCCACHE_DIR\"");
    let _ = writeln!(
        script,
        "export LAND_HEAD_SHA={}",
        shell_quote(&spec.head_sha)
    );
    if let Some(ref base) = spec.base_sha {
        let _ = writeln!(script, "export LAND_BASE_SHA={}", shell_quote(base));
    } else {
        let _ = writeln!(script, "unset LAND_BASE_SHA");
    }
    script
}

fn quote_argv(command: &[String]) -> String {
    command
        .iter()
        .map(|tok| shell_quote(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_bun_hydration_snippet(bun_deps_root_setup: &str, lock_wait_secs: u64) -> String {
    let wait_s = lock_wait_secs.max(60);
    let mut s = String::new();
    let _ = writeln!(
        s,
        "if [ -f package.json ] && {{ [ -f bun.lock ] || [ -f bun.lockb ]; }} && [ ! -e node_modules ] && command -v bun >/dev/null 2>&1; then"
    );
    let _ = writeln!(s, "  BUN_LOCK=\"bun.lockb\"");
    let _ = writeln!(s, "  if [ -f bun.lock ]; then BUN_LOCK=\"bun.lock\"; fi");
    let _ = writeln!(
        s,
        "  BUN_HASH=\"$(sha256sum package.json \"$BUN_LOCK\" | sha256sum | cut -d' ' -f1)\""
    );
    for line in bun_deps_root_setup.lines() {
        let _ = writeln!(s, "  {line}");
    }
    let _ = writeln!(s, "  mkdir -p \"$BUN_DEPS_ROOT\"");
    let _ = writeln!(s, "  BUN_CACHE=\"$BUN_DEPS_ROOT/$BUN_HASH\"");
    let _ = writeln!(s, "  exec 8>\"$BUN_CACHE.lock\"");
    let _ = writeln!(s, "  flock -w {wait_s} 8");
    let _ = writeln!(
        s,
        "  if [ ! -d \"$BUN_CACHE/node_modules\" ] || [ ! -f \"$BUN_CACHE/.ok\" ]; then"
    );
    let _ = writeln!(s, "    BUN_TMP=\"$BUN_CACHE.tmp.$$\"");
    let _ = writeln!(s, "    BUN_LOG=\"$BUN_TMP.log\"");
    let _ = writeln!(s, "    rm -rf \"$BUN_TMP\" \"$BUN_LOG\" \"$BUN_CACHE\"");
    let _ = writeln!(s, "    mkdir -p \"$BUN_TMP\"");
    let _ = writeln!(s, "    cp package.json \"$BUN_LOCK\" \"$BUN_TMP/\"");
    let _ = writeln!(
        s,
        "    if [ -f bunfig.toml ]; then cp bunfig.toml \"$BUN_TMP/\"; fi"
    );
    let _ = writeln!(
        s,
        "    if [ -d patches ]; then cp -R patches \"$BUN_TMP/\"; fi"
    );
    let _ = writeln!(
        s,
        "    if (cd \"$BUN_TMP\" && bun install --frozen-lockfile >\"$BUN_LOG\" 2>&1); then"
    );
    let _ = writeln!(s, "      mkdir -p \"$BUN_TMP/node_modules\"");
    let _ = writeln!(s, "      rm -f \"$BUN_LOG\"");
    let _ = writeln!(s, "      mv \"$BUN_TMP\" \"$BUN_CACHE\"");
    let _ = writeln!(s, "      touch \"$BUN_CACHE/.ok\"");
    let _ = writeln!(s, "    else");
    let _ = writeln!(s, "      BUN_RC=$?");
    let _ = writeln!(s, "      cat \"$BUN_LOG\" >&2 || true");
    let _ = writeln!(s, "      rm -rf \"$BUN_TMP\" \"$BUN_LOG\"");
    let _ = writeln!(s, "      flock -u 8");
    let _ = writeln!(s, "      exec 8>&-");
    let _ = writeln!(s, "      exit \"$BUN_RC\"");
    let _ = writeln!(s, "    fi");
    let _ = writeln!(s, "  fi");
    let _ = writeln!(s, "  flock -u 8");
    let _ = writeln!(s, "  exec 8>&-");
    let _ = writeln!(
        s,
        "  ln -sfn \"$BUN_CACHE/node_modules\" \"$PWD/node_modules\""
    );
    let _ = writeln!(s, "  export PATH=\"$PWD/node_modules/.bin:$PATH\"");
    let _ = writeln!(s, "fi");
    s
}

/// Wraps `command` so it executes inside a clean per-invocation detached worktree under
/// `~/.cache/fleet-git/<repo>/runs/` with standard tool PATH, `mise trust`, and build/land
/// env vars exported. Holds `wt.lock` only during git worktree creation so concurrent
/// `fleet batch` checks on the same host run in parallel without serializing on the lock.
#[must_use]
pub fn build_remote_git_wrapper_command(
    spec: &GitMirrorSpec,
    command: &[String],
    lock_wait_secs: u64,
) -> Vec<String> {
    let slug_q = shell_quote(&spec.repo_slug);
    let head_q = shell_quote(&spec.head_sha);
    let wait_s = lock_wait_secs.max(10);
    let mut script = String::new();
    let _ = writeln!(script, "set -euo pipefail");
    let _ = writeln!(script, "STATE=\"$HOME/.cache/fleet-git/\"{slug_q}");
    let _ = writeln!(
        script,
        "mkdir -p \"$STATE/cargo-target\" \"$STATE/sccache\" \"$STATE/runs\""
    );
    script.push_str(&build_env_exports(spec, "$STATE"));
    let _ = writeln!(script, "WT=\"\"");
    let _ = writeln!(
        script,
        "cleanup_wt() {{ [ -n \"${{WT:-}}\" ] && rm -rf \"$WT\" 2>/dev/null || true; }}"
    );
    let _ = writeln!(script, "trap cleanup_wt EXIT");
    let _ = writeln!(script, "exec 9>\"$STATE/wt.lock\"");
    let _ = writeln!(script, "flock -w {wait_s} 9");
    let _ = writeln!(
        script,
        "git -C \"$STATE/mirror.git\" worktree prune >/dev/null 2>&1 || true"
    );
    let _ = writeln!(script, "WT=\"$(mktemp -d \"$STATE/runs/wt.XXXXXX\")\"");
    let _ = writeln!(
        script,
        "git -C \"$STATE/mirror.git\" worktree add --force --detach \"$WT\" {head_q} >/dev/null 2>&1"
    );
    let _ = writeln!(
        script,
        "if command -v mise >/dev/null 2>&1; then mise trust -y --all \"$WT\" >/dev/null 2>&1 || {{ [ -f \"$WT/mise.toml\" ] && mise trust -y \"$WT/mise.toml\" >/dev/null 2>&1; }} || true; fi"
    );
    let _ = writeln!(script, "flock -u 9");
    let _ = writeln!(script, "exec 9>&-");
    let _ = writeln!(script, "cd \"$WT\"");
    script.push_str(&build_bun_hydration_snippet(
        "BUN_DEPS_ROOT=\"$STATE/bun-deps\"",
        wait_s,
    ));
    let _ = writeln!(script, "{}", quote_argv(command));
    vec!["bash".to_owned(), "-c".to_owned(), script]
}

/// Wraps `command` for local ephemeral worktree execution with the same tool PATH, `mise trust`,
/// and `CARGO_TARGET_DIR`/`SCCACHE_DIR`/`LAND_HEAD_SHA`/`LAND_BASE_SHA` exports as remote hosts.
#[must_use]
pub fn build_local_git_wrapper_command(spec: &GitMirrorSpec, command: &[String]) -> Vec<String> {
    let slug_q = shell_quote(&spec.repo_slug);
    let mut script = String::new();
    let _ = writeln!(script, "set -euo pipefail");
    let _ = writeln!(script, "STATE=\"$HOME/.cache/fleet-git/\"{slug_q}");
    script.push_str(&build_env_exports(spec, "$STATE"));
    let _ = writeln!(
        script,
        "if [ -f mise.toml ] && command -v mise >/dev/null 2>&1; then mise trust -y mise.toml >/dev/null 2>&1 || mise trust mise.toml >/dev/null 2>&1 || true; fi"
    );
    let local_bun_root = format!(
        "if [ \"$(basename \"$(dirname \"$PWD\")\")\" = \"git-worktrees\" ]; then BUN_DEPS_ROOT=\"$(dirname \"$(dirname \"$PWD\")\")/bun-deps/\"{slug_q}; else BUN_DEPS_ROOT=\"$STATE/bun-deps\"; fi"
    );
    script.push_str(&build_bun_hydration_snippet(&local_bun_root, 300));
    let _ = write!(script, "exec {}", quote_argv(command));
    vec!["bash".to_owned(), "-c".to_owned(), script]
}

/// Ephemeral detached git worktree for local execution; removes itself automatically on drop.
#[derive(Debug)]
pub struct EphemeralWorktree {
    mirror_path: PathBuf,
    worktree_path: PathBuf,
}

impl EphemeralWorktree {
    pub fn create(
        spec: &GitMirrorSpec,
        worktrees_root: &Path,
        label: &str,
    ) -> Result<Self, SourceError> {
        std::fs::create_dir_all(worktrees_root).map_err(|e| SourceError::Git(e.to_string()))?;
        let safe_label = sanitize_repo_slug(label);
        let worktree_path = worktrees_root.join(format!("{}-{safe_label}", spec.repo_slug));
        if worktree_path.exists() {
            let _ = std::fs::remove_dir_all(&worktree_path);
        }
        let mirror_s = spec.mirror_path.to_string_lossy();
        let wt_s = worktree_path.to_string_lossy();
        let out = Transport::Local
            .run(
                &[
                    "git",
                    "-C",
                    &mirror_s,
                    "worktree",
                    "add",
                    "--force",
                    "--detach",
                    &wt_s,
                    &spec.head_sha,
                ],
                None,
                None,
                Duration::from_secs(60),
            )
            .map_err(|e| SourceError::Git(e.to_string()))?;
        if out.code != 0 {
            return Err(SourceError::Git(format!(
                "git worktree add {} failed: {}",
                worktree_path.display(),
                out.stderr.trim()
            )));
        }
        Ok(Self {
            mirror_path: spec.mirror_path.clone(),
            worktree_path,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.worktree_path
    }
}

impl Drop for EphemeralWorktree {
    fn drop(&mut self) {
        let mirror_s = self.mirror_path.to_string_lossy();
        let wt_s = self.worktree_path.to_string_lossy();
        let _ = Transport::Local.run(
            &[
                "git", "-C", &mirror_s, "worktree", "remove", "--force", &wt_s,
            ],
            None,
            None,
            Duration::from_secs(15),
        );
        if self.worktree_path.exists() {
            let _ = std::fs::remove_dir_all(&self.worktree_path);
        }
        let _ = Transport::Local.run(
            &["git", "-C", &mirror_s, "worktree", "prune"],
            None,
            None,
            Duration::from_secs(10),
        );
    }
}

/// Packages a commit from `repo_dir` into a self-contained Git bundle (for transfer to
/// isolated sandboxes or remote hosts without exposing credentials or ambient remotes).
pub fn create_bundle(
    repo_dir: &Path,
    git_ref: &str,
    dest_bundle: &Path,
) -> Result<PathBuf, SourceError> {
    if let Some(parent) = dest_bundle.parent() {
        std::fs::create_dir_all(parent).map_err(|e| SourceError::Git(e.to_string()))?;
    }
    let repo_s = repo_dir.to_string_lossy();
    let dest_s = dest_bundle.to_string_lossy();
    let out = Transport::Local
        .run(
            &["git", "-C", &repo_s, "bundle", "create", &dest_s, git_ref],
            None,
            None,
            Duration::from_secs(60),
        )
        .map_err(|e| SourceError::Git(e.to_string()))?;
    if out.code != 0 {
        return Err(SourceError::Git(out.stderr.trim().to_owned()));
    }
    Ok(dest_bundle.to_path_buf())
}

/// Restores a clean working checkout from a Git bundle into `dest_dir`.
pub fn clone_from_bundle(bundle: &Path, dest_dir: &Path) -> Result<PathBuf, SourceError> {
    let bundle_s = bundle.to_string_lossy();
    let dest_s = dest_dir.to_string_lossy();
    let out = Transport::Local
        .run(
            &["git", "clone", "-q", &bundle_s, &dest_s],
            None,
            None,
            Duration::from_secs(60),
        )
        .map_err(|e| SourceError::Git(e.to_string()))?;
    if out.code != 0 {
        return Err(SourceError::Git(out.stderr.trim().to_owned()));
    }
    Ok(dest_dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_sample_repo(src: &Path) -> Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(src)?;
        std::fs::write(src.join("hello.txt"), "fleet-bundle-proof\n")?;
        let src_s = src.to_string_lossy().into_owned();
        for args in [
            vec!["git", "-C", &src_s, "init", "-q"],
            vec!["git", "-C", &src_s, "add", "hello.txt"],
            vec![
                "git",
                "-C",
                &src_s,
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
        Ok(())
    }

    #[test]
    fn real_git_bundle_roundtrip_preserves_commit_tree() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let bundle = dir.path().join("out/repo.bundle");
        let restored = dir.path().join("restored");
        init_sample_repo(&src)?;

        let _ = create_bundle(&src, "HEAD", &bundle)?;
        let _ = clone_from_bundle(&bundle, &restored)?;
        assert_eq!(
            std::fs::read_to_string(restored.join("hello.txt"))?,
            "fleet-bundle-proof\n"
        );
        Ok(())
    }

    #[test]
    fn sanitize_repo_slug_and_wrapper_scripts_lock_contract()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(sanitize_repo_slug("acme/shop.git"), "acme-shop");
        assert_eq!(sanitize_repo_slug(".."), "repo");
        assert_eq!(sanitize_repo_slug("../evil/path"), "evil-path");

        let dir = tempfile::tempdir()?;
        let src = dir.path().join("my-app");
        init_sample_repo(&src)?;
        // Second commit with same tree (amend-like empty commit) vs modified commit.
        let src_s = src.to_string_lossy().into_owned();
        let out = Transport::Local.run(
            &[
                "git",
                "-C",
                &src_s,
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "Same tree",
            ],
            None,
            None,
            Duration::from_secs(10),
        )?;
        assert_eq!(out.code, 0);

        let base_spec = resolve_git_mirror(&src_s, Some("HEAD~1"), None, None)?;
        let head_spec = resolve_git_mirror(&src_s, Some("HEAD"), Some("HEAD~1"), None)?;
        assert_ne!(base_spec.head_sha, head_spec.head_sha);
        assert_eq!(base_spec.tree_sha, head_spec.tree_sha);
        assert_eq!(
            head_spec.base_sha.as_deref(),
            Some(base_spec.head_sha.as_str())
        );
        assert_eq!(head_spec.repo_slug, "my-app");

        // Identical trees without base produce identical cache key; different commands differ.
        let head_no_base = resolve_git_mirror(&src_s, Some("HEAD"), None, None)?;
        let cmd1 = vec!["cargo".to_owned(), "test".to_owned()];
        let cmd2 = vec!["cargo".to_owned(), "clippy".to_owned()];
        assert_eq!(
            derive_git_cache_key(None, &base_spec, &cmd1),
            derive_git_cache_key(None, &head_no_base, &cmd1)
        );
        assert_ne!(
            derive_git_cache_key(None, &base_spec, &cmd1),
            derive_git_cache_key(None, &head_no_base, &cmd2)
        );
        assert_ne!(
            derive_git_cache_key(None, &head_spec, &cmd1),
            derive_git_cache_key(None, &head_no_base, &cmd1)
        );

        // Remote wrapper locks wt.lock only during worktree creation, trusts mise.toml,
        // releases lock before execution, and exports tool PATH + env vars.
        let wrapped = build_remote_git_wrapper_command(&head_spec, &cmd1, 120);
        assert_eq!(wrapped[0], "bash");
        assert_eq!(wrapped[1], "-c");
        let script = &wrapped[2];
        assert!(script.contains("STATE=\"$HOME/.cache/fleet-git/\"my-app"));
        assert!(script.contains("flock -w 120 9"));
        assert!(script.contains("flock -u 9"));
        assert!(script.contains("exec 9>&-"));
        assert!(script.contains("mise trust"));
        assert!(script.contains("$STATE/runs/wt.XXXXXX"));
        assert!(script.contains("CARGO_TARGET_DIR"));
        assert!(script.contains("SCCACHE_DIR"));
        assert!(script.contains("SCCACHE_CACHE_SIZE"));
        assert!(script.contains("RUSTC_WRAPPER=\"sccache\""));
        assert!(script.contains(&format!("LAND_HEAD_SHA={}", head_spec.head_sha)));
        assert!(script.contains(&format!("LAND_BASE_SHA={}", base_spec.head_sha)));
        for tool_dir in HOME_TOOL_DIRS {
            assert!(
                script.contains(&format!("$HOME/{tool_dir}")),
                "missing tool dir {tool_dir} in PATH export"
            );
        }

        // Ephemeral worktree creates clean checkout at head_sha and cleans up on drop.
        let wt_root = dir.path().join("ephemeral");
        let wt_path = {
            let wt = EphemeralWorktree::create(&head_spec, &wt_root, "task-1")?;
            assert!(wt.path().join("hello.txt").is_file());
            wt.path().to_path_buf()
        };
        assert!(
            !wt_path.exists(),
            "ephemeral worktree must clean up on drop"
        );
        Ok(())
    }

    #[test]
    fn wrapper_scripts_include_locked_bun_deps_hydration() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("my-bun-app");
        init_sample_repo(&src)?;
        let src_s = src.to_string_lossy().into_owned();
        let spec = resolve_git_mirror(&src_s, Some("HEAD"), None, None)?;
        let cmd = vec!["bun".to_owned(), "test".to_owned()];

        let remote_wrapped = build_remote_git_wrapper_command(&spec, &cmd, 120);
        assert_eq!(remote_wrapped[0], "bash");
        assert_eq!(remote_wrapped[1], "-c");
        let remote_script = &remote_wrapped[2];
        for needle in [
            "bun-deps",
            "bun.lock",
            "bun.lockb",
            "sha256sum",
            "flock -w",
            "bun install --frozen-lockfile",
            ".ok",
            "ln -sfn",
            "node_modules/.bin",
        ] {
            assert!(
                remote_script.contains(needle),
                "remote wrapper missing Bun hydration piece '{needle}'"
            );
        }

        let local_wrapped = build_local_git_wrapper_command(&spec, &cmd);
        assert_eq!(local_wrapped[0], "bash");
        assert_eq!(local_wrapped[1], "-c");
        let local_script = &local_wrapped[2];
        for needle in [
            "bun-deps",
            "git-worktrees",
            "bun.lock",
            "bun.lockb",
            "sha256sum",
            "flock -w",
            "bun install --frozen-lockfile",
            ".ok",
            "ln -sfn",
            "node_modules/.bin",
        ] {
            assert!(
                local_script.contains(needle),
                "local wrapper missing Bun hydration piece '{needle}'"
            );
        }
        Ok(())
    }

    #[test]
    fn remote_git_wrapper_executes_locked_clean_worktree_end_to_end()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("my-app");
        init_sample_repo(&src)?;
        let src_s = src.to_string_lossy().into_owned();
        let out = Transport::Local.run(
            &[
                "git",
                "-C",
                &src_s,
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "Same tree",
            ],
            None,
            None,
            Duration::from_secs(10),
        )?;
        assert_eq!(out.code, 0);
        let base_spec = resolve_git_mirror(&src_s, Some("HEAD~1"), None, None)?;
        let head_spec = resolve_git_mirror(&src_s, Some("HEAD"), Some("HEAD~1"), None)?;

        let fake_home = dir.path().join("fake-home");
        let bare = fake_home.join(".cache/fleet-git/my-app/mirror.git");
        std::fs::create_dir_all(&bare)?;
        let bare_s = bare.to_string_lossy().into_owned();
        let init_bare = Transport::Local.run(
            &["git", "init", "--bare", "-q", &bare_s],
            None,
            None,
            Duration::from_secs(10),
        )?;
        assert_eq!(init_bare.code, 0);
        let push = Transport::Local.run(
            &[
                "git",
                "-C",
                &src_s,
                "push",
                "-q",
                &bare_s,
                &format!(
                    "{}:refs/fleet/heads/{}",
                    head_spec.head_sha, head_spec.head_sha
                ),
                &format!(
                    "{}:refs/fleet/bases/{}",
                    base_spec.head_sha, base_spec.head_sha
                ),
            ],
            None,
            None,
            Duration::from_secs(10),
        )?;
        assert_eq!(push.code, 0, "bare push failed: {}", push.stderr);

        // Run wrapper twice: first creates wt, second reuses & cleans dirty untracked file.
        let probe_cmd = vec![
            "bash".to_owned(),
            "-c".to_owned(),
            format!(
                "test \"$(cat hello.txt)\" = fleet-bundle-proof && \
                 test ! -e leftover.tmp && \
                 touch leftover.tmp && \
                 test \"$LAND_HEAD_SHA\" = '{}' && \
                 test \"$LAND_BASE_SHA\" = '{}' && \
                 test -d \"$CARGO_TARGET_DIR\" && \
                 test -d \"$SCCACHE_DIR\" && \
                 printf ok",
                head_spec.head_sha, base_spec.head_sha
            ),
        ];
        let wrapped_run = build_remote_git_wrapper_command(&head_spec, &probe_cmd, 30);
        for run_idx in 0..2 {
            let res = Command::new(&wrapped_run[0])
                .args(&wrapped_run[1..])
                .env("HOME", &fake_home)
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("SCCACHE_DIR")
                .output()?;
            assert!(
                res.status.success(),
                "remote wrapper run {run_idx} failed: stdout={} stderr={}",
                String::from_utf8_lossy(&res.stdout),
                String::from_utf8_lossy(&res.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&res.stdout), "ok");
        }
        Ok(())
    }
}
