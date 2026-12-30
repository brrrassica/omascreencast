.pragma library

// omascreencast — pure view-model helpers shared by Panel.qml and the service.
//
// Keeps JSON -> UI mapping testable without a live shell. Grows through M1–M4
// as hyprctl / discovery payloads are parsed.

// Parse the JSON array emitted by `hyprctl monitors all -j`.
function parseMonitors(raw) {
  var list = []
  try {
    var monitors = JSON.parse(raw)
    for (var i = 0; i < monitors.length; i++) {
      var m = monitors[i]
      list.push({
        id: Number(m.id || 0),
        name: String(m.name || ""),
        description: String(m.description || ""),
        make: String(m.make || ""),
        model: String(m.model || ""),
        width: Number(m.width || 0),
        height: Number(m.height || 0),
        refreshRate: Number(m.refreshRate || 0),
        x: Number(m.x || 0),
        y: Number(m.y || 0),
        scale: Number(m.scale || 1),
        transform: Number(m.transform || 0),
        disabled: m.disabled === true,
        focused: m.focused === true,
        mirrorOf: m.mirrorOf === undefined || m.mirrorOf === null
          ? "none" : String(m.mirrorOf),
        availableModes: m.availableModes instanceof Array ? m.availableModes.map(String) : [],
        virtual: String(m.name || "").indexOf("HEADLESS") === 0
      })
    }
    // hyprctl reports the mirrored monitor's numeric id; translate it to the
    // output name the arranger and persisted monitor rules use.
    var namesById = {}
    for (var j = 0; j < list.length; j++) namesById[String(list[j].id)] = list[j].name
    for (var k = 0; k < list.length; k++) {
      var mirror = list[k].mirrorOf
      if (mirror === "none" || mirror === "") list[k].mirrorOf = ""
      else if (Object.prototype.hasOwnProperty.call(namesById, mirror))
        list[k].mirrorOf = namesById[mirror]
    }
  } catch (e) {
    console.warn("omascreencast: parseMonitors failed: " + e)
  }
  return list
}

// Parse the discovery payload emitted by scripts/cast_engine.py discovery.
// Accepts either a JSON array or a JSON string of one.
function parseDevices(raw) {
  var list = []
  try {
    var devices = typeof raw === "string" ? JSON.parse(raw) : raw
    if (!(devices instanceof Array)) return list
    for (var i = 0; i < devices.length; i++) {
      var d = devices[i]
      list.push({
        uuid: String(d.uuid || ""),
        name: String(d.name || ""),
        host: String(d.host || ""),
        port: Number(d.port || 8009),
        model: String(d.model || ""),
        online: d.online === true,
        codecs: d.codecs instanceof Array ? d.codecs : []
      })
    }
  } catch (e) {
    console.warn("omascreencast: parseDevices failed: " + e)
  }
  return list
}

// Parse one JSONL line from `cast_engine.py discovery` (one-shot or --watch).
// Returns { type, phase, detail, devices } with safe defaults so a malformed
// line never throws in the panel.
function parseDiscoveryEvent(raw) {
  var result = { type: "", phase: "", detail: "", devices: [], browsing: false }
  try {
    var msg = JSON.parse(String(raw || ""))
    if (!msg || typeof msg !== "object") return result
    result.type = String(msg.type || "")
    result.phase = String(msg.phase || "")
    result.detail = String(msg.detail || "")
    result.browsing = msg.browsing === true
    if (msg.devices instanceof Array) result.devices = parseDevices(msg.devices)
  } catch (e) {
    console.warn("omascreencast: parseDiscoveryEvent failed: " + e)
  }
  return result
}

// Parse the JSON emitted by scripts/tv_remote.py and the `remote` subcommand
// of scripts/cast_engine.py. Returns a safe shape so a malformed line never
// throws in QML, and dynamic strings stay length-bounded.
function parseRemoteEvent(raw) {
  var result = { type: "", phase: "", detail: "", reason: "", name: "", host: "", key: "", ok: false }
  try {
    var msg = JSON.parse(String(raw || ""))
    if (!msg || typeof msg !== "object") return result
    result.type = String(msg.type || "").slice(0, 64)
    result.phase = String(msg.phase || "").slice(0, 64)
    result.detail = String(msg.detail || "").slice(0, 300)
    result.reason = String(msg.reason || "").slice(0, 64)
    result.name = String(msg.name || "").slice(0, 120)
    result.host = String(msg.host || "").slice(0, 120)
    result.key = String(msg.key || "").slice(0, 64)
    result.ok = msg.ok === true
  } catch (e) {
    console.warn("omascreencast: parseRemoteEvent failed: " + e)
  }
  return result
}

