"""Unit tests for the differential integrity harness (`scripts/differential/`)."""

from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

THIS_DIR = Path(__file__).resolve().parent
if str(THIS_DIR.parent) not in sys.path:
    sys.path.insert(0, str(THIS_DIR.parent))

from differential import model, runner  # noqa: E402


class SplitMix64Tests(unittest.TestCase):
    def test_deterministic_and_matches_golden_vector(self) -> None:
        a = model.SplitMix64(101)
        b = model.SplitMix64(101)
        seq_a = [a.next_u64() for _ in range(16)]
        seq_b = [b.next_u64() for _ in range(16)]
        self.assertEqual(seq_a, seq_b)
        self.assertEqual(seq_a[0], 0xD1024A5FAD64D717)

    def test_distinct_seeds_produce_distinct_streams(self) -> None:
        a = [model.SplitMix64(101).next_u64() for _ in range(4)]
        b = [model.SplitMix64(202).next_u64() for _ in range(4)]
        self.assertNotEqual(a, b)


class PlannerTests(unittest.TestCase):
    def test_plan_sequence_reproducible_and_roundtrips_json(self) -> None:
        p1 = model.plan_sequence(101, 16, ensure_ci_coverage=True)
        p2 = model.plan_sequence(101, 16, ensure_ci_coverage=True)
        d1 = [s.to_dict() for s in p1]
        d2 = [s.to_dict() for s in p2]
        self.assertEqual(d1, d2)

        roundtripped = [model.PlannedStep.from_dict(d) for d in d1]
        self.assertEqual([s.to_dict() for s in roundtripped], d1)

    def test_ci_coverage_includes_every_required_fault_class(self) -> None:
        plan = model.plan_sequence(101, 15, ensure_ci_coverage=True)
        ops = {s.op_kind for s in plan}
        self.assertEqual(plan[0].op_kind, "initial")
        for req in model.CI_REQUIRED_OPS:
            self.assertIn(req, ops)

    def test_expected_digests_match_rendered_outputs(self) -> None:
        st = model.WorkspaceState(
            core_val="0042",
            extra_val="e007",
            asset_val="a009",
            app_val="p011",
            readme_val="r001",
            flaky_in="f001",
        )
        files = st.render_files()
        self.assertIn("lib/BUILD", files)
        self.assertIn("lib/extra.txt", files)
        self.assertIn("assets/BUILD", files)
        self.assertIn("app/BUILD", files)
        self.assertEqual(
            st.expected_bundle_bytes(),
            b"app=p011\ncore=0042\nextra=e007\nasset=a009\ntree-const=v1\n",
        )


class StoreHelperTests(unittest.TestCase):
    def test_apply_state_preserves_dot_anneal_and_prunes_deleted_files(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            marker = root / ".anneal" / "store" / "keep"
            marker.parent.mkdir(parents=True)
            marker.write_text("keep")

            s1 = model.WorkspaceState(
                core_val="0001",
                extra_val="e001",
                asset_val="a001",
                app_val="p001",
                readme_val="r001",
                flaky_in="f001",
                mtimes={"lib/core.txt": model.BACKDATED_MTIME},
            )
            runner.apply_state(root, s1)
            self.assertTrue((root / "lib/extra.txt").is_file())
            self.assertEqual(int((root / "lib/core.txt").stat().st_mtime), model.BACKDATED_MTIME)

            s2 = model.WorkspaceState(
                core_val="0001",
                extra_val=None,
                asset_val="a001",
                app_val="p001",
                readme_val="r001",
                flaky_in="f001",
            )
            runner.apply_state(root, s2)
            self.assertFalse((root / "lib/extra.txt").exists())
            self.assertTrue(marker.is_file())

    def test_corrupt_blob_modes_and_tree_manifest_discovery(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            store = Path(td)
            p = runner.blob_path(store, "ab" + "0" * 62)
            p.parent.mkdir(parents=True)
            orig = b"hello world\n"
            p.write_bytes(orig)

            self.assertTrue(runner.corrupt_blob_file(p, "flip_byte"))
            flipped = p.read_bytes()
            self.assertEqual(len(flipped), len(orig))
            self.assertNotEqual(flipped, orig)

            p.write_bytes(orig)
            self.assertTrue(runner.corrupt_blob_file(p, "truncate"))
            self.assertLess(len(p.read_bytes()), len(orig))

            p.write_bytes(orig)
            self.assertTrue(runner.corrupt_blob_file(p, "overwrite"))
            self.assertNotEqual(p.read_bytes(), orig)

            mf = runner.blob_path(store, "cd" + "1" * 62)
            mf.parent.mkdir(parents=True)
            mf.write_bytes(b"anneal-tree-v1\n1\nf\tdist/b.txt\t0\n")
            manifests = runner.find_tree_manifest_blobs(store)
            self.assertEqual(manifests, [mf])

    def test_repro_bundle_roundtrip_and_replay_command(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "repro.json"
            plan = model.plan_sequence(42, 3)
            cmd = runner.format_replay_command(
                Path("/tmp/anneal"),
                42,
                3,
                ensure_ci_coverage=True,
                enable_remote=False,
                repro_path=path,
            )
            self.assertIn("--mode replay", cmd)
            self.assertIn("--repro", cmd)
            bundle = model.ReproBundle(
                schema_version=1,
                seed=42,
                steps_planned=3,
                failed_step=2,
                op_kind=plan[2].op_kind,
                regime="local_incremental",
                failure_kind="oracle_divergence",
                message="mismatch",
                replay_command=cmd,
                steps=[s.to_dict() for s in plan],
                expected={"bundle_sha256": "aaa"},
                actual={"bundle_sha256": "bbb"},
            )
            bundle.write(path)
            loaded = model.ReproBundle.load(path)
            self.assertEqual(loaded, bundle)

    def test_validate_only_cli_exits_zero(self) -> None:
        rc = runner.main(["--validate-only"])
        self.assertEqual(rc, runner.EXIT_OK)

    def test_missing_binary_exits_infra(self) -> None:
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("ANNEAL_BIN", None)
            rc = runner.main(["--anneal", "/nonexistent/path/to/anneal-missing-bin"])
            self.assertEqual(rc, runner.EXIT_INFRA)

    def test_corrupt_action_entry_skips_quarantine_and_locks(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            store = Path(td)
            active = store / "actions" / "aa" / ("1" * 62)
            quarantined = store / "actions" / "quarantine" / "aa" / ("2" * 62)
            lockf = store / "actions" / "locks" / "aa"
            for p, data in ((active, b"exit 0\n"), (quarantined, b"q"), (lockf, b"")):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(data)

            count = runner.corrupt_action_entries(store, "empty")
            self.assertEqual(count, 1)
            self.assertEqual(active.read_bytes(), b"")
            self.assertEqual(quarantined.read_bytes(), b"q")
            self.assertEqual(lockf.read_bytes(), b"")


if __name__ == "__main__":
    unittest.main()
