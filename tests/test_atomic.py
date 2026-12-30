"""Unit tests for the shared atomic state writer.

The helper must never widen a pre-existing state file's exposure and must
never turn a chmod-hostile filesystem into a failed save.

Run with:  python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"


def _load(name: str = "_atomic"):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


class WriteTextModeTest(unittest.TestCase):
    """Pre-existing loose modes must be tightened, never preserved verbatim."""

    def setUp(self):
        self.atomic = _load()
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.path = Path(self._tmp.name) / "session.json"

    def test_world_readable_state_file_is_tightened_to_0600(self):
        # A live install can carry session.json 0644: preserving the old mode
        # would keep it world-readable forever.
        self.path.write_text("{}", encoding="utf-8")
        self.path.chmod(0o644)
        self.atomic.write_text(self.path, '{"version": 1}')
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.path.read_text(encoding="utf-8"), '{"version": 1}')

    def test_group_readable_state_file_is_tightened_too(self):
        self.path.write_text("{}", encoding="utf-8")
        self.path.chmod(0o640)
        self.atomic.write_text(self.path, '{"version": 1}')
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)

    def test_already_private_mode_is_kept(self):
        self.path.write_text("{}", encoding="utf-8")
        self.path.chmod(0o600)
        self.atomic.write_text(self.path, '{"version": 1}')
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)

    def test_failing_chmod_does_not_fail_the_save(self):
        # On a chmod-hostile filesystem the save must still land: mkstemp
        # already yields 0600, so the chmod is best-effort.
        self.path.write_text("{}", encoding="utf-8")
        self.path.chmod(0o644)
        with mock.patch.object(self.atomic.os, "chmod",
                               side_effect=OSError(1, "read-only filesystem")):
            self.atomic.write_text(self.path, '{"version": 1}')
        self.assertEqual(self.path.read_text(encoding="utf-8"), '{"version": 1}')
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)

    def test_fresh_file_is_private_without_a_chmod(self):
        self.atomic.write_text(self.path, '{"version": 1}')
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)

    def test_secure_dir_creates_and_tightens(self):
        target = self.path.parent / "state"
        self.atomic.secure_dir(target)
        self.assertEqual(target.stat().st_mode & 0o777, 0o700)
        target.chmod(0o755)
        self.atomic.secure_dir(target)
        self.assertEqual(target.stat().st_mode & 0o777, 0o700)

    def test_secure_file_tightens_and_never_raises(self):
        self.path.write_text("{}", encoding="utf-8")
        self.path.chmod(0o644)
        self.atomic.secure_file(self.path)
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)
        with mock.patch.object(self.atomic.os, "chmod", side_effect=OSError):
            self.atomic.secure_file(self.path)


if __name__ == "__main__":
    unittest.main()
