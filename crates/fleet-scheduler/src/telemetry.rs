use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleet_adapters::transport::Transport;
use fleet_core::config::{BackendConfig, BackendRole};
use fleet_core::scheduler::{BackendAvailability, BackendTelemetry, DEFAULT_TEMP_CRIT_C};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostMetrics {
    pub total_memory_mb: u64,
    pub available_memory_mb: u64,
    pub cpu_pct: f64,
    pub load1: f64,
    pub load5: f64,
    pub load15: f64,
    pub cpu_pressure: f64,
    pub memory_pressure: f64,
    pub io_pressure: f64,
    pub disk_total_mb: u64,
    pub disk_free_mb: u64,
    pub temp_c: Option<f64>,
    #[serde(default)]
    pub temp_crit_c: Option<f64>,
    #[serde(default)]
    pub throttle_count: Option<u64>,
    pub vm_resident_mb: BTreeMap<String, u64>,
}

const CPU_SAMPLE_INTERVAL: Duration = Duration::from_millis(150);

/// Reads live Linux host counters natively (procfs + sysfs + `df`) without spawning Python.
pub fn collect_local_host_metrics(state_dir: &Path) -> Result<HostMetrics, String> {
    let stat_start = Instant::now();
    let cpu_before = read_proc_stat_cpu();

    let meminfo =
        std::fs::read_to_string("/proc/meminfo").map_err(|e| format!("read /proc/meminfo: {e}"))?;
    let total_memory_mb = parse_meminfo_mb(&meminfo, "MemTotal:").unwrap_or(0);
    let available_memory_mb = parse_meminfo_mb(&meminfo, "MemAvailable:").unwrap_or(0);

    let cpu_pressure = read_psi_avg10("/proc/pressure/cpu", "some");
    let memory_pressure = read_psi_avg10("/proc/pressure/memory", "full");
    let io_pressure = read_psi_avg10("/proc/pressure/io", "full");
    let loads = read_loadavg();
    let (disk_total_mb, disk_free_mb) = read_disk_mb(state_dir);
    let (temp_c, temp_crit_c) = read_cpu_temp_and_crit_c();
    let throttle_count = read_package_throttle_count();
    let vm_resident_mb = scan_microsandbox_vm_rss();

    if cpu_before.is_some()
        && let Some(remaining) = CPU_SAMPLE_INTERVAL.checked_sub(stat_start.elapsed())
    {
        std::thread::sleep(remaining);
    }
    let cpu_after = read_proc_stat_cpu();
    let cpu_pct = cpu_before
        .zip(cpu_after)
        .and_then(|(a, b)| proc_stat_cpu_pct(a, b))
        .unwrap_or_else(|| load_to_cpu_pct(loads[0]));

    Ok(HostMetrics {
        total_memory_mb,
        available_memory_mb,
        cpu_pct,
        load1: loads[0],
        load5: loads[1],
        load15: loads[2],
        cpu_pressure,
        memory_pressure,
        io_pressure,
        disk_total_mb,
        disk_free_mb,
        temp_c,
        temp_crit_c,
        throttle_count,
        vm_resident_mb,
    })
}

