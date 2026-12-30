"""Unit tests for the M3 pipeline helpers (no receiver or capture required).

Covers the performance/correctness work that is testable in isolation:
render-node detection, capture backend selection, codec negotiation, capture
argv construction, LL-HLS blocking reload, and the bounded ring buffer.

Run with:  python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import argparse
import contextlib
import http.client
import http.server
import importlib.util
import io
import json
import logging
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"


def _load(name: str = "cast_engine"):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


_STATE_PATH_ATTRS = ("STATE_DIR", "STATE_FILE", "CONFIG_DIR",
                     "LEGACY_RUNTIME_FILE", "DEVICE_CACHE", "STREAM_LOG")


def _isolate_state_paths(test: unittest.TestCase, session_state) -> None:
    """Point the shared session module's paths at a temp dir, and restore.

    The re-pointing must be undone after every test: attributes left on a
    cleaned-up temp dir would silently re-point the rest of the suite, and an
    unpatched write would recreate the deleted directory instead of failing
    loudly. Saving and restoring the originals makes that mistake visible.
    """
    tmp = tempfile.TemporaryDirectory()
    test.addCleanup(tmp.cleanup)
    base = Path(tmp.name)
    originals = {name: getattr(session_state, name)
                 for name in _STATE_PATH_ATTRS}

    def _restore():
        for name, value in originals.items():
            setattr(session_state, name, value)

    test.addCleanup(_restore)

    session_state.STATE_DIR = base / "state"
    session_state.STATE_FILE = session_state.STATE_DIR / "session.json"
    session_state.CONFIG_DIR = base / "config"
    session_state.LEGACY_RUNTIME_FILE = session_state.CONFIG_DIR / "runtime.json"
    session_state.DEVICE_CACHE = session_state.STATE_DIR / "devices.json"
    session_state.STREAM_LOG = session_state.STATE_DIR / "stream.log"


class RenderNodeTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load()

    def test_explicit_node_is_kept(self):
        self.assertEqual(self.cast.detect_render_node("/dev/dri/renderD129"),
                         "/dev/dri/renderD129")

    def test_env_override(self):
        with mock.patch.dict("os.environ", {"OMASCREENCAST_RENDER_NODE": "/dev/dri/renderD130"}):
            self.assertEqual(self.cast.detect_render_node("auto"), "/dev/dri/renderD130")

    def test_enumerates_dev_dri(self):
        fake = [Path("/dev/dri/renderD128"), Path("/dev/dri/renderD129")]
        with mock.patch.object(self.cast.Path, "glob", return_value=fake):
            self.assertEqual(self.cast.detect_render_node("auto"), "/dev/dri/renderD128")

    def test_falls_back_when_empty(self):
        with mock.patch.object(self.cast.Path, "glob", return_value=[]):
            self.assertEqual(self.cast.detect_render_node("auto"), "/dev/dri/renderD128")


class CaptureBackendTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load()
        self.log = mock.MagicMock()

    def test_auto_prefers_wf_recorder_for_ll_hls(self):
        with mock.patch.object(self.cast.shutil, "which", return_value="/usr/bin/tool"):
            self.assertEqual(self.cast.detect_capture_backend("auto", self.log), "wf-recorder")

    def test_auto_uses_wl_screenrec_when_ll_hls_disabled(self):
        with mock.patch.object(self.cast.shutil, "which", return_value="/usr/bin/tool"):
            self.assertEqual(
                self.cast.detect_capture_backend("auto", self.log, ll_hls=False),
                "wl-screenrec",
            )

    def test_auto_falls_back_to_wf_recorder(self):
        with mock.patch.object(self.cast.shutil, "which",
                               side_effect=lambda n: "/usr/bin/wf-recorder" if n == "wf-recorder" else None):
            self.assertEqual(self.cast.detect_capture_backend("auto", self.log), "wf-recorder")

    def test_no_capture_backend_fails_fast(self):
        with mock.patch.object(self.cast.shutil, "which", return_value=None):
            with self.assertRaisesRegex(RuntimeError, "no capture backend"):
                self.cast.detect_capture_backend("auto", self.log)
            with self.assertRaisesRegex(RuntimeError, "no capture backend"):
                self.cast.detect_capture_backend("wl-screenrec", self.log)

    def test_explicit_missing_backend_falls_back_to_installed_tool(self):
        with mock.patch.object(self.cast.shutil, "which",
                               side_effect=lambda n: "/usr/bin/wf-recorder" if n == "wf-recorder" else None):
            self.assertEqual(self.cast.detect_capture_backend("wl-screenrec", self.log), "wf-recorder")

    def test_wf_recorder_command_has_low_latency_flags(self):
        cmd = self.cast.capture_command(
            "wf-recorder", "HEADLESS-1", 30, "h264_vaapi",
            "/dev/dri/renderD128", "6M", 15, Path("/tmp/cap.ts"),
        )
        self.assertEqual(cmd[:2], ["wf-recorder", "-D"])
        self.assertIn("-b", cmd)
        self.assertEqual(cmd[cmd.index("-b") + 1], "0")  # no B-frames
        self.assertIn("g=15", cmd)
        self.assertIn("b=6M", cmd)
        self.assertIn("/dev/dri/renderD128", cmd)

    def test_vp9_uses_matroska_not_mpegts(self):
        cmd = self.cast.capture_command(
            "wf-recorder", "HEADLESS-1", 30, "libvpx-vp9",
            "/dev/dri/renderD128", "6M", 15, Path("/tmp/cap.stream"),
        )
        self.assertIn("matroska", cmd)
        self.assertNotIn("mpegts", cmd)

    def test_h264_keeps_mpegts(self):
        cmd = self.cast.capture_command(
            "wf-recorder", "HEADLESS-1", 30, "h264_vaapi",
            "/dev/dri/renderD128", "6M", 15, Path("/tmp/cap.stream"),
        )
        self.assertIn("mpegts", cmd)

    def test_wl_screenrec_command_only_uses_advertised_flags(self):
        cmd = self.cast.capture_command(
            "wl-screenrec", "HEADLESS-1", 30, "h264_vaapi",
            "/dev/dri/renderD128", "6M", 15, Path("/tmp/cap.ts"),
            help_text="--ffmpeg-encoder --max-fps",
        )
        self.assertEqual(cmd[:2], ["wl-screenrec", "-o"])
        self.assertNotIn("--bitrate", cmd)

        cmd = self.cast.capture_command(
            "wl-screenrec", "HEADLESS-1", 30, "h264_vaapi",
            "/dev/dri/renderD128", "6M", 15, Path("/tmp/cap.ts"),
            help_text="--ffmpeg-encoder --max-fps --bitrate",
        )
        self.assertIn("--bitrate", cmd)
        # wl-screenrec's --bitrate unit is bytes/s: 6M must not be passed
        # through, or the encoder would run 8x the asked rate.
        self.assertEqual(cmd[cmd.index("--bitrate") + 1], "750000")


class CodecNegotiationTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load()
        self.log = mock.MagicMock()
        self.cast._ENCODER_CACHE = {"hevc_vaapi", "h264_vaapi", "libvpx-vp9", "av1_vaapi"}

    def test_auto_prefers_hevc_when_advertised(self):
        self.assertEqual(
            self.cast.resolve_codec("auto", self.log, codecs=["h264", "hevc"]),
            "hevc_vaapi",
        )

    def test_auto_falls_back_to_h264_when_unknown(self):
        self.assertEqual(
            self.cast.resolve_codec("auto", self.log, codecs=[]),
            "h264_vaapi",
        )

    def test_auto_skips_av1_unless_experimental(self):
        self.assertEqual(
            self.cast.resolve_codec("auto", self.log, codecs=["av1"]),
            "h264_vaapi",
        )
        self.assertEqual(
            self.cast.resolve_codec("auto", self.log, codecs=["av1"],
                                    allow_experimental_av1=True),
            "av1_vaapi",
        )

    def test_explicit_choice_is_mapped(self):
        self.assertEqual(self.cast.resolve_codec("vp9", self.log), "libvpx-vp9")

    def test_explicit_unavailable_encoder_falls_back(self):
        self.cast._ENCODER_CACHE = {"h264_vaapi"}
        self.assertEqual(self.cast.resolve_codec("hevc", self.log), "h264_vaapi")

    def test_explicit_av1_requires_experimental_flag(self):
        self.assertEqual(self.cast.resolve_codec("av1", self.log), "h264_vaapi")
        self.assertEqual(
            self.cast.resolve_codec("av1", self.log, allow_experimental_av1=True),
            "av1_vaapi",
        )

    def test_unavailable_encoder_is_skipped(self):
        self.cast._ENCODER_CACHE = {"h264_vaapi"}
        self.assertEqual(
            self.cast.resolve_codec("auto", self.log, codecs=["hevc", "h264"]),
            "h264_vaapi",
        )

    def test_auto_uses_available_encoder_when_h264_vaapi_is_missing(self):
        # #95: the safe default must still be checked against ffmpeg.
        self.cast._ENCODER_CACHE = {"libvpx-vp9"}
        self.assertEqual(
            self.cast.resolve_codec("auto", self.log, codecs=[]),
            "libvpx-vp9",
        )

    def test_explicit_unavailable_encoder_uses_another_installed_encoder(self):
        self.cast._ENCODER_CACHE = {"libvpx-vp9"}
        self.assertEqual(self.cast.resolve_codec("hevc", self.log), "libvpx-vp9")

    def test_no_encoders_available_is_reported(self):
        self.cast._ENCODER_CACHE = set()
        self.assertEqual(
            self.cast.resolve_codec("auto", self.log, codecs=[]),
            "h264_vaapi",
        )
        self.log.error.assert_called_once()


class LanIpTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load()

    def test_usable_ipv4_filters_special_addresses(self):
        self.assertTrue(self.cast._usable_ipv4("192.168.1.5"))
        self.assertFalse(self.cast._usable_ipv4("127.0.0.1"))
        self.assertFalse(self.cast._usable_ipv4("169.254.1.1"))
        self.assertFalse(self.cast._usable_ipv4("0.0.0.0"))
        self.assertFalse(self.cast._usable_ipv4("not-an-ip"))

    def test_lan_ip_uses_default_route_interface(self):
        with mock.patch.object(self.cast, "_default_route_iface", return_value="wlan0"), \
             mock.patch.object(self.cast, "_iface_ipv4", return_value="192.168.1.20"), \
             mock.patch.object(self.cast.socket, "socket") as sock:
            # The connect(("8.8.8.8", 80)) fallback is mocked too: the suite
            # performs no network I/O.
            self.assertEqual(self.cast.lan_ip(), "192.168.1.20")
        sock.return_value.connect.assert_called_once()


class HlsBufferBlockingTest(unittest.TestCase):
    def _buffer(self, **kwargs):
        cast = _load()
        defaults = dict(part_dur=0.5, seg_parts=2, list_parts=4, keep_segments=2)
        defaults.update(kwargs)
        return cast, cast.HlsBuffer(**defaults)

    def test_wait_ready_returns_false_on_timeout(self):
        _cast, buf = self._buffer()
        buf.set_init(b"INIT")
        self.assertFalse(buf.wait_ready(0.05))

    def test_wait_ready_aborts_when_stop_is_set(self):
        _cast, buf = self._buffer()
        stop = threading.Event()
        stop.set()
        self.assertFalse(buf.wait_ready(5.0, stop=stop))

    def test_wait_ready_wakes_on_parts(self):
        _cast, buf = self._buffer()
        buf.set_init(b"INIT")

        def feed():
            time.sleep(0.05)
            buf.add_part(b"P0")
            buf.add_part(b"P1")

        threading.Thread(target=feed, daemon=True).start()
        self.assertTrue(buf.wait_ready(2.0))

    def test_blocking_playlist_waits_for_requested_part(self):
        # seg_parts=3 keeps the segment in progress after the first part: the
        # old seg_parts=2 completed the segment on that first add_part, so the
        # in-progress branch (msn == _seg_seq, part >= len(current_parts))
        # never actually blocked.
        _cast, buf = self._buffer(seg_parts=3)
        buf.set_init(b"INIT")
        buf.add_part(b"P0")
        # Requested msn 0 part 1 is not available yet: only part0 is
        # advertised as a part (the PRELOAD-HINT names the *next* part).
        self.assertEqual(buf.get("stream.m3u8")[0].count(b"#EXT-X-PART:"), 1)

        def feed():
            time.sleep(0.05)
            # The part arrives only via this second add_part: with one part in
            # a 3-part segment the requested part is genuinely not ready.
            buf.add_part(b"P1")

        threading.Thread(target=feed, daemon=True).start()
        started = time.monotonic()
        body = buf.wait_playlist(0, 1, timeout=2.0)
        self.assertGreaterEqual(time.monotonic() - started, 0.04)
        self.assertIn(b"part1.m4s", body)

    def test_blocking_playlist_times_out_with_current_playlist(self):
        _cast, buf = self._buffer()
        buf.set_init(b"INIT")
        buf.add_part(b"P0")
        body = buf.wait_playlist(99, 0, timeout=0.05)
        self.assertIn(b"#EXTM3U", body)

    def test_part_hold_back_matches_validated_spike(self):
        _cast, buf = self._buffer()
        buf.set_init(b"INIT")
        buf.add_part(b"P0")
        body = buf.get("stream.m3u8")[0].decode()
        self.assertIn("PART-HOLD-BACK=1.5", body)

    def test_playlist_window_matches_keep_segments(self):
        cast, buf = self._buffer(seg_parts=1, keep_segments=2)
        buf.set_init(b"INIT")
        for i in range(5):
            p = buf.add_part(bytes([i]))
            buf.add_segment(bytes([i]), [p])
        buffer = buf.get("stream.m3u8")[0].decode()
        self.assertEqual(buffer.count("#EXTINF:"), 2)
        self.assertNotIn("seg0.m4s", buffer)
        self.assertIn("seg4.m4s", buffer)


class ReceiverDropListenerTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load()

    class _Status:
        def __init__(self, state):
            self.player_state = state

    def test_idle_after_playing_reports_one_drop(self):
        drops = []
        listener = self.cast._ReceiverDropListener(drops.append)
        listener.new_media_status(self._Status("PLAYING"))
        listener.new_media_status(self._Status("IDLE"))
        listener.new_media_status(self._Status("IDLE"))
        self.assertEqual(drops, ["receiver idle"])

    def test_idle_before_playing_is_not_a_drop(self):
        drops = []
        listener = self.cast._ReceiverDropListener(drops.append)
        listener.new_media_status(self._Status("IDLE"))
        self.assertEqual(drops, [])

    def test_load_failure_is_a_drop(self):
        drops = []
        listener = self.cast._ReceiverDropListener(drops.append)
        listener.load_media_failed(None, None)
        self.assertEqual(drops, ["receiver load failed"])

    class _ConnStatus:
        def __init__(self, status):
            self.status = status

    def test_connection_loss_after_playing_reports_one_drop(self):
        drops = []
        listener = self.cast._ReceiverDropListener(drops.append)
        listener.new_media_status(self._Status("PLAYING"))
        listener.new_connection_status(self._ConnStatus("DISCONNECTED"))
        listener.new_connection_status(self._ConnStatus("DISCONNECTED"))
        self.assertEqual(drops, ["receiver connection lost"])

    def test_connection_loss_before_playing_is_not_a_drop(self):
        # A transient reconnect during startup must not be mistaken for a
        # drop; a failure that early surfaces as a playback-start timeout.
        drops = []
        listener = self.cast._ReceiverDropListener(drops.append)
        listener.new_connection_status(self._ConnStatus("DISCONNECTED"))
        self.assertEqual(drops, [])

    def test_connected_status_is_not_a_drop(self):
        drops = []
        listener = self.cast._ReceiverDropListener(drops.append)
        listener.new_media_status(self._Status("PLAYING"))
        listener.new_connection_status(self._ConnStatus("CONNECTED"))
        listener.new_connection_status(self._ConnStatus("CONNECTING"))
        self.assertEqual(drops, [])


class ForceTakeoverTest(unittest.TestCase):
    """A native cast app (Spotify) must not swallow the LOAD (Spike M)."""

    def setUp(self):
        self.cast = _load()
        self.log = mock.MagicMock()

    class _FakeCast:
        def __init__(self, app_id, after=None, raises=False):
            self.app_id = app_id
            self._after = after
            self._raises = raises
            self.started = []

        def start_app(self, app_id):
            self.started.append(app_id)
            if self._raises:
                raise RuntimeError("start_app failed")
            if self._after is not None:
                self.app_id = self._after

    def test_already_on_receiver_is_a_noop(self):
        fake = self._FakeCast(self.cast.MEDIA_RECEIVER_APP)
        self.assertTrue(self.cast.force_takeover(fake, self.log))
        self.assertEqual(fake.started, [])

    def test_launches_receiver_and_reports_takeover(self):
        fake = self._FakeCast("AndroidNativeApp", after=self.cast.MEDIA_RECEIVER_APP)
        self.assertTrue(self.cast.force_takeover(fake, self.log))
        self.assertEqual(fake.started, [self.cast.MEDIA_RECEIVER_APP])

    def test_start_app_failure_is_soft(self):
        fake = self._FakeCast("AndroidNativeApp", raises=True)
        self.assertFalse(self.cast.force_takeover(fake, self.log))

    def test_timeout_returns_false(self):
        fake = self._FakeCast("AndroidNativeApp")
        self.assertFalse(self.cast.force_takeover(fake, self.log, timeout=0))

    def test_uses_the_default_media_receiver_app_id(self):
        self.assertEqual(self.cast.MEDIA_RECEIVER_APP, "CC1AD845")


class WaitForPlaybackTest(unittest.TestCase):
    """The LOAD is still IDLE when block_until_active returns (Spike M)."""

    def setUp(self):
        self.cast = _load()

    class _Status:
        def __init__(self, state, reason=None):
            self.player_state = state
            self.idle_reason = reason

    class _FakeMC:
        def __init__(self, statuses):
            self._statuses = list(statuses)
            self._index = 0
            self._last = None

        @property
        def status(self):
            if self._index < len(self._statuses):
                self._last = self._statuses[self._index]
                self._index += 1
            return self._last

    def test_playing_is_success(self):
        mc = self._FakeMC([self._Status("PLAYING")])
        self.assertEqual(self.cast.wait_for_playback(mc, timeout=1), "PLAYING")

    def test_buffering_counts_as_started(self):
        mc = self._FakeMC([self._Status("IDLE"), self._Status("BUFFERING")])
        self.assertEqual(
            self.cast.wait_for_playback(mc, timeout=1, poll=0.01), "BUFFERING"
        )

    def test_idle_error_fails_fast(self):
        mc = self._FakeMC([self._Status("IDLE", "ERROR")])
        self.assertEqual(self.cast.wait_for_playback(mc, timeout=5), "IDLE")

    def test_timeout_returns_last_state(self):
        mc = self._FakeMC([self._Status("IDLE")])
        self.assertEqual(
            self.cast.wait_for_playback(mc, timeout=0.05, poll=0.01), "IDLE"
        )

    def test_stop_aborts_the_wait_immediately(self):
        mc = self._FakeMC([self._Status("IDLE")])
        stop = threading.Event()
        stop.set()
        self.assertEqual(
            self.cast.wait_for_playback(mc, timeout=5, poll=0.01, stop=stop),
            "IDLE",
        )


class CastFromHostTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load()

    def test_tries_the_known_signatures(self):
        calls = []

        def factory(*args, **kwargs):
            calls.append((args, kwargs))
            if len(calls) < 2:
                raise TypeError("wrong signature")
            return "cast-object"

        fake = mock.Mock()
        fake.get_chromecast_from_host = factory
        with mock.patch.dict(sys.modules, {"pychromecast": fake}):
            self.assertEqual(self.cast._cast_from_host("10.0.0.9", self.cast.logging.getLogger("t")),
                             "cast-object")
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0][0][0][0], "10.0.0.9")

    def test_missing_factory_is_an_error(self):
        class FakeModule:
            pass

        with mock.patch.dict(sys.modules, {"pychromecast": FakeModule()}):
            with self.assertRaises(RuntimeError):
                self.cast._cast_from_host("10.0.0.9", self.cast.logging.getLogger("t"))


class EmitAtomicityTest(unittest.TestCase):
    """The segmenter thread emits its terminal phase from another thread."""

    def setUp(self):
        self.cast = _load()

    def test_payload_and_newline_are_one_write(self):
        # print() writes the payload and the newline separately; a main-thread
        # emit can then interleave mid-line and corrupt the JSONL contract.
        writes = []
        fake_stdout = mock.Mock()
        fake_stdout.write.side_effect = writes.append
        with mock.patch.object(self.cast.sys, "stdout", fake_stdout):
            self.cast.emit({"type": "phase", "phase": "error"})
        self.assertEqual(len(writes), 1)
        self.assertTrue(writes[0].endswith("\n"))
        self.assertEqual(json.loads(writes[0]),
                         {"type": "phase", "phase": "error"})


class MainSpawnFailureTest(unittest.TestCase):
    def setUp(self):
        self.cast = _load()

    def test_spawn_failure_emits_error_phase(self):
        emitted = []

        def _explode(args):
            raise FileNotFoundError(2, "No such file or directory: 'wl-screenrec'")

        fake_args = mock.Mock(command="stream")
        with mock.patch.object(self.cast, "parse_args", return_value=fake_args), \
                mock.patch.object(self.cast, "cmd_stream", side_effect=_explode), \
                mock.patch.object(self.cast, "emit", side_effect=emitted.append):
            code = self.cast.main()
        self.assertEqual(code, 1)
        self.assertEqual(len(emitted), 1)
        event = emitted[0]
        self.assertEqual(event["type"], "phase")
        self.assertEqual(event["phase"], "error")
        self.assertIn("stream failed", event["detail"])
        self.assertIn("wl-screenrec", event["detail"])

    def test_success_path_is_not_wrapped(self):
        fake_args = mock.Mock(command="stop")
        with mock.patch.object(self.cast, "parse_args", return_value=fake_args), \
                mock.patch.object(self.cast, "cmd_stop", return_value=0) as stop, \
                mock.patch.object(self.cast, "emit") as emit:
            code = self.cast.main()
        self.assertEqual(code, 0)
        stop.assert_called_once_with(fake_args)
        emit.assert_not_called()


class SegmenterDebugDumpTest(unittest.TestCase):
    """A failed debug write must never kill the segmenter thread (#87)."""

    def setUp(self):
        self.cast = _load()

    def test_oserror_disables_further_dumps(self):
        path = mock.Mock()
        path.name = "part0.m4s"
        path.write_bytes.side_effect = OSError(28, "No space left on device")
        log = mock.Mock()
        state = {"ok": True}

        self.cast._debug_dump(path, b"first", log, state)
        self.assertFalse(state["ok"])
        log.warning.assert_called_once()
        self.cast._debug_dump(path, b"second", log, state)
        path.write_bytes.assert_called_once()


class SegmenterBoxSequenceTest(unittest.TestCase):
    """The box following a moof is not always the media: skip to the mdat."""

    def setUp(self):
        self.cast = _load()

    @staticmethod
    def _box(typ: bytes, payload: bytes = b"") -> bytes:
        return (len(payload) + 8).to_bytes(4, "big") + typ + payload

    def test_moof_prft_mdat_publishes_moof_plus_mdat(self):
        buf = self.cast.HlsBuffer(
            part_dur=0.5, seg_parts=1, list_parts=4, keep_segments=2)
        ftyp = self._box(b"ftyp", b"ftyp-data")
        moov = self._box(b"moov", b"moov-data")
        moof = self._box(b"moof", b"moof-data")
        prft = self._box(b"prft", b"prft-data")
        mdat = self._box(b"mdat", b"mdat-data")
        proc = mock.Mock(stdout=io.BytesIO(ftyp + moov + moof + prft + mdat))
        self.cast.segmenter(proc, buf, logging.getLogger("test"))
        self.assertEqual(buf.init, ftyp + moov)
        # The interleaved prft is dropped; the part is exactly moof+mdat.
        self.assertEqual(buf.parts[0], moof + mdat)
        self.assertEqual(buf.get_parts([0]), moof + mdat)

    def test_eof_after_moof_is_terminal_not_a_clean_stop(self):
        # A stream cut off right after a moof is truncated mid-part: ffmpeg
        # has not finished writing, so this must surface through the terminal
        # error path instead of a silent, phase-freezing stop.
        buf = self.cast.HlsBuffer(
            part_dur=0.5, seg_parts=1, list_parts=4, keep_segments=2)
        ftyp = self._box(b"ftyp", b"ftyp-data")
        moov = self._box(b"moov", b"moov-data")
        moof = self._box(b"moof", b"moof-data")
        proc = mock.Mock(stdout=io.BytesIO(ftyp + moov + moof))
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.segmenter(proc, buf, logging.getLogger("test"))
        self.assertEqual(buf.init, ftyp + moov)
        self.assertEqual(buf.parts, {})

    def test_search_exhausted_without_mdat_is_terminal_through_the_guard(self):
        # More than the bounded number of interleaved boxes without an mdat is
        # a malformed stream, not a clean stop: guarded_segmenter must report
        # the error phase, mark the session stopped and terminate ffmpeg.
        moof = self._box(b"moof", b"moof-data")
        prfts = b"".join(self._box(b"prft", b"prft") for _ in range(8))
        GuardedSegmenterTest._assert_terminal_error(
            self, io.BytesIO(moof + prfts + self._box(b"moof", b"more")))

    def test_eof_after_moof_is_terminal_through_the_guard(self):
        moof = self._box(b"moof", b"moof-data")
        GuardedSegmenterTest._assert_terminal_error(
            self, io.BytesIO(moof + self._box(b"moof", b"trailing")))

    def test_eof_after_moov_exits_cleanly(self):
        # A genuine EOF after the init segment is a clean stop, not an error.
        buf = self.cast.HlsBuffer(
            part_dur=0.5, seg_parts=1, list_parts=4, keep_segments=2)
        ftyp = self._box(b"ftyp", b"ftyp-data")
        moov = self._box(b"moov", b"moov-data")
        proc = mock.Mock(stdout=io.BytesIO(ftyp + moov))
        self.cast.segmenter(proc, buf, logging.getLogger("test"))
        self.assertEqual(buf.init, ftyp + moov)

    def test_moof_before_its_mdat_never_borrows_a_later_moof_media(self):
        # moof prft moof mdat: the second moof proves the stream is
        # desynchronised. The later mdat must not be published under the
        # earlier moof's header, so parsing stops through the error path.
        buf = self.cast.HlsBuffer(
            part_dur=0.5, seg_parts=1, list_parts=4, keep_segments=2)
        ftyp = self._box(b"ftyp", b"ftyp-data")
        moov = self._box(b"moov", b"moov-data")
        moof = self._box(b"moof", b"moof-data")
        prft = self._box(b"prft", b"prft-data")
        second = self._box(b"moof", b"second-moof")
        mdat = self._box(b"mdat", b"mdat-data")
        proc = mock.Mock(stdout=io.BytesIO(ftyp + moov + moof + prft + second + mdat))
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.segmenter(proc, buf, logging.getLogger("test"))
        self.assertEqual(buf.parts, {})


class GuardedSegmenterTest(unittest.TestCase):
    """A segmenter crash must surface as a terminal error phase, not silence."""

    def setUp(self):
        self.cast = _load()

    def test_crash_emits_error_phase_and_marks_stopped(self):
        emitted = []

        class _ExplodingReader:
            def read(self, _n):
                raise RuntimeError("pipe exploded")

        proc = mock.Mock(stdout=_ExplodingReader())
        buf = self.cast.HlsBuffer()
        with mock.patch.object(self.cast, "emit", side_effect=emitted.append), \
                mock.patch.object(self.cast.session_state,
                                  "mark_stopped") as mark_stopped:
            self.cast.guarded_segmenter(proc, buf, logging.getLogger("test"))
        self.assertEqual(emitted[0]["type"], "phase")
        self.assertEqual(emitted[0]["phase"], "error")
        mark_stopped.assert_called_once_with("error")
        # Terminate ffmpeg so the monitor loop wakes up and unwinds instead of
        # waiting on a reader that will never drain the pipe again.
        proc.terminate.assert_called_once()

    def test_clean_exit_does_not_report(self):
        buf = self.cast.HlsBuffer()
        proc = mock.Mock(stdout=io.BytesIO(b""))
        with mock.patch.object(self.cast, "emit") as emit, \
                mock.patch.object(self.cast.session_state,
                                  "mark_stopped") as mark_stopped:
            self.cast.guarded_segmenter(proc, buf, logging.getLogger("test"))
        emit.assert_not_called()
        mark_stopped.assert_not_called()
        proc.terminate.assert_not_called()

    def _assert_terminal_error(self, stdout):
        """A rejected box routes into the guarded error path, not a silent stop.

        A silent return here stops draining ffmpeg's stdout: the pipe fills,
        the capture wedges behind it, and the phase stays "casting" forever.
        """
        emitted = []
        buf = self.cast.HlsBuffer()
        proc = mock.Mock(stdout=stdout)
        with mock.patch.object(self.cast, "emit", side_effect=emitted.append), \
                mock.patch.object(self.cast.session_state,
                                  "mark_stopped") as mark_stopped:
            self.cast.guarded_segmenter(proc, buf, logging.getLogger("test"))
        self.assertEqual(emitted[0]["type"], "phase")
        self.assertEqual(emitted[0]["phase"], "error")
        mark_stopped.assert_called_once_with("error")
        # Terminate ffmpeg so the monitor loop wakes up and unwinds.
        proc.terminate.assert_called_once()

    def test_truncated_body_is_terminal(self):
        ftyp = (8 + 9).to_bytes(4, "big") + b"ftyp" + b"ftyp-data"
        moov = (8 + 9).to_bytes(4, "big") + b"moov" + b"moov-data"
        # moof header declares 20 bytes but only 4 payload bytes arrive.
        truncated = (20).to_bytes(4, "big") + b"moof" + b"shor"
        self._assert_terminal_error(io.BytesIO(ftyp + moov + truncated))

    def test_oversized_size_is_terminal(self):
        ftyp = (8 + 9).to_bytes(4, "big") + b"ftyp" + b"ftyp-data"
        moov = (8 + 9).to_bytes(4, "big") + b"moov" + b"moov-data"
        oversized = (0x40000000).to_bytes(4, "big") + b"moof" + b"junk"
        self._assert_terminal_error(io.BytesIO(ftyp + moov + oversized))


class DeviceCacheWriteTest(unittest.TestCase):
    """devices.json must be written atomically and symlink-safe."""

    def setUp(self):
        self.cast = _load()
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        base = Path(self._tmp.name)
        self.state_dir = base / "state"
        self.state_dir.mkdir()
        self.cast.STATE_DIR = self.state_dir
        self.cast.DEVICE_CACHE = self.state_dir / "devices.json"

    def test_cache_write_does_not_follow_a_pre_planted_symlink(self):
        # Same attack surface as session.json's tmp path: a pre-planted
        # symlink must never be followed by the cache write.
        victim = self.state_dir / "victim.txt"
        victim.write_text("do not touch", encoding="utf-8")
        link = self.state_dir / "devices.json.tmp"
        link.symlink_to(victim)
        self.cast._save_cache({"dev-1": {"codecs": ["h264"]}})
        self.assertEqual(victim.read_text(encoding="utf-8"), "do not touch")
        self.assertTrue(link.is_symlink())
        self.assertEqual(self.cast._load_cache(), {"dev-1": {"codecs": ["h264"]}})


class ReadBoxValidationTest(unittest.TestCase):
    """Invalid ISO-BMFF box sizes must be rejected, not read to EOF (#147)."""

    def setUp(self):
        self.cast = _load()

    @staticmethod
    def _box_header(size, typ=b"moov"):
        return size.to_bytes(4, "big") + typ

    def test_normal_box_accepted(self):
        stream = io.BytesIO(self._box_header(8) + b"")
        typ, box = self.cast.read_box(stream)
        self.assertEqual(typ, b"moov")
        self.assertEqual(box, self._box_header(8))

    def test_extended_box_accepted(self):
        payload = b"payload"
        stream = io.BytesIO(
            self._box_header(1) + (16 + len(payload)).to_bytes(8, "big") + payload
        )
        typ, box = self.cast.read_box(stream)
        self.assertEqual(typ, b"moov")
        self.assertEqual(len(box), 16 + len(payload))

    def test_box_to_eof_rejected(self):
        # size == 0 means "extend to EOF"; on the endless ffmpeg pipe that is
        # an unbounded read, so it is rejected like a malformed size (#152).
        stream = io.BytesIO(self._box_header(0) + b"rest of data")
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)

    def test_box_to_eof_never_reads_unbounded(self):
        class Pipe:
            def __init__(self, data):
                self.data = data
                self.calls = []

            def read(self, n=-1):
                self.calls.append(n)
                if n is None or n < 0:
                    raise AssertionError("read_box issued an unbounded read")
                chunk, self.data = self.data[:n], self.data[n:]
                return chunk

        stream = Pipe(self._box_header(0) + b"rest of data")
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)
        self.assertNotIn(-1, stream.calls)

    def test_undersized_box_rejected(self):
        for size in range(1, 8):
            with self.subTest(size=size):
                stream = io.BytesIO(self._box_header(size) + b"junk")
                with self.assertRaises(self.cast.MalformedStream):
                    self.cast.read_box(stream)

    def test_undersized_extended_box_rejected(self):
        for size in range(1, 16):
            with self.subTest(size=size):
                stream = io.BytesIO(self._box_header(1) + size.to_bytes(8, "big"))
                with self.assertRaises(self.cast.MalformedStream):
                    self.cast.read_box(stream)

    def test_truncated_extended_header_rejected(self):
        stream = io.BytesIO(self._box_header(1) + b"\x00")
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)

    def test_truncated_header_rejected(self):
        stream = io.BytesIO(b"\x00\x00\x00")
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)

    def test_truncated_body_rejected(self):
        # ffmpeg killed mid-write: fewer payload bytes than the header
        # declared. The partial box must never be published as a segment the
        # receiver cannot parse (#147 follow-up).
        stream = io.BytesIO(self._box_header(20) + b"shor")
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)

    def test_truncated_extended_body_rejected(self):
        stream = io.BytesIO(
            self._box_header(1) + (16 + 8).to_bytes(8, "big") + b"short"
        )
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)

    def test_oversized_box_rejected(self):
        # A corrupt size would otherwise block read() until 1 GiB accumulates
        # or EOF, deadlocking ffmpeg + capture with the phase stuck "casting".
        stream = io.BytesIO(self._box_header(0x40000000) + b"junk")
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)

    def test_oversized_extended_box_rejected(self):
        stream = io.BytesIO(
            self._box_header(1) + (self.cast.MAX_BOX_SIZE + 1).to_bytes(8, "big")
        )
        with self.assertRaises(self.cast.MalformedStream):
            self.cast.read_box(stream)

    def test_empty_stream_is_clean_eof_not_an_error(self):
        # A genuine EOF is a clean stop (ffmpeg finished), not a malformed
        # stream: the segmenter relies on the distinction to exit quietly.
        self.assertEqual(self.cast.read_box(io.BytesIO(b"")), (None, None))


