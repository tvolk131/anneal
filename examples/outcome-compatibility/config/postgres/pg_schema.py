"""Render the configuration format of a PostgreSQL release as JSON Schema.

    pg_schema.py sample  <postgresql.conf.sample> <out.json> <release>
    pg_schema.py describe <out.json>          (runs `postgres --describe-config`)

A released sample file lists every setting the release accepts (commented
out with its default); `--describe-config` is the running binary's own list.
Both become {"type": "object", "additionalProperties": false, "properties":
{name: {...}}}, the shape the config kit compares. Setting names are
case-insensitive in postgresql.conf, so they are lowercased. include,
include_if_exists and include_dir are directives, not settings.
"""
import json
import re
import subprocess
import sys

DIRECTIVES = {"include", "include_if_exists", "include_dir"}
SAMPLE_LINE = re.compile(r"^#?([a-z_][a-z0-9_]*)\s*=")
TYPES = {"BOOL": "bool", "INTEGER": "integer", "REAL": "real", "STRING": "string", "ENUM": "enum"}


def from_sample(path):
    names = set()
    with open(path, encoding="utf-8") as fh:
        for line in fh:
            m = SAMPLE_LINE.match(line.strip())
            if m and m.group(1) not in DIRECTIVES:
                names.add(m.group(1))
    return {n: {} for n in sorted(names)}


def from_binary():
    out = subprocess.run(["postgres", "--describe-config"], capture_output=True, check=True, text=True).stdout
    props = {}
    for line in out.splitlines():
        cols = line.split("\t")
        if len(cols) < 4:
            continue
        name, context, group, vartype = cols[:4]
        if context == "internal":
            continue  # preset, read-only values (block_size, server_version, ...)
        props[name.lower()] = {"x-pg-type": TYPES.get(vartype, vartype.lower()), "x-pg-context": context}
    return props


def main(argv):
    if argv[:1] == ["sample"] and len(argv) == 4:
        props, source = from_sample(argv[1]), "postgresql.conf.sample of PostgreSQL " + argv[3]
        out = argv[2]
    elif argv[:1] == ["describe"] and len(argv) == 2:
        version = subprocess.run(["postgres", "--version"], capture_output=True, check=True, text=True).stdout.split()[-1]
        props, source = from_binary(), "postgres --describe-config of PostgreSQL " + version
        out = argv[1]
    else:
        sys.exit(__doc__)
    doc = {"$schema": "https://json-schema.org/draft/2020-12/schema", "title": source,
           "type": "object", "additionalProperties": False, "properties": props}
    with open(out, "w", encoding="utf-8") as fh:
        json.dump(doc, fh, indent=1, sort_keys=True)
        fh.write("\n")


if __name__ == "__main__":
    main(sys.argv[1:])
