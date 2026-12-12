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
import sqlite3
import statistics
import subprocess
import sys
import time

MIB = 1024 * 1024
HEALTH_TO_LEVEL = {"normal": 0, "busy": 1, "warning": 2, "critical": 3}
SLOT_TIERS = ((1, 2), (2, 4), (4, 8))
DEFAULT_FLEET_DB = os.path.expanduser("~/.local/state/fleet/fleet.db")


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


def read_db_stats(db_path: str, window_sec: int, now_sec: float | None = None) -> dict:
    """Read active/queued jobs and recent window flow stats from fleet.db in read-only mode."""
    empty = {
        "available": False,
        "active_by_host": {},
        "queued_by_host": {},
        "done": 0,
        "failed": 0,
        "active": 0,
        "queued": 0,
        "p50_run_sec": None,
        "host_work_sec": {},
        "host_waste_sec": {},
        "host_jobs": {},
        "failing_checks": [],
        "slowest_checks": [],
        "recent_failures": [],
    }
    if not db_path or not os.path.isfile(db_path):
        return empty
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=0.5)
        conn.row_factory = sqlite3.Row
    except sqlite3.Error:
        return empty

    now_ms = int((now_sec if now_sec is not None else time.time()) * 1000)
    cutoff_ms = now_ms - max(60, int(window_sec)) * 1000

    active_by_host: dict[str, list[dict]] = {}
    queued_by_host: dict[str, int] = {}
    done_cnt = 0
    failed_cnt = 0
    active_cnt = 0
    queued_cnt = 0
    run_durations: list[float] = []
    host_work_sec: dict[str, float] = {}
    host_waste_sec: dict[str, float] = {}
    host_jobs: dict[str, int] = {}
    fail_groups: dict[str, dict] = {}
    check_durations: dict[str, list[float]] = {}
    recent_failures: list[dict] = []

    try:
        live_rows = conn.execute(
            """
            SELECT id, repo, check_name, cpus, memory_mb, state, backend, sandbox_name, created_at_ms, trace_id
            FROM sandbox_tasks
            WHERE state IN ('running', 'queued')
            ORDER BY created_at_ms ASC
            """
        ).fetchall()
        for row in live_rows:
            state = str(row["state"] or "")
            backend = str(row["backend"] or "")
            created_ms = int(row["created_at_ms"] or now_ms)
            age_sec = max(0, int((now_ms - created_ms) / 1000))
            if state == "running":
                active_cnt += 1
            elif state == "queued":
                queued_cnt += 1
                if backend:
                    queued_by_host[backend] = queued_by_host.get(backend, 0) + 1
            if backend:
                repo = str(row["repo"] or "")
                check = str(row["check_name"] or "")
                mem_mb = int(row["memory_mb"] or 0)
                active_by_host.setdefault(backend, []).append({
                    "id": str(row["id"]),
                    "repo": repo,
                    "check": check,
                    "profile": repo,
                    "app": check,
                    "sandbox": str(row["sandbox_name"] or row["id"]),
                    "state": state,
                    "cpus": int(row["cpus"] or 0),
                    "memoryMb": mem_mb,
                    "residentMb": mem_mb,
                    "ageSec": age_sec,
                    "traceId": str(row["trace_id"] or ""),
                })

        win_rows = conn.execute(
            """
            SELECT id, repo, check_name, state, backend, exit_code, created_at_ms, updated_at_ms
            FROM sandbox_tasks
            WHERE state IN ('succeeded', 'failed', 'cancelled')
              AND updated_at_ms >= ?
            ORDER BY updated_at_ms DESC
            """,
            (cutoff_ms,),
        ).fetchall()
        for row in win_rows:
            state = str(row["state"] or "")
            backend = str(row["backend"] or "")
            repo_raw = str(row["repo"] or "").strip()
            repo = os.path.basename(repo_raw.rstrip("/")) if "/" in repo_raw else repo_raw
            check = str(row["check_name"] or "")
            label = f"{repo} · {check}" if repo and check else (check or repo or str(row["id"]))
            created_ms = int(row["created_at_ms"] or 0)
            updated_ms = int(row["updated_at_ms"] or created_ms)
            dur_sec = max(0.0, (updated_ms - created_ms) / 1000.0) if created_ms > 0 else 0.0

            if state == "succeeded":
                done_cnt += 1
                if dur_sec > 0:
                    run_durations.append(dur_sec)
                    check_durations.setdefault(label, []).append(dur_sec)
                if backend:
                    host_work_sec[backend] = host_work_sec.get(backend, 0.0) + dur_sec
                    host_jobs[backend] = host_jobs.get(backend, 0) + 1
            elif state == "failed":
                failed_cnt += 1
                if dur_sec > 0:
                    check_durations.setdefault(label, []).append(dur_sec)
                if backend:
                    host_waste_sec[backend] = host_waste_sec.get(backend, 0.0) + dur_sec
                    host_jobs[backend] = host_jobs.get(backend, 0) + 1
                grp = fail_groups.get(label)
                if grp is None:
                    fail_groups[label] = {"name": label, "count": 1, "wasteSec": dur_sec}
                else:
                    grp["count"] += 1
                    grp["wasteSec"] += dur_sec
                if len(recent_failures) < 5:
                    recent_failures.append({
                        "name": label,
                        "backend": backend,
                        "exitCode": row["exit_code"],
                        "durationSec": round(dur_sec, 1),
                        "ageSec": max(0, int((now_ms - updated_ms) / 1000)),
                    })
    except sqlite3.Error:
        conn.close()
        return empty
    finally:
        try:
            conn.close()
        except sqlite3.Error:
            pass

    failing_checks = sorted(
        (
            {"name": g["name"], "count": g["count"], "wasteSec": round(g["wasteSec"], 1)}
            for g in fail_groups.values()
        ),
        key=lambda x: (-x["wasteSec"], -x["count"], x["name"]),
    )[:5]

    slowest_checks = sorted(
        (
            {
                "name": name,
                "avgSec": round(sum(durs) / len(durs), 1),
                "maxSec": round(max(durs), 1),
                "totalSec": round(sum(durs), 1),
            }
            for name, durs in check_durations.items()
            if durs
        ),
        key=lambda x: (-x["totalSec"], -x["maxSec"], x["name"]),
    )[:5]

    p50_run = round(statistics.median(run_durations), 1) if run_durations else None

    return {
        "available": True,
        "active_by_host": active_by_host,
        "queued_by_host": queued_by_host,
        "done": done_cnt,
        "failed": failed_cnt,
        "active": active_cnt,
        "queued": queued_cnt,
        "p50_run_sec": p50_run,
        "host_work_sec": host_work_sec,
        "host_waste_sec": host_waste_sec,
        "host_jobs": host_jobs,
        "failing_checks": failing_checks,
        "slowest_checks": slowest_checks,
        "recent_failures": recent_failures,
    }


