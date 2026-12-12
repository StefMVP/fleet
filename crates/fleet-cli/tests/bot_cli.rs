use std::process::Command;

use tempfile::TempDir;

fn run_fleet(tmp: &TempDir, args: &[&str]) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_fleet");
    let config_dir = tmp.path().join("herdr-bots-config");
    let state_dir = tmp.path().join("herdr-bots-state");
    let systemd_dir = tmp.path().join("systemd-user");
    let fleet_state = tmp.path().join("fleet-state");
    let fleet_cfg = tmp.path().join("fleet.toml");
    let out = Command::new(bin)
        .args(args)
        .env("HERDR_BOTS_CONFIG", &config_dir)
        .env("HERDR_BOTS_STATE", &state_dir)
        .env("HERDR_BOTS_SYSTEMD", &systemd_dir)
        .env("FLEET_STATE_DIR", &fleet_state)
        .env("FLEET_CONFIG", &fleet_cfg)
        .output();
    assert!(out.is_ok(), "failed to execute fleet binary");
    out.unwrap_or_else(|_| unreachable!())
}

#[test]
#[allow(clippy::too_many_lines)]
fn bot_cli_full_lifecycle_and_snapshot_contract() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws)?;

    // 1. Save two bots
    let payload_a = serde_json::json!({
        "name": "alpha",
        "cwd": ws.display().to_string(),
        "warm": true,
        "agent": ["antigravity", "--model", "gemini-4-neon-medium"],
        "notify_policy": "only_if_actionable",
        "triggers": [
            {
                "id": "check",
                "schedule": "*:00/15",
                "gate": "echo ready-payload",
                "cooldown_min": 15,
                "prompt": "Handle payload"
            }
        ],
        "role_text": "# Alpha Bot\nConcise helper."
    })
    .to_string();
    let res = run_fleet(&tmp, &["bot", "save", &payload_a]);
    assert!(
        res.status.success(),
        "save alpha failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );

    let payload_b = serde_json::json!({
        "name": "beta",
        "cwd": ws.display().to_string(),
        "warm": false,
        "notify_policy": "always",
        "triggers": [
            {
                "id": "silent-gate",
                "schedule": "*-*-* 10:00:00 America/Chicago",
                "gate": "exit 3",
                "prompt": "Should not run"
            }
        ]
    })
    .to_string();
    let res = run_fleet(&tmp, &["bot", "save", &payload_b]);
    assert!(res.status.success());

    // 2. Get bot config + ROLE.md
    let res = run_fleet(&tmp, &["bot", "get", "alpha"]);
    assert!(res.status.success());
    let got: serde_json::Value = serde_json::from_slice(&res.stdout)?;
    assert_eq!(got["name"], "alpha");
    assert_eq!(got["warm"], true);
    assert!(
        got["role_text"]
            .as_str()
            .unwrap_or("")
            .contains("# Alpha Bot")
    );

    // 3. Reorder
    let res = run_fleet(&tmp, &["bot", "reorder", "beta", "alpha"]);
    assert!(res.status.success());
    let reordered: serde_json::Value = serde_json::from_slice(&res.stdout)?;
    assert_eq!(reordered["order"], serde_json::json!(["beta", "alpha"]));

    // 4. Finish notify -> unread=true, then mark-read -> unread=false, then finish quiet
    let res = run_fleet(
        &tmp,
        &[
            "bot",
            "finish",
            "alpha",
            "--notify",
            "PR #42 ready",
            "--trigger",
            "check",
        ],
    );
    assert!(res.status.success());

    let res = run_fleet(&tmp, &["bot", "status", "--json", "--no-herdr"]);
    assert!(res.status.success());
    let status: serde_json::Value = serde_json::from_slice(&res.stdout)?;
    assert_eq!(status["bot_names"], serde_json::json!(["beta", "alpha"]));
    assert_eq!(status["bots"][1]["name"], "alpha");
    assert_eq!(status["bots"][1]["unread"], true);
    assert_eq!(status["bots"][1]["last_outcome"], "notify");
    assert_eq!(status["bots"][1]["summary"], "PR #42 ready");

    let res = run_fleet(&tmp, &["bot", "mark-read", "alpha"]);
    assert!(res.status.success());
    let res = run_fleet(&tmp, &["bot", "finish", "alpha", "--quiet"]);
    assert!(res.status.success());

    // 5. Pause + resume
    let res = run_fleet(&tmp, &["bot", "pause", "beta"]);
    assert!(res.status.success());
    let res = run_fleet(&tmp, &["bot", "trigger", "beta", "silent-gate"]);
    assert!(res.status.success());
    assert!(String::from_utf8_lossy(&res.stdout).contains("paused"));
    let res = run_fleet(&tmp, &["bot", "resume", "beta"]);
    assert!(res.status.success());

    // 6. Trigger gate exit 3 stays silent
    let res = run_fleet(&tmp, &["bot", "trigger", "beta", "silent-gate"]);
    assert!(res.status.success());
    assert!(String::from_utf8_lossy(&res.stdout).contains("gate silent (exit 3)"));

    // 7. Trigger dry-run runs gate and prints prompt
    let res = run_fleet(&tmp, &["bot", "trigger", "alpha", "check", "--dry-run"]);
    assert!(res.status.success());
    let dry: serde_json::Value = serde_json::from_slice(&res.stdout)?;
    assert_eq!(dry["bot"], "alpha");
    assert_eq!(dry["trigger"], "check");
    assert!(
        dry["prompt"]
            .as_str()
            .unwrap_or("")
            .contains("last-check.txt")
    );

    // 8. Sync timers preview
    let res = run_fleet(&tmp, &["bot", "sync-timers"]);
    assert!(res.status.success());
    let preview = String::from_utf8_lossy(&res.stdout);
    assert!(preview.contains("herdr-bot-alpha-check.timer"));
    assert!(preview.contains("herdr-bot-beta-silent-gate.timer"));

    // 9. `fleet snapshot --json` emits `bots` matching FleetSnapshotBotAdapter + parseBotState
    let res = run_fleet(&tmp, &["snapshot", "--json"]);
    assert!(
        res.status.success(),
        "snapshot failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let snap: serde_json::Value = serde_json::from_slice(&res.stdout)?;
    let bots = snap["bots"]
        .as_array()
        .ok_or("snapshot missing bots array")?;
    assert_eq!(bots.len(), 2);
    assert_eq!(bots[0]["name"], "beta");
    assert_eq!(bots[1]["name"], "alpha");
    assert_eq!(bots[1]["unread"], false);
    assert_eq!(bots[1]["last_outcome"], "quiet");
    assert_eq!(bots[1]["triggers"][0]["id"], "check");

    Ok(())
}
