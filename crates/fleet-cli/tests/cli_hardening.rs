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
