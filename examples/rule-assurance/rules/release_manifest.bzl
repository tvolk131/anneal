"""Third-party `.bzl` macro library for the Rule Assurance onboarding example.

Demonstrates how a team writes reusable `.bzl` custom generator rules and
composes them with Anneal's stock packaging rules (`tar_pkg`, `oci_image`) —
then validates BOTH through the exact same public `anneal reproducibility check`
command and `assurance.toml` manifest.
"""

def _sh_quote(value):
    return "'" + value.replace("'", "'\\''") + "'"


def _manifest_genrule(name, tool, srcs, release_name, out = None, env = None):
    out_file = out if out != None else name + ".json"
    ordered_inputs = sorted(srcs)
    args = " ".join([_sh_quote(path) for path in ordered_inputs])
    cmd = (
        "python3 -I "
        + _sh_quote(tool)
        + " --release-name "
        + _sh_quote(release_name)
        + " --out "
        + _sh_quote(out_file)
        + " "
        + args
    )
    genrule(
        name = name,
        srcs = [tool] + ordered_inputs,
        outs = [out_file],
        toolchains = ["python"],
        env = env if env != None else {},
        cmd = cmd,
        deterministic = True,
    )


def release_manifest(name, srcs, release_name, out = None, env = None):
    """Deterministic third-party `.bzl` custom manifest generator (fixed)."""
    _manifest_genrule(
        name = name,
        tool = "tools/gen_manifest.py",
        srcs = srcs,
        release_name = release_name,
        out = out,
        env = env,
    )


def release_manifest_flawed(name, srcs, release_name, out = None):
    """Deliberately flawed `.bzl` generator (clock + UUID + cwd/pid + readdir).

    Falsely marks `deterministic = True` so `anneal reproducibility check`
    demonstrates catching a broken third-party rule (exit code 1).
    """
    _manifest_genrule(
        name = name,
        tool = "tools/gen_manifest_flawed.py",
        srcs = srcs,
        release_name = release_name,
        out = out,
    )


def release_manifest_cooperative(name, srcs, release_name, out = None):
    """Cooperative `SOURCE_DATE_EPOCH` generator (policy-contrast example).

    Diverges under `--execution-policy standard` (when `SOURCE_DATE_EPOCH` is
    unset) and matches under `--execution-policy normalized` (where Anneal sets
    `SOURCE_DATE_EPOCH=946684800`).
    """
    _manifest_genrule(
        name = name,
        tool = "tools/gen_manifest_cooperative.py",
        srcs = srcs,
        release_name = release_name,
        out = out,
    )


def release_bundle(
        name,
        manifest,
        srcs,
        prefix = "widget-v1",
        compression = "gzip",
        oci_tag = None):
    """Compose a custom `.bzl` manifest with stock `tar_pkg` and `oci_image`."""
    tar_pkg(
        name = name + "_tar",
        srcs = srcs,
        deps = {manifest: "manifest.json"},
        prefix = prefix,
        compression = compression,
    )
    if oci_tag != None:
        oci_image(
            name = name + "_oci",
            srcs = srcs,
            deps = {manifest: "manifest.json"},
            workdir = "/app",
            env = {
                "APP_CONFIG": "/app/inputs/app.conf",
                "APP_MANIFEST": "/app/manifest.json",
            },
            labels = {
                "org.opencontainers.image.title": prefix,
                "io.anneal.assurance.example": "rule-assurance",
            },
            exposed_ports = ["8080/tcp"],
            tag = oci_tag,
        )
