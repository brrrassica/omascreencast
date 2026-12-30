#!/usr/bin/env python3
"""Shared atomic file-write helper for the omascreencast scripts.

Session state lives in a world-readable (0755) XDG state directory, so writing
through a predictable ``<name>.json.tmp`` path would let a local attacker
pre-plant a symlink there and clobber its target with attacker-influenced
JSON. Every state write must go through this helper instead: the temporary
file is created with ``tempfile.mkstemp`` in the target's own directory
(unguessable name, exclusive creation) and moved into place with
``os.replace``, which never follows a symlink at the destination.
"""

from __future__ import annotations

import os
import tempfile
from pathlib import Path


def secure_dir(path: Path) -> None:
    """Create ``path`` as a directory private to this user (0700).

    State, logs and locks live here. A 0755 directory lets another local
    user list it and read every file the process created without a mode,
    so create it explicitly and tighten a pre-existing one.
    """
    path.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(path, 0o700)
    except OSError:
        # A filesystem that cannot chmod must not break the command; the
        # files written under it are still created 0600 where possible.
        pass


def secure_file(path: Path) -> None:
    """Tighten an existing file to 0600, best-effort."""
    try:
        os.chmod(path, 0o600)
    except OSError:
        pass


def write_text(path: Path, content: str) -> None:
    """Write ``content`` to ``path`` atomically and symlink-safe.

    Permissions: a fresh target keeps mkstemp's 0600. A pre-existing target
    keeps its mode — but when that preserved mode is group/world-readable it
    is tightened to 0600: state written here (session.json, devices.json,
    stream.log) is same-user information, and every reader is the same user
    (the session.py CLI, cast_engine, the QML panel through the CLI and the
    Rust daemon's direct read), so the loose bits only widen exposure.
    The chmod itself is best-effort: on a chmod-hostile filesystem the save
    must not abort where the pre-preservation code succeeded.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        mode = path.stat().st_mode & 0o777
    except OSError:
        mode = None
    if mode is not None and mode & 0o077:
        # A live install can carry session.json 0644; preserving that mode
        # verbatim would keep it world-readable forever.
        mode = 0o600
    handle, tmp_name = tempfile.mkstemp(
        prefix=path.name + ".", suffix=".tmp", dir=str(path.parent)
    )
    tmp = Path(tmp_name)
    try:
        with os.fdopen(handle, "w", encoding="utf-8") as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        if mode is not None:
            try:
                os.chmod(tmp, mode)
            except OSError:
                # mkstemp already yielded 0600; a failing chmod must not
                # turn the whole save into an error.
                pass
        os.replace(tmp, path)
        try:
            dir_fd = os.open(path.parent, os.O_RDONLY)
            try:
                os.fsync(dir_fd)
            finally:
                os.close(dir_fd)
        except OSError:
            pass
    finally:
        if tmp.exists():
            tmp.unlink()
