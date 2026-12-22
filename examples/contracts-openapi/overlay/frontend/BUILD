npm_workspace(
    name = "client",
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
    },
)

npm_workspace(
    name = "app",
    node_modules = "//frontend:client[env]",
    data = {
        "//frontend:client": "src/client",
    },
    scripts = {
        "typecheck": {
            "kind": "build",
            "deterministic": True,
        },
    },
)
