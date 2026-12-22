"""Pinned corpus checkouts shared by coverage and verification studies."""

from __future__ import annotations

import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tomllib
from pathlib import Path
from typing import Any

from .host import sha256_file

REPO_ROOT = Path(__file__).resolve().parents[2]
CORE_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "catalog.toml"
CORE_SOURCES = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "sources" / "BUILD.anneal"
WAVE_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "catalog.toml"
WAVE_SOURCES = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "sources" / "BUILD.anneal"


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            fp = Path(root) / name
            try:
                st = fp.lstat()
                if stat.S_ISREG(st.st_mode):
                    total += st.st_size
            except OSError:
                pass
    return total


def parse_source_pins(build_path: Path) -> dict[str, dict[str, str]]:
    text = build_path.read_text(encoding="utf-8")
    pins: dict[str, dict[str, str]] = {}
    for m in re.finditer(r"github_repository\s*\((.*?)\)", text, re.S):
        kv = dict(re.findall(r'(\w+)\s*=\s*"([^"]+)"', m.group(1)))
        pins[kv["name"]] = kv
    return pins


def corpus_entries() -> dict[tuple[str, str], dict[str, Any]]:
    catalogs = {
        "core": (
            tomllib.loads(CORE_CATALOG.read_text(encoding="utf-8")),
            parse_source_pins(CORE_SOURCES),
            CORE_SOURCES.parent,
        ),
        "wave": (
            tomllib.loads(WAVE_CATALOG.read_text(encoding="utf-8")),
            parse_source_pins(WAVE_SOURCES),
            WAVE_SOURCES.parent,
        ),
    }
    specs = {}
    for cohort, (cat, pins, src_ws) in catalogs.items():
        for entry in cat["integrations"]:
            cid = entry["id"]
            target = entry["source_targets"][-1]
            pin = pins[target[3:]]
            specs[cohort, cid] = {
                "cohort": cohort,
                "id": cid,
                "upstream": entry["upstream"],
                "ref": entry["ref"],
                "languages": entry["languages"],
                "rules": entry["rules"],
                "target": target,
                "source_workspace": src_ws,
                "pin": pin,
                "scenario": REPO_ROOT / entry["scenario"],
            }
    return specs


def locate_or_fetch_tarball(spec: dict[str, Any], anneal_bin: Path) -> Path:
    sha = spec["pin"]["sha256"]
    cache = (
        Path.home() / "Library/Caches"
        if sys.platform == "darwin"
        else Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    )
    obj = cache / "anneal" / "store" / "objects" / sha[:2] / sha[2:]
    if not obj.is_file():
        res = subprocess.run(
            [
                str(anneal_bin),
                "--workspace-root",
                str(spec["source_workspace"]),
                "build",
                spec["target"],
                "--json",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0 or not obj.is_file():
            raise RuntimeError(
                f"Failed to resolve pinned archive {spec['target']} ({sha}): {res.stderr[-400:]}"
            )
    actual_sha = sha256_file(obj)
    if actual_sha != sha:
        raise RuntimeError(f"SHA-256 mismatch for {spec['id']}: {actual_sha} != {sha}")
    return obj


def extract_tarball_safely(tar_path: Path, dest: Path) -> None:
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(tar_path, "r:gz") as tf:
        members = tf.getmembers()
        if not members:
            raise RuntimeError(f"Empty tarball: {tar_path}")
        prefix = members[0].name.split("/")[0] + "/"
        for m in members:
            if not m.name.startswith(prefix):
                continue
            rel = m.name[len(prefix) :]
            if not rel or rel.startswith("/") or ".." in Path(rel).parts:
                continue
            if m.issym() or m.islnk():
                continue
            target = dest / rel
            if m.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif m.isfile():
                target.parent.mkdir(parents=True, exist_ok=True)
                src = tf.extractfile(m)
                if src is not None:
                    with src, target.open("wb") as dst:
                        shutil.copyfileobj(src, dst)


def git_run(cwd: Path, args: list[str], *, author: tuple[str, str]) -> None:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    subprocess.run(
        [
            "git",
            "-c",
            f"user.name={author[0]}",
            "-c",
            f"user.email={author[1]}",
            "-c",
            "commit.gpgsign=false",
            *args,
        ],
        cwd=cwd,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )


def prepare_adopted_checkout(
    spec: dict[str, Any], tar_path: Path, dest: Path, *, author: tuple[str, str]
) -> None:
    def git(*args: str) -> None:
        git_run(dest, list(args), author=author)

    extract_tarball_safely(tar_path, dest)
    git("init", "-q", "-b", "main")
    git("add", "-A")
    git("commit", "-q", "-m", "upstream")

    scen = tomllib.loads(spec["scenario"].read_text(encoding="utf-8"))
    setup = scen.get("setup") or {}
    for patch_rel in setup.get("patches") or []:
        git("apply", str(REPO_ROOT / patch_rel))

    # We extract the last pinned source, so skip the older aho-corasick lockfile.
    for edit in setup.get("edits") or []:
        if spec["id"] == "aho-corasick" and edit.get("path") == "Cargo.lock":
            continue
        p = dest / edit["path"]
        if edit.get("delete"):
            if p.exists():
                p.unlink()
        elif "content" in edit:
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(edit["content"], encoding="utf-8")
        elif "replace" in edit:
            text = p.read_text(encoding="utf-8")
            if edit["replace"] not in text:
                raise RuntimeError(f"replace anchor missing in {spec['id']}/{edit['path']}")
            p.write_text(text.replace(edit["replace"], edit["with"], 1), encoding="utf-8")

    excl = dest / ".git" / "info" / "exclude"
    excl.write_text(excl.read_text(encoding="utf-8") + "\n.anneal/\n", encoding="utf-8")
    git("add", "-A")
    git("commit", "-q", "--allow-empty", "-m", "adopted")
