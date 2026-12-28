"""Unit tests for discovery + capability parsing (M1).

These exercise the pure parsing helpers in ``scripts/cast_engine.py`` against
fixtures, so no network or live receiver is required.

Run with:  python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import importlib.util
import json
import logging
import shutil
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
FIXTURES = Path(__file__).resolve().parent / "fixtures"


def _load(name: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def _fixture(name: str) -> str:
    return (FIXTURES / name).read_text(encoding="utf-8")


class TxtParsingTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load("cast_engine")

    def test_avahi_quoted_form(self):
        props = self.cast.parse_txt('"id=abc" "md=Chromecast" "fn=Living Room"')
        self.assertEqual(props["id"], "abc")
        self.assertEqual(props["md"], "Chromecast")
        self.assertEqual(props["fn"], "Living Room")

    def test_zeroconf_nul_form(self):
        props = self.cast.parse_txt("id=abc\x00md=Chromecast")
        self.assertEqual(props, {"id": "abc", "md": "Chromecast"})

    def test_empty(self):
        self.assertEqual(self.cast.parse_txt(""), {})


class AvahiParsingTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load("cast_engine")

    def test_parses_fixture(self):
        devices = self.cast.parse_avahi(_fixture("avahi_googlecast.txt"))
        self.assertEqual(len(devices), 2)
        by_name = {d.name: d for d in devices}
        bravia = by_name["Living Room TV"]
        self.assertEqual(bravia.uuid, "0123456789abcdef")
        self.assertEqual(bravia.host, "192.168.0.80")
        self.assertEqual(bravia.port, 8009)
        self.assertEqual(bravia.model, "Living Room TV")
        self.assertTrue(bravia.online)
        self.assertEqual(bravia.codecs, ["h264"])

    def test_ignores_unresolved_and_garbage(self):
        self.assertEqual(self.cast.parse_avahi("+;wlan0;IPv4;X;_googlecast._tcp;local"), [])
        self.assertEqual(self.cast.parse_avahi("not a record"), [])
        self.assertEqual(self.cast.parse_avahi(""), [])

    def test_skips_ipv6_only_record(self):
        record = (
            '=;wlan0;IPv6;Living Room;_googlecast._tcp;local;tv.local;fe80::1234;8009;'
            '"id=abc" "md=Chromecast" "fn=Living Room"'
        )
        self.assertEqual(self.cast.parse_avahi(record), [])

    def test_ipv4_host_retained_when_ipv6_record_follows(self):
        ipv4 = (
            '=;wlan0;IPv4;Living Room;_googlecast._tcp;local;tv.local;192.168.1.5;8009;'
            '"id=abc" "md=Chromecast" "fn=Living Room"'
        )
        ipv6 = (
            '=;wlan0;IPv6;Living Room;_googlecast._tcp;local;tv.local;fe80::1234;8009;'
            '"id=abc" "md=Chromecast" "fn=Living Room"'
        )
        devices = self.cast.parse_avahi("\n".join([ipv4, ipv6]))
        self.assertEqual(len(devices), 1)
        self.assertEqual(devices[0].host, "192.168.1.5")


class AvahiDiscoveryTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load("cast_engine")

    def test_avahi_uses_bare_dns_sd_service_type(self):
        completed = subprocess.CompletedProcess(
            args=[], returncode=0, stdout="", stderr="",
        )
        with mock.patch.object(self.cast.shutil, "which", return_value="/usr/bin/avahi-browse"), \
             mock.patch.object(self.cast.subprocess, "run", return_value=completed) as run:
            self.cast._avahi_discover(logging.getLogger("test"))
        argv = run.call_args[0][0]
        self.assertEqual(argv, ["avahi-browse", "-rtp", "_googlecast._tcp"])

    def test_avahi_failure_is_logged(self):
        completed = subprocess.CompletedProcess(
            args=[], returncode=1, stdout="", stderr="Invalid service type",
        )
        log = mock.MagicMock()
        with mock.patch.object(self.cast.shutil, "which", return_value="/usr/bin/avahi-browse"), \
             mock.patch.object(self.cast.subprocess, "run", return_value=completed):
            devices = self.cast._avahi_discover(log)
        self.assertEqual(devices, [])
        log.warning.assert_called_once()


class CodecCapabilityTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load("cast_engine")

    def test_eureka_fixture_prefers_hevc(self):
        info = json.loads(_fixture("eureka_info.json"))
        self.assertEqual(self.cast.codecs_from_eureka(info), ["hevc", "h264", "vp9"])

    def test_unknown_defaults_to_h264(self):
        self.assertEqual(self.cast.codecs_from_eureka({}), ["h264"])
        self.assertEqual(self.cast.codecs_from_eureka({"detail": {}}), ["h264"])
        self.assertEqual(self.cast.codecs_from_eureka(None), ["h264"])

    def test_avc_alias_maps_to_h264(self):
        info = {"supported_codecs": ["avc1.640028"]}
        self.assertEqual(self.cast.codecs_from_eureka(info), ["h264"])


class DeviceShapeTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load("cast_engine")

    def test_as_dict_keys(self):
        dev = self.cast.manual_device("192.168.1.50")
        d = dev.as_dict()
        for key in ("uuid", "name", "host", "port", "model", "online", "codecs"):
            self.assertIn(key, d)
        self.assertEqual(d["host"], "192.168.1.50")
        self.assertEqual(d["name"], "192.168.1.50")
        self.assertEqual(d["codecs"], ["h264"])

    def test_clean_name(self):
        self.assertEqual(
            self.cast._clean_name("Living Room._googlecast._tcp.local."),
            "Living Room",
        )

    def test_first_ipv4_skips_ipv6(self):
        self.assertEqual(
            self.cast._first_ipv4(["fe80::1", "192.168.1.5"]),
            "192.168.1.5",
        )
        self.assertEqual(self.cast._first_ipv4(["fe80::1"]), "")


class RemovalMatchTest(unittest.TestCase):
    """mDNS removals carry the SRV instance name, not the TXT fn."""

    def setUp(self):
        self.cast = _load("cast_engine")

    def test_removal_matches_the_srv_instance_name(self):
        # fn "Living TV" under instance "Chromecast-abcd...": the name match
        # alone never fired, so the panel kept showing a dead TV online.
        dev = self.cast.Device(
            uuid="abcd", name="Living TV", srv="Chromecast-abcd",
            host="192.168.1.20", model="Google TV", online=True,
        )
        self.cast._mark_devices_offline({"abcd": dev}, "Chromecast-abcd")
        self.assertFalse(dev.online)

    def test_removal_still_matches_a_plain_name_record(self):
        dev = self.cast.Device(
            uuid="abcd", name="Chromecast-abcd", srv="", host="192.168.1.20",
            online=True,
        )
        self.cast._mark_devices_offline({"abcd": dev}, "Chromecast-abcd")
        self.assertFalse(dev.online)

    def test_removal_leaves_other_devices_online(self):
        living = self.cast.Device(
            uuid="abcd", name="Living TV", srv="Chromecast-abcd",
            host="192.168.1.20", online=True,
        )
        office = self.cast.Device(
            uuid="ef12", name="Office TV", srv="Chromecast-ef12",
            host="192.168.1.21", online=True,
        )
        self.cast._mark_devices_offline(
            {"abcd": living, "ef12": office}, "Chromecast-ef12")
        self.assertTrue(living.online)
        self.assertFalse(office.online)


class DiscoverOnceTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load("cast_engine")

    def test_manual_host_short_circuits(self):
        import logging

        devices = self.cast.discover_once(0.1, logging.getLogger("test"), host="10.0.0.9")
        self.assertEqual(len(devices), 1)
        self.assertEqual(devices[0].host, "10.0.0.9")

    def test_cached_codecs_are_applied(self):
        dev = self.cast.manual_device("10.0.0.9")
        cache = {"10.0.0.9": {"codecs": ["hevc", "h264"]}}
        self.cast._apply_cached_codecs([dev], cache)
        self.assertEqual(dev.codecs, ["hevc", "h264"])

    def test_zeroconf_oserror_returns_empty(self):
        class _UnavailableZeroconf:
            def __init__(self):
                raise OSError("no interfaces to listen on")

        stub = mock.Mock(Zeroconf=_UnavailableZeroconf)
        with mock.patch.dict(sys.modules, {"zeroconf": stub}):
            devices = self.cast._zeroconf_discover(0.01, logging.getLogger("test"))
        self.assertEqual(devices, [])

    def test_zeroconf_oserror_lets_avahi_fallback_run(self):
        class _UnavailableZeroconf:
            def __init__(self):
                raise OSError("no interfaces to listen on")

        stub = mock.Mock(Zeroconf=_UnavailableZeroconf)
        with mock.patch.dict(sys.modules, {"zeroconf": stub}), \
             mock.patch.object(self.cast, "_avahi_discover", return_value=[]) as avahi:
            devices = self.cast.discover_once(0.01, logging.getLogger("test"))
        self.assertEqual(devices, [])
        avahi.assert_called_once()


class DiscoveryEventShapeTest(unittest.TestCase):
    """The JSONL contract the QML SplitParser consumes."""

    def setUp(self):
        self.cast = _load("cast_engine")

    def test_fixture_lines_are_valid_json(self):
        lines = [ln for ln in _fixture("discovery.jsonl").splitlines() if ln.strip()]
        self.assertGreaterEqual(len(lines), 3)
        for line in lines:
            msg = json.loads(line)
            self.assertIn("type", msg)
        snapshots = [json.loads(ln) for ln in lines if json.loads(ln)["type"] == "discovery"]
        self.assertEqual(len(snapshots[-1]["devices"]), 2)


JS_HARNESS = r"""
const fs = require("fs");
let src = fs.readFileSync(process.argv[1], "utf8").replace(/^\.pragma library\s*$/m, "");
const mod = { exports: {} };
const run = new Function("module", "exports", "console", src +
  ";module.exports={parseMonitors,parseDevices,parseDiscoveryEvent,parseDoctor," +
  "deviceLabel,deviceCodecLabel,monitorLabel,parseSession,sessionTargetLabel," +
  "sessionMatchesDevice,monitorSessionLabel,sessionPhaseLabel," +
  "parseDisplayRules,monitorSelector,displayRuleFor,displayFieldsFor,monitorModes," +
  "normalizeMode,transformLabel,monitorLogicalSize,arrangementBounds," +
  "overlappingDisplays,snapPosition,displayRulePayload};");
