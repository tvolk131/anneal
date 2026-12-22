"""Reusable Starlark build macros for the ipywidgets monorepo (managed graph)."""

def generated_version_file(name, pkg, kind, out, checked_in_src = None):
    """Generate a version file from //spec:versions (managed output, not checked into Git)."""
    genrule(
        name = name,
        deps = {
            "//spec:versions": "versions.json",
            "//tools/anneal:gen_version": "gen_version.py",
        },
        outs = [out],
        toolchains = ["python"],
        cmd = "python3 gen_version.py --versions versions.json --kind {kind} --out {out}".format(
            kind = kind,
            out = out,
        ),
        deterministic = True,
    )

def ts_package_targets(
    name,
    pkg,
    npm_key,
    srcs,
    deps = [],
    generated_deps = {},
    has_tsconfig = True,
    extra_srcs = [],
    package_json = "package.json",
    tsconfig = "tsconfig.json",
):
    """Declare source filegroup, transitive metadata genrule, and manifest test for a JS/TS package."""
    all_srcs = [package_json] + srcs + extra_srcs
    if has_tsconfig:
        all_srcs = all_srcs + [tsconfig]

    filegroup(
        name = "sources",
        srcs = all_srcs,
    )

    filegroup(
        name = "package_json",
        srcs = [package_json],
    )

    meta_deps = {
        "//spec:versions": "_anneal/versions.json",
        "//tools/anneal:check_ts_package": "_anneal/check_ts_package.mjs",
    }
    if has_tsconfig:
        meta_deps["//:tsconfig_base"] = "_anneal/tsconfigbase.json"
    for i, dep in enumerate(deps):
        meta_deps[dep] = "_anneal/dep_{}".format(i)
    for label, dest in generated_deps.items():
        meta_deps[label] = dest

    tsconfig_arg = tsconfig if has_tsconfig else "-"

    genrule(
        name = "meta",
        srcs = all_srcs,
        deps = meta_deps,
        outs = ["package.meta.json"],
        toolchains = ["node"],
        cmd = "node _anneal/check_ts_package.mjs --out package.meta.json _anneal/versions.json {pkg_json} {key} {tsconfig}".format(
            pkg_json = package_json,
            key = npm_key,
            tsconfig = tsconfig_arg,
        ),
        deterministic = True,
    )

    command_test(
        name = name + "_manifest_test",
        deps = {
            "//{pkg}:meta".format(pkg = pkg): "package.meta.json",
        },
        toolchains = ["node"],
        cmd = """node -e '
const meta = JSON.parse(require("node:fs").readFileSync("package.meta.json", "utf8"));
if (!meta.name || !meta.version) throw new Error("incomplete package metadata");
console.log("OK:", meta.name + "@" + meta.version);
'""",
        deterministic = True,
    )

def python_syntax_test(name, srcs, deps = [], generated_deps = {}):
    """Compile all listed Python files (including routed generated modules) in a sealed sandbox."""
    dep_map = {}
    for i, dep in enumerate(deps):
        dep_map[dep] = "_anneal/dep_{}".format(i)
    all_py = list(srcs)
    for label, dest in generated_deps.items():
        dep_map[label] = dest
        all_py.append(dest)

    quoted_srcs = " ".join(["'{}'".format(s) for s in all_py])

    command_test(
        name = name,
        srcs = srcs,
        deps = dep_map,
        toolchains = ["python"],
        cmd = "python3 -B -m py_compile {srcs} && echo 'OK: compiled {n} Python file(s)'".format(
            srcs = quoted_srcs,
            n = len(all_py),
        ),
        deterministic = True,
    )
