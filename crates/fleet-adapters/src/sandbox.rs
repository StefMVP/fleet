use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use fleet_core::paths::expand_tilde;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::transport::{CommandOutput, Transport};

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox not found: {0}")]
    NotFound(String),
    #[error("sandbox provider unsupported requirement: {0}")]
    Unsupported(String),
    #[error("sandbox provider failure: {0}")]
    Runtime(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxState {
    Running,
    Stopped,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    pub name: String,
    pub source: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub from_snapshot: bool,
    pub preview_port: Option<u16>,
    #[serde(default)]
    pub workdir: Option<String>,
}

/// Core sandbox execution provider contract (ported from `job/src/job/providers/contract.py`).
/// Every operation looks up sandboxes by caller-chosen unique name so a lost response never
/// creates a duplicate sandbox.
pub trait SandboxProvider: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;
    fn create(&self, spec: &SandboxSpec) -> Result<Option<u16>, SandboxError>;
    fn state(&self, name: &str) -> Result<SandboxState, SandboxError>;
    fn run(
        &self,
        name: &str,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SandboxError>;
    fn stop(&self, name: &str) -> Result<(), SandboxError>;
    fn remove(&self, name: &str) -> Result<(), SandboxError>;
}

/// Lightweight local directory sandbox provider (runs real OS processes inside a private
/// isolated state directory — replaces legacy `fleet-run`/`offload` local execution and enables
/// zero-VM local runs and real-process integration tests).
#[derive(Debug, Clone)]
pub struct LocalDirSandboxProvider {
    root: PathBuf,
}

impl LocalDirSandboxProvider {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn dir_for(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn state_file(&self, name: &str) -> PathBuf {
        self.dir_for(name).join(".sandbox-state")
    }

    fn workdir_file(&self, name: &str) -> PathBuf {
        self.dir_for(name).join(".sandbox-workdir")
    }

    fn cpus_file(&self, name: &str) -> PathBuf {
        self.dir_for(name).join(".sandbox-cpus")
    }
}

#[cfg(target_os = "linux")]
fn systemd_user_scope_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if std::env::var_os("FLEET_DISABLE_LOCAL_CGROUP").is_some_and(|v| v == "1") {
        return false;
    }
    *AVAILABLE.get_or_init(|| {
        let probe = build_local_scoped_argv(1, &["true"], true);
        let Some((program, args)) = probe.split_first() else {
            return false;
        };
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(not(target_os = "linux"))]
const fn systemd_user_scope_available() -> bool {
    false
}

fn build_local_scoped_argv(cpus: u32, argv: &[&str], use_scope: bool) -> Vec<String> {
    if use_scope {
        let mut wrapped = Vec::with_capacity(argv.len() + 12);
        wrapped.extend([
            "systemd-run".to_owned(),
            "--user".to_owned(),
            "--scope".to_owned(),
            "--collect".to_owned(),
            "--quiet".to_owned(),
            "--expand-environment=no".to_owned(),
            "--property=KillMode=control-group".to_owned(),
        ]);
        if cpus > 0 {
            wrapped.extend([
                "-p".to_owned(),
                format!("CPUQuota={}%", cpus.saturating_mul(100)),
                "-p".to_owned(),
                "CPUWeight=20".to_owned(),
            ]);
        }
        wrapped.push("--".to_owned());
        wrapped.extend(argv.iter().map(|s| (*s).to_owned()));
        wrapped
    } else {
        argv.iter().map(|s| (*s).to_owned()).collect()
    }
}

impl SandboxProvider for LocalDirSandboxProvider {
    fn name(&self) -> &'static str {
        "local"
    }

    fn create(&self, spec: &SandboxSpec) -> Result<Option<u16>, SandboxError> {
        if let Some(wd) = spec
            .workdir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let expanded = expand_tilde(wd);
            if !expanded.is_dir() {
                return Err(SandboxError::Runtime(format!(
                    "sandbox workdir does not exist on local host: {} (resolved from '{wd}')",
                    expanded.display()
                )));
            }
        }
        let dir = self.dir_for(&spec.name);
        std::fs::create_dir_all(dir.join("work"))
            .map_err(|e| SandboxError::Runtime(format!("create sandbox dir: {e}")))?;
        if let Some(wd) = &spec.workdir {
            std::fs::write(self.workdir_file(&spec.name), wd)
                .map_err(|e| SandboxError::Runtime(format!("write sandbox workdir: {e}")))?;
        }
        if spec.cpus > 0 {
            std::fs::write(self.cpus_file(&spec.name), spec.cpus.to_string())
                .map_err(|e| SandboxError::Runtime(format!("write sandbox cpus: {e}")))?;
        }
        std::fs::write(self.state_file(&spec.name), "running")
            .map_err(|e| SandboxError::Runtime(format!("write sandbox state: {e}")))?;
        Ok(spec.preview_port)
    }

    fn state(&self, name: &str) -> Result<SandboxState, SandboxError> {
        let path = self.state_file(name);
        match std::fs::read_to_string(&path) {
            Ok(raw) => match raw.trim() {
                "running" => Ok(SandboxState::Running),
                "stopped" => Ok(SandboxState::Stopped),
                _ => Ok(SandboxState::Missing),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(SandboxState::Missing),
            Err(err) => Err(SandboxError::Runtime(err.to_string())),
        }
    }

    fn run(
        &self,
        name: &str,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SandboxError> {
        if self.state(name)? != SandboxState::Running {
            return Err(SandboxError::NotFound(name.to_owned()));
        }
        let work = std::fs::read_to_string(self.workdir_file(name))
            .ok()
            .map(|s| expand_tilde(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| self.dir_for(name).join("work"));
        if !work.is_dir() {
            return Err(SandboxError::Runtime(format!(
                "sandbox workdir does not exist: {}",
                work.display()
            )));
        }
        let cpus = std::fs::read_to_string(self.cpus_file(name))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let pid_file = self.dir_for(name).join(".sandbox-pid");
        let pid_file_str = pid_file.to_string_lossy().into_owned();
        let wrapper = format!(
            "printf '%s\\n' \"$$\" > {}; {} ; rc=$?; rm -f {}; exit \"$rc\"",
            crate::transport::shell_quote(&pid_file_str),
            "sh -c \"$0\" fleet-job \"$@\"",
            crate::transport::shell_quote(&pid_file_str),
        );
        let browser_argv = ["sh", "-c", &wrapper, BROWSER_ENV];
        let profiled: Vec<_> = browser_argv.iter().chain(argv).copied().collect();
        let owned_argv = build_local_scoped_argv(cpus, &profiled, systemd_user_scope_available());
        let exec_argv: Vec<&str> = owned_argv.iter().map(String::as_str).collect();
        Transport::Local
            .run(&exec_argv, Some(&work), None, timeout)
            .map_err(|e| SandboxError::Runtime(e.to_string()))
    }

    fn stop(&self, name: &str) -> Result<(), SandboxError> {
        if self.state(name)? == SandboxState::Missing {
            return Err(SandboxError::NotFound(name.to_owned()));
        }
        std::fs::write(self.state_file(name), "stopped")
            .map_err(|e| SandboxError::Runtime(e.to_string()))
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        let dir = self.dir_for(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| SandboxError::Runtime(e.to_string()))?;
        }
        Ok(())
    }
}

/// Remote SSH directory sandbox provider (executes inside a private temp directory on a remote
/// host: fast control RPCs share a `ControlMaster` socket while long-running executions use a
/// dedicated non-multiplexed SSH channel so `MaxSessions` is never exhausted).
#[derive(Debug, Clone)]
pub struct SshDirSandboxProvider {
    transport: Transport,
    run_transport: Transport,
    remote_root: String,
}

impl SshDirSandboxProvider {
    pub fn new(host: impl Into<String>, control_dir: PathBuf) -> Self {
        let host_str = host.into();
        Self {
            transport: Transport::Ssh {
                host: host_str.clone(),
                control_dir,
                extra_opts: Vec::new(),
            },
            run_transport: Transport::ssh_dedicated(host_str),
            remote_root: "$HOME/.local/state/fleet/sandboxes".to_owned(),
        }
    }

    fn remote_dir(&self, name: &str) -> String {
        format!("{}/{name}", self.remote_root)
    }

    fn host_name(&self) -> &str {
        match &self.transport {
            Transport::Ssh { host, .. } => host.as_str(),
            Transport::Local => "local",
        }
    }
}

fn build_ssh_create_script(dir: &str, workdir: Option<&str>, cpus: u32, host: &str) -> String {
    let host_q = crate::transport::shell_quote(host);
    let check_and_save = workdir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |wd| {
            let wd_q = crate::transport::shell_quote(wd);
            format!(
                "wd={wd_q}; \
                 case \"$wd\" in '~/'*) wd=\"$HOME/${{wd#\\~/}}\";; '~') wd=\"$HOME\";; esac; \
                 if [ ! -d \"$wd\" ]; then \
                   printf 'remote workdir %s does not exist on host %s (use a path present on remote nodes, e.g. ~/.cache/..., or pass a local --backend <name>)\\n' \"$wd\" {host_q} >&2; \
                   exit 2; \
                 fi; "
            )
        });
    let save_wd = workdir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |wd| {
            format!(
                " && printf '%s' {} > \"{dir}/.sandbox-workdir\"",
                crate::transport::shell_quote(wd)
            )
        });
    let save_cpus = if cpus > 0 {
        format!(" && printf '%s' {cpus} > \"{dir}/.sandbox-cpus\"")
    } else {
        String::new()
    };
    format!(
        "{check_and_save}mkdir -p \"{dir}/work\" && printf running > \"{dir}/.sandbox-state\"{save_wd}{save_cpus}"
    )
}

// Only hosts provisioned with fleet browser install opt in.
const BROWSER_ENV: &str = r#"
export DOTNET_CLI_USE_MSBUILD_SERVER="${DOTNET_CLI_USE_MSBUILD_SERVER:-0}"
export DOTNET_CLI_TELEMETRY_OPTOUT="${DOTNET_CLI_TELEMETRY_OPTOUT:-1}"
export MSBUILDDISABLENODEREUSE="${MSBUILDDISABLENODEREUSE:-1}"
export DOTNET_SKIP_FIRST_TIME_EXPERIENCE="${DOTNET_SKIP_FIRST_TIME_EXPERIENCE:-1}"
export DOTNET_NOLOGO="${DOTNET_NOLOGO:-1}"
export UseSharedCompilation="${UseSharedCompilation:-false}"
export NUGET_PACKAGES="${NUGET_PACKAGES:-$HOME/.nuget/packages}"
export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-$HOME/.cache/ms-playwright}"
dir="$HOME/.local/share/fleet/browser"
if [ -x "$dir/chromium" ]; then
    case "${1##*/}" in
      chromium|chromium-browser|google-chrome|google-chrome-stable|playwright|playwright-cli)
        if [ "${FLEET_ALLOW_REAL_DISPLAY:-}" != 1 ] &&
           { [ "$(hostname -s)" = lab ] || [ -n "$DISPLAY$WAYLAND_DISPLAY$WAYLAND_SOCKET" ]; }; then
            echo "Run browser jobs on an off-screen worker" >&2
            exit 2
        fi ;;
    esac
    export PATH="$dir:$PATH"
    export PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH="${PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH:-$dir/chromium}"
