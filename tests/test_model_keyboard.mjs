// Keyboard-activation routing regression tests (#76, #79, #83).
// Model.js is a QML .pragma library, so evaluate its pure functions in a VM
// with the pragma stripped; no Quickshell or Hyprland session is needed.
import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = fs.readFileSync(new URL("../Model.js", import.meta.url), "utf8")
  .replace(/^\.pragma library\s*/, "");
const sandbox = {};
vm.createContext(sandbox);
vm.runInContext(
  `${source}\n;this.keyboardActivation = keyboardActivation;`
  + `this.normalizePendingList = normalizePendingList;`
  + `this.barState = barState;`
  + `this.parseDaemonReply = parseDaemonReply;`,
  sandbox,
);

// Build values inside the sandbox realm: Model.js checks `instanceof Array`,
// which is false for an array created in this module's separate VM realm
// (in QML everything shares one realm, so the production path is unaffected).
function inSandbox(expression) {
  return vm.runInContext(expression, sandbox);
}

function decide(overrides = {}) {
  return sandbox.keyboardActivation({
    focusSection: "devices",
    selectedIndex: 0,
    confirmDisconnect: false,
    trialActive: false,
    hasService: true,
    device: { uuid: "tv-1" },
    active: false,
    disconnected: false,
    sessionActive: false,
    sessionBusy: false,
    ...overrides,
  });
}

test("#76: disconnect confirmation is reachable from the cursor", () => {
  assert.equal(decide({ active: true, confirmDisconnect: true }).action, "confirm");
  assert.equal(
    decide({
      focusSection: "confirm", selectedIndex: 0, confirmDisconnect: true,
    }).action,
    "confirm",
  );
  assert.equal(
    decide({
      focusSection: "confirm", selectedIndex: 1, confirmDisconnect: true,
    }).action,
    "cancel",
  );
  assert.equal(decide({ focusSection: "confirm" }).action, "none");
});

test("#79: a dropped active device reconnects instead of asking to disconnect", () => {
  const result = decide({
    active: true, disconnected: true, confirmDisconnect: true,
  });
  assert.equal(result.action, "reconnect");
  assert.deepEqual(result.device, { uuid: "tv-1" });
});

test("#83: trial Keep and Revert are both activatable by keyboard", () => {
  assert.equal(
    decide({ focusSection: "trial", selectedIndex: 0, trialActive: true }).action,
    "keepTrial",
  );
  assert.equal(
    decide({ focusSection: "trial", selectedIndex: 1, trialActive: true }).action,
    "revertTrial",
  );
  assert.equal(
    decide({ focusSection: "trial", selectedIndex: 0, trialActive: false }).action,
    "none",
  );
});

test("plain device rows keep their connect/disconnect behaviour", () => {
  assert.equal(decide().action, "connect");
  assert.equal(decide({ active: true }).action, "requestDisconnect");
  assert.equal(decide({ device: null }).action, "none");
  assert.equal(decide({ hasService: false }).action, "none");
});

test("#167: non-active rows are inert while a session is active or busy", () => {
  assert.equal(decide({ sessionActive: true }).action, "none");
  assert.equal(decide({ sessionBusy: true }).action, "none");
  // The active row may still disconnect or reconnect.
  assert.equal(
    decide({ active: true, sessionActive: true }).action, "requestDisconnect");
  assert.equal(
    decide({ active: true, disconnected: true, sessionActive: true }).action,
    "reconnect");
});

test("#167: a busy session blocks even the active row", () => {
  assert.equal(decide({ active: true, sessionBusy: true }).action, "none");
});

test("#audit: confirm is gated on a busy session", () => {
  assert.equal(
    decide({
      focusSection: "confirm", selectedIndex: 0, confirmDisconnect: true,
      sessionBusy: true,
    }).action,
    "none",
  );
  assert.equal(
    decide({
      focusSection: "confirm", selectedIndex: 1, confirmDisconnect: true,
      sessionBusy: true,
    }).action,
    "none",
  );
  // Without a busy session the dialog answers as before.
  assert.equal(
    decide({
      focusSection: "confirm", selectedIndex: 0, confirmDisconnect: true,
    }).action,
    "confirm",
  );
  assert.equal(
    decide({
      focusSection: "confirm", selectedIndex: 1, confirmDisconnect: true,
    }).action,
    "cancel",
  );
});