// Parse the JSON emitted by scripts/session.py (status / create / remove /
// reconcile). Returns a safe shape so a malformed line never throws in QML.
function parseSession(raw) {
  var result = {
    ok: false,
    active: null,
    error: "",
    cleaned: false,
    reasons: [],
    orphans: [],
    warnings: [],
    alive: false,
    outputPresent: true
  }
  try {
    var d = JSON.parse(String(raw || ""))
    if (!d || typeof d !== "object") return result
    result.ok = d.ok !== false
    result.error = String(d.error || "")
    result.cleaned = d.cleaned === true
    result.reasons = d.reasons instanceof Array ? d.reasons.map(String) : []
    result.orphans = d.orphans instanceof Array ? d.orphans.map(String) : []
    result.warnings = d.warnings instanceof Array ? d.warnings.map(String) : []
    result.alive = d.alive === true
    // Only an explicit false is a missing output; null means "could not check".
    result.outputPresent = d.outputPresent !== false
    if (d.active && typeof d.active === "object") {
      var a = d.active
      result.active = {
        name: String(a.name || a.output || ""),
        deviceUuid: String(a.deviceUuid || a.device || ""),
        deviceName: String(a.deviceName || ""),
        deviceHost: String(a.deviceHost || ""),
        url: String(a.url || ""),
        port: Number(a.port || 0),
        codec: String(a.codec || ""),
        res: String(a.res || ""),
        position: String(a.position || ""),
        scale: Number(a.scale || 1),
        phase: String(a.phase || ""),
        pid: Number(a.pid || 0),
        startedAt: String(a.startedAt || ""),
        stoppedAt: String(a.stoppedAt || ""),
        detail: String(a.detail || "")
      }
    }
  } catch (e) {
    console.warn("omascreencast: parseSession failed: " + e)
  }
  return result
}

// Human label for the receiver a session is casting to, preferring the name
// recorded at create time and falling back to the live discovery list.
function sessionTargetLabel(session, devices) {
  if (!session) return ""
  var name = String(session.deviceName || "")
  if (name !== "") return name
  var uuid = String(session.deviceUuid || "")
  var host = String(session.deviceHost || "")
  var list = devices instanceof Array ? devices : []
  for (var i = 0; i < list.length; i++) {
    var d = list[i]
    if ((uuid !== "" && String(d.uuid || "") === uuid) ||
        (host !== "" && String(d.host || "") === host)) {
      return String(d.name || d.host || "")
    }
  }
  return host !== "" ? host : uuid
}

// True when the active session targets the given discovered device. A manual
// host (no uuid) is matched by its IP.
function sessionMatchesDevice(session, device) {
  if (!session || !device) return false
  var uuid = String(session.deviceUuid || "")
  var devUuid = String(device.uuid || "")
  if (uuid !== "" && devUuid !== "") return uuid === devUuid
  var host = String(session.deviceHost || "")
  var devHost = String(device.host || "")
  return host !== "" && host === devHost
}

// Enter-key routing for the panel cursor. Keeping the decision here makes the
// pointer/keyboard parity for #76 (confirm), #79 (dropped device) and #83
// (layout trial) testable without a live Quickshell session.
function keyboardActivation(state) {
  var input = state || {}
  var section = String(input.focusSection || "")
  var index = Number(input.selectedIndex || 0)
  var confirm = input.confirmDisconnect === true
  var trial = input.trialActive === true
  var service = input.hasService === true
  var device = input.device || null

  if (section === "confirm") {
    // A refused stop (busy session) must not leave the dialog stranded open
    // behind an Enter that silently does nothing: ignore activation while
    // busy, matching the disabled dialog buttons.
    if (input.sessionBusy === true) return { action: "none" }
    if (!confirm) return { action: "none" }
    return index === 0 ? { action: "confirm" } : { action: "cancel" }
  }
  if (section === "trial") {
    if (!service || !trial) return { action: "none" }
    return index === 0 ? { action: "keepTrial" } : { action: "revertTrial" }
  }
  if (section === "remote") {
    if (!service || input.remoteOpen !== true) return { action: "none" }
    return { action: "remoteKey", index: index }
  }
  if (section !== "devices" || !service || !device) return { action: "none" }

  // Ctrl+Return on a device row opens the TV remote, mirroring the row's
  // remote button (which is not gated on a busy session either).
  if (input.openRemote === true && service && device)
    return { action: "openRemote", device: device }

  var active = input.active === true
  // Mirror the mouse path: no row can act while a session operation is in
  // flight, and non-active rows are disabled while another session is active.
  if (input.sessionBusy === true) return { action: "none" }
  if (active && input.disconnected === true)
    return { action: "reconnect", device: device }
  if (active && confirm) return { action: "confirm" }
  if (active) return { action: "requestDisconnect", device: device }
  if (input.sessionActive === true) return { action: "none" }
  return { action: "connect", device: device }
}

// Suffix for a virtual output row: " → Sony Bravia" when it is the cast target.
function monitorSessionLabel(monitor, session, devices) {
  if (!monitor || !session) return ""
  if (String(session.name || "") !== String(monitor.name || "")) return ""
  var target = sessionTargetLabel(session, devices)
  return target !== "" ? " → " + target : ""
}

// Short uppercase phase label for the bar icon tooltip / hero.
function sessionPhaseLabel(session) {
  if (!session || String(session.name || "") === "") return ""
  var phase = String(session.phase || "")
  if (phase === "casting") return "CASTING"
  if (phase === "starting") return "CONNECTING"
  if (phase === "stopped") return "STOPPED"
  return phase !== "" ? phase.toUpperCase() : "ACTIVE"
}

// Parse the JSON emitted by scripts/bootstrap.py doctor.
// --- GameStream daemon (M4) ------------------------------------------------
// The daemon writes one JSON object per line on its event socket and one reply
// per command on its control socket. These parsers are total: an unknown or
// malformed line returns null/invalid rather than throwing, so a newer daemon
// cannot crash an older panel.

