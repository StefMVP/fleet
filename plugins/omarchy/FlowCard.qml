import QtQuick
import "store" as Fleet
import "Format.js" as Format

Item {
  id: root

  property var snapshot: null
  property bool loaded: false
  property bool stale: false
  property double nowMs: Date.now()

  property color fg: "#bebebe"
  property color accent: "#e68e0d"
  property color warn: "#f1c75b"
  property color urgent: "#ff5555"
  property color surface: "#121212"
  property string fontFamily: "monospace"
  property int titleSize: 14
  property int subtitleSize: 13
  property int bodySize: 12
  property int bodySmallSize: 11
  property int captionSize: 10
  property int animMs: 220

  signal switchViewRequested(string view)

  readonly property var fontFeatures: ({"zero": 1})
  readonly property var flow: snapshot && snapshot.flow ? snapshot.flow : null
  readonly property var periods: [900, 3600, 86400, 604800]
  readonly property var labels: ["15m", "1h", "24h", "1w"]
  readonly property string periodLabel: flow ? labels[periods.indexOf(flow.windowSec)] || "" : ""
  readonly property var wf: flow && flow.waterfall ? flow.waterfall : null
  readonly property var flowHosts: flow ? Format.toList(flow.hosts) : []
  readonly property var jobStats: flow && flow.jobs ? flow.jobs : null
  readonly property var landStats: flow && flow.land ? flow.land : null
  readonly property var diag: flow && flow.diagnostics ? flow.diagnostics : null
  readonly property var failingChecks: diag ? Format.toList(diag.failingChecks) : []
  readonly property var slowestChecks: diag ? Format.toList(diag.slowestChecks) : []
  readonly property var recentFailures: diag ? Format.toList(diag.recentFailures) : []
  readonly property var penaltyChips: Format.flowPenaltyChips(flow)
  readonly property bool isDark: surface.hslLightness < 0.5
  readonly property int scoreVal: flow ? Math.round(Format.clamp(flow.score, 0, 100)) : 0
  readonly property int flowLevel: flow ? Number(flow.level || 0) : 0
  readonly property bool flowActive: !!(flow && flow.active)
  readonly property color workColor: root.accent
  readonly property color queueColor: root.warn
  readonly property color setupColor: alpha(root.fg, isDark ? 0.44 : 0.38)
  readonly property color wasteColor: root.urgent

  implicitWidth: 660
  implicitHeight: contentCol.implicitHeight

  function alpha(c, a) {
    return Qt.rgba(c.r, c.g, c.b, a)
  }

  function scoreColor() {
    if (!root.loaded || !root.flow) return alpha(root.fg, 0.55)
    if (root.flowLevel >= 2) return root.urgent
    if (root.flowLevel === 1) return root.warn
    return root.flowActive ? root.accent : root.fg
  }

  function hostDotColor(h) {
    if (!h) return alpha(root.fg, 0.35)
    if (!h.online) return root.urgent
    if (Number(h.queuedJobs || 0) > 0) return root.warn
    if (h.tier !== "primary") {
      return (root.flow && root.flow.penalties && root.flow.penalties.routing > 0 && Number(h.sharePct || 0) > 0)
        ? root.warn : alpha(root.fg, 0.48)
    }
    if (Number(h.sharePct || 0) > 0 || Number(h.activeJobs || 0) > 0) return root.accent
    return alpha(root.fg, 0.48)
  }

  function hostSegmentColor(h, idx) {
    if (!h) return alpha(root.fg, 0.25)
    if (h.tier !== "primary") {
      return (root.flow && root.flow.penalties && root.flow.penalties.routing > 0)
        ? root.warn : alpha(root.fg, 0.34)
    }
    var alphas = [1.0, 0.65, 0.42, 0.28]
    return alpha(root.accent, alphas[idx % alphas.length])
  }

  Column {
    id: contentCol
    width: parent.width
    spacing: 12

    // ── Header ──────────────────────────────────────────────────────────
    Row {
      id: headerRow
      width: parent.width
      spacing: 8

      Text {
        id: titleText
        textFormat: Text.PlainText
        text: "Fleet flow"
        color: root.fg
        font.family: root.fontFamily
        font.pixelSize: root.titleSize
        font.bold: true
        font.features: root.fontFeatures
        anchors.verticalCenter: parent.verticalCenter
      }

      Rectangle {
        id: scorePill
        width: scoreText.implicitWidth + 12
        height: scoreText.implicitHeight + 4
        radius: 4
        color: root.alpha(root.scoreColor(), 0.16)
        border.width: 1
        border.color: root.alpha(root.scoreColor(), 0.42)
        anchors.verticalCenter: parent.verticalCenter

        Text {
          id: scoreText
          anchors.centerIn: parent
          textFormat: Text.PlainText
          text: Format.barFlowText(root.flow, root.loaded) + "/100"
          color: root.scoreColor()
          font.family: root.fontFamily
          font.pixelSize: root.bodySmallSize
          font.bold: true
          font.features: root.fontFeatures
        }
      }

      Item {
        height: 1
        width: Math.max(
          8,
          headerRow.width
            - titleText.implicitWidth
            - scorePill.width
            - viewToggle.width
            - headerRow.spacing * 3
        )
      }

      // Segmented [Hosts | Flow] switch
      Rectangle {
        id: viewToggle
        width: toggleRow.implicitWidth + 4
        height: 22
        radius: 4
        color: root.alpha(root.fg, 0.04)
        border.width: 1
        border.color: root.alpha(root.fg, 0.14)
        anchors.verticalCenter: parent.verticalCenter

        Row {
          id: toggleRow
          anchors.centerIn: parent
          spacing: 2

          Rectangle {
            width: hostsTabTxt.implicitWidth + 10
            height: 18
            radius: 3
            color: hostsTabMouse.containsMouse ? root.alpha(root.fg, 0.10) : "transparent"

            Text {
              id: hostsTabTxt
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "Hosts"
              color: root.alpha(root.fg, hostsTabMouse.containsMouse ? 0.90 : 0.62)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
            }

            MouseArea {
              id: hostsTabMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.switchViewRequested("hosts")
            }
          }

          Rectangle {
            width: flowTabTxt.implicitWidth + 10
            height: 18
            radius: 3
            color: root.alpha(root.accent, 0.20)

            Text {
              id: flowTabTxt
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "Flow"
              color: root.accent
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.bold: true
              font.features: root.fontFeatures
            }
          }
        }
      }

    }

    Row {
      spacing: 4
      Repeater {
        model: root.periods
        delegate: Rectangle {
          required property int index
          required property int modelData
          width: 42
          height: 22
          radius: 4
          color: root.alpha(root.fg, Fleet.Store.preferences.windowSec === modelData ? 0.20 : 0.05)
          Text {
            anchors.centerIn: parent
            textFormat: Text.PlainText
            text: root.labels[parent.index]
            color: root.fg
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
          }
          MouseArea {
            anchors.fill: parent
            onClicked: Fleet.Store.selectWindow(parent.modelData)
          }
        }
      }
    }

    Column {
      width: parent.width
      spacing: 3
      property bool expanded: false
      Text {
        textFormat: Text.PlainText
        text: parent.expanded ? "Daily land history ▴" : "Daily land history ▾"
        color: root.accent
        font.family: root.fontFamily
        font.pixelSize: root.bodySize
        MouseArea {
          anchors.fill: parent
          cursorShape: Qt.PointingHandCursor
          onClicked: parent.parent.expanded = !parent.parent.expanded
        }
      }
      Text {
        textFormat: Text.PlainText
        width: parent.width
        wrapMode: Text.Wrap
        visible: parent.expanded
        color: root.fg
        font.family: root.fontFamily
        font.pixelSize: root.captionSize
        text: "Local date · Landed / rejected · Verify per land · Submit to land p50 / p90"
      }
      Repeater {
        model: parent.expanded && root.flow ? root.flow.dailyHistory || [] : []
        Text {
          textFormat: Text.PlainText
          required property var modelData
          color: root.fg
          font.family: root.fontFamily
          font.pixelSize: root.captionSize
          width: parent.width
          wrapMode: Text.Wrap
          function duration(value) {
            return value == null ? "—" : Format.formatDurationShort(value)
          }
          text: modelData.date + (modelData.partial ? " (partial)" : "") + "   "
            + modelData.landed + " / " + modelData.rejected + "   "
            + duration(modelData.verifyPerLand) + "   "
            + duration(modelData.p50) + " / " + duration(modelData.p90)
        }
      }
    }

    // ── Bottleneck diagnosis + active penalties ─────────────────────────
    Rectangle {
      width: parent.width
      height: bottleneckCol.implicitHeight + 12
      radius: 4
      color: root.alpha(root.scoreColor(), root.flowLevel > 0 ? 0.10 : 0.05)
      border.width: 1
      border.color: root.alpha(root.scoreColor(), root.flowLevel > 0 ? 0.28 : 0.12)

      Column {
        id: bottleneckCol
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        anchors.leftMargin: 10
        anchors.rightMargin: 10
        spacing: 5

        Text {
          width: parent.width
          textFormat: Text.PlainText
          wrapMode: Text.Wrap
          text: root.stale
            ? "Stale reading — waiting for scheduler probe"
            : Format.sanitizeText(root.flow ? root.flow.bottleneck : "Reading fleet flow…", 512)
          color: root.flowLevel >= 2 ? root.urgent : (root.flowLevel === 1 ? root.warn : root.fg)
          font.family: root.fontFamily
          font.pixelSize: root.bodySmallSize
          font.bold: root.flowLevel > 0
          font.features: root.fontFeatures
        }

        Row {
          visible: root.penaltyChips.length > 0
          spacing: 6

          Repeater {
            model: root.penaltyChips

            delegate: Rectangle {
              required property string modelData
              width: penTxt.implicitWidth + 8
              height: penTxt.implicitHeight + 3
              radius: 3
              color: root.alpha(root.fg, 0.08)

              Text {
                id: penTxt
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: Format.sanitizeText(parent.modelData, 512)
                color: root.alpha(root.fg, 0.78)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
              }
            }
          }
        }
      }
    }

    Column {
      width: parent.width
      spacing: 4
      visible: root.wf && root.wf.wasteSec > 0
      function duration(seconds) {
        return seconds == null ? "unavailable" : Format.formatDurationShort(seconds)
      }
      Text {
        textFormat: Text.PlainText
        width: parent.width
        wrapMode: Text.Wrap
        text: root.wf ? "Failed jobs " + parent.duration(root.wf.failedJobSec)
          + " · Cancelled jobs " + parent.duration(root.wf.cancelledJobSec)
          + " · Failed land " + parent.duration(root.wf.failedLandSec)
          + " · Failed deploy " + parent.duration(root.wf.failedDeploySec) : ""
        color: root.fg
        font.family: root.fontFamily
        font.pixelSize: root.bodySmallSize
      }
      Text {
        readonly property var job: root.wf ? root.wf.largestFailedJob : null
        visible: !!job
        width: parent.width
        wrapMode: Text.Wrap
        textFormat: Text.PlainText
        text: job ? "Longest failed or cancelled job · " + job.id + " " + job.key
          + " · " + parent.duration(job.seconds) + " · " + job.state
          + " · " + (job.reason || "reason unavailable") : ""
        color: root.fg
        font.family: root.fontFamily
        font.pixelSize: root.captionSize
      }
      Repeater {
        model: root.diag ? root.diag.recurringCauses || [] : []
        Text {
          required property var modelData
          width: parent.width
          wrapMode: Text.Wrap
          textFormat: Text.PlainText
          text: modelData.count + " batches · " + parent.duration(modelData.seconds)
            + " · " + modelData.check + " · " + modelData.detail
            + " · latest #" + modelData.batches.join(", #")
          color: root.fg
          font.family: root.fontFamily
          font.pixelSize: root.captionSize
        }
      }
    }

    // ── Time Waterfall (1h) ─────────────────────────────────────────────
    Column {
      width: parent.width
      spacing: 6

      Row {
        width: parent.width

        Text {
          id: wfTitle
          textFormat: Text.PlainText
          text: "Time waterfall (" + root.periodLabel + ")"
          color: root.alpha(root.fg, 0.74)
          font.family: root.fontFamily
          font.pixelSize: root.bodySmallSize
          font.bold: true
          font.features: root.fontFeatures
        }

        Item {
          height: 1
          width: Math.max(4, parent.width - wfTitle.implicitWidth - wfQueueSummary.implicitWidth)
        }

        Text {
          id: wfQueueSummary
          textFormat: Text.PlainText
          text: {
            if (!root.wf) return "—"
            if (Number(root.wf.liveQueued || 0) > 0) {
              return root.wf.liveQueued + " queued · " + Format.formatDurationShort(root.wf.liveMaxWaitSec) + " wait"
            }
            if (root.wf.p50QueueSec !== null && root.wf.p50QueueSec !== undefined) {
              return "Queue p50 " + Format.formatQueueShort(root.wf.p50QueueSec)
                + " · max " + Format.formatQueueShort(root.wf.maxQueueSec)
            }
            return "0 queued"
          }
          color: (root.wf && Number(root.wf.liveQueued || 0) > 0) ? root.warn : root.alpha(root.fg, 0.62)
          font.family: root.fontFamily
          font.pixelSize: root.captionSize
          font.bold: !!(root.wf && Number(root.wf.liveQueued || 0) > 0)
          font.features: root.fontFeatures
        }
      }

      // 8px segmented bar: Work | Queue | Setup | Waste
      Rectangle {
        id: wfTrack
        width: parent.width
        height: 8
        radius: 4
        clip: true
        color: root.alpha(root.fg, 0.11)

        readonly property real total: root.wf ? Math.max(0, Number(root.wf.totalSec) || 0) : 0
        readonly property real wWork: total > 0 ? Math.round(width * (Number(root.wf.workSec || 0) / total)) : 0
        readonly property real wQueue: total > 0 ? Math.round(width * (Number(root.wf.queueSec || 0) / total)) : 0
        readonly property real wSetup: total > 0 ? Math.round(width * (Number(root.wf.setupSec || 0) / total)) : 0
        readonly property real wWaste: total > 0 ? Math.max(0, width - wWork - wQueue - wSetup) : 0

        Row {
          anchors.fill: parent
          spacing: 0

          Rectangle {
            width: wfTrack.wWork
            height: parent.height
            color: root.workColor
            Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
          }
          Rectangle {
            width: wfTrack.wQueue
            height: parent.height
            color: root.queueColor
            Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
          }
          Rectangle {
            width: wfTrack.wSetup
            height: parent.height
            color: root.setupColor
            Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
          }
          Rectangle {
            width: wfTrack.wWaste
            height: parent.height
            color: root.wasteColor
            Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
          }
        }
      }

      // Legend row (4 equal columns)
      Row {
        width: parent.width
        spacing: 8
        visible: wfTrack.total > 0

        Repeater {
          model: [
            { label: "Work", pct: root.wf ? root.wf.workPct : 0, sec: root.wf ? root.wf.workSec : 0, col: root.workColor },
            { label: "Queue", pct: root.wf ? root.wf.queuePct : 0, sec: root.wf ? root.wf.queueSec : 0, col: root.queueColor },
            { label: "Setup", pct: root.wf ? root.wf.setupPct : 0, sec: root.wf ? root.wf.setupSec : 0, col: root.setupColor },
            { label: "Waste", pct: root.wf ? root.wf.wastePct : 0, sec: root.wf ? root.wf.wasteSec : 0, col: root.wasteColor }
          ]

          delegate: Row {
            required property var modelData
            width: Math.floor((contentCol.width - 24) / 4)
            spacing: 5

            Rectangle {
              width: 6
              height: 6
              radius: 1.5
              color: parent.modelData.col
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              textFormat: Text.PlainText
              text: parent.modelData.label + " " + Math.round(Number(parent.modelData.pct || 0)) + "%"
              color: root.fg
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.bold: Number(parent.modelData.pct || 0) >= 20
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              textFormat: Text.PlainText
              text: Format.formatDurationShort(parent.modelData.sec)
              color: root.alpha(root.fg, 0.54)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }
          }
        }
      }

      Text {
        visible: wfTrack.total <= 0
        width: parent.width
        textFormat: Text.PlainText
        text: "No completed job or land activity in last " + root.periodLabel
        color: root.alpha(root.fg, 0.54)
        font.family: root.fontFamily
        font.pixelSize: root.captionSize
        font.features: root.fontFeatures
      }
    }

    Rectangle {
      width: parent.width
      height: 1
      color: root.alpha(root.fg, 0.09)
    }

    // ── Fleet Split (one row per machine) ────
    Column {
      width: parent.width
      spacing: 6

      Row {
        width: parent.width

        Text {
          id: splitTitle
          textFormat: Text.PlainText
          text: "Fleet split (" + root.periodLabel + ")"
          color: root.alpha(root.fg, 0.74)
          font.family: root.fontFamily
          font.pixelSize: root.bodySmallSize
          font.bold: true
          font.features: root.fontFeatures
        }

        Item {
          height: 1
          width: Math.max(4, parent.width - splitTitle.implicitWidth - splitSummary.implicitWidth)
        }

        Text {
          id: splitSummary
          textFormat: Text.PlainText
          text: {
            var p = root.flow ? Math.round(Number(root.flow.primarySharePct || 0)) : 100
            return "Primary " + p + "% · Overflow " + Math.max(0, 100 - p) + "%"
          }
          color: (root.flow && root.flow.penalties && root.flow.penalties.routing > 0)
            ? root.warn : root.alpha(root.fg, 0.62)
          font.family: root.fontFamily
          font.pixelSize: root.captionSize
          font.bold: !!(root.flow && root.flow.penalties && root.flow.penalties.routing > 0)
          font.features: root.fontFeatures
        }
      }

      // Proportional host share bar across all fleet machines
      Rectangle {
        id: splitTrack
        width: parent.width
        height: 6
        radius: 3
        clip: true
        color: root.alpha(root.fg, 0.11)

        Row {
          anchors.fill: parent
          spacing: 0

          Repeater {
            model: root.flowHosts.length

            delegate: Rectangle {
              required property int index
              readonly property var hostItem: root.flowHosts[index]
              width: Math.round(splitTrack.width * (Number(hostItem.sharePct || 0) / 100.0))
              height: parent.height
              color: root.hostSegmentColor(hostItem, index)
              Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
            }
          }
        }
      }

      // Per-host rows (ordered primary first, then overflow; scales to m3/m4 automatically)
      Column {
        width: parent.width
        spacing: 5

        Repeater {
          model: root.flowHosts.length

          delegate: Row {
            id: hostRow
            required property int index
            readonly property var h: root.flowHosts[index]
            width: parent.width
            spacing: 8

            Rectangle {
              width: 6
              height: 6
              radius: 3
              color: root.hostDotColor(hostRow.h)
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              width: 34
              textFormat: Text.PlainText
              wrapMode: Text.Wrap
              text: Format.sanitizeText(hostRow.h.label || hostRow.h.name, 10)
              color: hostRow.h.online ? root.fg : root.urgent
              font.family: root.fontFamily
              font.pixelSize: root.bodySmallSize
              font.bold: true
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }

            Rectangle {
              width: 56
              height: 15
              radius: 3
              color: hostRow.h.tier === "primary"
                ? root.alpha(root.accent, 0.12)
                : root.alpha(root.fg, 0.07)
              anchors.verticalCenter: parent.verticalCenter

              Text {
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: hostRow.h.tier === "primary" ? "primary" : "overflow"
                color: hostRow.h.tier === "primary" ? root.accent : root.alpha(root.fg, 0.62)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize - 1
                font.features: root.fontFeatures
              }
            }

            // Inline share meter
            Rectangle {
              width: 84
              height: 4
              radius: 2
              color: root.alpha(root.fg, 0.11)
              anchors.verticalCenter: parent.verticalCenter

              Rectangle {
                width: Number(hostRow.h.sharePct || 0) > 0
                  ? Math.max(3, Math.round(parent.width * Format.clamp(Number(hostRow.h.sharePct) / 100, 0, 1)))
                  : 0
                height: parent.height
                radius: parent.radius
                color: root.hostSegmentColor(hostRow.h, hostRow.index)
                Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
              }
            }

            Text {
              width: 102
              horizontalAlignment: Text.AlignRight
              textFormat: Text.PlainText
              text: Number(hostRow.h.workSec1h || 0) > 0
                ? Math.round(Number(hostRow.h.sharePct || 0)) + "% · " + Format.formatDurationShort(hostRow.h.workSec1h)
                : "0% · idle"
              color: Number(hostRow.h.workSec1h || 0) > 0 ? root.fg : root.alpha(root.fg, 0.48)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.bold: Number(hostRow.h.sharePct || 0) >= 35
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              width: 56
              horizontalAlignment: Text.AlignRight
              textFormat: Text.PlainText
              text: !hostRow.h.online
                ? "offline"
                : (hostRow.h.cpuPercent !== null && hostRow.h.cpuPercent !== undefined
                  ? "CPU " + Math.round(Number(hostRow.h.cpuPercent)) + "%"
                  : "CPU —")
              color: !hostRow.h.online ? root.urgent : root.alpha(root.fg, 0.68)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              width: 72
              horizontalAlignment: Text.AlignRight
              textFormat: Text.PlainText
              text: Number(hostRow.h.budgetCpus || 0) > 0
                ? hostRow.h.usedCpus + "/" + hostRow.h.budgetCpus + " vCPU"
                : "—"
              color: root.alpha(root.fg, 0.56)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              width: 72
              horizontalAlignment: Text.AlignRight
              textFormat: Text.PlainText
              text: (Number(hostRow.h.lands1h || 0) > 0 || Number(hostRow.h.failedLands1h || 0) > 0)
                ? (hostRow.h.lands1h + "ok/" + hostRow.h.failedLands1h + "f")
                : "—"
              color: Number(hostRow.h.failedLands1h || 0) > 0
                ? (Number(hostRow.h.lands1h || 0) === 0 ? root.urgent : root.warn)
                : root.alpha(root.fg, 0.52)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.bold: Number(hostRow.h.failedLands1h || 0) > 0
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              width: Math.max(44, hostRow.width - 6 - 34 - 56 - 84 - 102 - 56 - 72 - 72 - 64)
              horizontalAlignment: Text.AlignRight
              textFormat: Text.PlainText
              text: "q " + Format.formatQueueShort(hostRow.h.avgQueueSec)
              color: (hostRow.h.avgQueueSec !== null && hostRow.h.avgQueueSec !== undefined && Number(hostRow.h.avgQueueSec) >= 10)
                ? root.warn : root.alpha(root.fg, 0.52)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
              anchors.verticalCenter: parent.verticalCenter
            }
          }
        }
      }
    }

    Rectangle {
      width: parent.width
      height: 1
      color: root.alpha(root.fg, 0.09)
    }

    // ── Pipeline Pulse (Jobs | Land & Deploy) ───────────────────────────
    Item {
      width: parent.width
      implicitHeight: pulseRow.implicitHeight

      Row {
        id: pulseRow
        width: parent.width
        spacing: 21

        readonly property real halfW: Math.floor((width - spacing) / 2)

        // Jobs column
        Column {
          width: pulseRow.halfW
          spacing: 4

          Row {
            width: parent.width
            Text {
              id: jobHead
              textFormat: Text.PlainText
              text: "Jobs (" + root.periodLabel + ")"
              color: root.alpha(root.fg, 0.74)
              font.family: root.fontFamily
              font.pixelSize: root.bodySmallSize
              font.bold: true
              font.features: root.fontFeatures
            }
            Item { height: 1; width: Math.max(4, parent.width - jobHead.implicitWidth - jobCountTxt.implicitWidth) }
            Text {
              id: jobCountTxt
              textFormat: Text.PlainText
              text: !root.jobStats || !root.jobStats.available
                ? "unavailable"
                : (root.jobStats.done + " done" + (root.jobStats.failed > 0 ? " · " + root.jobStats.failed + " failed" : ""))
              color: (root.jobStats && root.jobStats.failed > 0) ? root.warn : root.fg
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
            }
          }

          Text {
            width: parent.width
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            text: !root.jobStats || !root.jobStats.available
              ? "Waiting for scheduler DB"
              : ("Queue p50 " + Format.formatQueueShort(root.jobStats.p50QueueSec)
                + " · max " + Format.formatQueueShort(root.jobStats.maxQueueSec)
                + " · run " + Format.formatQueueShort(root.jobStats.p50RunSec))
            color: root.alpha(root.fg, 0.62)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }

          Text {
            width: parent.width
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            text: !root.jobStats || !root.jobStats.available
              ? ""
              : (root.jobStats.waitingEvents > 0
                ? root.jobStats.waitingEvents + " wait event(s)" + (root.jobStats.topWaitReason ? " · " + Format.sanitizeText(root.jobStats.topWaitReason, 512) : "")
                : "0 wait events in last " + root.periodLabel)
            color: (root.jobStats && root.jobStats.waitingEvents > 0) ? root.warn : root.alpha(root.fg, 0.50)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }
        }

        // Land & Staging Deploy column
        Column {
          width: pulseRow.halfW
          spacing: 4

          Row {
            width: parent.width
            Text {
              id: landHead
              textFormat: Text.PlainText
              text: "Land & deploy (" + root.periodLabel + ")"
              color: root.alpha(root.fg, 0.74)
              font.family: root.fontFamily
              font.pixelSize: root.bodySmallSize
              font.bold: true
              font.features: root.fontFeatures
            }
            Item { height: 1; width: Math.max(4, parent.width - landHead.implicitWidth - landCountTxt.implicitWidth) }
            Text {
              id: landCountTxt
              textFormat: Text.PlainText
              text: !root.landStats || !root.landStats.available
                ? "unavailable"
                : (root.landStats.landed + " landed"
                  + (root.landStats.rejected > 0 ? " · " + root.landStats.rejected + " rej" : ""))
              color: root.fg
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
            }
          }

          Text {
            width: parent.width
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            text: !root.landStats || !root.landStats.available
              ? "No land queue DB found"
              : ("Verify avg " + Format.formatQueueShort(root.landStats.avgVerifySec)
                + (root.landStats.p90VerifySec !== null && root.landStats.p90VerifySec !== undefined
                  ? " · p90 " + Format.formatQueueShort(root.landStats.p90VerifySec) : "")
                + " · waste " + Math.round(Number(root.landStats.wastePct || 0)) + "%"
                + (root.landStats.avgBatchSize ? " · batch " + Number(root.landStats.avgBatchSize).toFixed(1) + "x" : ""))
            color: (root.landStats && Number(root.landStats.wastePct || 0) >= 35) ? root.warn : root.alpha(root.fg, 0.62)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }

          Row {
            width: parent.width
            Text {
              id: depLabel
              textFormat: Text.PlainText
              text: "Staging build"
              color: root.alpha(root.fg, 0.50)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
            }
            Item { height: 1; width: Math.max(4, parent.width - depLabel.implicitWidth - depVal.implicitWidth) }
            Text {
              id: depVal
              textFormat: Text.PlainText
              text: Format.deployStatusText(root.landStats)
              color: (root.landStats && (root.landStats.deployStatus === "build_failed" || root.landStats.deployStatus === "release_failed"))
                ? root.urgent
                : (root.landStats && (root.landStats.deployStatus === "shadow_built" || root.landStats.deployStatus === "succeeded")
                  ? root.accent : root.alpha(root.fg, 0.55))
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.bold: !!(root.landStats && (root.landStats.deployStatus === "build_failed" || root.landStats.deployStatus === "release_failed"))
              font.features: root.fontFeatures
            }
          }
        }
      }

      Rectangle {
        x: pulseRow.halfW + Math.floor(pulseRow.spacing / 2)
        y: 0
        width: 1
        height: pulseRow.implicitHeight
        color: root.alpha(root.fg, 0.09)
      }
    }

    Rectangle {
      width: parent.width
      height: 1
      color: root.alpha(root.fg, 0.09)
    }

    // ── Check Diagnostics (Failing checks | Slowest checks, 1h) ─────────
    Item {
      width: parent.width
      implicitHeight: diagRow.implicitHeight

      Row {
        id: diagRow
        width: parent.width
        spacing: 21
        readonly property real halfW: Math.floor((width - spacing) / 2)

        // Left: Top failing checks (Pareto by burned verify seconds)
        Column {
          width: diagRow.halfW
          spacing: 5

          Row {
            width: parent.width
            Text {
              id: failHead
              textFormat: Text.PlainText
              text: "Failing checks (" + root.periodLabel + ")"
              color: root.alpha(root.fg, 0.74)
              font.family: root.fontFamily
              font.pixelSize: root.bodySmallSize
              font.bold: true
              font.features: root.fontFeatures
            }
            Item { height: 1; width: Math.max(4, parent.width - failHead.implicitWidth - failCntTxt.implicitWidth) }
            Text {
              id: failCntTxt
              textFormat: Text.PlainText
              text: root.failingChecks.length > 0
                ? (root.landStats ? (root.landStats.failedBatches + " failed batch" + (root.landStats.failedBatches === 1 ? "" : "es")) : "")
                : "clean"
              color: root.failingChecks.length > 0 ? root.warn : root.alpha(root.fg, 0.48)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
            }
          }

          Text {
            visible: root.failingChecks.length === 0
            width: parent.width
            textFormat: Text.PlainText
            text: "0 failed checks in last " + root.periodLabel
            color: root.alpha(root.fg, 0.48)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }

          Repeater {
            model: root.failingChecks

            delegate: Row {
              id: fRow
              required property var modelData
              width: parent.width
              spacing: 6

              Text {
                width: Math.max(60, fRow.width - fCnt.width - fSec.width - 12)
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
                text: Format.sanitizeText(fRow.modelData.name, 512)
                color: root.fg
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
              }
              Text {
                id: fCnt
                width: 24
                horizontalAlignment: Text.AlignRight
                textFormat: Text.PlainText
                text: fRow.modelData.count + "x"
                color: root.warn
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.bold: true
                font.features: root.fontFeatures
              }
              Text {
                id: fSec
                width: 44
                horizontalAlignment: Text.AlignRight
                textFormat: Text.PlainText
                text: Format.formatDurationShort(fRow.modelData.wasteSec)
                color: root.urgent
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.bold: Number(fRow.modelData.wasteSec || 0) >= 60
                font.features: root.fontFeatures
              }
            }
          }
        }

        // Right: Slowest checks (Pareto by total 1h verify time)
        Column {
          width: diagRow.halfW
          spacing: 5

          Row {
            width: parent.width
            Text {
              id: slowHead
              textFormat: Text.PlainText
              text: "Slowest checks (" + root.periodLabel + ")"
              color: root.alpha(root.fg, 0.74)
              font.family: root.fontFamily
              font.pixelSize: root.bodySmallSize
              font.bold: true
              font.features: root.fontFeatures
            }
            Item { height: 1; width: Math.max(4, parent.width - slowHead.implicitWidth - slowHint.implicitWidth) }
            Text {
              id: slowHint
              textFormat: Text.PlainText
              text: "avg · max · sum"
              color: root.alpha(root.fg, 0.44)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
            }
          }

          Text {
            visible: root.slowestChecks.length === 0
            width: parent.width
            textFormat: Text.PlainText
            text: "No check timings in last " + root.periodLabel
            color: root.alpha(root.fg, 0.48)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }

          Repeater {
            model: root.slowestChecks

            delegate: Row {
              id: sRow
              required property var modelData
              width: parent.width
              spacing: 6

              Text {
                width: Math.max(60, sRow.width - sAvg.width - sTot.width - 12)
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
                text: Format.sanitizeText(sRow.modelData.name, 512)
                color: root.fg
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
              }
              Text {
                id: sAvg
                width: 74
                horizontalAlignment: Text.AlignRight
                textFormat: Text.PlainText
                text: Format.formatDurationShort(sRow.modelData.avgSec) + " · " + Format.formatDurationShort(sRow.modelData.maxSec)
                color: Number(sRow.modelData.maxSec || 0) >= 60 ? root.warn : root.alpha(root.fg, 0.56)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
              }
              Text {
                id: sTot
                width: 44
                horizontalAlignment: Text.AlignRight
                textFormat: Text.PlainText
                text: Format.formatDurationShort(sRow.modelData.totalSec)
                color: Number(sRow.modelData.totalSec || 0) >= 120 ? root.accent : root.alpha(root.fg, 0.72)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.bold: Number(sRow.modelData.totalSec || 0) >= 120
                font.features: root.fontFeatures
              }
            }
          }
        }
      }

      Rectangle {
        x: diagRow.halfW + Math.floor(diagRow.spacing / 2)
        y: 0
        width: 1
        height: diagRow.implicitHeight
        color: root.alpha(root.fg, 0.09)
      }
    }

    // ── Recent Rejections (last 4 failed batches in 1h) ─────────────────
    Rectangle {
      visible: root.recentFailures.length > 0
      width: parent.width
      height: 1
      color: root.alpha(root.fg, 0.09)
    }

    Column {
      visible: root.recentFailures.length > 0
      width: parent.width
      spacing: 4

      Text {
        textFormat: Text.PlainText
        text: "Recent failed batches (" + root.periodLabel + ")"
        color: root.alpha(root.fg, 0.74)
        font.family: root.fontFamily
        font.pixelSize: root.bodySmallSize
        font.bold: true
        font.features: root.fontFeatures
      }

      Repeater {
        model: root.recentFailures

        delegate: Row {
          id: rfRow
          required property var modelData
          width: parent.width
          spacing: 8

          Text {
            id: rfId
            width: 38
            textFormat: Text.PlainText
            text: "#" + rfRow.modelData.batchId
            color: root.urgent
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.bold: true
            font.features: root.fontFeatures
          }
          Text {
            id: rfHost
            width: 24
            textFormat: Text.PlainText
            text: Format.sanitizeText(rfRow.modelData.host, 6)
            color: root.alpha(root.fg, 0.68)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }
          Text {
            id: rfDur
            width: 36
            horizontalAlignment: Text.AlignRight
            textFormat: Text.PlainText
            text: Format.formatDurationShort(rfRow.modelData.verifySec)
            color: root.warn
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }
          Text {
            id: rfAgent
            width: 120
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            text: Format.sanitizeText(rfRow.modelData.agent || "—", 512)
            color: root.alpha(root.fg, 0.62)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }
          Text {
            id: rfCheck
            width: 132
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            text: Format.sanitizeText(rfRow.modelData.check, 512)
            color: root.fg
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.bold: true
            font.features: root.fontFeatures
          }
          Text {
            width: Math.max(40, rfRow.width - rfId.width - rfHost.width - rfDur.width - rfAgent.width - rfCheck.width - 40)
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            text: Format.sanitizeText(rfRow.modelData.detail || (Format.formatAge(rfRow.modelData.ageSec) + " ago"), 512)
            color: root.alpha(root.fg, 0.54)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            font.features: root.fontFeatures
          }
        }
      }
    }
  }
}
