#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fleet_adapters::agent_client::{
    ClientProfile, ClientRegistry, LaunchArgv, ProfileLaunchRequest, build_profile_launch_argv,
    build_profile_launch_argv_typed,
};
use fleet_adapters::alert::SystemAlertSink;
use fleet_adapters::clock::{Clock, SystemClock};
use fleet_adapters::entitlement::SystemEntitlementProbe;
use fleet_adapters::session_host::{AgentStatus, SessionHost, SessionInfo, SessionLiveness};
use fleet_adapters::workspace_trust::TrustEnv;
use fleet_core::entitlement::{FallbackMode, FallbackResolution};
use fleet_core::owner::{OwnerPolicy, PaneContext};
use fleet_core::paths::expand_tilde;
use fleet_core::state::{JobRecord, JobState};
use fleet_dispatch::launch::{
    CoordinatedSpawnRequest, execute_spawn_with_fallback, preview_launch_resolution,
};
use fleet_dispatch::worktree;
use fleet_store::FleetStore;

use crate::commands;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SpawnRole {
    #[default]
    Worker,
    SpaceLead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FallbackPolicy {
    #[default]
    AllowSubscriptionFallback,
    FailFast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SpeedMode {
    #[default]
    Standard,
    Fast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BriefLintPolicy {
    #[default]
    Enforce,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TabRetention {
    #[default]
    AutoCloseOnDeliver,
    KeepOpen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ParentLinkPolicy {
    #[default]
    InheritCaller,
    DetachedRoot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CheckoutPolicy {
    #[default]
    ProtectOwner,
    AllowOwner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum VisibilityMode {
    #[default]
    VisibleTab,
    HiddenBackground,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum RunMode {
    #[default]
    Execute,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum OutputFormat {
    #[default]
    Human,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CloseScope {
    #[default]
    ExplicitOnly,
    DoneChildren,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CloseGuard {
    #[default]
    EnforceOwnershipAndStatus,
    ForceOverride,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeSpec {
    pub(crate) repo: String,
    pub(crate) base_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct InlineBriefInput {
    pub(crate) goal: Option<String>,
    pub(crate) done: Option<String>,
    pub(crate) inputs: Vec<String>,
    pub(crate) owns: Option<String>,
    pub(crate) timebox: Option<String>,
}

impl InlineBriefInput {
    pub(crate) fn is_present(&self) -> bool {
        self.goal.is_some()
            || self.done.is_some()
            || !self.inputs.is_empty()
            || self.owns.is_some()
            || self.timebox.is_some()
    }
}

pub(crate) struct SpawnOpts {
    pub(crate) name: String,
    pub(crate) cwd: Option<String>,
    pub(crate) worktree: Option<WorktreeSpec>,
    pub(crate) space: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) account: Option<String>,
    pub(crate) fallback: FallbackPolicy,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) speed: SpeedMode,
    pub(crate) reason: String,
    pub(crate) job_class: Option<String>,
    pub(crate) task: Option<String>,
    pub(crate) task_file: Option<String>,
    pub(crate) inline_brief: InlineBriefInput,
    pub(crate) brief_lint: BriefLintPolicy,
    pub(crate) tab_retention: TabRetention,
    pub(crate) repo: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) parent_link: ParentLinkPolicy,
    pub(crate) role: SpawnRole,
    pub(crate) checkout_policy: CheckoutPolicy,
    pub(crate) visibility: VisibilityMode,
    pub(crate) run_mode: RunMode,
    pub(crate) output: OutputFormat,
    pub(crate) extra_args: Vec<String>,
}

pub(crate) struct AttachOpts {
    pub(crate) terminals: Vec<String>,
    pub(crate) space: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) orphans: bool,
    pub(crate) json: bool,
}

pub(crate) struct CloseOpts {
    pub(crate) terminals: Vec<String>,
    pub(crate) scope: CloseScope,
    pub(crate) keep_open: Vec<String>,
    pub(crate) space: Option<String>,
    pub(crate) guard: CloseGuard,
    pub(crate) run_mode: RunMode,
    pub(crate) output: OutputFormat,
}

pub(crate) struct LeadTransferOpts {
    pub(crate) handoff: String,
    pub(crate) space: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
}

/// Session label marking a worker tab to stay open on `fleet deliver` and `fleet close --done`.
pub(crate) const KEEP_OPEN_LABEL_KEY: &str = "fleet.keep_open";

const fn status_str(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Working => "working",
        AgentStatus::Blocked => "blocked",
        AgentStatus::Idle => "idle",
        AgentStatus::Done => "done",
        AgentStatus::Unknown => "unknown",
    }
}

fn sanitize_osc_field(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !c.is_control() && c != ';' && c != '\x1b' && c != '\x07')
        .collect()
}

/// Formats an OSC 7577 resume-metadata escape sequence for clients that advertise resume support
/// via `ClientProfile::resume_subcommand` or `ClientProfile::resume_flag`.
pub(crate) fn format_osc_7577_resume_metadata(
    profile: &ClientProfile,
    session_id: &str,
    cwd: &Path,
) -> Option<String> {
    let flag = profile.resume_flag.trim();
    if !profile.resume_subcommand && flag.is_empty() {
        return None;
    }
    let exe = sanitize_osc_field(&profile.executable);
    let client = sanitize_osc_field(&profile.id);
    let sid = sanitize_osc_field(session_id);
    let dir = sanitize_osc_field(&cwd.to_string_lossy());
    if exe.is_empty() || sid.is_empty() {
        return None;
    }
    let resume_cmd = if profile.resume_subcommand {
        format!("{exe} resume")
    } else {
        format!("{exe} {}", sanitize_osc_field(flag))
    };
    Some(format!(
        "\x1b]7577;client={client};session={sid};cwd={dir};resume={resume_cmd}\x07"
    ))
}

fn display_name(session: &SessionInfo) -> &str {
    if session.label.is_empty() {
        "-"
    } else {
        &session.label
    }
}

fn open_done_children(
    sessions: &[SessionInfo],
    caller: &str,
    exclude_id: &str,
) -> Vec<SessionInfo> {
    sessions
        .iter()
        .filter(|s| {
            s.id != exclude_id
                && s.parent_id.as_deref() == Some(caller)
                && s.status == AgentStatus::Done
        })
        .cloned()
        .collect()
}

fn find_open_done_children(
    host: &dyn SessionHost,
    caller: &str,
    exclude_id: &str,
) -> Vec<SessionInfo> {
    let Ok(sessions) = host.list_sessions() else {
        return Vec::new();
    };
    open_done_children(&sessions, caller, exclude_id)
}

fn format_done_children_reminder(done: &[SessionInfo]) -> Option<String> {
    if done.is_empty() {
        return None;
    }
    let ids: Vec<&str> = done.iter().map(|s| s.id.as_str()).collect();
    let noun = if done.len() == 1 { "tab" } else { "tabs" };
    Some(format!(
        "Note: {} done child {} still open ({}); close accepted ones with `fleet close <id>...` or `fleet close --done`.",
        done.len(),
        noun,
        ids.join(", "),
    ))
}

fn is_parent_token_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ')' | ']' | ',' | ';' | ':')
}

fn prompt_already_has_parent_send(prompt: &str, parent: &str) -> bool {
    for line in prompt.lines() {
        let tokens: Vec<&str> = line
            .split(is_parent_token_boundary)
            .filter(|t| !t.is_empty())
            .collect();
        for (idx, tok) in tokens.iter().enumerate() {
            if *tok != "hc" {
                continue;
            }
            if tokens.get(idx + 1) != Some(&"send") {
                continue;
            }
            let mut target_idx = idx + 2;
            while let Some(arg) = tokens.get(target_idx) {
                if arg.starts_with('-') {
                    target_idx += 1;
                } else {
                    if *arg == parent {
                        return true;
                    }
                    break;
                }
            }
        }
    }
    false
}

/// Ensures every worker spawned by a lead receives the literal `hc send <parent>` command
/// even if the lead omitted it from the brief.
pub(crate) fn ensure_parent_report_instruction(
    prompt: Option<String>,
    parent_session: Option<&str>,
) -> Option<String> {
    let prompt = prompt?;
    let parent = parent_session.map(str::trim).filter(|s| !s.is_empty());
    let Some(parent) = parent else {
        return Some(prompt);
    };
    if prompt_already_has_parent_send(&prompt, parent) {
        return Some(prompt);
    }
    let sep = if prompt.ends_with('\n') { "\n" } else { "\n\n" };
    Some(format!(
        "{prompt}{sep}When done or blocked, notify the lead immediately:\nhc send {parent} \"<one-line summary> <report path>\""
    ))
}
pub(crate) fn load_child_default(
    client_id: &str,
    configured_path: Option<&str>,
) -> (Option<String>, Option<String>) {
    let mut candidates = Vec::new();
    if let Some(custom) = configured_path.map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(expand_tilde(custom));
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    candidates.push(PathBuf::from(&home).join(".config/fleet/child-defaults.json"));
    for path in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        if let Some(entry) = val.get(client_id).and_then(|v| v.as_object()) {
            let model = entry
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let effort = entry
                .get("effort")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            return (model, effort);
        }
    }
    (None, None)
}

fn pick_client_profile(
    registry: &ClientRegistry,
    explicit: Option<&str>,
    host: &dyn SessionHost,
    caller_session: Option<&str>,
) -> Result<ClientProfile> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(registry.resolve(name)?);
    }
    if let Some(caller) = caller_session
        && let Some(detected) = host.current_client(caller)
        && let Some(profile) = registry.lookup(&detected)
    {
        return Ok(profile);
    }
    for profile in registry.list() {
        if commands::probe_tool(&profile.executable) {
            return Ok(profile.clone());
        }
    }
    bail!("no coding agent CLI detected on PATH; pass --client <name>")
}

fn is_registered_git_worktree(repo_root: &Path, candidate: &Path) -> bool {
    let out = std::process::Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "worktree",
            "list",
            "--porcelain",
        ])
        .output();
    let Ok(out) = out else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let cand_canon = worktree::canonical_path_for_policy(candidate);
    let repo_canon = worktree::canonical_path_for_policy(repo_root);
    if cand_canon == repo_canon {
        return false;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        if let Some(wt_path) = line.strip_prefix("worktree ")
            && worktree::canonical_path_for_policy(Path::new(wt_path.trim())) == cand_canon
        {
            return true;
        }
    }
    false
}

fn infer_repo_name(explicit: Option<&str>, cwd: &Path) -> String {
    if let Some(repo) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return repo.to_owned();
    }
    if let Ok(out) = std::process::Command::new("git")
        .args(["-C", &cwd.to_string_lossy(), "rev-parse", "--show-toplevel"])
        .output()
        && out.status.success()
    {
        let top = String::from_utf8_lossy(&out.stdout);
        let top_trimmed = top.trim();
        if !top_trimmed.is_empty()
            && let Some(base) = Path::new(top_trimmed)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
        {
            return base.to_owned();
        }
    }
    cwd.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "workspace".to_owned(), str::to_owned)
}