function parseDaemonEvent(raw) {
  try {
    var e = JSON.parse(String(raw || ""))
    if (!e || typeof e !== "object") return null
    var kind = String(e.event || "")
    if (kind === "phase") {
      return {
        kind: kind,
        session: String(e.session || ""),
        phase: String(e.phase || ""),
        detail: String(e.detail || "")
      }
    }
    if (kind === "pairing_pending") {
      return {
        kind: kind,
        id: String(e.id || ""),
        name: String(e.name || ""),
        address: String(e.address || "")
      }
    }
    if (kind === "pairing_result") {
      return { kind: kind, id: String(e.id || ""), ok: e.ok === true }
    }
    if (kind === "session_request") {
      return { kind: kind, mode: String(e.mode || ""), appid: Number(e.appid || 0) }
    }
  } catch (err) {}
  return null
}

// Panel-visible fields of a daemon reply row, normalized like parseDaemonEvent
// so an entry missing keys cannot render "undefined" in the panel or send an
// "undefined" id back to the daemon. Null/non-object entries are dropped.
function normalizePendingList(entries) {
  var out = []
  if (!(entries instanceof Array)) return out
  var seen = {}
  for (var i = 0; i < entries.length; i++) {
    var e = entries[i]
    if (!e || typeof e !== "object") continue
    var id = String(e.id || "")
    // A duplicated id would render two rows for one request — two PIN
    // fields fighting for focus and a double approve — so keep the first.
    if (seen[id] === true) continue
    seen[id] = true
    out.push({
      id: id,
      name: String(e.name || ""),
      address: String(e.address || "")
    })
  }
  return out
}

// The client rows the panel reads: name, fingerprint and the unpair id.
function normalizeClientList(entries) {
  var out = []
  if (!(entries instanceof Array)) return out
  for (var i = 0; i < entries.length; i++) {
    var e = entries[i]
    if (!e || typeof e !== "object") continue
    out.push({
      id: String(e.id || ""),
      name: String(e.name || ""),
      fingerprint: String(e.fingerprint || "")
    })
  }
  return out
}

// The doctor rows the panel reads: ok flag plus the failing check's label.
function normalizeCheckList(entries) {
  var out = []
  if (!(entries instanceof Array)) return out
  for (var i = 0; i < entries.length; i++) {
    var e = entries[i]
    if (!e || typeof e !== "object") continue
    out.push({
      ok: e.ok === true,
      name: String(e.name || ""),
      detail: String(e.detail || "")
    })
  }
  return out
}

function parseDaemonReply(raw) {
  try {
    var r = JSON.parse(String(raw || ""))
    if (!r || typeof r !== "object") return { kind: "invalid" }
    var kind = String(r.reply || "")
    if (kind === "pairing_list") {
      return { kind: kind, pending: normalizePendingList(r.pending) }
    }
    if (kind === "clients") {
      return { kind: kind, clients: normalizeClientList(r.clients) }
    }
    if (kind === "doctor") {
      return {
        kind: kind,
        ok: r.ok === true,
        checks: normalizeCheckList(r.checks)
      }
    }
    if (kind === "ack") {
      return { kind: kind, ok: r.ok === true, detail: String(r.detail || "") }
    }
    if (kind === "error") return { kind: kind, detail: String(r.detail || "") }
    // The status reply carries flags and counts only — no output name or
    // phase (the session identity lives in the daemon's persisted
    // session.json record). Surface the streaming flag so an event-socket
    // reconnect can restore the session card.
    if (kind === "status")
      return { kind: kind, streaming: r.streaming === true, status: r }
    return { kind: "invalid" }
  } catch (err) {
    return { kind: "invalid" }
  }
}

// --- settings migration (M4-T6) -------------------------------------------
// The GameStream caps are the server's, not user choices (D14): the client
// requests a mode and the host clamps it. These are the values the host
// enforces, shown so the panel and the daemon cannot drift.
var GAMESTREAM_CAPS = {
  width: 3840, height: 2160, fps: 60, fpsAbove1080p: 30, bitrateMbps: 25
}

function gamestreamCapsLabel() {
  return GAMESTREAM_CAPS.width + "x" + GAMESTREAM_CAPS.height + " max · "
    + GAMESTREAM_CAPS.fps + " fps up to 1080p, " + GAMESTREAM_CAPS.fpsAbove1080p
    + " fps above · " + GAMESTREAM_CAPS.bitrateMbps + " Mbps"
}

// Normalise stored settings for the 0.2.0 transport split.
//
// A pre-0.2.0 install has no `transport` key, and the manifest default would
// otherwise silently move an existing Chromecast user to GameStream. If any
// Chromecast-only setting was customised, keep that transport; otherwise adopt
// the new default. Unknown keys are preserved so a newer shell can add its own.
function migrateSettings(values) {
  var v = values || {}
  var out = {}
  for (var key in v) {
    if (Object.prototype.hasOwnProperty.call(v, key)) out[key] = v[key]
  }
  var transport = String(out.transport || "")
  if (transport !== "gamestream" && transport !== "chromecast") {
    var customised =
      String(out.deviceNickname || "") !== "" ||
      String(out.codec || "auto") !== "auto" ||
      (out.resolution !== undefined && String(out.resolution) !== "1920x1080@60") ||
      (out.fps !== undefined && Number(out.fps) !== 30) ||
      (out.bitrateMbps !== undefined && Number(out.bitrateMbps) !== 6) ||
      String(out.audio || "Off") !== "Off" ||
      out.autoReconnect === true ||
      String(out.dropPolicy || "keep") !== "keep"
    transport = customised ? "chromecast" : "gamestream"
  }
  out.transport = transport
  return out
}