fi
exec "$@"
"#;

const SSH_STDIN_SCRIPT_THRESHOLD_BYTES: usize = 16_384;

fn build_ssh_run_script(dir: &str, argv: &[&str], timeout: Duration) -> String {
    let cmd_str = ["sh", "-c", BROWSER_ENV, "fleet-job"]
        .iter()
        .chain(argv)
        .map(|tok| crate::transport::shell_quote(tok))
        .collect::<Vec<_>>()
        .join(" ");
    let timeout_secs = timeout.as_secs().max(1);
    // Keep the outer shell alive (no tail-call `exec`) and record its PID in `.sandbox-pid` so
    // zombie probes can verify exact process liveness via `kill -0` instead of cmdline grepping.
    // Enforce explicit process-tree teardown via transient systemd user scope (`KillMode=control-group`)
    // when available, falling back to `setsid` + process-group `kill -- -$pgid`.
    format!(
        "printf '%s\\n' \"$$\" > \"{dir}/.sandbox-pid\"; \
         wd=\"{dir}/work\"; \
         if [ -f \"{dir}/.sandbox-workdir\" ]; then wd=\"$(cat \"{dir}/.sandbox-workdir\")\"; fi; \
         case \"$wd\" in '~/'*) wd=\"$HOME/${{wd#\\~/}}\";; '~') wd=\"$HOME\";; esac; \
         cd \"$wd\" || {{ rm -f \"{dir}/.sandbox-pid\"; exit 2; }}; \
         cpus=0; \
         if [ -f \"{dir}/.sandbox-cpus\" ]; then cpus=\"$(cat \"{dir}/.sandbox-cpus\" 2>/dev/null || echo 0)\"; fi; \
         case \"$cpus\" in ''|*[!0-9]*) cpus=0 ;; esac; \
         if command -v systemd-run >/dev/null 2>&1 && systemd-run --user --scope --collect --quiet --expand-environment=no --property=KillMode=control-group -- true >/dev/null 2>&1; then \
           if [ \"$cpus\" -gt 0 ]; then \
             quota=\"$((cpus * 100))%\"; \
             if [ -x \"$HOME/.local/bin/fleet\" ]; then \
               systemd-run --user --scope --collect --quiet --expand-environment=no --property=KillMode=control-group -p \"CPUQuota=$quota\" -p CPUWeight=50 -- env FLEET_MEASURE_TIMEOUT_SECS={timeout_secs} \"$HOME/.local/bin/fleet\" _measure -- {cmd_str}; \
             else \
               systemd-run --user --scope --collect --quiet --expand-environment=no --property=KillMode=control-group -p \"CPUQuota=$quota\" -p CPUWeight=50 -- {cmd_str}; \
             fi; \
           else \
             if [ -x \"$HOME/.local/bin/fleet\" ]; then \
               systemd-run --user --scope --collect --quiet --expand-environment=no --property=KillMode=control-group -- env FLEET_MEASURE_TIMEOUT_SECS={timeout_secs} \"$HOME/.local/bin/fleet\" _measure -- {cmd_str}; \
             else \
               systemd-run --user --scope --collect --quiet --expand-environment=no --property=KillMode=control-group -- {cmd_str}; \
             fi; \
           fi; \
           rc=$?; \
         elif command -v setsid >/dev/null 2>&1; then \
           setsid sh -c 'if [ -x \"$HOME/.local/bin/fleet\" ]; then exec env FLEET_MEASURE_TIMEOUT_SECS={timeout_secs} \"$HOME/.local/bin/fleet\" _measure -- \"$@\"; else exec \"$@\"; fi' fleet-sbx {cmd_str} & \
           child_pgid=$!; \
           trap 'kill -TERM -- -\"$child_pgid\" 2>/dev/null || true; kill -KILL -- -\"$child_pgid\" 2>/dev/null || true; rm -f \"{dir}/.sandbox-pid\"' INT TERM HUP; \
           wait \"$child_pgid\"; \
           rc=$?; \
           kill -TERM -- -\"$child_pgid\" 2>/dev/null || true; \
           kill -KILL -- -\"$child_pgid\" 2>/dev/null || true; \
         else \
           if [ -x \"$HOME/.local/bin/fleet\" ]; then \
             FLEET_MEASURE_TIMEOUT_SECS={timeout_secs} \"$HOME/.local/bin/fleet\" _measure -- {cmd_str}; \
           else \
             {cmd_str}; \
           fi; \
           rc=$?; \
         fi; \
         rm -f \"{dir}/.sandbox-pid\"; \
         exit \"$rc\""
    )
}

