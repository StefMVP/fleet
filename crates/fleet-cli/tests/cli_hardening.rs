use std::os::unix::fs::symlink;
use std::process::Command;

#[test]
fn cli_rejects_retired_and_unknown_flags_with_exit_code_2_including_job_multicall()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let job_alias = dir.path().join("job");
    symlink(bin, &job_alias)?;

    // 1. `fleet job run --profile small --skip-precheck -- bash -c 'echo hi'` -> exit 2.
    let out = Command::new(bin)
        .args([
            "job",
            "run",
            "--profile",
            "small",
            "--skip-precheck",
            "--",
            "bash",
            "-c",
            "echo hi",
        ])
        .output()?;
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--profile"), "stderr={stderr}");
    assert!(stderr.contains("--cpus"), "stderr={stderr}");
    assert!(stderr.contains("--cap"), "stderr={stderr}");
    assert!(stderr.contains("--workdir"), "stderr={stderr}");

    // 2. Multicall `job run --skip-precheck -- bash -c 'echo hi'` -> exit 2.
    let out2 = Command::new(&job_alias)
        .args(["run", "--skip-precheck", "--", "bash", "-c", "echo hi"])
        .output()?;
    assert_eq!(out2.status.code(), Some(2));
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.contains("--skip-precheck"), "stderr={stderr2}");

    // 3. Unknown leading `-z` before `--` -> exit 2.
    let out3 = Command::new(bin)
        .args(["job", "run", "-z", "echo", "hi"])
        .output()?;
    assert_eq!(out3.status.code(), Some(2));
    Ok(())
}

#[test]
fn cli_dry_run_validates_capabilities_and_workdir_without_spawning()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    let workdir = dir.path().join("repo");
    std::fs::create_dir_all(&workdir)?;
    std::fs::write(
        &cfg_path,
        r#"[owner]
name = "test"

[backends.local]
provider = "local"
cpus = 4
memory_mb = 8192
host_reserve_mb = 0
capabilities = ["docker"]
enabled = true
"#,
    )?;

    // Valid --dry-run with matching capability succeeds and writes no DB.
    let ok = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args([
            "job",
            "run",
            "--backend",
            "local",
            "--dry-run",
            "--json",
            "--cap",
            "docker",
            "--workdir",
            &workdir.to_string_lossy(),
            "--",
            "bash",
            "-c",
            "echo ok",
        ])
        .output()?;
    assert!(
        ok.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&ok.stdout)?;
    assert_eq!(parsed["dry_run"], true);
    assert_eq!(parsed["selected_backend"], "local");
    assert!(!db_path.exists(), "dry-run must not create fleet.db");

    // Missing capability fails upfront.
    let bad_cap = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args([
            "job",
            "run",
            "--backend",
            "local",
            "--dry-run",
            "--cap",
            "gpu",
            "--",
            "echo",
            "hi",
        ])
        .output()?;
    assert!(!bad_cap.status.success());
    let stderr = String::from_utf8_lossy(&bad_cap.stderr);
    assert!(
        stderr.contains("missing capability 'gpu'"),
        "stderr={stderr}"
    );

    // Missing local workdir fails upfront.
    let missing_wd = dir.path().join("does-not-exist");
    let bad_wd = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args([
            "job",
            "run",
            "--backend",
            "local",
            "--dry-run",
            "--workdir",
            &missing_wd.to_string_lossy(),
            "--",
            "echo",
            "hi",
        ])
        .output()?;
    assert!(!bad_wd.status.success());
    Ok(())
}

#[test]
fn cli_watch_add_ls_cancel_and_doctor_topology_roundtrip() -> Result<(), Box<dyn std::error::Error>>
{
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    std::fs::write(
        &cfg_path,
        r#"[owner]
name = "test"

[session_host]
adapter = "tmux"
"#,
    )?;

    // Register a watch defaulting --session from $HC_TERMINAL_ID.
    let add = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .env("HC_TERMINAL_ID", "t-env-42")
        .args([
            "watch",
            "add",
            "--id",
            "w-cli-1",
            "--kind",
            "gh-run",
            "--target",
            "999001",
            "--repo",
            "StefMVP/fleet",
            "--stall-secs",
            "240",
            "--json",
        ])
        .output()?;
    assert!(
        add.status.success(),
        "watch add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let added: serde_json::Value = serde_json::from_slice(&add.stdout)?;
    assert_eq!(added["watch"]["id"], "w-cli-1");
    assert_eq!(added["watch"]["session_id"], "t-env-42");
    assert_eq!(added["label"], "waiting=gh-run:999001");

    // `fleet watch ls --json` returns the active watch.
    let ls = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args(["watch", "ls", "--json"])
        .output()?;
    assert!(ls.status.success());
    let list: serde_json::Value = serde_json::from_slice(&ls.stdout)?;
    assert_eq!(list.as_array().map(Vec::len), Some(1));

    // `fleet doctor --json` includes daemon_topology with active_watches = 1.
    let doc = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args(["doctor", "--json"])
        .output()?;
    assert!(doc.status.success());
    let doc_json: serde_json::Value = serde_json::from_slice(&doc.stdout)?;
    assert_eq!(doc_json["daemon_topology"]["active_watches"], 1);
    assert_eq!(doc_json["daemon_topology"]["db_exists"], true);

    // `fleet watch cancel w-cli-1 --json` transitions to cancelled.
    let cancel = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args(["watch", "cancel", "w-cli-1", "--json"])
        .output()?;
    assert!(cancel.status.success());
    let cancelled: serde_json::Value = serde_json::from_slice(&cancel.stdout)?;
    assert_eq!(cancelled["state"], "cancelled");

    // Active list is now empty.
    let ls2 = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args(["watch", "ls", "--json"])
        .output()?;
    assert!(ls2.status.success());
    let list2: serde_json::Value = serde_json::from_slice(&ls2.stdout)?;
    assert_eq!(list2.as_array().map(Vec::len), Some(0));
    Ok(())
}

fn init_gate_fixture_repo(repo: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let out = Command::new("git").current_dir(repo).args(args).output()?;
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    };
    git(&["init", "-b", "main"])?;
    git(&["config", "user.email", "test@example.com"])?;
    git(&["config", "user.name", "Test User"])?;
    std::fs::create_dir_all(repo.join("src"))?;
    std::fs::write(repo.join("src/app.txt"), "hello\n")?;
    std::fs::write(
        repo.join("checks.toml"),
        "[defaults]\ncache_dir = \".gate-cache\"\n\n[check.app-check]\ntier = \"pre-submit\"\ninputs = [\"src/app.txt\"]\ncache = \"tree-hash\"\nrun = \"test -f src/app.txt && echo ran-once >> .run-counter\"\n",
    )?;
    git(&["add", "."])?;
    git(&["commit", "-m", "init"])?;
    Ok(())
}

#[test]
fn cli_gate_validate_list_and_stale_input_rejection() -> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let repo = dir.path();
    init_gate_fixture_repo(repo)?;

    let val_ok = Command::new(bin)
        .args(["gate", "validate", "--repo", &repo.to_string_lossy()])
        .output()?;
    assert!(
        val_ok.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&val_ok.stderr)
    );

    let list_out = Command::new(bin)
        .args([
            "gate",
            "list",
            "--repo",
            &repo.to_string_lossy(),
            "--all",
            "--json",
        ])
        .output()?;
    assert!(list_out.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list_out.stdout)?;
    assert_eq!(list_json.as_array().map(Vec::len), Some(1));
    assert_eq!(list_json[0]["name"], "app-check");

    std::fs::write(
        repo.join("checks.toml"),
        "[check.stale]\ntier = \"pre-submit\"\ninputs = [\"src/does-not-exist.txt\"]\nrun = \"true\"\n",
    )?;
    let val_bad = Command::new(bin)
        .args(["gate", "validate", "--repo", &repo.to_string_lossy()])
        .output()?;
    assert!(
        !val_bad.status.success(),
        "validate must reject stale input paths"
    );
    Ok(())
}

