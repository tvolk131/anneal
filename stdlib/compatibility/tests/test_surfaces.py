"""Offline tests for the released-artifact kits (surfaces.py).

Run from the repository root:

    python3 -I stdlib/compatibility/tests/test_surfaces.py

config and sdk cases are pure Python. abi cases need a C compiler with nm and
objdump (the rust toolchain, or binutils); migration cases need initdb,
postgres and psql on PATH, or COMPAT_PG_BIN pointing at their directory. They
are skipped otherwise. Protobuf message introspection needs COMPAT_PYLIB (a
directory holding the pure-Python `google.protobuf` runtime).
"""
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
import surfaces  # noqa: E402

try:
    import tomllib  # noqa: F401
    HAVE_TOML = True
except ImportError:  # Python < 3.11: the kit reports TOML as unsupported input
    HAVE_TOML = False

PG_BIN = os.environ.get("COMPAT_PG_BIN")
if PG_BIN:
    os.environ["PATH"] = PG_BIN + os.pathsep + os.environ.get("PATH", "")


def have_postgres():
    for tool in ("initdb", "postgres", "psql"):
        if not shutil.which(tool):
            return False
    # initdb needs postgres beside it (Homebrew's libpq ships initdb alone).
    return os.path.exists(os.path.join(os.path.dirname(os.path.realpath(shutil.which("initdb"))), "postgres"))


def have_cc():
    cc = os.environ.get("CC", "cc")
    if not shutil.which(cc):
        return False
    try:
        surfaces.tool_path(cc, "nm")
        surfaces.tool_path(cc, "objdump")
    except surfaces.Unsupported:
        return False
    return True


