"""Consumer-owned backward compatibility test macros.

Drop-in kit: copy this directory into the consuming workspace (default
package `//compat`) and load the macros from there:

    load("//compat:compat.bzl", "openapi_compat_test")

Every macro compares exactly two inputs, `previous` and `current`, given as
absolute labels of targets that provide one file (a `filegroup` of a released
snapshot, a `genrule` that renders the current contract, an `http_file` of a
pinned upstream release). Producers never list their consumers: the consumer
owns the test, the previous snapshot and any recorded probes.

Common attributes:

  expect_break  ["code[@where]", ...] glob rules. The test passes only when the
                versions are incompatible for exactly these causes. Any other
                break, a missing expected break, or unsupported input fails.
  accept        ["code[@where]", ...] acknowledged breaks. A rule that no
                longer matches a break fails the test, so waivers cannot rot.
  kit           Package the kit was copied into. Default "//compat".

Exit codes of the engine: 0 compatible, 1 incompatible, 2 unsupported input or
invalid probe (fail closed). Results are TAP with a stable `code` per finding.
"""

def _quote(value):
    return "'" + value.replace("'", "'\"'\"'") + "'"

def _rules(flag, values):
    return "".join([" {} {}".format(flag, _quote(v)) for v in values])

def _check_label(attr, value):
    if type(value) != "string" or not value.startswith("//"):
        fail("{}: expected an absolute label such as \"//api:released\", got {}".format(attr, value))

def _compat_test(name, kit, kind, inputs, args, expect_break, accept, toolchains, deterministic, timeout_ms):
    deps = {kit + ":engine": "compat_kit/compat.py"}
    for attr, label, dest in inputs:
        if label != None:
            _check_label(attr, label)
            if label in deps:
                fail("{}: {} is routed twice; use distinct targets".format(name, label))
            deps[label] = dest
    if expect_break and accept:
        fail("{}: use either expect_break or accept, not both".format(name))
    cmd = "python3 -I compat_kit/compat.py {kind}{args}{expect}{accept}".format(
        kind = kind,
        args = args,
        expect = _rules("--expect", expect_break),
        accept = _rules("--accept", accept),
    )
    kwargs = {}
    if timeout_ms != None:
        kwargs["timeout_ms"] = timeout_ms
    command_test(
        name = name,
        deps = deps,
        toolchains = ["python"] + toolchains,
        cmd = cmd,
        deterministic = deterministic,
        **kwargs
    )

def json_schema_compat_test(
        name,
        previous,
        current,
        direction = "full",
        pointer = None,
        previous_samples = None,
        current_samples = None,
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        deterministic = True,
        timeout_ms = None):
    """JSON Schema compatibility between two schema documents.

    direction: "backward" (current readers accept previous data), "forward"
    (previous readers accept current data) or "full" (both).
    pointer: JSON pointer of the schema inside both documents, e.g. "/$defs/Order".
    previous_samples / current_samples: labels of recorded instances (a file or
    a filegroup of *.json) that each version's writers actually produced.
    """
    args = " --previous compat_in/previous.json --current compat_in/current.json --direction " + direction
    if pointer:
        args += " --pointer " + _quote(pointer)
    if previous_samples:
        args += " --previous-samples compat_in/previous_samples"
    if current_samples:
        args += " --current-samples compat_in/current_samples"
    _compat_test(
        name,
        kit,
        "jsonschema",
        [
            ("previous", previous, "compat_in/previous.json"),
            ("current", current, "compat_in/current.json"),
            ("previous_samples", previous_samples, "compat_in/previous_samples"),
            ("current_samples", current_samples, "compat_in/current_samples"),
        ],
        args,
        expect_break,
        accept,
        toolchains,
        deterministic,
        timeout_ms,
    )

