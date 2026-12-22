"""Offline checks for the APFS harness. No host volumes are mounted here."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run


class VolumeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.volume = run.Volume(Path(tmp.name), 16)
        self.volume.mount.mkdir()
        self.volume.image.touch()

    def test_changed_volume_is_refused(self):
        self.volume.device = self.volume.mount.stat().st_dev + 1
        with self.assertRaisesRegex(SystemExit, "volume changed"):
            self.volume.free()

    def test_failed_detach_preserves_mount_and_image(self):
        sentinel = self.volume.mount / "keep"
        sentinel.write_bytes(b"safe")
        with patch.object(run, "sh", return_value=subprocess.CompletedProcess([], 1)), \
                patch.object(run.time, "sleep"), self.assertRaisesRegex(SystemExit, "detach"):
            self.volume.__exit__(None, None, None)
        self.assertEqual(sentinel.read_bytes(), b"safe")
        self.assertTrue(self.volume.image.exists())

    def test_ballast_is_bounded_even_if_free_space_never_falls(self):
        harness = run.Harness(None, self.volume, self.volume.mount.parent)
        self.volume.free = Mock(return_value=20 * run.MIB)
        with patch.object(run.os, "urandom", return_value=b"x") as random, \
                self.assertRaisesRegex(SystemExit, "exceed"):
            harness.ballast_to(0)
        self.assertEqual(sum(call.args[0] for call in random.call_args_list), 16 * run.MIB)