def format_snapshot(
    snap: dict,
    scheduler_host: str,
    window_sec: int,
    db_stats: dict | None = None,
) -> dict:
    summary = snap.get("summary", {})
    ts_sec = float(snap.get("ts_ms", int(time.time() * 1000))) / 1000.0
    stats = db_stats or {}
    active_by_host = stats.get("active_by_host", {})
    queued_by_host = stats.get("queued_by_host", {})
    host_work_sec = stats.get("host_work_sec", {})
    host_waste_sec = stats.get("host_waste_sec", {})
    host_jobs = stats.get("host_jobs", {})
    total_work_sec = sum(host_work_sec.values()) + sum(host_waste_sec.values())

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
        temp_warn_c = tel.get("temp_warn_c")
        temp_crit_c = tel.get("temp_crit_override_c")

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
        host_items = active_by_host.get(name, [])
        host_queued = max(int(row.get("queued_jobs", 0)), int(queued_by_host.get(name, 0)))
        h_work_sec = round(float(host_work_sec.get(name, 0.0)), 1)
        h_waste_sec = round(float(host_waste_sec.get(name, 0.0)), 1)
        h_share = round(100.0 * (h_work_sec + h_waste_sec) / total_work_sec, 1) if total_work_sec > 0 else 0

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
                    "tempWarnC": round(float(temp_warn_c), 1) if temp_warn_c is not None else 88,
                    "tempCritC": round(float(temp_crit_c), 1) if temp_crit_c is not None else 96,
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
                    "queued": host_queued,
                    "draining": draining,
                    "usedCpus": used_cpus,
                    "budgetCpus": cores,
                    "usedMemoryMb": int(tel.get("used_memory_mb", 0)),
                    "budgetMemoryMb": int(tel.get("budget_memory_mb", 0)),
                    "hostError": "" if online else "unreachable",
                    "waitReasons": [],
                    "items": host_items,
                    "level": level,
                },
            }
        )
        role = str(tel.get("role") or ("overflow" if is_local else "primary"))
        flow_hosts.append(
            {
                "name": name,
                "label": name[:4],
                "priority": 10 if role == "overflow" else idx,
                "tier": role,
                "online": online,
                "cpuPercent": cpu_pct,
                "load1": round(float(tel.get("load1", 0.0)), 2),
                "cores": cores,
                "usedCpus": used_cpus,
                "budgetCpus": cores,
                "activeJobs": used_jobs,
                "queuedJobs": host_queued,
                "workSec1h": h_work_sec,
                "wasteSec1h": h_waste_sec,
                "sharePct": h_share,
                "jobs1h": int(host_jobs.get(name, 0)),
                "runners1h": 0,
                "lands1h": 0,
                "failedLands1h": 0,
                "avgQueueSec": None,
            }
        )

    flow_score = int(summary.get("flow_score", 100))
    flow_level = 0 if flow_score >= 85 else (1 if flow_score >= 70 else (2 if flow_score >= 50 else 3))
    queued_jobs = max(int(summary.get("queued_jobs", 0)), int(stats.get("queued", 0)))
    active_jobs_total = max(total_active_jobs, int(stats.get("active", 0)))
    bottleneck = str(summary.get("bottleneck", "healthy"))
    if bottleneck == "healthy" and active_jobs_total == 0 and queued_jobs == 0:
        bottleneck_text = f"Idle · 0 queued · {summary.get('online_backends', 0)}/{summary.get('total_backends', 0)} online"
    else:
        bottleneck_text = f"{bottleneck} · {queued_jobs} queued"

    wf_work_sec = round(sum(host_work_sec.values()), 1)
    wf_waste_sec = round(sum(host_waste_sec.values()), 1)
    wf_total_sec = round(wf_work_sec + wf_waste_sec, 1)
    wf_work_pct = round(100.0 * wf_work_sec / wf_total_sec, 1) if wf_total_sec > 0 else 0
    wf_waste_pct = round(100.0 * wf_waste_sec / wf_total_sec, 1) if wf_total_sec > 0 else 0

    return {
        "ts": ts_sec,
        "scheduler": {
            "host": scheduler_host or (hosts[0]["name"] if hosts else "local"),
            "ok": int(summary.get("online_backends", 0)) > 0,
            "draining": any(h["jobs"]["draining"] for h in hosts),
            "error": "",
            "activeJobs": active_jobs_total,
            "workJobs": active_jobs_total,
            "runnerJobs": 0,
            "queuedJobs": queued_jobs,
            "usedCpus": total_used_cpus,
            "budgetCpus": total_budget_cpus,
        },
        "flow": {
            "score": flow_score,
            "level": flow_level,
            "active": active_jobs_total > 0 or queued_jobs > 0,
            "windowSec": window_sec,
            "bottleneck": bottleneck_text,
            "primarySharePct": 100,
            "penalties": {"queue": 0, "setup": 0, "waste": 0, "routing": 0, "offline": 0},
            "waterfall": {
                "totalSec": wf_total_sec, "workSec": wf_work_sec, "queueSec": 0, "setupSec": 0, "wasteSec": wf_waste_sec,
                "failedJobSec": wf_waste_sec, "cancelledJobSec": 0, "failedLandSec": 0, "failedDeploySec": 0,
                "largestFailedJob": None,
                "workPct": wf_work_pct, "queuePct": 0, "setupPct": 0, "wastePct": wf_waste_pct,
                "p50QueueSec": None, "maxQueueSec": None,
                "liveQueued": queued_jobs, "liveMaxWaitSec": 0,
            },
            "hosts": flow_hosts,
            "jobs": {
                "available": True,
                "done": int(stats.get("done", 0)),
                "failed": int(stats.get("failed", 0)),
                "active": active_jobs_total,
                "queued": queued_jobs,
                "p50QueueSec": None,
                "maxQueueSec": None,
                "p50RunSec": stats.get("p50_run_sec"),
                "waitingEvents": 0,
                "topWaitReason": "",
            },
            "land": {
                "available": False, "landed": 0, "rejected": 0, "queued": 0, "verifying": 0,
                "avgVerifySec": None, "p90VerifySec": None, "avgBatchSize": None, "wastePct": 0,
                "bisectedBatches": 0, "failedBatches": 0, "deployStatus": "", "deployBuildSec": 0,
                "deployFailed1h": 0,
            },
            "diagnostics": {
                "failingChecks": stats.get("failing_checks", []),
                "slowestChecks": stats.get("slowest_checks", []),
                "recentFailures": stats.get("recent_failures", []),
                "recurringCauses": [],
            },
            "dailyHistory": [],
        },
        "hosts": hosts,
    }


def fetch_once(fleet_bin: str, scheduler: str, window_sec: int, db_path: str = DEFAULT_FLEET_DB) -> dict:
    raw = subprocess.check_output([fleet_bin, "snapshot", "--json"], text=True, timeout=15)
    snap = json.loads(raw)
    ts_sec = float(snap.get("ts_ms", int(time.time() * 1000))) / 1000.0
    db_stats = read_db_stats(db_path, window_sec, now_sec=ts_sec)
    return format_snapshot(snap, scheduler_host=scheduler, window_sec=window_sec, db_stats=db_stats)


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
