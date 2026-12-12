pnpm_workspace(
    name = "web",
    data = {
        "//config:app_config": "packages/app/generated/app-config.json",
        "//api:ts_types": "packages/client/generated/api-types.ts",
    },
    scripts = {
        "test": {
            "kind": "test",
            "deterministic": True,
        },
        "build": {
            "kind": "build",
            "output_dirs": ["dist"],
            "deterministic": True,
        },
    },
)
