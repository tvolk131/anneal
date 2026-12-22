"""Offline tests for the anneal contract library (stdlib/contracts).

  python3 -B -m unittest -v scripts/next-stdlib/test_stdlib.py

No network, no Anneal binary. Macros are evaluated with starlark_shim.py,
tools are exercised directly, and vendoring runs against temporary
workspaces under target/next/stdlib/tests (removed afterwards). The live
PostgreSQL extraction test runs only when `initdb` and `postgres` are found
(on PATH or in $ANNEAL_TOOLCHAIN_MANIFEST); it is skipped otherwise.
"""

from __future__ import annotations

import contextlib
import importlib.util
import inspect
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
LIB = ROOT / "stdlib" / "contracts"
TOOLS = LIB / "tools"
EXAMPLES = ROOT / "examples" / "standard-contracts"
SCRATCH = ROOT / "target" / "next" / "stdlib" / "tests"
DEST = "third_party/anneal_contracts"

sys.path.insert(0, str(HERE))
import starlark_shim  # noqa: E402
from starlark_shim import StarlarkFail, Workspace, edges, strip_selector  # noqa: E402


def load_tool(name):
    spec = importlib.util.spec_from_file_location(f"tool_{name}", TOOLS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.path.insert(0, str(TOOLS))
    try:
        spec.loader.exec_module(module)
    finally:
        sys.path.remove(str(TOOLS))
    return module


def vendor(*args):
    out = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
        try:
            code = load_vendor().main([str(a) for a in args])
        except SystemExit as e:
            code = e.code
    return code or 0, out.getvalue()


_VENDOR = None


def load_vendor():
    global _VENDOR
    if _VENDOR is None:
        spec = importlib.util.spec_from_file_location("next_stdlib_vendor", HERE / "vendor.py")
        _VENDOR = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(_VENDOR)
    return _VENDOR


class TempWorkspace:
    """A scratch workspace with the library vendored at third_party/anneal_contracts."""

    def __init__(self, test, build=None, files=None):
        SCRATCH.mkdir(parents=True, exist_ok=True)
        self.root = Path(tempfile.mkdtemp(prefix="ws-", dir=SCRATCH))
        test.addCleanup(shutil.rmtree, self.root, True)
        (self.root / "anneal.toml").write_text("[toolchains]\n")
        code, out = vendor(self.root)
        test.assertEqual(code, 0, out)
        for rel, text in (files or {}).items():
            path = self.root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        if build is not None:
            self.write_build("pkg", build)

    def write_build(self, package, text):
        path = self.root / package / "BUILD.anneal"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def evaluate(self, package="pkg"):
        ws = Workspace(self.root)
        targets = ws.evaluate_package(package)
        return {t["name"]: t for t in targets}


LOADS = "\n".join([
    'load("//third_party/anneal_contracts:core.bzl", "contract_test", "generator", "json_contract", "py_unittest", "routes", "ts_typecheck")',
    'load("//third_party/anneal_contracts:openapi.bzl", "openapi_compat_test", "openapi_spec", "openapi_typescript")',
    'load("//third_party/anneal_contracts:rust.bzl", "rust_codegen", "rust_ts_bindings")',
    'load("//third_party/anneal_contracts:postgres.bzl", "pg_bindings", "pg_database", "pg_env", "pg_schema")',
    "",
])


class MacroExpansion(unittest.TestCase):
    def expand(self, body):
        return TempWorkspace(self, LOADS + body).evaluate()

    def test_openapi_spec_is_a_sealed_producer(self):
        t = self.expand('openapi_spec(name = "spec", srcs = ["app.py"], app = "app:spec", drop = ["/info/version"])\n')["spec"]
        self.assertEqual(t["kind"], "genrule")
        attrs = t["attrs"]
        self.assertEqual(attrs["outs"], ["openapi.json"])
        self.assertTrue(attrs["deterministic"])
        self.assertIn("--drop /info/version", attrs["cmd"].replace("'", ""))
        self.assertEqual(sorted(attrs["deps"]), [
            "//third_party/anneal_contracts:json_contract", "//third_party/anneal_contracts:openapi_export"])
        self.assertTrue(all(v.startswith("_anneal_contracts/") for v in attrs["deps"].values()))
        self.assertTrue(attrs["cmd"].startswith("set -eu\n"))

    def test_openapi_typescript_routes_only_its_own_inputs(self):
        t = self.expand('openapi_typescript(name = "ts", spec = "//api:spec", node_modules = "//tools:npm[env]")\n')["ts"]
        attrs = t["attrs"]
        self.assertEqual(attrs["outs"], ["ts.ts"])
        self.assertEqual(attrs["deps"]["//api:spec"], "openapi.json")
        self.assertIn("//tools:npm[env]", attrs["deps"])
        self.assertIn("openapi-typescript/bin/cli.js", attrs["cmd"])

    def test_consumer_owns_destinations(self):
        t = self.expand(
            'ts_typecheck(name = "tc", srcs = ["tsconfig.json", "a.ts"], node_modules = "//tools:npm[env]",\n'
            '    inputs = {"//api:ts": "src/generated/api.ts"})\n')["tc"]
        self.assertEqual(t["kind"], "command_test")
        self.assertEqual(t["attrs"]["deps"]["//api:ts"], "src/generated/api.ts")
        self.assertEqual(t["attrs"]["deps"]["//tools:npm[env]"], "node_modules")
        self.assertIn("tsc --noEmit -p tsconfig.json", t["attrs"]["cmd"])

    def test_compat_test_routes_baseline_file_or_label(self):
        targets = self.expand(
            'openapi_compat_test(name = "a", spec = "//api:spec", baseline = "released/openapi.json", allow = ["operation-removed:GET /x"])\n'
            'openapi_compat_test(name = "b", spec = "//api:spec", baseline = "//api:released")\n')
        a, b = targets["a"]["attrs"], targets["b"]["attrs"]
        self.assertIn("released/openapi.json", a["srcs"])
        self.assertIn("operation-removed:GET /x", a["cmd"])
        self.assertEqual(b["deps"]["//api:released"], "_baseline.json")

    def test_rust_codegen_runs_the_built_binary(self):
        targets = self.expand(
            'rust_ts_bindings(name = "ts", crate = "//core:core", bin = "export-ts", out = "tasks.ts")\n'
            'rust_codegen(name = "gen", crate = "//core:core", bin = "gen", out_dir = "gen", args = ["--out", "{out_dir}"])\n')
        ts, gen = targets["ts"]["attrs"], targets["gen"]["attrs"]
        self.assertEqual(ts["outs"], ["tasks.ts"])
        self.assertEqual(ts["deps"], {"//core:core[bin:export-ts]": "_bin/export-ts"})
        self.assertIn("./_bin/export-ts > tasks.ts", ts["cmd"].replace("'", "").replace('"', ""))
        self.assertEqual(gen["out_dirs"], ["gen"])
        self.assertIn("--out gen", gen["cmd"].replace("'", ""))

    def test_postgres_macros(self):
        targets = self.expand(
            'M = ["m/0001.sql", "m/0002.sql"]\n'
            'pg_schema(name = "schema", migrations = M, queries = "q.sql")\n'
            'pg_bindings(name = "py", schema = "//pkg:schema", lang = "python")\n'
            'pg_database(name = "db-upgrade", migrations = M, seed = "seed.sql", seed_after = 1)\n'
            'py_unittest(name = "live", srcs = ["test_live.py"], inputs = {"//pkg:py": "db.py"},\n'
            '    services = ["//pkg:db-upgrade"], toolchains = ["postgres"], prelude = pg_env("//pkg:db-upgrade"))\n')
        schema, py, db, live = (targets[n]["attrs"] for n in ("schema", "py", "db-upgrade", "live"))
        self.assertEqual(schema["toolchains"], ["postgres", "python"])
        self.assertEqual(schema["srcs"], ["m/0001.sql", "m/0002.sql", "q.sql"])
        self.assertEqual(py["outs"], ["py.py"])
        self.assertEqual(targets["db-upgrade"]["kind"], "service")
        init = db["init_cmd"]
        self.assertLess(init.index("m/0001.sql"), init.index("seed.sql"))
        self.assertLess(init.index("seed.sql"), init.index("m/0002.sql"))
        self.assertIn("$ANNEAL_SERVICE_DB_UPGRADE_PGHOST", live["cmd"])
        self.assertEqual(live["toolchains"], ["python", "postgres"])
        self.assertEqual(live["services"], ["//pkg:db-upgrade"])
        self.assertNotIn("deterministic", live)

    def test_json_contract_projection(self):
        t = self.expand('json_contract(name = "p", src = "//api:spec", keep = ["/paths"], drop = ["/paths/~1health"])\n')["p"]
        self.assertEqual(t["attrs"]["outs"], ["p.json"])
        self.assertIn("--keep /paths", t["attrs"]["cmd"].replace("'", ""))

    def test_routes_merges_and_rejects_conflicts(self):
        t = self.expand('contract_test(name = "c", cmd = "true", inputs = routes({"//a:x": "x"}, {"//b:y": "y"}, {"//a:x": "x"}))\n')["c"]
        self.assertEqual(t["attrs"]["deps"], {"//a:x": "x", "//b:y": "y"})
        with self.assertRaisesRegex(StarlarkFail, "//a:x"):
            self.expand('contract_test(name = "c", cmd = "true", inputs = routes({"//a:x": "x"}, {"//a:x": "z"}))\n')
        with self.assertRaisesRegex(StarlarkFail, "claimed by both"):
            self.expand('contract_test(name = "c", cmd = "true", inputs = routes({"//a:x": "x"}, {"//b:y": "x"}))\n')

    def test_analysis_errors_are_actionable(self):
        cases = {
            'pg_bindings(name = "b", schema = "//p:s", lang = "go")\n': "lang must be one of",
            'pg_schema(name = "s", migrations = [])\n': "migrations must not be empty",
            'pg_database(name = "d", migrations = ["a.sql"], seed = "s.sql", seed_after = 3)\n': "seed_after out of range",
            'py_unittest(name = "u", srcs = ["helpers.py"])\n': "no test_",
            'rust_codegen(name = "r", crate = "//c:c", bin = "x")\n': "set out or out_dir",
        }
        for body, message in cases.items():
            with self.subTest(body=body), self.assertRaisesRegex(StarlarkFail, message):
                self.expand(body)

    def test_smoke_fixture_expands_every_macro(self):
        ws = TempWorkspace(self)
        shutil.copytree(HERE / "fixtures" / "smoke" / "api", ws.root / "api")
        targets = ws.evaluate("api")
        self.assertGreaterEqual(len(targets), 25)
        kinds = {t["kind"] for t in targets.values()}
        self.assertLessEqual({"genrule", "command_test", "service", "http_file", "python_workspace"}, kinds)


PRODUCERS = {
    "core.bzl": ["generator", "json_contract", "file_projection", "node_tool", "cargo_vendor"],
    "openapi.bzl": ["openapi_spec", "openapi_spec_workspace", "openapi_typescript", "openapi_hey_api"],
    "rust.bzl": ["rust_codegen", "rust_ts_bindings", "uniffi_bindings", "python_extension", "wasm_bindgen", "cargo_wasm32"],
    "postgres.bzl": ["pg_schema", "pg_bindings"],
    "protobuf.bzl": ["protoc"],
    "graphql.bzl": ["graphql_schema"],
    "deploy.bzl": ["helm_template", "k8s_contract"],
}
CONSUMERS = {
    "core.bzl": ["contract_test", "py_unittest", "node_test", "ts_typecheck"],
    "openapi.bzl": ["openapi_compat_test"],
    "graphql.bzl": ["graphql_operations_test"],
}
CONSUMER_WORDS = {"data", "inputs", "consumer", "consumers", "dest", "dests", "destination",
                  "destinations", "copy_to", "publish_to", "targets", "clients"}


class ProducerInvariant(unittest.TestCase):
    """Producers declare outputs only; consumers own their inputs and paths."""

    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix="inv-", dir=SCRATCH if SCRATCH.parent.exists() else None))
        code, out = vendor(cls.root)
        assert code == 0, out
        cls.ws = Workspace(cls.root)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.root, ignore_errors=True)

    def module(self, file):
        return self.ws.load_module(f"//{DEST}:{file}", "")

    def test_producer_signatures_have_no_consumer_parameters(self):
        for file, names in PRODUCERS.items():
            module = self.module(file)
            for name in names:
                params = set(inspect.signature(module[name]).parameters)
                with self.subTest(macro=name):
                    self.assertFalse(params & CONSUMER_WORDS, f"{name} takes {params & CONSUMER_WORDS}")

    def test_consumers_take_inputs(self):
        for file, names in CONSUMERS.items():
            module = self.module(file)
            for name in names:
                with self.subTest(macro=name):
                    params = inspect.signature(module[name]).parameters
                    self.assertTrue({"inputs", "spec", "schema"} & set(params), name)

    def test_every_public_macro_is_classified(self):
        known = {n for names in list(PRODUCERS.values()) + list(CONSUMERS.values()) for n in names}
        helpers = {"check", "is_label", "basename", "quote", "shell", "tool", "tool_path", "tool_routes",
                   "as_routes", "routes", "to_attr", "pg_database", "pg_env"}
        for file in PRODUCERS:
            for name, value in self.module(file).items():
                if inspect.isfunction(value) and value.__code__.co_filename.endswith("/" + file):
                    with self.subTest(macro=name):
                        self.assertIn(name, known | helpers, f"{file}:{name} is neither producer, consumer nor helper")

    def test_examples_never_name_consumers_on_producers(self):
        for example in sorted(p for p in EXAMPLES.iterdir() if (p / "anneal.toml").exists()):
            ws = Workspace(example)
            targets = ws.evaluate_all()
            consumers_of: dict[str, list[tuple[str, str | None]]] = {}
            for label, t in targets.items():
                for dep, dest in edges(t).items():
                    consumers_of.setdefault(strip_selector(dep), []).append((label, dest))
            producers = {l: t for l, t in targets.items() if t["kind"] == "genrule"}
            self.assertTrue(producers, example.name)
            for label, t in producers.items():
                blob = json.dumps(t["attrs"])
                for consumer, dest in consumers_of.get(label, []):
                    with self.subTest(example=example.name, producer=label, consumer=consumer):
                        self.assertNotIn(consumer, blob)
                        if dest and "/" in dest:
                            self.assertNotIn(dest, blob)


