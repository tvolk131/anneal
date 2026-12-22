# Offline Stock-Rules Assurance Workspace

Self-contained, zero-network Anneal workspace exercising first-party stock rules beyond `tar_pkg` and `oci_image`:

- `filegroup` (`//:config_sources`)
- `nickel_eval` (`//:service_config_json`, `//:service_config_toml`)
- `alias` (`//:service_config` -> `//:service_config_json`)
- `genrule` with `output_dirs` (`//:base_tree`)
- `patch_tree` (`//:patched_tree`)
- `overlay_tree` (`//:overlaid_tree`)
- `subtree` (`//:banner_subtree`)
- `tar_pkg` (`//:stock_composed_tar`) and `oci_image` (`//:stock_composed_oci`)

## Run

Inside `nix develop`:

```sh
cd examples/rule-assurance/stock-rules
anneal test //:verify_stock_rules
anneal reproducibility check //:stock_composed_tar --replicates 2 --json
anneal reproducibility check //:stock_composed_oci --replicates 2 --json
```
