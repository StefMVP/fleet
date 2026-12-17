use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("command spawn failed ({program}): {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("command timed out after {timeout_secs}s: {program}")]
    Timeout { program: String, timeout_secs: u64 },
    #[error("command exited with status {code}: {stderr}")]
    Failed { code: i32, stderr: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub peak_memory_mb: Option<u64>,
    pub peak_cpus: Option<f64>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub enum Transport {
    Local,
    Ssh {
        host: String,
        control_dir: PathBuf,
        extra_opts: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SshMuxMode {
    SharedControlMaster,
    DedicatedChannel,
}

impl Transport {
    /// Creates a dedicated non-multiplexed SSH transport (`ControlMaster=no`, `ControlPath=none`)
    /// for long-running remote jobs so they never exhaust the shared `ControlMaster` `MaxSessions` cap.
    pub fn ssh_dedicated(host: impl Into<String>) -> Self {
        Self::Ssh {
            host: host.into(),
            control_dir: PathBuf::new(),
            extra_opts: vec![
                "-o".to_owned(),
                "ControlMaster=no".to_owned(),
                "-o".to_owned(),
                "ControlPath=none".to_owned(),
            ],
        }
    }

    fn ssh_mux_mode(extra_opts: &[String]) -> SshMuxMode {
        let dedicated = extra_opts
            .iter()
            .any(|opt| opt.eq_ignore_ascii_case("ControlMaster=no"));
        if dedicated {
            SshMuxMode::DedicatedChannel
        } else {
            SshMuxMode::SharedControlMaster
        }
    }

    fn build_command(&self, program: &str, tail: &[&str], cwd: Option<&Path>) -> Command {
        match self {
            Self::Local => {
                let mut cmd = Command::new(program);
                cmd.args(tail);
                if let Some(dir) = cwd {
                    cmd.current_dir(dir);
                }
                cmd
            }
            Self::Ssh {
                host,
                control_dir,
                extra_opts,
            } => {
                let mut cmd = Command::new("ssh");
                cmd.args([
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ConnectTimeout=8",
                    "-o",
                    "ServerAliveInterval=15",
                    "-o",
                    "ServerAliveCountMax=3",
                ]);
                match Self::ssh_mux_mode(extra_opts) {
                    SshMuxMode::SharedControlMaster => {
                        let _ = std::fs::create_dir_all(control_dir);
                        let control_path = control_dir.join("%C");
                        cmd.args([
                            "-o",
                            "ControlMaster=auto",
                            "-o",
                            "ControlPersist=60",
                            "-o",
                            &format!("ControlPath={}", control_path.display()),
                        ]);
                    }
                    SshMuxMode::DedicatedChannel => {}
                }
                for opt in extra_opts {
                    cmd.arg(opt);
                }
                cmd.arg(host);
                let mut full = Vec::with_capacity(tail.len() + 1);
                full.push(shell_quote(program));
                full.extend(tail.iter().map(|tok| shell_quote(tok)));
                cmd.arg(full.join(" "));
                cmd
            }
        }
    }

    pub fn run(
        &self,
        command: &[&str],
        cwd: Option<&Path>,
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<CommandOutput, TransportError> {
        let Some((program, tail)) = command.split_first() else {
            return Err(TransportError::Failed {
                code: 2,
                stderr: "empty command argv".to_owned(),
            });
        };

        let mut cmd = self.build_command(program, tail, cwd);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let mut child = {
            let mut attempts = 0_u8;
            loop {
                match cmd.spawn() {
                    Ok(c) => break c,
                    Err(source) if source.raw_os_error() == Some(26) && attempts < 5 => {
                        attempts += 1;
                        std::thread::sleep(Duration::from_millis(20 * u64::from(attempts)));
                    }
                    Err(source) => {
                        return Err(TransportError::Spawn {
                            program: (*program).to_owned(),
                            source,
                        });
                    }
                }
            }
        };

        if let Some(bytes) = stdin_bytes
            && let Some(mut stdin) = child.stdin.take()
        {
            let _ = stdin.write_all(bytes);
        }

        let stdout_handle = spawn_pipe_reader(child.stdout.take());
        let stderr_handle = spawn_pipe_reader(child.stderr.take());

        let start = Instant::now();
        let root_pid = matches!(self, Self::Local).then(|| child.id());
        let (mut peak_rss_kb, mut max_cpu_ticks) = root_pid.map_or((0, 0), sample_proc_tree);
        loop {
            if let Some(pid) = root_pid {
                let (rss_kb, cpu_ticks) = sample_proc_tree(pid);
                peak_rss_kb = peak_rss_kb.max(rss_kb);
                max_cpu_ticks = max_cpu_ticks.max(cpu_ticks);
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let elapsed = start.elapsed();
                    let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                    if let Some(pid) = root_pid {
                        kill_process_group_by_pid(pid);
                    }
                    let (stdout_bytes, stderr_bytes) =
                        join_pipe_readers(stdout_handle, stderr_handle);
                    let peak_memory_mb = (peak_rss_kb > 0).then(|| peak_rss_kb.div_ceil(1024));
                    let peak_cpus = compute_peak_cpus(root_pid.is_some(), max_cpu_ticks, elapsed);
                    return Ok(CommandOutput {
                        code: status.code().unwrap_or(-1),
                        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
                        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
                        peak_memory_mb,
                        peak_cpus,
                        duration_ms,
                    });
                }
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        terminate_process_group(&mut child);
                        drop(stdout_handle);
                        drop(stderr_handle);
                        return Err(TransportError::Timeout {
                            program: (*program).to_owned(),
                            timeout_secs: timeout.as_secs(),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(source) => {
                    terminate_process_group(&mut child);
                    drop(stdout_handle);
                    drop(stderr_handle);
                    return Err(TransportError::Spawn {
                        program: (*program).to_owned(),
                        source,
                    });
                }
            }
        }
    }
}

fn kill_process_group_by_pid(pid: u32) {
    #[cfg(unix)]
    {
        let group_target = format!("-{pid}");
        let _ = Command::new("kill")
            .args(["-TERM", "--", &group_target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("kill")
            .args(["-KILL", "--", &group_target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

fn terminate_process_group(child: &mut std::process::Child) {
    kill_process_group_by_pid(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    pipe.map(|mut reader| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf);
            buf
        })
    })
}

fn join_pipe_readers(
    stdout: Option<std::thread::JoinHandle<Vec<u8>>>,
    stderr: Option<std::thread::JoinHandle<Vec<u8>>>,
) -> (Vec<u8>, Vec<u8>) {
    let out = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let err = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    (out, err)
}

fn compute_peak_cpus(is_local: bool, max_cpu_ticks: u64, elapsed: Duration) -> Option<f64> {
    if !is_local || max_cpu_ticks == 0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let cpu_secs = (max_cpu_ticks as f64) / 100.0;
    let wall_secs = elapsed.as_secs_f64().max(0.05);
    Some(((cpu_secs / wall_secs) * 100.0).round() / 100.0)
}

/// Samples aggregate memory (kB) and cumulative CPU ticks across `root_pid` and all descendants
/// via Linux `/proc` without unsafe code or external binaries.
fn sample_proc_tree(root_pid: u32) -> (u64, u64) {
    let mut stack = vec![root_pid];
    let mut visited = std::collections::BTreeSet::new();
    let mut total_rss_kb = 0_u64;
    let mut total_hwm_kb = 0_u64;
    let mut total_ticks = 0_u64;

    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            let mut rss = 0_u64;
            let mut hwm = 0_u64;
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    rss = parse_kb_value(rest);
                } else if let Some(rest) = line.strip_prefix("VmHWM:") {
                    hwm = parse_kb_value(rest);
                }
            }
            total_rss_kb = total_rss_kb.saturating_add(rss);
            total_hwm_kb = total_hwm_kb.saturating_add(hwm.max(rss));
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(close_idx) = stat.rfind(')')
        {
            let fields: Vec<&str> = stat[close_idx + 1..].split_whitespace().collect();
            // After ") ", field 0 is state (field 3), so utime (14) = idx 11, stime (15) = idx 12,
            // cutime (16) = idx 13, cstime (17) = idx 14.
            for idx in [11_usize, 12, 13, 14] {
                if let Some(val) = fields.get(idx).and_then(|s| s.parse::<u64>().ok()) {
                    total_ticks = total_ticks.saturating_add(val);
                }
            }
        }
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for entry in tasks.flatten() {
                let children_path = entry.path().join("children");
                if let Ok(raw) = std::fs::read_to_string(children_path) {
                    for tok in raw.split_whitespace() {
                        if let Ok(child_pid) = tok.parse::<u32>() {
                            stack.push(child_pid);
                        }
                    }
                }
            }
        }
    }

    (total_rss_kb.max(total_hwm_kb), total_ticks)
}

fn parse_kb_value(raw: &str) -> u64 {
    raw.split_whitespace()
        .next()
        .and_then(|tok| tok.parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn shell_quote(raw: &str) -> String {
    if raw.is_empty() {
        return "''".to_owned();
    }
    if raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'='))
    {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_drains_output_larger_than_pipe_buffer_without_deadlock()
    -> Result<(), Box<dyn std::error::Error>> {
        // 256 KiB to stdout + 256 KiB to stderr exceeds Linux's 64 KiB pipe buffer 4x over.
        let out = Transport::Local.run(
            &[
                "python3",
                "-c",
                "import sys; sys.stdout.write('A'*262144); sys.stderr.write('B'*262144)",
            ],
            None,
            None,
            Duration::from_secs(5),
        )?;
        assert_eq!(out.code, 0);
        assert_eq!(out.stdout.len(), 262_144);
        assert_eq!(out.stderr.len(), 262_144);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_descendant_process_group_without_pipe_deadlock()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!(
            "python3 -c 'import os,time; open({:?}, \"w\").write(str(os.getpid())); time.sleep(30)' & wait",
            pid_file.to_string_lossy()
        );
        let started = Instant::now();
        let res = Transport::Local.run(
            &["sh", "-c", &script],
            None,
            None,
            Duration::from_millis(350),
        );
        let elapsed = started.elapsed();
        assert!(
            matches!(res, Err(TransportError::Timeout { .. })),
            "expected timeout, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "timeout must not deadlock on grandchild stdout pipe, took {elapsed:?}"
        );
        if let Ok(raw) = std::fs::read_to_string(&pid_file)
            && let Ok(gpid) = raw.trim().parse::<u32>()
        {
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                !std::path::Path::new(&format!("/proc/{gpid}")).exists(),
                "grandchild pid {gpid} survived process-group timeout kill"
            );
        }
        Ok(())
    }

    #[test]
    fn ssh_dedicated_disables_control_master_and_shared_enables_it() {
        let dedicated = Transport::ssh_dedicated("worker-host");
        let dedicated_cmd = dedicated.build_command("echo", &["ok"], None);
        let dedicated_args: Vec<String> = dedicated_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            dedicated_args.iter().any(|a| a == "ControlMaster=no"),
            "dedicated SSH transport must set ControlMaster=no: {dedicated_args:?}"
        );
        assert!(
            dedicated_args.iter().any(|a| a == "ControlPath=none"),
            "dedicated SSH transport must set ControlPath=none: {dedicated_args:?}"
        );
        assert!(
            !dedicated_args.iter().any(|a| a == "ControlMaster=auto"),
            "dedicated SSH transport must not emit ControlMaster=auto: {dedicated_args:?}"
        );

        let shared = Transport::Ssh {
            host: "worker-host".to_owned(),
            control_dir: std::path::PathBuf::from("/tmp/fleet-ssh-test"),
            extra_opts: Vec::new(),
        };
        let shared_cmd = shared.build_command("echo", &["ok"], None);
        let shared_args: Vec<String> = shared_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            shared_args.iter().any(|a| a == "ControlMaster=auto"),
            "shared SSH transport must set ControlMaster=auto: {shared_args:?}"
        );
    }
}
