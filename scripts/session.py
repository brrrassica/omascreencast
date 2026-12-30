#!/usr/bin/env python3
"""omascreencast session state and virtual-monitor lifecycle (M2).

This module is the **single source of truth** for the active cast session. The
QML service, ``cast_engine.py`` and the CLI all read/write the same file:

    ~/.local/state/omascreencast/session.json      (atomic writes)

The legacy ``~/.config/omascreencast/runtime.json`` is no longer written; it is
removed the next time state is saved so ``stop``, the panel and reconciliation
can never disagree (split-brain fix).

Lifecycle
---------
``create``   choose a free ``HEADLESS-*`` name, ask Hyprland for a headless
             output, place it adjacent (right of the primary display) with the
             requested mode/scale, then launch ``cast_engine.py stream`` and
             record ``{name, deviceUuid, deviceName, pid, url, ...}``.
``remove``   signal the stream process group, remove the output, clear state.
             Idempotent: removing with no active session succeeds.
``reconcile`` compared recorded state against reality: stale sessions whose
             output or process is gone are cleaned automatically; outputs in
             our owned registry (or still targeted by our stream process) are
             removed too. A genuinely foreign ``HEADLESS-*`` output is only
             *reported* so a user-created output is never destroyed behind
             their back.
``keep``      mark a receiver/network drop as ``disconnected`` while keeping the
             virtual output (M6 preference).
``teardown``  idempotently stop every owned stream and remove every owned
             output; used before plugin removal and exposed over IPC.

Everything here is userspace: ``hyprctl`` and a child Python process only.
Runtime monitor changes use ``hyprctl eval 'hl.monitor({...})'`` because this
Hyprland build rejects ``hyprctl keyword monitor`` (Spike I).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import signal
import subprocess
import sys
import time
import traceback
from contextlib import contextmanager
from pathlib import Path

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

# The atomic-write helper lives beside this script; the path bootstrap above
# keeps the import working however the module is loaded (CLI, QML service,
# unit tests). It never imports back into this module, so there is no cycle.
import _atomic  # noqa: E402

# ---------------------------------------------------------------------------
# Paths and constants
# ---------------------------------------------------------------------------
STATE_VERSION = 1
STATE_DIR = Path(os.environ.get("XDG_STATE_HOME", Path.home() / ".local" / "state")) / "omascreencast"
STATE_FILE = STATE_DIR / "session.json"
CONFIG_DIR = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "omascreencast"
LEGACY_RUNTIME_FILE = CONFIG_DIR / "runtime.json"
DEVICE_CACHE = STATE_DIR / "devices.json"
STREAM_LOG = STATE_DIR / "stream.log"
# A fresh stream run truncates the log once it grows past this cap (never
# mid-run, which would break the offsets `events` follows): this is a size
# cap, not rotation.
STREAM_LOG_CAP = 4 * 1024 * 1024

SCRIPT_DIR = Path(__file__).resolve().parent
CAST_ENGINE = SCRIPT_DIR / "cast_engine.py"

HEADLESS_PREFIX = "HEADLESS-"
# `hyprctl` lists only 1920x1080@60 in availableModes, but the headless backend
# accepts other modes via hl.monitor (Spike D: 1600x900, 1280x720, 1024x768).
PREFERRED_MODE = "1920x1080@60"
DEFAULT_RES = PREFERRED_MODE
DEFAULT_PORT = 7236
DEFAULT_FPS = 30
DEFAULT_BITRATE = "6M"
DEFAULT_CODEC = "auto"
STREAM_STOP_TIMEOUT = 6.0
CREATE_HEALTH_DELAY = 0.75
# cmd_create records a pid-less "starting" session before spawn_stream() has
# returned; the events follower must not call that dead inside this window.
EVENTS_STARTUP_GRACE = 10.0
OUTPUT_WAIT_TIMEOUT = 6.0
OWNER = "tech.alatcerdas.omascreencast"

_NAME_RE = re.compile(r"^[A-Za-z0-9._-]+$")
_MODE_RE = re.compile(r"^\d{2,5}x\d{2,5}@\d{2,3}(?:\.\d+)?$")
_POSITION_RE = re.compile(r"^-?\d+x-?\d+$")


class SessionError(RuntimeError):
    """A lifecycle step failed with a user-actionable message."""


# ---------------------------------------------------------------------------
# State file (single source of truth; atomic writes)
# ---------------------------------------------------------------------------
def empty_state() -> dict:
    return {"version": STATE_VERSION, "active": None, "ownedOutputs": []}


def owned_outputs(state: dict | None = None) -> list[str]:
    """Outputs this plugin created and may therefore clean up later.

    An untracked ``HEADLESS-*`` output that is not in this registry is only ever
    reported, never removed: it may belong to the user (M6 guard rail).
    """
    source = load() if state is None else state
    names = source.get("ownedOutputs")
    if not isinstance(names, list):
        return []
    out: list[str] = []
    for name in names:
        if not isinstance(name, str):
            continue
        if not name.startswith(HEADLESS_PREFIX) or not _NAME_RE.match(name):
            continue
        if name not in out:
            out.append(name)
    return out


def _now() -> str:
    from datetime import datetime, timezone

    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _seconds_since(timestamp) -> float | None:
    """Age in seconds of an ``_now()``-style timestamp, or None if unparseable."""
    from datetime import datetime, timezone

    try:
        when = datetime.strptime(str(timestamp), "%Y-%m-%dT%H:%M:%SZ")
    except (TypeError, ValueError):
        return None
    return (datetime.now(timezone.utc) - when.replace(tzinfo=timezone.utc)).total_seconds()


# Record phases a terminated session carries: the engine's mark_stopped()
# clears the pid and writes "stopped" (clean exit), "error" (stream failure)
# or "disconnected" (receiver/network drop, via keep).
_TERMINAL_RECORD_PHASES = ("stopped", "disconnected", "error")


def _same_active(left, right) -> bool:
    """True when ``right`` is still the session incarnation ``left`` remembers.

    Every caller passes ``(snapshot, freshly-read-record)``: the slow steps
    (stopping the engine) run outside the lock, then the on-disk record is
    re-checked. The comparison follows how a record legitimately evolves:

    - live pids must be equal (a changed pid is a newer session reusing the
      name, since output names are reused across creates);
    - the engine's own graceful stop rewrites the record with ``pid: None``
      and a terminal phase (see ``_TERMINAL_RECORD_PHASES``) before the
      snapshot's owner re-checks, so that is the same incarnation — but only
      when the *fresh* record is the pid-less one. A pid-less live record
      ("starting"/"casting") on the fresh side is a newer create, and an old
      stopped snapshot must never be matched against a live pid.

    The phase can legitimately move on without that being a different session.
    """
    left = left if isinstance(left, dict) and left else None
    right = right if isinstance(right, dict) and right else None
    if left is None or right is None:
        return left is right
    if str(left.get("name") or "") != str(right.get("name") or ""):
        return False
    left_pid = left.get("pid")
    right_pid = right.get("pid")
    if left_pid is not None and right_pid is not None:
        return left_pid == right_pid
    if left_pid is None and right_pid is None:
        return True
    # Exactly one side is pid-less: only a fresh record the engine stopped
    # (pid cleared, terminal phase) still describes the remembered session.
    return (right_pid is None
            and str(right.get("phase") or "") in _TERMINAL_RECORD_PHASES)


def load() -> dict:
    """Return the session state; a missing/corrupt file is an empty state."""
    if not STATE_FILE.exists():
        return empty_state()
    try:
        data = json.loads(STATE_FILE.read_text(encoding="utf-8"))
    except (json.JSONDecodeError, OSError):
        return empty_state()
    if not isinstance(data, dict):
        return empty_state()
    data.setdefault("version", STATE_VERSION)
    data.setdefault("active", None)
    data.setdefault("ownedOutputs", [])
    return data


@contextmanager
def _state_lock():
    """Advisory exclusive lock shared by the CLI, QML and the engine."""
    try:
        import fcntl
    except ImportError:  # pragma: no cover - Linux-only project
        yield
        return
    _atomic.secure_dir(STATE_DIR)
    lock_path = Path(str(STATE_FILE) + ".lock")
    with open(lock_path, "a", encoding="utf-8") as handle:
        _atomic.secure_file(lock_path)
        try:
            fcntl.flock(handle, fcntl.LOCK_EX)
            yield
        finally:
            fcntl.flock(handle, fcntl.LOCK_UN)


def _save_unlocked(state: dict) -> None:
    _atomic.secure_dir(STATE_DIR)
    state.setdefault("version", STATE_VERSION)
    state.setdefault("active", None)
    state["ownedOutputs"] = owned_outputs(state)
    # mkstemp + os.replace: a pre-planted symlink at any predictable temp
    # path must never be followed (see _atomic.write_text).
    _atomic.write_text(STATE_FILE, json.dumps(state, indent=2) + "\n")
    # Unify: the old split-brain source is retired as soon as we write state.
    try:
        LEGACY_RUNTIME_FILE.unlink()
    except OSError:
        pass


def save(state: dict) -> None:
    with _state_lock():
        _save_unlocked(state)


def update_active(fields: dict) -> dict | None:
    """Merge fields into the active session, creating one if the engine runs alone."""
    with _state_lock():
        state = load()
        active = state.get("active")
        if not isinstance(active, dict):
            active = {}
        active.update(fields)
        active["updatedAt"] = _now()
        state["active"] = active
        state["version"] = STATE_VERSION
        _save_unlocked(state)
    return active


def update_active_if(snapshot: dict, fields: dict) -> bool:
    """Merge ``fields`` into the active record only while it is still ``snapshot``'s session.

    The engine passes the record it registered at startup as ``snapshot``
    (left side of the directional ``_same_active`` comparison) and the
    freshly-read record as ``right``. The identity re-check and the save share
    the state lock, so a record that changed hands between the engine's
    startup registration and this write — a concurrent ``create`` — is never
    clobbered by the older engine. Returns True when the record was written.
    """
    with _state_lock():
        state = load()
        active = state.get("active")
        if not (isinstance(active, dict) and active
                and _same_active(snapshot, active)):
            return False
        active.update(fields)
        active["updatedAt"] = _now()
        state["active"] = active
        state["version"] = STATE_VERSION
        _save_unlocked(state)
    return True


def mark_stopped(phase: str = "stopped") -> None:
    """Mark the session terminated but keep its name so the output can be removed.

    Called by ``cast_engine.py`` on teardown. ``phase="disconnected"`` records a
    receiver/network drop so the service can keep or remove the output per the
    user's preference (M6). The output is intentionally left in place:
    ``session.py remove`` or reconciliation owns output removal.
    """
    with _state_lock():
        state = load()
        active = state.get("active")
        if not isinstance(active, dict):
            return
        active.update({"phase": str(phase or "stopped"), "pid": None, "url": "",
                       "stoppedAt": _now()})
        state["active"] = active
        _save_unlocked(state)


def mark_stopped_if(snapshot: dict, phase: str = "stopped") -> bool:
    """Mark the session terminated only while the record is still ``snapshot``'s.

    Engine-side counterpart of ``mark_stopped`` for teardown paths that run
    long after the startup registration: the on-disk record is re-read under
    the state lock and compared directionally (``snapshot`` left, fresh
    record right), so a newer create's fresh record is never stamped pid-less
    "stopped" by an old engine — that would kill the new session's
    follower/panel and let the next reconcile remove its output. Returns True
    when the record was written.
    """
    with _state_lock():
        state = load()
        active = state.get("active")
        if not (isinstance(active, dict) and active
                and _same_active(snapshot, active)):
            return False
        active.update({"phase": str(phase or "stopped"), "pid": None, "url": "",
                       "stoppedAt": _now()})
        state["active"] = active
        _save_unlocked(state)
    return True


def clear_active(remove_owned: str = "") -> None:
    """Clear the active session while preserving the output registry."""
    with _state_lock():
        state = load()
        state["active"] = None
        state["version"] = STATE_VERSION
        owned = owned_outputs(state)
        if remove_owned:
            owned = [name for name in owned if name != remove_owned]
        state["ownedOutputs"] = owned
        _save_unlocked(state)


def _locked_active() -> dict | None:
    """Snapshot the on-disk active record under the state lock.

    Slow steps (stopping the engine) run outside the lock; before acting on
    the session's output, callers re-check whether the record they snapshotted
    is still the one on disk.
    """
    with _state_lock():
        return load().get("active")


# ---------------------------------------------------------------------------
# Process helpers
# ---------------------------------------------------------------------------
def pid_alive(pid) -> bool:
    """True when ``pid`` exists and is signalable by this user."""
    try:
        value = int(pid)
    except (TypeError, ValueError):
        return False
    if value <= 0:
        return False
    try:
        os.kill(value, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    return True


def _proc_argv(pid) -> list[str] | None:
    """Return a process's argv from procfs, or ``None`` when unavailable."""
    try:
        value = int(pid)
    except (TypeError, ValueError):
        return None
    if value <= 0:
        return None
    try:
        raw = (Path("/proc") / str(value) / "cmdline").read_bytes()
    except OSError:
        return None
    return [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]


