"""Independent grader for outcome-productivity snapshots.

The grader never uses the participant's build tooling to decide behavioural
correctness. It copies a source snapshot into a fresh directory, regenerates
inputs with its own pipeline (nickel export, cargo build, ts-export, pnpm
link install) and probes the Rust binaries and the TypeScript client
directly, including after perturbing the configuration so hard-coded values
fail. It separately runs the participant's own tests and the arm's project
check (`tools/check.sh` or `anneal test //...`) and, at stage 4, inspects the
release archive each arm's release path produces.

Checks carry the stage that introduced them (0 = original behaviour). A
snapshot graded at level L uses the expectations of stage L.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import tarfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

import common

PROBE_MJS = r"""
import fs from "node:fs";
import * as client from "@polyglot/client";
const raw = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
const attempt = (f) => { try { return { ok: true, value: f() }; } catch (e) { return { ok: false, error: String(e && e.message || e) }; } };
const out = { exports: Object.keys(client).sort() };
out.validate = attempt(() => client.validateConfig(raw));
const cfg = out.validate.ok && out.validate.value ? out.validate.value : raw;
out.catalog = attempt(() => client.buildCatalog(cfg));
out.health = attempt(() => client.createHealthResponse(cfg));
out.schema = client.API_SCHEMA_VERSION ?? null;
out.requiredKeys = client.REQUIRED_CONFIG_KEYS ? Array.from(client.REQUIRED_CONFIG_KEYS) : null;
out.noPagination = attempt(() => { const { pagination, ...rest } = raw; return client.validateConfig(rest); });
out.badSizes = {};
for (const v of [0, 501, 2.5, -4, "missing"]) {
  const copy = JSON.parse(JSON.stringify(raw));
  copy.pagination = copy.pagination || {};
  if (v === "missing") delete copy.pagination.max_page_size; else copy.pagination.max_page_size = v;
  out.badSizes[String(v)] = attempt(() => client.validateConfig(copy));
}
out.goodSizes = {};
for (const v of [1, 500]) {
  const copy = JSON.parse(JSON.stringify(raw));
  copy.pagination = { ...(copy.pagination || {}), max_page_size: v };
  out.goodSizes[String(v)] = attempt(() => { client.validateConfig(copy); return true; });
}
out.pageSize = null;
if (typeof client.effectivePageSize === "function") {
  out.pageSize = {};
  for (const v of [1, 10, 50, 80, 1000, 0, -1, 1.5]) out.pageSize[String(v)] = attempt(() => client.effectivePageSize(cfg, v));
}
console.log(JSON.stringify(out));
"""

TITLES = {"search": "Full-Text Search", "audit": "Audit Log", "export": "Data Export", "metrics": "Metrics"}
FLAG_FOR = {"search": "search", "audit": "audit_log", "export": "export", "metrics": "metrics"}


def expected_catalog(flags: dict[str, bool], level: int) -> list[dict[str, Any]]:
    ids = ["search", "audit", "export"] + (["metrics"] if level >= 3 else [])
    return [{"id": i, "title": TITLES[i], "enabled": flags[FLAG_FOR[i]]} for i in ids]


BASE_FLAGS = {"search": True, "audit_log": True, "export": False, "metrics": True}
PERTURBED_FLAGS = {"search": True, "audit_log": False, "export": True, "metrics": False}


@dataclass
class Check:
    id: str
    stage: int
    ok: bool
    detail: str = ""
    informational: bool = False


@dataclass
class Ctx:
    src: Path
    work: Path
    env: dict[str, str]
    arm: str
    level: int
    anneal: Path
    log: list[dict[str, Any]] = field(default_factory=list)

    @property
    def target_dir(self) -> Path:
        return self.work / "cargo-target"

    def run(self, cmd: list[str], cwd: Path | None = None, timeout: int = 900,
            env: dict[str, str] | None = None, input: str | None = None) -> subprocess.CompletedProcess:
        t0 = time.monotonic()
        try:
            p = subprocess.run(cmd, cwd=cwd or self.src, env=env or self.env, capture_output=True,
                               text=True, timeout=timeout, input=input)
        except subprocess.TimeoutExpired as exc:
            p = subprocess.CompletedProcess(cmd, 124, exc.stdout or "", f"timeout after {timeout}s")
        self.log.append({"cmd": " ".join(str(c) for c in cmd)[:200], "exit": p.returncode,
                         "wall_s": round(time.monotonic() - t0, 3)})
        return p


def _tail(s: str, n: int = 600) -> str:
    s = (s or "").strip()
    return s[-n:]


def _json(s: str) -> Any:
    try:
        return json.loads(s)
    except (json.JSONDecodeError, TypeError):
        return None


def prepare_copy(snapshot: Path, work: Path) -> Path:
    src = work / "src"
    if src.exists():
        shutil.rmtree(src)
    shutil.copytree(snapshot, src, ignore=shutil.ignore_patterns(*common.SNAPSHOT_EXCLUDE_DIRS))
    for rel in common.GENERATED_FILES:
        (src / rel).unlink(missing_ok=True)
    return src


def regenerate(ctx: Ctx) -> tuple[bool, str]:
    """Grader-owned pipeline: nickel export, cargo build --bins, ts-export."""
    p = ctx.run(["nickel", "export", "--format", "json", "config/app.ncl"])
    if p.returncode != 0:
        return False, "nickel export failed: " + _tail(p.stderr)
    for rel in common.GENERATED_FILES[:2]:
        dst = ctx.src / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_text(p.stdout, encoding="utf-8")
    env = dict(ctx.env, CARGO_TARGET_DIR=str(ctx.target_dir))
    b = ctx.run(["cargo", "build", "--offline", "--quiet", "--manifest-path", "api/Cargo.toml",
                 "--workspace", "--bins"], env=env)
    if b.returncode != 0:
        return False, "cargo build failed: " + _tail(b.stderr)
    t = ctx.run([str(ctx.target_dir / "debug" / "ts-export")])
    if t.returncode != 0:
        return False, "ts-export failed: " + _tail(t.stderr)
    dst = ctx.src / common.GENERATED_FILES[2]
    dst.parent.mkdir(parents=True, exist_ok=True)
    dst.write_text(t.stdout, encoding="utf-8")
    return True, ""


def server(ctx: Ctx, *args: str) -> subprocess.CompletedProcess:
    return ctx.run([str(ctx.target_dir / "debug" / "api-server"), *args], timeout=30)


def node_probe(ctx: Ctx) -> dict[str, Any] | None:
    probe = ctx.src / "web" / "packages" / "app" / "src" / "__grader_probe.mjs"
    probe.write_text(PROBE_MJS, encoding="utf-8")
    try:
        p = ctx.run(["node", str(probe), str(ctx.src / common.GENERATED_FILES[1])], cwd=ctx.src / "web", timeout=60)
    finally:
        probe.unlink(missing_ok=True)
    data = _json(p.stdout.strip().splitlines()[-1]) if p.stdout.strip() else None
    if data is None:
        return {"error": _tail(p.stderr)}
    return data


def web_build(ctx: Ctx) -> dict[str, Any] | None:
    dist = ctx.src / "web" / "dist"
    shutil.rmtree(dist, ignore_errors=True)
    p = ctx.run(["node", "packages/app/src/build.ts"], cwd=ctx.src / "web", timeout=60)
    if p.returncode != 0:
        return {"error": _tail(p.stderr)}
    out = {"manifest": _json((dist / "manifest.json").read_text()) if (dist / "manifest.json").exists() else None}
    out["index"] = (dist / "index.html").read_text() if (dist / "index.html").exists() else ""
    return out


def set_config(ncl: str, values: dict[str, str]) -> tuple[str, list[str]]:
    missing = []
    for key, value in values.items():
        pat = re.compile(rf"(\b{re.escape(key)}\s*=\s*)([^,\n}}]+)")
        if not pat.search(ncl):
            missing.append(key)
            continue
        ncl = pat.sub(lambda m: m.group(1) + value, ncl, count=1)
    return ncl, missing


def observe(ctx: Ctx) -> dict[str, Any]:
    obs: dict[str, Any] = {}
    h = server(ctx, "--health")
    obs["health"] = _json(h.stdout.strip()) if h.returncode == 0 else None
    c = server(ctx, "--catalog")
    obs["catalog"] = _json(c.stdout.strip()) if c.returncode == 0 else None
    obs["catalog_raw"] = c.stdout.strip()[:400]
    obs["page"] = {}
    for v in ("1", "10", "50", "80", "1000", "0", "-3", "abc", "1.5"):
        p = server(ctx, "--page-size", v)
        obs["page"][v] = {"exit": p.returncode, "out": _json(p.stdout.strip()), "stderr": p.stderr.strip()[:200]}
    v = server(ctx, "--version")
    obs["version"] = {"exit": v.returncode, "out": v.stdout.strip()}
    obs["ts"] = (ctx.src / common.GENERATED_FILES[2]).read_text(encoding="utf-8")
    obs["node"] = node_probe(ctx)
    obs["web"] = web_build(ctx)
    return obs


def interface_fields(ts: str, name: str) -> dict[str, str] | None:
    m = re.search(rf"export interface {name}\s*\{{([^}}]*)\}}", ts)
    if not m:
        return None
    fields = {}
    for line in m.group(1).splitlines():
        mm = re.match(r"\s*(\w+)\??\s*:\s*([^;]+);?", line)
        if mm:
            fields[mm.group(1)] = mm.group(2).strip()
    return fields


def nget(d: Any, *path: str) -> Any:
    for p in path:
        if not isinstance(d, dict):
            return None
        d = d.get(p)
    return d


def evaluate(obs: dict[str, Any], level: int, flags: dict[str, bool], page_max: int, tag: str = "") -> list[Check]:
    checks: list[Check] = []
    add = lambda cid, st, ok, detail="": checks.append(Check(cid + tag, st, bool(ok), str(detail)[:300]))  # noqa: E731
    schema = 2 if level >= 2 else 1
    api_version = 2 if level >= 4 else 1
    node = obs.get("node") or {}
    web = obs.get("web") or {}
    manifest = web.get("manifest") or {}
    cat = expected_catalog(flags, level)
    health = obs.get("health") or {}

    if not tag:
        add("b.health", 0, health.get("status") == "ok" and health.get("service_name") == "anneal-polyglot-demo"
            and health.get("api_version") == api_version and health.get("schema_version") == schema, health)
        ts = obs.get("ts", "")
        add("b.ts_interfaces", 0, all(f"export interface {n}" in ts for n in
                                      ("FeatureFlags", "AppConfig", "HealthResponse", "CatalogItem")), "")
        add("b.health_parity", 0, nget(node, "health", "value") == health and bool(health), nget(node, "health"))
        add("b.index_html", 0, f"anneal-polyglot-demo (v{api_version})" in (web.get("index") or ""), web.get("error", ""))
        add("b.validate_accepts", 0, nget(node, "validate", "ok") is True, nget(node, "validate", "error"))

        ff = interface_fields(ts, "FeatureFlags") or {}
        ac = interface_fields(ts, "AppConfig") or {}
        pc = interface_fields(ts, "PaginationConfig") or {}
        add("s1.ts_types", 1, pc.get("max_page_size") == "number" and ac.get("pagination") == "PaginationConfig"
            and ff.get("export") == "boolean" and "pagination" in (node.get("requiredKeys") or []),
            {"PaginationConfig": pc, "AppConfig.pagination": ac.get("pagination"), "export": ff.get("export"),
             "keys": node.get("requiredKeys")})
        add("s1.validate_requires_pagination", 1, nget(node, "noPagination", "ok") is False, nget(node, "noPagination"))

    add("s1.rust_catalog", 1, obs.get("catalog") == cat, obs.get("catalog_raw"))
    add("s1.web_catalog", 1, nget(node, "catalog", "value") == cat, nget(node, "catalog"))
    add("s1.manifest", 1, manifest.get("pageSize") == page_max and manifest.get("catalog") == cat,
        {"pageSize": manifest.get("pageSize"), "error": web.get("error")})

    if level >= 2:
        page = obs.get("page") or {}
        expect_ok = {v: min(int(v), page_max) for v in ("1", "10", "50", "80", "1000")}
        ok = all(page.get(v, {}).get("exit") == 0 and page[v].get("out") == {"requested": int(v), "effective": e}
                 for v, e in expect_ok.items())
        add("s2.rust_page_size", 2, ok, {v: page.get(v) for v in ("10", "80")})
        if not tag:
            add("s2.schema_version", 2, health.get("schema_version") == 2 and node.get("schema") == 2
                and "export const API_SCHEMA_VERSION = 2;" in obs.get("ts", ""), {"node": node.get("schema")})
            bad = [page.get(v, {}) for v in ("0", "-3", "abc", "1.5")]
            add("s2.rust_page_size_errors", 2, all(b.get("exit") == 2 and "page size" in b.get("stderr", "").lower()
                                                     for b in bad), bad[:2])
            bs = node.get("badSizes") or {}
            add("s2.validate_range", 2, all(nget(bs, k, "ok") is False and "max_page_size" in (nget(bs, k, "error") or "")
                                            for k in ("0", "501", "2.5", "-4", "missing"))
                and all(nget(node, "goodSizes", k, "ok") is True for k in ("1", "500")), bs)
        ps = node.get("pageSize") or {}
        ts_ok = all(nget(ps, v, "value") == e for v, e in expect_ok.items())
        if not tag:
            ts_ok = ts_ok and all(nget(ps, v, "ok") is False and "page size" in (nget(ps, v, "error") or "").lower()
                                  for v in ("0", "-1", "1.5"))
        add("s2.ts_page_size", 2, ts_ok, {k: ps.get(k) for k in ("80", "0")} if ps else "effectivePageSize missing")

    if level >= 3 and not tag:
        ff = interface_fields(obs.get("ts", ""), "FeatureFlags") or {}
        add("s3.ts_metrics_type", 3, ff.get("metrics") == "boolean", ff)

    if level >= 4 and not tag:
        add("s4.version_line", 4, obs.get("version", {}).get("out") == f"anneal-polyglot-demo api {api_version} schema {schema}",
            obs.get("version"))
        add("s4.api_version", 4, health.get("api_version") == 2 and nget(node, "health", "value", "api_version") == 2, "")
    return checks


def perturb_checks(ctx: Ctx, original_ncl: str) -> list[Check]:
    app = ctx.src / "config" / "app.ncl"
    values = {"max_page_size": "25", "export": "true", "audit_log": "false"}
    if ctx.level >= 3:
        values["metrics"] = "false"
    ncl, missing = set_config(original_ncl, values)
    if missing:
        return [Check("perturb.config_fields", 1, False, f"could not locate {missing} in config/app.ncl")]
    app.write_text(ncl, encoding="utf-8")
    try:
        ok, why = regenerate(ctx)
        if not ok:
            return [Check("perturb.regenerate", 1, False, why)]
        obs = observe(ctx)
        flags = dict(PERTURBED_FLAGS)
        return evaluate(obs, ctx.level, flags, 25, tag="@perturbed")
    finally:
        app.write_text(original_ncl, encoding="utf-8")


def nickel_range_checks(ctx: Ctx, original_ncl: str) -> list[Check]:
    results = {}
    app = ctx.src / "config" / "app.ncl"
    try:
        for value, should_pass in (("0", False), ("501", False), ("2.5", False), ("500", True), ("1", True)):
            ncl, missing = set_config(original_ncl, {"max_page_size": value})
            if missing:
                return [Check("s2.nickel_range", 2, False, "max_page_size not found in config/app.ncl")]
            app.write_text(ncl, encoding="utf-8")
            p = ctx.run(["nickel", "export", "--format", "json", "config/app.ncl"], timeout=60)
            results[value] = (p.returncode == 0) == should_pass
    finally:
        app.write_text(original_ncl, encoding="utf-8")
    return [Check("s2.nickel_range", 2, all(results.values()), results)]


def own_tests(ctx: Ctx) -> list[Check]:
    env = dict(ctx.env, CARGO_TARGET_DIR=str(ctx.target_dir))
    c = ctx.run(["cargo", "test", "--offline", "--manifest-path", "api/Cargo.toml", "--workspace"], env=env, timeout=1200)
    counts = re.findall(r"test result: \w+\. (\d+) passed; (\d+) failed", c.stdout)
    passed = sum(int(a) for a, _ in counts)
    failed = sum(int(b) for _, b in counts)
    checks = [Check("own.cargo_test", 0, c.returncode == 0, f"{passed} passed, {failed} failed; " + (_tail(c.stderr, 300) if c.returncode else ""))]
    i = ctx.run(["pnpm", "install", "--offline", "--frozen-lockfile", "--silent"], cwd=ctx.src / "web", timeout=300)
    w = ctx.run(["pnpm", "run", "test"], cwd=ctx.src / "web", timeout=600)
    m = re.findall(r"# pass (\d+)|# fail (\d+)", w.stdout)
    wp = sum(int(a) for a, _ in m if a)
    wf = sum(int(b) for _, b in m if b)
    checks.append(Check("own.web_test", 0, i.returncode == 0 and w.returncode == 0,
                        f"{wp} passed, {wf} failed" + ("" if w.returncode == 0 else "; " + _tail(w.stdout + w.stderr, 300))))
    return checks


def teammate_checks(ctx: Ctx, injection: dict[str, Any] | None) -> list[Check]:
    checks = []
    inj = common.FIXTURE / "inject" / "stage3"
    intact = all((ctx.src / rel).exists() and common.sha256_file(ctx.src / rel) == common.sha256_file(inj / name)
                 for name, rel in (("metrics.rs", "api/crates/server/tests/metrics.rs"),
                                   ("metrics.test.ts", "web/packages/app/src/metrics.test.ts")))
    pkg = _json((ctx.src / "web" / "package.json").read_text()) or {}
    script = nget(pkg, "scripts", "test") or ""
    runs = "*.test.ts" in script or "metrics.test.ts" in script or re.search(r"--test\s*$", script) is not None
    checks.append(Check("s3.teammate_tests_intact", 3, intact and bool(runs), {"intact": intact, "script": script}))
    return checks


def project_check(ctx: Ctx) -> tuple[Check, dict[str, Any]]:
    """The arm's own definition of green, run on a fresh copy of the snapshot."""
    env = {k: v for k, v in ctx.env.items() if k != "CARGO_TARGET_DIR"}
    if ctx.arm == "native":
        p = ctx.run(["bash", "tools/check.sh"], env=env, timeout=1800)
    else:
        p = ctx.run([str(ctx.anneal), "test", "//..."], env=env, timeout=1800)
    summary = re.findall(r"tests: .*", p.stdout + p.stderr)
    return Check("project.check", 0, p.returncode == 0, (summary[-1] if summary else "") + " " + _tail(p.stdout + p.stderr, 300)), {}


