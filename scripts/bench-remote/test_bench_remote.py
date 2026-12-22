#!/usr/bin/env python3
"""Offline stdlib tests for bench_remote.py (no anneal build, no network)."""

from __future__ import annotations

import hashlib
import json
import os
import stat
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bench_remote as br  # noqa: E402

# A fake `anneal` that speaks just enough of the CLI: `cache serve` prints a
# loopback URL without binding, builds report all actions executed, and
# `outputs`/`--out` return bytes; FAKE_CORRUPT=1 makes the bundle wrong.
FAKE = textwrap.dedent(
    """\
    #!/usr/bin/env python3
    import hashlib, json, os, sys, time
    a = sys.argv[1:]
    if a[:2] == ["cache", "serve"]:
        print("anneal cache server listening on http://127.0.0.1:40404 (dir: x)", flush=True)
        while True:
            time.sleep(1)
    sys.path.insert(0, os.environ["BENCH_DIR"])
    import bench_remote as br
    n = sum(1 for l in open("BUILD") if l.startswith('genrule(name="gen_'))
    files = {p: open(p, "rb").read() for p in ["common.txt"] + [f"d/data_{i}.txt" for i in range(n)]}
    exp = {"art_%d.bin" % i: files["common.txt"] + files[f"d/data_{i}.txt"] for i in range(n)}
    bundle = bytearray()
    for i in range(n):
        for rel, src in (("a.txt", files["common.txt"]), ("sub/b.txt", files[f"d/data_{i}.txt"]), ("sub/c.txt", files["common.txt"])):
            bundle += f"== tree_{i}/{rel}\\n".encode() + src
    if os.environ.get("FAKE_CORRUPT") == "1":
        bundle += b"!"
    if a[0] == "outputs":
        t = a[1]
        if t == "//:bundle":
            outs = [{"kind": "file", "path": "bundle.txt", "digest": hashlib.sha256(bundle).hexdigest(), "bytes": len(bundle)}]
        else:
            i = int(t.split("_")[-1])
            d = exp[f"art_{i}.bin"]
            outs = [{"kind": "file", "path": f"art_{i}.bin", "digest": hashlib.sha256(d).hexdigest(), "bytes": len(d)},
                    {"kind": "tree", "path": f"tree_{i}", "digest": hashlib.sha256(b"t" + d).hexdigest(), "bytes": None}]
        digest = outs[0]["digest"]
        directory = ".anneal/store/objects/" + digest[:2]
        os.makedirs(directory, exist_ok=True)
        with open(directory + "/" + digest[2:], "wb") as f:
            f.write(bundle if t == "//:bundle" else d)
        print(json.dumps({"ok": True, "outputs": outs}))
        sys.exit(0)
    if "--out" in a:
        open(a[a.index("--out") + 1], "wb").write(bytes(bundle))
        sys.exit(0)
    if a[0] == "reproducibility":
        print(json.dumps({"ok": False}))
        sys.exit(1)
    state = ".fake-built-" + hashlib.sha256(open("d/data_0.txt", "rb").read()).hexdigest()[:8]
    total = n + 1
    if os.path.exists(state):
        summary = {"executed": 0, "local_hits": total, "remote_hits": 0, "skipped": 0}
    elif any(f.startswith(".fake-built-") for f in os.listdir(".")):
        summary = {"executed": 2, "local_hits": total - 2, "remote_hits": 0, "skipped": 0}
    else:
        summary = {"executed": total, "local_hits": 0, "remote_hits": 0, "skipped": 0}
    open(state, "w").close()
    remote = None
    if "--remote-cache" in a:
        bad = os.environ.get("ANNEAL_REMOTE_CACHE_TOKEN", "").startswith("wrong-")
        remote = {"misses": 0 if bad else summary["executed"], "errors": total if bad else 0,
                  "uploads": 0, "bytes_downloaded": 0, "bytes_uploaded": 0, "downloads": 0,
                  "blob_downloads": 0, "blob_uploads": 0, "evidence_uploads": 0, "validations_imported": 0}
    print(json.dumps({"ok": True, "summary": summary, "remote": remote, "actions": []}))
    """
)


class PureTests(unittest.TestCase):
    def test_payload_deterministic_and_sized(self):
        self.assertEqual(br.payload("x", 1000), br.payload("x", 1000))
        self.assertEqual(len(br.payload("x", 4097)), 4097)
        self.assertNotEqual(br.payload("x", 64), br.payload("y", 64))

    def test_workspace_has_named_file_and_tree_artifacts_with_repeated_content(self):
        files = br.workspace_files(3, 128, 16)
        build = files["BUILD"].decode()
        for i in range(3):
            self.assertIn(f'outs=["art_{i}.bin"]', build)
            self.assertIn(f'out_dirs=["tree_{i}"]', build)
        self.assertNotIn("$$", build)  # genrule `$$` is not an escape
        exp = br.expected_bytes(files, 3)
        self.assertEqual(exp["bundle.txt"].count(files["common.txt"]), 6)

    def test_edit_changes_only_target_zero(self):
        a, b = br.workspace_files(3, 64, 16, 0), br.workspace_files(3, 64, 16, 1)
        changed = sorted(k for k in a if a[k] != b[k])
        self.assertEqual(changed, ["d/data_0.txt"])

    def test_sanitize_strips_secrets_paths_and_ports(self):
        rep = {"bearer_token": "abc", "msg": "/scratch/x at http://127.0.0.1:5555/v1",
               "nested": [{"verify_key": "k"}], "count": 3}
        out = br.sanitize(rep, "/scratch", "http://127.0.0.1:5555")
        text = json.dumps(out)
        self.assertNotIn("abc", text)
        self.assertNotIn("5555", text)
        self.assertNotIn("/scratch", text)
        self.assertEqual(out["count"], 3)

    def test_derived_requests(self):
        self.assertEqual(br.derived_requests(None), 0)
        self.assertEqual(br.derived_requests({"downloads": 2, "misses": 1, "errors": 1, "blob_downloads": 4}), 8)

    def test_check_records_mismatch(self):
        fails: list[str] = []
        br.check(fails, "x", 1, 1)
        br.check(fails, "y", 1, 2)
        self.assertEqual(len(fails), 1)
        self.assertIn("y", fails[0])


class GateTests(unittest.TestCase):
    def run_fake(self, corrupt: bool) -> tuple[int, dict]:
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "anneal"
            fake.write_text(f"#!{sys.executable}\n" + FAKE.split("\n", 1)[1])
            fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
            os.environ["BENCH_DIR"] = str(Path(br.__file__).parent)
            os.environ["FAKE_CORRUPT"] = "1" if corrupt else "0"
            out = Path(tmp) / "e.json"
            try:
                code = br.main(["--anneal", str(fake), "--smoke", "--expect-promotion", "no",
                                "--scratch", tmp, "--json-out", str(out)])
            finally:
                os.environ.pop("FAKE_CORRUPT", None)
            return code, json.loads(out.read_text())

    def test_clean_run_passes(self):
        code, rep = self.run_fake(False)
        self.assertEqual(code, 0, rep["failures"])
        self.assertTrue(rep["passed"])
        self.assertIn("loopback", rep["transport"])
        self.assertNotIn("40404", json.dumps(rep))

    def test_byte_corruption_exits_nonzero(self):
        code, rep = self.run_fake(True)
        self.assertEqual(code, 1)
        self.assertTrue(any("independent expectation" in f for f in rep["failures"]))

    def test_missing_binary_is_usage_error(self):
        self.assertEqual(br.main(["--anneal", "/nonexistent/anneal", "--smoke"]), 2)


if __name__ == "__main__":
    unittest.main()
