"""inv: a small inventory CLI whose output other tools and scripts parse.

Commands:
  inv --version
  inv list [--json] [--min-qty N]
  inv show SKU [--json]
Exit codes: 0 ok, 3 unknown SKU, 2 usage error.
"""
import argparse
import json
import sys

VERSION = "1.1.0"
STOCK = [
    {"sku": "bulb", "title": "LED bulb", "qty": 40, "bin": "A3"},
    {"sku": "desk-oak", "title": "Oak desk", "qty": 2, "bin": "C1"},
    {"sku": "lamp", "title": "Desk lamp", "qty": 0, "bin": "B2"},
]


def main(argv):
    parser = argparse.ArgumentParser(prog="inv")
    parser.add_argument("--version", action="store_true")
    sub = parser.add_subparsers(dest="cmd")
    ls = sub.add_parser("list")
    ls.add_argument("--json", action="store_true")
    ls.add_argument("--min-qty", type=int, default=0)
    show = sub.add_parser("show")
    show.add_argument("sku")
    show.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    if args.version:
        print("inv " + VERSION)
        return 0
    if args.cmd == "list":
        rows = [r for r in STOCK if r["qty"] >= args.min_qty]
        if args.json:
            print(json.dumps({"items": rows, "count": len(rows)}, sort_keys=True))
        else:
            for r in rows:
                print("{sku}\t{qty}".format(**r))
        return 0
    if args.cmd == "show":
        row = next((r for r in STOCK if r["sku"] == args.sku), None)
        if row is None:
            sys.stderr.write("inv: unknown sku {}\n".format(args.sku))
            return 3
        print(json.dumps(row, sort_keys=True) if args.json else "{sku}: {title} ({qty} in {bin})".format(**row))
        return 0
    parser.print_usage(sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
