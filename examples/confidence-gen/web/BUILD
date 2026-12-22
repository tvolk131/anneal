# The frontend imports the generated client package from generated/client.
# Builds and tests receive it in the sandbox; editors get a read-only copy
# only from `anneal gen`.
npm_workspace(
    name = "web",
    data = {"//codegen:client": "generated/client"},
    scripts = {
        "test": {"kind": "test", "deterministic": True},
        "build": {"kind": "build", "output_dirs": ["dist"], "deterministic": True},
    },
)
