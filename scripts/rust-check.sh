#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> 1. Format check"
cargo fmt --all -- --check

echo "==> 2. Clippy (all targets, all features)"
cargo clippy --workspace --all-targets --all-features -- -D warnings

echo "==> 3. Clippy (no default features: proves zero Herdr coupling in core)"
cargo clippy --workspace --all-targets --no-default-features -- -D warnings

echo "==> 4. Architectural boundary check (no core crate may depend on fleet-host-herdr)"
python3 - <<'PY'
import json, subprocess, sys
meta = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1", "--no-deps"], text=True))
forbidden_callers = {"fleet-core", "fleet-store", "fleet-adapters", "fleet-scheduler", "fleet-job", "fleet-dispatch"}
violations = []
for pkg in meta["packages"]:
    if pkg["name"] in forbidden_callers:
        for dep in pkg["dependencies"]:
            if dep["name"] == "fleet-host-herdr":
                violations.append(f"{pkg['name']} depends on fleet-host-herdr")
if violations:
    sys.exit("Architecture boundary violation:\n" + "\n".join(violations))
print("PASS: core crate dependency DAG is Herdr-free")
PY

echo "==> 4b. Structural bug-class lints (shell tilde safety, config parse warnings, Omarchy plugin)"
python3 - <<'PY'
import json, pathlib, re, subprocess, sys

root = pathlib.Path(".")
errors = []

# 1. Prevent POSIX `${var#~/}` unescaped tilde expansion bug in Rust strings & shell scripts.
tilde_re = re.compile(r"\$\{[^}]*#~/")
for path in list(root.glob("crates/**/*.rs")) + list(root.glob("scripts/*.sh")):
    if path.name == "rust-check.sh":
        continue
    text = path.read_text(errors="ignore")
    for idx, line in enumerate(text.splitlines(), 1):
        if tilde_re.search(line):
            errors.append(f"{path}:{idx}: unescaped POSIX tilde pattern '#~/' (use '#\\~/' instead)")

# 2. Prevent silent swallowing of FleetConfig::from_toml parse failures.
silent_cfg_re = re.compile(r"FleetConfig::from_toml\([^)]*\)\s*\.(?:ok\(\)\.)?unwrap_or_default\(\)")
for path in root.glob("crates/**/*.rs"):
    text = path.read_text(errors="ignore")
    for idx, line in enumerate(text.splitlines(), 1):
        if silent_cfg_re.search(line):
            errors.append(f"{path}:{idx}: silent FleetConfig::from_toml().unwrap_or_default() hides broken configs; warn on stderr")

# 3. Validate all repo shell scripts, Omarchy collector syntax, manifest JSON, and Store.qml host guard.
for sh in sorted(root.glob("scripts/*.sh")):
    res = subprocess.run(["bash", "-n", str(sh)], capture_output=True, text=True)
    if res.returncode != 0:
        errors.append(f"{sh}: bash -n failed: {res.stderr.strip()}")

collector = root / "plugins/omarchy/fleet.py"
if collector.exists():
    res = subprocess.run(["python3", "-m", "py_compile", str(collector)], capture_output=True, text=True)
    if res.returncode != 0:
        errors.append(f"{collector}: py_compile failed: {res.stderr.strip()}")

manifest = root / "plugins/omarchy/manifest.json"
if manifest.exists():
    try:
        m = json.loads(manifest.read_text())
        if not m.get("id") or not m.get("entryPoints", {}).get("barWidget"):
            errors.append(f"{manifest}: missing required id or entryPoints.barWidget")
    except Exception as exc:
        errors.append(f"{manifest}: invalid JSON: {exc}")

store_qml = root / "plugins/omarchy/store/Store.qml"
if store_qml.exists():
    qml_text = store_qml.read_text()
    if "cleanHosts.length === 0" not in qml_text:
        errors.append(f"{store_qml}: missing empty cleanHosts guard before assigning schedulerHost")

# 4. Prevent SshDirSandboxProvider::create from skipping upfront remote workdir validation.
sandbox_rs = root / "crates/fleet-adapters/src/sandbox.rs"
if sandbox_rs.exists():
    sb_text = sandbox_rs.read_text()
    if not re.search(r'if \[ ! -d \\?"\$wd\\?" \]', sb_text):
        errors.append(f"{sandbox_rs}: SshDirSandboxProvider::create must validate '[ ! -d \"$wd\" ]' before mkdir")

