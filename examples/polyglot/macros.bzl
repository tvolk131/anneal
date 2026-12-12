"""User-space Starlark macros for the polyglot showcase.

These macros stay in `.bzl` (rather than first-party Rust rules) because they
compose directly over Anneal's core primitives (`genrule` and `command_test`).
"""

def rust_ts_types(name, workspace, bin, out = "api-types.ts"):
    """Export TypeScript types by running a compiled Rust binary from `workspace`.

    Selects only `{workspace}[bin:{bin}]` (staged directly as an executable at
    `./{bin}`, independent of debug/release profile directories). Because the
    action is sealed and `deterministic = True`, editing Rust code that does not
    change the emitted TypeScript file triggers an early cutoff — downstream
    TypeScript builds and tests hit cache automatically.
    """
    genrule(
        name = name,
        deps = ["{}[bin:{}]".format(workspace, bin)],
        outs = [out],
        cmd = "./{bin} > $(OUTS)".format(bin = bin),
        deterministic = True,
    )

def json_check_test(name, dep, file, required_strings):
    """Verify that a JSON artifact produced by `dep` contains expected fields."""
    checks = "\n".join([
        "grep -F '{needle}' '{file}' > /dev/null".format(needle = s, file = file)
        for s in required_strings
    ])
    command_test(
        name = name,
        deps = [dep],
        cmd = "set -eu\n" + checks + "\necho 'json_check_test passed: " + file + "'\n",
        deterministic = True,
    )
