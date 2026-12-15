"""Generate Prost messages and Tonic client/server bindings as one Rust module tree."""

def rust_proto(name, generator, src, imports = [], deps = []):
    """Compile src with package-relative imports and optional filegroup dependencies."""
    out_dir = "generated/" + name
    genrule(
        name = name,
        srcs = [src] + imports,
        deps = [generator + "[bin:proto-gen]"] + deps,
        env = {"PROTO_ENTRY": src, "PROTO_OUT_DIR": out_dir},
        cmd = "./proto-gen",
        out_dirs = [out_dir],
        deterministic = True,
    )
