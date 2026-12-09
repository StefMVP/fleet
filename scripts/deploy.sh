#!/usr/bin/env bash
# Build fleet once and deploy it to every fleet host. Refuses a binary that cannot build the
# configured session host, installs atomically, restarts the daemon on one host, and rolls back
# if the daemon does not stay up on the new binary.
#
#   scripts/deploy.sh            # hosts: lab mini1 mini2, daemon on lab
#   FLEET_DEPLOY_HOSTS="lab" FLEET_SERVICE_HOST=lab scripts/deploy.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
HOSTS="${FLEET_DEPLOY_HOSTS:-lab mini1 mini2}"
SERVICE_HOST="${FLEET_SERVICE_HOST:-lab}"
FEATURES="${FLEET_FEATURES-herdr}"
HEALTH_SECS="${FLEET_DEPLOY_HEALTH_SECS:-15}"
BIN="${CARGO_TARGET_DIR:-target}/release/fleet"

echo "==> Build $(git rev-parse --short HEAD) with features: ${FEATURES:-none}"
cargo build --release --bin fleet ${FEATURES:+--features "$FEATURES"}
want="$(sha256sum "$BIN" | cut -c1-16)"

# The daemon fails at start when the binary lacks the configured session host adapter
# (for example herdr-core without --features herdr). Check that here, before any install.
echo "==> Preflight: new binary builds the configured session host"
"$BIN" sessions --json >/dev/null

on() { # on HOST CMD: run locally for this host, else over ssh
    local host="$1"; shift
    if [ "$host" = "$(hostname)" ]; then bash -c "$*"; else ssh -o BatchMode=yes "$host" "$*"; fi
}

install_cmd='set -e; cd ~/.local/bin; [ -f fleet ] && cp -f fleet fleet.prev; chmod 755 fleet.new; mv -f fleet.new fleet; ln -sfn fleet job; sha256sum fleet | cut -c1-16'
for host in $HOSTS; do
    if [ "$host" = "$(hostname)" ]; then
        install -Dm755 "$BIN" "$HOME/.local/bin/fleet.new"
    else
        scp -q "$BIN" "$host:.local/bin/fleet.new"
    fi
    got="$(on "$host" "$install_cmd")"
    [ "$got" = "$want" ] || { echo "FAIL $host installed $got, want $want" >&2; exit 1; }
    echo "    $host $got"
done

echo "==> Restart fleet.service on $SERVICE_HOST and hold it for ${HEALTH_SECS}s"
health_cmd="systemctl --user restart fleet.service
for _ in \$(seq 1 $HEALTH_SECS); do
    sleep 1
    [ \"\$(systemctl --user is-active fleet.service)\" = active ] || continue
    pid=\$(systemctl --user show fleet.service -p ExecMainPID --value)
    [ \"\$(sha256sum /proc/\$pid/exe 2>/dev/null | cut -c1-16)\" = $want ] || continue
    n=\$(systemctl --user show fleet.service -p NRestarts --value)
    [ \"\${first:=\$n}\" = \"\$n\" ] || { echo restarting; exit 1; }
    ok=\$((\${ok:-0} + 1))
done
[ \"\${ok:-0}\" -ge $((HEALTH_SECS / 2)) ]"
if on "$SERVICE_HOST" "$health_cmd"; then
    echo "OK fleet $want live on $SERVICE_HOST; installed on: $HOSTS"
    exit 0
fi

echo "FAIL daemon did not stay up on $want; rolling back every host" >&2
for host in $HOSTS; do
    on "$host" 'cd ~/.local/bin && [ -f fleet.prev ] && mv -f fleet.prev fleet' || true
done
on "$SERVICE_HOST" 'systemctl --user restart fleet.service; journalctl --user -u fleet.service -n 5 --no-pager' >&2 || true
exit 1
