load("//compat:compat.bzl", "cli_compat_test")

filegroup(name = "inv", srcs = ["inv.py"])

filegroup(name = "released_v1", srcs = ["released/v1/inv.py"])

filegroup(name = "cases", srcs = ["cases.json"])

# Scripts written against inv 1.0.0 must keep working with the current inv.
cli_compat_test(
    name = "compat",
    previous = "//cli:released_v1",
    current = "//cli:inv",
    cases = "//cli:cases",
    interpreter = "python3 -I",
)
