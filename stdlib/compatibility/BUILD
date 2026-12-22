# Compatibility kit. Copy this directory into a consuming workspace (default
# package //compat) and load the macros from //compat:compat.bzl.
filegroup(
    name = "engine",
    srcs = ["compat.py"],
)

# Released-artifact kits (migration, abi, sdk, config). Loads compat.py.
filegroup(
    name = "surfaces",
    srcs = ["surfaces.py"],
)
