use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, ensure};

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Install the shared Chromium executable and Playwright CLI configuration.
    Install,
    /// Require both synthetic samples to finish on a hardware decoder.
    Check {
        /// Measure system Chromium without the fleet launcher.
        #[arg(long)]
        plain: bool,
        /// Also measure a packed twin and its recorded clips for one minute.
        #[arg(long)]
        twin_dir: Option<PathBuf>,
    },
    /// Submit a playback check to a GPU container on the named Spark.
    SparkCheck {
        host: String,
        #[arg(long)]
        plain: bool,
        /// Directory inside the GPU job containing the packed twin and clips.
        #[arg(long)]
        twin_dir: Option<PathBuf>,
    },
}

pub(crate) fn run(action: Action) -> Result<()> {
    let dir = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?)
        .join(".local/share/fleet/browser");
    match action {
        Action::Install => {
            fs::create_dir_all(&dir)?;
            let executable = dir.join("chromium");
            let config = serde_json::json!({
                "browser": {"browserName": "chromium", "launchOptions": {
                    "executablePath": executable
                }}
            });
            for (name, contents, mode) in [
                ("chromium", include_str!("chromium.sh"), 0o755),
                ("cli.json", &config.to_string(), 0o644),
            ] {
                let temp = dir.join(format!(".{name}.{}", std::process::id()));
                fs::write(&temp, contents)?;
                fs::set_permissions(&temp, fs::Permissions::from_mode(mode))?;
                fs::rename(temp, dir.join(name))?;
            }
            println!("{}", executable.display());
        }
        Action::SparkCheck {
            host,
            plain,
            twin_dir,
        } => {
            let mut job = Command::new("spark");
            job.args([
                "job",
                "submit",
                "--gpu",
                "--image",
                "fleet-browser:1",
                "--name",
                "fleet-browser-check",
                "--only",
                &host,
                "--wait",
                "--",
                "node",
                "/opt/fleet/browser.cjs",
            ]);
            if plain {
                job.arg("--plain");
            }
            if let Some(dir) = twin_dir {
                job.arg("--twin-dir").arg(dir);
            }
            let status = job.status().context("submit Spark playback check")?;
            ensure!(status.success(), "Spark hardware playback check failed");
        }
        Action::Check { plain, twin_dir } => {
            let mut command = Command::new("node");
            command.args(["-e", include_str!("browser.cjs"), "--"]);
            if plain {
                command.arg("--plain");
            }
            if let Some(dir) = twin_dir {
                command.arg("--twin-dir").arg(dir);
            }
            let status = command.status().context("start playback check")?;
            ensure!(status.success(), "browser hardware playback check failed");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Commands};

    #[test]
    fn browser_twin_dir_on_worker_and_router() -> Result<()> {
        let worker = Cli::try_parse_from(["fleet", "browser", "check", "--twin-dir", "/fixture"])?;
        let router = Cli::try_parse_from([
            "fleet",
            "browser",
            "spark-check",
            "spark1",
            "--twin-dir",
            "/fixture",
        ])?;
        assert!(matches!(worker.command, Commands::Browser {
            action: Action::Check { twin_dir: Some(path), plain: false }
        } if path == std::path::Path::new("/fixture")));
        assert!(matches!(router.command, Commands::Browser {
            action: Action::SparkCheck { host, twin_dir: Some(path), plain: false }
        } if host == "spark1" && path == std::path::Path::new("/fixture")));
        Ok(())
    }

    #[test]
    fn browser_flags_ignore_order_and_report_missing_switch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("chromium-flags.conf");
        let flags = "--enable-gpu
--disable-gpu-memory-buffer-video-frames
--use-angle=gl
--disable-software-rasterizer
--ignore-gpu-blocklist
--enable-features=TouchpadOverscrollHistoryNavigation,OverlayScrollbar,VaapiIgnoreDriverChecks,AcceleratedVideoDecodeLinuxGL,VaapiOnNvidiaGPUs
--use-gl=angle
--ozone-platform=wayland
";
        let check = || {
            Command::new("bash")
                .args([
                    "-c",
                    include_str!("chromium.sh"),
                    "chromium",
                    "--fleet-check-flags",
                ])
                .env("XDG_CONFIG_HOME", dir.path())
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .output()
        };
        fs::write(&file, flags)?;
        let valid = check()?;
        assert!(valid.status.success(), "{valid:?}");
        fs::write(file, flags.replace("--use-angle=gl\n", ""))?;
        let missing = check()?;
        assert_eq!(missing.status.code(), Some(2));
        assert!(String::from_utf8(missing.stderr)?.contains("---use-angle=gl"));
        Ok(())
    }

    #[test]
    fn launcher_prefers_weston_desktop_shell_over_gamescope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let local_bin = home.join(".local/bin");
        let runtime = dir.path().join("runtime");
        let sysbin = dir.path().join("sysbin");
        fs::create_dir_all(&local_bin)?;
        fs::create_dir_all(&runtime)?;
        fs::create_dir_all(&sysbin)?;
        for tool in ["id", "mktemp", "rm", "rmdir", "sleep"] {
            let src = [format!("/usr/bin/{tool}"), format!("/bin/{tool}")]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.exists())
                .with_context(|| format!("missing POSIX tool {tool}"))?;
            std::os::unix::fs::symlink(src, sysbin.join(tool))?;
        }

        let log = dir.path().join("compositor.log");
        let weston = local_bin.join("weston");
        let gamescope = local_bin.join("gamescope");
        fs::write(
            &weston,
            format!(
                "#!/bin/bash\nprintf 'weston:%s\\n' \"$*\" > \"{}\"\nexit 0\n",
                log.display()
            ),
        )?;
        fs::write(
            &gamescope,
            format!(
                "#!/bin/bash\nprintf 'gamescope:%s\\n' \"$*\" > \"{}\"\nexit 0\n",
                log.display()
            ),
        )?;
        fs::set_permissions(&weston, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(&gamescope, fs::Permissions::from_mode(0o755))?;

        let run_launcher = || {
            Command::new("/bin/bash")
                .args(["-c", include_str!("chromium.sh"), "chromium"])
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", dir.path().join("empty-config"))
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("FLEET_ALLOW_REAL_DISPLAY", "1")
                .env("PATH", &sysbin)
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .output()
        };

        let out = run_launcher()?;
        assert!(!out.status.success(), "stub weston creates no socket");
        let recorded = fs::read_to_string(&log)?;
        assert!(
            recorded.starts_with("weston:"),
            "expected weston over gamescope, got: {recorded}"
        );
        assert!(recorded.contains("--backend=headless"), "{recorded}");
        assert!(
            !recorded.contains("kiosk-shell"),
            "kiosk-shell breaks >1920x1080 Playwright viewport resizes: {recorded}"
        );
        assert!(recorded.contains("--refresh-rate=120000"), "{recorded}");
        assert!(recorded.contains("--use-gl"), "{recorded}");

        fs::remove_file(&weston)?;
        fs::remove_file(&gamescope)?;
        let missing = run_launcher()?;
        assert_eq!(missing.status.code(), Some(2));
        assert!(
            String::from_utf8(missing.stderr)?.contains("weston"),
            "expected missing compositor message naming weston"
        );
        Ok(())
    }
}
