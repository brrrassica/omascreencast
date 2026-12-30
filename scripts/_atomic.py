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


def write_text(path: Path, content: str) -> None:
    """Write ``content`` to ``path`` atomically and symlink-safe.

    Permissions follow the ``display_config._atomic_write`` pattern: an
    existing target keeps its mode, a fresh one keeps mkstemp's 0600.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        mode = path.stat().st_mode & 0o777
    except OSError:
        mode = None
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
            os.chmod(tmp, mode)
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