impl SandboxProvider for SshDirSandboxProvider {
    fn name(&self) -> &'static str {
        "ssh-dir"
    }

    fn create(&self, spec: &SandboxSpec) -> Result<Option<u16>, SandboxError> {
        let dir = self.remote_dir(&spec.name);
        let script =
            build_ssh_create_script(&dir, spec.workdir.as_deref(), spec.cpus, self.host_name());
        let out = self
            .transport
            .run(&["sh", "-c", &script], None, None, Duration::from_secs(20))
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if out.code != 0 {
            return Err(SandboxError::Runtime(out.stderr.trim().to_owned()));
        }
        Ok(spec.preview_port)
    }

    fn state(&self, name: &str) -> Result<SandboxState, SandboxError> {
        let dir = self.remote_dir(name);
        let script = format!("cat \"{dir}/.sandbox-state\" 2>/dev/null || echo missing");
        let out = self
            .transport
            .run(&["sh", "-c", &script], None, None, Duration::from_secs(10))
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        match out.stdout.trim() {
            "running" => Ok(SandboxState::Running),
            "stopped" => Ok(SandboxState::Stopped),
            _ => Ok(SandboxState::Missing),
        }
    }

    fn run(
        &self,
        name: &str,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SandboxError> {
        let dir = self.remote_dir(name);
        let script = build_ssh_run_script(&dir, argv, timeout);
        // Feed large scripts over stdin (`sh -s`) to avoid OS `E2BIG` ("Argument list too long").
        let mut out = if script.len() > SSH_STDIN_SCRIPT_THRESHOLD_BYTES {
            self.run_transport
                .run(&["sh", "-s"], None, Some(script.as_bytes()), timeout)
                .map_err(|e| SandboxError::Runtime(e.to_string()))?
        } else {
            self.run_transport
                .run(&["sh", "-c", &script], None, None, timeout)
                .map_err(|e| SandboxError::Runtime(e.to_string()))?
        };
        extract_remote_metrics(&mut out);
        Ok(out)
    }

    fn stop(&self, name: &str) -> Result<(), SandboxError> {
        let dir = self.remote_dir(name);
        let script = format!("printf stopped > \"{dir}/.sandbox-state\"");
        let _ = self
            .transport
            .run(&["sh", "-c", &script], None, None, Duration::from_secs(10))
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        let dir = self.remote_dir(name);
        let script = format!("rm -rf \"{dir}\"");
        let _ = self
            .transport
            .run(&["sh", "-c", &script], None, None, Duration::from_secs(15))
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        Ok(())
    }
}

