"""Deterministic workspace generators and adoption metrics for build system comparisons.

Workflow 1 (``api-client``):
    Cross-language generated-client pipeline derived directly from
    ``examples/api-client``: Python dataclass schema -> JSON artifact ->
    Node code generator -> JS decoder -> Node built-in test runner.

Workflow 2 (``rust-fanout``):
    12-crate Rust workspace with zero external crates.io dependencies:
    1 root crate (``fanout_core``) -> 10 independent leaf service crates
    (``svc_01``..``svc_10``) -> 1 aggregator crate (``fanout_app``),
    totaling 23 unit tests across all 12 crates.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from dataclasses import asdict, dataclass
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
API_CLIENT_EXAMPLE = REPO_ROOT / "examples" / "api-client"

TOOLS = ("native", "anneal", "bazel", "buck2", "nx")
WORKFLOWS = ("api-client", "rust-fanout")
SVC_COUNT = 10


@dataclass(frozen=True)
class HostToolchain:
    python_bin: str
    node_bin: str
    rustc_bin: str
    cargo_bin: str
    cc_bin: str
    nix_path: str
    sdk_env: dict[str, str]


@dataclass(frozen=True)
class AdoptionMetrics:
    workflow: str
    tool: str
    config_file_count: int
    config_total_lines: int
    config_nonblank_lines: int
    config_files: list[str]
    native_manifests_authoritative: bool
    external_ecosystem_note: str

    def to_dict(self) -> dict[str, object]:
        return asdict(self)


def detect_host_toolchain() -> HostToolchain:
    def need(cmd: str) -> str:
        found = shutil.which(cmd)
        if not found:
            raise RuntimeError(f"Required tool `{cmd}` not on PATH; run inside `nix develop --command`.")
        return found

    sdk_prefixes = ("NIX_", "SDKROOT", "DEVELOPER_DIR", "MACOSX_DEPLOYMENT_TARGET")
    sdk_env = {k: v for k, v in os.environ.items() if k.startswith(sdk_prefixes)}
    return HostToolchain(
        python_bin=need("python3"),
        node_bin=need("node"),
        rustc_bin=need("rustc"),
        cargo_bin=need("cargo"),
        cc_bin=need("cc"),
        nix_path=os.environ.get("PATH", ""),
        sdk_env=sdk_env,
    )


def _git_init_and_commit(ws: Path) -> None:
    subprocess.run(["git", "init", "-q"], cwd=ws, check=True)
    subprocess.run(["git", "config", "user.email", "bench@example.invalid"], cwd=ws, check=True)
    subprocess.run(["git", "config", "user.name", "Anneal Bench"], cwd=ws, check=True)
    subprocess.run(["git", "add", "."], cwd=ws, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "initial fixture"], cwd=ws, check=True)


def _count_config_lines(ws: Path, rel_paths: list[str]) -> tuple[int, int]:
    total = 0
    nonblank = 0
    for rel in rel_paths:
        text = (ws / rel).read_text(encoding="utf-8")
        lines = text.splitlines()
        total += len(lines)
        for line in lines:
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            nonblank += 1
    return total, nonblank


# ---------------------------------------------------------------------------
# Workflow 1: api-client (based on examples/api-client)
# ---------------------------------------------------------------------------


def _write_api_client_base(ws: Path) -> None:
    if ws.exists():
        shutil.rmtree(ws)
    shutil.copytree(API_CLIENT_EXAMPLE, ws)
    # Remove Anneal-specific config files from the shared base before applying
    # tool-specific overlays so every tool starts from the exact same sources.
    for path in list(ws.rglob("BUILD.anneal")) + [ws / "anneal.toml"]:
        if path.exists():
            path.unlink()
    # Clean any stray generated artifacts if present in the source checkout.
    for stray in (ws / "api/item.json", ws / "codegen/item.json", ws / "codegen/client", ws / "web/client"):
        if stray.is_dir():
            shutil.rmtree(stray)
        elif stray.exists():
            stray.unlink()


def create_api_client_workspace(
    ws: Path,
    tool: str,
    tc: HostToolchain,
    nx_node_modules: Path | None = None,
) -> AdoptionMetrics:
    if tool not in TOOLS:
        raise ValueError(f"Unknown tool: {tool}")
    _write_api_client_base(ws)
    added: list[str] = []

    if tool == "native":
        run_sh = ws / "run.sh"
        run_sh.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            f'(cd api && "{tc.python_bin}" schema.py)\n'
            "cp api/item.json codegen/item.json\n"
            f'(cd codegen && "{tc.node_bin}" generate.mjs)\n'
            "rm -rf web/client\n"
            "cp -R codegen/client web/client\n"
            f'(cd web && "{tc.node_bin}" --test item.test.mjs)\n',
            encoding="utf-8",
        )
        run_sh.chmod(0o755)
        (ws / ".gitignore").write_text("/api/item.json\n/codegen/item.json\n/codegen/client/\n/web/client/\n")
        added = ["run.sh", ".gitignore"]
        note = "Shell script only; no caching, no early cutoff, no sandbox, relies on developer running full script."
        native_auth = True

    elif tool == "anneal":
        (ws / "anneal.toml").write_text(
            '[[materialize]]\n'
            'target = "//web:app"\n\n'
            '[[verify.required]]\n'
            'target = "//web:app"\n'
            'kind = "test"\n'
            'when = ["//api:schema"]\n',
            encoding="utf-8",
        )
        (ws / "api/BUILD.anneal").write_text(
            'python_workspace(\n'
            '    name = "schema",\n'
            '    srcs = ["schema.py"],\n'
            '    generate = ["schema.py"],\n'
            '    outs = ["item.json"],\n'
            '    deterministic = True,\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / "codegen/BUILD.anneal").write_text(
            'npm_workspace(\n'
            '    name = "client",\n'
            '    data = {"//api:schema": "item.json"},\n'
            '    scripts = {\n'
            '        "generate": {"kind": "build", "output_dirs": ["client"], "deterministic": True},\n'
            '    },\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / "web/BUILD.anneal").write_text(
            'npm_workspace(\n'
            '    name = "app",\n'
            '    data = {"//codegen:client": "client"},\n'
            '    scripts = {"test": {"kind": "test", "deterministic": True}},\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / ".gitignore").write_text("/web/client/\n/.anneal/\n")
        added = [
            "anneal.toml",
            "api/BUILD.anneal",
            "codegen/BUILD.anneal",
            "web/BUILD.anneal",
            ".gitignore",
        ]
        note = (
            "First-party python_workspace and npm_workspace rules consume existing uv.lock and "
            "package-lock.json directly; deterministic = True added on web test for apples-to-apples test caching."
        )
        native_auth = True

    elif tool == "bazel":
        (ws / "MODULE.bazel").write_text('module(name = "api_client", version = "0.1.0")\n', encoding="utf-8")
        (ws / ".bazelrc").write_text(
            "common --noenable_workspace\n"
            "build --strategy=darwin-sandbox\n"
            "test --test_output=errors\n",
            encoding="utf-8",
        )
        (ws / "tools").mkdir()
        (ws / "tools/BUILD.bazel").write_text("", encoding="utf-8")
        rules_bzl = (
            '''PYTHON_BIN = __PYTHON_BIN__
NODE_BIN = __NODE_BIN__

def _py_schema_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.out_name)
    ctx.actions.run_shell(
        inputs = [ctx.file.script],
        outputs = [out],
        arguments = [PYTHON_BIN, ctx.file.script.path, out.path],
        command = 'set -eu; script="$PWD/$2"; out="$PWD/$3"; tmp="$(mktemp -d)"; trap "rm -rf \\"$tmp\\"" EXIT; (cd "$tmp" && "$1" "$script"); cp "$tmp/item.json" "$out"',
        mnemonic = "PySchemaGen",
    )
    return [DefaultInfo(files = depset([out]))]

py_schema = rule(
    implementation = _py_schema_impl,
    attrs = {
        "script": attr.label(allow_single_file = True, mandatory = True),
        "out_name": attr.string(mandatory = True),
    },
)

def _node_codegen_impl(ctx):
    out = ctx.actions.declare_file("client/item.mjs")
    ctx.actions.run_shell(
        inputs = [ctx.file.script, ctx.file.schema],
        outputs = [out],
        arguments = [NODE_BIN, ctx.file.script.path, ctx.file.schema.path, out.path],
        command = 'set -eu; script="$PWD/$2"; schema="$PWD/$3"; out="$PWD/$4"; tmp="$(mktemp -d)"; trap "rm -rf \\"$tmp\\"" EXIT; cp "$schema" "$tmp/item.json"; (cd "$tmp" && "$1" "$script"); mkdir -p "$(dirname "$out")"; cp "$tmp/client/item.mjs" "$out"',
        mnemonic = "NodeCodegen",
    )
    return [DefaultInfo(files = depset([out]))]

node_codegen = rule(
    implementation = _node_codegen_impl,
    attrs = {
        "script": attr.label(allow_single_file = True, mandatory = True),
        "schema": attr.label(allow_single_file = True, mandatory = True),
    },
)

def _node_test_impl(ctx):
    wrapper = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = wrapper,
        content = """#!/bin/sh