def openapi_compat_test(
        name,
        previous,
        current,
        probes = None,
        previous_app = None,
        current_app = None,
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        deterministic = True,
        timeout_ms = None):
    """OpenAPI 3.0/3.1 (JSON) compatibility for clients built from `previous`.

    Requests: everything a previous client may send must still be accepted.
    Responses: everything the current server may return must still be accepted
    by previous clients, and declared response properties must not disappear.

    probes: label of recorded old-client exchanges ({"exchanges": [...]}) that
    are replayed in-process against `previous_app` and `current_app` (labels of
    single-module WSGI apps exposing `app`). The previous app must satisfy the
    previous spec for every exchange, or the probe is rejected as invalid.
    """
    args = " --previous compat_in/previous.json --current compat_in/current.json"
    if probes:
        args += " --probes compat_in/probes.json --previous-app compat_in/previous_app --current-app compat_in/current_app"
    _compat_test(
        name,
        kit,
        "openapi",
        [
            ("previous", previous, "compat_in/previous.json"),
            ("current", current, "compat_in/current.json"),
            ("probes", probes, "compat_in/probes.json"),
            ("previous_app", previous_app, "compat_in/previous_app"),
            ("current_app", current_app, "compat_in/current_app"),
        ],
        args,
        expect_break,
        accept,
        toolchains,
        deterministic,
        timeout_ms,
    )

def cli_compat_test(
        name,
        previous,
        current,
        cases,
        interpreter = "",
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        deterministic = True,
        timeout_ms = None):
    """Run recorded invocations against the previous and current executable.

    cases: label of {"cases": [{"name", "argv", "stdin", "env", "stdout",
    "expect_exit", "exit"}]} where stdout is "exact", "json_superset",
    "lines_superset" or "ignore". The previous executable must satisfy each
    case's `expect_exit`, or the probe is rejected as invalid.
    interpreter: prefix such as "python3 -I" for script executables; add the
    matching toolchain to `toolchains` when it is not python.
    """
    args = " --previous compat_in/previous/tool --current compat_in/current/tool --cases compat_in/cases.json"
    if interpreter:
        args += " --interpreter " + _quote(interpreter)
    _compat_test(
        name,
        kit,
        "cli",
        [
            ("previous", previous, "compat_in/previous/tool"),
            ("current", current, "compat_in/current/tool"),
            ("cases", cases, "compat_in/cases.json"),
        ],
        args,
        expect_break,
        accept,
        toolchains,
        deterministic,
        timeout_ms,
    )

def protobuf_compat_test(
        name,
        previous,
        current,
        runtime,
        direction = "full",
        rules = "wire_json",
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        deterministic = True,
        timeout_ms = None):
    """Protobuf compatibility between two FileDescriptorSets.

    previous / current: labels of binary descriptor sets (see
    `protobuf_descriptor_set`). runtime: label of a tree holding the pure-Python
    `google` package (for example an `http_archive` of the protobuf wheel).
    rules: "wire" (binary wire only) or "wire_json" (also ProtoJSON names).
    Static checks plus cross-version round trips: previous writer -> current
    reader ("backward") and current writer -> previous reader ("forward").
    """
    args = " --previous compat_in/previous.binpb --current compat_in/current.binpb --pylib compat_in/pylib --direction {} --rules {}".format(direction, rules)
    _compat_test(
        name,
        kit,
        "protobuf",
        [
            ("previous", previous, "compat_in/previous.binpb"),
            ("current", current, "compat_in/current.binpb"),
            ("runtime", runtime, "compat_in/pylib"),
        ],
        args,
        expect_break,
        accept,
        toolchains,
        deterministic,
        timeout_ms,
    )

def protobuf_descriptor_set(name, srcs, protoc, include = ".", out = None):
    """Compile `srcs` with a pinned protoc into one self-contained descriptor set.

    protoc: label of a tree holding `bin/protoc` (an `http_archive` of an
    official protoc release). `include` is the import root relative to the
    package; `srcs` are package-relative paths.
    """
    out = out or name + ".binpb"
    rel = [s[len(include) + 1:] if include != "." else s for s in srcs]
    genrule(
        name = name,
        srcs = srcs,
        deps = {protoc: "protoc"},
        outs = [out],
        cmd = """set -eu
bin=protoc/bin/protoc
[ -f "$bin" ] || bin=protoc/protoc/bin/protoc
cp "$bin" ./.protoc && chmod 755 ./.protoc
./.protoc -I {inc} --include_imports --descriptor_set_out={out} {rel}
rm -f ./.protoc
""".format(inc = include, out = out, rel = " ".join(rel)),
        deterministic = True,
    )

