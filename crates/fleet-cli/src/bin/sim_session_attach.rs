#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_adapters::agent_client::{
    ClientRegistry, ProfileLaunchRequest, build_profile_launch_argv,
};
use fleet_adapters::session_host::{
    CreateSessionRequest, SessionAttachment, SessionHost, SessionHostError, StartupBlockerKind,
};
use fleet_adapters::workspace_trust::{TrustEnv, prepare_workspace_trust};
use fleet_core::config::{ClientProfileConfig, WorkspaceTrustStrategy};
use fleet_host_herdr::{HerdrRunner, HerdrSessionHost, sanitize_hc_name};

struct Lcg(u64);
impl Lcg {
    const fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    fn next_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % (upper as u64)).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SimAppAvailability {
    #[default]
    Reachable,
    Unavailable,
}

#[derive(Debug, Clone)]
struct SimTerm {
    address: String,
    name: String,
    cwd: String,
    agent: String,
    parent: Option<String>,
    labels: BTreeMap<String, String>,
    state: String,
    exit_code: Option<i32>,
    reason: Option<String>,
    status: Option<String>,
    screen: String,
    /// Simulated delayed tab mount: decrements on each `herdr-app ls` call until 0.
    mount_delay: u32,
    /// When set, `herdr-app` ignores the initial label until cleared and re-applied.
    suppress_initial_mount: bool,
    /// Whether `--no-notify` was passed on `hc run` (required for parented worker spawns).
    no_notify_seen: bool,
}

#[derive(Debug, Default)]
struct SimHerdrWorld {
    next_tid: u32,
    next_tab: u32,
    spaces: BTreeMap<String, (String, String, bool)>,
    terminals: BTreeMap<String, SimTerm>,
    tabs: BTreeMap<String, (String, String, String)>, // tab_id -> (space_id, name, terminal_id)
    drop_initial_label: bool,
    app_availability: SimAppAvailability,
    claude_cfg_path: Option<PathBuf>,
    codex_cfg_path: Option<PathBuf>,
    force_next_screen: Option<String>,
    force_next_early_exit: Option<i32>,
}

#[derive(Debug)]
struct SimHerdrRunner {
    world: Mutex<SimHerdrWorld>,
}

impl SimHerdrRunner {
    fn new(
        drop_initial_label: bool,
        claude_cfg_path: Option<PathBuf>,
        codex_cfg_path: Option<PathBuf>,
    ) -> Self {
        let mut w = SimHerdrWorld {
            drop_initial_label,
            claude_cfg_path,
            codex_cfg_path,
            ..SimHerdrWorld::default()
        };
        w.spaces.insert(
            "sp-fleet".to_owned(),
            ("fleet".to_owned(), "/work/fleet".to_owned(), true),
        );
        w.spaces.insert(
            "sp-z".to_owned(),
            ("z".to_owned(), "/work/z".to_owned(), false),
        );
        w.spaces.insert(
            "sp-bot".to_owned(),
            ("gd-sre".to_owned(), "/work/z".to_owned(), false),
        );
        w.terminals.insert(
            "t1".to_owned(),
            SimTerm {
                address: "t1".to_owned(),
                name: "lead-fleet".to_owned(),
                cwd: "/work/fleet".to_owned(),
                agent: "antigravity".to_owned(),
                parent: None,
                labels: BTreeMap::from([("herdr.space".to_owned(), "sp-fleet".to_owned())]),
                state: "live".to_owned(),
                exit_code: None,
                reason: None,
                status: Some("working".to_owned()),
                screen: String::new(),
                mount_delay: 0,
                suppress_initial_mount: false,
                no_notify_seen: true,
            },
        );
        w.tabs.insert(
            "tb1".to_owned(),
            ("sp-fleet".to_owned(), "1".to_owned(), "t1".to_owned()),
        );
        Self {
            world: Mutex::new(w),
        }
    }

