"""Offline tests for the outcome-fidelity oracle (no network, no Anneal)."""

import io
import os
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run  # noqa: E402


def tarball(path: Path, members: list) -> None:
    with tarfile.open(path, "w:gz") as tar:
        for name, kind, payload, mode in members:
            info = tarfile.TarInfo(f"repo-abc/{name}")
            info.mode = mode
            if kind == "dir":
                info.type = tarfile.DIRTYPE
                tar.addfile(info)
            elif kind == "link":
                info.type = tarfile.SYMTYPE
                info.linkname = payload
                tar.addfile(info)
            else:
                data = payload.encode()
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))


class OracleTest(unittest.TestCase):
    def test_link_risk_matches_physical_resolution(self):
        index = {
            "fixtures/pm": ("file", "x", True),
            "fixtures/pmlink": ("link", "./pm"),
            "fixtures/other-dir/pm": ("link", "../pm"),
            "fixtures/another-dir/pm": ("link", "../other-dir/pm"),
            "d/e/up": ("link", "../.."),
            "trick": ("link", "d/e/up/.."),
            "abs": ("link", "/etc/hosts"),
            "esc": ("link", "../x"),
            "loop_a": ("link", "loop_b"),
            "loop_b": ("link", "loop_a"),
        }
        for ok in ("fixtures/pmlink", "fixtures/other-dir/pm", "fixtures/another-dir/pm", "d/e/up"):
            self.assertIsNone(run.link_risk(index, ok, index[ok][1]), ok)
        self.assertEqual(run.link_risk(index, "trick", "d/e/up/.."), "escapes")
        self.assertEqual(run.link_risk(index, "abs", "/etc/hosts"), "absolute")
        self.assertEqual(run.link_risk(index, "esc", "../x"), "escapes")
        self.assertEqual(run.link_risk(index, "loop_a", "loop_b"), "loop")

    def test_archive_index_and_compare_report_modes_links_and_unsafe(self):
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "a.tar.gz"
            tarball(
                archive,
                [
                    ("ci", "dir", None, 0o755),
                    ("ci/run.sh", "file", "#!/bin/sh\n", 0o755),
                    ("README", "file", "hi", 0o644),
                    ("LICENSE-ALT", "link", "README", 0o777),
                    ("hosts", "link", "/etc/hosts", 0o777),
                ],
            )
            expected = run.archive_index(archive)
            self.assertEqual(expected["ci/run.sh"][2], True)
            self.assertEqual(expected["LICENSE-ALT"], ("link", "README"))

            checkout = Path(tmp) / "checkout"
            (checkout / "ci").mkdir(parents=True)
            (checkout / "ci/run.sh").write_text("#!/bin/sh\n")
            (checkout / "README").write_text("hi")
            os.chmod(checkout / "ci/run.sh", 0o444)  # mode lost
            result = run.compare(expected, run.checkout_index(checkout))
            self.assertFalse(result["exact"])
            self.assertEqual(result["files_bytes_match"], 2)
            self.assertEqual((result["exec_expected"], result["exec_match"]), (1, 0))
            self.assertEqual(result["mode_mismatch"], ["ci/run.sh"])
            self.assertEqual((result["links_contained"], result["links_exact"]), (1, 0))
            self.assertEqual(result["links_unsafe"], {"hosts": "absolute"})

            os.chmod(checkout / "ci/run.sh", 0o555)
            os.symlink("README", checkout / "LICENSE-ALT")
            self.assertTrue(run.compare(expected, run.checkout_index(checkout))["exact"])
            os.symlink("/etc/hosts", checkout / "hosts")
            result = run.compare(expected, run.checkout_index(checkout))
            self.assertEqual(result["unsafe_present"], ["hosts"])
            self.assertFalse(result["exact"])

    def test_archive_index_rejects_traversal(self):
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "a.tar.gz"
            tarball(archive, [("../evil", "file", "x", 0o644)])
            with self.assertRaises(run.FidelityError):
                run.archive_index(archive)

    def test_node_counts_parses_node_test_summary(self):
        out = "ℹ tests 14\nℹ pass 12\nℹ fail 2\n"
        self.assertEqual(run.node_counts(out), {"tests": 14, "pass": 12, "fail": 2})


if __name__ == "__main__":
    unittest.main()