test("#audit: ctrl+enter opens the remote", () => {
  const result = decide({ openRemote: true });
  assert.equal(result.action, "openRemote");
  assert.deepEqual(result.device, { uuid: "tv-1" });
  assert.equal(decide({ openRemote: true, hasService: false }).action, "none");
});

test("#audit: normalizePendingList keeps the first of duplicated ids", () => {
  // The result objects live in the sandbox realm, so compare them through a
  // JSON round-trip: assert.deepEqual also rejects cross-realm prototypes.
  const plain = (value) => JSON.parse(JSON.stringify(value));
  const list = plain(sandbox.normalizePendingList(inSandbox(`[
    { id: "p1", name: "TV", address: "10.0.0.2" },
    { id: "p1", name: "TV (echo)", address: "10.0.0.2" },
    { id: "p2", name: "Phone", address: "10.0.0.3" },
    { id: "p2", name: "Phone", address: "10.0.0.3" },
  ]`)));
  assert.deepEqual(list, [
    { id: "p1", name: "TV", address: "10.0.0.2" },
    { id: "p2", name: "Phone", address: "10.0.0.3" },
  ]);
  // Malformed entries stay dropped and a repeated id keeps the first.
  assert.deepEqual(
    plain(sandbox.normalizePendingList(inSandbox(`[
      null,
      { id: "p3", name: "B", address: "c" },
      { id: "p3", name: "B", address: "c" },
      "junk",
    ]`))),
    [{ id: "p3", name: "B", address: "c" }],
  );
  assert.deepEqual(
    plain(sandbox.normalizePendingList("nope")),
    [],
  );
});

test("parseDaemonReply surfaces the status reply's streaming flag", () => {
  // Strings are realm-safe, so feed raw JSONL instead of cross-realm objects.
  const plain = (value) => JSON.parse(JSON.stringify(value));
  const live = plain(sandbox.parseDaemonReply(
    '{"reply":"status","hostname":"host","paired":true,'
    + '"paired_clients":2,"pending":1,"streaming":true,"drop_policy":"keep"}'));
  assert.equal(live.kind, "status");
  assert.equal(live.streaming, true);
  // An idle host reports streaming=false and must not restore a session.
  assert.equal(
    plain(sandbox.parseDaemonReply(
      '{"reply":"status","streaming":false}')).streaming,
    false,
  );
  // A missing flag is not a live session.
  assert.equal(
    plain(sandbox.parseDaemonReply('{"reply":"status"}')).streaming,
    false,
  );
  // Malformed lines stay invalid instead of throwing in the caller.
  assert.equal(plain(sandbox.parseDaemonReply("not json")).kind, "invalid");
  assert.equal(plain(sandbox.parseDaemonReply("")).kind, "invalid");
});

test("barState maps a terminal daemon error phase to the error state", () => {
  // barState is evaluated inside the sandbox (no cross-realm hazards: it
  // only reads properties and returns a string).
  const state = (s) => inSandbox(`barState(${JSON.stringify(s)})`);
  // A GameStream session that ended in the daemon's error phase keeps the
  // session object, and must show the bar's error state instead of idling.
  assert.equal(state({ activeSession: { phase: "error" } }), "error");
  // An explicit lastError already reports error; it still wins.
  assert.equal(
    state({ lastError: "boom", activeSession: { phase: "error" } }),
    "error",
  );
  // Healthy phases and empty state keep their existing labels.
  assert.equal(state({ activeSession: { phase: "casting" } }), "casting");
  assert.equal(state({ activeSession: { phase: "starting" } }), "connecting");
  assert.equal(
    state({ activeSession: { phase: "disconnected" } }),
    "disconnected",
  );
  assert.equal(state({}), "idle");
});