    fn inject_orphan(&self, addr: &str, name: &str, agent: &str, parent: &str) {
        if let Ok(mut w) = self.world.lock() {
            w.terminals.insert(
                addr.to_owned(),
                SimTerm {
                    address: addr.to_owned(),
                    name: name.to_owned(),
                    cwd: "/work/fleet".to_owned(),
                    agent: agent.to_owned(),
                    parent: Some(parent.to_owned()),
                    labels: BTreeMap::new(),
                    state: "live".to_owned(),
                    exit_code: None,
                    reason: None,
                    status: Some("working".to_owned()),
                    screen: String::new(),
                    mount_delay: 1,
                    suppress_initial_mount: false,
                    no_notify_seen: true,
                },
            );
        }
    }

    fn inject_labeled_unmounted(
        &self,
        addr: &str,
        name: &str,
        client: &str,
        parent: &str,
        sp: &str,
    ) {
        if let Ok(mut w) = self.world.lock() {
            w.terminals.insert(
                addr.to_owned(),
                SimTerm {
                    address: addr.to_owned(),
                    name: name.to_owned(),
                    cwd: "/work/fleet".to_owned(),
                    agent: "env".to_owned(),
                    parent: Some(parent.to_owned()),
                    labels: BTreeMap::from([
                        ("herdr.space".to_owned(), sp.to_owned()),
                        ("fleet.client".to_owned(), client.to_owned()),
                    ]),
                    state: "live".to_owned(),
                    exit_code: None,
                    reason: None,
                    status: Some("working".to_owned()),
                    screen: String::new(),
                    mount_delay: 1,
                    suppress_initial_mount: true,
                    no_notify_seen: true,
                },
            );
        }
    }