#[test]
fn cli_gate_run_caches_by_tree_hash() -> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let repo = dir.path();
    init_gate_fixture_repo(repo)?;

    let args = [
        "gate",
        "run",
        "--repo",
        &repo.to_string_lossy(),
        "--tier",
        "pre-submit",
        "--all",
        "--json",
    ];
    let run1 = Command::new(bin).args(args).output()?;
    assert!(
        run1.status.success(),
        "run1 failed: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    let r1: serde_json::Value = serde_json::from_slice(&run1.stdout)?;
    assert_eq!(r1["ok"], true);
    assert_eq!(r1["checks_run"], 1);
    assert_eq!(r1["cache_hits"], 0);

    let run2 = Command::new(bin).args(args).output()?;
    assert!(run2.status.success());
    let r2: serde_json::Value = serde_json::from_slice(&run2.stdout)?;
    assert_eq!(r2["ok"], true);
    assert_eq!(r2["cache_hits"], 1);
    let counter = std::fs::read_to_string(repo.join(".run-counter"))?;
    assert_eq!(
        counter.lines().count(),
        1,
        "check must not re-run on cache hit"
    );
    Ok(())
}

#[test]
fn cli_gate_init_auto_detects_stack_writes_files_and_validates()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let repo = dir.path();

    let git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let out = Command::new("git").current_dir(repo).args(args).output()?;
        assert!(out.status.success(), "git {args:?} failed");
        Ok(())
    };
    git(&["init", "-b", "main"])?;
    git(&["config", "user.email", "test@example.com"])?;
    git(&["config", "user.name", "Test User"])?;
    std::fs::write(repo.join("pyproject.toml"), "[project]\nname = 'demo'\n")?;
    std::fs::write(repo.join("app.py"), "x = 1\n")?;
    std::fs::write(repo.join("Dockerfile"), "FROM python:3.12-slim\n")?;

    let init = Command::new(bin)
        .args(["gate", "init", "--repo", &repo.to_string_lossy(), "--write"])
        .output()?;
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let checks = std::fs::read_to_string(repo.join("checks.toml"))?;
    let tg = std::fs::read_to_string(repo.join(".test-guard.toml"))?;
    assert!(checks.contains("python-ruff"));
    assert!(checks.contains("testing-playbook"));
    assert!(tg.contains("python-backend"));
    assert!(tg.contains("ops-docker"));

    git(&["add", "."])?;
    git(&["commit", "-m", "init scaffolded repo"])?;

    let val = Command::new(bin)
        .args(["gate", "validate", "--repo", &repo.to_string_lossy()])
        .output()?;
    assert!(
        val.status.success(),
        "scaffolded checks.toml failed validate: {}",
        String::from_utf8_lossy(&val.stderr)
    );
    Ok(())
}

#[test]
fn cli_env_check_enforces_declared_assets_and_warns_when_empty()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let repo = dir.path();
    let repo_str = repo.to_string_lossy().into_owned();

    // 1. Declared [env] with worktree_links + asset fails non-zero when asset is absent.
    std::fs::write(
        repo.join("checks.toml"),
        r#"presets = ["rust-workspace"]

[env]
tools = ["sh"]
worktree_links = ["be/.venv", "ui/node_modules"]

[[env.assets]]
path = "data/weights.bin"
min_bytes = 8
sync_from = "lab"
"#,
    )?;

    let missing = Command::new(bin)
        .args(["env", "check", "--repo", &repo_str, "--hosts", "local"])
        .output()?;
    assert_eq!(
        missing.status.code(),
        Some(1),
        "expected rc=1 when declared asset is missing; stdout={} stderr={}",
        String::from_utf8_lossy(&missing.stdout),
        String::from_utf8_lossy(&missing.stderr)
    );
    let missing_stdout = String::from_utf8_lossy(&missing.stdout);
    assert!(
        missing_stdout.contains("missing asset: data/weights.bin"),
        "stdout={missing_stdout}"
    );
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("fleet env sync"),
        "stderr={}",
        String::from_utf8_lossy(&missing.stderr)
    );

    // 2. Creating the declared asset makes `fleet env check` succeed (rc=0) with no empty warning.
    std::fs::create_dir_all(repo.join("data"))?;
    std::fs::write(repo.join("data/weights.bin"), b"0123456789abcdef")?;
    let present = Command::new(bin)
        .args(["env", "check", "--repo", &repo_str, "--hosts", "local"])
        .output()?;
    assert_eq!(
        present.status.code(),
        Some(0),
        "expected rc=0 when declared asset is present; stdout={} stderr={}",
        String::from_utf8_lossy(&present.stdout),
        String::from_utf8_lossy(&present.stderr)
    );
    assert!(String::from_utf8_lossy(&present.stdout).contains("PASS local"));
    assert!(
        !String::from_utf8_lossy(&present.stderr).contains("no [env] checks declared"),
        "unexpected empty-env warning: {}",
        String::from_utf8_lossy(&present.stderr)
    );

    // 3. Empty [env] section succeeds (rc=0) but warns clearly in both text and JSON output.
    std::fs::write(repo.join("checks.toml"), "presets = [\"rust-workspace\"]\n")?;
    let empty_text = Command::new(bin)
        .args(["env", "check", "--repo", &repo_str, "--hosts", "local"])
        .output()?;
    assert_eq!(empty_text.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&empty_text.stderr).contains("no [env] checks declared"),
        "expected empty-env warning on stderr, got: {}",
        String::from_utf8_lossy(&empty_text.stderr)
    );

    let empty_json = Command::new(bin)
        .args([
            "env", "check", "--repo", &repo_str, "--hosts", "local", "--json",
        ])
        .output()?;
    assert_eq!(empty_json.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&empty_json.stdout)?;
    assert_eq!(parsed["ok"], serde_json::Value::Bool(true));
    assert!(
        parsed["warning"]
            .as_str()
            .is_some_and(|w| w.contains("no [env] checks declared")),
        "expected JSON warning field, got: {parsed}"
    );
    Ok(())
}

fn telemetry_row_json(
    name: &str,
    availability: &str,
    cpus: u32,
    memory_mb: u64,
    cpu_pct: f64,
    temp_c: f64,
) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "availability": availability,
        "budget_cpus": cpus,
        "used_cpus": 0,
        "budget_memory_mb": memory_mb,
        "used_memory_mb": 0,
        "used_jobs": 0,
        "max_jobs": 6,
        "host_reserve_mb": 0,
        "total_memory_mb": memory_mb * 2,
        "available_memory_mb": memory_mb,
        "starting_unresident_mb": 0,
        "cpu_pct": cpu_pct,
        "load1": 0.5,
        "load5": 0.5,
        "load15": 0.5,
        "cpu_pressure": 0.0,
        "memory_pressure": 0.0,
        "io_pressure": 0.0,
        "disk_total_mb": 500_000,
        "disk_free_mb": 400_000,
        "temp_c": temp_c,
        "temp_crit_c": 105.0,
        "throttle_count": 0,
        "ssh_rtt_ms": 0,
        "capabilities": [],
        "warm_bases": []
    })
}

