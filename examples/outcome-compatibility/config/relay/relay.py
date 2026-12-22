"""FIXTURE relay, current version: `relay.py --check <relay.toml>` validates a
config the way the server does at startup (exit 0 ok, 2 invalid)."""
import sys
import tomllib

LEVELS = {"trace", "debug", "info", "warn", "error"}


def check(cfg):
    if not isinstance(cfg.get("listen"), str) or ":" not in cfg["listen"]:
        return "listen must be host:port"
    if cfg.get("log_level", "info") not in LEVELS:
        return "unknown log_level {!r}".format(cfg.get("log_level"))
    up = cfg.get("upstream", {})
    if up and not str(up.get("url", "")).startswith(("http://", "https://")):
        return "upstream.url must be http(s)"
    if int(up.get("retries", 0)) > 10:
        return "upstream.retries must be <= 10"
    return None


def main(argv):
    if len(argv) != 2 or argv[0] != "--check":
        sys.exit("usage: relay.py --check <relay.toml>")
    with open(argv[1], "rb") as fh:
        try:
            cfg = tomllib.load(fh)
        except tomllib.TOMLDecodeError as exc:
            print("error: {}".format(exc), file=sys.stderr)
            return 2
    err = check(cfg)
    if err:
        print("error: " + err, file=sys.stderr)
        return 2
    print("config ok")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
