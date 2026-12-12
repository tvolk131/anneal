tar_pkg(
    name = "bundle",
    deps = {
        "//api:api[bin:api-server]": "bin/api-server",
        "//web:web[build]": "share/web",
        "//config:app_config": "etc/app.json",
        "//api:ts_types": "types/api-types.ts",
    },
    out = "polyglot-release.tar.gz",
    prefix = "polyglot-release",
)

oci_image(
    name = "image",
    deps = {
        "//api:api[bin:api-server]": "usr/local/bin/api-server",
        "//web:web[build]": "srv/web",
        "//config:app_config": "etc/polyglot/app.json",
    },
    entrypoint = ["/usr/local/bin/api-server"],
    cmd = ["--health"],
    env = {"POLYGLOT_CONFIG": "/etc/polyglot/app.json"},
    workdir = "/srv/web",
    exposed_ports = ["8080/tcp"],
    labels = {"org.opencontainers.image.title": "anneal-polyglot-demo"},
    tag = "polyglot-demo:latest",
)

command_test(
    name = "smoke",
    deps = ["//release:bundle"],
    cmd = """set -eu
tar tzf polyglot-release.tar.gz > contents.txt
grep -F 'polyglot-release/bin/api-server' contents.txt > /dev/null
grep -F 'polyglot-release/etc/app.json' contents.txt > /dev/null
grep -F 'polyglot-release/types/api-types.ts' contents.txt > /dev/null
grep -F 'polyglot-release/share/web/manifest.json' contents.txt > /dev/null
grep -F 'polyglot-release/share/web/index.html' contents.txt > /dev/null
if grep -F '.rlib' contents.txt > /dev/null; then
  echo 'unexpected .rlib leaked into release bundle' >&2
  exit 1
fi
if grep -F 'ts-export' contents.txt > /dev/null; then
  echo 'unexpected ts-export helper leaked into release bundle' >&2
  exit 1
fi
mkdir -p unpacked
tar xzf polyglot-release.tar.gz -C unpacked
test -x unpacked/polyglot-release/bin/api-server
unpacked/polyglot-release/bin/api-server --health | grep -F '"service_name":"anneal-polyglot-demo"' > /dev/null
echo 'release bundle verified'
""",
    deterministic = True,
)