/// Collects live telemetry for a single backend (local natively, or remote via multiplexed SSH).
/// Never panics or hangs; offline hosts return `online: false` within bounded timeout.
pub fn probe_backend(
    name: &str,
    cfg: &BackendConfig,
    role: BackendRole,
    state_dir: &Path,
    control_dir: &Path,
    draining: bool,
) -> BackendTelemetry {
    let caps: BTreeSet<String> = cfg.capabilities.iter().cloned().collect();
    let started = Instant::now();
    let probe = match &cfg.ssh {
        None => collect_local_host_metrics(state_dir),
        Some(host) => probe_remote_host_metrics(host, control_dir),
    };
    let raw_elapsed_ms = started.elapsed().as_millis();
    let rtt_ms = u32::try_from(if cfg.ssh.is_some() {
        raw_elapsed_ms.saturating_sub(CPU_SAMPLE_INTERVAL.as_millis())
    } else {
        raw_elapsed_ms
    })
    .ok();

    match probe {
        Ok(m) => BackendTelemetry {
            name: name.to_owned(),
            availability: BackendAvailability::from_flags(cfg.enabled, true, draining),
            role,
            budget_cpus: cfg.cpus,
            used_cpus: 0,
            budget_memory_mb: cfg.memory_mb,
            used_memory_mb: 0,
            used_jobs: 0,
            max_jobs: cfg.max_jobs,
            host_reserve_mb: cfg.host_reserve_mb,
            total_memory_mb: m.total_memory_mb,
            available_memory_mb: m.available_memory_mb,
            starting_unresident_mb: 0,
            cpu_pct: m.cpu_pct,
            load1: m.load1,
            load5: m.load5,
            load15: m.load15,
            cpu_pressure: m.cpu_pressure,
            memory_pressure: m.memory_pressure,
            io_pressure: m.io_pressure,
            disk_total_mb: m.disk_total_mb,
            disk_free_mb: m.disk_free_mb,
            temp_c: m.temp_c,
            temp_crit_c: m.temp_crit_c,
            temp_warn_c: cfg.temp_warn_c,
            temp_crit_override_c: cfg.temp_crit_c,
            throttle_count: m.throttle_count,
            ssh_rtt_ms: if cfg.ssh.is_some() { rtt_ms } else { Some(0) },
            capabilities: caps,
            warm_bases: BTreeSet::new(),
        },
        Err(_) => BackendTelemetry {
            name: name.to_owned(),
            availability: BackendAvailability::from_flags(cfg.enabled, false, draining),
            role,
            budget_cpus: cfg.cpus,
            used_cpus: 0,
            budget_memory_mb: cfg.memory_mb,
            used_memory_mb: 0,
            used_jobs: 0,
            max_jobs: cfg.max_jobs,
            host_reserve_mb: cfg.host_reserve_mb,
            total_memory_mb: 0,
            available_memory_mb: 0,
            starting_unresident_mb: 0,
            cpu_pct: 0.0,
            load1: 0.0,
            load5: 0.0,
            load15: 0.0,
            cpu_pressure: 0.0,
            memory_pressure: 0.0,
            io_pressure: 0.0,
            disk_total_mb: 0,
            disk_free_mb: 0,
            temp_c: None,
            temp_crit_c: None,
            temp_warn_c: cfg.temp_warn_c,
            temp_crit_override_c: cfg.temp_crit_c,
            throttle_count: None,
            ssh_rtt_ms: None,
            capabilities: caps,
            warm_bases: BTreeSet::new(),
        },
    }
}

/// Merges authoritative `backend_warm_bases` from SQLite into telemetry snapshots
/// (replacing stale sets so cached telemetry files and live snapshots stay consistent).
pub fn merge_warm_bases(
    telemetry: &mut [BackendTelemetry],
    warm_bases: &BTreeMap<String, BTreeSet<String>>,
) {
    for node in telemetry {
        node.warm_bases.clear();
        if let Some(bases) = warm_bases.get(&node.name) {
            node.warm_bases.extend(bases.iter().cloned());
        }
    }
}

/// Probes all configured backends in parallel so one slow remote host never stalls the fleet.
pub fn probe_all_backends(
    backends: &BTreeMap<String, BackendConfig>,
    state_dir: &Path,
    control_dir: &Path,
    draining: &BTreeSet<String>,
) -> Vec<BackendTelemetry> {
    let has_remote_peers = backends.values().any(|b| b.enabled && b.ssh.is_some());
    std::thread::scope(|scope| {
        let handles: Vec<_> = backends
            .iter()
            .map(|(name, cfg)| {
                let is_draining = draining.contains(name);
                let role = cfg.effective_role(has_remote_peers);
                scope.spawn(move || {
                    probe_backend(name, cfg, role, state_dir, control_dir, is_draining)
                })
            })
            .collect();
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            if let Ok(row) = handle.join() {
                out.push(row);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    })
}

const REMOTE_SHELL_PROBE: &str = r#"s1=$(awk '/^cpu /{print $2+$3+$4+$5+$6+$7+$8+$9, $5+$6; exit}' /proc/stat 2>/dev/null || true)
awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} END{printf "%d %d\n", t/1024, a/1024}' /proc/meminfo
awk '/^some /{for(i=1;i<=NF;i++) if($i~/^avg10=/){sub("avg10=","",$i); print $i; exit}}' /proc/pressure/cpu 2>/dev/null || echo 0
awk '/^full /{for(i=1;i<=NF;i++) if($i~/^avg10=/){sub("avg10=","",$i); print $i; exit}}' /proc/pressure/memory 2>/dev/null || echo 0
awk '/^full /{for(i=1;i<=NF;i++) if($i~/^avg10=/){sub("avg10=","",$i); print $i; exit}}' /proc/pressure/io 2>/dev/null || echo 0
df -Pk "$HOME" | awk 'NR==2{printf "%d %d\n", $2/1024, $4/1024}'
awk '{print $1, $2, $3}' /proc/loadavg
nproc
for d in /sys/class/hwmon/hwmon*; do
  n=$(cat "$d/name" 2>/dev/null || true)
  case "$n" in coretemp|k10temp|zenpower|acpitz)
    for f in "$d"/temp*_input; do [ -r "$f" ] && printf "in %s\n" "$(cat "$f" 2>/dev/null)"; done
    for f in "$d"/temp*_crit; do [ -r "$f" ] && printf "cr %s\n" "$(cat "$f" 2>/dev/null)"; done
    for f in "$d"/temp*_max; do [ -r "$f" ] && printf "mx %s\n" "$(cat "$f" 2>/dev/null)"; done ;;
  esac