fn infer_branch_name(explicit: Option<&str>, cwd: &Path, fallback_name: &str) -> String {
    if let Some(branch) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return branch.to_owned();
    }
    for args in [
        [
            "-C",
            &cwd.to_string_lossy(),
            "symbolic-ref",
            "--short",
            "HEAD",
        ]
        .as_slice(),
        [
            "-C",
            &cwd.to_string_lossy(),
            "rev-parse",
            "--abbrev-ref",
            "HEAD",
        ]
        .as_slice(),
    ] {
        if let Ok(out) = std::process::Command::new("git").args(args).output()
            && out.status.success()
        {
            let br = String::from_utf8_lossy(&out.stdout);
            let br_trimmed = br.trim();
            if !br_trimmed.is_empty() && br_trimmed != "HEAD" {
                return br_trimmed.to_owned();
            }
        }
    }
    fallback_name.to_owned()
}

fn seed_worker_job(
    store: &mut FleetStore,
    name: &str,
    repo: &str,
    branch: &str,
    session_id: &str,
    trace_id: Option<String>,
    now_ms: i64,
) -> Result<Option<JobRecord>> {
    if let Some(existing) = store.get_job(name)? {
        if existing.state.is_closed() {
            let reopened =
                store.start_next_attempt(name, Some(session_id.to_owned()), None, now_ms)?;
            return Ok(Some(reopened));
        }
        // Keep active jobs fenced rather than overwriting in-flight ownership.
        return Ok(None);
    }
    let mut rec = JobRecord::new(name, name, repo, branch, now_ms);
    rec.session_id = Some(session_id.to_owned());
    rec.trace_id = trace_id;
    store.insert_job(&rec)?;
    Ok(Some(rec))
}

fn sanitize_slug(raw: &str) -> String {
    let slug: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    slug.trim_matches('-').to_owned()
}

fn herdr_lead_root() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home).join(".local/share/herdr-lead")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MaterializedBrief {
    brief_path: PathBuf,
    report_path: PathBuf,
    content: String,
}

fn plan_inline_brief(
    lead_root: &Path,
    space_label: &str,
    worker_name: &str,
    cwd: &Path,
    input: &InlineBriefInput,
) -> Result<MaterializedBrief> {
    let goal = input
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("inline brief requires --goal <TEXT>"))?;
    let space_slug = {
        let s = sanitize_slug(space_label);
        if s.is_empty() {
            "default".to_owned()
        } else {
            s
        }
    };
    let worker_slug = {
        let s = sanitize_slug(worker_name);
        if s.is_empty() {
            bail!("--name must contain at least one alphanumeric character");
        }
        s
    };

    let base_dir = lead_root.join(&space_slug);
    let brief_path = base_dir.join("briefs").join(format!("{worker_slug}.md"));
    let report_path = base_dir.join("reports").join(format!("{worker_slug}.md"));

    let done = input
        .done
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Changes implemented, verified with tests, and report written.");
    let inputs_list: Vec<String> = if input.inputs.is_empty() {
        vec![cwd.display().to_string()]
    } else {
        input
            .inputs
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let owns = input
        .owns
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                format!(
                    "Own only {}; do not touch other checkouts or unrelated repos.",
                    cwd.display()
                )
            },
            str::to_owned,
        );
    let timebox = input
        .timebox
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("30m");

    let mut content = String::new();
    let _ = writeln!(content, "goal: {goal}");
    let _ = writeln!(content, "done: {done}");
    let _ = writeln!(content, "repo/worktree: {}", cwd.display());
    content.push_str("inputs:\n");
    for item in &inputs_list {
        let _ = writeln!(content, "- {item}");
    }
    let _ = writeln!(content, "owns / do not touch: {owns}");
    let _ = writeln!(content, "timebox: {timebox}");
    let _ = writeln!(
        content,
        "report file: {}; send one line and the path to the lead",
        report_path.display()
    );

    Ok(MaterializedBrief {
        brief_path,
        report_path,
        content,
    })
}

fn write_materialized_brief(brief: &MaterializedBrief) -> Result<()> {
    if let Some(parent) = brief.brief_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create brief dir {}", parent.display()))?;
    }
    if let Some(parent) = brief.report_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create report dir {}", parent.display()))?;
    }
    std::fs::write(&brief.brief_path, &brief.content)
        .with_context(|| format!("write brief {}", brief.brief_path.display()))?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedWorktree {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    branch: String,
    created: bool,
}

