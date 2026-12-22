"""Exercise the actual uv post-install cleanup against a small RECORD fixture."""

import base64
import contextlib
import csv
import hashlib
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch

DRIVER = Path(__file__).resolve().parents[2] / "crates/anneal-rules/src/python_workspace.py"


class VenvRecordTest(unittest.TestCase):
    def test_relocated_scripts_and_removed_uv_metadata(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.chdir(tmp):
            root = Path.cwd()
            venv = root / ".venv"
            (venv / "bin").mkdir(parents=True)
            (venv / "bin/python").touch()
            with patch.object(sys, "argv", [str(DRIVER), "unused", "check", "stamp"]):
                driver = runpy.run_path(str(DRIVER))
            info = venv / "lib/python3/site-packages/demo.dist-info"
            info.mkdir(parents=True)
            entry = venv / "bin/demo"
            entry.write_bytes(driver["RELOC_UV_HEADER"] + b"print(1)\n")
            (info / "uv_cache.json").write_text("volatile")
            direct = info / "direct_url.json"
            direct.write_text(root.as_uri() + "/project/package.whl")
            record = info / "RECORD"
            record.write_text(
                "demo.dist-info/uv_cache.json,sha256=old,8\n"
                "demo.dist-info/direct_url.json,sha256=old,8\n"
                "../../../bin/demo,sha256=old,8\n"
                '"other,file",sha256=keep,99\n'
                "demo.dist-info/RECORD,,\n"
            )
            driver["normalize_venv"](venv, root / "project")
            self.assertFalse((info / "uv_cache.json").exists())
            with record.open(newline="") as src:
                rows = {path: (digest, size) for path, digest, size in csv.reader(src)}
            self.assertNotIn("demo.dist-info/uv_cache.json", rows)
            self.assertEqual(rows["other,file"], ("sha256=keep", "99"))
            self.assertEqual(rows["demo.dist-info/RECORD"], ("", ""))
            for path in [entry, direct]:
                data = path.read_bytes()
                digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
                key = "../../../bin/demo" if path == entry else "demo.dist-info/direct_url.json"
                self.assertEqual(rows[key], ("sha256=" + digest.decode(), str(len(data))))
            self.assertEqual(direct.read_text(), "file:///anneal-sandbox/package.whl")