const METRICS_MARKER: &str = "__FLEET_METRICS__=";

fn extract_remote_metrics(out: &mut CommandOutput) {
    let mut kept = Vec::new();
    for line in out.stderr.lines() {
        if let Some(json_str) = line.strip_prefix(METRICS_MARKER)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str)
        {
            if let Some(mem) = val
                .get("peak_memory_mb")
                .and_then(serde_json::Value::as_u64)
            {
                out.peak_memory_mb = Some(mem);
            }
            if let Some(cpu) = val.get("peak_cpus").and_then(serde_json::Value::as_f64) {
                out.peak_cpus = Some(cpu);
            }
            if let Some(dur) = val.get("duration_ms").and_then(serde_json::Value::as_u64) {
                out.duration_ms = dur;
            }
            continue;
        }
        kept.push(line);
    }
    let trailing_newline = out.stderr.ends_with('\n');
    out.stderr = kept.join("\n");
    if trailing_newline && !out.stderr.is_empty() {
        out.stderr.push('\n');
    }
}

/// Docker / Podman container sandbox provider for broad Linux & macOS adoption without KVM.
#[derive(Debug, Clone)]
pub struct DockerSandboxProvider {
    binary: String,
    transport: Transport,
}

impl DockerSandboxProvider {
    pub fn new(binary: impl Into<String>, transport: Transport) -> Self {
        Self {
            binary: binary.into(),
            transport,
        }
    }

    fn container_name(name: &str) -> String {
        format!("fleet-sbx-{name}")
    }
}

