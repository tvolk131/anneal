"""Offline tests for the compatibility engine.

Run from the repository root:

    python3 -I stdlib/compatibility/tests/test_compat.py

Protobuf cases need the pure-Python protobuf runtime. Point COMPAT_PYLIB at a
directory holding the `google` package (scripts/next-compatibility/run.py
provides the pinned 7.34.1 wheel); they are skipped otherwise.
"""
import copy
import io
import json
import os
import shutil
import sys
import tempfile
import textwrap
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
import compat  # noqa: E402


class Case(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="compat-test-")

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def write(self, name, value, raw=False):
        path = os.path.join(self.tmp, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        mode = "wb" if isinstance(value, bytes) else "w"
        with open(path, mode) as fh:
            if raw or isinstance(value, bytes):
                fh.write(value)
            else:
                json.dump(value, fh)
        return path

    def run_kit(self, kit, previous, current, *extra):
        out = io.StringIO()
        report = os.path.join(self.tmp, "report.json")
        argv = [kit, "--previous", previous, "--current", current, "--report", report] + list(extra)
        code = compat.main(argv, out)
        with open(report) as fh:
            data = json.load(fh)
        data["tap"] = out.getvalue()
        return code, data

    def codes(self, data, severity="break"):
        return sorted({"{}@{}".format(i["code"], i["where"]) for i in data["findings"] if i["severity"] == severity})


# --------------------------------------------------------------------------
# JSON Schema
# --------------------------------------------------------------------------

ORDER_V1 = {
    "$schema": "https://json-schema.org/draft/2020-12/schema",
    "type": "object",
    "required": ["id", "amount"],
    "properties": {
        "id": {"type": "string", "maxLength": 12},
        "amount": {"type": "integer", "minimum": 0},
        "status": {"enum": ["open", "paid", "void"]},
        "note": {"type": "string"},
        "lines": {"type": "array", "items": {"$ref": "#/$defs/Line"}},
    },
    "$defs": {"Line": {"type": "object", "required": ["sku"], "properties": {"sku": {"type": "string"}}}},
}


class JsonSchemaTests(Case):
    def pair(self, mutate, *extra):
        cur = copy.deepcopy(ORDER_V1)
        mutate(cur)
        return self.run_kit("jsonschema", self.write("v1.json", ORDER_V1), self.write("v2.json", cur), *extra)

    def test_identical_is_compatible(self):
        code, data = self.pair(lambda s: None)
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(data["status"], "compatible")
        self.assertGreater(data["stats"]["witnesses"], 10)

    def test_additive_optional_property_is_compatible(self):
        code, data = self.pair(lambda s: s["properties"].update(currency={"type": "string"}))
        self.assertEqual(code, 0, data["tap"])

    def test_new_required_property_breaks_backward(self):
        def mutate(s):
            s["properties"]["currency"] = {"type": "string"}
            s["required"].append("currency")
        code, data = self.pair(mutate)
        self.assertEqual(code, 1)
        self.assertIn("jsonschema.backward.missing_required@$.currency", self.codes(data))
        self.assertIn("code: 'jsonschema.backward.missing_required'", data["tap"])

    def test_enum_value_removed_breaks_backward(self):
        code, data = self.pair(lambda s: s["properties"]["status"].update(enum=["open", "paid"]))
        self.assertEqual(self.codes(data), ["jsonschema.backward.enum_mismatch@$.status"])

    def test_enum_value_added_breaks_forward_only(self):
        code, data = self.pair(lambda s: s["properties"]["status"]["enum"].append("refunded"),
                               "--direction", "backward")
        self.assertEqual(code, 0, data["tap"])
        code, data = self.pair(lambda s: s["properties"]["status"]["enum"].append("refunded"))
        self.assertEqual(self.codes(data), ["jsonschema.forward.enum_mismatch@$.status"])

    def test_max_length_tightened(self):
        code, data = self.pair(lambda s: s["properties"]["id"].update(maxLength=8))
        self.assertIn("jsonschema.backward.string_too_long@$.id", self.codes(data))

    def test_type_widened_breaks_forward(self):
        code, data = self.pair(lambda s: s["properties"]["amount"].update(type="number"))
        self.assertEqual(self.codes(data), ["jsonschema.forward.type_mismatch@$.amount"])

    def test_closed_object_rejects_previous_extras(self):
        code, data = self.pair(lambda s: s.update(additionalProperties=False), "--direction", "backward")
        self.assertIn("jsonschema.backward.additional_property_rejected@$.compat_extra", self.codes(data))

    def test_optional_property_removed_breaks_forward_readers(self):
        code, data = self.pair(lambda s: s["properties"].pop("note"))
        self.assertEqual(self.codes(data), ["jsonschema.forward.property_removed@$.note"])

    def test_nested_ref_change(self):
        code, data = self.pair(lambda s: s["$defs"]["Line"]["properties"]["sku"].update(minLength=3))
        self.assertIn("jsonschema.backward.string_too_short@$.lines[].sku", self.codes(data))

    def test_nested_enum_addition_found_through_refs(self):
        prev = {"type": "object", "required": ["a"], "properties": {"a": {"$ref": "#/$defs/A"}}, "$defs": {
            "A": {"type": "object", "required": [k for k in "pqrstuvw"],
                  "properties": dict({k: {"type": "string"} for k in "pqrstuvw"}, z={"enum": ["x", "y"]})}}}
        cur = copy.deepcopy(prev)
        cur["$defs"]["A"]["properties"]["z"]["enum"].append("new")
        code, data = self.run_kit("jsonschema", self.write("a.json", prev), self.write("b.json", cur))
        self.assertEqual(self.codes(data), ["jsonschema.forward.enum_mismatch@$.a.z"])

    def test_recursive_schema(self):
        tree = {"$defs": {"Node": {"type": "object", "properties": {
            "name": {"type": "string"}, "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}}}}},
            "$ref": "#/$defs/Node"}
        cur = copy.deepcopy(tree)
        cur["$defs"]["Node"]["required"] = ["name"]
        code, data = self.run_kit("jsonschema", self.write("a.json", tree), self.write("b.json", cur))
        self.assertIn("jsonschema.backward.missing_required@$.name", self.codes(data))

    def test_unsupported_keyword_fails_closed(self):
        code, data = self.pair(lambda s: s.update({"if": {"required": ["note"]}}))
        self.assertEqual(code, 2)
        self.assertEqual(data["status"], "unsupported")
        self.assertIn("jsonschema.unsupported_keyword", data["tap"])

    def test_remote_ref_fails_closed(self):
        code, data = self.pair(lambda s: s["properties"].update(x={"$ref": "https://example.com/x.json"}))
        self.assertEqual(code, 2)

    def test_yaml_fails_closed(self):
        prev = self.write("v1.yaml", "type: object\n", raw=True)
        code, data = self.run_kit("jsonschema", prev, self.write("v2.json", ORDER_V1))
        self.assertEqual(code, 2)
        self.assertIn("unsupported_format", data["tap"])

    def test_expect_break_exact_cause_passes(self):
        code, data = self.pair(lambda s: s["properties"]["status"].update(enum=["open", "paid"]),
                               "--expect", "backward.enum_mismatch@$.status")
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(data["status"], "expected_break")

    def test_expect_break_wrong_cause_fails(self):
        code, data = self.pair(lambda s: s["properties"]["id"].update(maxLength=8),
                               "--expect", "backward.enum_mismatch@$.status")
        self.assertEqual(code, 1)
        self.assertEqual(data["status"], "wrong_cause")
        self.assertIn("compat.expected_break_missing", data["tap"])

    def test_expect_break_extra_cause_fails(self):
        def mutate(s):
            s["properties"]["status"]["enum"] = ["open", "paid"]
            s["properties"]["id"]["maxLength"] = 8
        code, data = self.pair(mutate, "--expect", "backward.enum_mismatch@*")
        self.assertEqual(code, 1)
        self.assertIn("unexpected cause", data["tap"])

    def test_expect_break_on_compatible_fails(self):
        code, data = self.pair(lambda s: None, "--expect", "backward.enum_mismatch")
        self.assertEqual((code, data["status"]), (1, "unexpectedly_compatible"))

    def test_expect_never_passes_unsupported(self):
        code, data = self.pair(lambda s: s.update({"not": {}}), "--expect", "*")
        self.assertEqual(code, 2)

    def test_accept_and_stale_accept(self):
        mutate = lambda s: s["properties"].pop("note")  # noqa: E731
        code, data = self.pair(mutate, "--accept", "forward.property_removed@$.note")
        self.assertEqual(code, 0, data["tap"])
        code, data = self.pair(lambda s: None, "--accept", "forward.property_removed@$.note")
        self.assertEqual(code, 1)
        self.assertIn("compat.stale_accept@forward.property_removed@$.note", self.codes(data))

    def test_recorded_samples(self):
        os.makedirs(os.path.join(self.tmp, "samples"))
        self.write("samples/a.json", {"id": "o-1", "amount": 5, "status": "void", "legacy": [1]})
        cur = copy.deepcopy(ORDER_V1)
        cur["properties"]["legacy"] = {"type": "string"}
        code, data = self.run_kit("jsonschema", self.write("v1.json", ORDER_V1), self.write("v2.json", cur),
                                  "--previous-samples", os.path.join(self.tmp, "samples"), "--direction", "backward")
        self.assertIn("jsonschema.backward.type_mismatch@$.legacy", self.codes(data))
        self.assertEqual(data["stats"]["previous_samples"], 1)

    def test_invalid_sample_fails_closed(self):
        self.write("bad/a.json", {"id": 3})
        code, data = self.run_kit("jsonschema", self.write("v1.json", ORDER_V1), self.write("v2.json", ORDER_V1),
                                  "--previous-samples", os.path.join(self.tmp, "bad"))
        self.assertEqual(code, 2)
        self.assertIn("probe_invalid", data["tap"])

    def test_witness_unavailable_fails_closed(self):
        schema = {"type": "string", "pattern": "^[0-9a-f]{32}$"}
        code, data = self.run_kit("jsonschema", self.write("a.json", schema), self.write("b.json", schema))
        self.assertEqual(code, 2)
        self.assertIn("witness_unavailable", data["tap"])
        schema["examples"] = ["0" * 32]
        code, data = self.run_kit("jsonschema", self.write("a.json", schema), self.write("b.json", schema))
        self.assertEqual(code, 0, data["tap"])

    def test_nullable_any_of_reports_branch_cause(self):
        prev = {"type": "object", "properties": {"x": {"anyOf": [{"type": "string", "maxLength": 5}, {"type": "null"}]}}}
        cur = copy.deepcopy(prev)
        cur["properties"]["x"]["anyOf"][0]["maxLength"] = 2
        code, data = self.run_kit("jsonschema", self.write("a.json", prev), self.write("b.json", cur), "--direction", "backward")
        self.assertIn("jsonschema.backward.string_too_long@$.x", self.codes(data))


# --------------------------------------------------------------------------
# OpenAPI
# --------------------------------------------------------------------------


def spec(**overrides):
    base = {
        "openapi": "3.1.0",
        "info": {"title": "t", "version": "1"},
        "paths": {
            "/items/{item_id}": {
                "get": {
                    "parameters": [
                        {"name": "item_id", "in": "path", "required": True, "schema": {"type": "integer"}},
                        {"name": "verbose", "in": "query", "schema": {"type": "boolean"}},
                    ],
                    "responses": {"200": {"description": "ok", "content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/Item"}}}},
                        "404": {"description": "missing"}},
                }
            },
            "/items": {
                "post": {
                    "requestBody": {"required": True, "content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/ItemCreate"}}}},
                    "responses": {"201": {"description": "created", "content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/Item"}}}}},
                }
            },
            "/health": {"get": {"responses": {"200": {"description": "ok"}}}},
        },
        "components": {"schemas": {
            "Item": {"type": "object", "required": ["id", "title"], "properties": {
                "id": {"type": "integer"}, "title": {"type": "string"},
                "description": {"anyOf": [{"type": "string"}, {"type": "null"}]}}},
            "ItemCreate": {"type": "object", "required": ["title"], "properties": {
                "title": {"type": "string", "maxLength": 255},
                "description": {"anyOf": [{"type": "string"}, {"type": "null"}]}}},
        }},
    }
    for path, value in overrides.items():
        node = base
        keys = path.split(".")
        for k in keys[:-1]:
            node = node[k]
        if value is None:
            node.pop(keys[-1])
        else:
            node[keys[-1]] = value
    return base