run(mod, mod.exports, { warn: function() {}, log: console.log });
const M = mod.exports;

const monitors = M.parseMonitors(fs.readFileSync(process.argv[2], "utf8"));
const mirrored = M.parseMonitors(JSON.stringify([
  { id: 0, name: "eDP-1", description: "BOE 0x0A1F", width: 1920, height: 1080,
    scale: 1, x: 0, y: 0, transform: 0, mirrorOf: "none" },
  { id: 1, name: "HDMI-A-1", description: "Sony TV", width: 1920, height: 1080,
    scale: 1, x: 1920, y: 0, transform: 0, mirrorOf: "0" }
]));
const mirroredFields = M.displayFieldsFor(mirrored[1], []);
const ev = M.parseDiscoveryEvent(JSON.stringify({ type: "discovery", devices: [
  { uuid: "u", name: "BRAVIA", host: "1.2.3.4", port: 8009, model: "m", online: true, codecs: ["hevc", "h264"] }
]}));
const doc = M.parseDoctor(JSON.stringify({ ok: true, streamPort: 7236, firewallRule: "ufw" }));
const sess = M.parseSession(JSON.stringify({ ok: true, active: {
  name: "HEADLESS-1", deviceUuid: "u", deviceName: "", deviceHost: "1.2.3.4",
  phase: "casting", pid: 42, res: "1920x1080@60", position: "1920x0"
}}));
const bogus = M.parseSession("not json");
const displayRules = M.parseDisplayRules(JSON.stringify({ ok: true, rules: [
  { output: "eDP-1", fields: { output: "eDP-1", mode: "1920x1080@60", position: "0x0", scale: 1, transform: 0, disabled: false, mirror: "" }, nonLiteral: [] }
]}));
const savedRules = M.parseDisplayRules(JSON.stringify({
  ok: true, changed: true, preserved: ["scale"]
}));
const edp = { name: "eDP-1", description: "BOE 0x0A1F", width: 1920, height: 1080, scale: 1,
  x: 0, y: 0, transform: 0, disabled: false, availableModes: ["1920x1080@60.00Hz", "1280x720@60.00Hz"] };
