#!/usr/bin/env bash
set -eu
if [[ ${1:-} != --fleet-check-flags && ${FLEET_ALLOW_REAL_DISPLAY:-} != 1 ]]; then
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
features=TouchpadOverscrollHistoryNavigation,OverlayScrollbar,VaapiIgnoreDriverChecks,AcceleratedVideoDecodeLinuxGL,VaapiOnNvidiaGPUs
profile=(--ozone-platform=wayland "--enable-features=$features" --ignore-gpu-blocklist
  --use-gl=angle --use-angle=gl --enable-gpu --disable-software-rasterizer
  --disable-gpu-memory-buffer-video-frames)
# The image carries the same switches as the desktop. Reject drift on managed hosts.
desktop=${XDG_CONFIG_HOME:-$HOME/.config}/chromium-flags.conf
if [[ -f $desktop || ${1:-} == --fleet-check-flags ]]; then
  if ! diff -u --label fleet --label "$desktop" <(printf '%s\n' "${profile[@]}" | sort -u) \
      <(grep -E '^--(ozone-platform=|enable-features=|ignore-gpu-blocklist|use-gl=|use-angle=|enable-gpu|disable-software-rasterizer|disable-gpu-memory-buffer-video-frames)' "$desktop" | sort -u) >&2; then
    echo "Chromium GPU flags differ from fleet. Run dotfiles install.sh chromium --apply." >&2
    exit 2
  fi
fi
if [[ ${1:-} == --fleet-check-flags ]]; then exit 0; fi
if [[ -e /proc/driver/nvidia/version ]]; then
  export LIBVA_DRIVER_NAME=nvidia NVD_BACKEND=direct
  [[ -x $browser ]] || browser=/snap/bin/chromium
fi
args+=("${profile[@]}")
if [[ ! -d $XDG_RUNTIME_DIR ]]; then
  XDG_RUNTIME_DIR=$(mktemp -d)
  private_runtime=$XDG_RUNTIME_DIR
fi
state=$(mktemp -d "$XDG_RUNTIME_DIR/fleet-browser.XXXXXXXX")
weston=$(command -v weston || true)
if [[ -z $weston && -x $HOME/.local/bin/weston ]]; then
  weston=$HOME/.local/bin/weston
fi
if [[ -n $weston ]]; then
  export WAYLAND_DISPLAY=${state##*/}-socket
  # At the default 60 Hz, Weston's headless repaint cycle caps GB10 near 39 FPS.
  # Keep default desktop-shell (not kiosk-shell) so Playwright can resize viewports
  # larger than 1920x1080 (e.g. 2048x1110, 1600x1200) without fullscreen protocol errors.
  "$weston" --backend=headless --socket="$WAYLAND_DISPLAY" --no-config --idle-time=0 --width=1920 --height=1080 --refresh-rate=120000 --use-gl 3>&- 4>&- &
elif [[ -x $HOME/.local/bin/gamescope ]]; then
  # Fallback only when Weston is unavailable; gamescope omits wl_subcompositor so
  # Chromium subsurface popups (link status bubble, download bubble) can crash.
  # shellcheck disable=SC2016
  "$HOME/.local/bin/gamescope" --backend headless --expose-wayland -r 120 -w 1920 -h 1080 -- \
    bash -c 'echo "$WAYLAND_DISPLAY" > "$1/display"; exec tail --pid="$2" -f /dev/null' _ "$state" "$BASHPID" 3>&- 4>&- &
else
  echo "Fleet Chromium requires weston (preferred) or ~/.local/bin/gamescope." >&2
  exit 2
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
