#!/usr/bin/env python3
"""Parallel local + SSH host CPU/GPU/Herdr-space usage sampler for the Omarchy Fleet bar plugin.

Self-contained (Python stdlib only). Samples all requested Fleet hosts in parallel over a fast
1.5s window and outputs a single-line JSON object keyed by host name.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import time
import tomllib

DEFAULT_SAMPLE_SEC = 1.5
SSH_CONNECT_TIMEOUT = 2
SSH_CMD_TIMEOUT = 6
FLEET_TOML_PATH = os.path.expanduser("~/.config/fleet/fleet.toml")
FLEET_DB_PATH = os.path.expanduser("~/.local/state/fleet/fleet.db")
HERDR_TERMINALS_PATH = os.path.expanduser("~/.local/state/herdr-core/default/terminals.json")
HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
INTERPRETERS = frozenset({
    "python", "python3", "node", "nodejs", "ruby", "perl", "bash", "sh", "zsh", "fish", "env", "uv",
})


def load_fleet_backends(toml_path: str = FLEET_TOML_PATH) -> dict[str, dict]:
    """Return enabled backends from fleet.toml as {name: config}."""
    try:
        with open(toml_path, "rb") as fh:
            data = tomllib.load(fh)
    except (OSError, tomllib.TOMLDecodeError):
        return {}
    backends = data.get("backends")
    if not isinstance(backends, dict):
        return {}
    out: dict[str, dict] = {}
    for name, cfg in backends.items():
        if not isinstance(name, str) or not HOST_RE.match(name):
            continue
        if isinstance(cfg, dict) and cfg.get("enabled", True):
            out[name] = cfg
    return out


def local_hostname() -> str:
    return socket.gethostname().split(".")[0] or "local"


def is_local_host(host: str, backends: dict[str, dict]) -> bool:
    if host in ("local", "localhost", local_hostname()):
        return True
    cfg = backends.get(host)
    if isinstance(cfg, dict) and not cfg.get("ssh"):
        return True
    return False


def clean_gpu_name(raw_name: str) -> str:
    name = raw_name.strip()
    for prefix in ("NVIDIA GeForce ", "NVIDIA Tesla ", "NVIDIA Quadro ", "NVIDIA "):
        if name.startswith(prefix):
            return name[len(prefix):].strip()
    return name


def clean_process_label(cmdline: list[str], comm: str) -> str:
    if cmdline:
        first_token = cmdline[0].strip().split()[0] if cmdline[0].strip() else ""
        first = os.path.basename(first_token)
        base = re.sub(r"^python3(?:\.\d+)?$", "python3", first)
        if base in INTERPRETERS:
            for arg in cmdline[1:]:
                arg_tok = arg.strip().split()[0] if arg.strip() else ""
                if not arg_tok or arg_tok.startswith("-"):
                    continue
                candidate = os.path.basename(arg_tok)
                if candidate:
                    return candidate[:40]
        if first and not first.startswith("-") and not first.endswith(".asar"):
            return first[:40]
    return (comm or "unknown")[:40]


def load_herdr_terminals(path: str = HERDR_TERMINALS_PATH) -> tuple[dict[int, dict], dict[str, dict]]:
    """Load live Herdr terminals into (pid_to_info, tid_to_info) maps."""
    pid_map: dict[int, dict] = {}
    tid_map: dict[str, dict] = {}
    try:
        with open(path, "r", encoding="utf-8") as fh:
            raw = json.load(fh)
    except (OSError, json.JSONDecodeError):
        return pid_map, tid_map

    terminals = raw.get("terminals") if isinstance(raw, dict) else None
    if not isinstance(terminals, dict):
        return pid_map, tid_map

    for key, entry in terminals.items():
        if not isinstance(entry, dict):
            continue
        labels = entry.get("labels") if isinstance(entry.get("labels"), dict) else {}
        where = str(labels.get("where") or "").strip()
        if where:
            space = where.split("/", 1)[0].strip()
        else:
            space = str(entry.get("name") or "").strip()
        address = str(entry.get("address") or key).strip()
        info = {
            "terminal": address,
            "space": space,
            "where": where,
            "name": str(entry.get("name") or "").strip(),
        }
        tid_map[address] = info
        tid_map[str(key)] = info

        if entry.get("state") == "live":
            pid = entry.get("pid")
            if isinstance(pid, int) and pid > 1:
                pid_map[pid] = info
            fg = entry.get("foreground")
            if isinstance(fg, dict):
                fg_pid = fg.get("pid")
                if isinstance(fg_pid, int) and fg_pid > 1 and fg_pid not in pid_map:
                    pid_map[fg_pid] = info
    return pid_map, tid_map


def read_proc_stat_total() -> tuple[int, int]:
    """Return (total_jiffies, idle_jiffies) from /proc/stat."""
    with open("/proc/stat", "r", encoding="utf-8") as fh:
        line = fh.readline()
    parts = line.split()
    if len(parts) < 5 or parts[0] != "cpu":
        return 0, 0
    vals = [int(x) for x in parts[1:] if x.isdigit()]
    total = sum(vals)
    idle = vals[3] + (vals[4] if len(vals) > 4 else 0)
    return total, idle


def read_proc_pids() -> dict[int, tuple[int, int, str]]:
    """Return {pid: (ppid, cpu_jiffies, comm)} for all readable /proc/<pid>/stat."""
    out: dict[int, tuple[int, int, str]] = {}
    try:
        entries = os.listdir("/proc")
    except OSError:
        return out
    for name in entries:
        if not name.isdigit():
            continue
        pid = int(name)
        try:
            with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace") as fh:
                raw = fh.read()
        except OSError:
            continue
        lparen = raw.find("(")
        rparen = raw.rfind(")")
        if lparen == -1 or rparen == -1 or rparen <= lparen:
            continue
        comm = raw[lparen + 1:rparen]
        fields = raw[rparen + 2:].split()
        if len(fields) < 13:
            continue
        try:
            ppid = int(fields[1])
            utime = int(fields[11])
            stime = int(fields[12])
        except ValueError:
            continue
        out[pid] = (ppid, utime + stime, comm)
    return out


def read_proc_cmdline(pid: int) -> list[str]:
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as fh:
            raw = fh.read()
        if not raw:
            return []
        return [part.decode("utf-8", errors="replace") for part in raw.split(b"\x00") if part]
    except OSError:
        return []


def read_proc_env_var(pid: int, key: str) -> str:
    prefix = (key + "=").encode("utf-8")
    try:
        with open(f"/proc/{pid}/environ", "rb") as fh:
            raw = fh.read()
        for item in raw.split(b"\x00"):
            if item.startswith(prefix):
                return item[len(prefix):].decode("utf-8", errors="replace").strip()
    except OSError:
        pass
    return ""


def read_proc_cgroup(pid: int) -> str:
    try:
        with open(f"/proc/{pid}/cgroup", "r", encoding="utf-8", errors="replace") as fh:
            return fh.read()
    except OSError:
        return ""


def attribute_pid_to_herdr(
    pid: int,
    ppid_map: dict[int, int],
    pid_map: dict[int, dict],
    tid_map: dict[str, dict],
    env_reader=read_proc_env_var,
) -> tuple[str, str]:
    """Return (space, terminal_id) for pid via ancestor walk or HC_TERMINAL_ID fallback."""
    cur = pid
    seen: set[int] = set()
    for _ in range(64):
        if cur <= 1 or cur in seen:
            break
        seen.add(cur)
        info = pid_map.get(cur)
        if info is not None:
            return info.get("space", ""), info.get("terminal", "")
        nxt = ppid_map.get(cur)
        if nxt is None or nxt == cur:
            break
        cur = nxt

    tid = env_reader(pid, "HC_TERMINAL_ID")
    if tid:
        info = tid_map.get(tid)
        if info is not None:
            return info.get("space", ""), info.get("terminal", tid)
        return "", tid
    return "", ""


def parse_nvidia_smi_outputs(
    gpu_csv: str,
    compute_csv: str,
    pmon_out: str,
    proc_name_lookup=None,
    space_lookup=None,
) -> dict:
    """Parse nvidia-smi summary, compute-apps, and pmon outputs into structured GPU data."""
    gpu_lines = [line.strip() for line in gpu_csv.splitlines() if line.strip()]
    if not gpu_lines:
        return {"available": False, "processes": []}

    parts = [p.strip() for p in gpu_lines[0].split(",")]
    if len(parts) < 5:
        return {"available": False, "processes": []}

    def to_int(val: str) -> int:
        try:
            return int(round(float(val)))
        except (TypeError, ValueError):
            return 0

    name = clean_gpu_name(parts[0])
    util_pct = max(0, min(100, to_int(parts[1])))
    mem_used_mb = max(0, to_int(parts[2]))
    mem_total_mb = max(0, to_int(parts[3]))
    temp_c = to_int(parts[4])

    by_pid: dict[int, dict] = {}

    for line in compute_csv.splitlines():
        line = line.strip()
        if not line:
            continue
        cols = [c.strip() for c in line.split(",")]
        if len(cols) < 3:
            continue
        try:
            pid = int(cols[0])
        except ValueError:
            continue
        raw_cmd = cols[1].split()[0] if cols[1] else ""
        label = os.path.basename(raw_cmd) if raw_cmd else ""
        mem_mb = max(0, to_int(cols[2]))
        by_pid[pid] = {"pid": pid, "label": label, "memMb": mem_mb, "pct": 0}

    for line in pmon_out.splitlines():
        s = line.strip()
        if not s or s.startswith("#"):
            continue
        cols = s.split()
        # Format: gpu pid type sm mem enc dec jpg ofa fb ccpm command...
        if len(cols) < 10:
            continue
        try:
            pid = int(cols[1])
        except ValueError:
            continue
        sm_pct = max(0, min(100, to_int(cols[3]))) if cols[3] != "-" else 0
        # `pmon -s um` has fb at index 9 (or last numeric col before command)
        fb_mb = 0
        cmd_idx = 10
        if len(cols) >= 12 and (cols[9].isdigit() or cols[9] == "-"):
            fb_mb = max(0, to_int(cols[9])) if cols[9] != "-" else 0
            cmd_idx = 11
        elif len(cols) >= 10:
            cmd_idx = len(cols) - 1
        pmon_cmd = cols[cmd_idx] if cmd_idx < len(cols) else ""

        entry = by_pid.get(pid)
        if entry is None:
            entry = {"pid": pid, "label": pmon_cmd, "memMb": fb_mb, "pct": sm_pct}
            by_pid[pid] = entry
        else:
            entry["pct"] = max(entry["pct"], sm_pct)
            entry["memMb"] = max(entry["memMb"], fb_mb)
            if not entry["label"] and pmon_cmd:
                entry["label"] = pmon_cmd

    grouped: dict[tuple[str, str], dict] = {}
    for pid, entry in by_pid.items():
        label = entry["label"]
        if proc_name_lookup is not None:
            better = proc_name_lookup(pid)
            if better:
                label = better
        label = (label or f"pid-{pid}")[:32]
        space = space_lookup(pid) if space_lookup is not None else ""
        key = (space, label)
        agg = grouped.get(key)
        if agg is None:
            grouped[key] = {
                "pct": entry["pct"],
                "memMb": entry["memMb"],
                "label": label,
                "space": space,
                "count": 1,
            }
        else:
            agg["pct"] = min(100, agg["pct"] + entry["pct"])
            agg["memMb"] += entry["memMb"]
            agg["count"] += 1

    procs = []
    for agg in grouped.values():
        if agg["memMb"] <= 0 and agg["pct"] <= 0:
            continue
        display = f"{agg['label']} (×{agg['count']})" if agg["count"] > 1 else agg["label"]
        procs.append({
            "pct": agg["pct"],
            "memMb": agg["memMb"],
            "label": display,
            "space": agg["space"],
        })
    procs.sort(key=lambda item: (item["pct"], item["memMb"], item["label"]), reverse=True)

    return {
        "available": True,
        "name": name,
        "utilPct": util_pct,
        "memUsedMb": mem_used_mb,
        "memTotalMb": mem_total_mb,
        "tempC": temp_c,
        "processes": procs[:5],
    }


def sample_gpu_local(ppid_map: dict[int, int], pid_map: dict[int, dict], tid_map: dict[str, dict]) -> dict:
    if not shutil.which("nvidia-smi"):
        return {"available": False, "processes": []}

    def run_smi(args: list[str]) -> str:
        try:
            return subprocess.check_output(
                ["nvidia-smi", *args],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=2,
            )
        except (OSError, subprocess.SubprocessError):
            return ""

    gpu_csv = run_smi([
        "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu",
        "--format=csv,noheader,nounits",
    ])
    if not gpu_csv.strip():
        return {"available": False, "processes": []}

    compute_csv = run_smi([
        "--query-compute-apps=pid,process_name,used_gpu_memory",
        "--format=csv,noheader,nounits",
    ])
    pmon_out = run_smi(["pmon", "-s", "um", "-c", "1"])

    def proc_name(pid: int) -> str:
        cmdline = read_proc_cmdline(pid)
        if cmdline and cmdline[0].strip():
            first_tok = cmdline[0].strip().split()[0]
            base = os.path.basename(first_tok)
            if base and not base.startswith("-") and not base.startswith("renderD"):
                return base[:32]
        try:
            with open(f"/proc/{pid}/comm", "r", encoding="utf-8", errors="replace") as fh:
                return fh.read().strip()[:32]
        except OSError:
            return ""

    def space_for_pid(pid: int) -> str:
        space, _ = attribute_pid_to_herdr(pid, ppid_map, pid_map, tid_map)
        return space

    return parse_nvidia_smi_outputs(gpu_csv, compute_csv, pmon_out, proc_name_lookup=proc_name, space_lookup=space_for_pid)


def read_active_fleet_jobs(db_path: str = FLEET_DB_PATH) -> dict[str, list[dict]]:
    """Read running/queued sandbox_tasks from fleet.db in read-only mode, grouped by backend."""
    by_host: dict[str, list[dict]] = {}
    if not os.path.isfile(db_path):
        return by_host
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=1.0)
        conn.row_factory = sqlite3.Row
    except sqlite3.Error:
        return by_host

    now_ms = int(time.time() * 1000)
    try:
        rows = conn.execute(
            """
            SELECT id, repo, check_name, cpus, memory_mb, state, backend, sandbox_name, created_at_ms, trace_id
            FROM sandbox_tasks
            WHERE state IN ('running', 'queued')
            ORDER BY created_at_ms ASC
            """
        ).fetchall()
        for row in rows:
            backend = str(row["backend"] or "")
            if not backend:
                continue
            age_sec = max(0, int((now_ms - int(row["created_at_ms"] or now_ms)) / 1000))
            by_host.setdefault(backend, []).append({
                "id": str(row["id"]),
                "repo": str(row["repo"] or ""),
                "check": str(row["check_name"] or ""),
                "sandbox": str(row["sandbox_name"] or row["id"]),
                "state": str(row["state"]),
                "cpus": int(row["cpus"] or 0),
                "memoryMb": int(row["memory_mb"] or 0),
                "ageSec": age_sec,
                "traceId": str(row["trace_id"] or ""),
                "cpuPct": 0.0,
            })
    except sqlite3.Error:
        pass
    finally:
        conn.close()
    return by_host


def group_cpu_samples(
    samples: list[dict],
    top_n: int = 4,
    max_other: int = 8,
) -> tuple[list[dict], list[dict]]:
    """Group process CPU samples by (space, cmd) and split into (top + optional Other, otherCpu)."""
    grouped: dict[tuple[str, str], dict] = {}
    for s in samples:
        pct = float(s.get("pct", 0.0))
        if pct < 0.1:
            continue
        space = str(s.get("space") or "").strip()
        cmd = str(s.get("cmd") or "unknown").strip()
        key = (space, cmd)
        agg = grouped.get(key)
        if agg is None:
            grouped[key] = {
                "pct": pct,
                "space": space,
                "terminal": str(s.get("terminal") or ""),
                "cmd": cmd,
                "count": 1,
                "managed": bool(s.get("managed", False)),
            }
        else:
            agg["pct"] += pct
            agg["count"] += 1
            if not agg["terminal"] and s.get("terminal"):
                agg["terminal"] = str(s["terminal"])
            agg["managed"] = agg["managed"] or bool(s.get("managed", False))

    ranked = sorted(grouped.values(), key=lambda x: (-x["pct"], x["space"], x["cmd"]))
    formatted = []
    for item in ranked:
        label = f"{item['cmd']} (×{item['count']})" if item["count"] > 1 else item["cmd"]
        formatted.append({
            "pct": round(min(100.0, item["pct"]), 1),
            "label": label,
            "space": item["space"],
            "terminal": item["terminal"],
            "cmd": item["cmd"],
            "count": item["count"],
            "managed": item["managed"],
            "unrouted": not item["managed"],
        })

    top = formatted[:top_n]
    overflow = [row for row in formatted[top_n:] if row["pct"] >= 0.2]
    if overflow:
        other_sum = round(min(100.0, sum(row["pct"] for row in overflow)), 1)
        top.append({
            "pct": other_sum,
            "label": "Other workloads",
            "space": "",
            "terminal": "",
            "cmd": "other",
            "count": len(overflow),
            "managed": False,
            "unrouted": False,
            "isOther": True,
        })
    return top, overflow[:max_other]


def sample_local_host(host: str, sample_sec: float, active_jobs: list[dict]) -> dict:
    """Sample CPU, Herdr spaces, GPU, and active job CPU directly on the local host."""
    my_pid = os.getpid()
    t0_total, t0_idle = read_proc_stat_total()
    p0 = read_proc_pids()
    time.sleep(sample_sec)
    t1_total, t1_idle = read_proc_stat_total()
    p1 = read_proc_pids()

    total_delta = max(1, t1_total - t0_total)
    idle_delta = max(0, t1_idle - t0_idle)
    host_cpu = round(max(0.0, min(100.0, 100.0 * (total_delta - idle_delta) / total_delta)), 1)

    ppid_map = {pid: vals[0] for pid, vals in p1.items()}
    pid_map, tid_map = load_herdr_terminals()

    sandbox_names = {j["sandbox"]: j for j in active_jobs if j.get("sandbox")}
    samples: list[dict] = []

    for pid, (ppid, cpu1, comm) in p1.items():
        if pid == my_pid:
            continue
        prev = p0.get(pid)
        cpu0 = prev[1] if prev is not None else 0
        delta = cpu1 - cpu0
        if delta <= 0:
            continue
        pct = 100.0 * delta / total_delta
        if pct < 0.15:
            continue

        cmdline = read_proc_cmdline(pid)
        cmd = clean_process_label(cmdline, comm)
        joined_cmd = " ".join(cmdline)
        cgroup = read_proc_cgroup(pid)
        managed = (
            "microsandbox" in joined_cmd
            or "job-run-" in joined_cmd
            or "microsandbox" in cgroup
            or "fleet-sandbox" in cgroup
        )
        for sb_name, job_obj in sandbox_names.items():
            if sb_name and (sb_name in joined_cmd or sb_name in cgroup):
                managed = True
                job_obj["cpuPct"] = round(job_obj.get("cpuPct", 0.0) + pct, 1)

        space, terminal = attribute_pid_to_herdr(pid, ppid_map, pid_map, tid_map)
        samples.append({
            "pct": pct,
            "cmd": cmd,
            "space": space,
            "terminal": terminal,
            "managed": managed,
        })

    top_cpu, other_cpu = group_cpu_samples(samples)
    gpu = sample_gpu_local(ppid_map, pid_map, tid_map)

    return {
        "host": host,
        "hostCpu": host_cpu,
        "cpu": top_cpu,
        "otherCpu": other_cpu,
        "gpu": gpu,
        "jobs": active_jobs,
    }


REMOTE_SAMPLER_SCRIPT = r"""
import json, os, re, shutil, subprocess, sys, time