fn prepare_spawn_worktree(
    spec: &WorktreeSpec,
    explicit_cwd: Option<&str>,
    worker_name: &str,
    explicit_branch: Option<&str>,
    run_mode: RunMode,
) -> Result<PreparedWorktree> {
    let raw_repo = if spec.repo.trim() == "." {
        match explicit_cwd {
            Some(c) => expand_tilde(c),
            None => std::env::current_dir().context("resolve current directory for --worktree")?,
        }
    } else {
        expand_tilde(&spec.repo)
    };
    if !raw_repo.is_dir() {
        bail!(
            "--worktree repo directory does not exist: {}",
            raw_repo.display()
        );
    }
    let repo_root = std::fs::canonicalize(&raw_repo).unwrap_or(raw_repo);
    let slug = sanitize_slug(worker_name);
    if slug.is_empty() {
        bail!("--name must contain at least one alphanumeric character for --worktree");
    }
    let branch = explicit_branch
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("feat/{slug}"), str::to_owned);

    match run_mode {
        RunMode::DryRun => {
            let worktree_dir = repo_root.join(".worktrees").join(&slug);
            Ok(PreparedWorktree {
                repo_root,
                worktree_dir,
                branch,
                created: false,
            })
        }
        RunMode::Execute => {
            let worktree_dir =
                worktree::create_worktree(&repo_root, &slug, &branch, &spec.base_ref)
                    .with_context(|| {
                        format!(
                            "create worktree '{slug}' from {} (base={})",
                            repo_root.display(),
                            spec.base_ref
                        )
                    })?;
            Ok(PreparedWorktree {
                repo_root,
                worktree_dir,
                branch,
                created: true,
            })
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_spawn(opts: &SpawnOpts) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let registry = ClientRegistry::with_overrides(&cfg.clients);

    let name = opts.name.trim().to_owned();
    if name.is_empty() {
        bail!("--name must not be empty");
    }

    if opts.inline_brief.is_present() && (opts.task.is_some() || opts.task_file.is_some()) {
        bail!(
            "cannot combine inline brief flags (--goal/--done/--inputs/--owns/--timebox) with --task or --task-file"
        );
    }

    let prepared_wt = match opts.worktree.as_ref() {
        Some(spec) => Some(prepare_spawn_worktree(
            spec,
            opts.cwd.as_deref(),
            &name,
            opts.branch.as_deref(),
            opts.run_mode,
        )?),
        None => None,
    };

    let cwd = if let Some(ref wt) = prepared_wt {
        wt.worktree_dir.clone()
    } else {
        let dir = match opts.cwd.as_deref() {
            Some(raw) => expand_tilde(raw),
            None => std::env::current_dir().context("resolve current directory")?,
        };
        if !dir.is_dir() {
            bail!("working directory does not exist: {}", dir.display());
        }
        std::fs::canonicalize(&dir).unwrap_or(dir)
    };

    let caller_session = match (opts.parent_link, opts.role) {
        (ParentLinkPolicy::DetachedRoot, _) | (_, SpawnRole::SpaceLead) => None,
        (ParentLinkPolicy::InheritCaller, SpawnRole::Worker) => std::env::var("HC_TERMINAL_ID")
            .ok()
            .filter(|v| !v.trim().is_empty()),
    };
    let space_hint = opts
        .space
        .clone()
        .or_else(|| {
            std::env::var("HERDR_SPACE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("HERDR_SPACE_ID")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });

    let resolved_space = host
        .resolve_workspace(space_hint.as_deref(), &cwd, caller_session.as_deref())
        .context("resolve target workspace")?;

    match opts.checkout_policy {
        CheckoutPolicy::ProtectOwner => {
            let owner_paths: Vec<String> = cfg
                .owner
                .paths
                .iter()
                .map(|p| expand_tilde(p).to_string_lossy().into_owned())
                .collect();
            let policy = OwnerPolicy::new(cfg.owner.workspaces.clone(), owner_paths)
                .context("compile owner policy")?;
            let pane = PaneContext {
                workspace_id: resolved_space.as_deref(),
                cwd: Some(cwd.as_path()),
                foreground_cwd: Some(cwd.as_path()),
            };
            if policy.is_owner_pane(&pane, is_registered_git_worktree) {
                bail!(
                    "refused: {} belongs to an owner checkout; spawn in a linked worktree or pass --allow-owner",
                    cwd.display()
                );
            }
        }
        CheckoutPolicy::AllowOwner => {}
    }

    let lead_client = (opts.role == SpawnRole::SpaceLead)
        .then_some(cfg.lead.client.as_deref())
        .flatten();
    let effective_client = opts.client.as_deref().or(lead_client);
    let profile = pick_client_profile(
        &registry,
        effective_client,
        host.as_ref(),
        caller_session.as_deref(),
    )?;
    let (resolved_model, resolved_effort) = resolve_lead_model_effort(
        opts.role,
        &cfg.lead,
        &registry,
        &profile.id,
        opts.model.as_deref(),
        opts.effort.as_deref(),
    );

    let mut materialized_brief: Option<MaterializedBrief> = None;
    let raw_prompt = if opts.inline_brief.is_present() {
        let space_label = opts
            .space
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                space_hint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or(resolved_space.as_deref())
            .unwrap_or("default");
        let planned = plan_inline_brief(
            &herdr_lead_root(),
            space_label,
            &name,
            &cwd,
            &opts.inline_brief,
        )?;
        match opts.brief_lint {
            BriefLintPolicy::Enforce => {
                let issues =
                    fleet_core::brief_lint::lint_brief(&planned.content, caller_session.as_deref());
                if !issues.is_empty() {
                    let details: Vec<String> = issues.iter().map(|i| format!("  - {i}")).collect();
                    bail!(
                        "brief-lint failed for inline brief {} ({} issue(s)):\n{}\n(pass --no-brief-lint to bypass)",
                        planned.brief_path.display(),
                        issues.len(),
                        details.join("\n"),
                    );
                }
            }
            BriefLintPolicy::Skip => {}
        }
        if matches!(opts.run_mode, RunMode::Execute) {
            write_materialized_brief(&planned)?;
        }
        let text = planned.content.clone();
        materialized_brief = Some(planned);
        Some(text)
    } else if let Some(ref tf) = opts.task_file {
        let expanded = expand_tilde(tf);
        let text = std::fs::read_to_string(&expanded).with_context(|| format!("read {tf}"))?;
        match opts.brief_lint {
            BriefLintPolicy::Enforce => {
                let issues = fleet_core::brief_lint::lint_brief(&text, caller_session.as_deref());
                if !issues.is_empty() {
                    let details: Vec<String> = issues.iter().map(|i| format!("  - {i}")).collect();
                    bail!(
                        "brief-lint failed for {} ({} issue(s)):\n{}\n(pass --no-brief-lint to bypass)",
                        expanded.display(),
                        issues.len(),
                        details.join("\n"),
                    );
                }
            }
            BriefLintPolicy::Skip => {}
        }
        Some(text)
    } else {
        opts.task.clone()
    };
    let prompt = ensure_parent_report_instruction(raw_prompt, caller_session.as_deref());

    let trace_id = fleet_core::state::resolve_trace_id();
    let mut metadata = BTreeMap::new();
    match opts.role {
        SpawnRole::Worker => {
            metadata.insert("fleet.client".to_owned(), profile.id.clone());
        }
        SpawnRole::SpaceLead => {
            metadata.insert("herdr.role".to_owned(), "lead".to_owned());
            if let Some(ref sp) = resolved_space {
                metadata.insert("herdr.lead.space".to_owned(), sp.clone());
            }
        }
    }
    if let Some(ref tid) = trace_id {
        metadata.insert("fleet.trace_id".to_owned(), tid.clone());
    }
    match opts.visibility {
        VisibilityMode::HiddenBackground => {
            metadata.insert("fleet.hidden".to_owned(), "1".to_owned());
        }
        VisibilityMode::VisibleTab => {}
    }
    match opts.tab_retention {
        TabRetention::KeepOpen => {
            metadata.insert(KEEP_OPEN_LABEL_KEY.to_owned(), "1".to_owned());
        }
        TabRetention::AutoCloseOnDeliver => {}
    }

    let child_defaults_path = cfg.workers.child_defaults_path.clone();
    let load_defaults = |cid: &str| load_child_default(cid, child_defaults_path.as_deref());
    let is_installed = |bin: &str| commands::probe_tool(bin);
    let fallback_mode = match opts.fallback {
        FallbackPolicy::FailFast => FallbackMode::FailFastNoFallback,
        FallbackPolicy::AllowSubscriptionFallback => FallbackMode::AllowSubscriptionFallback,
    };
    let fast = match opts.speed {
        SpeedMode::Fast => true,
        SpeedMode::Standard => false,
    };
    let coord_req = CoordinatedSpawnRequest {
        label: name.clone(),
        cwd: cwd.clone(),
        workspace_hint: resolved_space.clone(),
        parent_session: caller_session.clone(),
        requested_client_id: profile.id.clone(),
        explicit_account: opts.account.clone(),
        explicit_model: resolved_model,
        explicit_effort: resolved_effort,
        job_class: opts.job_class.clone(),
        fast,
        reason: opts.reason.clone(),
        prompt,
        extra_args: opts.extra_args.clone(),
        base_metadata: metadata.clone(),
        fallback_mode,
        allow_fallback_clients: cfg.workers.fallback_clients.clone(),
        trust_base_env: TrustEnv::from_env(),
        prepare_trust: true,
        load_child_defaults: &load_defaults,
        is_client_installed: &is_installed,
    };

    let probe = SystemEntitlementProbe::from_env();
    let now_ms = SystemClock.now_ms();

    match opts.run_mode {
        RunMode::DryRun => {
            #[cfg(feature = "herdr")]
            let spawn_path: Option<String> = if host.name() == "herdr" {
                Some(fleet_host_herdr::current_canonical_path(
                    &cfg.session_host.extra_path,
                ))
            } else {
                std::env::var("PATH").ok()
            };
            #[cfg(not(feature = "herdr"))]
            let spawn_path: Option<String> = std::env::var("PATH").ok();

            let (resolution, _snaps) =
                preview_launch_resolution(&cfg, &registry, &probe, &coord_req, now_ms)?;
            let (eff_profile, argv, env_map, account_out, billing_out) =
                if let Some(sel) = resolution.selected() {
                    let p = registry.resolve(&sel.client_id)?;
                    let mut cmd = build_profile_launch_argv(
                        &p,
                        &ProfileLaunchRequest {
                            model: sel.model.clone(),
                            effort: sel.effort.clone(),
                            fast,
                            reason: opts.reason.clone(),
                            prompt: coord_req.prompt.clone(),
                            cwd: Some(cwd.clone()),
                        },
                    )?;
                    if !opts.extra_args.is_empty() {
                        cmd.extend(opts.extra_args.iter().cloned());
                    }
                    (
                        p,
                        cmd,
                        sel.env.clone(),
                        sel.account.clone(),
                        Some(sel.billing),
                    )
                } else {
                    (profile.clone(), Vec::new(), BTreeMap::new(), None, None)
                };

            let mut dry_metadata = metadata;
            if !dry_metadata.contains_key("herdr.role") {
                dry_metadata.insert("fleet.client".to_owned(), eff_profile.id.clone());
            }
            if let Some(ref acct) = account_out {
                dry_metadata.insert("fleet.account".to_owned(), acct.clone());
            }

            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": true,
                    "host": host.name(),
                    "name": name,
                    "client": eff_profile.id,
                    "account": account_out,
                    "billing": billing_out,
                    "trust_strategy": eff_profile.trust_strategy,
                    "workspace": resolved_space,
                    "parent": caller_session,
                    "cwd": cwd,
                    "worktree": prepared_wt.as_ref().map(|w| serde_json::json!({
                        "repo": w.repo_root,
                        "path": w.worktree_dir,
                        "branch": w.branch,
                    })),
                    "brief_path": materialized_brief.as_ref().map(|b| &b.brief_path),
                    "report_path": materialized_brief.as_ref().map(|b| &b.report_path),
                    "argv": argv,
                    "env": env_map,
                    "path": spawn_path,
                    "hidden": matches!(opts.visibility, VisibilityMode::HiddenBackground),
                    "trace_id": trace_id,
                    "metadata": dry_metadata,
                    "resolution": resolution,
                }))?
            );
            return Ok(());
        }
        RunMode::Execute => {}
    }

    let outcome = match execute_spawn_with_fallback(
        &cfg,
        &registry,
        &probe,
        host.as_ref(),
        &SystemAlertSink,
        &coord_req,
        now_ms,
    ) {
        Ok(o) => o,
        Err(err) => {
            if let Some(ref wt) = prepared_wt
                && wt.created
            {
                let _ = worktree::remove_worktree(&wt.repo_root, &wt.worktree_dir, true, true);
            }
            return Err(err.into());
        }
    };

    let created = outcome.session;
    let selected = outcome.selected;
    let argv = outcome.argv;
    let trust_prep = outcome.trust;

    match opts.visibility {
        VisibilityMode::VisibleTab if !created.is_mounted() => {
            if let Some(ref wt) = prepared_wt
                && wt.created
            {
                let _ = worktree::remove_worktree(&wt.repo_root, &wt.worktree_dir, true, true);
            }
            bail!(
                "session {} was created with attachment={} and is NOT mounted in a visible workspace tab",
                created.id,
                created.attachment.state_label()
            );
        }
        VisibilityMode::VisibleTab | VisibilityMode::HiddenBackground => {}
    }

    if opts.role == SpawnRole::Worker {
        let mut store = FleetStore::open(&commands::default_db_path())?;
        let now_ms = SystemClock.now_ms();
        let repo = infer_repo_name(opts.repo.as_deref(), &cwd);
        let branch = infer_branch_name(opts.branch.as_deref(), &cwd, &name);
        if let Err(err) = seed_worker_job(
            &mut store,
            &name,
            &repo,
            &branch,
            &created.id,
            trace_id,
            now_ms,
        ) {
            eprintln!("warning: failed to seed worker job '{name}': {err}");
        }
    }

    let open_done = caller_session
        .as_deref()
        .map(|caller| find_open_done_children(host.as_ref(), caller, &created.id))
        .unwrap_or_default();

    match opts.output {
        OutputFormat::Json => {
            let open_done_ids: Vec<&str> = open_done.iter().map(|s| s.id.as_str()).collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "session": created,
                    "client": selected.client_id,
                    "account": selected.account,
                    "billing": selected.billing,
                    "env": selected.env,
                    "trust": trust_prep,
                    "argv": argv,
                    "worktree": prepared_wt.as_ref().map(|w| serde_json::json!({
                        "repo": w.repo_root,
                        "path": w.worktree_dir,
                        "branch": w.branch,
                    })),
                    "brief_path": materialized_brief.as_ref().map(|b| &b.brief_path),
                    "report_path": materialized_brief.as_ref().map(|b| &b.report_path),
                    "resolution": outcome.resolution,
                    "runtime_rejections": outcome.runtime_rejections,
                    "open_done_children": open_done_ids,
                }))?
            );
        }
        OutputFormat::Human => {
            match &outcome.resolution {
                FallbackResolution::FallbackSameClient {
                    from_account,
                    reason,
                    ..
                } => {
                    eprintln!(
                        "Notice: {} account {} unavailable ({reason}); fell back to subscription account {}",
                        selected.client_id,
                        from_account.as_deref().unwrap_or("default"),
                        selected.account.as_deref().unwrap_or("default"),
                    );
                }
                FallbackResolution::FallbackOtherClient {
                    from_client,
                    reason,
                    ..
                } => {
                    eprintln!(
                        "Notice: client '{from_client}' unavailable ({reason}); fell back to subscription client '{}' (model={})",
                        selected.client_id,
                        selected.model.as_deref().unwrap_or("default"),
                    );
                }
                FallbackResolution::Primary { .. }
                | FallbackResolution::ExplicitApiSelected { .. }
                | FallbackResolution::Blocked { .. } => {}
            }
            if std::io::stdout().is_terminal()
                && let Ok(eff_profile) = registry.resolve(&selected.client_id)
                && let Some(osc) = format_osc_7577_resume_metadata(&eff_profile, &created.id, &cwd)
            {
                print!("{osc}");
            }
            println!(
                "Spawned {} ({}) -> terminal={} space={} tab={} attachment={} status={}",
                name,
                selected.client_id,
                created.id,
                created.workspace_id().unwrap_or("-"),
                created.tab_id().unwrap_or("-"),
                created.attachment.state_label(),
                status_str(created.status),
            );
            if let Some(note) = format_done_children_reminder(&open_done) {
                eprintln!("{note}");
            }
        }
    }
    Ok(())
}

pub(crate) fn cmd_attach(opts: &AttachOpts) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;

    let attached: Vec<SessionInfo> = if opts.orphans || opts.terminals.is_empty() {
        host.attach_orphans(opts.space.as_deref())?
    } else {
        let caller = std::env::var("HC_TERMINAL_ID")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let space_hint = opts.space.clone().or_else(|| {
            std::env::var("HERDR_SPACE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
        let target_space = host
            .resolve_workspace(space_hint.as_deref(), &cwd, caller.as_deref())?
            .ok_or_else(|| {
                anyhow::anyhow!("cannot determine target workspace; pass --space <name|id>")
            })?;
        let mut results = Vec::new();
        for tid in &opts.terminals {
            let info = host.attach_session(tid, &target_space, opts.name.as_deref())?;
            results.push(info);
        }
        results
    };

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&attached)?);
    } else if attached.is_empty() {
        println!("No unattached sessions found.");
    } else {
        for s in &attached {
            println!(
                "Attached {} -> space={} tab={} attachment={} name={}",
                s.id,
                s.workspace_id().unwrap_or("-"),
                s.tab_id().unwrap_or("-"),
                s.attachment.state_label(),
                if s.label.is_empty() { "-" } else { &s.label },
            );
        }
    }
    Ok(())
}