#[test]
fn cli_route_hosts_only_and_json_contract() -> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::write(
        &cfg_path,
        "[owner]\nname = \"test\"\n\n\
         [backends.local-a]\nprovider = \"local\"\ncpus = 8\nmemory_mb = 16384\nhost_reserve_mb = 0\nenabled = true\n\n\
         [backends.local-b]\nprovider = \"local\"\ncpus = 16\nmemory_mb = 32768\nhost_reserve_mb = 0\nenabled = true\n\n\
         [backends.local-disabled]\nprovider = \"local\"\ncpus = 32\nmemory_mb = 65536\nhost_reserve_mb = 0\nenabled = false\n",
    )?;
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?;
    let cache = serde_json::json!({
        "ts_ms": now_ms,
        "telemetry": [
            telemetry_row_json("local-a", "online", 8, 16_384, 55.0, 65.0),
            telemetry_row_json("local-b", "online", 16, 32_768, 5.0, 52.0),
            telemetry_row_json("local-disabled", "disabled", 32, 65_536, 0.0, 40.0),
        ]
    });
    std::fs::write(
        state_dir.join("telemetry-cache.json"),
        serde_json::to_string(&cache)?,
    )?;

    let run = |args: &[&str]| -> Result<std::process::Output, Box<dyn std::error::Error>> {
        Ok(Command::new(bin)
            .env("FLEET_CONFIG", &cfg_path)
            .env("FLEET_STATE_DIR", &state_dir)
            .env("FLEET_DB", &db_path)
            .args(args)
            .output()?)
    };

    let route_json = run(&["route", "--cpus", "4", "--memory-mb", "4096", "--json"])?;
    assert!(route_json.status.success());
    let decoded: fleet_scheduler::RouteOutput = serde_json::from_slice(&route_json.stdout)?;
    assert_eq!(decoded.decision.selected.as_deref(), Some("local-b"));
    assert_eq!(decoded.nodes.len(), 3);
    assert!(decoded.nodes.iter().any(|n| {
        n.telemetry.name == "local-b"
            && n.telemetry.availability == fleet_core::scheduler::BackendAvailability::Online
            && n.health == fleet_core::scheduler::NodeHealth::Normal
    }));

    let hosts = run(&[
        "route",
        "--cpus",
        "4",
        "--memory-mb",
        "4096",
        "--hosts-only",
    ])?;
    assert!(hosts.status.success());
    let lines: Vec<&str> = std::str::from_utf8(&hosts.stdout)?.lines().collect();
    assert_eq!(lines, vec!["local-b", "local-a"]);

    let filtered = run(&[
        "route",
        "--cpus",
        "4",
        "--memory-mb",
        "4096",
        "--hosts-only",
        "--exclude",
        "local-b",
    ])?;
    assert!(filtered.status.success());
    let filtered_lines: Vec<&str> = std::str::from_utf8(&filtered.stdout)?.lines().collect();
    assert_eq!(filtered_lines, vec!["local-a"]);

    let empty = run(&[
        "route",
        "--cpus",
        "4",
        "--memory-mb",
        "4096",
        "--hosts-only",
        "--exclude",
        "local-a",
        "--exclude",
        "local-b",
    ])?;
    assert!(empty.status.success());
    assert_eq!(String::from_utf8_lossy(&empty.stdout).trim(), "");
    Ok(())
}

struct GitMirrorFixture {
    _dir: tempfile::TempDir,
    cfg_path: std::path::PathBuf,
    state_dir: std::path::PathBuf,
    db_path: std::path::PathBuf,
    repo_s: String,
    counter_file: std::path::PathBuf,
    sha1: String,
    sha2: String,
    sha2_same_tree: String,
}

impl GitMirrorFixture {
    fn create() -> Result<Self, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cfg_path = dir.path().join("fleet.toml");
        let state_dir = dir.path().join("state");
        let db_path = state_dir.join("fleet.db");
        let repo = dir.path().join("sample-repo");
        std::fs::create_dir_all(&repo)?;
        std::fs::write(
            &cfg_path,
            "[owner]\nname = \"test\"\n\n\
             [backends.local]\nprovider = \"local\"\ncpus = 8\nmemory_mb = 16384\nmax_jobs = 4\nhost_reserve_mb = 0\nenabled = true\n",
        )?;
        let git = |args: &[&str]| -> Result<String, Box<dyn std::error::Error>> {
            let out = Command::new("git").current_dir(&repo).args(args).output()?;
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        git(&["init", "-b", "main"])?;
        git(&["config", "user.email", "test@example.com"])?;
        git(&["config", "user.name", "Test User"])?;
        std::fs::write(repo.join("version.txt"), "v1\n")?;
        git(&["add", "version.txt"])?;
        git(&["commit", "-m", "c1"])?;
        let sha1 = git(&["rev-parse", "HEAD"])?;

        std::fs::write(repo.join("version.txt"), "v2\n")?;
        git(&["add", "version.txt"])?;
        git(&["commit", "-m", "c2"])?;
        let sha2 = git(&["rev-parse", "HEAD"])?;

        git(&["commit", "--allow-empty", "-m", "c2-same-tree"])?;
        let sha2_same_tree = git(&["rev-parse", "HEAD"])?;
        assert_ne!(sha2, sha2_same_tree);
        std::fs::write(repo.join("dirty-untracked.txt"), "must-not-appear\n")?;

        let repo_s = repo.to_string_lossy().into_owned();
        let counter_file = dir.path().join("run-counter.log");
        Ok(Self {
            _dir: dir,
            cfg_path,
            state_dir,
            db_path,
            repo_s,
            counter_file,
            sha1,
            sha2,
            sha2_same_tree,
        })
    }

    fn fleet(&self, args: &[&str]) -> Result<std::process::Output, Box<dyn std::error::Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_fleet"))
            .env("FLEET_CONFIG", &self.cfg_path)
            .env("FLEET_STATE_DIR", &self.state_dir)
            .env("FLEET_DB", &self.db_path)
            .args(args)
            .output()?)
    }
}

#[test]
fn cli_job_run_git_mirror_validation_and_dry_run() -> Result<(), Box<dyn std::error::Error>> {
    let fx = GitMirrorFixture::create()?;
    let bad = fx.fleet(&["job", "run", "--rev", &fx.sha2, "--", "echo", "hi"])?;
    assert!(!bad.status.success());

    let dry = fx.fleet(&[
        "job",
        "run",
        "--git-mirror",
        &fx.repo_s,
        "--rev",
        &fx.sha2,
        "--git-base",
        &fx.sha1,
        "--dry-run",
        "--json",
        "--",
        "echo",
        "ok",
    ])?;
    assert!(dry.status.success());
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout)?;
    assert_eq!(dry_json["rev"], fx.sha2);
    assert_eq!(dry_json["git_base"], fx.sha1);
    assert!(dry_json["tree_sha"].as_str().is_some_and(|s| s.len() == 40));
    assert!(!fx.db_path.exists());
    Ok(())
}