class OpenApiTests(Case):
    def pair(self, cur, *extra, prev=None):
        return self.run_kit("openapi", self.write("prev.json", prev or spec()), self.write("cur.json", cur), *extra)

    def test_identical_is_compatible(self):
        code, data = self.pair(spec())
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(data["stats"]["previous_operations"], 3)

    def test_added_operation_and_optional_field_are_compatible(self):
        cur = spec()
        cur["paths"]["/items/{item_id}"]["delete"] = {"responses": {"204": {"description": "gone"}}}
        cur["components"]["schemas"]["Item"]["properties"]["tags"] = {"type": "array", "items": {"type": "string"}}
        cur["components"]["schemas"]["ItemCreate"]["properties"]["tags"] = {"type": "array", "items": {"type": "string"}}
        code, data = self.pair(cur)
        self.assertEqual(code, 0, data["tap"])

    def test_operation_removed(self):
        cur = spec()
        del cur["paths"]["/health"]
        code, data = self.pair(cur)
        self.assertEqual(self.codes(data), ["openapi.operation_removed@GET /health"])

    def test_path_parameter_rename_is_not_removal(self):
        cur = spec()
        cur["paths"]["/items/{id}"] = cur["paths"].pop("/items/{item_id}")
        cur["paths"]["/items/{id}"]["get"]["parameters"][0]["name"] = "id"
        code, data = self.pair(cur)
        self.assertEqual(code, 0, data["tap"])

    def test_required_query_parameter_added(self):
        cur = spec()
        cur["paths"]["/items/{item_id}"]["get"]["parameters"].append(
            {"name": "tenant", "in": "query", "required": True, "schema": {"type": "string"}})
        code, data = self.pair(cur)
        self.assertEqual(self.codes(data), ["openapi.request.parameter_added_required@GET /items/{item_id} query parameter tenant"])

    def test_parameter_type_narrowed(self):
        cur = spec()
        cur["paths"]["/items/{item_id}"]["get"]["parameters"][1]["schema"] = {"type": "string", "enum": ["yes"]}
        code, data = self.pair(cur)
        self.assertIn("openapi.request.type_mismatch@GET /items/{item_id} query parameter verbose $", self.codes(data))

    def test_renamed_response_property(self):
        cur = spec()
        props = cur["components"]["schemas"]["Item"]["properties"]
        props["details"] = props.pop("description")
        code, data = self.pair(cur)
        self.assertEqual(self.codes(data), [
            "openapi.response.property_removed@GET /items/{item_id} response 200 application/json $.description",
            "openapi.response.property_removed@POST /items response 201 application/json $.description",
        ])

    def test_request_body_new_required_field(self):
        cur = spec()
        create = cur["components"]["schemas"]["ItemCreate"]
        create["properties"]["owner"] = {"type": "string"}
        create["required"] = ["title", "owner"]
        code, data = self.pair(cur)
        self.assertEqual(self.codes(data), ["openapi.request.missing_required@POST /items request application/json $.owner"])

    def test_response_required_field_dropped(self):
        cur = spec()
        cur["components"]["schemas"]["Item"]["required"] = ["id"]
        code, data = self.pair(cur)
        self.assertIn("openapi.response.missing_required@GET /items/{item_id} response 200 application/json $.title",
                      self.codes(data))

    def test_success_status_added(self):
        cur = spec()
        cur["paths"]["/health"]["get"]["responses"]["202"] = {"description": "later"}
        code, data = self.pair(cur)
        self.assertEqual(self.codes(data), ["openapi.response.success_status_added@GET /health response 202"])

    def test_security_added(self):
        cur = spec()
        cur["paths"]["/health"]["get"]["security"] = [{"bearer": []}]
        code, data = self.pair(cur)
        self.assertEqual(self.codes(data), ["openapi.security_added@GET /health"])

    def test_openapi_30_nullable(self):
        prev = spec(openapi="3.0.3")
        prev["components"]["schemas"]["Item"]["properties"]["description"] = {"type": "string"}
        cur = copy.deepcopy(prev)
        code, data = self.pair(cur, prev=prev)
        self.assertEqual(code, 0, data["tap"])
        cur["components"]["schemas"]["Item"]["properties"]["description"] = {"type": "string", "nullable": True}
        code, data = self.pair(cur, prev=prev)
        self.assertIn("openapi.response.type_mismatch@POST /items response 201 application/json $.description",
                      self.codes(data))

    def test_unsupported_inputs_fail_closed(self):
        for cur in (dict(spec(), openapi="2.0"), dict(spec(), webhooks={"x": {}})):
            code, data = self.pair(cur)
            self.assertEqual(code, 2, data["tap"])
        cur = spec()
        cur["paths"]["/health"]["get"]["callbacks"] = {"cb": {}}
        self.assertEqual(self.pair(cur)[0], 2)
        cur = spec()
        cur["paths"]["/health"]["get"]["parameters"] = [{"name": "q", "in": "query", "content": {}}]
        self.assertEqual(self.pair(cur)[0], 2)

    # ---- live replay --------------------------------------------------------

    APP = textwrap.dedent('''
        import json
        ITEMS = {1: {"id": 1, "title": "Desk", "description": None}}
        RENAME = __RENAME__
        STATUS = "__STATUS__"

        def app(environ, start_response):
            method, path = environ["REQUEST_METHOD"], environ["PATH_INFO"]
            if method == "GET" and path.startswith("/items/"):
                item = ITEMS.get(int(path.rsplit("/", 1)[1]))
                if item is None:
                    start_response("404 Not Found", [])
                    return [b""]
                body = dict(item)
                if RENAME:
                    body["details"] = body.pop("description")
                    body.pop("title")
                start_response(STATUS, [("Content-Type", "application/json")])
                return [json.dumps(body).encode()]
            start_response("404 Not Found", [])
            return [b""]
    ''')

    def app(self, name, rename=False, status="200 OK"):
        return self.write(name, self.APP.replace("__RENAME__", repr(rename)).replace("__STATUS__", status), raw=True)

    def live(self, current_app, probes=None, prev_app=None):
        probes = probes or {"exchanges": [
            {"name": "get item", "method": "GET", "path": "/items/1", "expect_status": 200},
            {"name": "missing item", "method": "GET", "path": "/items/9", "expect_status": 404},
        ]}
        return self.pair(spec(), "--probes", self.write("probes.json", probes),
                         "--previous-app", prev_app or self.app("v1/app.py"), "--current-app", current_app)

    def test_live_replay_compatible(self):
        code, data = self.live(self.app("v2/app.py"))
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(data["stats"]["live_exchanges"], 2)

    def test_live_replay_detects_behavioral_break(self):
        code, data = self.live(self.app("v2/app.py", rename=True))
        found = self.codes(data)
        self.assertIn("openapi.live.missing_required@live get item $.title", found)
        self.assertIn("openapi.live.property_missing@live get item $.description", found)
        self.assertIn("openapi.live.current_spec_drift@live get item $.title", found)

    def test_live_replay_status_change(self):
        code, data = self.live(self.app("v2/app.py", status="202 Accepted"))
        self.assertIn("openapi.live.status_changed@live get item", self.codes(data))

    def test_live_probe_must_hold_on_previous(self):
        code, data = self.live(self.app("v2/app.py"), prev_app=self.app("v1/app.py", rename=True))
        self.assertEqual(code, 2)
        self.assertIn("probe_invalid", data["tap"])
        code, data = self.live(self.app("v2/app.py"), probes={"exchanges": [
            {"name": "wrong recording", "method": "GET", "path": "/items/1", "expect_status": 201}]})
        self.assertEqual(code, 2)
        code, data = self.live(self.app("v2/app.py"), probes={"exchanges": [
            {"name": "unknown route", "method": "GET", "path": "/nope"}]})
        self.assertEqual(code, 2)
        code, data = self.live(self.app("v2/app.py"), probes={"exchanges": [
            {"name": "typo", "method": "GET", "path": "/items/1", "expect_stauts": 200}]})
        self.assertEqual(code, 2)
        self.assertIn("unknown exchange keys", data["tap"])