impl SandboxProvider for DockerSandboxProvider {
    fn name(&self) -> &'static str {
        "docker"
    }

    fn create(&self, spec: &SandboxSpec) -> Result<Option<u16>, SandboxError> {
        if self.state(&spec.name)? == SandboxState::Running {
            return Ok(spec.preview_port);
        }
        let cname = Self::container_name(&spec.name);
        let cpus = spec.cpus.to_string();
        let mem = format!("{}m", spec.memory_mb);
        let out = self
            .transport
            .run(
                &[
                    &self.binary,
                    "run",
                    "-d",
                    "--name",
                    &cname,
                    "--cpus",
                    &cpus,
                    "--memory",
                    &mem,
                    "--network",
                    "none",
                    &spec.source,
                    "sleep",
                    "infinity",
                ],
                None,
                None,
                Duration::from_secs(60),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if out.code != 0 {
            return Err(SandboxError::Runtime(out.stderr.trim().to_owned()));
        }
        Ok(spec.preview_port)
    }

    fn state(&self, name: &str) -> Result<SandboxState, SandboxError> {
        let cname = Self::container_name(name);
        let out = self
            .transport
            .run(
                &[&self.binary, "inspect", "-f", "{{.State.Status}}", &cname],
                None,
                None,
                Duration::from_secs(10),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if out.code != 0 {
            return Ok(SandboxState::Missing);
        }
        match out.stdout.trim() {
            "running" => Ok(SandboxState::Running),
            "exited" | "created" | "paused" => Ok(SandboxState::Stopped),
            _ => Ok(SandboxState::Missing),
        }
    }

    fn run(
        &self,
        name: &str,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SandboxError> {
        let cname = Self::container_name(name);
        let mut full = vec![self.binary.as_str(), "exec", cname.as_str()];
        full.extend_from_slice(argv);
        self.transport
            .run(&full, None, None, timeout)
            .map_err(|e| SandboxError::Runtime(e.to_string()))
    }

    fn stop(&self, name: &str) -> Result<(), SandboxError> {
        let cname = Self::container_name(name);
        let out = self
            .transport
            .run(
                &[&self.binary, "stop", "-t", "5", &cname],
                None,
                None,
                Duration::from_secs(20),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if out.code != 0 {
            return Err(SandboxError::Runtime(out.stderr.trim().to_owned()));
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        let cname = Self::container_name(name);
        let _ = self
            .transport
            .run(
                &[&self.binary, "rm", "-f", &cname],
                None,
                None,
                Duration::from_secs(20),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        Ok(())
    }
}

/// Microsandbox VM provider (`msb` over local or SSH transport).
#[derive(Debug, Clone)]
pub struct MicrosandboxProvider {
    binary: String,
    transport: Transport,
}

impl MicrosandboxProvider {
    pub fn new(binary: impl Into<String>, transport: Transport) -> Self {
        Self {
            binary: binary.into(),
            transport,
        }
    }
}

impl SandboxProvider for MicrosandboxProvider {
    fn name(&self) -> &'static str {
        "microsandbox"
    }

    fn create(&self, spec: &SandboxSpec) -> Result<Option<u16>, SandboxError> {
        if self.state(&spec.name)? == SandboxState::Running {
            return Ok(spec.preview_port);
        }
        let cpus = spec.cpus.to_string();
        let mem = spec.memory_mb.to_string();
        let out = self
            .transport
            .run(
                &[
                    &self.binary,
                    "create",
                    "--name",
                    &spec.name,
                    "--image",
                    &spec.source,
                    "--cpus",
                    &cpus,
                    "--memory",
                    &mem,
                ],
                None,
                None,
                Duration::from_secs(120),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if out.code != 0 {
            return Err(SandboxError::Runtime(out.stderr.trim().to_owned()));
        }
        Ok(spec.preview_port)
    }

    fn state(&self, name: &str) -> Result<SandboxState, SandboxError> {
        let out = self
            .transport
            .run(
                &[&self.binary, "status", "--json", name],
                None,
                None,
                Duration::from_secs(15),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if out.code != 0 {
            return Ok(SandboxState::Missing);
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&out.stdout) else {
            return Ok(SandboxState::Missing);
        };
        match val.get("state").and_then(serde_json::Value::as_str) {
            Some("running") => Ok(SandboxState::Running),
            Some("stopped") => Ok(SandboxState::Stopped),
            _ => Ok(SandboxState::Missing),
        }
    }

    fn run(
        &self,
        name: &str,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SandboxError> {
        let mut full = vec![
            self.binary.as_str(),
            "exec",
            name,
            "--",
            "env",
            "DOTNET_CLI_USE_MSBUILD_SERVER=0",
            "DOTNET_CLI_TELEMETRY_OPTOUT=1",
            "MSBUILDDISABLENODEREUSE=1",
            "UseSharedCompilation=false",
        ];
        full.extend_from_slice(argv);
        self.transport
            .run(&full, None, None, timeout)
            .map_err(|e| SandboxError::Runtime(e.to_string()))
    }

    fn stop(&self, name: &str) -> Result<(), SandboxError> {
        let out = self
            .transport
            .run(
                &[&self.binary, "stop", name],
                None,
                None,
                Duration::from_secs(30),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if out.code != 0 {
            return Err(SandboxError::Runtime(out.stderr.trim().to_owned()));
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        let _ = self
            .transport
            .run(
                &[&self.binary, "remove", name],
                None,
                None,
                Duration::from_secs(30),
            )
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct SimSandboxProvider {
    sandboxes: Mutex<BTreeMap<String, SandboxState>>,
}

impl SimSandboxProvider {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SandboxProvider for SimSandboxProvider {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn create(&self, spec: &SandboxSpec) -> Result<Option<u16>, SandboxError> {
        let mut guard = self
            .sandboxes
            .lock()
            .map_err(|_| SandboxError::Runtime("fake provider lock poisoned".to_owned()))?;
        guard.insert(spec.name.clone(), SandboxState::Running);
        Ok(spec.preview_port)
    }

    fn state(&self, name: &str) -> Result<SandboxState, SandboxError> {
        let guard = self
            .sandboxes
            .lock()
            .map_err(|_| SandboxError::Runtime("fake provider lock poisoned".to_owned()))?;
        Ok(guard.get(name).copied().unwrap_or(SandboxState::Missing))
    }

    fn run(
        &self,
        name: &str,
        argv: &[&str],
        _timeout: Duration,
    ) -> Result<CommandOutput, SandboxError> {
        if self.state(name)? != SandboxState::Running {
            return Err(SandboxError::NotFound(name.to_owned()));
        }
        Ok(CommandOutput {
            code: 0,
            stdout: argv.join(" "),
            stderr: String::new(),
            peak_memory_mb: Some(128),
            peak_cpus: Some(0.5),
            duration_ms: 10,
        })
    }

    fn stop(&self, name: &str) -> Result<(), SandboxError> {
        let mut guard = self
            .sandboxes
            .lock()
            .map_err(|_| SandboxError::Runtime("fake provider lock poisoned".to_owned()))?;
        if !guard.contains_key(name) {
            return Err(SandboxError::NotFound(name.to_owned()));
        }
        guard.insert(name.to_owned(), SandboxState::Stopped);
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<(), SandboxError> {
        let mut guard = self
            .sandboxes
            .lock()
            .map_err(|_| SandboxError::Runtime("fake provider lock poisoned".to_owned()))?;
        guard.remove(name);
        Ok(())
    }
}

/// Shared contract compliance suite for every `SandboxProvider` implementation.
pub fn assert_sandbox_provider_contract(
    provider: &dyn SandboxProvider,
) -> Result<(), SandboxError> {
    let spec = SandboxSpec {
        name: "contract-sbx-1".to_owned(),
        source: "ubuntu:24.04".to_owned(),
        cpus: 2,
        memory_mb: 2048,
        from_snapshot: false,
        preview_port: Some(8080),
        workdir: None,
    };
    if provider.state(&spec.name)? != SandboxState::Missing {
        return Err(SandboxError::Runtime(
            "expected Missing before create".to_owned(),
        ));
    }
    let _ = provider.create(&spec)?;
    if provider.state(&spec.name)? != SandboxState::Running {
        return Err(SandboxError::Runtime(
            "expected Running after create".to_owned(),
        ));
    }
    // Idempotent create by unique name must not error.
    let _ = provider.create(&spec)?;
    let out = provider.run(&spec.name, &["echo", "hello"], Duration::from_secs(10))?;
    if out.code != 0 || !out.stdout.contains("hello") {
        return Err(SandboxError::Runtime(format!(
            "unexpected run output: code={} stdout={:?}",
            out.code, out.stdout
        )));
    }
    provider.stop(&spec.name)?;
    if provider.state(&spec.name)? != SandboxState::Stopped {
        return Err(SandboxError::Runtime(
            "expected Stopped after stop".to_owned(),
        ));
    }
    provider.remove(&spec.name)?;
    if provider.state(&spec.name)? != SandboxState::Missing {
        return Err(SandboxError::Runtime(
            "expected Missing after remove".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_sandbox_provider_passes_contract() -> Result<(), SandboxError> {
        let provider = SimSandboxProvider::new();
        assert_sandbox_provider_contract(&provider)
    }

    #[test]
    fn local_dir_sandbox_provider_passes_real_process_contract()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let provider = LocalDirSandboxProvider::new(dir.path());
        assert_sandbox_provider_contract(&provider)?;

        // Verify real /proc peak RSS measurement on a child that allocates ~24 MB.
        let spec = SandboxSpec {
            name: "rss-probe".to_owned(),
            source: "local".to_owned(),
            cpus: 1,
            memory_mb: 256,
            from_snapshot: false,
            preview_port: None,
            workdir: None,
        };
        let _ = provider.create(&spec)?;
        let out = provider.run(
            "rss-probe",
            &[
                "python3",
                "-c",
                "import time; buf = bytearray(24 * 1024 * 1024); time.sleep(0.08); print(len(buf))",
            ],
            Duration::from_secs(10),
        )?;
        assert_eq!(out.code, 0);
        assert!(
            out.peak_memory_mb.unwrap_or(0) >= 20,
            "expected measured peak_memory_mb >= 20 MB, got {:?}",
            out.peak_memory_mb
        );
        provider.stop("rss-probe")?;
        provider.remove("rss-probe")?;

        // Verify tilde workdir expansion resolves to real $HOME.
        let tilde_spec = SandboxSpec {
            name: "tilde-probe".to_owned(),
            source: "local".to_owned(),
            cpus: 1,
            memory_mb: 256,
            from_snapshot: false,
            preview_port: None,
            workdir: Some("~".to_owned()),
        };
        let _ = provider.create(&tilde_spec)?;
        let pwd = provider.run("tilde-probe", &["pwd"], Duration::from_secs(5))?;
        assert_eq!(pwd.code, 0);
        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(pwd.stdout.trim(), home);
        }
        provider.stop("tilde-probe")?;
        provider.remove("tilde-probe")?;

        // Missing workdir must fail during create() before any sandbox dir is created.
        let missing_spec = SandboxSpec {
            name: "missing-wd-probe".to_owned(),
            source: "local".to_owned(),
            cpus: 1,
            memory_mb: 256,
            from_snapshot: false,
            preview_port: None,
            workdir: Some("/nonexistent/fleet-workdir-check".to_owned()),
        };
        let Err(err) = provider.create(&missing_spec) else {
            return Err("missing workdir must be rejected at create()".into());
        };
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
        assert_eq!(provider.state("missing-wd-probe")?, SandboxState::Missing);
        Ok(())
    }

    #[test]
    fn ssh_create_script_validates_workdir_before_mkdir() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let missing_sb = root.path().join("sb-missing");
        let missing_script = build_ssh_create_script(
            &missing_sb.to_string_lossy(),
            Some("/nonexistent/app-remote-path"),
            4,
            "worker-b",
        );
        let out = Transport::Local.run(
            &["sh", "-c", &missing_script],
            None,
            None,
            Duration::from_secs(5),
        )?;
        assert_eq!(out.code, 2, "missing remote workdir must exit 2");
        assert!(
            out.stderr.contains("does not exist on host worker-b"),
            "expected actionable host/path message, got: {}",
            out.stderr
        );
        assert!(
            !missing_sb.exists(),
            "failed create() must not leave a sandbox dir behind"
        );

        let ok_sb = root.path().join("sb-ok");
        let ok_script = build_ssh_create_script(&ok_sb.to_string_lossy(), Some("~"), 4, "worker-b");
        let ok_out = Transport::Local.run(
            &["sh", "-c", &ok_script],
            None,
            None,
            Duration::from_secs(5),
        )?;
        assert_eq!(
            ok_out.code, 0,
            "tilde workdir must resolve to $HOME: {}",
            ok_out.stderr
        );
        assert!(ok_sb.join("work").is_dir());
        assert_eq!(
            std::fs::read_to_string(ok_sb.join(".sandbox-workdir"))?,
            "~"
        );
        assert_eq!(std::fs::read_to_string(ok_sb.join(".sandbox-cpus"))?, "4");
        Ok(())
    }

    #[test]
    fn ssh_sandbox_applies_cpu_quota_and_weight_and_exports_dotnet_hygiene()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let fake_bin = root.path().join("bin");
        std::fs::create_dir_all(&fake_bin)?;
        let log_file = root.path().join("systemd-run.args");
        let shim = fake_bin.join("systemd-run");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> {}\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                   if [ \"$1\" = \"--\" ]; then shift; break; fi\n\
                   shift\n\
                 done\n\
                 exec \"$@\"\n",
                crate::transport::shell_quote(&log_file.to_string_lossy())
            ),
        )?;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
        let path_env = format!(
            "{}:{}",
            fake_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        // 1. cpus = 4 -> .sandbox-cpus persists "4" and systemd-run gets CPUQuota=400% + CPUWeight=50.
        let sb_capped = root.path().join("sb-capped");
        let create_capped = build_ssh_create_script(&sb_capped.to_string_lossy(), None, 4, "mini1");
        let capped_create_out = std::process::Command::new("sh")
            .args(["-c", &create_capped])
            .env("HOME", root.path())
            .output()?;
        assert!(
            capped_create_out.status.success(),
            "create failed: {capped_create_out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(sb_capped.join(".sandbox-cpus"))?,
            "4"
        );

        let run_capped = build_ssh_run_script(
            &sb_capped.to_string_lossy(),
            &[
                "sh",
                "-c",
                r#"printf '%s:%s' "$DOTNET_CLI_USE_MSBUILD_SERVER" "$UseSharedCompilation""#,
            ],
            Duration::from_secs(60),
        );
        let capped_run_out = std::process::Command::new("sh")
            .args(["-c", &run_capped])
            .env("HOME", root.path())
            .env("PATH", &path_env)
            .env_remove("DOTNET_CLI_USE_MSBUILD_SERVER")
            .env_remove("UseSharedCompilation")
            .output()?;
        assert!(
            capped_run_out.status.success(),
            "run failed: stderr={}",
            String::from_utf8_lossy(&capped_run_out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&capped_run_out.stdout), "0:false");
        let capped_log = std::fs::read_to_string(&log_file)?;
        assert!(
            capped_log.contains("-p CPUQuota=400% -p CPUWeight=50"),
            "expected CPUQuota=400% and CPUWeight=50 in systemd-run args: {capped_log}"
        );

        // 2. cpus = 0 -> no .sandbox-cpus and systemd-run omits CPUQuota/CPUWeight.
        std::fs::write(&log_file, "")?;
        let sb_uncapped = root.path().join("sb-uncapped");
        let create_uncapped =
            build_ssh_create_script(&sb_uncapped.to_string_lossy(), None, 0, "mini1");
        let uncapped_create_out = std::process::Command::new("sh")
            .args(["-c", &create_uncapped])
            .env("HOME", root.path())
            .output()?;
        assert!(uncapped_create_out.status.success());
        assert!(!sb_uncapped.join(".sandbox-cpus").exists());

        let run_uncapped = build_ssh_run_script(
            &sb_uncapped.to_string_lossy(),
            &["true"],
            Duration::from_secs(60),
        );
        let uncapped_run_out = std::process::Command::new("sh")
            .args(["-c", &run_uncapped])
            .env("HOME", root.path())
            .env("PATH", &path_env)
            .output()?;
        assert!(uncapped_run_out.status.success());
        let uncapped_log = std::fs::read_to_string(&log_file)?;
        assert!(
            !uncapped_log.contains("CPUQuota="),
            "cpus=0 must not set CPUQuota: {uncapped_log}"
        );
        Ok(())
    }

    #[test]
    fn browser_profile_preserves_job_arguments() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join(".local/share/fleet/browser");
        std::fs::create_dir_all(&dir)?;
        std::os::unix::fs::symlink("/bin/true", dir.join("chromium"))?;
        let out = std::process::Command::new("sh")
            .args([
                "-c",
                BROWSER_ENV,
                "job",
                "sh",
                "-c",
                r#"printf '%s:%s' "$PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH" "$1""#,
                "job",
                "a b;$",
            ])
            .env("HOME", root.path())
            .env_remove("PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH")
            .output()?;
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout)?,
            format!("{}/chromium:a b;$", dir.display())
        );
        Ok(())
    }

    #[test]
    fn ssh_run_script_propagates_timeout_to_remote_measure_and_local_scope_caps_cpus() {
        let script = build_ssh_run_script("/tmp/sb", &["echo", "hi"], Duration::from_secs(420));
        assert!(
            script.contains("FLEET_MEASURE_TIMEOUT_SECS=420"),
            "missing timeout env propagation in: {script}"
        );

        let scoped = build_local_scoped_argv(2, &["echo", "hi"], true);
        assert_eq!(
            scoped,
            vec![
                "systemd-run",
                "--user",
                "--scope",
                "--collect",
                "--quiet",
                "--expand-environment=no",
                "--property=KillMode=control-group",
                "-p",
                "CPUQuota=200%",
                "-p",
                "CPUWeight=20",
                "--",
                "echo",
                "hi"
            ]
        );
        let unscoped = build_local_scoped_argv(2, &["echo", "hi"], false);
        assert_eq!(unscoped, vec!["echo", "hi"]);
        assert!(
            script.contains("--expand-environment=no")
                && script.contains("KillMode=control-group")
                && script.contains("setsid"),
            "remote ssh script must disable systemd argv env expansion and enforce cgroup or setsid teardown: {script}"
        );
    }

    #[test]
    fn local_sandbox_preserves_shell_parameter_expansions_under_systemd_scope()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let provider = LocalDirSandboxProvider::new(dir.path());
        let spec = SandboxSpec {
            name: "param-expansion-probe".to_owned(),
            source: "local".to_owned(),
            cpus: 1,
            memory_mb: 256,
            from_snapshot: false,
            preview_port: None,
            workdir: None,
        };
        let _ = provider.create(&spec)?;
        let out = provider.run(
            "param-expansion-probe",
            &[
                "sh",
                "-c",
                r#"printf '%s:%s' "${1##*/}" "${2%/package.json}""#,
                "_",
                "a/b",
                "ui/package.json",
            ],
            Duration::from_secs(10),
        )?;
        assert_eq!(out.code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout, "b:ui");
        assert!(
            !out.stderr.contains("Invalid environment variable name"),
            "systemd-run corrupted shell parameter expansion: {}",
            out.stderr
        );
        provider.stop("param-expansion-probe")?;
        provider.remove("param-expansion-probe")?;
        Ok(())
    }

    #[test]
    fn local_sandbox_exit_kills_orphaned_grandchild_processes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let provider = LocalDirSandboxProvider::new(dir.path());
        let spec = SandboxSpec {
            name: "teardown-probe".to_owned(),
            source: "local".to_owned(),
            cpus: 1,
            memory_mb: 256,
            from_snapshot: false,
            preview_port: None,
            workdir: None,
        };
        let _ = provider.create(&spec)?;
        let pid_file = dir.path().join("grandchild.pid");
        let cmd = format!(
            "sleep 120 </dev/null >/dev/null 2>&1 & printf '%s' \"$!\" > {} && printf '%s:%s' \"$DOTNET_CLI_USE_MSBUILD_SERVER\" \"$DOTNET_CLI_TELEMETRY_OPTOUT\"",
            crate::transport::shell_quote(&pid_file.to_string_lossy())
        );
        let out = provider.run(
            "teardown-probe",
            &["sh", "-c", &cmd],
            Duration::from_secs(10),
        )?;
        assert_eq!(out.code, 0);
        assert_eq!(out.stdout, "0:1");

        let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)?.trim().parse()?;
        // Wait briefly for OS signal delivery and verify grandchild is completely gone.
        let mut alive = true;
        for _ in 0..20 {
            let status = std::process::Command::new("kill")
                .args(["-0", &grandchild_pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            if !status.success() {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !alive,
            "orphaned grandchild pid {grandchild_pid} survived sandbox exit"
        );
        provider.stop("teardown-probe")?;
        provider.remove("teardown-probe")?;
        Ok(())
    }

    #[test]
    fn ssh_run_script_records_and_cleans_sandbox_pid_without_tail_exec() {
        let script = build_ssh_run_script("/tmp/sb", &["echo", "hi"], Duration::from_secs(60));
        assert!(
            script.contains("printf '%s\\n' \"$$\" > \"/tmp/sb/.sandbox-pid\""),
            "expected .sandbox-pid recording in script: {script}"
        );
        assert!(
            script.contains("rm -f \"/tmp/sb/.sandbox-pid\""),
            "expected .sandbox-pid cleanup in script: {script}"
        );
        assert!(
            !script.contains("exec sh -c"),
            "script must not tail-call exec before .sandbox-pid cleanup: {script}"
        );
    }
}
