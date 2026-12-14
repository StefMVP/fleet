<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/banner-dark.webp">
  <img src="docs/readme/banner-light.webp" width="100%" alt="fleet top shows three hosts by CPU pressure, and fleet job run sends a test job to worker-1, the host with the most headroom">
</picture>

# fleet

Turn the spare machines on your desk into one cluster. fleet runs coding agents, sandboxed jobs, and heavy tests on whichever box has room.

## Hardware video playback on Linux

Run `fleet browser install` on each Linux browser worker. This installs a per-user
Chromium launcher and Playwright CLI configuration. Host jobs put the launcher
on PATH and expose its absolute path in `PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH`.
Pass that value as Playwright's `executablePath`. A bare Playwright launch
does not read this variable.

Install system Chromium, the GPU's VA-API driver, and Weston with GL support
(on PATH or at `~/.local/bin/weston`). Weston is preferred over Gamescope
because Weston exposes `wl_subcompositor` for Chromium popups such as link
hover status bubbles and download bubbles, whereas Gamescope omits it. The
launcher runs a private Wayland display because Chromium's headless backend
can advertise HEVC and then fail to import the decoded frames. Use Node 18+,
FFmpeg with libx264 and libx265, and
`npm install --prefix ~/.cache/fleet/browser --ignore-scripts playwright-core@1.58.2`
for the check. No browser download is needed.

Run `fleet job run --backend HOST -- fleet browser check`. Add `--plain` to
measure the system binary alone. The check verifies link hover and file
download subsurfaces plus MSE support, advancing
frames, nonzero width, error-free completion, VA-API and 60 of 60 frames
with zero drops for each synthetic sample. A WebGL2 canvas must sustain at
least 59.5 FPS during playback at 1440 × 900. A failed check exits nonzero.
The launcher rejects lab and
desktop display variables. Use a worker without a desktop session.

For GB10, build the ARM64 image on a Spark with
`docker build -t fleet-browser:1 -f crates/fleet-cli/src/browser.Dockerfile crates/fleet-cli/src`.
The NVIDIA driver must have DRM modesetting enabled. A GPU job must expose
the render node and NVIDIA video and graphics libraries. Run
`fleet browser spark-check HOST` from the Spark router. This submits a GPU
job with the same check and off-screen launcher. Use `--gpu --image fleet-browser:1`
for browser jobs. The image includes Node, Python Playwright and Playwright CLI.
For Node or Python API launches pass `PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH` as
the executable path. The image does not download bundled browsers.

Use the minis for playback checks. Route 3D performance proofs to Sparks.
Lab requires separate authorization for an isolated off-screen probe.
Use Weston with headless `--refresh-rate` support. Both compositors run at
120 Hz. On managed desktops, run the dotfiles installer with
`./install.sh chromium --apply`. The launcher reports differences between
the installed GPU flags and the image profile before starting Chromium.

Run `fleet browser spark-check spark1 --twin-dir /mnt/data/fixture` for
a 60-second replay. The worker form is `fleet browser check --twin-dir DIR`.
Stage the private packed page as `private.html`, each recording as
`<start>.mp4` (Unix seconds), and a `manifest.json` like this on the worker.
Include clips covering the warmup and the full minute. The page must expose
its canvas frame counter and recording timestamps. The check intercepts
the page's loopback requests and requires a visible 60% blend, advancing
video and at least 59.5 rendered FPS.

```json
{
  "reportUrl": "http://127.0.0.1:7795/api/reports/example/raw",
  "store": "123",
  "camera": "ch01",
  "start": "2026-01-01T00:00:00Z",
  "clips": [{"start": 1767225600, "duration": 75}]
}
```

## Why