done | awk 'BEGIN{t=0;c=0;m=0} $1=="in"{v=$2/1000; if(v>t && v<130) t=v} $1=="cr"{v=$2/1000; if(v>=60 && v<=140 && (c==0 || v>c)) c=v} $1=="mx"{v=$2/1000; if(v>=60 && v<=140 && (m==0 || v>m)) m=v} END{crit=(c>0?c:(m>0?m:0)); if(t>0 && crit>0) printf "%.1f %.1f\n", t, crit; else if(t>0) printf "%.1f none\n", t; else print "none none"}'
cat /sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_count 2>/dev/null || echo none
sleep 0.15
s2=$(awk '/^cpu /{print $2+$3+$4+$5+$6+$7+$8+$9, $5+$6; exit}' /proc/stat 2>/dev/null || true)
printf '%s %s\n' "$s1" "$s2" | awk 'NF==4 && $3>$1 {dt=$3-$1; di=$4-$2; if(di<0) di=0; b=dt-di; if(b<0) b=0; printf "%.1f\n", (b*100.0)/dt; ok=1} END{if(!ok) print "none"}'"#;

fn probe_remote_host_metrics(host: &str, control_dir: &Path) -> Result<HostMetrics, String> {
    let transport = Transport::Ssh {
        host: host.to_owned(),
        control_dir: control_dir.to_path_buf(),
        extra_opts: Vec::new(),
    };
    let out = transport
        .run(
            &["sh", "-c", REMOTE_SHELL_PROBE],
            None,
            None,
            Duration::from_secs(6),
        )
        .map_err(|e| e.to_string())?;
    if out.code != 0 {
        return Err(out.stderr.trim().to_owned());
    }
    let lines: Vec<&str> = out.stdout.lines().map(str::trim).collect();
    if lines.len() < 7 {
        return Err(format!(
            "incomplete remote probe output ({} lines)",
            lines.len()
        ));
    }
    let mut mem_parts = lines[0].split_whitespace();
    let total_memory_mb = mem_parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let available_memory_mb = mem_parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let cpu_pressure = lines[1].parse::<f64>().unwrap_or(0.0).clamp(0.0, 100.0);
    let memory_pressure = lines[2].parse::<f64>().unwrap_or(0.0).clamp(0.0, 100.0);
    let io_pressure = lines[3].parse::<f64>().unwrap_or(0.0).clamp(0.0, 100.0);
    let mut disk_parts = lines[4].split_whitespace();
    let disk_total_mb = disk_parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let disk_free_mb = disk_parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let mut load_parts = lines[5].split_whitespace();
    let loads = [
        load_parts
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
        load_parts
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
        load_parts
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
    ];
    let cores = lines[6].parse::<f64>().unwrap_or(1.0).max(1.0);
    let fallback_cpu_pct = ((loads[0] / cores) * 100.0).clamp(0.0, 100.0);
    let cpu_pct = lines
        .get(9)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map_or(fallback_cpu_pct, |v| v.clamp(0.0, 100.0));
    let mut temp_parts = lines.get(7).copied().unwrap_or_default().split_whitespace();
    let temp_c = temp_parts
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| v > 0.0 && v < 130.0);
    let parsed_crit = temp_parts
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| (60.0..=140.0).contains(&v));
    let temp_crit_c = parsed_crit.or_else(|| temp_c.map(|_| DEFAULT_TEMP_CRIT_C));
    let throttle_count = lines.get(8).and_then(|s| s.trim().parse::<u64>().ok());

    Ok(HostMetrics {
        total_memory_mb,
        available_memory_mb,
        cpu_pct,
        load1: loads[0],
        load5: loads[1],
        load15: loads[2],
        cpu_pressure,
        memory_pressure,
        io_pressure,
        disk_total_mb,
        disk_free_mb,
        temp_c,
        temp_crit_c,
        throttle_count,
        vm_resident_mb: BTreeMap::new(),
    })
}