# 5. Prevent fleet code or install/deploy scripts from disabling, stopping, masking, or deleting
# GitHub Actions runner units or credentials, and enforce runner health check in doctor + install.sh.
destructive_re = re.compile(r"\b(?:disable|mask|stop|rm|unlink|remove_file|remove_dir)\b")
runner_asset_re = re.compile(r"(?:github-runners|job-github-runners|gh-actions|actions-runner-jit)")
for path in list(root.glob("crates/**/*.rs")) + list(root.glob("scripts/*.sh")):
    if path.name == "rust-check.sh":
        continue
    text = path.read_text(errors="ignore")
    if path.suffix == ".rs" and "#[cfg(test)]" in text:
        text = text.split("#[cfg(test)]", 1)[0]
    for idx, line in enumerate(text.splitlines(), 1):
        if destructive_re.search(line) and runner_asset_re.search(line):
            errors.append(f"{path}:{idx}: must never stop/disable/mask/remove GitHub Actions runner assets")

commands_rs = root / "crates/fleet-cli/src/commands.rs"
if commands_rs.exists():
    cmd_text = commands_rs.read_text()
    for required in ("github-runners-light.service", "github-runners-med.service", "github-runners.service", "\"github_runners\""):
        if required not in cmd_text:
            errors.append(f"{commands_rs}: cmd_doctor must check {required}")

install_sh = root / "scripts/install.sh"
if install_sh.exists():
    inst_text = install_sh.read_text()
    if "github_runners" not in inst_text or "runner_host" not in inst_text:
        errors.append(f"{install_sh}: must enforce github_runners health when runner_host is true")

# 6. Prevent HerdrSessionHost from regressing to unattached hidden spawns or wrong core binary.
herdr_rs = root / "crates/fleet-host-herdr/src/lib.rs"
if herdr_rs.exists():
    herdr_text = herdr_rs.read_text().split("#[cfg(test)]", 1)[0]
    if 'core_bin: "herdr-core"' in herdr_text:
        errors.append(f"{herdr_rs}: ProcessHerdrRunner default core_bin must be 'hc', not 'herdr-core'")
    if "herdr.space=" not in herdr_text:
        errors.append(f"{herdr_rs}: HerdrSessionHost must label visible sessions with herdr.space=<id>")
    if "verify_and_name_attachment" not in herdr_text:
        errors.append(f"{herdr_rs}: HerdrSessionHost must verify and name tab attachment after creation")

# 7. Prevent regression of CLI leading-flag guard and flat hardcoded 96C thermal cutoff.
main_rs = root / "crates/fleet-cli/src/main.rs"
if main_rs.exists():
    main_text = main_rs.read_text().split("#[cfg(test)]", 1)[0]
    if "validate_cli_argv" not in main_text:
        errors.append(f"{main_rs}: main() must call fleet_core::cli_guard::validate_cli_argv before Cli::parse_from")

sched_rs = root / "crates/fleet-core/src/scheduler.rs"
if sched_rs.exists():
    sched_text = sched_rs.read_text().split("#[cfg(test)]", 1)[0]
    if "t >= 96.0" in sched_text or "t >= 88.0" in sched_text:
        errors.append(f"{sched_rs}: classify_node_health must use thermal headroom (crit - temp), not flat 96C/88C")
    if "abs_cpu_bonus" in sched_text:
        errors.append(f"{sched_rs}: evaluate_backend must not reintroduce static abs_cpu_bonus skew")

if commands_rs.exists():
    cmd_text = commands_rs.read_text().split("#[cfg(test)]", 1)[0]
    if "reconcile_orphan_sessions" not in cmd_text:
        errors.append(f"{commands_rs}: cmd_serve must reconcile unattached orphan child sessions on every tick")

if errors:
    sys.exit("Structural bug-class lint failed:\n" + "\n".join(errors))
print("PASS: structural bug-class lints clean")
PY

echo "==> 5. Workspace tests"
if cargo nextest --version >/dev/null 2>&1; then
    cargo nextest run --workspace --all-features
else
    cargo test --workspace --all-features
fi

echo "==> 6. Ephyra coverage-guided PBT (ephyra-labs)"
if [ "${FLEET_SKIP_EPHYRA:-0}" != "1" ] && [ -d "$ROOT/ephyra-labs" ]; then
    (cd "$ROOT/ephyra-labs" && RUST_TEST_THREADS=1 cargo test -- --nocapture)
fi

echo "==> 7. Dependency & security audit (cargo-machete, cargo-deny, cargo-audit)"
if command -v cargo-machete >/dev/null 2>&1; then
    cargo machete
fi
if [ -f "$ROOT/deny.toml" ] && command -v cargo-deny >/dev/null 2>&1; then
    cargo deny check
elif command -v cargo-audit >/dev/null 2>&1; then
    cargo audit
fi

echo "==> 8. Deterministic simulation gate (sim-check + guard-off mutants)"
if command -v agent-tool >/dev/null 2>&1; then
    agent-tool sim-check --all
fi

echo "==> 9. Formal TLA+ model checks (safe + unsafe mutant configs)"
if [ "${FLEET_SKIP_TLC:-0}" != "1" ] && [ -x "$ROOT/scripts/run-tlc-proofs.sh" ]; then
    bash "$ROOT/scripts/run-tlc-proofs.sh"
fi

echo "ALL RUST CHECKS PASSED"