#[test]
fn cli_job_run_git_mirror_worktree_env_and_tree_cache() -> Result<(), Box<dyn std::error::Error>> {
    let fx = GitMirrorFixture::create()?;
    let counter_s = fx.counter_file.to_string_lossy().into_owned();

    // Real execution in clean detached worktree with env exports.
    let script = format!(
        "test \"$(cat version.txt)\" = v2 && test ! -e dirty-untracked.txt && \
         test \"$LAND_HEAD_SHA\" = \"{}\" && test \"$LAND_BASE_SHA\" = \"{}\" && \
         test -n \"$CARGO_TARGET_DIR\" && test -n \"$SCCACHE_DIR\" && \
         printf '%s\\n' \"$PATH\" | grep -F '.cargo/bin' >/dev/null && \
         echo run >> '{counter_s}' && echo git-mirror-ok",
        fx.sha2, fx.sha1
    );
    let run1 = fx.fleet(&[
        "job",
        "run",
        "--check",
        "verify",
        "--git-mirror",
        &fx.repo_s,
        "--rev",
        &fx.sha2,
        "--git-base",
        &fx.sha1,
        "--json",
        "--",
        "bash",
        "-c",
        &script,
    ])?;
    assert!(
        run1.status.success(),
        "run1 failed: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&run1.stdout)?["cached"],
        false
    );
    let wt_dir = fx.state_dir.join("git-worktrees");
    if wt_dir.is_dir() {
        assert_eq!(std::fs::read_dir(&wt_dir)?.count(), 0);
    }

    // Different commit with identical tree hash via `--git-repo` alias hits cache.
    let run2 = fx.fleet(&[
        "job",
        "run",
        "--check",
        "verify",
        "--git-repo",
        &fx.repo_s,
        "--rev",
        &fx.sha2_same_tree,
        "--git-base",
        &fx.sha1,
        "--json",
        "--",
        "bash",
        "-c",
        &script,
    ])?;
    assert!(run2.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&run2.stdout)?["cached"],
        true
    );
    assert_eq!(
        std::fs::read_to_string(&fx.counter_file)?.lines().count(),
        1
    );

    // Different tree (`sha1`, version.txt = v1) misses cache.
    let run_v1 = fx.fleet(&[
        "job",
        "run",
        "--check",
        "verify",
        "--git-mirror",
        &fx.repo_s,
        "--rev",
        &fx.sha1,
        "--json",
        "--",
        "bash",
        "-c",
        "test \"$(cat version.txt)\" = v1",
    ])?;
    assert!(run_v1.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&run_v1.stdout)?["cached"],
        false
    );
    Ok(())
}

#[test]
fn cli_batch_git_mirror_shares_repo_and_caches_by_tree() -> Result<(), Box<dyn std::error::Error>> {
    let fx = GitMirrorFixture::create()?;
    let spec_a = format!(
        "check-a|1|512|test \"$(cat version.txt)\" = v2 && test \"$LAND_HEAD_SHA\" = \"{}\"",
        fx.sha2
    );
    let spec_b = format!(
        "check-b|1|512|test ! -e dirty-untracked.txt && test \"$LAND_BASE_SHA\" = \"{}\"",
        fx.sha1
    );
    let args = [
        "batch",
        "--repo",
        "sample-repo",
        "--git-repo",
        &fx.repo_s,
        "--rev",
        &fx.sha2,
        "--git-base",
        &fx.sha1,
        "--no-auto-size",
        "--json",
        "--spec",
        &spec_a,
        "--spec",
        &spec_b,
    ];
    let b1 = fx.fleet(&args)?;
    assert!(
        b1.status.success(),
        "batch1 failed: {}",
        String::from_utf8_lossy(&b1.stderr)
    );
    let b1_json: serde_json::Value = serde_json::from_slice(&b1.stdout)?;
    assert_eq!(b1_json["failed"], 0);
    assert_eq!(b1_json["cache_hits"], 0);
    assert_eq!(b1_json["rev"], fx.sha2);

    let b2 = fx.fleet(&args)?;
    assert!(b2.status.success());
    let b2_json: serde_json::Value = serde_json::from_slice(&b2.stdout)?;
    assert_eq!(b2_json["failed"], 0);
    assert_eq!(b2_json["cache_hits"], 2);
    Ok(())
}

#[test]
fn cli_spawn_dry_run_exposes_trust_strategy_without_mutating_config_and_clients_list_strategies()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let work = dir.path().join("work");
    let claude_dir = dir.path().join("claude-cfg");
    std::fs::create_dir_all(&work)?;
    std::fs::create_dir_all(&claude_dir)?;
    std::fs::write(
        &cfg_path,
        "[owner]\nname = \"test\"\n\n[session_host]\nadapter = \"tmux\"\n",
    )?;

    // 1. `fleet clients --json` exposes explicit workspace trust strategies for every built-in client.
    let clients_out = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .args(["clients", "--json"])
        .output()?;
    assert!(
        clients_out.status.success(),
        "clients failed: {}",
        String::from_utf8_lossy(&clients_out.stderr)
    );
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&clients_out.stdout)?;
    let strategy_of = |id: &str| -> Option<String> {
        rows.iter()
            .find(|r| r["id"].as_str() == Some(id))
            .and_then(|r| r["trust_strategy"].as_str())
            .map(str::to_owned)
    };
    assert_eq!(strategy_of("claude").as_deref(), Some("claude-json"));
    assert_eq!(strategy_of("codex").as_deref(), Some("codex-toml"));
    assert_eq!(strategy_of("agy").as_deref(), Some("launch-flag"));
    assert_eq!(strategy_of("cursor").as_deref(), Some("launch-flag"));
    assert_eq!(strategy_of("opencode").as_deref(), Some("none"));

    // 2. `fleet spawn --dry-run --client claude` prints trust_strategy and MUST NOT create .claude.json.
    let dry = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("CLAUDE_CONFIG_DIR", &claude_dir)
        .args([
            "spawn",
            "--name",
            "w58-dry",
            "--client",
            "claude",
            "--cwd",
            &work.to_string_lossy(),
            "--task",
            "test",
            "--dry-run",
            "--json",
        ])
        .output()?;
    assert!(
        dry.status.success(),
        "spawn dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout)?;
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["trust_strategy"], "claude-json");
    assert!(
        !claude_dir.join(".claude.json").exists(),
        "dry-run must never mutate Claude trust config"
    );

    // 3. Explicit adapter error when `adapter = "json"` omits `command` (no silent fallback to tmux).
    let bad_json_cfg = dir.path().join("bad-json.toml");
    std::fs::write(
        &bad_json_cfg,
        "[owner]\nname = \"test\"\n\n[session_host]\nadapter = \"json\"\n",
    )?;
    let bad_json = Command::new(bin)
        .env("FLEET_CONFIG", &bad_json_cfg)
        .args(["sessions", "--json"])
        .output()?;
    assert!(!bad_json.status.success());

    // 4. When built without `--features herdr`, `adapter = "herdr-core"` MUST fail loudly (never fall back to tmux).
    #[cfg(not(feature = "herdr"))]
    {
        let herdr_cfg = dir.path().join("herdr.toml");
        std::fs::write(
            &herdr_cfg,
            "[owner]\nname = \"test\"\n\n[session_host]\nadapter = \"herdr-core\"\n",
        )?;
        let out = Command::new(bin)
            .env("FLEET_CONFIG", &herdr_cfg)
            .args(["sessions", "--json"])
            .output()?;
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--features herdr"),
            "expected explicit herdr feature error, got: {stderr}"
        );
    }
    Ok(())
}