# --------------------------------------------------------------------------
# Released-artifact kits (engine: surfaces.py): migrated databases, native
# ABI, generated SDKs and configuration formats. Same exit codes, TAP output,
# expect_break and accept rules as the kits above.
# --------------------------------------------------------------------------

def _route(attr, value, dest, deps):
    """Route a label (or {label: relative path}) under `dest`. Returns True if routed."""
    if value == None:
        return False
    if type(value) == "dict":
        for label, rel in value.items():
            _check_label(attr, label)
            if label in deps:
                fail("{}: {} is routed twice; use distinct targets".format(attr, label))
            deps[label] = dest + "/" + rel
        return True
    _check_label(attr, value)
    if value in deps:
        fail("{}: {} is routed twice; use distinct targets".format(attr, value))
    deps[value] = dest
    return True

def _surface_test(name, kit, kind, deps, args, expect_break, accept, toolchains, deterministic, timeout_ms, services = [], env = {}):
    all_deps = {kit + ":engine": "compat_kit/compat.py", kit + ":surfaces": "compat_kit/surfaces.py"}
    for label, dest in deps.items():
        if label in all_deps:
            fail("{}: {} is routed twice; use distinct targets".format(name, label))
        all_deps[label] = dest
    if expect_break and accept:
        fail("{}: use either expect_break or accept, not both".format(name))
    cmd = "python3 -I compat_kit/surfaces.py {kind}{args}{expect}{accept}".format(
        kind = kind,
        args = args,
        expect = _rules("--expect", expect_break),
        accept = _rules("--accept", accept),
    )
    kwargs = {}
    if timeout_ms != None:
        kwargs["timeout_ms"] = timeout_ms
    if services:
        # Service-backed tests always run (Anneal never caches them).
        kwargs["services"] = services
    else:
        kwargs["deterministic"] = deterministic
    if env:
        kwargs["env"] = env
    command_test(
        name = name,
        deps = all_deps,
        toolchains = ["python"] + [t for t in toolchains if t != "python"],
        cmd = cmd,
        **kwargs
    )

def migration_compat_test(
        name,
        previous,
        current,
        server,
        seed = None,
        seed_after = None,
        probes = None,
        schemas = ["public"],
        ignore = [],
        fresh_install = True,
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        timeout_ms = None):
    """PostgreSQL migrations upgraded over existing data, judged by old clients.

    previous / current: the released and the current migration history. Each
    is a label of a tree (flat *.sql, golang-migrate *.up.sql, Diesel
    <dir>/up.sql or Prisma <dir>/migration.sql), or {label: "relative/path"}
    to assemble one from pinned files (for example `http_file`s of a tagged
    upstream release).
    server: absolute label of a `service(preset = "postgres")` target.
    seed: SQL file or tree of rows that existed before the upgrade. It loads
    after `seed_after` (a previous migration name; default the last one).
    probes: {"probes": [{name, sql, params, rows, ordered}]} recorded
    old-client queries, run in rolled-back transactions before and after.
    """
    deps = {}
    _route("previous", previous, "compat_in/previous", deps)
    _route("current", current, "compat_in/current", deps)
    _check_label("server", server)
    service_name = server.split(":")[-1] if ":" in server else server.split("/")[-1]
    args = " --previous compat_in/previous --current compat_in/current --service " + _quote(service_name)
    if _route("seed", seed, "compat_in/seed", deps):
        args += " --seed compat_in/seed"
    if seed_after:
        args += " --seed-after " + _quote(seed_after)
    if _route("probes", probes, "compat_in/probes.json", deps):
        args += " --probes compat_in/probes.json"
    args += " --schemas " + _quote(",".join(schemas))
    if ignore:
        args += " --ignore " + _quote(",".join(ignore))
    if not fresh_install:
        args += " --no-fresh"
    _surface_test(name, kit, "migration", deps, args, expect_break, accept, ["postgres"] + toolchains,
                  False, timeout_ms, services = [server])

