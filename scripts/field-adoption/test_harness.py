#!/usr/bin/env python3
"""Offline unit tests for the field adoption harness (no network, no builds)."""

from __future__ import annotations

import hashlib
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest

import run_field_study as rfs

SCRIPT_DIR = Path(__file__).resolve().parent
CORPUS_PATH = SCRIPT_DIR / "corpus.json"


class FieldAdoptionHarnessTests(unittest.TestCase):
    def test_pinned_corpus_schema_and_hashes(self) -> None:
        self.assertTrue(CORPUS_PATH.is_file(), f"missing {CORPUS_PATH}")
        data = json.loads(CORPUS_PATH.read_text(encoding="utf-8"))
        self.assertEqual(data["schema_version"], 1)
        repos = data["repos"]
        self.assertGreaterEqual(len(repos), 50)
        self.assertLessEqual(len(repos), 100)
        self.assertEqual(data["count"], len(repos))

        seen_ids: set[str] = set()
        seen_repos: set[str] = set()
        for entry in repos:
            self.assertNotIn(entry["id"], seen_ids)
            seen_ids.add(entry["id"])
            self.assertNotIn(entry["repo"], seen_repos)
            seen_repos.add(entry["repo"])
            self.assertEqual(len(entry["commit"]), 40)
            self.assertTrue(all(c in "0123456789abcdef" for c in entry["commit"]))
            self.assertEqual(len(entry["archive_sha256"]), 64)
            self.assertTrue(all(c in "0123456789abcdef" for c in entry["archive_sha256"]))
            self.assertTrue(entry["url"].startswith("https://codeload.github.com/"))
            self.assertGreater(entry["archive_bytes"], 0)
            self.assertLessEqual(entry["archive_bytes"], rfs.MAX_ARCHIVE_BYTES)

    def test_safe_extract_rejects_traversal_and_accepts_clean_archive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            # Unsafe archive with parent traversal must be rejected.
            bad_tar = tmp_path / "bad.tar.gz"
            with tarfile.open(bad_tar, "w:gz") as tf:
                info = tarfile.TarInfo("repo/../escape.txt")
                payload = b"nope"
                info.size = len(payload)
                tf.addfile(info, io.BytesIO(payload))
            with self.assertRaises(ValueError):
                rfs.safe_extract(bad_tar, tmp_path / "out_bad")

            # Clean single-root archive extracts cleanly.
            good_tar = tmp_path / "good.tar.gz"
            with tarfile.open(good_tar, "w:gz") as tf:
                info = tarfile.TarInfo("demo-abc123/README.md")
                payload = b"# Demo\n"
                info.size = len(payload)
                tf.addfile(info, io.BytesIO(payload))
            extracted = rfs.safe_extract(good_tar, tmp_path / "out_good")
            self.assertEqual(extracted.name, "demo-abc123")
            self.assertEqual((extracted / "README.md").read_text(encoding="utf-8"), "# Demo\n")

    def test_blocker_classifier_distinguishes_lockfile_and_watch_gaps(self) -> None:
        self.assertEqual(
            rfs.classify_blocker("`.` has package.json without a lockfile (`pnpm-lock.yaml`)"),
            "node_missing_lockfile",
        )
        self.assertEqual(
            rfs.classify_blocker("package.json in `.` could not be scaffolded automatically"),
            "node_unlocked_silent_skip",
        )
        self.assertEqual(
            rfs.classify_blocker("package.json requests pnpm@12.29.0 but supplies pnpm@11.1.2"),
            "node_pnpm_version_mismatch",
        )
        self.assertEqual(
            rfs.classify_blocker("bare `vitest` defaults to watch mode; use `vitest run`"),
            "node_watch_mode_script_skipped",
        )
        self.assertEqual(
            rfs.classify_blocker("uv.lock package `evdev` uses unsupported `registry` source (no SHA-256 pinned binary wheels)"),
            "python_uv_sdist_no_wheel",
        )

    def test_sanitize_text_strips_local_paths(self) -> None:
        repo = Path("/tmp/fake/scratch/work/demo")
        scratch = Path("/tmp/fake/scratch")
        cleaned = rfs.sanitize_text(f"error in {repo}/BUILD", repo, scratch)
        self.assertNotIn("/tmp/fake", cleaned)
        self.assertIn("<repo>/BUILD", cleaned)


if __name__ == "__main__":
    unittest.main()