#[test]
fn cli_spawn_enforces_brief_lint_on_task_file_with_escape_hatch()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work)?;
    std::fs::write(
        &cfg_path,
        "[owner]\nname = \"test\"\n\n[session_host]\nadapter = \"tmux\"\n",
    )?;

    let bad_brief = dir.path().join("bad-brief.md");
    std::fs::write(&bad_brief, "goal: do stuff\ncoordinate with sibling t6fb\n")?;

    let good_brief = dir.path().join("good-brief.md");
    std::fs::write(
        &good_brief,
        "goal: verify guard\ndone:\n- guard passes\ninputs:\n- /home/example/work/fleet/README.md\nowns: fleet only\ntimebox: 20m\nreport file: /tmp/report.md; send to t6d0\n",
    )?;

    let bin = env!("CARGO_BIN_EXE_fleet");

    // 1. Invalid brief fails fast before spawning.
    let fail = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("HC_TERMINAL_ID", "t6d0")
        .args([
            "spawn",
            "--name",
            "w-bad",
            "--client",
            "claude",
            "--cwd",
            &work.to_string_lossy(),
            "--task-file",
            &bad_brief.to_string_lossy(),
            "--dry-run",
        ])
        .output()?;
    assert!(!fail.status.success(), "expected brief-lint rejection");
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert!(stderr.contains("brief-lint failed"), "stderr={stderr}");
    assert!(stderr.contains("t6fb"), "stderr={stderr}");
    assert!(stderr.contains("--no-brief-lint"), "stderr={stderr}");

    // 2. Explicit `--no-brief-lint` escape hatch allows dry-run to proceed.
    let bypass = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("HC_TERMINAL_ID", "t6d0")
        .args([
            "spawn",
            "--name",
            "w-bypass",
            "--client",
            "claude",
            "--cwd",
            &work.to_string_lossy(),
            "--task-file",
            &bad_brief.to_string_lossy(),
            "--no-brief-lint",
            "--dry-run",
        ])
        .output()?;
    assert!(
        bypass.status.success(),
        "expected --no-brief-lint bypass to succeed: {}",
        String::from_utf8_lossy(&bypass.stderr)
    );

    // 3. Valid brief passes brief-lint cleanly (works across clients: claude, codex, agy).
    for client in ["claude", "codex", "agy"] {
        let ok = Command::new(bin)
            .env("FLEET_CONFIG", &cfg_path)
            .env("HC_TERMINAL_ID", "t6d0")
            .args([
                "spawn",
                "--name",
                "w-good",
                "--client",
                client,
                "--cwd",
                &work.to_string_lossy(),
                "--task-file",
                &good_brief.to_string_lossy(),
                "--dry-run",
            ])
            .output()?;
        assert!(
            ok.status.success(),
            "valid brief failed for client {client}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    Ok(())
}

#[test]
#[allow(clippy::too_many_lines)]
fn cli_intake_trace_id_and_stop_loss_end_to_end() -> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work)?;
    std::fs::write(
        &cfg_path,
        r#"
[backends.local]
provider = "local"
cpus = 4
memory_mb = 8192
max_jobs = 4
"#,
    )?;

    // 1. `fleet intake --no-llm --json` plans cleanly with valid existing folder.
    let intake = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .args([
            "intake",
            "--text",
            "fix fleet stop loss check",
            "--folder",
            &work.to_string_lossy(),
            "--no-llm",
            "--json",
        ])
        .output()?;
    assert!(
        intake.status.success(),
        "intake failed: {}",
        String::from_utf8_lossy(&intake.stderr)
    );
    let intake_json: serde_json::Value = serde_json::from_slice(&intake.stdout)?;
    assert_eq!(intake_json["status"], "planned");
    assert_eq!(intake_json["router_source"], "heuristic_fallback");
    assert_eq!(intake_json["folder"], work.to_string_lossy().as_ref());

    // 1b. Without `--folder`, `fleet intake --no-llm --json` defaults to `~/Work`
    // and never guesses a repo subfolder like `agent_config`.
    let fake_home = dir.path().join("fake-home");
    let fake_work = fake_home.join("Work");
    std::fs::create_dir_all(fake_work.join("agent_config"))?;
    let intake_work = Command::new(bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .args([
            "intake",
            "--no-llm",
            "--text",
            "G2 score update: kick off a review agent",
            "--json",
        ])
        .output()?;
    assert!(
        intake_work.status.success(),
        "intake default_folder failed: {}",
        String::from_utf8_lossy(&intake_work.stderr)
    );
    let intake_work_json: serde_json::Value = serde_json::from_slice(&intake_work.stdout)?;
    assert_eq!(intake_work_json["status"], "planned");
    assert_eq!(intake_work_json["action"], "create_space");
    assert_eq!(intake_work_json["router_source"], "heuristic_fallback");
    assert_eq!(
        intake_work_json["folder"],
        fake_work.to_string_lossy().as_ref()
    );

    // 2. `FLEET_TRACE_ID` propagates into sandbox task + status/throughput JSON.
    let pass = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_TRACE_ID", "tr-e2e-42")
        .args([
            "job",
            "run",
            "--id",
            "trace-pass",
            "--repo",
            "demo/repo",
            "--check",
            "trace-env",
            "--workdir",
            &work.to_string_lossy(),
            "--json",
            "--",
            "sh",
            "-c",
            "test \"$FLEET_TRACE_ID\" = tr-e2e-42 && echo trace-ok",
        ])
        .output()?;
    assert!(
        pass.status.success(),
        "trace job failed: {}",
        String::from_utf8_lossy(&pass.stderr)
    );

    let status = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_TRACE_ID", "tr-e2e-42")
        .args(["status", "--json"])
        .output()?;
    assert!(status.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status.stdout)?;
    assert_eq!(status_json["trace_id"], "tr-e2e-42");
    assert_eq!(status_json["sandbox_tasks"][0]["trace_id"], "tr-e2e-42");

    // 3. Two identical failures trigger 2-round stop-loss on 3rd attempt; --force overrides.
    for id in ["sl-1", "sl-2"] {
        let f = Command::new(bin)
            .env("FLEET_CONFIG", &cfg_path)
            .env("FLEET_STATE_DIR", &state_dir)
            .env("FLEET_TRACE_ID", "tr-e2e-42")
            .args([
                "job",
                "run",
                "--id",
                id,
                "--repo",
                "demo/repo",
                "--check",
                "flaky",
                "--workdir",
                &work.to_string_lossy(),
                "--json",
                "--",
                "sh",
                "-c",
                "exit 1",
            ])
            .output()?;
        assert!(!f.status.success());
    }

    let blocked = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .args([
            "job",
            "run",
            "--id",
            "sl-3",
            "--repo",
            "demo/repo",
            "--check",
            "flaky",
            "--workdir",
            &work.to_string_lossy(),
            "--json",
            "--",
            "sh",
            "-c",
            "true",
        ])
        .output()?;
    assert!(!blocked.status.success());
    let blocked_json: serde_json::Value = serde_json::from_slice(&blocked.stdout)?;
    assert_eq!(blocked_json["code"], "stop_loss_triggered");
    assert_eq!(blocked_json["consecutive_failures"], 2);

    let forced = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .args([
            "job",
            "run",
            "--id",
            "sl-3-force",
            "--repo",
            "demo/repo",
            "--check",
            "flaky",
            "--workdir",
            &work.to_string_lossy(),
            "--force",
            "--json",
            "--",
            "sh",
            "-c",
            "true",
        ])
        .output()?;
    assert!(
        forced.status.success(),
        "forced retry failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );

    // 4. `fleet spawn --lead` stamps herdr.role=lead + herdr.lead.space, forces no-parent, omits fleet.client.
    let lead_dry = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("HC_TERMINAL_ID", "t6d0")
        .args([
            "spawn",
            "--name",
            "lead",
            "--lead",
            "--space",
            "sp-new-lead",
            "--client",
            "agy",
            "--cwd",
            &work.to_string_lossy(),
            "--dry-run",
        ])
        .output()?;
    assert!(
        lead_dry.status.success(),
        "lead dry-run failed: {}",
        String::from_utf8_lossy(&lead_dry.stderr)
    );
    let lead_json: serde_json::Value = serde_json::from_slice(&lead_dry.stdout)?;
    assert!(lead_json["parent"].is_null());
    assert_eq!(lead_json["metadata"]["herdr.role"], "lead");
    assert_eq!(lead_json["metadata"]["herdr.lead.space"], "sp-new-lead");
    assert!(lead_json["metadata"].get("fleet.client").is_none());
    Ok(())
}

#[test]
fn cli_broken_pipe_on_stdout_exits_cleanly_without_panic() -> Result<(), Box<dyn std::error::Error>>
{
    use std::io::Read;
    use std::process::Stdio;

    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::write(&cfg_path, "[owner]\nname = \"test\"\n")?;

    // Seed enough jobs in fleet.db so `fleet status` writes well over a pipe buffer (>128 KB).
    {
        let mut store = fleet_store::FleetStore::open(&db_path)?;
        for i in 0..1500 {
            let mut rec = fleet_core::state::JobRecord::new(
                format!("pipe-job-{i:04}"),
                format!("Pipe stress job number {i:04} with padding text to overflow stdout pipe"),
                "demo/repo",
                "main",
                1_700_000_000_000 + i,
            );
            rec.note = Some("x".repeat(120));
            store.insert_job(&rec)?;
        }
    }

    let mut child = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .args(["status"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    // Read a single byte and immediately close the read end to trigger EPIPE.
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = [0u8; 1];
        let _ = stdout.read(&mut buf);
        drop(stdout);
    }

    let mut stderr_text = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut stderr_text);
    }
    let _status = child.wait()?;

    assert!(
        !stderr_text.contains("panicked") && !stderr_text.contains("Broken pipe"),
        "expected zero panic output on closed stdout pipe, got stderr: {stderr_text}"
    );
    Ok(())
}