def _argv_is_engine(argv: list[str]) -> bool:
    """True when ``argv`` invokes this installation's ``CAST_ENGINE``."""
    for part in argv:
        # Cheap prefilter before touching the filesystem.
        if Path(part).name != CAST_ENGINE.name:
            continue
        try:
            resolved = Path(part).resolve()
        except OSError:
            # Unresolvable (permissions/racing deletion): compare lexically.
            if os.path.abspath(part) == str(CAST_ENGINE):
                return True
            continue
        if resolved == CAST_ENGINE:
            return True
    return False


def _pid_matches_engine(pid) -> bool:
    """True unless procfs shows ``pid`` running a different program."""
    argv = _proc_argv(pid)
    if argv is None:
        return True
    return _argv_is_engine(argv)


def pid_is_engine(pid) -> bool:
    """True when ``pid`` is alive and not known to be a different program.

    When procfs is unavailable or the command line cannot be read, fall back
    to liveness; ``stop_process`` remains strict and never signals an
    unverified PID.
    """
    if not pid_alive(pid):
        return False
    return _pid_matches_engine(pid)


def _child_pids(pid: int) -> list[int]:
    """Return ``pid``'s direct children from procfs, best effort."""
    children: list[int] = []
    tasks = Path("/proc") / str(pid) / "task"
    try:
        entries = list(tasks.iterdir())
    except OSError:
        return children
    for entry in entries:
        try:
            raw = (entry / "children").read_text(encoding="utf-8")
        except OSError:
            continue
        for part in raw.split():
            try:
                child = int(part)
            except ValueError:
                continue
            if child > 0 and child not in children:
                children.append(child)
    return children


def _descendant_pids(pid: int) -> list[int]:
    """Return every descendant of ``pid`` recorded in procfs."""
    found: list[int] = []
    seen = {pid}
    pending = [pid]
    while pending:
        parent = pending.pop()
        for child in _child_pids(parent):
            if child in seen:
                continue
            seen.add(child)
            found.append(child)
            pending.append(child)
    return found


def _signal_tree(pid: int, sig: int) -> bool:
    """Signal the stream process tree without ever hitting a shared group.

    ``spawn_stream`` starts a new session, so the engines we spawn are group
    leaders and ``killpg`` covers their whole tree. Engines discovered by
    scanning ``/proc`` may share a launcher's process group; signalling that
    group would also hit unrelated shells and jobs, so those are signalled
    individually along with their explicit procfs descendants.
    """
    try:
        pgid = os.getpgid(pid)
    except OSError:
        pgid = None
    if pgid is not None and pgid == pid:
        try:
            os.killpg(pgid, sig)
            return True
        except ProcessLookupError:
            return False
        except OSError:
            pass
    targets = [pid] + _descendant_pids(pid)
    delivered = False
    for target in targets:
        try:
            os.kill(target, sig)
            delivered = True
        except OSError:
            continue
    return delivered