sample_sec = float(sys.argv[1]) if len(sys.argv) > 1 else 1.5
INTERPRETERS = {"python", "python3", "node", "nodejs", "ruby", "perl", "bash", "sh", "zsh", "fish", "env", "uv"}

def read_total():
    with open("/proc/stat", "r", encoding="utf-8") as fh:
        parts = fh.readline().split()
    vals = [int(x) for x in parts[1:] if x.isdigit()]
    return sum(vals), vals[3] + (vals[4] if len(vals) > 4 else 0)

def read_pids():
    out = {}
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        pid = int(name)
        try:
            with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace") as fh:
                raw = fh.read()
        except OSError:
            continue
        lp, rp = raw.find("("), raw.rfind(")")
        if lp == -1 or rp <= lp:
            continue
        fields = raw[rp + 2:].split()
        if len(fields) < 13:
            continue
        try:
            out[pid] = (int(fields[1]), int(fields[11]) + int(fields[12]), raw[lp + 1:rp])
        except ValueError:
            pass
    return out

def read_cmd(pid):
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as fh:
            raw = fh.read()
        return [p.decode("utf-8", errors="replace") for p in raw.split(b"\x00") if p]
    except OSError:
        return []

def clean_label(cmdline, comm):
    if cmdline:
        first = os.path.basename(cmdline[0].strip())
        base = re.sub(r"^python3(?:\.\d+)?$", "python3", first)
        if base in INTERPRETERS:
            for arg in cmdline[1:]:
                if arg and not arg.startswith("-"):
                    c = os.path.basename(arg.strip())
                    if c:
                        return c[:40]
        if first:
            return first[:40]
    return (comm or "unknown")[:40]