fn parse_meminfo_mb(meminfo: &str, key: &str) -> Option<u64> {
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

fn read_psi_avg10(path: &str, scope: &str) -> f64 {
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0.0;
    };
    for line in text.lines() {
        if line.starts_with(scope) {
            for field in line.split_whitespace().skip(1) {
                if let Some(val) = field.strip_prefix("avg10=")
                    && let Ok(parsed) = val.parse::<f64>()
                    && parsed.is_finite()
                {
                    return parsed.clamp(0.0, 100.0);
                }
            }
        }
    }
    0.0
}

fn read_loadavg() -> [f64; 3] {
    let raw = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut parts = raw.split_whitespace();
    [
        parts
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
        parts
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
        parts
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcStatCpu {
    total: u64,
    idle: u64,
}

fn parse_proc_stat_cpu(raw: &str) -> Option<ProcStatCpu> {
    let line = raw.lines().find(|l| l.starts_with("cpu "))?;
    let mut fields = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|s| s.parse::<u64>().ok());
    let user = fields.next()??;
    let nice = fields.next()??;
    let system = fields.next()??;
    let idle = fields.next()??;
    let iowait = fields.next().flatten().unwrap_or(0);
    let irq = fields.next().flatten().unwrap_or(0);
    let softirq = fields.next().flatten().unwrap_or(0);
    let steal = fields.next().flatten().unwrap_or(0);
    let total = user
        .saturating_add(nice)
        .saturating_add(system)
        .saturating_add(idle)
        .saturating_add(iowait)
        .saturating_add(irq)
        .saturating_add(softirq)
        .saturating_add(steal);
    let idle_all = idle.saturating_add(iowait);
    Some(ProcStatCpu {
        total,
        idle: idle_all,
    })
}

fn read_proc_stat_cpu() -> Option<ProcStatCpu> {
    let raw = std::fs::read_to_string("/proc/stat").ok()?;
    parse_proc_stat_cpu(&raw)
}

fn proc_stat_cpu_pct(before: ProcStatCpu, after: ProcStatCpu) -> Option<f64> {
    let delta_total = after.total.checked_sub(before.total)?;
    if delta_total == 0 {
        return None;
    }
    let delta_idle = after.idle.saturating_sub(before.idle);
    let busy = delta_total.saturating_sub(delta_idle);
    #[allow(clippy::cast_precision_loss)]
    let pct = ((busy as f64) / (delta_total as f64)) * 100.0;
    Some(pct.clamp(0.0, 100.0))
}

fn load_to_cpu_pct(load1: f64) -> f64 {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    #[allow(clippy::cast_precision_loss)]
    let pct = (load1 / (cores as f64)) * 100.0;
    pct.clamp(0.0, 100.0)
}

fn read_disk_mb(path: &Path) -> (u64, u64) {
    let mut cur = Some(path);
    let target = loop {
        match cur {
            Some(p) if p.exists() => break p.to_path_buf(),
            Some(p) => cur = p.parent(),
            None => break PathBuf::from("/"),
        }
    };
    let target_str = target.to_string_lossy();
    let Ok(out) = Transport::Local.run(
        &["df", "-Pk", &target_str],
        None,
        None,
        Duration::from_secs(3),
    ) else {
        return (0, 0);
    };
    let Some(line) = out.stdout.lines().nth(1) else {
        return (0, 0);
    };
    let mut cols = line.split_whitespace();
    let total_mb = cols
        .nth(1)
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024);
    let free_mb = cols
        .nth(1)
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024);
    (total_mb, free_mb)
}