fn session_matches_workspace(
    session: &SessionInfo,
    by_id: &BTreeMap<String, &SessionInfo>,
    want_space: &str,
) -> bool {
    if session.workspace_id() == Some(want_space) {
        return true;
    }
    let mut seen = BTreeSet::new();
    let mut cur = session.parent_id.as_deref();
    while let Some(pid) = cur {
        if !seen.insert(pid) {
            break;
        }
        let Some(parent) = by_id.get(pid) else {
            break;
        };
        if parent.workspace_id() == Some(want_space) {
            return true;
        }
        cur = parent.parent_id.as_deref();
    }
    false
}

fn format_liveness(liveness: &SessionLiveness) -> String {
    match liveness {
        SessionLiveness::Live => "live".to_owned(),
        SessionLiveness::Finished { exit_code, .. } => exit_code.map_or_else(
            || "finished".to_owned(),
            |code| format!("finished(exit={code})"),
        ),
    }
}

pub(crate) fn cmd_sessions(
    space_filter: Option<&str>,
    unattached_only: bool,
    include_all: bool,
    json: bool,
) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let resolved_filter = match space_filter {
        Some(raw) => host.resolve_workspace(Some(raw), Path::new("."), None)?,
        None => None,
    };
    let all_sessions = if include_all {
        host.list_all_sessions()?
    } else {
        host.list_sessions()?
    };
    let by_id: BTreeMap<String, &SessionInfo> =
        all_sessions.iter().map(|s| (s.id.clone(), s)).collect();
    let mut sessions = all_sessions.clone();
    if let Some(ref want) = resolved_filter {
        sessions.retain(|s| session_matches_workspace(s, &by_id, want));
    }
    if unattached_only {
        sessions.retain(|s| !s.is_mounted());
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
    } else if sessions.is_empty() {
        println!(
            "{}",
            if include_all {
                "No matching sessions."
            } else {
                "No matching live sessions."
            }
        );
    } else {
        for s in &sessions {
            println!(
                "{:<8} state={:<17} status={:<7} attachment={:<17} space={:<34} parent={:<6} agent={:<14} name={}",
                s.id,
                format_liveness(&s.liveness),
                status_str(s.status),
                s.attachment.state_label(),
                s.workspace_id().unwrap_or("-"),
                s.parent_id.as_deref().unwrap_or("-"),
                s.agent.as_deref().unwrap_or("-"),
                display_name(s),
            );
        }
    }
    Ok(())
}

fn resolve_session_ref<'a>(
    sessions: &'a [SessionInfo],
    raw: &str,
    caller_session: Option<&str>,
) -> Result<&'a SessionInfo> {
    let needle = raw.trim();
    if let Some(exact) = sessions.iter().find(|s| s.id == needle) {
        return Ok(exact);
    }
    let named: Vec<&SessionInfo> = sessions.iter().filter(|s| s.label == needle).collect();
    if named.len() == 1 {
        return Ok(named[0]);
    }
    if named.len() > 1 {
        if let Some(caller) = caller_session {
            let own: Vec<&SessionInfo> = named
                .iter()
                .copied()
                .filter(|s| s.parent_id.as_deref() == Some(caller))
                .collect();
            if own.len() == 1 {
                return Ok(own[0]);
            }
        }
        let ids: Vec<&str> = named.iter().map(|s| s.id.as_str()).collect();
        bail!(
            "ambiguous session name '{needle}' matches multiple live terminals ({}); pass a terminal ID",
            ids.join(", ")
        );
    }
    bail!("session not found: {needle}")
}

fn select_close_targets(
    sessions: &[SessionInfo],
    opts: &CloseOpts,
    caller_session: Option<&str>,
    resolved_space: Option<&str>,
) -> Result<Vec<SessionInfo>> {
    if opts.terminals.is_empty() && matches!(opts.scope, CloseScope::ExplicitOnly) {
        bail!("specify terminal ID(s)/name(s) or pass --done");
    }

    let mut selected = Vec::new();
    let mut seen = BTreeSet::new();

    let mut keep_open_ids = BTreeSet::new();
    for raw in &opts.keep_open {
        let needle = raw.trim();
        if needle.is_empty() {
            continue;
        }
        if let Ok(target) = resolve_session_ref(sessions, needle, caller_session) {
            keep_open_ids.insert(target.id.clone());
        } else {
            keep_open_ids.insert(needle.to_owned());
        }
    }

    match opts.scope {
        CloseScope::DoneChildren => {
            if let Some(space_id) = resolved_space {
                for s in sessions {
                    if s.is_live()
                        && s.workspace_id() == Some(space_id)
                        && s.parent_id.is_some()
                        && s.status == AgentStatus::Done
                        && caller_session.is_none_or(|c| s.id != c)
                        && !keep_open_ids.contains(&s.id)
                        && seen.insert(s.id.clone())
                    {
                        selected.push(s.clone());
                    }
                }
            } else if let Some(caller) = caller_session {
                for s in sessions {
                    if s.is_live()
                        && s.parent_id.as_deref() == Some(caller)
                        && s.status == AgentStatus::Done
                        && s.id != caller
                        && !keep_open_ids.contains(&s.id)
                        && seen.insert(s.id.clone())
                    {
                        selected.push(s.clone());
                    }
                }
            } else {
                bail!(
                    "cannot determine caller session; run inside a lead terminal or pass --space <name|id>"
                );
            }
        }
        CloseScope::ExplicitOnly => {}
    }

    for raw in &opts.terminals {
        let target = resolve_session_ref(sessions, raw, caller_session)?;
        if caller_session.is_some_and(|c| target.id == c) {
            bail!("refused: cannot close caller session {}", target.id);
        }
        match opts.guard {
            CloseGuard::EnforceOwnershipAndStatus => {
                if let Some(caller) = caller_session {
                    if target.parent_id.as_deref() != Some(caller) {
                        bail!(
                            "refused: {} ({}) is not a child of caller {} (parent={}); pass --force to override",
                            target.id,
                            display_name(target),
                            caller,
                            target.parent_id.as_deref().unwrap_or("-"),
                        );
                    }
                } else if target.parent_id.is_none() {
                    bail!(
                        "refused: {} ({}) is a top-level session with no parent; pass --force to override",
                        target.id,
                        display_name(target),
                    );
                }
                if target.is_live()
                    && matches!(target.status, AgentStatus::Working | AgentStatus::Blocked)
                {
                    bail!(
                        "refused: {} ({}) is {}; pass --force to override",
                        target.id,
                        display_name(target),
                        status_str(target.status),
                    );
                }
            }
            CloseGuard::ForceOverride => {}
        }
        if seen.insert(target.id.clone()) {
            selected.push(target.clone());
        }
    }

    Ok(selected)
}

/// Why `fleet close --done` keeps a done child open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeepReason {
    /// The session has `fleet.keep_open=1`.
    KeepOpenLabel,
    /// The child's ledger job is not delivered or dropped: the lead has not accepted it.
    OpenLedgerJob { job_id: String, state: JobState },
}

impl std::fmt::Display for KeepReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeepOpenLabel => write!(f, "{KEEP_OPEN_LABEL_KEY}=1"),
            Self::OpenLedgerJob { job_id, state } => {
                write!(f, "ledger job {job_id} is {state:?}, not delivered")
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct CloseOutcome {
    pub(crate) closed: Vec<SessionInfo>,
    pub(crate) kept: Vec<(SessionInfo, KeepReason)>,
}

/// `--done` without `--force` closes only accepted children. A child named explicitly
/// (`fleet close <T> --done`) is closed regardless.
fn partition_done_targets(
    host: &dyn SessionHost,
    opts: &CloseOpts,
    targets: Vec<SessionInfo>,
    open_jobs: &[JobRecord],
) -> CloseOutcome {
    let explicit: BTreeSet<&str> = opts.terminals.iter().map(String::as_str).collect();
    let job_by_session: BTreeMap<&str, &JobRecord> = open_jobs
        .iter()
        .filter_map(|j| j.session_id.as_deref().map(|sid| (sid, j)))
        .collect();
    let mut outcome = CloseOutcome {
        closed: Vec::new(),
        kept: Vec::new(),
    };
    for t in targets {
        if explicit.contains(t.id.as_str()) || explicit.contains(t.label.as_str()) {
            outcome.closed.push(t);
        } else if let Some(job) = job_by_session.get(t.id.as_str()) {
            let reason = KeepReason::OpenLedgerJob {
                job_id: job.id.clone(),
                state: job.state,
            };
            outcome.kept.push((t, reason));
        } else if has_keep_open_label(host, &t.id) {
            outcome.kept.push((t, KeepReason::KeepOpenLabel));
        } else {
            outcome.closed.push(t);
        }
    }
    outcome
}

fn run_close_with_host(
    host: &dyn SessionHost,
    opts: &CloseOpts,
    caller_session: Option<&str>,
    open_jobs: &[JobRecord],
) -> Result<CloseOutcome> {
    let resolved_space = match opts.space.as_deref() {
        Some(raw) => {
            let sp = host.resolve_workspace(Some(raw), Path::new("."), caller_session)?;
            if sp.is_none() {
                bail!("unknown workspace '{raw}'");
            }
            sp
        }
        None => None,
    };
    let sessions = host.list_all_sessions()?;
    let targets = select_close_targets(&sessions, opts, caller_session, resolved_space.as_deref())?;
    let outcome = match (opts.scope, opts.guard) {
        (CloseScope::DoneChildren, CloseGuard::EnforceOwnershipAndStatus) => {
            partition_done_targets(host, opts, targets, open_jobs)
        }
        (CloseScope::ExplicitOnly, _) | (_, CloseGuard::ForceOverride) => CloseOutcome {
            closed: targets,
            kept: Vec::new(),
        },
    };
    match opts.run_mode {
        RunMode::Execute => {
            for target in &outcome.closed {
                host.close_session(&target.id)
                    .with_context(|| format!("close session {}", target.id))?;
            }
        }
        RunMode::DryRun => {}
    }
    Ok(outcome)
}

fn has_keep_open_label(host: &dyn SessionHost, session_id: &str) -> bool {
    matches!(
        host.get_label(session_id, KEEP_OPEN_LABEL_KEY),
        Ok(Some(v)) if matches!(v.trim(), "1" | "true" | "yes")
    )
}

/// Closes a delivered worker's child session cleanly unless `--keep-open` or `fleet.keep_open=1`
/// is set, or the session is a top-level lead/owner session (`parent_id.is_none()`).
pub(crate) fn close_delivered_session(
    host: &dyn SessionHost,
    session_id: &str,
    keep_open: bool,
) -> bool {
    if keep_open || session_id.trim().is_empty() || has_keep_open_label(host, session_id) {
        return false;
    }
    let Ok(sessions) = host.list_all_sessions() else {
        return false;
    };
    let Some(target) = sessions.iter().find(|s| s.id == session_id) else {
        return false;
    };
    if !target.is_live() || target.parent_id.is_none() {
        return false;
    }
    host.close_session(session_id).is_ok()
}

fn drop_open_jobs_for_closed_sessions(
    store: &mut FleetStore,
    closed: &[SessionInfo],
    open_jobs: &[JobRecord],
    now_ms: i64,
) -> Result<Vec<String>> {
    let closed_ids: BTreeSet<&str> = closed.iter().map(|s| s.id.as_str()).collect();
    let mut dropped = Vec::new();
    for job in open_jobs {
        if let Some(sid) = job.session_id.as_deref()
            && closed_ids.contains(sid)
        {
            store.transition_job(
                &job.id,
                JobState::Dropped,
                job.attempt,
                job.lease_epoch,
                Some("session closed explicitly via fleet close"),
                now_ms,
            )?;
            dropped.push(job.id.clone());
        }
    }
    Ok(dropped)
}

pub(crate) fn cmd_close(opts: &CloseOpts) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let caller = std::env::var("HC_TERMINAL_ID")
        .ok()
        .filter(|v| !v.trim().is_empty());

    let mut store = FleetStore::open(&commands::default_db_path())?;
    let open_jobs = store.list_open_jobs()?;
    let outcome = run_close_with_host(host.as_ref(), opts, caller.as_deref(), &open_jobs)?;
    if matches!(opts.run_mode, RunMode::Execute) && !outcome.closed.is_empty() {
        let now_ms = SystemClock.now_ms();
        let _ =
            drop_open_jobs_for_closed_sessions(&mut store, &outcome.closed, &open_jobs, now_ms)?;
    }
    let targets = &outcome.closed;

    match opts.output {
        OutputFormat::Json => {
            let kept: Vec<serde_json::Value> = outcome
                .kept
                .iter()
                .map(|(s, reason)| serde_json::json!({"id": s.id, "reason": reason.to_string()}))
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": matches!(opts.run_mode, RunMode::DryRun),
                    "closed": targets,
                    "kept": kept,
                }))?
            );
            return Ok(());
        }
        OutputFormat::Human => {}
    }
    for (s, reason) in &outcome.kept {
        println!(
            "Kept {} (name={}): {reason}; deliver or drop it first, or close it by ID",
            s.id,
            display_name(s),
        );
    }
    if targets.is_empty() {
        println!("No done child sessions to close.");
    } else {
        let verb = match opts.run_mode {
            RunMode::DryRun => "Would close",
            RunMode::Execute => "Closed",
        };
        for s in targets {
            println!(
                "{verb} {} (status={} parent={} name={})",
                s.id,
                status_str(s.status),
                s.parent_id.as_deref().unwrap_or("-"),
                display_name(s),
            );
        }
    }
    Ok(())
}