function parseDoctor(raw) {
  var result = {
    ok: false,
    pythonOk: false,
    pipelineOk: false,
    missingBinaries: [],
    missingPython: [],
    venv: "",
    venvExists: false,
    venvReady: false,
    python: "python3",
    streamPort: 0,
    fastPath: "",
    firewallRule: ""
  }
  try {
    var d = JSON.parse(String(raw || ""))
    if (!d || typeof d !== "object") return result
    result.ok = d.ok === true
    result.pythonOk = d.pythonOk === true
    result.pipelineOk = d.pipelineOk === true
    result.missingBinaries = d.missingBinaries instanceof Array ? d.missingBinaries : []
    result.missingPython = d.missingPython instanceof Array ? d.missingPython : []
    result.venv = String(d.venv || "")
    result.venvExists = d.venvExists === true
    result.venvReady = d.venvReady === true
    result.python = String(d.python || "python3")
    result.streamPort = Number(d.streamPort || 0)
    result.fastPath = String(d.fastPath || "")
    result.firewallRule = String(d.firewallRule || "")
  } catch (e) {
    console.warn("omascreencast: parseDoctor failed: " + e)
  }
  return result
}

// Human label for a discovered device: name plus host, since mDNS names are
// often generic and the IP is what the user recognises.
function deviceLabel(device) {
  if (!device) return ""
  var name = String(device.name || "")
  var host = String(device.host || "")
  if (name === "") return host
  if (host === "" || name === host) return name
  return name + " · " + host
}

// Short codec summary for a device, e.g. "HEVC · H.264".
function deviceCodecLabel(device) {
  if (!device || !(device.codecs instanceof Array) || device.codecs.length === 0) return "H.264"
  var names = { hevc: "HEVC", h264: "H.264", vp9: "VP9", av1: "AV1" }
  var out = []
  for (var i = 0; i < device.codecs.length; i++) {
    var key = String(device.codecs[i])
    out.push(names[key] !== undefined ? names[key] : key.toUpperCase())
  }
  return out.join(" · ")
}

// Human label for a monitor: name plus resolution, with a network badge for
// virtual (HEADLESS-*) outputs.
function monitorLabel(monitor) {
  if (!monitor) return ""
  var name = String(monitor.name || "")
  var res = Number(monitor.width) > 0 && Number(monitor.height) > 0
    ? monitor.width + "×" + monitor.height : ""
  if (res === "") return name
  return name + " · " + res
}

// ---------------------------------------------------------------------------
// M4 — monitor arranger helpers
// ---------------------------------------------------------------------------

// `hyprctl` reports available modes as "1920x1080@60.00Hz"; monitors.lua wants
// "1920x1080@60". Unknown/edge forms are returned unchanged so the UI never
// silently invents a mode.
function normalizeMode(raw) {
  var mode = String(raw || "").trim()
  if (mode === "" || mode === "preferred" || mode === "highres" || mode === "highrr") return mode
  var m = mode.match(/^(\d+x\d+@\d+(?:\.\d+)?)Hz$/)
  if (!m) return mode
  var parts = m[1].split("@")
  var hz = Number(parts[1])
  if (!isFinite(hz)) return m[1]
  return parts[0] + "@" + String(Math.round(hz * 1000) / 1000)
}

// Hyprland's headless backend accepts arbitrary modes even though `hyprctl`
// lists only the native 1920x1080@60 in `availableModes` (Spike D). Offer the
// known-good modes for virtual outputs in addition to whatever hyprctl reports;
// physical displays keep using only their reported modes.
var VIRTUAL_MODE_FALLBACKS = ["1920x1080@60", "1600x900@60", "1280x720@60"]

function isVirtualMonitor(monitor) {
  if (!monitor) return false
  return monitor.virtual === true || String(monitor.name || "").indexOf("HEADLESS") === 0
}

// Modes suitable for the per-display dropdown.
function monitorModes(monitor) {
  var out = []
  var seen = {}
  var raw = monitor && monitor.availableModes instanceof Array ? monitor.availableModes : []
  if (isVirtualMonitor(monitor)) raw = raw.concat(VIRTUAL_MODE_FALLBACKS)
  for (var i = 0; i < raw.length; i++) {
    var mode = normalizeMode(raw[i])
    if (mode !== "" && seen[mode] === undefined) { seen[mode] = true; out.push(mode) }
  }
  return out
}

