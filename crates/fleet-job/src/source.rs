use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fleet_adapters::transport::{Transport, shell_quote};
use fleet_core::config::JobOutputsSection;
use fleet_core::paths::{HOME_TOOL_DIRS, canonical_repo_slug, expand_tilde};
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

/// Sanitizes a repository name into a canonical lowercase path segment under `~/.cache/fleet-git/`.
#[must_use]
pub fn sanitize_repo_slug(raw: &str) -> String {
    canonical_repo_slug(raw)
}

/// Resolves one canonical lowercase git-common-dir repository slug for `path` (handling linked
/// worktrees, `.land/mirror.git`, `~/.cache/fleet-git/<slug>/mirror.git`, and mixed-case dirs).
#[must_use]
pub fn resolve_canonical_repo_slug(path: &Path, repo_hint: Option<&str>) -> String {
    if let Some(hint) = repo_hint.map(str::trim).filter(|s| !s.is_empty()) {
        return canonical_repo_slug(hint);
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if file_name == "mirror.git"
        && let Some(parent) = path.parent()
    {
        let parent_name = parent
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if parent_name == ".land" {
            if let Some(name) = parent
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                && !name.is_empty()
            {
                return canonical_repo_slug(name);
            }
        } else if !parent_name.is_empty() {
            return canonical_repo_slug(parent_name);
        }
    }
    // Resolve linked worktrees (e.g. `<repo>/.worktrees/<branch>`) and ephemeral fleet-git
    // worktrees back to their canonical lowercase common git repository name.
    let path_s = path.to_string_lossy();
    if let Ok(out) = Transport::Local.run(
        &[
            "git",
            "-C",
            &path_s,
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
        let common_name = common_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if common_name == ".git"
            && let Some(repo_root) = common_dir.parent()
            && let Some(name) = repo_root.file_name().and_then(|s| s.to_str())
            && !name.is_empty()
        {
            return canonical_repo_slug(name);
        }
        if common_name == "mirror.git"
            && let Some(parent) = common_dir.parent()
        {
            let parent_name = parent
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if parent_name == ".land" {
                if let Some(name) = parent
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    && !name.is_empty()
                {
                    return canonical_repo_slug(name);
                }
            } else if !parent_name.is_empty() {
                return canonical_repo_slug(parent_name);
            }
        }
        if common_dir
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("git"))
            && common_name.len() > 4
        {
            return canonical_repo_slug(common_name);
        }
    }
    canonical_repo_slug(file_name)
}

fn infer_repo_slug(mirror_path: &Path, repo_hint: Option<&str>) -> String {
    resolve_canonical_repo_slug(mirror_path, repo_hint)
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

fn is_ephemeral_env_assignment(tok: &str) -> bool {
    tok.starts_with("JOB_TASK=") || tok.starts_with("FLEET_TRACE_ID=")
}

fn is_env_assignment(tok: &str) -> bool {
    tok.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// Strips ephemeral per-invocation env prefixes (`JOB_TASK=...`, `FLEET_TRACE_ID=...`) so
/// identical commands produce identical cache digests regardless of task or trace ID.
#[must_use]
pub fn normalize_command_for_digest(command: &[String]) -> Vec<&str> {
    let mut out = Vec::with_capacity(command.len());
    let mut idx = 0;
    if command.first().is_some_and(|t| t == "env") {
        idx = 1;
        let mut kept_env = Vec::new();
        while idx < command.len() && is_env_assignment(&command[idx]) {
            if !is_ephemeral_env_assignment(&command[idx]) {
                kept_env.push(command[idx].as_str());
            }
            idx += 1;
        }
        if !kept_env.is_empty() {
            out.push("env");
            out.extend(kept_env);
        }
    } else {
        while idx < command.len() && is_ephemeral_env_assignment(&command[idx]) {
            idx += 1;
        }
    }
    for tok in &command[idx..] {
        out.push(tok.as_str());
    }
    out
}

fn command_digest(command: &[String]) -> String {
    let normalized = normalize_command_for_digest(command);
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for tok in normalized {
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

    let ssh_cmd = multiplexed_ssh_command(control_dir);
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

fn multiplexed_ssh_command(control_dir: &Path) -> String {
    let control_path = control_dir.join("%C");
    format!(
        "ssh -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ControlMaster=auto -o ControlPersist=300 -o ControlPath={}",
        shell_quote(&control_path.to_string_lossy())
    )
}

/// Moves the staged outputs of `job_id` from `ssh_host` (`~/<remote_outputs_stage_rel>`) into
/// `dest` with rsync over the multiplexed SSH connection, then removes the remote stage.
/// Returns `Ok(false)` when the job staged no outputs.
pub fn fetch_remote_outputs(
    ssh_host: &str,
    control_dir: &Path,
    repo_slug: &str,
    job_id: &str,
    dest: &Path,
    timeout: Duration,
) -> Result<bool, SourceError> {
    let stage_rel = remote_outputs_stage_rel(repo_slug, job_id);
    let stage_q = shell_quote(&stage_rel);
    let transport = Transport::Ssh {
        host: ssh_host.to_owned(),
        control_dir: control_dir.to_path_buf(),
        extra_opts: Vec::new(),
    };
    let probe_script = format!("cd \"$HOME\" && [ -d {stage_q} ] && echo staged || true");
    let probe = transport
        .run(
            &["sh", "-c", &probe_script],
            None,
            None,
            timeout.min(Duration::from_secs(30)),
        )
        .map_err(|e| SourceError::Git(format!("probe job outputs on {ssh_host}: {e}")))?;
    if !probe.stdout.contains("staged") {
        return Ok(false);
    }
    std::fs::create_dir_all(dest).map_err(|e| SourceError::Git(e.to_string()))?;
    let out = Command::new("rsync")
        .args(["-a", "-e", &multiplexed_ssh_command(control_dir)])
        .arg(format!("{ssh_host}:{stage_rel}/"))
        .arg(format!("{}/", dest.display()))
        .output()
        .map_err(|e| SourceError::Git(format!("spawn rsync from {ssh_host}: {e}")))?;
    if !out.status.success() {
        return Err(SourceError::Git(format!(
            "rsync job outputs from {ssh_host}:{stage_rel} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let cleanup = format!("cd \"$HOME\" && rm -rf {stage_q}");
    let _ = transport.run(
        &["sh", "-c", &cleanup],
        None,
        None,
        timeout.min(Duration::from_secs(30)),
    );
    Ok(true)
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
        "export DOTNET_CLI_USE_MSBUILD_SERVER=\"${{DOTNET_CLI_USE_MSBUILD_SERVER:-0}}\""
    );
    let _ = writeln!(
        script,
        "export DOTNET_CLI_TELEMETRY_OPTOUT=\"${{DOTNET_CLI_TELEMETRY_OPTOUT:-1}}\""
    );
    let _ = writeln!(
        script,
        "export MSBUILDDISABLENODEREUSE=\"${{MSBUILDDISABLENODEREUSE:-1}}\""
    );
    let _ = writeln!(
        script,
        "export DOTNET_SKIP_FIRST_TIME_EXPERIENCE=\"${{DOTNET_SKIP_FIRST_TIME_EXPERIENCE:-1}}\""
    );
    let _ = writeln!(script, "export DOTNET_NOLOGO=\"${{DOTNET_NOLOGO:-1}}\"");
    let _ = writeln!(
        script,
        "export UseSharedCompilation=\"${{UseSharedCompilation:-false}}\""
    );
    let _ = writeln!(
        script,
        "export NUGET_PACKAGES=\"${{NUGET_PACKAGES:-$HOME/.nuget/packages}}\""
    );
    let _ = writeln!(
        script,
        "export PLAYWRIGHT_BROWSERS_PATH=\"${{PLAYWRIGHT_BROWSERS_PATH:-$HOME/.cache/ms-playwright}}\""
    );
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
    let _ = writeln!(s, "fleet_hydrate_bun_dir() {{");
    let _ = writeln!(s, "  local rel_dir=\"$1\"");
    let _ = writeln!(s, "  local abs_dir=\"$PWD\"");
    let _ = writeln!(
        s,
        "  if [ \"$rel_dir\" != \".\" ]; then abs_dir=\"$PWD/$rel_dir\"; fi"
    );
    let _ = writeln!(
        s,
        "  if [ ! -f \"$abs_dir/package.json\" ] || {{ [ ! -f \"$abs_dir/bun.lock\" ] && [ ! -f \"$abs_dir/bun.lockb\" ]; }} || [ -e \"$abs_dir/node_modules\" ]; then return 0; fi"
    );
    let _ = writeln!(s, "  local BUN_LOCK=\"bun.lockb\"");
    let _ = writeln!(
        s,
        "  if [ -f \"$abs_dir/bun.lock\" ]; then BUN_LOCK=\"bun.lock\"; fi"
    );
    let _ = writeln!(
        s,
        "  local BUN_HASH=\"$(cd \"$abs_dir\" && sha256sum package.json \"$BUN_LOCK\" | sha256sum | cut -d' ' -f1)\""
    );
    for line in bun_deps_root_setup.lines() {
        let _ = writeln!(s, "  {line}");
    }
    let _ = writeln!(s, "  mkdir -p \"$BUN_DEPS_ROOT\"");
    let _ = writeln!(s, "  local BUN_CACHE=\"$BUN_DEPS_ROOT/$BUN_HASH\"");
    let _ = writeln!(s, "  exec 8>\"$BUN_CACHE.lock\"");
    let _ = writeln!(s, "  flock -w {wait_s} 8");
    let _ = writeln!(
        s,
        "  if [ ! -d \"$BUN_CACHE/node_modules\" ] || [ ! -f \"$BUN_CACHE/.ok\" ]; then"
    );
    let _ = writeln!(s, "    local BUN_TMP=\"$BUN_CACHE.tmp.$$\"");
    let _ = writeln!(s, "    local BUN_LOG=\"$BUN_TMP.log\"");
    let _ = writeln!(s, "    rm -rf \"$BUN_TMP\" \"$BUN_LOG\" \"$BUN_CACHE\"");
    let _ = writeln!(s, "    mkdir -p \"$BUN_TMP\"");
    let _ = writeln!(
        s,
        "    cp \"$abs_dir/package.json\" \"$abs_dir/$BUN_LOCK\" \"$BUN_TMP/\""
    );
    let _ = writeln!(
        s,
        "    if [ -f \"$abs_dir/bunfig.toml\" ]; then cp \"$abs_dir/bunfig.toml\" \"$BUN_TMP/\"; fi"
    );
    let _ = writeln!(
        s,
        "    if [ -d \"$abs_dir/patches\" ]; then cp -R \"$abs_dir/patches\" \"$BUN_TMP/\"; fi"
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
    let _ = writeln!(s, "      local BUN_RC=$?");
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
        "  ln -sfn \"$BUN_CACHE/node_modules\" \"$abs_dir/node_modules\""
    );
    let _ = writeln!(s, "  export PATH=\"$abs_dir/node_modules/.bin:$PATH\"");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s, "if command -v bun >/dev/null 2>&1; then");
    let _ = writeln!(s, "  fleet_hydrate_bun_dir \".\"");
    let _ = writeln!(
        s,
        "  for _bun_pkg in */package.json; do [ -f \"$_bun_pkg\" ] && fleet_hydrate_bun_dir \"${{_bun_pkg%/package.json}}\"; done"
    );
    let _ = writeln!(s, "fi");
    s
}

/// Upper bound for the total size of copied job outputs (1 GiB). Larger output sets are skipped
/// with one stderr line instead of filling the caller disk.
pub const JOB_OUTPUTS_MAX_KB: u64 = 1_048_576;

/// Directory name, below the caller repository root, that receives per-job outputs.
pub const JOB_OUTPUTS_DIR: &str = ".fleet-outputs";

/// `job.toml` `[outputs].paths` entries to copy out of the job worktree, plus the shell
/// expression of the directory that receives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputsCopy {
    pub patterns: Vec<String>,
    /// Shell expression (already quoted where needed) for the destination directory.
    pub dest_expr: String,
}

/// Keeps only relative output patterns made of safe path and glob characters. Strips trailing
/// `/` and a leading `./`. Rejects absolute paths, `.`/`..` segments, and shell metacharacters.
#[must_use]
pub fn sanitize_output_patterns(raw: &[String]) -> Vec<String> {
    raw.iter()
        .filter_map(|p| {
            let t = p.trim().trim_end_matches('/');
            let t = t.strip_prefix("./").unwrap_or(t);
            let safe_chars = t.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '.' | '_' | '-' | '/' | '*' | '?' | '@' | '+' | ',' | '=')
            });
            let ok = !t.is_empty()
                && !t.starts_with('/')
                && safe_chars
                && t.split('/')
                    .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
            ok.then(|| t.to_owned())
        })
        .collect()
}

/// Reads `[outputs].paths` from `job.toml` at the job revision (`git show <head>:job.toml`).
/// Returns an empty list when the file or the section is missing, and an error when `job.toml`
/// is not valid TOML.
pub fn load_job_output_patterns(spec: &GitMirrorSpec) -> Result<Vec<String>, SourceError> {
    let mirror_s = spec.mirror_path.to_string_lossy();
    let obj = format!("{}:job.toml", spec.head_sha);
    let Ok(out) = Transport::Local.run(
        &["git", "-C", &mirror_s, "show", &obj],
        None,
        None,
        Duration::from_secs(10),
    ) else {
        return Ok(Vec::new());
    };
    if out.code != 0 {
        return Ok(Vec::new());
    }
    JobOutputsSection::from_job_toml(&out.stdout)
        .map(|section| sanitize_output_patterns(&section.paths))
        .map_err(|err| SourceError::Git(format!("job.toml [outputs]: {err}")))
}

/// Resolves the caller-side folder for a job's outputs: `<repo>/.fleet-outputs/<job_id>` when
/// `--git-mirror` points at a repository with a work tree, else `<fallback_root>/<job_id>`
/// (bare mirrors).
#[must_use]
pub fn resolve_local_outputs_dir(
    spec: &GitMirrorSpec,
    fallback_root: &Path,
    job_id: &str,
) -> PathBuf {
    let safe_id = sanitize_repo_slug(job_id);
    let mirror_s = spec.mirror_path.to_string_lossy();
    let toplevel = Transport::Local
        .run(
            &["git", "-C", &mirror_s, "rev-parse", "--show-toplevel"],
            None,
            None,
            Duration::from_secs(10),
        )
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout.trim().to_owned())
        .filter(|t| !t.is_empty());
    toplevel.map_or_else(
        || fallback_root.join(&safe_id),
        |root| PathBuf::from(root).join(JOB_OUTPUTS_DIR).join(&safe_id),
    )
}

/// Creates the parent `.fleet-outputs/` with a self-ignoring `.gitignore`, so copied outputs
/// never show as untracked files in the caller repository.
pub fn prepare_local_outputs_parent(dest: &Path) -> std::io::Result<()> {
    let Some(parent) = dest.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent)?;
    if parent.file_name().is_some_and(|n| n == JOB_OUTPUTS_DIR) {
        let ignore = parent.join(".gitignore");
        if !ignore.exists() {
            std::fs::write(ignore, "*\n")?;
        }
    }
    Ok(())
}