# --------------------------------------------------------------------------
# CLI
# --------------------------------------------------------------------------

TOOL = textwrap.dedent('''
    import json, sys
    VERSION = "__VERSION__"
    args = sys.argv[1:]
    if args == ["--version"]:
        print("inv " + VERSION)
    elif args[:1] == ["list"]:
        rows = [{"sku": "a", "qty": 3}]
        if "--json" in args:
            print(json.dumps({"items": rows, "count": len(rows)} if VERSION != "3" else {"rows": rows}))
        else:
            for r in rows:
                print("{sku}\\t{qty}".format(**r))
    elif args[:1] == ["sleep"]:
        import time; time.sleep(5)
    else:
        sys.stderr.write("unknown command\\n")
        sys.exit(2 if VERSION != "4" else 0)
''')


class CliTests(Case):
    CASES = {"interpreter": [sys.executable, "-I"], "timeout_seconds": 2, "cases": [
        {"name": "list json", "argv": ["list", "--json"], "stdout": "json_superset", "expect_exit": 0},
        {"name": "list text", "argv": ["list"]},
        {"name": "bad command", "argv": ["frobnicate"], "stdout": "ignore", "expect_exit": 2},
    ]}

    def tool(self, name, version):
        return self.write(name, TOOL.replace("__VERSION__", version), raw=True)

    def pair(self, version, cases=None):
        return self.run_kit("cli", self.tool("v1/inv", "1"), self.tool("v2/inv", version),
                            "--cases", self.write("cases.json", cases or self.CASES))

    def test_compatible(self):
        code, data = self.pair("2")
        self.assertEqual(code, 0, data["tap"])
        self.assertEqual(data["stats"]["cases"], 3)

    def test_json_field_removed(self):
        code, data = self.pair("3")
        self.assertEqual(self.codes(data), ["cli.json_field_removed@list json $.count",
                                            "cli.json_field_removed@list json $.items"])

    def test_exit_changed(self):
        code, data = self.pair("4")
        self.assertEqual(self.codes(data), ["cli.exit_changed@bad command"])

    def test_expect_exit_must_hold_on_previous(self):
        cases = copy.deepcopy(self.CASES)
        cases["cases"][2]["expect_exit"] = 1
        code, data = self.pair("2", cases)
        self.assertEqual(code, 2)

    def test_timeout_of_previous_is_invalid_probe(self):
        cases = copy.deepcopy(self.CASES)
        cases["cases"] = [{"name": "slow", "argv": ["sleep"]}]
        code, data = self.pair("2", cases)
        self.assertEqual(code, 2)

    def test_unknown_mode_fails_closed(self):
        cases = copy.deepcopy(self.CASES)
        cases["cases"][0]["stdout"] = "fuzzy"
        self.assertEqual(self.pair("2", cases)[0], 2)