class Tools(unittest.TestCase):
    def test_json_contract_canonical_projection(self):
        jc = load_tool("json_contract")
        doc = {"info": {"version": "1", "title": "x"}, "paths": {"/health": {}, "/a/b": {"get": {}}}, "z": [1, 2]}
        out = jc.project(json.loads(json.dumps(doc)), ["/paths", "/info"], ["/info/version", "/paths/~1health"])
        self.assertEqual(out, {"info": {"title": "x"}, "paths": {"/a/b": {"get": {}}}})
        self.assertEqual(jc.canonical({"b": 1, "a": "é"}), '{\n  "a": "é",\n  "b": 1\n}\n')
        with self.assertRaises(SystemExit):
            jc.project(doc, ["/missing"], [])

    def openapi(self, props, required, extra_ops=None):
        schema = {"type": "object", "properties": props, "required": required}
        paths = {"/orders/{id}": {"get": {
            "operationId": "get_order",
            "parameters": [{"name": "id", "in": "path", "required": True, "schema": {"type": "string"}}],
            "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Order"}}}}}}}}
        paths.update(extra_ops or {})
        return {"openapi": "3.1.0", "info": {"title": "t", "version": "1"}, "paths": paths,
                "components": {"schemas": {"Order": schema}}}

    def test_openapi_diff_classifies_changes(self):
        diff = load_tool("openapi_diff")
        base = self.openapi({"id": {"type": "string"}, "total": {"type": "integer"}}, ["id", "total"],
                            {"/health": {"get": {"operationId": "health", "responses": {"200": {"description": "ok"}}}}})
        added = self.openapi({"id": {"type": "string"}, "total": {"type": "integer"}, "note": {"type": "string"}},
                             ["id", "total"], {"/health": {"get": {"operationId": "health", "responses": {"200": {"description": "ok"}}}}})
        breaking, compatible = diff.compare(base, added)
        self.assertEqual(breaking, [])
        self.assertTrue(any("note" in m for m in compatible), compatible)
        renamed = self.openapi({"id": {"type": "string"}, "amount": {"type": "integer"}}, ["id", "amount"])
        breaking, _ = diff.compare(base, renamed)
        ids = {fid for fid, _ in breaking}
        self.assertTrue(any(i.startswith("response-property-removed:") and i.endswith("total") for i in ids), ids)
        self.assertTrue(any(i.startswith("operation-removed:") for i in ids), ids)
        self.assertEqual(diff.compare(base, base), ([], []))

    def test_openapi_diff_cli_allow_list(self):
        diff = load_tool("openapi_diff")
        base = self.openapi({"id": {"type": "string"}}, ["id"],
                            {"/x": {"get": {"operationId": "x", "responses": {"200": {"description": "ok"}}}}})
        cur = self.openapi({"id": {"type": "string"}}, ["id"])
        with tempfile.TemporaryDirectory() as d:
            b, c = Path(d, "b.json"), Path(d, "c.json")
            b.write_text(json.dumps(base))
            c.write_text(json.dumps(cur))
            (fid, _), = diff.compare(base, cur)[0]
            with contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(diff.main([str(b), str(c)]), 1)
                self.assertEqual(diff.main([str(b), str(c), "--allow", fid]), 0)
            self.assertIn("allowed " + fid, out.getvalue())

    @unittest.skipIf(sys.version_info < (3, 10), "the example app uses PEP 604 annotations")
    def test_openapi_export_matches_released_baseline(self):
        api = EXAMPLES / "openapi-npm" / "api"
        with tempfile.TemporaryDirectory() as d:
            out = Path(d, "openapi.json")
            subprocess.run([sys.executable, "-I", "-B", str(TOOLS / "openapi_export.py"), "--app", "orders_api.app:spec",
                            "--path", str(api), "--out", str(out), "--drop", "/info/version"], check=True)
            self.assertEqual(out.read_text(), (api / "released" / "openapi.json").read_text())

    def test_k8s_projection_keeps_deployment_facing_fields(self):
        k8s = load_tool("k8s_contract")
        docs = [
            {"kind": "Deployment", "metadata": {"name": "api", "labels": {"churn": "1"}}, "spec": {"replicas": 2, "template": {"spec": {
                "containers": [{"name": "api", "image": "api:1", "ports": [{"containerPort": 8080}],
                                "env": [{"name": "DB_URL", "value": "secret"}],
                                "readinessProbe": {"httpGet": {"path": "/ready", "port": 8080}}}],
                "volumes": [{"name": "c", "configMap": {"name": "api-config"}}]}}}},
            {"kind": "Service", "metadata": {"name": "api"}, "spec": {"ports": [{"port": 80, "targetPort": 8080, "name": "http"}], "selector": {"app": "api"}}},
            {"kind": "ConfigMap", "metadata": {"name": "ignored"}},
        ]
        out = json.dumps(k8s.project(docs))
        self.assertIn("api:1", out)
        self.assertIn("DB_URL", out)
        self.assertNotIn("secret", out)
        self.assertNotIn("churn", out)
        self.assertIn("api-config", out)
        self.assertNotIn("ignored", out)

    def test_stage_extension_receipt(self):
        stage = load_tool("stage_extension")
        with tempfile.TemporaryDirectory() as d:
            lib, pkg = Path(d, "libw.dylib"), Path(d, "python", "w")
            lib.write_bytes(b"\x7fELF fake")
            pkg.mkdir(parents=True)
            (pkg / "__init__.py").write_text("from .w import *\n")
            stage.main(["--lib", str(lib), "--module", "w/w", "--out-dir", str(Path(d, "out")),
                        "--receipt", str(Path(d, "r.json")), "--package", str(Path(d, "python"))])
            receipt = json.loads(Path(d, "r.json").read_text())
            self.assertEqual(receipt["module"], "w.w")
            self.assertTrue(Path(d, "out", "w", "__init__.py").exists())
            self.assertTrue(Path(d, "out", receipt["path"]).exists())

    def test_pg_query_parsing(self):
        pg = load_tool("pg_contract")
        queries = pg.parse_queries("-- header\n-- name: a\nSELECT 1\n  FROM t; -- trailing\n\n-- name: b_x\n-- doc\nUPDATE t SET x = $1\n")
        self.assertEqual(queries, [("a", "SELECT 1 FROM t; -- trailing"), ("b_x", "UPDATE t SET x = $1")])
        with self.assertRaises(SystemExit):
            pg.parse_queries("-- name: a\nSELECT 1\n-- name: a\nSELECT 2\n")
        self.assertEqual(pg.returning_names("INSERT INTO t VALUES ($1) RETURNING id, lower(x) AS low", 2), ["id", "low"])
        self.assertEqual(pg.returning_names("INSERT INTO t VALUES (1) RETURNING lower(x)", 1), ["column_1"])
        self.assertTrue(pg.returns_rows("WITH a AS (SELECT 1) SELECT * FROM a"))
        self.assertFalse(pg.returns_rows("DELETE FROM t"))

    CONTRACT = {
        "version": 1,
        "enums": {"invoice_status": ["draft", "paid"]},
        "tables": {"invoices": {"columns": [
            {"name": "id", "type": "bigint", "nullable": False, "has_default": True},
            {"name": "status", "type": "invoice_status", "nullable": False, "has_default": True},
            {"name": "issued_on", "type": "date", "nullable": True, "has_default": False},
            {"name": "class", "type": "text", "nullable": True, "has_default": False}]}},
        "queries": {"open_invoices": {"sql": "SELECT id, status FROM invoices WHERE id = $1", "params": ["bigint"],
                                      "columns": [{"name": "id", "type": "bigint"}, {"name": "status", "type": "invoice_status"}],
                                      "returns": "rows"},
                    "mark_paid": {"sql": "UPDATE invoices SET status = 'paid' WHERE id = $1", "params": ["bigint"],
                                  "columns": [], "returns": "none"}},
    }

    def test_pg_render_python_is_importable(self):
        pg = load_tool("pg_contract")
        src = pg.render_python(self.CONTRACT)
        ns: dict = {}
        exec(compile(src, "db_types.py", "exec"), ns)
        self.assertEqual(ns["ENUMS"]["invoice_status"], ["draft", "paid"])
        row = ns["OpenInvoicesResult"](id=1, status="draft")
        self.assertEqual(row.status, "draft")
        self.assertIsNone(ns["QUERIES"]["mark_paid"].row)
        self.assertIn("class_", src)

    def test_pg_render_typescript(self):
        ts = load_tool("pg_contract").render_typescript(self.CONTRACT)
        self.assertIn('export type InvoiceStatus = "draft" | "paid";', ts)
        self.assertIn('"issued_on": Date | null;', ts)
        self.assertIn('"id": string;', ts)
        self.assertIn('"mark_paid": { params: MarkPaidParams; row: never };', ts)

    @unittest.skipUnless(shutil.which("initdb") or os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"), "no PostgreSQL")
    def test_pg_extract_live(self):
        bindir = postgres_bindir()
        if not bindir:
            self.skipTest("no initdb/postgres binaries")
        db = EXAMPLES / "postgres" / "db"
        migrations = [str(db / "migrations" / m) for m in ("0001_customers_invoices.sql", "0002_invoice_status.sql")]
        env = dict(os.environ, PATH=bindir + os.pathsep + os.environ.get("PATH", ""))
        with tempfile.TemporaryDirectory() as d:
            outs = []
            for i, extra in enumerate(["", "\n-- trailing comment\n"]):
                mig = Path(d, f"m{i}")
                mig.mkdir()
                paths = []
                for m in migrations:
                    p = mig / Path(m).name
                    p.write_text(Path(m).read_text() + extra)
                    paths.append(str(p))
                out = Path(d, f"schema{i}.json")
                subprocess.run([sys.executable, "-I", "-B", str(TOOLS / "pg_contract.py"), "extract", "--out", str(out),
                                "--queries", str(db / "queries.sql")] + paths, check=True, env=env, capture_output=True)
                outs.append(out.read_text())
            self.assertEqual(outs[0], outs[1], "comment-only edits must not change the contract")
            contract = json.loads(outs[0])
            self.assertEqual(contract["enums"]["invoice_status"], ["draft", "issued", "paid", "void"])
            self.assertEqual([c["name"] for c in contract["queries"]["create_invoice"]["columns"]], ["id", "status"])
            bad = Path(d, "bad.sql")
            bad.write_text("-- name: broken\nSELECT missing_column FROM invoices;\n")
            proc = subprocess.run([sys.executable, "-I", "-B", str(TOOLS / "pg_contract.py"), "extract", "--out",
                                   str(Path(d, "x.json")), "--queries", str(bad)] + migrations,
                                  env=env, capture_output=True, text=True)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("missing_column", proc.stderr + proc.stdout)


def postgres_bindir():
    found = shutil.which("initdb")
    if found and os.path.exists(os.path.join(os.path.dirname(found), "postgres")):
        return os.path.dirname(found)
    manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    if manifest and os.path.exists(manifest):
        tools = json.loads(Path(manifest).read_text()).get("toolchains", {}).get("postgres", {}).get("tools", {})
        if "postgres" in tools:
            return os.path.dirname(tools["postgres"])
    return None


class Vendoring(unittest.TestCase):
    def setUp(self):
        SCRATCH.mkdir(parents=True, exist_ok=True)
        self.root = Path(tempfile.mkdtemp(prefix="vendor-", dir=SCRATCH))
        self.addCleanup(shutil.rmtree, self.root, True)

    def test_vendor_check_verify_and_tamper(self):
        self.assertEqual(vendor(self.root)[0], 0)
        lock = json.loads((self.root / DEST / "VENDOR.json").read_text())
        self.assertEqual(lock["package"], "//" + DEST)
        self.assertIn("tools/pg_contract.py", lock["files"])
        self.assertEqual(vendor(self.root, "--check")[0], 0)
        self.assertEqual(vendor(self.root, "--verify")[0], 0)
        target = self.root / DEST / "core.bzl"
        target.write_text(target.read_text() + "\n# local edit\n")
        self.assertNotEqual(vendor(self.root, "--verify")[0], 0)
        self.assertNotEqual(vendor(self.root, "--check")[0], 0)
        self.assertEqual(vendor(self.root)[0], 0)
        self.assertEqual(vendor(self.root, "--verify")[0], 0)

    def test_vendored_self_test_detects_tampering(self):
        vendor(self.root)
        lib = self.root / DEST
        run = lambda: subprocess.run([sys.executable, "-I", "-B", "tools/verify_vendor.py", "."], cwd=lib,
                                     capture_output=True, text=True)
        self.assertEqual(run().returncode, 0, run().stdout)
        (lib / "tools" / "json_contract.py").write_text("print('changed')\n")
        proc = run()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("json_contract.py", proc.stdout + proc.stderr)

    def test_custom_destination_rewrites_labels(self):
        self.assertEqual(vendor(self.root, "--dest", "build/contracts")[0], 0)
        lib = self.root / "build" / "contracts"
        self.assertIn('"//build/contracts"', (lib / "location.bzl").read_text())
        build = (lib / "BUILD.anneal").read_text()
        self.assertNotIn("//third_party/anneal_contracts:", build)
        self.assertIn("//build/contracts:pg_contract", build)
        ws = TempBuild(self.root, 'load("//build/contracts:core.bzl", "json_contract")\n'
                                  'json_contract(name = "p", src = "//x:y")\n')
        attrs = ws["p"]["attrs"]
        self.assertIn("//build/contracts:json_contract", attrs["deps"])
        Workspace(self.root).evaluate_package("build/contracts")

    def test_stale_files_are_removed_but_local_files_kept(self):
        vendor(self.root)
        lib = self.root / DEST
        lock_path = lib / "VENDOR.json"
        lock = json.loads(lock_path.read_text())
        lock["files"]["tools/retired.py"] = load_vendor().sha256(b"old\n")
        lock_path.write_text(json.dumps(lock))
        (lib / "tools" / "retired.py").write_text("old\n")
        (lib / "LOCAL_NOTES.md").write_text("mine\n")
        vendor(self.root)
        self.assertFalse((lib / "tools" / "retired.py").exists())
        self.assertTrue((lib / "LOCAL_NOTES.md").exists())

    def test_refuses_unsafe_lock_and_output_paths_before_writing(self):
        self.assertEqual(vendor(self.root)[0], 0)
        lib = self.root / DEST
        lock_path = lib / "VENDOR.json"
        original = lock_path.read_bytes()
        marker = lib.parent / "marker"
        marker.write_bytes(b"keep")
        for rel in ("../marker", str(marker)):
            lock = json.loads(original)
            lock["files"][rel] = load_vendor().sha256(marker.read_bytes())
            lock_path.write_text(json.dumps(lock))
            for args in ((), ("--verify",), ("--check",)):
                self.assertNotEqual(vendor(self.root, *args)[0], 0)
            self.assertEqual(marker.read_bytes(), b"keep")
        lock_path.write_bytes(original)
        (lib / "core.bzl").unlink()
        (lib / "core.bzl").symlink_to(marker)
        self.assertNotEqual(vendor(self.root)[0], 0)
        self.assertEqual(marker.read_bytes(), b"keep")

    def test_examples_are_vendored_from_this_checkout(self):
        for example in sorted(p for p in EXAMPLES.iterdir() if (p / "anneal.toml").exists()):
            with self.subTest(example=example.name):
                code, out = vendor(example, "--check")
                self.assertEqual(code, 0, out)


def TempBuild(root, text, package="pkg"):
    path = root / package / "BUILD.anneal"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    return {t["name"]: t for t in Workspace(root).evaluate_package(package)}


class LibraryLayout(unittest.TestCase):
    def test_tool_filegroups_match_tool_files(self):
        ws = Workspace(LIB.parent)
        core = ws.load_module("//contracts:core.bzl", "contracts")
        tools = core["TOOL_FILES"]
        self.assertEqual(sorted(tools.values()), sorted(p.name for p in TOOLS.iterdir()
                                                       if p.is_file() and p.name != "verify_vendor.py"))
        build = (LIB / "BUILD.anneal.in").read_text()
        for name, file in tools.items():
            self.assertIn(f'name = "{name}"', build)
            self.assertIn(f'"tools/{file}"', build)

    def test_self_test_lists_every_library_file(self):
        build = (LIB / "BUILD.anneal.in").read_text()
        self.assertIn('"BUILD.anneal"', build)
        self.assertFalse((LIB / "BUILD.anneal").exists())
        for path in LIB.iterdir():
            if path.is_file() and path.suffix in (".bzl", ".md", ".anneal"):
                with self.subTest(file=path.name):
                    self.assertIn(f'"{path.name}"', build)

    def test_bzl_files_use_only_portable_starlark(self):
        for path in LIB.glob("*.bzl"):
            text = path.read_text()
            with self.subTest(file=path.name):
                self.assertIsNone(re.search(r"(?m)(?:^|[\s(\[=,+:])f[\"']", text), "f-strings are not Starlark")
                self.assertNotIn("native.", text)
                for banned in ("import ", "class ", "while ", "lambda:", "try:", "with "):
                    self.assertFalse(any(line.lstrip().startswith(banned) for line in text.splitlines()), banned)

    def test_no_bytecode_or_scratch_in_owned_dirs(self):
        for base in (LIB, EXAMPLES, HERE):
            leftovers = [str(p) for p in base.rglob("*") if p.name in ("__pycache__", ".anneal", "node_modules")
                         or p.suffix == ".pyc" or (p.name == "target" and p.is_dir())]
            self.assertEqual(leftovers, [], base)


if __name__ == "__main__":
    unittest.main()
