# FIXTURE SIMULATION: "ledger" is a schema written for this example
# (golang-migrate layout, *.up.sql / *.down.sql), not a published release.
# It is the subject of the break / repair loop in
# scripts/outcome-compatibility/run.py: dropped and renamed columns, NOT NULL
# without defaults, edited released migrations, rewritten data.
load("//compat:compat.bzl", "migration_compat_test")

service(
    name = "pg",
    preset = "postgres",
)

filegroup(
    name = "released_v1",
    srcs = [
        "released/v1/0001_accounts.down.sql",
        "released/v1/0001_accounts.up.sql",
        "released/v1/0002_invoices.down.sql",
        "released/v1/0002_invoices.up.sql",
    ],
)

filegroup(
    name = "migrations",
    srcs = [
        "migrations/0001_accounts.down.sql",
        "migrations/0001_accounts.up.sql",
        "migrations/0002_invoices.down.sql",
        "migrations/0002_invoices.up.sql",
        "migrations/0003_currency.down.sql",
        "migrations/0003_currency.up.sql",
    ],
)

filegroup(name = "seed", srcs = ["seed.sql"])
filegroup(name = "probes", srcs = ["probes.json"])

migration_compat_test(
    name = "compat",
    previous = "//database/ledger:released_v1",
    current = "//database/ledger:migrations",
    server = "//database/ledger:pg",
    seed = "//database/ledger:seed",
    probes = "//database/ledger:probes",
)