class HlsHandlerSurfaceTest(unittest.TestCase):
    """The HTTP surface must survive hostile receivers and dropped sockets."""

    def setUp(self):
        self.cast = _load()
        buf = self.cast.HlsBuffer(
            part_dur=0.5, seg_parts=2, list_parts=4, keep_segments=2)
        buf.set_init(b"INIT")
        self.buf = buf

    def _serve(self):
        handler = self.cast.make_handler(self.buf, logging.getLogger("test"))
        server = self.cast._HlsServer(("127.0.0.1", 0), handler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        return port

    def test_stalled_keepalive_connections_cannot_wedge_the_server(self):
        # BaseHTTPRequestHandler honours `timeout` on the socket for the
        # keep-alive readline; without it enough stalled receivers park every
        # handler thread and the server refuses all future connections while
        # the phase stays "casting".
        handler = self.cast.make_handler(self.buf, logging.getLogger("test"))
        self.assertEqual(handler.timeout, 30)
        self.assertTrue(self.cast._HlsServer.daemon_threads)

    def test_404_still_carries_cors_headers(self):
        # An evicted-segment 404 used send_error, which emits no CORS headers:
        # the receiver saw an opaque CORS failure instead of a plain miss.
        port = self._serve()
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        self.addCleanup(conn.close)
        conn.request("GET", "/missing.m4s")
        resp = conn.getresponse()
        self.assertEqual(resp.status, 404)
        self.assertEqual(resp.getheader("Access-Control-Allow-Origin"), "*")
        resp.read()

    def test_head_404_still_carries_cors_headers(self):
        port = self._serve()
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        self.addCleanup(conn.close)
        conn.request("HEAD", "/missing.m4s")
        resp = conn.getresponse()
        self.assertEqual(resp.status, 404)
        self.assertEqual(resp.getheader("Access-Control-Allow-Origin"), "*")
        resp.read()

    def test_write_body_swallows_connection_errors(self):
        # A receiver hanging up mid-response is routine; the handler must
        # return quietly instead of letting a traceback escape into the log.
        handler_cls = self.cast.make_handler(self.buf, logging.getLogger("test"))
        handler = object.__new__(handler_cls)

        class _BrokenWfile:
            def write(self, _data):
                raise ConnectionResetError(104, "Connection reset by peer")

        handler.wfile = _BrokenWfile()
        handler.client_address = ("192.0.2.7", 1234)
        handler.close_connection = False
        handler._write_body(b"payload")
        self.assertTrue(handler.close_connection)

    def test_handle_error_swallows_socket_errors_but_not_bugs(self):
        handler = self.cast.make_handler(self.buf, logging.getLogger("test"))
        server = self.cast._HlsServer(("127.0.0.1", 0), handler)
        self.addCleanup(server.server_close)

        try:
            raise ConnectionResetError(104, "reset")
        except ConnectionResetError:
            with contextlib.redirect_stderr(io.StringIO()) as err:
                server.handle_error(None, ("192.0.2.7", 1234))
        self.assertNotIn("Traceback", err.getvalue())

        try:
            raise RuntimeError("genuine bug")
        except RuntimeError:
            with contextlib.redirect_stderr(io.StringIO()) as err:
                server.handle_error(None, ("192.0.2.7", 1234))
        self.assertIn("Traceback", err.getvalue())


class CaptureDiagnosticsTest(unittest.TestCase):
    """Bitrate units differ 8x and capture stderr must stay diagnosable."""

    def setUp(self):
        self.cast = _load()

    def test_megabit_suffix_converts_to_bytes_per_second(self):
        self.assertEqual(self.cast.bitrate_to_bytes("6M"), "750000")

    def test_kilo_suffix_converts_to_bytes_per_second(self):
        self.assertEqual(self.cast.bitrate_to_bytes("1500K"), "187500")

    def test_plain_number_converts_to_bytes_per_second(self):
        self.assertEqual(self.cast.bitrate_to_bytes("6000000"), "750000")

    def test_unparsable_value_passes_through_unchanged(self):
        self.assertEqual(self.cast.bitrate_to_bytes("junk"), "junk")
        self.assertEqual(self.cast.bitrate_to_bytes(""), "")

    def test_tail_reads_the_last_characters_of_a_log(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "capture.log"
            path.write_text("a" * 600 + "VAAPI init failed", encoding="utf-8")
            tail = self.cast._tail_text(path, limit=500)
            self.assertLessEqual(len(tail), 500)
            self.assertIn("VAAPI init failed", tail)

    def test_tail_of_missing_or_absent_log_is_empty(self):
        self.assertEqual(self.cast._tail_text(None), "")
        self.assertEqual(self.cast._tail_text(Path("/nonexistent/capture.log")), "")

    def test_tail_is_stripped(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "capture.log"
            path.write_text("  \n VAAPI init failed \n ", encoding="utf-8")
            self.assertEqual(self.cast._tail_text(path), "VAAPI init failed")

    def test_exit_detail_includes_the_stderr_tail(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "capture.log"
            path.write_text("Cannot open display", encoding="utf-8")
            detail = self.cast._capture_exit_detail(path)
        self.assertTrue(detail.startswith("capture/encode exited"))
        self.assertIn("Cannot open display", detail)

    def test_exit_detail_without_a_log_is_the_bare_detail(self):
        self.assertEqual(self.cast._capture_exit_detail(None),
                         "capture/encode exited")

    def test_wayland_display_missing_is_reported(self):
        env = {"XDG_RUNTIME_DIR": "/run/user/1000"}
        self.assertEqual(self.cast._wayland_ready(env),
                         "no Wayland display; set WAYLAND_DISPLAY")

    def test_runtime_dir_missing_is_reported(self):
        env = {"WAYLAND_DISPLAY": "wayland-0"}
        self.assertIn("XDG_RUNTIME_DIR", self.cast._wayland_ready(env))

    def test_ready_environment_is_quiet(self):
        env = {"WAYLAND_DISPLAY": "wayland-0", "XDG_RUNTIME_DIR": "/run/user/1000"}
        self.assertEqual(self.cast._wayland_ready(env), "")


    def test_blocking_reload_query_parsing_and_empty_playlist_404(self):
        buf = self.cast.HlsBuffer(
            part_dur=0.5, seg_parts=2, list_parts=4, keep_segments=2)
        handler = self.cast.make_handler(buf, logging.getLogger("test"))
        server = self.cast._HlsServer(("127.0.0.1", 0), handler)
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        self.addCleanup(conn.close)

        # Malformed _HLS_msn/_HLS_part fall back to msn=0/part=0 instead of a
        # 500, and an empty playlist has nothing to hold the request for: the
        # blocking reload 404s immediately -- with CORS headers intact.
        for query in ("?_HLS_msn=abc&_HLS_part=x", "?_HLS_msn=0&_HLS_part=0"):
            conn.request("GET", "/stream.m3u8" + query)
            resp = conn.getresponse()
            self.assertEqual(resp.status, 404)
            self.assertEqual(resp.getheader("Access-Control-Allow-Origin"), "*")
            resp.read()

        # A resolved msn returns the current playlist.
        buf.set_init(b"INIT")
        p0 = buf.add_part(b"P0")
        p1 = buf.add_part(b"P1")
        buf.add_segment(b"P0P1", [p0, p1])
        conn.request("GET", "/stream.m3u8?_HLS_msn=0&_HLS_part=0")
        resp = conn.getresponse()
        body = resp.read()
        self.assertEqual(resp.status, 200)
        self.assertEqual(resp.getheader("Access-Control-Allow-Origin"), "*")
        self.assertIn(b"seg0.m4s", body)

    def test_stream_requires_the_session_token_prefix(self):
        # Without the token any web page could fetch the live screen through
        # the wildcard CORS header; the receiver follows relative URIs, so the
        # prefix is transparent to it.
        buf = self.cast.HlsBuffer(
            part_dur=0.5, seg_parts=2, list_parts=4, keep_segments=2)
        buf.set_init(b"INIT")
        handler = self.cast.make_handler(
            buf, logging.getLogger("test"), "s3cret-token")
        server = self.cast._HlsServer(("127.0.0.1", 0), handler)
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        self.addCleanup(conn.close)

        for method, path in (
            ("GET", "/stream.m3u8"),
            ("HEAD", "/init.mp4"),
            ("GET", "/s3cret-tokenX/stream.m3u8"),
        ):
            conn.request(method, path)
            resp = conn.getresponse()
            self.assertEqual(resp.status, 404, f"{method} {path}")
            resp.read()

        for method, path in (
            ("GET", "/s3cret-token/init.mp4"),
            ("HEAD", "/s3cret-token/init.mp4"),
            ("OPTIONS", "/s3cret-token/stream.m3u8"),
        ):
            conn.request(method, path)
            resp = conn.getresponse()
            self.assertIn(resp.status, (200, 204), f"{method} {path}")
            resp.read()


class StreamSetupUnwindTest(unittest.TestCase):
    """Setup failures inside cmd_stream must unwind the server and state (#80)."""

    def setUp(self):
        self.cast = _load()

    def test_mkdtemp_failure_shuts_down_server_and_marks_stopped(self):
        server = mock.Mock()
        emitted = []
        args = argparse.Namespace(
            debug=False, device="device-uuid", host="", output="HEADLESS-1",
            codec="auto", fps=30, bitrate="6M", port=7236,
            render_node="auto", backend="auto", experimental_av1=False,
            gop=0, part_dur=1.0, seg_parts=5, list_parts=10,
            keep_segments=10, no_ll=False, duration=0.0,
        )
        with mock.patch.object(self.cast, "setup_logging", return_value=mock.Mock()), \
                mock.patch.dict(sys.modules, {"pychromecast": mock.Mock()}), \
                mock.patch.object(self.cast.signal, "signal"), \
                mock.patch.object(self.cast.session_state, "update_active"), \
                mock.patch.object(self.cast.session_state, "device_info",
                                  return_value={"host": "192.168.0.10"}), \
                mock.patch.object(self.cast.session_state,
                                  "mark_stopped") as mark_stopped, \
                mock.patch.object(self.cast.session_state,
                                  "mark_stopped_if") as mark_stopped_if, \
                mock.patch.object(self.cast, "resolve_codec", return_value="h264"), \
                mock.patch.object(self.cast, "detect_render_node", return_value=""), \
                mock.patch.object(self.cast, "detect_capture_backend",
                                  return_value="wf-recorder"), \
                mock.patch.object(self.cast, "_wayland_ready", return_value=""), \
                mock.patch.object(self.cast, "lan_ip", return_value="192.168.0.10"), \
                mock.patch.object(self.cast, "_HlsServer",
                                  return_value=server), \
                mock.patch.object(self.cast.threading, "Thread"), \
                mock.patch.object(self.cast.tempfile, "mkdtemp",
                                  side_effect=OSError(28, "No space left on device")), \
                mock.patch.object(self.cast, "emit", side_effect=emitted.append):
            code = self.cast.cmd_stream(args)

        self.assertEqual(code, 1)
        server.shutdown.assert_called_once()
        server.server_close.assert_called_once()
        mark_stopped_if.assert_called_once_with(mock.ANY, "error")
        self.assertTrue(any(e.get("phase") == "error" for e in emitted))


class StreamTerminalPhaseTest(unittest.TestCase):
    """#94/#97: error exits must not be reported as a clean stop afterwards."""

    def setUp(self):
        self.cast = _load()

    def _run(self, *, ready=True, playback="PLAYING", select_cast="default",
             cap_exit=False, stop_on_signal=False, wait_raises=False, state=None,
             takeover=False):
        emitted = []
        server = mock.Mock()
        cap = mock.Mock()
        cap.poll.return_value = 1 if cap_exit else None
        ff = mock.Mock()
        ff.poll.return_value = None
        receiver = mock.Mock()
        args = argparse.Namespace(
            debug=False, device="device-uuid", host="", output="HEADLESS-1",
            codec="auto", fps=30, bitrate="6M", port=7236,
            render_node="auto", backend="auto", experimental_av1=False,
            gop=0, part_dur=1.0, seg_parts=5, list_parts=10,
            keep_segments=10, no_ll=False, duration=0.0,
        )
        buf = mock.Mock()
        buf.wait_ready.return_value = ready

        def _record_signal(sig, fn):
            if stop_on_signal and sig == signal.SIGTERM:
                # Simulate a stop arriving right at handler-install time: the
                # engine must abort the startup into its finally path.
                fn(sig, None)

        rmtree = None
        if wait_raises:
            ff.wait.side_effect = subprocess.TimeoutExpired("ffmpeg", 5)
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.object(self.cast, "setup_logging",
                                                  return_value=mock.Mock()))
            pychromecast = mock.Mock()
            pychromecast.get_chromecasts.return_value = ([], None)
            stack.enter_context(mock.patch.dict(sys.modules, {"pychromecast": pychromecast}))
            stack.enter_context(mock.patch.object(self.cast.signal, "signal",
                                                  side_effect=_record_signal))
            stack.enter_context(mock.patch.object(self.cast.session_state, "update_active"))
            stack.enter_context(mock.patch.object(
                self.cast.session_state, "update_active_if",
                return_value=not takeover))
            stack.enter_context(mock.patch.object(self.cast.session_state, "device_info",
                                                  return_value={"host": "192.168.0.10"}))
            mark_stopped_if = stack.enter_context(
                mock.patch.object(self.cast.session_state, "mark_stopped_if"))
            stack.enter_context(mock.patch.object(self.cast, "resolve_codec",
                                                  return_value="h264"))
            stack.enter_context(mock.patch.object(self.cast, "detect_render_node",
                                                  return_value=""))
            stack.enter_context(mock.patch.object(self.cast, "detect_capture_backend",
                                                  return_value="wf-recorder"))
            stack.enter_context(mock.patch.object(self.cast, "_wayland_ready",
                                                  return_value=""))
            stack.enter_context(mock.patch.object(self.cast, "lan_ip",
                                                  return_value="192.168.0.10"))
            stack.enter_context(mock.patch.object(self.cast, "_HlsServer",
                                                  return_value=server))
            stack.enter_context(mock.patch.object(self.cast.threading, "Thread"))
            stack.enter_context(mock.patch.object(self.cast.tempfile, "mkdtemp",
                                                  return_value="/tmp/omascreencast-test"))
            stack.enter_context(mock.patch.object(self.cast.os, "mkfifo"))
            stack.enter_context(mock.patch.object(self.cast.subprocess, "Popen",
                                                  side_effect=[cap, ff]))
            stack.enter_context(mock.patch.object(self.cast, "segmenter"))
            stack.enter_context(mock.patch.object(self.cast, "HlsBuffer", return_value=buf))
            stack.enter_context(mock.patch.object(self.cast, "_select_cast",
                                                  return_value=receiver if select_cast == "default" else select_cast))
            stack.enter_context(mock.patch.object(self.cast, "force_takeover",
                                                  return_value=True))
            stack.enter_context(mock.patch.object(self.cast, "wait_for_playback",
                                                  return_value=playback))
            stack.enter_context(mock.patch.object(self.cast.time, "sleep"))
            stack.enter_context(mock.patch.object(self.cast, "emit", side_effect=emitted.append))
            if state is not None:
                rmtree = stack.enter_context(
                    mock.patch.object(self.cast.shutil, "rmtree"))
            code = self.cast.cmd_stream(args)
        if state is not None:
            state.update(cap=cap, ff=ff, server=server, receiver=receiver,
                         buf=buf, rmtree=rmtree)
        return code, mark_stopped_if, emitted

    def _assert_error_exit(self, code, mark_stopped_if, emitted):
        self.assertEqual(code, 1)
        mark_stopped_if.assert_called_once_with(mock.ANY, "error")
        self.assertTrue(any(e.get("phase") == "error" for e in emitted))
        self.assertFalse(any(e.get("phase") == "idle" for e in emitted))

    def test_no_segments_returns_error_terminal_phase(self):
        self._assert_error_exit(*self._run(ready=False))

    def test_receiver_not_found_returns_error_terminal_phase(self):
        self._assert_error_exit(*self._run(select_cast=None))

    def test_playback_failure_returns_error_terminal_phase(self):
        self._assert_error_exit(*self._run(playback="IDLE"))

    def test_pipeline_exit_returns_error_terminal_phase(self):
        self._assert_error_exit(*self._run(cap_exit=True))

    def test_stop_during_startup_aborts_into_the_finally(self):
        # session.py SIGKILLs 6 s in; a stop arriving during the (tens of
        # seconds) startup must unwind via the finally with a "stopped" phase
        # instead of skipping teardown and freezing the record on "starting".
        code, mark_stopped_if, emitted = self._run(stop_on_signal=True)
        self.assertEqual(code, 0)
        mark_stopped_if.assert_called_once_with(mock.ANY, "stopped")
        self.assertFalse(any(e.get("phase") == "error" for e in emitted))
        self.assertFalse(any(e.get("phase") == "idle" for e in emitted))

    def test_record_taken_over_during_startup_is_never_stamped(self):
        # A concurrent create replaced the record between the startup
        # registration and the cast write: the engine must neither stamp the
        # newer session's record nor report a casting phase for it.
        code, mark_stopped_if, emitted = self._run(takeover=True)
        self.assertEqual(code, 1)
        self.assertFalse(any(e.get("phase") == "casting" for e in emitted))
        self.assertFalse(any(e.get("phase") == "error" for e in emitted))
        mark_stopped_if.assert_called_once_with(mock.ANY)

    def test_guarded_writes_receive_this_engine_snapshot(self):
        state = {}
        code, mark_stopped_if, emitted = self._run(cap_exit=True, state=state)
        self.assertEqual(code, 1)
        snapshot = mark_stopped_if.call_args[0][0]
        self.assertEqual(snapshot["pid"], self.cast.os.getpid())
        self.assertEqual(snapshot["name"], "HEADLESS-1")

    def test_connection_listener_is_registered_alongside_media_status(self):
        # A receiver whose Cast channel dies produces no media-status
        # callback: the connection-status listener is what notices it.
        state = {}
        self._run(cap_exit=True, state=state)
        receiver = state["receiver"]
        media_listener = receiver.media_controller.register_status_listener.call_args[0][0]
        receiver.register_connection_listener.assert_called_once_with(media_listener)

    def test_teardown_interrupts_pipeline_and_removes_run_dir(self):
        state = {}
        self._run(cap_exit=True, state=state)
        for proc in (state["cap"], state["ff"]):
            proc.send_signal.assert_called_once_with(signal.SIGINT)
            proc.wait.assert_called_once_with(timeout=5)
        state["rmtree"].assert_called_once_with(
            Path("/tmp/omascreencast-test"), ignore_errors=True)

    def test_teardown_kills_a_process_that_ignores_the_interrupt(self):
        state = {}
        self._run(cap_exit=True, state=state, wait_raises=True)
        ff = state["ff"]
        ff.send_signal.assert_called_once_with(signal.SIGINT)
        ff.wait.assert_any_call(timeout=5)
        ff.kill.assert_called_once()
        # kill() alone leaves a zombie: the forced kill is reaped afterwards.
        ff.wait.assert_any_call(timeout=2)

    def test_missing_capture_backend_fails_before_binding(self):
        args = argparse.Namespace(
            debug=False, codec="auto", fps=30, render_node="auto", backend="auto",
            experimental_av1=False, device="device-uuid", host="", no_ll=False,
            output="HEADLESS-1", bitrate="6M", port=7236, gop=0,
        )
        emitted = []
        with mock.patch.object(self.cast, "setup_logging", return_value=mock.Mock()), \
                mock.patch.dict(sys.modules, {"pychromecast": mock.Mock()}), \
                mock.patch.object(self.cast.session_state, "update_active"), \
                mock.patch.object(self.cast.session_state, "device_info",
                                  return_value={}), \
                mock.patch.object(self.cast.session_state, "mark_stopped_if") as mark_stopped_if, \
                mock.patch.object(self.cast, "resolve_codec", return_value="h264"), \
                mock.patch.object(self.cast, "detect_render_node", return_value=""), \
                mock.patch.object(self.cast, "detect_capture_backend",
                                  side_effect=RuntimeError("no capture backend")), \
                mock.patch.object(self.cast.http.server, "ThreadingHTTPServer") as server, \
                mock.patch.object(self.cast, "emit", side_effect=emitted.append):
            code = self.cast.cmd_stream(args)
        self.assertEqual(code, 1)
        mark_stopped_if.assert_called_once_with(
            {"pid": os.getpid(), "name": "HEADLESS-1"}, "error")
        server.assert_not_called()
        self.assertTrue(any(e.get("phase") == "error" for e in emitted))


class EngineIdentityGuardTest(unittest.TestCase):
    """The engine must never stamp a newer session's record.

    A stop landing between the startup-abort check and the cast/stop write
    used to make an old engine merge pid-less "stopped" into a concurrent
    create's fresh record, killing the new session's follower/panel.
    """

    def setUp(self):
        self.cast = _load()
        self.state = self.cast.session_state
        _isolate_state_paths(self, self.state)

    def test_cast_write_skips_a_record_taken_over_by_another_pid(self):
        snapshot = self.state.update_active(
            {"pid": 111, "name": "HEADLESS-1", "phase": "starting"})
        # A concurrent create replaces the record between start and cast.
        self.state.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 222, "phase": "starting"}})
        self.assertFalse(self.state.update_active_if(
            snapshot, {"phase": "casting", "pid": 111}))
        fresh = self.state.load()["active"]
        self.assertEqual(fresh["pid"], 222)
        self.assertEqual(fresh["phase"], "starting")

    def test_stop_skips_a_record_taken_over_by_another_pid(self):
        snapshot = self.state.update_active(
            {"pid": 111, "name": "HEADLESS-1", "phase": "casting"})
        self.state.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 222, "phase": "starting"}})
        self.assertFalse(self.state.mark_stopped_if(snapshot, "stopped"))
        fresh = self.state.load()["active"]
        self.assertEqual(fresh["pid"], 222)
        self.assertEqual(fresh["phase"], "starting")

    def test_stop_stamps_its_own_record(self):
        snapshot = self.state.update_active(
            {"pid": 111, "name": "HEADLESS-1", "phase": "casting"})
        self.assertTrue(self.state.mark_stopped_if(snapshot, "stopped"))
        active = self.state.load()["active"]
        self.assertIsNone(active["pid"])
        self.assertEqual(active["phase"], "stopped")

    def test_stop_stamps_again_after_its_own_earlier_stop(self):
        # guarded_segmenter already stamped "error" (pid cleared, terminal
        # phase): the teardown stop is still the same incarnation.
        snapshot = self.state.update_active(
            {"pid": 111, "name": "HEADLESS-1", "phase": "starting"})
        self.state.mark_stopped("error")
        self.assertTrue(self.state.mark_stopped_if(snapshot, "stopped"))
        self.assertEqual(self.state.load()["active"]["phase"], "stopped")

    def test_guarded_writers_refuse_an_absent_record(self):
        # No record on disk at all: both helpers must return False and write
        # nothing — a guarded update must not resurrect a record from a
        # snapshot of a session that is already gone.
        snapshot = {"pid": 111, "name": "HEADLESS-1", "phase": "starting"}
        self.assertFalse(self.state.STATE_FILE.exists())
        self.assertFalse(self.state.update_active_if(
            snapshot, {"phase": "casting"}))
        self.assertFalse(self.state.mark_stopped_if(snapshot, "stopped"))
        self.assertFalse(self.state.STATE_FILE.exists())
        self.assertIsNone(self.state.load().get("active"))

    def test_guarded_writers_refuse_an_empty_record(self):
        # A present-but-empty record is just as absent for identity purposes.
        self.state.save({"version": 1, "active": {}})
        snapshot = {"pid": 111, "name": "HEADLESS-1", "phase": "starting"}
        self.assertFalse(self.state.update_active_if(
            snapshot, {"phase": "casting"}))
        self.assertFalse(self.state.mark_stopped_if(snapshot, "stopped"))
        self.assertEqual(self.state.load().get("active"), {})


