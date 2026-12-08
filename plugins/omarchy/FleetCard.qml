import QtQuick
import "Format.js" as Format

Item {
  id: root

  property string expandedCpuHost: ""
  property var localUsage: null
  property var snapshot: null
  property bool loaded: false
  property bool stale: false
  property string highlightedHost: ""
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
  readonly property var hosts: snapshot ? Format.toList(snapshot.hosts) : []
  readonly property string fleetSummary: Format.summarizeFleet(snapshot)
  readonly property bool isDark: surface.hslLightness < 0.5
  readonly property int columnGap: 20
  readonly property real columnWidth: hosts.length > 0
    ? Math.floor((width - (hosts.length - 1) * columnGap) / hosts.length)
    : width

  implicitWidth: 720
  implicitHeight: contentColumn.implicitHeight

  function alpha(c, a) {
    return Qt.rgba(c.r, c.g, c.b, a)
  }

  function levelColor(level, ratio) {
    if (level >= 2) return root.urgent
    if (level === 1) return root.warn
    if (ratio !== undefined && ratio >= 0.75) return root.warn
    if (ratio !== undefined && ratio >= 0.6) return root.accent
    return root.fg
  }

  function barFillColor(level, ratio) {
    if (level >= 2) return root.urgent
    if (level === 1) return root.warn
    if (ratio >= 0.85) return root.urgent
    if (ratio >= 0.70) return root.warn
    if (ratio >= 0.50) return root.accent
    return alpha(root.fg, root.isDark ? 0.68 : 0.60)
  }

  function dotColor(host) {
    if (!root.loaded || !host) return alpha(root.fg, 0.35)
    if (!host.online || host.level >= 2) return root.urgent
    if (host.level === 1) return root.warn
    var pct = host.cpu ? Number(host.cpu.percent) : 0
    if (pct >= 20 || (host.jobs && host.jobs.active > 0)) return root.accent
    return alpha(root.fg, 0.48)
  }

  function lastSeenText(lastSeenSec) {
    if (!lastSeenSec || lastSeenSec <= 0) return ""
    var age = Math.max(0, Math.floor(root.nowMs / 1000 - lastSeenSec))
    return "Last seen " + Format.formatAge(age) + " ago"
  }

  function jobWarnings(host) {
    if (!host || !host.jobs) return []
    return [host.jobs.hostError || ""].concat(
      Format.toList(host.jobs.waitReasons).map(function(reason) { return "Queue · " + reason })
    ).filter(Boolean)
  }

  Column {
    id: contentColumn
    width: parent.width
    spacing: 10

    // ── Header ──────────────────────────────────────────────────────────
    Row {
      id: headerRow
      width: parent.width
      spacing: 8

      Text {
        id: titleText
        textFormat: Text.PlainText
        text: "Fleet"
        color: root.fg
        font.family: root.fontFamily
        font.pixelSize: root.titleSize
        font.bold: true
        font.features: root.fontFeatures
        anchors.verticalCenter: parent.verticalCenter
      }

      Item {
        height: 1
        width: Math.max(
          8,
          headerRow.width
            - titleText.implicitWidth
            - summaryText.implicitWidth
            - viewToggle.width
            - headerRow.spacing * 3
        )
      }

      Text {
        id: summaryText
        textFormat: Text.PlainText
        text: root.stale ? "Stale reading" : root.fleetSummary
        color: root.stale ? root.warn
          : (root.snapshot && root.snapshot.scheduler
            && (root.snapshot.scheduler.draining || root.snapshot.scheduler.queuedJobs > 0 || !root.snapshot.scheduler.ok)
            ? root.warn : root.alpha(root.fg, 0.68))
        font.family: root.fontFamily
        font.pixelSize: root.bodySmallSize
        font.features: root.fontFeatures
        anchors.verticalCenter: parent.verticalCenter
      }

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
            color: root.alpha(root.accent, 0.20)

            Text {
              id: hostsTabTxt
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "Hosts"
              color: root.accent
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.bold: true
              font.features: root.fontFeatures
            }
          }

          Rectangle {
            width: flowTabTxt.implicitWidth + 10
            height: 18
            radius: 3
            color: flowTabMouse.containsMouse ? root.alpha(root.fg, 0.10) : "transparent"

            Text {
              id: flowTabTxt
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "Flow"
              color: root.alpha(root.fg, flowTabMouse.containsMouse ? 0.90 : 0.62)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.features: root.fontFeatures
            }

            MouseArea {
              id: flowTabMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.switchViewRequested("flow")
            }
          }
        }
      }
    }

    Rectangle {
      width: parent.width
      height: 1
      color: root.alpha(root.fg, 0.10)
    }

    // ── Side-by-side host columns ───────────────────────────────────────
    Item {
      id: columnsWrap
      width: parent.width
      implicitHeight: columnsRow.implicitHeight

      Row {
        id: columnsRow
        width: parent.width
        spacing: root.columnGap

        Repeater {
          model: root.hosts.length

          Column {
            id: hostCol
            required property int index
            readonly property var host: root.hosts[index]
            readonly property var reading: root.localUsage && host && host.online
              ? root.localUsage[host.name] : null
            readonly property var gpuData: reading && reading.gpu && reading.gpu.available
              ? reading.gpu : null
            readonly property var activeJobs: host && host.jobs
              ? Format.toList(host.jobs.items) : []
            readonly property int slotTotal: host && host.offloadSlots
              ? Math.max(1, Number(host.offloadSlots.total) || 1)
              : (host && host.jobs && host.jobs.maxJobs ? Number(host.jobs.maxJobs) : 1)
            readonly property int slotUsed: host && host.jobs
              ? Math.max(0, Number(host.jobs.active) || 0) : 0
            readonly property int slotQueued: host && host.jobs
              ? Math.max(0, Number(host.jobs.queued) || 0) : 0
            readonly property int slotFree: Math.max(0, slotTotal - slotUsed)
            readonly property var cpuPercent: reading && reading.hostCpu !== null && reading.hostCpu !== undefined
              ? reading.hostCpu
              : (host && host.cpu ? host.cpu.percent : null)
            readonly property real cpuRatio: Format.clamp(Number(cpuPercent) / 100, 0, 1)
            readonly property int cpuLvl: host && host.cpu ? Number(host.cpu.level || 0) : 0
            readonly property real ramRatio: host && host.ram
              ? Format.clamp(Number(host.ram.percent) / 100, 0, 1) : 0
            readonly property int ramLvl: host && host.ram ? Number(host.ram.level || 0) : 0
            readonly property real diskRatio: host && host.storage
              ? Format.clamp(Number(host.storage.percent) / 100, 0, 1) : 0
            readonly property int diskLvl: host && host.storage ? Number(host.storage.level || 0) : 0
            readonly property bool expandedCpu: root.expandedCpuHost === (host ? host.name : "")
            readonly property var cpuRows: {
              if (!reading || !host.online) return []
              var base = Format.toList(reading.cpu)
              if (expandedCpu) return base.concat(Format.toList(reading.otherCpu))
              return base
            }
            readonly property bool showUnroutedHint: !!(host && host.isWorkstation && host.online
              && Number(cpuPercent || 0) >= 70 && slotUsed === 0)

            width: root.columnWidth
            spacing: 10

            // Top highlight indicator for clicked bar host
            Rectangle {
              visible: root.highlightedHost === hostCol.host.name
              width: parent.width
              height: 2
              radius: 1
              color: root.accent
            }

            // 1. Host Header
            Row {
              id: nodeHeader
              width: parent.width
              spacing: 6

              Rectangle {
                id: statusDot
                width: 7
                height: 7
                radius: 3.5
                color: root.dotColor(hostCol.host)
                anchors.verticalCenter: parent.verticalCenter
              }

              Text {
                id: hostNameText
                textFormat: Text.PlainText
                text: Format.sanitizeText(hostCol.host.name, 64)
                color: root.fg
                font.family: root.fontFamily
                font.pixelSize: root.subtitleSize
                font.bold: true
                font.features: root.fontFeatures
                anchors.verticalCenter: parent.verticalCenter
              }

              Rectangle {
                id: statusPill
                visible: String(hostCol.host.statusLabel || "") !== ""
                width: statusPillText.implicitWidth + 10
                height: statusPillText.implicitHeight + 3
                radius: 3
                color: root.alpha(hostCol.host.level >= 2 ? root.urgent : root.warn, 0.16)
                anchors.verticalCenter: parent.verticalCenter

                Text {
                  id: statusPillText
                  anchors.centerIn: parent
                  textFormat: Text.PlainText
                  text: Format.sanitizeText(hostCol.host.statusLabel, 32)
                  color: hostCol.host.level >= 2 ? root.urgent : root.warn
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                  font.bold: true
                  font.features: root.fontFeatures
                }
              }

              Item {
                height: 1
                width: Math.max(
                  4,
                  nodeHeader.width
                    - statusDot.width
                    - hostNameText.implicitWidth
                    - (statusPill.visible ? statusPill.width + nodeHeader.spacing : 0)
                    - (hostMetaText.visible ? hostMetaText.implicitWidth + nodeHeader.spacing : 0)
                    - nodeHeader.spacing * 2
                )
              }

              Text {
                id: hostMetaText
                visible: hostCol.host.online && !!hostCol.host.cpu
                textFormat: Text.PlainText
                text: {
                  if (!hostCol.host.cpu) return ""
                  var parts = []
                  var t = Format.formatTemp(hostCol.host.cpu.tempC)
                  if (t) parts.push(t)
                  parts.push("ld " + Number(hostCol.host.cpu.load1 || 0).toFixed(1))
                  return parts.join(" · ")
                }
                color: hostCol.host.cpu && hostCol.host.cpu.tempC !== null && hostCol.host.cpu.tempC !== undefined
                  && hostCol.host.cpu.tempC >= (hostCol.host.cpu.tempWarnC || 88)
                  ? (hostCol.host.cpu.tempC >= (hostCol.host.cpu.tempCritC || 96) ? root.urgent : root.warn)
                  : root.alpha(root.fg, 0.56)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
                anchors.verticalCenter: parent.verticalCenter
              }
            }

            // Offline banner (only when unreachable)
            Rectangle {
              visible: !hostCol.host.online
              width: parent.width
              implicitHeight: offlineCol.implicitHeight + 16
              radius: 4
              color: root.alpha(root.urgent, 0.08)
              border.width: 1
              border.color: root.alpha(root.urgent, 0.28)

              Column {
                id: offlineCol
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.margins: 8
                spacing: 3

                Text {
                  width: parent.width
                  textFormat: Text.PlainText
                  text: "Host unreachable"
                  color: root.urgent
                  font.family: root.fontFamily
                  font.pixelSize: root.bodySmallSize
                  font.bold: true
                  font.features: root.fontFeatures
                }

                Text {
                  visible: root.lastSeenText(hostCol.host.lastSeen) !== ""
                  width: parent.width
                  textFormat: Text.PlainText
                  text: root.lastSeenText(hostCol.host.lastSeen)
                  color: root.alpha(root.fg, 0.55)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                  font.features: root.fontFeatures
                }
              }
            }

            // 2. Visual Slot Strip (1 clean row)
            Row {
              visible: hostCol.host.online
              width: parent.width
              spacing: 8

              Row {
                id: slotPips
                spacing: 3
                anchors.verticalCenter: parent.verticalCenter

                Repeater {
                  model: Math.min(8, hostCol.slotTotal)

                  Rectangle {
                    required property int index
                    readonly property bool filled: index < hostCol.slotUsed
                    width: 10
                    height: 6
                    radius: 2
                    color: filled
                      ? (hostCol.host.jobs && hostCol.host.jobs.draining ? root.warn : root.accent)
                      : "transparent"
                    border.width: 1
                    border.color: filled
                      ? color
                      : root.alpha(root.fg, 0.26)
                  }
                }
              }

              Text {
                width: Math.max(40, parent.width - slotPips.implicitWidth - parent.spacing)
                elide: Text.ElideRight
                textFormat: Text.PlainText
                text: hostCol.slotUsed + " active · " + hostCol.slotQueued + " queued · " + hostCol.slotFree + " free"
                  + (hostCol.host.jobs && hostCol.host.jobs.draining ? " · draining" : "")
                color: hostCol.slotUsed > 0 ? root.fg : root.alpha(root.fg, 0.58)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
                anchors.verticalCenter: parent.verticalCenter
              }
            }

            // 3. Resource Meters (CPU, RAM, Disk, and GPU only when available)
            Column {
              visible: hostCol.host.online && !!hostCol.host.cpu
              width: parent.width
              spacing: 8

              // CPU Bar
              Column {
                width: parent.width
                spacing: 3

                Row {
                  width: parent.width
                  Text {
                    id: cpuLbl
                    textFormat: Text.PlainText
                    text: "CPU"
                    color: root.alpha(root.fg, 0.68)
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    font.features: root.fontFeatures
                    anchors.verticalCenter: parent.verticalCenter
                  }
                  Item {
                    height: 1
                    width: Math.max(4, parent.width - cpuLbl.implicitWidth - cpuValRow.implicitWidth)
                  }
                  Row {
                    id: cpuValRow
                    spacing: 6
                    Text {
                      textFormat: Text.PlainText
                      text: Format.cpuSubline(hostCol.host)
                      color: root.alpha(root.fg, 0.54)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                    Text {
                      textFormat: Text.PlainText
                      text: Format.formatPercent(hostCol.cpuPercent)
                      color: root.levelColor(hostCol.cpuLvl, hostCol.cpuRatio)
                      font.family: root.fontFamily
                      font.pixelSize: root.bodySize
                      font.bold: true
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }
                }

                Rectangle {
                  width: parent.width
                  height: 5
                  radius: 2.5
                  color: root.alpha(root.fg, 0.11)

                  Rectangle {
                    width: Math.max(hostCol.cpuRatio > 0 ? 3 : 0, Math.round(parent.width * hostCol.cpuRatio))
                    height: parent.height
                    radius: parent.radius
                    color: root.barFillColor(hostCol.cpuLvl, hostCol.cpuRatio)
                    Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
                  }
                }
              }

              // RAM Bar
              Column {
                width: parent.width
                spacing: 3

                Row {
                  width: parent.width
                  Text {
                    id: ramLbl
                    textFormat: Text.PlainText
                    text: "RAM"
                    color: root.alpha(root.fg, 0.68)
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    font.features: root.fontFeatures
                    anchors.verticalCenter: parent.verticalCenter
                  }
                  Item {
                    height: 1
                    width: Math.max(4, parent.width - ramLbl.implicitWidth - ramValRow.implicitWidth)
                  }
                  Row {
                    id: ramValRow
                    spacing: 6
                    Text {
                      textFormat: Text.PlainText
                      text: hostCol.host.ram
                        ? Format.formatBytesShort(hostCol.host.ram.usedBytes)
                          + " / " + Format.formatBytesShort(hostCol.host.ram.totalBytes)
                        : "—"
                      color: root.alpha(root.fg, 0.54)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                    Text {
                      textFormat: Text.PlainText
                      text: hostCol.host.ram ? Format.formatPercent(hostCol.host.ram.percent) : "—"
                      color: root.levelColor(hostCol.ramLvl, hostCol.ramRatio >= 0.8 ? hostCol.ramRatio : 0)
                      font.family: root.fontFamily
                      font.pixelSize: root.bodySize
                      font.bold: true
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }
                }

                Rectangle {
                  width: parent.width
                  height: 5
                  radius: 2.5
                  color: root.alpha(root.fg, 0.11)

                  Rectangle {
                    width: Math.max(hostCol.ramRatio > 0 ? 3 : 0, Math.round(parent.width * hostCol.ramRatio))
                    height: parent.height
                    radius: parent.radius
                    color: root.barFillColor(hostCol.ramLvl, hostCol.ramRatio >= 0.75 ? hostCol.ramRatio : 0)
                    Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
                  }
                }
              }

              // Disk Bar
              Column {
                width: parent.width
                spacing: 3

                Row {
                  width: parent.width
                  Text {
                    id: diskLbl
                    textFormat: Text.PlainText
                    text: "Disk"
                    color: root.alpha(root.fg, 0.68)
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    font.features: root.fontFeatures
                    anchors.verticalCenter: parent.verticalCenter
                  }
                  Item {
                    height: 1
                    width: Math.max(4, parent.width - diskLbl.implicitWidth - diskValRow.implicitWidth)
                  }
                  Row {
                    id: diskValRow
                    spacing: 6
                    Text {
                      textFormat: Text.PlainText
                      text: hostCol.host.storage
                        ? Format.formatBytesShort(hostCol.host.storage.availableBytes) + " free"
                        : "—"
                      color: root.alpha(root.fg, 0.54)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                    Text {
                      textFormat: Text.PlainText
                      text: hostCol.host.storage ? Format.formatPercent(hostCol.host.storage.percent) : "—"
                      color: root.levelColor(hostCol.diskLvl, hostCol.diskRatio >= 0.85 ? hostCol.diskRatio : 0)
                      font.family: root.fontFamily
                      font.pixelSize: root.bodySize
                      font.bold: true
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }
                }

                Rectangle {
                  width: parent.width
                  height: 5
                  radius: 2.5
                  color: root.alpha(root.fg, 0.11)

                  Rectangle {
                    width: Math.max(hostCol.diskRatio > 0 ? 3 : 0, Math.round(parent.width * hostCol.diskRatio))
                    height: parent.height
                    radius: parent.radius
                    color: root.barFillColor(hostCol.diskLvl, hostCol.diskRatio >= 0.85 ? hostCol.diskRatio : 0)
                    Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
                  }
                }
              }

              // GPU Bar (ONLY when GPU is present on this host)
              Column {
                id: gpuBlock
                visible: !!hostCol.gpuData
                width: parent.width
                spacing: 3
                readonly property real gpuRatio: hostCol.gpuData
                  ? Format.clamp(Number(hostCol.gpuData.utilPct || 0) / 100, 0, 1) : 0

                Row {
                  width: parent.width
                  Text {
                    id: gpuLbl
                    textFormat: Text.PlainText
                    text: hostCol.gpuData ? Format.sanitizeText(hostCol.gpuData.name || "GPU", 20) : "GPU"
                    color: root.alpha(root.fg, 0.68)
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    font.features: root.fontFeatures
                    anchors.verticalCenter: parent.verticalCenter
                  }
                  Item {
                    height: 1
                    width: Math.max(4, parent.width - gpuLbl.implicitWidth - gpuValRow.implicitWidth)
                  }
                  Row {
                    id: gpuValRow
                    spacing: 6
                    Text {
                      textFormat: Text.PlainText
                      text: Format.gpuMetaLine(hostCol.gpuData)
                      color: root.alpha(root.fg, 0.54)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                    Text {
                      textFormat: Text.PlainText
                      text: hostCol.gpuData ? Format.formatPercent(hostCol.gpuData.utilPct) : "—"
                      color: root.levelColor(0, gpuBlock.gpuRatio)
                      font.family: root.fontFamily
                      font.pixelSize: root.bodySize
                      font.bold: true
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }
                }

                Rectangle {
                  width: parent.width
                  height: 5
                  radius: 2.5
                  color: root.alpha(root.fg, 0.11)

                  Rectangle {
                    width: Math.max(gpuBlock.gpuRatio > 0 ? 3 : 0, Math.round(parent.width * gpuBlock.gpuRatio))
                    height: parent.height
                    radius: parent.radius
                    color: root.barFillColor(0, gpuBlock.gpuRatio)
                    Behavior on width { NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic } }
                  }
                }
              }
            }

            // 4. Active Fleet Jobs
            Column {
              visible: hostCol.host.online
              width: parent.width
              spacing: 4

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: "Fleet jobs"
                color: root.alpha(root.fg, 0.72)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.bold: true
                font.features: root.fontFeatures
              }

              Text {
                visible: hostCol.activeJobs.length === 0
                width: parent.width
                textFormat: Text.PlainText
                text: "Idle · ready for fleet jobs"
                color: root.alpha(root.fg, 0.48)
                font.family: root.fontFamily
                font.pixelSize: root.bodySmallSize
                font.features: root.fontFeatures
              }

              Repeater {
                model: hostCol.activeJobs

                Rectangle {
                  required property var modelData
                  width: parent.width
                  height: 22
                  radius: 4
                  color: root.alpha(modelData.state === "queued" ? root.warn : root.accent, 0.12)
                  border.width: 1
                  border.color: root.alpha(modelData.state === "queued" ? root.warn : root.accent, 0.26)

                  Row {
                    anchors.fill: parent
                    anchors.leftMargin: 7
                    anchors.rightMargin: 7
                    spacing: 6

                    Text {
                      width: Math.max(40, parent.width - jobMeta.implicitWidth - parent.spacing)
                      elide: Text.ElideRight
                      textFormat: Text.PlainText
                      text: Format.sanitizeText(
                        [modelData.repo || modelData.profile, modelData.check || modelData.app || modelData.id].filter(Boolean).join(" · "),
                        64
                      )
                      color: root.fg
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.bold: true
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }

                    Text {
                      id: jobMeta
                      textFormat: Text.PlainText
                      text: (modelData.cpus ? modelData.cpus + "c · " : "") + Format.formatAge(modelData.ageSec)
                      color: modelData.state === "queued" ? root.warn : root.accent
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }
                }
              }

              Text {
                visible: root.jobWarnings(hostCol.host).length > 0
                width: parent.width
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
                text: root.jobWarnings(hostCol.host).join("\n")
                color: root.warn
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
              }
            }

            // 5. Top CPU (Space & Process) with inline mini bars
            Column {
              visible: hostCol.host.online
              width: parent.width
              spacing: 4

              Row {
                width: parent.width
                Text {
                  textFormat: Text.PlainText
                  text: "Top CPU"
                  color: root.alpha(root.fg, 0.72)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                  font.bold: true
                  font.features: root.fontFeatures
                }
              }

              Text {
                visible: hostCol.showUnroutedHint
                width: parent.width
                textFormat: Text.PlainText
                text: "Local load (unrouted — not via fleet)"
                color: root.warn
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.features: root.fontFeatures
              }

              Text {
                visible: root.localUsage === null
                width: parent.width
                textFormat: Text.PlainText
                text: "Sampling…"
                color: root.alpha(root.fg, 0.48)
                font.family: root.fontFamily
                font.pixelSize: root.bodySmallSize
                font.features: root.fontFeatures
              }

              Text {
                visible: root.localUsage !== null && hostCol.cpuRows.length === 0
                width: parent.width
                textFormat: Text.PlainText
                text: "Quiet"
                color: root.alpha(root.fg, 0.48)
                font.family: root.fontFamily
                font.pixelSize: root.bodySmallSize
                font.features: root.fontFeatures
              }

              Repeater {
                model: hostCol.cpuRows

                Item {
                  id: cpuRowItem
                  required property int index
                  required property var modelData
                  readonly property bool isOther: !!(modelData && modelData.isOther)
                  readonly property bool isOverflowChild: hostCol.expandedCpu && hostCol.reading
                    && index >= Format.toList(hostCol.reading.cpu).length
                  readonly property real pct: Number(modelData && modelData.pct !== undefined ? modelData.pct : 0)
                  readonly property real barRatio: Format.clamp(pct / 100, 0, 1)
                  readonly property string spaceName: String(modelData && modelData.space ? modelData.space : "")
                  readonly property string procLabel: String(modelData && modelData.label ? modelData.label : "")

                  width: parent.width
                  height: 20

                  // Proportional inline background bar
                  Rectangle {
                    anchors.left: parent.left
                    anchors.verticalCenter: parent.verticalCenter
                    width: Math.max(cpuRowItem.barRatio > 0 ? 4 : 0, Math.round(parent.width * cpuRowItem.barRatio))
                    height: 18
                    radius: 3
                    color: cpuRowItem.isOther
                      ? root.alpha(root.fg, 0.06)
                      : root.alpha(
                          cpuRowItem.pct >= 40 ? root.warn : (cpuRowItem.spaceName ? root.accent : root.fg),
                          cpuRowItem.pct >= 40 ? 0.16 : 0.11
                        )
                  }

                  Row {
                    anchors.fill: parent
                    anchors.leftMargin: cpuRowItem.isOverflowChild ? 12 : 4
                    anchors.rightMargin: 4
                    spacing: 6

                    Text {
                      id: pctTxt
                      width: 38
                      horizontalAlignment: Text.AlignRight
                      textFormat: Text.PlainText
                      text: cpuRowItem.pct.toFixed(1) + "%"
                      color: cpuRowItem.pct >= 40 ? root.warn : root.alpha(root.fg, 0.86)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.bold: cpuRowItem.pct >= 15
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }

                    Rectangle {
                      id: spaceBadge
                      visible: cpuRowItem.spaceName !== ""
                      width: Math.min(96, spaceBadgeTxt.implicitWidth + 8)
                      height: 15
                      radius: 3
                      color: root.alpha(cpuRowItem.pct >= 40 ? root.warn : root.accent, 0.20)
                      anchors.verticalCenter: parent.verticalCenter

                      Text {
                        id: spaceBadgeTxt
                        anchors.centerIn: parent
                        width: Math.min(implicitWidth, parent.width - 6)
                        elide: Text.ElideRight
                        textFormat: Text.PlainText
                        text: Format.sanitizeText(cpuRowItem.spaceName, 24)
                        color: cpuRowItem.pct >= 40 ? root.warn : root.accent
                        font.family: root.fontFamily
                        font.pixelSize: Math.max(9, root.captionSize - 1)
                        font.bold: true
                        font.features: root.fontFeatures
                      }
                    }

                    Text {
                      width: Math.max(
                        40,
                        parent.width
                          - pctTxt.width
                          - (spaceBadge.visible ? spaceBadge.width + parent.spacing : 0)
                          - parent.spacing
                      )
                      elide: Text.ElideRight
                      textFormat: Text.PlainText
                      text: cpuRowItem.isOther
                        ? cpuRowItem.procLabel + (hostCol.expandedCpu ? " ▴" : " ▾")
                        : Format.sanitizeText(cpuRowItem.procLabel, 48)
                      color: cpuRowItem.isOther ? root.accent : root.alpha(root.fg, 0.88)
                      font.family: root.fontFamily
                      font.pixelSize: root.bodySmallSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }

                  MouseArea {
                    anchors.fill: parent
                    enabled: cpuRowItem.isOther
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.expandedCpuHost = hostCol.expandedCpu ? "" : hostCol.host.name
                  }
                }
              }
            }

            // 6. GPU Processes (ONLY on GPU hosts)
            Column {
              id: gpuProcsBlock
              visible: hostCol.host.online && !!hostCol.gpuData
              width: parent.width
              spacing: 4
              readonly property var gpuProcs: hostCol.gpuData
                ? Format.toList(hostCol.gpuData.processes) : []

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: "GPU processes"
                color: root.alpha(root.fg, 0.72)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.bold: true
                font.features: root.fontFeatures
              }

              Text {
                visible: gpuProcsBlock.gpuProcs.length === 0
                width: parent.width
                textFormat: Text.PlainText
                text: "GPU idle"
                color: root.alpha(root.fg, 0.48)
                font.family: root.fontFamily
                font.pixelSize: root.bodySmallSize
                font.features: root.fontFeatures
              }

              Repeater {
                model: gpuProcsBlock.gpuProcs

                Item {
                  id: gpuProcRow
                  required property var modelData
                  readonly property real memRatio: hostCol.gpuData && hostCol.gpuData.memTotalMb > 0
                    ? Format.clamp(Number(modelData.memMb || 0) / Number(hostCol.gpuData.memTotalMb), 0, 1)
                    : 0
                  readonly property real smRatio: Format.clamp(Number(modelData.pct || 0) / 100, 0, 1)
                  readonly property real barRatio: Math.max(smRatio, memRatio)
                  readonly property string spaceName: String(modelData && modelData.space ? modelData.space : "")

                  width: parent.width
                  height: 20

                  Rectangle {
                    anchors.left: parent.left
                    anchors.verticalCenter: parent.verticalCenter
                    width: Math.max(gpuProcRow.barRatio > 0 ? 4 : 0, Math.round(parent.width * gpuProcRow.barRatio))
                    height: 18
                    radius: 3
                    color: root.alpha(root.accent, 0.12)
                  }

                  Row {
                    anchors.fill: parent
                    anchors.leftMargin: 4
                    anchors.rightMargin: 4
                    spacing: 6

                    Text {
                      id: vramTxt
                      width: 42
                      horizontalAlignment: Text.AlignRight
                      textFormat: Text.PlainText
                      text: Format.formatMbShort(gpuProcRow.modelData.memMb)
                      color: root.alpha(root.fg, 0.86)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.bold: true
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }

                    Text {
                      id: smTxt
                      visible: Number(gpuProcRow.modelData.pct || 0) > 0
                      textFormat: Text.PlainText
                      text: Math.round(Number(gpuProcRow.modelData.pct)) + "%"
                      color: root.accent
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }

                    Rectangle {
                      id: gpuSpaceBadge
                      visible: gpuProcRow.spaceName !== ""
                      width: Math.min(84, gpuSpaceTxt.implicitWidth + 8)
                      height: 15
                      radius: 3
                      color: root.alpha(root.accent, 0.18)
                      anchors.verticalCenter: parent.verticalCenter

                      Text {
                        id: gpuSpaceTxt
                        anchors.centerIn: parent
                        width: Math.min(implicitWidth, parent.width - 6)
                        elide: Text.ElideRight
                        textFormat: Text.PlainText
                        text: Format.sanitizeText(gpuProcRow.spaceName, 20)
                        color: root.accent
                        font.family: root.fontFamily
                        font.pixelSize: Math.max(9, root.captionSize - 1)
                        font.bold: true
                        font.features: root.fontFeatures
                      }
                    }

                    Text {
                      width: Math.max(
                        40,
                        parent.width
                          - vramTxt.width
                          - (smTxt.visible ? smTxt.implicitWidth + parent.spacing : 0)
                          - (gpuSpaceBadge.visible ? gpuSpaceBadge.width + parent.spacing : 0)
                          - parent.spacing
                      )
                      elide: Text.ElideRight
                      textFormat: Text.PlainText
                      text: Format.sanitizeText(gpuProcRow.modelData.label, 40)
                      color: root.alpha(root.fg, 0.88)
                      font.family: root.fontFamily
                      font.pixelSize: root.bodySmallSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }
                }
              }
            }
          }
        }
      }

      // Vertical hairline dividers spanning the exact height of the columns row.
      Repeater {
        model: Math.max(0, root.hosts.length - 1)

        Rectangle {
          required property int index
          x: (index + 1) * root.columnWidth + index * root.columnGap + Math.floor(root.columnGap / 2)
          y: 0
          width: 1
          height: columnsRow.implicitHeight
          color: root.alpha(root.fg, 0.10)
        }
      }
    }
  }
}
