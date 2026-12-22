# REAL RELEASES: Umami analytics, PostgreSQL migrations of published tags.
# The seed rows and old-client probes are consumer-authored, modelled on the
# queries Umami v2.9 / v2.13 issue; the migrations are the released files.
load("//compat:compat.bzl", "migration_compat_test")
load("//database/umami:umami.bzl", "umami_release")

service(
    name = "pg",
    preset = "postgres",
)

V2_9 = umami_release("v2.9.0")
V2_13 = umami_release("v2.13.0")
V2_15 = umami_release("v2.15.0")

# v2.9.0 -> v2.13.0 is a known intentional break: the team redesign drops
# team_website, 05 backfills website_event.visit_id and makes it NOT NULL,
# and 06 renames the event/session data keys. Old v2.9 app servers still
# running during a rolling upgrade fail exactly on these causes.
migration_compat_test(
    name = "v2_9_to_v2_13",
    previous = V2_9,
    current = V2_13,
    server = "//database/umami:pg",
    seed = "//database/umami:seed_v2_9",
    probes = "//database/umami:probes_v2_9",
    expect_break = [
        "migration.table_removed@public.team_website",
        "migration.column_added_not_null@public.website_event.visit_id",
        "migration.column_renamed@public.event_data.event_key",
        "migration.column_renamed@public.session_data.session_key",
        "migration.column_removed@public.session_data.deleted_at",
        "migration.probe_failed@team websites",
        "migration.probe_failed@event data keys",
        "migration.probe_failed@session data",
        "migration.probe_failed@record pageview",
    ],
)

# v2.13.0 -> v2.15.0 only adds the nullable website_event.tag and an index:
# v2.13 clients keep working on upgraded databases with existing data.
migration_compat_test(
    name = "v2_13_to_v2_15",
    previous = V2_13,
    current = V2_15,
    server = "//database/umami:pg",
    seed = "//database/umami:seed_v2_13",
    probes = "//database/umami:probes_v2_13",
)

filegroup(name = "seed_v2_9", srcs = ["seed_v2_9.sql"])
filegroup(name = "probes_v2_9", srcs = ["probes_v2_9.json"])
filegroup(name = "seed_v2_13", srcs = ["seed_v2_13.sql"])
filegroup(name = "probes_v2_13", srcs = ["probes_v2_13.json"])
