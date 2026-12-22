"""Rust contracts: run exporter binaries, wasm-bindgen, UniFFI and Python extensions.

    load("//third_party/anneal_contracts:rust.bzl", "rust_codegen")

    cargo_workspace(name = "core")
    rust_codegen(name = "ts", crate = "//core:core", bin = "export-ts", out = "contract.ts")

`rust_codegen` selects only the exporter binary (`[bin:...]`), so the action
is sealed over that executable. An internal Rust edit rebuilds the binary;
if the emitted bytes are unchanged, every consumer of `//core:ts` stays cached.
"""

load(":core.bzl", "as_routes", "basename", "check", "generator", "quote", "routes", "shell", "tool_path")

def _subst(value, out, out_dir):
    if out:
        value = value.replace("{out}", out)
    if out_dir:
        value = value.replace("{out_dir}", out_dir)
    return value

def rust_codegen(name, crate, bin, out = None, out_dir = None, args = [], env = None, srcs = None, deps = None, toolchains = None, deterministic = True):
    """Producer: run a binary from a `cargo_workspace` and publish what it writes.

    With `out` and no `{out}` in `args`, stdout becomes `out`. Otherwise use
    `{out}` / `{out_dir}` placeholders in `args` or `env` values. `srcs` and
    `deps` are extra generator inputs, such as a schema file it reads.
    """
    check(out or out_dir, "{}: set out or out_dir".format(name))
    exe = "_bin/" + bin
    argv = [_subst(a, out, out_dir) for a in args]
    to_stdout = out and not any(["{out}" in a for a in args]) and not any(["{out}" in v for v in (env or {}).values()])
    line = " ".join(["./" + exe] + argv) + (' > "{}"'.format(out) if to_stdout else "")
    merged = routes({"{}[bin:{}]".format(crate, bin): exe}, as_routes(deps, "deps"))
    generator(
        name = name,
        srcs = srcs,
        deps = merged,
        outs = [out] if out else None,
        out_dirs = [out_dir] if out_dir else None,
        env = {k: _subst(v, out, out_dir) for k, v in (env or {}).items()} or None,
        toolchains = toolchains,
        cmd = shell('mkdir -p "{}"'.format(out_dir) if out_dir else None, line),
        deterministic = deterministic,
    )

def rust_ts_bindings(name, crate, bin, out = "bindings.ts", args = [], deterministic = True):
    """Producer: TypeScript emitted by a Rust exporter binary (ts-rs, specta, hand-written)."""
    rust_codegen(name = name, crate = crate, bin = bin, out = out, args = args, deterministic = deterministic)

_FIND_CDYLIB = """if [ -f _lib ]; then LIB=_lib; else
LIB=
for c in _lib/*.dylib _lib/*.so _lib/*.dll; do
    if [ -f "$c" ]; then LIB="$c"; break; fi
done
fi
if [ -z "$LIB" ]; then echo "no cdylib (.dylib/.so/.dll) in _lib" >&2; ls -la _lib >&2 || true; exit 1; fi"""

def uniffi_bindings(name, lib, bindgen, crate_name, language, out_dir = None, deterministic = True):
    """Producer: UniFFI foreign bindings (`swift`, `kotlin`, `python`, `ruby`) from a compiled cdylib.

    `lib` is the library output group, e.g. `//core:core[lib:wallet-core]`;
    `bindgen` the `uniffi-bindgen` binary, e.g. `//bindgen:bindgen[bin:uniffi-bindgen]`.
    """
    out_dir = out_dir or language
    generator(
        name = name,
        deps = {lib: "_lib", bindgen: "_bin/uniffi-bindgen"},
        out_dirs = [out_dir],
        cmd = shell(
            _FIND_CDYLIB,
            'mkdir -p "{}"'.format(out_dir),
            './_bin/uniffi-bindgen generate --library "$LIB" --crate {} --language {} --no-format --out-dir "{}"'.format(crate_name, language, out_dir),
        ),
        deterministic = deterministic,
    )