def abi_compat_test(
        name,
        previous,
        current,
        previous_headers = None,
        current_headers = None,
        client = None,
        spec = None,
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        deterministic = True,
        timeout_ms = None):
    """C shared library ABI, judged by an old client built against `previous`.

    previous / current: labels of one shared library each (ELF or Mach-O).
    previous_headers / current_headers: include trees of each release.
    client: old client C sources (file or tree). The kit builds them against
    the previous headers and library, then checks imported symbols, recompiles
    them against the current headers, and runs `spec.cases` with each library.
    spec: {"headers", "types": {type: [fields]}, "constants", "cflags",
    "ldflags", "cases", "timeout_seconds"}.
    """
    deps = {}
    _route("previous", previous, "compat_in/previous_lib", deps)
    _route("current", current, "compat_in/current_lib", deps)
    args = " --previous compat_in/previous_lib --current compat_in/current_lib"
    if _route("previous_headers", previous_headers, "compat_in/previous_headers", deps):
        args += " --previous-headers compat_in/previous_headers"
    if _route("current_headers", current_headers, "compat_in/current_headers", deps):
        args += " --current-headers compat_in/current_headers"
    if _route("client", client, "compat_in/client", deps):
        args += " --client compat_in/client"
    if _route("spec", spec, "compat_in/spec.json", deps):
        args += " --spec compat_in/spec.json"
    _surface_test(name, kit, "abi", deps, args, expect_break, accept, ["rust"] + toolchains, deterministic, timeout_ms)

def sdk_compat_test(
        name,
        previous,
        current,
        modules = [],
        client = None,
        cases = None,
        env = {},
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        deterministic = True,
        timeout_ms = None):
    """Two Python import environments: a generated SDK plus its runtime.

    previous / current: lists of import roots. Each item is a label (an
    `http_archive` of a wheel; a single directory wrapping a `.dist-info` is
    unwrapped; `protobuf_python_sdk` output) or {label: "subdir"} for a tree
    whose import root is below its top (for example "src" of a checkout). A label may appear in both
    lists, for example the same SDK on two runtimes.
    modules: modules whose public API is compared (functions, classes, enums,
    protobuf messages and enum values).
    client / cases: the old client program (file, or tree with client.py) and
    recorded invocations run in both environments.
    env: extra environment for every interpreter run.
    """
    deps = {}
    sides = {}
    roots = {}
    for side, labels in (("previous", previous), ("current", current)):
        if type(labels) != "list" or not labels:
            fail("{}: {} must be a non-empty list of labels".format(name, side))
        paths = []
        for item in labels:
            sub = ""
            label = item
            if type(item) == "dict":
                if len(item) != 1:
                    fail("{}: {} entries are labels or {{label: \"subdir\"}} with one key".format(name, side))
                label, sub = list(item.items())[0]
            _check_label(side, label)
            if label not in roots:
                roots[label] = "compat_in/env/{}".format(len(roots))
                deps[label] = roots[label]
            paths.append(roots[label] + ("/" + sub if sub else ""))
        sides[side] = ":".join(paths)
    args = " --previous {} --current {}".format(sides["previous"], sides["current"])
    if modules:
        args += " --modules " + _quote(",".join(modules))
    if _route("client", client, "compat_in/client", deps):
        args += " --client compat_in/client"
    if _route("cases", cases, "compat_in/cases.json", deps):
        args += " --cases compat_in/cases.json"
    for key, value in sorted(env.items()):
        args += " --env " + _quote(key + "=" + value)
    _surface_test(name, kit, "sdk", deps, args, expect_break, accept, toolchains, deterministic, timeout_ms)

def config_compat_test(
        name,
        previous,
        current,
        format = "json",
        configs = None,
        migrated = None,
        static = "full",
        pointer = None,
        tools = {},
        check_cmd = None,
        previous_check_cmd = None,
        expect_break = [],
        accept = [],
        kit = "//compat",
        toolchains = [],
        deterministic = True,
        timeout_ms = None):
    """Configuration files across releases.

    previous / current: JSON Schema documents of each release's config
    format (committed, pinned, or rendered by a `genrule` from the release
    binary). format: "json", "toml", "ini" or "pgconf" (postgresql.conf).
    configs: deployed configs written for `previous`. migrated: configs
    rewritten for `current`, matched by file name. A target with one file
    arrives under its route name, so name it: {label: "prod.conf"}.
    static: "full" (keys and value domains), "keys" or "none".
    tools: {label: "path"} routed to compat_in/tools/<path> for check commands
    (a one-file target becomes that file; a tree becomes that directory).
    check_cmd / previous_check_cmd: shell commands that start or validate the
    real release with `{config}`, for example a pinned server binary. `{tools}`
    expands to the routed tools directory; commands run in a scratch directory.
    """
    deps = {}
    _route("previous", previous, "compat_in/previous.json", deps)
    _route("current", current, "compat_in/current.json", deps)
    args = " --previous compat_in/previous.json --current compat_in/current.json --format {} --static {}".format(format, static)
    if _route("configs", configs, "compat_in/configs", deps):
        args += " --configs compat_in/configs"
    if _route("migrated", migrated, "compat_in/migrated", deps):
        args += " --migrated compat_in/migrated"
    if pointer:
        args += " --pointer " + _quote(pointer)
    for label, dest in tools.items():
        _route("tools", label, "compat_in/tools/" + dest, deps)
    if check_cmd:
        args += " --check-cmd " + _quote(check_cmd)
    if previous_check_cmd:
        args += " --previous-check-cmd " + _quote(previous_check_cmd)
    _surface_test(name, kit, "config", deps, args, expect_break, accept, toolchains, deterministic, timeout_ms)

