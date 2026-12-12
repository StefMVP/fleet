//! Ports & built-in filesystem/process adapters for managed Herdr bots.

use std::fmt::Debug;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use fleet_core::bot::{
    BotConfig, BotSnapshotEntry, BotSpaceView, BotStateFile, DEFAULT_RESET_IDLE_AT,
    MAX_RECENT_LINES, NotifyPolicy, RawBotToml, build_snapshot_entries, default_bot_agent,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BotError {
    #[error("unknown bot '{name}'; add {config_dir}/{name}.toml")]
    UnknownBot { name: String, config_dir: String },
    #[error("unknown trigger '{trigger_id}' for bot '{bot}'")]
    UnknownTrigger { bot: String, trigger_id: String },
    #[error("invalid bot name '{0}': must be non-empty and contain no path separators")]
    InvalidBotName(String),
    #[error("invalid JSON payload: {0}")]
    InvalidPayload(String),
    #[error("invalid TOML in {path}: {detail}")]
    InvalidToml { path: String, detail: String },
    #[error("space host error: {0}")]
    SpaceHost(String),
    #[error("gate execution error: {0}")]
    GateExec(String),
    #[error("I/O error at {path}: {detail}")]
    Io { path: String, detail: String },
    #[error("systemd error: {0}")]
    Systemd(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateBotSpaceRequest {
    pub name: String,
    pub folder: String,
    pub focus: bool,
    pub tab: Option<String>,
    pub argv: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateBotTabRequest {
    pub space_id: String,
    pub name: String,
    pub folder: String,
    pub argv: Vec<String>,
    pub focus: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Port for interacting with the host workspace manager (Herdr in production, in-memory in sims).
pub trait BotSpacePort: Debug + Send + Sync {
    fn list_spaces(&self) -> Result<Vec<BotSpaceView>, BotError>;
    fn create_space(&self, req: &CreateBotSpaceRequest) -> Result<String, BotError>;
    fn create_tab(&self, req: &CreateBotTabRequest) -> Result<(), BotError>;
    fn close_tab(&self, tab_id: &str) -> Result<(), BotError>;
    fn select_space(&self, space_id: &str) -> Result<(), BotError>;
    fn send_to_terminal(&self, terminal_id: &str, text: &str) -> Result<(), BotError>;
}

/// Port for executing trigger gate shell commands.
pub trait BotGatePort: Debug + Send + Sync {
    fn run_gate(&self, cmd: &str, cwd: &Path) -> Result<GateExecResult, BotError>;
}

/// Port for reading/writing bot configs, state, role files, receipts, and gate payloads.
pub trait BotStorePort: Debug + Send + Sync {
    fn config_root_display(&self) -> String;
    fn load_configs(&self) -> Result<Vec<BotConfig>, BotError>;
    fn load_state(&self) -> Result<BotStateFile, BotError>;
    fn save_state(&self, state: &BotStateFile) -> Result<(), BotError>;
    fn write_config(
        &self,
        name: &str,
        toml_text: &str,
        role_text: Option<&str>,
    ) -> Result<PathBuf, BotError>;
    fn read_role(&self, role_file: &Path) -> Option<String>;
    fn role_exists(&self, role_file: &Path) -> bool;
    fn recent_path_if_exists(&self, name: &str) -> Option<PathBuf>;
    fn append_recent(&self, name: &str, line: &str) -> Result<(), BotError>;
    fn write_gate_payload(
        &self,
        name: &str,
        trigger_id: &str,
        content: &str,
    ) -> Result<PathBuf, BotError>;
}

/// Fallback space adapter when `fleet` is built without `--features herdr`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableBotSpaceAdapter;

impl BotSpacePort for UnavailableBotSpaceAdapter {
    fn list_spaces(&self) -> Result<Vec<BotSpaceView>, BotError> {
        Err(BotError::SpaceHost(
            "this fleet binary was built without `--features herdr`; rebuild with `--features herdr`".to_owned(),
        ))
    }

    fn create_space(&self, _req: &CreateBotSpaceRequest) -> Result<String, BotError> {
        Err(BotError::SpaceHost(
            "this fleet binary was built without `--features herdr`".to_owned(),
        ))
    }

    fn create_tab(&self, _req: &CreateBotTabRequest) -> Result<(), BotError> {
        Err(BotError::SpaceHost(
            "this fleet binary was built without `--features herdr`".to_owned(),
        ))
    }

    fn close_tab(&self, _tab_id: &str) -> Result<(), BotError> {
        Err(BotError::SpaceHost(
            "this fleet binary was built without `--features herdr`".to_owned(),
        ))
    }

    fn select_space(&self, _space_id: &str) -> Result<(), BotError> {
        Err(BotError::SpaceHost(
            "this fleet binary was built without `--features herdr`".to_owned(),
        ))
    }

    fn send_to_terminal(&self, _terminal_id: &str, _text: &str) -> Result<(), BotError> {
        Err(BotError::SpaceHost(
            "this fleet binary was built without `--features herdr`".to_owned(),
        ))
    }
}

/// Production gate runner invoking `sh -c <cmd>` in the bot's working directory.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessGateRunner;

impl BotGatePort for ProcessGateRunner {
    fn run_gate(&self, cmd: &str, cwd: &Path) -> Result<GateExecResult, BotError> {
        let out = Command::new("sh")
            .args(["-c", cmd])
            .current_dir(cwd)
            .output()
            .map_err(|e| BotError::GateExec(format!("failed to spawn gate '{cmd}': {e}")))?;
        Ok(GateExecResult {
            exit_code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Exclusive lock guard for `~/.local/share/herdr-bots/state.lock`.
#[derive(Debug)]
pub struct BotStateLock {
    _file: File,
}

/// Filesystem-backed bot store compatible with `~/.config/herdr-bots` and `~/.local/share/herdr-bots`.
#[derive(Debug, Clone)]
pub struct FsBotStore {
    config_dir: PathBuf,
    state_dir: PathBuf,
    systemd_units: PathBuf,
}

impl Default for FsBotStore {
    fn default() -> Self {
        Self::from_env()
    }
}

impl FsBotStore {
    pub fn new(config_dir: PathBuf, state_dir: PathBuf, systemd_units: PathBuf) -> Self {
        Self {
            config_dir,
            state_dir,
            systemd_units,
        }
    }

    pub fn from_env() -> Self {
        let home = std::env::var("HOME").map_or_else(|_| PathBuf::from("."), PathBuf::from);
        let config_dir = std::env::var("HERDR_BOTS_CONFIG")
            .map_or_else(|_| home.join(".config/herdr-bots"), PathBuf::from);
        let state_dir = std::env::var("HERDR_BOTS_STATE")
            .map_or_else(|_| home.join(".local/share/herdr-bots"), PathBuf::from);
        let systemd_units = std::env::var("HERDR_BOTS_SYSTEMD")
            .map_or_else(|_| home.join(".config/systemd/user"), PathBuf::from);
        Self {
            config_dir,
            state_dir,
            systemd_units,
        }
    }

    pub fn config_root(&self) -> &Path {
        &self.config_dir
    }

    pub fn state_root(&self) -> &Path {
        &self.state_dir
    }

    pub fn systemd_root(&self) -> &Path {
        &self.systemd_units
    }

    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }

    /// Acquire an exclusive advisory file lock on `state.lock`.
    pub fn lock_state(&self) -> Result<BotStateLock, BotError> {
        fs::create_dir_all(&self.state_dir).map_err(|e| BotError::Io {
            path: self.state_dir.display().to_string(),
            detail: e.to_string(),
        })?;
        let lock_path = self.state_dir.join("state.lock");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&lock_path)
            .map_err(|e| BotError::Io {
                path: lock_path.display().to_string(),
                detail: e.to_string(),
            })?;
        file.lock().map_err(|e| BotError::Io {
            path: lock_path.display().to_string(),
            detail: format!("flock failed: {e}"),
        })?;
        Ok(BotStateLock { _file: file })
    }

    /// Fast read-only load of bot snapshot entries for `fleet snapshot --json` (<0.5 ms).
    pub fn load_snapshot_bots(&self) -> Vec<BotSnapshotEntry> {
        let configs = self.load_configs().unwrap_or_default();
        let state = self.load_state().unwrap_or_default();
        build_snapshot_entries(&configs, &state)
    }

    /// Atomically write a file inside `path`'s parent directory.
    pub fn atomic_write(path: &Path, content: &str) -> Result<(), BotError> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|e| BotError::Io {
            path: parent.display().to_string(),
            detail: e.to_string(),
        })?;
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp");
        let tmp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
        {
            let mut file = File::create(&tmp_path).map_err(|e| BotError::Io {
                path: tmp_path.display().to_string(),
                detail: e.to_string(),
            })?;
            file.write_all(content.as_bytes())
                .map_err(|e| BotError::Io {
                    path: tmp_path.display().to_string(),
                    detail: e.to_string(),
                })?;
            file.flush().map_err(|e| BotError::Io {
                path: tmp_path.display().to_string(),
                detail: e.to_string(),
            })?;
        }
        fs::rename(&tmp_path, path).map_err(|e| BotError::Io {
            path: path.display().to_string(),
            detail: e.to_string(),
        })
    }
}

fn expand_tilde(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| "~".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{}/{rest}", home.trim_end_matches('/'));
    }
    trimmed.to_owned()
}

impl BotStorePort for FsBotStore {
    fn config_root_display(&self) -> String {
        self.config_dir.display().to_string()
    }

    fn load_configs(&self) -> Result<Vec<BotConfig>, BotError> {
        if !self.config_dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut paths: Vec<PathBuf> = fs::read_dir(&self.config_dir)
            .map_err(|e| BotError::Io {
                path: self.config_dir.display().to_string(),
                detail: e.to_string(),
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
            .collect();
        paths.sort();

        let default_cwd = std::env::var("HOME").map_or_else(
            |_| ".".to_owned(),
            |h| format!("{}/Work", h.trim_end_matches('/')),
        );

        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let text = fs::read_to_string(&path).map_err(|e| BotError::Io {
                path: path.display().to_string(),
                detail: e.to_string(),
            })?;
            let raw: RawBotToml = toml::from_str(&text).map_err(|e| BotError::InvalidToml {
                path: path.display().to_string(),
                detail: e.to_string(),
            })?;
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned();
            let name = raw
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or(stem, str::to_owned);
            let cwd = raw
                .cwd
                .as_deref()
                .map(expand_tilde)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default_cwd.clone());
            let role_file = raw.role_file.as_deref().map_or_else(
                || {
                    self.config_dir
                        .join(&name)
                        .join("ROLE.md")
                        .display()
                        .to_string()
                },
                expand_tilde,
            );
            let agent = raw
                .agent
                .filter(|a| !a.is_empty())
                .unwrap_or_else(default_bot_agent);
            out.push(BotConfig {
                name,
                path: path.display().to_string(),
                cwd,
                warm: raw.warm,
                agent,
                reset_idle_at: raw
                    .reset_idle_at
                    .unwrap_or_else(|| DEFAULT_RESET_IDLE_AT.to_owned()),
                notify_policy: raw.notify_policy.unwrap_or(NotifyPolicy::OnlyIfActionable),
                role_file,
                triggers: raw.triggers,
            });
        }
        Ok(out)
    }

    fn load_state(&self) -> Result<BotStateFile, BotError> {
        let path = self.state_file();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Ok(BotStateFile::default());
        };
        match serde_json::from_str::<BotStateFile>(&raw) {
            Ok(state) => Ok(state),
            Err(_) => Ok(BotStateFile::default()),
        }
    }

    fn save_state(&self, state: &BotStateFile) -> Result<(), BotError> {
        let mut encoded = serde_json::to_string_pretty(state)
            .map_err(|e| BotError::InvalidPayload(e.to_string()))?;
        encoded.push('\n');
        Self::atomic_write(&self.state_file(), &encoded)
    }

    fn write_config(
        &self,
        name: &str,
        toml_text: &str,
        role_text: Option<&str>,
    ) -> Result<PathBuf, BotError> {
        let toml_path = self.config_dir.join(format!("{name}.toml"));
        Self::atomic_write(&toml_path, toml_text)?;
        if let Some(role) = role_text {
            let role_path = self.config_dir.join(name).join("ROLE.md");
            let mut body = role.trim_end().to_owned();
            body.push('\n');
            Self::atomic_write(&role_path, &body)?;
        }
        Ok(toml_path)
    }

    fn read_role(&self, role_file: &Path) -> Option<String> {
        fs::read_to_string(role_file).ok()
    }

    fn role_exists(&self, role_file: &Path) -> bool {
        role_file.is_file()
    }

    fn recent_path_if_exists(&self, name: &str) -> Option<PathBuf> {
        let p = self.state_dir.join(name).join("recent.md");
        p.is_file().then_some(p)
    }

    fn append_recent(&self, name: &str, line: &str) -> Result<(), BotError> {
        let folder = self.state_dir.join(name);
        let recent_file = folder.join("recent.md");
        let existing = fs::read_to_string(&recent_file).unwrap_or_default();
        let mut body: Vec<String> = existing
            .lines()
            .filter(|l| l.starts_with("- "))
            .map(str::to_owned)
            .collect();
        body.push(line.to_owned());
        if body.len() > MAX_RECENT_LINES {
            let start = body.len() - MAX_RECENT_LINES;
            body = body.split_off(start);
        }
        let content = format!("# Recent runs for {name}\n\n{}\n", body.join("\n"));
        Self::atomic_write(&recent_file, &content)
    }

    fn write_gate_payload(
        &self,
        name: &str,
        trigger_id: &str,
        content: &str,
    ) -> Result<PathBuf, BotError> {
        let path = self
            .state_dir
            .join(name)
            .join(format!("last-{trigger_id}.txt"));
        let mut body = content.to_owned();
        if !body.ends_with('\n') {
            body.push('\n');
        }
        Self::atomic_write(&path, &body)?;
        Ok(path)
    }
}