class CmdStopIdentityGuardTest(unittest.TestCase):
    """cmd_stop must stamp only the record it read before stopping the pid.

    The pre-stop snapshot is read before the up-to-~6 s stop_process wait; a
    concurrent create installing a fresh record during that wait must never
    be stamped pid-less "stopped" by the stop.
    """

    def setUp(self):
        self.cast = _load()
        self.state = self.cast.session_state
        _isolate_state_paths(self, self.state)

    def _run_stop(self, stop_process):
        emitted = []
        with mock.patch.object(self.cast, "setup_logging", return_value=mock.Mock()), \
                mock.patch.object(self.cast.session_state,
                                  "stop_process", side_effect=stop_process), \
                mock.patch.object(self.cast, "emit", side_effect=emitted.append):
            code = self.cast.cmd_stop(argparse.Namespace())
        return code, emitted

    def test_stop_does_not_stamp_a_record_taken_over_while_stopping(self):
        self.state.update_active(
            {"pid": 111, "name": "HEADLESS-1", "phase": "casting"})

        def _takeover(pid):
            # A concurrent create installs a fresh record while the old pid
            # is being waited on, then the old pid exits.
            self.state.save({"version": 1, "active": {
                "name": "HEADLESS-1", "pid": 222, "phase": "starting"}})
            return True

        code, emitted = self._run_stop(_takeover)
        self.assertEqual(code, 0)
        fresh = self.state.load()["active"]
        self.assertEqual(fresh["pid"], 222)
        self.assertEqual(fresh["phase"], "starting")
        # The stop cannot honestly report the session as idle either.
        self.assertEqual(emitted, [])

    def test_stop_stamps_its_own_record(self):
        self.state.update_active(
            {"pid": 111, "name": "HEADLESS-1", "phase": "casting"})
        code, emitted = self._run_stop(lambda pid: True)
        self.assertEqual(code, 0)
        active = self.state.load()["active"]
        self.assertIsNone(active["pid"])
        self.assertEqual(active["phase"], "stopped")
        self.assertTrue(any(e.get("phase") == "idle" for e in emitted))


    def test_stop_with_no_record_reports_idle_and_writes_nothing(self):
        # A stop with no active record must tear down cleanly: idle event,
        # nothing stopped, and no record resurrected onto disk.
        def _unexpected_stop(pid):
            self.fail(f"nothing to stop (pid {pid})")

        code, emitted = self._run_stop(_unexpected_stop)
        self.assertEqual(code, 0)
        self.assertTrue(any(e.get("phase") == "idle" for e in emitted))
        self.assertFalse(self.state.STATE_FILE.exists())


