"""Released Umami PostgreSQL migration histories, pinned per release commit.

Umami (github.com/umami-software/umami) ships Prisma migrations as
db/postgresql/migrations/<name>/migration.sql. Each release below pins every
migration file at the release commit by sha256, so the `previous` history is
byte-for-byte what deployed databases applied.
"""

_URL = "https://raw.githubusercontent.com/umami-software/umami/{commit}/db/postgresql/migrations/{name}/migration.sql"

_MIGRATIONS = {
    "01_init": "65f0f9ee4a3b432e7fa917795033254887497a849d95acf7d9cb4ff24b45f98f",
    "02_report_schema_session_data": "4cc3c14482cb8700574cbdbdb478a93ccd1cabb0aeed37dfffb77a80278ce575",
    "03_metric_performance_index": "baf86a7adc077bc46ea646d86aabc5f613aeb311e63894366979a18f6a9ca48c",
    "04_team_redesign": "eb0e4ae2ef5204bc67ddb248358a402cd3bd88567d710f808f16c5124e5fd9cb",
    "05_add_visit_id": "12e5b277e41da871b0768118937cef221c4d4f9c3206b719fffba86324df7a11",
    "06_session_data": "fcd8585d077229bb2a16ae4705a79a5bc31cf6cbca089de99f4b1c19cb0a0a17",
    "07_add_tag": "c38c9605d759b3b00f94076c929b6081d7dbd01a25d2955909fc8d1a6e3276b4",
}

# Release tag -> (commit, migrations present at that tag).
RELEASES = {
    "v2.9.0": ("784237bfab6da8c960efac7fd1073b8e0f67dfd9", ["01_init", "02_report_schema_session_data", "03_metric_performance_index"]),
    "v2.13.0": ("47a6170a834c8937c042d26be3dc61bdadbaed37", ["01_init", "02_report_schema_session_data", "03_metric_performance_index",
                                                            "04_team_redesign", "05_add_visit_id", "06_session_data"]),
    "v2.15.0": ("35068d34a604120b860910b3dfb9309321066b4f", ["01_init", "02_report_schema_session_data", "03_metric_performance_index",
                                                            "04_team_redesign", "05_add_visit_id", "06_session_data", "07_add_tag"]),
}

def umami_release(tag, package = "//database/umami"):
    """Declare one http_file per migration of `tag`; return {label: "<name>/migration.sql"}."""
    commit, names = RELEASES[tag]
    prefix = "umami_" + tag.replace(".", "_")
    tree = {}
    for name in names:
        target = prefix + "_" + name
        http_file(
            name = target,
            url = _URL.format(commit = commit, name = name),
            sha256 = _MIGRATIONS[name],
            out = target + ".sql",
        )
        tree[package + ":" + target] = name + "/migration.sql"
    return tree