my_pid = os.getpid()
t0, i0 = read_total()
p0 = read_pids()
time.sleep(sample_sec)
t1, i1 = read_total()
p1 = read_pids()

td = max(1, t1 - t0)
id_d = max(0, i1 - i0)
host_cpu = round(max(0.0, min(100.0, 100.0 * (td - id_d) / td)), 1)

samples = []
for pid, (_, c1, comm) in p1.items():
    if pid == my_pid:
        continue
    c0 = p0[pid][1] if pid in p0 else 0
    d = c1 - c0
    if d <= 0:
        continue
    pct = 100.0 * d / td
    if pct < 0.15:
        continue
    cl = read_cmd(pid)
    joined = " ".join(cl)
    managed = ("microsandbox" in joined or "job-run-" in joined)
    samples.append({"pct": pct, "cmd": clean_label(cl, comm), "space": "", "terminal": "", "managed": managed})

gpu = {"available": False, "processes": []}
if shutil.which("nvidia-smi"):
    try:
        g_csv = subprocess.check_output(
            ["nvidia-smi", "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu", "--format=csv,noheader,nounits"],
            text=True, stderr=subprocess.DEVNULL, timeout=2
        ).strip()
        if g_csv:
            c_csv = ""
            p_out = ""
            try:
                c_csv = subprocess.check_output(
                    ["nvidia-smi", "--query-compute-apps=pid,process_name,used_gpu_memory", "--format=csv,noheader,nounits"],
                    text=True, stderr=subprocess.DEVNULL, timeout=2
                )
            except Exception:
                pass
            try:
                p_out = subprocess.check_output(
                    ["nvidia-smi", "pmon", "-s", "um", "-c", "1"],
                    text=True, stderr=subprocess.DEVNULL, timeout=2
                )
            except Exception:
                pass
            gpu = {"raw": [g_csv, c_csv, p_out]}
    except Exception:
        pass

