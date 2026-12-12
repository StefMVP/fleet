#!/usr/bin/env bash
set -eu
if [[ ${FLEET_ALLOW_REAL_DISPLAY:-} != 1 ]]; then
  if [[ $(hostname -s) == lab || -n ${DISPLAY:-} || -n ${WAYLAND_DISPLAY:-} ]]; then
    echo "Fleet Chromium requires a worker with no desktop display. Use a fleet browser job." >&2
    exit 2
  fi
fi
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET
args=()
for arg; do
  case "$arg" in
    --display=*|--headless*|--enable-unsafe-swiftshader|--use-angle=*|--use-gl=*|--ozone-platform=*) ;;
    *) args+=("$arg");;
  esac
done
WAYLAND_DISPLAY=unavailable
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
browser=/usr/bin/chromium
features=VaapiIgnoreDriverChecks,AcceleratedVideoDecodeLinuxGL
if [[ -e /proc/driver/nvidia/version ]]; then
  export LIBVA_DRIVER_NAME=nvidia NVD_BACKEND=direct
  features+=,VaapiOnNvidiaGPUs
  [[ -x $browser ]] || browser=/snap/bin/chromium
fi
args+=(--ignore-gpu-blocklist "--enable-features=$features" --use-gl=angle --use-angle=gl --enable-gpu --ozone-platform=wayland)
if [[ ! -d $XDG_RUNTIME_DIR ]]; then
  XDG_RUNTIME_DIR=$(mktemp -d)
  private_runtime=$XDG_RUNTIME_DIR
fi
state=$(mktemp -d "$XDG_RUNTIME_DIR/fleet-browser.XXXXXXXX")
if [[ -x $HOME/.local/bin/gamescope ]]; then
  # The child publishes the socket selected by gamescope.
  # shellcheck disable=SC2016
  "$HOME/.local/bin/gamescope" --backend headless --expose-wayland -w 1920 -h 1080 -- \
    bash -c 'echo "$WAYLAND_DISPLAY" > "$1/display"; exec tail --pid="$2" -f /dev/null' _ "$state" "$BASHPID" 3>&- 4>&- &
else
  export WAYLAND_DISPLAY=${state##*/}-socket
  weston --backend=headless --socket="$WAYLAND_DISPLAY" --no-config --idle-time=0 --width=1920 --height=1080 --use-gl 3>&- 4>&- &
fi
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" || true; rm -rf "$state"; if [[ -n ${private_runtime:-} ]]; then rmdir "$private_runtime" || true; fi' EXIT
for _ in {1..100}; do
  if [[ -s $state/display ]]; then
    export WAYLAND_DISPLAY
    read -r WAYLAND_DISPLAY < "$state/display"
  fi
  if [[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]; then
    "$browser" "${args[@]}"
    exit $?
  fi
  kill -0 "$pid"
  sleep .05
done
exit 1