def protobuf_python_sdk(name, protoc, srcs, tree = None, include = ".", out_dir = None):
    """Generate Python protobuf code (`*_pb2.py`) with a pinned protoc.

    srcs: .proto paths relative to the import root `include`, which is
    package-relative, or relative to the root of `tree` (for example the
    `http_archive` of a released SDK that ships its .proto files). Imports of
    google/protobuf/*.proto resolve from protoc's own include directory.
    Output: a tree that is itself the import root (`out_dir` is the build
    directory name, default `name`); list the label directly in `sdk_compat_test`.
    """
    out_dir = out_dir or name
    deps = {protoc: "protoc"}
    if tree != None:
        _check_label("tree", tree)
        deps[tree] = "src"
    genrule(
        name = name,
        srcs = [] if tree != None else [include + "/" + s if include != "." else s for s in srcs],
        deps = deps,
        out_dirs = [out_dir],
        cmd = """set -eu
bin=protoc/bin/protoc
[ -f "$bin" ] || bin=protoc/protoc/bin/protoc
inc=protoc/include
[ -d "$inc" ] || inc=protoc/protoc/include
root={include}
if [ -d src ]; then
  for d in src src/* src/*/*; do
    if [ -f "$d/{include}/{first}" ]; then root=$d/{include}; break; fi
  done
fi
cp "$bin" ./.protoc && chmod 755 ./.protoc
mkdir -p {out}
./.protoc -I "$root" -I "$inc" --python_out={out} {files}
rm -f ./.protoc
""".format(include = include, first = srcs[0], out = out_dir, files = " ".join(srcs)),
        deterministic = True,
    )

def c_shared_library(name, srcs, soname, hdrs = [], tree = None, include = ".", cflags = [], out = None):
    """Build a C shared library with the pinned `cc` (rust toolchain).

    srcs: C files, package-relative, or relative to the root of `tree` (for
    example an `http_archive` of a release tarball) when `tree` is set. The
    library gets the loader name `soname` (ELF SONAME / Mach-O @rpath install
    name), so two releases built this way can stand in for each other at run
    time, as installed copies of the same library do. hdrs: package-relative
    headers the sources include (without `tree`).
    """
    out = out or "lib" + name + ".so"
    deps = {}
    if tree != None:
        _check_label("tree", tree)
        deps[tree] = "src"
    genrule(
        name = name,
        srcs = [] if tree != None else srcs + hdrs,
        deps = deps,
        outs = [out],
        toolchains = ["rust"],
        cmd = """set -eu
root=.
if [ -d src ]; then
  for d in src src/* src/*/*; do
    if [ -f "$d/{first}" ]; then root=$d; break; fi
  done
fi
set --
for f in {files}; do set -- "$@" "$root/$f"; done
case "$(cc -dumpmachine)" in
  *darwin*) link="-Wl,-install_name,@rpath/{soname}" ;;
  *) link="-Wl,-soname,{soname}" ;;
esac
cc -shared -fPIC -O2 {cflags} -I "$root/{include}" -o {out} $link "$@"
""".format(first = srcs[0], files = " ".join(srcs), soname = soname, cflags = " ".join(cflags),
           include = include, out = out),
        deterministic = True,
    )