// Parse `display_config.py rules` / `save` JSON into a safe shape.
function parseDisplayRules(raw) {
  var result = { ok: false, config: "", rules: [], error: "", preserved: [] }
  try {
    var d = JSON.parse(String(raw || ""))
    if (!d || typeof d !== "object") return result
    result.ok = d.ok === true
    result.config = String(d.config || "")
    result.error = String(d.error || "")
    // Fields left as expressions by `save` (e.g. a dynamic scale).
    result.preserved = d.preserved instanceof Array ? d.preserved.map(String) : []
    var rules = d.rules instanceof Array ? d.rules : []
    for (var i = 0; i < rules.length; i++) {
      var r = rules[i] || {}
      var fields = {}
      var f = r.fields && typeof r.fields === "object" ? r.fields : {}
      for (var key in f) {
        if (Object.prototype.hasOwnProperty.call(f, key)) fields[key] = f[key]
      }
      result.rules.push({
        output: String(r.output || fields.output || ""),
        fields: fields,
        nonLiteral: r.nonLiteral instanceof Array ? r.nonLiteral.map(String) : []
      })
    }
  } catch (e) {
    console.warn("omascreencast: parseDisplayRules failed: " + e)
  }
  return result
}

// Stable persistence selector, mirroring display_config.py.
function monitorSelector(monitor) {
  if (!monitor) return ""
  var description = String(monitor.description || "").trim()
  if (description !== "") return "desc:" + description
  return String(monitor.name || "")
}

// Find the persisted rule for a monitor (by name or desc: selector).
function displayRuleFor(monitor, rules) {
  if (!monitor) return null
  var name = String(monitor.name || "")
  var selector = monitorSelector(monitor)
  var list = rules instanceof Array ? rules : []
  for (var i = 0; i < list.length; i++) {
    var output = String(list[i].output || "")
    if (output !== "" && (output === name || output === selector)) return list[i]
  }
  return null
}

// The mode Hyprland is currently using, mapped onto an advertised mode string
// when possible ("1920x1080@60.00Hz" -> "1920x1080@60").
function currentMode(monitor) {
  var modes = monitorModes(monitor)
  var width = Number(monitor && monitor.width || 0)
  var height = Number(monitor && monitor.height || 0)
  var hz = Number(monitor && monitor.refreshRate || 60)
  for (var i = 0; i < modes.length; i++) {
    var m = modes[i].match(/^(\d+)x(\d+)@(\d+(?:\.\d+)?)$/)
    if (!m) continue
    if (Number(m[1]) === width && Number(m[2]) === height
        && Math.abs(Number(m[3]) - hz) < 0.5) return modes[i]
  }
  if (width > 0 && height > 0)
    return String(width) + "x" + String(height) + "@"
      + String(Math.round(hz * 1000) / 1000)
  return ""
}

// Effective literal fields for a monitor. Live `hyprctl` state is authoritative
// (so an ephemeral Apply is reflected when the user then drags the display);
// the persisted rule only supplies a fallback when hyprctl omits a value.
function displayFieldsFor(monitor, rules) {
  if (!monitor) return {}
  var rule = displayRuleFor(monitor, rules)
  var fields = rule && rule.fields ? rule.fields : {}
  var mirror = String(monitor.mirrorOf || "none")
  return {
    mode: currentMode(monitor) || String(fields.mode || "preferred"),
    position: String(monitor.x || 0) + "x" + String(monitor.y || 0),
    scale: Number(monitor.scale || fields.scale || 1),
    transform: Number(monitor.transform || 0),
    disabled: monitor.disabled === true,
    mirror: mirror === "none" ? "" : mirror
  }
}

function transformLabel(transform) {
  var t = Number(transform || 0)
  if (t === 1) return "90°"
  if (t === 2) return "180°"
  if (t === 3) return "270°"
  return "Normal"
}

// Logical width/height (layout pixels) for canvas geometry.
function monitorLogicalSize(monitor) {
  var scale = Number(monitor && monitor.scale || 1)
  if (!isFinite(scale) || scale <= 0) scale = 1
  var width = Math.round(Number(monitor && monitor.width || 0) / scale)
  var height = Math.round(Number(monitor && monitor.height || 0) / scale)
  // 90°/270° transforms swap the logical axes; canvas bounds, overlap and
  // snapping must use the rotated rectangle.
  var transform = Number(monitor && monitor.transform || 0)
  if (transform % 2 === 1) {
    var swapped = width
    width = height
    height = swapped
  }
  return { width: width, height: height }
}

// Bounding box of the current (or previewed) layout.
function arrangementBounds(monitors) {
  var list = monitors instanceof Array ? monitors : []
  if (list.length === 0) return { minX: 0, minY: 0, maxX: 1, maxY: 1, width: 1, height: 1 }
  var minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity
  for (var i = 0; i < list.length; i++) {
    var size = monitorLogicalSize(list[i])
    var x = Number(list[i].x || 0)
    var y = Number(list[i].y || 0)
    minX = Math.min(minX, x)
    minY = Math.min(minY, y)
    maxX = Math.max(maxX, x + size.width)
    maxY = Math.max(maxY, y + size.height)
  }
  return {
    minX: minX, minY: minY, maxX: maxX, maxY: maxY,
    width: Math.max(1, maxX - minX), height: Math.max(1, maxY - minY)
  }
}

