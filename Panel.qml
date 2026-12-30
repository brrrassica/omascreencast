pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

// omascreencast — bar widget entry point and popup host.
//
// M1: lists every connected display (physical + virtual) and the discovered
// Chromecast devices, with a manual-IP fallback and a dependency `doctor`
// report. Cast controls land in M2/M3 and the arranger canvas in M4.
//
// The shared state lives in the `service` singleton, injected by the shell
// (shell.qml: `if ("service" in item) item.service = ...`), so discovery keeps
// running while the popup is closed.
Panel {
  id: root
  moduleName: "tech.alatcerdas.omascreencast"
  ipcTarget: "tech.alatcerdas.omascreencast"
  manageIpc: false

  // The shared service singleton. The shell injects `service` only into
  // panel/overlay/menu plugins; a bar widget is handed a bar facade instead,
  // so resolve it through `bar.shell` (scoped to this plugin's own id). It is
  // a plain property refreshed by resolveService() because serviceFor() is a
  // function, not a bindable property.
  property var service: null

  function resolveService() {
    if (service) return
    if (!bar || !bar.shell) return
    var resolved = bar.shell.serviceFor("tech.alatcerdas.omascreencast")
    if (resolved) service = resolved
  }

  onBarChanged: resolveService()

  // The service entry can still be loading when the bar builds this widget.
  Timer {
    interval: 500
    repeat: true
    running: root.service === null && root.bar !== null
    onTriggered: root.resolveService()
  }

  // Read from this widget's inline shell.json entry (see Ui/BarWidget.setting).
  readonly property string codec: setting("codec", "auto")
  readonly property string resolution: setting("resolution", "1920x1080@60")
  readonly property int fps: setting("fps", 30)
  readonly property int bitrateMbps: setting("bitrateMbps", 6)
  readonly property string audio: setting("audio", "Off")
  readonly property string language: setting("language", "auto")
  readonly property string deviceNickname: setting("deviceNickname", "")
  readonly property bool autoReconnect: setting("autoReconnect", false) === true
  readonly property string dropPolicy: setting("dropPolicy", "keep")
  // M4-T6 migration: a pre-0.2.0 install has no transport key, so infer it
  // from the stored Chromecast settings instead of blindly taking the default.
  readonly property string transport: Model.migrateSettings(root.settings || {}).transport
  readonly property string uiLanguage: language === "auto" ? "en" : language

  // Tunables handed to session.py create (M3).
  function connectOptions() {
    // The popup instance receives no inline entry (settings === {}) and its
    // defaults would silently override the user's saved cast settings, so
    // borrow the service singleton's live copy instead.
    if (root.service && Object.keys(root.settings || {}).length === 0
        && typeof root.service.connectOptions === "function")
      return root.service.connectOptions()
    return {
      res: root.resolution,
      fps: root.fps,
      bitrate: String(root.bitrateMbps) + "M",
      codec: root.codec
    }
  }

  // --- settings (M5) -----------------------------------------------------
  function currentSettings() {
    // Derive from the raw inline entry, not the bound convenience properties:
    // inside a settings-change handler those have not re-evaluated yet.
    var v = Model.migrateSettings(root.settings || {})
    return {
      codec: String(v.codec || "auto"),
      resolution: String(v.resolution || "1920x1080@60"),
      fps: Number(v.fps || 30),
      bitrateMbps: Number(v.bitrateMbps || 6),
      audio: String(v.audio || "Off"),
      language: String(v.language || "auto"),
      deviceNickname: String(v.deviceNickname || ""),
      autoReconnect: v.autoReconnect === true,
      dropPolicy: String(v.dropPolicy || "keep"),
      transport: String(v.transport || "gamestream")
    }
  }

  function applySettingsToService() {
    // Only an instance that actually received the inline entry may push
    // settings: the popup instance has the service but sees {}, and sending
    // its defaults would clobber the real values.
    if (!root.service || Object.keys(root.settings || {}).length === 0) return
    root.service.applySettings(root.currentSettings())
  }

  // The transport is persisted like any other setting, and the service is told
  // immediately so its daemon socket connects without waiting for a reload.
  function selectTransport(value) {
    root.persistSettings({ transport: String(value) })
    if (root.service) root.service.gsSetTransport(String(value))
  }

  // Applied locally first so the panel redraws on the click itself; the
  // shell.json write comes back as the same value (same pattern as the
  // first-party clock panel).
  // The first persist of a popup instance can outpace the service's
  // shell.json read: persisting then would write a lossy entry
  // ({id, <one key>}) and wipe the tuned settings. The values wait here
  // (merged with later changes) for up to three short retries before
  // falling through to the fresh-install path.
  // The values waiting for the settings to resolve, and how many short
  // retries the deferral has already spent (see persistSettings).
  property var pendingPersist: null
  property int persistRetries: 0

  Timer {
    id: persistRetry
    interval: 250
    repeat: false
    onTriggered: {
      var values = root.pendingPersist
      root.pendingPersist = null
      if (values !== null) root.persistSettings(values)
    }
  }

  function persistSettings(values) {
    // Merge into the newest known entry, not this instance's copy: settings are
    // delivered asynchronously and a popup instance may still see {}. The
    // service singleton watches shell.json, so it holds the authoritative one.
    var base = root.settings || {}
    if (root.service && root.service.latestEntry
        && Object.keys(root.service.latestEntry).length > 0)
      base = root.service.latestEntry
    // Both copies empty means the settings have not resolved yet — the
    // service singleton's latestEntry is still loading, or the service
    // itself has not resolved during the popup's resolve-poll window: wait
    // briefly instead of writing the partial entry (a write from the empty
    // fresh-install path would wipe every other tuned key). The values
    // merge into whatever is already waiting, so two rapid changes during
    // the deferral both land: the retry writes the newest value of every
    // key, not just the last change. Bounded at three short retries; past
    // that the entry is still empty, this is a fresh install, and the
    // fallthrough below is correct — never an unbounded loop.
    if (Object.keys(base).length === 0 && root.persistRetries < 3) {
      root.pendingPersist = Object.assign({}, root.pendingPersist || {}, values)
      root.persistRetries = root.persistRetries + 1
      persistRetry.restart()
      return
    }
    root.persistRetries = 0
    var entry = { id: root.moduleName }
    for (var existing in base) {
      if (existing !== "id"
          && Object.prototype.hasOwnProperty.call(base, existing))
        entry[existing] = base[existing]
    }
    for (var key in values) {
      if (Object.prototype.hasOwnProperty.call(values, key)) entry[key] = values[key]
    }
    root.settings = entry
    if (root.service) root.service.latestEntry = entry
    if (root.bar && root.bar.shell
        && typeof root.bar.shell.updateEntryInline === "function")
      root.bar.shell.updateEntryInline(root.moduleName, entry)
    applySettingsToService()
  }

  // Only the bar-widget instance receives the inline entry; the popup
  // instance sees {} and must not clobber the real settings with defaults.
  Component.onCompleted: {
    resolveService()
    applySettingsToService()
  }

  // The shell delivers the widget's inline settings asynchronously, so the
  // initial Component.onCompleted often sees {}. Re-apply whenever they
  // arrive; otherwise the service keeps the manifest defaults forever.
  onSettingsChanged: {
    var raw = root.settings || {}
    if (Object.keys(raw).length === 0) return
    var values = Model.migrateSettings(raw)
    // Persist the inferred transport once (M4-T6), but only once the entry is
    // non-empty: a fresh install needs no migration.
    if (raw.transport === undefined && Object.keys(raw).length > 0)
      root.persistSettings({ transport: values.transport })
    // Feed the raw values straight to the service: the settings-derived
    // properties have not re-evaluated yet inside this handler.
    if (root.service) root.service.applySettings(values)
  }

  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family
  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground

  // Explicitly typed aliases keep qmllint static: qs.Commons declares
  // Style.spacing/font as QtObject, so member access on them is untyped.
  // fontToken()/fontPx() honour theme overrides exactly like Style.font.*.
  readonly property int captionSize: Style.fontToken("caption", Style.fontPx(0.833))
  readonly property int titleSize: Style.fontToken("title", Style.fontPx(1.167))
  readonly property int bodySize: Style.fontToken("body", Style.fontPx(1.0))

  // --- state mirrored from the service (guarded for a missing service) ---
  readonly property var monitors: service ? service.monitors : []
  readonly property var devices: service ? service.devices : []
  readonly property bool discovering: service ? service.discovering : false
  readonly property var doctor: service ? service.doctor : ({})
  readonly property bool doctorReady: service ? service.doctorReady === true : false
  readonly property string lastError: service ? service.lastError : ""
  readonly property bool depsOk: doctor.ok === true
  readonly property var activeSession: service ? service.activeSession : null
  // The session the service reports on the bar: the legacy engine's, or the
  // daemon's HEADLESS output under GameStream.
  readonly property var barSession: service ? service.barSession : null
  readonly property var sessionOrphans: service ? service.sessionOrphans : []
  readonly property bool sessionBusy: service ? service.sessionBusy : false
  readonly property bool sessionActive: activeSession !== null
    && String(activeSession.phase || "") !== "stopped"
  readonly property bool disconnected: activeSession !== null
    && String(activeSession.phase || "") === "disconnected"
  readonly property bool trialActive: service ? service.trialActive : false
  readonly property int trialRemaining: service ? service.trialRemainingSeconds : 0
  readonly property var displayRules: service ? service.displayRules : []
  readonly property string displayError: service ? service.displayError : ""
  readonly property bool displayBusy: service ? service.displayBusy : false
  readonly property bool provisioning: service ? service.provisioning : false
  // The last provision attempt failed: the DOCTOR section says so instead
  // of re-offering the same "press Set up" prompt.
  readonly property bool provisionFailed: service ? service.provisionFailed : false
  // --- GameStream host state (0.2.0 transport) ---------------------------
  readonly property bool gsDaemonConnected: service ? service.gsDaemonConnected : false
  readonly property bool gsIdentifyActive: service ? service.identifyActive : false
  readonly property var gsPairingRequests: service ? service.gsPairingRequests : []
  readonly property var gsPairedClients: service ? service.gsPairedClients : []
  readonly property var gsDoctorChecks: service ? service.gsDoctorChecks : []
  readonly property bool gsDoctorOk: service ? service.gsDoctorOk : false
  // Pairings approved but not yet completed: the row's Approve button waits.
  readonly property var gsApprovedIds: service ? service.gsApprovedIds : ({})
  // Last rejected pairing, so the row's typed PIN is cleared on a failure.
  readonly property var gsPairingFailure: service ? service.gsPairingFailure : null
  readonly property string gsPhase: service ? service.gsPhase : ""
  readonly property string gsSession: service ? service.gsSession : ""
  readonly property string gsDetail: service ? service.gsDetail : ""
  readonly property string gsNotice: service ? service.gsNotice : ""
  property var gsPins: ({})
  // Which GameStream PIN field currently owns the keyboard. The field lives
  // in a repeater delegate, so its id is scoped there and the focus state is
  // relayed here for the key-catcher's blocked gate and the autofocus guard.
  property string gsPinFocusedId: ""
  // A rejected pairing clears that row's stored PIN, so a retry (or a new
  // request that reuses the id) never pre-fills the rejected digits.
  onGsPairingFailureChanged: {
    if (!gsPairingFailure) return
    var id = String(gsPairingFailure.id || "")
    if (id === "") return
    var copy = {}
    for (var key in root.gsPins) {
      if (Object.prototype.hasOwnProperty.call(root.gsPins, key) && key !== id)
        copy[key] = root.gsPins[key]
    }
    root.gsPins = copy
  }
  onGsPairingRequestsChanged: {
    // Defensive: if the refreshed list no longer contains the focused
    // request, drop the stale keyboard lock (destruction may not have
    // cleared it).
    if (root.gsPinFocusedId === "") return
    for (var i = 0; i < gsPairingRequests.length; ++i) {
      if (String(gsPairingRequests[i].id) === root.gsPinFocusedId) return
    }
    root.gsPinFocusedId = ""
  }
  readonly property var overlappingPairs: Model.overlappingDisplays(monitors)
  readonly property string barState: service
    ? service.barState
    : Model.barState({ lastError: lastError, activeSession: activeSession,
                       sessionBusy: sessionBusy, discovering: discovering })
  readonly property int castElapsedSeconds: service ? service.castElapsedSeconds : 0
  readonly property string activeTarget: service && service.activeTarget !== ""
    ? service.activeTarget
    : Model.sessionTargetLabel(activeSession, devices)

  readonly property string stateIcon: {
    if (barState === "error") return "󰅚"
    if (barState === "casting") return "󰐊"
    if (barState === "connecting") return "󰒍"
    if (barState === "discovering") return "󰑐"
    if (barState === "disconnected") return "󰤭"
    if (devices.length > 0) return "󰍺"
    return "󰍹"
  }

  readonly property string statusText: {
    if (barState === "error") {
      // e77cc25 maps the daemon's terminal error phase to the error bar
      // without ever setting lastError, so the reason lives in gsDetail.
      // Prefer it, then a translated generic; only the legacy paths write
      // lastError, and they already render it verbatim.
      var reason = lastError !== ""
        ? lastError
        : (gsDetail !== "" ? gsDetail : Model.tr(uiLanguage, "cast_failed"))
      return reason.toUpperCase()
    }
    if (barState === "casting") {
      var target = activeTarget !== "" ? activeTarget : "TV"
      var line = Model.tr(uiLanguage, "casting_to") + " " + target
      if (castElapsedSeconds > 0) line += " · " + Model.formatElapsed(castElapsedSeconds)
      return line.toUpperCase()
    }
    if (barState === "connecting") return Model.tr(uiLanguage, "connecting").toUpperCase()
    if (barState === "discovering") return Model.tr(uiLanguage, "searching").toUpperCase()
    if (barState === "disconnected") return Model.tr(uiLanguage, "disconnected").toUpperCase()
    var parts = []
    parts.push(monitors.length + " " + Model.tr(uiLanguage, "displays"))
    parts.push(devices.length + " " + Model.tr(uiLanguage, "devices"))
    return parts.join(" · ").toUpperCase()
  }

  // Destructive steps ask for confirmation (M5).
  property bool confirmDisconnect: false

  function requestDisconnect(device) {
    if (!root.sessionActive) return
    if (device && !root.isActiveDevice(device)) return
    root.confirmDisconnect = true
  }

  function confirmDisconnectNow() {
    // A refused stop (busy / no session) must not silently dismiss the prompt.
    if (root.service && !root.service.disconnect()) return
    root.confirmDisconnect = false
  }

  function cancelDisconnect() {
    root.confirmDisconnect = false
  }

  // True when this discovered device is the one the active session casts to.
  function isActiveDevice(device) {
    return Model.sessionMatchesDevice(activeSession, device)
  }

  // --- cursor model (keyboard + mouse share one highlight) ---------------
  // The arranger is pointer-driven; keyboard navigation covers receivers, the
  // pending disconnect confirmation, and the layout-trial Keep/Revert actions.
  readonly property var visibleSections: {
    var sections = []
    if (confirmDisconnect) sections.push("confirm")
    if (trialActive) sections.push("trial")
    if (root.transport === "chromecast") {
      sections.push("devices")
      if (remoteOpen) sections.push("remote")
    }
    return sections
  }

  property string focusSection: "devices"
  property int selectedIndex: 0
  property bool cursorActive: false

  // --- Google TV remote (REMOTE section) ----------------------------------
  // The section opens when the service has a remote target (a DeviceRow's
  // remote button). D-pad/back/home/power go over the Android TV Remote
  // protocol; volume/media keys go through the Cast receiver so they also
  // work for plain Chromecasts.
  // The section opens when the service has a remote target (a DeviceRow's
  // remote button) and the Chromecast transport is selected: the remote
  // drives tv_remote.py and the Cast receiver, neither of which exists on
  // the GameStream transport.
  readonly property bool remoteOpen: root.transport === "chromecast"
    && !!service && service.remoteTargetHost !== ""
  readonly property string remoteTargetHost: service ? service.remoteTargetHost : ""
  readonly property string remoteTargetName: service ? service.remoteTargetName : ""
  readonly property bool pairingCodeNeeded: service ? service.pairingCodeNeeded : false
  readonly property bool pairingActive: service ? service.pairingActive : false
  readonly property string remoteNotice: service ? service.remoteNotice : ""
  readonly property int remoteKeySize: Style.space(40)
  readonly property int remoteKeyGap: Style.space(6)
  readonly property var remoteButtons: [
    { icon: "󰁝", tv: "up" },
    { icon: "󰁍", tv: "left" },
    { icon: "󱊨", tv: "ok" },
    { icon: "󰁔", tv: "right" },
    { icon: "󰁅", tv: "down" },
    { icon: "󰁮", tv: "back" },
    { icon: "󰋜", tv: "home" },
    { icon: "󰐥", tv: "power" },
    { icon: "󰐊", cast: "play" },
    { icon: "󰏤", cast: "pause" },
    { icon: "󰕾", cast: "volume-up" },
    { icon: "󰕿", cast: "volume-down" },
    { icon: "󰝟", cast: "mute" }
  ]

  function pressRemoteButton(index) {
    if (!service) return
    var button = remoteButtons[index]
    if (!button) return
    if (button.tv) service.sendRemoteKey(button.tv)
    else service.sendCastRemote(button.cast)
  }

  function submitPairingCode() {
    if (!service) return
    service.submitPairingCode(pairingCodeField.text)
    pairingCodeField.text = ""
  }

  // An explicit dismiss of the remote section closes the pairing row with
  // it: drop any typed code so a later pairing starts empty instead of
  // resubmitting stale digits to the new target. A pairing still in flight
  // on the same target keeps its field (remoteOpen stays true).
  onRemoteOpenChanged: {
    if (remoteOpen) return
    pairingCodeField.text = ""
  }

  readonly property bool confirmDisconnectSelected:
    cursorActive && focusSection === "confirm" && selectedIndex === 0
  readonly property bool cancelDisconnectSelected:
    cursorActive && focusSection === "confirm" && selectedIndex === 1
  readonly property bool trialKeepSelected:
    cursorActive && focusSection === "trial" && selectedIndex === 0
  readonly property bool trialRevertSelected:
    cursorActive && focusSection === "trial" && selectedIndex === 1

  function sectionCount(section) {
    if (section === "confirm") return 2
    if (section === "trial") return 2
    if (section === "devices") return devices.length
    if (section === "remote") return remoteButtons.length
    return 0
  }

  function moveCursor(delta) {
    var sections = visibleSections
    if (!sections || sections.length === 0) return
    var sIdx = sections.indexOf(focusSection)
    if (sIdx < 0) {
      focusSection = sections[0]
      selectedIndex = 0
      return
    }
    var max = sectionCount(focusSection) - 1
    if (delta > 0) {
      if (selectedIndex < max) { selectedIndex = selectedIndex + 1; return }
      if (sIdx < sections.length - 1) { focusSection = sections[sIdx + 1]; selectedIndex = 0 }
    } else {
      if (selectedIndex > 0) { selectedIndex = selectedIndex - 1; return }
      if (sIdx > 0) {
        let prev = sections[sIdx - 1]
        focusSection = prev
        selectedIndex = Math.max(0, sectionCount(prev) - 1)
      }
    }
  }

  function clampCursor() {
    var sections = visibleSections
    if (!sections || !sections.length) {
      // No sections at all (e.g. the GameStream transport): drop the cursor
      // state, or a stale focusSection would keep routing keys nowhere.
      focusSection = ""
      cursorActive = false
      return
    }
    if (sections.indexOf(focusSection) < 0) {
      focusSection = sections[0]
      selectedIndex = 0
      return
    }
    var count = sectionCount(focusSection)
    if (count === 0) {
      let sIdx = sections.indexOf(focusSection)
      focusSection = sIdx > 0 ? sections[sIdx - 1] : sections[0]
      selectedIndex = 0
      return
    }
    if (selectedIndex > count - 1) selectedIndex = count - 1
    if (selectedIndex < 0) selectedIndex = 0
  }

  function ensureCursorVisible(item) {
    if (!item || !scrollArea) return
    var flick = scrollArea.contentItem
    if (!flick || flick.contentY === undefined) return
    var pt = item.mapToItem(flick.contentItem || flick, 0, 0)
    var top = pt.y
    var bottom = top + (item.height || 0)
    var viewTop = flick.contentY
    var viewBottom = viewTop + flick.height
    var margin = 6
    if (top < viewTop + margin) flick.contentY = Math.max(0, top - margin)
    else if (bottom > viewBottom - margin) flick.contentY = bottom + margin - flick.height
  }

  onMonitorsChanged: { clampCursor(); ensureDisplaySelection() }
  onDevicesChanged: clampCursor()
  onVisibleSectionsChanged: clampCursor()

  // Refresh the display list and re-sweep discovery whenever the panel opens.
  onOpenedChanged: {
    // The keyboard panel keeps its content loaded, so a PIN field's focus
    // relay can survive a close/open cycle and leave the key-catcher
    // blocked (Escape included). Clear it on both transitions: on reopen
    // the field is rebuilt and grabs focus itself if it may.
    root.gsPinFocusedId = ""
    if (!opened) {
      confirmDisconnect = false
      return
    }
    applySettingsToService()
    if (service) {
      service.refreshMonitors()
      service.refreshDisplayRules()
      service.refreshDevices()
    }
    ensureDisplaySelection()
    cursorActive = false
  }

  // --- selected display (arranger detail card) --------------------------
  property string selectedDisplayName: ""
  property var detailEdits: ({})

  onTrialActiveChanged: if (!trialActive) refreshSelectedEdits()
  // A direct power apply has no trial to end, so resync the card from live
  // state when it reports an error instead of keeping the optimistic toggle.
  onDisplayErrorChanged: if (displayError !== "") refreshSelectedEdits()

  function monitorByName(name) {
    var target = String(name || "")
    if (target === "") return null
    for (var i = 0; i < monitors.length; i++) {
      if (String(monitors[i].name || "") === target) return monitors[i]
    }
    return null
  }

  function selectedMonitor() {
    return monitorByName(selectedDisplayName)
  }

  function selectDisplay(display) {
    if (!display) return
    selectedDisplayName = String(display.name || "")
    detailEdits = Model.displayFieldsFor(display, displayRules)
  }

  // Keep a display selected as the list grows/shrinks (hotplug, cast start).
  function ensureDisplaySelection() {
    if (monitors.length === 0) {
      selectedDisplayName = ""
      detailEdits = ({})
      return
    }
    if (selectedMonitor() !== null) return
    selectDisplay(monitors[0])
  }

  // Re-sync the detail card with Hyprland after an apply/revert/save.
  function refreshSelectedEdits() {
    var display = selectedMonitor()
    if (display) detailEdits = Model.displayFieldsFor(display, displayRules)
  }

  function updateSelected(key, value) {
    detailEdits = withField(detailEdits, key, value)
  }

  function applySelected() {
    var display = selectedMonitor()
    if (display) applyDisplay(display, detailEdits)
  }

  function saveSelected() {
    var display = selectedMonitor()
    if (display) saveDisplay(display, detailEdits)
  }

  // Power is a single-field action and applies immediately: unlike a layout
  // edit it is not a trial, so turning a display off is not undone by the
  // countdown (guard_visible_layout still refuses to hide the last display).
  function toggleSelectedPower() {
    var display = selectedMonitor()
    if (!display || !service) return
    updateSelected("disabled", detailEdits.disabled !== true)
    service.applyDisplayNow(Model.displayRulePayload(display, detailEdits))
  }

  // --- arranger actions (M4) --------------------------------------------
  function displayFields(display) {
    return Model.displayFieldsFor(display, root.displayRules)
  }

  function withField(fields, key, value) {
    var out = {}
    for (var k in fields) out[k] = fields[k]
    out[key] = value
    return out
  }

  // All live applies are trials: the service auto-reverts after a timeout
  // unless the user presses Keep (M6).
  function applyDisplay(display, fields) {
    if (!service || !display) return
    service.beginDisplayTrial(Model.displayRulePayload(display, fields))
  }

  function reconnectActive() {
    if (!root.service || !root.activeSession) return
    var device = Model.reconnectDeviceFromSession(root.activeSession)
    if (device) root.service.connectDevice(device, root.connectOptions())
  }

  function saveDisplay(display, fields) {
    if (!service || !display) return
    service.saveDisplayRule(Model.displayRulePayload(display, fields))
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.stateIcon
    tooltipText: "Omascreencast — " + root.statusText
    onPressed: function(b) { root.toggle() }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(456))
    contentHeight: panel.fittedContentHeight(panelColumn.implicitHeight, Style.space(672))

    PanelKeyCatcher {
      id: keyCatcher
      anchors.fill: parent

      // While typing in any text field the keys belong to the field, not
      // the cursor: the manual IP, the GameStream PIN (relayed from its
      // repeater delegate), the pairing code, and the device nickname.
      blocked: manualField.activeFocus || root.gsPinFocusedId !== ""
        || pairingCodeField.activeFocus || nicknameField.activeFocus

      onMoveRequested: function(dx, dy) {
        if (!root.cursorActive) { root.cursorActive = true; return }
        if (dy !== 0) root.moveCursor(dy)
      }
      onActivateRequested: function(modifiers) {
        if (!root.cursorActive) return
        var device = root.devices[root.selectedIndex]
        var decision = Model.keyboardActivation({
          focusSection: root.focusSection,
          selectedIndex: root.selectedIndex,
          confirmDisconnect: root.confirmDisconnect,
          trialActive: root.trialActive,
          hasService: !!root.service,
          remoteOpen: root.remoteOpen,
          device: device || null,
          active: device ? root.isActiveDevice(device) : false,
          disconnected: root.disconnected,
          sessionActive: root.sessionActive,
          sessionBusy: root.sessionBusy,
          // Ctrl+Return on a device row opens the remote, like the row button.
          openRemote: (modifiers & Qt.ControlModifier) !== 0
        })
        switch (decision.action) {
        case "confirm": root.confirmDisconnectNow(); break
        case "cancel": root.cancelDisconnect(); break
        case "keepTrial": root.service.keepDisplayTrial(); break
        case "revertTrial": root.service.revertDisplayTrial(); break
        case "reconnect": root.reconnectActive(); break
        case "requestDisconnect": root.requestDisconnect(decision.device); break
        case "connect": root.service.connectDevice(decision.device, root.connectOptions()); break
        case "openRemote":
          // Same as the DeviceRow remote button: open and move the cursor
          // onto the remote's first key.
          if (decision.device && root.service) {
            root.service.openRemote(decision.device)
            root.cursorActive = true
            root.focusSection = "remote"
            root.selectedIndex = 0
          }
          break
        case "remoteKey": root.pressRemoteButton(decision.index); break
        }
      }
      onCloseRequested: {
        // Escape while a disconnect is pending cancels the confirmation
        // instead of closing the whole panel.
        if (root.confirmDisconnect) root.cancelDisconnect()
        else root.close()
      }
      onTabRequested: function(direction) { root.switchPanel(direction) }

      ScrollView {
        id: scrollArea
        anchors.fill: parent
        clip: true
        ScrollBar.horizontal.policy: ScrollBar.AlwaysOff
        ScrollBar.vertical.policy: panelColumn.implicitHeight > height ? ScrollBar.AsNeeded : ScrollBar.AlwaysOff
        Binding {
          target: scrollArea.contentItem
          property: "interactive"
          value: panelColumn.implicitHeight > scrollArea.height
        }

        Column {
          id: panelColumn
          width: scrollArea.availableWidth
          spacing: Style.space(14)

          // ---------- Hero ----------
          Item {
            width: parent.width
            implicitHeight: Math.max(heroIcon.implicitHeight, heroLabels.implicitHeight)

            Text {
              id: heroIcon
              textFormat: Text.PlainText
              text: root.stateIcon
              color: root.barState === "error" ? Color.urgent : root.foreground
              font.family: root.fontFamily
              font.pixelSize: Style.font.display
              anchors.left: parent.left
              anchors.verticalCenter: parent.verticalCenter
            }

            Column {
              id: heroLabels
              anchors.left: heroIcon.right
              anchors.leftMargin: Style.space(14)
              anchors.right: parent.right
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(2)

              Text {
                textFormat: Text.PlainText
                text: "Omascreencast"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: root.titleSize
                font.bold: true
                elide: Text.ElideRight
                width: parent.width
              }

              Text {
                textFormat: Text.PlainText
                text: root.statusText
                color: root.barState === "error"
                  ? Color.urgent : Qt.darker(root.foreground, 1.4)
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                font.bold: true
                font.letterSpacing: 1.2
                elide: Text.ElideRight
                width: parent.width
              }
            }
          }

          // ---------- Active session (M5) ----------
          Column {
            width: parent.width
            spacing: Style.space(8)
            visible: root.sessionActive

            PanelSeparator { foreground: root.foreground }

            Row {
              width: parent.width
              spacing: Style.space(8)

              Text {
                textFormat: Text.PlainText
                text: "󰐊"
                color: Commons.Color.accent
                font.family: root.fontFamily
                font.pixelSize: root.titleSize
                width: Style.space(22)
                horizontalAlignment: Text.AlignHCenter
                anchors.verticalCenter: parent.verticalCenter
              }

              Column {
                width: parent.width - Style.space(22) - disconnectButton.width - Style.space(16)
                  - (reconnectButton.visible ? reconnectButton.width + parent.spacing : 0)
                anchors.verticalCenter: parent.verticalCenter
                spacing: Style.space(1)

                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.activeTarget !== ""
                    ? root.activeTarget
                    : String(root.activeSession ? root.activeSession.name : "")
                  color: root.foreground
                  font.family: root.fontFamily
                  font.pixelSize: root.bodySize
                  elide: Text.ElideRight
                }

                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.disconnected
                    ? Model.tr(root.uiLanguage, "tv_disconnected")
                    : (root.barState === "connecting"
                       ? Model.tr(root.uiLanguage, "connecting")
                       : Model.tr(root.uiLanguage, "casting") + " · "
                         + Model.formatElapsed(root.castElapsedSeconds))
                  color: root.disconnected ? Color.urgent : Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                  elide: Text.ElideRight
                }
              }

              Button {
                id: reconnectButton
                visible: root.disconnected
                text: Model.tr(root.uiLanguage, "reconnect")
                iconText: "󰑐"
                bordered: true
                enabled: !root.sessionBusy
                opacity: enabled ? 1 : 0.45
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                anchors.verticalCenter: parent.verticalCenter
                onClicked: root.reconnectActive()
              }

              Button {
                id: disconnectButton
                text: Model.tr(root.uiLanguage, "disconnect")
                iconText: "󰓛"
                bordered: true
                enabled: !root.sessionBusy
                opacity: enabled ? 1 : 0.45
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                anchors.verticalCenter: parent.verticalCenter
                onClicked: root.requestDisconnect(null)
              }
            }

            Text {
              textFormat: Text.PlainText
              visible: root.confirmDisconnect
              width: parent.width
              text: Model.tr(root.uiLanguage, "confirm_disconnect")
              color: Color.urgent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Row {
              visible: root.confirmDisconnect
              spacing: Style.space(8)

              Button {
                text: Model.tr(root.uiLanguage, "disconnect")
                iconText: "󰓛"
                bordered: true
                enabled: !root.sessionBusy
                opacity: enabled ? 1 : 0.45
                foreground: root.confirmDisconnectSelected
                  ? Commons.Color.accent : root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                onClicked: root.confirmDisconnectNow()

                MouseArea {
                  anchors.fill: parent
                  acceptedButtons: Qt.NoButton
                  hoverEnabled: true
                  onContainsMouseChanged: if (containsMouse) {
                    root.cursorActive = true
                    root.focusSection = "confirm"
                    root.selectedIndex = 0
                  }
                }
              }

              Button {
                text: "Cancel"
                enabled: !root.sessionBusy
                opacity: enabled ? 1 : 0.45
                foreground: root.cancelDisconnectSelected
                  ? Commons.Color.accent : root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                onClicked: root.cancelDisconnect()

                MouseArea {
                  anchors.fill: parent
                  acceptedButtons: Qt.NoButton
                  hoverEnabled: true
                  onContainsMouseChanged: if (containsMouse) {
                    root.cursorActive = true
                    root.focusSection = "confirm"
                    root.selectedIndex = 1
                  }
                }
              }
            }
          }

          // ---------- Displays ----------
          PanelSeparator { foreground: root.foreground }

          Column {
            width: parent.width
            spacing: Style.space(10)

            Item {
              width: parent.width
              implicitHeight: Math.max(displaysHeader.implicitHeight,
                                      identifyButton.implicitHeight)

              PanelSectionHeader {
                id: displaysHeader
                text: "DISPLAYS"
                foreground: root.foreground
                fontFamily: root.fontFamily
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
              }

              Button {
                id: identifyButton
                visible: root.monitors.length > 0
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                text: root.gsIdentifyActive ? "Identify…" : "Identify"
                iconText: "󰍹"
                tooltipText: "Show each display's number on the display itself"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                onClicked: if (root.service) root.service.identify()
              }
            }

            Text {
              textFormat: Text.PlainText
              visible: root.monitors.length === 0
              width: parent.width
              text: "No displays reported by Hyprland."
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            // Drag displays to set their layout position; edges snap to
            // neighbouring displays (M4).
            ArrangementCanvas {
              id: arrangement
              visible: root.monitors.length > 0
              width: parent.width
              selectedName: root.selectedDisplayName
              onSelectRequested: function(name) {
                root.selectDisplay(root.monitorByName(name))
              }
            }

            Text {
              textFormat: Text.PlainText
              visible: root.monitors.length > 0
              width: parent.width
              text: "Drag a display to arrange it — edges snap together. Click a display to change its settings."
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            // M6: an Apply is a trial until the user keeps it.
            Column {
              width: parent.width
              visible: root.trialActive
              spacing: Style.space(6)

              Text {
                textFormat: Text.PlainText
                width: parent.width
                text: Model.tr(root.uiLanguage, "layout_trial")
                  + " · " + root.trialRemaining + "s — "
                  + Model.tr(root.uiLanguage, "trial_hint")
                color: Commons.Color.accent
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
                wrapMode: Text.Wrap
              }

              Row {
                spacing: Style.space(8)

                Button {
                  text: Model.tr(root.uiLanguage, "keep_layout")
                  iconText: "󰄬"
                  bordered: true
                  foreground: root.trialKeepSelected
                    ? Commons.Color.accent : root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  onClicked: if (root.service) root.service.keepDisplayTrial()

                  MouseArea {
                    anchors.fill: parent
                    acceptedButtons: Qt.NoButton
                    hoverEnabled: true
                    onContainsMouseChanged: if (containsMouse) {
                      root.cursorActive = true
                      root.focusSection = "trial"
                      root.selectedIndex = 0
                    }
                  }
                }

                Button {
                  text: Model.tr(root.uiLanguage, "revert_layout")
                  iconText: "󰁮"
                  foreground: root.trialRevertSelected
                    ? Commons.Color.accent : root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  onClicked: if (root.service) root.service.revertDisplayTrial()

                  MouseArea {
                    anchors.fill: parent
                    acceptedButtons: Qt.NoButton
                    hoverEnabled: true
                    onContainsMouseChanged: if (containsMouse) {
                      root.cursorActive = true
                      root.focusSection = "trial"
                      root.selectedIndex = 1
                    }
                  }
                }
              }
            }

            Text {
              textFormat: Text.PlainText
              visible: root.overlappingPairs.length > 0
              width: parent.width
              text: "Overlapping displays: " + root.overlappingPairs.map(function(pair) {
                return pair.join(" / ")
              }).join(", ")
              color: Color.urgent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Text {
              textFormat: Text.PlainText
              visible: root.displayError !== ""
              width: parent.width
              text: root.displayError
              color: Color.urgent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            // ---------- Selected display detail card ----------
            Column {
              id: displayDetails
              width: parent.width
              visible: root.selectedMonitor() !== null
              spacing: Style.space(8)

              readonly property var monitor: root.selectedMonitor()
              readonly property var edits: root.detailEdits
              readonly property var resolutionList: Model.resolutionChoices(monitor, edits.mode)
              readonly property var rateList: Model.refreshChoices(monitor, edits.mode)
              readonly property var mirrorList: {
                var out = [""]
                for (var i = 0; i < root.monitors.length; i++) {
                  var other = root.monitors[i]
                  if (String(other.name || "") !== String(monitor ? monitor.name : ""))
                    out.push(String(other.name || ""))
                }
                return out
              }
              readonly property bool powered: edits.disabled !== true
              readonly property string castSuffix:
                Model.monitorSessionLabel(monitor, root.barSession, root.devices)

              PanelSeparator { foreground: root.foreground }

              Row {
                width: parent.width
                spacing: Style.space(8)

                Text {
                  textFormat: Text.PlainText
                  text: displayDetails.monitor && displayDetails.monitor.virtual
                    ? "󰒍" : "󰍹"
                  color: displayDetails.powered
                    ? root.foreground : Qt.darker(root.foreground, 1.6)
                  font.family: root.fontFamily
                  font.pixelSize: root.titleSize
                  width: Style.space(22)
                  horizontalAlignment: Text.AlignHCenter
                  anchors.verticalCenter: parent.verticalCenter
                }

                Column {
                  width: parent.width - Style.space(22) - powerButton.width
                    - parent.spacing * 2
                  anchors.verticalCenter: parent.verticalCenter
                  spacing: Style.space(1)

                  Text {
                    textFormat: Text.PlainText
                    width: parent.width
                    text: String(displayDetails.monitor ? displayDetails.monitor.name : "")
                      + displayDetails.castSuffix
                    color: displayDetails.castSuffix !== ""
                      ? Commons.Color.accent : root.foreground
                    font.family: root.fontFamily
                    font.pixelSize: root.bodySize
                    font.bold: true
                    elide: Text.ElideRight
                  }

                  Text {
                    textFormat: Text.PlainText
                    width: parent.width
                    text: (displayDetails.monitor && displayDetails.monitor.description
                           ? displayDetails.monitor.description + " · " : "")
                      + Model.resolutionLabel(Model.resolutionOf(displayDetails.edits.mode))
                      + (displayDetails.powered ? "" : " · off")
                    color: Qt.darker(root.foreground, 1.4)
                    font.family: root.fontFamily
                    font.pixelSize: root.captionSize
                    elide: Text.ElideRight
                  }
                }

                Button {
                  id: powerButton
                  text: displayDetails.powered ? "Turn off" : "Turn on"
                  iconText: displayDetails.powered ? "󰐥" : "󰐊"
                  tooltipText: displayDetails.powered
                    ? "Disable this output"
                    : "Enable this output"
                  bordered: true
                  foreground: root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  enabled: !root.displayBusy && !!displayDetails.monitor
                  opacity: enabled ? 1 : 0.45
                  anchors.verticalCenter: parent.verticalCenter
                  onClicked: root.toggleSelectedPower()
                }
              }

              Column {
                width: parent.width
                enabled: displayDetails.powered && !!displayDetails.monitor
                opacity: enabled ? 1 : 0.45
                spacing: Style.space(8)

                Row {
                  width: parent.width
                  spacing: Style.space(8)

                  Column {
                    spacing: Style.space(2)
                    Text {
                      textFormat: Text.PlainText
                      text: "Resolution"
                      color: Qt.darker(root.foreground, 1.4)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                    }
                    ComboBox {
                      width: Style.space(150)
                      model: displayDetails.resolutionList.map(function(res) {
                        return Model.resolutionLabel(res)
                      })
                      currentIndex: Math.max(0,
                        displayDetails.resolutionList.indexOf(
                          Model.resolutionOf(displayDetails.edits.mode)))
                      font.family: root.fontFamily
                      onActivated: {
                        var res = Model.resolutionFromLabel(currentText)
                        var rate = Model.refreshOf(displayDetails.edits.mode)
                        var rates = Model.refreshChoices(displayDetails.monitor,
                          res + "@" + rate)
                        if (rates.indexOf(rate) < 0)
                          rate = rates.length > 0 ? rates[0] : rate
                        root.updateSelected("mode", Model.modeFor(res, rate))
                      }
                    }
                  }

                  Column {
                    spacing: Style.space(2)
                    Text {
                      textFormat: Text.PlainText
                      text: "Refresh rate"
                      color: Qt.darker(root.foreground, 1.4)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                    }
                    ComboBox {
                      width: Style.space(120)
                      model: displayDetails.rateList.map(function(hz) {
                        return String(hz) + " Hz"
                      })
                      currentIndex: Math.max(0,
                        displayDetails.rateList.indexOf(
                          Model.refreshOf(displayDetails.edits.mode)))
                      font.family: root.fontFamily
                      onActivated: root.updateSelected("mode",
                        Model.modeFor(Model.resolutionOf(displayDetails.edits.mode),
                          Number(String(currentText).replace(" Hz", ""))))
                    }
                  }
                }

                Row {
                  width: parent.width
                  spacing: Style.space(8)

                  Column {
                    spacing: Style.space(2)
                    Text {
                      textFormat: Text.PlainText
                      text: "Scale"
                      color: Qt.darker(root.foreground, 1.4)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                    }
                    ComboBox {
                      width: Style.space(110)
                      model: Model.scaleChoices(displayDetails.edits.scale).map(
                        function(scale) { return Model.scaleLabel(scale) })
                      currentIndex: {
                        var choices = Model.scaleChoices(displayDetails.edits.scale)
                        return Math.max(0,
                          choices.indexOf(Number(displayDetails.edits.scale)))
                      }
                      font.family: root.fontFamily
                      onActivated: root.updateSelected("scale",
                        Model.scaleFromLabel(currentText))
                    }
                  }

                  Column {
                    spacing: Style.space(2)
                    Text {
                      textFormat: Text.PlainText
                      text: "Orientation"
                      color: Qt.darker(root.foreground, 1.4)
                      font.family: root.fontFamily
                      font.pixelSize: root.captionSize
                    }
                    ComboBox {
                      width: Style.space(160)
                      model: [
                        Model.orientationLabel(0),
                        Model.orientationLabel(1),
                        Model.orientationLabel(2),
                        Model.orientationLabel(3)
                      ]
                      currentIndex: {
                        var transform = Number(displayDetails.edits.transform || 0)
                        return transform >= 0 && transform <= 3 ? transform : 0
                      }
                      font.family: root.fontFamily
                      onActivated: root.updateSelected("transform", currentIndex)
                    }
                  }
                }

                Column {
                  width: parent.width
                  spacing: Style.space(2)
                  Text {
                    textFormat: Text.PlainText
                    text: "Display mode"
                    color: Qt.darker(root.foreground, 1.4)
                    font.family: root.fontFamily
                    font.pixelSize: root.captionSize
                  }
                  ComboBox {
                    width: Math.min(parent.width, Style.space(260))
                    model: displayDetails.mirrorList.map(function(name) {
                      return name === "" ? "Extend desktop" : "Mirror " + name
                    })
                    currentIndex: {
                      var idx = displayDetails.mirrorList.indexOf(
                        String(displayDetails.edits.mirror || ""))
                      return idx < 0 ? 0 : idx
                    }
                    font.family: root.fontFamily
                    onActivated: root.updateSelected("mirror",
                      currentIndex === 0
                        ? ""
                        : displayDetails.mirrorList[currentIndex])
                  }
                }

                Row {
                  width: parent.width
                  spacing: Style.space(8)

                  Text {
                    textFormat: Text.PlainText
                    width: parent.width - applyButton.width - saveButton.width
                      - Style.space(16)
                    text: "Position " + String(displayDetails.edits.position || "")
                    color: Qt.darker(root.foreground, 1.4)
                    font.family: root.fontFamily
                    font.pixelSize: root.captionSize
                    elide: Text.ElideRight
                    anchors.verticalCenter: parent.verticalCenter
                  }

                  Button {
                    id: applyButton
                    text: "Apply"
                    iconText: "󰄬"
                    bordered: true
                    enabled: !root.displayBusy
                    opacity: enabled ? 1 : 0.45
                    foreground: root.foreground
                    fontFamily: root.fontFamily
                    horizontalPadding: Style.space(4)
                    verticalPadding: Style.space(6)
                    onClicked: root.applySelected()
                  }

                  Button {
                    id: saveButton
                    text: "Save"
                    iconText: "󰆓"
                    bordered: true
                    enabled: !root.displayBusy
                    opacity: enabled ? 1 : 0.45
                    foreground: root.foreground
                    fontFamily: root.fontFamily
                    horizontalPadding: Style.space(4)
                    verticalPadding: Style.space(6)
                    onClicked: root.saveSelected()
                  }
                }

                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: "Apply previews this layout as a trial; Save writes it to monitors.lua (backed up first)."
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                  wrapMode: Text.Wrap
                }
              }
            }

            Row {
              width: parent.width
              spacing: Style.space(8)
              // Orphans are a legacy-engine concern: session.py classifies
              // and cleans them. Under GameStream the daemon owns its own
              // HEADLESS outputs, so a stale list (recorded before a
              // transport switch) must never offer a "Clean up" that would
              // yank the daemon's live stream — same gating as the other
              // Chromecast-only sections.
              visible: root.transport === "chromecast"
                && root.sessionOrphans.length > 0

              Text {
                textFormat: Text.PlainText
                width: parent.width - orphanButton.width - parent.spacing
                text: "Untracked virtual output"
                  + (root.sessionOrphans.length === 1 ? ": " : "s: ")
                  + root.sessionOrphans.join(", ")
                color: Color.urgent
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
                wrapMode: Text.Wrap
              }

              Button {
                id: orphanButton
                text: "Clean up"
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                enabled: !root.sessionBusy
                onClicked: if (root.service) root.service.cleanupOrphan(root.sessionOrphans[0])
              }
            }
          }

          // ---------- Chromecast devices ----------
          PanelSeparator { foreground: root.foreground; visible: root.transport === "chromecast" }

          Column {
            width: parent.width
            spacing: Style.space(10)
            visible: root.transport === "chromecast"

            Item {
              width: parent.width
              implicitHeight: Math.max(devicesHeader.implicitHeight, refreshButton.implicitHeight)

              PanelSectionHeader {
                id: devicesHeader
                text: root.transport === "gamestream" ? "CHROMECAST (legacy)" : "CHROMECAST"
                foreground: root.foreground
                fontFamily: root.fontFamily
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
              }

              Button {
                id: refreshButton
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                iconText: "󰑐"
                iconSpinning: root.discovering
                tooltipText: "Search again"
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                onClicked: if (root.service) root.service.restartDevicesNow()
              }
            }

            Text {
              textFormat: Text.PlainText
              visible: root.devices.length === 0
              width: parent.width
              text: root.discovering
                ? "Searching the local network…"
                : "No Chromecast devices found. Make sure the TV is on and on the same network, or add its IP below."
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Repeater {
              model: root.devices

              DeviceRow {
                required property var modelData
                required property int index

                width: panelColumn.width
                device: modelData
                rowIndex: index
              }
            }
          }


          // ---------- GameStream host ----------
          PanelSeparator { foreground: root.foreground }

          Column {
            width: parent.width
            spacing: Style.space(10)

            Item {
              width: parent.width
              implicitHeight: Math.max(gsHeader.implicitHeight,
                                      gsTransportRow.implicitHeight)

              PanelSectionHeader {
                id: gsHeader
                text: "GAMESTREAM"
                foreground: root.foreground
                fontFamily: root.fontFamily
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
              }

              Row {
                id: gsTransportRow
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                spacing: Style.space(4)

                Button {
                  text: Model.tr(root.uiLanguage, "gamestream")
                  bordered: root.transport === "gamestream"
                  foreground: root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  onClicked: root.selectTransport("gamestream")
                }

                Button {
                  text: Model.tr(root.uiLanguage, "chromecast")
                  bordered: root.transport === "chromecast"
                  foreground: root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  onClicked: root.selectTransport("chromecast")
                }
              }
            }

            Row {
              width: parent.width
              spacing: Style.space(8)

              Text {
                textFormat: Text.PlainText
                width: parent.width - gsDaemonButton.width - parent.spacing
                text: root.gsDaemonConnected
                  ? Model.tr(root.uiLanguage, "daemon_connected")
                  : Model.tr(root.uiLanguage, "daemon_offline")
                color: root.gsDaemonConnected
                  ? Qt.darker(root.foreground, 1.3) : Color.urgent
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                wrapMode: Text.Wrap
              }

              Button {
                id: gsDaemonButton
                text: root.gsDaemonConnected ? "Stop host" : "Start host"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                onClicked: root.gsDaemonConnected
                  ? root.service.gsStopDaemon()
                  : root.service.gsStartDaemon()
              }
            }

            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: "The client chooses the mode; this host clamps it to "
                + Model.gamestreamCapsLabel() + " · HEVC/H.264 4:2:0 8-bit SDR."
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              wrapMode: Text.Wrap
            }

            // Pairing requests: the TV shows four digits, the operator types
            // them here. Approving is local-only (a client can never approve
            // itself), which is why this goes over the control socket.
            Repeater {
              model: root.gsPairingRequests

              Column {
                required property var modelData
                required property int index
                // Approved but not yet completed: the client still has to
                // prove the secret, so Approve waits instead of re-firing.
                readonly property bool approvedForTv:
                  root.gsApprovedIds[String(modelData.id)] === true
                width: parent.width
                spacing: Style.space(4)

                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: Model.tr(root.uiLanguage, "pairing_request") + ": "
                    + modelData.name + " · " + modelData.address
                  color: root.foreground
                  font.family: root.fontFamily
                  font.pixelSize: root.bodySize
                  font.bold: true
                  wrapMode: Text.Wrap
                }

                Row {
                  width: parent.width
                  spacing: Style.space(8)

                  TextField {
                    width: parent.width - approvePairButton.width
                      - declinePairButton.width - parent.spacing * 2
                    placeholderText: Model.tr(root.uiLanguage, "pin")
                    foreground: root.foreground
                    font.family: root.fontFamily
                    maximumLength: 4
                    // Seed from the stored PIN: a pairing_list refresh
                    // recreates every row, and the typed digits must survive.
                    text: root.gsPins[modelData.id] || ""
                    onActiveFocusChanged: {
                      // Relay the focus state to the panel: ids inside a
                      // repeater delegate are not visible to the key-catcher.
                      if (activeFocus) root.gsPinFocusedId = String(modelData.id)
                      else if (root.gsPinFocusedId === String(modelData.id))
                        root.gsPinFocusedId = ""
                    }
                    Component.onCompleted: {
                      // Only the first request may take the keyboard, and
                      // only when no other field owns it: every refresh
                      // recreates the rows, and an unconditional focus grab
                      // would steal the caret mid-typing elsewhere.
                      if (index !== 0) return
                      if (manualField.activeFocus || pairingCodeField.activeFocus
                          || nicknameField.activeFocus
                          || root.gsPinFocusedId !== "") return
                      forceActiveFocus()
                    }
                    onTextChanged: root.gsPins[modelData.id] = text
                    onAccepted: root.service.gsApprovePairing(
                      modelData.id, String(root.gsPins[modelData.id] || ""))
                    Component.onDestruction: {
                      // The list refresh destroys every row wholesale, and
                      // Qt does not deliver activeFocusChanged during
                      // destruction: without this, the relayed id sticks,
                      // the key-catcher stays blocked and the autofocus
                      // guard refuses to grab ever after.
                      if (root.gsPinFocusedId === String(modelData.id))
                        root.gsPinFocusedId = ""
                    }
                  }

                  Button {
                    id: approvePairButton
                    text: approvedForTv
                      ? Model.tr(root.uiLanguage, "waiting_for_tv")
                      : Model.tr(root.uiLanguage, "approve")
                    iconText: approvedForTv ? "" : "󰄬"
                    bordered: true
                    enabled: !approvedForTv
                    opacity: enabled ? 1 : 0.45
                    foreground: root.foreground
                    fontFamily: root.fontFamily
                    onClicked: root.service.gsApprovePairing(
                      modelData.id, String(root.gsPins[modelData.id] || ""))
                  }

                  Button {
                    id: declinePairButton
                    text: Model.tr(root.uiLanguage, "decline")
                    foreground: root.foreground
                    fontFamily: root.fontFamily
                    onClicked: root.service.gsCancelPairing(modelData.id)
                  }
                }
              }
            }

            // Active stream.
            Column {
              width: parent.width
              spacing: Style.space(4)
              visible: root.gsSession !== ""

              Text {
                textFormat: Text.PlainText
                width: parent.width
                text: Model.tr(root.uiLanguage, "stream_session") + ": "
                  + root.gsSession + " · " + (root.gsPhase || "?")
                  + (root.gsDetail !== "" ? " · " + root.gsDetail : "")
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: root.bodySize
                wrapMode: Text.Wrap
              }

              Button {
                text: Model.tr(root.uiLanguage, "disconnect")
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                onClicked: root.service.gsCancelSession()
              }
            }

            // Paired clients, with unpair.
            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: Model.tr(root.uiLanguage, "paired_clients")
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              font.bold: true
            }

            Text {
              textFormat: Text.PlainText
              width: parent.width
              visible: root.gsPairedClients.length === 0
              text: Model.tr(root.uiLanguage, "no_paired_clients")
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
            }

            Repeater {
              model: root.gsPairedClients

              Row {
                required property var modelData
                width: parent.width
                spacing: Style.space(8)

                Text {
                  textFormat: Text.PlainText
                  width: parent.width - unpairButton.width - parent.spacing
                  text: modelData.name + " · "
                    + String(modelData.fingerprint || "").slice(0, 12)
                  color: root.foreground
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                  elide: Text.ElideRight
                }

                Button {
                  id: unpairButton
                  text: Model.tr(root.uiLanguage, "unpair")
                  foreground: root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  onClicked: root.service.gsUnpair(modelData.id)
                }
              }
            }

            // Host checks, shared with `omascreencastd doctor`.
            Row {
              width: parent.width
              spacing: Style.space(8)

              Text {
                textFormat: Text.PlainText
                width: parent.width - gsDoctorButton.width - parent.spacing
                text: Model.tr(root.uiLanguage, "gs_doctor") + ": "
                  + (root.gsDoctorChecks.length === 0
                     ? "…"
                     : (root.gsDoctorOk ? "all checks passed" : "some checks failed"))
                color: root.gsDoctorOk
                  ? Qt.darker(root.foreground, 1.3) : Color.urgent
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                wrapMode: Text.Wrap
              }

              Button {
                id: gsDoctorButton
                text: Model.tr(root.uiLanguage, "retry")
                iconText: "󰑐"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                onClicked: root.service.gsRunDoctor()
              }
            }

            Repeater {
              model: root.gsDoctorChecks

              Text {
                required property var modelData
                textFormat: Text.PlainText
                width: parent.width
                visible: !modelData.ok
                text: "· " + modelData.name + ": " + modelData.detail
                color: Color.urgent
                font.family: root.fontFamily
                font.pixelSize: root.captionSize
                wrapMode: Text.Wrap
              }
            }

            Text {
              textFormat: Text.PlainText
              width: parent.width
              visible: root.gsNotice !== ""
              text: root.gsNotice
              color: Qt.darker(root.foreground, 1.3)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              wrapMode: Text.Wrap
            }
          }

          // ---------- Google TV remote ----------
          Column {
            width: parent.width
            spacing: Style.space(10)
            visible: root.remoteOpen && root.transport === "chromecast"

            PanelSeparator { foreground: root.foreground }

            Row {
              width: parent.width
              spacing: Style.space(8)

              PanelSectionHeader {
                text: root.remoteTargetName !== "" ? "REMOTE · " + root.remoteTargetName : "REMOTE"
                foreground: root.foreground
                fontFamily: root.fontFamily
                anchors.verticalCenter: parent.verticalCenter
              }

              // No "close"/"cancel" translation key exists; the header
              // already mixes hardcoded strings ("REMOTE", "Cancel"), so
              // the dismiss button follows that style.
              Button {
                text: ""
                iconText: "󰅙"
                tooltipText: "Close the remote"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                anchors.verticalCenter: parent.verticalCenter
                onClicked: if (root.service) root.service.closeRemote()
              }

              Button {
                // While a pairing is in flight the same button cancels it:
                // the Android TV pairing exchange used to be uncancellable.
                text: root.pairingActive ? "Cancel"
                  : Model.tr(root.uiLanguage, "pair_remote")
                iconText: root.pairingActive ? "󰅚" : "󰋛"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                anchors.verticalCenter: parent.verticalCenter
                onClicked: if (root.service) {
                  if (root.pairingActive) root.service.cancelPairing()
                  else root.service.pairRemote()
                }
              }
            }

            // D-pad: up over the center key, left/right beside it, down below.
            RemoteKey { index: 0; button: root.remoteButtons[0]; width: root.remoteKeySize; anchors.horizontalCenter: parent.horizontalCenter }
            Row {
              spacing: root.remoteKeyGap
              anchors.horizontalCenter: parent.horizontalCenter
              RemoteKey { index: 1; button: root.remoteButtons[1]; }
              RemoteKey { index: 2; button: root.remoteButtons[2]; }
              RemoteKey { index: 3; button: root.remoteButtons[3]; }
            }
            RemoteKey { index: 4; button: root.remoteButtons[4]; width: root.remoteKeySize; anchors.horizontalCenter: parent.horizontalCenter }

            Row {
              spacing: root.remoteKeyGap
              anchors.horizontalCenter: parent.horizontalCenter
              RemoteKey { index: 5; button: root.remoteButtons[5]; }
              RemoteKey { index: 6; button: root.remoteButtons[6]; }
              RemoteKey { index: 7; button: root.remoteButtons[7]; }
            }

            Row {
              spacing: root.remoteKeyGap
              anchors.horizontalCenter: parent.horizontalCenter
              RemoteKey { index: 8; button: root.remoteButtons[8]; }
              RemoteKey { index: 9; button: root.remoteButtons[9]; }
              RemoteKey { index: 10; button: root.remoteButtons[10]; }
              RemoteKey { index: 11; button: root.remoteButtons[11]; }
              RemoteKey { index: 12; button: root.remoteButtons[12]; }
            }

            // Pairing flow: tv_remote.py waits on stdin for the code shown on
            // the TV screen once it prompts.
            Row {
              width: parent.width
              spacing: Style.space(8)
              visible: root.pairingCodeNeeded

              TextField {
                id: pairingCodeField
                width: parent.width - submitCodeButton.width - parent.spacing
                placeholderText: Model.tr(root.uiLanguage, "pairing_code_hint")
                foreground: root.foreground
                font.family: root.fontFamily
                onAccepted: root.submitPairingCode()
              }

              Button {
                id: submitCodeButton
                text: Model.tr(root.uiLanguage, "pairing_code_submit")
                iconText: "󰄬"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                onClicked: root.submitPairingCode()
              }
            }

            // Non-fatal remote feedback: a dropped keypress or a timed-out
            // send/pairing, instead of a silent no-op.
            Text {
              textFormat: Text.PlainText
              width: parent.width
              visible: root.remoteNotice !== ""
              text: root.remoteNotice
              color: Color.urgent
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              wrapMode: Text.Wrap
            }

            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: Model.tr(root.uiLanguage, "remote_hint")
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: root.captionSize
              wrapMode: Text.Wrap
            }
          }

          // ---------- Manual IP ----------
          PanelSeparator { foreground: root.foreground; visible: root.transport === "chromecast" }

          Column {
            width: parent.width
            spacing: Style.space(8)
            visible: root.transport === "chromecast"

            PanelSectionHeader {
              text: "MANUAL IP"
              foreground: root.foreground
              fontFamily: root.fontFamily
            }

            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: "For mDNS-blocked or cross-VLAN receivers."
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Row {
              width: parent.width
              spacing: Style.space(8)

              TextField {
                id: manualField
                width: parent.width - addButton.width - parent.spacing
                placeholderText: "192.168.1.50"
                foreground: root.foreground
                font.family: root.fontFamily
                onAccepted: root.submitManual()
              }

              Button {
                id: addButton
                text: "Add"
                iconText: "󰐕"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                onClicked: root.submitManual()
              }
            }
          }

          // ---------- Settings (M5) ----------
          PanelSeparator { foreground: root.foreground }

          Column {
            width: parent.width
            spacing: Style.space(8)

            PanelSectionHeader {
              text: "SETTINGS"
              foreground: root.foreground
              fontFamily: root.fontFamily
            }

            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: "Applies to the next connection."
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Row {
              width: parent.width
              spacing: Style.space(8)

              Column {
                spacing: Style.space(2)

                Text {
                  textFormat: Text.PlainText
                  text: "Language"
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                }

                ComboBox {
                  width: Style.space(168)
                  model: ["Auto", "English", "Bahasa Indonesia"]
                  currentIndex: ["auto", "en", "id"].indexOf(root.language)
                  displayText: currentIndex < 0 ? String(root.language) : currentText
                  font.family: root.fontFamily
                  onActivated: {
                    var codes = ["auto", "en", "id"]
                    if (currentIndex >= 0 && currentIndex < codes.length)
                      root.persistSettings({ language: codes[currentIndex] })
                  }
                }
              }

              Column {
                spacing: Style.space(2)

                Text {
                  textFormat: Text.PlainText
                  text: "Codec"
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                }

                ComboBox {
                  width: Style.space(120)
                  model: ["Auto", "HEVC", "H.264", "VP9"]
                  currentIndex: {
                    var idx = ["auto", "hevc", "h264", "vp9"].indexOf(root.codec)
                    return idx < 0 ? 0 : idx
                  }
                  font.family: root.fontFamily
                  onActivated: root.persistSettings({
                    codec: ["auto", "hevc", "h264", "vp9"][currentIndex]
                  })
                }
              }
            }

            Row {
              width: parent.width
              spacing: Style.space(8)
              // M4-T6: GameStream takes its mode from the client (clamped to
              // the D14 caps), so these choices only shape a Chromecast cast.
              enabled: root.transport === "chromecast"
              opacity: enabled ? 1 : 0.45

              Column {
                spacing: Style.space(2)

                Text {
                  textFormat: Text.PlainText
                  text: "Resolution"
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                }

                ComboBox {
                  width: Style.space(168)
                  property var choices: {
                    var base = ["1920x1080@60", "1600x900@60", "1280x720@60"]
                    return base.indexOf(root.resolution) < 0
                      ? [root.resolution].concat(base) : base
                  }
                  model: choices
                  currentIndex: choices.indexOf(root.resolution)
                  font.family: root.fontFamily
                  onActivated: root.persistSettings({ resolution: currentText })
                }
              }

              Column {
                spacing: Style.space(2)

                Text {
                  textFormat: Text.PlainText
                  text: "FPS"
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                }

                ComboBox {
                  width: Style.space(82)
                  property var choices: {
                    var base = ["24", "30", "50", "60"]
                    var cur = String(root.fps)
                    return base.indexOf(cur) < 0 ? [cur].concat(base) : base
                  }
                  model: choices
                  currentIndex: choices.indexOf(String(root.fps))
                  font.family: root.fontFamily
                  onActivated: root.persistSettings({ fps: Number(currentText) })
                }
              }

              Column {
                spacing: Style.space(2)

                Text {
                  textFormat: Text.PlainText
                  text: "Mbps"
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                }

                ComboBox {
                  width: Style.space(82)
                  property var choices: {
                    var base = ["4", "6", "8", "10", "12", "16"]
                    var cur = String(root.bitrateMbps)
                    return base.indexOf(cur) < 0 ? [cur].concat(base) : base
                  }
                  model: choices
                  currentIndex: choices.indexOf(String(root.bitrateMbps))
                  font.family: root.fontFamily
                  onActivated: root.persistSettings({
                    bitrateMbps: Number(currentText)
                  })
                }
              }
            }

            Row {
              width: parent.width
              spacing: Style.space(8)

              Column {
                spacing: Style.space(2)
                width: parent.width - reconnectToggle.width - parent.spacing

                Text {
                  textFormat: Text.PlainText
                  text: "Device nickname"
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                }

                TextField {
                  id: nicknameField
                  width: parent.width
                  text: root.deviceNickname
                  placeholderText: "Living room TV"
                  foreground: root.foreground
                  font.family: root.fontFamily
                  onEditingFinished: root.persistSettings({
                    deviceNickname: String(text || "").trim()
                  })
                }
              }

              Button {
                id: reconnectToggle
                text: root.autoReconnect
                  ? "Auto-reconnect: On" : "Auto-reconnect: Off"
                bordered: true
                foreground: root.foreground
                fontFamily: root.fontFamily
                horizontalPadding: Style.space(4)
                verticalPadding: Style.space(6)
                anchors.bottom: parent.bottom
                onClicked: root.persistSettings({
                  autoReconnect: !root.autoReconnect
                })
              }
            }

            Row {
              width: parent.width
              spacing: Style.space(8)

              Column {
                spacing: Style.space(2)

                Text {
                  textFormat: Text.PlainText
                  text: Model.tr(root.uiLanguage, "drop_policy")
                  color: Qt.darker(root.foreground, 1.4)
                  font.family: root.fontFamily
                  font.pixelSize: root.captionSize
                }

                ComboBox {
                  width: Style.space(200)
                  model: [
                    Model.tr(root.uiLanguage, "drop_keep"),
                    Model.tr(root.uiLanguage, "drop_remove")
                  ]
                  currentIndex: root.dropPolicy === "remove" ? 1
                    : (root.dropPolicy === "keep" ? 0 : -1)
                  displayText: currentIndex < 0 ? String(root.dropPolicy) : currentText
                  font.family: root.fontFamily
                  onActivated: {
                    if (currentIndex === 0)
                      root.persistSettings({ dropPolicy: "keep" })
                    else if (currentIndex === 1)
                      root.persistSettings({ dropPolicy: "remove" })
                  }
                }
              }
            }
          }

          // ---------- Doctor (legacy Chromecast dependencies) ----------
          PanelSeparator { foreground: root.foreground; visible: root.transport === "chromecast" }

          Column {
            width: parent.width
            spacing: Style.space(8)
            // The GameStream host checks live in the GAMESTREAM section, so the
            // Python-dependency doctor only applies to the legacy transport.
            visible: root.transport === "chromecast"

            Item {
              width: parent.width
              implicitHeight: Math.max(doctorHeader.implicitHeight, doctorActions.implicitHeight)

              PanelSectionHeader {
                id: doctorHeader
                text: "DOCTOR"
                foreground: root.foreground
                fontFamily: root.fontFamily
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
              }

              Row {
                id: doctorActions
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                spacing: Style.space(6)

                Button {
                  id: doctorSetup
                  // M4-T8: the GameStream path needs no Python provisioning.
                  visible: root.transport === "chromecast"
                  text: root.provisioning ? "Setting up…" : "Set up"
                  iconText: "󰏗"
                  bordered: true
                  enabled: !root.provisioning
                  opacity: enabled ? 1 : 0.45
                  foreground: root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  onClicked: if (root.service) root.service.provisionDependencies()
                }

                Button {
                  id: doctorRerun
                  text: "Re-run"
                  iconText: "󰑐"
                  foreground: root.foreground
                  fontFamily: root.fontFamily
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(6)
                  onClicked: if (root.service) root.service.runDoctor()
                }
              }
            }

            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: !root.doctorReady
                ? "Checking dependencies…"
                : root.provisionFailed
                  ? "Setup failed — see the bar error."
                  : root.depsOk
                    ? "All dependencies present."
                    : (root.doctor.pythonOk === true
                       ? "Capture tools are missing — see below."
                       : "Python dependencies are missing — press Set up.")
              color: root.depsOk ? Qt.darker(root.foreground, 1.3) : Color.urgent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              font.bold: true
              wrapMode: Text.Wrap
            }

            Text {
              textFormat: Text.PlainText
              visible: root.doctorReady && (root.doctor.missingBinaries || []).length > 0
              width: parent.width
              text: "Missing tools: " + (root.doctor.missingBinaries || []).join(", ")
              color: Color.urgent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Text {
              textFormat: Text.PlainText
              visible: root.doctorReady && (root.doctor.missingPython || []).length > 0
              width: parent.width
              text: "Missing Python modules: " + (root.doctor.missingPython || []).join(", ")
              color: Color.urgent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Text {
              textFormat: Text.PlainText
              visible: root.doctorReady && root.doctor.venv !== ""
              width: parent.width
              text: "Private venv: " + (root.doctor.venvReady ? "ready" : (root.doctor.venvExists ? "present (incomplete)" : "not created"))
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Text {
              textFormat: Text.PlainText
              visible: root.doctorReady && root.doctor.fastPath !== ""
              width: parent.width
              text: "Fast path (optional, root): " + root.doctor.fastPath
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }

            Text {
              textFormat: Text.PlainText
              visible: root.doctorReady && root.doctor.firewallRule !== ""
              width: parent.width
              text: "Stream port " + root.doctor.streamPort + " must be reachable. If blocked: " + root.doctor.firewallRule
              color: Qt.darker(root.foreground, 1.4)
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.Wrap
            }
          }

          Item {
            width: parent.width
            height: Style.space(4)
          }
        }
      }
    }
  }

  function submitManual() {
    if (!service) return
    var host = String(manualField.text || "").trim()
    if (host === "") return
    service.addManualHost(host)
    manualField.text = ""
  }

  // Spatial arrangement preview: numbered display cards sharing one scale, with
  // edge snapping while dragging (M4).
  component ArrangementCanvas: Rectangle {
    id: canvas

    property string selectedName: ""
    signal selectRequested(string displayName)

    readonly property var bounds: Model.arrangementBounds(root.monitors)
    readonly property real pad: Style.space(16)
    readonly property real factor: Math.min(
      Math.max(1, width - pad * 2) / bounds.width,
      Math.max(1, implicitHeight - pad * 2) / bounds.height)
    readonly property real offX: pad + (Math.max(1, width - pad * 2) - bounds.width * factor) / 2
    readonly property real offY: pad + (Math.max(1, implicitHeight - pad * 2) - bounds.height * factor) / 2

    implicitHeight: Style.space(180)
    color: "transparent"
    border.width: 1
    border.color: Qt.darker(root.foreground, 2.6)
    radius: Style.space(8)
    clip: true

    function pxX(logicalX) { return offX + (Number(logicalX) - bounds.minX) * factor }
    function pxY(logicalY) { return offY + (Number(logicalY) - bounds.minY) * factor }

    Repeater {
      model: root.monitors

      Rectangle {
        id: card
        required property var modelData
        required property int index

        property bool dragging: false
        property real dragX: Number(modelData.x || 0)
        property real dragY: Number(modelData.y || 0)

        readonly property var size: Model.monitorLogicalSize(modelData)
        readonly property bool isVirtual: modelData.virtual === true
        readonly property bool isDisabled: modelData.disabled === true
        readonly property bool isSelected:
          String(modelData.name || "") === canvas.selectedName
        readonly property bool highlighted: isSelected || root.gsIdentifyActive

        x: Math.round(canvas.pxX(dragging ? dragX : modelData.x))
        y: Math.round(canvas.pxY(dragging ? dragY : modelData.y))
        width: Math.max(Style.space(46), size.width * canvas.factor)
        height: Math.max(Style.space(34), size.height * canvas.factor)
        radius: Style.space(6)
        opacity: isDisabled ? 0.4 : 1
        color: isSelected
          ? Style.selectedFillFor(root.foreground, Commons.Color.accent)
          : (isVirtual ? Qt.darker(Commons.Color.accent, 2.8) : "transparent")
        border.width: highlighted ? 2 : 1
        border.color: highlighted || isVirtual
          ? Commons.Color.accent
          : Qt.darker(root.foreground, 1.5)

        Column {
          anchors.centerIn: parent
          width: Math.max(0, parent.width - Style.space(8))
          spacing: Style.space(1)

          Text {
            textFormat: Text.PlainText
            width: parent.width
            text: String(card.index + 1)
            color: card.highlighted ? Commons.Color.accent : root.foreground
            font.family: root.fontFamily
            font.pixelSize: root.titleSize
            font.bold: true
            horizontalAlignment: Text.AlignHCenter
          }

          Text {
            textFormat: Text.PlainText
            width: parent.width
            text: String(card.modelData.name || "")
            color: card.highlighted ? Commons.Color.accent : root.foreground
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            elide: Text.ElideRight
            horizontalAlignment: Text.AlignHCenter
          }

          Text {
            textFormat: Text.PlainText
            width: parent.width
            visible: card.isDisabled
            text: "Off"
            color: Qt.darker(root.foreground, 1.4)
            font.family: root.fontFamily
            font.pixelSize: root.captionSize
            horizontalAlignment: Text.AlignHCenter
          }
        }

        MouseArea {
          anchors.fill: parent
          // The panel column lives in a ScrollView; when it overflows, the
          // flickable would steal vertical drags and the card could only be
          // moved sideways.
          preventStealing: true
          cursorShape: card.isDisabled ? Qt.ArrowCursor : Qt.SizeAllCursor
          property real pressX: 0
          property real pressY: 0
          property real startLogicalX: 0
          property real startLogicalY: 0
          property bool moved: false

          onPressed: function(mouse) {
            canvas.selectRequested(String(card.modelData.name || ""))
            if (card.isDisabled) return
            var point = mapToItem(canvas, mouse.x, mouse.y)
            pressX = point.x
            pressY = point.y
            startLogicalX = Number(card.modelData.x || 0)
            startLogicalY = Number(card.modelData.y || 0)
            moved = false
            card.dragging = true
            card.dragX = startLogicalX
            card.dragY = startLogicalY
          }

          onPositionChanged: function(mouse) {
            if (!pressed || !card.dragging) return
            var point = mapToItem(canvas, mouse.x, mouse.y)
            if (!moved) {
              if (Math.abs(point.x - pressX) < 3
                  && Math.abs(point.y - pressY) < 3) return
              moved = true
            }
            var logicalX = startLogicalX + (point.x - pressX) / canvas.factor
            var logicalY = startLogicalY + (point.y - pressY) / canvas.factor
            var snapped = Model.snapPosition(card.modelData, logicalX, logicalY,
              root.monitors, 16)
            card.dragX = snapped.x
            card.dragY = snapped.y
          }

          onReleased: {
            if (!card.dragging) return
            card.dragging = false
            // A press without movement only selects the display; applying the
            // unchanged layout would start an unwanted trial.
            if (!moved) return
            var fields = root.displayFields(card.modelData)
            fields = root.withField(fields, "position",
              Math.round(card.dragX) + "x" + Math.round(card.dragY))
            if (root.selectedDisplayName === String(card.modelData.name || ""))
              root.detailEdits = fields
            root.applyDisplay(card.modelData, fields)
          }
        }
      }
    }
  }

  // One remote key: a square cursor target shared by mouse and keyboard.
  // `button` is an entry of root.remoteButtons (icon + transport + key).
  component RemoteKey: CursorSurface {
    id: remoteKey
    required property int index
    required property var button

    hasCursor: root.cursorActive && root.focusSection === "remote" && root.selectedIndex === index
    onHasCursorChanged: if (hasCursor) root.ensureCursorVisible(remoteKey)
    foreground: root.foreground
    implicitWidth: root.remoteKeySize
    implicitHeight: root.remoteKeySize

    Text {
      textFormat: Text.PlainText
      anchors.centerIn: parent
      text: remoteKey.button.icon
      color: root.foreground
      font.family: root.fontFamily
      font.pixelSize: root.titleSize
    }

    MouseArea {
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onEntered: {
        root.cursorActive = true
        root.focusSection = "remote"
        root.selectedIndex = remoteKey.index
      }
      onClicked: root.pressRemoteButton(remoteKey.index)
    }
  }

  component DeviceRow: CursorSurface {
    id: deviceRow
    required property var device
    required property int rowIndex

    readonly property bool isActive: root.isActiveDevice(device)
    readonly property bool isDropped: isActive && root.disconnected

    hasCursor: root.cursorActive && root.focusSection === "devices" && root.selectedIndex === rowIndex
    onHasCursorChanged: if (hasCursor) root.ensureCursorVisible(deviceRow)
    foreground: root.foreground
    fill: Style.hoverFillFor(root.foreground, Commons.Color.accent)
    currentFill: Style.selectedFillFor(root.foreground, Commons.Color.accent)
    implicitHeight: deviceInner.implicitHeight + Style.space(10)

    Row {
      id: deviceInner
      anchors.left: parent.left
      anchors.right: parent.right
      anchors.verticalCenter: parent.verticalCenter
      anchors.leftMargin: Style.space(6)
      anchors.rightMargin: Style.space(6)
      spacing: Style.space(8)

      Text {
        textFormat: Text.PlainText
        text: "󰐊"
        color: deviceRow.device.online ? root.foreground : Qt.darker(root.foreground, 1.6)
        font.family: root.fontFamily
        font.pixelSize: root.titleSize
        width: Style.space(22)
        horizontalAlignment: Text.AlignHCenter
        anchors.verticalCenter: parent.verticalCenter
      }

      Column {
        width: parent.width - Style.space(22) - Style.space(8) - codecText.width
          - Style.space(8) - connectButton.width - remoteOpenButton.width
          - (removeManualButton.visible ? removeManualButton.width : 0) - Style.space(16)
        anchors.verticalCenter: parent.verticalCenter
        spacing: Style.space(1)

        Text {
          textFormat: Text.PlainText
          width: parent.width
          text: Model.deviceLabel(deviceRow.device)
          color: root.foreground
          font.family: root.fontFamily
          font.pixelSize: root.bodySize
          elide: Text.ElideRight
        }

        Text {
          textFormat: Text.PlainText
          width: parent.width
          visible: deviceRow.device.model !== "" && deviceRow.device.model !== deviceRow.device.name
          text: deviceRow.device.model
          color: Qt.darker(root.foreground, 1.4)
          font.family: root.fontFamily
          font.pixelSize: root.captionSize
          elide: Text.ElideRight
        }
      }

      Text {
        id: codecText
        textFormat: Text.PlainText
        // A row without probed codecs must not claim a codec set: this
        // hides the "H.264" default for unverified manual hosts (offline,
        // empty codec list) while real devices — which always carry their
        // probed or cached codecs — keep the label.
        visible: deviceRow.device.online
          || (deviceRow.device.codecs instanceof Array
              && deviceRow.device.codecs.length > 0)
        text: visible ? Model.deviceCodecLabel(deviceRow.device) : ""
        color: Qt.darker(root.foreground, 1.3)
        font.family: root.fontFamily
        font.pixelSize: root.captionSize
        anchors.verticalCenter: parent.verticalCenter
      }

      Button {
        id: connectButton
        text: deviceRow.isDropped
          ? Model.tr(root.uiLanguage, "reconnect")
          : (deviceRow.isActive
             ? Model.tr(root.uiLanguage, "disconnect")
             : Model.tr(root.uiLanguage, "use_tv"))
        iconText: deviceRow.isDropped ? "󰑐" : (deviceRow.isActive ? "󰓛" : "󰐊")
        tooltipText: deviceRow.isDropped
          ? "Reconnect the TV to the kept virtual monitor"
          : (deviceRow.isActive
             ? "Stop the stream and remove the virtual monitor"
             : "Use TV as second monitor")
        bordered: true
        foreground: root.foreground
        fontFamily: root.fontFamily
        horizontalPadding: Style.space(4)
        verticalPadding: Style.space(6)
        enabled: !root.sessionBusy && (!root.sessionActive || deviceRow.isActive)
        opacity: enabled ? 1 : 0.45
        anchors.verticalCenter: parent.verticalCenter
        onClicked: {
          if (!root.service) return
          if (deviceRow.isDropped) root.reconnectActive()
          else if (deviceRow.isActive) root.requestDisconnect(deviceRow.device)
          else root.service.connectDevice(deviceRow.device, root.connectOptions())
        }
      }

      Button {
        id: remoteOpenButton
        text: ""
        iconText: "󰻅"
        tooltipText: "Open the TV remote for this device"
        bordered: true
        foreground: root.foreground
        fontFamily: root.fontFamily
        horizontalPadding: Style.space(4)
        verticalPadding: Style.space(6)
        anchors.verticalCenter: parent.verticalCenter
        onClicked: {
          if (!root.service) return
          root.service.openRemote(deviceRow.device)
          root.cursorActive = true
          root.focusSection = "remote"
          root.selectedIndex = 0
        }
      }

      // Manual placeholders carry no uuid; only they can be removed, or a
      // typo'd IP would stay pinned until the plugin was reloaded.
      Button {
        id: removeManualButton
        visible: deviceRow.device.uuid === ""
        text: ""
        iconText: "󰅚"
        tooltipText: "Remove this manually added host"
        bordered: true
        foreground: root.foreground
        fontFamily: root.fontFamily
        horizontalPadding: Style.space(4)
        verticalPadding: Style.space(6)
        enabled: !root.sessionBusy
        opacity: enabled ? 1 : 0.45
        anchors.verticalCenter: parent.verticalCenter
        onClicked: {
          if (!root.service) return
          root.service.removeManualHost(deviceRow.device.host)
        }
      }
    }

    MouseArea {
      anchors.fill: parent
      hoverEnabled: true
      // Hover drives the shared cursor; clicks belong to the Cast/Stop button.
      acceptedButtons: Qt.NoButton
      onContainsMouseChanged: if (containsMouse) {
        root.cursorActive = true
        root.focusSection = "devices"
        root.selectedIndex = deviceRow.rowIndex
      }
    }
  }
}