const virtual = { name: "HEADLESS-1", width: 1920, height: 1080, scale: 1, x: 1920, y: 0 };
const dragged = { name: "HEADLESS-1", width: 1920, height: 1080, scale: 1, x: 1932, y: 0 };
const rotated = { name: "DP-2", width: 1920, height: 1080, scale: 1, x: 0, y: 0, transform: 1 };
const browsingEvent = M.parseDiscoveryEvent(JSON.stringify({
  type: "discovery", devices: [], browsing: true
}));
const overlap = M.overlappingDisplays([edp, { name: "HEADLESS-2", width: 1920, height: 1080, scale: 1, x: 100, y: 0 }]);
const snapped = M.snapPosition(virtual, 1932, 0, [edp, virtual], 16);
const fields = M.displayFieldsFor(edp, displayRules.rules);
const bounds = M.arrangementBounds([edp, virtual]);
const payload = M.displayRulePayload(edp, fields);
process.stdout.write(JSON.stringify({
  monitorCount: monitors.length,
  virtual: monitors.length > 1 ? monitors[1].virtual : false,
  monitorLabel: monitors.length > 1 ? M.monitorLabel(monitors[1]) : "",
  eventType: ev.type,
  deviceCount: ev.devices.length,
  deviceLabel: ev.devices.length ? M.deviceLabel(ev.devices[0]) : "",
  codecLabel: ev.devices.length ? M.deviceCodecLabel(ev.devices[0]) : "",
  doctorOk: doc.ok,
  doctorPort: doc.streamPort,
  badJsonSafe: M.parseDevices("not json").length === 0,
  sessionName: sess.active ? sess.active.name : "",
  sessionPhase: M.sessionPhaseLabel(sess.active),
  sessionTarget: M.sessionTargetLabel(sess.active, ev.devices),
  sessionMatches: M.sessionMatchesDevice(sess.active, ev.devices[0]),
  monitorSuffix: monitors.length > 1
    ? M.monitorSessionLabel(monitors[1], sess.active, ev.devices) : "",
  bogusSessionSafe: bogus.active === null && bogus.ok === false,
  displayRulesOk: displayRules.ok,
  savedPreserved: savedRules.preserved,
  displaySelector: M.monitorSelector(edp),
  displayRuleFound: M.displayRuleFor(edp, displayRules.rules) !== null,
  modes: M.monitorModes(edp),
  virtualModes: M.monitorModes(virtual),
  normalizedMode: M.normalizeMode("1920x1080@60.00Hz"),
  transform: M.transformLabel(3),
  logicalSize: M.monitorLogicalSize(edp),
  rotatedSize: M.monitorLogicalSize(rotated),
  browsing: browsingEvent.browsing,
  bounds: bounds,
  overlaps: overlap,
  snapped: snapped,
  fields: fields,
  payload: payload,
  mirroredId: mirrored[1].id,
  mirroredNone: mirrored[0].mirrorOf,
  mirroredTarget: mirrored[1].mirrorOf,
  mirroredField: mirroredFields.mirror,
  mirroredPayload: M.displayRulePayload(mirrored[1], mirroredFields).mirror
}));
"""


@unittest.skipUnless(shutil.which("node"), "node not installed")
class ModelJsTest(unittest.TestCase):
    """Exercise Model.js helpers through node, using the same fixtures."""

    def test_helpers(self):
        result = subprocess.run(
            ["node", "-e", JS_HARNESS, "Model.js", str(FIXTURES / "monitors.json")],
            cwd=str(ROOT), capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        out = json.loads(result.stdout)
        self.assertEqual(out["monitorCount"], 2)
        self.assertTrue(out["virtual"])
        self.assertEqual(out["monitorLabel"], "HEADLESS-1 · 1920×1080")
        self.assertEqual(out["eventType"], "discovery")
        self.assertEqual(out["deviceCount"], 1)
        self.assertEqual(out["deviceLabel"], "BRAVIA · 1.2.3.4")
        self.assertEqual(out["codecLabel"], "HEVC · H.264")
        self.assertTrue(out["doctorOk"])
        self.assertEqual(out["doctorPort"], 7236)
        self.assertTrue(out["badJsonSafe"])
        self.assertEqual(out["sessionName"], "HEADLESS-1")
        self.assertEqual(out["sessionPhase"], "CASTING")
        self.assertEqual(out["sessionTarget"], "BRAVIA")
        self.assertTrue(out["sessionMatches"])
        self.assertEqual(out["monitorSuffix"], " → BRAVIA")
        self.assertTrue(out["bogusSessionSafe"])
        self.assertTrue(out["displayRulesOk"])
        # A save that preserved expression fields reports which ones.
        self.assertEqual(out["savedPreserved"], ["scale"])
        self.assertEqual(out["displaySelector"], "desc:BOE 0x0A1F")
        self.assertTrue(out["displayRuleFound"])
        self.assertEqual(out["modes"], ["1920x1080@60", "1280x720@60"])
        # Virtual outputs get the known-good fallbacks even when hyprctl only
        # reports the native mode (Spike D).
        self.assertEqual(out["virtualModes"], ["1920x1080@60", "1600x900@60", "1280x720@60"])
        self.assertEqual(out["normalizedMode"], "1920x1080@60")
        self.assertEqual(out["transform"], "270°")
        self.assertEqual(out["logicalSize"], {"width": 1920, "height": 1080})
        self.assertEqual(out["rotatedSize"], {"width": 1080, "height": 1920})
        self.assertTrue(out["browsing"])
        self.assertEqual(out["bounds"]["width"], 3840)
        self.assertEqual(out["overlaps"], [["eDP-1", "HEADLESS-2"]])
        self.assertEqual(out["snapped"], {"x": 1920, "y": 0})
        self.assertEqual(out["fields"]["mode"], "1920x1080@60")
        self.assertEqual(out["payload"]["description"], "BOE 0x0A1F")
        self.assertEqual(out["payload"]["scale"], 1)
        # Hyprland's numeric mirrorOf id resolves to the mirrored output name.
        self.assertEqual(out["mirroredId"], 1)
        self.assertEqual(out["mirroredNone"], "")
        self.assertEqual(out["mirroredTarget"], "eDP-1")
        self.assertEqual(out["mirroredField"], "eDP-1")
        self.assertEqual(out["mirroredPayload"], "eDP-1")


if __name__ == "__main__":
    unittest.main()