// Names of displays whose logical rectangles overlap (arrangement warning).
function overlappingDisplays(monitors) {
  var list = monitors instanceof Array ? monitors : []
  var pairs = []
  for (var i = 0; i < list.length; i++) {
    if (list[i].disabled === true) continue
    var a = monitorLogicalSize(list[i])
    for (var j = i + 1; j < list.length; j++) {
      if (list[j].disabled === true) continue
      var iName = String(list[i].name || "")
      var jName = String(list[j].name || "")
      var iMirror = String(list[i].mirrorOf || "")
      var jMirror = String(list[j].mirrorOf || "")
      if (iMirror === jName || jMirror === iName) continue
      var b = monitorLogicalSize(list[j])
      var ax = Number(list[i].x || 0), ay = Number(list[i].y || 0)
      var bx = Number(list[j].x || 0), by = Number(list[j].y || 0)
      if (ax < bx + b.width && bx < ax + a.width && ay < by + b.height && by < ay + a.height)
        pairs.push([iName, jName])
    }
  }
  return pairs
}

// Snap a dragged display's top-left to another display's edges.
function snapPosition(monitor, x, y, monitors, threshold) {
  var list = monitors instanceof Array ? monitors : []
  var limit = Number(threshold || 16)
  var size = monitorLogicalSize(monitor)
  var bestX = Number(x), bestY = Number(y)
  var bestDx = limit + 1, bestDy = limit + 1
  for (var i = 0; i < list.length; i++) {
    if (list[i] === monitor || String(list[i].name) === String(monitor && monitor.name)) continue
    var other = monitorLogicalSize(list[i])
    var ox = Number(list[i].x || 0), oy = Number(list[i].y || 0)
    var xCandidates = [ox, ox + other.width, ox - size.width]
    var yCandidates = [oy, oy + other.height, oy - size.height]
    for (var a = 0; a < xCandidates.length; a++) {
      var dx = Math.abs(Number(x) - xCandidates[a])
      if (dx <= limit && dx < bestDx) { bestDx = dx; bestX = xCandidates[a] }
    }
    for (var b = 0; b < yCandidates.length; b++) {
      var dy = Math.abs(Number(y) - yCandidates[b])
      if (dy <= limit && dy < bestDy) { bestDy = dy; bestY = yCandidates[b] }
    }
  }
  return { x: Math.round(bestX), y: Math.round(bestY) }
}

// Split a Hyprland mode string ("1920x1080@60") into its parts. Keyword modes
// ("preferred", "highres", "highrr", "auto") return null.
function parseMode(mode) {
  var match = String(mode || "").trim().match(/^(\d+)x(\d+)@(\d+(?:\.\d+)?)$/)
  if (!match) return null
  return {
    width: Number(match[1]),
    height: Number(match[2]),
    refresh: Number(match[3])
  }
}

// Rebuild a literal mode string from a resolution ("1920x1080") and rate.
function modeFor(resolution, refresh) {
  var res = String(resolution || "").trim()
  var rate = Number(refresh)
  if (!isFinite(rate) || rate <= 0) return res
  if (parseMode(res) !== null) return res
  if (res === "" || res === "preferred" || res === "highres" || res === "highrr"
      || res === "auto") return res
  return res + "@" + String(Math.round(rate * 1000) / 1000)
}

// "1920x1080@60" -> "1920x1080"; keywords pass through unchanged.
function resolutionOf(mode) {
  var parsed = parseMode(mode)
  return parsed ? parsed.width + "x" + parsed.height : String(mode || "")
}

// "1920x1080@60" -> 60; keyword modes report 60 as a safe default.
function refreshOf(mode) {
  var parsed = parseMode(mode)
  return parsed ? parsed.refresh : 60
}

// Human label for a resolution: "1920 × 1080".
function resolutionLabel(resolution) {
  var parts = String(resolution || "").split("x")
  if (parts.length !== 2) return String(resolution || "")
  return parts[0] + " × " + parts[1]
}

// Inverse of resolutionLabel for ComboBox currentText round-trips.
function resolutionFromLabel(label) {
  return String(label || "").replace(/\s*×\s*/g, "x")
}

// Distinct resolutions advertised by a monitor, current mode first when it is
// missing from the advertised list (e.g. a headless output).
function resolutionChoices(monitor, mode) {
  var out = []
  var seen = {}
  var modes = monitorModes(monitor)
  for (var i = 0; i < modes.length; i++) {
    var res = resolutionOf(modes[i])
    if (res !== "" && seen[res] === undefined) { seen[res] = true; out.push(res) }
  }
  var current = resolutionOf(mode)
  if (current !== "" && seen[current] === undefined) out.unshift(current)
  if (out.length === 0) out.push("preferred")
  return out
}

// Refresh rates available for one resolution, ascending.
function refreshChoices(monitor, mode) {
  var resolution = resolutionOf(mode)
  var out = []
  var seen = {}
  var modes = monitorModes(monitor)
  for (var i = 0; i < modes.length; i++) {
    var parsed = parseMode(modes[i])
    if (!parsed) continue
    if (parsed.width + "x" + parsed.height !== resolution) continue
    if (seen[parsed.refresh] === undefined) {
      seen[parsed.refresh] = true
      out.push(parsed.refresh)
    }
  }
  var current = parseMode(mode)
  if (current && seen[current.refresh] === undefined) out.push(current.refresh)
  if (out.length === 0) out.push(current ? current.refresh : 60)
  out.sort(function(a, b) { return a - b })
  return out
}

var SCALE_CHOICES = [0.75, 1, 1.25, 1.5, 1.75, 2, 2.5, 3]

// Scale values for the dropdown, keeping an unusual current value visible.
function scaleChoices(scale) {
  var out = SCALE_CHOICES.slice()
  var current = Number(scale || 1)
  if (out.indexOf(current) < 0) out.unshift(current)
  return out
}