- **Stop melting your laptop.** Ten agents and a test suite on one machine make everything slow. fleet reads the real load on each box (CPU, memory, IO, heat and free disk) and runs each job in a local, Docker or microsandbox environment where it fits.
- **Each agent gets its own space.** `fleet spawn` starts a coding agent in its own Git worktree and terminal session, so agents never step on each other's files.
- **Checks you can trust.** `fleet gate` runs your repository's checks in tiers, skips what did not change, and stops at the first failure.
- **Work that fleet did not start still counts.** `fleet lease` holds CPU and memory for other work, so the scheduler does not pile more on top.
- **The same tools on every box.** `fleet env check` and `fleet env sync` keep tools and assets the same on each host.
- **No polling.** `fleet watch` waits for a GitHub run, a landing or a job, then wakes your agent session. A stall sends a warning wake and the watch keeps going until the final wake.
- **See the whole cluster.** `fleet top` shows host health and the bottleneck. `fleet sizing` shows how big each kind of job really is.

## Architecture

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/readme/architecture-dark.webp">
    <source media="(prefers-color-scheme: light)" srcset="docs/readme/architecture-light.webp">
    <img src="docs/readme/architecture-light.webp" width="100%" alt="Architecture: fleet-cli calls fleet-core, the crate with no I/O, and the adapter crates around it own SQLite, SSH, sandboxes, worktrees and sessions">
  </picture>
</p>

Fleet uses Ports and Adapters. The core has no I/O. Adapters own the shell, SSH, tmux and SQLite.

| Crate | Role |
|---|---|
| `fleet-core` | Domain types, config schema, attempt-fenced state machine, placement, quota and gate rules. No I/O. |
| `fleet-store` | SQLite store in WAL mode: ledger, attempts, events, resource samples, leases, drain state. |
| `fleet-adapters` | Ports and adapters: session host, sandbox provider, agent client, transport, clock. |
| `fleet-host-herdr` | Optional Herdr session host, behind the `herdr` feature. |
| `fleet-scheduler` | Host telemetry over procfs, sysfs and SSH, rebalance planner and live snapshot. |
| `fleet-job` | Sandbox engine, crash recovery, result cache and Git bundle transfer. |
| `fleet-dispatch` | Worktree manager, checkpoint handoff, fenced progress and signal delivery. |
| `fleet-cli` | The `fleet` binary and the `job` alias. |

## Quick start

`fleet` is one Rust binary. The `job` alias runs the same binary as `fleet job`.

You need Linux, Git, Rust 1.89 or newer, the `lld` linker and `tmux`. Remote workers need SSH.

```sh
git clone https://github.com/StefMVP/fleet.git && cd fleet
cargo build --release --bin fleet
install -Dm755 target/release/fleet ~/.local/bin/fleet
ln -sf fleet ~/.local/bin/job
fleet init --write
fleet doctor
```

To update several hosts, configure a `systemd_binary` environment in `.land/config.json` and run `land deploy --env hosts`. It builds once, runs preflight, installs atomically on each host, restarts `fleet.service`, and rolls back if the daemon does not stay up.

Add a check graph to your repository and run the fast tier:

```sh
fleet gate init --write
fleet gate run --tier pre-submit
```

Run work on the best backend and watch the hosts:

```sh
fleet route --cpus 4 --memory-mb 4096
fleet job run --repo acme/shop --check unit -- cargo test
fleet batch --repo acme/shop --fail-fast \
  --spec 'lint|4|4096|cargo clippy' \
  --spec 'unit|4|4096|cargo test'
fleet top
```

## Compared with other tools

