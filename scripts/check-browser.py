"""Exercise a real browser interaction, a deliberate regression and recovery."""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def verify(anneal, root, expected):
    result = subprocess.run(
        [anneal, "--store-dir", "local", "--require-enforced",
         "verify", "--full", "--json"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=False,
    )
    data = json.loads(result.stdout)
    matches = [action for action in data.get("actions", [])
               if action["action"] == "browser_test //:basket"]
    if (result.returncode != int(not expected)
            or data.get("ok") is not expected
            or len(matches) != 1
            or matches[0]["code"] != ("ok" if expected else "test_failed")
            or matches[0]["cache"] != "none"
            or matches[0]["cases"] != {"failed": int(not expected), "total": 1, "skipped": 0}):
        raise SystemExit(f"Unexpected browser result (exit {result.returncode})\n{result.stdout}")
    print(f"Basket interaction produced expected result {matches[0]['code']}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("anneal", type=Path)
    anneal = parser.parse_args().anneal.resolve(strict=True)
    example = Path(__file__).resolve().parents[1] / "examples/browser"
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for name in ("BUILD.anneal", "anneal.toml", "basket.cjs", "index.html"):
            shutil.copyfile(example / name, root / name)
        page = root / "index.html"
        original = page.read_text()
        if original.count("count++;") != 1:
            raise SystemExit("Cannot find the basket increment to mutate")
        verify(anneal, root, True)
        page.write_text(original.replace("count++;", "count += 2;"))
        verify(anneal, root, False)
        page.write_text(original)
        verify(anneal, root, True)


if __name__ == "__main__":
    main()
