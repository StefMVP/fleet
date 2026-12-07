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
  readonly property int columnGap: 21
  readonly property real columnWidth: hosts.length > 0
    ? Math.floor((width - (hosts.length - 1) * columnGap) / hosts.length)
    : width

  function jobWarnings(host) {
    if (!host.jobs) return []
    return [host.jobs.hostError || ""].concat(
      Format.toList(host.jobs.waitReasons).map(reason => "Queue · " + reason)).filter(Boolean)
  }

  readonly property var sections: {
    var rows = [{kind: "header"}]
    if (hosts.some(h => !h.online || !h.cpu)) rows.push({kind: "status"})
    rows.push({kind: "jobs"}, {kind: "slots"})
    if (hosts.some(h => jobWarnings(h).length > 0)) rows.push({kind: "warning"})
    var count = hosts.reduce((n, h) => Math.max(n, h.jobs ? Format.toList(h.jobs.items).length : 0), 0)
    for (var i = 0; i < count; i++) rows.push({kind: "jobTitle", index: i}, {kind: "jobDetail", index: i})
    for (var j = 0; j < 3; j++) rows.push({kind: "ranking", index: j})
    return rows.concat([{kind: "cpu"}, {kind: "ram"}, {kind: "disk"}])
  }

  implicitWidth: 660
  implicitHeight: contentColumn.implicitHeight

  function alpha(c, a) {
    return Qt.rgba(c.r, c.g, c.b, a)
  }

  function levelColor(level, ratio) {
    if (level >= 2) return root.urgent
    if (level === 1) return root.warn
    if (ratio !== undefined && ratio >= 0.6) return root.accent
    return root.fg
  }

  function barFillColor(level, ratio) {
    if (level >= 2) return root.urgent
    if (level === 1) return root.warn
    if (ratio >= 0.6) return root.accent
    return alpha(root.fg, root.isDark ? 0.68 : 0.60)
  }

  function dotColor(host) {
    if (!root.loaded || !host) return alpha(root.fg, 0.35)
    if (!host.online) return root.urgent
    if (host.level >= 2) return root.urgent
    if (host.level === 1) return root.warn
    var pct = host.cpu ? Number(host.cpu.percent) : 0
    if (pct >= 20 || (host.jobs && host.jobs.work > 0)) return root.accent
    return alpha(root.fg, 0.48)
  }

  function lastSeenText(lastSeenSec) {
    if (!lastSeenSec || lastSeenSec <= 0) return ""
    var age = Math.max(0, Math.floor(root.nowMs / 1000 - lastSeenSec))
    return "Last seen " + Format.formatAge(age) + " ago"
  }

  function jobLines(host, reading) {
    if (!reading || !host.jobs || !host.jobs.available) return []
    var jobs = Format.toList(host.jobs.items).filter(j => reading.jobs[j.sandbox] > 0)
    jobs.sort((a, b) => reading.jobs[b.sandbox] - reading.jobs[a.sandbox] || a.id.localeCompare(b.id))
    return jobs.slice(0, 3).map(j => reading.jobs[j.sandbox].toFixed(1) + "%  " + j.profile + " · " + (j.app || j.id))
  }

  Column {
    id: contentColumn
    width: parent.width
    spacing: 8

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

    // ── Side-by-side host columns + hairline dividers ──────────────────
    Item {
      id: columnsWrap
      width: parent.width
      implicitHeight: columnsRow.implicitHeight

      Column {
        id: columnsRow
        width: parent.width
        spacing: 4

        Repeater {
          model: root.sections
          Row {
            id: sectionRow
            required property var modelData
            width: parent.width
            spacing: root.columnGap

            Repeater {
              model: root.hosts.length
              Item {
                id: hostColumnContainer
                required property int index
                readonly property var host: root.hosts[index]
                readonly property var section: sectionRow.modelData
                readonly property var job: host.jobs && host.jobs.items ? host.jobs.items[section.index] : null
                width: root.columnWidth
                // Row skips zero-height items. Reserve the host column for empty cells.
                height: Math.max(1, cellLoader.height)
                Loader {
                  id: cellLoader
                  width: parent.width
                  sourceComponent: {
                    switch (section.kind) {
                    case "header": return hostHeader
                    case "status": return !host.online ? offline : !host.cpu ? loading : null
                    case "jobs": return jobHeading
                    case "slots": return slotDetails
                    case "warning": return warnings
                    case "jobTitle": return job ? jobTitle : null
                    case "jobDetail": return job ? jobDetail : null
                    case "ranking": return rankingBlock
                    case "cpu": return cpu
                    case "ram": return ram
                    case "disk": return disk
                    }
                    return null
                  }
                }

                Component {
                  id: hostHeader
                  Row {
                    id: nodeHeader
                    width: parent.width
                    spacing: 6

                    Rectangle {
                      id: statusDot
                      width: 7
                      height: 7
                      radius: 3.5
                      color: root.dotColor(hostColumnContainer.host)
                      anchors.verticalCenter: parent.verticalCenter
                    }

                    Text {
                      id: hostNameText
                      textFormat: Text.PlainText
                      text: Format.sanitizeText(hostColumnContainer.host.name, 512)
                      color: root.fg
                      font.family: root.fontFamily
                      font.pixelSize: root.subtitleSize
                      font.bold: true
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }

                    Rectangle {
                      id: statusPill
                      visible: String(hostColumnContainer.host.statusLabel || "") !== ""
                      width: statusPillText.implicitWidth + 10
                      height: statusPillText.implicitHeight + 3
                      radius: 3
                      color: root.alpha(hostColumnContainer.host.level >= 2 ? root.urgent : root.warn, 0.16)
                      anchors.verticalCenter: parent.verticalCenter

                      Text {
                        id: statusPillText
                        anchors.centerIn: parent
                        textFormat: Text.PlainText
                        text: Format.sanitizeText(hostColumnContainer.host.statusLabel, 512)
                        color: hostColumnContainer.host.level >= 2 ? root.urgent : root.warn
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
                      visible: hostColumnContainer.host.online && !!hostColumnContainer.host.cpu
                      textFormat: Text.PlainText
                      text: {
                        if (!hostColumnContainer.host.cpu) return ""
                        var parts = []
                        var t = Format.formatTemp(hostColumnContainer.host.cpu.tempC)
                        if (t) parts.push(t)
                        parts.push("ld " + Number(hostColumnContainer.host.cpu.load1 || 0).toFixed(2))
                        return parts.join(" · ")
                      }
                      color: hostColumnContainer.host.cpu && hostColumnContainer.host.cpu.tempC >= 88
                        ? (hostColumnContainer.host.cpu.tempC >= 96 ? root.urgent : root.warn)
                        : root.alpha(root.fg, 0.56)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }
                }

                Component {
                  id: offline
                  Rectangle {
                    implicitHeight: offlineCol.implicitHeight + 18
                    width: parent.width
                    radius: 4
                    color: root.alpha(root.urgent, 0.08)
                    border.width: 1
                    border.color: root.alpha(root.urgent, 0.28)

                    Column {
                      id: offlineCol
                      anchors.left: parent.left
                      anchors.right: parent.right
                      anchors.verticalCenter: parent.verticalCenter
                      anchors.margins: 10
                      spacing: 4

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
                        width: parent.width
                        textFormat: Text.PlainText
                        wrapMode: Text.Wrap
                        text: Format.sanitizeText(hostColumnContainer.host.error || "Connection failed", 512)
                        color: root.alpha(root.fg, 0.72)
                        font.family: root.fontFamily
                        font.pixelSize: root.captionSize
                        font.features: root.fontFeatures
                      }

                      Text {
                        visible: root.lastSeenText(hostColumnContainer.host.lastSeen) !== ""
                        width: parent.width
                        textFormat: Text.PlainText
                        text: root.lastSeenText(hostColumnContainer.host.lastSeen)
                        color: root.alpha(root.fg, 0.50)
                        font.family: root.fontFamily
                        font.pixelSize: root.captionSize
                        font.features: root.fontFeatures
                      }
                    }
                  }
                }

                Component {
                  id: loading
                  Text {
                    width: parent.width
                    textFormat: Text.PlainText
                    text: "Reading host…"
                    color: root.alpha(root.fg, 0.55)
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    font.features: root.fontFeatures
                  }
                }

                Component {
                  id: jobHeading
                  Text {
                    width: parent.width
                    textFormat: Text.PlainText
                    text: !hostColumnContainer.host.jobs || !hostColumnContainer.host.jobs.available ? "Jobs · scheduler data unavailable"
                      : "Jobs · " + hostColumnContainer.host.jobs.active + " active · " + hostColumnContainer.host.jobs.queued + " queued"
                        + (hostColumnContainer.host.jobs.draining ? " · draining" : "")
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    font.bold: true
                    color: root.fg
                  }
                }

                Component {
                  id: slotDetails
                  Text {
                    width: parent.width
                    textFormat: Text.PlainText
                    text: {
                      var host = hostColumnContainer.host
                      var jobs = host.jobs
                      var offload = Format.offloadDetails(host)
                      if (!jobs || !jobs.available || jobs.reservedJobs === undefined) return offload
                      var held = jobs.maxJobs === null ? jobs.reservedJobs + " reserved · no count cap\n"
                        : jobs.reservedJobs + "/" + jobs.maxJobs + " reserved\n"
                      return offload + "\nJob · " + held + "Warm starts by size\n" + Format.slotDetails(jobs)
                    }
                    wrapMode: Text.Wrap
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    color: root.fg
                  }
                }

                Component {
                  id: warnings
                  Text {
                    width: parent.width
                    textFormat: Text.PlainText
                    text: root.jobWarnings(hostColumnContainer.host).join("\n")
                    wrapMode: Text.Wrap
                    font.family: root.fontFamily
                    font.pixelSize: root.captionSize
                    color: root.warn
                  }
                }

                Component {
                  id: jobTitle
                  Text {
                    width: parent.width
                    textFormat: Text.PlainText
                    text: [hostColumnContainer.job.profile, hostColumnContainer.job.app, hostColumnContainer.job.id].filter(Boolean).join(" · ")
                    wrapMode: Text.Wrap
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySmallSize
                    color: root.fg
                  }
                }

                Component {
                  id: jobDetail
                  Text {
                    width: parent.width
                    textFormat: Text.PlainText
                    text: (hostColumnContainer.job.runner ? "Runner · " : "") + hostColumnContainer.job.state + " · "
                      + Format.formatMbShort(hostColumnContainer.job.residentMb) + " RAM · age " + Format.formatAge(hostColumnContainer.job.ageSec)
                    font.family: root.fontFamily
                    font.pixelSize: root.captionSize
                    color: root.alpha(root.fg, 0.72)
                  }
                }

                Component {
                  id: rankingBlock
                  Column {
                    id: ranking
                    readonly property string modelData: ["Top jobs · host CPU", "CPU by workload · host share", "GPU processes"][index]
                    readonly property int index: hostColumnContainer.section.index
                    readonly property var host: hostColumnContainer.host
                    readonly property var reading: root.localUsage ? root.localUsage[host.name] : null
                    readonly property bool expanded: index === 1 && root.expandedCpuHost === host.name
                    readonly property var lines: !reading || !host.online ? []
                      : index === 0 ? root.jobLines(host, reading) : index === 1 ? (expanded ? reading.cpu.concat(reading.otherCpu || []) : reading.cpu) : reading.gpu
                    width: parent.width
                    spacing: 2
                    Text {
                      textFormat: Text.PlainText
                      text: ranking.modelData
                      font.family: root.fontFamily
                      font.pixelSize: root.bodySmallSize
                      font.bold: true
                      color: root.fg
                    }
                    Repeater {
                      model: ranking.index === 1 ? Math.max(5, ranking.lines.length) : 3
                      Text {
                        required property int index
                        width: parent.width
                        textFormat: Text.PlainText
                        readonly property bool expandable: ranking.index === 1 && !!ranking.reading && !!ranking.reading.otherCpu
                          && ranking.reading.otherCpu.length > 0 && (ranking.lines[index] || "").endsWith("  Other workloads")
                        text: expandable ? ranking.lines[index] + (ranking.expanded ? " ▴" : " ▾") : (ranking.expanded && index >= ranking.reading.cpu.length ? "    " : "") + (ranking.lines[index] || (index > 0 ? "" : !ranking.host.online ? "Offline"
                          : !root.localUsage ? "Sampling…" : !ranking.reading ? "Unavailable"
                          : ranking.index === 0 && (!ranking.host.jobs || !ranking.host.jobs.available) ? "Jobs unavailable"
                          : ranking.index === 2 ? "No GPU activity reported" : "No activity measured"))
                        height: Math.ceil(font.pixelSize * 1.55)
                        elide: Text.ElideRight
                        font.family: root.fontFamily
                        font.pixelSize: root.bodySmallSize
                        color: expandable ? root.accent : root.alpha(root.fg, 0.82)
                        MouseArea {
                          anchors.fill: parent
                          enabled: parent.expandable
                          cursorShape: Qt.PointingHandCursor
                          onClicked: root.expandedCpuHost = ranking.expanded ? "" : ranking.host.name
                        }
                      }
                    }
                  }
                }

                Component {
                  id: cpu
                  Column {
                    id: cpuBlock
                    width: parent.width
                    spacing: 4
                    readonly property var reading: root.localUsage ? root.localUsage[hostColumnContainer.host.name] : null
                    readonly property var percent: reading && reading.hostCpu !== undefined ? reading.hostCpu
                      : hostColumnContainer.host.cpu ? hostColumnContainer.host.cpu.percent : null
                    readonly property real ratio: Format.clamp(Number(percent) / 100, 0, 1)
                    readonly property int lvl: hostColumnContainer.host.cpu
                      ? Number(hostColumnContainer.host.cpu.level || 0) : 0

                    Row {
                      width: parent.width
                      Text {
                        width: parent.width * 0.5
                        textFormat: Text.PlainText
                        text: "CPU"
                        color: root.alpha(root.fg, 0.68)
                        font.family: root.fontFamily
                        font.pixelSize: root.bodySmallSize
                        font.features: root.fontFeatures
                      }
                      Text {
                        width: parent.width * 0.5
                        horizontalAlignment: Text.AlignRight
                        textFormat: Text.PlainText
                        text: Format.formatPercent(cpuBlock.percent)
                        color: root.levelColor(cpuBlock.lvl, cpuBlock.ratio)
                        font.family: root.fontFamily
                        font.pixelSize: root.bodySize
                        font.bold: true
                        font.features: root.fontFeatures
                      }
                    }

                    Rectangle {
                      width: parent.width
                      height: 5
                      radius: 2.5
                      color: root.alpha(root.fg, 0.11)

                      Rectangle {
                        width: Math.max(cpuBlock.ratio > 0 ? 3 : 0, Math.round(parent.width * cpuBlock.ratio))
                        height: parent.height
                        radius: parent.radius
                        color: root.barFillColor(cpuBlock.lvl, cpuBlock.ratio)
                        Behavior on width {
                          NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic }
                        }
                      }
                    }

                    Text {
                      width: parent.width
                      textFormat: Text.PlainText
                      wrapMode: Text.Wrap
                      text: Format.cpuSubline(hostColumnContainer.host)
                      color: root.alpha(root.fg, 0.56)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                    }
                  }
                }

                Component {
                  id: ram
                  Column {
                    id: ramBlock
                    width: parent.width
                    spacing: 4
                    readonly property real ratio: hostColumnContainer.host.ram
                      ? Format.clamp(hostColumnContainer.host.ram.percent / 100, 0, 1) : 0
                    readonly property int lvl: hostColumnContainer.host.ram
                      ? Number(hostColumnContainer.host.ram.level || 0) : 0

                    Row {
                      width: parent.width
                      Text {
                        id: ramLabel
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
                        width: Math.max(4, parent.width - ramLabel.implicitWidth - ramValRow.implicitWidth)
                      }
                      Row {
                        id: ramValRow
                        spacing: 6
                        Text {
                          textFormat: Text.PlainText
                          text: hostColumnContainer.host.ram
                            ? Format.formatBytesShort(hostColumnContainer.host.ram.usedBytes)
                              + " / " + Format.formatBytesShort(hostColumnContainer.host.ram.totalBytes)
                            : "—"
                          color: root.alpha(root.fg, 0.62)
                          font.family: root.fontFamily
                          font.pixelSize: root.captionSize
                          font.features: root.fontFeatures
                          anchors.verticalCenter: parent.verticalCenter
                        }
                        Text {
                          textFormat: Text.PlainText
                          text: hostColumnContainer.host.ram ? Format.formatPercent(hostColumnContainer.host.ram.percent) : "—"
                          color: root.levelColor(ramBlock.lvl, 0)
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
                        width: Math.max(ramBlock.ratio > 0 ? 3 : 0, Math.round(parent.width * ramBlock.ratio))
                        height: parent.height
                        radius: parent.radius
                        color: root.barFillColor(ramBlock.lvl, ramBlock.ratio >= 0.75 ? 0.65 : 0)
                        Behavior on width {
                          NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic }
                        }
                      }
                    }

                    Text {
                      width: parent.width
                      textFormat: Text.PlainText
                      wrapMode: Text.Wrap
                      text: Format.ramSubline(hostColumnContainer.host)
                      color: root.alpha(root.fg, 0.56)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                    }
                  }
                }

                Component {
                  id: disk
                  Column {
                    id: diskBlock
                    width: parent.width
                    spacing: 4
                    readonly property real ratio: hostColumnContainer.host.storage
                      ? Format.clamp(hostColumnContainer.host.storage.percent / 100, 0, 1) : 0
                    readonly property int lvl: hostColumnContainer.host.storage
                      ? Number(hostColumnContainer.host.storage.level || 0) : 0

                    Row {
                      width: parent.width
                      Text {
                        id: diskLabel
                        textFormat: Text.PlainText
                        text: "Storage"
                        color: root.alpha(root.fg, 0.68)
                        font.family: root.fontFamily
                        font.pixelSize: root.bodySmallSize
                        font.features: root.fontFeatures
                        anchors.verticalCenter: parent.verticalCenter
                      }
                      Item {
                        height: 1
                        width: Math.max(4, parent.width - diskLabel.implicitWidth - diskValRow.implicitWidth)
                      }
                      Row {
                        id: diskValRow
                        spacing: 6
                        Text {
                          textFormat: Text.PlainText
                          text: hostColumnContainer.host.storage
                            ? Format.formatBytes(hostColumnContainer.host.storage.availableBytes) + " free"
                            : "—"
                          color: root.levelColor(diskBlock.lvl, 0)
                          font.family: root.fontFamily
                          font.pixelSize: root.bodySize
                          font.bold: true
                          font.features: root.fontFeatures
                          anchors.verticalCenter: parent.verticalCenter
                        }
                        Text {
                          textFormat: Text.PlainText
                          text: hostColumnContainer.host.storage ? Format.formatPercent(hostColumnContainer.host.storage.percent) : ""
                          color: root.alpha(root.fg, 0.56)
                          font.family: root.fontFamily
                          font.pixelSize: root.captionSize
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
                        width: Math.max(diskBlock.ratio > 0 ? 3 : 0, Math.round(parent.width * diskBlock.ratio))
                        height: parent.height
                        radius: parent.radius
                        color: root.barFillColor(diskBlock.lvl, 0)
                        Behavior on width {
                          NumberAnimation { duration: root.animMs; easing.type: Easing.OutCubic }
                        }
                      }
                    }

                    Text {
                      width: parent.width
                      textFormat: Text.PlainText
                      wrapMode: Text.Wrap
                      text: Format.storageSubline(hostColumnContainer.host)
                      color: root.alpha(root.fg, 0.56)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                      font.features: root.fontFeatures
                    }
                  }
                }
                Rectangle {
                  visible: hostColumnContainer.section.kind === "header" && root.highlightedHost === hostColumnContainer.host.name
                  y: -4
                  width: parent.width
                  height: 2
                  color: root.accent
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