fn resolve_lead_model_effort(
    role: SpawnRole,
    lead: &fleet_core::config::LeadConfig,
    registry: &ClientRegistry,
    resolved_client_id: &str,
    explicit_model: Option<&str>,
    explicit_effort: Option<&str>,
) -> (Option<String>, Option<String>) {
    let lead_client_matches = lead
        .client
        .as_deref()
        .and_then(|c| registry.lookup(c))
        .is_none_or(|p| p.id == resolved_client_id);
    let use_lead = role == SpawnRole::SpaceLead && lead_client_matches;
    let model = explicit_model
        .map(str::to_owned)
        .or_else(|| use_lead.then(|| lead.model.clone()).flatten());
    let effort = explicit_effort
        .map(str::to_owned)
        .or_else(|| use_lead.then(|| lead.effort.clone()).flatten());
    (model, effort)
}

fn build_lead_transfer_prompt(handoff: &Path, custom: Option<&str>) -> String {
    if let Some(p) = custom.map(str::trim).filter(|s| !s.is_empty()) {
        return p.to_owned();
    }
    format!(
        "Load the herdr-lead skill, read {}, start the top streams, and message the person.",
        handoff.display()
    )
}

fn build_lead_transfer_spawn_opts(
    opts: &LeadTransferOpts,
    cwd: &Path,
    resolved_space: Option<&str>,
    handoff: &Path,
) -> SpawnOpts {
    let tab_name = opts
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || resolved_space.map_or_else(|| "lead".to_owned(), |sp| format!("{sp}-lead")),
            str::to_owned,
        );
    let prompt = build_lead_transfer_prompt(handoff, opts.prompt.as_deref());
    SpawnOpts {
        name: tab_name,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        worktree: None,
        space: resolved_space.map(str::to_owned),
        client: opts.client.clone(),
        account: None,
        fallback: FallbackPolicy::AllowSubscriptionFallback,
        model: opts.model.clone(),
        effort: opts.effort.clone(),
        speed: SpeedMode::Standard,
        reason: "lead transfer".to_owned(),
        job_class: None,
        task: Some(prompt),
        task_file: None,
        inline_brief: InlineBriefInput::default(),
        brief_lint: BriefLintPolicy::Skip,
        tab_retention: TabRetention::AutoCloseOnDeliver,
        repo: None,
        branch: None,
        parent_link: ParentLinkPolicy::DetachedRoot,
        role: SpawnRole::SpaceLead,
        checkout_policy: CheckoutPolicy::AllowOwner,
        visibility: VisibilityMode::VisibleTab,
        run_mode: if opts.dry_run {
            RunMode::DryRun
        } else {
            RunMode::Execute
        },
        output: if opts.json {
            OutputFormat::Json
        } else {
            OutputFormat::Human
        },
        extra_args: Vec::new(),
    }
}