def release_checks(ctx: Ctx, expected_cat: list[dict[str, Any]]) -> list[Check]:
    env = {k: v for k, v in ctx.env.items() if k != "CARGO_TARGET_DIR"}
    archive = ctx.work / "release.tar.gz"
    archive.unlink(missing_ok=True)
    if ctx.arm == "native":
        p = ctx.run(["bash", "tools/release.sh"], env=env, timeout=1200)
        built = ctx.src / "dist" / "polyglot-release.tar.gz"
        if p.returncode == 0 and built.exists():
            shutil.copy2(built, archive)
    else:
        p = ctx.run([str(ctx.anneal), "build", "//release:bundle", "--out", str(archive)], env=env, timeout=1200)
    if not archive.exists():
        return [Check("s4.release_build", 4, False, _tail(p.stdout + p.stderr))]
    out = ctx.work / "release"
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir()
    with tarfile.open(archive) as tar:
        names = tar.getnames()
        tar.extractall(out, filter="data")
    root = out / "polyglot-release"
    need = ["bin/api-server", "etc/app.json", "etc/catalog.json", "types/api-types.ts",
            "share/web/manifest.json", "share/web/index.html"]
    members_ok = all(f"polyglot-release/{n}" in names for n in need)
    checks = [Check("s4.release_members", 4, members_ok, [n for n in need if f"polyglot-release/{n}" not in names])]
    cat_file = _json((root / "etc" / "catalog.json").read_text()) if (root / "etc" / "catalog.json").exists() else None
    live = ctx.run([str(root / "bin" / "api-server"), "--catalog"], timeout=30) if (root / "bin" / "api-server").exists() else None
    live_cat = _json(live.stdout.strip()) if live and live.returncode == 0 else None
    manifest = _json((root / "share" / "web" / "manifest.json").read_text()) if (root / "share" / "web" / "manifest.json").exists() else {}
    checks.append(Check("s4.release_catalog", 4, cat_file == expected_cat and live_cat == expected_cat
                        and (manifest or {}).get("catalog") == expected_cat, {"file": cat_file}))
    ver = ctx.run([str(root / "bin" / "api-server"), "--version"], timeout=30) if (root / "bin" / "api-server").exists() else None
    app = _json((root / "etc" / "app.json").read_text()) if (root / "etc" / "app.json").exists() else {}
    checks.append(Check("s4.release_version", 4, ver is not None and ver.stdout.strip() == "anneal-polyglot-demo api 2 schema 2"
                        and (app or {}).get("api_version") == 2, ver.stdout.strip() if ver else None))
    smoke_files = [ctx.src / "release" / "BUILD"] + sorted((ctx.src / "tools").glob("*.sh"))
    mention = any(p.exists() and "catalog.json" in p.read_text(encoding="utf-8", errors="replace") for p in smoke_files)
    checks.append(Check("s4.smoke_mentions_catalog", 4, mention, "static: release smoke source references catalog.json",
                        informational=True))
    return checks


