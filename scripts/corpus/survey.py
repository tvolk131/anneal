#!/usr/bin/env python3
"""Survey tier of the Anneal repository corpus: pinned sources and discovery.

The adoption survey (`scripts/field-adoption/corpus.json`) pins 79 public
GitHub repositories by commit and archive SHA-256. This module turns that
manifest into Anneal-native `github_repository` declarations and a tier
catalog under `scripts/fixtures/corpus/survey/`, and checks both stay exact.

`discover` materializes selected repositories through Anneal itself (fixed
output fetch, digest check and sandboxed extraction) into bounded scratch,
then runs only allowlisted static discovery commands on the copy. It never
builds, tests, sets up or verifies a survey repository, so no project code
from these unreviewed repositories runs.

    python3 -B scripts/corpus/survey.py generate          # rewrite fixtures
    python3 -B scripts/corpus/survey.py check             # offline freshness gate
    python3 -B scripts/corpus/survey.py list --category rust
    python3 -B scripts/corpus/survey.py discover --only ripgrep \
        --anneal target/next/before/anneal --scratch-dir target/next/corpus
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable

CORPUS_DIR = Path(__file__).resolve().parent
REPO_ROOT = CORPUS_DIR.parents[1]
if str(CORPUS_DIR) not in sys.path:
    sys.path.insert(0, str(CORPUS_DIR))

import run as corpus_run  # noqa: E402

MANIFEST = REPO_ROOT / "scripts" / "field-adoption" / "corpus.json"
SURVEY_DIR = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "survey"
SURVEY_CATALOG = SURVEY_DIR / "catalog.toml"
SURVEY_BUILD = SURVEY_DIR / "sources" / "BUILD.anneal"
SURVEY_TOML = SURVEY_DIR / "sources" / "anneal.toml"
# Reviewed executable cohorts whose pins the survey must not shadow.
EXECUTABLE_SOURCES = (
    ("core", corpus_run.DEFAULT_SOURCES_BUILD),
    ("wave", corpus_run.WAVE_SOURCES_BUILD),
)

TARGET_PREFIX = "survey_"
CATEGORIES = (
    "node-npm-other",
    "node-pnpm",
    "polyglot",
    "python-other",
    "python-uv",
    "rust",
    "unmodeled",
)
# Bounds enforced when the survey was pinned (scripts/field-adoption/pin_corpus.py).
MAX_ARCHIVE_BYTES = 20 * 1024 * 1024
MAX_UNPACKED_BYTES = 120 * 1024 * 1024
MAX_MEMBERS = 25_000

ID_RE = re.compile(r"^[a-z0-9][a-z0-9-]*$")
SLUG_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")

# Static discovery only. Each entry is the complete argv after the global
# options; nothing else is ever passed to the binary for a survey checkout.
DISCOVERY_COMMANDS: dict[str, tuple[str, ...]] = {
    "describe": ("describe", "--json"),
    "init-dry-run": ("init", "--dry-run", "--json"),
    "audit": ("audit", "--json"),
}
MATERIALIZE_ARGV = ("materialize", "//:checkout")
CHECKOUT_DIR = "checkout"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "next" / "corpus"
DEFAULT_MAX_SCRATCH_MIB = 450
DEFAULT_TIMEOUT_S = 300


class SurveyError(ValueError):
    """The survey manifest or its generated fixtures are inconsistent."""


@dataclass(frozen=True)
class SurveyRepo:
    id: str
    repo: str
    category: str
    commit: str
    archive_sha256: str
    archive_bytes: int
    unpacked_bytes: int
    member_count: int
    symlink_count: int

    @property
    def target_name(self) -> str:
        return TARGET_PREFIX + self.id.replace("-", "_")

    @property
    def target(self) -> str:
        return "//:" + self.target_name


# --------------------------------------------------------------------------
# Manifest and generation
# --------------------------------------------------------------------------


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def load_manifest(path: Path = MANIFEST) -> tuple[list[SurveyRepo], str]:
    """Load and strictly validate the survey manifest. Returns repos sorted by id."""
    raw = path.read_bytes()
    data = json.loads(raw)
    if data.get("schema_version") != 1:
        raise SurveyError(f"{path}: unsupported schema_version {data.get('schema_version')!r}")
    rows = data.get("repos")
    if not isinstance(rows, list) or not rows:
        raise SurveyError(f"{path}: missing non-empty `repos`")
    if data.get("count") != len(rows):
        raise SurveyError(f"{path}: count {data.get('count')!r} != {len(rows)} repos")
    if data.get("total_archive_bytes") != sum(r.get("archive_bytes", 0) for r in rows):
        raise SurveyError(f"{path}: total_archive_bytes does not match the repos")

    repos: list[SurveyRepo] = []
    seen_ids: set[str] = set()
    seen_slugs: set[str] = set()
    seen_targets: set[str] = set()
    for row in rows:
        rid = row.get("id")
        where = f"{path}: repo {rid!r}"
        if not isinstance(rid, str) or not ID_RE.match(rid):
            raise SurveyError(f"{where}: invalid id")
        slug = row.get("repo")
        if not isinstance(slug, str) or not SLUG_RE.match(slug) or slug.endswith(".git"):
            raise SurveyError(f"{where}: invalid GitHub slug {slug!r}")
        commit = row.get("commit")
        if not isinstance(commit, str) or not corpus_run.HEX40_RE.match(commit):
            raise SurveyError(f"{where}: commit {commit!r} is not a full 40-hex SHA")
        digest = row.get("archive_sha256")
        if not isinstance(digest, str) or not corpus_run.HEX64_RE.match(digest):
            raise SurveyError(f"{where}: archive_sha256 {digest!r} is not a 64-hex digest")
        if row.get("url") != f"https://codeload.github.com/{slug}/tar.gz/{commit}":
            raise SurveyError(f"{where}: url is not the pinned commit archive")
        if row.get("category") not in CATEGORIES:
            raise SurveyError(f"{where}: unknown category {row.get('category')!r}")
        ints = {}
        for key in ("archive_bytes", "unpacked_bytes", "member_count", "symlink_count"):
            value = row.get(key)
            if not isinstance(value, int) or isinstance(value, bool) or value < 0:
                raise SurveyError(f"{where}: `{key}` must be a non-negative integer")
            ints[key] = value
        if not 0 < ints["archive_bytes"] <= MAX_ARCHIVE_BYTES:
            raise SurveyError(f"{where}: archive_bytes outside the pinned bound")
        if not 0 < ints["unpacked_bytes"] <= MAX_UNPACKED_BYTES:
            raise SurveyError(f"{where}: unpacked_bytes outside the pinned bound")
        if not 0 < ints["member_count"] <= MAX_MEMBERS:
            raise SurveyError(f"{where}: member_count outside the pinned bound")
        repo = SurveyRepo(
            id=rid, repo=slug, category=row["category"], commit=commit,
            archive_sha256=digest, **ints,
        )
        if rid in seen_ids:
            raise SurveyError(f"{where}: duplicate id")
        if slug.lower() in seen_slugs:
            raise SurveyError(f"{where}: duplicate repository {slug}")
        if repo.target_name in seen_targets:
            raise SurveyError(f"{where}: target name {repo.target_name} collides")
        seen_ids.add(rid)
        seen_slugs.add(slug.lower())
        seen_targets.add(repo.target_name)
        repos.append(repo)
    repos.sort(key=lambda r: r.id)
    return repos, sha256_bytes(raw)


def executable_pins(
    sources: Iterable[tuple[str, Path]] = EXECUTABLE_SOURCES,
) -> list[tuple[str, corpus_run.SourcePin]]:
    out: list[tuple[str, corpus_run.SourcePin]] = []
    for tier, build in sources:
        for pin in corpus_run.parse_source_pins(build).values():
            out.append((tier, pin))
    return out


def compute_overlaps(
    repos: list[SurveyRepo], pins: list[tuple[str, corpus_run.SourcePin]]
) -> dict[str, list[dict[str, str]]]:
    """Map survey id -> reviewed executable pins of the same upstream repository."""
    by_slug: dict[str, list[tuple[str, corpus_run.SourcePin]]] = {}
    for tier, pin in pins:
        by_slug.setdefault(pin.repo.lower(), []).append((tier, pin))
    overlaps: dict[str, list[dict[str, str]]] = {}
    for repo in repos:
        rows = []
        for tier, pin in sorted(by_slug.get(repo.repo.lower(), []), key=lambda tp: (tp[0], tp[1].name)):
            if pin.rev == repo.commit:
                if pin.sha256 != repo.archive_sha256:
                    raise SurveyError(
                        f"{repo.id}: same commit as {tier} //:{pin.name} but a different archive digest"
                    )
                relation = "same_revision"
            else:
                relation = "distinct_revision"
            rows.append({
                "tier": tier,
                "target": "//:" + pin.name,
                "rev": pin.rev,
                "relation": relation,
            })
        if rows:
            overlaps[repo.id] = rows
    return overlaps


def render_build(repos: list[SurveyRepo], manifest_sha: str) -> str:
    lines = [
        "# Generated by scripts/corpus/survey.py generate. Do not edit by hand.",
        f"# Source manifest: scripts/field-adoption/corpus.json (sha256 {manifest_sha})",
        "#",
        f"# {len(repos)} public repositories from the adoption survey. Each declaration",
        "# pins the full 40-hex commit and the SHA-256 of GitHub's compressed commit",
        "# archive. The corpus harness only materializes these trees for static",
        "# discovery; it never builds, tests or sets them up.",
    ]
    for repo in repos:
        lines += [
            "",
            "github_repository(",
            f'    name = "{repo.target_name}",',
            f'    repo = "{repo.repo}",',
            f'    rev = "{repo.commit}",',
            f'    sha256 = "{repo.archive_sha256}",',
            ")",
        ]
    return "\n".join(lines) + "\n"


def render_anneal_toml() -> str:
    return (
        "# Workspace for the generated survey github_repository declarations.\n"
        "# Generated by scripts/corpus/survey.py generate. Do not edit by hand.\n"
    )


def _toml_str(value: str) -> str:
    return json.dumps(value)


def render_catalog(
    repos: list[SurveyRepo], manifest_sha: str, overlaps: dict[str, list[dict[str, str]]]
) -> str:
    lines = [
        "# Survey tier of the Anneal repository corpus (generated).",
        "# Regenerate with `python3 -B scripts/corpus/survey.py generate`.",
        "#",
        "# Discovery-only: repositories are materialized from their Anneal pins in",
        "# scratch and inspected with static commands. Their code is never run.",
        "",
        "version = 1",
        'tier = "survey"',
        'execution = "discovery_only"',
        'source_manifest = "scripts/field-adoption/corpus.json"',
        f"source_manifest_sha256 = {_toml_str(manifest_sha)}",
        'sources_build = "scripts/fixtures/corpus/survey/sources/BUILD.anneal"',
        f"count = {len(repos)}",
    ]
    for repo in repos:
        lines += [
            "",
            "[[repositories]]",
            f"id = {_toml_str(repo.id)}",
            f"upstream = {_toml_str(repo.repo)}",
            f"category = {_toml_str(repo.category)}",
            f"target = {_toml_str(repo.target)}",
            f"archive_bytes = {repo.archive_bytes}",
            f"unpacked_bytes = {repo.unpacked_bytes}",
            f"member_count = {repo.member_count}",
            f"symlink_count = {repo.symlink_count}",
        ]
        for row in overlaps.get(repo.id, []):
            lines += [
                "",
                "[[repositories.overlaps]]",
                f"tier = {_toml_str(row['tier'])}",
                f"target = {_toml_str(row['target'])}",
                f"rev = {_toml_str(row['rev'])}",
                f"relation = {_toml_str(row['relation'])}",
            ]
    return "\n".join(lines) + "\n"


def expected_files(
    manifest: Path = MANIFEST,
    sources: Iterable[tuple[str, Path]] = EXECUTABLE_SOURCES,
    survey_dir: Path = SURVEY_DIR,
) -> dict[Path, str]:
    repos, manifest_sha = load_manifest(manifest)
    overlaps = compute_overlaps(repos, executable_pins(sources))
    return {
        survey_dir / "catalog.toml": render_catalog(repos, manifest_sha, overlaps),
        survey_dir / "sources" / "BUILD.anneal": render_build(repos, manifest_sha),
        survey_dir / "sources" / "anneal.toml": render_anneal_toml(),
    }


def generate(**kwargs: Any) -> list[Path]:
    written = []
    for path, text in expected_files(**kwargs).items():
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.is_file() or path.read_text(encoding="utf-8") != text:
            path.write_text(text, encoding="utf-8")
            written.append(path)
    return written


# --------------------------------------------------------------------------
# Validation
# --------------------------------------------------------------------------


def load_survey(
    catalog_path: Path = SURVEY_CATALOG, build_path: Path = SURVEY_BUILD
) -> tuple[dict[str, Any], dict[str, corpus_run.SourcePin]]:
    with catalog_path.open("rb") as fh:
        catalog = tomllib.load(fh)
    pins = corpus_run.parse_source_pins(build_path)
    return catalog, pins


def validate(
    manifest: Path = MANIFEST,
    sources: Iterable[tuple[str, Path]] = EXECUTABLE_SOURCES,
    survey_dir: Path = SURVEY_DIR,
) -> dict[str, Any]:
    """Offline gate: fixtures are byte-exact regenerations and pins match the manifest."""
    sources = tuple(sources)
    expected = expected_files(manifest, sources, survey_dir)
    stale = [
        p for p, text in expected.items()
        if not p.is_file() or p.read_text(encoding="utf-8") != text
    ]
    if stale:
        rels = ", ".join(_rel(p) for p in stale)
        raise SurveyError(
            f"stale survey fixtures ({rels}); run `python3 -B scripts/corpus/survey.py generate`"
        )

    # Independent re-parse with the executable corpus parser, not the generator.
    repos, manifest_sha = load_manifest(manifest)
    catalog, pins = load_survey(survey_dir / "catalog.toml", survey_dir / "sources" / "BUILD.anneal")
    if catalog.get("version") != 1 or catalog.get("tier") != "survey":
        raise SurveyError("survey catalog must declare version = 1 and tier = \"survey\"")
    if catalog.get("execution") != "discovery_only":
        raise SurveyError("survey catalog must stay discovery_only")
    if catalog.get("source_manifest_sha256") != manifest_sha:
        raise SurveyError("survey catalog records a different manifest digest")
    rows = catalog.get("repositories") or []
    if len(rows) != len(repos) or catalog.get("count") != len(repos) or len(pins) != len(repos):
        raise SurveyError("survey catalog, BUILD and manifest disagree on the repository count")
    for repo, row in zip(repos, rows):
        pin = pins.get(repo.target_name)
        if pin is None:
            raise SurveyError(f"{repo.id}: missing {repo.target} in survey BUILD")
        if (pin.repo, pin.rev, pin.sha256) != (repo.repo, repo.commit, repo.archive_sha256):
            raise SurveyError(f"{repo.id}: BUILD pin differs from the manifest")
        if row.get("id") != repo.id or row.get("target") != repo.target:
            raise SurveyError(f"{repo.id}: catalog row out of order or mislabeled")

    executable = executable_pins(sources)
    exec_names = {pin.name for _, pin in executable}
    clash = sorted(exec_names & set(pins))
    if clash:
        raise SurveyError(f"survey target names shadow reviewed pins: {clash}")
    if any(name.startswith(TARGET_PREFIX) for name in exec_names):
        raise SurveyError(f"reviewed pins must not use the reserved `{TARGET_PREFIX}` prefix")
    overlaps = compute_overlaps(repos, executable)
    recorded = {row["id"]: row.get("overlaps", []) for row in rows if row.get("overlaps")}
    if recorded != overlaps:
        raise SurveyError("survey catalog overlaps differ from the reviewed pins")
    return {
        "repositories": len(repos),
        "categories": {c: sum(r.category == c for r in repos) for c in CATEGORIES},
        "manifest_sha256": manifest_sha,
        "build_sha256": corpus_run.sha256_file(survey_dir / "sources" / "BUILD.anneal"),
        "overlaps": overlaps,
    }


def validate_with_anneal(anneal: Path, timeout_s: int = 120) -> dict[str, Any]:
    """Analyze the generated BUILD with Anneal in a scratch copy, without fetching."""
    anneal = anneal.resolve()
    if not anneal.is_file():
        raise SurveyError(f"anneal binary not found at {anneal}")
    with tempfile.TemporaryDirectory(prefix="survey-analysis-") as td:
        ws = Path(td) / "ws"
        shutil.copytree(SURVEY_BUILD.parent, ws, ignore=shutil.ignore_patterns(".anneal"))
        env = child_env(Path(td) / "store", Path(td), Path(td))
        (Path(td) / "tmp").mkdir()
        env["TMPDIR"] = str(Path(td) / "tmp")
        proc = subprocess.run(
            [str(anneal), "--workspace-root", str(ws), "describe", "--json"],
            cwd=ws, env=env, capture_output=True, text=True, timeout=timeout_s,
        )
        if proc.returncode != 0:
            raise SurveyError(f"anneal could not analyze the survey BUILD: {proc.stderr[-800:]}")
        report = json.loads(proc.stdout)
    described = {d.get("target"): d.get("kind") for d in report.get("descriptions") or []}
    repos, _ = load_manifest()
    expected = {r.target for r in repos}
    if set(described) != expected:
        missing = sorted(expected - set(described))
        extra = sorted(set(described) - expected)
        raise SurveyError(f"anneal analysis disagrees: missing {missing}, unexpected {extra}")
    wrong = sorted(t for t, kind in described.items() if kind != "github_repository")
    if wrong:
        raise SurveyError(f"anneal analyzed non-github_repository kinds for {wrong}")
    return {"described_targets": len(described), "labels": sorted(described)}


def _rel(path: Path) -> str:
    try:
        return path.resolve().relative_to(REPO_ROOT.resolve()).as_posix()
    except ValueError:
        return str(path)


# --------------------------------------------------------------------------
# Selection
# --------------------------------------------------------------------------


def smoke_selection(repos: list[SurveyRepo], overlaps: dict[str, Any]) -> list[SurveyRepo]:
    """Deterministic small sample: the smallest archive per category plus every overlap."""
    chosen: dict[str, SurveyRepo] = {}
    for category in CATEGORIES:
        members = [r for r in repos if r.category == category]
        if members:
            best = min(members, key=lambda r: (r.archive_bytes, r.id))
            chosen[best.id] = best
    for repo in repos:
        if repo.id in overlaps:
            chosen[repo.id] = repo
    return sorted(chosen.values(), key=lambda r: r.id)


def parse_shard(value: str | None) -> tuple[int, int] | None:
    if value is None:
        return None
    m = re.fullmatch(r"(\d+)/(\d+)", value)
    if not m or not 1 <= int(m.group(1)) <= int(m.group(2)):
        raise argparse.ArgumentTypeError(f"shard must be K/N with 1 <= K <= N, got {value!r}")
    return int(m.group(1)), int(m.group(2))


def apply_shard(items: list[Any], shard: tuple[int, int] | None) -> list[Any]:
    if shard is None:
        return items
    k, n = shard
    return [item for i, item in enumerate(items) if i % n == k - 1]


def sample_items(items: list[Any], count: int | None, seed: int, key) -> list[Any]:
    if count is None:
        return items
    ranked = sorted(items, key=lambda it: sha256_bytes(f"{seed}:{key(it)}".encode()))
    keep = {key(it) for it in ranked[:count]}
    return [it for it in items if key(it) in keep]


def select(
    repos: list[SurveyRepo],
    overlaps: dict[str, Any],
    *,
    selection: str = "all",
    only: Iterable[str] | None = None,
    categories: Iterable[str] | None = None,
    max_archive_mib: float | None = None,
    sample: int | None = None,
    seed: int = 0,
    shard: tuple[int, int] | None = None,
) -> list[SurveyRepo]:
    if selection == "smoke":
        items = smoke_selection(repos, overlaps)
    elif selection == "all":
        items = list(repos)
    else:
        raise SurveyError(f"unknown survey selection {selection!r}")
    if only:
        wanted = set(only)
        unknown = wanted - {r.id for r in repos}
        if unknown:
            raise SurveyError(f"unknown survey id(s): {sorted(unknown)}")
        items = [r for r in items if r.id in wanted]
    if categories:
        cats = set(categories)
        unknown = cats - set(CATEGORIES)
        if unknown:
            raise SurveyError(f"unknown survey categor(ies): {sorted(unknown)}")
        items = [r for r in items if r.category in cats]
    if max_archive_mib is not None:
        items = [r for r in items if r.archive_bytes <= max_archive_mib * 1024 * 1024]
    items = sample_items(items, sample, seed, key=lambda r: r.id)
    return apply_shard(items, shard)


# --------------------------------------------------------------------------
# Bounded, non-executing discovery
# --------------------------------------------------------------------------


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for name in files:
            try:
                meta = (Path(root) / name).lstat()
            except OSError:
                continue
            if stat.S_ISREG(meta.st_mode):
                total += meta.st_size
    return total


def child_env(store: Path, ceiling: Path, tmpdir: Path) -> dict[str, str]:
    """Environment for every child: no host toolchains, remote caches or Git config."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
    if os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
    env["ANNEAL_STORE_DIR"] = str(store)
    env["TMPDIR"] = str(tmpdir)
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CEILING_DIRECTORIES"] = str(ceiling)
    env["GIT_TERMINAL_PROMPT"] = "0"
    return env


