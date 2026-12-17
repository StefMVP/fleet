#![allow(clippy::print_stdout, clippy::print_stderr)]

mod accounts;
mod batch;
mod bot;
mod browser;
mod commands;
mod env_cmd;
mod gate;
mod intake;
mod session;
mod watch;

use std::ffi::OsStr;
use std::path::Path;

use anyhow::Result;
use clap::{Parser, Subcommand};
use fleet_core::config::FleetConfig;

#[derive(Debug, Parser)]
#[command(
    name = "fleet",
    version,
    about = "Run coding agents and isolated jobs across your machines."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum AccountsAction {
    /// Turn an account on (`[workers.accounts.NAME]` in fleet.toml).
    Enable { name: String },
    /// Turn an account off: dispatch, Herdr menus and usage panels skip it.
    Disable { name: String },
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Install the host Chromium launcher or verify hardware playback.
    Browser {
        #[command(subcommand)]
        action: browser::Action,
    },
    /// Detect installed CLIs/backends and generate a portable `fleet.toml`.
    Init {
        #[arg(long)]
        write: bool,
    },
    /// Print the generated JSON Schema for `fleet.toml`.
    Schema,
    /// Check local host tools, session hosts, sandbox providers, and installed agent CLIs.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Emit a live fleet throughput, node health, and bottleneck snapshot.
    Snapshot {
        #[arg(long)]
        json: bool,
    },
    /// Show live fleet health and Theory-of-Constraints bottleneck view.
    Top,
    /// Show learned p95 resource profiles and auto-sizing recommendations.
    Sizing {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show cluster throughput, Flow Score, host skew, failure waste, and rebalance actions.
    Throughput {
        #[arg(long)]
        json: bool,
    },
    /// Stream live fleet snapshots as JSON lines (for desktop bar plugins and monitors).
    Stream {
        #[arg(long, default_value_t = 5)]
        interval_secs: u64,
        #[arg(long)]
        count: Option<u64>,
    },
    /// Show which backend would be selected for a workload right now across all configured nodes.
    Route {
        #[arg(long, default_value_t = 2)]
        cpus: u32,
        #[arg(long, default_value_t = 2048)]
        memory_mb: u64,
        #[arg(long)]
        base: Option<String>,
        #[arg(long = "cap")]
        capabilities: Vec<String>,
        /// Exclude named backends from selection and ranking (repeatable).
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        /// Output eligible online, non-critical backend names one per line ordered by score (best first).
        #[arg(long, conflicts_with = "json")]
        hosts_only: bool,
        #[arg(long)]
        fresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// Fan out multiple independent checks across healthy backends with fail-fast, auto-sizing, and caching.
    Batch {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        workdir: Option<String>,
        /// Local Git repository or bare mirror to sync and check out for every batch spec.
        #[arg(long = "git-mirror", visible_alias = "git-repo")]
        git_mirror: Option<String>,
        /// Git revision (commit SHA or ref) to check out from `--git-mirror` (defaults to `HEAD`).
        #[arg(long)]
        rev: Option<String>,
        /// Optional base Git revision exported as `LAND_BASE_SHA` and pushed alongside `--rev`.
        #[arg(long)]
        git_base: Option<String>,
        #[arg(long)]
        cache_key: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long = "cap")]
        capabilities: Vec<String>,
        #[arg(long)]
        fail_fast: bool,
        #[arg(long)]
        no_auto_size: bool,
        /// Override the 2-round consecutive failure stop-loss guard.
        #[arg(long)]
        force: bool,
        #[arg(long, default_value_t = 600)]
        timeout_secs: u64,
        #[arg(long)]
        json: bool,
        #[arg(long = "spec", required = true)]
        specs: Vec<String>,
    },
    /// Mark a backend as draining (stops new admissions and prints rebalance actions).
    Drain { backend: String },
    /// Resume admissions on a previously drained backend.
    Undrain { backend: String },
    /// Show open ledger jobs, sandbox tasks, and draining backends.
    Status {
        #[arg(long)]
        json: bool,
        /// Show full historical sandbox task list instead of active + 20 most recent.
        #[arg(long)]
        all: bool,
    },
    /// Externalize inline SQLite logs to zstd blobs, prune expired cache/blobs, and VACUUM fleet.db.
    Compact {
        /// Re-run inline blob externalization and VACUUM even if already migrated.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Record attempt-fenced progress on an open job.
    Progress {
        #[arg(long)]
        id: String,
        /// Optional attempt fence (defaults to the open job's current attempt).
        #[arg(long)]
        attempt: Option<u64>,
        /// Optional lease epoch fence (defaults to the open job's current lease epoch).
        #[arg(long)]
        epoch: Option<u64>,
        #[arg(long)]
        note: String,
    },
    /// Mark an open job delivered with proof (attempt-fenced).
    Deliver {
        #[arg(long)]
        id: String,
        /// Optional attempt fence (defaults to the open job's current attempt).
        #[arg(long)]
        attempt: Option<u64>,
        /// Optional lease epoch fence (defaults to the open job's current lease epoch).
        #[arg(long)]
        epoch: Option<u64>,
        #[arg(long)]
        proof: String,
        /// Keep the worker's terminal tab open instead of auto-closing it on delivery.
        #[arg(long)]
        keep_open: bool,
    },
    /// Route a voice or text request to an open Herdr space or create a new space + lead.
    Intake {
        /// User request text to route.
        #[arg(long)]
        text: String,
        /// Execute the routing decision (without this flag, plans only).
        #[arg(long)]
        execute: bool,
        /// Explicitly confirm a target space ID/name or `new` to create a new space.
        #[arg(long)]
        confirm_space: Option<String>,
        /// Explicit existing workspace folder override.
        #[arg(long)]
        folder: Option<String>,
        /// Optional coding agent client when spawning a new lead.
        #[arg(long)]
        client: Option<String>,
        /// Skip local and cloud LLM routing; use deterministic keyword/repo fallback only.
        #[arg(long)]
        no_llm: bool,
        /// Emit strict machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Spawn an interactive coding agent attached as a visible tab in the current workspace.
    Spawn(Box<SpawnArgs>),
    /// Attach existing unattached terminals (or `--orphans`) as visible named tabs in their space.
    Attach {
        /// Terminal IDs to attach (omit or pass `--orphans` to repair all unattached children).
        terminals: Vec<String>,
        /// Target workspace / Herdr space name or ID.
        #[arg(long)]
        space: Option<String>,
        /// Optional tab name override.
        #[arg(long)]
        name: Option<String>,
        /// Repair all live unattached child terminals whose parent belongs to a space.
        #[arg(long)]
        orphans: bool,
        #[arg(long)]
        json: bool,
    },
    /// List interactive agent sessions with workspace attachment status (`--all` includes finished).
    Sessions {
        #[arg(long)]
        space: Option<String>,
        #[arg(long)]
        unattached: bool,
        /// Include finished/exited sessions retained by the session host.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Close finished child worker sessions (or `--done` for all done children of the caller/space).
    Close {
        /// Terminal IDs or unique worker names to close.
        terminals: Vec<String>,
        /// Close all `done` child sessions of the caller (or of `--space`).
        #[arg(long)]
        done: bool,
        /// Keep these terminal IDs or names open when running `--done`.
        #[arg(long = "keep-open")]
        keep_open: Vec<String>,
        /// Target workspace / Herdr space name or ID (required with `--done` outside a lead).
        #[arg(long)]
        space: Option<String>,
        /// Override ownership and active-work (`working`/`blocked`) guards (never closes self).
        #[arg(long)]
        force: bool,
        /// Show which sessions would be closed without closing them.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// List worker accounts, or turn one on or off (`fleet accounts enable|disable NAME`).
    Accounts {
        #[command(subcommand)]
        action: Option<AccountsAction>,
        #[arg(long)]
        json: bool,
    },
    /// List registered and installed coding agent clients (data-driven, zero hardcoding).
    Clients {
        #[arg(long)]
        json: bool,
    },
    /// Manage Herdr space leadership (`status`, `transfer`).
    Lead {
        #[command(subcommand)]
        command: LeadCommands,
    },
    /// Push a structured Fleet signal (`timebox`, `quota`, `wake`, `stall`, `drain`) to a session.
    Signal {
        #[arg(long)]
        session: String,
        #[arg(long)]
        kind: String,
        #[arg(long, default_value = "")]
        detail: String,
        /// Optional deterministic event ID for idempotent wake signal deduplication.
        #[arg(long)]
        event_id: Option<String>,
    },
    /// Run the single-actor Fleet scheduler & sandbox recovery daemon loop.
    Serve {
        #[arg(long, default_value_t = 5)]
        interval_secs: u64,
        #[arg(long)]
        max_ticks: Option<u64>,
    },
    /// Register, list, or cancel explicit external waits (`gh-run`, `land`, `job`).
    Watch {
        #[command(subcommand)]
        command: WatchCommands,
    },
    /// Sandbox job execution commands (also available via the `job` multicall alias).
    Job {
        #[command(subcommand)]
        command: JobCommands,
    },
    /// Fast Btrfs-snapshot-aware Git worktree management (`new`, `rm`, `refresh-template`).
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommands,
    },
    /// Declarative check graph (`checks.toml`) runner, validator, and stack preset engine.
    Gate {
        #[command(subcommand)]
        command: GateCommands,
    },
    /// Manage external resource leases (`acquire`, `release`, `ls`) for slot accounting.
    Lease {
        #[command(subcommand)]
        command: LeaseCommands,
    },
    /// Check and sync repo `[env]` requirements (`tools`, `assets`, `mise_trust`) across hosts.
    Env {
        #[command(subcommand)]
        command: EnvCommands,
    },
    /// Manage Herdr Bot spaces, scheduled routines, unread state, and idle context rotation.
    Bot {
        #[command(subcommand)]
        command: bot::BotCommands,
    },
    /// Internal process-tree resource measurement wrapper used by remote sandboxes.
    #[command(name = "_measure", hide = true)]
    Measure {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, clap::Args)]
struct SpawnArgs {
    /// Human-readable worker / tab name.
    #[arg(long)]
    name: String,
    /// Working directory (defaults to current directory).
    #[arg(long)]
    cwd: Option<String>,
    /// Create a linked Git worktree at `<repo>/.worktrees/<name>` (O(1) Btrfs snapshot when warm template exists) and use it as `--cwd`.
    #[arg(long, num_args = 0..=1, default_missing_value = ".")]
    worktree: Option<String>,
    /// Base Git ref when creating a worktree via `--worktree` (defaults to `origin/main`).
    #[arg(long, default_value = "origin/main")]
    worktree_base: String,
    /// Target workspace / Herdr space name or ID (defaults to caller's space).
    #[arg(long)]
    space: Option<String>,
    /// Coding agent client (`agy`, `claude`, `codex`, `opencode`, `cursor`, `pi`, or any CLI/profile).
    #[arg(long, alias = "engine")]
    client: Option<String>,
    /// Explicit account name from `[workers.accounts]` (the only way to toggle onto an `api-key` account).
    #[arg(long)]
    account: Option<String>,
    /// Fail instead of automatically falling back to another configured subscription client.
    #[arg(long)]
    no_fallback: bool,
    /// Model override (defaults to job-class or child-defaults for the selected client).
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort override (`low`, `medium`, `high`, `xhigh`, `max`).
    #[arg(long)]
    effort: Option<String>,
    /// Enable fast mode (requires `--reason`).
    #[arg(long)]
    fast: bool,
    /// Reason required for high/xhigh/max effort or fast mode.
    #[arg(long, default_value = "")]
    reason: String,
    /// Job class (`mechanical`, `watch`, `diagnosis`, `design`) for model/effort selection.
    #[arg(long)]
    job_class: Option<String>,
    /// Initial interactive prompt sent at launch.
    #[arg(long)]
    task: Option<String>,
    /// Read initial interactive prompt from a file.
    #[arg(long)]
    task_file: Option<String>,
    /// Inline brief goal (materializes `~/.local/share/herdr-lead/<space>/briefs/<name>.md` and allocates report path).
    #[arg(long)]
    goal: Option<String>,
    /// Inline brief done criteria.
    #[arg(long)]
    done: Option<String>,
    /// Inline brief input file/path/URL (repeatable).
    #[arg(long = "inputs")]
    inputs: Vec<String>,
    /// Inline brief ownership / do-not-touch scope.
    #[arg(long)]
    owns: Option<String>,
    /// Inline brief timebox (e.g. `30m`, defaults to `30m` when inline brief flags are used).
    #[arg(long)]
    timebox: Option<String>,
    /// Skip automatic brief-lint validation on `--task-file`.
    #[arg(long)]
    no_brief_lint: bool,
    /// Mark the spawned worker tab to stay open on `fleet deliver` / `fleet close --done`.
    #[arg(long)]
    keep_open: bool,
    /// Record an attempt-fenced ledger job for this repo.
    #[arg(long)]
    repo: Option<String>,
    /// Branch name when recording a ledger job.
    #[arg(long)]
    branch: Option<String>,
    /// Do not link parent terminal.
    #[arg(long)]
    no_parent: bool,
    /// Spawn as a space lead (implies `--no-parent`, stamps `herdr.role=lead` + `herdr.lead.space=<space>`, omits worker labels).
    #[arg(long)]
    lead: bool,
    /// Explicitly allow spawning inside an owner checkout.
    #[arg(long)]
    allow_owner: bool,
    /// Explicitly create an unattached background terminal (opt-out of visible tab).
    #[arg(long)]
    hidden: bool,
    /// Print resolved launch plan without starting the terminal.
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
    /// Extra arguments appended to the client command.
    #[arg(last = true)]
    extra_args: Vec<String>,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, clap::Args)]
struct JobRunArgs {
    #[arg(long)]
    id: Option<String>,
    #[arg(long)]
    repo: Option<String>,
    #[arg(long)]
    check: Option<String>,
    #[arg(long)]
    backend: Option<String>,
    #[arg(long)]
    workdir: Option<String>,
    /// Local Git repository or bare mirror to sync to the selected backend.
    ///
    /// When `job.toml` at `--rev` lists `[outputs].paths` (relative paths or globs), fleet copies
    /// the existing matches out of the job checkout after the command ends (pass or fail) into
    /// `<repo>/.fleet-outputs/<job id>/` (bare mirrors: `~/.local/state/fleet/outputs/<job id>/`)
    /// and prints the folder on stderr. Missing paths are skipped; sets over 1 GiB are not copied.
    #[arg(long = "git-mirror", visible_alias = "git-repo")]
    git_mirror: Option<String>,
    /// Git revision (commit SHA or ref) to check out from `--git-mirror` (defaults to `HEAD`).
    #[arg(long)]
    rev: Option<String>,
    /// Optional base Git revision exported as `LAND_BASE_SHA` and pushed alongside `--rev`.
    #[arg(long)]
    git_base: Option<String>,
    #[arg(long)]
    base: Option<String>,
    #[arg(long)]
    cache_key: Option<String>,
    #[arg(long = "cap")]
    capabilities: Vec<String>,
    #[arg(long, default_value_t = 2)]
    cpus: u32,
    #[arg(long)]
    memory_mb: Option<u64>,
    #[arg(long, default_value_t = 600)]
    timeout_secs: u64,
    #[arg(long)]
    auto_size: bool,
    /// Disable automatic learned p95 resource sizing (enabled by default).
    #[arg(long)]
    no_auto_size: bool,
    #[arg(long)]
    dry_run: bool,
    /// Override the 2-round consecutive failure stop-loss guard.
    #[arg(long)]
    force: bool,
    #[arg(long)]
    json: bool,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum GateCommands {
    /// Validate checks.toml syntax, presets, and tracked input globs against HEAD.
    Validate {
        #[arg(long, default_value = ".")]
        repo: String,
        #[arg(long, default_value = "checks.toml")]
        config: String,
        #[arg(long)]
        json: bool,
    },
    /// List checks selected for a tier and diff base.
    List {
        #[arg(long, default_value = ".")]
        repo: String,
        #[arg(long, default_value = "checks.toml")]
        config: String,
        #[arg(long, default_value = "land")]
        tier: String,
        #[arg(long, default_value = "origin/main")]
        base: String,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run checks for a tier with auto tree-hash caching and abort-on-fast-fail.
    Run {
        #[arg(long, default_value = ".")]
        repo: String,
        #[arg(long, default_value = "checks.toml")]
        config: String,
        #[arg(long, default_value = "land")]
        tier: String,
        #[arg(long, default_value = "origin/main")]
        base: String,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        quiet_pass: bool,
        #[arg(long)]
        workers: Option<usize>,
        #[arg(long)]
        cache_dir: Option<String>,
        /// Run checks locally instead of auto-offloading on lab (caps default workers to 2 on lab).
        #[arg(long)]
        local: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run declarative autofix commands from checks.toml for selected checks.
    Fix {
        #[arg(long, default_value = ".")]
        repo: String,
        #[arg(long, default_value = "checks.toml")]
        config: String,
        #[arg(long, default_value = "pre-submit")]
        tier: String,
        #[arg(long, default_value = "origin/main")]
        base: String,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Scaffold starter checks.toml and .test-guard.toml by auto-detecting repo stacks.
    Init {
        #[arg(long, default_value = ".")]
        repo: String,
        /// Optional comma-separated stacks (rust,python,nextjs,docker); auto-detected if omitted.
        #[arg(long)]
        stack: Option<String>,
        /// Write files into the repository instead of printing to stdout.
        #[arg(long)]
        write: bool,
        /// Overwrite existing checks.toml or .test-guard.toml when used with --write.
        #[arg(long)]
        force: bool,
    },
}

fn dispatch_gate(command: GateCommands) -> Result<()> {
    match command {
        GateCommands::Validate { repo, config, json } => {
            gate::cmd_gate_validate(Path::new(&repo), &config, json)
        }
        GateCommands::List {
            repo,
            config,
            tier,
            base,
            all,
            json,
        } => gate::cmd_gate_list(Path::new(&repo), &config, &tier, &base, all, json),
        GateCommands::Run {
            repo,
            config,
            tier,
            base,
            all,
            quiet_pass,
            workers,
            cache_dir,
            local,
            json,
        } => {
            let output = if json {
                fleet_core::gate::GateOutputMode::Json
            } else {
                fleet_core::gate::GateOutputMode::Human { quiet_pass }
            };
            gate::cmd_gate_run(&gate::GateRunOpts {
                repo: Path::new(&repo),
                config_rel: &config,
                tier_raw: &tier,
                base: &base,
                run_all: all,
                local,
                output,
                workers_opt: workers,
                cache_dir_opt: cache_dir.as_deref(),
            })
        }
        GateCommands::Fix {
            repo,
            config,
            tier,
            base,
            all,
            json,
        } => gate::cmd_gate_fix(Path::new(&repo), &config, &tier, &base, all, json),
        GateCommands::Init {
            repo,
            stack,
            write,
            force,
        } => gate::cmd_gate_init(Path::new(&repo), stack.as_deref(), write, force),
    }
}

#[derive(Debug, Subcommand)]
enum LeadCommands {
    /// Show live workers, matching open ledger jobs, and orphan count for a space in one call.
    Status {
        /// Target workspace / Herdr space name or ID (defaults to caller's space).
        #[arg(long)]
        space: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Transfer space leadership to a fresh successor using `[lead]` defaults.
    Transfer {
        /// Path to the handoff markdown file for the successor lead.
        #[arg(long)]
        handoff: String,
        /// Target workspace / Herdr space name or ID (defaults to caller's space).
        #[arg(long)]
        space: Option<String>,
        /// Working directory for the successor lead (defaults to current directory).
        #[arg(long)]
        cwd: Option<String>,
        /// Tab/session name for the successor lead (defaults to `<space>-lead` or `lead`).
        #[arg(long)]
        name: Option<String>,
        /// Override `[lead].client` (e.g. `agy`, `claude`, `codex`).
        #[arg(long)]
        client: Option<String>,
        /// Override `[lead].model`.
        #[arg(long)]
        model: Option<String>,
        /// Override `[lead].effort`.
        #[arg(long)]
        effort: Option<String>,
        /// Override the default handoff prompt sent to the successor.
        #[arg(long)]
        prompt: Option<String>,
        /// Preview the planned transfer without mutating labels or spawning.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum WatchCommands {
    /// Register an external wait (`gh-run`, `land`, `job`) and set `waiting=<kind>:<target>` on the session.
    ///
    /// The session gets one wake per stall episode (no progress for `--stall-secs`) and one
    /// final wake (completed, failed, or expired). A stall never ends the watch.
    Add {
        #[arg(long)]
        kind: String,
        /// gh-run: run ID, `OWNER/REPO:ID`, or the run URL. land: submission ID. job: task or job ID.
        #[arg(long)]
        target: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        session: Option<String>,
        /// Seconds without progress before a stall wake [default: gh-run 420, land/job 180].
        #[arg(long = "stall-secs")]
        stall_secs: Option<u64>,
        /// Seconds after registration before the watch expires with a final wake [default: 86400].
        #[arg(long = "expire-secs")]
        expire_secs: Option<u64>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List registered external waits.
    Ls {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Cancel an active wait and clear the session's `waiting=` label.
    Cancel {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum JobCommands {
    /// Print sandbox engine version and available providers.
    Info,
    /// List recorded sandbox tasks.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Route and run a command across configured local/remote backends with resource telemetry.
    Run(Box<JobRunArgs>),
}

#[derive(Debug, Subcommand)]
enum WorktreeCommands {
    /// Create a linked Git worktree (uses O(1) Btrfs subvolume snapshot when warm template exists).
    New {
        /// Repository root directory (defaults to current directory).
        #[arg(long)]
        repo: Option<String>,
        /// Directory label under `<repo>/.worktrees/<label>`.
        #[arg(long)]
        label: String,
        /// Branch name to create.
        #[arg(long)]
        branch: String,
        /// Base Git ref (defaults to `origin/main`).
        #[arg(long, default_value = "origin/main")]
        base_ref: String,
        #[arg(long)]
        json: bool,
    },
    /// Remove a linked Git worktree (atomic `.trash/` move + O(1) Btrfs subvolume delete).
    Rm {
        /// Worktree directory path to remove.
        path: String,
        /// Repository root directory (defaults to current directory).
        #[arg(long)]
        repo: Option<String>,
        /// Remove even if uncommitted changes exist.
        #[arg(long)]
        force: bool,
        /// Wait for non-Btrfs / unprivileged cleanup to complete before returning.
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        json: bool,
    },
    /// Create or refresh the warm Btrfs subvolume template at `<repo>/.worktrees/.template-main`.
    RefreshTemplate {
        /// Repository root directory (defaults to current directory).
        #[arg(long)]
        repo: Option<String>,
        /// Base Git ref (defaults to `origin/main`).
        #[arg(long, default_value = "origin/main")]
        base_ref: String,
        #[arg(long)]
        json: bool,
    },
}

fn dispatch_worktree(command: WorktreeCommands) -> Result<()> {
    use fleet_dispatch::worktree;
    let resolve_repo = |repo: Option<String>| -> Result<std::path::PathBuf> {
        match repo {
            Some(r) => Ok(std::path::PathBuf::from(r)),
            None => Ok(std::env::current_dir()?),
        }
    };
    match command {
        WorktreeCommands::New {
            repo,
            label,
            branch,
            base_ref,
            json,
        } => {
            let repo_root = resolve_repo(repo)?;
            let created = worktree::create_worktree(&repo_root, &label, &branch, &base_ref)?;
            let btrfs_subvol = worktree::is_btrfs_subvolume(&created);
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "path": created,
                        "branch": branch,
                        "btrfs_snapshot": btrfs_subvol,
                    })
                );
            } else {
                println!("{}", created.display());
            }
            Ok(())
        }
        WorktreeCommands::Rm {
            path,
            repo,
            force,
            sync,
            json,
        } => {
            let repo_root = resolve_repo(repo)?;
            let target = std::path::PathBuf::from(&path);
            worktree::remove_worktree(&repo_root, &target, force, sync)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "removed": target,
                        "force": force,
                        "sync": sync,
                    })
                );
            } else {
                println!("Removed {}", target.display());
            }
            Ok(())
        }
        WorktreeCommands::RefreshTemplate {
            repo,
            base_ref,
            json,
        } => {
            let repo_root = resolve_repo(repo)?;
            let tpl = worktree::refresh_template(&repo_root, &base_ref)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "template": tpl,
                        "base_ref": base_ref,
                    })
                );
            } else {
                println!("{}", tpl.display());
            }
            Ok(())
        }
    }
}