#[test]
#[allow(clippy::too_many_lines)]
fn cli_worker_spawn_without_repo_seeds_job_and_deliver_succeeds_with_auto_close()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    let repo_dir = dir.path().join("my-sample-repo");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::create_dir_all(&repo_dir)?;

    // Initialize a real git repo on a named branch so repo & branch inference are exercised.
    let git_init = Command::new("git")
        .args(["init", "-b", "feat/k10-test"])
        .current_dir(&repo_dir)
        .output()?;
    assert!(git_init.status.success(), "git init failed");

    // Minimal JSON session host stub script.
    let host_script = dir.path().join("fake-host.sh");
    std::fs::write(
        &host_script,
        r#"#!/usr/bin/env bash
set -euo pipefail
payload="$(cat)"
if [[ "$payload" == *'"workspaces.create"'* ]]; then
  echo '{"session":{"id":"s-worker-1","workspace":"sp-test","tab":"tab-1"}}'
elif [[ "$payload" == *'"sessions.list"'* ]]; then
  echo '{"sessions":[{"id":"s-worker-1","workspace":"sp-test","tab":"tab-1","cwd":".","label":"w-auto-seed"}]}'
elif [[ "$payload" == *'"sessions.close"'* ]]; then
  echo '{"ok":true}'
else
  echo '{}'
fi
"#,
    )?;
    std::fs::set_permissions(&host_script, std::fs::Permissions::from_mode(0o755))?;

    std::fs::write(
        &cfg_path,
        format!(
            "[owner]\nname = \"test\"\n\n[session_host]\nadapter = \"json\"\ncommand = \"{}\"\n",
            host_script.display()
        ),
    )?;

    let fake_home = dir.path().join("home");
    let fake_bin = dir.path().join("bin");
    std::fs::create_dir_all(fake_home.join(".gemini/antigravity-cli"))?;
    std::fs::create_dir_all(&fake_bin)?;
    std::fs::write(
        fake_home.join(".gemini/antigravity-cli/settings.json"),
        "{}",
    )?;
    let fake_agy = fake_bin.join("agy");
    std::fs::write(&fake_agy, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755))?;
    let test_path = format!("{}:/usr/bin:/bin", fake_bin.display());

    // 1. Spawn worker WITHOUT `--repo` or `--branch`.
    let spawn = Command::new(bin)
        .env("HOME", &fake_home)
        .env("PATH", &test_path)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .env("FLEET_TRACE_ID", "tr-k10-seed")
        .env_remove("HC_TERMINAL_ID")
        .args([
            "spawn",
            "--name",
            "w-auto-seed",
            "--cwd",
            &repo_dir.to_string_lossy(),
            "--space",
            "sp-test",
            "--client",
            "agy",
            "--json",
        ])
        .output()?;
    assert!(
        spawn.status.success(),
        "spawn failed: {}",
        String::from_utf8_lossy(&spawn.stderr)
    );

    // 2. Verify tracked job row was seeded in FleetStore with session_id, trace_id, inferred repo & branch.
    let store = fleet_store::FleetStore::open(&db_path)?;
    let job = store
        .get_job("w-auto-seed")?
        .ok_or("worker spawn without --repo must seed a JobRecord")?;
    assert_eq!(job.session_id.as_deref(), Some("s-worker-1"));
    assert_eq!(job.trace_id.as_deref(), Some("tr-k10-seed"));
    assert_eq!(job.repo, "my-sample-repo");
    assert_eq!(job.branch, "feat/k10-test");

    // 3. Deliver the job and verify auto_close_requested is true.
    let deliver = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .env_remove("HC_TERMINAL_ID")
        .args([
            "deliver",
            "--id",
            "w-auto-seed",
            "--attempt",
            "1",
            "--epoch",
            "1",
            "--proof",
            "/tmp/k10-proof.md",
        ])
        .output()?;
    assert!(
        deliver.status.success(),
        "deliver failed: {}",
        String::from_utf8_lossy(&deliver.stderr)
    );
    let deliver_json: serde_json::Value = serde_json::from_slice(&deliver.stdout)?;
    assert_eq!(deliver_json["id"], "w-auto-seed");
    assert_eq!(deliver_json["state"], "delivered");
    assert_eq!(deliver_json["session_id"], "s-worker-1");
    assert_eq!(deliver_json["auto_close_requested"], true);
    Ok(())
}

