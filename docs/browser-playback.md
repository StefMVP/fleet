# Hardware video playback on Linux

Run `fleet browser install` on each Linux browser worker. This installs a per-user Chromium launcher and Playwright CLI configuration. Host jobs put the launcher on `PATH` and set its absolute path in `PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH`. Pass that value as Playwright's `executablePath`. A bare Playwright launch does not read this variable.

## Worker prerequisites

Install system Chromium, your GPU's VA-API driver, and Weston with GL support (on `PATH` or at `~/.local/bin/weston`). Weston is preferred over Gamescope because Weston exposes `wl_subcompositor` for Chromium popups such as link hover status bubbles and download bubbles. The launcher runs a private Wayland display because Chromium's headless backend can advertise HEVC and then fail to import decoded frames.

For the verification check, install Node 18+, FFmpeg with `libx264` and `libx265`, and Playwright Core:

```sh
npm install --prefix ~/.cache/fleet/browser --ignore-scripts playwright-core@1.58.2
```

No browser download is needed.

## Verify a worker

Run `fleet browser check` on a headless worker (without an active desktop session):

```sh
fleet job run --backend worker-1 -- fleet browser check
```

Add `--plain` to measure the system binary alone. The check verifies link hover and file download subsurfaces, MSE support, advancing frames, nonzero video width, VA-API decode, and 60 of 60 frames with zero drops for each synthetic sample. A WebGL2 canvas must sustain at least 59.5 FPS at 1440 x 900 during playback. A failed check exits nonzero.

The launcher rejects desktop display variables so browser probes do not attach to an interactive desktop session.

## Containerized GPU workers

To run browser jobs inside a GPU container, build the container image from `crates/fleet-cli/src/browser.Dockerfile`:

```sh
docker build -t fleet-browser:1 -f crates/fleet-cli/src/browser.Dockerfile crates/fleet-cli/src
```

Enable DRM modesetting in your GPU driver and expose the render node and GPU graphics libraries to the container. Submit containerized browser jobs with `--gpu --image fleet-browser:1` and pass `PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH` as the executable path for Node or Python Playwright launches.