# --------------------------------------------------------------------------
# Protobuf
# --------------------------------------------------------------------------

PYLIB = os.environ.get("COMPAT_PYLIB")


def have_protobuf():
    if PYLIB and os.path.isdir(os.path.join(PYLIB, "google")):
        return True
    try:
        import google.protobuf  # noqa: F401
        return True
    except ImportError:
        return False


@unittest.skipUnless(have_protobuf(), "set COMPAT_PYLIB to a directory holding google.protobuf")
class ProtobufTests(Case):
    @classmethod
    def setUpClass(cls):
        compat.load_protobuf(PYLIB)
        from google.protobuf import descriptor_pb2
        cls.pb = descriptor_pb2

    def fds(self, mutate=None, syntax="proto3"):
        pb = self.pb
        F = pb.FieldDescriptorProto
        f = pb.FileDescriptorProto(name="orders.proto", package="shop.v1", syntax=syntax)
        e = f.enum_type.add(name="Status")
        for n, name in enumerate(["STATUS_UNSPECIFIED", "STATUS_OPEN", "STATUS_PAID"]):
            e.value.add(name=name, number=n)
        m = f.message_type.add(name="Order")
        for name, num, typ, label, tname in [
            ("id", 1, F.TYPE_STRING, F.LABEL_OPTIONAL, ""),
            ("amount_cents", 2, F.TYPE_INT64, F.LABEL_OPTIONAL, ""),
            ("skus", 3, F.TYPE_STRING, F.LABEL_REPEATED, ""),
            ("status", 4, F.TYPE_ENUM, F.LABEL_OPTIONAL, ".shop.v1.Status"),
            ("lines", 5, F.TYPE_MESSAGE, F.LABEL_REPEATED, ".shop.v1.Line"),
        ]:
            fld = m.field.add(name=name, number=num, type=typ, label=label, json_name=self.camel(name))
            if tname:
                fld.type_name = tname
        line = f.message_type.add(name="Line")
        line.field.add(name="sku", number=1, type=F.TYPE_STRING, label=F.LABEL_OPTIONAL, json_name="sku")
        line.field.add(name="qty", number=2, type=F.TYPE_INT32, label=F.LABEL_OPTIONAL, json_name="qty")
        req = f.message_type.add(name="GetOrderRequest")
        req.field.add(name="id", number=1, type=F.TYPE_STRING, label=F.LABEL_OPTIONAL, json_name="id")
        svc = f.service.add(name="Orders")
        svc.method.add(name="GetOrder", input_type=".shop.v1.GetOrderRequest", output_type=".shop.v1.Order")
        if mutate:
            mutate(f, F)
        return self.write("{}.binpb".format(id(f)), pb.FileDescriptorSet(file=[f]).SerializeToString())

    @staticmethod
    def camel(name):
        head, *rest = name.split("_")
        return head + "".join(p.title() for p in rest)

    def field(self, f, msg, name):
        m = next(x for x in f.message_type if x.name == msg)
        return next(x for x in m.field if x.name == name), m

    def pair(self, mutate, *extra):
        args = list(extra) + (["--pylib", PYLIB] if PYLIB else [])
        return self.run_kit("protobuf", self.fds(), self.fds(mutate), *args)

    def test_identical(self):
        code, data = self.pair(None)
        self.assertEqual(code, 0, data["tap"])
        self.assertGreaterEqual(data["stats"]["wire_round_trips"], 6)

    def test_additive_field_enum_value_and_method(self):
        def mutate(f, F):
            f.message_type[0].field.add(name="currency", number=6, type=F.TYPE_STRING,
                                        label=F.LABEL_OPTIONAL, json_name="currency")
            f.enum_type[0].value.add(name="STATUS_REFUNDED", number=3)
            f.service[0].method.add(name="Refund", input_type=".shop.v1.GetOrderRequest", output_type=".shop.v1.Order")
        code, data = self.pair(mutate)
        self.assertEqual(code, 0, data["tap"])

    def test_wire_type_change(self):
        def mutate(f, F):
            self.field(f, "Order", "amount_cents")[0].type = F.TYPE_STRING
        code, data = self.pair(mutate)
        found = self.codes(data)
        self.assertIn("protobuf.field_wire_type_changed@shop.v1.Order.amount_cents", found)
        self.assertTrue(any(c.startswith("protobuf.backward.wire_") for c in found), found)

    def test_int32_widening_truncates_forward(self):
        def mutate(f, F):
            self.field(f, "Line", "qty")[0].type = F.TYPE_INT64
        code, data = self.pair(mutate)
        self.assertEqual(self.codes(data), ["protobuf.forward.wire_value_mismatch@shop.v1.Line.qty"])
        self.assertIn("protobuf.field_type_changed@shop.v1.Line.qty", self.codes(data, "warning"))

    def test_renumber_without_reservation(self):
        def mutate(f, F):
            self.field(f, "Order", "skus")[0].number = 9
        code, data = self.pair(mutate)
        self.assertEqual(self.codes(data), ["protobuf.backward.wire_value_lost@shop.v1.Order.skus",
                                            "protobuf.field_removed_unreserved@shop.v1.Order.skus",
                                            "protobuf.forward.wire_value_lost@shop.v1.Order.skus"])

    def test_reserved_removal_is_compatible(self):
        def mutate(f, F):
            fld, m = self.field(f, "Order", "skus")
            m.field.remove(fld)
            m.reserved_range.add(start=3, end=4)
            m.reserved_name.append("skus")
        code, data = self.pair(mutate)
        self.assertEqual(code, 0, data["tap"])
        self.assertIn("protobuf.field_removed_reserved@shop.v1.Order.skus", self.codes(data, "warning"))

    def test_rename_breaks_json_rules_only(self):
        def mutate(f, F):
            fld = self.field(f, "Order", "id")[0]
            fld.name, fld.json_name = "order_id", "orderId"
        code, data = self.pair(mutate)
        self.assertEqual(self.codes(data), ["protobuf.field_renamed@shop.v1.Order.id"])
        code, data = self.pair(mutate, "--rules", "wire")
        self.assertEqual(code, 0, data["tap"])

    def test_enum_value_and_method_removed(self):
        def mutate(f, F):
            del f.enum_type[0].value[2]
            del f.service[0].method[0]
        code, data = self.pair(mutate)
        found = self.codes(data)
        self.assertIn("protobuf.enum_value_removed@shop.v1.Status.STATUS_PAID", found)
        self.assertIn("protobuf.method_removed@shop.v1.Orders/GetOrder", found)

    def test_proto2_closed_enum_addition_is_forward_break(self):
        def mutate(f, F):
            f.enum_type[0].value.add(name="STATUS_REFUNDED", number=3)
        args = ["--pylib", PYLIB] if PYLIB else []
        code, data = self.run_kit("protobuf", self.fds(syntax="proto2"), self.fds(mutate, syntax="proto2"), *args)
        self.assertIn("protobuf.forward.wire_value_mismatch@shop.v1.Order.status", self.codes(data))

    def test_editions_fail_closed(self):
        args = ["--pylib", PYLIB] if PYLIB else []
        code, data = self.run_kit("protobuf", self.fds(), self.fds(syntax="editions"), *args)
        self.assertEqual(code, 2)

    def test_garbage_fails_closed(self):
        args = ["--pylib", PYLIB] if PYLIB else []
        code, data = self.run_kit("protobuf", self.fds(), self.write("junk.binpb", b"\xff\xff\xff"), *args)
        self.assertEqual(code, 2)


if __name__ == "__main__":
    unittest.main(verbosity=1)