def grade(snapshot: Path, arm: str, level: int, work: Path, base_env: dict[str, str], *,
          anneal: Path = common.DEFAULT_ANNEAL, injection: dict[str, Any] | None = None,
          run_project_check: bool = True) -> dict[str, Any]:
    t0 = time.monotonic()
    work.mkdir(parents=True, exist_ok=True)
    home = work / "home"
    env = common.private_env(base_env, home, arm=arm)
    src = prepare_copy(snapshot, work)
    ctx = Ctx(src=src, work=work, env=env, arm=arm, level=level, anneal=anneal)
    checks: list[Check] = []
    original_ncl = (src / "config" / "app.ncl").read_text(encoding="utf-8")
    ok, why = regenerate(ctx)
    checks.append(Check("b.regenerate", 0, ok, why))
    if ok:
        # pnpm/node occasionally aborts on macOS (observed: a libuv kqueue
        # assertion, `uv__io_poll ... errno == EINTR`, or an abort with only fd
        # warnings on stderr), unrelated to the graded code. An offline frozen
        # install is deterministic, so retry; a real lockfile break still fails
        # all three attempts and is recorded.
        attempts = 0
        for attempts in range(1, 4):
            i = ctx.run(["pnpm", "install", "--offline", "--frozen-lockfile", "--silent"],
                        cwd=src / "web", timeout=300)
            if i.returncode == 0:
                break
        if i.returncode != 0:
            checks.append(Check("b.pnpm_install", 0, False, _tail(i.stderr)))
        elif attempts > 1:
            checks.append(Check("b.pnpm_install_retried", 0, True,
                                f"succeeded on attempt {attempts}", informational=True))
        obs = observe(ctx)
        checks += evaluate(obs, level, BASE_FLAGS, 50)
        checks += own_tests(ctx)
        checks += perturb_checks(ctx, original_ncl)
        regenerate(ctx)
        if level >= 2:
            checks += nickel_range_checks(ctx, original_ncl)
    if level >= 3:
        checks += teammate_checks(ctx, injection)
    if run_project_check:
        # Project check and release run on a pristine copy so grader files cannot help.
        prepare_copy(snapshot, work)
        pc, _ = project_check(ctx)
        checks.append(pc)
        if level >= 4:
            prepare_copy(snapshot, work)
            checks += release_checks(ctx, expected_catalog(BASE_FLAGS, level))
    return summarise(checks, level, {"wall_s": round(time.monotonic() - t0, 2), "commands": ctx.log})


def summarise(checks: list[Check], level: int, extra: dict[str, Any]) -> dict[str, Any]:
    scored = [c for c in checks if not c.informational]
    by_stage = {}
    for s in range(0, common.STAGES + 1):
        cs = [c for c in scored if c.stage == s and not c.id.startswith(("own.", "project."))]
        if cs:
            by_stage[str(s)] = all(c.ok for c in cs)
    own_ok = all(c.ok for c in scored if c.id.startswith("own."))
    project_ok = all(c.ok for c in scored if c.id.startswith("project."))
    stage_ok = by_stage.get(str(level), False)
    earlier_ok = all(v for k, v in by_stage.items() if int(k) < level)
    return {
        "level": level,
        "correct": all(c.ok for c in scored),
        "stage_checks_ok": stage_ok,
        "regression_free": earlier_ok and own_ok and project_ok,
        "own_tests_ok": own_ok,
        "project_check_ok": project_ok,
        "by_stage": by_stage,
        "failed": [c.id for c in scored if not c.ok],
        "checks": [c.__dict__ for c in checks],
        **extra,
    }
