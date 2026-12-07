#!/usr/bin/env python3
"""Omarchy bar collector backed directly by the compiled Rust `fleet` CLI.

Reads `~/.config/fleet/fleet.toml` backends through `fleet snapshot --json` and formats the
exact schema consumed by `store/Store.qml`, `FleetCard.qml`, `FlowCard.qml`, and `Panel.qml`.
Zero hardcoded hostnames, zero duplicate SSH loops.
"""
from __future__ import annotations

import argparse
import json
import os
import select
import shutil
import subprocess
import sys
import time

MIB = 1024 * 1024
HEALTH_TO_LEVEL = {"normal": 0, "busy": 1, "warning": 2, "critical": 3}
SLOT_TIERS = ((1, 2), (2, 4), (4, 8))


def resolve_fleet_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    found = shutil.which("fleet")
    if found:
        return found
    candidate = os.path.expanduser("~/.local/bin/fleet")
    if os.path.isfile(candidate):
        return candidate
    return "fleet"


def availability_flags(tel: dict) -> tuple[bool, bool]:
    avail = tel.get("availability")
    if isinstance(avail, str):
        return avail in ("online", "draining"), avail == "draining"
    return bool(tel.get("online", False)), bool(tel.get("draining", False))


def compute_slots(tel: dict) -> list[dict]:
    free_cpus = max(0, int(tel.get("budget_cpus", 0)) - int(tel.get("used_cpus", 0)))
    free_budget_mb = max(0, int(tel.get("budget_memory_mb", 0)) - int(tel.get("used_memory_mb", 0)))
    reserve_mb = int(tel.get("host_reserve_mb", 0))
    avail_mb = int(tel.get("available_memory_mb", 0))
    unres_mb = int(tel.get("starting_unresident_mb", 0))
    host_free_mb = max(0, avail_mb - reserve_mb - unres_mb) if reserve_mb > 0 else free_budget_mb
    max_jobs = tel.get("max_jobs")
    used_jobs = int(tel.get("used_jobs", 0))
    job_cap = max(0, int(max_jobs) - used_jobs) if max_jobs is not None else None

    out = []
    for cpus, gib in SLOT_TIERS:
        need_mb = gib * 1024
        by_cpu = free_cpus // cpus
        by_budget = free_budget_mb // need_mb
        by_ram = host_free_mb // need_mb
        best = by_cpu
        limit = "vCPU budget"
        if by_budget < best:
            best = by_budget
            limit = "RAM budget"
        if by_ram < best:
            best = by_ram
            limit = "Host RAM"
        if job_cap is not None and job_cap < best:
            best = job_cap
            limit = "Max jobs"
        online, draining = availability_flags(tel)
        if not online or draining:
            best = 0
            limit = "Draining" if draining else "Offline"
        out.append({"cpus": cpus, "gib": gib, "free": best, "limit": limit})
    return out


