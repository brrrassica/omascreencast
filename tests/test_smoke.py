"""Smoke tests for the omascreencast helper scripts.

Run with:  python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import http.client
import http.server
import importlib.util
import logging
import sys
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"


def _load(name: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


class SessionStateTest(unittest.TestCase):
    """load() must never touch the user's real state or config paths."""

    def test_load_default_shape(self):
        session = _load("session")
        # load() reads STATE_FILE, and the module constants also expose the
        # config dir's legacy runtime file: point every real path at a
        # throwaway directory (missing file → empty state), mirroring
        # _TempPaths in test_session.py.
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            state_dir = base / "state"
            config_dir = base / "config"
            with mock.patch.object(session, "STATE_DIR", state_dir), \
                    mock.patch.object(
                        session, "STATE_FILE", state_dir / "session.json"), \
                    mock.patch.object(session, "CONFIG_DIR", config_dir), \
                    mock.patch.object(
                        session, "LEGACY_RUNTIME_FILE",
                        config_dir / "runtime.json"):
                state = session.load()
        self.assertIn("active", state)


class DisplayConfigTest(unittest.TestCase):
    def test_read_missing_file_is_empty(self):
        display = _load("display_config")
        self.assertEqual(display.read_config(Path("/nonexistent/monitors.lua")), "")


