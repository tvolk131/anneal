"""Offline evaluator for Anneal BUILD and .bzl files using stub rules.

The contract library is written in the Starlark subset that is also valid
Python, so these tests can evaluate macros without an Anneal binary. The
real loader is exercised separately (test_loader.py); this shim mirrors its
rules where they matter for macros:

- `load("//pkg:file.bzl", ...)` and `load(":file.bzl", ...)` resolve inside
  the workspace only, and `_private` names cannot be loaded.
- Rules may be called only while a BUILD file is being evaluated.
- Attribute values must be strings, bools, ints, lists of strings, or dicts
  of those, with string keys (`raw_from_value` in anneal-loader).
- Target names are unique per package.
"""

from __future__ import annotations

import builtins
import json
import types
from pathlib import Path

RULES = (
    "genrule", "command_test", "browser_test", "http_file", "http_archive", "service",
    "subtree", "overlay_tree", "patch_tree", "git_repository", "github_repository",
    "tar_pkg", "oci_image", "filegroup", "alias", "cargo_workspace", "nickel_eval",
    "npm_workspace", "pnpm_workspace", "python_workspace",
)
BUILD_NAMES = ("BUILD.anneal", "BUILD")


class StarlarkFail(Exception):
    """`fail()` or a loader/attribute error, as analysis would report it."""


def starlark_type(value) -> str:
    if isinstance(value, bool):
        return "bool"
    if isinstance(value, int):
        return "int"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "list"
    if isinstance(value, dict):
        return "dict"
    if isinstance(value, tuple):
        return "tuple"
    if value is None:
        return "NoneType"
    if isinstance(value, (types.FunctionType, types.BuiltinFunctionType)):
        return "function"
    return type(value).__name__


def starlark_repr(value) -> str:
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    return builtins.repr(value)


def _fail(*args, **_kwargs):
    raise StarlarkFail(" ".join(str(a) for a in args))


def check_attr(value, where: str):
    if isinstance(value, (str, bool, int)):
        return
    if isinstance(value, list):
        for item in value:
            if not isinstance(item, str):
                raise StarlarkFail(f"{where}: list attributes may only contain strings, found `{starlark_type(item)}`")
        return
    if isinstance(value, dict):
        for k, v in value.items():
            if not isinstance(k, str):
                raise StarlarkFail(f"{where}: dict keys must be strings, found `{starlark_type(k)}`")
            check_attr(v, where)
        return
    raise StarlarkFail(f"{where}: unsupported attribute value of type `{starlark_type(value)}`")