#[derive(Debug, Subcommand)]
enum LeaseCommands {
    /// Acquire a resource lease on a backend for external jobs (`land`, `BuildKit`, etc.).
    Acquire {
        #[arg(long)]
        backend: String,
        #[arg(long, default_value_t = 2)]
        cpus: u32,
        #[arg(long, default_value_t = 2048)]
        memory_mb: u64,
        #[arg(long)]
        owner: String,
        #[arg(long, default_value_t = 900)]
        ttl_secs: u64,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Release an active resource lease by ID.
    Release {
        lease_id: String,
        #[arg(long)]
        json: bool,
    },
    /// List active (non-expired, live-PID) resource leases.
    Ls {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum EnvCommands {
    /// Verify repo `[env]` requirements (`tools`, `assets`, `mise_trust`, `required_env`).
    Check {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        hosts: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Sync missing `[env]` assets via rsync and run `mise trust`, then re-check.
    Sync {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        hosts: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

fn dispatch_lease(command: LeaseCommands) -> Result<()> {
    match command {
        LeaseCommands::Acquire {
            backend,
            cpus,
            memory_mb,
            owner,
            ttl_secs,
            pid,
            json,
        } => commands::cmd_lease_acquire(&backend, cpus, memory_mb, &owner, ttl_secs, pid, json),
        LeaseCommands::Release { lease_id, json } => commands::cmd_lease_release(&lease_id, json),
        LeaseCommands::Ls { json } => commands::cmd_lease_ls(json),
    }
}

fn dispatch_env(command: EnvCommands) -> Result<()> {
    match command {
        EnvCommands::Check { repo, hosts, json } => {
            env_cmd::cmd_env_check(repo.as_deref(), hosts.as_deref(), json)
        }
        EnvCommands::Sync { repo, hosts, json } => {
            env_cmd::cmd_env_sync(repo.as_deref(), hosts.as_deref(), json)
        }
    }
}

fn dispatch_job(command: JobCommands) -> Result<()> {
    match command {
        JobCommands::Info => {
            println!(
                "fleet job engine v{} (providers: microsandbox, docker, ssh-dir, local, fake)",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
        JobCommands::Ls { json } => commands::cmd_job_ls(json),
        JobCommands::Run(args) => commands::cmd_job_run(commands::JobRunOpts {
            id: args.id,
            repo: args.repo,
            check: args.check,
            backend_override: args.backend,
            workdir: args.workdir,
            git_mirror: args.git_mirror,
            rev: args.rev,
            git_base: args.git_base,
            base_key: args.base,
            cache_key: args.cache_key,
            capabilities: args.capabilities.into_iter().collect(),
            cpus: args.cpus,
            memory_mb: args.memory_mb.map_or(
                commands::MemoryBudget::Default(2048),
                commands::MemoryBudget::Explicit,
            ),
            timeout_secs: args.timeout_secs,
            auto_size: args.auto_size || !args.no_auto_size,
            dry_run: args.dry_run,
            json: args.json,
            stop_loss: if args.force {
                commands::StopLossPolicy::ForceOverride
            } else {
                commands::StopLossPolicy::Enforce
            },
            command: args.command,
        }),
    }
}

fn dispatch_watch(command: WatchCommands) -> Result<()> {
    match command {
        WatchCommands::Add {
            kind,
            target,
            repo,
            session,
            stall_secs,
            expire_secs,
            id,
            json,
        } => watch::cmd_watch_add(watch::WatchAddOpts {
            id,
            kind,
            target,
            repo,
            session,
            stall_secs,
            expire_secs,
            json,
        }),
        WatchCommands::Ls { all, json } => watch::cmd_watch_ls(all, json),
        WatchCommands::Cancel { id, json } => watch::cmd_watch_cancel(&id, json),
    }
}
fn rewrite_multicall_args() -> Vec<String> {
    let mut args: Vec<String> = std::env::args().collect();
    if let Some(first) = args.first()
        && Path::new(first).file_name() == Some(OsStr::new("job"))
    {
        args.insert(1, "job".to_owned());
    }
    args
}

fn install_broken_pipe_handler() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if msg.contains("failed printing to stdout")
            && (msg.contains("Broken pipe") || msg.contains("os error 32"))
        {
            std::process::exit(0);
        }
        default_hook(info);
    }));
}

fn is_broken_pipe(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

fn main() -> Result<()> {
    install_broken_pipe_handler();
    match run() {
        Err(err) if is_broken_pipe(&err) => Ok(()),
        other => other,
    }
}

#[allow(clippy::too_many_lines)]
fn run() -> Result<()> {
    let raw_args = rewrite_multicall_args();
    if let Err(err) = fleet_core::cli_guard::validate_cli_argv(&raw_args) {
        eprintln!("error: {err}");
        std::process::exit(2);
    }
    let cli = Cli::parse_from(raw_args);
    match cli.command {
        Commands::Init { write } => commands::cmd_init(write)?,
        Commands::Browser { action } => browser::run(action)?,
        Commands::Schema => println!("{}", FleetConfig::json_schema()?),
        Commands::Doctor { json } => commands::cmd_doctor(json)?,
        Commands::Snapshot { json } => {
            let cfg = commands::load_config_or_default();
            let snap = commands::build_live_snapshot_with_max_age(&cfg, 3_000);
            commands::print_snapshot(&snap, json)?;
        }
        Commands::Top => {
            let cfg = commands::load_config_or_default();
            let snap = commands::build_live_snapshot(&cfg);
            commands::print_snapshot(&snap, false)?;
            commands::cmd_status(false, false)?;
        }
        Commands::Sizing { repo, json } => commands::cmd_sizing(repo.as_deref(), json)?,
        Commands::Throughput { json } => commands::cmd_throughput(json)?,
        Commands::Stream {
            interval_secs,
            count,
        } => commands::cmd_stream(interval_secs, count)?,
        Commands::Route {
            cpus,
            memory_mb,
            base,
            capabilities,
            exclude,
            hosts_only,
            fresh,
            json,
        } => commands::cmd_route(
            cpus,
            memory_mb,
            base,
            capabilities,
            exclude,
            hosts_only,
            fresh,
            json,
        )?,
        Commands::Batch {
            repo,
            workdir,
            git_mirror,
            rev,
            git_base,
            cache_key,
            base,
            capabilities,
            fail_fast,
            no_auto_size,
            force,
            timeout_secs,
            json,
            specs,
        } => batch::cmd_batch(batch::BatchOpts {
            repo,
            workdir,
            git_mirror,
            rev,
            git_base,
            cache_key,
            base_key: base,
            capabilities: capabilities.into_iter().collect(),
            fail_fast,
            auto_size: !no_auto_size,
            timeout_secs,
            json,
            stop_loss: if force {
                commands::StopLossPolicy::ForceOverride
            } else {
                commands::StopLossPolicy::Enforce
            },
            specs,
        })?,
        Commands::Drain { backend } => commands::cmd_drain(&backend, true)?,
        Commands::Undrain { backend } => commands::cmd_drain(&backend, false)?,
        Commands::Status { json, all } => commands::cmd_status(json, all)?,
        Commands::Compact { force, json } => commands::cmd_compact(force, json)?,
        Commands::Progress {
            id,
            attempt,
            epoch,
            note,
        } => commands::cmd_progress(&id, attempt, epoch, &note)?,
        Commands::Deliver {
            id,
            attempt,
            epoch,
            proof,
            keep_open,
        } => commands::cmd_deliver(&id, attempt, epoch, &proof, keep_open)?,
        Commands::Intake {
            text,
            execute,
            confirm_space,
            folder,
            client,
            no_llm,
            json,
        } => intake::cmd_intake(&intake::IntakeOpts {
            text,
            execution: if execute {
                intake::ExecutionMode::Execute
            } else {
                intake::ExecutionMode::PlanOnly
            },
            confirm_space,
            folder,
            client,
            llm: if no_llm {
                intake::LlmPolicy::Disabled
            } else {
                intake::LlmPolicy::Enabled
            },
            output: if json {
                intake::OutputMode::Json
            } else {
                intake::OutputMode::Human
            },
        })?,
        Commands::Spawn(args) => {
            let SpawnArgs {
                name,
                cwd,
                worktree,
                worktree_base,
                space,
                client,
                account,
                no_fallback,
                model,
                effort,
                fast,
                reason,
                job_class,
                task,
                task_file,
                goal,
                done,
                inputs,
                owns,
                timebox,
                no_brief_lint,
                keep_open,
                repo,
                branch,
                no_parent,
                lead,
                allow_owner,
                hidden,
                dry_run,
                json,
                extra_args,
            } = *args;
            session::cmd_spawn(&session::SpawnOpts {
                name,
                cwd,
                worktree: worktree.map(|repo_path| session::WorktreeSpec {
                    repo: repo_path,
                    base_ref: worktree_base,
                }),
                space,
                client,
                account,
                fallback: if no_fallback {
                    session::FallbackPolicy::FailFast
                } else {
                    session::FallbackPolicy::AllowSubscriptionFallback
                },
                model,
                effort,
                speed: if fast {
                    session::SpeedMode::Fast
                } else {
                    session::SpeedMode::Standard
                },
                reason,
                job_class,
                task,
                task_file,
                inline_brief: session::InlineBriefInput {
                    goal,
                    done,
                    inputs,
                    owns,
                    timebox,
                },
                brief_lint: if no_brief_lint {
                    session::BriefLintPolicy::Skip
                } else {
                    session::BriefLintPolicy::Enforce
                },
                tab_retention: if keep_open {
                    session::TabRetention::KeepOpen
                } else {
                    session::TabRetention::AutoCloseOnDeliver
                },
                repo,
                branch,
                parent_link: if no_parent {
                    session::ParentLinkPolicy::DetachedRoot
                } else {
                    session::ParentLinkPolicy::InheritCaller
                },
                role: if lead {
                    session::SpawnRole::SpaceLead
                } else {
                    session::SpawnRole::Worker
                },
                checkout_policy: if allow_owner {
                    session::CheckoutPolicy::AllowOwner
                } else {
                    session::CheckoutPolicy::ProtectOwner
                },
                visibility: if hidden {
                    session::VisibilityMode::HiddenBackground
                } else {
                    session::VisibilityMode::VisibleTab
                },
                run_mode: if dry_run {
                    session::RunMode::DryRun
                } else {
                    session::RunMode::Execute
                },
                output: if json {
                    session::OutputFormat::Json
                } else {
                    session::OutputFormat::Human
                },
                extra_args,
            })?;
        }
        Commands::Attach {
            terminals,
            space,
            name,
            orphans,
            json,
        } => session::cmd_attach(&session::AttachOpts {
            terminals,
            space,
            name,
            orphans,
            json,
        })?,
        Commands::Sessions {
            space,
            unattached,
            all,
            json,
        } => session::cmd_sessions(space.as_deref(), unattached, all, json)?,
        Commands::Close {
            terminals,
            done,
            keep_open,
            space,
            force,
            dry_run,
            json,
        } => session::cmd_close(&session::CloseOpts {
            terminals,
            scope: if done {
                session::CloseScope::DoneChildren
            } else {
                session::CloseScope::ExplicitOnly
            },
            keep_open,
            space,
            guard: if force {
                session::CloseGuard::ForceOverride
            } else {
                session::CloseGuard::EnforceOwnershipAndStatus
            },
            run_mode: if dry_run {
                session::RunMode::DryRun
            } else {
                session::RunMode::Execute
            },
            output: if json {
                session::OutputFormat::Json
            } else {
                session::OutputFormat::Human
            },
        })?,
        Commands::Accounts { action, json } => match action {
            None => accounts::cmd_list(json)?,
            Some(AccountsAction::Enable { name }) => accounts::cmd_set(&name, true)?,
            Some(AccountsAction::Disable { name }) => accounts::cmd_set(&name, false)?,
        },
        Commands::Clients { json } => session::cmd_clients(json)?,
        Commands::Lead { command } => match command {
            LeadCommands::Status { space, json } => session::cmd_lead_status(
                space.as_deref(),
                if json {
                    session::OutputFormat::Json
                } else {
                    session::OutputFormat::Human
                },
            )?,
            LeadCommands::Transfer {
                handoff,
                space,
                cwd,
                name,
                client,
                model,
                effort,
                prompt,
                dry_run,
                json,
            } => session::cmd_lead_transfer(&session::LeadTransferOpts {
                handoff,
                space,
                cwd,
                name,
                client,
                model,
                effort,
                prompt,
                dry_run,
                json,
            })?,
        },
        Commands::Signal {
            session,
            kind,
            detail,
            event_id,
        } => commands::cmd_signal(&session, &kind, &detail, event_id.as_deref())?,
        Commands::Serve {
            interval_secs,
            max_ticks,
        } => commands::cmd_serve(interval_secs, max_ticks)?,
        Commands::Watch { command } => dispatch_watch(command)?,
        Commands::Job { command } => dispatch_job(command)?,
        Commands::Worktree { command } => dispatch_worktree(command)?,
        Commands::Gate { command } => dispatch_gate(command)?,
        Commands::Lease { command } => dispatch_lease(command)?,
        Commands::Env { command } => dispatch_env(command)?,
        Commands::Bot { command } => bot::cmd_bot(command)?,
        Commands::Measure { command } => commands::cmd_measure(&command)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use clap::CommandFactory;
    use fleet_core::cli_guard::{JOB_RUN_BOOL_FLAGS, JOB_RUN_VALUE_FLAGS, validate_cli_argv};

    use super::*;

    #[test]
    fn cli_guard_flags_match_clap_job_run_definition() -> Result<(), Box<dyn std::error::Error>> {
        let cmd = Cli::command();
        let job_sub = cmd
            .get_subcommands()
            .find(|c| c.get_name() == "job")
            .ok_or("missing job subcommand")?;
        let run_sub = job_sub
            .get_subcommands()
            .find(|c| c.get_name() == "run")
            .ok_or("missing run subcommand")?;

        let mut clap_value_flags = BTreeSet::new();
        let mut clap_bool_flags = BTreeSet::new();
        for arg in run_sub.get_arguments() {
            if let Some(long) = arg.get_long() {
                let target = if arg.get_action().takes_values() {
                    &mut clap_value_flags
                } else {
                    &mut clap_bool_flags
                };
                target.insert(format!("--{long}"));
                if let Some(aliases) = arg.get_all_aliases() {
                    for alias in aliases {
                        target.insert(format!("--{alias}"));
                    }
                }
            }
        }

        let guard_value: BTreeSet<String> = JOB_RUN_VALUE_FLAGS
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let guard_bool: BTreeSet<String> = JOB_RUN_BOOL_FLAGS
            .iter()
            .filter(|s| s.starts_with("--") && **s != "--help" && **s != "--version")
            .map(|s| (*s).to_owned())
            .collect();

        assert_eq!(
            clap_value_flags, guard_value,
            "JOB_RUN_VALUE_FLAGS drifted from clap JobRunArgs"
        );
        assert_eq!(
            clap_bool_flags, guard_bool,
            "JOB_RUN_BOOL_FLAGS drifted from clap JobRunArgs"
        );

        // Verify multicall-rewritten retired flags fail validation before clap parsing.
        let retired: Vec<String> = [
            "job",
            "job",
            "run",
            "--profile",
            "small",
            "--skip-precheck",
            "--",
            "bash",
            "-c",
            "echo hi",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert!(validate_cli_argv(&retired).is_err());

        // Verify valid --cap + --dry-run parse cleanly.
        let valid: Vec<String> = [
            "fleet",
            "job",
            "run",
            "--cap",
            "docker",
            "--cap",
            "kvm",
            "--dry-run",
            "--",
            "bash",
            "-c",
            "echo ok",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert!(validate_cli_argv(&valid).is_ok());
        let parsed = Cli::try_parse_from(&valid)?;
        assert!(matches!(
            parsed.command,
            Commands::Job {
                command: JobCommands::Run(ref r)
            } if r.dry_run && r.capabilities == vec!["docker", "kvm"]
        ));
        Ok(())
    }

    #[test]
    fn close_subcommand_parses_flags_and_targets() -> Result<(), Box<dyn std::error::Error>> {
        let close_cmd = Cli::try_parse_from([
            "fleet",
            "close",
            "--done",
            "--space",
            "taste",
            "--dry-run",
            "--json",
        ])?;
        assert!(matches!(
            close_cmd.command,
            Commands::Close {
                ref terminals,
                done: true,
                keep_open: _,
                space: Some(ref sp),
                force: false,
                dry_run: true,
                json: true,
            } if terminals.is_empty() && sp == "taste"
        ));

        let close_ids = Cli::try_parse_from(["fleet", "close", "t652", "t653"])?;
        assert!(matches!(
            close_ids.command,
            Commands::Close {
                ref terminals,
                done: false,
                force: false,
                ..
            } if terminals == &vec!["t652".to_owned(), "t653".to_owned()]
        ));
        Ok(())
    }

    #[test]
    fn signal_subcommand_parses_with_and_without_event_id() -> Result<(), Box<dyn std::error::Error>>
    {
        let legacy = Cli::try_parse_from([
            "fleet",
            "signal",
            "--session",
            "t73z",
            "--kind",
            "wake",
            "--detail",
            "land #58 done",
        ])?;
        assert!(matches!(
            legacy.command,
            Commands::Signal {
                ref session,
                ref kind,
                ref detail,
                event_id: None,
            } if session == "t73z" && kind == "wake" && detail == "land #58 done"
        ));

        let dedup = Cli::try_parse_from([
            "fleet",
            "signal",
            "--session",
            "t73z",
            "--kind",
            "wake",
            "--detail",
            "land #58 done",
            "--event-id",
            "land:58:done",
        ])?;
        assert!(matches!(
            dedup.command,
            Commands::Signal {
                ref session,
                ref kind,
                ref detail,
                event_id: Some(ref ev),
            } if session == "t73z" && kind == "wake" && detail == "land #58 done" && ev == "land:58:done"
        ));
        Ok(())
    }

    #[test]
    fn deliver_progress_and_lead_status_parse_optional_fence_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        let deliver_auto =
            Cli::try_parse_from(["fleet", "deliver", "--id", "w1", "--proof", "/tmp/p.md"])?;
        assert!(matches!(
            deliver_auto.command,
            Commands::Deliver {
                ref id,
                attempt: None,
                epoch: None,
                ref proof,
                keep_open: false,
            } if id == "w1" && proof == "/tmp/p.md"
        ));

        let progress_fenced = Cli::try_parse_from([
            "fleet",
            "progress",
            "--id",
            "w1",
            "--attempt",
            "2",
            "--epoch",
            "3",
            "--note",
            "running",
        ])?;
        assert!(matches!(
            progress_fenced.command,
            Commands::Progress {
                ref id,
                attempt: Some(2),
                epoch: Some(3),
                ref note,
            } if id == "w1" && note == "running"
        ));

        let lead_status =
            Cli::try_parse_from(["fleet", "lead", "status", "--space", "herdr", "--json"])?;
        assert!(matches!(
            lead_status.command,
            Commands::Lead {
                command: LeadCommands::Status {
                    space: Some(ref sp),
                    json: true,
                }
            } if sp == "herdr"
        ));

        let spawn_wt = Cli::try_parse_from([
            "fleet",
            "spawn",
            "--name",
            "w-fast",
            "--worktree",
            "/tmp/repo",
            "--goal",
            "Ship feature",
            "--done",
            "Tests green",
            "--inputs",
            "/tmp/repo/src/lib.rs",
            "--owns",
            "Own only /tmp/repo/.worktrees/w-fast",
            "--timebox",
            "45m",
        ])?;
        assert!(matches!(
            spawn_wt.command,
            Commands::Spawn(ref s)
                if s.name == "w-fast"
                    && s.worktree.as_deref() == Some("/tmp/repo")
                    && s.goal.as_deref() == Some("Ship feature")
                    && s.done.as_deref() == Some("Tests green")
                    && s.inputs == vec!["/tmp/repo/src/lib.rs".to_owned()]
                    && s.owns.as_deref().is_some_and(|o| o.contains("w-fast"))
                    && s.timebox.as_deref() == Some("45m")
        ));

        let spawn_wt_default = Cli::try_parse_from([
            "fleet",
            "spawn",
            "--name",
            "w-dot",
            "--worktree",
            "--goal",
            "Fix",
        ])?;
        assert!(matches!(
            spawn_wt_default.command,
            Commands::Spawn(ref s) if s.worktree.as_deref() == Some(".")
        ));
        Ok(())
    }
}