#[test]
#[allow(clippy::too_many_lines)]
fn cli_git_mirror_preserves_job_task_and_trace_id_with_stable_cache_key()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    let repo_dir = dir.path().join("mirror-env-repo");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::create_dir_all(&repo_dir)?;

    std::fs::write(
        &cfg_path,
        r#"
[backends.local]
provider = "local"
cpus = 4
memory_mb = 8192
max_jobs = 4
"#,
    )?;

    // Initialize a real git repo with one commit for `--git-mirror`.
    let run_git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .output()?;
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    };
    run_git(&["init", "-b", "main"])?;
    run_git(&["config", "user.email", "test@example.com"])?;
    run_git(&["config", "user.name", "Test User"])?;
    std::fs::write(repo_dir.join("README.md"), "hello git mirror\n")?;
    run_git(&["add", "README.md"])?;
    run_git(&["commit", "-m", "initial commit"])?;

    let check_cmd = [
        "sh",
        "-c",
        "test -n \"$JOB_TASK\" && test \"$JOB_TASK\" = \"git-mirror-env-1\" && test \"$FLEET_TRACE_ID\" = \"trace-git-mirror-test\"",
    ];

    // 1. First `--git-mirror` run must deliver JOB_TASK and FLEET_TRACE_ID to the child command.
    let first = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .env_remove("JOB_TASK")
        .env("FLEET_TRACE_ID", "trace-git-mirror-test")
        .args([
            "job",
            "run",
            "--id",
            "git-mirror-env-1",
            "--repo",
            "demo/git-mirror-env",
            "--check",
            "env-check",
            "--git-mirror",
            &repo_dir.to_string_lossy(),
            "--json",
            "--",
        ])
        .args(check_cmd)
        .output()?;
    assert!(
        first.status.success(),
        "first --git-mirror run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json: serde_json::Value = serde_json::from_slice(&first.stdout)?;
    assert_eq!(first_json["cached"], false);
    assert_eq!(first_json["exit_code"], 0);

    // 2. Second `--git-mirror` run with a different task ID and FLEET_TRACE_ID must hit warm check_cache.
    let second = Command::new(bin)
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .env_remove("JOB_TASK")
        .env("FLEET_TRACE_ID", "trace-git-mirror-second")
        .args([
            "job",
            "run",
            "--id",
            "git-mirror-env-2",
            "--repo",
            "demo/git-mirror-env",
            "--check",
            "env-check",
            "--git-mirror",
            &repo_dir.to_string_lossy(),
            "--json",
            "--",
        ])
        .args(check_cmd)
        .output()?;
    assert!(
        second.status.success(),
        "second --git-mirror run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let second_json: serde_json::Value = serde_json::from_slice(&second.stdout)?;
    assert_eq!(
        second_json["cached"], true,
        "expected warm check_cache hit when only task_id and FLEET_TRACE_ID changed: {second_json}"
    );
    Ok(())
}

#[test]
#[allow(clippy::too_many_lines)]
fn cli_spawn_and_doctor_enforce_entitlement_subscription_only_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    let work = dir.path().join("work");
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&work)?;
    std::fs::create_dir_all(&bin_dir)?;
    for tool in ["codex", "claude", "agy", "opencode"] {
        let p = bin_dir.join(tool);
        std::fs::write(&p, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
    }

    // Real Codex free-downgraded account + duplicate-identity second home + API-key toggle account.
    let codex1 = fake_home.join(".codex");
    let codex2 = fake_home.join(".codex-second");
    let codex_api = fake_home.join(".codex-api");
    let claude_dir = fake_home.join(".claude");
    std::fs::create_dir_all(&codex1)?;
    std::fs::create_dir_all(&codex2)?;
    std::fs::create_dir_all(&codex_api)?;
    std::fs::create_dir_all(&claude_dir)?;

    // Header: {"alg":"none"} -> eyJhbGciOiJub25lIn0
    // Free payload: {"exp":1800000000,"https://api.openai.com/auth":{"chatgpt_plan_type":"free","chatgpt_account_id":"shared-acct"}}
    let free_jwt = "eyJhbGciOiJub25lIn0.eyJleHAiOjE4MDAwMDAwMDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X3BsYW5fdHlwZSI6ImZyZWUiLCJjaGF0Z3B0X2FjY291bnRfaWQiOiJzaGFyZWQtYWNjdCJ9fQ.sig";
    // Pro payload sharing the exact same account_id.
    let pro_jwt = "eyJhbGciOiJub25lIn0.eyJleHAiOjE4MDAwMDAwMDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X3BsYW5fdHlwZSI6InBybyIsImNoYXRncHRfYWNjb3VudF9pZCI6InNoYXJlZC1hY2N0In19.sig";

    std::fs::write(
        codex1.join("auth.json"),
        serde_json::json!({"auth_mode": "chatgpt", "last_refresh": "2026-12-09T05:48:27Z", "tokens": {"id_token": free_jwt, "access_token": free_jwt, "refresh_token": "r"}}).to_string(),
    )?;
    std::fs::write(
        codex1.join("models_cache.json"),
        serde_json::json!({"models": [{"slug": "gpt-6-luna"}]}).to_string(),
    )?;
    std::fs::write(codex1.join("config.toml"), "model = \"gpt-6.2-astra\"\n")?;

    std::fs::write(
        codex2.join("auth.json"),
        serde_json::json!({"auth_mode": "chatgpt", "last_refresh": "2026-12-05T05:48:27Z", "tokens": {"id_token": pro_jwt, "access_token": pro_jwt, "refresh_token": "r"}}).to_string(),
    )?;
    std::fs::write(
        codex2.join("models_cache.json"),
        serde_json::json!({"models": [{"slug": "gpt-6.2-astra"}]}).to_string(),
    )?;
    std::fs::write(codex2.join("config.toml"), "model = \"gpt-6.2-astra\"\n")?;

    std::fs::write(
        codex_api.join("auth.json"),
        serde_json::json!({"auth_mode": "apikey", "OPENAI_API_KEY": "sk-promo-test"}).to_string(),
    )?;
    std::fs::write(
        codex_api.join("models_cache.json"),
        serde_json::json!({"models": [{"slug": "gpt-6.2-astra"}]}).to_string(),
    )?;

    std::fs::write(
        claude_dir.join(".credentials.json"),
        serde_json::json!({"claudeAiOauth": {"subscriptionType": "max", "expiresAt": 1_890_000_000_000_i64, "refreshToken": "r"}}).to_string(),
    )?;

    let cfg_path = dir.path().join("fleet.toml");
    std::fs::write(
        &cfg_path,
        r#"[owner]
name = "test"

[session_host]
adapter = "tmux"

[workers]
fallback_clients = ["claude"]

[workers.accounts.sub1]
client = "codex"
home = "~/.codex"
billing = "subscription"

[workers.accounts.sub2]
client = "codex"
home = "~/.codex-second"
billing = "subscription"

[workers.accounts.promo-api]
client = "codex"
home = "~/.codex-api"
billing = "api-key"

[workers.classes.diagnosis]
match = ["reflect"]
picks.codex = { model = "gpt-6.2-astra", effort = "medium" }
picks.claude = { model = "claude-opus-5-5", effort = "medium" }
"#,
    )?;

    let test_path = format!("{}:/usr/bin:/bin", bin_dir.display());

    // 1. Auto spawn on Codex falls back to Claude subscription (skipping duplicate-identity sub2 and promo-api).
    let auto_out = Command::new(bin)
        .env("HOME", &fake_home)
        .env("PATH", &test_path)
        .env("FLEET_CONFIG", &cfg_path)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("CODEX_HOME")
        .args([
            "spawn",
            "--name",
            "reflect-check",
            "--client",
            "codex",
            "--model",
            "gpt-6.2-astra",
            "--cwd",
            &work.to_string_lossy(),
            "--task",
            "check",
            "--dry-run",
            "--json",
        ])
        .output()?;
    assert!(
        auto_out.status.success(),
        "auto dry-run failed: {}",
        String::from_utf8_lossy(&auto_out.stderr)
    );
    let auto_json: serde_json::Value = serde_json::from_slice(&auto_out.stdout)?;
    assert_eq!(auto_json["client"], "claude", "auto_json={auto_json}");
    assert_eq!(auto_json["billing"], "subscription");
    assert_eq!(auto_json["resolution"]["outcome"], "fallback-other-client");

    // 2. Explicit `--account promo-api` toggle selects the API-key account with CODEX_HOME set.
    let api_out = Command::new(bin)
        .env("HOME", &fake_home)
        .env("PATH", &test_path)
        .env("FLEET_CONFIG", &cfg_path)
        .env_remove("CODEX_HOME")
        .args([
            "spawn",
            "--name",
            "explicit-api",
            "--client",
            "codex",
            "--account",
            "promo-api",
            "--model",
            "gpt-6.2-astra",
            "--cwd",
            &work.to_string_lossy(),
            "--task",
            "check",
            "--dry-run",
            "--json",
        ])
        .output()?;
    assert!(
        api_out.status.success(),
        "explicit api dry-run failed: {}",
        String::from_utf8_lossy(&api_out.stderr)
    );
    let api_json: serde_json::Value = serde_json::from_slice(&api_out.stdout)?;
    assert_eq!(api_json["client"], "codex");
    assert_eq!(api_json["account"], "promo-api");
    assert_eq!(api_json["billing"], "api-key");
    assert_eq!(api_json["resolution"]["outcome"], "explicit-api-selected");
    assert_eq!(
        api_json["env"]["CODEX_HOME"].as_str(),
        Some(codex_api.to_string_lossy().as_ref())
    );

    // 3. `fleet doctor --json` surfaces both the free-plan mismatch and the duplicate provider identity.
    let doc_out = Command::new(bin)
        .env("HOME", &fake_home)
        .env("PATH", &test_path)
        .env("FLEET_CONFIG", &cfg_path)
        .env_remove("ANTHROPIC_API_KEY")
        .args(["doctor", "--json"])
        .output()?;
    assert!(doc_out.status.success());
    let doc_json: serde_json::Value = serde_json::from_slice(&doc_out.stdout)?;
    assert_eq!(doc_json["entitlements"]["healthy"], false);
    let warns = doc_json["entitlements"]["warnings"]
        .as_array()
        .ok_or("missing warnings array")?;
    assert!(
        warns
            .iter()
            .filter_map(serde_json::Value::as_str)
            .any(|w| w.contains("duplicate provider identity")),
        "expected duplicate identity warning in {warns:?}"
    );
    assert!(
        warns
            .iter()
            .filter_map(serde_json::Value::as_str)
            .any(|w| w.contains("free")),
        "expected free-plan warning in {warns:?}"
    );
    let sub2_doc = doc_json["entitlements"]["accounts"]
        .as_array()
        .and_then(|arr| arr.iter().find(|row| row["account"] == "sub2"))
        .ok_or("missing sub2 account in doctor report")?;
    assert_eq!(
        sub2_doc["plan"]["tier_kind"], "free",
        "doctor must reconcile shared identity plan freshness: {sub2_doc}"
    );
    assert_eq!(sub2_doc["eligibility"]["status"], "blocked");
    Ok(())
}

