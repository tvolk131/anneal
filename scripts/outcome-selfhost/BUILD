# Consumer-owned self-hosting support utilities and offline unit tests.
# Root targets route these files explicitly via `deps = {"//scripts/outcome-selfhost:...": ...}`.

filegroup(
    name = "runner",
    srcs = ["run_unittest_suites.py"],
)

filegroup(
    name = "dist_preflight_lib",
    srcs = ["dist_preflight.py"],
)

filegroup(
    name = "hermit_check_lib",
    srcs = ["hermit_check.py"],
)

filegroup(
    name = "graph_contract_lib",
    srcs = ["graph_contract.py"],
)

command_test(
    name = "unit_tests",
    srcs = [
        "dist_preflight.py",
        "graph_contract.py",
        "hermit_check.py",
        "measure_selfhost.py",
        "run_unittest_suites.py",
        "test_selfhost.py",
    ],
    toolchains = ["python"],
    cmd = "python3 -B -m unittest -v test_selfhost.py",
    deterministic = True,
)
