import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui
import "store" as Fleet
import "Format.js" as Format

BarWidget {
  id: root
  moduleName: "fleet"

  implicitWidth: barRow.implicitWidth
  implicitHeight: barRow.implicitHeight

  property bool opened: false
  property bool popoutSwitchClosing: false
  property string selectedHost: ""
  property string activeView: "hosts"
  property double nowMs: Date.now()

  readonly property var snapshot: Fleet.Store.snapshot
  readonly property var hosts: snapshot ? Format.toList(snapshot.hosts) : []
  readonly property var flow: snapshot && snapshot.flow ? snapshot.flow : null
  readonly property color fg: bar ? bar.barForeground : Color.foreground
  readonly property color panelFg: bar ? bar.foreground : Color.foreground
  readonly property color accentColor: Color.accent
  readonly property color urgentColor: "#ff5555"
  readonly property color warnColor: panelFg.hslLightness > 0.5 ? "#f1c75b" : "#9a6700"
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family
  readonly property var fontFeatures: ({"zero": 1})

  // Popout contract expected by Bar.qml / PopupCard.qml.
  function close() {
    opened = false
    selectedHost = ""
  }

  function closeForPopoutSwitch() {
    popoutSwitchClosing = true
    close()
    Qt.callLater(function() { popoutSwitchClosing = false })
  }

  function open() {
    opened = true
    maybeRefreshOnOpen()
  }

  function toggle() {
    if (opened) close()
    else open()
  }

  // Dedicated coordinator key so Bar.qml switches/closes this popup without
  // drawing its shared openPanelIndicator bar across the per-chip meters.
  QtObject {
    id: popoutOwner
    function close() { root.close() }
    function closeForPopoutSwitch() { root.closeForPopoutSwitch() }
  }

  function alpha(c, a) {
    return Qt.rgba(c.r, c.g, c.b, a)
  }

  function barTextColor(host) {
    if (!Fleet.Store.loaded || !host) return alpha(root.fg, 0.65)
    if (!host.online || host.level >= 2) return root.urgentColor
    if (host.level === 1) return root.warnColor
    return root.fg
  }

  function barMeterColor(host) {
    if (!Fleet.Store.loaded || !host) return alpha(root.fg, 0.25)
    if (!host.online || host.level >= 2) return root.urgentColor
    if (host.level === 1) return root.warnColor
    var ratio = Format.barRatio(host, Fleet.Store.loaded)
    if (ratio >= 0.6) return root.accentColor
    return alpha(root.fg, 0.72)
  }

  function barDotColor(host) {
    if (!Fleet.Store.loaded || !host) return alpha(root.fg, 0.35)
    if (!host.online || host.level >= 2) return root.urgentColor
    if (host.level === 1) return root.warnColor
    var ratio = Format.barRatio(host, Fleet.Store.loaded)
    if (ratio >= 0.2 || (host.jobs && host.jobs.work > 0)) return root.accentColor
    return alpha(root.fg, 0.45)
  }

  function flowChipColor() {
    if (!Fleet.Store.loaded || !root.flow) return alpha(root.fg, 0.65)
    var lvl = Number(root.flow.level || 0)
    if (lvl >= 2) return root.urgentColor
    if (lvl === 1) return root.warnColor
    return root.fg
  }

  function flowGlyphColor() {
    if (!Fleet.Store.loaded || !root.flow) return alpha(root.fg, 0.38)
    var lvl = Number(root.flow.level || 0)
    if (lvl >= 2) return root.urgentColor
    if (lvl === 1) return root.warnColor
    return root.flow.active ? root.accentColor : alpha(root.fg, 0.50)
  }

  function flowMeterColor() {
    if (!Fleet.Store.loaded || !root.flow) return alpha(root.fg, 0.25)
    var lvl = Number(root.flow.level || 0)
    if (lvl >= 2) return root.urgentColor
    if (lvl === 1) return root.warnColor
    return root.flow.active ? root.accentColor : alpha(root.fg, 0.65)
  }

  function maybeRefreshOnOpen() {
    root.nowMs = Date.now()
    var ts = Number(root.snapshot ? root.snapshot.ts : 0)
    if (!Fleet.Store.loaded || (root.nowMs / 1000 - ts) > 3.5) {
      Fleet.Store.refresh()
    }
  }

  function syncSettings() {
    var configuredHosts = setting("hosts", [])
    var configuredSched = setting("scheduler", "")
    var configuredInterval = setting("interval", 5)
    Fleet.Store.configure(configuredHosts, configuredSched, configuredInterval)
  }

  Component.onCompleted: syncSettings()
  onSettingsChanged: syncSettings()
  onActiveViewChanged: if (opened) Fleet.Store.refresh()
  onOpenedChanged: if (opened) maybeRefreshOnOpen()

  ShellIpc {
    target: "fleet"
    function open(): void { root.open() }
    function close(): void { root.close() }
    function show(): void { root.open() }
    function hide(): void { root.close() }
    function toggle(): void { root.toggle() }
  }

  Timer {
    interval: 1000
    running: root.opened
    repeat: true
    onTriggered: root.nowMs = Date.now()
  }

  // ── Top bar strip ────────────────────────────────────────────────────
  Item {
    id: barRow
    implicitWidth: nodesRow.implicitWidth + Style.space(2)
    implicitHeight: root.barSize

    Row {
      id: nodesRow
      anchors.centerIn: parent
      height: parent.height
      spacing: 0

      Repeater {
        model: root.hosts.length

        delegate: Row {
          id: chipWrap
          required property int index
          readonly property var host: root.hosts[index]
          height: nodesRow.height

          // Hairline divider between nodes
          Item {
            visible: chipWrap.index > 0
            width: Style.space(5)
            height: parent.height

            Rectangle {
              anchors.centerIn: parent
              width: 1
              height: Style.space(11)
              color: root.alpha(root.fg, 0.16)
            }
          }

          Item {
            id: nodeChip
            width: Math.max(Style.space(48), chipContent.implicitWidth + Style.space(4))
            height: parent.height

            property var registeredBar: null
            property bool interactive: true
            property bool pressable: true
            property bool concealed: false
            readonly property var reading: root.showLocalUsage && root.localUsage && chipWrap.host.online
              ? root.localUsage[chipWrap.host.name] : null
            readonly property var cpuPercent: reading && reading.hostCpu !== undefined ? reading.hostCpu
              : Fleet.Store.loaded && chipWrap.host.online && chipWrap.host.cpu ? chipWrap.host.cpu.percent : null
            readonly property real ratio: Format.clamp(cpuPercent / 100, 0, 1)

            function triggerPress(button) {
              if (button === Qt.MiddleButton || button === Qt.RightButton) {
                Fleet.Store.refresh()
                return
              }
              if (root.opened && root.activeView === "hosts") {
                root.close()
              } else {
                root.selectedHost = chipWrap.host.name
                root.activeView = "hosts"
                root.open()
              }
            }

            function syncClickRegistration() {
              if (registeredBar && registeredBar.unregisterClickTarget) registeredBar.unregisterClickTarget(nodeChip)
              registeredBar = root.bar
              if (registeredBar && registeredBar.registerClickTarget) registeredBar.registerClickTarget(nodeChip)
            }

            Connections {
              target: root
              function onBarChanged() { nodeChip.syncClickRegistration() }
            }
            Component.onCompleted: syncClickRegistration()
            Component.onDestruction: if (registeredBar && registeredBar.unregisterClickTarget) registeredBar.unregisterClickTarget(nodeChip)

            Rectangle {
              anchors.fill: parent
              anchors.topMargin: Style.space(3)
              anchors.bottomMargin: Style.space(3)
              radius: Style.space(4)
              color: chipMouse.containsMouse || (root.opened && root.activeView === "hosts" && root.selectedHost === chipWrap.host.name)
                ? root.alpha(root.fg, 0.09)
                : "transparent"
              Behavior on color { ColorAnimation { duration: Style.duration(120) } }
            }

            Row {
              id: chipContent
              anchors.left: parent.left
              anchors.leftMargin: Style.space(2)
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(2)

              Rectangle {
                width: Style.space(4)
                height: Style.space(4)
                radius: width / 2
                color: root.barDotColor(chipWrap.host)
                anchors.verticalCenter: parent.verticalCenter
                Behavior on color { ColorAnimation { duration: Style.duration(160) } }
              }

              Text {
                textFormat: Text.PlainText
                text: Format.barHostLabel(chipWrap.host.name)
                color: root.alpha(root.fg, 0.78)
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
                font.features: root.fontFeatures
                renderType: Text.NativeRendering
                anchors.verticalCenter: parent.verticalCenter
              }

              Column {
                id: chipReadouts
                width: Math.ceil(Style.font.body * 5 * 0.65)
                readonly property int lineHeight: Math.floor((nodeChip.height - Style.space(4)) / 2)
                anchors.verticalCenter: parent.verticalCenter
                anchors.verticalCenterOffset: -1

                component ChipValue: Text {
                  textFormat: Text.PlainText
                  width: chipReadouts.width
                  height: chipReadouts.lineHeight
                  elide: Text.ElideRight
                  horizontalAlignment: Text.AlignRight
                  verticalAlignment: Text.AlignVCenter
                  font.family: root.fontFamily
                  font.pixelSize: Math.min(Style.font.caption, height)
                  font.features: root.fontFeatures
                  renderType: Text.NativeRendering
                }

                ChipValue {
                  objectName: "jobSlotCount"
                  text: Format.barSlotText(chipWrap.host, Fleet.Store.loaded)
                  color: root.barTextColor(chipWrap.host)
                  font.bold: true
                }

                ChipValue {
                  objectName: "hostCpuValue"
                  text: Format.formatPercent(nodeChip.cpuPercent)
                  color: root.alpha(root.fg, 0.78)
                }
              }
            }

            // 2px hairline utilization bar along the bottom of the node slot
            Rectangle {
              anchors.left: parent.left
              anchors.right: parent.right
              anchors.leftMargin: Style.space(2)
              anchors.rightMargin: Style.space(2)
              anchors.bottom: parent.bottom
              anchors.bottomMargin: Style.space(2)
              height: 2
              radius: 1
              color: root.alpha(root.fg, 0.12)

              Rectangle {
                width: !chipWrap.host.online
                  ? parent.width
                  : Math.max(nodeChip.ratio > 0 ? 2 : 0, Math.round(parent.width * nodeChip.ratio))
                height: parent.height
                radius: parent.radius
                color: root.barMeterColor(chipWrap.host)
                Behavior on width {
                  NumberAnimation { duration: Style.duration(260); easing.type: Easing.OutCubic }
                }
                Behavior on color {
                  ColorAnimation { duration: Style.duration(160) }
                }
              }
            }

            MouseArea {
              id: chipMouse
              anchors.fill: parent
              hoverEnabled: true
              acceptedButtons: Qt.LeftButton | Qt.MiddleButton | Qt.RightButton
              cursorShape: Qt.PointingHandCursor
              onClicked: function(mouse) { nodeChip.triggerPress(mouse.button) }
            }
          }
        }
      }

      // Hairline divider before Flow score chip
      Item {
        width: Style.space(5)
        height: parent.height

        Rectangle {
          anchors.centerIn: parent
          width: 1
          height: Style.space(11)
          color: root.alpha(root.fg, 0.16)
        }
      }

      // Fleet Flow Score chip (◆ 96)
      Item {
        id: flowChip
        width: Math.max(Style.space(30), flowChipContent.implicitWidth + Style.space(4))
        height: parent.height

        property var registeredBar: null
        property bool interactive: true
        property bool pressable: true
        property bool concealed: false
        readonly property real ratio: Format.barFlowRatio(root.flow, Fleet.Store.loaded)

        function triggerPress(button) {
          if (button === Qt.MiddleButton || button === Qt.RightButton) {
            Fleet.Store.refresh()
            return
          }
          if (root.opened && root.activeView === "flow") {
            root.close()
          } else {
            root.selectedHost = ""
            root.activeView = "flow"
            root.open()
          }
        }

        function syncClickRegistration() {
          if (registeredBar && registeredBar.unregisterClickTarget) registeredBar.unregisterClickTarget(flowChip)
          registeredBar = root.bar
          if (registeredBar && registeredBar.registerClickTarget) registeredBar.registerClickTarget(flowChip)
        }

        Connections {
          target: root
          function onBarChanged() { flowChip.syncClickRegistration() }
        }
        Component.onCompleted: syncClickRegistration()
        Component.onDestruction: if (registeredBar && registeredBar.unregisterClickTarget) registeredBar.unregisterClickTarget(flowChip)

        Rectangle {
          anchors.fill: parent
          anchors.topMargin: Style.space(3)
          anchors.bottomMargin: Style.space(3)
          radius: Style.space(4)
          color: flowMouse.containsMouse || (root.opened && root.activeView === "flow")
            ? root.alpha(root.fg, 0.09)
            : "transparent"
          Behavior on color { ColorAnimation { duration: Style.duration(120) } }
        }

        Row {
          id: flowChipContent
          anchors.left: parent.left
          anchors.leftMargin: Style.space(2)
          anchors.verticalCenter: parent.verticalCenter
          spacing: Style.space(2)

          Text {
            textFormat: Text.PlainText
            text: "◆"
            color: root.flowGlyphColor()
            font.family: root.fontFamily
            font.pixelSize: Style.font.caption
            renderType: Text.NativeRendering
            anchors.verticalCenter: parent.verticalCenter
            Behavior on color { ColorAnimation { duration: Style.duration(160) } }
          }

          Text {
            textFormat: Text.PlainText
            width: Math.ceil(font.pixelSize * 3 * 0.75)
            horizontalAlignment: Text.AlignRight
            text: Format.barFlowText(root.flow, Fleet.Store.loaded)
            color: root.flowChipColor()
            font.family: root.fontFamily
            font.pixelSize: Style.font.body
            font.bold: true
            font.features: root.fontFeatures
            renderType: Text.NativeRendering
            anchors.verticalCenter: parent.verticalCenter
            Behavior on color { ColorAnimation { duration: Style.duration(160) } }
          }
        }

        // 2px hairline flow score meter along the bottom
        Rectangle {
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.leftMargin: Style.space(2)
          anchors.rightMargin: Style.space(2)
          anchors.bottom: parent.bottom
          anchors.bottomMargin: Style.space(2)
          height: 2
          radius: 1
          color: root.alpha(root.fg, 0.12)

          Rectangle {
            width: Math.max(flowChip.ratio > 0 ? 2 : 0, Math.round(parent.width * flowChip.ratio))
            height: parent.height
            radius: parent.radius
            color: root.flowMeterColor()
            Behavior on width {
              NumberAnimation { duration: Style.duration(260); easing.type: Easing.OutCubic }
            }
            Behavior on color {
              ColorAnimation { duration: Style.duration(160) }
            }
          }
        }

        MouseArea {
          id: flowMouse
          anchors.fill: parent
          hoverEnabled: true
          acceptedButtons: Qt.LeftButton | Qt.MiddleButton | Qt.RightButton
          cursorShape: Qt.PointingHandCursor
          onClicked: function(mouse) { flowChip.triggerPress(mouse.button) }
        }
      }
    }
  }

  readonly property bool showLocalUsage: opened && activeView === "hosts"
  readonly property var usageHostNames: root.hosts
    .map(function(h) { return h && h.name ? String(h.name) : "" })
    .filter(function(n) { return n.length > 0 && n !== "local" })
  readonly property string usageHostKey: usageHostNames.join(",")
  property var localUsage: null

  function triggerLocalUsage() {
    if (!root.showLocalUsage) return
    var names = root.usageHostNames.length > 0 ? root.usageHostNames : Fleet.Store.hostList
    if (!names || names.length === 0) return
    if (usageProcess.running) return
    usageProcess.command = [
      "python3",
      Qt.resolvedUrl("local_usage.py").toString().replace(/^file:\/\//, "")
    ].concat(names)
    usageProcess.running = true
  }

  onShowLocalUsageChanged: {
    if (showLocalUsage) {
      root.localUsage = null
      triggerLocalUsage()
    } else {
      root.localUsage = null
    }
  }

  onUsageHostKeyChanged: {
    if (root.showLocalUsage && root.usageHostNames.length > 0 && !root.localUsage) {
      triggerLocalUsage()
    }
  }

  Process {
    id: usageProcess
    command: ["python3", Qt.resolvedUrl("local_usage.py").toString().replace(/^file:\/\//, "")]
    stdout: SplitParser {
      onRead: function(line) {
        try {
          var parsed = JSON.parse(line)
          if (parsed && typeof parsed === "object") root.localUsage = parsed
        } catch (error) {
          root.localUsage = ({})
        }
      }
    }
    onExited: (exitCode, exitStatus) => {
      if (exitCode !== 0 && !root.localUsage) root.localUsage = ({})
    }
  }

  Timer {
    interval: 8000
    repeat: true
    running: root.showLocalUsage
    onTriggered: root.triggerLocalUsage()
  }

  // ── Click PopupCard ──────────────────────────────────────────────────
  PopupCard {
    id: popup
    anchorItem: barRow
    bar: root.bar
    owner: popoutOwner
    open: root.opened
    triggerMode: "click"
    contentWidth: popup.fittedContentWidth(Style.space(root.activeView === "flow" ? 1000 : 1300))
    contentHeight: popup.fittedContentHeight(
      root.activeView === "flow" ? flowCard.implicitHeight : card.implicitHeight,
      root.activeView === "flow" ? Style.space(760) : 0
    )

    Flickable {
      anchors.fill: parent
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      flickableDirection: Flickable.VerticalFlick
      contentWidth: width
      contentHeight: root.activeView === "flow" ? flowCard.implicitHeight : card.implicitHeight

      FleetCard {
        id: card
        localUsage: root.localUsage
        visible: root.activeView !== "flow"
        width: parent.width
        snapshot: root.snapshot
        loaded: Fleet.Store.loaded
        stale: Fleet.Store.stale
        highlightedHost: root.selectedHost
        nowMs: root.nowMs
        fg: root.panelFg
        accent: root.accentColor
        warn: root.warnColor
        urgent: root.urgentColor
        surface: Color.popups.background
        fontFamily: root.fontFamily
        titleSize: Style.font.title
        subtitleSize: Style.font.subtitle
        bodySize: Style.font.body
        bodySmallSize: Style.font.bodySmall
        captionSize: Style.font.caption
        animMs: Style.duration(220)
        onSwitchViewRequested: function(view) {
          if (view === "flow") root.selectedHost = ""
          root.activeView = view
        }
      }

      FlowCard {
        id: flowCard
        visible: root.activeView === "flow"
        width: parent.width
        snapshot: root.snapshot
        loaded: Fleet.Store.loaded
        stale: Fleet.Store.stale
        nowMs: root.nowMs
        fg: root.panelFg
        accent: root.accentColor
        warn: root.warnColor
        urgent: root.urgentColor
        surface: Color.popups.background
        fontFamily: root.fontFamily
        titleSize: Style.font.title
        subtitleSize: Style.font.subtitle
        bodySize: Style.font.body
        bodySmallSize: Style.font.bodySmall
        captionSize: Style.font.caption
        animMs: Style.duration(220)
        onSwitchViewRequested: function(view) { root.activeView = view }
      }
    }
  }
}