set -eu
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/client"
cp "{test}" "$tmp/item.test.mjs"
cp "{client}" "$tmp/client/item.mjs"
cd "$tmp"
exec "{node}" --test item.test.mjs
""".format(
            node = NODE_BIN,
            test = ctx.file.test_file.short_path,
            client = ctx.file.client_file.short_path,
        ),
        is_executable = True,
    )
    runfiles = ctx.runfiles(files = [ctx.file.test_file, ctx.file.client_file])
    return [DefaultInfo(executable = wrapper, runfiles = runfiles)]

node_test = rule(
    implementation = _node_test_impl,
    attrs = {
        "test_file": attr.label(allow_single_file = True, mandatory = True),
        "client_file": attr.label(allow_single_file = True, mandatory = True),
    },
    test = True,
)
'''
            .replace("__PYTHON_BIN__", repr(tc.python_bin))
            .replace("__NODE_BIN__", repr(tc.node_bin))
        )
        (ws / "tools/rules.bzl").write_text(rules_bzl, encoding="utf-8")
        (ws / "api/BUILD.bazel").write_text(
            'load("//tools:rules.bzl", "py_schema")\n\n'
            'py_schema(\n'
            '    name = "schema",\n'
            '    script = "schema.py",\n'
            '    out_name = "item.json",\n'
            '    visibility = ["//visibility:public"],\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / "codegen/BUILD.bazel").write_text(
            'load("//tools:rules.bzl", "node_codegen")\n\n'
            'node_codegen(\n'
            '    name = "client",\n'
            '    script = "generate.mjs",\n'
            '    schema = "//api:schema",\n'
            '    visibility = ["//visibility:public"],\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / "web/BUILD.bazel").write_text(
            'load("//tools:rules.bzl", "node_test")\n\n'
            'node_test(\n'
            '    name = "app",\n'
            '    test_file = "item.test.mjs",\n'
            '    client_file = "//codegen:client",\n'
            ')\n',
            encoding="utf-8",
        )
        added = [
            "MODULE.bazel",
            ".bazelrc",
            "tools/BUILD.bazel",
            "tools/rules.bzl",
            "api/BUILD.bazel",
            "codegen/BUILD.bazel",
            "web/BUILD.bazel",
        ]
        note = (
            "Self-contained Starlark rules invoking the pinned Nix Python/Node binaries with zero BCR fetches; "
            "real repos with third-party PyPI/npm packages additionally adopt rules_python and aspect_rules_js."
        )
        native_auth = False

    elif tool == "buck2":
        (ws / ".buckroot").write_text("", encoding="utf-8")
        (ws / ".buckconfig").write_text(
            "[repositories]\n"
            "root = .\n\n"
            "[project]\n"
            "ignore = .git\n\n"
            "[build]\n"
            "execution_platforms = //:platform\n",
            encoding="utf-8",
        )
        defs_bzl = (
            '''PYTHON_BIN = __PYTHON_BIN__
NODE_BIN = __NODE_BIN__

def _platform_impl(ctx):
    plat = ExecutionPlatformInfo(
        label = ctx.label.raw_target(),
        configuration = ConfigurationInfo(constraints = {}, values = {}),
        executor_config = CommandExecutorConfig(local_enabled = True, remote_enabled = False),
    )
    return [DefaultInfo(), ExecutionPlatformRegistrationInfo(platforms = [plat])]

exec_platform = rule(impl = _platform_impl, attrs = {})

def _py_schema_impl(ctx):
    out = ctx.actions.declare_output(ctx.attrs.out_name)
    ctx.actions.run(
        [
            "/bin/sh",
            "-eu",
            "-c",
            'script="$PWD/$2"; out="$PWD/$3"; tmp="$(mktemp -d)"; trap "rm -rf \\"$tmp\\"" EXIT; (cd "$tmp" && "$1" "$script"); cp "$tmp/item.json" "$out"',
            "--",
            PYTHON_BIN,
            ctx.attrs.script,
            out.as_output(),
        ],
        category = "py_schema",
    )
    return [DefaultInfo(default_output = out)]

py_schema = rule(
    impl = _py_schema_impl,
    attrs = {
        "script": attrs.source(),
        "out_name": attrs.string(),
    },
)

def _node_codegen_impl(ctx):
    out = ctx.actions.declare_output("client/item.mjs")
    ctx.actions.run(
        [
            "/bin/sh",
            "-eu",
            "-c",
            'script="$PWD/$2"; schema="$PWD/$3"; out="$PWD/$4"; tmp="$(mktemp -d)"; trap "rm -rf \\"$tmp\\"" EXIT; cp "$schema" "$tmp/item.json"; (cd "$tmp" && "$1" "$script"); mkdir -p "$(dirname "$out")"; cp "$tmp/client/item.mjs" "$out"',
            "--",
            NODE_BIN,
            ctx.attrs.script,
            ctx.attrs.schema[DefaultInfo].default_outputs[0],
            out.as_output(),
        ],
        category = "node_codegen",
    )
    return [DefaultInfo(default_output = out)]

node_codegen = rule(
    impl = _node_codegen_impl,
    attrs = {
        "script": attrs.source(),
        "schema": attrs.dep(),
    },
)

def _node_test_impl(ctx):
    stamp = ctx.actions.declare_output(ctx.label.name + ".passed")
    ctx.actions.run(
        [
            "/bin/sh",
            "-eu",
            "-c",
            'test_file="$PWD/$2"; client_file="$PWD/$3"; out="$PWD/$4"; tmp="$(mktemp -d)"; trap "rm -rf \\"$tmp\\"" EXIT; mkdir -p "$tmp/client"; cp "$test_file" "$tmp/item.test.mjs"; cp "$client_file" "$tmp/client/item.mjs"; (cd "$tmp" && "$1" --test item.test.mjs) > "$out"',
            "--",
            NODE_BIN,
            ctx.attrs.test_file,
            ctx.attrs.client[DefaultInfo].default_outputs[0],
            stamp.as_output(),
        ],
        category = "node_test",
    )
    return [DefaultInfo(default_output = stamp)]

node_test = rule(
    impl = _node_test_impl,
    attrs = {
        "test_file": attrs.source(),
        "client": attrs.dep(),
    },
)
'''
            .replace("__PYTHON_BIN__", repr(tc.python_bin))
            .replace("__NODE_BIN__", repr(tc.node_bin))
        )
        (ws / "defs.bzl").write_text(defs_bzl, encoding="utf-8")
        (ws / "BUCK").write_text('load("//:defs.bzl", "exec_platform")\n\nexec_platform(name = "platform")\n')
        (ws / "api/BUCK").write_text(
            'load("//:defs.bzl", "py_schema")\n\n'
            'py_schema(\n'
            '    name = "schema",\n'
            '    script = "schema.py",\n'
            '    out_name = "item.json",\n'
            '    visibility = ["PUBLIC"],\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / "codegen/BUCK").write_text(
            'load("//:defs.bzl", "node_codegen")\n\n'
            'node_codegen(\n'
            '    name = "client",\n'
            '    script = "generate.mjs",\n'
            '    schema = "//api:schema",\n'
            '    visibility = ["PUBLIC"],\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / "web/BUCK").write_text(
            'load("//:defs.bzl", "node_test")\n\n'
            'node_test(\n'
            '    name = "app",\n'
            '    test_file = "item.test.mjs",\n'
            '    client = "//codegen:client",\n'
            ')\n',
            encoding="utf-8",
        )
        added = [
            ".buckroot",
            ".buckconfig",
            "defs.bzl",
            "BUCK",
            "api/BUCK",
            "codegen/BUCK",
            "web/BUCK",
        ]
        note = (
            "Self-contained Buck2 Starlark rules without external prelude cell; tests execute as cached build "
            "actions because Buck2 `buck2 test` requires an external test runner (e.g. tpx)."
        )
        native_auth = False

    elif tool == "nx":
        (ws / "package.json").write_text(
            json.dumps({"name": "api-client-nx", "private": True}, indent=2) + "\n",
            encoding="utf-8",
        )
        (ws / "nx.json").write_text(
            json.dumps(
                {
                    "$schema": "./node_modules/nx/schemas/nx-schema.json",
                    "targetDefaults": {
                        "generate": {"cache": True},
                        "test": {"cache": True},
                    },
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        (ws / "api/project.json").write_text(
            json.dumps(
                {
                    "name": "api",
                    "targets": {
                        "generate": {
                            "executor": "nx:run-commands",
                            "options": {"command": f'"{tc.python_bin}" schema.py', "cwd": "api"},
                            "inputs": ["{projectRoot}/schema.py"],
                            "outputs": ["{projectRoot}/item.json"],
                        }
                    },
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        (ws / "codegen/project.json").write_text(
            json.dumps(
                {
                    "name": "codegen",
                    "implicitDependencies": ["api"],
                    "targets": {
                        "generate": {
                            "executor": "nx:run-commands",
                            "dependsOn": ["^generate"],
                            "options": {
                                "command": f'cp ../api/item.json item.json && "{tc.node_bin}" generate.mjs',
                                "cwd": "codegen",
                            },
                            "inputs": [
                                "{projectRoot}/generate.mjs",
                                {"dependentTasksOutputFiles": "**/item.json", "transitive": False},
                            ],
                            "outputs": ["{projectRoot}/client"],
                        }
                    },
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        (ws / "web/project.json").write_text(
            json.dumps(
                {
                    "name": "web",
                    "implicitDependencies": ["codegen"],
                    "targets": {
                        "test": {
                            "executor": "nx:run-commands",
                            "dependsOn": ["^generate"],
                            "options": {
                                "command": f'rm -rf client && cp -R ../codegen/client client && "{tc.node_bin}" --test item.test.mjs',
                                "cwd": "web",
                            },
                            "inputs": [
                                "{projectRoot}/item.test.mjs",
                                {"dependentTasksOutputFiles": "**/client/**/*", "transitive": False},
                            ],
                            "outputs": [],
                        }
                    },
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        (ws / ".gitignore").write_text("/node_modules/\n/api/item.json\n/codegen/item.json\n/codegen/client/\n/web/client/\n")
        added = [
            "package.json",
            "nx.json",
            "api/project.json",
            "codegen/project.json",
            "web/project.json",
            ".gitignore",
        ]
        if nx_node_modules is not None:
            os.symlink(nx_node_modules, ws / "node_modules")
        note = (
            "Task-graph orchestration via nx:run-commands with explicit dependentTasksOutputFiles inputs; "
            "runs directly in the worktree without a filesystem sandbox."
        )
        native_auth = True

    _git_init_and_commit(ws)
    total_lines, nonblank_lines = _count_config_lines(ws, added)
    return AdoptionMetrics(
        workflow="api-client",
        tool=tool,
        config_file_count=len(added),
        config_total_lines=total_lines,
        config_nonblank_lines=nonblank_lines,
        config_files=added,
        native_manifests_authoritative=native_auth,
        external_ecosystem_note=note,
    )


# ---------------------------------------------------------------------------
# Workflow 2: rust-fanout (12-crate workspace: core -> svc_01..svc_10 -> app)
# ---------------------------------------------------------------------------


def _write_rust_fanout_base(ws: Path, tc: HostToolchain) -> None:
    if ws.exists():
        shutil.rmtree(ws)
    ws.mkdir(parents=True)
    members = ["crates/core"] + [f"crates/svc_{i:02d}" for i in range(1, SVC_COUNT + 1)] + ["crates/app"]
    (ws / "Cargo.toml").write_text(
        "[workspace]\n"
        'resolver = "2"\n'
        "members = [\n"
        + "".join(f'    "{m}",\n' for m in members)
        + "]\n",
        encoding="utf-8",
    )

    core_dir = ws / "crates/core/src"
    core_dir.mkdir(parents=True)
    (ws / "crates/core/Cargo.toml").write_text(
        '[package]\nname = "fanout_core"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (core_dir / "lib.rs").write_text(
        """pub fn mix(seed: u64, salt: u64) -> u64 {
    let mut v = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(salt ^ 0x9e3779b97f4a7c15);
    v ^= v >> 30;
    v = v.wrapping_mul(0xbf58476d1ce4e5b9);
    v ^ (v >> 27)
}

