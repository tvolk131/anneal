"""User-space Starlark macro for Tauri Rust -> TypeScript contract generation."""

def tauri_ts_bindings(name, workspace, bin, out = "tauri-contract.ts"):
    """Emit TypeScript bindings by executing a compiled Rust ts-rs exporter binary.

    Selects only `{workspace}[bin:{bin}]` so the action is sealed over the
    compiled exporter executable. Because `deterministic = True`, internal Rust
    implementation edits that leave the emitted TypeScript bytes unchanged
    trigger Anneal's early cutoff and skip downstream TypeScript typechecking
    and consumer tests.
    """
    genrule(
        name = name,
        deps = ["{}[bin:{}]".format(workspace, bin)],
        outs = [out],
        cmd = "./{bin} > $(OUTS)".format(bin = bin),
        deterministic = True,
    )