class CastRemoteCommandTest(unittest.TestCase):
    """The `remote` subcommand: volume/media keys over the Cast receiver."""

    def setUp(self):
        self.cast = _load()
        # setup_logging must never run for real: it would mkdir the XDG state
        # dir and open the rotating cast_engine.log on every suite run.
        log_patcher = mock.patch.object(self.cast, "setup_logging",
                                        return_value=mock.Mock())
        log_patcher.start()
        self.addCleanup(log_patcher.stop)

    def test_unknown_command_is_reported(self):
        emitted = []
        with mock.patch.object(self.cast, "emit", side_effect=emitted.append):
            code = self.cast.cmd_remote(
                argparse.Namespace(host="192.168.0.10", action="warp"))
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["reason"], "unknown_command")

    def test_volume_up_goes_through_the_receiver(self):
        emitted = []
        fake = mock.MagicMock()
        calls = []
        fake.wait.side_effect = lambda *a, **k: calls.append("wait")
        fake.volume_up.side_effect = lambda: calls.append("volume_up")
        with mock.patch.object(self.cast, "emit", side_effect=emitted.append), \
                mock.patch.object(self.cast, "_cast_from_host", return_value=fake):
            code = self.cast.cmd_remote(
                argparse.Namespace(host="192.168.0.10", action="volume-up"))
        self.assertEqual(code, 0)
        fake.volume_up.assert_called_once()
        # The socket worker only starts on wait(): it must run before the
        # action, or the command races a never-connected receiver.
        self.assertEqual(calls, ["wait", "volume_up"])
        fake.wait.assert_called_once_with(timeout=10)
        self.assertEqual(emitted[0]["type"], "cast_remote")
        self.assertTrue(emitted[0]["ok"])

    def test_media_commands_use_the_media_controller(self):
        fake = mock.MagicMock()
        with mock.patch.object(self.cast, "emit"), \
                mock.patch.object(self.cast, "_cast_from_host", return_value=fake):
            self.assertEqual(self.cast.cmd_remote(
                argparse.Namespace(host="192.168.0.10", action="play")), 0)
            self.assertEqual(self.cast.cmd_remote(
                argparse.Namespace(host="192.168.0.10", action="pause")), 0)
        fake.media_controller.play.assert_called_once()
        fake.media_controller.pause.assert_called_once()

    def test_unreachable_receiver_is_reported(self):
        emitted = []
        with mock.patch.object(self.cast, "emit", side_effect=emitted.append), \
                mock.patch.object(self.cast, "_cast_from_host",
                                  side_effect=RuntimeError("no route")):
            code = self.cast.cmd_remote(
                argparse.Namespace(host="192.168.0.10", action="mute"))
        self.assertEqual(code, 1)
        self.assertEqual(emitted[0]["reason"], "receiver_unreachable")


