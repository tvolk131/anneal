"""Compare selected Cargo tests in clean and seeded Linux sandboxes."""

import argparse
import json
import os
import runpy
import tempfile
import time
from pathlib import Path

bench = runpy.run_path(str(Path(__file__).with_name("bench-agents.py")))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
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
        for i in range(args.rounds):
            for seeded in [False, True] if i % 2 == 0 else [True, False]:
                # Distinct revisions force execution. Both arms have a prior build.
                bench["edit"](tree, 2 * i + int(seeded) + 100)
                (tree / "BUILD").write_text(
                    f'cargo_workspace(name="ws", warm_tests={seeded})\n'
                )
                run(tree, *cli, "build", "//:ws")
                start = time.monotonic()
                result = json.loads(
                    run(tree, *cli, "test", "//:ws[test:unit:report]", "--json")
                )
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