class Workspace:
    """Evaluate BUILD files under `root` and collect targets by label."""

    def __init__(self, root: Path):
        self.root = Path(root)
        self.targets: dict[str, dict] = {}
        self._modules: dict[Path, dict] = {}
        self._loading: list[Path] = []
        self._collector: list | None = None
        self.bzl_files: set[Path] = set()

    # --- loader --------------------------------------------------------------
    def _resolve(self, load_path: str, package: str) -> tuple[Path, str]:
        if load_path.startswith("//"):
            pkg, sep, file = load_path[2:].partition(":")
            if not sep:
                raise StarlarkFail(f"invalid load path {load_path!r}: expected `//pkg:file.bzl` or `:file.bzl`")
        elif load_path.startswith(":"):
            pkg, file = package, load_path[1:]
        else:
            raise StarlarkFail(f"invalid load path {load_path!r}: expected `//pkg:file.bzl` or `:file.bzl`")
        if not file.endswith(".bzl"):
            raise StarlarkFail(f"load path {load_path!r} must reference a `.bzl` file")
        parts = [p for p in (pkg.split("/") if pkg else [])] + file.split("/")
        if any(p in ("", ".", "..") for p in parts):
            raise StarlarkFail(f"load path {load_path!r} may not escape the workspace")
        return self.root.joinpath(*parts), pkg

    def _globals(self, package: str) -> dict:
        g: dict = {
            "__builtins__": builtins,
            "fail": _fail,
            "type": starlark_type,
            "repr": starlark_repr,
        }
        for rule in RULES:
            g[rule] = self._rule(rule)

        def load(path, *names, **aliases):
            module = self.load_module(path, package)
            for name in names:
                if name.startswith("_"):
                    raise StarlarkFail(f"cannot load private symbol {name!r} from {path}")
                if name not in module:
                    raise StarlarkFail(f"{path} does not export {name!r}")
                g[name] = module[name]
            for alias, name in aliases.items():
                if name not in module or name.startswith("_"):
                    raise StarlarkFail(f"{path} does not export {name!r}")
                g[alias] = module[name]

        g["load"] = load
        return g

    def load_module(self, load_path: str, package: str) -> dict:
        path, pkg = self._resolve(load_path, package)
        if path in self._modules:
            return self._modules[path]
        if path in self._loading:
            raise StarlarkFail(f"cyclic `.bzl` load involving {load_path!r}")
        if not path.is_file():
            raise StarlarkFail(f"loading {load_path!r}: {path} does not exist")
        self._loading.append(path)
        saved, self._collector = self._collector, None  # no rule calls at .bzl top level
        try:
            g = self._globals(pkg)
            exec(compile(path.read_text(encoding="utf-8"), str(path), "exec"), g)
        finally:
            self._collector = saved
            self._loading.pop()
        self.bzl_files.add(path)
        exports = {k: v for k, v in g.items() if not k.startswith("_") and k not in ("load",)}
        self._modules[path] = exports
        return exports

    # --- rules ---------------------------------------------------------------
    def _rule(self, kind: str):
        def rule(*args, **kwargs):
            if args:
                raise StarlarkFail(f"rule `{kind}` takes keyword arguments only")
            if "name" not in kwargs:
                raise StarlarkFail(f"rule `{kind}` requires `name`")
            if self._collector is None:
                raise StarlarkFail(
                    f"rule `{kind}` cannot be called at top level of a `.bzl` file; "
                    "call it from a `BUILD` file or inside a macro invoked by `BUILD`")
            name = kwargs.pop("name")
            for key, value in kwargs.items():
                check_attr(value, f"{kind}({name}).{key}")
            self._collector.append({"kind": kind, "name": name, "attrs": kwargs})
        return rule

    def evaluate_package(self, package: str) -> list[dict]:
        pkg_dir = self.root / package if package else self.root
        build = next((pkg_dir / n for n in BUILD_NAMES if (pkg_dir / n).is_file()), None)
        if build is None:
            raise StarlarkFail(f"no BUILD file in package {package!r}")
        collected: list[dict] = []
        self._collector = collected
        try:
            exec(compile(build.read_text(encoding="utf-8"), str(build), "exec"), self._globals(package))
        finally:
            self._collector = None
        seen = set()
        for t in collected:
            if t["name"] in seen:
                raise StarlarkFail(f"duplicate target name {t['name']!r} in package {package!r}")
            seen.add(t["name"])
            t["package"] = package
            t["label"] = f"//{package}:{t['name']}"
            self.targets[t["label"]] = t
        return collected

    def evaluate_all(self, skip=("node_modules", ".anneal", "target", ".git")) -> dict[str, dict]:
        for build in sorted(self.root.rglob("BUILD*")):
            if build.name not in BUILD_NAMES or any(part in skip for part in build.relative_to(self.root).parts):
                continue
            rel = build.parent.relative_to(self.root).as_posix()
            package = "" if rel == "." else rel
            if any(t["package"] == package for t in self.targets.values()):
                continue
            self.evaluate_package(package)
        return self.targets


def strip_selector(label: str) -> str:
    return label.split("[", 1)[0]


def edges(target: dict) -> dict[str, str | None]:
    """Every label a target reads, with the destination the target chose (or None)."""
    out: dict[str, str | None] = {}
    attrs = target["attrs"]
    for key in ("deps", "data"):
        value = attrs.get(key)
        if isinstance(value, dict):
            out.update(value)
        elif isinstance(value, list):
            out.update({label: None for label in value})
    for key in ("node_modules", "src", "venv", "executable", "actual"):
        if isinstance(attrs.get(key), str) and attrs[key].startswith("//"):
            out[attrs[key]] = key
    for label in attrs.get("services") or []:
        out[label] = None
    return out