class BootstrapTest(unittest.TestCase):
    def test_check_returns_keys(self):
        bootstrap = _load("bootstrap")
        status = bootstrap.check()
        for key in ("ok", "missingBinaries", "missingPython", "venv", "venvExists"):
            self.assertIn(key, status)

    def test_doctor_splits_python_and_pipeline_health(self):
        bootstrap = _load("bootstrap")
        report = bootstrap.doctor()
        for key in ("ok", "pythonOk", "pipelineOk", "python", "firewallRule"):
            self.assertIn(key, report)

    def test_provision_reports_post_install_status(self):
        import tempfile
        from unittest import mock

        bootstrap = _load("bootstrap")
        with tempfile.TemporaryDirectory() as tmp:
            venv = Path(tmp) / "venv"
            with mock.patch.object(bootstrap, "STATE_DIR", Path(tmp)), \
                    mock.patch.object(bootstrap, "VENV_DIR", venv), \
                    mock.patch.object(bootstrap, "check", return_value={
                        "ok": False,
                        "missingPython": ["pychromecast"],
                        "venvExists": False,
                    }), \
                    mock.patch.object(bootstrap, "doctor", return_value={
                        "ok": True,
                        "venvExists": True,
                        "python": str(venv / "bin" / "python"),
                    }), \
                    mock.patch.object(bootstrap.subprocess, "run") as run:
                result = bootstrap.provision()

        # venv creation, required modules, then the optional remote module
        # (best-effort, check=False).
        self.assertEqual(run.call_count, 3)
        self.assertEqual(run.call_args_list[1].args[0][0], str(venv / "bin" / "pip"))
        self.assertEqual(run.call_args_list[2].args[0][0], str(venv / "bin" / "pip"))
        self.assertFalse(run.call_args_list[2].kwargs.get("check", True))
        self.assertIn("androidtvremote2", run.call_args_list[2].args[0])
        self.assertTrue(result["provisioned"])
        self.assertTrue(result["ok"])
        self.assertTrue(result["venvExists"])

    def test_provision_exit_code_reflects_failure(self):
        from unittest import mock

        bootstrap = _load("bootstrap")
        with mock.patch.object(bootstrap, "provision", return_value={
                "ok": False, "provisioned": False,
                "reason": "private venv setup failed",
        }), mock.patch.object(sys, "argv", ["bootstrap.py", "provision"]), \
                mock.patch("builtins.print"):
            self.assertEqual(bootstrap.main(), 1)

    def test_provision_exit_code_reflects_success(self):
        from unittest import mock

        bootstrap = _load("bootstrap")
        with mock.patch.object(bootstrap, "provision", return_value={
                "ok": True, "provisioned": True,
        }), mock.patch.object(sys, "argv", ["bootstrap.py", "provision"]), \
                mock.patch("builtins.print"):
            self.assertEqual(bootstrap.main(), 0)

    def test_provision_optional_only_installs_into_the_private_venv(self):
        # PEP 668: a managed system python forbids `pip install --user`, so
        # when only the optional remote module is missing, provision builds
        # the private venv and installs everything there instead.
        import tempfile
        from unittest import mock

        bootstrap = _load("bootstrap")
        with tempfile.TemporaryDirectory() as tmp:
            venv = Path(tmp) / "venv"
            with mock.patch.object(bootstrap, "STATE_DIR", Path(tmp)), \
                    mock.patch.object(bootstrap, "VENV_DIR", venv), \
                    mock.patch.object(bootstrap, "check", return_value={
                        "ok": True,
                        "missingPython": [],
                        "missingRemote": ["androidtvremote2"],
                        "venvExists": False,
                    }), \
                    mock.patch.object(bootstrap, "doctor", return_value={
                        "ok": True, "remoteOk": True, "venvExists": True,
                        "python": str(venv / "bin" / "python"),
                    }), \
                    mock.patch.object(bootstrap.subprocess, "run") as run:
                result = bootstrap.provision()

        # venv creation, required modules, optional module.
        self.assertEqual(run.call_count, 3)
        self.assertEqual(run.call_args_list[2].args[0][0], str(venv / "bin" / "pip"))
        self.assertFalse(run.call_args_list[2].kwargs.get("check", True))
        self.assertIn("androidtvremote2", run.call_args_list[2].args[0])
        self.assertTrue(result["provisioned"])
        self.assertTrue(result["remoteOk"])

    def test_doctor_prefers_the_venv_for_the_optional_remote_module(self):
        import tempfile
        from unittest import mock

        bootstrap = _load("bootstrap")
        with tempfile.TemporaryDirectory() as tmp:
            venv = Path(tmp) / "venv"
            (venv / "bin").mkdir(parents=True)
            (venv / "bin" / "python").write_text("")
            with mock.patch.object(bootstrap, "VENV_DIR", venv), \
                    mock.patch.object(bootstrap, "_has_module",
                                      side_effect=lambda m: m != "androidtvremote2"), \
                    mock.patch.object(bootstrap, "_venv_has_modules",
                                      side_effect=lambda _p, modules=None: True), \
                    mock.patch.object(bootstrap, "_capture_backend",
                                      return_value="wf-recorder"), \
                    mock.patch.object(bootstrap, "_which",
                                      return_value="/usr/bin/tool"):
                report = bootstrap.doctor()
        self.assertEqual(report["python"], str(venv / "bin" / "python"))
        self.assertTrue(report["remoteOk"])
        self.assertEqual(report["missingRemote"], [])
        # A healthy python side must not be gated by the optional module.
        self.assertTrue(report["ok"])

    def test_provision_reports_failure_instead_of_raising(self):
        import tempfile
        from unittest import mock

        bootstrap = _load("bootstrap")
        with tempfile.TemporaryDirectory() as tmp:
            venv = Path(tmp) / "venv"
            failure = bootstrap.subprocess.CalledProcessError(1, ["pip"])
            with mock.patch.object(bootstrap, "STATE_DIR", Path(tmp)), \
                    mock.patch.object(bootstrap, "VENV_DIR", venv), \
                    mock.patch.object(bootstrap, "check", return_value={
                        "ok": False,
                        "missingPython": ["pychromecast"],
                        "venvExists": False,
                    }), \
                    mock.patch.object(bootstrap, "doctor", return_value={
                        "ok": False,
                        "pythonOk": False,
                        "pipelineOk": True,
                        "missingPython": ["pychromecast"],
                        "venvExists": False,
                    }), \
                    mock.patch.object(
                        bootstrap.subprocess, "run", side_effect=failure):
                result = bootstrap.provision()

        self.assertFalse(result["provisioned"])
        self.assertIn("private venv setup failed", result["reason"])
        for key in ("ok", "pythonOk", "pipelineOk", "missingPython", "venvExists"):
            self.assertIn(key, result)

    def test_provision_reports_a_timed_out_install(self):
        import tempfile
        from unittest import mock

        bootstrap = _load("bootstrap")
        with tempfile.TemporaryDirectory() as tmp:
            venv = Path(tmp) / "venv"
            timeout = bootstrap.subprocess.TimeoutExpired(["pip"], 600)
            with mock.patch.object(bootstrap, "STATE_DIR", Path(tmp)), \
                    mock.patch.object(bootstrap, "VENV_DIR", venv), \
                    mock.patch.object(bootstrap, "check", return_value={
                        "ok": False,
                        "missingPython": ["pychromecast"],
                        "venvExists": False,
                    }), \
                    mock.patch.object(bootstrap, "doctor", return_value={
                        "ok": False,
                        "pythonOk": False,
                        "pipelineOk": True,
                        "missingPython": ["pychromecast"],
                        "venvExists": False,
                    }), \
                    mock.patch.object(
                        bootstrap.subprocess, "run", side_effect=timeout) as run:
                result = bootstrap.provision()

        # A stalled network must end in a report, not an eternal "Set up…",
        # and every run is bounded.
        self.assertFalse(result["provisioned"])
        self.assertFalse(result["ok"])
        self.assertIn("private venv setup failed", result["reason"])
        self.assertIn("timed out", result["reason"])
        self.assertEqual(run.call_args.kwargs.get("timeout"), 600)

    def test_provision_optional_branch_reports_the_actual_outcome(self):
        import tempfile
        from unittest import mock

        bootstrap = _load("bootstrap")
        with tempfile.TemporaryDirectory() as tmp:
            venv = Path(tmp) / "venv"
            with mock.patch.object(bootstrap, "STATE_DIR", Path(tmp)), \
                    mock.patch.object(bootstrap, "VENV_DIR", venv), \
                    mock.patch.object(bootstrap, "check", return_value={
                        "ok": True,
                        "missingPython": [],
                        "missingRemote": ["androidtvremote2"],
                        "venvExists": False,
                    }), \
                    mock.patch.object(bootstrap, "doctor", return_value={
                        "ok": True, "remoteOk": False, "venvExists": True,
                        "python": str(venv / "bin" / "python"),
                    }), \
                    mock.patch.object(bootstrap.subprocess, "run"):
                result = bootstrap.provision()

        # The optional install is best-effort: when the module is still
        # missing afterwards, the reason must not claim success.
        self.assertFalse(result["provisioned"])
        self.assertNotIn("installed optional remote module", result["reason"])
        self.assertIn("optional remote module", result["reason"])


