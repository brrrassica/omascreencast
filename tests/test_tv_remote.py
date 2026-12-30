"""Unit tests for the Google TV remote helper (scripts/tv_remote.py).

The androidtvremote2 protocol module is optional and not needed here: every
test injects a fake module whose AndroidTVRemote records the calls, so the
pairing flow, key dispatch, and exit codes are covered without a TV.

Run with:  python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"


def _load(name: str = "tv_remote"):
    # `name` is only the sys.modules key (each class wants a fresh module
    # object); the file is always scripts/tv_remote.py.
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / "tv_remote.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


class FakeInvalidAuth(Exception):
    pass


class FakeConnectionClosed(Exception):
    pass


class FakeRemote:
    """Records the calls tv_remote.py makes against the protocol."""

    instances: list = []

    def __init__(self, client_name, certfile, keyfile, host):
        self.client_name = client_name
        self.certfile = certfile
        self.keyfile = keyfile
        self.host = host
        self.pairing_started = False
        self.finished_codes: list[str] = []
        self.sent: list[str] = []
        self.connect_errors: list[Exception] = []
        self.disconnects = 0
        self.calls: list[str] = []
        FakeRemote.instances.append(self)

    async def async_get_name_and_mac(self):
        self.calls.append("name_and_mac")
        return ("Living Room TV", "aa:bb:cc:dd:ee:ff")

    async def async_generate_cert_if_missing(self):
        self.calls.append("generate_cert")

    async def async_start_pairing(self):
        self.calls.append("start_pairing")
        self.pairing_started = True

    async def async_finish_pairing(self, code: str):
        self.finished_codes.append(code)
        if self.connect_errors:
            raise self.connect_errors.pop(0)

    async def async_connect(self):
        if self.connect_errors:
            raise self.connect_errors.pop(0)

    def send_key_command(self, key: str):
        self.sent.append(key)

    def disconnect(self):
        self.disconnects += 1


class FakeProtocolModule:
    AndroidTVRemote = FakeRemote
    InvalidAuth = FakeInvalidAuth
    ConnectionClosed = FakeConnectionClosed


def _fake_module():
    import types
    return types.SimpleNamespace(
        AndroidTVRemote=FakeRemote,
        InvalidAuth=FakeInvalidAuth,
        ConnectionClosed=FakeConnectionClosed,
    )


class KeymapTest(unittest.TestCase):
    def setUp(self):
        self.tv = _load("tv_remote_keymap")

    def test_dpad_names_resolve_to_protocol_keys(self):
        self.assertEqual(self.tv.resolve_key("up"), "DPAD_UP")
        self.assertEqual(self.tv.resolve_key("down"), "DPAD_DOWN")
        self.assertEqual(self.tv.resolve_key("left"), "DPAD_LEFT")
        self.assertEqual(self.tv.resolve_key("right"), "DPAD_RIGHT")
        self.assertEqual(self.tv.resolve_key("ok"), "DPAD_CENTER")

    def test_system_and_media_keys_resolve(self):
        self.assertEqual(self.tv.resolve_key("back"), "BACK")
        self.assertEqual(self.tv.resolve_key("home"), "HOME")
        self.assertEqual(self.tv.resolve_key("power"), "POWER")
        self.assertEqual(self.tv.resolve_key("volume-up"), "VOLUME_UP")
        self.assertEqual(self.tv.resolve_key("play"), "MEDIA_PLAY_PAUSE")

    def test_case_and_whitespace_are_forgiving(self):
        self.assertEqual(self.tv.resolve_key("  OK "), "DPAD_CENTER")

    def test_unknown_key_is_none(self):
        self.assertIsNone(self.tv.resolve_key("warp"))
        self.assertIsNone(self.tv.resolve_key(""))


class PairCommandTest(unittest.TestCase):
    def setUp(self):
        self.tv = _load("tv_remote_pair")
        tmp = tempfile.mkdtemp(prefix="tv-remote-test-")
        patcher = mock.patch.dict(os.environ, {"XDG_STATE_HOME": tmp})
        patcher.start()
        self.addCleanup(patcher.stop)
        FakeRemote.instances = []

    def _run(self, args, stdin=None, make_remote_error=None):
        emitted = []
        fake = _fake_module()
        patches = [
            mock.patch.dict(sys.modules, {"androidtvremote2": fake}),
            mock.patch.object(self.tv, "emit", side_effect=emitted.append),
        ]
        if make_remote_error is not None:
            patches.append(mock.patch.object(
                self.tv, "_make_remote", side_effect=make_remote_error))
        with contextlib.ExitStack() as stack:
            for patch in patches:
                stack.enter_context(patch)
            code = self.tv.cmd_pair(args, stdin=stdin)
        return code, emitted, FakeRemote.instances

    def test_pairing_with_code_succeeds(self):
        args = argparse.Namespace(host="192.168.0.10", code="1234")
        code, emitted, remotes = self._run(args)
        self.assertEqual(code, 0)
        self.assertEqual(emitted[0]["type"], "pairing_started")
        self.assertEqual(emitted[-1]["type"], "pairing_result")
        self.assertTrue(emitted[-1]["ok"])
        self.assertEqual(remotes[0].finished_codes, ["1234"])

    def test_wrong_code_retries_then_succeeds(self):
        args = argparse.Namespace(host="192.168.0.10", code="")
        stdin = io.StringIO("0000\n4321\n")
        # The first finish_pairing call fails with InvalidAuth.
        async def patched(self, code):
            self.finished_codes.append(code)
            if len(self.finished_codes) == 1:
                raise FakeInvalidAuth("bad code")
        with mock.patch.object(FakeRemote, "async_finish_pairing", patched):
            code, emitted, remotes = self._run(args, stdin=stdin)
        self.assertEqual(code, 0)
        types = [e["type"] for e in emitted]
        self.assertIn("pairing_code_rejected", types)
        self.assertEqual(types[-1], "pairing_result")
        self.assertEqual(remotes[0].finished_codes, ["0000", "4321"])

    def test_missing_code_input_times_out(self):
        args = argparse.Namespace(host="192.168.0.10", code="")
        code, emitted, _ = self._run(args, stdin=io.StringIO(""))
        self.assertEqual(code, 1)
        self.assertEqual(emitted[-1]["type"], "error")
        self.assertEqual(emitted[-1]["reason"], "timeout")

    def test_pairing_generates_certificate_before_starting(self):
        args = argparse.Namespace(host="192.168.0.10", code="1234")
        code, _, remotes = self._run(args)
        self.assertEqual(code, 0)
        # The client certificate must exist before the first TLS connection.
        self.assertEqual(
            remotes[0].calls, ["generate_cert", "name_and_mac", "start_pairing"])
        certfile, _ = self.tv.cert_paths("192.168.0.10")
        self.assertTrue(certfile.parent.exists())

    def test_cert_generation_failure_is_reported_not_crashed(self):
        args = argparse.Namespace(host="192.168.0.10", code="1234")
        async def broken(self):
            raise FileNotFoundError("cannot write certificate")
        with mock.patch.object(FakeRemote, "async_generate_cert_if_missing", broken):
            code, emitted, _ = self._run(args)
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["type"], "error")
        self.assertEqual(emitted[0]["reason"], "unreachable")
        self.assertIn("certificate", emitted[0]["detail"])

    def test_unreachable_tv_is_reported_not_crashed(self):
        args = argparse.Namespace(host="192.168.0.10", code="1234")
        async def broken(self):
            raise OSError("connection refused")
        with mock.patch.object(FakeRemote, "async_start_pairing", broken):
            code, emitted, _ = self._run(args)
        self.assertEqual(code, 1)
        self.assertEqual(emitted[-1]["type"], "error")
        self.assertEqual(emitted[-1]["reason"], "unreachable")

    def test_code_wait_enforces_documented_deadline(self):
        args = argparse.Namespace(host="192.168.0.10", code="")
        class SlowStdin:
            def readline(self):
                time.sleep(0.5)
                return ""
        with mock.patch.object(self.tv, "PAIRING_CODE_TIMEOUT_SECONDS", 0.05):
            started = time.monotonic()
            code, emitted, _ = self._run(args, stdin=SlowStdin())
            elapsed = time.monotonic() - started
        self.assertEqual(code, 1)
        self.assertEqual(emitted[-1]["type"], "error")
        self.assertEqual(emitted[-1]["reason"], "timeout")
        # Did not wait for the (abandoned) blocking readline to finish.
        self.assertLess(elapsed, 5)

    def test_missing_dependency_is_reported(self):
        args = argparse.Namespace(host="192.168.0.10", code="1234")
        emitted = []
        # sys.modules entry set to None makes `import` raise ImportError.
        with mock.patch.dict(sys.modules, {"androidtvremote2": None}), \
                mock.patch.object(self.tv, "emit", side_effect=emitted.append):
            code = self.tv.cmd_pair(args)
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["reason"], "missing_dependency")

    def test_missing_host_is_refused(self):
        args = argparse.Namespace(host="", code="1234")
        emitted = []
        with mock.patch.dict(sys.modules, {"androidtvremote2": _fake_module()}), \
                mock.patch.object(self.tv, "emit", side_effect=emitted.append):
            code = self.tv.cmd_pair(args)
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["reason"], "missing_host")

    def test_key_material_directory_is_private(self):
        args = argparse.Namespace(host="192.168.0.10", code="1234")
        self._run(args)
        certfile, _keyfile = self.tv.cert_paths("192.168.0.10")
        # The state dir is 0755; the key-material dir must not be.
        self.assertEqual(certfile.parent.stat().st_mode & 0o777, 0o700)

    def test_setup_failure_is_reported_as_a_json_error_line(self):
        args = argparse.Namespace(host="192.168.0.10", code="1234")
        code, emitted, _ = self._run(
            args, make_remote_error=OSError(13, "Permission denied"))
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["type"], "error")
        self.assertEqual(emitted[0]["reason"], "setup_failed")
        self.assertIn("Permission denied", emitted[0]["detail"])


class KeyCommandTest(unittest.TestCase):
    def setUp(self):
        self.tv = _load("tv_remote_key")
        tmp = tempfile.mkdtemp(prefix="tv-remote-test-")
        patcher = mock.patch.dict(os.environ, {"XDG_STATE_HOME": tmp})
        patcher.start()
        self.addCleanup(patcher.stop)
        FakeRemote.instances = []

    def _paired(self, host="192.168.0.10"):
        certfile, _ = self.tv.cert_paths(host)
        certfile.parent.mkdir(parents=True, exist_ok=True)
        certfile.write_text("fake certificate")

    def _run(self, args):
        emitted = []
        with mock.patch.dict(sys.modules, {"androidtvremote2": _fake_module()}), \
                mock.patch.object(self.tv, "emit", side_effect=emitted.append):
            code = self.tv.cmd_key(args)
        return code, emitted, FakeRemote.instances

    def test_unpaired_host_is_refused_with_distinct_code(self):
        args = argparse.Namespace(host="192.168.0.10", key="up")
        code, emitted, _ = self._run(args)
        self.assertEqual(code, 2)
        self.assertEqual(emitted[0]["reason"], "not_paired")

    def test_key_is_sent_over_the_protocol(self):
        self._paired()
        args = argparse.Namespace(host="192.168.0.10", key="up")
        code, emitted, remotes = self._run(args)
        self.assertEqual(code, 0)
        self.assertEqual(remotes[0].sent, ["DPAD_UP"])
        self.assertEqual(emitted[-1]["type"], "key_sent")

    def test_unknown_key_is_refused(self):
        self._paired()
        args = argparse.Namespace(host="192.168.0.10", key="warp")
        code, emitted, _ = self._run(args)
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["reason"], "unknown_key")

    def test_unreachable_tv_is_reported(self):
        self._paired()
        args = argparse.Namespace(host="192.168.0.10", key="ok")
        original = FakeRemote.async_connect
        async def failing(self):
            raise OSError("connection refused")
        with mock.patch.object(FakeRemote, "async_connect", failing):
            code, emitted, _ = self._run(args)
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["reason"], "unreachable")

    def test_lost_pairing_asks_for_repair(self):
        self._paired()
        args = argparse.Namespace(host="192.168.0.10", key="back")
        async def failing(self):
            raise FakeInvalidAuth("cert rejected")
        with mock.patch.object(FakeRemote, "async_connect", failing):
            code, emitted, _ = self._run(args)
        self.assertEqual(code, 2)
        self.assertEqual(emitted[0]["reason"], "unpaired")

    def test_setup_failure_is_reported_as_a_json_error_line(self):
        self._paired()
        args = argparse.Namespace(host="192.168.0.10", key="up")
        emitted = []
        with mock.patch.dict(sys.modules, {"androidtvremote2": _fake_module()}), \
                mock.patch.object(self.tv, "emit", side_effect=emitted.append), \
                mock.patch.object(self.tv, "_make_remote",
                                  side_effect=OSError(13, "Permission denied")):
            code = self.tv.cmd_key(args)
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["type"], "error")
        self.assertEqual(emitted[0]["reason"], "setup_failed")


class StatusCommandTest(unittest.TestCase):
    def setUp(self):
        self.tv = _load("tv_remote_status")
        tmp = tempfile.mkdtemp(prefix="tv-remote-test-")
        patcher = mock.patch.dict(os.environ, {"XDG_STATE_HOME": tmp})
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_status_reports_paired_state(self):
        emitted = []
        with mock.patch.object(self.tv, "emit", side_effect=emitted.append):
            code = self.tv.cmd_status(argparse.Namespace(host="192.168.0.10"))
        self.assertEqual(code, 0)
        self.assertFalse(emitted[0]["paired"])
        certfile, _ = self.tv.cert_paths("192.168.0.10")
        certfile.parent.mkdir(parents=True, exist_ok=True)
        certfile.write_text("fake certificate")
        emitted = []
        with mock.patch.object(self.tv, "emit", side_effect=emitted.append):
            self.tv.cmd_status(argparse.Namespace(host="192.168.0.10"))
        self.assertTrue(emitted[0]["paired"])

    def test_host_characters_are_safe_for_the_filesystem(self):
        self.assertEqual(self.tv.cert_paths("../../etc/passwd")[0].parent.name,
                         ".._.._etc_passwd")


if __name__ == "__main__":
    unittest.main()