def python_extension(name, lib, module, package = None, package_dir = None, out_dir = None, deterministic = True):
    """Producer: an importable Python package containing a compiled Rust extension.

    Copies the cdylib from `lib` to `<out_dir>/<module path>.so` (for example
    `module = "pyo3_mixed/pyo3_mixed"`). When `package` is set, the Python
    sources under `package_dir` of that target are copied first, as maturin's
    mixed layout expects. Emits `<out_dir>/` and `<out_dir>.receipt.json`.
    """
    out_dir = out_dir or name
    deps = {lib: "_lib"}
    args = ["--lib", '"$LIB"', "--module", quote(module), "--out-dir", quote(out_dir), "--receipt", quote(out_dir + ".receipt.json")]
    if package:
        deps[package] = "_package"
        args += ["--package", quote("_package/" + package_dir if package_dir else "_package")]
    generator(
        name = name,
        deps = deps,
        tools = ["stage_extension"],
        toolchains = ["python"],
        out_dirs = [out_dir],
        outs = [out_dir + ".receipt.json"],
        cmd = shell(_FIND_CDYLIB, " ".join(["python3 -I", tool_path("stage_extension")] + args)),
        deterministic = deterministic,
    )

def wasm_bindgen(name, wasm, out_name = None, target = "web", out_dir = "pkg", toolchains = ["wasm-tools"], deterministic = True):
    """Producer: `wasm-bindgen` JS loader, `.d.ts` and transformed Wasm in `out_dir`.

    Pair it with `file_projection(src = ":<name>", path = "<out_name>.d.ts")`
    so type-only consumers skip bytecode-only changes.
    """
    out_name = out_name or basename(wasm.split(":")[-1]).replace(".wasm", "")
    generator(
        name = name,
        deps = {wasm: "_in.wasm"},
        out_dirs = [out_dir],
        toolchains = toolchains,
        cmd = shell(
            'mkdir -p "{}"'.format(out_dir),
            "wasm-bindgen --target {} --out-dir {} --out-name {} _in.wasm".format(target, out_dir, out_name),
        ),
        deterministic = deterministic,
    )

def cargo_wasm32(name, srcs, vendor, out, lib_name = None, profile = "release", manifest = "Cargo.toml", toolchains = ["rust", "wasm-tools"], deterministic = True):
    """Producer: an offline, sealed `wasm32-unknown-unknown` cdylib build.

    `vendor` is a `cargo_vendor` target matching Cargo.lock. `srcs` must
    include the manifest, Cargo.lock and every Rust source. Paths are
    remapped so the module bytes do not embed the sandbox location.
    """
    check(manifest in srcs, "{}: srcs must include {}".format(name, manifest))
    lib_name = lib_name or out.replace(".wasm", "").replace("-", "_")
    profile_dir = "debug" if profile == "dev" else profile
    return generator(
        name = name,
        srcs = srcs,
        deps = {vendor: "vendor"},
        outs = [out],
        toolchains = toolchains,
        deterministic = deterministic,
        cmd = shell(
            'export CARGO_HOME="$TMPDIR/cargo-home" CARGO_TARGET_DIR="$TMPDIR/target" CARGO_INCREMENTAL=0',
            'export RUSTFLAGS="--remap-path-prefix=$PWD=/src --remap-path-prefix=$TMPDIR=/tmp"',
            'mkdir -p "$CARGO_HOME"',
            "printf '[source.crates-io]\\nreplace-with = \"vendored-sources\"\\n\\n[source.vendored-sources]\\ndirectory = \"%s/vendor\"\\n' \"$PWD\" > \"$CARGO_HOME/config.toml\"",
            "cargo build --offline --frozen --profile {} --target wasm32-unknown-unknown --manifest-path {}".format(profile, manifest),
            'cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/{}/{}.wasm" "{}"'.format(profile_dir, lib_name, out),
        ),
    )
