#!/usr/bin/env python3
"""omascreencast Google TV remote (Android TV Remote protocol v2).

The same protocol the Google TV mobile app speaks: protobuf over TLS, with a
one-time device pairing. This drives the keys the Cast protocol cannot reach —
the D-pad, Back, Home and Power — while ``cast_engine.py remote`` covers
volume and media keys through the Cast receiver for every discovered device,
plain Chromecasts included.

Emits one JSON object per line (JSONL) on stdout so the QML side can stream
structured results, mirroring ``cast_engine.py``.

Pairing shows a code on the TV screen and the same process must complete the
pairing, so ``pair`` prints ``pairing_started`` and then reads the code from
stdin (one line). The QML service keeps the process alive and writes the code
via its stdin handle.

Requires the optional ``androidtvremote2`` package (checked by
``bootstrap.py doctor`` under ``remoteOk`` and installable with
``bootstrap.py provision``).

Per-device client identities live under
``~/.local/state/omascreencast/remote/<host>/`` (XDG state), so a paired TV
stays paired across daemon restarts.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import re
import sys
from pathlib import Path

# Friendly names used by the panel and CLI, mapped to the protocol's
# RemoteKeyCode enum (TvKeys.txt).
KEYMAP = {
    "up": "DPAD_UP",
    "down": "DPAD_DOWN",
    "left": "DPAD_LEFT",
    "right": "DPAD_RIGHT",
    "ok": "DPAD_CENTER",
    "back": "BACK",
    "home": "HOME",
    "power": "POWER",
    "volume-up": "VOLUME_UP",
    "volume-down": "VOLUME_DOWN",
    "mute": "MUTE",
    "channel-up": "CHANNEL_UP",
    "channel-down": "CHANNEL_DOWN",
    "play": "MEDIA_PLAY_PAUSE",
    "stop": "MEDIA_STOP",
    "next": "MEDIA_NEXT",
    "previous": "MEDIA_PREVIOUS",
}

# How many times `pair` re-prompts for a code after a wrong entry, and how
# long it waits for a code line on stdin (the TV keeps its prompt up too).
PAIRING_ATTEMPTS = 3
PAIRING_CODE_TIMEOUT_SECONDS = 120.0

CLIENT_NAME = "omascreencast"


def emit(event: dict) -> None:
    """Print one JSONL event for the QML side."""
    print(json.dumps(event), flush=True)


def state_dir() -> Path:
    """Resolve the state dir lazily so tests can redirect XDG_STATE_HOME."""
    base = os.environ.get("XDG_STATE_HOME", Path.home() / ".local" / "state")
    return Path(base) / "omascreencast"


def resolve_key(name: str) -> str | None:
    """Map a friendly key name to the protocol key, or None when unknown."""
    return KEYMAP.get(str(name or "").strip().lower())


def cert_paths(host: str) -> tuple[Path, Path]:
    """Per-host client identity files (cert + key PEM)."""
    safe = re.sub(r"[^A-Za-z0-9._-]", "_", str(host or "").strip()) or "default"
    directory = state_dir() / "remote" / safe
    return directory / "cert.pem", directory / "key.pem"


def _load_protocol():
    """Import androidtvremote2, with a doctor-style hint when absent."""
    try:
        import androidtvremote2  # noqa: PLC0415
    except ImportError:
        return None
    return androidtvremote2


def _tighten_key_permissions(certfile: Path, keyfile: Path) -> None:
    """Best-effort hardening of the key-material directory and files.

    The state dir is 0755, so the per-host key directory is chmod 0700
    explicitly, and an existing key file that is group/other readable is
    tightened to 0600. Failures are ignored: an unwritable/chmod-hostile
    filesystem must not break pairing, the files were likely created with
    sane modes anyway.
    """
    try:
        os.chmod(certfile.parent, 0o700)
    except OSError:
        pass
    for path in (keyfile, certfile):
        try:
            if path.stat().st_mode & 0o077:
                os.chmod(path, 0o600)
        except OSError:
            pass


def _make_remote(protocol, host: str):
    certfile, keyfile = cert_paths(host)
    certfile.parent.mkdir(parents=True, exist_ok=True)
    _tighten_key_permissions(certfile, keyfile)
    return protocol.AndroidTVRemote(
        client_name=CLIENT_NAME, certfile=str(certfile), keyfile=str(keyfile), host=host
    )


async def _pair_flow(protocol, remote, read_code) -> int:
    """Drive one pairing exchange: prompt, collect the code, confirm.

    Retries on a wrong code (the TV keeps its prompt up) and re-prompts when
    the TV drops the pairing session mid-flight.
    """
    # Pairing negotiates over TLS with our client certificate, so it must
    # exist before the first connection; androidtvremote2 does not create it
    # for us and would crash with a raw traceback on a fresh install.
    generate_cert = getattr(remote, "async_generate_cert_if_missing", None)
    if generate_cert is not None:
        try:
            await generate_cert()
        except OSError as exc:
            emit({"type": "error", "reason": "unreachable",
                  "detail": f"cannot create client certificate for "
                            f"{remote.host}: {exc}"})
            return 1
    try:
        name, _ = await remote.async_get_name_and_mac()
    except Exception:  # noqa: BLE001 - display name is best-effort
        name = ""
    emit({"type": "pairing_started", "host": remote.host, "name": name})
    cannot_connect = getattr(protocol, "CannotConnect", ())
    for attempt in range(PAIRING_ATTEMPTS):
        try:
            await remote.async_start_pairing()
        except (*cannot_connect, OSError) as exc:
            emit({"type": "error", "reason": "unreachable",
                  "detail": f"cannot start pairing with {remote.host}: {exc}"})
            return 1
        try:
            code = await asyncio.wait_for(
                read_code(), timeout=PAIRING_CODE_TIMEOUT_SECONDS)
        except asyncio.TimeoutError:
            emit({"type": "error", "reason": "timeout",
                  "detail": f"no pairing code within "
                            f"{PAIRING_CODE_TIMEOUT_SECONDS:g}s; run pair again"})
            return 1
        if code is None:
            emit({"type": "error", "reason": "timeout",
                  "detail": "no pairing code entered; run pair again"})
            return 1
        try:
            await remote.async_finish_pairing(code.strip())
        except protocol.InvalidAuth:
            emit({"type": "pairing_code_rejected",
                  "detail": "wrong code; check the TV screen and try again"})
            continue
        except protocol.ConnectionClosed:
            emit({"type": "pairing_reset",
                  "detail": "TV closed the pairing; starting over"})
            continue
        emit({"type": "pairing_result", "ok": True, "host": remote.host, "name": name})
        return 0
    emit({"type": "error", "reason": "too_many_attempts",
          "detail": "pairing refused too many times; run pair again"})
    return 1


def cmd_pair(args: argparse.Namespace, stdin=None) -> int:
    protocol = _load_protocol()
    if protocol is None:
        emit({"type": "error", "reason": "missing_dependency",
              "detail": "androidtvremote2 is not installed; run omascript "
                        "bootstrap provision or `pip install androidtvremote2`"})
        return 1
    host = str(args.host or "").strip()
    if not host:
        emit({"type": "error", "reason": "missing_host",
              "detail": "pair requires --host"})
        return 1
    try:
        remote = _make_remote(protocol, host)
    except OSError as exc:
        # A pathological state dir (EACCES, ENOSPC, a name colliding with a
        # regular file) must surface as the standard JSON error reply, not a
        # raw traceback on stdout-less stderr.
        emit({"type": "error", "reason": "setup_failed",
              "detail": f"cannot prepare the remote key material for {host}: {exc}"})
        return 1

    async def read_code():
        # The code is never a command-line value: argv is world-readable
        # through /proc, and the code is the pairing credential. Internal
        # callers may still set `code`; the CLI always reads stdin.
        code = getattr(args, "code", "")
        if code:
            return str(code)
        loop = asyncio.get_running_loop()
        return await loop.run_in_executor(None, _read_line, stdin)

    def _read_line(stream) -> str | None:
        stream = stream or sys.stdin
        # A plain blocking readline, run in an executor so the pairing
        # connection stays alive while we wait for the panel.
        line = stream.readline()
        if not line:
            return None
        return line.strip() or None

    return asyncio.run(_pair_flow(protocol, remote, read_code))


def cmd_key(args: argparse.Namespace) -> int:
    protocol = _load_protocol()
    if protocol is None:
        emit({"type": "error", "reason": "missing_dependency",
              "detail": "androidtvremote2 is not installed; run bootstrap provision"})
        return 1
    host = str(args.host or "").strip()
    key = resolve_key(args.key)
    if key is None:
        emit({"type": "error", "reason": "unknown_key",
              "detail": f"unknown key {args.key!r}; known keys: " + ", ".join(sorted(KEYMAP))})
        return 1
    certfile, _keyfile = cert_paths(host)
    if not certfile.exists():
        emit({"type": "error", "reason": "not_paired",
              "detail": f"no paired remote for {host}; run pair first"})
        return 2
    try:
        remote = _make_remote(protocol, host)
    except OSError as exc:
        emit({"type": "error", "reason": "setup_failed",
              "detail": f"cannot prepare the remote key material for {host}: {exc}"})
        return 1

    async def flow() -> int:
        try:
            await remote.async_connect()
        except (protocol.InvalidAuth, protocol.ConnectionClosed) as exc:
            emit({"type": "error", "reason": "unpaired",
                  "detail": f"the TV no longer trusts this remote; pair again: {exc}"})
            return 2
        except Exception as exc:  # noqa: BLE001 - surfaced as one error line
            emit({"type": "error", "reason": "unreachable",
                  "detail": f"cannot connect to {host}: {exc}"})
            return 1
        try:
            remote.send_key_command(key)
            # Give the message a moment to flush before dropping the connection.
            await asyncio.sleep(0.1)
        except Exception as exc:  # noqa: BLE001 - surfaced as one error line
            emit({"type": "error", "reason": "send_failed",
                  "detail": f"cannot send {key} to {host}: {exc}"})
            return 1
        finally:
            # The connection must never leak, even when the send fails.
            try:
                remote.disconnect()
            except Exception:  # noqa: BLE001 - best-effort teardown
                pass
        emit({"type": "key_sent", "host": host, "key": key})
        return 0

    return asyncio.run(flow())


def cmd_status(args: argparse.Namespace) -> int:
    host = str(args.host or "").strip()
    certfile, _keyfile = cert_paths(host)
    emit({
        "type": "status",
        "host": host,
        "paired": certfile.exists(),
        "remoteOk": _load_protocol() is not None,
        "keys": sorted(KEYMAP),
    })
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    pair = sub.add_parser("pair", help="pair with an Android/Google TV (code is shown on the TV)")
    pair.add_argument("--host", required=True, help="TV IP address")

    key = sub.add_parser("key", help="send one key: " + ", ".join(sorted(KEYMAP)))
    key.add_argument("--host", required=True, help="TV IP address")
    key.add_argument("key", help="friendly key name (e.g. up, ok, back, home)")

    status = sub.add_parser("status", help="report pairing status for a host")
    status.add_argument("--host", required=True, help="TV IP address")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    handlers = {"pair": cmd_pair, "key": cmd_key, "status": cmd_status}
    return handlers[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