fn read_cpu_temp_and_crit_c() -> (Option<f64>, Option<f64>) {
    let hwmon = Path::new("/sys/class/hwmon");
    let Ok(entries) = std::fs::read_dir(hwmon) else {
        return (None, None);
    };
    let mut best_temp: Option<f64> = None;
    let mut best_crit: Option<f64> = None;
    let mut best_max: Option<f64> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let name = std::fs::read_to_string(dir.join("name"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            name.as_str(),
            "coretemp" | "k10temp" | "zenpower" | "acpitz"
        ) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let fname = file.file_name();
            let fname_s = fname.to_string_lossy();
            if !fname_s.starts_with("temp") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(file.path()) else {
                continue;
            };
            let Ok(milli_c) = raw.trim().parse::<f64>() else {
                continue;
            };
            let c = milli_c / 1000.0;
            if fname_s.ends_with("_input") && c > 0.0 && c < 130.0 {
                best_temp = Some(best_temp.map_or(c, |prev| prev.max(c)));
            } else if fname_s.ends_with("_crit") && (60.0..=140.0).contains(&c) {
                best_crit = Some(best_crit.map_or(c, |prev| prev.max(c)));
            } else if fname_s.ends_with("_max") && (60.0..=140.0).contains(&c) {
                best_max = Some(best_max.map_or(c, |prev| prev.max(c)));
            }
        }
    }
    let crit = best_crit
        .or(best_max)
        .or_else(|| best_temp.map(|_| DEFAULT_TEMP_CRIT_C));
    (best_temp, crit)
}

fn read_package_throttle_count() -> Option<u64> {
    std::fs::read_to_string("/sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_count")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn scan_microsandbox_vm_rss() -> BTreeMap<String, u64> {
    let mut resident = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return resident;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(cmdline) = std::fs::read(dir.join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        if args.len() < 4 || !args[0].ends_with(b"/msb") || args[1] != b"machine" {
            continue;
        }
        let Some(pos) = args.iter().position(|&a| a == b"--name") else {
            continue;
        };
        let Some(name_bytes) = args.get(pos + 1) else {
            continue;
        };
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            continue;
        };
        if let Ok(status) = std::fs::read_to_string(dir.join("status"))
            && let Some(rss_mb) = parse_meminfo_mb(&status, "VmRSS:")
        {
            *resident.entry(name.to_owned()).or_insert(0) += rss_mb;
        }
    }
    resident
}

#[cfg(test)]
mod tests {
    use fleet_core::config::ThroughputConfig;
    use fleet_core::scheduler::classify_node_health;

    use super::*;

    #[test]
    fn real_linux_local_host_metrics_are_valid() -> Result<(), String> {
        let m = collect_local_host_metrics(Path::new("/tmp"))?;
        assert!(m.total_memory_mb > 0, "expected positive total RAM");
        assert!(m.available_memory_mb > 0, "expected positive available RAM");
        assert!(m.disk_total_mb > 0, "expected positive disk total");
        assert!(m.disk_free_mb > 0, "expected positive disk free");
        assert!((0.0..=100.0).contains(&m.cpu_pressure));
        assert!((0.0..=100.0).contains(&m.memory_pressure));
        let cfg = BackendConfig {
            provider: fleet_core::config::SandboxProviderKind::Local,
            role: None,
            cpus: 4,
            memory_mb: 8192,
            max_jobs: Some(4),
            host_reserve_mb: 2048,
            ssh: None,
            capabilities: vec!["docker".to_owned()],
            enabled: true,
            temp_warn_c: None,
            temp_crit_c: None,
        };
        let tel = probe_backend(
            "local",
            &cfg,
            BackendRole::Primary,
            Path::new("/tmp"),
            Path::new("/tmp"),
            false,
        );
        assert!(tel.is_online());
        let _ = classify_node_health(&tel, 0);
        let _ = ThroughputConfig::default();

        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let missing_nested = tmp.path().join("does-not-exist/yet");
        let (_, on_existing) = read_disk_mb(tmp.path());
        let (_, on_missing) = read_disk_mb(&missing_nested);
        assert!(on_missing > 0 && on_missing.abs_diff(on_existing) <= 1024);
        Ok(())
    }

    #[test]
    fn proc_stat_cpu_pct_computes_real_utilization_delta() {
        let before = parse_proc_stat_cpu(
            "cpu  1000 100 500 8000 400 0 0 0 0 0\ncpu0 500 50 250 4000 200 0 0 0 0 0\n",
        );
        let after = parse_proc_stat_cpu(
            "cpu  1300 100 651 8500 449 0 0 0 0 0\ncpu0 650 50 325 4250 225 0 0 0 0 0\n",
        );
        let pct = before.zip(after).and_then(|(a, b)| proc_stat_cpu_pct(a, b));
        // delta_total = 1000, delta_idle = 500 + 49 = 549, busy = 451 -> 45.1%
        assert!(
            pct.is_some_and(|v| (v - 45.1).abs() < 0.01),
            "expected ~45.1%, got {pct:?}"
        );
        assert_eq!(before.and_then(|b| proc_stat_cpu_pct(b, b)), None);
    }
}
