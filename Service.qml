import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import "Model.js" as Model

// omascreencast — headless service singleton (`kind: service`).
//
// Owns the shared state the bar widget reads: the physical/virtual display
// list, the discovered Chromecast devices, and the dependency `doctor` report.
// It survives a closed panel, so discovery keeps running while the popup is
// hidden. The panel receives this object through the shell's injected
// `service` property (see shell.qml: `if ("service" in item) item.service = ...`).
//
// M1 scope: discovery + doctor + display enumeration. Cast/session lifecycle
// lands in M2/M3.
Item {
  id: root

  property var shell: null
  property string omarchyPath: Quickshell.env("OMARCHY_PATH")

  readonly property string pluginId: "tech.alatcerdas.omascreencast"
  readonly property string pluginVersion: "0.2.5"

  // Absolute path to this plugin's bundled helper scripts, resolved relative
  // to this QML file (not OMARCHY_PATH string math) so helpers are found
  // wherever the plugin was installed — cloned by `omarchy plugin add` or
  // dropped in by hand. decodeURIComponent undoes Qt.resolvedUrl's
  // percent-encoding, which would otherwise break a path containing a space.
  readonly property string scriptsDir: decodeURIComponent(
    Qt.resolvedUrl("scripts").toString().replace(/^file:\/\//, ""))

  readonly property string castEngine: scriptsDir + "/cast_engine.py"
  readonly property string bootstrap: scriptsDir + "/bootstrap.py"
  readonly property string sessionScript: scriptsDir + "/session.py"
  readonly property string tvRemote: scriptsDir + "/tv_remote.py"
  readonly property string displayScript: scriptsDir + "/display_config.py"
  readonly property string daemonScript: scriptsDir + "/daemon.sh"

  // The shell's per-widget settings live in shell.json. Reading the file here
  // is deliberate: a service is a singleton while the panel exists once per
  // monitor and popup, so pushing settings from a panel instance is racy
  // (an instance without the inline entry can clobber a real value with a
  // default). One watched file is the single source of truth.
  readonly property string shellConfigPath:
    (Quickshell.env("XDG_CONFIG_HOME") || (Quickshell.env("HOME") + "/.config"))
      + "/omarchy/shell.json"

  // --- shared state (read by Panel.qml) ---
  property var monitors: []
  property var devices: []
  property bool discovering: false
  property var doctor: ({})
  // False until doctorProc has delivered a parsed report; the panel gates the
  // DOCTOR section on this so a not-yet-answered doctor never renders as
  // "undefined" (undefined assigned to `visible` makes QML fall back to true).
  property bool doctorReady: false
  property string lastError: ""
  // This plugin's inline entry from shell.json, as last read by the service
  // or pushed by the bar widget. The panel seeds its settings from it so a
  // popup instance (which gets no inline entry) keeps the widget's values.
  property var latestEntry: ({})
  // Active virtual-monitor session (single source of truth: session.py).
  property var activeSession: null
  property var sessionOrphans: []
  property bool sessionBusy: false
  // Persisted hl.monitor rules (display_config.py) and arranger state (M4).
  property var displayRules: []
  property string displayError: ""
  property bool displayBusy: false
  // M6 trial/keep/revert: an Apply is provisional until the user keeps it.
  property var trialLayout: null
  property int trialRemaining: 0
  property var pendingRevertPayload: null
  // A trial requested while another is active waits here until its revert
  // finishes, so the new baseline never includes an unconfirmed layout.
  property var pendingTrial: null
  // An apply requested while the previous apply process is still winding
  // down waits here; displayApplyProc's onExited drains it so the caller's
  // request is not silently dropped.
  property var pendingApply: null
  property int trialSeconds: 15
  readonly property bool trialActive: trialLayout !== null
  // --- Google TV remote (tv_remote.py / cast_engine.py remote) -----------
  // The panel opens the remote against a discovered device; D-pad/back/home/
  // power go over the Android TV Remote protocol (needs pairing), volume and
  // media keys go through the Cast receiver for every device.
  property string remoteTargetHost: ""
  property string remoteTargetName: ""
  property bool remoteBusy: false
  property bool pairingActive: false
  property bool pairingCodeNeeded: false
  // Non-fatal remote feedback shown in the panel's REMOTE section: a
  // dropped keypress or a timed-out send/pairing. Cleared when the cause
  // goes away (next successful send, new target, process exit).
  property string remoteNotice: ""
  readonly property int trialRemainingSeconds: trialRemaining
  // M6 receiver-drop preference: "keep" the virtual output or remove it.
  property string dropPolicy: "keep"
  property var pendingReconnectDevice: null
  property bool handlingDrop: false
  // Monotonic generation for session operations. A keep result is only applied
  // while it still belongs to the drop that launched it.
  property int sessionOp: 0
  property int keepOp: -1
  // Reconcile/rearrange carry the generation they were spawned under, so a
  // slow result from before a create/remove cannot clobber the new session
  // state (a stale reconcile would null activeSession mid-start).
  property int reconcileOp: 0
  property int rearrangeOp: 0
  readonly property bool disconnected: activeSession !== null
    && String(activePhase) === "disconnected"
  // Manually entered receivers survive every watcher snapshot; the engine
  // cannot discover them over mDNS, so they live beside the discovery list.
  property var manualDevices: ({})
  // Hosts waiting for the single discovery-probe slot.
  property var manualQueue: []
  property real lastDiscoveryAt: 0
  property int discoveryFailures: 0
  // A browser that dies without emitting phase:error (bad environment,
  // import crash) is counted here: the reported-failure counter only moves
  // on an error event, so a silent death loop would otherwise respawn the
  // browser every 5 s forever and flicker the indicator.
  property int discoverySilentFailures: 0
  // Set by the phase:error handler for the current run and cleared on each
  // start, so an exit can tell a reported failure from a silent death.
  property bool discoveryHadError: false
  // Exact lastError text recorded by discovery (phase:error detail or the
  // browser's stderr), so a recovery snapshot only clears an error
  // discovery itself wrote and never one from a concurrent create/session
  // op that happens to follow.
  property string discoveryErrorText: ""
  // Start timestamp of the current browser run; an exit after ten seconds
  // counts as a healthy run and resets both failure counters.
  property real discoveryStartedAt: 0
  property bool provisioning: false
  // The last provision run failed (non-zero exit or stderr): the panel's
  // DOCTOR section reports it instead of repeating the setup prompt.
  property bool provisionFailed: false
  // Interpreter the engine should use: system python, or the private venv when
  // the system lacks pychromecast/zeroconf. Resolved by `doctor`.
  property string pythonPath: "python3"
  property bool ready: false

  // --- GameStream host daemon (0.2.0 transport) ------------------------
  // The daemon advertises this host; the TV discovers it, pairs with a PIN,
  // and launches. Events arrive as JSONL on daemon.sock and operator commands
  // go to control.sock. One command is in flight at a time because replies
  // carry no request id.
  property string transport: "gamestream"
  property bool gsDaemonConnected: false
  // Bounded respawn budget for the serving process, mirroring the discovery
  // failure counters: a binary that dies on startup must not be respawned
  // every second forever.
  property int daemonStartFailures: 0
  property real daemonStartedAt: 0
  property bool daemonUserStop: false
  property var gsPairingRequests: []
  property var gsPairedClients: []
  // Pairings whose approve ack succeeded but whose client has not proved
  // the secret yet: the request stays on the list with Approve disabled
  // until it disappears (completed or expired).
  property var gsApprovedIds: ({})
  // Last rejected pairing, as { seq, id }: a fresh object per failure so
  // the panel clears that row's typed PIN even when an id fails twice.
  property int gsPairingFailures: 0
  property var gsPairingFailure: null
  property var gsDoctorChecks: []
  property bool gsDoctorOk: false
  property string gsPhase: ""
  property string gsSession: ""
  property string gsDetail: ""
  onGsSessionChanged: {
    // A reconcile deferred because the daemon session was still live runs
    // once that session clears (see syncTransport) — but only once the
    // daemon is really gone. A session the daemon ended itself, or one
    // whose event socket dropped transiently, leaves the daemon (and its
    // HEADLESS output) alive: reconciling then would classify that output
    // as an orphan and offer a cleanup that yanks a live stream. The
    // deferred flag is consumed instead; the next transport switch
    // reconciles as before.
    if (gsSession !== "" || !deferredReconcile) return
    if (gsDaemonConnected || daemonProc.running) {
      deferredReconcile = false
      return
    }
    deferredReconcile = false
    reconcileSession()
  }
  // Set by syncTransport when the daemon session is live at the moment the
  // legacy engine starts; the reconcile must wait until gsSession clears,
  // or session.py would classify the daemon's own HEADLESS output as an
  // orphan and offer a cleanup that yanks a live stream.
  property bool deferredReconcile: false
  // Elapsed anchor for the daemon session: the phase event carries no
  // timestamp, so the first event naming the output is recorded here.
  property real gsSessionStartedAt: 0
  property var gsSessionRequest: null
  property string gsNotice: ""
  property var gsControlQueue: []
  property bool gsControlBusy: false
  // The command whose reply we are waiting for, so a dropped connection can
  // put it back in the queue instead of losing it forever.
  property var gsControlInFlight: null
  // Last drop policy sent to this daemon connection, so a settings echo does
  // not spam the control socket and a daemon restart re-sends it.
  property string gsSentDropPolicy: ""
  readonly property string gsRuntimeDir: Quickshell.env("XDG_RUNTIME_DIR")
  readonly property string gsEventPath: gsRuntimeDir + "/omascreencast/daemon.sock"
  readonly property string gsControlPath: gsRuntimeDir + "/omascreencast/control.sock"
  readonly property bool gsActive: transport === "gamestream"
  // The Python session engine is the legacy transport's; under GameStream the
  // daemon owns the HEADLESS output and session.py must never reconcile or
  // rearrange it (M4-T7/M4-T8).
  readonly property bool legacyTransport: transport === "chromecast"
  property bool legacyActive: false

  // --- M5 settings (mirrored from the bar entry by Panel.qml) ------------
  property var settings: ({})
  property string language: "auto"
  property bool autoReconnect: false
  property string deviceNickname: ""
  property string resolution: "1920x1080@60"
  property int fps: 30
  property int bitrateMbps: 6
  property string codec: "auto"

  // --- runtime phase tracking (driven by session.py events) --------------
  property string eventPhase: ""
  property string eventDetail: ""
  property int eventsRetries: 0
  property bool userInitiatedStop: false
  property int reconnectAttempts: 0
  property int elapsedTick: 0
  property var monitorNames: []
  // Notification queue so a burst of state changes is delivered in order.
  property var notifyQueue: []

  readonly property int deviceCount: devices.length
  readonly property int monitorCount: monitors.length
  readonly property bool depsOk: doctor.ok === true
  readonly property bool pythonOk: doctor.pythonOk === true
  readonly property bool pipelineOk: doctor.pipelineOk === true
  readonly property string uiLanguage: language === "auto" ? "en" : language
  // The daemon's HEADLESS session, shaped like a legacy activeSession so the
  // bar and the monitor labels can read it. A phase event carries only the
  // HEADLESS-* output name — no device name and no timestamp — so the target
  // label can only come from the device nickname, and the elapsed time is
  // anchored at the session's first sighting (gsSessionStartedAt). Null
  // under the legacy transport, where the daemon is stopped anyway.
  readonly property var daemonSession: legacyTransport || String(gsSession) === ""
    ? null
    : {
        name: String(gsSession),
        phase: String(gsPhase || ""),
        deviceUuid: "",
        deviceName: "",
        deviceHost: "",
        detail: String(gsDetail || ""),
        startedAt: gsSessionStartedAt > 0
          ? new Date(gsSessionStartedAt).toISOString() : ""
      }
  // The session the bar reports: the legacy engine's, or the daemon's when
  // the legacy engine is not the one casting.
  readonly property var barSession: activeSession || daemonSession
  readonly property string activePhase: eventPhase !== ""
    ? eventPhase
    : (daemonSession !== null
       ? String(daemonSession.phase || "")
       : (activeSession ? String(activeSession.phase || "") : ""))
  readonly property bool casting: activeSession !== null
    && ["", "starting", "casting"].indexOf(String(activePhase)) !== -1
  readonly property int castElapsedSeconds: {
    var tick = elapsedTick
    if (activePhase !== "casting") return 0
    return Model.sessionElapsedSeconds(barSession, Date.now())
  }
  readonly property string barState: Model.barState({
    lastError: lastError,
    activeSession: barSession,
    sessionBusy: sessionBusy,
    discovering: discovering
  })
  readonly property string activeTarget: {
    if (!barSession) return ""
    if (deviceNickname !== "") return deviceNickname
    return Model.sessionTargetLabel(barSession, devices)
  }

  // --- settings / notifications -----------------------------------------
  function applySettings(values) {
    var v = Model.migrateSettings(values || {})
    settings = v
    language = String(v.language || "auto")
    autoReconnect = v.autoReconnect === true
    deviceNickname = String(v.deviceNickname || "")
    resolution = String(v.resolution || "1920x1080@60")
    fps = Number(v.fps || 30)
    bitrateMbps = Number(v.bitrateMbps || 6)
    codec = String(v.codec || "auto")
    dropPolicy = String(v.dropPolicy || "keep")
    transport = String(v.transport || "gamestream")
    gsSyncDropPolicy()
    syncTransport()
    syncGameStream()
  }

  // Find this plugin's entry anywhere in the shell.json tree.
  function findPluginEntry(node, id) {
    if (!node) return null
    if (node instanceof Array) {
      for (var i = 0; i < node.length; i++) {
        var found = findPluginEntry(node[i], id)
        if (found) return found
      }
      return null
    }
    if (typeof node !== "object") return null
    if (String(node.id || "") === id) return node
    for (var key in node) {
      if (!Object.prototype.hasOwnProperty.call(node, key)) continue
      var child = findPluginEntry(node[key], id)
      if (child) return child
    }
    return null
  }

  function loadShellSettings(raw) {
    try {
      var entry = findPluginEntry(JSON.parse(String(raw || "{}")), pluginId)
      if (entry) {
        latestEntry = entry
        applySettings(entry)
      }
    } catch (error) {
      lastError = "could not read shell settings: " + error
    }
  }

  FileView {
    id: shellConfig
    path: root.shellConfigPath
    watchChanges: true
    printErrors: false
    onLoaded: root.loadShellSettings(text())
    onFileChanged: reload()
  }

  // The daemon persists its live session record (output name + phase) to
  // session.json — the same file the legacy session.py owns, written by
  // whichever transport is serving. The status reply carries only a
  // `streaming` flag (no output name or phase), so a session restored after
  // an event-socket reconnect takes its identity from this record.
  FileView {
    id: gsStateFile
    path: (Quickshell.env("XDG_STATE_HOME")
            || (Quickshell.env("HOME") + "/.local/state"))
      + "/omascreencast/session.json"
    watchChanges: true
    printErrors: false
  }

  // --- GameStream daemon client ----------------------------------------
  function gsConnect() {
    if (!gsActive) return
    if (!gsEventSocket.connected) gsEventSocket.connected = true
  }

  function gsStartDaemon() {
    // A daemon that outlived a shell restart is not this shell's child, so it
    // must be detected through the socket rather than the process handle.
    if (!daemonProc.running && !gsDaemonConnected) {
      daemonStartedAt = Date.now()
      daemonProc.running = true
    }
  }

  function gsStopDaemon() {
    // The child handle is only valid for a daemon this shell started. After a
    // shell restart the process is reparented and `running` is false, so ask
    // the daemon that owns the control socket to exit cleanly.
    if (gsDaemonConnected) gsSendCommand({ command: "shutdown" })
    else if (daemonProc.running) {
      // Mark the exit as user-initiated so it does not burn the respawn
      // budget below.
      daemonUserStop = true
      daemonProc.running = false
    }
  }

  function gsSendCommand(command) {
    gsControlQueue.push(command)
    gsPumpControl()
  }

  function gsPumpControl() {
    if (gsControlBusy || gsControlQueue.length === 0) return
    if (!gsControlSocket.connected) {
      gsControlSocket.connected = true
      return
    }
    var command = gsControlQueue.shift()
    gsControlInFlight = command
    gsControlBusy = true
    gsControlSocket.write(JSON.stringify(command) + "\n")
    gsControlSocket.flush()
  }

  // A reply will never arrive on a dead socket: requeue the in-flight command
  // and let the next connection drain the queue. Passing false drops the
  // in-flight command instead, which the watchdog uses: the daemon may still
  // answer the original write, and the queued copy would run the command
  // again.
  function gsResetControl(requeue) {
    if (requeue !== false && gsControlInFlight !== null) {
      gsControlQueue.unshift(gsControlInFlight)
    }
    gsControlInFlight = null
    gsControlBusy = false
  }

  function gsHandleReply(line) {
    var reply = Model.parseDaemonReply(line)
    // The reply carries no request id: identify an approve by the command
    // that was in flight when it arrived, before the handle is cleared.
    var sent = gsControlInFlight
    gsControlInFlight = null
    gsControlBusy = false
    if (reply.kind === "pairing_list") {
      gsPairingRequests = reply.pending
    } else if (reply.kind === "clients") {
      gsPairedClients = reply.clients
    } else if (reply.kind === "doctor") {
      gsDoctorChecks = reply.checks
      gsDoctorOk = reply.ok
    } else if (reply.kind === "ack") {
      // An approved pairing is not finished: the client still has to prove
      // the secret. Mark the id so the row's Approve button waits instead
      // of offering a double approval until the request leaves the list.
      if (reply.ok && sent !== null
          && String(sent.command || "") === "pairing_approve") {
        var approved = {}
        for (var key in gsApprovedIds) {
          if (Object.prototype.hasOwnProperty.call(gsApprovedIds, key))
            approved[key] = gsApprovedIds[key]
        }
        approved[String(sent.id || "")] = true
        gsApprovedIds = approved
      }
      gsNotice = reply.detail
      gsRefreshHost()
    } else if (reply.kind === "error") {
      gsNotice = reply.detail
    } else if (reply.kind === "status") {
      // Sent after an event-socket reconnect: the event hub has no replay,
      // so the phase events naming the live session are gone and the card,
      // Disconnect button and bar casting state would stay wiped. The
      // reply reports only `streaming` — no output name or phase — so the
      // restored session identity comes from the daemon's persisted
      // session.json record. A report without a live stream leaves the
      // cleared state alone.
      if (reply.streaming === true && String(gsSession) === "") {
        var record = Model.parseSession(gsStateFile.text())
        if (record.active !== null
            && String(record.active.name || "") !== "") {
          gsPhase = String(record.active.phase || "") !== ""
            ? String(record.active.phase) : "casting"
          gsDetail = ""
          gsSession = String(record.active.name)
          // The phase event that anchored the elapsed time is gone with
          // the dropped connection, so the timer restarts from now (it
          // will run short, never long).
          gsSessionStartedAt = Date.now()
        }
      }
    }
    gsPumpControl()
  }

  function gsRefreshHost() {
    gsSendCommand({ command: "pairing_list" })
    gsSendCommand({ command: "clients_list" })
    gsSendCommand({ command: "doctor" })
  }

  // Tell the daemon what a client drop should do (M6-T2). Safe to call before
  // the socket is up: the command waits in the queue.
  function gsSyncDropPolicy() {
    if (gsSentDropPolicy === dropPolicy) return
    gsSentDropPolicy = dropPolicy
    gsSendCommand({ command: "set_drop_policy", policy: dropPolicy })
  }

  function gsHandleEvent(line) {
    var event = Model.parseDaemonEvent(line)
    if (!event) return
    if (event.kind === "phase") {
      // Anchor the elapsed ticker when the session first appears (compare
      // against the previous event before it is overwritten) and clear it
      // once the session goes away, so a reconnect starts from zero again.
      if (String(event.session || "") !== "" && String(gsSession) === "")
        gsSessionStartedAt = Date.now()
      else if (String(event.session || "") === "") gsSessionStartedAt = 0
      var previousPhase = String(gsPhase || "")
      // The legacy transport notifies on start, error and unexpected drop;
      // the daemon transport silently updated the card, so a closed panel
      // gave no sign that a cast had started or that the TV had dropped.
      // Notify only on transitions, and only for drops (a user stop emits
      // stopped/idle).
      if (event.phase === "casting" && previousPhase !== "casting")
        notify(Model.tr(uiLanguage, "connected"), String(event.session || ""), "normal")
      else if (event.phase === "error" && previousPhase !== "error")
        notify(Model.tr(uiLanguage, "cast_failed"),
               String(event.detail || ""), "critical")
      else if (event.phase === "disconnected" && previousPhase !== "disconnected")
        notify(Model.tr(uiLanguage, "tv_disconnected"),
               String(event.detail || event.session || ""), "normal")
      gsPhase = event.phase
      gsSession = event.session
      gsDetail = event.detail
      // M6-T2: the daemon owns the drop policy now; the session card shows
      // the phase/detail it reports for whichever policy took effect.
    } else if (event.kind === "pairing_pending") {
      var next = []
      var found = false
      for (var i = 0; i < gsPairingRequests.length; i++) {
        var request = gsPairingRequests[i]
        if (String(request.id) === event.id) {
          next.push({ id: event.id, name: event.name, address: event.address })
          found = true
        } else {
          next.push(request)
        }
      }
      if (!found) next.push({ id: event.id, name: event.name, address: event.address })
      gsPairingRequests = next
      notify(Model.tr(uiLanguage, "pairing_request"), event.name + " · " + event.address)
    } else if (event.kind === "pairing_result") {
      var kept = []
      for (var j = 0; j < gsPairingRequests.length; j++) {
        if (String(gsPairingRequests[j].id) !== event.id) kept.push(gsPairingRequests[j])
      }
      gsPairingRequests = kept
      // The pairing finished, so it is no longer approved-but-pending: drop
      // the id whether it succeeded or failed.
      var approved = {}
      for (var key in gsApprovedIds) {
        if (Object.prototype.hasOwnProperty.call(gsApprovedIds, key)
            && key !== String(event.id)) approved[key] = gsApprovedIds[key]
      }
      gsApprovedIds = approved
      // A rejected pairing just made the row vanish with no explanation:
      // say why, and drop the typed PIN so a retry starts empty.
      if (event.ok !== true) {
        gsNotice = Model.tr(uiLanguage, "pairing_failed_pin")
        gsPairingFailures = gsPairingFailures + 1
        gsPairingFailure = { seq: gsPairingFailures, id: String(event.id) }
      }
      gsRefreshHost()
    } else if (event.kind === "session_request") {
      gsSessionRequest = event
    }
  }

  function gsApprovePairing(id, pin) {
    gsSendCommand({ command: "pairing_approve", id: String(id), pin: String(pin) })
  }

  function gsCancelPairing(id) {
    gsSendCommand({ command: "pairing_cancel", id: String(id) })
  }

  function gsUnpair(id) {
    gsSendCommand({ command: "unpair", id: String(id) })
  }

  function gsCancelSession() {
    gsSendCommand({ command: "session_cancel" })
  }

  function gsRunDoctor() {
    gsSendCommand({ command: "doctor" })
  }

  function gsSetTransport(value) {
    transport = String(value)
    syncTransport()
    syncGameStream()
  }

  // The daemon follows the transport: started and connected for GameStream,
  // stopped for Chromecast. Called on every transport change so switching
  // back from Chromecast does not leave the host down until a shell restart.
  function syncGameStream() {
    if (gsActive) {
      gsConnect()
      gsStartDaemon()
    } else {
      gsStopDaemon()
    }
  }

  // Start or stop the legacy Python session engine with the transport.
  //
  // The daemon creates, positions, and removes its own HEADLESS output, so
  // leaving session.py running would make it see that output as an orphan and
  // stop or remove it. The display arranger stays independent: only the
  // session engine is gated.
  function syncTransport() {
    if (legacyTransport && !legacyActive) {
      legacyActive = true
      runDoctor()
      // A reconnect promised before a transport round-trip survives the
      // trip: re-arm it with the normal backoff when its target is still
      // listed (discovery may have swept it away meanwhile), otherwise
      // drop the stale intent instead of reconnecting to a ghost.
      if (pendingReconnectDevice !== null) {
        if (autoReconnect && deviceStillListed(pendingReconnectDevice))
          scheduleReconnect()
        else {
          pendingReconnectDevice = null
          reconnectAttempts = 0
        }
      }
      // When a daemon session is still live, the queued gameStream shutdown
      // has not finished yet: reconciling now would classify the daemon's
      // own HEADLESS output as an orphan (unknown pid, not a cast_engine
      // pid). Defer until gsSession clears instead; an empty gsSession
      // behaves as before.
      if (String(gsSession) !== "") deferredReconcile = true
      else reconcileSession()
      return
    }
    if (legacyTransport || !legacyActive) return
    legacyActive = false
    // Leaving legacy also disarms the promised auto-reconnect's timer: its
    // next firing would hit connectDevice's transport gate and be refused.
    // The pending target itself survives the round-trip so returning to
    // the Chromecast transport can re-arm it (see the re-entry branch).
    reconnectTimer.stop()
    // Leaving the Chromecast transport orphans a live cast: the engine that
    // owns the session is being stopped, so stop the cast through the
    // normal disconnect path instead of leaving a frozen fictitious
    // "CASTING" bar. A busy session (another operation in flight) cannot
    // stop right now — say so instead of silently abandoning the cast.
    if (activeSession !== null) {
      if (!disconnect())
        lastError = "Transport switched while casting — disconnect the session"
    }
    if (discoveryProc.running) discoveryProc.running = false
    discovering = false
    discoveryRetry.stop()
    restartDiscovery.stop()
    rearrangeTimer.stop()
    if (reconcileProc.running) reconcileProc.running = false
    if (statusProc.running) statusProc.running = false
    if (rearrangeProc.running) rearrangeProc.running = false
    stopEvents()
  }

  // True when the device is still in the live discovery list, matched the
  // way sessions match devices: by uuid, or by host for a manual entry
  // (which carries none).
  function deviceStillListed(target) {
    if (!target) return false
    var uuid = String(target.uuid || "")
    var host = String(target.host || "")
    for (var i = 0; i < devices.length; i++) {
      if (uuid !== "" && String(devices[i].uuid || "") === uuid) return true
      if (host !== "" && String(devices[i].host || "") === host) return true
    }
    return false
  }

  function connectOptions() {
    return {
      res: resolution,
      fps: fps,
      bitrate: String(bitrateMbps) + "M",
      codec: codec
    }
  }

  function notify(title, body, urgency) {
    var t = String(title || "").trim()
    if (t === "") return
    var entry = {
      title: t,
      body: String(body || ""),
      urgency: String(urgency || "normal")
    }
    var queue = notifyQueue.slice()
    queue.push(entry)
    notifyQueue = queue
    if (!notifyProc.running) nextNotify()
  }

  function nextNotify() {
    if (notifyQueue.length === 0) return
    var entry = notifyQueue[0]
    notifyQueue = notifyQueue.slice(1)
    var args = ["notify-send", "-a", "Omascreencast", "-u", entry.urgency]
    if (entry.body !== "") args.push(entry.title, entry.body)
    else args.push(entry.title)
    notifyProc.command = args
    notifyProc.running = true
  }

  // --- actions -----------------------------------------------------------

  function refreshMonitors() {
    if (!monitorsProc.running) monitorsProc.running = true
  }

  // Merge manually entered receivers into a watcher snapshot so they do not
  // vanish when discovery publishes.
  function mergeManualHosts(list) {
    var out = list instanceof Array ? list.slice() : []
    for (var host in manualDevices) {
      if (!Object.prototype.hasOwnProperty.call(manualDevices, host)) continue
      var present = false
      for (var i = 0; i < out.length; i++) {
        if (String(out[i].host || "") === String(host)) { present = true; break }
      }
      if (!present) out.push(manualDevices[host])
    }
    return out
  }

  // Restart the long-lived discovery browser to force a fresh sweep. A direct
  // false->true flip races the async process exit, so route the restart
  // through a one-shot timer once the old browser has actually stopped. Avoid
  // restarting when the panel merely reopens: that would blank the list.
  function refreshDevices() {
    if (discoveryProc.running) {
      if (Date.now() - lastDiscoveryAt < 15000) return
      restartDiscovery.pending = true
      discoveryProc.running = false
    } else {
      startDiscovery()
    }
  }

  // The panel's "Search again" button is an explicit user action: never
  // swallow it behind the 15 s rate limit that only softens the automatic
  // sweeps (panel open, IPC refresh).
  function restartDevicesNow() {
    discovering = true
    if (discoveryProc.running) {
      restartDiscovery.pending = true
      discoveryProc.running = false
    } else {
      startDiscovery()
    }
  }

  function addManualHost(host) {
    var h = String(host || "").trim()
    if (h === "") return
    // The probe never contacts the host first: this placeholder must not
    // invent an online state or codecs. The real probed entry, if the probe
    // answers, replaces it below.
    var placeholder = {
      uuid: "", name: h, host: h, port: 8009, model: "",
      online: false, codecs: []
    }
    var copy = {}
    for (var key in manualDevices) {
      if (Object.prototype.hasOwnProperty.call(manualDevices, key)) copy[key] = manualDevices[key]
    }
    copy[h] = placeholder
    manualDevices = copy
    devices = mergeManualHosts(devices)
    // There is one probe process at a time; assigning command while running
    // does not restart it, so queue the host and drain it when the probe exits.
    var queued = []
    var already = false
    for (var i = 0; i < manualQueue.length; i++) {
      var item = String(manualQueue[i])
      if (item === h) { already = true; continue }
      queued.push(item)
    }
    if (!already) queued.push(h)
    manualQueue = queued
    startNextManualProbe()
  }

  // Forget a manually added receiver: without this a typo'd or dead host
  // stays pinned in the list until the plugin is reloaded.
  function removeManualHost(host) {
    var h = String(host || "").trim()
    if (h === "" || !Object.prototype.hasOwnProperty.call(manualDevices, h)) return
    var copy = {}
    for (var key in manualDevices) {
      if (Object.prototype.hasOwnProperty.call(manualDevices, key) && key !== h)
        copy[key] = manualDevices[key]
    }
    manualDevices = copy
    // Drop the queued probe too, or its result would re-register the host
    // the user just deleted (the stdout merge only refreshes known hosts).
    var queued = []
    for (var i = 0; i < manualQueue.length; i++) {
      if (String(manualQueue[i]) !== h) queued.push(manualQueue[i])
    }
    manualQueue = queued
    devices = mergeManualHosts(devices.filter(function(d) {
      return String(d.host || "") !== h
    }))
  }

  // Start the next queued manual probe when the process slot is free.
  function startNextManualProbe() {
    if (manualProc.running) return
    if (manualQueue.length === 0) return
    var host = String(manualQueue[0])
    manualQueue = manualQueue.slice(1)
    manualProc.command = [pythonPath, castEngine, "discovery", "--host", host]
    manualProc.running = true
  }

  // Rootless first-run dependency setup (bootstrap.py provision).
  function provisionDependencies() {
    if (provisionProc.running) return
    provisioning = true
    provisionFailed = false
    lastError = ""
    provisionProc.running = true
  }

  function runDoctor() {
    doctorReady = false
    if (!doctorProc.running) doctorProc.running = true
  }

  // --- session lifecycle (M2) -------------------------------------------

  function refreshSession() {
    if (!legacyTransport) return
    if (sessionBusy || statusProc.running) return
    statusProc.command = [pythonPath, sessionScript, "status"]
    statusProc.running = true
  }

  // --- monitor arranger (M4) --------------------------------------------
  function refreshDisplayRules() {
    if (displayRulesProc.running) return
    displayRulesProc.command = [pythonPath, displayScript, "rules"]
    displayRulesProc.running = true
  }

  // Ephemeral live apply (hyprctl eval; reverts on logout/restart).
  function applyDisplayRule(payload, force) {
    if (!payload) return
    if (displayApplyProc.running) {
      if (force) pendingRevertPayload = payload
      // Defense in depth: the previous run may still be winding down, so a
      // plain apply here could be dropped. Queue it; the process's onExited
      // applies it once displayBusy settles. A trial that already owns the
      // display keeps the old behaviour of dropping the underneath request.
      else if (pendingTrial === null && trialLayout === null) pendingApply = payload
      return
    }
    if (displayBusy && force !== true) return
    displayError = ""
    displayBusy = true
    displayApplyProc.command = [
      pythonPath, displayScript, "apply", "--rule", JSON.stringify(payload)
    ]
    displayApplyProc.running = true
  }

  // Apply a single-field change (display power) immediately instead of as an
  // M6 trial: turning a display off must stick, not silently revert after the
  // countdown. display_config.py still refuses to hide the last visible one.
  // A layout trial already owns the display, so fall back to the trial queue
  // rather than applying underneath it.
  function applyDisplayNow(payload) {
    if (!payload || displayBusy) return
    if (trialLayout || pendingTrial !== null) {
      beginDisplayTrial(payload)
      return
    }
    displayError = ""
    applyDisplayRule(payload)
  }

  // M6 trial: apply provisionally, then auto-revert unless kept.
  function startTrial(payload, previous) {
    trialLayout = {
      name: String(payload.name || ""),
      description: String(payload.description || ""),
      previous: previous || {}
    }
    trialRemaining = Math.max(3, trialSeconds)
    displayTrialTimer.restart()
    applyDisplayRule(payload)
  }

  // Called from displayApplyProc once the outstanding trial has been reverted.
  function startPendingTrial() {
    var next = pendingTrial
    if (!next) return
    pendingTrial = null
    startTrial(next.payload, next.previous)
  }

  function beginDisplayTrial(payload) {
    if (displayBusy || !payload || pendingTrial !== null) return
    if (trialLayout) {
      // Snapshotting live state here would capture the first trial's layout:
      // revert to its original baseline, then start the new trial from that.
      var outstanding = trialLayout
      var previous = outstanding.previous || {}
      pendingTrial = { payload: payload, previous: previous }
      trialLayout = null
      trialRemaining = 0
      displayTrialTimer.stop()
      if (!revertTrialLayout(outstanding)) startPendingTrial()
      return
    }
    var monitor = null
    for (var i = 0; i < monitors.length; i++) {
      if (String(monitors[i].name || "") === String(payload.name || "")) {
        monitor = monitors[i]
        break
      }
    }
    startTrial(payload, monitor
      ? Model.displayFieldsFor(monitor, displayRules)
      : {})
  }

  function keepDisplayTrial() {
    pendingTrial = null
    if (!trialLayout) return
    trialLayout = null
    trialRemaining = 0
    pendingRevertPayload = null
    displayTrialTimer.stop()
    notify(Model.tr(uiLanguage, "layout_kept"), "", "low")
  }

  // Returns false when there was nothing to apply, so the caller can continue
  // immediately instead of waiting for a process that will never start.
  function revertTrialLayout(trial) {
    if (!trial) return false
    var fields = trial.previous || {}
    if (String(fields.mode || "") === "") {
      notify(Model.tr(uiLanguage, "layout_reverted"), "", "low")
      return false
    }
    var payload = Model.displayRulePayload(
      { name: trial.name, description: trial.description }, fields)
    applyDisplayRule(payload, true)
    notify(Model.tr(uiLanguage, "layout_reverted"), "", "low")
    return true
  }

  function revertDisplayTrial() {
    if (!trialLayout) return
    var trial = trialLayout
    trialLayout = null
    trialRemaining = 0
    displayTrialTimer.stop()
    pendingTrial = null
    revertTrialLayout(trial)
  }

  // Apply and persist into monitors.lua (backed up + atomic).
  function saveDisplayRule(payload) {
    if (displayBusy || !payload) return
    pendingTrial = null
    if (trialLayout) keepDisplayTrial()
    displayError = ""
    displayBusy = true
    displaySaveProc.command = [
      pythonPath, displayScript, "save", "--rule", JSON.stringify(payload)
    ]
    displaySaveProc.running = true
  }

  // Compare recorded state with Hyprland reality: cleans stale sessions and
  // reports untracked HEADLESS-* outputs (never removes them automatically).
  function reconcileSession() {
    // Last line of defence: even a stray call must not let session.py touch
    // the daemon's output.
    if (!legacyTransport) return
    if (sessionBusy || reconcileProc.running) return
    reconcileOp = sessionOp
    reconcileProc.command = [pythonPath, sessionScript, "reconcile"]
    reconcileProc.running = true
  }

  // Returns true when the connect attempt actually started; false when refused
  // by an early-return guard (no device, busy, or an active session). The IPC
  // start handler relies on this to report failure instead of a false success.
  function connectDevice(device, options, retry) {
    if (!legacyTransport) {
      // The gate used to return before setting lastError, so the IPC start
      // handler answered with whatever stale error was standing. Record
      // the refusal like the other guarded paths record theirs.
      lastError = "Chromecast transport not active"
      return false
    }
    if (!device || sessionBusy) return false
    if (casting) {
      lastError = "Disconnect the active session first"
      return false
    }
    sessionOp = sessionOp + 1
    handlingDrop = false
    reconnectTimer.stop()
    var retrying = retry === true
    var opts = options || {}
    var cmd = [pythonPath, sessionScript, "create"]
    if (device.uuid) cmd.push("--device", String(device.uuid))
    if (device.host) cmd.push("--host", String(device.host))
    if (device.name) cmd.push("--device-name", String(device.name))
    if (opts.res) cmd.push("--res", String(opts.res))
    if (opts.fps) cmd.push("--fps", String(opts.fps))
    if (opts.bitrate) cmd.push("--bitrate", String(opts.bitrate))
    if (opts.codec) cmd.push("--codec", String(opts.codec))
    lastError = ""
    eventDetail = ""
    eventPhase = "starting"
    userInitiatedStop = false
    if (retrying) {
      pendingReconnectDevice = device
    } else {
      pendingReconnectDevice = null
      reconnectAttempts = 0
    }
    sessionBusy = true
    createProc.command = cmd
    createProc.running = true
    return true
  }

  // Shared failure cleanup for a create that produced no usable session:
  // the parsed ok:false branch and the abnormal-exit fallback must leave the
  // same state, or eventPhase sticks on "starting" forever.
  function handleCreateFailed(error) {
    lastError = error !== "" ? error : "Could not create the virtual monitor"
    eventPhase = ""
    notify(Model.tr(uiLanguage, "cast_failed"), lastError, "critical")
    if (pendingReconnectDevice !== null) scheduleReconnect()
    else reconnectAttempts = 0
    refreshMonitors()
    refreshSession()
  }

  // --- Google TV remote ------------------------------------------------
  // Open the remote against a discovered device (the DeviceRow remote button).
  function openRemote(device) {
    if (!device || String(device.host || "") === "") return
    // An in-flight pairing belongs to the previous target: cancel it before
    // swapping the host, or its late result could re-latch
    // pairingCodeNeeded under the new header.
    if (pairProc.running) cancelPairing()
    remoteTargetHost = String(device.host)
    remoteTargetName = String(device.name || "")
    remoteNotice = ""
    pairingActive = false
    pairingCodeNeeded = false
  }

  // Pair with the target TV: tv_remote.py emits `pairing_started` and then
  // waits for the code shown on the TV screen on stdin, so this process stays
  // alive while the panel collects the code (pairingCodeNeeded).
  function pairRemote() {
    if (remoteTargetHost === "" || pairProc.running) return
    pairingActive = true
    pairingCodeNeeded = false
    pairProc.command = [pythonPath, tvRemote, "pair", "--host", remoteTargetHost]
    pairProc.running = true
  }

  function submitPairingCode(code) {
    var value = String(code || "").trim()
    if (value === "" || !pairProc.running || !pairingCodeNeeded) return
    pairProc.write(value + "\n")
    pairingCodeNeeded = false
  }

  function cancelPairing() {
    if (pairProc.running) pairProc.signal("SIGTERM")
    pairingActive = false
    pairingCodeNeeded = false
  }

  // Dismiss the remote section: an in-flight pairing belongs to the target
  // being dismissed, so it is cancelled first; the target and notice clear,
  // and both remote send processes are stopped the way cancelPairing stops
  // pairProc (their watchdogs stop with them once the processes exit).
  function closeRemote() {
    cancelPairing()
    if (keyProc.running) keyProc.signal("SIGTERM")
    if (castRemoteProc.running) castRemoteProc.signal("SIGTERM")
    remoteTargetHost = ""
    remoteTargetName = ""
    remoteNotice = ""
  }

  // D-pad / Back / Home / Power over the Android TV Remote protocol.
  // One key at a time: keyProc is the busy gate, and a press arriving while
  // a send is in flight is dropped — say so instead of swallowing it.
  function sendRemoteKey(key) {
    if (remoteTargetHost === "") return
    if (keyProc.running) {
      remoteNotice = "previous key still sending"
      return
    }
    remoteNotice = ""
    keyProc.command = [pythonPath, tvRemote, "key", "--host", remoteTargetHost, String(key)]
    keyProc.running = true
  }

  // Volume / media keys over the Cast receiver (works for plain Chromecasts).
  // One command at a time: castRemoteProc is the busy gate, and a command
  // arriving while a send is in flight is dropped — say so instead of
  // swallowing it.
  function sendCastRemote(command) {
    if (remoteTargetHost === "") return
    if (castRemoteProc.running) {
      remoteNotice = "previous key still sending"
      return
    }
    remoteNotice = ""
    castRemoteProc.command = [pythonPath, castEngine, "remote", "--host", remoteTargetHost, String(command)]
    castRemoteProc.running = true
  }

  // Shared failure cleanup for a stop that produced no usable result: the
  // parsed ok:false branch and the abnormal-exit fallback must both release
  // the drop/reconnect state instead of stranding the UI.
  function handleStopFailed(error) {
    pendingReconnectDevice = null
    reconnectAttempts = 0
    lastError = error !== "" ? error : "Could not stop the session"
    userInitiatedStop = false
    handlingDrop = false
    notify(Model.tr(uiLanguage, "cast_failed"), lastError, "critical")
  }

  // A drop-policy removal failed while an auto-reconnect was promised. Keep the
  // target and retry instead of clearing the intent as a user stop failure.
  function handleDropRemoveFailed(error) {
    var device = pendingReconnectDevice
    handlingDrop = false
    userInitiatedStop = false
    lastError = error !== "" ? error : "Could not remove the virtual output"
    notify(Model.tr(uiLanguage, "cast_failed"), lastError, "critical")
    if (device === null) return
    pendingReconnectDevice = device
    scheduleReconnect()
  }

  // Returns true when teardown actually started; false when refused because a
  // session is already being created/removed or none is active. The IPC stop
  // handler relies on this so a refused stop does not set userInitiatedStop.
  function disconnect() {
    if (sessionBusy || activeSession === null) return false
    sessionOp = sessionOp + 1
    reconnectTimer.stop()
    pendingReconnectDevice = null
    handlingDrop = false
    reconnectAttempts = 0
    userInitiatedStop = true
    lastError = ""
    sessionBusy = true
    removeProc.command = [pythonPath, sessionScript, "remove"]
    removeProc.running = true
    return true
  }

  // M6: an unexpected receiver/network drop. Keep or remove the virtual output
  // per the user's preference, and reconnect when opted in.
  function handleUnexpectedDrop(detail) {
    sessionOp = sessionOp + 1
    var previous = activeSession || {}
    var device = Model.reconnectDeviceFromSession(previous)
    var target = Model.sessionTargetLabel(previous, devices)
    var shouldReconnect = autoReconnect && reconnectAttempts < 3 && device !== null
    var removeOutput = shouldReconnect || dropPolicy === "remove"
    pendingReconnectDevice = shouldReconnect ? device : null
    var updated = {}
    for (var key in previous) {
      if (Object.prototype.hasOwnProperty.call(previous, key)) updated[key] = previous[key]
    }
    updated.phase = "disconnected"
    updated.pid = 0
    updated.detail = String(detail || "")
    activeSession = updated
    eventPhase = "disconnected"
    stopEvents()
    handlingDrop = true
    lastError = ""
    if (shouldReconnect) {
      notify(Model.tr(uiLanguage, "tv_disconnected"),
        Model.tr(uiLanguage, "reconnecting_to") + " " + target, "critical")
      removeProc.command = [pythonPath, sessionScript, "remove"]
      sessionBusy = true
      removeProc.running = true
    } else if (removeOutput) {
      notify(Model.tr(uiLanguage, "tv_disconnected"),
        Model.tr(uiLanguage, "monitor_removed"), "critical")
      removeProc.command = [pythonPath, sessionScript, "remove"]
      sessionBusy = true
      removeProc.running = true
    } else {
      notify(Model.tr(uiLanguage, "tv_disconnected"),
        Model.tr(uiLanguage, "monitor_kept"), "normal")
      // Keep touches the same state file as create/remove: serialize it so a
      // reconnect cannot start underneath it.
      keepOp = sessionOp
      sessionBusy = true
      keepProc.command = [pythonPath, sessionScript, "keep"]
      keepProc.running = true
    }
  }

  // M6: idempotent teardown for plugin disable/remove or a manual IPC call.
  // Returns true when teardown actually started; false when refused because
  // a session operation or the teardown itself is already in flight, so the
  // IPC handler can report the refusal instead of a false success.
  function teardownSession() {
    if (sessionBusy || teardownProc.running) return false
    sessionOp = sessionOp + 1
    sessionBusy = true
    handlingDrop = false
    pendingReconnectDevice = null
    reconnectTimer.stop()
    reconnectAttempts = 0
    userInitiatedStop = true
    stopEvents()
    teardownProc.command = [pythonPath, sessionScript, "teardown"]
    teardownProc.running = true
    return true
  }

  function cleanupOrphan(name) {
    // GameStream owns its own HEADLESS outputs: a legacy cleanup would yank
    // the daemon's live stream. Refuse like connectDevice's transport gate
    // and record why, so the bar reports the refusal instead of leaving a
    // stale error standing for the IPC caller to repeat.
    if (!legacyTransport) {
      lastError = "Chromecast transport not active"
      return
    }
    if (sessionBusy || !name) return
    lastError = ""
    sessionBusy = true
    cleanupProc.command = [pythonPath, sessionScript, "cleanup", "--name", String(name)]
    cleanupProc.running = true
  }

  function startDiscovery() {
    if (!legacyTransport) return
    if (discoveryProc.running || !ready) return
    // Discovery only needs the Python modules; capture binaries are required
    // later, at cast time.
    if (!pythonOk) {
      lastError = "Missing Python dependencies — open Doctor"
      return
    }
    discovering = true
    discoveryHadError = false
    // A start is a fresh silent series — above all a manual "Search again"
    // after the silent cap must be able to retry. The reported-failure
    // counter persists across manual restarts so a browser that keeps
    // erroring still stops after its five attempts; it resets only after a
    // run that survived ten seconds.
    discoverySilentFailures = 0
    discoveryStartedAt = Date.now()
    discoveryProc.command = [pythonPath, castEngine, "discovery", "--watch"]
    discoveryProc.running = true
  }

  // --- M5 phase event stream --------------------------------------------
  // The engine writes JSONL phase events to its log; session.py follows only
  // this run's slice and re-emits them on stdout. The panel/service state is
  // therefore driven by events, not by polling session.json.
  function startEvents() {
    if (!legacyTransport) return
    if (eventsProc.running || activeSession === null) return
    if (String(activeSession.phase || "") === "disconnected") return
    eventPhase = String(activeSession.phase || "")
    eventsProc.command = [pythonPath, sessionScript, "events"]
    eventsProc.running = true
  }

  function stopEvents() {
    eventsRetries = 0
    if (eventsProc.running) eventsProc.running = false
  }

  function handlePhaseEvent(ev) {
    if (!ev || ev.type === "") return
    if (ev.phase === "" && ev.detail === "") return
    // A teardown is already clearing state; its engine's terminal idle is not
    // a receiver drop. Ignore any in-flight events until it completes.
    if (teardownProc.running) return
    var previous = activeSession || {}
    var prevPhase = String(previous.phase || "")
    if (ev.phase !== "") {
      // A healthy cast clears the error bar: a single recoverable stderr line
      // or one error-phase event must not pin it until the next connect.
      if (ev.phase === "casting") lastError = ""
      eventPhase = ev.phase
      if (ev.detail !== "") eventDetail = ev.detail
      var updated = {}
      for (var key in previous) {
        if (Object.prototype.hasOwnProperty.call(previous, key)) updated[key] = previous[key]
      }
      updated.phase = ev.phase
      if (ev.url !== "") updated.url = ev.url
      if (ev.detail !== "") updated.detail = ev.detail
      activeSession = updated
    }

    if (ev.phase === "casting" && prevPhase !== "casting") {
      reconnectAttempts = 0
      reconnectTimer.stop()
      pendingReconnectDevice = null
      notify(Model.tr(uiLanguage, "connected"), activeTarget, "normal")
      refreshMonitors()
    } else if (ev.phase === "error") {
      lastError = ev.detail !== "" ? ev.detail : Model.tr(uiLanguage, "cast_failed")
      notify(Model.tr(uiLanguage, "cast_failed"), lastError, "critical")
      Qt.callLater(root.reconcileSession)
      if (autoReconnect && reconnectAttempts < 3 && pendingReconnectDevice !== null)
        scheduleReconnect()
    } else if (ev.phase === "disconnected") {
      if (userInitiatedStop) {
        eventPhase = ""
        activeSession = null
        refreshMonitors()
        reconcileSession()
      } else {
        handleUnexpectedDrop(ev.detail)
      }
    } else if (ev.phase === "idle" || ev.phase === "stopped") {
      var wasCasting = prevPhase === "casting" || prevPhase === "starting"
      if (wasCasting && !userInitiatedStop) {
        handleUnexpectedDrop(ev.detail)
      } else {
        eventPhase = ""
        activeSession = null
        refreshMonitors()
        reconcileSession()
        // A reconnect attempt whose engine died before "casting" still owns a
        // pending target: keep retrying with backoff.
        if (autoReconnect && reconnectAttempts < 3 && pendingReconnectDevice !== null)
          scheduleReconnect()
      }
    }
  }

  function scheduleReconnect() {
    if (!autoReconnect || reconnectAttempts >= 3) {
      pendingReconnectDevice = null
      return
    }
    var device = pendingReconnectDevice
    if (!device) return
    if (reconnectTimer.running) return
    reconnectAttempts = reconnectAttempts + 1
    reconnectTimer.device = device
    reconnectTimer.interval = 3000 * reconnectAttempts
    reconnectTimer.restart()
    notify(Model.tr(uiLanguage, "auto_reconnect"), device.name, "low")
  }

  // --- M5 hotplug handling ----------------------------------------------
  function applyMonitors(list) {
    var previous = monitorNames
    monitors = list
    var names = []
    var physical = []
    for (var i = 0; i < list.length; i++) {
      var name = String(list[i].name || "")
      names.push(name)
      if (list[i].virtual !== true) physical.push(name)
    }
    monitorNames = names
    if (activeSession === null) return
    if (names.indexOf(String(activeSession.name || "")) < 0) {
      reconcileSession()
      return
    }
    // A physical hotplug must never break the virtual output: re-place it
    // adjacent to whatever display remains, without touching the stream.
    if (previous.length > 0) {
      var prevPhysical = []
      for (var j = 0; j < previous.length; j++) {
        if (String(previous[j]).indexOf("HEADLESS") !== 0) prevPhysical.push(String(previous[j]))
      }
      if (prevPhysical.sort().join(",") !== physical.sort().join(",")) scheduleRearrange()
    }
  }

  function scheduleRearrange() {
    if (!legacyTransport) return
    rearrangeTimer.restart()
  }

  function runRearrange() {
    if (!legacyTransport) return
    if (rearrangeProc.running) return
    rearrangeOp = sessionOp
    rearrangeProc.command = [pythonPath, sessionScript, "rearrange"]
    rearrangeProc.running = true
  }

  Component.onCompleted: {
    refreshMonitors()
    refreshDisplayRules()
    syncTransport()
    syncGameStream()
  }

  // The host daemon, started with the shell and stopped with it. If one is
  // already running (started by the user or a package unit), this instance
  // exits on the socket guard and the panel simply connects to the first.
  Process {
    id: daemonProc
    command: ["sh", root.daemonScript, "serve"]
    running: false
    stderr: StdioCollector {
      // Without this, a startup failure (no XDG_RUNTIME_DIR, a taken port,
      // no VAAPI) surfaced only as "host daemon exited (N)": the binary's
      // precise diagnostic was swallowed.
      onStreamFinished: {
        var text = String(this.text || "").trim()
        if (text === "") return
        var lines = text.split("\n")
        root.gsNotice = String(lines[lines.length - 1] || "").trim()
      }
    }
    onExited: (exitCode) => {
      if (exitCode !== 0) root.gsNotice = "host daemon exited (" + exitCode + ")"
      // A user-initiated stop, or the socket guard exiting because another
      // daemon already owns the ports, is not a failing binary.
      if (root.daemonUserStop || root.gsDaemonConnected) {
        root.daemonUserStop = false
        return
      }
      // A run that survived ten seconds was healthy: clear the budget so a
      // later crash starts a fresh series (same shape as the discovery
      // counters).
      if (root.daemonStartedAt > 0
          && Date.now() - root.daemonStartedAt > 10000) {
        root.daemonStartFailures = 0
        return
      }
      root.daemonStartFailures = root.daemonStartFailures + 1
      if (root.daemonStartFailures >= 5)
        root.lastError = "host daemon keeps exiting"
    }
  }

  // Streaming must not be interrupted by the desktop's idle/sleep timer:
  // hypridle locks or suspends after the idle timeout even though the user is
  // watching the TV. systemd-inhibit holds idle:sleep for the lifetime of the
  // command and releases it on any exit (including the shell being killed).
  Process {
    id: idleInhibitProc
    command: ["systemd-inhibit", "--what=idle:sleep",
              "--why=Omascreencast is casting", "--mode=block",
              "sleep", "infinity"]
    running: root.casting || root.gsActive && String(root.gsPhase) === "casting"
  }

  // --- GameStream daemon sockets ---------------------------------------
  Socket {
    id: gsEventSocket
    path: root.gsEventPath
    onConnectionStateChanged: {
      root.gsDaemonConnected = connected
      if (connected) {
        // A working connection proves the binary runs: clear the respawn
        // budget so a later crash starts a fresh series.
        root.daemonStartFailures = 0
        // A new daemon connection has its own default policy.
        root.gsSentDropPolicy = ""
        root.gsSyncDropPolicy()
        root.gsRefreshHost()
        // The event hub has no replay: ask the daemon whether it is still
        // streaming so a session interrupted by a transient drop is
        // restored from the status reply (see gsHandleReply).
        root.gsSendCommand({ command: "status" })
        // Recovery from a failed connection clears the stale connectivity
        // notices, the same way the control socket does. These are all the
        // connectivity strings the service writes (event-socket error,
        // control-socket error, the control watchdog's timeout, and the
        // daemon-exit notice matched by its exit-code prefix); the other
        // gsNotice values — ack/error details and pairing failures — are
        // action notices about a command the operator issued, so they are
        // left standing.
        if (root.gsNotice === "event socket unavailable"
            || root.gsNotice === "control socket unavailable"
            || root.gsNotice === "daemon did not respond; try again"
            || String(root.gsNotice).indexOf("host daemon exited (") === 0)
          root.gsNotice = ""
      } else {
        // The event socket is gone (daemon exited, crashed, or the retry
        // timer forced the socket closed). A terminal phase event may never
        // arrive after that, so retire the session card instead of pinning
        // a phantom "Stream session" until the next daemon startup.
        root.gsSession = ""
        root.gsPhase = ""
        root.gsDetail = ""
        root.gsSessionStartedAt = 0
      }
    }
    onError: {
      root.gsNotice = "event socket unavailable"
      // Never close the socket from inside its own error handler (same shell
      // crash as the control socket, see the comment there): gsEventRetry
      // does the recovery, including dropping gsDaemonConnected.
      gsEventRetry.restart()
    }
    parser: SplitParser {
      onRead: (line) => root.gsHandleEvent(line)
    }
  }

  Socket {
    id: gsControlSocket
    path: root.gsControlPath
    onConnectionStateChanged: {
      if (connected) {
        // A stale failure notice outlives the connection that caused it.
        if (root.gsNotice === "control socket unavailable") root.gsNotice = ""
        root.gsPumpControl()
      } else {
        root.gsResetControl()
      }
    }
    onError: {
      root.gsResetControl()
      // Never touch the socket here: Quickshell's own error handler is still
      // running and dereferences it afterwards, so disconnecting synchronously
      // crashes the whole shell. The retry timer does the cleanup instead.
      gsControlRetry.restart()
      // While the daemon is still starting its control socket does not exist
      // yet; the queue retries, so only warn once the daemon is up.
      if (root.gsDaemonConnected) root.gsNotice = "control socket unavailable"
    }
    parser: SplitParser {
      onRead: (line) => root.gsHandleReply(line)
    }
  }

  Timer {
    id: gsControlRetry
    interval: 500
    repeat: false
    onTriggered: {
      // Quickshell keeps a socket that errored after it connected, so setting
      // `connected` to true again would be a no-op on a dead socket. Force it
      // closed first, then let the disconnect settle before reconnecting.
      if (gsControlSocket.connected) {
        gsControlSocket.connected = false
        gsControlRetry.restart()
        return
      }
      root.gsPumpControl()
    }
  }

  // A daemon that never replies would latch gsControlBusy and stop the whole
  // command queue from draining. Give an in-flight command 90 s, then drop it
  // and tell the operator why nothing moved.
  Timer {
    id: gsControlWatchdog
    interval: 90000
    repeat: false
    running: root.gsControlBusy
    onTriggered: {
      if (!root.gsControlBusy) return
      // The daemon may still answer the original write after the timeout, so
      // the in-flight command is dropped, not requeued: requeueing it would
      // execute the command a second time when the late reply (or the retry
      // a user makes) arrives. The next queued command proceeds immediately.
      root.gsResetControl(false)
      root.gsPumpControl()
      root.gsNotice = "daemon did not respond; try again"
    }
  }

  Timer {
    interval: 3000
    repeat: true
    running: root.gsActive && !root.gsDaemonConnected
    onTriggered: root.gsConnect()
  }

  // A pending pairing request expires on the daemon after five minutes,
  // but the list only moves when an event arrives: re-poll while requests
  // are visible so a TTL-expired row — and its live Approve button — goes
  // away instead of lingering forever.
  Timer {
    interval: 30000
    repeat: true
    running: root.gsPairingRequests.length > 0
    onTriggered: root.gsRefreshHost()
  }

  // A dead event socket keeps `connected` true in Quickshell, so the 3 s
  // reconnect timer above would no-op forever and no event would ever arrive
  // again after a daemon restart. Mirror the control retry: force the socket
  // closed from a timer (never from its own onError), then reconnect once
  // the disconnect has settled.
  Timer {
    id: gsEventRetry
    interval: 500
    repeat: false
    onTriggered: {
      if (gsEventSocket.connected) {
        gsEventSocket.connected = false
        gsEventRetry.restart()
        return
      }
      root.gsDaemonConnected = false
      root.gsConnect()
    }
  }

  // Supervise the serving process rather than trusting this shell's child
  // handle. A daemon started before a shell restart is reparented, and one
  // stopped through the control socket may still be exiting: keep starting
  // until the socket answers, so start/stop can no longer strand the host.
  // The budget bounds a persistently failing binary: after five quick exits
  // the respawn stops and the surfaced lastError explains why the host is
  // down (a manual "Start host" still tries again, and a successful
  // connection clears the budget).
  Timer {
    interval: 1000
    repeat: true
    running: root.gsActive && !root.gsDaemonConnected && !daemonProc.running
      && root.daemonStartFailures < 5
    onTriggered: root.gsStartDaemon()
  }

  // --- dependency doctor: resolve deps, then start discovery -------------
  Process {
    id: doctorProc
    command: ["python3", root.bootstrap, "doctor"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var d = Model.parseDoctor(text)
        root.doctor = d
        root.doctorReady = true
        if (d.python) root.pythonPath = d.python
        root.ready = true
        if (d.pythonOk) {
          root.lastError = ""
          // GameStream is served by the daemon, not by the Chromecast engine;
          // discovery only runs while the Chromecast transport is selected
          // (M4-T7).
          if (root.transport === "chromecast") root.startDiscovery()
        } else {
          root.lastError = "Missing Python dependencies — open Doctor"
        }
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      // Abnormal exit (spawn failure, crash before any stdout): the stdout
      // handler never ran, so unblock the panel with the same null-safe
      // fallback instead of leaving "Checking dependencies…" forever.
      if (root.doctorReady) return
      root.doctor = {}
      root.doctorReady = true
      root.ready = true
      // The doctor's own stderr is the more specific reason; the generic
      // one covers a silent death.
      if (root.lastError === "") root.lastError = "dependency check failed"
      // Replicate the stdout handler's discovery-start decision on the
      // fallback report: pythonOk is false here, so startDiscovery refines
      // the error and keeps discovery gated exactly like a reported
      // missing-deps result; "Re-run" recovers once the check works.
      if (root.transport === "chromecast") root.startDiscovery()
    }
  }

  // --- rootless dependency provisioning --------------------------------
  Process {
    id: provisionProc
    command: ["python3", root.bootstrap, "provision"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.provisioning = false
        root.runDoctor()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.provisioning = false
        if (text.trim() !== "") {
          root.provisionFailed = true
          root.lastError = text.trim()
        }
      }
    }
    onExited: (exitCode) => {
      root.provisioning = false
      if (exitCode !== 0) root.provisionFailed = true
    }
  }

  // --- remote pairing (interactive; the code arrives on stdin) -----------
  Process {
    id: pairProc
    stdinEnabled: true
    stdout: SplitParser {
      onRead: function(line) {
        var ev = Model.parseRemoteEvent(line)
        if (ev.type === "pairing_started") {
          root.pairingCodeNeeded = true
        } else if (ev.type === "pairing_code_rejected") {
          root.pairingCodeNeeded = true
          root.notify(Model.tr(root.uiLanguage, "pair_failed"), ev.detail, "critical")
        } else if (ev.type === "pairing_result" && ev.ok) {
          root.pairingActive = false
          root.pairingCodeNeeded = false
          root.notify(Model.tr(root.uiLanguage, "remote_paired"),
                      ev.name !== "" ? ev.name : root.remoteTargetName, "normal")
        } else if (ev.type === "error") {
          root.pairingActive = false
          root.pairingCodeNeeded = false
          root.notify(Model.tr(root.uiLanguage, "pair_failed"), ev.detail, "critical")
        }
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      root.pairingActive = false
      root.pairingCodeNeeded = false
    }
  }

  // --- remote key sends (D-pad / back / home / power) --------------------
  Process {
    id: keyProc
    stdout: SplitParser {
      onRead: function(line) {
        var ev = Model.parseRemoteEvent(line)
        if (ev.type === "error") {
          if (ev.reason === "not_paired" || ev.reason === "unpaired") {
            root.notify(Model.tr(root.uiLanguage, "pair_first"), ev.detail, "critical")
          } else {
            root.notify(Model.tr(root.uiLanguage, "remote_unreachable"), ev.detail, "critical")
          }
        }
      }
    }
    onExited: {
      // The busy gate is keyProc.running itself; release the queued-press
      // hint once no send is in flight. A watchdog timeout message is left
      // standing so the reason the send was killed stays visible.
      if (root.remoteNotice === "previous key still sending") root.remoteNotice = ""
    }
  }

  // A hung tv_remote.py key send would latch the busy gate and silently
  // swallow every later press. Give one key 30 s, then kill it and say why,
  // mirroring the session-operation watchdogs.
  Timer {
    id: keySendWatchdog
    interval: 30000
    repeat: false
    running: keyProc.running
    onTriggered: {
      if (!keyProc.running) return
      keyProc.signal("SIGKILL")
      root.remoteNotice = "key send timed out"
    }
  }

  // Pairing waits on the TV for up to three codes (~120 s each): bound the
  // whole exchange, then kill the process and release the UI instead of
  // leaving an uncancellable pairing active forever.
  Timer {
    id: pairWatchdog
    interval: 380000
    repeat: false
    running: pairProc.running
    onTriggered: {
      if (!pairProc.running) return
      root.cancelPairing()
      root.remoteNotice = "pairing timed out"
    }
  }

  // --- remote volume / media keys over the Cast receiver -----------------
  Process {
    id: castRemoteProc
    stdout: SplitParser {
      onRead: function(line) {
        var ev = Model.parseRemoteEvent(line)
        if (ev.type === "error") {
          root.notify(Model.tr(root.uiLanguage, "remote_unreachable"), ev.detail, "critical")
        }
      }
    }
    onExited: {
      // The busy gate is castRemoteProc.running itself; release the
      // queued-press hint once no send is in flight, mirroring keyProc.
      if (root.remoteNotice === "previous key still sending") root.remoteNotice = ""
    }
  }

  // A hung pychromecast connect would latch the cast remote's busy gate and
  // silently brick volume / media keys for the whole shell session. Give one
  // remote command 30 s, then kill it and say why, mirroring keySendWatchdog.
  Timer {
    id: castRemoteWatchdog
    interval: 30000
    repeat: false
    running: castRemoteProc.running
    onTriggered: {
      if (!castRemoteProc.running) return
      castRemoteProc.signal("SIGKILL")
      root.remoteNotice = "key send timed out"
    }
  }

  // --- long-lived discovery browser (incremental JSONL snapshots) --------
  Process {
    id: discoveryProc
    stdout: SplitParser {
      onRead: function(line) {
        var ev = Model.parseDiscoveryEvent(line)
        if (ev.type === "discovery") {
          root.lastDiscoveryAt = Date.now()
          if (!ev.browsing) root.discoveryFailures = 0
          root.devices = root.mergeManualHosts(ev.devices)
          root.discovering = ev.browsing
          // The browser is healthy again: clear the error only when the
          // text is still exactly what discovery recorded, so a failure
          // belonging to a concurrent create/session op is never wiped
          // (the stderr collector is a generic passthrough, which is why
          // the exact recorded string is compared instead of clearing
          // unconditionally).
          if (root.discoveryErrorText !== ""
              && root.lastError === root.discoveryErrorText) root.lastError = ""
          root.discoveryErrorText = ""
        } else if (ev.type === "phase" && ev.phase === "error") {
          root.lastError = ev.detail
          root.discoveryErrorText = ev.detail
          root.discoveryHadError = true
          root.discoveryFailures = root.discoveryFailures + 1
          root.discovering = false
        }
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        if (text.trim() === "") return
        var output = text.trim()
        // A run that survived the ten-second health window was healthy: a
        // warning it printed during shutdown must not pin the user-facing
        // error — nothing would clear it, because the healthy exit path
        // below does not restart discovery, and a recovery snapshot only
        // clears what discovery itself recorded. Mirror onExited's health
        // criterion exactly; healthy-run output is logged, not surfaced.
        if (root.discoveryStartedAt > 0
            && Date.now() - root.discoveryStartedAt > 10000) {
          console.warn("omascreencast: discovery stderr: " + output)
          return
        }
        root.lastError = output
        root.discoveryErrorText = output
      }
    }
    onExited: {
      root.discovering = false
      // A run that survived ten seconds was healthy: clear both counters so
      // the next crash starts its bounded retry series from scratch.
      if (root.discoveryStartedAt > 0
          && Date.now() - root.discoveryStartedAt > 10000) {
        root.discoveryFailures = 0
        root.discoverySilentFailures = 0
      }
      if (restartDiscovery.pending) {
        restartDiscovery.pending = false
        restartDiscovery.restart()
      } else if (root.legacyTransport && root.ready && root.pythonOk) {
        // A browser that dies without ever emitting phase:error would leave
        // the device list frozen and stale forever, so retry any exit (not
        // only reported failures), bounded by the same cap and backoff.
        // A silent death (no phase:error) is counted separately, or a
        // browser that cannot even start would respawn every 5 s forever.
        if (root.discoveryHadError) {
          if (root.discoveryFailures < 5) {
            root.discoveryRetry.interval = Math.min(
              60000, 5000 * Math.pow(2, Math.max(0, root.discoveryFailures - 1)))
            root.discoveryRetry.restart()
          }
        } else {
          root.discoverySilentFailures = root.discoverySilentFailures + 1
          if (root.discoverySilentFailures < 5) {
            root.discoveryRetry.interval = 5000
            root.discoveryRetry.restart()
          } else {
            // Cap tripped with no error report to show: surface it, or the
            // device list would just freeze silently.
            root.lastError = "Discovery keeps exiting without a report"
          }
        }
      }
    }
  }

  Timer {
    id: discoveryRetry
    repeat: false
    onTriggered: root.startDiscovery()
  }

  Timer {
    id: restartDiscovery
    property bool pending: false
    interval: 150
    repeat: false
    onTriggered: root.startDiscovery()
  }

  // --- manual IP entry (mDNS-blocked / cross-VLAN receivers, R6) ---------
  Process {
    id: manualProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var ev = Model.parseDiscoveryEvent(text)
        if (ev.devices.length === 0) return
        var copy = {}
        for (var key in root.manualDevices) {
          if (Object.prototype.hasOwnProperty.call(root.manualDevices, key))
            copy[key] = root.manualDevices[key]
        }
        for (var i = 0; i < ev.devices.length; i++) {
          var host = String(ev.devices[i].host || "").trim()
          // Only refresh hosts that are still manually registered: a host
          // removed while its probe was running must not reappear.
          if (host !== "" && Object.prototype.hasOwnProperty.call(copy, host)) {
            // cast_engine's manual_device never contacts the host: it
            // always answers online=true with the default codec list. The
            // probe's response must not overwrite the honest placeholder
            // with that fabricated entry, so keep the row offline and
            // codec-less; the connect action still works with the typed
            // host because the engine is spawned with --host.
            var entry = ev.devices[i]
            copy[host] = {
              uuid: String(entry.uuid || ""),
              name: String(entry.name || host),
              host: host,
              port: Number(entry.port || 8009),
              model: String(entry.model || ""),
              online: false,
              codecs: []
            }
          }
        }
        root.manualDevices = copy
        root.devices = root.mergeManualHosts(root.devices)
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: root.startNextManualProbe()
  }

  // --- session processes (M2) -------------------------------------------
  Process {
    id: statusProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        if (root.sessionBusy) return
        var r = Model.parseSession(text)
        if (!r.ok) return
        root.activeSession = r.active
        if (!r.active) {
          root.eventPhase = ""
          return
        }
        var phase = String(r.active.phase || "")
        // A finished cast leaves phase "stopped"; a crashed engine leaves a
        // dead pid or a vanished output. Both converge automatically.
        if (phase === "disconnected") {
          root.eventPhase = "disconnected"
          root.stopEvents()
          if (r.outputPresent === false) root.reconcileSession()
          return
        }
        if (phase === "stopped"
            || ((phase === "starting" || phase === "casting")
                && (r.alive === false || r.outputPresent === false))) {
          root.reconcileSession()
        } else {
          root.startEvents()
        }
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
  }

  // A hung `session.py status` (wedged flock) would latch statusProc.running
  // forever, and refreshSession's busy gate would then refuse every later
  // poll for the rest of the shell session. Give one status poll 30 s, then
  // kill it, mirroring the other watchdogs. statusProc sets no latch of its
  // own (sessionBusy is untouched; the gate is running itself, which
  // releases on kill), and its stdout collector is harmless on an empty or
  // partial stream: parseSession returns ok:false and the handler returns.
  Timer {
    id: statusWatchdog
    interval: 30000
    repeat: false
    running: statusProc.running
    onTriggered: if (statusProc.running) statusProc.signal("SIGKILL")
  }

  Process {
    id: reconcileProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        // A newer create/remove owns the session now; applying this older
        // reconcile would overwrite its record with a stale (often empty)
        // one and blank the session card mid-start.
        if (root.reconcileOp !== root.sessionOp) return
        var r = Model.parseSession(text)
        root.activeSession = r.active
        root.sessionOrphans = r.orphans
        if (!r.ok && r.error !== "") root.lastError = r.error
        if (r.cleaned) root.refreshMonitors()
        if (r.active && String(r.active.phase || "") === "disconnected") {
          root.eventPhase = "disconnected"
          root.stopEvents()
        } else if (r.active) {
          root.startEvents()
        } else {
          root.eventPhase = ""
        }
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
  }

  Process {
    id: createProc
    stdout: StdioCollector {
      id: createStdout
      waitForEnd: true
      onStreamFinished: {
        var r = Model.parseSession(text)
        root.sessionBusy = false
        if (r.ok) {
          root.activeSession = r.active
          root.eventPhase = "starting"
          root.lastError = ""
          root.userInitiatedStop = false
          root.startEvents()
          root.refreshMonitors()
          root.refreshSession()
        } else {
          root.handleCreateFailed(r.error)
        }
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      // Defense in depth: a result already parsed and handled by the stdout
      // collector must not fire the failure path again, so only a run
      // without any stdout is a real failure (spawn failure, crash before
      // printing JSON), and it runs the same cleanup as the ok:false branch.
      if (root.sessionBusy && createStdout.text.trim() === "") {
        root.sessionBusy = false
        root.handleCreateFailed("")
      }
    }
  }

  Process {
    id: removeProc
    stdout: StdioCollector {
      id: removeStdout
      waitForEnd: true
      onStreamFinished: {
        var r = Model.parseSession(text)
        root.sessionBusy = false
        var reconnectDevice = root.pendingReconnectDevice
        var wasDrop = root.handlingDrop
        root.handlingDrop = false
        // session.py marks `stopped: true` when the engine itself stopped but
        // the virtual output could not be removed; Model.parseSession has no
        // field for it, so read it from the raw payload.
        var stopped = false
        try { stopped = JSON.parse(text).stopped === true } catch (e) {}
        if (r.ok) {
          root.activeSession = null
          root.eventPhase = ""
          root.stopEvents()
          root.userInitiatedStop = false
          if (reconnectDevice === null) {
            root.pendingReconnectDevice = null
            root.reconnectAttempts = 0
          }
          if (!wasDrop) {
            root.notify(Model.tr(root.uiLanguage, "disconnected"),
              root.deviceNickname !== "" ? root.deviceNickname : "Omascreencast", "normal")
          }
          if (r.warnings.length > 0) root.lastError = r.warnings.join("; ")
          if (reconnectDevice !== null) root.scheduleReconnect()
        } else if (stopped) {
          // The cast DID stop; only the output removal failed. Treat teardown
          // like success (with the same reconnect handling) and warn, instead
          // of the critical stop-failure path for a session that ended.
          root.activeSession = null
          root.eventPhase = ""
          root.stopEvents()
          root.userInitiatedStop = false
          if (reconnectDevice === null) {
            root.pendingReconnectDevice = null
            root.reconnectAttempts = 0
          }
          root.notify(Model.tr(root.uiLanguage, "disconnected"),
            "The virtual monitor could not be removed.", "normal")
          if (r.warnings.length > 0) root.lastError = r.warnings.join("; ")
          if (reconnectDevice !== null) root.scheduleReconnect()
        } else if (wasDrop && reconnectDevice !== null) {
          // An auto-reconnect drop could not remove the output: keep the
          // promised retry instead of abandoning it as a generic stop failure.
          root.handleDropRemoveFailed(r.error)
        } else {
          // The stop did not happen: a later receiver drop is genuine and must
          // still go through the configured drop policy.
          root.handleStopFailed(r.error)
        }
        root.refreshMonitors()
        root.reconcileSession()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      // Same guard as createProc: a stop whose result was already parsed by
      // the stdout collector must not be re-reported as a failure.
      if (root.sessionBusy && removeStdout.text.trim() === "") {
        // No parsable result: treat the stop as failed as well.
        root.sessionBusy = false
        if (root.handlingDrop && root.pendingReconnectDevice !== null)
          root.handleDropRemoveFailed("")
        else
          root.handleStopFailed("")
        root.refreshMonitors()
        root.reconcileSession()
      }
    }
  }

  Process {
    id: cleanupProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var r = Model.parseSession(text)
        root.sessionBusy = false
        if (!r.ok) root.lastError = r.error !== "" ? r.error : "Could not remove the output"
        root.refreshMonitors()
        root.reconcileSession()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      // Abnormal exit (crash/spawn failure, no stdout result): clear the
      // latch and surface the failure instead of ending silently.
      if (!root.sessionBusy) return
      root.sessionBusy = false
      root.lastError = "Could not remove the output"
    }
  }

  // M6: keep the virtual output after a receiver/network drop.
  Process {
    id: keepProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        // A newer connect/remove/drop owns the session now; its state must not
        // be overwritten with this stale disconnected record.
        if (root.keepOp !== root.sessionOp) return
        root.keepOp = -1
        root.sessionBusy = false
        root.handlingDrop = false
        var r = Model.parseSession(text)
        if (r.ok && r.active) {
          root.activeSession = r.active
          root.eventPhase = "disconnected"
        } else if (r.error !== "") {
          root.lastError = r.error
        }
        root.refreshMonitors()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      if (!(root.sessionBusy && root.keepOp === root.sessionOp)) return
      // Abnormal keep exit (crash/spawn failure, no stdout result): run the
      // same cleanup as the stdout path so drop state and the op guard cannot
      // be stranded, and surface the failure instead of failing silently.
      root.keepOp = -1
      root.sessionBusy = false
      root.handlingDrop = false
      root.lastError = "Could not keep the virtual output"
      root.notify(Model.tr(root.uiLanguage, "cast_failed"), root.lastError, "critical")
      root.refreshMonitors()
    }
  }

  // M6: idempotent teardown for plugin disable/remove or the IPC surface.
  Process {
    id: teardownProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var r = Model.parseSession(text)
        root.sessionBusy = false
        if (!r.ok) root.lastError = r.error !== "" ? r.error : "Could not tear down the session"
        root.activeSession = null
        root.eventPhase = ""
        root.stopEvents()
        root.pendingReconnectDevice = null
        root.handlingDrop = false
        root.userInitiatedStop = false
        root.reconnectAttempts = 0
        root.refreshMonitors()
        root.reconcileSession()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      // Abnormal exit (crash/spawn failure, no stdout result): clear the
      // latch and surface the failure instead of ending silently.
      if (!root.sessionBusy) return
      root.sessionBusy = false
      root.lastError = "Could not tear down the session"
    }
  }

  // A helper that hangs would latch sessionBusy forever, disabling every row
  // and button. Give each serialized session operation 90 s, then kill the
  // process so its normal exit path runs the failure cleanup. The bindings
  // re-arm on every new run and cancel themselves when the operation ends.
  Timer {
    id: createWatchdog
    interval: 90000
    running: root.sessionBusy && createProc.running
    onTriggered: if (createProc.running) createProc.signal("SIGKILL")
  }

  Timer {
    id: removeWatchdog
    interval: 90000
    running: root.sessionBusy && removeProc.running
    onTriggered: if (removeProc.running) removeProc.signal("SIGKILL")
  }

  Timer {
    id: keepWatchdog
    interval: 90000
    running: root.sessionBusy && keepProc.running
    onTriggered: if (keepProc.running) keepProc.signal("SIGKILL")
  }

  Timer {
    id: teardownWatchdog
    interval: 90000
    running: root.sessionBusy && teardownProc.running
    onTriggered: if (teardownProc.running) teardownProc.signal("SIGKILL")
  }

  Timer {
    id: cleanupWatchdog
    interval: 90000
    running: root.sessionBusy && cleanupProc.running
    onTriggered: if (cleanupProc.running) cleanupProc.signal("SIGKILL")
  }

  // --- monitor arranger (M4) --------------------------------------------
  Process {
    id: displayRulesProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var r = Model.parseDisplayRules(text)
        if (r.ok) {
          root.displayRules = r.rules
          if (root.displayError !== "" && r.error === "") root.displayError = ""
        } else if (r.error !== "") {
          root.displayError = r.error
        }
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.displayError = text.trim()
    }
  }

  Process {
    id: displayApplyProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var r = Model.parseDisplayRules(text)
        root.displayBusy = false
        if (!r.ok) {
          root.displayError = r.error !== "" ? r.error : "Could not apply the display layout"
          // A refused/failed apply never took effect, so do not "revert" it
          // and do not start a trial queued behind it.
          root.trialLayout = null
          root.trialRemaining = 0
          root.pendingTrial = null
          displayTrialTimer.stop()
        }
        root.refreshMonitors()
        root.refreshDisplayRules()
        var pending = root.pendingRevertPayload
        root.pendingRevertPayload = null
        if (pending !== null) root.applyDisplayRule(pending, true)
        else root.startPendingTrial()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.displayError = text.trim()
    }
    onExited: {
      if (root.displayBusy) root.displayBusy = false
      // Drain an apply queued while this run was still winding down; force
      // bypasses the (possibly not yet cleared) displayBusy gate.
      var queued = root.pendingApply
      root.pendingApply = null
      if (queued !== null) root.applyDisplayRule(queued, true)
    }
  }

  // Same watchdog as the session ops: a hung hyprctl apply would latch
  // displayBusy and freeze every layout control.
  Timer {
    id: displayApplyWatchdog
    interval: 90000
    running: displayApplyProc.running
    onTriggered: if (displayApplyProc.running) displayApplyProc.signal("SIGKILL")
  }

  // M6 layout trial countdown (auto-revert when it reaches zero).
  Timer {
    id: displayTrialTimer
    interval: 1000
    repeat: true
    onTriggered: {
      if (!root.trialLayout) return
      root.trialRemaining = root.trialRemaining - 1
      if (root.trialRemaining <= 0) root.revertDisplayTrial()
    }
  }

  Process {
    id: displaySaveProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var r = Model.parseDisplayRules(text)
        root.displayBusy = false
        if (!r.ok) {
          root.displayError = r.error !== "" ? r.error : "Could not save the display layout"
        } else if (r.preserved.length > 0) {
          // Expression-valued fields are never flattened; tell the user which
          // ones stayed untouched so the saved rule is not a surprise.
          root.notify(
            Model.tr(uiLanguage, "layout_expression_kept"),
            r.preserved.join(", "), "low")
        }
        root.refreshMonitors()
        root.refreshDisplayRules()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.displayError = text.trim()
    }
    onExited: {
      // Abnormal exit (crash/spawn failure, no stdout result): clear the
      // latch and surface the failure instead of ending silently.
      if (!root.displayBusy) return
      root.displayBusy = false
      root.displayError = "Could not save the display layout"
    }
  }

  // Same watchdog as the session ops: a hung save would latch displayBusy
  // and freeze every layout control.
  Timer {
    id: displaySaveWatchdog
    interval: 90000
    running: displaySaveProc.running
    onTriggered: if (displaySaveProc.running) displaySaveProc.signal("SIGKILL")
  }

  // --- live phase events (M5) -------------------------------------------
  Process {
    id: eventsProc
    stdout: SplitParser {
      onRead: function(line) {
        root.handlePhaseEvent(Model.parseSessionEvent(line))
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
    onExited: {
      // The follower ends on a terminal phase; if the engine is still alive
      // (e.g. the follower was restarted) retry a bounded number of times.
      if (root.activeSession !== null && !root.userInitiatedStop && root.casting) {
        if (root.eventsRetries < 3) {
          root.eventsRetries = root.eventsRetries + 1
          eventsRetry.restart()
        } else {
          // Retries exhausted: the engine is gone, so surface it and
          // reconcile instead of stranding the bar on "casting" forever.
          // (The outer guard keeps clean stops and post-drop terminal exits
          // out of this failure path.)
          root.lastError = Model.tr(root.uiLanguage, "cast_failed")
          root.reconcileSession()
        }
      }
    }
  }

  Timer {
    id: eventsRetry
    interval: 1000
    repeat: false
    onTriggered: root.startEvents()
  }

  // Re-place the virtual output after a physical hotplug (M5).
  Process {
    id: rearrangeProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        // Same staleness guard as the reconcile result: a rearrange that was
        // spawned before a create/remove must not overwrite the new session.
        if (root.rearrangeOp !== root.sessionOp) return
        var r = Model.parseSession(text)
        if (r.ok && r.active) root.activeSession = r.active
        else if (r.error !== "") root.lastError = r.error
        root.refreshMonitors()
      }
    }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (text.trim() !== "") root.lastError = text.trim()
    }
  }

  Timer {
    id: rearrangeTimer
    interval: 400
    repeat: false
    onTriggered: root.runRearrange()
  }

  // Elapsed-time ticker for the bar label (state only, no file polling).
  Timer {
    interval: 1000
    repeat: true
    running: root.activePhase === "casting"
    onTriggered: root.elapsedTick = root.elapsedTick + 1
  }

  // Auto-reconnect after a network drop (opt-in).
  Timer {
    id: reconnectTimer
    property var device: null
    repeat: false
    onTriggered: {
      if (!device) return
      if (root.casting) {
        // Already connected: the pending retry is moot.
        root.pendingReconnectDevice = null
        return
      }
      if (root.sessionBusy) {
        // Another operation owns the state file: re-arm with the same attempt
        // (no extra backoff consumed) instead of silently dropping the retry.
        reconnectTimer.interval = 3000
        reconnectTimer.restart()
        return
      }
      root.connectDevice(device, root.connectOptions(), true)
    }
  }

  // Desktop notifications reuse the shell's notification server.
  Process {
    id: notifyProc
    onExited: root.nextNotify()
  }

  // --- display enumeration ----------------------------------------------
  Process {
    id: monitorsProc
    command: ["hyprctl", "monitors", "all", "-j"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyMonitors(Model.parseMonitors(text))
    }
  }

  // Keep the display list fresh while the shell runs; hyprctl is cheap and
  // hotplug is otherwise invisible to a closed panel.
  Timer {
    interval: 10000
    running: true
    repeat: true
    onTriggered: root.refreshMonitors()
  }

  // --- identify: a number on each physical output ------------------------
  //
  // The arranger can flash its cards, but that does not tell an operator
  // standing in front of the screens which output is which. These overlays
  // sit on every real output for a couple of seconds with its number and
  // name. They live in the service so they outlive the popup that asked for
  // them and can be triggered from a keybind.
  property bool identifyActive: false

  function identify() {
    identifyActive = true
    identifyTimer.restart()
  }

  Timer {
    id: identifyTimer
    interval: 2000
    repeat: false
    onTriggered: root.identifyActive = false
  }

  component IdentifyOverlay: PanelWindow {
    id: overlay

    property int number: 0
    property var targetScreen: null

    screen: targetScreen
    visible: root.identifyActive && targetScreen !== null
    color: "transparent"
    anchors { top: true; left: true; bottom: true; right: true }
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
    WlrLayershell.namespace: "omascreencast-identify"
    mask: Region {}

    Rectangle {
      id: badge
      anchors.centerIn: parent
      width: Math.min(overlay.width, overlay.height) * 0.3
      height: width
      radius: width / 2
      color: "#e6000000"
      border.width: 4
      border.color: "#4a9eff"

      Column {
        anchors.centerIn: parent
        spacing: 4

        Text {
          anchors.horizontalCenter: parent.horizontalCenter
          text: overlay.number
          color: "white"
          font.pixelSize: Math.round(badge.width * 0.42)
          font.bold: true
        }

        Text {
          anchors.horizontalCenter: parent.horizontalCenter
          text: overlay.targetScreen ? String(overlay.targetScreen.name || "") : ""
          color: "white"
          font.pixelSize: Math.round(badge.width * 0.09)
        }
      }
    }
  }

  IdentifyOverlay {
    number: 1
    targetScreen: Quickshell.screens.length > 0 ? Quickshell.screens[0] : null
  }
  IdentifyOverlay {
    number: 2
    targetScreen: Quickshell.screens.length > 1 ? Quickshell.screens[1] : null
  }
  IdentifyOverlay {
    number: 3
    targetScreen: Quickshell.screens.length > 2 ? Quickshell.screens[2] : null
  }
  IdentifyOverlay {
    number: 4
    targetScreen: Quickshell.screens.length > 3 ? Quickshell.screens[3] : null
  }

  // --- IPC surface for keybinds and scripts (M5) ------------------------
  IpcHandler {
    // Prefixed with the plugin id: a generic target collides with any other
    // plugin defining the same name in this shell instance.
    target: "tech.alatcerdas.omascreencast"

    function identify(): string {
      root.identify()
      return "ok"
    }

    function start(payloadJson: string): string {
      try {
        var payload = payloadJson ? JSON.parse(payloadJson) : ({})
        var device = null
        if (payload && (payload.uuid || payload.host)) device = payload
        else {
          for (var i = 0; i < root.devices.length; i++) {
            if (root.devices[i].online !== false) { device = root.devices[i]; break }
          }
        }
        if (!device) {
          root.refreshDevices()
          return JSON.stringify({ ok: false, error: "no Chromecast device available" })
        }
        var opts = root.connectOptions()
        if (payload.res) opts.res = payload.res
        if (payload.fps) opts.fps = payload.fps
        if (payload.bitrate) opts.bitrate = payload.bitrate
        if (payload.codec) opts.codec = payload.codec
        if (!root.connectDevice(device, opts)) {
          return JSON.stringify({ ok: false, error: root.lastError || "connect refused" })
        }
        return JSON.stringify({ ok: true, state: "connecting" })
      } catch (e) {
        return JSON.stringify({ ok: false, error: String(e) })
      }
    }

    function stop(): string {
      if (!root.disconnect()) {
        var busy = root.sessionBusy
        return JSON.stringify({
          ok: false,
          error: busy ? "session busy" : "no active session"
        })
      }
      return JSON.stringify({ ok: true, state: "stopping" })
    }

    function teardown(): string {
      if (!root.teardownSession())
        return JSON.stringify({ ok: false, error: "session busy" })
      return JSON.stringify({ ok: true, state: "tearing-down" })
    }

    function status(): string {
      return JSON.stringify({
        ok: true,
        state: root.barState,
        language: root.uiLanguage,
        active: root.activeSession,
        elapsed: root.castElapsedSeconds,
        monitors: root.monitorCount,
        devices: root.deviceCount,
        trial: root.trialActive,
        dropPolicy: root.dropPolicy
      })
    }

    function refresh(): string {
      root.refreshMonitors()
      root.refreshDevices()
      root.refreshDisplayRules()
      root.refreshSession()
      return "ok"
    }
  }
}
