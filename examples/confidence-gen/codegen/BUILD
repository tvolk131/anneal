# OpenAPI -> TypeScript client package. The output is a directory, so a
# schema removed from the API removes its module from the editor copy.
npm_workspace(
    name = "client",
    data = {"//api:openapi": "openapi.json"},
    scripts = {
        "generate": {"kind": "build", "output_dirs": ["client"], "deterministic": True},
    },
)