fn write_workstation_guard_fleet_config(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::write(
        path,
        r#"
[backends.lab]
provider = "local"
cpus = 4
memory_mb = 24576
enabled = true

[backends.mini1]
provider = "microsandbox"
cpus = 16
memory_mb = 57344
ssh = "nonexistent-fleet-test-host.invalid"
enabled = true
"#,
    )
}

#[test]
fn cli_gate_run_workstation_refuses_dirty_and_allows_local_or_sandbox()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    init_gate_fixture_repo(&repo)?;
    let cfg_path = dir.path().join("fleet.toml");
    write_workstation_guard_fleet_config(&cfg_path)?;

    // `--local` is documented in `fleet gate run --help`.
    let help = Command::new(bin).args(["gate", "run", "--help"]).output()?;
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("--local"),
        "expected --local in `fleet gate run --help`: {help_text}"
    );

    // 1. RefuseDirtyOnWorkstation: dirty tree on lab without --local fails loud with 0 checks run.
    std::fs::write(repo.join("src/dirty.txt"), "uncommitted change\n")?;
    let base_args = [
        "gate",
        "run",
        "--repo",
        &repo.to_string_lossy(),
        "--tier",
        "pre-submit",
        "--all",
    ];
    let refuse = Command::new(bin)
        .env("FLEET_HOSTNAME", "lab")
        .env("FLEET_CONFIG", &cfg_path)
        .env_remove("JOB_TASK")
        .env_remove("FLEET_GATE_LOCAL")
        .args(base_args)
        .output()?;
    assert!(!refuse.status.success());
    let refuse_err = String::from_utf8_lossy(&refuse.stderr);
    assert!(
        refuse_err.contains("dirty file")
            && refuse_err.contains("mini1")
            && refuse_err.contains("--local"),
        "refusal message must include dirty count, remote host, and --local hint: {refuse_err}"
    );
    assert!(
        !repo.join(".run-counter").exists(),
        "refused gate run must not execute checks locally"
    );

    // 2. LocalWorkstationCapped (`--local` and `FLEET_GATE_LOCAL=1`) runs locally with clean JSON.
    for (extra_flag, local_env) in [(Some("--local"), None), (None, Some("1"))] {
        let mut cmd = Command::new(bin);
        cmd.env("FLEET_HOSTNAME", "lab")
            .env("FLEET_CONFIG", &cfg_path)
            .env_remove("JOB_TASK")
            .env_remove("FLEET_GATE_LOCAL")
            .args(base_args)
            .arg("--json");
        if let Some(flag) = extra_flag {
            cmd.arg(flag);
        }
        if let Some(val) = local_env {
            cmd.env("FLEET_GATE_LOCAL", val);
        }
        let out = cmd.output()?;
        assert!(
            out.status.success(),
            "local run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["checks_run"], 1);
    }

    // 3. InsideFleetSandbox (`JOB_TASK` on lab, or non-lab host `mini1`) runs locally on dirty tree.
    for (host, job_task) in [("lab", Some("sandbox-test-1")), ("mini1", None)] {
        let mut cmd = Command::new(bin);
        cmd.env("FLEET_HOSTNAME", host)
            .env("FLEET_CONFIG", &cfg_path)
            .env_remove("JOB_TASK")
            .env_remove("FLEET_GATE_LOCAL")
            .args(base_args)
            .arg("--json");
        if let Some(task) = job_task {
            cmd.env("JOB_TASK", task);
        }
        let out = cmd.output()?;
        assert!(
            out.status.success(),
            "sandbox run ({host}/{job_task:?}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(parsed["ok"], true);
    }
    Ok(())
}

#[test]
fn cli_gate_run_workstation_offloads_clean_head_without_corrupting_json()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let clean_repo = dir.path().join("clean-repo");
    std::fs::create_dir_all(&clean_repo)?;
    init_gate_fixture_repo(&clean_repo)?;

    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    write_workstation_guard_fleet_config(&cfg_path)?;

    let offload = Command::new(bin)
        .env("FLEET_HOSTNAME", "lab")
        .env("FLEET_CONFIG", &cfg_path)
        .env("FLEET_STATE_DIR", &state_dir)
        .env("FLEET_DB", &db_path)
        .env_remove("JOB_TASK")
        .env_remove("FLEET_GATE_LOCAL")
        .args([
            "gate",
            "run",
            "--repo",
            &clean_repo.to_string_lossy(),
            "--tier",
            "pre-submit",
            "--all",
            "--json",
        ])
        .output()?;
    let offload_stderr = String::from_utf8_lossy(&offload.stderr);
    let offload_stdout = String::from_utf8_lossy(&offload.stdout);
    assert!(
        offload_stderr
            .contains("fleet gate: offloading clean HEAD on lab to remote backend (mini1)"),
        "expected offload notice on stderr, got: {offload_stderr}"
    );
    assert!(
        !offload_stdout.contains("fleet gate: offloading"),
        "offload notice must never leak to stdout (would corrupt --json): {offload_stdout}"
    );
    assert!(
        !clean_repo.join(".run-counter").exists(),
        "remote offload must not run checks locally on lab"
    );
    Ok(())
}