@dataclass
class Bounded:
    rc: int
    stdout: str
    stderr: str
    wall_ms: int
    peak_bytes: int
    over_budget: bool = False
    timed_out: bool = False


def run_bounded(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_s: float,
    watch: Path,
    budget_bytes: int | None,
    interval_s: float = 0.5,
) -> Bounded:
    """Run a child, sampling `watch` while it is alive and stopping it over budget."""
    start = time.monotonic()
    peak = dir_size_bytes(watch)
    over = timed_out = False
    stdout = stderr = ""
    with subprocess.Popen(
        cmd, cwd=cwd, env=env, text=True, stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as proc:
        try:
            while True:
                remaining = timeout_s - (time.monotonic() - start)
                if remaining <= 0:
                    timed_out = True
                    break
                try:
                    stdout, stderr = proc.communicate(timeout=min(remaining, interval_s))
                    break
                except subprocess.TimeoutExpired:
                    peak = max(peak, dir_size_bytes(watch))
                    if budget_bytes is not None and peak > budget_bytes:
                        over = True
                        break
            if over or timed_out:
                proc.terminate()
                try:
                    stdout, stderr = proc.communicate(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    stdout, stderr = proc.communicate()
        finally:
            if proc.poll() is None:
                proc.kill()
    peak = max(peak, dir_size_bytes(watch))
    if budget_bytes is not None and peak > budget_bytes:
        over = True
    return Bounded(
        rc=124 if timed_out else proc.returncode,
        stdout=stdout or "",
        stderr=stderr or "",
        wall_ms=round((time.monotonic() - start) * 1000),
        peak_bytes=peak,
        over_budget=over,
        timed_out=timed_out,
    )


def anneal_argv(anneal: Path, workspace: Path, args: tuple[str, ...]) -> list[str]:
    """The only way this harness builds an Anneal command line."""
    allowed = set(DISCOVERY_COMMANDS.values()) | {MATERIALIZE_ARGV}
    if tuple(args) not in allowed:
        raise SurveyError(f"refusing non-discovery Anneal command: {' '.join(args)}")
    return [str(anneal), "--workspace-root", str(workspace), *args]


def pin_block(build_text: str, target_name: str) -> str:
    """Return the exact checked-in declaration for one target."""
    for match in re.finditer(r"github_repository\s*\((.*?)\n\)", build_text, re.DOTALL):
        if re.search(rf'\bname\s*=\s*"{re.escape(target_name)}"', match.group(1)):
            return match.group(0)
    raise SurveyError(f"no github_repository named {target_name!r} in survey BUILD")


def wrapper_build(block: str, target_name: str) -> str:
    return (
        "# Scratch wrapper written by scripts/corpus/survey.py discover.\n"
        "# The declaration below is copied byte for byte from\n"
        "# scripts/fixtures/corpus/survey/sources/BUILD.anneal.\n\n"
        f"{block}\n\n"
        "# Never run: `anneal materialize` builds only the routed producer.\n"
        "command_test(\n"
        '    name = "checkout",\n'
        f'    deps = {{"//:{target_name}": "{CHECKOUT_DIR}"}},\n'
        "    cmd = \"echo 'survey checkouts are discovery-only' >&2; exit 1\",\n"
        ")\n"
    )


# The CLI and this oracle must not share an extractor. Never unpack upstream
# data here. Compare a canonical index of files, executable bits and link text.
Index = dict[str, tuple[str, str]]


def archive_index(archive: Path, digest: str) -> Index:
    if not stat.S_ISREG(archive.lstat().st_mode) or corpus_run.sha256_file(archive) != digest:
        raise SurveyError("archive digest mismatch")
    entries = {}
    prefix = None
    with tarfile.open(archive, mode="r|gz") as stream:
        for item in stream:
            top, _, name = item.name.partition("/")
            if prefix is None:
                prefix = top
            if not top or top != prefix or top in (".", ".."):
                raise SurveyError("invalid GitHub archive prefix")
            if item.isdir():
                continue
            if any(part in ("", ".", "..") for part in name.split("/")) or name in entries:
                raise SurveyError(f"invalid or duplicate archive member {name!r}")
            if item.issym():
                entries[name] = ("link", item.linkname)
            elif item.isfile():
                with stream.extractfile(item) as src:
                    entries[name] = ("exec" if item.mode & 0o111 else "file",
                                     hashlib.file_digest(src, "sha256").hexdigest())
            else:
                raise SurveyError(f"unsupported archive entry {name!r}")
    return entries


def checkout_index(root: Path) -> Index:
    entries = {}

    def raise_error(error):
        raise error

    for cur, dirs, names in os.walk(root, followlinks=False, onerror=raise_error):
        for name in dirs + names:
            path = Path(cur) / name
            rel = path.relative_to(root).as_posix()
            mode = path.lstat().st_mode
            if stat.S_ISLNK(mode):
                entries[rel] = ("link", os.readlink(path))
            elif stat.S_ISREG(mode):
                entries[rel] = ("exec" if mode & 0o111 else "file", corpus_run.sha256_file(path))
            elif not stat.S_ISDIR(mode):
                raise SurveyError(f"unexpected file type at {rel!r}")
            elif rel == ".anneal":
                # Ignore only the state directory generated by discovery.
                dirs.remove(name)
    return entries


def index_digest(entries: Index) -> str:
    return hashlib.sha256(json.dumps(entries, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def compare_checkout(repo: SurveyRepo, store: Path, checkout: Path) -> tuple[dict, dict]:
    sha = repo.archive_sha256
    expected = archive_index(store / "objects" / sha[:2] / sha[2:], sha)
    actual = checkout_index(checkout)
    missing = sorted(expected.keys() - actual.keys())
    extra = sorted(actual.keys() - expected.keys())
    different = sorted(k for k in expected.keys() & actual.keys() if expected[k] != actual[k])
    links = sum(kind == "link" for kind, _ in actual.values())
    size = sum((checkout / k).lstat().st_size for k, (kind, _) in actual.items() if kind != "link")
    summary = {"sha256": index_digest(actual), "files": len(actual) - links, "symlinks": links, "bytes": size}
    return summary, {
        "bytes_match": size == repo.unpacked_bytes,
        "manifest_bytes": repo.unpacked_bytes,
        "manifest_symlinks": repo.symlink_count,
        "checkout_symlinks": links,
        "archive_tree_sha256": index_digest(expected),
        "archive_executables": sum(kind == "exec" for kind, _ in expected.values()),
        # Independent control for older releases that dropped links and modes.
        "plain_files_sha256": index_digest({
            name: ("file", value) for name, (kind, value) in expected.items() if kind != "link"
        }),
        "matches_archive": expected == actual,
        "missing": missing[:10], "extra": extra[:10], "different": different[:10],
        "mismatches": len(missing) + len(extra) + len(different),
    }


def summarize_discovery(name: str, report: dict[str, Any]) -> dict[str, Any]:
    if name == "describe":
        native = report.get("native") or []
        return {
            "ok": report.get("ok"),
            "native_manifests": len(native),
            "native_tests": sum(len(n.get("tests") or []) for n in native),
            "targets": len(report.get("targets") or []),
            "notes": sum(len(n.get("notes") or []) for n in native),
        }
    if name == "init-dry-run":
        files = report.get("files") or []
        return {
            "ok": report.get("ok"),
            "planned_files": len(files),
            "planned_kinds": sorted({f.get("kind") for f in files if f.get("kind")}),
            "build_files": sum(1 for f in files if f.get("kind") == "build"),
        }
    if name == "audit":
        summary = report.get("summary") or {}
        return {
            "ok": report.get("ok"),
            "summary": {k: summary.get(k) for k in sorted(summary)},
            "coverage": report.get("coverage"),
            "fact_codes": sorted({f.get("code") for f in report.get("facts") or [] if f.get("code")}),
        }
    return {"ok": report.get("ok")}


def _force_rmtree(path: Path) -> None:
    def onexc(func, p, _exc):
        try:
            os.chmod(os.path.dirname(p), 0o700)
            if not os.path.islink(p):
                os.chmod(p, 0o700)
        except OSError:
            pass
        func(p)

    if path.exists():
        shutil.rmtree(path, onexc=onexc)


def _git(ws: Path, env: dict[str, str], *args: str) -> None:
    base = [
        "git", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
        "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main",
        "-c", "user.name=anneal-corpus", "-c", "user.email=corpus@example.invalid",
    ]
    git_env = dict(env, GIT_AUTHOR_DATE="2000-01-01T00:00:00Z", GIT_COMMITTER_DATE="2000-01-01T00:00:00Z")
    subprocess.run([*base, *args], cwd=ws, env=git_env, check=True, capture_output=True, timeout=60)


def discover_one(
    repo: SurveyRepo,
    *,
    anneal: Path,
    build_text: str,
    scratch_root: Path,
    budget_mib: int,
    timeout_s: int,
    commands: Iterable[str] = tuple(DISCOVERY_COMMANDS),
    keep: bool = False,
) -> dict[str, Any]:
    """Materialize one pinned survey repository in scratch and run static discovery."""
    scratch_root = scratch_root.resolve()
    scratch_root.mkdir(parents=True, exist_ok=True)
    budget = budget_mib * 1024 * 1024
    run_dir = Path(tempfile.mkdtemp(prefix=f"survey-{repo.id}-", dir=scratch_root))
    ws, store, tmp = run_dir / "ws", run_dir / "store", run_dir / "tmp"
    checkout = ws / CHECKOUT_DIR
    record: dict[str, Any] = {
        "record_type": "survey_discovery",
        "tier": "survey",
        "id": repo.id,
        "upstream": repo.repo,
        "category": repo.category,
        "target": repo.target,
        "rev": repo.commit,
        "sha256": repo.archive_sha256,
        "ok": False,
    }
    peak = 0
    try:
        for d in (ws, store, tmp):
            d.mkdir()
        block = pin_block(build_text, repo.target_name)
        (ws / "BUILD.anneal").write_text(wrapper_build(block, repo.target_name), encoding="utf-8")
        (ws / "anneal.toml").write_text(render_anneal_toml(), encoding="utf-8")
        (ws / ".gitignore").write_text(f"/{CHECKOUT_DIR}/\n/.anneal/\n", encoding="utf-8")
        env = child_env(store, run_dir, tmp)
        # Materialize requires a Git index; this repository lives only in scratch.
        _git(ws, env, "init", "-q")
        _git(ws, env, "add", "-A")
        _git(ws, env, "commit", "-q", "-m", "survey wrapper")

        mat = run_bounded(
            anneal_argv(anneal, ws, MATERIALIZE_ARGV), cwd=ws, env=env,
            timeout_s=timeout_s, watch=scratch_root, budget_bytes=budget,
        )
        peak = max(peak, mat.peak_bytes)
        record["materialize"] = {
            "rc": mat.rc,
            "wall_ms": mat.wall_ms,
            "fetched": "github_repository fetch //:" + repo.target_name in mat.stdout,
        }
        if mat.over_budget:
            raise SurveyError(f"scratch exceeded {budget_mib} MiB while materializing")
        if mat.rc != 0:
            raise SurveyError(f"materialize failed (rc={mat.rc}): {(mat.stderr or mat.stdout)[-600:]}")
        if checkout.is_symlink() or not checkout.is_dir():
            raise SurveyError("materialized checkout is missing (was the scratch root removed?)")
        before, fidelity = compare_checkout(repo, store, checkout)
        record["checkout"] = before
        record["fidelity"] = fidelity
        if not fidelity["matches_archive"]:
            raise SurveyError(f"materialized checkout differs from the pinned archive at {fidelity['mismatches']} paths")
        if before["files"] == 0:
            raise SurveyError("materialized checkout is empty")

        # Discovery sees the copy as a plain directory: no Git repository above it.
        denv = child_env(store, ws, tmp)
        results: dict[str, Any] = {}
        for name in commands:
            res = run_bounded(
                anneal_argv(anneal, checkout, DISCOVERY_COMMANDS[name]), cwd=checkout, env=denv,
                timeout_s=timeout_s, watch=scratch_root, budget_bytes=budget,
            )
            peak = max(peak, res.peak_bytes)
            row: dict[str, Any] = {"rc": res.rc, "wall_ms": res.wall_ms}
            try:
                row.update(summarize_discovery(name, json.loads(res.stdout)))
            except (json.JSONDecodeError, AttributeError):
                row["error"] = (res.stderr or res.stdout)[-400:]
            results[name] = row
            if res.over_budget:
                raise SurveyError(f"scratch exceeded {budget_mib} MiB during {name}")
        record["discovery"] = results
        record["checkout_unchanged"] = index_digest(checkout_index(checkout)) == before["sha256"]
        record["ok"] = (
            record["checkout_unchanged"]
            and all(r["rc"] == 0 and r.get("ok") is True for r in results.values())
        )
        if not record["checkout_unchanged"]:
            record["error"] = "discovery modified the materialized checkout"
        elif not record["ok"]:
            record["error"] = "a discovery command failed"
        if keep:
            record["kept"] = str(checkout)
    except (SurveyError, subprocess.SubprocessError, OSError, tarfile.TarError, EOFError) as exc:
        record["error"] = str(exc)
    finally:
        peak = max(peak, dir_size_bytes(scratch_root))
        record["scratch_peak_mib"] = round(peak / (1024 * 1024), 1)
        if peak > budget:
            record["ok"] = False
            record.setdefault("error", f"scratch exceeded {budget_mib} MiB")
        if not keep:
            _force_rmtree(run_dir)
    return record


def sanitize(record: dict[str, Any], scratch_root: Path) -> dict[str, Any]:
    out = corpus_run.sanitize_obj(record, REPO_ROOT)

    def scrub(obj: Any) -> Any:
        if isinstance(obj, str):
            return obj.replace(str(scratch_root.resolve()), "<scratch>")
        if isinstance(obj, list):
            return [scrub(v) for v in obj]
        if isinstance(obj, dict):
            return {k: scrub(v) for k, v in obj.items()}
        return obj

    return scrub(out)


def discovery_metadata(
    anneal: Path, repos: list[SurveyRepo], budget_mib: int, commands: Iterable[str], label: str | None
) -> dict[str, Any]:
    _, manifest_sha = load_manifest()
    return {
        "record_type": "survey_metadata",
        "version": 1,
        "label": label,
        "platform": platform.platform(),
        "machine": platform.machine(),
        "anneal_sha256": corpus_run.sha256_file(anneal),
        "manifest_sha256": manifest_sha,
        "build_sha256": corpus_run.sha256_file(SURVEY_BUILD),
        "toolchain_manifest_name": Path(os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST", "")).name or None,
        "max_scratch_mib": budget_mib,
        "commands": {name: list(DISCOVERY_COMMANDS[name]) for name in commands},
        "selected": [r.id for r in repos],
    }


def discover(
    repos: list[SurveyRepo],
    *,
    anneal: Path,
    scratch_root: Path,
    budget_mib: int = DEFAULT_MAX_SCRATCH_MIB,
    timeout_s: int = DEFAULT_TIMEOUT_S,
    jsonl: Path | None = None,
    keep: bool = False,
    label: str | None = None,
    commands: Iterable[str] = tuple(DISCOVERY_COMMANDS),
    log=print,
) -> list[dict[str, Any]]:
    commands = tuple(commands)
    unknown = set(commands) - set(DISCOVERY_COMMANDS)
    if unknown:
        raise SurveyError(f"unknown discovery command(s): {sorted(unknown)}")
    if not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        raise SurveyError("ANNEAL_TOOLCHAIN_MANIFEST is not set; run inside `nix develop`")
    if not anneal.is_file():
        raise SurveyError(f"anneal binary not found at {anneal}")
    anneal = anneal.resolve()
    build_text = SURVEY_BUILD.read_text(encoding="utf-8")
    if jsonl:
        jsonl.parent.mkdir(parents=True, exist_ok=True)
        with jsonl.open("w", encoding="utf-8") as fh:
            meta = discovery_metadata(anneal, repos, budget_mib, commands, label)
            fh.write(json.dumps(corpus_run.sanitize_obj(meta, REPO_ROOT), sort_keys=True) + "\n")
    records = []
    for i, repo in enumerate(repos, 1):
        log(f"[{i}/{len(repos)}] survey {repo.id} ({repo.repo} {repo.commit[:12]})", flush=True)
        rec = sanitize(
            discover_one(
                repo, anneal=anneal, build_text=build_text, scratch_root=scratch_root,
                budget_mib=budget_mib, timeout_s=timeout_s, commands=commands, keep=keep,
            ),
            scratch_root if not keep else Path("/nonexistent"),
        )
        records.append(rec)
        status = "PASS" if rec["ok"] else "FAIL"
        files = (rec.get("checkout") or {}).get("files", 0)
        log(f"  -> {status} files={files} peak={rec['scratch_peak_mib']} MiB {rec.get('error', '')}".rstrip(), flush=True)
        if jsonl:
            with jsonl.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(rec, sort_keys=True) + "\n")
    return records


def render_report(lines: Iterable[str]) -> str:
    """Markdown summary of a discovery JSONL file."""
    rows = [json.loads(line) for line in lines if line.strip()]
    meta = next((r for r in rows if r.get("record_type") == "survey_metadata"), {})
    recs = [r for r in rows if r.get("record_type") == "survey_discovery"]
    if not recs:
        raise SurveyError("no survey_discovery records")

    def median(values: list[float]) -> float:
        values = sorted(values)
        return values[len(values) // 2] if values else 0

    out = [
        f"Binary `sha256:{meta.get('anneal_sha256', '?')[:12]}`, manifest "
        f"`sha256:{meta.get('manifest_sha256', '?')[:12]}`, scratch budget "
        f"{meta.get('max_scratch_mib')} MiB, {meta.get('platform', '?')}.",
        "",
        "| Category | Repos | Passed | Bytes match | Exact trees / checked | Symlinks lost | Median materialize | Max scratch |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    cats = sorted({r["category"] for r in recs})
    for cat in [*cats, None]:
        sel = [r for r in recs if cat is None or r["category"] == cat]
        fid = [r.get("fidelity") or {} for r in sel]
        checked = [f["matches_archive"] for f in fid if "matches_archive" in f]
        lost = sum(max(0, f.get("manifest_symlinks", 0) - f.get("checkout_symlinks", 0)) for f in fid)
        mat = [(r.get("materialize") or {}).get("wall_ms", 0) / 1000 for r in sel]
        out.append(
            f"| {'**all**' if cat is None else cat} | {len(sel)} | {sum(r['ok'] for r in sel)} | "
            f"{sum(bool(f.get('bytes_match')) for f in fid)} | "
            f"{sum(checked)}/{len(checked)} | {lost} | {median(mat):.1f} s | "
            f"{max(r.get('scratch_peak_mib', 0) for r in sel):.1f} MiB |"
        )
    facts: dict[str, int] = {}
    for r in recs:
        for code in ((r.get("discovery") or {}).get("audit") or {}).get("fact_codes") or []:
            facts[code] = facts.get(code, 0) + 1
    out += ["", "| Audit fact | Repos |", "| --- | ---: |"]
    out += [f"| `{k}` | {v} |" for k, v in sorted(facts.items(), key=lambda kv: (-kv[1], kv[0]))]
    failed = [r for r in recs if not r["ok"]]
    if failed:
        out += ["", "| Failed | Error |", "| --- | --- |"]
        out += [f"| `{r['id']}` | {str(r.get('error', '')).splitlines()[0][:160] if r.get('error') else ''} |" for r in failed]
    return "\n".join(out) + "\n"


# --------------------------------------------------------------------------
# CLI
# --------------------------------------------------------------------------


def add_selector_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--selection", choices=("all", "smoke"), default="all",
                        help="`smoke`: smallest repository per category plus every overlap.")
    parser.add_argument("--only", help="Comma-separated survey ids.")
    parser.add_argument("--category", help=f"Comma-separated categories: {', '.join(CATEGORIES)}.")
    parser.add_argument("--max-archive-mib", type=float)
    parser.add_argument("--sample", type=int, help="Deterministic sample size (see --seed).")
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--shard", type=parse_shard, help="K/N over the selected, id-sorted list.")


def selected_from_args(args: argparse.Namespace) -> list[SurveyRepo]:
    repos, _ = load_manifest()
    overlaps = compute_overlaps(repos, executable_pins())
    split = lambda s: [x.strip() for x in s.split(",") if x.strip()] if s else None  # noqa: E731
    return select(
        repos, overlaps, selection=args.selection, only=split(args.only),
        categories=split(args.category), max_archive_mib=args.max_archive_mib,
        sample=args.sample, seed=args.seed, shard=args.shard,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("generate", help="Rewrite the generated survey fixtures.")
    chk = sub.add_parser("check", help="Fail if fixtures are stale or inconsistent (offline).")
    chk.add_argument("--anneal", type=Path, help="Also analyze the BUILD with this binary (no fetch).")
    lst = sub.add_parser("list", help="List selected survey repositories.")
    add_selector_args(lst)
    lst.add_argument("--json", action="store_true")
    dsc = sub.add_parser("discover", help="Materialize selected repositories and run static discovery.")
    add_selector_args(dsc)
    dsc.add_argument("--anneal", type=Path, required=True)
    dsc.add_argument("--scratch-dir", type=Path, default=DEFAULT_SCRATCH)
    dsc.add_argument("--max-scratch-mib", type=int, default=DEFAULT_MAX_SCRATCH_MIB)
    dsc.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT_S)
    dsc.add_argument("--commands", default=",".join(DISCOVERY_COMMANDS),
                     help=f"Comma-separated subset of: {', '.join(DISCOVERY_COMMANDS)}.")
    dsc.add_argument("--jsonl", type=Path)
    dsc.add_argument("--label")
    dsc.add_argument("--keep", action="store_true",
                     help="Keep the scratch checkout for manual review (still never executed).")
    rep = sub.add_parser("report", help="Render a discovery JSONL file as Markdown.")
    rep.add_argument("jsonl", type=Path)
    args = parser.parse_args(argv)

    try:
        if args.command == "report":
            sys.stdout.write(render_report(args.jsonl.read_text(encoding="utf-8").splitlines()))
            return 0
        if args.command == "generate":
            written = generate()
            print(f"survey fixtures: {len(written)} file(s) updated" + (
                "".join(f"\n  {_rel(p)}" for p in written)))
            return 0
        if args.command == "check":
            summary = validate()
            msg = (f"OK: {summary['repositories']} survey pins match the manifest; "
                   f"{len(summary['overlaps'])} overlap(s) with reviewed pins recorded.")
            if args.anneal:
                analysis = validate_with_anneal(args.anneal)
                if analysis["described_targets"] != summary["repositories"]:
                    raise SurveyError(
                        f"anneal described {analysis['described_targets']} targets, "
                        f"expected {summary['repositories']}"
                    )
                msg += f" Anneal analyzed all {analysis['described_targets']} declarations."
            print(msg)
            return 0
        repos = selected_from_args(args)
        if args.command == "list":
            if args.json:
                print(json.dumps([r.__dict__ | {"target": r.target} for r in repos], indent=1, sort_keys=True))
            else:
                for r in repos:
                    print(f"{r.id:22s} {r.category:15s} {r.repo:40s} {r.commit[:12]} "
                          f"{r.archive_bytes / 1048576:6.2f} MiB {r.target}")
                print(f"{len(repos)} repositor{'y' if len(repos) == 1 else 'ies'}")
            return 0
        if not repos:
            parser.error("no survey repositories match the selection")
        if args.max_scratch_mib <= 0 or args.timeout <= 0:
            parser.error("scratch budget and timeout must be positive")
        commands = [c.strip() for c in args.commands.split(",") if c.strip()]
        records = discover(
            repos, anneal=args.anneal, scratch_root=args.scratch_dir,
            budget_mib=args.max_scratch_mib, timeout_s=args.timeout,
            jsonl=args.jsonl, keep=args.keep, label=args.label, commands=commands,
        )
        failed = [r["id"] for r in records if not r["ok"]]
        print(f"{len(records) - len(failed)}/{len(records)} survey repositories discovered"
              + (f"; failed: {', '.join(failed)}" if failed else ""))
        return 1 if failed else 0
    except SurveyError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
