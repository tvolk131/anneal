"""Run from the repo root with nix develop .#size --command python3 scripts/production-size.py."""
import json
import subprocess
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory

import tree_sitter_rust
from tree_sitter import Language, Parser

RUST = Parser(Language(tree_sitter_rust.language()))


def test_ranges(scope):
    """Drop whole test items, including their attributes. Keep cfg(any(test, platform))."""
    start = None
    test_only = False
    for node in scope.named_children:
        if node.type in ("line_comment", "block_comment"):
            continue
        if node.type == "attribute_item":
            if start is None:
                start = node.start_byte
            attr = b"".join(node.text.split())
            test_only |= attr in (b"#[cfg(test)]", b"#[test]") or attr.startswith(b"#[cfg(all(test,")
            continue
        if test_only:
            yield start, node.end_byte
        elif node.type in ("mod_item", "impl_item", "trait_item"):
            body = node.child_by_field_name("body")
            if body:
                yield from test_ranges(body)
        start = None
        test_only = False


def production(path):
    data = path.read_bytes()
    if path.suffix != ".rs":
        return data
    # External test modules live alongside the production sources.
    if path.as_posix() in {
        "crates/anneal-exec/src/process/diagnosis/tests.rs",
        "crates/anneal-cas/src/integrity_tests.rs",
    }:
        return b""
    root = RUST.parse(data).root_node
    # The grammar can recover from newer syntax inside functions (e.g.
    # unsafe extern blocks). Verify the actual test boundaries below.
    for start, end in reversed(list(test_ranges(root))):
        data = data[:start] + data[end:]
    if any(line.strip().startswith((b"#[test]", b"#[cfg(test)]", b"#[cfg(all(test,"))
           for line in data.splitlines()):
        raise ValueError(f"Unclassified test item in {path}")
    return data


def measure():
    with TemporaryDirectory() as tmp:
        sources = set()
        for src in Path("crates").glob("anneal-*/src"):
            if src.parent.name == "anneal-bench":
                continue
            for path in src.rglob("*"):
                if path.suffix not in (".rs", ".py", ".cjs", ".js"):
                    continue
                sources.add(path)
                dest = Path(tmp) / path
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(production(path))
        data = subprocess.check_output(["tokei", "-o", "json", "crates"], cwd=tmp)
    counts = Counter()
    for language, stats in json.loads(data).items():
        if language != "Total":
            for report in stats["reports"]:
                source = Path(report["name"])
                sources.remove(source)
                counts[source.parts[1]] += report["stats"]["code"]
    if sources or not counts:
        raise ValueError(f"Incomplete production size report. Uncounted files: {sorted(sources)}")
    return counts


if __name__ == "__main__":
    counts = measure()
    print("### Anneal production code\n")
    print("| Crate | Code lines |\n| --- | ---: |")
    for name, count in counts.most_common():
        print(f"| {name} | {count:,} |")
    print(f"| **Total** | **{sum(counts.values()):,}** |")
    print("\nIncludes the compiler wrapper and embedded Python and JavaScript. "
          "Excludes test-only items, benchmarks, vendored code, optional stdlib, comments and blanks.")
