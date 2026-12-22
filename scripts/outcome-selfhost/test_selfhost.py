#!/usr/bin/env python3
"""Offline unit tests for `scripts/outcome-selfhost/` support modules."""

from __future__ import annotations

import os
import stat
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

SELFHOST_DIR = Path(__file__).resolve().parent
if str(SELFHOST_DIR) not in sys.path:
    sys.path.insert(0, str(SELFHOST_DIR))

import dist_preflight  # noqa: E402
import graph_contract  # noqa: E402
import hermit_check  # noqa: E402
import measure_selfhost  # noqa: E402
import run_unittest_suites as runner  # noqa: E402


class UnittestSuiteRunnerTests(unittest.TestCase):
    def test_isolates_same_named_modules_and_prefixes_identities(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-runner-") as td:
            root = Path(td)
            for suite_name, val in (("suite-a", 1), ("suite-b", 2)):
                sdir = root / "scripts" / suite_name
                sdir.mkdir(parents=True)
                (sdir / "run.py").write_text(f"VALUE = {val}\n", encoding="utf-8")
                (sdir / "test_run.py").write_text(
                    textwrap.dedent(
                        f"""\
                        import unittest
                        import run

                        class SharedTests(unittest.TestCase):
                            def test_value(self):
                                self.assertEqual(run.VALUE, {val})
                        """
                    ),
                    encoding="utf-8",
                )

            proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SELFHOST_DIR / "run_unittest_suites.py"),
                    "--root",
                    str(root),
                    "--suite",
                    "scripts/suite-a",
                    "--suite",
                    "scripts/suite-b",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("test_value (scripts.suite_a.test_run.SharedTests.test_value) ... ok", proc.stderr)
            self.assertIn("test_value (scripts.suite_b.test_run.SharedTests.test_value) ... ok", proc.stderr)
            self.assertIn("Ran 2 tests in ", proc.stderr)
            self.assertIn("\nOK\n", proc.stderr)

    def test_empty_suite_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-empty-") as td:
            root = Path(td)
            (root / "scripts" / "empty").mkdir(parents=True)
            proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SELFHOST_DIR / "run_unittest_suites.py"),
                    "--root",
                    str(root),
                    "--suite",
                    "scripts/empty",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("discovered 0 tests", proc.stderr)

    def test_failing_test_returns_nonzero_with_failure_header(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-fail-") as td:
            root = Path(td)
            sdir = root / "scripts" / "broken"
            sdir.mkdir(parents=True)
            (sdir / "test_bad.py").write_text(
                textwrap.dedent(
                    """\
                    import unittest

                    class BadTests(unittest.TestCase):
                        def test_boom(self):
                            self.assertEqual(1, 2)
                    """
                ),
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SELFHOST_DIR / "run_unittest_suites.py"),
                    "--root",
                    str(root),
                    "--suite",
                    "scripts/broken",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 1, proc.stderr)
            self.assertIn("FAIL: test_boom (scripts.broken.test_bad.BadTests.test_boom)", proc.stderr)
            self.assertIn("FAILED (failures=1)", proc.stderr)

    def test_writable_copy_handles_readonly_cas_inputs(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-ro-") as td:
            root = Path(td)
            sdir = root / "scripts" / "ro"
            sdir.mkdir(parents=True)
            data = sdir / "fixture.txt"
            data.write_text("original\n", encoding="utf-8")
            test_py = sdir / "test_ro.py"
            test_py.write_text(
                textwrap.dedent(
                    """\
                    import unittest
                    from pathlib import Path

                    class WritableTests(unittest.TestCase):
                        def test_can_write_staged_copy(self):
                            p = Path(__file__).resolve().parent / "fixture.txt"
                            p.write_text("mutated\\n", encoding="utf-8")
                            self.assertEqual(p.read_text(encoding="utf-8"), "mutated\\n")
                    """
                ),
                encoding="utf-8",
            )
            data.chmod(0o444)
            test_py.chmod(0o444)
            try:
                proc = subprocess.run(
                    [
                        sys.executable,
                        "-B",
                        str(SELFHOST_DIR / "run_unittest_suites.py"),
                        "--root",
                        str(root),
                        "--writable-copy",
                        "scripts/ro",
                        "--suite",
                        "scripts/ro",
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(data.read_text(encoding="utf-8"), "original\n")
            finally:
                data.chmod(0o644)
                test_py.chmod(0o644)

    def test_stage_workdir_disjoint_home_and_non_colliding_user(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-stage-") as td:
            root = Path(td)
            sdir = root / "scripts" / "envcheck"
            sdir.mkdir(parents=True)
            (sdir / "test_env.py").write_text(
                textwrap.dedent(
                    """\
                    import getpass
                    import unittest
                    from pathlib import Path

                    class EnvTests(unittest.TestCase):
                        def test_home_outside_repo_and_user_not_anneal(self):
                            repo = Path(__file__).resolve().parents[2]
                            home = Path.home().resolve()
                            self.assertFalse(str(home).startswith(str(repo)))
                            self.assertNotEqual(getpass.getuser(), "anneal")
                    """
                ),
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SELFHOST_DIR / "run_unittest_suites.py"),
                    "--root",
                    str(root),
                    "--stage-workdir",
                    "--suite",
                    "scripts/envcheck",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("Ran 1 test in ", proc.stderr)

    def test_linux_sandbox_awk_and_cmp_shims(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-shims-") as td:
            root = Path(td)
            shim_dir = runner.create_dist_shims(root / "shims")
            awk = shim_dir / "awk"
            cmp_bin = shim_dir / "cmp"
            self.assertTrue(os.access(awk, os.X_OK))
            self.assertTrue(os.access(cmp_bin, os.X_OK))

            r1 = subprocess.run(
                [str(awk), "{print tolower($1)}"],
                input="ABCDEF01  anneal.tar.gz\n",
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(r1.stdout.strip(), "abcdef01")

            r2 = subprocess.run(
                [str(awk), "{print tolower($NF)}"],
                input="SHA2-256(anneal.tar.gz)= DEADBEEF\n",
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(r2.stdout.strip(), "deadbeef")

            f1 = root / "a.bin"
            f2 = root / "b.bin"
            f3 = root / "c.bin"
            f1.write_bytes(b"same")
            f2.write_bytes(b"same")
            f3.write_bytes(b"diff")
            self.assertEqual(subprocess.run([str(cmp_bin), "-s", str(f1), str(f2)]).returncode, 0)
            self.assertEqual(subprocess.run([str(cmp_bin), "-s", str(f1), str(f3)]).returncode, 1)

            mv_bin = shim_dir / "mv"
            self.assertTrue(os.access(mv_bin, os.X_OK))
            target_a = root / "rel-a"
            target_b = root / "rel-b"
            target_a.mkdir()
            target_b.mkdir()
            link_cur = root / "current"
            link_tmp = root / "current.tmp"
            link_cur.symlink_to(target_a)
            link_tmp.symlink_to(target_b)
            self.assertEqual(
                subprocess.run([str(mv_bin), "-fh", str(link_tmp), str(link_cur)]).returncode,
                0,
            )
            self.assertEqual(os.readlink(link_cur), str(target_b))


class HelperNegativeControlTests(unittest.TestCase):
    def test_shell_syntax_checker_rejects_broken_shell(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-sh-") as td:
            bad = Path(td) / "bad.sh"
            bad.write_text("#!/bin/sh\nif [ 1 = 1 ]; then\n  echo missing-fi\n", encoding="utf-8")
            proc = dist_preflight.check_shell_syntax(bad)
            self.assertNotEqual(proc.returncode, 0)

    def test_pin_env_parser_rejects_malformed_lines(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-pin-") as td:
            good = Path(td) / "good.env"
            good.write_text('# comment\nKEY="val"\n', encoding="utf-8")
            self.assertEqual(hermit_check.parse_pin_env(good), {"KEY": "val"})

            bad = Path(td) / "bad.env"
            bad.write_text("NOT_A_KEY_VALUE_LINE\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                hermit_check.parse_pin_env(bad)

    def test_stub_binaries_are_executable(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-stubs-") as td:
            a, w = dist_preflight.make_stub_binaries(Path(td) / "bins", "0.1.0")
            self.assertTrue(stat.S_IMODE(a.stat().st_mode) & 0o111)
            self.assertTrue(stat.S_IMODE(w.stat().st_mode) & 0o111)

    def test_graph_contract_rejects_native_wrappers_and_nondeterministic_tests(self) -> None:
        with tempfile.TemporaryDirectory(prefix="selfhost-contract-") as td:
            root = Path(td)
            (root / "BUILD").write_text(
                'command_test(name = "ok", srcs = ["a.py"], cmd = "true", deterministic = True)\n'
                'command_test(name = "bad", srcs = ["a.py", "a.py"], cmd = "true")\n',
                encoding="utf-8",
            )
            (root / "anneal.toml").write_text(
                '[[verify.native]]\nname = "ci"\ncmd = "echo bad"\n'
                '[[verify.required]]\ntarget = "//:missing"\nkind = "test"\nmin_cases = 0\n',
                encoding="utf-8",
            )
            errors = graph_contract.validate_selfhost_contract(root)
            joined = "\n".join(errors)
            self.assertIn("[[verify.native]]", joined)
            self.assertIn("//:missing", joined)
            self.assertIn("deterministic = True", joined)
            self.assertIn("duplicate srcs", joined)

    def test_evidence_sanitizer_redacts_repo_home_tmp_and_nix_hashes(self) -> None:
        fake_repo = Path("/tmp/fake-repo-root")
        sample = {
            "msg": f"{fake_repo}/BUILD at /nix/store/0123456789abcdefghijklmnopqrstuv-python3/bin/python3",
            "tmp": "/private/var/folders/ab/cd/T/foo",
        }
        cleaned = measure_selfhost.sanitize_obj(sample, fake_repo)
        self.assertNotIn(str(fake_repo), cleaned["msg"])
        self.assertIn("<repo>/BUILD", cleaned["msg"])
        self.assertIn("/nix/store/<hash>-python3", cleaned["msg"])
        self.assertEqual(cleaned["tmp"], "<tmp>")


if __name__ == "__main__":
    unittest.main(verbosity=2)