function scaleLabel(scale) {
  return String(Math.round(Number(scale || 1) * 100)) + "%"
}

function scaleFromLabel(label) {
  var percent = Number(String(label || "").replace("%", "").trim())
  return isFinite(percent) && percent > 0 ? percent / 100 : 1
}

// Transform 0-3 rendered as an orientation phrase, like the reference UI.
function orientationLabel(transform) {
  var t = Number(transform || 0) % 4
  if (t === 1) return "Portrait 90°"
  if (t === 2) return "Landscape 180°"
  if (t === 3) return "Portrait 270°"
  return "Landscape 0°"
}

// True when a monitor mirrors another output.
function isMirroring(monitor) {
  var mirror = String(monitor && monitor.mirrorOf || "none")
  return mirror !== "" && mirror.toLowerCase() !== "none"
}

// JSON payload handed to display_config.py apply/save.
function displayRulePayload(monitor, fields) {
  var f = fields || {}
  return {
    name: String(monitor && monitor.name || ""),
    description: String(monitor && monitor.description || ""),
    mode: String(f.mode || ""),
    position: String(f.position || ""),
    scale: Number(f.scale !== undefined ? f.scale : 1),
    transform: Number(f.transform || 0),
    disabled: f.disabled === true,
    mirror: String(f.mirror || "")
  }
}

// ---------------------------------------------------------------------------
// M5 — service-driven state, bar widget labels, and i18n
// ---------------------------------------------------------------------------

// Parse one JSONL line emitted by `session.py events` (the engine's phase
// stream). Returns a safe shape so a malformed line never throws in QML.
function parseSessionEvent(raw) {
  var result = { type: "", phase: "", detail: "", url: "", device: "" }
  try {
    var msg = JSON.parse(String(raw || ""))
    if (!msg || typeof msg !== "object") return result
    result.type = String(msg.type || "")
    result.phase = String(msg.phase || "")
    result.detail = String(msg.detail || "")
    result.url = String(msg.url || "")
    result.device = String(msg.device || "")
  } catch (e) {
    console.warn("omascreencast: parseSessionEvent failed: " + e)
  }
  return result
}

// ISO-8601 timestamp (written by session.py) -> epoch milliseconds. Returns 0
// for an empty/unparseable value so the caller can fall back gracefully.
function parseTimestamp(value) {
  var text = String(value || "").trim()
  if (text === "") return 0
  var parsed = Date.parse(text)
  return isFinite(parsed) ? parsed : 0
}

// Seconds since the cast started, or 0 when the session has no timestamp.
function sessionElapsedSeconds(session, nowMs) {
  if (!session) return 0
  var started = parseTimestamp(session.startedAt)
  if (started <= 0) return 0
  var now = Number(nowMs)
  if (!isFinite(now) || now <= 0) now = Date.now()
  return Math.max(0, Math.floor((now - started) / 1000))
}

// Compact elapsed label: "0:42", "12:07", "1h 02m".
function formatElapsed(seconds) {
  var total = Math.max(0, Math.floor(Number(seconds || 0)))
  if (total >= 3600) {
    var hours = Math.floor(total / 3600)
    var minutes = Math.floor((total % 3600) / 60)
    return hours + "h " + (minutes < 10 ? "0" : "") + minutes + "m"
  }
  var mins = Math.floor(total / 60)
  var secs = total % 60
  return mins + ":" + (secs < 10 ? "0" : "") + secs
}

// The single bar-widget state, derived from service state. Precedence is
// deliberate: a visible error beats everything, then the session phase, then
// an in-flight action, then discovery, and idle last.
function barState(state) {
  var s = state || {}
  if (String(s.lastError || "") !== "") return "error"
  var session = s.activeSession
  if (session) {
    var phase = String(session.phase || "")
    if (phase === "casting") return "casting"
    if (phase === "starting") return "connecting"
    if (phase === "disconnected") return "disconnected"
    // A terminal daemon phase (GameStream) keeps the session object alive:
    // without this branch it fell through to idle instead of showing the
    // error state.
    if (phase === "error") return "error"
  }
  if (s.sessionBusy === true) return "connecting"
  if (s.discovering === true) return "discovering"
  return "idle"
}

// The device to reconnect to, reconstructed from the recorded session. Used by
// the auto-reconnect path after a network drop when discovery may be empty.
function reconnectDeviceFromSession(session) {
  if (!session) return null
  var uuid = String(session.deviceUuid || "")
  var host = String(session.deviceHost || "")
  if (uuid === "" && host === "") return null
  return {
    uuid: uuid,
    host: host,
    name: String(session.deviceName || host || uuid),
    port: Number(session.port || 8009),
    model: "",
    online: true,
    codecs: []
  }
}