    fn parented_spawns_missing_no_notify(&self) -> Vec<String> {
        self.world
            .lock()
            .map(|w| {
                w.terminals
                    .values()
                    .filter(|t| t.parent.is_some() && !t.no_notify_seen)
                    .map(|t| t.address.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn set_app_availability(&self, avail: SimAppAvailability) {
        if let Ok(mut w) = self.world.lock() {
            w.app_availability = avail;
        }
    }

    fn set_next_fault(&self, screen: Option<String>, early_exit: Option<i32>) {
        if let Ok(mut w) = self.world.lock() {
            w.force_next_screen = screen;
            w.force_next_early_exit = early_exit;
        }
    }

    fn tab_snapshot(&self) -> Vec<(String, String, String, String)> {
        self.world
            .lock()
            .map(|w| {
                w.tabs
                    .iter()
                    .map(|(tid, (sp, name, term))| {
                        (tid.clone(), sp.clone(), name.clone(), term.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn is_claude_trusted(w: &SimHerdrWorld, cwd: &str) -> bool {
        let Some(ref path) = w.claude_cfg_path else {
            return true;
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return false;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return false;
        };
        val.get("projects")
            .and_then(|p| p.get(cwd))
            .and_then(|e| e.get("hasTrustDialogAccepted"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    }

    fn is_codex_trusted(w: &SimHerdrWorld, cwd: &str) -> bool {
        let Some(ref path) = w.codex_cfg_path else {
            return true;
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return false;
        };
        let Ok(tbl) = toml::from_str::<toml::Table>(&raw) else {
            return false;
        };
        tbl.get("projects")
            .and_then(toml::Value::as_table)
            .and_then(|p| p.get(cwd))
            .and_then(toml::Value::as_table)
            .and_then(|e| e.get("trust_level"))
            .and_then(toml::Value::as_str)
            == Some("trusted")
    }

    fn materialize_tabs(w: &mut SimHerdrWorld) {
        let ready: Vec<(String, String)> = w
            .terminals
            .values_mut()
            .filter_map(|t| {
                if t.state != "live" || t.suppress_initial_mount {
                    return None;
                }
                let sp = t.labels.get("herdr.space")?.clone();
                if t.mount_delay > 0 {
                    t.mount_delay -= 1;
                    return None;
                }
                Some((t.address.clone(), sp))
            })
            .collect();
        for (addr, sp) in ready {
            if !w.tabs.values().any(|(s, _, t)| s == &sp && t == &addr) {
                w.next_tab += 1;
                let tid = format!("tb{}", w.next_tab + 1);
                let num = (w.next_tab + 1).to_string();
                w.tabs.insert(tid, (sp, num, addr));
            }
        }
    }
}

impl HerdrRunner for SimHerdrRunner {
    #[allow(clippy::too_many_lines)]
    fn run_core(&self, args: &[String]) -> Result<String, SessionHostError> {
        let mut w = self
            .world
            .lock()
            .map_err(|_| SessionHostError::Unavailable("lock poisoned".to_owned()))?;
        match args.first().map(String::as_str) {
            Some("ls") => {
                let include_all = args.iter().any(|a| a == "--all");
                let terms: Vec<serde_json::Value> = w
                    .terminals
                    .values()
                    .filter(|t| include_all || t.state == "live")
                    .map(|t| {
                        // Matches real `hc ls --json` wire schema: omits `labels` (only `hc get` returns labels).
                        serde_json::json!({
                            "address": t.address,
                            "name": t.name,
                            "cwd": t.cwd,
                            "agent": t.agent,
                            "parent": t.parent,
                            "state": t.state,
                            "exit_code": t.exit_code,
                            "reason": t.reason,
                            "status": t.status,
                        })
                    })
                    .collect();
                Ok(serde_json::json!({"terminals": terms}).to_string())
            }
            Some("get") => {
                let id = args.get(1).map(String::as_str).unwrap_or_default();
                let t = w
                    .terminals
                    .get(id)
                    .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                Ok(serde_json::json!({
                    "address": t.address,
                    "name": t.name,
                    "cwd": t.cwd,
                    "agent": t.agent,
                    "parent": t.parent,
                    "state": t.state,
                    "exit_code": t.exit_code,
                    "reason": t.reason,
                    "status": t.status,
                    "labels": t.labels,
                })
                .to_string())
            }
            Some("read") => {
                let id = args.get(1).map(String::as_str).unwrap_or_default();
                let t = w
                    .terminals
                    .get(id)
                    .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                Ok(t.screen.clone())
            }
            Some("run") => {
                w.next_tid += 1;
                let addr = format!("t{}", w.next_tid + 100);
                let mut name = String::new();
                let mut cwd = "/work/fleet".to_owned();
                let mut parent = None;
                let mut labels = BTreeMap::new();
                let mut cmd = Vec::new();
                let mut no_notify_seen = false;
                let mut i = 1;
                while i < args.len() {
                    match args[i].as_str() {
                        "--no-notify" => {
                            no_notify_seen = true;
                            i += 1;
                        }
                        "--name" => {
                            name = args.get(i + 1).cloned().unwrap_or_default();
                            i += 2;
                        }
                        "--cwd" => {
                            cwd = args.get(i + 1).cloned().unwrap_or_default();
                            i += 2;
                        }
                        "--parent" => {
                            parent = args.get(i + 1).cloned();
                            i += 2;
                        }
                        "--label" => {
                            if let Some(kv) = args.get(i + 1)
                                && let Some((k, v)) = kv.split_once('=')
                                && !(w.drop_initial_label && k == "herdr.space")
                            {
                                labels.insert(k.to_owned(), v.to_owned());
                            }
                            i += 2;
                        }
                        "--" => {
                            cmd = args[i + 1..].to_vec();
                            break;
                        }
                        _ => i += 1,
                    }
                }
                let client = labels.get("fleet.client").cloned().unwrap_or_default();
                let agent = cmd.first().cloned().unwrap_or_else(|| "sh".to_owned());

                let mut screen = w.force_next_screen.take().unwrap_or_default();
                if screen.is_empty() && client == "claude" && !Self::is_claude_trusted(&w, &cwd) {
                    "Quick safety check: Is this a project you created or one you trust?\n❯ No, exit\n  Yes, I trust this folder".clone_into(&mut screen);
                } else if screen.is_empty()
                    && client == "codex"
                    && !Self::is_codex_trusted(&w, &cwd)
                {
                    "Do you trust the contents of this directory?\n1. Trust this directory\n2. Don't trust".clone_into(&mut screen);
                }

                let early_exit = w.force_next_early_exit.take();
                let (state, exit_code, reason, status) = match early_exit {
                    Some(code) => (
                        "finished".to_owned(),
                        Some(code),
                        Some("exited".to_owned()),
                        None,
                    ),
                    None if !screen.is_empty() => ("live".to_owned(), None, None, None),
                    None => ("live".to_owned(), None, None, Some("working".to_owned())),
                };

                w.terminals.insert(
                    addr.clone(),
                    SimTerm {
                        address: addr.clone(),
                        name,
                        cwd,
                        agent,
                        parent,
                        labels,
                        state,
                        exit_code,
                        reason,
                        status,
                        screen,
                        mount_delay: 2,
                        suppress_initial_mount: false,
                        no_notify_seen,
                    },
                );
                Ok(serde_json::json!({"address": addr}).to_string())
            }
            Some("label") => {
                let id = args
                    .get(1)
                    .map(String::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let kv = args.get(2).map(String::as_str).unwrap_or_default();
                let (k, v) = kv
                    .split_once('=')
                    .ok_or_else(|| SessionHostError::Protocol("bad label".to_owned()))?;
                let t = w
                    .terminals
                    .get_mut(&id)
                    .ok_or_else(|| SessionHostError::NotFound(id.clone()))?;
                if v.is_empty() {
                    t.labels.remove(k);
                    if k == "herdr.space" {
                        t.suppress_initial_mount = false;
                    }
                } else {
                    t.labels.insert(k.to_owned(), v.to_owned());
                    if k == "herdr.space" {
                        t.suppress_initial_mount = false;
                    }
                }
                Ok("{}".to_owned())
            }
            Some("kill") => {
                let id = args.get(1).map(String::as_str).unwrap_or_default();
                let t = w
                    .terminals
                    .get_mut(id)
                    .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                "finished".clone_into(&mut t.state);
                w.tabs.retain(|_, (_, _, term)| term != id);
                Ok("{}".to_owned())
            }
            Some("rm") => {
                let id = args.get(1).map(String::as_str).unwrap_or_default();
                w.terminals
                    .remove(id)
                    .ok_or_else(|| SessionHostError::NotFound(id.to_owned()))?;
                w.tabs.retain(|_, (_, _, term)| term != id);
                Ok("{}".to_owned())
            }
            Some("send") => Ok("{}".to_owned()),
            _ => Err(SessionHostError::Protocol(format!(
                "unknown hc args: {args:?}"
            ))),
        }
    }

    fn run_app(&self, args: &[String]) -> Result<String, SessionHostError> {
        let mut w = self
            .world
            .lock()
            .map_err(|_| SessionHostError::Unavailable("lock poisoned".to_owned()))?;
        if w.app_availability == SimAppAvailability::Unavailable {
            return Err(SessionHostError::Unavailable(
                "herdr-app unavailable".to_owned(),
            ));
        }
        match args.first().map(String::as_str) {
            Some("ls") => {
                Self::materialize_tabs(&mut w);
                let spaces: Vec<serde_json::Value> = w
                    .spaces
                    .iter()
                    .map(|(id, (name, folder, active))| {
                        let tabs: Vec<serde_json::Value> = w
                            .tabs
                            .iter()
                            .filter(|(_, (sp, _, _))| sp == id)
                            .map(|(tid, (_, tname, term))| {
                                serde_json::json!({
                                    "id": tid,
                                    "name": tname,
                                    "terminals": [{"terminal": term}],
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "id": id,
                            "name": name,
                            "folder": folder,
                            "active": active,
                            "tabs": tabs,
                        })
                    })
                    .collect();
                Ok(serde_json::json!({"spaces": spaces}).to_string())
            }
            Some("do") if args.get(1).map(String::as_str) == Some("tab.rename") => {
                let tid = args.get(3).map(String::as_str).unwrap_or_default();
                let name = args.get(5).map(String::as_str).unwrap_or_default();
                if let Some(entry) = w.tabs.get_mut(tid) {
                    name.clone_into(&mut entry.1);
                }
                Ok(serde_json::json!({"ok": true}).to_string())
            }
            _ => Err(SessionHostError::Protocol(format!(
                "unknown app args: {args:?}"
            ))),
        }
    }

    fn sleep(&self, _dur: Duration) {}
}

fn emit(event: &serde_json::Value) {
    if let Ok(line) = serde_json::to_string(event) {
        println!("{line}");
    }
}

struct SimTempDir(PathBuf);

impl SimTempDir {
    fn new(seed: u64) -> std::io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for attempt in 0_u32..32 {
            let dir = base.join(format!("fleet-sim-attach-{pid}-{seed}-{attempt}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate simulation temp directory",
        ))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for SimTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_lines)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let seed = args
        .windows(2)
        .find(|w| w[0] == "--seed")
        .and_then(|w| w[1].parse::<u64>().ok())
        .unwrap_or(1);
    let mut rng = Lcg::new(seed);

    let Ok(sim_root) = SimTempDir::new(seed) else {
        emit(&serde_json::json!({"event": "invariant", "name": "tempdir_failed"}));
        return ExitCode::from(1);
    };
    let sim_work = sim_root.path().join("worktree");
    if std::fs::create_dir_all(&sim_work).is_err() {
        emit(&serde_json::json!({"event": "invariant", "name": "worktree_dir_failed"}));
        return ExitCode::from(1);
    }
    let sim_work_canon = std::fs::canonicalize(&sim_work).unwrap_or(sim_work);
    let trust_env = TrustEnv {
        home: sim_root.path().to_path_buf(),
        claude_config_dir: Some(sim_root.path().join("claude-cfg")),
        codex_home: Some(sim_root.path().join("codex-home")),
    };

    let mut overrides = BTreeMap::new();
    overrides.insert(
        "goose".to_owned(),
        ClientProfileConfig {
            executable: "goose".to_owned(),
            aliases: vec!["goose-cli".to_owned()],
            launch_flags: vec!["session".to_owned()],
            prompt_flag: Some("--prompt".to_owned()),
            model_flag: Some("--model".to_owned()),
            effort_flag: None,
            effort_template: None,
            effort_mode: None,
            resume_subcommand: false,
            resume_flag: Some("--resume".to_owned()),
            default_model: None,
            default_effort: None,
            trust_strategy: Some(WorkspaceTrustStrategy::None),
        },
    );
    let registry = ClientRegistry::with_overrides(&overrides);
    let clients = [
        "claude",
        "codex",
        "agy",
        "antigravity",
        "opencode",
        "cursor",
        "pi",
        "goose",
        "custom-cli",
    ];

    // Fault injection: drop initial herdr.space label on odd seeds so verify_and_name_attachment
    // must detect, repair via `hc label`, wait for delayed tab mount, and rename the tab.
    let drop_initial = (seed % 2) == 1;
    let runner = Arc::new(SimHerdrRunner::new(
        drop_initial,
        Some(trust_env.claude_config_path()),
        Some(trust_env.codex_config_path()),
    ));
    let bots = BTreeSet::from(["sp-bot".to_owned()]);
    let host = HerdrSessionHost::with_runner(Arc::clone(&runner), bots);

    // Spawn workers across randomized clients (guaranteeing claude and codex on every seed!)
    // and verify pre-launch workspace trust + visible named tab mount.
    let mut spawned_ids = Vec::new();
    for i in 0..8_u32 {
        let client_name = match i {
            0 => "claude",
            1 => "codex",
            _ => clients[rng.next_range(clients.len())],
        };
        let Ok(profile) = registry.resolve(client_name) else {
            emit(
                &serde_json::json!({"event": "invariant", "name": "client_resolve_failed", "client": client_name}),
            );
            return ExitCode::from(1);
        };
        if prepare_workspace_trust(profile.trust_strategy, &sim_work_canon, &trust_env).is_err() {
            emit(
                &serde_json::json!({"event": "invariant", "name": "pre_trust_failed", "client": profile.id}),
            );
            return ExitCode::from(1);
        }
        let Ok(launch_cmd) = build_profile_launch_argv(
            &profile,
            &ProfileLaunchRequest {
                model: Some("test-model".to_owned()),
                effort: None,
                fast: false,
                reason: String::new(),
                prompt: Some(format!("verify task {i}")),
                cwd: Some(sim_work_canon.clone()),
            },
        ) else {
            emit(
                &serde_json::json!({"event": "invariant", "name": "argv_build_failed", "client": client_name}),
            );
            return ExitCode::from(1);
        };
        let label = format!("verify-{}-{i}", profile.id);
        let safe_name = sanitize_hc_name(&label);
        if safe_name.is_empty() || safe_name.len() > 32 {
            emit(&serde_json::json!({"event": "invariant", "name": "invalid_hc_name"}));
            return ExitCode::from(1);
        }
        let res = host.create_session(&CreateSessionRequest {
            label: label.clone(),
            cwd: sim_work_canon.clone(),
            workspace_hint: if i % 2 == 0 {
                None
            } else {
                Some("fleet".to_owned())
            },
            parent_session: Some("t1".to_owned()),
            command: launch_cmd,
            env: BTreeMap::new(),
            metadata: BTreeMap::from([("fleet.client".to_owned(), profile.id.clone())]),
        });
        let Ok(info) = res else {
            emit(
                &serde_json::json!({"event": "invariant", "name": "spawn_failed", "idx": i, "client": profile.id}),
            );
            return ExitCode::from(1);
        };
        if !info.is_mounted() || info.workspace_id() != Some("sp-fleet") || info.tab_id().is_none()
        {
            emit(
                &serde_json::json!({"event": "invariant", "name": "spawned_worker_not_attached", "id": info.id}),
            );
            return ExitCode::from(1);
        }
        spawned_ids.push((info.id, label));
    }

    // Every parented worker spawn must suppress unsolicited herdr-core notes via --no-notify
    // so transient startup auth flashes never spam the parent lead.
    let missing_no_notify = runner.parented_spawns_missing_no_notify();
    if !missing_no_notify.is_empty() {
        emit(&serde_json::json!({
            "event": "invariant",
            "name": "parented_spawn_missing_no_notify",
            "terminals": missing_no_notify,
        }));
        return ExitCode::from(1);
    }

    // Verify startup blocker fault (simulated Claude trust modal) MUST fail loudly and NEVER return Ready.
    runner.set_next_fault(
        Some("Quick safety check: Is this a project you created or one you trust?\n❯ No, exit\n  Yes, I trust this folder".to_owned()),
        None,
    );
    let blocked_res = host.create_session(&CreateSessionRequest {
        label: "blocked-trust".to_owned(),
        cwd: sim_work_canon.clone(),
        workspace_hint: Some("sp-fleet".to_owned()),
        parent_session: Some("t1".to_owned()),
        command: vec!["claude".to_owned(), "task".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::from([("fleet.client".to_owned(), "claude".to_owned())]),
    });
    if !matches!(
        blocked_res,
        Err(SessionHostError::StartupBlocked {
            kind: StartupBlockerKind::WorkspaceTrustPrompt,
            ..
        })
    ) {
        emit(&serde_json::json!({"event": "invariant", "name": "trust_prompt_accepted_as_ready"}));
        return ExitCode::from(1);
    }

    // Verify immediate crash fault (exit 1 during startup) MUST fail loudly with ExitedEarly.
    runner.set_next_fault(None, Some(1));
    let crashed_res = host.create_session(&CreateSessionRequest {
        label: "early-crash".to_owned(),
        cwd: sim_work_canon.clone(),
        workspace_hint: Some("sp-fleet".to_owned()),
        parent_session: Some("t1".to_owned()),
        command: vec!["claude".to_owned(), "task".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::from([("fleet.client".to_owned(), "claude".to_owned())]),
    });
    if !matches!(
        crashed_res,
        Err(SessionHostError::ExitedEarly {
            exit_code: Some(1),
            ..
        })
    ) {
        emit(&serde_json::json!({"event": "invariant", "name": "early_exit_accepted_as_ready"}));
        return ExitCode::from(1);
    }

    // Verify herdr-app unavailability fails loudly instead of returning Attached(tab=None).
    runner.set_app_availability(SimAppAvailability::Unavailable);
    let app_down_res = host.create_session(&CreateSessionRequest {
        label: "app-down".to_owned(),
        cwd: sim_work_canon,
        workspace_hint: Some("sp-fleet".to_owned()),
        parent_session: Some("t1".to_owned()),
        command: vec!["agy".to_owned(), "task".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::from([("fleet.client".to_owned(), "agy".to_owned())]),
    });
    runner.set_app_availability(SimAppAvailability::Reachable);
    if !matches!(app_down_res, Err(SessionHostError::Unavailable(_))) {
        emit(
            &serde_json::json!({"event": "invariant", "name": "unmounted_accepted_when_app_down"}),
        );
        return ExitCode::from(1);
    }

    // Verify all spawned workers actually exist in tabs with human names (no numeric "2", "3").
    let Ok(listed) = host.list_sessions() else {
        emit(&serde_json::json!({"event": "invariant", "name": "list_sessions_failed"}));
        return ExitCode::from(1);
    };
    for (sid, _) in &spawned_ids {
        let Some(found) = listed.iter().find(|s| &s.id == sid) else {
            emit(
                &serde_json::json!({"event": "invariant", "name": "spawned_missing_from_ls", "id": sid}),
            );
            return ExitCode::from(1);
        };
        if !found.is_mounted()
            || found.workspace_id() != Some("sp-fleet")
            || found.tab_id().is_none()
        {
            emit(
                &serde_json::json!({"event": "invariant", "name": "spawned_tab_missing_in_app", "id": sid}),
            );
            return ExitCode::from(1);
        }
    }

    // Verify all spawned workers have non-numeric named tabs and zero duplicate tabs.
    let tabs = runner.tab_snapshot();
    for (sid, want_label) in &spawned_ids {
        let matching: Vec<_> = tabs.iter().filter(|(_, _, _, t)| t == sid).collect();
        if matching.len() != 1 {
            emit(
                &serde_json::json!({"event": "invariant", "name": "duplicate_or_missing_tab", "id": sid, "count": matching.len()}),
            );
            return ExitCode::from(1);
        }
        let (_, sp, tab_name, _) = matching[0];
        if sp != "sp-fleet" || tab_name != want_label {
            emit(
                &serde_json::json!({"event": "invariant", "name": "tab_not_named_properly", "id": sid, "got": tab_name, "want": want_label}),
            );
            return ExitCode::from(1);
        }
    }

    // Inject BOTH detached orphans AND a `LabeledUnmounted` child (has herdr.space label but no tab)
    // and verify daemon-tick reconciliation distinguishes LabeledUnmounted and repairs every single one.
    let runner_with_orphans = Arc::new(SimHerdrRunner::new(false, None, None));
    runner_with_orphans.inject_orphan("t501", "orphan-agy", "antigravity", "t1");
    runner_with_orphans.inject_orphan("t502", "orphan-codex", "codex", "t1");
    runner_with_orphans.inject_orphan("t503", "orphan-opencode", "opencode", "t502");
    runner_with_orphans.inject_labeled_unmounted(
        "t504",
        "labeled-unmounted-claude",
        "claude",
        "t1",
        "sp-fleet",
    );
    let host2 = HerdrSessionHost::with_runner(
        Arc::clone(&runner_with_orphans),
        BTreeSet::from(["sp-bot".to_owned()]),
    );
    let Ok(before_repair) = host2.list_sessions() else {
        emit(&serde_json::json!({"event": "invariant", "name": "before_repair_ls_failed"}));
        return ExitCode::from(1);
    };
    let Some(t504_before) = before_repair.iter().find(|s| s.id == "t504") else {
        emit(&serde_json::json!({"event": "invariant", "name": "labeled_unmounted_missing"}));
        return ExitCode::from(1);
    };
    if t504_before.attachment
        != (SessionAttachment::LabeledUnmounted {
            workspace_id: "sp-fleet".to_owned(),
        })
        || t504_before.is_attached()
    {
        emit(
            &serde_json::json!({"event": "invariant", "name": "labeled_unmounted_misclassified_as_attached"}),
        );
        return ExitCode::from(1);
    }

    let host2_dyn: &dyn SessionHost = &host2;
    let Ok(repaired) = host2_dyn.attach_orphans(None) else {
        emit(&serde_json::json!({"event": "invariant", "name": "orphan_repair_failed"}));
        return ExitCode::from(1);
    };
    if repaired.len() != 4 {
        emit(
            &serde_json::json!({"event": "invariant", "name": "orphans_not_all_repaired", "count": repaired.len()}),
        );
        return ExitCode::from(1);
    }
    for r in &repaired {
        if !r.is_mounted() || r.workspace_id() != Some("sp-fleet") || r.tab_id().is_none() {
            emit(
                &serde_json::json!({"event": "invariant", "name": "repaired_orphan_unattached", "id": r.id}),
            );
            return ExitCode::from(1);
        }
    }
    // Second orphan pass must be idempotent (0 new attachments) and never create duplicate tabs.
    let Ok(second) = host2_dyn.attach_orphans(None) else {
        emit(&serde_json::json!({"event": "invariant", "name": "second_orphan_pass_failed"}));
        return ExitCode::from(1);
    };
    if !second.is_empty() {
        emit(
            &serde_json::json!({"event": "invariant", "name": "orphan_repair_not_idempotent", "count": second.len()}),
        );
        return ExitCode::from(1);
    }

    // Simulate 4 subsequent `fleet serve` ticks where raw detached and labeled-unmounted children appear.
    let mut daemon_repaired_total = repaired.len();
    for tick in 0..4_u32 {
        let addr = format!("t6{}", tick + 1);
        let parent = if tick % 2 == 0 { "t1" } else { "t501" };
        let label = format!("daemon-child-{tick}");
        if tick == 2 {
            runner_with_orphans
                .inject_labeled_unmounted(&addr, &label, "claude", parent, "sp-fleet");
        } else {
            runner_with_orphans.inject_orphan(&addr, &label, "antigravity", parent);
        }
        let Ok(tick_repaired) = host2_dyn.attach_orphans(None) else {
            emit(
                &serde_json::json!({"event": "invariant", "name": "daemon_tick_reconcile_failed", "tick": tick}),
            );
            return ExitCode::from(1);
        };
        daemon_repaired_total += tick_repaired.len();
        if tick_repaired.len() != 1 || tick_repaired[0].id != addr || !tick_repaired[0].is_mounted()
        {
            emit(
                &serde_json::json!({"event": "invariant", "name": "orphan_survived_daemon_tick", "tick": tick, "id": addr}),
            );
            return ExitCode::from(1);
        }
        let Ok(live_all) = host2.list_sessions() else {
            emit(&serde_json::json!({"event": "invariant", "name": "daemon_ls_failed"}));
            return ExitCode::from(1);
        };
        if live_all
            .iter()
            .any(|s| s.parent_id.is_some() && !s.is_mounted())
        {
            emit(
                &serde_json::json!({"event": "invariant", "name": "unattached_child_after_daemon_tick", "tick": tick}),
            );
            return ExitCode::from(1);
        }
    }
    let orphan_tabs = runner_with_orphans.tab_snapshot();
    for tick in 0..4_u32 {
        let addr = format!("t6{}", tick + 1);
        let want = format!("daemon-child-{tick}");
        let matches: Vec<_> = orphan_tabs
            .iter()
            .filter(|(_, _, _, t)| t == &addr)
            .collect();
        if matches.len() != 1 || matches[0].1 != "sp-fleet" || matches[0].2 != want {
            emit(
                &serde_json::json!({"event": "invariant", "name": "daemon_repaired_tab_invalid", "id": addr}),
            );
            return ExitCode::from(1);
        }
    }

    // Verify unknown space hint fails cleanly rather than attaching to a wrong/bot space.
    let bad = host2.create_session(&CreateSessionRequest {
        label: "bad-space".to_owned(),
        cwd: PathBuf::from("/work/fleet"),
        workspace_hint: Some("nonexistent-space".to_owned()),
        parent_session: Some("t1".to_owned()),
        command: vec!["claude".to_owned()],
        env: BTreeMap::new(),
        metadata: BTreeMap::new(),
    });
    if bad.is_ok() {
        emit(&serde_json::json!({"event": "invariant", "name": "unknown_space_accepted"}));
        return ExitCode::from(1);
    }

    // Verify bot space is never chosen by default folder match for /work/z.
    let Ok(resolved_z) = host2.resolve_workspace(None, &PathBuf::from("/work/z"), None) else {
        emit(&serde_json::json!({"event": "invariant", "name": "resolve_z_failed"}));
        return ExitCode::from(1);
    };
    if resolved_z.as_deref() != Some("sp-z") {
        emit(
            &serde_json::json!({"event": "invariant", "name": "bot_space_chosen_or_wrong_space", "got": resolved_z}),
        );
        return ExitCode::from(1);
    }

    let tabs_count = host2.list_sessions().map_or(0, |v| v.len());
    emit(
        &serde_json::json!({"event": "complete", "seed": seed, "spawned": spawned_ids.len(), "repaired": daemon_repaired_total, "sessions": tabs_count}),
    );
    ExitCode::SUCCESS
}
