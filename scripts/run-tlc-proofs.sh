#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TLC_JAR="${FLEET_TLC_JAR:-$HOME/.cache/fleet/tla2tools.jar}"

if ! command -v java >/dev/null 2>&1 || [ ! -f "$TLC_JAR" ]; then
    echo "TLC proof check skipped: java or $TLC_JAR missing" >&2
    exit 1
fi

run_tlc() {
    local spec="$1"
    local cfg="$2"
    local expect="$3" # pass | fail
    local tmpdir
    tmpdir="$(mktemp -d)"
    trap 'rm -rf "$tmpdir"' RETURN
    set +e
    java -XX:+UseParallelGC -cp "$TLC_JAR" tlc2.TLC -deadlock -workers 2 -metadir "$tmpdir" -config "$cfg" "$spec" >"$tmpdir/out.log" 2>&1
    local rc=$?
    set -e
    if [ "$expect" = "pass" ] && [ "$rc" -ne 0 ]; then
        echo "FAIL: expected TLC PASS for $cfg" >&2
        tail -n 30 "$tmpdir/out.log" >&2
        exit 1
    fi
    if [ "$expect" = "fail" ] && [ "$rc" -eq 0 ]; then
        echo "FAIL: expected TLC VIOLATION for unsafe mutant $cfg, but it passed!" >&2
        exit 1
    fi
    echo "PASS ($expect): $(basename "$(dirname "$cfg")")/$(basename "$cfg")"
}

run_tlc "$ROOT/proofs/dispatch-fencing/DispatchAttemptFencing.tla" "$ROOT/proofs/dispatch-fencing/safe.cfg" pass
run_tlc "$ROOT/proofs/dispatch-fencing/DispatchAttemptFencing.tla" "$ROOT/proofs/dispatch-fencing/unsafe-no-fence.cfg" fail

run_tlc "$ROOT/proofs/scheduler-rebalance/SchedulerDrainRebalance.tla" "$ROOT/proofs/scheduler-rebalance/safe.cfg" pass
run_tlc "$ROOT/proofs/scheduler-rebalance/SchedulerDrainRebalance.tla" "$ROOT/proofs/scheduler-rebalance/unsafe-admit-draining.cfg" fail
run_tlc "$ROOT/proofs/scheduler-rebalance/SchedulerDrainRebalance.tla" "$ROOT/proofs/scheduler-rebalance/unsafe-double-place.cfg" fail

run_tlc "$ROOT/proofs/job-lifecycle/JobSandboxCleanup.tla" "$ROOT/proofs/job-lifecycle/safe.cfg" pass
run_tlc "$ROOT/proofs/job-lifecycle/JobSandboxCleanup.tla" "$ROOT/proofs/job-lifecycle/unsafe-no-error-cleanup.cfg" fail
run_tlc "$ROOT/proofs/job-lifecycle/JobSandboxCleanup.tla" "$ROOT/proofs/job-lifecycle/unsafe-poison-sample.cfg" fail

run_tlc "$ROOT/proofs/session-attach/SessionAttachment.tla" "$ROOT/proofs/session-attach/safe.cfg" pass
run_tlc "$ROOT/proofs/session-attach/SessionAttachment.tla" "$ROOT/proofs/session-attach/unsafe-no-space-label.cfg" fail
run_tlc "$ROOT/proofs/session-attach/SessionAttachment.tla" "$ROOT/proofs/session-attach/unsafe-skip-verify.cfg" fail
run_tlc "$ROOT/proofs/session-attach/SessionAttachment.tla" "$ROOT/proofs/session-attach/unsafe-skip-daemon-reconcile.cfg" fail
run_tlc "$ROOT/proofs/session-attach/SessionAttachment.tla" "$ROOT/proofs/session-attach/unsafe-skip-pre-trust.cfg" fail
run_tlc "$ROOT/proofs/session-attach/SessionAttachment.tla" "$ROOT/proofs/session-attach/unsafe-skip-readiness.cfg" fail
run_tlc "$ROOT/proofs/session-attach/SessionAttachment.tla" "$ROOT/proofs/session-attach/unsafe-labeled-as-mounted.cfg" fail

run_tlc "$ROOT/proofs/watch-lifecycle/WatchLifecycle.tla" "$ROOT/proofs/watch-lifecycle/safe.cfg" pass
run_tlc "$ROOT/proofs/watch-lifecycle/WatchLifecycle.tla" "$ROOT/proofs/watch-lifecycle/unsafe-double-wake.cfg" fail
run_tlc "$ROOT/proofs/watch-lifecycle/WatchLifecycle.tla" "$ROOT/proofs/watch-lifecycle/unsafe-stale-label.cfg" fail
run_tlc "$ROOT/proofs/watch-lifecycle/WatchLifecycle.tla" "$ROOT/proofs/watch-lifecycle/unsafe-stall-terminal.cfg" fail
run_tlc "$ROOT/proofs/watch-lifecycle/WatchLifecycle.tla" "$ROOT/proofs/watch-lifecycle/unsafe-skip-stalled-poll.cfg" fail

run_tlc "$ROOT/proofs/scheduler-admission/SchedulerAdmission.tla" "$ROOT/proofs/scheduler-admission/safe.cfg" pass
run_tlc "$ROOT/proofs/scheduler-admission/SchedulerAdmission.tla" "$ROOT/proofs/scheduler-admission/unsafe-skip-cap.cfg" fail
run_tlc "$ROOT/proofs/scheduler-admission/SchedulerAdmission.tla" "$ROOT/proofs/scheduler-admission/unsafe-skip-thermal.cfg" fail
run_tlc "$ROOT/proofs/scheduler-admission/SchedulerAdmission.tla" "$ROOT/proofs/scheduler-admission/unsafe-ignore-overflow.cfg" fail

run_tlc "$ROOT/proofs/lease-lifecycle/LeaseLifecycle.tla" "$ROOT/proofs/lease-lifecycle/safe.cfg" pass
run_tlc "$ROOT/proofs/lease-lifecycle/LeaseLifecycle.tla" "$ROOT/proofs/lease-lifecycle/unsafe-double-lease.cfg" fail
run_tlc "$ROOT/proofs/lease-lifecycle/LeaseLifecycle.tla" "$ROOT/proofs/lease-lifecycle/unsafe-skip-expiry.cfg" fail
