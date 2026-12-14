import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

// omariglol — the bar widget's panel.
//
// A compact instrument console:
//   1. a trigger that measures every instrument in the workspace, or runs the
//      loaded Python script;
//   2. a Detect action that scans the network from the shell itself and lists
//      what it finds, without involving the desktop app;
//   3. the workspace instrument list, with each one's last reading or error;
//   4. a clickable script card: NO SCRIPT opens a file picker, a loaded script
//      runs, and CHANGE replaces it.
//
// The panel owns the data; BarWidget.qml reads it for the bar face. Side
// effects stay limited to `Process` calls to the `riglol` binary and zenity —
// no network code, no dynamic evaluation (Omarchy plugins run unsandboxed).
Panel {
  id: root
  moduleName: "tech.alatcerdas.omariglol"
  ipcTarget: "tech.alatcerdas.omariglol"
  manageIpc: false

  property var anchorItem: null

  // The bar tracks the widget mounted in its slot — BarWidget.qml — not this
  // nested panel. Everything the bar identifies a panel by has to be that
  // widget: the popout coordinator compares against `slot.activeItem`, and
  // switchPanelFrom looks the slot up the same way.
  property var hostWidget: null
  readonly property var barIdentity: hostWidget || root

  // ---- Settings (mirrored from the host widget's shell.json entry).
  readonly property string binary: setting("binary", "riglol")
  readonly property string workspace: setting("workspace", "")
  readonly property string scriptPath: setting("scriptPath", "")
  readonly property string measureCommand: setting("measureCommand", "")

  // ---- State.
  property var report: null
  property bool measuring: false
  property string lastError: ""

  property bool autoscaling: false
  property string autoscaleStatus: ""

  property var discovery: null
  property bool detecting: false
  property string discoveryError: ""

  property bool runningScript: false
  property bool pickingScript: false
  property string scriptStatus: ""

  property string removingId: ""
  property string removeStatus: ""
  property string pendingRemoveId: ""

  property string measuringId: ""
  property string measuringInstrumentId: ""

  property var addingInstrument: null
  property string addingAddress: ""
  property string addStatus: ""

  property string editingId: ""
  property string editingLabel: ""
  property bool editingUsb: false
  property string editStatus: ""
  property var editOptions: ({})
  property bool applyingEdit: false

  readonly property color contentForeground: bar ? bar.foreground : Commons.Color.foreground
  readonly property string contentFontFamily: bar ? bar.fontFamily : Style.font.family

  readonly property bool hasScript: root.scriptPath !== ""
  readonly property bool busy: root.measuring || root.runningScript
  readonly property bool removing: root.removingId !== ""
  readonly property bool adding: root.addingAddress !== ""
  readonly property bool measuringOne: root.measuringId !== ""
  readonly property bool anyBusy: root.busy || root.autoscaling || root.detecting || root.pickingScript || root.removing || root.adding || root.applyingEdit || root.measuringOne

  // Honest, text-labelled status. The colour is only reinforcement; the word
  // is always shown alongside the dot (DESIGN.md §2: never colour-only).
  // Commons.Color exposes foreground/background/accent/urgent/muted only, so
  // "ok" maps to accent, "idle" to muted, "error" to urgent.
  function statusWord(result) {
    if (!result) return "idle"
    if (result.error) return "error"
    if (result.is_measurement) return "ok"
    return "idle"
  }

  function statusColor(result) {
    if (!result) return Commons.Color.muted
    if (result.error) return Commons.Color.urgent
    if (result.is_measurement) return Commons.Color.accent
    return Commons.Color.muted
  }

  function statusFill(result) {
    if (!result || statusWord(result) === "idle") return "transparent"
    return Util.alpha(statusColor(result), 0.08)
  }
  readonly property string triggerLabel: root.hasScript ? "RUN SCRIPT" : "MEASURE ALL"
  readonly property string detectLabel: root.detecting
    ? "SCANNING\u2026"
    : (root.discovery ? "RESCAN" : "DETECT")

  readonly property var results: root.report && Array.isArray(root.report.results) ? root.report.results : []
  readonly property var discovered: root.discovery && Array.isArray(root.discovery.found) ? root.discovery.found : []
  readonly property string workspaceLabel: root.report
    ? (root.report.workspace || "workspace")
    : "no workspace loaded"
  readonly property string scriptCardTitle: root.hasScript ? "SCRIPT LOADED" : "NO SCRIPT"
  readonly property string scriptCardDetail: root.hasScript
    ? root.scriptPath
    : (root.pickingScript ? "Waiting for the file picker\u2026" : "Click to choose a Python script")

  // ---- Lifecycle. Opening the panel populates it if it has never run.
  function open() {
    setCenterHoverRevealSuppressed(false)
    root.controller.show()
    if (!root.report && !root.busy) root.measure()
  }

  function openFromHotkey() {
    root.controller.show()
    if (!root.report && !root.busy) root.measure()
    // Set after showing, not before: showing hands the popout coordinator
    // over, which closes whichever panel was open, and that close clears the
    // shared flag. Deferring means the panel taking over always wins.
    Qt.callLater(function() {
      if (root.opened) setCenterHoverRevealSuppressed(true)
    })
  }

  function close() {
    setCenterHoverRevealSuppressed(false)
    root.controller.hide()
  }

  function toggle() {
    if (root.opened) root.close()
    else root.openFromHotkey()
  }

  function switchPanel(direction) {
    if (root.bar && typeof root.bar.switchPanelFrom === "function")
      return root.bar.switchPanelFrom(root.barIdentity, direction)
    return false
  }

  function setCenterHoverRevealSuppressed(value) {
    if (root.bar && typeof root.bar.setCenterHoverRevealSuppressed === "function")
      root.bar.setCenterHoverRevealSuppressed(value)
    else if (root.bar && "centerHoverRevealSuppressed" in root.bar)
      root.bar.centerHoverRevealSuppressed = value
  }

  // ---- Actions.
  function refresh() {
    root.measure()
  }

  // Ask every instrument that supports it to fit its display to the signal.
  function autoscale() {
    if (root.anyBusy) return
    root.autoscaling = true
    root.autoscaleStatus = ""
    autoscaleProc.running = true
  }

  function measure() {
    if (root.anyBusy) return
    root.measuring = true
    root.lastError = ""
    measureProc.running = true
  }

  // Forget one instrument from the active workspace.
  function removeInstrument(instrumentId) {
    if (root.anyBusy) return
    var id = String(instrumentId || "")
    if (!id) return
    root.pendingRemoveId = ""
    root.removeStatus = ""
    root.removingId = id
    removeProc.running = true
  }

  // Two-tap removal: the first tap arms, the second removes. The row shows a
  // check mark and the status line says what is about to happen, so a stray
  // click cannot delete an instrument.
  function requestRemove(instrumentId) {
    if (root.anyBusy) return
    var id = String(instrumentId || "")
    if (!id) return
    if (root.pendingRemoveId === id) {
      root.removeInstrument(id)
      return
    }
    root.pendingRemoveId = id
    root.removeStatus = "Tap the check again to remove this instrument."
  }

  // Open the inline configuration editor for one workspace instrument.
  function openEditor(instrument) {
    if (root.anyBusy) return
    var id = String((instrument && instrument.instrument_id) || "")
    if (!id) return
    root.pendingRemoveId = ""
    root.editingId = id
    root.editingLabel = String((instrument && instrument.label) || id)
    root.editingUsb = id.indexOf("usb:") === 0
    root.editStatus = ""
  }

  function closeEditor() {
    root.editingId = ""
    root.editingLabel = ""
    root.editingUsb = false
    root.editStatus = ""
  }

  // Apply one configuration change through `riglol workspace edit`.
  function applyEdit(options) {
    if (root.anyBusy || root.editingId === "") return
    root.editOptions = options || {}
    root.editStatus = ""
    root.applyingEdit = true
    editProc.running = true
  }

  // Validate a free-form timeout from the editor's text field.
  function applyTimeout(text) {
    var value = Number(String(text).trim())
    if (!isFinite(value) || value <= 0) {
      root.editStatus = "Timeout must be a positive number of seconds."
      return
    }
    root.applyEdit({ timeout: Math.max(1, Math.round(value)) })
  }

  // Validate a free-form port. An empty field clears the override.
  function applyPort(text) {
    var trimmed = String(text).trim()
    if (trimmed === "") {
      root.applyEdit({ port: null })
      return
    }
    var value = Number(trimmed)
    if (!isFinite(value) || value < 1 || value > 65535 || Math.floor(value) !== value) {
      root.editStatus = "Port must be a whole number from 1 to 65535."
      return
    }
    root.applyEdit({ port: value })
  }

  // The trigger: a script wins when one is configured, otherwise measure all.
  function trigger() {
    if (root.anyBusy) return
    if (root.hasScript) root.runScript()
    else root.measure()
  }

  function runScript() {
    if (!root.hasScript || root.anyBusy) return
    root.runningScript = true
    root.scriptStatus = ""
    scriptProc.running = true
  }

  // Scan the network without going through the desktop app. The CLI owns the
  // network policy; the panel only renders what comes back. Detection is
  // read-only: adding a result is a separate, explicit tap.
  function detect() {
    if (root.anyBusy) return
    root.detecting = true
    root.discoveryError = ""
    root.addStatus = ""
    root.editStatus = ""
    root.pendingRemoveId = ""
    discoveryProc.running = true
  }

  // Add one detected instrument to the workspace.
  function addDetected(instrument) {
    if (root.anyBusy) return
    var address = Model.discoveryAddress(instrument)
    if (!address) return
    root.addStatus = ""
    root.addingInstrument = instrument
    root.addingAddress = address
    addProc.running = true
  }

  // Measure a single workspace instrument. The connection lives for this
  // command only, so no persistent "connected" state is claimed.
  function measureInstrument(instrumentId) {
    if (root.anyBusy) return
    var id = String(instrumentId || "")
    if (!id) return
    root.pendingRemoveId = ""
    root.lastError = ""
    root.measuringId = id
    root.measuringInstrumentId = id
    measureOneProc.running = true
  }

  function chooseScript() {
    if (root.anyBusy) return
    root.pickingScript = true
    root.scriptStatus = ""
    pickerProc.running = true
  }

  function handleScriptTap() {
    if (root.anyBusy) return
    if (root.hasScript) root.runScript()
    else root.chooseScript()
  }

  function loadScript(path) {
    var picked = String(path || "").trim()
    if (!picked) return
    root.persistScriptPath(picked)
    root.scriptStatus = "Loaded " + Model.scriptName(picked)
  }

  // Mirror the choice locally and write it back to shell.json. Picking a
  // script should survive a shell restart, matching the clock widget's
  // format cycling.
  function persistScriptPath(path) {
    if (root.hostWidget && typeof root.hostWidget.setScriptPath === "function") {
      root.hostWidget.setScriptPath(path)
      return
    }

    var entry = { id: root.moduleName }
    for (var key in root.settings)
      if (key !== "id") entry[key] = root.settings[key]
    entry.scriptPath = path
    root.settings = entry
    if (root.bar && root.bar.shell && typeof root.bar.shell.updateEntryInline === "function")
      root.bar.shell.updateEntryInline(root.moduleName, entry)
  }

  Process {
    id: measureProc
    command: Model.measureCommand(root.binary, root.workspace, root.measureCommand)
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.measuring = false
        var parsed = Model.parseReport(text)
        if (parsed) {
          root.report = parsed
          root.lastError = ""
        } else {
          root.lastError = Model.firstLine(text) || "measure failed"
        }
      }
    }
    onExited: function(code) {
      if (code !== 0 && root.measuring) {
        root.measuring = false
        if (!root.lastError) root.lastError = root.binary + " exited " + code
      }
    }
  }

  Process {
    id: measureOneProc
    command: Model.instrumentMeasureCommand(root.binary, root.workspace, root.measuringInstrumentId)
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.measuringId = ""
        var fresh = Model.parseReport(text)
        if (fresh) root.lastError = ""
        var merged = Model.mergeReport(root.report, fresh)
        if (merged !== root.report) root.report = merged
      }
    }
    stderr: StdioCollector {
      id: measureOneStderr
      waitForEnd: true
    }
    onExited: function(code) {
      root.measuringId = ""
      root.measuringInstrumentId = ""
      if (code !== 0) {
        root.lastError = Model.firstLine(measureOneStderr.text)
          || (root.binary + " measure exited " + code)
      }
    }
  }

  Process {
    id: removeProc
    command: Model.removeCommand(root.binary, root.workspace, root.removingId)
    stdout: StdioCollector {
      waitForEnd: true
    }
    stderr: StdioCollector {
      id: removeStderr
      waitForEnd: true
    }
    onExited: function(code) {
      root.removingId = ""
      if (code === 0) {
        root.removeStatus = "Removed."
        root.measure()
      } else {
        root.removeStatus = Model.firstLine(removeStderr.text)
          || (root.binary + " workspace remove exited " + code)
      }
    }
  }

  Process {
    id: editProc
    command: Model.editCommand(root.binary, root.workspace, root.editingId, root.editOptions)
    stdout: StdioCollector {
      waitForEnd: true
    }
    stderr: StdioCollector {
      id: editStderr
      waitForEnd: true
    }
    onExited: function(code) {
      root.applyingEdit = false
      if (code === 0) {
        root.editStatus = "Saved."
        root.editingId = ""
        root.editingLabel = ""
        root.measure()
      } else {
        root.editStatus = Model.firstLine(editStderr.text)
          || (root.binary + " workspace edit exited " + code)
      }
    }
  }

  Process {
    id: addProc
    command: Model.addCommand(root.binary, root.workspace, root.addingInstrument)
    stdout: StdioCollector {
      waitForEnd: true
    }
    stderr: StdioCollector {
      id: addStderr
      waitForEnd: true
    }
    onExited: function(code) {
      root.addingAddress = ""
      root.addingInstrument = null
      if (code === 0) {
        root.addStatus = "Added to the workspace."
        root.measure()
      } else {
        root.addStatus = Model.firstLine(addStderr.text)
          || (root.binary + " workspace add exited " + code)
      }
    }
  }

  Process {
    id: autoscaleProc
    command: Model.autoscaleCommand(root.binary, root.workspace)
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.autoscaling = false
        var parsed = Model.parseReport(text)
        if (parsed) {
          root.autoscaleStatus = Model.autoscaleSummary(parsed)
        } else {
          root.autoscaleStatus = Model.firstLine(text) || "autoset failed"
        }
      }
    }
    onExited: function(code) {
      if (code !== 0 && root.autoscaling) {
        root.autoscaling = false
        if (!root.autoscaleStatus) root.autoscaleStatus = root.binary + " exited " + code
      }
    }
  }

  Process {
    id: discoveryProc
    command: Model.discoverCommand(root.binary)
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.detecting = false
        var parsed = Model.parseDiscovery(text)
        if (parsed) {
          root.discovery = parsed
          root.discoveryError = ""
        } else {
          root.discoveryError = Model.firstLine(text) || "detection failed"
        }
      }
    }
    stderr: StdioCollector {
      id: discoveryStderr
      waitForEnd: true
    }
    onExited: function(code) {
      if (code !== 0 && root.detecting) {
        root.detecting = false
        if (!root.discoveryError)
          root.discoveryError = Model.firstLine(discoveryStderr.text)
            || (root.binary + " discover exited " + code)
      }
    }
  }

  Process {
    id: scriptProc
    command: Model.scriptCommand(root.binary, root.scriptPath)
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.runningScript = false
        if (text.trim() !== "") root.scriptStatus = Model.firstLine(text)
      }
    }
    stderr: StdioCollector {
      id: scriptStderr
      waitForEnd: true
    }
    onExited: function(code) {
      root.runningScript = false
      if (code === 0) {
        if (root.scriptStatus === "") root.scriptStatus = "done"
      } else {
        // The Python traceback goes to stderr; show its first line instead of
        // only the exit code.
        root.scriptStatus = Model.firstLine(scriptStderr.text)
          || ("script exited " + code)
      }
    }
  }

  Process {
    id: pickerProc
    command: Model.filePickerCommand()
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.pickingScript = false
        var picked = String(text || "").trim()
        if (picked) root.loadScript(picked)
      }
    }
    onExited: function(code) {
      root.pickingScript = false
      // zenity exits 1 when the dialog is dismissed; that is not an error.
      if (code !== 0 && code !== 1)
        root.scriptStatus = "file picker exited " + code
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: root.anchorItem
    owner: root.barIdentity
    bar: root.bar
    open: root.opened
    centerOnBar: true
    focusTarget: keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(460))
    contentHeight: panel.fittedContentHeight(contentColumn.implicitHeight)

    PanelKeyCatcher {
      id: keyCatcher
      anchors.fill: parent
      onCloseRequested: root.close()
      onReturnRequested: root.trigger()
      onTabRequested: function(direction) { root.switchPanel(direction) }

      Flickable {
        id: scroll
        anchors.fill: parent
        contentWidth: width
        contentHeight: contentColumn.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        interactive: contentHeight > height

        Column {
          id: contentColumn
          width: scroll.width
          spacing: Style.space(14)

          // ---- Hero: title, workspace, count, error.
          Item {
            width: parent.width
            height: heroColumn.implicitHeight + Style.space(8)

            Column {
              id: heroColumn
              anchors.left: parent.left
              anchors.leftMargin: Style.space(16)
              anchors.right: parent.right
              anchors.rightMargin: Style.space(16)
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(3)

              Row {
                width: parent.width

                Text {
                  id: heroTitle
                  text: "OMARIGLOL"
                  color: root.contentForeground
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.title
                  font.bold: true
                  font.letterSpacing: 1
                }

                Item {
                  width: Math.max(0, parent.width - heroTitle.width - heroCount.width)
                  height: 1
                }

                Text {
                  id: heroCount
                  text: root.results.length + " IN WORKSPACE"
                  color: Qt.darker(root.contentForeground, 1.6)
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.caption
                  font.letterSpacing: 1
                }
              }

              Text {
                text: root.workspaceLabel
                color: Qt.darker(root.contentForeground, 1.4)
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.bodySmall
                font.letterSpacing: 1
              }

              Text {
                visible: root.lastError !== ""
                width: parent.width
                text: root.lastError
                color: Commons.Color.urgent
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.bodySmall
                wrapMode: Text.WordWrap
              }
            }
          }

          // ---- Actions: trigger (measure / run script) and network detection.
          Row {
            id: actionRow
            width: parent.width - Style.space(32)
            anchors.horizontalCenter: parent.horizontalCenter
            spacing: Style.space(8)

            Rectangle {
              id: triggerButton
              width: Math.max(0, parent.width - autosetButton.width - detectButton.width - parent.spacing * 2)
              height: Style.space(40)
              radius: Style.cornerRadius
              color: triggerMouse.containsMouse && !root.anyBusy
                ? Style.hoverFillFor(root.contentForeground, Commons.Color.accent)
                : Qt.rgba(root.contentForeground.r, root.contentForeground.g, root.contentForeground.b, 0.08)
              border.width: Style.spacing.hairline
              border.color: Style.normalBorderFor(root.contentForeground, Commons.Color.accent)

              Text {
                anchors.centerIn: parent
                text: root.measuring
                  ? "MEASURING\u2026"
                  : (root.runningScript ? "RUNNING\u2026" : root.triggerLabel)
                color: root.anyBusy
                  ? Qt.darker(root.contentForeground, 1.6)
                  : root.contentForeground
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.body
                font.bold: true
                font.letterSpacing: 1
              }

              MouseArea {
                id: triggerMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
                enabled: !root.anyBusy
                onClicked: root.trigger()
              }
            }

            Rectangle {
              id: autosetButton
              width: autosetText.implicitWidth + Style.space(26)
              height: triggerButton.height
              radius: Style.cornerRadius
              color: autosetMouse.containsMouse && !root.anyBusy
                ? Style.hoverFillFor(root.contentForeground, Commons.Color.accent)
                : "transparent"
              border.width: Style.spacing.hairline
              border.color: root.autoscaling
                ? Style.normalBorderFor(root.contentForeground, Commons.Color.accent)
                : Qt.rgba(root.contentForeground.r, root.contentForeground.g, root.contentForeground.b, 0.22)

              Text {
                id: autosetText
                anchors.centerIn: parent
                text: root.autoscaling ? "AUTOSET\u2026" : "AUTOSET"
                color: root.autoscaling
                  ? Qt.darker(root.contentForeground, 1.5)
                  : root.contentForeground
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.bodySmall
                font.bold: true
                font.letterSpacing: 1
              }

              MouseArea {
                id: autosetMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
                enabled: !root.anyBusy
                onClicked: root.autoscale()
              }
            }

            Rectangle {
              id: detectButton
              width: detectText.implicitWidth + Style.space(26)
              height: triggerButton.height
              radius: Style.cornerRadius
              color: detectMouse.containsMouse && !root.anyBusy
                ? Style.hoverFillFor(root.contentForeground, Commons.Color.accent)
                : "transparent"
              border.width: Style.spacing.hairline
              border.color: root.discovery
                ? Style.normalBorderFor(root.contentForeground, Commons.Color.accent)
                : Qt.rgba(root.contentForeground.r, root.contentForeground.g, root.contentForeground.b, 0.22)

              Text {
                id: detectText
                anchors.centerIn: parent
                text: root.detectLabel
                color: root.detecting
                  ? Qt.darker(root.contentForeground, 1.5)
                  : root.contentForeground
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.bodySmall
                font.bold: true
                font.letterSpacing: 1
              }

              MouseArea {
                id: detectMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
                enabled: !root.anyBusy
                onClicked: root.detect()
              }
            }
          }

          Text {
            visible: root.autoscaleStatus !== ""
            width: parent.width - Style.space(32)
            anchors.horizontalCenter: parent.horizontalCenter
            text: root.autoscaleStatus
            color: Qt.darker(root.contentForeground, 1.4)
            font.family: root.contentFontFamily
            font.pixelSize: Style.font.caption
            horizontalAlignment: Text.AlignHCenter
            wrapMode: Text.WordWrap
          }

          // ---- Workspace instrument list.
          Column {
            width: parent.width
            spacing: Style.space(2)

            PanelSectionHeader {
              leftPadding: Style.space(16)
              rightPadding: Style.space(16)
              width: parent.width
              text: "INSTRUMENTS"
              foreground: root.contentForeground
              fontFamily: root.contentFontFamily
            }

            Text {
              visible: root.results.length === 0
              leftPadding: Style.space(16)
              rightPadding: Style.space(16)
              width: parent.width
              text: root.measuring
                ? "Measuring\u2026"
                : "No instruments in the workspace. Try Detect above."
              color: Qt.darker(root.contentForeground, 1.5)
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.bodySmall
              font.italic: true
              wrapMode: Text.WordWrap
            }

            Text {
              visible: root.removeStatus !== ""
              leftPadding: Style.space(16)
              rightPadding: Style.space(16)
              width: parent.width
              text: root.removeStatus
              color: Qt.darker(root.contentForeground, 1.5)
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }

            Text {
              visible: root.editStatus !== ""
              leftPadding: Style.space(16)
              rightPadding: Style.space(16)
              width: parent.width
              text: root.editStatus
              color: Qt.darker(root.contentForeground, 1.5)
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }

            Repeater {
              model: root.results

              Item {
                required property var modelData
                width: parent.width
                height: Math.max(labelColumn.implicitHeight, Style.space(28)) + Style.space(8)

                Text {
                  id: glyph
                  anchors.left: parent.left
                  anchors.leftMargin: Style.space(16)
                  anchors.verticalCenter: parent.verticalCenter
                  text: Model.instrumentGlyph(modelData.instrument_type)
                  color: modelData.error ? Commons.Color.urgent : root.contentForeground
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.body
                }

                // Status cluster: dot + word + reading, all right-aligned as a
                // unit against the row's right edge. The dot's meaning is
                // duplicated by the word beside it (DESIGN.md §2: never
                // colour-only). An errored reading keeps the urgent tint on
                // the value itself, as the spec's "value or ! error" calls for,
                // now backed up by the dot rather than carried alone.
                Item {
                  id: rowStatus
                  anchors.right: parent.right
                  anchors.rightMargin: Style.space(72)
                  anchors.verticalCenter: parent.verticalCenter
                  width: statusValue.width + statusWordText.width + statusDot.width + Style.space(18)
                  height: Style.space(22)

                  Text {
                    id: statusValue
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    width: Style.space(96)
                    horizontalAlignment: Text.AlignRight
                    elide: Text.ElideRight
                    text: Model.resultValue(modelData)
                    color: modelData.error ? Commons.Color.urgent : root.contentForeground
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.body
                  }

                  Text {
                    id: statusWordText
                    anchors.right: statusValue.left
                    anchors.rightMargin: Style.space(8)
                    anchors.verticalCenter: parent.verticalCenter
                    text: root.statusWord(modelData)
                    color: Qt.darker(root.statusColor(modelData), 1.3)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                    font.bold: true
                    font.letterSpacing: 1
                  }

                  Rectangle {
                    id: statusDot
                    anchors.right: statusWordText.left
                    anchors.rightMargin: Style.space(8)
                    anchors.verticalCenter: parent.verticalCenter
                    width: Style.space(8)
                    height: Style.space(8)
                    radius: width / 2
                    color: root.statusColor(modelData)
                    border.width: Style.spacing.hairline
                    border.color: root.statusFill(modelData)
                  }
                }

                // Measure just this instrument. The session lasts for this
                // command only, so this is an action, not a connection toggle.
                Text {
                  id: measureGlyph
                  anchors.right: parent.right
                  anchors.rightMargin: Style.space(40)
                  anchors.verticalCenter: parent.verticalCenter
                  text: root.measuringId === String(modelData.instrument_id)
                    ? "\u2026"
                    : "\u25B7"
                  color: measureMouse.containsMouse && !root.anyBusy
                    ? Commons.Color.accent
                    : Qt.darker(root.contentForeground, 1.7)
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.body
                }

                MouseArea {
                  id: measureMouse
                  anchors.fill: measureGlyph
                  hoverEnabled: true
                  cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
                  enabled: !root.anyBusy
                  onClicked: root.measureInstrument(modelData.instrument_id)
                }

                // Remove this instrument from the workspace. The first tap
                // arms the removal (the glyph turns into a check); the second
                // one confirms it. Small and right-aligned so it never
                // competes with the reading.
                Text {
                  id: removeGlyph
                  anchors.right: parent.right
                  anchors.rightMargin: Style.space(16)
                  anchors.verticalCenter: parent.verticalCenter
                  text: root.pendingRemoveId === String(modelData.instrument_id)
                    ? "\u2713"
                    : "\u00D7"
                  color: (removeMouse.containsMouse
                    || root.pendingRemoveId === String(modelData.instrument_id))
                    && !root.anyBusy
                    ? Commons.Color.urgent
                    : Qt.darker(root.contentForeground, 1.7)
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.body
                }

                MouseArea {
                  id: removeMouse
                  anchors.fill: removeGlyph
                  hoverEnabled: true
                  cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
                  enabled: !root.anyBusy
                  onClicked: root.requestRemove(modelData.instrument_id)
                }

                Column {
                  id: labelColumn
                  anchors.left: glyph.right
                  anchors.leftMargin: Style.space(10)
                  anchors.right: rowStatus.left
                  anchors.rightMargin: Style.space(10)
                  anchors.verticalCenter: parent.verticalCenter
                  spacing: Style.space(1)

                  Text {
                    width: parent.width
                    text: modelData.label
                    color: editMouse.containsMouse && !root.anyBusy
                      ? Commons.Color.accent
                      : root.contentForeground
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.body
                    elide: Text.ElideRight

                    MouseArea {
                      id: editMouse
                      anchors.fill: parent
                      hoverEnabled: true
                      cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
                      enabled: !root.anyBusy
                      onClicked: root.openEditor(modelData)
                    }
                  }

                  Text {
                    width: parent.width
                    text: modelData.instrument_type + " \u00B7 " + modelData.command + "  \u2699"
                    color: Qt.darker(root.contentForeground, 1.5)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                    elide: Text.ElideRight
                  }
                }
              }
            }

            // Inline configuration editor: tap an instrument's label to open.
            Rectangle {
              visible: root.editingId !== ""
              width: parent.width - Style.space(32)
              anchors.horizontalCenter: parent.horizontalCenter
              height: editorColumn.implicitHeight + Style.space(20)
              radius: Style.cornerRadius
              color: Qt.rgba(root.contentForeground.r, root.contentForeground.g, root.contentForeground.b, 0.04)
              border.width: Style.spacing.hairline
              border.color: Qt.rgba(root.contentForeground.r, root.contentForeground.g, root.contentForeground.b, 0.18)

              Column {
                id: editorColumn
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.leftMargin: Style.space(10)
                anchors.rightMargin: Style.space(10)
                spacing: Style.space(6)

                Item {
                  width: parent.width
                  height: Math.max(editorTitle.implicitHeight, closeEdit.implicitHeight)

                  Text {
                    id: editorTitle
                    anchors.left: parent.left
                    anchors.verticalCenter: parent.verticalCenter
                    width: parent.width - closeEdit.width - Style.space(10)
                    text: "CONFIGURE " + root.editingLabel
                    color: root.contentForeground
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                    font.bold: true
                    elide: Text.ElideRight
                  }

                  Text {
                    id: closeEdit
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    text: "CLOSE"
                    color: closeEditMouse.containsMouse
                      ? Commons.Color.accent
                      : Qt.darker(root.contentForeground, 1.5)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption

                    MouseArea {
                      id: closeEditMouse
                      anchors.fill: parent
                      hoverEnabled: true
                      cursorShape: Qt.PointingHandCursor
                      onClicked: root.closeEditor()
                    }
                  }
                }

                Row {
                  width: parent.width
                  spacing: Style.space(10)

                  Text {
                    width: Style.space(58)
                    text: "LABEL"
                    color: Qt.darker(root.contentForeground, 1.5)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                  }
                  TextInput {
                    width: parent.width - Style.space(58) - Style.space(10)
                    text: root.editingLabel
                    color: root.contentForeground
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                    selectByMouse: true
                    placeholderText: "instrument label"
                    placeholderTextColor: Qt.darker(root.contentForeground, 1.8)
                    onAccepted: root.applyEdit({ label: text })
                  }
                }

                Row {
                  spacing: Style.space(10)

                  Text {
                    width: Style.space(58)
                    text: "TIMEOUT"
                    color: Qt.darker(root.contentForeground, 1.5)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                  }
                  EditorChip {
                    label: "1s"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ timeout: 1 })
                  }
                  EditorChip {
                    label: "3s"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ timeout: 3 })
                  }
                  EditorChip {
                    label: "10s"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ timeout: 10 })
                  }
                  EditorChip {
                    label: "30s"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ timeout: 30 })
                  }
                  TextInput {
                    width: Style.space(44)
                    color: root.contentForeground
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                    selectByMouse: true
                    placeholderText: "s \u21B5"
                    placeholderTextColor: Qt.darker(root.contentForeground, 1.8)
                    onAccepted: root.applyTimeout(text)
                  }
                }

                Row {
                  visible: !root.editingUsb
                  spacing: Style.space(10)

                  Text {
                    width: Style.space(58)
                    text: "PORT"
                    color: Qt.darker(root.contentForeground, 1.5)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                  }
                  EditorChip {
                    label: "default"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ port: null })
                  }
                  EditorChip {
                    label: "1024"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ port: 1024 })
                  }
                  EditorChip {
                    label: "5025"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ port: 5025 })
                  }
                  TextInput {
                    width: Style.space(56)
                    color: root.contentForeground
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                    selectByMouse: true
                    placeholderText: "port \u21B5"
                    placeholderTextColor: Qt.darker(root.contentForeground, 1.8)
                    onAccepted: root.applyPort(text)
                  }
                }

                Row {
                  spacing: Style.space(10)

                  Text {
                    width: Style.space(58)
                    text: "LINK"
                    color: Qt.darker(root.contentForeground, 1.5)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                  }
                  EditorChip {
                    visible: !root.editingUsb
                    label: "VXI-11"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ transport: "vxi11" })
                  }
                  EditorChip {
                    visible: !root.editingUsb
                    label: "raw"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ transport: "raw" })
                  }
                  EditorChip {
                    visible: root.editingUsb
                    label: "USB"
                    baseColor: root.contentForeground
                    baseFont: root.contentFontFamily
                    onTapped: root.applyEdit({ transport: "usb" })
                  }
                }

              }
            }
          }

          // ---- Network detection results.
          Column {
            width: parent.width
            spacing: Style.space(2)
            visible: root.detecting || root.discovery !== null || root.discoveryError !== ""

            Item {
              width: parent.width
              height: Math.max(detectedTitle.implicitHeight, detectedSummary.implicitHeight) + Style.space(4)

              PanelSectionHeader {
                id: detectedTitle
                anchors.left: parent.left
                anchors.leftMargin: Style.space(16)
                text: "DETECTED ON NETWORK"
                foreground: root.contentForeground
                fontFamily: root.contentFontFamily
              }

              Text {
                id: detectedSummary
                anchors.right: parent.right
                anchors.rightMargin: Style.space(16)
                anchors.top: parent.top
                anchors.topMargin: Style.space(2)
                text: root.detecting
                  ? "scanning\u2026"
                  : Model.discoverySummary(root.discovery)
                color: Qt.darker(root.contentForeground, 1.5)
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.caption
              }
            }

            Text {
              visible: root.discoveryError !== ""
              leftPadding: Style.space(16)
              rightPadding: Style.space(16)
              width: parent.width
              text: root.discoveryError
              color: Commons.Color.urgent
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.WordWrap
            }

            Text {
              visible: !root.detecting
                && root.discoveryError === ""
                && root.discovered.length === 0
              leftPadding: Style.space(16)
              rightPadding: Style.space(16)
              width: parent.width
              text: "No instruments detected."
              color: Qt.darker(root.contentForeground, 1.5)
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.bodySmall
              font.italic: true
            }

            Repeater {
              model: root.discovered

              Item {
                required property var modelData
                width: parent.width
                height: Math.max(detectedLabelColumn.implicitHeight, Style.space(28)) + Style.space(8)

                Text {
                  id: detectedGlyph
                  anchors.left: parent.left
                  anchors.leftMargin: Style.space(16)
                  anchors.verticalCenter: parent.verticalCenter
                  text: Model.discoveredGlyph(modelData)
                  color: root.contentForeground
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.body
                }

                Text {
                  id: detectedMethod
                  anchors.right: detectedAdd.left
                  anchors.rightMargin: Style.space(10)
                  anchors.verticalCenter: parent.verticalCenter
                  width: Style.space(64)
                  horizontalAlignment: Text.AlignRight
                  elide: Text.ElideRight
                  text: Model.discoveryMethod(modelData)
                  color: Qt.darker(root.contentForeground, 1.5)
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.caption
                }

                // Detect lists; this is the only path from a scan into the
                // workspace, so nothing is added without a tap.
                Text {
                  id: detectedAdd
                  anchors.right: parent.right
                  anchors.rightMargin: Style.space(16)
                  anchors.verticalCenter: parent.verticalCenter
                  text: root.addingAddress === Model.discoveryAddress(modelData)
                    ? "\u2026"
                    : "+ ADD"
                  color: addMouse.containsMouse && !root.anyBusy
                    ? Commons.Color.accent
                    : root.contentForeground
                  font.family: root.contentFontFamily
                  font.pixelSize: Style.font.caption
                  font.bold: true
                  font.letterSpacing: 0.5

                  MouseArea {
                    id: addMouse
                    anchors.fill: parent
                    anchors.margins: -Style.space(6)
                    hoverEnabled: true
                    cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
                    enabled: !root.anyBusy && Model.discoveryAddress(modelData) !== ""
                    onClicked: root.addDetected(modelData)
                  }
                }

                Column {
                  id: detectedLabelColumn
                  anchors.left: detectedGlyph.right
                  anchors.leftMargin: Style.space(10)
                  anchors.right: detectedMethod.left
                  anchors.rightMargin: Style.space(10)
                  anchors.verticalCenter: parent.verticalCenter
                  spacing: Style.space(1)

                  Text {
                    width: parent.width
                    text: Model.discoveryName(modelData)
                    color: root.contentForeground
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.body
                    elide: Text.ElideRight
                  }

                  Text {
                    width: parent.width
                    text: Model.discoveryMeta(modelData)
                    color: Qt.darker(root.contentForeground, 1.5)
                    font.family: root.contentFontFamily
                    font.pixelSize: Style.font.caption
                    elide: Text.ElideRight
                  }
                }
              }
            }

            Text {
              visible: root.addStatus !== ""
              leftPadding: Style.space(16)
              rightPadding: Style.space(16)
              width: parent.width
              text: root.addStatus
              color: Qt.darker(root.contentForeground, 1.3)
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.WordWrap
            }
          }

          // ---- Script card: choose when empty, run when loaded, change always.
          Rectangle {
            id: scriptButton
            width: parent.width - Style.space(32)
            anchors.horizontalCenter: parent.horizontalCenter
            height: Style.space(52)
            radius: Style.cornerRadius
            color: (scriptMouse.containsMouse || changeMouse.containsMouse) && !root.anyBusy
              ? Style.hoverFillFor(root.contentForeground, Commons.Color.accent)
              : "transparent"
            border.width: Style.spacing.hairline
            border.color: root.hasScript
              ? Style.normalBorderFor(root.contentForeground, Commons.Color.accent)
              : Qt.rgba(root.contentForeground.r, root.contentForeground.g, root.contentForeground.b, 0.15)

            MouseArea {
              id: scriptMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
              enabled: !root.anyBusy
              onClicked: root.handleScriptTap()
            }

            Text {
              id: scriptGlyph
              anchors.left: parent.left
              anchors.leftMargin: Style.space(14)
              anchors.verticalCenter: parent.verticalCenter
              text: "PY"
              color: root.hasScript
                ? Commons.Color.accent
                : Qt.darker(root.contentForeground, 1.8)
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.bodySmall
              font.bold: true
              font.letterSpacing: 1
            }

            Column {
              anchors.left: scriptGlyph.right
              anchors.leftMargin: Style.space(10)
              anchors.right: changeText.left
              anchors.rightMargin: Style.space(12)
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(2)

              Text {
                width: parent.width
                text: root.scriptCardTitle
                color: root.hasScript
                  ? root.contentForeground
                  : Qt.darker(root.contentForeground, 1.4)
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.bodySmall
                font.bold: true
                font.letterSpacing: 1
              }

              Text {
                width: parent.width
                text: root.scriptCardDetail
                color: Qt.darker(root.contentForeground, 1.6)
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.caption
                elide: Text.ElideRight
              }
            }

            Text {
              id: changeText
              anchors.right: parent.right
              anchors.rightMargin: Style.space(14)
              anchors.verticalCenter: parent.verticalCenter
              text: root.hasScript ? "CHANGE" : "BROWSE"
              color: changeMouse.containsMouse && !root.anyBusy
                ? Commons.Color.accent
                : Qt.darker(root.contentForeground, 1.5)
              font.family: root.contentFontFamily
              font.pixelSize: Style.font.caption
              font.bold: true
              font.letterSpacing: 1
            }

            MouseArea {
              id: changeMouse
              anchors.fill: changeText
              hoverEnabled: true
              cursorShape: root.anyBusy ? Qt.ArrowCursor : Qt.PointingHandCursor
              enabled: !root.anyBusy
              onClicked: root.chooseScript()
            }
          }

          Text {
            visible: root.scriptStatus !== ""
            width: parent.width - Style.space(32)
            anchors.horizontalCenter: parent.horizontalCenter
            text: root.scriptStatus
            color: Qt.darker(root.contentForeground, 1.5)
            font.family: root.contentFontFamily
            font.pixelSize: Style.font.caption
            elide: Text.ElideRight
          }

          // ---- Footer: measurement summary.
          Item {
            width: parent.width
            height: footerColumn.implicitHeight + Style.space(8)

            Column {
              id: footerColumn
              anchors.left: parent.left
              anchors.leftMargin: Style.space(16)
              anchors.right: parent.right
              anchors.rightMargin: Style.space(16)
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(2)

              Text {
                visible: root.report !== null
                text: Model.summarize(root.report)
                color: Qt.darker(root.contentForeground, 1.5)
                font.family: root.contentFontFamily
                font.pixelSize: Style.font.caption
              }
            }
          }
        }
      }
    }
  }

  // A small tappable chip used by the inline instrument editor.
  component EditorChip: Text {
    id: chip
    property string label: ""
    property color baseColor: Commons.Color.foreground
    property string baseFont: ""
    signal tapped()

    text: chip.label
    color: chipMouse.containsMouse ? Commons.Color.accent : Qt.darker(chip.baseColor, 1.35)
    font.family: chip.baseFont
    font.pixelSize: Style.font.caption
    font.bold: chipMouse.containsMouse

    MouseArea {
      id: chipMouse
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: chip.tapped()
    }
  }
}
