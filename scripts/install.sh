#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> Building release fleet binary"
BUILD_FEATURES="${FLEET_FEATURES:-}"
if [ -z "$BUILD_FEATURES" ] && {
    command -v hc >/dev/null 2>&1 ||
        grep -Eq '^[[:space:]]*adapter[[:space:]]*=[[:space:]]*"herdr-core"' "$HOME/.config/fleet/fleet.toml" 2>/dev/null
}; then
    BUILD_FEATURES="herdr"
fi
if [ -n "$BUILD_FEATURES" ]; then
    cargo build --release --bin fleet --features "$BUILD_FEATURES"
else
    cargo build --release --bin fleet
fi

install -Dm755 "${CARGO_TARGET_DIR:-target}/release/fleet" "$HOME/.local/bin/fleet"
ln -sfn fleet "$HOME/.local/bin/job"
echo "Installed $HOME/.local/bin/fleet (+ job alias)"

if [ -d "$HOME/.config/omarchy/plugins" ]; then
    ln -sfn "$ROOT/plugins/omarchy" "$HOME/.config/omarchy/plugins/fleet"
    echo "Linked Omarchy plugin: $HOME/.config/omarchy/plugins/fleet -> $ROOT/plugins/omarchy"
fi

DOCTOR_JSON="$("$HOME/.local/bin/fleet" doctor --json)"
printf '%s\n' "$DOCTOR_JSON"
python3 - <<'PY' "$DOCTOR_JSON"
import json, sys
report = json.loads(sys.argv[1])
runners = report.get("github_runners") or {}
if runners.get("runner_host") and not runners.get("healthy"):
    sys.exit(f"ERROR: runner host detected but GitHub Actions runners are unhealthy: {runners}")
PY