def stop_process(pid, timeout: float = STREAM_STOP_TIMEOUT) -> bool:
    """Stop a stream process tree gracefully, then forcefully; True when gone."""
    try:
        value = int(pid)
    except (TypeError, ValueError):
        return True
    if value <= 0 or not pid_alive(value):
        return True
    argv = _proc_argv(value)
    if not argv or not _argv_is_engine(argv):
        # The PID was reused by an unrelated process: never signal it.
        return True

    _signal_tree(value, signal.SIGTERM)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not pid_alive(value):
            return True
        time.sleep(0.15)

    # The graceful wait can outlive the engine: re-verify the identity before
    # escalating, or a PID reused by an unrelated process in the meantime
    # would be SIGKILLed (there is no handler-verify cycle to protect it).
    argv = _proc_argv(value)
    if not argv or not _argv_is_engine(argv):
        # Gone, or the PID now runs a different program: never kill it.
        return not pid_alive(value)

    _signal_tree(value, signal.SIGKILL)
    for _ in range(20):
        if not pid_alive(value):
            return True
        time.sleep(0.1)
    return not pid_alive(value)


def spawn_stream(command: list[str]) -> int:
    """Start the cast engine detached; return its pid."""
    _atomic.secure_dir(STATE_DIR)
    try:
        oversized = STREAM_LOG.stat().st_size > STREAM_LOG_CAP
    except OSError:
        oversized = False  # no log yet (or unreadable): nothing to trim
    if oversized:
        # Between runs (never mid-run): the previous run's follower is gone,
        # and a fresh run must not inherit an unbounded log.
        with open(STREAM_LOG, "wb"):
            pass
    descriptor = os.open(
        STREAM_LOG, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600
    )
    _atomic.secure_file(STREAM_LOG)
    with os.fdopen(descriptor, "ab") as log:
        proc = subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            cwd=str(SCRIPT_DIR),
        )
    return proc.pid


def stream_command(
    name: str,
    *,
    device: str = "",
    host: str = "",
    fps: int = DEFAULT_FPS,
    bitrate: str = DEFAULT_BITRATE,
    port: int = DEFAULT_PORT,
    codec: str = DEFAULT_CODEC,
) -> list[str]:
    """Build the ``cast_engine.py stream`` argv for the session output.

    The engine never read ``--res`` (output creation lives here), so the
    mode is only validated by create and recorded in the session state.
    """
    command = [
        sys.executable, str(CAST_ENGINE), "stream",
        "--output", name,
        "--fps", str(fps),
        "--bitrate", str(bitrate),
        "--port", str(port),
        "--codec", str(codec),
    ]
    if device:
        command += ["--device", device]
    if host:
        command += ["--host", host]
    return command


def _tail(path: Path, limit: int = 400) -> str:
    try:
        data = path.read_bytes()[-limit:]
        return data.decode("utf-8", "replace").strip()
    except OSError:
        return ""


def stream_log_offset() -> int:
    """Byte offset of the current end of the stream log (per-run error tail)."""
    try:
        return STREAM_LOG.stat().st_size
    except OSError:
        return 0


def _tail_since(path: Path, offset: int, limit: int = 2000) -> str:
    """Read only what this run appended, so old errors are never reported.

    A traceback can be longer than ``limit``: the tail of the appended region
    is read so the final error line is never cut off.
    """
    try:
        start = max(0, int(offset))
        size = path.stat().st_size
        if size < start:
            # The log was truncated/rotated under us: the recorded offset no
            # longer marks this run's output, so report the current tail rather
            # than silently dropping the engine's actual error.
            start = max(0, size - limit)
        else:
            # Keep the end of this run's own output: its last line carries
            # the actual failure.
            start = max(start, size - limit)
        with open(path, "rb") as handle:
            handle.seek(start)
            data = handle.read(limit)
        return data.decode("utf-8", "replace").strip()
    except OSError:
        return ""


# A post-truncation read replays at most this many recent bytes instead of
# the whole old log, so a stale terminal phase at the file head cannot be
# resurrected (mirrors `_tail_since`'s bounded tail). The engine's phase
# lines are short JSONL; 4 KiB covers many lines of a single poll.
_TRUNCATED_READ_LIMIT = 4096


def _read_appended(path: Path, offset: int) -> tuple[str, int]:
    """Read everything appended since ``offset``; recover after a truncation.

    When the log was truncated/rotated under us, the recorded offset no
    longer marks this run's output: replaying from zero would re-emit old
    lines (a stale terminal phase at the file head makes the events follower
    exit and misreport a live session), so only the recent tail is read.
    """
    try:
        size = path.stat().st_size
    except OSError:
        return "", max(0, int(offset))
    start = max(0, int(offset))
    if size < start:
        # Truncated/rotated: resume near the end with a bounded read.
        start = max(0, size - _TRUNCATED_READ_LIMIT)
    if size == start:
        return "", start
    try:
        with open(path, "rb") as handle:
            handle.seek(start)
            data = handle.read()
    except OSError:
        return "", start
    return data.decode("utf-8", "replace"), start + len(data)


# ---------------------------------------------------------------------------
# hyprctl helpers
# ---------------------------------------------------------------------------
def _run(command: list[str], timeout: float = 5.0) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    except FileNotFoundError as exc:
        raise SessionError(
            "`hyprctl` was not found — is this an Omarchy/Hyprland session?"
        ) from exc
    except subprocess.SubprocessError as exc:
        raise SessionError(f"`{command[0]}` failed: {exc}") from exc


def _stderr(result: subprocess.CompletedProcess) -> str:
    return (result.stderr or result.stdout or "").strip()


def list_monitors() -> list[dict]:
    """Return ``hyprctl monitors all -j`` as a list of dicts."""
    result = _run(["hyprctl", "monitors", "all", "-j"])
    if result.returncode != 0:
        raise SessionError(
            "Hyprland did not report monitors "
            f"(`hyprctl monitors` exit {result.returncode}): {_stderr(result)}"
        )
    try:
        data = json.loads(result.stdout or "[]")
    except json.JSONDecodeError as exc:
        raise SessionError("could not parse the Hyprland monitor list") from exc
    if not isinstance(data, list):
        raise SessionError("could not parse the Hyprland monitor list")
    return [m for m in data if isinstance(m, dict)]


def _monitor_names(monitors: list[dict]) -> set[str]:
    return {str(m.get("name", "")) for m in monitors}


def find_monitor(name: str, monitors: list[dict]) -> dict | None:
    for monitor in monitors:
        if str(monitor.get("name", "")) == name:
            return monitor
    return None


def next_headless_name(monitors: list[dict], prefix: str = HEADLESS_PREFIX) -> str:
    """Pick the first unused ``HEADLESS-<n>`` name (deterministic teardown/reconcile)."""
    used = _monitor_names(monitors)
    index = 1
    while f"{prefix}{index}" in used:
        index += 1
    return f"{prefix}{index}"


def logical_size(monitor: dict) -> tuple[int, int]:
    """Return the monitor size in layout (logical) pixels."""
    try:
        scale = float(monitor.get("scale") or 1) or 1.0
    except (TypeError, ValueError):
        scale = 1.0
    width = int(round((int(monitor.get("width") or 0)) / scale))
    height = int(round((int(monitor.get("height") or 0)) / scale))
    # 90°/270° transforms swap the logical axes, matching Hyprland's layout
    # (and Model.js:monitorLogicalSize).
    if int(monitor.get("transform") or 0) % 2 == 1:
        width, height = height, width
    return width, height


def primary_monitor(monitors: list[dict]) -> dict | None:
    """The focused display, else the first enabled physical one."""
    for monitor in monitors:
        if monitor.get("focused") is True:
            return monitor
    for monitor in monitors:
        name = str(monitor.get("name", ""))
        if not name.startswith(HEADLESS_PREFIX) and monitor.get("disabled") is not True:
            return monitor
    for monitor in monitors:
        if monitor.get("disabled") is not True:
            return monitor
    return monitors[0] if monitors else None


