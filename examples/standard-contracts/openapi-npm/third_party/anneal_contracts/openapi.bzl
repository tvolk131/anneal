"""OpenAPI contracts: export a spec from Python, generate TypeScript, gate breaking changes.

    load("//third_party/anneal_contracts:openapi.bzl", "openapi_spec", "openapi_typescript")

    openapi_spec(name = "openapi", srcs = ["api/app.py"], app = "api.app:app")
    openapi_typescript(name = "ts", spec = "//api:openapi", node_modules = "//tools:npm[env]")

The spec target and the TypeScript target each declare one output. Every
web or admin package that uses the types routes `//api:ts` to its own path.
"""

load(":core.bzl", "check", "generator", "contract_test", "node_tool", "routes", "tool_path", "quote", "shell", "as_routes")

def openapi_spec(name, srcs, app, out = "openapi.json", python_path = ".", deps = None, env = None, drop = None, deterministic = True):
    """Producer: canonical OpenAPI JSON exported from importable Python code.

    `app` is `module:attribute`. The attribute may be a dict, a function
    returning a dict, or an object with an `openapi()` method (FastAPI).
    Standard-library-only code runs on the `python` toolchain; for locked
    third-party dependencies use `openapi_spec_workspace`. `drop` lists JSON
    Pointers left out of the contract, such as `/info/version`.
    """
    check(":" in app, "{}: app must be `module:attribute`, got {}".format(name, app))
    args = ["python3 -I", tool_path("openapi_export"), "--app", quote(app), "--path", quote(python_path), "--out", out]
    for pointer in drop or []:
        args += ["--drop", quote(pointer)]
    generator(
        name = name,
        srcs = srcs,
        deps = deps,
        tools = ["openapi_export", "json_contract"],
        toolchains = ["python"],
        env = env,
        outs = [out],
        cmd = shell(" ".join(args)),
        deterministic = deterministic,
    )

def openapi_spec_workspace(name, srcs, app, out = "openapi.json", test = None, env = None, deterministic = True):
    """Producer: the same export from a locked `python_workspace` (uv.lock).

    Use this for FastAPI or any app with third-party imports. `test` is an
    optional pytest/unittest argv run in the same environment.
    """
    check(":" in app, "{}: app must be `module:attribute`, got {}".format(name, app))
    module, attr = app.split(":")
    code = "; ".join([
        "import functools, importlib, json, pathlib",
        "o = functools.reduce(getattr, %s.split('.'), importlib.import_module(%s))" % (repr(attr), repr(module)),
        "d = o.openapi() if hasattr(o, 'openapi') else (o() if callable(o) else o)",
        "pathlib.Path(%s).write_text(json.dumps(d, sort_keys=True, indent=2) + chr(10), encoding='utf-8')" % repr(out),
    ])
    kwargs = {}
    if test:
        kwargs["test"] = test
    if env:
        kwargs["env"] = env
    python_workspace(
        name = name,
        srcs = srcs,
        generate = ["-c", code],
        outs = [out],
        deterministic = deterministic,
        **kwargs
    )

def openapi_typescript(name, spec, node_modules, out = None, args = [], deterministic = True):
    """Producer: TypeScript types from a spec with `openapi-typescript`.

    `node_modules` is a locked `npm_workspace` installation containing
    `openapi-typescript` (and `typescript`), for example `//tools:npm[env]`.
    """
    out = out or name + ".ts"
    node_tool(
        name = name,
        node_modules = node_modules,
        script = "openapi-typescript/bin/cli.js",
        args = ["openapi.json", "--output", out] + args,
        deps = {spec: "openapi.json"},
        outs = [out],
        deterministic = deterministic,
    )

def openapi_hey_api(name, spec, node_modules, out_dir = "client", plugins = None, script = "@hey-api/openapi-ts/bin/run.js", deterministic = True):
    """Producer: a `@hey-api/openapi-ts` client directory from a spec.

    `script` is the CLI entry inside node_modules; check it against the
    `bin` field of the locked `@hey-api/openapi-ts` version.
    """
    args = ["-i", "openapi.json", "-o", out_dir]
    if plugins:
        args += ["-p"] + plugins
    node_tool(
        name = name,
        node_modules = node_modules,
        script = script,
        args = args,
        deps = {spec: "openapi.json"},
        out_dirs = [out_dir],
        deterministic = deterministic,
    )

def openapi_compat_test(name, spec, baseline, allow = None):
    """Consumer check: fail when `spec` breaks clients built from `baseline`.

    `baseline` is a checked-in released spec (a path in this package) or a
    label. Removed operations, parameters or response fields, new required
    inputs, and changed types are breaking. `allow` lists accepted finding
    ids printed by a failing run, for an intentional break.
    """
    inputs = {spec: "_current.json"}
    srcs = []
    if baseline.startswith("//"):
        inputs[baseline] = "_baseline.json"
        baseline_path = "_baseline.json"
    else:
        srcs = [baseline]
        baseline_path = baseline
    args = ["python3 -I", tool_path("openapi_diff"), quote(baseline_path), "_current.json"]
    for finding in allow or []:
        args += ["--allow", quote(finding)]
    contract_test(
        name = name,
        srcs = srcs,
        inputs = inputs,
        tools = ["openapi_diff"],
        toolchains = ["python"],
        cmd = shell(" ".join(args)),
    )
