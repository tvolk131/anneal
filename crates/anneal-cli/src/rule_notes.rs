//! Reference notes and loadable BUILD examples for built-in rules.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notes {
    pub summary: &'static str,
    pub outputs: &'static str,
    pub toolchains: &'static str,
    pub example: &'static str,
    pub attrs: &'static [(&'static str, &'static str)],
}

pub fn notes(kind: &str) -> Option<Notes> {
    Some(match kind {
        "alias" => Notes {
            summary: "Alternate name forwarding another target's providers.",
            outputs: "Forwards the actual target's providers; emits no actions.",
            toolchains: "None.",
            example: r#"filegroup(name = "readme", srcs = ["README.md"])

alias(name = "docs", actual = "//:readme")
"#,
            attrs: &[("actual", "Target label whose providers this alias forwards.")],
        },
        "cargo_workspace" => Notes {
            summary: "Offline Cargo workspace build, check, and test actions.",
            outputs: "Default: member libs/bins under target/<profile>/ (or .anneal-build.ok); groups [bins], [libs], [bin:<n>], [lib:<c>], [check], [test:...]; workspace tests.",
            toolchains: "rust (cargo, rustc, cc; xcrun on macOS), posix-runtime, plus native_libs.",
            example: r#"filegroup(name = "schema", srcs = ["schema.sql"])

cargo_workspace(
    name = "app",
    data = {"//:schema": "assets/schema.sql"},
    features = ["postgres"],
    native_libs = ["openssl"],
    warm_tests = True,
)
"#,
            attrs: &[
                ("warm_tests", "Default False. In incremental mode, seeds Linux tests or reuses macOS vendor."),
                ("incremental_tests", "Default False. Enables CARGO_INCREMENTAL=1 for selected debug [test:...] runs."),
                ("data", "Default empty. Upstream targets staged into Cargo actions (list or {label: dest})."),
                ("git_sources", "Default empty. Maps Cargo.lock git+...#<commit> keys to {url, sha256} pins."),
                ("proc_macro_inputs", "Default unset. Staged paths for all proc-macros; excl. vendor_proc_macro_inputs."),
                ("vendor_proc_macro_inputs", "Default unset. Staged paths for vendored proc-macros; excl. proc_macro_inputs."),
                ("reuse_test_dependencies", "Default false. Reuse private registry builds on incremental test edits with filesystem clones. Requires vendor_proc_macro_inputs covering build script reads too."),
                ("native_libs", "Default []. Native-lib toolchain keys mounted on compile and unit test-run."),
                ("features", "Default []. Cargo --features names; cannot combine with all_features = True."),
                ("all_features", "Default False. Passes --all-features; cannot combine with features/no_default_features."),
                ("no_default_features", "Default False. Passes --no-default-features to Cargo."),
                ("env", "Default {}. Extra string env vars for Cargo; rejects RUSTFLAGS and reserved keys."),
            ],
        },
        "command_test" => Notes {
            summary: "Sealed shell test action executed by anneal test.",
            outputs: "No build providers; registers a test action (results.txt) for anneal test.",
            toolchains: "posix-runtime plus any named toolchains.",
            example: r#"filegroup(name = "fixtures", srcs = ["testdata/sample.json"])

command_test(
    name = "smoke",
    srcs = ["scripts/check.sh"],
    deps = ["//:fixtures"],
    cmd = "sh scripts/check.sh testdata/sample.json",
    deterministic = True,
)
"#,
            attrs: &[
                ("srcs", "Default []. Package-relative source files staged as inputs."),
                ("deps", "Route generated files directly to consumers with deps = {\"//pkg:producer\": \"src/generated.py\"}. Omit generated copies from Git and srcs. Native tools can use anneal setup."),
                ("toolchains", "Default []. Extra named toolchains added to PATH and env."),
                ("env", "Default {}. Extra string env vars (overrides toolchain env)."),
                ("cmd", "Shell command run via sh -c; $(SRCS) expands to space-joined input paths."),
                ("deterministic", "Default False (non-cacheable unless True)."),
            ],
        },
        "filegroup" => Notes {
            summary: "Groups package source files into a FileSet provider.",
            outputs: "Default FileSet of resolved source files; emits no actions.",
            toolchains: "None.",
            example: r#"filegroup(
    name = "assets",
    srcs = ["config.toml", "schema.json"],
)
"#,
            attrs: &[("srcs", "Package-relative source file paths exposed in the default FileSet.")],
        },
        "genrule" => Notes {
            summary: "Runs a shell command to produce declared files or directory trees.",
            outputs: "Default FileSet of declared outs (files) and out_dirs (trees).",
            toolchains: "posix-runtime plus any named toolchains.",
            example: r#"filegroup(name = "templates", srcs = ["header.txt"])

genrule(
    name = "bundle",
    srcs = ["body.txt"],
    deps = ["//:templates"],
    outs = ["out.txt"],
    cmd = "cat $(SRCS) > $(OUTS)",
    deterministic = True,
)
"#,
            attrs: &[
                ("srcs", "Default []. Package-relative source files staged as inputs."),
                ("deps", "Default empty. Upstream targets staged at natural or remapped paths."),
                ("outs", "Default []. Output file paths (need at least one of outs or out_dirs)."),
                ("out_dirs", "Default []. Output directory tree paths (need outs or out_dirs)."),
                ("toolchains", "Default []. Extra named toolchains added to PATH and env."),
                ("env", "Default {}. Extra string env vars (overrides toolchain env)."),
                ("cmd", "Shell command via sh -c; $(SRCS) and $(OUTS) expand to space-joined paths."),
                ("deterministic", "Default False (non-cacheable unless True)."),
            ],
        },
        "http_archive" => Notes {
            summary: "Fetches a hash-pinned tar or zip archive and extracts it to a tree.",
            outputs: "Default FileSet with one extracted directory Tree at out_dir.",
            toolchains: "None for .zip (in-process); posix-runtime (tar) for tarballs.",
            example: r#"http_archive(
    name = "protoc",
    url = "https://example.invalid/protoc-28.0.tar.gz",
    sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    strip_prefix = "protoc-28.0",
    out_dir = "protoc",
)
"#,
            attrs: &[
                ("url", "HTTP(S) URL of the tar or zip archive to download."),
                ("sha256", "Optional 64-hex SHA-256 pin (specify exactly one of sha256 or sha512)."),
                ("sha512", "Optional sha512-<base64> SRI pin (specify exactly one of sha256 or sha512)."),
                ("out_dir", "Defaults to target name. Output directory path for the extracted tree."),
                ("strip_prefix", "Default none. Relative path prefix stripped when extracting."),
                ("archive_type", "Default inferred (.zip -> \"zip\", else \"tar\"). Explicit \"tar\" or \"zip\"."),
            ],
        },
        "http_file" => Notes {
            summary: "Fetches a single hash-pinned file via native fixed-output download.",
            outputs: "Default FileSet with one File (or Executable when executable = True) at out.",
            toolchains: "None (in-process fixed-output downloader).",
            example: r#"http_file(
    name = "tool",
    url = "https://example.invalid/releases/tool",
    sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    out = "bin/tool",
    executable = True,
)
"#,
            attrs: &[
                ("url", "HTTP(S) URL of the file to download."),
                ("sha256", "Optional 64-hex SHA-256 pin (specify exactly one of sha256 or sha512)."),
                ("sha512", "Optional sha512-<base64> SRI pin (specify exactly one of sha256 or sha512)."),
                ("out", "Defaults to URL path basename, falling back to target name."),
                ("executable", "Default False. Marks the downloaded file executable when True."),
            ],
        },
        "nickel_eval" => Notes {
            summary: "Evaluates a Nickel file into a platform-independent data artifact.",
            outputs: "Default FileSet with one platform-independent exported File at out.",
            toolchains: "nickel, posix-runtime.",
            example: r#"nickel_eval(
    name = "config",
    src = "config.ncl",
    srcs = ["common.ncl"],
    format = "json",
    out = "config.json",
)
"#,
            attrs: &[
                ("src", "Entry .ncl file passed to nickel export."),
                ("srcs", "Default []. Additional .ncl files staged for imports."),
                ("out", "Defaults to output.<ext> matching format (json, toml, yaml, or txt)."),
                ("format", "Default \"json\". One of json, toml, yaml, yaml-documents, or text."),
            ],
        },
        "oci_image" => Notes {
            summary: "Assembles a deterministic, daemonless OCI and Docker-loadable tarball.",
            outputs: "Default FileSet with one OCI/Docker-loadable tarball File at out.",
            toolchains: "None (in-process OCI image builder).",
            example: r#"filegroup(name = "server", srcs = ["bin/server"])

oci_image(
    name = "image",
    deps = {"//:server": "usr/local/bin/server"},
    entrypoint = ["/usr/local/bin/server"],
    exposed_ports = ["8080/tcp"],
    tag = "app:latest",
)
"#,
            attrs: &[
                ("srcs", "Default []. Source files added to the layer (need srcs, deps, or base)."),
                ("deps", "Default empty. Upstream files/trees added at natural or remapped paths."),
                ("base", "Default none (from scratch). Single-file base OCI tarball target label."),
                ("entrypoint", "Default []. Container Entrypoint argv list."),
                ("cmd", "Default []. Container Cmd argv list."),
                ("env", "Default {}. String env vars baked into image config."),
                ("workdir", "Default unset. Container WorkingDir path."),
                ("user", "Default unset. Container User (e.g. \"65532:65532\")."),
                ("labels", "Default {}. String OCI image labels."),
                ("exposed_ports", "Default []. Exposed container ports (e.g. [\"8080/tcp\"])."),
                ("os", "Default \"linux\". Target OCI image OS."),
                ("arch", "Default \"amd64\". Target OCI image CPU architecture."),
                ("tag", "Default unset. Optional Docker RepoTags tag in manifest.json."),
                ("out", "Defaults to <name>.oci.tar. Output OCI/Docker tarball path."),
            ],
        },
        "pnpm_workspace" => Notes {
            summary: "Offline pnpm workspace install plus declared build and test scripts.",
            outputs: "Default FileSet of build script outputs; [<script>] groups (typecheck aliases [check]); test scripts register test actions.",
            toolchains: "node (pnpm, node), posix-runtime.",
            example: r#"nickel_eval(name = "cfg", src = "config.ncl", out = "config.json")

pnpm_workspace(
    name = "web",
    data = {"//:cfg": "src/generated/config.json"},
    scripts = {
        "typecheck": {"kind": "build", "deterministic": True},
        "build": {"kind": "build", "output_dirs": ["dist"], "deterministic": True},
        "test": {"kind": "test"},
    },
)
"#,
            attrs: &[
                ("scripts", "Default {} (install only). Maps script names to {kind: test|build, outputs?, output_dirs?, deterministic? (False)}; check/typecheck may omit outputs."),
                ("data", "Default empty. Upstream targets routed into scripts (list or {label: dest})."),
            ],
        },
        "python_workspace" => Notes {
            summary: "Checks a locked offline uv project with uv sync and Python source compilation. Optionally builds a wheel and runs tests.",
            outputs: "Always exposes [check] stamp (.anneal-python/<name>.ok); wheel adds [wheel] (dist/<wheel>) as default output; test registers a test action.",
            toolchains: "python (python3), uv.",
            example: r#"python_workspace(
    name = "pypkg",
    srcs = ["src/pypkg/__init__.py", "tests/test_pkg.py"],
    wheel = "pypkg-0.1.0-py3-none-any.whl",
    test = ["-m", "unittest", "discover", "-s", "tests"],
    deterministic = True,
)
"#,
            attrs: &[
                ("srcs", "Package-relative source files (pyproject.toml and uv.lock are implicit)."),
                ("deps", "Default empty. Upstream targets staged into sandbox (list or {label: dest})."),
                ("test", "Default omitted (no test action). Non-empty Python argv (always non-cacheable)."),
                ("wheel", "Default omitted (check stamp only). Bare .whl filename built into dist/<wheel>."),
                ("deterministic", "Default False. Wheel backends may emit timestamps. Set True only for reproducible wheel bytes to enable caching. Tests always run."),
            ],
        },
        "tar_pkg" => Notes {
            summary: "Packages sources and upstream outputs into a deterministic tar archive.",
            outputs: "Default FileSet with one deterministic, platform-independent archive File at out.",
            toolchains: "posix-runtime (sh, tar, gzip).",
            example: r#"filegroup(name = "docs", srcs = ["README.md"])

tar_pkg(
    name = "release",
    deps = {"//:docs": "share/README.md"},
    prefix = "app-1.0",
    compression = "gzip",
)
"#,
            attrs: &[
                ("srcs", "Default []. Source files to archive (need at least one of srcs or deps)."),
                ("deps", "Default empty. Upstream targets archived at natural or remapped paths."),
                ("out", "Defaults to <name>.tar.gz (gzip) or <name>.tar (none)."),
                ("compression", "Default \"gzip\". Archive compression: \"gzip\" or \"none\"."),
                ("prefix", "Default none. Relative directory prefix prepended to archive entries."),
            ],
        },
        _ => return None,
    })
}
