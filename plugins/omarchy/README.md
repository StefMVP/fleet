# Fleet Omarchy Plugin

Self-contained Omarchy top-bar widget (`Panel.qml`, `FleetCard.qml`, `FlowCard.qml`, `store/Store.qml`) backed by the compiled Rust `fleet` CLI (`fleet snapshot --json`).

## Install

```sh
bash scripts/install.sh
omarchy restart shell
```

## Verify

```sh
omarchy-shell fleet.store snapshot
python3 plugins/omarchy/fleet.py --once
```
