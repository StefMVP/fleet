use std::path::{Path, PathBuf};
use std::process::Command;

fn run_ok(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "{program} {:?} failed (code={:?}): stdout={} stderr={}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn setup_bun_demo_repo(dir: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let pkg_dir = dir.join("demo-pkg");
    let repo_dir = dir.join("bun-demo");

    std::fs::create_dir_all(pkg_dir.join("bin"))?;
    std::fs::write(
        pkg_dir.join("package.json"),
        r#"{"name":"demo-pkg","version":"1.0.0","main":"index.js","bin":{"demo-bin":"./bin/demo-bin"}}"#,
    )?;
    std::fs::write(
        pkg_dir.join("index.js"),
        "module.exports = { answer: 42 };\n",
    )?;
    let demo_bin = pkg_dir.join("bin/demo-bin");
    std::fs::write(&demo_bin, "#!/usr/bin/env sh\necho demo-bin-ok\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&demo_bin, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = run_ok(
        "bun",
        &["pm", "pack", "--destination", &dir.to_string_lossy()],
        Some(&pkg_dir),
    )?;
    let tgz = dir.join("demo-pkg-1.0.0.tgz");
    assert!(
        tgz.is_file(),
        "expected packed tarball at {}",
        tgz.display()
    );

    std::fs::create_dir_all(&repo_dir)?;
    std::fs::write(repo_dir.join(".gitignore"), "node_modules/\n")?;
    std::fs::write(
        repo_dir.join("package.json"),
        format!(
            r#"{{"name":"bun-demo","private":true,"dependencies":{{"demo-pkg":"{}"}}}}"#,
            tgz.display()
        ),
    )?;
    let _ = run_ok("bun", &["install"], Some(&repo_dir))?;
    assert!(repo_dir.join("bun.lock").is_file());
    std::fs::remove_dir_all(repo_dir.join("node_modules"))?;

    let repo_s = repo_dir.to_string_lossy().into_owned();
    let _ = run_ok("git", &["-C", &repo_s, "init", "-q"], None)?;
    let _ = run_ok(
        "git",
        &[
            "-C",
            &repo_s,
            "add",
            ".gitignore",
            "package.json",
            "bun.lock",
        ],
        None,
    )?;
    let _ = run_ok(
        "git",
        &[
            "-C",
            &repo_s,
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "Initial bun demo",
        ],
        None,
    )?;
    Ok(repo_dir)
}

#[test]
fn git_mirror_hydrates_caches_and_cleans_bun_node_modules_across_runs()
-> Result<(), Box<dyn std::error::Error>> {
    if Command::new("bun").arg("--version").output().is_err() {
        return Ok(());
    }

    let bin = env!("CARGO_BIN_EXE_fleet");
    let dir = tempfile::tempdir()?;
    let cfg_path = dir.path().join("fleet.toml");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("fleet.db");
    let repo_dir = setup_bun_demo_repo(dir.path())?;
    let repo_s = repo_dir.to_string_lossy().into_owned();

    std::fs::write(
        &cfg_path,
        r#"[owner]
name = "test"

[backends.local]
provider = "local"
cpus = 4
memory_mb = 8192
host_reserve_mb = 0
enabled = true
"#,
    )?;

    let probe =
        r#"demo-bin && bun -e 'console.log(require("demo-pkg").answer)' && readlink node_modules"#;
    let mut resolved_targets = Vec::new();
    let mut ok_marker_mtime = None;

    for run_idx in 0..2 {
        let cache_key = format!("bun-hydrate-run-{run_idx}");
        let out = Command::new(bin)
            .env("FLEET_CONFIG", &cfg_path)
            .env("FLEET_STATE_DIR", &state_dir)
            .env("FLEET_DB", &db_path)
            .args([
                "job",
                "run",
                "--backend",
                "local",
                "--cache-key",
                &cache_key,
                "--git-mirror",
                &repo_s,
                "--",
                "bash",
                "-c",
                probe,
            ])
            .output()?;
        assert!(
            out.status.success(),
            "git-mirror bun run {run_idx} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
        assert!(
            lines.contains(&"demo-bin-ok"),
            "run {run_idx}: expected demo-bin on PATH, stdout={stdout}"
        );
        assert!(
            lines.contains(&"42"),
            "run {run_idx}: expected demo-pkg import, stdout={stdout}"
        );
        let target = lines
            .iter()
            .find(|l| l.contains("/bun-deps/bun-demo/") && l.ends_with("/node_modules"))
            .copied()
            .ok_or_else(|| {
                format!("run {run_idx}: expected symlink into bun-deps/bun-demo, stdout={stdout}")
            })?;
        let target_path = Path::new(target);
        assert!(target_path.is_dir(), "cached node_modules dir missing");
        let ok_marker = target_path
            .parent()
            .ok_or("cache dir missing parent")?
            .join(".ok");
        assert!(ok_marker.is_file(), ".ok marker missing");
        let mtime = std::fs::metadata(&ok_marker)?.modified()?;
        if let Some(prev) = ok_marker_mtime {
            assert_eq!(
                prev, mtime,
                "second run should reuse cached bun-deps without reinstalling"
            );
        } else {
            ok_marker_mtime = Some(mtime);
        }
        resolved_targets.push(target.to_owned());
    }

    assert_eq!(resolved_targets[0], resolved_targets[1]);

    let wt_dir = state_dir.join("git-worktrees");
    if wt_dir.exists() {
        let remaining: Vec<_> = std::fs::read_dir(&wt_dir)?.collect();
        assert!(
            remaining.is_empty(),
            "expected git-worktrees to be clean, found {remaining:?}"
        );
    }
    assert!(Path::new(&resolved_targets[0]).is_dir());
    Ok(())
}
