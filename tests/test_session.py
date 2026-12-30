"""Unit tests for the session lifecycle (M2).

Everything here runs against temporary directories and injected fakes, so no
Hyprland session, receiver, or real child process is required.

Run with:  python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import json
import signal
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"


def _load(name: str = "session"):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


class _TempPaths(unittest.TestCase):
    """Point every path in the module at a throwaway directory."""

    def setUp(self):
        self.session = _load()
        self._tmp = tempfile.TemporaryDirectory()
        base = Path(self._tmp.name)
        self.session.STATE_DIR = base / "state"
        self.session.STATE_FILE = self.session.STATE_DIR / "session.json"
        self.session.CONFIG_DIR = base / "config"
        self.session.LEGACY_RUNTIME_FILE = self.session.CONFIG_DIR / "runtime.json"
        self.session.DEVICE_CACHE = self.session.STATE_DIR / "devices.json"
        self.session.STREAM_LOG = self.session.STATE_DIR / "stream.log"
        self.addCleanup(self._tmp.cleanup)

    def emit_command(self, func, args) -> dict:
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            func(args)
        return json.loads(out.getvalue())


class StateFileTest(_TempPaths):
    def test_missing_state_is_empty(self):
        self.assertEqual(
            self.session.load(),
            {"version": 1, "active": None, "ownedOutputs": []},
        )

    def test_roundtrip_and_update_merge(self):
        self.session.save({"version": 1, "active": {"name": "HEADLESS-1", "phase": "starting"}})
        active = self.session.update_active({"pid": 42, "phase": "casting"})
        loaded = self.session.load()["active"]
        self.assertEqual(loaded["name"], "HEADLESS-1")
        self.assertEqual(loaded["pid"], 42)
        self.assertEqual(loaded["phase"], "casting")
        self.assertIn("updatedAt", loaded)
        self.assertEqual(active["name"], "HEADLESS-1")

    def test_mark_stopped_keeps_name_for_teardown(self):
        self.session.save({"version": 1, "active": {"name": "HEADLESS-2", "pid": 7, "url": "u"}})
        self.session.mark_stopped()
        active = self.session.load()["active"]
        self.assertEqual(active["name"], "HEADLESS-2")
        self.assertEqual(active["phase"], "stopped")
        self.assertIsNone(active["pid"])
        self.assertEqual(active["url"], "")

    def test_save_does_not_follow_a_pre_planted_tmp_symlink(self):
        # The write must never go through a predictable .json.tmp path: an
        # attacker could pre-plant a symlink there in the 0755 state dir and
        # clobber its target with attacker-influenced JSON. The save lands in
        # a fresh mkstemp file instead and the link's target is untouched.
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        victim = self.session.STATE_DIR / "victim.txt"
        victim.write_text("do not touch", encoding="utf-8")
        link = self.session.STATE_DIR / "session.json.tmp"
        link.symlink_to(victim)
        self.session.save({"version": 1, "active": {"name": "HEADLESS-1"}})
        self.assertEqual(victim.read_text(encoding="utf-8"), "do not touch")
        self.assertTrue(link.is_symlink())
        self.assertEqual(self.session.load()["active"]["name"], "HEADLESS-1")

    def test_clear_active(self):
        self.session.save({"version": 1, "active": {"name": "HEADLESS-1"}})
        self.session.clear_active()
        self.assertIsNone(self.session.load()["active"])

    def test_clear_active_preserves_owned_outputs(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1"},
            "ownedOutputs": ["HEADLESS-1", "HEADLESS-2"],
        })
        self.session.clear_active(remove_owned="HEADLESS-1")
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-2"])

    def test_mark_stopped_reads_state_under_lock(self):
        self.session.save({"version": 1, "active": {"name": "HEADLESS-1", "pid": 7}})
        held = []
        real_load = self.session.load
        real_lock = self.session._state_lock

        @contextlib.contextmanager
        def _lock():
            with real_lock():
                held.append(True)
                try:
                    yield
                finally:
                    held.pop()

        def _load():
            self.assertTrue(held, "mark_stopped read the state without the lock")
            return real_load()

        with mock.patch.object(self.session, "_state_lock", _lock), \
             mock.patch.object(self.session, "load", _load):
            self.session.mark_stopped()
        self.assertEqual(self.session.load()["active"]["phase"], "stopped")

    def test_clear_active_reads_state_under_lock(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1"},
            "ownedOutputs": ["HEADLESS-1"],
        })
        held = []
        real_load = self.session.load
        real_lock = self.session._state_lock

        @contextlib.contextmanager
        def _lock():
            with real_lock():
                held.append(True)
                try:
                    yield
                finally:
                    held.pop()

        def _load():
            self.assertTrue(held, "clear_active read the state without the lock")
            return real_load()

        with mock.patch.object(self.session, "_state_lock", _lock), \
             mock.patch.object(self.session, "load", _load):
            self.session.clear_active()
        self.assertIsNone(self.session.load()["active"])

    def test_save_retires_legacy_runtime_file(self):
        self.session.LEGACY_RUNTIME_FILE.parent.mkdir(parents=True, exist_ok=True)
        self.session.LEGACY_RUNTIME_FILE.write_text("{}", encoding="utf-8")
        self.session.save({"version": 1, "active": None})
        self.assertFalse(self.session.LEGACY_RUNTIME_FILE.exists())

    def test_tail_since_reads_only_after_the_offset(self):
        path = self.session.STATE_DIR / "stream.log"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("old error\nnew error\n", encoding="utf-8")
        self.assertEqual(self.session._tail_since(path, len("old error\n")), "new error")

    def test_tail_since_recovers_the_tail_after_truncation(self):
        path = self.session.STATE_DIR / "stream.log"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("boom: current failure\n", encoding="utf-8")
        # The recorded offset points past EOF: the log was truncated since.
        self.assertEqual(
            self.session._tail_since(path, 4096), "boom: current failure")

    def test_tail_since_keeps_the_final_error_of_a_long_region(self):
        path = self.session.STATE_DIR / "stream.log"
        path.parent.mkdir(parents=True, exist_ok=True)
        traceback = "".join(f"frame {i}\n" for i in range(200))
        final = "RuntimeError: the actual failure\n"
        path.write_text(traceback + final, encoding="utf-8")
        reported = self.session._tail_since(path, 0, limit=256)
        # The appended region exceeds the limit: its END must win, so the
        # last line (the actual error) is never cut off.
        self.assertTrue(reported.endswith("the actual failure"))
        self.assertLessEqual(len(reported), 256)

    def test_read_appended_after_truncation_reads_only_recent_bytes(self):
        path = self.session.STATE_DIR / "stream.log"
        path.parent.mkdir(parents=True, exist_ok=True)
        stale = '{"type":"phase","phase":"idle","detail":"previous run"}\n'
        path.write_text(stale + "x" * 20000, encoding="utf-8")
        offset = path.stat().st_size
        # The log is cut down below the recorded offset while keeping its
        # head, so the stale terminal phase sits at the file head.
        with open(path, "r+b") as handle:
            handle.truncate(8000)
        text, new_offset = self.session._read_appended(path, offset)
        # Replaying from zero would resurrect the old terminal phase and end
        # the events follower for a live session; only the recent tail is read.
        self.assertNotIn("previous run", text)
        self.assertLessEqual(len(text), 4096)
        self.assertEqual(new_offset, 8000)


class SameActiveTest(_TempPaths):
    """Identity comparison for active records (concurrent-writer guard)."""

    def test_same_pid_matches(self):
        self.assertTrue(self.session._same_active(
            {"name": "HEADLESS-1", "pid": 321, "phase": "casting"},
            {"name": "HEADLESS-1", "pid": 321, "phase": "stopped"},
        ))

    def test_different_names_do_not_match(self):
        self.assertFalse(self.session._same_active(
            {"name": "HEADLESS-1", "pid": 321},
            {"name": "HEADLESS-2", "pid": 321},
        ))

    def test_different_pids_do_not_match(self):
        self.assertFalse(self.session._same_active(
            {"name": "HEADLESS-1", "pid": 321},
            {"name": "HEADLESS-1", "pid": 654},
        ))

    def test_stopped_pidless_record_matches_the_pid_it_stopped_from(self):
        snapshot = {"name": "HEADLESS-1", "pid": 321, "phase": "casting"}
        # mark_stopped() rewrites the fresh record with pid: None before the
        # snapshot's owner re-checks.
        stopped = {"name": "HEADLESS-1", "pid": None, "phase": "stopped"}
        self.assertTrue(self.session._same_active(snapshot, stopped))

    def test_error_and_disconnected_stops_still_match(self):
        snapshot = {"name": "HEADLESS-1", "pid": 321, "phase": "casting"}
        for phase in ("error", "disconnected"):
            fresh = {"name": "HEADLESS-1", "pid": None, "phase": phase}
            self.assertTrue(self.session._same_active(snapshot, fresh))

    def test_pidless_live_record_is_a_different_incarnation(self):
        snapshot = {"name": "HEADLESS-1", "pid": 321, "phase": "casting"}
        live = {"name": "HEADLESS-1", "pid": None, "phase": "casting"}
        self.assertFalse(self.session._same_active(snapshot, live))
        starting = {"name": "HEADLESS-1", "pid": None, "phase": "starting"}
        self.assertFalse(self.session._same_active(snapshot, starting))

    def test_old_stopped_snapshot_never_adopts_a_live_pid(self):
        # A stopped snapshot is the ghost of a past incarnation: a fresh live
        # record under the same name is a newer session and must not be
        # matched (the reverse order is the legitimate "the engine I
        # remembered has since stopped itself" evolution).
        stopped = {"name": "HEADLESS-1", "pid": None, "phase": "stopped"}
        live = {"name": "HEADLESS-1", "pid": 654, "phase": "casting"}
        self.assertFalse(self.session._same_active(stopped, live))


class NamingAndGeometryTest(_TempPaths):
    def test_next_headless_name_skips_used(self):
        monitors = [{"name": "eDP-1"}, {"name": "HEADLESS-1"}, {"name": "HEADLESS-2"}]
        self.assertEqual(self.session.next_headless_name(monitors), "HEADLESS-3")

    def test_next_headless_name_when_empty(self):
        self.assertEqual(self.session.next_headless_name([]), "HEADLESS-1")

    def test_logical_size_accounts_for_scale(self):
        monitor = {"width": 3840, "height": 2160, "scale": 2}
        self.assertEqual(self.session.logical_size(monitor), (1920, 1080))

    def test_logical_size_accounts_for_rotation(self):
        monitor = {"width": 1920, "height": 1080, "scale": 1, "transform": 1}
        self.assertEqual(self.session.logical_size(monitor), (1080, 1920))

    def test_position_right_of_rotated_primary(self):
        primary = {"x": 0, "y": 0, "width": 1920, "height": 1080,
                   "scale": 1, "transform": 1}
        self.assertEqual(self.session.position_right_of(primary), "1080x0")

    def test_position_right_of_primary(self):
        primary = {"x": 13, "y": 1080, "width": 1920, "height": 1080, "scale": 1}
        self.assertEqual(self.session.position_right_of(primary), "1933x1080")

    def test_position_right_of_scaled_primary(self):
        primary = {"x": 0, "y": 0, "width": 3840, "height": 2160, "scale": 2}
        self.assertEqual(self.session.position_right_of(primary), "1920x0")

    def test_position_without_primary(self):
        self.assertEqual(self.session.position_right_of(None), "0x0")

    def test_primary_prefers_focused(self):
        monitors = [
            {"name": "eDP-1", "focused": False},
            {"name": "DP-1", "focused": True},
        ]
        self.assertEqual(self.session.primary_monitor(monitors)["name"], "DP-1")

    def test_primary_skips_virtual_when_unfocused(self):
        monitors = [{"name": "HEADLESS-1"}, {"name": "eDP-1"}]
        self.assertEqual(self.session.primary_monitor(monitors)["name"], "eDP-1")

    def test_lua_rule_is_literal_and_formatted(self):
        rule = self.session.lua_monitor_rule("HEADLESS-1", "1920x1080@60", "1920x0", 1.0)
        self.assertEqual(
            rule,
            'hl.monitor({ output="HEADLESS-1", mode="1920x1080@60", position="1920x0", scale=1 })',
        )
        rule = self.session.lua_monitor_rule("HEADLESS-1", "1920x1080@60", "1920x0", 1.5)
        self.assertIn("scale=1.5", rule)

    def test_apply_arrangement_rejects_injection(self):
        with self.assertRaises(self.session.SessionError):
            self.session.apply_arrangement('X", scale=1 }); os.exit()', "1920x1080@60", "0x0")
        with self.assertRaises(self.session.SessionError):
            self.session.apply_arrangement("HEADLESS-1", "not-a-mode", "0x0")
        with self.assertRaises(self.session.SessionError):
            self.session.apply_arrangement("HEADLESS-1", "1920x1080@60", "0x0", 0)


class ApplyArrangementTest(_TempPaths):
    def test_eval_error_message_is_a_failure_even_with_exit_zero(self):
        class Result:
            returncode = 0
            stdout = "error: unknown monitor"
            stderr = ""

        self.session._run = lambda command, timeout=5: Result()
        with self.assertRaises(self.session.SessionError):
            self.session.apply_arrangement("HEADLESS-1", "1920x1080@60", "0x0")


class CreateHeadlessOutputTest(_TempPaths):
    """The created output's name comes from the monitor diff (hyprctl only
    replies "ok"), so the diff must never be trusted beyond headless names."""

    def _fake_run_ok(self):
        class Result:
            returncode = 0
            stdout = "ok"
            stderr = ""

        self.session._run = lambda command, timeout=5: Result()

    def _monitor_responses(self, responses):
        state = {"n": 0}

        def _monitors():
            index = min(state["n"], len(responses) - 1)
            state["n"] += 1
            return responses[index]

        self.session.list_monitors = _monitors

    def test_requested_name_wins_when_it_appears(self):
        self._fake_run_ok()
        self._monitor_responses([
            [{"name": "eDP-1"}],
            [{"name": "eDP-1"}, {"name": "HEADLESS-1"}],
        ])
        name, _monitors = self.session.create_headless_output("HEADLESS-1")
        self.assertEqual(name, "HEADLESS-1")

    def test_never_adopts_a_physical_monitor_from_the_diff(self):
        self._fake_run_ok()
        # A DP-3 hotplug lands during the 6 s wait for the created output.
        self._monitor_responses([
            [{"name": "eDP-1"}, {"name": "DP-3"}],
            [{"name": "eDP-1"}, {"name": "DP-3"}, {"name": "HEADLESS-2"}],
        ])
        name, _monitors = self.session.create_headless_output("HEADLESS-1")
        self.assertEqual(name, "HEADLESS-2")

    def test_raises_when_only_a_physical_monitor_appeared(self):
        self._fake_run_ok()
        self._monitor_responses([
            [{"name": "eDP-1"}],
            [{"name": "eDP-1"}, {"name": "DP-3"}],
        ])
        with self.assertRaises(self.session.SessionError) as ctx:
            self.session.create_headless_output("HEADLESS-1")
        self.assertIn("no virtual output appeared", str(ctx.exception))


class StatusTest(_TempPaths):
    def test_status_reports_liveness_and_output(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 123, "phase": "casting",
        }})
        self.session.pid_is_engine = lambda pid: True
        self.session.list_monitors = lambda: [{"name": "HEADLESS-1"}]
        payload = self.emit_command(self.session.cmd_status, argparse.Namespace())
        self.assertTrue(payload["alive"])
        self.assertTrue(payload["outputPresent"])

    def test_status_reports_dead_pid(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 123, "phase": "casting",
        }})
        self.session.pid_is_engine = lambda pid: False
        self.session.list_monitors = lambda: [{"name": "HEADLESS-1"}]
        payload = self.emit_command(self.session.cmd_status, argparse.Namespace())
        self.assertFalse(payload["alive"])

    def test_status_rejects_pid_reused_by_another_program(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 123, "phase": "casting",
        }})
        self.session.pid_alive = lambda pid: True
        self.session._pid_matches_engine = lambda pid: False
        self.session.list_monitors = lambda: [{"name": "HEADLESS-1"}]
        payload = self.emit_command(self.session.cmd_status, argparse.Namespace())
        self.assertFalse(payload["alive"])


class CleanupTest(_TempPaths):
    def test_cleanup_stops_the_matching_stream_process(self):
        stopped = []
        self.session.list_monitors = lambda: [{"name": "HEADLESS-7"}]
        self.session.remove_output = lambda name: None
        self.session.find_stream_processes = lambda name: [777]
        self.session.stop_process = lambda pid, timeout=6.0: stopped.append(pid) or True
        payload = self.emit_command(
            self.session.cmd_cleanup, argparse.Namespace(name="HEADLESS-7"))
        self.assertTrue(payload["ok"])
        self.assertEqual(stopped, [777])

    def test_cleanup_stops_the_stream_before_removing_the_output(self):
        order = []
        self.session.list_monitors = lambda: [{"name": "HEADLESS-7"}]
        self.session.find_stream_processes = lambda name: [777]
        self.session.stop_process = lambda pid, timeout=6.0: order.append(("stop", pid)) or True
        self.session.remove_output = lambda name: order.append(("remove", name))
        payload = self.emit_command(
            self.session.cmd_cleanup, argparse.Namespace(name="HEADLESS-7"))
        self.assertTrue(payload["ok"])
        self.assertEqual(order, [("stop", 777), ("remove", "HEADLESS-7")])

    def test_cleanup_keeps_the_output_when_the_stream_survives(self):
        removed = []
        self.session.list_monitors = lambda: [{"name": "HEADLESS-7"}]
        self.session.find_stream_processes = lambda name: [777]
        self.session.stop_process = lambda pid, timeout=6.0: False
        self.session.remove_output = removed.append
        payload = self.emit_command(
            self.session.cmd_cleanup, argparse.Namespace(name="HEADLESS-7"))
        self.assertFalse(payload["ok"])
        self.assertIn("did not exit", payload["error"])
        self.assertEqual(removed, [])

    def test_cleanup_clears_the_matching_active_record(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-7", "pid": 777, "phase": "stopped",
        }, "ownedOutputs": ["HEADLESS-7"]})
        self.session.list_monitors = lambda: [{"name": "HEADLESS-7"}]
        self.session.find_stream_processes = lambda name: []
        self.session.remove_output = lambda name: None
        payload = self.emit_command(
            self.session.cmd_cleanup, argparse.Namespace(name="HEADLESS-7"))
        self.assertTrue(payload["ok"])
        self.assertIsNone(self.session.load()["active"])

    def test_cleanup_keeps_a_newer_session_that_reused_the_name(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-7", "pid": 111, "phase": "stopped",
        }})
        self.session.list_monitors = lambda: [{"name": "HEADLESS-7"}]
        self.session.find_stream_processes = lambda name: []

        def _remove(_name):
            self.session.save({"version": 1, "active": {
                "name": "HEADLESS-7", "pid": 222, "phase": "casting",
            }})

        self.session.remove_output = _remove
        payload = self.emit_command(
            self.session.cmd_cleanup, argparse.Namespace(name="HEADLESS-7"))
        self.assertTrue(payload["ok"])
        self.assertEqual(self.session.load()["active"]["pid"], 222)

    def test_cleanup_keeps_an_active_record_for_another_output(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 123, "phase": "casting",
        }})
        self.session.list_monitors = lambda: [{"name": "HEADLESS-7"}]
        self.session.find_stream_processes = lambda name: []
        self.session.remove_output = lambda name: None
        payload = self.emit_command(
            self.session.cmd_cleanup, argparse.Namespace(name="HEADLESS-7"))
        self.assertTrue(payload["ok"])
        self.assertEqual(self.session.load()["active"]["name"], "HEADLESS-1")


class ErrorReplyTest(_TempPaths):
    """Save failures must answer as one JSON error line, not a traceback."""

    def test_keep_reports_a_failing_save_as_json(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 7, "phase": "casting"}})
        with mock.patch.object(self.session, "mark_stopped",
                               side_effect=OSError(28, "No space left on device")):
            payload = self.emit_command(
                self.session.cmd_keep, argparse.Namespace())
        self.assertFalse(payload["ok"])
        self.assertIn("No space", payload["error"])
        self.assertFalse(payload["kept"])
        self.assertEqual(payload["active"]["name"], "HEADLESS-1")

    def test_cleanup_reports_a_failing_save_as_json(self):
        self.session.list_monitors = lambda: [{"name": "HEADLESS-7"}]
        self.session.find_stream_processes = lambda name: []
        self.session.remove_output = lambda name: None
        with mock.patch.object(self.session, "_save_unlocked",
                               side_effect=OSError(28, "No space left on device")):
            payload = self.emit_command(
                self.session.cmd_cleanup, argparse.Namespace(name="HEADLESS-7"))
        self.assertFalse(payload["ok"])
        self.assertIn("No space", payload["error"])
        self.assertTrue(payload["removed"])
        self.assertEqual(payload["name"], "HEADLESS-7")

    def test_main_reports_unexpected_errors_as_json(self):
        with mock.patch.object(
                self.session, "parse_args",
                return_value=argparse.Namespace(command="status")), \
                mock.patch.object(self.session, "cmd_status",
                                  side_effect=RuntimeError("boom")):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = self.session.main()
        self.assertEqual(code, 1)
        payload = json.loads(out.getvalue())
        self.assertFalse(payload["ok"])
        self.assertIn("boom", payload["error"])

    def test_main_reports_a_straggler_oserror_as_json(self):
        with mock.patch.object(
                self.session, "parse_args",
                return_value=argparse.Namespace(command="status")), \
                mock.patch.object(self.session, "cmd_status",
                                  side_effect=OSError(13, "Permission denied")):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = self.session.main()
        self.assertEqual(code, 1)
        payload = json.loads(out.getvalue())
        self.assertFalse(payload["ok"])
        self.assertIn("Permission denied", payload["error"])


class StreamCommandTest(_TempPaths):
    def test_device_command(self):
        cmd = self.session.stream_command(
            "HEADLESS-1", device="uuid-1", host="192.168.1.5",
            fps=30, bitrate="6M", port=7236,
        )
        self.assertIn("stream", cmd)
        self.assertIn("--output", cmd)
        self.assertEqual(cmd[cmd.index("--output") + 1], "HEADLESS-1")
        self.assertEqual(cmd[cmd.index("--device") + 1], "uuid-1")
        self.assertEqual(cmd[cmd.index("--host") + 1], "192.168.1.5")
        # The engine never read --res; create validates and records the mode.
        self.assertNotIn("--res", cmd)

    def test_manual_host_command_has_no_device(self):
        cmd = self.session.stream_command("HEADLESS-1", host="10.0.0.9")
        self.assertNotIn("--device", cmd)
        self.assertEqual(cmd[cmd.index("--host") + 1], "10.0.0.9")


class SpawnStreamTest(_TempPaths):
    """The stream log is capped between runs; a size cap, not rotation."""

    def _spawn(self):
        proc = mock.Mock()
        proc.pid = 4242
        with mock.patch.object(
                self.session.subprocess, "Popen", return_value=proc) as popen:
            pid = self.session.spawn_stream(["engine", "stream"])
        self.assertEqual(pid, 4242)
        popen.assert_called_once()

    def test_log_is_kept_below_the_cap(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        self.session.STREAM_LOG.write_text("previous run output\n", encoding="utf-8")
        self._spawn()
        self.assertEqual(self.session.STREAM_LOG.read_text(), "previous run output\n")

    def test_log_is_truncated_past_the_cap(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        self.session.STREAM_LOG.write_text(
            "x" * (self.session.STREAM_LOG_CAP + 1), encoding="utf-8")
        self._spawn()
        # The fresh run starts a new log; the offsets `events` follows are
        # recovered by _read_appended's truncation handling.
        self.assertEqual(self.session.STREAM_LOG.read_text(), "")


class ReconcileTest(_TempPaths):
    def _active(self, **fields):
        active = {"name": "HEADLESS-1", "pid": 123, "phase": "casting"}
        active.update(fields)
        self.session.save({"version": 1, "active": active})

    def test_valid_session_is_kept(self):
        self._active()
        removed, stopped = [], []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-1"}],
            alive=lambda _pid: True,
            engine=lambda _pid: True,
            stop=stopped.append,
            remove=removed.append,
        )
        self.assertFalse(result["cleaned"])
        self.assertEqual(result["active"]["name"], "HEADLESS-1")
        self.assertEqual(removed, [])
        self.assertEqual(stopped, [])
        self.assertEqual(result["orphans"], [])

    def test_concurrent_engine_update_is_not_clobbered(self):
        self._active()
        # The output vanished, so reconcile would clear the record. The engine
        # registers a fresh pid while we stop it: that update must survive.
        def _stop(_pid):
            self.session.update_active({"pid": 456, "phase": "casting"})
            return True

        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}],
            alive=lambda _pid: True,
            engine=lambda _pid: True,
            stop=_stop,
            remove=lambda _name: None,
        )
        loaded = self.session.load()
        self.assertEqual(loaded["active"]["pid"], 456)
        self.assertEqual(result["active"]["pid"], 456)
        self.assertFalse(result["cleaned"])

    def test_reconcile_saves_under_the_state_lock(self):
        self._active(pid=None, phase="stopped")
        held = []
        real_lock = self.session._state_lock
        real_save = self.session._save_unlocked

        @contextlib.contextmanager
        def _lock():
            with real_lock():
                held.append(True)
                try:
                    yield
                finally:
                    held.pop()

        def _save(state):
            self.assertTrue(held, "reconcile saved without the state lock")
            real_save(state)

        with mock.patch.object(self.session, "_state_lock", _lock), \
             mock.patch.object(self.session, "_save_unlocked", _save):
            self.session.reconcile(monitors=[{"name": "eDP-1"}])
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": 123, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1", "HEADLESS-2"],
        })
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-1"}],
            alive=lambda _pid: True,
            engine=lambda _pid: True,
            streams=lambda _name: [],
        )
        self.assertFalse(result["cleaned"])
        self.assertEqual(result["active"]["name"], "HEADLESS-1")
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])
        # A later output that reuses the pruned name is foreign, not ours.
        result = self.session.reconcile(
            monitors=[
                {"name": "eDP-1"}, {"name": "HEADLESS-1"}, {"name": "HEADLESS-2"},
            ],
            alive=lambda _pid: True,
            engine=lambda _pid: True,
            streams=lambda _name: [],
        )
        self.assertEqual(result["orphans"], ["HEADLESS-2"])

    def test_missing_output_is_cleaned(self):
        self._active(pid=None)
        removed = []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}],
            alive=lambda _pid: True,
            remove=removed.append,
        )
        self.assertTrue(result["cleaned"])
        self.assertIn("output missing", result["reasons"])
        self.assertIsNone(result["active"])
        self.assertIsNone(self.session.load()["active"])
        self.assertEqual(removed, [])

    def test_dead_stream_is_stopped_and_output_removed(self):
        self._active()
        removed, stopped = [], []
        result = self.session.reconcile(
            monitors=[{"name": "HEADLESS-1"}],
            alive=lambda _pid: False,
            stop=stopped.append,
            remove=removed.append,
        )
        self.assertTrue(result["cleaned"])
        self.assertIn("stream not running", result["reasons"])
        self.assertEqual(removed, ["HEADLESS-1"])
        self.assertEqual(stopped, [])  # already dead: nothing to signal

    def test_stopped_session_is_cleaned(self):
        self._active(pid=None, phase="stopped")
        removed = []
        result = self.session.reconcile(
            monitors=[{"name": "HEADLESS-1"}],
            alive=lambda _pid: True,
            remove=removed.append,
        )
        self.assertTrue(result["cleaned"])
        self.assertIn("cast stopped", result["reasons"])
        self.assertEqual(removed, ["HEADLESS-1"])

    def test_stopped_session_output_is_not_reported_as_orphan(self):
        self._active(pid=None, phase="stopped")
        removed = []
        result = self.session.reconcile(
            monitors=[{"name": "HEADLESS-1"}],
            alive=lambda _pid: True,
            remove=removed.append,
        )
        self.assertTrue(result["cleaned"])
        self.assertEqual(removed, ["HEADLESS-1"])
        self.assertEqual(result["orphans"], [])
        self.assertEqual(result["cleanedOrphans"], [])

    def test_pid_less_starting_session_is_cleaned(self):
        self._active(pid=None, phase="starting")
        removed = []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-1"}],
            alive=lambda _pid: True,
            remove=removed.append,
        )
        self.assertTrue(result["cleaned"])
        self.assertIn("stream not started", result["reasons"])
        self.assertIsNone(result["active"])
        self.assertIsNone(self.session.load()["active"])
        self.assertEqual(removed, ["HEADLESS-1"])

    def test_orphans_are_reported_not_removed(self):
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-4"}],
            alive=lambda _pid: True,
            streams=lambda _name: [],
        )
        self.assertEqual(result["orphans"], ["HEADLESS-4"])
        self.assertFalse(result["cleaned"])

    def test_owned_orphan_is_cleaned(self):
        self.session.save({
            "version": 1, "active": None, "ownedOutputs": ["HEADLESS-4"],
        })
        removed = []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-4"}],
            streams=lambda _name: [],
            remove=removed.append,
        )
        self.assertEqual(removed, ["HEADLESS-4"])
        self.assertEqual(result["cleanedOrphans"], ["HEADLESS-4"])
        self.assertEqual(result["orphans"], [])
        self.assertEqual(self.session.load()["ownedOutputs"], [])

    def test_process_backed_orphan_is_stopped_and_removed(self):
        removed, stopped = [], []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-5"}],
            streams=lambda name: [777] if name == "HEADLESS-5" else [],
            stop=lambda pid: stopped.append(pid) or True,
            remove=removed.append,
        )
        self.assertEqual(stopped, [777])
        self.assertEqual(removed, ["HEADLESS-5"])
        self.assertEqual(result["cleanedOrphans"], ["HEADLESS-5"])
        self.assertEqual(result["orphans"], [])

    def test_keeps_orphan_output_when_its_stream_survives_stop(self):
        removed, stopped = [], []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-5"}],
            streams=lambda name: [777] if name == "HEADLESS-5" else [],
            stop=lambda pid: stopped.append(pid) or False,
            remove=removed.append,
        )
        # The engine is still casting into HEADLESS-5: its output must
        # survive and stay reported (mirrors the active branch).
        self.assertEqual(stopped, [777])
        self.assertEqual(removed, [])
        self.assertEqual(result["cleanedOrphans"], [])
        self.assertEqual(result["orphans"], ["HEADLESS-5"])

    def test_orphans_exclude_the_active_output(self):
        self._active()
        result = self.session.reconcile(
            monitors=[{"name": "HEADLESS-1"}, {"name": "HEADLESS-2"}],
            alive=lambda _pid: True,
            engine=lambda _pid: True,
        )
        self.assertEqual(result["orphans"], ["HEADLESS-2"])

    def test_keeps_record_when_engine_pid_survives_stop(self):
        self._active()
        stopped, removed = [], []

        def _refuse(_pid):
            stopped.append(_pid)
            return False

        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}],  # output missing
            alive=lambda _pid: True,
            engine=lambda _pid: True,
            stop=_refuse,
            remove=removed.append,
        )
        self.assertFalse(result["ok"])
        self.assertFalse(result["cleaned"])
        self.assertIn("output missing", result["reasons"])
        self.assertIn("did not exit", result["error"])
        self.assertTrue(result["warnings"])
        kept = result["active"]
        self.assertIsNotNone(kept)
        self.assertEqual(kept["pid"], 123)
        self.assertEqual(kept["phase"], "stopped")
        # The record must survive on disk so remove/reconcile can retry.
        self.assertEqual(self.session.load()["active"]["pid"], 123)
        self.assertEqual(stopped, [123])
        # Output already missing: nothing left to remove, engine is the blocker.
        self.assertEqual(removed, [])

    def test_keeps_output_when_engine_pid_survives_stop(self):
        self._active(phase="stopped")
        removed = []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}, {"name": "HEADLESS-1"}],
            alive=lambda _pid: True,
            engine=lambda _pid: True,
            stop=lambda _pid: False,
            remove=removed.append,
        )
        self.assertFalse(result["ok"])
        self.assertFalse(result["cleaned"])
        # The engine is still casting into HEADLESS-1: its output must survive.
        self.assertEqual(removed, [])
        self.assertEqual(result["active"]["phase"], "stopped")
        self.assertEqual(self.session.load()["active"]["pid"], 123)

    def test_retry_after_failed_stop_cleans_when_engine_gone(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 123, "phase": "stopped",
        }})
        stopped, removed = [], []
        result = self.session.reconcile(
            monitors=[{"name": "eDP-1"}],
            alive=lambda _pid: True,
            engine=lambda _pid: True,
            stop=lambda _pid: stopped.append(_pid) or True,
            remove=removed.append,
        )
        self.assertTrue(result["cleaned"])
        self.assertIn("cleanup incomplete", result["reasons"])
        self.assertIsNone(result["active"])
        self.assertIsNone(self.session.load()["active"])
        self.assertEqual(stopped, [123])
        self.assertEqual(removed, [])


class SignalTreeTest(_TempPaths):
    def test_group_leader_signals_its_process_group(self):
        calls = []
        with mock.patch.object(self.session.os, "getpgid", return_value=12), \
             mock.patch.object(
                 self.session.os, "killpg",
                 side_effect=lambda pgid, sig: calls.append((pgid, sig)),
             ), \
             mock.patch.object(
                 self.session.os, "kill",
                 side_effect=AssertionError("must not signal a PID individually"),
             ):
            signalled = self.session._signal_tree(12, signal.SIGTERM)
        self.assertTrue(signalled)
        self.assertEqual(calls, [(12, signal.SIGTERM)])

    def test_non_leader_signals_pid_and_descendants_not_group(self):
        calls = []
        with mock.patch.object(self.session.os, "getpgid", return_value=99), \
             mock.patch.object(
                 self.session.os, "killpg",
                 side_effect=AssertionError("must not signal the shared group"),
             ), \
             mock.patch.object(
                 self.session, "_descendant_pids", return_value=[23, 24]
             ), \
             mock.patch.object(
                 self.session.os, "kill",
                 side_effect=lambda pid, sig: calls.append((pid, sig)),
             ):
            signalled = self.session._signal_tree(12, signal.SIGTERM)
        self.assertTrue(signalled)
        self.assertEqual(calls, [
            (12, signal.SIGTERM),
            (23, signal.SIGTERM),
            (24, signal.SIGTERM),
        ])


class StopProcessTest(_TempPaths):
    """The graceful wait can outlive the engine: re-verify before SIGKILL."""

    def _engine_argv(self):
        return [sys.executable, str(self.session.CAST_ENGINE), "stream"]

    def test_reused_pid_is_never_sigkilled(self):
        calls = []
        # The engine dies during the graceful wait and the PID is reused by
        # an unrelated program before the escalation step.
        argvs = iter([
            self._engine_argv(),
            ["bash", "-c", "sleep 5"],
        ])
        with mock.patch.object(self.session, "pid_alive", return_value=True), \
             mock.patch.object(
                 self.session, "_proc_argv",
                 side_effect=lambda pid: next(argvs)), \
             mock.patch.object(
                 self.session, "_signal_tree",
                 side_effect=lambda pid, sig: calls.append(sig) or True):
            stopped = self.session.stop_process(4242, timeout=0.05)
        # The reused PID must survive: only SIGTERM was ever sent, and the
        # caller is told the stream did not exit.
        self.assertEqual(calls, [signal.SIGTERM])
        self.assertFalse(stopped)

    def test_surviving_engine_is_sigkilled_after_the_timeout(self):
        calls = []
        with mock.patch.object(self.session, "pid_alive", return_value=True), \
             mock.patch.object(
                 self.session, "_proc_argv", return_value=self._engine_argv()), \
             mock.patch.object(
                 self.session, "_signal_tree",
                 side_effect=lambda pid, sig: calls.append(sig) or True), \
             mock.patch.object(self.session.time, "sleep", lambda _s: None):
            stopped = self.session.stop_process(4242, timeout=0.05)
        self.assertEqual(calls, [signal.SIGTERM, signal.SIGKILL])
        self.assertFalse(stopped)


class KeepAndTeardownTest(_TempPaths):
    def test_keep_marks_disconnected_without_removing_output(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": None, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })
        payload = self.emit_command(
            self.session.cmd_keep, argparse.Namespace())
        self.assertTrue(payload["ok"])
        self.assertTrue(payload["kept"])
        self.assertEqual(payload["active"]["phase"], "disconnected")
        self.assertEqual(self.session.load()["active"]["name"], "HEADLESS-1")
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])

    def test_teardown_is_idempotent_and_cleans_owned_outputs(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": None, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })
        self.session.list_monitors = lambda: [
            {"name": "eDP-1"}, {"name": "HEADLESS-1"}, {"name": "HEADLESS-2"},
        ]
        self.session.iter_stream_processes = lambda: [(777, "HEADLESS-2")]
        self.session.pid_alive = lambda _pid: False
        stopped, removed = [], []
        self.session.stop_process = lambda pid, timeout=6.0: stopped.append(pid) or True
        self.session.remove_output = removed.append

        first = self.session.teardown()
        # Simulate Hyprland having actually dropped the outputs.
        self.session.list_monitors = lambda: [{"name": "eDP-1"}]
        self.session.iter_stream_processes = lambda: []
        second = self.session.teardown()
        self.assertEqual(sorted(first["removed"]), ["HEADLESS-1", "HEADLESS-2"])
        self.assertEqual(first["stopped"], [777])
        self.assertEqual(second["removed"], [])
        self.assertEqual(self.session.load()["active"], None)
        self.assertEqual(self.session.load()["ownedOutputs"], [])

    def test_teardown_never_removes_foreign_headless_outputs(self):
        self.session.list_monitors = lambda: [{"name": "HEADLESS-9"}]
        self.session.iter_stream_processes = lambda: []
        removed = []
        self.session.remove_output = removed.append
        payload = self.session.teardown()
        self.assertEqual(payload["removed"], [])
        self.assertEqual(removed, [])

    def test_teardown_keeps_owned_outputs_when_monitors_cannot_be_listed(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": None, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })

        def _fail():
            raise self.session.SessionError("hyprctl failed")

        self.session.list_monitors = _fail
        self.session.iter_stream_processes = lambda: []
        removed = []
        self.session.remove_output = removed.append

        payload = self.session.teardown()
        self.assertTrue(payload["ok"])
        self.assertEqual(payload["removed"], [])
        self.assertEqual(removed, [])
        self.assertTrue(payload["warnings"])
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])
        # The active record is the retry context: it must survive the failed query.
        self.assertEqual(payload["active"]["phase"], "stopped")
        self.assertEqual(self.session.load()["active"]["name"], "HEADLESS-1")

    def test_teardown_keeps_active_and_output_when_stream_survives(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": 123, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })
        self.session.list_monitors = lambda: [
            {"name": "eDP-1"}, {"name": "HEADLESS-1"},
        ]
        self.session.iter_stream_processes = lambda: []
        self.session.pid_is_engine = lambda _pid: True
        self.session.stop_process = lambda pid, timeout=6.0: False
        removed = []
        self.session.remove_output = removed.append

        payload = self.session.teardown()
        self.assertFalse(payload["ok"])
        self.assertIn("did not exit", payload["error"])
        # Never remove the display under a live engine.
        self.assertEqual(removed, [])
        self.assertEqual(payload["active"]["phase"], "stopped")
        self.assertEqual(self.session.load()["active"]["pid"], 123)
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])

    def test_teardown_keeps_record_when_monitors_cannot_be_listed(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": 123, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })

        def _fail():
            raise self.session.SessionError("hyprctl failed")

        self.session.list_monitors = _fail
        self.session.iter_stream_processes = lambda: []
        removed = []
        self.session.remove_output = removed.append

        payload = self.session.teardown()
        self.assertTrue(payload["ok"])
        self.assertEqual(removed, [])
        kept = self.session.load()["active"]
        self.assertIsNotNone(kept)
        self.assertEqual(kept["name"], "HEADLESS-1")
        self.assertEqual(kept["phase"], "stopped")
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])

    def test_teardown_keeps_record_when_engine_refuses_to_die(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": 123, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })
        self.session.list_monitors = lambda: [{"name": "eDP-1"}]
        self.session.pid_is_engine = lambda _pid: True
        self.session.iter_stream_processes = lambda: []
        self.session.stop_process = lambda pid, timeout=6.0: False
        removed = []
        self.session.remove_output = removed.append

        payload = self.session.teardown()
        self.assertEqual(removed, [])
        self.assertIn("stream pid 123 did not exit", payload["warnings"])
        kept = self.session.load()["active"]
        self.assertIsNotNone(kept)
        self.assertEqual(kept["name"], "HEADLESS-1")
        self.assertEqual(kept["phase"], "stopped")

    def test_teardown_reports_outputs_it_could_not_remove(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": None, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })
        self.session.list_monitors = lambda: [
            {"name": "eDP-1"}, {"name": "HEADLESS-1"},
        ]
        self.session.iter_stream_processes = lambda: []

        def _fail(name):
            raise self.session.SessionError(f"could not remove {name}")

        self.session.remove_output = _fail
        payload = self.session.teardown()
        # The stop side is clean, so ok keeps its semantics — but the failed
        # removal must be visible, not silently skipped.
        self.assertTrue(payload["ok"])
        self.assertEqual(payload["removed"], [])
        self.assertIn("could not remove HEADLESS-1", payload["warnings"])
        # The failed name stays registered for the next reconciliation.
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])


def _create_args(**overrides) -> argparse.Namespace:
    """A valid ``create`` argparse.Namespace; overrides replace any field."""
    values = dict(
        device="uuid-1", host="", device_name="", name="",
        res="1920x1080@60", scale="1", position="", port=7236,
        fps=30, bitrate="6M", codec="auto",
    )
    values.update(overrides)
    return argparse.Namespace(**values)


class ValidateChoiceTest(_TempPaths):
    """Bounds for create options (mirroring display_config.py and sanity)."""

    def _args(self, **overrides) -> argparse.Namespace:
        return _create_args(**overrides)

    def test_accepts_the_documented_bounds(self):
        self.session._validate_choice(self._args(scale="4", fps=240, port=65535))
        self.session._validate_choice(self._args(scale="0.5", fps=1, port=1))

    def test_rejects_out_of_range_scale(self):
        for scale in ("5", "0", "-1", "nan", "inf"):
            with self.assertRaises(self.session.SessionError):
                self.session._validate_choice(self._args(scale=scale))

    def test_rejects_out_of_range_fps(self):
        for fps in (0, 241, "abc"):
            with self.assertRaises(self.session.SessionError):
                self.session._validate_choice(self._args(fps=fps))

    def test_rejects_out_of_range_port(self):
        for port in (0, 65536, "abc"):
            with self.assertRaises(self.session.SessionError):
                self.session._validate_choice(self._args(port=port))


class CreateLifecycleTest(_TempPaths):
    def _args(self, **overrides) -> argparse.Namespace:
        return _create_args(**overrides)

    def test_create_records_state_and_spawns_stream(self):
        self.session.CREATE_HEALTH_DELAY = 0
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        self.session.DEVICE_CACHE.write_text(
            json.dumps({"uuid-1": {"name": "Sony Bravia", "host": "192.168.1.5"}}),
            encoding="utf-8",
        )
        spawned = []

        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1", "width": 1920, "height": 1080},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        self.session.spawn_stream = lambda cmd: spawned.append(cmd) or 4242
        self.session.pid_alive = lambda pid: True

        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertTrue(payload["ok"])
        active = payload["active"]
        self.assertEqual(active["name"], "HEADLESS-1")
        self.assertEqual(active["deviceName"], "Sony Bravia")
        self.assertEqual(active["position"], "1920x0")
        self.assertEqual(active["pid"], 4242)
        self.assertEqual(len(spawned), 1)
        self.assertEqual(self.session.load()["active"]["pid"], 4242)

    def test_create_saves_under_the_state_lock(self):
        self.session.CREATE_HEALTH_DELAY = 0
        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1"},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        self.session.spawn_stream = lambda cmd: 4242
        self.session.pid_alive = lambda pid: True
        held = []
        real_lock = self.session._state_lock
        real_save = self.session._save_unlocked

        @contextlib.contextmanager
        def _lock():
            with real_lock():
                held.append(True)
                try:
                    yield
                finally:
                    held.pop()

        def _save(state):
            self.assertTrue(held, "create saved without the state lock")
            real_save(state)

        with mock.patch.object(self.session, "_state_lock", _lock), \
             mock.patch.object(self.session, "_save_unlocked", _save):
            payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertTrue(payload["ok"])

    def test_create_refuses_to_clobber_a_concurrent_session(self):
        self.session.CREATE_HEALTH_DELAY = 0
        removed, stopped = [], []
        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1"},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        self.session.remove_output = removed.append
        self.session.stop_process = lambda pid, timeout=0: stopped.append(pid) or True

        def _spawn(_cmd):
            # Another create claims the session while this one is spawning.
            self.session.save({"version": 1, "active": {
                "name": "HEADLESS-9", "pid": 999, "phase": "starting",
            }})
            return 4242

        self.session.spawn_stream = _spawn

        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertFalse(payload["ok"])
        self.assertIn("concurrently", payload["error"])
        # Our engine/output are unwound, but the other session's record stays.
        self.assertEqual(stopped, [4242])
        self.assertEqual(removed, ["HEADLESS-1"])
        self.assertEqual(self.session.load()["active"]["name"], "HEADLESS-9")
        self.assertNotIn("HEADLESS-1", self.session.load()["ownedOutputs"])

    def test_create_rolls_back_when_stream_dies(self):
        self.session.CREATE_HEALTH_DELAY = 0
        removed = []

        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1"},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        self.session.spawn_stream = lambda cmd: 5150
        self.session.pid_alive = lambda pid: False
        self.session.remove_output = removed.append
        self.session.stop_process = lambda pid, timeout=0: True

        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertFalse(payload["ok"])
        self.assertIn("cast engine exited", payload["error"])
        self.assertEqual(removed, ["HEADLESS-1"])
        self.assertIsNone(self.session.load()["active"])

    def test_create_rolls_back_when_spawn_raises(self):
        self.session.CREATE_HEALTH_DELAY = 0
        removed = []

        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1"},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        self.session.remove_output = removed.append

        def fail_spawn(command):
            raise OSError("could not open stream log")

        self.session.spawn_stream = fail_spawn

        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertFalse(payload["ok"])
        self.assertIn("could not start the cast engine", payload["error"])
        self.assertEqual(removed, ["HEADLESS-1"])
        self.assertIsNone(self.session.load()["active"])
        self.assertEqual(self.session.load()["ownedOutputs"], [])

    def test_create_rolls_back_when_state_save_raises(self):
        self.session.CREATE_HEALTH_DELAY = 0
        removed = []

        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1"},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        self.session.spawn_stream = lambda cmd: 4242
        self.session.pid_alive = lambda pid: True
        self.session.remove_output = removed.append
        self.session.stop_process = lambda pid, timeout=0: True

        def fail_save(_state):
            raise OSError("disk full")

        self.session._save_unlocked = fail_save

        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertFalse(payload["ok"])
        self.assertIn("disk full", payload["error"])
        self.assertEqual(removed, ["HEADLESS-1"])
        self.assertIsNone(self.session.load()["active"])

    def test_create_registers_the_output_before_spawning(self):
        self.session.CREATE_HEALTH_DELAY = 0
        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1"},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        seen = {}

        def _spawn(_cmd):
            # A concurrent reconcile between spawn and the full save must see
            # the output as owned, not as a process-backed orphan to kill.
            seen["owned"] = self.session.load()["ownedOutputs"]
            return 4242

        self.session.spawn_stream = _spawn
        self.session.pid_alive = lambda pid: True
        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertTrue(payload["ok"])
        self.assertEqual(seen["owned"], ["HEADLESS-1"])

    def test_rollback_does_not_clobber_a_concurrent_session(self):
        self.session.CREATE_HEALTH_DELAY = 0
        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1"},
        ]
        self.session.create_headless_output = lambda name: ("HEADLESS-1", [])
        self.session.apply_arrangement = lambda *a, **k: None
        self.session.spawn_stream = lambda cmd: 5150
        self.session.remove_output = lambda name: None
        self.session.stop_process = lambda pid, timeout=0: True

        def _die(_pid):
            # The engine dies during the health window, and a concurrent
            # create replaces the record before the rollback runs.
            self.session.save({"version": 1, "active": {
                "name": "HEADLESS-1", "pid": 654, "phase": "casting",
            }})
            return False

        self.session.pid_alive = _die
        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertFalse(payload["ok"])
        self.assertIn("cast engine exited", payload["error"])
        # The rollback must clear only its own incarnation.
        self.assertEqual(self.session.load()["active"]["pid"], 654)

    def test_duplicate_running_session_is_rejected(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 9, "phase": "casting",
        }})
        self.session.pid_is_engine = lambda pid: True
        payload = self.emit_command(self.session.cmd_create, self._args())
        self.assertFalse(payload["ok"])
        self.assertIn("already active", payload["error"])


class EventsTest(_TempPaths):
    def test_events_emits_only_new_lines_and_stops_on_terminal_phase(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        prefix = '{"type":"phase","phase":"starting"}\n'
        rest = (
            '{"type":"phase","phase":"casting","url":"http://x/s.m3u8"}\n'
            '{"type":"phase","phase":"idle","detail":"stopped"}\n'
        )
        self.session.STREAM_LOG.write_text(prefix + rest, encoding="utf-8")
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 123, "phase": "casting",
            "logOffset": len(prefix),
        }})
        self.session.pid_is_engine = lambda pid: True
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.session.cmd_events(argparse.Namespace(interval=0.01))
        messages = [json.loads(line) for line in out.getvalue().splitlines() if line]
        self.assertEqual([m["phase"] for m in messages], ["casting", "idle"])
        self.assertEqual(messages[0]["url"], "http://x/s.m3u8")

    def test_events_without_session_exits_idle(self):
        payload = self.emit_command(
            self.session.cmd_events, argparse.Namespace(interval=0.01))
        self.assertEqual(payload["phase"], "idle")

    def test_events_reports_dead_stream(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        self.session.STREAM_LOG.write_text("", encoding="utf-8")
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 999, "phase": "starting", "logOffset": 0,
        }})
        self.session.pid_is_engine = lambda pid: False
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.session.cmd_events(argparse.Namespace(interval=0.01))
        messages = [json.loads(line) for line in out.getvalue().splitlines() if line]
        self.assertEqual(messages[-1]["phase"], "stopped")

    def test_events_exits_when_stream_never_started(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        self.session.STREAM_LOG.write_text("", encoding="utf-8")
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": None, "phase": "starting", "logOffset": 0,
        }})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.session.cmd_events(argparse.Namespace(interval=0.01))
        messages = [json.loads(line) for line in out.getvalue().splitlines() if line]
        self.assertEqual(messages[-1]["phase"], "stopped")
        self.assertEqual(messages[-1]["detail"], "stream not started")

    def test_events_waits_for_pid_during_startup_grace(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        self.session.STREAM_LOG.write_text("", encoding="utf-8")
        started = {"version": 1, "active": {
            "name": "HEADLESS-1", "pid": None, "phase": "starting",
            "startedAt": self.session._now(), "logOffset": 0,
        }}
        casting = {"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 321, "phase": "casting",
            "startedAt": self.session._now(), "logOffset": 0,
        }}
        self.session.save(started)
        calls = {"n": 0}

        def _load():
            calls["n"] += 1
            # The first two polls still see the pre-spawn record; the engine
            # registers its pid before the next one.
            return started if calls["n"] <= 2 else casting

        self.session.load = _load
        self.session.pid_is_engine = lambda pid: False
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.session.cmd_events(argparse.Namespace(interval=0.01))
        messages = [json.loads(line) for line in out.getvalue().splitlines() if line]
        self.assertEqual(messages[-1]["phase"], "stopped")
        self.assertEqual(messages[-1]["detail"], "stream exited")

    def test_events_exits_on_persisted_disconnected(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        self.session.STREAM_LOG.write_text("", encoding="utf-8")
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": None, "phase": "disconnected",
            "logOffset": 0,
        }})
        self.session.pid_is_engine = lambda pid: True
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.session.cmd_events(argparse.Namespace(interval=0.01))
        messages = [json.loads(line) for line in out.getvalue().splitlines() if line]
        self.assertEqual(messages[-1]["phase"], "disconnected")

    def test_events_without_offset_starts_at_log_end(self):
        self.session.STATE_DIR.mkdir(parents=True, exist_ok=True)
        stale = '{"type":"phase","phase":"idle","detail":"previous run"}\n'
        self.session.STREAM_LOG.write_text(stale, encoding="utf-8")
        # No logOffset: a legacy record. Replaying the stale terminal line
        # would make the follower report idle for a live session.
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 999, "phase": "casting",
        }})
        self.session.pid_is_engine = lambda pid: False
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.session.cmd_events(argparse.Namespace(interval=0.01))
        messages = [json.loads(line) for line in out.getvalue().splitlines() if line]
        self.assertEqual([m["phase"] for m in messages], ["stopped"])
        self.assertEqual(messages[0]["detail"], "stream exited")
        self.assertEqual(
            self.session.load()["active"]["logOffset"], len(stale))


class RearrangeTest(_TempPaths):
    def test_rearrange_places_virtual_right_of_primary(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "res": "1920x1080@60", "scale": 1,
            "position": "0x0", "phase": "casting",
        }})
        self.session.list_monitors = lambda: [
            {"name": "eDP-1", "focused": True, "x": 0, "y": 0,
             "width": 1920, "height": 1080, "scale": 1},
            {"name": "HEADLESS-1", "x": 0, "y": 0, "width": 1920, "height": 1080},
        ]
        applied = []
        self.session.apply_arrangement = (
            lambda name, mode, position, scale: applied.append((name, mode, position, scale)))
        result = self.session.rearrange_active()
        self.assertTrue(result["ok"])
        self.assertTrue(result["rearranged"])
        self.assertEqual(applied[0], ("HEADLESS-1", "1920x1080@60", "1920x0", 1.0))
        self.assertEqual(self.session.load()["active"]["position"], "1920x0")

    def test_rearrange_reports_missing_output(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "res": "1920x1080@60", "phase": "casting",
        }})
        self.session.list_monitors = lambda: [{"name": "eDP-1"}]
        result = self.session.rearrange_active()
        self.assertFalse(result["ok"])
        self.assertIn("HEADLESS-1", result["error"])


class RemoveTest(_TempPaths):
    def test_remove_is_idempotent(self):
        payload = self.emit_command(self.session.cmd_remove, argparse.Namespace())
        self.assertTrue(payload["ok"])
        self.assertFalse(payload["removed"])

    def test_remove_stops_stream_and_output(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 321, "phase": "casting",
        }})
        stopped, removed = [], []
        self.session.stop_process = lambda pid, timeout=0: stopped.append(pid) or True
        self.session.remove_output = removed.append
        payload = self.emit_command(self.session.cmd_remove, argparse.Namespace())
        self.assertTrue(payload["ok"])
        self.assertTrue(payload["removed"])
        self.assertEqual(stopped, [321])
        self.assertEqual(removed, ["HEADLESS-1"])
        self.assertIsNone(self.session.load()["active"])

    def test_remove_reports_failure_and_keeps_ownership(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": None, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })

        def _fail(_name):
            raise self.session.SessionError("could not remove HEADLESS-1")

        self.session.remove_output = _fail
        payload = self.emit_command(self.session.cmd_remove, argparse.Namespace())
        # A failed output removal is reported as a failed remove, but the
        # engine itself stopped: `stopped` tells the panel teardown proceeded.
        self.assertFalse(payload["ok"])
        self.assertFalse(payload["removed"])
        self.assertTrue(payload["stopped"])
        self.assertTrue(payload["warnings"])
        self.assertIsNone(self.session.load()["active"])
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])

    def test_remove_keeps_record_when_engine_pid_survives(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 321, "phase": "casting",
        }})
        self.session.stop_process = lambda pid, timeout=0: False
        payload = self.emit_command(self.session.cmd_remove, argparse.Namespace())
        self.assertFalse(payload["ok"])
        self.assertFalse(payload["removed"])
        # The engine did not stop, so `stopped` must not claim it did.
        self.assertNotIn("stopped", payload)
        self.assertIn("did not exit", payload["error"])
        active = self.session.load()["active"]
        self.assertIsNotNone(active)
        self.assertEqual(active["pid"], 321)
        self.assertEqual(active["phase"], "stopped")

    def test_remove_does_not_clear_a_concurrent_new_session(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 321, "phase": "casting",
        }})

        def _remove(_name):
            # A new session replaces the record while remove is running.
            self.session.save({"version": 1, "active": {
                "name": "HEADLESS-2", "pid": 654, "phase": "casting",
            }})

        self.session.stop_process = lambda pid, timeout=0: True
        self.session.remove_output = _remove
        payload = self.emit_command(self.session.cmd_remove, argparse.Namespace())
        self.assertTrue(payload["ok"])
        self.assertEqual(self.session.load()["active"]["name"], "HEADLESS-2")

    def test_remove_does_not_clear_a_reused_output_name(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 321, "phase": "casting",
        }})

        def _remove(_name):
            # The freed name is reused by a fresh session (different pid)
            # before this stale remove takes the state lock.
            self.session.save({"version": 1, "active": {
                "name": "HEADLESS-1", "pid": 654, "phase": "casting",
            }})

        self.session.stop_process = lambda pid, timeout=0: True
        self.session.remove_output = _remove
        payload = self.emit_command(self.session.cmd_remove, argparse.Namespace())
        self.assertTrue(payload["ok"])
        active = self.session.load()["active"]
        self.assertIsNotNone(active)
        self.assertEqual(active["pid"], 654)

    def test_remove_skips_output_removal_for_a_newer_incarnation(self):
        self.session.save({
            "version": 1,
            "active": {"name": "HEADLESS-1", "pid": 321, "phase": "casting"},
            "ownedOutputs": ["HEADLESS-1"],
        })
        removed = []

        def _stop(_pid):
            # While the old engine is being stopped, a concurrent create
            # installs a new session under the same output name.
            self.session.save({
                "version": 1,
                "active": {"name": "HEADLESS-1", "pid": 654, "phase": "casting"},
                "ownedOutputs": ["HEADLESS-1"],
            })
            return True

        self.session.stop_process = _stop
        self.session.remove_output = removed.append
        payload = self.emit_command(self.session.cmd_remove, argparse.Namespace())
        # The display belongs to the new incarnation now: leave it in place,
        # and report that this remove did not remove anything.
        self.assertEqual(removed, [])
        self.assertFalse(payload["ok"])
        self.assertFalse(payload["removed"])
        self.assertTrue(payload["warnings"])
        self.assertEqual(self.session.load()["active"]["pid"], 654)
        self.assertEqual(self.session.load()["ownedOutputs"], ["HEADLESS-1"])

    def test_remove_saves_under_the_state_lock(self):
        self.session.save({"version": 1, "active": {
            "name": "HEADLESS-1", "pid": 321, "phase": "casting",
        }})
        self.session.stop_process = lambda pid, timeout=0: True
        self.session.remove_output = lambda _name: None
        held = []
        real_lock = self.session._state_lock
        real_save = self.session._save_unlocked

        @contextlib.contextmanager
        def _lock():
            with real_lock():
                held.append(True)
                try:
                    yield
                finally:
                    held.pop()

        def _save(state):
            self.assertTrue(held, "remove saved without the state lock")
            real_save(state)

        with mock.patch.object(self.session, "_state_lock", _lock), \
             mock.patch.object(self.session, "_save_unlocked", _save):
            payload = self.emit_command(
                self.session.cmd_remove, argparse.Namespace())
        self.assertTrue(payload["ok"])


if __name__ == "__main__":
    unittest.main()
