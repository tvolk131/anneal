# REAL RELEASES: the postgresql.conf format of PostgreSQL 12.22 (the sample
# file it ships, pinned by commit and sha256) and of the pinned PostgreSQL 16
# server (`postgres --describe-config`). The deployed config is
# consumer-authored, typical of a PostgreSQL 12 production cluster; the real
# PostgreSQL 16 binary judges it at run time.
load("//compat:compat.bzl", "config_compat_test")

genrule(
    name = "pg12_schema",
    srcs = ["pg_schema.py"],
    deps = {"//tools:pg12_conf_sample": "postgresql.conf.sample"},
    outs = ["pg12.schema.json"],
    toolchains = ["python"],
    cmd = "python3 -I pg_schema.py sample postgresql.conf.sample pg12.schema.json 12.22",
    deterministic = True,
)

genrule(
    name = "pg_current_schema",
    srcs = ["pg_schema.py"],
    outs = ["pg_current.schema.json"],
    toolchains = ["python", "postgres"],
    cmd = "python3 -I pg_schema.py describe pg_current.schema.json",
    deterministic = True,
)

filegroup(name = "deployed", srcs = ["deployed/prod.conf"])
filegroup(name = "migrated", srcs = ["migrated/prod.conf"])
filegroup(name = "check_pg", srcs = ["check_pg.sh"])

# Known intentional break: PostgreSQL 13-16 removed wal_keep_segments,
# vacuum_cleanup_index_scale_factor and stats_temp_directory. The PostgreSQL 12
# config is refused by the static key check and by the real server; the
# migrated config passes both, and keeps every other setting.
config_compat_test(
    name = "pg12_to_current",
    previous = "//config/postgres:pg12_schema",
    current = "//config/postgres:pg_current_schema",
    format = "pgconf",
    static = "keys",
    configs = {"//config/postgres:deployed": "prod.conf"},
    migrated = {"//config/postgres:migrated": "prod.conf"},
    tools = {"//config/postgres:check_pg": "check_pg.sh"},
    check_cmd = "sh {tools}/check_pg.sh {config}",
    toolchains = ["postgres"],
    expect_break = [
        # Settings PostgreSQL 13-16 removed (release notes of 13, 14, 15, 16).
        "config.key_removed@force_parallel_mode",
        "config.key_removed@operator_precedence_warning",
        "config.key_removed@promote_trigger_file",
        "config.key_removed@stats_temp_directory",
        "config.key_removed@vacuum_cleanup_index_scale_factor",
        "config.key_removed@vacuum_defer_cleanup_age",
        "config.key_removed@wal_keep_segments",
        # The deployed config uses three of them.
        "config.recorded.additional_property_rejected@prod.conf $.stats_temp_directory",
        "config.recorded.additional_property_rejected@prod.conf $.vacuum_cleanup_index_scale_factor",
        "config.recorded.additional_property_rejected@prod.conf $.wal_keep_segments",
        "config.runtime_rejected@prod.conf",
    ],
)