pub fn fold_slice(values: &[u64]) -> u64 {
    values.iter().copied().fold(0u64, mix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_is_deterministic() {
        assert_eq!(mix(7, 11), 0xcf744435a58dd722);
        assert_ne!(mix(7, 11), mix(7, 12));
    }

    #[test]
    fn fold_empty_is_zero() {
        assert_eq!(fold_slice(&[]), 0);
    }
}
""",
        encoding="utf-8",
    )

    for i in range(1, SVC_COUNT + 1):
        name = f"svc_{i:02d}"
        sdir = ws / f"crates/{name}/src"
        sdir.mkdir(parents=True)
        (ws / f"crates/{name}/Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            '[dependencies]\nfanout_core = { path = "../core" }\n',
            encoding="utf-8",
        )
        (sdir / "lib.rs").write_text(
            f'''pub const SERVICE_ID: u64 = {i};

pub fn compute(input: u64) -> u64 {{
    let base = fanout_core::mix(input, SERVICE_ID);
    let weighted = SERVICE_ID * 17;
    fanout_core::fold_slice(&[base, weighted, input.wrapping_add(SERVICE_ID)])
}}

pub fn tag() -> &'static str {{
    "{name}"
}}

#[cfg(test)]
mod tests {{
    use super::*;

    #[test]
    fn compute_matches_core_formula() {{
        let expected = fanout_core::fold_slice(&[
            fanout_core::mix(42, SERVICE_ID),
            SERVICE_ID * 17,
            42 + SERVICE_ID,
        ]);
        assert_eq!(compute(42), expected);
    }}

    #[test]
    fn tag_matches_name() {{
        assert_eq!(tag(), "{name}");
    }}
}}
''',
            encoding="utf-8",
        )

    adir = ws / "crates/app/src"
    adir.mkdir(parents=True)
    deps = 'fanout_core = { path = "../core" }\n' + "".join(
        f'svc_{i:02d} = {{ path = "../svc_{i:02d}" }}\n' for i in range(1, SVC_COUNT + 1)
    )
    (ws / "crates/app/Cargo.toml").write_text(
        '[package]\nname = "fanout_app"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n' + deps,
        encoding="utf-8",
    )
    calls = "\n".join(f"        svc_{i:02d}::compute(seed)," for i in range(1, SVC_COUNT + 1))
    (adir / "lib.rs").write_text(
        f'''pub fn aggregate(seed: u64) -> u64 {{
    let values = [
{calls}
    ];
    fanout_core::fold_slice(&values)
}}

#[cfg(test)]
mod tests {{
    use super::*;

    #[test]
    fn aggregate_combines_all_ten_services() {{
        let v1 = aggregate(99);
        let v2 = aggregate(99);
        assert_eq!(v1, v2);
        assert_eq!(v1, 0x94cbfee5b16897a4);
        assert_eq!(svc_01::tag(), "svc_01");
        assert_eq!(svc_10::tag(), "svc_10");
    }}
}}
''',
        encoding="utf-8",
    )

    subprocess.run([tc.cargo_bin, "generate-lockfile", "--offline"], cwd=ws, check=True, capture_output=True)


def create_rust_fanout_workspace(
    ws: Path,
    tool: str,
    tc: HostToolchain,
    nx_node_modules: Path | None = None,
) -> AdoptionMetrics:
    if tool not in TOOLS:
        raise ValueError(f"Unknown tool: {tool}")
    _write_rust_fanout_base(ws, tc)
    added: list[str] = []

    if tool == "native":
        (ws / ".gitignore").write_text("/target/\n")
        added = [".gitignore"]
        note = "Zero extra build files; relies directly on Cargo.toml/Cargo.lock with no cross-run test result cache or sandbox."
        native_auth = True

    elif tool == "anneal":
        (ws / "anneal.toml").write_text("", encoding="utf-8")
        (ws / "BUILD").write_text(
            'cargo_workspace(\n'
            '    name = "ws",\n'
            '    warm_tests = True,\n'
            '    reuse_test_dependencies = True,\n'
            '    vendor_proc_macro_inputs = [],\n'
            '    doctests = False,\n'
            ')\n',
            encoding="utf-8",
        )
        (ws / ".gitignore").write_text("/target/\n/.anneal/\n")
        added = ["anneal.toml", "BUILD", ".gitignore"]
        note = (
            "Single coarse cargo_workspace rule reads existing Cargo.toml/Cargo.lock; Anneal caches "
            "per-crate test-run binaries and reuses warm Cargo target/ state on edits."
        )
        native_auth = True

    elif tool == "bazel":
        (ws / "MODULE.bazel").write_text('module(name = "rust_fanout", version = "0.1.0")\n', encoding="utf-8")
        (ws / ".bazelrc").write_text(
            "common --noenable_workspace\n"
            "build --strategy=darwin-sandbox\n"
            "test --test_output=errors\n",
            encoding="utf-8",
        )
        (ws / "tools").mkdir()
        (ws / "tools/BUILD.bazel").write_text("", encoding="utf-8")
        rust_bzl = (
            '''RUSTC_BIN = __RUSTC_BIN__
CC_BIN = __CC_BIN__
NIX_PATH = __NIX_PATH__
SDK_ENV = __SDK_ENV__

RustLibInfo = provider(fields = ["crate_name", "rlib", "transitive_rlibs"])

def _rust_env():
    env = dict(SDK_ENV)
    env["PATH"] = NIX_PATH
    return env

def _rust_library_impl(ctx):
    crate_name = ctx.attr.crate_name or ctx.label.name
    rlib = ctx.actions.declare_file("lib{}.rlib".format(crate_name))
    direct = []
    trans = []
    for d in ctx.attr.deps:
        info = d[RustLibInfo]
        direct.append(info)
        trans.append(info.transitive_rlibs)
    all_rlibs = depset([info.rlib for info in direct], transitive = trans)
    args = ctx.actions.args()
    args.add("--crate-name", crate_name)
    args.add("--crate-type=lib")
    args.add("--edition=2021")
    args.add("-C", "linker=" + CC_BIN)
    args.add("-C", "metadata=" + crate_name)
    for info in direct:
        args.add("--extern", "{}={}".format(info.crate_name, info.rlib.path))
    dep_dirs = {}
    for f in all_rlibs.to_list():
        dep_dirs[f.dirname] = True
    for d in sorted(dep_dirs.keys()):
        args.add("-L", "dependency=" + d)
    args.add("-o", rlib.path)
    args.add(ctx.file.src.path)
    ctx.actions.run(
        executable = RUSTC_BIN,
        arguments = [args],
        inputs = depset([ctx.file.src], transitive = [all_rlibs]),
        outputs = [rlib],
        env = _rust_env(),
        mnemonic = "RustcLib",
    )
    return [
        DefaultInfo(files = depset([rlib])),
        RustLibInfo(
            crate_name = crate_name,
            rlib = rlib,
            transitive_rlibs = depset([rlib], transitive = [all_rlibs]),
        ),
    ]

rust_library = rule(
    implementation = _rust_library_impl,
    attrs = {
        "crate_name": attr.string(default = ""),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_list(providers = [RustLibInfo]),
    },
)

def _rust_test_impl(ctx):
    crate_name = ctx.attr.crate_name or ctx.label.name
    exe = ctx.actions.declare_file(ctx.label.name + "_bin")
    direct = []
    trans = []
    for d in ctx.attr.deps:
        info = d[RustLibInfo]
        direct.append(info)
        trans.append(info.transitive_rlibs)
    all_rlibs = depset([info.rlib for info in direct], transitive = trans)
    args = ctx.actions.args()
    args.add("--crate-name", crate_name)
    args.add("--test")
    args.add("--edition=2021")
    args.add("-C", "linker=" + CC_BIN)
    for info in direct:
        args.add("--extern", "{}={}".format(info.crate_name, info.rlib.path))
    dep_dirs = {}
    for f in all_rlibs.to_list():
        dep_dirs[f.dirname] = True
    for d in sorted(dep_dirs.keys()):
        args.add("-L", "dependency=" + d)
    args.add("-o", exe.path)
    args.add(ctx.file.src.path)
    ctx.actions.run(
        executable = RUSTC_BIN,
        arguments = [args],
        inputs = depset([ctx.file.src], transitive = [all_rlibs]),
        outputs = [exe],
        env = _rust_env(),
        mnemonic = "RustcTest",
    )
    return [DefaultInfo(executable = exe)]

rust_test = rule(
    implementation = _rust_test_impl,
    attrs = {
        "crate_name": attr.string(default = ""),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_list(providers = [RustLibInfo]),
    },
    test = True,
)
'''
            .replace("__RUSTC_BIN__", repr(tc.rustc_bin))
            .replace("__CC_BIN__", repr(tc.cc_bin))
            .replace("__NIX_PATH__", repr(tc.nix_path))
            .replace("__SDK_ENV__", repr(tc.sdk_env))
        )
        (ws / "tools/rust.bzl").write_text(rust_bzl, encoding="utf-8")
        (ws / "crates/core/BUILD.bazel").write_text(
            'load("//tools:rust.bzl", "rust_library", "rust_test")\n\n'
            'rust_library(name = "fanout_core", src = "src/lib.rs", visibility = ["//visibility:public"])\n'
            'rust_test(name = "fanout_core_test", crate_name = "fanout_core", src = "src/lib.rs")\n',
            encoding="utf-8",
        )
        crate_builds = ["crates/core/BUILD.bazel"]
        for i in range(1, SVC_COUNT + 1):
            name = f"svc_{i:02d}"
            rel = f"crates/{name}/BUILD.bazel"
            (ws / rel).write_text(
                'load("//tools:rust.bzl", "rust_library", "rust_test")\n\n'
                f'rust_library(name = "{name}", src = "src/lib.rs", deps = ["//crates/core:fanout_core"], visibility = ["//visibility:public"])\n'
                f'rust_test(name = "{name}_test", crate_name = "{name}", src = "src/lib.rs", deps = ["//crates/core:fanout_core"])\n',
                encoding="utf-8",
            )
            crate_builds.append(rel)
        app_deps = (
            '["//crates/core:fanout_core", '
            + ", ".join(f'"//crates/svc_{i:02d}:svc_{i:02d}"' for i in range(1, SVC_COUNT + 1))
            + "]"
        )
        (ws / "crates/app/BUILD.bazel").write_text(
            'load("//tools:rust.bzl", "rust_library", "rust_test")\n\n'
            f'rust_library(name = "fanout_app", src = "src/lib.rs", deps = {app_deps}, visibility = ["//visibility:public"])\n'
            f'rust_test(name = "fanout_app_test", crate_name = "fanout_app", src = "src/lib.rs", deps = {app_deps})\n',
            encoding="utf-8",
        )
        crate_builds.append("crates/app/BUILD.bazel")
        added = ["MODULE.bazel", ".bazelrc", "tools/BUILD.bazel", "tools/rust.bzl"] + crate_builds
        note = (
            "Fine-grained per-crate rustc Starlark graph mirroring all 12 crates; real repos with crates.io "
            "deps additionally require rules_rust + crate_universe (or cargo-raze/gazelle) lockfile translation."
        )
        native_auth = False

    elif tool == "buck2":
        (ws / ".buckroot").write_text("", encoding="utf-8")
        (ws / ".buckconfig").write_text(
            "[repositories]\n"
            "root = .\n\n"
            "[project]\n"
            "ignore = .git\n\n"
            "[build]\n"
            "execution_platforms = //:platform\n",
            encoding="utf-8",
        )
        buck_defs = (
            '''RUSTC_BIN = __RUSTC_BIN__
CC_BIN = __CC_BIN__
NIX_PATH = __NIX_PATH__
SDK_ENV = __SDK_ENV__

RustLibInfo = provider(fields = ["crate_name", "rlib", "transitive_rlibs"])

def _rust_env():
    env = dict(SDK_ENV)
    env["PATH"] = NIX_PATH
    return env

def _platform_impl(ctx):
    plat = ExecutionPlatformInfo(
        label = ctx.label.raw_target(),
        configuration = ConfigurationInfo(constraints = {}, values = {}),
        executor_config = CommandExecutorConfig(local_enabled = True, remote_enabled = False),
    )
    return [DefaultInfo(), ExecutionPlatformRegistrationInfo(platforms = [plat])]

exec_platform = rule(impl = _platform_impl, attrs = {})

def _rust_library_impl(ctx):
    crate_name = ctx.attrs.crate_name or ctx.label.name
    rlib = ctx.actions.declare_output("lib{}.rlib".format(crate_name))
    all_rlibs = {}
    cmd = cmd_args([
        RUSTC_BIN,
        "--crate-name", crate_name,
        "--crate-type=lib",
        "--edition=2021",
        "-C", "linker=" + CC_BIN,
        "-C", "metadata=" + crate_name,
    ])
    for d in ctx.attrs.deps:
        info = d[RustLibInfo]
        cmd.add("--extern", cmd_args([info.crate_name, "=", info.rlib], delimiter = ""))
        for k, v in info.transitive_rlibs.items():
            all_rlibs[k] = v
    for r in all_rlibs.values():
        cmd.add("-L", cmd_args(["dependency=", r], delimiter = "", parent = 1))
    cmd.add("-o", rlib.as_output())
    cmd.add(ctx.attrs.src)
    ctx.actions.run(cmd, env = _rust_env(), category = "rustc_lib")
    next_rlibs = dict(all_rlibs)
    next_rlibs[crate_name] = rlib
    return [
        DefaultInfo(default_output = rlib),
        RustLibInfo(crate_name = crate_name, rlib = rlib, transitive_rlibs = next_rlibs),
    ]

rust_library = rule(
    impl = _rust_library_impl,
    attrs = {
        "crate_name": attrs.string(default = ""),
        "src": attrs.source(),
        "deps": attrs.list(attrs.dep(), default = []),
    },
)

def _rust_test_impl(ctx):
    crate_name = ctx.attrs.crate_name or ctx.label.name
    exe = ctx.actions.declare_output(ctx.label.name + "_bin")
    stamp = ctx.actions.declare_output(ctx.label.name + ".passed")
    all_rlibs = {}
    cmd = cmd_args([
        RUSTC_BIN,
        "--crate-name", crate_name,
        "--test",
        "--edition=2021",
        "-C", "linker=" + CC_BIN,
    ])
    for d in ctx.attrs.deps:
        info = d[RustLibInfo]
        cmd.add("--extern", cmd_args([info.crate_name, "=", info.rlib], delimiter = ""))
        for k, v in info.transitive_rlibs.items():
            all_rlibs[k] = v
    for r in all_rlibs.values():
        cmd.add("-L", cmd_args(["dependency=", r], delimiter = "", parent = 1))
    cmd.add("-o", exe.as_output())
    cmd.add(ctx.attrs.src)
    ctx.actions.run(cmd, env = _rust_env(), category = "rustc_test_build")
    ctx.actions.run(
        ["/bin/sh", "-eu", "-c", '"$1" > "$2"', "--", exe, stamp.as_output()],
        category = "rustc_test_run",
    )
    return [DefaultInfo(default_output = stamp)]

rust_test = rule(
    impl = _rust_test_impl,
    attrs = {
        "crate_name": attrs.string(default = ""),
        "src": attrs.source(),
        "deps": attrs.list(attrs.dep(), default = []),
    },
)
'''
            .replace("__RUSTC_BIN__", repr(tc.rustc_bin))
            .replace("__CC_BIN__", repr(tc.cc_bin))
            .replace("__NIX_PATH__", repr(tc.nix_path))
            .replace("__SDK_ENV__", repr(tc.sdk_env))
        )
        (ws / "defs.bzl").write_text(buck_defs, encoding="utf-8")
        (ws / "BUCK").write_text('load("//:defs.bzl", "exec_platform")\n\nexec_platform(name = "platform")\n')
        (ws / "crates/core/BUCK").write_text(
            'load("//:defs.bzl", "rust_library", "rust_test")\n\n'
            'rust_library(name = "fanout_core", src = "src/lib.rs", visibility = ["PUBLIC"])\n'
            'rust_test(name = "fanout_core_test", crate_name = "fanout_core", src = "src/lib.rs")\n',
            encoding="utf-8",
        )
        crate_bucks = ["crates/core/BUCK"]
        for i in range(1, SVC_COUNT + 1):
            name = f"svc_{i:02d}"
            rel = f"crates/{name}/BUCK"
            (ws / rel).write_text(
                'load("//:defs.bzl", "rust_library", "rust_test")\n\n'
                f'rust_library(name = "{name}", src = "src/lib.rs", deps = ["//crates/core:fanout_core"], visibility = ["PUBLIC"])\n'
                f'rust_test(name = "{name}_test", crate_name = "{name}", src = "src/lib.rs", deps = ["//crates/core:fanout_core"])\n',
                encoding="utf-8",
            )
            crate_bucks.append(rel)
        app_deps = (
            '["//crates/core:fanout_core", '
            + ", ".join(f'"//crates/svc_{i:02d}:svc_{i:02d}"' for i in range(1, SVC_COUNT + 1))
            + "]"
        )
        (ws / "crates/app/BUCK").write_text(
            'load("//:defs.bzl", "rust_library", "rust_test")\n\n'
            f'rust_library(name = "fanout_app", src = "src/lib.rs", deps = {app_deps}, visibility = ["PUBLIC"])\n'
            f'rust_test(name = "fanout_app_test", crate_name = "fanout_app", src = "src/lib.rs", deps = {app_deps})\n',
            encoding="utf-8",
        )
        crate_bucks.append("crates/app/BUCK")
        added = [".buckroot", ".buckconfig", "defs.bzl", "BUCK"] + crate_bucks
        note = (
            "Fine-grained per-crate rustc Starlark graph mirroring all 12 crates; real repos with crates.io "
            "deps additionally require Buck2 prelude + reindeer/buckify lockfile generation."
        )
        native_auth = False

    elif tool == "nx":
        (ws / "package.json").write_text(
            json.dumps({"name": "rust-fanout-nx", "private": True}, indent=2) + "\n",
            encoding="utf-8",
        )
        (ws / "nx.json").write_text(
            json.dumps(
                {
                    "$schema": "./node_modules/nx/schemas/nx-schema.json",
                    "targetDefaults": {"test": {"cache": True}},
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        (ws / "crates/core/project.json").write_text(
            json.dumps(
                {
                    "name": "fanout_core",
                    "targets": {
                        "test": {
                            "executor": "nx:run-commands",
                            "options": {"command": f'"{tc.cargo_bin}" test --offline --locked -p fanout_core --lib'},
                            "inputs": [
                                "{projectRoot}/**/*",
                                "{workspaceRoot}/Cargo.toml",
                                "{workspaceRoot}/Cargo.lock",
                            ],
                            "outputs": [],
                        }
                    },
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        crate_projs = ["crates/core/project.json"]
        for i in range(1, SVC_COUNT + 1):
            name = f"svc_{i:02d}"
            rel = f"crates/{name}/project.json"
            (ws / rel).write_text(
                json.dumps(
                    {
                        "name": name,
                        "targets": {
                            "test": {
                                "executor": "nx:run-commands",
                                "dependsOn": [{"projects": ["fanout_core"], "target": "test"}],
                                "options": {"command": f'"{tc.cargo_bin}" test --offline --locked -p {name} --lib'},
                                "inputs": [
                                    "{projectRoot}/**/*",
                                    "{workspaceRoot}/crates/core/**/*",
                                    "{workspaceRoot}/Cargo.toml",
                                    "{workspaceRoot}/Cargo.lock",
                                ],
                                "outputs": [],
                            }
                        },
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
            crate_projs.append(rel)
        (ws / "crates/app/project.json").write_text(
            json.dumps(
                {
                    "name": "fanout_app",
                    "targets": {
                        "test": {
                            "executor": "nx:run-commands",
                            "dependsOn": [
                                {"projects": ["fanout_core"] + [f"svc_{i:02d}" for i in range(1, SVC_COUNT + 1)], "target": "test"}
                            ],
                            "options": {"command": f'"{tc.cargo_bin}" test --offline --locked -p fanout_app --lib'},
                            "inputs": [
                                "{workspaceRoot}/crates/**/*",
                                "{workspaceRoot}/Cargo.toml",
                                "{workspaceRoot}/Cargo.lock",
                            ],
                            "outputs": [],
                        }
                    },
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        crate_projs.append("crates/app/project.json")
        (ws / ".gitignore").write_text("/node_modules/\n/target/\n")
        added = ["package.json", "nx.json", ".gitignore"] + crate_projs
        if nx_node_modules is not None:
            os.symlink(nx_node_modules, ws / "node_modules")
        note = (
            "Per-crate project.json task graph wrapping `cargo test -p <crate>`; Cargo.toml remains authoritative "
            "for Rust deps, while cross-crate task edges and input globs are manually mirrored in project.json."
        )
        native_auth = True

    _git_init_and_commit(ws)
    total_lines, nonblank_lines = _count_config_lines(ws, added)
    return AdoptionMetrics(
        workflow="rust-fanout",
        tool=tool,
        config_file_count=len(added),
        config_total_lines=total_lines,
        config_nonblank_lines=nonblank_lines,
        config_files=added,
        native_manifests_authoritative=native_auth,
        external_ecosystem_note=note,
    )
