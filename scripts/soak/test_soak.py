"""Offline stdlib tests for the soak harness helpers (no anneal binary needed)."""

from __future__ import annotations

import fcntl
import hashlib
import importlib.util
import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

_SPEC = importlib.util.spec_from_file_location("soak", Path(__file__).with_name("soak.py"))
soak = importlib.util.module_from_spec(_SPEC)
sys.modules["soak"] = soak
_SPEC.loader.exec_module(soak)


class ConfigTests(unittest.TestCase):
    def test_profiles_resolve_within_hard_cap(self):
        for mode in soak.PROFILES:
            cfg = soak.resolve_config(mode, {})
            self.assertLessEqual(cfg["scratch_cap"], soak.HARD_SCRATCH_CAP)

    def test_scratch_cap_above_one_gib_is_rejected(self):
        with self.assertRaises(ValueError):
            soak.resolve_config("smoke", {"scratch_cap": soak.GIB + 1})
        with self.assertRaises(ValueError):
            soak.resolve_config("smoke", {"scratch_cap": 0})

    def test_overrides_apply_and_none_is_ignored(self):
        cfg = soak.resolve_config("smoke", {"cycles": 9, "gc_budget": None})
        self.assertEqual(cfg["cycles"], 9)
        self.assertEqual(cfg["gc_budget"], soak.PROFILES["smoke"]["gc_budget"])

    def test_payload_must_fit_cap(self):
        with self.assertRaises(ValueError):
            soak.resolve_config("smoke", {"payload_kib": 1 << 20, "scratch_cap": soak.MIB})

    def test_parse_size(self):
        self.assertEqual(soak.parse_size("512"), 512)
        self.assertEqual(soak.parse_size("2M"), 2 * soak.MIB)
        self.assertEqual(soak.parse_size("1GiB"), soak.GIB)
        self.assertEqual(soak.parse_size("64KiB"), 64 * soak.KIB)


class DeterminismTests(unittest.TestCase):
    def test_inputs_depend_only_on_seed_and_cycle(self):
        a = soak.cycle_inputs(7, 3, 4)
        self.assertEqual(a, soak.cycle_inputs(7, 3, 4))
        self.assertNotEqual(a["token"], soak.cycle_inputs(8, 3, 4)["token"])
        self.assertNotEqual(a["token"], soak.cycle_inputs(7, 4, 4)["token"])
        self.assertEqual(len(a["blob"]), 4 * soak.KIB)
        self.assertIn(a["signal"], {"SIGTERM", "SIGKILL"})

    def test_expected_gen_matches_tr_upper(self):
        inp = soak.cycle_inputs(1, 0, 1)
        proc = subprocess.run(["tr", "a-z", "A-Z"], input=(inp["token"] + "\n" + inp["blob"]).encode(),
                              capture_output=True, check=True)
        self.assertEqual(proc.stdout, soak.expected_gen(inp["token"], inp["blob"]))
        self.assertEqual(soak.sha256_hex(b"x"), hashlib.sha256(b"x").hexdigest())


class ParseTests(unittest.TestCase):
    def test_parse_gc(self):
        out = "cache gc: removed 4 action(s), 0 snapshot(s), 1 warm tree(s), 7 blob(s) (11.9 KiB freed)"
        self.assertEqual(soak.parse_gc(out), {"actions": 4, "snapshots": 0, "warm_trees": 1, "blobs": 7})
        self.assertIsNone(soak.parse_gc("nothing"))

    def test_expected_codes(self):
        self.assertEqual(soak.expected_codes("SIGKILL"), {-9})
        self.assertIn(130, soak.expected_codes("SIGTERM"))

    def test_sanitize_replaces_root_home_and_binary(self):
        home = os.path.expanduser("~")
        data = {"a": ["/r/x/store", f"{home}/bin"], "b": "/opt/anneal failed", "n": 3}
        out = soak.sanitize(data, "/r/x", {"/opt/anneal": "<anneal>"})
        self.assertEqual(out["a"][0], "<root>/store")
        self.assertEqual(out["a"][1], "~/bin")
        self.assertEqual(out["b"], "<anneal> failed")
        self.assertEqual(out["n"], 3)


class FilesystemTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def test_scan_debris_counts_claims_locks_temps_and_sandboxes(self):
        store = self.root / "store"
        (store / "claims").mkdir(parents=True)
        (store / "objects").mkdir()
        (store / "claims" / "idle").write_text("")
        held = store / "claims" / "held"
        held.write_text("")
        (store / "objects" / "x.tmp").write_text("")
        ws = self.root / "ws"
        (ws / ".anneal/local/sandboxes/s-1-a").mkdir(parents=True)
        # flock is per open file description; a child process holds it.
        child = subprocess.Popen([sys.executable, "-c",
                                  "import fcntl,sys,time;f=open(sys.argv[1]);"
                                  "fcntl.flock(f,fcntl.LOCK_EX);print('x',flush=True);time.sleep(30)",
                                  str(held)], stdout=subprocess.PIPE, text=True)
        try:
            child.stdout.readline()
            d = soak.scan_debris(store, [ws])
        finally:
            child.kill()
            child.wait()
        self.assertEqual(d["claim_files"], 2)
        self.assertEqual(d["locked_claims"], 1)
        self.assertEqual(d["temp_entries"], 1)
        self.assertEqual(d["sandboxes"], 1)
        self.assertEqual(soak.scan_debris(store, [ws])["locked_claims"], 0)

    def test_logical_bytes_counts_only_cache_dirs(self):
        (self.root / "objects").mkdir()
        (self.root / "objects" / "a").write_bytes(b"x" * 100)
        (self.root / "claims").mkdir()
        (self.root / "claims" / "c").write_bytes(b"x" * 50)
        self.assertEqual(soak.logical_bytes(self.root), 100)

    def test_remove_refuses_paths_outside_root(self):
        s = soak.Soak.__new__(soak.Soak)
        s.root = self.root / "soakroot"
        s.root.mkdir()
        s.live_ws = []
        outside = self.root / "other"
        outside.mkdir()
        with self.assertRaises(soak.SoakFailure):
            s.remove(outside)
        with self.assertRaises(soak.SoakFailure):
            s.remove(s.root)
        self.assertTrue(outside.exists())
        inside = s.root / "ws" / "a"
        inside.mkdir(parents=True)
        s.remove(inside)
        self.assertFalse(inside.exists())

    def test_group_alive_tracks_own_session(self):
        proc = subprocess.Popen(["sleep", "30"], start_new_session=True)
        try:
            self.assertTrue(soak.group_alive(proc.pid))
        finally:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
        self.assertFalse(soak.group_alive(proc.pid))


if __name__ == "__main__":
    unittest.main()