def position_right_of(primary: dict | None) -> str:
    """Place a new output immediately right of ``primary`` (adjacency = cursor).

    Spike I: the pointer can only enter an adjacent virtual output, so this is the
    correct default arrangement rather than Hyprland's diagonal auto-placement.
    """
    if not primary:
        return "0x0"
    width, _height = logical_size(primary)
    x = int(primary.get("x") or 0) + width
    y = int(primary.get("y") or 0)
    return f"{x}x{y}"


def _fmt_number(value: float) -> str:
    return str(int(value)) if float(value).is_integer() else str(value)


def lua_monitor_rule(name: str, mode: str, position: str, scale: float) -> str:
    """Render a literal ``hl.monitor({...})`` rule (never arbitrary Lua)."""
    return (
        'hl.monitor({ output="%s", mode="%s", position="%s", scale=%s })'
        % (name, mode, position, _fmt_number(scale))
    )


def apply_arrangement(name: str, mode: str, position: str, scale: float = 1.0) -> None:
    """Apply a runtime arrangement via ``hyprctl eval`` (Spike I).

    ``hyprctl keyword monitor`` is rejected by this build's Lua parser; ``eval``
    is the supported form.
    """
    if not _NAME_RE.match(name):
        raise SessionError(f"invalid output name: {name!r}")
    if not _MODE_RE.match(mode):
        raise SessionError(f"invalid mode: {mode!r} (expected WxH@Hz)")
    if not _POSITION_RE.match(position):
        raise SessionError(f"invalid position: {position!r} (expected XxY)")
    try:
        scale_value = float(scale)
    except (TypeError, ValueError) as exc:
        raise SessionError(f"invalid scale: {scale!r}") from exc
    if scale_value <= 0:
        raise SessionError(f"invalid scale: {scale!r}")

    result = _run(["hyprctl", "eval", lua_monitor_rule(name, mode, position, scale_value)])
    message = _stderr(result)
    lowered = message.lower()
    if result.returncode != 0 or "error" in lowered or "invalid" in lowered:
        raise SessionError(f"could not arrange {name}: {message or 'unknown error'}")


def create_headless_output(name: str | None = None) -> tuple[str, list[dict]]:
    """Create a headless output and return its final name plus the monitor list.

    A custom name is preferred (Spike A), with a fallback to Hyprland's
    auto-generated ``HEADLESS-N`` when a build rejects the argument.
    """
    before = _monitor_names(list_monitors())
    result = _run(["hyprctl", "output", "create", "headless"] + ([name] if name else []))
    ok = result.returncode == 0 and "ok" in (result.stdout or "").lower()
    if not ok and name:
        result = _run(["hyprctl", "output", "create", "headless"])
        ok = result.returncode == 0 and "ok" in (result.stdout or "").lower()
    if not ok:
        detail = _stderr(result) or "no headless backend reported"
        raise SessionError(f"could not create a virtual output: {detail}")

    monitors = wait_for_new_output(before)
    created = _monitor_names(monitors) - before
    if name and name in created:
        return name, monitors
    # `hyprctl output create` replies only "ok" and never names what it made,
    # so the created name has to come from the monitor diff. A physical
    # monitor (DP-3) can hotplug during the wait; adopting it would cast and
    # later remove the user's real screen, so only a name carrying the
    # headless prefix counts as the output this call created.
    headless = sorted(n for n in created if n.startswith(HEADLESS_PREFIX))
    if not headless:
        raise SessionError(
            "Hyprland accepted the command but reported no new output — "
            "the headless backend may be unavailable."
            if not created else "no virtual output appeared"
        )
    return headless[0], monitors


def wait_for_new_output(before: set[str], timeout: float = OUTPUT_WAIT_TIMEOUT) -> list[dict]:
    """Poll the monitor list until an output not in ``before`` appears."""
    deadline = time.monotonic() + timeout
    monitors = list_monitors()
    while time.monotonic() < deadline:
        if _monitor_names(monitors) - before:
            return monitors
        time.sleep(0.1)
        monitors = list_monitors()
    return monitors


def remove_output(name: str) -> None:
    """Remove a virtual output; a missing output is not an error (idempotent)."""
    if not name:
        return
    result = _run(["hyprctl", "output", "remove", name])
    if result.returncode == 0:
        return
    message = _stderr(result).lower()
    if "not found" in message or "no such" in message or "doesn't exist" in message:
        return
    raise SessionError(f"could not remove {name}: {_stderr(result)}")