/// Remote staging directory (relative to remote `$HOME`) for a job's outputs.
#[must_use]
pub fn remote_outputs_stage_rel(repo_slug: &str, job_id: &str) -> String {
    format!(
        ".cache/fleet-git/{repo_slug}/outputs/{}",
        sanitize_repo_slug(job_id)
    )
}

/// Counts regular files below `dir` (0 when it does not exist).
#[must_use]
pub fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => count_files(&e.path()),
            Ok(_) => 1,
            Err(_) => 0,
        })
        .sum()
}

/// Shell function `fleet_copy_outputs SRC DEST`: copies each existing pattern match below SRC
/// into DEST with the same relative layout. Missing paths are skipped; output sets over
/// [`JOB_OUTPUTS_MAX_KB`] are skipped with one stderr line. Never fails the job.
fn build_outputs_copy_fn(patterns: &[String]) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "fleet_copy_outputs() {{");
    let _ = writeln!(s, "  ( set +e");
    let _ = writeln!(s, "    cd \"$1\" 2>/dev/null || exit 0");
    let _ = writeln!(s, "    shopt -s nullglob globstar");
    let _ = writeln!(s, "    FOUND=()");
    let _ = writeln!(
        s,
        "    for p in {}; do [ -e \"$p\" ] && FOUND+=(\"$p\"); done",
        patterns.join(" ")
    );
    let _ = writeln!(s, "    [ \"${{#FOUND[@]}}\" -gt 0 ] || exit 0");
    let _ = writeln!(
        s,
        "    KB=\"$(du -sk \"${{FOUND[@]}}\" 2>/dev/null | awk '{{s+=$1}} END {{print s+0}}')\""
    );
    let _ = writeln!(
        s,
        "    if [ \"$KB\" -gt {JOB_OUTPUTS_MAX_KB} ]; then echo \"fleet: job outputs ${{KB}}KB exceed {JOB_OUTPUTS_MAX_KB}KB limit; not copied\" >&2; exit 0; fi"
    );
    let _ = writeln!(s, "    mkdir -p \"$2\" || exit 0");
    let _ = writeln!(
        s,
        "    tar -cf - \"${{FOUND[@]}}\" 2>/dev/null | tar -xf - -C \"$2\" 2>/dev/null"
    );
    let _ = writeln!(s, "    exit 0 )");
    let _ = writeln!(s, "}}");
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
    outputs: Option<&OutputsCopy>,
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
    if let Some(o) = outputs.filter(|o| !o.patterns.is_empty()) {
        // Copy outputs out of $WT before removal, on success and failure; keep CMD's exit code.
        script.push_str(&build_outputs_copy_fn(&o.patterns));
        let _ = writeln!(
            script,
            "cleanup_wt() {{ rc=$?; if [ -n \"${{WT:-}}\" ]; then fleet_copy_outputs \"$WT\" {}; rm -rf \"$WT\" 2>/dev/null || true; fi; exit \"$rc\"; }}",
            o.dest_expr
        );
    } else {
        let _ = writeln!(
            script,
            "cleanup_wt() {{ [ -n \"${{WT:-}}\" ] && rm -rf \"$WT\" 2>/dev/null || true; }}"
        );
    }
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
pub fn build_local_git_wrapper_command(
    spec: &GitMirrorSpec,
    command: &[String],
    outputs: Option<&OutputsCopy>,
) -> Vec<String> {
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
    if let Some(o) = outputs.filter(|o| !o.patterns.is_empty()) {
        // No `exec`: the EXIT trap copies outputs after CMD ends and keeps CMD's exit code.
        script.push_str(&build_outputs_copy_fn(&o.patterns));
        let _ = writeln!(script, "FLEET_JOB_SRC=\"$PWD\"");
        let _ = writeln!(
            script,
            "fleet_job_exit() {{ rc=$?; fleet_copy_outputs \"$FLEET_JOB_SRC\" {}; exit \"$rc\"; }}",
            o.dest_expr
        );
        let _ = writeln!(script, "trap fleet_job_exit EXIT");
        let _ = write!(script, "{}", quote_argv(command));
    } else {
        let _ = write!(script, "exec {}", quote_argv(command));
    }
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
        let wrapped = build_remote_git_wrapper_command(&head_spec, &cmd1, 120, None);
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

        let remote_wrapped = build_remote_git_wrapper_command(&spec, &cmd, 120, None);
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

        let local_wrapped = build_local_git_wrapper_command(&spec, &cmd, None);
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
        let wrapped_run = build_remote_git_wrapper_command(&head_spec, &probe_cmd, 30, None);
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

    fn git_ok(args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
        let out = Transport::Local.run(args, None, None, Duration::from_secs(10))?;
        assert_eq!(out.code, 0, "{args:?} failed: {}", out.stderr);
        Ok(())
    }

    #[test]
    fn job_outputs_patterns_and_caller_dir_resolution() -> Result<(), Box<dyn std::error::Error>> {
        // Lenient parse: unknown tables such as `[runner]` do not hide `[outputs]`.
        let toml_src = "schema = 1\n[app]\nname = \"x\"\n[runner]\nkind = \"y\"\n\
                        [outputs]\npaths = [\"ui/test-results/\", \"./reports/**/*.png\", \"/etc\", \"../up\", \"a;rm -rf ~\", \"\"]\n";
        let section = JobOutputsSection::from_job_toml(toml_src)?;
        assert_eq!(
            sanitize_output_patterns(&section.paths),
            vec!["ui/test-results".to_owned(), "reports/**/*.png".to_owned()]
        );

        let dir = tempfile::tempdir()?;
        let src = dir.path().join("caller-repo");
        init_sample_repo(&src)?;
        let src_s = src.to_string_lossy().into_owned();
        std::fs::write(src.join("job.toml"), toml_src)?;
        git_ok(&["git", "-C", &src_s, "add", "job.toml"])?;
        git_ok(&[
            "git",
            "-C",
            &src_s,
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "job.toml",
        ])?;
        let spec = resolve_git_mirror(&src_s, Some("HEAD"), None, None)?;
        assert_eq!(
            load_job_output_patterns(&spec)?,
            vec!["ui/test-results".to_owned(), "reports/**/*.png".to_owned()]
        );
        let no_toml = resolve_git_mirror(&src_s, Some("HEAD~1"), None, None)?;
        assert_eq!(load_job_output_patterns(&no_toml)?, Vec::<String>::new());

        // Work-tree repo: <toplevel>/.fleet-outputs/<job id>, self-ignored by git.
        let fallback = dir.path().join("state/outputs");
        let dest = resolve_local_outputs_dir(&spec, &fallback, "job-42");
        assert_eq!(
            dest,
            std::fs::canonicalize(&src)?
                .join(".fleet-outputs")
                .join("job-42")
        );
        prepare_local_outputs_parent(&dest)?;
        std::fs::create_dir_all(&dest)?;
        std::fs::write(dest.join("probe.txt"), "x")?;
        let status = Transport::Local.run(
            &["git", "-C", &src_s, "status", "--porcelain"],
            None,
            None,
            Duration::from_secs(10),
        )?;
        assert_eq!(status.stdout.trim(), "", "outputs must not dirty the repo");

        // Bare mirror: no work tree, so the fallback state folder is used.
        let bare = dir.path().join("bare.git");
        let bare_s = bare.to_string_lossy().into_owned();
        git_ok(&["git", "clone", "-q", "--bare", &src_s, &bare_s])?;
        let bare_spec = resolve_git_mirror(&bare_s, Some("HEAD"), None, None)?;
        assert_eq!(
            resolve_local_outputs_dir(&bare_spec, &fallback, "job-42"),
            fallback.join("job-42")
        );
        assert_eq!(
            remote_outputs_stage_rel("caller-repo", "job-42"),
            ".cache/fleet-git/caller-repo/outputs/job-42"
        );
        Ok(())
    }

    #[test]
    fn wrappers_copy_outputs_before_cleanup_and_keep_exit_code()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("my-app");
        init_sample_repo(&src)?;
        let src_s = src.to_string_lossy().into_owned();
        let spec = resolve_git_mirror(&src_s, Some("HEAD"), None, None)?;

        let fake_home = dir.path().join("fake-home");
        let bare = fake_home.join(".cache/fleet-git/my-app/mirror.git");
        std::fs::create_dir_all(&bare)?;
        let bare_s = bare.to_string_lossy().into_owned();
        git_ok(&["git", "init", "--bare", "-q", &bare_s])?;
        git_ok(&[
            "git",
            "-C",
            &src_s,
            "push",
            "-q",
            &bare_s,
            &format!("{}:refs/fleet/heads/{}", spec.head_sha, spec.head_sha),
        ])?;

        let patterns = vec![
            "ui/test-results".to_owned(),
            "reports/**/*.png".to_owned(),
            "missing/dir".to_owned(),
        ];
        let cmd = vec![
            "bash".to_owned(),
            "-c".to_owned(),
            "mkdir -p ui/test-results/run reports/a/b && echo ok > ui/test-results/run/probe.txt \
             && echo png > reports/a/b/shot.png && echo skip > reports/a/b/skip.txt && exit 3"
                .to_owned(),
        ];

        // No outputs requested: the wrapper has no copy step.
        let plain = build_remote_git_wrapper_command(&spec, &cmd, 30, None);
        assert!(!plain[2].contains("fleet_copy_outputs"));

        // Remote wrapper: outputs land in the stage dir with relative layout; CMD's code 3 is kept
        // and the worktree is still removed.
        let stage = remote_outputs_stage_rel(&spec.repo_slug, "job-7");
        let remote = OutputsCopy {
            patterns: patterns.clone(),
            dest_expr: format!("\"$HOME\"/{}", shell_quote(&stage)),
        };
        let wrapped = build_remote_git_wrapper_command(&spec, &cmd, 30, Some(&remote));
        assert!(wrapped[2].contains(&JOB_OUTPUTS_MAX_KB.to_string()));
        let res = Command::new(&wrapped[0])
            .args(&wrapped[1..])
            .env("HOME", &fake_home)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("SCCACHE_DIR")
            .output()?;
        assert_eq!(
            res.status.code(),
            Some(3),
            "stderr={}",
            String::from_utf8_lossy(&res.stderr)
        );
        let staged = fake_home.join(&stage);
        assert_eq!(
            std::fs::read_to_string(staged.join("ui/test-results/run/probe.txt"))?,
            "ok\n"
        );
        assert_eq!(
            std::fs::read_to_string(staged.join("reports/a/b/shot.png"))?,
            "png\n"
        );
        assert!(!staged.join("reports/a/b/skip.txt").exists());
        assert!(!staged.join("missing").exists());
        let runs = fake_home.join(".cache/fleet-git/my-app/runs");
        assert_eq!(
            std::fs::read_dir(&runs)?.count(),
            0,
            "worktree must be removed"
        );

        // Local wrapper: copies straight into the caller folder and keeps the exit code.
        let wt = EphemeralWorktree::create(&spec, &dir.path().join("wts"), "job-8")?;
        let local_dest = dir.path().join("caller/.fleet-outputs/job-8");
        let local = OutputsCopy {
            patterns,
            dest_expr: shell_quote(&local_dest.to_string_lossy()),
        };
        let local_wrapped = build_local_git_wrapper_command(&spec, &cmd, Some(&local));
        let res = Command::new(&local_wrapped[0])
            .args(&local_wrapped[1..])
            .current_dir(wt.path())
            .env("HOME", &fake_home)
            .output()?;
        assert_eq!(res.status.code(), Some(3));
        assert_eq!(
            std::fs::read_to_string(local_dest.join("ui/test-results/run/probe.txt"))?,
            "ok\n"
        );
        assert_eq!(count_files(&local_dest), 2);
        Ok(())
    }

    #[test]
    fn canonical_repo_slug_unifies_mixed_case_and_worktrees_and_cache_key_strips_ephemeral_env()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mixed = dir.path().join("MixedCaseApp");
        init_sample_repo(&mixed)?;
        let wt = mixed.join(".worktrees/feat-draw");
        let mixed_s = mixed.to_string_lossy().into_owned();
        let wt_s = wt.to_string_lossy().into_owned();
        let out = Transport::Local.run(
            &[
                "git", "-C", &mixed_s, "worktree", "add", "--detach", &wt_s, "HEAD",
            ],
            None,
            None,
            Duration::from_secs(10),
        )?;
        assert_eq!(out.code, 0, "git worktree add failed: {}", out.stderr);

        assert_eq!(resolve_canonical_repo_slug(&mixed, None), "mixedcaseapp");
        assert_eq!(resolve_canonical_repo_slug(&wt, None), "mixedcaseapp");
        assert_eq!(
            resolve_canonical_repo_slug(&wt, Some("MixedCaseApp")),
            "mixedcaseapp"
        );

        let spec = resolve_git_mirror(&wt_s, Some("HEAD"), None, None)?;
        assert_eq!(spec.repo_slug, "mixedcaseapp");

        let bare_cmd = vec!["pytest".to_owned(), "-q".to_owned()];
        let env_cmd_1 = vec![
            "env".to_owned(),
            "JOB_TASK=run-1000-111".to_owned(),
            "FLEET_TRACE_ID=t-aaa".to_owned(),
            "pytest".to_owned(),
            "-q".to_owned(),
        ];
        let env_cmd_2 = vec![
            "env".to_owned(),
            "JOB_TASK=run-2000-222".to_owned(),
            "FLEET_TRACE_ID=t-bbb".to_owned(),
            "pytest".to_owned(),
            "-q".to_owned(),
        ];
        let env_cmd_strict = vec![
            "env".to_owned(),
            "JOB_TASK=run-3000-333".to_owned(),
            "STRICT=1".to_owned(),
            "pytest".to_owned(),
            "-q".to_owned(),
        ];
        let k_bare = derive_git_cache_key(None, &spec, &bare_cmd);
        let k_env1 = derive_git_cache_key(None, &spec, &env_cmd_1);
        let k_env2 = derive_git_cache_key(None, &spec, &env_cmd_2);
        let k_strict = derive_git_cache_key(None, &spec, &env_cmd_strict);
        assert_eq!(k_bare, k_env1);
        assert_eq!(k_env1, k_env2);
        assert_ne!(k_bare, k_strict);
        Ok(())
    }

    #[test]
    fn subproject_ui_node_modules_lockhash_hydration_and_playwright_env_work_in_wrapper()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let src = dir.path().join("AcmeWebApp");
        std::fs::create_dir_all(src.join("ui"))?;
        std::fs::write(src.join("ui/package.json"), "{\"name\":\"ui\"}\n")?;
        std::fs::write(src.join("ui/bun.lock"), "lock-v1\n")?;
        init_sample_repo(&src)?;
        let src_s = src.to_string_lossy().into_owned();
        for args in [
            vec!["git", "-C", &src_s, "add", "ui/package.json", "ui/bun.lock"],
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
                "Add ui bun project",
            ],
        ] {
            let out = Transport::Local.run(&args, None, None, Duration::from_secs(10))?;
            assert_eq!(out.code, 0, "git failed: {}", out.stderr);
        }

        let spec = resolve_git_mirror(&src_s, Some("HEAD"), None, None)?;
        assert_eq!(spec.repo_slug, "acmewebapp");

        let fake_home = dir.path().join("fake-home");
        let fake_bin = fake_home.join(".local/bin");
        std::fs::create_dir_all(&fake_bin)?;
        let install_log = dir.path().join("bun-install.log");
        let bun_shim = fake_bin.join("bun");
        std::fs::write(
            &bun_shim,
            format!(
                "#!/bin/sh\necho install >> '{}'\nmkdir -p node_modules/.bin\n",
                install_log.display()
            ),
        )?;
        std::fs::set_permissions(&bun_shim, std::fs::Permissions::from_mode(0o755))?;

        let probe_cmd = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "test -L ui/node_modules && printf '%s:%s:%s:%s:%s:%s:%s:%s' \"$PLAYWRIGHT_BROWSERS_PATH\" \"$DOTNET_CLI_USE_MSBUILD_SERVER\" \"$DOTNET_CLI_TELEMETRY_OPTOUT\" \"$MSBUILDDISABLENODEREUSE\" \"$DOTNET_SKIP_FIRST_TIME_EXPERIENCE\" \"$DOTNET_NOLOGO\" \"$UseSharedCompilation\" \"$NUGET_PACKAGES\"".to_owned(),
        ];
        let wrapped = build_local_git_wrapper_command(&spec, &probe_cmd, None);

        // First run hydrates ui/node_modules via lockhash cache; second run reuses it without re-installing.
        for label in ["run-1", "run-2"] {
            let wt = EphemeralWorktree::create(&spec, &dir.path().join("git-worktrees"), label)?;
            let out = Command::new(&wrapped[0])
                .args(&wrapped[1..])
                .current_dir(wt.path())
                .env("HOME", &fake_home)
                .env_remove("PLAYWRIGHT_BROWSERS_PATH")
                .env_remove("DOTNET_CLI_USE_MSBUILD_SERVER")
                .env_remove("DOTNET_CLI_TELEMETRY_OPTOUT")
                .env_remove("MSBUILDDISABLENODEREUSE")
                .env_remove("DOTNET_SKIP_FIRST_TIME_EXPERIENCE")
                .env_remove("DOTNET_NOLOGO")
                .env_remove("UseSharedCompilation")
                .env_remove("NUGET_PACKAGES")
                .output()?;
            assert!(
                out.status.success(),
                "{label} failed: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            let expected = format!(
                "{}/.cache/ms-playwright:0:1:1:1:1:false:{}/.nuget/packages",
                fake_home.display(),
                fake_home.display()
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        }

        let installs = std::fs::read_to_string(&install_log)?;
        assert_eq!(
            installs.lines().count(),
            1,
            "second worktree must hit lockhash ui/node_modules cache without running bun install again"
        );
        Ok(())
    }
}
