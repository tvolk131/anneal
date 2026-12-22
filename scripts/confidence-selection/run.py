"""Compare change-scoped verification against clean full verification.

For each case (deterministic catalog or seeded random graph):

1. Build a throwaway Git workspace under the scratch directory and commit the
   comparison-ref state. Nothing touches the caller's checkout: every Git call
   runs with `-C <workspace>`, `GIT_CEILING_DIRECTORIES`, no global config and
   no hooks, and the top level is asserted before the first commit.
2. `verify --full` twice at the ref. The first must pass (else the fixture is
   invalid); actions that execute again in the second run are uncacheable and
   are excluded from the action-key oracle.
3. Apply the case's steps, then record `affected`, `plan`, `verify --since/--base`
   and finally `verify --full` (a fresh per-case store, so a cache miss means
   the action key changed).
4. Oracle:
   unsafe_pass       scoped verify exits 0 while full verify fails
   missed_failure    a target failing under full verify is not selected
   missed_key_change an action whose key changed belongs to an unselected target
   scope_mismatch    affected / plan / verify disagree on selected targets
   false_alarm       scoped verify fails while full verify passes
   fixture           full verdict differs from the case's expectation

Usage (inside `nix develop target/virtualization/dev-profile` for cargo cases):
    python3 scripts/confidence-selection/run.py                     # catalog
    python3 scripts/confidence-selection/run.py --random 40 --seed 7
    python3 scripts/confidence-selection/run.py --anneal target/debug/anneal --case cross_package_srcs
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from cases import CASES  # noqa: E402
from fixtures import GITIGNORE, gen, test  # noqa: E402

ROOT = HERE.parents[1]
DEFAULT_ANNEAL = ROOT / "target/virtualization/guarded/anneal"
DEFAULT_SCRATCH = ROOT / "target/confidence/selection"
SCRATCH_LIMIT = 1 << 30
GIT_IDENTITY = ["-c", "user.name=Anneal Selection", "-c", "user.email=selection@anneal.invalid",
                "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null",
                "-c", "init.defaultBranch=main"]


# Reported but not counted as unsound: the scoped run fails closed.
BENIGN = ("false_alarm", "refused_no_targets")


class FixtureError(Exception):
    pass


# --- oracle (pure; unit tested in test_run.py) ------------------------------

def action_target(action):
    """`cargo_workspace test-run //:ws foo unit` -> `//:ws`."""
    for token in action.split():
        if token.startswith("//"):
            return token
    return None


def executed_actions(report):
    return {a["action"] for a in (report or {}).get("actions", []) if a.get("cache") == "none"}


def failed_targets(report):
    out = set()
    for a in (report or {}).get("actions", []):
        if a.get("code") not in ("ok", None):
            target = action_target(a["action"])
            if target:
                out.add(target)
    return out


def scope_targets(report):
    scope = (report or {}).get("scope") or {}
    return set(scope.get("targets") or []), bool(scope.get("workspace_wide"))


def package_of(label):
    return label[2:].split(":", 1)[0]


def hint(target, changed):
    """Best-effort triage for an unselected target (see the findings document)."""
    pkg = package_of(target)
    if not changed:
        return "empty_change_set"
    if any(pkg == "" or path.startswith(pkg + "/") for path in changed):
        return "cross_package_source"
    return "downstream_or_unexplained"


def judge(obs, expect_full=None):
    """Return a list of violation dicts for one observation."""
    violations = []
    selected = set(obs["selected"])
    wide = obs["workspace_wide"]
    sel_code, full_code = obs["scoped_exit"], obs["full_exit"]
    if expect_full is not None and (full_code == 0) != (expect_full == "pass"):
        violations.append({"kind": "fixture", "detail": f"full exit {full_code}, expected {expect_full}"})
    if full_code != 0 and sel_code == 0:
        violations.append({"kind": "unsafe_pass",
                           "detail": f"scoped exit 0, full exit {full_code}"})
    if full_code == 0 and sel_code != 0:
        refused = "no verification targets" in (obs.get("scoped_error") or "")
        violations.append({"kind": "refused_no_targets" if refused else "false_alarm",
                           "detail": f"scoped exit {sel_code}"})
    if not wide:
        changed = obs.get("changed_files") or []
        missed = sorted(set(obs["full_failed"]) - selected)
        if missed:
            violations.append({"kind": "missed_failure", "targets": missed,
                               "hints": sorted({hint(t, changed) for t in missed})})
        keyed = sorted(set(obs["key_changed"]) - set(obs["uncacheable_targets"]) - selected)
        if keyed:
            violations.append({"kind": "missed_key_change", "targets": keyed,
                               "hints": sorted({hint(t, changed) for t in keyed})})
    views = {name: sorted(v) for name, v in obs["views"].items() if v is not None}
    if len({tuple(v) for v in views.values()}) > 1:
        violations.append({"kind": "scope_mismatch", "views": views})
    return violations


# --- workspace plumbing ------------------------------------------------------

class Trial:
    def __init__(self, anneal, directory, env):
        self.anneal = str(anneal)
        self.dir = directory
        self.ws = directory / "ws"
        self.env = env
        self.workdir = ""

    def git(self, *args, check=True):
        out = subprocess.run(["git", *GIT_IDENTITY, "-C", str(self.ws), *args], env=self.env,
                             capture_output=True, text=True)
        if check and out.returncode:
            raise FixtureError(f"git {' '.join(args)}: {out.stderr.strip()}")
        return out.stdout

    def init(self, files, symlinks=None):
        self.ws.mkdir(parents=True)
        for path, text in files.items():
            self.write(path, text)
        for link, target in (symlinks or {}).items():
            (self.ws / link).parent.mkdir(parents=True, exist_ok=True)
            os.symlink(target, self.ws / link)
        self.git("init", "-q", "-b", "main")
        top = Path(self.git("rev-parse", "--show-toplevel").strip()).resolve()
        if top != self.ws.resolve():
            raise FixtureError(f"refusing to commit: Git top level is {top}")
        self.commit("ref")

    def write(self, path, text):
        target = self.ws / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text)

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)

    def apply(self, step):
        op, *args = step
        if op == "write":
            self.write(*args)
        elif op == "append":
            with open(self.ws / args[0], "a") as handle:
                handle.write(args[1])
        elif op == "delete":
            (self.ws / args[0]).unlink()
        elif op == "rename":
            (self.ws / args[1]).parent.mkdir(parents=True, exist_ok=True)
            tracked = self.git("ls-files", "--", args[0]).strip()
            if tracked:
                self.git("mv", *args)
            else:  # added earlier in this trial, or ignored
                os.rename(self.ws / args[0], self.ws / args[1])
        elif op == "chmod":
            os.chmod(self.ws / args[0], args[1])
        elif op == "git":
            self.git(*args)
        elif op == "anneal":
            self.run(*args, json_out=False)
        elif op == "wipe_state":
            # A fresh CI checkout: no local journal, no store.
            shutil.rmtree(self.ws / ".anneal", ignore_errors=True)
            shutil.rmtree(self.dir / "store", ignore_errors=True)
        elif op == "commit":
            self.commit(args[0])
        else:
            raise FixtureError(f"unknown step {op}")

    def run(self, *args, json_out=True):
        argv = [self.anneal, *args] + (["--json"] if json_out else [])
        started = time.monotonic()
        out = subprocess.run(argv, cwd=self.ws / self.workdir, env=self.env, capture_output=True, text=True,
                             timeout=600)
        report = None
        if json_out or "--format" in args:
            try:
                report = json.loads(out.stdout)
            except json.JSONDecodeError:
                report = None
        return {"exit": out.returncode, "report": report, "stderr": out.stderr[-4000:],
                "seconds": round(time.monotonic() - started, 3)}


def anneal_env(scratch_case):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("ANNEAL_", "GIT_")) or k == "ANNEAL_TOOLCHAIN_MANIFEST"}
    env.update({
        "ANNEAL_STORE_DIR": str(scratch_case / "store"),
        "XDG_CONFIG_HOME": str(scratch_case / "xdg"),
        "GIT_CEILING_DIRECTORIES": str(scratch_case),
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
        "CARGO_NET_OFFLINE": "true",
    })
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in env:
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    return env


def scope_flags(case):
    return ["--base" if case.get("mode") == "base" else "--since", case.get("ref", "HEAD")]


def observe(anneal, scratch, case, keep=False):
    directory = scratch / case["name"]
    shutil.rmtree(directory, ignore_errors=True)
    directory.mkdir(parents=True)
    trial = Trial(anneal, directory, anneal_env(directory))
    trial.workdir = case.get("workdir", "")
    try:
        trial.init(case["files"], case.get("symlinks"))
        warm = trial.run("verify", "--full")
        if warm["exit"] != 0:
            return {"status": "invalid", "reason": "ref state does not verify",
                    "stderr": warm["stderr"]}
        rewarm = trial.run("verify", "--full")
        uncacheable = executed_actions(rewarm["report"])
        for step in case["steps"]:
            trial.apply(step)
        flags = scope_flags(case)
        affected = trial.run("affected", *flags, "--format", "json", json_out=False)
        plan = trial.run("plan", *flags)
        scoped = trial.run("verify", *flags)
        full = trial.run("verify", "--full")
    finally:
        size = sum(p.stat().st_size for p in directory.rglob("*") if p.is_file())
        if not keep:
            shutil.rmtree(directory, ignore_errors=True)
    aff = affected["report"] or {}
    selected = set(aff.get("targets") or [])
    wide = bool(aff.get("workspace_wide"))
    verify_scope, verify_wide = scope_targets(scoped["report"])
    plan_targets = None
    if plan["report"] and plan["report"].get("ok"):
        plan_targets = set(plan["report"].get("targets") or [])
    key_changed = {action_target(a) for a in
                   executed_actions(scoped["report"]) | executed_actions(full["report"])} - {None}
    return {
        "status": "observed",
        "changed_files": aff.get("changed_files"),
        "selected": sorted(selected),
        "workspace_wide": wide or verify_wide,
        "unowned": aff.get("unowned"),
        "all_targets": sorted(scope_targets(full["report"])[0]),
        "key_changed": sorted(key_changed),
        "uncacheable_targets": sorted({action_target(a) for a in uncacheable} - {None}),
        "full_failed": sorted(failed_targets(full["report"])),
        "scoped_failed": sorted(failed_targets(scoped["report"])),
        "scoped_exit": scoped["exit"],
        "full_exit": full["exit"],
        "affected_exit": affected["exit"],
        "views": {"affected": selected if affected["exit"] == 0 else None,
                  "plan": plan_targets,
                  "verify": verify_scope if scoped["report"] and scoped["report"].get("scope") else None},
        "warnings": sorted({line.strip() for line in scoped["stderr"].splitlines()
                            if "warning" in line.lower()})[:5],
        "scoped_error": None if scoped["exit"] in (0, 1) else
        (json.dumps((scoped["report"] or {}).get("error")) if scoped["report"] else scoped["stderr"][-600:]),
        "affected_error": None if affected["exit"] == 0 else affected["stderr"][-600:],
        "seconds": round(sum(r["seconds"] for r in (affected, plan, scoped, full)), 3),
        "scratch_bytes": size,
    }


# --- random graphs -----------------------------------------------------------

# Bump when random_case changes; a seed reproduces only within one generator version.
GENERATOR = 2


class Model:
    """A random POSIX graph: directories (some with BUILD files), sources and targets.

    Target sources are workspace-relative paths under the declaring package's
    directory; they may sit below a nested BUILD (the loader accepts that).
    """

    def __init__(self, rng):
        self.rng = rng
        self.dirs = [""]
        for _ in range(rng.randint(3, 6)):
            parent = rng.choice(self.dirs)
            self.dirs.append(f"{parent}/d{len(self.dirs)}".lstrip("/"))
        self.packages = {d for d in self.dirs if d == "" or rng.random() < 0.7}
        self.sources = {}
        for index, d in enumerate(self.dirs):
            for k in range(rng.randint(1, 2)):
                self.sources[f"{d}/f{index}_{k}.txt".lstrip("/")] = f"ok {index} {k}\n"
        # Occasionally a declared source is gitignored (a local or generated input).
        self.ignored = set(rng.sample(sorted(self.sources), 1)) if rng.random() < 0.3 else set()
        self.targets = []
        for i in range(rng.randint(3, 8)):
            self.add_target(f"t{i}")

    @staticmethod
    def under(path, pkg):
        return pkg == "" or path.startswith(pkg + "/")

    def add_target(self, name, pkg=None):
        rng = self.rng
        pkg = rng.choice(sorted(self.packages)) if pkg is None else pkg
        mine = sorted(s for s in self.sources if self.under(s, pkg))
        srcs = rng.sample(mine, min(len(mine), rng.randint(0, 2)))
        gens = [t for t in self.targets if t["kind"] == "gen"]
        deps = [self.label(t) for t in rng.sample(gens, min(len(gens), rng.randint(0, 2)))]
        kind = rng.choice(["gen", "test"]) if srcs or deps else "test"
        self.targets.append({"pkg": pkg, "name": name, "kind": kind, "srcs": srcs, "deps": deps})

    @staticmethod
    def label(target):
        return f"//{target['pkg']}:{target['name']}"

    def render(self):
        builds = {pkg: "" for pkg in self.packages}
        for t in self.targets:
            prefix = f"{t['pkg']}/" if t["pkg"] else ""
            srcs = [s[len(prefix):] for s in t["srcs"]]
            deps = {d: "in/" + d.strip("/").replace("/", "_").replace(":", "_") + ".txt"
                    for d in t["deps"]} or None
            builds[t["pkg"]] += (gen if t["kind"] == "gen" else test)(t["name"], srcs, deps)
        return {f"{pkg}/BUILD".lstrip("/"): text or "# empty package\n"
                for pkg, text in builds.items()}

    def files(self):
        ignore = GITIGNORE + "".join(f"/{path}\n" for path in sorted(self.ignored))
        return {**self.sources, **self.render(), ".gitignore": ignore}

    def owner(self, path):
        parts = path.split("/")[:-1]
        while "/".join(parts) not in self.packages:
            parts.pop()
        return "/".join(parts)

    def mutate(self):
        """Apply one random edit to the model; return the file steps it implies."""
        rng = self.rng
        before = self.render()
        steps = []
        edit = rng.choice(["poison", "poison", "comment", "neutral", "rename", "delete", "add",
                           "add_dep", "drop_dep", "split_package", "merge_package", "new_target"])
        path = rng.choice(sorted(self.sources))
        if edit in ("poison", "comment", "neutral"):
            text = {"poison": "BAD\n", "comment": "# note\n"}.get(edit, f"more {rng.randint(0, 99)}\n")
            self.sources[path] += text
            steps.append(("append", path, text))
        elif edit == "rename" and path not in self.ignored:
            users = [t for t in self.targets if path in t["srcs"]]
            root = max((t["pkg"] for t in users), key=len, default=self.owner(path))
            candidates = [d for d in self.dirs if self.under(f"{d}/x", root)]
            dst = f"{rng.choice(candidates)}/r{rng.randint(0, 999)}.txt".lstrip("/")
            if dst not in self.sources:
                self.sources[dst] = self.sources.pop(path) + rng.choice(["", "BAD\n"])
                for t in users:
                    t["srcs"] = [dst if s == path else s for s in t["srcs"]]
                steps += [("rename", path, dst), ("write", dst, self.sources[dst])]
        elif edit == "delete":
            del self.sources[path]
            self.ignored.discard(path)
            for t in self.targets:
                t["srcs"] = [s for s in t["srcs"] if s != path]
            steps.append(("delete", path))
        elif edit == "add":
            d = rng.choice(self.dirs)
            new = f"{d}/n{rng.randint(0, 999)}.txt".lstrip("/")
            if new not in self.sources:
                self.sources[new] = rng.choice(["ok\n", "BAD\n"])
                steps.append(("write", new, self.sources[new]))
                users = [t for t in self.targets if self.under(new, t["pkg"])]
                if users and rng.random() < 0.7:
                    rng.choice(users)["srcs"].append(new)
        elif edit in ("add_dep", "drop_dep"):
            t = rng.choice(self.targets)
            index = self.targets.index(t)
            earlier = [self.label(g) for g in self.targets[:index] if g["kind"] == "gen"]
            if edit == "add_dep" and set(earlier) - set(t["deps"]):
                t["deps"].append(rng.choice(sorted(set(earlier) - set(t["deps"]))))
            elif edit == "drop_dep" and t["deps"]:
                t["deps"].remove(rng.choice(t["deps"]))
        elif edit == "split_package":
            plain = [d for d in self.dirs if d not in self.packages]
            if plain:
                d = rng.choice(plain)
                self.packages.add(d)
                if rng.random() < 0.5:
                    self.add_target(f"s{rng.randint(0, 999)}", d)
                if rng.random() < 0.5:
                    victim = rng.choice([s for s in self.sources if self.under(s, d)] or [path])
                    self.sources[victim] += "BAD\n"
                    steps.append(("append", victim, "BAD\n"))
        elif edit == "merge_package":
            nested = sorted(p for p in self.packages if p)
            if nested:
                d = rng.choice(nested)
                self.packages.discard(d)
                parent = self.owner(d + "/x")
                moved = {}
                for t in self.targets:
                    if t["pkg"] == d:
                        old = self.label(t)
                        t["pkg"], t["name"] = parent, f"{d.rsplit('/', 1)[-1]}_{t['name']}"
                        moved[old] = self.label(t)
                for t in self.targets:
                    t["deps"] = [moved.get(dep, dep) for dep in t["deps"]]
        elif edit == "new_target":
            self.add_target(f"x{rng.randint(0, 999)}")
        after = self.render()
        for build in sorted(set(before) | set(after)):
            if build not in after:
                steps.append(("delete", build))
            elif before.get(build) != after[build]:
                steps.append(("write", build, after[build]))
        return steps


def random_case(seed):
    """A seeded random POSIX graph plus one to three random edits."""
    rng = random.Random(seed)
    model = Model(rng)
    files = model.files()
    steps = []
    for _ in range(rng.randint(1, 3)):
        steps += model.mutate()
    mode = rng.choice(["dirty", "dirty", "staged", "commit"])
    ref = "HEAD"
    if mode == "staged" and steps:
        steps.append(("git", "add", "-A"))
    if mode == "commit" and steps:
        steps.append(("commit", "random edit"))
        ref = "HEAD~1"
    return {"name": f"random_{seed}", "tags": ["random", mode], "files": files, "steps": steps,
            "expect_full": None, "ref": ref, "mode": "since", "needs": [], "note": "",
            "generator": GENERATOR}


# --- driver ------------------------------------------------------------------

def available(needs):
    return all(shutil.which(tool) for tool in needs)


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def summarize(paths):
    """Markdown table of outcomes per (label, suite) from JSONL records."""
    groups = {}
    for path in paths:
        with open(path) as handle:
            for line in handle:
                row = json.loads(line)
                key = (row.get("label") or row["anneal"], row["suite"], row["anneal"])
                g = groups.setdefault(key, {"rows": 0, "ok": 0, "violation": 0, "invalid": 0,
                                            "skipped": 0, "kinds": {}})
                g["rows"] += 1
                g[row["status"]] += 1
                for v in row.get("violations", []):
                    g["kinds"][v["kind"]] = g["kinds"].get(v["kind"], 0) + 1
    lines = ["| Binary | Suite | Cases | Clean | Unsound | Invalid | Skipped | Violation kinds |",
             "| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |"]
    for (label, suite, binary), g in sorted(groups.items()):
        kinds = ", ".join(f"{k} {n}" for k, n in sorted(g["kinds"].items())) or "none"
        lines.append(f"| {label} `{binary}` | {suite} | {g['rows']} | {g['ok']} | {g['violation']} "
                     f"| {g['invalid']} | {g['skipped']} | {kinds} |")
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--anneal", type=Path, default=DEFAULT_ANNEAL)
    parser.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--case", action="append", help="run only these catalog cases")
    parser.add_argument("--tag", action="append", help="run only catalog cases with this tag")
    parser.add_argument("--no-catalog", action="store_true")
    parser.add_argument("--random", type=int, default=0, help="number of random trials")
    parser.add_argument("--seed", type=int, default=1, help="first random seed")
    parser.add_argument("--only-seed", type=int, action="append", help="replay these random seeds")
    parser.add_argument("--budget", type=float, default=900, help="stop random trials after N seconds")
    parser.add_argument("--jsonl", type=Path, help="append one JSON row per case")
    parser.add_argument("--keep", action="store_true", help="keep trial workspaces for inspection")
    parser.add_argument("--label", default="", help="free-form label recorded in each row")
    parser.add_argument("--summarize", type=Path, nargs="+", help="print a table for JSONL files")
    args = parser.parse_args(argv)
    if args.summarize:
        print(summarize(args.summarize))
        return 0
    anneal = args.anneal.resolve()
    if not anneal.exists():
        parser.error(f"missing anneal binary {anneal}")
    scratch = args.scratch.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    binary = sha256(anneal)[:16]
    cases = [] if args.no_catalog else [
        c for c in CASES
        if (not args.case or c["name"] in args.case)
        and (not args.tag or set(args.tag) & set(c["tags"]))]
    started = time.monotonic()
    seeds = args.only_seed or [args.seed + i for i in range(args.random)]
    plan = [("catalog", c) for c in cases] + [("random", seed) for seed in seeds]
    rows, failures = [], 0
    for suite, item in plan:
        if suite == "random":
            if time.monotonic() - started > args.budget:
                print(f"budget exhausted after {len(rows)} cases", file=sys.stderr)
                break
            item = random_case(item)
        case = item
        row = {"suite": suite, "case": case["name"], "tags": case["tags"],
               "generator": case.get("generator"),
               "ref": " ".join(scope_flags(case)), "anneal": binary, "label": args.label,
               "note": case.get("note", "")}
        if not available(case.get("needs", [])):
            row.update(status="skipped", reason=f"needs {case['needs']}")
        else:
            try:
                obs = observe(anneal, scratch, case, args.keep)
            except (FixtureError, subprocess.TimeoutExpired) as error:
                obs = {"status": "invalid", "reason": str(error)}
            row.update(obs)
            if obs["status"] == "observed":
                row["violations"] = judge(obs, case.get("expect_full"))
                row["status"] = "violation" if any(
                    v["kind"] not in BENIGN for v in row["violations"]) else "ok"
                if suite == "random":
                    row["steps"] = case["steps"]
        row.pop("views", None) if row.get("status") == "ok" else None
        if "views" in row:
            row["views"] = {k: sorted(v) if v is not None else None for k, v in row["views"].items()}
        rows.append(row)
        failures += row["status"] in ("violation", "invalid")
        kinds = ",".join(v["kind"] for v in row.get("violations", []))
        print(f"{row['status']:9} {case['name']:44} {kinds}", flush=True)
        if args.jsonl:
            with open(args.jsonl, "a") as handle:
                handle.write(json.dumps(row, sort_keys=True) + "\n")
        if sum(p.stat().st_size for p in scratch.rglob("*") if p.is_file()) > SCRATCH_LIMIT:
            print("scratch over 1 GiB; stopping", file=sys.stderr)
            break
    counts = {}
    for row in rows:
        counts[row["status"]] = counts.get(row["status"], 0) + 1
    print(json.dumps({"cases": len(rows), "counts": counts, "anneal": binary}, sort_keys=True))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