# ---------------------------------------------------------------------------
# Device metadata (cached by discovery in M1)
# ---------------------------------------------------------------------------
def _read_json(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (json.JSONDecodeError, OSError):
        return {}


def device_info(uuid: str = "", host: str = "") -> dict:
    """Look up a receiver's cached name/model/host (best effort, never fatal)."""
    cache = _read_json(DEVICE_CACHE)
    for key in (uuid, host):
        entry = cache.get(key) if key else None
        if isinstance(entry, dict):
            return {
                "name": str(entry.get("name") or ""),
                "model": str(entry.get("model") or ""),
                "host": str(entry.get("host") or host or ""),
                "codecs": list(entry.get("codecs") or []),
            }
    return {"name": "", "model": "", "host": host, "codecs": []}


# ---------------------------------------------------------------------------
# Reconciliation
# ---------------------------------------------------------------------------
def _cleanup_active(active: dict) -> None:
    pid = active.get("pid")
    if pid:
        stop_process(pid)
    name = str(active.get("name") or "")
    # Only remove an output we recorded as ours. A legacy record without the
    # marker is still treated as ours; anything else is left alone.
    owned = active.get("ownedBy") in (OWNER, None)
    if name and owned:
        try:
            remove_output(name)
        except SessionError:
            pass


def reconcile(
    monitors: list[dict] | None = None,
    alive=pid_alive,
    stop=stop_process,
    remove=remove_output,
    streams=None,
    engine=_pid_matches_engine,
) -> dict:
    """Converge recorded state with reality (M6 startup reconciliation).

    Stale sessions are cleaned automatically. Orphaned ``HEADLESS-*`` outputs
    we recorded as ours are removed too, and so are outputs still targeted by
    one of our own ``cast_engine.py stream`` processes (a recorder left behind
    by a crash before state was written). A genuinely foreign headless output
    is only reported in ``orphans`` — never removed behind the user's back.

    All collaborators are injectable so the suite runs without Hyprland.
    """
    monitors = list_monitors() if monitors is None else monitors
    names = _monitor_names(monitors)
    streams = find_stream_processes if streams is None else streams
    state = load()
    active = state.get("active")
    owned = owned_outputs(state)
    snapshot_active = active
    snapshot_owned = set(owned)
    removed_names: set[str] = set()
    result = {
        "ok": True,
        "cleaned": False,
        "reasons": [],
        "active": None,
        "orphans": [],
        "cleanedOrphans": [],
    }

    active_updated = False
    if isinstance(active, dict) and active:
        reasons: list[str] = []
        warnings: list[str] = []
        name = str(active.get("name") or "")
        pid = active.get("pid")
        pid_ours = bool(pid) and alive(pid) and engine(pid)
        phase = str(active.get("phase") or "")
        if name and name not in names:
            reasons.append("output missing")
        if pid and not pid_ours:
            reasons.append("stream not running")
        if not pid and phase in ("starting", "casting"):
            reasons.append("stream not started")
        if phase == "stopped" and not pid:
            reasons.append("cast stopped")
        if phase == "stopped" and pid and pid_ours:
            # A previous stop/remove could not finish (the engine survived
            # SIGKILL or the output removal failed): retry the cleanup.
            reasons.append("cleanup incomplete")

        if reasons:
            stopped = True
            if pid_ours:
                stopped = bool(stop(pid))
                if not stopped:
                    warnings.append(f"stream pid {pid} did not exit")
            output_missing = bool(name) and name not in names
            # Only drop the output once its engine is gone (or it is already
            # missing): removing it while the stream survives would yank the
            # display out from under a live process (mirrors `cmd_remove`).
            removed = output_missing or not name
            if name and name in names and stopped:
                newer_owner = False
                try:
                    current = _locked_active()
                    newer_owner = bool(
                        isinstance(current, dict) and current
                        and not _same_active(snapshot_active, current))
                except OSError:
                    pass  # unreadable state: removal proceeds as before
                if newer_owner:
                    # A concurrent create claimed this name while we stopped
                    # the old engine: the display is its output now (mirrors
                    # `cmd_remove`).
                    warnings.append(f"{name} was claimed by a newer session")
                else:
                    try:
                        remove(name)
                        removed = True
                    except SessionError as exc:
                        warnings.append(str(exc))
            if name and (output_missing or removed):
                owned = [item for item in owned if item != name]
                removed_names.add(name)
                # The output is gone; keep the later orphan scan from treating
                # the pre-cleanup monitor snapshot as still-existing output.
                names.discard(name)
            # Only drop the record when the engine is gone and the output is
            # either missing or was removed; otherwise keep a reduced record
            # so `remove`/`reconcile` can retry. Never destroy the sole
            # pointer to a possibly-live engine (mirrors `cmd_remove`).
            if stopped and (output_missing or removed):
                state["active"] = None
                result["cleaned"] = True
                result["reasons"] = reasons
                if warnings:
                    result["warnings"] = warnings
            else:
                kept = dict(active)
                kept["phase"] = "stopped"
                state["active"] = kept
                active_updated = True
                result["active"] = kept
                result["reasons"] = reasons
                if warnings:
                    result["warnings"] = warnings
                if not stopped:
                    result["ok"] = False
                    result["error"] = f"stream pid {pid} did not exit"
        else:
            result["active"] = active

    keep = str((result["active"] or {}).get("name") or "")
    # Forget names whose output no longer exists; otherwise a later user-created
    # output that happens to reuse the name could be mistaken for ours.
    owned = [name for name in owned if name in names or name == keep]
    orphans: list[str] = []
    cleaned_orphans: list[str] = []
    for name in sorted(names):
        if not name.startswith(HEADLESS_PREFIX) or name == keep:
            continue
        try:
            pids = list(streams(name) or [])
        except (OSError, SessionError):
            pids = []
        if name not in owned and not pids:
            # Not provably ours: report it for an explicit user action.
            orphans.append(name)
            continue
        survived = False
        for pid in pids:
            try:
                if not stop(pid):
                    survived = True
            except (OSError, SessionError):
                # Could not verify the engine died: keep the output.
                survived = True
        if survived:
            # A live engine still casts into this output: removing it would
            # yank the display out from under the process (mirrors the active
            # branch and `cmd_remove`). Report it instead of cleaning it.
            orphans.append(name)
            continue
        try:
            remove(name)
        except SessionError:
            orphans.append(name)
            continue
        cleaned_orphans.append(name)
        removed_names.add(name)
        owned = [item for item in owned if item != name]

    owned_changed = state.get("ownedOutputs") != owned
    state["ownedOutputs"] = owned
    if (result["cleaned"] or active_updated or cleaned_orphans
            or result["active"] is None or owned_changed):
        try:
            with _state_lock():
                # Re-read under the lock: the engine, a second create or the
                # panel may have written since our snapshot. Merge their record
                # and registry instead of clobbering them with stale values.
                fresh = load()
                fresh_active = fresh.get("active")
                if _same_active(snapshot_active, fresh_active):
                    if result["cleaned"]:
                        fresh["active"] = None
                    elif active_updated:
                        fresh["active"] = state.get("active")
                else:
                    # A concurrent writer owns the record now: keep its version.
                    result["active"] = fresh_active
                    if isinstance(fresh_active, dict) and fresh_active:
                        result["cleaned"] = False
                keep_name = str((result["active"] or {}).get("name") or "")
                fresh_owned = owned_outputs(fresh)
                # Drop outputs we physically removed even if a concurrent writer
                # re-added them: the display no longer exists.
                fresh_owned = [n for n in fresh_owned if n not in removed_names]
                # Prune names this snapshot proved gone, but only ones we
                # inspected: a concurrent create's output may not have appeared
                # in the monitor list yet and must not be forgotten.
                fresh_owned = [
                    n for n in fresh_owned
                    if not (n in snapshot_owned and n not in names and n != keep_name)
                ]
                fresh["ownedOutputs"] = fresh_owned
                _save_unlocked(fresh)
        except OSError as exc:
            result["ok"] = False
            result["error"] = f"failed to persist session state: {exc}"
            result["saveFailed"] = True
    result["orphans"] = orphans
    result["cleanedOrphans"] = cleaned_orphans
    return result


# ---------------------------------------------------------------------------
# Commands
# ---------------------------------------------------------------------------
def _emit(payload: dict) -> None:
    print(json.dumps(payload, separators=(",", ":")), flush=True)


def _validate_choice(args: argparse.Namespace) -> None:
    if not args.device and not args.host:
        raise SessionError("one of --device or --host is required")
    if args.name and not _NAME_RE.match(args.name):
        raise SessionError(f"invalid output name: {args.name!r}")
    if not _MODE_RE.match(args.res):
        raise SessionError(f"invalid --res {args.res!r} (expected WxH@Hz)")
    if args.position and not _POSITION_RE.match(args.position):
        raise SessionError(f"invalid --position {args.position!r} (expected XxY)")
    try:
        scale = float(args.scale)
    except (TypeError, ValueError) as exc:
        raise SessionError(f"invalid --scale {args.scale!r}") from exc
    if not 0 < scale <= 4:
        # Same cap as display_config.py's scale field.
        raise SessionError(f"invalid --scale {args.scale!r} (expected 0 < scale <= 4)")
    try:
        fps = int(args.fps)
    except (TypeError, ValueError) as exc:
        raise SessionError(f"invalid --fps {args.fps!r}") from exc
    if not 1 <= fps <= 240:
        raise SessionError(f"invalid --fps {args.fps!r} (expected 1..240)")
    try:
        port = int(args.port)
    except (TypeError, ValueError) as exc:
        raise SessionError(f"invalid --port {args.port!r}") from exc
    if not 1 <= port <= 65535:
        raise SessionError(f"invalid --port {args.port!r} (expected 1..65535)")


def _rollback_create(created_name: str, mine: dict | None = None) -> None:
    """Undo this create's state without clobbering a concurrent session.

    ``mine`` is the record this create persisted (None when it never got that
    far, e.g. a spawn failure): only an on-disk record that is still this
    create's incarnation may be cleared, mirroring `cmd_remove`/`cmd_cleanup`.
    """
    with _state_lock():
        state = load()
        current = state.get("active")
        if mine is None:
            # No record of ours is on disk, so any active record belongs to a
            # concurrent writer: leave it alone.
            pass
        elif (not isinstance(current, dict) or not current
                or _same_active(mine, current)):
            state["active"] = None
        state["version"] = STATE_VERSION
        state["ownedOutputs"] = [
            name for name in owned_outputs(state) if name != created_name
        ]
        _save_unlocked(state)


def _create(args: argparse.Namespace) -> int:
    _validate_choice(args)

    state = load()
    existing = state.get("active")
    stale_name = ""
    if isinstance(existing, dict) and existing:
        running = bool(existing.get("pid")) and pid_is_engine(existing.get("pid"))
        if running and existing.get("phase") != "stopped":
            name = existing.get("name") or "a virtual output"
            raise SessionError(f"a session is already active ({name}); run 'remove' first")
        # Stale leftover (crashed shell, stopped cast): clean it before reusing.
        stale_name = str(existing.get("name") or "")
        _cleanup_active(existing)
        clear_active(remove_owned=stale_name)

    monitors = list_monitors()
    name = args.name or next_headless_name(monitors)
    position = args.position or position_right_of(primary_monitor(monitors))
    mode = args.res
    info = device_info(args.device, args.host)
    device_host = args.host or info.get("host") or ""

    created_name = ""
    pid = 0
    saved_record: dict | None = None
    try:
        created_name, _monitors_after = create_headless_output(name)
        # Register the output before spawning: between spawn_stream() and the
        # locked save below, a concurrent reconcile would otherwise see a
        # process-backed orphan (a fresh engine targeting an output no state
        # owns yet) and stop it. The later full save remains the authority.
        try:
            with _state_lock():
                fresh = load()
                fresh_owned = owned_outputs(fresh)
                if created_name not in fresh_owned:
                    fresh_owned.append(created_name)
                    fresh["ownedOutputs"] = fresh_owned
                    _save_unlocked(fresh)
        except OSError:
            pass  # best effort: the authoritative save below registers it too
        try:
            apply_arrangement(created_name, mode, position, args.scale)
        except SessionError:
            if mode == PREFERRED_MODE:
                raise
            # The headless backend only offers one mode (Spike A); retry with it.
            mode = PREFERRED_MODE
            apply_arrangement(created_name, mode, position, args.scale)

        monitor = find_monitor(created_name, list_monitors()) or {}
        # The engine's JSONL phase events go to STREAM_LOG (its stdout). Record
        # the log position now so `events` can follow only this run's output.
        log_offset = stream_log_offset()
        active = {
            "name": created_name,
            "ownedBy": OWNER,
            "deviceUuid": args.device,
            "deviceName": args.device_name or info.get("name") or "",
            "deviceHost": device_host,
            "res": mode,
            "position": position,
            "scale": float(args.scale),
            "width": int(monitor.get("width") or 0),
            "height": int(monitor.get("height") or 0),
            "pid": None,
            "url": "",
            "port": args.port,
            "codec": args.codec,
            "phase": "starting",
            "startedAt": _now(),
            "logOffset": log_offset,
        }

        command = stream_command(
            created_name,
            device=args.device,
            host=device_host,
            fps=args.fps,
            bitrate=args.bitrate,
            port=args.port,
            codec=args.codec,
        )
        try:
            pid = spawn_stream(command)
        except (OSError, subprocess.SubprocessError) as exc:
            raise SessionError(f"could not start the cast engine: {exc}") from exc
        if not pid:
            raise SessionError("could not start the cast engine")
        # Persist the pid with the starting record under the state lock: a
        # pid-less "starting" record makes a concurrent `reconcile`/`events`
        # treat the healthy engine as dead and tear it down, and an unlocked
        # save could clobber an engine-side pid/phase update.
        active["pid"] = pid
        with _state_lock():
            fresh = load()
            fresh_active = fresh.get("active")
            if (isinstance(fresh_active, dict) and fresh_active
                    and str(fresh_active.get("name") or "")
                    not in ("", created_name, stale_name)):
                # A second create claimed the session while this one spawned:
                # abort ours instead of overwriting its live record.
                raise SessionError(
                    "another session was created concurrently ("
                    + (str(fresh_active.get("name") or "") or "unknown") + ")"
                )
            fresh_owned = owned_outputs(fresh)
            if created_name not in fresh_owned:
                fresh_owned.append(created_name)
            fresh["active"] = active
            fresh["ownedOutputs"] = fresh_owned
            _save_unlocked(fresh)
        # From here on the on-disk record is this create's incarnation: the
        # rollback may clear it, but only while it still matches (identity
        # check in `_rollback_create`).
        saved_record = dict(active)

        # A missing pychromecast / bad port fails within this short window.
        time.sleep(CREATE_HEALTH_DELAY)
        if not pid_alive(pid):
            tail = _tail_since(STREAM_LOG, log_offset)
            raise SessionError(
                "the cast engine exited immediately" + (f": {tail}" if tail else "")
            )

        _emit({"ok": True, "active": active})
        return 0
    except (SessionError, OSError) as exc:
        # `_save_unlocked` raises raw OSError (disk full, unwritable state dir),
        # so state-write failures must unwind the same side effects.
        if pid:
            stop_process(pid, timeout=3.0)
        if created_name:
            try:
                remove_output(created_name)
            except SessionError:
                pass
        try:
            _rollback_create(created_name, saved_record)
        except OSError:
            # Rollback is best effort; surface the original failure below.
            pass
        raise


def cmd_create(args: argparse.Namespace) -> int:
    try:
        return _create(args)
    except (SessionError, OSError) as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1


def cmd_remove(args: argparse.Namespace) -> int:
    state = load()
    active = state.get("active")
    if not isinstance(active, dict) or not active:
        _emit({"ok": True, "active": None, "removed": False})
        return 0

    name = str(active.get("name") or "")
    pid = active.get("pid")
    warnings: list[str] = []
    removed = True

    if pid and not stop_process(pid):
        warnings.append(f"stream pid {pid} did not exit")
        # The engine may still be running: keep the record (pid intact) so the
        # panel and `reconcile` can retry, mirroring how a failed output
        # removal keeps its name in the owned registry below. Never clear the
        # sole pointer to a live engine.
        try:
            active = update_active({"phase": "stopped"}) or active
        except OSError:
            pass  # keep the on-disk record as-is rather than crashing
        payload: dict = {"ok": False, "active": active, "removed": False,
                         "name": name, "error": f"stream pid {pid} did not exit"}
        if warnings:
            payload["warnings"] = warnings
        _emit(payload)
        return 1

    if name:
        try:
            current = _locked_active()
            if isinstance(current, dict) and current and \
                    not _same_active(active, current):
                # Output names are reused: while we stopped the old engine a
                # concurrent create may have installed a new session under
                # this name, and the display is its output now (mirrors the
                # final save below).
                warnings.append(f"{name} was claimed by a newer session")
                removed = False
            else:
                remove_output(name)
        except (SessionError, OSError) as exc:
            warnings.append(str(exc))
            removed = False

    # Keep the name in the owned registry when removal failed so the next
    # reconciliation retries it instead of leaking the output forever.
    try:
        with _state_lock():
            state = load()
            current = state.get("active")
            # Only clear the record we handled: output names are reused, so a
            # concurrent create may have installed a new session under the same
            # name with a different pid. Compare session identity, not the name.
            if not isinstance(current, dict) or not current or \
                    _same_active(active, current):
                state["active"] = None
            state["version"] = STATE_VERSION
            owned = owned_outputs(state)
            if removed:
                owned = [item for item in owned if item != name]
            state["ownedOutputs"] = owned
            _save_unlocked(state)
    except OSError as exc:
        warnings.append(str(exc))
        removed = False
    payload: dict = {"ok": removed, "active": None, "removed": removed, "name": name}
    # Past the early return above the engine itself stopped (that branch keeps
    # the record when it did not). A failed output removal/save must therefore
    # not read as a failed stop: the panel would show the critical stop
    # failure for a cast that did end (regression from 64d1af9). `stopped`
    # lets the QML teardown proceed and warn instead.
    payload["stopped"] = True
    if warnings:
        payload["warnings"] = warnings
    _emit(payload)
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    state = load()
    active = state.get("active")
    alive = False
    output_present = None
    if isinstance(active, dict) and active:
        alive = bool(active.get("pid")) and pid_is_engine(active.get("pid"))
        name = str(active.get("name") or "")
        if name:
            try:
                output_present = name in _monitor_names(list_monitors())
            except SessionError:
                output_present = None
    _emit({
        "ok": True,
        "active": active,
        "alive": alive,
        "outputPresent": output_present,
    })
    return 0


def cmd_reconcile(args: argparse.Namespace) -> int:
    try:
        result = reconcile()
        _emit(result)
        return 0 if result.get("ok", True) else 1
    except SessionError as exc:
        _emit({"ok": False, "error": str(exc), "cleaned": False, "orphans": []})
        return 1
    except OSError as exc:
        _emit({"ok": False, "error": str(exc), "cleaned": False, "orphans": []})
        return 1


def cmd_keep(args: argparse.Namespace) -> int:
    """Keep a virtual output after a receiver/network drop (M6 preference)."""
    active = load().get("active")
    if not isinstance(active, dict) or not active:
        _emit({"ok": True, "active": None, "kept": False})
        return 0
    try:
        mark_stopped("disconnected")
    except OSError as exc:
        # A disk-full/EACCES save must still answer as one JSON line with the
        # command's usual reply shape, not a bare stderr traceback.
        _emit({"ok": False, "error": str(exc), "active": active, "kept": False})
        return 1
    _emit({"ok": True, "active": load().get("active"), "kept": True})
    return 0


# ---------------------------------------------------------------------------
# Live phase stream (M5) and hotplug rearrangement
# ---------------------------------------------------------------------------
TERMINAL_PHASES = {"idle", "error", "stopped", "disconnected"}


def cmd_events(args: argparse.Namespace) -> int:
    """Follow the engine's JSONL log and re-emit its phase events on stdout.

    The QML service keeps this process alive while a cast is active. State is
    driven by the engine's own ``type: phase`` events instead of the panel
    polling the session file. The process exits on a terminal phase, when the
    engine dies, or when the session is torn down.
    """
    interval = max(0.05, float(getattr(args, "interval", 0.25)))
    active = load().get("active")
    if not isinstance(active, dict) or not active:
        _emit({"type": "phase", "phase": "idle", "detail": "no active session"})
        return 0
    raw_offset = active.get("logOffset")
    defaulted_offset = False
    if raw_offset is None:
        # Legacy/corrupted record: start at the current end so an old terminal
        # phase from a previous run is never replayed as this session's state.
        offset = stream_log_offset()
        defaulted_offset = True
    else:
        try:
            offset = int(raw_offset)
        except (TypeError, ValueError):
            offset = stream_log_offset()
            defaulted_offset = True
        else:
            if offset < 0:
                offset = stream_log_offset()
                defaulted_offset = True
    if defaulted_offset:
        try:
            update_active({"logOffset": offset})
        except OSError:
            pass
    pid = active.get("pid")
    buffer = ""
    while True:
        chunk, offset = _read_appended(STREAM_LOG, offset)
        buffer += chunk
        while "\n" in buffer:
            line, buffer = buffer.split("\n", 1)
            line = line.strip()
            if not line:
                continue
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(message, dict) or message.get("type") != "phase":
                continue
            phase = str(message.get("phase") or "")
            if phase == "":
                continue
            _emit(message)
            if phase in TERMINAL_PHASES:
                return 0

        current = load().get("active")
        if not isinstance(current, dict) or not current:
            _emit({"type": "phase", "phase": "idle", "detail": "session ended"})
            return 0
        current_pid = current.get("pid")
        current_phase = str(current.get("phase") or "")
        if not current_pid and current_phase in ("starting", "casting"):
            # The record is written before spawn_stream() returns its pid, so a
            # follower started in that window must not declare the stream dead
            # immediately: wait out a short startup grace before giving up.
            age = _seconds_since(current.get("startedAt"))
            if age is None or age >= EVENTS_STARTUP_GRACE:
                _emit({"type": "phase", "phase": "stopped",
                       "detail": "stream not started"})
                return 0
            time.sleep(interval)
            continue
        if current_phase in TERMINAL_PHASES and not current_pid:
            # A persisted terminal record needs no log line to end the
            # follower: keep() writes "disconnected" with no pid, and leaving
            # the process spinning keeps QML's eventsProc from ever restarting.
            if current_phase == "stopped":
                _emit({"type": "phase", "phase": "idle", "detail": "stopped"})
            else:
                _emit({"type": "phase", "phase": current_phase,
                       "detail": str(current.get("detail") or current_phase)})
            return 0
        if current_pid:
            pid = current_pid
        if pid and not pid_is_engine(pid):
            _emit({"type": "phase", "phase": "stopped", "detail": "stream exited"})
            return 0
        time.sleep(interval)


def rearrange_active() -> dict:
    """Re-place the active virtual output immediately right of the primary.

    Called after a physical hotplug so unplugging a monitor never strands or
    overlaps the virtual output. The virtual output itself is never removed.
    """
    state = load()
    active = state.get("active")
    if not isinstance(active, dict) or not active:
        return {"ok": True, "active": None, "rearranged": False}
    name = str(active.get("name") or "")
    monitors = list_monitors()
    if name not in _monitor_names(monitors):
        return {
            "ok": False,
            "error": f"{name or 'the virtual output'} is not present",
            "active": active,
            "rearranged": False,
        }
    others = [m for m in monitors if str(m.get("name", "")) != name]
    position = position_right_of(primary_monitor(others))
    mode = str(active.get("res") or PREFERRED_MODE)
    try:
        scale = float(active.get("scale") or 1)
    except (TypeError, ValueError):
        scale = 1.0
    apply_arrangement(name, mode, position, scale)
    try:
        updated = update_active({"position": position}) or active
    except OSError as exc:
        return {
            "ok": False,
            "error": f"applied arrangement but failed to persist session state: {exc}",
            "active": active,
            "rearranged": True,
            "position": position,
            "saveFailed": True,
        }
    return {
        "ok": True,
        "active": updated,
        "rearranged": True,
        "position": position,
    }


def cmd_rearrange(args: argparse.Namespace) -> int:
    try:
        result = rearrange_active()
        _emit(result)
        return 0 if result.get("ok", True) else 1
    except SessionError as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1
    except OSError as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1


def _argv_output(argv: list[str]) -> str:
    for index, value in enumerate(argv):
        if value == "--output" and index + 1 < len(argv):
            return argv[index + 1]
        if value.startswith("--output="):
            return value.split("=", 1)[1]
    return ""


def iter_stream_processes() -> list[tuple[int, str]]:
    """Return ``(pid, output)`` for our own ``cast_engine.py stream`` processes."""
    found: list[tuple[int, str]] = []
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return found
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == os.getpid():
            continue
        try:
            raw = (entry / "cmdline").read_bytes()
        except OSError:
            continue
        argv = [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]
        if not argv or not _argv_is_engine(argv):
            continue
        if "stream" not in argv:
            continue
        output = _argv_output(argv)
        if output:
            found.append((pid, output))
    return found


def find_stream_processes(output: str) -> list[int]:
    """Find our ``cast_engine.py stream --output <output>`` processes."""
    return [pid for pid, target in iter_stream_processes() if target == output]


def teardown() -> dict:
    """Idempotently stop every owned stream and remove every owned output (M6).

    This is the manual/plugin-disable path: it does not depend on a live
    session record. Outputs are only removed when they are in our owned
    registry or still targeted by one of our stream processes, so a
    user-created ``HEADLESS-*`` output is never destroyed.
    """
    state = load()
    active = state.get("active")
    names = set(owned_outputs(state))
    stopped: list[int] = []
    stop_failed: list[int] = []
    # Outputs an engine still holds: removing one would strand a live process.
    blocked: set[str] = set()

    if isinstance(active, dict) and active:
        name = str(active.get("name") or "")
        if name:
            names.add(name)
        pid = active.get("pid")
        if pid and pid_is_engine(pid):
            if stop_process(pid):
                stopped.append(int(pid))
            else:
                stop_failed.append(int(pid))
                if name:
                    blocked.add(name)

    for pid, output in iter_stream_processes():
        if not output.startswith(HEADLESS_PREFIX):
            continue
        names.add(output)
        if stop_process(pid):
            stopped.append(pid)
        else:
            stop_failed.append(pid)
            blocked.add(output)

    query_error = ""
    try:
        present = _monitor_names(list_monitors())
    except SessionError as exc:
        # A failed query is not the same as "no outputs are present": keep the
        # whole registry so the next reconciliation/cleanup can retry instead
        # of forgetting every owned output forever.
        present = None
        query_error = str(exc)

    removed: list[str] = []
    warnings: list[str] = []
    if present is not None:
        for name in sorted(names):
            if name not in present or name in blocked:
                continue
            try:
                remove_output(name)
                removed.append(name)
            except SessionError as exc:
                # Silently skipping a failed removal made the teardown look
                # clean while the output leaked: report it (the name stays in
                # `remaining`, so the registry keeps it for the next retry).
                warnings.append(str(exc))
                continue

        # Keep the names whose removal failed so the next reconciliation retries.
        remaining = sorted(name for name in names if name in present and name not in removed)
    else:
        remaining = sorted(names)
    # When the monitor query failed or an engine survived, the active record is
    # the only remaining pointer to that session: keep a reduced copy so
    # reconcile can retry instead of discarding name/pid/device/phase.
    kept_active = None
    if isinstance(active, dict) and active and (query_error or stop_failed):
        kept_active = dict(active)
        kept_active["phase"] = "stopped"
    assessed = set(names)
    removed_names = set(removed)
    try:
        with _state_lock():
            fresh = load()
            fresh_active = fresh.get("active")
            if _same_active(active, fresh_active):
                fresh["active"] = kept_active
            elif kept_active is None:
                # A concurrent create installed a live session: keep it rather
                # than clearing state this teardown never owned.
                kept_active = fresh_active
            elif isinstance(fresh_active, dict) and fresh_active:
                # Keep the fresher pid/device and layer our reduced phase on it.
                merged = dict(fresh_active)
                merged.update(kept_active)
                fresh["active"] = merged
                kept_active = merged
            else:
                fresh["active"] = kept_active
            fresh_owned = owned_outputs(fresh)
            # Drop what we removed and prune names this teardown assessed as
            # gone, but preserve outputs a concurrent writer added meanwhile.
            fresh_owned = [
                name for name in fresh_owned
                if name not in removed_names
                and not (name in assessed and name not in remaining)
            ]
            fresh["ownedOutputs"] = fresh_owned
            _save_unlocked(fresh)
    except OSError as exc:
        # Rollback is best effort; report it alongside the teardown result.
        query_error = query_error or str(exc)
    payload: dict = {
        "ok": not stop_failed,
        "removed": removed,
        "stopped": sorted(set(stopped)),
    }
    if kept_active is not None:
        payload["active"] = kept_active
    if stop_failed:
        payload["error"] = f"stream pid {stop_failed[0]} did not exit"
    if query_error:
        warnings.append(f"could not list monitors: {query_error}")
    for pid in stop_failed:
        warnings.append(f"stream pid {pid} did not exit")
    if warnings:
        payload["warnings"] = warnings
    return payload


def cmd_teardown(args: argparse.Namespace) -> int:
    try:
        _emit(teardown())
        return 0
    except (SessionError, OSError) as exc:
        _emit({"ok": False, "error": str(exc), "removed": [], "stopped": []})
        return 1


def cmd_cleanup(args: argparse.Namespace) -> int:
    """Remove a single reported orphan (guarded to our own header prefix)."""
    name = str(args.name or "")
    if not name.startswith(HEADLESS_PREFIX) or not _NAME_RE.match(name):
        _emit({"ok": False, "error": f"refusing to remove {name!r}"})
        return 1
    try:
        monitors = list_monitors()
    except SessionError as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1
    if name not in _monitor_names(monitors):
        _emit({"ok": True, "removed": False, "name": name})
        return 0
    # Snapshot the record before the slow stop/remove so the final save can
    # tell whether it is still the session this cleanup owns.
    active_before = load().get("active")
    # A lost-state engine may still be casting into this output: stop it
    # before removing the output it holds (every other teardown path does the
    # same). If it refuses to die, keep the output so the retry still has
    # something to target.
    stopped: list[int] = []
    for pid in find_stream_processes(name):
        if stop_process(pid):
            stopped.append(pid)
        else:
            _emit({
                "ok": False,
                "name": name,
                "stopped": sorted(set(stopped)),
                "error": f"stream pid {pid} did not exit",
            })
            return 1
    try:
        remove_output(name)
    except SessionError as exc:
        _emit({"ok": False, "error": str(exc), "name": name})
        return 1
    try:
        with _state_lock():
            state = load()
            current = state.get("active")
            # cleanup owns the output it just removed: drop the record that pointed
            # at it, but never a newer session that reused the name (same identity
            # check as remove/reconcile), nor an active record for another output.
            if (isinstance(current, dict) and current
                    and str(current.get("name") or "") == name
                    and _same_active(active_before, current)):
                state["active"] = None
            state["ownedOutputs"] = [
                item for item in owned_outputs(state) if item != name
            ]
            _save_unlocked(state)
    except OSError as exc:
        # The output is already gone; a failing state save must still answer
        # as one JSON line with the command's usual reply shape.
        _emit({
            "ok": False, "error": str(exc), "name": name, "removed": True,
            "stopped": sorted(set(stopped)),
        })
        return 1
    payload: dict = {"ok": True, "removed": True, "name": name}
    if stopped:
        payload["stopped"] = stopped
    _emit(payload)
    return 0


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------
def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("status", help="print the current session state")
    sub.add_parser("reconcile", help="converge state with Hyprland reality")
    sub.add_parser("rearrange", help="place the active virtual output next to the primary display")
    sub.add_parser("keep", help="keep the virtual output after a receiver/network drop")
    sub.add_parser("teardown", help="idempotently stop every owned stream and remove its output")

    events = sub.add_parser(
        "events", help="follow the active engine's JSONL phase events")
    events.add_argument(
        "--interval", type=float, default=0.25,
        help="poll interval for new log lines (seconds)")

    create = sub.add_parser("create", help="create a virtual monitor and cast it")
    create.add_argument("--device", default="", help="receiver uuid")
    create.add_argument("--host", default="", help="receiver IP (manual / mDNS fallback)")
    create.add_argument("--device-name", default="", help="receiver label for the panel")
    create.add_argument("--name", default="", help="output name (default: next HEADLESS-N)")
    create.add_argument("--res", default=DEFAULT_RES, help="WxH@Hz")
    create.add_argument("--scale", default="1", help="display scale")
    create.add_argument("--position", default="", help="XxY (default: right of primary)")
    create.add_argument("--port", type=int, default=DEFAULT_PORT, help="stream HTTP port")
    create.add_argument("--fps", type=int, default=DEFAULT_FPS)
    create.add_argument("--bitrate", default=DEFAULT_BITRATE, help="encoder bitrate, e.g. 6M")
    create.add_argument("--codec", default=DEFAULT_CODEC,
                        choices=("auto", "hevc", "h264", "vp9", "av1"))

    sub.add_parser("remove", help="tear down the active session (idempotent)")

    cleanup = sub.add_parser("cleanup", help="remove one reported orphaned HEADLESS output")
    cleanup.add_argument("--name", required=True)

    return parser.parse_args()


def main() -> int:
    args = parse_args()
    handlers = {
        "status": cmd_status,
        "create": cmd_create,
        "remove": cmd_remove,
        "reconcile": cmd_reconcile,
        "rearrange": cmd_rearrange,
        "keep": cmd_keep,
        "teardown": cmd_teardown,
        "events": cmd_events,
        "cleanup": cmd_cleanup,
    }
    try:
        return handlers[args.command](args)
    except (SessionError, OSError) as exc:
        # Command handlers usually catch these themselves; a straggler must
        # still answer as one JSON line instead of a stderr traceback.
        _emit({"ok": False, "error": str(exc)})
        return 1
    except Exception as exc:  # noqa: BLE001
        # Catch-all: a disk-full/EACCES or any other unexpected error must
        # still emit one JSON line (cast_engine.main has the same contract) —
        # zero JSON plus a traceback would break every JSONL consumer. Set
        # OMASCREENCAST_DEBUG=1 to additionally get the traceback on stderr.
        if os.environ.get("OMASCREENCAST_DEBUG"):
            traceback.print_exc()
        _emit({"ok": False, "error": f"{type(exc).__name__}: {exc}"})
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
