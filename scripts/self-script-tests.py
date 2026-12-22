#!/usr/bin/env python3
"""Run Anneal's Python script unit tests inside a sealed Anneal sandbox.

Two sandbox-specific constraints apply when running `scripts/test_*.py` inside
an Anneal action:

1. Anneal stages source inputs read-only (0444). Tests such as
   `test_accept_workspaces.py` copy a fixture directory with `shutil.copytree`
   and mutate the copy; staging a writable copy into `$TMPDIR` preserves
   read-only CAS inputs while giving tests normal working-tree permissions.
2. On macOS, Seatbelt forbids executing setuid `/bin/ps`, and non-setuid `ps`
   lacks the entitlement required to read process `rss`. Only
   `test_bench_edit_agents.DescendantRssTests.test_process_rows_live_smoke`
   requires live `ps -axo pid=,ppid=,rss=` on macOS; it is explicitly excluded
   on Darwin (never silently skipped) and remains covered on Linux (`/proc`)
   and by the unfiltered `unittest discover` run in CI.
"""

from __future__ import annotations

import os
import shutil
import stat
import sys
import tempfile
import unittest
from pathlib import Path

DARWIN_SEATBELT_EXCLUDED = {
    "test_bench_edit_agents.DescendantRssTests.test_process_rows_live_smoke",
}


def copy_writable_tree(src: Path, dst: Path) -> None:
    for root, dirs, files in os.walk(src):
        rel = Path(root).relative_to(src)
        target_dir = dst / rel
        target_dir.mkdir(parents=True, exist_ok=True)
        for name in files:
            s = Path(root) / name
            d = target_dir / name
            shutil.copyfile(s, d)
            mode = stat.S_IMODE(s.stat().st_mode)
            d.chmod(mode | stat.S_IWUSR)


def filter_suite(
    suite: unittest.TestSuite,
    excluded: set[str],
    matched: set[str],
) -> unittest.TestSuite:
    kept = unittest.TestSuite()
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            kept.addTest(filter_suite(item, excluded, matched))
        else:
            test_id = item.id()
            if test_id in excluded:
                matched.add(test_id)
            else:
                kept.addTest(item)
    return kept


def main() -> int:
    sandbox_root = Path(__file__).resolve().parents[1]
    with tempfile.TemporaryDirectory(prefix="anneal-script-tests-") as td:
        work_root = Path(td)
        copy_writable_tree(sandbox_root / "scripts", work_root / "scripts")
        copy_writable_tree(
            sandbox_root / "docs" / "benchmarks", work_root / "docs" / "benchmarks"
        )

        scripts_dir = work_root / "scripts"
        sys.path.insert(0, str(scripts_dir))
        loader = unittest.TestLoader()
        discovered = loader.discover(start_dir=str(scripts_dir), pattern="test_*.py")

        excluded = DARWIN_SEATBELT_EXCLUDED if sys.platform == "darwin" else set()
        matched: set[str] = set()
        suite = filter_suite(discovered, excluded, matched)
        missing = excluded - matched
        if missing:
            print(
                f"self-script-tests: stale Darwin exclusion(s): {sorted(missing)}",
                file=sys.stderr,
            )
            return 2
        if matched:
            print(
                "self-script-tests: excluding macOS Seatbelt-blocked /bin/ps smoke test(s) "
                f"(covered in CI/Linux): {', '.join(sorted(matched))}",
                file=sys.stderr,
            )

        result = unittest.TextTestRunner(verbosity=1).run(suite)
        return 0 if result.wasSuccessful() and result.testsRun > 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