var _TRANSLATIONS = {
  en: {
    searching: "Searching…",
    idle: "Idle",
    connecting: "Connecting…",
    casting: "Casting",
    casting_to: "Casting to",
    disconnecting: "Disconnecting…",
    connected: "Connected to",
    disconnected: "Disconnected",
    session_ended: "Cast ended",
    cast_failed: "Cast failed",
    auto_reconnect: "Reconnecting to",
    use_tv: "Use TV as monitor",
    disconnect: "Disconnect",
    confirm_disconnect: "Disconnect and remove the virtual monitor?",
    no_devices: "No Chromecast devices found.",
    setup_required: "Missing Python dependencies.",
    displays: "displays",
    devices: "devices",
    layout_kept: "Layout kept",
    layout_expression_kept: "Expression left as-is",
    layout_reverted: "Layout reverted",
    layout_trial: "Layout trial",
    trial_hint: "Keep this layout before it reverts automatically.",
    keep_layout: "Keep",
    revert_layout: "Revert",
    tv_disconnected: "TV connection lost",
    monitor_kept: "Virtual monitor kept — reconnect when the TV is back.",
    monitor_removed: "The virtual monitor was removed.",
    reconnecting_to: "Reconnecting to",
    reconnect: "Reconnect",
    drop_policy: "On TV disconnect",
    drop_keep: "Keep monitor",
    drop_remove: "Remove monitor",
    pair_remote: "Pair",
    pairing: "Pairing…",
    pairing_code_hint: "Enter the code shown on the TV",
    pairing_code_submit: "Confirm",
    pairing_failed_pin: "Pairing failed — check the PIN",
    waiting_for_tv: "Waiting for TV…",
    remote_paired: "Remote paired",
    pair_failed: "Remote pairing failed",
    pair_first: "Pair the remote with this TV first",
    remote_unreachable: "TV not reachable",
    remote_hint: "D-pad needs an Android/Google TV; volume and play keys work over Cast.",
    gamestream: "GameStream",
    chromecast: "Chromecast",
    transport: "Transport",
    daemon_connected: "Host daemon connected",
    daemon_offline: "Host daemon not running",
    pairing_request: "Pairing request",
    pin: "PIN",
    approve: "Approve",
    decline: "Decline",
    paired_clients: "Paired clients",
    no_paired_clients: "No paired clients",
    unpair: "Unpair",
    stream_session: "Stream session",
    gs_idle: "Idle",
    gs_doctor: "Host checks",
    retry: "Retry"
  },
  id: {
    searching: "Mencari…",
    idle: "Menganggur",
    connecting: "Menghubungkan…",
    casting: "Menyiarkan",
    casting_to: "Menyiarkan ke",
    disconnecting: "Memutuskan…",
    connected: "Terhubung ke",
    disconnected: "Terputus",
    session_ended: "Siaran berakhir",
    cast_failed: "Siaran gagal",
    auto_reconnect: "Menghubungkan ulang ke",
    use_tv: "Pakai TV sebagai monitor",
    disconnect: "Putuskan",
    confirm_disconnect: "Putuskan dan hapus monitor virtual?",
    no_devices: "Tidak ada perangkat Chromecast ditemukan.",
    setup_required: "Dependensi Python belum lengkap.",
    displays: "layar",
    devices: "perangkat",
    layout_kept: "Tata letak disimpan",
    layout_expression_kept: "Ekspresi dibiarkan apa adanya",
    layout_reverted: "Tata letak dikembalikan",
    layout_trial: "Uji tata letak",
    trial_hint: "Pertahankan tata letak ini sebelum dikembalikan otomatis.",
    keep_layout: "Pertahankan",
    revert_layout: "Kembalikan",
    tv_disconnected: "Koneksi TV terputus",
    monitor_kept: "Monitor virtual dipertahankan — sambungkan lagi saat TV kembali.",
    monitor_removed: "Monitor virtual dihapus.",
    reconnecting_to: "Menghubungkan ulang ke",
    reconnect: "Sambungkan lagi",
    drop_policy: "Saat TV terputus",
    drop_keep: "Pertahankan monitor",
    drop_remove: "Hapus monitor",
    pair_remote: "Sambungkan",
    pairing: "Menyambungkan…",
    pairing_code_hint: "Masukkan kode yang tampil di TV",
    pairing_code_submit: "Konfirmasi",
    pairing_failed_pin: "Penyambungan gagal — periksa PIN",
    waiting_for_tv: "Menunggu TV…",
    remote_paired: "Remote tersambung",
    pair_failed: "Penyambungan remote gagal",
    pair_first: "Sambungkan remote dengan TV ini dulu",
    remote_unreachable: "TV tidak dapat dihubungi",
    remote_hint: "D-pad butuh TV Android/Google; tombol volume dan putar bekerja lewat Cast.",
    gamestream: "GameStream",
    chromecast: "Chromecast",
    transport: "Transport",
    daemon_connected: "Daemon host terhubung",
    daemon_offline: "Daemon host tidak berjalan",
    pairing_request: "Permintaan penyambungan",
    pin: "PIN",
    approve: "Setujui",
    decline: "Tolak",
    paired_clients: "Klien tersambung",
    no_paired_clients: "Belum ada klien tersambung",
    unpair: "Putuskan",
    stream_session: "Sesi siaran",
    gs_idle: "Menganggur",
    gs_doctor: "Pemeriksaan host",
    retry: "Coba lagi"
  }
}

// Translate a UI key. Unknown keys fall through unchanged so a missing string
// is visible in development instead of silently blank.
function tr(lang, key) {
  var code = String(lang || "en")
  if (code === "auto") code = "en"
  var table = _TRANSLATIONS[code] || _TRANSLATIONS.en
  var value = table[String(key || "")]
  return value !== undefined ? value : String(key || "")
}
