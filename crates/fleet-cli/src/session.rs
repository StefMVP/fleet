#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fleet_adapters::agent_client::{
    ClientProfile, ClientRegistry, ProfileLaunchRequest, build_profile_launch_argv,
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

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SpawnRole {
    #[default]
    Worker,
    SpaceLead,
}

#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SpawnOpts {
    pub(crate) name: String,
    pub(crate) cwd: Option<String>,
    pub(crate) space: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) account: Option<String>,
    pub(crate) no_fallback: bool,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) fast: bool,
    pub(crate) reason: String,
    pub(crate) job_class: Option<String>,
    pub(crate) task: Option<String>,
    pub(crate) task_file: Option<String>,
    pub(crate) no_brief_lint: bool,
    pub(crate) keep_open: bool,
    pub(crate) repo: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) no_parent: bool,
    pub(crate) role: SpawnRole,
    pub(crate) allow_owner: bool,
    pub(crate) hidden: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
    pub(crate) extra_args: Vec<String>,
}

pub(crate) struct AttachOpts {
    pub(crate) terminals: Vec<String>,
    pub(crate) space: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) orphans: bool,
    pub(crate) json: bool,
}

#[allow(clippy::struct_excessive_bools)]
pub(crate) struct CloseOpts {
    pub(crate) terminals: Vec<String>,
    pub(crate) done: bool,
    pub(crate) keep_open: Vec<String>,
    pub(crate) space: Option<String>,
    pub(crate) force: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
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

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_spawn(opts: &SpawnOpts) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let registry = ClientRegistry::with_overrides(&cfg.clients);

    let name = opts.name.trim().to_owned();
    if name.is_empty() {
        bail!("--name must not be empty");
    }

    let cwd = match opts.cwd.as_deref() {
        Some(raw) => expand_tilde(raw),
        None => std::env::current_dir().context("resolve current directory")?,
    };
    if !cwd.is_dir() {
        bail!("working directory does not exist: {}", cwd.display());
    }
    let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

