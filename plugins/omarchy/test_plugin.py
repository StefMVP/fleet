#!/usr/bin/env python3
"""Unit tests for the Omarchy Fleet bar plugin (local_usage.py and fleet.py)."""
from __future__ import annotations

import json
import os
import sqlite3
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import fleet as fleet_plugin
import local_usage


class TestLocalUsage(unittest.TestCase):
    def test_herdr_attribution_ancestor_and_env_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            term_path = os.path.join(tmp, "terminals.json")
            with open(term_path, "w", encoding="utf-8") as fh:
                json.dump(
                    {
                        "terminals": {
                            "5099": {
                                "address": "t6bn",
                                "name": None,
                                "state": "live",
                                "pid": 1000,
                                "labels": {"where": "corrections / eod-footage"},
                            },
                            "5100": {
                                "address": "t6fs",
                                "name": "worker",
                                "state": "live",
                                "pid": 2000,
                                "labels": {"where": "fleet / plugin"},
                            },
                        }
                    },
                    fh,
                )

            pid_map, tid_map = local_usage.load_herdr_terminals(term_path)
            ppid_map = {1000: 1, 1001: 1000, 1002: 1001, 3000: 1}

            # Ancestor tree walk: grandchild 1002 -> 1001 -> 1000 (t6bn / corrections)
            space, tid = local_usage.attribute_pid_to_herdr(
                1002, ppid_map, pid_map, tid_map, env_reader=lambda _p, _k: ""
            )
            self.assertEqual(space, "corrections")
            self.assertEqual(tid, "t6bn")

            # Fallback via HC_TERMINAL_ID when detached from PID tree
            space2, tid2 = local_usage.attribute_pid_to_herdr(
                3000,
                ppid_map,
                pid_map,
                tid_map,
                env_reader=lambda p, k: "t6fs" if p == 3000 and k == "HC_TERMINAL_ID" else "",
            )
            self.assertEqual(space2, "fleet")
            self.assertEqual(tid2, "t6fs")

    def test_clean_process_label(self) -> None:
        self.assertEqual(
            local_usage.clean_process_label(["/usr/bin/python3", "-u", "/opt/bin/pace-twin.py"], "python3"),
            "pace-twin.py",
        )
        self.assertEqual(
            local_usage.clean_process_label(["/usr/lib/slack/slack --gpu-preferences=AAA"], "slack"),
            "slack",
        )
        self.assertEqual(
            local_usage.clean_process_label(["app.asar --enable-sandbox"], "electron"),
            "electron",
        )

    def test_group_cpu_samples_rolls_up_and_splits_other(self) -> None:
        samples = [
            {"pct": 25.0, "cmd": "pace-twin", "space": "corrections", "terminal": "t6bn", "managed": False},
            {"pct": 24.5, "cmd": "pace-twin", "space": "corrections", "terminal": "t6bn", "managed": False},
            {"pct": 20.0, "cmd": "pace-twin", "space": "corrections", "terminal": "t6bn", "managed": False},
            {"pct": 10.0, "cmd": "rustc", "space": "fleet", "terminal": "t6fs", "managed": True},
            {"pct": 5.0, "cmd": "chromium", "space": "", "terminal": "", "managed": False},
            {"pct": 3.0, "cmd": "quickshell", "space": "", "terminal": "", "managed": False},
            {"pct": 1.2, "cmd": "Hyprland", "space": "", "terminal": "", "managed": False},
            {"pct": 0.8, "cmd": "herdr-app", "space": "", "terminal": "", "managed": False},
        ]
        top, other = local_usage.group_cpu_samples(samples, top_n=4)
        self.assertEqual(len(top), 5)  # 4 top + 1 Other workloads
        self.assertEqual(top[0]["label"], "pace-twin (×3)")
        self.assertEqual(top[0]["space"], "corrections")
        self.assertEqual(top[0]["pct"], 69.5)
        self.assertTrue(top[0]["unrouted"])
        self.assertFalse(top[1]["unrouted"])
        self.assertTrue(top[4]["isOther"])
        self.assertEqual(top[4]["label"], "Other workloads")
        self.assertEqual(top[4]["pct"], 2.0)
        self.assertEqual(len(other), 2)

    def test_parse_nvidia_smi_outputs(self) -> None:
        gpu_csv = "NVIDIA GeForce RTX 2080 Ti, 24, 2544, 11264, 41\n"
        compute_csv = (
            "2206, /usr/bin/hex, 1511\n"
            "832921, /usr/lib/chromium/chromium --type=gpu-process, 141\n"
            "3724190, /usr/lib/chromium/chromium --type=gpu-process, 59\n"
        )
        pmon_out = (
            "# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n"
            "0 1728 G 4 2 - - - - 129 0 Hyprland\n"
            "0 2206 C+G 18 10 - - - - 1511 0 hex\n"
            "0 832921 C+G - - - - - - 141 0 renderD128\n"
        )
        gpu = local_usage.parse_nvidia_smi_outputs(
            gpu_csv,
            compute_csv,
            pmon_out,
            proc_name_lookup=lambda pid: {2206: "hex", 1728: "Hyprland", 832921: "chromium", 3724190: "chromium"}.get(pid, ""),
            space_lookup=lambda pid: "ai" if pid == 2206 else "",
        )
        self.assertTrue(gpu["available"])
        self.assertEqual(gpu["name"], "RTX 2080 Ti")
        self.assertEqual(gpu["utilPct"], 24)
        self.assertEqual(gpu["memUsedMb"], 2544)
        self.assertEqual(gpu["memTotalMb"], 11264)
        self.assertEqual(gpu["tempC"], 41)
        self.assertEqual(gpu["processes"][0]["label"], "hex")
        self.assertEqual(gpu["processes"][0]["pct"], 18)
        self.assertEqual(gpu["processes"][0]["space"], "ai")
        chrom = [p for p in gpu["processes"] if p["label"].startswith("chromium")]
        self.assertEqual(len(chrom), 1)
        self.assertEqual(chrom[0]["label"], "chromium (×2)")
        self.assertEqual(chrom[0]["memMb"], 200)

        # Missing GPU output -> available: False
        empty = local_usage.parse_nvidia_smi_outputs("", "", "")
        self.assertFalse(empty["available"])
        self.assertEqual(empty["processes"], [])

    def test_load_fleet_backends(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            toml_path = os.path.join(tmp, "fleet.toml")
            with open(toml_path, "w", encoding="utf-8") as fh:
                fh.write(
                    "[backends.lab]\nenabled = true\n"
                    "[backends.mini1]\nssh = 'mini1'\nenabled = true\n"
                    "[backends.old]\nssh = 'old'\nenabled = false\n"
                )
            backends = local_usage.load_fleet_backends(toml_path)
            self.assertEqual(list(backends.keys()), ["lab", "mini1"])


class TestFleetPlugin(unittest.TestCase):
    def test_read_db_stats_and_format_snapshot(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db_path = os.path.join(tmp, "fleet.db")
            conn = sqlite3.connect(db_path)
            conn.execute(
                """
                CREATE TABLE sandbox_tasks (
                    id TEXT PRIMARY KEY,
                    repo TEXT NOT NULL,
                    check_name TEXT NOT NULL,
                    command_json TEXT NOT NULL,
                    cpus INTEGER NOT NULL,
                    memory_mb INTEGER NOT NULL,
                    state TEXT NOT NULL,
                    backend TEXT,
                    sandbox_name TEXT,
                    attempt INTEGER NOT NULL DEFAULT 0,
                    exit_code INTEGER,
                    stdout TEXT,
                    stderr TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    trace_id TEXT,
                    rev TEXT
                )
                """
            )
            now_ms = int(time.time() * 1000)
            conn.executemany(
                """
                INSERT INTO sandbox_tasks
                (id, repo, check_name, command_json, cpus, memory_mb, state, backend, sandbox_name, exit_code, created_at_ms, updated_at_ms, trace_id)
                VALUES (?, ?, ?, '[]', ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                [
                    ("run-1", "fleet", "unit-tests", 4, 4096, "running", "mini1", "sb-1", None, now_ms - 15000, now_ms, "tr-1"),
                    ("run-2", "/home/example/Work/demo-app", "cargo-test", 4, 4096, "failed", "mini2", "sb-2", 1, now_ms - 60000, now_ms - 30000, "tr-2"),
                    ("run-3", "fleet", "clippy", 2, 2048, "succeeded", "mini1", "sb-3", 0, now_ms - 50000, now_ms - 40000, "tr-3"),
                ],
            )
            conn.commit()
            conn.close()

            stats = fleet_plugin.read_db_stats(db_path, window_sec=3600, now_sec=now_ms / 1000.0)
            self.assertTrue(stats["available"])
            self.assertEqual(stats["done"], 1)
            self.assertEqual(stats["failed"], 1)
            self.assertEqual(stats["active"], 1)
            self.assertEqual(len(stats["active_by_host"]["mini1"]), 1)
            self.assertEqual(stats["failing_checks"][0]["name"], "demo-app · cargo-test")
            self.assertEqual(stats["slowest_checks"][0]["name"], "demo-app · cargo-test")

            snap = {
                "ts_ms": now_ms,
                "summary": {"flow_score": 92, "bottleneck": "healthy", "online_backends": 2, "total_backends": 2, "queued_jobs": 0},
                "nodes": [
                    {
                        "health": "normal",
                        "queued_jobs": 0,
                        "telemetry": {
                            "name": "mini1",
                            "availability": "online",
                            "budget_cpus": 16,
                            "used_cpus": 4,
                            "budget_memory_mb": 32768,
                            "used_memory_mb": 4096,
                            "used_jobs": 1,
                            "max_jobs": 6,
                            "total_memory_mb": 65536,
                            "available_memory_mb": 48000,
                            "disk_total_mb": 1000000,
                            "disk_free_mb": 500000,
                            "cpu_pct": 25.0,
                            "ssh_rtt_ms": 2,
                        },
                    }
                ],
            }
            formatted = fleet_plugin.format_snapshot(snap, scheduler_host="lab", window_sec=3600, db_stats=stats)
            self.assertEqual(len(formatted["hosts"][0]["jobs"]["items"]), 1)
            self.assertEqual(formatted["hosts"][0]["jobs"]["items"][0]["check"], "unit-tests")
            self.assertEqual(formatted["flow"]["jobs"]["done"], 1)
            self.assertEqual(formatted["flow"]["jobs"]["failed"], 1)
            self.assertEqual(formatted["flow"]["diagnostics"]["failingChecks"][0]["name"], "demo-app · cargo-test")

    def test_read_db_stats_missing_file_graceful(self) -> None:
        stats = fleet_plugin.read_db_stats("/nonexistent/fleet.db", window_sec=3600)
        self.assertFalse(stats["available"])
        self.assertEqual(stats["done"], 0)

    def test_format_snapshot_propagates_per_host_temp_thresholds(self) -> None:
        snap = {
            "ts_ms": 1_700_000_000_000,
            "summary": {"flow_score": 100, "bottleneck": "healthy", "online_backends": 2, "total_backends": 2, "queued_jobs": 0},
            "nodes": [
                {
                    "health": "normal",
                    "queued_jobs": 0,
                    "telemetry": {
                        "name": "lab",
                        "availability": "online",
                        "budget_cpus": 8,
                        "used_cpus": 0,
                        "budget_memory_mb": 24576,
                        "used_memory_mb": 0,
                        "used_jobs": 0,
                        "max_jobs": 2,
                        "total_memory_mb": 65536,
                        "available_memory_mb": 42000,
                        "disk_total_mb": 1000000,
                        "disk_free_mb": 500000,
                        "cpu_pct": 45.1,
                        "temp_c": 102.0,
                        "temp_crit_c": 115.0,
                        "temp_warn_c": 110.0,
                        "temp_crit_override_c": 114.0,
                        "ssh_rtt_ms": 0,
                    },
                },
                {
                    "health": "normal",
                    "queued_jobs": 0,
                    "telemetry": {
                        "name": "mini1",
                        "availability": "online",
                        "budget_cpus": 16,
                        "used_cpus": 0,
                        "budget_memory_mb": 57344,
                        "used_memory_mb": 0,
                        "used_jobs": 0,
                        "max_jobs": 6,
                        "total_memory_mb": 65536,
                        "available_memory_mb": 55000,
                        "disk_total_mb": 1000000,
                        "disk_free_mb": 500000,
                        "cpu_pct": 12.0,
                        "temp_c": 44.0,
                        "temp_crit_c": 105.0,
                        "ssh_rtt_ms": 2,
                    },
                },
            ],
        }
        formatted = fleet_plugin.format_snapshot(snap, scheduler_host="lab", window_sec=3600)
        lab_cpu = formatted["hosts"][0]["cpu"]
        mini1_cpu = formatted["hosts"][1]["cpu"]
        self.assertEqual(lab_cpu["tempWarnC"], 110.0)
        self.assertEqual(lab_cpu["tempCritC"], 114.0)
        self.assertEqual(mini1_cpu["tempWarnC"], 88)
        self.assertEqual(mini1_cpu["tempCritC"], 96)


if __name__ == "__main__":
    unittest.main()