class StreamEarlyFailureTerminalPhaseTest(unittest.TestCase):
    """#117: early cmd_stream failures must record an errored session (#94)."""

    def setUp(self):
        self.cast = _load()

    def _args(self, **overrides):
        values = dict(
            debug=False, device="", host="", output="HEADLESS-1",
            codec="auto", fps=30, bitrate="6M", port=7236,
            render_node="auto", backend="auto", experimental_av1=False,
            gop=0, part_dur=1.0, seg_parts=5, list_parts=10,
            keep_segments=10, no_ll=False, duration=0.0,
        )
        values.update(overrides)
        return argparse.Namespace(**values)

    def _run(self, args):
        emitted = []
        with mock.patch.object(self.cast, "setup_logging", return_value=mock.Mock()), \
                mock.patch.object(self.cast.session_state, "update_active"), \
                mock.patch.object(self.cast.session_state,
                                  "mark_stopped_if") as mark_stopped_if, \
                mock.patch.object(self.cast, "emit", side_effect=emitted.append):
            code = self.cast.cmd_stream(args)
        return code, mark_stopped_if, emitted

    def test_missing_device_and_host_marks_stopped_error(self):
        code, mark_stopped_if, emitted = self._run(self._args())

        self.assertEqual(code, 1)
        mark_stopped_if.assert_called_once_with(
            {"pid": os.getpid(), "name": "HEADLESS-1"}, "error")
        self.assertTrue(any(e.get("phase") == "error" for e in emitted))

    def test_missing_pychromecast_marks_stopped_error(self):
        emitted = []
        with mock.patch.object(self.cast, "setup_logging", return_value=mock.Mock()), \
                mock.patch.dict(sys.modules, {"pychromecast": None}), \
                mock.patch.object(self.cast.session_state, "update_active"), \
                mock.patch.object(self.cast.session_state,
                                  "mark_stopped_if") as mark_stopped_if, \
                mock.patch.object(self.cast, "emit", side_effect=emitted.append):
            code = self.cast.cmd_stream(self._args(device="device-uuid"))

        self.assertEqual(code, 1)
        mark_stopped_if.assert_called_once_with(
            {"pid": os.getpid(), "name": "HEADLESS-1"}, "error")
        self.assertTrue(any(e.get("phase") == "error" for e in emitted))


class SelectCastTest(unittest.TestCase):
    """#115: pychromecast exposes uuid.UUID; compare it against the id string."""

    def setUp(self):
        self.cast = _load()

    def _cast(self, uuid):
        cast = mock.Mock()
        cast.cast_info.uuid = uuid
        return cast

    def test_matches_uuid_object_against_device_id_string(self):
        import uuid as uuid_mod
        cast = self._cast(uuid_mod.UUID("12345678-1234-5678-1234-567812345678"))

        self.assertIs(self.cast._select_cast(
            [cast], "12345678-1234-5678-1234-567812345678", ""), cast)

    def test_matches_uuid_string_against_device_id_string(self):
        cast = self._cast("12345678-1234-5678-1234-567812345678")

        self.assertIs(self.cast._select_cast(
            [cast], "12345678-1234-5678-1234-567812345678", ""), cast)

    def test_no_match_returns_none(self):
        cast = self._cast("ffffffff-ffff-ffff-ffff-ffffffffffff")

        self.assertIsNone(self.cast._select_cast(
            [cast], "12345678-1234-5678-1234-567812345678", ""))


if __name__ == "__main__":
    unittest.main()