    let caller_session = if opts.no_parent || opts.role == SpawnRole::SpaceLead {
        None
    } else {
        std::env::var("HC_TERMINAL_ID")
            .ok()
            .filter(|v| !v.trim().is_empty())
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

    if !opts.allow_owner {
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

    let raw_prompt = if let Some(ref tf) = opts.task_file {
        let expanded = expand_tilde(tf);
        let text = std::fs::read_to_string(&expanded).with_context(|| format!("read {tf}"))?;
        if !opts.no_brief_lint {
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
    if opts.hidden {
        metadata.insert("fleet.hidden".to_owned(), "1".to_owned());
    }
    if opts.keep_open {
        metadata.insert(KEEP_OPEN_LABEL_KEY.to_owned(), "1".to_owned());
    }

    let child_defaults_path = cfg.workers.child_defaults_path.clone();
    let load_defaults = |cid: &str| load_child_default(cid, child_defaults_path.as_deref());
    let is_installed = |bin: &str| commands::probe_tool(bin);
    let fallback_mode = if opts.no_fallback {
        FallbackMode::FailFastNoFallback
    } else {
        FallbackMode::AllowSubscriptionFallback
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
        fast: opts.fast,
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

    if opts.dry_run {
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
                        fast: opts.fast,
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
                "argv": argv,
                "env": env_map,
                "path": spawn_path,
                "hidden": opts.hidden,
                "trace_id": trace_id,
                "metadata": dry_metadata,
                "resolution": resolution,
            }))?
        );
        return Ok(());
    }

    let outcome = execute_spawn_with_fallback(
        &cfg,
        &registry,
        &probe,
        host.as_ref(),
        &SystemAlertSink,
        &coord_req,
        now_ms,
    )?;

    let created = outcome.session;
    let selected = outcome.selected;
    let argv = outcome.argv;
    let trust_prep = outcome.trust;

    if !opts.hidden && !created.is_mounted() {
        bail!(
            "session {} was created with attachment={} and is NOT mounted in a visible workspace tab",
            created.id,
            created.attachment.state_label()
        );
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

    if opts.json {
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
                "resolution": outcome.resolution,
                "runtime_rejections": outcome.runtime_rejections,
                "open_done_children": open_done_ids,
            }))?
        );
    } else {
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
    if opts.terminals.is_empty() && !opts.done {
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

    if opts.done {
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

    for raw in &opts.terminals {
        let target = resolve_session_ref(sessions, raw, caller_session)?;
        if caller_session.is_some_and(|c| target.id == c) {
            bail!("refused: cannot close caller session {}", target.id);
        }
        if !opts.force {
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
    let outcome = if opts.done && !opts.force {
        partition_done_targets(host, opts, targets, open_jobs)
    } else {
        CloseOutcome {
            closed: targets,
            kept: Vec::new(),
        }
    };
    if !opts.dry_run {
        for target in &outcome.closed {
            host.close_session(&target.id)
                .with_context(|| format!("close session {}", target.id))?;
        }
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

pub(crate) fn cmd_close(opts: &CloseOpts) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let host = commands::build_session_host(&cfg)?;
    let caller = std::env::var("HC_TERMINAL_ID")
        .ok()
        .filter(|v| !v.trim().is_empty());

    let open_jobs = FleetStore::open(&commands::default_db_path())?.list_open_jobs()?;
    let outcome = run_close_with_host(host.as_ref(), opts, caller.as_deref(), &open_jobs)?;
    let targets = &outcome.closed;

    if opts.json {
        let kept: Vec<serde_json::Value> = outcome
            .kept
            .iter()
            .map(|(s, reason)| serde_json::json!({"id": s.id, "reason": reason.to_string()}))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dry_run": opts.dry_run,
                "closed": targets,
                "kept": kept,
            }))?
        );
        return Ok(());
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
        let verb = if opts.dry_run {
            "Would close"
        } else {
            "Closed"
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

    let tab_name = opts
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                resolved_space
                    .as_deref()
                    .map_or_else(|| "lead".to_owned(), |sp| format!("{sp}-lead"))
            },
            str::to_owned,
        );

    let prompt = build_lead_transfer_prompt(&handoff, opts.prompt.as_deref());

    let spawn_opts = SpawnOpts {
        name: tab_name,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        space: resolved_space.clone(),
        client: opts.client.clone(),
        account: None,
        no_fallback: false,
        model: opts.model.clone(),
        effort: opts.effort.clone(),
        fast: false,
        reason: "lead transfer".to_owned(),
        job_class: None,
        task: Some(prompt),
        task_file: None,
        no_brief_lint: true,
        keep_open: false,
        repo: None,
        branch: None,
        no_parent: true,
        role: SpawnRole::SpaceLead,
        allow_owner: true,
        hidden: false,
        dry_run: opts.dry_run,
        json: opts.json,
        extra_args: Vec::new(),
    };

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

pub(crate) fn cmd_clients(json: bool) -> Result<()> {
    let cfg = commands::load_config_or_default();
    let registry = ClientRegistry::with_overrides(&cfg.clients);
    let lead_client_id = cfg
        .lead
        .client
        .as_deref()
        .and_then(|c| registry.lookup(c))
        .map(|p| p.id);
    let rows: Vec<serde_json::Value> = registry
        .list()
        .into_iter()
        .map(|p| {
            let installed = commands::probe_tool(&p.executable);
            let (def_model, def_effort) =
                load_child_default(&p.id, cfg.workers.child_defaults_path.as_deref());
            let is_lead_default = lead_client_id.as_deref() == Some(p.id.as_str());
            let lead_model = is_lead_default.then(|| cfg.lead.model.clone()).flatten();
            let lead_effort = is_lead_default.then(|| cfg.lead.effort.clone()).flatten();
            serde_json::json!({
                "id": p.id,
                "executable": p.executable,
                "installed": installed,
                "enabled": cfg.workers.client_enabled(&p.id),
                "aliases": p.aliases,
                "prompt_flag": p.prompt_flag,
                "supports_effort": p.supports_effort(),
                "trust_strategy": p.trust_strategy,
                "default_model": p.default_model.clone().or(def_model),
                "default_effort": p.default_effort.clone().or(def_effort),
                "is_lead_default": is_lead_default,
                "lead_model": lead_model,
                "lead_effort": lead_effort,
            })
        })
        .collect();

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
            done: false,
            keep_open: Vec::new(),
            space: None,
            force: false,
            dry_run: false,
            json: false,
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
        done_opts.done = true;
        let done_picked = select_close_targets(&sessions, &done_opts, Some("t1"), None)?;
        let done_ids: Vec<&str> = done_picked.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(done_ids, vec!["t2"]);

        // Refuses self even with --force.
        let mut self_opts = base_opts();
        self_opts.terminals = vec!["t1".to_owned()];
        self_opts.force = true;
        assert!(select_close_targets(&sessions, &self_opts, Some("t1"), None).is_err());

        // Refuses another lead's child without --force; allows with --force.
        let mut other_opts = base_opts();
        other_opts.terminals = vec!["t9".to_owned()];
        assert!(select_close_targets(&sessions, &other_opts, Some("t1"), None).is_err());
        other_opts.force = true;
        assert_eq!(
            select_close_targets(&sessions, &other_opts, Some("t1"), None)?.len(),
            1
        );

        // Refuses working and blocked children without --force; allows with --force.
        for active in ["t4", "t5"] {
            let mut active_opts = base_opts();
            active_opts.terminals = vec![active.to_owned()];
            assert!(select_close_targets(&sessions, &active_opts, Some("t1"), None).is_err());
            active_opts.force = true;
            assert_eq!(
                select_close_targets(&sessions, &active_opts, Some("t1"), None)?.len(),
                1
            );
        }

        // --done with --space selects only done children in that space, never top-level t1.
        let mut sp_opts = base_opts();
        sp_opts.done = true;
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
        top_opts.force = true;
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
        dry.force = true;
        dry.dry_run = true;
        let planned = run_close_with_host(&host, &dry, Some(&lead.id), &[])?.closed;
        assert_eq!(planned.len(), 1);
        assert_eq!(host.list_sessions()?.len(), 2);

        let mut apply = dry;
        apply.dry_run = false;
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
        done.done = true;
        done.dry_run = true;
        // Guard off (no ledger facts): both done children would close.
        assert_eq!(
            run_close_with_host(&host, &done, Some(&lead.id), &[])?
                .closed
                .len(),
            2
        );

        done.dry_run = false;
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
        explicit.done = true;
        explicit.terminals = vec![busy.id.clone()];
        let outcome = run_close_with_host(&host, &explicit, Some(&lead.id), &open_jobs)?;
        assert_eq!(outcome.closed.len(), 1);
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
        opts.done = true;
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
}