class HlsBufferTest(unittest.TestCase):
    def _buffer(self, **kwargs):
        cast = _load("cast_engine")
        defaults = dict(part_dur=0.5, seg_parts=2, list_parts=4, keep_segments=2)
        defaults.update(kwargs)
        return cast, cast.HlsBuffer(**defaults)

    def test_playlist_and_lookup(self):
        _cast, buf = self._buffer()
        buf.set_init(b"INIT")
        p0 = buf.add_part(b"P0")
        p1 = buf.add_part(b"P1")
        self.assertEqual((p0, p1), (0, 1))
        self.assertEqual(buf.add_segment(b"P0P1", [p0, p1]), 0)

        body, ctype = buf.get("stream.m3u8")
        self.assertIn(b"#EXTM3U", body)
        self.assertIn(b"seg0.m4s", body)
        self.assertEqual(ctype, "application/vnd.apple.mpegurl")
        self.assertEqual(buf.get("init.mp4")[0], b"INIT")
        self.assertEqual(buf.get("part0.m4s")[0], b"P0")
        self.assertEqual(buf.get("seg0.m4s")[0], b"P0P1")
        self.assertIsNone(buf.get("missing.m4s"))

    def test_oversized_and_non_ascii_numeric_names_are_not_found(self):
        _cast, buf = self._buffer()
        buf.set_init(b"INIT")
        buf.add_part(b"P0")
        huge = "9" * 5000
        self.assertIsNone(buf.get(f"part{huge}.m4s"))
        self.assertIsNone(buf.get(f"seg{huge}.m4s"))
        # isdigit() accepts these, but int() would raise ValueError.
        self.assertIsNone(buf.get("part².m4s"))
        self.assertIsNone(buf.get("seg².m4s"))

    def test_buffer_is_bounded(self):
        _cast, buf = self._buffer()
        buf.set_init(b"INIT")
        for i in range(50):
            buf.add_part(bytes([i % 256]))
        # The live edge is bounded to list_parts even with no segments formed.
        self.assertLessEqual(len(buf.parts), 4)

    def test_segment_payloads_are_pruned(self):
        _cast, buf = self._buffer(seg_parts=1, keep_segments=3)
        buf.set_init(b"INIT")
        for i in range(200):
            part = buf.add_part(bytes([i % 256]))
            buf.add_segment(bytes([i % 256]), [part])
        # Evicted segments must release their payloads, not just bookkeeping.
        self.assertLessEqual(len(buf.segments), 3)
        self.assertEqual(len(buf.segments), len(buf.seg_order))

    def test_eviction_keeps_referenced_parts(self):
        _cast, buf = self._buffer(list_parts=2)
        buf.set_init(b"INIT")
        for i in range(12):
            part = buf.add_part(bytes([i]))
            if i % 2 == 1:
                buf.add_segment(bytes([i]), [i - 1, i])
        # Parts referenced by kept segments must still be served.
        for _seg_idx, part_idxs in buf.seg_order:
            for part in part_idxs:
                self.assertIsNotNone(buf.get(f"part{part}.m4s"))

    def test_list_parts_smaller_than_seg_parts_keeps_full_segment(self):
        _cast, buf = self._buffer(seg_parts=8, list_parts=6)
        buf.set_init(b"INIT")
        parts = [buf.add_part(bytes([i])) for i in range(8)]
        self.assertEqual(buf.get_parts(parts), bytes(range(8)))
        buf.add_segment(bytes(range(8)), parts)
        playlist = buf.get("stream.m3u8")[0].decode()
        for part in parts:
            self.assertIsNotNone(buf.get(f"part{part}.m4s"))
            self.assertIn(f"part{part}.m4s", playlist)

    def test_list_parts_below_ready_parts_still_becomes_ready(self):
        _cast, buf = self._buffer(seg_parts=2, list_parts=1, ready_parts=2)
        buf.set_init(b"INIT")
        buf.add_part(b"P0")
        buf.add_part(b"P1")
        self.assertTrue(buf.ready())

    def test_stale_segment_name_is_evicted_from_sliding_window(self):
        """A name parsed from an old playlist must not be assumed servable.

        Regression guard for the headless smoke flake: the window is bounded to
        keep_segments, so a live receiver has to re-read the playlist before it
        fetches. If this invariant ever changes, the smoke test's re-read is no
        longer required and this test will say so.
        """
        _cast, buf = self._buffer(seg_parts=1, keep_segments=2)
        buf.set_init(b"INIT")
        stale = buf.add_segment(b"S0", [buf.add_part(b"P0")])
        self.assertIn(f"seg{stale}.m4s", buf.get("stream.m3u8")[0].decode())
        # Advance past the window so the advertised name falls out of it.
        for i in range(2):
            buf.add_segment(bytes([i]), [buf.add_part(bytes([i]))])
        self.assertIsNone(buf.get(f"seg{stale}.m4s"))
        names = [
            line for line in buf.get("stream.m3u8")[0].decode().splitlines()
            if line.startswith("seg") and line.endswith(".m4s")
        ]
        # Whatever is still advertised must actually be servable.
        self.assertTrue(names)
        for name in names:
            self.assertIsNotNone(buf.get(name), f"{name} advertised but 404")
            self.assertTrue(buf.get(name)[0], f"{name} advertised but empty")