def format_snapshot(snap: dict, scheduler_host: str, window_sec: int) -> dict:
    summary = snap.get("summary", {})
    ts_sec = float(snap.get("ts_ms", int(time.time() * 1000))) / 1000.0
    hosts = []
    flow_hosts = []
    total_used_cpus = 0
    total_budget_cpus = 0
    total_active_jobs = 0

    for idx, row in enumerate(snap.get("nodes", [])):
        tel = row.get("telemetry", {})
        health = row.get("health", "normal")
        level = HEALTH_TO_LEVEL.get(health, 0)
        name = tel.get("name", "local")
        online, draining = availability_flags(tel)

        cores = int(tel.get("budget_cpus", 0))
        used_cpus = int(tel.get("used_cpus", 0))
        used_jobs = int(tel.get("used_jobs", 0))
        max_jobs = tel.get("max_jobs")
        total_used_cpus += used_cpus
        total_budget_cpus += cores
        total_active_jobs += used_jobs

        cpu_pct = round(float(tel.get("cpu_pct", 0.0)), 1)
        cpu_wait = round(float(tel.get("cpu_pressure", 0.0)), 1)
        mem_wait = round(float(tel.get("memory_pressure", 0.0)), 1)
        io_wait = round(float(tel.get("io_pressure", 0.0)), 1)
        temp_c = tel.get("temp_c")

        total_mem_mb = max(int(tel.get("total_memory_mb", 0)), int(tel.get("available_memory_mb", 0)), 1)
        avail_mem_mb = int(tel.get("available_memory_mb", 0))
        used_mem_mb = max(0, total_mem_mb - avail_mem_mb)
        mem_pct = round((used_mem_mb / total_mem_mb) * 100.0, 1)

        disk_total_mb = max(int(tel.get("disk_total_mb", 0)), int(tel.get("disk_free_mb", 0)), 1)
        disk_free_mb = int(tel.get("disk_free_mb", 0))
        disk_used_mb = max(0, disk_total_mb - disk_free_mb)
        disk_pct = round((disk_used_mb / disk_total_mb) * 100.0, 1)

        slots = compute_slots(tel)
        is_local = tel.get("ssh_rtt_ms") == 0
        slot_total = int(max_jobs) if max_jobs is not None else max(1, cores // 4)
        hosts.append(
            {
                "name": name,
                "backend": name,
                "online": online,
                "error": "" if online else "Host offline",
                "lastSeen": ts_sec,
                "level": level,
                "statusLabel": "Draining" if draining else ("" if level == 0 else health.capitalize()),
                "isWorkstation": is_local,
                "offloadSlots": {
                    "used": used_jobs,
                    "total": slot_total,
                    "free": max(0, slot_total - used_jobs),
                    "commandSlots": 0,
                    "claimPool": not is_local,
                },
                "cpu": {
                    "percent": cpu_pct,
                    "cores": cores,
                    "load1": round(float(tel.get("load1", 0.0)), 2),
                    "load5": round(float(tel.get("load5", 0.0)), 2),
                    "load15": round(float(tel.get("load15", 0.0)), 2),
                    "wait": cpu_wait,
                    "tempC": round(float(temp_c), 1) if temp_c is not None else None,
                    "level": level,
                },
                "ram": {
                    "percent": mem_pct,
                    "usedBytes": used_mem_mb * MIB,
                    "availableBytes": avail_mem_mb * MIB,
                    "totalBytes": total_mem_mb * MIB,
                    "swapUsedBytes": 0,
                    "swapTotalBytes": 0,
                    "wait": mem_wait,
                    "level": level,
                },
                "storage": {
                    "mount": "/",
                    "percent": disk_pct,
                    "usedBytes": disk_used_mb * MIB,
                    "availableBytes": disk_free_mb * MIB,
                    "totalBytes": disk_total_mb * MIB,
                    "ioWait": io_wait,
                    "level": level,
                },
                "jobs": {
                    "available": True,
                    "active": used_jobs,
                    "reservedJobs": used_jobs,
                    "maxJobs": max_jobs,
                    "slots": slots,
                    "work": used_jobs,
                    "runners": 0,
                    "queued": int(row.get("queued_jobs", 0)),
                    "draining": draining,
                    "usedCpus": used_cpus,
                    "budgetCpus": cores,
                    "usedMemoryMb": int(tel.get("used_memory_mb", 0)),
                    "budgetMemoryMb": int(tel.get("budget_memory_mb", 0)),
                    "hostError": "" if online else "unreachable",
                    "waitReasons": [],
                    "items": [],
                    "level": level,
                },
            }
        )
        flow_hosts.append(
            {
                "name": name,
                "label": name[:4],
                "priority": 10 if is_local else idx,
                "tier": "overflow" if is_local else "primary",
                "online": online,
                "cpuPercent": cpu_pct,
                "load1": round(float(tel.get("load1", 0.0)), 2),
                "cores": cores,
                "usedCpus": used_cpus,
                "budgetCpus": cores,
                "activeJobs": used_jobs,
                "queuedJobs": int(row.get("queued_jobs", 0)),
                "workSec1h": 0,
                "wasteSec1h": 0,
                "sharePct": 0,
                "jobs1h": 0,
                "runners1h": 0,
                "lands1h": 0,
                "failedLands1h": 0,
                "avgQueueSec": None,
            }
        )

    flow_score = int(summary.get("flow_score", 100))
    flow_level = 0 if flow_score >= 85 else (1 if flow_score >= 70 else (2 if flow_score >= 50 else 3))
    queued_jobs = int(summary.get("queued_jobs", 0))
    bottleneck = str(summary.get("bottleneck", "healthy"))
    if bottleneck == "healthy" and total_active_jobs == 0 and queued_jobs == 0:
        bottleneck_text = f"Idle · 0 queued · {summary.get('online_backends', 0)}/{summary.get('total_backends', 0)} online"
    else:
        bottleneck_text = f"{bottleneck} · {queued_jobs} queued"

    return {
        "ts": ts_sec,
        "scheduler": {
            "host": scheduler_host or (hosts[0]["name"] if hosts else "local"),
            "ok": int(summary.get("online_backends", 0)) > 0,
            "draining": any(h["jobs"]["draining"] for h in hosts),
            "error": "",
            "activeJobs": total_active_jobs,
            "workJobs": total_active_jobs,
            "runnerJobs": 0,
            "queuedJobs": queued_jobs,
            "usedCpus": total_used_cpus,
            "budgetCpus": total_budget_cpus,
        },
        "flow": {
            "score": flow_score,
            "level": flow_level,
            "active": total_active_jobs > 0 or queued_jobs > 0,
            "windowSec": window_sec,
            "bottleneck": bottleneck_text,
            "primarySharePct": 100,
            "penalties": {"queue": 0, "setup": 0, "waste": 0, "routing": 0, "offline": 0},
            "waterfall": {
                "totalSec": 0, "workSec": 0, "queueSec": 0, "setupSec": 0, "wasteSec": 0,
                "failedJobSec": 0, "cancelledJobSec": 0, "failedLandSec": 0, "failedDeploySec": 0,
                "largestFailedJob": None,
                "workPct": 0, "queuePct": 0, "setupPct": 0, "wastePct": 0,
                "p50QueueSec": None, "maxQueueSec": None,
                "liveQueued": queued_jobs, "liveMaxWaitSec": 0,
            },
            "hosts": flow_hosts,
            "jobs": {
                "available": True, "done": 0, "failed": 0, "active": total_active_jobs,
                "queued": queued_jobs, "p50QueueSec": None, "maxQueueSec": None,
                "p50RunSec": None, "waitingEvents": 0, "topWaitReason": "",
            },
            "land": {
                "available": False, "landed": 0, "rejected": 0, "queued": 0, "verifying": 0,
                "avgVerifySec": None, "p90VerifySec": None, "avgBatchSize": None, "wastePct": 0,
                "bisectedBatches": 0, "failedBatches": 0, "deployStatus": "", "deployBuildSec": 0,
                "deployFailed1h": 0,
            },
            "diagnostics": {
                "failingChecks": [], "slowestChecks": [], "recentFailures": [], "recurringCauses": [],
            },
            "dailyHistory": [],
        },
        "hosts": hosts,
    }


def fetch_once(fleet_bin: str, scheduler: str, window_sec: int) -> dict:
    raw = subprocess.check_output([fleet_bin, "snapshot", "--json"], text=True, timeout=15)
    return format_snapshot(json.loads(raw), scheduler_host=scheduler, window_sec=window_sec)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fleet-bin", default=None)
    parser.add_argument("--hosts", default="")
    parser.add_argument("--scheduler", default="")
    parser.add_argument("--interval", type=float, default=5.0)
    parser.add_argument("--flow-window", type=int, default=3600)
    parser.add_argument("--once", action="store_true")
    args = parser.parse_args()

    fleet_bin = resolve_fleet_bin(args.fleet_bin)
    if args.once:
        print(json.dumps(fetch_once(fleet_bin, args.scheduler, args.flow_window), separators=(",", ":")))
        return 0

    while True:
        try:
            payload = fetch_once(fleet_bin, args.scheduler, args.flow_window)
            print(json.dumps(payload, separators=(",", ":")), flush=True)
        except Exception as err:
            print(json.dumps({"ts": time.time(), "error": str(err), "hosts": []}), flush=True)
        ready, _, _ = select.select([sys.stdin], [], [], max(1.0, args.interval))
        if ready:
            line = sys.stdin.readline()
            if not line:
                return 0


if __name__ == "__main__":
    raise SystemExit(main())