print(json.dumps({"hostCpu": host_cpu, "samples": samples, "gpu": gpu}, separators=(",", ":")))
"""


def sample_remote_host(host: str, ssh_target: str, sample_sec: float, active_jobs: list[dict]) -> dict:
    try:
        proc = subprocess.run(
            [
                "ssh",
                "-o", "BatchMode=yes",
                "-o", f"ConnectTimeout={SSH_CONNECT_TIMEOUT}",
                ssh_target,
                "python3", "-", f"{sample_sec:.2f}",
            ],
            input=REMOTE_SAMPLER_SCRIPT,
            text=True,
            capture_output=True,
            timeout=SSH_CMD_TIMEOUT,
            check=False,
        )
        if proc.returncode != 0 or not proc.stdout.strip():
            return {
                "host": host,
                "error": "unreachable",
                "hostCpu": None,
                "cpu": [],
                "otherCpu": [],
                "gpu": {"available": False, "processes": []},
                "jobs": active_jobs,
            }
        data = json.loads(proc.stdout.strip().splitlines()[-1])
        top_cpu, other_cpu = group_cpu_samples(data.get("samples", []))
        raw_gpu = data.get("gpu") or {}
        if isinstance(raw_gpu, dict) and "raw" in raw_gpu:
            g_csv, c_csv, p_out = raw_gpu["raw"]
            gpu = parse_nvidia_smi_outputs(g_csv, c_csv, p_out)
        else:
            gpu = {"available": False, "processes": []}
        return {
            "host": host,
            "hostCpu": data.get("hostCpu"),
            "cpu": top_cpu,
            "otherCpu": other_cpu,
            "gpu": gpu,
            "jobs": active_jobs,
        }
    except (OSError, subprocess.SubprocessError, json.JSONDecodeError, ValueError):
        return {
            "host": host,
            "error": "unreachable",
            "hostCpu": None,
            "cpu": [],
            "otherCpu": [],
            "gpu": {"available": False, "processes": []},
            "jobs": active_jobs,
        }


def sample_hosts(hosts: list[str], sample_sec: float = DEFAULT_SAMPLE_SEC) -> dict[str, dict]:
    backends = load_fleet_backends()
    active_by_host = read_active_fleet_jobs()

    clean_hosts = [h.strip() for h in hosts if h and HOST_RE.match(h.strip())]
    if not clean_hosts:
        clean_hosts = list(backends.keys()) or [local_hostname()]

    def run_one(host: str) -> tuple[str, dict]:
        jobs = active_by_host.get(host, [])
        if is_local_host(host, backends):
            return host, sample_local_host(host, sample_sec, jobs)
        cfg = backends.get(host, {})
        ssh_target = str(cfg.get("ssh") or host)
        return host, sample_remote_host(host, ssh_target, sample_sec, jobs)

    results: dict[str, dict] = {}
    with ThreadPoolExecutor(max_workers=max(1, len(clean_hosts))) as pool:
        for host, payload in pool.map(run_one, clean_hosts):
            results[host] = payload
    return results


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hosts", nargs="*", help="Backend host names to sample")
    parser.add_argument("--window", type=float, default=DEFAULT_SAMPLE_SEC, help="CPU sample window in seconds")
    args = parser.parse_args()

    window = max(0.2, min(5.0, args.window))
    payload = sample_hosts(args.hosts, sample_sec=window)
    print(json.dumps(payload, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