class HlsHandlerTest(unittest.TestCase):
    def test_serves_playlist_with_cors(self):
        cast = _load("cast_engine")
        buf = cast.HlsBuffer(part_dur=0.5, seg_parts=2, list_parts=4, keep_segments=2)
        buf.set_init(b"INIT")
        p0 = buf.add_part(b"P0")
        p1 = buf.add_part(b"P1")
        buf.add_segment(b"P0P1", [p0, p1])

        handler = cast.make_handler(buf, logging.getLogger("test"))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn.request("GET", "/stream.m3u8")
            resp = conn.getresponse()
            body = resp.read()
            self.assertEqual(resp.status, 200)
            self.assertEqual(resp.getheader("Access-Control-Allow-Origin"), "*")
            self.assertEqual(resp.getheader("Content-Type"), "application/vnd.apple.mpegurl")
            self.assertIn(b"#EXTM3U", body)

            conn.request("GET", "/missing.m4s")
            self.assertEqual(conn.getresponse().status, 404)
            conn.close()
        finally:
            server.shutdown()
            server.server_close()

    def test_oversized_numeric_path_is_404(self):
        cast = _load("cast_engine")
        buf = cast.HlsBuffer(part_dur=0.5, seg_parts=2, list_parts=4, keep_segments=2)
        buf.set_init(b"INIT")
        handler = cast.make_handler(buf, logging.getLogger("test"))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        path = "/part" + "9" * 5000 + ".m4s"
        try:
            for method in ("GET", "HEAD"):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request(method, path)
                self.assertEqual(conn.getresponse().status, 404)
                conn.close()
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