class Case(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="surfaces-test-")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def write(self, name, value):
        path = os.path.join(self.tmp, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as fh:
            fh.write(value if isinstance(value, str) else json.dumps(value))
        return path

    def run_kit(self, kit, previous, current, *extra):
        out = io.StringIO()
        report = os.path.join(self.tmp, "report.json")
        code = surfaces.main([kit, "--previous", previous, "--current", current, "--report", report] + list(extra), out)
        with open(report) as fh:
            data = json.load(fh)
        data["tap"] = out.getvalue()
        return code, data

    def codes(self, data, severity="break"):
        return sorted({"{}@{}".format(i["code"], i["where"]) for i in data["findings"] if i["severity"] == severity})


# --------------------------------------------------------------------------
# Shared helpers
# --------------------------------------------------------------------------

class HelperTests(Case):
    def test_scrub_reduces_absolute_paths(self):
        msg = "ImportError: cannot import name 'x' from 'pkg' (/private/var/tmp/sandbox-123/env/0/pkg/__init__.py)"
        self.assertEqual(surfaces.scrub(msg), "ImportError: cannot import name 'x' from 'pkg' (.../__init__.py)")
        self.assertEqual(surfaces.scrub("a/b.c:3:4: error"), "a/b.c:3:4: error")

    def test_one_file_unwraps_a_routed_directory(self):
        path = self.write("routed/pkg/spec.json", "{}")
        self.assertEqual(surfaces.one_file(os.path.join(self.tmp, "routed"), "spec"), path)
        self.write("routed/pkg/other.json", "{}")
        with self.assertRaises(surfaces.Unsupported) as ctx:
            surfaces.one_file(os.path.join(self.tmp, "routed"), "spec")
        self.assertEqual(ctx.exception.code, "input_ambiguous")

    def test_requirement_checks(self):
        self.assertTrue(surfaces.satisfies("3.20.3", ">=3.15.0,<5.0.0dev"))
        self.assertFalse(surfaces.satisfies("7.34.1", ">=3.15.0,<5.0.0dev"))
        self.assertTrue(surfaces.satisfies("1.76.0", "~=1.70"))
        self.assertTrue(surfaces.satisfies("2.0", "!=1.0"))

    def test_migration_layouts(self):
        for layout, files in (
            ("flat", ["0001_init.sql", "0002_more.sql"]),
            ("updown", ["0001_init.up.sql", "0001_init.down.sql", "0002_more.up.sql"]),
            ("prisma", ["01_init/migration.sql", "02_more/migration.sql"]),
            ("diesel", ["2024-01-01-000000_init/up.sql", "2024-01-01-000000_init/down.sql"]),
        ):
            root = os.path.join(self.tmp, layout)
            for f in files:
                self.write(os.path.join(layout, f), "SELECT 1;")
            names = [n for n, _ in surfaces.migration_units(root, "previous")]
            self.assertEqual(names, sorted({n for n in names}), layout)
            self.assertTrue(names, layout)
        self.write("mixed/0001_a.sql", "SELECT 1;")
        self.write("mixed/0002_b/migration.sql", "SELECT 1;")
        with self.assertRaises(surfaces.Unsupported) as ctx:
            surfaces.migration_units(os.path.join(self.tmp, "mixed"), "current")
        self.assertEqual(ctx.exception.code, "unsupported_migration")
        self.write("code/0001_a.py", "pass")
        with self.assertRaises(surfaces.Unsupported):
            surfaces.migration_units(os.path.join(self.tmp, "code"), "current")

    def test_templated_sql_is_unsupported(self):
        path = self.write("t.sql", "CREATE TABLE {{ prefix }}_users (id int);")
        with self.assertRaises(surfaces.Unsupported) as ctx:
            surfaces.read_sql(path, "t")
        self.assertEqual(ctx.exception.code, "template_unrendered")

    def test_layout_codes_and_widening(self):
        self.assertTrue(surfaces.type_widened("integer", "bigint"))
        self.assertTrue(surfaces.type_widened("character varying(50)", "character varying(100)"))
        self.assertFalse(surfaces.type_widened("bigint", "integer"))
        self.assertFalse(surfaces.type_widened("character varying(100)", "character varying(50)"))

    def test_catalog_diff_detects_renames_by_attribute_number(self):
        def col(t, pos, nn=False):
            return {"type": t, "not_null": nn, "default": None, "identity": "", "generated": "", "position": pos}
        old = {"relations": {"public.t": {"kind": "r", "columns": {"id": col("integer", 1, True), "event_key": col("text", 2, True)}}},
               "enums": {}, "constraints": {}, "indexes": {}, "functions": {}}
        new = json.loads(json.dumps(old))
        cols = new["relations"]["public.t"]["columns"]
        cols["data_key"] = cols.pop("event_key")
        report = surfaces.Report("migration")
        surfaces.diff_catalog(report, old, new)
        self.assertEqual([(i["code"], i["where"]) for i in report.items], [("migration.column_renamed", "public.t.event_key")])
        cols["data_key"]["position"] = 3  # DROP + ADD: a new attribute number
        report = surfaces.Report("migration")
        surfaces.diff_catalog(report, old, new)
        self.assertEqual(sorted(i["code"] for i in report.items),
                         ["migration.column_added_not_null", "migration.column_removed"])


# --------------------------------------------------------------------------
# config
# --------------------------------------------------------------------------

SCHEMA_V1 = {
    "type": "object", "additionalProperties": False, "required": ["listen"],
    "properties": {
        "listen": {"type": "string"},
        "log_level": {"enum": ["debug", "info", "warn"]},
        "upstream": {"type": "object", "additionalProperties": False, "properties": {
            "url": {"type": "string"}, "retries": {"type": "integer", "maximum": 10}}},
    },
}


class ConfigTests(Case):
    def schemas(self, mutate=None):
        cur = json.loads(json.dumps(SCHEMA_V1))
        if mutate:
            mutate(cur)
        return self.write("v1.json", SCHEMA_V1), self.write("cur.json", cur)

    @unittest.skipUnless(HAVE_TOML, "tomllib needs Python 3.11")
    def test_additive_change_is_compatible(self):
        prev, cur = self.schemas(lambda s: s["properties"].update(pool={"type": "integer"}))
        self.write("configs/a.toml", 'listen = ":80"\nlog_level = "warn"\n[upstream]\nurl = "http://x"\n')
        code, data = self.run_kit("config", prev, cur, "--format", "toml", "--configs", os.path.join(self.tmp, "configs"))
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(data["stats"]["configs"], 1)

    @unittest.skipUnless(HAVE_TOML, "tomllib needs Python 3.11")
    def test_removed_key_and_narrowed_enum_break_deployed_configs(self):
        def mutate(s):
            s["properties"]["log_level"] = {"enum": ["debug", "info"]}
            del s["properties"]["upstream"]["properties"]["retries"]
        prev, cur = self.schemas(mutate)
        self.write("configs/a.toml", 'listen = ":80"\nlog_level = "warn"\n[upstream]\nretries = 3\n')
        code, data = self.run_kit("config", prev, cur, "--format", "toml", "--configs", os.path.join(self.tmp, "configs"))
        self.assertEqual(code, 1)
        found = self.codes(data)
        self.assertIn("config.key_removed@upstream.retries", found)
        self.assertTrue(any(c.startswith("config.recorded.") and "a.toml" in c for c in found), found)

    def test_new_required_key(self):
        prev, cur = self.schemas(lambda s: (s["properties"].update(region={"type": "string"}), s["required"].append("region")))
        code, data = self.run_kit("config", prev, cur, "--static", "keys")
        self.assertEqual(code, 1)
        self.assertIn("config.key_required@region", self.codes(data))

    def test_runtime_check_and_migrated_configs(self):
        prev, cur = self.schemas()
        self.write("configs/a.json", {"listen": ":80", "log_level": "info"})
        self.write("migrated/a.json", {"listen": ":80"})
        check = "grep -q log_level {config} && { echo 'error: log_level is gone' >&2; exit 2; } || exit 0"
        code, data = self.run_kit("config", prev, cur, "--configs", os.path.join(self.tmp, "configs"),
                                  "--migrated", os.path.join(self.tmp, "migrated"), "--check-cmd", check)
        self.assertEqual(code, 1)
        self.assertEqual(self.codes(data), ["config.migrated.setting_dropped@a.json log_level",
                                            "config.runtime_rejected@a.json"])
        msg = [i["message"] for i in data["findings"] if i["code"] == "config.runtime_rejected"][0]
        self.assertIn("log_level is gone", msg)

    def test_expected_break_passes_only_for_the_named_cause(self):
        prev, cur = self.schemas(lambda s: s["properties"].pop("log_level"))
        code, data = self.run_kit("config", prev, cur, "--expect", "key_removed@log_level")
        self.assertEqual((code, data["status"]), (0, "expected_break"))
        code, data = self.run_kit("config", prev, cur, "--expect", "key_removed@listen")
        self.assertEqual((code, data["status"]), (1, "wrong_cause"))

    def test_pgconf_parsing_and_include_directive(self):
        path = self.write("pg/a.conf", "Shared_Buffers = '256MB'  # comment\nwal_level=replica\nlog_line_prefix = '%m [%p] '\n")
        self.assertEqual(surfaces.parse_config(path, "pgconf"),
                         {"shared_buffers": "256MB", "wal_level": "replica", "log_line_prefix": "%m [%p] "})
        bad = self.write("pg/b.conf", "include 'other.conf'\n")
        with self.assertRaises(surfaces.Unsupported) as ctx:
            surfaces.parse_config(bad, "pgconf")
        self.assertEqual(ctx.exception.code, "unsupported_directive")

    def test_deployed_config_invalid_for_previous_is_probe_invalid(self):
        prev, cur = self.schemas()
        self.write("configs/a.json", {"listen": 80})
        code, data = self.run_kit("config", prev, cur, "--configs", os.path.join(self.tmp, "configs"))
        self.assertEqual(code, 2)
        self.assertEqual(data["findings"][0]["code"], "config.probe_invalid")


# --------------------------------------------------------------------------
# sdk
# --------------------------------------------------------------------------

SDK_V1 = '''
import enum
VERSION_FLOOR = 3
class Color(enum.Enum):
    RED = 1
    BLUE = 2
class Client:
    def __init__(self, endpoint, timeout=10):
        self.endpoint = endpoint
    def get(self, key, *, default=None):
        return {"key": key, "endpoint": self.endpoint}
    def delete(self, key):
        return True
def connect(endpoint, timeout=10):
    return Client(endpoint, timeout)
'''

CLIENT = '''
import json, sys
import mysdk
c = mysdk.connect("db:1", timeout=5)
if sys.argv[1] == "get":
    print(json.dumps(c.get("k")))
elif sys.argv[1] == "colors":
    print(json.dumps({m.name: m.value for m in mysdk.Color}))
'''


class SdkTests(Case):
    def envs(self, current_src):
        prev = os.path.join(self.tmp, "prev")
        cur = os.path.join(self.tmp, "cur")
        self.write("prev/mysdk/__init__.py", SDK_V1)
        self.write("cur/mysdk/__init__.py", current_src)
        self.write("client/client.py", CLIENT)
        cases = self.write("cases.json", {"cases": [
            {"name": "get", "argv": ["get"], "stdout": "json_superset", "expect_exit": 0},
            {"name": "colors", "argv": ["colors"], "stdout": "json_superset", "expect_exit": 0}]})
        return prev, cur, ["--modules", "mysdk", "--client", os.path.join(self.tmp, "client"), "--cases", cases]

    def test_additive_release_is_compatible(self):
        cur = SDK_V1 + "\ndef ping():\n    return 1\n"
        cur = cur.replace("def get(self, key, *, default=None):", "def get(self, key, *, default=None, retries=0):")
        prev, cur, extra = self.envs(cur)
        code, data = self.run_kit("sdk", prev, cur, *extra)
        self.assertEqual(code, 0, data["tap"])
        self.assertGreater(data["stats"]["symbols"], 3)

    def test_api_and_runtime_breaks(self):
        cur = (SDK_V1.replace("    BLUE = 2\n", "")
               .replace("def connect(endpoint, timeout=10):", "def connect(endpoint, *, timeout=10):")
               .replace("    def delete(self, key):\n        return True\n", "")
               .replace("VERSION_FLOOR = 3", "VERSION_FLOOR = 4"))
        prev, cur, extra = self.envs(cur)
        code, data = self.run_kit("sdk", prev, cur, *extra)
        self.assertEqual(code, 1)
        found = self.codes(data)
        for want in ("sdk.enum_member_removed@mysdk.Color.BLUE", "sdk.method_removed@mysdk.Client.delete",
                     "sdk.parameter_kind_changed@mysdk.connect(timeout)", "sdk.constant_changed@mysdk.VERSION_FLOOR"):
            self.assertIn(want, found)
        self.assertTrue(any(c.startswith("sdk.runtime.") for c in found), found)

    def test_import_failure_and_invalid_previous(self):
        prev, cur, extra = self.envs("raise ImportError('needs runtime 9 at ' + __file__)\n")
        code, data = self.run_kit("sdk", prev, cur, *extra)
        self.assertEqual(code, 1)
        self.assertIn("sdk.import_failed@mysdk", self.codes(data))
        msg = [i["message"] for i in data["findings"] if i["code"] == "sdk.import_failed"][0]
        self.assertNotIn(self.tmp, msg)
        code, data = self.run_kit("sdk", cur, prev, *extra)
        self.assertEqual(code, 2)

    @unittest.skipUnless(os.environ.get("COMPAT_PYLIB"), "COMPAT_PYLIB not set")
    def test_protobuf_messages(self):
        pylib = os.environ["COMPAT_PYLIB"]
        code = ("from google.protobuf import descriptor_pb2, descriptor_pool, message_factory\n"
                "fd = descriptor_pb2.FileDescriptorProto(name='m.proto', package='m', syntax='proto3')\n"
                "msg = fd.message_type.add(name='Order')\n"
                "msg.field.add(name='id', number=1, type=9, label=1)\n"
                "msg.field.add(name='qty', number={n}, type=3, label=1)\n"
                "pool = descriptor_pool.DescriptorPool(); pool.Add(fd)\n"
                "Order = message_factory.GetMessageClass(pool.FindMessageTypeByName('m.Order'))\n")
        self.write("p/orders.py", code.format(n=2))
        self.write("c/orders.py", code.format(n=3))
        out = io.StringIO()
        rc = surfaces.main(["sdk", "--previous", os.path.join(self.tmp, "p") + os.pathsep + pylib,
                            "--current", os.path.join(self.tmp, "c") + os.pathsep + pylib, "--modules", "orders"], out)
        self.assertEqual(rc, 1, out.getvalue())
        self.assertIn("sdk.field_renumbered", out.getvalue())


# --------------------------------------------------------------------------
# abi
# --------------------------------------------------------------------------

METER_H = '''
#define METER_OK 0
#define METER_FULL {full}
typedef struct meter {{ {fields} }} meter;
int meter_add(meter *m, double v);
double {mean}(const meter *m);
'''
METER_C = '''
#include "meter.h"
int meter_add(meter *m, double v) {{ m->count++; m->total += v; return METER_OK; }}
double {mean}(const meter *m) {{ return m->count ? m->total / m->count : 0; }}
'''
CLIENT_C = '''
#include <stdio.h>
#include <stdlib.h>
#include "meter.h"
int main(int argc, char **argv) {
    meter m = {0};
    for (int i = 1; i < argc; i++) meter_add(&m, atof(argv[i]));
    printf("{\\"count\\": %d, \\"mean\\": %.2f}\\n", m.count, meter_mean(&m));
    return 0;
}
'''


@unittest.skipUnless(have_cc(), "no C compiler with nm and objdump")
class AbiTests(Case):
    def lib(self, tag, full=2, fields="int count; double total;", mean="meter_mean"):
        inc = os.path.join(self.tmp, tag, "include")
        self.write(os.path.join(tag, "include", "meter.h"), METER_H.format(full=full, fields=fields, mean=mean))
        src = self.write(os.path.join(tag, "meter.c"), METER_C.format(mean=mean))
        out = os.path.join(self.tmp, tag, "libmeter.so")
        darwin = "darwin" in subprocess.run([os.environ.get("CC", "cc"), "-dumpmachine"], capture_output=True, text=True).stdout
        link = "-Wl,-install_name,@rpath/libmeter.so.1" if darwin else "-Wl,-soname,libmeter.so.1"
        subprocess.run([os.environ.get("CC", "cc"), "-shared", "-fPIC", "-I", inc, "-o", out, link, src], check=True)
        return out, inc

    def run_abi(self, prev, cur, *extra):
        self.write("client/main.c", CLIENT_C)
        spec = self.write("spec.json", {"headers": ["meter.h"], "types": {"meter": ["count", "total"]},
                                        "constants": ["METER_OK", "METER_FULL"],
                                        "cases": [{"name": "mean", "argv": ["2", "4"], "stdout": "json_superset", "expect_exit": 0}]})
        return self.run_kit("abi", prev[0], cur[0], "--previous-headers", prev[1], "--current-headers", cur[1],
                            "--client", os.path.join(self.tmp, "client"), "--spec", spec, *extra)

    def test_identical_release_is_compatible(self):
        code, data = self.run_abi(self.lib("v1"), self.lib("v1b"))
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(data["stats"]["cases"], 1)

    def test_layout_constant_symbol_and_loader_breaks(self):
        code, data = self.run_abi(self.lib("v1"), self.lib("v2", full=3, fields="int flags; int count; double total;",
                                                           mean="meter_average"))
        self.assertEqual(code, 1)
        found = self.codes(data)
        for want in ("abi.constant_changed@METER_FULL", "abi.layout_offset_changed@offsetof(meter, count)",
                     "abi.symbol_removed@meter_mean", "abi.runtime.load_failed@mean"):
            self.assertIn(want, found)
        self.assertTrue(any(c.startswith("abi.source_incompatible@") for c in found), found)

    def test_unsupported_inputs(self):
        text = self.write("notalib.so", "not a binary")
        v1 = self.lib("v1")
        code, data = self.run_kit("abi", v1[0], text)
        self.assertEqual(code, 2)
        self.assertEqual(data["findings"][0]["code"], "abi.unsupported_binary")
        spec = self.write("cxx.json", {"language": "c++"})
        code, data = self.run_kit("abi", v1[0], v1[0], "--spec", spec)
        self.assertEqual((code, data["findings"][0]["code"]), (2, "abi.unsupported_language"))


# --------------------------------------------------------------------------
# migration
# --------------------------------------------------------------------------

@unittest.skipUnless(have_postgres(), "initdb, postgres and psql not found (set COMPAT_PG_BIN)")
class MigrationTests(Case):
    @classmethod
    def setUpClass(cls):
        try:
            cls.server = surfaces.PgServer.connect(None)
        except surfaces.Unsupported as exc:
            raise unittest.SkipTest("no private PostgreSQL server: " + exc.message)
        cls.saved = {k: os.environ.get(k) for k in ("PGHOST", "PGPORT", "PGUSER", "PGDATABASE")}
        os.environ.update({k: cls.server.env[k] for k in cls.saved})

    @classmethod
    def tearDownClass(cls):
        cls.server.close()
        for k, v in cls.saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v

    def history(self, side, files):
        for name, body in files.items():
            self.write(os.path.join(side, name), textwrap.dedent(body))
        return os.path.join(self.tmp, side)

    BASE = {"0001_init.sql": """
        CREATE TABLE account (id bigserial PRIMARY KEY, email varchar(100) NOT NULL, note text);
        CREATE TYPE status AS ENUM ('open', 'paid');
        CREATE TABLE invoice (id bigserial PRIMARY KEY, account_id bigint REFERENCES account (id),
                              total integer NOT NULL, status status NOT NULL DEFAULT 'open');
        """}
    SEED = """
        INSERT INTO account (email, note) VALUES ('A@x.io', 'vip'), ('b@x.io', NULL);
        INSERT INTO invoice (account_id, total, status) VALUES (1, 1200, 'paid'), (2, 300, 'open');
        """
    PROBES = {"probes": [
        {"name": "open invoices", "sql": "SELECT id, total FROM invoice WHERE status = $1 ORDER BY id", "params": ["open"]},
        {"name": "notes", "sql": "SELECT id, note FROM account ORDER BY id"},
        {"name": "insert account", "sql": "INSERT INTO account (email, note) VALUES ('c@x.io', 'n') RETURNING email"}]}

    def run_migration(self, new_files, *extra):
        prev = self.history("prev", self.BASE)
        cur = self.history("cur", dict(self.BASE, **new_files))
        seed = self.write("seed.sql", textwrap.dedent(self.SEED))
        probes = self.write("probes.json", self.PROBES)
        return self.run_kit("migration", prev, cur, "--seed", seed, "--probes", probes, *extra)

    def test_additive_migration_is_compatible(self):
        code, data = self.run_migration({"0002_more.sql": """
            ALTER TABLE account ADD COLUMN region text NOT NULL DEFAULT 'eu';
            ALTER TABLE invoice ALTER COLUMN total TYPE bigint;
            ALTER TYPE status ADD VALUE 'void';
            CREATE INDEX invoice_status_idx ON invoice (status);
            """})
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(self.codes(data, "warning"), ["migration.column_type_widened@public.invoice.total",
                                                       "migration.enum_value_added@public.status.void"])
        self.assertEqual(data["stats"]["seed_rows"], 4)

    def test_not_null_without_default_fails_on_existing_rows(self):
        code, data = self.run_migration({"0002_more.sql": """
            ALTER TABLE invoice ADD COLUMN currency char(3) NOT NULL;
            """})
        self.assertEqual(code, 1)
        self.assertEqual(self.codes(data), ["migration.migration_failed@0002_more"])
        self.assertIn("contains null values", data["findings"][0]["message"])

    def test_break_causes_after_upgrade(self):
        code, data = self.run_migration({"0002_more.sql": """
            ALTER TABLE account DROP COLUMN note;
            UPDATE account SET email = lower(email);
            ALTER TABLE invoice RENAME COLUMN total TO total_cents;
            """})
        self.assertEqual(code, 1)
        found = self.codes(data)
        for want in ("migration.column_removed@public.account.note", "migration.data_changed@public.account.email",
                     "migration.column_renamed@public.invoice.total", "migration.probe_failed@notes",
                     "migration.probe_failed@open invoices"):
            self.assertIn(want, found)

    def test_edited_released_migration_and_drift(self):
        prev = self.history("prev", self.BASE)
        edited = {"0001_init.sql": self.BASE["0001_init.sql"].replace("note text", "note text, flag boolean")}
        cur = self.history("cur", edited)
        code, data = self.run_kit("migration", prev, cur)
        self.assertEqual(code, 1)
        found = self.codes(data)
        self.assertIn("migration.migration_edited@0001_init", found)
        self.assertTrue(any(c.startswith("migration.schema_drift@") for c in found), found)

    def test_invalid_probe_is_unsupported(self):
        prev = self.history("prev", self.BASE)
        probes = self.write("bad.json", {"probes": [{"name": "typo", "sql": "SELECT nope FROM account"}]})
        code, data = self.run_kit("migration", prev, prev, "--probes", probes)
        self.assertEqual((code, data["findings"][0]["code"]), (2, "migration.probe_invalid"))


if __name__ == "__main__":
    unittest.main(verbosity=1)
