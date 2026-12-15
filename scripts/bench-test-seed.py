"""Compare Cargo test target, dependency or compiler reuse."""

import argparse
import json
import os
import runpy
import subprocess
import sys
import tempfile
import time
from pathlib import Path

bench = runpy.run_path(str(Path(__file__).with_name("bench-agents.py")))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--incremental",
        action="store_true",
        help="compare Rust source edits and case changes with incremental_tests off/on",
    )
    mode.add_argument(
        "--edits",
        action="store_true",
        help="macOS: alternate source edits after priming the private vendor tree",
    )
    parser.add_argument(
        "--recover", action="store_true",
        help="with --incremental, introduce a syntax error before each measured fix",
    )
    args = parser.parse_args()
    if args.recover and not args.incremental:
        parser.error("--recover requires --incremental")
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    if args.incremental and not args.binary.resolve().with_name("anneal-rustc-wrapper").is_file():
        parser.error("--incremental requires a matching sibling anneal-rustc-wrapper")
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
        os.environ["XDG_CONFIG_HOME"] = str(tmp / "config")
        os.environ["ANNEAL_STORE_DIR"] = str(tmp / "store")
        bench["prepare"](tmp, ["alpha"], False)
        tree = tmp / "alpha"
        selection = ["test", "//:ws[test:unit:report]", "--json"]
        if args.incremental:
            # Keep vendor policy fixed. Change only Rust source, then switch
            # libtest cases on exactly the same revision.
            source = tree / "src/lib.rs"
            original = source.read_text()

        local = tree / ".anneal" / "config.toml"
        local.parent.mkdir(exist_ok=True)

        def configure(enabled):
            warm = sys.platform == "darwin" if args.incremental else enabled
            local.write_text(
                f"[cargo]\nwarm_tests={str(warm).lower()}\n"
                f"incremental_tests={str(args.incremental and enabled).lower()}\n"
            )

        if args.edits or args.incremental:
            for enabled in (False, True):
                configure(enabled)
                run(tree, *cli, *selection)
        for i in range(args.rounds):
            for seeded in [False, True] if i % 2 == 0 else [True, False]:
                configure(seeded)
                cases = [None]
                if args.incremental:
                    if args.recover:
                        source.write_text(original + f"\nfn broken_{i}( {{\n")
                        broken = subprocess.run(
                            [*cli, *selection, "--case", "current"],
                            cwd=tree, text=True, capture_output=True, timeout=600,
                        )
                        if broken.returncode != 1 or not any(
                            a["cache"] == "none" and a.get("test_exit")
                            and "unclosed delimiter" in a.get("message", "")
                            for a in json.loads(broken.stdout)["actions"]
                        ):
                            raise RuntimeError(broken.stdout[-2000:] + broken.stderr[-500:])
                    source.write_text(
                        original
                        + f'\nfn edited() -> usize {{ {i} }}\n'
                        + f'#[test] fn changed() {{ assert_eq!(edited(), {i}); current(); }}\n'
                    )
                    cases = ["changed", "current"]
                else:
                    revision = i if args.edits else 2 * i + int(seeded)
                    bench["edit"](tree, revision + 100)
                    if not args.edits:
                        run(tree, *cli, "build", "//:ws")
                for case in cases:
                    extra = ["--case", case] if case else []
                    start = time.monotonic()
                    result = json.loads(run(tree, *cli, *selection, *extra))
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
                                **({"case": case} if case else {}),
                                **({"after_error": case == "changed"} if args.recover else {}),
                                seconds=round(elapsed, 3),
                                **result["rustc"],
                            )
                        ),
                        flush=True,
                    )


if __name__ == "__main__":
    main()
