pragma Singleton
import QtCore
import QtQuick
import Quickshell.Io

QtObject {
  id: root

  property Settings preferences: Settings {
    category: "fleet"
    property int windowSec: 3600
  }

  function selectWindow(seconds) {
    if (preferences.windowSec === seconds) return
    preferences.windowSec = seconds
    restartCollector()
  }

  property var hostList: ["local"]
  property string schedulerHost: "local"
  property real intervalSec: 5.0
  property bool loaded: false
  property bool stale: false
  property bool refreshing: false
  property var snapshot: placeholderSnapshot(["local"], "local")

  function validHost(name) {
    return /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(String(name || ""))
  }

  function placeholderSnapshot(hosts, scheduler) {
    return {
      ts: 0,
      scheduler: {
        host: scheduler,
        ok: false,
        draining: false,
        error: "Connecting…",
        activeJobs: 0,
        workJobs: 0,
        runnerJobs: 0,
        queuedJobs: 0,
        usedCpus: 0,
        budgetCpus: 0
      },
      flow: {
        score: 100,
        level: 0,
        active: false,
        windowSec: 3600,
        bottleneck: "Connecting…",
        primarySharePct: 100,
        penalties: { queue: 0, setup: 0, waste: 0, routing: 0, offline: 0 },
        waterfall: {
          totalSec: 0, workSec: 0, queueSec: 0, setupSec: 0, wasteSec: 0,
          workPct: 0, queuePct: 0, setupPct: 0, wastePct: 0,
          p50QueueSec: null, maxQueueSec: null, liveQueued: 0, liveMaxWaitSec: 0
        },
        hosts: [],
        jobs: { available: false, done: 0, failed: 0, active: 0, queued: 0, p50QueueSec: null, maxQueueSec: null, p50RunSec: null, waitingEvents: 0, topWaitReason: "" },
        land: { available: false, landed: 0, rejected: 0, queued: 0, verifying: 0, avgVerifySec: null, wastePct: 0, bisectedBatches: 0, deployStatus: "", deployBuildSec: 0 }
      },
      hosts: hosts.map(function(name) {
        return {
          name: name,
          backend: name === scheduler ? "local" : name,
          online: true,
          error: "",
          lastSeen: 0,
          level: 0,
          statusLabel: "",
          cpu: null,
          ram: null,
          storage: null,
          jobs: {
            available: false,
            active: 0,
            work: 0,
            runners: 0,
            queued: 0,
            draining: false,
            usedCpus: 0,
            budgetCpus: 0,
            usedMemoryMb: 0,
            budgetMemoryMb: 0,
            hostError: "",
            waitReasons: [],
            items: [],
            level: 0
          }
        }
      })
    }
  }

  function configure(hosts, scheduler, interval) {
    var cleanHosts = []
    if (Array.isArray(hosts)) {
      for (var i = 0; i < hosts.length; i++) {
        var h = String(hosts[i] || "").trim()
        if (validHost(h) && cleanHosts.indexOf(h) === -1) cleanHosts.push(h)
      }
    }
    if (cleanHosts.length === 0) cleanHosts = ["local"]
    var cleanSched = validHost(scheduler) ? String(scheduler).trim() : cleanHosts[0]
    var cleanInterval = Math.max(2.0, Math.min(60.0, Number(interval) || 5.0))

    var changed = cleanHosts.join(",") !== root.hostList.join(",")
      || cleanSched !== root.schedulerHost
      || Math.abs(cleanInterval - root.intervalSec) > 0.01

    if (!changed) return
    root.hostList = cleanHosts
    root.schedulerHost = cleanSched
    root.intervalSec = cleanInterval
    if (!root.loaded) root.snapshot = placeholderSnapshot(cleanHosts, cleanSched)
    restartCollector()
  }

  function collectorCommand() {
    return [
      "python3",
      Qt.resolvedUrl("../fleet.py").toString().replace(/^file:\/\//, ""),
      "--hosts", root.hostList.join(","),
      "--scheduler", root.schedulerHost,
      "--interval", String(root.intervalSec),
      "--flow-window", String(root.preferences.windowSec)
    ]
  }

  function restartCollector() {
    restartTimer.stop()
    if (fleetProc.running) {
      fleetProc.running = false
    }
    fleetProc.command = collectorCommand()
    fleetProc.running = true
  }

  function refresh() {
    root.refreshing = true
    if (fleetProc.running) {
      fleetProc.write("refresh\n")
    } else {
      restartCollector()
    }
  }

  property Process reader: Process {
    id: fleetProc
    command: root.collectorCommand()
    stdinEnabled: true
    running: true
    stdout: SplitParser {
      onRead: function(line) {
        try {
          var parsed = JSON.parse(line)
          if (!parsed || !Array.isArray(parsed.hosts)) return
          root.snapshot = parsed
          root.loaded = true
          root.stale = false
          root.refreshing = false
          staleTimer.restart()
        } catch (error) {
          console.warn("Fleet status: invalid snapshot")
        }
      }
    }
    onExited: {
      root.refreshing = false
      restartTimer.start()
    }
  }

  property Timer restart: Timer {
    id: restartTimer
    interval: 5000
    onTriggered: {
      fleetProc.command = root.collectorCommand()
      fleetProc.running = true
    }
  }

  property Timer staleWatch: Timer {
    id: staleTimer
    interval: 25000
    onTriggered: root.stale = true
  }

  property IpcHandler ipc: IpcHandler {
    target: "fleet.store"
    function snapshot(): string { return JSON.stringify(root.snapshot) }
    function refresh(): void { root.refresh() }
  }
}