| | Picks a host by live load | Check graph with cache | Agent in its own worktree | Needs a server |
|---|---|---|---|---|
| **fleet** | Yes: CPU, memory and IO pressure, temperature, disk | Yes | Yes | No |
| [GNU Parallel](https://www.gnu.org/software/parallel/) `--sshlogin` | No: fixed job slots | No | No | No |
| [Nomad](https://developer.hashicorp.com/nomad) | Declared resources | No | No | Yes |
| Self-hosted [GitHub Actions](https://docs.github.com/en/actions/hosting-your-own-runners) runners | First free runner | Per workflow | No | GitHub |

Use fleet when you run agents and checks on a few machines that you own and also use for other work.

## Configure

Fleet reads `~/.config/fleet/fleet.toml`, or the file in `FLEET_CONFIG`. `fleet init --write` makes a starter file. The scheduler reads pressure stall information (PSI) for CPU, memory and IO on each host, plus temperature and free disk. `fleet schema` prints the JSON Schema. See [examples/fleet.toml](examples/fleet.toml).

```toml
[owner]
workspaces = ["owner-ws"]        # Fleet does not spawn into or close these
paths = ["~/src/shop"]           # Owner checkouts; agents get worktrees

[session_host]
adapter = "tmux"                 # "tmux", "herdr" or "json"

[backends.workstation]
provider = "local"
cpus = 8
memory_mb = 16384
max_jobs = 4

[backends.worker-1]
provider = "microsandbox"        # "local", "docker" or "microsandbox"
ssh = "worker-1"                 # SSH host alias, multiplexed
cpus = 16
memory_mb = 32768
capabilities = ["docker", "kvm"]

[throughput]
cpu_pressure_limit = 25.0        # Stop new jobs above 25% CPU PSI
disk_reserve_mb = 10240          # Keep 10 GB free
```

Each repository declares its checks in `checks.toml`. `fleet gate` runs this graph per tier (`pre-submit`, `land`, `ci`), caches results by tree hash and aborts on the first failure:

```toml
presets = ["rust-workspace", "sim-check"]

[check.unit]
run = "cargo test --workspace"
tier = "pre-submit"
inputs = ["crates/**", "Cargo.lock"]

[env]
tools = ["git", "cargo"]          # Checked on each host by fleet env check
```

## Optional adapters and presets

| Part | Kind | Notes |
|---|---|---|
| `tmux` | Session host | Default. Needs only `tmux`. |
| `herdr` | Session host | Opt-in Cargo feature (`default = []`). Enable with `--features herdr`; default binary uses `tmux`. |
| `json` | Session host | External plugin. Set `command` in `[session_host]`. |
| `local`, `docker`, `microsandbox` | Sandbox provider | `ssh` on a backend runs the provider on that host. |
| [`plugins/omarchy`](plugins/omarchy/README.md) | Status bar | Reads `fleet snapshot --json`. |
| `rust-workspace` | Gate preset | `cargo fmt`, Clippy, tests, `cargo-machete`, `cargo-deny`. |
| `python-ruff` | Gate preset | Ruff lint, Ruff format, Python tests. Runs `ruff`, else the pinned `uvx ruff`; fails when neither is on PATH. |
| `nextjs-biome` | Gate preset | Biome and `tsc` in `ui/`. |
| `testing-playbook` | Gate preset | `test-guard` on changed tests. |
| `sim-check` | Gate preset | Seeded simulation worlds from `sim.toml`. |
| `self-hosted-actions` | Gate preset | `actions-policy check` on workflow files. |
| `design-lint` | Gate preset | `design lint readme README.md`. |

`fleet gate init` detects the stacks in a repository and selects the presets.

<details>
<summary><b>Verification and security</b></summary>

- **Explicit state machines.** Each job attempt carries an `(attempt, lease_epoch)` fence. A stale worker cannot write progress or proof.
- **TLA+.** TLC checks 7 specs (21 safe and unsafe configs): dispatch fencing, scheduler admission, drain and rebalance, sandbox cleanup, session attach, watch wakes and lease lifecycle.
- **`sim-check`.** 5 deterministic simulation targets run seeded fault worlds. 14 mutants remove one guard each and must fail.
- **Property tests.** Ephyra runs coverage-guided property tests on the state code.
- **Safe Rust.** The workspace sets `unsafe_code = "forbid"` and denies `unwrap`, `expect` and `panic` in Clippy.
- **Supply chain.** `cargo-deny` checks licenses, advisories and sources.
- **Owner checkouts.** Fleet resolves paths and reads the Git worktree registry before it spawns. It refuses plain folders, foreign repositories and links into owner files.

</details>

## License

MIT. See [LICENSE](LICENSE).