pub(crate) fn cmd_lead_transfer(opts: &LeadTransferOpts) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;

    let handoff = expand_tilde(&opts.handoff);
    if !handoff.is_file() {
        bail!("handoff file does not exist: {}", handoff.display());
    }
    let handoff = std::fs::canonicalize(&handoff).unwrap_or(handoff);

    let cwd = match opts.cwd.as_deref() {
        Some(raw) => expand_tilde(raw),
        None => std::env::current_dir().context("resolve current directory")?,
    };
    if !cwd.is_dir() {
        bail!("working directory does not exist: {}", cwd.display());
    }
    let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

    let caller_session = std::env::var("HC_TERMINAL_ID")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let space_hint = opts
        .space
        .clone()
        .or_else(|| {
            std::env::var("HERDR_SPACE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("HERDR_SPACE_ID")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
    let resolved_space = host
        .resolve_workspace(space_hint.as_deref(), &cwd, caller_session.as_deref())
        .context("resolve target workspace for lead transfer")?;

    let spawn_opts =
        build_lead_transfer_spawn_opts(opts, &cwd, resolved_space.as_deref(), &handoff);

    if opts.dry_run {
        return cmd_spawn(&spawn_opts);
    }

    // Release old lead labels before spawning so SessionStart sees no conflicting lead.
    // Restore them if spawning the successor fails.
    let mut released = false;
    if let Some(ref old_id) = caller_session {
        let _ = host.set_label(old_id, "herdr.role", None);
        let _ = host.set_label(old_id, "herdr.lead.space", None);
        released = true;
    }

    match cmd_spawn(&spawn_opts) {
        Ok(()) => Ok(()),
        Err(err) => {
            if released && let Some(ref old_id) = caller_session {
                let _ = host.set_label(old_id, "herdr.role", Some("lead"));
                if let Some(ref sp) = resolved_space {
                    let _ = host.set_label(old_id, "herdr.lead.space", Some(sp));
                }
            }
            Err(err)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct LeadJobSummary {
    pub(crate) id: String,
    pub(crate) repo: String,
    pub(crate) branch: String,
    pub(crate) state: JobState,
    pub(crate) attempt: u64,
    pub(crate) lease_epoch: u64,
    pub(crate) session_id: Option<String>,
    pub(crate) note: Option<String>,
}

impl From<&JobRecord> for LeadJobSummary {
    fn from(j: &JobRecord) -> Self {
        Self {
            id: j.id.clone(),
            repo: j.repo.clone(),
            branch: j.branch.clone(),
            state: j.state,
            attempt: j.attempt.0,
            lease_epoch: j.lease_epoch.0,
            session_id: j.session_id.clone(),
            note: j.note.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct LeadWorkerStatus {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) status: AgentStatus,
    pub(crate) attachment: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) agent: Option<String>,
    pub(crate) turn: Option<u64>,
    pub(crate) health_error: Option<String>,
    pub(crate) job: Option<LeadJobSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct LeadStatusView {
    pub(crate) space: Option<String>,
    pub(crate) lead_session: Option<String>,
    pub(crate) workers: Vec<LeadWorkerStatus>,
    pub(crate) open_jobs: Vec<LeadJobSummary>,
    pub(crate) orphan_count: usize,
    pub(crate) orphans: Vec<String>,
}

fn is_session_space_lead(host: &dyn SessionHost, s: &SessionInfo, space_id: Option<&str>) -> bool {
    let explicit_role = matches!(
        host.get_label(&s.id, "herdr.role"),
        Ok(Some(role)) if matches!(role.trim(), "lead" | "coordinator")
    );
    let explicit_space = space_id.is_some_and(|sp| {
        matches!(
            host.get_label(&s.id, "herdr.lead.space"),
            Ok(Some(ls)) if ls.trim() == sp
        )
    });
    explicit_role || explicit_space
}

pub(crate) fn build_lead_status_view(
    host: &dyn SessionHost,
    sessions: &[SessionInfo],
    open_jobs: &[JobRecord],
    space_id: Option<&str>,
    caller_session: Option<&str>,
) -> LeadStatusView {
    let by_id: BTreeMap<String, &SessionInfo> =
        sessions.iter().map(|s| (s.id.clone(), s)).collect();
    let scoped: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|s| {
            s.is_live() && space_id.is_none_or(|want| session_matches_workspace(s, &by_id, want))
        })
        .collect();

    let lead_session = scoped
        .iter()
        .find(|s| is_session_space_lead(host, s, space_id))
        .map(|s| s.id.clone())
        .or_else(|| {
            caller_session
                .and_then(|c| scoped.iter().find(|s| s.id == c))
                .map(|s| s.id.clone())
        })
        .or_else(|| {
            scoped
                .iter()
                .find(|s| s.parent_id.is_none())
                .map(|s| s.id.clone())
        });

    let job_by_session: BTreeMap<&str, &JobRecord> = open_jobs
        .iter()
        .filter_map(|j| j.session_id.as_deref().map(|sid| (sid, j)))
        .collect();
    let job_by_id: BTreeMap<&str, &JobRecord> =
        open_jobs.iter().map(|j| (j.id.as_str(), j)).collect();

    let mut workers = Vec::new();
    let mut orphans = Vec::new();
    let mut scoped_session_ids = BTreeSet::new();
    let mut scoped_worker_names = BTreeSet::new();

    for s in &scoped {
        scoped_session_ids.insert(s.id.as_str());
        if !s.is_mounted() {
            orphans.push(s.id.clone());
        }
        let is_lead = lead_session.as_deref() == Some(s.id.as_str());
        if is_lead && s.parent_id.is_none() {
            continue;
        }
        if !s.label.is_empty() {
            scoped_worker_names.insert(s.label.as_str());
        }
        let matched_job = job_by_session
            .get(s.id.as_str())
            .copied()
            .or_else(|| job_by_id.get(s.label.as_str()).copied())
            .map(LeadJobSummary::from);
        let health_error = host
            .get_label(&s.id, "fleet.error")
            .ok()
            .flatten()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        workers.push(LeadWorkerStatus {
            id: s.id.clone(),
            name: display_name(s).to_owned(),
            status: s.status,
            attachment: s.attachment.state_label().to_owned(),
            parent_id: s.parent_id.clone(),
            agent: s.agent.clone(),
            turn: s.turn,
            health_error,
            job: matched_job,
        });
    }

    let matching_open_jobs: Vec<LeadJobSummary> = open_jobs
        .iter()
        .filter(|j| {
            space_id.is_none()
                || j.session_id
                    .as_deref()
                    .is_some_and(|sid| scoped_session_ids.contains(sid))
                || scoped_worker_names.contains(j.id.as_str())
        })
        .map(LeadJobSummary::from)
        .collect();

    LeadStatusView {
        space: space_id.map(str::to_owned),
        lead_session,
        workers,
        open_jobs: matching_open_jobs,
        orphan_count: orphans.len(),
        orphans,
    }
}

pub(crate) fn cmd_lead_status(space_filter: Option<&str>, output: OutputFormat) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let caller_session = std::env::var("HC_TERMINAL_ID")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let space_hint = space_filter
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("HERDR_SPACE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("HERDR_SPACE_ID")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
    let resolved_space = host
        .resolve_workspace(space_hint.as_deref(), &cwd, caller_session.as_deref())
        .context("resolve workspace for lead status")?;

    let sessions = host.list_sessions()?;
    let open_jobs = FleetStore::open(&commands::default_db_path())?.list_open_jobs()?;
    let view = build_lead_status_view(
        host.as_ref(),
        &sessions,
        &open_jobs,
        resolved_space.as_deref(),
        caller_session.as_deref(),
    );

    match output {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&view)?);
        }
        OutputFormat::Human => {
            println!(
                "space={} lead={} workers={} open_jobs={} orphans={}",
                view.space.as_deref().unwrap_or("-"),
                view.lead_session.as_deref().unwrap_or("-"),
                view.workers.len(),
                view.open_jobs.len(),
                view.orphan_count,
            );
            for w in &view.workers {
                let job_part = w.job.as_ref().map_or_else(
                    || "-".to_owned(),
                    |j| format!("{}({:?} a{}/e{})", j.id, j.state, j.attempt, j.lease_epoch),
                );
                let err_part = w
                    .health_error
                    .as_deref()
                    .map_or_else(String::new, |e| format!(" error={e}"));
                println!(
                    "  {:<8} status={:<7} attachment={:<17} name={:<20} job={}{}",
                    w.id,
                    status_str(w.status),
                    w.attachment,
                    w.name,
                    job_part,
                    err_part,
                );
            }
            if !view.orphans.is_empty() {
                println!(
                    "  orphans: {} (repair with `fleet attach --orphans`)",
                    view.orphans.join(", ")
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn build_client_catalog_rows(
    cfg: &fleet_core::config::FleetConfig,
    registry: &ClientRegistry,
    is_installed: impl Fn(&str) -> bool,
) -> Vec<serde_json::Value> {
    let lead_client_id = cfg
        .lead
        .client
        .as_deref()
        .and_then(|c| registry.lookup(c))
        .map(|p| p.id);
    registry
        .list()
        .into_iter()
        .map(|p| {
            let installed = is_installed(&p.executable);
            let (def_model, def_effort) =
                load_child_default(&p.id, cfg.workers.child_defaults_path.as_deref());
            let is_lead_default = lead_client_id.as_deref() == Some(p.id.as_str());
            let lead_model = is_lead_default.then(|| cfg.lead.model.clone()).flatten();
            let lead_effort = is_lead_default.then(|| cfg.lead.effort.clone()).flatten();
            let effective_default_model = p.default_model.clone().or(def_model);
            let effective_default_effort = p.default_effort.clone().or(def_effort);
            let argv_model = lead_model
                .clone()
                .or_else(|| effective_default_model.clone());
            let argv_effort = if lead_model.is_some() {
                lead_effort.clone()
            } else {
                lead_effort
                    .clone()
                    .or_else(|| effective_default_effort.clone())
            };
            let mut lead_profile = p.clone();
            if lead_model.is_some() && lead_effort.is_none() {
                lead_profile.default_effort = None;
            }
            let lead_argv_typed = build_profile_launch_argv_typed(
                &lead_profile,
                &ProfileLaunchRequest {
                    model: argv_model,
                    effort: argv_effort,
                    fast: false,
                    reason: "lead default".to_owned(),
                    prompt: None,
                    cwd: None,
                },
            )
            .ok();
            let lead_argv_state = lead_argv_typed.as_ref().map(LaunchArgv::state_str);
            let lead_argv = lead_argv_typed.map(LaunchArgv::into_vec);
            serde_json::json!({
                "id": p.id,
                "executable": p.executable,
                "installed": installed,
                "enabled": cfg.workers.client_enabled(&p.id),
                "aliases": p.aliases,
                "prompt_flag": p.prompt_flag,
                "supports_effort": p.supports_effort(),
                "trust_strategy": p.trust_strategy,
                "default_model": effective_default_model,
                "default_effort": effective_default_effort,
                "is_lead_default": is_lead_default,
                "lead_model": lead_model,
                "lead_effort": lead_effort,
                "lead_argv": lead_argv,
                "lead_argv_state": lead_argv_state,
            })
        })
        .collect()
}

pub(crate) fn cmd_clients(json: bool) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let registry = ClientRegistry::with_overrides(&cfg.clients);
    let rows = build_client_catalog_rows(&cfg, &registry, commands::probe_tool);

    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        for row in &rows {
            let id = row.get("id").and_then(|v| v.as_str()).unwrap_or("-");
            let exe = row
                .get("executable")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let installed = row
                .get("installed")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let enabled = row
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let model = row
                .get("default_model")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            println!(
                "{id:<12} installed={installed:<5} enabled={enabled:<5} bin={exe:<14} default_model={model}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fleet_adapters::session_host::{SessionAttachment, SimSessionHost};

    use super::*;

    fn mk_session(
        id: &str,
        space: &str,
        parent: Option<&str>,
        status: AgentStatus,
        label: &str,
    ) -> SessionInfo {
        SessionInfo {
            id: id.to_owned(),
            label: label.to_owned(),
            cwd: PathBuf::from("/work"),
            foreground_cwd: None,
            agent: Some("antigravity".to_owned()),
            status,
            liveness: SessionLiveness::Live,
            attachment: SessionAttachment::from_parts(space, Some(format!("tb-{id}"))),
            parent_id: parent.map(str::to_owned),
            turn: None,
        }
    }

    fn base_opts() -> CloseOpts {
        CloseOpts {
            terminals: Vec::new(),
            scope: CloseScope::ExplicitOnly,
            keep_open: Vec::new(),
            space: None,
            guard: CloseGuard::EnforceOwnershipAndStatus,
            run_mode: RunMode::Execute,
            output: OutputFormat::Human,
        }
    }

    #[test]
    fn select_close_targets_enforces_ownership_and_status_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        let sessions = vec![
            mk_session("t1", "sp-taste", None, AgentStatus::Done, ""),
            mk_session("t2", "sp-taste", Some("t1"), AgentStatus::Done, "w1-done"),
            mk_session("t3", "sp-taste", Some("t1"), AgentStatus::Idle, "w2-idle"),
            mk_session(
                "t4",
                "sp-taste",
                Some("t1"),
                AgentStatus::Working,
                "w3-work",
            ),
            mk_session(
                "t5",
                "sp-taste",
                Some("t1"),
                AgentStatus::Blocked,
                "w4-block",
            ),
            mk_session("t9", "sp-poe", Some("t8"), AgentStatus::Done, "other-done"),
        ];

        // Lead closes own done and idle children by ID and name.
        let mut opts = base_opts();
        opts.terminals = vec!["t2".to_owned(), "w2-idle".to_owned()];
        let picked = select_close_targets(&sessions, &opts, Some("t1"), None)?;
        let ids: Vec<&str> = picked.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["t2", "t3"]);

        // Lead closes all own done children with --done (skips idle/working/blocked/other/self).
        let mut done_opts = base_opts();
        done_opts.scope = CloseScope::DoneChildren;
        let done_picked = select_close_targets(&sessions, &done_opts, Some("t1"), None)?;
        let done_ids: Vec<&str> = done_picked.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(done_ids, vec!["t2"]);

        // Refuses self even with --force.
        let mut self_opts = base_opts();
        self_opts.terminals = vec!["t1".to_owned()];
        self_opts.guard = CloseGuard::ForceOverride;
        assert!(select_close_targets(&sessions, &self_opts, Some("t1"), None).is_err());

        // Refuses another lead's child without --force; allows with --force.
        let mut other_opts = base_opts();
        other_opts.terminals = vec!["t9".to_owned()];
        assert!(select_close_targets(&sessions, &other_opts, Some("t1"), None).is_err());
        other_opts.guard = CloseGuard::ForceOverride;
        assert_eq!(
            select_close_targets(&sessions, &other_opts, Some("t1"), None)?.len(),
            1
        );

        // Refuses working and blocked children without --force; allows with --force.
        for active in ["t4", "t5"] {
            let mut active_opts = base_opts();
            active_opts.terminals = vec![active.to_owned()];
            assert!(select_close_targets(&sessions, &active_opts, Some("t1"), None).is_err());
            active_opts.guard = CloseGuard::ForceOverride;
            assert_eq!(
                select_close_targets(&sessions, &active_opts, Some("t1"), None)?.len(),
                1
            );
        }

        // --done with --space selects only done children in that space, never top-level t1.
        let mut sp_opts = base_opts();
        sp_opts.scope = CloseScope::DoneChildren;
        sp_opts.space = Some("sp-taste".to_owned());
        let sp_picked = select_close_targets(&sessions, &sp_opts, Some("t99"), Some("sp-taste"))?;
        let sp_ids: Vec<&str> = sp_picked.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(sp_ids, vec!["t2"]);

        // --done without caller or --space fails cleanly.
        assert!(select_close_targets(&sessions, &done_opts, None, None).is_err());

        // Empty args fails cleanly.
        assert!(select_close_targets(&sessions, &base_opts(), Some("t1"), None).is_err());
        Ok(())
    }

    #[test]
    fn select_close_targets_rejects_ambiguous_names_and_top_level_without_caller() {
        let sessions = vec![
            mk_session("t1", "sp-a", None, AgentStatus::Done, "lead"),
            mk_session("t2", "sp-a", Some("t1"), AgentStatus::Done, "dup"),
            mk_session("t3", "sp-a", Some("t1"), AgentStatus::Done, "dup"),
        ];
        let mut dup_opts = base_opts();
        dup_opts.terminals = vec!["dup".to_owned()];
        assert!(select_close_targets(&sessions, &dup_opts, Some("t1"), None).is_err());

        // Outside a lead (no caller), top-level session requires --force.
        let mut top_opts = base_opts();
        top_opts.terminals = vec!["t1".to_owned()];
        assert!(select_close_targets(&sessions, &top_opts, None, None).is_err());
        top_opts.guard = CloseGuard::ForceOverride;
        assert!(select_close_targets(&sessions, &top_opts, None, None).is_ok());
    }

    #[test]
    fn run_close_with_host_respects_dry_run_and_closes_done_children()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "lead".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp-taste".to_owned()),
            parent_session: None,
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        let child = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "w1-done".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp-taste".to_owned()),
            parent_session: Some(lead.id.clone()),
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        // FakeSessionHost starts sessions as Working; test explicit --force dry-run vs apply.
        let mut dry = base_opts();
        dry.terminals = vec![child.id.clone()];
        dry.guard = CloseGuard::ForceOverride;
        dry.run_mode = RunMode::DryRun;
        let planned = run_close_with_host(&host, &dry, Some(&lead.id), &[])?.closed;
        assert_eq!(planned.len(), 1);
        assert_eq!(host.list_sessions()?.len(), 2);

        let mut apply = dry;
        apply.run_mode = RunMode::Execute;
        let closed = run_close_with_host(&host, &apply, Some(&lead.id), &[])?.closed;
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, child.id);
        assert_eq!(host.list_sessions()?.len(), 1);
        Ok(())
    }

    /// Regression: `fleet close --done` closed two workers whose agent turn had ended while
    /// their ledger jobs were still Running (not accepted), so they lost their land wakes.
    #[test]
    fn close_done_keeps_children_with_open_ledger_jobs() -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let mk = |label: &str, parent: Option<String>| {
            host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
                label: label.to_owned(),
                cwd: PathBuf::from("/work"),
                workspace_hint: Some("sp1".to_owned()),
                parent_session: parent,
                command: vec!["claude".to_owned()],
                env: BTreeMap::new(),
                metadata: BTreeMap::new(),
            })
        };
        let lead = mk("lead", None)?;
        let busy = mk("bay-timer-slim", Some(lead.id.clone()))?;
        let accepted = mk("deploy-promote", Some(lead.id.clone()))?;
        for s in [&busy, &accepted] {
            host.set_session_state(&s.id, AgentStatus::Done, Some(1))?;
        }
        let mut store = FleetStore::open_in_memory()?;
        for (name, sess) in [("bay-timer-slim", &busy), ("deploy-promote", &accepted)] {
            seed_worker_job(&mut store, name, "/repo", name, &sess.id, None, 1_000)?;
        }
        store.transition_job(
            "deploy-promote",
            JobState::Delivered,
            fleet_core::state::AttemptId(1),
            fleet_core::state::LeaseEpoch(1),
            Some("/proof.md"),
            2_000,
        )?;
        let open_jobs = store.list_open_jobs()?;

        let mut done = base_opts();
        done.scope = CloseScope::DoneChildren;
        done.run_mode = RunMode::DryRun;
        // Guard off (no ledger facts): both done children would close.
        assert_eq!(
            run_close_with_host(&host, &done, Some(&lead.id), &[])?
                .closed
                .len(),
            2
        );

        done.run_mode = RunMode::Execute;
        let outcome = run_close_with_host(&host, &done, Some(&lead.id), &open_jobs)?;
        let closed: Vec<&str> = outcome.closed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(closed, vec![accepted.id.as_str()]);
        assert_eq!(outcome.kept.len(), 1);
        assert_eq!(outcome.kept[0].0.id, busy.id);
        assert_eq!(
            outcome.kept[0].1,
            KeepReason::OpenLedgerJob {
                job_id: "bay-timer-slim".to_owned(),
                state: JobState::Running,
            }
        );

        // Naming the child explicitly still closes it.
        let mut explicit = base_opts();
        explicit.scope = CloseScope::DoneChildren;
        explicit.terminals = vec![busy.id.clone()];
        let outcome = run_close_with_host(&host, &explicit, Some(&lead.id), &open_jobs)?;
        assert_eq!(outcome.closed.len(), 1);
        let dropped =
            drop_open_jobs_for_closed_sessions(&mut store, &outcome.closed, &open_jobs, 3_000)?;
        assert_eq!(dropped, vec!["bay-timer-slim"]);
        let job = store
            .get_job("bay-timer-slim")?
            .ok_or("missing bay-timer-slim")?;
        assert_eq!(job.state, JobState::Dropped);
        assert_eq!(
            job.note.as_deref(),
            Some("session closed explicitly via fleet close")
        );
        assert_eq!(store.list_open_jobs()?.len(), 0);
        assert_eq!(host.list_sessions()?.len(), 1);
        Ok(())
    }

    #[test]
    fn format_done_children_reminder_handles_empty_singular_and_plural() {
        assert_eq!(format_done_children_reminder(&[]), None);

        let one = vec![mk_session(
            "t652",
            "sp-taste",
            Some("t63c"),
            AgentStatus::Done,
            "t1-app-profile",
        )];
        let msg_one = format_done_children_reminder(&one);
        assert!(
            msg_one
                .as_deref()
                .is_some_and(|m| m.contains("1 done child tab still open (t652)"))
        );

        let two = vec![
            one[0].clone(),
            mk_session(
                "t653",
                "sp-taste",
                Some("t63c"),
                AgentStatus::Done,
                "t1-foundation",
            ),
        ];
        let msg_two = format_done_children_reminder(&two);
        assert!(
            msg_two
                .as_deref()
                .is_some_and(|m| m.contains("2 done child tabs still open (t652, t653)"))
        );

        let mixed = vec![
            mk_session("t63c", "sp-taste", None, AgentStatus::Done, ""),
            one[0].clone(),
            mk_session(
                "t658",
                "sp-taste",
                Some("t63c"),
                AgentStatus::Working,
                "w-work",
            ),
            mk_session("t659", "sp-taste", Some("t63c"), AgentStatus::Done, "new"),
            mk_session("t64h", "sp-poe", Some("t62j"), AgentStatus::Done, "other"),
        ];
        let found = open_done_children(&mixed, "t63c", "t659");
        let ids: Vec<&str> = found.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["t652"]);
    }

    #[test]
    fn ensure_parent_report_instruction_appends_literal_hc_send_when_missing()
    -> Result<(), Box<dyn std::error::Error>> {
        let brief = "goal: fix bug\nreport file: /tmp/r.md; send one line to the lead";
        let injected = ensure_parent_report_instruction(Some(brief.to_owned()), Some("t69q"))
            .ok_or("prompt present")?;
        assert!(injected.starts_with(brief));
        assert!(injected.contains("hc send t69q \"<one-line summary> <report path>\""));

        // Already includes literal `hc send t69q` (even with flags) -> untouched.
        let explicit = "goal: fix bug\nrun `hc send --wait t69q \"done /tmp/r.md\"`";
        assert_eq!(
            ensure_parent_report_instruction(Some(explicit.to_owned()), Some("t69q")).as_deref(),
            Some(explicit)
        );

        // Prefix collision (`t69q1` != `t69q`) still injects `hc send t69q`.
        let wrong_id = "hc send t69q1 \"done\"";
        let fixed = ensure_parent_report_instruction(Some(wrong_id.to_owned()), Some("t69q"))
            .ok_or("prompt present")?;
        assert!(fixed.contains("hc send t69q \"<one-line summary> <report path>\""));

        // No parent (`--no-parent`) or no prompt -> untouched.
        assert_eq!(
            ensure_parent_report_instruction(Some(brief.to_owned()), None).as_deref(),
            Some(brief)
        );
        assert_eq!(ensure_parent_report_instruction(None, Some("t69q")), None);
        Ok(())
    }

    #[test]
    fn select_close_targets_allows_closing_finished_child_and_matches_workspace_via_parent()
    -> Result<(), Box<dyn std::error::Error>> {
        let lead = mk_session("t6cr", "sp-poe", None, AgentStatus::Working, "lead");
        let mut crashed = mk_session("t6dh", "", Some("t6cr"), AgentStatus::Unknown, "w58");
        crashed.liveness = SessionLiveness::Finished {
            exit_code: Some(1),
            reason: Some("exited".to_owned()),
        };
        crashed.attachment = SessionAttachment::Detached;

        let sessions = vec![lead, crashed];
        let by_id: BTreeMap<String, &SessionInfo> =
            sessions.iter().map(|s| (s.id.clone(), s)).collect();
        assert!(session_matches_workspace(&sessions[1], &by_id, "sp-poe"));

        let mut opts = base_opts();
        opts.terminals = vec!["t6dh".to_owned()];
        let picked = select_close_targets(&sessions, &opts, Some("t6cr"), None)?;
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].id, "t6dh");
        Ok(())
    }

    #[test]
    fn close_done_and_deliver_honor_keep_open_flag_and_label()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "lead".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp1".to_owned()),
            parent_session: None,
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        let w1 = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "w1".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp1".to_owned()),
            parent_session: Some(lead.id.clone()),
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        let w2 = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "w2-keep".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp1".to_owned()),
            parent_session: Some(lead.id.clone()),
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        let w3 = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "w3-flag".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp1".to_owned()),
            parent_session: Some(lead.id.clone()),
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;

        host.set_session_state(&w1.id, AgentStatus::Done, Some(1))?;
        host.set_session_state(&w2.id, AgentStatus::Done, Some(1))?;
        host.set_session_state(&w3.id, AgentStatus::Done, Some(1))?;
        host.set_label(&w2.id, KEEP_OPEN_LABEL_KEY, Some("1"))?;

        // `--done --keep-open w3-flag` closes only w1 (w2 has label, w3 excluded by CLI flag).
        let mut opts = base_opts();
        opts.scope = CloseScope::DoneChildren;
        opts.keep_open = vec!["w3-flag".to_owned()];
        let closed = run_close_with_host(&host, &opts, Some(&lead.id), &[])?.closed;
        let closed_ids: Vec<&str> = closed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(closed_ids, vec![w1.id.as_str()]);

        // `close_delivered_session` honors keep_open=true, honors fleet.keep_open=1 label,
        // refuses to close top-level lead, and closes eligible child w3 cleanly.
        assert!(!close_delivered_session(&host, &w3.id, true));
        assert!(!close_delivered_session(&host, &w2.id, false));
        assert!(!close_delivered_session(&host, &lead.id, false));
        assert!(close_delivered_session(&host, &w3.id, false));

        // w3 is gone, lead and w2 remain open.
        let remaining: Vec<String> = host.list_sessions()?.into_iter().map(|s| s.id).collect();
        assert!(remaining.contains(&lead.id));
        assert!(remaining.contains(&w2.id));
        assert!(!remaining.contains(&w3.id));
        Ok(())
    }

    #[test]
    fn seed_worker_job_registers_fences_active_and_reopens_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let seeded = seed_worker_job(
            &mut store,
            "w-k10",
            "fleet",
            "feat/k10",
            "t100",
            Some("tr-1".to_owned()),
            1_000,
        )?
        .ok_or("expected initial seed")?;
        assert_eq!(seeded.attempt.0, 1);
        assert_eq!(seeded.lease_epoch.0, 1);
        assert_eq!(seeded.session_id.as_deref(), Some("t100"));
        assert_eq!(seeded.trace_id.as_deref(), Some("tr-1"));

        // Active job stays fenced on duplicate spawn name.
        let dup = seed_worker_job(
            &mut store,
            "w-k10",
            "fleet",
            "feat/k10",
            "t101",
            Some("tr-2".to_owned()),
            2_000,
        )?;
        assert!(dup.is_none());
        let active = store.get_job("w-k10")?.ok_or("job exists")?;
        assert_eq!(active.session_id.as_deref(), Some("t100"));

        // Deliver job -> terminal state, then re-spawning with same name advances attempt/epoch.
        store.transition_job(
            "w-k10",
            fleet_core::state::JobState::Delivered,
            fleet_core::state::AttemptId(1),
            fleet_core::state::LeaseEpoch(1),
            Some("/tmp/proof.md"),
            3_000,
        )?;
        let reopened = seed_worker_job(
            &mut store,
            "w-k10",
            "fleet",
            "feat/k10",
            "t102",
            Some("tr-3".to_owned()),
            4_000,
        )?
        .ok_or("expected reopened job")?;
        assert_eq!(reopened.state, fleet_core::state::JobState::Running);
        assert_eq!(reopened.attempt.0, 2);
        assert_eq!(reopened.lease_epoch.0, 2);
        assert_eq!(reopened.session_id.as_deref(), Some("t102"));
        Ok(())
    }

    #[test]
    fn lead_model_defaults_apply_only_to_matching_lead_client() {
        let registry = ClientRegistry::with_overrides(&BTreeMap::new());
        let lead = fleet_core::config::LeadConfig {
            client: Some("agy".to_owned()),
            model: Some("gemini-4-neon-xhigh".to_owned()),
            effort: None,
        };
        assert_eq!(
            resolve_lead_model_effort(SpawnRole::SpaceLead, &lead, &registry, "agy", None, None),
            (Some("gemini-4-neon-xhigh".to_owned()), None)
        );
        // Explicit override wins.
        assert_eq!(
            resolve_lead_model_effort(
                SpawnRole::SpaceLead,
                &lead,
                &registry,
                "agy",
                Some("gemini-4-neon-medium"),
                None,
            ),
            (Some("gemini-4-neon-medium".to_owned()), None)
        );
        // Different client does not receive agy's lead model.
        assert_eq!(
            resolve_lead_model_effort(SpawnRole::SpaceLead, &lead, &registry, "claude", None, None),
            (None, None)
        );
        // Workers never inherit lead model.
        assert_eq!(
            resolve_lead_model_effort(SpawnRole::Worker, &lead, &registry, "agy", None, None),
            (None, None)
        );
    }

    #[test]
    fn lead_transfer_prompt_uses_handoff_path_or_custom() {
        let p = PathBuf::from("/tmp/handoff.md");
        assert!(build_lead_transfer_prompt(&p, None).contains("/tmp/handoff.md"));
        assert_eq!(
            build_lead_transfer_prompt(&p, Some("  custom prompt  ")),
            "custom prompt"
        );
    }

    #[test]
    fn build_lead_status_view_joins_workers_open_jobs_and_orphans()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = SimSessionHost::new();
        let lead = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "lead".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp-lead".to_owned()),
            parent_session: None,
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::from([
                ("herdr.role".to_owned(), "lead".to_owned()),
                ("herdr.lead.space".to_owned(), "sp-lead".to_owned()),
            ]),
        })?;
        let w1 = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "w-core".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp-lead".to_owned()),
            parent_session: Some(lead.id.clone()),
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        let orphan = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "w-orphan".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: None,
            parent_session: Some(lead.id.clone()),
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        let other = host.create_session(&fleet_adapters::session_host::CreateSessionRequest {
            label: "other-worker".to_owned(),
            cwd: PathBuf::from("/work"),
            workspace_hint: Some("sp-other".to_owned()),
            parent_session: None,
            command: vec!["agy".to_owned()],
            env: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })?;
        host.set_label(&w1.id, "fleet.error", Some("quota exhausted"))?;

        let mut store = FleetStore::open_in_memory()?;
        seed_worker_job(&mut store, "w-core", "fleet", "feat/c", &w1.id, None, 1_000)?;
        seed_worker_job(
            &mut store,
            "other-worker",
            "other",
            "feat/o",
            &other.id,
            None,
            1_000,
        )?;
        let open_jobs = store.list_open_jobs()?;
        let sessions = host.list_sessions()?;

        let view = build_lead_status_view(&host, &sessions, &open_jobs, Some("sp-lead"), None);
        assert_eq!(view.lead_session.as_deref(), Some(lead.id.as_str()));
        assert_eq!(view.workers.len(), 2);
        assert_eq!(view.open_jobs.len(), 1);
        assert_eq!(view.open_jobs[0].id, "w-core");
        assert_eq!(view.orphan_count, 1);
        assert_eq!(view.orphans, vec![orphan.id]);
        let core_worker = view
            .workers
            .iter()
            .find(|w| w.id == w1.id)
            .ok_or("missing w1")?;
        assert_eq!(core_worker.health_error.as_deref(), Some("quota exhausted"));
        assert_eq!(
            core_worker.job.as_ref().map(|j| j.id.as_str()),
            Some("w-core")
        );
        Ok(())
    }

    #[test]
    fn build_client_catalog_rows_emits_canonical_lead_argv()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cfg = fleet_core::config::FleetConfig::default();
        cfg.lead.client = Some("agy".to_owned());
        cfg.lead.model = Some("gemini-4-neon-xhigh".to_owned());
        cfg.clients.insert(
            "agy".to_owned(),
            fleet_core::config::ClientProfileConfig {
                executable: "agy".to_owned(),
                default_effort: Some("medium".to_owned()),
                launch_flags: vec![
                    "--dangerously-skip-permissions".to_owned(),
                    "--settings".to_owned(),
                    r#"{"trustedWorkspaces":["{cwd}"]}"#.to_owned(),
                ],
                ..Default::default()
            },
        );
        cfg.clients.insert(
            "opencode".to_owned(),
            fleet_core::config::ClientProfileConfig {
                executable: "opencode".to_owned(),
                default_model: Some("opencode/deepseek-v4.1-flash-free".to_owned()),
                ..Default::default()
            },
        );
        let registry = ClientRegistry::with_overrides(&cfg.clients);
        let rows = build_client_catalog_rows(&cfg, &registry, |_| true);
        let opencode = rows
            .iter()
            .find(|r| r.get("id").and_then(|v| v.as_str()) == Some("opencode"))
            .ok_or("missing opencode row")?;
        assert_eq!(
            opencode.get("lead_argv"),
            Some(&serde_json::json!(["opencode"]))
        );
        let agy = rows
            .iter()
            .find(|r| r.get("id").and_then(|v| v.as_str()) == Some("agy"))
            .ok_or("missing agy row")?;
        assert_eq!(agy.get("is_lead_default"), Some(&serde_json::json!(true)));
        assert_eq!(
            agy.get("lead_argv_state"),
            Some(&serde_json::json!("template"))
        );
        let argv: Vec<&str> = agy
            .get("lead_argv")
            .and_then(|v| v.as_array())
            .ok_or("missing lead_argv")?
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            argv,
            vec![
                "agy",
                "--dangerously-skip-permissions",
                "--settings",
                r#"{"trustedWorkspaces":["{cwd}"]}"#,
                "--model",
                "gemini-4-neon-xhigh",
            ]
        );
        Ok(())
    }

    #[test]
    fn inline_brief_materializes_and_passes_brief_lint_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cwd = dir.path().join("repo/.worktrees/w-core");
        let planned = plan_inline_brief(
            dir.path(),
            "herdr",
            "w-core",
            &cwd,
            &InlineBriefInput {
                goal: Some("Implement explicit states".to_owned()),
                done: Some("All tests green".to_owned()),
                inputs: vec!["/tmp/spec.md".to_owned()],
                owns: Some("Own only w-core; do not touch main".to_owned()),
                timebox: Some("45m".to_owned()),
            },
        )?;
        assert_eq!(
            planned.brief_path,
            dir.path().join("herdr/briefs/w-core.md")
        );
        assert_eq!(
            planned.report_path,
            dir.path().join("herdr/reports/w-core.md")
        );
        assert_eq!(
            fleet_core::brief_lint::lint_brief(&planned.content, Some("t7cf")),
            Vec::new()
        );
        write_materialized_brief(&planned)?;
        assert_eq!(
            std::fs::read_to_string(&planned.brief_path)?,
            planned.content
        );
        assert!(planned.report_path.parent().is_some_and(Path::is_dir));

        // Minimal `--goal` only also passes brief-lint with sensible defaults.
        let minimal = plan_inline_brief(
            dir.path(),
            "herdr",
            "w-min",
            &cwd,
            &InlineBriefInput {
                goal: Some("Quick fix".to_owned()),
                ..Default::default()
            },
        )?;
        assert_eq!(
            fleet_core::brief_lint::lint_brief(&minimal.content, None),
            Vec::new()
        );
        Ok(())
    }

    #[test]
    fn prepare_spawn_worktree_supports_dry_run_and_real_git_creation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        let repo_s = repo.to_string_lossy().into_owned();
        for args in [
            vec!["-C", &repo_s, "init", "-q", "-b", "main"],
            vec![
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
            let status = std::process::Command::new("git").args(&args).status()?;
            assert!(status.success());
        }

        let spec = WorktreeSpec {
            repo: repo_s,
            base_ref: "HEAD".to_owned(),
        };
        let dry = prepare_spawn_worktree(&spec, None, "w-dry", None, RunMode::DryRun)?;
        assert!(!dry.created);
        assert!(!dry.worktree_dir.exists());
        assert_eq!(dry.branch, "feat/w-dry");

        let real = prepare_spawn_worktree(&spec, None, "w-real", None, RunMode::Execute)?;
        assert!(real.created);
        assert!(real.worktree_dir.is_dir());
        assert!(worktree::is_registered_worktree(
            &real.repo_root,
            &real.worktree_dir
        ));
        worktree::remove_worktree(&real.repo_root, &real.worktree_dir, true, true)?;
        Ok(())
    }
}
