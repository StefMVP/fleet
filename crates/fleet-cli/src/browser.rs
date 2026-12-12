use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy, Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Install the shared Chromium executable and Playwright CLI configuration.
    Install,
    /// Require both synthetic samples to finish on a hardware decoder.
    Check {
        /// Measure system Chromium without the fleet launcher.
        #[arg(long)]
        plain: bool,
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
        Action::Check { plain } => {
            let mut command = Command::new("node");
            command.args(["-e", include_str!("browser.cjs"), "--"]);
            if plain {
                command.arg("--plain");
            }
            let status = command.status().context("start Node for browser check")?;
            ensure!(status.success(), "browser hardware playback check failed");
        }
    }
    Ok(())
}
