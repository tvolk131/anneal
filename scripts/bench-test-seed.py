"""Compare selected Cargo tests with warm_tests off and on."""

import argparse
import json
import os
import runpy
import sys
import tempfile
import time
from pathlib import Path

bench = runpy.run_path(str(Path(__file__).with_name("bench-agents.py")))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument(
        "--edits",
        action="store_true",
        help="macOS: alternate source edits after priming the private vendor tree",
    )
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    if args.edits and sys.platform != "darwin":
        parser.error("--edits measures macOS vendor reuse")
    for key in list(os.environ):
        if key.startswith(("ANNEAL_", "GIT_")) and key != "ANNEAL_TOOLCHAIN_MANIFEST":
            del os.environ[key]
    cli = [args.binary.resolve(), "--exec-mode", "incremental"]
    if not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        cli.append("--host-toolchains")
    run = bench["run"]
    os.environ.pop("CARGO_TARGET_DIR", None)
    os.environ.update(RUSTC_WRAPPER="", GIT_CONFIG_GLOBAL=os.devnull)
    with tempfile.TemporaryDirectory() as scratch:
        tmp = Path(scratch)
        os.environ["ANNEAL_STORE_DIR"] = str(tmp / "store")
        bench["prepare"](tmp, ["alpha"], False)
        tree = tmp / "alpha"
        selection = ["test", "//:ws[test:unit:report]", "--json"]
        if args.edits:
            # Prime both compiler-cache namespaces and the private package tree.
            # The measured rounds must execute the selected test on every edit.
            for seeded in (False, True):
                (tree / "BUILD").write_text(
                    f'cargo_workspace(name="ws", warm_tests={seeded})\n'
                )
                run(tree, *cli, *selection)
        for i in range(args.rounds):
            for seeded in [False, True] if i % 2 == 0 else [True, False]:
                # Use identical inputs within a macOS pair. The vendor policy
                # partitions test keys. Linux also needs a fresh target seed.
                revision = i if args.edits else 2 * i + int(seeded)
                bench["edit"](tree, revision + 100)
                (tree / "BUILD").write_text(
                    f'cargo_workspace(name="ws", warm_tests={seeded})\n'
                )
                if not args.edits:
                    run(tree, *cli, "build", "//:ws")
                start = time.monotonic()
                result = json.loads(run(tree, *cli, *selection))
                elapsed = time.monotonic() - start
                if not result["ok"] or not any(
                    a["test_exit"] == 0 and a["cache"] == "none"
                    for a in result["actions"]
                ):
                    raise RuntimeError(result)
                print(
                    json.dumps(
                        dict(
                            round=i,
                            seeded=seeded,
                            seconds=round(elapsed, 3),
                            **result["rustc"],
                        )
                    ),
                    flush=True,
                )


if __name__ == "__main__":
    main()
